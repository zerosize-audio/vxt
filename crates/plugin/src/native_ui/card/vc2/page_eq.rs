//! EQ page: the carrier's two parametric bands as one response curve on a log-frequency axis
//! (50 Hz to 20 kHz, ±15 dB). Drag a band's node left and right for its frequency, up and down for
//! its gain, and scroll over it for its Q. The six values sit as rings under the curve, and the
//! carrier's amplifier (level, velocity, attack, release, pan) as a row under them.

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "band indices and 0..=30 gains are small"
)]

use nih_plug_egui::egui::{self, Align2, Pos2, Rect, Sense, Stroke, Vec2};

use super::params::{self, EQ_HZ, EQ_Q_VALUES};
use crate::native_ui::card::{self, CardUiState};
use crate::native_ui::kit::{self, RingSize};
use crate::native_ui::theme::{self, font_mono};
use crate::native_ui::NativeAction;

/// Lowest and highest frequency on the curve's axis, in hertz.
const F_LO: f32 = 50.0;
const F_HI: f32 = 20_000.0;
/// Samples of the response curve.
const SAMPLES: usize = 160;

/// Position on the curve's axis (0 at 50 Hz, 1 at 20 kHz) of a frequency in hertz.
fn freq_pos(hz: f32) -> f32 {
    (hz / F_LO).ln() / (F_HI / F_LO).ln()
}

/// The frequency in hertz at a position on the axis.
fn freq_hz(t: f32) -> f32 {
    F_LO * (F_HI / F_LO).powf(t)
}

/// The gain in dB of one peaking band at `hz`: `gain_db` at its frequency `f0`, falling off as a
/// bell whose width is the bandwidth of Q `q` in octaves.
fn band_db(hz: f32, f0: f32, gain_db: f32, q: f32) -> f32 {
    let bandwidth_oct = 2.0 * (1.0 / (2.0 * q)).asinh() / std::f32::consts::LN_2;
    let sigma = bandwidth_oct / 2.355;
    let d = (hz / f0).log2();
    gain_db * (-0.5 * (d / sigma).powi(2)).exp()
}

/// The index of the card's frequency nearest to the axis position `t`.
fn nearest_freq(t: f32) -> u8 {
    let hz = freq_hz(t);
    EQ_HZ
        .iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| (*a / hz).ln().abs().total_cmp(&(*b / hz).ln().abs()))
        .map_or(0, |(i, _)| i as u8)
}

/// One band as read from the card: its frequency index, Q index and gain (`0..=30`, raw 15 is 0 dB).
#[derive(Clone, Copy)]
struct Band {
    freq: u8,
    q: u8,
    gain: u8,
}

impl Band {
    /// The band's gain in dB (raw 15 is 0).
    fn gain_db(self) -> f32 {
        f32::from(self.gain) - 15.0
    }

    /// The band's Q value.
    fn q_value(self) -> f32 {
        EQ_Q_VALUES[usize::from(self.q).min(EQ_Q_VALUES.len() - 1)]
    }

    /// The band's frequency in hertz.
    fn hz(self) -> f32 {
        EQ_HZ[usize::from(self.freq).min(EQ_HZ.len() - 1)]
    }

    /// The node position of the band on the curve, in graph fractions.
    fn node(self) -> Pos2 {
        Pos2::new(freq_pos(self.hz()), f32::from(self.gain) / 30.0)
    }
}

/// The response of both bands in dB at `hz`.
fn response_db(a: Band, b: Band, hz: f32) -> f32 {
    band_db(hz, a.hz(), a.gain_db(), a.q_value()) + band_db(hz, b.hz(), b.gain_db(), b.q_value())
}

