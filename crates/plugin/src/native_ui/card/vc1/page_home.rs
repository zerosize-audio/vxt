//! HOME: the program number huge with chevrons, the patch name, two signal lanes (UPPER and
//! LOWER: tone name, structure as two partial circles, mute by click), the tone-balance crossfader
//! and eight rings along the bottom.

use nih_plug_egui::egui::{self, Align2, Pos2, Rect, Sense, Stroke, Vec2};
use vxt_engine::card_sysex::d50_name;

use super::params::{self as p, PATCH_BASE};
use super::{band, caption, program_label, ROW_RING};
use crate::native_ui::card::{random_row, ring_row, CardUiState, Param};
use crate::native_ui::kit;
use crate::native_ui::{page_amp, typed};
use crate::native_ui::theme::{self, font_mono, font_ui_bold};
use crate::native_ui::NativeAction;

/// Per structure (raw 0..=6): whether partial 1 and partial 2 are PCM, and whether the pair is
/// ring-modulated.
pub(super) const P1_PCM: [bool; 7] = [false, false, true, true, false, true, true];
pub(super) const P2_PCM: [bool; 7] = [false, false, false, false, true, true, true];
pub(super) const RING_MOD: [bool; 7] = [false, true, false, true, true, false, true];

/// Draw HOME inside `content`.
pub fn draw(ui: &mut egui::Ui, content: Rect, st: &mut CardUiState, actions: &mut Vec<NativeAction>) {
    hero(ui, content, st, actions);
    random_row(ui, "vc1_home", content.left() + 352.0, content.right(), content.top() + 216.0, st);
    lane(ui, content, st, actions, 0, "UPPER", 296.0);
    lane(ui, content, st, actions, 1, "LOWER", 376.0);
    crossfader(ui, content, st, actions, 488.0);
    let items = [
        ("U CUTOFF", p::P_CUTOFF.at(p::partial_base(0, 0))),
        ("U RESO", p::P_RESO.at(p::partial_base(0, 0))),
        ("L CUTOFF", p::P_CUTOFF.at(p::partial_base(1, 0))),
        ("L RESO", p::P_RESO.at(p::partial_base(1, 0))),
        ("CHORUS", p::C_CHORUS_BALANCE.at(p::common_base(0))),
        ("REVERB", p::K_REVERB_BAL.at(PATCH_BASE)),
        ("BALANCE", p::K_TONE_BAL.at(PATCH_BASE)),
        ("VOLUME", p::K_TOTAL_VOL.at(PATCH_BASE)),
    ];
    ring_row(ui, "vc1_home", band(content, 584.0, ROW_RING.slot_height()), ROW_RING, st, actions, &items);
}

/// The program number (chevrons send program changes) and the patch name with its key mode and
/// reverb type.
fn hero(ui: &mut egui::Ui, content: Rect, st: &mut CardUiState, actions: &mut Vec<NativeAction>) {
    let painter = ui.painter().clone();
    let left = content.left();
    let top = content.top();
    let mid = top + 104.0;
    let num_x = left + 168.0;

    // The program number types in by double-click, and Enter sends that program as a program change.
    let number = program_label(st.vc1.program);
    let number_at = kit::numeral_rect(&painter, Pos2::new(num_x, mid), Align2::CENTER_CENTER, &number, 128.0);
    let number_resp = ui.interact(number_at, ui.scope_id().with("vc1_program_num"), Sense::click());
    let read = |t: &str| typed::read(t, 0, 63, &|v: i32| program_label(v as u8));
    let entry = typed::name_entry(ui, &number_resp, number_at, &number, &read, false);
    if let Some(v) = entry.value {
        let next = v as u8;
        if st.program_change(actions, None, next) {
            st.vc1.program = next;
        }
    }
    if !entry.editing {
        let _ = kit::big_numeral(&painter, Pos2::new(num_x, mid), Align2::CENTER_CENTER, &number, 128.0, theme::INK);
    }

    for (dir, cx, step) in [(-1_i8, left + 12.0, 63_u8), (1, num_x + 120.0, 1)] {
        let rect = Rect::from_center_size(Pos2::new(cx, mid), Vec2::new(40.0, 72.0));
        let resp = ui.interact(rect, ui.scope_id().with(("vc1_program", dir)), Sense::click());
        let color = if resp.hovered() { theme::INK } else { theme::INK_SEC };
        kit::draw_chevron(&painter, rect.center(), dir, color);
        if resp.clicked() {
            let next = (st.vc1.program + step) % 64;
            if st.program_change(actions, None, next) {
                st.vc1.program = next;
            }
        }
    }

    let name = d50_name(st.bytes(PATCH_BASE, 18));
    let avail = content.width() - 352.0;
    let (shown, size) = kit::fit_name(&painter, &name, avail, 52.0, 36.0);
    painter.text(Pos2::new(left + 352.0, top + 72.0), Align2::LEFT_CENTER, shown, font_ui_bold(&painter, size), theme::INK);

    let at_row = top + 150.0;
    caption(ui, Pos2::new(left + 352.0, at_row), "KEY MODE");
    let key = usize::from(st.value(&p::K_KEY_MODE.at(PATCH_BASE)));
    let word = p::KEY_MODE.get(key).copied().unwrap_or("");
    painter.text(Pos2::new(left + 480.0, at_row), Align2::LEFT_CENTER, word, font_mono(&painter, 18.0), theme::INK);

    caption(ui, Pos2::new(left + 680.0, at_row), "REVERB");
    let rev = i32::from(st.value(&p::K_REVERB_TYPE.at(PATCH_BASE)));
    let rev_text = p::K_REVERB_TYPE.show.text(rev);
    painter.text(Pos2::new(left + 800.0, at_row), Align2::LEFT_CENTER, rev_text, font_mono(&painter, 18.0), theme::INK);
}

