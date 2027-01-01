//! Random patch: the parameter table the roll and the diff writer walk, the seeded PRNG, the roll
//! and the diff writer that turns a target `SynthState` into the `DT1` messages that reach it.
//!
//! Every write goes through the page writers, so the bytes are the ones the pages send. Each table
//! entry names its safe range, its scope (zone or patch-wide) and its stage (switch, type or value);
//! writes go zone by zone (switches and types before values inside a zone), then patch-wide and FX.

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::cast_lossless,
    reason = "parameter values are small bounded integers and the roll works in f32 fractions of them"
)]

use vxt_engine::synth_state::{
    ANALOG_WAVES, CHORUS_TYPES, COSM_TYPES, CosmState, LFO_WAVES, MFX_TYPES, MOD_TYPES, MatrixField, OscState, REVERB_TYPES, STRUCTURES,
    SynthState, SysexImage, ZoneState, sysex_dt1,
};

use super::page_amp::{self, EnvSrc, LfoField, LfoSrc};
use super::page_filter;
use super::page_fx::{self, Field, Fx};
use super::page_matrix;
use super::page_osc::{self, Flag, ModParam, Param};
use super::NativeUiState;

/// The amount a roll starts at: 25 % (the slider's default and reset value).
pub(crate) const AMOUNT_DEFAULT: f32 = 0.25;

/// `SplitMix64`: a small, seedable generator for the roll (no external state, same seed same patch).
#[derive(Clone, Debug)]
pub(crate) struct Rng(u64);

impl Rng {
    pub(crate) const fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub(crate) fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// A uniform value in `[0, 1)` (24 bits of precision).
    pub(crate) fn unit(&mut self) -> f32 {
        (self.next_u64() >> 40) as f32 / (1_u32 << 24) as f32
    }

    /// A uniform index in `0..n` (`0` when `n` is `0`).
    pub(crate) fn pick(&mut self, n: usize) -> usize {
        if n == 0 { 0 } else { (self.next_u64() % n as u64) as usize }
    }
}

/// One `DT1` message of a diff: `zone` is `None` for patch-wide and FX parameters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Write {
    pub zone: Option<u8>,
    pub bytes: Vec<u8>,
}

/// The modulation sources a roll picks from: OFF, the MIDI controllers, bend and after-touch, the
/// pad, the beam, the knobs, velocity and key follow.
const ROLL_SOURCES: [u8; 14] = [0, 1, 96, 97, 98, 99, 100, 101, 103, 104, 105, 106, 107, 108];

/// Number of matrix destinations (`0..DESTINATIONS`, 0 is OFF).
const DESTINATIONS: usize = 79;

/// How a table entry is rolled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// A continuous value; `lo..=hi` is the safe range (already intersected with the safety limits).
    Cont { lo: i32, hi: i32 },
    /// An enumerated value `0..n`.
    Choice { n: usize },
    /// An on/off flag.
    Switch,
    /// Oscillator type: analog always, PCM only when the catalog has waves.
    OscType,
    /// PCM wave: one of the catalog's wave numbers.
    PcmWave,
    /// A COSM parameter; its kind depends on the COSM type (see [`cosm_kind`]).
    CosmParam { cosm2: bool, pidx: u8 },
    /// An MFX, chorus or reverb parameter: never rolled, only restored by UNDO (see [`UNDO_FX`]).
    UndoOnly,
    /// A matrix source: re-rolled with probability `amount / 2` to one of [`ROLL_SOURCES`]; a value
    /// outside the set is kept unless it is re-rolled.
    MatrixSource,
    /// A matrix sense of `slot`, towards its first or second destination; its range follows that
    /// destination (see [`sense_kind`]), so it is resolved from the state before it is rolled.
    MatrixSense { slot: u8, second: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scope {
    Zone,
    Patch,
}

/// Order inside a zone (and patch-wide): switches, then types, then values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Switch,
    Type,
    Value,
}

const STAGES: [Stage; 3] = [Stage::Switch, Stage::Type, Stage::Value];

/// One rollable parameter: how to read it, how to write it through its page, and its roll.
struct Entry {
    get: fn(&SynthState, u8) -> i32,
    set: fn(&mut NativeUiState, i32) -> Vec<u8>,
    kind: Kind,
    scope: Scope,
    stage: Stage,
}

impl Entry {
    const fn zone(stage: Stage, kind: Kind, get: fn(&SynthState, u8) -> i32, set: fn(&mut NativeUiState, i32) -> Vec<u8>) -> Self {
        Self { get, set, kind, scope: Scope::Zone, stage }
    }

    const fn patch(stage: Stage, kind: Kind, get: fn(&SynthState, u8) -> i32, set: fn(&mut NativeUiState, i32) -> Vec<u8>) -> Self {
        Self { get, set, kind, scope: Scope::Patch, stage }
    }
}

fn zone(s: &SynthState, z: u8) -> &ZoneState {
    &s.zones[usize::from(z)]
}

fn osc(s: &SynthState, z: u8, osc2: bool) -> &OscState {
    let zs = zone(s, z);
    if osc2 { &zs.osc2 } else { &zs.osc1 }
}

fn cosm(s: &SynthState, z: u8, cosm2: bool) -> &CosmState {
    let zs = zone(s, z);
    if cosm2 { &zs.cosm2 } else { &zs.cosm1 }
}

/// Oscillator parameter from the OSC page's own value and writer.
macro_rules! osc_value {
    ($o2:literal, $p:ident, $kind:expr) => {
        Entry::zone(
            Stage::Value,
            $kind,
            |s, z| page_osc::value(osc(s, z, $o2), Param::$p),
            |st, v| page_osc::write(st, $o2, Param::$p, v),
        )
    };
}

/// Oscillator pitch-envelope field (`EnvField::$f`, read from `pitch_adsr.$field`).
macro_rules! osc_env {
    ($o2:literal, $f:ident, $field:ident, $kind:expr) => {
        Entry::zone(
            Stage::Value,
            $kind,
            |s, z| i32::from(osc(s, z, $o2).pitch_adsr.$field),
            |st, v| page_osc::env_write(st, $o2, page_osc::EnvField::$f, v),
        )
    };
}

/// Oscillator LFO wave.
macro_rules! osc_lfo_wave {
    ($o2:literal) => {
        Entry::zone(
            Stage::Value,
            Kind::Choice { n: LFO_WAVES.len() },
            |s, z| i32::from(osc(s, z, $o2).lfo.wave),
            |st, v| page_osc::lfo_wave_write(st, $o2, v as u8),
        )
    };
}

/// COSM ADSR field (`page_amp::EnvField::$f`, read from `$env.$field`).
macro_rules! cosm_env {
    ($c2:literal, $f:ident, $field:ident) => {
        Entry::zone(
            Stage::Value,
            Kind::Cont { lo: 0, hi: 127 },
            |s, z| i32::from(cosm(s, z, $c2).env.$field),
            |st, v| page_amp::write_env(st, EnvSrc::Cosm { cosm2: $c2 }, page_amp::EnvField::$f, v),
        )
    };
}

/// COSM LFO field (wave, rate or delay) read from `cosm.lfo`.
macro_rules! cosm_lfo {
    ($c2:literal, $f:ident, $field:ident, $kind:expr) => {
        Entry::zone(
            Stage::Value,
            $kind,
            |s, z| i32::from(cosm(s, z, $c2).lfo.$field),
            |st, v| page_amp::write_lfo(st, LfoSrc::Cosm { cosm2: $c2 }, LfoField::$f, v),
        )
    };
}

/// One MFX, chorus or reverb parameter slot `$i` of `$arr`, written through the FX page.
macro_rules! fx_param {
    ($fx:ident, $arr:ident, $i:literal) => {
        Entry::patch(
            Stage::Value,
            Kind::UndoOnly,
            |s, _| i32::from(s.$arr[$i]),
            |st, v| page_fx::write_fx(st, Fx::$fx, Field::Param($i), v),
        )
    };
}

/// The FX parameters that UNDO restores after the FX types, and that a roll never touches. The
/// firmware may reset them when an effect's type changes, so a snapshot must write them back.
static UNDO_FX: &[Entry] = &[
    fx_param!(Mfx, mfx_params, 0),
    fx_param!(Mfx, mfx_params, 1),
    fx_param!(Mfx, mfx_params, 2),
    fx_param!(Mfx, mfx_params, 3),
    fx_param!(Mfx, mfx_params, 4),
    fx_param!(Mfx, mfx_params, 5),
    fx_param!(Mfx, mfx_params, 6),
    fx_param!(Mfx, mfx_params, 7),
    fx_param!(Mfx, mfx_params, 8),
    fx_param!(Mfx, mfx_params, 9),
    fx_param!(Mfx, mfx_params, 10),
    fx_param!(Mfx, mfx_params, 11),
    fx_param!(Mfx, mfx_params, 12),
    fx_param!(Mfx, mfx_params, 13),
    fx_param!(Mfx, mfx_params, 14),
    fx_param!(Mfx, mfx_params, 15),
    fx_param!(Chorus, cho_params, 0),
    fx_param!(Chorus, cho_params, 1),
    fx_param!(Chorus, cho_params, 2),
    fx_param!(Chorus, cho_params, 3),
    fx_param!(Chorus, cho_params, 4),
    fx_param!(Chorus, cho_params, 5),
    fx_param!(Chorus, cho_params, 6),
    fx_param!(Chorus, cho_params, 7),
    fx_param!(Reverb, rev_params, 0),
    fx_param!(Reverb, rev_params, 1),
    fx_param!(Reverb, rev_params, 2),
    fx_param!(Reverb, rev_params, 3),
    fx_param!(Reverb, rev_params, 4),
    fx_param!(Reverb, rev_params, 5),
    fx_param!(Reverb, rev_params, 6),
    fx_param!(Reverb, rev_params, 7),
];

