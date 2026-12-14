use super::{Outgoing, Shared};
use crate::rt::{self, Halt, Halter, Task};
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    future::Future,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc,
    },
    thread,
    time::Duration,
};
use zbus::{OwnedObjectPath, OwnedVariant as OwnedValue};

/// Deadline for any single D-Bus connect, subscribe or method call.
const DEADLINE: Duration = Duration::from_secs(2);
/// Wait before reconnecting an observer whose bus or service failed.
const RECONNECT: Duration = Duration::from_secs(5);
/// MPRIS re-derives its properties at least this often, as a fallback for a
/// change that bypassed the model/transport notifications.
const MPRIS_REFRESH: Duration = Duration::from_secs(1);
/// How long `Platform::drop` lets halted tasks finish their async cleanup
/// (bounded by `DEADLINE`) before aborting them.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(3);

/// Platform observers. D-Bus/network/diagnostic work runs as tasks on the
/// shared runtime; only the libpulse recording subscription keeps a thread.
pub struct Platform {
    stop: Arc<AtomicBool>,
    halter: Halter,
    tasks: Vec<(&'static str, Task)>,
    threads: Vec<thread::JoinHandle<()>>,
    /// MPRIS loop iterations, for wakeup accounting.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) mpris_wakes: Arc<AtomicU64>,
}
impl Drop for Platform {
    fn drop(&mut self) {
        // Joining requires the observers to see stop, even when the owner is
        // unwinding before it could raise the flag itself. All tasks are
        // halted together, so their bounded cleanups overlap.
        self.stop.store(true, Ordering::SeqCst);
        self.halter.halt();
        for (name, task) in self.tasks.drain(..) {
            crate::diagnostics::event(format_args!("shutdown joining {name}"));
            task.finish(SHUTDOWN_GRACE);
            crate::diagnostics::event(format_args!("shutdown joined {name}"));
        }
        for thread in self.threads.drain(..) {
            let name = thread
                .thread()
                .name()
                .unwrap_or("platform-worker")
                .to_owned();
            crate::diagnostics::event(format_args!("shutdown joining {name}"));
            let _ = thread.join();
            crate::diagnostics::event(format_args!("shutdown joined {name}"));
        }
    }
}

/// A D-Bus connection. zbus uses its `tokio` feature, so its internal tasks
/// run on the shared runtime (the caller's context) instead of private
/// executor/reactor threads; dropping the last clone closes the socket.
struct Bus {
    connection: zbus::Connection,
}
impl Bus {
    async fn connect(builder: zbus::connection::Builder<'_>) -> zbus::Result<Self> {
        Ok(Self {
            connection: builder.build().await?,
        })
    }
    async fn system() -> zbus::Result<Self> {
        Self::connect(zbus::connection::Builder::system()).await
    }
}

/// Sleep unless halted first; returns whether the owner halted.
async fn pause(halt: &Halt, duration: Duration) -> bool {
    tokio::select! {
        _ = halt.wait() => true,
        _ = tokio::time::sleep(duration) => halt.halted(),
    }
}

pub fn start(shared: Shared, events: mpsc::Sender<Outgoing>) -> Platform {
    let halter = rt::halter();
    let mut tasks = Vec::new();
    let mut threads = Vec::new();
    let recording = shared.clone();
    // libpulse's mainloop is blocking and stays on its own thread.
    if let Ok(worker) = thread::Builder::new()
        .name("plexfreq-recording".into())
        .spawn(move || {
            let mut previous = None;
            while !recording.stop.load(std::sync::atomic::Ordering::SeqCst) {
                let result = super::pulse::watch_recording(&recording.stop, |active| {
                    if previous != Some(active) {
                        crate::diagnostics::event(format_args!(
                            "microphone recording active={active}"
                        ));
                        let result = crate::mutex_lock(&recording.audio)
                            .as_ref()
                            .map(|audio| audio.recording(active));
                        crate::diagnostics::event(format_args!(
                            "recording hold active={active} accepted={}",
                            matches!(result, Some(Ok(())))
                        ));
                        if matches!(result, Some(Ok(()))) {
                            previous = Some(active);
                        }
                    }
                });
                if let Err(reason) = result {
                    if recording.stop.load(std::sync::atomic::Ordering::SeqCst) {
                        break;
                    }
                    crate::diagnostics::event(format_args!(
                        "recording observer unavailable reason={reason}"
                    ));
                }
                for _ in 0..50 {
                    if recording.stop.load(std::sync::atomic::Ordering::SeqCst) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(100));
                }
            }
        })
    {
        threads.push(worker);
    }
    tasks.push((
        "bluetooth observer",
        rt::spawn(bluetooth_observer(shared.clone(), halter.subscribe())),
    ));
    tasks.push((
        "network observer",
        rt::spawn(network_observer(shared.clone(), halter.subscribe())),
    ));
    if crate::diagnostics::enabled() {
        tasks.push((
            "diagnostic heartbeat",
            rt::spawn(heartbeat(shared.clone(), halter.subscribe())),
        ));
    }
    let mpris_wakes = Arc::new(AtomicU64::new(0));
    tasks.push((
        "MPRIS",
        rt::spawn(mpris(
            shared.clone(),
            events,
            halter.subscribe(),
            mpris_wakes.clone(),
        )),
    ));
    Platform {
        stop: shared.stop.clone(),
        halter,
        tasks,
        threads,
        mpris_wakes,
    }
}

async fn bluetooth_observer(bluetooth: Shared, halt: Halt) {
    let mut policy = crate::bluetooth::PausePolicy::default();
    let mut previous_facts = None;
    let mut observe = |facts| {
        let snapshot = bluetooth.playback();
        if facts != previous_facts {
            log_bluetooth(&facts, "change");
            previous_facts = facts.clone();
        }
        // An idle link (the remote end paused or handed over, or the sink
        // released it): a suspended sink is expected, not a stuck output.
        // Stored on every observation so a replaced engine learns it too.
        let idle = facts
            .as_ref()
            .is_some_and(|f| f.idle_transports > 0 && f.active_transports == 0);
        if let Some(audio) = crate::mutex_lock(&bluetooth.audio).as_ref() {
            audio.route_idle(idle);
        }
        if policy.observe(facts, snapshot.loaded) {
            let result = bluetooth.send(json!({"op":"audio_pause"}));
            crate::diagnostics::event(format_args!(
                "Bluetooth disconnect auto-pause occurrence={} accepted={}",
                snapshot.id,
                result.is_ok()
            ));
        }
    };
    while !halt.halted() {
        let watched = watch(
            &halt,
            bluetooth_rules(),
            DEADLINE,
            Duration::from_secs(2),
            |connection| async move { bluetooth_query(&connection).await },
            &mut observe,
        );
        if let Err(reason) = watched.await {
            crate::diagnostics::event(format_args!(
                "Bluetooth observer unavailable reason={reason}"
            ));
            observe(None);
        }
        if pause(&halt, RECONNECT).await {
            break;
        }
    }
}

async fn network_observer(network: Shared, halt: Halt) {
    let mut previous = None;
    let mut unavailable = false;
    let mut observe = |facts: Option<NetworkFacts>| {
        // Unanswered facts are unknown, not offline: reporting them as
        // disconnected would force cache-only playback and skip
        // timelines. Keep the last known state (initially unknown).
        let Some(facts) = facts else {
            if !unavailable {
                crate::diagnostics::event(format_args!(
                    "network facts unavailable (not treated as offline)"
                ));
                unavailable = true;
            }
            return;
        };
        unavailable = false;
        if previous != Some(facts) {
            crate::diagnostics::event(format_args!(
                "network change wifi={} cellular={} online={}",
                facts.wifi, facts.cellular, facts.online
            ));
            network.hint_network(facts.wifi);
            let sent = network.send(json!({"op":"network_state","wifi":facts.wifi,
                "cellular":facts.cellular,"online":facts.online,"live_hint":true}));
            // A request refused by a full queue is retried on the next
            // observation (signal or refresh) instead of being deduplicated.
            if sent.is_ok() {
                previous = Some(facts);
            }
        }
    };
    while !halt.halted() {
        // ConnMan and NetworkManager signal changes; the refresh is
        // only a fallback for a missed or unsubscribed signal.
        let watched = watch(
            &halt,
            network_rules(),
            NETWORK_DEADLINE,
            Duration::from_secs(15),
            network_query,
            &mut observe,
        );
        if let Err(reason) = watched.await {
            crate::diagnostics::event(format_args!("network observer unavailable reason={reason}"));
            observe(None);
        }
        if pause(&halt, RECONNECT).await {
            break;
        }
    }
}