/// Draw the EQ page inside `rect`.
pub(super) fn draw(ui: &mut egui::Ui, rect: Rect, st: &mut CardUiState, actions: &mut Vec<NativeAction>) {
    let painter = ui.painter().clone();
    let (left, top) = (rect.left(), rect.top());
    let well = Rect::from_min_max(Pos2::new(left + 72.0, top + 16.0), Pos2::new(rect.right(), top + 384.0));

    // Scales: dB on the left, frequencies under the well.
    for (db, text) in [(15.0_f32, "+15"), (0.0, "0"), (-15.0, "-15")] {
        let y = well.bottom() - (db + 15.0) / 30.0 * well.height();
        painter.text(Pos2::new(well.left() - 16.0, y), Align2::RIGHT_CENTER, text, font_mono(&painter, 13.0), theme::INK_MUTED);
    }
    for (hz, text) in [(50.0_f32, "50"), (100.0, "100"), (1000.0, "1k"), (10000.0, "10k"), (20000.0, "20k")] {
        let x = well.left() + freq_pos(hz) * well.width();
        let align = if hz >= F_HI { Align2::RIGHT_CENTER } else { Align2::CENTER_CENTER };
        painter.text(Pos2::new(x, well.bottom() + 20.0), align, text, font_mono(&painter, 13.0), theme::INK_MUTED);
    }
    painter.line_segment(
        [Pos2::new(well.left(), well.center().y), Pos2::new(well.right(), well.center().y)],
        Stroke::new(1.0_f32, theme::HAIRLINE),
    );

    let bands = read_bands(st);
    let curve: Vec<Pos2> = (0..=SAMPLES)
        .map(|i| {
            let t = i as f32 / SAMPLES as f32;
            let db = response_db(bands[0], bands[1], freq_hz(t));
            Pos2::new(t, ((db + 15.0) / 30.0).clamp(0.0, 1.0))
        })
        .collect();
    let nodes = [bands[0].node(), bands[1].node()];

    if let Some((k, p)) = kit::line_graph(ui, "vc2_eq", well, &curve, &nodes) {
        let (freq, gain) = if k == 0 { (params::EQ1_FREQ, params::EQ1_GAIN) } else { (params::EQ2_FREQ, params::EQ2_GAIN) };
        let next_freq = nearest_freq(p.x);
        if next_freq != bands[k].freq {
            st.set(actions, freq.offset, next_freq);
        }
        let next_gain = (p.y * 30.0).round().clamp(0.0, 30.0) as u8;
        if next_gain != bands[k].gain {
            st.set(actions, gain.offset, next_gain);
        }
    }

    // Scroll over a node sets its Q.
    for (k, n) in nodes.iter().enumerate() {
        let c = Pos2::new(well.left() + n.x * well.width(), well.bottom() - n.y * well.height());
        let hit = Rect::from_center_size(c, Vec2::splat(32.0));
        let resp = ui.interact(hit, ui.scope_id().with(("vc2_eq_q", k)), Sense::hover());
        if resp.hovered() {
            let s = super::scroll_step(ui);
            if s != 0 {
                let (q, band) = if k == 0 { (params::EQ1_Q, bands[0]) } else { (params::EQ2_Q, bands[1]) };
                let next = (i32::from(band.q) + s).clamp(i32::from(q.min), i32::from(q.max));
                if next != i32::from(band.q) {
                    st.set(actions, q.offset, next as u8);
                }
            }
        }
    }

    let items = [
        ("EQ 1 FREQ", params::EQ1_FREQ),
        ("EQ 1 Q", params::EQ1_Q),
        ("EQ 1 GAIN", params::EQ1_GAIN),
        ("EQ 2 FREQ", params::EQ2_FREQ),
        ("EQ 2 Q", params::EQ2_Q),
        ("EQ 2 GAIN", params::EQ2_GAIN),
    ];
    super::ring_grid(ui, "vc2_eq_rings", Pos2::new(left, top + 472.0), rect.width(), 6, RingSize::Small, st, actions, &items);
    let _ = card::caption_at(&painter, Pos2::new(left, top + 440.0), Align2::LEFT_CENTER, "BANDS", theme::INK_SEC);

    // The carrier's amplifier, after the EQ.
    let amp = [
        ("LEVEL", params::TVA_LEVEL),
        ("VELO", params::TVA_VELO),
        ("ATTACK", params::TVA_ATTACK),
        ("ATK VELO", params::TVA_ATTACK_VELO),
        ("RELEASE", params::TVA_RELEASE),
        ("PAN", params::TVA_PAN),
    ];
    super::ring_grid(ui, "vc2_amp_rings", Pos2::new(left, top + 640.0), rect.width(), 6, RingSize::Small, st, actions, &amp);
    let _ = card::caption_at(&painter, Pos2::new(left, top + 616.0), Align2::LEFT_CENTER, "AMP", theme::INK_SEC);
}

/// Both bands as read from the card.
fn read_bands(st: &CardUiState) -> [Band; 2] {
    [
        Band { freq: st.value(&params::EQ1_FREQ), q: st.value(&params::EQ1_Q), gain: st.value(&params::EQ1_GAIN) },
        Band { freq: st.value(&params::EQ2_FREQ), q: st.value(&params::EQ2_Q), gain: st.value(&params::EQ2_GAIN) },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A band is its gain at its own frequency and almost nothing an octave-and-a-half away.
    #[test]
    fn a_band_peaks_at_its_gain() {
        assert!((band_db(1000.0, 1000.0, 9.0, 2.0) - 9.0).abs() < 1e-4);
        assert!(band_db(1000.0 * 8.0, 1000.0, 9.0, 2.0).abs() < 0.1, "three octaves away is flat");
        assert!(band_db(1000.0, 1000.0, -6.0, 8.0) < -5.9, "a cut is negative at its frequency");
    }

    /// Dragging a node to a frequency's position lands on that frequency's index.
    #[test]
    fn the_nearest_frequency_is_found() {
        for (i, hz) in EQ_HZ.iter().enumerate() {
            assert_eq!(usize::from(nearest_freq(freq_pos(*hz))), i, "{hz} Hz");
        }
        assert!((freq_pos(F_LO)).abs() < 1e-6 && (freq_pos(F_HI) - 1.0).abs() < 1e-6);
    }
}