/// One COSM parameter slot; its range is looked up from the FILTER page's spec for the current type.
macro_rules! cosm_param {
    ($c2:literal, $p:literal) => {
        Entry::zone(
            Stage::Value,
            Kind::CosmParam { cosm2: $c2, pidx: $p },
            |s, z| i32::from(cosm(s, z, $c2).params[$p]),
            |st, v| page_filter::write_cosm_param(st, $c2, $p, v),
        )
    };
}

/// One modulation matrix field of slot `$k`: `$field` names its [`MatrixField`], `$stage` and `$kind`
/// its roll, and `$get` the `SynthState::matrix` member it reads. The page writer clamps and returns the `DT1`.
macro_rules! matrix_entry {
    ($k:literal, $field:ident, $stage:ident, $kind:expr, $get:ident) => {
        Entry::patch(
            Stage::$stage,
            $kind,
            |s, _| i32::from(s.matrix[$k].$get),
            |st, v| page_matrix::write(st, $k, MatrixField::$field, v),
        )
    };
}

/// Every rollable parameter. Ranges are the page's own (`page_osc::spec`, `page_amp`, `page_filter`
/// and `page_fx` rings), narrowed to the safety limits where the brief sets one.
static TABLE: &[Entry] = &[
    // ---- zone switches
    Entry::zone(Stage::Switch, Kind::Switch, |s, z| i32::from(osc(s, z, false).sw), |st, v| page_osc::switch_write(st, false, v != 0)),
    Entry::zone(Stage::Switch, Kind::Switch, |s, z| i32::from(osc(s, z, true).sw), |st, v| page_osc::switch_write(st, true, v != 0)),
    Entry::zone(Stage::Switch, Kind::Switch, |s, z| i32::from(osc(s, z, false).lfo.key_sync), |st, v| {
        page_osc::lfo_sync_write(st, false, v != 0)
    }),
    Entry::zone(Stage::Switch, Kind::Switch, |s, z| i32::from(osc(s, z, true).lfo.key_sync), |st, v| {
        page_osc::lfo_sync_write(st, true, v != 0)
    }),
    Entry::zone(Stage::Switch, Kind::Switch, |s, z| i32::from(osc(s, z, false).vari_sw), |st, v| {
        page_osc::flag_write(st, false, Flag::Vari, v != 0)
    }),
    Entry::zone(Stage::Switch, Kind::Switch, |s, z| i32::from(osc(s, z, false).tempo_sync), |st, v| {
        page_osc::flag_write(st, false, Flag::Tempo, v != 0)
    }),
    Entry::zone(Stage::Switch, Kind::Switch, |s, z| i32::from(osc(s, z, false).robot), |st, v| {
        page_osc::flag_write(st, false, Flag::Robot, v != 0)
    }),
    Entry::zone(Stage::Switch, Kind::Switch, |s, z| i32::from(osc(s, z, true).vari_sw), |st, v| {
        page_osc::flag_write(st, true, Flag::Vari, v != 0)
    }),
    Entry::zone(Stage::Switch, Kind::Switch, |s, z| i32::from(osc(s, z, true).tempo_sync), |st, v| {
        page_osc::flag_write(st, true, Flag::Tempo, v != 0)
    }),
    Entry::zone(Stage::Switch, Kind::Switch, |s, z| i32::from(osc(s, z, true).robot), |st, v| {
        page_osc::flag_write(st, true, Flag::Robot, v != 0)
    }),
    Entry::zone(Stage::Switch, Kind::Switch, |s, z| i32::from(zone(s, z).mod_sw), |st, v| page_osc::mod_switch_write(st, v != 0)),
    Entry::zone(Stage::Switch, Kind::Switch, |s, z| i32::from(zone(s, z).tva_lfo.key_sync), |st, v| {
        page_amp::write_lfo(st, LfoSrc::Tva, LfoField::KeySync, v)
    }),
    Entry::zone(Stage::Switch, Kind::Switch, |s, z| i32::from(cosm(s, z, false).sw), |st, v| page_filter::write_cosm_sw(st, false, v != 0)),
    Entry::zone(Stage::Switch, Kind::Switch, |s, z| i32::from(cosm(s, z, true).sw), |st, v| page_filter::write_cosm_sw(st, true, v != 0)),
    Entry::zone(Stage::Switch, Kind::Switch, |s, z| i32::from(cosm(s, z, false).lfo.key_sync), |st, v| {
        page_amp::write_lfo(st, LfoSrc::Cosm { cosm2: false }, LfoField::KeySync, v)
    }),
    Entry::zone(Stage::Switch, Kind::Switch, |s, z| i32::from(cosm(s, z, true).lfo.key_sync), |st, v| {
        page_amp::write_lfo(st, LfoSrc::Cosm { cosm2: true }, LfoField::KeySync, v)
    }),
    // ---- zone types
    Entry::zone(Stage::Type, Kind::OscType, |s, z| i32::from(osc(s, z, false).osc_type), |st, v| page_osc::type_write(st, false, v as u8)),
    Entry::zone(Stage::Type, Kind::OscType, |s, z| i32::from(osc(s, z, true).osc_type), |st, v| page_osc::type_write(st, true, v as u8)),
    Entry::zone(Stage::Type, Kind::Choice { n: ANALOG_WAVES.len() }, |s, z| i32::from(osc(s, z, false).ana_wave), |st, v| {
        page_osc::ana_wave_write(st, false, v as u8)
    }),
    Entry::zone(Stage::Type, Kind::Choice { n: ANALOG_WAVES.len() }, |s, z| i32::from(osc(s, z, true).ana_wave), |st, v| {
        page_osc::ana_wave_write(st, true, v as u8)
    }),
    Entry::zone(Stage::Type, Kind::PcmWave, |s, z| i32::from(osc(s, z, false).wave_num), |st, v| page_osc::pcm_wave_write(st, false, v as u16)),
    Entry::zone(Stage::Type, Kind::PcmWave, |s, z| i32::from(osc(s, z, true).wave_num), |st, v| page_osc::pcm_wave_write(st, true, v as u16)),
    Entry::zone(Stage::Type, Kind::Choice { n: MOD_TYPES.len() }, |s, z| i32::from(zone(s, z).mod_type), |st, v| {
        page_osc::mod_type_write(st, v as u8)
    }),
    Entry::zone(Stage::Type, Kind::Choice { n: STRUCTURES.len() }, |s, z| i32::from(zone(s, z).structure), |st, v| {
        page_osc::structure_write(st, v as u8)
    }),
    Entry::zone(Stage::Type, Kind::Choice { n: COSM_TYPES.len() }, |s, z| i32::from(cosm(s, z, false).cosm_type), |st, v| {
        page_filter::write_cosm_type_only(st, false, v as u8)
    }),
    Entry::zone(Stage::Type, Kind::Choice { n: COSM_TYPES.len() }, |s, z| i32::from(cosm(s, z, true).cosm_type), |st, v| {
        page_filter::write_cosm_type_only(st, true, v as u8)
    }),
    // ---- zone values: oscillator 1 and 2 (the OSC page's rings, LFO and pitch envelope)
    osc_value!(false, Coarse, Kind::Cont { lo: -48, hi: 48 }),
    osc_value!(false, Fine, Kind::Cont { lo: -50, hi: 50 }),
    osc_value!(false, Pitch, Kind::Cont { lo: -63, hi: 63 }),
    osc_value!(false, Level, Kind::Cont { lo: 64, hi: 127 }),
    osc_value!(false, Pw, Kind::Cont { lo: -63, hi: 63 }),
    osc_value!(false, Fat, Kind::Cont { lo: 0, hi: 127 }),
    osc_value!(false, Detune, Kind::Cont { lo: -63, hi: 63 }),
    osc_value!(false, Impact, Kind::Cont { lo: 0, hi: 40 }),
    osc_value!(false, SubLvl, Kind::Cont { lo: 0, hi: 127 }),
    osc_value!(false, SubOct, Kind::Choice { n: 4 }),
    osc_value!(false, Time, Kind::Cont { lo: -63, hi: 63 }),
    osc_value!(false, Formant, Kind::Cont { lo: -63, hi: 63 }),
    osc_value!(false, PitchLfo, Kind::Cont { lo: -63, hi: 63 }),
    osc_value!(false, PitchEnv, Kind::Cont { lo: -63, hi: 63 }),
    osc_value!(false, PwLfo, Kind::Cont { lo: -63, hi: 63 }),
    osc_value!(false, PwEnv, Kind::Cont { lo: -63, hi: 63 }),
    osc_value!(false, TimeLfo, Kind::Cont { lo: -63, hi: 63 }),
    osc_value!(false, TimeEnv, Kind::Cont { lo: -63, hi: 63 }),
    osc_value!(false, FormantLfo, Kind::Cont { lo: -63, hi: 63 }),
    osc_value!(false, FormantEnv, Kind::Cont { lo: -63, hi: 63 }),
    osc_value!(false, LfoRate, Kind::Cont { lo: 0, hi: 127 }),
    osc_value!(false, LfoDelay, Kind::Cont { lo: 0, hi: 127 }),
    osc_lfo_wave!(false),
    osc_env!(false, Attack, attack, Kind::Cont { lo: 0, hi: 127 }),
    osc_env!(false, Decay, decay, Kind::Cont { lo: 0, hi: 127 }),
    osc_env!(false, Sustain, sustain, Kind::Cont { lo: 0, hi: 127 }),
    osc_env!(false, Release, release, Kind::Cont { lo: 0, hi: 127 }),
    osc_value!(true, Coarse, Kind::Cont { lo: -48, hi: 48 }),
    osc_value!(true, Fine, Kind::Cont { lo: -50, hi: 50 }),
    osc_value!(true, Pitch, Kind::Cont { lo: -63, hi: 63 }),
    osc_value!(true, Level, Kind::Cont { lo: 64, hi: 127 }),
    osc_value!(true, Pw, Kind::Cont { lo: -63, hi: 63 }),
    osc_value!(true, Fat, Kind::Cont { lo: 0, hi: 127 }),
    osc_value!(true, Detune, Kind::Cont { lo: -63, hi: 63 }),
    osc_value!(true, Impact, Kind::Cont { lo: 0, hi: 40 }),
    osc_value!(true, SubLvl, Kind::Cont { lo: 0, hi: 127 }),
    osc_value!(true, SubOct, Kind::Choice { n: 4 }),
    osc_value!(true, Time, Kind::Cont { lo: -63, hi: 63 }),
    osc_value!(true, Formant, Kind::Cont { lo: -63, hi: 63 }),
    osc_value!(true, PitchLfo, Kind::Cont { lo: -63, hi: 63 }),
    osc_value!(true, PitchEnv, Kind::Cont { lo: -63, hi: 63 }),
    osc_value!(true, PwLfo, Kind::Cont { lo: -63, hi: 63 }),
    osc_value!(true, PwEnv, Kind::Cont { lo: -63, hi: 63 }),
    osc_value!(true, TimeLfo, Kind::Cont { lo: -63, hi: 63 }),
    osc_value!(true, TimeEnv, Kind::Cont { lo: -63, hi: 63 }),
    osc_value!(true, FormantLfo, Kind::Cont { lo: -63, hi: 63 }),
    osc_value!(true, FormantEnv, Kind::Cont { lo: -63, hi: 63 }),
    osc_value!(true, LfoRate, Kind::Cont { lo: 0, hi: 127 }),
    osc_value!(true, LfoDelay, Kind::Cont { lo: 0, hi: 127 }),
    osc_lfo_wave!(true),
    osc_env!(true, Attack, attack, Kind::Cont { lo: 0, hi: 127 }),
    osc_env!(true, Decay, decay, Kind::Cont { lo: 0, hi: 127 }),
    osc_env!(true, Sustain, sustain, Kind::Cont { lo: 0, hi: 127 }),
    osc_env!(true, Release, release, Kind::Cont { lo: 0, hi: 127 }),
    // ---- zone values: MOD block (the modulator's levels and envelope; patch tuning is never rolled)
    Entry::zone(Stage::Value, Kind::Cont { lo: 0, hi: 127 }, |s, z| i32::from(zone(s, z).mod_orig_lvl), |st, v| {
        page_osc::mod_write(st, ModParam::OrigLevel, v)
    }),
    Entry::zone(Stage::Value, Kind::Cont { lo: 0, hi: 127 }, |s, z| i32::from(zone(s, z).mod_atk), |st, v| {
        page_osc::mod_write(st, ModParam::EnvAttack, v)
    }),
    Entry::zone(Stage::Value, Kind::Cont { lo: 0, hi: 127 }, |s, z| i32::from(zone(s, z).mod_rel), |st, v| {
        page_osc::mod_write(st, ModParam::EnvRelease, v)
    }),
    // ---- zone values: TVA (level, pan, LFO depth, envelope, LFO and sends)
    Entry::zone(Stage::Value, Kind::Cont { lo: 64, hi: 127 }, |s, z| i32::from(zone(s, z).tva_level), page_amp::level_write),
    Entry::zone(Stage::Value, Kind::Cont { lo: 0, hi: 127 }, |s, z| i32::from(zone(s, z).tva_pan), page_amp::pan_write),
    Entry::zone(Stage::Value, Kind::Cont { lo: -63, hi: 63 }, |s, z| i32::from(zone(s, z).tva_lvl_lfo), page_amp::lvl_lfo_write),
    Entry::zone(Stage::Value, Kind::Cont { lo: 0, hi: 100 }, |s, z| i32::from(zone(s, z).tva_env.attack), |st, v| {
        page_amp::write_env(st, EnvSrc::Tva, page_amp::EnvField::Attack, v)
    }),
    Entry::zone(Stage::Value, Kind::Cont { lo: 0, hi: 127 }, |s, z| i32::from(zone(s, z).tva_env.decay), |st, v| {
        page_amp::write_env(st, EnvSrc::Tva, page_amp::EnvField::Decay, v)
    }),
    Entry::zone(Stage::Value, Kind::Cont { lo: 0, hi: 127 }, |s, z| i32::from(zone(s, z).tva_env.sustain), |st, v| {
        page_amp::write_env(st, EnvSrc::Tva, page_amp::EnvField::Sustain, v)
    }),
    Entry::zone(Stage::Value, Kind::Cont { lo: 0, hi: 127 }, |s, z| i32::from(zone(s, z).tva_env.release), |st, v| {
        page_amp::write_env(st, EnvSrc::Tva, page_amp::EnvField::Release, v)
    }),
    Entry::zone(Stage::Value, Kind::Choice { n: LFO_WAVES.len() }, |s, z| i32::from(zone(s, z).tva_lfo.wave), |st, v| {
        page_amp::write_lfo(st, LfoSrc::Tva, LfoField::Wave, v)
    }),
    Entry::zone(Stage::Value, Kind::Cont { lo: 0, hi: 127 }, |s, z| i32::from(zone(s, z).tva_lfo.rate), |st, v| {
        page_amp::write_lfo(st, LfoSrc::Tva, LfoField::Rate, v)
    }),
    Entry::zone(Stage::Value, Kind::Cont { lo: 0, hi: 127 }, |s, z| i32::from(zone(s, z).tva_lfo.delay), |st, v| {
        page_amp::write_lfo(st, LfoSrc::Tva, LfoField::Delay, v)
    }),
    Entry::zone(Stage::Value, Kind::Cont { lo: 0, hi: 127 }, |s, z| i32::from(zone(s, z).mfx_send), |st, v| {
        page_amp::zone_send_write(st, 0x0D, v)
    }),
    Entry::zone(Stage::Value, Kind::Cont { lo: 0, hi: 127 }, |s, z| i32::from(zone(s, z).cho_send), |st, v| {
        page_amp::zone_send_write(st, 0x0E, v)
    }),
    Entry::zone(Stage::Value, Kind::Cont { lo: 0, hi: 127 }, |s, z| i32::from(zone(s, z).rev_send), |st, v| {
        page_amp::zone_send_write(st, 0x0F, v)
    }),
    // ---- zone values: COSM 1 and 2 (envelope, LFO, and the parameters of types with a FILTER spec)
    cosm_env!(false, Attack, attack),
    cosm_env!(false, Decay, decay),
    cosm_env!(false, Sustain, sustain),
    cosm_env!(false, Release, release),
    cosm_lfo!(false, Wave, wave, Kind::Choice { n: LFO_WAVES.len() }),
    cosm_lfo!(false, Rate, rate, Kind::Cont { lo: 0, hi: 127 }),
    cosm_lfo!(false, Delay, delay, Kind::Cont { lo: 0, hi: 127 }),
    cosm_param!(false, 0),
    cosm_param!(false, 1),
    cosm_param!(false, 2),
    cosm_param!(false, 3),
    cosm_param!(false, 4),
    cosm_param!(false, 5),
    cosm_param!(false, 6),
    cosm_param!(false, 7),
    cosm_param!(false, 8),
    cosm_param!(false, 9),
    cosm_param!(false, 10),
    cosm_param!(false, 11),
    cosm_param!(false, 12),
    cosm_param!(false, 13),
    cosm_param!(false, 14),
    cosm_param!(false, 15),
    cosm_env!(true, Attack, attack),
    cosm_env!(true, Decay, decay),
    cosm_env!(true, Sustain, sustain),
    cosm_env!(true, Release, release),
    cosm_lfo!(true, Wave, wave, Kind::Choice { n: LFO_WAVES.len() }),
    cosm_lfo!(true, Rate, rate, Kind::Cont { lo: 0, hi: 127 }),
    cosm_lfo!(true, Delay, delay, Kind::Cont { lo: 0, hi: 127 }),
    cosm_param!(true, 0),
    cosm_param!(true, 1),
    cosm_param!(true, 2),
    cosm_param!(true, 3),
    cosm_param!(true, 4),
    cosm_param!(true, 5),
    cosm_param!(true, 6),
    cosm_param!(true, 7),
    cosm_param!(true, 8),
    cosm_param!(true, 9),
    cosm_param!(true, 10),
    cosm_param!(true, 11),
    cosm_param!(true, 12),
    cosm_param!(true, 13),
    cosm_param!(true, 14),
    cosm_param!(true, 15),
    // ---- patch-wide switches, types and values: MFX, CHORUS, REVERB and the mono/poly choice
    Entry::patch(Stage::Switch, Kind::Switch, |s, _| i32::from(s.mfx_sw), |st, v| page_fx::write_fx(st, Fx::Mfx, Field::Switch, v)),
    Entry::patch(Stage::Switch, Kind::Switch, |s, _| i32::from(s.cho_sw), |st, v| page_fx::write_fx(st, Fx::Chorus, Field::Switch, v)),
    Entry::patch(Stage::Switch, Kind::Switch, |s, _| i32::from(s.rev_sw), |st, v| page_fx::write_fx(st, Fx::Reverb, Field::Switch, v)),
    Entry::patch(Stage::Type, Kind::Choice { n: 2 }, |s, _| i32::from(s.mono_poly), |st, v| page_osc::mono_poly_write(st, v as u8)),
    Entry::patch(Stage::Type, Kind::Choice { n: MFX_TYPES.len() }, |s, _| i32::from(s.mfx_type), |st, v| {
        page_fx::write_fx(st, Fx::Mfx, Field::Type, v)
    }),
    Entry::patch(Stage::Type, Kind::Choice { n: CHORUS_TYPES.len() }, |s, _| i32::from(s.cho_type), |st, v| {
        page_fx::write_fx(st, Fx::Chorus, Field::Type, v)
    }),
    Entry::patch(Stage::Type, Kind::Choice { n: REVERB_TYPES.len() }, |s, _| i32::from(s.rev_type), |st, v| {
        page_fx::write_fx(st, Fx::Reverb, Field::Type, v)
    }),
    Entry::patch(Stage::Value, Kind::Cont { lo: 64, hi: 127 }, |s, _| i32::from(s.mfx_level), |st, v| {
        page_fx::write_fx(st, Fx::Mfx, Field::Level, v)
    }),
    Entry::patch(Stage::Value, Kind::Cont { lo: 64, hi: 127 }, |s, _| i32::from(s.cho_level), |st, v| {
        page_fx::write_fx(st, Fx::Chorus, Field::Level, v)
    }),
    Entry::patch(Stage::Value, Kind::Cont { lo: 64, hi: 127 }, |s, _| i32::from(s.rev_level), |st, v| {
        page_fx::write_fx(st, Fx::Reverb, Field::Level, v)
    }),
    Entry::patch(Stage::Value, Kind::Cont { lo: 0, hi: 127 }, |s, _| i32::from(s.mfx_cho_send), |st, v| {
        page_fx::write_fx(st, Fx::Mfx, Field::ChoSend, v)
    }),
    Entry::patch(Stage::Value, Kind::Cont { lo: 0, hi: 127 }, |s, _| i32::from(s.mfx_rev_send), |st, v| {
        page_fx::write_fx(st, Fx::Mfx, Field::RevSend, v)
    }),
    Entry::patch(Stage::Value, Kind::Cont { lo: 0, hi: 127 }, |s, _| i32::from(s.cho_rev_send), |st, v| {
        page_fx::write_fx(st, Fx::Chorus, Field::RevSend, v)
    }),
    // ---- patch-wide: the eight modulation matrix slots (source and destinations at the type stage,
    // senses at the value stage, after the destination they follow)
    matrix_entry!(0, Source, Type, Kind::MatrixSource, source),
    matrix_entry!(0, Dest1, Type, Kind::Choice { n: DESTINATIONS }, dest1),
    matrix_entry!(0, Sens1, Value, Kind::MatrixSense { slot: 0, second: false }, sens1),
    matrix_entry!(0, Dest2, Type, Kind::Choice { n: DESTINATIONS }, dest2),
    matrix_entry!(0, Sens2, Value, Kind::MatrixSense { slot: 0, second: true }, sens2),
    matrix_entry!(1, Source, Type, Kind::MatrixSource, source),
    matrix_entry!(1, Dest1, Type, Kind::Choice { n: DESTINATIONS }, dest1),
    matrix_entry!(1, Sens1, Value, Kind::MatrixSense { slot: 1, second: false }, sens1),
    matrix_entry!(1, Dest2, Type, Kind::Choice { n: DESTINATIONS }, dest2),
    matrix_entry!(1, Sens2, Value, Kind::MatrixSense { slot: 1, second: true }, sens2),
    matrix_entry!(2, Source, Type, Kind::MatrixSource, source),
    matrix_entry!(2, Dest1, Type, Kind::Choice { n: DESTINATIONS }, dest1),
    matrix_entry!(2, Sens1, Value, Kind::MatrixSense { slot: 2, second: false }, sens1),
    matrix_entry!(2, Dest2, Type, Kind::Choice { n: DESTINATIONS }, dest2),
    matrix_entry!(2, Sens2, Value, Kind::MatrixSense { slot: 2, second: true }, sens2),
    matrix_entry!(3, Source, Type, Kind::MatrixSource, source),
    matrix_entry!(3, Dest1, Type, Kind::Choice { n: DESTINATIONS }, dest1),
    matrix_entry!(3, Sens1, Value, Kind::MatrixSense { slot: 3, second: false }, sens1),
    matrix_entry!(3, Dest2, Type, Kind::Choice { n: DESTINATIONS }, dest2),
    matrix_entry!(3, Sens2, Value, Kind::MatrixSense { slot: 3, second: true }, sens2),
    matrix_entry!(4, Source, Type, Kind::MatrixSource, source),
    matrix_entry!(4, Dest1, Type, Kind::Choice { n: DESTINATIONS }, dest1),
    matrix_entry!(4, Sens1, Value, Kind::MatrixSense { slot: 4, second: false }, sens1),
    matrix_entry!(4, Dest2, Type, Kind::Choice { n: DESTINATIONS }, dest2),
    matrix_entry!(4, Sens2, Value, Kind::MatrixSense { slot: 4, second: true }, sens2),
    matrix_entry!(5, Source, Type, Kind::MatrixSource, source),
    matrix_entry!(5, Dest1, Type, Kind::Choice { n: DESTINATIONS }, dest1),
    matrix_entry!(5, Sens1, Value, Kind::MatrixSense { slot: 5, second: false }, sens1),
    matrix_entry!(5, Dest2, Type, Kind::Choice { n: DESTINATIONS }, dest2),
    matrix_entry!(5, Sens2, Value, Kind::MatrixSense { slot: 5, second: true }, sens2),
    matrix_entry!(6, Source, Type, Kind::MatrixSource, source),
    matrix_entry!(6, Dest1, Type, Kind::Choice { n: DESTINATIONS }, dest1),
    matrix_entry!(6, Sens1, Value, Kind::MatrixSense { slot: 6, second: false }, sens1),
    matrix_entry!(6, Dest2, Type, Kind::Choice { n: DESTINATIONS }, dest2),
    matrix_entry!(6, Sens2, Value, Kind::MatrixSense { slot: 6, second: true }, sens2),
    matrix_entry!(7, Source, Type, Kind::MatrixSource, source),
    matrix_entry!(7, Dest1, Type, Kind::Choice { n: DESTINATIONS }, dest1),
    matrix_entry!(7, Sens1, Value, Kind::MatrixSense { slot: 7, second: false }, sens1),
    matrix_entry!(7, Dest2, Type, Kind::Choice { n: DESTINATIONS }, dest2),
    matrix_entry!(7, Sens2, Value, Kind::MatrixSense { slot: 7, second: true }, sens2),
];

