//! State shared between the worker thread, the audio side and the handle.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use crate::Status;
use crate::card_sysex::{CardImage, PatchNames};
use crate::p00::PatchLoadResult;
use crate::state::{DeltaThreads, RestoreReport};
use crate::synth_state::{SynthCatalog, SynthState};

/// Latest published 4× HD vector framebuffer (`1280×960` RGBA) plus the most recent dirty sub-rect
/// patch so the GUI thread can use `texture.set_partial` (~40 KB instead of 4.9 MB) on incremental
/// updates like knob turns, list navigation, and menu opens.
#[derive(Clone, Default)]
pub(crate) struct HdBuffer {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
    pub generation: u64,
    /// Generation corresponding to `patch_rect` / `patch_rgba` (matches `generation` when the
    /// latest update touched a strict sub-rectangle of the canvas).
    pub patch_gen: u64,
    /// Exclusive dirty bounds `[x0, y0, x1, y1]` for `patch_rgba`.
    pub patch_rect: [usize; 4],
    /// Tightly packed `(x1 - x0) * (y1 - y0) * 4` RGBA bytes for `patch_rect`.
    pub patch_rgba: Vec<u8>,
}

/// Counters and published state. Everything here is lock-free except the status and framebuffer,
/// which the audio side never touches.
pub(crate) struct Shared {
    pub status: Mutex<Status>,
    /// Audio calls that found fewer frames than requested.
    pub underrun_calls: AtomicU64,
    /// Frames the audio side had to fill with silence.
    pub underrun_frames: AtomicU64,
    /// Stereo frames the worker pushed into the ring.
    pub produced_frames: AtomicU64,
    /// MIDI sends refused because the queue was full. The caller keeps the message and retries
    /// (see `AudioPort::send_midi`), so this counts attempts, not lost messages.
    pub dropped_midi: AtomicU64,
    /// Worker frames that did not fit the ring (should stay zero).
    pub dropped_frames: AtomicU64,
    /// When set, the worker publishes the framebuffer about 30 times per second.
    pub framebuffer_enabled: AtomicBool,
    /// Requests the HD path. Setting it does not change what the worker publishes yet: the HD path
    /// is not wired up. Nothing calls `Machine::set_hd_recording`, so the worker does not intercept
    /// `vapp1` draw calls, and `hd_framebuffer` is never written and stays empty (the API returns
    /// `None`). The 320×240 VRAM framebuffer is published as before.
    pub hd_enabled: AtomicBool,
    /// Set once the worker is producing audio.
    pub ready: AtomicBool,
    /// Set once the V-Synth's controller CC assignments have left the worker's `SysEx` outbox, so a CC
    /// sent after this reaches the OS after them. Only the V-Synth sets it.
    pub controllers_assigned: AtomicBool,
    /// Whether the XT should take its clock from MIDI (the host drives it with `F8` ticks). The
    /// worker sends the matching System setting once the V-Synth OS is up, and again when this flips.
    pub clock_external: AtomicBool,
    /// Machine cycles and idle-skipped cycles, as of the last chunk.
    pub cycles: AtomicU64,
    pub skipped_cycles: AtomicU64,
    /// Nanoseconds the worker has spent running the machine.
    pub busy_nanos: AtomicU64,
    /// JIT counters as of the last chunk: steps run in compiled blocks, steps interpreted, blocks compiled.
    pub jit_block_steps: AtomicU64,
    pub jit_fallback_steps: AtomicU64,
    pub jit_compiled: AtomicU64,
    /// Native DSP counters, refreshed a few times a second: frames run by the interpreter and by
    /// kernels, kernel compiles and failed compiles. And the kernel gate's last decision.
    pub dsp_interpreted: AtomicU64,
    pub dsp_native: AtomicU64,
    pub dsp_compiles: AtomicU64,
    pub dsp_failed: AtomicU64,
    /// Program and erase commands the machine sent to its flash.
    pub storage_writes: AtomicU64,
    pub dsp_gate: Mutex<String>,
    /// Latest published framebuffer, `0x00RRGGBB` pixels.
    pub framebuffer: Mutex<Vec<u32>>,
    /// Latest 4× HD vector framebuffer (`1280×960` RGBA). Not written yet; see `hd_enabled`.
    pub hd_framebuffer: Mutex<HdBuffer>,
    /// Latest live V-Synth XT Temporary Patch state read directly from `xt_ram`.
    pub synth_state: Mutex<Option<SynthState>>,
    /// Static 512-patch + PCM waveform catalog loaded once at startup.
    pub synth_catalog: Mutex<Option<Arc<SynthCatalog>>>,
    /// Whether the saved state was used, or why it was not.
    pub restore: Mutex<RestoreReport>,
    /// Latest card temporary-area image (VC-1 / VC-2 only), updated when a DT1 changes it.
    pub card_image: Mutex<Option<CardImage>>,
    /// Latest card stored-patch names (VC-1 / VC-2 only), updated when a DT1 changes one.
    pub card_names: Mutex<Option<PatchNames>>,
    /// Messages waiting in the worker's `SysEx` outbox, as of the worker's last update (Release).
    pub sysex_queued: AtomicU64,
    /// Fill (engine frames) the host asks the worker to keep queued. The worker reads it every
    /// iteration, so a change applies without restarting the machine.
    pub fill_setting: AtomicUsize,
    /// Fill the worker is keeping now: the setting, or more while it rides out underruns. MIDI is
    /// stamped this far ahead, because that is how far the machine runs ahead of the audio side.
    pub fill_live: AtomicUsize,
    /// The buffer the worker encodes a state payload into: filled once before the engine reports
    /// ready (so its pages are resident), and handed back after every request. Kept here, not in
    /// a requester, because the plugin makes a new requester for each save.
    pub state_buffer: Mutex<Option<Vec<u8>>>,
    /// Messages handed to `send_midi_raw` that the worker has not yet taken off its channel. Counted
    /// before the send, so it covers messages the worker has not reached yet.
    pub pending_in: AtomicU64,
    /// Machine-level counters, refreshed by the worker each chunk (profiling builds only).
    #[cfg(feature = "profiling")]
    pub profile: Mutex<crate::engine::ProfileCounters>,
    /// Messages of a loaded `.syx` file handed to `send_sysex_file` that the worker has not yet taken
    /// off its channel. Counted before the send, like `pending_in`.
    pub file_pending_in: AtomicU64,
    /// Loaded-file messages waiting in the worker's `SysEx` outbox, as of the worker's last update (Release).
    pub file_queued: AtomicU64,
    /// Outcome of the last `LoadPatches` input, taken by the handle once it has been read.
    pub patch_load: Mutex<Option<PatchLoadResult>>,
    /// The `vxt-delta` threads of state requests, joined when the engine handle is dropped.
    pub delta_threads: DeltaThreads,
}

