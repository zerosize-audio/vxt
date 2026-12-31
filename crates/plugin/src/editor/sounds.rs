//! The SOUNDS tab's sample, preset, project, PC card, memory and reset rows.
//!
//! Every engine request is sent and its result polled once per frame ([`poll`]); file dialogs use
//! the page's asynchronous [`open_dialog`]. One operation runs at a time: while it (or its dialog)
//! runs, a progress line stands under its row and the other buttons of the tab are disabled. Its
//! outcome stays under the row until the next action.
//!
//! The flows drive the synth's own Disk screens (see `vxt_engine::flow`), on the project the OS has
//! open: the internal one, or a project on the PC card.
//!
//! Samples the OS lists with no file in the work copy are read back from the internal disk by the
//! hub's refresher when the OS saved them there, editor open or not; the rest are named under
//! SAMPLES as `not in the saved copy` (see `work_copy::ReadBack`).

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use nih_plug_egui::egui::{self, Align2, Sense, Vec2};
use vxt_engine::disk::{AudioFile, Backing, DiskInfo, DiskReply, DiskResult, DiskTarget, PatchSource, ProjectFile};
use vxt_engine::flow::{FlowReply, FlowRequest, FlowResult, ImportedWave, ProjectLoad};
use vxt_engine::p00::{PatchFile, PatchLoadResult};
use vxt_engine::pc_card::{DEFAULT_CARD_BYTES, MAX_CARD_BYTES, MIN_CARD_BYTES};
use vxt_engine::{CardFileReply, CardFileResult, CardMode, CardStatus, Status};

use super::{DOT_ERROR, LABEL_WIDTH, PickManyFuture, State, divider, open_dialog, prose, read_p00_body, segment};
use zerosize_ui::metrics::{SPACE_1, SPACE_2, SPACE_3};
use zerosize_ui::{Button, Label, NumberField, Readout, Type, settings_row};
use crate::hub::Snapshot;
use crate::native_ui::{kit, theme};
use crate::work_copy::{MAX_SAMPLE_FILE, SentFiles, keep_imported, keep_project};

/// The sizes NEW CARD… offers, and their captions. The second is the default.
const CARD_SIZES: [(u64, &str); 5] =
    [(128 << 20, "128 MB"), (256 << 20, "256 MB"), (512 << 20, "512 MB"), (1 << 30, "1 GB"), (2 << 30, "2 GB")];
const DEFAULT_CARD_SIZE: usize = 1;
/// The disk info is asked for again after this long while the SOUNDS rows are on screen.
const INFO_EVERY: Duration = Duration::from_secs(10);
/// An info request with no answer after this long is given up (the next one is sent).
const INFO_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a lone `.p00` load waits for the engine.
const PATCH_TIMEOUT: Duration = Duration::from_secs(15);
/// Bytes of 16-bit mono audio a second at 44.1 kHz, as the OS counts its sample memory.
const MONO_BYTES_PER_SECOND: f64 = 88_200.0;
/// A project folder's subfolders, as the OS writes them.
const PATCH_DIR: &str = "Patch";
const WAVE_DIR: &str = "Wave";
/// Shown after the name of a sample the work copy has no file for.
const NOT_SAVED: &str = "not in the saved copy";
/// Flagged samples named under SAMPLES; the rest are counted.
const FLAGS_SHOWN: usize = 6;

/// The row an operation belongs to: its progress line and its outcome show under it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Place {
    Samples,
    Preset,
    Project,
    Card,
    Reset,
}

/// A file dialog of the tab. Only one is open at a time.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Dialog {
    LoadSamples,
    SavePreset,
    /// A single `.p00` file for SAVE PRESET… to write.
    SavePatchFile,
    LoadPreset { slot: u16 },
    /// A preset folder (`.prj`, or its `Patch` folder) for LOAD PRESET… to load into `slot`.
    LoadPresetFolder { slot: u16 },
    SaveProject,
    LoadProject,
    NewCard { size_bytes: u64 },
    ChooseCard,
}

impl Dialog {
    const fn place(&self) -> Place {
        match self {
            Self::LoadSamples => Place::Samples,
            Self::SavePreset | Self::SavePatchFile | Self::LoadPreset { .. } | Self::LoadPresetFolder { .. } => Place::Preset,
            Self::SaveProject | Self::LoadProject => Place::Project,
            Self::NewCard { .. } | Self::ChooseCard => Place::Card,
        }
    }
}

/// A card operation, and what it waits for.
#[derive(Clone, Debug, PartialEq, Eq)]
enum CardJob {
    New,
    Choose,
    Eject,
}

/// An operation waiting for the engine.
#[derive(Debug)]
enum Job {
    /// Import Files of this many files; `sent` keeps them for the work copy.
    Import { files: usize, sent: SentFiles },
    /// Save Project after an import.
    SaveToDisk,
    /// A patch exported, to be written to the new folder `dir`.
    SavePreset { dir: PathBuf },
    /// A patch's `.p00` bytes read, to be written to the file `path`.
    SavePatchFile { path: PathBuf },
    /// A preset folder's samples and patch; `sent` keeps its audio files for the work copy.
    LoadPreset { sent: SentFiles },
    /// A `.p00` with no samples, through the `.p00` loader, into this slot (1-based).
    LoadPatch { slot: u16, since: Instant },
    SaveProject { dir: PathBuf },
    /// A project folder; `sent` keeps its audio files for the work copy.
    LoadProject { name: String, sent: SentFiles },
    /// Card operations: the results still to come, and the first error among them.
    Card { job: CardJob, results_left: u8, first_error: Option<String> },
    /// File work on a helper thread (reading samples or a folder, writing an export).
    Io { io: Io, handle: JoinHandle<IoDone> },
}

/// File work done on a helper thread, so a project's worth of reading or writing never holds up
/// a frame, and what follows it.
#[derive(Debug)]
enum Io {
    /// The audio files of LOAD SAMPLES…, `files` of them.
    ReadSamples { files: usize },
    /// The folder of the preset LOAD PRESET… loads into `slot` (1-based); `body` is its patch,
    /// loaded alone when the folder has no samples.
    ReadPreset { slot: u16, body: Vec<u8> },
    /// The folder LOAD PROJECT… loads.
    ReadProject { name: String },
    /// An export being written into its new folder `name`; `text` is the note once it is.
    Write { place: Place, name: String, text: String },
}

/// What a helper thread's file work gave.
#[derive(Debug)]
enum IoDone {
    Samples(Result<Vec<AudioFile>, String>),
    Preset(Result<Option<Vec<ProjectFile>>, String>),
    Project(Result<Vec<ProjectFile>, String>),
    Written(Result<(), String>),
}

impl Job {
    fn place(&self) -> Place {
        match self {
            Self::Import { .. } | Self::SaveToDisk => Place::Samples,
            Self::SavePreset { .. } | Self::SavePatchFile { .. } | Self::LoadPreset { .. } | Self::LoadPatch { .. } => Place::Preset,
            Self::SaveProject { .. } | Self::LoadProject { .. } => Place::Project,
            Self::Card { .. } => Place::Card,
            Self::Io { io, .. } => match io {
                Io::ReadSamples { .. } => Place::Samples,
                Io::ReadPreset { .. } => Place::Preset,
                Io::ReadProject { .. } => Place::Project,
                Io::Write { place, .. } => *place,
            },
        }
    }

    /// The progress line.
    fn progress(&self) -> String {
        const LOCKED: &str = "the synth's panel is locked until it finishes";
        match self {
            Self::Import { files, .. } => format!("Importing {}\u{2026} {LOCKED}", plural(*files, "file", "files")),
            Self::SaveToDisk => format!("Saving the project on the synth\u{2026} {LOCKED}"),
            Self::SavePreset { .. } => format!("Saving the preset\u{2026} {LOCKED}"),
            Self::SavePatchFile { .. } => "Saving the preset\u{2026}".to_owned(),
            Self::LoadPreset { .. } => format!("Loading the preset\u{2026} {LOCKED}"),
            Self::LoadPatch { .. } => "Loading the patch\u{2026}".to_owned(),
            Self::SaveProject { .. } => format!("Saving the project\u{2026} {LOCKED}"),
            Self::LoadProject { .. } => format!("Loading the project\u{2026} {LOCKED}"),
            Self::Card { job: CardJob::New, .. } => "Creating the card\u{2026}".to_owned(),
            Self::Card { job: CardJob::Choose, .. } => "Inserting the card\u{2026}".to_owned(),
            Self::Card { job: CardJob::Eject, .. } => "Ejecting the card\u{2026}".to_owned(),
            Self::Io { io: Io::ReadSamples { files }, .. } => format!("Reading {}\u{2026}", plural(*files, "file", "files")),
            Self::Io { io: Io::ReadPreset { .. }, .. } => "Reading the preset's folder\u{2026}".to_owned(),
            Self::Io { io: Io::ReadProject { name }, .. } => format!("Reading {name}\u{2026}"),
            Self::Io { io: Io::Write { name, .. }, .. } => format!("Writing {name}\u{2026}"),
        }
    }
}