/// The range of a matrix sense towards destination `dest`: level destinations keep `-31..=63`,
/// pitch destinations `-12..=12`, and the others take the whole `-63..=63`.
fn sense_kind(dest: u8) -> Kind {
    let (lo, hi) = match dest {
        d if super::matrix_labels::LEVEL_DESTS.contains(&d) => (-31, 63),
        d if super::matrix_labels::PITCH_DESTS.contains(&d) => (-12, 12),
        _ => (-63, 63),
    };
    Kind::Cont { lo, hi }
}

/// The kind of a COSM parameter for the type the COSM has now, or `None` for slots the FILTER page
/// does not name (the generic `PARAM n` banks), which the roll leaves alone.
fn cosm_kind(s: &SynthState, z: u8, cosm2: bool, pidx: u8) -> Option<Kind> {
    let c = cosm(s, z, cosm2);
    let t = c.cosm_type;
    let &(_, label, lo, hi, _) = page_filter::cosm_param_specs(t).iter().find(|spec| spec.0 == usize::from(pidx))?;
    if label.starts_with("PARAM ") {
        return None;
    }
    if ["MODE", "TYPE", "OCTAVE", "RATIO"].iter().any(|word| label.contains(word)) {
        return Some(Kind::Choice { n: (hi + 1) as usize });
    }
    // The ranges that keep the sound audible: no closed filter, no level or width near 0, no envelope
    // that shuts the filter, and a resonance short of self-oscillation.
    let (lo, hi) = match label {
        "CUTOFF" | "FLT1 CUT" | "FLT2 CUT" | "LPF" | "FILTER" => (lo.max(20), hi),
        "RESONANCE" => (lo, hi.min(100)),
        "LEVEL" => (lo.max(64), hi),
        "WIDTH" => (lo.max(32), hi),
        "HPF" => (lo, hi.min(64)),
        "HPF ENV" => (lo, hi.min(20)),
        "ENV DEPTH" | "DYN ENV" if t != 10 => (lo.max(-20), hi),
        _ => (lo, hi),
    };
    Some(Kind::Cont { lo, hi })
}

