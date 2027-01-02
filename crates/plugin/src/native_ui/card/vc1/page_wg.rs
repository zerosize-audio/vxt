//! WG: the oscillators of the selected tone's two partials, side by side. A synth partial shows its wave
//! (SQU or SAW) drawn with its pulse width as the hero, and the PW rings; a PCM partial shows its wave's
//! number (one wave per 6 points of drag), the wave's name, as the card names it, whose click opens the
//! list of all, and the OSC page's PCM picture of the wave as the hero. Rings for coarse, fine and
//! keyfollow, and the LFO, P-ENV and BENDER modes as small segments.

use nih_plug_egui::egui::{self, Align2, Pos2, Rect, Sense, Shape, Stroke, Vec2};

use super::page_home::{P1_PCM, P2_PCM};
use super::params::{self as p};
use super::{band, both_partials, caption, ROW_RING};
use crate::native_ui::card::{ring_row, words, CardUiState};
use crate::native_ui::{page_amp, page_osc};
use crate::native_ui::picker::{self, Picked};
use crate::native_ui::theme::{self, font_mono};
use crate::native_ui::typed;
use crate::native_ui::NativeAction;

/// Draw WG inside `content`: both partials of the selected tone.
pub fn draw(ui: &mut egui::Ui, content: Rect, st: &mut CardUiState, actions: &mut Vec<NativeAction>) {
    both_partials(ui, content, st, actions, partial);
}

/// Partial `k`'s oscillator inside `rect`.
fn partial(ui: &mut egui::Ui, rect: Rect, st: &mut CardUiState, actions: &mut Vec<NativeAction>, k: usize) {
    let tone = st.vc1.tone;
    let base = p::partial_base(tone, k);
    let s = usize::from(st.value(&p::C_STRUCTURE.at(p::common_base(tone))).min(6));
    let pcm = if k == 0 { P1_PCM[s] } else { P2_PCM[s] };
    if pcm {
        let open = st.vc1.pcm_list.is_some();
        pcm_hero(ui, rect, st, actions, base);
        if !open && st.vc1.pcm_list.is_some() {
            st.vc1.partial = k;
        }
    } else {
        if st.vc1.partial == k {
            st.vc1.pcm_list = None;
        }
        synth_hero(ui, rect, st, actions, base);
    }

    // Three rings on the five-ring grid of the row below.
    let pitch = [("COARSE", p::P_COARSE.at(base)), ("FINE", p::P_FINE.at(base)), ("KEYFOLLOW", p::P_KEYFOLLOW.at(base))];
    let mut row = band(rect, PITCH_Y, ROW_RING.slot_height());
    row.set_width(rect.width() * 0.6);
    ring_row(ui, "vc1_wg_pitch", row, ROW_RING, st, actions, &pitch);
    if !pcm {
        let pw = [
            ("PW", p::P_PW.at(base)),
            ("PW VELO", p::P_PW_VELO.at(base)),
            ("PW AFT", p::P_PW_AFT.at(base)),
            ("PW LFO", p::P_PW_LFO_SEL.at(base)),
            ("LFO DEPTH", p::P_PW_LFO_DEPTH.at(base)),
        ];
        ring_row(ui, "vc1_wg_pw", band(rect, PW_Y, ROW_RING.slot_height()), ROW_RING, st, actions, &pw);
    }

    let modes = [("LFO", p::P_LFO_MODE.at(base)), ("P-ENV", p::P_ENV_MODE.at(base)), ("BENDER", p::P_BENDER_MODE.at(base))];
    for (i, (label, param)) in modes.into_iter().enumerate() {
        let cy = rect.top() + MODES_Y + MODES_STEP * i as f32;
        caption(ui, Pos2::new(rect.left(), cy), label);
        let _ = words(ui, &format!("vc1_wg_mode{i}"), Pos2::new(rect.left() + 112.0, cy), zerosize_ui::Type::SEGMENT, st, actions, &param);
    }
}

/// Top of the pitch rings and of the pulse-width rings, the first modulation mode's line and the step to the next.
const PITCH_Y: f32 = 284.0;
const PW_Y: f32 = 412.0;
const MODES_Y: f32 = 572.0;
const MODES_STEP: f32 = 48.0;