/// The running operation and the engine it was sent to: a new engine (package change, reset) has
/// no result for it.
#[derive(Debug)]
struct Running {
    job: Job,
    generation: u64,
}

/// An outcome, under the row of the operation that gave it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Note {
    place: Place,
    text: String,
    error: bool,
}

/// A disk request sent to the engine and waiting for its answer. The engine answers the tab's
/// disk requests one each, in order (the hub keeps its own apart), so the answers are paired with
/// these in order.
#[derive(Debug)]
enum DiskAsk {
    Info,
}

/// An action that waits for CONFIRM.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Confirm {
    LoadProject(PathBuf),
    Reset,
}

/// The SOUNDS tab's state, kept with the editor's.
pub(super) struct Sounds {
    /// The open file dialog and what it is for.
    dialog: Arc<Mutex<Option<(Dialog, PickManyFuture)>>>,
    running: Option<Running>,
    note: Option<Note>,
    /// SAVE TO DISK is offered after an import.
    offer_save: bool,
    confirm: Option<Confirm>,
    /// The size picked while NEW CARD… is open (an index into [`CARD_SIZES`]).
    new_card: Option<usize>,
    /// The PRESET slot field (1-based), once the user has set it.
    slot: Option<u16>,
    /// The menus SAVE PRESET… and LOAD PRESET… open, each with its button's rectangle while it is
    /// open; at most one is.
    save_menu: Option<egui::Rect>,
    load_menu: Option<egui::Rect>,
    /// The last disk info, when it came, the engine it came from, and a request in flight.
    info: Option<DiskInfo>,
    info_at: Option<Instant>,
    info_generation: u64,
    info_asked: Option<Instant>,
    /// The disk requests waiting for their answers, oldest first, each with the generation of the
    /// engine it went to (as the hub reports it at the send, not as the tab last saw it).
    disk_waiting: VecDeque<(DiskAsk, u64)>,
}

impl Default for Sounds {
    fn default() -> Self {
        Self {
            dialog: Arc::new(Mutex::new(None)),
            running: None,
            note: None,
            offer_save: false,
            confirm: None,
            new_card: None,
            slot: None,
            save_menu: None,
            load_menu: None,
            info: None,
            info_at: None,
            info_generation: 0,
            info_asked: None,
            disk_waiting: VecDeque::new(),
        }
    }
}

impl Drop for Sounds {
    /// File work still running is waited for, so no thread of the plugin outlives it.
    fn drop(&mut self) {
        if let Some(Running { job: Job::Io { handle, .. }, .. }) = self.running.take() {
            let _ = handle.join();
        }
    }
}

impl Sounds {
    fn lock_dialog(&self) -> std::sync::MutexGuard<'_, Option<(Dialog, PickManyFuture)>> {
        self.dialog.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The row whose dialog is open, if one is.
    fn dialog_place(&self) -> Option<Place> {
        self.lock_dialog().as_ref().map(|(dialog, _)| dialog.place())
    }

    /// Close the SAVE PRESET… and LOAD PRESET… menus (SETUP, which holds them, has closed).
    pub(crate) fn close_menus(&mut self) {
        self.save_menu = None;
        self.load_menu = None;
    }

    /// Start an action: the last outcome, the offer and any confirm go.
    fn begin(&mut self) {
        self.note = None;
        self.offer_save = false;
        self.confirm = None;
        self.new_card = None;
    }

    fn set_note(&mut self, place: Place, text: impl Into<String>, error: bool) {
        self.note = Some(Note { place, text: text.into(), error });
    }

    /// Open `dialog`, made by `make`.
    fn open(&mut self, dialog: Dialog, make: impl FnOnce() -> PickManyFuture + Send + 'static) {
        self.begin();
        open_dialog(&self.dialog, move || (dialog, make()));
    }
}

// ---------------------------------------------------------------------------------------------
// Polling, once per frame
// ---------------------------------------------------------------------------------------------

/// Poll the open dialog and the running operation. Runs every frame, whichever tab shows.
pub(super) fn poll(ctx: &egui::Context, state: &mut State) {
    poll_dialog(ctx, state);
    poll_running(ctx, state);
    poll_disk(state);
}

