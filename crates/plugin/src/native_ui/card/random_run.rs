//! The card's RANDOM run: a roll or an UNDO as a state machine the editor ticks once per frame.
//!
//! A run mutes the output, sends the writes that take the card to the target, waits until the card
//! reports them back, and only then lets the sound return:
//!
//! `Muting` (until the output is acknowledged muted, or 50 ms) → `Sending` (all messages handed to
//! the engine; ends when none is still queued, or after `bytes × 1 ms + 5 s`) → `Settling` (ends when
//! the newest readback shows the pass's writes, when no newer image has come for 400 ms since the
//! queue drained, or after 2 s) → `Unmuting` (held 150 ms more).
//!
//! A VC-2 run that changes a type makes two passes: the types first, then the values written over the
//! readback the first pass produced, since the card resets the bytes of a type it has changed. The
//! mute is requested every frame from `Muting` through `Unmuting`.

use std::time::{Duration, Instant};

use vxt_engine::card_sysex::{self, Model};
use vxt_engine::CardImage;

use super::random::{block_messages, roll, table, type_offsets};
use super::CardUiState;
use crate::native_ui::random::{Rng, AMOUNT_DEFAULT};
use crate::native_ui::random_run::RunKind;
use crate::native_ui::NativeAction;

/// The output is muted this long at most before the writes go out, unless it is acknowledged sooner.
const MUTE_LEAD: Duration = Duration::from_millis(50);
/// Allowance per byte of the messages for the engine to start sending them, on top of [`SEND_SLACK`].
const SEND_PER_BYTE: Duration = Duration::from_millis(1);
/// Fixed allowance for sending, so a stopped engine cannot hang a run.
const SEND_SLACK: Duration = Duration::from_secs(5);
/// A pass ends once the card has answered since its queue drained and then stayed quiet this long.
/// The VC-1 takes up to about a second to answer after a large write, so quiet before its first
/// answer means nothing.
const STABLE_AFTER: Duration = Duration::from_millis(400);
/// The longest wait for the card's readback after a pass's queue drained.
const SETTLE_MAX: Duration = Duration::from_secs(3);
/// Passes in a run at most: up to three type passes, then the value pass. A VC-2 algorithm change
/// resets the effect types too, so they are written again until the card holds them all.
const MAX_PASSES: u8 = 4;
/// The mute is held this long after the card settles.
const UNMUTE_AFTER: Duration = Duration::from_millis(150);

/// The RANDOM state of a card editor: the AMOUNT slider, the run in progress and the UNDO snapshot.
#[derive(Debug)]
pub struct CardRandom {
    /// The AMOUNT slider, `0.0..=1.0`.
    pub amount: f32,
    run: Option<Run>,
    /// The image before the first roll on this program, for UNDO (one level).
    undo: Option<Vec<u8>>,
    /// A run was dropped without its own release: the next tick releases the mute.
    release_due: bool,
    /// A run started: the next tick restarts the mute's cap.
    restart_cap_due: bool,
}

impl Default for CardRandom {
    fn default() -> Self {
        Self { amount: AMOUNT_DEFAULT, run: None, undo: None, release_due: false, restart_cap_due: false }
    }
}

impl CardRandom {
    /// Drop the run and the UNDO snapshot: the card they belong to is no longer loaded. A run that was
    /// muting the output releases the mute on the next tick.
    pub(crate) fn forget(&mut self) {
        self.release_due |= self.run.take().is_some();
        self.restart_cap_due = false;
        self.undo = None;
    }

    /// Drop the UNDO snapshot: the program it belongs to has changed.
    pub(crate) fn clear_undo(&mut self) {
        self.undo = None;
    }
}

/// What the progress line shows about the run in progress.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct CardProgress {
    pub kind: RunKind,
    /// Share of the run's writes the card has started to take, `0.0..=1.0`.
    pub fraction: f32,
    /// Whether the audio thread reports the output muted.
    pub muted: bool,
}

#[derive(Clone, Copy, Debug)]
enum Phase {
    Muting { since: Instant },
    Sending { since: Instant },
    /// The queue drained at `since`; the readback is awaited from then.
    Settling { since: Instant },
    Unmuting { since: Instant },
}

/// One run in progress.
#[derive(Debug)]
struct Run {
    kind: RunKind,
    model: Model,
    /// The image the run ends on: the rolled image, or the UNDO snapshot.
    target: Vec<u8>,
    /// Passes in the run: two on the VC-2 when a type changes, otherwise one.
    passes: u8,
    /// The pass in progress, from 0.
    pass: u8,
    /// The image the pass in progress writes over, and the image it writes towards.
    pass_base: Vec<u8>,
    pass_target: Vec<u8>,
    /// The messages of the pass in progress (writes, then dump requests) and their bytes.
    total: u64,
    bytes: u32,
    /// The newest engine readback that arrived during the run, and when.
    readback: Option<(CardImage, Instant)>,
    phase: Phase,
    /// The highest fraction shown so far: an added type pass must not move the progress back.
    shown: f32,
}

impl CardUiState {
    /// Start a roll of AMOUNT from the current image, seeded by `seed`. Ignored unless
    /// [`Self::can_roll`]. A roll that changes nothing does nothing.
    pub(crate) fn start_roll_at(&mut self, seed: u64, now: Instant) {
        if !self.can_roll() {
            return;
        }
        let Some(model) = self.model else { return };
        self.following = false;
        let target = roll(model, &self.local, self.random.amount, &mut Rng::new(seed));
        if target == self.local {
            return;
        }
        // UNDO goes back to before the first roll since the last program change.
        if self.random.undo.is_none() {
            self.random.undo = Some(self.local.clone());
        }
        self.begin_run(model, RunKind::Roll, target, now);
    }

