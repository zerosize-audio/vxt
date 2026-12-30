//! V-Synth physical memory map (SH7750 bus areas) and the [`sh4::Bus`] implementation.
//!
//! | Area | Physical range            | Device                                        |
//! |------|---------------------------|-----------------------------------------------|
//! | 0    | 0x0000_0000..0x0400_0000  | 4 MiB NOR flash (mirrored)                    |
//! | 1    | 0x0400_0000..0x0800_0000  | Roland system gate array (unknown → logged)   |
//! | 2    | 0x0800_0000..0x0C00_0000  | ESP DSP memories/registers (unknown → logged) |
//! | 3    | 0x0C00_0000..0x1000_0000  | 64 MiB SDRAM                                  |
//! | 4    | 0x1000_0000..0x1400_0000  | DSP host port at +0x0000/+0x2000; NAND ports; XT: 16550 UART at 0x1100_0000 (+ unknown) |
//! | 5    | 0x1400_0000..0x1800_0000  | XT: PC card slot when a card is inserted (see [`crate::pccard`]); else unknown → logged |
//! | 6    | 0x1800_0000..0x1C00_0000  | XT: display controller (0x1800_0000..0x1802_0000); else PCMCIA (unknown → logged) |
//! | P4   | 0xE000_0000..             | SH7750 on-chip peripherals                    |

use std::collections::{BTreeMap, HashMap, VecDeque};

use crate::Model;
use crate::dmac::DmaJob;
use crate::dsp::{Dsp, MAX_BATCH};
use crate::idle;
use crate::esp::{self, Esp};
use crate::flash::Flash;
use crate::nand::Nand;
use crate::uart16550::{self, Uart16550};
use crate::panel::Panel;
use crate::pccard::{PcCard, Space};
use crate::sh7750::{AddrBuildHasher, Sh7750};
use crate::video::{Video, WINDOW_LEN};

/// Area 5: the PC card slot (PCMCIA interface; PTEA selects the space).
const AREA5: core::ops::Range<u32> = 0x1400_0000..0x1800_0000;
/// Physical address of the PC card slot's power and reset latch (area 4, write-only). The OS
/// writes it as a byte; it stays an unmodelled register as well, so its last value is in the
/// board state.
const CARD_LATCH: u32 = 0x1380_0000;
/// Card latch bit: card supply on. The OS sets it before it touches the card and clears it when
/// the card has been idle a while.
const CARD_POWER: u8 = 0x08;
/// Card latch bit: card reset released (the OS sets it after the supply).
const CARD_RUN: u8 = 0x80;

/// Physical base of the display controller window (area 6).
const VIDEO_BASE: u32 = 0x1800_0000;

const SDRAM_BASE: u32 = 0x0C00_0000;
const SDRAM_SIZE: usize = 64 << 20;

/// Physical base of the second RAM bank on area 2 (V-Synth XT only).
const XT_RAM_BASE: u32 = 0x0800_0000;
const XT_RAM_SIZE: usize = 64 << 20;

/// Physical base of the NAND data port (area 4, four byte cycles wide).
const NAND_DATA: u32 = 0x1200_0000;
/// Physical address of the NAND control latch (area 4, write-only).
const NAND_CTRL: u32 = 0x1300_0000;
/// Control latch bits: chip enable (active high), command latch enable, address latch enable.
/// Bit 3 is write-protect release (1 = writable); it is not modelled yet.
const NAND_CE: u8 = 0x02;
const NAND_CLE: u8 = 0x04;
const NAND_ALE: u8 = 0x01;
/// Maker and device code of the internal chip (Samsung 64 MB small-page part).
const NAND_ID: (u8, u8) = (0xEC, 0x76);
/// Number of most recent command bytes kept in [`NandStats::last_commands`].
const NAND_LAST_COMMANDS: usize = 16;
/// Number of most recent control-latch writes kept in [`NandStats::latch_history`].
const NAND_LATCH_HISTORY: usize = 32;

/// Little-endian load of `size` bytes at `bank[i..]`.
#[inline]
fn ram_read(bank: &[u8], i: usize, size: u8) -> u32 {
    let b = &bank[i..i + size as usize];
    match size {
        1 => u32::from(b[0]),
        2 => u32::from(u16::from_le_bytes([b[0], b[1]])),
        _ => u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
    }
}

/// Little-endian store of `size` bytes at `bank[i..]`.
#[inline]
fn ram_write(bank: &mut [u8], i: usize, size: u8, v: u32) {
    let b = &mut bank[i..i + size as usize];
    match size {
        1 => b[0] = v as u8,
        2 => b.copy_from_slice(&(v as u16).to_le_bytes()),
        _ => b.copy_from_slice(&v.to_le_bytes()),
    }
}

/// Default for [`Board::dsp_enabled`] when a board is decoded.
const fn dsp_enabled_default() -> bool {
    true
}

/// XT area-1 window the DMA writes the DSP input frames to (fixed address, 4-byte accesses).
const AUDIO_IN: core::ops::Range<u32> = 0x0400_0000..0x0401_0000;
/// XT area-1 window the DMA reads the DSP output frames from.
const AUDIO_OUT: core::ops::Range<u32> = 0x0401_0000..0x0402_0000;

/// Value mask for an access of `size` bytes.
const fn size_mask(size: u8) -> u32 {
    if size >= 4 { u32::MAX } else { (1u32 << (8 * size as u32)) - 1 }
}

/// Physical area 1 (the Roland system gate array / audio path), `0x0400_0000..0x0800_0000`.
const AREA1: core::ops::Range<u32> = 0x0400_0000..0x0800_0000;

/// INTEVT code of external interrupt level `level` (1..=15): `0x200 + (15 - level) * 0x20`.
#[must_use]
pub fn irl_intevt(level: u8) -> u32 {
    0x200 + (15 - u32::from(level).min(15)) * 0x20
}

/// An external interrupt line (IRL) driven by a periodic device model.
///
/// The source first raises at step `phase + period_steps` and then every `period_steps` machine
/// steps. A raise while the request is still pending is counted as `missed` and changes nothing
/// else. Acknowledging the request clears `pending`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct IrlSource {
    /// Interrupt level, 1..=15 (level 0 and levels above 15 are never delivered).
    pub level: u8,
    /// Machine steps between raises; 0 disables the source.
    pub period_steps: u64,
    /// Step offset of the schedule.
    pub phase: u64,
    /// Request is asserted and waiting to be accepted.
    pub pending: bool,
    /// Raises, including missed ones.
    pub raised: u64,
    /// Requests accepted by the CPU.
    pub acked: u64,
    /// Raises that found the request already pending.
    pub missed: u64,
}

impl IrlSource {
    /// A source at `level` raising every `period_steps` steps, with no phase offset.
    #[must_use]
    pub const fn new(level: u8, period_steps: u64) -> Self {
        Self { level, period_steps, phase: 0, pending: false, raised: 0, acked: 0, missed: 0 }
    }

    /// INTEVT code of this source.
    #[must_use]
    pub fn intevt(&self) -> u32 {
        irl_intevt(self.level)
    }
}

/// One logged access site.
#[derive(Clone, Copy, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct AccessStat {
    /// Number of reads.
    pub reads: u64,
    /// Number of writes.
    pub writes: u64,
    /// PC of the first access.
    pub first_pc: u32,
    /// Last value written.
    pub last_write: u32,
}

/// Activity counters for the internal NAND chip.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct NandStats {
    /// Command bytes latched by the chip, counted by value.
    pub commands: BTreeMap<u8, u64>,
    /// The most recent command bytes, oldest first (at most 16).
    pub last_commands: VecDeque<u8>,
    /// Data-port read cycles delivered to a selected chip.
    pub reads: u64,
    /// Data-port write cycles delivered to a selected chip (command, address and data cycles).
    pub writes: u64,
    /// The most recent control-latch write values, oldest first (at most 32).
    pub latch_history: VecDeque<u8>,
}

impl NandStats {
    fn record_command(&mut self, cmd: u8) {
        *self.commands.entry(cmd).or_default() += 1;
        if self.last_commands.len() == NAND_LAST_COMMANDS {
            self.last_commands.pop_front();
        }
        self.last_commands.push_back(cmd);
    }

    fn record_latch(&mut self, v: u8) {
        if self.latch_history.len() == NAND_LATCH_HISTORY {
            self.latch_history.pop_front();
        }
        self.latch_history.push_back(v);
    }

    /// Total number of command bytes latched.
    #[must_use]
    pub fn total_commands(&self) -> u64 {
        self.commands.values().sum()
    }
}

/// The part of the bus an address belongs to (see [`Board::region`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Region {
    /// Main SDRAM bank.
    Sdram,
    /// Area-2 RAM bank (XT only).
    XtRam,
    /// NAND data and control ports (XT only).
    Nand,
    /// 16550-compatible UART registers at area 4 (XT only).
    Uart,
    /// NOR flash, read-only for the CPU.
    Flash,
    /// On-chip peripherals (P4 `0xE000_0000` and up).
    Soc,
    /// Display controller window (XT only).
    Video,
    /// Area 5 with a card in the slot.
    PcCard,
    /// Anything else: unmodelled ports and the modelled DSP and ESP windows.
    Unmodelled,
}

/// The board: everything the CPU can address.
#[derive(serde::Serialize, serde::Deserialize)]
#[allow(clippy::struct_excessive_bools, reason = "independent device flags, not a state machine")]
pub struct Board {
    /// Which Roland model this board belongs to.
    pub model: Model,
    /// NOR flash (area 0).
    pub flash: Flash,
    /// SDRAM (area 3).
    #[serde(with = "serde_bytes")]
    pub sdram: Vec<u8>,
    /// Second RAM bank at area 2, `0x0800_0000..0x0C00_0000` (V-Synth XT only; empty on the
    /// V-Synth, where area 2 stays unmodelled I/O).
    #[serde(with = "serde_bytes")]
    pub xt_ram: Vec<u8>,
    /// On-chip peripherals.
    pub soc: Sh7750,
    /// Backing store for devices that are not modelled yet (register file semantics). Written in
    /// key order so that equal states give equal snapshot bytes.
    #[serde(serialize_with = "crate::board::sorted_map")]
    unmodelled: HashMap<u32, u8, AddrBuildHasher>,
    /// Access statistics for unmodelled devices, keyed by physical address.
    pub io_log: BTreeMap<u32, AccessStat>,
    /// Print each new unmodelled address the first time it is touched.
    pub log_new_io: bool,
    /// PC of the instruction being executed (set by the machine before each step).
    pub pc: u32,
    /// Interrupts accepted by the CPU, counted per INTEVT code.
    pub irq_counts: BTreeMap<u32, u64>,
    /// Display controller (V-Synth XT only; accesses on V-Synth stay unmodelled I/O).
    pub video: Video,
    /// Front-panel microcontroller, reached over SCIF channel 2.
    pub panel: Panel,
    /// Internal NAND chip (V-Synth XT only; `None` leaves the NAND ports unmodelled).
    pub nand: Option<Nand>,
    /// Last value written to the NAND control latch at `0x1300_0000`.
    pub nand_latch: u8,
    /// Command, read and write counters for [`Board::nand`].
    pub nand_stats: NandStats,
    /// 16550-compatible UART at `0x1100_0000` (XT only; unmapped on the V-Synth). See
    /// [`crate::uart16550`].
    pub uart: Uart16550,
    /// External interrupt lines, see [`IrlSource`]. Empty by default.
    pub irl_sources: Vec<IrlSource>,
    /// Bytes the DMAC wrote to area 1 (`0x0400_0000..0x0800_0000`), in write order, up to
    /// [`Board::audio_capture_limit`].
    #[serde(with = "serde_bytes")]
    pub audio_capture: Vec<u8>,
    /// Capture limit in bytes; 0 disables the capture.
    pub audio_capture_limit: usize,
    /// DMA transfers whose destination is in area 1.
    pub audio_dma_jobs: u64,
    /// Current machine step, set by [`crate::Machine::step`]. Transient: not in snapshots.
    #[serde(skip)]
    pub step: u64,
    /// ESP host-port transaction log and memory image. Transient: not in snapshots, so the
    /// snapshot encoding of the board is unchanged.
    #[serde(skip)]
    pub esp: Esp,
    /// The ESP effects DSP behind the host port, see [`crate::dsp`]. Transient for now: a
    /// snapshot restores it at power-on state.
    #[serde(skip)]
    pub dsp: Dsp,
    /// Clock the DSP frames from the cycle clock (`--no-dsp` clears it: the pre-DSP audio path,
    /// and a baseline for timing). Transient.
    #[serde(skip, default = "dsp_enabled_default")]
    pub dsp_enabled: bool,
    /// Bus stores and reads of anything but RAM and flash since reset. Transient: used by the
    /// idle-loop detector to recognise iterations that touch no device.
    #[serde(skip)]
    pub impure_ops: u64,
    /// Bitmap over 4 KiB physical pages (bits 0..2^28) of RAM pages holding compiled JIT code.
    /// Empty until the first [`sh4::Bus::mark_code_page`]. Transient.
    #[serde(skip)]
    code_pages: Vec<u64>,
    /// True once any code page has been marked; RAM writes test the bitmap only then.
    #[serde(skip)]
    code_any: bool,
    /// Code pages written since the last [`sh4::Bus::take_dirty_code_pages`] (physical bases).
    #[serde(skip)]
    dirty_code: Vec<u32>,
    /// Incremented whenever any marked code page is written or code-page marks are cleared.
    #[serde(skip)]
    code_gen: u64,
    /// Set by any flash write; the JIT discards its flash blocks when it sees it. Transient.
    #[serde(skip)]
    flash_written: bool,
    /// Lazy device advancing: the lag and the cached device decisions (see [`crate::lazy`]).
    /// Transient: a board is encoded only between run calls, with no lag.
    #[serde(skip)]
    pub(crate) lazy: crate::lazy::Lazy,
    /// The card in the PC card slot. Not in snapshots: the caller keeps the image and inserts it
    /// again after a restore (see [`crate::Machine::insert_card`]).
    #[serde(skip)]
    pub(crate) card: Option<PcCard>,
    /// Last value written to PTEA (the CPU passes every PTEA write to the bus); its SA bits select
    /// the card's space. Transient: the CPU keeps the register, and
    /// [`crate::Machine::insert_card`] copies it from there.
    #[serde(skip)]
    pub(crate) ptea: u32,
}

