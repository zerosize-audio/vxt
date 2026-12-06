//! SH7750 DMA controller (channels 0..=3) register file and transfer bookkeeping.
//!
//! The controller itself does not touch memory: a channel that becomes armed is queued, and the
//! board takes the job with [`Dmac::take_job`], performs the copy through its own bus, and reports
//! back with [`Dmac::finish`]. Completion (TE, and with it the DMTE interrupt) is delayed by
//! [`Dmac::latency_cycles`] machine steps.
//!
//! Registers (P4): `SARn` at `0xFFA0_0000 + 0x10·n`, `DARn` at `+4`, `DMATCRn` at `+8`, `CHCRn` at
//! `+0xC`, `DMAOR` at
//! `0xFFA0_0040`.

use std::collections::VecDeque;

/// Number of DMA channels.
pub const CHANNELS: usize = 4;
/// DMA operation register (DME, NMIF, AE, PR and DDT bits are modelled as plain storage).
pub const DMAOR: u32 = 0xFFA0_0040;
/// DMAOR bits that are stored: DDT (15), PR (9..8), AE (2), NMIF (1), DME (0).
const DMAOR_MASK: u32 = 0x0000_8307;
const DMAOR_DME: u32 = 1;

/// CHCR bit 0: DMA enable.
const CHCR_DE: u32 = 1 << 0;
/// CHCR bit 1: transfer end (cleared by writing 0).
const CHCR_TE: u32 = 1 << 1;
/// CHCR bit 2: interrupt enable.
const CHCR_IE: u32 = 1 << 2;

/// INTEVT codes of the transfer-end interrupts DMTE0..DMTE3.
pub const DMTE_INTEVT: [u32; CHANNELS] = [0x640, 0x660, 0x680, 0x6A0];

/// Whether a P4 address is one of the DMAC registers.
#[must_use]
pub const fn is_reg(addr: u32) -> bool {
    matches!(addr, 0xFFA0_0000..=0xFFA0_003F | DMAOR)
}

/// Register state of one channel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Channel {
    /// Source address (`SARn`).
    pub sar: u32,
    /// Destination address (`DARn`).
    pub dar: u32,
    /// Transfer count in transfer units (`DMATCRn`, 24 bits).
    pub tcr: u32,
    /// Control register (`CHCRn`).
    pub chcr: u32,
}

impl Channel {
    /// Bytes per transfer unit from CHCR.TS (bits 6..4). Reserved encodings use 8 bytes.
    #[must_use]
    pub const fn unit_bytes(self) -> u32 {
        match (self.chcr >> 4) & 7 {
            1 => 1,
            2 => 2,
            3 => 4,
            4 => 32,
            _ => 8,
        }
    }

    /// Source address mode (SM, bits 13..12): 0 fixed, 1 increment, 2 decrement.
    #[must_use]
    pub const fn src_mode(self) -> u8 {
        ((self.chcr >> 12) & 3) as u8
    }

    /// Destination address mode (DM, bits 15..14): 0 fixed, 1 increment, 2 decrement.
    #[must_use]
    pub const fn dst_mode(self) -> u8 {
        ((self.chcr >> 14) & 3) as u8
    }

    /// Armed: DE = 1, TE = 0 and a non-zero count.
    #[must_use]
    pub const fn armed(self) -> bool {
        self.chcr & CHCR_DE != 0 && self.chcr & CHCR_TE == 0 && self.tcr != 0
    }

    /// CHCR.RS (bits 11..8) is 0000: the transfer is requested by the external DREQ line, dual
    /// address mode. The XT firmware uses this encoding (`CHCR = 0x95045`) on ch0 and ch1, where
    /// the gate array raises DREQ once per DSP frame (see `Board::run_audio_frames`).
    #[must_use]
    pub const fn external_request(self) -> bool {
        self.chcr & 0xF00 == 0
    }
}