fn poll_dialog(ctx: &egui::Context, state: &mut State) {
    let mut slot = state.sounds.lock_dialog();
    let Some((_, future)) = slot.as_mut() else {
        return;
    };
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    match future.as_mut().poll(&mut cx) {
        std::task::Poll::Ready(picked) => {
            let (dialog, _) = slot.take().expect("the slot held the dialog just polled");
            drop(slot);
            if let Some(paths) = picked.filter(|files| !files.is_empty()) {
                let paths: Vec<PathBuf> = paths.iter().map(|h| h.path().to_path_buf()).collect();
                picked_files(state, &dialog, &paths);
            }
        }
        std::task::Poll::Pending => {
            drop(slot);
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }
}

fn poll_running(ctx: &egui::Context, state: &mut State) {
    let Some(running) = state.sounds.running.as_ref() else {
        // A card result with nothing waiting (a card re-inserted with a restored project): its
        // error is worth showing.
        if let Some(Err(e)) = state.hub.take_pc_card_result() {
            state.sounds.set_note(Place::Card, capitalise(&e.to_string()), true);
        }
        return;
    };
    if let Job::Io { handle, .. } = &running.job {
        if handle.is_finished()
            && let Some(Running { job: Job::Io { io, handle }, .. }) = state.sounds.running.take()
        {
            let done = handle.join().unwrap_or_else(|_| IoDone::Written(Err("The file work stopped unexpectedly.".to_owned())));
            io_done(state, io, done);
        }
        ctx.request_repaint_after(Duration::from_millis(50));
        return;
    }
    let place = running.job.place();
    if running.generation != state.hub.generation() {
        state.sounds.running = None;
        state.sounds.set_note(place, "The synth restarted before this finished. Nothing more will happen.", true);
        return;
    }
    ctx.request_repaint_after(Duration::from_millis(100));
    match &running.job {
        Job::Card { .. } => {
            if let Some(result) = state.hub.take_pc_card_result() {
                card_result(state, &result);
            }
        }
        Job::LoadPatch { slot, since } => {
            let (slot, since) = (*slot, *since);
            if let Some(result) = state.hub.take_patch_load() {
                state.sounds.running = None;
                let (text, error) = patch_note(slot, result);
                state.sounds.set_note(Place::Preset, text, error);
            } else if since.elapsed() >= PATCH_TIMEOUT {
                state.sounds.running = None;
                state.sounds.set_note(Place::Preset, "The synth did not answer.", true);
            }
        }
        _ => {
            if let Some(result) = state.hub.take_flow_result() {
                let Some(Running { job, .. }) = state.sounds.running.take() else { return };
                flow_result(state, job, result);
                // The disk and the samples changed: read them again.
                state.sounds.info_at = None;
            }
        }
    }
}

/// Take the answers to the disk requests sent, in order. Those of an engine that was replaced are
/// gone with it.
fn poll_disk(state: &mut State) {
    let generation = state.hub.generation();
    let tab = &mut state.sounds;
    // Only the asks of a replaced engine go: the hub dropped their answers with it. An ask sent
    // to the engine running now stays, even when the tab saw the restart only after sending it;
    // dropping it would leave its answer to be read as the next request's.
    let before = tab.disk_waiting.len();
    tab.disk_waiting.retain(|&(_, sent_to)| sent_to == generation);
    if tab.disk_waiting.len() != before {
        tab.info_asked = None;
    }
    // The info is asked for again after a while; a late answer still pairs with its request.
    if tab.info_asked.is_some_and(|asked| asked.elapsed() >= INFO_TIMEOUT) {
        tab.info_asked = None;
    }
    while !state.sounds.disk_waiting.is_empty()
        && let Some(result) = state.hub.take_disk_result()
    {
        let Some((ask, sent_to)) = state.sounds.disk_waiting.pop_front() else { break };
        disk_reply(state, &ask, sent_to, result);
    }
}

/// The answer to `ask`, from the engine of generation `sent_to` (the one it was sent to, even
/// when another one runs by now).
fn disk_reply(state: &mut State, ask: &DiskAsk, sent_to: u64, result: DiskResult) {
    match ask {
        DiskAsk::Info => {
            state.sounds.info_asked = None;
            state.sounds.info_at = Some(Instant::now());
            state.sounds.info_generation = sent_to;
            if let Ok(DiskReply::Info(info)) = result {
                state.sounds.info = Some(info);
            }
        }
    }
}

/// Ask for the disk info when the last one is old or from another engine (called only while the
/// SOUNDS rows are on screen).
fn want_info(state: &mut State, snap: &Snapshot, busy: bool) {
    let tab = &state.sounds;
    let ready = matches!(snap.status, Some(Status::Ready { .. })) && state.card == CardMode::VSynth;
    let outdated = tab.info_generation != state.hub.generation() || tab.info_at.is_none_or(|at| at.elapsed() >= INFO_EVERY);
    if ready
        && !busy
        && tab.info_asked.is_none()
        && outdated
        && let Some(sent_to) = state.hub.request_disk_info()
    {
        state.sounds.info_asked = Some(Instant::now());
        state.sounds.disk_waiting.push_back((DiskAsk::Info, sent_to));
    }
    if state.sounds.info_generation != state.hub.generation() && state.sounds.info_asked.is_none() {
        state.sounds.info = None;
    }
}

// ---------------------------------------------------------------------------------------------
// Starting operations
// ---------------------------------------------------------------------------------------------

/// Send `request` as `job`, or note that the synth is not running.
fn start_flow(state: &mut State, job: Job, request: FlowRequest) {
    let place = job.place();
    // A result nobody waits for any more must not be read as this flow's.
    while state.hub.take_flow_result().is_some() {}
    if state.hub.run_flow(request) {
        state.sounds.running = Some(Running { job, generation: state.hub.generation() });
    } else {
        state.sounds.set_note(place, "The synth is not running.", true);
    }
}

/// The files a dialog returned.
fn picked_files(state: &mut State, dialog: &Dialog, paths: &[PathBuf]) {
    let place = dialog.place();
    let result = match *dialog {
        Dialog::LoadSamples => load_samples(state, paths),
        Dialog::SavePreset => save_folder(&paths[0]).map(|(dir, name)| {
            let request = FlowRequest::ExportPatch { source: PatchSource::EditBuffer, name: Some(name), save_first: true };
            start_flow(state, Job::SavePreset { dir }, request);
        }),
        Dialog::SavePatchFile => save_patch_path(&paths[0]).map(|path| {
            start_flow(state, Job::SavePatchFile { path }, FlowRequest::ExportPatchFile { source: PatchSource::EditBuffer });
        }),
        Dialog::LoadPreset { slot } => load_preset(state, &paths[0], slot),
        Dialog::LoadPresetFolder { slot } => preset_folder_patch(&paths[0]).and_then(|p00| load_preset(state, &p00, slot)),
        Dialog::SaveProject => save_folder(&paths[0]).map(|(dir, _)| {
            start_flow(state, Job::SaveProject { dir }, FlowRequest::ExportProject { save_first: true });
        }),
        Dialog::LoadProject => {
            state.sounds.confirm = Some(Confirm::LoadProject(paths[0].clone()));
            Ok(())
        }
        Dialog::NewCard { size_bytes } => {
            let path = with_extension(&paths[0], "img");
            if path.exists() {
                Err(format!("{} already exists; choose another name.", file_name(&path)))
            } else {
                card_swap(state, CardJob::New, |hub| hub.create_pc_card(&path, size_bytes));
                Ok(())
            }
        }
        Dialog::ChooseCard => {
            let path = paths[0].clone();
            card_swap(state, CardJob::Choose, |hub| hub.insert_pc_card(&path));
            Ok(())
        }
    };
    if let Err(text) = result {
        state.sounds.set_note(place, text, true);
    }
}

/// Read the chosen audio files and import them.
fn load_samples(state: &mut State, paths: &[PathBuf]) -> Result<(), String> {
    let paths = paths.to_vec();
    start_io(state, Io::ReadSamples { files: paths.len() }, move || {
        IoDone::Samples(paths.iter().map(|path| read_audio(path)).collect())
    })
}

/// Run `work` on a helper thread as the running operation; its result is taken by [`poll`].
fn start_io(state: &mut State, io: Io, work: impl FnOnce() -> IoDone + Send + 'static) -> Result<(), String> {
    let handle = std::thread::Builder::new()
        .name("vxt-sounds-io".into())
        .spawn(work)
        .map_err(|e| format!("Could not start the file work: {e}"))?;
    state.sounds.running = Some(Running { job: Job::Io { io, handle }, generation: state.hub.generation() });
    Ok(())
}

/// What follows a helper thread's file work.
fn io_done(state: &mut State, io: Io, done: IoDone) {
    let result = match (io, done) {
        (Io::ReadSamples { files }, IoDone::Samples(read)) => {
            read.map(|audio| {
                let sent = SentFiles::new(audio.clone());
                start_flow(state, Job::Import { files, sent }, FlowRequest::ImportSamples(audio));
            })
            .map_err(|e| (Place::Samples, e))
        }
        (Io::ReadPreset { slot, body }, IoDone::Preset(read)) => match read {
            Ok(Some(files)) => {
                let sent = SentFiles::from_folder(&files);
                start_flow(state, Job::LoadPreset { sent }, FlowRequest::LoadPreset { files, slot: slot.saturating_sub(1) });
                Ok(())
            }
            Ok(None) => load_patch_alone(state, slot, body).map_err(|e| (Place::Preset, e)),
            Err(e) => Err((Place::Preset, e)),
        },
        (Io::ReadProject { name }, IoDone::Project(read)) => match read {
            Ok(files) if files.is_empty() => {
                Err((Place::Project, format!("{name} has no Patch/*.p00, Wave/*.wav or *.s00 files. Nothing was loaded.")))
            }
            Ok(files) => {
                let sent = SentFiles::from_folder(&files);
                start_flow(state, Job::LoadProject { name, sent }, FlowRequest::LoadProject { files, discard_unsaved: true });
                Ok(())
            }
            Err(e) => Err((Place::Project, e)),
        },
        (Io::Write { place, text, .. }, IoDone::Written(written)) => match written {
            Ok(()) => {
                state.sounds.set_note(place, text, false);
                Ok(())
            }
            Err(e) => Err((place, e)),
        },
        (io, done) => Err((Place::Samples, format!("Unexpected file work result: {io:?} {done:?}"))),
    };
    if let Err((place, text)) = result {
        state.sounds.set_note(place, text, true);
    }
}

/// One audio file, refused unread when it is far too large for the synth.
fn read_audio(path: &Path) -> Result<AudioFile, String> {
    let name = file_name(path);
    let size = std::fs::metadata(path).map_err(|e| format!("{name}: {e}"))?.len();
    if size > MAX_SAMPLE_FILE {
        return Err(format!("{name} is too large for the synth's sample memory ({}).", megabytes(size)));
    }
    let bytes = std::fs::read(path).map_err(|e| format!("{name}: {e}"))?;
    Ok(AudioFile { name, bytes })
}

/// LOAD PRESET…: the `.p00` with the samples of its project folder through the OS, or alone
/// through the `.p00` loader when the folder has no samples.
fn load_preset(state: &mut State, path: &Path, slot: u16) -> Result<(), String> {
    let body = read_p00_body(path)?;
    let path = path.to_path_buf();
    start_io(state, Io::ReadPreset { slot, body }, move || {
        IoDone::Preset(preset_files(&path).map_err(|e| format!("{}: {e}", file_name(&path))))
    })
}

/// The `.p00` LOAD PRESET… loads from the folder `dir`: the only one in its `Patch` folder, or in
/// `dir` itself when that is the `Patch` folder (it has no `Patch` folder of its own).
fn preset_folder_patch(dir: &Path) -> Result<PathBuf, String> {
    let name = file_name(dir);
    let patch_dir = sub_dir(dir, PATCH_DIR).unwrap_or_else(|| dir.to_path_buf());
    let mut patches = std::fs::read_dir(&patch_dir)
        .map_err(|e| format!("{name}: {e}"))?
        .flatten()
        .filter(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            entry.file_type().is_ok_and(|t| t.is_file()) && has_extension(&name, &["p00"]) && !name.starts_with('.')
        })
        .map(|entry| entry.path())
        .collect::<Vec<_>>();
    patches.sort();
    match patches.len() {
        0 => Err(format!("{name} has no .p00 patch. Nothing was loaded.")),
        1 => Ok(patches.remove(0)),
        n => Err(format!(
            "{name} holds {n} patches; use LOAD PROJECT\u{2026} for a whole project, or LOAD PRESET\u{2026} \u{2192} .p00 file\u{2026} \
             for one of them. Nothing was loaded."
        )),
    }
}

