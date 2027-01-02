//! TVF and TVA pages, both partials of the selected tone side by side: the five-time envelope as a line
//! graph with draggable nodes, the level big under it, and the parameter rings below.
//!
//! The graph runs from a start level through `times.len()` segments: each node is the end of one
//! segment, its x sets the segment's time and its y the level it arrives at. The last node is the
//! end level, which is a switch (0 or 100); only its time can be dragged.

use nih_plug_egui::egui::{self, Pos2, Rect};

use super::params::{self as p};
use super::{band, both_partials, ROW_RING};
use crate::native_ui::card::{ring_row, CardUiState, Param};
use crate::native_ui::kit;
use crate::native_ui::page_amp;
use crate::native_ui::NativeAction;

/// Which envelope a page edits.
#[derive(Clone, Copy)]
pub enum Stage {
    Tvf,
    Tva,
}

/// The parameters of one envelope: times T1..T5, levels L1..L3, sustain and end.
pub struct EnvParams {
    pub times: [Param; 5],
    pub levels: [Param; 3],
    pub sustain: Param,
    pub end: Param,
}

impl Stage {
    /// The envelope's parameters for the partial at `base`.
    #[must_use]
    pub fn params(self, base: usize) -> EnvParams {
        let (t, l, sustain, end) = match self {
            Self::Tvf => (p::P_TVF_T, p::P_TVF_L, p::P_TVF_SUSTAIN, p::P_TVF_END),
            Self::Tva => (p::P_TVA_T, p::P_TVA_L, p::P_TVA_SUSTAIN, p::P_TVA_END),
        };
        EnvParams {
            times: t.map(|x| x.at(base)),
            levels: l.map(|x| x.at(base)),
            sustain: sustain.at(base),
            end: end.at(base),
        }
    }
}

/// Minimum width of a segment as a fraction of the graph, and the share the rest takes up.
const MIN_SEG: f32 = 0.03;

/// Width of segment `v` (0..=`tmax`) of `n` segments, as a fraction of the graph. The widths of
/// `n` segments at full scale fill the graph.
fn seg_width(v: u8, tmax: u8, n: usize) -> f32 {
    let scale = (1.0 - n as f32 * MIN_SEG) / n as f32;
    MIN_SEG + scale * f32::from(v.min(tmax)) / f32::from(tmax.max(1))
}

/// The value of a segment `w` wide (the inverse of [`seg_width`], clamped).
fn seg_value(w: f32, tmax: u8, n: usize) -> u8 {
    let scale = (1.0 - n as f32 * MIN_SEG) / n as f32;
    ((w - MIN_SEG) / scale * f32::from(tmax)).round().clamp(0.0, f32::from(tmax)) as u8
}

/// A graph of `times.len()` segments from `start` (0..=100). Returns the new `(times, levels)` when
/// a node is dragged this frame. `levels` are 0..=100, drawn bottom to top.
pub fn graph(ui: &mut egui::Ui, id: &str, rect: Rect, start: u8, times: &[u8], levels: &[u8], tmax: u8) -> Option<(Vec<u8>, Vec<u8>)> {
    let n = times.len();
    let mut x = 0.0_f32;
    let mut nodes = Vec::with_capacity(n);
    for k in 0..n {
        x += seg_width(times[k], tmax, n);
        nodes.push(Pos2::new(x, f32::from(levels[k].min(100)) / 100.0));
    }
    let mut line = vec![Pos2::new(0.0, f32::from(start.min(100)) / 100.0)];
    line.extend(nodes.iter().copied());
    let (k, p) = kit::line_graph(ui, id, rect, &line, &nodes)?;

    let prev_x = if k == 0 { 0.0 } else { nodes[k - 1].x };
    let mut new_times = times.to_vec();
    let mut new_levels = levels.to_vec();
    new_times[k] = seg_value(p.x - prev_x, tmax, n);
    new_levels[k] = (p.y * 100.0).round().clamp(0.0, 100.0) as u8;
    Some((new_times, new_levels))
}

/// Draw TVF or TVA inside `content`: both partials of the selected tone.
pub fn draw(ui: &mut egui::Ui, content: Rect, st: &mut CardUiState, actions: &mut Vec<NativeAction>, stage: Stage) {
    both_partials(ui, content, st, actions, |ui, rect, st, actions, k| partial(ui, rect, st, actions, stage, k));
}