impl Board {
    /// Build a board around a flash image.
    ///
    /// `nand_raw` is the raw NAND image; it is attached only to the V-Synth XT.
    #[must_use]
    pub fn new(flash: Vec<u8>, model: Model, nand_raw: Option<Vec<u8>>) -> Self {
        let nand = match (model, nand_raw) {
            (Model::VSynthXt, Some(raw)) => Some(Nand::new(raw, NAND_ID)),
            _ => None,
        };
        Self {
            model,
            flash: Flash::new(flash),
            sdram: vec![0; SDRAM_SIZE],
            xt_ram: if model == Model::VSynthXt { vec![0; XT_RAM_SIZE] } else { Vec::new() },
            soc: Sh7750::new(),
            unmodelled: HashMap::default(),
            io_log: BTreeMap::new(),
            log_new_io: true,
            pc: 0,
            irq_counts: BTreeMap::new(),
            video: Video::new(),
            panel: Panel::new(),
            nand,
            nand_latch: 0,
            nand_stats: NandStats::default(),
            uart: Uart16550::new(),
            irl_sources: Vec::new(),
            audio_capture: Vec::new(),
            audio_capture_limit: 0,
            audio_dma_jobs: 0,
            step: 0,
            esp: Esp::default(),
            dsp: Dsp::default(),
            dsp_enabled: true,
            impure_ops: 0,
            code_pages: Vec::new(),
            code_any: false,
            dirty_code: Vec::new(),
            code_gen: 0,
            flash_written: false,
            lazy: crate::lazy::Lazy::default(),
            card: None,
            ptea: 0,
        }
    }

    /// Forget every code-page mark and pending dirty page (used when the JIT drops its cache).
    pub fn clear_code_pages(&mut self) {
        self.code_pages.clear();
        self.code_any = false;
        self.dirty_code.clear();
        self.code_gen = self.code_gen.wrapping_add(1);
    }

    /// Generation counter bumped whenever any marked code page is modified or cleared.
    #[inline]
    #[must_use]
    pub(crate) fn code_gen(&self) -> u64 {
        self.code_gen
    }

    /// Whether the 4 KiB physical page containing `phys` is currently marked as a code page.
    #[inline]
    #[must_use]
    pub(crate) fn is_code_page_marked(&self, phys: u32) -> bool {
        if !self.code_any {
            return false;
        }
        let page = phys >> 12;
        self.code_pages.get((page >> 6) as usize).is_some_and(|w| *w & (1u64 << (page & 63)) != 0)
    }

    /// A RAM write landed at physical `phys`: if its page holds compiled code, clear the mark and
    /// record the page as dirty. The interpreter pays one bool test per RAM write.
    #[inline]
    fn ram_written(&mut self, phys: u32) {
        if self.code_any {
            self.code_page_written(phys);
        }
    }

    #[inline(never)]
    fn code_page_written(&mut self, phys: u32) {
        let page = phys >> 12;
        if let Some(word) = self.code_pages.get_mut((page >> 6) as usize) {
            let bit = 1u64 << (page & 63);
            if *word & bit != 0 {
                *word &= !bit;
                self.dirty_code.push(page << 12);
                self.code_gen = self.code_gen.wrapping_add(1);
            }
        }
    }

    /// Raise the IRL sources whose schedule falls in `(prev, now]`, in CPU cycles. A single
    /// instruction may take two cycles, so a raise is found by interval, never by exact match.
    pub fn tick_irl(&mut self, prev: u64, now: u64) {
        for s in &mut self.irl_sources {
            if s.period_steps == 0 {
                continue;
            }
            let n = raises_through(s, now) - raises_through(s, prev);
            if n == 0 {
                continue;
            }
            s.raised += n;
            if s.pending {
                s.missed += n;
            } else {
                s.pending = true;
                s.missed += n - 1;
            }
        }
    }

    /// Cycle of the next IRL raise after `now`, over all enabled sources.
    #[must_use]
    pub fn next_irl_raise(&self, now: u64) -> Option<u64> {
        self.irl_sources
            .iter()
            .filter(|s| s.period_steps != 0)
            .map(|s| {
                let first = s.phase + s.period_steps;
                if now < first {
                    first
                } else {
                    first + ((now - first) / s.period_steps + 1) * s.period_steps
                }
            })
            .min()
    }

    /// Whether DMA channel `ch` (0 or 1) is DREQ-paced: the XT gate array requests its units, one
    /// per DSP frame, so the transfer follows the sample clock instead of running as a whole job.
    /// Only on the XT with the DSP clocked, and only for channels whose CHCR selects the external
    /// request (see [`crate::dmac::Channel::external_request`]). Other channels keep the job model.
    #[must_use]
    pub fn dreq_paced(&self, ch: usize) -> bool {
        self.dsp_enabled && self.model == Model::VSynthXt && ch < 2 && self.soc.dmac.channels[ch].external_request()
    }

    /// Bit mask of the DREQ-paced channels (bit `n` = channel `n`), see [`Board::dreq_paced`].
    #[must_use]
    pub fn paced_mask(&self) -> u8 {
        (0..2).filter(|&ch| self.dreq_paced(ch)).fold(0, |m, ch| m | 1 << ch)
    }

    /// Whether a DREQ-paced channel is armed, so that it has a unit to move at the next frame.
    /// The event cap keeps the next DSP frame boundary while this holds.
    #[must_use]
    pub fn dreq_pending(&self) -> bool {
        self.dsp_enabled && (0..2).any(|ch| self.dreq_paced(ch) && self.soc.dmac.paced_ready(ch))
    }

    /// Run every DSP frame due by cycle `now`, each at its own sample boundary. A frame in the
    /// reference order (see [`crate::dsp`]): the program pass and the output read; the DREQ-paced
    /// ch1 then moves one unit (8 input words) into the input FIFO, which the frame takes whole;
    /// the frame boundary; then the DREQ-paced ch0 moves one unit of the frame's outputs out, or
    /// the frame is dropped when ch0 is not armed. Job-mode channels keep their FIFO behaviour.
    pub fn run_audio_frames(&mut self, now: u64) {
        if !self.dsp_enabled {
            return;
        }
        loop {
            let due = self.dsp.frames_due(now);
            if due == 0 {
                return;
            }
            if !self.run_audio_batch(due) {
                self.run_audio_frame();
            }
        }
    }

    /// Flash changed since [`sh4::Bus::take_flash_written`].
    pub(crate) fn flash_dirty(&self) -> bool {
        self.flash_written
    }

    /// Most frames that lag behind the clock (see [`Board::frames_due`]).
    const MAX_FRAME_LAG: u64 = MAX_BATCH as u64;

    /// The cycle by which the DSP frames must have run. In exact timing every frame runs when it is
    /// due. In block timing (`Lazy::defer_frames`) frames may lag, so that several run together, for as
    /// long as nothing tells the CPU the time: until the next device event, until a device is read or
    /// a DMA or DSP register written, until the frame that ends a paced channel's transfer, and for
    /// [`Board::MAX_FRAME_LAG`] frames at most. A lagging frame reads and writes its part of the DMA
    /// buffers late, so running past any of these breaks programs that refill a buffer behind the DMA.
    #[must_use]
    pub(crate) fn frames_due(&self) -> u64 {
        if !self.lazy.defer_frames || !self.lazy.active || self.esp.log_enabled || self.audio_capture_limit != 0 {
            return self.dsp.next_frame_cycle();
        }
        let mut frames = Self::MAX_FRAME_LAG;
        for ch in [0, 1] {
            if self.dreq_paced(ch) && self.soc.dmac.paced_ready(ch) {
                frames = frames.min(u64::from(self.soc.dmac.channels[ch].tcr));
            }
        }
        self.dsp.frame_cycle(frames.max(1) - 1)
    }

    /// Run up to `due` frames at once: both DREQ-paced channels armed on incrementing RAM <-> DSP
    /// AREA1, no ESP logging, no raw DMA capture. False, with nothing done, when that is not so.
    fn run_audio_batch(&mut self, due: u64) -> bool {
        if self.esp.log_enabled
            || self.audio_capture_limit != 0
            || !self.dreq_paced(1)
            || !self.dreq_paced(0)
            || !self.soc.dmac.paced_ready(1)
            || !self.soc.dmac.paced_ready(0)
        {
            return false;
        }
        let j1 = self.soc.dmac.unit_job(1);
        let j0 = self.soc.dmac.unit_job(0);
        let (src1, dst1) = (phys(j1.src), phys(j1.dst));
        let (src0, dst0) = (phys(j0.src), phys(j0.dst));
        let units = self.soc.dmac.channels[0].tcr.min(self.soc.dmac.channels[1].tcr);
        let mut n = due.min(u64::from(units)).min(MAX_BATCH as u64) as usize;
        let span = 32 * n as u32;
        // A device side that increments moves through its window.
        let window = |mode: u8| if mode == 0 { 0 } else { span.wrapping_sub(4) };
        if n == 0
            || j1.unit != 32
            || j1.src_mode != 1
            || j1.dst_mode > 1
            || !self.dsp_audio_in(dst1)
            || !self.dsp_audio_in(dst1.wrapping_add(window(j1.dst_mode)))
            || j0.unit != 32
            || j0.src_mode > 1
            || j0.dst_mode != 1
            || !self.dsp_audio_out(src0)
            || !self.dsp_audio_out(src0.wrapping_add(window(j0.src_mode)))
        {
            return false;
        }
        if src1 < dst0.wrapping_add(span) && dst0 < src1.wrapping_add(span) {
            // A frame may read what an earlier one wrote.
            n = 1;
        }
        let len = 32 * n;
        let dst = Self::sdram_index(dst0)
            .filter(|&i| i + len <= SDRAM_SIZE)
            .map(|i| (true, i))
            .or_else(|| self.xt_ram_index(dst0).filter(|&i| i + len <= self.xt_ram.len()).map(|i| (false, i)));
        let (Some(bytes), Some((main, d))) = (self.ram_slice(src1, len), dst) else {
            return false;
        };
        let mut words = [[0i32; 8]; MAX_BATCH];
        for (w, b) in words[..n].as_flattened_mut().iter_mut().zip(bytes.as_chunks::<4>().0) {
            *w = i32::from_le_bytes(*b);
        }
        self.dsp.discard_inputs();
        self.dsp.discard_outputs();
        self.device_access();
        self.audio_dma_jobs += n as u64;
        let mut outs = [[0i32; 8]; MAX_BATCH];
        self.dsp.run_audio_batch_direct(&words[..n], &mut outs[..n]);
        let ram = if main { &mut self.sdram } else { &mut self.xt_ram };
        for (b, w) in ram[d..d + len].as_chunks_mut::<4>().0.iter_mut().zip(outs.as_flattened()) {
            *b = w.to_le_bytes();
        }
        for page in dst0 >> 12..=(dst0 + len as u32 - 1) >> 12 {
            self.ram_written(page << 12);
        }
        self.soc.dmac.finish_units(&j1, n as u32);
        self.soc.dmac.finish_units(&j0, n as u32);
        true
    }