/// Persistent-log heartbeat: transport state, load, BlueZ and PulseAudio
/// facts every 10 s while playing (60 s idle), and immediately on a transport
/// state change, which arrives as an audio change notification.
async fn heartbeat(diagnostic: Shared, halt: Halt) {
    let connection = match tokio::time::timeout(DEADLINE, Bus::system()).await {
        Ok(Ok(bus)) => Some(bus),
        _ => None,
    };
    let mut changes = diagnostic.audio_changes();
    let key = |s: &crate::audio::Snapshot| {
        (
            s.id,
            s.playing,
            s.buffering,
            s.paused,
            s.loaded,
            s.failed,
            s.intent,
        )
    };
    while !halt.halted() {
        let state = diagnostic.playback();
        let load: Vec<f64> = std::fs::read_to_string("/proc/loadavg")
            .unwrap_or_default()
            .split_whitespace()
            .take(3)
            .filter_map(|s| s.parse().ok())
            .collect();
        crate::diagnostics::event(format_args!("platform heartbeat occurrence={} playing={} buffering={} paused={} loaded={} position_ms={} load={load:?}",
            state.id, state.playing, state.buffering, state.paused, state.loaded, state.position));
        let facts = match &connection {
            // The diagnostic task must not reintroduce an unbounded BlueZ wait
            // during the same outage that the live observer handles safely.
            Some(bus) => tokio::time::timeout(DEADLINE, bluetooth_query(&bus.connection))
                .await
                .ok()
                .and_then(Result::ok),
            None => None,
        };
        log_bluetooth(&facts, "heartbeat");
        // libpulse is blocking; its sample is bounded and checks `stop`.
        let stop = diagnostic.stop.clone();
        match rt::unblock(move || super::pulse::snapshot(&stop)).await {
            Ok(snapshot) => {
                crate::diagnostics::event(format_args!("PulseAudio {}", snapshot.streams()));
                crate::diagnostics::event(format_args!("PulseAudio routes {}", snapshot.routes()));
            }
            Err(reason) => crate::diagnostics::event(format_args!(
                "PulseAudio snapshot unavailable backend=libpulse reason={reason}"
            )),
        }
        let period = Duration::from_secs(if state.playing || state.buffering {
            10
        } else {
            60
        });
        let next = tokio::time::sleep(period);
        tokio::pin!(next);
        loop {
            if changes.is_none() {
                changes = diagnostic.audio_changes();
            }
            tokio::select! {
                _ = halt.wait() => return,
                _ = &mut next => break,
                _ = rt::changed(&mut changes) => {
                    if key(&diagnostic.playback()) != key(&state) {
                        break;
                    }
                }
            }
        }
    }
}

