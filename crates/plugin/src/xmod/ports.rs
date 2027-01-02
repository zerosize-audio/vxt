//! Everything that the synth shares, and why it does not share the rest.
//!
//! Projects store the ids, so they never change. `ids.txt` lists them.

use nice_plug::prelude::Params;
use vxt_engine::synth_state::{ArpLine, ArpState, CosmState, EnvState, LfoState, MatrixSlot, OscState, SynthState, ZoneState};
use zerosize_xmod::{DestInfo, Fold, PortId, Ports, Rate, Scope, Share, SourceInfo, Unit, ports};

use crate::native_ui::matrix_labels::{DESTS, Group};

ports! {
    /// What the others hear. The page offers the first one first.
    pub enum Source {
        Osc1Lfo, Osc2Lfo, Cosm1Lfo, Cosm2Lfo, TvaLfo,
        TvaEnv, Osc1PitchEnv, Osc1TimeEnv, Osc1FormantEnv, Osc1LevelEnv, Osc2PitchEnv, Osc2TimeEnv, Osc2FormantEnv,
        Osc2LevelEnv, Cosm1Env1, Cosm1Env2, Cosm2Env1, Cosm2Env2,
        Osc1, Osc2,
        Mod, Cosm1, Cosm2,
    }
}

ports! {
    /// What the others can move: the OS's matrix in the order of its menu, so that the first is number 1, then what the
    /// matrix does not have, then what is not shared.
    pub enum Dest {
        Osc1Pitch, Osc1TimePw, Osc1FmtFat, Osc1Lvl, Osc1PenvAtk, Osc1PenvDcy, Osc1PenvRel, Osc1TenvAtk, Osc1TenvDcy,
        Osc1TenvRel, Osc1FenvAtk, Osc1FenvDcy, Osc1FenvRel, Osc1AenvAtk, Osc1AenvDcy, Osc1AenvRel, Osc1LfoRate, Osc1LfoPch,
        Osc1LfoTmPw, Osc1LfoFrFt, Osc1LfoLvl, Osc2Pitch, Osc2TimePw, Osc2FmtFat, Osc2Lvl, Osc2PenvAtk, Osc2PenvDcy,
        Osc2PenvRel, Osc2TenvAtk, Osc2TenvDcy, Osc2TenvRel, Osc2FenvAtk, Osc2FenvDcy, Osc2FenvRel, Osc2AenvAtk,
        Osc2AenvDcy, Osc2AenvRel, Osc2LfoRate, Osc2LfoPch, Osc2LfoTmPw, Osc2LfoFrFt, Osc2LfoLvl, Cosm1Prm1, Cosm1Prm2,
        Cosm1Env1Atk, Cosm1Env1Dcy, Cosm1Env1Rel, Cosm1Env2Atk, Cosm1Env2Dcy, Cosm1Env2Rel, Cosm1LfoRate, Cosm1LfoPrm1,
        Cosm1LfoPrm2, Cosm2Prm1, Cosm2Prm2, Cosm2Env1Atk, Cosm2Env1Dcy, Cosm2Env1Rel, Cosm2Env2Atk, Cosm2Env2Dcy,
        Cosm2Env2Rel, Cosm2LfoRate, Cosm2LfoPrm1, Cosm2LfoPrm2, TvaLvl, TvaEnvAtk, TvaEnvDcy, TvaEnvRel, TvaLfoRate,
        TvaLfoLvl, TvaLfoPan, MfxSend, ChoSend, RevSend, Mfx1, Mfx2, Mfx3, TvaPan,

        Cosm1Cutoff, Cosm2Cutoff, Cosm1Resonance, Cosm2Resonance, ExtIn,

        PatchTempoX10, PatchCoarseTune, PatchFineTune, PatchOctaveShift, PatchMonoPoly, PatchLegato, PatchPortaSw,
        PatchPortaTime, PatchBendUp, PatchBendDown, PatchArpSw, PatchArpHold, PatchPadHold, PatchMfxSw, PatchMfxType,
        PatchMfxLevel, PatchMfxChoSend, PatchMfxRevSend, PatchMfxParams, PatchChoSw, PatchChoType, PatchChoLevel,
        PatchChoRevSend, PatchChoParams, PatchRevSw, PatchRevType, PatchRevLevel, PatchRevParams, PatchZoneSplits,
        ZoneStructure, ZoneModSw, ZoneModType, ZoneModOrigLvl, ZoneModAtk, ZoneModRel, ZoneTvaSw, ZoneTvaLevel, ZoneTvaPan,
        ZoneTvaLvlLfo, ZoneTvaPanLfo, ZoneMfxSend, ZoneChoSend, ZoneRevSend, OscSw, OscOscType, OscPitch, OscPitchLfo,
        OscPitchEnv, OscCoarse, OscFine, OscLevel, OscLevelLfo, OscAnaWave, OscImpact, OscPw, OscPwLfo, OscPwEnv, OscFat,
        OscFatLfo, OscFatEnv, OscDetune, OscSubOct, OscSubLvl, OscWaveNum, OscTime, OscTimeLfo, OscTimeEnv, OscFormant,
        OscFormantLfo, OscFormantEnv, OscTempoSync, OscRobot, OscPlayMode, OscLoopMode, OscVariSw, CosmSw, CosmCosmType,
        CosmParams, LfoWave, LfoRate, LfoDelay, LfoKeySync, EnvAttack, EnvDecay, EnvSustain, EnvRelease, MatrixSource,
        MatrixDest1, MatrixSens1, MatrixDest2, MatrixSens2, ArpMotif, ArpDuration, ArpShuffleRate, ArpShuffleRes,
        ArpKbdVelo, ArpOctaveRange, ArpGrid, ArpEndPoint, ArpLineCtrl, ArpLineNumber, ArpLineSteps, HostInput, HostOutput,
        HostC1, HostC2, HostPadX, HostPadY, HostBeam,
    }
}

