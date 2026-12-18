//! PulseAudio playback through libpulse's asynchronous API. The mainloop is
//! not threaded: the audio actor dispatches it without blocking on every
//! iteration, so all callbacks run on the actor thread and need no locking.
use libpulse_sys as pa;
use std::{
    cell::RefCell,
    ffi::{c_void, CStr, CString},
    ptr,
    rc::Rc,
    time::{Duration, Instant},
};

/// Connection/stream setup budget; failure reports an unavailable output.
const SETUP: Duration = Duration::from_secs(2);
/// Server-side target buffer and request size. These match the previous
/// pulsesink buffer-time/latency-time: tolerant of competing UI work without
/// asking the shared audio server for low-latency playback.
const TARGET_MS: u32 = 300;
const REQUEST_MS: u32 = 20;
/// Upper bound of mainloop iterations per non-blocking dispatch.
const DISPATCH_ITERATIONS: usize = 64;

fn bytes(milliseconds: u32) -> u32 {
    super::RATE / 1000 * milliseconds * super::FRAME_BYTES as u32
}

/// Microseconds of stream time to frames, without overflow on long sessions.
pub(super) fn usec_to_frames(usec: u64) -> u64 {
    (u128::from(usec) * u128::from(super::RATE) / 1_000_000).min(u128::from(u64::MAX)) as u64
}

/// Stream properties. Sailfish mainvolume/stream-restore recognizes x-maemo,
/// not the generic desktop music role; the user-session policy then owns
/// volume keys and routing. Desktop systems get the standard music role.
pub(super) fn properties(os_release: &str) -> [(&'static str, &'static str); 4] {
    let sailfish = os_release
        .lines()
        .any(|line| line == "ID=sailfishos" || line == "ID=\"sailfishos\"");
    [
        ("media.role", if sailfish { "x-maemo" } else { "music" }),
        ("media.name", "PlexFreq"),
        ("application.name", "PlexFreq"),
        ("application.id", "harbour-plexfreq"),
    ]
}

/// Owned proplist, freed on every path.
struct Proplist(*mut pa::pa_proplist);
impl Proplist {
    fn new(entries: &[(&str, &str)]) -> Option<Self> {
        // SAFETY: pa_proplist_new has no preconditions; ownership is ours.
        let list = Self(unsafe { pa::pa_proplist_new() });
        if list.0.is_null() {
            return None;
        }
        for (key, value) in entries {
            let (key, value) = (CString::new(*key).ok()?, CString::new(*value).ok()?);
            // SAFETY: live proplist and NUL-terminated strings; libpulse copies them.
            unsafe { pa::pa_proplist_sets(list.0, key.as_ptr(), value.as_ptr()) };
        }
        Some(list)
    }
}
impl Drop for Proplist {
    fn drop(&mut self) {
        // SAFETY: exclusively owned, non-null proplist.
        unsafe { pa::pa_proplist_free(self.0) }
    }
}

