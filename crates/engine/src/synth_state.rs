//! Live V-Synth XT (OS 2.02) synth state reader, catalog extractor, and Roland SysEx `DT1` encoder.
//!
//! Reads the live bit-packed Temporary Patch buffer directly from `machine.board.xt_ram` (Area 2,
//! SH-4 P1 virtual `0x8800_0000..0x8C00_0000`) with zero firmware GUI hooks and zero JIT overhead.
//! Parameter edits are sent back to the V-Synth XT OS as standard Roland SysEx `DT1` messages over
//! MIDI serial RX (`SCIF ch 1`), ensuring Roland's OS updates both the Temporary Patch and live
//! ESP DSP coefficients cleanly and stays in step with what the synth's own LCD shows.

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    reason = "bit-packed V-Synth parameter widths (1..=16 bits) are bounded by the firmware descriptor table"
)]

use std::collections::BTreeMap;
use std::sync::Arc;

use machine::Machine;

use crate::controllers::PAD_HOLD_PID;
use crate::p00::BODY_LEN;
use crate::patch_waves::PatchLayout;

/// Base P1 virtual address of `m.board.xt_ram` (Area 2).
const XT_RAM_BASE: u32 = 0x8800_0000;
/// Master parameter descriptor table in `xt_ram` (12 bytes per `param_id`).
const DESC_TABLE_VA: u32 = 0x897A_167C;
/// Setup / System Common bit-packed block (holds Part 1 Bank MSB/LSB/PC at `pid 0..=2`).
const SETUP_BASE_VA: u32 = 0x8997_9CD0;
/// Live Temporary Patch (Part 0) base in `xt_ram`.
const PATCH_BASE_VA: u32 = 0x89C1_D585;
/// Patch MFX block base in `xt_ram`.
const MFX_BASE_VA: u32 = 0x89C1_D5D9;
/// Patch Chorus block base in `xt_ram`.
const CHO_BASE_VA: u32 = 0x89C1_D61D;
/// Patch Reverb block base in `xt_ram`.
const REV_BASE_VA: u32 = 0x89C1_D639;
/// Patch Arpeggiator Common base in `xt_ram`.
const ARP_BASE_VA: u32 = 0x89C1_E80B;
/// Zone 0..15 OSC/MOD/TVA block base and stride.
const ZONE_BASE_VA: u32 = 0x89C1_D66B;
const ZONE_STRIDE: u32 = 0x52;
/// Zone 0..15 Envelopes block base and stride.
const ENV_BASE_VA: u32 = 0x89C1_DB8B;
const ENV_STRIDE: u32 = 0x70;
/// Zone 0..15 LFOs block base and stride.
const LFO_BASE_VA: u32 = 0x89C1_E28B;
const LFO_STRIDE: u32 = 0x14;
/// Zone 0..15 COSM1 & COSM2 block bases and stride.
const COSM1_BASE_VA: u32 = 0x89C1_E3CB;
const COSM2_BASE_VA: u32 = 0x89C1_E5EB;
const COSM_STRIDE: u32 = 0x22;
/// PCM Waveform table in `xt_ram` (Wave #0 at `0x89C3_9AC0`, stride `0x210`, 16-byte ASCII name).
const WAVE_TABLE_VA: u32 = 0x89C3_9AC0;
const WAVE_STRIDE: usize = 0x210;
const MAX_WAVES: usize = 512;
/// Offset in `xt_ram` of the first of the 512 stored user patches. Each is a `.p00` body (`BODY_LEN`
/// bytes), packed one after another, the same layout as the temporary patch at `PATCH_BASE_VA`.
const SLOT_BASE: usize = 0x0197_9F30;
/// Number of user patch slots.
const SLOTS: usize = 512;
/// Bytes of a preset read ([`copy_patch_memory`]): the temporary patch, then every user slot.
pub const PRESET_BYTES: usize = BODY_LEN * (1 + SLOTS);

/// Roland V-Synth XT SysEx Manufacturer / Device / Model ID (`41 10 00 53`, command `12` = DT1).
const SYSEX_HEADER: [u8; 6] = [0xF0, 0x41, 0x10, 0x00, 0x53, 0x12];

/// MIDI-in listener port. Its first `u32` is the head node of a circular doubly linked list of
/// listener nodes, or 0 when the list is empty.
const MIDI_PORT_VA: u32 = 0x8997_685C;
/// Listener node that relays MIDI-in to the rest of the OS. Always subscribed outside DISK screens.
pub(crate) const MIDI_RELAY_NODE_VA: u32 = 0x89C1_D51C;
/// The relay node's vtable pointer (at `NODE_VTABLE`), checked before anything is changed.
const MIDI_RELAY_VTABLE: u32 = 0x8982_FB30;
/// Listener node of the MIDI clock receiver: subscribed while the System clock source is MIDI.
pub(crate) const CLOCK_RX_NODE_VA: u32 = 0x8997_9BFC;
/// The clock receiver node's vtable pointer (at `NODE_VTABLE`).
const CLOCK_RX_VTABLE: u32 = 0x8982_FA58;
/// Byte in the clock receiver node: 1 while it is subscribed to `MIDI_PORT_VA`, 0 when not.
const CLOCK_RX_SUBSCRIBED: u32 = 0x40;
/// Listener node layout: previous node, next node, vtable (each a `u32`).
const NODE_PREV: u32 = 0x00;
const NODE_NEXT: u32 = 0x04;
const NODE_VTABLE: u32 = 0x08;
/// The OS's MIDI-in ring: 4-byte entries the receive interrupt writes and the MIDI task reads.
const MIDI_RING_VA: u32 = 0x8988_1230;
/// Ring fields (each a `u32` except `RING_SYSEX`): first entry, end (one past the last), the
/// entry read last, the entry written last, and a byte that is non-zero while a `SysEx` is read.
const RING_START: u32 = 0x14;
const RING_END: u32 = 0x18;
const RING_READ: u32 = 0x1C;
const RING_WRITE: u32 = 0x20;
const RING_SYSEX: u32 = 0x30;
/// The ring's fixed bounds in OS 2.02 (8 KiB of entries), checked as a layout guard.
pub(crate) const MIDI_RING_START_VA: u32 = 0x8988_126C;
const MIDI_RING_END_VA: u32 = 0x8988_326C;

pub const OSC_TYPES: &[&str] = &["Analog", "PCM", "Ext In"];

pub const ANALOG_WAVES: &[&str] = &[
    "SAW",
    "SQUARE",
    "TRIANGLE",
    "SINE",
    "RAMP",
    "JUNO",
    "HQ-SAW",
    "HQ-SQUARE",
    "NOISE",
    "LA-SAW",
    "LA-SQUARE",
    "SUPER-SAW",
    "FEEDBACK-OSC",
    "X-MOD-OSC",
];

pub const MOD_TYPES: &[&str] = &["Mix", "Ring + Orig", "FM + Orig", "Env Ring", "OSC Sync"];

pub const STRUCTURES: &[&str] = &["Struct 1", "Struct 2", "Struct 3"];

pub const COSM_TYPES: &[&str] = &[
    "Through",
    "Overdrive / Dist",
    "Wave Shape",
    "Amp Simulator",
    "Speaker Sim",
    "Resonator",
    "1st SideBandFlt",
    "2nd SideBandFlt",
    "Comb Filter",
    "Dual Filter",
    "TVF",
    "Dynamic TVF",
    "Compressor",
    "Limiter",
    "Freq Shifter",
    "Lo-Fi Processor",
    "TB Filter",
];

pub const MFX_TYPES: &[&str] = &[
    "Thru",
    "Parametric EQ",
    "Graphic EQ",
    "Resonant Filter",
    "Isolator & Flt",
    "Distortion / OD",
    "Amp Simulator",
    "Auto Wah",
    "Humanizer",
    "Dynamic Proc",
    "Tape Echo Sim",
    "Stereo Delay",
    "Multi Tap Delay",
    "Reverse Delay",
    "Vocal Echo",
    "Band Pass Delay",
    "AnalogDly->Cho",
    "Digital Chorus",
    "Space Chorus",
    "Hexa Chorus",
    "Analog Flanger",
    "BOSS Flanger",
    "Step Flanger",
    "Analog Phaser",
    "Digital Phaser",
    "Rotary",
    "Tremolo/AutoPan",
    "Stereo PitchShf",
    "OD/DS->Cho/Flg",
    "OD/DS->Delay",
    "Cho/Flg->Delay",
    "Enh->Cho/Flg",
    "Enh->Delay",
    "Vocal Multi",
    "Guitar Multi",
    "Bass Multi",
    "EP Multi",
    "Keyboard Multi",
    "Phonograph",
    "Radio Tuning",
    "Bit Rate Conv",
    "Pseudo Stereo",
];

pub const CHORUS_TYPES: &[&str] = &[
    "Off",
    "Chorus 1",
    "Chorus 2",
    "Chorus 3",
    "Chorus 4",
    "Feedback Chorus",
    "Flanger",
    "Short Delay",
    "Fbk Short Delay",
];

pub const REVERB_TYPES: &[&str] = &[
    "Room 1",
    "Room 2",
    "Room 3",
    "Hall 1",
    "Hall 2",
    "Hall 3",
    "Garage",
    "Plate",
    "Non-Linear",
    "Delay",
];

pub const LFO_WAVES: &[&str] = &["TRI", "SIN", "SAW", "SQR", "TRP", "S&H", "RND", "CHS"];

pub const CATEGORIES: &[&str] = &[
    "No Assign",
    "Synth",
    "Lead",
    "Pad / Strings",
    "Vox / Choir",
    "Piano / Keyboards",
    "Bass / Guitar",
    "Winds",
    "Bell / Mallet / Hit",
    "Melodic Sequence",
    "Rhythmic Sequence",
    "Arpeggio",
    "FX / Noise / Ambient",
    "Ethnic",
    "Drum / Perc",
    "Combination / Others",
];

pub const TVF_MODES: &[&str] = &["LPF", "BPF", "HPF", "PKG", "LPF2", "LPF3"];

/// Static patch & PCM waveform catalog loaded once from NAND and `xt_ram`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SynthCatalog {
    /// All patches found in `\Patch\NNN Name.p00` sorted by 0-based patch number (`0..512`).
    pub patches: Vec<PatchEntry>,
    /// Factory/user PCM waveforms from `xt_ram` wave table (`index = 1..`).
    pub waves: Vec<WaveEntry>,
    /// On the VC-1, the names of its 128 PCM waves, in the order of the PCM wave byte (`0..=127`).
    pub vc1_waves: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PatchEntry {
    /// 0-based patch index (`0..=511`, displayed as `001..=512`).
    pub index: u16,
    pub name: String,
    /// An index into [`CATEGORIES`], or `None` when only the name is known.
    pub category: Option<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaveEntry {
    pub index: u16,
    pub name: String,
}

/// ADSR envelope snapshot (times `0..=144`, sustain `0..=127`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EnvState {
    pub attack: u8,
    pub decay: u8,
    pub sustain: u8,
    pub release: u8,
}

/// LFO snapshot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LfoState {
    pub wave: u8,
    pub rate: u8,
    pub delay: u8,
    pub key_sync: bool,
}

/// Oscillator 1 or 2 snapshot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OscState {
    pub sw: bool,
    /// `0` = Analog, `1` = PCM, `2` = External In.
    pub osc_type: u8,
    pub pitch: i8,
    pub pitch_lfo: i8,
    pub pitch_env: i8,
    pub coarse: i8,
    pub fine: i8,
    pub level: u8,
    pub level_lfo: i8,
    // Analog params
    pub ana_wave: u8,
    pub impact: u8,
    pub pw: i8,
    pub pw_lfo: i8,
    pub pw_env: i8,
    pub fat: u8,
    pub fat_lfo: i8,
    pub fat_env: i8,
    pub detune: i8,
    pub sub_oct: u8,
    pub sub_lvl: u8,
    // PCM / VariPhrase params
    pub wave_num: u16,
    pub time: i8,
    pub time_lfo: i8,
    pub time_env: i8,
    pub formant: i8,
    pub formant_lfo: i8,
    pub formant_env: i8,
    pub tempo_sync: bool,
    pub robot: bool,
    pub play_mode: u8,
    pub loop_mode: u8,
    pub vari_sw: bool,
    // Modulation
    pub lfo: LfoState,
    pub pitch_adsr: EnvState,
    pub tva_adsr: EnvState,
}

/// COSM 1 or 2 snapshot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CosmState {
    pub sw: bool,
    /// `0..=16` (`COSM_TYPES`).
    pub cosm_type: u8,
    /// Up to 16 type-dependent parameters (`params[0..16]`).
    /// For TVF (`cosm_type == 10`): `params[0]`=Mode, `params[1]`=Reso, `params[4]`=Cutoff,
    /// `params[5]`=KeyFollow, `params[7]`=EnvDepth.
    pub params: [i16; 16],
    pub env: EnvState,
    pub lfo: LfoState,
}

/// One keyboard zone (`0..=15`) of the active Temporary Patch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ZoneState {
    /// `0..=2` (Structure 1..3).
    pub structure: u8,
    // MOD
    pub mod_sw: bool,
    pub mod_type: u8,
    pub mod_orig_lvl: u8,
    pub mod_atk: u8,
    pub mod_rel: u8,
    // TVA
    pub tva_sw: bool,
    pub tva_level: u8,
    pub tva_pan: u8,
    pub tva_lvl_lfo: i8,
    pub tva_pan_lfo: i8,
    pub tva_env: EnvState,
    pub tva_lfo: LfoState,
    // Zone sends
    pub mfx_send: u8,
    pub cho_send: u8,
    pub rev_send: u8,
    // Oscillators & COSM
    pub osc1: OscState,
    pub osc2: OscState,
    pub cosm1: CosmState,
    pub cosm2: CosmState,
}

/// Number of modulation matrix slots in a Temporary Patch.
pub const MATRIX_SLOTS: usize = 8;

/// One modulation matrix slot: a source routed to two destinations, each with its own sense.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MatrixSlot {
    /// Modulation source, `0..=108` in a valid patch; the readback passes up to 127 unchanged.
    pub source: u8,
    /// First destination, `0..=78` in a valid patch; the readback passes up to 127 unchanged.
    pub dest1: u8,
    /// Sense towards `dest1`, `-63..=63`.
    pub sens1: i8,
    /// Second destination, `0..=78` in a valid patch; the readback passes up to 127 unchanged.
    pub dest2: u8,
    /// Sense towards `dest2`, `-63..=63`.
    pub sens2: i8,
}

/// One field of a matrix slot, declared in parameter id order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MatrixField {
    Source,
    Dest1,
    Sens1,
    Dest2,
    Sens2,
}

/// Parameter id of `field` in matrix `slot` (five consecutive ids per slot).
#[must_use]
pub const fn matrix_pid(slot: usize, field: MatrixField) -> usize {
    0x014D + 5 * slot + field as usize
}

/// Number of arpeggio pattern lines (one per motif step line).
pub const ARP_LINES: usize = 16;
/// Number of steps in each arpeggio pattern line.
pub const ARP_STEPS: usize = 32;
/// Bytes per pattern line in the arpeggio block: a 33-byte record (control byte, then the steps)
/// followed by a one-byte gap.
const ARP_LINE_STRIDE: usize = 34;
/// Offset of the first pattern line from the arpeggio block base.
const ARP_LINES_OFFSET: usize = 6;

/// One arpeggio pattern line, as raw step bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ArpLine {
    /// Whether the line is a control-change line (bit 7 of the line's first byte).
    pub ctrl: bool,
    /// The line's note or controller number (bits 0..=6 of the first byte).
    pub number: u8,
    /// The raw step bytes, decoded with [`ArpStep::decode`].
    pub steps: [u8; ARP_STEPS],
}

/// The arpeggio pattern and its common settings.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ArpState {
    pub motif: u8,
    pub duration: u8,
    pub shuffle_rate: u8,
    pub shuffle_res: u8,
    pub kbd_velo: u8,
    /// Octave range, `-3..=3`.
    pub octave_range: i8,
    pub grid: u8,
    /// End point of the pattern, `0..=31`.
    pub end_point: u8,
    pub lines: [ArpLine; ARP_LINES],
}

/// One step of an arpeggio pattern line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArpStep {
    Empty,
    Tie,
    /// A note with this velocity, `1..=127` (byte 1 is the tie).
    Velocity(u8),
    /// A controller event with this value, `0..=127`.
    Cc(u8),
}

impl ArpStep {
    /// Decode a raw step byte. Note lines (`ctrl` false) read 0 as empty, 1 as tie and `b` as
    /// velocity `b - 1`. Control lines read 0 as empty and `b` as controller value `b - 1`.
    /// Bytes past 128 read as 128.
    #[must_use]
    pub fn decode(ctrl: bool, byte: u8) -> Self {
        match (ctrl, byte.min(128)) {
            (_, 0) => Self::Empty,
            (false, 1) => Self::Tie,
            (false, b) => Self::Velocity(b - 1),
            (true, b) => Self::Cc(b - 1),
        }
    }

    /// The raw step byte that [`ArpStep::decode`] reads back as `self`. Velocity and controller
    /// values are clamped into their ranges.
    #[must_use]
    pub fn encode(self) -> u8 {
        match self {
            Self::Empty => 0,
            Self::Tie => 1,
            Self::Velocity(v) => v.clamp(1, 127) + 1,
            Self::Cc(c) => c.min(127) + 1,
        }
    }
}

