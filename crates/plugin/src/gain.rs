//! The input and output level knobs: two host parameters, and the interaction the editor uses to
//! turn them.
//!
//! The input scales the host's audio before the engine hears it (the V-Synth's EXT IN, the VC-2's
//! vocoder input). The output scales what the plugin sends back to the host. Both are ordinary
//! parameters, so the host saves them with the project and can automate them. Both are levels from
//! -12 to +12 dB with 0 dB at the knob's centre.

use nih_plug::prelude::*;
use nih_plug_egui::egui;

use crate::VxtParams;
use crate::native_ui::{Level, typed};

/// Which level knob.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gain {
    Input,
    Output,
}

/// One step of a knob gesture, queued by the screens and applied in `editor::update` through the
/// host's `ParamSetter`. Only `update` has a setter, so `draw` stays callable without a host.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum GainEdit {
    Begin(Gain),
    /// A normalized value, `0.0..=1.0`.
    Set(Gain, f32),
    End(Gain),
}

/// Drag distance in pixels for the knob's full travel.
const TRAVEL_PX: f32 = 200.0;
/// A wheel notch is 40 points of smooth scroll in egui, and 1/40 of the travel is 5 px.
const WHEEL_PX_PER_POINT: f32 = 5.0 / 40.0;
/// After its last step, a wheel gesture's own running value stands for the parameter this long.
/// egui spreads one notch over several frames and the host applies each `Set` a little later, so
/// stepping from the parameter would drop steps.
const WHEEL_HOLD_S: f64 = 0.5;

/// Both levels span this many decibels either side of 0 dB.
const RANGE_DB: f32 = 12.0;

/// The level in decibels at a normalized knob position.
pub(crate) fn db_of(normalized: f32) -> f32 {
    normalized * 2.0 * RANGE_DB - RANGE_DB
}

/// The normalized knob position of a level in decibels.
pub(crate) fn normalized_of(db: f32) -> f32 {
    (db + RANGE_DB) / (2.0 * RANGE_DB)
}

/// The input level: -12 to +12 dB, 0 dB at the centre.
pub(crate) fn input_param() -> FloatParam {
    level_param("Input")
}

/// The output level: -12 to +12 dB, 0 dB at the centre.
pub(crate) fn output_param() -> FloatParam {
    level_param("Output")
}

/// A level in decibels, linear across the knob, so 0 dB sits at its centre: it turns down to the
/// left and up to the right.
fn level_param(name: &'static str) -> FloatParam {
    FloatParam::new(name, 0.0, FloatRange::Linear { min: -RANGE_DB, max: RANGE_DB })
        .with_smoother(SmoothingStyle::Linear(20.0))
        .with_unit(" dB")
        .with_value_to_string(std::sync::Arc::new(|db| format!("{db:+.1}").replace("+0.0", "0.0").replace("-0.0", "0.0")))
        .with_string_to_value(std::sync::Arc::new(|s| s.trim().trim_end_matches("dB").trim().parse().ok()))
}

/// The linear gain for a level of `db`.
pub(crate) fn to_gain(db: f32) -> f32 {
    util::db_to_gain(db)
}

/// The parameter behind `g`.
pub(crate) fn param(params: &VxtParams, g: Gain) -> &FloatParam {
    match g {
        Gain::Input => &params.input_gain,
        Gain::Output => &params.output_gain,
    }
}

/// The readout the HD rings and the tooltips show: the normalized value, its default and the
/// display string with the unit.
pub(crate) fn level(params: &VxtParams, g: Gain) -> Level {
    let p = param(params, g);
    let normalized = p.unmodulated_normalized_value();
    Level { normalized, default: p.default_normalized_value(), text: p.normalized_value_to_string(normalized, true) }
}

/// Pointer angle in degrees, 0 = up, clockwise positive: -135 at the bottom left stop, +135 at the
/// bottom right one.
pub(crate) fn degrees(normalized: f32) -> f32 {
    -135.0 + 270.0 * normalized
}

/// The normalized value after a drag of `px` pixels (right and up positive), kept to `0..=1`.
pub(crate) fn dragged(normalized: f32, px: f32) -> f32 {
    (normalized + px / TRAVEL_PX).clamp(0.0, 1.0)
}

/// Apply the queued edits through the host, in order, and empty the queue.
pub(crate) fn apply(setter: &ParamSetter, params: &VxtParams, edits: &mut Vec<GainEdit>) {
    for edit in edits.drain(..) {
        match edit {
            GainEdit::Begin(g) => setter.begin_set_parameter(param(params, g)),
            GainEdit::Set(g, v) => setter.set_parameter_normalized(param(params, g), v),
            GainEdit::End(g) => setter.end_set_parameter(param(params, g)),
        }
    }
}