/// One transfer handed to the board to execute.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DmaJob {
    /// Channel number, 0..=3.
    pub channel: usize,
    /// Source address (`SARn` at start).
    pub src: u32,
    /// Destination address (`DARn` at start).
    pub dst: u32,
    /// Number of transfer units.
    pub count: u32,
    /// Bytes per transfer unit (1, 2, 4, 8 or 32).
    pub unit: u32,
    /// Source address mode (0 fixed, 1 increment, 2 decrement).
    pub src_mode: u8,
    /// Destination address mode (0 fixed, 1 increment, 2 decrement).
    pub dst_mode: u8,
}

impl DmaJob {
    /// Total bytes moved by the job.
    #[must_use]
    pub const fn bytes(&self) -> u32 {
        self.count * self.unit
    }
}

/// Activity counters of one channel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ChannelStats {
    /// Transfers handed to the board.
    pub started: u64,
    /// Transfers whose completion was recorded.
    pub completed: u64,
    /// Bytes moved by completed transfers.
    pub bytes: u64,
    /// Register state when the last transfer started.
    pub last: Channel,
}

/// The DMA controller.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Dmac {
    /// Engine switch. While false the registers are plain storage and no transfer ever starts,
    /// as before the DMAC was modelled; the poc sets it when a DMA-related flag is given.
    pub enabled: bool,
    /// Channel register file.
    pub channels: [Channel; CHANNELS],
    /// DMA operation register (DMAOR).
    pub dmaor: u32,
    /// CPU cycles between the copy and the TE flag (and DMTE) being set. 0 completes in the
    /// same step.
    pub latency_cycles: u64,
    /// Per-channel counters.
    pub stats: [ChannelStats; CHANNELS],
    /// Channels that became armed and wait for the board, oldest first.
    queue: VecDeque<usize>,
    /// Remaining cycles before TE is set, per channel (`None` = nothing scheduled).
    countdown: [Option<u64>; CHANNELS],
}

impl Dmac {
    /// Whether any channel has done something (started or completed a transfer).
    #[must_use]
    pub fn used(&self) -> bool {
        self.stats.iter().any(|s| s.started != 0)
    }

    /// Whether channel `ch` may start: DMAOR.DME set and the channel armed.
    #[must_use]
    fn may_run(&self, ch: usize) -> bool {
        self.dmaor & DMAOR_DME != 0 && self.channels[ch].armed()
    }

    /// Queue `ch` if it is armed and not already waiting.
    fn arm_check(&mut self, ch: usize) {
        if self.enabled && self.may_run(ch) && !self.queue.contains(&ch) {
            self.queue.push_back(ch);
        }
    }

    /// Read a register at `addr` (word-aligned; the caller extracts sub-word lanes).
    ///
    /// # Panics
    ///
    /// Does not panic for any address; addresses outside [`is_reg`] read as 0.
    #[must_use]
    pub fn read(&self, addr: u32) -> u32 {
        if addr == DMAOR {
            return self.dmaor;
        }
        let Some((ch, field)) = decode(addr) else {
            return 0;
        };
        let c = &self.channels[ch];
        match field {
            Field::Sar => c.sar,
            Field::Dar => c.dar,
            Field::Tcr => c.tcr,
            Field::Chcr => c.chcr,
        }
    }

    /// Write a register at `addr` (word-aligned, full 32-bit value). Writes outside [`is_reg`]
    /// are ignored.
    pub fn write(&mut self, addr: u32, v: u32) {
        if addr == DMAOR {
            self.dmaor = v & DMAOR_MASK;
            for ch in 0..CHANNELS {
                self.arm_check(ch);
            }
            return;
        }
        let Some((ch, field)) = decode(addr) else {
            return;
        };
        let c = &mut self.channels[ch];
        match field {
            Field::Sar => c.sar = v,
            Field::Dar => c.dar = v,
            Field::Tcr => {
                c.tcr = v & 0x00FF_FFFF;
                self.arm_check(ch);
            }
            Field::Chcr => {
                // TE is cleared by writing 0 and is otherwise left alone.
                let te = c.chcr & v & CHCR_TE;
                c.chcr = (v & !CHCR_TE) | te;
                self.arm_check(ch);
            }
        }
    }

