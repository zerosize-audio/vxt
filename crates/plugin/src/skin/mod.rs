//! The editor's shared look: the fonts, the status strip's LED and readout values, and the loading
//! view that stands in for the native editor until the engine can show one.

pub mod assets;

use std::sync::Arc;

use nih_plug_egui::egui::{Align2, Color32, FontData, FontDefinitions, FontFamily, FontId, Painter, Pos2, Rect, Vec2};

use crate::hub::Snapshot;
use crate::skin::assets::{JETBRAINS_MONO, ROBOTO_CONDENSED, ROBOTO_CONDENSED_BOLD};
use vxt_engine::{CardMode, Status};

/// Family name of the readout font.
const MONO: &str = "JetBrains Mono";
/// Family names of the Roboto Condensed faces (the loading screen's text).
const ROBOTO: &str = "Roboto Condensed";
const ROBOTO_BOLD: &str = "Roboto Condensed Bold";
/// Family names of the Geist faces (the native UI's text and numerals): the UI kit's.
const GEIST_UI: &str = zerosize_ui::text::SANS;
const GEIST_NUMERAL: &str = zerosize_ui::text::MONO;
/// Font definitions with the readout font and the Roboto Condensed faces added. Set once when the
/// editor opens.
#[must_use]
pub fn fonts() -> FontDefinitions {
    let mut fonts = FontDefinitions::default();
    fonts.font_data.insert(MONO.to_owned(), Arc::new(FontData::from_static(JETBRAINS_MONO)));
    fonts.families.insert(FontFamily::Name(MONO.into()), vec![MONO.to_owned()]);
    fonts.font_data.insert(ROBOTO.to_owned(), Arc::new(FontData::from_static(ROBOTO_CONDENSED)));
    fonts.families.insert(FontFamily::Name(ROBOTO.into()), vec![ROBOTO.to_owned()]);
    fonts.font_data.insert(ROBOTO_BOLD.to_owned(), Arc::new(FontData::from_static(ROBOTO_CONDENSED_BOLD)));
    fonts.families.insert(FontFamily::Name(ROBOTO_BOLD.into()), vec![ROBOTO_BOLD.to_owned()]);
    zerosize_ui::text::add_fonts(&mut fonts);
    fonts
}

/// The status LED's state, with its colour (the busy LED is amber).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Led {
    /// Booting or loading: amber.
    Busy,
    /// Ready with no dropouts: green.
    Ready,
    /// Ready with dropouts, or an error: red.
    Warn,
    /// No package: dim grey.
    Idle,
}

/// Shown on hover where the screens name a JIT compile backlog.
pub const COMPILING_TIP: &str = "Compiling the synth's code for this computer. Until it finishes, the CPU runs higher and audio can drop out. This happens once after an update or after the cache is cleared.";

/// The LED and the state word the status strip shows for a snapshot. `compiling` is the JIT
/// backlog's percent while one is shown: a ready engine with a backlog says COMPILING.
#[must_use]
pub fn state_of(snap: &Snapshot, compiling: Option<f32>) -> (Led, &'static str) {
    if snap.error.is_some() {
        return (Led::Warn, "ERROR");
    }
    match &snap.status {
        None if snap.package.is_none() => (Led::Idle, "NO PACKAGE"),
        None | Some(Status::Starting | Status::Booting { .. }) => (Led::Busy, "BOOTING\u{2026}"),
        Some(Status::LoadingSnapshot) => (Led::Busy, "LOADING\u{2026}"),
        Some(Status::Compiling { .. }) => (Led::Busy, "COMPILING\u{2026}"),
        Some(Status::Ready { .. }) if compiling.is_some() => (Led::Busy, "COMPILING\u{2026}"),
        Some(Status::Ready { .. }) => {
            let dropouts = snap.stats.map_or(0, |s| s.underrun_calls);
            (if dropouts > 0 { Led::Warn } else { Led::Ready }, "READY")
        }
        Some(Status::Failed(_)) => (Led::Warn, "ERROR"),
    }
}

/// The live readouts of the status strip.
pub struct Readouts {
    pub state: &'static str,
    pub speed: String,
    pub dropouts: String,
    /// The latency the audio has now: the setting's, or more while the engine keeps extra frames
    /// queued after drop-outs.
    pub latency: String,
    /// Set while the latency is above the setting's (which is what the host is told): explains it.
    pub latency_note: Option<String>,
}

/// The font family `name` at `size`, or `fallback` while egui has not bound the family yet. egui
/// applies fonts set in one pass from the next pass on, so the first frame after the editor opens
/// falls back.
#[must_use]
fn named(painter: &Painter, name: &str, size: f32, fallback: FontFamily) -> FontId {
    let family = FontFamily::Name(name.into());
    let bound = painter.ctx().fonts(|fonts| fonts.families().contains(&family));
    FontId::new(size, if bound { family } else { fallback })
}

