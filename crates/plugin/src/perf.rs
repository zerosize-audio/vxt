//! Audio-callback timing, for diagnosing host CPU meters.
//!
//! The audio thread only updates atomics. A logger thread appends lines every two seconds to
//! `perf.log` in the application support folder (kept under [`MAX_LOG_BYTES`]):
//!
//! - the interval line: calls, block sizes, time spent in `process()` against the block's
//!   real-time budget, the gaps between calls, MIDI events, the worst time of each phase, and the
//!   process's CPU share and involuntary context switches (macOS);
//! - a `threads` line on macOS: each thread of the process (the host's included) that used at
//!   least 5% of the interval, busiest first, at most 12;
//! - the lines queued by other threads (see [`note_line`]).
//!
//! Set `VXT_PERF_LOG=0` to turn the log off.

use std::fmt::Write as _;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::helpers::Helpers;
use crate::threads::{ThreadSampler, process_cpu};

/// How often a line is written.
const INTERVAL: Duration = Duration::from_secs(2);
/// The log is truncated when it grows past this.
const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;
/// Lines queued by other threads (state refreshes, engine counters) are written with the next
/// interval's line. Bounded, so a logger that never runs cannot grow it.
const MAX_QUEUED_LINES: usize = 256;
/// A gap between two calls longer than this is a host pause, not a late callback: not measured.
const MAX_GAP_NS: u64 = 1_000_000_000;

/// Lines from the state refresher and the engine counters, waiting for the logger.
static QUEUED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// The clock of the call times: nanoseconds from the first time it was read. Monotonic.
static EPOCH: OnceLock<Instant> = OnceLock::new();

/// `at` in nanoseconds from the epoch, saturating at zero. Atomics only after the first call.
#[must_use]
pub fn ns_of(at: Instant) -> u64 {
    let epoch = *EPOCH.get_or_init(Instant::now);
    u64::try_from(at.saturating_duration_since(epoch).as_nanos()).unwrap_or(u64::MAX)
}

/// Queue a line for `perf.log`. Not for the audio thread (it takes a lock).
pub fn note_line(line: String) {
    if let Ok(mut queued) = QUEUED.lock()
        && queued.len() < MAX_QUEUED_LINES
    {
        queued.push(line);
    }
}

/// Counters for one logging interval. All are reset when a line is written, except the start of
/// the last call, which carries across intervals so the first gap of an interval is real.
#[derive(Default)]
pub struct Perf {
    calls: AtomicU64,
    frames: AtomicU64,
    total_ns: AtomicU64,
    max_ns: AtomicU64,
    /// Calls whose time exceeded the block's real-time duration.
    over_budget: AtomicU64,
    /// The block with the worst time relative to its budget, in permille of the budget.
    worst_permille: AtomicU64,
    /// Start of the previous call, in nanoseconds from the epoch plus one; zero before the first.
    last_start: AtomicU64,
    max_gap_ns: AtomicU64,
    /// The worst gap relative to the budget of the block it preceded, in permille.
    gap_worst_permille: AtomicU64,
    min_block: AtomicU64,
    max_block: AtomicU64,
    events: AtomicU64,
    max_events: AtomicU64,
    /// Worst time of each phase: port exchange, MIDI, audio render.
    max_exchange_ns: AtomicU64,
    max_midi_ns: AtomicU64,
    max_render_ns: AtomicU64,
    logger_started: AtomicBool,
}

/// One call's measurements.
pub struct Sample {
    /// When the call started, from [`ns_of`].
    pub start_ns: u64,
    pub block: u64,
    pub budget_ns: u64,
    pub total_ns: u64,
    pub exchange_ns: u64,
    pub midi_ns: u64,
    pub render_ns: u64,
    pub events: u64,
}

