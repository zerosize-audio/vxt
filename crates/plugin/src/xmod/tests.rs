use std::collections::VecDeque;
use std::path::PathBuf;

use machine::Machine;
use machine::dsp::{CPU_HZ, SAMPLE_RATE};
use machine::voice_mod::frame_at;
use vxt_engine::patchbay::{Patch, Voice};
use vxt_engine::synth_state as ss;
use vxt_engine::{CardMode, Options, cache, setup};
use zerosize_xmod::Address;
use zerosize_xmod::conformance::{Conformance, Player, id_list};

use super::*;
use crate::native_ui::matrix_labels::DESTS;

const BLOCK: usize = 64;

/// Roland's OS in exact timing, rendered on this thread. The worker does the same, with a ring behind it.
struct Rig {
    machine: Machine,
    /// `None` for the synth as it was before XMOD.
    patch: Option<Patch>,
    block: Arc<Mutex<Patched>>,
    /// Frames rendered, from the machine's frame `start`.
    frames: u64,
    start: u64,
    out: VecDeque<[i32; 2]>,
}

/// Hands the block over as it is.
struct Straight(Arc<Mutex<Patched>>);

impl Patchbay for Straight {
    fn exchange(&mut self, heard: &mut Heard, offsets: &mut Offsets) {
        let mut block = self.0.lock().unwrap();
        std::mem::swap(&mut block.heard, heard);
        std::mem::swap(&mut block.offsets, offsets);
    }
}

fn start(m: &mut Machine) {
    m.enable_jit().unwrap();
    m.jit.as_deref_mut().unwrap().set_hot_after(8);
    m.board.dsp.set_capture_limit(usize::MAX);
}

/// Plays a patch that uses every port, or `None` without the OS.
fn machine() -> Option<Machine> {
    let (Some(zip), Some(dir)) = (std::env::var_os("VSYNTH_XT_ZIP"), std::env::var_os("VSYNTH_XT_CACHE")) else {
        eprintln!("skipped: VSYNTH_XT_ZIP or VSYNTH_XT_CACHE is unset");
        return None;
    };
    let hash = cache::hash_file(&PathBuf::from(zip)).unwrap();
    let mut m = cache::load_snapshot(&cache::snapshot_path(&PathBuf::from(dir), &hash), &hash).unwrap();
    m.idle_skip = true;
    m.set_block_timing(false);
    start(&mut m);
    m.board.dsp_enabled = true;
    m.board.irl_sources.clear();
    setup::enable_audio(&mut m, Options::default().audio_period);
    let mut set = |message: &[u8], seconds: f64| {
        m.board.soc.serial_rx_push(1, message);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss, clippy::cast_precision_loss)]
        let end = m.cycles + (seconds * CPU_HZ as f64) as u64;
        while m.cycles < end {
            m.run_cycles(end);
        }
    };
    set(&ss::midi_select_patch(0), 0.9);
    // Both oscillators and both filters, which are TVFs, with every envelope at work.
    let zone = [(0x11, 1), (0x12, 0), (0x1e, 1), (0x45, 1), (0x46, 0), (0x52, 0), (0x07, 100), (0x0d, 80), (0x0e, 80), (0x0f, 80)];
    for (at, value) in zone {
        set(&ss::dt1_u7(ss::addr_zone(0, at), value), 0.004);
    }
    for osc in [0x00, 0x34] {
        set(&ss::dt1_u7(ss::addr_zone(0, 0x1b + osc), 90), 0.004);
        for env in [0x17, 0x23, 0x27] {
            set(&ss::dt1_biased(ss::addr_zone(0, env + osc), 30, 64), 0.004);
        }
    }
    for second in [false, true] {
        set(&ss::dt1_u7(ss::addr_cosm(0, second, 0), 1), 0.004);
        set(&ss::dt1_u7(ss::addr_cosm(0, second, 1), 10), 0.004);
        for (at, value) in [(4, 80), (1, 40), (3, 30), (7, 30)] {
            set(&ss::dt1_nib4_biased(ss::addr_cosm(0, second, 2 + 4 * at), value), 0.004);
        }
    }
    // The three effects.
    for (unit, kind, switch) in [(0x02, 10, 0x1d), (0x04, 1, 0x1e), (0x06, 1, 0x1f)] {
        set(&ss::dt1_u7([0x10, 0x00, unit, 0x00], kind), 0.004);
        set(&ss::dt1_u7([0x10, 0x00, unit, 0x01], 127), 0.004);
        set(&ss::dt1_u7([0x10, 0x00, 0x00, switch], 1), 0.004);
    }
    for env in 0..13 {
        for (at, value) in [(0, 10), (2, 40), (5, 45)] {
            set(&ss::dt1_nib2(ss::addr_env(0, 13 * env + at), value), 0.004);
        }
        set(&ss::dt1_u7(ss::addr_env(0, 13 * env + 4), 60), 0.004);
    }
    m.board.dsp.take_capture();
    Some(m)
}

