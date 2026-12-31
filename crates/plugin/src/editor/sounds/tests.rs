use super::*;
use crate::editor::tests::{p00_bytes, state};
use vxt_engine::disk::{DiskError, Export, StagedProject, StagedWave};
use vxt_engine::p00::FILE_LEN;
use vxt_engine::CardFileError;

/// A fresh folder under the temp dir for one test.
fn temp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("vxt-sounds-{name}-{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn wave(number: u16, name: &str) -> ImportedWave {
    ImportedWave { file: format!("{name}.wav"), staged: number, number, name: name.to_owned(), from: None }
}

/// The SAVE PRESET… and LOAD PRESET… menus live inside SETUP: closing SETUP, by its key or by its
/// window, closes them, so opening it again shows neither.
/// A disk request sent to the engine running now keeps its place after a restart the tab had
/// not seen yet when it sent it: its answer pairs with it, not with the next request (which then
/// read the answer before its own, the disk as it was a request earlier). The asks of a replaced
/// engine go, as their answers did.
#[test]
fn a_disk_ask_waits_for_its_own_answer_across_a_restart() {
    let mut s = state();
    let old = s.hub.generation();
    s.hub.set_package(Path::new(crate::hub::tests::MISSING));
    let now = s.hub.generation();
    assert_ne!(old, now);
    s.sounds.disk_waiting.push_back((DiskAsk::Info, old));
    s.sounds.disk_waiting.push_back((DiskAsk::Info, now));
    s.sounds.info_asked = Some(Instant::now());
    poll_disk(&mut s);
    assert_eq!(s.sounds.disk_waiting.iter().map(|&(_, g)| g).collect::<Vec<_>>(), [now], "the replaced engine's ask goes");
    poll_disk(&mut s);
    assert_eq!(s.sounds.disk_waiting.len(), 1, "the running engine's ask stays until its answer comes");
    s.hub.stop();
}

/// An info answer is the info of the engine its request went to: taken after a restart, it is
/// marked as that engine's, so the tab does not show it as the new engine's and asks again.
#[test]
fn an_info_answer_is_marked_with_the_engine_it_came_from() {
    let mut s = state();
    let old = s.hub.generation();
    s.hub.set_package(Path::new(crate::hub::tests::MISSING));
    assert_ne!(s.hub.generation(), old);
    let info = DiskInfo { free_bytes: 1, cluster_bytes: 2048, user_waves: Vec::new(), links: Vec::new(), current: None, sample_free: None };
    disk_reply(&mut s, &DiskAsk::Info, old, Ok(DiskReply::Info(info)));
    assert_eq!(s.sounds.info_generation, old);
    s.hub.stop();
}

/// A preset load's reply keeps the folder's audio files in the work copy's store, by the numbers
/// the OS gave them; a sample the patch does not play (not imported) is not kept.
#[test]
fn a_loaded_presets_samples_go_into_the_sample_store() {
    let mut s = state();
    let files = vec![
        ProjectFile { path: "Pad.prj/Patch/001 Pad.p00".into(), bytes: vec![0; 4] },
        ProjectFile { path: "Pad.prj/Wave/226 Pad.wav".into(), bytes: vec![7; 4] },
        ProjectFile { path: "Pad.prj/Wave/227 Unused.wav".into(), bytes: vec![8; 4] },
    ];
    let sent = SentFiles::from_folder(&files);
    let waves = vec![ImportedWave { file: "226 Pad.wav".into(), staged: 301, number: 301, name: "Pad".into(), from: Some(226) }];
    flow_result(&mut s, Job::LoadPreset { sent }, Ok(FlowReply::PresetLoaded { slot: 4, waves, remapped: 1 }));
    let kept: Vec<_> = s.hub.with_sample_store(|store| {
        store.files().map(|f| (f.number, f.os_name.clone(), f.file_name.clone(), f.bytes.clone())).collect()
    });
    assert_eq!(kept, [(301, "Pad".to_owned(), "226 Pad.wav".to_owned(), vec![7; 4])]);
    assert!(s.hub.saved.is_dirty(), "the work copy is saved again");
    assert_eq!(s.sounds.note.as_ref().map(|n| n.error), Some(false));
}

/// The OS's sample list as a refresh reads it, kept for SOUNDS.
fn list_samples(s: &State, samples: &[(u16, &str, bool)]) {
    let samples = samples
        .iter()
        .map(|&(number, name, edited)| vxt_engine::synth_state::UserSample { number, name: name.into(), edited, bytes: 0 })
        .collect();
    let part = vxt_engine::PatchPart {
        current_patch: 0,
        edit_buffer: [0; vxt_engine::p00::BODY_LEN],
        edited: false,
        project_saved: false,
        slots: Vec::new(),
        samples,
    };
    assert!(s.hub.keep_work_copy(Some(&part), CardMode::VSynth, s.hub.work.epoch()));
}

/// One read-back round of the hub, as its refresher runs it while the synth is idle, with
/// `answer` as the disk's answer to the read-back waiting, if any; returns the numbers sent.
fn read_back_round(s: &State, answer: Option<DiskResult>) -> Vec<u16> {
    let mut sent = Vec::new();
    let mut answer = answer;
    s.hub.read_back_step(true, || answer.take(), |number, _| {
        sent.push(number);
        true
    });
    sent
}

/// The text the SOUNDS tab draws, one shape per line.
fn sounds_text(s: &mut State) -> String {
    fn walk(shape: &egui::Shape, out: &mut String) {
        match shape {
            egui::Shape::Text(t) => {
                out.push_str(t.galley.text());
                out.push('\n');
            }
            egui::Shape::Vec(shapes) => shapes.iter().for_each(|shape| walk(shape, out)),
            _ => {}
        }
    }
    s.setup_open = true;
    let ctx = egui::Context::default();
    ctx.set_fonts(crate::skin::fonts());
    let input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(zerosize_ui::metrics::CANVAS_W, 2000.0))),
        ..Default::default()
    };
    let mut text = String::new();
    for _ in 0..2 {
        text.clear();
        let mut out = ctx.run_ui(input.clone(), |ui| crate::editor::draw(ui, s));
        out.textures_delta.clear();
        for clipped in &out.shapes {
            walk(&clipped.shape, &mut text);
        }
    }
    text
}

/// A sample the OS lists unedited (saved by its Save Project) with no file in the store is read
/// back from the internal disk by the hub, with no help from the tab: the engine's answer goes
/// into the store under the OS's name and the file's name on the disk. One the disk has no file
/// for is flagged under SAMPLES and not asked for again.
#[test]
fn an_unedited_sample_without_a_file_is_read_back_once() {
    let mut s = state();
    list_samples(&s, &[(225, "Pad", false), (226, "Lost", false)]);
    assert_eq!(read_back_round(&s, None), [225]);
    assert_eq!(read_back_round(&s, None), [0u16; 0], "one at a time: nothing more while 225 is asked");
    assert!(!sounds_text(&mut s).contains(NOT_SAVED), "a sample being read back is not flagged");

    let bytes = vec![5u8; 64];
    let wav = AudioFile { name: "225 Pad.wav".into(), bytes: bytes.clone() };
    assert_eq!(read_back_round(&s, Some(Ok(DiskReply::ProjectWave(Some(wav))))), [226], "answered, then the next");
    let kept: Vec<_> = s.hub.with_sample_store(|store| {
        store.files().map(|f| (f.number, f.os_name.clone(), f.file_name.clone(), f.bytes.clone(), f.edited)).collect()
    });
    assert_eq!(kept, [(225, "Pad".to_owned(), "225 Pad.wav".to_owned(), bytes, false)]);
    assert!(s.hub.saved.is_dirty(), "the work copy is saved again");

    assert_eq!(read_back_round(&s, Some(Ok(DiskReply::ProjectWave(None)))), [0u16; 0], "asked once per engine run");
    let text = sounds_text(&mut s);
    assert!(text.contains("226 Lost") && text.contains(NOT_SAVED), "226 is flagged:\n{text}");
    assert!(!text.contains("225 Pad"), "225 has its file");
}

/// A sample the OS marks edited (imported or recorded and not saved) with no file is never read
/// back (the disk's copy, if any, is stale): SOUNDS flags it at once.
#[test]
fn an_edited_sample_without_a_file_is_flagged() {
    let mut s = state();
    list_samples(&s, &[(230, "Take 1", true)]);
    assert_eq!(read_back_round(&s, None), [0u16; 0], "no request");
    let text = sounds_text(&mut s);
    let line = text.lines().position(|l| l.contains("230 Take 1")).expect("the sample is named");
    assert_eq!(text.lines().nth(line + 1), Some(NOT_SAVED), "the flag follows its name:\n{text}");
}

#[test]
fn closing_setup_closes_the_sounds_menus() {
    let button = egui::Rect::from_min_size(egui::pos2(10.0, 10.0), Vec2::new(80.0, 20.0));
    let mut s = state();
    crate::editor::set_setup_open(&mut s, true);
    s.sounds.save_menu = Some(button);
    crate::editor::toggle_setup(&mut s);
    assert!(!s.setup_open);
    assert_eq!(s.sounds.save_menu, None, "the SAVE PRESET\u{2026} menu closed with SETUP");
    crate::editor::toggle_setup(&mut s);
    assert_eq!(s.sounds.save_menu, None, "and does not come back when SETUP opens again");

    // The header's close key or the window: SETUP's flag drops, the next frame closes the menu.
    s.sounds.load_menu = Some(button);
    s.setup_open = false;
    let ctx = egui::Context::default();
    ctx.set_fonts(crate::skin::fonts());
    let snap = s.hub.snapshot();
    ctx.run_ui(egui::RawInput::default(), |_| crate::editor::setup_window(&ctx, &mut s, &snap)).drop_without_applying_deltas();
    assert_eq!(s.sounds.load_menu, None, "the LOAD PRESET\u{2026} menu closed with SETUP");
}