/// Complete live V-Synth XT Temporary Patch state snapshot.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SynthState {
    /// Monotonic counter bumped whenever the worker detects any parameter change.
    pub generation: u64,
    /// Current 0-based patch number (`0..=511`).
    pub patch_num: u16,
    /// Current patch name (trimmed ASCII, up to 12 chars).
    pub patch_name: String,
    pub category: u8,
    /// Tempo in tenths of a BPM (`200..=2500` => `20.0..=250.0`).
    pub tempo_x10: u16,
    pub coarse_tune: i8,
    pub fine_tune: i8,
    pub octave_shift: i8,
    pub mono_poly: u8,
    pub legato: bool,
    pub porta_sw: bool,
    pub porta_time: u8,
    pub bend_up: u8,
    pub bend_down: u8,
    pub arp_sw: bool,
    pub arp_hold: bool,
    /// The Time Trip pad's Hold switch (the arpeggio block, not patch common).
    pub pad_hold: bool,
    // Effects
    pub mfx_sw: bool,
    pub mfx_type: u8,
    pub mfx_level: u8,
    pub mfx_cho_send: u8,
    pub mfx_rev_send: u8,
    pub mfx_params: [i16; 16],
    pub cho_sw: bool,
    pub cho_type: u8,
    pub cho_level: u8,
    pub cho_rev_send: u8,
    pub cho_params: [i16; 8],
    pub rev_sw: bool,
    pub rev_type: u8,
    pub rev_level: u8,
    pub rev_params: [i16; 8],
    // Zones
    pub zone_splits: [u8; 15],
    pub zones: [ZoneState; 16],
    /// The patch's modulation matrix, one [`MatrixSlot`] per slot.
    pub matrix: [MatrixSlot; MATRIX_SLOTS],
    /// The arpeggio pattern and its settings.
    pub arp: ArpState,
    /// The raw `DT1` bytes of the blocks the fields above are written through.
    pub sysex: Arc<SysexImage>,
}

/// One entry of the firmware's master parameter descriptor table (12 bytes per parameter id).
struct Desc {
    /// Byte offset of the value inside its RAM block.
    boff: usize,
    /// Bit width; negative for a value sent as nibbles (`-4` marks a leading nibble, see [`last_nibble`]).
    width: i8,
    /// Bit position of the value's most significant bit inside its first byte.
    bpos: u32,
    /// Bias subtracted from the stored value.
    zoff: i32,
    defv: i32,
    mn: i32,
    mx: i32,
}

fn desc(xt_ram: &[u8], pid: usize) -> Option<Desc> {
    let off = (DESC_TABLE_VA - XT_RAM_BASE) as usize + pid * 12;
    let d = xt_ram.get(off..off + 12)?;
    let u16_at = |i: usize| i32::from(u16::from_le_bytes([d[i], d[i + 1]]));
    Some(Desc {
        boff: u16::from_le_bytes([d[0], d[1]]) as usize,
        width: d[2] as i8,
        bpos: u32::from(d[3]),
        zoff: u16_at(4),
        defv: u16_at(6),
        mn: u16_at(8),
        mx: u16_at(10),
    })
}

/// The id holding the full descriptor of the value `pid` belongs to. A value sent as several nibbles
/// has nibble markers (`width == -4`) at its leading ids and its packed descriptor at the last one.
fn last_nibble(xt_ram: &[u8], pid: usize) -> Option<usize> {
    (pid..pid + 8).find(|&p| desc(xt_ram, p).is_some_and(|d| d.width != -4))
}

/// The value as stored (unclamped, unbiased bits) for descriptor `d` in the block at `block_va`.
fn stored_bits(xt_ram: &[u8], block_va: u32, d: &Desc) -> Option<u32> {
    let base = block_va.checked_sub(XT_RAM_BASE)? as usize;
    bits_in(xt_ram.get(base..)?, d.boff, u32::from(d.width.unsigned_abs()), d.bpos)
}

/// The `width` bits that start `bpos` bits into byte `boff` of `block`, most significant first, as
/// the firmware packs its parameters. `None` for a width the table does not use or bits past the end.
fn bits_in(block: &[u8], boff: usize, width: u32, bpos: u32) -> Option<u32> {
    if width == 0 || width > 24 {
        return None;
    }
    let nbytes = (bpos + width).div_ceil(8) as usize;
    let bytes = block.get(boff..boff + nbytes)?;
    let acc = bytes.iter().fold(0u32, |acc, &b| (acc << 8) | u32::from(b));
    let rshift = (nbytes as u32 * 8) - (bpos + width);
    Some((acc >> rshift) & ((1u32 << width) - 1))
}

/// Where one parameter sits in a patch block and how its bits map to a value, as the OS's descriptor
/// table says. It reads and writes a copy of a patch body (a user slot, a `.p00` body converted to the
/// RAM layout) the way [`read_param`] reads the live temporary patch, so the OS's own layout decides
/// the offsets and nothing about them is hard-coded here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ParamField {
    boff: usize,
    width: u32,
    bpos: u32,
    zoff: i32,
    defv: i32,
    mn: i32,
    mx: i32,
}

impl ParamField {
    /// The field of parameter `pid` (for a value sent as nibbles, any of its ids), from the table in
    /// `xt_ram`. `None` when the table has no usable entry for it.
    pub(crate) fn from_table(xt_ram: &[u8], pid: usize) -> Option<Self> {
        let d = desc(xt_ram, last_nibble(xt_ram, pid)?)?;
        let width = u32::from(d.width.unsigned_abs());
        (1..=24).contains(&width).then_some(Self {
            boff: d.boff,
            width,
            bpos: d.bpos,
            zoff: d.zoff,
            defv: d.defv,
            mn: d.mn,
            mx: d.mx,
        })
    }

    /// A field from its parts, for tests that build patch bodies without the OS's table.
    #[cfg(test)]
    pub(crate) const fn new(boff: usize, width: u32, bpos: u32, zoff: i32, mn: i32, mx: i32) -> Self {
        Self { boff, width, bpos, zoff, defv: mn + zoff, mn, mx }
    }

    /// The value in `block` (the bytes of the block the parameter belongs to), clamped like
    /// [`read_param`]: a stored value outside the range reads as the default.
    pub(crate) fn read(&self, block: &[u8]) -> Option<i32> {
        let raw = bits_in(block, self.boff, self.width, self.bpos)? as i32;
        let clamped = if self.mn != self.mx && !(self.mn..=self.mx).contains(&raw) { self.defv } else { raw };
        Some(clamped - self.zoff)
    }

    /// Store `value` in `block`, leaving every other bit as it was. Returns `false` and writes
    /// nothing when the value is outside the parameter's range or the bits lie past the end.
    pub(crate) fn write(&self, block: &mut [u8], value: i32) -> bool {
        let stored = value + self.zoff;
        if stored < 0 || stored >= 1 << self.width || (self.mn != self.mx && !(self.mn..=self.mx).contains(&stored)) {
            return false;
        }
        let nbytes = (self.bpos + self.width).div_ceil(8) as usize;
        let Some(bytes) = block.get_mut(self.boff..self.boff + nbytes) else {
            return false;
        };
        let shift = nbytes as u32 * 8 - (self.bpos + self.width);
        let mask = ((1u32 << self.width) - 1) << shift;
        let acc = bytes.iter().fold(0u32, |acc, &b| (acc << 8) | u32::from(b));
        let acc = (acc & !mask) | ((stored as u32) << shift);
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = (acc >> (8 * (nbytes - 1 - i))) as u8;
        }
        true
    }
}

/// Read one bit-packed parameter from `xt_ram` using the firmware's master descriptor table.
fn read_param(xt_ram: &[u8], block_va: u32, pid: usize) -> Option<i32> {
    let d = desc(xt_ram, last_nibble(xt_ram, pid)?)?;
    let raw = stored_bits(xt_ram, block_va, &d)? as i32;
    let clamped = if d.mn != d.mx && !(d.mn..=d.mx).contains(&raw) { d.defv } else { raw };
    Some(clamped - d.zoff)
}

/// The `DT1` data byte that writes back the value parameter id `pid` holds: one nibble of it (most
/// significant first) for a value sent as nibbles, else the value plus 64 when it is signed (the
/// firmware stores a signed value biased by its own offset, 16, 32 or 64), else the value itself.
/// `None` for an id that holds no value (no stored bits, or no range).
fn sysex_byte(xt_ram: &[u8], block_va: u32, pid: usize) -> Option<u8> {
    let last = last_nibble(xt_ram, pid)?;
    let d = desc(xt_ram, last)?;
    if d.mn == d.mx {
        return None;
    }
    let bits = stored_bits(xt_ram, block_va, &d)?;
    if d.width < 0 {
        return Some((bits >> (4 * (last - pid))) as u8 & 0x0F);
    }
    let byte = if d.zoff == 0 { bits as i32 } else { bits as i32 - d.zoff + 64 };
    u8::try_from(byte).ok().filter(|&b| b <= 0x7F)
}

/// The `DT1` data bytes of the Temporary Patch blocks a parameter edit writes, as the firmware holds
/// them: for each block (the first three address bytes), the byte at every offset from 0, `None` where
/// the offset holds no value. A sender can fill the space between two edits of one block with the
/// bytes already there and send them as one message.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SysexImage(BTreeMap<[u8; 3], Vec<Option<u8>>>);

/// An image from blocks given as (address prefix, bytes from offset 0).
impl FromIterator<([u8; 3], Vec<Option<u8>>)> for SysexImage {
    fn from_iter<I: IntoIterator<Item = ([u8; 3], Vec<Option<u8>>)>>(blocks: I) -> Self {
        Self(blocks.into_iter().collect())
    }
}

impl SysexImage {
    /// The bytes of the block at address `prefix` (`10 00 xx`), from offset 0.
    #[must_use]
    pub fn block(&self, prefix: [u8; 3]) -> Option<&[Option<u8>]> {
        self.0.get(&prefix).map(Vec::as_slice)
    }

    /// Take a `DT1` message's data into the image, as the firmware would: each byte at its offset in
    /// its block. Bytes past the end of a block, and messages for other blocks, are left out.
    pub fn apply_dt1(&mut self, msg: &[u8]) {
        let [0xF0, 0x41, _, 0x00, 0x53, 0x12, a0, a1, a2, a3, data @ .., _, 0xF7] = msg else { return };
        let Some(block) = self.0.get_mut(&[*a0, *a1, *a2]) else { return };
        for (slot, &byte) in block.iter_mut().skip(usize::from(*a3)).zip(data) {
            *slot = Some(byte);
        }
    }

    fn read(ram: &[u8]) -> Self {
        let mut blocks = BTreeMap::new();
        let mut add = |prefix: u8, block_va: u32, first_pid: usize, len: usize| {
            let bytes = (0..len).map(|o| sysex_byte(ram, block_va, first_pid + o)).collect();
            blocks.insert([0x10, 0x00, prefix], bytes);
        };
        add(0x00, PATCH_BASE_VA, 0x0103, 0x72);
        add(0x02, MFX_BASE_VA, 0x0177, 0x44);
        add(0x04, CHO_BASE_VA, 0x01FC, 0x23);
        add(0x06, REV_BASE_VA, 0x0230, 0x22);
        for z in 0..16u8 {
            let zu = u32::from(z);
            let env_va = ENV_BASE_VA + zu * ENV_STRIDE;
            add(0x10 + z, ZONE_BASE_VA + zu * ZONE_STRIDE, 0x0293, 0x80);
            // The 0xAA envelope bytes span two 128-byte address pages.
            add(0x20 + 2 * z, env_va, 0x0314, 0x80);
            add(0x21 + 2 * z, env_va, 0x0314 + 0x80, 0x2A);
            add(0x40 + z, LFO_BASE_VA + zu * LFO_STRIDE, 0x03BE, 0x29);
            add(0x50 + z, COSM1_BASE_VA + zu * COSM_STRIDE, 0x03E7, 0x42);
            add(0x60 + z, COSM2_BASE_VA + zu * COSM_STRIDE, 0x03E7, 0x42);
        }
        Self(blocks)
    }
}

/// Quick signature check that V-Synth XT OS 2.02 (`vapp1`) is resident in `xt_ram` (returns
/// `false` while booting or when a VC-1/VC-2 card OS is running instead).
#[must_use]
pub fn is_vsynth_os_active(m: &Machine) -> bool {
    m.board.model == machine::Model::VSynthXt && is_vsynth_os_in(&m.board.xt_ram)
}

/// [`is_vsynth_os_active`] for an XT's `xt_ram` alone (from a saved state, say): whether V-Synth XT
/// OS 2.02 is resident in it.
#[must_use]
pub fn is_vsynth_os_in(ram: &[u8]) -> bool {
    // Check `pid 0x0103` (Patch Name char 0) and `pid 0x0104` (char 1) in the master descriptor table:
    // byte_off=1, width=7, bit_pos=0/7, min=0x20, max=0x7F.
    let desc0 = (DESC_TABLE_VA - XT_RAM_BASE) as usize + 0x0103 * 12;
    let desc1 = desc0 + 12;
    if desc1 + 12 > ram.len() {
        return false;
    }
    ram[desc0..desc0 + 12] == [0x01, 0x00, 0x07, 0x00, 0x00, 0x00, 0x20, 0x00, 0x20, 0x00, 0x7F, 0x00]
        && ram[desc1..desc1 + 12] == [0x01, 0x00, 0x07, 0x07, 0x00, 0x00, 0x20, 0x00, 0x20, 0x00, 0x7F, 0x00]
}

/// The little-endian `u32` at virtual address `va` of `ram`, or `None` when it lies outside `ram`.
fn ram_u32(ram: &[u8], va: u32) -> Option<u32> {
    let at = va.checked_sub(XT_RAM_BASE)? as usize;
    Some(u32::from_le_bytes(ram.get(at..at.checked_add(4)?)?.try_into().ok()?))
}

/// Store `value` as a little-endian `u32` at virtual address `va` of `ram`. `None`, and nothing
/// written, when it does not fit in `ram`.
fn set_ram_u32(ram: &mut [u8], va: u32, value: u32) -> Option<()> {
    let at = va.checked_sub(XT_RAM_BASE)? as usize;
    ram.get_mut(at..at.checked_add(4)?)?.copy_from_slice(&value.to_le_bytes());
    Some(())
}

/// The byte at virtual address `va` of `ram`, or `None` when it lies outside `ram`.
fn ram_byte(ram: &[u8], va: u32) -> Option<u8> {
    ram.get(va.checked_sub(XT_RAM_BASE)? as usize).copied()
}

/// Store `value` at virtual address `va` of `ram`. `None` when it lies outside `ram`.
fn set_ram_byte(ram: &mut [u8], va: u32, value: u8) -> Option<()> {
    *ram.get_mut(va.checked_sub(XT_RAM_BASE)? as usize)? = value;
    Some(())
}

/// A field of the listener node at `node`: a `u32` at `offset` (`NODE_PREV`, `NODE_NEXT` or
/// `NODE_VTABLE`).
fn node_u32(ram: &[u8], node: u32, offset: u32) -> Option<u32> {
    ram_u32(ram, node.checked_add(offset)?)
}

/// Whether the MIDI listener layout is the one these guards know: the V-Synth OS is resident
/// (`is_vsynth_os_in`), both nodes carry their vtables, and the ring has its fixed bounds.
#[must_use]
pub(crate) fn midi_layout_known(ram: &[u8]) -> bool {
    is_vsynth_os_in(ram)
        && ram_u32(ram, MIDI_RELAY_NODE_VA + NODE_VTABLE) == Some(MIDI_RELAY_VTABLE)
        && ram_u32(ram, CLOCK_RX_NODE_VA + NODE_VTABLE) == Some(CLOCK_RX_VTABLE)
        && ram_u32(ram, MIDI_RING_VA + RING_START) == Some(MIDI_RING_START_VA)
        && ram_u32(ram, MIDI_RING_VA + RING_END) == Some(MIDI_RING_END_VA)
}

/// Keep the relay first on the MIDI-in port: when the clock receiver is the head and the list is
/// exactly the receiver and the relay (two nodes, consistent links), move the head pointer to the
/// receiver's next node. Nothing is unlinked. Returns whether the head was moved.
pub(crate) fn keep_midi_relay_first(ram: &mut [u8]) -> bool {
    if !midi_layout_known(ram) {
        return false;
    }
    let (clock, relay) = (CLOCK_RX_NODE_VA, MIDI_RELAY_NODE_VA);
    let two_nodes = ram_u32(ram, MIDI_PORT_VA) == Some(clock)
        && node_u32(ram, clock, NODE_NEXT) == Some(relay)
        && node_u32(ram, clock, NODE_PREV) == Some(relay)
        && node_u32(ram, relay, NODE_NEXT) == Some(clock)
        && node_u32(ram, relay, NODE_PREV) == Some(clock)
        && ram_byte(ram, clock + CLOCK_RX_SUBSCRIBED) == Some(1);
    two_nodes && set_ram_u32(ram, MIDI_PORT_VA, relay).is_some()
}

