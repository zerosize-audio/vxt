//! The LCD skin's static chassis: the black brushed faceplate with its rack ears, handles, rails,
//! key wells, knob bodies, jacks, and the silk-screen labels. It is rasterised once at 1x and 2x
//! with [`Canvas`] and uploaded as two egui textures. The moving parts (key caps and lit lenses,
//! knob pointers, the VALUE dimple, the screen and the plugin's extras) are painted over it by
//! `panels::xt` every frame.
//!
//! The geometry is written in the reference photo's pixels (1680 x 616) and scaled to the panel's
//! logical size (1560 x 572) by [`K`]. The maker's logo and product lettering are left out; only
//! the control labels are printed.

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::many_single_char_names,
    reason = "pixel coordinate arithmetic; the indices are small and in range"
)]

use std::f64::consts::{FRAC_PI_2, TAU};
use std::sync::OnceLock;

use ab_glyph::FontRef;
use nih_plug_egui::egui::{self, ColorImage, Id, TextureHandle, TextureOptions};

use super::assets::{Rgba, ROBOTO_CONDENSED_BOLD};
use super::chassis::{self, grain_tile, text_width, Canvas, BLACK, PRINT, TILE, WHITE};
use super::layout::Area;

/// The panel's size in whole logical px, and as floats.
pub const WIDTH_PX: usize = 1560;
pub const HEIGHT_PX: usize = 572;
pub const WIDTH: f32 = 1560.0;
pub const HEIGHT: f32 = 572.0;

/// The reference photo's width in its own px. Geometry below is in the photo's px, scaled by `K`.
const PHOTO_W: f32 = 1680.0;
const K: f32 = WIDTH / PHOTO_W;

/// The label ink's letter spacing in logical px.
const LABEL_SPACING: f32 = 0.5;
/// Faceplate gradient ends (top and bottom), sRGB.
const FACE_TOP: [f64; 3] = [30.0, 31.0, 35.0];
const FACE_BOTTOM: [f64; 3] = [18.0, 19.0, 22.0];
/// The silver rails' vertical extents in logical px, top and bottom.
const RAIL_TOP: (f32, f32) = (4.0, 20.0);
const RAIL_BOTTOM: (f32, f32) = (537.0, 557.0);
/// The rack ears' inner edges in logical px (left and right).
const EAR_LEFT: f32 = 93.0;
const EAR_RIGHT: f32 = 1467.0;

/// A box in logical px from the panel's top-left.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Spot {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Spot {
    /// A box given by its centre and size in reference px.
    #[must_use]
    pub const fn at(cx: f32, cy: f32, w: f32, h: f32) -> Self {
        Self { x: (cx - w / 2.0) * K, y: (cy - h / 2.0) * K, w: w * K, h: h * K }
    }

    /// The box as the interaction area the editor's helpers take.
    #[must_use]
    pub const fn area(self) -> Area {
        Area::new(self.x, self.y, self.w, self.h)
    }

    fn rect(self) -> chassis::Rect {
        chassis::rect(f64::from(self.x), f64::from(self.y), f64::from(self.w), f64::from(self.h))
    }

    fn grown(self, d: f32) -> Self {
        Self { x: self.x - d, y: self.y - d, w: self.w + 2.0 * d, h: self.h + 2.0 * d }
    }
}

/// A round control: centre and radius in logical px.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Round {
    pub cx: f32,
    pub cy: f32,
    pub r: f32,
}

impl Round {
    /// A circle given by its centre and radius in reference px.
    #[must_use]
    pub const fn at(cx: f32, cy: f32, r: f32) -> Self {
        Self { cx: cx * K, cy: cy * K, r: r * K }
    }

    /// The circle's bounding box, for interaction.
    #[must_use]
    pub const fn bounds(self) -> Area {
        Area::new(self.cx - self.r, self.cy - self.r, 2.0 * self.r, 2.0 * self.r)
    }

    fn rect(self) -> chassis::Rect {
        let (cx, cy, r) = (f64::from(self.cx), f64::from(self.cy), f64::from(self.r));
        chassis::rect(cx - r, cy - r, 2.0 * r, 2.0 * r)
    }
}

/// A switch cap: its box in logical px (the cap sits in a well a few px larger) and whether it has
/// a red lens that lights while pressed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Cap {
    pub spot: Spot,
    pub lens: bool,
}

const fn cap(cx: f32, cy: f32, w: f32, h: f32, lens: bool) -> Cap {
    Cap { spot: Spot::at(cx, cy, w, h), lens }
}

/// The keys above the number pad: V-CARD, PREVIEW, KEY PAD.
pub const V_CARD: Cap = cap(355.0, 221.0, 46.0, 30.0, false);
pub const PREVIEW: Cap = cap(411.0, 221.0, 46.0, 30.0, false);
pub const KEY_PAD: Cap = cap(467.0, 221.0, 46.0, 30.0, false);
/// The number pad, 1 to 10, row by row. Each has a red lens.
pub const NUM: [Cap; 10] = [
    cap(355.0, 291.0, 44.0, 28.0, true),
    cap(411.0, 291.0, 44.0, 28.0, true),
    cap(467.0, 291.0, 44.0, 28.0, true),
    cap(355.0, 353.0, 44.0, 28.0, true),
    cap(411.0, 353.0, 44.0, 28.0, true),
    cap(467.0, 353.0, 44.0, 28.0, true),
    cap(355.0, 415.0, 44.0, 28.0, true),
    cap(411.0, 415.0, 44.0, 28.0, true),
    cap(467.0, 415.0, 44.0, 28.0, true),
    cap(355.0, 480.0, 44.0, 28.0, true),
];
pub const BANK_DOWN: Cap = cap(411.0, 480.0, 44.0, 28.0, true);
pub const BANK_UP: Cap = cap(467.0, 480.0, 44.0, 28.0, true);
/// The editing keys: MODE, CTRL, EXIT, then DEC, UP, INC.
pub const MODE: Cap = cap(1259.0, 402.0, 44.0, 28.0, false);
pub const CTRL: Cap = cap(1314.0, 402.0, 44.0, 28.0, false);
pub const EXIT: Cap = cap(1369.0, 402.0, 44.0, 28.0, false);
pub const DEC: Cap = cap(1259.0, 462.0, 44.0, 28.0, false);
pub const UP: Cap = cap(1314.0, 462.0, 44.0, 28.0, false);
pub const INC: Cap = cap(1369.0, 462.0, 44.0, 28.0, false);
/// SHIFT and the cursor keys.
pub const SHIFT: Cap = cap(1196.0, 527.0, 44.0, 30.0, false);
pub const LEFT: Cap = cap(1258.0, 527.0, 44.0, 30.0, false);
pub const DOWN: Cap = cap(1314.0, 527.0, 44.0, 30.0, false);
pub const RIGHT: Cap = cap(1369.0, 527.0, 44.0, 30.0, false);

