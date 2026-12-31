//! The LCD skin's key caps as one pre-rendered sprite sheet. Each switch cap is drawn once with the
//! rasteriser of [`super::chassis`] in two states (up and pressed) and stored as straight RGBA with
//! its alpha, so the panel paints a cap with one textured quad over the chassis.
//!
//! The sheet has one row per cap in [`ALL`] order and two columns: column 0 is the cap up, column 1
//! is the cap pressed. Each cell is [`CELL`] logical px, and a cap sits in its cell at the offset
//! that puts it on the same fractional position as on the panel, so the sprite lines up with the
//! chassis well it sits in. [`anchor`] gives the panel position of a cell's top-left corner.

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::cast_lossless,
    clippy::many_single_char_names,
    reason = "pixel coordinate arithmetic; the indices are small and in range"
)]

use std::sync::OnceLock;

use nih_plug_egui::egui::{self, ColorImage, Id, TextureHandle, TextureOptions};

use super::assets::Rgba;
use super::chassis::{self, Canvas, Mask, Shape, BLACK, WHITE};
use super::xt_chassis::{Cap, DEC, INC, MODE, CTRL, EXIT, UP, NUM, V_CARD, PREVIEW, KEY_PAD, BANK_DOWN, BANK_UP, SHIFT, LEFT, DOWN, RIGHT};

/// A cell's size in logical px, and the sheet's cells per column and per row.
pub const CELL: (f32, f32) = (52.0, 38.0);
const CELL_W: usize = 52;
const CELL_H: usize = 38;
const COLUMNS: usize = 2;
const ROWS: usize = 25;
const SHEET_W: usize = COLUMNS * CELL_W;
const SHEET_H: usize = ROWS * CELL_H;

/// The face's corner radius and the margin the cap is inset from its spot.
const FACE_RADIUS: f64 = 4.0;
const FACE_INSET: f64 = 0.4;

/// Every cap of the sheet, one per row: the number pad 1 to 10, then the rest.
pub const ALL: [Cap; 25] = [
    NUM[0],
    NUM[1],
    NUM[2],
    NUM[3],
    NUM[4],
    NUM[5],
    NUM[6],
    NUM[7],
    NUM[8],
    NUM[9],
    V_CARD,
    PREVIEW,
    KEY_PAD,
    BANK_DOWN,
    BANK_UP,
    MODE,
    CTRL,
    EXIT,
    DEC,
    UP,
    INC,
    SHIFT,
    LEFT,
    DOWN,
    RIGHT,
];

/// The row of `cap` in the sheet, or `None` for a cap that is not on it.
#[must_use]
pub fn index_of(cap: Cap) -> Option<usize> {
    ALL.iter().position(|c| *c == cap)
}

/// The panel position (logical, whole px) of the top-left corner of `cap`'s cell. The cap's spot
/// keeps its fraction inside the cell, so the face lands on its exact position on the panel.
#[must_use]
pub fn anchor(cap: Cap) -> (f32, f32) {
    (cap.spot.x.floor() - 4.0, cap.spot.y.floor() - 4.0)
}

/// The sprite sheet's texture, uploaded once per scale.
#[derive(Clone)]
pub struct CapSprites {
    pub texture: TextureHandle,
}

/// The sheet at `scale` (1 or 2), uploaded on first use and kept in egui's temporary memory.
#[must_use]
pub fn sprites(ctx: &egui::Context, scale: usize) -> CapSprites {
    let id = Id::unique(("vxt-xt-caps", scale));
    if let Some(cached) = ctx.data(|d| d.get_temp::<CapSprites>(id)) {
        return cached;
    }
    let image = image_for(scale);
    let color = ColorImage::from_rgba_unmultiplied([image.width, image.height], &image.pixels);
    let texture = ctx.load_texture(format!("xt-caps-{scale}x"), color, TextureOptions::LINEAR);
    let sprites = CapSprites { texture };
    ctx.data_mut(|d| d.insert_temp(id, sprites.clone()));
    sprites
}