/// Turn a table kind into the concrete kind for `state` (only COSM parameters depend on the state).
fn resolve(kind: Kind, s: &SynthState, z: u8) -> Option<Kind> {
    match kind {
        Kind::CosmParam { cosm2, pidx } => cosm_kind(s, z, cosm2, pidx),
        Kind::MatrixSense { slot, second } => {
            let m = s.matrix[usize::from(slot)];
            Some(sense_kind(if second { m.dest2 } else { m.dest1 }))
        }
        other => Some(other),
    }
}

/// An enumerated value: re-rolled with probability `amount / 2`, always replaced when out of range.
fn choice(n: usize, cur: i32, amount: f32, rng: &mut Rng) -> Option<i32> {
    let n = n.max(1);
    let out_of_set = cur < 0 || cur as usize >= n;
    if rng.unit() < amount * 0.5 || out_of_set { Some(rng.pick(n) as i32) } else { None }
}

/// What the roll gives one value: `Some` for a new value (or a repair), `None` to keep it.
fn next_value(kind: Kind, cur: i32, amount: f32, rng: &mut Rng, waves: &[u16]) -> Option<i32> {
    match kind {
        Kind::Cont { lo, hi } => {
            let target = lo + rng.pick((hi - lo + 1) as usize) as i32;
            let moved = (cur as f32 + amount * (target - cur) as f32).round() as i32;
            Some(moved.clamp(lo, hi))
        }
        Kind::Choice { n } => choice(n, cur, amount, rng),
        Kind::MatrixSource => (rng.unit() < amount * 0.5).then(|| i32::from(ROLL_SOURCES[rng.pick(ROLL_SOURCES.len())])),
        Kind::Switch => (rng.unit() < amount * 0.5).then(|| rng.pick(2) as i32),
        // With no PCM waves to choose from, the oscillator keeps its type: PCM stays PCM.
        Kind::OscType => {
            if waves.is_empty() { None } else { choice(2, cur, amount, rng) }
        }
        Kind::PcmWave => {
            if waves.is_empty() {
                return None;
            }
            let valid = u16::try_from(cur).is_ok_and(|w| waves.contains(&w));
            if rng.unit() < amount * 0.5 || !valid { Some(i32::from(waves[rng.pick(waves.len())])) } else { None }
        }
        // Resolved to a concrete kind by the caller before this point; UNDO-only values are not rolled.
        Kind::CosmParam { .. } | Kind::UndoOnly | Kind::MatrixSense { .. } => None,
    }
}