/// One client connection per engine, reused by successive streams.
pub(super) struct Connection {
    mainloop: *mut pa::pa_mainloop,
    context: *mut pa::pa_context,
    /// Sink-input change notifications since the stream last took its own
    /// (boxed: the context callback holds its address).
    changes: Box<SinkInputChanges>,
    /// The pending sink-input subscription request.
    subscription: std::cell::Cell<*mut pa::pa_operation>,
}
/// Server change notifications (cork, mute, volume, move) per sink-input
/// index, for the one context-wide subscription.
#[derive(Default)]
struct SinkInputChanges {
    counts: RefCell<std::collections::BTreeMap<u32, u64>>,
    /// The subscription could not be made.
    failed: std::cell::Cell<bool>,
}
impl Drop for Connection {
    fn drop(&mut self) {
        // SAFETY: owned pointers (or null); streams hold an Rc and are
        // therefore already gone. Context is released before its mainloop.
        unsafe {
            let subscription = self.subscription.get();
            if !subscription.is_null() {
                pa::pa_operation_cancel(subscription);
                pa::pa_operation_unref(subscription);
            }
            if !self.context.is_null() {
                pa::pa_context_set_subscribe_callback(self.context, None, ptr::null_mut());
                pa::pa_context_disconnect(self.context);
                pa::pa_context_unref(self.context);
            }
            if !self.mainloop.is_null() {
                pa::pa_mainloop_free(self.mainloop);
            }
        }
    }
}
impl Connection {
    pub fn new() -> Result<Rc<Self>, &'static str> {
        let mut connection = Self {
            mainloop: ptr::null_mut(),
            context: ptr::null_mut(),
            changes: Box::default(),
            subscription: std::cell::Cell::new(ptr::null_mut()),
        };
        let properties = Proplist::new(&[
            ("application.name", "PlexFreq"),
            ("application.id", "harbour-plexfreq"),
        ])
        .ok_or("proplist allocation")?;
        // Test hook: the server-backed tests pin the private daemon of
        // tools/pulse-test-server.sh, because other unit tests repoint the
        // process-wide PULSE_SERVER while they run.
        #[cfg(test)]
        let test_server = std::env::var("PLEXFREQ_PULSE_TEST_SERVER")
            .ok()
            .and_then(|server| CString::new(server).ok());
        #[cfg(not(test))]
        let test_server: Option<CString> = None;
        // SAFETY: objects are created, owned and used only on this thread.
        unsafe {
            connection.mainloop = pa::pa_mainloop_new();
            if connection.mainloop.is_null() {
                return Err("mainloop allocation");
            }
            connection.context = pa::pa_context_new_with_proplist(
                pa::pa_mainloop_get_api(connection.mainloop),
                c"PlexFreq".as_ptr(),
                properties.0,
            );
            if connection.context.is_null() {
                return Err("context allocation");
            }
            // Default server (PULSE_SERVER/client.conf, as pulsesink used);
            // never spawn a daemon.
            if pa::pa_context_connect(
                connection.context,
                test_server
                    .as_ref()
                    .map_or(ptr::null(), |server| server.as_ptr()),
                pa::PA_CONTEXT_NOAUTOSPAWN,
                ptr::null(),
            ) < 0
            {
                return Err("connect failed");
            }
        }
        let deadline = Instant::now() + SETUP;
        loop {
            match connection.state() {
                pa::PA_CONTEXT_READY => {
                    connection.subscribe();
                    return Ok(Rc::new(connection));
                }
                pa::PA_CONTEXT_FAILED | pa::PA_CONTEXT_TERMINATED => {
                    return Err("connection denied/failed")
                }
                _ if Instant::now() >= deadline => return Err("connection timeout"),
                _ => {
                    connection.wait(Duration::from_millis(20))?;
                }
            }
        }
    }
    /// Follow server changes of sink inputs: a session policy can (un)cork
    /// one without a stream event, and a cork change posts a sink-input
    /// change (PulseAudio 16.1 `src/pulsecore/sink-input.c`
    /// `sink_input_set_state`). One subscription serves every stream of the
    /// connection; each takes its own index's count.
    fn subscribe(&self) {
        #[cfg(test)]
        if TEST_NO_SUBSCRIBE.load(std::sync::atomic::Ordering::Relaxed) {
            self.changes.failed.set(true);
            return;
        }
        let userdata = ptr::from_ref(&*self.changes).cast_mut().cast::<c_void>();
        // SAFETY: live context; the boxed userdata outlives the callbacks
        // (Drop cancels the operation and clears the callback first).
        let operation = unsafe {
            pa::pa_context_set_subscribe_callback(self.context, Some(subscribe_callback), userdata);
            pa::pa_context_subscribe(
                self.context,
                pa::PA_SUBSCRIPTION_MASK_SINK_INPUT,
                Some(subscribed_callback),
                userdata,
            )
        };
        self.subscription.set(operation);
        if operation.is_null() {
            self.changes.failed.set(true);
        }
    }
    /// Change notifications for sink input `index` since the last call;
    /// those of other inputs are dropped. A connection serves one stream at a
    /// time (the engine drops its output before creating the next), so the
    /// counts never belong to another of its streams.
    fn take_changes(&self, index: u32) -> u64 {
        let mut counts = self.changes.counts.borrow_mut();
        let count = counts.remove(&index).unwrap_or(0);
        counts.clear();
        count
    }
    fn state(&self) -> pa::pa_context_state_t {
        // SAFETY: live context confined to this thread.
        unsafe { pa::pa_context_get_state(self.context) }
    }
    pub fn ready(&self) -> bool {
        self.state() == pa::PA_CONTEXT_READY
    }
    /// One mainloop iteration, sleeping at most `timeout` for new events;
    /// returns how many event sources were dispatched.
    fn wait(&self, timeout: Duration) -> Result<i32, &'static str> {
        let timeout = timeout.as_micros().min(i32::MAX as u128) as i32;
        // SAFETY: live, thread-confined loop; pa_mainloop_iterate in steps.
        let dispatched = unsafe {
            if pa::pa_mainloop_prepare(self.mainloop, timeout) < 0
                || pa::pa_mainloop_poll(self.mainloop) < 0
            {
                -1
            } else {
                pa::pa_mainloop_dispatch(self.mainloop)
            }
        };
        if dispatched < 0 {
            Err("mainloop failed")
        } else {
            Ok(dispatched)
        }
    }
    /// Run callbacks for everything already received; never blocks. Without
    /// shm/srbchannel (socket-only transport) one iteration reads about one
    /// packet, so a single iteration per actor pump fell behind the timing
    /// replies and write requests of a fresh stream: `writable()` stayed
    /// stale and the stream underflowed ~300 ms after most seeks
    /// (pulse_server_tests.rs, 2026-10-16). Iterate until idle, bounded so a
    /// flood cannot hold the actor.
    pub fn dispatch(&self) -> Result<(), &'static str> {
        for _ in 0..DISPATCH_ITERATIONS {
            if self.wait(Duration::ZERO)? == 0 {
                break;
            }
        }
        Ok(())
    }
}

