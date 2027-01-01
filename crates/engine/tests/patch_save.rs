//! A patch saved through the engine comes back with the saved state.
//!
//! Needs the user's V-Synth XT OS package and a cache folder (`VSYNTH_XT_ZIP`, `VSYNTH_XT_CACHE`), which
//! are not in the repository, and a release build; skipped without.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use vxt_engine::patch_save::{PatchSave, PatchSaveResult};
use vxt_engine::synth_state::{addr_cosm, dt1_u7};
use vxt_engine::{AudioPort, CardMode, Config, Engine, EngineHandle, Status, card_sysex};

fn start(zip: &Path, dir: &Path, card: CardMode, restore: Option<Vec<u8>>) -> (EngineHandle, AudioPort) {
    let mut engine = Engine::start(Config { card, restore, ..Config::new(zip, dir) }).expect("spawn");
    assert!(matches!(engine.wait_ready(Duration::from_mins(9)), Status::Ready { .. }), "the engine starts");
    engine.set_state_publishing(true);
    let audio = engine.take_audio().expect("audio port");
    (engine, audio)
}

fn until<T>(audio: &mut AudioPort, what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let from = Instant::now();
    let mut block = [[0.0f32; 2]; 256];
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(from.elapsed() < Duration::from_secs(30), "timed out: {what}");
        let _ = audio.pop_frames(&mut block);
        std::thread::sleep(Duration::from_millis(4));
    }
}

fn env() -> Option<(PathBuf, PathBuf)> {
    let found = std::env::var_os("VSYNTH_XT_ZIP").zip(std::env::var_os("VSYNTH_XT_CACHE")).filter(|_| !cfg!(debug_assertions));
    if found.is_none() {
        eprintln!("skipped: needs VSYNTH_XT_ZIP, VSYNTH_XT_CACHE and a release build");
    }
    found.map(|(zip, dir)| (zip.into(), dir.into()))
}

fn state(engine: &EngineHandle, audio: &mut AudioPort) -> Vec<u8> {
    until(audio, "a saved state", || engine.request_state(Duration::from_secs(5)).ok())
}

#[test]
fn firmware_a_saved_vsynth_patch_survives_a_restart() {
    let Some((zip, dir)) = env() else { return };
    let (engine, mut audio) = start(&zip, &dir, CardMode::VSynth, None);
    until(&mut audio, "the state", || engine.synth_state(0));
    // The edit goes out just before the save and must be in it.
    for kind in [3u8, 16] {
        assert!(engine.send_midi_raw(dt1_u7(addr_cosm(0, false, 1), kind)));
    }
    let from = engine.synth_state(0).expect("the state").patch_num;
    assert!(engine.save_patch(PatchSave { slot: 300, from, name: "Kept Sound".to_owned(), category: Some(9) }));
    let result = until(&mut audio, "the save", || engine.take_patch_save());
    assert_eq!(result, PatchSaveResult::Saved { slot: 300, selected: true });
    let arrived = |engine: &EngineHandle| {
        engine.synth_state(0).filter(|s| s.patch_num == 300 && s.patch_name == "Kept Sound" && s.category == 9 && s.zones[0].cosm1.cosm_type == 16)
    };
    until(&mut audio, "the saved patch", || arrived(&engine));
    until(&mut audio, "its name in the list", || engine.synth_catalog().filter(|c| c.patches[300].name == "Kept Sound" && c.patches[300].category == Some(9)));
    let saved = state(&engine, &mut audio);
    drop((engine, audio));

    let (engine, mut audio) = start(&zip, &dir, CardMode::VSynth, Some(saved));
    until(&mut audio, "the patch after the restart", || arrived(&engine));
    // Away and back, so it is read from its slot.
    assert!(engine.send_midi_raw(vxt_engine::synth_state::midi_select_patch(1)));
    until(&mut audio, "another patch", || engine.synth_state(0).filter(|s| s.patch_num == 1));
    assert!(engine.send_midi_raw(vxt_engine::synth_state::midi_select_patch(300)));
    until(&mut audio, "the patch from its slot", || arrived(&engine));
}

#[test]
fn firmware_a_saved_d50_patch_survives_a_restart() {
    let Some((zip, dir)) = env() else { return };
    let named = |engine: &EngineHandle| engine.card_image(0).and_then(|i| i.bytes_at(384, 18).map(card_sysex::d50_name)).filter(|n| n == "Kept Sound");
    let (engine, mut audio) = start(&zip, &dir, CardMode::Vc1, None);
    until(&mut audio, "the card's names", || engine.card_patch_names(0).filter(vxt_engine::PatchNames::is_complete));
    let from = until(&mut audio, "the card's patch", || engine.card_program());
    assert!(engine.save_patch(PatchSave { slot: 40, from: u16::from(from), name: "Kept Sound".to_owned(), category: None }));
    let result = until(&mut audio, "the save", || engine.take_patch_save());
    assert_eq!(result, PatchSaveResult::Saved { slot: 40, selected: true });
    until(&mut audio, "the saved patch", || named(&engine));
    until(&mut audio, "its name in the list", || engine.card_patch_names(0).filter(|n| n.name(40) == Some("Kept Sound")));
    let saved = state(&engine, &mut audio);
    drop((engine, audio));

    let (engine, mut audio) = start(&zip, &dir, CardMode::Vc1, Some(saved));
    until(&mut audio, "the patch after the restart", || named(&engine));
    until(&mut audio, "its number after the restart", || engine.card_program().filter(|&p| p == 40));
    until(&mut audio, "its name after the restart", || engine.card_patch_names(0).filter(|n| n.name(40) == Some("Kept Sound")));
}