/// The MIDI-in ring's read and write positions, when the layout is known and both lie inside the
/// ring on an entry boundary.
#[must_use]
pub(crate) fn midi_ring(ram: &[u8]) -> Option<MidiRing> {
    if !midi_layout_known(ram) {
        return None;
    }
    let in_ring = |pos: u32| (MIDI_RING_START_VA..MIDI_RING_END_VA).contains(&pos) && pos.is_multiple_of(4);
    let read = ram_u32(ram, MIDI_RING_VA + RING_READ).filter(|&pos| in_ring(pos))?;
    let write = ram_u32(ram, MIDI_RING_VA + RING_WRITE).filter(|&pos| in_ring(pos))?;
    let sysex = ram_byte(ram, MIDI_RING_VA + RING_SYSEX)? != 0;
    Some(MidiRing { read, write, sysex })
}

/// The MIDI-in ring as [`midi_ring`] reads it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MidiRing {
    pub read: u32,
    pub write: u32,
    /// A `SysEx` is being read (`RING_SYSEX` byte non-zero).
    pub sysex: bool,
}

/// Whether the relay heads the MIDI-in list: the relay alone on the port, or the relay with the clock
/// receiver linked behind it (both links consistent), on a known layout. The receiver's subscription
/// flag is not read: a receiver still queued to subscribe does not stop a park (see `ClockPark`).
#[must_use]
pub(crate) fn midi_relay_head(ram: &[u8]) -> bool {
    if !midi_layout_known(ram) {
        return false;
    }
    let (clock, relay) = (CLOCK_RX_NODE_VA, MIDI_RELAY_NODE_VA);
    if ram_u32(ram, MIDI_PORT_VA) != Some(relay) || node_u32(ram, relay, NODE_PREV) != node_u32(ram, relay, NODE_NEXT) {
        return false;
    }
    let alone = node_u32(ram, relay, NODE_NEXT) == Some(relay);
    let with_receiver = node_u32(ram, relay, NODE_NEXT) == Some(clock)
        && node_u32(ram, relay, NODE_PREV) == Some(clock)
        && node_u32(ram, clock, NODE_NEXT) == Some(relay)
        && node_u32(ram, clock, NODE_PREV) == Some(relay);
    alone || with_receiver
}

/// Whether the clock receiver is subscribed to the MIDI-in port: `Some(true)` or `Some(false)` from
/// its flag, `None` when the layout is unknown or the flag holds neither value.
#[must_use]
pub(crate) fn clock_rx_subscribed(ram: &[u8]) -> Option<bool> {
    if !midi_layout_known(ram) {
        return None;
    }
    match ram_byte(ram, CLOCK_RX_NODE_VA + CLOCK_RX_SUBSCRIBED)? {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
}

/// Whether the listener lists have the exact shape the hang leaves: the relay alone on the port,
/// and the clock receiver unlinked but still pointing at the relay, with its flag cleared.
#[must_use]
pub(crate) fn midi_hang_shape(ram: &[u8]) -> bool {
    midi_list_hang_shape(ram) && midi_ring(ram).is_some_and(|ring| !ring.sysex)
}

/// Where a clock-source `DT1` stands in the MIDI-in ring, judged against the ring's read position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClockDt1 {
    /// Not written into the ring since the push.
    Unwritten,
    /// Written, and the read position is before its first body entry.
    Unread,
    /// The read position is on one of its four body entries.
    AtRead,
    /// The read position is past its last body entry.
    Passed,
}

/// The ring address `by` bytes on from `va`, wrapping at the ring's end.
fn ring_at(va: u32, by: u32) -> u32 {
    let len = MIDI_RING_END_VA - MIDI_RING_START_VA;
    MIDI_RING_START_VA + (va - MIDI_RING_START_VA + by) % len
}

/// Whether the clock-source DT1 header (`PREFIX`, the clock-source address included) starts at entry `va`.
fn starts_clock_dt1(ram: &[u8], va: u32) -> bool {
    /// Header and clock-source address of the DT1 as the ring holds it, from its first entry.
    const PREFIX: [u8; 10] = [0xF0, 0x41, 0x10, 0x00, 0x53, 0x12, 0x02, 0x00, 0x00, 0x08];
    PREFIX.iter().enumerate().all(|(i, &b)| ram_byte(ram, ring_at(va, i as u32)) == Some(b))
}

/// The entries from `first` on, `entries` of them in ring order, that start a clock-source DT1.
fn clock_dt1_starts(ram: &[u8], first: u32, entries: u32) -> Vec<u32> {
    (0..entries).map(|k| ring_at(first, 4 * k)).filter(|&va| starts_clock_dt1(ram, va)).collect()
}

/// Where the clock-source `DT1` pushed when the ring's write position was `written_at` stands in the
/// MIDI-in ring (see [`ClockDt1`]). `None` when the layout is unknown.
#[must_use]
pub(crate) fn clock_dt1_state(ram: &[u8], written_at: u32) -> Option<ClockDt1> {
    /// Bytes from a DT1's first entry to its last body entry: the four body entries, and nothing after them
    /// (the next message's type-01 entry follows at the fifth).
    const TO_LAST_BODY: u32 = 4 * 3;
    let ring = midi_ring(ram)?;
    let len = MIDI_RING_END_VA - MIDI_RING_START_VA;
    // Entries written since the push: from the one after the recorded write to the current write.
    let written = (ring.write + len - written_at) % len;
    // The last DT1 pushed is the one the position is judged against: an earlier one still in the ring is
    // superseded by it.
    let Some(start) = clock_dt1_starts(ram, ring_at(written_at, 4), written / 4).last().copied() else {
        return Some(ClockDt1::Unwritten);
    };
    // The read position's distance past the DT1's first entry, when it is on the DT1's body.
    let past = (ring.read + len - start) % len;
    if past <= TO_LAST_BODY {
        return Some(ClockDt1::AtRead);
    }
    // Ahead of the read and within what is written: not read yet. Otherwise the read is beyond it.
    let ahead = (start + len - ring.read) % len;
    if ahead <= (ring.write + len - ring.read) % len {
        Some(ClockDt1::Unread)
    } else {
        Some(ClockDt1::Passed)
    }
}

/// Rewrite the clock-source DT1s the guest ring still holds to the internal value, with its checksum, so a
/// replayed backlog never subscribes the receiver. The DT1s scanned are those from three entries before the read
/// (a DT1 being read) up to the write. Returns how many were rewritten; `0` when the layout is unknown.
pub(crate) fn hold_clock_dt1(ram: &mut [u8]) -> usize {
    let Some(ring) = midi_ring(ram) else {
        return 0;
    };
    let len = MIDI_RING_END_VA - MIDI_RING_START_VA;
    let first = ring_at(ring.read, len - 12);
    let entries = (ring.write + len - first) % len / 4 + 1;
    let starts = clock_dt1_starts(ram, first, entries);
    let internal = crate::controllers::clock_source_message(false);
    for &start in &starts {
        for (i, &byte) in internal.iter().enumerate() {
            let _ = set_ram_byte(ram, ring_at(start, i as u32), byte);
        }
    }
    starts.len()
}

/// Drop the MIDI-in backlog a hang left unread: the read position moves to the write position. Only
/// when the layout is known and no `SysEx` is being read (its body waits for its F7). Returns
/// whether it drained.
pub(crate) fn drain_midi_ring(ram: &mut [u8]) -> bool {
    match midi_ring(ram) {
        Some(ring) if !ring.sysex => set_ram_u32(ram, MIDI_RING_VA + RING_READ, ring.write).is_some(),
        _ => false,
    }
}

/// Relink the clock receiver behind the relay (see [`rescue_midi_hang`]). Its subscription flag stays clear:
/// a clock-source `DT1` sent while the receiver is linked would insert it a second time, and a re-delivered
/// one would only clear the flag again. `None` when a write falls outside `ram`, which a checked shape never does.
fn relink_clock_receiver(ram: &mut [u8]) -> Option<()> {
    let (clock, relay) = (CLOCK_RX_NODE_VA, MIDI_RELAY_NODE_VA);
    set_ram_u32(ram, relay + NODE_NEXT, clock)?;
    set_ram_u32(ram, relay + NODE_PREV, clock)?;
    set_ram_u32(ram, clock + NODE_NEXT, relay)?;
    set_ram_u32(ram, clock + NODE_PREV, relay)
}

/// The list part of the hang's shape: the relay alone on the port and the receiver unlinked, pointing
/// at the relay (see `midi_hang_shape`, which also needs the ring not to be read in a `SysEx`).
#[must_use]
pub(crate) fn midi_list_hang_shape(ram: &[u8]) -> bool {
    if !midi_layout_known(ram) {
        return false;
    }
    let (clock, relay) = (CLOCK_RX_NODE_VA, MIDI_RELAY_NODE_VA);
    ram_u32(ram, MIDI_PORT_VA) == Some(relay)
        && node_u32(ram, relay, NODE_PREV) == Some(relay)
        && node_u32(ram, relay, NODE_NEXT) == Some(relay)
        && node_u32(ram, clock, NODE_PREV) == Some(relay)
        && node_u32(ram, clock, NODE_NEXT) == Some(relay)
        && ram_byte(ram, clock + CLOCK_RX_SUBSCRIBED) == Some(0)
}

/// Relink the receiver behind the relay when only the list is the hang's shape, whatever the `SysEx` byte
/// says (the rescue at the drain deadline, which drops nothing). Returns whether it relinked.
pub(crate) fn rescue_midi_list(ram: &mut [u8]) -> bool {
    midi_list_hang_shape(ram) && relink_clock_receiver(ram).is_some()
}

/// Undo a relink (see [`rescue_midi_list`]) once the ring has moved: the receiver is unlinked again, so the
/// list is the unsubscribed shape `midi_list_hang_shape` describes. Only a list linked as the relink left it
/// (receiver behind the relay, flag clear) is changed; a list already in that shape is left as it is. Returns
/// whether the list is in that shape afterwards.
pub(crate) fn unlink_relinked_receiver(ram: &mut [u8]) -> bool {
    if midi_list_hang_shape(ram) {
        return true;
    }
    if !midi_layout_known(ram) {
        return false;
    }
    let relay = MIDI_RELAY_NODE_VA;
    relinked_unsubscribed(ram)
        && set_ram_u32(ram, relay + NODE_NEXT, relay).is_some()
        && set_ram_u32(ram, relay + NODE_PREV, relay).is_some()
}

/// The receiver linked behind the relay with its subscription flag clear: the one list state a clock-source
/// `DT1` must not reach (see `relink_clock_receiver`).
fn relinked_unsubscribed(ram: &[u8]) -> bool {
    let (clock, relay) = (CLOCK_RX_NODE_VA, MIDI_RELAY_NODE_VA);
    ram_u32(ram, MIDI_PORT_VA) == Some(relay)
        && node_u32(ram, relay, NODE_NEXT) == Some(clock)
        && node_u32(ram, relay, NODE_PREV) == Some(clock)
        && node_u32(ram, clock, NODE_NEXT) == Some(relay)
        && node_u32(ram, clock, NODE_PREV) == Some(relay)
        && ram_byte(ram, clock + CLOCK_RX_SUBSCRIBED) == Some(0)
}

/// Whether a clock-source `DT1` is unsafe to send now: the receiver is relinked unsubscribed, or the layout
/// is unknown so the list cannot be checked.
#[must_use]
pub(crate) fn clock_rx_unsafe_to_write(ram: &[u8]) -> bool {
    !midi_layout_known(ram) || relinked_unsubscribed(ram)
}

/// End the hang: relink the clock receiver behind the relay, so the stuck broadcast reaches its
/// old head and returns. Only when `midi_hang_shape` holds. Returns whether it relinked.
pub(crate) fn rescue_midi_hang(ram: &mut [u8]) -> bool {
    midi_hang_shape(ram) && relink_clock_receiver(ram).is_some()
}

fn rp(ram: &[u8], va: u32, pid: usize) -> i32 {
    read_param(ram, va, pid).unwrap_or(0)
}

/// Whether the pad's Hold switch is on. It sits in the arpeggio block at `arp_va`.
fn read_pad_hold(ram: &[u8], arp_va: u32) -> bool {
    rp(ram, arp_va, PAD_HOLD_PID) != 0
}

/// The arpeggio pattern lines in the arpeggio block at `arp_va`, as raw step bytes. A line that
/// lies outside `ram` reads as empty.
fn read_arp_lines(ram: &[u8], arp_va: u32) -> [ArpLine; ARP_LINES] {
    let base = arp_va.saturating_sub(XT_RAM_BASE) as usize + ARP_LINES_OFFSET;
    std::array::from_fn(|r| {
        let at = base + ARP_LINE_STRIDE * r;
        let Some(raw) = ram.get(at..at + 1 + ARP_STEPS) else {
            return ArpLine::default();
        };
        let mut steps = [0u8; ARP_STEPS];
        steps.copy_from_slice(&raw[1..]);
        ArpLine { ctrl: raw[0] & 0x80 != 0, number: raw[0] & 0x7F, steps }
    })
}

/// The arpeggio pattern and its common settings, from the arpeggio block at `arp_va`.
fn read_arp(ram: &[u8], arp_va: u32) -> ArpState {
    ArpState {
        motif: rp(ram, arp_va, 0x0430).clamp(0, 255) as u8,
        duration: rp(ram, arp_va, 0x0431).clamp(0, 255) as u8,
        shuffle_rate: rp(ram, arp_va, 0x0432).clamp(0, 255) as u8,
        shuffle_res: rp(ram, arp_va, 0x0433).clamp(0, 255) as u8,
        kbd_velo: rp(ram, arp_va, 0x0434).clamp(0, 255) as u8,
        octave_range: rp(ram, arp_va, 0x0435).clamp(-3, 3) as i8,
        grid: rp(ram, arp_va, 0x0436).clamp(0, 255) as u8,
        end_point: rp(ram, arp_va, 0x0437).clamp(0, 31) as u8,
        lines: read_arp_lines(ram, arp_va),
    }
}

fn read_matrix(ram: &[u8], patch_va: u32) -> [MatrixSlot; MATRIX_SLOTS] {
    std::array::from_fn(|slot| {
        let field = |f: MatrixField| rp(ram, patch_va, matrix_pid(slot, f));
        MatrixSlot {
            source: field(MatrixField::Source).clamp(0, 127) as u8,
            dest1: field(MatrixField::Dest1).clamp(0, 127) as u8,
            sens1: field(MatrixField::Sens1).clamp(-63, 63) as i8,
            dest2: field(MatrixField::Dest2).clamp(0, 127) as u8,
            sens2: field(MatrixField::Sens2).clamp(-63, 63) as i8,
        }
    })
}

fn read_env(ram: &[u8], env_va: u32, offset: usize) -> EnvState {
    let base = 0x0314 + offset;
    EnvState {
        attack: rp(ram, env_va, base).clamp(0, 144) as u8,
        decay: rp(ram, env_va, base + 2).clamp(0, 144) as u8,
        sustain: rp(ram, env_va, base + 4).clamp(0, 127) as u8,
        release: rp(ram, env_va, base + 5).clamp(0, 144) as u8,
    }
}

fn read_lfo(ram: &[u8], lfo_va: u32, offset: usize) -> LfoState {
    let base = 0x03BE + offset;
    LfoState {
        wave: rp(ram, lfo_va, base).clamp(0, 7) as u8,
        rate: rp(ram, lfo_va, base + 1).clamp(0, 144) as u8,
        delay: rp(ram, lfo_va, base + 4).clamp(0, 127) as u8,
        key_sync: rp(ram, lfo_va, base + 7) != 0,
    }
}

fn read_cosm(ram: &[u8], cosm_va: u32, env_va: u32, env_off: usize, lfo_va: u32, lfo_off: usize) -> CosmState {
    let mut params = [0i16; 16];
    for (i, slot) in params.iter_mut().enumerate() {
        *slot = rp(ram, cosm_va, 0x03E9 + i * 4).clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
    }
    CosmState {
        sw: rp(ram, cosm_va, 0x03E7) != 0,
        cosm_type: rp(ram, cosm_va, 0x03E8).clamp(0, (COSM_TYPES.len() - 1) as i32) as u8,
        params,
        env: read_env(ram, env_va, env_off),
        lfo: read_lfo(ram, lfo_va, lfo_off),
    }
}