/// Facts reported by stream callbacks since the last service call.
#[derive(Default, Debug, Clone, Copy)]
pub(super) struct Events {
    pub failed: bool,
    pub cork_requests: u32,
    pub uncork_requests: u32,
    /// Playback started (after prebuffering) and has not underrun since.
    pub running: bool,
    pub underflows: u64,
    /// The last playback fact was an underflow (cleared when playback
    /// starts again): the server waits for `prebuf` before resuming.
    pub underrun: bool,
    pub drained: bool,
    /// The server answered the drain without success (it will not ack it).
    pub drain_failed: bool,
    /// This stream's sink-input index (once the stream is ready).
    pub index: Option<u32>,
    /// Server change notifications for this stream's sink input (cork, mute,
    /// volume, move): cumulative.
    pub changes: u64,
    /// The sink-input subscription could not be made.
    pub subscribe_failed: bool,
    /// The last `query_server_cork` lookup ended without the sink-input
    /// record (it answered uncorked by default).
    pub server_cork_unknown: bool,
    /// The answer to `Stream::query_server_cork`: Some(corked) once the
    /// server replied (a failed query answers uncorked).
    pub server_corked: Option<bool>,
    /// Test hook: sink-input records received by `query_server_cork`.
    #[cfg(test)]
    pub records: u32,
}

extern "C" fn state_callback(stream: *mut pa::pa_stream, userdata: *mut c_void) {
    // SAFETY: userdata is the stream's boxed RefCell, alive until callbacks
    // are cleared in Stream::drop; the stream pointer is live during dispatch.
    let (events, state) = unsafe {
        (
            &*userdata.cast::<RefCell<Events>>(),
            pa::pa_stream_get_state(stream),
        )
    };
    if matches!(state, pa::PA_STREAM_FAILED | pa::PA_STREAM_TERMINATED) {
        events.borrow_mut().failed = true;
    } else if state == pa::PA_STREAM_READY {
        // The sink-input changes this stream follows (subscribed before
        // connecting, so none after READY is missed).
        // SAFETY: live stream during dispatch.
        events.borrow_mut().index = Some(unsafe { pa::pa_stream_get_index(stream) });
    }
}
extern "C" fn event_callback(
    _: *mut pa::pa_stream,
    name: *const std::ffi::c_char,
    _: *mut pa::pa_proplist,
    userdata: *mut c_void,
) {
    if name.is_null() {
        return;
    }
    // SAFETY: as state_callback; name is a NUL-terminated libpulse string.
    let (events, name) = unsafe { (&*userdata.cast::<RefCell<Events>>(), CStr::from_ptr(name)) };
    let name = name.to_bytes();
    let mut events = events.borrow_mut();
    if name == pa::PA_STREAM_EVENT_REQUEST_CORK.as_bytes() {
        events.cork_requests += 1;
    } else if name == pa::PA_STREAM_EVENT_REQUEST_UNCORK.as_bytes() {
        events.uncork_requests += 1;
    }
}
extern "C" fn started_callback(_: *mut pa::pa_stream, userdata: *mut c_void) {
    // SAFETY: as state_callback.
    let mut events = unsafe { &*userdata.cast::<RefCell<Events>>() }.borrow_mut();
    events.running = true;
    events.underrun = false;
}
extern "C" fn underflow_callback(_: *mut pa::pa_stream, userdata: *mut c_void) {
    // SAFETY: as state_callback.
    let mut events = unsafe { &*userdata.cast::<RefCell<Events>>() }.borrow_mut();
    events.running = false;
    events.underrun = true;
    events.underflows += 1;
}
extern "C" fn sink_input_callback(
    _: *mut pa::pa_context,
    info: *const pa::pa_sink_input_info,
    eol: i32,
    userdata: *mut c_void,
) {
    // SAFETY: as state_callback; the query operation is cancelled before the
    // userdata is freed, and `info` is valid for this call only.
    let mut events = unsafe { &*userdata.cast::<RefCell<Events>>() }.borrow_mut();
    if !info.is_null() {
        #[cfg(test)]
        {
            events.records += 1;
        }
        // SAFETY: non-null, callback-scoped record.
        events.server_corked = Some(unsafe { (*info).corked } != 0);
    } else if eol < 0 && events.server_corked.is_none() {
        events.server_corked = Some(false);
        events.server_cork_unknown = true;
    }
}
extern "C" fn subscribe_callback(
    _: *mut pa::pa_context,
    event: pa::pa_subscription_event_type_t,
    index: u32,
    userdata: *mut c_void,
) {
    // SAFETY: the connection's boxed changes, alive until Connection::drop
    // clears this callback.
    let changes = unsafe { &*userdata.cast::<SinkInputChanges>() };
    if event & pa::PA_SUBSCRIPTION_EVENT_FACILITY_MASK == pa::PA_SUBSCRIPTION_EVENT_SINK_INPUT
        && event & pa::PA_SUBSCRIPTION_EVENT_TYPE_MASK == pa::PA_SUBSCRIPTION_EVENT_CHANGE
    {
        *changes.counts.borrow_mut().entry(index).or_default() += 1;
    }
}
extern "C" fn subscribed_callback(_: *mut pa::pa_context, success: i32, userdata: *mut c_void) {
    if success == 0 {
        // SAFETY: as subscribe_callback; the operation is cancelled in Drop.
        unsafe { &*userdata.cast::<SinkInputChanges>() }
            .failed
            .set(true);
    }
}
extern "C" fn drain_callback(_: *mut pa::pa_stream, success: i32, userdata: *mut c_void) {
    // SAFETY: as state_callback; the drain operation is cancelled before
    // the userdata is freed.
    let mut events = unsafe { &*userdata.cast::<RefCell<Events>>() }.borrow_mut();
    if success != 0 {
        events.drained = true;
    } else {
        events.drain_failed = true;
    }
}