    /// Start UNDO: the run writes the snapshot back. Ignored during a run, without a snapshot, or when
    /// the snapshot is the image already.
    pub(crate) fn start_undo_at(&mut self, now: Instant) {
        if self.is_random_running() {
            return;
        }
        let Some(model) = self.model else { return };
        self.following = false;
        let Some(target) = self.random.undo.clone() else { return };
        if target == self.local {
            return;
        }
        self.random.undo = None;
        self.begin_run(model, RunKind::Undo, target, now);
    }

    /// Whether a roll may start: an image is in, the card is known and no run is going.
    pub(crate) fn can_roll(&self) -> bool {
        self.has_state && self.model.is_some() && !self.is_random_running()
    }

    /// Whether UNDO has a snapshot to return to and no run is going.
    pub(crate) fn can_undo(&self) -> bool {
        self.random.undo.is_some() && !self.is_random_running()
    }

    /// Whether a roll or an UNDO is in progress.
    pub(crate) fn is_random_running(&self) -> bool {
        self.random.run.is_some()
    }

    /// What the progress line shows; `None` when no run is in progress.
    pub(crate) fn progress(&self) -> Option<CardProgress> {
        let run = self.random.run.as_ref()?;
        Some(CardProgress { kind: run.kind, fraction: self.fraction(run).max(run.shown), muted: self.audio_muted })
    }

    /// The share of `run` done: its passes are equal parts, each from handing the messages over to
    /// the card's answer.
    #[allow(clippy::cast_precision_loss, reason = "message counts are far below f32's exact range")]
    fn fraction(&self, run: &Run) -> f32 {
        let within = match run.phase {
            Phase::Muting { .. } => 0.0,
            Phase::Sending { .. } => {
                let sent = run.total.saturating_sub(self.sysex_queued).min(run.total);
                if run.total == 0 { 1.0 } else { sent as f32 / run.total as f32 }
            }
            Phase::Settling { .. } | Phase::Unmuting { .. } => 1.0,
        };
        (f32::from(run.pass) + within) / f32::from(run.passes)
    }

    /// Advance the run by one frame at `now`, pushing the messages and mute requests it needs. Called
    /// once per frame from `draw`, before the page is drawn.
    pub(crate) fn tick(&mut self, actions: &mut Vec<NativeAction>, now: Instant) {
        if std::mem::take(&mut self.random.release_due) {
            actions.push(NativeAction::ReleaseMute);
        }
        if std::mem::take(&mut self.random.restart_cap_due) {
            actions.push(NativeAction::RestartMuteCap);
        }
        let Some(mut run) = self.random.run.take() else {
            return;
        };
        // Held before a type pass is added, which lowers the share each pass is worth.
        run.shown = run.shown.max(self.fraction(&run));
        let next = match run.phase {
            Phase::Muting { since } => {
                if self.audio_muted || elapsed(since, now) >= MUTE_LEAD {
                    self.begin_pass(&mut run, actions);
                    Phase::Sending { since: now }
                } else {
                    run.phase
                }
            }
            Phase::Sending { since } => {
                let limit = SEND_PER_BYTE.saturating_mul(run.bytes) + SEND_SLACK;
                if self.sysex_queued == 0 || elapsed(since, now) >= limit {
                    Phase::Settling { since: now }
                } else {
                    run.phase
                }
            }
            Phase::Settling { since } => {
                let quiet = matches!(&run.readback, Some((_, at)) if *at > since && elapsed(*at, now) >= STABLE_AFTER);
                let done = readback_matches(&run) || quiet || elapsed(since, now) >= SETTLE_MAX;
                if !done {
                    run.phase
                } else if run.pass + 1 < run.passes {
                    // A type pass is over: when the card dropped a type the roll wanted, another type
                    // pass writes it before the values go.
                    if run.pass + 2 == run.passes && run.passes < MAX_PASSES && types_differ(&run) {
                        run.passes += 1;
                    }
                    run.pass += 1;
                    self.begin_pass(&mut run, actions);
                    Phase::Sending { since: now }
                } else {
                    Phase::Unmuting { since: now }
                }
            }
            Phase::Unmuting { since } => {
                if elapsed(since, now) >= UNMUTE_AFTER {
                    // The run is over. The engine's image is read again even if its generation was seen
                    // during the run: the readback may differ from the target.
                    actions.push(NativeAction::ReleaseMute);
                    self.engine_generation = 0;
                    self.last_local_edit = None;
                    self.last_sent.clear();
                    return;
                }
                run.phase
            }
        };
        run.phase = next;
        actions.push(NativeAction::HoldMute);
        self.random.run = Some(run);
    }

    /// Keep an engine readback for the run in progress: settling reads it, `local` does not change.
    pub(crate) fn note_readback(&mut self, image: CardImage, now: Instant) {
        if let Some(run) = self.random.run.as_mut() {
            run.readback = Some((image, now));
        }
    }

    /// Start a run that writes `target` from the current `local` image, which it shows as it goes.
    fn begin_run(&mut self, model: Model, kind: RunKind, target: Vec<u8>, now: Instant) {
        let base = self.local.clone();
        let passes = if type_offsets(model).iter().any(|&o| base[o] != target[o]) { 2 } else { 1 };
        self.local.clone_from(&target);
        self.unconfirmed.clear();
        self.random.run = Some(Run {
            kind,
            model,
            target,
            passes,
            pass: 0,
            pass_base: base,
            pass_target: Vec::new(),
            total: 0,
            bytes: 0,
            readback: None,
            phase: Phase::Muting { since: now },
            shown: 0.0,
        });
        self.random.restart_cap_due = true;
    }

