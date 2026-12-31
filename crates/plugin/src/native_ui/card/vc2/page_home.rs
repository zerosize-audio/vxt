//! HOME page: the program number in big numerals between chevrons, the patch name and the algorithm
//! beside it, the signal path as hairline nodes (each one opens its page) and eight value rings.

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "program and tone arithmetic on 0..=63 values and small screen coordinates"
)]

use nih_plug_egui::egui::{self, Align2, Pos2, Rect, Sense, Stroke, Vec2};

use super::params;
use crate::native_ui::card::{caption_at, random_row, CardUiState};
use crate::native_ui::typed;
use crate::native_ui::kit::{self, RingSize};
use crate::native_ui::theme::{self, font_mono, font_ui_bold};
use crate::native_ui::NativeAction;

/// Radius of a signal-path node.
const NODE_R: f32 = 28.0;

/// Where a signal-path node leads: a page and, for CARRIER, the oscillator selection.
#[derive(Clone, Copy)]
struct Hop {
    page: usize,
    carrier: Option<usize>,
}

/// One signal-path node: a hairline circle at `c`, ink when its module is on, with its name and
/// its setting placed by the caller. Returns `true` when clicked.
#[allow(clippy::too_many_arguments, reason = "a node is its place, its two captions and its state")]
fn node(
    ui: &mut egui::Ui,
    id: &str,
    c: Pos2,
    on: bool,
    name: (&str, Pos2, Align2),
    setting: (&str, Pos2, Align2),
    hit: Rect,
) -> bool {
    let resp = ui.interact(hit, ui.scope_id().with(("vc2_home_node", id)), Sense::click());
    let hot = resp.hovered();
    let painter = ui.painter().clone();
    let line = if on { theme::INK } else { theme::HAIRLINE_HI };
    painter.circle_stroke(c, NODE_R, Stroke::new(1.0_f32, if hot { theme::INK_SEC } else { line }));
    if on {
        painter.circle_filled(c, 2.2, theme::INK);
    }
    let name_color = if on || hot { theme::INK } else { theme::INK_SEC };
    let _ = caption_at(&painter, name.1, name.2, name.0, name_color);
    let setting_color = if on { theme::INK_SEC } else { theme::INK_MUTED };
    painter.text(setting.1, setting.2, setting.0, font_mono(&painter, 13.0), setting_color);
    resp.clicked()
}

/// The program `delta` steps from `p`, wrapping inside the card's 64 stored patches (0..=63).
#[must_use]
fn wrap_program(p: u8, delta: i32) -> u8 {
    (i32::from(p) + delta).rem_euclid(64) as u8
}

/// Step the program (0..=63) by `delta`, wrapping, and send the program change.
fn step_program(st: &mut CardUiState, actions: &mut Vec<NativeAction>, delta: i32) {
    let p = wrap_program(st.vc2.program, delta);
    set_program(st, actions, p);
}

/// Select program `p` (0..=63) with a program change.
fn set_program(st: &mut CardUiState, actions: &mut Vec<NativeAction>, p: u8) {
    if st.program_change(actions, None, p) {
        st.vc2.program = p;
    }
}

