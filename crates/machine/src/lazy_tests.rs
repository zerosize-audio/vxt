//! Lazy device advancing against eager advancing (see [`crate::lazy`]): synthetic programs that
//! drive each time-based device, run with the lazy paths and with `Lazy::eager`, in every
//! execution mode, compared at many stop points.

use sh4::Bus as _;

use crate::{Machine, Model, board, panel};

/// Where the main program starts.
const HEAD: u32 = 0x0C00_1000;
/// Vector base: interrupt handlers start at `VBR + 0x600`.
const VBR: u32 = 0x0C00_3000;
/// RAM the programs write their results to.
const OUT: u32 = 0x0C00_8000;

/// A tiny assembler for the test programs: opcodes are appended at increasing addresses.
struct Asm {
    base: u32,
    code: Vec<u16>,
}

impl Asm {
    fn at(base: u32) -> Self {
        Self { base, code: Vec::new() }
    }

    fn here(&self) -> u32 {
        self.base + 2 * self.code.len() as u32
    }

    fn op(&mut self, op: u16) -> &mut Self {
        self.code.push(op);
        self
    }

    /// `bra target` and a `nop` in its delay slot.
    fn bra(&mut self, target: u32) -> &mut Self {
        let disp = (i64::from(target) - i64::from(self.here()) - 4) / 2;
        self.op(0xA000 | (disp as u16 & 0x0FFF)).op(NOP)
    }

    /// `bt target` (no delay slot).
    fn bt(&mut self, target: u32) -> &mut Self {
        let disp = (i64::from(target) - i64::from(self.here()) - 4) / 2;
        self.op(0x8900 | (disp as u16 & 0xFF))
    }

    /// `rte` and a `nop` in its delay slot.
    fn rte(&mut self) -> &mut Self {
        self.op(0x002B).op(NOP)
    }

    fn load(&self, m: &mut Machine) {
        for (i, &op) in self.code.iter().enumerate() {
            m.board.write16(self.base + 2 * i as u32, op);
        }
    }
}

const NOP: u16 = 0x0009;
/// `mov.b Rm,@Rn`, `mov.w Rm,@Rn`, `mov.l Rm,@Rn`.
const fn st_b(m: u16, n: u16) -> u16 {
    0x2000 | n << 8 | m << 4
}
const fn st_w(m: u16, n: u16) -> u16 {
    0x2001 | n << 8 | m << 4
}
const fn st_l(m: u16, n: u16) -> u16 {
    0x2002 | n << 8 | m << 4
}
/// `mov.b @Rm,Rn`, `mov.w @Rm,Rn`, `mov.l @Rm,Rn`.
const fn ld_b(m: u16, n: u16) -> u16 {
    0x6000 | n << 8 | m << 4
}
const fn ld_w(m: u16, n: u16) -> u16 {
    0x6001 | n << 8 | m << 4
}
const fn ld_l(m: u16, n: u16) -> u16 {
    0x6002 | n << 8 | m << 4
}
/// `add #imm,Rn`.
const fn add_i(imm: i8, n: u16) -> u16 {
    0x7000 | n << 8 | (imm as u8 as u16)
}
/// `add Rm,Rn`.
const fn add(m: u16, n: u16) -> u16 {
    0x300C | n << 8 | m << 4
}
/// `tst #imm,R0`.
const fn tst_r0(imm: u8) -> u16 {
    0xC800 | imm as u16
}
/// `sleep`.
const SLEEP: u16 = 0x001B;

/// The main loops the device programs run around.
#[derive(Clone, Copy)]
enum Main {
    /// `head: add #1,r0; mov.l r0,@r4; add r0,r1; bra head; nop`: busy, never skipped.
    Busy,
    /// `head: mov.l @r4,r5; mov r5,r6; bra head; nop`: a RAM wait loop that idle skipping skips.
    Idle,
    /// `head: sleep; bra head; nop`: the CPU sleeps until an interrupt.
    Sleep,
}