/// The normalized value to paint this frame. While the knob is dragged this is the drag's own
/// running value: the host applies each `Set` a little later, so the parameter would read back
/// behind the pointer.
pub(crate) fn shown(ui: &egui::Ui, response: &egui::Response, normalized: f32) -> f32 {
    if response.dragged() {
        return ui.data(|d| d.get_temp::<f32>(response.id)).unwrap_or(normalized);
    }
    wheel_running(ui, response.id).unwrap_or(normalized)
}

/// The running value of a wheel gesture whose last step is recent.
fn wheel_running(ui: &egui::Ui, id: egui::Id) -> Option<f32> {
    let now = ui.input(|i| i.time);
    ui.data(|d| d.get_temp::<(f32, f64)>(id.with("wheel")))
        .filter(|&(_, at)| now - at < WHEEL_HOLD_S)
        .map(|(v, _)| v)
}

/// One complete gesture that sets `g` to `normalized`: the value a typed field read, or the reset.
/// It also forgets the wheel's running value, which would otherwise show the old level for a moment.
pub(crate) fn set_gesture(ui: &egui::Ui, id: egui::Id, g: Gain, normalized: f32, edits: &mut Vec<GainEdit>) {
    ui.data_mut(|d| d.remove::<(f32, f64)>(id.with("wheel")));
    edits.extend([GainEdit::Begin(g), GainEdit::Set(g, normalized), GainEdit::End(g)]);
}

/// The interaction the editor's knobs share. A drag sets the value from the pointer's movement, starting
/// from the value when the drag began. A wheel notch steps it. Alt-click resets it to `default`, and
/// only when it differs. Every change is queued in `edits` as a complete gesture.
pub(crate) fn interact(
    ui: &egui::Ui,
    response: &egui::Response,
    g: Gain,
    normalized: f32,
    default: f32,
    edits: &mut Vec<GainEdit>,
) {
    if typed::alt_clicked(ui, response) {
        if (normalized - default).abs() > 1e-6 {
            set_gesture(ui, response.id, g, default, edits);
        }
        return;
    }
    if response.drag_started() {
        ui.data_mut(|d| d.insert_temp(response.id, normalized));
        edits.push(GainEdit::Begin(g));
    }
    if response.dragged() {
        let d = response.drag_delta();
        let running = ui.data(|m| m.get_temp::<f32>(response.id)).unwrap_or(normalized);
        let next = dragged(running, d.x - d.y);
        ui.data_mut(|m| m.insert_temp(response.id, next));
        edits.push(GainEdit::Set(g, next));
    }
    if response.drag_stopped() {
        edits.push(GainEdit::End(g));
    }
    if response.hovered() && !response.dragged() {
        let scroll = ui.input_mut(|i| {
            let s = i.smooth_scroll_delta.y;
            if s.abs() > 0.01 {
                i.smooth_scroll_delta.y = 0.0;
            }
            s
        });
        if scroll.abs() > 0.01 {
            let from = wheel_running(ui, response.id).unwrap_or(normalized);
            let next = dragged(from, scroll * WHEEL_PX_PER_POINT);
            let now = ui.input(|i| i.time);
            ui.data_mut(|d| d.insert_temp(response.id.with("wheel"), (next, now)));
            edits.extend([GainEdit::Begin(g), GainEdit::Set(g, next), GainEdit::End(g)]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EPS: f32 = 1e-4;

    #[test]
    fn the_pointer_sweeps_270_degrees_centred_on_up() {
        assert!((degrees(0.0) + 135.0).abs() < EPS);
        assert!((degrees(1.0) - 135.0).abs() < EPS);
        assert!(degrees(0.5).abs() < EPS);
    }

    #[test]
    fn a_drag_moves_the_value_by_its_pixels_and_clamps() {
        assert!((dragged(0.5, 100.0) - 1.0).abs() < EPS);
        assert!(dragged(0.5, -100.0).abs() < EPS);
        assert!((dragged(0.9, 50.0) - 1.0).abs() < EPS, "clamped at the top");
    }

    #[test]
    fn each_level_defaults_to_0_db_at_the_centre() {
        for p in [input_param(), output_param()] {
            assert!(p.default_plain_value().abs() < EPS, "default is 0 dB");
            assert!((p.default_normalized_value() - 0.5).abs() < EPS, "0 dB is the knob's centre");
        }
    }

    #[test]
    fn the_readouts_show_the_range_ends_in_decibels() {
        for p in [input_param(), output_param()] {
            assert!(p.normalized_value_to_string(0.0, true).contains("-12.0"));
            assert!(p.normalized_value_to_string(0.5, true).starts_with("0.0"));
            assert!(p.normalized_value_to_string(1.0, true).contains("+12.0"));
            assert_eq!(p.string_to_normalized_value("-6 dB"), Some(0.25));
        }
    }

    #[test]
    fn the_centre_is_unity_gain() {
        assert!((to_gain(0.0) - 1.0).abs() < EPS);
        assert!((to_gain(-12.0) - 0.2512).abs() < 1e-3);
        assert!((to_gain(12.0) - 3.981).abs() < 1e-3);
    }
}