fn read_osc(ram: &[u8], zone_va: u32, env_va: u32, lfo_va: u32, is_osc2: bool) -> OscState {
    let d = if is_osc2 { 0x34 } else { 0x00 };
    let det_pid = if is_osc2 { 0x0310 } else { 0x030D };
    let env_off = if is_osc2 { 0x34 } else { 0x00 };
    let tva_env_off = if is_osc2 { 0x5B } else { 0x27 };
    let lfo_off = if is_osc2 { 0x08 } else { 0x00 };

    OscState {
        sw: rp(ram, zone_va, 0x02A4 + d) != 0,
        osc_type: rp(ram, zone_va, 0x02A5 + d).clamp(0, 2) as u8,
        pitch: rp(ram, zone_va, 0x02A7 + d).clamp(-63, 63) as i8,
        pitch_lfo: rp(ram, zone_va, 0x02A9 + d).clamp(-63, 63) as i8,
        pitch_env: rp(ram, zone_va, 0x02AA + d).clamp(-63, 63) as i8,
        coarse: rp(ram, zone_va, 0x02AB + d).clamp(-48, 48) as i8,
        fine: rp(ram, zone_va, 0x02AC + d).clamp(-50, 50) as i8,
        level: rp(ram, zone_va, 0x02AE + d).clamp(0, 127) as u8,
        level_lfo: rp(ram, zone_va, 0x02B0 + d).clamp(-63, 63) as i8,
        ana_wave: rp(ram, zone_va, 0x02B1 + d).clamp(0, (ANALOG_WAVES.len() - 1) as i32) as u8,
        impact: rp(ram, zone_va, 0x02B2 + d).clamp(0, 40) as u8,
        pw: rp(ram, zone_va, 0x02B3 + d).clamp(-63, 63) as i8,
        pw_lfo: rp(ram, zone_va, 0x02B5 + d).clamp(-63, 63) as i8,
        pw_env: rp(ram, zone_va, 0x02B6 + d).clamp(-63, 63) as i8,
        fat: rp(ram, zone_va, 0x02B7 + d).clamp(0, 127) as u8,
        fat_lfo: rp(ram, zone_va, 0x02B9 + d).clamp(-63, 63) as i8,
        fat_env: rp(ram, zone_va, 0x02BA + d).clamp(-63, 63) as i8,
        detune: rp(ram, zone_va, det_pid).clamp(-63, 63) as i8,
        sub_oct: rp(ram, zone_va, det_pid + 1).clamp(0, 3) as u8,
        sub_lvl: rp(ram, zone_va, det_pid + 2).clamp(0, 127) as u8,
        wave_num: rp(ram, zone_va, 0x02BB + d).clamp(0, 999) as u16,
        time: rp(ram, zone_va, 0x02C7 + d).clamp(-63, 63) as i8,
        time_lfo: rp(ram, zone_va, 0x02C9 + d).clamp(-63, 63) as i8,
        time_env: rp(ram, zone_va, 0x02CA + d).clamp(-63, 63) as i8,
        formant: rp(ram, zone_va, 0x02CC + d).clamp(-63, 63) as i8,
        formant_lfo: rp(ram, zone_va, 0x02CE + d).clamp(-63, 63) as i8,
        formant_env: rp(ram, zone_va, 0x02CF + d).clamp(-63, 63) as i8,
        tempo_sync: rp(ram, zone_va, 0x02D0 + d) != 0,
        robot: rp(ram, zone_va, 0x02D1 + d) != 0,
        play_mode: rp(ram, zone_va, 0x02D2 + d).clamp(0, 7) as u8,
        loop_mode: rp(ram, zone_va, 0x02D3 + d).clamp(0, 7) as u8,
        vari_sw: rp(ram, zone_va, 0x02D4 + d) != 0,
        lfo: read_lfo(ram, lfo_va, lfo_off),
        pitch_adsr: read_env(ram, env_va, env_off),
        tva_adsr: read_env(ram, env_va, tva_env_off),
    }
}

impl SynthState {
    /// Read a fresh snapshot of the live V-Synth XT Temporary Patch from `m.board.xt_ram`.
    /// Returns `None` if V-Synth XT OS 2.02 is not currently active (e.g. VC-1 / VC-2 mode).
    #[must_use]
    pub fn read_from_machine(m: &Machine) -> Option<Self> {
        if !is_vsynth_os_active(m) {
            return None;
        }
        let ram = &m.board.xt_ram;

        let bank_lsb = rp(ram, SETUP_BASE_VA, 0x0001).clamp(0, 3) as u16;
        let pc = rp(ram, SETUP_BASE_VA, 0x0002).clamp(0, 127) as u16;
        let patch_num = (bank_lsb << 7) | pc;

        let mut name_bytes = Vec::with_capacity(12);
        for i in 0..12 {
            let ch = rp(ram, PATCH_BASE_VA, 0x0103 + i).clamp(32, 126) as u8;
            name_bytes.push(ch);
        }
        let patch_name = String::from_utf8_lossy(&name_bytes).trim_end().to_owned();

        let mut mfx_params = [0i16; 16];
        for (i, slot) in mfx_params.iter_mut().enumerate() {
            *slot = rp(ram, MFX_BASE_VA, 0x017B + i * 4).clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        }
        let mut cho_params = [0i16; 8];
        for (i, slot) in cho_params.iter_mut().enumerate() {
            *slot = rp(ram, CHO_BASE_VA, 0x01FF + i * 4).clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        }
        let mut rev_params = [0i16; 8];
        for (i, slot) in rev_params.iter_mut().enumerate() {
            *slot = rp(ram, REV_BASE_VA, 0x0232 + i * 4).clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        }

        let mut zone_splits = [0u8; 15];
        for (i, slot) in zone_splits.iter_mut().enumerate() {
            *slot = rp(ram, PATCH_BASE_VA, 0x0124 + i).clamp(0, 127) as u8;
        }

        let mut zones = [ZoneState::default(); 16];
        for (z, zone) in zones.iter_mut().enumerate() {
            let zu = z as u32;
            let zone_va = ZONE_BASE_VA + zu * ZONE_STRIDE;
            let env_va = ENV_BASE_VA + zu * ENV_STRIDE;
            let lfo_va = LFO_BASE_VA + zu * LFO_STRIDE;
            let c1_va = COSM1_BASE_VA + zu * COSM_STRIDE;
            let c2_va = COSM2_BASE_VA + zu * COSM_STRIDE;

            *zone = ZoneState {
                structure: rp(ram, zone_va, 0x0293).clamp(0, 2) as u8,
                mod_sw: rp(ram, zone_va, 0x0294) != 0,
                mod_type: rp(ram, zone_va, 0x0295).clamp(0, (MOD_TYPES.len() - 1) as i32) as u8,
                mod_orig_lvl: rp(ram, zone_va, 0x0296).clamp(0, 127) as u8,
                mod_atk: rp(ram, zone_va, 0x0297).clamp(0, 127) as u8,
                mod_rel: rp(ram, zone_va, 0x0298).clamp(0, 127) as u8,
                tva_sw: rp(ram, zone_va, 0x0299) != 0,
                tva_level: rp(ram, zone_va, 0x029A).clamp(0, 127) as u8,
                tva_lvl_lfo: rp(ram, zone_va, 0x029C).clamp(-63, 63) as i8,
                tva_pan: rp(ram, zone_va, 0x029D).clamp(0, 127) as u8,
                tva_pan_lfo: rp(ram, zone_va, 0x029F).clamp(-63, 63) as i8,
                mfx_send: rp(ram, zone_va, 0x02A0).clamp(0, 127) as u8,
                cho_send: rp(ram, zone_va, 0x02A1).clamp(0, 127) as u8,
                rev_send: rp(ram, zone_va, 0x02A2).clamp(0, 127) as u8,
                tva_env: read_env(ram, env_va, 0x9C),
                tva_lfo: read_lfo(ram, lfo_va, 0x20),
                osc1: read_osc(ram, zone_va, env_va, lfo_va, false),
                osc2: read_osc(ram, zone_va, env_va, lfo_va, true),
                cosm1: read_cosm(ram, c1_va, env_va, 0x68, lfo_va, 0x10),
                cosm2: read_cosm(ram, c2_va, env_va, 0x82, lfo_va, 0x18),
            };
        }

        Some(Self {
            generation: 0,
            patch_num,
            patch_name,
            category: rp(ram, PATCH_BASE_VA, 0x010F).clamp(0, 15) as u8,
            coarse_tune: rp(ram, PATCH_BASE_VA, 0x0110).clamp(-48, 48) as i8,
            fine_tune: rp(ram, PATCH_BASE_VA, 0x0111).clamp(-50, 50) as i8,
            octave_shift: rp(ram, PATCH_BASE_VA, 0x0112).clamp(-3, 3) as i8,
            mono_poly: rp(ram, PATCH_BASE_VA, 0x0113).clamp(0, 1) as u8,
            legato: rp(ram, PATCH_BASE_VA, 0x0114) != 0,
            porta_sw: rp(ram, PATCH_BASE_VA, 0x0115) != 0,
            porta_time: rp(ram, PATCH_BASE_VA, 0x0118).clamp(0, 127) as u8,
            tempo_x10: rp(ram, PATCH_BASE_VA, 0x011A).clamp(200, 2500) as u16,
            bend_up: rp(ram, PATCH_BASE_VA, 0x011E).clamp(0, 48) as u8,
            bend_down: rp(ram, PATCH_BASE_VA, 0x011F).clamp(0, 48) as u8,
            mfx_sw: rp(ram, PATCH_BASE_VA, 0x0120) != 0,
            cho_sw: rp(ram, PATCH_BASE_VA, 0x0121) != 0,
            rev_sw: rp(ram, PATCH_BASE_VA, 0x0122) != 0,
            arp_sw: rp(ram, ARP_BASE_VA, 0x042E) != 0,
            arp_hold: rp(ram, ARP_BASE_VA, 0x042F) != 0,
            pad_hold: read_pad_hold(ram, ARP_BASE_VA),
            arp: read_arp(ram, ARP_BASE_VA),
            mfx_type: rp(ram, MFX_BASE_VA, 0x0177).clamp(0, (MFX_TYPES.len() - 1) as i32) as u8,
            mfx_level: rp(ram, MFX_BASE_VA, 0x0178).clamp(0, 127) as u8,
            mfx_cho_send: rp(ram, MFX_BASE_VA, 0x0179).clamp(0, 127) as u8,
            mfx_rev_send: rp(ram, MFX_BASE_VA, 0x017A).clamp(0, 127) as u8,
            mfx_params,
            cho_type: rp(ram, CHO_BASE_VA, 0x01FC).clamp(0, (CHORUS_TYPES.len() - 1) as i32) as u8,
            cho_level: rp(ram, CHO_BASE_VA, 0x01FD).clamp(0, 127) as u8,
            cho_rev_send: rp(ram, CHO_BASE_VA, 0x01FE).clamp(0, 127) as u8,
            cho_params,
            rev_type: rp(ram, REV_BASE_VA, 0x0230).clamp(0, (REVERB_TYPES.len() - 1) as i32) as u8,
            rev_level: rp(ram, REV_BASE_VA, 0x0231).clamp(0, 127) as u8,
            rev_params,
            zone_splits,
            zones,
            matrix: read_matrix(ram, PATCH_BASE_VA),
            sysex: Arc::new(SysexImage::read(ram)),
        })
    }

    /// Compare all synth parameters while ignoring `generation`.
    #[must_use]
    pub fn same_params(&self, other: &Self) -> bool {
        let mut a = self.clone();
        let mut b = other.clone();
        a.generation = 0;
        b.generation = 0;
        a == b
    }
}

/// The name of user patch `slot` as stored in its body, or `None` if a character is missing or not
/// printable. Read raw, like [`read_param`] but without its range clamp, so a name that the firmware
/// stores outside the clamp range still shows.
fn slot_name(xt_ram: &[u8], slot: usize) -> Option<String> {
    if slot >= SLOTS {
        return None;
    }
    let block_va = XT_RAM_BASE + u32::try_from(SLOT_BASE + slot * BODY_LEN).ok()?;
    let mut name = String::with_capacity(12);
    for pid in 0x0103..0x010F {
        let d = desc(xt_ram, last_nibble(xt_ram, pid)?)?;
        let c = stored_bits(xt_ram, block_va, &d)? as i32 - d.zoff;
        let c = u8::try_from(c).ok().filter(|c| (0x20..=0x7E).contains(c))?;
        name.push(char::from(c));
    }
    Some(name.trim().to_owned())
}

/// The category of user patch `slot`, an index into [`CATEGORIES`].
fn slot_category(xt_ram: &[u8], slot: usize) -> Option<u8> {
    let start = SLOT_BASE + slot * BODY_LEN;
    let value = ParamField::from_table(xt_ram, 0x010F)?.read(xt_ram.get(start..start + BODY_LEN)?)?;
    u8::try_from(value).ok().filter(|&c| usize::from(c) < CATEGORIES.len())
}

/// Write `name` into the patch body `body` (RAM layout) where the OS's table in `xt_ram` puts the
/// name's 12 characters: padded with spaces and cut to fit, with a space for a character the synth
/// cannot show. `false` when the table has no such fields.
pub(crate) fn write_body_name(xt_ram: &[u8], body: &mut [u8; BODY_LEN], name: &str) -> bool {
    let mut chars = name.chars().map(|c| if matches!(c, ' '..='~') { c as i32 } else { i32::from(b' ') });
    (0x0103..0x010F).all(|pid| {
        let c = chars.next().unwrap_or(i32::from(b' '));
        ParamField::from_table(xt_ram, pid).is_some_and(|f| f.write(body, c))
    })
}

/// Write `category` into the patch body `body`. `false` for one the OS has not, or with no such field.
pub(crate) fn write_body_category(xt_ram: &[u8], body: &mut [u8; BODY_LEN], category: u8) -> bool {
    usize::from(category) < CATEGORIES.len()
        && ParamField::from_table(xt_ram, 0x010F).is_some_and(|f| f.write(body, i32::from(category)))
}

/// Give the temporary patch the name and category `saved` holds and clear its edited mark, after `saved` was made
/// from it. The sound parameters are left as they are.
pub(crate) fn relabel_edit_buffer(xt_ram: &mut [u8], saved: &[u8; BODY_LEN]) -> bool {
    let Some(mut body) = edit_buffer(xt_ram) else { return false };
    for pid in 0x0103..=0x010F {
        let Some(f) = ParamField::from_table(xt_ram, pid) else { return false };
        if !f.read(saved).is_some_and(|c| f.write(&mut body, c)) {
            return false;
        }
    }
    body[0] = 0;
    xt_ram[EDIT_BUFFER..EDIT_BUFFER + BODY_LEN].copy_from_slice(&body);
    true
}

/// The names of the 512 user patch slots, in slot order. `None` unless the V-Synth OS is running and
/// every slot holds a readable name, which also confirms that this OS keeps its patches at `SLOT_BASE`.
#[must_use]
pub fn user_slot_names(m: &Machine) -> Option<Vec<String>> {
    if !is_vsynth_os_active(m) {
        return None;
    }
    (0..SLOTS).map(|slot| slot_name(&m.board.xt_ram, slot)).collect()
}

/// Offset in `xt_ram` of the temporary patch, laid out like a user slot.
pub(crate) const EDIT_BUFFER: usize = (PATCH_BASE_VA - XT_RAM_BASE) as usize;
/// Offset of zone 0's record inside a patch body in RAM layout, and the stride of the 16 records.
pub(crate) const BODY_ZONE_OFFSET: usize = (ZONE_BASE_VA - PATCH_BASE_VA) as usize;
pub(crate) const BODY_ZONE_STRIDE: usize = ZONE_STRIDE as usize;
const _: () = assert!(BODY_ZONE_OFFSET == crate::p00::HEAD_LEN && BODY_ZONE_STRIDE == crate::p00::RAM_ZONE_LEN);

/// The temporary patch (what the OS plays and edits) as a body in RAM layout. `None` if `xt_ram` is
/// too small.
#[must_use]
pub fn edit_buffer(xt_ram: &[u8]) -> Option<[u8; BODY_LEN]> {
    xt_ram.get(EDIT_BUFFER..EDIT_BUFFER + BODY_LEN)?.try_into().ok()
}

/// Set the OS's "edited" mark of the temporary patch (byte 0 of the edit buffer; 0 = unedited).
/// Only the mark: what the OS plays is not changed by writing the edit buffer (it plays a patch as
/// it loads it from a slot). `false`, writing nothing, if `xt_ram` is too small.
#[must_use]
pub fn write_edit_mark(xt_ram: &mut [u8], mark: u8) -> bool {
    match xt_ram.get_mut(EDIT_BUFFER) {
        Some(b) => {
            *b = mark;
            true
        }
        None => false,
    }
}

/// User patch `slot` (0-based) as a body in RAM layout. `None` past the last slot or the end of `xt_ram`.
#[must_use]
pub fn user_slot(xt_ram: &[u8], slot: usize) -> Option<[u8; BODY_LEN]> {
    if slot >= SLOTS {
        return None;
    }
    let start = SLOT_BASE + slot * BODY_LEN;
    xt_ram.get(start..start + BODY_LEN)?.try_into().ok()
}

/// The user slots whose body in `xt_ram` differs from the same slot in `base_xt_ram` (the boot
/// snapshot's), in slot order, as `(slot, body)`. A slot the base is too short to hold counts as
/// changed; one `xt_ram` is too short to hold is left out.
#[must_use]
pub fn changed_slots(xt_ram: &[u8], base_xt_ram: &[u8]) -> Vec<(u16, [u8; BODY_LEN])> {
    (0..SLOTS)
        .filter_map(|slot| {
            let body = user_slot(xt_ram, slot)?;
            let same = user_slot(base_xt_ram, slot).is_some_and(|base| base == body);
            (!same).then_some((slot as u16, body))
        })
        .collect()
}

/// The selected patch (0-based, `0..=511`), as the OS keeps it: Part 1's bank LSB and program
/// number in the setup block (`pid 1` and `pid 2`), the place [`SynthState::read_from_machine`]
/// reads `patch_num` from. Bank Select LSB `n` and Program Change `p` select patch `128 n + p`
/// ([`midi_select_patch`]). `None` when the descriptor table has no entry for either, or a value is
/// out of range (another OS, or the OS still starting).
#[must_use]
pub fn current_patch(xt_ram: &[u8]) -> Option<u16> {
    let bank = read_param(xt_ram, SETUP_BASE_VA, 0x0001).filter(|b| (0..=3).contains(b))?;
    let program = read_param(xt_ram, SETUP_BASE_VA, 0x0002).filter(|p| (0..=127).contains(p))?;
    Some(((bank as u16) << 7) | program as u16)
}