#[test]
fn the_preset_slot_defaults_to_the_selected_user_patch_else_1() {
    assert_eq!(default_slot(None), 1, "no state from the synth yet");
    assert_eq!(default_slot(Some(0)), 1);
    assert_eq!(default_slot(Some(11)), 12);
    assert_eq!(default_slot(Some(511)), 512);
    assert_eq!(default_slot(Some(512)), 1, "not a user patch");
}

#[test]
fn the_card_sizes_are_offered_in_order_with_256_mb_by_default() {
    let labels: Vec<_> = CARD_SIZES.iter().map(|(_, label)| *label).collect();
    assert_eq!(labels, ["128 MB", "256 MB", "512 MB", "1 GB", "2 GB"]);
    assert_eq!(CARD_SIZES[DEFAULT_CARD_SIZE], (DEFAULT_CARD_BYTES, "256 MB"));
    for (bytes, label) in CARD_SIZES {
        assert!((MIN_CARD_BYTES..=MAX_CARD_BYTES).contains(&bytes), "{label}");
        assert_eq!(card_size_label(bytes), label, "the status names a card as its size choice does");
    }
    assert_eq!(card_size_label(100 << 20), "100 MB");
}

#[test]
fn import_progress_and_result_texts() {
    assert_eq!(
        Job::Import { files: 3, sent: SentFiles::default() }.progress(),
        "Importing 3 files\u{2026} the synth's panel is locked until it finishes"
    );
    assert_eq!(Job::Import { files: 1, sent: SentFiles::default() }.progress(), "Importing 1 file\u{2026} the synth's panel is locked until it finishes");
    let waves = [wave(225, "Kick"), wave(226, "Snare")];
    assert_eq!(
        imported_note(&waves, None),
        "Loaded 2 samples: 225 Kick, 226 Snare. They are saved with the DAW project. \
         SAVE TO DISK also keeps them on the synth's internal disk."
    );
    let card = DiskTarget::card("My Song");
    assert_eq!(
        imported_note(&waves[..1], Some(&card)),
        "Loaded 1 sample: 225 Kick. It is saved with the DAW project. SAVE TO DISK also keeps it on the PC card (My Song)."
    );
    assert_eq!(imported_note(&[], None), "No samples were imported.");
}

#[test]
fn the_samples_row_names_where_they_go() {
    assert_eq!(destination(None, None), "Into the internal project");
    assert_eq!(destination(Some(&DiskTarget::internal()), Some(19_562_496)), "Into the internal project \u{00B7} 18.7 MB free");
    assert_eq!(
        destination(Some(&DiskTarget::card("My Song")), Some(127 << 20)),
        "Into card project My Song \u{00B7} 127.0 MB free"
    );
    assert_eq!(disk_name(Some(&DiskTarget::internal())), "the synth's internal disk");
}

#[test]
fn engine_errors_read_as_sentences_and_name_the_full_disk() {
    let card = DiskError::NoSpace { needed: 3_000_000, free: 1_200_000, disk: Backing::Card };
    assert_eq!(capitalise(&card.to_string()), "Not enough space on the PC card: 2.9 MB needed, 1.1 MB free.");
    let internal = DiskError::NoSpace { needed: 3_000_000, free: 1_200_000, disk: Backing::InternalNand };
    assert_eq!(
        capitalise(&internal.to_string()),
        "Not enough space on the synth's internal disk: 2.9 MB needed, 1.1 MB free."
    );
    let in_use = CardFileError::InUse(PathBuf::from("/x/Card.img"));
    assert_eq!(capitalise(&in_use.to_string()), "Card /x/Card.img is in use by another instance.");
    assert_eq!(capitalise("done!"), "Done!");
}

#[test]
fn export_preset_and_project_texts() {
    let file = |path: &str| ProjectFile { path: path.to_owned(), bytes: Vec::new() };
    let export = Export {
        files: vec![file("Patch/001 Pad.p00"), file("Wave/225 Kick.wav"), file("Wave/001 Link.w00")],
        unsaved_waves: Vec::new(),
        missing_waves: vec![300],
    };
    assert_eq!(
        exported_note(Path::new("/x/Pad.prj"), &export, true, None),
        "Saved Pad.prj (1 patch and 1 sample). New samples were saved on the synth's internal disk first. \
         It plays sample 300 this synth does not have, so that one is silent there."
    );
    assert_eq!(preset_note(4, &[]), "Loaded the preset into patch 005.");
    assert_eq!(
        preset_note(0, &[wave(227, "Pad")]),
        "Loaded the preset into patch 001 with 1 sample: 227 Pad. It is saved with the DAW project."
    );
    let staged = StagedProject {
        patches: vec!["001 A.p00".into(), "002 B.p00".into()],
        waves: vec![StagedWave { from: None, number: 225, file_name: "225 K.wav".into(), ram_bytes: 10 }],
        ..StagedProject::default()
    };
    let load = ProjectLoad { staged, loaded_waves: vec![225], missing_waves: Vec::new() };
    assert_eq!(project_note("Song.prj", &load), ("Loaded Song.prj (2 patches and 1 sample).".to_owned(), false));
    let load = ProjectLoad { missing_waves: vec![226, 227], ..load };
    assert_eq!(project_note("Song.prj", &load), ("Loaded Song.prj (2 patches and 1 sample). The synth did not load 226, 227.".to_owned(), true));
    assert_eq!(patch_note(12, PatchLoadResult::Loaded(1)), ("Loaded the patch into 012. Its folder has no samples.".to_owned(), false));
}

#[test]
fn card_texts() {
    let path = PathBuf::from("/x/My Card.img");
    assert_eq!(
        card_note(&CardFileReply::Created { path: path.clone(), size_bytes: 256 << 20 }),
        "Created a 256 MB card, My Card.img, and inserted it."
    );
    assert_eq!(card_note(&CardFileReply::Inserted { path: path.clone(), size_bytes: 2 << 30 }), "Inserted My Card.img (2 GB).");
    assert_eq!(card_note(&CardFileReply::Ejected { path }), "Ejected My Card.img. The file holds all the synth wrote to it.");
}

#[test]
fn sample_memory_reads_as_seconds_of_mono_audio_and_megabytes() {
    // As the synth's screens show them (MiB): the whole sample memory, a fresh internal disk, a
    // fresh 128 MB card.
    assert_eq!(sample_memory_text(vxt_engine::disk::SAMPLE_MEMORY_BYTES), "272.7 s \u{00B7} 22.9 MB");
    assert_eq!(megabytes(19_562_496), "18.7 MB");
    assert_eq!(megabytes(133_920_768), "127.7 MB");
    assert_eq!(plural(0, "sample", "samples"), "no samples");
}