/// The normalised UV rect of a cell of the sheet: row `index`, column 0 (up) or 1 (pressed).
#[must_use]
pub fn uv(index: usize, down: bool) -> egui::Rect {
    let column = usize::from(down);
    let (w, h) = (SHEET_W as f32, SHEET_H as f32);
    let min = egui::pos2((column * CELL_W) as f32 / w, (index * CELL_H) as f32 / h);
    let max = egui::pos2(((column + 1) * CELL_W) as f32 / w, ((index + 1) * CELL_H) as f32 / h);
    egui::Rect::from_min_max(min, max)
}

/// The sheet at `scale` (1 or 2), rendered once per process.
fn image_for(scale: usize) -> &'static Rgba {
    static X1: OnceLock<Rgba> = OnceLock::new();
    static X2: OnceLock<Rgba> = OnceLock::new();
    match scale {
        1 => X1.get_or_init(|| render_sheet(1)),
        _ => X2.get_or_init(|| render_sheet(2)),
    }
}

/// Renders the whole sheet at `scale`.
fn render_sheet(scale: usize) -> Rgba {
    render_alpha(SHEET_W, SHEET_H, scale, |c| {
        for (index, cap) in ALL.iter().enumerate() {
            draw_cell(c, *cap, index, false);
            draw_cell(c, *cap, index, true);
        }
    })
}

/// Renders `draw` over a black and then a white canvas of `width` x `height` logical px and
/// recovers straight RGBA. Each paint operation mixes linearly with what is under it, so the white
/// pass minus the black pass is `(1 - alpha)` of white, which gives the alpha, and the black pass
/// divided by the alpha gives the colour.
fn render_alpha(width: usize, height: usize, scale: usize, draw: impl Fn(&mut Canvas)) -> Rgba {
    let mut black = Canvas::with_size(width, height, scale);
    draw(&mut black);
    let mut white = Canvas::with_size(width, height, scale);
    for p in &mut white.px {
        *p = [255.0; 3];
    }
    draw(&mut white);
    let mut pixels = Vec::with_capacity(black.px.len() * 4);
    for (b, w) in black.px.iter().zip(&white.px) {
        let diff = ((w[0] - b[0]) + (w[1] - b[1]) + (w[2] - b[2])) / 3.0;
        let alpha = (1.0 - diff / 255.0).clamp(0.0, 1.0);
        let rgb = if alpha > 1.0 / 255.0 { b.map(|v| (v / alpha).clamp(0.0, 255.0)) } else { [0.0; 3] };
        for v in rgb {
            pixels.push(v.round() as u8);
        }
        pixels.push((alpha * 255.0).round() as u8);
    }
    Rgba { width: width * scale, height: height * scale, pixels }
}

/// The cell's top-left corner in the sheet, in logical px, for `cap` in `column` (0 up, 1 pressed)
/// of row `index`.
fn cell_origin(cap: Cap, index: usize, column: usize) -> (f64, f64) {
    let (ax, ay) = anchor(cap);
    let ox = (column * CELL_W) as f64 + f64::from(cap.spot.x - ax);
    let oy = (index * CELL_H) as f64 + f64::from(cap.spot.y - ay);
    (ox, oy)
}

/// Draws one cap into its cell: the face with its shading, and the lens for a lens cap.
fn draw_cell(c: &mut Canvas, cap: Cap, index: usize, down: bool) {
    let column = usize::from(down);
    let (ox, oy) = cell_origin(cap, index, column);
    let sink = if down { 1.0 } else { 0.0 };
    let face = chassis::rect(
        ox + FACE_INSET,
        oy + FACE_INSET + sink,
        f64::from(cap.spot.w) - 2.0 * FACE_INSET,
        f64::from(cap.spot.h) - 2.0 * FACE_INSET,
    );
    let shape = c.shape(face, FACE_RADIUS);
    if down {
        gradient(c, shape, [48.0, 49.0, 54.0], [32.0, 33.0, 37.0]);
        c.inset_shadow(face, FACE_RADIUS, 0.0, 1.0, 1.0, 0.0, WHITE, 0.10);
        c.inset_shadow(face, FACE_RADIUS, 0.0, 1.5, 3.0, 0.0, BLACK, 0.6);
    } else {
        c.outer_shadow(face, FACE_RADIUS, 0.0, 1.0, 1.5, 0.0, BLACK, 0.7);
        gradient(c, shape, [70.0, 72.0, 78.0], [44.0, 45.0, 50.0]);
        c.inset_shadow(face, FACE_RADIUS, 0.0, 1.0, 1.0, 0.0, WHITE, 0.22);
        c.inset_shadow(face, FACE_RADIUS, 0.0, -1.0, 2.0, 0.0, BLACK, 0.5);
    }
    if cap.lens {
        lens(c, face, shape, down);
    }
}