/// Below this position the Metadata reset of an AVRCP bridge is negligible:
/// a track start needs no Seeked resync.
const RESYNC_MIN_MS: u64 = 1000;
/// Properties of `current` that differ from `emitted`, and names `emitted`
/// had that `current` lacks (PropertiesChanged `invalidated`).
fn property_delta<'a>(
    emitted: &HashMap<&'static str, OwnedValue>,
    current: &'a HashMap<&'static str, OwnedValue>,
) -> (HashMap<&'static str, &'a OwnedValue>, Vec<&'static str>) {
    let changed = current
        .iter()
        .filter(|(name, value)| emitted.get(*name) != Some(*value))
        .map(|(name, value)| (*name, value))
        .collect();
    let mut invalidated: Vec<_> = emitted
        .keys()
        .filter(|name| !current.contains_key(*name))
        .copied()
        .collect();
    invalidated.sort_unstable();
    (changed, invalidated)
}
/// MPRIS service. Properties are re-derived when the audio transport, the
/// presented model or a seek notifies, with a 1 s fallback refresh; position
/// alone never wakes it (clients read Position on demand). PropertiesChanged
/// carries only the properties that changed: AVRCP bridges treat any Metadata as
/// a track change.
async fn mpris(bus: Shared, events: mpsc::Sender<Outgoing>, halt: Halt, wakes: Arc<AtomicU64>) {
    let path = "/org/mpris/MediaPlayer2";
    // zbus 6 requests names with ALLOW_REPLACEMENT by default; keep the name
    // exclusive so another process cannot silently take the media controls.
    let builder = zbus::connection::Builder::session()
        .allow_name_replacements(false)
        .name("org.mpris.MediaPlayer2.plexfreq")
        .serve_at(path, Root { events })
        .serve_at(
            path,
            Player {
                shared: bus.clone(),
            },
        );
    let connection = tokio::select! {
        _ = halt.wait() => return,
        connection = Bus::connect(builder) => connection,
    };
    let Ok(connection) = connection else {
        return;
    };
    let mut model = bus.revisions();
    let mut audio = bus.audio_changes();
    let mut previous = Value::Null;
    // Last successfully emitted properties: PropertiesChanged carries only
    // what differs from them.
    let mut emitted = HashMap::new();
    // Occurrence whose Metadata was sent and still needs a position resync.
    let mut resync: Option<u64> = None;
    loop {
        wakes.fetch_add(1, Ordering::Relaxed);
        if audio.is_none() {
            audio = bus.audio_changes();
        }
        model.borrow_and_update();
        if let Some(audio) = audio.as_mut() {
            audio.borrow_and_update();
        }
        let seeks: Vec<i64> = crate::mutex_lock(&bus.seeks).drain(..).collect();
        for position in seeks {
            let _ = connection
                .connection
                .emit_signal(
                    None::<&str>,
                    path,
                    "org.mpris.MediaPlayer2.Player",
                    "Seeked",
                    &(position,),
                )
                .await;
        }
        let state = bus.playback();
        let changed = {
            let model = crate::mutex_lock(&bus.model);
            json!({"playing":state.playing,"paused":state.paused,"loaded":state.loaded,"intent":state.intent,"failed":state.failed,"volume":state.volume,"seekable":state.seekable,"id":state.id,"track":model["track"],"loop":model["queue"]["repeat"],"shuffle":model["queue"]["shuffled"],"queueLength":model["queue"]["items"].as_array().map_or(0,Vec::len),"current":model["queue"]["current"]})
        };
        if changed != previous {
            let current = Player {
                shared: bus.clone(),
            }
            .changed_properties(&state);
            let (properties, invalidated) = property_delta(&emitted, &current);
            // Baselines advance only once the signal is sent, so a failed
            // emission is retried by the next pass (at the latest the 1 s
            // fallback) instead of being lost.
            let sent = properties.is_empty() && invalidated.is_empty()
                || connection
                    .connection
                    .emit_signal(
                        None::<&str>,
                        path,
                        "org.freedesktop.DBus.Properties",
                        "PropertiesChanged",
                        &("org.mpris.MediaPlayer2.Player", &properties, &invalidated),
                    )
                    .await
                    .is_ok();
            if sent {
                if properties.contains_key("Metadata") {
                    resync = Some(state.id);
                }
                drop(properties);
                emitted = current;
                previous = changed;
            }
        }
        // BlueZ's AVRCP bridge (mpris-proxy) restarts its position at zero on
        // every Metadata it receives; send the real position after it. Only
        // for the occurrence the Metadata named, once the presented model has
        // caught up with it; a newer occurrence emits its own Metadata.
        if let Some(id) = resync {
            let now = bus.playback();
            let shown = crate::mutex_lock(&bus.presented).shown;
            // A newer or unloaded occurrence ends it; a lagging model waits.
            let done = now.id != id
                || !now.loaded
                || shown == id
                    && (now.position < RESYNC_MIN_MS
                        || connection
                            .connection
                            .emit_signal(
                                None::<&str>,
                                path,
                                "org.mpris.MediaPlayer2.Player",
                                "Seeked",
                                &(mpris_micros(now.position),),
                            )
                            .await
                            .is_ok());
            if done {
                resync = None;
            }
        }
        tokio::select! {
            _ = halt.wait() => break,
            _ = model.changed() => {},
            _ = rt::changed(&mut audio) => {},
            _ = tokio::time::sleep(MPRIS_REFRESH) => {},
        }
    }
}
type Objects = HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>>;
/// Per-stream signal queue bound (zbus requires a non-zero size).
const SIGNAL_QUEUE: Option<std::num::NonZeroUsize> = std::num::NonZeroUsize::new(64);
/// Bounded D-Bus observer shared by the BlueZ and network tasks. Every
/// connect/subscribe/query has a deadline and every wait also selects on
/// `halt`, so neither a silent service nor a signal flood can delay shutdown.
/// `query` is bounded by `deadline` and repeated after any matching signal, or
/// after `refresh`. A failed or late query is observed as `None` (unknown).
async fn watch<T, F>(
    halt: &Halt,
    rules: Vec<zbus::MatchRule<'static>>,
    deadline: Duration,
    refresh: Duration,
    query: impl Fn(zbus::Connection) -> F,
    mut observe: impl FnMut(Option<T>),
) -> Result<(), &'static str>
where
    F: Future<Output = zbus::Result<T>>,
{
    let bus = tokio::select! {
        _ = halt.wait() => return Ok(()),
        bus = tokio::time::timeout(DEADLINE, Bus::system()) => bus,
    }
    .map_err(|_| "connect timeout")?
    .map_err(|_| "connect failed")?;
    let connection = bus.connection.clone();
    let mut streams = Vec::new();
    let mut result = Ok(());
    for rule in rules {
        match tokio::time::timeout(
            DEADLINE,
            zbus::MessageStream::for_match_rule(rule, &connection, SIGNAL_QUEUE),
        )
        .await
        {
            Ok(Ok(stream)) => streams.push(stream),
            Ok(Err(_)) => result = Err("subscribe failed"),
            Err(_) => result = Err("subscribe timeout"),
        }
        if result.is_err() {
            break;
        }
    }
    // Poll the streams themselves. A zbus MessageStream clone is a separate
    // queue receiver: keeping un-polled originals around fills their 64-message
    // queues on the first signal burst, which blocks the socket reader and
    // with it every later query reply (facts then stay unknown forever).
    let mut signals = futures_util::stream::select_all(streams);
    if result.is_ok() {
        result = async {
            // Always drain signals concurrently with RPCs. zbus's socket reader
            // otherwise blocks on a full signal queue before delivering the reply.
            while !halt.halted() {
                let reply = tokio::time::timeout(deadline, query(connection.clone()));
                tokio::pin!(reply);
                let mut dirty = false;
                loop {
                    tokio::select! {
                        _ = halt.wait() => return Ok(()),
                        facts = &mut reply => {
                            observe(facts.ok().and_then(Result::ok));
                            break;
                        }
                        signal = signals.next() => {
                            if !matches!(signal, Some(Ok(_))) { return Err("signal connection lost"); }
                            dirty = true;
                        }
                    }
                }
                if dirty {
                    continue;
                }
                tokio::select! {
                    _ = halt.wait() => return Ok(()),
                    signal = signals.next() => {
                        if !matches!(signal, Some(Ok(_))) { return Err("signal connection lost"); }
                    }
                    _ = tokio::time::sleep(refresh) => {},
                }
            }
            Ok(())
        }
        .await;
    }
    // Dropping a stream only queues its RemoveMatch and releases its receiver
    // at once, so no undrained queue can hold the reader; closing the
    // connection removes any remaining bus-side match rules anyway.
    drop(signals);
    drop(connection);
    drop(bus);
    result
}
fn signal_rule<'a>(
    sender: &'a str,
    narrow: impl FnOnce(zbus::match_rule::Builder<'a>) -> zbus::match_rule::Builder<'a>,
) -> Option<zbus::MatchRule<'a>> {
    let builder = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(sender);
    narrow(builder).build().ok()
}
fn bluetooth_rules() -> Vec<zbus::MatchRule<'static>> {
    signal_rule("org.bluez", |b| b).into_iter().collect()
}
fn network_rules() -> Vec<zbus::MatchRule<'static>> {
    // ConnMan reports default-route/state changes on its Manager (ServicesChanged,
    // PropertyChanged); NetworkManager on its root object's PropertiesChanged.
    [
        signal_rule("net.connman", |b| b.interface("net.connman.Manager")),
        signal_rule("org.freedesktop.NetworkManager", |b| {
            b.path("/org/freedesktop/NetworkManager")
                .interface("org.freedesktop.DBus.Properties")
        }),
    ]
    .into_iter()
    .flatten()
    .collect()
}
async fn proxy<'a>(
    connection: &zbus::Connection,
    destination: &'a str,
    path: &'a str,
    interface: &'a str,
) -> zbus::Result<zbus::Proxy<'a>> {
    zbus::proxy::Builder::new(connection)
        .destination(destination)
        .path(path)
        .interface(interface)
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
}
async fn bluetooth_query(connection: &zbus::Connection) -> zbus::Result<crate::bluetooth::Facts> {
    let proxy = proxy(
        connection,
        "org.bluez",
        "/",
        "org.freedesktop.DBus.ObjectManager",
    )
    .await?;
    let objects: Objects = proxy.call("GetManagedObjects", &()).await?;
    Ok(bluetooth_objects(objects))
}
fn bluetooth_objects(objects: Objects) -> crate::bluetooth::Facts {
    let mut facts = crate::bluetooth::Facts::default();
    for (path, interfaces) in &objects {
        if let Some(device) = interfaces.get("org.bluez.Device1") {
            let connected = device
                .get("Connected")
                .and_then(|v| bool::try_from(v).ok())
                .unwrap_or(false);
            let uuids = device
                .get("UUIDs")
                .and_then(|v| v.try_clone().ok())
                .and_then(|v| Vec::<String>::try_from(v).ok())
                .unwrap_or_default();
            if connected && uuids.iter().any(|uuid| crate::bluetooth::audio_uuid(uuid)) {
                facts.connected.insert(path.to_string());
            }
        }
        if let Some(transport) = interfaces.get("org.bluez.MediaTransport1") {
            let state = transport
                .get("State")
                .and_then(|v| <&str>::try_from(v).ok());
            match state {
                Some("idle") => facts.idle_transports += 1,
                Some("pending") => facts.pending_transports += 1,
                Some("active") => facts.active_transports += 1,
                _ => {}
            }
            let active = state.is_some_and(|state| matches!(state, "active" | "pending"));
            if let Some(device) = transport
                .get("Device")
                .and_then(|v| v.try_clone().ok())
                .and_then(|v| OwnedObjectPath::try_from(v).ok())
            {
                facts.transports.insert(device.to_string());
                if active {
                    facts.active.insert(device.to_string());
                }
            }
        }
    }
    facts
}