/// Copy the patch memory a preset is saved from into `out`: the temporary patch (the edit buffer),
/// then the 512 user slots, each as a body in RAM layout. Returns the selected patch
/// ([`current_patch`]) when the V-Synth OS runs in `xt_ram` with a patch layout it recognises;
/// otherwise `out` is cleared and `None` is returned. Within [`PRESET_BYTES`] of capacity, `out`
/// never reallocates, so the copy is safe on the audio worker.
#[must_use]
pub fn copy_patch_memory(xt_ram: &[u8], out: &mut Vec<u8>) -> Option<u16> {
    out.clear();
    if !is_vsynth_os_in(xt_ram) || PatchLayout::from_xt_ram(xt_ram).is_none() {
        return None;
    }
    let patch = current_patch(xt_ram)?;
    let edit = xt_ram.get(EDIT_BUFFER..EDIT_BUFFER + BODY_LEN)?;
    let slots = xt_ram.get(SLOT_BASE..SLOT_BASE + SLOTS * BODY_LEN)?;
    out.extend_from_slice(edit);
    out.extend_from_slice(slots);
    Some(patch)
}

/// An `xt_ram` the V-Synth OS checks accept, with patch `patch` selected: every descriptor a plain
/// 7-bit field, Patch Name's first two the OS's own (its signature). The slots are all zero.
#[cfg(test)]
pub(crate) fn os_ram_selecting(patch: u8) -> Vec<u8> {
    let mut ram = vec![0u8; EDIT_BUFFER + BODY_LEN];
    let table = (DESC_TABLE_VA - XT_RAM_BASE) as usize;
    for pid in 0..0x0300usize {
        let boff = if pid < 3 { pid as u8 } else { 0 };
        let at = table + pid * 12;
        ram[at..at + 12].copy_from_slice(&[boff, 0, 7, 0, 0, 0, 0, 0, 0, 0, 0x7F, 0]);
    }
    let name0 = table + 0x0103 * 12;
    ram[name0..name0 + 12].copy_from_slice(&[0x01, 0x00, 0x07, 0x00, 0x00, 0x00, 0x20, 0x00, 0x20, 0x00, 0x7F, 0x00]);
    ram[name0 + 12..name0 + 24].copy_from_slice(&[0x01, 0x00, 0x07, 0x07, 0x00, 0x00, 0x20, 0x00, 0x20, 0x00, 0x7F, 0x00]);
    // Part 1's program is the setup block's pid 2 (see `current_patch`): a 7-bit field at byte 2.
    ram[(SETUP_BASE_VA - XT_RAM_BASE) as usize + 2] = patch << 1;
    ram
}

#[cfg(test)]
/// Make the MIDI layout unknown (the relay's vtable no longer matches), so no list check can pass.
pub(crate) fn break_midi_layout(ram: &mut [u8]) {
    set_ram_u32(ram, MIDI_RELAY_NODE_VA + NODE_VTABLE, 0).expect("in test RAM");
}

/// `os_ram_selecting(0)` with the MIDI listener layout: both vtables, the ring bounds, and the
/// port list `order` (node addresses, head first; empty: no list), linked as a circular list. The
/// receiver's flag is 1 when it is in `order`. Ring read == write == `MIDI_RING_START_VA`.
#[cfg(test)]
pub(crate) fn midi_ram(order: &[u32]) -> Vec<u8> {
    let mut ram = os_ram_selecting(0);
    let set = |ram: &mut Vec<u8>, va: u32, value: u32| set_ram_u32(ram, va, value).expect("in test RAM");
    set(&mut ram, MIDI_RELAY_NODE_VA + NODE_VTABLE, MIDI_RELAY_VTABLE);
    set(&mut ram, CLOCK_RX_NODE_VA + NODE_VTABLE, CLOCK_RX_VTABLE);
    set(&mut ram, MIDI_RING_VA + RING_START, MIDI_RING_START_VA);
    set(&mut ram, MIDI_RING_VA + RING_END, MIDI_RING_END_VA);
    set(&mut ram, MIDI_RING_VA + RING_READ, MIDI_RING_START_VA);
    set(&mut ram, MIDI_RING_VA + RING_WRITE, MIDI_RING_START_VA);
    let n = order.len();
    set(&mut ram, MIDI_PORT_VA, order.first().copied().unwrap_or(0));
    for (i, &node) in order.iter().enumerate() {
        set(&mut ram, node + NODE_NEXT, order[(i + 1) % n]);
        set(&mut ram, node + NODE_PREV, order[(i + n - 1) % n]);
    }
    let flag = u8::from(order.contains(&CLOCK_RX_NODE_VA));
    set_ram_byte(&mut ram, CLOCK_RX_NODE_VA + CLOCK_RX_SUBSCRIBED, flag).expect("in test RAM");
    ram
}

/// The healthy listener list: the relay first, the clock receiver subscribed behind it.
#[cfg(test)]
pub(crate) fn healthy_midi_ram() -> Vec<u8> {
    midi_ram(&[MIDI_RELAY_NODE_VA, CLOCK_RX_NODE_VA])
}

/// The listener shape the clock-source hang leaves, with the ring empty: the receiver removed as
/// head, the relay alone on the port. The receiver keeps its links to the relay, and its flag is
/// cleared.
#[cfg(test)]
pub(crate) fn hung_midi_ram() -> Vec<u8> {
    let mut ram = midi_ram(&[CLOCK_RX_NODE_VA, MIDI_RELAY_NODE_VA]);
    set_ram_u32(&mut ram, MIDI_PORT_VA, MIDI_RELAY_NODE_VA).expect("in test RAM");
    set_ram_u32(&mut ram, MIDI_RELAY_NODE_VA + NODE_PREV, MIDI_RELAY_NODE_VA).expect("in test RAM");
    set_ram_u32(&mut ram, MIDI_RELAY_NODE_VA + NODE_NEXT, MIDI_RELAY_NODE_VA).expect("in test RAM");
    set_ram_byte(&mut ram, CLOCK_RX_NODE_VA + CLOCK_RX_SUBSCRIBED, 0).expect("in test RAM");
    ram
}

/// Empty the MIDI-in port: the list is no longer the hang's shape.
#[cfg(test)]
pub(crate) fn unlink_midi_list(ram: &mut [u8]) {
    set_ram_u32(ram, MIDI_PORT_VA, 0).expect("in test RAM");
}

/// Set the MIDI-in ring's SysEx-in-progress byte.
#[cfg(test)]
pub(crate) fn set_midi_ring_sysex(ram: &mut [u8], sysex: bool) {
    set_ram_byte(ram, MIDI_RING_VA + RING_SYSEX, u8::from(sysex)).expect("in test RAM");
}

/// Set the MIDI-in ring's read position to entry `step` and, when `pending`, its write position one
/// entry on (otherwise both stay at the read).
#[cfg(test)]
pub(crate) fn set_midi_ring(ram: &mut [u8], step: u32, pending: bool) {
    let read = MIDI_RING_START_VA + 4 * step;
    let write = if pending { read + 4 } else { read };
    set_ram_u32(ram, MIDI_RING_VA + RING_READ, read).expect("in test RAM");
    set_ram_u32(ram, MIDI_RING_VA + RING_WRITE, write).expect("in test RAM");
}

/// Write a clock-source `DT1` into the MIDI-in ring from entry `step`, as the OS's dump shows it: a
/// type-01 entry before it (entry `step - 1`), then its 13 bytes packed four to an entry (`f0 41 10 00 |
/// 53 12 02 00 | 00 08 00 76 | f7`), with nothing after the body.
#[cfg(test)]
pub(crate) fn put_clock_dt1(ram: &mut [u8], step: u32) {
    let bytes = [
        0x01, 0x0F, 0x18, 0x03, 0xF0, 0x41, 0x10, 0x00, 0x53, 0x12, 0x02, 0x00, 0x00, 0x08, 0x00, 0x76, 0xF7, 0,
        0, 0,
    ];
    let len = MIDI_RING_END_VA - MIDI_RING_START_VA;
    let first = (4 * step + len - 4) % len;
    for (i, byte) in bytes.into_iter().enumerate() {
        set_ram_byte(ram, MIDI_RING_START_VA + (first + i as u32) % len, byte).expect("in test RAM");
    }
}

/// Write the bytes of a DT1 into the MIDI-in ring from entry `step`, with no type-01 entry before it.
#[cfg(test)]
pub(crate) fn put_dt1_at(ram: &mut [u8], step: u32, dt1: &[u8]) {
    let len = MIDI_RING_END_VA - MIDI_RING_START_VA;
    for (i, &byte) in dt1.iter().enumerate() {
        set_ram_byte(ram, MIDI_RING_START_VA + (4 * step + i as u32) % len, byte).expect("in test RAM");
    }
}

/// The 13 bytes of the DT1 at ring entry `step`.
#[cfg(test)]
pub(crate) fn ring_dt1_bytes(ram: &[u8], step: u32) -> Vec<u8> {
    let len = MIDI_RING_END_VA - MIDI_RING_START_VA;
    (0..13).map(|i| ram_byte(ram, MIDI_RING_START_VA + (4 * step + i) % len).expect("in test RAM")).collect()
}

/// Set the MIDI-in ring's read and write positions to entries `read` and `write`.
#[cfg(test)]
pub(crate) fn set_midi_ring_span(ram: &mut [u8], read: u32, write: u32) {
    set_ram_u32(ram, MIDI_RING_VA + RING_READ, MIDI_RING_START_VA + 4 * read).expect("in test RAM");
    set_ram_u32(ram, MIDI_RING_VA + RING_WRITE, MIDI_RING_START_VA + 4 * write).expect("in test RAM");
}

/// Set the clock receiver's subscription flag.
#[cfg(test)]
pub(crate) fn set_clock_rx_subscribed(ram: &mut [u8], flag: u8) {
    set_ram_byte(ram, CLOCK_RX_NODE_VA + CLOCK_RX_SUBSCRIBED, flag).expect("in test RAM");
}

/// Offset between a wave number and the id the OS gives a sample it holds in sample RAM.
const SAMPLE_ID_BASE: u32 = 2999;
/// Bytes from a sample record's id to its edited flag, and to its NUL-terminated name.
const SAMPLE_EDITED_AT: usize = 0x30;
const SAMPLE_NAME_AT: usize = 0x34;
const SAMPLE_NAME_LEN: usize = 16;
/// Words of a sample record that are always zero, words that hold `SDRAM` pointers, and words that
/// hold pointers only for a sample encoded for `VariPhrase` (zero otherwise).
const SAMPLE_ZERO_WORDS: [usize; 3] = [0x04, 0x28, 0x2C];
const SAMPLE_POINTER_WORDS: [usize; 2] = [0x08, 0x10];
const SAMPLE_ENCODED_WORDS: [usize; 3] = [0x0C, 0x14, 0x1C];
/// Words of a sample record that hold the start and the end of its audio in `SDRAM`. For a plain
/// sample the span is the WAV's `data` chunk plus about 150 bytes (measured on the real OS).
const SAMPLE_START_AT: usize = 0x18;
const SAMPLE_END_AT: usize = 0x24;
/// The SH-4 P1 addresses of `SDRAM`.
const SDRAM_P1: std::ops::Range<u32> = 0x8C00_0000..0x9000_0000;

/// A sample the OS holds in sample RAM.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UserSample {
    /// Its wave number.
    pub number: u16,
    pub name: String,
    /// The OS's "edited" mark (the `*` before the number in its sample list): set on an imported
    /// or sampled take until the project is saved, clear on one loaded from the disk.
    pub edited: bool,
    /// Bytes of audio the OS holds for it (0 when the record's pointers do not say): about the
    /// size of the WAV file Save Project writes for a plain sample, less its header.
    pub bytes: u64,
}

/// The samples the OS holds in sample RAM (`SDRAM`), by wave number: imported, sampled, or loaded
/// from the project. Preset waves are not included.
///
/// The OS keeps one record per sample on its heap: a 32-bit id (`2999 + number`), zero words and
/// `SDRAM` pointers at fixed places (three more pointers for an encoded sample, zero for a plain
/// one), the edited flag at `+0x30` and the name at `+0x34`. No table of
/// the records was found, so this scans `SDRAM` for that shape. On the real OS it found exactly
/// the imported and the loaded samples and nothing else; the shape (an id in a narrow range, six
/// zero words, two pointers, a 0/1 flag and a printable name) does not occur in audio data by
/// chance in practice. A record of a sample the OS has since deleted could still match, so callers
/// use the result only to avoid numbers and to warn, never to delete.
#[must_use]
pub fn user_samples(sdram: &[u8]) -> Vec<UserSample> {
    let mut found = BTreeMap::new();
    let end = sdram.len().saturating_sub(SAMPLE_NAME_AT + SAMPLE_NAME_LEN);
    for at in (0..end).step_by(4) {
        let word = |o: usize| u32::from_le_bytes([sdram[at + o], sdram[at + o + 1], sdram[at + o + 2], sdram[at + o + 3]]);
        let Some(number) = word(0).checked_sub(SAMPLE_ID_BASE).filter(|n| (1..=999).contains(n)) else { continue };
        let edited = match word(SAMPLE_EDITED_AT) {
            0 => false,
            1 => true,
            _ => continue,
        };
        if SAMPLE_ZERO_WORDS.iter().any(|&o| word(o) != 0)
            || SAMPLE_POINTER_WORDS.iter().any(|&o| !SDRAM_P1.contains(&word(o)))
            || SAMPLE_ENCODED_WORDS.iter().any(|&o| word(o) != 0 && !SDRAM_P1.contains(&word(o)))
        {
            continue;
        }
        let raw = &sdram[at + SAMPLE_NAME_AT..at + SAMPLE_NAME_AT + SAMPLE_NAME_LEN];
        let Some(len) = raw.iter().position(|&b| b == 0).filter(|&l| l > 0) else { continue };
        if !raw[..len].iter().all(|b| (0x20..=0x7E).contains(b)) {
            continue;
        }
        let name = String::from_utf8_lossy(&raw[..len]).trim_end().to_owned();
        let (start, end) = (word(SAMPLE_START_AT), word(SAMPLE_END_AT));
        let bytes = if SDRAM_P1.contains(&start) && SDRAM_P1.contains(&end) { u64::from(end.saturating_sub(start)) } else { 0 };
        found.entry(number as u16).or_insert(UserSample { number: number as u16, name, edited, bytes });
    }
    found.into_values().collect()
}

/// Where the OS 2.02 keeps its count of free sample RAM in bytes (its Sampling screen shows it as
/// REMAIN TIME, at 88 200 bytes a second). Found by diffing memory around an import: it drops by
/// the sample's frames plus about 1.3 KB of the OS's own per sample.
const SAMPLE_FREE_VA: u32 = 0x89CE_87F4;

/// Free sample RAM in bytes, as the OS counts it. `None` when the word does not hold a plausible
/// count (another OS, or the OS still starting).
#[must_use]
pub fn sample_memory_free(xt_ram: &[u8]) -> Option<u64> {
    let at = (SAMPLE_FREE_VA - XT_RAM_BASE) as usize;
    let word = u32::from_le_bytes(xt_ram.get(at..at + 4)?.try_into().ok()?);
    (u64::from(word) <= crate::disk::SAMPLE_MEMORY_BYTES).then_some(u64::from(word))
}

/// Copy the `.p00` body `body` into user patch `slot` of `xt_ram`. Returns `false` and writes nothing
/// when `slot` is not a user slot, `body` is not `BODY_LEN` bytes, or the slot lies outside `xt_ram`.
#[must_use]
pub fn write_user_slot(xt_ram: &mut [u8], slot: usize, body: &[u8]) -> bool {
    if slot >= SLOTS || body.len() != BODY_LEN {
        return false;
    }
    let start = SLOT_BASE + slot * BODY_LEN;
    let Some(dst) = xt_ram.get_mut(start..start + BODY_LEN) else {
        return false;
    };
    dst.copy_from_slice(body);
    true
}

/// The 512-patch catalog and the PCM waveform table. Patch names come from the user patch slots in
/// `xt_ram` when the V-Synth OS keeps readable names there (so loaded and DAW-restored patches show
/// their names); otherwise from the `\Patch\NNN Name.p00` entries in the internal NAND. The waveform
/// table comes from `xt_ram`. Fast (~1-2 ms) and run once when the engine becomes ready, and again after
/// a patch load.
#[must_use]
pub fn read_catalog(m: &Machine) -> SynthCatalog {
    let patches = match user_slot_names(m) {
        Some(names) => names
            .into_iter()
            .enumerate()
            .map(|(i, name)| {
                let name = if name.is_empty() { format!("Patch {:03}", i + 1) } else { name };
                PatchEntry { index: i as u16, name, category: slot_category(&m.board.xt_ram, i) }
            })
            .collect(),
        None => m.board.nand.as_ref().map_or_else(Vec::new, |n| scan_nand_patches(n.raw())),
    };
    let (waves, vc1_waves) = if is_vsynth_os_active(m) {
        (merge_user_waves(scan_xt_waves(&m.board.xt_ram), &user_samples(&m.board.sdram)), Vec::new())
    } else {
        (Vec::new(), crate::card_tables::vc1_wave_names(&m.board.xt_ram))
    };
    SynthCatalog { patches, waves, vc1_waves }
}

/// Add every user sample whose wave number the preset table `waves` does not already list, and
/// keep the result sorted by wave number without duplicates.
fn merge_user_waves(mut waves: Vec<WaveEntry>, samples: &[UserSample]) -> Vec<WaveEntry> {
    for s in samples {
        if !waves.iter().any(|w| w.index == s.number) {
            waves.push(WaveEntry { index: s.number, name: s.name.clone() });
        }
    }
    waves.sort_by_key(|w| w.index);
    waves
}