/// Roll one table entry at zone `z` (or patch-wide when `z` is 0) of `ui`'s scratch copy.
fn roll_entry(ui: &mut NativeUiState, e: &Entry, z: u8, amount: f32, rng: &mut Rng, waves: &[u16]) {
    let Some(kind) = resolve(e.kind, &ui.local, z) else { return };
    let cur = (e.get)(&ui.local, z);
    if let Some(v) = next_value(kind, cur, amount, rng, waves)
        && v != cur
    {
        (e.set)(ui, v);
    }
}

/// A `NativeUiState` whose local copy is `s`, for running the page writers without a screen.
fn scratch(s: &SynthState) -> NativeUiState {
    NativeUiState { local: s.clone(), ..NativeUiState::default() }
}

/// Roll a random patch from `current`: each continuous value moves `amount` of the way towards a
/// uniform draw over its safe range, enumerated values are re-rolled with probability `amount / 2`,
/// and the safety rules always hold afterwards. `amount == 0.0` returns `current` unchanged.
/// `waves` are the catalog's PCM wave numbers; with none, no PCM wave is rolled and no oscillator
/// becomes PCM.
pub(crate) fn roll(current: &SynthState, amount: f32, rng: &mut Rng, waves: &[u16]) -> SynthState {
    if amount.is_nan() || amount <= 0.0 {
        return current.clone();
    }
    let amount = amount.min(1.0);
    let mut ui = scratch(current);
    for z in 0..16_u8 {
        ui.active_zone = z;
        for stage in STAGES {
            for e in TABLE.iter().filter(|e| e.scope == Scope::Zone && e.stage == stage) {
                roll_entry(&mut ui, e, z, amount, rng, waves);
            }
            // A COSM type that changed starts from its own values: the old type's can silence it.
            if stage == Stage::Type {
                for cosm2 in [false, true] {
                    if cosm(&ui.local, z, cosm2).cosm_type != cosm(current, z, cosm2).cosm_type {
                        page_filter::load_start_values(&mut ui, cosm2);
                    }
                }
            }
        }
        // At least one oscillator sounds.
        let zs = &ui.local.zones[usize::from(z)];
        if !zs.osc1.sw && !zs.osc2.sw {
            page_osc::switch_write(&mut ui, false, true);
        }
    }
    ui.active_zone = 0;
    for stage in STAGES {
        for e in TABLE.iter().filter(|e| e.scope == Scope::Patch && e.stage == stage) {
            roll_entry(&mut ui, e, 0, amount, rng, waves);
        }
    }
    ui.local
}

/// The `DT1` messages that take `state.local` to `target` on every table field, in write order
/// (zones 0..15, each switches, then types, then values; then patch-wide and FX). Only fields that
/// differ are sent. `undo` also covers the FX parameters, which only UNDO writes; they come after
/// the FX types. `state.active_zone` is restored afterwards.
pub(crate) fn diff_writes(state: &mut NativeUiState, target: &SynthState, undo: bool) -> Vec<Write> {
    field_writes(state, target, undo, true)
}

/// The same messages as [`diff_writes`] for every table field, changed or not.
pub(crate) fn table_writes(state: &mut NativeUiState, target: &SynthState, undo: bool) -> Vec<Write> {
    field_writes(state, target, undo, false)
}

fn field_writes(state: &mut NativeUiState, target: &SynthState, undo: bool, changed_only: bool) -> Vec<Write> {
    let saved = state.active_zone;
    let mut writes = Vec::new();
    for z in 0..16_u8 {
        state.active_zone = z;
        for stage in STAGES {
            for e in TABLE.iter().filter(|e| e.scope == Scope::Zone && e.stage == stage) {
                let want = (e.get)(target, z);
                if !changed_only || (e.get)(&state.local, z) != want {
                    writes.push(Write { zone: Some(z), bytes: (e.set)(state, want) });
                }
            }
        }
    }
    state.active_zone = 0;
    let fx = if undo { UNDO_FX } else { &[] };
    for stage in STAGES {
        for e in TABLE.iter().chain(fx).filter(|e| e.scope == Scope::Patch && e.stage == stage) {
            let want = (e.get)(target, 0);
            if !changed_only || (e.get)(&state.local, 0) != want {
                writes.push(Write { zone: None, bytes: (e.set)(state, want) });
            }
        }
    }
    state.active_zone = saved;
    writes
}

/// The messages a roll or an UNDO sends to take `state.local` to `target`: [`diff_writes`], with the
/// gaps between them filled from [`fill_image`] (see [`coalesce`]). Reads the image before the diff
/// moves `state.local` on.
pub(crate) fn run_messages(state: &mut NativeUiState, target: &SynthState, undo: bool) -> Vec<Write> {
    let fill = fill_image(state, target, undo);
    coalesce(diff_writes(state, target, undo), &fill)
}

/// The image the gaps are filled from: the plugin's image of the synth, with every table byte of
/// `target` written over it. The plugin's local state can hold an edit the engine has not reported
/// yet, so its image can be older than the table: the target's own bytes must win, or a filled gap
/// would write back an older value of a field the table knows.
fn fill_image(state: &NativeUiState, target: &SynthState, undo: bool) -> SysexImage {
    let mut image = (*state.local.sysex).clone();
    let mut scratch = NativeUiState { local: target.clone(), ..NativeUiState::default() };
    for w in table_writes(&mut scratch, target, undo) {
        image.apply_dt1(&w.bytes);
    }
    image
}

/// True when every field the table covers (all 16 zones and the patch-wide and FX entries) is equal.
/// The FX parameters UNDO restores are not part of it: a roll never changes them.
pub(crate) fn same_on_table(a: &SynthState, b: &SynthState) -> bool {
    TABLE.iter().all(|e| same_field(e, a, b))
}

/// [`same_on_table`] and the FX parameters UNDO restores: the test for an UNDO that has nothing left
/// to write, and for the end of an UNDO.
pub(crate) fn same_on_undo_table(a: &SynthState, b: &SynthState) -> bool {
    same_on_table(a, b) && UNDO_FX.iter().all(|e| same_field(e, a, b))
}

/// Whether entry `e` reads the same in `a` and `b` (every zone for a zone entry).
fn same_field(e: &Entry, a: &SynthState, b: &SynthState) -> bool {
    match e.scope {
        Scope::Zone => (0..16_u8).all(|z| (e.get)(a, z) == (e.get)(b, z)),
        Scope::Patch => (e.get)(a, 0) == (e.get)(b, 0),
    }
}

/// Largest data field of one merged `DT1` message.
const MAX_BLOCK: usize = 128;

/// Largest unwritten gap, in bytes, that a message bridges with the bytes the image holds there.
const MAX_FILL: usize = 11;

/// Merges the writes into one `DT1` message per run, in address order. A run continues across a gap
/// of at most [`MAX_FILL`] bytes when the image holds every byte of the gap, and it never exceeds
/// [`MAX_BLOCK`] data bytes. The gap bytes are sent as the image has them, so they write back what
/// the synth already holds. One header costs 12 bytes, so a short known gap is cheaper to send than
/// a new message: a roll becomes far fewer, longer messages. The firmware applies a multi-byte `DT1`
/// field by field, and a roll sent in address order reads back complete, types included. A block
/// the image does not have is merged only where the writes touch.
pub(crate) fn coalesce(mut writes: Vec<Write>, fill: &SysexImage) -> Vec<Write> {
    writes.sort_by_key(dt1_address);
    let mut out: Vec<(Option<u8>, [u8; 4], Vec<u8>)> = Vec::new();
    for w in writes {
        let (addr, payload) = (dt1_address(&w), dt1_data(&w));
        if let Some((_, last_addr, last_data)) = out.last_mut()
            && last_addr[..3] == addr[..3]
            && let end = usize::from(last_addr[3]) + last_data.len()
            && let start = usize::from(addr[3])
            && start >= end
            && start + payload.len() <= usize::from(last_addr[3]) + MAX_BLOCK
            && let Some(gap) = fill_gap(fill, [last_addr[0], last_addr[1], last_addr[2]], end, start)
        {
            last_data.extend(gap);
            last_data.extend_from_slice(payload);
            continue;
        }
        out.push((w.zone, addr, payload.to_vec()));
    }
    out.into_iter().map(|(zone, addr, data)| Write { zone, bytes: sysex_dt1(addr, &data) }).collect()
}

/// The image's bytes for offsets `from..to` of block `prefix`, or `None` when the gap is longer than
/// [`MAX_FILL`] or the image lacks one of its bytes (an unknown block, or an offset past its end).
fn fill_gap(fill: &SysexImage, prefix: [u8; 3], from: usize, to: usize) -> Option<Vec<u8>> {
    if to - from > MAX_FILL {
        return None;
    }
    let known = fill.block(prefix).unwrap_or_default();
    (from..to).map(|o| known.get(o).copied().flatten()).collect()
}

/// The 4-byte address of a `DT1` message (bytes 6..10).
fn dt1_address(w: &Write) -> [u8; 4] {
    [w.bytes[6], w.bytes[7], w.bytes[8], w.bytes[9]]
}

