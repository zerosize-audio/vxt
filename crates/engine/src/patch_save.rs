//! Saving the current sound into a patch slot under a name, on the V-Synth and on the VC-1 (D-50).
//!
//! The synth's edit buffer is copied into the slot between two chunks of audio. The copy is plain
//! memory the synth only reads when a patch is selected, so nothing that plays changes. Into the
//! current patch's own slot that is all: the edit buffer takes the new name too. Into another slot
//! the patch is selected afterwards, as the synth's own WRITE does, and that ends held notes like
//! any patch change.
//!
//! A save waits until the parameter writes sent before it have reached the synth (see
//! [`PatchSaves`]), so the last turn of a knob is saved too. The VC-2 keeps its edit buffer at no
//! fixed place, so its patches cannot be saved this way.

use machine::{Machine, dsp::CPU_HZ};

use crate::card_sysex::{self, CARD_PATCHES, Model};
use crate::card_tables;
use crate::synth_state;

/// Characters in a V-Synth patch name.
pub const VSYNTH_NAME_LEN: usize = 12;
/// Characters in a VC-1 patch name.
pub const VC1_NAME_LEN: usize = 18;
/// Where the patch name starts in a VC-1 patch.
const VC1_NAME_AT: usize = 384;

/// How long a save waits for the writes before it and for a flow to end.
const WAIT_CYCLES: u64 = CPU_HZ * 5;

/// The current sound, to be saved into `slot` as `name`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PatchSave {
    /// 0-based: 0 to 511 on the V-Synth; 0 to 63 in the current memory set on the VC-1.
    pub slot: u16,
    /// The patch the sound is taken to be of, numbered like `slot`. With another one selected nothing is
    /// written, so that a save into "its own slot" cannot land on another patch.
    pub from: u16,
    /// Characters the synth cannot show become spaces, and what does not fit is cut.
    pub name: String,
    /// The category to save it in, an index into [`synth_state::CATEGORIES`]; `None` keeps the sound's own.
    /// The VC-1 has none.
    pub category: Option<u8>,
}

/// What became of a [`PatchSave`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PatchSaveResult {
    /// The slot holds the sound. `selected`: it was another slot than the current patch's, and the
    /// synth was sent to it.
    Saved { slot: u16, selected: bool },
    /// The selected patch is not the one the save was made for. Nothing was written.
    PatchChanged,
    /// A flow through the synth's Disk screens did not end in time. Nothing was written.
    Busy,
    /// The running OS does not keep its patches where the plugin expects them, or cannot be saved
    /// this way (the VC-2). Nothing was written.
    Unsupported,
}

/// The save waiting to run: one at a time, the latest wins.
#[derive(Debug, Default)]
pub(crate) struct PatchSaves {
    waiting: Option<Waiting>,
}

#[derive(Debug)]
struct Waiting {
    save: PatchSave,
    until: u64,
}

impl PatchSaves {
    pub(crate) fn submit(&mut self, m: &Machine, save: PatchSave) {
        self.waiting = Some(Waiting { save, until: m.cycles + WAIT_CYCLES });
    }

    /// Whether a save waits, so that the machine must run.
    pub(crate) const fn is_waiting(&self) -> bool {
        self.waiting.is_some()
    }

    /// Run the waiting save once `settled` (every write sent before it has reached the synth) and no
    /// flow is `busy`. `card` is the card whose tables were verified at start. Writes that never
    /// stop coming do not hold it for ever.
    pub(crate) fn poll(&mut self, m: &mut Machine, card: Option<Model>, settled: bool, busy: bool) -> Option<PatchSaveResult> {
        let waiting = self.waiting.as_ref()?;
        let expired = m.cycles >= waiting.until;
        if !expired && (busy || !settled) {
            return None;
        }
        let waiting = self.waiting.take()?;
        if busy {
            return Some(PatchSaveResult::Busy);
        }
        let Some(current) = current_slot(m, card) else { return Some(PatchSaveResult::Unsupported) };
        if waiting.save.from != current {
            return Some(PatchSaveResult::PatchChanged);
        }
        let PatchSave { slot, name, category, .. } = waiting.save;
        let wrote = match card {
            None => save_vsynth(m, slot, current, &name, category),
            Some(Model::Vc1) => save_vc1(m, slot, current, &name),
            Some(Model::Vc2) => false,
        };
        Some(if wrote { PatchSaveResult::Saved { slot, selected: slot != current } } else { PatchSaveResult::Unsupported })
    }
}

