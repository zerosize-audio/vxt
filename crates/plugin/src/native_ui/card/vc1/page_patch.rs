//! COMMON: the key mode as a segment of nine words, the split point on a small drawn keyboard (drag
//! the marker), the key shifts, bender and aftertouch, portamento, hold, output, reverb, volume and
//! the chase, as rings and small segments.

use nih_plug_egui::egui::{self, Align2, Pos2, Rect, Sense, Shape, Stroke, Vec2};

use super::params::{self as p, PATCH_BASE};
use super::{band, caption, ROW_RING};
use crate::native_ui::card::{ring_row, switch, words, CardUiState};
use crate::native_ui::theme::{self, font_mono};
use crate::native_ui::NativeAction;

/// The keyboard shown for the split point: MIDI 36 (C2) to 96, the 61 notes of the split range.
const KB_LOW: i32 = 36;
const KB_NOTES: i32 = 61;

/// Draw PATCH inside `content`.
pub fn draw(ui: &mut egui::Ui, content: Rect, st: &mut CardUiState, actions: &mut Vec<NativeAction>) {
    let top = content.top();
    let left = content.left();

    // Key mode: a segment of nine words.
    let key = p::K_KEY_MODE.at(PATCH_BASE);
    caption(ui, Pos2::new(left, top + 16.0), "KEY MODE");
    let _ = words(ui, "vc1_patch_key", Pos2::new(left + 168.0, top + 16.0), zerosize_ui::Type::SEGMENT, st, actions, &key);

    split_keyboard(ui, content, st, actions);

    let row1 = [
        ("U SHIFT", p::K_U_SHIFT.at(PATCH_BASE)),
        ("L SHIFT", p::K_L_SHIFT.at(PATCH_BASE)),
        ("U FINE", p::K_U_FINE.at(PATCH_BASE)),
        ("L FINE", p::K_L_FINE.at(PATCH_BASE)),
        ("BEND RANGE", p::K_BENDER_RANGE.at(PATCH_BASE)),
        ("AFT BEND", p::K_AFT_BEND.at(PATCH_BASE)),
        ("PORTA TIME", p::K_PORTA_TIME.at(PATCH_BASE)),
    ];
    ring_row(ui, "vc1_patch_r1", band(content, 248.0, ROW_RING.slot_height()), ROW_RING, st, actions, &row1);

    let row2 = [
        ("TOTAL VOL", p::K_TOTAL_VOL.at(PATCH_BASE)),
        ("TONE BAL", p::K_TONE_BAL.at(PATCH_BASE)),
        ("REVERB BAL", p::K_REVERB_BAL.at(PATCH_BASE)),
        ("REVERB", p::K_REVERB_TYPE.at(PATCH_BASE)),
        ("OUTPUT", p::K_OUTPUT_MODE.at(PATCH_BASE)),
        ("CHASE LVL", p::K_CHASE_LEVEL.at(PATCH_BASE)),
        ("CHASE TIME", p::K_CHASE_TIME.at(PATCH_BASE)),
    ];
    ring_row(ui, "vc1_patch_r2", band(content, 392.0, ROW_RING.slot_height()), ROW_RING, st, actions, &row2);

    // Portamento and hold: a switch with its mode, and the hold mode.
    let porta_sw = p::K_PORTA_SW.at(PATCH_BASE);
    switch(ui, "vc1_porta_sw", Rect::from_min_size(Pos2::new(left, top + 552.0), Vec2::new(144.0, zerosize_ui::metrics::BUTTON_H)), "PORTA", st, actions, &porta_sw);
    let _ = words(ui, "vc1_porta_mode", Pos2::new(left + 176.0, top + 570.0), zerosize_ui::Type::SEGMENT, st, actions, &p::K_PORTA_MODE.at(PATCH_BASE));
    caption(ui, Pos2::new(left + 600.0, top + 570.0), "HOLD");
    let _ = words(ui, "vc1_hold_mode", Pos2::new(left + 696.0, top + 570.0), zerosize_ui::Type::SEGMENT, st, actions, &p::K_HOLD_MODE.at(PATCH_BASE));

    // Chase: a switch with its mode.
    let chase_sw = p::K_CHASE_SW.at(PATCH_BASE);
    switch(ui, "vc1_chase_sw", Rect::from_min_size(Pos2::new(left, top + 636.0), Vec2::new(144.0, zerosize_ui::metrics::BUTTON_H)), "CHASE", st, actions, &chase_sw);
    let _ = words(ui, "vc1_chase_mode", Pos2::new(left + 176.0, top + 654.0), zerosize_ui::Type::SEGMENT, st, actions, &p::K_CHASE_MODE.at(PATCH_BASE));
}

/// Whether a pitch class is a black key.
const fn is_black(note: i32) -> bool {
    matches!(note.rem_euclid(12), 1 | 3 | 6 | 8 | 10)
}