/// The data of a `DT1` message (after the address, before the checksum and `F7`).
fn dt1_data(w: &Write) -> &[u8] {
    &w.bytes[10..w.bytes.len() - 2]
}

#[cfg(test)]
mod tests {
    use vxt_engine::synth_state::{MatrixField, MatrixSlot, SynthState, addr_cosm, addr_patch_common, dt1_biased, dt1_u7, matrix_pid};

    use super::*;

    const WAVES: [u16; 3] = [0, 3, 7];

    fn rolled(seed: u64) -> SynthState {
        roll(&SynthState::default(), 1.0, &mut Rng::new(seed), &WAVES)
    }

    #[test]
    fn the_same_seed_gives_the_same_roll() {
        let a = roll(&SynthState::default(), 0.7, &mut Rng::new(42), &WAVES);
        let b = roll(&SynthState::default(), 0.7, &mut Rng::new(42), &WAVES);
        assert_eq!(a, b);
    }

    #[test]
    fn rng_stays_in_range() {
        let mut rng = Rng::new(7);
        for _ in 0..1000 {
            let u = rng.unit();
            assert!((0.0..1.0).contains(&u));
            assert!(rng.pick(5) < 5);
        }
        assert_eq!(Rng::new(1).pick(0), 0);
    }

    #[test]
    fn zero_amount_changes_nothing() {
        let s = rolled(3);
        assert_eq!(roll(&s, 0.0, &mut Rng::new(1), &WAVES), s);
    }

    #[test]
    fn never_touched_fields_stay() {
        let mut base = SynthState {
            patch_name: "MY PATCH".to_owned(),
            category: 3,
            zone_splits: [12; 15],
            tempo_x10: 1200,
            octave_shift: 2,
            coarse_tune: 5,
            fine_tune: -7,
            bend_up: 7,
            bend_down: 5,
            arp_sw: true,
            arp_hold: true,
            legato: true,
            porta_sw: true,
            porta_time: 33,
            ..SynthState::default()
        };
        for zone in &mut base.zones {
            zone.tva_sw = true;
        }
        for seed in 0..50 {
            let out = roll(&base, 1.0, &mut Rng::new(seed), &WAVES);
            assert_eq!(out.patch_name, base.patch_name);
            assert_eq!(out.category, base.category);
            assert_eq!(out.zone_splits, base.zone_splits);
            assert_eq!(out.tempo_x10, base.tempo_x10);
            assert_eq!(out.octave_shift, base.octave_shift);
            assert_eq!(out.coarse_tune, base.coarse_tune);
            assert_eq!(out.fine_tune, base.fine_tune);
            assert_eq!(out.bend_up, base.bend_up);
            assert_eq!(out.bend_down, base.bend_down);
            assert_eq!(out.arp_sw, base.arp_sw);
            assert_eq!(out.arp_hold, base.arp_hold);
            assert_eq!(out.legato, base.legato);
            assert_eq!(out.porta_sw, base.porta_sw);
            assert_eq!(out.porta_time, base.porta_time);
            for (a, b) in out.zones.iter().zip(&base.zones) {
                assert_eq!(a.tva_sw, b.tva_sw);
            }
        }
    }

    #[test]
    fn safety_limits_hold() {
        for seed in 0..200 {
            let out = roll(&SynthState::default(), 1.0, &mut Rng::new(seed), &WAVES);
            assert!(out.zones.iter().all(|z| z.osc1.sw || z.osc2.sw), "seed {seed}: both oscillators off");
            assert!(out.mfx_level >= 64 && out.cho_level >= 64 && out.rev_level >= 64, "seed {seed}: fx level");
            for zs in &out.zones {
                for o in [&zs.osc1, &zs.osc2] {
                    assert!(o.osc_type <= 1, "seed {seed}: osc type {}", o.osc_type);
                    if o.osc_type == 1 {
                        assert!(WAVES.contains(&o.wave_num), "seed {seed}: pcm wave {}", o.wave_num);
                    }
                    assert!(o.level >= 64, "seed {seed}: osc level {}", o.level);
                    assert!(o.lfo.rate <= 127 && o.lfo.delay <= 127, "seed {seed}: osc lfo");
                    assert!(o.pitch_adsr.attack <= 127 && o.pitch_adsr.decay <= 127, "seed {seed}: pitch env");
                    assert!(o.pitch_adsr.sustain <= 127 && o.pitch_adsr.release <= 127, "seed {seed}: pitch env");
                }
                assert!(zs.tva_level >= 64, "seed {seed}: tva level {}", zs.tva_level);
                assert!(zs.tva_env.attack <= 100, "seed {seed}: tva attack {}", zs.tva_env.attack);
                assert!(zs.tva_env.decay <= 127 && zs.tva_env.sustain <= 127 && zs.tva_env.release <= 127, "seed {seed}: tva env");
                assert!(zs.tva_lfo.rate <= 127 && zs.tva_lfo.delay <= 127, "seed {seed}: tva lfo");
                for c in [&zs.cosm1, &zs.cosm2] {
                    assert!(c.env.attack <= 127 && c.env.decay <= 127 && c.env.sustain <= 127 && c.env.release <= 127);
                    assert!(c.lfo.rate <= 127 && c.lfo.delay <= 127, "seed {seed}: cosm lfo");
                    if c.cosm_type == 10 {
                        assert!(c.params[4] >= 20 && c.params[1] <= 100, "seed {seed}: TVF cutoff/reso");
                    }
                    if c.cosm_type == 11 {
                        assert!(c.params[5] >= 20 && c.params[1] <= 100, "seed {seed}: dynamic TVF cutoff/reso");
                    }
                    if c.cosm_type == 16 {
                        assert!(c.params[0] >= 20 && c.params[4] <= 100, "seed {seed}: TB cutoff/reso");
                    }
                }
            }
        }
    }

    #[test]
    fn cosm_levels_and_cutoffs_stay_audible() {
        for seed in 0..200 {
            let out = roll(&SynthState::default(), 1.0, &mut Rng::new(seed), &WAVES);
            for zs in &out.zones {
                for c in [&zs.cosm1, &zs.cosm2] {
                    match c.cosm_type {
                        // TB: CUTOFF pidx 0, LEVEL pidx 10.
                        16 => assert!(c.params[10] >= 64 && c.params[0] >= 20, "seed {seed}: TB level/cutoff"),
                        // LEVEL: OD/DS and wave shape pidx 1, amp and limiter pidx 4, compressor pidx 2.
                        1 | 2 => assert!(c.params[1] >= 64, "seed {seed}: type {} level {}", c.cosm_type, c.params[1]),
                        3 | 13 => assert!(c.params[4] >= 64, "seed {seed}: type {} level {}", c.cosm_type, c.params[4]),
                        12 => assert!(c.params[2] >= 64, "seed {seed}: compressor level {}", c.params[2]),
                        // WIDTH of the sideband filters: pidx 9 and 8.
                        6 => assert!(c.params[9] >= 32, "seed {seed}: sideband 1 width {}", c.params[9]),
                        7 => assert!(c.params[8] >= 32, "seed {seed}: sideband 2 width {}", c.params[8]),
                        // Dual filter: FLT1 CUT pidx 1, FLT2 CUT pidx 6.
                        9 => assert!(c.params[1] >= 20 && c.params[6] >= 20, "seed {seed}: dual cutoffs"),
                        _ => {}
                    }
                }
            }
        }
    }

    #[test]
    fn roll_then_diff_reaches_every_target() {
        let mut start = SynthState { patch_name: "START".to_owned(), mfx_type: 5, mono_poly: 1, ..SynthState::default() };
        start.zones[3].osc1.level = 10;
        start.zones[3].tva_level = 20;
        start.zones[3].tva_env.attack = 120;
        start.zones[3].cosm1.cosm_type = 10;
        start.zones[3].cosm1.params[4] = 30;
        start.zones[9].cosm2.cosm_type = 9;
        start.zones[9].cosm2.params[1] = 72;
        start.zones[9].osc2.wave_num = 3;
        for amount in [0.3_f32, 1.0] {
            for seed in 0..50 {
                let mut state = NativeUiState { active_zone: 6, local: start.clone(), ..NativeUiState::default() };
                let target = roll(&start, amount, &mut Rng::new(seed), &WAVES);
                diff_writes(&mut state, &target, false);
                assert!(same_on_table(&state.local, &target), "amount {amount} seed {seed}: not on target");
                assert_eq!(state.active_zone, 6, "amount {amount} seed {seed}: active zone not restored");
            }
        }
    }

    #[test]
    fn low_amount_still_respects_safety_limits() {
        // The all-zero state starts below every safe minimum (levels 0, TVA attack 0 is fine).
        for seed in 0..100 {
            let out = roll(&SynthState::default(), 0.1, &mut Rng::new(seed), &WAVES);
            assert!(out.mfx_level >= 64 && out.cho_level >= 64 && out.rev_level >= 64, "seed {seed}: fx level");
            for zs in &out.zones {
                assert!(zs.tva_level >= 64, "seed {seed}: tva level {}", zs.tva_level);
                assert!(zs.osc1.level >= 64 && zs.osc2.level >= 64, "seed {seed}: osc level");
                assert!(zs.osc1.sw || zs.osc2.sw, "seed {seed}: both oscillators off");
            }
        }
    }

    #[test]
    fn without_waves_no_pcm_is_rolled() {
        for seed in 0..50 {
            let out = roll(&SynthState::default(), 1.0, &mut Rng::new(seed), &[]);
            for zs in &out.zones {
                assert_eq!(zs.osc1.osc_type, 0, "seed {seed}");
                assert_eq!(zs.osc2.osc_type, 0, "seed {seed}");
                assert_eq!(zs.osc1.wave_num, 0);
                assert_eq!(zs.osc2.wave_num, 0);
            }
        }
    }