    fn run_audio_frame(&mut self) {
        // Combined fast path: both DREQ-paced channels armed on incrementing RAM <-> DSP AREA1,
        // no ESP logging, no raw DMA capture, no per-frame program timing.
        if !self.esp.log_enabled
            && self.audio_capture_limit == 0
            && !self.dsp.time_program
            && self.dreq_paced(1)
            && self.dreq_paced(0)
            && self.soc.dmac.paced_ready(1)
            && self.soc.dmac.paced_ready(0)
        {
            let j1 = self.soc.dmac.unit_job(1);
            let j0 = self.soc.dmac.unit_job(0);
            let src1 = phys(j1.src);
            let dst1 = phys(j1.dst);
            let src0 = phys(j0.src);
            let dst0 = phys(j0.dst);
            if j1.unit == 32
                && j1.count == 1
                && j1.src_mode == 1
                && j1.dst_mode <= 1
                && self.dsp_audio_in(dst1)
                && (j1.dst_mode == 0 || self.dsp_audio_in(dst1.wrapping_add(28)))
                && j0.unit == 32
                && j0.count == 1
                && j0.src_mode <= 1
                && j0.dst_mode == 1
                && self.dsp_audio_out(src0)
                && (j0.src_mode == 0 || self.dsp_audio_out(src0.wrapping_add(28)))
                && let Some(in_bytes) = self.ram_slice(src1, 32)
            {
                let dst_ok = Self::sdram_index(dst0).is_some_and(|i| i + 32 <= SDRAM_SIZE)
                    || self.xt_ram_index(dst0).is_some_and(|i| i + 32 <= self.xt_ram.len());
                if dst_ok {
                    let mut in_words = [0i32; 8];
                    for (slot, chunk) in in_words.iter_mut().zip(in_bytes.chunks_exact(4)) {
                        *slot = i32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                    }
                    self.dsp.discard_inputs();
                    self.dsp.discard_outputs();
                    self.audio_dma_jobs += 1;
                    self.device_access();
                    let dma_outs = self.dsp.run_audio_frame_direct(&in_words);
                    if let Some(idx) = Self::sdram_index(dst0) {
                        for (k, &w) in dma_outs.iter().enumerate() {
                            self.sdram[idx + k * 4..idx + k * 4 + 4].copy_from_slice(&w.to_le_bytes());
                        }
                    } else if let Some(idx) = self.xt_ram_index(dst0) {
                        for (k, &w) in dma_outs.iter().enumerate() {
                            self.xt_ram[idx + k * 4..idx + k * 4 + 4].copy_from_slice(&w.to_le_bytes());
                        }
                    }
                    let p0 = dst0 & !0xFFF;
                    let p1 = (dst0 + 31) & !0xFFF;
                    self.ram_written(p0);
                    if p1 != p0 {
                        self.ram_written(p1);
                    }
                    self.soc.dmac.finish_unit(&j1);
                    self.soc.dmac.finish_unit(&j0);
                    return;
                }
            }
        }
        let (outs, dma_outs) = self.dsp.frame_program();
        if self.dreq_paced(1) {
            self.dsp.discard_inputs();
            self.paced_unit(1);
        }
        self.dsp.frame_inputs();
        if self.dreq_paced(0) {
            self.dsp.discard_outputs();
        }
        self.dsp.frame_outputs(outs, dma_outs);
        if self.dreq_paced(0) && !self.paced_unit(0) {
            self.dsp.drop_output_frame();
        }
    }

    /// Frames that one [`Board::quiet_horizon`] query looks at. Past it the horizon is the frame
    /// that ends the budget: stopping earlier is always exact, only slower.
    const QUIET_FRAME_BUDGET: u64 = 1024;

    /// The cycle up to which an idle loop with footprint `fp` may be skipped over DREQ-paced DMA
    /// frames: `horizon`, or the first frame before it that is not quiet for the loop. A frame is
    /// quiet when no paced channel reaches TE in it, the ch0 unit writes only bytes the loop
    /// neither reads nor writes, and the ch1 unit reads only bytes the loop does not write, with
    /// RAM on both sides. The units are predicted from the channel registers, which only the CPU
    /// writes, so the prediction holds while no CPU store reaches a device (the loop's proof).
    ///
    /// Frames before the returned cycle may be run by the caller in one `advance_devices` span.
    #[must_use]
    pub(crate) fn quiet_horizon(&self, fp: &idle::Footprint, horizon: u64) -> u64 {
        if !self.dreq_pending() {
            return horizon;
        }
        let paced = [self.dreq_paced(0), self.dreq_paced(1)];
        let ch1_active = paced[1] && self.soc.dmac.paced_ready(1);
        let ch0_active = paced[0] && self.soc.dmac.paced_ready(0);
        if !ch1_active && !ch0_active {
            return self.dsp.frame_cycle(Self::QUIET_FRAME_BUDGET).min(horizon);
        }
        let j1 = ch1_active.then(|| self.soc.dmac.unit_job(1));
        let j0 = ch0_active.then(|| self.soc.dmac.unit_job(0));
        // Analytical O(1) fast path for fixed (0) and incrementing (1) DMA streams (all audio DMA).
        let simple_modes = j1.as_ref().is_none_or(|j| j.src_mode <= 1) && j0.as_ref().is_none_or(|j| j.dst_mode <= 1);
        if simple_modes {
            let mut max_quiet = Self::QUIET_FRAME_BUDGET;
            if let Some(ref job) = j1 {
                max_quiet = max_quiet.min(self.quiet_channel_frames(
                    self.soc.dmac.channels[1].tcr,
                    job,
                    job.src,
                    job.src_mode,
                    false,
                    fp,
                    max_quiet,
                ));
            }
            if let Some(ref job) = j0 {
                max_quiet = max_quiet.min(self.quiet_channel_frames(
                    self.soc.dmac.channels[0].tcr,
                    job,
                    job.dst,
                    job.dst_mode,
                    true,
                    fp,
                    max_quiet,
                ));
            }
            return self.dsp.frame_cycle(max_quiet).min(horizon);
        }
        // Fallback for decrementing mode (mode == 2).
        let mut dmac = self.soc.dmac.clone();
        for ahead in 0..Self::QUIET_FRAME_BUDGET {
            let at = self.dsp.frame_cycle(ahead);
            if at >= horizon {
                return horizon;
            }
            if paced[1] && dmac.paced_ready(1) {
                let job = dmac.unit_job(1);
                if dmac.channels[1].tcr == 1 || !self.quiet_unit(&job, job.src, job.src_mode, false, fp) {
                    return at;
                }
                dmac.finish_unit(&job);
            }
            if paced[0] && dmac.paced_ready(0) {
                let job = dmac.unit_job(0);
                if dmac.channels[0].tcr == 1 || !self.quiet_unit(&job, job.dst, job.dst_mode, true, fp) {
                    return at;
                }
                dmac.finish_unit(&job);
            }
        }
        self.dsp.frame_cycle(Self::QUIET_FRAME_BUDGET).min(horizon)
    }

    /// Maximum number of consecutive quiet frames (capped at `budget`) for one paced DMA channel
    /// whose address mode is fixed (0) or incrementing (1).
    #[allow(clippy::too_many_arguments, reason = "channel state, footprint, and budget")]
    fn quiet_channel_frames(
        &self,
        tcr: u32,
        job: &DmaJob,
        start: u32,
        mode: u8,
        dst: bool,
        fp: &idle::Footprint,
        budget: u64,
    ) -> u64 {
        let max_tcr = if tcr == 0 { (1u64 << 24) - 1 } else { u64::from(tcr - 1) };
        let cap = budget.min(max_tcr);
        if cap == 0 {
            return 0;
        }
        if mode == 0 {
            return if self.quiet_unit(job, start, mode, dst, fp) { cap } else { 0 };
        }
        // Incrementing stream: frame `k` covers `[start + k*unit, start + (k+1)*unit)`.
        let start = phys(start);
        let bank_end = if Self::sdram_index(start).is_some() {
            SDRAM_BASE + SDRAM_SIZE as u32
        } else if self.xt_ram_index(start).is_some() {
            XT_RAM_BASE + self.xt_ram.len() as u32
        } else {
            return 0;
        };
        let unit = job.unit;
        let bank_frames = u64::from(bank_end - start) / u64::from(unit);
        let mut frames = cap.min(bank_frames);
        if frames == 0 {
            return 0;
        }
        let span = (frames as u32).saturating_mul(unit);
        let end = start.saturating_add(span);
        if let Some(hit) = fp.first_overlap(start, end, dst) {
            frames = u64::from((hit - start) / unit);
        }
        frames
    }

    /// Whether the single unit `job` (one of `Dmac::unit_job`) touches only RAM that the loop
    /// `fp` allows: for a destination (`dst`), no byte the loop reads or writes; for a source, no
    /// byte the loop writes. `start` and `mode` are the unit's address and mode.
    fn quiet_unit(&self, job: &DmaJob, start: u32, mode: u8, dst: bool, fp: &idle::Footprint) -> bool {
        let access = job.unit.min(4);
        (0..job.unit / access).all(|e| {
            let lo = element_addr(start, mode, e * access);
            let hi = lo + access;
            self.is_ram(lo) && self.is_ram(hi - 1) && if dst { !fp.touches(lo, hi) } else { !fp.stores_into(lo, hi) }
        })
    }

    /// Whether a physical address is SDRAM or the XT second RAM bank.
    fn is_ram(&self, addr: u32) -> bool {
        matches!(self.region(addr), Region::Sdram | Region::XtRam)
    }

    /// Move one DREQ unit of channel `ch` on the bus and record it in the DMAC. False when the
    /// channel is not armed (nothing moves).
    fn paced_unit(&mut self, ch: usize) -> bool {
        if !self.soc.dmac.paced_ready(ch) {
            return false;
        }
        let job = self.soc.dmac.unit_job(ch);
        self.copy_units(&job);
        self.soc.dmac.finish_unit(&job);
        true
    }

    /// Execute a DMA transfer on the bus and report its completion to the DMAC.
    ///
    /// The transfer is a sequence of accesses of `min(unit, 4)` bytes: 8-bit, 16-bit or 32-bit
    /// each, so a 32-byte block is eight longword accesses. Element `e` is at the start address
    /// plus `e * access` (increment), minus it (decrement), or stays put (fixed). Writes into area
    /// 1 are appended to [`Board::audio_capture`] while under the limit.
    pub fn run_dma(&mut self, job: DmaJob) {
        self.copy_units(&job);
        self.soc.dmac.finish(&job);
    }