/// The edit knobs E1 to E8: the top row, then the bottom row.
pub const ENCODERS: [Round; 8] = [
    Round::at(1188.0, 122.0, 34.0),
    Round::at(1275.0, 122.0, 34.0),
    Round::at(1363.0, 122.0, 34.0),
    Round::at(1450.0, 122.0, 34.0),
    Round::at(1188.0, 197.0, 34.0),
    Round::at(1275.0, 197.0, 34.0),
    Round::at(1363.0, 197.0, 34.0),
    Round::at(1450.0, 197.0, 34.0),
];
/// The VALUE dial (its dimple is painted per frame).
pub const VALUE_DIAL: Round = Round::at(1196.0, 431.0, 31.0);
/// The INPUT and VOLUME knobs (decorative) and the LCD CONT knob (decorative).
pub const INPUT_KNOB: Round = Round::at(354.0, 120.0, 33.0);
pub const VOLUME_KNOB: Round = Round::at(466.0, 120.0, 33.0);
const LCD_CONT_KNOB: Round = Round::at(518.0, 413.0, 12.0);

/// The MIC combo jack, the PHONES jack, and the USB-B port (decorative).
const MIC_JACK: Round = Round::at(240.0, 199.0, 36.0);
const PHONES_JACK: Round = Round::at(212.0, 515.0, 22.0);
const USB_PORT: Spot = Spot::at(213.0, 415.0, 40.0, 40.0);
/// The Hi-Z / NORMAL / PHANTOM ON slide switch (decorative).
const HIZ_SLOT: Spot = Spot::at(208.0, 287.0, 9.0, 36.0);
const HIZ_SLIDER: Spot = Spot::at(208.0, 279.0, 12.0, 10.0);
/// The PC CARD slot and the POWER rocker (decorative).
const PC_SLOT: Spot = Spot::at(1314.0, 306.0, 236.0, 31.0);
const POWER_ROCKER: Spot = Spot::at(1468.0, 487.0, 70.0, 118.0);
/// The PEAK, MIDI and USB LEDs (decorative), with their colours and whether each is lit.
const LEDS: [(Round, [f32; 3], bool); 3] = [
    (Round::at(297.0, 355.0, 5.0), [200.0, 42.0, 32.0], true),
    (Round::at(297.0, 385.0, 5.0), [214.0, 150.0, 40.0], false),
    (Round::at(297.0, 415.0, 5.0), [214.0, 150.0, 40.0], false),
];
/// The rack ears' mounting slots and the silver handles.
const MOUNT_HOLES: [Spot; 4] = [
    Spot::at(30.0, 130.0, 22.0, 34.0),
    Spot::at(30.0, 488.0, 22.0, 34.0),
    Spot::at(1650.0, 130.0, 22.0, 34.0),
    Spot::at(1650.0, 488.0, 22.0, 34.0),
];
const HANDLES: [Spot; 2] = [Spot::at(140.0, 343.0, 22.0, 410.0), Spot::at(1540.0, 343.0, 22.0, 410.0)];
/// The LCD's gunmetal bezel and the black well it sits in.
const LCD_BEZEL: Spot = Spot::at(840.0, 371.0, 438.0, 315.0);
// The well hugs the 320 x 240 screen with a 6 px margin: the screen stays at 1:1 (crisp), so the
// glass is sized to it rather than to the photo's larger screen.
const LCD_WELL: Spot = Spot::at(840.0, 371.5, 358.0, 272.0);

/// The firmware's 320 x 240 screen, in panel logical px: an integer position inside the well.
pub const LCD_AREA: Area = Area::new(620.0, 225.0, 320.0, 240.0);