/// A `.p00` whose folder has no samples, through the `.p00` loader, into `slot` (1-based).
fn load_patch_alone(state: &mut State, slot: u16, body: Vec<u8>) -> Result<(), String> {
    // Drop a result an earlier load left, so it is not read as this one's.
    let _ = state.hub.take_patch_load();
    if !state.hub.load_patches(vec![PatchFile { slot: slot.saturating_sub(1), body }]) {
        return Err("The synth is not running.".to_owned());
    }
    let job = Job::LoadPatch { slot, since: Instant::now() };
    state.sounds.running = Some(Running { job, generation: state.hub.generation() });
    Ok(())
}

/// The preset folder of `p00`, when it sits in a project's `Patch` folder whose `Wave` folder has
/// audio files: the patch and every sample, by their paths in the folder. `None` otherwise.
fn preset_files(p00: &Path) -> std::io::Result<Option<Vec<ProjectFile>>> {
    let Some(patch_dir) = p00.parent().filter(|dir| is_named(dir, PATCH_DIR)) else { return Ok(None) };
    let Some(wave_dir) = patch_dir.parent().and_then(|project| sub_dir(project, WAVE_DIR)) else { return Ok(None) };
    let waves = read_folder(&wave_dir, WAVE_DIR, is_audio)?;
    if waves.is_empty() {
        return Ok(None);
    }
    let mut files = vec![ProjectFile { path: format!("{PATCH_DIR}/{}", file_name(p00)), bytes: std::fs::read(p00)? }];
    files.extend(waves);
    Ok(Some(files))
}

/// The files of a `.prj` folder the synth reads: `Patch/*.p00`, `Wave/*.wav|aif|aiff` and the
/// settings files (`*.s00`) at its root.
fn project_files(dir: &Path) -> std::io::Result<Vec<ProjectFile>> {
    let mut files = read_folder(dir, "", |name| has_extension(name, &["s00"]))?;
    if let Some(patches) = sub_dir(dir, PATCH_DIR) {
        files.extend(read_folder(&patches, PATCH_DIR, |name| has_extension(name, &["p00"]))?);
    }
    if let Some(waves) = sub_dir(dir, WAVE_DIR) {
        files.extend(read_folder(&waves, WAVE_DIR, is_audio)?);
    }
    Ok(files)
}

/// The files of `dir` whose names pass `keep`, as project files under `prefix` (`""` for the root).
fn read_folder(dir: &Path, prefix: &str, keep: fn(&str) -> bool) -> std::io::Result<Vec<ProjectFile>> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !entry.file_type()?.is_file() || !keep(&name) || name.starts_with('.') {
            continue;
        }
        let path = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
        files.push(ProjectFile { path, bytes: std::fs::read(entry.path())? });
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(files)
}

fn is_audio(name: &str) -> bool {
    has_extension(name, &["wav", "aif", "aiff"])
}

fn has_extension(name: &str, extensions: &[&str]) -> bool {
    Path::new(name).extension().and_then(|e| e.to_str()).is_some_and(|e| extensions.iter().any(|x| e.eq_ignore_ascii_case(x)))
}

fn is_named(dir: &Path, name: &str) -> bool {
    dir.file_name().is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case(name))
}

/// The subfolder `name` of `dir`, in any letter case.
fn sub_dir(dir: &Path, name: &str) -> Option<PathBuf> {
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .find(|entry| entry.file_type().is_ok_and(|t| t.is_dir()) && entry.file_name().to_string_lossy().eq_ignore_ascii_case(name))
        .map(|entry| entry.path())
}

/// The new `.prj` folder a save dialog named, and the name without `.prj`. Refused when it exists.
fn save_folder(path: &Path) -> Result<(PathBuf, String), String> {
    let dir = with_extension(path, "prj");
    let name = dir.file_stem().map(|s| s.to_string_lossy().trim().to_owned()).unwrap_or_default();
    if name.is_empty() {
        return Err("Give the folder a name.".to_owned());
    }
    if dir.exists() {
        return Err(format!("{} already exists; choose another name. Nothing was written.", file_name(&dir)));
    }
    Ok((dir, name))
}

/// The `.p00` file a save dialog named; the name must not be empty. An existing file is replaced:
/// the dialog has asked about that.
fn save_patch_path(path: &Path) -> Result<PathBuf, String> {
    if path.file_name().is_none_or(|n| n.to_string_lossy().trim().is_empty()) {
        return Err("Give the file a name.".to_owned());
    }
    Ok(with_extension(path, "p00"))
}

/// `path` with the extension `ext` added unless it has it (in any case).
fn with_extension(path: &Path, ext: &str) -> PathBuf {
    if has_extension(&file_name(path), &[ext]) {
        path.to_path_buf()
    } else {
        let mut name = path.as_os_str().to_owned();
        name.push(".");
        name.push(ext);
        PathBuf::from(name)
    }
}

/// Write an exported folder into `dir`, which must not exist yet.
fn write_export(dir: &Path, export: &vxt_engine::disk::Export) -> Result<(), String> {
    let name = file_name(dir);
    if dir.exists() {
        return Err(format!("{name} appeared while saving; nothing was written."));
    }
    std::fs::create_dir_all(dir).map_err(|e| format!("{name}: {e}"))?;
    export.write_to(dir).map_err(|e| format!("{name}: {e}"))
}

/// Write a patch's `.p00` bytes to `path`, replacing the file there.
fn write_patch_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    std::fs::write(path, bytes).map_err(|e| format!("{}: {e}", file_name(path)))
}

/// Send a card operation; a card in the slot is ejected first, so NEW CARD… and CHOOSE… swap it.
fn card_swap(state: &mut State, job: CardJob, send: impl FnOnce(&crate::hub::Hub) -> bool) {
    // Results of nobody's operation must not be read as this one's.
    while state.hub.take_pc_card_result().is_some() {}
    let mut results_left = 0;
    if state.hub.pc_card_status().path.is_some() {
        if !state.hub.eject_pc_card() {
            state.sounds.set_note(Place::Card, "The synth is not running.", true);
            return;
        }
        results_left += 1;
    }
    if send(&state.hub) {
        results_left += 1;
    } else if results_left == 0 {
        state.sounds.set_note(Place::Card, "The synth is not running.", true);
        return;
    }
    let job = Job::Card { job, results_left, first_error: None };
    state.sounds.running = Some(Running { job, generation: state.hub.generation() });
}

fn eject(state: &mut State) {
    state.sounds.begin();
    // A card that could not go in is only forgotten: there is nothing in the slot to take out.
    if let Some(missing) = state.hub.pc_card_missing() {
        state.hub.forget_pc_card();
        state.sounds.set_note(Place::Card, format!("{} is no longer this project's card.", file_name(&missing)), false);
        return;
    }
    while state.hub.take_pc_card_result().is_some() {}
    if state.hub.eject_pc_card() {
        let job = Job::Card { job: CardJob::Eject, results_left: 1, first_error: None };
        state.sounds.running = Some(Running { job, generation: state.hub.generation() });
    } else {
        state.sounds.set_note(Place::Card, "The synth is not running.", true);
    }
}

fn confirmed_load_project(state: &mut State, dir: &Path) {
    let name = file_name(dir);
    let dir = dir.to_path_buf();
    let label = name.clone();
    if let Err(e) = start_io(state, Io::ReadProject { name }, move || {
        IoDone::Project(project_files(&dir).map_err(|e| format!("{label}: {e}")))
    }) {
        state.sounds.set_note(Place::Project, e, true);
    }
}