/// A machine with `main` at `HEAD` (or the given program), interrupts unmasked, a handler at
/// `VBR + 0x600`, and `r4` pointing at RAM.
fn machine(main: Main, handler: &[u16]) -> Machine {
    let mut m = Machine::new(vec![0; 0x20000], Model::VSynthXt, None);
    m.board.log_new_io = false;
    let mut a = Asm::at(HEAD);
    match main {
        Main::Busy => a.op(add_i(1, 0)).op(st_l(0, 4)).op(add(0, 1)).bra(HEAD),
        Main::Idle => a.op(ld_l(4, 5)).op(0x6653).bra(HEAD),
        Main::Sleep => a.op(SLEEP).bra(HEAD),
    };
    a.load(&mut m);
    let mut h = Asm::at(VBR + 0x600);
    for &op in handler {
        h.op(op);
    }
    h.rte();
    h.load(&mut m);
    m.cpu.pc = HEAD;
    m.cpu.vbr = VBR;
    m.cpu.sr &= !(sh4::cpu::sr::BL | sh4::cpu::sr::IMASK);
    m.cpu.r[4] = OUT;
    m
}

/// A machine running the program `a` instead of one of the main loops.
fn program(a: &Asm, handler: &[u16]) -> Machine {
    let mut m = machine(Main::Busy, handler);
    a.load(&mut m);
    m
}

#[derive(Clone, Copy, Debug)]
enum Exec {
    Interpreter,
    JitExact,
    JitBlock,
}

/// Prepare a machine for an execution mode.
fn prepare(mut m: Machine, exec: Exec, idle: bool, eager: bool) -> Machine {
    m.idle_skip = idle;
    m.board.lazy.eager = eager;
    match exec {
        Exec::Interpreter => {}
        Exec::JitExact => m.enable_jit().expect("JIT"),
        Exec::JitBlock => {
            m.set_block_timing(true);
            m.enable_jit().expect("JIT");
        }
    }
    m
}

/// `run_cycles(stop)`, counting the units that end with the devices lagging.
fn run_to(m: &mut Machine, stop: u64) -> u64 {
    m.stop_at = stop;
    m.enter();
    let mut lagged = 0;
    while m.cycles < stop {
        m.unit(u64::MAX);
        lagged += u64::from(m.board.lazy.from != m.board.lazy.to);
    }
    m.leave();
    lagged
}

/// Stop points up to `total`: irregular steps of a few thousand cycles.
fn stops(total: u64) -> impl Iterator<Item = u64> {
    (1..).map(|i: u64| i * 2_731 + (i * i * 37) % 1_999).take_while(move |&c| c <= total)
}

/// Run `setup` lazily and eagerly in every execution mode, with idle skipping off and on, to each
/// stop up to `total`, calling `host` on both at each stop (host-side inputs), and compare the
/// whole state and the counters at every stop. The lazy run must lag at least once, and `expect`
/// checks at the end of each run that the program did what it is for.
fn same_as_eager(setup: impl Fn() -> Machine, total: u64, host: impl Fn(&mut Machine, usize), expect: impl Fn(&Machine)) {
    for exec in [Exec::Interpreter, Exec::JitExact, Exec::JitBlock] {
        for idle in [false, true] {
            let mut lazy = prepare(setup(), exec, idle, false);
            let mut eager = prepare(setup(), exec, idle, true);
            let mut lagged = 0;
            for (i, stop) in stops(total).enumerate() {
                lagged += run_to(&mut lazy, stop);
                assert_eq!(run_to(&mut eager, stop), 0, "the eager machine lagged");
                let at = format!("{exec:?}, idle skip {idle}, stop {stop}");
                assert_same(&lazy, &eager, &at);
                host(&mut lazy, i);
                host(&mut eager, i);
            }
            assert!(lazy.state_bytes() == eager.state_bytes(), "{exec:?}, idle skip {idle}: the state differs");
            assert!(lagged > 0, "{exec:?}, idle skip {idle}: the lazy machine never lagged");
            expect(&lazy);
        }
    }
}

