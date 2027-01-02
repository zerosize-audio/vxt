//! The settings a new instance starts from: the buffer, DAW sync, the 3D background and the
//! editor's window scale.
//!
//! They are kept in `settings.txt` in the application support folder, as `key = value` lines like
//! `config.txt`:
//!
//! ```text
//! buffer = low
//! daw-sync = off
//! 3d-background = on
//! 3d-opacity = 0.048
//! hd-scale = 0.75
//! ```
//!
//! A missing key, or a value that can't be read, falls back to the built-in default for that key
//! alone. Keys this build does not use, such as those of the editor's removed skins, are ignored, and
//! a write keeps them. A project's own values override these for its instance, and
//! loading one never writes the file: only a change the user makes in the editor does
//! ([`Global::remember`]). Instances already open keep their own settings.
//!
//! `hd-scale` is over the editor's 1280 × 960 canvas. Files from before the canvas doubled have
//! `scale-hd`, over a 640 × 480 screen: it is read at half, so the window keeps its size.

use std::fs;
use std::path::{Path, PathBuf};

use crate::buffer::Buffer;
use crate::config;
use crate::native_ui::bg3d::DEFAULT_OPACITY;
use crate::window_scale;

/// The file's name in the application support folder.
pub const FILE: &str = "settings.txt";

/// The range `scale-hd` was read in, before the canvas doubled.
const OLD_SCALE_RANGE: (f32, f32) = (0.6, 2.5);

/// The global settings, with the built-in defaults for what the file does not say.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Settings {
    pub buffer: Buffer,
    pub daw_sync: bool,
    /// The 3D background behind the native editors.
    pub bg3d: bool,
    /// How opaque the 3D background is, 0 to 1.
    pub bg3d_opacity: f32,
    /// The window's scale over the editor's design size (see `window_scale`).
    pub scale: f32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            buffer: Buffer::DEFAULT,
            daw_sync: true,
            bg3d: true,
            bg3d_opacity: DEFAULT_OPACITY,
            scale: window_scale::default_scale(),
        }
    }
}

impl Settings {
    /// The settings in `text`, key by key, with the defaults for missing or unreadable values.
    #[must_use]
    pub fn parse(text: &str) -> Self {
        let defaults = Self::default();
        let value = |key| config::line_value(text, key);
        Self {
            buffer: value("buffer")
                .and_then(Buffer::from_name)
                .unwrap_or(defaults.buffer),
            daw_sync: value("daw-sync")
                .and_then(parse_on_off)
                .unwrap_or(defaults.daw_sync),
            bg3d: value("3d-background")
                .and_then(parse_on_off)
                .unwrap_or(defaults.bg3d),
            bg3d_opacity: value("3d-opacity")
                .and_then(|value| value.parse().ok())
                .filter(|opacity| (0.0..=1.0).contains(opacity))
                .unwrap_or(defaults.bg3d_opacity),
            scale: value("hd-scale")
                .and_then(parse_scale)
                .or_else(|| value("scale-hd").and_then(parse_old_scale).map(|old| old / 2.0))
                .unwrap_or(defaults.scale),
        }
    }

    /// The settings in `dir`'s file; the defaults without a folder or a readable file.
    #[must_use]
    pub fn load(dir: Option<&Path>) -> Self {
        dir.and_then(|dir| fs::read_to_string(dir.join(FILE)).ok())
            .map_or_else(Self::default, |text| Self::parse(&text))
    }
}

fn parse_on_off(value: &str) -> Option<bool> {
    match value.to_ascii_lowercase().as_str() {
        "on" => Some(true),
        "off" => Some(false),
        _ => None,
    }
}

/// A scale in the editor's range.
fn parse_scale(value: &str) -> Option<f32> {
    let (min, max) = window_scale::scale_range();
    value.parse::<f32>().ok().filter(|scale| (min..=max).contains(scale))
}

/// An old `scale-hd`, in the range it was read in before the canvas doubled.
fn parse_old_scale(value: &str) -> Option<f32> {
    let (min, max) = OLD_SCALE_RANGE;
    value.parse::<f32>().ok().filter(|scale| (min..=max).contains(scale))
}

/// One setting the user changed in the editor.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Change {
    Buffer(Buffer),
    DawSync(bool),
    Bg3d(bool),
    Bg3dOpacity(f32),
    /// The window scale the grip left the window at.
    Scale(f32),
}

