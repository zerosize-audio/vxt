//! Saving and restoring the machine state as deltas against the cached boot snapshot.
//!
//! Saving: the caller asks through a [`StateRequester`]. The worker answers between two chunks of
//! the machine with the state's payload, encoded as it is (held notes and queued panel input
//! included, nothing released). The caller then computes the delta against the cached snapshot on
//! a helper thread, so the page comparison and compression never run on the worker.
//!
//! Restoring: `Config::restore` carries a delta. The worker reads the cached boot snapshot of the
//! same package (booting it first when the cache has none), applies the delta and continues from
//! the saved state. Anything that does not match (another package, another emulator version, a
//! base that differs, damaged data) is reported and the engine starts fresh instead.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use machine::Machine;
use machine::delta::{self, DeltaError};

use crate::engine::Options;
use crate::shared::Shared;


/// The decompressed boot snapshot a delta is made against, kept between requests.
///
/// Inflating the snapshot costs about 0.2 s of CPU and 213 MB of memory per read. Keeping the
/// payload once turns every later save into the encode and the page comparison alone. There is one
/// entry: plugin instances that run the same package share it. It is replaced when the file at its
/// path changes, and [`release_snapshot_base`] drops it.
struct CachedBase {
    path: PathBuf,
    /// File length and modification time, so a rebuilt snapshot at the same path is read again.
    stamp: (u64, Option<SystemTime>),
    payload: Arc<Vec<u8>>,
    /// The payload's checksum, computed once with the payload instead of on every save.
    crc: u32,
}

static BASE: Mutex<Option<CachedBase>> = Mutex::new(None);

fn base_lock() -> MutexGuard<'static, Option<CachedBase>> {
    BASE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The payload of the snapshot at `path`: read from the file the first time, then shared.
///
/// # Errors
/// Fails if the file cannot be read, or is not a snapshot of the current format version.
pub(crate) fn base_payload(path: &Path) -> io::Result<Arc<Vec<u8>>> {
    base_with_crc(path).map(|(payload, _)| payload)
}

/// The base payload at `path` and its checksum (see [`CachedBase`]).
pub(crate) fn base_with_crc(path: &Path) -> io::Result<(Arc<Vec<u8>>, u32)> {
    let meta = fs::metadata(path)?;
    let stamp = (meta.len(), meta.modified().ok());
    let mut cached = base_lock();
    if let Some(c) = cached.as_ref()
        && c.path == path
        && c.stamp == stamp
    {
        return Ok((Arc::clone(&c.payload), c.crc));
    }
    let payload = Arc::new(delta::snapshot_payload(path)?);
    let crc = delta::checksum(&payload);
    *cached = Some(CachedBase { path: path.to_path_buf(), stamp, payload: Arc::clone(&payload), crc });
    Ok((payload, crc))
}

/// Drop the cached base payload, for example when the plugin stops using the engine. The next
/// request reads the snapshot again.
pub fn release_snapshot_base() {
    *base_lock() = None;
}

/// Why a delta was not used, or that it was.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RestoreReport {
    /// No delta was given.
    NotRequested,
    /// The machine was rebuilt from the delta.
    Restored,
    /// A delta was given but not used; the engine started from the cached boot snapshot (or booted)
    /// instead. The text says why, for the user.
    Fresh(String),
}

/// A request from a caller to the worker: send back the state at the next chunk boundary.
pub(crate) struct StateRequest {
    reply: mpsc::Sender<Captured>,
    /// A buffer for the payload, recycled from an earlier request (see [`StateRequester`]).
    buffer: Vec<u8>,
}

/// What the worker sends back: the state payload and the facts the delta needs.
struct Captured {
    payload: Vec<u8>,
    package: String,
    snap: PathBuf,
    /// How long the worker spent encoding the payload (its pause, apart from the chunk wait).
    encode: Duration,
}

/// Where the time of one state request went. For the host's diagnostics; see
/// [`StateRequester::request_timed`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StateTiming {
    /// The worker's encode of the payload: the time it made no audio.
    pub encode: Duration,
    /// From sending the request to receiving the payload: includes waiting for a chunk boundary.
    pub wait: Duration,
    /// The delta computation on the helper thread.
    pub delta: Duration,
    /// Size of the payload, in bytes.
    pub payload_bytes: usize,
    /// Size of the delta, in bytes.
    pub delta_bytes: usize,
}

/// The worker's end of the state channel, with what a payload is tagged with.
pub(crate) struct StateQueue<'a> {
    pub rx: &'a mpsc::Receiver<StateRequest>,
    /// Package identity the delta is tagged with (the package file's SHA-256, hex).
    pub package: String,
    /// The cached boot snapshot the delta is made against.
    pub snap: PathBuf,
}