#[test]
fn save_folders_get_prj_and_are_never_overwritten() {
    let dir = temp("save");
    let (folder, name) = save_folder(&dir.join("My Pad")).expect("a new folder");
    assert_eq!((folder, name.as_str()), (dir.join("My Pad.prj"), "My Pad"));
    let (folder, name) = save_folder(&dir.join("Song.PRJ")).expect("a new folder");
    assert_eq!((folder, name.as_str()), (dir.join("Song.PRJ"), "Song"));
    std::fs::create_dir_all(dir.join("Taken.prj")).expect("dir");
    assert_eq!(
        save_folder(&dir.join("Taken")),
        Err("Taken.prj already exists; choose another name. Nothing was written.".to_owned())
    );
    let export = Export { files: vec![ProjectFile { path: "Patch/001 A.p00".into(), bytes: vec![1] }], ..Export::default() };
    assert!(write_export(&dir.join("Taken.prj"), &export).is_err(), "an existing folder is left alone");
    write_export(&dir.join("New.prj"), &export).expect("written");
    assert_eq!(std::fs::read(dir.join("New.prj/Patch/001 A.p00")).expect("file"), [1]);
    assert_eq!(with_extension(Path::new("/x/Card"), "img"), PathBuf::from("/x/Card.img"));
    assert_eq!(with_extension(Path::new("/x/Card.IMG"), "img"), PathBuf::from("/x/Card.IMG"));
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_preset_comes_with_its_folders_samples_and_a_lone_patch_comes_alone() {
    let dir = temp("preset");
    let project = dir.join("Pad.prj");
    std::fs::create_dir_all(project.join("Patch")).expect("dir");
    std::fs::create_dir_all(project.join("wave")).expect("dir");
    let p00 = project.join("Patch/001 Pad.p00");
    std::fs::write(&p00, p00_bytes(FILE_LEN)).expect("write");
    // No samples yet: the patch alone.
    assert_eq!(preset_files(&p00).expect("read"), None);
    std::fs::write(project.join("wave/225 Kick.WAV"), b"RIFF").expect("write");
    std::fs::write(project.join("wave/notes.txt"), b"x").expect("write");
    let files = preset_files(&p00).expect("read").expect("a preset folder");
    let paths: Vec<_> = files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, ["Patch/001 Pad.p00", "Wave/225 Kick.WAV"]);
    assert_eq!(files[1].bytes, b"RIFF");
    // A .p00 outside a Patch folder.
    let lone = dir.join("002 Lone.p00");
    std::fs::write(&lone, p00_bytes(FILE_LEN)).expect("write");
    assert_eq!(preset_files(&lone).expect("read"), None);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_project_folder_gives_its_patches_samples_and_settings() {
    let dir = temp("project");
    std::fs::create_dir_all(dir.join("PATCH")).expect("dir");
    std::fs::create_dir_all(dir.join("Wave")).expect("dir");
    std::fs::create_dir_all(dir.join("Other")).expect("dir");
    for (path, bytes) in [
        ("PATCH/001 A.p00", &b"p"[..]),
        ("PATCH/.DS_Store", b"x"),
        ("Wave/225 K.aif", b"a"),
        ("Wave/001 L.w00", b"l"),
        ("V-Synth System.s00", b"s"),
        ("readme.txt", b"r"),
        ("Other/x.wav", b"w"),
    ] {
        std::fs::write(dir.join(path), bytes).expect("write");
    }
    let files = project_files(&dir).expect("read");
    let paths: Vec<_> = files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, ["V-Synth System.s00", "Patch/001 A.p00", "Wave/225 K.aif"]);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn save_dialog_names_are_safe() {
    assert_eq!(safe_file_name("Pad/Lead: 2"), "Pad_Lead_ 2");
    assert_eq!(safe_file_name("   "), "Preset");
}

#[test]
fn a_sample_load_with_no_engine_notes_it_and_starts_nothing() {
    let ctx = egui::Context::default();
    let mut s = state();
    let dir = temp("no-engine");
    let path = dir.join("Kick.wav");
    std::fs::write(&path, b"RIFF").expect("write");
    picked_files(&mut s, &Dialog::LoadSamples, &[path]);
    // The files are read on a helper thread first: the progress line says so.
    let running = s.sounds.running.as_ref().expect("reading");
    assert_eq!(running.job.progress(), "Reading 1 file\u{2026}");
    let note = finish(&mut s, &ctx, Duration::from_secs(10));
    assert_eq!(note, Note { place: Place::Samples, text: "The synth is not running.".into(), error: true });
    // A missing file is named.
    picked_files(&mut s, &Dialog::LoadSamples, &[dir.join("Gone.wav")]);
    let note = finish(&mut s, &ctx, Duration::from_secs(10));
    assert!(note.error && note.text.starts_with("Gone.wav: "), "{note:?}");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_project_load_and_an_export_write_run_off_the_ui_thread() {
    let ctx = egui::Context::default();
    let mut s = state();
    let dir = temp("io");
    std::fs::create_dir_all(dir.join("Empty.prj")).expect("dir");
    confirmed_load_project(&mut s, &dir.join("Empty.prj"));
    assert_eq!(s.sounds.running.as_ref().map(|r| r.job.progress()), Some("Reading Empty.prj\u{2026}".to_owned()));
    let note = finish(&mut s, &ctx, Duration::from_secs(10));
    assert_eq!(note.text, "Empty.prj has no Patch/*.p00, Wave/*.wav or *.s00 files. Nothing was loaded.");
    // An export's reply is written by a helper thread, then noted.
    let export = Export { files: vec![ProjectFile { path: "Patch/001 A.p00".into(), bytes: vec![7] }], ..Export::default() };
    let job = Job::SaveProject { dir: dir.join("Out.prj") };
    flow_result(&mut s, job, Ok(FlowReply::Exported { export, saved_first: false, written: None }));
    assert_eq!(s.sounds.running.as_ref().map(|r| r.job.progress()), Some("Writing Out.prj\u{2026}".to_owned()));
    let note = finish(&mut s, &ctx, Duration::from_secs(10));
    assert_eq!(note, Note { place: Place::Project, text: "Saved Out.prj (1 patch and no samples).".into(), error: false });
    assert_eq!(std::fs::read(dir.join("Out.prj/Patch/001 A.p00")).expect("written"), [7]);
    // A save that first wrote the current patch's edits says which patch.
    let export = Export { files: vec![ProjectFile { path: "Patch/001 A.p00".into(), bytes: vec![7] }], ..Export::default() };
    let job = Job::SaveProject { dir: dir.join("Edited.prj") };
    flow_result(&mut s, job, Ok(FlowReply::Exported { export, saved_first: false, written: Some(16) }));
    let note = finish(&mut s, &ctx, Duration::from_secs(10));
    assert_eq!(note.text, "Saved Edited.prj (1 patch and no samples). Patch 017's edits were written first.", "{note:?}");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_p00_save_writes_the_patch_bytes_to_the_chosen_file() {
    let ctx = egui::Context::default();
    let mut s = state();
    let dir = temp("p00-save");
    // The dialog's name gets .p00 (in any case it already has), and must not be empty.
    assert_eq!(save_patch_path(&dir.join("Pad")), Ok(dir.join("Pad.p00")));
    assert_eq!(save_patch_path(&dir.join("Pad.P00")), Ok(dir.join("Pad.P00")));
    assert!(save_patch_path(Path::new("/")).is_err_and(|e| e == "Give the file a name."));
    // Without an engine the save says so and writes nothing.
    picked_files(&mut s, &Dialog::SavePatchFile, &[dir.join("Pad")]);
    assert_eq!(s.sounds.note, Some(Note { place: Place::Preset, text: "The synth is not running.".into(), error: true }));
    assert!(!dir.join("Pad.p00").exists());
    // The engine's bytes are written as they are, on a helper thread; an existing file is replaced.
    std::fs::write(dir.join("Pad.p00"), b"old and longer than the new bytes").expect("old file");
    let reply = FlowReply::PatchFile { bytes: vec![1, 2, 3], waves: vec![7] };
    flow_result(&mut s, Job::SavePatchFile { path: dir.join("Pad.p00") }, Ok(reply));
    assert_eq!(s.sounds.running.as_ref().map(|r| r.job.progress()), Some("Writing Pad.p00\u{2026}".to_owned()));
    let note = finish(&mut s, &ctx, Duration::from_secs(10));
    assert_eq!(note, Note { place: Place::Preset, text: "Saved Pad.p00.".into(), error: false });
    assert_eq!(std::fs::read(dir.join("Pad.p00")).expect("written"), [1, 2, 3]);
    // A path that cannot be written is an error on the preset row.
    let reply = FlowReply::PatchFile { bytes: vec![1], waves: Vec::new() };
    flow_result(&mut s, Job::SavePatchFile { path: dir.join("No Such Folder/Pad.p00") }, Ok(reply));
    let note = finish(&mut s, &ctx, Duration::from_secs(10));
    assert!(note.error && note.place == Place::Preset && note.text.starts_with("Pad.p00: "), "{note:?}");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_p00_without_a_number_in_its_name_loads_into_the_into_slot() {
    let ctx = egui::Context::default();
    let mut s = state();
    let dir = temp("p00-unnumbered");
    let path = dir.join("Unsaved Pad.p00");
    std::fs::write(&path, p00_bytes(FILE_LEN)).expect("write");
    picked_files(&mut s, &Dialog::LoadPreset { slot: 9 }, &[path]);
    // It is read (no refusal for the name) and goes on to the load, which needs a synth.
    let note = finish(&mut s, &ctx, Duration::from_secs(10));
    assert_eq!(note, Note { place: Place::Preset, text: "The synth is not running.".into(), error: true });
    let short = dir.join("Short.p00");
    std::fs::write(&short, p00_bytes(FILE_LEN - 1)).expect("write");
    picked_files(&mut s, &Dialog::LoadPreset { slot: 9 }, &[short]);
    assert!(s.sounds.note.as_ref().is_some_and(|n| n.error && n.text.starts_with("Short.p00: ")), "{:?}", s.sounds.note);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn the_p00_note_names_the_user_samples_it_leaves_out() {
    let path = Path::new("/x/Pad.p00");
    assert_eq!(patch_file_note(path, &[]), "Saved Pad.p00.");
    assert_eq!(patch_file_note(path, &[3, 120]), "Saved Pad.p00.", "preset waves are in every synth");
    assert_eq!(
        patch_file_note(path, &[3, 225]),
        "Saved Pad.p00. It plays sample 225, which a .p00 does not hold; use PRESET FOLDER (.PRJ)\u{2026} to keep it."
    );
    assert_eq!(
        patch_file_note(path, &[3, 225, 300]),
        "Saved Pad.p00. It plays samples 225, 300, which a .p00 does not hold; use PRESET FOLDER (.PRJ)\u{2026} to keep them."
    );
}

#[test]
fn load_project_waits_for_confirm_and_a_new_action_drops_it() {
    let mut s = state();
    picked_files(&mut s, &Dialog::LoadProject, &[PathBuf::from("/x/Song.prj")]);
    assert_eq!(s.sounds.confirm, Some(Confirm::LoadProject(PathBuf::from("/x/Song.prj"))));
    assert!(s.sounds.running.is_none(), "nothing runs before CONFIRM");
    s.sounds.begin();
    assert_eq!(s.sounds.confirm, None);
}

#[test]
fn reset_without_a_package_says_so() {
    let mut s = state();
    confirmed_reset(&mut s);
    assert_eq!(s.sounds.note, Some(Note { place: Place::Reset, text: "Choose the OS package first.".into(), error: true }));
}

#[test]
fn the_sounds_tab_draws_with_notes_and_confirms() {
    let ctx = egui::Context::default();
    let mut s = state();
    s.setup_open = true;
    s.sounds.note = Some(Note { place: Place::Samples, text: imported_note(&[wave(225, "Kick")], None), error: false });
    s.sounds.offer_save = true;
    s.sounds.confirm = Some(Confirm::Reset);
    s.sounds.new_card = Some(DEFAULT_CARD_SIZE);
    for _ in 0..2 {
        ctx.run_ui(egui::RawInput::default(), |ui| crate::editor::draw(ui, &mut s)).drop_without_applying_deltas();
    }
    assert!(s.sounds.running.is_none());
}

/// Renders the SOUNDS tab, idle and busy, to `$NATIVE_UI_OUT/setup_sounds*.png` for visual
/// inspection.
#[test]
#[ignore = "writes PNG previews to $NATIVE_UI_OUT for visual inspection"]
#[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation, reason = "preview sizes are small")]
fn render_sounds_preview() {
    let Some(out) = std::env::var_os("NATIVE_UI_OUT") else {
        eprintln!("NATIVE_UI_OUT is not set: no previews written");
        return;
    };
    let out_dir = PathBuf::from(out);
    std::fs::create_dir_all(&out_dir).expect("create preview directory");
    let snap = Snapshot {
        package: Some(PathBuf::from("/Users/example/Downloads/VSYNTHXTv202.zip")),
        status: Some(Status::Ready { from_cache: true, elapsed: Duration::from_millis(900) }),
        error: None,
        stats: None,
    };
    let info = DiskInfo {
        free_bytes: 19_500_000,
        cluster_bytes: 2048,
        user_waves: Vec::new(),
        links: Vec::new(),
        current: Some(DiskTarget::internal()),
        sample_free: Some(21_000_000),
    };
    // The whole list on the canvas width: the SOUNDS rows are tall, so the page is taller than the canvas.
    let canvas = Vec2::new(crate::EDITOR_SIZE.0 as f32, 1600.0);
    for (name, busy) in [("setup_sounds.png", false), ("setup_sounds_busy.png", true)] {
        let mut s = state();
        s.setup_open = true;
        s.sounds.info = Some(info.clone());
        s.sounds.info_at = Some(Instant::now());
        if busy {
            s.sounds.running = Some(Running { job: Job::Import { files: 3, sent: SentFiles::default() }, generation: s.hub.generation() });
            s.sounds.confirm = Some(Confirm::LoadProject(PathBuf::from("/x/Song.prj")));
        } else {
            s.sounds.note =
                Some(Note { place: Place::Samples, text: imported_note(&[wave(225, "Kick"), wave(226, "Snare")], None), error: false });
            s.sounds.offer_save = true;
            s.sounds.new_card = Some(DEFAULT_CARD_SIZE);
            s.sounds.confirm = Some(Confirm::Reset);
        }
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::skin::fonts());
        let mut atlas = crate::native_ui::tests::Atlas::default();
        let (rgba, w, h) = crate::native_ui::tests::render_view(&ctx, &mut atlas, canvas, 1.0, &mut |ui, screen| {
            ui.painter().rect_filled(screen, 0.0, theme::VOID);
            crate::editor::setup_window(ui.ctx(), &mut s, &snap);
        });
        crate::native_ui::tests::write_png(&out_dir.join(name), w as u32, h as u32, &rgba);
    }
}

/// Watches the hub's output mute on a thread of its own, every 100 µs: a load's mute can begin and
/// end between two polls of the tab.
struct MuteWatch {
    /// Mutes begun since the watch started.
    begun: Arc<std::sync::atomic::AtomicU64>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl MuteWatch {
    fn start(hub: &Arc<crate::hub::Hub>) -> Self {
        use std::sync::atomic::Ordering;
        let begun = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let thread = {
            let (hub, begun, stop) = (Arc::clone(hub), Arc::clone(&begun), Arc::clone(&stop));
            std::thread::spawn(move || {
                let mut was = false;
                while !stop.load(Ordering::Relaxed) {
                    let now = hub.mute_wanted();
                    if now && !was {
                        begun.fetch_add(1, Ordering::Relaxed);
                    }
                    was = now;
                    std::thread::sleep(Duration::from_micros(100));
                }
            })
        };
        Self { begun, stop, thread: Some(thread) }
    }

    fn begun(&self) -> u64 {
        self.begun.load(std::sync::atomic::Ordering::Relaxed)
    }
}

impl Drop for MuteWatch {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

thread_local! {
    /// The mutes begun so far, while a test against the real OS watches them: each operation
    /// [`finish`] waits for is a load, and must mute the output while it runs.
    static WATCH: std::cell::RefCell<Option<MuteWatch>> = const { std::cell::RefCell::new(None) };
}

/// The mutes the watch has seen begin, if a watch runs on this thread.
fn mutes_begun() -> Option<u64> {
    WATCH.with(|w| w.borrow().as_ref().map(MuteWatch::begun))
}

/// Wait for the output mute to end: every load lets it go once it has ended.
fn wait_unmuted(s: &State, what: &str) {
    let start = Instant::now();
    while s.hub.mute_wanted() {
        assert!(start.elapsed() < Duration::from_secs(10), "the output stayed muted after {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Poll the tab until the running operation ends (or `limit` passes); returns its note. While a
/// [`MuteWatch`] runs, the operation must have muted the output, and the mute must end after it.
fn finish(s: &mut State, ctx: &egui::Context, limit: Duration) -> Note {
    let before = mutes_begun();
    let start = Instant::now();
    while s.sounds.running.is_some() && start.elapsed() < limit {
        poll(ctx, s);
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(s.sounds.running.is_none(), "still running after {limit:?}: {:?}", s.sounds.running);
    let note = s.sounds.note.clone().expect("a note");
    if let Some(before) = before {
        // The worker drops the mute only after a settle and the playing of the load's audio, so the
        // watch has seen it begin by the time the tab has the result.
        assert!(mutes_begun().is_some_and(|now| now > before) || s.hub.mute_wanted(), "the output was not muted while it ran: {note:?}");
        wait_unmuted(s, &note.text);
    }
    note
}

/// Wait for a flow sent straight to the hub (not through the tab). While a [`MuteWatch`] runs, the
/// flow's mute must end after it too, so the next operation's mute is seen to begin.
fn hub_flow(s: &State, limit: Duration) -> vxt_engine::flow::FlowResult {
    let start = Instant::now();
    loop {
        if let Some(result) = s.hub.take_flow_result() {
            if mutes_begun().is_some() {
                wait_unmuted(s, "a flow");
            }
            return result;
        }
        assert!(start.elapsed() < limit, "no flow result after {limit:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Fresh disk info through the tab's own request.
fn fresh_info(s: &mut State, ctx: &egui::Context) -> DiskInfo {
    s.sounds.info = None;
    s.sounds.info_at = None;
    s.sounds.info_asked = None;
    let start = Instant::now();
    while s.sounds.info.is_none() {
        assert!(start.elapsed() < Duration::from_mins(1), "no disk info");
        if s.sounds.info_asked.is_none() {
            let snap = s.hub.snapshot();
            want_info(s, &snap, false);
        }
        poll(ctx, s);
        std::thread::sleep(Duration::from_millis(20));
    }
    s.sounds.info.clone().expect("info")
}

/// Wait for a ready engine of a new generation (after a start or a reset), then let the OS settle.
fn wait_ready(s: &State, after_generation: u64) {
    let start = Instant::now();
    while s.hub.generation() == after_generation || !matches!(s.hub.snapshot().status, Some(Status::Ready { .. })) {
        assert!(start.elapsed() < Duration::from_mins(15), "engine not ready: {:?}", s.hub.snapshot().status);
        std::thread::sleep(Duration::from_millis(100));
    }
    std::thread::sleep(Duration::from_secs(8));
}

/// A preset folder `root/name` as SAVE PRESET… writes it, with the folder names spelled `patch` and
/// `wave`; fake bytes. Returns the folder.
fn preset_folder(root: &Path, name: &str, patch: &str, wave: &str) -> PathBuf {
    let dir = root.join(name);
    std::fs::create_dir_all(dir.join(patch)).expect("patch dir");
    std::fs::create_dir_all(dir.join(wave)).expect("wave dir");
    std::fs::write(dir.join(patch).join("001 Pad.p00"), b"p00").expect("p00");
    std::fs::write(dir.join(wave).join("225 Tone.wav"), b"wav").expect("wav");
    dir
}

#[test]
fn a_preset_folder_resolves_to_its_one_patch_and_its_samples() {
    let root = temp("preset-folder");
    let dir = preset_folder(&root, "Pad.prj", "Patch", "Wave");
    let p00 = preset_folder_patch(&dir).expect("one patch");
    assert_eq!(p00, dir.join("Patch/001 Pad.p00"));
    let files = preset_files(&p00).expect("read").expect("the samples come with it");
    let paths: Vec<_> = files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, ["Patch/001 Pad.p00", "Wave/225 Tone.wav"]);

    // The Patch folder picked directly: the same patch, with its project's samples.
    assert_eq!(preset_folder_patch(&dir.join("Patch")), Ok(p00.clone()));

    // Folder names in any letter case, as `sub_dir` matches them.
    let mixed = preset_folder(&root, "Mixed.prj", "PATCH", "wave");
    let p00 = preset_folder_patch(&mixed).expect("one patch");
    assert_eq!(p00, mixed.join("PATCH/001 Pad.p00"));
    let files = preset_files(&p00).expect("read").expect("samples");
    assert_eq!(files.len(), 2, "the `wave` folder is found");

    // No samples: the patch alone.
    std::fs::remove_dir_all(dir.join("Wave")).expect("remove");
    assert_eq!(preset_files(&dir.join("Patch/001 Pad.p00")).expect("read"), None);
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn a_preset_folder_without_one_patch_says_so() {
    let root = temp("preset-folder-errors");
    let empty = preset_folder(&root, "Empty.prj", "Patch", "Wave");
    std::fs::remove_file(empty.join("Patch/001 Pad.p00")).expect("remove");
    assert_eq!(preset_folder_patch(&empty), Err("Empty.prj has no .p00 patch. Nothing was loaded.".to_owned()));
    let bare = root.join("Bare");
    std::fs::create_dir_all(&bare).expect("dir");
    std::fs::write(bare.join("notes.txt"), b"x").expect("file");
    assert_eq!(preset_folder_patch(&bare), Err("Bare has no .p00 patch. Nothing was loaded.".to_owned()));

    let many = preset_folder(&root, "Many.prj", "Patch", "Wave");
    for n in ["002 Two.p00", "003 Three.P00"] {
        std::fs::write(many.join("Patch").join(n), b"p00").expect("p00");
    }
    std::fs::write(many.join("Patch/.hidden.p00"), b"p00").expect("hidden");
    let text = "Many.prj holds 3 patches; use LOAD PROJECT\u{2026} for a whole project, or LOAD PRESET\u{2026} \u{2192} .p00 file\u{2026} \
                for one of them. Nothing was loaded.";
    assert_eq!(preset_folder_patch(&many), Err(text.to_owned()));
    assert_eq!(preset_folder_patch(&many.join("Patch")), Err(text.replace("Many.prj", "Patch")), "the Patch folder itself");
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn picking_a_preset_folder_notes_the_error_on_the_preset_row() {
    let root = temp("preset-folder-note");
    let mut s = state();
    let empty = root.join("Empty.prj");
    std::fs::create_dir_all(empty.join("Patch")).expect("dir");
    picked_files(&mut s, &Dialog::LoadPresetFolder { slot: 3 }, &[empty]);
    let note = s.sounds.note.clone().expect("note");
    assert_eq!((note.place, note.error), (Place::Preset, true));
    assert_eq!(note.text, "Empty.prj has no .p00 patch. Nothing was loaded.");
    assert!(s.sounds.running.is_none());
    std::fs::remove_dir_all(&root).ok();
}

/// The file names in `dir`, sorted.
fn listing(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> =
        std::fs::read_dir(dir).map(|d| d.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect()).unwrap_or_default();
    names.sort();
    names
}

/// SAVE PROJECT… into `dir/name`, through the tab.
fn save_project(s: &mut State, ctx: &egui::Context, dir: &Path, name: &str) -> PathBuf {
    picked_files(s, &Dialog::SaveProject, &[dir.join(name)]);
    let note = finish(s, ctx, Duration::from_mins(3));
    eprintln!("save project {name}: {note:?}");
    assert!(!note.error && note.text.starts_with(&format!("Saved {name}.prj (512 patches")), "{note:?}");
    dir.join(format!("{name}.prj"))
}

/// For the tests against the real OS: no info lines from the engine's JIT. Cranelift
/// (`cranelift_jit::backend` and the other `cranelift_*` targets) logs every function it compiles at
/// info level, from the engine's threads, which the test harness does not capture: gigabytes per
/// run. The global logger (nih-plug's, installed before any test runs) cannot filter by target
/// once installed, so this caps the level at warnings as the plugin does in a host
/// (`quiet_logging`, which `VXT_LOG_INFO` turns off). Tests only: nothing in the plugin calls it.
fn quiet_jit_logs() {
    crate::quiet_logging();
}

/// The SOUNDS operations against the real OS, through the hub as the editor drives them: disk
/// info, LOAD SAMPLES…, SAVE TO DISK, SAVE PRESET…, LOAD PRESET…, SAVE PROJECT… and LOAD PROJECT…
/// of that folder, NEW CARD…, RESET TO FACTORY… with the card in, a card project (saved there by
/// the OS's Save Project) taking LOAD SAMPLES…, EJECT and CHOOSE…. Uses the snapshot cache of the
/// installed plugin.
///
/// `VSYNTH_XT_ZIP=…/VSYNTHXTv202.zip cargo test --release --lib sounds_against_the_os -- --ignored --nocapture`
#[test]
#[ignore = "needs the user's OS package (VSYNTH_XT_ZIP)"]
#[allow(
    clippy::too_many_lines,
    clippy::cast_possible_truncation,
    reason = "one walk through the tab; a sine of amplitude 12 000"
)]
fn sounds_against_the_os() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let Some(zip) = std::env::var_os("VSYNTH_XT_ZIP").map(PathBuf::from) else {
        eprintln!("skipped: set VSYNTH_XT_ZIP");
        return;
    };
    quiet_jit_logs();
    let ctx = egui::Context::default();
    let mut s = state();
    let before = s.hub.generation();
    s.hub.set_package(&zip);
    // The host's side: take the audio as fast as the engine makes it, so emulated time runs.
    let stop = Arc::new(AtomicBool::new(false));
    let puller = {
        let (hub, stop) = (Arc::clone(&s.hub), Arc::clone(&stop));
        std::thread::spawn(move || {
            let mut port = None;
            let mut block = [[0.0f32; 2]; 512];
            while !stop.load(Ordering::Relaxed) {
                hub.exchange_audio(&mut port);
                // As the plugin's audio thread: nothing is taken before the engine reports ready, so
                // the worker can queue its first audio (and let the start's mute go).
                if let Some(port) = port.as_mut()
                    && port.is_ready()
                {
                    let _ = port.pop_frames(&mut block);
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        })
    };
    wait_ready(&s, before);
    assert!(!s.hub.mute_wanted(), "the engine is ready and nothing loads: the output plays");
    // From here every operation `finish` waits for must mute the output while it runs.
    WATCH.with(|w| *w.borrow_mut() = Some(MuteWatch::start(&s.hub)));
    let factory = s.hub.synth_catalog().expect("catalog");
    let factory_5 = factory.patches[4].name.clone();

    // Disk info, in the synth's own units.
    let info = fresh_info(&mut s, &ctx);
    eprintln!("info: free {} B, sample free {:?}, current {:?}", info.free_bytes, info.sample_free, info.current);
    assert_eq!(info.sample_free, Some(vxt_engine::disk::SAMPLE_MEMORY_BYTES));
    assert_eq!(destination(info.current.as_ref(), Some(info.free_bytes)), "Into the internal project \u{00B7} 18.7 MB free");

    let dir = temp("os");
    // LOAD SAMPLES…: half a second of a 440 Hz sine.
    let samples = (0..22_050).map(|i| (((f64::from(i) * 440.0 * std::f64::consts::TAU / 44_100.0).sin() * 12_000.0) as i32) << 16).collect();
    let wav = vxt_engine::wavefile::encode_wav(&vxt_engine::wavefile::Audio { rate: 44_100, channels: 1, bits: 16, samples });
    let wav_path = dir.join("Test Tone.wav");
    std::fs::write(&wav_path, wav).expect("write wav");
    picked_files(&mut s, &Dialog::LoadSamples, std::slice::from_ref(&wav_path));
    let note = finish(&mut s, &ctx, Duration::from_mins(3));
    eprintln!("import: {note:?}");
    assert!(!note.error && note.text.starts_with("Loaded 1 sample: 225 "), "{note:?}");
    assert!(s.sounds.offer_save);

    // The editor adopts the engine's new catalog on its next frame, and the oscillator's PCM wave
    // picker lists the imported sample by its number and name.
    crate::editor::refresh_lcd(&ctx, &mut s);
    let held = s.catalog.clone().expect("the editor holds a catalog");
    assert!(!Arc::ptr_eq(&held, &factory), "a new catalog was published after the import");
    assert_eq!(held.waves.iter().find(|w| w.index == 225).map(|w| w.name.as_str()), Some("Test Tone"));
    assert!(held.waves.windows(2).all(|p| p[0].index < p[1].index), "sorted, no duplicates");
    let items = crate::native_ui::pcm_wave_items(Some(&held));
    assert!(items.contains(&(225, "225: Test Tone".to_owned())), "the picker lists the sample: {:?}", &items[items.len().saturating_sub(3)..]);

    // A flow that fails (a file that is not audio) mutes the output while it runs, and lets it go.
    let begun = mutes_begun().expect("watched");
    let broken = vxt_engine::disk::AudioFile { name: "Broken.wav".into(), bytes: vec![0; 64] };
    assert!(s.hub.run_flow(FlowRequest::ImportSamples(vec![broken])));
    let failed = hub_flow(&s, Duration::from_mins(1));
    eprintln!("a failing import: {failed:?}");
    assert!(failed.is_err(), "{failed:?}");
    assert!(mutes_begun().is_some_and(|now| now > begun) || s.hub.mute_wanted(), "the failing flow muted the output");
    wait_unmuted(&s, "a failed flow");

    // SAVE TO DISK.
    s.sounds.begin();
    start_flow(&mut s, Job::SaveToDisk, FlowRequest::SaveProject);
    let note = finish(&mut s, &ctx, Duration::from_mins(3));
    eprintln!("save to disk: {note:?}");
    assert_eq!(note.text, "Saved the samples on the synth's internal disk.", "{note:?}");

    // SAVE PRESET…, then LOAD PRESET… of its patch into 005 (a folder without samples).
    picked_files(&mut s, &Dialog::SavePreset, &[dir.join("My Pad")]);
    let note = finish(&mut s, &ctx, Duration::from_mins(3));
    eprintln!("save preset: {note:?}");
    assert!(!note.error && note.text.starts_with("Saved My Pad.prj (1 patch"), "{note:?}");
    let p00 = dir.join("My Pad.prj/Patch/001 My Pad.p00");
    assert!(p00.is_file(), "{p00:?}");
    picked_files(&mut s, &Dialog::SavePreset, &[dir.join("My Pad")]);
    let note = s.sounds.note.clone().expect("note");
    assert!(note.error && note.text.contains("already exists"), "{note:?}");
    picked_files(&mut s, &Dialog::LoadPreset { slot: 5 }, &[p00]);
    let note = finish(&mut s, &ctx, Duration::from_mins(1));
    eprintln!("load preset: {note:?}");
    assert!(!note.error, "{note:?}");

    // The edit buffer plays the sample (PCM, then the wave picker's DT1), SAVE PRESET… writes its
    // folder with the sample in it, and LOAD PRESET… → Preset folder… loads that folder into 007.
    let (pcm, pick) = (
        vxt_engine::synth_state::dt1_u7(vxt_engine::synth_state::addr_zone(0, 0x12), 1),
        vxt_engine::synth_state::dt1_nib4_u16(vxt_engine::synth_state::addr_zone(0, 0x28), 225),
    );
    assert!(s.hub.send_midi_raw(pcm) && s.hub.send_midi_raw(pick));
    std::thread::sleep(Duration::from_secs(2));
    picked_files(&mut s, &Dialog::SavePreset, &[dir.join("Tone Pad")]);
    let note = finish(&mut s, &ctx, Duration::from_mins(3));
    eprintln!("save preset with a sample: {note:?}");
    assert!(!note.error && note.text.starts_with("Saved Tone Pad.prj (1 patch and 1 sample"), "{note:?}");
    let folder = dir.join("Tone Pad.prj");
    let waves = listing(&folder.join("Wave"));
    assert_eq!(waves.len(), 1, "{waves:?}");
    assert!(waves[0].starts_with("225 "), "{waves:?}");
    picked_files(&mut s, &Dialog::LoadPresetFolder { slot: 7 }, std::slice::from_ref(&folder));
    let note = finish(&mut s, &ctx, Duration::from_mins(3));
    eprintln!("load preset folder: {note:?}");
    assert!(!note.error && note.text.contains("007"), "{note:?}");
    assert!(s.hub.run_flow(FlowRequest::ExportPatch { source: PatchSource::Slot(6), name: None, save_first: true }));
    let exported = hub_flow(&s, Duration::from_mins(3));
    let Ok(vxt_engine::flow::FlowReply::Exported { export, .. }) = exported else { panic!("could not export slot 007: {exported:?}") };
    let played: Vec<u16> = export
        .files
        .iter()
        .filter(|f| f.path.starts_with("Wave/"))
        .filter_map(|f| f.path["Wave/".len()..].split(' ').next()?.parse().ok())
        .collect();
    assert_eq!(played.len(), 1, "slot 007 plays one sample: {played:?}");
    // The sample is in the synth's RAM: the loaded preset's own copy, not the original 225.
    let start = Instant::now();
    let in_ram = loop {
        let waves = s.hub.synth_catalog().map(|c| c.waves.iter().map(|w| w.index).collect::<Vec<_>>()).unwrap_or_default();
        if waves.contains(&played[0]) || start.elapsed() > Duration::from_secs(30) {
            break waves;
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    eprintln!("slot 007 plays {played:?}; waves in RAM: {:?}", in_ram.iter().filter(|n| **n >= 225).collect::<Vec<_>>());
    assert!(in_ram.contains(&played[0]), "the sample it plays is in RAM");

    // SAVE PRESET… → .P00 FILE… of a patch that plays a sample imported just now and not saved:
    // the patch alone is written (no Save Project runs, the sample stays unsaved), it loads back
    // into another slot, and that slot plays the same wave number. The file's name has no patch
    // number: LOAD PRESET… does not need one.
    let tone_2 = dir.join("Second Tone.wav");
    let samples = (0..22_050).map(|i| (((f64::from(i) * 220.0 * std::f64::consts::TAU / 44_100.0).sin() * 9_000.0) as i32) << 16).collect();
    std::fs::write(&tone_2, vxt_engine::wavefile::encode_wav(&vxt_engine::wavefile::Audio { rate: 44_100, channels: 1, bits: 16, samples }))
        .expect("write wav");
    picked_files(&mut s, &Dialog::LoadSamples, &[tone_2]);
    let note = finish(&mut s, &ctx, Duration::from_mins(3));
    eprintln!("import of a second sample: {note:?}");
    let unsaved: u16 = note.text.strip_prefix("Loaded 1 sample: ").and_then(|t| t.split(' ').next()?.parse().ok()).expect("a sample number");
    assert!(unsaved > 225, "{note:?}");
    let on_disk = |info: &DiskInfo| info.user_waves.iter().any(|w| w.number == unsaved);
    assert!(!on_disk(&fresh_info(&mut s, &ctx)), "the new sample is not on the disk yet");
    let pick = vxt_engine::synth_state::dt1_nib4_u16(vxt_engine::synth_state::addr_zone(0, 0x28), unsaved);
    assert!(s.hub.send_midi_raw(pick));
    std::thread::sleep(Duration::from_secs(2));
    picked_files(&mut s, &Dialog::SavePatchFile, &[dir.join("Unsaved Pad")]);
    let note = finish(&mut s, &ctx, Duration::from_mins(1));
    eprintln!("save preset as a .p00 file: {note:?}");
    assert_eq!(
        note.text,
        format!("Saved Unsaved Pad.p00. It plays sample {unsaved:03}, which a .p00 does not hold; use PRESET FOLDER (.PRJ)\u{2026} to keep it."),
        "{note:?}"
    );
    assert!(!note.error);
    let file = std::fs::read(dir.join("Unsaved Pad.p00")).expect("the .p00");
    assert_eq!(file.len(), FILE_LEN);
    assert!(s.hub.run_flow(FlowRequest::ExportPatchFile { source: PatchSource::EditBuffer }));
    let Ok(vxt_engine::flow::FlowReply::PatchFile { bytes, waves }) = hub_flow(&s, Duration::from_mins(1)) else { panic!("no patch file") };
    assert_eq!(bytes, file, "the file holds the edit buffer's patch");
    assert!(waves.contains(&unsaved), "{waves:?}");
    assert!(!on_disk(&fresh_info(&mut s, &ctx)), "the save did not run Save Project: the sample is still unsaved");
    picked_files(&mut s, &Dialog::LoadPreset { slot: 9 }, &[dir.join("Unsaved Pad.p00")]);
    let note = finish(&mut s, &ctx, Duration::from_mins(1));
    eprintln!("load the .p00 into 009: {note:?}");
    assert!(!note.error && note.text.contains("009"), "{note:?}");
    assert!(s.hub.run_flow(FlowRequest::ExportPatchFile { source: PatchSource::Slot(8) }));
    let Ok(vxt_engine::flow::FlowReply::PatchFile { waves, .. }) = hub_flow(&s, Duration::from_mins(1)) else { panic!("no patch file") };
    assert!(waves.contains(&unsaved), "patch 009 plays the same wave: {waves:?}");
    assert!(!on_disk(&fresh_info(&mut s, &ctx)), "loading it did not save the sample either");

    // SAVE PROJECT…: the 512 patches (005 is the preset now) and the sample.
    let project = save_project(&mut s, &ctx, &dir, "Song");
    let patches = listing(&project.join("Patch"));
    assert_eq!(patches.len(), 512);
    let edited_5 = patches[4].clone();
    eprintln!("patch 005 in the project: {edited_5}");
    assert!(listing(&project.join("Wave")).iter().any(|n| n.starts_with("225 ") && n.to_ascii_lowercase().ends_with(".wav")));

    // NEW CARD… (128 MB).
    picked_files(&mut s, &Dialog::NewCard { size_bytes: 128 << 20 }, &[dir.join("Test Card")]);
    let note = finish(&mut s, &ctx, Duration::from_mins(1));
    eprintln!("new card: {note:?}");
    assert_eq!(note.text, "Created a 128 MB card, Test Card.img, and inserted it.");
    let card_path = s.hub.pc_card_status().path.expect("a card");

    // RESET TO FACTORY…: factory patches, no samples, the card kept.
    let generation = s.hub.generation();
    confirmed_reset(&mut s);
    assert_eq!(s.sounds.note.as_ref().map(|n| n.error), Some(false));
    assert!(s.hub.mute_wanted(), "the output is muted from the reset until the new engine is ready");
    wait_ready(&s, generation);
    assert!(!s.hub.mute_wanted(), "and plays again once it is");
    let start = Instant::now();
    while s.hub.pc_card_status().path.is_none() && start.elapsed() < Duration::from_secs(30) {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(s.hub.pc_card_status().path, Some(card_path.clone()), "the card stays in the slot");
    let catalog = s.hub.synth_catalog().expect("catalog");
    assert_eq!(catalog.patches[4].name, factory_5, "factory patch 005 is back");
    assert_eq!(catalog.patches[0].name, factory.patches[0].name);
    let info = fresh_info(&mut s, &ctx);
    eprintln!("after reset: {info:?}");
    assert_eq!(info.sample_free, Some(vxt_engine::disk::SAMPLE_MEMORY_BYTES), "no samples in memory");
    assert!(info.user_waves.iter().all(|w| w.number != 225), "no sample 225 on the disk");
    let factory_project = save_project(&mut s, &ctx, &dir, "Factory");
    assert_ne!(listing(&factory_project.join("Patch"))[4], edited_5, "the saved factory project has the factory 005");
    assert!(listing(&factory_project.join("Wave")).iter().all(|n| !n.starts_with("225 ")), "and no sample");

    // LOAD PROJECT… of the saved folder: its patches and sample come back.
    confirmed_load_project(&mut s, &project);
    let note = finish(&mut s, &ctx, Duration::from_mins(5));
    eprintln!("load project: {note:?}");
    assert_eq!(note.text, "Loaded Song.prj (512 patches and 3 samples).", "{note:?}");
    let reloaded = save_project(&mut s, &ctx, &dir, "Reloaded");
    assert_eq!(listing(&reloaded.join("Patch")), patches, "the project's patches are back");
    assert_eq!(listing(&reloaded.join("Wave")), listing(&project.join("Wave")), "and its samples");
    let info = fresh_info(&mut s, &ctx);
    assert!(info.sample_free.is_some_and(|b| b < vxt_engine::disk::SAMPLE_MEMORY_BYTES), "{info:?}");

    // A card project: the OS's Save Project onto the card opens it; LOAD SAMPLES… goes there.
    assert!(s.hub.run_flow_on(DiskTarget::card("Card Song"), FlowRequest::SaveProject));
    let saved = hub_flow(&s, Duration::from_mins(5));
    eprintln!("save project to the card: {saved:?}");
    assert!(saved.is_ok(), "{saved:?}");
    let info = fresh_info(&mut s, &ctx);
    eprintln!("card project info: {:?}, card {:?}", info.current, s.hub.pc_card_status());
    assert_eq!(info.current, Some(DiskTarget::card("Card Song")));
    let free = s.hub.pc_card_status().free_bytes;
    let text = destination(info.current.as_ref(), free);
    eprintln!("destination: {text}");
    assert!(text.starts_with("Into card project Card Song \u{00B7} ") && text.ends_with(" MB free"), "{text}");
    picked_files(&mut s, &Dialog::LoadSamples, &[wav_path]);
    let note = finish(&mut s, &ctx, Duration::from_mins(3));
    eprintln!("import to the card: {note:?}");
    assert!(!note.error && note.text.ends_with("keeps it on the PC card (Card Song)."), "{note:?}");
    s.sounds.begin();
    start_flow(&mut s, Job::SaveToDisk, FlowRequest::SaveProject);
    let note = finish(&mut s, &ctx, Duration::from_mins(3));
    eprintln!("save to the card: {note:?}");
    assert_eq!(note.text, "Saved the samples on the PC card (Card Song).", "{note:?}");
    let after = s.hub.pc_card_status().free_bytes;
    assert!(after < free, "the sample went onto the card: {free:?} -> {after:?}");

    // EJECT, and CHOOSE… of the same file.
    eject(&mut s);
    let note = finish(&mut s, &ctx, Duration::from_mins(1));
    eprintln!("eject: {note:?}");
    assert_eq!(note.text, "Ejected Test Card.img. The file holds all the synth wrote to it.");
    picked_files(&mut s, &Dialog::ChooseCard, &[card_path]);
    let note = finish(&mut s, &ctx, Duration::from_mins(1));
    eprintln!("choose: {note:?}");
    assert_eq!(note.text, "Inserted Test Card.img (128 MB).");
    eject(&mut s);
    let _ = finish(&mut s, &ctx, Duration::from_mins(1));

    // A project whose card file is not there (a drive not mounted): it stays the project's card,
    // so the next host save keeps it, and the tab shows it missing until EJECT forgets it.
    let gone = dir.join("Gone.img");
    s.hub.prefer_pc_card(Some(gone.clone()));
    let start = Instant::now();
    while s.hub.pc_card_missing().is_none() && start.elapsed() < Duration::from_secs(30) {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(s.hub.pc_card_missing(), Some(gone.clone()), "{:?}", s.hub.pc_card_status());
    assert!(s.hub.pc_card_status().last_error.is_some_and(|e| e.contains("not found")));
    assert_eq!(s.hub.pc_card_path(), Some(gone.clone()), "the save keeps the missing card");
    eject(&mut s);
    assert_eq!(s.sounds.note.as_ref().map(|n| n.text.as_str()), Some("Gone.img is no longer this project's card."));
    assert_eq!(s.hub.pc_card_path(), None);

    WATCH.with(|w| *w.borrow_mut() = None);
    stop.store(true, Ordering::Relaxed);
    puller.join().expect("puller");
    s.hub.stop();
    assert!(!s.hub.mute_wanted(), "a stopped hub holds no mute");
    std::fs::remove_dir_all(&dir).ok();
}

/// The host's side of the audio for a test against the real OS: takes the audio in real time, as
/// a host does (so the engine gets ahead, and a state capture can pause it without a drop-out),
/// and keeps the loudest sample since the last [`Puller::peak`] and the frames it was short of
/// since the last [`Puller::drop_outs`].
struct Puller {
    stop: Arc<std::sync::atomic::AtomicBool>,
    peak: Arc<std::sync::atomic::AtomicU32>,
    short: Arc<std::sync::atomic::AtomicU64>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Puller {
    fn start(hub: &Arc<crate::hub::Hub>) -> Self {
        use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
        let stop = Arc::new(AtomicBool::new(false));
        let peak = Arc::new(AtomicU32::new(0));
        let short = Arc::new(AtomicU64::new(0));
        let thread = {
            let (hub, stop, peak, short) = (Arc::clone(hub), Arc::clone(&stop), Arc::clone(&peak), Arc::clone(&short));
            std::thread::spawn(move || {
                let mut port = None;
                let mut block = [[0.0f32; 2]; 512];
                let (start, mut taken) = (std::time::Instant::now(), 0usize);
                while !stop.load(Ordering::Relaxed) {
                    hub.exchange_audio(&mut port);
                    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "a frame count")]
                    let due = ((start.elapsed().as_secs_f64() * vxt_engine::ENGINE_RATE) as usize).saturating_sub(taken);
                    let due = due.min(block.len());
                    taken += due;
                    if let Some(port) = port.as_mut()
                        && port.is_ready()
                    {
                        // As the plugin's audio thread: the most one callback takes, so captures
                        // may run.
                        let pull = crate::buffer::floor_frames(block.len(), vxt_engine::ENGINE_RATE);
                        if port.host_pull() != pull {
                            port.set_host_pull(pull);
                        }
                        let n = port.pop_frames(&mut block[..due]);
                        short.fetch_add((due - n) as u64, Ordering::Relaxed);
                        let loudest = block[..n].iter().flatten().fold(0.0f32, |m, v| m.max(v.abs()));
                        peak.fetch_max(loudest.to_bits(), Ordering::Relaxed);
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
            })
        };
        Self { stop, peak, short, thread: Some(thread) }
    }

    /// The frames the host was short of since the last call: a drop-out.
    fn drop_outs(&self) -> u64 {
        self.short.swap(0, std::sync::atomic::Ordering::Relaxed)
    }

    /// Run `capture` (one or more state captures) and assert it caused no drop-out: the hard rule
    /// that saving the state never touches playback, end to end against the real OS.
    fn without_drop_outs<R>(&self, what: &str, capture: impl FnOnce() -> R) -> R {
        // Let a drop-out from before (a load, a restart) pass first.
        std::thread::sleep(Duration::from_millis(200));
        let before = self.drop_outs();
        let result = capture();
        // A pause ends before the capture returns; give the host side a block or two to notice.
        std::thread::sleep(Duration::from_millis(100));
        let short = self.drop_outs();
        eprintln!("{what}: {short} frames short (before it: {before})");
        assert_eq!(short, 0, "{what}: a capture caused a drop-out");
        result
    }

    /// The loudest sample since the last call.
    fn peak(&self) -> f32 {
        f32::from_bits(self.peak.swap(0, std::sync::atomic::Ordering::Relaxed))
    }
}

impl Drop for Puller {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Tap the LCD at `(x, y)` through the front panel, as the screen does.
fn tap_lcd(s: &State, x: u16, y: u16) {
    assert!(s.hub.panel_input(vxt_engine::PanelInput::Touch { x, y, down: true }));
    std::thread::sleep(Duration::from_millis(300));
    assert!(s.hub.panel_input(vxt_engine::PanelInput::Touch { x, y, down: false }));
    std::thread::sleep(Duration::from_millis(1500));
}

/// The work copy the instance would save now.
fn saved_copy(s: &State) -> vxt_engine::WorkCopy {
    let text = s.hub.work_copy_text();
    vxt_engine::WorkCopy::decode(&crate::state::decode_base64(&text).expect("base64")).expect("a work copy")
}

/// The user's work survives a machine state this build rejects: a sample imported from a file
/// (a generated sine), patch 017 playing it (written into its slot), and the edit buffer edited
/// on the OS's own screen. The state is then loaded again with its delta's snapshot version
/// changed, so the engine starts fresh, and with the work copy: the hub rebuilds the work on its
/// own (no editor frames), says so, and the slot, the edit buffer and the sample's audio are back,
/// and a note sounds. The copy also holds a second sample saved under a number with a gap before
/// it, which the OS gives the next free number, and two whose names the import could change: one
/// that starts with three digits (`808 Kick`, which the OS keeps) and one with a character a FAT
/// name cannot hold (`Hit:Snare`, which comes back as `Hit_Snare`). Each file follows its sample
/// to the number and name the OS gave it, so the copy written after the rebuild still holds all
/// the samples' files.
///
/// `VSYNTH_XT_ZIP=…/VSYNTHXTv202.zip cargo test --release --lib work_survives_a_rejected_state -- --ignored --nocapture`
#[test]
#[ignore = "needs the user's OS package (VSYNTH_XT_ZIP)"]
#[allow(clippy::too_many_lines, clippy::cast_possible_truncation, reason = "one walk; a sine of amplitude 12 000")]
fn work_survives_a_rejected_state() {
    use nih_plug::params::persist::PersistentField;
    let Some(zip) = std::env::var_os("VSYNTH_XT_ZIP").map(PathBuf::from) else {
        eprintln!("skipped: set VSYNTH_XT_ZIP");
        return;
    };
    quiet_jit_logs();
    let ctx = egui::Context::default();
    let mut s = state();
    let before = s.hub.generation();
    s.hub.set_package(&zip);
    let puller = Puller::start(&s.hub);
    wait_ready(&s, before);

    // LOAD SAMPLES…: half a second of a 440 Hz sine.
    let dir = temp("rebuild");
    let samples: Vec<i32> =
        (0..22_050).map(|i| (((f64::from(i) * 440.0 * std::f64::consts::TAU / 44_100.0).sin() * 12_000.0) as i32) << 16).collect();
    let wav = vxt_engine::wavefile::encode_wav(&vxt_engine::wavefile::Audio { rate: 44_100, channels: 1, bits: 16, samples: samples.clone() });
    let wav_path = dir.join("Rebuild Tone.wav");
    std::fs::write(&wav_path, &wav).expect("write wav");
    picked_files(&mut s, &Dialog::LoadSamples, std::slice::from_ref(&wav_path));
    let note = finish(&mut s, &ctx, Duration::from_mins(3));
    eprintln!("import: {note:?}");
    let number: u16 = note.text.strip_prefix("Loaded 1 sample: ").and_then(|t| t.split(' ').next()?.parse().ok()).expect("a sample number");

    // Patch 017 plays it: the edit buffer's OSC1 set to PCM and the sample, saved as a .p00 and
    // loaded into 017 (written into its slot and selected).
    let (pcm, pick) = (
        vxt_engine::synth_state::dt1_u7(vxt_engine::synth_state::addr_zone(0, 0x12), 1),
        vxt_engine::synth_state::dt1_nib4_u16(vxt_engine::synth_state::addr_zone(0, 0x28), number),
    );
    assert!(s.hub.send_midi_raw(pcm) && s.hub.send_midi_raw(pick));
    std::thread::sleep(Duration::from_secs(2));
    picked_files(&mut s, &Dialog::SavePatchFile, &[dir.join("Tone 17")]);
    let note = finish(&mut s, &ctx, Duration::from_mins(1));
    eprintln!("save .p00: {note:?}");
    assert!(!note.error, "{note:?}");
    picked_files(&mut s, &Dialog::LoadPreset { slot: 17 }, &[dir.join("Tone 17.p00")]);
    let note = finish(&mut s, &ctx, Duration::from_mins(1));
    eprintln!("load into 017: {note:?}");
    assert!(!note.error && note.text.contains("017"), "{note:?}");
    std::thread::sleep(Duration::from_secs(2));
    puller.without_drop_outs("the refresh after the load", || s.hub.run_refresh(Instant::now()));
    let written = saved_copy(&s);
    assert_eq!(written.current_patch, 16, "017 is selected");
    let slot = written.slots.iter().find(|(n, _)| *n == 16).map(|(_, body)| *body).expect("slot 017 is in the copy");
    assert!(written.samples.iter().any(|f| f.number == number && f.bytes == wav), "the sample's file is in the copy");

    // An edit on the OS's own screen (OSC1 tab, Pitch tab, edit knob 1), no plugin control: the
    // state is dirty, and the edit gets into the copy.
    assert!(!s.hub.saved.is_dirty(), "clean after the refresh");
    tap_lcd(&s, 50, 226);
    tap_lcd(&s, 20, 55);
    assert!(s.hub.panel_input(vxt_engine::PanelInput::Knob { knob: 0, value: 127 }));
    std::thread::sleep(Duration::from_secs(2));
    assert!(s.hub.saved.is_dirty(), "a panel edit marks the state dirty");
    puller.without_drop_outs("the refresh after the edit", || s.hub.run_refresh(Instant::now()));
    let work = saved_copy(&s);
    eprintln!("edited: {}, edit buffer differs from slot 017: {}", work.edited, work.edit_buffer != slot);
    assert!(work.edited && work.edit_buffer != slot, "the knob edit is in the copy's edit buffer");
    assert_eq!(work.slots.iter().find(|(n, _)| *n == 16).map(|(_, b)| *b), Some(slot), "the slot keeps what was written");

    // The state as the host saved it, with its delta's snapshot version changed: this build
    // rejects it and starts fresh. The refresher (not the editor) drives what follows.
    let mut delta = crate::state::decode_base64(&s.hub.saved_state_text()).expect("base64");
    let version = u32::from_le_bytes(delta[12..16].try_into().expect("four bytes"));
    delta[12..16].copy_from_slice(&(version + 1).to_le_bytes());
    // A second sample, saved under a number with a gap before it (a 660 Hz sine), and two whose
    // names the import could change (550 and 770 Hz).
    let sine = |hz: f64| {
        let samples: Vec<i32> =
            (0..22_050).map(|i| (((f64::from(i) * hz * std::f64::consts::TAU / 44_100.0).sin() * 12_000.0) as i32) << 16).collect();
        vxt_engine::wavefile::encode_wav(&vxt_engine::wavefile::Audio { rate: 44_100, channels: 1, bits: 16, samples })
    };
    let gap = number + 5;
    let gap_wav = sine(660.0);
    let mut gapped = saved_copy(&s);
    assert!(gapped.samples.iter().all(|f| f.number < gap), "{gap} is free in the copy");
    let extra = [(gap, "Gap Tone", "Gap Tone.wav", gap_wav.clone()), (gap + 1, "808 Kick", "kick.wav", sine(550.0)), (gap + 2, "Hit:Snare", "snare.wav", sine(770.0))];
    for (n, name, file, bytes) in &extra {
        gapped.samples.push(vxt_engine::SampleFile { number: *n, os_name: (*name).into(), file_name: (*file).into(), edited: false, bytes: bytes.clone() });
    }
    let copy_text = crate::state::encode_base64(&gapped.encode());
    // Once the rebuild is decided, the saved copy is the loaded one marked pinned.
    let pinned_text = crate::state::encode_base64(&vxt_engine::WorkCopy { pinned: true, ..gapped.clone() }.encode());
    s.hub.start_refresher();
    let restarted = s.hub.generation();
    s.params.machine_state.set(crate::state::encode_base64(&delta));
    s.params.work_copy.set(copy_text.clone());
    assert!(s.hub.work_copy_pinned(), "the loaded copy is kept from the refresher at once");
    wait_ready(&s, restarted);
    let start = Instant::now();
    let note = loop {
        if let Some(note) = s.hub.rebuild_note() {
            break note;
        }
        let text = s.hub.work_copy_text();
        assert!(*text == copy_text || *text == pinned_text, "a host save during the rebuild gets the loaded copy");
        assert!(start.elapsed() < Duration::from_mins(5), "no rebuild: {:?}", s.hub.restore_note());
        std::thread::sleep(Duration::from_millis(200));
    };
    eprintln!("note: {note}");
    assert!(note.starts_with("Rebuilt your work from its saved copy: ") && note.contains("4 samples ("), "{note}");
    assert!(!note.contains("could not be rebuilt"), "{note}");
    assert_eq!(s.hub.restore_note().as_deref(), Some(note.as_str()), "the editor shows it");
    assert!(!s.hub.work_copy_pinned(), "everything came back: the copy follows the machine again");
    wait_unmuted(&s, "the rebuild");

    // The machine as the OS has it now.
    std::thread::sleep(Duration::from_secs(2));
    let (requester, _) = s.hub.ready_requester().expect("ready");
    let (_, _, part) = puller
        .without_drop_outs("a capture after the rebuild", || requester.request_work(Duration::from_secs(5)))
        .expect("a capture");
    let part = part.expect("the V-Synth OS");
    assert_eq!(part.current_patch, 16, "017 is selected");
    assert_eq!(part.slots.iter().find(|(n, _)| *n == 16).map(|(_, b)| *b), Some(slot), "slot 017 is back");
    assert!(part.edited, "the edit buffer is marked edited");
    assert!(part.edit_buffer == work.edit_buffer, "the edit buffer is back");
    assert!(part.samples.iter().any(|w| w.number == number), "sample {number} is in sample RAM: {:?}", part.samples);
    eprintln!("sample RAM: {:?}", part.samples.iter().map(|w| (w.number, &w.name)).collect::<Vec<_>>());
    let gap_now = part.samples.iter().find(|w| w.name == "Gap Tone").map(|w| w.number).expect("the gap sample is in sample RAM");
    eprintln!("the gap sample, saved as {gap}, is now {gap_now}");
    assert_eq!(gap_now, number + 1, "the OS gave the gap sample the next free number");
    let kick_now = part.samples.iter().find(|w| w.name == "808 Kick").map(|w| w.number).expect("808 Kick keeps its name");
    let snare_now = part.samples.iter().find(|w| w.name == "Hit_Snare").map(|w| w.number).expect("Hit:Snare comes back as Hit_Snare");

    // The next refresh writes the copy from the machine: every sample's file is in it, under the
    // number and name the OS gave it.
    puller.without_drop_outs("the refresh after the rebuild", || s.hub.run_refresh(Instant::now()));
    let after = saved_copy(&s);
    assert!(!after.pinned, "the copy follows the machine again");
    eprintln!("copy after the rebuild: {:?}", after.samples.iter().map(|f| (f.number, &f.os_name, &f.file_name)).collect::<Vec<_>>());
    let files: Vec<(u16, &str, bool)> = after
        .samples
        .iter()
        .map(|f| {
            let original = if f.number == number { Some(&wav) } else { extra.iter().find(|e| e.2 == f.file_name).map(|e| &e.3) };
            (f.number, f.os_name.as_str(), original == Some(&f.bytes))
        })
        .collect();
    assert_eq!(
        files,
        [(number, "Rebuild Tone", true), (gap_now, "Gap Tone", true), (kick_now, "808 Kick", true), (snare_now, "Hit_Snare", true)],
        "the copy holds every file"
    );

    // A note sounds: patch 017, edited, plays the sample.
    let _ = puller.peak();
    assert!(s.hub.send_midi_raw(vec![0x90, 60, 100]));
    std::thread::sleep(Duration::from_secs(1));
    assert!(s.hub.send_midi_raw(vec![0x80, 60, 0]));
    let peak = puller.peak();
    eprintln!("peak while the note played: {peak}");
    assert!(peak > 0.01, "the note is silent: {peak}");

    // The sample's audio: the PCM the OS holds is the file's.
    assert!(s.hub.run_flow(FlowRequest::ExportPatch { source: PatchSource::Slot(16), name: None, save_first: true }));
    let exported = hub_flow(&s, Duration::from_mins(3));
    let Ok(vxt_engine::flow::FlowReply::Exported { export, .. }) = exported else { panic!("could not export slot 017: {exported:?}") };
    let file = export
        .files
        .iter()
        .find(|f| f.path.strip_prefix("Wave/").is_some_and(|n| n.starts_with(&format!("{number:03} "))))
        .expect("the sample is in the export");
    let back = vxt_engine::wavefile::decode(&file.bytes).expect("a WAV");
    let original = vxt_engine::wavefile::decode(&wav).expect("the test WAV");
    eprintln!("exported {}: {} frames, {} channels, {} Hz", file.path, back.frames(), back.channels, back.rate);
    assert_eq!((back.rate, back.channels), (original.rate, original.channels));
    assert!(back.samples.len() >= original.samples.len(), "{} < {}", back.samples.len(), original.samples.len());
    assert!(back.samples[..original.samples.len()] == original.samples[..], "the sample's PCM came back");

    drop(puller);
    s.hub.stop();
    std::fs::remove_dir_all(&dir).ok();
}

/// The disk info is wanted only while the SOUNDS rows are on screen: drawn outside the clip, an info
/// from another engine is kept (no request was considered); drawn in view, it is dropped.
#[test]
fn the_disk_info_is_wanted_only_while_the_rows_show() {
    let mut s = state();
    let snap = s.hub.snapshot();
    let draw = |s: &mut State, visible: bool| {
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::skin::fonts());
        ctx.run_ui(egui::RawInput::default(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                if !visible {
                    ui.set_clip_rect(egui::Rect::NOTHING);
                }
                rows(ui, s, &snap);
            });
        }).drop_without_applying_deltas();
    };
    s.sounds.info = Some(DiskInfo { free_bytes: 1, cluster_bytes: 2048, user_waves: Vec::new(), links: Vec::new(), current: None, sample_free: None });
    s.sounds.info_generation = s.hub.generation().wrapping_add(1);
    draw(&mut s, false);
    assert!(s.sounds.info.is_some(), "scrolled out of view, SOUNDS asks for nothing");
    draw(&mut s, true);
    assert!(s.sounds.info.is_none(), "in view, the stale info is dropped for a new request");
}