/// The readout font at `size`.
#[must_use]
pub fn mono(painter: &Painter, size: f32) -> FontId {
    named(painter, MONO, size, FontFamily::Monospace)
}

/// Geist (weight 400) at `size`: the native UI's text.
#[must_use]
pub fn geist(painter: &Painter, size: f32) -> FontId {
    named(painter, GEIST_UI, size, FontFamily::Proportional)
}

/// Geist Mono (weight 400) at `size`: the native UI's numerals.
#[must_use]
pub fn geist_mono(painter: &Painter, size: f32) -> FontId {
    named(painter, GEIST_NUMERAL, size, FontFamily::Monospace)
}

/// What the screen shows instead of a native editor: the engine's state in words, with a bar, or
/// what to do.
#[derive(Clone, Debug, PartialEq)]
pub enum Loading {
    /// Starting, or ready but its editor not yet drawn.
    Starting,
    /// Booting from the package: the percentage of the boot cycles, 0 to 100.
    Booting(f32),
    /// Reading the cached boot snapshot. No percentage is known.
    ReadingSnapshot,
    /// Compiling the warm-up blocks the code cache did not hold: the percentage of them, 0 to 100.
    Compiling(f32),
    /// The engine could not start or stopped, with its message.
    Error(String),
    /// No package has been chosen.
    NoPackage,
    /// The engine runs an OS that has no native editor (not V-Synth XT OS 2.02): it plays, but its
    /// synth state is not published.
    NoEditor,
}

/// The loading view for a snapshot, or `None` when the native editor shows (`native_shown`). The
/// native editor waits for the engine to be ready: the V-Synth editor also for the synth state
/// (`engine_has_state`, which the engine publishes once it is ready on OS 2.02) and the card editors
/// for their image, which is what `native_shown` tells. `card` is the V-Card the engine runs.
#[must_use]
pub fn loading_of(snap: &Snapshot, card: CardMode, native_shown: bool, engine_has_state: bool) -> Option<Loading> {
    if let Some(error) = &snap.error {
        return Some(Loading::Error(error.clone()));
    }
    match &snap.status {
        None if snap.package.is_none() => Some(Loading::NoPackage),
        Some(Status::LoadingSnapshot) => Some(Loading::ReadingSnapshot),
        Some(Status::Booting { percent }) => Some(Loading::Booting(percent.clamp(0.0, 100.0))),
        Some(Status::Compiling { percent }) => Some(Loading::Compiling(percent.clamp(0.0, 100.0))),
        Some(Status::Failed(message)) => Some(Loading::Error(message.clone())),
        Some(Status::Ready { .. }) if native_shown => None,
        Some(Status::Ready { .. }) if card == CardMode::VSynth && !engine_has_state => Some(Loading::NoEditor),
        None | Some(Status::Starting | Status::Ready { .. }) => Some(Loading::Starting),
    }
}

/// The progress bar under a loading line.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Bar {
    /// No bar.
    Hidden,
    /// A known fraction, 0 to 1.
    Fraction(f32),
    /// Nothing known about the progress: a short segment sweeps along the track.
    Moving,
}

impl Loading {
    fn bar(&self) -> Bar {
        match self {
            Loading::Booting(percent) | Loading::Compiling(percent) => Bar::Fraction(percent / 100.0),
            Loading::Starting | Loading::ReadingSnapshot => Bar::Moving,
            Loading::Error(_) | Loading::NoPackage | Loading::NoEditor => Bar::Hidden,
        }
    }

    /// The state in words.
    fn line(&self) -> String {
        match self {
            Loading::Starting => "Starting\u{2026}".into(),
            Loading::Booting(percent) => format!("Booting the V-Synth XT OS\u{2026} {percent:.0}%"),
            Loading::Compiling(percent) => format!("Compiling for this computer\u{2026} {percent:.0}%"),
            Loading::ReadingSnapshot => "Loading saved state\u{2026}".into(),
            Loading::Error(_) => "The engine did not start".into(),
            Loading::NoPackage => "No package chosen".into(),
            Loading::NoEditor => "The editor needs V-Synth XT OS 2.02".into(),
        }
    }

    /// The line under the state, for what to do; `None` when there is nothing to do.
    fn hint(&self) -> Option<&'static str> {
        match self {
            Loading::Error(_) | Loading::NoPackage => Some("Choose the V-Synth XT OS package ZIP in SETUP"),
            Loading::NoEditor => Some("This OS still plays. Choose the 2.02 package in SETUP to edit its sounds."),
            Loading::Starting | Loading::Booting(_) | Loading::Compiling(_) | Loading::ReadingSnapshot => None,
        }
    }
}

