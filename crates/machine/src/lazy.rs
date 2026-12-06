//! Lazy device advancing: while no device has anything due, advancing the devices only records
//! how far they lag behind the machine's clock, and the next interrupt and event cap are cached.
//!
//! The time-based devices (the SH7750 timers, serial shifters and DMA countdowns, the 16550 UART,
//! the IRL sources, the DSP frame clock and the panel poll) change state that anything can observe
//! only at events: a timer underflow or overflow, a serial character completing, a DMA countdown
//! running out or a queued job, a DSP frame, a UART transmit, receive or timeout event, an IRL
//! raise, a panel poll that has something to send. Between events an advance only accumulates:
//! counters and fractions move, nothing else. [`due`] is the first cycle at which an advance would
//! do more than that. An advance that ends before it records the lag (`Lazy::to`); one that
//! reaches it first brings the devices to its own start (the accumulated advance, see
//! [`Board::flush_lag`]) and then does the full work of the eager advance for its own span, so the
//! event is handled in the same call, at the same board position, as eagerly.
//!
//! Splitting is exact for every device that accumulates (`tick(a); tick(b)` and `tick(a + b)` give
//! the same state when no event lies inside):
//!
//! * `Sh7750::tick`: the CPU cycles add to `pclk_frac`, and the peripheral clocks are its quotient
//!   by a constant, so the clocks of a split span add up to those of the whole span and the
//!   remainder is the same. Each consumer of peripheral clocks is a counter that moves one clock at
//!   a time: the SCI shifter count (a saturating subtraction), the SCIF shifter (a loop that consumes
//!   clocks character by character), the TMU channels (a fraction plus a down-counter with reload)
//!   and the WDT (a fraction plus a counter modulo 256). Their state after `a` then `b` clocks is
//!   their state after `a + b`.
//! * `Dmac::advance`: each countdown is a subtraction; without an event none reaches zero.
//! * `Uart16550::tick`: each timer is a subtraction (`advance`); without an event none reaches zero.
//! * The rest of the advance does nothing without an event: `take_job_except` with an empty queue,
//!   `run_audio_frames` before the next frame, `tick_irl` before the next raise (it counts raises
//!   by interval, so it is also additive), and the panel poll, which is skipped when no boundary is
//!   crossed and does nothing at one while nothing is pending (see [`panel_due`]).
//!
//! The same exactness makes the device-relative event times absolute: `cycles_to_timer_event`,
//! `Dmac::cycles_to_event` and `Uart16550::cycles_to_event` give `c` with the event at `at + c`
//! for devices advanced to `at`, the same cycle wherever in the lag they are asked. So the event
//! cap and the pending interrupt computed on the lagging devices equal the eager ones.
//!
//! The caches are tagged with an epoch (`Lazy::epoch`), bumped by everything that may change
//! what they depend on: every bus access that reaches a device (anything but RAM and flash reads;
//! [`Board::device_access`]), every full advance, every interrupt acknowledge, and the start and
//! end of every public run call of the machine (host-side inputs, snapshots and the engine only
//! touch the board between those calls, when it is flushed). The device access also flushes the
//! lag first, so the access sees the devices exactly at its cycle.
//!
//! With [`CHECK`] (debug builds, or the `lazy-check` feature) the lag is mirrored by an eagerly
//! advanced copy of the accumulating devices, the copy asserts at every advance that it handled no
//! event, every flush compares the lazily advanced devices with it, and every use of a cached value
//! compares it with a fresh computation on the eager copy.

use crate::PANEL_POLL_CYCLES;
use crate::board::Board;
use crate::sh7750::Sh7750;
use crate::uart16550::Uart16550;

/// Check the lazy state against an eager shadow (see the module documentation).
pub(crate) const CHECK: bool = cfg!(any(debug_assertions, feature = "lazy-check"));

/// The lazy-advance state of a board. Transient: a board is only lagging inside a run call of the
/// machine, never when it is encoded.
pub(crate) struct Lazy {
    /// Advance every device at every advance and cache nothing, as before lazy advancing: the
    /// reference the tests compare the lazy paths with. Off by default.
    pub(crate) eager: bool,
    /// The machine is inside a run call: advances may lag and the caches are kept. Off, every
    /// advance is the eager one and nothing is cached.
    pub(crate) active: bool,
    /// Cycle the devices have been advanced to.
    pub(crate) from: u64,
    /// Cycle the machine has advanced them to (`from..to` is the lag, which holds no event).
    pub(crate) to: u64,
    /// Epoch of the device state the caches depend on.
    pub(crate) epoch: u64,
    /// First cycle after `from` at which an advance does more than accumulate (see [`due`]).
    pub(crate) due: u64,
    pub(crate) due_epoch: u64,
    /// The pending interrupt (see [`Board::pending_now`]).
    pending: Option<(u8, u32)>,
    pending_epoch: u64,
    /// The event cap without `stop_at` (see `crate::event_cap_cached`).
    pub(crate) cap: u64,
    pub(crate) cap_epoch: u64,
    /// The eagerly advanced devices while lagging, in [`CHECK`] builds.
    shadow: Option<Box<Shadow>>,
    /// How the lazy paths were taken (profiling builds only).
    #[cfg(feature = "profiling")]
    pub(crate) stats: LazyStats,
}

