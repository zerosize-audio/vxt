//! The work copy in the plugin state (`work-copy`): the user's patches and the sample files they
//! imported, kept apart from the machine delta so they survive what drops the delta (a new
//! emulator version, another boot snapshot, damage). See `vxt_engine::work_copy` for the record.
//!
//! - The **sample store** keeps the original bytes of every audio file SOUNDS imported (samples,
//!   a preset's samples, a project's samples), by the wave number the OS gave it and the OS's name
//!   for it. At each refresh it is pruned to the samples the OS still lists with the same number
//!   and name, so a deleted sample drops out and a number reused by another sample loses its file.
//! - The **refresher** (`state`), at the same capture as the machine delta, reads the patch part
//!   (`vxt_engine::PatchPart`), prunes the store, and encodes the record as base64 text. The
//!   samples section is encoded again only when the store changed (its generation); its base64
//!   is kept too, so a refresh encodes only the patch part, a few KB.
//! - Host save never waits: the `work-copy` field returns the cached text.
//! - The text is left alone while a card OS runs (no patch part), while the copy is pinned, and by
//!   a refresh that read the machine before a reset or a load (see [`WorkCopyState::epoch`]).
//! - A copy the host loads is kept as the saved text, as given, until a refresh replaces it; it
//!   seeds the store. Text that does not decode is kept as it is and the error recorded; one of a
//!   later layout version is pinned too, as this build cannot read it and must not write over it.
//!
//! **Rebuild.** Two engine starts may rebuild the work (see [`Phase`]):
//! - The first start after the host loads a state: when it did not use the delta
//!   (`RestoreReport::Fresh`, or there was none), the V-Synth OS runs and the host gave a copy that
//!   decodes, the refresher sends `FlowRequest::RestoreWork` with it once the engine is ready. A
//!   copy the host gives while such a start is pending is pinned at once, before any refresh can
//!   replace it with the fresh boot's; the pin goes when the delta turns out restored.
//! - A V-Card switch back to the V-Synth, when the saved copy decodes: the delta is never applied
//!   across a switch, so the V-Synth boots fresh, and its patches and samples come back from the
//!   copy as the refresher last kept it (a card OS leaves the copy alone). The copy is offered and
//!   pinned at the switch, as a host load's is.
//!
//! The pin goes after a rebuild that brought everything back. A rebuild that did not keeps the copy
//! pinned (the samples that failed stay in it), and so does a switch away before the rebuild
//! answered. Choosing another package, Reset to factory and later restarts never rebuild. The host
//! setting again the state the engine was started from is no load at all: the phase, the copy and
//! the pin stay as they are (see `MachineState::set`). The editor's SETUP shows what happened
//! ([`Hub::restore_note`]).
//!
//! **The pin is saved with the copy** (`WorkCopy::pinned`): once a rebuild is decided the saved
//! text is the loaded copy marked pinned, so a rebuild that fails, stops part way or never ends
//! (a V-Card switch, a long deactivation) leaves the copy pinned in the project, whatever delta
//! the session saves. A copy loaded pinned stays pinned after a delta that restores. It unpins
//! only after a full rebuild, at Reset to factory, or when a refresh finds its work back in the
//! machine ([`holds_work`]: every slot of the copy, its edit buffer and every sample by OS name).
//!
//! **Read-back.** The refresher also reads back, one at a time while the synth is idle and the
//! user is not playing (the refresh's quiet rules), the samples the OS lists with no file kept
//! (see [`ReadBack`]); SOUNDS only shows which are flagged.

use std::collections::{BTreeSet, VecDeque};
use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use nice_plug::params::persist::PersistentField;
use vxt_engine::disk::{AudioFile, DiskReply, DiskRequest, DiskResult, ProjectFile};
use vxt_engine::flow::{FlowReply, FlowRequest, FlowResult, ImportedWave};
use vxt_engine::synth_state::UserSample;
use vxt_engine::work_copy::encode_samples;
use vxt_engine::{CardMode, PatchPart, RestoreReport, SampleFile, WorkCopy, WorkCopyError};

use crate::hub::{EngineView, Hub, Owner, Start};
use crate::state::{decode_base64, encode_base64};

/// Files larger than this are refused before they are read, and never kept: the synth's sample
/// memory holds about 24 MB, so no sample file this large can fit, even at 24 bits.
pub(crate) const MAX_SAMPLE_FILE: u64 = 128 << 20;

/// How long after a host load's `machine-state` set its missing copy is noted
/// ([`Hub::want_missing_copy`]): the `work-copy` set that may bring the copy comes in the same
/// call, microseconds later, and the refresher ticks every half second.
pub(crate) const LOAD_FIELDS: Duration = Duration::from_millis(250);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The original files of the user samples SOUNDS imported, by wave number.
#[derive(Default)]
pub struct SampleStore {
    /// In wave number order, one per number.
    files: Vec<SampleFile>,
    /// Bumped by every change; never goes back, so a cached encoding of an earlier store is never
    /// taken for this one.
    generation: u64,
}

impl SampleStore {
    /// Keep `bytes` as the file of sample `number`, replacing any file kept for it. An empty
    /// `os_name` stands for a name not known yet: the next [`prune`](Self::prune) takes the OS's.
    /// Returns `false`, keeping nothing, for a file over [`MAX_SAMPLE_FILE`].
    pub fn insert(&mut self, number: u16, os_name: &str, file_name: &str, bytes: Vec<u8>) -> bool {
        if bytes.len() as u64 > MAX_SAMPLE_FILE {
            return false;
        }
        let file =
            SampleFile { number, os_name: os_name.to_owned(), file_name: file_name.to_owned(), edited: false, bytes };
        match self.files.binary_search_by_key(&number, |f| f.number) {
            Ok(at) => self.files[at] = file,
            Err(at) => self.files.insert(at, file),
        }
        self.generation += 1;
        true
    }

    /// Keep only the files of samples the OS still lists with the same number and name (a file
    /// with no name yet takes the listed one), each with the OS's edited mark.
    pub fn prune(&mut self, samples: &[UserSample]) {
        let mut changed = false;
        self.files.retain_mut(|f| {
            let Some(s) = samples.iter().find(|s| s.number == f.number) else {
                changed = true;
                return false;
            };
            if f.os_name.is_empty() {
                f.os_name.clone_from(&s.name);
                changed = true;
            } else if f.os_name != s.name {
                changed = true;
                return false;
            }
            if f.edited != s.edited {
                f.edited = s.edited;
                changed = true;
            }
            true
        });
        if changed {
            self.generation += 1;
        }
    }

    /// The rebuild gave samples other numbers or names, `(saved, OS name, new, new OS name)`
    /// with the copy's number and name: their files move to the numbers and names the OS gave
    /// them, each keeping its file. Only a file that is the copy's sample (the same OS name)
    /// moves. A file left on a number another one moved to is no longer the OS's sample there and
    /// goes.
    pub fn renumber(&mut self, moves: &[(u16, &str, u16, &str)]) {
        if moves.is_empty() {
            return;
        }
        let taken: BTreeSet<u16> = moves.iter().map(|&(_, _, new, _)| new).collect();
        let mut files = std::mem::take(&mut self.files);
        files.retain_mut(|f| match moves.iter().find(|&&(saved, name, _, _)| saved == f.number && name == f.os_name) {
            Some(&(_, _, new, new_name)) => {
                f.number = new;
                new_name.clone_into(&mut f.os_name);
                true
            }
            None => !taken.contains(&f.number),
        });
        self.replace(files);
    }

    /// The samples the OS lists that have no file kept.
    #[must_use]
    pub fn missing(&self, samples: &[UserSample]) -> Vec<u16> {
        samples
            .iter()
            .filter(|s| !self.files.iter().any(|f| f.number == s.number && (f.os_name.is_empty() || f.os_name == s.name)))
            .map(|s| s.number)
            .collect()
    }

    /// Changes with every change to the files kept.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// The files kept, in wave number order.
    #[allow(dead_code, reason = "the rebuild imports them; the refresher encodes the list itself")]
    pub fn files(&self) -> impl Iterator<Item = &SampleFile> {
        self.files.iter()
    }

    /// Make `files` the files kept (the samples of a copy the host loaded).
    fn replace(&mut self, mut files: Vec<SampleFile>) {
        files.sort_by_key(|f| f.number);
        files.dedup_by_key(|f| f.number);
        self.files = files;
        self.generation += 1;
    }
}

/// Samples the OS lists with no file kept (imported before the work copy existed, loaded through
/// the OS's own DISK screens or a PC card): which to read back from the internal disk, and which
/// SOUNDS flags as `not in the saved copy`.
///
/// Only a sample the OS does not mark edited is read back: Save Project clears the mark when it
/// writes the sample, so the disk's WAV of that number is the sample. An edited sample's disk copy,
/// if any, is stale, so it is flagged at once. Each number is asked for at most once per engine
/// run; one with no usable answer is flagged.
#[derive(Debug, Default)]
pub struct ReadBack {
    /// The engine run (`Hub::generation`) `asked` belongs to.
    generation: u64,
    /// Numbers asked for in this run, answered or not.
    asked: BTreeSet<u16>,
    /// Numbers asked for whose answer has not come yet.
    waiting: BTreeSet<u16>,
}

impl ReadBack {
    /// Start over for a new engine run: its disk and sample RAM are another machine's.
    pub fn sync(&mut self, generation: u64) {
        if generation != self.generation {
            *self = Self { generation, ..Self::default() };
        }
    }

    /// Whether an answer is still to come.
    #[must_use]
    pub fn is_waiting(&self) -> bool {
        !self.waiting.is_empty()
    }

    /// The next sample to read back: listed, unedited, with no file kept, not asked for yet.
    #[must_use]
    pub fn next<'a>(&self, listed: &'a [UserSample], store: &SampleStore) -> Option<&'a UserSample> {
        let missing = store.missing(listed);
        listed.iter().find(|s| !s.edited && !self.asked.contains(&s.number) && missing.contains(&s.number))
    }

    /// `number` was asked for.
    pub fn asking(&mut self, number: u16) {
        self.asked.insert(number);
        self.waiting.insert(number);
    }

    /// The answer for `sample` (as listed when it was asked for): its WAV on the disk, if any.
    /// The file is kept when its name is the sample's (`NNN Name.wav`, as Save Project names it);
    /// otherwise the sample stays without a file and is flagged. Returns whether it was kept.
    pub fn answered(&mut self, store: &mut SampleStore, sample: &UserSample, file: Option<AudioFile>) -> bool {
        self.waiting.remove(&sample.number);
        let Some(file) = file.filter(|f| names_sample(&f.name, sample)) else { return false };
        store.insert(sample.number, &sample.name, &file.name, file.bytes)
    }

    /// The listed samples SOUNDS flags: no file kept, and either edited or asked for already with
    /// no file come of it.
    #[must_use]
    pub fn flagged<'a>(&self, listed: &'a [UserSample], store: &SampleStore) -> Vec<&'a UserSample> {
        let missing = store.missing(listed);
        listed
            .iter()
            .filter(|s| missing.contains(&s.number))
            .filter(|s| s.edited || (self.asked.contains(&s.number) && !self.waiting.contains(&s.number)))
            .collect()
    }
}

/// Whether a disk file name (`225 Pad.wav`) is the file of `sample`: its number and, after it, the
/// OS's name for the sample (case and surrounding spaces aside).
fn names_sample(file_name: &str, sample: &UserSample) -> bool {
    let stem = file_name.rsplit_once('.').map_or(file_name, |(stem, _)| stem);
    wave_number(stem) == Some(sample.number) && stem[3..].trim().eq_ignore_ascii_case(sample.name.trim())
}

/// Whether the machine whose patch part is `part` holds `copy`'s work: each of the copy's slots
/// with its body, its edit buffer (the edited mark aside), and each of its samples under its OS
/// name (at any number: a rebuild may have given it another).
fn holds_work(part: &PatchPart, copy: &WorkCopy) -> bool {
    copy.slots.iter().all(|(slot, body)| part.slots.iter().any(|(n, b)| n == slot && b == body))
        && part.edit_buffer[1..] == copy.edit_buffer[1..]
        && copy.samples.iter().all(|f| f.os_name.is_empty() || part.samples.iter().any(|s| s.name == f.os_name))
}

/// The files a flow request sent, by name, kept with the job until its reply says which sample
/// each became. Not `Debug`-printed byte by byte.
#[derive(Default)]
pub struct SentFiles(Vec<AudioFile>);

impl std::fmt::Debug for SentFiles {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SentFiles({} files)", self.0.len())
    }
}

impl SentFiles {
    /// The audio files of an import, as sent. Files over [`MAX_SAMPLE_FILE`] are left out.
    #[must_use]
    pub fn new(files: Vec<AudioFile>) -> Self {
        Self(files.into_iter().filter(|f| f.bytes.len() as u64 <= MAX_SAMPLE_FILE).collect())
    }

    /// The audio files in the `Wave` folder of a preset or project folder (the ones the flows
    /// import), named by the last part of their path, as the flows report and number them.
    #[must_use]
    pub fn from_folder(files: &[ProjectFile]) -> Self {
        Self(
            files
                .iter()
                .filter_map(|f| {
                    let (dir, name) = f.path.rsplit_once('/')?;
                    let in_wave = dir.rsplit('/').next().is_some_and(|d| d.eq_ignore_ascii_case("wave"));
                    let audio = name
                        .rsplit_once('.')
                        .is_some_and(|(_, ext)| ["wav", "aif", "aiff"].iter().any(|x| ext.eq_ignore_ascii_case(x)));
                    (in_wave && audio && f.bytes.len() as u64 <= MAX_SAMPLE_FILE)
                        .then(|| AudioFile { name: name.to_owned(), bytes: f.bytes.clone() })
                })
                .collect(),
        )
    }

    /// The first file named `name`; a second file of the same name is noted and passed over.
    fn named(&self, name: &str) -> Option<&AudioFile> {
        let mut matching = self.0.iter().filter(|f| f.name == name);
        let first = matching.next();
        if cfg!(any(debug_assertions, feature = "profiling")) && matching.next().is_some() {
            log::warn!("VXT Emulator: two imported files are named {name}; the first is kept in the work copy");
        }
        first
    }
}

/// Keep the file of each sample an import or a preset load imported (paired by file name).
pub fn keep_imported(store: &mut SampleStore, waves: &[ImportedWave], sent: &SentFiles) {
    for w in waves {
        if let Some(file) = sent.named(&w.file) {
            store.insert(w.number, &w.name, &file.name, file.bytes.clone());
        }
    }
}

/// Keep the file of each sample a project load put in sample RAM (`loaded`, by the numbers the
/// folder's file names give, which a project load keeps). The OS's names are taken at the next
/// prune.
pub fn keep_project(store: &mut SampleStore, loaded: &[u16], sent: &SentFiles) {
    for &number in loaded {
        let mut matching = sent.0.iter().filter(|f| wave_number(&f.name) == Some(number));
        if let Some(file) = matching.next() {
            if cfg!(any(debug_assertions, feature = "profiling")) && matching.next().is_some() {
                log::warn!(
                    "VXT Emulator: two project files are numbered {number:03}; the first is kept in the work copy"
                );
            }
            store.insert(number, "", &file.name, file.bytes.clone());
        }
    }
}

/// The wave number a project folder's file name starts with (`226 Pad.wav`), as the OS reads it.
fn wave_number(name: &str) -> Option<u16> {
    let digits = name.get(..3)?;
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok().filter(|n| *n >= 1)
}

/// The samples section of the last store encoded, and the base64 of its tail.
#[derive(Default)]
struct SectionCache {
    /// The store generation `section` was encoded from.
    generation: Option<u64>,
    section: Vec<u8>,
    /// The base64 of `section` from a byte offset (0 to 2) on, for that offset.
    tail: Option<(usize, String)>,
}

impl SectionCache {
    /// The base64 text of `head` followed by the section. Base64 works in three-byte groups, so
    /// the text is the head's whole groups, one group across the join, and the section's tail
    /// from where that group ends: only the tail is long, and it is reused while the head's
    /// length modulo three stays the same.
    fn join(&mut self, head: &[u8]) -> String {
        let whole = head.len() - head.len() % 3;
        let skip = ((3 - head.len() % 3) % 3).min(self.section.len());
        if self.tail.as_ref().is_none_or(|(at, _)| *at != skip) {
            self.tail = Some((skip, encode_base64(&self.section[skip..])));
        }
        let tail = self.tail.as_ref().map_or("", |(_, t)| t.as_str());
        let mut across = head[whole..].to_vec();
        across.extend_from_slice(&self.section[..skip]);
        let (head, across) = (encode_base64(&head[..whole]), encode_base64(&across));
        let mut out = String::with_capacity(head.len() + across.len() + tail.len());
        out.push_str(&head);
        out.push_str(&across);
        out.push_str(tail);
        out
    }
}