/// Printed labels: text, centre x and y in reference px, and the font size in logical px.
const LABELS: &[(&str, f32, f32, f32)] = &[
    ("INPUT", 354.0, 70.0, 12.0),
    ("VOLUME", 466.0, 70.0, 12.0),
    ("V-CARD", 355.0, 196.0, 12.0),
    ("PREVIEW", 413.0, 196.0, 12.0),
    ("KEY PAD", 470.0, 196.0, 12.0),
    ("1", 355.0, 263.0, 12.0),
    ("2", 411.0, 263.0, 12.0),
    ("3", 467.0, 263.0, 12.0),
    ("4", 355.0, 326.0, 12.0),
    ("5", 411.0, 326.0, 12.0),
    ("6", 467.0, 326.0, 12.0),
    ("7", 355.0, 389.0, 12.0),
    ("8", 411.0, 389.0, 12.0),
    ("9", 467.0, 389.0, 12.0),
    ("10", 355.0, 452.0, 12.0),
    ("BANK-", 413.0, 452.0, 12.0),
    ("BANK+", 469.0, 452.0, 12.0),
    ("MIC", 196.0, 297.0, 11.0),
    ("(PHANTOM)", 228.0, 104.0, 8.0),
    ("HOT", 247.0, 117.0, 7.5),
    ("COLD", 247.0, 126.0, 7.5),
    ("GND", 247.0, 135.0, 7.5),
    ("PEAK", 266.0, 355.0, 10.5),
    ("MIDI", 268.0, 385.0, 10.5),
    ("USB", 268.0, 415.0, 10.5),
    ("PHONES", 212.0, 455.0, 11.0),
    ("Hi-Z", 242.0, 268.0, 10.0),
    ("NORMAL", 256.0, 291.0, 10.0),
    ("PHANTOM ON", 268.0, 310.0, 10.0),
    ("(DC 48V/10mA)", 270.0, 323.0, 8.0),
    ("See Owner's Manual /", 246.0, 241.0, 7.0),
    ("Voir cahier d'instructions", 246.0, 250.0, 7.0),
    ("LCD", 546.0, 359.0, 10.0),
    ("CONT", 546.0, 372.0, 10.0),
    ("PC CARD", 1313.0, 280.0, 12.0),
    ("VALUE", 1196.0, 385.0, 12.0),
    ("ENTER", 1134.0, 460.0, 10.0),
    ("(PUSH)", 1134.0, 472.0, 9.0),
    ("MODE", 1259.0, 376.0, 12.0),
    ("CTRL", 1314.0, 376.0, 12.0),
    ("EXIT", 1369.0, 376.0, 12.0),
    ("DEC", 1259.0, 438.0, 12.0),
    ("INC", 1369.0, 438.0, 12.0),
    ("SHIFT", 1196.0, 503.0, 12.0),
    ("POWER", 1467.0, 411.0, 12.0),
];

/// The printed triangles: the UP arrow beside DEC and INC, and the cursor arrows above their keys.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Arrow {
    Up,
    Left,
    Down,
    Right,
}

const ARROWS: &[(f32, f32, Arrow)] = &[
    (1314.0, 438.0, Arrow::Up),
    (1258.0, 500.0, Arrow::Left),
    (1314.0, 500.0, Arrow::Down),
    (1369.0, 500.0, Arrow::Right),
];
/// The arrows' size in logical px.
const ARROW_SIZE: f32 = 10.0;

/// The chassis at `scale` (1 or 2), rendered once per process.
#[must_use]
pub fn image_for(scale: usize) -> &'static Rgba {
    static X1: OnceLock<Rgba> = OnceLock::new();
    static X2: OnceLock<Rgba> = OnceLock::new();
    match scale {
        1 => X1.get_or_init(|| render(1)),
        _ => X2.get_or_init(|| render(2)),
    }
}

/// The chassis as two egui textures side by side. Each half is [`WIDTH`] / 2 logical px wide, so
/// neither is over the 2048 px GPU limit at 2x.
#[derive(Clone)]
pub struct Textures {
    pub halves: [TextureHandle; 2],
}

/// The chassis textures for `scale`: uploaded on first use and kept in egui's temporary memory.
#[must_use]
pub fn textures(ctx: &egui::Context, scale: usize) -> Textures {
    let id = Id::unique(("vxt-xt-chassis", scale));
    if let Some(cached) = ctx.data(|d| d.get_temp::<Textures>(id)) {
        return cached;
    }
    let image = image_for(scale);
    let half = image.width / 2;
    let halves = [0, half].map(|column| {
        let pixels: Vec<u8> = image
            .pixels
            .chunks_exact(image.width * 4)
            .flat_map(|row| row[column * 4..(column + half) * 4].iter().copied())
            .collect();
        let color = ColorImage::from_rgba_unmultiplied([half, image.height], &pixels);
        ctx.load_texture(format!("xt-chassis-{scale}x-{column}"), color, TextureOptions::LINEAR)
    });
    let textures = Textures { halves };
    ctx.data_mut(|d| d.insert_temp(id, textures.clone()));
    textures
}

/// Render the chassis at `scale` (1 or 2).
#[must_use]
pub fn render(scale: usize) -> Rgba {
    let font = FontRef::try_from_slice(ROBOTO_CONDENSED_BOLD).expect("the embedded Roboto Condensed Bold parses");
    let mut c = Canvas::with_size(WIDTH_PX, HEIGHT_PX, scale);
    faceplate(&mut c);
    rails(&mut c);
    ear_seams(&mut c);
    for hole in MOUNT_HOLES {
        mount_hole(&mut c, hole);
    }
    for bar in HANDLES {
        handle(&mut c, bar);
    }
    lcd_bezel(&mut c);
    for cap in NUM.iter().copied().chain([V_CARD, PREVIEW, KEY_PAD, BANK_DOWN, BANK_UP, MODE, CTRL, EXIT, DEC, UP, INC, SHIFT, LEFT, DOWN, RIGHT]) {
        key_well(&mut c, cap.spot);
    }
    knob(&mut c, INPUT_KNOB);
    knob(&mut c, VOLUME_KNOB);
    for encoder in ENCODERS {
        knob(&mut c, encoder);
    }
    rubber_knob(&mut c, VALUE_DIAL, 48);
    rubber_knob(&mut c, LCD_CONT_KNOB, 24);
    xlr_jack(&mut c, MIC_JACK);
    phones_jack(&mut c, PHONES_JACK);
    usb_port(&mut c, USB_PORT);
    hi_z_switch(&mut c);
    pc_slot(&mut c, PC_SLOT);
    rocker(&mut c, POWER_ROCKER);
    for (led, colour, lit) in LEDS {
        lamp(&mut c, led, colour, lit);
    }
    lcd_cont_leader(&mut c);
    for &(text, cx, cy, size) in LABELS {
        label(&mut c, &font, text, cx * K, cy * K, size, PRINT);
    }
    for (index, encoder) in ENCODERS.iter().enumerate() {
        let text = format!("E{}", index + 1);
        let row_y = if index < 4 { 88.0 } else { 165.0 };
        let column_x = encoder.cx / K;
        label(&mut c, &font, &text, (column_x - 47.0) * K, row_y * K, 11.0, PRINT);
    }
    for &(cx, cy, arrow) in ARROWS {
        arrow_shape(&mut c, cx * K, cy * K, ARROW_SIZE, arrow);
    }
    c.into_rgba()
}