fn confirmed_reset(state: &mut State) {
    if state.hub.reset_to_factory() {
        state.sounds.info = None;
        state.sounds.info_at = None;
        // The new engine has the factory patches: names and panel state are read again.
        state.catalog = None;
        state.native_ui.reset();
        state.sounds.set_note(Place::Reset, "Reset to the factory state. The synth is starting again.", false);
    } else {
        state.sounds.set_note(Place::Reset, "Choose the OS package first.", true);
    }
}

// ---------------------------------------------------------------------------------------------
// Results
// ---------------------------------------------------------------------------------------------

fn card_result(state: &mut State, result: &CardFileResult) {
    let Some(Running { job: Job::Card { results_left, first_error, .. }, .. }) = state.sounds.running.as_mut() else {
        return;
    };
    *results_left = results_left.saturating_sub(1);
    let ok_text = match result {
        Ok(reply) => Some(card_note(reply)),
        Err(e) => {
            first_error.get_or_insert_with(|| capitalise(&e.to_string()));
            None
        }
    };
    if *results_left > 0 {
        return;
    }
    let error = first_error.take();
    state.sounds.running = None;
    state.sounds.info_at = None;
    match (error, ok_text) {
        (Some(error), _) => state.sounds.set_note(Place::Card, error, true),
        (None, text) => state.sounds.set_note(Place::Card, text.unwrap_or_default(), false),
    }
}

/// What a card operation did, for the PC CARD row.
fn card_note(reply: &CardFileReply) -> String {
    match reply {
        CardFileReply::Created { path, size_bytes } => {
            format!("Created a {} card, {}, and inserted it.", card_size_label(*size_bytes), file_name(path))
        }
        CardFileReply::Inserted { path, size_bytes } => {
            format!("Inserted {} ({}).", file_name(path), card_size_label(*size_bytes))
        }
        CardFileReply::Ejected { path } => format!("Ejected {}. The file holds all the synth wrote to it.", file_name(path)),
    }
}

fn flow_result(state: &mut State, job: Job, result: FlowResult) {
    let place = job.place();
    let current = state.sounds.info.as_ref().and_then(|info| info.current.clone());
    let reply = match result {
        Ok(reply) => reply,
        Err(e) => {
            state.sounds.set_note(place, capitalise(&e.to_string()), true);
            return;
        }
    };
    let (text, error) = match (job, reply) {
        (Job::Import { sent, .. }, FlowReply::Imported(waves)) => {
            state.hub.with_sample_store(|store| keep_imported(store, &waves, &sent));
            state.sounds.offer_save = !waves.is_empty();
            (imported_note(&waves, current.as_ref()), false)
        }
        (Job::SaveToDisk, FlowReply::Saved { written }) => {
            (format!("Saved the samples on {}.{}", disk_name(current.as_ref()), written_note(written)), false)
        }
        (Job::LoadPreset { sent }, FlowReply::PresetLoaded { slot, waves, .. }) => {
            state.hub.with_sample_store(|store| keep_imported(store, &waves, &sent));
            (preset_note(slot, &waves), false)
        }
        (Job::SavePreset { dir } | Job::SaveProject { dir }, FlowReply::Exported { export, saved_first, written }) => {
            let text = exported_note(&dir, &export, saved_first, current.as_ref()) + &written_note(written);
            let io = Io::Write { place, name: file_name(&dir), text };
            match start_io(state, io, move || IoDone::Written(write_export(&dir, &export))) {
                Ok(()) => return,
                Err(e) => (e, true),
            }
        }
        (Job::SavePatchFile { path }, FlowReply::PatchFile { bytes, waves }) => {
            let io = Io::Write { place, name: file_name(&path), text: patch_file_note(&path, &waves) };
            match start_io(state, io, move || IoDone::Written(write_patch_file(&path, &bytes))) {
                Ok(()) => return,
                Err(e) => (e, true),
            }
        }
        (Job::LoadProject { name, sent }, FlowReply::ProjectLoaded(load)) => {
            state.hub.with_sample_store(|store| keep_project(store, &load.loaded_waves, &sent));
            project_note(&name, &load)
        }
        (_, reply) => (format!("Unexpected answer from the synth: {reply:?}"), true),
    };
    state.sounds.set_note(place, text, error);
}

/// After an import: the numbers and names, and where the samples are kept.
fn imported_note(waves: &[ImportedWave], current: Option<&DiskTarget>) -> String {
    if waves.is_empty() {
        return "No samples were imported.".to_owned();
    }
    let list = waves.iter().map(|w| format!("{:03} {}", w.number, w.name)).collect::<Vec<_>>().join(", ");
    let (subject, object) = if waves.len() == 1 { ("It is", "it") } else { ("They are", "them") };
    format!(
        "Loaded {}: {list}. {subject} saved with the DAW project. SAVE TO DISK also keeps {object} on {}.",
        plural(waves.len(), "sample", "samples"),
        disk_name(current)
    )
}

/// After SAVE PRESET… or SAVE PROJECT…: the folder and what it holds.
fn exported_note(dir: &Path, export: &vxt_engine::disk::Export, saved_first: bool, current: Option<&DiskTarget>) -> String {
    let patches = export.files.iter().filter(|f| f.path.starts_with(&format!("{PATCH_DIR}/"))).count();
    let samples = export.files.iter().filter(|f| f.path.starts_with(&format!("{WAVE_DIR}/")) && is_audio(&f.path)).count();
    let mut text = format!(
        "Saved {} ({} and {}).",
        file_name(dir),
        plural(patches, "patch", "patches"),
        plural(samples, "sample", "samples")
    );
    if saved_first {
        let _ = write!(text, " New samples were saved on {} first.", disk_name(current));
    }
    if !export.missing_waves.is_empty() {
        let one = export.missing_waves.len() == 1;
        let _ = write!(
            text,
            " It plays {} {} this synth does not have, so {} silent there.",
            if one { "sample" } else { "samples" },
            numbers(&export.missing_waves),
            if one { "that one is" } else { "those are" }
        );
    }
    text
}

/// After SAVE PRESET… → .P00 FILE…: the file, and the samples the patch plays that it does not hold.
fn patch_file_note(path: &Path, waves: &[u16]) -> String {
    let mut text = format!("Saved {}.", file_name(path));
    let user: Vec<u16> = waves.iter().copied().filter(|n| *n >= vxt_engine::disk::FIRST_USER_WAVE).collect();
    if !user.is_empty() {
        let (noun, object) = if user.len() == 1 { ("sample", "it") } else { ("samples", "them") };
        let _ = write!(
            text,
            " It plays {noun} {}, which a .p00 does not hold; use PRESET FOLDER (.PRJ)\u{2026} to keep {object}.",
            numbers(&user)
        );
    }
    text
}

/// After a save that first wrote the current patch's edits into its slot (`written`, 0-based):
/// the patch's number as the OS shows it; empty when nothing was written.
fn written_note(written: Option<u16>) -> String {
    written.map(|n| format!(" Patch {:03}'s edits were written first.", n + 1)).unwrap_or_default()
}

/// After LOAD PRESET… with samples.
fn preset_note(slot: u16, waves: &[ImportedWave]) -> String {
    let slot = slot + 1;
    if waves.is_empty() {
        return format!("Loaded the preset into patch {slot:03}.");
    }
    let list = waves.iter().map(|w| format!("{:03} {}", w.number, w.name)).collect::<Vec<_>>().join(", ");
    format!(
        "Loaded the preset into patch {slot:03} with {}: {list}. {} saved with the DAW project.",
        plural(waves.len(), "sample", "samples"),
        if waves.len() == 1 { "It is" } else { "They are" }
    )
}

/// After LOAD PROJECT…, and whether it is an error (samples the synth did not take).
fn project_note(name: &str, load: &ProjectLoad) -> (String, bool) {
    let mut text = format!(
        "Loaded {name} ({} and {}).",
        plural(load.staged.patches.len(), "patch", "patches"),
        plural(load.loaded_waves.len(), "sample", "samples")
    );
    if !load.missing_waves.is_empty() {
        let _ = write!(text, " The synth did not load {}.", numbers(&load.missing_waves));
    }
    (text, !load.missing_waves.is_empty())
}