/// A synth partial: the wave segment and the waveform drawn from it and the pulse width.
fn synth_hero(ui: &mut egui::Ui, content: Rect, st: &mut CardUiState, actions: &mut Vec<NativeAction>, base: usize) {
    let painter = ui.painter().clone();
    let wave_p = p::P_WAVE.at(base);
    let square = st.value(&wave_p) == 0;
    caption(ui, Pos2::new(content.left(), content.top() + 16.0), "WAVE");
    let _ = words(ui, "vc1_wg_wave", Pos2::new(content.left() + 112.0, content.top() + 16.0), zerosize_ui::Type::SEGMENT, st, actions, &wave_p);

    let well = Rect::from_min_max(Pos2::new(content.left(), content.top() + 56.0), Pos2::new(content.right(), content.top() + 232.0));
    let pw = f32::from(st.value(&p::P_PW.at(base))) / 100.0;
    let duty = 0.1 + 0.8 * pw;
    let pts: Vec<Pos2> = wave_points(square, duty)
        .into_iter()
        .map(|(x, y)| Pos2::new(well.left() + x * well.width(), well.bottom() - y * well.height()))
        .collect();
    painter.line_segment([Pos2::new(well.left(), well.bottom()), Pos2::new(well.right(), well.bottom())], Stroke::new(1.0_f32, theme::HAIRLINE));
    painter.add(Shape::line(pts, Stroke::new(1.5_f32, theme::INK)));
    let pw_text = format!("PW {}", st.value(&p::P_PW.at(base)));
    painter.text(Pos2::new(well.right(), content.top() + 16.0), Align2::RIGHT_CENTER, pw_text, font_mono(&painter, 18.0), theme::INK_SEC);
}

/// Two periods of the wave, x and y in 0..=1 (y 1 is high). A square is a pulse of width `duty`;
/// a saw is a ramp with a drop.
fn wave_points(square: bool, duty: f32) -> Vec<(f32, f32)> {
    let mut v = Vec::with_capacity(10);
    for k in 0..2 {
        let x0 = k as f32 * 0.5;
        if square {
            v.extend([(x0, 0.0), (x0, 1.0), (x0 + 0.5 * duty, 1.0), (x0 + 0.5 * duty, 0.0), (x0 + 0.5, 0.0)]);
        } else {
            v.extend([(x0, 0.0), (x0 + 0.5, 1.0), (x0 + 0.5, 0.0)]);
        }
    }
    v
}

/// The drag length of the whole 0..=127 wave range: one wave per 6 points, so 127 × 6 points.
const PCM_DRAG_POINTS: f32 = 127.0 * 6.0;

/// Centre line of the PCM wave's number and name, below the content top, and the number's text size.
const PCM_Y: f32 = 72.0;
const PCM_NUMERAL: f32 = 72.0;
/// Left edge of the PCM wave's name, right of a three-digit number.
const PCM_NAME_X: f32 = 176.0;

/// A PCM partial: the wave's number (1 to 128) to drag, its name, and the wave drawn below them.
fn pcm_hero(ui: &mut egui::Ui, content: Rect, st: &mut CardUiState, actions: &mut Vec<NativeAction>, base: usize) {
    let painter = ui.painter().clone();
    caption(ui, Pos2::new(content.left(), content.top() + 16.0), "PCM WAVE");
    let param = p::P_PCM.at(base);
    let value = i32::from(st.value(&param));
    let loaded = st.reference_value(&param).map_or(0, i32::from);
    let hit = Rect::from_min_size(Pos2::new(content.left(), content.top() + 36.0), Vec2::new(PCM_NAME_X - 24.0, 72.0));
    let d = page_amp::drag_value_over(ui, "vc1_pcm", hit, value, 0, 127, loaded, PCM_DRAG_POINTS);
    if let Some(v) = d.value {
        st.set(actions, param.offset, v as u8);
    }
    pcm_name(ui, content, st, actions, base);
    let shown = st.value(&param);
    let color = if d.dragging { theme::ACCENT } else { theme::INK };
    let at = Pos2::new(content.left(), content.top() + PCM_Y);
    painter.text(at, Align2::LEFT_CENTER, (u16::from(shown) + 1).to_string(), font_mono(&painter, PCM_NUMERAL), color);
    let well = Rect::from_min_max(Pos2::new(content.left(), content.top() + 120.0), Pos2::new(content.right(), content.top() + 248.0));
    page_osc::draw_grid(&painter, well);
    page_osc::pcm_hero(&painter, well, u16::from(shown) + 1);
}

