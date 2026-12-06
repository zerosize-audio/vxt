//! SH7750 on-chip peripherals reached through P4 (0xFF80_0000 and up).
//!
//! Modelled: BSC (incl. a free-running refresh counter, which boot code polls), CPG/WDT, INTC
//! priorities, WDT in interval-timer mode (ITI), TMU0–2 with underflow interrupts, SCI (channel 1)
//! and SCIF (channel 2) with
//! instant transmit to byte sinks, receive queues, and TXI/RXI interrupt requests, the DMAC
//! register file, and port A pin direction (PCTRA) with input levels and output latch (PDTRA).
//! Everything else is a plain register store so reads return what was written;
//! unknown registers are reported through `unknown`.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::hash::{BuildHasherDefault, Hasher};

use crate::dmac::{self, Dmac};

/// Hasher for register addresses. Addresses are word-aligned, so the low bits of the raw value
/// carry little information; the product is mixed and its high half folded into the low bits.
#[derive(Default)]
struct AddrHasher(u64);

impl Hasher for AddrHasher {
    fn finish(&self) -> u64 {
        self.0 ^ (self.0 >> 32)
    }

    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0.rotate_left(8) ^ u64::from(b)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        }
    }

    fn write_u32(&mut self, i: u32) {
        self.0 = u64::from(i).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
}

/// Plain register store keyed by address (only get/insert are used, never iteration).
type AddrMap = HashMap<u32, u32, BuildHasherDefault<AddrHasher>>;

/// Peripheral clock divider relative to CPU steps (Iφ : Pφ). Refined later from FRQCR.
const STEPS_PER_PCLK: u64 = 4;

// Serial registers (SCI = channel 1 at 0xFFE0_0000, SCIF = channel 2 at 0xFFE8_0000).
const SCSCR1: u32 = 0xFFE0_0008;
const SCTDR1: u32 = 0xFFE0_000C;
const SCSSR1: u32 = 0xFFE0_0010;
const SCRDR1: u32 = 0xFFE0_0014;
const SCSMR1: u32 = 0xFFE0_0000;
const SCBRR1: u32 = 0xFFE0_0004;
const SCSMR2: u32 = 0xFFE8_0000;
const SCBRR2: u32 = 0xFFE8_0004;
const SCSCR2: u32 = 0xFFE8_0008;
const SCFTDR2: u32 = 0xFFE8_000C;
const SCFSR2: u32 = 0xFFE8_0010;
const SCFRDR2: u32 = 0xFFE8_0014;
const SCFCR2: u32 = 0xFFE8_0018;
const SCFDR2: u32 = 0xFFE8_001C;

/// Port A control register (32-bit): bit 2n = `PBnIO` (1 = output), bit 2n+1 = `PBnPUP`.
const PCTRA: u32 = 0xFF80_002C;
/// Port A data register (16-bit). Writes set the output latch; reads return the latch for output
/// pins and the external input level for input pins.
const PDTRA: u32 = 0xFF80_0030;
/// Port A bit 14 is the NAND ready/busy input on the V-Synth XT (high = ready).
const PORTA_NAND_READY: u16 = 1 << 14;
/// Port A bit 8 is the DSP ready input (high = ready); the firmware waits for it after DSP init.
const PORTA_DSP_READY: u16 = 1 << 8;

// Interrupt priority registers.
const IPRA: u32 = 0xFFD0_0004;
const IPRB: u32 = 0xFFD0_0008;
const IPRC: u32 = 0xFFD0_000C;

/// Serial control: transmit-interrupt enable (bit 7) and receive-interrupt enable (bit 6).
const SCR_TIE: u32 = 0x80;
const SCR_RIE: u32 = 0x40;
/// SCI status: TDRE (bit 7) and TEND (bit 2) are set while the transmit shifter is idle; RDRF
/// (bit 6) follows the receive queue.
const SCI_SSR_TX_IDLE: u32 = 0x84;
const SCI_SSR_RDRF: u32 = 0x40;
const SCI_SSR_DERIVED: u32 = 0xC4;
/// SCIF status: TDFE (bit 5) is set while the transmit FIFO is at or below its trigger level and
/// TEND (bit 6) while it is empty and the shifter idle; RDF (bit 1) and DR (bit 0) follow the queue.
const SCIF_FSR_TDFE: u32 = 0x20;
const SCIF_FSR_TEND: u32 = 0x40;
const SCIF_FSR_RX: u32 = 0x03;
const SCIF_FSR_DERIVED: u32 = 0x63;
/// SCIF transmit FIFO depth in bytes.
const SCIF_TX_FIFO: usize = 16;
/// SCIF receive FIFO depth reported in SCFDR2.
const SCIF_RX_FIFO: usize = 16;

/// Watchdog timer: WTCNT (8-bit counter, key 0x5A) and WTCSR (control, key 0xA5).
const WTCNT: u32 = 0xFFC0_0008;
const WTCSR: u32 = 0xFFC0_000C;
const WTCSR_TME: u8 = 0x80;
const WTCSR_WT_IT: u8 = 0x40;
const WTCSR_WOVF: u8 = 0x10;
const WTCSR_IOVF: u8 = 0x08;
const WTCSR_CKS: u8 = 0x07;
/// Interval-timer interrupt (ITI) INTEVT code.
const INTEVT_ITI: u32 = 0x560;

/// One timer channel.
#[derive(Clone, Copy, Debug, Default, serde::Serialize, serde::Deserialize)]
struct Timer {
    tcor: u32,
    tcnt: u32,
    tcr: u16,
    /// Peripheral clocks accumulated towards the next count.
    frac: u64,
}

impl Timer {
    /// Prescaler (in Pφ clocks per count) from TCR.TPSC.
    /// Log2 of the prescaler (4, 16, 64, 256 or 1024 Pφ clocks per count).
    const fn divider_shift(self) -> u32 {
        match self.tcr & 7 {
            1 => 4,
            2 => 6,
            3 => 8,
            4 => 10,
            _ => 2, // 0, and external / RTC clocks: approximate as 4
        }
    }
}

