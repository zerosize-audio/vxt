//! Skin support shared by the two front panels: the fonts, the loading view, the status readouts'
//! values and the LCD glass overlay. The panels themselves are in `crate::panels`; the LCD skin's
//! faceplate is [`xt_chassis`], rasterised with the helpers of [`chassis`].

pub mod assets;
pub mod chassis;
pub mod layout;
pub mod xt_caps;
pub mod xt_chassis;

use std::sync::Arc;

use nih_plug_egui::egui::{Align2, Color32, FontData, FontDefinitions, FontFamily, FontId, Painter, Pos2, Rect, Vec2};

use crate::hub::Snapshot;
use crate::skin::assets::{GEIST, GEIST_MONO, JETBRAINS_MONO, ROBOTO_CONDENSED, ROBOTO_CONDENSED_BOLD};
use crate::skin::layout::Backlight;
use vxt_engine::Status;

/// Family name of the readout font.
const MONO: &str = "JetBrains Mono";
/// Family names of the Roboto Condensed faces (the loading screen's text).
const ROBOTO: &str = "Roboto Condensed";
const ROBOTO_BOLD: &str = "Roboto Condensed Bold";
/// Family names of the Geist faces (the native UI's text and numerals).
const GEIST_UI: &str = "Geist";
const GEIST_NUMERAL: &str = "Geist Mono";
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
    fonts.font_data.insert(GEIST_UI.to_owned(), Arc::new(FontData::from_static(GEIST)));
    fonts.families.insert(FontFamily::Name(GEIST_UI.into()), vec![GEIST_UI.to_owned()]);
    fonts.font_data.insert(GEIST_NUMERAL.to_owned(), Arc::new(FontData::from_static(GEIST_MONO)));
    fonts.families.insert(FontFamily::Name(GEIST_NUMERAL.into()), vec![GEIST_NUMERAL.to_owned()]);
    fonts
}

/// Whether the device needs the 2x images: a scale factor of 1.5 or more.
#[must_use]
pub fn wants_2x(pixels_per_point: f32) -> bool {
    pixels_per_point >= 1.5
}