    /// Take the oldest armed channel as a job, recording its start. Channels that are no longer
    /// armed when reached are dropped.
    pub fn take_job(&mut self) -> Option<DmaJob> {
        self.take_job_except(0)
    }

    /// Like [`Dmac::take_job`], but channels in the `paced` mask (bit `n` = channel `n`) are
    /// skipped: their transfers are moved one unit at a time by the board (see [`Dmac::finish_unit`]).
    pub fn take_job_except(&mut self, paced: u8) -> Option<DmaJob> {
        while let Some(ch) = self.queue.pop_front() {
            if paced & (1 << ch) != 0 || !self.may_run(ch) {
                continue;
            }
            let c = self.channels[ch];
            let job = DmaJob {
                channel: ch,
                src: c.sar,
                dst: c.dar,
                count: c.tcr,
                unit: c.unit_bytes(),
                src_mode: c.src_mode(),
                dst_mode: c.dst_mode(),
            };
            let s = &mut self.stats[ch];
            s.started += 1;
            s.last = c;
            return Some(job);
        }
        None
    }

    /// Record that the board has moved the data of `job`: SAR/DAR advance as hardware does, the
    /// count drops to 0, and TE (with DMTE) follows after `latency_cycles` CPU cycles.
    pub fn finish(&mut self, job: &DmaJob) {
        let total = job.bytes();
        let ch = job.channel;
        let c = &mut self.channels[ch];
        c.sar = advance(c.sar, job.src_mode, total);
        c.dar = advance(c.dar, job.dst_mode, total);
        c.tcr = 0;
        let s = &mut self.stats[ch];
        s.completed += 1;
        s.bytes += u64::from(total);
        if self.latency_cycles == 0 {
            self.channels[ch].chcr |= CHCR_TE;
        } else {
            self.countdown[ch] = Some(self.latency_cycles);
        }
    }

    /// Whether channel `ch` has a unit to move now: the engine is on, DMAOR.DME is set and the
    /// channel is armed. Used by the DREQ-paced transfers.
    #[must_use]
    pub fn paced_ready(&self, ch: usize) -> bool {
        self.enabled && self.may_run(ch)
    }

    /// The single transfer unit a DREQ-paced channel moves next, as a one-unit job.
    #[must_use]
    pub fn unit_job(&self, ch: usize) -> DmaJob {
        let c = self.channels[ch];
        DmaJob {
            channel: ch,
            src: c.sar,
            dst: c.dar,
            count: 1,
            unit: c.unit_bytes(),
            src_mode: c.src_mode(),
            dst_mode: c.dst_mode(),
        }
    }

    /// Record that the board has moved one unit of a paced transfer: SAR/DAR advance by the unit,
    /// DMATCR counts down, and when it reaches 0 TE is set at once (the DMTE interrupt follows
    /// through [`Dmac::dmte_requests`]). `started` counts units and `completed` counts finished
    /// blocks for these channels.
    pub fn finish_unit(&mut self, job: &DmaJob) {
        let ch = job.channel;
        let c = &mut self.channels[ch];
        let before = *c;
        c.sar = advance(c.sar, job.src_mode, job.unit);
        c.dar = advance(c.dar, job.dst_mode, job.unit);
        c.tcr = c.tcr.saturating_sub(1);
        let done = c.tcr == 0;
        if done {
            c.chcr |= CHCR_TE;
        }
        let s = &mut self.stats[ch];
        s.started += 1;
        s.bytes += u64::from(job.unit);
        s.last = before;
        if done {
            s.completed += 1;
        }
    }

    /// Advance the completion countdowns by `cycles` CPU cycles; a channel whose countdown runs
    /// out gets TE set.
    #[inline]
    pub fn advance(&mut self, cycles: u64) {
        for (ch, slot) in self.countdown.iter_mut().enumerate() {
            if let Some(n) = *slot {
                if n <= cycles {
                    *slot = None;
                    self.channels[ch].chcr |= CHCR_TE;
                } else {
                    *slot = Some(n - cycles);
                }
            }
        }
    }

    /// Whether a channel waits in the queue: the next [`Dmac::take_job_except`] takes or drops it.
    #[must_use]
    pub fn has_queued(&self) -> bool {
        !self.queue.is_empty()
    }

