//! The PC card and the factory reset against the real V-Synth XT OS 2.02, through the engine's
//! handle as the plugin uses it.
//!
//! Needs the user's OS package, which is not in the repository, so the test is ignored and reads
//! its paths from the environment:
//! - `VSYNTH_XT_ZIP`: the V-Synth XT OS package;
//! - `VSYNTH_XT_CACHE`: the boot-snapshot cache (booted once into it when empty);
//! - `VXT_E2E_OUT`: where the card files and the report go (in `card/`).
//!
//! The audio it plays is synthetic (sine WAVs made here).
//!
//! Run with `cargo test --release -p vxt-engine --test card_e2e -- --ignored --nocapture`.

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::too_many_lines,
    clippy::many_single_char_names,
    clippy::similar_names,
    reason = "a scripted session: sizes and timings printed, synthetic audio"
)]

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use vxt_engine::disk::{AudioFile, Backing, DiskInfo, DiskReply, DiskRequest, DiskTarget};
use vxt_engine::flow::{FlowReply, FlowRequest, FlowResult};
use vxt_engine::{
    CardFileError, CardFileReply, CardFileResult, Config, Engine, EngineHandle, Status,
};

const MIB: u64 = 1 << 20;
const PROJECT: &str = "VXT Test";

struct Env {
    zip: PathBuf,
    cache: PathBuf,
    out: PathBuf,
}

fn env() -> Option<Env> {
    let get = |k| std::env::var_os(k).map(PathBuf::from);
    let out = get("VXT_E2E_OUT")?.join("card");
    let _ = std::fs::remove_dir_all(&out);
    std::fs::create_dir_all(&out).ok()?;
    Some(Env { zip: get("VSYNTH_XT_ZIP")?, cache: get("VSYNTH_XT_CACHE")?, out })
}

/// The report, written out after every line so a failure leaves it behind.
struct Report {
    text: String,
    path: PathBuf,
}

impl Report {
    fn line(&mut self, s: impl AsRef<str>) {
        eprintln!("{}", s.as_ref());
        let _ = writeln!(self.text, "{}", s.as_ref());
        let _ = std::fs::write(&self.path, &self.text);
    }
}

/// An engine with a thread pulling its audio at the real-time rate, as a host does.
struct Running {
    engine: Option<EngineHandle>,
    stop: Arc<AtomicBool>,
    puller: Option<JoinHandle<()>>,
}

impl Running {
    fn start(config: Config) -> Self {
        let engine = Engine::start(config).expect("spawn engine");
        let status = engine.wait_ready(Duration::from_hours(1));
        assert!(matches!(status, Status::Ready { .. }), "engine not ready: {status:?}");
        engine.set_state_publishing(true);
        Self::pull(engine)
    }

    fn pull(mut engine: EngineHandle) -> Self {
        let mut audio = engine.take_audio().expect("audio port");
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let puller = std::thread::spawn(move || {
            let start = Instant::now();
            let mut block = [[0.0f32; 2]; 512];
            let mut pulled = 0u64;
            while !flag.load(Ordering::Relaxed) {
                let _ = audio.pop_frames(&mut block);
                pulled += block.len() as u64;
                let due = Duration::from_secs_f64(pulled as f64 / 44_100.0);
                if let Some(wait) = due.checked_sub(start.elapsed()) {
                    std::thread::sleep(wait);
                }
            }
        });
        Self { engine: Some(engine), stop, puller: Some(puller) }
    }

    fn e(&self) -> &EngineHandle {
        self.engine.as_ref().expect("engine")
    }

    /// Stop pulling and hand the engine back (for `reset`).
    fn into_engine(mut self) -> EngineHandle {
        self.halt();
        self.engine.take().expect("engine")
    }

    fn halt(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(p) = self.puller.take() {
            let _ = p.join();
        }
    }

    fn card_result(&self) -> CardFileResult {
        wait_for(Duration::from_secs(30), "a card result", || self.e().take_card_result())
    }

