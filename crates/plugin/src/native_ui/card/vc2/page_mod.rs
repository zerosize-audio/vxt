//! MOD page (the modulator, the voice that drives the vocoder): key mode as a segment, the pitch,
//! time and formant as big rings with each one's control depth under it, then the level, its depth
//! and the tempo sync switch.

use egui::{Align2, Pos2, Rect, Vec2};

use super::params;
use crate::native_ui::card::{self, CardUiState};
use crate::native_ui::kit::RingSize;
use crate::native_ui::theme;
use crate::native_ui::NativeAction;

/// Draw the MOD page inside `rect`.
pub(super) fn draw(ui: &mut egui::Ui, rect: Rect, st: &mut CardUiState, actions: &mut Vec<NativeAction>) {
    let painter = ui.painter().clone();
    let (left, top) = (rect.left(), rect.top());

    let _ = card::caption_at(&painter, Pos2::new(left, top + 28.0), Align2::LEFT_CENTER, "KEY MODE", theme::INK_SEC);
    card::words(ui, "mod_key", Pos2::new(left + 168.0, top + 28.0), zerosize_ui::Type::SEGMENT, st, actions, &params::MOD_KEY_MODE);

    // Pitch, time and formant: each a big ring over its control depth.
    let col_w = rect.width() / 3.0;
    let big = [
        ("PITCH", params::MOD_PITCH, "PITCH MOD", params::MOD_PITCH_DEPTH),
        ("TIME", params::MOD_TIME, "TIME MOD", params::MOD_TIME_DEPTH),
        ("FORMANT", params::MOD_FORMANT, "FORMANT MOD", params::MOD_FORMANT_DEPTH),
    ];
    for (i, (label, p, depth_label, depth)) in big.into_iter().enumerate() {
        let x = left + col_w * i as f32;
        let slot = Rect::from_min_size(Pos2::new(x, top + 96.0), Vec2::new(col_w, RingSize::Large.slot_height()));
        card::ring(ui, &format!("mod_big_{i}"), slot, RingSize::Large, label, st, actions, &p);
        let depth_slot = Rect::from_min_size(Pos2::new(x, top + 304.0), Vec2::new(col_w, RingSize::Small.slot_height()));
        card::ring(ui, &format!("mod_depth_{i}"), depth_slot, RingSize::Small, depth_label, st, actions, &depth);
    }

    // Level and its depth, and the tempo sync switch beside them.
    let items = [("LEVEL", params::MOD_LEVEL), ("LEVEL MOD", params::MOD_LEVEL_DEPTH)];
    super::ring_grid(ui, "mod_level", Pos2::new(left, top + 512.0), rect.width(), 3, RingSize::Large, st, actions, &items);
    let sync = Rect::from_min_size(Pos2::new(left + col_w * 2.0 + 48.0, top + 584.0), Vec2::new(192.0, zerosize_ui::metrics::BUTTON_H));
    card::switch(ui, "mod_sync", sync, "TEMPO SYNC", st, actions, &params::MOD_SYNC);
}