#[cfg(test)]
mod merge_user_waves_tests {
    use super::*;

    fn wave(index: u16, name: &str) -> WaveEntry {
        WaveEntry { index, name: name.to_owned() }
    }
    fn sample(number: u16, name: &str) -> UserSample {
        UserSample { number, name: name.to_owned(), edited: false, bytes: 0 }
    }

    #[test]
    fn adds_samples_in_order() {
        let merged = merge_user_waves(vec![wave(1, "A"), wave(224, "Z")], &[sample(226, "Two"), sample(225, "One")]);
        let got: Vec<_> = merged.iter().map(|w| (w.index, w.name.as_str())).collect();
        assert_eq!(got, [(1, "A"), (224, "Z"), (225, "One"), (226, "Two")]);
    }

    #[test]
    fn keeps_the_preset_entry_on_a_clash() {
        let merged = merge_user_waves(vec![wave(5, "Preset")], &[sample(5, "Mine"), sample(5, "Again")]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].name, "Preset");
    }

    #[test]
    fn no_duplicate_samples() {
        let merged = merge_user_waves(Vec::new(), &[sample(7, "X"), sample(7, "X")]);
        assert_eq!(merged.len(), 1);
    }

    #[test]
    fn empty_sample_list_changes_nothing() {
        let merged = merge_user_waves(vec![wave(2, "B"), wave(1, "A")], &[]);
        assert_eq!(merged.iter().map(|w| w.index).collect::<Vec<_>>(), [1, 2]);
    }
}

fn scan_xt_waves(xt_ram: &[u8]) -> Vec<WaveEntry> {
    let base = (WAVE_TABLE_VA - XT_RAM_BASE) as usize;
    let mut waves = Vec::new();
    for idx in 1..MAX_WAVES {
        let off = base + idx * WAVE_STRIDE;
        if off + 16 > xt_ram.len() {
            break;
        }
        let slice = &xt_ram[off..off + 16];
        let end = slice.iter().position(|&b| b == 0).unwrap_or(16);
        let name_bytes = &slice[..end];
        if name_bytes.is_empty() || name_bytes.iter().all(|&b| b == b' ') {
            continue;
        }
        if name_bytes.iter().all(|&b| (0x20..=0x7E).contains(&b)) {
            let name = String::from_utf8_lossy(name_bytes).trim().to_owned();
            if !name.is_empty() {
                waves.push(WaveEntry { index: idx as u16, name });
            }
        }
    }
    waves
}

/// Scan FAT16 directory entries inside the SmartMedia NAND image for `\Patch\NNN Name.p00` files.
fn scan_nand_patches(raw_nand: &[u8]) -> Vec<PatchEntry> {
    let mut by_idx: [Option<String>; 512] = std::array::from_fn(|_| None);
    let mut lfn_parts: Vec<(u8, String)> = Vec::new();

    for page in raw_nand.chunks_exact(528) {
        let sector = &page[..512];
        for entry in sector.chunks_exact(32) {
            let first = entry[0];
            if first == 0x00 || first == 0xE5 {
                lfn_parts.clear();
                continue;
            }
            let attr = entry[11];
            if attr == 0x0F {
                // FAT Long File Name entry (UTF-16LE across offsets 1..11, 14..26, 28..32).
                let seq = first & 0x3F;
                if first & 0x40 != 0 {
                    lfn_parts.clear();
                }
                let mut units = Vec::with_capacity(13);
                for &(start, end) in &[(1usize, 11usize), (14, 26), (28, 32)] {
                    for pair in entry[start..end].chunks_exact(2) {
                        let u = u16::from_le_bytes([pair[0], pair[1]]);
                        if u == 0x0000 || u == 0xFFFF {
                            break;
                        }
                        units.push(u);
                    }
                }
                lfn_parts.push((seq, String::from_utf16_lossy(&units)));
                continue;
            }

            let ext = &entry[8..11];
            let is_p00 = ext.eq_ignore_ascii_case(b"P00") && (attr & 0x18) == 0;
            if is_p00 {
                let full_name = if !lfn_parts.is_empty() {
                    lfn_parts.sort_by_key(|(seq, _)| *seq);
                    let joined: String = lfn_parts.iter().map(|(_, s)| s.as_str()).collect();
                    joined
                } else {
                    let stem = String::from_utf8_lossy(&entry[0..8]).trim_end().to_owned();
                    format!("{stem}.p00")
                };
                if let Some((idx, name)) = parse_patch_filename(&full_name) {
                    by_idx[usize::from(idx)] = Some(name);
                }
            }
            lfn_parts.clear();
        }
    }

    let mut out = Vec::with_capacity(512);
    for (i, slot) in by_idx.into_iter().enumerate() {
        let name = slot.unwrap_or_else(|| format!("Patch {:03}", i + 1));
        out.push(PatchEntry { index: i as u16, name, category: None });
    }
    out
}

pub(crate) fn parse_patch_filename(filename: &str) -> Option<(u16, String)> {
    let trimmed = filename.trim();
    let stem = trimmed
        .strip_suffix(".p00")
        .or_else(|| trimmed.strip_suffix(".P00"))
        .unwrap_or(trimmed);
    // `get` keeps this panic-free when byte 3 falls inside a multi-byte char (names come from lossy decoding).
    let digits = stem.get(..3)?;
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let one_based: u16 = digits.parse().ok()?;
    if !(1..=512).contains(&one_based) {
        return None;
    }
    let name = stem.get(3..)?.trim_start_matches([' ', ':', '_']).trim_end().to_owned();
    Some((one_based - 1, name))
}

// ============================================================================
// Roland V-Synth XT SysEx DT1 & MIDI Patch Select Encoders
// ============================================================================

/// Build a Roland V-Synth XT SysEx `DT1` packet with valid Roland checksum.
#[must_use]
pub fn sysex_dt1(addr: [u8; 4], data: &[u8]) -> Vec<u8> {
    let mut sum: u32 = addr.iter().map(|&b| u32::from(b)).sum();
    for &b in data {
        sum += u32::from(b);
    }
    let csum = ((128 - (sum & 0x7F)) & 0x7F) as u8;
    let mut msg = Vec::with_capacity(SYSEX_HEADER.len() + 4 + data.len() + 2);
    msg.extend_from_slice(&SYSEX_HEADER);
    msg.extend_from_slice(&addr);
    msg.extend_from_slice(data);
    msg.push(csum);
    msg.push(0xF7);
    msg
}

/// 1-byte unsigned 7-bit parameter (`0..=127`).
#[must_use]
pub fn dt1_u7(addr: [u8; 4], value: u8) -> Vec<u8> {
    sysex_dt1(addr, &[value & 0x7F])
}

/// 1-byte biased signed parameter (e.g. `-63..=+63` with `bias = 64`).
#[must_use]
pub fn dt1_biased(addr: [u8; 4], value: i32, bias: i32) -> Vec<u8> {
    let raw = (value + bias).clamp(0, 127) as u8;
    sysex_dt1(addr, &[raw])
}

/// 2-nibble 8-bit parameter (`0..=144`, e.g. Envelope Attack/Decay/Release, LFO Rate).
#[must_use]
pub fn dt1_nib2(addr: [u8; 4], value: u8) -> Vec<u8> {
    sysex_dt1(addr, &[(value >> 4) & 0x0F, value & 0x0F])
}

/// 4-nibble unsigned 16-bit parameter (e.g. Tempo `200..=2500`, PCM Wave Number `0..=999`).
#[must_use]
pub fn dt1_nib4_u16(addr: [u8; 4], value: u16) -> Vec<u8> {
    sysex_dt1(
        addr,
        &[
            ((value >> 12) & 0x0F) as u8,
            ((value >> 8) & 0x0F) as u8,
            ((value >> 4) & 0x0F) as u8,
            (value & 0x0F) as u8,
        ],
    )
}

/// 4-nibble biased 16-bit parameter (`(value + 0x8000) as u16`) used by COSM1/2, MFX, Chorus, Reverb.
#[must_use]
pub fn dt1_nib4_biased(addr: [u8; 4], value: i32) -> Vec<u8> {
    let raw = (value + 0x8000).clamp(0, 0xFFFF) as u16;
    dt1_nib4_u16(addr, raw)
}

/// MIDI Bank Select (MSB=87, LSB=0..3) + Program Change (0..127) to switch to any of the 512 patches.
#[must_use]
pub fn midi_select_patch(patch_0based: u16) -> Vec<u8> {
    let p = patch_0based.min(511);
    let lsb = (p >> 7) as u8;
    let pc = (p & 0x7F) as u8;
    vec![0xB0, 0x00, 87, 0xB0, 0x20, lsb, 0xC0, pc]
}

/// SysEx address helper for Zone `z` (`0..=15`) OSC/MOD/TVA block (`10 00 (10+z) dd`).
#[must_use]
pub const fn addr_zone(zone: u8, dd: u8) -> [u8; 4] {
    [0x10, 0x00, 0x10 + (zone & 0x0F), dd]
}

/// Address helper for patch common parameter `pid` (`10 00 00 (pid - 0x0103)`).
#[must_use]
pub const fn addr_patch_common(pid: usize) -> [u8; 4] {
    [0x10, 0x00, 0x00, (pid - 0x0103) as u8]
}

/// SysEx address helper for the arpeggio common block (`10 00 08 dd`).
#[must_use]
pub const fn addr_arp_common(offset: u8) -> [u8; 4] {
    [0x10, 0x00, 0x08, offset]
}

/// SysEx address helper for arpeggio pattern line `line` (`0..=15`) at byte `offset` (`10 00 (70+line) dd`).
#[must_use]
pub const fn addr_arp_line(line: u8, offset: u8) -> [u8; 4] {
    [0x10, 0x00, 0x70 + (line & 0x0F), offset]
}

/// SysEx address helper for step `step` (`0..=31`) of arpeggio pattern line `line` (`0..=15`).
#[must_use]
pub const fn addr_arp_step(line: u8, step: u8) -> [u8; 4] {
    addr_arp_line(line, 0x02 + 2 * step)
}

/// SysEx address helper for Zone `z` (`0..=15`) Envelope block (`10 00 (20+2*z + hi) lo`).
/// `env_offset` is `0x00..=0xA8` (e.g. `0x9C` for TVA Env).
#[must_use]
pub const fn addr_env(zone: u8, env_offset: u8) -> [u8; 4] {
    let z_base = 0x20 + 2 * (zone & 0x0F);
    let hi = env_offset >> 7;
    let lo = env_offset & 0x7F;
    [0x10, 0x00, z_base + hi, lo]
}

/// SysEx address helper for Zone `z` (`0..=15`) LFO block (`10 00 (40+z) dd`).
#[must_use]
pub const fn addr_lfo(zone: u8, dd: u8) -> [u8; 4] {
    [0x10, 0x00, 0x40 + (zone & 0x0F), dd]
}

