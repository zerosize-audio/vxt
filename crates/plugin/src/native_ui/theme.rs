//! Monochrome studio palette for the native HD synth screen.
//!
//! Near-black ground, white line ink, grey hairlines and a single orange highlight that marks the
//! one active thing on screen (selected tab, edited value, active zone, power-on LED, drag).

use egui::{Color32, FontId, Painter};
use zerosize_ui::{Neutrals, Skin};

use crate::skin;

/// VXT's neutrals: the darker greys the editor has always drawn, as strengths from the ground
/// (`#0A0A0A`) toward the ink (`#EDEDED`), in place of the kit's brighter defaults.
pub const NEUTRALS: Neutrals = Neutrals {
    ink_2: 0.564,    // INK_SEC #8A8A8A: captions, button labels, idle tabs
    ink_3: 0.564,    // INK_SEC: sub-labels, idle segment options
    line_hi: 0.2115, // HAIRLINE_HI #3A3A3A: control outlines, knob tracks
    ink_off: 0.2996, // INK_MUTED #4E4E4E: disabled text
    grid: 0.1498,    // GRID #2C2C2C: graph dots
    line: 0.141,     // HAIRLINE #2A2A2A: dividers
    press: 0.0352,   // ELEVATED #121212: pressed wash, popover body
    field: 0.0705,   // HOVER #1A1A1A: fields, hovered cells
    well: 0.0132,    // TELEMETRY #070707: graph wells
};

/// The kit skin every VXT editor draws with: the studio colours and VXT's own neutrals.
pub const SKIN: Skin = Skin::STUDIO.with_neutrals(NEUTRALS);

/// Screen ground (`#0A0A0A`).
pub const VOID: Color32 = Color32::from_rgb(0x0A, 0x0A, 0x0A);
/// Top and bottom bars share the ground; they are separated by hairlines only.
pub const TOP_BAR: Color32 = VOID;
/// Recessed graph wells (envelopes, waveform, pitch readouts).
pub const TELEMETRY: Color32 = Color32::from_rgb(0x07, 0x07, 0x07);
/// Module card body: barely lifted from the ground, cards are mostly hairline outlines.
pub const CARD: Color32 = Color32::from_rgb(0x0C, 0x0C, 0x0C);
/// Module card header strip (no separate fill, the divider is a hairline).
pub const CARD_HEADER: Color32 = CARD;
/// Raised control surface (steppers, pressed states).
pub const ELEVATED: Color32 = Color32::from_rgb(0x12, 0x12, 0x12);
/// Hover surface.
pub const HOVER: Color32 = Color32::from_rgb(0x1A, 0x1A, 0x1A);
/// Idle groove or track colour (unlit LED bars, inactive graph ticks).
pub const TRACK: Color32 = Color32::from_rgb(0x2A, 0x2A, 0x2A);
/// Dot colour of the dotted graph grids.
pub const GRID: Color32 = Color32::from_rgb(0x2C, 0x2C, 0x2C);
/// 1 px structural hairline.
pub const HAIRLINE: Color32 = Color32::from_rgb(0x2A, 0x2A, 0x2A);
/// Stronger hairline for outlines of controls and hovered elements.
pub const HAIRLINE_HI: Color32 = Color32::from_rgb(0x3A, 0x3A, 0x3A);

/// The one accent: orange `#FF5A1F`. Selection, active tab, value being edited, active zone.
pub const ACCENT: Color32 = Color32::from_rgb(0xFF, 0x5A, 0x1F);

/// Primary ink (`#EDEDED`): values, names, line graphics.
pub const INK: Color32 = Color32::from_rgb(0xED, 0xED, 0xED);
/// Secondary ink (`#8A8A8A`): tiny uppercase labels.
pub const INK_SEC: Color32 = Color32::from_rgb(0x8A, 0x8A, 0x8A);
/// Muted ink (`#4E4E4E`): disabled and inactive text.
pub const INK_MUTED: Color32 = Color32::from_rgb(0x4E, 0x4E, 0x4E);

/// Return `color` with a custom alpha channel (0..=255).
#[must_use]
pub fn with_alpha(c: Color32, alpha: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), alpha)
}

#[must_use]
pub fn font_mono(painter: &Painter, size: f32) -> FontId {
    skin::geist_mono(painter, size)
}

#[must_use]
pub fn font_ui(painter: &Painter, size: f32) -> FontId {
    skin::geist(painter, size)
}

#[must_use]
pub fn font_ui_bold(painter: &Painter, size: f32) -> FontId {
    // Geist has one weight drawn here (400); bold is not faked by stroking.
    skin::geist(painter, size)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The named colours here and the kit skin are the same palette.
    #[test]
    fn the_theme_is_the_kit_skin() {
        assert_eq!((SKIN.ground, SKIN.ink, SKIN.accent), (VOID, INK, ACCENT));
        assert_eq!(SKIN.ink_2(), INK_SEC);
        assert_eq!(SKIN.ink_3(), INK_SEC);
        assert_eq!(SKIN.line_hi(), HAIRLINE_HI);
        assert_eq!(SKIN.ink_off(), INK_MUTED);
        assert_eq!(SKIN.grid(), GRID);
        assert_eq!(SKIN.line(), HAIRLINE);
        assert_eq!(SKIN.press(), ELEVATED);
        assert_eq!(SKIN.field(), HOVER);
        assert_eq!(SKIN.well(), TELEMETRY);
    }
}