/// Fills the face's antialiased shape with a vertical gradient from `top` to `bottom`, in device px.
fn gradient(c: &mut Canvas, shape: Shape, top: [f32; 3], bottom: [f32; 3]) {
    let (x0, y0, x1, y1) = shape.bounds(1.0);
    for py in y0..y1 {
        for px in x0..x1 {
            let cover = shape.cover(px as f64 + 0.5, py as f64 + 0.5);
            if cover <= 0.0 {
                continue;
            }
            let t = (((py as f64 + 0.5) - shape.y) / shape.h).clamp(0.0, 1.0) as f32;
            let colour: [f32; 3] = std::array::from_fn(|i| top[i] + (bottom[i] - top[i]) * t);
            c.blend(px, py, colour, cover);
        }
    }
}

/// The lens of a lens cap: a bar centred in the face. Unlit it is a dark red bar with a light
/// inner edge. Pressed it is lit: a red glow clipped to the face, the bar, and a hot core.
fn lens(c: &mut Canvas, face: chassis::Rect, face_shape: Shape, down: bool) {
    let (bw, bh) = (0.62 * face.w, 0.36 * face.h);
    let bar = chassis::rect(face.x + (face.w - bw) / 2.0, face.y + (face.h - bh) / 2.0, bw, bh);
    let radius = bh / 2.0;
    if !down {
        c.fill(bar, radius, [58.0, 14.0, 12.0], 1.0);
        c.inset_shadow(bar, radius, 0.0, 1.0, 2.0, 0.0, BLACK, 0.6);
        c.inset_shadow(bar, radius, 0.0, 0.5, 0.5, 0.0, WHITE, 0.08);
        return;
    }
    let s = c.scale;
    blurred(c, bar, radius, 4.0 * s, [255.0, 60.0, 40.0], 0.75, Some(&face_shape));
    c.fill(bar, radius, [255.0, 70.0, 48.0], 1.0);
    let (cw, ch) = (0.6 * bw, 0.5 * bh);
    let core = chassis::rect(bar.x + (bw - cw) / 2.0, bar.y + (bh - ch) / 2.0, cw, ch);
    blurred(c, core, ch / 2.0, 1.5 * s, [255.0, 170.0, 140.0], 0.6, None);
}