impl Change {
    /// The change as its key and value in the file.
    fn line(self) -> (&'static str, String) {
        match self {
            Self::Buffer(buffer) => ("buffer", buffer.name().to_owned()),
            Self::DawSync(on) => ("daw-sync", (if on { "on" } else { "off" }).to_owned()),
            Self::Bg3d(on) => ("3d-background", (if on { "on" } else { "off" }).to_owned()),
            Self::Bg3dOpacity(opacity) => ("3d-opacity", format!("{opacity}")),
            // The shortest text that reads back as the same `f32`, so the window opens at the
            // very size it had.
            Self::Scale(scale) => ("hd-scale", format!("{scale}")),
        }
    }
}

/// Set `change`'s line in `dir`'s file, keeping every other line, and replace the file atomically.
///
/// # Errors
/// Any I/O error from creating the folder or writing the file.
pub fn save(dir: &Path, change: Change) -> std::io::Result<()> {
    // A missing or unreadable file is treated as empty.
    let old = fs::read_to_string(dir.join(FILE)).unwrap_or_default();
    let (key, value) = change.line();
    config::write_atomic(dir, FILE, &config::with_line(&old, key, &value))
}

/// The folder the global settings live in: the application support folder, or none in unit tests,
/// so a test never reads or writes the user's own settings (tests pass a folder of their own).
#[must_use]
pub fn global_dir() -> Option<PathBuf> {
    if cfg!(test) {
        None
    } else {
        config::app_support_dir()
    }
}

/// The global settings an instance started from, and the folder the user's changes go to.
#[derive(Debug, Default)]
pub struct Global {
    dir: Option<PathBuf>,
    start: Settings,
}

impl Global {
    /// Read the settings in `dir` (none: the defaults, and changes are not kept).
    #[must_use]
    pub fn load(dir: Option<PathBuf>) -> Self {
        let start = Settings::load(dir.as_deref());
        Self { dir, start }
    }

    /// The settings as they were when this instance started.
    #[must_use]
    pub const fn start(&self) -> &Settings {
        &self.start
    }