impl Default for Lazy {
    fn default() -> Self {
        Self {
            eager: false,
            active: false,
            from: 0,
            to: 0,
            // Every cache starts out of date.
            epoch: 1,
            due: 0,
            due_epoch: 0,
            pending: None,
            pending_epoch: 0,
            cap: 0,
            cap_epoch: 0,
            shadow: None,
            #[cfg(feature = "profiling")]
            stats: LazyStats::default(),
        }
    }
}

/// Counters of the lazy device paths (profiling builds only).
#[cfg(feature = "profiling")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LazyStats {
    /// Advances that only recorded the lag against a cached due cycle (the fast path).
    pub lagged: u64,
    /// Advances that recomputed the due cycle and then only recorded the lag.
    pub lagged_after_due: u64,
    /// Advances that did the full eager work (an event was due, or lazy advancing was off).
    pub full: u64,
    /// Flushes of a non-empty lag (before a device access, an idle skip, the end of a run).
    pub flushes: u64,
    /// Pending-interrupt queries answered from the cache, and computed.
    pub pending_hits: u64,
    pub pending_misses: u64,
    /// Event-cap queries answered from the cache, and computed.
    pub cap_hits: u64,
    pub cap_misses: u64,
}

/// The devices a lag accumulates in, advanced eagerly ([`CHECK`] builds).
struct Shadow {
    soc: Sh7750,
    uart: Uart16550,
}

/// The first cycle after `at` (the cycle the devices are advanced to) at which an advance would do
/// more than accumulate: 0 while the DMAC has a queued channel (the next advance takes or drops
/// it), else the earliest of the next timer, serial, DMA countdown or UART event, IRL raise, DSP
/// frame and panel poll with something to do. `u64::MAX` when nothing is scheduled.
pub(crate) fn due(board: &Board, panel_seen: usize, at: u64) -> u64 {
    if board.soc.dmac.has_queued() {
        return 0;
    }
    let mut due = panel_due(board, panel_seen, at);
    if let Some(c) = board.soc.cycles_to_timer_event() {
        due = due.min(at.saturating_add(c));
    }
    if let Some(d) = board.soc.dmac.cycles_to_event() {
        due = due.min(at.saturating_add(d));
    }
    if let Some(u) = board.uart.cycles_to_event() {
        due = due.min(at.saturating_add(u));
    }
    if let Some(r) = board.next_irl_raise(at) {
        due = due.min(r);
    }
    if board.dsp_enabled {
        due = due.min(board.dsp.next_frame_cycle());
    }
    due
}

/// The first cycle after `at` at which a panel poll would do anything. A poll runs in the advance
/// that crosses a poll boundary, with that advance's end cycle `now`, and does nothing unless host
/// bytes are waiting, a release is pending, the pen is down with `now` at or past its next report,
/// or a queued switch packet is due by `now`. So: the next boundary `b` when bytes or a release
/// wait, else `max(b, next report)` for the pen and `max(b, due)` for the first switch packet. An
/// advance that ends before that either crosses no boundary or polls with nothing to do.
fn panel_due(board: &Board, panel_seen: usize, at: u64) -> u64 {
    let next = (at / PANEL_POLL_CYCLES + 1) * PANEL_POLL_CYCLES;
    let touch = &board.panel.touch;
    if board.soc.scif_out.len() > panel_seen || touch.release_pending {
        return next;
    }
    let mut due = u64::MAX;
    if touch.down {
        due = touch.next_due.max(next);
    }
    if let Some(s) = board.panel.next_switch_due() {
        due = due.min(s.max(next));
    }
    due
}

/// Whether a panel poll at `now` would do nothing (see `crate::poll_panel`).
fn panel_poll_is_idle(board: &Board, panel_seen: usize, now: u64) -> bool {
    let touch = &board.panel.touch;
    board.soc.scif_out.len() <= panel_seen
        && !touch.release_pending
        && !(touch.down && now >= touch.next_due)
        && board.panel.next_switch_due().is_none_or(|d| d > now)
}

impl Board {
    /// Bring the devices up to the machine's clock: the advance accumulated in the lag, which holds
    /// no event. Leaves the caches valid (an accumulation changes nothing they depend on).
    #[inline]
    pub(crate) fn flush_lag(&mut self) {
        if self.lazy.to != self.lazy.from {
            self.flush_lag_slow();
        }
    }

    #[inline(never)]
    fn flush_lag_slow(&mut self) {
        let d = self.lazy.to - self.lazy.from;
        self.soc.tick(d);
        self.soc.dmac.advance(d);
        self.uart.tick(d);
        self.lazy.from = self.lazy.to;
        #[cfg(feature = "profiling")]
        {
            self.lazy.stats.flushes += 1;
        }
        if CHECK {
            self.check_flush();
        }
    }