impl Dest {
    /// Its number in the menu of the OS's matrix, if it is there.
    pub(super) fn menu(self) -> Option<usize> {
        Some(self.index() + 1).filter(|menu| *menu < DESTS.len())
    }
}

pub(super) fn source(source: Source) -> Share<SourceInfo> {
    let slow = |id, group, name, bipolar| {
        Share::Shared(SourceInfo {
            id: PortId(id),
            group,
            name,
            rate: Rate::Control,
            scope: Scope::Voice,
            fold: Fold::Newest,
            // The OS computes them about 90 times a second.
            glide_ms: 11.0,
            bipolar,
        })
    };
    let lfo = |id, group| slow(id, group, "LFO", true);
    let env = |id, group, name| slow(id, group, name, false);
    let audio = |id, group| {
        Share::Shared(SourceInfo {
            id: PortId(id),
            group,
            name: "OUT",
            rate: Rate::Audio,
            scope: Scope::Voice,
            fold: Fold::Sum,
            glide_ms: 0.0,
            bipolar: true,
        })
    };
    let kept = |id| Share::NotShared { id: PortId(id), why: "it lies between two steps of the voice loop, and is heard in the output" };
    match source {
        Source::Osc1Lfo => lfo("osc1.lfo", "OSC 1"),
        Source::Osc2Lfo => lfo("osc2.lfo", "OSC 2"),
        Source::Cosm1Lfo => lfo("cosm1.lfo", "COSM 1"),
        Source::Cosm2Lfo => lfo("cosm2.lfo", "COSM 2"),
        Source::TvaLfo => lfo("tva.lfo", "AMP"),
        Source::TvaEnv => env("tva.env", "AMP", "ENV"),
        Source::Osc1PitchEnv => env("osc1.penv", "OSC 1", "PITCH ENV"),
        Source::Osc1TimeEnv => env("osc1.tenv", "OSC 1", "TIME / PW ENV"),
        Source::Osc1FormantEnv => env("osc1.fenv", "OSC 1", "FORMANT / FAT ENV"),
        Source::Osc1LevelEnv => env("osc1.aenv", "OSC 1", "LEVEL ENV"),
        Source::Osc2PitchEnv => env("osc2.penv", "OSC 2", "PITCH ENV"),
        Source::Osc2TimeEnv => env("osc2.tenv", "OSC 2", "TIME / PW ENV"),
        Source::Osc2FormantEnv => env("osc2.fenv", "OSC 2", "FORMANT / FAT ENV"),
        Source::Osc2LevelEnv => env("osc2.aenv", "OSC 2", "LEVEL ENV"),
        Source::Cosm1Env1 => env("cosm1.env1", "COSM 1", "ENV 1"),
        Source::Cosm1Env2 => env("cosm1.env2", "COSM 1", "ENV 2"),
        Source::Cosm2Env1 => env("cosm2.env1", "COSM 2", "ENV 1"),
        Source::Cosm2Env2 => env("cosm2.env2", "COSM 2", "ENV 2"),
        Source::Osc1 => audio("osc1.out", "OSC 1"),
        Source::Osc2 => audio("osc2.out", "OSC 2"),
        Source::Mod => kept("mod.out"),
        Source::Cosm1 => kept("cosm1.out"),
        Source::Cosm2 => kept("cosm2.out"),
    }
}