    /// Keep a change the user made in the editor for new instances. Called only from the editor's
    /// controls, never for a restored project. Runs on the editor's thread; a failure is ignored,
    /// since this instance keeps the setting in its own state either way.
    pub fn remember(&self, change: Change) {
        if let Some(dir) = &self.dir {
            let _ = save(dir, change);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A fresh, empty folder for one test, removed when dropped.
    pub(crate) struct TempDir(pub(crate) PathBuf);

    impl TempDir {
        pub(crate) fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("vxt-settings-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("temp folder");
            Self(dir)
        }

        pub(crate) fn file(&self) -> PathBuf {
            self.0.join(FILE)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn every_key_round_trips() {
        let dir = TempDir::new("round-trip");
        let changes = [
            Change::Buffer(Buffer::Lowest),
            Change::DawSync(false),
            Change::Bg3d(false),
            Change::Bg3dOpacity(0.5),
            Change::Scale(0.75),
        ];
        for change in changes {
            save(&dir.0, change).expect("written");
        }
        let loaded = Settings::load(Some(&dir.0));
        assert_eq!(loaded.buffer, Buffer::Lowest);
        assert!(!loaded.daw_sync);
        assert!(!loaded.bg3d);
        assert!((loaded.bg3d_opacity - 0.5).abs() < 1e-6);
        assert!((loaded.scale - 0.75).abs() < 1e-3);
        // Saving a key again replaces its line.
        save(&dir.0, Change::DawSync(true)).expect("written");
        assert!(Settings::load(Some(&dir.0)).daw_sync);
        let text = fs::read_to_string(dir.file()).expect("file");
        assert_eq!(text.lines().count(), 5, "{text}");
        assert_eq!(
            fs::read_dir(&dir.0).expect("folder").count(),
            1,
            "no temporary file is left behind"
        );
    }

    /// A saved scale opens the window at the very size it was saved at: the default, and every
    /// scale the grip can reach.
    #[test]
    fn a_saved_scale_reopens_at_the_same_size() {
        let dir = TempDir::new("scale-size");
        let design = crate::editor_size();
        let (min, max) = window_scale::scale_range();
        let steps = (0..=190_u8).map(|i| min + f32::from(i) * 0.01);
        for scale in std::iter::once(window_scale::default_scale()).chain(steps) {
            let scale = scale.min(max);
            save(&dir.0, Change::Scale(scale)).expect("written");
            let loaded = Settings::load(Some(&dir.0)).scale;
            assert_eq!(
                window_scale::scaled_size(design, loaded),
                window_scale::scaled_size(design, scale),
                "at {scale}"
            );
        }
    }

    /// A settings file from before the HD canvas doubled keeps its window size: `scale-hd` is read
    /// at half, and `hd-scale` wins when both are there.
    #[test]
    fn an_old_hd_scale_keeps_the_window_size() {
        let old = Settings::parse("scale-hd = 1.5\n");
        assert!((old.scale - 0.75).abs() < 1e-6);
        assert_eq!(window_scale::scaled_size(crate::editor_size(), old.scale), (960, 720));
        let both = Settings::parse("scale-hd = 1.5\nhd-scale = 1.0\n");
        assert!((both.scale - 1.0).abs() < 1e-6);
        assert!((Settings::parse("hd-scale = 2.0\n").scale - window_scale::default_scale()).abs() < 1e-6, "out of range");
        assert!((Settings::parse("scale-hd = 3.0\n").scale - window_scale::default_scale()).abs() < 1e-6, "old range");
    }

    #[test]
    fn the_3d_background_is_on_by_default_and_reads_on_or_off() {
        let dir = TempDir::new("bg3d");
        assert!(Settings::default().bg3d, "default");
        assert!(Settings::parse("").bg3d, "no key");
        assert!(Settings::parse("3d-background = ON\n").bg3d);
        assert!(!Settings::parse("3d-background = off\n").bg3d);
        save(&dir.0, Change::Bg3d(false)).expect("written");
        let text = fs::read_to_string(dir.file()).expect("file");
        assert_eq!(text, "3d-background = off\n");
        assert!(!Settings::load(Some(&dir.0)).bg3d);
        save(&dir.0, Change::Bg3d(true)).expect("written");
        assert!(Settings::load(Some(&dir.0)).bg3d);
    }

    #[test]
    fn a_missing_or_garbage_file_gives_the_defaults() {
        let dir = TempDir::new("garbage");
        assert_eq!(Settings::load(Some(&dir.0)), Settings::default(), "no file");
        assert_eq!(Settings::load(None), Settings::default(), "no folder");
        fs::write(dir.file(), [0xFF, 0xFE, 0x00, 0x80]).expect("written");
        assert_eq!(
            Settings::load(Some(&dir.0)),
            Settings::default(),
            "not text"
        );
        let garbage = "buffer = 12\ndaw-sync = maybe\n3d-background = yes\n3d-opacity = 7\nhd-scale = 9\nscale-hd = NaN\n= off\n";
        assert_eq!(Settings::parse(garbage), Settings::default());
        // A bad value only costs its own key.
        let mixed = Settings::parse("buffer = blue\ndaw-sync = off\nscale-hd = 2\n");
        assert_eq!(mixed.buffer, Buffer::DEFAULT);
        assert!(!mixed.daw_sync);
        assert!((mixed.scale - 1.0).abs() < 1e-6, "the old key, at half");
        assert!(mixed.bg3d);
    }

    /// A file from a build with the removed skins: its skin, backlight and LCD scale keys are ignored,
    /// every other key is honoured, and a write keeps those lines as they are.
    #[test]
    fn the_removed_skin_keys_are_ignored_and_kept() {
        let dir = TempDir::new("keeps");
        let config = "package = /Users/me/VSYNTHXTv202.zip\n";
        fs::write(dir.0.join("config.txt"), config).expect("written");
        let old = "# mine\nskin = lcd\nbacklight = amber\nscale-lcd = 1.0\nunknown = 7\nbuffer = lowest\npackage = /elsewhere.zip\n";
        fs::write(dir.file(), old).expect("written");
        let parsed = Settings::load(Some(&dir.0));
        assert_eq!(parsed.buffer, Buffer::Lowest);
        assert!((parsed.scale - window_scale::default_scale()).abs() < 1e-6, "scale-lcd is not a scale");
        save(&dir.0, Change::DawSync(false)).expect("written");
        let text = fs::read_to_string(dir.file()).expect("file");
        assert_eq!(
            text,
            format!("{old}daw-sync = off\n")
        );
        assert_eq!(
            fs::read_to_string(dir.0.join("config.txt")).expect("config"),
            config
        );
    }

    #[test]
    fn a_missing_folder_is_made_and_no_folder_is_a_no_op() {
        let dir = TempDir::new("nested");
        let nested = dir.0.join("a/b");
        let global = Global::load(Some(nested.clone()));
        global.remember(Change::DawSync(false));
        assert!(!Settings::load(Some(&nested)).daw_sync);
        Global::load(None).remember(Change::DawSync(false));
    }
}