/// After a lone `.p00` load into `slot` (1-based).
fn patch_note(slot: u16, result: PatchLoadResult) -> (String, bool) {
    match result {
        PatchLoadResult::Loaded(_) => (format!("Loaded the patch into {slot:03}. Its folder has no samples."), false),
        PatchLoadResult::NotVSynth => ("Switch V-CARD to V-Synth to load presets.".to_owned(), true),
        PatchLoadResult::UnknownLayout => {
            ("This OS keeps its patches where the plugin does not expect them. Nothing was loaded.".to_owned(), true)
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Words and numbers
// ---------------------------------------------------------------------------------------------

/// The PRESET slot (1-based) when the user has not set one: the patch selected now if it is a user
/// patch (0-based `current`), else 1.
fn default_slot(current: Option<u16>) -> u16 {
    current.filter(|&n| n < 512).map_or(1, |n| n + 1)
}

/// Where the open project lives, for messages.
fn disk_name(current: Option<&DiskTarget>) -> String {
    match current {
        Some(target) if target.backing == Backing::Card => format!("the PC card ({})", target.name()),
        _ => "the synth's internal disk".to_owned(),
    }
}

/// Where loaded samples go, as the SAMPLES row shows it after "Into".
fn place_name(current: Option<&DiskTarget>) -> String {
    match current {
        Some(target) if target.backing == Backing::Card => format!("card project {}", target.name()),
        _ => "the internal project".to_owned(),
    }
}

/// The SAMPLES row's text beside LOAD SAMPLES…: where samples go and that disk's free space.
fn destination(current: Option<&DiskTarget>, free: Option<u64>) -> String {
    match free {
        Some(free) => format!("Into {} \u{00B7} {} free", place_name(current), megabytes(free)),
        None => format!("Into {}", place_name(current)),
    }
}

/// Megabytes with one decimal as the synth's Disk screens count them (MiB, shown as "MB"), like the
/// engine's messages: a fresh internal disk shows 18.7 MB free here and on the synth.
#[allow(clippy::cast_precision_loss, reason = "shown with one decimal")]
fn megabytes(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / f64::from(1u32 << 20))
}

/// A card size as NEW CARD… names it (MiB and GiB, shown as "MB" and "GB").
fn card_size_label(bytes: u64) -> String {
    if bytes >= 1 << 30 && bytes.is_multiple_of(1 << 30) {
        format!("{} GB", bytes >> 30)
    } else {
        format!("{} MB", bytes >> 20)
    }
}

/// Free sample memory as seconds of mono 44.1 kHz audio and megabytes.
#[allow(clippy::cast_precision_loss, reason = "shown with one decimal")]
fn sample_memory_text(bytes: u64) -> String {
    format!("{:.1} s \u{00B7} {}", bytes as f64 / MONO_BYTES_PER_SECOND, megabytes(bytes))
}

fn plural(n: usize, one: &str, many: &str) -> String {
    match n {
        0 => format!("no {many}"),
        1 => format!("1 {one}"),
        _ => format!("{n} {many}"),
    }
}

fn numbers(list: &[u16]) -> String {
    list.iter().map(|n| format!("{n:03}")).collect::<Vec<_>>().join(", ")
}

fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned())
}

/// The engine's lower-case messages as a sentence.
fn capitalise(text: &str) -> String {
    let mut chars = text.chars();
    let mut out: String = chars.next().map(|c| c.to_uppercase().collect()).unwrap_or_default();
    out.push_str(chars.as_str());
    if !out.ends_with(['.', '!', '?']) {
        out.push('.');
    }
    out
}

/// A file name that is safe to offer in a save dialog.
fn safe_file_name(name: &str) -> String {
    let cleaned: String = name.chars().map(|c| if "/\\:*?\"<>|".contains(c) || c.is_control() { '_' } else { c }).collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() { "Preset".to_owned() } else { cleaned.to_owned() }
}

// ---------------------------------------------------------------------------------------------
// Drawing
// ---------------------------------------------------------------------------------------------

/// The rows below PATCHES on the SOUNDS tab.
pub(super) fn rows(ui: &mut egui::Ui, state: &mut State, snap: &Snapshot) {
    let card_status = state.hub.pc_card_status();
    let busy = is_busy(state, &card_status);
    let vsynth = state.card == CardMode::VSynth;
    let top = ui.cursor().top();

    samples_row(ui, state, busy, vsynth, &card_status);
    ui.add_space(SPACE_3);
    preset_row(ui, state, busy, vsynth);
    ui.add_space(SPACE_3);
    project_row(ui, state, busy, vsynth);
    divider(ui);
    card_row(ui, state, busy, &card_status);
    divider(ui);
    memory_row(ui, state, &card_status);
    divider(ui);
    reset_row(ui, state, busy);
    // The disk info is asked for only while these rows are on screen: the request copies the
    // internal disk and scans the sample memory on the engine's worker.
    let shown = egui::Rect::from_x_y_ranges(ui.max_rect().x_range(), top..=ui.cursor().top());
    if ui.is_rect_visible(shown) {
        want_info(state, snap, busy);
    }
}

/// Whether an operation of this tab (or another load that shares the engine's answers) runs or
/// waits for a dialog.
fn is_busy(state: &State, card: &CardStatus) -> bool {
    state.sounds.running.is_some()
        || state.sounds.dialog_place().is_some()
        || state.hub.flow_busy()
        || card.busy
}

/// The buttons of a row, left to right.
fn buttons(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    ui.horizontal(add);
}

/// An outline button of the tab: enabled or not. Returns `true` when clicked.
fn button(ui: &mut egui::Ui, label: &str, enabled: bool) -> bool {
    ui.add_enabled(enabled, Button::new(label)).clicked()
}

/// Small text in the control column, wrapped.
fn small(ui: &mut egui::Ui, text: &str, colour: egui::Color32) {
    ui.add_space(SPACE_1);
    prose(ui, text, colour);
}

/// One line of text right of a row's buttons, cut to the room left. The hover text, if any (else
/// the whole text when it was cut), shows on it.
fn side_text(ui: &mut egui::Ui, text: &str, hover: Option<String>) {
    let font = zerosize_ui::text::resolve_in(ui.ctx(), Type::BODY.font());
    let room = ui.available_width().max(0.0);
    let shown = kit::ellipsize(ui.painter(), &font, text, room);
    let width = kit::text_width(ui.painter(), &font, &shown);
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, zerosize_ui::metrics::BUTTON_H), Sense::hover());
    ui.painter().text(rect.left_center(), Align2::LEFT_CENTER, &shown, font, theme::INK_SEC);
    match hover {
        Some(hover) => {
            response.on_hover_text(hover);
        }
        None if shown != text => {
            response.on_hover_text(text);
        }
        None => {}
    }
}

/// The progress line or the note of `place`, under its row.
fn status(ui: &mut egui::Ui, state: &State, place: Place) {
    if let Some(running) = state.sounds.running.as_ref().filter(|r| r.job.place() == place) {
        small(ui, &running.job.progress(), theme::ACCENT);
    } else if state.sounds.dialog_place() == Some(place) {
        small(ui, "Waiting for the file dialog\u{2026}", theme::INK_SEC);
    } else if let Some(note) = state.sounds.note.as_ref().filter(|n| n.place == place) {
        small(ui, &note.text, if note.error { DOT_ERROR } else { theme::INK_SEC });
    }
}

/// CONFIRM and CANCEL under a question. Returns `Some(true)` on CONFIRM, `Some(false)` on CANCEL.
/// CONFIRM waits while another operation runs.
fn confirm_buttons(ui: &mut egui::Ui, question: &str, busy: bool) -> Option<bool> {
    small(ui, question, theme::INK);
    ui.add_space(SPACE_2);
    let mut answer = None;
    buttons(ui, |ui| {
        if button(ui, "CONFIRM", !busy) {
            answer = Some(true);
        }
        ui.add_space(SPACE_3);
        if button(ui, "CANCEL", true) {
            answer = Some(false);
        }
    });
    answer
}

fn samples_row(ui: &mut egui::Ui, state: &mut State, busy: bool, vsynth: bool, card: &CardStatus) {
    settings_row(ui, "SAMPLES", LABEL_WIDTH, |ui| {
        buttons(ui, |ui| {
            if button(ui, "LOAD SAMPLES\u{2026}", !busy && vsynth) {
                state.sounds.open(Dialog::LoadSamples, || {
                    Box::pin(
                        zerosize_dialog::AsyncFileDialog::new()
                            .set_title("Load samples (WAV or AIFF; select several to load them all)")
                            .add_filter("Audio (.wav, .aif, .aiff)", &["wav", "WAV", "aif", "AIF", "aiff", "AIFF"])
                            .pick_files(),
                    )
                });
            }
            ui.add_space(SPACE_3);
            let current = state.sounds.info.as_ref().and_then(|info| info.current.clone());
            let free = match &current {
                Some(target) if target.backing == Backing::Card => card.free_bytes,
                _ => state.sounds.info.as_ref().map(|info| info.free_bytes),
            };
            side_text(ui, &destination(current.as_ref(), free), None);
        });
        if !vsynth {
            small(ui, "Switch V-CARD to V-Synth to load samples, presets and projects.", theme::INK_SEC);
        }
        status(ui, state, Place::Samples);
        if vsynth {
            flagged_samples(ui, state);
        }
        if state.sounds.offer_save && state.sounds.running.is_none() {
            ui.add_space(SPACE_2);
            if button(ui, "SAVE TO DISK", !busy) {
                state.sounds.begin();
                start_flow(state, Job::SaveToDisk, FlowRequest::SaveProject);
            }
        }
    });
}