/// The plate: a vertical gradient of near-black charcoal with a faint brushed grain.
fn faceplate(c: &mut Canvas) {
    let s = c.scale as usize;
    let tile = grain_tile();
    let height = f64::from(HEIGHT);
    for y in 0..c.height {
        let ly = y / s;
        let t = (y as f64 / c.scale) / height;
        let brush = (((ly * 37) % 7) as f64 - 3.0) * 0.5;
        for x in 0..c.width {
            let grain = tile[(ly % TILE) * TILE + (x / s) % TILE];
            let a = f64::from(grain.alpha) / 255.0 * 0.6;
            let level = f64::from(grain.level);
            let mut rgb = [0.0_f32; 3];
            for (ch, out) in rgb.iter_mut().enumerate() {
                let base = FACE_TOP[ch] + (FACE_BOTTOM[ch] - FACE_TOP[ch]) * t + brush;
                *out = (base * (1.0 - a) + level * a).clamp(0.0, 255.0) as f32;
            }
            c.px[y * c.width + x] = rgb;
        }
    }
}

/// The brushed streak offsets, one per phase of the rail's pattern.
const STREAKS: [f64; 11] = [-5.0, -4.0, -3.0, -2.0, -1.0, 0.0, 1.0, 2.0, 3.0, 4.0, 5.0];

/// The silver rails at the top and the bottom, brushed and brightest a third of the way down.
fn rails(c: &mut Canvas) {
    let s = c.scale as usize;
    for (top, bottom) in [RAIL_TOP, RAIL_BOTTOM] {
        let (y0, y1) = ((f64::from(top) * c.scale) as usize, (f64::from(bottom) * c.scale) as usize);
        for y in y0..y1 {
            let t = (y - y0) as f64 / (y1 - y0).max(1) as f64;
            let spec = (1.0 - (t - 0.35).abs() * 1.4).clamp(0.0, 1.0);
            let base = 128.0 + 92.0 * spec;
            for x in 0..c.width {
                let streak = STREAKS[((x / s) * 13 + y * 7) % 11] * 0.8;
                let v = (base + streak).clamp(0.0, 255.0) as f32;
                c.px[y * c.width + x] = [v * 0.98, v * 0.99, (v * 1.02).min(255.0)];
            }
        }
    }
}

/// The inner edges of the rack ears: a dark groove and a faint light edge beside it.
fn ear_seams(c: &mut Canvas) {
    let top = f64::from(RAIL_TOP.1);
    let height = f64::from(RAIL_BOTTOM.0) - top;
    for x in [EAR_LEFT, EAR_RIGHT] {
        c.fill(chassis::rect(f64::from(x), top, 1.0, height), 0.0, BLACK, 0.8);
        c.fill(chassis::rect(f64::from(x) + 1.0, top, 1.0, height), 0.0, WHITE, 0.05);
    }
}

/// A rack mounting slot: a dark rounded slot with a light lower lip.
fn mount_hole(c: &mut Canvas, spot: Spot) {
    let rect = spot.rect();
    let radius = f64::from(spot.w.min(spot.h)) / 2.0;
    c.outer_shadow(rect, radius, 0.0, 1.0, 0.0, 0.0, WHITE, 0.10);
    c.fill(rect, radius, [3.0, 3.0, 4.0], 1.0);
    c.inset_shadow(rect, radius, 0.0, 2.0, 3.0, 0.0, BLACK, 0.9);
}

/// A silver tube handle: a tall rounded bar with a bright highlight a third of the way across and
/// a dark edge on the far side, and a black post at each end where it meets the ear.
fn handle(c: &mut Canvas, spot: Spot) {
    let shape = c.shape(spot.rect(), f64::from(spot.w) / 2.0);
    let (x0, y0, x1, y1) = shape.bounds(1.0);
    for py in y0..y1 {
        for px in x0..x1 {
            let cov = shape.cover(px as f64 + 0.5, py as f64 + 0.5);
            if cov <= 0.0 {
                continue;
            }
            let u = ((px as f64 + 0.5) - shape.x) / shape.w;
            let spec = (1.0 - (u - 0.32).abs() * 2.6).clamp(0.0, 1.0);
            let v = (74.0 + 176.0 * spec) as f32;
            c.blend(px, py, [v, v * 0.99, v * 0.97], cov);
        }
    }
    for post_y in [spot.y - 2.0, spot.y + spot.h - 12.0] {
        let post = Spot { x: spot.x - 3.0, y: post_y, w: spot.w + 6.0, h: 12.0 };
        c.fill(post.rect(), 3.0, [14.0, 14.0, 16.0], 1.0);
    }
}

/// The gunmetal LCD bezel, and the black well the screen sits in.
fn lcd_bezel(c: &mut Canvas) {
    let outer = LCD_BEZEL.rect();
    c.outer_shadow(outer, 8.0, 0.0, 3.0, 8.0, 0.0, BLACK, 0.75);
    c.fill(outer, 8.0, [52.0, 54.0, 60.0], 1.0);
    c.inset_shadow(outer, 8.0, 0.0, 2.0, 5.0, 0.0, WHITE, 0.16);
    c.inset_shadow(outer, 8.0, 0.0, -3.0, 6.0, 0.0, BLACK, 0.6);
    let well = LCD_WELL.rect();
    c.fill(well, 6.0, [5.0, 5.0, 6.0], 1.0);
    c.inset_shadow(well, 6.0, 0.0, 3.0, 8.0, 0.0, BLACK, 0.9);
}