/// SH7750 on-chip peripheral block.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct Sh7750 {
    /// Written in key order so that equal states give equal snapshot bytes.
    #[serde(serialize_with = "crate::board::sorted_map")]
    regs: AddrMap,
    /// Cached SCSCR1 (SCI control), see [`Sh7750::store`].
    scscr1: u32,
    /// Cached SCSCR2 (SCIF control), see [`Sh7750::store`].
    scscr2: u32,
    timers: [Timer; 3],
    tstr: u8,
    pclk_frac: u64,
    rfcr: u16,
    /// Bytes written to the SCIF (channel 2) transmit FIFO.
    #[serde(with = "serde_bytes")]
    pub scif_out: Vec<u8>,
    /// Bytes written to the SCI (channel 1) transmit data register.
    #[serde(with = "serde_bytes")]
    pub sci_out: Vec<u8>,
    /// Received bytes waiting for SCI (channel 1) reads.
    sci_rx: VecDeque<u8>,
    /// Received bytes waiting for SCIF (channel 2) reads.
    scif_rx: VecDeque<u8>,
    /// Peripheral clocks left in the SCI character being shifted out (0 = shifter idle: TDRE and
    /// TEND read 1). Set when a byte is written to SCTDR1 and counted down by [`Sh7750::tick`].
    sci_tx_pclks: u64,
    /// SCIF transmit FIFO: bytes written and not yet shifted out. The head is shifting while
    /// `scif_tx_pclks > 0`; the FIFO is non-empty exactly when that count is positive.
    scif_tx_fifo: VecDeque<u8>,
    /// Peripheral clocks left in the SCIF character at the head of `scif_tx_fifo`.
    scif_tx_pclks: u64,
    /// Count of accesses to registers this model does not know, keyed by address.
    pub unknown: BTreeMap<u32, u64>,
    /// External levels seen on port A pins configured as inputs (PCTRA.PBnIO = 0). Bit 14 is
    /// not read from here; see [`Sh7750::nand_ready`].
    pub porta_inputs: u16,
    /// Level of port A bit 14 as an input (NAND ready, high = ready). It overrides bit 14 of
    /// `porta_inputs` whenever PDTRA is read.
    pub nand_ready: bool,
    /// WDT counter (WTCNT).
    wdt_cnt: u8,
    /// WDT control/status (WTCSR).
    wdt_csr: u8,
    /// Peripheral clocks accumulated towards the next WDT count.
    wdt_frac: u64,
    /// DMA controller (channels 0..=3). The board performs the copies, see [`Sh7750::dmac`].
    pub dmac: Dmac,
}

impl Default for Sh7750 {
    fn default() -> Self {
        Self::new()
    }
}

/// Registers with a dedicated model or known to be plain storage.
fn known(addr: u32) -> bool {
    matches!(addr & 0xFFFF_0000,
        0xFF80_0000 // BSC
        | 0xFF90_0000 | 0xFF94_0000 // SDRAM mode registers (address-encoded writes)
        | 0xFFA0_0000 // DMAC
        | 0xFFC0_0000 // CPG
        | 0xFFC8_0000 // RTC
        | 0xFFD0_0000 // INTC
        | 0xFFD8_0000 // TMU
        | 0xFFE0_0000 // SCI
        | 0xFFE8_0000 // SCIF
        | 0xFF20_0000 // UBC
        | 0xFFF0_0000 // H-UDI
    ) || (0xFE08_0000..0xFE08_0100).contains(&addr) // INTC block 2 (SH7750R), plain storage
        || (0xFE10_0000..0xFE10_0100).contains(&addr) // second block, plain storage
}

impl Sh7750 {
    /// Power-on state.
    #[must_use]
    pub fn new() -> Self {
        Self {
            regs: AddrMap::default(),
            scscr1: 0,
            scscr2: 0,
            timers: [Timer { tcor: u32::MAX, tcnt: u32::MAX, ..Timer::default() }; 3],
            tstr: 0,
            pclk_frac: 0,
            rfcr: 0,
            scif_out: Vec::new(),
            sci_out: Vec::new(),
            sci_rx: VecDeque::new(),
            scif_rx: VecDeque::new(),
            sci_tx_pclks: 0,
            scif_tx_fifo: VecDeque::new(),
            scif_tx_pclks: 0,
            unknown: BTreeMap::new(),
            // Port A pins power up as inputs; bit 14 (NAND) and bit 8 (DSP) read ready (high).
            porta_inputs: PORTA_NAND_READY | PORTA_DSP_READY,
            nand_ready: true,
            wdt_cnt: 0,
            wdt_csr: 0,
            wdt_frac: 0,
            dmac: Dmac::default(),
        }
    }

    /// Stored (plain) value of a word-aligned register.
    #[inline]
    fn stored(&self, addr: u32) -> u32 {
        match addr {
            SCSCR1 => self.scscr1,
            SCSCR2 => self.scscr2,
            _ => self.regs.get(&addr).copied().unwrap_or(0),
        }
    }

    /// Store the plain value of a word-aligned register. SCSCR1/SCSCR2 live in fields because
    /// `pending` reads them on every interrupt check.
    fn store(&mut self, addr: u32, v: u32) {
        match addr {
            SCSCR1 => self.scscr1 = v,
            SCSCR2 => self.scscr2 = v,
            _ => {
                self.regs.insert(addr, v);
            }
        }
    }

    /// Port A pins configured as outputs: bit n is set when PCTRA.PBnIO (bit 2n) is 1.
    fn porta_output_mask(&self) -> u16 {
        let pctra = self.stored(PCTRA);
        (0..16).filter(|n| pctra & (1 << (2 * n)) != 0).fold(0, |m, n| m | (1 << n))
    }

    /// Value a PDTRA read returns: the output latch on output pins, the input level elsewhere.
    fn porta_levels(&self) -> u16 {
        let out = self.porta_output_mask();
        let latch = self.stored(PDTRA) as u16;
        let mut inputs = self.porta_inputs;
        if self.nand_ready {
            inputs |= PORTA_NAND_READY;
        } else {
            inputs &= !PORTA_NAND_READY;
        }
        (latch & out) | (inputs & !out)
    }

