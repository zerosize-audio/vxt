//! The compile worker: a thread that owns a Cranelift module and turns regions into finished
//! functions, so that the emulation thread never generates code (see `docs/jit.md`, *Asynchronous
//! compilation*).
//!
//! A job carries a [`Region`] (plain data: the steps and keys read from guest memory on the
//! emulation thread) and gets back the function's address, its profile counters and the region
//! itself. The module lives on the worker thread only, so it never has to be `Send`. Code is
//! never called from the worker. The emulation thread installs a result after checking that the
//! guest bytes it was compiled from are still there (see `Jit::accept`).

use std::cell::Cell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::JoinHandle;
use std::time::Instant;

use cranelift_jit::JITModule;
use cranelift_module::FuncId;

use crate::codegen;
use crate::region::Region;

/// A finished function, as the worker hands it back.
pub(crate) struct Built {
    /// Address of the function (a `runtime::BlockFn`). Valid while the module that defined it lives.
    pub func: usize,
    /// Profile counters (empty unless profiling).
    pub counters: Box<[Cell<u64>]>,
    /// Kind of each counter.
    pub kinds: Vec<u8>,
    /// Nanoseconds spent generating and finalizing the code.
    pub nanos: u64,
}

/// Generate, define and finalize one function in `module`. The synchronous path and the worker
/// both compile through this, so their code is the same. `block_timing` is the cache's timing mode
/// (see `Jit::set_block_timing`).
pub(crate) fn build(
    module: &mut JITModule,
    helper: FuncId,
    name: &str,
    region: &Region,
    hot: Option<u64>,
    profile: bool,
    block_timing: bool,
) -> Result<Built, String> {
    let started = Instant::now();
    let compiled = codegen::compile_region(module, helper, name, region, hot, profile, block_timing)?;
    module.finalize_definitions().map_err(|e| e.to_string())?;
    let func = module.get_finalized_function(compiled.func) as usize;
    let nanos = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
    Ok(Built { func, counters: compiled.counters, kinds: compiled.kinds, nanos })
}

/// A request for the worker.
pub(crate) struct Job {
    /// Request id, unique over the life of the cache (see `Jit::pending`).
    pub id: u64,
    /// The block to compile (one unit).
    pub region: Region,
    /// Whether to add profile counters.
    pub profile: bool,
    /// The timing mode to generate code for (see `Jit::set_block_timing`).
    pub block_timing: bool,
}

/// A finished request: the region comes back with the result.
pub(crate) struct Done {
    /// The request id.
    pub id: u64,
    /// The region that was compiled.
    pub region: Region,
    /// The code, or why it could not be made.
    pub result: Result<Built, String>,
}

enum Msg {
    Job(Job),
    /// The cache was flushed: start a new module (dropping the old code).
    Reset,
}

/// Handle to the compile threads. Each thread owns its own module; jobs are dealt to them in turn.
/// Dropping the handle stops the threads after the jobs in progress.
pub(crate) struct Worker {
    jobs: Vec<Sender<Msg>>,
    rx: Receiver<Done>,
    cancel: Arc<AtomicBool>,
    handles: Vec<JoinHandle<()>>,
    next: usize,
    /// How many of the threads take new requests (the first `active`).
    active: usize,
}

impl Worker {
    /// Start `threads` compile threads, each with its own module. Fails if Cranelift cannot target
    /// this host.
    pub(crate) fn spawn(threads: usize) -> Result<Self, String> {
        // Check on this thread that a module can be made, so the error reaches the caller.
        let probe = codegen::new_module()?;
        drop(probe);
        let (done_tx, rx) = channel::<Done>();
        let cancel = Arc::new(AtomicBool::new(false));
        // Built up in place, so a thread that cannot be started drops the handle, and the threads
        // already started are stopped and joined rather than left running.
        let mut worker = Self { jobs: Vec::new(), rx, cancel, handles: Vec::new(), next: 0, active: 1 };
        for i in 0..threads.max(1) {
            let (tx, job_rx) = channel::<Msg>();
            let done = done_tx.clone();
            let stop = Arc::clone(&worker.cancel);
            let handle = std::thread::Builder::new()
                .name(format!("sh4-jit-compile-{i}"))
                .spawn(move || {
                    background_qos();
                    serve(&job_rx, &done, &stop);
                })
                .map_err(|e| e.to_string())?;
            worker.jobs.push(tx);
            worker.handles.push(handle);
        }
        worker.active = worker.jobs.len();
        Ok(worker)
    }