/// The samples the OS lists that the work copy has no file for, each followed by
/// [`NOT_SAVED`]; past [`FLAGS_SHOWN`] they are counted.
fn flagged_samples(ui: &mut egui::Ui, state: &State) {
    const HOVER: &str = "The DAW project keeps no file of this sample, so a rebuild cannot bring it back. \
                         Load it again with LOAD SAMPLES\u{2026}, or save the project on the synth (Disk \u{2192} Save Project).";
    let listed = state.hub.listed_samples();
    if listed.is_empty() {
        return;
    }
    let names: Vec<String> =
        state.hub.flagged_samples().iter().map(|s| format!("{:03} {}", s.number, s.name.trim_end())).collect();
    if names.is_empty() {
        return;
    }
    ui.add_space(SPACE_2);
    let font = zerosize_ui::text::resolve_in(ui.ctx(), Type::BODY.font());
    for name in names.iter().take(FLAGS_SHOWN) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = SPACE_2;
            for (text, colour) in [(name.as_str(), theme::INK), (NOT_SAVED, theme::INK_SEC)] {
                let width = kit::text_width(ui.painter(), &font, text);
                let (rect, response) = ui.allocate_exact_size(Vec2::new(width, 16.0), Sense::hover());
                ui.painter().text(rect.left_center(), Align2::LEFT_CENTER, text, font.clone(), colour);
                response.on_hover_text(HOVER);
            }
        });
    }
    if names.len() > FLAGS_SHOWN {
        small(ui, &format!("and {} more {NOT_SAVED}", names.len() - FLAGS_SHOWN), theme::INK_SEC);
    }
}

/// The width of the SAVE and LOAD menus.
const MENU_WIDTH: f32 = 240.0;

/// A small menu under a button (`open` holds the button's rectangle while it shows), with one
/// line per item; gives the item clicked. A click outside it or Escape closes it; the button
/// itself toggles it.
#[allow(clippy::cast_precision_loss, reason = "a menu of a few items")]
fn menu<T: Copy>(ctx: &egui::Context, id: &str, open: &mut Option<egui::Rect>, items: &[(&str, T)]) -> Option<T> {
    const ROW: f32 = 36.0;
    let button = (*open)?;
    let mut chosen = None;
    let area = egui::Area::new(egui::Id::unique(id))
        .order(egui::Order::Foreground)
        .fixed_pos(button.left_bottom() + Vec2::new(0.0, 3.0))
        .show(ctx, |ui| {
            let (rect, _) = ui.allocate_exact_size(Vec2::new(MENU_WIDTH, ROW * items.len() as f32 + 4.0), Sense::hover());
            ui.painter().rect_filled(rect, egui::CornerRadius::same(4), theme::CARD);
            ui.painter().rect_stroke(rect, egui::CornerRadius::same(4), egui::Stroke::new(1.0_f32, theme::HAIRLINE_HI), egui::StrokeKind::Inside);
            let mut top = rect.min.y + 2.0;
            for (i, (label, choice)) in items.iter().enumerate() {
                let item = egui::Rect::from_min_size(egui::pos2(rect.min.x + 2.0, top), Vec2::new(rect.width() - 4.0, ROW));
                top += ROW;
                let response = ui.interact(item, ui.scope_id().with(i), Sense::click());
                if response.hovered() {
                    ui.painter().rect_filled(item, egui::CornerRadius::same(3), theme::CARD_HEADER);
                }
                let colour = if response.hovered() { theme::INK } else { theme::INK_SEC };
                zerosize_ui::paint_tracked(ui.painter(), item.left_center() + Vec2::new(SPACE_3, 0.0), Align2::LEFT_CENTER, label, Type::BUTTON, colour);
                if response.clicked() {
                    chosen = Some(*choice);
                }
            }
        });
    let outside = ctx.input(|i| i.pointer.any_pressed() && i.pointer.interact_pos().is_some_and(|p| !area.response.rect.contains(p) && !button.contains(p)));
    if chosen.is_some() || outside || ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
        *open = None;
    }
    chosen
}

/// What the SAVE PRESET… menu gave.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SaveChoice {
    Folder,
    File,
}

/// What the LOAD PRESET… menu gave.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LoadChoice {
    Folder,
    File,
}

fn preset_row(ui: &mut egui::Ui, state: &mut State, busy: bool, vsynth: bool) {
    let current = state.native_ui.has_state.then_some(state.native_ui.local.patch_num);
    let patch_name = state.native_ui.has_state.then(|| state.native_ui.local.patch_name.clone());
    settings_row(ui, "PRESET", LABEL_WIDTH, |ui| {
        buttons(ui, |ui| {
            let save = ui.add_enabled(!busy && vsynth, Button::new("SAVE PRESET\u{2026}"));
            if save.clicked() {
                state.sounds.save_menu = if state.sounds.save_menu.is_some() { None } else { Some(save.rect) };
                state.sounds.load_menu = None;
            }
            if busy || !vsynth {
                state.sounds.save_menu = None;
            }
            let items = [("PRESET FOLDER (.PRJ)\u{2026}", SaveChoice::Folder), (".P00 FILE\u{2026}", SaveChoice::File)];
            if let Some(choice) = menu(ui.ctx(), "sounds_save_menu", &mut state.sounds.save_menu, &items) {
                let name = safe_file_name(patch_name.as_deref().unwrap_or("Preset"));
                let numbered = current.filter(|n| *n < 512).map_or_else(|| name.clone(), |n| format!("{:03} {name}", n + 1));
                match choice {
                    SaveChoice::Folder => state.sounds.open(Dialog::SavePreset, move || {
                        Box::pin(async move {
                            zerosize_dialog::AsyncFileDialog::new()
                                .set_title("Save the preset as a folder (the patch and its samples)")
                                .set_file_name(format!("{name}.prj"))
                                .save_file()
                                .await
                                .map(|h| vec![h])
                        })
                    }),
                    SaveChoice::File => state.sounds.open(Dialog::SavePatchFile, move || {
                        Box::pin(async move {
                            zerosize_dialog::AsyncFileDialog::new()
                                .set_title("Save the preset as a .p00 file (the patch only, no samples)")
                                .set_file_name(format!("{numbered}.p00"))
                                .add_filter("V-Synth patch (.p00)", &["p00", "P00"])
                                .save_file()
                                .await
                                .map(|h| vec![h])
                        })
                    }),
                }
            }
            ui.add_space(SPACE_3);
            let slot = state.sounds.slot.unwrap_or_else(|| default_slot(current));
            let load = ui.add_enabled(!busy && vsynth, Button::new("LOAD PRESET\u{2026}"));
            if load.clicked() {
                state.sounds.load_menu = if state.sounds.load_menu.is_some() { None } else { Some(load.rect) };
                state.sounds.save_menu = None;
            }
            if busy || !vsynth {
                state.sounds.load_menu = None;
            }
            let items = [("PRESET FOLDER (.PRJ)\u{2026}", LoadChoice::Folder), (".P00 FILE\u{2026}", LoadChoice::File)];
            if let Some(choice) = menu(ui.ctx(), "sounds_load_menu", &mut state.sounds.load_menu, &items) {
                match choice {
                    LoadChoice::Folder => state.sounds.open(Dialog::LoadPresetFolder { slot }, || {
                        Box::pin(async move {
                            zerosize_dialog::AsyncFileDialog::new()
                                .set_title("Load a preset folder (.prj)")
                                .pick_folder()
                                .await
                                .map(|h| vec![h])
                        })
                    }),
                    LoadChoice::File => state.sounds.open(Dialog::LoadPreset { slot }, || {
                        Box::pin(async move {
                            zerosize_dialog::AsyncFileDialog::new()
                                .set_title("Load a preset (.p00; the samples in its folder come with it)")
                                .add_filter("V-Synth patch (.p00)", &["p00", "P00"])
                                .pick_file()
                                .await
                                .map(|h| vec![h])
                        })
                    }),
                }
            }
            ui.add_space(SPACE_3);
            ui.add(Label::caption("INTO").color(theme::INK_MUTED));
            ui.add_space(SPACE_2);
            let mut value = i32::from(slot);
            let format = |n: i32| format!("{n:03}");
            let field = ui.add_enabled(
                !busy && vsynth,
                NumberField::new(&mut value, 1..=512, "preset_slot").format(&format).size(88.0, zerosize_ui::metrics::BUTTON_H),
            );
            if field.changed()
                && let Ok(n) = u16::try_from(value)
            {
                state.sounds.slot = Some(n);
            }
            field.on_hover_text("The patch number LOAD PRESET\u{2026} writes into (001\u{2013}512)");
        });
        status(ui, state, Place::Preset);
    });
}