/// SysEx address helper for Zone `z` (`0..=15`) COSM 1 (`10 00 (50+z) dd`) or COSM 2 (`10 00 (60+z) dd`).
#[must_use]
pub const fn addr_cosm(zone: u8, is_cosm2: bool, dd: u8) -> [u8; 4] {
    let base = if is_cosm2 { 0x60 } else { 0x50 };
    [0x10, 0x00, base + (zone & 0x0F), dd]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sysex_checksum_matches_verified_cosm2_cutoff_and_tva_level() {
        // Verified live on V-Synth XT OS 2.02:
        // Zone 1 COSM 2 Cutoff = 127 (0x807F -> 08 00 07 0F), checksum = 0x60
        let msg = dt1_nib4_biased(addr_cosm(0, true, 0x12), 127);
        assert_eq!(msg, vec![0xF0, 0x41, 0x10, 0x00, 0x53, 0x12, 0x10, 0x00, 0x60, 0x12, 0x08, 0x00, 0x07, 0x0F, 0x60, 0xF7]);

        // Zone 1 TVA Level = 0, checksum = 0x59
        let tva = dt1_u7(addr_zone(0, 0x07), 0);
        assert_eq!(tva, vec![0xF0, 0x41, 0x10, 0x00, 0x53, 0x12, 0x10, 0x00, 0x10, 0x07, 0x00, 0x59, 0xF7]);
    }

    #[test]
    fn addr_env_handles_7bit_rollover_for_tva_env() {
        // TVA Env offset 0x9C = 156 => 128 + 28 => hi=1, lo=0x1C => 10 00 21 1C for Zone 0.
        assert_eq!(addr_env(0, 0x9C), [0x10, 0x00, 0x21, 0x1C]);
        assert_eq!(addr_env(0, 0x9C + 2), [0x10, 0x00, 0x21, 0x1E]);
        assert_eq!(addr_env(0, 0x9C + 4), [0x10, 0x00, 0x21, 0x20]);
        assert_eq!(addr_env(0, 0x9C + 5), [0x10, 0x00, 0x21, 0x21]);
        // Zone 1 TVA Env => 10 00 23 1C
        assert_eq!(addr_env(1, 0x9C), [0x10, 0x00, 0x23, 0x1C]);
    }

    #[test]
    fn patch_filename_parsing_handles_standard_and_short_names() {
        assert_eq!(parse_patch_filename("001 Test Patch.p00"), Some((0, "Test Patch".into())));
        assert_eq!(parse_patch_filename("512  TEST-PATCH-E 5.P00"), Some((511, "TEST-PATCH-E 5".into())));
        assert_eq!(parse_patch_filename("000 Invalid.p00"), None);
    }

    #[test]
    fn patch_filename_parsing_rejects_non_char_boundary_names_without_panicking() {
        // Names come from lossy UTF-8 decoding, so replacement characters can sit at any byte offset.
        assert_eq!(parse_patch_filename("a\u{FFFD}bc.p00"), None);
        assert_eq!(parse_patch_filename("\u{FFFD}\u{FFFD}.p00"), None);
        assert_eq!(parse_patch_filename("\u{FFFD}.p00"), None);
    }

    #[test]
    fn midi_patch_select_covers_all_four_banks() {
        assert_eq!(midi_select_patch(0), vec![0xB0, 0x00, 87, 0xB0, 0x20, 0, 0xC0, 0]);
        assert_eq!(midi_select_patch(128), vec![0xB0, 0x00, 87, 0xB0, 0x20, 1, 0xC0, 0]);
        assert_eq!(midi_select_patch(511), vec![0xB0, 0x00, 87, 0xB0, 0x20, 3, 0xC0, 127]);
    }

    #[test]
    fn decode_reads_bytes_by_line_kind() {
        assert_eq!(ArpStep::decode(false, 0), ArpStep::Empty);
        assert_eq!(ArpStep::decode(false, 1), ArpStep::Tie);
        assert_eq!(ArpStep::decode(false, 2), ArpStep::Velocity(1));
        assert_eq!(ArpStep::decode(false, 128), ArpStep::Velocity(127));
        assert_eq!(ArpStep::decode(true, 0), ArpStep::Empty);
        assert_eq!(ArpStep::decode(true, 1), ArpStep::Cc(0));
        assert_eq!(ArpStep::decode(true, 128), ArpStep::Cc(127));
    }

    #[test]
    fn decode_clamps_bytes_past_128() {
        assert_eq!(ArpStep::decode(false, 200), ArpStep::Velocity(127));
        assert_eq!(ArpStep::decode(true, 255), ArpStep::Cc(127));
    }

    #[test]
    fn encode_inverts_decode() {
        for ctrl in [false, true] {
            for b in 0..=128u8 {
                assert_eq!(ArpStep::decode(ctrl, b).encode(), b, "ctrl={ctrl} byte={b}");
            }
        }
    }

    #[test]
    fn arp_addresses() {
        assert_eq!(addr_arp_common(0x0A), [0x10, 0x00, 0x08, 0x0A]);
        assert_eq!(addr_arp_line(15, 1), [0x10, 0x00, 0x7F, 0x01]);
        assert_eq!(addr_arp_step(5, 3), [0x10, 0x00, 0x75, 0x08]);
        assert_eq!(addr_arp_step(0, 31), [0x10, 0x00, 0x70, 0x40]);
    }

    #[test]
    fn reads_arp_lines_from_ram() {
        let mut ram = test_ram();
        let line2 = (ARP_BASE_VA - XT_RAM_BASE) as usize + 6 + 34 * 2;
        ram[line2] = 0xCA;
        ram[line2 + 1 + 5] = 64;
        let lines = read_arp_lines(&ram, ARP_BASE_VA);
        assert!(lines[2].ctrl);
        assert_eq!(lines[2].number, 74);
        assert_eq!(lines[2].steps[5], 64);
        assert!(!lines[1].ctrl);
        assert_eq!(lines[1].steps, [0; ARP_STEPS]);
    }

    /// Block the synthetic parameters live in, one megabyte into a scratch `xt_ram`.
    const TEST_BLOCK_VA: u32 = XT_RAM_BASE + 0x0010_0000;
    /// Offset of the test block inside the scratch `xt_ram`.
    const TEST_BLOCK_OFF: usize = (TEST_BLOCK_VA - XT_RAM_BASE) as usize;

    /// A scratch `xt_ram`: zeroed, and large enough for the descriptor table and the test block.
    fn test_ram() -> Vec<u8> {
        vec![0; 30 * 1024 * 1024]
    }

    /// One synthetic descriptor, laid out as the firmware's 12-byte table entry.
    struct Spec {
        boff: u16,
        width: i8,
        bpos: u8,
        zoff: u16,
        defv: u16,
        min: u16,
        max: u16,
    }

    fn put_desc(ram: &mut [u8], pid: usize, spec: &Spec) {
        let off = (DESC_TABLE_VA - XT_RAM_BASE) as usize + pid * 12;
        let mut d = [0u8; 12];
        d[0..2].copy_from_slice(&spec.boff.to_le_bytes());
        d[2] = spec.width as u8;
        d[3] = spec.bpos;
        d[4..6].copy_from_slice(&spec.zoff.to_le_bytes());
        d[6..8].copy_from_slice(&spec.defv.to_le_bytes());
        d[8..10].copy_from_slice(&spec.min.to_le_bytes());
        d[10..12].copy_from_slice(&spec.max.to_le_bytes());
        ram[off..off + 12].copy_from_slice(&d);
    }

    /// Store `value` in `width` bits, starting `bpos` bits into the test block's byte at `boff`. The
    /// inverse of `stored_bits`, so the tests write what the firmware layout reads back.
    fn put_bits(ram: &mut [u8], boff: usize, width: u32, bpos: u32, value: u32) {
        let nbytes = (bpos + width).div_ceil(8) as usize;
        let acc = value << (nbytes as u32 * 8 - (bpos + width));
        let at = TEST_BLOCK_OFF + boff;
        for (i, b) in ram[at..at + nbytes].iter_mut().enumerate() {
            *b = (acc >> (8 * (nbytes - 1 - i))) as u8;
        }
    }

    #[test]
    fn unsigned_7_bit_value_reads_as_stored() {
        let mut ram = test_ram();
        put_desc(&mut ram, 0x200, &Spec { boff: 0x20, width: 7, bpos: 0, zoff: 0, defv: 0, min: 0, max: 127 });
        put_bits(&mut ram, 0x20, 7, 0, 69);
        assert_eq!(sysex_byte(&ram, TEST_BLOCK_VA, 0x200), Some(69));
        assert_eq!(read_param(&ram, TEST_BLOCK_VA, 0x200), Some(69));
    }

    #[test]
    fn signed_6_bit_value_with_offset_32_is_biased_by_64_on_the_wire() {
        let mut ram = test_ram();
        put_desc(&mut ram, 0x210, &Spec { boff: 0x20, width: 6, bpos: 0, zoff: 32, defv: 32, min: 12, max: 52 });
        // Stored as 32 + 5.
        put_bits(&mut ram, 0x20, 6, 0, 37);
        assert_eq!(sysex_byte(&ram, TEST_BLOCK_VA, 0x210), Some(64 + 5));
        assert_eq!(read_param(&ram, TEST_BLOCK_VA, 0x210), Some(5));
    }

    #[test]
    fn signed_7_bit_value_with_offset_64_is_sent_as_stored() {
        let mut ram = test_ram();
        put_desc(&mut ram, 0x220, &Spec { boff: 0x20, width: 7, bpos: 0, zoff: 64, defv: 64, min: 0, max: 127 });
        put_bits(&mut ram, 0x20, 7, 0, 70);
        assert_eq!(sysex_byte(&ram, TEST_BLOCK_VA, 0x220), Some(70));
        assert_eq!(read_param(&ram, TEST_BLOCK_VA, 0x220), Some(6));
    }

    #[test]
    fn four_nibble_value_is_sent_one_nibble_per_id_most_significant_first() {
        let mut ram = test_ram();
        let marker = || Spec { boff: 0x20, width: -4, bpos: 0, zoff: 0, defv: 0, min: 0, max: 0xFFFF };
        for pid in 0x230..0x233 {
            put_desc(&mut ram, pid, &marker());
        }
        put_desc(&mut ram, 0x233, &Spec { boff: 0x20, width: -16, bpos: 0, zoff: 0, defv: 0, min: 0, max: 0xFFFF });
        put_bits(&mut ram, 0x20, 16, 0, 0x0123);
        let nibbles: Vec<_> = (0x230..0x234).map(|pid| sysex_byte(&ram, TEST_BLOCK_VA, pid)).collect();
        assert_eq!(nibbles, [Some(0x0), Some(0x1), Some(0x2), Some(0x3)]);
    }

    #[test]
    fn value_with_min_equal_to_max_has_no_sysex_byte() {
        let mut ram = test_ram();
        put_desc(&mut ram, 0x240, &Spec { boff: 0x20, width: 7, bpos: 0, zoff: 0, defv: 5, min: 5, max: 5 });
        put_bits(&mut ram, 0x20, 7, 0, 5);
        assert_eq!(sysex_byte(&ram, TEST_BLOCK_VA, 0x240), None);
    }

    #[test]
    fn value_not_byte_aligned_spans_two_bytes() {
        let mut ram = test_ram();
        put_desc(&mut ram, 0x250, &Spec { boff: 0x20, width: 7, bpos: 4, zoff: 0, defv: 0, min: 0, max: 127 });
        // The 7-bit value 85 (1010101) starts at bit 4 of the first byte: its low nibble 1010 ends the
        // first byte, and 101 begins the second.
        let at = TEST_BLOCK_OFF + 0x20;
        ram[at..at + 2].copy_from_slice(&[0x0A, 0xA0]);
        assert_eq!(read_param(&ram, TEST_BLOCK_VA, 0x250), Some(85));
        assert_eq!(sysex_byte(&ram, TEST_BLOCK_VA, 0x250), Some(85));
    }

    #[test]
    fn apply_dt1_writes_data_at_its_offsets_and_ignores_the_rest() {
        let mut image: SysexImage = [([0x10, 0x00, 0x10], vec![None; 16]), ([0x10, 0x00, 0x11], vec![None; 8])]
            .into_iter()
            .collect();
        let block = |image: &SysexImage, prefix: [u8; 3]| image.block(prefix).unwrap_or_default().to_vec();
        let untouched = |image: &SysexImage| block(image, [0x10, 0x00, 0x10]);

        image.apply_dt1(&sysex_dt1([0x10, 0x00, 0x10, 0x02], &[1, 2, 3]));
        let first = untouched(&image);
        assert_eq!(first.len(), 16);
        assert_eq!(&first[..5], &[None, None, Some(1), Some(2), Some(3)]);
        assert!(first[5..].iter().all(Option::is_none));

        // Another block takes its own data and leaves this one alone.
        image.apply_dt1(&sysex_dt1([0x10, 0x00, 0x11, 0x00], &[9]));
        assert_eq!(block(&image, [0x10, 0x00, 0x11])[0], Some(9));
        assert_eq!(untouched(&image), first);

        // An address with no block in the image creates none.
        image.apply_dt1(&sysex_dt1([0x10, 0x00, 0x30, 0x00], &[9]));
        assert_eq!(image.block([0x10, 0x00, 0x30]), None);

        // Other models and other commands (VC-2 model, Data Request 1) are ignored.
        image.apply_dt1(&[0xF0, 0x41, 0x10, 0x00, 0x00, 0x0D, 0x12, 0x10, 0x00, 0x10, 0x00, 0x09, 0x00, 0xF7]);
        let mut rq1 = sysex_dt1([0x10, 0x00, 0x10, 0x05], &[7]);
        rq1[5] = 0x11;
        image.apply_dt1(&rq1);
        assert_eq!(untouched(&image), first);

        // Bytes past the end of the block are dropped; the rest land.
        image.apply_dt1(&sysex_dt1([0x10, 0x00, 0x10, 0x0E], &[7, 8, 9]));
        let end = block(&image, [0x10, 0x00, 0x10]);
        assert_eq!(end.len(), 16);
        assert_eq!(&end[14..], &[Some(7), Some(8)]);
    }

    /// Store one matrix field as a 7-bit value with the given range and offset, at its patch-common offset.
    fn put_matrix_field(ram: &mut [u8], slot: usize, field: MatrixField, min: u16, max: u16, zoff: u16, stored: u32) {
        let pid = matrix_pid(slot, field);
        let boff = pid - 0x0103;
        put_desc(ram, pid, &Spec { boff: boff as u16, width: 7, bpos: 0, zoff, defv: zoff, min, max });
        put_bits(ram, boff, 7, 0, stored);
    }

    #[test]
    fn matrix_slots_read_source_dests_and_signed_senses() {
        let mut ram = test_ram();
        put_matrix_field(&mut ram, 0, MatrixField::Source, 0, 108, 0, 104);
        put_matrix_field(&mut ram, 0, MatrixField::Dest1, 0, 78, 0, 12);
        put_matrix_field(&mut ram, 0, MatrixField::Sens1, 1, 127, 64, 104);
        put_matrix_field(&mut ram, 0, MatrixField::Dest2, 0, 78, 0, 77);
        put_matrix_field(&mut ram, 0, MatrixField::Sens2, 1, 127, 64, 1);
        put_matrix_field(&mut ram, 7, MatrixField::Source, 0, 108, 0, 50);
        put_matrix_field(&mut ram, 7, MatrixField::Dest1, 0, 78, 0, 33);
        put_matrix_field(&mut ram, 7, MatrixField::Sens1, 1, 127, 64, 127);
        put_matrix_field(&mut ram, 7, MatrixField::Dest2, 0, 78, 0, 5);
        put_matrix_field(&mut ram, 7, MatrixField::Sens2, 1, 127, 64, 70);

        let matrix = read_matrix(&ram, TEST_BLOCK_VA);
        assert_eq!(matrix[0], MatrixSlot { source: 104, dest1: 12, sens1: 40, dest2: 77, sens2: -63 });
        assert_eq!(matrix[7], MatrixSlot { source: 50, dest1: 33, sens1: 63, dest2: 5, sens2: 6 });
    }

    #[test]
    fn pad_hold_reads_the_arpeggio_block_switch() {
        let mut ram = test_ram();
        put_desc(&mut ram, 0x042D, &Spec { boff: 2, width: 1, bpos: 0, zoff: 0, defv: 0, min: 0, max: 1 });
        assert!(!read_pad_hold(&ram, TEST_BLOCK_VA), "Hold is off by default");
        put_bits(&mut ram, 2, 1, 0, 1);
        assert!(read_pad_hold(&ram, TEST_BLOCK_VA));
    }

    #[test]
    fn matrix_pids_and_addresses_follow_the_firmware_layout() {
        assert_eq!(matrix_pid(0, MatrixField::Source), 0x014D);
        assert_eq!(matrix_pid(7, MatrixField::Sens2), 0x0174);
        assert_eq!(addr_patch_common(0x014D), [0x10, 0x00, 0x00, 0x4A]);
        assert_eq!(addr_patch_common(0x0174), [0x10, 0x00, 0x00, 0x71]);
    }

    #[test]
    fn user_samples_are_found_by_their_record_shape() {
        let mut sdram = vec![0u8; 4096];
        let mut record = |at: usize, id: u32, edited: u32, name: &[u8]| {
            sdram[at..at + 4].copy_from_slice(&id.to_le_bytes());
            for o in SAMPLE_POINTER_WORDS {
                sdram[at + o..at + o + 4].copy_from_slice(&0x8E90_F000u32.to_le_bytes());
            }
            sdram[at + SAMPLE_START_AT..at + SAMPLE_START_AT + 4].copy_from_slice(&0x8E90_F600u32.to_le_bytes());
            sdram[at + SAMPLE_END_AT..at + SAMPLE_END_AT + 4].copy_from_slice(&0x8E91_0000u32.to_le_bytes());
            sdram[at + 0x30..at + 0x34].copy_from_slice(&edited.to_le_bytes());
            sdram[at + 0x34..at + 0x34 + name.len()].copy_from_slice(name);
        };
        record(0x100, 3224, 1, b"SawA\0");
        record(0x200, 3008, 0, b"Grand C4\0\x06\0\xFB");
        record(0x300, 3225, 0, b"\x01bad\0");
        record(0x400, 5000, 0, b"OutOfRange\0");
        record(0x500, 3226, 2, b"BadFlag\0");
        record(0x600, 3224, 0, b"Later Copy\0");
        // An encoded sample has three more pointers; anything else there is not a record.
        record(0x800, 3000, 0, b"Garage2_B\0");
        record(0x900, 3001, 0, b"NotPointer\0");
        sdram[0x700..0x704].copy_from_slice(&3227u32.to_le_bytes());
        sdram[0x730..0x734].copy_from_slice(&0u32.to_le_bytes());
        sdram[0x734..0x738].copy_from_slice(b"NoP\0");
        for o in SAMPLE_ENCODED_WORDS {
            sdram[0x800 + o..0x804 + o].copy_from_slice(&0x8E4E_B058u32.to_le_bytes());
            sdram[0x900 + o..0x904 + o].copy_from_slice(&0x0000_1234u32.to_le_bytes());
        }
        let found = user_samples(&sdram);
        assert_eq!(
            found,
            [
                UserSample { number: 1, name: "Garage2_B".into(), edited: false, bytes: 0xA00 },
                UserSample { number: 9, name: "Grand C4".into(), edited: false, bytes: 0xA00 },
                UserSample { number: 225, name: "SawA".into(), edited: true, bytes: 0xA00 },
            ]
        );
        assert!(user_samples(&[0; 10]).is_empty());
    }

    #[test]
    fn write_user_slot_changes_exactly_its_body() {
        let mut ram = vec![0u8; SLOT_BASE + SLOTS * BODY_LEN];
        assert!(write_user_slot(&mut ram, 3, &[0xAB; BODY_LEN]));
        let at = SLOT_BASE + 3 * BODY_LEN;
        assert!(ram[at..at + BODY_LEN].iter().all(|&b| b == 0xAB));
        assert_eq!(ram.iter().filter(|&&b| b != 0).count(), BODY_LEN);
    }

    #[test]
    fn changed_slots_lists_only_differing_slots() {
        let base = vec![0x11u8; EDIT_BUFFER + BODY_LEN];
        let mut ram = base.clone();
        let mut body3 = [0x11u8; BODY_LEN];
        body3[BODY_LEN - 1] = 0x22;
        let body511 = [0x33u8; BODY_LEN];
        assert!(write_user_slot(&mut ram, 3, &body3));
        assert!(write_user_slot(&mut ram, 511, &body511));
        // Bytes outside the slots (the edit buffer, the byte before the first slot) are not slots.
        ram[EDIT_BUFFER] ^= 0xFF;
        ram[SLOT_BASE - 1] ^= 0xFF;
        assert_eq!(changed_slots(&ram, &base), vec![(3, body3), (511, body511)]);
        assert!(changed_slots(&base, &base).is_empty());
        // A base too short to hold a slot counts every slot the RAM holds as changed.
        assert_eq!(changed_slots(&ram, &base[..SLOT_BASE + BODY_LEN]).len(), SLOTS - 1);
    }

    #[test]
    fn current_patch_reads_the_part_bank_and_program() {
        let mut ram = test_ram();
        assert_eq!(current_patch(&[]), None, "no descriptor table");
        assert_eq!(current_patch(&ram), None, "no descriptors for the bank and the program");
        // The setup block: pid 1 the bank LSB at byte 1, pid 2 the program at byte 2.
        put_desc(&mut ram, 0x0001, &Spec { boff: 1, width: 8, bpos: 0, zoff: 0, defv: 0, min: 0, max: 3 });
        put_desc(&mut ram, 0x0002, &Spec { boff: 2, width: 8, bpos: 0, zoff: 0, defv: 0, min: 0, max: 127 });
        let setup = (SETUP_BASE_VA - XT_RAM_BASE) as usize;
        assert_eq!(current_patch(&ram), Some(0));
        ram[setup + 1] = 2;
        ram[setup + 2] = 17;
        assert_eq!(current_patch(&ram), Some(2 * 128 + 17));
        ram[setup + 1] = 3;
        ram[setup + 2] = 127;
        assert_eq!(current_patch(&ram), Some(511));
    }

    #[test]
    fn write_user_slot_refuses_a_slot_past_the_last_or_a_short_body() {
        let mut ram = vec![0u8; SLOT_BASE + SLOTS * BODY_LEN];
        assert!(!write_user_slot(&mut ram, SLOTS, &[0xAB; BODY_LEN]));
        assert!(!write_user_slot(&mut ram, 3, &[0xAB; BODY_LEN - 1]));
        assert!(ram.iter().all(|&b| b == 0));
    }

    #[test]
    fn copy_patch_memory_copies_edit_buffer_then_slots() {
        let mut ram = os_ram_selecting(5);
        ram[EDIT_BUFFER] = 1;
        ram[SLOT_BASE + 3 * BODY_LEN + 7] = 0xAB;
        let mut out = Vec::with_capacity(PRESET_BYTES);
        assert_eq!(copy_patch_memory(&ram, &mut out), Some(5));
        assert_eq!(out.len(), PRESET_BYTES);
        assert_eq!(out[0], 1);
        assert_eq!(out[BODY_LEN + 3 * BODY_LEN + 7], 0xAB);
        assert_eq!(out.capacity(), PRESET_BYTES, "no growth");
    }

    #[test]
    fn copy_patch_memory_gives_none_without_the_vsynth_os() {
        let mut out = vec![9u8; 4];
        assert_eq!(copy_patch_memory(&test_ram(), &mut out), None);
        assert!(out.is_empty());
    }

    #[test]
    fn slot_name_reads_the_stored_characters_and_trims_both_ends() {
        let mut ram = test_ram();
        for (i, pid) in (0x0103..0x010F).enumerate() {
            let spec = Spec { boff: i as u16, width: 8, bpos: 0, zoff: 0, defv: 0x20, min: 0x20, max: 0x7E };
            put_desc(&mut ram, pid, &spec);
        }
        let name = b"ORBIT       ";
        ram[SLOT_BASE..SLOT_BASE + name.len()].copy_from_slice(name);
        assert_eq!(slot_name(&ram, 0).as_deref(), Some("ORBIT"));
        let name = b" BREAKWILD  ";
        ram[SLOT_BASE..SLOT_BASE + name.len()].copy_from_slice(name);
        assert_eq!(slot_name(&ram, 0).as_deref(), Some("BREAKWILD"));
        ram[SLOT_BASE + 2] = 0x07;
        assert_eq!(slot_name(&ram, 0), None);
    }

    /// The two listener nodes' links, in the order `[clock receiver, relay]`.
    fn node_links(ram: &[u8]) -> [(Option<u32>, Option<u32>); 2] {
        [CLOCK_RX_NODE_VA, MIDI_RELAY_NODE_VA].map(|node| (node_u32(ram, node, NODE_PREV), node_u32(ram, node, NODE_NEXT)))
    }

    #[test]
    fn the_backlog_is_drained_unless_a_sysex_is_being_read() {
        let mut ram = healthy_midi_ram();
        set_midi_ring(&mut ram, 2, true);
        set_midi_ring_sysex(&mut ram, true);
        assert!(!drain_midi_ring(&mut ram), "a SysEx body waits for its F7");
        assert_eq!(midi_ring(&ram).map(|r| r.read), Some(MIDI_RING_START_VA + 8));
        set_midi_ring_sysex(&mut ram, false);
        assert!(drain_midi_ring(&mut ram));
        let ring = midi_ring(&ram).expect("the ring is known");
        assert_eq!(ring.read, ring.write);
        assert!(!drain_midi_ring(&mut vec![0; 0x20000]), "an unknown layout is never touched");
    }

    #[test]
    fn healthy_list_is_left_alone() {
        let mut ram = midi_ram(&[MIDI_RELAY_NODE_VA, CLOCK_RX_NODE_VA]);
        let before = ram.clone();
        assert!(midi_layout_known(&ram));
        assert!(!keep_midi_relay_first(&mut ram));
        assert!(!midi_hang_shape(&ram));
        assert!(!rescue_midi_hang(&mut ram));
        assert_eq!(ram, before);
    }

    #[test]
    fn receiver_at_head_is_rotated() {
        let mut ram = midi_ram(&[CLOCK_RX_NODE_VA, MIDI_RELAY_NODE_VA]);
        let before = ram.clone();
        let links = node_links(&ram);
        assert!(keep_midi_relay_first(&mut ram));
        assert_eq!(ram_u32(&ram, MIDI_PORT_VA), Some(MIDI_RELAY_NODE_VA));
        assert_eq!(node_links(&ram), links, "no link changed");
        assert_eq!(ram_byte(&ram, CLOCK_RX_NODE_VA + CLOCK_RX_SUBSCRIBED), Some(1), "still subscribed");
        let port = (MIDI_PORT_VA - XT_RAM_BASE) as usize;
        let changed: Vec<usize> = (0..ram.len()).filter(|&i| ram[i] != before[i]).collect();
        assert!(changed.iter().all(|i| (port..port + 4).contains(i)), "only the head pointer moved");
        assert!(!keep_midi_relay_first(&mut ram), "already relay first");
    }

    /// Anything beyond the observed two-node list changes nothing, and so does a changed layout.
    #[test]
    fn unknown_layout_is_never_touched() {
        let desc0 = (DESC_TABLE_VA - XT_RAM_BASE) as usize + 0x0103 * 12;
        // (why, ram, whether the layout itself is unknown)
        let mut cases: Vec<(&str, Vec<u8>, bool)> = Vec::new();
        let mut vtable = midi_ram(&[CLOCK_RX_NODE_VA, MIDI_RELAY_NODE_VA]);
        set_ram_u32(&mut vtable, MIDI_RELAY_NODE_VA + NODE_VTABLE, 0).expect("in test RAM");
        cases.push(("relay vtable changed", vtable, true));
        let mut bounds = midi_ram(&[CLOCK_RX_NODE_VA, MIDI_RELAY_NODE_VA]);
        set_ram_u32(&mut bounds, MIDI_RING_VA + RING_END, MIDI_RING_END_VA + 4).expect("in test RAM");
        cases.push(("ring bounds changed", bounds, true));
        let mut os = midi_ram(&[CLOCK_RX_NODE_VA, MIDI_RELAY_NODE_VA]);
        os[desc0] = 0;
        cases.push(("OS not resident", os, true));
        cases.push(("third node on the port", midi_ram(&[CLOCK_RX_NODE_VA, MIDI_RELAY_NODE_VA, 0x8990_0000]), false));
        cases.push(("receiver alone", midi_ram(&[CLOCK_RX_NODE_VA]), false));
        for (why, mut ram, unknown_layout) in cases {
            let before = ram.clone();
            if unknown_layout {
                assert!(!midi_layout_known(&ram), "{why}: not the known layout");
                assert_eq!(midi_ring(&ram), None, "{why}: no ring reading");
                assert_eq!(clock_rx_subscribed(&ram), None, "{why}: no subscription reading");
                assert!(!drain_midi_ring(&mut ram), "{why}");
            }
            assert!(!keep_midi_relay_first(&mut ram), "{why}");
            assert!(!rescue_midi_hang(&mut ram), "{why}");
            assert_eq!(ram, before, "{why}: unchanged");
        }
    }

    #[test]
    fn hang_shape_is_recognised() {
        let ram = hung_midi_ram();
        assert!(midi_layout_known(&ram));
        assert!(midi_hang_shape(&ram));
        let mut sysex = ram;
        set_ram_byte(&mut sysex, MIDI_RING_VA + RING_SYSEX, 1).expect("in test RAM");
        assert!(!midi_hang_shape(&sysex), "a SysEx being read is not the hang");
    }

    /// Removing the relay while the receiver stays subscribed, or an empty port, is no hang.
    #[test]
    fn disk_flow_removal_is_no_hang() {
        let mut ram = midi_ram(&[CLOCK_RX_NODE_VA, MIDI_RELAY_NODE_VA]);
        set_ram_u32(&mut ram, MIDI_PORT_VA, CLOCK_RX_NODE_VA).expect("in test RAM");
        set_ram_u32(&mut ram, CLOCK_RX_NODE_VA + NODE_PREV, CLOCK_RX_NODE_VA).expect("in test RAM");
        set_ram_u32(&mut ram, CLOCK_RX_NODE_VA + NODE_NEXT, CLOCK_RX_NODE_VA).expect("in test RAM");
        assert!(!midi_hang_shape(&ram));
        assert!(!rescue_midi_hang(&mut ram));
        let mut empty = midi_ram(&[]);
        assert!(!midi_hang_shape(&empty));
        assert!(!rescue_midi_hang(&mut empty));
    }

    #[test]
    fn rescue_relinks_the_receiver_behind_the_relay() {
        let mut ram = hung_midi_ram();
        assert!(rescue_midi_hang(&mut ram));
        let mut linked = midi_ram(&[MIDI_RELAY_NODE_VA, CLOCK_RX_NODE_VA]);
        set_ram_byte(&mut linked, CLOCK_RX_NODE_VA + CLOCK_RX_SUBSCRIBED, 0).expect("in test RAM");
        assert_eq!(ram, linked, "the list is the two nodes, relay first, the flag clear");
        assert!(!midi_hang_shape(&ram));
        assert!(!keep_midi_relay_first(&mut ram), "already relay first");
        assert!(!rescue_midi_hang(&mut ram), "a second rescue does nothing");
    }

    #[test]
    fn ring_positions_are_checked() {
        let start = MIDI_RING_START_VA;
        let mut ram = midi_ram(&[CLOCK_RX_NODE_VA, MIDI_RELAY_NODE_VA]);
        let ring = |read, write| MidiRing { read, write, sysex: false };
        assert_eq!(midi_ring(&ram), Some(ring(start, start)));
        set_ram_u32(&mut ram, MIDI_RING_VA + RING_WRITE, MIDI_RING_END_VA - 4).expect("in test RAM");
        assert_eq!(midi_ring(&ram), Some(ring(start, MIDI_RING_END_VA - 4)), "last entry is inside");
        set_ram_u32(&mut ram, MIDI_RING_VA + RING_WRITE, MIDI_RING_END_VA).expect("in test RAM");
        assert_eq!(midi_ring(&ram), None, "one past the last is outside");
        set_ram_u32(&mut ram, MIDI_RING_VA + RING_WRITE, start).expect("in test RAM");
        set_ram_u32(&mut ram, MIDI_RING_VA + RING_READ, start + 2).expect("in test RAM");
        assert_eq!(midi_ring(&ram), None, "not on an entry boundary");
        set_ram_u32(&mut ram, MIDI_RING_VA + RING_READ, start - 4).expect("in test RAM");
        assert_eq!(midi_ring(&ram), None, "before the first entry");
        set_ram_u32(&mut ram, MIDI_RING_VA + RING_READ, start).expect("in test RAM");
        set_ram_byte(&mut ram, MIDI_RING_VA + RING_SYSEX, 1).expect("in test RAM");
        assert_eq!(midi_ring(&ram), Some(MidiRing { read: start, write: start, sysex: true }));
        set_ram_u32(&mut ram, MIDI_RING_VA + RING_END, MIDI_RING_END_VA + 8).expect("in test RAM");
        assert_eq!(midi_ring(&ram), None, "unknown bounds");
    }

    #[test]
    fn the_relay_heads_the_list_alone_or_with_the_receiver_behind_it() {
        assert!(midi_relay_head(&midi_ram(&[MIDI_RELAY_NODE_VA])), "the relay alone");
        assert!(midi_relay_head(&midi_ram(&[MIDI_RELAY_NODE_VA, CLOCK_RX_NODE_VA])), "the receiver behind it");
        let mut unsubscribed = midi_ram(&[MIDI_RELAY_NODE_VA, CLOCK_RX_NODE_VA]);
        set_ram_byte(&mut unsubscribed, CLOCK_RX_NODE_VA + CLOCK_RX_SUBSCRIBED, 0).expect("in test RAM");
        assert!(midi_relay_head(&unsubscribed), "the subscription is not needed");
        assert!(!midi_relay_head(&midi_ram(&[CLOCK_RX_NODE_VA, MIDI_RELAY_NODE_VA])), "the receiver at the head");
        assert!(!midi_relay_head(&midi_ram(&[MIDI_RELAY_NODE_VA, 0x8990_0000, CLOCK_RX_NODE_VA])), "a third node");
        let mut unknown = midi_ram(&[MIDI_RELAY_NODE_VA, CLOCK_RX_NODE_VA]);
        set_ram_u32(&mut unknown, MIDI_RELAY_NODE_VA + NODE_VTABLE, 0).expect("in test RAM");
        assert!(!midi_relay_head(&unknown), "unknown layout");
        assert!(!midi_relay_head(&[0u8; 16]), "short RAM");
    }

    #[test]
    fn the_clock_receiver_subscription_is_read_from_its_flag() {
        let mut ram = midi_ram(&[CLOCK_RX_NODE_VA, MIDI_RELAY_NODE_VA]);
        assert_eq!(clock_rx_subscribed(&ram), Some(true));
        assert_eq!(clock_rx_subscribed(&midi_ram(&[MIDI_RELAY_NODE_VA])), Some(false));
        set_ram_byte(&mut ram, CLOCK_RX_NODE_VA + CLOCK_RX_SUBSCRIBED, 2).expect("in test RAM");
        assert_eq!(clock_rx_subscribed(&ram), None, "a flag holding neither value");
        assert_eq!(clock_rx_subscribed(&[0u8; 16]), None, "short RAM");
    }

    #[test]
    fn a_short_ram_is_refused_without_a_panic() {
        let cut = midi_ram(&[CLOCK_RX_NODE_VA, MIDI_RELAY_NODE_VA])[..(MIDI_RING_VA - XT_RAM_BASE) as usize].to_vec();
        for mut ram in [vec![0u8; 16], cut] {
            assert!(!midi_layout_known(&ram));
            assert_eq!(midi_ring(&ram), None);
            assert!(!midi_hang_shape(&ram));
            assert!(!keep_midi_relay_first(&mut ram));
            assert!(!rescue_midi_hang(&mut ram));
        }
    }
}