/// The PCM wave's name beside its number. A click opens the list of all waves, Alt-click returns to the
/// loaded wave. Without the card's names, the range instead.
fn pcm_name(ui: &mut egui::Ui, content: Rect, st: &mut CardUiState, actions: &mut Vec<NativeAction>, base: usize) {
    let param = p::P_PCM.at(base);
    let left = content.left() + PCM_NAME_X;
    let names = st.catalog.clone();
    let Some(name) = names.as_deref().and_then(|c| c.vc1_waves.get(usize::from(st.value(&param)))) else {
        caption(ui, Pos2::new(left, content.top() + PCM_Y), "1 TO 128");
        return;
    };
    let painter = ui.painter().clone();
    let at = Pos2::new(left, content.top() + PCM_Y - 8.0);
    let (shown, style) = page_amp::name_fit(&painter, name, content.right() - left);
    let name_at = page_amp::text_box(&painter, at, Align2::LEFT_CENTER, &shown, style);
    let resp = ui.interact(name_at, ui.scope_id().with("vc1_pcm_name"), Sense::click());
    if typed::alt_clicked(ui, &resp) {
        if let Some(loaded) = st.reference_value(&param) {
            st.set(actions, param.offset, loaded);
        }
    } else if resp.clicked() {
        st.vc1.pcm_list = Some(String::new());
    }
    let color = if resp.hovered() { theme::INK_SEC } else { theme::INK };
    let _ = zerosize_ui::paint_tracked(&painter, at, Align2::LEFT_CENTER, &shown, style, color);
    caption(ui, Pos2::new(left, content.top() + PCM_Y + 30.0), "CLICK TO CHOOSE");
}

/// The list of the card's PCM waves over `body` while it is open. A choice goes to the selected partial.
pub(super) fn draw_pcm_list(ui: &mut egui::Ui, body: Rect, st: &mut CardUiState, actions: &mut Vec<NativeAction>) {
    let Some(mut search) = st.vc1.pcm_list.take() else { return };
    let catalog = st.catalog.clone();
    let names = catalog.as_deref().map_or(&[][..], |c| &c.vc1_waves);
    let param = p::P_PCM.at(p::partial_base(st.vc1.tone, st.vc1.partial));
    let list = picker::List {
        salt: egui::IdSalt::new("vc1_pcm_list"),
        title: &format!("SELECT {} PARTIAL {} PCM WAVE", if st.vc1.tone == 0 { "UPPER" } else { "LOWER" }, st.vc1.partial + 1),
        current: st.value(&param).into(),
        jumps: false,
        rows: &|q| picker::pair_rows(picker::numbered(names, 1, q)),
    };
    match picker::draw_list(ui, body, &list, &mut search) {
        Some(Picked::Value(v)) => st.set(actions, param.offset, v as u8),
        Some(Picked::Close) => {}
        None => st.vc1.pcm_list = Some(search),
    }
}

