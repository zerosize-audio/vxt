//! TONE: the common block of the selected tone. A structure picker (seven glyphs) on top and three
//! sub-pages: P-ENV (the pitch envelope graph), LFO (three rows and the pitch-mod depths) and
//! EQ·CHORUS.

use nih_plug_egui::egui::{self, Align2, Pos2, Rect, Sense, Stroke, Vec2};

use super::page_home::{P1_PCM, P2_PCM, RING_MOD};
use super::params::{self as p};
use super::{band, ROW_RING};
use crate::native_ui::card::{ring, ring_row, words, CardUiState};
use crate::native_ui::kit;
use crate::native_ui::theme::{self, font_mono};
use crate::native_ui::NativeAction;

/// Sub-page names of the TONE page.
const SUBS: [&str; 3] = ["P-ENV", "LFO", "EQ·CHORUS"];

/// Draw TONE inside `content`.
pub fn draw(ui: &mut egui::Ui, content: Rect, st: &mut CardUiState, actions: &mut Vec<NativeAction>) {
    let common = p::common_base(st.vc1.tone);
    let top = content.top();

    if let Some(i) = kit::segment(ui, "vc1_tone_sub", Pos2::new(content.left(), top + 24.0), &SUBS, st.vc1.tone_sub, zerosize_ui::Type::SEGMENT) {
        st.vc1.tone_sub = i;
    }
    structure_picker(ui, content, st, actions, common);

    match st.vc1.tone_sub {
        1 => lfo(ui, content, st, actions, common),
        2 => eq_chorus(ui, content, st, actions, common),
        _ => p_env(ui, content, st, actions, common),
    }
}

/// Seven glyphs: two partial circles marked S or P, joined by `+` or `×` (ring modulation). The
/// selected structure is orange.
fn structure_picker(ui: &mut egui::Ui, content: Rect, st: &mut CardUiState, actions: &mut Vec<NativeAction>, common: usize) {
    let painter = ui.painter().clone();
    let cur = usize::from(st.value(&p::C_STRUCTURE.at(common)));
    let slot = content.width() / 7.0;
    let cy = content.top() + 84.0;
    for s in 0..7 {
        let cx = content.left() + slot * (s as f32 + 0.5);
        let rect = Rect::from_center_size(Pos2::new(cx, cy), Vec2::new(slot, 80.0));
        let resp = ui.interact(rect, ui.scope_id().with(("vc1_struct", s)), Sense::click());
        let sel = s == cur;
        let col = if sel {
            theme::ACCENT
        } else if resp.hovered() {
            theme::INK
        } else {
            theme::INK_SEC
        };
        for (dx, pcm) in [(-32.0_f32, P1_PCM[s]), (32.0, P2_PCM[s])] {
            let c = Pos2::new(cx + dx, cy);
            painter.circle_stroke(c, 18.0, Stroke::new(1.0_f32, col));
            painter.text(c, Align2::CENTER_CENTER, if pcm { "P" } else { "S" }, font_mono(&painter, 16.0), col);
        }
        let joiner = if RING_MOD[s] { "×" } else { "+" };
        painter.text(Pos2::new(cx, cy), Align2::CENTER_CENTER, joiner, font_mono(&painter, 22.0), col);
        painter.text(Pos2::new(cx, cy + 52.0), Align2::CENTER_CENTER, (s + 1).to_string(), font_mono(&painter, 16.0), col);
        if resp.clicked() && !sel {
            st.set(actions, p::C_STRUCTURE.at(common).offset, s as u8);
        }
    }
}