/// Partial `k`'s filter or amplifier inside `content`.
fn partial(ui: &mut egui::Ui, content: Rect, st: &mut CardUiState, actions: &mut Vec<NativeAction>, stage: Stage, k: usize) {
    let base = p::partial_base(st.vc1.tone, k);
    let env = stage.params(base);
    let left = content.left();
    let top = content.top();

    // Hero: the envelope across the half.
    let well = Rect::from_min_max(Pos2::new(left, top), Pos2::new(content.right(), top + 248.0));
    let times: Vec<u8> = env.times.iter().map(|x| st.value(x)).collect();
    let end = st.value(&env.end);
    let levels = [st.value(&env.levels[0]), st.value(&env.levels[1]), st.value(&env.levels[2]), st.value(&env.sustain), if end != 0 { 100 } else { 0 }];
    if let Some((nt, nl)) = graph(ui, "vc1_env", well, 0, &times, &levels, 100) {
        for (k, param) in env.times.iter().enumerate() {
            if nt[k] != times[k] {
                st.set(actions, param.offset, nt[k]);
            }
        }
        for (k, param) in env.levels.iter().enumerate() {
            if nl[k] != levels[k] {
                st.set(actions, param.offset, nl[k]);
            }
        }
        if nl[3] != levels[3] {
            st.set(actions, env.sustain.offset, nl[3]);
        }
        let flag = u8::from(nl[4] >= 50);
        if flag != end {
            st.set(actions, env.end.offset, flag);
        }
    }

    // Big numerals under the graph.
    let num_top = top + 292.0;
    let big = |ui: &mut egui::Ui, st: &mut CardUiState, actions: &mut Vec<NativeAction>, id: &str, x: f32, width: f32, label: &str, param: Param| {
        let value = i32::from(st.value(&param));
        let range = (i32::from(param.min), i32::from(param.max));
        if let Some(v) = page_amp::big_value(ui, id, Pos2::new(x, num_top), width, label, value, range, i32::from(st.reference_value(&param).unwrap_or(param.default)), 72.0) {
            st.set(actions, param.offset, v.clamp(range.0, range.1) as u8);
        }
    };
    match stage {
        Stage::Tvf => {
            big(ui, st, actions, "vc1_tvf_cut", left, 200.0, "CUTOFF", p::P_CUTOFF.at(base));
            big(ui, st, actions, "vc1_tvf_res", left + 228.0, 200.0, "RESO", p::P_RESO.at(base));
        }
        Stage::Tva => {
            big(ui, st, actions, "vc1_tva_lvl", left, 200.0, "LEVEL", p::P_LEVEL.at(base));
        }
    }

    // Rings: two rows.
    let rows = match stage {
        Stage::Tvf => [
            vec![
                ("KEYF", p::P_TVF_KF.at(base)),
                ("BIAS PT", p::P_TVF_BIAS_PT.at(base)),
                ("BIAS LVL", p::P_TVF_BIAS_LV.at(base)),
                ("ENV DEPTH", p::P_TVF_ENV_DEPTH.at(base)),
                ("ENV VELO", p::P_TVF_ENV_VELO.at(base)),
            ],
            vec![
                ("DEPTH KF", p::P_TVF_DEPTH_KF.at(base)),
                ("TIME KF", p::P_TVF_TIME_KF.at(base)),
                ("LFO", p::P_TVF_LFO_SEL.at(base)),
                ("LFO DEPTH", p::P_TVF_LFO_DEPTH.at(base)),
                ("AFT", p::P_TVF_AFT.at(base)),
            ],
        ],
        Stage::Tva => [
            vec![
                ("VELO", p::P_VELO.at(base)),
                ("BIAS PT", p::P_TVA_BIAS_PT.at(base)),
                ("BIAS LVL", p::P_TVA_BIAS_LV.at(base)),
                ("VELO FOLLOW", p::P_TVA_VELO_FOLLOW.at(base)),
                ("TIME KF", p::P_TVA_TIME_KF.at(base)),
            ],
            vec![
                ("LFO", p::P_TVA_LFO_SEL.at(base)),
                ("LFO DEPTH", p::P_TVA_LFO_DEPTH.at(base)),
                ("AFT", p::P_TVA_AFT.at(base)),
            ],
        ],
    };
    let slot = ROW_RING.slot_height();
    for (i, row) in rows.iter().enumerate() {
        let id = format!("vc1_env_row{i}");
        // A shorter row keeps to the five-ring grid.
        let mut at = band(content, 428.0 + 128.0 * i as f32, slot);
        at.set_width(content.width() * row.len() as f32 / 5.0);
        ring_row(ui, &id, at, ROW_RING, st, actions, row);
    }
}