/// The steel ring and the dark well around a key cap: a bright metal ring, a dark slope inside it
/// and a black gap that the cap sits in.
fn key_well(c: &mut Canvas, spot: Spot) {
    let ring = spot.grown(2.6).rect();
    c.outer_shadow(ring, 6.0, 0.0, 1.5, 3.0, 0.0, BLACK, 0.6);
    c.fill(ring, 6.0, [150.0, 152.0, 158.0], 1.0);
    c.inset_shadow(ring, 6.0, 0.0, 1.0, 1.5, 0.0, WHITE, 0.35);
    c.inset_shadow(ring, 6.0, 0.0, -1.0, 1.5, 0.0, BLACK, 0.35);
    c.fill(spot.grown(1.5).rect(), 5.0, [96.0, 98.0, 104.0], 1.0);
    let gap = spot.grown(0.9).rect();
    c.fill(gap, 4.6, [8.0, 8.0, 9.0], 1.0);
    c.inset_shadow(gap, 4.6, 0.0, 1.0, 2.0, 0.0, BLACK, 0.9);
}

/// A circle of radius `r` centred on `(cx, cy)` in logical px, as a rect for the rounded-rect helpers.
fn circle(cx: f64, cy: f64, r: f64) -> chassis::Rect {
    chassis::rect(cx - r, cy - r, 2.0 * r, 2.0 * r)
}

/// An RGB colour from floats, clamped to the 0..255 range.
fn rgb(r: f64, g: f64, b: f64) -> [f32; 3] {
    [r.clamp(0.0, 255.0) as f32, g.clamp(0.0, 255.0) as f32, b.clamp(0.0, 255.0) as f32]
}

/// Paints an antialiased disc of radius `r` centred on `(cx, cy)` (logical px). `colour` gets the
/// offset `(dx, dy)` of each pixel centre from the centre, in logical px, with y pointing down.
fn disc(c: &mut Canvas, cx: f64, cy: f64, r: f64, colour: impl Fn(f64, f64) -> [f32; 3]) {
    let s = c.scale;
    let shape = c.shape(circle(cx, cy, r), r);
    let (x0, y0, x1, y1) = shape.bounds(1.0);
    for py in y0..y1 {
        for px in x0..x1 {
            let (x, y) = (px as f64 + 0.5, py as f64 + 0.5);
            let cov = shape.cover(x, y);
            if cov > 0.0 {
                c.blend(px, py, colour(x / s - cx, y / s - cy), cov);
            }
        }
    }
}

/// A knob: a ring of 21 tick marks from -135 to +135 degrees, a small black skirt that casts a
/// shadow, a dark body with a bevel, and a spun silver cap in the middle.
fn knob(c: &mut Canvas, k: Round) {
    let r = f64::from(k.r);
    let (cx, cy) = (f64::from(k.cx), f64::from(k.cy));
    for i in 0..=20_u32 {
        let deg = -135.0 + f64::from(i) * 13.5;
        let (sin, cos) = deg.to_radians().sin_cos();
        let (r0, r1, thickness) = match i {
            10 => (0.85, 1.10, 1.8),
            n if n % 2 == 0 => (0.88, 1.07, 1.5),
            _ => (0.90, 1.03, 1.0),
        };
        let at = |d: f64| (cx + sin * d * r, cy - cos * d * r);
        c.line_seg(at(r0), at(r1), thickness, PRINT, 0.95);
    }
    let skirt_r = 0.70 * r;
    c.outer_shadow(circle(cx, cy, skirt_r), skirt_r, 0.0, 2.5, 5.0, 0.0, BLACK, 0.85);
    let rib_band = 0.58 * r;
    disc(c, cx, cy, skirt_r, |dx, dy| {
        let dist = dx.hypot(dy);
        let (nx, ny) = (dx / dist.max(1e-9), dy / dist.max(1e-9));
        let ribs = if dist >= rib_band { 6.0 * (36.0 * dy.atan2(dx)).cos() } else { 0.0 };
        let light = 10.0 * (-(0.3 * nx + 0.7 * ny)).max(0.0);
        let v = ribs + light;
        rgb(16.0 + v, 16.0 + v, 18.0 + v)
    });
    c.inset_shadow(circle(cx, cy, skirt_r), skirt_r, 0.0, 1.0, 1.0, 0.0, WHITE, 0.18);
    let body_r = 0.58 * r;
    c.fill(circle(cx, cy, body_r), body_r, [24.0, 24.0, 27.0], 1.0);
    c.inset_shadow(circle(cx, cy, body_r), body_r, 0.0, 1.5, 2.0, 0.0, WHITE, 0.12);
    c.inset_shadow(circle(cx, cy, body_r), body_r, 0.0, -1.5, 3.0, 0.0, BLACK, 0.6);
    let cap_r = 0.44 * r;
    c.outer_shadow(circle(cx, cy, cap_r), cap_r, 0.0, 1.0, 2.0, 0.0, BLACK, 0.7);
    disc(c, cx, cy, cap_r, |dx, dy| {
        let rho = dx.hypot(dy) / cap_r;
        // Polar angle with y pointing up, so the sheen's band runs top-left to bottom-right.
        let theta = (-dy).atan2(dx);
        let (ux, uy) = (dx + 0.25 * cap_r, dy + 0.35 * cap_r);
        let glint = 60.0 * (-(ux * ux + uy * uy) / (2.0 * (0.35 * cap_r).powi(2))).exp();
        let mut v = 150.0 + 40.0 * (1.0 - rho * rho) + glint + 5.0 * (rho * TAU * 9.0).sin() + 18.0 * rho * (2.0 * theta + FRAC_PI_2).cos();
        if rho > 0.88 {
            v += (90.0 - v) * ((rho - 0.88) / 0.12).min(1.0);
        }
        rgb(v * 0.98, v * 0.99, v * 1.02)
    });
}