    /// Set the external level of an input pin (`bit` 0..=15). Bit 14 also sets `nand_ready`.
    ///
    /// # Panics
    ///
    /// Panics if `bit` is 16 or more.
    pub fn set_porta_input(&mut self, bit: u8, level: bool) {
        assert!(bit < 16, "port A bit {bit} out of range");
        let mask = 1u16 << bit;
        if level {
            self.porta_inputs |= mask;
        } else {
            self.porta_inputs &= !mask;
        }
        if mask == PORTA_NAND_READY {
            self.nand_ready = level;
        }
    }

    /// Queue bytes received on a serial channel (`1` = SCI, `2` = SCIF). Other channel numbers
    /// are ignored.
    pub fn serial_rx_push(&mut self, channel: u8, bytes: &[u8]) {
        match channel {
            1 => self.sci_rx.extend(bytes.iter().copied()),
            2 => self.scif_rx.extend(bytes.iter().copied()),
            _ => {}
        }
    }

    /// Read a register (`size` = 1, 2 or 4 bytes).
    pub fn read(&mut self, addr: u32, size: u8) -> u32 {
        if !known(addr) {
            *self.unknown.entry(addr).or_default() += 1;
        }
        match addr {
            0xFF80_0028 => {
                // RFCR: refresh count register — advance on every read so wait loops finish.
                self.rfcr = self.rfcr.wrapping_add(1) & 0x3FF;
                u32::from(self.rfcr)
            }
            WTCNT => u32::from(self.wdt_cnt),
            WTCSR => u32::from(self.wdt_csr),
            0xFFD8_0004 => u32::from(self.tstr),
            0xFFD8_0008 | 0xFFD8_0014 | 0xFFD8_0020 => self.timers[Self::tmu_ch(addr)].tcor,
            0xFFD8_000C | 0xFFD8_0018 | 0xFFD8_0024 => self.timers[Self::tmu_ch(addr)].tcnt,
            0xFFD8_0010 | 0xFFD8_001C | 0xFFD8_0028 => u32::from(self.timers[Self::tmu_ch(addr)].tcr),
            // PDTRA, including its byte lanes (0xFF80_0031..=0x33).
            _ if addr & !3 == PDTRA => {
                let word = u32::from(self.porta_levels());
                match size {
                    4 => word,
                    2 => (word >> ((addr & 2) * 8)) & 0xFFFF,
                    _ => (word >> ((addr & 3) * 8)) & 0xFF,
                }
            }
            SCSSR1 => {
                let idle = if self.sci_tx_pclks == 0 { SCI_SSR_TX_IDLE } else { 0 };
                let rdrf = if self.sci_rx.is_empty() { 0 } else { SCI_SSR_RDRF };
                (self.stored(addr) & !SCI_SSR_DERIVED) | idle | rdrf
            }
            SCRDR1 => self.sci_rx.pop_front().map_or(0, u32::from),
            SCFSR2 => {
                let rx = if self.scif_rx.is_empty() { 0 } else { SCIF_FSR_RX };
                (self.stored(addr) & !SCIF_FSR_DERIVED) | self.scif_tx_flags() | rx
            }
            SCFRDR2 => self.scif_rx.pop_front().map_or(0, u32::from),
            // TX count in bits 12..8, RX count in bits 4..0.
            SCFDR2 => ((self.scif_tx_fifo.len() as u32) << 8) | self.scif_rx.len().min(SCIF_RX_FIFO) as u32,
            _ if dmac::is_reg(addr) => {
                let word = self.dmac.read(addr & !3);
                match size {
                    4 => word,
                    2 => (word >> ((addr & 2) * 8)) & 0xFFFF,
                    _ => (word >> ((addr & 3) * 8)) & 0xFF,
                }
            }
            _ => {
                let word = self.stored(addr & !3);
                match size {
                    4 => word,
                    2 => (word >> ((addr & 2) * 8)) & 0xFFFF,
                    _ => (word >> ((addr & 3) * 8)) & 0xFF,
                }
            }
        }
    }

    /// Write a register.
    pub fn write(&mut self, addr: u32, size: u8, v: u32) {
        if !known(addr) {
            *self.unknown.entry(addr).or_default() += 1;
        }
        match addr {
            // WTCNT: keyed write (0x5A in bits 15..8), count in the low byte.
            WTCNT => {
                let w = v & 0xFFFF;
                if w >> 8 == 0x5A {
                    self.wdt_cnt = w as u8;
                }
            }
            // WTCSR: keyed write (0xA5 in bits 15..8). WOVF/IOVF are flags: a written 1 keeps the
            // current value, a written 0 clears it.
            WTCSR => {
                let w = v & 0xFFFF;
                if w >> 8 == 0xA5 {
                    let new = w as u8;
                    let flags = self.wdt_csr & new & (WTCSR_WOVF | WTCSR_IOVF);
                    self.wdt_csr = (new & !(WTCSR_WOVF | WTCSR_IOVF)) | flags;
                }
            }
            0xFFD8_0004 => self.tstr = v as u8,
            0xFFD8_0008 | 0xFFD8_0014 | 0xFFD8_0020 => self.timers[Self::tmu_ch(addr)].tcor = v,
            0xFFD8_000C | 0xFFD8_0018 | 0xFFD8_0024 => self.timers[Self::tmu_ch(addr)].tcnt = v,
            0xFFD8_0010 | 0xFFD8_001C | 0xFFD8_0028 => {
                let t = &mut self.timers[Self::tmu_ch(addr)];
                // UNF (bit 8) can only be cleared by writing 0.
                t.tcr = (v as u16 & !0x100) | (t.tcr & v as u16 & 0x100);
            }
            SCTDR1 => self.sci_write_tdr(v as u8),
            SCFTDR2 => self.scif_write_tdr(v as u8),
            // Status registers: stored, flag bits are re-derived on read.
            SCSSR1 | SCFSR2 => self.store(addr, v),
            // Read-only receive and FIFO-count registers.
            SCRDR1 | SCFRDR2 | SCFDR2 => {}
            _ if dmac::is_reg(addr) => {
                let key = addr & !3;
                let old = self.dmac.read(key);
                let new = match size {
                    4 => v,
                    2 => {
                        let sh = (addr & 2) * 8;
                        (old & !(0xFFFF << sh)) | ((v & 0xFFFF) << sh)
                    }
                    _ => {
                        let sh = (addr & 3) * 8;
                        (old & !(0xFF << sh)) | ((v & 0xFF) << sh)
                    }
                };
                self.dmac.write(key, new);
            }
            _ => {
                let key = addr & !3;
                let old = self.stored(key);
                let new = match size {
                    4 => v,
                    2 => {
                        let sh = (addr & 2) * 8;
                        (old & !(0xFFFF << sh)) | ((v & 0xFFFF) << sh)
                    }
                    _ => {
                        let sh = (addr & 3) * 8;
                        (old & !(0xFF << sh)) | ((v & 0xFF) << sh)
                    }
                };
                self.store(key, new);
            }
        }
    }