fn project_row(ui: &mut egui::Ui, state: &mut State, busy: bool, vsynth: bool) {
    settings_row(ui, "PROJECT", LABEL_WIDTH, |ui| {
        buttons(ui, |ui| {
            if button(ui, "SAVE PROJECT\u{2026}", !busy && vsynth) {
                state.sounds.open(Dialog::SaveProject, || {
                    Box::pin(async move {
                        zerosize_dialog::AsyncFileDialog::new()
                            .set_title("Save the whole project as a folder (512 patches and the samples)")
                            .set_file_name("Project.prj")
                            .save_file()
                            .await
                            .map(|h| vec![h])
                    })
                });
            }
            ui.add_space(SPACE_3);
            if button(ui, "LOAD PROJECT\u{2026}", !busy && vsynth) {
                state.sounds.open(Dialog::LoadProject, || {
                    Box::pin(async move {
                        zerosize_dialog::AsyncFileDialog::new()
                            .set_title("Load a project folder (.prj)")
                            .pick_folder()
                            .await
                            .map(|h| vec![h])
                    })
                });
            }
        });
        if let Some(Confirm::LoadProject(dir)) = state.sounds.confirm.clone() {
            let question = format!(
                "Load {}? It replaces all 512 user patches and the samples in the synth's memory. \
                 Unsaved edits and samples not saved on the synth's disk are lost.",
                file_name(&dir)
            );
            match confirm_buttons(ui, &question, busy) {
                Some(true) => {
                    state.sounds.confirm = None;
                    confirmed_load_project(state, &dir);
                }
                Some(false) => state.sounds.confirm = None,
                None => {}
            }
        }
        status(ui, state, Place::Project);
    });
}

fn card_row(ui: &mut egui::Ui, state: &mut State, busy: bool, card: &CardStatus) {
    // The project's card when it could not go in: it stays the project's until CHOOSE… or EJECT.
    let missing = if card.path.is_none() { state.hub.pc_card_missing() } else { None };
    settings_row(ui, "PC CARD", LABEL_WIDTH, |ui| {
        let text = match (&card.path, &missing) {
            (Some(path), _) => {
                let free = card.free_bytes.map_or_else(String::new, |free| format!(" \u{00B7} {} free", megabytes(free)));
                format!("{} \u{00B7} {}{free}", file_name(path), card_size_label(card.size_bytes))
            }
            (None, Some(path)) => format!("{} is missing \u{00B7} CHOOSE\u{2026} to find it", file_name(path)),
            (None, None) => "No card".to_owned(),
        };
        let hover = card.path.as_ref().or(missing.as_ref()).map(|path| path.display().to_string());
        buttons(ui, |ui| side_text(ui, &text, hover));
        ui.add_space(SPACE_2);
        buttons(ui, |ui| {
            if button(ui, "NEW CARD\u{2026}", !busy) {
                state.sounds.begin();
                state.sounds.new_card = Some(DEFAULT_CARD_SIZE);
            }
            ui.add_space(SPACE_3);
            if button(ui, "CHOOSE\u{2026}", !busy) {
                state.sounds.open(Dialog::ChooseCard, || {
                    Box::pin(async move {
                        zerosize_dialog::AsyncFileDialog::new()
                            .set_title("Choose a card image file")
                            .add_filter("Card image (.img)", &["img", "IMG"])
                            .pick_file()
                            .await
                            .map(|h| vec![h])
                    })
                });
            }
            ui.add_space(SPACE_3);
            if button(ui, "EJECT", !busy && (card.path.is_some() || missing.is_some())) {
                eject(state);
            }
        });
        if let Some(index) = state.sounds.new_card {
            ui.add_space(SPACE_2);
            let labels: Vec<String> = CARD_SIZES.iter().map(|(_, label)| (*label).to_owned()).collect();
            if let Some(i) = segment(ui, &labels, index) {
                state.sounds.new_card = Some(i);
            }
            ui.add_space(SPACE_2);
            buttons(ui, |ui| {
                if button(ui, "SAVE AS\u{2026}", true) {
                    let size_bytes = CARD_SIZES[state.sounds.new_card.unwrap_or(DEFAULT_CARD_SIZE)].0;
                    state.sounds.open(Dialog::NewCard { size_bytes }, || {
                        Box::pin(async move {
                            zerosize_dialog::AsyncFileDialog::new()
                                .set_title("Save the new card image file")
                                .set_file_name("V-Synth Card.img")
                                .save_file()
                                .await
                                .map(|h| vec![h])
                        })
                    });
                }
                ui.add_space(SPACE_3);
                if button(ui, "CANCEL", true) {
                    state.sounds.new_card = None;
                }
            });
        }
        status(ui, state, Place::Card);
        if let Some(error) = card.last_error.as_deref()
            && state.sounds.note.as_ref().is_none_or(|n| n.place != Place::Card)
            && state.sounds.running.is_none()
        {
            small(ui, &capitalise(error), DOT_ERROR);
        }
        small(
            ui,
            "The card is a file on this computer, not part of the DAW project: keep it with the project's files.",
            theme::INK_MUTED,
        );
    });
}

fn memory_row(ui: &mut egui::Ui, state: &State, card: &CardStatus) {
    let info = state.sounds.info.as_ref();
    let samples = info.and_then(|i| i.sample_free).map_or_else(|| "\u{2013}".to_owned(), sample_memory_text);
    let current = info.and_then(|i| i.current.clone());
    let free = match &current {
        Some(target) if target.backing == Backing::Card => card.free_bytes,
        _ => info.map(|i| i.free_bytes),
    };
    let disk = free.map_or_else(|| "\u{2013}".to_owned(), megabytes);
    settings_row(ui, "MEMORY", LABEL_WIDTH, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = zerosize_ui::metrics::SPACE_6;
            ui.add(Readout::new("SAMPLE MEMORY", &samples)).on_hover_text(
                "Free sample memory as the synth counts it: seconds of mono 44.1 kHz audio (about half that in stereo)",
            );
            ui.add(Readout::new("DISK FREE", &disk)).on_hover_text(format!("Free space on {}", disk_name(current.as_ref())));
        });
    });
}

fn reset_row(ui: &mut egui::Ui, state: &mut State, busy: bool) {
    settings_row(ui, "RESET", LABEL_WIDTH, |ui| {
        buttons(ui, |ui| {
            if button(ui, "RESET TO FACTORY\u{2026}", !busy && state.sounds.confirm != Some(Confirm::Reset)) {
                state.sounds.begin();
                state.sounds.confirm = Some(Confirm::Reset);
            }
        });
        if state.sounds.confirm == Some(Confirm::Reset) {
            let question = "Reset this instance to the factory state? Its patches, samples and every edit in it are lost. \
                            The PC card file is kept.";
            match confirm_buttons(ui, question, busy) {
                Some(true) => {
                    state.sounds.confirm = None;
                    confirmed_reset(state);
                }
                Some(false) => state.sounds.confirm = None,
                None => {}
            }
        }
        status(ui, state, Place::Reset);
    });
}

/// Keeps the card size bounds in view of the size choices (checked in the tests).
const _: () = assert!(CARD_SIZES[0].0 >= MIN_CARD_BYTES && CARD_SIZES[4].0 <= MAX_CARD_BYTES);
const _: () = assert!(CARD_SIZES[DEFAULT_CARD_SIZE].0 == DEFAULT_CARD_BYTES);

#[cfg(test)]
mod tests;
