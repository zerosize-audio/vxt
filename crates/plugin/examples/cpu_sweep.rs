//! Worker CPU under conditions `cpu_soak` does not cover: patch changes, DAW clock, small blocks and a low fill.
#![allow(warnings, clippy::all, clippy::pedantic)]
use std::time::{Duration, Instant};
use vxt_engine::{AudioPort, Config, Engine, EngineHandle, Status};

const RATE: f64 = 44_100.0;

struct Host { port: AudioPort, next: Instant, frame: u64, clock_at: f64, on: Option<[u8; 4]>, chords: usize }

impl Host {
    /// Pull `secs` of audio in `block` frame blocks, chord half a second on and off, optional MIDI clock.
    fn play(&mut self, secs: f64, block: usize, notes: bool, clock: bool) {
        let mut buf = vec![[0.0f32; 2]; block];
        let until = Instant::now() + Duration::from_secs_f64(secs);
        self.next = Instant::now();
        while Instant::now() < until {
            let half = (self.frame as f64 / (RATE / 2.0)) as u64;
            if notes && half % 2 == 0 && self.on.is_none() {
                let r = [48u8, 53, 55, 60][self.chords % 4];
                self.chords += 1;
                let n = [r, r + 4, r + 7, r + 11];
                for k in n { self.port.send_midi(0, &[0x90, k, 100]); }
                self.on = Some(n);
            } else if (half % 2 == 1 || !notes) && self.on.is_some() {
                for k in self.on.take().unwrap() { self.port.send_midi(0, &[0x80, k, 0]); }
            }
            if clock {
                let step = RATE * 60.0 / 120.0 / 24.0;
                if self.clock_at < self.frame as f64 { self.clock_at = self.frame as f64; }
                while self.clock_at < (self.frame + block as u64) as f64 {
                    self.port.send_midi((self.clock_at - self.frame as f64) as u64, &[0xF8]);
                    self.clock_at += step;
                }
            }
            self.port.pop_frames(&mut buf);
            self.frame += block as u64;
            self.next += Duration::from_secs_f64(block as f64 / RATE);
            let now = Instant::now();
            if self.next > now { std::thread::sleep(self.next - now); } else if now - self.next > Duration::from_millis(100) { self.next = now; }
        }
    }
}

fn case(e: &EngineHandle, h: &mut Host, name: &str, settle: f64, secs: f64, block: usize, notes: bool, clock: bool) -> f64 {
    h.play(settle, block, notes, clock);
    let (t, a, ca) = (Instant::now(), e.stats(), e.profile_counters());
    h.play(secs, block, notes, clock);
    let (b, cb) = (e.stats(), e.profile_counters());
    let wall = t.elapsed().as_nanos() as f64;
    let busy = (b.worker_busy_nanos - a.worker_busy_nanos) as f64 / wall * 100.0;
    let cyc = (cb.cycles - ca.cycles).max(1) as f64;
    let per = |x: u64, y: u64| (y - x) as f64 * 240.0e6 / cyc;
    println!("{name:<26} busy {busy:5.1}%  under {:6}  skipped {:5.1}%  jit-steps {:6.1}M  fallback {:8.0}  observed {:6.0}  accepted {:6.0}  quiet {:6.0}  runs {:7.0}  compiled {:5.0}",
        b.underrun_frames - a.underrun_frames, (cb.skipped_cycles - ca.skipped_cycles) as f64 / cyc * 100.0,
        per(ca.jit.block_steps, cb.jit.block_steps) / 1e6, per(ca.jit.fallback_steps, cb.jit.fallback_steps),
        per(ca.idle.observed, cb.idle.observed), per(ca.idle.accepted, cb.idle.accepted), per(ca.idle.quiet_frames, cb.idle.quiet_frames),
        per(ca.jit.runs, cb.jit.runs), per(ca.jit.compiled, cb.jit.compiled));
    busy
}

fn main() {
    log::set_max_level(log::LevelFilter::Warn);
    let a: Vec<String> = std::env::args().collect();
    let patches: usize = a.get(3).map_or(32, |s| s.parse().unwrap());
    println!("arch {}", std::env::consts::ARCH);
    let mut e = Engine::start(Config::new(&a[1], &a[2])).unwrap();
    match e.wait_ready(Duration::from_secs(1800)) { Status::Ready { from_cache, elapsed } => println!("ready cache {from_cache} {elapsed:.1?}"), o => panic!("{o:?}") }
    let port = e.take_audio().unwrap();
    let mut h = Host { port, next: Instant::now(), frame: 0, clock_at: 0.0, on: None, chords: 0 };
    h.play(8.0, 512, true, false);
    case(&e, &mut h, "idle", 2.0, 8.0, 512, false, false);
    case(&e, &mut h, "play (as CI)", 2.0, 8.0, 512, true, false);
    case(&e, &mut h, "play block 128", 2.0, 8.0, 128, true, false);
    h.port.set_target_fill(1024);
    case(&e, &mut h, "play LOWEST-like fill", 2.0, 8.0, 512, true, false);
    h.port.set_external_clock(true);
    case(&e, &mut h, "play + DAW clock", 3.0, 8.0, 512, true, true);
    case(&e, &mut h, "idle + DAW clock", 2.0, 8.0, 512, false, true);
    h.port.set_external_clock(false);
    case(&e, &mut h, "play, clock off again", 3.0, 8.0, 512, true, false);
    let mut all = vec![];
    for p in 0..patches {
        h.port.send_midi(0, &[0xC0, (p * 128 / patches) as u8]);
        all.push(case(&e, &mut h, &format!("patch {}", p * 128 / patches), 1.5, 2.5, 512, true, false));
    }
    all.sort_by(f64::total_cmp);
    if !all.is_empty() { println!("PATCHES min {:.1} median {:.1} max {:.1} mean {:.1}", all[0], all[all.len() / 2], all[all.len() - 1], all.iter().sum::<f64>() / all.len() as f64); }
    h.port.send_midi(0, &[0xC0, 0]);
    case(&e, &mut h, "patch 0 after surfing", 4.0, 8.0, 512, true, false);
    case(&e, &mut h, "idle after surfing", 2.0, 8.0, 512, false, false);
    drop(h);
    drop(e);
}