    /// Set up the run's pass in progress and queue its messages: the block writes, then the dump
    /// requests that bring the card's readback back. Every pass but the last writes the types only;
    /// the passes after the first are built on the newest readback.
    fn begin_pass(&mut self, run: &mut Run, actions: &mut Vec<NativeAction>) {
        let value_pass = run.pass + 1 == run.passes;
        if run.pass > 0 {
            let mut base = run.pass_target.clone();
            if let Some((image, _)) = &run.readback {
                for (i, b) in base.iter_mut().enumerate() {
                    if let Some(v) = image.byte(i) {
                        *b = v;
                    }
                }
            }
            run.pass_base = base;
        }
        run.pass_target.clone_from(&run.pass_base);
        if !value_pass {
            for o in type_offsets(run.model) {
                run.pass_target[o] = run.target[o];
            }
        } else if run.pass == 0 {
            run.pass_target.clone_from(&run.target);
        } else {
            for o in final_offsets(run.model, run.kind) {
                run.pass_target[o] = run.target[o];
            }
            self.local.clone_from(&run.pass_target);
        }
        let writes = block_messages(run.model, &run.pass_base, &run.pass_target);
        let dumps = card_sysex::dump_requests(run.model);
        run.total = u64::try_from(writes.len() + dumps.len()).unwrap_or(u64::MAX);
        run.bytes = u32::try_from(writes.iter().chain(&dumps).map(Vec::len).sum::<usize>()).unwrap_or(u32::MAX);
        actions.extend(writes.into_iter().chain(dumps).map(NativeAction::MidiRaw));
    }
}

#[cfg(test)]
impl CardUiState {
    /// Puts a run of `kind` in its sending phase, `share` of the whole run done, for the HOME previews.
    /// An UNDO returns the image to a snapshot it differs from.
    #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "preview share of a small message count")]
    pub(crate) fn preview_run(&mut self, kind: RunKind, share: f32, now: Instant) {
        match kind {
            RunKind::Roll => self.start_roll_at(7, now),
            RunKind::Undo => {
                let Some(model) = self.model else { return };
                self.random.undo = Some(roll(model, &self.local, 1.0, &mut Rng::new(7)));
                self.start_undo_at(now);
            }
        }
        self.audio_muted = true;
        self.tick(&mut Vec::new(), now);
        if let Some(run) = self.random.run.as_ref() {
            let within = (share * f32::from(run.passes) - f32::from(run.pass)).clamp(0.0, 1.0);
            self.sysex_queued = run.total - (within * run.total as f32).round() as u64;
        }
    }
}

/// Time from `since` to `now`, zero when `now` is earlier.
fn elapsed(since: Instant, now: Instant) -> Duration {
    now.saturating_duration_since(since)
}

/// The offsets the last pass writes: a roll's values outside the types, or every block byte for an UNDO.
fn final_offsets(model: Model, kind: RunKind) -> Vec<usize> {
    match kind {
        RunKind::Roll => table(model).iter().filter(|e| !e.is_type).map(|e| e.param.offset).collect(),
        RunKind::Undo => model.blocks().iter().flat_map(|b| b.offset..b.offset + b.len).collect(),
    }
}

/// Whether the newest readback shows a type other than the run's target.
fn types_differ(run: &Run) -> bool {
    let Some((image, _)) = &run.readback else { return false };
    type_offsets(run.model).iter().any(|&o| image.byte(o).is_some_and(|v| v != run.target[o]))
}