    /// Cycles from now until the next pending TE is set, if one is counting down.
    #[must_use]
    pub fn cycles_to_event(&self) -> Option<u64> {
        self.countdown.iter().flatten().copied().min()
    }

    /// Channels whose DMTE interrupt is requested (TE and IE both set), as `(channel, INTEVT)`.
    pub fn dmte_requests(&self) -> impl Iterator<Item = (usize, u32)> + '_ {
        self.channels.iter().enumerate().filter_map(|(ch, c)| {
            (c.chcr & (CHCR_TE | CHCR_IE) == (CHCR_TE | CHCR_IE)).then_some((ch, DMTE_INTEVT[ch]))
        })
    }
}

#[derive(Clone, Copy)]
enum Field {
    Sar,
    Dar,
    Tcr,
    Chcr,
}

/// Channel and field of a DMAC register address.
fn decode(addr: u32) -> Option<(usize, Field)> {
    if !(0xFFA0_0000..0xFFA0_0040).contains(&addr) {
        return None;
    }
    let off = addr - 0xFFA0_0000;
    let ch = (off / 0x10) as usize;
    let field = match off % 0x10 {
        0x0 => Field::Sar,
        0x4 => Field::Dar,
        0x8 => Field::Tcr,
        0xC => Field::Chcr,
        _ => return None,
    };
    Some((ch, field))
}

