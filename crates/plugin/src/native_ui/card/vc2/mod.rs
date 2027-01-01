//! The VC-2 (Vocal Designer) card's native HD editor.
//!
//! The status line holds ALGO, MONO / POLY and BPM; the six navigation words open the pages. Every
//! page reads and writes through the parameter table in [`params`], so a page is layout only.

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    reason = "7-bit parameter bytes, tempo tenths and small screen coordinates"
)]

mod page_carrier;
mod page_eq;
mod page_fx;
mod page_home;
mod page_mod;
mod page_vocoder;
pub(crate) mod params;

use nih_plug_egui::egui::{self, Align2, Pos2, Rect, Sense, Stroke, Vec2};
use zerosize_ui::Type;

use super::{ANALYZER_PAGE, BODY_MARGIN, CAPTION_GAP, CardUiState, Param, STATUS_GAP, XMOD_PAGE, caption_at};
use crate::native_ui::kit::{self, RingSize};
use crate::native_ui::page_analyzer;
use crate::native_ui::theme::{self, font_mono};
use crate::native_ui::{NativeAction, status_typing_key, tenths_text, typed};

/// The navigation words, in order: the page index is the position here.
const PAGES: [&str; 9] = ["HOME", "PATCHES", "CARRIER", "MOD", "VOCODER", "EQ / AMP", "FX", "XMOD", "ANALYZER"];

/// The editor's page and selections, kept while the editor is closed.
#[derive(Default)]
pub struct View {
    /// The page shown, an index into [`PAGES`].
    pub page: usize,
    /// The loaded program, 0..=63: the HOME chevrons and the PATCHES list step or pick it. The card
    /// answers Program Change 0..=63 only (64..=127 is ignored by the card).
    pub program: u8,
    /// The CARRIER page's selection: 0 OSC 1, 1 OSC 2, 2 GROWL.
    pub carrier: usize,
}

/// The display number of stored patch `p` (0..=63): `001`…`064`.
fn three_digits(p: u8) -> String {
    format!("{:03}", p + 1)
}

/// Draw the editor in `screen` (the 1280 × 960 canvas): status line, page and navigation line. While `setup` is
/// open the page is left out, and SETUP is the navigation line's active item.
pub fn draw(ui: &mut egui::Ui, screen: Rect, st: &mut CardUiState, actions: &mut Vec<NativeAction>, setup: bool) {
    let (status, content, nav) = super::frame(screen);
    draw_status(ui, status, st, actions);
    if !setup {
        match st.vc2.page {
            1 => {
                let program = st.vc2.program;
                if let Some(p) = super::patches_page(ui, "vc2_patches", content, st, three_digits, program, actions)
                    && st.program_change(actions, None, p)
                {
                    st.vc2.program = p;
                }
            }
            2 => page_carrier::draw(ui, content, st, actions),
            3 => page_mod::draw(ui, content, st, actions),
            4 => page_vocoder::draw(ui, content, st, actions),
            5 => page_eq::draw(ui, content, st, actions),
            6 => page_fx::draw(ui, content, st, actions),
            XMOD_PAGE => {}
            ANALYZER_PAGE => page_analyzer::draw(ui, content, &mut st.analyzer, &mut st.analyzer_page),
            _ => page_home::draw(ui, content, st, actions),
        }
    }
    if let Some(page) = crate::native_ui::nav_line_with_setup(ui, "vc2", nav, &PAGES, st.vc2.page, setup, actions) {
        st.vc2.page = page;
    }
}