    /// Peripheral clocks for one character of an asynchronous frame at the rate given by the
    /// mode register `smr` and bit-rate register `brr`: `64 * 4^CKS * (BRR + 1)` clocks per bit,
    /// times start bit, data bits (7 or 8), optional parity and 1 or 2 stop bits.
    fn serial_char_pclks(smr: u32, brr: u32) -> u64 {
        let bit = 64 * (1u64 << (2 * (smr & 3))) * (u64::from(brr) + 1);
        let data = if smr & 0x40 != 0 { 7 } else { 8 };
        let parity = u64::from(smr & 0x20 != 0);
        let stop = if smr & 0x08 != 0 { 2 } else { 1 };
        bit * (1 + data + parity + stop)
    }

    /// Peripheral clocks for one SCI (channel 1) character at the current SCSMR1/SCBRR1.
    fn sci_char_pclks(&self) -> u64 {
        Self::serial_char_pclks(self.stored(SCSMR1), self.stored(SCBRR1))
    }

    /// Peripheral clocks for one SCIF (channel 2) character at the current SCSMR2/SCBRR2.
    fn scif_char_pclks(&self) -> u64 {
        Self::serial_char_pclks(self.stored(SCSMR2), self.stored(SCBRR2))
    }

    /// A write to SCTDR1 queues one character: the byte is logged now (the panel and the host
    /// read `sci_out` at their write time), TDRE and TEND clear, and both set again after one
    /// character time. Data written while the shifter is busy is logged but not timed; the
    /// firmware checks TDRE first, as the manual requires.
    fn sci_write_tdr(&mut self, byte: u8) {
        self.sci_out.push(byte);
        if self.sci_tx_pclks == 0 {
            self.sci_tx_pclks = self.sci_char_pclks();
        }
    }

    /// A write to SCFTDR2 appends to the transmit FIFO and starts the shifter when the FIFO was
    /// empty. The byte is logged at once like the SCI path. Bytes beyond the 16-byte depth are
    /// logged but not timed: a well-behaved driver waits for TDFE.
    fn scif_write_tdr(&mut self, byte: u8) {
        self.scif_out.push(byte);
        if self.scif_tx_fifo.len() < SCIF_TX_FIFO {
            if self.scif_tx_fifo.is_empty() {
                self.scif_tx_pclks = self.scif_char_pclks();
            }
            self.scif_tx_fifo.push_back(byte);
        }
    }

    /// SCFSR2 TDFE and TEND for the current transmit FIFO occupancy.
    fn scif_tx_flags(&self) -> u32 {
        // SCFCR2 TTRG [5:4]: TDFE when the FIFO holds no more than 8, 4, 2 or 0 bytes.
        let trigger = [8, 4, 2, 0][((self.stored(SCFCR2) >> 4) & 3) as usize];
        let mut flags = 0;
        if self.scif_tx_fifo.len() <= trigger {
            flags |= SCIF_FSR_TDFE;
        }
        if self.scif_tx_fifo.is_empty() {
            flags |= SCIF_FSR_TEND;
        }
        flags
    }

    /// Shift out `pclks` peripheral clocks of SCIF characters, one after another.
    fn advance_scif_tx(&mut self, pclks: u64) {
        let mut left = pclks;
        while left > 0 && !self.scif_tx_fifo.is_empty() {
            if self.scif_tx_pclks == 0 {
                self.scif_tx_pclks = self.scif_char_pclks();
            }
            let take = left.min(self.scif_tx_pclks);
            self.scif_tx_pclks -= take;
            left -= take;
            if self.scif_tx_pclks == 0 {
                self.scif_tx_fifo.pop_front();
                if !self.scif_tx_fifo.is_empty() {
                    self.scif_tx_pclks = self.scif_char_pclks();
                }
            }
        }
    }

    fn tmu_ch(addr: u32) -> usize {
        ((addr - 0xFFD8_0008) / 0xC) as usize
    }

    /// Cycles from now until the next TMU underflow or WDT overflow, or `None` when no running
    /// counter exists. Exact: ticking this many cycles produces the first change.
    #[must_use]
    pub fn cycles_to_timer_event(&self) -> Option<u64> {
        let mut best: Option<u64> = None;
        let mut consider = |pclks: u64| {
            // The `pclks`-th peripheral clock completes after `STEPS_PER_PCLK * pclks - pclk_frac` cycles.
            let cycles = pclks * STEPS_PER_PCLK - self.pclk_frac;
            best = Some(best.map_or(cycles, |b| b.min(cycles)));
        };
        for (i, t) in self.timers.iter().enumerate() {
            if self.tstr & (1 << i) != 0 {
                // Underflow when the counts since now exceed TCNT: (frac + P) >> shift > TCNT.
                let shift = t.divider_shift();
                consider(((u64::from(t.tcnt) + 1) << shift) - t.frac);
            }
        }
        if self.wdt_csr & WTCSR_TME != 0 {
            let shift = 5 + u32::from(self.wdt_csr & WTCSR_CKS);
            consider(((256 - u64::from(self.wdt_cnt)) << shift) - self.wdt_frac);
        }
        // Serial character completions: TDRE/TEND (SCI) and TDFE/TEND (SCIF) change then.
        if self.sci_tx_pclks > 0 {
            consider(self.sci_tx_pclks);
        }
        if !self.scif_tx_fifo.is_empty() {
            consider(self.scif_tx_pclks);
        }
        best
    }