    /// Copy the data of `job` (its `count` units) on the bus, without touching the DMAC registers.
    fn copy_units(&mut self, job: &DmaJob) {
        let access = job.unit.min(4);
        let per_unit = job.unit / access;
        let total = job.count * per_unit;
        let to_area1 = AREA1.contains(&phys(job.dst));
        if to_area1 {
            self.audio_dma_jobs += 1;
        }
        // Fast paths for 32-bit audio DMA between RAM (SDRAM or XT RAM) and the DSP AREA1 windows.
        if access == 4 && total > 0 && !self.esp.log_enabled {
            let byte_len = (total as usize).saturating_mul(4);
            let src_p = phys(job.src);
            let dst_p = phys(job.dst);
            let last_off = (total - 1).saturating_mul(4);
            // ch1 fast path: incrementing RAM -> DSP audio input window (fixed or incrementing).
            if job.src_mode == 1
                && job.dst_mode <= 1
                && self.dsp_audio_in(dst_p)
                && (job.dst_mode == 0 || self.dsp_audio_in(dst_p.wrapping_add(last_off)))
                && self.audio_capture_limit == 0
                && let Some(src_slice) = self.ram_slice(src_p, byte_len)
            {
                let mut words = [0i32; 8];
                if byte_len == 32 {
                    for (slot, chunk) in words.iter_mut().zip(src_slice.chunks_exact(4)) {
                        *slot = i32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                    }
                    self.device_access();
                    for w in words {
                        self.dsp.push_input(w);
                    }
                    return;
                }
                let copied: Vec<i32> = src_slice
                    .chunks_exact(4)
                    .map(|c| i32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                    .collect();
                self.device_access();
                for w in copied {
                    self.dsp.push_input(w);
                }
                return;
            }
            // ch0 fast path: DSP audio output window (fixed or incrementing) -> incrementing RAM.
            if job.src_mode <= 1
                && job.dst_mode == 1
                && self.dsp_audio_out(src_p)
                && (job.src_mode == 0 || self.dsp_audio_out(src_p.wrapping_add(last_off)))
            {
                let in_sdram = Self::sdram_index(dst_p).filter(|&i| i + byte_len <= SDRAM_SIZE);
                let in_xt = if in_sdram.is_none() {
                    self.xt_ram_index(dst_p).filter(|&i| i + byte_len <= self.xt_ram.len())
                } else {
                    None
                };
                if in_sdram.is_some() || in_xt.is_some() {
                    self.device_access();
                    if let Some(idx) = in_sdram {
                        for off in (0..byte_len).step_by(4) {
                            let v = self.dsp.pop_output() as u32;
                            self.sdram[idx + off..idx + off + 4].copy_from_slice(&v.to_le_bytes());
                        }
                    } else if let Some(idx) = in_xt {
                        for off in (0..byte_len).step_by(4) {
                            let v = self.dsp.pop_output() as u32;
                            self.xt_ram[idx + off..idx + off + 4].copy_from_slice(&v.to_le_bytes());
                        }
                    }
                    let first_page = dst_p & !0xFFF;
                    let last_page = (dst_p + byte_len as u32 - 1) & !0xFFF;
                    self.ram_written(first_page);
                    if last_page != first_page {
                        let mut p = first_page + 0x1000;
                        while p <= last_page {
                            self.ram_written(p);
                            p += 0x1000;
                        }
                    }
                    return;
                }
            }
        }
        for e in 0..total {
            let off = e * access;
            let src = element_addr(job.src, job.src_mode, off);
            let dst = element_addr(job.dst, job.dst_mode, off);
            let v = match access {
                1 => u32::from(sh4::Bus::read8(self, src)),
                2 => u32::from(sh4::Bus::read16(self, src)),
                _ => sh4::Bus::read32(self, src),
            };
            match access {
                1 => sh4::Bus::write8(self, dst, v as u8),
                2 => sh4::Bus::write16(self, dst, v as u16),
                _ => sh4::Bus::write32(self, dst, v),
            }
            if to_area1 && AREA1.contains(&phys(dst)) {
                let room = self.audio_capture_limit.saturating_sub(self.audio_capture.len());
                let bytes = v.to_le_bytes();
                let n = (access as usize).min(room);
                self.audio_capture.extend_from_slice(&bytes[..n]);
            }
        }
    }

    /// Whether `addr` is a NAND port on this board (the chip must be attached).
    #[inline]
    fn is_nand_port(&self, addr: u32) -> bool {
        self.nand.is_some() && ((NAND_DATA..NAND_DATA + 4).contains(&addr) || addr == NAND_CTRL)
    }

    /// Whether `addr` is a UART register on this board (XT only; the V-Synth leaves the window
    /// unmodelled).
    #[inline]
    fn is_uart(&self, addr: u32) -> bool {
        self.model == Model::VSynthXt && (uart16550::UART_BASE..uart16550::UART_BASE + uart16550::UART_WINDOW).contains(&addr)
    }

    /// UART read of `size` bytes. The chip is on an 8-bit bus: a wider access is one byte cycle per
    /// register, low byte first, each to the register its own address selects.
    fn uart_read(&mut self, addr: u32, size: u8) -> u32 {
        self.impure_ops += 1;
        (0..u32::from(size)).fold(0, |acc, i| acc | (u32::from(self.uart.read(addr + i)) << (8 * i)))
    }

    /// UART write of `size` bytes, one byte cycle each, low byte first.
    fn uart_write(&mut self, addr: u32, size: u8, v: u32) {
        self.impure_ops += 1;
        for i in 0..u32::from(size) {
            self.uart.write(addr + i, (v >> (8 * i)) as u8);
        }
    }

    /// One data-port read cycle: the chip's data-out byte, or `0xFF` when deselected.
    fn nand_read_cycle(&mut self) -> u8 {
        if self.nand_latch & NAND_CE == 0 {
            return 0xFF;
        }
        self.nand_stats.reads += 1;
        self.nand.as_mut().map_or(0xFF, Nand::read_data)
    }

    /// One data-port write cycle, routed by the control latch. Ignored when deselected.
    fn nand_write_cycle(&mut self, byte: u8) {
        let latch = self.nand_latch;
        if latch & NAND_CE == 0 {
            return;
        }
        let Some(nand) = self.nand.as_mut() else {
            return;
        };
        self.nand_stats.writes += 1;
        if latch & NAND_CLE != 0 {
            self.nand_stats.record_command(byte);
            nand.command(byte);
        } else if latch & NAND_ALE != 0 {
            nand.address(byte);
        } else {
            nand.write_data(byte);
        }
    }

    /// NAND port read: 8-bit reads are one cycle, wider reads are consecutive cycles with the
    /// first byte in bits 7..0.
    fn nand_read(&mut self, addr: u32, size: u8) -> u32 {
        if addr == NAND_CTRL {
            return u32::from(self.nand_latch);
        }
        let mut v = 0;
        for i in 0..u32::from(size) {
            v |= u32::from(self.nand_read_cycle()) << (8 * i);
        }
        v
    }

    /// NAND port write: the control latch keeps the low byte; data-port writes are consecutive
    /// cycles, low byte first.
    fn nand_write(&mut self, addr: u32, size: u8, v: u32) {
        if addr == NAND_CTRL {
            self.nand_latch = v as u8;
            self.nand_stats.record_latch(self.nand_latch);
            return;
        }
        for i in 0..u32::from(size) {
            self.nand_write_cycle((v >> (8 * i)) as u8);
        }
    }

    /// Apply the card latch's last value (the low byte of the unmodelled register at
    /// [`CARD_LATCH`]) to the card's supply and reset lines.
    pub(crate) fn card_lines(&mut self) {
        let latch = self.unmodelled.get(&CARD_LATCH).copied().unwrap_or(0);
        if let Some(card) = self.card.as_mut() {
            card.set_slot_lines(latch & CARD_POWER != 0, latch & CARD_RUN == 0);
        }
    }

    /// Whether `addr` reaches the card: area 5 with a card in the slot.
    #[inline]
    fn is_card(&self, addr: u32) -> bool {
        self.card.is_some() && AREA5.contains(&addr)
    }

    /// Whether a physical address falls in the display controller window of this model.
    #[inline]
    fn is_video(&self, addr: u32) -> bool {
        self.model == Model::VSynthXt && (VIDEO_BASE..VIDEO_BASE + WINDOW_LEN as u32).contains(&addr)
    }

    /// Whether `phys` is plain memory for the JIT: RAM in either bank, or flash for reads.
    #[inline]
    fn plain_memory(&self, phys: u32, write: bool) -> bool {
        Self::sdram_index(phys).is_some() || self.xt_ram_index(phys).is_some() || (!write && phys < 0x0400_0000)
    }

    /// Where a physical (or P4) address lands, in the order [`Board::read`] and [`Board::write`]
    /// dispatch.
    #[must_use]
    pub fn region(&self, addr: u32) -> Region {
        if Self::sdram_index(addr).is_some() {
            return Region::Sdram;
        }
        if self.xt_ram_index(addr).is_some() {
            return Region::XtRam;
        }
        if self.is_nand_port(addr) {
            return Region::Nand;
        }
        if self.is_uart(addr) {
            return Region::Uart;
        }
        if self.is_card(addr) {
            return Region::PcCard;
        }
        match addr {
            0x0000_0000..0x0400_0000 => Region::Flash,
            0xE000_0000.. => Region::Soc,
            _ if self.is_video(addr) => Region::Video,
            _ => Region::Unmodelled,
        }
    }

    /// Whether a load of `size` bytes at `addr` returns the same value at every moment between two
    /// device events, so that repeating it inside an idle loop is exact (see [`crate::idle`]).
    /// RAM and flash qualify. No device register does yet: counters (TCNT, WTCNT), FIFO data,
    /// status flags that a read clears, and the NAND, DSP and ESP ports all change or act on a read.
    #[must_use]
    pub fn read_is_stable(&self, addr: u32, size: u8) -> bool {
        let _ = size;
        matches!(self.region(addr), Region::Sdram | Region::XtRam | Region::Flash)
    }

    /// The value a RAM access of `size` bytes at `addr` would see now, or `None` outside RAM.
    #[must_use]
    pub fn ram_value(&self, addr: u32, size: u8) -> Option<u32> {
        if let Some(i) = Self::sdram_index(addr) {
            return Some(ram_read(&self.sdram, i, size));
        }
        self.xt_ram_index(addr).map(|i| ram_read(&self.xt_ram, i, size))
    }

    /// Set a word of data in RAM from outside the CPU, at a physical address. Nothing happens outside RAM.
    /// Not for code: the JIT is not told.
    pub(crate) fn poke(&mut self, addr: u32, value: u32) {
        self.poke_sized(addr, 4, value);
    }

    /// [`Board::poke`] for 16 bits.
    pub(crate) fn poke_half(&mut self, addr: u32, value: u16) {
        self.poke_sized(addr, 2, u32::from(value));
    }

    fn poke_sized(&mut self, addr: u32, size: u8, value: u32) {
        if let Some(i) = Self::sdram_index(addr) {
            ram_write(&mut self.sdram, i, size, value);
        } else if let Some(i) = self.xt_ram_index(addr) {
            ram_write(&mut self.xt_ram, i, size, value);
        }
    }

    /// Borrow a contiguous slice of `len` bytes from physical RAM starting at `addr`, or `None`
    /// if the range does not lie entirely inside one RAM bank.
    #[inline]
    #[must_use]
    pub fn ram_slice(&self, addr: u32, len: usize) -> Option<&[u8]> {
        if let Some(i) = Self::sdram_index(addr) {
            return self.sdram.get(i..i.checked_add(len)?);
        }
        let i = self.xt_ram_index(addr)?;
        self.xt_ram.get(i..i.checked_add(len)?)
    }

    #[inline]
    fn sdram_index(addr: u32) -> Option<usize> {
        addr.checked_sub(SDRAM_BASE).map(|o| o as usize).filter(|&o| o < SDRAM_SIZE)
    }

    /// Offset into the area-2 RAM bank; always `None` when the bank is absent (V-Synth).
    #[inline]
    fn xt_ram_index(&self, addr: u32) -> Option<usize> {
        addr.checked_sub(XT_RAM_BASE).map(|o| o as usize).filter(|&o| o < self.xt_ram.len())
    }

    fn note(&mut self, addr: u32, write: Option<u32>, size: u8) {
        let pc = self.pc;
        let stat = self.io_log.entry(addr).or_insert(AccessStat { first_pc: pc, ..AccessStat::default() });
        // A new address has no access counted yet (every entry gets one below).
        let new = stat.reads == 0 && stat.writes == 0;
        match write {
            Some(v) => {
                stat.writes += 1;
                stat.last_write = v;
            }
            None => stat.reads += 1,
        }
        // Debug and profiling builds print each new I/O address; a release build prints nothing.
        if cfg!(any(debug_assertions, feature = "profiling")) && new && self.log_new_io {
            match write {
                Some(v) => eprintln!("io: pc={pc:08x} W{} {addr:08x} = {v:#x}", size * 8),
                None => eprintln!("io: pc={pc:08x} R{} {addr:08x}", size * 8),
            }
        }
    }

    /// Whether `addr` is the DSP input window (area 1 writes of the DMA), with the DSP clocked.
    #[inline]
    fn dsp_audio_in(&self, addr: u32) -> bool {
        self.dsp_enabled && self.model == Model::VSynthXt && AUDIO_IN.contains(&addr)
    }

    /// Whether `addr` is the DSP output window (the ch0 source), with the DSP clocked.
    #[inline]
    fn dsp_audio_out(&self, addr: u32) -> bool {
        self.dsp_enabled && self.model == Model::VSynthXt && AUDIO_OUT.contains(&addr)
    }

    /// Whether `addr` is one of the XT's plain latches in area 1, above the audio windows: stored
    /// bytes that no modelled device reads or shows, so an access needs no device at the clock.
    #[inline]
    fn is_latch(&self, addr: u32) -> bool {
        (AUDIO_OUT.end..esp::AREA1_RANGE.end).contains(&addr) && self.model == Model::VSynthXt && !self.is_uart(addr)
    }

    /// Whether the ESP model observes this physical address (host port, and area 1 on the XT).
    #[inline]
    fn esp_sees(&self, addr: u32) -> bool {
        esp::HOST_RANGE.contains(&addr) || (self.model == Model::VSynthXt && esp::AREA1_RANGE.contains(&addr))
    }

    fn io_read(&mut self, addr: u32, size: u8) -> u32 {
        // Modelled devices are not unmodelled I/O: their accesses stay out of `io_log`.
        let modelled = self.dsp_audio_out(addr) || esp::HOST_RANGE.contains(&addr);
        if !modelled {
            self.note(addr, None, size);
        }
        let value = if self.dsp_audio_out(addr) {
            // ch0 reads the DSP output words in order from a fixed address (32-byte units).
            (self.dsp.pop_output() as u32) & size_mask(size)
        } else if esp::HOST_RANGE.contains(&addr) {
            (0..u32::from(size)).fold(0, |acc, i| acc | (u32::from(self.dsp.host_read(addr + i)) << (8 * i)))
        } else {
            (0..u32::from(size)).fold(0, |acc, i| {
                acc | (u32::from(self.unmodelled.get(&(addr + i)).copied().unwrap_or(0)) << (8 * i))
            })
        };
        if self.esp.log_enabled && self.esp_sees(addr) {
            self.esp.observe(self.step, self.pc, addr, size, value, esp::Kind::Read);
        }
        value
    }

    fn io_write(&mut self, addr: u32, size: u8, v: u32) {
        // Modelled devices are not unmodelled I/O: their accesses stay out of `io_log`.
        let modelled = self.dsp_audio_in(addr) || esp::HOST_RANGE.contains(&addr);
        if !modelled {
            self.note(addr, Some(v), size);
        }
        if self.dsp_audio_in(addr) {
            // ch1 writes the DMA slots of each input frame to a fixed address, in slot order.
            if size == 4 {
                self.dsp.push_input(v as i32);
            }
        } else if esp::HOST_RANGE.contains(&addr) {
            for i in 0..u32::from(size) {
                self.dsp.host_write(addr + i, (v >> (8 * i)) as u8);
            }
        } else {
            for i in 0..u32::from(size) {
                self.unmodelled.insert(addr + i, (v >> (8 * i)) as u8);
            }
        }
        if self.esp.log_enabled && self.esp_sees(addr) {
            self.esp.observe(self.step, self.pc, addr, size, v, esp::Kind::Write);
        }
    }

    fn read(&mut self, addr: u32, size: u8) -> u32 {
        if let Some(i) = Self::sdram_index(addr) {
            return ram_read(&self.sdram, i, size);
        }
        if let Some(i) = self.xt_ram_index(addr) {
            return ram_read(&self.xt_ram, i, size);
        }
        // Everything but RAM and the flash array is a device (see `crate::lazy`).
        if addr >= 0xE000_0000 {
            self.impure_ops += 1;
            return self.soc_read(addr, size);
        }
        if self.is_latch(addr) {
            return self.io_read(addr, size);
        }
        if addr >= 0x0400_0000 {
            self.device_access();
        }
        if self.is_nand_port(addr) {
            self.impure_ops += 1;
            return self.nand_read(addr, size);
        }
        if self.is_uart(addr) {
            return self.uart_read(addr, size);
        }
        if let Some(card) = self.card.as_mut().filter(|_| AREA5.contains(&addr)) {
            self.impure_ops += 1;
            return card.read(Space::from_ptea(self.ptea), addr - AREA5.start, size);
        }
        match addr {
            0x0000_0000..0x0400_0000 => match size {
                1 => u32::from(self.flash.read8(addr)),
                2 => u32::from(self.flash.read16(addr)),
                _ => self.flash.read32(addr),
            },
            _ if self.is_video(addr) => {
                self.impure_ops += 1;
                let off = addr - VIDEO_BASE;
                match size {
                    1 => u32::from(self.video.read8(off)),
                    2 => u32::from(self.video.read16(off)),
                    _ => self.video.read32(off),
                }
            }
            _ => self.io_read(addr, size),
        }
    }

    fn write(&mut self, addr: u32, size: u8, v: u32) {
        if let Some(i) = Self::sdram_index(addr) {
            ram_write(&mut self.sdram, i, size, v);
            self.ram_written(addr);
            return;
        }
        if let Some(i) = self.xt_ram_index(addr) {
            ram_write(&mut self.xt_ram, i, size, v);
            self.ram_written(addr);
            return;
        }
        // Every write but a RAM write is a device access (see `crate::lazy`).
        if addr >= 0xE000_0000 {
            if addr == sh4::cpu::PTEA {
                self.ptea = v;
                return;
            }
            self.soc_write(addr, size, v);
            return;
        }
        if self.is_latch(addr) {
            self.io_write(addr, size, v);
            return;
        }
        self.device_access();
        if self.is_nand_port(addr) {
            self.nand_write(addr, size, v);
            return;
        }
        if self.is_uart(addr) {
            self.uart_write(addr, size, v);
            return;
        }
        if let Some(card) = self.card.as_mut().filter(|_| AREA5.contains(&addr)) {
            card.write(Space::from_ptea(self.ptea), addr - AREA5.start, size, v);
            return;
        }
        if addr == CARD_LATCH {
            self.io_write(addr, size, v);
            self.card_lines();
            return;
        }
        match addr {
            0x0000_0000..0x0400_0000 => {
                self.flash_written = true;
                match size {
                    4 => {
                        self.flash.write16(addr, v as u16);
                        self.flash.write16(addr + 2, (v >> 16) as u16);
                    }
                    _ => self.flash.write16(addr & !1, v as u16),
                }
            }
            _ if self.is_video(addr) => {
                let off = addr - VIDEO_BASE;
                match size {
                    1 => self.video.write8(off, v as u8),
                    2 => self.video.write16(off, v as u16),
                    _ => self.video.write32(off, v),
                }
            }
            _ => self.io_write(addr, size, v),
        }
    }
}

impl Board {
    /// The highest-priority interrupt the board requests now: the on-chip one, the UART's IRQ2 line
    /// or a pending IRL source. [`sh4::Bus::pending_interrupt`] answers it from a cache.
    pub(crate) fn pending_now(&mut self) -> Option<(u8, u32)> {
        self.soc.cache_priorities();
        let soc = self.soc.pending();
        // The UART's INT output is level-sensitive and wired to IRQ2 (INTEVT 0x300).
        let uart = self.uart.irq_line();
        if !uart && !self.irl_sources.iter().any(|s| s.pending) {
            return soc;
        }
        // ICR.IRLM = 1: the IRL pins are independent IRQ0..3 (INTEVT 0x240/0x2A0/0x300/0x360)
        // whose priorities come from IPRD [15:12], [11:8], [7:4], [3:0] instead of the encoded level.
        let irlm = self.soc.read(0xFFD0_0000, 2) & 0x80 != 0;
        let iprd = if irlm { self.soc.read(0xFFD0_0010, 2) } else { 0 };
        let priority = |intevt: u32, level: u8| -> u8 {
            match (irlm, intevt) {
                (true, 0x240 | 0x2A0 | 0x300 | 0x360) => {
                    let shift = 12 - 4 * ((intevt - 0x240) / 0x60);
                    ((iprd >> shift) & 0xF) as u8
                }
                _ => level,
            }
        };
        // First pending IRL source of the highest priority; an equal-level SoC request wins.
        let irl = self
            .irl_sources
            .iter()
            .filter(|s| s.pending && (1..=15).contains(&s.level))
            .map(|s| (priority(s.intevt(), s.level), s.intevt()))
            // The UART is encoded as level 7 (INTEVT 0x300) when the IRL pins are encoded.
            .chain(uart.then_some((priority(IRQ2_INTEVT, 7), IRQ2_INTEVT)))
            .filter(|&(p, _)| p > 0)
            .fold(None, |best: Option<(u8, u32)>, cand| match best {
                Some((l, _)) if l >= cand.0 => best,
                _ => Some(cand),
            });
        match (soc, irl) {
            (Some(s), Some(i)) if i.0 > s.0 => Some(i),
            (Some(s), _) => Some(s),
            (None, i) => i,
        }
    }
}

/// Serialise a hash map in key order: the same map encoding as the map itself, with a canonical
/// entry order, so that equal maps always give equal bytes.
pub(crate) fn sorted_map<K, V, H, S>(map: &HashMap<K, V, H>, serializer: S) -> Result<S::Ok, S::Error>
where
    K: Ord + serde::Serialize,
    V: serde::Serialize,
    S: serde::Serializer,
{
    use serde::Serialize as _;
    let sorted: BTreeMap<&K, &V> = map.iter().collect();
    sorted.serialize(serializer)
}

/// The two RAM banks are checked before everything else, in the same order as [`Board::read`]
/// and [`Board::write`]; the fast paths below only skip the generic size dispatch.
impl sh4::Bus for Board {
    #[inline]
    fn read8(&mut self, addr: u32) -> u8 {
        if let Some(i) = Self::sdram_index(addr) {
            return ram_read(&self.sdram, i, 1) as u8;
        }
        if let Some(i) = self.xt_ram_index(addr) {
            return ram_read(&self.xt_ram, i, 1) as u8;
        }
        self.read(addr, 1) as u8
    }
    #[inline]
    fn read16(&mut self, addr: u32) -> u16 {
        if let Some(i) = Self::sdram_index(addr) {
            return ram_read(&self.sdram, i, 2) as u16;
        }
        if let Some(i) = self.xt_ram_index(addr) {
            return ram_read(&self.xt_ram, i, 2) as u16;
        }
        self.read(addr, 2) as u16
    }
    #[inline]
    fn read32(&mut self, addr: u32) -> u32 {
        if let Some(i) = Self::sdram_index(addr) {
            return ram_read(&self.sdram, i, 4);
        }
        if let Some(i) = self.xt_ram_index(addr) {
            return ram_read(&self.xt_ram, i, 4);
        }
        self.read(addr, 4)
    }
    #[inline]
    fn write8(&mut self, addr: u32, value: u8) {
        if let Some(i) = Self::sdram_index(addr) {
            if ram_read(&self.sdram, i, 1) != u32::from(value) {
                self.impure_ops += 1;
            }
            ram_write(&mut self.sdram, i, 1, u32::from(value));
            return self.ram_written(addr);
        }
        if let Some(i) = self.xt_ram_index(addr) {
            if ram_read(&self.xt_ram, i, 1) != u32::from(value) {
                self.impure_ops += 1;
            }
            ram_write(&mut self.xt_ram, i, 1, u32::from(value));
            return self.ram_written(addr);
        }
        self.impure_ops += 1;
        self.write(addr, 1, u32::from(value));
    }
    #[inline]
    fn write16(&mut self, addr: u32, value: u16) {
        if let Some(i) = Self::sdram_index(addr) {
            if ram_read(&self.sdram, i, 2) != u32::from(value) {
                self.impure_ops += 1;
            }
            ram_write(&mut self.sdram, i, 2, u32::from(value));
            return self.ram_written(addr);
        }
        if let Some(i) = self.xt_ram_index(addr) {
            if ram_read(&self.xt_ram, i, 2) != u32::from(value) {
                self.impure_ops += 1;
            }
            ram_write(&mut self.xt_ram, i, 2, u32::from(value));
            return self.ram_written(addr);
        }
        self.impure_ops += 1;
        self.write(addr, 2, u32::from(value));
    }
    #[inline]
    fn write32(&mut self, addr: u32, value: u32) {
        if let Some(i) = Self::sdram_index(addr) {
            if ram_read(&self.sdram, i, 4) != value {
                self.impure_ops += 1;
            }
            ram_write(&mut self.sdram, i, 4, value);
            return self.ram_written(addr);
        }
        if let Some(i) = self.xt_ram_index(addr) {
            if ram_read(&self.xt_ram, i, 4) != value {
                self.impure_ops += 1;
            }
            ram_write(&mut self.xt_ram, i, 4, value);
            return self.ram_written(addr);
        }
        self.impure_ops += 1;
        self.write(addr, 4, value);
    }
    fn is_plain_memory(&self, phys: u32, write: bool) -> bool {
        self.plain_memory(phys, write)
    }
    fn mark_code_page(&mut self, phys: u32) {
        let page = phys >> 12;
        if self.code_pages.is_empty() {
            self.code_pages = vec![0; (1 << 16) / 64];
        }
        if let Some(word) = self.code_pages.get_mut((page >> 6) as usize) {
            *word |= 1u64 << (page & 63);
            self.code_any = true;
        }
    }
    fn code_pages_dirty(&self) -> bool {
        !self.dirty_code.is_empty()
    }
    fn take_dirty_code_pages(&mut self) -> Vec<u32> {
        std::mem::take(&mut self.dirty_code)
    }
    fn take_flash_written(&mut self) -> bool {
        std::mem::take(&mut self.flash_written)
    }
    fn ram_regions(&mut self) -> [sh4::RamRegion; 2] {
        let sdram = sh4::RamRegion {
            phys_base: SDRAM_BASE,
            len: SDRAM_SIZE as u32,
            ptr: self.sdram.as_mut_ptr(),
        };
        let xt = if self.xt_ram.is_empty() {
            sh4::RamRegion::EMPTY
        } else {
            sh4::RamRegion {
                phys_base: XT_RAM_BASE,
                len: self.xt_ram.len() as u32,
                ptr: self.xt_ram.as_mut_ptr(),
            }
        };
        [sdram, xt]
    }
    fn code_page_bits(&mut self) -> &[u64] {
        if self.code_pages.is_empty() {
            self.code_pages = vec![0; (1 << 16) / 64];
        }
        &self.code_pages
    }
    fn pending_interrupt(&mut self) -> Option<(u8, u32)> {
        self.pending_cached()
    }
    fn acknowledge_interrupt(&mut self, intevt: u32) {
        self.devices_changed();
        *self.irq_counts.entry(intevt).or_default() += 1;
        if let Some(s) = self.irl_sources.iter_mut().find(|s| s.pending && s.intevt() == intevt) {
            s.pending = false;
            s.acked += 1;
        }
    }
}

/// INTEVT code of the IRQ2 pin, where the UART interrupt output is wired.
const IRQ2_INTEVT: u32 = 0x300;

/// Number of raises of `s` at or before cycle `at`: raises fall on `phase + k * period`, k ≥ 1.
fn raises_through(s: &IrlSource, at: u64) -> u64 {
    let first = s.phase + s.period_steps;
    if at < first { 0 } else { (at - first) / s.period_steps + 1 }
}

/// Physical address of a bus address; P4 (on-chip) addresses pass through unchanged.
#[inline]
pub(crate) const fn phys(addr: u32) -> u32 {
    if addr >= 0xE000_0000 { addr } else { addr & 0x1FFF_FFFF }
}

/// Address of the element `off` bytes into a transfer that starts at `start` in `mode`.
#[inline]
const fn element_addr(start: u32, mode: u8, off: u32) -> u32 {
    let a = match mode {
        1 => start.wrapping_add(off),
        2 => start.wrapping_sub(off),
        _ => start,
    };
    phys(a)
}

#[cfg(test)]
mod tests {
    use sh4::Bus;