/// Status line: `ALGO ‹ 01 ›`, the MONO / POLY segment and `BPM` (drag or scroll, double-click to
/// type), with the system keys at the right end.
fn draw_status(ui: &mut egui::Ui, rect: Rect, st: &mut CardUiState, actions: &mut Vec<NativeAction>) {
    let painter = ui.painter().clone();
    painter.line_segment([rect.left_bottom(), rect.right_bottom()], Stroke::new(1.0_f32, theme::HAIRLINE));
    let cy = rect.center().y;
    let mut x = rect.left() + BODY_MARGIN;

    let algo = i32::from(st.value(&params::ALGORITHM));
    let algo_txt = format!("{:02}", algo + 1);
    let algo_item = stepper_item(ui, rect, x, "vc2_algo", "ALGO", &algo_txt, true);
    let typed_algo = stepper_entry(ui, "vc2_algo", &algo_item, &algo_txt, (0, 11), &|v| format!("{:02}", v + 1));
    if algo_item.step != 0 {
        st.set(actions, params::ALGORITHM.offset, (algo + algo_item.step).rem_euclid(12) as u8);
    } else if let Some(a) = typed_algo {
        st.set(actions, params::ALGORITHM.offset, a as u8);
    }
    x = algo_item.end + STATUS_GAP;

    x += super::words(ui, "vc2_status_mono_poly", Pos2::new(x, cy), Type::SEGMENT, st, actions, &params::MONO_POLY) + STATUS_GAP;

    let bpm = params::tempo_x10(st);
    let cap = caption_at(&painter, Pos2::new(x, cy), Align2::LEFT_CENTER, "BPM", theme::INK_SEC);
    let txt = tenths_text(bpm);
    let val_x = x + cap + CAPTION_GAP;
    let val_w = zerosize_ui::tracked_width(&painter, Type::READOUT, &txt);
    let tempo_r = Rect::from_min_max(Pos2::new(x, rect.top()), Pos2::new(val_x + val_w + 4.0, rect.bottom()));
    let resp = ui.interact(tempo_r, ui.scope_id().with("vc2_status_tempo"), Sense::click_and_drag());
    let key = status_typing_key(ui, "vc2_status_tempo");
    if typed::alt_clicked(ui, &resp) {
        params::set_tempo(st, actions, 1200);
    } else if !typed::is_open(ui.ctx(), key) {
        if resp.dragged() {
            let d = resp.drag_delta();
            let step = ((d.x - d.y) * 2.0).round() as i32;
            if step != 0 {
                params::set_tempo(st, actions, bpm + step);
            }
        } else if resp.hovered() {
            let s = scroll_step(ui);
            if s != 0 {
                params::set_tempo(st, actions, bpm + 10 * s);
            }
        }
    }
    let value_r = Rect::from_min_size(Pos2::new(val_x, cy - 14.0), Vec2::new(val_w + 4.0, 28.0));
    let open = (resp.double_clicked() && !ui.input(|i| i.modifiers.alt)).then(|| txt.clone());
    if let Some(v) = typed::entry(ui, key, open, value_r, &|t: &str| typed::read(t, params::TEMPO_RANGE.0, params::TEMPO_RANGE.1, &tenths_text)) {
        params::set_tempo(st, actions, v);
    }
    let hot = resp.hovered() || resp.dragged();
    if !typed::is_open(ui.ctx(), key) {
        zerosize_ui::paint_tracked(&painter, Pos2::new(val_x, cy), Align2::LEFT_CENTER, &txt, Type::READOUT, if hot { theme::ACCENT } else { theme::INK });
    }

    super::system_keys(ui, rect, st, actions);
}

/// What a status-line stepper reports for one frame.
struct Stepper {
    /// `-1` or `1` when a chevron is clicked or the wheel steps it, otherwise `0`.
    step: i32,
    /// The x after the item.
    end: f32,
    /// The value's rect, where its typed field opens.
    value: Rect,
    /// Whether the value was double-clicked this frame (opens its typed field).
    double_clicked: bool,
}