/// Test hook: new connections make no sink-input subscription, as if it
/// failed.
#[cfg(test)]
pub(super) static TEST_NO_SUBSCRIBE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
/// Test hook: drains are answered with failure at once, without reaching the
/// server.
#[cfg(test)]
pub(super) static TEST_FAIL_DRAIN: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
/// Test hook: drains are requested without a callback, as if the server
/// never answered them.
#[cfg(test)]
pub(super) static TEST_LOSE_DRAIN: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// One playback stream (float32 stereo at the engine rate). Created per
/// load/seek, so its stream time starts at zero with the output's frames.
pub(super) struct Stream {
    stream: *mut pa::pa_stream,
    drain: *mut pa::pa_operation,
    /// A pending `query_server_cork` sink-input lookup.
    query: *mut pa::pa_operation,
    /// See `server_cork_unknown`.
    cork_unknown: bool,
    events: Box<RefCell<Events>>,
    connection: Rc<Connection>,
}
impl Drop for Stream {
    fn drop(&mut self) {
        // SAFETY: owned stream/operation; callbacks are cleared and the drain
        // operation cancelled before the userdata box is freed. Disconnect
        // removes the sink input immediately, discarding queued audio.
        unsafe {
            for operation in [self.drain, self.query] {
                if !operation.is_null() {
                    pa::pa_operation_cancel(operation);
                    pa::pa_operation_unref(operation);
                }
            }
            pa::pa_stream_set_state_callback(self.stream, None, ptr::null_mut());
            pa::pa_stream_set_event_callback(self.stream, None, ptr::null_mut());
            pa::pa_stream_set_started_callback(self.stream, None, ptr::null_mut());
            pa::pa_stream_set_underflow_callback(self.stream, None, ptr::null_mut());
            pa::pa_stream_disconnect(self.stream);
            pa::pa_stream_unref(self.stream);
        }
    }
}
impl Stream {
    pub fn new(connection: Rc<Connection>, os_release: &str) -> Result<Self, &'static str> {
        let properties = Proplist::new(&properties(os_release)).ok_or("proplist allocation")?;
        let spec = pa::pa_sample_spec {
            format: pa::PA_SAMPLE_FLOAT32LE,
            rate: super::RATE,
            channels: 2,
        };
        let mut map = pa::pa_channel_map {
            channels: 0,
            map: [pa::PA_CHANNEL_POSITION_INVALID; pa::PA_CHANNELS_MAX as usize],
        };
        // SAFETY: valid out-pointers; the stream is owned by the returned
        // value (or released by its Drop on error paths below).
        let stream = unsafe {
            pa::pa_channel_map_init_stereo(&mut map);
            pa::pa_stream_new_with_proplist(
                connection.context,
                c"PlexFreq".as_ptr(),
                &spec,
                &map,
                properties.0,
            )
        };
        if stream.is_null() {
            return Err("stream allocation");
        }
        let output = Self {
            stream,
            drain: ptr::null_mut(),
            query: ptr::null_mut(),
            cork_unknown: false,
            events: Box::new(RefCell::new(Events::default())),
            connection,
        };
        let userdata = ptr::from_ref(&*output.events).cast_mut().cast::<c_void>();
        let attributes = pa::pa_buffer_attr {
            maxlength: u32::MAX,
            tlength: bytes(TARGET_MS),
            prebuf: u32::MAX,
            minreq: bytes(REQUEST_MS),
            fragsize: u32::MAX,
        };
        // SAFETY: live stream; userdata outlives the callbacks (see Drop).
        let connected = unsafe {
            pa::pa_stream_set_state_callback(stream, Some(state_callback), userdata);
            pa::pa_stream_set_event_callback(stream, Some(event_callback), userdata);
            pa::pa_stream_set_started_callback(stream, Some(started_callback), userdata);
            pa::pa_stream_set_underflow_callback(stream, Some(underflow_callback), userdata);
            pa::pa_stream_connect_playback(
                stream,
                ptr::null(),
                &attributes,
                // No ADJUST_LATENCY: with it tlength is the *total* latency
                // and the sink's share comes out of our buffer, which left
                // ~100 ms queued on the phone's Bluetooth route. Without it
                // tlength is our own server-side buffer.
                pa::PA_STREAM_START_CORKED
                    | pa::PA_STREAM_INTERPOLATE_TIMING
                    | pa::PA_STREAM_AUTO_TIMING_UPDATE,
                ptr::null(),
                ptr::null_mut(),
            )
        };
        if connected < 0 {
            return Err("stream connect failed");
        }
        let deadline = Instant::now() + SETUP;
        loop {
            // SAFETY: live stream confined to this thread.
            match unsafe { pa::pa_stream_get_state(stream) } {
                pa::PA_STREAM_READY => return Ok(output),
                pa::PA_STREAM_FAILED | pa::PA_STREAM_TERMINATED => {
                    return Err("stream denied/failed")
                }
                _ if Instant::now() >= deadline => return Err("stream setup timeout"),
                _ => {
                    output.connection.wait(Duration::from_millis(20))?;
                }
            }
        }
    }
    /// Dispatch callbacks and return the facts they reported; request
    /// counters are consumed by this call.
    pub fn service(&mut self) -> Result<Events, &'static str> {
        self.connection.dispatch()?;
        let mut events = self.events.borrow_mut();
        if events.failed || !self.connection.ready() {
            return Err("stream failed");
        }
        if let Some(index) = events.index {
            events.changes += self.connection.take_changes(index);
        }
        events.subscribe_failed = self.connection.changes.failed.get();
        let facts = Events {
            failed: false,
            cork_requests: std::mem::take(&mut events.cork_requests),
            uncork_requests: std::mem::take(&mut events.uncork_requests),
            running: events.running,
            underflows: events.underflows,
            underrun: events.underrun,
            drained: events.drained,
            drain_failed: events.drain_failed,
            index: events.index,
            changes: events.changes,
            subscribe_failed: events.subscribe_failed,
            // Read by `query_server_cork` only.
            server_corked: None,
            server_cork_unknown: false,
            #[cfg(test)]
            records: events.records,
        };
        Ok(facts)
    }
    pub fn write(&mut self, pcm: &[f32]) -> Result<(), &'static str> {
        // SAFETY: live stream; without a free callback libpulse copies the
        // data before returning. Writes beyond the target are queued by the
        // server (maxlength is the server maximum); the actor bounds them.
        let result = unsafe {
            pa::pa_stream_write(
                self.stream,
                pcm.as_ptr().cast(),
                std::mem::size_of_val(pcm),
                None,
                0,
                pa::PA_SEEK_RELATIVE,
            )
        };
        if result < 0 {
            Err("stream write failed")
        } else {
            Ok(())
        }
    }
    pub fn cork(&mut self, corked: bool) -> Result<(), &'static str> {
        // SAFETY: live stream; the operation has no callback/userdata and our
        // reference is released at once.
        let operation =
            unsafe { pa::pa_stream_cork(self.stream, i32::from(corked), None, ptr::null_mut()) };
        if operation.is_null() {
            return Err("stream cork failed");
        }
        // SAFETY: owned operation reference.
        unsafe { pa::pa_operation_unref(operation) };
        Ok(())
    }
    /// Start playback now even below `prebuf` (after a resume gate, a short
    /// tail would otherwise wait for audio that may never come). The
    /// underrun fact is cleared: the server no longer waits for prebuf.
    pub fn trigger(&mut self) -> Result<(), &'static str> {
        // SAFETY: live stream; no callback/userdata, reference released at once.
        let operation = unsafe { pa::pa_stream_trigger(self.stream, None, ptr::null_mut()) };
        // An empty underrun stream stays underrun: the server sends no new
        // underflow for it.
        if !self.empty() {
            self.events.borrow_mut().underrun = false;
        }
        if operation.is_null() {
            return Err("stream trigger failed");
        }
        // SAFETY: owned operation reference.
        unsafe { pa::pa_operation_unref(operation) };
        Ok(())
    }
    /// The server reported an underflow and has not started again.
    pub fn underrun(&self) -> bool {
        self.events.borrow().underrun
    }
    /// The stream's latency: what was written and not heard yet, sink
    /// included (from the auto-updated timing info). None before the first
    /// timing update, and when negative: an interpolated read position past
    /// the write index says nothing about what the sink still holds.
    pub fn latency(&self) -> Option<Duration> {
        let mut usec: pa::pa_usec_t = 0;
        let mut negative = 0;
        // SAFETY: live stream and valid out-pointers.
        let known =
            unsafe { pa::pa_stream_get_latency(self.stream, &mut usec, &mut negative) } == 0;
        (known && negative == 0).then(|| Duration::from_micros(usec))
    }
    /// Play out everything queued (even below prebuf); `drained` follows.
    pub fn drain(&mut self) -> Result<(), &'static str> {
        if !self.drain.is_null() {
            return Ok(());
        }
        #[cfg(test)]
        if TEST_FAIL_DRAIN.load(std::sync::atomic::Ordering::Relaxed) {
            self.events.borrow_mut().drain_failed = true;
            return Ok(());
        }
        let userdata = ptr::from_ref(&*self.events).cast_mut().cast::<c_void>();
        #[cfg(test)]
        let callback = (!TEST_LOSE_DRAIN.load(std::sync::atomic::Ordering::Relaxed))
            .then_some(drain_callback as extern "C" fn(_, _, _));
        #[cfg(not(test))]
        let callback = Some(drain_callback as extern "C" fn(_, _, _));
        // SAFETY: live stream; the operation is kept and cancelled in Drop.
        self.drain = unsafe { pa::pa_stream_drain(self.stream, callback, userdata) };
        if self.drain.is_null() {
            Err("stream drain failed")
        } else {
            Ok(())
        }
    }
    /// Test hook: discard the server-side queue without advancing stream
    /// time, as a sink move or Bluetooth reconnect did in the car.
    #[cfg(test)]
    pub fn flush(&mut self) {
        // SAFETY: live stream; the operation reference is released at once.
        let flush = unsafe { pa::pa_stream_flush(self.stream, None, ptr::null_mut()) };
        assert!(!flush.is_null());
        // SAFETY: owned operation reference.
        unsafe { pa::pa_operation_unref(flush) };
    }
    /// Bytes the server wants now to reach its target fill (tlength), from
    /// its own read/write indices. Unlike submitted-minus-played, this stays
    /// right across underruns and sink moves that discard queued audio.
    pub fn writable(&self) -> usize {
        // SAFETY: live stream.
        match unsafe { pa::pa_stream_writable_size(self.stream) } {
            usize::MAX => 0,
            bytes => bytes,
        }
    }
    /// The server's queue for this stream is empty: it requests its whole
    /// negotiated target again (after an underrun nothing written since).
    pub fn empty(&self) -> bool {
        // SAFETY: live stream; the attribute struct is owned by libpulse and
        // read at once.
        let attr = unsafe { pa::pa_stream_get_buffer_attr(self.stream) };
        if attr.is_null() {
            return false;
        }
        // SAFETY: non-null pointer to the stream's current attributes.
        let target = unsafe { (*attr).tlength } as usize;
        target > 0 && self.writable() >= target
    }
    /// Whether the server holds this stream's sink input corked (a session
    /// policy can cork it without a `request-cork` event). Starts one
    /// sink-input lookup and answers None until its reply was dispatched.
    pub fn query_server_cork(&mut self) -> Option<bool> {
        if !self.query.is_null() {
            // SAFETY: owned operation reference.
            if unsafe { pa::pa_operation_get_state(self.query) } == pa::PA_OPERATION_RUNNING {
                return None;
            }
            // SAFETY: owned operation reference, released once.
            unsafe { pa::pa_operation_unref(self.query) };
            self.query = ptr::null_mut();
            // A lookup cancelled by a context failure also answers uncorked;
            // `service()` reports that failure first.
            let mut events = self.events.borrow_mut();
            let answer = events.server_corked.take();
            self.cork_unknown = answer.is_none() || events.server_cork_unknown;
            return Some(answer.unwrap_or(false));
        }
        {
            let mut events = self.events.borrow_mut();
            events.server_corked = None;
            events.server_cork_unknown = false;
        }
        let userdata = ptr::from_ref(&*self.events).cast_mut().cast::<c_void>();
        // SAFETY: live stream and context; the operation is kept and
        // cancelled in Drop before the userdata box is freed.
        self.query = unsafe {
            pa::pa_context_get_sink_input_info(
                self.connection.context,
                pa::pa_stream_get_index(self.stream),
                Some(sink_input_callback),
                userdata,
            )
        };
        // A query that cannot start answers uncorked.
        self.cork_unknown = self.query.is_null();
        self.query.is_null().then_some(false)
    }
    /// The last `query_server_cork` answer was a default: its lookup could
    /// not start or ended without the sink-input record.
    pub fn server_cork_unknown(&self) -> bool {
        self.cork_unknown
    }
    /// Cancel a pending `query_server_cork` and discard its answer.
    pub fn forget_server_cork(&mut self) {
        if !self.query.is_null() {
            // SAFETY: owned operation reference, cancelled and released once.
            unsafe {
                pa::pa_operation_cancel(self.query);
                pa::pa_operation_unref(self.query);
            }
            self.query = ptr::null_mut();
        }
        self.events.borrow_mut().server_corked = None;
    }
    /// The sink this stream is connected to is suspended (libpulse keeps
    /// the flag from the server's create reply and SUSPENDED notifications).
    pub fn suspended(&self) -> bool {
        // SAFETY: live stream.
        unsafe { pa::pa_stream_is_suspended(self.stream) == 1 }
    }
    /// Audible stream time in frames: data read by the server minus the
    /// sink latency, interpolated between timing updates. None before the
    /// first timing update.
    pub fn played(&mut self) -> Option<u64> {
        let mut usec: pa::pa_usec_t = 0;
        // SAFETY: live stream and valid out-pointer.
        (unsafe { pa::pa_stream_get_time(self.stream, &mut usec) } == 0)
            .then(|| usec_to_frames(usec))
    }
}