/// The rect of keyboard note `i` (0 is `KB_LOW`) in `kb`: white keys side by side over the full
/// height, black keys narrower and shorter, centred on the line between their white neighbours.
fn key_rect(kb: Rect, i: i32) -> Rect {
    let whites = (0..KB_NOTES).filter(|&n| !is_black(KB_LOW + n)).count() as f32;
    let white_w = kb.width() / whites;
    // The white keys below note `i`.
    let below = (0..i).filter(|&n| !is_black(KB_LOW + n)).count() as f32;
    if is_black(KB_LOW + i) {
        let w = white_w * 0.62;
        Rect::from_min_size(Pos2::new(kb.left() + white_w * below - w / 2.0, kb.top()), Vec2::new(w, kb.height() * 0.6))
    } else {
        Rect::from_min_size(Pos2::new(kb.left() + white_w * below, kb.top()), Vec2::new(white_w, kb.height()))
    }
}

/// The note (0 is `KB_LOW`) under `pos`: a black key where one is, the white key under it otherwise.
fn key_at(kb: Rect, pos: Pos2) -> i32 {
    let black = (0..KB_NOTES).filter(|&n| is_black(KB_LOW + n)).find(|&n| key_rect(kb, n).contains(pos));
    black.unwrap_or_else(|| {
        let x = pos.x.clamp(kb.left(), kb.right() - 0.01);
        (0..KB_NOTES).filter(|&n| !is_black(KB_LOW + n)).find(|&n| key_rect(kb, n).x_range().contains(x)).unwrap_or(0)
    })
}

/// The split point: a keyboard of 61 notes with the split marker. Drag or click to set it.
fn split_keyboard(ui: &mut egui::Ui, content: Rect, st: &mut CardUiState, actions: &mut Vec<NativeAction>) {
    let painter = ui.painter().clone();
    let left = content.left();
    let top = content.top();
    let kb = Rect::from_min_max(Pos2::new(left, top + 112.0), Pos2::new(content.right(), top + 200.0));

    let split = p::K_SPLIT.at(PATCH_BASE);
    let raw = i32::from(st.value(&split));
    let resp = ui.interact(kb, ui.scope_id().with("vc1_split"), Sense::click_and_drag());
    let mut shown = raw;
    if (resp.dragged() || resp.clicked())
        && let Some(ptr) = ui.input(|i| i.pointer.interact_pos())
    {
        let clamped = Pos2::new(ptr.x, ptr.y.clamp(kb.top(), kb.bottom()));
        shown = key_at(kb, clamped).clamp(0, 60);
        if shown != raw {
            st.set(actions, split.offset, shown as u8);
        }
    }

    let line = Stroke::new(1.0_f32, theme::HAIRLINE_HI);
    for i in (0..KB_NOTES).filter(|&n| !is_black(KB_LOW + n)) {
        let r = key_rect(kb, i);
        let fill = if i == shown { theme::ACCENT.gamma_multiply(0.35) } else { theme::ELEVATED };
        painter.rect(r, egui::CornerRadius::same(2), fill, line, egui::StrokeKind::Inside);
    }
    for i in (0..KB_NOTES).filter(|&n| is_black(KB_LOW + n)) {
        let r = key_rect(kb, i);
        let fill = if i == shown { theme::ACCENT } else { theme::VOID };
        painter.rect(r, egui::CornerRadius::same(1), fill, line, egui::StrokeKind::Inside);
    }
    let mx = key_rect(kb, shown.clamp(0, KB_NOTES - 1)).center().x;
    painter.add(Shape::line_segment([Pos2::new(mx, kb.top() - 12.0), Pos2::new(mx, kb.bottom() + 12.0)], Stroke::new(2.0_f32, theme::ACCENT)));

    caption(ui, Pos2::new(left, top + 88.0), "SPLIT");
    let text = p::K_SPLIT.show.text(shown);
    painter.text(Pos2::new(left + 112.0, top + 88.0), Align2::LEFT_CENTER, text, font_mono(&painter, 22.0), theme::INK);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_key_is_found_at_its_own_centre_and_the_whites_fill_the_keyboard() {
        let kb = Rect::from_min_size(Pos2::new(0.0, 100.0), Vec2::new(1200.0, 88.0));
        for i in 0..KB_NOTES {
            let r = key_rect(kb, i);
            assert_eq!(key_at(kb, Pos2::new(r.center().x, r.top() + 4.0)), i, "note {i}");
        }
        // 61 notes from C are 36 white keys, the last ending at the keyboard's right edge.
        let last = key_rect(kb, KB_NOTES - 1);
        assert!((last.right() - kb.right()).abs() < 0.01);
        // Below a black key's bottom, the white key under it is found.
        let c_sharp = key_rect(kb, 1);
        assert_eq!(key_at(kb, Pos2::new(c_sharp.center().x - 1.0, kb.bottom() - 2.0)), 0);
    }
}