    #[test]
    fn out_of_set_values_are_replaced_at_a_low_amount() {
        let mut s = SynthState::default();
        s.zones[0].osc1.osc_type = 2;
        s.zones[0].osc1.wave_num = 500;
        s.zones[0].osc1.sw = false;
        s.zones[0].osc2.sw = false;
        let out = roll(&s, 0.1, &mut Rng::new(9), &WAVES);
        assert!(out.zones[0].osc1.osc_type <= 1);
        assert!(WAVES.contains(&out.zones[0].osc1.wave_num));
        assert!(out.zones[0].osc1.sw || out.zones[0].osc2.sw);
    }

    #[test]
    fn a_low_amount_moves_knobs_a_little() {
        let base = rolled(5);
        let next = roll(&base, 0.1, &mut Rng::new(9), &WAVES);
        let all_zones: Vec<u8> = (0..16).collect();
        for e in TABLE {
            let Kind::Cont { lo, hi } = e.kind else { continue };
            let bound = (0.1 * (hi - lo) as f32).ceil() as i32 + 1;
            let zones: &[u8] = match e.scope {
                Scope::Zone => &all_zones,
                Scope::Patch => &[0],
            };
            for &z in zones {
                let (before, after) = ((e.get)(&base, z), (e.get)(&next, z));
                assert!((after - before).abs() <= bound, "zone {z}: {before} -> {after}, bound {bound}");
            }
        }
    }

    #[test]
    fn same_on_table_ignores_fields_outside_the_table() {
        let a = rolled(1);
        let mut b = a.clone();
        b.patch_name = "OTHER".to_owned();
        b.tempo_x10 = 900;
        assert!(same_on_table(&a, &b));
        b.zones[7].tva_level = if a.zones[7].tva_level == 100 { 99 } else { 100 };
        assert!(!same_on_table(&a, &b));
    }

    #[test]
    fn diff_writes_sends_only_changes_and_reaches_the_target() {
        let mut state = NativeUiState { active_zone: 2, ..NativeUiState::default() };
        let mut target = SynthState::default();
        target.zones[5].osc1.pitch = 12;
        target.zones[5].tva_env.attack = 40;
        target.zones[5].mod_atk = 9;
        target.mfx_type = 3;
        let writes = diff_writes(&mut state, &target, false);
        let zones: Vec<Option<u8>> = writes.iter().map(|w| w.zone).collect();
        assert_eq!(zones, [Some(5), Some(5), Some(5), None]);
        assert_eq!(writes[3].bytes, dt1_u7([0x10, 0x00, 0x02, 0x00], 3));
        assert_eq!(state.local, target);
        assert_eq!(state.active_zone, 2);
    }

    #[test]
    fn types_are_written_before_values() {
        let mut state = NativeUiState::default();
        let mut target = SynthState::default();
        target.zones[2].cosm1.cosm_type = 10;
        target.zones[2].cosm1.params[4] = 90;
        let writes = diff_writes(&mut state, &target, false);
        assert_eq!(writes.len(), 2);
        assert_eq!(writes[0].zone, Some(2));
        assert_eq!(writes[0].bytes, dt1_u7(addr_cosm(2, false, 0x01), 10));
        assert_eq!(writes[1].zone, Some(2));
        assert!(same_on_table(&state.local, &target));
    }

    /// With no PCM waves to choose from, PCM oscillators keep their type and their wave.
    #[test]
    fn without_waves_the_current_pcm_oscillators_are_kept() {
        let mut base = SynthState::default();
        for zs in &mut base.zones {
            zs.osc1.osc_type = 1;
            zs.osc1.wave_num = 5;
            zs.osc2.osc_type = 1;
            zs.osc2.wave_num = 9;
        }
        for seed in 0..50 {
            let out = roll(&base, 1.0, &mut Rng::new(seed), &[]);
            for (a, b) in out.zones.iter().zip(&base.zones) {
                assert_eq!(a.osc1.osc_type, 1, "seed {seed}");
                assert_eq!(a.osc2.osc_type, 1, "seed {seed}");
                assert_eq!(a.osc1.wave_num, b.osc1.wave_num, "seed {seed}");
                assert_eq!(a.osc2.wave_num, b.osc2.wave_num, "seed {seed}");
            }
        }
    }

    /// UNDO writes the FX parameters back after the FX types; a diff without UNDO leaves them alone,
    /// and a roll never changes them.
    #[test]
    fn undo_restores_fx_params_after_the_fx_types_and_a_roll_never_does() {
        let base = SynthState::default();
        let mut snapshot = base.clone();
        snapshot.mfx_type = 3;
        snapshot.mfx_params[3] = snapshot.mfx_params[3].wrapping_add(5);
        snapshot.cho_params[1] = snapshot.cho_params[1].wrapping_add(5);
        snapshot.rev_params[7] = snapshot.rev_params[7].wrapping_add(5);
        assert!(!same_on_undo_table(&base, &snapshot), "UNDO sees the FX parameters");

        let mut state = NativeUiState { local: base.clone(), ..NativeUiState::default() };
        let writes = diff_writes(&mut state, &snapshot, true);
        assert_eq!(writes.len(), 4, "the type and the three parameters");
        assert_eq!(writes[0].bytes, dt1_u7([0x10, 0x00, 0x02, 0x00], 3), "the MFX type comes first");
        assert!(writes.iter().all(|w| w.zone.is_none()));
        assert_eq!(state.local.mfx_params, snapshot.mfx_params);
        assert_eq!(state.local.cho_params, snapshot.cho_params);
        assert_eq!(state.local.rev_params, snapshot.rev_params);
        assert!(same_on_undo_table(&state.local, &snapshot));

        let mut state = NativeUiState { local: base.clone(), ..NativeUiState::default() };
        let plain = diff_writes(&mut state, &snapshot, false);
        assert_eq!(plain.len(), 1, "only the FX type is in the rolled table");
        assert_eq!(state.local.mfx_params, base.mfx_params, "without UNDO the parameters are not written");

        let mut fx_base = base.clone();
        fx_base.mfx_params[2] = 11;
        fx_base.cho_params[4] = -3;
        fx_base.rev_params[0] = 60;
        for seed in 0..50 {
            let out = roll(&fx_base, 1.0, &mut Rng::new(seed), &WAVES);
            assert_eq!(out.mfx_params, fx_base.mfx_params, "seed {seed}");
            assert_eq!(out.cho_params, fx_base.cho_params, "seed {seed}");
            assert_eq!(out.rev_params, fx_base.rev_params, "seed {seed}");
        }
    }

    fn write(zone: u8, addr: [u8; 4], data: &[u8]) -> Write {
        Write { zone: Some(zone), bytes: sysex_dt1(addr, data) }
    }

    /// Every (address, byte) pair a list of messages writes, sorted.
    fn field_bytes(writes: &[Write]) -> Vec<([u8; 4], u8)> {
        let mut pairs: Vec<([u8; 4], u8)> = writes
            .iter()
            .flat_map(|w| {
                let head = [w.bytes[6], w.bytes[7], w.bytes[8]];
                let data = &w.bytes[10..w.bytes.len() - 2];
                data.iter().enumerate().map(move |(i, &b)| ([head[0], head[1], head[2], w.bytes[9] + i as u8], b))
            })
            .collect();
        pairs.sort_unstable();
        pairs
    }

    #[test]
    fn contiguous_writes_in_one_block_merge_into_one_message() {
        let writes = vec![
            write(2, [0x10, 0x00, 0x02, 0x05], &[1]),
            write(2, [0x10, 0x00, 0x02, 0x06], &[2]),
            write(2, [0x10, 0x00, 0x02, 0x07], &[3]),
        ];
        let out = coalesce(writes, &SysexImage::default());
        assert_eq!(out, [Write { zone: Some(2), bytes: sysex_dt1([0x10, 0x00, 0x02, 0x05], &[1, 2, 3]) }]);
    }

    #[test]
    fn writes_in_other_blocks_or_after_a_gap_never_merge() {
        let writes = vec![
            write(0, [0x10, 0x00, 0x02, 0x05], &[1]),
            write(0, [0x10, 0x00, 0x03, 0x06], &[2]),
            write(0, [0x10, 0x00, 0x03, 0x08], &[3]),
        ];
        let out = coalesce(writes.clone(), &SysexImage::default());
        assert_eq!(out, writes, "three blocks or gaps: each write keeps its own message");
    }

    #[test]
    fn output_is_in_address_order_even_when_the_input_is_not() {
        let writes = vec![
            write(1, [0x10, 0x00, 0x02, 0x09], &[9]),
            write(1, [0x10, 0x00, 0x02, 0x08], &[8]),
            write(0, [0x10, 0x00, 0x01, 0x00], &[0]),
        ];
        let out = coalesce(writes, &SysexImage::default());
        assert_eq!(
            out,
            [
                write(0, [0x10, 0x00, 0x01, 0x00], &[0]),
                Write { zone: Some(1), bytes: sysex_dt1([0x10, 0x00, 0x02, 0x08], &[8, 9]) },
            ]
        );
    }

    #[test]
    fn a_run_longer_than_128_bytes_is_split_into_parts_of_at_most_128() {
        let writes = vec![
            write(4, [0x10, 0x00, 0x02, 0x00], &[0x11; 60]),
            write(4, [0x10, 0x00, 0x02, 0x3C], &[0x22; 60]),
            write(4, [0x10, 0x00, 0x02, 0x78], &[0x33; 60]),
        ];
        let out = coalesce(writes, &SysexImage::default());
        assert_eq!(out.len(), 2);
        let (first, second) = (&out[0].bytes, &out[1].bytes);
        assert_eq!(first, &sysex_dt1([0x10, 0x00, 0x02, 0x00], &[vec![0x11; 60], vec![0x22; 60]].concat()));
        assert_eq!(second, &sysex_dt1([0x10, 0x00, 0x02, 0x78], &[0x33; 60]));
        assert!(out.iter().all(|w| w.bytes.len() - 12 <= MAX_BLOCK), "each part holds at most 128 data bytes");
    }