/// A catalog with 128 made-up wave names (not the card's), for the tests and previews.
#[cfg(test)]
pub(super) fn sample_waves() -> std::sync::Arc<vxt_engine::synth_state::SynthCatalog> {
    let vc1_waves = (1..=128).map(|i| format!("Wave{}", char::from(b'A' + (i % 26) as u8)) + &i.to_string()).collect();
    std::sync::Arc::new(vxt_engine::synth_state::SynthCatalog { vc1_waves, ..Default::default() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_ui::card::sample_state;
    use crate::native_ui::typed::harness::{click, enter, text, Screen};
    use nih_plug_egui::egui::{Event, Modifiers, PointerButton};
    use vxt_engine::card_sysex::Model;

    /// The PCM hero's content rect, and the wave's value field's point on the drawn numeral.
    fn content() -> Rect {
        Rect::from_min_size(Pos2::ZERO, Vec2::new(1200.0, 400.0))
    }

    fn numeral_point() -> Pos2 {
        Pos2::new(content().left() + 40.0, content().top() + PCM_Y)
    }

    /// A click on the wave's name opens the list; a click on an entry sends
    /// that wave to the selected partial and closes the list. The search finds a wave by its name.
    #[test]
    fn the_wave_name_opens_a_list_that_sets_the_wave() {
        let mut s = Screen::new();
        let mut st = sample_state(Model::Vc1, |_| 2);
        st.catalog = Some(sample_waves());
        st.vc1.page = super::super::WG_PAGE;
        let mut actions = Vec::new();
        let screen = Rect::from_min_size(Pos2::ZERO, crate::native_ui::CANVAS);
        let (_, body, _) = crate::native_ui::card::frame(screen);
        let name = Pos2::new(body.left() + PCM_NAME_X + 20.0, body.top() + super::super::HALF_HEADER + 64.0);
        let mut frame = |events: Vec<Event>, st: &mut CardUiState| {
            s.frame(events, Modifiers::NONE, |ui| super::super::draw(ui, screen, st, &mut actions, false));
        };
        frame(vec![], &mut st);
        frame(click(name, Modifiers::NONE), &mut st);
        assert!(st.vc1.pcm_list.is_some(), "the list is open");
        // One entry is left by the search: it is the list's first.
        st.vc1.pcm_list = Some("wavex101".into());
        frame(vec![], &mut st);
        let first = Pos2::new(body.left() + 120.0, 230.0);
        frame(click(first, Modifiers::NONE), &mut st);
        frame(vec![], &mut st);
        let param = p::P_PCM.at(p::partial_base(0, 0));
        assert_eq!(st.value(&param), 100, "wave 101 is value 100");
        assert_eq!(st.vc1.pcm_list, None, "the choice closes the list");
        assert_eq!(actions.len(), 1, "one DT1");
    }

    /// With two PCM partials, the list opened from partial 2's name sets partial 2's wave and leaves partial 1's.
    #[test]
    fn the_second_partials_name_sets_the_second_partials_wave() {
        let mut s = Screen::new();
        let mut st = sample_state(Model::Vc1, |_| 5);
        st.catalog = Some(sample_waves());
        st.vc1.page = super::super::WG_PAGE;
        let mut actions = Vec::new();
        let screen = Rect::from_min_size(Pos2::ZERO, crate::native_ui::CANVAS);
        let (_, body, _) = crate::native_ui::card::frame(screen);
        let name = super::super::half(body, 1).min + Vec2::new(PCM_NAME_X + 20.0, super::super::HALF_HEADER + 64.0);
        let mut frame = |events: Vec<Event>, st: &mut CardUiState| {
            s.frame(events, Modifiers::NONE, |ui| super::super::draw(ui, screen, st, &mut actions, false));
        };
        frame(vec![], &mut st);
        frame(click(name, Modifiers::NONE), &mut st);
        assert_eq!(st.vc1.partial, 1, "the list is partial 2's");
        st.vc1.pcm_list = Some("wavex101".into());
        frame(vec![], &mut st);
        frame(click(Pos2::new(body.left() + 120.0, 230.0), Modifiers::NONE), &mut st);
        frame(vec![], &mut st);
        assert_eq!(st.value(&p::P_PCM.at(p::partial_base(0, 1))), 100);
        assert_eq!(st.value(&p::P_PCM.at(p::partial_base(0, 0))), 5, "partial 1 keeps its wave");
        assert_eq!(actions.len(), 1, "one DT1");
    }

    /// A double-click on the number opens no field to type in and sends nothing.
    #[test]
    fn a_double_click_on_the_pcm_number_types_nothing() {
        let mut s = Screen::new();
        let mut st = sample_state(Model::Vc1, |_| 50);
        let mut actions = Vec::new();
        for events in [vec![], click(numeral_point(), Modifiers::NONE), click(numeral_point(), Modifiers::NONE), vec![text("1")], vec![enter()]] {
            s.frame(events, Modifiers::NONE, |ui| pcm_hero(ui, content(), &mut st, &mut actions, PCM_BASE));
        }
        assert!(actions.is_empty());
    }

    /// The base of the partial the PCM test edits.
    const PCM_BASE: usize = 0;

    /// Alt-click on the PCM wave returns it to the reference byte the card loaded with, not to 0.
    #[test]
    fn alt_click_returns_the_pcm_wave_to_the_loaded_byte() {
        let mut s = Screen::new();
        let mut st = sample_state(Model::Vc1, |_| 40);
        let mut actions = Vec::new();
        let param = p::P_PCM.at(PCM_BASE);
        st.set(&mut actions, param.offset, 90);
        actions.clear();
        s.frame(vec![], Modifiers::NONE, |ui| pcm_hero(ui, content(), &mut st, &mut actions, PCM_BASE));
        s.frame(click(numeral_point(), Modifiers::ALT), Modifiers::ALT, |ui| pcm_hero(ui, content(), &mut st, &mut actions, PCM_BASE));
        assert_eq!(st.value(&param), 40);
        assert!(!actions.is_empty(), "the reset is sent to the card");
    }

    /// Each PARTIAL switch flips exactly its own bit of the selected tone's mute byte and sends one `DT1`;
    /// the other tone's byte is left alone. Checked for both tones and both partials.
    #[test]
    fn partial_switches_flip_their_own_bit_of_the_selected_tone() {
        let rects = [0, 1].map(|k| super::super::switch_rect(content(), k));
        for tone in 0..2_usize {
            for k in 0..2_usize {
                let mut s = Screen::new();
                let mut st = sample_state(Model::Vc1, |_| 0);
                let mut actions = Vec::new();
                st.set(&mut actions, p::common_base(0) + 0x2E, 0b01);
                st.set(&mut actions, p::common_base(1) + 0x2E, 0b10);
                actions.clear();
                st.vc1.tone = tone;
                let (mine, other) = (p::common_base(tone) + 0x2E, p::common_base(1 - tone) + 0x2E);
                let (before, other_before) = (st.get(mine), st.get(other));
                let frame = |s: &mut Screen, st: &mut CardUiState, actions: &mut Vec<NativeAction>, events: Vec<Event>| {
                    s.frame(events, Modifiers::NONE, |ui| draw(ui, content(), st, actions));
                };
                frame(&mut s, &mut st, &mut actions, vec![]); // lays the switches out
                frame(&mut s, &mut st, &mut actions, click(rects[k].center(), Modifiers::NONE));
                assert_eq!(st.get(mine), before ^ (1 << k), "tone {tone}, partial {k}: exactly its bit flips");
                assert_eq!(st.get(other), other_before, "tone {tone}, partial {k}: the other tone is untouched");
                assert_eq!(actions.len(), 1, "tone {tone}, partial {k}: one DT1 per click");
                assert_eq!(super::super::page_home::partial_sounds(&st, tone, k), (before ^ (1 << k)) & (1 << k) != 0);
            }
        }
    }

    /// A 60-point drag up on the PCM wave moves it 10 waves (one wave per 6 points): 20 to 30.
    #[test]
    fn a_60_point_drag_up_moves_the_pcm_wave_ten_waves() {
        let mut s = Screen::new();
        let mut st = sample_state(Model::Vc1, |_| 20);
        let mut actions = Vec::new();
        let param = p::P_PCM.at(PCM_BASE);
        let draw = |s: &mut Screen, st: &mut CardUiState, actions: &mut Vec<NativeAction>, events: Vec<Event>| {
            s.frame(events, Modifiers::NONE, |ui| pcm_hero(ui, content(), st, actions, PCM_BASE));
        };
        draw(&mut s, &mut st, &mut actions, vec![]); // lays the wave out
        let centre = numeral_point();
        let press = Event::PointerButton { pos: centre, button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE };
        draw(&mut s, &mut st, &mut actions, vec![Event::PointerMoved(centre), press]);
        for step in 1..=6 {
            draw(&mut s, &mut st, &mut actions, vec![Event::PointerMoved(Pos2::new(centre.x, centre.y - 10.0 * step as f32))]);
        }
        let end = Pos2::new(centre.x, centre.y - 60.0);
        draw(&mut s, &mut st, &mut actions, vec![Event::PointerButton { pos: end, button: PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE }]);
        assert_eq!(st.value(&param), 30, "60 points up is 10 waves from 20");
    }
}