impl Perf {
    /// Record one `process()` call. Atomics only; safe on the audio thread.
    pub fn record(&self, s: &Sample) {
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.frames.fetch_add(s.block, Ordering::Relaxed);
        self.total_ns.fetch_add(s.total_ns, Ordering::Relaxed);
        self.max_ns.fetch_max(s.total_ns, Ordering::Relaxed);
        if s.budget_ns > 0 {
            if s.total_ns > s.budget_ns {
                self.over_budget.fetch_add(1, Ordering::Relaxed);
            }
            self.worst_permille.fetch_max(s.total_ns * 1000 / s.budget_ns, Ordering::Relaxed);
        }
        self.record_gap(s.start_ns, s.budget_ns);
        let min = self.min_block.load(Ordering::Relaxed);
        if min == 0 || s.block < min {
            self.min_block.store(s.block, Ordering::Relaxed);
        }
        self.max_block.fetch_max(s.block, Ordering::Relaxed);
        self.events.fetch_add(s.events, Ordering::Relaxed);
        self.max_events.fetch_max(s.events, Ordering::Relaxed);
        self.max_exchange_ns.fetch_max(s.exchange_ns, Ordering::Relaxed);
        self.max_midi_ns.fetch_max(s.midi_ns, Ordering::Relaxed);
        self.max_render_ns.fetch_max(s.render_ns, Ordering::Relaxed);
    }

    /// The time since the previous call started. The first call is not measured, and a gap over
    /// [`MAX_GAP_NS`] is a host pause, so neither counts.
    fn record_gap(&self, start_ns: u64, budget_ns: u64) {
        let stamp = start_ns.saturating_add(1);
        let previous = self.last_start.swap(stamp, Ordering::Relaxed);
        if previous == 0 {
            return;
        }
        let gap = stamp.saturating_sub(previous);
        if gap > MAX_GAP_NS {
            return;
        }
        self.max_gap_ns.fetch_max(gap, Ordering::Relaxed);
        if let Some(permille) = (gap * 1000).checked_div(budget_ns) {
            self.gap_worst_permille.fetch_max(permille, Ordering::Relaxed);
        }
    }

    /// Take the interval's counters as a log line (without a newline) and reset them. `cpu` is the
    /// process fragment (` cpu=..% nivcsw=+..`), empty when there is none.
    #[allow(clippy::cast_precision_loss, reason = "rates and averages for a log line")]
    fn take_line(&self, secs: f64, cpu: &str) -> String {
        let take = |a: &AtomicU64| a.swap(0, Ordering::Relaxed);
        let calls = take(&self.calls);
        let frames = take(&self.frames);
        let total = take(&self.total_ns);
        let avg_us = if calls > 0 { total as f64 / calls as f64 / 1000.0 } else { 0.0 };
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        format!(
            "t={now} calls/s={:.0} frames/s={:.0} block={}..{} avg={avg_us:.1}us max={:.1}us \
             over_budget={} worst={:.0}% max_gap={:.2}ms gap_worst={:.0}% events/s={:.0} \
             max_events={} max_exchange={:.1}us max_midi={:.1}us max_render={:.1}us{cpu}",
            calls as f64 / secs,
            frames as f64 / secs,
            take(&self.min_block),
            take(&self.max_block),
            take(&self.max_ns) as f64 / 1000.0,
            take(&self.over_budget),
            take(&self.worst_permille) as f64 / 10.0,
            take(&self.max_gap_ns) as f64 / 1e6,
            take(&self.gap_worst_permille) as f64 / 10.0,
            take(&self.events) as f64 / secs,
            take(&self.max_events),
            take(&self.max_exchange_ns) as f64 / 1000.0,
            take(&self.max_midi_ns) as f64 / 1000.0,
            take(&self.max_render_ns) as f64 / 1000.0,
        )
    }

    /// Start the logger thread once, on `helpers`, which join it when the plugin is dropped.
    pub fn start_logger(self: &Arc<Self>, helpers: &Helpers) {
        if std::env::var_os("VXT_PERF_LOG").is_some_and(|v| v == "0") {
            return;
        }
        let Some(dir) = crate::config::app_support_dir() else {
            return;
        };
        self.start_logger_to(dir.join("perf.log"), helpers);
    }