/// Whether partial `k` (0 or 1) of `tone` sounds: its bit in the common block's partial mute.
pub(super) fn partial_sounds(st: &CardUiState, tone: usize, k: usize) -> bool {
    st.get(p::common_base(tone) + 0x2E) & (1 << k) != 0
}

/// Flips partial `k` of `tone` in the common block's partial mute, and sends the `DT1`.
pub(super) fn toggle_partial(st: &mut CardUiState, actions: &mut Vec<NativeAction>, tone: usize, k: usize) {
    let offset = p::common_base(tone) + 0x2E;
    let mute = st.get(offset);
    st.set(actions, offset, mute ^ (1 << k));
}

/// Structure glyph and mute toggles for one tone. Partial circles: click toggles the partial's
/// bit in the common block's partial mute (see [`toggle_partial`]).
fn lane(ui: &mut egui::Ui, content: Rect, st: &mut CardUiState, actions: &mut Vec<NativeAction>, tone: usize, label: &str, top: f32) {
    let painter = ui.painter().clone();
    let left = content.left();
    let cy = content.top() + top;
    caption(ui, Pos2::new(left, cy), label);

    let common = p::common_base(tone);
    let name = d50_name(st.bytes(common, 10));
    painter.text(Pos2::new(left + 192.0, cy), Align2::LEFT_CENTER, name, font_mono(&painter, 26.0), theme::INK);

    let s = usize::from(st.value(&p::C_STRUCTURE.at(common)).min(6));
    let x0 = left + 480.0;
    for (k, pcm) in [P1_PCM[s], P2_PCM[s]].into_iter().enumerate() {
        let c = Pos2::new(x0 + 112.0 * k as f32, cy);
        let sounds = partial_sounds(st, tone, k);
        let resp = ui.interact(Rect::from_center_size(c, Vec2::splat(44.0)), ui.scope_id().with(("vc1_mute", tone, k)), Sense::click());
        if resp.clicked() {
            toggle_partial(st, actions, tone, k);
        }
        let ring = if resp.hovered() {
            theme::INK_SEC
        } else if sounds {
            theme::INK
        } else {
            theme::HAIRLINE_HI
        };
        painter.circle_stroke(c, 22.0, Stroke::new(1.0_f32, ring));
        let letter = if pcm { "P" } else { "S" };
        painter.text(c, Align2::CENTER_CENTER, letter, font_mono(&painter, 18.0), if sounds { theme::INK } else { theme::INK_MUTED });
    }
    let joiner = if RING_MOD[s] { "×" } else { "+" };
    painter.text(Pos2::new(x0 + 56.0, cy), Align2::CENTER_CENTER, joiner, font_mono(&painter, 24.0), theme::INK_SEC);

    let chorus = i32::from(st.value(&p::C_CHORUS_TYPE.at(common)));
    caption(ui, Pos2::new(x0 + 300.0, cy), "CHORUS");
    painter.text(Pos2::new(x0 + 420.0, cy), Align2::LEFT_CENTER, p::C_CHORUS_TYPE.show.text(chorus), font_mono(&painter, 18.0), theme::INK);
}