/// A rubber-coated dial: a dark chrome ring, a black gap, and a knurled grip with `teeth` ridges
/// around its rim and a matte top.
fn rubber_knob(c: &mut Canvas, k: Round, teeth: u32) {
    let r = f64::from(k.r);
    let (cx, cy) = (f64::from(k.cx), f64::from(k.cy));
    let ring_r = 0.98 * r;
    c.outer_shadow(circle(cx, cy, ring_r), ring_r, 0.0, 2.0, 5.0, 0.0, BLACK, 0.8);
    c.fill(circle(cx, cy, ring_r), ring_r, [44.0, 45.0, 48.0], 1.0);
    c.inset_shadow(circle(cx, cy, ring_r), ring_r, 0.0, 1.0, 1.0, 0.0, WHITE, 0.25);
    let gap_r = 0.90 * r;
    c.fill(circle(cx, cy, gap_r), gap_r, [6.0, 6.0, 7.0], 1.0);
    let body_r = 0.86 * r;
    let knurl_band = 0.74 * r;
    let teeth = f64::from(teeth);
    disc(c, cx, cy, body_r, |dx, dy| {
        let dist = dx.hypot(dy);
        let ny = dy / dist.max(1e-9);
        if dist >= knurl_band {
            let ridge = 7.0 * (teeth * dy.atan2(dx)).cos().max(0.0) * (0.5 + 0.5 * (-ny));
            rgb(20.0 + ridge, 20.0 + ridge, 22.0 + ridge)
        } else {
            let matte = 6.0 * (-ny) * (1.0 - dist / body_r);
            rgb(22.0 + matte, 22.0 + matte, 25.0 + matte)
        }
    });
    c.inset_shadow(circle(cx, cy, body_r), body_r, 0.0, 1.0, 1.5, 0.0, WHITE, 0.10);
}

/// The MIC combo jack: a metal bezel, a black face with a combo opening (a round bore with four
/// lobes), a silver latch on its right, and two screws beside it.
fn xlr_jack(c: &mut Canvas, k: Round) {
    let r = f64::from(k.r);
    let (cx, cy) = (f64::from(k.cx), f64::from(k.cy));
    c.outer_shadow(circle(cx, cy, r), r, 0.0, 2.0, 4.0, 0.0, BLACK, 0.7);
    c.fill(circle(cx, cy, r), r, [30.0, 30.0, 33.0], 1.0);
    c.inset_shadow(circle(cx, cy, r), r, 0.0, 1.0, 1.5, 0.0, WHITE, 0.15);
    let face_r = 0.86 * r;
    c.fill(circle(cx, cy, face_r), face_r, [14.0, 14.0, 16.0], 1.0);
    c.inset_shadow(circle(cx, cy, face_r), face_r, 0.0, 2.0, 4.0, 0.0, BLACK, 0.8);
    let lobe_r = 0.13 * r;
    for (dx, dy) in [(0.0, -1.0), (0.0, 1.0), (-1.0, 0.0), (1.0, 0.0)] {
        c.fill(circle(cx + dx * 0.38 * r, cy + dy * 0.38 * r, lobe_r), lobe_r, [2.0, 2.0, 3.0], 1.0);
    }
    let bore_r = 0.30 * r;
    c.fill(circle(cx, cy, bore_r), bore_r, [2.0, 2.0, 3.0], 1.0);
    c.inset_shadow(circle(cx, cy, bore_r), bore_r, 0.0, 2.0, 3.0, 0.0, BLACK, 0.9);
    let tab_r = 0.06 * r;
    let tab = chassis::rect(cx + 0.98 * r - 0.11 * r, cy - 0.31 * r, 0.22 * r, 0.62 * r);
    c.fill(tab, tab_r, [170.0, 172.0, 178.0], 1.0);
    c.inset_shadow(tab, tab_r, 0.0, -1.0, 1.5, 0.0, BLACK, 0.5);
    let screw_r = 0.16 * r;
    screw(c, cx - 0.80 * r, cy + 0.80 * r, screw_r);
    screw(c, cx + 0.80 * r, cy - 0.80 * r, screw_r);
}

/// A small slotted screw head: a domed steel disc with a dark slot at 30 degrees.
fn screw(c: &mut Canvas, x: f64, y: f64, r: f64) {
    c.fill(circle(x, y, r), r, [120.0, 122.0, 128.0], 1.0);
    c.inset_shadow(circle(x, y, r), r, 0.0, 1.0, 1.0, 0.0, WHITE, 0.3);
    c.inset_shadow(circle(x, y, r), r, 0.0, -1.0, 1.0, 0.0, BLACK, 0.5);
    let (sin, cos) = 30.0_f64.to_radians().sin_cos();
    let half = 0.7 * r;
    let (ex, ey) = (sin * half, -cos * half);
    c.line_seg((x - ex, y - ey), (x + ex, y + ey), 0.35 * r, [30.0, 30.0, 32.0], 1.0);
}

/// The PHONES jack: a nickel flange, a knurled nut, a bright sleeve and a black bore.
fn phones_jack(c: &mut Canvas, k: Round) {
    let r = f64::from(k.r);
    let (cx, cy) = (f64::from(k.cx), f64::from(k.cy));
    c.outer_shadow(circle(cx, cy, r), r, 0.0, 2.0, 4.0, 0.0, BLACK, 0.7);
    disc(c, cx, cy, r, |dx, dy| {
        let ny = dy / dx.hypot(dy).max(1e-9);
        let v = 150.0 + 50.0 * (-ny) + 6.0 * ((dx.hypot(dy) / r) * TAU * 5.0).sin();
        rgb(v * 0.97, v * 0.99, v * 1.03)
    });
    let nut_r = 0.78 * r;
    c.fill(circle(cx, cy, nut_r), nut_r, [120.0, 122.0, 128.0], 1.0);
    c.inset_shadow(circle(cx, cy, nut_r), nut_r, 0.0, -1.0, 1.5, 0.0, BLACK, 0.5);
    let sleeve_r = 0.58 * r;
    c.fill(circle(cx, cy, sleeve_r), sleeve_r, [190.0, 192.0, 198.0], 1.0);
    let bore_r = 0.42 * r;
    c.fill(circle(cx, cy, bore_r), bore_r, [3.0, 3.0, 4.0], 1.0);
    c.inset_shadow(circle(cx, cy, bore_r), bore_r, 0.0, 2.0, 3.0, 0.0, BLACK, 0.9);
}

