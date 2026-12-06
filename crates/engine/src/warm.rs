//! Cold-JIT warm-up.
//!
//! The block JIT compiles a block at about a millisecond each. Left to the worker, the first notes
//! and program changes stall it for a second or more, and the host hears that as silence. Two
//! measures keep that from happening. The live JIT compiles on the compile threads, and can be
//! tiered (`Options::jit_hot_after`): above 1, a block is interpreted until it has run that many
//! times, so code that runs once never costs a compile (the default, 1, compiles on first use). And
//! the engine learns which blocks a short scripted session runs often, on a fork of the machine that
//! runs unpaced, and queues the same entry points on the live machine's compile workers. The
//! workers install them while audio already plays; a block that is not installed yet runs
//! interpreted, which is exact. Waiting for the warm list before reporting ready would take seconds
//! (16 s to ready from the cache with synchronous compiles, 2 s when waiting for the workers) and
//! measured no better for dropouts.
//!
//! The scripted session does not cover the user's own sounds, so program changes in them would
//! still compile during play. The live JIT's entry points are therefore saved as a learned list in
//! the cache directory, every minute while playing and when the engine stops, merged with the
//! previous file and capped at `LEARNED_MAX` entries. The next start queues them after the scripted
//! list.
//!
//! Compilation reads the live machine's own memory and state (the fork is only used to find the
//! entry points), so every block is compiled from the bytes that the live machine executes. A
//! block whose code later changes is dropped by the JIT's page invalidation, as usual.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use machine::Machine;
use machine::dsp::CPU_HZ;
use sh4_jit::Key;

use crate::engine::Options;

/// File magic and format version of the entry-point cache.
const MAGIC: &[u8; 8] = b"VXTJIT03";
/// Most entries kept in the learned list: half the JIT's live-block limit (`MAX_LIVE`, 65,536), so
/// the list can never fill the cache.
const LEARNED_MAX: usize = 32_768;
/// Numbers the temporary files of `write_keys`, so that writers never share one.
static TMP_SEQ: AtomicU32 = AtomicU32::new(0);
/// Executions a block needs during the session to enter the warm list. Blocks that run less are
/// left to the live JIT, which compiles them once they are hot there.
const WARM_HOT_AFTER: u32 = 64;
/// Emulated length of the scripted session.
const SESSION_SECONDS: f64 = 7.5;
/// Longest run between two checks of the stop flag, in CPU cycles (10 ms of emulated time).
const CHUNK_CYCLES: u64 = CPU_HZ / 100;

/// Entry points (PC and key) of the blocks the session compiles, from the cache file when it
/// exists, else found by running the session on a fork of `base`. `None` if stopped meanwhile.
///
/// # Errors
/// Fails only if the fork cannot be made or the JIT cannot start on this host.
pub(crate) fn entry_points(
    base: &Machine,
    hot_after: u32,
    cache_dir: &Path,
    hash: &str,
    stop: &AtomicBool,
) -> Result<Option<Vec<(u32, Key)>>, String> {
    let path = cache_dir.join(format!("{hash}-v{}-jit-hot{hot_after}.keys", machine::SNAPSHOT_VERSION));
    if let Ok(keys) = read_keys(&path) {
        return Ok(Some(keys));
    }
    let Some(keys) = record(base, hot_after, stop)? else {
        return Ok(None);
    };
    // The cache is an optimisation: a failed write only means the session runs again next time.
    let _ = write_keys(&path, &keys);
    Ok(Some(keys))
}

/// The session: every program in turn, with a chord and a single note on each. Each entry is
/// `(seconds from the start, MIDI bytes)`, in time order.
fn script() -> Vec<(f64, Vec<u8>)> {
    let mut events = Vec::new();
    for k in 0..16u8 {
        let t = 0.2 + f64::from(k) * 0.45;
        let single = 0x30 + (k * 5) % 48;
        events.push((t, vec![0xc0, k]));
        events.push((t + 0.05, vec![0x90, 0x3c, 100]));
        events.push((t + 0.05, vec![0x90, 0x40, 100]));
        events.push((t + 0.05, vec![0x90, 0x43, 100]));
        events.push((t + 0.15, vec![0x90, single, 127]));
        events.push((t + 0.35, vec![0x80, 0x3c, 64]));
        events.push((t + 0.35, vec![0x80, 0x40, 64]));
        events.push((t + 0.35, vec![0x80, 0x43, 64]));
        events.push((t + 0.4, vec![0x80, single, 64]));
    }
    events
}

