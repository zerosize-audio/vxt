//! FX page: MFX, CHORUS and REVERB as three columns. Each shows its type as a big number between
//! chevrons (the chevrons and the wheel step it), its on/off switch, the level as a large ring and
//! the sends as small rings. The per-type parameters stay on the firmware LCD for now.

use nih_plug_egui::egui::{self, Align2, Pos2, Rect, Stroke, Vec2};

use super::params;
use crate::native_ui::card::{self, CardUiState, Param};
use crate::native_ui::kit::{self, RingSize};
use crate::native_ui::typed;
use crate::native_ui::theme::{self, font_mono};
use crate::native_ui::NativeAction;

/// One effect column: its name, switch, type, level and sends.
struct Column {
    name: &'static str,
    switch: Param,
    kind: Param,
    level: Param,
    sends: &'static [(&'static str, Param)],
}

const COLUMNS: [Column; 3] = [
    Column {
        name: "MFX",
        switch: params::MFX_SW,
        kind: params::MFX_TYPE,
        level: params::MFX_LEVEL,
        sends: &[("CHORUS SEND", params::MFX_CHO_SEND), ("REVERB SEND", params::MFX_REV_SEND)],
    },
    Column {
        name: "CHORUS",
        switch: params::CHO_SW,
        kind: params::CHO_TYPE,
        level: params::CHO_LEVEL,
        sends: &[("REVERB SEND", params::CHO_REV_SEND)],
    },
    Column {
        name: "REVERB",
        switch: params::REV_SW,
        kind: params::REV_TYPE,
        level: params::REV_LEVEL,
        sends: &[],
    },
];

/// Draw the FX page inside `rect`.
pub(super) fn draw(ui: &mut egui::Ui, rect: Rect, st: &mut CardUiState, actions: &mut Vec<NativeAction>) {
    let painter = ui.painter().clone();
    let (left, top) = (rect.left(), rect.top());
    let col_w = rect.width() / COLUMNS.len() as f32;

    for (i, col) in COLUMNS.iter().enumerate() {
        let x0 = left + col_w * i as f32;
        if i > 0 {
            painter.line_segment([Pos2::new(x0, top), Pos2::new(x0, rect.bottom())], Stroke::new(1.0_f32, theme::HAIRLINE));
        }
        let inner_x = x0 + 32.0;
        let inner_w = col_w - 64.0;

        let _ = zerosize_ui::paint_tracked(&painter, Pos2::new(inner_x, top + 16.0), Align2::LEFT_CENTER, col.name, zerosize_ui::Type::READOUT, theme::INK);
        let _ = card::caption_at(&painter, Pos2::new(inner_x, top + 104.0), Align2::LEFT_CENTER, "TYPE", theme::INK_SEC);
        type_stepper(ui, col.name, Pos2::new(inner_x, top + 208.0), st, actions, &col.kind);

        let sw = Rect::from_min_size(Pos2::new(inner_x, top + 292.0), Vec2::new(128.0, zerosize_ui::metrics::BUTTON_H));
        card::switch(ui, &format!("fx_sw_{i}"), sw, "ON", st, actions, &col.switch);

        let level = [("LEVEL", col.level)];
        super::ring_grid(ui, &format!("fx_level_{i}"), Pos2::new(inner_x, top + 384.0), inner_w, 1, RingSize::Large, st, actions, &level);
        if !col.sends.is_empty() {
            super::ring_grid(
                ui,
                &format!("fx_sends_{i}"),
                Pos2::new(inner_x, top + 600.0),
                inner_w,
                col.sends.len(),
                RingSize::Small,
                st,
                actions,
                col.sends,
            );
        }
    }
}