/// The whole machine state and every counter are the same. The RAM banks are compared directly
/// (encoding them at every stop would dominate the run), everything else through its encoding.
fn assert_same(a: &Machine, b: &Machine, at: &str) {
    for ((name, x), (_, y)) in small_parts(a).into_iter().zip(small_parts(b)) {
        assert!(x == y, "{at}: {name} differs");
    }
    assert!(a.board.sdram == b.board.sdram && a.board.xt_ram == b.board.xt_ram, "{at}: RAM differs");
    assert_eq!((a.steps, a.cycles, a.cpu.retired, a.skipped_cycles), (b.steps, b.cycles, b.cpu.retired, b.skipped_cycles), "{at}");
    assert_eq!(a.idle.stats, b.idle.stats, "{at}: idle skipping differs");
    assert_eq!(a.board.dsp.frames(), b.board.dsp.frames(), "{at}: DSP frames");
    assert_eq!(a.board.dsp.capture(), b.board.dsp.capture(), "{at}: audio");
    let jit = |m: &Machine| m.jit_stats().map(|s| (s.block_steps, s.fallback_steps));
    assert_eq!(jit(a), jit(b), "{at}: compiled and interpreted steps differ");
}

/// The encoded state outside the RAM banks.
fn small_parts(m: &Machine) -> Vec<(&'static str, Vec<u8>)> {
    fn enc<T: serde::Serialize>(v: &T) -> Vec<u8> {
        bincode::serde::encode_to_vec(v, bincode::config::standard()).expect("encodes")
    }
    let b = &m.board;
    vec![
        ("cpu", enc(&m.cpu)),
        ("soc", enc(&b.soc)),
        ("uart", enc(&b.uart)),
        ("panel", enc(&b.panel)),
        ("panel_seen", enc(&m.panel_seen)),
        ("video", enc(&b.video)),
        ("irl_sources", enc(&b.irl_sources)),
        ("irq_counts", enc(&b.irq_counts)),
        ("io_log", enc(&b.io_log)),
        ("audio", enc(&(&b.audio_capture, b.audio_dma_jobs))),
        ("board position", enc(&(b.pc, b.step))),
    ]
}

/// Interrupts accepted with INTEVT `code`.
fn irqs(m: &Machine, code: u32) -> u64 {
    m.board.irq_counts.get(&code).copied().unwrap_or(0)
}

/// TMU0 counts Pφ/4 from 300 and interrupts at each underflow; TMU1 runs at Pφ/16 without its
/// interrupt (its UNF only collects). The handler clears UNF with `mov.w r9,@r8`.
fn tmu(main: Main) -> Machine {
    let mut m = machine(main, &[st_w(9, 8)]);
    let b = &mut m.board;
    b.write32(0xFFD8_0008, 300); // TCOR0
    b.write32(0xFFD8_000C, 300); // TCNT0
    b.write16(0xFFD8_0010, 0x0020); // TCR0: UNIE, Pφ/4
    b.write32(0xFFD8_0014, 4_000); // TCOR1
    b.write32(0xFFD8_0018, 1_000); // TCNT1
    b.write16(0xFFD8_001C, 0x0001); // TCR1: Pφ/16
    b.write16(0xFFD0_0004, 0x5000); // IPRA: TMU0 level 5
    b.write8(0xFFD8_0004, 3); // TSTR: channels 0 and 1
    (m.cpu.r[8], m.cpu.r[9]) = (0xFFD8_0010, 0x0020);
    m
}

#[test]
fn tmu_underflows_match_eager() {
    for main in [Main::Busy, Main::Idle, Main::Sleep] {
        same_as_eager(|| tmu(main), 120_000, |_, _| {}, |m| assert!(irqs(m, 0x400) >= 20, "TMU0 interrupts"));
    }
}