/// The work copy's state, held by the hub: the store, the saved text, the pin, and the copy the
/// host loaded.
#[derive(Default)]
pub struct WorkCopyState {
    store: Mutex<SampleStore>,
    /// The text the field saves; shared, so a save takes it without copying.
    text: Mutex<Arc<String>>,
    pinned: AtomicBool,
    /// Bumped by every clear and load: a refresh that began before keeps nothing.
    epoch: AtomicU64,
    /// The copy the host loaded, for the rebuild.
    offered: Mutex<Option<WorkCopy>>,
    /// Why the text the host loaded could not be read.
    error: Mutex<Option<String>>,
    section: Mutex<SectionCache>,
    /// The samples the OS listed at the last refresh, for SOUNDS (shared, so a frame takes it
    /// without copying).
    listed: Mutex<Arc<Vec<UserSample>>>,
    /// Where the rebuild after a host load stands, and its note.
    rebuild: Mutex<Rebuild>,
    /// The samples read back from the internal disk, or flagged.
    read_back: Mutex<HubReadBack>,
    /// Set by a `machine-state` set that is the running engine's state again: the `work-copy`
    /// set that follows it changes nothing (see `MachineState::set`).
    same_load: AtomicBool,
    /// Whether the last host load (not a set of the running state again) had no machine state.
    last_load_empty: AtomicBool,
    /// The host load's turn: held through each `machine-state` and `work-copy` set and through
    /// the refresher's [`Hub::settle_empty_repeat`], so no two of them interleave. It holds when
    /// an empty state was set again while the empty load before it rebuilds its copy: the
    /// `work-copy` set that follows claims it first thing and says whether it is the same load
    /// (see `MachineState::set`); if none comes, the refresher does.
    load_turn: Mutex<Option<Instant>>,
    /// When a host load that brought a machine state was set; cleared by the `work-copy` set that
    /// brings its copy. A project saved without a copy (by an older version, or before anything
    /// changed) gets one at the first quiet moment (see [`Hub::want_missing_copy`]).
    copy_missing: Mutex<Option<Instant>>,
    #[cfg(test)]
    record_encodes: AtomicU64,
    #[cfg(test)]
    section_encodes: AtomicU64,
    /// How often the pin went from set to clear.
    #[cfg(test)]
    unpins: AtomicU64,
}

impl WorkCopyState {
    /// The saved text (empty for no copy). Only clones a pointer.
    #[must_use]
    pub fn text(&self) -> Arc<String> {
        Arc::clone(&lock(&self.text))
    }

    /// Read before a refresh asks for the machine; given back to [`refreshed`](Self::refreshed).
    #[must_use]
    pub fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    /// Whether the `machine-state` set just made was the running engine's state again.
    pub(crate) fn note_same_load(&self, same: bool) {
        self.same_load.store(same, Ordering::Release);
    }

    /// Whether the `machine-state` set before was the running state set again (see
    /// [`WorkCopyState::note_same_load`]); the `work-copy` set that follows passes it over.
    pub(crate) fn is_same_load(&self) -> bool {
        self.same_load.load(Ordering::Acquire)
    }

    /// Whether the host load being set has no machine state.
    pub(crate) fn note_load_empty(&self, empty: bool) {
        self.last_load_empty.store(empty, Ordering::Release);
    }

    /// Take the host load's turn (see `load_turn`): held until the guard drops. It holds when an
    /// empty state set again waits for its copy.
    pub(crate) fn load_turn(&self) -> MutexGuard<'_, Option<Instant>> {
        lock(&self.load_turn)
    }

    /// Whether the copy the host loaded holds the same work as `copy` (see [`same_work`]).
    fn offered_is(&self, copy: &WorkCopy) -> bool {
        lock(&self.offered).as_ref().is_some_and(|offered| same_work(offered, copy))
    }

    /// Whether the host load being set brought a machine state but (so far) no copy.
    pub(crate) fn note_copy_missing(&self, missing: bool) {
        *lock(&self.copy_missing) = missing.then(Instant::now);
    }

    pub(crate) fn pinned(&self) -> bool {
        self.pinned.load(Ordering::Acquire)
    }

    pub(crate) fn pin(&self, pinned: bool) {
        #[cfg(test)]
        if !pinned && self.pinned() {
            self.unpins.fetch_add(1, Ordering::Relaxed);
        }
        self.pinned.store(pinned, Ordering::Release);
    }

    pub(crate) fn with_store<R>(&self, f: impl FnOnce(&mut SampleStore) -> R) -> R {
        f(&mut lock(&self.store))
    }

    pub(crate) fn offered(&self) -> Option<WorkCopy> {
        lock(&self.offered).clone()
    }

    /// The saved text decoded: the copy the refresher last kept, or the host's, with its samples.
    /// `None` for no copy, and for text that could not be read (kept as it is, see
    /// [`keep_unreadable`](Self::keep_unreadable)).
    fn saved_copy(&self) -> Option<WorkCopy> {
        if self.error().is_some() {
            return None;
        }
        let text = self.text();
        if text.trim().is_empty() {
            return None;
        }
        WorkCopy::decode(&decode_base64(&text).ok()?).ok()
    }

    /// The copy the host loaded, with the epoch of its load (read together: a load sets both
    /// under the copy's lock).
    fn offered_at(&self) -> Option<(WorkCopy, u64)> {
        let offered = lock(&self.offered);
        offered.clone().map(|copy| (copy, self.epoch()))
    }

    pub(crate) fn error(&self) -> Option<String> {
        lock(&self.error).clone()
    }

    /// The samples the OS listed at the last refresh (none before the first, and after a clear or
    /// a load).
    pub(crate) fn listed(&self) -> Arc<Vec<UserSample>> {
        Arc::clone(&lock(&self.listed))
    }

    /// No copy and no files: what Reset to factory and an empty field leave.
    pub(crate) fn clear(&self) {
        self.reset(String::new(), None, false);
    }

    /// `text` saved as it is, with no copy read from it and no files, `error` for why, pinned as
    /// `pin` says. The pin is set before the epoch moves, so a copy kept pinned is never unpinned
    /// on the way; all under the copy's lock, as a load, so a refresh that unpins a copy whose
    /// work is back cannot unpin another.
    fn reset(&self, text: String, error: Option<String>, pin: bool) {
        let mut offered = lock(&self.offered);
        self.pin(pin);
        self.epoch.fetch_add(1, Ordering::AcqRel);
        lock(&self.store).replace(Vec::new());
        *lock(&self.listed) = Arc::default();
        *lock(&self.text) = Arc::new(text);
        *offered = None;
        *lock(&self.error) = error;
    }

    /// The host loaded `copy`: its samples become the store, and it is kept for the rebuild;
    /// pinned when the refresher must leave it (a rebuild may be due, `due`, or the copy was saved
    /// pinned). Pinned before the epoch moves, so no refresh that reads the new epoch writes over
    /// it; all under the copy's lock (see [`clear`](Self::clear)).
    pub(crate) fn offer(&self, copy: WorkCopy, due: bool) {
        let mut offered = lock(&self.offered);
        self.pin(due || copy.pinned);
        self.epoch.fetch_add(1, Ordering::AcqRel);
        lock(&self.store).replace(copy.samples.clone());
        *lock(&self.listed) = Arc::default();
        *offered = Some(copy);
        *lock(&self.error) = None;
    }

    /// A rebuild of `copy` (loaded at `epoch`) is under way: until it brings everything back, the
    /// saved text says the copy is pinned, so the pin holds when the project is opened again
    /// whatever delta the session saves. Encodes the whole copy: on the refresher, never on a host
    /// callback. Nothing is written when the copy was saved pinned already, or after a clear or a
    /// load since `epoch`.
    fn persist_pin(&self, copy: &WorkCopy, epoch: u64) {
        if copy.pinned {
            return;
        }
        let head = WorkCopy {
            current_patch: copy.current_patch,
            edit_buffer: copy.edit_buffer,
            edited: copy.edited,
            project_saved: copy.project_saved,
            pinned: true,
            slots: copy.slots.clone(),
            samples: Vec::new(),
        };
        let mut bytes = head.encode_patch_part();
        bytes.extend_from_slice(&encode_samples(&copy.samples));
        let text = Arc::new(encode_base64(&bytes));
        let mut offered = lock(&self.offered);
        let mut saved = lock(&self.text);
        if self.epoch() != epoch || !self.pinned() {
            return;
        }
        *saved = text;
        if let Some(offered) = offered.as_mut() {
            offered.pinned = true;
        }
    }

    /// Whether the work of the pinned copy is back in the machine (see [`holds_work`]), read at
    /// `epoch`, with no rebuild due or running: then it is unpinned, and the refresh writes the
    /// machine's copy. Under the copy's lock, so a load or a clear since `epoch` is seen.
    fn unpin_if_back(&self, part: &PatchPart, epoch: u64) -> bool {
        if !matches!(lock(&self.rebuild).phase, Phase::Idle) {
            return false;
        }
        let offered = lock(&self.offered);
        if self.epoch() != epoch || self.error().is_some() {
            return false;
        }
        if !offered.as_ref().is_some_and(|copy| holds_work(part, copy)) {
            return false;
        }
        self.pin(false);
        true
    }

    /// Text the host loaded, saved again as given.
    fn keep_text(&self, text: String) {
        *lock(&self.text) = Arc::new(text);
    }

    /// The host's text could not be read: kept as it is, with why. A later version is pinned.
    fn keep_unreadable(&self, text: String, error: &str, pin: bool) {
        self.reset(text, Some(error.to_owned()), pin);
    }

    /// After a capture: with the V-Synth OS's patch part, prune the store to its samples and make
    /// the record the saved text, unless the copy is pinned or was cleared or loaded since
    /// `epoch`. Runs on the refresher, never on a host callback. Returns whether the text changed.
    pub(crate) fn refreshed(&self, part: Option<&PatchPart>, vsynth: bool, epoch: u64) -> bool {
        let Some(part) = part.filter(|_| vsynth) else { return false };
        {
            // What the OS lists, for SOUNDS, even while the copy is pinned. The epoch is checked
            // under the list's lock: a clear or load bumps it before it empties the list.
            let mut listed = lock(&self.listed);
            if self.epoch() != epoch {
                return false;
            }
            *listed = Arc::new(part.samples.clone());
        }
        if self.pinned() && !self.unpin_if_back(part, epoch) {
            return false;
        }
        let head = WorkCopy {
            current_patch: part.current_patch,
            edit_buffer: part.edit_buffer,
            edited: part.edited,
            project_saved: part.project_saved,
            pinned: false,
            slots: part.slots.clone(),
            samples: Vec::new(),
        }
        .encode_patch_part();
        let mut section = lock(&self.section);
        {
            let mut store = lock(&self.store);
            store.prune(&part.samples);
            if section.generation != Some(store.generation()) {
                section.section = encode_samples(&store.files);
                section.generation = Some(store.generation());
                section.tail = None;
                #[cfg(test)]
                self.section_encodes.fetch_add(1, Ordering::Relaxed);
            }
        }
        let text = Arc::new(section.join(&head));
        drop(section);
        #[cfg(test)]
        self.record_encodes.fetch_add(1, Ordering::Relaxed);
        let mut saved = lock(&self.text);
        // Checked again under the text's lock: a clear or load between keeps its text.
        if self.pinned() || self.epoch() != epoch {
            return false;
        }
        *saved = text;
        true
    }

    #[cfg(test)]
    pub(crate) fn record_encodes(&self) -> u64 {
        self.record_encodes.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn section_encodes(&self) -> u64 {
        self.section_encodes.load(Ordering::Relaxed)
    }
}

/// Where the rebuild after a host load, or after a V-Card switch back to the V-Synth, stands. See
/// the module docs.
#[derive(Debug, Default)]
enum Phase {
    /// No rebuild is due.
    #[default]
    Idle,
    /// The host set a saved state; the engine start it brings has not begun (no engine runs: the
    /// plugin's activation starts it).
    Loaded,
    /// The first start after the host load, or a switch back to the V-Synth with a copy to rebuild
    /// (see [`Rebuild::switched`]): the engine of this generation. The decision waits for its
    /// restore report, and for the copy.
    Started(u64),
    /// The rebuild was sent to the engine of `generation`; `reason` is why the delta was not used
    /// (or that a V-Card switch brought the V-Synth back).
    /// `samples` are the copy's samples, (saved number, OS name), to move their files by.
    Running { generation: u64, reason: String, samples: Vec<(u16, String)> },
}

/// The rebuild's phase and the note of its outcome, for the engine of a generation.
#[derive(Debug, Default)]
struct Rebuild {
    phase: Phase,
    /// Whether the phase was set by a V-Card switch back to the V-Synth, not by a host load: the
    /// rebuild's note says so instead of why the delta was not used.
    switched: bool,
    note: Option<(u64, String)>,
}

/// The read-back run by the hub: [`ReadBack`], and the samples asked for, oldest first, which the
/// disk's answers come back for in order.
#[derive(Debug, Default)]
struct HubReadBack {
    generation: u64,
    read_back: ReadBack,
    asked: VecDeque<UserSample>,
}

impl HubReadBack {
    fn sync(&mut self, generation: u64) {
        if generation != self.generation {
            *self = Self { generation, ..Self::default() };
            self.read_back.sync(generation);
        }
    }
}

/// Why the delta was not used, for the rebuild's note, when the project had none.
const NO_DELTA: &str = "the project had no saved machine state";

/// Why the rebuild runs, for its note, after a V-Card switch back to the V-Synth.
const SWITCHED: &str = "the V-Synth was started again after a V-Card switch";

/// The note of a start that did not use its delta: why.
fn fresh_note(report: &RestoreReport) -> String {
    match report {
        RestoreReport::Fresh(reason) => format!("Saved state not used: {reason}. Started fresh."),
        _ => String::new(),
    }
}

impl Hub {
    /// The host set a saved state: the engine start it brings may rebuild the work.
    pub(crate) fn note_host_load(&self) {
        let mut rebuild = lock(&self.work.rebuild);
        rebuild.phase = Phase::Loaded;
        rebuild.switched = false;
    }

    /// The host's state is set. When an engine runs and was not restarted for it (it runs that
    /// state already, or there was none and it runs the right card), no start came of the load,
    /// and nothing is rebuilt.
    pub(crate) fn host_load_set(&self) {
        let running = self.has_engine();
        let mut rebuild = lock(&self.work.rebuild);
        if running && matches!(rebuild.phase, Phase::Loaded) {
            rebuild.phase = Phase::Idle;
        }
    }

    /// The engine of `generation` was started on `card`, for `why`. A start for the host while the
    /// load's decision is still to come is the load's start. So is one while a rebuild runs: its
    /// engine went before the rebuild's answer came (released after a long deactivation, or
    /// replaced), so the rebuild did not finish, and the new engine decides again from the offered
    /// copy. A finished rebuild has left the phase idle, so it is not run again. A V-Card switch to
    /// the V-Synth is a start that rebuilds too, when the saved copy decodes: the copy is offered
    /// and pinned, as a host load's is, and decided once the engine is ready. Any other start ends
    /// the chance of a rebuild; a switch away from the V-Synth while its rebuild runs leaves the
    /// copy pinned. A start a newer one has replaced records nothing (two starts finishing out of
    /// order): the phase follows the newest engine. Checked under the phase's lock, and a start
    /// records only after its generation is bumped, so the newer start's record always comes
    /// after this check. The card's own restore is armed here too ([`Hub::card_started`]).
    pub(crate) fn work_started(&self, generation: u64, card: CardMode, why: Start) {
        // Decoded before the phase's lock: a copy with its samples can take a while.
        let switched = if why == Start::Card && card == CardMode::VSynth { self.work.saved_copy() } else { None };
        let mut rebuild = lock(&self.work.rebuild);
        if generation != self.generation() {
            return;
        }
        rebuild.phase = match (&rebuild.phase, why) {
            _ if switched.is_some() => Phase::Started(generation),
            (Phase::Loaded | Phase::Started(_) | Phase::Running { .. }, Start::Host) => Phase::Started(generation),
            _ => Phase::Idle,
        };
        rebuild.switched = switched.is_some();
        // Offered under the phase's lock, as `offer_work_copy` reads the phase: the copy is pinned
        // before any refresh of the fresh V-Synth can replace it.
        if let Some(copy) = switched {
            self.work.offer(copy, true);
        }
        drop(rebuild);
        self.card_started(generation, card, why);
        // Only a host load's start applies a saved preset: a card, a package or a reset never does
        // (they bring their own patches).
        if why != Start::Host {
            self.cancel_preset();
        }
    }

    /// The host loaded a work copy: its samples become the sample store, and it is kept for the
    /// rebuild ([`Hub::offered_work_copy`]). Pinned when a host load's start is still to decide,
    /// so no refresh of the fresh boot replaces it; otherwise unpinned.
    pub fn offer_work_copy(&self, copy: WorkCopy) {
        let rebuild = lock(&self.work.rebuild);
        let due = matches!(rebuild.phase, Phase::Loaded | Phase::Started(_));
        self.work.offer(copy, due);
    }