impl Shared {
    pub fn new(pixels: usize, fill: usize) -> Self {
        Self {
            #[cfg(feature = "profiling")]
            profile: Mutex::new(crate::engine::ProfileCounters::default()),
            status: Mutex::new(Status::Starting),
            underrun_calls: AtomicU64::new(0),
            underrun_frames: AtomicU64::new(0),
            produced_frames: AtomicU64::new(0),
            dropped_midi: AtomicU64::new(0),
            dropped_frames: AtomicU64::new(0),
            framebuffer_enabled: AtomicBool::new(false),
            hd_enabled: AtomicBool::new(false),
            ready: AtomicBool::new(false),
            controllers_assigned: AtomicBool::new(false),
            clock_external: AtomicBool::new(false),
            cycles: AtomicU64::new(0),
            skipped_cycles: AtomicU64::new(0),
            busy_nanos: AtomicU64::new(0),
            jit_block_steps: AtomicU64::new(0),
            jit_fallback_steps: AtomicU64::new(0),
            jit_compiled: AtomicU64::new(0),
            dsp_interpreted: AtomicU64::new(0),
            dsp_native: AtomicU64::new(0),
            dsp_compiles: AtomicU64::new(0),
            dsp_failed: AtomicU64::new(0),
            storage_writes: AtomicU64::new(0),
            dsp_gate: Mutex::new(String::new()),
            framebuffer: Mutex::new(vec![0; pixels]),
            hd_framebuffer: Mutex::new(HdBuffer::default()),
            synth_state: Mutex::new(None),
            synth_catalog: Mutex::new(None),
            restore: Mutex::new(RestoreReport::NotRequested),
            card_image: Mutex::new(None),
            card_names: Mutex::new(None),
            sysex_queued: AtomicU64::new(0),
            pending_in: AtomicU64::new(0),
            file_pending_in: AtomicU64::new(0),
            file_queued: AtomicU64::new(0),
            patch_load: Mutex::new(None),
            fill_setting: AtomicUsize::new(fill),
            fill_live: AtomicUsize::new(fill),
            state_buffer: Mutex::new(None),
            delta_threads: DeltaThreads::default(),
        }
    }

    pub fn set_restore(&self, report: RestoreReport) {
        if let Ok(mut r) = self.restore.lock() {
            *r = report;
        }
    }

    pub fn restore(&self) -> RestoreReport {
        self.restore.lock().map_or(RestoreReport::NotRequested, |r| r.clone())
    }

    pub fn set_status(&self, status: Status) {
        if let Ok(mut s) = self.status.lock() {
            *s = status;
        }
    }

    pub fn status(&self) -> Status {
        self.status.lock().map_or(Status::Failed("status lock poisoned".into()), |s| s.clone())
    }

    pub fn add(counter: &AtomicU64, by: u64) {
        counter.fetch_add(by, Ordering::Relaxed);
    }
}