    use super::*;

    fn board(model: Model) -> Board {
        let mut b = Board::new(vec![0xFF; 0x1000], model, None);
        b.log_new_io = false;
        b
    }

    #[test]
    fn xt_second_bank_stores_and_loads_little_endian() {
        let mut b = board(Model::VSynthXt);
        b.write8(0x0800_0000, 0xAB);
        assert_eq!(b.read8(0x0800_0000), 0xAB);

        b.write16(0x0800_0010, 0xBEEF);
        assert_eq!(b.read16(0x0800_0010), 0xBEEF);
        assert_eq!(b.read8(0x0800_0010), 0xEF);
        assert_eq!(b.read8(0x0800_0011), 0xBE);

        b.write32(0x0800_0020, 0x1234_5678);
        assert_eq!(b.read32(0x0800_0020), 0x1234_5678);
        assert_eq!(b.read16(0x0800_0022), 0x1234);
        assert_eq!(b.read8(0x0800_0023), 0x12);

        b.write32(0x0BFF_FFFC, 0xDEAD_BEEF);
        assert_eq!(b.read32(0x0BFF_FFFC), 0xDEAD_BEEF);

        assert!(b.io_log.is_empty(), "XT bank accesses must not reach io_log");
        assert_eq!(b.xt_ram.len(), XT_RAM_SIZE);
    }