fn log_bluetooth(facts: &Option<crate::bluetooth::Facts>, reason: &str) {
    match facts {
        Some(facts) => crate::diagnostics::event(format_args!("Bluetooth {reason} audio_connected={} tracked_active={} transports_idle={} pending={} active={}",
            facts.connected.len(), facts.active.len(), facts.idle_transports, facts.pending_transports, facts.active_transports)),
        None => crate::diagnostics::event(format_args!("Bluetooth {reason} facts unavailable (not treated as disconnect)")),
    }
}
/// D-Bus address variables are process-global: serialize fixtures using them.
#[cfg(test)]
static BUS_ENV: std::sync::Mutex<()> = std::sync::Mutex::new(());
/// Points the libpulse observers (recording subscription, diagnostic
/// snapshot) at a socket that does not exist, so a fixture behaves the same
/// whether or not the host runs PulseAudio/PipeWire with active recordings.
/// Process-global like the bus variables: hold `BUS_ENV` while it lives.
#[cfg(test)]
pub(crate) struct IsolatedPulse {
    saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
    _runtime: tempfile::TempDir,
}
#[cfg(test)]
impl IsolatedPulse {
    pub(crate) fn new() -> Self {
        let runtime = tempfile::tempdir().unwrap();
        let keys = ["XDG_RUNTIME_DIR", "PULSE_SERVER"];
        let saved = keys
            .into_iter()
            .map(|key| (key, std::env::var_os(key)))
            .collect();
        std::env::set_var("XDG_RUNTIME_DIR", runtime.path());
        std::env::set_var(
            "PULSE_SERVER",
            format!("unix:{}", runtime.path().join("pulse/native").display()),
        );
        // Both libpulse paths now fail fast instead of reaching the host.
        assert!(super::pulse::snapshot(&AtomicBool::new(false)).is_err());
        Self {
            saved,
            _runtime: runtime,
        }
    }
}
#[cfg(test)]
impl Drop for IsolatedPulse {
    fn drop(&mut self) {
        for (key, value) in self.saved.drain(..) {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
}
#[cfg(test)]
/// Test fixtures build their connections inside `zbus::block_on` on test
/// threads, so they run on zbus's own runtime rather than `plexfreq-rt`, apart
/// from the code under test. That runtime only progresses while some thread is
/// inside `zbus::block_on`, so fixture services would never answer between
/// calls. Keep it driven.
pub(crate) fn drive_blocking_zbus() {
    static DRIVER: std::sync::Once = std::sync::Once::new();
    DRIVER.call_once(|| {
        std::thread::spawn(|| zbus::block_on(std::future::pending::<()>()));
    });
}

#[cfg(test)]
mod bluetooth_tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Write},
        sync::atomic::AtomicUsize,
        time::Instant,
    };
    struct Manager {
        connected: Arc<AtomicBool>,
        transport: Arc<AtomicBool>,
        stalled: Arc<AtomicBool>,
        reads: Arc<AtomicUsize>,
    }
    #[zbus::interface(name = "org.freedesktop.DBus.ObjectManager")]
    impl Manager {
        async fn get_managed_objects(
            &self,
        ) -> HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            if self.stalled.load(Ordering::SeqCst) {
                futures_util::future::pending::<()>().await;
            }
            let properties = HashMap::from([
                (
                    "Connected".into(),
                    OwnedValue::from(self.connected.load(Ordering::SeqCst)),
                ),
                (
                    "UUIDs".into(),
                    OwnedValue::try_from(zbus::Variant::from(vec![
                        "0000110b-0000-1000-8000-00805f9b34fb".to_string(),
                    ]))
                    .unwrap(),
                ),
            ]);
            let mut objects = HashMap::from([(
                OwnedObjectPath::try_from("/org/bluez/hci0/dev_fixture").unwrap(),
                HashMap::from([("org.bluez.Device1".into(), properties)]),
            )]);
            if self.transport.load(Ordering::SeqCst) {
                objects.insert(
                    OwnedObjectPath::try_from("/org/bluez/hci0/dev_fixture/fd0").unwrap(),
                    HashMap::from([(
                        "org.bluez.MediaTransport1".into(),
                        HashMap::from([
                            (
                                "Device".into(),
                                OwnedValue::try_from(zbus::Variant::from(
                                    OwnedObjectPath::try_from("/org/bluez/hci0/dev_fixture")
                                        .unwrap(),
                                ))
                                .unwrap(),
                            ),
                            (
                                "State".into(),
                                OwnedValue::try_from(zbus::Variant::from("idle")).unwrap(),
                            ),
                        ]),
                    )]),
                );
            }
            objects
        }
    }
    struct Bus(std::process::Child);
    impl Drop for Bus {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    struct Environment(Vec<(&'static str, Option<std::ffi::OsString>)>);
    impl Drop for Environment {
        fn drop(&mut self) {
            for (key, value) in self.0.drain(..) {
                if let Some(value) = value {
                    std::env::set_var(key, value)
                } else {
                    std::env::remove_var(key)
                }
            }
        }
    }
    #[test]
    fn bluez_disconnect_signal_pauses_audio_even_with_a_full_metadata_queue() {
        let _serial = BUS_ENV.lock().unwrap_or_else(|p| p.into_inner());
        // A host recording stream would hold (pause) the fixture's audio
        // through the recording observer; never consult the host's server.
        let _pulse = IsolatedPulse::new();
        let mut process = std::process::Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("dbus-daemon fixture is required");
        let mut address = String::new();
        BufReader::new(process.stdout.take().unwrap())
            .read_line(&mut address)
            .unwrap();
        let _bus = Bus(process);
        let address = address.trim();
        let _environment = Environment(
            ["DBUS_SYSTEM_BUS_ADDRESS", "DBUS_SESSION_BUS_ADDRESS"]
                .into_iter()
                .map(|key| (key, std::env::var_os(key)))
                .collect(),
        );
        for key in ["DBUS_SYSTEM_BUS_ADDRESS", "DBUS_SESSION_BUS_ADDRESS"] {
            std::env::set_var(key, address);
        }
        let connected = Arc::new(AtomicBool::new(true));
        let transport = Arc::new(AtomicBool::new(true));
        let stalled = Arc::new(AtomicBool::new(false));
        let reads = Arc::new(AtomicUsize::new(0));
        drive_blocking_zbus();
        let service = zbus::block_on(
            zbus::connection::Builder::address(address)
                .name("org.bluez")
                .serve_at(
                    "/",
                    Manager {
                        connected: connected.clone(),
                        transport: transport.clone(),
                        stalled: stalled.clone(),
                        reads: reads.clone(),
                    },
                )
                .build(),
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fixture.wav");
        let frames = 480000u32;
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(b"RIFF").unwrap();
        file.write_all(&(36 + frames * 2).to_le_bytes()).unwrap();
        file.write_all(b"WAVEfmt ").unwrap();
        file.write_all(&16u32.to_le_bytes()).unwrap();
        file.write_all(&1u16.to_le_bytes()).unwrap();
        file.write_all(&1u16.to_le_bytes()).unwrap();
        file.write_all(&48000u32.to_le_bytes()).unwrap();
        file.write_all(&96000u32.to_le_bytes()).unwrap();
        file.write_all(&2u16.to_le_bytes()).unwrap();
        file.write_all(&16u16.to_le_bytes()).unwrap();
        file.write_all(b"data").unwrap();
        file.write_all(&(frames * 2).to_le_bytes()).unwrap();
        file.set_len(44 + u64::from(frames) * 2).unwrap();
        drop(file);
        let engine = crate::audio::Engine::new(crate::audio::Sink::Fake).unwrap();
        engine
            .handle
            .load(
                crate::audio::Source {
                    id: 1,
                    url: url::Url::from_file_path(path).unwrap().into(),
                    duration: 10000,
                    ..Default::default()
                },
                false,
            )
            .unwrap();
        let (requests, _receiver) = mpsc::sync_channel(1);
        requests
            .try_send(crate::runtime::WorkerMsg::Shutdown)
            .unwrap();
        let shared = Shared::new(requests, json!({"track":null,"queue":{"items":[]}}));
        *crate::mutex_lock(&shared.audio) = Some(engine.handle.clone());
        shared.foreground.store(1, Ordering::SeqCst);
        let (events, _output) = mpsc::channel();
        let platform = start(shared.clone(), events);
        let end = Instant::now() + Duration::from_secs(5);
        while !engine.handle.snapshot().playing || reads.load(Ordering::SeqCst) == 0 {
            assert!(Instant::now() < end);
            thread::sleep(Duration::from_millis(10));
        }
        thread::sleep(Duration::from_millis(30));
        // A reconnect burst (RSSI, UUIDs, transport states…) of more than the
        // 64-message subscription queue must not wedge the observer: every
        // queue on the connection has to be drained, or zbus's socket reader
        // stops delivering query replies and disconnects are never seen.
        for rssi in 0..200i16 {
            zbus::block_on(service.emit_signal(
                None::<&str>,
                "/org/bluez/hci0/dev_fixture",
                "org.freedesktop.DBus.Properties",
                "PropertiesChanged",
                &(
                    "org.bluez.Device1",
                    HashMap::from([("RSSI", -rssi)]),
                    Vec::<String>::new(),
                ),
            ))
            .unwrap();
        }
        thread::sleep(Duration::from_millis(300));
        // Profile removal must pause even while Device1 remains connected.
        transport.store(false, Ordering::SeqCst);
        zbus::block_on(service.emit_signal(
            None::<&str>,
            "/",
            "org.freedesktop.DBus.ObjectManager",
            "InterfacesRemoved",
            &(
                OwnedObjectPath::try_from("/org/bluez/hci0/dev_fixture/fd0").unwrap(),
                vec!["org.bluez.MediaTransport1"],
            ),
        ))
        .unwrap();
        let end = Instant::now() + Duration::from_secs(3);
        while !engine.handle.snapshot().paused {
            assert!(
                Instant::now() < end,
                "Audio profile removal did not pause audio"
            );
            thread::sleep(Duration::from_millis(10));
        }
        assert!(connected.load(Ordering::SeqCst));
        // Restore the profile and explicitly resume for the separate full-device test.
        transport.store(true, Ordering::SeqCst);
        zbus::block_on(service.emit_signal(
            None::<&str>,
            "/org/bluez/hci0/dev_fixture",
            "org.freedesktop.DBus.Properties",
            "PropertiesChanged",
            &(
                "org.bluez.Device1",
                HashMap::from([("Connected", true)]),
                Vec::<String>::new(),
            ),
        ))
        .unwrap();
        thread::sleep(Duration::from_millis(100));
        assert!(engine.handle.snapshot().paused);
        engine.handle.play().unwrap();
        let end = Instant::now() + Duration::from_secs(3);
        while !engine.handle.snapshot().playing {
            assert!(Instant::now() < end);
            thread::sleep(Duration::from_millis(10));
        }
        connected.store(false, Ordering::SeqCst);
        zbus::block_on(service.emit_signal(
            None::<&str>,
            "/org/bluez/hci0/dev_fixture",
            "org.freedesktop.DBus.Properties",
            "PropertiesChanged",
            &(
                "org.bluez.Device1",
                HashMap::from([("Connected", false)]),
                Vec::<String>::new(),
            ),
        ))
        .unwrap();
        let end = Instant::now() + Duration::from_secs(3);
        while !engine.handle.snapshot().paused {
            assert!(
                Instant::now() < end,
                "Bluetooth disconnect did not pause audio"
            );
            thread::sleep(Duration::from_millis(10));
        }
        assert!(shared.busy());
        assert!(!crate::mutex_lock(&shared.checkpoint_overflow).is_empty());
        // A silent RPC plus more signals than the 64-message subscription cap
        // used to block the socket reader and then shutdown's RemoveMatch reply.
        stalled.store(true, Ordering::SeqCst);
        let before = reads.load(Ordering::SeqCst);
        zbus::block_on(service.emit_signal(
            None::<&str>,
            "/org/bluez/hci0/dev_fixture",
            "org.freedesktop.DBus.Properties",
            "PropertiesChanged",
            &(
                "org.bluez.Device1",
                HashMap::from([("Connected", false)]),
                Vec::<String>::new(),
            ),
        ))
        .unwrap();
        let end = Instant::now() + Duration::from_secs(3);
        while reads.load(Ordering::SeqCst) == before {
            assert!(Instant::now() < end);
            thread::sleep(Duration::from_millis(10));
        }
        for _ in 0..512 {
            zbus::block_on(service.emit_signal(
                None::<&str>,
                "/org/bluez/hci0/dev_fixture",
                "org.freedesktop.DBus.Properties",
                "PropertiesChanged",
                &(
                    "org.bluez.Device1",
                    HashMap::from([("Connected", false)]),
                    Vec::<String>::new(),
                ),
            ))
            .unwrap();
        }
        let end = Instant::now() + Duration::from_secs(3);
        while reads.load(Ordering::SeqCst) <= before + 1 {
            assert!(
                Instant::now() < end,
                "Silent BlueZ query did not time out and reconcile queued signals"
            );
            thread::sleep(Duration::from_millis(10));
        }
        let shutdown = Instant::now();
        shared.stop.store(true, Ordering::SeqCst);
        drop(platform);
        assert!(
            shutdown.elapsed() < Duration::from_secs(3),
            "Stalled BlueZ RPC/signal flood blocked shutdown"
        );
        drop(service);
        drop(engine);
    }
}
/// Room for a silent ConnMan's deadline plus the NetworkManager fallback.
const NETWORK_DEADLINE: Duration = Duration::from_secs(5);
type Services = Vec<(OwnedObjectPath, HashMap<String, OwnedValue>)>;
/// The default route's kind: Wi-Fi (download policy), cellular (streaming
/// quality) and whether it is up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct NetworkFacts {
    wifi: bool,
    cellular: bool,
    online: bool,
}
async fn network_query(connection: zbus::Connection) -> zbus::Result<NetworkFacts> {
    let connman = async {
        proxy(&connection, "net.connman", "/", "net.connman.Manager")
            .await?
            .call::<_, _, Services>("GetServices", &())
            .await
    };
    // Bounded separately so a hung ConnMan cannot hide NetworkManager facts.
    if let Ok(Ok(services)) = tokio::time::timeout(DEADLINE, connman).await {
        return Ok(connman_facts(&services));
    }
    let manager = async {
        let proxy = proxy(
            &connection,
            "org.freedesktop.NetworkManager",
            "/org/freedesktop/NetworkManager",
            "org.freedesktop.NetworkManager",
        )
        .await?;
        let kind: String = proxy.get_property("PrimaryConnectionType").await?;
        let state: u32 = proxy.get_property("State").await?;
        Ok(manager_facts(&kind, state))
    };
    tokio::time::timeout(DEADLINE, manager)
        .await
        .map_err(|_| zbus::Error::Failure("NetworkManager query timed out".into()))?
}
/// NetworkManager's primary connection. A VPN primary hides the link
/// underneath: it counts as neither Wi-Fi nor cellular.
fn manager_facts(kind: &str, state: u32) -> NetworkFacts {
    NetworkFacts {
        wifi: kind == "802-11-wireless",
        cellular: matches!(kind, "gsm" | "cdma"),
        online: state >= 50,
    }
}
fn connman_facts(services: &Services) -> NetworkFacts {
    // ConnMan returns favourite-first: the first ready/online service is the
    // default route. wifi_only must reflect that primary route, not any
    // secondary interface, otherwise downloads could run over cellular while a
    // dormant wifi service is also listed. A VPN is carried by the next one.
    let text = |properties: &HashMap<String, OwnedValue>, key: &str| {
        properties
            .get(key)
            .and_then(|v| <&str>::try_from(v).ok())
            .unwrap_or("")
            .to_owned()
    };
    let mut online = false;
    for (_, properties) in services {
        if matches!(text(properties, "State").as_str(), "ready" | "online") {
            online = true;
            let kind = text(properties, "Type");
            if kind == "vpn" {
                continue;
            }
            return NetworkFacts {
                wifi: kind == "wifi",
                cellular: kind == "cellular",
                online: true,
            };
        }
    }
    NetworkFacts {
        wifi: false,
        cellular: false,
        online,
    }
}
struct Root {
    events: mpsc::Sender<Outgoing>,
}
#[zbus::interface(name = "org.mpris.MediaPlayer2")]
impl Root {
    fn raise(&self) {
        let _ = self.events.send(json!({"kind":"raise"}).into());
    }
    fn quit(&self) {}
    #[zbus(property)]
    fn can_quit(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn can_raise(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn has_track_list(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn identity(&self) -> &str {
        "PlexFreq"
    }
    #[zbus(property)]
    fn desktop_entry(&self) -> &str {
        "harbour-plexfreq"
    }
    #[zbus(property)]
    fn supported_uri_schemes(&self) -> Vec<String> {
        vec![]
    }
    #[zbus(property)]
    fn supported_mime_types(&self) -> Vec<String> {
        vec![]
    }
}
struct Player {
    shared: Shared,
}
impl Player {
    fn command(&self, value: Value) {
        let _ = self.shared.send(value);
    }
    fn track_id(&self) -> OwnedObjectPath {
        Self::occurrence_path(self.shared.playback().id)
    }
    fn occurrence_path(id: u64) -> OwnedObjectPath {
        // Playback ids are numeric, so this path is always valid; fall back to
        // the zero track instead of panicking the DBus thread on corruption.
        OwnedObjectPath::try_from(format!("/org/plexfreq/track/{id}"))
            .or_else(|_| OwnedObjectPath::try_from("/org/plexfreq/track/0"))
            .expect("static MPRIS track path is valid")
    }
    /// Metadata for occurrence `id`, so the track id matches the snapshot the
    /// caller uses for the other properties.
    fn metadata_for(&self, id: u64) -> HashMap<String, OwnedValue> {
        let model = crate::mutex_lock(&self.shared.model);
        let track = &model["track"];
        let mut data = HashMap::new();
        if !track.is_object() {
            return data;
        }
        if let Some(id) = Self::owned(zbus::Variant::from(Self::occurrence_path(id))) {
            data.insert("mpris:trackid".into(), id);
        }
        data.insert(
            "mpris:length".into(),
            OwnedValue::from(mpris_micros(track["duration"].as_u64().unwrap_or(0))),
        );
        for (property, key) in [("xesam:title", "title"), ("xesam:album", "parentTitle")] {
            if let Some(value) = Self::owned(zbus::Variant::from(
                track[key].as_str().unwrap_or("").to_string(),
            )) {
                data.insert(property.into(), value);
            }
        }
        let artist = track["originalTitle"]
            .as_str()
            .filter(|s| !s.is_empty())
            .or_else(|| track["grandparentTitle"].as_str())
            .unwrap_or("");
        if let Some(artists) = Self::owned(zbus::Variant::from(vec![artist.to_string()])) {
            data.insert("xesam:artist".into(), artists);
        }
        if let Some(art) = track["artwork"].as_str().filter(|s| s.starts_with("file:")) {
            if let Some(url) = Self::owned(zbus::Variant::from(art.to_string())) {
                data.insert("mpris:artUrl".into(), url);
            }
        }
        data
    }
    fn owned(value: zbus::Variant<'_>) -> Option<OwnedValue> {
        OwnedValue::try_from(value).ok()
    }
    /// The full PropertiesChanged candidate set for `state` (Position is never
    /// emitted, per MPRIS); the caller sends only the delta.
    fn changed_properties(
        &self,
        state: &crate::audio::Snapshot,
    ) -> HashMap<&'static str, OwnedValue> {
        let mut properties = HashMap::new();
        for (name, value) in [
            ("PlaybackStatus", Self::owned(self.playback_status().into())),
            ("Metadata", Self::owned(self.metadata_for(state.id).into())),
            ("LoopStatus", Self::owned(self.loop_status().into())),
        ] {
            if let Some(value) = value {
                properties.insert(name, value);
            }
        }
        properties.insert("Shuffle", OwnedValue::from(self.shuffle()));
        properties.insert("Volume", OwnedValue::from(state.volume));
        properties.insert("CanPlay", OwnedValue::from(self.can_play()));
        properties.insert("CanPause", OwnedValue::from(self.can_pause()));
        properties.insert("CanGoNext", OwnedValue::from(self.can_go_next()));
        properties.insert("CanGoPrevious", OwnedValue::from(self.can_go_previous()));
        properties.insert("CanSeek", OwnedValue::from(state.seekable));
        properties
    }
}
/// Milliseconds as MPRIS microseconds, saturating at i64::MAX instead of
/// wrapping (`as i64 * 1000` overflows for huge values).
pub(crate) fn mpris_micros(milliseconds: u64) -> i64 {
    i64::try_from(milliseconds)
        .unwrap_or(i64::MAX)
        .saturating_mul(1000)
}
#[zbus::interface(name = "org.mpris.MediaPlayer2.Player")]
impl Player {
    fn next(&self) {
        if self.can_go_next() {
            let _ = self.shared.send_paused(
                json!({"op":"next","automatic":false}),
                !self.shared.playback().intent,
            );
        }
    }
    fn previous(&self) {
        if self.can_go_previous() {
            let _ = self
                .shared
                .send_paused(json!({"op":"previous"}), !self.shared.playback().intent);
        }
    }
    fn play(&self) {
        self.command(json!({"op":"audio_play"}));
    }
    fn pause(&self) {
        self.command(json!({"op":"audio_pause"}));
    }
    fn play_pause(&self) {
        self.command(json!({"op":"audio_toggle"}));
    }
    fn stop(&self) {
        self.command(json!({"op":"audio_stop"}));
    }
    fn seek(&self, offset: i64) {
        // MPRIS: Seek has no effect when CanSeek is false. Past the end means
        // next only when the length is known; zero is an unknown length.
        let state = self.shared.playback();
        if !state.seekable {
            return;
        }
        let position = mpris_micros(state.position).saturating_add(offset);
        if state.duration > 0 && position > mpris_micros(state.duration) {
            self.next();
        } else {
            self.set_position(self.track_id(), position.max(0));
        }
    }
    fn set_position(&self, id: OwnedObjectPath, position: i64) {
        let state = self.shared.playback();
        if state.seekable
            && id == self.track_id()
            && position >= 0
            && position <= mpris_micros(state.duration)
        {
            self.command(json!({"op":"audio_seek","position":position/1000}));
        }
    }
    fn open_uri(&self, _uri: &str) {}
    #[zbus(signal)]
    async fn seeked(
        context: &zbus::object_server::SignalEmitter<'_>,
        position: i64,
    ) -> zbus::Result<()>;
    #[zbus(property)]
    fn playback_status(&self) -> String {
        let state = self.shared.playback();
        // Buffering or recovering a failure keeps the play intent: Playing.
        if state.playing || state.loaded && state.intent && !state.paused {
            "Playing"
        } else if state.paused {
            "Paused"
        } else {
            "Stopped"
        }
        .into()
    }
    #[zbus(property)]
    fn loop_status(&self) -> String {
        use crate::queue::Repeat;
        let repeat = crate::mutex_lock(&self.shared.model)["queue"]["repeat"]
            .as_str()
            .and_then(|mode| mode.parse().ok());
        match repeat {
            Some(Repeat::One) => "Track",
            Some(Repeat::All) => "Playlist",
            Some(Repeat::Off) | None => "None",
        }
        .into()
    }
    #[zbus(property)]
    fn set_loop_status(&self, value: &str) {
        use crate::queue::Repeat;
        let mode = match value {
            "Track" => Repeat::One,
            "Playlist" => Repeat::All,
            "None" => Repeat::Off,
            _ => return,
        };
        self.command(json!({"op":"repeat","mode":mode}));
    }
    #[zbus(property)]
    fn shuffle(&self) -> bool {
        crate::mutex_lock(&self.shared.model)["queue"]["shuffled"]
            .as_bool()
            .unwrap_or(false)
    }
    #[zbus(property)]
    fn set_shuffle(&self, value: bool) {
        self.command(json!({"op":"shuffle","enabled":value}));
    }
    #[zbus(property)]
    fn metadata(&self) -> HashMap<String, OwnedValue> {
        self.metadata_for(self.shared.playback().id)
    }
    #[zbus(property)]
    fn position(&self) -> i64 {
        mpris_micros(self.shared.playback().position)
    }
    #[zbus(property)]
    fn volume(&self) -> f64 {
        self.shared.playback().volume
    }
    #[zbus(property)]
    fn set_volume(&self, value: f64) {
        self.command(json!({"op":"audio_volume","volume":value}));
    }
    #[zbus(property)]
    fn rate(&self) -> f64 {
        1.
    }
    #[zbus(property)]
    fn set_rate(&self, value: f64) {
        if value == 0. {
            self.pause();
        }
    }
    #[zbus(property)]
    fn minimum_rate(&self) -> f64 {
        1.
    }
    #[zbus(property)]
    fn maximum_rate(&self) -> f64 {
        1.
    }
    #[zbus(property)]
    fn can_play(&self) -> bool {
        crate::mutex_lock(&self.shared.model)["queue"]["items"]
            .as_array()
            .is_some_and(|a| !a.is_empty())
    }
    #[zbus(property)]
    fn can_pause(&self) -> bool {
        self.can_play()
    }
    #[zbus(property)]
    fn can_seek(&self) -> bool {
        self.shared.playback().seekable
    }
    #[zbus(property)]
    fn can_go_next(&self) -> bool {
        // Transport must stay available while library browsing loads (busy);
        // busy tracks foreground list work, not audio capability.
        self.can_play()
    }
    #[zbus(property)]
    fn can_go_previous(&self) -> bool {
        self.can_go_next()
    }
    #[zbus(property)]
    fn can_control(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod review_tests {
    use super::*;

    // Review: MPRIS `Seek` says "If the CanSeek property is false, this has no
    // effect", but Player::seek compares against `duration * 1000` before any
    // seekability check. With no decoder/unknown length (duration 0) every
    // positive offset is "past the end" and calls next(), so a lock-screen or
    // headset "skip forward 10 s" on a restored/unseekable track changes track.
    #[test]
    fn mpris_seek_on_unseekable_or_unknown_length_track_does_not_skip() {
        let (requests, receiver) = mpsc::sync_channel(8);
        let shared = Shared::new(
            requests,
            json!({
                "track": {"ratingKey": "1", "duration": 0},
                "queue": {"items": [{"ratingKey": "1"}, {"ratingKey": "2"}]}
            }),
        );
        let player = Player { shared };
        assert!(!player.can_seek());
        player.seek(10_000_000);
        let sent: Vec<&str> = receiver.try_iter().map(|m| m.describe()).collect();
        assert!(
            sent.is_empty(),
            "Seek with CanSeek=false must have no effect, but sent {sent:?}"
        );
    }
}

/// Under `tools/isolated-test.sh` no test can reach the host audio server or
/// system bus: the platform observers would otherwise react to host state.
#[cfg(test)]
#[test]
fn test_environment_is_isolated_from_host_audio() {
    let _serial = crate::mutex_lock(&BUS_ENV);
    if std::env::var_os("PLEXFREQ_TEST_ISOLATED").is_none() {
        return;
    }
    assert!(super::pulse::snapshot(&AtomicBool::new(false)).is_err());
    assert_eq!(
        std::env::var_os("DBUS_SYSTEM_BUS_ADDRESS"),
        std::env::var_os("DBUS_SESSION_BUS_ADDRESS")
    );
}

#[cfg(test)]
mod delta_tests {
    use super::*;

    fn metadata(entries: &[(&str, &str)]) -> OwnedValue {
        let map: HashMap<String, OwnedValue> = entries
            .iter()
            .map(|(key, value)| {
                let value = zbus::Variant::from(value.to_string());
                (key.to_string(), OwnedValue::try_from(value).unwrap())
            })
            .collect();
        OwnedValue::try_from(zbus::Variant::from(map)).unwrap()
    }

    /// Only changed properties are re-sent; Metadata built in a different
    /// order is equal; a property that disappears is invalidated.
    #[test]
    fn property_delta_sends_only_changes() {
        let state = |volume: f64, order: bool| {
            let entries = [("xesam:title", "A"), ("xesam:album", "B")];
            let metadata = if order {
                metadata(&entries)
            } else {
                metadata(&[entries[1], entries[0]])
            };
            HashMap::from([("Metadata", metadata), ("Volume", OwnedValue::from(volume))])
        };
        let emitted = state(0.8, true);
        let reordered = state(0.8, false);
        let (changed, invalidated) = property_delta(&emitted, &reordered);
        assert!(changed.is_empty() && invalidated.is_empty());
        let current = state(0.5, false);
        let (changed, invalidated) = property_delta(&emitted, &current);
        assert_eq!(changed.keys().copied().collect::<Vec<_>>(), vec!["Volume"]);
        assert!(invalidated.is_empty());
        let mut current = state(0.8, true);
        current.insert("Metadata", metadata(&[("xesam:title", "C")]));
        current.remove("Volume");
        let (changed, invalidated) = property_delta(&emitted, &current);
        assert_eq!(
            changed.keys().copied().collect::<Vec<_>>(),
            vec!["Metadata"]
        );
        assert_eq!(invalidated, vec!["Volume"]);
        let (changed, _) = property_delta(&HashMap::new(), &emitted);
        assert_eq!(changed.len(), 2);
    }
}

#[cfg(test)]
mod mpris_tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Write},
        time::Instant,
    };
    struct Daemon(std::process::Child);
    impl Drop for Daemon {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    type Changed = (String, HashMap<String, OwnedValue>, Vec<String>);

    fn wav(path: &std::path::Path, seconds: u32) {
        let frames = 48000 * seconds;
        let mut file = std::fs::File::create(path).unwrap();
        file.write_all(b"RIFF").unwrap();
        file.write_all(&(36 + frames * 2).to_le_bytes()).unwrap();
        file.write_all(b"WAVEfmt ").unwrap();
        for value in [16u32.to_le_bytes().to_vec(), vec![1, 0, 1, 0]] {
            file.write_all(&value).unwrap();
        }
        file.write_all(&48000u32.to_le_bytes()).unwrap();
        file.write_all(&96000u32.to_le_bytes()).unwrap();
        file.write_all(&2u16.to_le_bytes()).unwrap();
        file.write_all(&16u16.to_le_bytes()).unwrap();
        file.write_all(b"data").unwrap();
        file.write_all(&(frames * 2).to_le_bytes()).unwrap();
        file.set_len(44 + u64::from(frames) * 2).unwrap();
    }

    /// State changes reach MPRIS clients as PropertiesChanged without the
    /// former 100 ms polling: neither an idle nor a playing (position-only
    /// changing) player wakes the service at 10 Hz.
    #[test]
    fn state_changes_emit_promptly_and_idle_player_does_not_poll() {
        let _serial = BUS_ENV.lock().unwrap_or_else(|p| p.into_inner());
        let _pulse = IsolatedPulse::new();
        let mut process = std::process::Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("dbus-daemon fixture is required");
        let mut address = String::new();
        BufReader::new(process.stdout.take().unwrap())
            .read_line(&mut address)
            .unwrap();
        let _daemon = Daemon(process);
        let address = address.trim().to_string();
        let saved: Vec<_> = ["DBUS_SYSTEM_BUS_ADDRESS", "DBUS_SESSION_BUS_ADDRESS"]
            .into_iter()
            .map(|key| (key, std::env::var_os(key)))
            .collect();
        for (key, _) in &saved {
            std::env::set_var(key, &address);
        }
        // Client side: collect PropertiesChanged from the player object.
        drive_blocking_zbus();
        let client =
            zbus::block_on(zbus::connection::Builder::address(address.as_str()).build()).unwrap();
        let rule = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .interface("org.freedesktop.DBus.Properties")
            .member("PropertiesChanged")
            .path("/org/mpris/MediaPlayer2")
            .build()
            .unwrap();
        let mut stream = zbus::block_on(zbus::MessageStream::for_match_rule(
            rule,
            &client,
            SIGNAL_QUEUE,
        ))
        .unwrap();
        let (signals, received) = mpsc::channel();
        thread::spawn(move || {
            while let Some(message) = zbus::block_on(stream.next()) {
                let Ok(message) = message else { continue };
                if let Ok(body) = message.body().deserialize::<Changed>() {
                    if signals.send((Instant::now(), body.1)).is_err() {
                        break;
                    }
                }
            }
        });
        let rule = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .interface("org.mpris.MediaPlayer2.Player")
            .member("Seeked")
            .path("/org/mpris/MediaPlayer2")
            .build()
            .unwrap();
        let mut stream = zbus::block_on(zbus::MessageStream::for_match_rule(
            rule,
            &client,
            SIGNAL_QUEUE,
        ))
        .unwrap();
        let (seeks, seeked) = mpsc::channel();
        thread::spawn(move || {
            while let Some(message) = zbus::block_on(stream.next()) {
                let Ok(message) = message else { continue };
                if let Ok(position) = message.body().deserialize::<i64>() {
                    if seeks.send(position).is_err() {
                        break;
                    }
                }
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fixture.wav");
        wav(&path, 20);
        let engine = crate::audio::Engine::new(crate::audio::Sink::Fake).unwrap();
        let (requests, _requests) = mpsc::sync_channel(8);
        let shared = Shared::new(requests, json!({"track":null,"queue":{"items":[]}}));
        *crate::mutex_lock(&shared.audio) = Some(engine.handle.clone());
        let (events, _events) = mpsc::channel();
        let platform = start(shared.clone(), events);
        let dbus = zbus::block_on(zbus::fdo::DBusProxy::new(&client)).unwrap();
        let end = Instant::now() + Duration::from_secs(5);
        while !zbus::block_on(
            dbus.name_has_owner("org.mpris.MediaPlayer2.plexfreq".try_into().unwrap()),
        )
        .unwrap()
        {
            assert!(Instant::now() < end, "MPRIS name was not acquired");
            thread::sleep(Duration::from_millis(10));
        }
        thread::sleep(Duration::from_millis(300));
        // Idle: only the 1 s fallback may wake the service.
        let wakes = platform.mpris_wakes.load(Ordering::SeqCst);
        thread::sleep(Duration::from_secs(2));
        let idle = platform.mpris_wakes.load(Ordering::SeqCst) - wakes;
        assert!(idle <= 4, "idle MPRIS woke {idle} times in 2 s");
        let wait_for = |what: &str, check: &dyn Fn(&HashMap<String, OwnedValue>) -> bool| {
            let end = Instant::now() + Duration::from_secs(3);
            loop {
                let left = end.saturating_duration_since(Instant::now());
                let (at, properties) = received
                    .recv_timeout(left)
                    .unwrap_or_else(|_| panic!("no PropertiesChanged for {what}"));
                if check(&properties) {
                    return (at, properties);
                }
            }
        };
        // Model changes (track metadata) notify immediately. Repeat at
        // staggered offsets so a 1 s fallback alone cannot pass by luck.
        for (index, offset) in [0u64, 330, 660].into_iter().enumerate() {
            thread::sleep(Duration::from_millis(offset));
            while received.try_recv().is_ok() {}
            let title = format!("Fixture {index}");
            let changed = Instant::now();
            shared.merge(&json!({"track":{"ratingKey":"1","title":title,"duration":20000}}));
            let (at, _) = wait_for("metadata", &|properties| {
                properties.get("Metadata").is_some_and(|metadata| {
                    format!("{metadata:?}").contains(&format!("Fixture {index}"))
                })
            });
            let latency = at.duration_since(changed);
            assert!(
                latency < Duration::from_millis(400),
                "metadata change took {latency:?}"
            );
        }
        // Occurrence 1 is the presented one: a Seeked resync may follow its
        // Metadata, but not at a track start (below RESYNC_MIN_MS).
        crate::mutex_lock(&shared.presented).shown = 1;
        // Transport changes come from the audio actor's change notification.
        engine
            .handle
            .load(
                crate::audio::Source {
                    id: 1,
                    url: url::Url::from_file_path(&path).unwrap().into(),
                    duration: 20000,
                    ..Default::default()
                },
                false,
            )
            .unwrap();
        let end = Instant::now() + Duration::from_secs(5);
        while !engine.handle.snapshot().playing {
            assert!(Instant::now() < end, "fixture did not start playing");
            thread::sleep(Duration::from_millis(2));
        }
        let playing = Instant::now();
        let (at, _) = wait_for("Playing", &|properties| {
            properties
                .get("PlaybackStatus")
                .is_some_and(|status| format!("{status:?}").contains("Playing"))
        });
        assert!(
            at.saturating_duration_since(playing) < Duration::from_millis(400),
            "PlaybackStatus took {:?}",
            at.saturating_duration_since(playing)
        );
        // Playing: position advances continuously but does not wake MPRIS.
        let wakes = platform.mpris_wakes.load(Ordering::SeqCst);
        let position = engine.handle.snapshot().position;
        thread::sleep(Duration::from_secs(2));
        let active = platform.mpris_wakes.load(Ordering::SeqCst) - wakes;
        assert!(engine.handle.snapshot().position > position);
        assert!(active <= 4, "playing MPRIS woke {active} times in 2 s");
        // Only changed properties are sent: an AVRCP bridge (BlueZ
        // mpris-proxy) resets its position on any Metadata, so volume and
        // pause/resume must not carry it.
        while received.try_recv().is_ok() {}
        engine.handle.volume(0.5).unwrap();
        let (_, volume) = wait_for("Volume", &|properties| properties.contains_key("Volume"));
        assert!(!volume.contains_key("Metadata"), "volume re-sent Metadata");
        engine.handle.pause().unwrap();
        let (_, paused) = wait_for("Paused", &|properties| {
            properties
                .get("PlaybackStatus")
                .is_some_and(|status| format!("{status:?}").contains("Paused"))
        });
        assert!(!paused.contains_key("Metadata"), "pause re-sent Metadata");
        assert!(
            seeked.recv_timeout(Duration::from_millis(200)).is_err(),
            "a track start or transport change sent a Seeked resync"
        );
        let position = engine.handle.snapshot().position as i64 * 1000;
        assert!(position >= 1_000_000);
        // Same-occurrence Metadata while the presented model lags the engine:
        // no resync until it has caught up, then one with the real position.
        crate::mutex_lock(&shared.presented).shown = 99;
        shared.merge(&json!({"track":{"ratingKey":"1","title":"Lagging","duration":20000}}));
        wait_for("lagging metadata", &|properties| {
            properties
                .get("Metadata")
                .is_some_and(|metadata| format!("{metadata:?}").contains("Lagging"))
        });
        assert!(
            seeked.recv_timeout(Duration::from_millis(1500)).is_err(),
            "Seeked was sent for an incoherent presented model"
        );
        crate::mutex_lock(&shared.presented).shown = 1;
        let resync = seeked
            .recv_timeout(Duration::from_secs(2))
            .expect("deferred resync was never sent");
        assert!(
            (resync - position).abs() < 50_000,
            "resync {resync} vs {position}"
        );
        // Coherent mid-track Metadata (e.g. artwork): resync follows promptly.
        let changed = Instant::now();
        shared.merge(&json!({"track":{"ratingKey":"1","title":"Artwork","duration":20000}}));
        let resync = seeked
            .recv_timeout(Duration::from_secs(1))
            .expect("mid-track Metadata had no Seeked resync");
        assert!(changed.elapsed() < Duration::from_millis(400));
        assert!(
            (resync - position).abs() < 50_000,
            "resync {resync} vs {position}"
        );
        // Resume: status only.
        while received.try_recv().is_ok() {}
        engine.handle.play().unwrap();
        let (_, resumed) = wait_for("resumed", &|properties| {
            properties
                .get("PlaybackStatus")
                .is_some_and(|status| format!("{status:?}").contains("Playing"))
        });
        assert!(!resumed.contains_key("Metadata"), "resume re-sent Metadata");
        assert!(
            seeked.recv_timeout(Duration::from_millis(300)).is_err(),
            "resume sent a Seeked resync"
        );
        engine.handle.pause().unwrap();
        let shutdown = Instant::now();
        drop(platform);
        assert!(shutdown.elapsed() < Duration::from_secs(1));
        drop(engine);
        for (key, value) in saved {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }

    /// The diagnostic heartbeat is a halt-aware task: a 60 s idle period or
    /// an in-progress sample does not delay shutdown.
    #[test]
    fn heartbeat_task_halts_promptly() {
        let _serial = BUS_ENV.lock().unwrap_or_else(|p| p.into_inner());
        let mut process = std::process::Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("dbus-daemon fixture is required");
        let mut address = String::new();
        BufReader::new(process.stdout.take().unwrap())
            .read_line(&mut address)
            .unwrap();
        let _daemon = Daemon(process);
        let saved = std::env::var_os("DBUS_SYSTEM_BUS_ADDRESS");
        std::env::set_var("DBUS_SYSTEM_BUS_ADDRESS", address.trim());
        let (requests, _requests) = mpsc::sync_channel(8);
        let shared = Shared::new(requests, json!({}));
        let halter = rt::halter();
        let task = rt::spawn(heartbeat(shared.clone(), halter.subscribe()));
        thread::sleep(Duration::from_millis(500));
        assert!(!task.join(Some(Duration::ZERO)), "heartbeat ended early");
        let stopped = Instant::now();
        shared.stop.store(true, Ordering::SeqCst);
        halter.halt();
        assert!(task.join(Some(Duration::from_secs(3))));
        assert!(stopped.elapsed() < Duration::from_secs(3));
        match saved {
            Some(value) => std::env::set_var("DBUS_SYSTEM_BUS_ADDRESS", value),
            None => std::env::remove_var("DBUS_SYSTEM_BUS_ADDRESS"),
        }
    }
}

#[cfg(test)]
mod network_tests {
    use super::*;

    fn service(kind: &str, state: &str) -> (OwnedObjectPath, HashMap<String, OwnedValue>) {
        let text = |value: &str| OwnedValue::try_from(zbus::Variant::from(value)).unwrap();
        (
            OwnedObjectPath::try_from(format!("/net/connman/service/{kind}")).unwrap(),
            HashMap::from([("Type".into(), text(kind)), ("State".into(), text(state))]),
        )
    }
    fn facts(wifi: bool, cellular: bool, online: bool) -> NetworkFacts {
        NetworkFacts {
            wifi,
            cellular,
            online,
        }
    }

    #[test]
    fn connman_reports_the_default_route_kind() {
        assert_eq!(
            connman_facts(&vec![service("wifi", "online")]),
            facts(true, false, true)
        );
        assert_eq!(
            connman_facts(&vec![service("cellular", "ready"), service("wifi", "idle")]),
            facts(false, true, true)
        );
        assert_eq!(
            connman_facts(&vec![service("ethernet", "online")]),
            facts(false, false, true)
        );
        // A VPN is carried by the next ready service.
        assert_eq!(
            connman_facts(&vec![
                service("vpn", "ready"),
                service("cellular", "online")
            ]),
            facts(false, true, true)
        );
        assert_eq!(
            connman_facts(&vec![service("vpn", "ready")]),
            facts(false, false, true)
        );
        assert_eq!(
            connman_facts(&vec![service("wifi", "idle")]),
            facts(false, false, false)
        );
        assert_eq!(connman_facts(&Vec::new()), facts(false, false, false));
    }

    #[test]
    fn network_manager_cellular_is_gsm_or_cdma_only() {
        assert_eq!(
            manager_facts("802-11-wireless", 70),
            facts(true, false, true)
        );
        assert_eq!(manager_facts("gsm", 70), facts(false, true, true));
        assert_eq!(manager_facts("cdma", 60), facts(false, true, true));
        assert_eq!(
            manager_facts("802-3-ethernet", 70),
            facts(false, false, true)
        );
        assert_eq!(manager_facts("bluetooth", 70), facts(false, false, true));
        assert_eq!(manager_facts("vpn", 70), facts(false, false, true));
        assert_eq!(manager_facts("", 20), facts(false, false, false));
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    /// The conversion is exact while it fits, never negative, and monotonic.
    #[kani::proof]
    fn mpris_micros_is_exact_then_saturates() {
        let (a, b): (u64, u64) = (kani::any(), kani::any());
        if a <= (i64::MAX / 1000) as u64 {
            assert_eq!(mpris_micros(a), a as i64 * 1000);
        }
        assert!(mpris_micros(a) >= 0);
        if a <= b {
            assert!(mpris_micros(a) <= mpris_micros(b));
        }
    }
}