/// Tone balance as a horizontal crossfader: left is the upper tone, right the lower.
fn crossfader(ui: &mut egui::Ui, content: Rect, st: &mut CardUiState, actions: &mut Vec<NativeAction>, top: f32) {
    let painter = ui.painter().clone();
    let cy = content.top() + top;
    let x_lo = content.left() + 192.0;
    let x_hi = content.right() - 192.0;
    caption(ui, Pos2::new(content.left(), cy), "UPPER");
    let _ = zerosize_ui::paint_tracked(&painter, Pos2::new(content.right(), cy), Align2::RIGHT_CENTER, "LOWER", zerosize_ui::Type::CAPTION, theme::INK_SEC);

    let param: Param = p::K_TONE_BAL.at(PATCH_BASE);
    let v = i32::from(st.value(&param));
    let hit = Rect::from_min_max(Pos2::new(x_lo, cy - 20.0), Pos2::new(x_hi, cy + 20.0));
    let loaded = st.reference_value(&param).map_or(50, i32::from);
    let d = page_amp::drag_value(ui, "vc1_crossfader", hit, v, 0, 100, loaded);
    // The balance has no drawn number: its field opens over the handle, with the plain 0..=100.
    let handle = |value: i32| x_lo + (x_hi - x_lo) * value as f32 / 100.0;
    let at = Rect::from_center_size(Pos2::new(handle(v), cy), Vec2::ZERO);
    let typed_value = page_amp::numeral_entry(ui, "vc1_crossfader", at, v, (0, 100), &|n| n.to_string(), d.double_clicked);
    let new = typed_value.or(d.value);
    if let Some(nv) = new {
        st.set(actions, param.offset, nv as u8);
    }
    let shown = new.unwrap_or(v);
    painter.line_segment([Pos2::new(x_lo, cy), Pos2::new(x_hi, cy)], Stroke::new(1.0_f32, theme::HAIRLINE_HI));
    painter.circle_filled(Pos2::new(handle(shown), cy), 8.0, if d.dragging { theme::ACCENT } else { theme::INK });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_ui::card::sample_state;
    use crate::native_ui::typed::harness::{click, enter, text, Screen};
    use crate::native_ui::typed;
    use nih_plug_egui::egui::Modifiers;
    use vxt_engine::card_sysex::Model;

    /// The page's content rect (1200 × 780) and the crossfader's handle at balance 50.
    fn content() -> Rect {
        Rect::from_min_size(Pos2::ZERO, Vec2::new(1200.0, 780.0))
    }

    fn handle_point() -> Pos2 {
        Pos2::new(600.0, 488.0)
    }

    /// Double-clicking the crossfader's handle, typing 80 and pressing Enter writes balance 80.
    #[test]
    fn typing_the_tone_balance_writes_it() {
        let mut s = Screen::new();
        let mut st = sample_state(Model::Vc1, |_| 50);
        let mut actions = Vec::new();
        let param = p::K_TONE_BAL.at(PATCH_BASE);
        let draw = |s: &mut Screen, st: &mut CardUiState, actions: &mut Vec<NativeAction>, events| {
            s.frame(events, Modifiers::NONE, |ui| crossfader(ui, content(), st, actions, 488.0));
        };
        draw(&mut s, &mut st, &mut actions, vec![]);
        draw(&mut s, &mut st, &mut actions, click(handle_point(), Modifiers::NONE));
        draw(&mut s, &mut st, &mut actions, click(handle_point(), Modifiers::NONE));
        assert!(actions.is_empty(), "the double-click sends nothing");
        draw(&mut s, &mut st, &mut actions, vec![text("80")]);
        draw(&mut s, &mut st, &mut actions, vec![enter()]);
        assert_eq!(st.value(&param), 80, "typed 80 is balance 80");
        assert!(!actions.is_empty(), "the balance is written to the card");
    }

    /// One frame of the VC-1 HOME hero on `s`; returns the frame's root id.
    fn hero_frame(s: &mut Screen, st: &mut CardUiState, actions: &mut Vec<NativeAction>, events: Vec<nih_plug_egui::egui::Event>) -> egui::Id {
        let mut root = None;
        s.frame(events, Modifiers::NONE, |ui| {
            root = Some(ui.scope_id());
            hero(ui, content(), st, actions);
        });
        root.expect("the hero was drawn")
    }

    /// Double-clicking the program number, typing `35` and Enter sends program 35 (bank 3, number 5) as a
    /// program change and makes it the current program.
    #[test]
    fn typing_the_program_number_selects_that_program() {
        let mut s = Screen::new();
        let mut st = sample_state(Model::Vc1, |_| 0);
        let mut actions = Vec::new();
        let root = hero_frame(&mut s, &mut st, &mut actions, vec![]);
        let number = root.with("vc1_program_num");
        let at = s.ctx.read_response(number).expect("the number is laid out").rect.center();
        hero_frame(&mut s, &mut st, &mut actions, click(at, Modifiers::NONE));
        hero_frame(&mut s, &mut st, &mut actions, click(at, Modifiers::NONE));
        assert!(actions.is_empty(), "the double-click sends nothing: {actions:?}");
        assert!(typed::is_open(&s.ctx, number.with("typed")), "the double-click opens the field on the number");
        hero_frame(&mut s, &mut st, &mut actions, vec![text("35")]);
        hero_frame(&mut s, &mut st, &mut actions, vec![enter()]);
        assert_eq!(st.vc1.program, 20, "program 35 is index 20");
        assert!(!actions.is_empty(), "the program change is sent");
    }
}
