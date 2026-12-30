//! Headless engine for the V-Synth XT emulator.
//!
//! [`Engine::start`] runs a [`machine::Machine`] on a worker thread. The worker boots the user's
//! own OS package to the play screen (or loads the boot snapshot cached for that package), keeps a
//! lock-free ring of stereo 44.1 kHz frames filled, and applies MIDI that the audio side queues
//! through an [`AudioPort`]. No Roland data is shipped: the package is read from a path the user
//! chooses, and snapshots are only written to the cache directory.
//!
//! Licensed GPL-3.0-only because the DSP crates it depends on are.

pub mod card_sysex;
pub mod card_tables;
pub mod card_work;
pub mod controllers;
pub mod disk;
pub mod flow;
pub mod cache;
pub mod hd_render;
pub mod load_mute;
mod machine_id;
mod sealed;
pub mod p00;
pub mod patchbay;
pub mod pc_card;
pub mod patch_waves;
pub mod setup;
pub mod synth_state;
pub mod syx;
mod engine;
pub mod framebuffer;
mod port;
pub mod qos;
pub mod usage;
pub mod wavefile;
pub mod work_copy;
pub mod resample;
pub mod screen;
mod shared;
mod state;
mod warm;
mod worker;

pub use card_sysex::{CARD_PATCHES, CardImage, PatchNames};
pub use card_work::{CardWork, CardWorkError};
pub use pc_card::{CardCommand, CardFileError, CardFileReply, CardFileResult, CardStatus};
pub use engine::{CardMode, Config, Engine, EngineHandle, HdFrame, Options, PanelInput, Stats, Status, Switch};
#[cfg(feature = "profiling")]
pub use engine::ProfileCounters;
pub use synth_state::{SynthCatalog, SynthState, SysexImage};
pub use work_copy::{SampleFile, WORK_COPY_VERSION, WorkCopy, WorkCopyError};
pub use state::{release_snapshot_base, CardRead, PatchPart, PresetRead, RestoreReport, StateError, StateRequester, StateTiming, PREBUFFER, PREBUFFER_WAIT};
pub use framebuffer::Framebuffer;
pub use load_mute::{LoadHold, LoadMute};
pub use port::{AudioPort, MidiTap};
pub use resample::{CHUNK as CONVERTER_CHUNK, ENGINE_RATE, HostResampler, InputResampler};
