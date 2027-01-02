//! VOCODER page: the formant type as the hero word (a click steps it), the AUTO NOTE ON switch, an
//! attack and release graph with draggable nodes (the rise takes the attack, the fall the release),
//! then the level, reverb send, hold, unvoice and tone rings.

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "attack and release are 0..=100 values mapped to small screen fractions"
)]

use egui::{Align2, Pos2, Rect, Vec2};

use super::params;
use crate::native_ui::card::{self, CardUiState};
use crate::native_ui::kit::{self, RingSize};
use crate::native_ui::theme;
use crate::native_ui::NativeAction;

/// Left edge of the attack's rise, as a fraction of the graph.
const ATTACK_X0: f32 = 0.04;
/// Width of the attack's rise at 100, as a fraction of the graph.
const ATTACK_SPAN: f32 = 0.36;
/// Width of the flat top between the attack and the release, as a fraction of the graph.
const HOLD_W: f32 = 0.14;
/// Width of the fall's lead-in before the release span, as a fraction of the graph.
const RELEASE_X0: f32 = 0.04;
/// Width of the release's fall at 100, as a fraction of the graph.
const RELEASE_SPAN: f32 = 0.36;

/// The x of the attack's peak for `attack` (0..=100), in graph fractions.
#[must_use]
pub fn peak_x(attack: u8) -> f32 {
    ATTACK_X0 + ATTACK_SPAN * f32::from(attack.min(100)) / 100.0
}

/// The x where the release ends for `attack` and `release`, in graph fractions.
#[must_use]
pub fn release_x(attack: u8, release: u8) -> f32 {
    peak_x(attack) + HOLD_W + RELEASE_X0 + RELEASE_SPAN * f32::from(release.min(100)) / 100.0
}

/// The attack (0..=100) for a peak dragged to `x`.
#[must_use]
pub fn attack_from_x(x: f32) -> u8 {
    ((x - ATTACK_X0) / ATTACK_SPAN * 100.0).round().clamp(0.0, 100.0) as u8
}

/// The release (0..=100) for a release end dragged to `x`, given the attack.
#[must_use]
pub fn release_from_x(attack: u8, x: f32) -> u8 {
    ((x - peak_x(attack) - HOLD_W - RELEASE_X0) / RELEASE_SPAN * 100.0).round().clamp(0.0, 100.0) as u8
}

/// The graph's polyline and its two draggable nodes (the attack's peak and the release's end) in
/// graph fractions.
#[must_use]
pub fn envelope_points(attack: u8, release: u8) -> (Vec<Pos2>, Vec<Pos2>) {
    let peak = peak_x(attack);
    let end = release_x(attack, release);
    let line = vec![
        Pos2::new(0.0, 0.0),
        Pos2::new(peak, 1.0),
        Pos2::new(peak + HOLD_W, 1.0),
        Pos2::new(end, 0.0),
        Pos2::new(1.0, 0.0),
    ];
    let nodes = vec![Pos2::new(peak, 1.0), Pos2::new(end, 0.0)];
    (line, nodes)
}

/// Draw the VOCODER page inside `rect`.
pub(super) fn draw(ui: &mut egui::Ui, rect: Rect, st: &mut CardUiState, actions: &mut Vec<NativeAction>) {
    let painter = ui.painter().clone();
    let (left, top) = (rect.left(), rect.top());

    let _ = card::caption_at(&painter, Pos2::new(left, top + 16.0), Align2::LEFT_CENTER, "FORMANT TYPE", theme::INK_SEC);
    super::hero_word(ui, "voc_formant", Pos2::new(left, top + 80.0), 80.0, st, actions, &params::VOC_FORMANT_TYPE);
    let auto = Rect::from_min_size(Pos2::new(rect.right() - 240.0, top + 20.0), Vec2::new(240.0, zerosize_ui::metrics::BUTTON_H));
    card::switch(ui, "voc_auto_note", auto, "AUTO NOTE ON", st, actions, &params::VOC_AUTO_NOTE_ON);

    // The attack and release graph.
    let attack = st.value(&params::VOC_ATTACK);
    let release = st.value(&params::VOC_RELEASE);
    let caption_y = top + 168.0;
    let attack_w = card::caption_at(&painter, Pos2::new(left, caption_y), Align2::LEFT_CENTER, "ATTACK", theme::INK_SEC);
    painter.text(Pos2::new(left + attack_w + 16.0, caption_y), Align2::LEFT_CENTER, attack.to_string(), theme::font_mono(&painter, 18.0), theme::INK);
    let rel_x = rect.right() - 240.0;
    let rel_w = card::caption_at(&painter, Pos2::new(rel_x, caption_y), Align2::LEFT_CENTER, "RELEASE", theme::INK_SEC);
    painter.text(Pos2::new(rel_x + rel_w + 16.0, caption_y), Align2::LEFT_CENTER, release.to_string(), theme::font_mono(&painter, 18.0), theme::INK);

    let well = Rect::from_min_max(Pos2::new(left, top + 200.0), Pos2::new(rect.right(), top + 512.0));
    let (line, nodes) = envelope_points(attack, release);
    if let Some((node, p)) = kit::line_graph(ui, "voc_env", well, &line, &nodes) {
        if node == 0 {
            let next = attack_from_x(p.x);
            if next != attack {
                st.set(actions, params::VOC_ATTACK.offset, next);
            }
        } else {
            let next = release_from_x(attack, p.x);
            if next != release {
                st.set(actions, params::VOC_RELEASE.offset, next);
            }
        }
    }

    let items = [
        ("NATURAL LVL", params::VOC_NATURAL),
        ("NAT REVERB", params::VOC_NATURAL_REVERB),
        ("VOCODER LVL", params::VOC_LEVEL),
        ("HOLD", params::VOC_HOLD),
        ("UNVOICE DET", params::VOC_UNVOICE_DETECT),
        ("UNVOICE LVL", params::VOC_UNVOICE_LEVEL),
        ("TONE", params::VOC_TONE),
    ];
    super::ring_grid(ui, "voc_rings", Pos2::new(left, top + 560.0), rect.width(), 7, RingSize::Small, st, actions, &items);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Dragging a node to where its value is drawn gives the value back.
    #[test]
    fn dragging_a_node_returns_its_value() {
        for a in [0_u8, 1, 40, 100] {
            assert_eq!(attack_from_x(peak_x(a)), a, "attack {a}");
        }
        for (a, r) in [(0_u8, 0_u8), (40, 52), (100, 100), (100, 0)] {
            assert_eq!(release_from_x(a, release_x(a, r)), r, "attack {a} release {r}");
        }
    }

    /// The whole envelope stays inside the graph, whatever the attack and release.
    #[test]
    fn the_envelope_stays_inside_the_graph() {
        for (a, r) in [(0_u8, 0_u8), (100, 100), (100, 0), (0, 100)] {
            let (line, nodes) = envelope_points(a, r);
            assert!(line.iter().all(|p| (0.0..=1.0).contains(&p.x)), "attack {a} release {r}: {line:?}");
            assert!(nodes.iter().all(|p| (0.0..=1.0).contains(&p.x)));
        }
    }
}