/// The WDT in interval mode at Pφ/32 from 0x80, interrupting at each overflow (ITI); the handler
/// clears IOVF with a keyed WTCSR write.
fn wdt(main: Main) -> Machine {
    let mut m = machine(main, &[st_w(11, 10)]);
    let b = &mut m.board;
    b.write16(0xFFC0_0008, 0x5A80); // WTCNT = 0x80
    b.write16(0xFFC0_000C, 0xA580); // WTCSR: TME, interval mode, CKS 0
    b.write16(0xFFD0_0008, 0x6000); // IPRB: ITI level 6
    (m.cpu.r[10], m.cpu.r[11]) = (0xFFC0_000C, 0xA580);
    m
}

#[test]
fn wdt_overflows_match_eager() {
    for main in [Main::Busy, Main::Idle, Main::Sleep] {
        same_as_eager(|| wdt(main), 150_000, |_, _| {}, |m| assert!(irqs(m, 0x560) >= 3, "ITI interrupts"));
    }
}

/// The SCI transmits on TXI: the handler writes the next byte to SCTDR1, which keeps TXI off for
/// one character time.
fn sci(main: Main) -> Machine {
    let mut m = machine(main, &[st_b(9, 8), add_i(1, 9)]);
    let b = &mut m.board;
    b.write8(0xFFE0_0004, 1); // SCBRR1: shorter characters
    b.write16(0xFFD0_0008, 0x0040); // IPRB: SCI level 4
    b.write16(0xFFE0_0008, 0x00A0); // SCSCR1: TIE, TE
    (m.cpu.r[8], m.cpu.r[9]) = (0xFFE0_000C, 0x41);
    m
}

#[test]
fn sci_transmit_matches_eager() {
    for main in [Main::Busy, Main::Idle, Main::Sleep] {
        same_as_eager(|| sci(main), 150_000, |_, _| {}, |m| assert!(irqs(m, 0x520) >= 20 && m.board.soc.sci_out.len() >= 20, "SCI TXI"));
    }
}

/// A program that keeps the SCIF transmit FIFO above its trigger (polling TDFE in SCFSR2) with
/// counting bytes from 0xf0, which the panel takes at its polls (`ff 00 01 02` is a packet, which asks
/// for its full report), and copies every received byte (panel replies, touch and switch
/// reports) from SCFRDR2 to RAM.
fn scif() -> Machine {
    let mut a = Asm::at(HEAD);
    let top = a.here();
    a.op(ld_w(7, 0)).op(tst_r0(0x03)); // r0 = SCFSR2; received data?
    let no_rx = a.here() + 8;
    a.bt(no_rx).op(ld_b(3, 2)).op(st_b(2, 13)).op(add_i(1, 13));
    assert_eq!(a.here(), no_rx);
    a.op(ld_w(7, 0)).op(tst_r0(0x20)); // TDFE?
    a.bt(top).op(st_b(5, 6)).op(add_i(1, 5)).bra(top);
    let mut m = program(&a, &[]);
    m.board.write16(0xFFE8_0008, 0x0030); // SCSCR2: TE, RE
    (m.cpu.r[3], m.cpu.r[5], m.cpu.r[6], m.cpu.r[7], m.cpu.r[13]) = (0xFFE8_0014, 0xF0, 0xFFE8_000C, 0xFFE8_0010, OUT);
    m
}

/// Host-side panel input at some stops: the pen down, moved and lifted, switch taps, the dial.
fn panel_input(m: &mut Machine, i: usize) {
    match i % 9 {
        1 => m.set_touch(100.0, 50.0, true),
        2 => m.set_touch(120.0, 60.0, true),
        4 => m.set_touch(0.0, 0.0, false),
        5 => m.tap_switch(panel::Switch::Num1),
        7 => m.turn_dial(-2),
        _ => {}
    }
}

#[test]
fn scif_transmit_and_panel_polls_match_eager() {
    same_as_eager(scif, 250_000, panel_input, |m| {
        assert!(m.board.soc.scif_out.len() >= 90, "SCIF bytes sent");
        assert!(m.board.panel.host_packets > 0, "the panel saw a packet");
        assert!(m.cpu.r[13] - OUT > 100, "bytes received from the panel: {}", m.cpu.r[13] - OUT);
    });
}