/// A status-line stepper `CAPTION ‹ value ›` at `x`, the value in the kit's readout type. The chevrons
/// and the wheel step it, and nothing steps while its typed field is open.
fn stepper_item(ui: &mut egui::Ui, rect: Rect, x: f32, id: &str, caption: &str, value: &str, accent: bool) -> Stepper {
    let painter = ui.painter().clone();
    let cy = rect.center().y;
    let cap_w = caption_at(&painter, Pos2::new(x, cy), Align2::LEFT_CENTER, caption, theme::INK_SEC);
    let val_w = zerosize_ui::tracked_width(&painter, Type::READOUT, value);
    let dec_c = Pos2::new(x + cap_w + CAPTION_GAP + 8.0, cy);
    let val_x = dec_c.x + 16.0;
    let inc_c = Pos2::new(val_x + val_w + 16.0, cy);
    let dec = ui.interact(Rect::from_center_size(dec_c, Vec2::new(24.0, rect.height())), ui.scope_id().with((id, "dec")), Sense::click());
    let inc = ui.interact(Rect::from_center_size(inc_c, Vec2::new(24.0, rect.height())), ui.scope_id().with((id, "inc")), Sense::click());
    let value_r = Rect::from_min_size(Pos2::new(val_x, cy - 14.0), Vec2::new(val_w + 4.0, 28.0));
    let area = ui.interact(Rect::from_min_max(Pos2::new(dec_c.x - 12.0, rect.top()), Pos2::new(inc_c.x + 12.0, rect.bottom())), ui.scope_id().with((id, "area")), Sense::hover());
    let value_resp = ui.interact(value_r, ui.scope_id().with((id, "value")), Sense::click());
    let alt_clicked = typed::alt_clicked(ui, &value_resp);
    let double_clicked = value_resp.double_clicked() && !alt_clicked;
    let open = typed::is_open(ui.ctx(), status_typing_key(ui, id));

    kit::draw_chevron(&painter, dec_c, -1, if dec.hovered() { theme::INK } else { theme::INK_SEC });
    kit::draw_chevron(&painter, inc_c, 1, if inc.hovered() { theme::INK } else { theme::INK_SEC });
    if !open {
        zerosize_ui::paint_tracked(&painter, Pos2::new(val_x, cy), Align2::LEFT_CENTER, value, Type::READOUT, if accent { theme::ACCENT } else { theme::INK });
    }

    let mut step = 0;
    if !open && dec.clicked() {
        step = -1;
    } else if !open && inc.clicked() {
        step = 1;
    } else if !open && area.hovered() {
        let s = scroll_step(ui);
        if s != 0 {
            step = s;
        }
    }
    Stepper { step, end: inc_c.x + 12.0, value: value_r, double_clicked }
}

/// Runs the typed-value field of the stepper `id` over its value (`shown` as drawn). It opens on the
/// double-click frame, and returns the value Enter read.
fn stepper_entry(ui: &mut egui::Ui, id: &str, s: &Stepper, shown: &str, range: (i32, i32), label: &dyn Fn(i32) -> String) -> Option<i32> {
    let key = status_typing_key(ui, id);
    let open = s.double_clicked.then(|| shown.to_owned());
    let read = |t: &str| typed::read(t, range.0, range.1, label);
    typed::entry(ui, key, open, s.value, &read)
}

/// One step of the mouse wheel over the hovered control: `1`, `-1` or `0`. The wheel's delta is
/// consumed so that only one control reacts to it.
pub(super) fn scroll_step(ui: &egui::Ui) -> i32 {
    let s = crate::native_ui::kit::wheel(ui);
    if s.abs() <= 0.5 {
        0
    } else if s > 0.0 {
        1
    } else {
        -1
    }
}

/// Step `p` by `delta`, wrapping inside its range, and write it when it changed.
pub(super) fn step_param(st: &mut CardUiState, actions: &mut Vec<NativeAction>, p: &Param, delta: i32) {
    let (min, max) = (i32::from(p.min), i32::from(p.max));
    let v = i32::from(st.value(p));
    let next = min + (v - min + delta).rem_euclid(max - min + 1);
    if next != v {
        st.set(actions, p.offset, next as u8);
    }
}

/// A big word or number bound to `p` (its `Show` text), left-aligned on `pos`. A click steps it up
/// (wrapping) and the wheel steps it either way. Returns the rect it occupies.
pub(super) fn hero_word(ui: &mut egui::Ui, id: &str, pos: Pos2, size: f32, st: &mut CardUiState, actions: &mut Vec<NativeAction>, p: &Param) -> Rect {
    let font = font_mono(ui.painter(), size);
    let text = p.show.text(i32::from(st.value(p)));
    let w = kit::text_width(ui.painter(), &font, &text);
    let hit = Rect::from_min_max(Pos2::new(pos.x - 4.0, pos.y - size * 0.6), Pos2::new(pos.x + w + 4.0, pos.y + size * 0.6));
    let resp = ui.interact(hit, ui.scope_id().with(("vc2_hero", id)), Sense::click());
    let hot = resp.hovered();
    if resp.clicked() {
        step_param(st, actions, p, 1);
    } else if hot {
        let s = scroll_step(ui);
        if s != 0 {
            step_param(st, actions, p, s);
        }
    }
    ui.painter().text(pos, Align2::LEFT_CENTER, text, font, if hot { theme::INK_SEC } else { theme::INK });
    hit
}