    /// Whether the rebuild of a copy the host gave is still to be decided or to finish: a host
    /// load's start has not reported yet (or not begun), or the rebuild runs and has not answered,
    /// and the copy is kept from the refresher for it. Meanwhile no capture is kept (see
    /// `Hub::keep_capture`): the host's delta stays the saved one and the next start's, so a start
    /// after the engine went mid-rebuild, or a reopen, is fresh again and rebuilds. It ends with
    /// the decision, the rebuild's answer ([`Hub::finish_rebuild`]), a rebuild that could not be
    /// sent, and any start that does not rebuild: a switch to a V-Card, a package, a reset. A
    /// switch back to the V-Synth with a copy to rebuild starts it again (see
    /// [`Hub::work_started`]).
    pub(crate) fn rebuild_pending(&self) -> bool {
        matches!(lock(&self.work.rebuild).phase, Phase::Loaded | Phase::Started(_) | Phase::Running { .. }) && self.work.pinned()
    }

    /// Whether the running engine is the start of the last host load, which had no machine state,
    /// and the rebuild of its copy is still pending: a host that sets an empty state again (some
    /// set it twice) sets the state this engine runs, and must not knock its rebuild back.
    pub(crate) fn rebuilds_empty_load(&self) -> bool {
        self.work.last_load_empty.load(Ordering::Acquire)
            && self.has_engine()
            && self.saved.runs_fresh_boot()
            && self.rebuild_pending()
    }

    /// Whether a host load is being set and the engine start it brings has not begun: the engine
    /// running now is the one it replaces. From the `machine-state` set's start until that start
    /// records itself ([`Hub::work_started`], after the generation moved) or the set ends with the
    /// engine it found still running ([`Hub::host_load_set`]).
    pub(crate) fn host_load_starting(&self) -> bool {
        matches!(lock(&self.work.rebuild).phase, Phase::Loaded)
    }

    /// Make the phase wait for the engine of `generation` (tests only).
    #[cfg(test)]
    pub(crate) fn force_started(&self, generation: u64) {
        lock(&self.work.rebuild).phase = Phase::Started(generation);
    }

    /// After a capture by an engine running `card`: keep the patch part as the work copy (see
    /// `WorkCopyState::refreshed`). Runs on the refresher, never on a host callback. A capture
    /// that replaced the copy before the host's arrived ends the chance of a rebuild.
    pub(crate) fn keep_work_copy(&self, part: Option<&PatchPart>, card: CardMode, epoch: u64) -> bool {
        let kept = self.work.refreshed(part, card == CardMode::VSynth, epoch);
        if kept {
            let mut rebuild = lock(&self.work.rebuild);
            if matches!(rebuild.phase, Phase::Started(_)) {
                rebuild.phase = Phase::Idle;
            }
        }
        kept
    }

    /// The copy to rebuild now, once: the first engine start after a host load is ready, did not
    /// use its delta (or had none), runs the V-Synth OS, and the host's copy decodes. A restored
    /// delta unpins the copy, unless it was saved pinned; a damaged copy is ignored with a note.
    /// Waits (returns `None`) while the engine starts and while the copy has not arrived. A copy
    /// to rebuild is pinned in the saved text first.
    pub(crate) fn rebuild_due(&self) -> Option<WorkCopy> {
        self.rebuild_due_from(self.engine_view())
    }

    /// [`Hub::rebuild_due`] for the engine running now, with `report` (`None` before it is ready)
    /// and `card` given.
    #[cfg(test)]
    pub(crate) fn rebuild_due_with(&self, report: Option<RestoreReport>, card: Option<CardMode>) -> Option<WorkCopy> {
        self.rebuild_due_from(EngineView { generation: self.generation(), card, report })
    }

    /// [`Hub::rebuild_due`] from `view`, one engine's generation, card and report read together.
    /// Only the engine the phase waits for decides: a report of another engine (the one a restart
    /// replaced, or the one after it) decides nothing.
    pub(crate) fn rebuild_due_from(&self, view: EngineView) -> Option<WorkCopy> {
        let EngineView { generation, card, report } = view;
        let mut rebuild = lock(&self.work.rebuild);
        // The phase waits for an engine a newer one replaced: its report never comes. The newer
        // engine, once ready, ends the wait without a rebuild (only the load's own start may
        // rebuild), so refreshes are kept again; a delta it restored wins, as at a decision. One
        // that did not restore leaves the copy pinned, and pinned in the saved text too, as a
        // decision to rebuild does: the refreshes kept from now on read a machine without the
        // work, and a later restore of their delta must not unpin the copy and let it be
        // overwritten. (Since `work_started` ignores a replaced engine's start, only a safety net.)
        if let Phase::Started(g) = rebuild.phase
            && generation > g
            && let Some(report) = &report
        {
            rebuild.phase = Phase::Idle;
            if matches!(report, RestoreReport::Restored) {
                self.unpin_restored();
            } else if self.work.pinned() {
                drop(rebuild);
                if let Some((copy, epoch)) = self.work.offered_at() {
                    self.work.persist_pin(&copy, epoch);
                }
            }
            return None;
        }
        if !matches!(rebuild.phase, Phase::Started(g) if g == generation) {
            return None;
        }
        let report = report?;
        if card != Some(CardMode::VSynth) {
            // A card OS has no V-Synth work to rebuild; the copy, if pinned, stays the project's.
            rebuild.phase = Phase::Idle;
            return None;
        }
        let reason = match &report {
            _ if rebuild.switched => SWITCHED.to_owned(),
            RestoreReport::Restored => {
                rebuild.phase = Phase::Idle;
                // The delta wins: the refresher writes the copy again. A copy saved pinned stays
                // pinned (an earlier rebuild of it did not bring everything back) until its work
                // is back; so does a copy of a later version: this build cannot read it.
                self.unpin_restored();
                return None;
            }
            RestoreReport::Fresh(reason) => reason.clone(),
            RestoreReport::NotRequested => NO_DELTA.to_owned(),
        };
        if let Some(error) = self.work.error() {
            rebuild.phase = Phase::Idle;
            let kept = if self.work.pinned() { "it is kept as it is" } else { "it is not kept" };
            let note = format!("{} Your work could not be rebuilt: its saved copy could not be read ({error}); {kept}.", fresh_note(&report));
            rebuild.note = Some((generation, note.trim_start().to_owned()));
            return None;
        }
        let (copy, epoch) = self.work.offered_at()?;
        let samples = copy.samples.iter().map(|f| (f.number, f.os_name.clone())).collect();
        rebuild.phase = Phase::Running { generation, reason, samples };
        drop(rebuild);
        // Pinned in the saved text from here on, until the rebuild brings everything back: a
        // rebuild that fails, stops part way or never ends leaves the copy pinned in the project.
        self.work.persist_pin(&copy, epoch);
        Some(copy)
    }

    /// The delta restored: unpin the copy, unless it was saved pinned or cannot be read.
    fn unpin_restored(&self) {
        if self.work.error().is_none() && !self.work.offered().is_some_and(|c| c.pinned) {
            self.work.pin(false);
        }
    }

    /// The rebuild's answer: a rebuild that brought everything back unpins the copy, so the
    /// refresher writes the rebuilt work again; anything less keeps it. Notes what happened.
    pub(crate) fn finish_rebuild(&self, result: FlowResult) {
        let mut rebuild = lock(&self.work.rebuild);
        let Phase::Running { generation, reason, samples } = std::mem::take(&mut rebuild.phase) else { return };
        let note = match result {
            Ok(FlowReply::WorkRestored(done)) => {
                let mut note =
                    format!("Rebuilt your work from its saved copy: {} patches, {} samples ({reason}).", done.patches, done.samples);
                if cfg!(any(debug_assertions, feature = "profiling")) {
                    for (file, why) in &done.failed {
                        log::warn!("VXT Emulator: the work copy's sample {file} could not be rebuilt: {why}");
                    }
                    if let Some(e) = &done.save_error {
                        log::warn!("VXT Emulator: the rebuilt work could not be saved on the internal disk: {e}");
                    }
                }
                // The files follow the samples to the numbers and names the OS gave them, before the
                // copy is written again from the store: under the copy's the next refresh would
                // drop them.
                let moves: Vec<(u16, &str, u16, &str)> = done
                    .restored
                    .iter()
                    .filter_map(|r| {
                        let (_, name) = samples.iter().find(|(n, _)| *n == r.saved)?;
                        (r.number != r.saved || r.name != *name).then_some((r.saved, name.as_str(), r.number, r.name.as_str()))
                    })
                    .collect();
                self.with_sample_store(|store| store.renumber(&moves));
                // The preset's slots and edit buffer follow the same numbers (see `preset`).
                let preset_moves = done.restored.iter().filter(|r| r.number != r.saved).map(|r| (r.saved, r.number)).collect();
                self.note_rebuild_moves(preset_moves);
                if done.failed.is_empty() {
                    self.work.pin(false);
                    self.saved.note_change(crate::state::Change::Other);
                } else {
                    let _ = write!(note, " {} samples could not be rebuilt; the saved copy is kept.", done.failed.len());
                }
                note
            }
            other => {
                let why = match other {
                    Err(e) => e.to_string(),
                    Ok(reply) => format!("unexpected answer {reply:?}"),
                };
                if cfg!(any(debug_assertions, feature = "profiling")) {
                    log::warn!("VXT Emulator: the work copy could not be rebuilt: {why}");
                }
                format!("Saved state not used: {reason}. Your work could not be rebuilt from its saved copy ({why}); the saved copy is kept.")
            }
        };
        rebuild.note = Some((generation, note));
    }

    /// The rebuild's note for the running engine, if it has one.
    pub(crate) fn rebuild_note(&self) -> Option<String> {
        let generation = self.generation();
        lock(&self.work.rebuild).note.as_ref().filter(|(g, _)| *g == generation).map(|(_, note)| note.clone())
    }

    /// Why the saved state was not used and what was rebuilt, as a line for the editor; `None`
    /// when it was used or none was given and nothing was rebuilt.
    #[must_use]
    pub fn restore_note(&self) -> Option<String> {
        self.restore_note_with(self.engine_restore_report())
    }

    /// [`Hub::restore_note`] with the engine's restore report.
    pub(crate) fn restore_note_with(&self, report: Option<RestoreReport>) -> Option<String> {
        let report = report?;
        if let Some(note) = self.rebuild_note() {
            return Some(note);
        }
        let generation = self.generation();
        let rebuilding = matches!(lock(&self.work.rebuild).phase, Phase::Running { generation: g, .. } if g == generation);
        let mut note = fresh_note(&report);
        let mut add = |line: &str| {
            if !note.is_empty() {
                note.push(' ');
            }
            note.push_str(line);
        };
        if rebuilding {
            add("Rebuilding your work from its saved copy\u{2026}");
        }
        if let Some(card) = self.card_restore_note() {
            add(&card);
        }
        (!note.is_empty()).then_some(note)
    }

    /// The refresher's work on the copy, each tick (at `now`): the rebuild (send it once due, take
    /// its answer), then the read-back. Never on a host callback.
    pub(crate) fn tend_work_copy(&self, now: Instant) {
        self.want_missing_copy(now);
        if !self.take_rebuild_answer()
            && let Some(copy) = self.rebuild_due()
        {
            self.send_rebuild(copy);
        }
        self.tend_read_back(now);
    }

    /// An empty state set again while the load before it rebuilds its copy, with no `work-copy`
    /// set after it once [`LOAD_FIELDS`] passed at `now` (a project saved before that field
    /// existed): another preset's, with no copy, so it takes effect as `WorkCopyField::set` would
    /// let it. The refresher calls it each tick, parked or not.
    pub(crate) fn settle_empty_repeat(&self, now: Instant) {
        // The turn is held through the load: a `work-copy` set that claims the record, or a new
        // `machine-state` set, comes before (and the record is gone or new) or after (and finds
        // this load done).
        let mut turn = self.work.load_turn();
        if turn.is_some_and(|set| now.saturating_duration_since(set) >= LOAD_FIELDS) {
            *turn = None;
            self.load_machine_state_keeping_preset(Ok(Vec::new()), true);
            self.restamp_pending_preset();
        }
    }

    /// A host load brought a machine state and no copy (none, an empty one): once the load's
    /// engine runs and the load is [`LOAD_FIELDS`] old at `now`, log a change, so the next capture
    /// writes the copy of the machine's work. Not before: the copy's field is set after the
    /// state's, in the same call, and until then the copy is only not set yet. Nothing else would
    /// capture: the user may change nothing.
    pub(crate) fn want_missing_copy(&self, now: Instant) {
        if self.host_load_starting() {
            return;
        }
        let due = {
            let mut missing = lock(&self.work.copy_missing);
            let due = missing.is_some_and(|set| now.saturating_duration_since(set) >= LOAD_FIELDS);
            if due {
                *missing = None;
            }
            due
        };
        if due {
            self.saved.note_change(crate::state::Change::Other);
        }
    }

    /// While a rebuild runs, take its answer if it came, and finish the rebuild with it
    /// ([`Hub::finish_rebuild`]). Only an answer of the engine running now is taken (see
    /// [`Hub::take_flow`]). Whether a rebuild was running. The refresher's tend calls it, and so
    /// does a release after a long deactivation, before its refresh: the refresher does not tend
    /// while the plugin is parked.
    pub(crate) fn take_rebuild_answer(&self) -> bool {
        if !matches!(lock(&self.work.rebuild).phase, Phase::Running { .. }) {
            return false;
        }
        if let Some(result) = self.take_flow(Owner::Hub) {
            self.finish_rebuild(result);
        }
        true
    }

    /// Send the rebuild [`Hub::rebuild_due`] decided, to the engine it was decided for. With that
    /// engine gone (or another one running) nothing is sent and the rebuild ends: the copy stays
    /// pinned, for a later load. Whether it was sent.
    pub(crate) fn send_rebuild(&self, copy: WorkCopy) -> bool {
        let Phase::Running { generation: decided, .. } = lock(&self.work.rebuild).phase else { return false };
        if self.send_flow(Owner::Hub, Some(decided), None, FlowRequest::RestoreWork(Box::new(copy))).is_some() {
            return true;
        }
        let mut rebuild = lock(&self.work.rebuild);
        if matches!(rebuild.phase, Phase::Running { generation, .. } if generation == decided) {
            rebuild.phase = Phase::Idle;
        }
        false
    }

    /// One read-back round: take the disk's answers, then ask for the next sample when the synth
    /// is idle (the V-Synth OS ready, no flow, no card operation) and the user quiet (see
    /// [`Hub::read_back_gate`]).
    fn tend_read_back(&self, now: Instant) {
        let idle = self.engine_card() == Some(CardMode::VSynth)
            && self.engine_ready()
            && !self.flow_busy()
            && !self.pc_card_status().busy;
        self.read_back_step(self.read_back_gate(idle, now), || self.take_disk(Owner::Hub), |number, generation| {
            self.send_disk(Owner::Hub, Some(generation), DiskRequest::ReadProjectWave { number }).is_some()
        });
    }

    /// Whether a sample may be read back now, with the synth `idle`: a read-back copies the whole
    /// internal disk on the emulation thread, so it waits for the user to stop playing and using
    /// the panel, as a refresh does (`SavedState::is_quiet`). Unlike a refresh, it never runs for
    /// having waited long.
    pub(crate) fn read_back_gate(&self, idle: bool, now: Instant) -> bool {
        idle && self.saved.is_quiet(now)
    }

    /// A read-back round with `take` for the disk's next answer and `send` to ask the engine of a
    /// generation for a sample's WAV, asking only when `ready` (see [`ReadBack`]). The request
    /// goes only to the engine the round was decided for: one that replaced it gets none.
    pub(crate) fn read_back_step(
        &self,
        ready: bool,
        mut take: impl FnMut() -> Option<DiskResult>,
        send: impl FnOnce(u16, u64) -> bool,
    ) {
        let mut state = lock(&self.work.read_back);
        state.sync(self.generation());
        while !state.asked.is_empty()
            && let Some(result) = take()
        {
            let Some(sample) = state.asked.pop_front() else { break };
            let file = match result {
                Ok(DiskReply::ProjectWave(file)) => file,
                Ok(other) => {
                    if cfg!(any(debug_assertions, feature = "profiling")) {
                        log::warn!(
                            "VXT Emulator: unexpected answer to the read-back of sample {}: {other:?}",
                            sample.number
                        );
                    }
                    None
                }
                Err(e) => {
                    if cfg!(any(debug_assertions, feature = "profiling")) {
                        log::info!(
                            "VXT Emulator: sample {} could not be read from the internal disk ({e})",
                            sample.number
                        );
                    }
                    None
                }
            };
            let read_back = &mut state.read_back;
            self.with_sample_store(|store| read_back.answered(store, &sample, file));
        }
        if !ready || state.read_back.is_waiting() {
            return;
        }
        let listed = self.listed_samples();
        let read_back = &state.read_back;
        let Some(sample) = self.with_sample_store(|store| read_back.next(&listed, store).cloned()) else { return };
        if send(sample.number, state.generation) {
            state.read_back.asking(sample.number);
            state.asked.push_back(sample);
        }
    }