    /// [`Perf::start_logger`], writing to `path`.
    #[allow(clippy::cast_precision_loss, reason = "CPU shares for a log line")]
    pub(crate) fn start_logger_to(self: &Arc<Self>, path: PathBuf, helpers: &Helpers) {
        if self.logger_started.swap(true, Ordering::Relaxed) {
            return;
        }
        let weak: Weak<Self> = Arc::downgrade(self);
        let signal = helpers.signal();
        let _ = helpers.spawn("vxt-perf", move || {
            let mut threads = ThreadSampler::default();
            let mut last_tick = Instant::now();
            let mut last_cpu = process_cpu();
            // The plugin's drop wakes the wait at once and joins this thread (see `helpers`).
            while signal.sleep(INTERVAL) {
                let Some(perf) = weak.upgrade() else { break };
                let now = Instant::now();
                let elapsed = now.duration_since(last_tick);
                last_tick = now;
                let cpu = process_cpu();
                let cpu_part = match (last_cpu, cpu) {
                    (Some(a), Some(b)) if !elapsed.is_zero() => format!(
                        " cpu={:.0}% nivcsw=+{}",
                        b.cpu_ns.saturating_sub(a.cpu_ns) as f64 / (elapsed.as_secs_f64() * 1e9) * 100.0,
                        b.nivcsw.saturating_sub(a.nivcsw),
                    ),
                    _ => String::new(),
                };
                last_cpu = cpu;
                let line = perf.take_line(elapsed.as_secs_f64(), &cpu_part);
                drop(perf);
                let rows = threads.sample(elapsed);
                let listed = rows.iter().fold(String::new(), |mut acc, (name, pct)| {
                    let _ = write!(acc, " {}={pct:.0}%", name.replace(' ', "_"));
                    acc
                });
                let thread_line = format!(
                    "t={:.3} threads{}",
                    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64()),
                    if listed.is_empty() { " -" } else { listed.as_str() },
                );
                let queued = QUEUED.lock().map(|mut q| std::mem::take(&mut *q)).unwrap_or_default();
                if std::fs::metadata(&path).is_ok_and(|m| m.len() > MAX_LOG_BYTES) {
                    let _ = std::fs::remove_file(&path);
                }
                if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
                    for extra in queued {
                        let _ = f.write_all(extra.as_bytes());
                        let _ = f.write_all(b"\n");
                    }
                    let _ = f.write_all(line.as_bytes());
                    let _ = f.write_all(b"\n");
                    let _ = f.write_all(thread_line.as_bytes());
                    let _ = f.write_all(b"\n");
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(start_ns: u64, budget_ns: u64) -> Sample {
        Sample { start_ns, block: 128, budget_ns, total_ns: 1000, exchange_ns: 0, midi_ns: 0, render_ns: 0, events: 0 }
    }

    /// The logger sleeps two seconds between lines; dropping the plugin wakes it and joins it at
    /// once, so it never wakes up in an unloaded library.
    #[test]
    fn the_logger_is_joined_at_once_when_its_helpers_close() {
        let helpers = Helpers::default();
        let perf = Arc::new(Perf::default());
        let path = std::env::temp_dir().join(format!("vxt-perf-join-test-{}.log", std::process::id()));
        perf.start_logger_to(path.clone(), &helpers);
        let live = helpers.live();
        assert_eq!(live.load(Ordering::SeqCst), 1, "the logger runs");
        let started = Instant::now();
        helpers.close_and_join();
        let took = started.elapsed();
        eprintln!("perf logger: close took {took:?}");
        assert_eq!(live.load(Ordering::SeqCst), 0, "the logger outlived its helpers");
        assert!(took < crate::hub::tests::STOP_BOUND, "the close took {took:?}");
        let _ = std::fs::remove_file(path);
    }

    /// The first call is not a gap, gaps are start to start, and a pause over a second is ignored.
    #[test]
    fn gaps_are_measured_between_call_starts() {
        let perf = Perf::default();
        perf.record(&sample(1_000_000, 2_666_666));
        assert_eq!(perf.max_gap_ns.load(Ordering::Relaxed), 0, "the first call has no gap");

        perf.record(&sample(1_000_000 + 4_000_000, 2_666_666));
        assert_eq!(perf.max_gap_ns.load(Ordering::Relaxed), 4_000_000);
        assert_eq!(perf.gap_worst_permille.load(Ordering::Relaxed), 1500, "4 ms over a 2.67 ms block");

        perf.record(&sample(1_000_000 + 4_000_000 + 3_000_000_000, 2_666_666));
        assert_eq!(perf.max_gap_ns.load(Ordering::Relaxed), 4_000_000, "a 3 s pause is not a gap");
    }
}