/// Value rings in a grid of `cols` equal columns starting at `origin`, `width` wide in all. Each
/// item is a caption and the parameter it edits; the ring slots keep their rhythm even when the
/// row has fewer items than columns.
#[allow(clippy::too_many_arguments, reason = "a grid of rings needs its place, size, state and items")]
pub(super) fn ring_grid(
    ui: &mut egui::Ui,
    id: &str,
    origin: Pos2,
    width: f32,
    cols: usize,
    size: RingSize,
    st: &mut CardUiState,
    actions: &mut Vec<NativeAction>,
    items: &[(&str, Param)],
) {
    let w = width / cols as f32;
    for (i, (label, p)) in items.iter().enumerate() {
        let slot = Rect::from_min_size(Pos2::new(origin.x + w * i as f32, origin.y), Vec2::new(w, size.slot_height()));
        super::ring(ui, &format!("{id}_{i}"), slot, size, label, st, actions, p);
    }
}

#[cfg(test)]
mod tests {
    use nih_plug_egui::egui::{self, Pos2, Rect, Vec2};
    use vxt_engine::card_sysex::{self, Model};

    use super::*;
    use crate::native_ui::card::{draw, sample_names, sample_state};
    use crate::native_ui::tests::{Atlas, render_screen, write_png};

    const NAME: &[u8] = b"TestVoice 01";

    /// A complete image: the name at offset 1, tempo 120.0, levels near 100, signed parameters at
    /// their centre (64) and the choice parameters on words that read well.
    fn sample_card() -> CardUiState {
        sample_state(Model::Vc2, |offset| {
            let carrier = params::CARRIER;
            match offset {
                1..=12 => NAME[offset - 1],
                0x0D..=0x10 => [0, 4, 11, 0][offset - 0x0D],
                o if o == carrier + 0x15 => 2,
                o if o == carrier + 0x27 => 4,
                o if o == carrier + 0x32 => 13,
                o if o == carrier + 0x33 => 2,
                o if o == carrier + 0x35 => 19,
                o if o == params::VOCODER + 0x0C => 3,
                o if o == params::VOCODER + 0x06 => 40,
                o if o == params::VOCODER + 0x07 => 52,
                o if [carrier + 0x0D, carrier + 0x1D, params::MODULATOR + 0x06, params::VOCODER + 0x02, params::MFX_LEVEL.offset, params::CHO_LEVEL.offset, params::REV_LEVEL.offset]
                    .contains(&o) =>
                {
                    100
                }
                _ => 64,
            }
        })
    }

    fn screen() -> Rect {
        Rect::from_min_size(Pos2::ZERO, crate::native_ui::CANVAS)
    }