const MOVED: &str = "it is a port for each oscillator, COSM and effect, under the name of the OS's matrix";
const CHOICE: &str = "a choice, with nothing in between";
const FIXED: &str = "the OS's own matrix cannot reach it, and it has no place in a voice that is known yet";
const NOTES: &str = "it decides which notes play and when, not how they sound";
const HOST: &str = "it works on the host's thread, behind the synth, where no routes arrive";
const CONTROLLER: &str = "the OS's matrix decides what it moves, and all of that is a port; the others follow it as a macro";

#[allow(clippy::too_many_lines, reason = "one line for each port")]
pub(super) fn dest(dest: Dest) -> Share<DestInfo> {
    // The names are those of the MATRIX page.
    let slow = |id| {
        let label = &DESTS[dest.index() + 1];
        let group = match label.group {
            Group::Osc1 => "OSC 1",
            Group::Osc2 => "OSC 2",
            Group::Cosm1 => "COSM 1",
            Group::Cosm2 => "COSM 2",
            Group::Amp => "AMP",
            _ => "FX",
        };
        let name = label.words.split_once(" · ").filter(|(part, _)| *part == group).map_or(label.words, |(_, name)| name);
        DestInfo { id: PortId(id), group, name, rate: Rate::Control, scope: Scope::Voice, unit: Unit::Normalized, max_depth: 1.0 }
    };
    let audio = |id| DestInfo { rate: Rate::Audio, ..slow(id) };
    let more = |id, group, name| DestInfo {
        id: PortId(id),
        group,
        name,
        rate: Rate::Audio,
        scope: Scope::Voice,
        unit: Unit::Normalized,
        max_depth: 1.0,
    };
    let unit = |unit, max_depth, info| DestInfo { unit, max_depth, ..info };
    let kept = |id, why| Share::NotShared { id: PortId(id), why };
    Share::Shared(match dest {
        Dest::Osc1Pitch => unit(Unit::Semitones, 60.0, audio("osc1.pitch")),
        Dest::Osc1TimePw => audio("osc1.time_pw"),
        Dest::Osc1FmtFat => audio("osc1.fmt_fat"),
        Dest::Osc1Lvl => unit(Unit::Gain, 1.0, audio("osc1.lvl")),
        Dest::Osc1PenvAtk => slow("osc1.penv_atk"),
        Dest::Osc1PenvDcy => slow("osc1.penv_dcy"),
        Dest::Osc1PenvRel => slow("osc1.penv_rel"),
        Dest::Osc1TenvAtk => slow("osc1.tenv_atk"),
        Dest::Osc1TenvDcy => slow("osc1.tenv_dcy"),
        Dest::Osc1TenvRel => slow("osc1.tenv_rel"),
        Dest::Osc1FenvAtk => slow("osc1.fenv_atk"),
        Dest::Osc1FenvDcy => slow("osc1.fenv_dcy"),
        Dest::Osc1FenvRel => slow("osc1.fenv_rel"),
        Dest::Osc1AenvAtk => slow("osc1.aenv_atk"),
        Dest::Osc1AenvDcy => slow("osc1.aenv_dcy"),
        Dest::Osc1AenvRel => slow("osc1.aenv_rel"),
        Dest::Osc1LfoRate => slow("osc1.lfo_rate"),
        Dest::Osc1LfoPch => slow("osc1.lfo_pch"),
        Dest::Osc1LfoTmPw => slow("osc1.lfo_tm_pw"),
        Dest::Osc1LfoFrFt => slow("osc1.lfo_fr_ft"),
        Dest::Osc1LfoLvl => slow("osc1.lfo_lvl"),
        Dest::Osc2Pitch => unit(Unit::Semitones, 60.0, audio("osc2.pitch")),
        Dest::Osc2TimePw => audio("osc2.time_pw"),
        Dest::Osc2FmtFat => audio("osc2.fmt_fat"),
        Dest::Osc2Lvl => unit(Unit::Gain, 1.0, audio("osc2.lvl")),
        Dest::Osc2PenvAtk => slow("osc2.penv_atk"),
        Dest::Osc2PenvDcy => slow("osc2.penv_dcy"),
        Dest::Osc2PenvRel => slow("osc2.penv_rel"),
        Dest::Osc2TenvAtk => slow("osc2.tenv_atk"),
        Dest::Osc2TenvDcy => slow("osc2.tenv_dcy"),
        Dest::Osc2TenvRel => slow("osc2.tenv_rel"),
        Dest::Osc2FenvAtk => slow("osc2.fenv_atk"),
        Dest::Osc2FenvDcy => slow("osc2.fenv_dcy"),
        Dest::Osc2FenvRel => slow("osc2.fenv_rel"),
        Dest::Osc2AenvAtk => slow("osc2.aenv_atk"),
        Dest::Osc2AenvDcy => slow("osc2.aenv_dcy"),
        Dest::Osc2AenvRel => slow("osc2.aenv_rel"),
        Dest::Osc2LfoRate => slow("osc2.lfo_rate"),
        Dest::Osc2LfoPch => slow("osc2.lfo_pch"),
        Dest::Osc2LfoTmPw => slow("osc2.lfo_tm_pw"),
        Dest::Osc2LfoFrFt => slow("osc2.lfo_fr_ft"),
        Dest::Osc2LfoLvl => slow("osc2.lfo_lvl"),
        Dest::Cosm1Prm1 => slow("cosm1.prm1"),
        Dest::Cosm1Prm2 => slow("cosm1.prm2"),
        Dest::Cosm1Env1Atk => slow("cosm1.env1_atk"),
        Dest::Cosm1Env1Dcy => slow("cosm1.env1_dcy"),
        Dest::Cosm1Env1Rel => slow("cosm1.env1_rel"),
        Dest::Cosm1Env2Atk => slow("cosm1.env2_atk"),
        Dest::Cosm1Env2Dcy => slow("cosm1.env2_dcy"),
        Dest::Cosm1Env2Rel => slow("cosm1.env2_rel"),
        Dest::Cosm1LfoRate => slow("cosm1.lfo_rate"),
        Dest::Cosm1LfoPrm1 => slow("cosm1.lfo_prm1"),
        Dest::Cosm1LfoPrm2 => slow("cosm1.lfo_prm2"),
        Dest::Cosm2Prm1 => slow("cosm2.prm1"),
        Dest::Cosm2Prm2 => slow("cosm2.prm2"),
        Dest::Cosm2Env1Atk => slow("cosm2.env1_atk"),
        Dest::Cosm2Env1Dcy => slow("cosm2.env1_dcy"),
        Dest::Cosm2Env1Rel => slow("cosm2.env1_rel"),
        Dest::Cosm2Env2Atk => slow("cosm2.env2_atk"),
        Dest::Cosm2Env2Dcy => slow("cosm2.env2_dcy"),
        Dest::Cosm2Env2Rel => slow("cosm2.env2_rel"),
        Dest::Cosm2LfoRate => slow("cosm2.lfo_rate"),
        Dest::Cosm2LfoPrm1 => slow("cosm2.lfo_prm1"),
        Dest::Cosm2LfoPrm2 => slow("cosm2.lfo_prm2"),
        Dest::TvaLvl => unit(Unit::Gain, 1.0, audio("tva.lvl")),
        Dest::TvaEnvAtk => slow("tva.env_atk"),
        Dest::TvaEnvDcy => slow("tva.env_dcy"),
        Dest::TvaEnvRel => slow("tva.env_rel"),
        Dest::TvaLfoRate => slow("tva.lfo_rate"),
        Dest::TvaLfoLvl => slow("tva.lfo_lvl"),
        Dest::TvaLfoPan => slow("tva.lfo_pan"),
        Dest::MfxSend => audio("mfx.send"),
        Dest::ChoSend => audio("cho.send"),
        Dest::RevSend => audio("rev.send"),
        Dest::Mfx1 => slow("mfx1"),
        Dest::Mfx2 => slow("mfx2"),
        Dest::Mfx3 => slow("mfx3"),
        Dest::TvaPan => audio("tva.pan"),

        Dest::Cosm1Cutoff => unit(Unit::Octaves, 10.0, more("cosm1.cutoff", "COSM 1", "TVF CUTOFF")),
        Dest::Cosm2Cutoff => unit(Unit::Octaves, 10.0, more("cosm2.cutoff", "COSM 2", "TVF CUTOFF")),
        Dest::Cosm1Resonance => more("cosm1.resonance", "COSM 1", "TVF RESONANCE"),
        Dest::Cosm2Resonance => more("cosm2.resonance", "COSM 2", "TVF RESONANCE"),
        Dest::ExtIn => unit(Unit::Sample, 1.0, more("ext_in", "INPUT", "EXT IN")),

        Dest::PatchTempoX10 => return kept("patch.tempo_x10", FIXED),
        Dest::PatchCoarseTune => return kept("patch.coarse_tune", FIXED),
        Dest::PatchFineTune => return kept("patch.fine_tune", FIXED),
        Dest::PatchOctaveShift => return kept("patch.octave_shift", NOTES),
        Dest::PatchMonoPoly => return kept("patch.mono_poly", CHOICE),
        Dest::PatchLegato => return kept("patch.legato", CHOICE),
        Dest::PatchPortaSw => return kept("patch.porta_sw", CHOICE),
        Dest::PatchPortaTime => return kept("patch.porta_time", FIXED),
        Dest::PatchBendUp => return kept("patch.bend_up", FIXED),
        Dest::PatchBendDown => return kept("patch.bend_down", FIXED),
        Dest::PatchArpSw => return kept("patch.arp_sw", CHOICE),
        Dest::PatchArpHold => return kept("patch.arp_hold", CHOICE),
        Dest::PatchPadHold => return kept("patch.pad_hold", CHOICE),
        Dest::PatchMfxSw => return kept("patch.mfx_sw", CHOICE),
        Dest::PatchMfxType => return kept("patch.mfx_type", CHOICE),
        Dest::PatchMfxLevel => return kept("patch.mfx_level", FIXED),
        Dest::PatchMfxChoSend => return kept("patch.mfx_cho_send", FIXED),
        Dest::PatchMfxRevSend => return kept("patch.mfx_rev_send", FIXED),
        Dest::PatchMfxParams => return kept("patch.mfx_params", MOVED),
        Dest::PatchChoSw => return kept("patch.cho_sw", CHOICE),
        Dest::PatchChoType => return kept("patch.cho_type", CHOICE),
        Dest::PatchChoLevel => return kept("patch.cho_level", FIXED),
        Dest::PatchChoRevSend => return kept("patch.cho_rev_send", FIXED),
        Dest::PatchChoParams => return kept("patch.cho_params", FIXED),
        Dest::PatchRevSw => return kept("patch.rev_sw", CHOICE),
        Dest::PatchRevType => return kept("patch.rev_type", CHOICE),
        Dest::PatchRevLevel => return kept("patch.rev_level", FIXED),
        Dest::PatchRevParams => return kept("patch.rev_params", FIXED),
        Dest::PatchZoneSplits => return kept("patch.zone_splits", NOTES),
        Dest::ZoneStructure => return kept("zone.structure", CHOICE),
        Dest::ZoneModSw => return kept("zone.mod_sw", CHOICE),
        Dest::ZoneModType => return kept("zone.mod_type", CHOICE),
        Dest::ZoneModOrigLvl => return kept("zone.mod_orig_lvl", FIXED),
        Dest::ZoneModAtk => return kept("zone.mod_atk", FIXED),
        Dest::ZoneModRel => return kept("zone.mod_rel", FIXED),
        Dest::ZoneTvaSw => return kept("zone.tva_sw", CHOICE),
        Dest::ZoneTvaLevel => return kept("zone.tva_level", MOVED),
        Dest::ZoneTvaPan => return kept("zone.tva_pan", MOVED),
        Dest::ZoneTvaLvlLfo => return kept("zone.tva_lvl_lfo", MOVED),
        Dest::ZoneTvaPanLfo => return kept("zone.tva_pan_lfo", MOVED),
        Dest::ZoneMfxSend => return kept("zone.mfx_send", MOVED),
        Dest::ZoneChoSend => return kept("zone.cho_send", MOVED),
        Dest::ZoneRevSend => return kept("zone.rev_send", MOVED),
        Dest::OscSw => return kept("osc.sw", CHOICE),
        Dest::OscOscType => return kept("osc.osc_type", CHOICE),
        Dest::OscPitch => return kept("osc.pitch", MOVED),
        Dest::OscPitchLfo => return kept("osc.pitch_lfo", MOVED),
        Dest::OscPitchEnv => return kept("osc.pitch_env", FIXED),
        Dest::OscCoarse => return kept("osc.coarse", FIXED),
        Dest::OscFine => return kept("osc.fine", FIXED),
        Dest::OscLevel => return kept("osc.level", MOVED),
        Dest::OscLevelLfo => return kept("osc.level_lfo", MOVED),
        Dest::OscAnaWave => return kept("osc.ana_wave", CHOICE),
        Dest::OscImpact => return kept("osc.impact", FIXED),
        Dest::OscPw => return kept("osc.pw", MOVED),
        Dest::OscPwLfo => return kept("osc.pw_lfo", MOVED),
        Dest::OscPwEnv => return kept("osc.pw_env", FIXED),
        Dest::OscFat => return kept("osc.fat", MOVED),
        Dest::OscFatLfo => return kept("osc.fat_lfo", MOVED),
        Dest::OscFatEnv => return kept("osc.fat_env", FIXED),
        Dest::OscDetune => return kept("osc.detune", FIXED),
        Dest::OscSubOct => return kept("osc.sub_oct", CHOICE),
        Dest::OscSubLvl => return kept("osc.sub_lvl", FIXED),
        Dest::OscWaveNum => return kept("osc.wave_num", CHOICE),
        Dest::OscTime => return kept("osc.time", MOVED),
        Dest::OscTimeLfo => return kept("osc.time_lfo", MOVED),
        Dest::OscTimeEnv => return kept("osc.time_env", FIXED),
        Dest::OscFormant => return kept("osc.formant", MOVED),
        Dest::OscFormantLfo => return kept("osc.formant_lfo", MOVED),
        Dest::OscFormantEnv => return kept("osc.formant_env", FIXED),
        Dest::OscTempoSync => return kept("osc.tempo_sync", CHOICE),
        Dest::OscRobot => return kept("osc.robot", CHOICE),
        Dest::OscPlayMode => return kept("osc.play_mode", CHOICE),
        Dest::OscLoopMode => return kept("osc.loop_mode", CHOICE),
        Dest::OscVariSw => return kept("osc.vari_sw", CHOICE),
        Dest::CosmSw => return kept("cosm.sw", CHOICE),
        Dest::CosmCosmType => return kept("cosm.cosm_type", CHOICE),
        Dest::CosmParams => return kept("cosm.params", MOVED),
        Dest::LfoWave => return kept("lfo.wave", CHOICE),
        Dest::LfoRate => return kept("lfo.rate", MOVED),
        Dest::LfoDelay => return kept("lfo.delay", FIXED),
        Dest::LfoKeySync => return kept("lfo.key_sync", CHOICE),
        Dest::EnvAttack => return kept("env.attack", MOVED),
        Dest::EnvDecay => return kept("env.decay", MOVED),
        Dest::EnvSustain => return kept("env.sustain", FIXED),
        Dest::EnvRelease => return kept("env.release", MOVED),
        Dest::MatrixSource => return kept("matrix.source", CHOICE),
        Dest::MatrixDest1 => return kept("matrix.dest1", CHOICE),
        Dest::MatrixSens1 => return kept("matrix.sens1", FIXED),
        Dest::MatrixDest2 => return kept("matrix.dest2", CHOICE),
        Dest::MatrixSens2 => return kept("matrix.sens2", FIXED),
        Dest::ArpMotif => return kept("arp.motif", NOTES),
        Dest::ArpDuration => return kept("arp.duration", NOTES),
        Dest::ArpShuffleRate => return kept("arp.shuffle_rate", NOTES),
        Dest::ArpShuffleRes => return kept("arp.shuffle_res", NOTES),
        Dest::ArpKbdVelo => return kept("arp.kbd_velo", NOTES),
        Dest::ArpOctaveRange => return kept("arp.octave_range", NOTES),
        Dest::ArpGrid => return kept("arp.grid", NOTES),
        Dest::ArpEndPoint => return kept("arp.end_point", NOTES),
        Dest::ArpLineCtrl => return kept("arp_line.ctrl", NOTES),
        Dest::ArpLineNumber => return kept("arp_line.number", NOTES),
        Dest::ArpLineSteps => return kept("arp_line.steps", NOTES),
        Dest::HostInput => return kept("input", HOST),
        Dest::HostOutput => return kept("output", HOST),
        Dest::HostC1 => return kept("c1", CONTROLLER),
        Dest::HostC2 => return kept("c2", CONTROLLER),
        Dest::HostPadX => return kept("pad_x", CONTROLLER),
        Dest::HostPadY => return kept("pad_y", CONTROLLER),
        Dest::HostBeam => return kept("beam", CONTROLLER),
    })
}