impl Rig {
    fn new(base: &Machine, patched: bool) -> Self {
        let mut machine = base.fork().unwrap();
        let block = Arc::<Mutex<Patched>>::default();
        let patch = patched.then(|| {
            let slot = PatchSlot::new(Straight(Arc::clone(&block)));
            Patch::new(&slot, &mut machine, Options::default().chunk_cycles)
        });
        start(&mut machine);
        let start = frame_at(machine.cycles);
        Self { machine, patch, block, frames: 0, start, out: VecDeque::new() }
    }

    fn play(&mut self, key: u8, on: bool) {
        self.machine.board.soc.serial_rx_push(1, &[if on { 0x90 } else { 0x80 }, key, 100]);
    }
}

impl Modulate for Rig {
    type Source = Source;
    type Dest = Dest;

    fn source(source: Source) -> Share<SourceInfo> {
        Patched::source(source)
    }

    fn dest(dest: Dest) -> Share<DestInfo> {
        Patched::dest(dest)
    }

    fn inventory(&self) -> Vec<String> {
        ports::inventory()
    }

    fn render(&mut self, block: &mut ModBlock<'_, Self>, [left, right]: [&mut [f32]; 2]) {
        if block.frames() == 0 {
            return;
        }
        self.frames += block.frames() as u64;
        let end = ((self.start + self.frames) * CPU_HZ).div_ceil(SAMPLE_RATE);
        if let Some(patch) = &mut self.patch {
            {
                let mut mine = self.block.lock().unwrap();
                mine.offsets.clear(block.frames());
                plug(block, &mut mine.offsets);
            }
            patch.before(&mut self.machine, end, 0, std::iter::empty());
            let heard = &self.block.lock().unwrap().heard;
            assert_eq!(heard.frames, block.frames());
            tap(block, heard);
        }
        while self.machine.cycles < end {
            self.machine.run_cycles(end);
        }
        self.out.extend(self.machine.board.dsp.take_capture());
        for (l, r) in left.iter_mut().zip(right) {
            #[allow(clippy::cast_precision_loss)]
            let [x, y] = self.out.pop_front().unwrap_or_default().map(|x| x as f32 / 2_147_483_648.0);
            (*l, *r) = (x, y);
        }
    }
}

#[test]
fn conforms_on_the_real_os() {
    let Some(base) = machine() else { return };
    let base = std::rc::Rc::new(base);
    let rig = |patched| {
        let base = std::rc::Rc::clone(&base);
        Conformance::new(move || Rig::new(&base, patched), Rig::play).length(12_800, BLOCK)
    };
    rig(true)
        .baseline(rig(false).render_plain())
        .ids(include_str!("ids.txt"))
        .exempt("ext_in", "no oscillator of this patch plays it; the engine's own patchbay test has one that does")
        .check()
        .unwrap_or_else(|problems| panic!("\n{problems}"));
}

/// What conformance says about the names, without the OS.
#[test]
fn every_parameter_is_a_port_and_no_id_changes() {
    let ids = id_list::<Patched>();
    let ids: Vec<&str> = ids.lines().collect();
    // By line: Git on Windows may check the file out with other line ends.
    assert_eq!(ids, include_str!("ids.txt").lines().collect::<Vec<_>>(), "projects store the ids");
    for id in ports::inventory() {
        assert!(ids.contains(&id.as_str()), "{id} is no port");
    }
}