    /// The samples SOUNDS flags `not in the saved copy` (see [`ReadBack::flagged`]).
    pub(crate) fn flagged_samples(&self) -> Vec<UserSample> {
        let listed = self.listed_samples();
        let state = lock(&self.work.read_back);
        self.with_sample_store(|store| state.read_back.flagged(&listed, store).into_iter().cloned().collect())
    }
}

/// The persisted `work-copy` field: base64 text of the work copy (empty for none). See the
/// module docs.
pub struct WorkCopyField {
    hub: Arc<Hub>,
}

impl WorkCopyField {
    #[must_use]
    pub fn new(hub: Arc<Hub>) -> Self {
        Self { hub }
    }
}

/// Whether two copies hold the same work: everything but the pin, which says only how far a
/// rebuild of it got. Every field is named, so a new one is compared too.
fn same_work(a: &WorkCopy, b: &WorkCopy) -> bool {
    let WorkCopy { current_patch, edit_buffer, edited, project_saved, pinned: _, slots, samples } = a;
    *current_patch == b.current_patch
        && *edit_buffer == b.edit_buffer
        && *edited == b.edited
        && *project_saved == b.project_saved
        && *slots == b.slots
        && *samples == b.samples
}

impl PersistentField<'_, String> for WorkCopyField {
    fn set(&self, text: String) {
        // The host load's turn, held through the whole set: the refresher cannot settle the empty
        // state set again while a large copy decodes. Taking the waiting record first tells this
        // set that it follows such a repeat.
        let mut turn = self.hub.work.load_turn();
        let repeat = turn.take().is_some();
        // The state the engine runs, set again: its copy, the rebuild and the pin stay as they are.
        if self.hub.work.same_load.swap(false, Ordering::AcqRel) {
            return;
        }
        // `None`: the project brings no copy.
        let decoded = (!text.trim().is_empty()).then(|| {
            decode_base64(&text)
                .map_err(|e| (format!("the saved work copy is not valid base64: {e}"), false))
                .and_then(|bytes| {
                    WorkCopy::decode(&bytes).map_err(|e| (e.to_string(), matches!(e, WorkCopyError::UnknownVersion(_))))
                })
        });
        // An empty state set again while the load before it rebuilds its copy: the same load if
        // this is the same work (the pin aside), and nothing changes. Otherwise it is another
        // preset's, with another copy or none, and it takes effect now: the engine starts again
        // from a fresh boot (it may already rebuild the replaced copy), and this copy is offered to
        // it as to any load's start.
        #[cfg(test)]
        self.hub.run_point("work copy decoded");
        if repeat {
            if let Some(Ok(copy)) = &decoded
                && self.hub.work.offered_is(copy)
            {
                return;
            }
            self.hub.load_machine_state_keeping_preset(Ok(Vec::new()), true);
        }
        let Some(decoded) = decoded else {
            self.hub.clear_work_copy();
            self.hub.restamp_pending_preset();
            return;
        };
        // The project brings a copy (an unreadable one is kept as it is).
        self.hub.work.note_copy_missing(false);
        match decoded {
            Ok(copy) => {
                self.hub.preset_matches_copy(&copy);
                self.hub.offer_work_copy(copy);
                self.hub.work.keep_text(text);
            }
            Err((error, later)) => {
                if cfg!(any(debug_assertions, feature = "profiling")) {
                    log::warn!("VXT Emulator: {error}; it is kept as it is");
                }
                self.hub.work.keep_unreadable(text, &error, later);
            }
        }
        // The copy's set moved the epoch after the preset was armed, in the same load.
        self.hub.restamp_pending_preset();
    }

    fn map<F, R>(&self, f: F) -> R
    where
        F: Fn(&String) -> R,
    {
        // Never waits: the text was encoded by the refresher.
        let text = self.hub.work_copy_text();
        f(&text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    use nice_plug::params::persist::PersistentField;
    use vxt_engine::disk::DiskReply;
    use vxt_engine::flow::{FlowReply, RestoredSample, WorkRestore};
    use vxt_engine::p00::BODY_LEN;
    use vxt_engine::synth_state::UserSample;
    use vxt_engine::{CardMode, PatchPart, RestoreReport, WorkCopy};

    use crate::hub::Hub;
    use crate::state::{MachineState, decode_base64, encode_base64};

    fn listed(number: u16, name: &str) -> UserSample {
        UserSample { number, name: name.into(), edited: false, bytes: 0 }
    }

    fn part(current_patch: u16, samples: Vec<UserSample>) -> PatchPart {
        PatchPart {
            current_patch,
            edit_buffer: [3; BODY_LEN],
            edited: true,
            project_saved: false,
            slots: vec![(7, [9; BODY_LEN])],
            samples,
        }
    }

    fn numbers(store: &SampleStore) -> Vec<u16> {
        store.files().map(|f| f.number).collect()
    }

    fn saved(hub: &Hub) -> WorkCopy {
        WorkCopy::decode(&decode_base64(&hub.work_copy_text()).expect("base64")).expect("a work copy")
    }

    /// Each unedited sample without a file is asked for once per engine run; an answer whose file
    /// name is not the sample's is not kept, and the sample is flagged; a new run asks again. The
    /// OS's list is kept for SOUNDS at each refresh, also while the copy is pinned, and goes with a
    /// clear.
    #[test]
    fn read_back_asks_once_per_run_and_keeps_only_the_samples_own_file() {
        let mut store = SampleStore::default();
        store.insert(225, "Kept", "kept.wav", vec![1]);
        let listed = [listed(225, "Kept"), UserSample { edited: true, ..listed(226, "Take") }, listed(227, "Pad")];
        let mut rb = ReadBack::default();
        rb.sync(1);
        assert_eq!(rb.next(&listed, &store).map(|s| s.number), Some(227), "only the unedited sample without a file");
        assert_eq!(rb.flagged(&listed, &store).iter().map(|s| s.number).collect::<Vec<_>>(), [226]);
        rb.asking(227);
        assert!(rb.is_waiting());
        assert_eq!(rb.next(&listed, &store), None);
        let other = AudioFile { name: "227 Other.wav".into(), bytes: vec![2] };
        assert!(!rb.answered(&mut store, &listed[2], Some(other)), "another sample's file is not kept");
        assert!(!rb.is_waiting());
        assert_eq!(numbers(&store), [225]);
        assert_eq!(rb.flagged(&listed, &store).iter().map(|s| s.number).collect::<Vec<_>>(), [226, 227]);
        assert_eq!(rb.next(&listed, &store), None, "asked once in this run");
        rb.sync(1);
        assert_eq!(rb.next(&listed, &store), None, "the same run");
        rb.sync(2);
        assert_eq!(rb.next(&listed, &store).map(|s| s.number), Some(227), "a new engine run asks again");
        rb.asking(227);
        let own = AudioFile { name: "227 PAD .wav".into(), bytes: vec![3] };
        assert!(rb.answered(&mut store, &listed[2], Some(own)), "its own file, case and spaces aside");
        assert_eq!(rb.flagged(&listed, &store).iter().map(|s| s.number).collect::<Vec<_>>(), [226]);

        let hub = Hub::new();
        hub.pin_work_copy(true);
        assert!(!hub.keep_work_copy(Some(&part(0, listed.to_vec())), CardMode::VSynth, hub.work.epoch()));
        assert_eq!(*hub.listed_samples(), listed, "listed while pinned");
        let stale = hub.work.epoch();
        hub.clear_work_copy();
        assert!(hub.listed_samples().is_empty());
        hub.keep_work_copy(Some(&part(0, listed.to_vec())), CardMode::VSynth, stale);
        assert!(hub.listed_samples().is_empty(), "a capture from before the clear lists nothing");
    }

    #[test]
    fn prune_drops_deleted_and_renumbered_samples() {
        let mut store = SampleStore::default();
        store.insert(225, "Pad", "pad.wav", vec![1; 10]);
        store.insert(226, "Kick", "kick.wav", vec![2; 10]);
        store.prune(&[listed(225, "Pad"), listed(226, "Snare")]);
        assert_eq!(numbers(&store), [225]);
        store.prune(&[]);
        assert_eq!(numbers(&store), [] as [u16; 0], "a deleted sample drops out");
    }

    #[test]
    fn a_reused_number_replaces_the_file() {
        let mut store = SampleStore::default();
        store.insert(225, "Pad", "pad.wav", vec![1; 10]);
        store.insert(225, "Pad", "pad 2.wav", vec![2; 20]);
        let files: Vec<_> = store.files().collect();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].bytes, vec![2; 20]);
        assert_eq!(files[0].file_name, "pad 2.wav");
    }

    #[test]
    fn files_over_the_limit_are_not_stored() {
        let mut store = SampleStore::default();
        let before = store.generation();
        // Zeroed pages: the allocator maps them without touching them.
        assert!(!store.insert(225, "Big", "big.wav", vec![0; usize::try_from(MAX_SAMPLE_FILE).expect("fits") + 1]));
        assert_eq!(store.files().count(), 0);
        assert_eq!(store.generation(), before, "nothing changed");
        assert!(store.insert(225, "Small", "small.wav", vec![0; 16]));
    }

    /// A project load's samples are kept before the OS's name is known: the next prune names them
    /// from the OS's list, and lists what has no file.
    #[test]
    fn an_unnamed_file_takes_the_os_name_at_the_next_prune() {
        let mut store = SampleStore::default();
        store.insert(300, "", "300 Bell.wav", vec![1; 4]);
        assert_eq!(store.missing(&[listed(300, "Bell"), listed(301, "Rec")]), [301]);
        store.prune(&[listed(300, "Bell"), listed(301, "Rec")]);
        assert_eq!(store.files().next().map(|f| f.os_name.as_str()), Some("Bell"));
        store.prune(&[listed(300, "Other")]);
        assert_eq!(store.files().count(), 0, "named now, so another sample at its number replaces it");
    }

    #[test]
    fn the_samples_follow_the_os_edited_mark() {
        let mut store = SampleStore::default();
        store.insert(225, "Pad", "pad.wav", vec![1; 4]);
        let before = store.generation();
        store.prune(&[UserSample { edited: true, ..listed(225, "Pad") }]);
        assert!(store.files().next().expect("kept").edited);
        assert!(store.generation() > before, "a change of the mark is a change");
        let marked = store.generation();
        store.prune(&[UserSample { edited: true, ..listed(225, "Pad") }]);
        assert_eq!(store.generation(), marked, "the same list changes nothing");
    }

    #[test]
    fn the_field_returns_cached_text_without_encoding() {
        let hub = Arc::new(Hub::new());
        let field = WorkCopyField::new(Arc::clone(&hub));
        assert_eq!(field.map(String::clone), "", "no copy before the first refresh");
        hub.with_sample_store(|s| s.insert(225, "Pad", "pad.wav", vec![5; 33]));
        hub.keep_work_copy(Some(&part(4, vec![listed(225, "Pad")])), CardMode::VSynth, hub.work.epoch());
        assert_eq!(hub.work.record_encodes(), 1);
        let first = field.map(String::clone);
        let second = field.map(String::clone);
        assert_eq!(hub.work.record_encodes(), 1, "map serves the cached text");
        assert_eq!(first, second);
        let copy = saved(&hub);
        assert_eq!(copy.current_patch, 4);
        assert_eq!(copy.slots, vec![(7, [9; BODY_LEN])]);
        assert_eq!(copy.samples.len(), 1);
        assert_eq!(copy.samples[0].bytes, vec![5; 33]);
        hub.stop();
    }

    #[test]
    fn the_samples_section_is_encoded_only_when_the_store_changes() {
        let hub = Arc::new(Hub::new());
        hub.with_sample_store(|s| s.insert(225, "Pad", "pad.wav", vec![5; 33]));
        let listing = vec![listed(225, "Pad"), listed(226, "Kick")];
        // Patch parts of every length modulo three, so the text is joined at each offset.
        for (i, slots) in [0usize, 1, 2, 3, 0].into_iter().enumerate() {
            let mut p = part(u16::try_from(i).expect("small"), listing.clone());
            p.slots = (0..slots).map(|s| (u16::try_from(s).expect("small"), [1; BODY_LEN])).collect();
            hub.keep_work_copy(Some(&p), CardMode::VSynth, hub.work.epoch());
            assert_eq!(hub.work.section_encodes(), 1, "refresh {i}: the store did not change");
            let copy = saved(&hub);
            assert_eq!(copy.slots.len(), slots);
            assert_eq!(*hub.work_copy_text(), encode_base64(&copy.encode()), "the joined text is the record's");
        }
        hub.with_sample_store(|s| s.insert(226, "Kick", "kick.wav", vec![6; 7]));
        hub.keep_work_copy(Some(&part(1, listing)), CardMode::VSynth, hub.work.epoch());
        assert_eq!(hub.work.section_encodes(), 2, "an import changes the store");
        assert_eq!(saved(&hub).samples.len(), 2);
        hub.stop();
    }

    #[test]
    fn a_pinned_copy_is_not_overwritten_by_a_refresh() {
        let hub = Arc::new(Hub::new());
        hub.keep_work_copy(Some(&part(1, Vec::new())), CardMode::VSynth, hub.work.epoch());
        let kept = hub.work_copy_text();
        hub.pin_work_copy(true);
        assert!(hub.work_copy_pinned());
        hub.keep_work_copy(Some(&part(2, Vec::new())), CardMode::VSynth, hub.work.epoch());
        assert_eq!(hub.work_copy_text(), kept);
        hub.pin_work_copy(false);
        hub.keep_work_copy(Some(&part(3, Vec::new())), CardMode::VSynth, hub.work.epoch());
        assert_eq!(saved(&hub).current_patch, 3);
        hub.stop();
    }

    #[test]
    fn a_card_os_refresh_leaves_the_copy() {
        let hub = Arc::new(Hub::new());
        hub.with_sample_store(|s| s.insert(225, "Pad", "pad.wav", vec![5; 33]));
        hub.keep_work_copy(Some(&part(1, vec![listed(225, "Pad")])), CardMode::VSynth, hub.work.epoch());
        let kept = hub.work_copy_text();
        let generation = hub.with_sample_store(|s| s.generation());
        // The engine reads no patch part on a card OS.
        hub.keep_work_copy(None, CardMode::VSynth, hub.work.epoch());
        hub.keep_work_copy(None, CardMode::Vc1, hub.work.epoch());
        // A part, but the engine runs a card.
        hub.keep_work_copy(Some(&part(2, Vec::new())), CardMode::Vc2, hub.work.epoch());
        assert_eq!(hub.work_copy_text(), kept);
        assert_eq!(hub.with_sample_store(|s| s.generation()), generation, "the store is not pruned either");
        hub.stop();
    }

    #[test]
    fn reset_clears_the_copy_and_the_store() {
        let hub = Arc::new(Hub::new());
        hub.set_package(Path::new(crate::hub::tests::MISSING));
        hub.with_sample_store(|s| s.insert(225, "Pad", "pad.wav", vec![5; 33]));
        hub.keep_work_copy(Some(&part(1, vec![listed(225, "Pad")])), CardMode::VSynth, hub.work.epoch());
        hub.pin_work_copy(true);
        assert!(!hub.work_copy_text().is_empty());
        assert!(hub.reset_to_factory());
        assert_eq!(*hub.work_copy_text(), "");
        assert!(!hub.work_copy_pinned());
        assert_eq!(hub.with_sample_store(|s| s.files().count()), 0);
        hub.stop();
    }

    /// A refresh that read the machine before a reset (or a load) does not put its copy back.
    #[test]
    fn a_refresh_begun_before_a_clear_is_dropped() {
        let hub = Arc::new(Hub::new());
        let epoch = hub.work.epoch();
        hub.clear_work_copy();
        hub.keep_work_copy(Some(&part(1, Vec::new())), CardMode::VSynth, epoch);
        assert_eq!(*hub.work_copy_text(), "");
        hub.stop();
    }

    /// The host's copy is the saved text, as given, until a refresh replaces it; its samples seed
    /// the store, so a refresh after a restored delta keeps their files.
    #[test]
    fn a_copy_from_the_host_is_kept_and_seeds_the_store() {
        let hub = Arc::new(Hub::new());
        let field = WorkCopyField::new(Arc::clone(&hub));
        hub.with_sample_store(|s| s.insert(400, "Old", "old.wav", vec![1; 3]));
        let copy = WorkCopy {
            current_patch: 9,
            edit_buffer: [1; BODY_LEN],
            edited: false,
            project_saved: true,
            pinned: false,
            slots: Vec::new(),
            samples: vec![vxt_engine::SampleFile {
                number: 225,
                os_name: "Pad".into(),
                file_name: "pad.wav".into(),
                edited: false,
                bytes: vec![8; 12],
            }],
        };
        let text = encode_base64(&copy.encode());
        field.set(text.clone());
        assert_eq!(field.map(String::clone), text);
        assert_eq!(hub.with_sample_store(|s| numbers(s)), [225], "the store is the copy's");
        assert_eq!(hub.offered_work_copy().as_ref(), Some(&copy));
        assert_eq!(hub.work_copy_error(), None);
        hub.keep_work_copy(Some(&part(9, vec![listed(225, "Pad")])), CardMode::VSynth, hub.work.epoch());
        assert_eq!(saved(&hub).samples, copy.samples, "the refresh keeps the file");

        field.set(String::new());
        assert_eq!(field.map(String::clone), "");
        assert_eq!(hub.with_sample_store(|s| s.files().count()), 0);
        assert_eq!(hub.offered_work_copy(), None);
        hub.stop();
    }

    /// Text that does not decode is kept as it is and the error is recorded; a copy of a later
    /// version is also pinned, so this build never writes over what it cannot read.
    #[test]
    fn an_unreadable_copy_is_kept_as_text() {
        let hub = Arc::new(Hub::new());
        let field = WorkCopyField::new(Arc::clone(&hub));
        field.set("not base64!".into());
        assert_eq!(field.map(String::clone), "not base64!");
        assert!(hub.work_copy_error().is_some());
        assert!(!hub.work_copy_pinned(), "damaged: the next refresh may replace it");
        hub.keep_work_copy(Some(&part(1, Vec::new())), CardMode::VSynth, hub.work.epoch());
        assert_eq!(saved(&hub).current_patch, 1);

        let mut later = WorkCopy::decode(&decode_base64(&hub.work_copy_text()).expect("base64")).expect("copy").encode();
        later[4..6].copy_from_slice(&(vxt_engine::WORK_COPY_VERSION + 1).to_le_bytes());
        let text = encode_base64(&later);
        field.set(text.clone());
        assert!(hub.work_copy_error().is_some());
        assert!(hub.work_copy_pinned(), "a later version is kept whatever this build reads");
        hub.keep_work_copy(Some(&part(2, Vec::new())), CardMode::VSynth, hub.work.epoch());
        assert_eq!(field.map(String::clone), text);
        hub.stop();
    }

    /// A copy of a later version loaded over one kept pinned is never unpinned on the way: no
    /// refresh can write over either.
    #[test]
    fn a_later_version_copy_is_pinned_without_a_gap() {
        let hub = Arc::new(Hub::new());
        let field = WorkCopyField::new(Arc::clone(&hub));
        let mut later = copy().encode();
        later[4..6].copy_from_slice(&(vxt_engine::WORK_COPY_VERSION + 1).to_le_bytes());
        let text = encode_base64(&later);
        field.set(text.clone());
        assert!(hub.work_copy_pinned());
        field.set(text.clone());
        assert!(hub.work_copy_pinned());
        assert_eq!(hub.work.unpins.load(Ordering::Relaxed), 0, "never unpinned on the way");
        assert_eq!(*hub.work_copy_text(), text);
        hub.stop();
    }

    /// A file put in the store marks the state dirty, so the refresher saves it even when the
    /// refresh after the flow ran before SOUNDS kept the file; reading or a refused file does not.
    #[test]
    fn a_store_change_marks_the_state_dirty() {
        let hub = Arc::new(Hub::new());
        assert!(!hub.saved.is_dirty());
        hub.with_sample_store(|s| s.generation());
        assert!(!hub.saved.is_dirty(), "reading changes nothing");
        hub.with_sample_store(|s| s.insert(225, "Big", "big.wav", vec![0; usize::try_from(MAX_SAMPLE_FILE).expect("fits") + 1]));
        assert!(!hub.saved.is_dirty(), "a refused file changes nothing");
        hub.with_sample_store(|s| keep_imported(s, &[wave("a.wav", 225, "a")], &SentFiles::default()));
        assert!(!hub.saved.is_dirty(), "a reply with no file sent changes nothing");
        hub.with_sample_store(|s| s.insert(225, "Pad", "pad.wav", vec![1; 4]));
        assert!(hub.saved.is_dirty(), "a kept file is a change to save");
        hub.stop();
    }

    /// A project saved before the field existed has no `work-copy`, so its `set` never comes: the
    /// `machine-state` field, which sorts before it, drops the copy the instance had.
    #[test]
    fn a_loaded_state_without_a_copy_drops_the_old_one() {
        let hub = Arc::new(Hub::new());
        hub.with_sample_store(|s| s.insert(225, "Pad", "pad.wav", vec![5; 33]));
        hub.keep_work_copy(Some(&part(1, vec![listed(225, "Pad")])), CardMode::VSynth, hub.work.epoch());
        crate::state::MachineState::new(Arc::clone(&hub)).set(String::new());
        assert_eq!(*hub.work_copy_text(), "");
        assert_eq!(hub.with_sample_store(|s| s.files().count()), 0);
        hub.stop();
    }

    // -----------------------------------------------------------------------------------------
    // The rebuild after a host load
    // -----------------------------------------------------------------------------------------

    fn copy() -> WorkCopy {
        WorkCopy {
            current_patch: 16,
            edit_buffer: [4; BODY_LEN],
            edited: true,
            project_saved: false,
            pinned: false,
            slots: vec![(16, [5; BODY_LEN])],
            samples: vec![vxt_engine::SampleFile {
                number: 225,
                os_name: "Tone".into(),
                file_name: "tone.wav".into(),
                edited: false,
                bytes: vec![6; 8],
            }],
        }
    }

    const REASON: &str = "snapshot format version 9, this build is version 8";

    /// `copy` as a decision to rebuild leaves it: pinned in the saved text, and so as offered.
    fn pinned(copy: WorkCopy) -> WorkCopy {
        WorkCopy { pinned: true, ..copy }
    }

    #[allow(clippy::unnecessary_wraps, reason = "as `rebuild_due_with` takes the engine's report")]
    fn fresh() -> Option<RestoreReport> {
        Some(RestoreReport::Fresh(REASON.into()))
    }

    const VSYNTH: Option<CardMode> = Some(CardMode::VSynth);

    /// An engine runs (it cannot load: no OS boots, so the restore report is given by the test),
    /// and the host loads a state with `copy`: the engine restarts for the state, the first start
    /// after the load.
    fn loaded(copy: Option<&WorkCopy>) -> Arc<Hub> {
        let hub = Arc::new(Hub::new());
        hub.set_package(Path::new(crate::hub::tests::MISSING));
        MachineState::new(Arc::clone(&hub)).set(encode_base64(&[7u8; 32]));
        if let Some(copy) = copy {
            WorkCopyField::new(Arc::clone(&hub)).set(encode_base64(&copy.encode()));
        }
        hub
    }

    /// The rebuild's reply, with `failed` samples that did not come back.
    #[allow(clippy::unnecessary_wraps, reason = "the flow's result, as `finish_rebuild` takes it")]
    fn rebuilt(failed: usize) -> vxt_engine::flow::FlowResult {
        Ok(FlowReply::WorkRestored(WorkRestore {
            patches: 1,
            samples: 1 - failed.min(1),
            remapped: 0,
            failed: (0..failed).map(|i| (format!("s{i}.wav"), "there is no room left for it in sample memory".into())).collect(),
            saved: false,
            save_error: None,
            restored: (failed == 0).then(|| back(225, 225, "Tone")).into_iter().collect(),
        }))
    }

    fn back(saved: u16, number: u16, name: &str) -> RestoredSample {
        RestoredSample { saved, number, name: name.into() }
    }

    /// The host sets both fields again, as [`loaded`] set them.
    fn set_again(hub: &Arc<Hub>, text: &str) {
        MachineState::new(Arc::clone(hub)).set(encode_base64(&[7u8; 32]));
        WorkCopyField::new(Arc::clone(hub)).set(text.to_owned());
    }

    /// The host sets the state the engine was started from again (some hosts set it twice when a
    /// project opens; an undo, an A/B compare): the engine keeps running it, so nothing changes.
    /// Before the decision the rebuild is still due and the copy still pinned; while the rebuild
    /// runs its answer is still taken; after a partial rebuild the copy stays pinned, even when
    /// the text set again is the loaded one, saved unpinned.
    #[test]
    fn the_same_state_set_again_changes_nothing() {
        let text = encode_base64(&copy().encode());
        let hub = loaded(Some(&copy()));
        let generation = hub.generation();
        set_again(&hub, &text);
        assert_eq!(hub.generation(), generation, "no restart");
        assert!(hub.work_copy_pinned(), "before the decision");
        assert_eq!(hub.rebuild_due_with(fresh(), VSYNTH), Some(copy()), "the rebuild is still due");
        let pinned = hub.work_copy_text();
        set_again(&hub, &text);
        assert!(hub.work_copy_pinned(), "while the rebuild runs");
        assert_eq!(hub.work_copy_text(), pinned, "the saved copy stays the pinned one");
        hub.finish_rebuild(rebuilt(1));
        assert!(hub.rebuild_note().is_some_and(|n| n.contains("could not be rebuilt")), "the rebuild's answer is taken");
        set_again(&hub, &text);
        assert!(hub.work_copy_pinned(), "after a partial rebuild");
        assert_eq!(hub.work_copy_text(), pinned);
        assert!(!hub.keep_work_copy(Some(&part(1, Vec::new())), CardMode::VSynth, hub.work.epoch()));
        hub.stop();

        // Another state is a load as any: the engine restarts for it.
        let hub = loaded(Some(&copy()));
        let generation = hub.generation();
        MachineState::new(Arc::clone(&hub)).set(encode_base64(&[8u8; 32]));
        assert!(hub.generation() > generation);
        WorkCopyField::new(Arc::clone(&hub)).set(text);
        assert!(hub.work_copy_pinned());
        assert_eq!(hub.rebuild_due_with(fresh(), VSYNTH), Some(copy()));
        hub.stop();
    }

    /// The delta restored: the copy is not applied, and is no longer kept from the refresher.
    #[test]
    fn a_restored_delta_does_not_rebuild() {
        let hub = loaded(Some(&copy()));
        assert!(hub.work_copy_pinned(), "kept from the refresher until the restore is known");
        assert_eq!(hub.rebuild_due_with(Some(RestoreReport::Restored), VSYNTH), None);
        assert!(!hub.work_copy_pinned(), "the delta wins: the refresher writes the copy again");
        assert_eq!(hub.rebuild_due_with(fresh(), VSYNTH), None, "decided once");
        assert!(hub.keep_work_copy(Some(&part(1, Vec::new())), CardMode::VSynth, hub.work.epoch()));
        assert_eq!(hub.rebuild_note(), None);
        hub.stop();
    }

    /// A capture that reads the fresh boot before the rebuild is decided is not kept: a host save
    /// meanwhile gets the host's delta with the loaded copy.
    #[test]
    fn a_capture_before_the_decision_keeps_the_hosts_delta() {
        let host = [7u8; 32];
        let hub = loaded(Some(&copy()));
        assert!(!hub.keep_capture(&[9u8; 32], Some(&part(0, Vec::new())), hub.work.epoch(), hub.generation()));
        assert_eq!(*hub.saved_state_text(), encode_base64(&host), "a host save gets the host's delta");
        assert_eq!(*hub.work_copy_text(), encode_base64(&copy().encode()), "and the loaded copy");
        hub.stop();
    }

    /// A capture requested before a host load and delivered after it reads the machine the load
    /// replaces: it is not kept, neither saved with the loaded state nor made the next start's.
    /// Also when it arrives between the `machine-state` set and the `work-copy` set, before the
    /// copy is pinned.
    #[test]
    fn a_capture_from_before_a_host_load_is_not_kept() {
        let host = [7u8; 32];
        let hub = Arc::new(Hub::new());
        hub.set_package(Path::new(crate::hub::tests::MISSING));
        let requested = hub.work.epoch();
        MachineState::new(Arc::clone(&hub)).set(encode_base64(&host));
        assert!(!hub.keep_capture(&[9u8; 32], None, requested, hub.generation()), "between the two fields");
        assert_eq!(*hub.saved_state_text(), encode_base64(&host));
        WorkCopyField::new(Arc::clone(&hub)).set(encode_base64(&copy().encode()));
        assert!(!hub.keep_capture(&[9u8; 32], None, requested, hub.generation()), "after both");
        assert_eq!(*hub.saved_state_text(), encode_base64(&host), "a host save gets the host's delta");
        hub.saved.keep_newest_for_restart();
        assert_eq!(hub.saved.take_pending().as_deref(), Some(&host[..]), "the next start's is the host's delta");
        hub.stop();
    }

    /// A refresh that starts while a host load is set reads the load's epoch (after its clear) but
    /// takes its requester from the engine the load replaces, still in the slot until the restart.
    /// Its capture is not kept, also for a project with no work copy (nothing pins a copy), and
    /// the host's delta stays the saved one and the next start's. The new engine's is kept.
    #[test]
    fn a_capture_of_the_engine_a_host_load_replaces_is_not_kept() {
        let host = [7u8; 32];
        let hub = Arc::new(Hub::new());
        hub.set_package(Path::new(crate::hub::tests::MISSING));
        let replaced = hub.generation();
        MachineState::new(Arc::clone(&hub)).set(encode_base64(&host));
        assert!(hub.generation() > replaced, "the load restarted the engine");
        let epoch = hub.work.epoch();
        assert!(!hub.keep_capture(&[9u8; 32], None, epoch, replaced), "the replaced engine's capture");
        assert_eq!(*hub.saved_state_text(), encode_base64(&host), "a host save gets the host's delta");
        hub.saved.keep_newest_for_restart();
        assert_eq!(hub.saved.take_pending().as_deref(), Some(&host[..]), "the next start's is the host's delta");
        assert!(hub.keep_capture(&[9u8; 32], None, epoch, hub.generation()), "the new engine's capture is kept");
        hub.stop();

        // The capture lands before the restart, after the load stored its delta: the steps of
        // `MachineState::set`, with the capture between the store and the restart.
        let hub = Arc::new(Hub::new());
        hub.set_package(Path::new(crate::hub::tests::MISSING));
        let replaced = hub.generation();
        hub.note_host_load();
        hub.clear_work_copy();
        hub.saved.set_pending(&host);
        assert!(!hub.keep_capture(&[9u8; 32], None, hub.work.epoch(), replaced), "before the restart");
        assert_eq!(*hub.saved_state_text(), encode_base64(&host), "a host save gets the host's delta");
        hub.restart_for_host(Path::new(crate::hub::tests::MISSING));
        hub.host_load_set();
        assert!(hub.saved.applied_is(&host), "the restart starts from the host's delta");
        hub.stop();
    }

    /// A capture made while a host load is set, after its clear (it reads the load's epoch) and by
    /// the engine the load replaces (its generation has not moved): not kept. A project with no
    /// `work-copy` field gets no copy of the replaced machine's work, and its saved delta is the
    /// host's.
    #[test]
    fn a_capture_after_a_host_loads_clear_is_not_kept() {
        let host = [7u8; 32];
        let hub = Arc::new(Hub::new());
        hub.set_package(Path::new(crate::hub::tests::MISSING));
        let kept = Arc::new(std::sync::Mutex::new(None));
        hub.at_point("host load cleared", {
            let kept = Arc::clone(&kept);
            move |hub: &Hub| {
                let capture = hub.keep_capture(&[9u8; 32], Some(&part(0, Vec::new())), hub.work.epoch(), hub.generation());
                *lock(&kept) = Some(capture);
            }
        });
        MachineState::new(Arc::clone(&hub)).set(encode_base64(&host));
        assert_eq!(*lock(&kept), Some(false), "the replaced engine's capture after the clear");
        assert!(hub.work_copy_text().is_empty(), "no copy of the replaced machine's work");
        assert_eq!(*hub.saved_state_text(), encode_base64(&host), "a host save gets the host's delta");
        hub.stop();
    }

    /// A refresh during a reset, after it stored the factory state's empty delta and before the
    /// restart (its requester is the engine the reset replaces): its capture is not kept, the
    /// state stays dirty so the new engine's first refresh runs, and a save gets the factory
    /// state.
    #[test]
    fn a_refresh_during_a_reset_keeps_the_factory_state() {
        let hub = Arc::new(Hub::new());
        hub.set_package(Path::new(crate::hub::tests::MISSING));
        *lock(&hub.saved.stand_in) = Some(vec![9u8; 32]);
        hub.at_point("reset stored", |hub: &Hub| hub.run_refresh(std::time::Instant::now()));
        assert!(hub.reset_to_factory());
        assert!(hub.saved.is_dirty(), "the new engine's first refresh runs");
        assert_eq!(*hub.saved_state_text(), encode_base64(&[]), "a save after the reset gets the factory state");
        hub.stop();
    }

    /// A capture of the machine a reset replaces, requested after the reset cleared the copy: not
    /// kept, and the factory state's empty delta stays the saved one.
    #[test]
    fn a_capture_of_the_engine_a_reset_replaces_is_not_kept() {
        let hub = loaded(None);
        let replaced = hub.generation();
        assert!(hub.reset_to_factory());
        assert!(!hub.keep_capture(&[9u8; 32], None, hub.work.epoch(), replaced));
        assert_eq!(*hub.saved_state_text(), encode_base64(&[]), "a host save gets the factory state");
        hub.stop();
    }

    /// The host deactivates the plugin during the fresh boot, before the rebuild is decided (the
    /// refresher does not tend the copy while parked), for longer than the grace period: the
    /// release takes one more refresh, which reads the fresh boot (a stand-in capture: no OS
    /// boots in unit tests), then makes the newest delta the next start's. That refresh keeps
    /// nothing, so the restart on reactivation starts from the host's delta again: fresh again,
    /// and the rebuild is still due.
    #[test]
    fn a_release_before_the_decision_keeps_the_hosts_delta() {
        let host = [7u8; 32];
        let hub = loaded(Some(&copy()));
        *lock(&hub.saved.stand_in) = Some(vec![9u8; 32]);
        hub.saved.note_change(crate::state::Change::Other);
        hub.park_for(std::time::Duration::from_millis(50));
        let start = std::time::Instant::now();
        while hub.has_engine() {
            assert!(start.elapsed() < std::time::Duration::from_secs(10), "the parked engine was not released");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(hub.saved.is_dirty(), "the release's refresh was asked, and kept nothing");
        assert_eq!(*hub.saved_state_text(), encode_base64(&host), "a host save gets the host's delta");
        *lock(&hub.saved.stand_in) = None;
        hub.ensure_package(Path::new(crate::hub::tests::MISSING));
        assert!(hub.saved.applied_is(&host), "the restart starts from the host's delta");
        assert!(hub.work_copy_pinned());
        assert_eq!(hub.rebuild_due_with(fresh(), VSYNTH), Some(copy()), "the rebuild is still due");
        hub.stop();
    }

    /// A rebuild cut off by a long deactivation: the engine is released while the rebuild runs,
    /// before its answer. The start on reactivation is the host's, so it decides again, and the
    /// fresh engine rebuilds the loaded copy. A rebuild that finished is not run again, and a
    /// card switch, a package change or a reset during a rebuild rebuild nothing.
    #[test]
    fn a_host_restart_during_a_rebuild_decides_again() {
        let hub = loaded(Some(&copy()));
        assert_eq!(hub.rebuild_due_with(fresh(), VSYNTH), Some(copy()), "decided, and running");
        hub.drop_engine();
        hub.ensure_package(Path::new(crate::hub::tests::MISSING));
        assert!(hub.rebuild_pending(), "not finished: decided again");
        assert_eq!(hub.rebuild_due_with(fresh(), VSYNTH), Some(pinned(copy())), "the new engine rebuilds the copy");
        hub.finish_rebuild(rebuilt(0));
        hub.drop_engine();
        hub.ensure_package(Path::new(crate::hub::tests::MISSING));
        assert_eq!(hub.rebuild_due_with(fresh(), VSYNTH), None, "a finished rebuild is not run again");
        hub.stop();

        let deliberate: [fn(&Hub); 3] = [
            |hub| hub.set_card(CardMode::Vc1),
            |hub| hub.set_package(Path::new(crate::hub::tests::MISSING)),
            |hub| assert!(hub.reset_to_factory()),
        ];
        for (i, start) in deliberate.into_iter().enumerate() {
            let hub = loaded(Some(&copy()));
            assert_eq!(hub.rebuild_due_with(fresh(), VSYNTH), Some(copy()));
            start(&hub);
            assert!(!hub.rebuild_pending(), "start {i}: the guard ends");
            assert_eq!(hub.rebuild_due_with(fresh(), VSYNTH), None, "start {i}: nothing is rebuilt");
            hub.stop();
        }
    }

    /// While a rebuild runs, a refresh keeps nothing: the release's refresh after a long
    /// deactivation leaves the host's delta the saved one and the next start's, so that start is
    /// fresh again. Once the rebuild has answered, refreshes are kept again.
    #[test]
    fn a_release_during_a_rebuild_keeps_the_hosts_delta() {
        let host = [7u8; 32];
        let hub = loaded(Some(&copy()));
        assert_eq!(hub.rebuild_due_with(fresh(), VSYNTH), Some(copy()), "decided, and running");
        *lock(&hub.saved.stand_in) = Some(vec![9u8; 32]);
        hub.saved.note_change(crate::state::Change::Other);
        hub.park_for(std::time::Duration::from_millis(50));
        let start = std::time::Instant::now();
        while hub.has_engine() {
            assert!(start.elapsed() < std::time::Duration::from_secs(10), "the parked engine was not released");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(hub.saved.is_dirty(), "the release's refresh was asked, and kept nothing");
        assert_eq!(*hub.saved_state_text(), encode_base64(&host), "a host save gets the host's delta");
        *lock(&hub.saved.stand_in) = None;
        hub.ensure_package(Path::new(crate::hub::tests::MISSING));
        assert!(hub.saved.applied_is(&host), "the restart starts from the host's delta");
        assert_eq!(hub.rebuild_due_with(fresh(), VSYNTH), Some(pinned(copy())), "the rebuild runs again");

        // Its answer ends the guard: the next refresh is kept.
        hub.finish_rebuild(rebuilt(0));
        assert!(!hub.rebuild_pending());
        *lock(&hub.saved.stand_in) = Some(vec![9u8; 32]);
        hub.saved.note_change(crate::state::Change::Other);
        hub.run_refresh(std::time::Instant::now());
        assert_eq!(*hub.saved_state_text(), encode_base64(&[9u8; 32]), "refreshes are kept again");
        hub.stop();
    }

    /// A rebuild that answered while the plugin was parked (the refresher does not tend then):
    /// the release finishes it before its refresh, so it keeps the rebuilt machine's delta, and
    /// the start on reactivation restores that and rebuilds nothing.
    #[test]
    fn a_rebuild_answered_while_parked_is_kept_by_the_release() {
        let rebuilt_machine = [9u8; 32];
        let hub = loaded(Some(&copy()));
        assert_eq!(hub.rebuild_due_with(fresh(), VSYNTH), Some(copy()), "decided, and running");
        hub.plant_flow_answer(Owner::Hub, rebuilt(0));
        *lock(&hub.saved.stand_in) = Some(rebuilt_machine.to_vec());
        hub.park_for(std::time::Duration::from_millis(50));
        let start = std::time::Instant::now();
        while hub.has_engine() {
            assert!(start.elapsed() < std::time::Duration::from_secs(10), "the parked engine was not released");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(!hub.rebuild_pending(), "the release took the answer: the rebuild finished");
        assert_eq!(*hub.saved_state_text(), encode_base64(&rebuilt_machine), "the release keeps the rebuilt machine's delta");
        *lock(&hub.saved.stand_in) = None;
        hub.ensure_package(Path::new(crate::hub::tests::MISSING));
        assert!(hub.saved.applied_is(&rebuilt_machine), "the restart starts from it");
        assert_eq!(hub.rebuild_due_with(fresh(), VSYNTH), None, "no rebuild on reactivation");
        hub.stop();
    }

    /// A project saved without a work copy gets one at the first quiet moment after its engine
    /// started, even when the user changes nothing; a project with a copy is not captured for it.
    /// Nothing is logged between the `machine-state` set and the `work-copy` set of one load.
    #[test]
    fn a_load_without_a_copy_logs_a_change_once_its_engine_runs() {
        let settled = || Instant::now() + LOAD_FIELDS;
        let hub = loaded(None);
        // As while the load's start is still to come.
        hub.note_host_load();
        hub.want_missing_copy(settled());
        assert!(!hub.saved.is_dirty(), "the load's engine has not started");
        hub.force_started(hub.generation());
        hub.want_missing_copy(Instant::now());
        assert!(!hub.saved.is_dirty(), "the copy's field may still come");
        hub.want_missing_copy(settled());
        assert!(hub.saved.is_dirty(), "no copy: the next capture writes one");
        hub.saved.begin_refresh();
        hub.want_missing_copy(settled());
        assert!(!hub.saved.is_dirty(), "once");
        hub.stop();

        // An empty copy is no copy.
        let hub = loaded(None);
        WorkCopyField::new(Arc::clone(&hub)).set(String::new());
        hub.force_started(hub.generation());
        hub.want_missing_copy(settled());
        assert!(hub.saved.is_dirty(), "an empty copy");
        hub.stop();

        let hub = loaded(Some(&copy()));
        hub.force_started(hub.generation());
        hub.want_missing_copy(settled());
        assert!(!hub.saved.is_dirty(), "the project brought its copy");
        hub.stop();
    }

    /// A project with no machine state and a work copy (as a save made during the rebuild of such
    /// a project writes it), loaded into the engine the activation just booted: the engine is kept
    /// as the load's start, and the copy is rebuilt into it. A host that sets the same state again
    /// while the rebuild runs does not knock it back.
    #[test]
    fn an_empty_state_with_a_copy_is_rebuilt_into_the_kept_fresh_boot() {
        let hub = Arc::new(Hub::new());
        hub.set_package(Path::new(crate::hub::tests::MISSING));
        let booted = hub.generation();
        let load = |hub: &Arc<Hub>, copy: &WorkCopy| {
            MachineState::new(Arc::clone(hub)).set(String::new());
            WorkCopyField::new(Arc::clone(hub)).set(encode_base64(&copy.encode()));
        };
        load(&hub, &copy());
        assert_eq!(hub.generation(), booted, "the fresh boot is kept");
        assert!(hub.work_copy_pinned(), "the copy waits for the rebuild");
        assert_eq!(hub.rebuild_due_with(Some(RestoreReport::NotRequested), VSYNTH), Some(copy()), "rebuilt into it");
        assert!(hub.rebuild_pending());

        // Set again, the copy now saved pinned (a save during the rebuild): the rebuild runs on.
        load(&hub, &WorkCopy { pinned: true, ..copy() });
        assert_eq!(hub.generation(), booted, "nothing restarts");
        assert!(hub.rebuild_pending(), "the rebuild is not knocked back");
        hub.finish_rebuild(rebuilt(0));
        assert!(hub.rebuild_note().is_some_and(|n| n.starts_with("Rebuilt your work")), "{:?}", hub.rebuild_note());
        hub.stop();
    }

    /// While the rebuild of an empty state's copy runs, another preset's empty state (with another
    /// copy, an empty one, or none at all) takes effect: the engine starts again from a fresh boot
    /// and the preset's copy, if any, is the one rebuilt. Only the same work set again is passed
    /// over.
    #[test]
    fn another_empty_preset_during_the_rebuild_takes_effect() {
        let hub = Arc::new(Hub::new());
        hub.set_package(Path::new(crate::hub::tests::MISSING));
        let state = |hub: &Arc<Hub>| MachineState::new(Arc::clone(hub)).set(String::new());
        let field = |hub: &Arc<Hub>, text: String| WorkCopyField::new(Arc::clone(hub)).set(text);
        let text = |copy: &WorkCopy| encode_base64(&copy.encode());
        let other = WorkCopy { current_patch: copy().current_patch + 1, ..copy() };
        // An empty state and `copy`, its rebuild running.
        let rebuilding = |hub: &Arc<Hub>, copy: &WorkCopy| {
            state(hub);
            field(hub, text(copy));
            assert_eq!(hub.rebuild_due_with(Some(RestoreReport::NotRequested), VSYNTH).as_ref(), Some(copy));
            assert!(hub.rebuild_pending());
            hub.generation()
        };

        let first = rebuilding(&hub, &copy());
        state(&hub);
        field(&hub, text(&other));
        assert!(hub.generation() > first, "another copy: started again");
        assert_eq!(hub.offered_work_copy(), Some(other.clone()));
        assert_eq!(hub.rebuild_due_with(Some(RestoreReport::NotRequested), VSYNTH), Some(other.clone()), "its copy is rebuilt");

        let second = hub.generation();
        state(&hub);
        field(&hub, String::new());
        assert!(hub.generation() > second, "an empty copy: started again");
        assert_eq!(hub.offered_work_copy(), None);
        assert!(!hub.rebuild_pending(), "nothing to rebuild");

        // No `work-copy` set at all: the refresher lets it take effect once the fields are set.
        let third = rebuilding(&hub, &copy());
        state(&hub);
        let now = Instant::now();
        hub.settle_empty_repeat(now);
        assert_eq!(hub.generation(), third, "the copy's field may still come");
        hub.settle_empty_repeat(now + LOAD_FIELDS);
        assert!(hub.generation() > third, "none came: started again");
        assert_eq!(hub.offered_work_copy(), None);

        // The same work set again, pinned or not: passed over.
        let fourth = rebuilding(&hub, &other);
        for pinned in [true, false] {
            state(&hub);
            field(&hub, text(&WorkCopy { pinned, ..other.clone() }));
            hub.settle_empty_repeat(Instant::now() + LOAD_FIELDS);
            assert_eq!(hub.generation(), fourth, "the same load (pinned: {pinned}): nothing restarts");
            assert!(hub.rebuild_pending());
            assert_eq!(hub.rebuild_due_with(Some(RestoreReport::NotRequested), VSYNTH), None, "the rebuild runs on, not sent again");
        }
        hub.stop();
    }

    /// A newer load's first fields (`card`, `card-file`) come before its `machine-state`: an empty
    /// state set again just before is not settled in that gap (an engine start for nothing; the
    /// newer load's own set decides).
    #[test]
    fn a_newer_load_drops_a_waiting_empty_repeat() {
        for field in ["card", "card-file"] {
            let hub = Arc::new(Hub::new());
            hub.set_package(Path::new(crate::hub::tests::MISSING));
            let text = |copy: &WorkCopy| encode_base64(&copy.encode());
            MachineState::new(Arc::clone(&hub)).set(String::new());
            WorkCopyField::new(Arc::clone(&hub)).set(text(&copy()));
            assert_eq!(hub.rebuild_due_with(Some(RestoreReport::NotRequested), VSYNTH), Some(copy()));
            let running = hub.generation();
            MachineState::new(Arc::clone(&hub)).set(String::new());
            match field {
                "card" => crate::state::CardField::new(Arc::clone(&hub)).set("vsynth".into()),
                _ => crate::state::PcCardField::new(Arc::clone(&hub)).set(String::new()),
            }
            hub.settle_empty_repeat(Instant::now() + LOAD_FIELDS);
            assert_eq!(hub.generation(), running, "{field}: nothing settled in the gap");
            hub.stop();
        }
    }

    /// The refresher's settle and the host's field sets take turns. A copy that decodes slowly
    /// (longer than `LOAD_FIELDS`) has claimed the empty state set again first, so the refresher
    /// settles nothing and the same work runs on without a second rebuild. A new load that comes
    /// while the refresher settles one waits for it, and wins.
    #[test]
    fn the_refresher_and_the_host_load_take_turns() {
        type Waiting = Arc<Mutex<Option<std::thread::JoinHandle<()>>>>;
        let hub = Arc::new(Hub::new());
        hub.set_package(Path::new(crate::hub::tests::MISSING));
        let text = |copy: &WorkCopy| encode_base64(&copy.encode());
        MachineState::new(Arc::clone(&hub)).set(String::new());
        WorkCopyField::new(Arc::clone(&hub)).set(text(&copy()));
        assert_eq!(hub.rebuild_due_with(Some(RestoreReport::NotRequested), VSYNTH), Some(copy()));
        let running = hub.generation();
        // At the point `name`, `then` runs on another thread while this one waits a moment.
        let meanwhile = |name: &'static str, then: fn(&Arc<Hub>)| -> Waiting {
            let waiting = Waiting::default();
            hub.at_point(name, {
                let waiting = Arc::clone(&waiting);
                let weak = Arc::downgrade(&hub);
                move |_: &Hub| {
                    let hub = weak.upgrade().expect("the hub");
                    *lock(&waiting) = Some(std::thread::spawn(move || then(&hub)));
                    std::thread::sleep(Duration::from_millis(100));
                }
            });
            waiting
        };

        // The same copy set again, decoding slowly: the refresher tries to settle meanwhile.
        let settler = meanwhile("work copy decoded", |hub| hub.settle_empty_repeat(Instant::now() + LOAD_FIELDS));
        MachineState::new(Arc::clone(&hub)).set(String::new());
        WorkCopyField::new(Arc::clone(&hub)).set(text(&copy()));
        lock(&settler).take().expect("the settle ran").join().expect("settled");
        assert_eq!(hub.generation(), running, "nothing restarts");
        assert!(hub.rebuild_pending());
        assert_eq!(hub.rebuild_due_with(Some(RestoreReport::NotRequested), VSYNTH), None, "no second rebuild");

        // An empty state again and no copy: the refresher settles it, and a new load comes then.
        let loader = meanwhile("host load cleared", |hub| MachineState::new(Arc::clone(hub)).set(encode_base64(&[7u8; 32])));
        MachineState::new(Arc::clone(&hub)).set(String::new());
        hub.settle_empty_repeat(Instant::now() + LOAD_FIELDS);
        lock(&loader).take().expect("the load ran").join().expect("loaded");
        assert_eq!(*hub.saved.text(), encode_base64(&[7u8; 32]), "the new load's delta is the saved one");
        assert!(hub.saved.applied_is(&[7u8; 32]), "and the engine runs it");
        hub.stop();
    }

    /// The first start after the host load, not restored: the loaded copy is rebuilt, once, and
    /// a later restart in the same session rebuilds nothing.
    #[test]
    fn a_fresh_start_after_a_host_load_rebuilds_once() {
        let hub = loaded(Some(&copy()));
        assert_eq!(hub.rebuild_due_with(None, VSYNTH), None, "the engine is not ready yet");
        assert_eq!(hub.rebuild_due_with(fresh(), VSYNTH), Some(copy()));
        assert!(hub.work_copy_pinned());
        assert_eq!(hub.rebuild_due_with(fresh(), VSYNTH), None, "once");
        hub.finish_rebuild(rebuilt(0));
        hub.drop_engine();
        hub.ensure_package(Path::new(crate::hub::tests::MISSING));
        assert_eq!(hub.rebuild_due_with(fresh(), VSYNTH), None, "a later restart");
        hub.stop();

        // No delta at all, and a copy: rebuilt too.
        let hub = Arc::new(Hub::new());
        MachineState::new(Arc::clone(&hub)).set(String::new());
        WorkCopyField::new(Arc::clone(&hub)).set(encode_base64(&copy().encode()));
        assert!(hub.work_copy_pinned());
        hub.ensure_package(Path::new(crate::hub::tests::MISSING));
        assert_eq!(hub.rebuild_due_with(Some(RestoreReport::NotRequested), VSYNTH), Some(copy()));
        hub.finish_rebuild(rebuilt(0));
        assert_eq!(
            hub.rebuild_note().as_deref(),
            Some("Rebuilt your work from its saved copy: 1 patches, 1 samples (the project had no saved machine state).")
        );
        hub.stop();
    }

    /// The decision reads one engine's generation, card and report together: a `Fresh` report of
    /// the engine a host-load restart replaced decides nothing for the new engine (which may
    /// restore its delta: the saved delta wins).
    #[test]
    fn a_report_of_another_engine_decides_nothing() {
        let hub = loaded(Some(&copy()));
        let now = hub.generation();
        let view = hub.engine_view();
        assert_eq!((view.generation, view.report), (now, None), "the engine running now, not ready: nothing to decide from");
        let replaced = EngineView { generation: now - 1, card: VSYNTH, report: fresh() };
        assert_eq!(hub.rebuild_due_from(replaced), None, "the replaced engine's fresh start");
        assert!(hub.work_copy_pinned(), "still waiting for this engine's report");
        let this = EngineView { generation: now, card: VSYNTH, report: Some(RestoreReport::Restored) };
        assert_eq!(hub.rebuild_due_from(this), None);
        assert!(!hub.work_copy_pinned(), "this engine restored its delta: the delta wins");
        assert_eq!(hub.rebuild_note(), None);
        hub.stop();
    }

    /// Two engine starts finishing out of order: the late record of the older start leaves the
    /// phase on the newer engine. And should the phase still wait for an engine a newer one
    /// replaced, that engine's report never comes: the newer engine, once ready, ends the wait
    /// (no rebuild), and refreshes are kept again.
    #[test]
    fn a_phase_left_on_a_replaced_engine_does_not_block_saving() {
        let hub = loaded(Some(&copy()));
        let now = hub.generation();
        assert!(hub.rebuild_pending());
        hub.work_started(now - 1, CardMode::VSynth, crate::hub::Start::Card);
        assert!(hub.rebuild_pending(), "a late, older start records nothing");

        hub.force_started(now - 1);
        let ready = |report| EngineView { generation: now, card: VSYNTH, report };
        assert_eq!(hub.rebuild_due_from(ready(None)), None);
        assert!(hub.rebuild_pending(), "no engine is ready yet");
        assert_eq!(hub.rebuild_due_from(ready(fresh())), None, "no rebuild");
        assert!(!hub.rebuild_pending(), "the newer engine ends the wait");
        assert!(hub.work_copy_pinned(), "it did not restore: the copy is kept");
        assert!(saved(&hub).pinned, "pinned in the saved text too");
        *lock(&hub.saved.stand_in) = Some(vec![9u8; 32]);
        hub.saved.note_change(crate::state::Change::Other);
        hub.run_refresh(std::time::Instant::now());
        assert_eq!(*hub.saved_state_text(), encode_base64(&[9u8; 32]), "refreshes are kept again");
        hub.stop();

        // The newer engine restored its delta: the delta wins, as a decision would have it.
        let hub = loaded(Some(&copy()));
        hub.force_started(hub.generation() - 1);
        let view = EngineView { generation: hub.generation(), card: VSYNTH, report: Some(RestoreReport::Restored) };
        assert_eq!(hub.rebuild_due_from(view), None);
        assert!(!hub.rebuild_pending());
        assert!(!hub.work_copy_pinned());
        hub.stop();
    }

    /// A restart for the host between the rebuild's decision and its send: the request decided
    /// for the old engine is not sent to the new one, and the copy stays pinned. The rebuild did
    /// not finish, so the new engine decides again from the loaded copy.
    #[test]
    fn a_restart_between_decision_and_send_sends_nothing() {
        let hub = loaded(Some(&copy()));
        assert_eq!(hub.rebuild_due_with(fresh(), VSYNTH), Some(copy()), "decided for this engine");
        // The engine is replaced before the refresher sends the rebuild.
        hub.restart_for_host(Path::new(crate::hub::tests::MISSING));
        assert!(!hub.send_rebuild(copy()), "nothing is sent to the new engine");
        assert!(!hub.flow_busy());
        assert!(hub.work_copy_pinned(), "the copy is kept for a later load");
        assert_eq!(hub.rebuild_note(), None);
        assert_eq!(hub.rebuild_due_with(fresh(), VSYNTH), Some(pinned(copy())), "the new engine decides again");
        // The read-back asks only the engine its round was decided for.
        let listing = vec![listed(225, "Pad")];
        assert!(!hub.keep_work_copy(Some(&part(0, listing)), CardMode::VSynth, hub.work.epoch()), "pinned: listed only");
        let mut asked = Vec::new();
        hub.read_back_step(true, || None, |n, generation| {
            asked.push((n, generation));
            true
        });
        assert_eq!(asked, [(225, hub.generation())]);
        hub.stop();
    }

    /// Deliberate fresh starts keep their behaviour: a switch to a V-Card, choosing another
    /// package and Reset to factory never rebuild; nor does a start on a card OS.
    #[test]
    fn switch_to_a_card_package_change_and_reset_never_rebuild() {
        type Change<'a> = (&'a str, &'a dyn Fn(&Hub));
        let changes: [Change<'_>; 3] = [
            ("card switch", &|hub| hub.set_card(CardMode::Vc1)),
            ("package change", &|hub| hub.set_package(Path::new(crate::hub::tests::MISSING))),
            ("reset", &|hub| assert!(hub.reset_to_factory())),
        ];
        for (what, change) in changes {
            let hub = loaded(Some(&copy()));
            change(&hub);
            assert_eq!(hub.rebuild_due_with(fresh(), VSYNTH), None, "{what}");
            hub.stop();
        }
        let hub = loaded(Some(&copy()));
        assert!(hub.reset_to_factory());
        assert!(!hub.work_copy_pinned(), "reset drops the copy and its pin");
        assert_eq!(*hub.work_copy_text(), "");
        hub.stop();

        let hub = loaded(Some(&copy()));
        assert_eq!(hub.rebuild_due_with(fresh(), Some(CardMode::Vc1)), None, "a card OS runs");
        assert!(hub.work_copy_pinned(), "the V-Synth work is kept");
        hub.stop();
    }

    /// A V-Card switch back to the V-Synth rebuilds the work as the refresher last kept it, not
    /// the copy the host loaded: offered and pinned at the switch, so no refresh of the fresh
    /// V-Synth replaces it, and decided once the engine is ready, with the switch as the reason.
    /// With no copy saved, the switch rebuilds nothing.
    #[test]
    fn switch_into_vsynth_arms_the_work_copy_rebuild() {
        let hub = loaded(Some(&copy()));
        assert!(hub.rebuild_due_with(fresh(), VSYNTH).is_some());
        hub.finish_rebuild(rebuilt(0));
        assert!(hub.keep_work_copy(Some(&holding_the_work()), CardMode::VSynth, hub.work.epoch()), "the user's work since");
        let kept = saved(&hub);
        assert_ne!(kept, copy());

        hub.set_card(CardMode::Vc1);
        assert_eq!(hub.rebuild_due_with(Some(RestoreReport::NotRequested), Some(CardMode::Vc1)), None, "a card OS runs");
        assert!(!hub.work_copy_pinned());
        hub.set_card(CardMode::VSynth);
        assert!(hub.work_copy_pinned(), "pinned at the switch");
        assert!(hub.rebuild_pending());
        assert!(
            !hub.keep_work_copy(Some(&part(1, Vec::new())), CardMode::VSynth, hub.work.epoch()),
            "a refresh of the fresh V-Synth is not kept"
        );
        assert_eq!(hub.rebuild_due_with(None, VSYNTH), None, "the engine is not ready yet");
        assert_eq!(hub.rebuild_due_with(Some(RestoreReport::NotRequested), VSYNTH), Some(kept));
        assert_eq!(
            hub.restore_note_with(Some(RestoreReport::NotRequested)).as_deref(),
            Some("Rebuilding your work from its saved copy\u{2026}")
        );
        hub.finish_rebuild(rebuilt(0));
        assert_eq!(
            hub.rebuild_note().as_deref(),
            Some("Rebuilt your work from its saved copy: 1 patches, 1 samples (the V-Synth was started again after a V-Card switch).")
        );
        assert!(!hub.work_copy_pinned());
        hub.stop();

        let hub = loaded(None);
        hub.set_card(CardMode::Vc1);
        hub.set_card(CardMode::VSynth);
        assert!(!hub.rebuild_pending(), "no copy saved");
        assert_eq!(hub.rebuild_due_with(Some(RestoreReport::NotRequested), VSYNTH), None);
        hub.stop();
    }

    /// A switch away from the V-Synth while its rebuild runs: the rebuild ends unanswered and the
    /// copy stays pinned, in the saved text too, while the card runs; the switch back rebuilds it.
    #[test]
    fn switch_away_mid_rebuild_keeps_the_copy_pinned() {
        let hub = loaded(Some(&copy()));
        assert_eq!(hub.rebuild_due_with(fresh(), VSYNTH), Some(copy()));
        hub.set_card(CardMode::Vc1);
        assert!(!hub.take_rebuild_answer(), "no rebuild runs");
        assert!(!hub.rebuild_pending(), "the card's captures are kept");
        assert!(hub.work_copy_pinned());
        assert_eq!(saved(&hub), pinned(copy()), "pinned in the saved text");
        let text = hub.work_copy_text();
        assert!(!hub.keep_work_copy(Some(&part(1, Vec::new())), CardMode::Vc1, hub.work.epoch()));
        assert_eq!(hub.work_copy_text(), text, "a card OS leaves the copy");

        hub.set_card(CardMode::VSynth);
        assert_eq!(hub.rebuild_due_with(Some(RestoreReport::NotRequested), VSYNTH), Some(pinned(copy())), "rebuilt on the way back");
        hub.stop();
    }

    /// `work-copy` sorts after `machine-state`, so it arrives after the engine started: the
    /// decision waits for it. A copy that comes after a capture replaced it rebuilds nothing.
    #[test]
    fn the_copy_may_arrive_after_the_engine_started() {
        let hub = loaded(None);
        assert_eq!(hub.rebuild_due_with(fresh(), VSYNTH), None, "no copy yet");
        WorkCopyField::new(Arc::clone(&hub)).set(encode_base64(&copy().encode()));
        assert!(hub.work_copy_pinned());
        assert_eq!(hub.rebuild_due_with(fresh(), VSYNTH), Some(copy()));
        hub.stop();

        let hub = loaded(None);
        assert_eq!(hub.rebuild_due_with(fresh(), VSYNTH), None);
        assert!(hub.keep_work_copy(Some(&part(1, Vec::new())), CardMode::VSynth, hub.work.epoch()));
        WorkCopyField::new(Arc::clone(&hub)).set(encode_base64(&copy().encode()));
        assert!(!hub.work_copy_pinned());
        assert_eq!(hub.rebuild_due_with(fresh(), VSYNTH), None, "a capture came first");
        hub.stop();
    }

    /// A rebuild that did not bring everything back keeps the loaded copy, failed samples and
    /// all; so does one that failed.
    #[test]
    fn a_partial_rebuild_pins_the_copy() {
        let hub = loaded(Some(&copy()));
        assert!(hub.rebuild_due_with(fresh(), VSYNTH).is_some());
        let text = hub.work_copy_text();
        hub.finish_rebuild(rebuilt(1));
        assert!(hub.work_copy_pinned());
        assert_eq!(
            hub.rebuild_note().as_deref(),
            Some(
                "Rebuilt your work from its saved copy: 1 patches, 0 samples (snapshot format version 9, this build is \
                 version 8). 1 samples could not be rebuilt; the saved copy is kept."
            )
        );
        assert!(!hub.keep_work_copy(Some(&part(1, Vec::new())), CardMode::VSynth, hub.work.epoch()));
        assert_eq!(hub.work_copy_text(), text);
        hub.stop();

        let hub = loaded(Some(&copy()));
        assert!(hub.rebuild_due_with(fresh(), VSYNTH).is_some());
        hub.finish_rebuild(Err(vxt_engine::disk::DiskError::NotVSynth));
        assert!(hub.work_copy_pinned());
        let note = hub.rebuild_note().expect("a note");
        assert!(note.starts_with(&format!("Saved state not used: {REASON}.")) && note.ends_with("the saved copy is kept."), "{note}");
        hub.stop();
    }

    /// The host loads `text` as the work copy, with a delta, into a running engine (see
    /// [`loaded`]).
    fn loaded_text(text: &str) -> Arc<Hub> {
        let hub = loaded(None);
        WorkCopyField::new(Arc::clone(&hub)).set(text.to_owned());
        hub
    }

    /// The machine holding `copy()`'s work: its slot, its edit buffer (the edited mark aside) and
    /// its sample under the same OS name, among other work.
    fn holding_the_work() -> PatchPart {
        let mut edit = [4; BODY_LEN];
        edit[0] = 0;
        PatchPart {
            current_patch: 16,
            edit_buffer: edit,
            edited: false,
            project_saved: false,
            slots: vec![(7, [9; BODY_LEN]), (16, [5; BODY_LEN])],
            samples: vec![listed(225, "Tone"), listed(226, "Other")],
        }
    }

    /// A rebuild that did not bring everything back pins the copy in the saved text too, so the
    /// pin holds when the project is opened again: the delta saved since then restores, but the
    /// copy stays pinned and a refresh of the machine (which lacks the failed sample) leaves the
    /// saved text as it is. The same for a rebuild that failed, and for one that never ran.
    #[test]
    fn a_partial_rebuilds_pin_is_saved_with_the_copy() {
        type End<'a> = (&'a str, &'a dyn Fn(&Hub));
        let ends: [End<'_>; 3] = [
            ("partial", &|hub| hub.finish_rebuild(rebuilt(1))),
            ("failed", &|hub| hub.finish_rebuild(Err(vxt_engine::disk::DiskError::NotVSynth))),
            ("interrupted", &|hub| {
                hub.restart_for_host(Path::new(crate::hub::tests::MISSING));
                assert!(!hub.send_rebuild(copy()));
            }),
        ];
        for (what, end) in ends {
            let hub = loaded(Some(&copy()));
            assert!(!saved(&hub).pinned, "{what}: loaded as saved");
            assert!(hub.rebuild_due_with(fresh(), VSYNTH).is_some());
            end(&hub);
            assert!(hub.work_copy_pinned(), "{what}");
            let text = hub.work_copy_text();
            assert_eq!(saved(&hub), WorkCopy { pinned: true, ..copy() }, "{what}: the saved copy is the loaded one, pinned");
            hub.stop();

            // The project opened again: the delta the session saved restores.
            let hub = loaded_text(&text);
            assert!(hub.work_copy_pinned(), "{what}");
            assert_eq!(hub.rebuild_due_with(Some(RestoreReport::Restored), VSYNTH), None);
            assert!(hub.work_copy_pinned(), "{what}: a restored delta does not unpin a pinned copy");
            assert!(!hub.keep_work_copy(Some(&part(1, vec![listed(225, "Other")])), CardMode::VSynth, hub.work.epoch()));
            assert_eq!(hub.work_copy_text(), text, "{what}: the refresh leaves the saved copy");
            hub.stop();
        }
    }

    /// A pinned copy unpins once a refresh sees its work back in the machine: every slot of the
    /// copy with its body, the edit buffer (its edited mark aside), every sample under its OS
    /// name. Until then the refresh leaves it.
    #[test]
    fn a_pinned_copy_unpins_when_its_work_is_back() {
        let text = encode_base64(&WorkCopy { pinned: true, ..copy() }.encode());
        let hub = loaded_text(&text);
        assert_eq!(hub.rebuild_due_with(Some(RestoreReport::Restored), VSYNTH), None);
        let refresh = |p: &PatchPart| hub.keep_work_copy(Some(p), CardMode::VSynth, hub.work.epoch());
        let full = holding_the_work();
        let not_back: Vec<(&str, PatchPart)> = vec![
            ("the sample is missing", PatchPart { samples: vec![listed(226, "Other")], ..full.clone() }),
            ("another slot body", PatchPart { slots: vec![(16, [6; BODY_LEN])], ..full.clone() }),
            ("the slot is factory", PatchPart { slots: Vec::new(), ..full.clone() }),
            ("another edit buffer", PatchPart { edit_buffer: [8; BODY_LEN], ..full.clone() }),
        ];
        for (what, p) in &not_back {
            assert!(!refresh(p), "{what}");
            assert!(hub.work_copy_pinned(), "{what}");
            assert_eq!(*hub.work_copy_text(), text, "{what}");
        }
        assert!(refresh(&full), "the work is back: the refresh writes the machine's copy");
        assert!(!hub.work_copy_pinned());
        let now = saved(&hub);
        assert!(!now.pinned);
        assert_eq!(now.samples.iter().map(|f| (f.number, f.os_name.as_str())).collect::<Vec<_>>(), [(225, "Tone")], "the store's file");
        hub.stop();
    }

    /// Reset to factory unpins a pinned copy (and drops it).
    #[test]
    fn reset_unpins_a_pinned_copy() {
        let hub = loaded_text(&encode_base64(&WorkCopy { pinned: true, ..copy() }.encode()));
        assert!(hub.work_copy_pinned());
        assert!(hub.reset_to_factory());
        assert!(!hub.work_copy_pinned());
        assert!(hub.keep_work_copy(Some(&part(1, Vec::new())), CardMode::VSynth, hub.work.epoch()));
        assert!(!saved(&hub).pinned);
        hub.stop();
    }

    #[test]
    fn a_full_rebuild_unpins_it() {
        let hub = loaded(Some(&copy()));
        assert!(hub.rebuild_due_with(fresh(), VSYNTH).is_some());
        assert_eq!(
            hub.restore_note_with(fresh()).as_deref(),
            Some(&*format!("Saved state not used: {REASON}. Started fresh. Rebuilding your work from its saved copy\u{2026}"))
        );
        hub.finish_rebuild(rebuilt(0));
        assert!(!hub.work_copy_pinned());
        let done = format!("Rebuilt your work from its saved copy: 1 patches, 1 samples ({REASON}).");
        assert_eq!(hub.rebuild_note().as_deref(), Some(&*done));
        assert_eq!(hub.restore_note_with(fresh()).as_deref(), Some(&*done), "the editor shows it");
        assert!(hub.saved.is_dirty(), "the rebuilt work is saved again");
        assert!(saved(&hub).pinned, "pinned in the saved text while the rebuild ran");
        assert!(hub.keep_work_copy(Some(&part(1, Vec::new())), CardMode::VSynth, hub.work.epoch()));
        assert!(!saved(&hub).pinned, "the copy follows the machine again");
        hub.stop();

        // A copy saved pinned: a full rebuild unpins it too.
        let hub = loaded_text(&encode_base64(&WorkCopy { pinned: true, ..copy() }.encode()));
        assert!(hub.rebuild_due_with(fresh(), VSYNTH).is_some());
        hub.finish_rebuild(rebuilt(0));
        assert!(!hub.work_copy_pinned());
        assert!(hub.keep_work_copy(Some(&part(1, Vec::new())), CardMode::VSynth, hub.work.epoch()));
        assert!(!saved(&hub).pinned);
        hub.stop();
    }

    /// A rebuild that gives a sample another number (the copy's numbers had a gap the OS filled):
    /// its file moves to the new number, so the next refresh keeps both samples' files.
    #[test]
    fn a_renumbered_sample_keeps_its_file() {
        let mut store = SampleStore::default();
        store.insert(225, "Tone", "tone.wav", vec![1]);
        store.insert(226, "Stale", "stale.wav", vec![2]);
        store.insert(230, "Gap Tone", "gap.wav", vec![3]);
        let before = store.generation();
        store.renumber(&[(230, "Gap Tone", 226, "Gap Tone")]);
        let kept: Vec<_> = store.files().map(|f| (f.number, f.os_name.as_str(), f.file_name.as_str(), f.bytes.clone())).collect();
        assert_eq!(kept, [(225, "Tone", "tone.wav", vec![1]), (226, "Gap Tone", "gap.wav", vec![3])], "the stale 226 goes");
        assert!(store.generation() > before);
        store.renumber(&[]);
        // A file at the saved number that is not the copy's sample (another OS name) stays put.
        let mut other = SampleStore::default();
        other.insert(230, "Someone Else", "else.wav", vec![4]);
        other.renumber(&[(230, "Gap Tone", 226, "Gap Tone")]);
        assert_eq!(numbers(&other), [230]);

        let mut gap = copy();
        gap.samples.push(vxt_engine::SampleFile {
            number: 230,
            os_name: "Gap Tone".into(),
            file_name: "gap.wav".into(),
            edited: false,
            bytes: vec![7; 8],
        });
        let hub = loaded(Some(&gap));
        assert!(hub.rebuild_due_with(fresh(), VSYNTH).is_some());
        let Ok(FlowReply::WorkRestored(mut done)) = rebuilt(0) else { unreachable!() };
        done.samples = 2;
        done.restored = vec![back(225, 225, "Tone"), back(230, 226, "Gap Tone")];
        hub.finish_rebuild(Ok(FlowReply::WorkRestored(done)));
        assert!(!hub.work_copy_pinned());
        assert_eq!(hub.with_sample_store(|s| numbers(s)), [225, 226]);
        let listing = vec![listed(225, "Tone"), listed(226, "Gap Tone")];
        assert!(hub.keep_work_copy(Some(&part(16, listing)), CardMode::VSynth, hub.work.epoch()));
        let files: Vec<_> = saved(&hub).samples.into_iter().map(|f| (f.number, f.file_name, f.bytes)).collect();
        assert_eq!(files, [(225, "tone.wav".to_owned(), vec![6; 8]), (226, "gap.wav".to_owned(), vec![7; 8])], "both files are in the copy");
        hub.stop();
    }

    /// A rebuild whose samples the OS names otherwise than the copy (it does not keep characters
    /// a FAT name cannot hold): each file follows its sample to the OS's name, and its number,
    /// so the next refresh keeps them all.
    #[test]
    fn a_renamed_sample_keeps_its_file() {
        let mut store = SampleStore::default();
        store.insert(226, "Hit:Snare", "snare.wav", vec![2]);
        store.renumber(&[(226, "Hit:Snare", 226, "Hit_Snare")]);
        assert_eq!(store.files().map(|f| (f.number, f.os_name.as_str())).collect::<Vec<_>>(), [(226, "Hit_Snare")]);

        let mut renamed = copy();
        for (number, name, file) in [(226, "808 Kick", "kick.wav"), (227, "Hit:Snare", "snare.wav")] {
            renamed.samples.push(vxt_engine::SampleFile {
                number,
                os_name: name.into(),
                file_name: file.into(),
                edited: false,
                bytes: vec![u8::try_from(number % 256).expect("small"); 8],
            });
        }
        let hub = loaded(Some(&renamed));
        assert!(hub.rebuild_due_with(fresh(), VSYNTH).is_some());
        let Ok(FlowReply::WorkRestored(mut done)) = rebuilt(0) else { unreachable!() };
        done.samples = 3;
        done.restored = vec![back(225, 225, "Tone"), back(226, 226, "808 Kick"), back(227, 228, "Hit_Snare")];
        hub.finish_rebuild(Ok(FlowReply::WorkRestored(done)));
        assert!(!hub.work_copy_pinned());
        let listing = vec![listed(225, "Tone"), listed(226, "808 Kick"), listed(228, "Hit_Snare")];
        assert!(hub.keep_work_copy(Some(&part(16, listing)), CardMode::VSynth, hub.work.epoch()));
        let files: Vec<_> = saved(&hub).samples.into_iter().map(|f| (f.number, f.os_name, f.file_name)).collect();
        assert_eq!(
            files,
            [
                (225, "Tone".to_owned(), "tone.wav".to_owned()),
                (226, "808 Kick".to_owned(), "kick.wav".to_owned()),
                (228, "Hit_Snare".to_owned(), "snare.wav".to_owned())
            ],
            "every file is in the copy, under the OS's number and name"
        );
        hub.stop();
    }

    /// A host save during the rebuild gets the loaded copy, pinned (see
    /// `a_partial_rebuilds_pin_is_saved_with_the_copy`).
    #[test]
    fn host_save_during_a_rebuild_returns_the_loaded_copy() {
        let hub = loaded(Some(&copy()));
        let field = WorkCopyField::new(Arc::clone(&hub));
        assert!(hub.rebuild_due_with(fresh(), VSYNTH).is_some());
        let pinned = encode_base64(&WorkCopy { pinned: true, ..copy() }.encode());
        assert!(!hub.keep_work_copy(Some(&part(1, Vec::new())), CardMode::VSynth, hub.work.epoch()));
        assert_eq!(field.map(String::clone), pinned);
        hub.stop();
    }

    /// A copy that does not decode is not rebuilt; the note says so, after why the delta was not
    /// used.
    #[test]
    fn a_damaged_copy_is_ignored_with_a_note() {
        let hub = loaded(None);
        WorkCopyField::new(Arc::clone(&hub)).set("not base64!".into());
        assert_eq!(hub.rebuild_due_with(fresh(), VSYNTH), None);
        let note = hub.rebuild_note().expect("a note");
        assert!(
            note.starts_with(&format!("Saved state not used: {REASON}. Started fresh.")) && note.contains("could not be read"),
            "{note}"
        );
        assert!(!hub.work_copy_pinned(), "damaged: the next refresh replaces it");
        hub.stop();
    }

    /// The hub reads samples back from the internal disk itself, with no editor: one at a time,
    /// only while the synth is idle, only unedited samples, each once per engine run.
    #[test]
    fn the_hub_reads_samples_back_without_the_editor() {
        let hub = Hub::new();
        let listing = vec![listed(225, "Pad"), listed(226, "Lost"), UserSample { edited: true, ..listed(230, "Take 1") }];
        assert!(hub.keep_work_copy(Some(&part(0, listing)), CardMode::VSynth, hub.work.epoch()));
        let mut sent = Vec::new();
        hub.read_back_step(false, || None, |n, _| {
            sent.push(n);
            true
        });
        assert_eq!(sent, [0u16; 0], "not while the synth is busy");
        for _ in 0..2 {
            hub.read_back_step(true, || None, |n, _| {
                sent.push(n);
                true
            });
        }
        assert_eq!(sent, [225], "one at a time");
        let flagged = |hub: &Hub| hub.flagged_samples().iter().map(|s| s.number).collect::<Vec<_>>();
        assert_eq!(flagged(&hub), [230], "an edited sample at once");
        let mut answers = vec![Ok(DiskReply::ProjectWave(Some(AudioFile { name: "225 Pad.wav".into(), bytes: vec![5; 64] })))].into_iter();
        hub.read_back_step(true, || answers.next(), |n, _| {
            sent.push(n);
            true
        });
        assert_eq!(hub.with_sample_store(|s| numbers(s)), [225]);
        assert!(hub.saved.is_dirty(), "the work copy is saved again");
        assert_eq!(sent, [225, 226], "the next one is asked for");
        let mut answers = vec![Ok(DiskReply::ProjectWave(None))].into_iter();
        hub.read_back_step(true, || answers.next(), |n, _| {
            sent.push(n);
            true
        });
        assert_eq!(sent, [225, 226], "each once per engine run");
        assert_eq!(flagged(&hub), [226, 230]);
        hub.stop();
    }

    /// The read-back copies the internal disk on the emulation thread, so it waits for the synth
    /// to be idle and not playing, with the last change settled, as captures do
    /// (`SavedState::is_quiet`): no transport playing, no note held, no note-on in the last
    /// `NOTE_QUIET` of processed audio, no sound in the last `SOUND_QUIET` of it, no change in the
    /// last `SETTLE`.
    #[test]
    fn the_read_back_waits_while_the_user_plays() {
        use std::time::Duration;

        use crate::state::{Change, NOTE_QUIET, SETTLE, SOUND_QUIET};
        let hub = Hub::new();
        let t0 = Instant::now();
        assert!(hub.read_back_gate(true, t0), "idle and quiet");
        assert!(!hub.read_back_gate(false, t0), "the synth is busy");

        hub.saved.note_change(Change::Edit);
        let input = Instant::now();
        assert!(!hub.read_back_gate(true, input + Duration::from_millis(500)), "panel input");
        assert!(hub.read_back_gate(true, input + SETTLE));

        // The host processes `audio` in 10 ms blocks.
        let process = |playing: bool, audio: Duration, swing: f32| {
            for _ in 0..audio.as_millis() / 10 {
                hub.saved.note_block(playing, 480, 48_000.0, Instant::now());
                hub.saved.note_output(swing);
            }
        };
        let late = Instant::now() + Duration::from_hours(1);
        hub.saved.note_midi(&[0x90, 60, 100]);
        process(false, NOTE_QUIET, 0.0);
        assert!(!hub.read_back_gate(true, late), "a note is held, however long");
        hub.saved.note_midi(&[0x80, 60, 0]);
        assert!(hub.read_back_gate(true, late), "released, NOTE_QUIET of audio after its note-on");
        hub.saved.note_midi(&[0x90, 60, 100]);
        hub.saved.note_midi(&[0x80, 60, 0]);
        process(false, Duration::from_secs(1), 0.0);
        // Read while blocks come (a host that stops processing ends the note-on's window).
        let soon = || Instant::now() + SETTLE;
        assert!(!hub.read_back_gate(true, soon()), "a note-on a second of audio ago");
        process(false, NOTE_QUIET.saturating_sub(Duration::from_secs(1)), 0.0);
        assert!(hub.read_back_gate(true, soon()));

        process(true, Duration::from_millis(10), 0.0);
        assert!(!hub.read_back_gate(true, late), "the transport plays");
        process(false, Duration::from_millis(10), 0.2);
        assert!(!hub.read_back_gate(true, late), "the output sounds");
        process(false, SOUND_QUIET, 0.0);
        assert!(hub.read_back_gate(true, late));

        hub.stop();
    }

    fn audio(name: &str, byte: u8) -> AudioFile {
        AudioFile { name: name.into(), bytes: vec![byte; 4] }
    }

    fn wave(file: &str, number: u16, name: &str) -> ImportedWave {
        ImportedWave { file: file.into(), staged: number, number, name: name.into(), from: None }
    }

    #[test]
    fn imported_waves_are_paired_with_the_files_sent_by_name() {
        let mut store = SampleStore::default();
        let sent = SentFiles::new(vec![audio("a.wav", 1), audio("b.wav", 2), audio("b.wav", 3)]);
        keep_imported(&mut store, &[wave("b.wav", 226, "b"), wave("a.wav", 225, "a"), wave("c.wav", 227, "c")], &sent);
        let files: Vec<_> = store.files().map(|f| (f.number, f.os_name.as_str(), f.file_name.as_str(), f.bytes[0])).collect();
        assert_eq!(files, [(225, "a", "a.wav", 1), (226, "b", "b.wav", 2)], "an ambiguous name keeps the first file");
    }

    #[test]
    fn a_folders_samples_are_named_by_their_last_path_part() {
        let files = vec![
            ProjectFile { path: "Song/Patch/001 Lead.p00".into(), bytes: vec![0; 4] },
            ProjectFile { path: "Song/Wave/226 Pad.wav".into(), bytes: vec![7; 4] },
            ProjectFile { path: "Song/Wave/227 Hit.AIF".into(), bytes: vec![8; 4] },
            ProjectFile { path: "Song/226 Pad.wav".into(), bytes: vec![9; 4] },
            ProjectFile { path: "Song/Other/228 Pad.wav".into(), bytes: vec![9; 4] },
        ];
        let sent = SentFiles::from_folder(&files);
        let mut store = SampleStore::default();
        keep_imported(&mut store, &[wave("226 Pad.wav", 300, "Pad")], &sent);
        assert_eq!(store.files().map(|f| (f.number, f.bytes[0])).collect::<Vec<_>>(), [(300, 7)]);

        let mut store = SampleStore::default();
        keep_project(&mut store, &[226, 227], &sent);
        let kept: Vec<_> = store.files().map(|f| (f.number, f.os_name.as_str(), f.file_name.as_str(), f.bytes[0])).collect();
        assert_eq!(kept, [(226, "", "226 Pad.wav", 7), (227, "", "227 Hit.AIF", 8)], "named at the next prune");
    }
}