/// The MIDI that selects `slot`. On the VC-1 the program change alone: it stays in the memory set.
pub(crate) fn select(card: Option<Model>, slot: u16) -> Vec<u8> {
    match card {
        None => synth_state::midi_select_patch(slot),
        Some(_) => vec![0xC0, (slot & 0x3F) as u8],
    }
}

/// The current patch as a slot number, or `None` when the running OS is not one patches are saved on.
pub(crate) fn current_slot(m: &Machine, card: Option<Model>) -> Option<u16> {
    match card {
        None => synth_state::SynthState::read_from_machine(m).map(|s| s.patch_num),
        Some(Model::Vc1) => card_tables::selected(&m.board.xt_ram, Model::Vc1).map(|s| u16::from(s.patch)),
        Some(Model::Vc2) => None,
    }
}

fn save_vsynth(m: &mut Machine, slot: u16, current: u16, name: &str, category: Option<u8>) -> bool {
    // Readable names in every slot also say that the patches are where they are expected.
    if synth_state::user_slot_names(m).is_none() {
        return false;
    }
    let xt = &mut m.board.xt_ram;
    let Some(mut body) = synth_state::edit_buffer(xt) else { return false };
    if !synth_state::write_body_name(xt, &mut body, name) {
        return false;
    }
    if category.is_some_and(|c| !synth_state::write_body_category(xt, &mut body, c)) {
        return false;
    }
    // Byte 0 is the OS's mark of an edited patch.
    body[0] = 0;
    synth_state::write_user_slot(xt, usize::from(slot), &body) && (slot != current || synth_state::relabel_edit_buffer(xt, &body))
}

fn save_vc1(m: &mut Machine, slot: u16, current: u16, name: &str) -> bool {
    let xt = &mut m.board.xt_ram;
    let Some(selected) = card_tables::selected(xt, Model::Vc1) else { return false };
    let Some(mut patch) = card_tables::edit_buffer_sysex(xt, Model::Vc1) else { return false };
    let codes = card_sysex::d50_name_codes::<VC1_NAME_LEN>(name);
    let Some(field) = patch.get_mut(VC1_NAME_AT..VC1_NAME_AT + VC1_NAME_LEN) else { return false };
    field.copy_from_slice(&codes);
    let slot_in_set = usize::from(slot);
    if slot_in_set >= CARD_PATCHES {
        return false;
    }
    card_tables::write_entry(xt, Model::Vc1, usize::from(selected.set) * CARD_PATCHES + slot_in_set, &patch)
        && (slot != current || card_tables::write_vc1_edit_bytes(xt, VC1_NAME_AT, &codes))
}

/// Against the real OSes: needs the user's package and cached boot snapshots (`VSYNTH_XT_ZIP` and
/// `VSYNTH_XT_CACHE`, as for `tests/card_tables.rs`) and a release build; skipped without.
#[cfg(test)]
mod firmware_tests {
    use super::*;
    use crate::{CardMode, cache, setup};

    fn boot(card: CardMode) -> Option<Machine> {
        let (Some(zip), Some(dir)) = (std::env::var_os("VSYNTH_XT_ZIP"), std::env::var_os("VSYNTH_XT_CACHE")) else {
            eprintln!("skipped: set VSYNTH_XT_ZIP and VSYNTH_XT_CACHE");
            return None;
        };
        let hash = cache::hash_file(zip.as_ref()).expect("hash package");
        let path = cache::snapshot_path_for(dir.as_ref(), &hash, card);
        if cfg!(debug_assertions) || !path.is_file() {
            eprintln!("skipped {card:?}: needs a release build and the boot snapshot");
            return None;
        }
        let mut m = cache::load_snapshot(&path, &hash).expect("load snapshot");
        m.board.dsp_enabled = true;
        m.board.irl_sources.clear();
        setup::enable_audio(&mut m, setup::AUDIO_PERIOD_CYCLES);
        run(&mut m, 500);
        Some(m)
    }