/// P-ENV: the pitch envelope around a centre line. L0 is a ring; the graph runs L1, T2, L2, T3,
/// sustain, T4, end from it.
fn p_env(ui: &mut egui::Ui, content: Rect, st: &mut CardUiState, actions: &mut Vec<NativeAction>, common: usize) {
    let painter = ui.painter().clone();
    let well = Rect::from_min_max(Pos2::new(content.left(), content.top() + 180.0), Pos2::new(content.right(), content.top() + 412.0));
    painter.line_segment(
        [Pos2::new(well.left(), well.center().y), Pos2::new(well.right(), well.center().y)],
        Stroke::new(1.0_f32, theme::HAIRLINE_HI),
    );

    let times: [u8; 4] = std::array::from_fn(|k| st.value(&p::C_PENV_T[k].at(common)));
    let levels: [u8; 4] = [
        st.value(&p::C_PENV_L[1].at(common)),
        st.value(&p::C_PENV_L[2].at(common)),
        st.value(&p::C_PENV_SUSTAIN.at(common)),
        st.value(&p::C_PENV_END.at(common)),
    ];
    let start = st.value(&p::C_PENV_L[0].at(common));
    if let Some((nt, nl)) = super::page_env::graph(ui, "vc1_penv", well, start, &times, &levels, 50) {
        for k in 0..4 {
            if nt[k] != times[k] {
                st.set(actions, p::C_PENV_T[k].at(common).offset, nt[k]);
            }
        }
        let params = [p::C_PENV_L[1].at(common), p::C_PENV_L[2].at(common), p::C_PENV_SUSTAIN.at(common), p::C_PENV_END.at(common)];
        for k in 0..4 {
            if nl[k] != levels[k] {
                st.set(actions, params[k].offset, nl[k]);
            }
        }
    }

    let row = band(content, 464.0, ROW_RING.slot_height());
    ring_row(
        ui,
        "vc1_penv_row",
        row,
        ROW_RING,
        st,
        actions,
        &[("L0", p::C_PENV_L[0].at(common)), ("VELO", p::C_PENV_VELO.at(common)), ("TIME KF", p::C_PENV_TIME_KF.at(common))],
    );
}

/// LFO 1–3: wave segment, sync segment, rate and delay rings; then the pitch-mod depths.
fn lfo(ui: &mut egui::Ui, content: Rect, st: &mut CardUiState, actions: &mut Vec<NativeAction>, common: usize) {
    let painter = ui.painter().clone();
    for i in 0..3 {
        let top = content.top() + 168.0 + 128.0 * i as f32;
        let cy = top + 56.0;
        let _ = crate::native_ui::card::caption_at(&painter, Pos2::new(content.left(), cy), Align2::LEFT_CENTER, &format!("LFO {}", i + 1), theme::INK_SEC);
        let wave = words(ui, &format!("vc1_lfo_wave{i}"), Pos2::new(content.left() + 112.0, cy), zerosize_ui::Type::SEGMENT, st, actions, &p::C_LFO_WAVE[i].at(common));
        let sync_x = content.left() + 112.0 + wave + 40.0;
        let _ = words(ui, &format!("vc1_lfo_sync{i}"), Pos2::new(sync_x, cy), zerosize_ui::Type::SEGMENT, st, actions, &p::C_LFO_SYNC[i].at(common));
        let rate = Rect::from_min_size(Pos2::new(content.left() + 800.0, top), Vec2::new(120.0, ROW_RING.slot_height()));
        ring(ui, &format!("vc1_lfo_rate{i}"), rate, ROW_RING, "RATE", st, actions, &p::C_LFO_RATE[i].at(common));
        let delay = Rect::from_min_size(Pos2::new(content.left() + 960.0, top), Vec2::new(120.0, ROW_RING.slot_height()));
        ring(ui, &format!("vc1_lfo_delay{i}"), delay, ROW_RING, "DELAY", st, actions, &p::C_LFO_DELAY[i].at(common));
    }
    let items = [
        ("LFO", p::C_PITCH_LFO_DEPTH.at(common)),
        ("LEVER", p::C_LEVER.at(common)),
        ("AFT", p::C_AFT.at(common)),
    ];
    ring_row(ui, "vc1_pitchmod", band(content, 584.0, ROW_RING.slot_height()), ROW_RING, st, actions, &items);
}

/// EQ and CHORUS: low and high bands, then chorus type, rate, depth and balance.
fn eq_chorus(ui: &mut egui::Ui, content: Rect, st: &mut CardUiState, actions: &mut Vec<NativeAction>, common: usize) {
    let eq = [
        ("LOW FREQ", p::C_EQ_LOW_FREQ.at(common)),
        ("LOW GAIN", p::C_EQ_LOW_GAIN.at(common)),
        ("HIGH FREQ", p::C_EQ_HIGH_FREQ.at(common)),
        ("HIGH Q", p::C_EQ_HIGH_Q.at(common)),
        ("HIGH GAIN", p::C_EQ_HIGH_GAIN.at(common)),
    ];
    ring_row(ui, "vc1_eq", band(content, 192.0, ROW_RING.slot_height()), ROW_RING, st, actions, &eq);
    let chorus = [
        ("CHORUS", p::C_CHORUS_TYPE.at(common)),
        ("RATE", p::C_CHORUS_RATE.at(common)),
        ("DEPTH", p::C_CHORUS_DEPTH.at(common)),
        ("BALANCE", p::C_CHORUS_BALANCE.at(common)),
    ];
    ring_row(ui, "vc1_chorus", band(content, 400.0, ROW_RING.slot_height()), ROW_RING, st, actions, &chorus);
}