/// The USB-B port: a silver housing with a black socket and a grey plastic tongue.
fn usb_port(c: &mut Canvas, spot: Spot) {
    let rect = spot.rect();
    c.outer_shadow(rect, 2.0, 0.0, 2.0, 4.0, 0.0, BLACK, 0.7);
    c.fill(rect, 2.0, [150.0, 152.0, 158.0], 1.0);
    c.inset_shadow(rect, 2.0, 0.0, 1.0, 1.0, 0.0, WHITE, 0.3);
    c.inset_shadow(rect, 2.0, 0.0, -1.0, 1.0, 0.0, BLACK, 0.4);
    let opening = Spot::at(213.0, 415.0, 26.0, 22.0);
    c.fill(opening.rect(), 2.0, [10.0, 10.0, 12.0], 1.0);
    c.inset_shadow(opening.rect(), 2.0, 0.0, 2.0, 2.0, 0.0, BLACK, 0.8);
    let tongue = Spot::at(213.0, 416.0, 12.0, 9.0);
    c.fill(tongue.rect(), 1.0, [60.0, 60.0, 64.0], 1.0);
}

/// The Hi-Z / NORMAL / PHANTOM ON slide: a slot and a dark plastic slider with three ridges.
fn hi_z_switch(c: &mut Canvas) {
    c.fill(HIZ_SLOT.rect(), 3.0, BLACK, 1.0);
    c.inset_shadow(HIZ_SLOT.rect(), 3.0, 0.0, 1.0, 2.0, 0.0, WHITE, 0.10);
    let slider = HIZ_SLIDER.rect();
    c.fill(slider, 2.0, [40.0, 40.0, 44.0], 1.0);
    let (cx, cy) = (f64::from(HIZ_SLIDER.x + HIZ_SLIDER.w / 2.0), f64::from(HIZ_SLIDER.y + HIZ_SLIDER.h / 2.0));
    for dy in [-2.2, 0.0, 2.2] {
        c.line_seg((cx - 3.0, cy + dy), (cx + 3.0, cy + dy), 0.8, [80.0, 80.0, 86.0], 1.0);
    }
    c.inset_shadow(slider, 2.0, 0.0, 1.0, 1.0, 0.0, WHITE, 0.2);
}

/// The PC CARD slot: a dark plastic frame round a black opening with a light lower lip.
fn pc_slot(c: &mut Canvas, spot: Spot) {
    let frame = spot.grown(4.0).rect();
    c.outer_shadow(frame, 3.0, 0.0, 1.0, 2.0, 0.0, BLACK, 0.6);
    c.fill(frame, 3.0, [40.0, 41.0, 45.0], 1.0);
    c.inset_shadow(frame, 3.0, 0.0, 1.0, 1.0, 0.0, WHITE, 0.18);
    let rect = spot.rect();
    c.outer_shadow(rect, 2.0, 0.0, 1.0, 0.0, 0.0, WHITE, 0.12);
    c.fill(rect, 2.0, [4.0, 4.0, 5.0], 1.0);
    c.inset_shadow(rect, 2.0, 0.0, 3.0, 5.0, 0.0, BLACK, 0.9);
}

/// The POWER rocker: a dark key graded from a lit top to a lit bottom, with a crease across its
/// middle, set in a recessed frame.
fn rocker(c: &mut Canvas, spot: Spot) {
    let frame = spot.grown(5.0).rect();
    c.fill(frame, 10.0, [28.0, 28.0, 31.0], 1.0);
    c.inset_shadow(frame, 10.0, 0.0, 2.0, 4.0, 0.0, BLACK, 0.7);
    let shape = c.shape(spot.rect(), 8.0);
    let scale = c.scale;
    let mid = shape.y + shape.h / 2.0;
    let (x0, y0, x1, y1) = shape.bounds(1.0);
    for py in y0..y1 {
        for px in x0..x1 {
            let (x, y) = (px as f64 + 0.5, py as f64 + 0.5);
            let cov = shape.cover(x, y);
            if cov <= 0.0 {
                continue;
            }
            let t = (y - shape.y) / shape.h;
            let v = if t < 0.5 { 46.0 - 30.0 * (t / 0.5) } else { 12.0 + 10.0 * ((t - 0.5) / 0.5) };
            let crease = if (y - mid).abs() / scale < 0.5 { 6.0 } else { 0.0 };
            c.blend(px, py, rgb(v - crease, v - crease, v - crease + 1.0), cov);
        }
    }
}

/// A small lamp: a chrome bezel around a lens. A lit lens is bright with a soft glow; an unlit
/// one is the colour at 35 percent with no glow.
fn lamp(c: &mut Canvas, k: Round, colour: [f32; 3], lit: bool) {
    let r = f64::from(k.r);
    let (cx, cy) = (f64::from(k.cx), f64::from(k.cy));
    if lit {
        c.outer_shadow(k.rect(), r, 0.0, 0.0, 6.0, 0.0, colour, 0.55);
    }
    let bezel_r = 1.7 * r;
    c.fill(circle(cx, cy, bezel_r), bezel_r, [140.0, 142.0, 148.0], 1.0);
    c.inset_shadow(circle(cx, cy, bezel_r), bezel_r, 0.0, 0.6, 1.0, 0.0, WHITE, 0.35);
    c.inset_shadow(circle(cx, cy, bezel_r), bezel_r, 0.0, -0.6, 1.0, 0.0, BLACK, 0.4);
    let lens = if lit { colour } else { colour.map(|v| v * 0.35) };
    c.fill(k.rect(), r, lens, 1.0);
    let glint_r = 0.25 * r;
    c.fill(circle(cx - 0.35 * r, cy - 0.35 * r, glint_r), glint_r, WHITE, 0.35);
}