/// Subtle recessed glass inner bevel & faint top sheen painted over the original `320×240` LCD
/// of the hardware-copy panel (`SkinMode::Lcd`).
pub fn draw_lcd_glass_overlay(painter: &Painter, rect: Rect) {
    // Crisp dark recessed inner bezel border.
    painter.rect_stroke(
        rect,
        0.0,
        nih_plug_egui::egui::Stroke::new(1.5_f32, Color32::from_rgba_unmultiplied(0, 0, 0, 180)),
        nih_plug_egui::egui::StrokeKind::Inside,
    );
    // Very faint top-edge specular sheen so pixels stay 100% legible.
    let sheen = Rect::from_min_max(rect.min, Pos2::new(rect.max.x, rect.min.y + rect.height() * 0.22));
    painter.rect_filled(sheen, 0.0, Color32::from_rgba_unmultiplied(255, 255, 255, 8));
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

/// The LED and the state word the status strip shows for a snapshot.
#[must_use]
pub fn state_of(snap: &Snapshot) -> (Led, &'static str) {
    if snap.error.is_some() {
        return (Led::Warn, "ERROR");
    }
    match &snap.status {
        None if snap.package.is_none() => (Led::Idle, "NO PACKAGE"),
        None | Some(Status::Starting | Status::Booting { .. }) => (Led::Busy, "BOOTING\u{2026}"),
        Some(Status::LoadingSnapshot) => (Led::Busy, "LOADING\u{2026}"),
        Some(Status::Ready { .. }) if snap.old_state_kept => (Led::Warn, "OLD STATE KEPT"),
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
    pub latency: String,
}

/// The readout colour of a backlight.
#[must_use]
pub fn readout(backlight: Backlight) -> Color32 {
    match backlight {
        Backlight::Red => Color32::from_rgb(0xFF, 0x5A, 0x3E),
        Backlight::Amber => Color32::from_rgb(0xFF, 0xB4, 0x3A),
        Backlight::Green => Color32::from_rgb(0x7C, 0xE8, 0x5A),
    }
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

/// What the LCD shows instead of the engine's picture: the engine's state in words, with a bar.
#[derive(Clone, Debug, PartialEq)]
pub enum Loading {
    /// Starting, or ready but without a first picture yet.
    Starting,
    /// Booting from the package: the percentage of the boot cycles, 0 to 100.
    Booting(f32),
    /// Reading the cached boot snapshot. No percentage is known.
    ReadingSnapshot,
    /// The engine could not start or stopped, with its message.
    Error(String),
    /// No package has been chosen.
    NoPackage,
}

/// The loading view for a snapshot, or `None` when the live LCD should show: the engine is ready and
/// its first framebuffer has arrived (`first_frame`).
#[must_use]
pub fn loading_of(snap: &Snapshot, first_frame: bool) -> Option<Loading> {
    if let Some(error) = &snap.error {
        return Some(Loading::Error(error.clone()));
    }
    match &snap.status {
        None if snap.package.is_none() => Some(Loading::NoPackage),
        Some(Status::LoadingSnapshot) => Some(Loading::ReadingSnapshot),
        Some(Status::Booting { percent }) => Some(Loading::Booting(percent.clamp(0.0, 100.0))),
        Some(Status::Failed(message)) => Some(Loading::Error(message.clone())),
        Some(Status::Ready { .. }) if first_frame => None,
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
            Loading::Booting(percent) => Bar::Fraction(percent / 100.0),
            Loading::Starting | Loading::ReadingSnapshot => Bar::Moving,
            Loading::Error(_) | Loading::NoPackage => Bar::Hidden,
        }
    }

    /// The state in words.
    fn line(&self) -> String {
        match self {
            Loading::Starting => "Starting\u{2026}".into(),
            Loading::Booting(percent) => format!("Booting the V-Synth XT OS\u{2026} {percent:.0}%"),
            Loading::ReadingSnapshot => "Loading saved state\u{2026}".into(),
            Loading::Error(_) => "The engine did not start".into(),
            Loading::NoPackage => "No package chosen".into(),
        }
    }
}

/// The LCD's loading screen: the dark of the faceplate, the plugin's name, the state in words, a bar
/// and, for errors and no package, what to do. Fills `screen` (the LCD rect, 640 x 480).
/// Asks for a repaint about 30 times a second, for the moving bar and the boot percentage.
#[allow(clippy::cast_possible_truncation, reason = "the sweep phase is a fraction in 0..1, which f32 holds")]
pub fn draw_loading(painter: &Painter, screen: Rect, view: &Loading, backlight: Backlight) {
    painter.ctx().request_repaint_after(std::time::Duration::from_millis(33));
    painter.rect_filled(screen, 0.0, LOADING_BG);
    let centre = screen.center();
    let accent = readout(backlight);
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
    if matches!(view, Loading::Error(_) | Loading::NoPackage) {
        painter.text(
            Pos2::new(centre.x, y),
            Align2::CENTER_TOP,
            "Choose the V-Synth XT OS package ZIP in SETUP",
            named(painter, ROBOTO, 16.0, FontFamily::Proportional),
            LOADING_MUTED,
        );
    }
}

/// Loading screen colours and bar sizes.
const LOADING_BG: Color32 = Color32::from_rgb(0x0B, 0x0C, 0x0E);
const LOADING_TEXT: Color32 = Color32::from_rgb(0xE6, 0xE4, 0xDE);
const LOADING_MUTED: Color32 = Color32::from_rgb(0x9A, 0x9C, 0xA2);
const LOADING_TRACK: Color32 = Color32::from_rgb(0x2A, 0x2C, 0x31);
/// Width of the progress bar, and of the moving segment on an unknown one.
const LOADING_BAR: f32 = 360.0;
const LOADING_SWEEP: f32 = 96.0;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readout_colours_follow_the_backlight() {
        assert_eq!(readout(Backlight::Red), Color32::from_rgb(0xFF, 0x5A, 0x3E));
        assert_ne!(readout(Backlight::Amber), readout(Backlight::Green));
    }

    #[test]
    fn loading_screen_shows_until_the_first_picture_of_a_ready_engine() {
        let snap = |status: Option<Status>, package: Option<&str>, error: Option<&str>| Snapshot {
            package: package.map(Into::into),
            status,
            error: error.map(Into::into),
            stats: None,
            old_state_kept: false,
        };
        let ready = || Status::Ready { from_cache: true, elapsed: std::time::Duration::ZERO };
        let mut kept = snap(Some(ready()), Some("a.zip"), None);
        assert_eq!(state_of(&kept), (Led::Ready, "READY"));
        kept.old_state_kept = true;
        assert_eq!(state_of(&kept), (Led::Warn, "OLD STATE KEPT"), "an unused saved state is shown");
        assert_eq!(loading_of(&snap(None, None, None), false), Some(Loading::NoPackage));
        assert_eq!(loading_of(&snap(None, Some("a.zip"), None), false), Some(Loading::Starting));
        assert_eq!(loading_of(&snap(Some(Status::Starting), Some("a.zip"), None), false), Some(Loading::Starting));
        assert_eq!(
            loading_of(&snap(Some(Status::LoadingSnapshot), Some("a.zip"), None), false),
            Some(Loading::ReadingSnapshot)
        );
        assert_eq!(
            loading_of(&snap(Some(Status::Booting { percent: 42.4 }), Some("a.zip"), None), false),
            Some(Loading::Booting(42.4))
        );
        assert_eq!(
            loading_of(&snap(Some(Status::Failed("bad zip".into())), Some("a.zip"), None), true),
            Some(Loading::Error("bad zip".into()))
        );
        assert_eq!(loading_of(&snap(None, None, Some("no OS")), false), Some(Loading::Error("no OS".into())));
        assert_eq!(loading_of(&snap(Some(ready()), Some("a.zip"), None), false), Some(Loading::Starting));
        assert_eq!(loading_of(&snap(Some(ready()), Some("a.zip"), None), true), None);
    }

    #[test]
    fn boot_line_and_bar_follow_the_percentage() {
        assert_eq!(Loading::Booting(42.4).line(), "Booting the V-Synth XT OS\u{2026} 42%");
        assert!(matches!(Loading::Booting(42.4).bar(), Bar::Fraction(f) if (f - 0.424).abs() < 1e-6));
        assert_eq!(Loading::ReadingSnapshot.bar(), Bar::Moving);
        assert_eq!(Loading::NoPackage.bar(), Bar::Hidden);
    }

    #[test]
    fn two_x_is_chosen_from_the_scale_factor() {
        assert!(!wants_2x(1.0));
        assert!(wants_2x(2.0));
    }
}