#[test]
fn a_port_has_the_number_and_the_name_of_the_matrix() {
    let names: Vec<_> = Dest::ALL.iter().filter(|dest| dest.menu().is_some()).map(|dest| ports::dest(*dest)).collect();
    assert_eq!(names.len(), DESTS.len() - 1);
    for (dest, label) in Dest::ALL.iter().zip(&DESTS[1..]) {
        let info = ports::dest(*dest).shared().unwrap();
        assert_eq!(info.id.0, ports::label_id(label.short));
        assert!(label.words.ends_with(info.name) && !info.name.starts_with("OSC"), "{}: {}", info.group, info.name);
    }
}

/// A synth on cables, without an engine: the test says what it plays.
struct Slot {
    seat: Seat,
    cables: Cables,
    heard: Heard,
    offsets: Offsets,
}

impl Slot {
    fn new(studio: &Studio, saved: Option<&str>) -> Self {
        let seat = Seat::default();
        if let Some(saved) = saved {
            seat.set(saved.to_owned());
        }
        seat.prepare(|| studio.clone(), Seat::format(48_000.0, 128));
        let cables = Cables::new(Arc::clone(&seat.0));
        Self { seat, cables, heard: Heard::default(), offsets: Offsets::default() }
    }

    fn port(&self, port: &str) -> Address {
        Address { instance: self.panel().id(), port: port.to_owned() }
    }

    fn panel(&self) -> Panel {
        self.seat.panel().unwrap()
    }

    fn save(&self) -> String {
        self.seat.map(String::clone)
    }

    /// One block at `frame`, in which one voice's OSC 1 LFO stands at `lfo`.
    fn block(&mut self, frame: u64, lfo: f32) {
        const FRAMES: usize = 37;
        let voice = Voice { slot: 0, key: 60, lfos: [lfo, 0.0, 0.0, 0.0, 0.0], envelopes: [0.0; 13] };
        self.heard.frame = frame;
        self.heard.frames = FRAMES;
        for signal in self.heard.out.iter_mut().chain(&mut self.heard.osc) {
            signal.resize(FRAMES, 0.0);
        }
        self.heard.voices = vec![voice];
        self.offsets.clear(FRAMES);
        self.cables.exchange(&mut self.heard, &mut self.offsets);
    }
}

fn run(slots: &mut [Slot], blocks: std::ops::Range<u64>) {
    for block in blocks {
        for slot in slots.iter_mut() {
            slot.panel().tick();
            slot.block(block * 37, 0.5);
        }
    }
}

#[test]
fn an_lfo_reaches_the_pitch_of_another_synth_and_the_project_remembers_it() {
    let studio = Studio::loopback();
    let mut slots = [Slot::new(&studio, None), Slot::new(&studio, None)];
    slots[1].panel().tick();
    for (to, depth) in [("osc1.pitch", 24.0), ("osc1.lfo_rate", 0.5)] {
        slots[1].panel().connect(slots[0].port("osc1.lfo"), slots[1].port(to), depth).unwrap();
    }
    let arrives = |slots: &mut [Slot]| {
        run(slots, 0..400);
        let [from, to] = slots else { panic!("two synths") };
        assert!(from.offsets.fast(Fast::Pitch(0)).iter().all(|x| *x == 0.0), "nothing is routed to the first one");
        assert!(from.offsets.listen.voices && !to.offsets.listen.voices && from.offsets.listen.osc == [false; 2]);
        // Half of the depth: 12 semitones are an octave.
        assert!(to.offsets.fast(Fast::Pitch(0)).iter().all(|x| (x - 1.0).abs() < 1e-3), "{:?}", to.offsets);
        let rate = to.offsets.matrix_offset(17).unwrap();
        assert!((rate - 0.25).abs() < 1e-3, "{rate}");
    };
    arrives(&mut slots);

    let saved = slots.each_ref().map(Slot::save);
    drop(slots);
    let studio = Studio::loopback();
    let mut slots = saved.each_ref().map(|saved| Slot::new(&studio, Some(saved)));
    arrives(&mut slots);
    assert_eq!(slots.each_ref().map(Slot::save), saved);
}