/// Whether the newest readback holds the pass's target on every block byte the pass changes.
fn readback_matches(run: &Run) -> bool {
    let Some((image, _)) = &run.readback else { return false };
    run.model
        .blocks()
        .iter()
        .flat_map(|b| b.offset..b.offset + b.len)
        .all(|i| run.pass_base[i] == run.pass_target[i] || image.byte(i) == Some(run.pass_target[i]))
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use std::path::PathBuf;

    use vxt_engine::card_sysex::{self, Dt1, Model, VC2_NAME_OFFSET};
    use vxt_engine::{AudioPort, CardImage, CardMode, Config, Engine, EngineHandle, Status};

    use super::*;
    use crate::native_ui::card::random::{block_messages, table, type_offsets};
    use crate::native_ui::card::sample_state;
    use crate::native_ui::card::vc2::params as v2;
    use crate::native_ui::NativeAction;

    fn at(t0: Instant, ms: u64) -> Instant {
        t0 + Duration::from_millis(ms)
    }

    fn tick_at(st: &mut CardUiState, t0: Instant, ms: u64) -> Vec<NativeAction> {
        let mut actions = Vec::new();
        st.tick(&mut actions, at(t0, ms));
        actions
    }

    fn phase(st: &CardUiState) -> Phase {
        st.random.run.as_ref().expect("a run in progress").phase
    }

    fn midi(actions: &[NativeAction]) -> Vec<Vec<u8>> {
        actions
            .iter()
            .filter_map(|a| match a {
                NativeAction::MidiRaw(bytes) => Some(bytes.clone()),
                _ => None,
            })
            .collect()
    }

    fn releases(actions: &[NativeAction]) -> usize {
        actions.iter().filter(|a| matches!(a, NativeAction::ReleaseMute)).count()
    }

    /// A complete card image of `model` filled by `fill`, received as generation `generation`.
    fn image_of(model: Model, fill: impl Fn(usize) -> u8, generation: u64) -> CardImage {
        let mut image = CardImage::new(model);
        for block in model.blocks() {
            let data: Vec<u8> = (block.offset..block.offset + block.len).map(&fill).collect();
            let _ = image.apply(&Dt1 { model, addr: model.address_of(block.offset), data });
        }
        image.generation = generation;
        image
    }

    /// The image offset and the data bytes of one DT1 built by `block_messages`.
    fn decode(model: Model, msg: &[u8]) -> (usize, Vec<u8>) {
        let (head, width) = match model {
            Model::Vc1 => (5, 3),
            Model::Vc2 => (7, 4),
        };
        let addr = msg[head..head + width].iter().fold(0_u32, |acc, &b| (acc << 7) | u32::from(b));
        let offset = model.offset_of(addr).expect("address inside the image");
        (offset, msg[head + width..msg.len() - 2].to_vec())
    }

    /// The DT1 writes of a pass's messages, decoded: the dump requests come last and are left out.
    fn writes(model: Model, msgs: &[Vec<u8>]) -> Vec<(usize, Vec<u8>)> {
        msgs[..msgs.len() - card_sysex::dump_requests(model).len()].iter().map(|m| decode(model, m)).collect()
    }

    /// Whether a decoded write covers image offset `at`, and the byte there.
    fn byte_written(writes: &[(usize, Vec<u8>)], at: usize) -> Option<u8> {
        writes.iter().find(|(o, d)| *o <= at && at < o + d.len()).map(|(o, d)| d[at - o])
    }

    /// A VC-2 target: the base with the algorithm type changed, and two rolled values changed.
    fn vc2_type_and_value_target(base: &[u8]) -> Vec<u8> {
        let mut target = base.to_vec();
        target[v2::ALGORITHM.offset] = 3;
        target[v2::MFX_LEVEL.offset] = 90;
        target
    }

    #[test]
    fn a_roll_mutes_first_then_sends_block_messages_and_dump_requests() {
        let model = Model::Vc1;
        let mut st = sample_state(model, |i| (i % 50) as u8);
        let t0 = Instant::now();
        let base = st.local.clone();
        st.start_roll_at(7, t0);
        let target = st.local.clone();
        assert_ne!(target, base);

        assert!(midi(&tick_at(&mut st, t0, 0)).is_empty(), "nothing is sent before the mute");
        assert!(midi(&tick_at(&mut st, t0, 49)).is_empty(), "nothing is sent within 50 ms of the mute");
        st.audio_muted = true;
        let sent = midi(&tick_at(&mut st, t0, 60));
        let mut expected = block_messages(model, &base, &target);
        expected.extend(card_sysex::dump_requests(model));
        assert_eq!(sent, expected);
    }

    #[test]
    fn a_vc1_roll_is_one_pass() {
        let t0 = Instant::now();
        let mut st = sample_state(Model::Vc1, |i| (i % 50) as u8);
        st.start_roll_at(3, t0);
        assert_eq!(st.random.run.as_ref().expect("a run").passes, 1);
    }

    #[test]
    fn a_vc2_roll_without_a_type_change_is_one_pass() {
        let t0 = Instant::now();
        let mut st = sample_state(Model::Vc2, |_| 0);
        let base = st.local.clone();
        let mut target = base.clone();
        target[v2::MFX_LEVEL.offset] = 90;
        st.begin_run(Model::Vc2, RunKind::Roll, target, t0);
        assert_eq!(st.random.run.as_ref().expect("a run").passes, 1);
    }

    #[test]
    fn a_vc2_type_change_sends_types_first_then_values_on_the_readback() {
        let model = Model::Vc2;
        let t0 = Instant::now();
        let mut st = sample_state(model, |_| 0);
        let base = st.local.clone();
        // A non-type byte the table leaves out, between two rolled bytes: the card reset it, and the
        // value pass must carry the readback's value for it.
        let listed: Vec<usize> = table(model).iter().map(|e| e.param.offset).collect();
        let types = type_offsets(model);
        // Rolled bytes `lo` and `hi` in one block with no type byte between them (a message is cut
        // around a type byte it does not change), and an unlisted byte `x` between them.
        let rolled: Vec<usize> = listed.iter().copied().filter(|o| !types.contains(o)).collect();
        let (lo, x, hi) = rolled
            .windows(2)
            .filter(|w| !types.iter().any(|&t| w[0] < t && t < w[1]))
            .filter(|w| model.blocks().iter().any(|b| b.offset <= w[0] && w[1] < b.offset + b.len))
            .find_map(|w| (w[0] + 1..w[1]).find(|i| !listed.contains(i)).map(|x| (w[0], x, w[1])))
            .expect("an unlisted byte between two rolled ones");
        let mut target = vc2_type_and_value_target(&base);
        target[lo] = base[lo] ^ 1;
        target[hi] = base[hi] ^ 1;
        st.begin_run(model, RunKind::Roll, target.clone(), t0);
        assert_eq!(st.random.run.as_ref().expect("a run").passes, 2);

        // Pass 1: only the type byte.
        st.audio_muted = true;
        let pass1 = writes(model, &midi(&tick_at(&mut st, t0, 1)));
        assert_eq!(pass1, vec![(v2::ALGORITHM.offset, vec![3])]);

        // The card drains, then reports: the type is in, the values and the byte x are as it reset them.
        st.sysex_queued = 0;
        let _ = tick_at(&mut st, t0, 2);
        let readback = image_of(model, |i| if i == v2::ALGORITHM.offset { 3 } else if i == x { 9 } else { base[i] }, 2);
        st.sync_from_engine_at(Some(readback), false, at(t0, 3));

        // Pass 2: the rolled values, and the readback's byte x inside their message.
        let pass2 = writes(model, &midi(&tick_at(&mut st, t0, 4)));
        assert_eq!(byte_written(&pass2, v2::MFX_LEVEL.offset), Some(90));
        assert_eq!(byte_written(&pass2, lo), Some(target[lo]));
        assert_eq!(byte_written(&pass2, hi), Some(target[hi]));
        assert_eq!(byte_written(&pass2, x), Some(9), "the readback's byte is carried unchanged");
        assert_eq!(byte_written(&pass2, v2::ALGORITHM.offset), None, "the type is not sent again");
    }

    #[test]
    fn settling_ends_on_a_matching_readback() {
        let model = Model::Vc1;
        let t0 = Instant::now();
        let mut st = sample_state(model, |i| (i % 50) as u8);
        st.start_roll_at(7, t0);
        let target = st.local.clone();
        st.audio_muted = true;
        let _ = tick_at(&mut st, t0, 1);
        st.sysex_queued = 0;
        let _ = tick_at(&mut st, t0, 2);
        assert!(matches!(phase(&st), Phase::Settling { .. }));
        let _ = tick_at(&mut st, t0, 100);
        assert!(matches!(phase(&st), Phase::Settling { .. }), "no readback yet");
        st.sync_from_engine_at(Some(image_of(model, |i| target[i], 2)), false, at(t0, 110));
        let _ = tick_at(&mut st, t0, 111);
        assert!(matches!(phase(&st), Phase::Unmuting { .. }));
    }

    #[test]
    fn settling_ends_400_ms_after_the_last_image() {
        let model = Model::Vc1;
        let t0 = Instant::now();
        let mut st = sample_state(model, |i| (i % 50) as u8);
        let base = st.local.clone();
        st.start_roll_at(7, t0);
        st.audio_muted = true;
        let _ = tick_at(&mut st, t0, 1);
        st.sysex_queued = 0;
        let _ = tick_at(&mut st, t0, 2);
        // A readback that does not match arrives 10 ms after the queue drained.
        st.sync_from_engine_at(Some(image_of(model, |i| base[i], 2)), false, at(t0, 10));
        let _ = tick_at(&mut st, t0, 409);
        assert!(matches!(phase(&st), Phase::Settling { .. }));
        let _ = tick_at(&mut st, t0, 410);
        assert!(matches!(phase(&st), Phase::Unmuting { .. }));
    }

    #[test]
    fn settling_ends_after_3_s() {
        let model = Model::Vc1;
        let t0 = Instant::now();
        let mut st = sample_state(model, |i| (i % 50) as u8);
        let base = st.local.clone();
        st.start_roll_at(7, t0);
        st.audio_muted = true;
        let _ = tick_at(&mut st, t0, 1);
        st.sysex_queued = 0;
        let _ = tick_at(&mut st, t0, 2);
        // Images keep arriving every 300 ms and never match, so only the 3 s limit ends the settling.
        for k in 1..=9_u64 {
            st.sync_from_engine_at(Some(image_of(model, |i| base[i], 1 + k)), false, at(t0, 2 + 300 * k));
            let _ = tick_at(&mut st, t0, 2 + 300 * k);
        }
        let _ = tick_at(&mut st, t0, 3001);
        assert!(matches!(phase(&st), Phase::Settling { .. }));
        let _ = tick_at(&mut st, t0, 3002);
        assert!(matches!(phase(&st), Phase::Unmuting { .. }));
    }

    #[test]
    fn the_run_unmutes_150_ms_after_settling_and_rereads_the_engine() {
        let model = Model::Vc1;
        let t0 = Instant::now();
        let mut st = sample_state(model, |i| (i % 50) as u8);
        st.start_roll_at(7, t0);
        let target = st.local.clone();
        st.audio_muted = true;
        let _ = tick_at(&mut st, t0, 1);
        st.sysex_queued = 0;
        let _ = tick_at(&mut st, t0, 2);
        st.sync_from_engine_at(Some(image_of(model, |i| target[i], 2)), false, at(t0, 3));
        let _ = tick_at(&mut st, t0, 4);
        assert!(matches!(phase(&st), Phase::Unmuting { .. }));

        assert_eq!(releases(&tick_at(&mut st, t0, 153)), 0, "held for 150 ms after settling");
        assert_eq!(releases(&tick_at(&mut st, t0, 154)), 1);
        assert!(!st.is_random_running());
        assert_eq!(st.engine_generation, 0);
        assert_eq!(releases(&tick_at(&mut st, t0, 160)), 0, "released once");

        st.sync_from_engine_at(Some(image_of(model, |_| 42, 7)), false, at(t0, 161));
        assert_eq!(st.local[0], 42, "the engine's image is read again after the run");
    }

    #[test]
    fn images_during_a_run_do_not_overwrite_local() {
        let model = Model::Vc1;
        let t0 = Instant::now();
        let mut st = sample_state(model, |i| (i % 50) as u8);
        st.start_roll_at(7, t0);
        let target = st.local.clone();
        st.audio_muted = true;
        let _ = tick_at(&mut st, t0, 1);
        st.sync_from_engine_at(Some(image_of(model, |_| 99, 5)), false, at(t0, 2));
        assert_eq!(st.local, target);
        assert_eq!(st.engine_generation, 5);
    }

    #[test]
    fn undo_restores_every_block_byte_of_the_snapshot() {
        let model = Model::Vc2;
        let t0 = Instant::now();
        let mut st = sample_state(model, |_| 0);
        let snapshot = sample_state(model, |i| (i % 7 + 1) as u8).local;
        st.random.undo = Some(snapshot.clone());
        st.start_undo_at(t0);
        assert!(st.is_random_running());
        assert_eq!(st.random.run.as_ref().expect("a run").passes, 2);

        st.audio_muted = true;
        let _ = tick_at(&mut st, t0, 1);
        st.sysex_queued = 0;
        let _ = tick_at(&mut st, t0, 2);
        // The card took the snapshot's types, and reset its name byte.
        let types = type_offsets(model);
        let readback = image_of(
            model,
            |i| {
                if i == VC2_NAME_OFFSET {
                    9
                } else if types.contains(&i) {
                    snapshot[i]
                } else {
                    0
                }
            },
            2,
        );
        st.sync_from_engine_at(Some(readback), false, at(t0, 3));
        let pass2 = writes(model, &midi(&tick_at(&mut st, t0, 4)));
        assert_eq!(byte_written(&pass2, VC2_NAME_OFFSET), Some(snapshot[VC2_NAME_OFFSET]), "the reset name byte comes back");
    }

    #[test]
    fn a_program_change_during_a_run_sends_nothing_and_keeps_the_program() {
        let t0 = Instant::now();
        let mut st = sample_state(Model::Vc1, |_| 10);
        st.vc1.program = 3;
        st.start_roll_at(7, t0);
        let mut actions = Vec::new();
        assert!(!st.program_change(&mut actions, None, 5));
        assert!(actions.is_empty());
        assert_eq!(st.vc1.program, 3);
        assert!(st.is_random_running());
    }

    #[test]
    fn a_program_change_drops_the_undo_snapshot() {
        let mut st = sample_state(Model::Vc1, |_| 10);
        st.random.undo = Some(st.local.clone());
        assert!(st.can_undo());
        let mut actions = Vec::new();
        assert!(st.program_change(&mut actions, None, 5));
        assert!(!st.can_undo());
    }

    #[test]
    fn random_while_running_is_ignored() {
        let t0 = Instant::now();
        let mut st = sample_state(Model::Vc1, |i| (i % 50) as u8);
        st.start_roll_at(7, t0);
        let target = st.local.clone();
        st.start_roll_at(9, at(t0, 5));
        assert_eq!(st.local, target);
    }

    #[test]
    fn undo_needs_a_snapshot() {
        let t0 = Instant::now();
        let mut st = sample_state(Model::Vc2, |_| 0);
        st.start_undo_at(t0);
        assert!(!st.is_random_running());
        assert!(!st.can_undo());
    }

    #[test]
    fn progress_goes_from_0_to_1_and_splits_two_passes_in_halves() {
        let model = Model::Vc2;
        let t0 = Instant::now();
        let mut st = sample_state(model, |_| 0);
        let base = st.local.clone();
        st.begin_run(model, RunKind::Roll, vc2_type_and_value_target(&base), t0);
        let fraction = |st: &CardUiState| st.progress().expect("a run in progress").fraction;
        assert!(fraction(&st).abs() < f32::EPSILON);

        st.audio_muted = true;
        let _ = tick_at(&mut st, t0, 1);
        let total1 = st.random.run.as_ref().expect("a run").total;
        st.sysex_queued = total1;
        assert!(fraction(&st).abs() < f32::EPSILON, "nothing handed over yet");
        st.sysex_queued = 0;
        let _ = tick_at(&mut st, t0, 2);
        assert!((fraction(&st) - 0.5).abs() < 1e-6, "the first pass is half");

        // No readback arrives: the second pass starts at the 3 s limit.
        let _ = tick_at(&mut st, t0, 3002);
        let total2 = st.random.run.as_ref().expect("a run").total;
        st.sysex_queued = total2;
        assert!((fraction(&st) - 0.5).abs() < 1e-6, "the second pass starts at 50 %");
        st.sysex_queued = 0;
        let _ = tick_at(&mut st, t0, 3003);
        assert!((fraction(&st) - 1.0).abs() < 1e-6);
    }

    /// The VC-1 can take about a second to answer a large write: silence before its first answer
    /// does not end the settling.
    #[test]
    fn settling_waits_for_the_cards_first_answer() {
        let model = Model::Vc1;
        let t0 = Instant::now();
        let mut st = sample_state(model, |i| (i % 50) as u8);
        st.start_roll_at(7, t0);
        st.audio_muted = true;
        let _ = tick_at(&mut st, t0, 1);
        st.sysex_queued = 0;
        let _ = tick_at(&mut st, t0, 2);
        let _ = tick_at(&mut st, t0, 1200);
        assert!(matches!(phase(&st), Phase::Settling { .. }), "no answer yet");
        let target = st.random.run.as_ref().expect("a run").target.clone();
        st.sync_from_engine_at(Some(image_of(model, |i| target[i], 2)), false, at(t0, 1201));
        let _ = tick_at(&mut st, t0, 1202);
        assert!(matches!(phase(&st), Phase::Unmuting { .. }), "the answer matches");
    }

    /// An algorithm change resets the effect types; a type the card dropped is written again in a
    /// type pass of its own before the values.
    #[test]
    fn a_vc2_type_the_card_reset_is_written_again_before_the_values() {
        let model = Model::Vc2;
        let t0 = Instant::now();
        let mut st = sample_state(model, |i| if i == v2::REV_TYPE.offset { 6 } else { 0 });
        let base = st.local.clone();
        let target = vc2_type_and_value_target(&base);
        st.begin_run(model, RunKind::Roll, target, t0);
        st.audio_muted = true;
        let pass1 = writes(model, &midi(&tick_at(&mut st, t0, 1)));
        assert_eq!(pass1, vec![(v2::ALGORITHM.offset, vec![3])]);

        // The card takes the algorithm and resets the reverb type.
        st.sysex_queued = 0;
        let _ = tick_at(&mut st, t0, 2);
        let reset = image_of(model, |i| if i == v2::ALGORITHM.offset { 3 } else if i == v2::REV_TYPE.offset { 0 } else { base[i] }, 2);
        st.sync_from_engine_at(Some(reset), false, at(t0, 3));
        let pass2 = writes(model, &midi(&tick_at(&mut st, t0, 4)));
        assert_eq!(pass2, vec![(v2::REV_TYPE.offset, vec![6])], "the reverb type alone");
        assert_eq!(st.random.run.as_ref().expect("a run").passes, 3);

        st.sysex_queued = 0;
        let _ = tick_at(&mut st, t0, 5);
        let held = image_of(model, |i| if i == v2::ALGORITHM.offset { 3 } else if i == v2::REV_TYPE.offset { 6 } else { base[i] }, 3);
        st.sync_from_engine_at(Some(held), false, at(t0, 6));
        let pass3 = writes(model, &midi(&tick_at(&mut st, t0, 7)));
        assert_eq!(byte_written(&pass3, v2::MFX_LEVEL.offset), Some(90));
        assert_eq!(byte_written(&pass3, v2::REV_TYPE.offset), None);
        assert!(st.progress().expect("a run").fraction >= 2.0 / 3.0 - 1e-6);
    }

    /// UNDO goes back to before the first of several rolls.
    #[test]
    fn undo_returns_to_before_the_first_roll() {
        let model = Model::Vc1;
        let t0 = Instant::now();
        let mut st = sample_state(model, |i| (i % 50) as u8);
        let before = st.local.clone();
        st.start_roll_at(1, t0);
        st.random.run = None;
        st.start_roll_at(2, t0);
        st.random.run = None;
        assert_eq!(st.random.undo.as_deref(), Some(before.as_slice()));
    }

    #[test]
    fn reset_drops_the_run_and_releases_the_mute() {
        let t0 = Instant::now();
        let mut st = sample_state(Model::Vc1, |i| (i % 50) as u8);
        st.start_roll_at(7, t0);
        st.reset();
        assert!(!st.is_random_running());
        assert_eq!(releases(&tick_at(&mut st, t0, 1)), 1);
    }

    /// Plays audio at the real-time pace for `wall`, so the engine keeps running.
    fn play_paced(audio: &mut AudioPort, wall: Duration) {
        let start = Instant::now();
        let mut block = [[0.0f32; 2]; 512];
        let mut pulled = 0u64;
        while start.elapsed() < wall {
            let _ = audio.pop_frames(&mut block);
            pulled += block.len() as u64;
            let due = Duration::from_secs_f64(pulled as f64 / 44_100.0);
            if let Some(wait) = due.checked_sub(start.elapsed()) {
                std::thread::sleep(wait);
            }
        }
    }

    /// The firmware archive and the cache directory, or `None` (with a note) when the firmware tests are
    /// not enabled.
    fn firmware_paths() -> Option<(PathBuf, PathBuf)> {
        let Some(zip) = std::env::var_os("VSYNTH_XT_ZIP").map(PathBuf::from) else {
            eprintln!("skipped: VSYNTH_XT_ZIP is unset");
            return None;
        };
        let cache = std::env::var_os("VSYNTH_XT_CACHE").map_or_else(|| std::env::temp_dir().join("vsynth-xt-cache"), PathBuf::from);
        Some((zip, cache))
    }

    /// Boots the engine on `card` and waits until its temporary area is read in full. Returns the engine,
    /// its audio port and the editor state fed with that image.
    fn boot_card(card: CardMode, zip: PathBuf, cache: PathBuf) -> (EngineHandle, AudioPort, CardUiState) {
        let mut engine = Engine::start(Config { card, ..Config::new(zip, cache) }).expect("the engine starts");
        assert!(matches!(engine.wait_ready(Duration::from_mins(2)), Status::Ready { .. }), "the engine is ready");
        let mut audio = engine.take_audio().expect("the audio port");
        while !audio.is_ready() {
            std::thread::sleep(Duration::from_millis(10));
        }
        let mut st = CardUiState::default();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(image) = engine.card_image(0).filter(CardImage::is_complete) {
                st.sync_from_engine_at(Some(image), false, Instant::now());
                break;
            }
            assert!(Instant::now() < deadline, "the card's temporary area is read in full");
            play_paced(&mut audio, Duration::from_millis(100));
        }
        (engine, audio, st)
    }

    /// Runs the state machine to its end the way the editor drives it each frame: the card image in, the
    /// queue depth in, the messages out. Returns the messages handed to the engine, their bytes and the
    /// wall time of the run.
    fn drive_run(st: &mut CardUiState, engine: &EngineHandle, audio: &mut AudioPort) -> (usize, usize, Duration) {
        let started = Instant::now();
        let (mut messages, mut bytes) = (0, 0);
        while st.is_random_running() {
            assert!(started.elapsed() < Duration::from_secs(30), "the run ends within 30 s");
            let now = Instant::now();
            st.audio_muted = true;
            st.sync_from_engine_at(engine.card_image(st.engine_generation), false, now);
            st.sysex_queued = engine.sysex_queued();
            let mut actions = Vec::new();
            st.tick(&mut actions, now);
            for action in actions {
                if let NativeAction::MidiRaw(msg) = action {
                    messages += 1;
                    bytes += msg.len();
                    assert!(engine.send_midi_raw(msg), "the engine takes the message");
                }
            }
            play_paced(audio, Duration::from_millis(10));
        }
        (messages, bytes, started.elapsed())
    }

    /// The `(offset, wanted, read)` of each offset in `offsets` whose byte in `image` is not `want`.
    fn mismatches(image: &CardImage, want: &[u8], offsets: impl IntoIterator<Item = usize>) -> Vec<(usize, u8, Option<u8>)> {
        offsets.into_iter().filter(|&o| image.byte(o) != Some(want[o])).map(|o| (o, want[o], image.byte(o))).collect()
    }

    /// Every byte of every block of the temporary area.
    fn block_offsets(model: Model) -> impl Iterator<Item = usize> {
        model.blocks().iter().flat_map(|b| b.offset..b.offset + b.len)
    }

    /// The VC-2 value offsets the card was seen to hold fixed on the firmware: the carrier OSC 1 and
    /// OSC 2 ranges and the modulator range.
    fn vc2_held_fixed(offset: usize) -> bool {
        (384 + 0x11..=384 + 0x17).contains(&offset) || (384 + 0x27..=384 + 0x29).contains(&offset) || (512..=526).contains(&offset)
    }

    /// Three rolls at AMOUNT 1.0 (seeds 1 to 3) and one UNDO on the firmware of `card`. Each roll is
    /// checked by `check_roll` with the image the engine reads back and the roll's target. UNDO must
    /// return every block byte to the state before the first roll.
    fn roll_three_times_then_undo(card: CardMode, model: Model, label: &str, check_roll: impl Fn(&CardImage, &[u8])) {
        let Some((zip, cache)) = firmware_paths() else { return };
        if crate::native_ui::skip_real_time_test() {
            return;
        }
        let (engine, mut audio, mut st) = boot_card(card, zip, cache);
        let before_first = st.local.clone();
        for seed in 1..=3_u64 {
            st.start_roll_at(seed, Instant::now());
            assert!(st.is_random_running(), "{label} roll seed {seed} starts a run");
            let target = st.local.clone();
            let (messages, bytes, wall) = drive_run(&mut st, &engine, &mut audio);
            eprintln!("{label} roll seed {seed}: {messages} messages, {bytes} bytes, {wall:.2?} wall");
            let image = engine.card_image(0).expect("the card image after the roll");
            check_roll(&image, &target[..]);
        }

        st.start_undo_at(Instant::now());
        assert!(st.is_random_running(), "{label} UNDO starts a run");
        let (messages, bytes, wall) = drive_run(&mut st, &engine, &mut audio);
        eprintln!("{label} UNDO: {messages} messages, {bytes} bytes, {wall:.2?} wall");
        let image = engine.card_image(0).expect("the card image after UNDO");
        let differing = mismatches(&image, &before_first, block_offsets(model));
        assert!(differing.is_empty(), "{label} UNDO: {} block bytes differ from the snapshot, first {:?}", differing.len(), &differing[..differing.len().min(8)]);
    }

    /// Rolls and UNDO on the firmware of the VC-1 card: after each roll every block byte reads back as
    /// the target, and UNDO returns every block byte to the snapshot. Skipped unless `VSYNTH_XT_ZIP`
    /// names the firmware archive; `VSYNTH_XT_CACHE` names its cache directory. Needs `--release`: the
    /// run limits are wall time, so a debug build skips it.
    #[test]
    fn firmware_vc1_roll_and_undo_read_back() {
        roll_three_times_then_undo(CardMode::Vc1, Model::Vc1, "VC-1", |image, target| {
            let differing = mismatches(image, target, block_offsets(Model::Vc1));
            assert!(differing.is_empty(), "VC-1 roll: {} block bytes differ from the target, first {:?}", differing.len(), &differing[..differing.len().min(8)]);
        });
    }

    /// Rolls and UNDO on the firmware of the VC-2 card: after each roll the four type bytes read back as
    /// the target, and every rolled value that does not is inside a range the card holds fixed. UNDO
    /// returns every block byte to the snapshot. Skipped unless `VSYNTH_XT_ZIP` names the firmware
    /// archive; `VSYNTH_XT_CACHE` names its cache directory. Needs `--release`: the run limits are
    /// wall time, so a debug build skips it.
    #[test]
    fn firmware_vc2_roll_and_undo_read_back() {
        roll_three_times_then_undo(CardMode::Vc2, Model::Vc2, "VC-2", |image, target| {
            let types = mismatches(image, target, type_offsets(Model::Vc2));
            assert!(types.is_empty(), "VC-2 roll: type bytes differ from the target: {types:?}");
            let values: Vec<usize> = table(Model::Vc2).iter().filter(|e| !e.is_type).map(|e| e.param.offset).collect();
            let unread = mismatches(image, target, values);
            for (offset, wanted, read) in &unread {
                eprintln!("VC-2 roll: value offset {offset} did not read back: wrote {wanted}, read {read:?}");
            }
            let outside: Vec<_> = unread.iter().filter(|(o, _, _)| !vc2_held_fixed(*o)).collect();
            assert!(outside.is_empty(), "VC-2 roll: values outside the fixed ranges did not read back: {outside:?}");
        });
    }
}