    /// Every page, and each CARRIER selection, draws at least one shape headlessly.
    #[test]
    fn every_page_and_carrier_selection_draws_shapes() {
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::skin::fonts());
        let mut st = sample_card();
        assert!(st.has_state, "the sample image is complete");
        for (page, carrier) in [(0, 0), (1, 0), (2, 0), (2, 1), (2, 2), (3, 0), (4, 0), (5, 0), (6, 0), (7, 0)] {
            st.vc2.page = page;
            st.vc2.carrier = carrier;
            let raw = egui::RawInput { screen_rect: Some(screen()), ..Default::default() };
            let mut out = ctx.run_ui(raw, |ui| {
                egui::CentralPanel::default().frame(egui::Frame::NONE).show(ui, |ui| {
                    let _ = draw(ui, screen(), &mut st, true, false);
                });
            });
            out.textures_delta.clear();
            assert!(!out.shapes.is_empty(), "page {page} carrier {carrier} produced no shapes");
        }
    }

    /// Writes `vc2_<page>.png` for every page and the three CARRIER selections into
    /// `$NATIVE_UI_OUT`.
    #[test]
    #[ignore = "writes PNG previews to $NATIVE_UI_OUT for visual inspection"]
    fn render_vc2_previews() {
        let Some(out) = std::env::var_os("NATIVE_UI_OUT") else {
            eprintln!("NATIVE_UI_OUT is not set: no VC-2 previews written");
            return;
        };
        let dir = std::path::PathBuf::from(out);
        std::fs::create_dir_all(&dir).expect("create preview directory");
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::skin::fonts());
        let mut st = sample_card();
        st.names = Some(sample_names(Model::Vc2));
        let mut atlas = Atlas::default();
        for (name, page, carrier) in [
            ("home", 0, 0),
            ("patches", 1, 0),
            ("carrier_osc1", 2, 0),
            ("carrier_osc2", 2, 1),
            ("carrier_growl", 2, 2),
            ("mod", 3, 0),
            ("vocoder", 4, 0),
            ("eq", 5, 0),
            ("fx", 6, 0),
        ] {
            st.vc2.page = page;
            st.vc2.carrier = carrier;
            let rgba = render_screen(&ctx, &mut atlas, &mut |ui, s| {
                let _ = draw(ui, s, &mut st, true, false);
            });
            write_png(&dir.join(format!("vc2_{name}.png")), 1280, 960, &rgba);
        }
        for (file, kind, share) in [
            ("vc2_home_rolling.png", crate::native_ui::random_run::RunKind::Roll, 0.41_f32),
            ("vc2_home_undoing.png", crate::native_ui::random_run::RunKind::Undo, 0.5_f32),
        ] {
            let mut st = sample_card();
            st.names = Some(sample_names(Model::Vc2));
            st.vc2.page = 0;
            st.preview_run(kind, share, std::time::Instant::now());
            let rgba = render_screen(&ctx, &mut atlas, &mut |ui, s| {
                let _ = draw(ui, s, &mut st, true, false);
            });
            write_png(&dir.join(file), 1280, 960, &rgba);
        }
    }

    /// The tempo writer sends the four nibbles of the new tempo as one `DT1` at the tempo's address.
    #[test]
    fn tempo_writes_four_nibbles() {
        assert_eq!(params::tempo_nibbles(1200), [0, 4, 11, 0], "120.0 BPM is 1200 = 0x04B0");
        let mut st = sample_card();
        assert_eq!(params::tempo_x10(&st), 1200, "the sample reads 120.0 BPM");
        let mut actions = Vec::new();
        params::set_tempo(&mut st, &mut actions, 1300);
        assert_eq!(params::tempo_x10(&st), 1300, "the local copy follows the write");
        let NativeAction::MidiRaw(bytes) = &actions[0] else { panic!("not MIDI") };
        let expected = card_sysex::dt1(Model::Vc2, Model::Vc2.address_of(params::TEMPO_OFFSET), &[0, 5, 1, 4]);
        assert_eq!(bytes, &expected);
        params::set_tempo(&mut st, &mut actions, 1300);
        assert_eq!(actions.len(), 1, "the same tempo is not sent again");
    }

    /// A ring edit on OSC 2 formant writes the carrier block at `384 + 0x28`, address `10 00 03 28`.
    #[test]
    fn osc2_formant_edit_writes_its_carrier_offset() {
        assert_eq!(params::OSC2.formant.offset, 384 + 0x28);
        let mut st = sample_card();
        let mut actions = Vec::new();
        st.set(&mut actions, params::OSC2.formant.offset, 70);
        let NativeAction::MidiRaw(bytes) = &actions[0] else { panic!("not MIDI") };
        assert_eq!(&bytes[7..11], &[0x10, 0x00, 0x03, 0x28], "address of the OSC 2 formant");
        assert_eq!(bytes[11], 70, "the value");
    }

    /// The VC-2 navigation line: its eight pages, then SETUP, and the labels fit the 640 pt screen.
    #[test]
    fn the_nav_lists_the_pages_then_setup_and_fits_the_screen() {
        let labels = crate::native_ui::nav_labels(&PAGES);
        assert_eq!(labels, ["HOME", "PATCHES", "CARRIER", "MOD", "VOCODER", "EQ / AMP", "FX", "XMOD", "ANALYZER", "SETUP"]);
        assert!(crate::native_ui::kit::nav_labels_fit(&labels, crate::native_ui::CANVAS.x));
    }

    /// One frame of the status line on `s`: the actions it sent, and the id of the frame's root `Ui`.
    fn status_frame(s: &mut crate::native_ui::typed::harness::Screen, st: &mut CardUiState, events: Vec<egui::Event>, modifiers: egui::Modifiers) -> (Vec<NativeAction>, egui::Id) {
        let rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(crate::native_ui::CANVAS.x, crate::native_ui::STATUS_H));
        let (mut actions, mut root) = (Vec::new(), None);
        s.frame(events, modifiers, |ui| {
            root = Some(ui.scope_id());
            draw_status(ui, rect, st, &mut actions);
        });
        (actions, root.expect("the frame drew the status line"))
    }

    /// Opens the typed field over the status widget `id` (two clicks, the second a double-click) and
    /// types `typed` with Enter; the widget is laid out first.
    fn type_over_status(s: &mut crate::native_ui::typed::harness::Screen, st: &mut CardUiState, widget: impl nih_plug_egui::egui::AsIdSalt, typed: &str) {
        use crate::native_ui::typed::harness::{click, enter, text};
        let root = status_frame(s, st, vec![], egui::Modifiers::NONE).1;
        let at = s.ctx.read_response(root.with(widget)).expect("laid out").rect.center();
        status_frame(s, st, click(at, egui::Modifiers::NONE), egui::Modifiers::NONE);
        status_frame(s, st, click(at, egui::Modifiers::NONE), egui::Modifiers::NONE);
        status_frame(s, st, vec![text(typed)], egui::Modifiers::NONE);
        status_frame(s, st, vec![enter()], egui::Modifiers::NONE);
    }

    #[test]
    fn typing_algo_sets_it() {
        let mut st = sample_card();
        let mut s = crate::native_ui::typed::harness::Screen::new();
        type_over_status(&mut s, &mut st, ("vc2_algo", "value"), "5");
        assert_eq!(st.value(&params::ALGORITHM), 4, "ALGO 05 is algorithm 4");
    }

    #[test]
    fn typing_the_card_tempo_sets_it() {
        let mut st = sample_card();
        let mut s = crate::native_ui::typed::harness::Screen::new();
        type_over_status(&mut s, &mut st, "vc2_status_tempo", "128.5");
        assert_eq!(params::tempo_x10(&st), 1285);
    }

    /// One frame of the VC-2 editor on the canvas, with `events`.
    fn canvas_frame(s: &mut crate::native_ui::typed::harness::Screen, st: &mut CardUiState, events: Vec<egui::Event>) {
        s.frame(events, egui::Modifiers::NONE, |ui| {
            let _ = draw(ui, screen(), st, true, false);
        });
    }

    /// A click on the eighth navigation item selects the ANALYZER page (index 7), and that page draws.
    /// The label sits 44 px under the navigation line's top hairline, so the strip is tried at that
    /// height, point by point, until one click selects the page.
    #[test]
    fn the_eighth_nav_item_selects_the_analyzer_page() {
        use crate::native_ui::typed::harness::Screen;
        let nav_top = crate::native_ui::CANVAS.y - crate::native_ui::NAV_H;
        let label_y = nav_top + 44.0;
        let hit = (0..crate::native_ui::CANVAS.x as i32).step_by(4).map(|x| Pos2::new(x as f32, label_y)).find(|&at| {
            let mut s = Screen::new();
            let mut st = sample_card();
            canvas_frame(&mut s, &mut st, vec![]);
            // The pointer rests on the label first: a click registers on a widget the pointer hovered.
            for _ in 0..3 {
                canvas_frame(&mut s, &mut st, vec![egui::Event::PointerMoved(at)]);
            }
            let press = |pressed| egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE };
            canvas_frame(&mut s, &mut st, vec![press(true)]);
            canvas_frame(&mut s, &mut st, vec![press(false)]);
            st.vc2.page == ANALYZER_PAGE
        });
        assert!(hit.is_some(), "some point of the navigation line selects the ANALYZER page");
        assert_eq!(PAGES[ANALYZER_PAGE], "ANALYZER");
        assert_eq!(crate::native_ui::nav_click(ANALYZER_PAGE, PAGES.len(), false).0, Some(ANALYZER_PAGE));
    }
}