#[test]
fn undo_in_the_host_goes_back_and_a_new_audio_format_keeps_the_place() {
    let studio = Studio::loopback();
    let slot = Slot::new(&studio, None);
    let prepare = || slot.seat.prepare(|| studio.clone(), Seat::format(96_000.0, 64));
    let bare = slot.save();
    let id = slot.panel().id();
    slot.panel().connect(slot.port("tva.env"), slot.port("tva.pan"), 0.5).unwrap();
    let routed = slot.save();
    prepare();
    assert_eq!((slot.panel().id(), slot.save()), (id, routed));
    slot.seat.set(bare.clone());
    assert_eq!(slot.save(), bare, "the host may save before it prepares again");
    prepare();
    assert_eq!((slot.panel().id(), slot.save()), (id, bare));
    // A damaged project still opens.
    slot.seat.set("nonsense".to_owned());
    prepare();
    assert_eq!(slot.panel().routes().len(), 0);
    let never = Seat::default();
    assert_eq!(never.map(String::clone), "", "and a synth that never played has nothing to save");
}

#[test]
fn the_song_runs_on_between_two_messages_from_the_host() {
    let moment = Moment { frame: 1000, song: 48_000.0, playing: true, ..Moment::default() };
    let at = |moment: &Moment, frame| moment.clock(frame, 48_000.0).song;
    assert!((at(&moment, 1441) - 48_480.0).abs() < 1e-6);
    assert!((at(&moment, 559) - 47_520.0).abs() < 1e-6);
    assert!((at(&Moment { playing: false, ..moment }, 1441) - 48_000.0).abs() < 1e-6);
}

#[test]
fn keys_become_notes() {
    let mut notes = Vec::new();
    for message in [[0x93, 60, 127], [0x93, 60, 0], [0x83, 61, 64], [0xB3, 7, 1], [0xB3, 123, 0]] {
        note(&mut notes, 5, message);
    }
    let (frame, channel) = (5, 3);
    assert_eq!(notes[0], Note::On { frame, key: 60, channel, velocity: 1.0 });
    assert_eq!(notes[1], Note::Off { frame, key: 60, channel });
    assert_eq!(notes[2], Note::Off { frame, key: 61, channel });
    assert_eq!(notes.len(), 3 + 128);
}

/// The cables go from one engine to the next when the card is changed, though the old one stops on another thread.
#[test]
fn every_engine_of_a_synth_gets_the_cables() {
    if crate::native_ui::skip_real_time_test() {
        return;
    }
    let (Some(zip), Some(dir)) = (std::env::var_os("VSYNTH_XT_ZIP"), std::env::var_os("VSYNTH_XT_CACHE")) else {
        eprintln!("skipped: VSYNTH_XT_ZIP or VSYNTH_XT_CACHE is unset");
        return;
    };
    let hub = Arc::new(crate::hub::Hub::new());
    *hub.cache.lock().unwrap() = Some(PathBuf::from(dir));
    hub.xmod.prepare(Studio::loopback, Seat::format(48_000.0, 512));
    let panel = hub.xmod.panel().unwrap();
    let mut audio = None;
    for (card, tempo) in [(CardMode::VSynth, 97.0), (CardMode::Vc2, 98.0), (CardMode::VSynth, 99.0)] {
        hub.ensure_package_and_card(&PathBuf::from(&zip), card);
        hub.xmod.send(Moment { playing: true, tempo, ..Moment::default() });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let mut heard = false;
        while !heard {
            assert!(std::time::Instant::now() < deadline, "{card:?}: {:?}", panel.clock());
            hub.exchange_audio(&mut audio);
            while audio.as_mut().is_some_and(|port| port.pop_frames(&mut [[0.0; 2]; 256]) == 256) {}
            std::thread::sleep(std::time::Duration::from_millis(2));
            #[allow(clippy::cast_possible_truncation)]
            {
                heard = panel.clock() == Some((tempo as f32, true));
            }
        }
    }
    hub.stop();
}

