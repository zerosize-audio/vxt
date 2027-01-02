//! Local patch (see README.md): which frames need no drawing.

use std::time::{Duration, Instant};

use baseview::dpi::PhysicalSize;
use egui::{FullOutput, Rgba};

/// Whether a frame that looks like the one on screen is left undrawn. Windows only, where
/// `windows::is_visible` tells when the window's picture may be missing.
pub(crate) const SKIP_UNCHANGED: bool = cfg!(target_os = "windows");

/// An unchanged frame is still drawn this long after the last one, in case the system lost the
/// window's picture (a display change, a restarted graphics driver).
const REDRAW_AFTER: Duration = Duration::from_secs(1);

/// The frame on screen: all that decides what the renderer draws, besides texture changes.
pub(crate) struct Drawn {
    pub(crate) shapes: Vec<egui::epaint::ClippedShape>,
    pub(crate) physical_size: PhysicalSize<u32>,
    pub(crate) pixels_per_point: f32,
    pub(crate) bg_color: Rgba,
    pub(crate) at: Instant,
}

impl Drawn {
    /// Whether drawing `new` at `now` would give the picture already on screen. A paint callback is
    /// the same only if it is the same `Arc`, so a new one always draws.
    pub(crate) fn covers(&self, new: &FullOutput, physical_size: PhysicalSize<u32>, bg_color: Rgba, now: Instant) -> bool {
        new.textures_delta.is_empty()
            && now.saturating_duration_since(self.at) < REDRAW_AFTER
            && self.physical_size == physical_size
            && self.pixels_per_point == new.pixels_per_point
            && self.bg_color == bg_color
            && self.shapes == new.shapes
    }
}

/// Add the texture changes of a newer frame to those `held` back from frames that were not drawn.
/// A whole image replaces what was held for its texture, and a freed texture's images are dropped
/// (`TexturesDelta::append` does both), so that a window hidden for hours holds at most one whole
/// image per texture.
pub(crate) fn hold_textures(held: &mut egui::TexturesDelta, newer: egui::TexturesDelta) {
    held.append(newer);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(side: usize) -> egui::ImageData {
        egui::ColorImage::filled([side, side], egui::Color32::BLACK).into()
    }

    fn whole(id: u64, side: usize) -> (egui::TextureId, egui::epaint::ImageDelta) {
        let delta = egui::epaint::ImageDelta::full(image(side), egui::TextureOptions::NEAREST);
        (egui::TextureId::Managed(id), delta)
    }

    fn patch(id: u64) -> (egui::TextureId, egui::epaint::ImageDelta) {
        let options = egui::TextureOptions::NEAREST;
        (egui::TextureId::Managed(id), egui::epaint::ImageDelta::partial([0, 0], image(1), options))
    }

    #[test]
    fn only_a_frame_that_looks_the_same_is_covered() {
        let rect = egui::Rect::from_min_size(egui::pos2(1.0, 2.0), egui::vec2(3.0, 4.0));
        let clipped = |shape: egui::Shape| egui::epaint::ClippedShape::new(rect, shape);
        let filled = |color| clipped(egui::Shape::rect_filled(rect, 0.0, color));
        let callback = || {
            clipped(egui::Shape::Callback(egui::PaintCallback { rect, callback: std::sync::Arc::new(0u8) }))
        };
        let frame = |shapes: &[egui::epaint::ClippedShape]| FullOutput {
            shapes: shapes.to_vec(),
            pixels_per_point: 1.0,
            ..FullOutput::default()
        };
        let shapes = [filled(egui::Color32::RED), callback()];
        let (size, bg, at) = (PhysicalSize::new(8, 6), Rgba::BLACK, Instant::now());
        let drawn = Drawn {
            shapes: shapes.to_vec(),
            physical_size: size,
            pixels_per_point: 1.0,
            bg_color: bg,
            at,
        };
        assert!(drawn.covers(&frame(&shapes), size, bg, at), "the same frame");
        let recoloured = [filled(egui::Color32::BLUE), shapes[1].clone()];
        assert!(!drawn.covers(&frame(&recoloured), size, bg, at), "another colour");
        assert!(!drawn.covers(&frame(&[shapes[0].clone(), callback()]), size, bg, at), "a new callback");
        assert!(!drawn.covers(&frame(&shapes[..1]), size, bg, at), "a shape less");
        assert!(!drawn.covers(&frame(&shapes), PhysicalSize::new(9, 6), bg, at), "another size");
        assert!(!drawn.covers(&frame(&shapes), size, Rgba::WHITE, at), "another background");
        assert!(!drawn.covers(&frame(&shapes), size, bg, at + REDRAW_AFTER), "drawn long ago");
        let zoomed = FullOutput { pixels_per_point: 2.0, ..frame(&shapes) };
        assert!(!drawn.covers(&zoomed, size, bg, at), "another scale");
        let mut textured = frame(&shapes);
        let (id, delta) = whole(1, 1);
        textured.textures_delta.push(id, delta);
        assert!(!drawn.covers(&textured, size, bg, at), "a new texture image");
        textured.textures_delta.clear();
    }

    fn delta_of(
        set: impl IntoIterator<Item = (egui::TextureId, egui::epaint::ImageDelta)>,
    ) -> egui::TexturesDelta {
        let mut delta = egui::TexturesDelta::default();
        for (id, image) in set {
            delta.push(id, image);
        }
        delta
    }

    #[test]
    fn held_textures_keep_the_newest_image_and_the_patches_after_it() {
        let mut held = egui::TexturesDelta::default();
        for side in 1..=100 {
            hold_textures(&mut held, delta_of([whole(1, side), patch(1), patch(2)]));
        }
        let of = |id| &held.set[&egui::TextureId::Managed(id)];
        let sizes: Vec<_> = of(1).iter().map(|delta| delta.image.size()).collect();
        assert_eq!(sizes, [[100, 100], [1, 1]], "the last whole image, then its patch");
        assert_eq!(of(2).len(), 100, "patches of an image already uploaded all count");
        held.clear();
    }

    #[test]
    fn a_texture_freed_while_held_is_not_uploaded() {
        let mut held = delta_of([whole(1, 4), whole(2, 4)]);
        let freed = egui::TextureId::Managed(1);
        let mut newer = egui::TexturesDelta::default();
        newer.free(freed);
        hold_textures(&mut held, newer);
        let ids: Vec<_> = held.set.keys().copied().collect();
        assert_eq!(ids, [egui::TextureId::Managed(2)], "only the live texture's image is left");
        assert!(held.free.iter().eq([&freed]));
        held.clear();
    }
}