    /// Advance peripherals by `steps` CPU steps.
    #[inline]
    pub fn tick(&mut self, steps: u64) {
        self.pclk_frac += steps;
        // Fewer than STEPS_PER_PCLK accumulated steps: no peripheral clock yet (the fraction is
        // already below the divider, so nothing changes).
        if self.pclk_frac >= STEPS_PER_PCLK {
            self.tick_pclks();
        }
    }

    /// Slow half of [`Sh7750::tick`]: convert the accumulated fraction into peripheral clocks.
    #[inline(never)]
    fn tick_pclks(&mut self) {
        let pclks = self.pclk_frac / STEPS_PER_PCLK;
        self.pclk_frac %= STEPS_PER_PCLK;
        self.sci_tx_pclks = self.sci_tx_pclks.saturating_sub(pclks);
        self.advance_scif_tx(pclks);
        for (i, t) in self.timers.iter_mut().enumerate() {
            if self.tstr & (1 << i) == 0 {
                continue;
            }
            t.frac += pclks;
            // Every divider is a power of two, so `/` and `%` are a shift and a mask.
            let shift = t.divider_shift();
            let mut counts = t.frac >> shift;
            t.frac &= (1 << shift) - 1;
            while counts > 0 {
                if u64::from(t.tcnt) >= counts {
                    t.tcnt -= counts as u32;
                    counts = 0;
                } else {
                    counts -= u64::from(t.tcnt) + 1;
                    t.tcnt = t.tcor;
                    t.tcr |= 0x100; // UNF
                }
            }
        }
        // WDT: counts Pφ/32 << CKS while TME is set. Overflow 0xFF -> 0x00 sets IOVF in interval
        // mode or WOVF in watchdog mode. Watchdog overflow does not reset the CPU here (the guest
        // never uses that mode), so WOVF only records the event.
        if self.wdt_csr & WTCSR_TME != 0 {
            self.wdt_frac += pclks;
            let shift = 5 + u32::from(self.wdt_csr & WTCSR_CKS);
            let counts = self.wdt_frac >> shift;
            self.wdt_frac &= (1 << shift) - 1;
            if counts > 0 {
                let total = u64::from(self.wdt_cnt) + counts;
                self.wdt_cnt = (total % 256) as u8;
                if total >= 256 {
                    let flag = if self.wdt_csr & WTCSR_WT_IT != 0 { WTCSR_WOVF } else { WTCSR_IOVF };
                    self.wdt_csr |= flag;
                }
            }
        }
    }

    fn ipr(&self, reg: u32, shift: u32) -> u8 {
        ((self.stored(reg) >> shift) & 0xF) as u8
    }

