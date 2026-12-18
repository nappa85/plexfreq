//! The continuous PCM output of one load/seek. Frames are counted from zero,
//! the same domain as the actor's gapless segment coordinates. PulseAudio is
//! production; the fake (real-time, silent) and capture (instant, recorded)
//! sinks keep tests deterministic without touching system audio.
use super::{lock_capture, pulse, Sink, CHANNELS, RATE};
use crate::{Error, Result};
use std::{
    rc::Rc,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

/// How long a finishing stream stays run dry before it counts as ended
/// without a drain ack: briefly once the server failed the drain (no ack
/// follows), longer while an ack may still trail a high-latency sink.
const DRAIN_FAILED_FALLBACK: Duration = Duration::from_secs(1);
const DRAIN_UNANSWERED_FALLBACK: Duration = Duration::from_secs(5);
/// The natural end's cork waits for the sink to play what the drain already
/// mixed: the stream's latency plus a margin (bounded), or the fallback when
/// the latency is not known.
pub(super) const END_CORK_FALLBACK: Duration = Duration::from_secs(1);
const END_CORK_MARGIN: Duration = Duration::from_millis(250);
const END_CORK_MAX: Duration = Duration::from_secs(5);
/// The cork guard sends at most one cork per interval.
const GUARD_INTERVAL: Duration = Duration::from_secs(1);
/// Consecutive lookups without a record after which the guard corks at the
/// unsubscribed cadence.
const GUARD_UNKNOWN_LIMIT: u32 = 3;
/// Without the sink-input subscription the guard asks the server this
/// often while corked.
const CORK_UNSUBSCRIBED: Duration = Duration::from_secs(5);

/// Why the cork guard asks the server.
#[derive(Clone, Copy, Debug)]
enum GuardReason {
    Change,
    UncorkRequest,
    Underflow,
    Unsubscribed,
}

/// Captured PCM is bounded (120 seconds of stereo) in long test sessions.
const CAPTURE_LIMIT: usize = RATE as usize * 120 * CHANNELS;

/// Test hook: PulseAudio underflows reported to any output of this test
/// process (the server-backed tests serialize and compare before/after).
#[cfg(test)]
pub(super) static TEST_UNDERFLOWS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
/// Test hook: the next PulseAudio output service uncorks its stream on the
/// server without the output knowing, as a session policy can.
#[cfg(test)]
pub(super) static TEST_SERVER_UNCORK: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
/// Test hook: corks the cork guard sent (the server-backed tests serialize
/// and compare before/after).
#[cfg(test)]
pub(super) static TEST_GUARD_CORKS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
/// Test hook: cork-state lookups the cork guard completed.
#[cfg(test)]
pub(super) static TEST_GUARD_LOOKUPS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
/// Test hook: the next PulseAudio output service flushes its server queue.
#[cfg(test)]
pub(super) static TEST_FLUSH: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[derive(Default)]
pub(super) struct PositionClock {
    pub raw: u64,
    pub offset: u64,
    position: u64,
    pub available: bool,
}
impl PositionClock {
    pub fn observe(&mut self, raw: Option<u64>, submitted: u64) -> u64 {
        self.available = raw.is_some();
        if let Some(raw) = raw {
            // A route change or server restart of the timing source must not
            // move the gapless frame domain backwards. Small backwards query
            // jitter is clamped, not accumulated as drift.
            if raw.saturating_add(u64::from(RATE)) <= self.raw {
                self.offset = self.position.saturating_sub(raw);
                crate::diagnostics::event(format_args!(
                    "output position clock reset previous_frames={} raw_frames={raw} offset_frames={}",
                    self.raw, self.offset
                ));
            }
            self.raw = raw;
            self.position = self
                .position
                .max(raw.saturating_add(self.offset))
                .min(submitted);
        }
        self.position
    }
    /// The server played everything submitted (it underran): a corked
    /// stream's timing would otherwise stay short of the end.
    pub fn settle(&mut self, submitted: u64) {
        self.position = self.position.max(submitted);
    }
}

enum Backend {
    Pulse {
        stream: pulse::Stream,
        events: pulse::Events,
    },
    /// Consumes queued frames in real time while uncorked.
    Fake { consumed: u64, since: Instant },
    /// Consumes instantly while uncorked, recording the PCM.
    Capture {
        capture: Arc<Mutex<Vec<f32>>>,
        pending: Vec<f32>,
        consumed: u64,
    },
}

pub(super) struct Output {
    /// Frames submitted since this output was created.
    pub frames: u64,
    /// All submitted frames were played after `finish`.
    pub eof: bool,
    pub warnings: u64,
    pub position_clock: PositionClock,
    corked: bool,
    finishing: bool,
    /// Since when a finishing stream has sat uncorked, underrun and empty
    /// without a drain ack.
    dry_since: Option<Instant>,
    /// A deferred cork (`cork_after`) is due at this time.
    cork_at: Option<Instant>,
    /// Why the cork guard owes the server a cork-state lookup, if it does.
    guard_due: Option<GuardReason>,
    /// When the cork guard last asked the server, and last corked.
    guard_checked: Instant,
    guard_corked_at: Option<Instant>,
    /// Consecutive lookups that returned no record.
    guard_unknown: u32,
    /// Guard corks (for rate-limited logging).
    guard_corks: u64,
    backend: Backend,
    /// Test hook: policy requests injected into simulated sinks.
    #[cfg(test)]
    pub injected: pulse::Events,
    /// Test hook: the simulated sink is suspended and consumes nothing.
    #[cfg(test)]
    pub suspended: bool,
    /// Test hook: the simulated server holds the input corked.
    #[cfg(test)]
    pub server_corked: bool,
}

impl Output {
    pub fn new(
        mode: Sink,
        capture: Arc<Mutex<Vec<f32>>>,
        connection: &mut Option<Rc<pulse::Connection>>,
    ) -> Result<Self> {
        let backend = match mode {
            Sink::Pulse => {
                if connection.as_ref().is_none_or(|c| !c.ready()) {
                    *connection = None;
                    *connection = Some(pulse::Connection::new().map_err(|reason| {
                        eprintln!("PlexFreq audio output unavailable: {reason}");
                        Error::Input("Audio output is unavailable")
                    })?);
                }
                let connection = connection
                    .clone()
                    .ok_or(Error::Input("Audio output is unavailable"))?;
                let stream = pulse::Stream::new(
                    connection,
                    &std::fs::read_to_string("/etc/os-release").unwrap_or_default(),
                )
                .map_err(|reason| {
                    eprintln!("PlexFreq audio output unavailable: {reason}");
                    Error::Input("Audio output is unavailable")
                })?;
                Backend::Pulse {
                    stream,
                    events: pulse::Events::default(),
                }
            }
            Sink::Fake => Backend::Fake {
                consumed: 0,
                since: Instant::now(),
            },
            Sink::Capture => Backend::Capture {
                capture,
                pending: Vec::new(),
                consumed: 0,
            },
        };
        Ok(Self {
            frames: 0,
            eof: false,
            warnings: 0,
            position_clock: PositionClock::default(),
            corked: true,
            finishing: false,
            dry_since: None,
            cork_at: None,
            guard_due: None,
            guard_checked: Instant::now(),
            guard_corked_at: None,
            guard_unknown: 0,
            guard_corks: 0,
            backend,
            #[cfg(test)]
            injected: pulse::Events::default(),
            #[cfg(test)]
            suspended: false,
            #[cfg(test)]
            server_corked: false,
        })
    }
    /// Process sink notifications. A policy cork request (call, alarm,
    /// higher-priority stream) pauses and clears play intent; an uncork
    /// request is not permission to resume a user/disconnect pause.
    pub fn service(&mut self, desired: &mut bool) -> Result<()> {
        #[cfg(test)]
        let injected = std::mem::take(&mut self.injected);
        #[cfg(not(test))]
        let injected = pulse::Events::default();
        let mut cork_requests = injected.cork_requests;
        let mut uncork_requests = injected.uncork_requests;
        if injected.failed {
            eprintln!("PlexFreq audio output error: simulated failure");
            return Err(Error::Input("Audio output is unavailable"));
        }
        if let Backend::Pulse { stream, events } = &mut self.backend {
            #[cfg(test)]
            {
                if TEST_FLUSH.swap(false, std::sync::atomic::Ordering::Relaxed) {
                    stream.flush();
                }
                if TEST_SERVER_UNCORK.swap(false, std::sync::atomic::Ordering::Relaxed) {
                    stream.cork(false).expect("test uncork");
                }
            }
            let facts = stream.service().map_err(|reason| {
                eprintln!("PlexFreq audio output error: {reason}");
                Error::Input("Audio output is unavailable")
            })?;
            if facts.underflows != events.underflows {
                self.warnings += facts.underflows - events.underflows;
                #[cfg(test)]
                TEST_UNDERFLOWS.fetch_add(
                    facts.underflows - events.underflows,
                    std::sync::atomic::Ordering::Relaxed,
                );
                crate::diagnostics::event(format_args!(
                    "output underflow count={} estimated_queued_frames={} server_writable_bytes={}",
                    facts.underflows,
                    self.frames.saturating_sub(self.position_clock.position),
                    stream.writable()
                ));
            }
            if facts.subscribe_failed && !events.subscribe_failed {
                crate::diagnostics::event(format_args!(
                    "output sink-input subscription failed; checking the cork every {} s while \
                     corked",
                    CORK_UNSUBSCRIBED.as_secs()
                ));
            }
            cork_requests += facts.cork_requests;
            uncork_requests += facts.uncork_requests;
            let previous = std::mem::replace(events, facts);
            if facts.drain_failed && !previous.drain_failed {
                crate::diagnostics::event(format_args!("output drain failed"));
                // The failure's own (shorter) window starts now.
                self.dry_since = None;
                self.start_failed_drain_tail();
            }
            self.end_without_drain_ack(&facts);
            self.guard_cork(&facts, &previous);
        }
        if uncork_requests > 0 {
            crate::diagnostics::event(format_args!("output policy requested uncork (ignored)"));
        }
        if cork_requests > 0 {
            crate::diagnostics::event(format_args!("output policy requested cork"));
            *desired = false;
            self.set_playing(false)?;
        }
        if self.finishing && !matches!(self.backend, Backend::Pulse { .. }) {
            self.eof = self.consumed() >= self.frames;
        }
        self.deferred_cork();
        Ok(())
    }
    /// A failed drain no longer lifts the prebuffer: start a tail queued
    /// below it, so the stream can run dry (now, or when it is uncorked).
    fn start_failed_drain_tail(&mut self) {
        if let Backend::Pulse { stream, events } = &mut self.backend {
            if !self.corked && self.finishing && events.drain_failed && !stream.empty() {
                if let Err(reason) = stream.trigger() {
                    crate::diagnostics::event(format_args!("output trigger failed: {reason}"));
                }
                events.underrun = stream.underrun();
            }
        }
    }
    /// A drain the server failed or never acked would otherwise hold the
    /// ended stream uncorked forever: a stream that ran dry and stays empty
    /// has played everything it was given. A suspended sink is left to the
    /// stuck watch.
    fn end_without_drain_ack(&mut self, facts: &pulse::Events) {
        let Backend::Pulse { stream, .. } = &self.backend else {
            return;
        };
        if !self.finishing || self.eof {
            return;
        }
        if facts.drained {
            self.eof = true;
            return;
        }
        // After a failed drain the server may have underrun before a trigger,
        // and sends no new underflow.
        let dry = !self.corked
            && !facts.running
            && (facts.underrun || facts.drain_failed)
            && !stream.suspended()
            && stream.empty();
        let now = Instant::now();
        let since = if dry {
            *self.dry_since.get_or_insert(now)
        } else {
            self.dry_since = None;
            now
        };
        let fallback = if facts.drain_failed {
            DRAIN_FAILED_FALLBACK
        } else {
            DRAIN_UNANSWERED_FALLBACK
        };
        if now.duration_since(since) >= fallback {
            crate::diagnostics::event(format_args!(
                "output ended after running dry without a drain ack drain_failed={}",
                facts.drain_failed
            ));
            self.eof = true;
        }
    }
    /// A session policy can uncork the input on the server without a stream
    /// event, and an uncork is never permission to undo a pause: an uncorked
    /// empty input keeps its sink and the CPU awake. While corked, a change
    /// of the input (cork, mute, volume, move), a policy uncork request or
    /// an underflow asks the server for the input's cork state, and the
    /// cork is sent again when it is not held, or not known; at most once a
    /// second, which bounds a policy that answers each cork. Without the
    /// subscription the state is asked every 5 s.
    fn guard_cork(&mut self, facts: &pulse::Events, previous: &pulse::Events) {
        if !self.corked {
            return;
        }
        let reason = if facts.underflows != previous.underflows {
            Some(GuardReason::Underflow)
        } else if facts.uncork_requests > 0 {
            Some(GuardReason::UncorkRequest)
        } else if facts.changes != previous.changes {
            Some(GuardReason::Change)
        } else if facts.subscribe_failed && self.guard_checked.elapsed() >= CORK_UNSUBSCRIBED {
            Some(GuardReason::Unsubscribed)
        } else {
            None
        };
        // A reason seen in the same dispatch as a pending lookup's answer may
        // postdate it, so that answer does not settle it; an earlier one
        // reached the connection before the reply and is settled by it. The
        // periodic check is no new fact.
        let again = matches!(reason, Some(r) if !matches!(r, GuardReason::Unsubscribed))
            && self.guard_due.is_some();
        if let Some(reason) = reason {
            self.guard_due.get_or_insert(reason);
        }
        let Some(reason) = self.guard_due else {
            return;
        };
        let now = Instant::now();
        // Lookups that keep returning no record fall back to the slower
        // cadence, so a cork they cannot confirm is not sent every second.
        let interval = if self.guard_unknown >= GUARD_UNKNOWN_LIMIT {
            CORK_UNSUBSCRIBED
        } else {
            GUARD_INTERVAL
        };
        if self
            .guard_corked_at
            .is_some_and(|at| now.duration_since(at) < interval)
        {
            return;
        }
        let Backend::Pulse { stream, .. } = &mut self.backend else {
            return;
        };
        let Some(corked) = stream.query_server_cork() else {
            return;
        };
        #[cfg(test)]
        TEST_GUARD_LOOKUPS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.guard_checked = now;
        let unknown = stream.server_cork_unknown();
        self.guard_unknown = if unknown { self.guard_unknown + 1 } else { 0 };
        if corked && !unknown {
            if !again {
                self.guard_due = None;
            }
            return;
        }
        self.guard_due = None;
        self.guard_corked_at = Some(now);
        self.guard_corks += 1;
        #[cfg(test)]
        TEST_GUARD_CORKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // The first and then one in 60 of a policy that keeps uncorking.
        if self.guard_corks % 60 == 1 {
            crate::diagnostics::event(format_args!(
                "output corked again while paused reason={reason:?} server={} count={}",
                if unknown { "unknown" } else { "uncorked" },
                self.guard_corks
            ));
        }
        // A failed request is sent again at the next reason; a dead stream
        // fails the next service.
        if let Err(reason) = stream.cork(true) {
            crate::diagnostics::event(format_args!("output cork assert failed: {reason}"));
        }
    }
    /// A natural end's cork, once the sink played what the drain mixed.
    fn deferred_cork(&mut self) {
        if self.cork_at.is_some_and(|at| Instant::now() >= at) {
            self.cork_at = None;
            // The track already ended: a dead stream fails the next service
            // or load rather than this deferred cork.
            if self.set_playing(false).is_err() {
                crate::diagnostics::event(format_args!("output deferred cork failed"));
            }
        }
    }
    /// Cork once what was written has been heard: after the stream's
    /// latency (sink included) and a margin, or [`END_CORK_FALLBACK`] when
    /// it is not known. A cork rewinds what a rewinding sink has not played.
    /// Play before then keeps playing.
    pub fn cork_after_playout(&mut self) {
        if self.corked {
            return;
        }
        let delay = match &self.backend {
            Backend::Pulse { stream, .. } => {
                stream.latency().map_or(END_CORK_FALLBACK, |latency| {
                    latency.min(END_CORK_MAX) + END_CORK_MARGIN
                })
            }
            _ => END_CORK_FALLBACK,
        };
        self.cork_at = Some(Instant::now() + delay);
    }

    pub fn push(&mut self, pcm: &[f32]) -> Result<()> {
        let frames = (pcm.len() / CHANNELS) as u64;
        let corked = self.corked;
        match &mut self.backend {
            Backend::Pulse { stream, .. } => stream
                .write(pcm)
                .map_err(|_| Error::Input("Audio output failed"))?,
            Backend::Fake { .. } => {}
            Backend::Capture {
                capture,
                pending,
                consumed,
            } => {
                if corked {
                    pending.extend_from_slice(pcm);
                } else {
                    let mut captured = lock_capture(capture);
                    if captured.len() < CAPTURE_LIMIT {
                        captured.extend_from_slice(pcm);
                    }
                    *consumed += frames;
                }
            }
        }
        self.frames += frames;
        Ok(())
    }
    /// Uncork (play) or cork (pause) the stream; queued audio is retained.
    pub fn set_playing(&mut self, playing: bool) -> Result<()> {
        if playing {
            // Play within a deferred cork's window keeps playing.
            self.cork_at = None;
        }
        if self.corked != playing {
            return Ok(());
        }
        // Account fake playback up to the transition.
        self.consumed();
        match &mut self.backend {
            Backend::Pulse { stream, .. } => stream
                .cork(!playing)
                .map_err(|_| Error::Input("Audio output is unavailable"))?,
            Backend::Fake { since, .. } => *since = Instant::now(),
            Backend::Capture {
                capture,
                pending,
                consumed,
            } => {
                if playing && !pending.is_empty() {
                    let mut captured = lock_capture(capture);
                    if captured.len() < CAPTURE_LIMIT {
                        captured.extend_from_slice(pending);
                    }
                    *consumed += (pending.len() / CHANNELS) as u64;
                    pending.clear();
                }
            }
        }
        // Only once the request was issued: a failed one leaves `corked`
        // truthful.
        self.corked = !playing;
        self.cork_at = None;
        self.guard_due = None;
        self.guard_unknown = 0;
        // The cork state lookup belongs to the guard while corked and to the
        // stuck watch while playing: a pending one answers the old phase.
        if let Backend::Pulse { stream, .. } = &mut self.backend {
            stream.forget_server_cork();
        }
        if playing {
            self.start_failed_drain_tail();
        }
        crate::diagnostics::event(format_args!("output corked={}", self.corked));
        Ok(())
    }
    /// No more PCM follows: play out the queue, then report `eof`.
    pub fn finish(&mut self) -> Result<()> {
        self.finishing = true;
        if let Backend::Pulse { stream, .. } = &mut self.backend {
            stream
                .drain()
                .map_err(|_| Error::Input("Audio output is unavailable"))?;
        }
        Ok(())
    }
    /// Frames consumed by a simulated sink (submitted for PulseAudio).
    fn consumed(&mut self) -> u64 {
        let corked = self.corked;
        let frames = self.frames;
        #[cfg(test)]
        let suspended = self.suspended;
        #[cfg(not(test))]
        let suspended = false;
        match &mut self.backend {
            Backend::Pulse { .. } => frames,
            Backend::Fake { consumed, since } => {
                if suspended {
                    *since = Instant::now();
                } else if !corked {
                    let now = Instant::now();
                    let elapsed = now.duration_since(*since);
                    let advance = (elapsed.as_nanos() * u128::from(RATE) / 1_000_000_000) as u64;
                    let advance = advance.min(frames - *consumed);
                    if advance > 0 {
                        *consumed += advance;
                        // Keep the sub-frame remainder of elapsed time.
                        *since += std::time::Duration::from_nanos(
                            (u128::from(advance) * 1_000_000_000 / u128::from(RATE)) as u64,
                        );
                    }
                    if *consumed == frames {
                        *since = now;
                    }
                }
                *consumed
            }
            Backend::Capture { consumed, .. } => *consumed,
        }
    }
    /// Audible position in output frames.
    pub fn position(&mut self) -> u64 {
        let raw = match &mut self.backend {
            Backend::Pulse { stream, .. } => stream.played(),
            _ => Some(self.consumed()),
        };
        self.position_clock.observe(raw, self.frames)
    }
    /// Queued (submitted but not yet audible) PCM in bytes.
    pub fn queued_bytes(&mut self) -> u64 {
        let position = self.position();
        self.frames.saturating_sub(position) * super::FRAME_BYTES as u64
    }
    /// Whether the output wants more PCM now. PulseAudio's own flow control
    /// decides for the real sink: a submitted-minus-played estimate drifts
    /// (Bluetooth timing, audio dropped when the stream moves between sinks)
    /// and then starves or deadlocks a prebuffering stream. Test sinks keep
    /// the deterministic `limit` on queued bytes.
    pub fn wants_more(&mut self, limit: u64) -> bool {
        match &self.backend {
            Backend::Pulse { stream, .. } => stream.writable() > 0,
            _ => self.queued_bytes() <= limit,
        }
    }
    /// Uncorked and actually rendering (not prebuffering or underrun).
    pub fn playing(&self) -> bool {
        !self.corked
            && match &self.backend {
                Backend::Pulse { events, .. } => events.running,
                _ => true,
            }
    }
    pub fn corked(&self) -> bool {
        self.corked
    }
    /// Whether the server holds this output's input corked (None while the
    /// answer is pending; simulated sinks are never corked by a server).
    pub fn server_corked(&mut self) -> Option<bool> {
        #[cfg(test)]
        if self.server_corked {
            return Some(true);
        }
        match &mut self.backend {
            Backend::Pulse { stream, .. } => stream.query_server_cork(),
            _ => Some(false),
        }
    }
    /// Drop a pending or answered `server_corked` lookup.
    pub fn forget_server_cork(&mut self) {
        if let Backend::Pulse { stream, .. } = &mut self.backend {
            stream.forget_server_cork();
        }
    }
    /// The sink this output plays to is suspended. An uncorked stream wakes
    /// a sink that suspended while idle, so staying suspended while play is
    /// wanted means the route stopped taking audio.
    pub fn sink_suspended(&self) -> bool {
        #[cfg(test)]
        if self.suspended {
            return true;
        }
        match &self.backend {
            Backend::Pulse { stream, .. } => stream.suspended(),
            _ => false,
        }
    }
    /// Uncorked and run dry: PulseAudio reported an underflow and has not
    /// started again; the real-time fake has nothing queued. The capture
    /// sink consumes instantly, so it never models starvation.
    pub fn starved(&mut self) -> bool {
        if self.corked {
            return false;
        }
        match &self.backend {
            // Audio written since the underflow may still sit below the
            // prebuffer: still a stall (the gate releases it), but not
            // played (see `drained`).
            Backend::Pulse { events, .. } => !events.running && events.underrun,
            Backend::Fake { .. } => self.queued_bytes() == 0,
            Backend::Capture { .. } => false,
        }
    }
    /// After a stall: once the server's queue for this stream is empty,
    /// everything submitted has left it (sink latency aside), so count it as
    /// played. A corked stream's timing would otherwise stay short of a
    /// gapless boundary and never report the transition.
    pub fn settle_drained(&mut self) {
        let drained = match &self.backend {
            Backend::Pulse { stream, .. } => stream.empty(),
            Backend::Fake { .. } | Backend::Capture { .. } => self.queued_bytes() == 0,
        };
        if drained {
            let frames = self.frames;
            self.position_clock.settle(frames);
        }
    }
    /// Start playing what is queued even below the server's prebuffer
    /// (once, after a resume gate). Failure only costs that start, so it
    /// is logged rather than reported.
    pub fn trigger(&mut self) {
        if let Backend::Pulse { stream, events } = &mut self.backend {
            if let Err(reason) = stream.trigger() {
                crate::diagnostics::event(format_args!("output trigger failed: {reason}"));
            }
            events.underrun = stream.underrun();
        }
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    fn no_event(_message: std::fmt::Arguments<'_>) {}

    /// While the submitted frame count never decreases, the reported position
    /// never decreases and never passes what was submitted, whatever the
    /// timing source reports (including resets and missing values).
    #[kani::proof]
    #[kani::stub(crate::diagnostics::event, no_event)]
    fn position_is_monotonic_and_bounded_by_submitted() {
        let mut clock = PositionClock::default();
        let mut submitted: u64 = 0;
        let mut last: u64 = 0;
        for _ in 0..3 {
            let more: u64 = kani::any();
            submitted = submitted.saturating_add(more);
            let position = if kani::any() {
                clock.settle(submitted);
                clock.observe(None, submitted)
            } else {
                clock.observe(kani::any(), submitted)
            };
            assert!(position >= last);
            assert!(position <= submitted);
            last = position;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Play within a deferred cork's window cancels it even when the stream
    /// is already uncorked (no transition).
    #[test]
    fn play_cancels_a_pending_deferred_cork_without_a_transition() {
        let mut desired = true;
        let mut out = Output::new(Sink::Fake, Arc::new(Mutex::new(Vec::new())), &mut None).unwrap();
        out.set_playing(true).unwrap();
        out.cork_at = Some(Instant::now() + Duration::from_millis(1));
        out.set_playing(true).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        out.service(&mut desired).unwrap();
        assert!(
            !out.corked(),
            "Play within the window must cancel the deferred cork"
        );
    }
}