    #[test]
    fn vsynth_area2_stays_unmodelled_io() {
        let mut b = board(Model::VSynth);
        assert!(b.xt_ram.is_empty());
        b.write32(0x0800_0000, 0x42);
        let stat = b.io_log.get(&0x0800_0000).expect("area-2 write is logged");
        assert_eq!(stat.writes, 1);
        assert_eq!(stat.last_write, 0x42);
        assert_eq!(b.read32(0x0800_0000), 0x42);
        assert_eq!(b.io_log.get(&0x0800_0000).map(|s| s.reads), Some(1));
    }
}

#[cfg(test)]
mod nand_tests {
    use sh4::Bus;

    use super::*;

    /// Latch values: chip enable with CLE, with ALE, and with neither (data).
    const CMD_LATCH: u8 = NAND_CE | NAND_CLE;
    const ADDR_LATCH: u8 = NAND_CE | NAND_ALE;
    const DATA_LATCH: u8 = NAND_CE;

    /// XT board with a 32-block NAND. Page 3 starts with `DE AD BE EF`; the rest is `0xFF`.
    fn xt_board() -> Board {
        let mut raw = vec![0xFF; 32 * 32 * 528];
        raw[3 * 528..3 * 528 + 4].copy_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
        let mut b = Board::new(vec![0xFF; 0x1000], Model::VSynthXt, Some(raw));
        b.log_new_io = false;
        b
    }

    fn command(b: &mut Board, cmd: u8) {
        b.write8(NAND_CTRL, CMD_LATCH);
        b.write8(NAND_DATA, cmd);
    }

    fn address(b: &mut Board, byte: u8) {
        b.write8(NAND_CTRL, ADDR_LATCH);
        b.write8(NAND_DATA, byte);
    }

    #[test]
    fn reset_then_read_id_returns_maker_and_device() {
        let mut b = xt_board();
        command(&mut b, 0xFF);
        command(&mut b, 0x90);
        address(&mut b, 0x00);
        b.write8(NAND_CTRL, DATA_LATCH);
        assert_eq!(b.read8(NAND_DATA), 0xEC);
        assert_eq!(b.read8(NAND_DATA), 0x76);
    }

    #[test]
    fn page_read_returns_known_bytes_and_wide_reads_are_little_endian() {
        let mut b = xt_board();
        command(&mut b, 0x00);
        // Column 0, then row 3 as two bytes (3 address cycles for this array).
        address(&mut b, 0x00);
        address(&mut b, 0x03);
        address(&mut b, 0x00);
        b.write8(NAND_CTRL, DATA_LATCH);
        assert_eq!(b.read32(NAND_DATA), 0xEFBE_ADDE);
        assert_eq!(b.read16(NAND_DATA), 0xFFFF);
    }

    #[test]
    fn wide_write_programs_low_byte_first() {
        let mut b = xt_board();
        command(&mut b, 0x80);
        address(&mut b, 0x00);
        address(&mut b, 0x05);
        address(&mut b, 0x00);
        b.write8(NAND_CTRL, DATA_LATCH);
        b.write32(NAND_DATA, 0x0403_0201);
        command(&mut b, 0x10);

        command(&mut b, 0x00);
        address(&mut b, 0x00);
        address(&mut b, 0x05);
        address(&mut b, 0x00);
        b.write8(NAND_CTRL, DATA_LATCH);
        assert_eq!(b.read32(NAND_DATA), 0x0403_0201);
        assert!(b.nand.as_ref().is_some_and(Nand::dirty));
    }

    #[test]
    fn deselected_chip_ignores_writes_and_reads_ff() {
        let mut b = xt_board();
        // CLE without chip enable: the ID command must not reach the chip.
        b.write8(NAND_CTRL, NAND_CLE);
        b.write8(NAND_DATA, 0x90);
        b.write8(NAND_CTRL, DATA_LATCH);
        assert_eq!(b.read8(NAND_DATA), 0xFF);
        assert_eq!(b.nand_stats.total_commands(), 0);
        assert_eq!(b.nand_stats.writes, 0);
    }

    #[test]
    fn control_latch_reads_back_last_value() {
        let mut b = xt_board();
        b.write8(NAND_CTRL, CMD_LATCH);
        assert_eq!(b.read8(NAND_CTRL), CMD_LATCH);
        assert_eq!(b.nand_latch, CMD_LATCH);
    }

    #[test]
    fn counters_track_commands_and_cycles_without_io_log() {
        let mut b = xt_board();
        command(&mut b, 0xFF);
        command(&mut b, 0x90);
        command(&mut b, 0x90);
        address(&mut b, 0x00);
        b.write8(NAND_CTRL, DATA_LATCH);
        b.read8(NAND_DATA);

        assert_eq!(b.nand_stats.commands.get(&0x90), Some(&2));
        assert_eq!(b.nand_stats.total_commands(), 3);
        assert_eq!(b.nand_stats.last_commands.iter().copied().collect::<Vec<_>>(), [0xFF, 0x90, 0x90]);
        assert_eq!(b.nand_stats.writes, 4);
        assert_eq!(b.nand_stats.reads, 1);
        assert!(b.io_log.is_empty(), "NAND ports must not reach io_log");
    }

    #[test]
    fn latch_history_keeps_last_thirty_two_writes() {
        let mut b = xt_board();
        for i in 0..40u8 {
            b.write8(NAND_CTRL, i);
        }
        let last: Vec<u8> = b.nand_stats.latch_history.iter().copied().collect();
        assert_eq!(last, (8..40).collect::<Vec<u8>>());
    }

    #[test]
    fn chip_enable_is_bit_one_and_bit_three_is_ignored() {
        let mut b = xt_board();
        // Bit 3 alone (write-protect release) does not select the chip.
        b.write8(NAND_CTRL, 0x08 | NAND_CLE);
        b.write8(NAND_DATA, 0x90);
        b.write8(NAND_CTRL, 0x08 | DATA_LATCH);
        assert_eq!(b.read8(NAND_DATA), 0xFF);
        assert_eq!(b.nand_stats.total_commands(), 0);
        // Bit 1 selects it; bit 3 set alongside is harmless.
        b.write8(NAND_CTRL, 0x08 | CMD_LATCH);
        b.write8(NAND_DATA, 0x90);
        b.write8(NAND_CTRL, 0x08 | DATA_LATCH);
        assert_eq!(b.read8(NAND_DATA), 0xEC);
    }

    #[test]
    fn last_commands_keeps_only_sixteen() {
        let mut b = xt_board();
        for i in 0..20u8 {
            command(&mut b, i);
        }
        let last: Vec<u8> = b.nand_stats.last_commands.iter().copied().collect();
        assert_eq!(last, (4..20).collect::<Vec<u8>>());
    }