/// Draws the page with two synths and a route; writes it to `$NATIVE_UI_OUT/xmod.png` if that is set.
#[test]
fn the_page_draws_in_the_skin_of_the_synth() {
    let studio = Studio::loopback();
    let mut slots = vec![Slot::new(&studio, None), Slot::new(&studio, None)];
    run(&mut slots, 0..4);
    slots[1].panel().connect(slots[0].port("osc1.lfo"), slots[1].port("cosm1.cutoff"), 4.0).unwrap();
    run(&mut slots, 4..40);
    let (mut state, catalog) = crate::native_ui::tests::sample_state();
    state.page = crate::native_ui::Page::Xmod;
    let ctx = egui::Context::default();
    ctx.set_fonts(crate::skin::fonts());
    crate::native_ui::theme::SKIN.install(&ctx);
    let mut atlas = crate::native_ui::tests::Atlas::default();
    let mut lit = 0;
    for _ in 0..3 {
        let size = egui::vec2(1280.0, 960.0);
        let (rgba, width, height) = crate::native_ui::tests::render_view(&ctx, &mut atlas, size, 1.0, &mut |ui, screen| {
            let (_, body) = crate::native_ui::draw(ui, screen, &mut state, Some(&catalog), true, false);
            slots[1].seat.show(ui, body);
        });
        lit = rgba.as_chunks::<4>().0.iter().filter(|p| p[0] > 100).count();
        if let Some(out) = std::env::var_os("NATIVE_UI_OUT") {
            let file = std::fs::File::create(PathBuf::from(out).join("xmod.png")).unwrap();
            let mut png = png::Encoder::new(file, u32::try_from(width).unwrap(), u32::try_from(height).unwrap());
            png.set_color(png::ColorType::Rgba);
            png.write_header().unwrap().write_image_data(&rgba).unwrap();
        }
    }
    assert!(lit > 5000, "{lit}");
    // Dropping the seat is what takes a synth out of the studio.
    let first = slots.swap_remove(0);
    drop(slots);
    first.panel().tick();
    assert_eq!(first.panel().instances().len(), 1);
}

/// A note that another plugin plays gets to the OS like one of the host, at its frame, and the plugin hears of it.
#[test]
#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss, clippy::cast_sign_loss, reason = "short times")]
fn notes_that_come_through_xmod_are_played() {
    const HOST_BLOCK: usize = 128;
    let studio = Studio::loopback();
    let mut slot = Slot::new(&studio, None);
    let panel = slot.panel();
    let wait = panel.wait(&Seat::format(48_000.0, HOST_BLOCK));
    let mut player = Player::new(&studio, 48_000.0, HOST_BLOCK);
    player.play_on(&panel);
    let to_engine = ENGINE_RATE / 48_000.0;
    let (at, key, channel) = (10, 60, 3);
    let (mut frame, mut got, mut told) = (0, Vec::new(), Vec::new());
    for block in 0..200 {
        player.panel().tick();
        let song = (block * HOST_BLOCK) as f64;
        let notes: &[Note] = match block {
            40 => &[Note::On { frame: at, key, channel, velocity: 0.5 }],
            150 => &[Note::Off { frame: at, key, channel }],
            _ => &[],
        };
        player.render(Clock { song, playing: true, tempo: 120.0 }, HOST_BLOCK, notes);
        let song = song - f64::from(wait.frames());
        let start = (block * HOST_BLOCK) as f64 * to_engine;
        slot.seat.send(Moment { frame: start.round() as u64, song, playing: true, ..Moment::default() });
        while (frame + 37) as f64 <= start + HOST_BLOCK as f64 * to_engine {
            panel.tick();
            slot.block(frame, 0.0);
            got.extend(slot.offsets.messages().iter().map(|(at, message)| (frame + *at as u64, *message)));
            frame += 37;
        }
        slot.seat.played(|message| told.push(message));
    }
    let messages: Vec<[u8; 3]> = got.iter().map(|(_, message)| *message).collect();
    assert_eq!(messages, [[0x93, 60, 64], [0x83, 60, 0]]);
    assert_eq!(told, messages);
    assert!(wait.frames() > 0);
    for ((frame, _), block) in got.iter().zip([40, 150]) {
        let due = ((block * HOST_BLOCK + 10) as f64 + f64::from(wait.frames())) * to_engine;
        assert!((*frame as f64 - due).abs() <= 2.0, "at {frame}, not at {due}");
    }
}