/// Composites a rounded rect blurred by a gaussian of `sigma` device px, at `alpha`, where `clip`
/// (if any) covers.
fn blurred(c: &mut Canvas, r: chassis::Rect, radius: f64, sigma: f64, colour: [f32; 3], alpha: f32, clip: Option<&Shape>) {
    let shape = c.shape(r, radius);
    let mut mask = Mask::new(shape.bounds(3.0 * sigma + 2.0));
    mask.fill_with(|x, y| shape.cover(x, y));
    mask.blur(sigma);
    c.paint_mask(&mask, colour, alpha, clip);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A white fill at alpha 0.5 is alpha 128 and colour 255 inside its rect, and clear outside.
    #[test]
    fn render_alpha_recovers_a_half_white_fill() {
        let rgba = render_alpha(12, 12, 1, |c| c.fill(chassis::rect(2.0, 2.0, 6.0, 6.0), 0.0, WHITE, 0.5));
        assert_eq!((rgba.width, rgba.height), (12, 12));
        let at = |x: usize, y: usize| &rgba.pixels[(y * 12 + x) * 4..(y * 12 + x) * 4 + 4];
        for y in 3..7 {
            for x in 3..7 {
                let p = at(x, y);
                assert!(p[..3].iter().all(|&v| (i32::from(v) - 255).abs() <= 1), "colour at {x},{y}: {p:?}");
                assert!((i32::from(p[3]) - 128).abs() <= 1, "alpha at {x},{y}: {p:?}");
            }
        }
        assert_eq!(at(0, 0)[3], 0);
        assert_eq!(at(11, 11)[3], 0);
    }

    #[test]
    fn the_sheet_is_two_columns_of_every_cap_and_fits_the_gpu_limit() {
        assert_eq!(ALL.len(), ROWS);
        assert_eq!((CELL.0 as usize, CELL.1 as usize), (CELL_W, CELL_H));
        assert_eq!((SHEET_W, SHEET_H), (104, 950));
        for scale in [1, 2] {
            assert!(SHEET_W * scale <= 2048 && SHEET_H * scale <= 2048);
        }
    }

    #[test]
    fn every_cap_has_its_own_row() {
        for (row, cap) in ALL.iter().enumerate() {
            assert_eq!(index_of(*cap), Some(row));
        }
    }

    /// The face of every cap, in both states (the pressed one sinks 1 px), keeps 2 px from its cell's
    /// edges, so the shadows and the glow stay inside the cell.
    #[test]
    fn every_face_fits_its_cell_with_a_margin() {
        for cap in ALL {
            let (ax, ay) = anchor(cap);
            let x0 = f64::from(cap.spot.x - ax) + FACE_INSET;
            let y0 = f64::from(cap.spot.y - ay) + FACE_INSET;
            let w = f64::from(cap.spot.w) - 2.0 * FACE_INSET;
            let h = f64::from(cap.spot.h) - 2.0 * FACE_INSET;
            for sink in [0.0, 1.0] {
                let (left, top) = (x0, y0 + sink);
                let (right, bottom) = (left + w, top + h);
                assert!(left >= 2.0 && top >= 2.0, "{cap:?} starts outside the margin");
                assert!(right <= CELL.0 as f64 - 2.0 && bottom <= CELL.1 as f64 - 2.0, "{cap:?} ends outside the margin");
            }
        }
    }

    #[test]
    fn anchors_are_whole_px_and_the_cell_keeps_the_fraction() {
        for cap in ALL {
            let (ax, ay) = anchor(cap);
            assert!(ax.fract() == 0.0 && ay.fract() == 0.0);
            let fraction = cap.spot.x - ax;
            assert!((4.0..5.0).contains(&fraction), "{cap:?}");
        }
    }

    #[test]
    fn uv_rects_cover_one_cell_each() {
        let up = uv(3, false);
        let down = uv(3, true);
        assert!((up.width() - CELL.0 / SHEET_W as f32).abs() < 1e-6);
        assert!((down.min.x - up.max.x).abs() < 1e-6, "the pressed column follows the up column");
        assert!((up.height() - CELL.1 / SHEET_H as f32).abs() < 1e-6);
        assert!((up.min.y - 3.0 * CELL.1 / SHEET_H as f32).abs() < 1e-6);
    }

    /// Writes the sheet at 1x and 2x to `CHASSIS_OUT` (a directory), for a visual check:
    /// `CHASSIS_OUT=<dir> cargo test --release write_xt_caps_sheet -- --ignored`.
    #[test]
    #[ignore = "writes PNG files for a visual check"]
    fn write_xt_caps_sheet() {
        let Ok(dir) = std::env::var("CHASSIS_OUT") else { return };
        for scale in [1, 2] {
            let image = render_sheet(scale);
            let file = std::fs::File::create(format!("{dir}/xt-caps-{scale}x.png")).expect("create png");
            let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), image.width as u32, image.height as u32);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.write_header().expect("header").write_image_data(&image.pixels).expect("data");
        }
    }
}
