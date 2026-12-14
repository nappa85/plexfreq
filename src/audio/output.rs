//! The continuous PCM output of one load/seek. Frames are counted from zero,
//! the same domain as the actor's gapless segment coordinates. PulseAudio is
//! production; the fake (real-time, silent) and capture (instant, recorded)
//! sinks keep tests deterministic without touching system audio.
use super::{lock_capture, pulse, Sink, CHANNELS, RATE};
use crate::{Error, Result};
use std::{
    rc::Rc,
    sync::{Arc, Mutex},
    time::Instant,
};

/// Captured PCM is bounded (120 seconds of stereo) in long test sessions.
const CAPTURE_LIMIT: usize = RATE as usize * 120 * CHANNELS;

/// Test hook: PulseAudio underflows reported to any output of this test
/// process (the server-backed tests serialize and compare before/after).
#[cfg(test)]
pub(super) static TEST_UNDERFLOWS: std::sync::atomic::AtomicU64 =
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
            if TEST_FLUSH.swap(false, std::sync::atomic::Ordering::Relaxed) {
                stream.flush();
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
            cork_requests += facts.cork_requests;
            uncork_requests += facts.uncork_requests;
            if facts.drained && self.finishing {
                self.eof = true;
            }
            *events = facts;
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
        Ok(())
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
        if self.corked != playing {
            return Ok(());
        }
        // Account fake playback up to the transition.
        self.consumed();
        self.corked = !playing;
        crate::diagnostics::event(format_args!("output corked={}", self.corked));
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
            events.underrun = false;
            if let Err(reason) = stream.trigger() {
                crate::diagnostics::event(format_args!("output trigger failed: {reason}"));
            }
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