/// The loading screen: the dark ground, the plugin's name, the state in words, a bar and, where
/// there is something to do, a hint. Fills `screen`. Asks for a repaint about 30 times a second, for
/// the moving bar and the boot percentage.
#[allow(clippy::cast_possible_truncation, reason = "the sweep phase is a fraction in 0..1, which f32 holds")]
pub fn draw_loading(painter: &Painter, screen: Rect, view: &Loading) {
    painter.ctx().request_repaint_after(std::time::Duration::from_millis(33));
    painter.rect_filled(screen, 0.0, LOADING_BG);
    let centre = screen.center();
    let accent = LOADING_ACCENT;
    painter.text(
        Pos2::new(centre.x, centre.y - 96.0),
        Align2::CENTER_TOP,
        "VXT EMULATOR",
        named(painter, ROBOTO_BOLD, 30.0, FontFamily::Proportional),
        accent,
    );
    painter.text(
        Pos2::new(centre.x, centre.y - 24.0),
        Align2::CENTER_TOP,
        view.line(),
        mono(painter, 16.0),
        LOADING_TEXT,
    );
    let track = Rect::from_min_size(Pos2::new(centre.x - LOADING_BAR / 2.0, centre.y + 12.0), Vec2::new(LOADING_BAR, 4.0));
    match view.bar() {
        Bar::Hidden => {}
        Bar::Fraction(fraction) => {
            painter.rect_filled(track, 0.0, LOADING_TRACK);
            let fill = Rect::from_min_size(track.min, Vec2::new(track.width() * fraction.clamp(0.0, 1.0), track.height()));
            painter.rect_filled(fill, 0.0, accent);
        }
        Bar::Moving => {
            painter.rect_filled(track, 0.0, LOADING_TRACK);
            let time = painter.ctx().input(|i| i.time);
            let phase = (time * 0.6).fract() as f32;
            let left = track.min.x + phase * (LOADING_BAR + LOADING_SWEEP) - LOADING_SWEEP;
            let segment = Rect::from_min_max(Pos2::new(left, track.min.y), Pos2::new(left + LOADING_SWEEP, track.max.y));
            painter.with_clip_rect(track).rect_filled(segment, 0.0, accent);
        }
    }
    let mut y = centre.y + 40.0;
    if let Loading::Error(message) = view {
        let shown: String = message.chars().take(90).collect();
        painter.text(Pos2::new(centre.x, y), Align2::CENTER_TOP, shown, named(painter, ROBOTO, 15.0, FontFamily::Proportional), LOADING_MUTED);
        y += 26.0;
    }
    if let Some(hint) = view.hint() {
        painter.text(Pos2::new(centre.x, y), Align2::CENTER_TOP, hint, named(painter, ROBOTO, 16.0, FontFamily::Proportional), LOADING_MUTED);
    }
}

/// Loading screen colours and bar sizes.
const LOADING_BG: Color32 = Color32::from_rgb(0x0B, 0x0C, 0x0E);
/// The accent of the title and the bar: the readout colour the window has always shown.
const LOADING_ACCENT: Color32 = Color32::from_rgb(0xFF, 0x5A, 0x3E);
const LOADING_TEXT: Color32 = Color32::from_rgb(0xE6, 0xE4, 0xDE);
const LOADING_MUTED: Color32 = Color32::from_rgb(0x9A, 0x9C, 0xA2);
const LOADING_TRACK: Color32 = Color32::from_rgb(0x2A, 0x2C, 0x31);
/// Width of the progress bar, and of the moving segment on an unknown one.
const LOADING_BAR: f32 = 360.0;
const LOADING_SWEEP: f32 = 96.0;

#[cfg(test)]
mod tests {
    use super::*;

    /// A snapshot with `status` (and a package unless `package` is `None`).
    fn snap(status: Option<Status>, package: Option<&str>, error: Option<&str>) -> Snapshot {
        Snapshot {
            package: package.map(Into::into),
            status,
            error: error.map(Into::into),
            stats: None,
        }
    }

    fn ready() -> Status {
        Status::Ready { from_cache: true, elapsed: std::time::Duration::ZERO }
    }