    /// Deal new requests to the first `n` threads (at least one, at most all). The others keep
    /// running and keep the code they compiled: their modules own it, so they are not dropped.
    pub(crate) fn set_active(&mut self, n: usize) {
        if self.jobs.is_empty() {
            return;
        }
        self.active = n.clamp(1, self.jobs.len());
    }

    /// Queue a request on the next active thread.
    pub(crate) fn submit(&mut self, job: Job) {
        if self.jobs.is_empty() {
            return;
        }
        let i = self.next % self.active;
        self.next = self.next.wrapping_add(1);
        let _ = self.jobs[i].send(Msg::Job(job));
    }

    /// Start a new module on every thread (after a flush), including the idle ones.
    pub(crate) fn reset(&self) {
        for tx in &self.jobs {
            let _ = tx.send(Msg::Reset);
        }
    }

    /// The next finished request, if one is ready. Never blocks.
    pub(crate) fn try_recv(&self) -> Option<Done> {
        self.rx.try_recv().ok()
    }

    /// Block until the next finished request arrives.
    pub(crate) fn recv_blocking(&self) -> Option<Done> {
        self.rx.recv().ok()
    }
}

impl Drop for Worker {
    /// Stops the threads: jobs still queued are dropped, the ones in progress finish, then the
    /// threads join.
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        self.jobs.clear();
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
    }
}

/// A thread's body: serve jobs until the handle is dropped.
fn serve(jobs: &Receiver<Msg>, done: &Sender<Done>, stop: &AtomicBool) {
    let mut module = codegen::new_module().ok();
    let mut seq = 0u64;
    while let Ok(msg) = jobs.recv() {
        if stop.load(Ordering::Acquire) {
            break;
        }
        match msg {
            Msg::Reset => module = codegen::new_module().ok(),
            Msg::Job(job) => {
                let result = match module.as_mut() {
                    Some((m, helper)) => {
                        seq += 1;
                        let name = format!("sh4_async_{seq}");
                        let helper = *helper;
                        let region = &job.region;
                        // A panic in code generation must not take the thread down: the request
                        // fails and its block stays interpreted.
                        match catch_unwind(AssertUnwindSafe(|| build(m, helper, &name, region, None, job.profile, job.block_timing))) {
                            Ok(r) => r,
                            Err(_) => Err("code generation panicked".to_string()),
                        }
                    }
                    None => Err("no code generator on the compile thread".to_string()),
                };
                if done.send(Done { id: job.id, region: job.region, result }).is_err() {
                    break;
                }
            }
        }
    }
}

/// Put the calling compile thread in the utility `QoS` class (macOS), so compiling never competes
/// with the host's audio threads or the emulation thread. A pending block simply runs in the
/// interpreter a little longer. No effect elsewhere.
#[cfg(target_os = "macos")]
fn background_qos() {
    /// `QOS_CLASS_UTILITY` from `<sys/qos.h>`.
    const UTILITY: u32 = 0x11;
    unsafe extern "C" {
        fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
    }
    // SAFETY: takes a QoS class constant and a priority offset; it only changes the calling
    // thread's scheduling class and reads no memory of ours.
    let _ = unsafe { pthread_set_qos_class_self_np(UTILITY, 0) };
}

#[cfg(not(target_os = "macos"))]
fn background_qos() {}

#[cfg(test)]
mod tests {
    use super::Worker;

    #[test]
    fn set_active_clamps_to_the_thread_count() {
        let mut worker = Worker::spawn(3).expect("a compile thread");
        worker.set_active(0);
        assert_eq!(worker.active, 1);
        worker.set_active(9);
        assert_eq!(worker.active, 3);
        worker.set_active(2);
        assert_eq!(worker.active, 2);
    }
}