/// Channel 0 copies 16 longwords by auto-request; TE (and DMTE) follows 3000 cycles after each
/// copy. The handler restarts the channel: `mov.l r10,@r8` (DMATCR0 = 16), `mov.l r11,@r9` (CHCR0,
/// clearing TE).
fn job_dma(main: Main) -> Machine {
    let mut m = machine(main, &[st_l(10, 8), st_l(11, 9)]);
    let chcr = 0x5435; // DM, SM increment, auto request, longwords, IE, DE
    m.board.soc.dmac.enabled = true;
    m.board.soc.dmac.latency_cycles = 3_000;
    let b = &mut m.board;
    b.write32(0xFFA0_0040, 1); // DMAOR: DME
    b.write16(0xFFD0_000C, 0x0500); // IPRC: DMAC level 5
    b.write32(0xFFA0_0000, 0x0C10_0000); // SAR0
    b.write32(0xFFA0_0004, 0x0C20_0000); // DAR0
    b.write32(0xFFA0_0008, 16); // DMATCR0
    b.write32(0xFFA0_000C, chcr); // CHCR0: armed
    (m.cpu.r[8], m.cpu.r[9], m.cpu.r[10], m.cpu.r[11]) = (0xFFA0_0008, 0xFFA0_000C, 16, chcr);
    m
}

#[test]
fn job_dma_completions_match_eager() {
    for main in [Main::Busy, Main::Idle, Main::Sleep] {
        same_as_eager(|| job_dma(main), 120_000, |_, _| {}, |m| {
            assert!(irqs(m, 0x640) >= 20 && m.board.soc.dmac.stats[0].completed >= 20, "DMA jobs");
        });
    }
}

/// The XT audio DMA as the firmware sets it: DREQ-paced channels 1 (into the DSP) and 0 (out of
/// it), one 32-byte unit per DSP frame, TE after `count` units (without IE: no DMTE).
fn paced_dma(main: Main, count: u32) -> Machine {
    let mut m = machine(main, &[]);
    m.board.soc.dmac.enabled = true;
    let b = &mut m.board;
    b.write32(0xFFA0_0040, 1); // DMAOR: DME
    for (ch, from, to) in [(1u32, 0x0C00_A000u32, 0x0400_0000u32), (0, 0x0401_0000, 0x0C00_C000)] {
        let base = 0xFFA0_0000 + 0x10 * ch;
        b.write32(base, from);
        b.write32(base + 4, to);
        b.write32(base + 8, count);
        b.write32(base + 0xC, 0x9_5041); // external request, 32 bytes, inc/inc, DE (no IE)
    }
    m
}

#[test]
fn paced_dma_frames_match_eager() {
    for main in [Main::Busy, Main::Idle, Main::Sleep] {
        same_as_eager(|| paced_dma(main, 30), 200_000, |_, _| {}, |m| {
            assert!(m.board.dsp.frames() >= 30 && m.board.soc.dmac.channels[0].chcr & 2 != 0, "paced transfers end");
        });
    }
}

/// Two IRL sources at different levels and periods; the handler is a plain `rte` (the acknowledge
/// clears the request).
fn irl(main: Main) -> Machine {
    let mut m = machine(main, &[]);
    m.board.irl_sources.push(board::IrlSource::new(13, 1_700));
    let mut slow = board::IrlSource::new(9, 5_300);
    slow.phase = 611;
    m.board.irl_sources.push(slow);
    m
}

#[test]
fn irl_raises_match_eager() {
    for main in [Main::Busy, Main::Idle, Main::Sleep] {
        same_as_eager(|| irl(main), 120_000, |_, _| {}, |m| {
            assert!(irqs(m, board::irl_intevt(13)) >= 50 && irqs(m, board::irl_intevt(9)) >= 15, "IRL interrupts");
        });
    }
}