/// The names of a struct's fields; those after the `;` are no parameters. A field that is in neither list does not
/// compile.
macro_rules! fields {
    ($prefix:literal, $of:ident { $($field:ident),* $(; $($other:ident),*)? }) => {{
        let $of { $($field: _,)* $($($other: _),*)? } = $of::default();
        [$(concat!($prefix, ".", stringify!($field))),*]
    }};
}

/// Every parameter that exists: those of the host, the OS's matrix, and the patch.
pub(super) fn inventory() -> Vec<String> {
    let host = crate::VxtEmulator::default().params.param_map();
    let mut ids: Vec<String> = host.into_iter().map(|(id, ..)| id).collect();
    ids.extend(DESTS[1..].iter().map(|label| label_id(label.short)));
    let patch: [&[&str]; 9] = [
        &fields!("patch", SynthState {
            tempo_x10, coarse_tune, fine_tune, octave_shift, mono_poly, legato, porta_sw, porta_time, bend_up, bend_down,
            arp_sw, arp_hold, pad_hold, mfx_sw, mfx_type, mfx_level, mfx_cho_send, mfx_rev_send, mfx_params, cho_sw,
            cho_type, cho_level, cho_rev_send, cho_params, rev_sw, rev_type, rev_level, rev_params, zone_splits;
            generation, patch_num, patch_name, category, zones, matrix, arp, sysex
        }),
        &fields!("zone", ZoneState {
            structure, mod_sw, mod_type, mod_orig_lvl, mod_atk, mod_rel, tva_sw, tva_level, tva_pan, tva_lvl_lfo,
            tva_pan_lfo, mfx_send, cho_send, rev_send;
            tva_env, tva_lfo, osc1, osc2, cosm1, cosm2
        }),
        &fields!("osc", OscState {
            sw, osc_type, pitch, pitch_lfo, pitch_env, coarse, fine, level, level_lfo, ana_wave, impact, pw, pw_lfo,
            pw_env, fat, fat_lfo, fat_env, detune, sub_oct, sub_lvl, wave_num, time, time_lfo, time_env, formant,
            formant_lfo, formant_env, tempo_sync, robot, play_mode, loop_mode, vari_sw;
            lfo, pitch_adsr, tva_adsr
        }),
        &fields!("cosm", CosmState {
            sw, cosm_type, params;
            env, lfo
        }),
        &fields!("lfo", LfoState {
            wave, rate, delay, key_sync
        }),
        &fields!("env", EnvState {
            attack, decay, sustain, release
        }),
        &fields!("matrix", MatrixSlot {
            source, dest1, sens1, dest2, sens2
        }),
        &fields!("arp", ArpState {
            motif, duration, shuffle_rate, shuffle_res, kbd_velo, octave_range, grid, end_point;
            lines
        }),
        &fields!("arp_line", ArpLine {
            ctrl, number, steps
        }),
    ];
    ids.extend(patch.into_iter().flatten().map(|id| (*id).to_owned()));
    ids
}

/// The id of a destination that the OS's menu calls `short`: `OSC1-TIME/PW` is `osc1.time_pw`.
pub(super) fn label_id(short: &str) -> String {
    short.to_lowercase().replace("csm", "cosm").replacen('-', ".", 1).replace(['-', '/'], "_")
}