    #[test]
    fn pdtra_reports_nand_ready_on_bit_14() {
        let mut b = xt_board();
        assert_ne!(b.read16(0xFF80_0030) & (1 << 14), 0);
        b.soc.nand_ready = false;
        assert_eq!(b.read16(0xFF80_0030) & (1 << 14), 0);
    }

    #[test]
    fn v_synth_keeps_nand_ports_as_unmodelled_io() {
        let mut b = Board::new(vec![0xFF; 0x1000], Model::VSynth, Some(vec![0xFF; 32 * 32 * 528]));
        b.log_new_io = false;
        assert!(b.nand.is_none());
        b.write8(NAND_CTRL, DATA_LATCH);
        assert!(b.io_log.contains_key(&NAND_CTRL));
    }
}

#[cfg(test)]
mod dma_irl_tests {
    use sh4::Bus;

    use super::*;

    const DMAOR: u32 = 0xFFA0_0040;
    const SDRAM_SRC: u32 = 0x0C00_1000;
    const SDRAM_DST: u32 = 0x0C00_2000;

    fn board() -> Board {
        let mut b = Board::new(vec![0xFF; 0x1000], Model::VSynth, None);
        b.log_new_io = false;
        b.soc.dmac.enabled = true;
        b
    }

    /// Program channel `ch` through the P4 register file, then arm it last with `chcr`.
    fn program(b: &mut Board, ch: u32, src: u32, dst: u32, count: u32, chcr: u32) {
        let base = 0xFFA0_0000 + 0x10 * ch;
        b.write32(base, src);
        b.write32(base + 4, dst);
        b.write32(base + 8, count);
        b.write32(base + 0xC, chcr | 1);
    }

    /// One machine step's worth of DMA work, as [`crate::Machine::step`] does it.
    fn dma_step(b: &mut Board) {
        b.soc.dmac.advance(1);
        if let Some(job) = b.soc.dmac.take_job() {
            b.run_dma(job);
        }
    }

    fn fill(b: &mut Board, addr: u32, len: u32) {
        for k in 0..len {
            b.write8(addr + k, (k as u8).wrapping_mul(3).wrapping_add(1));
        }
    }

    fn bytes(b: &mut Board, addr: u32, len: u32) -> Vec<u8> {
        (0..len).map(|k| b.read8(addr + k)).collect()
    }

    /// Auto-request, incrementing both sides, with the given TS encoding.
    const INC_AUTO: u32 = (1 << 12) | (1 << 14) | (4 << 8);

    #[test]
    fn irl_encoding_follows_level_table() {
        assert_eq!(irl_intevt(15), 0x200);
        assert_eq!(irl_intevt(13), 0x240);
        assert_eq!(irl_intevt(7), 0x300);
        assert_eq!(irl_intevt(1), 0x3C0);
    }

    #[test]
    fn irl_raises_at_period_and_counts_misses() {
        let mut b = board();
        b.irl_sources.push(IrlSource::new(7, 10));
        b.tick_irl(0, 9);
        assert!(!b.irl_sources[0].pending);
        b.tick_irl(9, 10);
        assert_eq!(b.pending_interrupt(), Some((7, 0x300)));
        b.tick_irl(10, 20); // not acknowledged yet: a missed raise
        let s = b.irl_sources[0];
        assert_eq!((s.raised, s.missed, s.acked, s.pending), (2, 1, 0, true));
    }

    #[test]
    fn irl_ack_clears_pending_and_counts() {
        let mut b = board();
        b.irl_sources.push(IrlSource::new(13, 5));
        b.tick_irl(0, 5);
        let (level, code) = b.pending_interrupt().expect("pending");
        assert_eq!((level, code), (13, 0x240));
        b.acknowledge_interrupt(code);
        assert_eq!(b.pending_interrupt(), None);
        assert_eq!(b.irl_sources[0].acked, 1);
        assert_eq!(b.irq_counts.get(&0x240), Some(&1));
        b.tick_irl(5, 10);
        assert!(b.pending_interrupt().is_some());
    }

    #[test]
    fn irl_competes_with_soc_by_level_and_soc_wins_ties() {
        let mut b = board();
        // SCIF TXI at level 5 (IPRC[7:4] = 5).
        b.soc.write(0xFFE8_0008, 2, 0x80);
        b.soc.write(0xFFD0_000C, 2, 0x0050);
        b.irl_sources.push(IrlSource::new(7, 1));
        b.tick_irl(0, 1);
        assert_eq!(b.pending_interrupt(), Some((7, 0x300)));
        b.irl_sources[0].level = 5;
        assert_eq!(b.pending_interrupt(), Some((5, 0x760)), "equal level: SoC first");
        b.irl_sources[0].level = 3;
        assert_eq!(b.pending_interrupt(), Some((5, 0x760)));
        b.irl_sources[0].level = 0;
        assert_eq!(b.pending_interrupt(), Some((5, 0x760)), "level 0 is never delivered");
    }

    #[test]
    fn dma_auto_copy_increment_for_each_unit_size() {
        for (ts, unit, count) in [(1, 1u32, 16u32), (2, 2, 8), (3, 4, 16), (4, 32, 2), (0, 8, 4)] {
            let mut b = board();
            fill(&mut b, SDRAM_SRC, 64);
            b.write32(DMAOR, 1);
            program(&mut b, 0, SDRAM_SRC, SDRAM_DST, count, (ts << 4) | INC_AUTO);
            dma_step(&mut b);
            let len = unit * count;
            assert_eq!(bytes(&mut b, SDRAM_DST, len), bytes(&mut b, SDRAM_SRC, len), "TS {ts}");
            assert_eq!(b.soc.dmac.channels[0].sar, SDRAM_SRC + len, "TS {ts}");
            assert_eq!(b.soc.dmac.channels[0].dar, SDRAM_DST + len, "TS {ts}");
            assert_eq!(b.soc.dmac.channels[0].tcr, 0);
            assert_eq!(b.soc.dmac.channels[0].chcr & 2, 2, "TE set");
            assert!(b.soc.dmac.take_job().is_none(), "completed transfer does not re-arm");
        }
    }

    #[test]
    fn dma_fixed_source_repeats_first_element() {
        let mut b = board();
        fill(&mut b, SDRAM_SRC, 16);
        b.write32(DMAOR, 1);
        // Source fixed (SM 0), destination incrementing, 4-byte units.
        program(&mut b, 0, SDRAM_SRC, SDRAM_DST, 4, (3 << 4) | (1 << 14) | (4 << 8));
        dma_step(&mut b);
        let first = bytes(&mut b, SDRAM_SRC, 4);
        let out = bytes(&mut b, SDRAM_DST, 16);
        assert_eq!(out, first.repeat(4));
        assert_eq!(b.soc.dmac.channels[0].sar, SDRAM_SRC);
    }

    #[test]
    fn dma_completion_latency_delays_te_and_dmte() {
        let mut b = board();
        b.soc.dmac.latency_cycles = 2;
        b.write32(DMAOR, 1);
        b.soc.write(0xFFD0_000C, 4, 0x0300); // IPRC[11:8] = 3 for the DMAC
        program(&mut b, 1, SDRAM_SRC, SDRAM_DST, 1, (3 << 4) | INC_AUTO | (1 << 2));
        dma_step(&mut b);
        assert_eq!(b.soc.dmac.channels[1].chcr & 2, 0, "TE waits for the latency");
        assert_eq!(b.pending_interrupt(), None);
        dma_step(&mut b);
        assert_eq!(b.pending_interrupt(), None);
        dma_step(&mut b);
        assert_eq!(b.pending_interrupt(), Some((3, 0x660)));
    }

    #[test]
    fn dma_te_clear_by_writing_zero_stops_dmte() {
        let mut b = board();
        b.write32(DMAOR, 1);
        b.soc.write(0xFFD0_000C, 4, 0x0300);
        program(&mut b, 0, SDRAM_SRC, SDRAM_DST, 1, (3 << 4) | INC_AUTO | (1 << 2));
        dma_step(&mut b);
        assert_eq!(b.pending_interrupt(), Some((3, 0x640)));
        let chcr = b.read32(0xFFA0_000C);
        b.write32(0xFFA0_000C, chcr & !2);
        assert_eq!(b.pending_interrupt(), None);
    }

    #[test]
    fn dma_engine_off_by_default_copies_nothing() {
        let mut b = board();
        b.soc.dmac.enabled = false;
        fill(&mut b, SDRAM_SRC, 8);
        b.write32(DMAOR, 1);
        program(&mut b, 0, SDRAM_SRC, SDRAM_DST, 2, (3 << 4) | INC_AUTO | (1 << 2));
        dma_step(&mut b);
        assert_eq!(bytes(&mut b, SDRAM_DST, 8), vec![0; 8]);
        assert_eq!(b.pending_interrupt(), None);
        assert_eq!(b.read32(0xFFA0_0000), SDRAM_SRC);
    }

    #[test]
    fn dma_is_gated_by_dmaor_master_enable() {
        let mut b = board();
        fill(&mut b, SDRAM_SRC, 8);
        program(&mut b, 0, SDRAM_SRC, SDRAM_DST, 2, (3 << 4) | INC_AUTO);
        dma_step(&mut b);
        assert_eq!(bytes(&mut b, SDRAM_DST, 8), vec![0; 8], "DME clear: nothing copied");
        b.write32(DMAOR, 1);
        dma_step(&mut b);
        assert_eq!(bytes(&mut b, SDRAM_DST, 8), bytes(&mut b, SDRAM_SRC, 8));
    }

    #[test]
    fn audio_capture_records_area1_writes_up_to_limit() {
        let mut b = board();
        fill(&mut b, SDRAM_SRC, 32);
        b.audio_capture_limit = 10;
        b.write32(DMAOR, 1);
        // Destination fixed at area 1 (0x0400_0000), 4-byte units, 8 units = 32 bytes written.
        program(&mut b, 0, SDRAM_SRC, 0x0400_0000, 8, (3 << 4) | (4 << 8) | (1 << 12));
        dma_step(&mut b);
        assert_eq!(b.audio_dma_jobs, 1);
        assert_eq!(b.audio_capture.len(), 10);
        let expect = bytes(&mut b, SDRAM_SRC, 4);
        assert_eq!(&b.audio_capture[..4], &expect[..]);
    }

    #[test]
    fn audio_capture_ignores_other_destinations_and_is_off_by_default() {
        let mut b = board();
        fill(&mut b, SDRAM_SRC, 16);
        b.audio_capture_limit = 64;
        b.write32(DMAOR, 1);
        program(&mut b, 0, SDRAM_SRC, SDRAM_DST, 4, (3 << 4) | INC_AUTO);
        dma_step(&mut b);
        assert!(b.audio_capture.is_empty());
        assert_eq!(b.audio_dma_jobs, 0);

        let mut off = board();
        fill(&mut off, SDRAM_SRC, 16);
        off.write32(DMAOR, 1);
        program(&mut off, 0, SDRAM_SRC, 0x0400_0000, 4, (3 << 4) | (4 << 8));
        dma_step(&mut off);
        assert!(off.audio_capture.is_empty());
        assert_eq!(off.audio_dma_jobs, 1, "the job is still counted");
    }
}

#[cfg(test)]
mod dreq_tests {
    use sh4::Bus;

    use super::*;

    const DMAOR: u32 = 0xFFA0_0040;
    const SDRAM_SRC: u32 = 0x0C00_1000;
    const SDRAM_DST: u32 = 0x0C00_2000;
    /// Area-1 window of the DSP inputs (ch1 destination) and outputs (ch0 source).
    const WINDOW_IN: u32 = 0x0400_0000;
    const WINDOW_OUT: u32 = 0x0401_0000;
    /// XT firmware channel word (`0x95045`, DE included): TS 32 bytes, external request, both sides
    /// incrementing, IE set.
    const CHCR_XT: u32 = 0x9_5045;

    fn xt() -> Board {
        let mut b = Board::new(vec![0xFF; 0x1000], Model::VSynthXt, None);
        b.log_new_io = false;
        b.soc.dmac.enabled = true;
        b.write32(DMAOR, 1);
        b
    }