    fn flow(&self, target: Option<DiskTarget>, request: FlowRequest) -> FlowResult {
        let sent = match target {
            Some(t) => self.e().run_flow_on(t, request),
            None => self.e().run_flow(request),
        };
        assert!(sent);
        wait_for(Duration::from_mins(5), "a flow result", || self.e().take_flow_result())
    }

    fn info(&self, target: DiskTarget) -> DiskInfo {
        assert!(self.e().run_disk_on(target, DiskRequest::Info));
        match wait_for(Duration::from_mins(1), "disk info", || self.e().take_disk_result()) {
            Ok(DiskReply::Info(info)) => info,
            other => panic!("disk info: {other:?}"),
        }
    }

    fn catalog_waves(&self) -> usize {
        // The catalog lists the preset waves and the samples in RAM, read once at the engine's start.
        wait_for(Duration::from_secs(30), "the synth catalog", || self.e().synth_catalog()).waves.len()
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.halt();
    }
}

fn wait_for<T>(timeout: Duration, what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A mono 16-bit 44.1 kHz WAV of `seconds` of a sine at `hz`.
fn sine_wav(hz: f64, seconds: f64) -> Vec<u8> {
    let n = (44_100.0 * seconds) as usize;
    let data: Vec<u8> = (0..n)
        .flat_map(|i| (((i as f64 * hz * std::f64::consts::TAU / 44_100.0).sin() * 12_000.0) as i16).to_le_bytes())
        .collect();
    let mut f = Vec::with_capacity(44 + data.len());
    f.extend_from_slice(b"RIFF");
    f.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
    f.extend_from_slice(b"WAVEfmt ");
    f.extend_from_slice(&16u32.to_le_bytes());
    f.extend_from_slice(&1u16.to_le_bytes());
    f.extend_from_slice(&1u16.to_le_bytes());
    f.extend_from_slice(&44_100u32.to_le_bytes());
    f.extend_from_slice(&88_200u32.to_le_bytes());
    f.extend_from_slice(&2u16.to_le_bytes());
    f.extend_from_slice(&16u16.to_le_bytes());
    f.extend_from_slice(b"data");
    f.extend_from_slice(&(data.len() as u32).to_le_bytes());
    f.extend_from_slice(&data);
    f
}

/// The names in `dir` of the card image file at `path` (read without the engine).
fn card_names(path: &Path, dir: &str) -> Vec<String> {
    let mut image = std::fs::read(path).expect("card file");
    let vol = fat16::Volume::open(&mut image).expect("the card file is a FAT16 volume");
    let mut names: Vec<String> = vol.list(dir).map(|l| l.into_iter().map(|e| e.name).collect()).unwrap_or_default();
    names.sort();
    names
}

#[test]
#[ignore = "needs the V-Synth XT OS package; see the module docs"]
fn the_card_and_the_reset_on_the_real_os() {
    let Some(env) = env() else {
        eprintln!("skipped: set VSYNTH_XT_ZIP, VSYNTH_XT_CACHE and VXT_E2E_OUT");
        return;
    };
    let mut r = Report { text: String::new(), path: env.out.join("report.txt") };
    let card = env.out.join("vxt-card.img");
    let project_dir = format!("{PROJECT}.prj");
    let config = || Config::new(&env.zip, &env.cache);

    // 1. A fresh engine, its internal disk and first patch, as the factory has them.
    let t = Instant::now();
    let a = Running::start(config());
    let fresh_info = a.info(DiskTarget::internal());
    let fresh_patch = a.e().synth_state(0).map(|s| (s.patch_num, s.patch_name)).expect("synth state");
    let fresh_ram_waves = a.catalog_waves();
    r.line(format!(
        "fresh: ready in {:.1} s; internal {} user waves, {} links, {} free; patch {:?}; current {:?}; {} waves in the catalog",
        t.elapsed().as_secs_f64(),
        fresh_info.user_waves.len(),
        fresh_info.links.len(),
        fresh_info.free_bytes,
        fresh_patch,
        fresh_info.current,
        fresh_ram_waves
    ));
    assert_eq!(fresh_info.current, Some(DiskTarget::internal()));

    // 2. A new 256 MB card.
    let t = Instant::now();
    assert!(a.e().create_card(&card, 256 * MIB));
    let created = a.card_result();
    let status = a.e().card_status();
    r.line(format!("create: {created:?} in {:.2} s; status {status:?}", t.elapsed().as_secs_f64()));
    assert_eq!(created, Ok(CardFileReply::Created { path: card.clone(), size_bytes: 256 * MIB }));
    assert_eq!(std::fs::metadata(&card).unwrap().len(), 256 * MIB);
    assert!(status.free_bytes.is_some_and(|f| f > 250 * MIB));

    // 3. Save Project onto the card under a new name.
    let target = DiskTarget::card(PROJECT);
    let t = Instant::now();
    let saved = a.flow(Some(target.clone()), FlowRequest::SaveProject);
    r.line(format!("save project to card: {saved:?} in {:.1} s", t.elapsed().as_secs_f64()));
    assert_eq!(saved, Ok(FlowReply::Saved { written: None }));
    let info = a.info(target.clone());
    r.line(format!("card project: current {:?}, {} free", info.current, info.free_bytes));
    assert_eq!(info.current, Some(target.clone()));

    // 4. Load Project from the card, then load two samples (into the current project: the card's).
    let t = Instant::now();
    let loaded = a.flow(Some(target.clone()), FlowRequest::LoadProject { files: Vec::new(), discard_unsaved: true });
    r.line(format!("load project from card: {:?} in {:.1} s", loaded.as_ref().map(|_| "ok"), t.elapsed().as_secs_f64()));
    assert!(matches!(loaded, Ok(FlowReply::ProjectLoaded(_))), "{loaded:?}");
    let wavs = vec![
        AudioFile { name: "Card Sine A.wav".into(), bytes: sine_wav(440.0, 0.5) },
        AudioFile { name: "Card Sine B.wav".into(), bytes: sine_wav(660.0, 0.5) },
    ];
    let t = Instant::now();
    let imported = a.flow(None, FlowRequest::ImportSamples(wavs));
    r.line(format!("import 2 WAVs into the current project: {imported:?} in {:.1} s", t.elapsed().as_secs_f64()));
    let Ok(FlowReply::Imported(waves)) = imported else { panic!("import failed: {imported:?}") };
    assert_eq!(waves.len(), 2);
    // The import leaves them in sample RAM, unsaved (its staged files are removed again); Save
    // Project on the current project (the card's) writes them into its WAVE folder.
    let t = Instant::now();
    let saved = a.flow(None, FlowRequest::SaveProject);
    r.line(format!("save the current project: {saved:?} in {:.1} s", t.elapsed().as_secs_f64()));
    assert_eq!(saved, Ok(FlowReply::Saved { written: None }));
    // Written back within the write-back period.
    std::thread::sleep(Duration::from_millis(600));
    let on_card = card_names(&card, &format!("{project_dir}/WAVE"));
    r.line(format!("card file {project_dir}/WAVE after write-back: {} files, new: {:?}", on_card.len(), on_card.iter().filter(|n| n.contains("Card Sine")).collect::<Vec<_>>()));
    assert_eq!(on_card.iter().filter(|n| n.contains("Card Sine")).count(), 2);

    // 5. Export the card project, and change user patch 1 (to see the reset undo it).
    let exported = a.flow(Some(target.clone()), FlowRequest::ExportProject { save_first: false });
    let Ok(FlowReply::Exported { export, .. }) = exported else { panic!("export failed: {exported:?}") };
    let patches: Vec<_> = export.files.iter().filter(|f| f.path.starts_with("Patch/")).collect();
    let waves_out = export.files.iter().filter(|f| f.path.starts_with("Wave/") && f.path.contains("Card Sine")).count();
    r.line(format!("export of the card project: {} files, {} patches, {waves_out} of the new waves", export.files.len(), patches.len()));
    assert_eq!(waves_out, 2);
    let second = patches.iter().find(|f| f.path.starts_with("Patch/002 ")).expect("patch 002 in the export");
    let name = second.path.trim_start_matches("Patch/");
    let mut patch = vxt_engine::p00::parse(name, &second.bytes).expect("a .p00 file");
    patch.slot = fresh_patch.0;
    assert!(a.e().load_patches(vec![patch]));
    let changed = wait_for(Duration::from_secs(10), "the changed patch", || {
        a.e().synth_state(0).map(|s| s.patch_name).filter(|n| *n != fresh_patch.1)
    });
    r.line(format!("patch {} now {changed:?}", fresh_patch.0 + 1));

    // 6. Save the engine's state (flushes the card), eject, read the file back.
    let t = Instant::now();
    let delta = a.e().request_state(Duration::from_secs(30)).expect("state");
    r.line(format!("state saved: {} bytes in {:.2} s", delta.len(), t.elapsed().as_secs_f64()));
    let t = Instant::now();
    assert!(a.e().eject_card());
    let ejected = a.card_result();
    r.line(format!("eject: {ejected:?} in {:.2} s; status {:?}", t.elapsed().as_secs_f64(), a.e().card_status()));
    assert_eq!(ejected, Ok(CardFileReply::Ejected { path: card.clone() }));
    let root = card_names(&card, "");
    let waves_on_card = card_names(&card, &format!("{project_dir}/WAVE"));
    r.line(format!("card file after eject: root {root:?}; WAVE has {} files", waves_on_card.len()));
    assert!(root.iter().any(|n| n == &project_dir));
    assert_eq!(waves_on_card.iter().filter(|n| n.contains("Card Sine")).count(), 2);
    drop(a);

    // 7. A new engine from the saved state, with the card file there: re-inserted, the OS sees it.
    let t = Instant::now();
    let b = Running::start(Config { restore: Some(delta.clone()), pc_card: Some(card.clone()), ..config() });
    let reinserted = b.card_result();
    r.line(format!("restore with the card: {reinserted:?} after {:.1} s; status {:?}", t.elapsed().as_secs_f64(), b.e().card_status()));
    assert!(matches!(reinserted, Ok(CardFileReply::Inserted { .. })), "{reinserted:?}");
    let info = b.info(target.clone());
    r.line(format!("restored: current {:?}, card project waves {:?}", info.current, info.user_waves.iter().map(|w| &w.name).collect::<Vec<_>>()));
    assert_eq!(info.current, Some(target.clone()));
    let restored_ram_waves = b.catalog_waves();
    let reload = b.flow(Some(target.clone()), FlowRequest::LoadProject { files: Vec::new(), discard_unsaved: true });
    r.line(format!("restored: Load Project from card {:?}; {restored_ram_waves} waves in the catalog", reload.as_ref().map(|_| "ok")));
    assert!(matches!(reload, Ok(FlowReply::ProjectLoaded(_))), "{reload:?}");

    // 8. A second engine on the same file: refused, its slot stays empty.
    let c = Running::start(config());
    assert!(c.e().insert_card(&card));
    let in_use = c.card_result();
    r.line(format!("second instance: {}", in_use.as_ref().map_or_else(ToString::to_string, |o| format!("{o:?}"))));
    assert_eq!(in_use, Err(CardFileError::InUse(card.clone())));
    assert!(c.e().card_status().path.is_none());
    drop(c);

    // 9. Reset: factory state, the card stays (read again).
    let t = Instant::now();
    let reset = b.into_engine().reset().expect("reset");
    let status = reset.wait_ready(Duration::from_hours(1));
    assert!(matches!(status, Status::Ready { .. }), "{status:?}");
    let reset = Running::pull(reset);
    reset.e().set_state_publishing(true);
    let back = reset.card_result();
    let reset_info = reset.info(DiskTarget::internal());
    let reset_patch = reset.e().synth_state(0).map(|s| (s.patch_num, s.patch_name)).expect("synth state");
    let reset_ram_waves = reset.catalog_waves();
    r.line(format!(
        "reset in {:.1} s: card {back:?}; patch {reset_patch:?}; internal {} user waves, {} links, {} free; current {:?}; {reset_ram_waves} waves in the catalog (fresh {fresh_ram_waves}, before reset {restored_ram_waves})",
        t.elapsed().as_secs_f64(),
        reset_info.user_waves.len(),
        reset_info.links.len(),
        reset_info.free_bytes,
        reset_info.current,
    ));
    assert!(matches!(back, Ok(CardFileReply::Inserted { .. })), "{back:?}");
    assert_eq!(reset_patch, fresh_patch);
    assert_eq!((reset_info.user_waves.clone(), reset_info.links.clone(), reset_info.free_bytes), (fresh_info.user_waves.clone(), fresh_info.links.clone(), fresh_info.free_bytes));
    assert_eq!(reset_info.current, Some(DiskTarget::internal()));
    assert_eq!(reset_ram_waves, fresh_ram_waves);
    let reset_delta = reset.e().request_state(Duration::from_secs(30)).expect("state");
    // The samples in RAM made most of the saved state; the reset's state is a fresh boot's.
    r.line(format!("state saved after the reset: {} bytes (before: {})", reset_delta.len(), delta.len()));
    assert!(reset_delta.len() * 100 < delta.len());
    drop(reset);

    // 10. The card file moved away: the saved state restores with an empty slot and a clear error.
    let moved = env.out.join("vxt-card-moved.img");
    std::fs::rename(&card, &moved).expect("move the card file");
    let d = Running::start(Config { restore: Some(delta), pc_card: Some(card.clone()), ..config() });
    let missing = d.card_result();
    let status = d.e().card_status();
    r.line(format!("card file moved: {}; status {status:?}", missing.as_ref().map_or_else(ToString::to_string, |o| format!("{o:?}"))));
    assert_eq!(missing, Err(CardFileError::NotFound(card.clone())));
    assert!(status.path.is_none() && status.last_error.is_some_and(|e| e.contains("not found")));
    drop(d);
    std::fs::rename(&moved, &card).expect("move it back");

    // 11. A full card: the import is refused cleanly and the card file does not change.
    let small = env.out.join("vxt-card-small.img");
    let e = Running::start(config());
    assert!(e.e().create_card(&small, 8 * MIB));
    assert!(e.card_result().is_ok());
    let full = DiskTarget::card("Full Card");
    let saved = e.flow(Some(full.clone()), FlowRequest::SaveProject);
    assert_eq!(saved, Ok(FlowReply::Saved { written: None }), "{saved:?}");
    let free = e.info(full.clone()).free_bytes;
    // Flushed by the state save: the file as the card is now.
    let _ = e.e().request_state(Duration::from_secs(30)).expect("state");
    let before = std::fs::read(&small).expect("small card");
    let big = AudioFile { name: "Too Big.wav".into(), bytes: sine_wav(220.0, (free as f64 + MIB as f64) / 88_200.0) };
    let refused = e.flow(None, FlowRequest::ImportSamples(vec![big]));
    let _ = e.e().request_state(Duration::from_secs(30)).expect("state");
    let after = std::fs::read(&small).expect("small card");
    r.line(format!(
        "card full ({free} free): {}; card file unchanged: {}",
        refused.as_ref().map_or_else(ToString::to_string, |o| format!("{o:?}")),
        before == after
    ));
    assert!(matches!(refused, Err(vxt_engine::disk::DiskError::NoSpace { .. })), "{refused:?}");
    assert!(before == after, "the card file changed");
    assert_eq!(full.backing, Backing::Card);
    drop(e);
    r.line("all card checks passed");
}