/// Do the first state encode now, before the engine reports ready, and keep its buffer for the
/// requests. The first encode into a new buffer ran 20 to 80 ms against 13 ms for the later ones
/// (the buffer grew by doubling and every page of it and of the machine was touched for the first
/// time); once the worker is making audio that stall is an underrun.
pub(crate) fn prepare(m: &Machine, shared: &Shared) {
    let len = m.payload_len();
    // The state varies a little between saves; the slack keeps a larger one from reallocating.
    let mut buffer = Vec::with_capacity(len + len / 64 + (1 << 20));
    m.payload_into(&mut buffer);
    *spare_lock(&shared.state_buffer) = Some(buffer);
}

/// Answer every queued request with the machine's current state. Called by the worker between
/// chunks, where the state is consistent. Does nothing when nobody asks.
pub(crate) fn serve(m: &Machine, queue: &StateQueue<'_>) {
    while let Ok(request) = queue.rx.try_recv() {
        let started = std::time::Instant::now();
        let mut payload = request.buffer;
        m.payload_into(&mut payload);
        let captured = Captured {
            payload,
            package: queue.package.clone(),
            snap: queue.snap.clone(),
            encode: started.elapsed(),
        };
        // The caller may have timed out and gone; that is not an error for the worker.
        let _gone = request.reply.send(captured);
    }
}

fn spare_lock(m: &Mutex<Option<Vec<u8>>>) -> MutexGuard<'_, Option<Vec<u8>>> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The threads that compute state deltas off the worker (`vxt-delta`). A request that times out
/// leaves its thread running; the thread is kept here and joined when the engine handle is dropped,
/// so no delta thread outlives the engine, and none starts after it.
#[derive(Default)]
pub(crate) struct DeltaThreads {
    threads: Mutex<(bool, Vec<std::thread::JoinHandle<()>>)>,
}

impl DeltaThreads {
    fn lock(&self) -> MutexGuard<'_, (bool, Vec<std::thread::JoinHandle<()>>)> {
        self.threads.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Start `f` on a `vxt-delta` thread, unless the engine has stopped.
    fn spawn(&self, f: impl FnOnce() + Send + 'static) -> Result<(), String> {
        let mut threads = self.lock();
        let (closed, handles) = &mut *threads;
        if *closed {
            return Err("the engine stopped".to_string());
        }
        // Earlier requests' threads have normally finished: join those, so the list stays short.
        let (done, running): (Vec<_>, Vec<_>) = handles.drain(..).partition(std::thread::JoinHandle::is_finished);
        *handles = running;
        for handle in done {
            let _ = handle.join();
        }
        let handle = std::thread::Builder::new()
            .name("vxt-delta".into())
            .spawn(f)
            .map_err(|e| format!("could not start the delta thread: {e}"))?;
        handles.push(handle);
        Ok(())
    }

    /// Refuse new delta threads and wait for the ones still computing.
    pub(crate) fn close_and_join(&self) {
        let handles = {
            let mut threads = self.lock();
            threads.0 = true;
            std::mem::take(&mut threads.1)
        };
        for handle in handles {
            let _ = handle.join();
        }
    }

    /// Delta threads started and not yet joined.
    #[cfg(test)]
    fn pending(&self) -> usize {
        self.lock().1.len()
    }
}

/// Asks a running engine for its state. Cheap to clone; safe to use from any thread except the
/// audio thread.
#[derive(Clone)]
pub struct StateRequester {
    tx: mpsc::Sender<StateRequest>,
    /// Holds the payload buffer (`Shared::state_buffer`), so a refresher reuses one buffer instead
    /// of allocating (and faulting in) ~200 MB per refresh.
    shared: Arc<Shared>,
}

impl StateRequester {
    pub(crate) fn new(tx: mpsc::Sender<StateRequest>, shared: Arc<Shared>) -> Self {
        Self { tx, shared }
    }

    /// The delta of the engine's current state against its cached boot snapshot. The whole call,
    /// the worker's pause and the delta computation included, is bounded by `timeout`.
    ///
    /// # Errors
    /// Fails if the engine has stopped, does not reach a chunk boundary within `timeout` (for
    /// example while it boots), or the cached snapshot the delta needs is missing or unreadable.
    pub fn request(&self, timeout: Duration) -> Result<Vec<u8>, String> {
        self.request_timed(timeout).map(|(delta, _)| delta)
    }