#[cfg(test)]
#[path = "pulse_server_tests.rs"]
mod server_tests;

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs a running PulseAudio server (desktop/phone, or the isolated one
    /// from tools/pulse-test-server.sh); skipped elsewhere unless
    /// PLEXFREQ_REQUIRE_PULSE=1.
    /// A flush discards the server's queued audio without advancing stream
    /// time, like a sink move or Bluetooth reconnect does. The server must
    /// then ask for data again even though "submitted minus played" still
    /// claims a full buffer: trusting that estimate starved and finally
    /// deadlocked a prebuffering stream in the car (2026-10-16).
    #[test]
    fn server_flow_control_survives_discarded_queue() {
        let _server = server_tests::lock_server();
        let connection = match Connection::new() {
            Ok(connection) => connection,
            Err(reason) => {
                assert!(
                    !server_tests::require_pulse(),
                    "PLEXFREQ_REQUIRE_PULSE=1 but no PulseAudio server: {reason}"
                );
                eprintln!("no PulseAudio server ({reason}); skipping");
                return;
            }
        };
        let mut stream = Stream::new(connection.clone(), "").unwrap();
        let block = vec![0.0f32; 1024 * super::super::CHANNELS];
        let pump = |stream: &mut Stream, ms: u64| {
            let end = std::time::Instant::now() + Duration::from_millis(ms);
            while std::time::Instant::now() < end {
                stream.service().unwrap();
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let mut submitted = 0u64;
        let fill = |stream: &mut Stream, submitted: &mut u64| {
            while stream.writable() > 0 {
                stream.write(&block).unwrap();
                *submitted += 1024;
            }
        };
        // Corked: the server buffers up to its target without consuming.
        for _ in 0..20 {
            fill(&mut stream, &mut submitted);
            pump(&mut stream, 10);
        }
        assert_eq!(stream.writable(), 0, "server target fill reached");
        let filled = submitted;
        assert!(
            filled * 1000 / u64::from(super::super::RATE) >= u64::from(TARGET_MS) * 9 / 10,
            "the target is our own server-side buffer, not shared with the sink"
        );
        stream.flush();
        pump(&mut stream, 150);
        let played = stream.played().unwrap_or(0);
        let estimate_ms = submitted.saturating_sub(played) * 1000 / u64::from(super::super::RATE);
        assert!(
            estimate_ms >= u64::from(TARGET_MS) * 9 / 10,
            "submitted-minus-played still claims a full buffer ({estimate_ms} ms)"
        );
        assert!(
            stream.writable() as u64 >= filled * 8 * 9 / 10,
            "server must request a full refill after its queue was discarded"
        );
    }

    #[test]
    fn native_volume_policy_roles_are_platform_specific() {
        let role = |os: &str| {
            properties(os)
                .iter()
                .find(|(key, _)| *key == "media.role")
                .unwrap()
                .1
        };
        assert_eq!(role("ID=sailfishos\n"), "x-maemo");
        assert_eq!(role("NAME=x\nID=\"sailfishos\"\n"), "x-maemo");
        assert_eq!(role("ID=gentoo\n"), "music");
        assert!(properties("").contains(&("application.name", "PlexFreq")));
    }

    #[test]
    fn stream_time_conversion_does_not_overflow_on_long_sessions() {
        assert_eq!(usec_to_frames(1_000_000), u64::from(super::super::RATE));
        // ~5 days of continuous output (the old u64 PTS overflow horizon is
        // ~106 hours) and the extreme value stay exact or saturate.
        let days = 5 * 24 * 3600 * 1_000_000u64;
        assert_eq!(
            usec_to_frames(days),
            5 * 24 * 3600 * u64::from(super::super::RATE)
        );
        assert_eq!(
            usec_to_frames(u64::MAX),
            (u128::from(u64::MAX) * 48000 / 1_000_000) as u64
        );
        assert_eq!(bytes(TARGET_MS), 48 * 300 * 8);
    }
}

/// The Rust side of the libpulse callbacks, called directly (no libpulse), so
/// Miri checks their pointer casts and RefCell use (tools/verify.sh).
#[cfg(test)]
mod callback_tests {
    use super::*;

    fn userdata<T>(cell: &RefCell<T>) -> *mut c_void {
        ptr::from_ref(cell).cast_mut().cast()
    }

    #[test]
    fn events_record_cork_requests_and_ignore_other_names() {
        let events = RefCell::new(Events::default());
        let userdata = userdata(&events);
        let cork = CString::new(pa::PA_STREAM_EVENT_REQUEST_CORK).unwrap();
        let uncork = CString::new(pa::PA_STREAM_EVENT_REQUEST_UNCORK).unwrap();
        let other = CString::new("other").unwrap();
        event_callback(ptr::null_mut(), cork.as_ptr(), ptr::null_mut(), userdata);
        event_callback(ptr::null_mut(), uncork.as_ptr(), ptr::null_mut(), userdata);
        event_callback(ptr::null_mut(), other.as_ptr(), ptr::null_mut(), userdata);
        event_callback(ptr::null_mut(), ptr::null(), ptr::null_mut(), userdata);
        let events = events.borrow();
        assert_eq!(events.cork_requests, 1);
        assert_eq!(events.uncork_requests, 1);
    }

    #[test]
    fn start_and_underflow_toggle_running() {
        let events = RefCell::new(Events::default());
        let userdata = userdata(&events);
        started_callback(ptr::null_mut(), userdata);
        {
            let events = events.borrow();
            assert!(events.running);
            assert!(!events.underrun);
        }
        underflow_callback(ptr::null_mut(), userdata);
        let events = events.borrow();
        assert!(!events.running);
        assert!(events.underrun);
        assert_eq!(events.underflows, 1);
    }

    #[test]
    fn sink_input_records_cork_state_and_failed_lookups() {
        let events = RefCell::new(Events::default());
        // SAFETY: zeroed C POD record; only `corked` is read, no pointer field.
        let mut info: pa::pa_sink_input_info = unsafe { std::mem::zeroed() };
        info.corked = 1;
        sink_input_callback(ptr::null_mut(), &info, 0, userdata(&events));
        assert_eq!(events.borrow().server_corked, Some(true));
        let events = RefCell::new(Events::default());
        sink_input_callback(ptr::null_mut(), ptr::null(), -1, userdata(&events));
        assert_eq!(events.borrow().server_corked, Some(false));
    }

    #[test]
    fn drain_marks_drained_only_on_success() {
        let events = RefCell::new(Events::default());
        let userdata = userdata(&events);
        drain_callback(ptr::null_mut(), 0, userdata);
        assert!(!events.borrow().drained && events.borrow().drain_failed);
        drain_callback(ptr::null_mut(), 1, userdata);
        assert!(events.borrow().drained);
    }

    #[test]
    fn subscription_counts_sink_input_changes_by_index() {
        let changes = SinkInputChanges::default();
        let userdata = ptr::from_ref(&changes).cast_mut().cast::<c_void>();
        let change = pa::PA_SUBSCRIPTION_EVENT_SINK_INPUT | pa::PA_SUBSCRIPTION_EVENT_CHANGE;
        subscribe_callback(ptr::null_mut(), change, 7, userdata);
        subscribe_callback(ptr::null_mut(), change, 7, userdata);
        subscribe_callback(ptr::null_mut(), change, 8, userdata);
        // Not a change type, and not the sink-input facility.
        subscribe_callback(
            ptr::null_mut(),
            pa::PA_SUBSCRIPTION_EVENT_SINK_INPUT,
            7,
            userdata,
        );
        subscribe_callback(
            ptr::null_mut(),
            pa::PA_SUBSCRIPTION_EVENT_CHANGE,
            7,
            userdata,
        );
        assert_eq!(
            *changes.counts.borrow(),
            std::collections::BTreeMap::from([(7, 2), (8, 1)])
        );
        subscribed_callback(ptr::null_mut(), 0, userdata);
        assert!(changes.failed.get());
    }
}