/// Run the session on a fork of `base` with the JIT on, and list the blocks it compiled.
fn record(base: &Machine, hot_after: u32, stop: &AtomicBool) -> Result<Option<Vec<(u32, Key)>>, String> {
    // The fork keeps the base's timing mode (`Machine::fork`), so its JIT runs as the live one does.
    let mut fork = base.fork()?;
    fork.enable_jit()?;
    if let Some(jit) = fork.jit.as_deref_mut() {
        jit.set_hot_after(hot_after);
    }
    let origin = fork.cycles;
    let end = origin + seconds_to_cycles(SESSION_SECONDS);
    let script = script();
    let mut next = 0;
    while fork.cycles < end {
        if stop.load(Ordering::Relaxed) {
            return Ok(None);
        }
        while let Some((at, bytes)) = script.get(next) {
            if origin + seconds_to_cycles(*at) > fork.cycles {
                break;
            }
            fork.board.soc.serial_rx_push(1, bytes);
            next += 1;
        }
        let script_end = script.get(next).map_or(end, |(at, _)| (origin + seconds_to_cycles(*at)).min(end));
        let target = script_end.min(fork.cycles + CHUNK_CYCLES).max(fork.cycles + 1);
        fork.run_cycles(target);
        fork.board.dsp.take_capture();
    }
    Ok(fork.jit.as_ref().map(|j| j.block_keys()))
}

#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss, reason = "a session length in seconds")]
fn seconds_to_cycles(seconds: f64) -> u64 {
    (seconds * CPU_HZ as f64) as u64
}

/// Queue the compile of `keys` on the live machine's compile worker (the JIT is tiered at
/// `hot_after` afterwards), reading the live machine's memory. Returns how many entries were queued
/// (compiled on the calling thread when the JIT has no worker). The code is installed as the workers
/// finish it, by the lookups the machine makes anyway; until then those blocks are interpreted. Stops
/// queuing early when `stop` is set.
pub(crate) fn precompile(m: &mut Machine, keys: &[(u32, Key)], hot_after: u32, stop: &AtomicBool) -> usize {
    let Machine { board, jit, .. } = m;
    let Some(jit) = jit.as_deref_mut() else {
        return 0;
    };
    let (requests, compiled) = (jit.stats.async_requests, jit.stats.compiled);
    jit.set_hot_after(1);
    for &(pc, key) in keys {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let _ = jit.lookup(board, pc, key);
    }
    jit.set_hot_after(hot_after);
    usize::try_from((jit.stats.async_requests - requests) + (jit.stats.compiled - compiled)).unwrap_or(usize::MAX)
}

fn read_keys(path: &Path) -> io::Result<Vec<(u32, Key)>> {
    let bytes = fs::read(path)?;
    let bad = || io::Error::new(io::ErrorKind::InvalidData, "bad JIT entry-point cache");
    if bytes.len() < 12 || &bytes[..8] != MAGIC {
        return Err(bad());
    }
    let count = u32::from_le_bytes(bytes[8..12].try_into().map_err(|_| bad())?) as usize;
    if bytes.len() != 12 + 5 * count {
        return Err(bad());
    }
    Ok(bytes[12..]
        .chunks_exact(5)
        .map(|c| (u32::from_le_bytes([c[0], c[1], c[2], c[3]]), Key::from_bits(c[4])))
        .collect())
}

