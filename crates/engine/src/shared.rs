//! State shared between the worker thread, the audio side and the handle.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use crate::Status;
use crate::card_sysex::{CardImage, PatchNames};
use crate::disk::DiskResult;
use crate::flow::FlowResult;
use crate::p00::PatchLoadResult;
use crate::patch_save::PatchSaveResult;
use crate::pc_card::{CardFileResult, CardStatus};
use crate::state::{DeltaThreads, RestoreReport};
use crate::synth_state::{SynthCatalog, SynthState};

/// `Options::host_pull_frames` by default: the plugin's floor for a 512-frame block (the block, the
/// converter's 256-frame pull and a 64-frame chunk margin).
pub(crate) const DEFAULT_HOST_PULL: usize = 832;

/// Counters and published state. Everything here is lock-free except the status,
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
    /// When set, the worker publishes the synth state about 60 times per second.
    pub state_publishing: AtomicBool,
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
    /// Blocks the JIT installed from the code cache, and the length of the warm-up list (set once): the
    /// scripted plus learned entry points, including those `precompile` skips as covered by a block already queued.
    pub jit_cached: AtomicU64,
    pub jit_warm_entries: AtomicU64,
    /// JIT compile jobs sent to the compile worker and not yet installed (the warm-up burst draining).
    /// Loads from the on-disk code cache are not counted.
    pub jit_pending: AtomicU64,
    /// Native DSP counters, refreshed a few times a second: frames run by the interpreter and by
    /// kernels, kernel compiles and failed compiles. And the kernel gate's last decision.
    pub dsp_interpreted: AtomicU64,
    pub dsp_native: AtomicU64,
    pub dsp_compiles: AtomicU64,
    pub dsp_failed: AtomicU64,
    pub dsp_gate: Mutex<String>,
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
    /// The VC-1's selected patch in its memory set (0 to 63), `u64::MAX` while none is known.
    pub card_program: AtomicU64,
    /// Fill (engine frames) the host asks the worker to keep queued. The worker reads it every
    /// iteration, so a change applies without restarting the machine.
    pub fill_setting: AtomicUsize,
    /// The fill the worker keeps now and what of it is a boost, published together (see
    /// [`Shared::publish_fill`]). The fill is the setting, or more while it rides out underruns: MIDI is
    /// stamped this far ahead, because that is how far the machine runs ahead of the audio side. The boost
    /// is what of it is queued ahead for a state capture's pause, not for underruns: zero but for about a
    /// second around a capture that needed it.
    fill: AtomicU64,
    /// Set by the audio side while it holds the pre-buffer back (see `AudioPort::set_boost_held`).
    /// While set, the worker raises no pre-buffer for a capture and answers a capture waiting for one
    /// `Behind`.
    pub boost_held: AtomicBool,
    /// Times the audio side skipped boosted audio (see `AudioPort::skip_boost`), counted up by it.
    pub boost_skips: AtomicU64,
    /// The `boost_skips` value the worker has acted on: stored by the worker once it has published the
    /// fill without the boost (see `publish_fill`). Until it matches `boost_skips`, the audio side stamps
    /// MIDI at the fill that is left after the skip (see `AudioPort::target_fill`).
    pub boost_skips_done: AtomicU64,
    /// Engine frames the audio side skipped in all, as a statistic. The frames it did hand out are
    /// `consumed` less this.
    pub skipped_frames: AtomicU64,
    /// Skips the audio side took, silent and forced alike (profiling builds only). The forced ones are
    /// also counted in `skips_forced`.
    #[cfg(feature = "profiling")]
    pub skips_popped: AtomicU64,
    /// Skips the audio side refused for loud excess (profiling builds only): the boost was
    /// acknowledged and the excess left to play out.
    #[cfg(feature = "profiling")]
    pub skips_loud: AtomicU64,
    /// Skips the audio side took for loud excess while the transport plays or input is used (profiling
    /// builds only): the excess is dropped with the crossfade, as a silent one is.
    #[cfg(feature = "profiling")]
    pub skips_forced: AtomicU64,
    /// Frames of pre-buffer the worker raised for state captures (profiling builds only): a capture
    /// that may not boost raises none.
    #[cfg(feature = "profiling")]
    pub capture_boost_raised: AtomicU64,
    /// The most engine frames the audio side takes in one host callback (a block, converted, and
    /// what the rate converter pulls ahead), as the plugin knows it. A capture keeps at least this,
    /// and at least the fill target, queued throughout its pause.
    pub host_pull: AtomicUsize,
    /// The least fill the plugin keeps for the host (its BUFFER floor, with the late-thread stall margin;
    /// see `vxt_plugin`'s `fill_floor`), as the audio side says it. An unboosted capture keeps the larger of
    /// this and `host_pull` queued, plus the fill's margin. Zero says it is not known. Lock-free.
    pub fill_floor: AtomicUsize,
    /// The buffer the worker encodes a state payload into: filled once before the engine reports
    /// ready (so its pages are resident), and handed back after every request. Kept here, not in
    /// a requester, because the plugin makes a new requester for each save.
    pub state_buffer: Mutex<Option<Vec<u8>>>,
    /// The patch-memory copy of a preset read (`StateRequester::request_preset`), handed back after
    /// every read the same way as `state_buffer`.
    pub preset_buffer: Mutex<Option<Vec<u8>>>,
    /// When the read that took `preset_buffer` gives up (its deadline): while the buffer is out and
    /// this is still ahead, a read is in flight, and a missing buffer means it is refused. Once it is
    /// past, the buffer was lost with its read, and a new one is made (see `request_preset`).
    pub preset_read_until: Mutex<Option<std::time::Instant>>,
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
    /// Outcome of the last `SavePatch` input, taken by the handle once it has been read.
    pub patch_save: Mutex<Option<PatchSaveResult>>,
    /// Outcomes of finished `Disk` inputs, oldest first, taken by the handle.
    pub disk_results: Mutex<VecDeque<DiskResult>>,
    /// Outcomes of finished `Flow` inputs, oldest first, taken by the handle.
    pub flow_results: Mutex<VecDeque<FlowResult>>,
    /// A flow is queued or running (it holds the synth's panel).
    pub flow_busy: AtomicBool,
    /// The V-Synth OS's MIDI task is hung (see `synth_state::midi_hang_shape`): a state capture is
    /// answered busy until the worker has seen its MIDI-in ring move again.
    pub midi_hung: AtomicBool,
    /// Lines for perf.log about the MIDI clock guard, oldest first, each with its wall time (profiling
    /// builds only).
    #[cfg(feature = "profiling")]
    pub guard_lines: Mutex<VecDeque<(f64, String)>>,
    /// The `vxt-delta` threads of state requests, joined when the engine handle is dropped.
    pub delta_threads: DeltaThreads,
    /// Payload buffers the worker had no helper thread to free on (the engine was stopping): kept
    /// here and freed with the engine, never on the worker.
    pub parked_buffers: Mutex<Vec<Vec<u8>>>,
    /// The PC card slot as the worker last published it.
    pub card_status: Mutex<CardStatus>,
    /// Outcomes of finished card operations, oldest first, taken by the handle.
    pub card_results: Mutex<VecDeque<CardFileResult>>,
    /// Card operations sent that the worker has not yet taken and published as queued.
    pub card_pending_in: AtomicU64,
    /// Inputs of any kind sent on the panel channel that the worker has not yet taken off it.
    /// Counted before the send. A state capture gives way while this is not zero.
    pub panel_in: AtomicU64,
}