#[cfg(test)]
mod clock_dt1_ring_tests {
    use super::*;

    const START: u32 = MIDI_RING_START_VA;
    const ENTRIES: u32 = (MIDI_RING_END_VA - MIDI_RING_START_VA) / 4;

    /// The ring's entry `step` as an address.
    fn entry(step: u32) -> u32 {
        START + 4 * (step % ENTRIES)
    }

    /// A hung layout with a clock-source DT1 from entry `dt1`, the read and write at entries `read` and `write`.
    fn ring(dt1: u32, read: u32, write: u32) -> Vec<u8> {
        let mut ram = hung_midi_ram();
        put_clock_dt1(&mut ram, dt1);
        set_ram_u32(&mut ram, MIDI_RING_VA + RING_READ, entry(read)).expect("in test RAM");
        set_ram_u32(&mut ram, MIDI_RING_VA + RING_WRITE, entry(write)).expect("in test RAM");
        ram
    }

    /// The state of a DT1 pushed with the ring's write at its start.
    fn state(ram: &[u8]) -> Option<ClockDt1> {
        clock_dt1_state(ram, START)
    }

    #[test]
    fn a_dt1_not_yet_written_is_unwritten() {
        assert_eq!(state(&ring(1, 0, 0)), Some(ClockDt1::Unwritten), "nothing written since the push");
        assert_eq!(state(&ring(3, 0, 2)), Some(ClockDt1::Unwritten), "written up to entry 2 only");
    }

    #[test]
    fn a_dt1_ahead_of_the_read_is_unread() {
        assert_eq!(state(&ring(1, 0, 5)), Some(ClockDt1::Unread));
        assert_eq!(state(&ring(1, 0, 1)), Some(ClockDt1::Unread), "its first entry just written");
    }

    #[test]
    fn a_read_on_its_body_is_at_read() {
        for read in 1..=4 {
            assert_eq!(state(&ring(1, read, 5)), Some(ClockDt1::AtRead), "read on body entry {read}");
        }
        assert_eq!(state(&ring(1, 5, 5)), Some(ClockDt1::Passed), "the next message's entry is past the DT1");
    }

    #[test]
    fn a_later_dt1_decides_over_an_earlier_one() {
        let mut ram = hung_midi_ram();
        put_clock_dt1(&mut ram, 1);
        put_clock_dt1(&mut ram, 6);
        set_ram_u32(&mut ram, MIDI_RING_VA + RING_READ, entry(5)).expect("in test RAM");
        set_ram_u32(&mut ram, MIDI_RING_VA + RING_WRITE, entry(10)).expect("in test RAM");
        assert_eq!(state(&ram), Some(ClockDt1::Unread), "the DT1 pushed last, not the earlier one");
    }

    #[test]
    fn a_read_past_its_last_body_entry_is_passed() {
        assert_eq!(state(&ring(1, 6, 6)), Some(ClockDt1::Passed));
        assert_eq!(state(&ring(1, 9, 9)), Some(ClockDt1::Passed));
    }

    #[test]
    fn a_dt1_across_the_ring_end_is_found_and_judged() {
        let recorded = entry(ENTRIES - 2);
        assert_eq!(clock_dt1_state(&ring(ENTRIES - 1, ENTRIES - 1, 2), recorded), Some(ClockDt1::AtRead));
        assert_eq!(clock_dt1_state(&ring(ENTRIES - 1, 0, 2), recorded), Some(ClockDt1::AtRead));
        assert_eq!(clock_dt1_state(&ring(ENTRIES - 1, ENTRIES - 2, 2), recorded), Some(ClockDt1::Unread));
    }

    #[test]
    fn an_unknown_layout_is_none() {
        assert_eq!(clock_dt1_state(&vec![0; 0x20000], START), None);
    }
}

#[cfg(test)]
mod relink_tests {
    use super::*;

    #[test]
    fn a_relink_leaves_the_subscribed_flag_clear() {
        let mut ram = hung_midi_ram();
        assert!(rescue_midi_list(&mut ram));
        assert!(midi_relay_head(&ram), "the relay heads the list with the receiver behind it");
        assert_eq!(clock_rx_subscribed(&ram), Some(false), "flag clear");
    }

    #[test]
    fn an_unlink_restores_the_unsubscribed_list_from_a_relink() {
        let mut ram = hung_midi_ram();
        assert!(rescue_midi_list(&mut ram));
        assert!(unlink_relinked_receiver(&mut ram), "unlinked");
        assert!(midi_list_hang_shape(&ram), "the hang's unsubscribed shape again");
    }

    #[test]
    fn an_unlink_leaves_a_list_whose_flag_is_set_alone() {
        let mut ram = hung_midi_ram();
        assert!(rescue_midi_list(&mut ram));
        set_ram_byte(&mut ram, CLOCK_RX_NODE_VA + CLOCK_RX_SUBSCRIBED, 1).expect("in test RAM");
        let before = ram.clone();
        assert!(!unlink_relinked_receiver(&mut ram), "not restored");
        assert_eq!(ram, before, "RAM untouched");
    }
}