/// A program that reads TCNT0 (TMU0 running at Pφ/4, no interrupt) and WTCNT in a loop and stores
/// both values to consecutive RAM words: every read must see the counter at its exact cycle.
#[test]
fn timer_counter_reads_match_eager() {
    let setup = || {
        let mut a = Asm::at(HEAD);
        let top = a.here();
        a.op(ld_l(8, 0)).op(st_l(0, 4)).op(add_i(4, 4)).op(ld_b(9, 1)).op(st_l(1, 4)).op(add_i(4, 4));
        a.op(add(2, 3)).bra(top);
        let mut m = program(&a, &[]);
        let b = &mut m.board;
        b.write32(0xFFD8_0008, 50_000); // TCOR0
        b.write32(0xFFD8_000C, 50_000); // TCNT0
        b.write8(0xFFD8_0004, 1); // TSTR
        b.write16(0xFFC0_000C, 0xA580); // WTCSR: TME, interval mode, ITI masked (IPRB = 0)
        (m.cpu.r[8], m.cpu.r[9]) = (0xFFD8_000C, 0xFFC0_0008);
        m
    };
    same_as_eager(setup, 60_000, |_, _| {}, |m| assert!(m.cpu.r[4] - OUT > 20_000, "counter reads stored"));
}

/// The XT UART at six times 31,250 baud with OUT2 and the receive and THRE interrupts on IRQ2. The handler
/// reads IIR and RBR and writes the next byte to THR; the host puts bytes on the receive line at
/// some stops.
fn uart(main: Main) -> Machine {
    let mut m = machine(main, &[ld_b(8, 1), ld_b(9, 1), st_b(10, 9), add_i(1, 10)]);
    let u = crate::uart16550::UART_BASE;
    for (reg, v) in [(3, 0x80), (0, 2), (1, 0), (3, 0x03), (4, 0x08), (1, 0x03), (0, 0x90)] {
        m.board.write8(u + reg, v);
    }
    (m.cpu.r[8], m.cpu.r[9], m.cpu.r[10]) = (u + 2, u, 0x30);
    m
}

#[test]
fn uart_transmit_and_receive_match_eager() {
    for main in [Main::Busy, Main::Idle, Main::Sleep] {
        let host = |m: &mut Machine, i: usize| {
            if i % 7 == 3 {
                m.board.uart.rx_push(&[0x90, 60, 100]);
            }
        };
        same_as_eager(|| uart(main), 300_000, host, |m| {
            let u = &m.board.uart;
            assert!(u.tx_log.len() >= 15 && u.stats.rx_bytes >= 9 && irqs(m, 0x300) >= 15, "UART traffic");
        });
    }
}

/// Every device at once, with host input at the stops.
#[test]
fn all_devices_together_match_eager() {
    let setup = || {
        let mut m = paced_dma(Main::Idle, 1_000);
        // TMU0 underflowing without its interrupt, the WDT counting with ITI masked, an IRL source,
        // the SCIF receiving host bytes and the UART transmitting and receiving.
        let b = &mut m.board;
        b.write32(0xFFD8_0008, 700);
        b.write32(0xFFD8_000C, 700);
        b.write16(0xFFD8_0010, 0x0000);
        b.write8(0xFFD8_0004, 1);
        b.write16(0xFFC0_000C, 0xA581); // WDT running, ITI masked
        b.irl_sources.push(board::IrlSource::new(11, 3_100));
        b.write16(0xFFE8_0008, 0x0030); // SCSCR2: TE, RE
        let u = crate::uart16550::UART_BASE;
        for (reg, v) in [(3, 0x80), (0, 12), (1, 0), (3, 0x03), (0, 0x90), (0, 0x3C)] {
            b.write8(u + reg, v);
        }
        m
    };
    let host = |m: &mut Machine, i: usize| {
        panel_input(m, i);
        if i % 5 == 2 {
            m.board.uart.rx_push(&[0xF8]);
            m.board.soc.serial_rx_push(2, &[0x10]);
        }
    };
    same_as_eager(setup, 200_000, host, |m| {
        assert!(m.board.irl_sources[0].raised >= 50 && m.board.dsp.frames() >= 30, "events ran");
        assert!(m.board.uart.tx_log.len() >= 2 && m.board.panel.host_packets == 0, "UART sent");
    });
}