/// Draw the HOME page inside `rect` (the content area between the status and navigation lines).
#[allow(clippy::too_many_lines, reason = "one screen: program, name, signal path and the eight rings in order")]
pub(super) fn draw(ui: &mut egui::Ui, rect: Rect, st: &mut CardUiState, actions: &mut Vec<NativeAction>) {
    let painter = ui.painter().clone();
    let (left, top) = (rect.left(), rect.top());

    // 1. The program number, huge, between chevrons. The chevrons and the wheel step it.
    let num_cy = top + 112.0;
    let num_text = format!("{:03}", st.vc2.program + 1);
    let num_font = font_mono(&painter, 160.0);
    let num_x = left + 88.0;
    let num_at = kit::text_rect(&painter, Pos2::new(num_x, num_cy), Align2::LEFT_CENTER, &num_text, num_font.clone());
    let num_w = num_at.width();
    let num_hit = Rect::from_min_max(Pos2::new(num_x, num_cy - 80.0), Pos2::new(num_x + num_w, num_cy + 80.0));
    let prev_c = Pos2::new(left + 24.0, num_cy);
    let next_c = Pos2::new(num_x + num_w + 40.0, num_cy);
    for (c, dir, delta, id) in [(prev_c, -1_i8, -1_i32, "home_prev"), (next_c, 1_i8, 1_i32, "home_next")] {
        let hit = Rect::from_center_size(c, Vec2::new(48.0, 80.0));
        let resp = ui.interact(hit, ui.scope_id().with(id), Sense::click());
        let col = if resp.hovered() { theme::INK } else { theme::INK_SEC };
        kit::draw_chevron(&painter, c, dir, col);
        if resp.clicked() {
            step_program(st, actions, delta);
        }
    }
    // The number types in by double-click, as drawn (`001` to `064`); Enter sends that program.
    let num_resp = ui.interact(num_hit, ui.scope_id().with("home_num"), Sense::click());
    let read = |t: &str| typed::read(t, 1, 64, &|v: i32| format!("{v:03}"));
    let entry = typed::name_entry(ui, &num_resp, num_at, &num_text, &read, false);
    if let Some(v) = entry.value {
        set_program(st, actions, (v - 1) as u8);
    }
    if !entry.editing {
        painter.text(Pos2::new(num_x, num_cy), Align2::LEFT_CENTER, &num_text, num_font, theme::INK);
    }
    if num_resp.hovered() && !entry.editing {
        let s = super::scroll_step(ui);
        if s != 0 {
            step_program(st, actions, s);
        }
    }

    // 2. The name and the algorithm, beside the number.
    let name_x = left + 448.0;
    let avail = rect.right() - name_x;
    let mut title = if st.has_state {
        let n = params::name(st);
        if n.is_empty() { "UNNAMED".to_owned() } else { n }
    } else {
        "NO CARD DATA".to_owned()
    };
    let width_at = |t: &str, s: f32| kit::text_width(&painter, &font_ui_bold(&painter, s), t);
    let mut size = 56.0;
    if width_at(&title, size) > avail {
        size = (56.0 * avail / width_at(&title, 56.0)).clamp(36.0, 56.0);
    }
    if width_at(&title, size) > avail {
        while !title.is_empty() && width_at(&format!("{title}…"), size) > avail {
            title.pop();
        }
        title.push('…');
    }
    painter.text(Pos2::new(name_x, top + 72.0), Align2::LEFT_CENTER, &title, font_ui_bold(&painter, size), theme::INK);
    let algo = format!("ALGORITHM {:02}", st.value(&params::ALGORITHM) + 1);
    let _ = caption_at(&painter, Pos2::new(name_x, top + 136.0), Align2::LEFT_CENTER, &algo, theme::INK_SEC);
    random_row(ui, "vc2_home", name_x, rect.right(), top + 192.0, st);

    // 3. The signal path: carriers (OSC 1, OSC 2, GROWL) feed the vocoder, the modulator (MIC)
    // feeds it too, and the output runs through MFX, CHORUS and REVERB.
    let y_c = top + 400.0;
    let x_car = left + 48.0;
    let x_voc = left + 400.0;
    let xs_fx = [left + 620.0, left + 840.0, left + 1060.0];
    let car_y = [y_c - 128.0, y_c, y_c + 128.0];
    let osc2_on = params::OSC2.switch.is_some_and(|p| st.value(&p) != 0);
    let growl_on = st.value(&params::GROWL_SW) != 0;
    let voc_c = Pos2::new(x_voc, y_c);
    let mic_c = Pos2::new(x_voc, y_c + 168.0);

    // The links first, so the circles sit over them.
    for (i, cy) in car_y.iter().enumerate() {
        let on = [true, osc2_on, growl_on][i];
        let col = if on { theme::INK_SEC } else { theme::HAIRLINE_HI };
        painter.line_segment([Pos2::new(x_car + NODE_R, *cy), Pos2::new(x_voc - NODE_R, y_c)], Stroke::new(1.0_f32, col));
    }
    painter.line_segment([Pos2::new(x_voc, y_c + NODE_R), Pos2::new(x_voc, mic_c.y - NODE_R)], Stroke::new(1.0_f32, theme::HAIRLINE_HI));
    let chain: Vec<Pos2> = std::iter::once(voc_c).chain(xs_fx.iter().map(|&x| Pos2::new(x, y_c))).collect();
    for pair in chain.windows(2) {
        painter.line_segment([Pos2::new(pair[0].x + NODE_R, y_c), Pos2::new(pair[1].x - NODE_R, y_c)], Stroke::new(1.0_f32, theme::HAIRLINE_HI));
    }

    let mut hop: Option<Hop> = None;
    let carriers = [("OSC 1", true), ("OSC 2", osc2_on), ("GROWL", growl_on)];
    for (i, &(label, on)) in carriers.iter().enumerate() {
        let c = Pos2::new(x_car, car_y[i]);
        let setting = match i {
            0 | 1 => {
                let p = if i == 0 { params::OSC1.style } else { params::OSC2.style };
                params::FORMANT_STYLES.get(usize::from(st.value(&p))).copied().unwrap_or("").to_owned()
            }
            _ => format!("INT {}", st.value(&params::GROWL_INTENSITY)),
        };
        let hit = Rect::from_min_max(Pos2::new(c.x - 60.0, c.y - 60.0), Pos2::new(c.x + 68.0, c.y + 60.0));
        let clicked = node(
            ui,
            label,
            c,
            on,
            (label, Pos2::new(c.x, c.y - 44.0), Align2::CENTER_CENTER),
            (&setting, Pos2::new(c.x, c.y + 48.0), Align2::CENTER_CENTER),
            hit,
        );
        if clicked {
            hop = Some(Hop { page: 2, carrier: Some(i) });
        }
    }

    let voc_name = params::FORMANT_TYPES.get(usize::from(st.value(&params::VOC_FORMANT_TYPE))).copied().unwrap_or("");
    let voc_hit = Rect::from_center_size(voc_c, Vec2::new(120.0, 120.0));
    if node(
        ui,
        "vocoder",
        voc_c,
        true,
        ("VOCODER", Pos2::new(voc_c.x, voc_c.y - 44.0), Align2::CENTER_CENTER),
        (voc_name, Pos2::new(voc_c.x, voc_c.y + 48.0), Align2::CENTER_CENTER),
        voc_hit,
    ) {
        hop = Some(Hop { page: 4, carrier: None });
    }

    let mic_mode = params::MOD_KEY_MODE.show.text(i32::from(st.value(&params::MOD_KEY_MODE)));
    let mic_hit = Rect::from_min_max(Pos2::new(mic_c.x - 32.0, mic_c.y - 32.0), Pos2::new(mic_c.x + 180.0, mic_c.y + 40.0));
    if node(
        ui,
        "mic",
        mic_c,
        true,
        ("MIC", Pos2::new(mic_c.x + NODE_R + 16.0, mic_c.y - 12.0), Align2::LEFT_CENTER),
        (&mic_mode, Pos2::new(mic_c.x + NODE_R + 16.0, mic_c.y + 14.0), Align2::LEFT_CENTER),
        mic_hit,
    ) {
        hop = Some(Hop { page: 3, carrier: None });
    }

    let fx = [
        ("MFX", params::MFX_SW, params::MFX_TYPE),
        ("CHORUS", params::CHO_SW, params::CHO_TYPE),
        ("REVERB", params::REV_SW, params::REV_TYPE),
    ];
    for (i, &x) in xs_fx.iter().enumerate() {
        let (label, sw, ty) = fx[i];
        let on = st.value(&sw) != 0;
        let c = Pos2::new(x, y_c);
        let setting = format!("TYPE {}", st.value(&ty) + 1);
        let hit = Rect::from_center_size(c, Vec2::new(128.0, 120.0));
        if node(
            ui,
            label,
            c,
            on,
            (label, Pos2::new(c.x, c.y - 44.0), Align2::CENTER_CENTER),
            (&setting, Pos2::new(c.x, c.y + 48.0), Align2::CENTER_CENTER),
            hit,
        ) {
            hop = Some(Hop { page: 6, carrier: None });
        }
    }

    if let Some(h) = hop {
        st.vc2.page = h.page;
        if let Some(c) = h.carrier {
            st.vc2.carrier = c;
        }
    }

    // 4. Eight value rings along the bottom.
    let items = [
        ("FORMANT 1", params::OSC1.formant),
        ("FORMANT 2", params::OSC2.formant),
        ("VOCODER", params::VOC_LEVEL),
        ("NATURAL", params::VOC_NATURAL),
        ("ATTACK", params::VOC_ATTACK),
        ("RELEASE", params::VOC_RELEASE),
        ("MFX", params::MFX_LEVEL),
        ("REVERB", params::REV_LEVEL),
    ];
    let ring_y = rect.bottom() - RingSize::Large.slot_height() - 24.0;
    super::ring_grid(ui, "home_ring", Pos2::new(left, ring_y), rect.width(), 8, RingSize::Large, st, actions, &items);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_ui::card::sample_state;
    use crate::native_ui::typed;
    use crate::native_ui::typed::harness::{Screen, click, enter, text};
    use nih_plug_egui::egui::Modifiers;
    use vxt_engine::card_sysex::Model;

    /// One frame of HOME on `s` in the 1200 × 780 content area; returns the frame's root id.
    fn home_frame(s: &mut Screen, st: &mut CardUiState, actions: &mut Vec<NativeAction>, events: Vec<nih_plug_egui::egui::Event>) -> egui::Id {
        let rect = Rect::from_min_size(Pos2::new(40.0, 100.0), Vec2::new(1200.0, 780.0));
        let mut root = None;
        s.frame(events, Modifiers::NONE, |ui| {
            root = Some(ui.scope_id());
            draw(ui, rect, st, actions);
        });
        root.expect("HOME was drawn")
    }

    /// Typing `005` on the big program number and Enter selects program 4 (the number is shown from 1).
    #[test]
    fn typing_the_program_number_selects_that_program() {
        let mut s = Screen::new();
        let mut st = sample_state(Model::Vc2, |_| 0);
        let mut actions = Vec::new();
        let root = home_frame(&mut s, &mut st, &mut actions, vec![]);
        let number = root.with("home_num");
        let at = s.ctx.read_response(number).expect("the number is laid out").rect.center();
        home_frame(&mut s, &mut st, &mut actions, click(at, Modifiers::NONE));
        home_frame(&mut s, &mut st, &mut actions, click(at, Modifiers::NONE));
        assert!(actions.is_empty(), "the double-click sends nothing: {actions:?}");
        assert!(typed::is_open(&s.ctx, number.with("typed")), "the double-click opens the field on the number");
        home_frame(&mut s, &mut st, &mut actions, vec![text("005")]);
        home_frame(&mut s, &mut st, &mut actions, vec![enter()]);
        assert_eq!(st.vc2.program, 4, "program 005 is index 4");
        assert!(!actions.is_empty(), "the program change is sent");
    }
    /// One wheel line up at `at`, after the pointer has moved there so the number is hovered.
    fn wheel_up_at(at: Pos2) -> Vec<nih_plug_egui::egui::Event> {
        vec![
            nih_plug_egui::egui::Event::PointerMoved(at),
            nih_plug_egui::egui::Event::MouseWheel { unit: nih_plug_egui::egui::MouseWheelUnit::Line, delta: Vec2::new(0.0, 1.0), modifiers: Modifiers::NONE, phase: nih_plug_egui::egui::TouchPhase::Move, source: nih_plug_egui::egui::MouseWheelSource::Unknown },
        ]
    }

    /// The wheel steps the program while the number is closed, and not while its typing field is open.
    #[test]
    fn wheel_does_not_step_the_program_while_typing() {
        let mut s = Screen::new();
        let mut st = sample_state(Model::Vc2, |_| 0);
        let mut actions = Vec::new();
        let root = home_frame(&mut s, &mut st, &mut actions, vec![]);
        let number = root.with("home_num");
        let at = s.ctx.read_response(number).expect("the number is laid out").rect.center();
        // Below the typing field (30 px high) but inside the number's hit area (80 px): the wheel still reaches the number.
        let below = Pos2::new(at.x, at.y + 20.0);
        home_frame(&mut s, &mut st, &mut actions, vec![nih_plug_egui::egui::Event::PointerMoved(below)]);

        home_frame(&mut s, &mut st, &mut actions, click(at, Modifiers::NONE));
        home_frame(&mut s, &mut st, &mut actions, click(at, Modifiers::NONE));
        assert!(typed::is_open(&s.ctx, number.with("typed")), "the double-click opens the field on the number");
        let program = st.vc2.program;
        actions.clear();
        home_frame(&mut s, &mut st, &mut actions, wheel_up_at(below));
        assert_eq!(st.vc2.program, program, "the wheel does not step the program while the field is open");
        assert!(actions.is_empty(), "no program change is sent while typing: {actions:?}");

        home_frame(&mut s, &mut st, &mut actions, vec![enter()]);
        assert!(!typed::is_open(&s.ctx, number.with("typed")), "Enter closes the field");
        // Let the typing-time wheel delta drain with the pointer away from the number.
        for _ in 0..60 {
            home_frame(&mut s, &mut st, &mut actions, vec![nih_plug_egui::egui::Event::PointerMoved(Pos2::ZERO)]);
        }
        let program = st.vc2.program;
        actions.clear();
        home_frame(&mut s, &mut st, &mut actions, vec![nih_plug_egui::egui::Event::PointerMoved(below)]);
        home_frame(&mut s, &mut st, &mut actions, wheel_up_at(below));
        assert_eq!(st.vc2.program, program + 1, "with the field closed, the same wheel step moves the program");
        assert!(!actions.is_empty(), "the program change is sent");
    }

    /// The program wraps inside the card's 64 stored patches, both ways: 63 to 0 and 0 to 63.
    #[test]
    fn the_program_wraps_inside_the_64_stored_patches() {
        assert_eq!(wrap_program(63, 1), 0);
        assert_eq!(wrap_program(0, -1), 63);
        assert_eq!(wrap_program(10, 64), 10);
    }

    /// Stepping past the last patch loads patch 0 with a Program Change 0 on channel 1.
    #[test]
    fn a_step_past_the_last_patch_sends_program_zero() {
        let mut st = sample_state(Model::Vc2, |_| 0);
        st.vc2.program = 63;
        let mut actions = Vec::new();
        step_program(&mut st, &mut actions, 1);
        assert_eq!(st.vc2.program, 0);
        assert_eq!(actions.len(), 1);
        let NativeAction::MidiRaw(bytes) = &actions[0] else { panic!("not MIDI") };
        assert_eq!(bytes, &vec![0xC0, 0x00]);
    }
}
