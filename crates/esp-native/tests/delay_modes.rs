//! Random delay-memory programs in every memory mode: kernels against the interpreter, whole state compared.
use esp_dsp::{Esp19, FRAME_CLOCKS};
use esp_native::{Compile, Engine, NativeEsp};
fn lcg(s: &mut u32) -> u32 { *s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223); *s >> 4 }
fn op(op: u32, mem: u32, low: u32) -> u32 { ((op & 0x7c) << 16) | ((mem & 0xff) << 10) | (low & 0x3ff) }
fn program(seed: &mut u32, branches: bool) -> Vec<u32> {
    let mut w = vec![0u32; 2048];
    let dense = 10 + lcg(seed) % 80;
    for (i, x) in w.iter_mut().enumerate() {
        if i % 1024 >= 768 { continue; }
        let (r, d) = (lcg(seed) % 100, lcg(seed));
        *x = if i >= 1024 {
            match r {
                0..=9 => op(0x34, 0xcb | (d >> 8 & 3) << 4, d),
                10..=24 => op(0x34, 0xcc + (d >> 8 & 3), d),
                25..=28 => op(0x34, 0xc7 | (d >> 8 & 3) << 4, d),
                29..=44 => op(0x58, 16 + (d >> 8) % 200, d),
                45..=47 => op(0x50, d >> 8, d),
                48 if branches => op(0x34, 0xc3, (i as u32 - 1024 + 4 + d % 20).min(760)),
                49 if branches => op(0x34, 0xc0 | (d >> 8) % 3, (i as u32 - 1024 + 4 + d % 20).min(760)),
                50..=54 => 0,
                _ => op([0, 4, 0x10, 0x14][(d >> 20) as usize % 4], d >> 8, d),
            }
        } else { op([0, 4, 0x10, 0x14, 0x58, 0x5c][(d >> 20) as usize % 6], 16 + (d >> 8) % 230, d) };
    }
    let mut at = 2 + lcg(seed) as usize % 20;
    while at < 740 {
        let d = lcg(seed);
        w[1024 + at] |= ([8, 0x10, 0x18, 8, 0x10][d as usize % 5] | (d >> 8 & 7)) << 23;
        for k in 1..5 { w[1024 + at + k] |= (lcg(seed) & 31) << 23; }
        at += 5 + if d >> 12 & 3 == 0 { 0 } else { (lcg(seed) % dense) as usize };
    }
    w
}
fn run(mode: u8, from: u32, count: u32, branches: bool) {
    let (mut kernels, mut ran) = (0, 0);
    for n in from..from + count {
        let mut seed = 0x51ed_270bu32.wrapping_mul(n + 1) ^ u32::from(mode);
        let mut p = program(&mut seed, branches);
        let mut a = Esp19::new(); let mut b = NativeEsp::new(19, Engine::Native, Compile::Synchronous).unwrap();
        a.set_external_clock(true); b.set_external_clock(true); a.host_write(0x2003, mode | 0x10); b.host_write(0x2003, mode | 0x10);
        for (i, &w) in p.iter().enumerate() { a.write_pmem32(i as u16, w); b.write_pmem32(i as u16, w); }
        for f in 0..90u32 {
            for k in 0..4u8 { let v = (lcg(&mut seed) & 0xff_ffff) as i32; a.write_gram(v, 32 + k); b.write_gram(v, 32 + k); }
            if f > 64 && f % 5 == 0 { // address and coefficient bits, live
                for _ in 0..6 { let i = 1024 + lcg(&mut seed) as usize % 768; if p[i] == 0 { continue; } p[i] ^= (lcg(&mut seed) & 7) << 23 | (if p[i] >> 16 & 0x7c == 0 { lcg(&mut seed) & 0xff } else { 0 }); a.write_pmem32(i as u16, p[i]); b.write_pmem32(i as u16, p[i]); }
            }
            a.run_program(FRAME_CLOCKS); a.sync(); b.run_frame(FRAME_CLOCKS);
            if a.dint_edges().len() > 8 { break; }
            if f >= 64 { { let (x, y) = (a.export_image(), b.export_image()); if x != y { let d: Vec<usize> = (0..x.len()).filter(|&i| x[i] != y[i]).collect(); panic!("mode {mode:02x} program {n} frame {f}: {} bytes differ, first {:?} of {}", d.len(), &d[..d.len().min(24)], x.len()); } } }
            drop(a.drain_dint_edges()); b.drain_dint_edges();
        }
        kernels += b.statistics().native; ran += u32::from(b.statistics().native > 0);
    }
    eprintln!("mode {mode:02x} branches {branches}: {ran}/{count} programs on kernels, {kernels} kernel frames");
    assert!(ran > count / 20);
}
#[test] fn split_24_a() { run(0x20, 0, 250, false); }
#[test] fn split_24_b() { run(0x20, 1000, 250, false); }
#[test] fn split_24_branches() { run(0x20, 0, 200, true); }
#[test] fn compressed_a() { run(0x40, 0, 250, false); }
#[test] fn compressed_b() { run(0x40, 1000, 250, false); }
#[test] fn compressed_branches() { run(0x40, 0, 200, true); }
#[test] fn single() { run(0x00, 0, 100, false); }
#[test] fn extended() { run(0x60, 0, 100, false); }