    /// Program channel `ch` through the P4 register file; `chcr` arms it last.
    fn program(b: &mut Board, ch: u32, src: u32, dst: u32, count: u32, chcr: u32) {
        let base = 0xFFA0_0000 + 0x10 * ch;
        b.write32(base, src);
        b.write32(base + 4, dst);
        b.write32(base + 8, count);
        b.write32(base + 0xC, chcr);
    }

    fn frames(b: &mut Board, n: u32) {
        for _ in 0..n {
            let at = b.dsp.next_frame_cycle();
            b.run_audio_frames(at);
        }
    }

    #[test]
    fn xt_external_request_channels_are_paced_and_others_are_not() {
        let mut b = xt();
        assert_eq!(b.paced_mask(), 0b11, "ch0 and ch1 select external request by default");
        program(&mut b, 2, SDRAM_SRC, WINDOW_IN, 1, CHCR_XT);
        assert!(!b.dreq_pending(), "ch2 is not a paced channel");
        let mut v = vsynth();
        program(&mut v, 1, SDRAM_SRC, WINDOW_IN, 1, CHCR_XT);
        assert_eq!(v.paced_mask(), 0, "the V-Synth (no XT) keeps the job model");
        assert!(!v.dreq_pending());
    }

    fn vsynth() -> Board {
        let mut b = Board::new(vec![0xFF; 0x1000], Model::VSynth, None);
        b.log_new_io = false;
        b.soc.dmac.enabled = true;
        b.write32(DMAOR, 1);
        b
    }

    #[test]
    fn input_unit_moves_once_per_frame_and_a_frame_is_taken_whole() {
        let mut b = xt();
        for k in 0..96 {
            b.write8(SDRAM_SRC + k, k as u8);
        }
        program(&mut b, 1, SDRAM_SRC, WINDOW_IN, 3, CHCR_XT);
        assert!(b.dreq_pending());
        frames(&mut b, 1);
        assert_eq!(b.dsp.frames(), 1);
        assert_eq!(b.soc.dmac.channels[1].sar, SDRAM_SRC + 32, "one 32-byte unit per frame");
        assert_eq!(b.soc.dmac.channels[1].tcr, 2);
        assert_eq!(b.dsp.underruns(), 0);
        assert_eq!(b.audio_dma_jobs, 1, "one unit into area 1");

        frames(&mut b, 2);
        let c = b.soc.dmac.channels[1];
        assert_eq!((c.tcr, c.sar), (0, SDRAM_SRC + 96));
        assert_eq!(c.chcr & 2, 2, "TE at the last unit");
        assert_eq!(b.dsp.underruns(), 0);
        assert_eq!(b.soc.dmac.dmte_requests().collect::<Vec<_>>(), [(1, 0x660)]);
        assert!(!b.dreq_pending());

        frames(&mut b, 1);
        assert_eq!(b.dsp.underruns(), 1, "an idle frame is one underrun, not a partial frame");
        assert_eq!(b.dsp.frames(), 4);
    }

    #[test]
    fn output_frames_are_dropped_until_ch0_takes_them_and_then_go_to_sdram() {
        let mut b = xt();
        frames(&mut b, 2);
        assert_eq!(b.dsp.dropped_frames(), 2, "ch0 not armed: every output frame is dropped");
        program(&mut b, 0, WINDOW_OUT, SDRAM_DST, 2, CHCR_XT);
        frames(&mut b, 1);
        let c = b.soc.dmac.channels[0];
        assert_eq!((c.sar, c.dar, c.tcr), (WINDOW_OUT + 32, SDRAM_DST + 32, 1));
        assert_eq!(b.dsp.dropped_frames(), 2, "an armed ch0 takes the frame: no new drop");
        assert_eq!(b.dsp.underruns(), 3, "ch1 never armed: each frame is an input underrun");
    }

    #[test]
    fn quiet_horizon_is_the_first_frame_whose_units_touch_the_loop_or_reach_te() {
        let mut b = xt();
        program(&mut b, 1, SDRAM_SRC, WINDOW_IN, 8, CHCR_XT);
        program(&mut b, 0, WINDOW_OUT, SDRAM_DST, 8, CHCR_XT);
        let far = idle::Footprint::new(&[(0x0C0F_0000, 0x0C0F_0004)], &[]);
        assert_eq!(b.quiet_horizon(&far, u64::MAX), b.dsp.frame_cycle(7), "both channels reach TE at unit 8");
        assert_eq!(b.quiet_horizon(&far, b.dsp.frame_cycle(3)), b.dsp.frame_cycle(3), "the horizon comes first");

        let reads_dst = idle::Footprint::new(&[(SDRAM_DST + 32, SDRAM_DST + 36)], &[]);
        assert_eq!(b.quiet_horizon(&reads_dst, u64::MAX), b.dsp.frame_cycle(1), "ch0 writes a byte the loop reads");
        let stores_dst = idle::Footprint::new(&[], &[(SDRAM_DST + 32, SDRAM_DST + 36)]);
        assert_eq!(b.quiet_horizon(&stores_dst, u64::MAX), b.dsp.frame_cycle(1), "ch0 writes a byte the loop stores");
        let stores_src = idle::Footprint::new(&[], &[(SDRAM_SRC + 32, SDRAM_SRC + 36)]);
        assert_eq!(b.quiet_horizon(&stores_src, u64::MAX), b.dsp.frame_cycle(1), "ch1 reads a byte the loop stores");
        let reads_src = idle::Footprint::new(&[(SDRAM_SRC + 32, SDRAM_SRC + 36)], &[]);
        assert_eq!(b.quiet_horizon(&reads_src, u64::MAX), b.dsp.frame_cycle(7), "a loop read of the ch1 source is quiet");
    }

    #[test]
    fn quiet_horizon_stops_at_the_frame_budget_and_follows_the_registers() {
        let mut b = xt();
        program(&mut b, 1, SDRAM_SRC, WINDOW_IN, 0x10000, CHCR_XT);
        program(&mut b, 0, WINDOW_OUT, SDRAM_DST, 0x10000, CHCR_XT);
        let far = idle::Footprint::new(&[(0x0C0F_0000, 0x0C0F_0004)], &[]);
        assert_eq!(b.quiet_horizon(&far, u64::MAX), b.dsp.frame_cycle(Board::QUIET_FRAME_BUDGET));
        // Quiet frames leave the registers as the frames would: the query does not change the board.
        assert_eq!(b.soc.dmac.channels[0].dar, SDRAM_DST);
        assert_eq!(b.dsp.frames(), 0);
        // After one frame the ch0 unit is at SDRAM_DST + 32, so a loop reading that byte meets it at
        // the next frame.
        frames(&mut b, 1);
        let next = idle::Footprint::new(&[(SDRAM_DST + 32, SDRAM_DST + 36)], &[]);
        assert_eq!(b.quiet_horizon(&next, u64::MAX), b.dsp.frame_cycle(0), "the next unit is the one at SDRAM_DST + 32");
    }

    #[test]
    fn quiet_horizon_accepts_p1_and_p2_dma_addresses() {
        let mut b = xt();
        // Real SH-4 firmware programs DMAC SAR/DAR with P1 (0x8C..) or P2 (0xAC..) addresses.
        let p1_src = SDRAM_SRC | 0x8000_0000;
        let p2_dst = SDRAM_DST | 0xA000_0000;
        program(&mut b, 1, p1_src, WINDOW_IN, 8, CHCR_XT);
        program(&mut b, 0, WINDOW_OUT, p2_dst, 8, CHCR_XT);
        let far = idle::Footprint::new(&[(0x0C0F_0000, 0x0C0F_0004)], &[]);
        assert_eq!(b.quiet_horizon(&far, u64::MAX), b.dsp.frame_cycle(7), "P1/P2 DMA buffers skip through quiet frames");
        let reads_dst = idle::Footprint::new(&[(SDRAM_DST + 64, SDRAM_DST + 68)], &[]);
        assert_eq!(b.quiet_horizon(&reads_dst, u64::MAX), b.dsp.frame_cycle(2), "overlap stops at physical frame 2");
    }

    #[test]
    fn dsp_clock_off_leaves_channels_to_the_job_model() {
        // With the DSP clock off no channel is paced and frames do nothing to the DMA.
        let mut b = xt();
        b.dsp_enabled = false;
        program(&mut b, 1, SDRAM_SRC, WINDOW_IN, 4, CHCR_XT);
        assert_eq!(b.paced_mask(), 0);
        assert!(!b.dreq_pending());
        b.run_audio_frames(1_000_000);
        assert_eq!(b.dsp.frames(), 0);
        assert_eq!(b.soc.dmac.channels[1].tcr, 4);
    }
}

#[cfg(test)]
mod uart_tests {
    use sh4::Bus;

    use super::*;

    const UART: u32 = 0x1100_0000;

    fn xt() -> Board {
        let mut b = Board::new(vec![0xFF; 0x1000], Model::VSynthXt, None);
        b.log_new_io = false;
        b
    }

    /// The firmware's 8N1 divisor-12 setup, then IER and MCR as given.
    fn program(b: &mut Board, ier: u8, mcr: u8) {
        b.write8(UART + 3, 0x80);
        b.write8(UART, 12);
        b.write8(UART + 1, 0);
        b.write8(UART + 3, 0x03);
        b.write8(UART + 1, ier);
        b.write8(UART + 4, mcr);
    }

    #[test]
    fn uart_window_is_routed_on_the_xt_and_kept_out_of_the_io_log() {
        let mut b = xt();
        assert_eq!(b.region(UART), Region::Uart);
        program(&mut b, 0, 0x08);
        assert_eq!(b.uart.divisor(), 12);
        assert_eq!(b.read8(UART + 3), 0x03);
        assert_eq!(b.read8(UART + 5), 0x60, "THRE and TEMT on an idle chip");
        assert!(!b.io_log.contains_key(&UART), "modelled registers are not unmodelled I/O");
        assert!(!b.read_is_stable(UART, 1), "UART reads are side-effecting: never skipped");
    }

    #[test]
    fn v_synth_keeps_the_uart_window_unmodelled() {
        let mut b = Board::new(vec![0xFF; 0x1000], Model::VSynth, None);
        b.log_new_io = false;
        assert_eq!(b.region(UART), Region::Unmodelled);
        b.write8(UART + 3, 0x80);
        assert!(b.io_log.contains_key(&(UART + 3)));
        assert_eq!(b.uart.divisor(), 0);
    }

    #[test]
    fn thre_on_the_irq2_pin_is_level_six_under_irlm_and_clears_on_iir_read() {
        let mut b = xt();
        b.write16(0xFFD0_0000, 0x0080); // ICR.IRLM = 1: independent IRQ0..3
        b.write16(0xFFD0_0010, 0x6060); // IPRD: IRQ0 = 6, IRQ2 = 6
        assert_eq!(b.pending_interrupt(), None, "nothing enabled yet");
        program(&mut b, 0x02, 0x00);
        assert_eq!(b.pending_interrupt(), None, "OUT2 clear: the pin is not routed");
        b.write8(UART + 4, 0x08);
        assert_eq!(b.pending_interrupt(), Some((6, 0x300)));
        b.acknowledge_interrupt(0x300);
        assert_eq!(b.pending_interrupt(), Some((6, 0x300)), "level-sensitive: acknowledge does not clear it");
        assert_eq!(b.read8(UART + 2), 0x02, "the handler reads IIR: THRE");
        assert_eq!(b.pending_interrupt(), None);
        assert_eq!(b.irq_counts.get(&0x300), Some(&1));
    }

    #[test]
    fn uart_interrupt_competes_with_irl_sources_by_priority() {
        let mut b = xt();
        b.write16(0xFFD0_0000, 0x0080);
        b.write16(0xFFD0_0010, 0x6060);
        program(&mut b, 0x02, 0x08);
        // IRQ0 (INTEVT 0x240) at priority 6 as well: at equal priority the IRL source wins.
        let mut s = IrlSource::new(13, 1);
        s.pending = true;
        b.irl_sources.push(s);
        assert_eq!(b.pending_interrupt(), Some((6, 0x240)), "IPRD gives IRQ0 the same priority 6");
        b.irl_sources[0].pending = false;
        assert_eq!(b.pending_interrupt(), Some((6, 0x300)));
    }
}