impl Shared {
    pub fn new(fill: usize) -> Self {
        Self {
            #[cfg(feature = "profiling")]
            profile: Mutex::new(crate::engine::ProfileCounters::default()),
            status: Mutex::new(Status::Starting),
            underrun_calls: AtomicU64::new(0),
            underrun_frames: AtomicU64::new(0),
            produced_frames: AtomicU64::new(0),
            dropped_midi: AtomicU64::new(0),
            dropped_frames: AtomicU64::new(0),
            state_publishing: AtomicBool::new(false),
            ready: AtomicBool::new(false),
            controllers_assigned: AtomicBool::new(false),
            clock_external: AtomicBool::new(false),
            cycles: AtomicU64::new(0),
            skipped_cycles: AtomicU64::new(0),
            busy_nanos: AtomicU64::new(0),
            jit_block_steps: AtomicU64::new(0),
            jit_fallback_steps: AtomicU64::new(0),
            jit_compiled: AtomicU64::new(0),
            jit_cached: AtomicU64::new(0),
            jit_warm_entries: AtomicU64::new(0),
            jit_pending: AtomicU64::new(0),
            dsp_interpreted: AtomicU64::new(0),
            dsp_native: AtomicU64::new(0),
            dsp_compiles: AtomicU64::new(0),
            dsp_failed: AtomicU64::new(0),
            dsp_gate: Mutex::new(String::new()),
            synth_state: Mutex::new(None),
            synth_catalog: Mutex::new(None),
            restore: Mutex::new(RestoreReport::NotRequested),
            card_image: Mutex::new(None),
            card_names: Mutex::new(None),
            sysex_queued: AtomicU64::new(0),
            card_program: AtomicU64::new(u64::MAX),
            pending_in: AtomicU64::new(0),
            file_pending_in: AtomicU64::new(0),
            file_queued: AtomicU64::new(0),
            patch_load: Mutex::new(None),
            patch_save: Mutex::new(None),
            disk_results: Mutex::new(VecDeque::new()),
            flow_results: Mutex::new(VecDeque::new()),
            flow_busy: AtomicBool::new(false),
            midi_hung: AtomicBool::new(false),
            #[cfg(feature = "profiling")]
            guard_lines: Mutex::new(VecDeque::new()),
            fill_setting: AtomicUsize::new(fill),
            fill: AtomicU64::new(pack_fill(fill, 0)),
            boost_held: AtomicBool::new(false),
            boost_skips: AtomicU64::new(0),
            boost_skips_done: AtomicU64::new(0),
            skipped_frames: AtomicU64::new(0),
            #[cfg(feature = "profiling")]
            skips_popped: AtomicU64::new(0),
            #[cfg(feature = "profiling")]
            skips_loud: AtomicU64::new(0),
            #[cfg(feature = "profiling")]
            skips_forced: AtomicU64::new(0),
            #[cfg(feature = "profiling")]
            capture_boost_raised: AtomicU64::new(0),
            host_pull: AtomicUsize::new(DEFAULT_HOST_PULL),
            fill_floor: AtomicUsize::new(0),
            state_buffer: Mutex::new(None),
            preset_buffer: Mutex::new(None),
            preset_read_until: Mutex::new(None),
            delta_threads: DeltaThreads::default(),
            parked_buffers: Mutex::new(Vec::new()),
            card_status: Mutex::new(CardStatus::default()),
            card_results: Mutex::new(VecDeque::new()),
            card_pending_in: AtomicU64::new(0),
            panel_in: AtomicU64::new(0),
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

    /// Publish the fill the worker keeps and its boost together: the audio side reads both with
    /// [`Shared::load_fill`], so it never pairs a new boost with an old fill. Release, for the
    /// worker's later `boost_skips_done` store to order after it.
    pub fn publish_fill(&self, live: usize, boost: usize) {
        self.fill.store(pack_fill(live, boost), Ordering::Release);
    }

    /// The fill and the boost last published with [`Shared::publish_fill`], as `(live, boost)`.
    #[must_use]
    pub fn load_fill(&self) -> (usize, usize) {
        unpack_fill(self.fill.load(Ordering::Acquire))
    }
}

/// The live fill (low half) and the boost (high half) as one word. A value that does not fit half a word
/// saturates: no ring is that large.
fn pack_fill(live: usize, boost: usize) -> u64 {
    let live = u32::try_from(live).unwrap_or(u32::MAX);
    let boost = u32::try_from(boost).unwrap_or(u32::MAX);
    (u64::from(boost) << 32) | u64::from(live)
}

/// Inverse of [`pack_fill`].
fn unpack_fill(word: u64) -> (usize, usize) {
    let live = usize::try_from(word & u64::from(u32::MAX)).unwrap_or(usize::MAX);
    let boost = usize::try_from(word >> 32).unwrap_or(usize::MAX);
    (live, boost)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The live fill and the boost come back as they were packed, at the ends of the range too.
    #[test]
    fn the_fill_pair_round_trips_through_one_word() {
        for (live, boost) in [(0, 0), (4096, 0), (0, 600), (1000, 600), (u32::MAX as usize, u32::MAX as usize)] {
            assert_eq!(unpack_fill(pack_fill(live, boost)), (live, boost), "live {live}, boost {boost}");
        }
    }

    /// A published pair is read back whole: the boost is never read with a live fill from another publish.
    #[test]
    fn a_published_fill_is_read_back_as_one_pair() {
        let shared = Shared::new(4096);
        assert_eq!(shared.load_fill(), (4096, 0));
        shared.publish_fill(1465, 441);
        assert_eq!(shared.load_fill(), (1465, 441));
        shared.publish_fill(1024, 0);
        assert_eq!(shared.load_fill(), (1024, 0));
    }
}