    fn run(m: &mut Machine, ms: u64) -> Vec<[i32; 2]> {
        let end = m.cycles + CPU_HZ / 1000 * ms;
        let mut out = Vec::new();
        while m.cycles < end {
            m.run_cycles((m.cycles + CPU_HZ / 100).min(end));
            out.extend(m.board.dsp.drain_capture());
        }
        out
    }

    fn save(m: &mut Machine, card: Option<Model>, slot: u16, name: &str) -> PatchSaveResult {
        let mut saves = PatchSaves::default();
        let from = current_slot(m, card).expect("a current patch");
        saves.submit(m, PatchSave { slot, from, name: name.to_owned(), category: card.is_none().then_some(7) });
        assert_eq!(saves.poll(m, card, false, false), None, "waits for the writes before it");
        saves.poll(m, card, true, false).expect("runs once they are out")
    }

    /// A held note sounds the same, sample for sample, whether or not the sound is saved under it,
    /// into the patch's own slot and into another; the slot selected afterwards holds the sound.
    fn is_silent_and_complete(card: CardMode, model: Option<Model>, last: u16) {
        let (Some(mut plain), Some(mut saved)) = (boot(card), boot(card)) else { return };
        let mut takes = Vec::new();
        for (m, saving) in [(&mut plain, false), (&mut saved, true)] {
            m.board.soc.serial_rx_push(1, &[0x90, 60, 100]);
            let mut take = run(m, 400);
            if saving {
                let own = current_slot(m, model).expect("a current patch");
                assert_eq!(save(m, model, own, "Own 1"), PatchSaveResult::Saved { slot: own, selected: false });
            }
            take.extend(run(m, 300));
            if saving {
                assert_eq!(save(m, model, last, "Other 2"), PatchSaveResult::Saved { slot: last, selected: true });
            }
            take.extend(run(m, 300));
            takes.push(take);
        }
        assert!(takes[0].iter().any(|f| f[0].abs() > 1 << 20), "the note sounds");
        assert!(takes[0] == takes[1], "saving changed what plays");

        let m = &mut saved;
        m.board.soc.serial_rx_push(1, &select(model, last));
        run(m, 800);
        assert_eq!(current_slot(m, model), Some(last));
        let xt = &m.board.xt_ram;
        if model.is_none() {
            assert_eq!(synth_state::edit_buffer(xt), synth_state::user_slot(xt, usize::from(last)));
            assert_eq!(synth_state::SynthState::read_from_machine(m).map(|s| s.category), Some(7));
            let names = synth_state::user_slot_names(m).expect("names");
            assert_eq!((names[0].as_str(), names[usize::from(last)].as_str()), ("Own 1", "Other 2"));
        } else {
            let patch = card_tables::edit_buffer_sysex(xt, Model::Vc1).expect("edit buffer");
            assert_eq!(Some(&patch[..]), card_tables::entry(xt, Model::Vc1, usize::from(last)));
            assert_eq!(card_sysex::d50_name(&patch[VC1_NAME_AT..VC1_NAME_AT + VC1_NAME_LEN]), "Other 2");
        }
    }

    #[test]
    fn firmware_saving_is_silent_on_the_vsynth() {
        is_silent_and_complete(CardMode::VSynth, None, 511);
    }

    #[test]
    fn firmware_saving_is_silent_on_the_vc1() {
        is_silent_and_complete(CardMode::Vc1, Some(Model::Vc1), 63);
    }

    /// A patch selected while the save waits is not written over the slot.
    #[test]
    fn firmware_a_patch_change_cancels_the_save() {
        let Some(mut m) = boot(CardMode::VSynth) else { return };
        let before = synth_state::user_slot(&m.board.xt_ram, 9);
        let mut saves = PatchSaves::default();
        saves.submit(&m, PatchSave { slot: 9, from: 0, name: "X".to_owned(), category: None });
        m.board.soc.serial_rx_push(1, &select(None, 5));
        run(&mut m, 600);
        assert_eq!(saves.poll(&mut m, None, true, false), Some(PatchSaveResult::PatchChanged));
        assert_eq!(synth_state::user_slot(&m.board.xt_ram, 9), before);
    }
}