    /// Highest-priority pending on-chip interrupt as `(level, INTEVT)`.
    ///
    /// Candidates are considered in the order WDT (ITI), TMU0, TMU1, TMU2, SCI (TXI, then RXI),
    /// SCIF (TXI, then RXI); a level of 0 is masked. On equal levels the first candidate wins.
    #[must_use]
    pub fn pending(&self) -> Option<(u8, u32)> {
        let mut best: Option<(u8, u32)> = None;
        let mut consider = |level: u8, code: u32| {
            if level > 0 && best.is_none_or(|(l, _)| level > l) {
                best = Some((level, code));
            }
        };
        // WDT interval timer: IPRB [15:12]; ITI while IOVF is set in interval mode (WT/IT = 0).
        if self.wdt_csr & (WTCSR_IOVF | WTCSR_WT_IT) == WTCSR_IOVF {
            consider(self.ipr(IPRB, 12), INTEVT_ITI);
        }
        // IPRA: TMU0 [15:12], TMU1 [11:8], TMU2 [7:4], RTC [3:0].
        for (i, t) in self.timers.iter().enumerate() {
            if t.tcr & 0x120 == 0x120 {
                consider(self.ipr(IPRA, 12 - 4 * i as u32), 0x400 + 0x20 * i as u32);
            }
        }
        // SCI: IPRB [7:4]; TXI (0x520) while TIE and TDRE, RXI (0x500) while RIE and data is queued.
        if self.stored(SCSCR1) & SCR_TIE != 0 && self.sci_tx_pclks == 0 {
            consider(self.ipr(IPRB, 4), 0x520);
        }
        if self.stored(SCSCR1) & SCR_RIE != 0 && !self.sci_rx.is_empty() {
            consider(self.ipr(IPRB, 4), 0x500);
        }
        // SCIF: IPRC [7:4]; TXI (0x760) while TIE and TDFE, RXI (0x720) while RIE.
        if self.stored(SCSCR2) & SCR_TIE != 0 && self.scif_tx_flags() & SCIF_FSR_TDFE != 0 {
            consider(self.ipr(IPRC, 4), 0x760);
        }
        if self.stored(SCSCR2) & SCR_RIE != 0 && !self.scif_rx.is_empty() {
            consider(self.ipr(IPRC, 4), 0x720);
        }
        // DMAC: IPRC [11:8] for all channels; DMTEn while TE and IE are set.
        for (_, code) in self.dmac.dmte_requests() {
            consider(self.ipr(IPRC, 8), code);
        }
        best
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scif_txi_needs_tie_and_nonzero_level() {
        let mut s = Sh7750::new();
        assert_eq!(s.pending(), None);
        s.write(SCSCR2, 2, 0x80); // TIE set, but IPRC[7:4] = 0 so masked
        assert_eq!(s.pending(), None);
        s.write(IPRC, 2, 0x0030);
        assert_eq!(s.pending(), Some((3, 0x760)));
        s.write(SCSCR2, 2, 0);
        assert_eq!(s.pending(), None);
    }

    #[test]
    fn scif_tx_captures_bytes_and_reports_empty_fifo() {
        let mut s = Sh7750::new();
        for b in b"hi!" {
            s.write(SCFTDR2, 1, u32::from(*b));
        }
        assert_eq!(s.scif_out, b"hi!".to_vec());
        assert!(s.sci_out.is_empty());
        // Three bytes queued and shifting: TDFE (<= 8 queued) set, TEND clear, count 3 in SCFDR2.
        assert_eq!(s.read(SCFSR2, 2) & 0x60, 0x20);
        assert_eq!((s.read(SCFDR2, 2) >> 8) & 0x1F, 3);
        // Writing 0 to the flags does not change them; the FIFO drains at the baud rate.
        s.write(SCFSR2, 2, 0);
        assert_eq!(s.read(SCFSR2, 2) & 0x60, 0x20);
        s.tick(3 * SCIF_CHAR_CYCLES_BRR0);
        assert_eq!(s.read(SCFSR2, 2) & 0x60, 0x60);
        assert_eq!((s.read(SCFDR2, 2) >> 8) & 0x1F, 0);
    }

    #[test]
    fn scif_rx_flags_count_pop_and_rxi() {
        let mut s = Sh7750::new();
        s.write(IPRC, 2, 0x0030);
        assert_eq!(s.read(SCFSR2, 2) & 0x03, 0);
        assert_eq!(s.read(SCFDR2, 2) & 0x1F, 0);
        s.serial_rx_push(2, b"ab");
        assert_eq!(s.read(SCFSR2, 2) & 0x03, 0x03);
        assert_eq!(s.read(SCFDR2, 2) & 0x1F, 2);
        // Data is queued but RIE is clear: no RXI.
        assert_eq!(s.pending(), None);
        s.write(SCSCR2, 2, 0x40);
        assert_eq!(s.pending(), Some((3, 0x720)));
        assert_eq!(s.read(SCFRDR2, 1), u32::from(b'a'));
        assert_eq!(s.read(SCFRDR2, 1), u32::from(b'b'));
        assert_eq!(s.read(SCFRDR2, 1), 0);
        assert_eq!(s.read(SCFSR2, 2) & 0x03, 0);
        assert_eq!(s.pending(), None);
    }

    #[test]
    fn scif_rx_count_saturates_at_fifo_depth() {
        let mut s = Sh7750::new();
        s.serial_rx_push(2, &[0x55; 20]);
        assert_eq!(s.read(SCFDR2, 2) & 0x1F, 16);
    }

    #[test]
    fn sci_tx_and_rx_with_interrupts() {
        let mut s = Sh7750::new();
        s.write(SCTDR1, 1, u32::from(b'x'));
        assert_eq!(s.sci_out, b"x".to_vec());
        assert!(s.scif_out.is_empty());
        // The byte is shifting: TDRE and TEND are clear until one character time has passed.
        assert_eq!(s.read(SCSSR1, 1) & 0x84, 0);
        s.write(SCSSR1, 1, 0);
        assert_eq!(s.read(SCSSR1, 1) & 0x84, 0);
        s.tick(SCI_CHAR_CYCLES_BRR0);
        assert_eq!(s.read(SCSSR1, 1) & 0x84, 0x84);

        s.write(IPRB, 2, 0x0050);
        s.write(SCSCR1, 1, 0x80);
        assert_eq!(s.pending(), Some((5, 0x520)));
        s.write(SCSCR1, 1, 0);

        s.serial_rx_push(1, b"z");
        assert_eq!(s.read(SCSSR1, 1) & 0x40, 0x40);
        assert_eq!(s.pending(), None);
        s.write(SCSCR1, 1, 0x40);
        assert_eq!(s.pending(), Some((5, 0x500)));
        assert_eq!(s.read(SCRDR1, 1), u32::from(b'z'));
        assert_eq!(s.read(SCSSR1, 1) & 0x40, 0);
        assert_eq!(s.pending(), None);
    }

    #[test]
    fn tmu0_underflow_competes_with_scif_txi_by_level() {
        let mut s = Sh7750::new();
        s.timers[0].tcr = 0x120; // UNF set, UNIE enabled
        s.write(SCSCR2, 2, 0x80);
        s.write(IPRC, 2, 0x0050);
        s.write(IPRA, 2, 0x3000);
        assert_eq!(s.pending(), Some((5, 0x760)));
        s.write(IPRA, 2, 0x7000);
        assert_eq!(s.pending(), Some((7, 0x400)));
        // Equal levels: TMU0 is considered first and wins.
        s.write(IPRA, 2, 0x5000);
        assert_eq!(s.pending(), Some((5, 0x400)));
    }

    #[test]
    fn wdt_keyed_writes_only() {
        let mut s = Sh7750::new();
        s.write(WTCNT, 2, 0x0042); // no 0x5A key: ignored
        assert_eq!(s.read(WTCNT, 1), 0);
        s.write(WTCNT, 2, 0x5A42);
        assert_eq!(s.read(WTCNT, 1), 0x42);
        assert_eq!(s.read(WTCNT, 2), 0x42);
        assert_eq!(s.read(WTCNT, 4), 0x42);
        s.write(WTCSR, 2, 0x0080); // no 0xA5 key: ignored
        assert_eq!(s.read(WTCSR, 1), 0);
        s.write(WTCSR, 2, 0xA580);
        assert_eq!(s.read(WTCSR, 1), 0x80);
        assert_eq!(s.read(WTCSR, 4), 0x80);
    }

    #[test]
    fn wdt_interval_overflow_after_divider_steps() {
        let mut s = Sh7750::new();
        s.write(WTCNT, 2, 0x5AFF);
        s.write(WTCSR, 2, 0xA580); // TME, interval mode, CKS 0: Pφ/32 = 128 steps per count
        s.tick(127);
        assert_eq!(s.read(WTCNT, 1), 0xFF);
        assert_eq!(s.read(WTCSR, 1) & 0x08, 0);
        s.tick(1);
        assert_eq!(s.read(WTCNT, 1), 0);
        assert_eq!(s.read(WTCSR, 1) & 0x08, 0x08);
        // Counting continues after overflow.
        s.tick(128 * 5);
        assert_eq!(s.read(WTCNT, 1), 5);
    }

    #[test]
    fn wdt_divider_selects_count_period() {
        let mut s = Sh7750::new();
        s.write(WTCNT, 2, 0x5AFF);
        s.write(WTCSR, 2, 0xA583); // CKS 3: Pφ/32 << 3 = 256 Pφ = 1024 steps per count
        s.tick(1023);
        assert_eq!(s.read(WTCSR, 1) & 0x08, 0);
        s.tick(1);
        assert_eq!(s.read(WTCSR, 1) & 0x08, 0x08);
        assert_eq!(s.read(WTCNT, 1), 0);
    }

    #[test]
    fn wdt_iti_pending_needs_iprb_and_clears_on_stop() {
        let mut s = Sh7750::new();
        s.write(WTCNT, 2, 0x5AFF);
        s.write(WTCSR, 2, 0xA580);
        s.tick(128);
        assert_eq!(s.read(WTCSR, 1) & 0x08, 0x08);
        assert_eq!(s.pending(), None); // IPRB[15:12] = 0 masks ITI
        s.write(IPRB, 2, 0x3000);
        assert_eq!(s.pending(), Some((3, 0x560)));
        // WTCSR = 0xA500: TME off, IOVF cleared; counting stops.
        s.write(WTCSR, 2, 0xA500);
        assert_eq!(s.read(WTCSR, 1) & 0x08, 0);
        assert_eq!(s.pending(), None);
        s.write(WTCNT, 2, 0x5A10);
        s.tick(10_000);
        assert_eq!(s.read(WTCNT, 1), 0x10);
    }

    #[test]
    fn wdt_iovf_is_cleared_only_by_writing_zero() {
        let mut s = Sh7750::new();
        s.write(WTCNT, 2, 0x5AFF);
        s.write(WTCSR, 2, 0xA580);
        s.tick(128);
        // Writing 1 to IOVF (bit 3) keeps it set; the keyed value must still run the timer.
        s.write(WTCSR, 2, 0xA588);
        assert_eq!(s.read(WTCSR, 1) & 0x08, 0x08);
        s.write(WTCSR, 2, 0xA580);
        assert_eq!(s.read(WTCSR, 1) & 0x08, 0);
    }

    #[test]
    fn wdt_watchdog_mode_sets_wovf_not_iti() {
        let mut s = Sh7750::new();
        s.write(IPRB, 2, 0x7000);
        s.write(WTCNT, 2, 0x5AFF);
        s.write(WTCSR, 2, 0xA5C0); // TME, watchdog mode
        s.tick(128);
        assert_eq!(s.read(WTCSR, 1) & 0x18, 0x10);
        assert_eq!(s.pending(), None);
        assert_eq!(s.read(WTCNT, 1), 0);
    }

    #[test]
    fn wdt_iti_competes_with_tmu0_by_level_and_wins_ties() {
        let mut s = Sh7750::new();
        s.timers[0].tcr = 0x120; // TMU0 underflow pending, UNIE on
        s.write(IPRA, 2, 0x5000);
        s.write(IPRB, 2, 0x5000);
        s.write(WTCNT, 2, 0x5AFF);
        s.write(WTCSR, 2, 0xA580);
        s.tick(128);
        // Equal levels: WDT is considered first and wins.
        assert_eq!(s.pending(), Some((5, 0x560)));
        s.write(IPRB, 2, 0x7000);
        assert_eq!(s.pending(), Some((7, 0x560)));
        s.write(IPRB, 2, 0x3000);
        assert_eq!(s.pending(), Some((5, 0x400)));
    }

    #[test]
    fn intc_block_two_is_plain_storage_and_known() {
        let mut s = Sh7750::new();
        s.write(0xFE08_0040, 4, 0xFF);
        assert_eq!(s.read(0xFE08_0040, 4), 0xFF);
        s.write(0xFE10_0000, 4, 0x12);
        assert_eq!(s.read(0xFE10_0000, 4), 0x12);
        assert!(s.unknown.is_empty());
        assert_eq!(s.pending(), None);
    }

    #[test]
    fn porta_defaults_all_inputs_nand_and_dsp_ready() {
        let mut s = Sh7750::new();
        assert_eq!(s.read(PCTRA, 4), 0);
        assert_eq!(s.read(PDTRA, 2), 0x4100);
        assert_eq!(s.read(PDTRA, 4), 0x4100);
        assert_eq!(s.read(PDTRA, 2) & (1 << 8), 1 << 8);
    }

    #[test]
    fn porta_input_pins_follow_external_level_not_latch() {
        let mut s = Sh7750::new();
        s.write(PDTRA, 2, 0xFFFF); // latch written, but all pins are inputs
        assert_eq!(s.read(PDTRA, 2), 0x4100);
        s.set_porta_input(3, true);
        assert_eq!(s.read(PDTRA, 2), 0x4108);
        s.set_porta_input(3, false);
        assert_eq!(s.read(PDTRA, 2), 0x4100);
    }

    #[test]
    fn porta_output_pins_read_back_latch() {
        let mut s = Sh7750::new();
        s.write(PCTRA, 4, 0b01); // PB0IO = 1: pin 0 is an output
        s.write(PDTRA, 2, 0x0000);
        s.set_porta_input(0, true);
        assert_eq!(s.read(PDTRA, 2) & 1, 0);
        s.write(PDTRA, 2, 0x0001);
        assert_eq!(s.read(PDTRA, 2) & 1, 1);
        s.set_porta_input(0, false);
        assert_eq!(s.read(PDTRA, 2) & 1, 1);
    }

    #[test]
    fn porta_pull_up_bit_does_not_change_direction() {
        let mut s = Sh7750::new();
        s.write(PCTRA, 4, 0b10); // PB0PUP = 1, PB0IO = 0: still an input
        s.write(PDTRA, 2, 0);
        s.set_porta_input(0, true);
        assert_eq!(s.read(PDTRA, 2) & 1, 1);
    }

    #[test]
    fn porta_bit_14_output_reads_latch_not_nand_line() {
        let mut s = Sh7750::new();
        s.write(PCTRA, 4, 1 << 28); // PB14IO = 1
        s.write(PDTRA, 2, 0);
        assert_eq!(s.read(PDTRA, 2) & (1 << 14), 0);
        s.nand_ready = false;
        assert_eq!(s.read(PDTRA, 2) & (1 << 14), 0);
        s.write(PDTRA, 2, 1 << 14);
        assert_eq!(s.read(PDTRA, 2) & (1 << 14), 1 << 14);
    }

    #[test]
    fn porta_nand_ready_drives_bit_14_input() {
        let mut s = Sh7750::new();
        s.nand_ready = false;
        assert_eq!(s.read(PDTRA, 2) & (1 << 14), 0);
        s.set_porta_input(14, true);
        assert!(s.nand_ready);
        assert_eq!(s.read(PDTRA, 2) & (1 << 14), 1 << 14);
    }

    #[test]
    fn porta_access_widths_and_byte_lanes() {
        let mut s = Sh7750::new();
        s.write(PCTRA, 4, 0xFFFF_FFFF); // all outputs
        s.write(PDTRA, 2, 0x1234);
        assert_eq!(s.read(PDTRA, 2), 0x1234);
        assert_eq!(s.read(PDTRA, 4), 0x1234);
        assert_eq!(s.read(PDTRA, 1), 0x34);
        assert_eq!(s.read(PDTRA + 1, 1), 0x12);
        s.write(PDTRA + 1, 1, 0xAB);
        assert_eq!(s.read(PDTRA, 2), 0xAB34);
        assert_eq!(s.read(PDTRA + 2, 2), 0);
    }

    /// Cycles per character with the SCI at its reset rate (SCSMR1 = 0, SCBRR1 = 0): 8N1 is
    /// 10 bits of 64 clocks = 640 clocks = 2560 cycles.
    const SCI_CHAR_CYCLES_BRR0: u64 = 640 * 4;
    /// The same for SCIF (channel 2), whose SCBRR2 is also 0 at reset.
    const SCIF_CHAR_CYCLES_BRR0: u64 = 640 * 4;

    #[test]
    fn sci_midi_character_takes_320_microseconds() {
        // MIDI: 31,250 baud from SCBRR1 = 29 at 60 MHz peripheral clock (64 * 30 clocks per bit).
        let mut s = Sh7750::new();
        s.write(SCBRR1, 1, 29);
        s.write(SCTDR1, 1, 0xB0);
        assert_eq!(s.read(SCSSR1, 1) & 0x84, 0);
        // 10 bits * 1920 clocks = 19,200 clocks = 76,800 cycles at 4 cycles per clock.
        assert_eq!(s.cycles_to_timer_event(), Some(76_800));
        s.tick(76_799);
        assert_eq!(s.read(SCSSR1, 1) & 0x84, 0);
        s.tick(1);
        assert_eq!(s.read(SCSSR1, 1) & 0x84, 0x84);
        assert_eq!(s.cycles_to_timer_event(), None);
    }

    #[test]
    fn sci_txi_waits_for_the_shifter_when_tie_is_set_during_transmission() {
        let mut s = Sh7750::new();
        s.write(IPRB, 2, 0x0050);
        s.write(SCBRR1, 1, 0);
        s.write(SCTDR1, 1, u32::from(b'a'));
        // TIE set while the byte shifts: no TXI until TDRE is set.
        s.write(SCSCR1, 1, 0x80);
        assert_eq!(s.pending(), None);
        s.tick(SCI_CHAR_CYCLES_BRR0 - 1);
        assert_eq!(s.pending(), None);
        s.tick(1);
        assert_eq!(s.pending(), Some((5, 0x520)));
        // A new byte clears TDRE again and the request drops until the next character ends.
        s.write(SCTDR1, 1, u32::from(b'b'));
        assert_eq!(s.pending(), None);
        assert_eq!(s.sci_out, b"ab".to_vec());
    }

    #[test]
    fn sci_tie_written_after_the_byte_queues_the_char_completion_request() {
        // The shape of the firmware's MIDI sender: write the byte, then enable TIE. The request
        // must come one character later, not at once.
        let mut s = Sh7750::new();
        s.write(IPRB, 2, 0x0050);
        s.write(SCBRR1, 1, 0);
        s.write(SCTDR1, 1, 0xB0);
        s.write(SCSCR1, 1, 0xF0);
        assert_eq!(s.pending(), None);
        assert_eq!(s.cycles_to_timer_event(), Some(SCI_CHAR_CYCLES_BRR0));
        s.tick(SCI_CHAR_CYCLES_BRR0);
        assert_eq!(s.pending(), Some((5, 0x520)));
    }

    #[test]
    fn scif_fifo_drains_one_character_at_a_time_with_trigger_level() {
        let mut s = Sh7750::new();
        s.write(IPRC, 2, 0x0030);
        s.write(SCSCR2, 2, 0x80);
        // Nine bytes: above the 8-byte trigger, so TDFE is clear and no TXI.
        for b in 0..9u8 {
            s.write(SCFTDR2, 1, u32::from(b));
        }
        assert_eq!(s.read(SCFSR2, 2) & 0x20, 0);
        assert_eq!(s.pending(), None);
        assert_eq!(s.cycles_to_timer_event(), Some(SCIF_CHAR_CYCLES_BRR0));
        // One character out: 8 queued, TDFE set, TXI requested.
        s.tick(SCIF_CHAR_CYCLES_BRR0);
        assert_eq!(s.read(SCFSR2, 2) & 0x20, 0x20);
        assert_eq!((s.read(SCFDR2, 2) >> 8) & 0x1F, 8);
        assert_eq!(s.pending(), Some((3, 0x760)));
        // Drain completely: TEND set, no further event.
        s.tick(8 * SCIF_CHAR_CYCLES_BRR0);
        assert_eq!(s.read(SCFSR2, 2) & 0x60, 0x60);
        assert_eq!(s.cycles_to_timer_event(), None);
        assert_eq!(s.scif_out, (0..9).collect::<Vec<u8>>());
    }

    #[test]
    fn scif_bytes_beyond_the_fifo_depth_are_logged_but_not_timed() {
        let mut s = Sh7750::new();
        for b in 0..20u8 {
            s.write(SCFTDR2, 1, u32::from(b));
        }
        assert_eq!(s.scif_out.len(), 20);
        assert_eq!((s.read(SCFDR2, 2) >> 8) & 0x1F, 16);
        s.tick(16 * SCIF_CHAR_CYCLES_BRR0);
        assert_eq!(s.read(SCFSR2, 2) & 0x60, 0x60);
    }
}