/// The leader from the LCD CONT knob up to its label.
fn lcd_cont_leader(c: &mut Canvas) {
    let x = 520.0 * K;
    let top = 383.0 * K;
    c.line_seg((f64::from(x), f64::from(top)), (f64::from(566.0 * K), f64::from(top)), 0.9, PRINT, 0.7);
    c.line_seg((f64::from(x), f64::from(top)), (f64::from(x), f64::from(LCD_CONT_KNOB.cy - LCD_CONT_KNOB.r * 1.4)), 0.9, PRINT, 0.7);
}

/// A label centred on `(cx, cy)` in logical px. The cap height sits centred on `cy`.
fn label(c: &mut Canvas, font: &FontRef<'_>, text: &str, cx: f32, cy: f32, size: f32, colour: [f32; 3]) {
    let width = text_width(font, size, text, LABEL_SPACING);
    let x = f64::from(cx) - width / 2.0;
    let baseline = f64::from(cy) + 0.36 * f64::from(size);
    c.text(font, size, text, x, baseline, LABEL_SPACING, colour);
}

/// A printed triangle, centred on `(cx, cy)` in logical px, supersampled 4 x 4 for its edge.
fn arrow_shape(c: &mut Canvas, cx: f32, cy: f32, size: f32, arrow: Arrow) {
    let h = f64::from(size) / 2.0;
    let (cx, cy) = (f64::from(cx), f64::from(cy));
    let tri = match arrow {
        Arrow::Up => [(cx, cy - h), (cx - h, cy + h * 0.8), (cx + h, cy + h * 0.8)],
        Arrow::Down => [(cx, cy + h), (cx - h, cy - h * 0.8), (cx + h, cy - h * 0.8)],
        Arrow::Left => [(cx - h, cy), (cx + h * 0.8, cy - h), (cx + h * 0.8, cy + h)],
        Arrow::Right => [(cx + h, cy), (cx - h * 0.8, cy - h), (cx - h * 0.8, cy + h)],
    };
    let s = c.scale;
    let tri = tri.map(|(x, y)| (x * s, y * s));
    let (x0, y0, x1, y1) = bounds_of(&tri);
    for py in y0..y1 {
        for px in x0..x1 {
            let mut hits = 0.0_f32;
            for sy in 0..4 {
                for sx in 0..4 {
                    let p = (px as f64 + (f64::from(sx) + 0.5) / 4.0, py as f64 + (f64::from(sy) + 0.5) / 4.0);
                    if inside(&tri, p) {
                        hits += 1.0;
                    }
                }
            }
            if hits > 0.0 {
                c.blend(px, py, PRINT, hits / 16.0);
            }
        }
    }
}

fn bounds_of(tri: &[(f64, f64); 3]) -> (i64, i64, i64, i64) {
    let xs = tri.map(|p| p.0);
    let ys = tri.map(|p| p.1);
    let min = |v: [f64; 3]| v.iter().copied().fold(f64::INFINITY, f64::min);
    let max = |v: [f64; 3]| v.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    (min(xs).floor() as i64, min(ys).floor() as i64, max(xs).ceil() as i64 + 1, max(ys).ceil() as i64 + 1)
}

/// Whether `p` is inside the triangle, either winding.
fn inside(tri: &[(f64, f64); 3], p: (f64, f64)) -> bool {
    let side = |a: (f64, f64), b: (f64, f64)| (p.0 - b.0) * (a.1 - b.1) - (a.0 - b.0) * (p.1 - b.1);
    let d1 = side(tri[0], tri[1]);
    let d2 = side(tri[1], tri[2]);
    let d3 = side(tri[2], tri[0]);
    let negative = d1 < 0.0 || d2 < 0.0 || d3 < 0.0;
    let positive = d1 > 0.0 || d2 > 0.0 || d3 > 0.0;
    !(negative && positive)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The firmware screen sits whole inside the bezel's well, away from the bezel's edge.
    #[test]
    fn the_screen_sits_inside_the_well_at_a_whole_position() {
        let well = LCD_WELL;
        assert!(LCD_AREA.x.fract() == 0.0 && LCD_AREA.y.fract() == 0.0, "the LCD is at a whole position");
        assert!(LCD_AREA.x > well.x && LCD_AREA.x + LCD_AREA.w < well.x + well.w, "LCD x inside the well");
        assert!(LCD_AREA.y > well.y && LCD_AREA.y + LCD_AREA.h < well.y + well.h, "LCD y inside the well");
    }

    /// No switch cap overlaps the screen.
    #[test]
    fn the_caps_do_not_overlap_the_screen() {
        let screen = Spot { x: LCD_AREA.x, y: LCD_AREA.y, w: LCD_AREA.w, h: LCD_AREA.h };
        for cap in NUM.iter().copied().chain([V_CARD, PREVIEW, KEY_PAD, BANK_DOWN, BANK_UP]) {
            let s = cap.spot;
            let apart = s.x + s.w < screen.x || s.x > screen.x + screen.w || s.y + s.h < screen.y || s.y > screen.y + screen.h;
            assert!(apart, "{s:?} overlaps the screen");
        }
    }

    #[test]
    fn the_chassis_renders_at_both_scales() {
        for scale in [1, 2] {
            let image = render(scale);
            assert_eq!(image.width, WIDTH_PX * scale);
            assert_eq!(image.height, HEIGHT_PX * scale);
        }
    }

    /// Writes the 1x and 2x renders to `CHASSIS_OUT` (a directory), for a visual check:
    /// `CHASSIS_OUT=<dir> cargo test --release xt_chassis -- --ignored`.
    #[test]
    #[ignore = "writes PNG files for a visual check"]
    fn write_xt_chassis_renders() {
        let Ok(dir) = std::env::var("CHASSIS_OUT") else { return };
        for scale in [1, 2] {
            let image = render(scale);
            let file = std::fs::File::create(format!("{dir}/xt-{scale}x.png")).expect("create png");
            let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), image.width as u32, image.height as u32);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.write_header().expect("header").write_image_data(&image.pixels).expect("data");
        }
    }
}