    #[test]
    fn a_roll_merges_into_fewer_messages_with_the_same_fields() {
        let mut state = NativeUiState::default();
        let target = roll(&state.local, 1.0, &mut Rng::new(3), &WAVES);
        let writes = diff_writes(&mut state, &target, false);
        let merged = coalesce(writes.clone(), &SysexImage::default());
        assert!(merged.len() < writes.len(), "{} messages merged into {}", writes.len(), merged.len());
        assert_eq!(field_bytes(&merged), field_bytes(&writes));
        for w in &merged {
            let data = &w.bytes[10..w.bytes.len() - 2];
            assert_eq!(w.bytes, sysex_dt1([w.bytes[6], w.bytes[7], w.bytes[8], w.bytes[9]], data), "valid checksum");
        }
    }

    /// An image block of `len` bytes at `prefix`, where offset `o` holds `0x40 + o`.
    fn image_block(prefix: [u8; 3], len: usize) -> SysexImage {
        SysexImage::from_iter([(prefix, (0..len).map(|o| Some(0x40_u8.wrapping_add(o as u8))).collect())])
    }

    #[test]
    fn writes_across_a_known_gap_join_with_the_image_bytes_in_it() {
        let fill = image_block([0x10, 0x00, 0x02], 0x20);
        let writes = vec![write(2, [0x10, 0x00, 0x02, 0x05], &[1]), write(2, [0x10, 0x00, 0x02, 0x0B], &[2])];
        let out = coalesce(writes, &fill);
        assert_eq!(out, [Write { zone: Some(2), bytes: sysex_dt1([0x10, 0x00, 0x02, 0x05], &[1, 0x46, 0x47, 0x48, 0x49, 0x4A, 2]) }]);
    }

    #[test]
    fn a_gap_of_eleven_bytes_joins_and_a_gap_of_twelve_does_not() {
        let fill = image_block([0x10, 0x00, 0x02], 0x20);
        let eleven = vec![write(2, [0x10, 0x00, 0x02, 0x05], &[1]), write(2, [0x10, 0x00, 0x02, 0x11], &[2])];
        assert_eq!(coalesce(eleven, &fill).len(), 1, "gap of 11");
        let twelve = vec![write(2, [0x10, 0x00, 0x02, 0x05], &[1]), write(2, [0x10, 0x00, 0x02, 0x12], &[2])];
        assert_eq!(coalesce(twelve.clone(), &fill), twelve, "gap of 12: each write keeps its own message");
    }

    #[test]
    fn a_gap_with_a_none_byte_does_not_join() {
        let mut block: Vec<Option<u8>> = (0..0x20).map(|o| Some(0x40 + o as u8)).collect();
        block[0x08] = None;
        let fill = SysexImage::from_iter([([0x10, 0x00, 0x02], block)]);
        let writes = vec![write(2, [0x10, 0x00, 0x02, 0x05], &[1]), write(2, [0x10, 0x00, 0x02, 0x0B], &[2])];
        assert_eq!(coalesce(writes.clone(), &fill), writes);
    }

    #[test]
    fn a_gap_past_the_end_of_the_image_block_does_not_join() {
        let fill = image_block([0x10, 0x00, 0x02], 0x08);
        let writes = vec![write(2, [0x10, 0x00, 0x02, 0x05], &[1]), write(2, [0x10, 0x00, 0x02, 0x0A], &[2])];
        assert_eq!(coalesce(writes.clone(), &fill), writes);
    }

    #[test]
    fn a_run_splits_at_128_bytes_with_or_without_a_known_gap() {
        let fill = image_block([0x10, 0x00, 0x02], 0x100);
        let head = write(4, [0x10, 0x00, 0x02, 0x00], &[0x11; 120]);
        let fits = vec![head.clone(), write(4, [0x10, 0x00, 0x02, 0x7C], &[0x22; 4])];
        assert_eq!(coalesce(fits, &fill).len(), 1, "120 + gap of 4 + 4 = 128 bytes: one message");
        let over = vec![head.clone(), write(4, [0x10, 0x00, 0x02, 0x7D], &[0x22; 4])];
        let out = coalesce(over, &fill);
        assert_eq!(out.len(), 2, "129 bytes would be needed: a second message");
        assert_eq!(out[0], Write { zone: Some(4), bytes: sysex_dt1([0x10, 0x00, 0x02, 0x00], &[0x11; 120]) });
        assert_eq!(out[1].bytes, sysex_dt1([0x10, 0x00, 0x02, 0x7D], &[0x22; 4]));
    }

    #[test]
    fn a_block_the_image_lacks_merges_only_contiguous_writes() {
        let writes = vec![
            write(0, [0x10, 0x00, 0x06, 0x00], &[1]),
            write(0, [0x10, 0x00, 0x06, 0x01], &[2]),
            write(0, [0x10, 0x00, 0x06, 0x03], &[3]),
        ];
        let out = coalesce(writes, &image_block([0x10, 0x00, 0x02], 0x20));
        assert_eq!(
            out,
            [
                Write { zone: Some(0), bytes: sysex_dt1([0x10, 0x00, 0x06, 0x00], &[1, 2]) },
                Write { zone: Some(0), bytes: sysex_dt1([0x10, 0x00, 0x06, 0x03], &[3]) },
            ]
        );
    }

    #[test]
    fn a_message_takes_the_zone_of_its_first_write() {
        let fill = image_block([0x10, 0x00, 0x02], 0x20);
        let writes = vec![write(3, [0x10, 0x00, 0x02, 0x05], &[1]), write(9, [0x10, 0x00, 0x02, 0x07], &[2])];
        let out = coalesce(writes, &fill);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].zone, Some(3));
    }

    #[test]
    fn a_roll_only_picks_driven_sources() {
        let mut seen = std::collections::BTreeSet::new();
        for seed in 0..200 {
            let out = roll(&SynthState::default(), 1.0, &mut Rng::new(seed), &WAVES);
            for slot in &out.matrix {
                assert!(ROLL_SOURCES.contains(&slot.source), "seed {seed}: source {}", slot.source);
                seen.insert(slot.source);
            }
        }
        assert!(seen.len() >= 3, "sources rolled: {seen:?}");
    }

    #[test]
    fn matrix_senses_stay_in_their_destination_range() {
        for seed in 0..200 {
            let out = roll(&SynthState::default(), 1.0, &mut Rng::new(seed), &WAVES);
            for (k, slot) in out.matrix.iter().enumerate() {
                for (dest, sens) in [(slot.dest1, slot.sens1), (slot.dest2, slot.sens2)] {
                    let (lo, hi) = sense_range(dest);
                    assert!((lo..=hi).contains(&i32::from(sens)), "seed {seed} slot {k}: dest {dest} sense {sens}");
                }
            }
        }
    }

    /// The sense range of a destination, as the roll uses it.
    fn sense_range(dest: u8) -> (i32, i32) {
        match crate::native_ui::matrix_labels::DESTS[usize::from(dest)].short {
            "OSC1-LVL" | "OSC2-LVL" | "TVA-LVL" => (-31, 63),
            "OSC1-PITCH" | "OSC2-PITCH" => (-12, 12),
            _ => (-63, 63),
        }
    }

    #[test]
    fn a_sense_outside_its_destination_range_is_brought_inside() {
        let mut base = SynthState::default();
        base.matrix[0] = MatrixSlot { source: 96, dest1: 4, sens1: -63, dest2: 1, sens2: 63 };
        for seed in 0..100 {
            let out = roll(&base, 0.1, &mut Rng::new(seed), &WAVES);
            let m = out.matrix[0];
            let ((lo1, hi1), (lo2, hi2)) = (sense_range(m.dest1), sense_range(m.dest2));
            assert!((lo1..=hi1).contains(&i32::from(m.sens1)), "seed {seed}: dest {} sense {}", m.dest1, m.sens1);
            assert!((lo2..=hi2).contains(&i32::from(m.sens2)), "seed {seed}: dest {} sense {}", m.dest2, m.sens2);
        }
    }

    #[test]
    fn amount_zero_leaves_the_matrix_alone() {
        let mut s = SynthState::default();
        for (k, slot) in s.matrix.iter_mut().take(6).enumerate() {
            *slot = MatrixSlot { source: 96 + k as u8, dest1: 4, sens1: 20, dest2: 1, sens2: -5 };
        }
        assert_eq!(roll(&s, 0.0, &mut Rng::new(1), &WAVES).matrix, s.matrix);
    }

    #[test]
    fn undo_restores_the_matrix() {
        let original = SynthState::default();
        let rolled = roll(&original, 1.0, &mut Rng::new(11), &WAVES);
        assert_ne!(rolled.matrix, original.matrix, "the roll changed the matrix");
        let mut state = NativeUiState { local: rolled.clone(), ..NativeUiState::default() };
        let writes = diff_writes(&mut state, &original, true);
        assert_eq!(state.local.matrix, original.matrix);
        let addr = |k: usize, f: MatrixField| addr_patch_common(matrix_pid(k, f));
        for (k, (r, o)) in rolled.matrix.iter().zip(&original.matrix).enumerate() {
            if r.source != o.source {
                assert!(writes.iter().any(|w| w.bytes == dt1_u7(addr(k, MatrixField::Source), o.source)), "slot {k}: source write");
            }
            if r.dest1 != o.dest1 {
                assert!(writes.iter().any(|w| w.bytes == dt1_u7(addr(k, MatrixField::Dest1), o.dest1)), "slot {k}: dest1 write");
            }
            if r.sens1 != o.sens1 {
                let want = dt1_biased(addr(k, MatrixField::Sens1), i32::from(o.sens1), 64);
                assert!(writes.iter().any(|w| w.bytes == want), "slot {k}: sens1 write");
            }
        }
    }
}