/// A type number between two chevrons: a click on either steps it, and so does the wheel over it.
fn type_stepper(ui: &mut egui::Ui, id: &str, pos: Pos2, st: &mut CardUiState, actions: &mut Vec<NativeAction>, p: &Param) {
    let painter = ui.painter().clone();
    let font = font_mono(&painter, 80.0);
    let text = p.show.text(i32::from(st.value(p)));
    let at = kit::text_rect(&painter, Pos2::new(pos.x + 44.0, pos.y), Align2::LEFT_CENTER, &text, font.clone());
    let w = at.width();
    let num_x = pos.x + 44.0;
    let dec = Rect::from_center_size(Pos2::new(pos.x + 16.0, pos.y), Vec2::new(40.0, 72.0));
    let inc = Rect::from_center_size(Pos2::new(num_x + w + 28.0, pos.y), Vec2::new(40.0, 72.0));
    let num_hit = Rect::from_min_max(Pos2::new(num_x - 8.0, pos.y - 48.0), Pos2::new(num_x + w + 8.0, pos.y + 48.0));

    let dec_resp = ui.interact(dec, ui.scope_id().with(("vc2_fx_dec", id)), egui::Sense::click());
    let inc_resp = ui.interact(inc, ui.scope_id().with(("vc2_fx_inc", id)), egui::Sense::click());
    let num_resp = ui.interact(num_hit, ui.scope_id().with(("vc2_fx_num", id)), egui::Sense::click());

    let col = |hot: bool| if hot { theme::INK } else { theme::INK_SEC };
    kit::draw_chevron(&painter, dec.center(), -1, col(dec_resp.hovered()));
    kit::draw_chevron(&painter, inc.center(), 1, col(inc_resp.hovered()));
    // The type number types in by double-click as shown; Alt-click returns it to the card's reference.
    let read = |t: &str| typed::read(t, i32::from(p.min), i32::from(p.max), &|raw: i32| p.show.text(raw));
    let entry = typed::name_entry(ui, &num_resp, at, &text, &read, false);
    if let Some(v) = entry.value {
        st.set(actions, p.offset, v.clamp(i32::from(p.min), i32::from(p.max)) as u8);
    } else if typed::alt_clicked(ui, &num_resp)
        && let Some(reference) = st.reference_value(p).filter(|&r| r != st.value(p))
    {
        st.set(actions, p.offset, reference);
    }
    if !entry.editing {
        painter.text(Pos2::new(num_x, pos.y), Align2::LEFT_CENTER, &text, font, theme::INK);
    }

    if dec_resp.clicked() {
        super::step_param(st, actions, p, -1);
    } else if inc_resp.clicked() {
        super::step_param(st, actions, p, 1);
    } else if !entry.editing && (num_resp.hovered() || dec_resp.hovered() || inc_resp.hovered()) {
        let s = super::scroll_step(ui);
        if s != 0 {
            super::step_param(st, actions, p, s);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_ui::card::sample_state;
    use crate::native_ui::typed::harness::{Screen, click};
    use nih_plug_egui::egui::{Modifiers, Pos2};
    use vxt_engine::card_sysex::Model;

    /// One frame of the type stepper `MFX_TYPE` at `pos`; returns the frame's root id.
    fn stepper_frame(s: &mut Screen, st: &mut CardUiState, actions: &mut Vec<NativeAction>, events: Vec<nih_plug_egui::egui::Event>, modifiers: Modifiers) -> egui::Id {
        let mut root = None;
        s.frame(events, modifiers, |ui| {
            root = Some(ui.scope_id());
            type_stepper(ui, "mfx", Pos2::new(100.0, 100.0), st, actions, &params::MFX_TYPE);
        });
        root.expect("the stepper was drawn")
    }

    /// One wheel line up at `at`, after the pointer has moved there so the number is hovered.
    fn wheel_up_at(at: Pos2) -> Vec<nih_plug_egui::egui::Event> {
        vec![
            nih_plug_egui::egui::Event::PointerMoved(at),
            nih_plug_egui::egui::Event::MouseWheel { unit: nih_plug_egui::egui::MouseWheelUnit::Line, delta: nih_plug_egui::egui::Vec2::new(0.0, 1.0), modifiers: Modifiers::NONE, phase: nih_plug_egui::egui::TouchPhase::Move, source: nih_plug_egui::egui::MouseWheelSource::Unknown },
        ]
    }

    /// The wheel steps the FX type while the number is closed, and not while its typing field is open.
    #[test]
    fn wheel_does_not_step_the_fx_type_while_typing() {
        let mut s = Screen::new();
        let mut st = sample_state(Model::Vc2, |_| 5);
        let mut actions = Vec::new();
        let p = params::MFX_TYPE;
        let root = stepper_frame(&mut s, &mut st, &mut actions, vec![], Modifiers::NONE);
        let number = root.with(("vc2_fx_num", "mfx"));
        let at = s.ctx.read_response(number).expect("laid out").rect.center();
        // Below the typing field (60 px high) but inside the number's hit area (96 px): the wheel still reaches the number.
        let below = Pos2::new(at.x, at.y + 40.0);
        stepper_frame(&mut s, &mut st, &mut actions, vec![nih_plug_egui::egui::Event::PointerMoved(below)], Modifiers::NONE);

        stepper_frame(&mut s, &mut st, &mut actions, click(at, Modifiers::NONE), Modifiers::NONE);
        stepper_frame(&mut s, &mut st, &mut actions, click(at, Modifiers::NONE), Modifiers::NONE);
        assert!(crate::native_ui::typed::is_open(&s.ctx, number.with("typed")), "the double-click opens the field on the number");
        let value = st.value(&p);
        actions.clear();
        stepper_frame(&mut s, &mut st, &mut actions, wheel_up_at(below), Modifiers::NONE);
        assert_eq!(st.value(&p), value, "the wheel does not step the FX type while the field is open");
        assert!(actions.is_empty(), "no parameter change is sent while typing: {actions:?}");

        stepper_frame(&mut s, &mut st, &mut actions, vec![crate::native_ui::typed::harness::enter()], Modifiers::NONE);
        assert!(!crate::native_ui::typed::is_open(&s.ctx, number.with("typed")), "Enter closes the field");
        // Let the typing-time wheel delta drain with the pointer away from the number.
        for _ in 0..60 {
            stepper_frame(&mut s, &mut st, &mut actions, vec![nih_plug_egui::egui::Event::PointerMoved(Pos2::ZERO)], Modifiers::NONE);
        }
        let value = st.value(&p);
        actions.clear();
        stepper_frame(&mut s, &mut st, &mut actions, vec![nih_plug_egui::egui::Event::PointerMoved(below)], Modifiers::NONE);
        stepper_frame(&mut s, &mut st, &mut actions, wheel_up_at(below), Modifiers::NONE);
        assert_eq!(st.value(&p), value + 1, "with the field closed, the same wheel step moves the FX type");
        assert!(!actions.is_empty(), "the parameter change is sent");
    }

    /// Alt-click on the FX type number returns it to the card's reference: the value the card loaded with.
    #[test]
    fn alt_click_on_the_fx_type_number_returns_it_to_the_card_reference() {
        let mut s = Screen::new();
        let mut st = sample_state(Model::Vc2, |_| 5);
        let mut actions = Vec::new();
        let p = params::MFX_TYPE;
        st.set(&mut actions, p.offset, 9);
        assert_eq!(st.value(&p), 9);
        let root = stepper_frame(&mut s, &mut st, &mut actions, vec![], Modifiers::NONE);
        let at = s.ctx.read_response(root.with(("vc2_fx_num", "mfx"))).expect("laid out").rect.center();
        stepper_frame(&mut s, &mut st, &mut actions, click(at, Modifiers::ALT), Modifiers::ALT);
        assert_eq!(st.value(&p), 5, "Alt-click returns the type to the card's reference");
    }
}