    /// [`request`](Self::request), also reporting where the time went.
    ///
    /// # Errors
    /// As for [`request`](Self::request).
    pub fn request_timed(&self, timeout: Duration) -> Result<(Vec<u8>, StateTiming), String> {
        let deadline = std::time::Instant::now() + timeout;
        let (reply, captured) = mpsc::channel();
        let buffer = spare_lock(&self.shared.state_buffer).take().unwrap_or_default();
        let sent = std::time::Instant::now();
        self.tx.send(StateRequest { reply, buffer }).map_err(|_| "the engine has stopped".to_string())?;
        let captured = captured.recv_timeout(timeout).map_err(|e| match e {
            mpsc::RecvTimeoutError::Timeout => "the engine did not pause in time".to_string(),
            mpsc::RecvTimeoutError::Disconnected => "the engine stopped".to_string(),
        })?;
        let wait = sent.elapsed();
        let encode = captured.encode;
        let payload_bytes = captured.payload.len();

        // The base (kept after its first read), the page comparison and the compression run off the
        // worker, on a utility-class thread so they never compete with the audio threads. This call
        // waits for them only as long as the remaining time allows.
        let (done, result) = mpsc::channel();
        let shared = Arc::clone(&self.shared);
        self.shared.delta_threads.spawn(move || {
            let _utility = crate::qos::set_utility();
            let started = std::time::Instant::now();
            let Captured { payload, package, snap, .. } = captured;
            let outcome = base_with_crc(&snap)
                .map_err(|e| format!("reading the cached boot snapshot: {e}"))
                .map(|(base, crc)| delta::encode_delta_with_base_crc(&base, crc, &payload, &package));
            let delta_time = started.elapsed();
            // The payload buffer goes back for the next request, whatever the outcome.
            *spare_lock(&shared.state_buffer) = Some(payload);
            let _gone = done.send(outcome.map(|d| (d, delta_time)));
        })?;
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let (delta, delta_time) =
            result.recv_timeout(remaining).map_err(|_| "computing the state delta took too long".to_string())??;
        let timing = StateTiming { encode, wait, delta: delta_time, payload_bytes, delta_bytes: delta.len() };
        Ok((delta, timing))
    }
}

/// Rebuild the machine a delta describes on the cached boot snapshot `snap` (which must exist).
///
/// # Errors
/// Returns the reason the delta cannot be used: it is for another package or another emulator
/// snapshot version, the snapshot is unreadable or is not the base the delta was made against, or
/// the delta is damaged.
pub(crate) fn restore(delta_bytes: &[u8], package: &str, snap: &Path) -> Result<Machine, String> {
    let info = delta::inspect(delta_bytes).map_err(|e| format!("saved state: {e}"))?;
    if info.package != package {
        return Err("the saved state is for a different package".into());
    }
    if info.snapshot_version != machine::SNAPSHOT_VERSION {
        return Err(format!(
            "the saved state is for emulator snapshot version {}, this build uses {}",
            info.snapshot_version,
            machine::SNAPSHOT_VERSION
        ));
    }
    let base = base_payload(snap).map_err(|e| format!("reading the cached boot snapshot: {e}"))?;
    Machine::from_delta(&base, delta_bytes, package).map_err(|e| match e {
        DeltaError::BaseMismatch => "the saved state was made against a different boot snapshot".to_string(),
        other => format!("saved state: {other}"),
    })
}

/// Set a machine rebuilt from a saved state up for running: the settings the state does not keep
/// (idle skipping, the JIT, the DSP path and its capture). Unlike the boot's preparation this does
/// not set up the audio interrupt again: the saved state already holds that source, and setting it
/// up again would restart its schedule and so change what follows.
pub(crate) fn resume(m: &mut Machine, opts: &Options) -> Result<(), String> {
    m.idle_skip = opts.idle_skip;
    m.idle_profile = false;
    if opts.jit && m.jit_stats().is_none() {
        m.enable_jit()?;
    }
    if opts.jit {
        m.set_jit_async(opts.jit_async)?;
        m.set_block_timing(opts.jit_block_timing);
    }
    m.board.dsp_enabled = true;
    m.board.dsp.set_engine(opts.dsp_engine);
    m.board.dsp.set_capture_limit(usize::MAX);
    Ok(())
}

/// Release the notes a restored machine may still hold: all-notes-off on every channel. The saved
/// state keeps its voices as they were, so a note held at save time must not hang after the
/// restore, because the key-up that would end it was never heard by this machine.
pub(crate) fn release_held_notes(m: &mut Machine) {
    for channel in 0..16u8 {
        // Controller 123 is All Notes Off, on the MIDI port the worker feeds (serial port 1).
        m.board.soc.serial_rx_push(1, &[0xB0 | channel, 123, 0]);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Instant;

    use super::*;

    /// A delta still computing when the engine stops is waited for, and no delta thread starts
    /// after the stop: none can run on after the library that holds its code is unloaded.
    #[test]
    fn delta_threads_are_joined_and_refused_after_the_stop() {
        let threads = DeltaThreads::default();
        let finished = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&finished);
        threads
            .spawn(move || {
                std::thread::sleep(Duration::from_millis(200));
                flag.store(true, Ordering::SeqCst);
            })
            .expect("start a delta thread");
        assert_eq!(threads.pending(), 1);
        let started = Instant::now();
        threads.close_and_join();
        assert!(finished.load(Ordering::SeqCst), "the stop returned while the delta was computing");
        assert!(started.elapsed() >= Duration::from_millis(150));
        assert_eq!(threads.pending(), 0);
        assert!(threads.spawn(|| {}).is_err(), "a delta thread started after the stop");
    }

    /// Finished delta threads are joined by the next request, so a long-running engine keeps no
    /// list of dead threads.
    #[test]
    fn finished_delta_threads_are_reaped() {
        let threads = DeltaThreads::default();
        for _ in 0..3 {
            threads.spawn(|| {}).expect("start a delta thread");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(threads.pending(), 1, "only the newest thread is still listed");
        threads.close_and_join();
    }
}