fn write_keys(path: &Path, keys: &[(u32, Key)]) -> io::Result<()> {
    let mut bytes = Vec::with_capacity(12 + 5 * keys.len());
    bytes.extend_from_slice(MAGIC);
    bytes.extend_from_slice(&(keys.len() as u32).to_le_bytes());
    for &(pc, key) in keys {
        bytes.extend_from_slice(&pc.to_le_bytes());
        bytes.push(key.bits());
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("keys.{}.{seq}.tmp", std::process::id()));
    if let Err(e) = fs::write(&tmp, bytes).and_then(|()| fs::rename(&tmp, path)) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// The learned list's file for the package `hash`.
pub(crate) fn learned_path(cache_dir: &Path, hash: &str) -> PathBuf {
    cache_dir.join(format!("{hash}-v{}-jit-learned.keys", machine::SNAPSHOT_VERSION))
}

/// Save `keys` (the live JIT's entry points) as the learned list at `path`: the given keys first,
/// then the entries of the existing file that are not among them, at most `LEARNED_MAX` in all.
///
/// # Errors
/// Fails if the file cannot be written. An unreadable existing file is ignored.
pub(crate) fn save_learned(path: &Path, keys: Vec<(u32, Key)>) -> io::Result<()> {
    let mut seen = HashSet::new();
    let mut merged: Vec<(u32, Key)> = keys.into_iter().filter(|e| seen.insert(*e)).collect();
    if let Ok(old) = read_keys(path) {
        merged.extend(old.into_iter().filter(|e| seen.insert(*e)));
    }
    merged.truncate(LEARNED_MAX);
    write_keys(path, &merged)
}

/// Set up the live machine's JIT for the worker: tiered at `opts.jit_hot_after`, and, when
/// `opts.warm_jit` is set, the blocks of the scripted session compiled before the worker starts
/// producing audio. A failure leaves the JIT to compile on demand, as before.
pub(crate) fn warm_up(m: &mut Machine, opts: &Options, cache_dir: &Path, hash: &str, stop: &AtomicBool) {
    let hot = opts.jit_hot_after.max(1);
    let Some(jit) = m.jit.as_deref_mut() else {
        return;
    };
    jit.set_hot_after(hot);
    if !opts.warm_jit {
        return;
    }
    let started = std::time::Instant::now();
    let warm_hot = WARM_HOT_AFTER.max(hot);
    // A failed scripted session leaves the learned list alone; it is still queued.
    let mut keys = match entry_points(m, warm_hot, cache_dir, hash, stop) {
        Ok(Some(keys)) => keys,
        Ok(None) => return,
        Err(_) => Vec::new(),
    };
    let mut seen: HashSet<(u32, Key)> = keys.iter().copied().collect();
    let scripted = keys.len();
    if let Ok(learned) = read_keys(&learned_path(cache_dir, hash)) {
        keys.extend(learned.into_iter().filter(|e| seen.insert(*e)));
    }
    let added = keys.len() - scripted;
    let found = started.elapsed();
    let queued = precompile(m, &keys, hot, stop);
    if std::env::var_os("VXT_WARM_LOG").is_some() {
        eprintln!(
            "warm-up: {} entry points ({} learned, {} queued or compiled) found in {:.2} s, handed over in {:.3} s",
            keys.len(),
            added,
            queued,
            found.as_secs_f64(),
            started.elapsed().saturating_sub(found).as_secs_f64()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh directory for one test, under the system temp dir, named by process and test.
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("vxt-warm-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create test directory");
        dir
    }

    #[test]
    fn save_learned_merges_and_dedups() {
        let dir = scratch("merge");
        let path = dir.join("learned.keys");
        let k = Key::from_bits(0);
        save_learned(&path, vec![(0x100, k), (0x200, k)]).expect("first save");
        save_learned(&path, vec![(0x200, k), (0x300, k)]).expect("second save");
        let back = read_keys(&path).expect("read back");
        assert_eq!(back, vec![(0x200, k), (0x300, k), (0x100, k)]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_learned_caps_the_list() {
        let dir = scratch("cap");
        let path = dir.join("learned.keys");
        let k = Key::from_bits(0);
        let given: Vec<(u32, Key)> = (0..LEARNED_MAX as u32 + 10).map(|i| (0x1000 + 4 * i, k)).collect();
        save_learned(&path, given.clone()).expect("save");
        let back = read_keys(&path).expect("read back");
        assert_eq!(back.len(), LEARNED_MAX);
        assert_eq!(back[0], given[0]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_keys_rejects_a_truncated_file() {
        let dir = scratch("truncated");
        let path = dir.join("cut.keys");
        let mut bytes = MAGIC.to_vec();
        bytes.extend_from_slice(&2u32.to_le_bytes());
        bytes.extend_from_slice(&[0x00, 0x01, 0x00, 0x00, 0x00]);
        fs::write(&path, bytes).expect("write");
        assert!(read_keys(&path).is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}