/// Address after `total` bytes in mode `mode` (0 fixed, 1 increment, 2 decrement).
const fn advance(addr: u32, mode: u8, total: u32) -> u32 {
    match mode {
        1 => addr.wrapping_add(total),
        2 => addr.wrapping_sub(total),
        _ => addr,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAR0: u32 = 0xFFA0_0000;
    const DAR0: u32 = 0xFFA0_0004;
    const TCR0: u32 = 0xFFA0_0008;
    const CHCR0: u32 = 0xFFA0_000C;
    const SAR1: u32 = 0xFFA0_0010;
    const CHCR1: u32 = 0xFFA0_001C;

    /// Auto-request, 32-bit longword units (TS = 3), increment both sides.
    const CHCR_LONG_INC: u32 = (3 << 4) | (1 << 12) | (1 << 14);

    fn armed_dmac(chcr: u32, count: u32) -> Dmac {
        let mut d = Dmac { enabled: true, ..Dmac::default() };
        d.write(DMAOR, 1);
        d.write(SAR0, 0x1000);
        d.write(DAR0, 0x2000);
        d.write(TCR0, count);
        d.write(CHCR0, chcr | CHCR_DE);
        d
    }

    #[test]
    fn registers_are_stored_with_24_bit_count_and_dmaor_mask() {
        let mut d = Dmac::default();
        d.write(TCR0, 0xFF12_3456);
        assert_eq!(d.read(TCR0), 0x12_3456);
        d.write(DMAOR, 0xFFFF_FFFF);
        assert_eq!(d.read(DMAOR), DMAOR_MASK);
        d.write(SAR1, 0xDEAD_BEEF);
        assert_eq!(d.read(SAR1), 0xDEAD_BEEF);
        assert_eq!(d.read(0xFFA0_0024), 0, "addresses outside the channel fields read as 0");
    }

    #[test]
    fn arming_needs_dme_de_and_count() {
        let mut d = Dmac { enabled: true, ..Dmac::default() };
        d.write(SAR0, 0x1000);
        d.write(DAR0, 0x2000);
        d.write(TCR0, 4);
        d.write(CHCR0, CHCR_LONG_INC | CHCR_DE);
        assert!(d.take_job().is_none(), "DMAOR.DME is clear, nothing queued");
        d.write(DMAOR, 1);
        let job = d.take_job().expect("DME set arms the waiting channel");
        assert_eq!(job.count, 4);
        assert_eq!(job.unit, 4);
        assert_eq!(d.stats[0].started, 1);

        let mut d = Dmac { enabled: true, ..Dmac::default() };
        d.write(DMAOR, 1);
        d.write(TCR0, 4);
        d.write(CHCR0, CHCR_LONG_INC); // DE clear
        assert!(d.take_job().is_none());
        d.write(TCR0, 0);
        d.write(CHCR0, CHCR_LONG_INC | CHCR_DE); // count zero
        assert!(d.take_job().is_none());
    }

    #[test]
    fn disabled_engine_keeps_registers_as_storage() {
        let mut d = Dmac::default();
        assert!(!d.enabled);
        d.write(DMAOR, 1);
        d.write(SAR0, 0x1000);
        d.write(TCR0, 4);
        d.write(CHCR0, CHCR_LONG_INC | CHCR_DE | CHCR_IE);
        assert!(d.take_job().is_none());
        assert_eq!(d.read(CHCR0), CHCR_LONG_INC | CHCR_DE | CHCR_IE);
        assert!(!d.used());
        assert_eq!(d.dmte_requests().count(), 0);
    }

    #[test]
    fn dme_gates_a_queued_channel_until_it_is_taken() {
        let mut d = armed_dmac(CHCR_LONG_INC, 4);
        d.write(DMAOR, 0);
        assert!(d.take_job().is_none());
        assert_eq!(d.stats[0].started, 0);
    }

    #[test]
    fn unit_sizes_follow_ts_encoding() {
        for (ts, unit) in [(0, 8), (1, 1), (2, 2), (3, 4), (4, 32)] {
            let c = Channel { chcr: ts << 4, ..Channel::default() };
            assert_eq!(c.unit_bytes(), unit, "TS {ts}");
        }
    }

    #[test]
    fn job_carries_addresses_modes_and_unit() {
        let mut d = armed_dmac((4 << 4) | (2 << 12), 32);
        let job = d.take_job().expect("armed");
        assert_eq!(job, DmaJob { channel: 0, src: 0x1000, dst: 0x2000, count: 32, unit: 32, src_mode: 2, dst_mode: 0 });
        assert_eq!(job.bytes(), 1024);
    }

    #[test]
    fn finish_advances_addresses_and_zeroes_count() {
        let mut d = armed_dmac(CHCR_LONG_INC, 8);
        let job = d.take_job().expect("armed");
        d.finish(&job);
        assert_eq!(d.read(SAR0), 0x1000 + 32);
        assert_eq!(d.read(DAR0), 0x2000 + 32);
        assert_eq!(d.read(TCR0), 0);
        assert_eq!(d.read(CHCR0) & CHCR_TE, CHCR_TE);
        assert_eq!(d.stats[0].completed, 1);
        assert_eq!(d.stats[0].bytes, 32);
        assert!(d.take_job().is_none(), "TE stops re-arming");
    }

    #[test]
    fn fixed_and_decrement_modes_move_addresses_correctly() {
        // Source fixed, destination decrementing, 1-byte units.
        let mut d = armed_dmac((1 << 4) | (2 << 14), 16);
        let job = d.take_job().expect("armed");
        d.finish(&job);
        assert_eq!(d.read(SAR0), 0x1000);
        assert_eq!(d.read(DAR0), 0x2000 - 16);
    }

    #[test]
    fn completion_latency_delays_te_by_steps() {
        let mut d = armed_dmac(CHCR_LONG_INC | CHCR_IE, 1);
        d.latency_cycles = 3;
        let job = d.take_job().expect("armed");
        d.finish(&job);
        assert_eq!(d.read(CHCR0) & CHCR_TE, 0);
        assert_eq!(d.dmte_requests().count(), 0);
        d.advance(1);
        d.advance(1);
        assert_eq!(d.read(CHCR0) & CHCR_TE, 0);
        d.advance(1);
        assert_eq!(d.read(CHCR0) & CHCR_TE, CHCR_TE);
        assert_eq!(d.dmte_requests().collect::<Vec<_>>(), [(0, 0x640)]);
    }

    #[test]
    fn dmte_needs_ie_and_maps_channel_to_intevt() {
        let mut d = armed_dmac(CHCR_LONG_INC, 1); // IE clear
        let job = d.take_job().expect("armed");
        d.finish(&job);
        assert_eq!(d.dmte_requests().count(), 0);

        d.write(DMAOR, 1);
        d.write(SAR1, 0x4000);
        d.write(SAR1 + 4, 0x3000); // DAR1
        d.write(SAR1 + 8, 1); // DMATCR1
        d.write(CHCR1, CHCR_LONG_INC | CHCR_IE | CHCR_DE);
        let job = d.take_job().expect("channel 1 armed");
        assert_eq!(job.channel, 1);
        d.finish(&job);
        assert_eq!(d.dmte_requests().collect::<Vec<_>>(), [(1, 0x660)]);
    }

    #[test]
    fn clearing_te_with_zero_stops_the_request() {
        let mut d = armed_dmac(CHCR_LONG_INC | CHCR_IE, 1);
        let job = d.take_job().expect("armed");
        d.finish(&job);
        assert_eq!(d.dmte_requests().count(), 1);
        // Writing a 1 to TE leaves it set; writing 0 clears it.
        let chcr = d.read(CHCR0);
        d.write(CHCR0, chcr | CHCR_TE);
        assert_eq!(d.dmte_requests().count(), 1);
        d.write(CHCR0, chcr & !CHCR_TE);
        assert_eq!(d.dmte_requests().count(), 0);
    }

    #[test]
    fn rearming_after_te_clear_runs_a_new_transfer() {
        let mut d = armed_dmac(CHCR_LONG_INC | CHCR_IE, 1);
        let job = d.take_job().expect("armed");
        d.finish(&job);
        d.write(CHCR0, CHCR_LONG_INC | CHCR_IE | CHCR_DE);
        d.write(TCR0, 2);
        let job = d.take_job().expect("re-armed");
        assert_eq!(job.count, 2);
        assert_eq!(d.stats[0].started, 2);
        assert_eq!(job.src, 0x1000 + 4);
    }

    #[test]
    fn paced_channels_are_skipped_by_job_selection() {
        let mut d = armed_dmac(CHCR_LONG_INC, 4); // ch0 armed
        d.write(SAR1, 0x4000);
        d.write(SAR1 + 4, 0x3000);
        d.write(SAR1 + 8, 4);
        d.write(CHCR1, CHCR_LONG_INC | CHCR_DE);
        assert!(d.take_job_except(0b01).is_some_and(|j| j.channel == 1), "ch0 masked, ch1 taken");
        assert!(d.take_job_except(0b01).is_none(), "ch0 masked and ch1 already taken");
        let mut d = armed_dmac(CHCR_LONG_INC, 4);
        assert!(d.take_job_except(0b01).is_none(), "a paced channel never gets a job");
        assert_eq!(d.stats[0].started, 0);
    }

    #[test]
    fn paced_units_count_down_and_end_with_te() {
        let chcr = 0x9_5045; // XT ch1 value: TS 32 bytes, RS external, both sides increment, IE
        let mut d = Dmac { enabled: true, ..Dmac::default() };
        d.write(DMAOR, 1);
        d.write(SAR1, 0x1000);
        d.write(SAR1 + 4, 0x2000);
        d.write(SAR1 + 8, 2);
        d.write(CHCR1, chcr);
        assert!(d.paced_ready(1));
        assert!(d.take_job_except(0b10).is_none());
        for step in 0..2 {
            let job = d.unit_job(1);
            assert_eq!((job.count, job.unit, job.src, job.dst), (1, 32, 0x1000 + 32 * step, 0x2000 + 32 * step));
            d.finish_unit(&job);
        }
        assert_eq!(d.read(SAR1), 0x1040);
        assert_eq!(d.read(SAR1 + 4), 0x2040);
        assert_eq!(d.read(SAR1 + 8), 0);
        assert_eq!(d.read(CHCR1) & CHCR_TE, CHCR_TE, "TE at the last unit");
        assert_eq!(d.dmte_requests().collect::<Vec<_>>(), [(1, 0x660)]);
        assert_eq!((d.stats[1].started, d.stats[1].completed, d.stats[1].bytes), (2, 1, 64));
        assert!(!d.paced_ready(1));
    }
}