    /// A bus access reaches a device (anything but RAM and flash reads): the devices must be at the
    /// access's cycle, and the access may change anything the caches depend on.
    #[inline]
    pub(crate) fn device_access(&mut self) {
        self.flush_lag();
        self.lazy.epoch += 1;
    }

    /// Something changed the device state outside an advance (an interrupt acknowledge).
    #[inline]
    pub(crate) fn devices_changed(&mut self) {
        self.lazy.epoch += 1;
    }

    /// The pending interrupt, from the cache when nothing changed since it was computed.
    #[inline]
    pub(crate) fn pending_cached(&mut self) -> Option<(u8, u32)> {
        if self.lazy.pending_epoch == self.lazy.epoch {
            #[cfg(feature = "profiling")]
            {
                self.lazy.stats.pending_hits += 1;
            }
            let p = self.lazy.pending;
            if CHECK {
                self.check_pending(p);
            }
            return p;
        }
        self.pending_miss()
    }

    #[inline(never)]
    fn pending_miss(&mut self) -> Option<(u8, u32)> {
        #[cfg(feature = "profiling")]
        {
            self.lazy.stats.pending_misses += 1;
        }
        let p = self.pending_now();
        if self.lazy.active {
            self.lazy.pending = p;
            self.lazy.pending_epoch = self.lazy.epoch;
        }
        if CHECK {
            self.check_pending(p);
        }
        p
    }

    /// Run `f` on this board with the devices of the eager shadow in place of the lagging ones
    /// (on the board itself when it is not lagging).
    pub(crate) fn with_eager<R>(&mut self, f: impl FnOnce(&mut Board) -> R) -> R {
        let Some(mut shadow) = self.lazy.shadow.take() else {
            return f(self);
        };
        std::mem::swap(&mut self.soc, &mut shadow.soc);
        std::mem::swap(&mut self.uart, &mut shadow.uart);
        let r = f(self);
        std::mem::swap(&mut self.soc, &mut shadow.soc);
        std::mem::swap(&mut self.uart, &mut shadow.uart);
        self.lazy.shadow = Some(shadow);
        r
    }

    /// [`CHECK`]: a cached or lagging pending interrupt equals the eager one.
    fn check_pending(&mut self, p: Option<(u8, u32)>) {
        let fresh = self.with_eager(Board::pending_now);
        assert_eq!(p, fresh, "lazy devices: the pending interrupt differs from the eager one");
    }

    /// [`CHECK`]: the advance `prev..now` that only records the lag. Mirrors the eager advance on
    /// the shadow, asserting that it handles no event, and starts the shadow when the lag starts.
    pub(crate) fn check_lag(&mut self, panel_seen: usize, prev: u64, now: u64) {
        assert!(self.lazy.active, "lazy devices: lagging outside a run");
        assert_eq!(self.lazy.to, prev, "lazy devices: an advance does not start where the last ended");
        if self.lazy.from == self.lazy.to {
            self.lazy.shadow = Some(Box::new(Shadow { soc: self.soc.clone(), uart: self.uart.clone() }));
        }
        let d = now - prev;
        let frame_due = self.dsp_enabled && self.dsp.next_frame_cycle() <= now;
        let irl_due = self.next_irl_raise(prev).is_some_and(|r| r <= now);
        let poll_busy = prev / PANEL_POLL_CYCLES != now / PANEL_POLL_CYCLES && !panel_poll_is_idle(self, panel_seen, now);
        let sh = self.lazy.shadow.as_mut().expect("shadow while lagging");
        assert!(sh.soc.cycles_to_timer_event().is_none_or(|c| c > d), "lazy devices: a timer event in the lag");
        sh.soc.tick(d);
        assert!(sh.soc.dmac.cycles_to_event().is_none_or(|c| c > d), "lazy devices: a DMA completion in the lag");
        sh.soc.dmac.advance(d);
        assert!(!sh.soc.dmac.has_queued(), "lazy devices: a queued DMA channel in the lag");
        assert!(!frame_due, "lazy devices: a DSP frame in the lag");
        assert!(sh.uart.cycles_to_event().is_none_or(|c| c > d), "lazy devices: a UART event in the lag");
        sh.uart.tick(d);
        assert!(!irl_due, "lazy devices: an IRL raise in the lag");
        assert!(!poll_busy, "lazy devices: a panel poll with work in the lag");
    }

    /// [`CHECK`]: after a flush, the lazily advanced devices equal the eagerly advanced shadow.
    fn check_flush(&mut self) {
        let Some(sh) = self.lazy.shadow.take() else {
            panic!("lazy devices: a lag without its shadow");
        };
        assert!(encode(&self.soc) == encode(&sh.soc), "lazy devices: the SoC differs from the eager one after a flush");
        assert!(encode(&self.uart) == encode(&sh.uart), "lazy devices: the UART differs from the eager one after a flush");
    }
}

/// Encoding of a device for the [`CHECK`] comparisons.
fn encode<T: serde::Serialize>(v: &T) -> Vec<u8> {
    bincode::serde::encode_to_vec(v, bincode::config::standard()).expect("device state encodes")
}