    #[test]
    fn the_loading_view_follows_the_engine_until_the_native_editor_can_show() {
        let vsynth = CardMode::VSynth;
        assert_eq!(loading_of(&snap(None, None, None), vsynth, false, false), Some(Loading::NoPackage));
        assert_eq!(loading_of(&snap(None, Some("a.zip"), None), vsynth, false, false), Some(Loading::Starting));
        assert_eq!(loading_of(&snap(Some(Status::Starting), Some("a.zip"), None), vsynth, false, false), Some(Loading::Starting));
        assert_eq!(
            loading_of(&snap(Some(Status::LoadingSnapshot), Some("a.zip"), None), vsynth, false, false),
            Some(Loading::ReadingSnapshot)
        );
        assert_eq!(
            loading_of(&snap(Some(Status::Booting { percent: 42.4 }), Some("a.zip"), None), vsynth, false, false),
            Some(Loading::Booting(42.4))
        );
        let compiling = snap(Some(Status::Compiling { percent: 63.4 }), Some("a.zip"), None);
        assert_eq!(loading_of(&compiling, vsynth, false, false), Some(Loading::Compiling(63.4)));
        assert_eq!(state_of(&compiling, None), (Led::Busy, "COMPILING\u{2026}"));
        assert_eq!(
            loading_of(&snap(Some(Status::Compiling { percent: 140.0 }), Some("a.zip"), None), vsynth, false, false),
            Some(Loading::Compiling(100.0))
        );
        assert_eq!(
            loading_of(&snap(Some(Status::Compiling { percent: -3.0 }), Some("a.zip"), None), vsynth, false, false),
            Some(Loading::Compiling(0.0))
        );
        assert_eq!(
            loading_of(&snap(Some(Status::Failed("bad zip".into())), Some("a.zip"), None), vsynth, true, true),
            Some(Loading::Error("bad zip".into()))
        );
        assert_eq!(
            loading_of(&snap(None, None, Some("no OS")), vsynth, false, false),
            Some(Loading::Error("no OS".into()))
        );
    }

    /// Ready, the V-Synth editor shows once the engine has published its state and the editor has
    /// synced it. Until then it is starting; without a published state the OS has no editor.
    #[test]
    fn a_ready_engine_starts_its_editor_or_says_the_os_has_none() {
        let ready = snap(Some(ready()), Some("a.zip"), None);
        assert_eq!(loading_of(&ready, CardMode::VSynth, true, true), None, "the native editor shows");
        assert_eq!(
            loading_of(&ready, CardMode::VSynth, false, true),
            Some(Loading::Starting),
            "the state is published but not synced yet"
        );
        assert_eq!(
            loading_of(&ready, CardMode::VSynth, false, false),
            Some(Loading::NoEditor),
            "ready with no synth state: final, the OS has no editor"
        );
    }

    /// VC-1 and VC-2 wait for their card editor's image, whatever the engine publishes.
    #[test]
    fn a_card_editor_is_starting_until_its_image_is_in() {
        let ready = snap(Some(ready()), Some("a.zip"), None);
        for card in [CardMode::Vc1, CardMode::Vc2] {
            assert_eq!(loading_of(&ready, card, false, false), Some(Loading::Starting), "{card:?} without an image");
            assert_eq!(loading_of(&ready, card, false, true), Some(Loading::Starting), "{card:?} with state");
            assert_eq!(loading_of(&ready, card, true, false), None, "{card:?} with its image");
        }
    }

    #[test]
    fn the_no_editor_view_says_what_to_do_under_its_line() {
        let view = Loading::NoEditor;
        assert_eq!(view.line(), "The editor needs V-Synth XT OS 2.02");
        assert_eq!(view.hint(), Some("This OS still plays. Choose the 2.02 package in SETUP to edit its sounds."));
        assert_eq!(view.bar(), Bar::Hidden);
        assert_eq!(Loading::NoPackage.hint(), Some("Choose the V-Synth XT OS package ZIP in SETUP"));
        assert_eq!(Loading::Starting.hint(), None);
    }

    #[test]
    fn boot_line_and_bar_follow_the_percentage() {
        assert_eq!(Loading::Booting(42.4).line(), "Booting the V-Synth XT OS\u{2026} 42%");
        assert!(matches!(Loading::Booting(42.4).bar(), Bar::Fraction(f) if (f - 0.424).abs() < 1e-6));
        assert_eq!(Loading::Compiling(63.4).line(), "Compiling for this computer\u{2026} 63%");
        assert_eq!(Loading::Compiling(63.4).bar(), Bar::Fraction(0.634));
        assert_eq!(Loading::ReadingSnapshot.bar(), Bar::Moving);
        assert_eq!(Loading::NoPackage.bar(), Bar::Hidden);
    }

    #[test]
    fn the_state_word_says_compiling_only_while_a_backlog_is_shown() {
        let ready = snap(Some(ready()), Some("a.zip"), None);
        assert_eq!(state_of(&ready, Some(42.0)), (Led::Busy, "COMPILING\u{2026}"));
        assert_eq!(state_of(&ready, None), (Led::Ready, "READY"));
    }
}
