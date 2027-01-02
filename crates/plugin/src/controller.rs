//! The five performance controllers the XT rack lacks (C1/C2 knobs, Time Trip pad X/Y, D Beam), as
//! host parameters. The host automates them; the plugin sends each change to the engine as a MIDI
//! Control Change, which the V-Synth OS maps to its matrix sources (see `vxt_engine::controllers`).
//!
//! The parameters are ordinary, so the host saves and automates them like the level knobs. The
//! [`Sender`] turns their values into CCs, sending each one only when it changes.

use nice_plug::prelude::*;
use vxt_engine::controllers::{CHANNEL, Controller, cc};

use crate::VxtParams;

/// Parameter name and default value of each controller. The pad rests at its centre.
const fn spec(c: Controller) -> (&'static str, i32) {
    match c {
        Controller::C1 => ("C1", 0),
        Controller::C2 => ("C2", 0),
        Controller::PadX => ("Pad X", 64),
        Controller::PadY => ("Pad Y", 64),
        Controller::Beam => ("Beam", 0),
    }
}

/// The host parameter for controller `c`: a whole number from 0 to 127.
pub(crate) fn int_param(c: Controller) -> IntParam {
    let (name, default) = spec(c);
    IntParam::new(name, default, IntRange::Linear { min: 0, max: 127 })
}

/// The parameter behind `c`.
pub(crate) fn param(params: &VxtParams, c: Controller) -> &IntParam {
    match c {
        Controller::C1 => &params.c1,
        Controller::C2 => &params.c2,
        Controller::PadX => &params.pad_x,
        Controller::PadY => &params.pad_y,
        Controller::Beam => &params.beam,
    }
}

/// Remembers the last value sent for each controller, so a value is sent once and again only when it
/// changes. Cleared by [`Sender::reset`] whenever the engine port changes: the new engine has none of
/// the values, so all five are sent again.
#[derive(Default)]
pub(crate) struct Sender {
    last: [Option<u8>; 5],
}

impl Sender {
    /// Forget every value sent, so the next [`Sender::changes`] sends all of them.
    pub fn reset(&mut self) {
        self.last = [None; 5];
    }

    /// The CC messages for the changed values among `values` (in [`Controller::ALL`] order). Each
    /// yielded value is recorded as sent, so the iterator must be consumed to update the sender.
    /// Allocation-free.
    pub fn changes(&mut self, values: [u8; 5]) -> impl Iterator<Item = [u8; 3]> + '_ {
        self.last.iter_mut().zip(values).zip(Controller::ALL).filter_map(|((last, value), c)| {
            if *last == Some(value) {
                return None;
            }
            *last = Some(value);
            Some([0xB0 | CHANNEL, cc(c), value])
        })
    }
}

impl Sender {
    /// [`Sender::changes`] while the engine has the controller slots assigned. While it has not (a
    /// card OS runs, or the V-Synth OS is starting again), nothing is sent and every value is
    /// forgotten, so the first block after the assignment sends all five. Allocation-free.
    pub fn follow(&mut self, assigned: bool, values: [u8; 5]) -> impl Iterator<Item = [u8; 3]> + '_ {
        if !assigned {
            self.reset();
        }
        self.changes(values).take(if assigned { Controller::ALL.len() } else { 0 })
    }
}

/// One step of a controller gesture, queued by the UI and applied through the host's `ParamSetter`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ControllerEdit {
    Begin(Controller),
    /// A normalized value, `0.0..=1.0`.
    Set(Controller, f32),
    End(Controller),
}

/// Apply the queued edits through the host, in order, and empty the queue.
pub(crate) fn apply(setter: &ParamSetter, params: &VxtParams, edits: &mut Vec<ControllerEdit>) {
    for edit in edits.drain(..) {
        match edit {
            ControllerEdit::Begin(c) => setter.begin_set_parameter(param(params, c)),
            ControllerEdit::Set(c, v) => setter.set_parameter_normalized(param(params, c), v),
            ControllerEdit::End(c) => setter.end_set_parameter(param(params, c)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_is_sent_while_unassigned_and_all_five_follow_the_assignment() {
        let mut sender = Sender::default();
        let v = [0, 0, 64, 64, 0];
        assert_eq!(sender.follow(true, v).count(), 5);
        assert_eq!(sender.follow(true, v).count(), 0);
        assert_eq!(sender.follow(false, v).count(), 0);
        assert_eq!(sender.follow(false, [1, 0, 64, 64, 0]).count(), 0);
        assert_eq!(sender.follow(true, [1, 0, 64, 64, 0]).count(), 5);
    }

    #[test]
    fn a_value_is_sent_once_until_it_changes() {
        let mut sender = Sender::default();
        let first: Vec<[u8; 3]> = sender.changes([0, 0, 64, 64, 0]).collect();
        assert_eq!(first.len(), 5);
        assert_eq!(sender.changes([0, 0, 64, 64, 0]).count(), 0);
        let changed: Vec<[u8; 3]> = sender.changes([0, 10, 64, 64, 0]).collect();
        assert_eq!(changed, vec![[0xB0 | CHANNEL, cc(Controller::C2), 10]]);
    }

    #[test]
    fn reset_resends_every_value() {
        let mut sender = Sender::default();
        assert_eq!(sender.changes([0, 0, 64, 64, 0]).count(), 5);
        sender.reset();
        assert_eq!(sender.changes([0, 0, 64, 64, 0]).count(), 5);
    }

    #[test]
    fn defaults_are_centre_for_the_pad() {
        for c in Controller::ALL {
            let p = int_param(c);
            let (_, default) = spec(c);
            assert_eq!(p.default_plain_value(), default, "{c:?}");
            assert_eq!(p.preview_plain(0.0), 0, "{c:?} range starts at 0");
            assert_eq!(p.preview_plain(1.0), 127, "{c:?} range ends at 127");
        }
        assert_eq!(int_param(Controller::PadX).default_plain_value(), 64);
        assert_eq!(int_param(Controller::PadY).default_plain_value(), 64);
        assert_eq!(int_param(Controller::C1).default_plain_value(), 0);
    }
}
