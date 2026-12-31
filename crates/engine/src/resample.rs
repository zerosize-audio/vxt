//! Host-rate conversion of the engine's 44.1 kHz frames.
//!
//! Both converters use `rubato`'s 256-tap windowed sinc (Blackman-Harris) at every rate, in chunks
//! of 64 engine frames. It is flat within 0.5 dB up to 20 kHz and its 18.9 kHz image for a 15 kHz
//! tone is below -90 dB. It adds 2.9 ms of delay and about 1.5 ms of stamp lead, 4.4 ms in all, at
//! 48 kHz, 88.2 kHz and 96 kHz alike. It costs about 1.8% of one core at 48 kHz, 3.6% at 96 kHz
//! and 7.1% at 192 kHz (optimized build).
//!
//! `rubato`'s FFT resampler was used for whole-number rates and dropped: at a chunk of 256 it costs
//! a tenth as much, but adds 3.3 ms of delay and 12.4 ms of lead at 48 kHz (15.7 ms in all), and at
//! a chunk of 128 the 20 kHz tone is 5.6 dB down. A 128-tap sinc was dropped too, with 20 kHz
//! 10.3 dB down. A cubic polynomial was tried before them: it folded high frequencies back into
//! the audible band.
//!
//! Only [`HostResampler::render`] runs on the audio thread. It uses `rubato`'s
//! `process_into_buffer`, which writes into preallocated buffers, so it does not allocate once the
//! resampler is built in `initialize`.

use std::collections::VecDeque;

use crate::AudioPort;
use audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Async, FixedAsync, Resampler, SincInterpolationParameters, WindowFunction};

/// Rate of the engine's frames.
pub const ENGINE_RATE: f64 = 44_100.0;
/// Engine frames per resampler call on the fixed side. The converter reports its exact count
/// through `input_frames_next`, so callers never assume it, but it is how many frames the converter
/// pulls from the engine at a time.
pub const CHUNK: usize = 64;
/// Filter length of the windowed sinc, in taps.
const SINC_LEN: usize = 256;

/// A stereo converter from `from` Hz to `to` Hz: the windowed sinc, taking `CHUNK` frames a call
/// on the fixed side.
fn converter(from: f64, to: f64) -> Result<Box<dyn Resampler<f32> + Send>, String> {
    let params = SincInterpolationParameters::new(SINC_LEN, WindowFunction::BlackmanHarris2);
    let sinc = Async::<f32>::new_sinc(to / from, 1.1, &params, CHUNK, 2, FixedAsync::Input)
        .map_err(|e| e.to_string())?;
    Ok(Box::new(sinc))
}

/// The most engine frames the converter can hold between two host blocks of any size (its queued
/// output and the input it keeps), which is how far `HostResampler::stamp_lead` puts the stamps
/// ahead of what the host hears. Blocks of one frame are the worst case: each converter call then
/// starts with nothing queued, so all its output but one frame is still held at the next block.
/// It depends on how the converter splits its calls, so it is found by running one of the same kind
/// on silence for a second. The sinc's call pattern need not repeat within that second, so the
/// value is close but not exact: rounding it up to whole host frames in `HostResampler::new`
/// absorbs that, and `stamp_lead` keeps following the hold it sees (`d_max`) should a block ever
/// hold more. Allocates; runs once, outside the audio thread.
#[allow(clippy::cast_precision_loss, reason = "frame counts of a second")]
fn worst_hold(host_rate: f64) -> Result<f64, String> {
    let mut conv = converter(ENGINE_RATE, host_rate)?;
    let (max_in, max_out) = (conv.input_frames_max(), conv.output_frames_max());
    let input = vec![0.0f32; 2 * max_in];
    let mut output = vec![0.0f32; 2 * max_out];
    let (mut consumed, mut queued, mut rendered) = (0usize, 0usize, 0usize);
    let mut hold = 0.0f64;
    let frames = host_rate.ceil();
    let mut n = 0.0;
    while n < frames {
        hold = hold.max(consumed as f64 - rendered as f64 * ENGINE_RATE / host_rate);
        // As `render` with a block of one frame: whole calls until a frame is queued.
        for _ in 0..64 {
            if queued > 0 {
                break;
            }
            let need = conv.input_frames_next();
            let (Ok(i), Ok(mut o)) =
                (InterleavedSlice::new(&input[..2 * need], 2, need), InterleavedSlice::new_mut(&mut output, 2, max_out))
            else {
                break;
            };
            let Ok((_, out)) = conv.process_into_buffer(&i, &mut o, None) else { break };
            consumed += need;
            queued += out;
        }
        queued = queued.saturating_sub(1);
        rendered += 1;
        n += 1.0;
    }
    Ok(hold)
}

/// Converts engine frames to the host sample rate.
pub struct HostResampler {
    inner: Box<dyn Resampler<f32> + Send>,
    /// Engine frames for the next call. Sized to the converter's largest input.
    input: Vec<[f32; 2]>,
    /// Interleaved output of one call.
    output: Vec<f32>,
    /// Output frames per call at most.
    max_out: usize,
    /// Converted interleaved samples not yet handed to the host.
    fifo: VecDeque<f32>,
    /// The host rate, to convert host frames to engine frames.
    host_rate: f64,
    /// Host frames `render` has handed out since the start (or `new_port`), silence included.
    rendered: u64,
    /// Engine frames the converter asked for that the port did not have (underruns), since the
    /// start (or `new_port`). `heard` does not count them, since the host heard none of them.
    missing: u64,
    /// Running maximum of `consumed - heard` (see `stamp_lead`), in engine frames, decayed as the
    /// host plays on.
    d_max: f64,
    /// Heard position at the last `stamp_lead` call, for the decay.
    last_heard: f64,
    /// The stamp base returned last time, in engine frames. The base never goes back.
    last_base: f64,
    /// How far the stamps run ahead of what the host hears, in host frames (see `lead_frames`).
    lead: usize,
    /// `lead` in engine frames: the least `d_max` that `stamp_lead` uses.
    lead_engine: f64,
}

impl HostResampler {
    /// Build the converter for `host_rate`. `max_block` is the largest host buffer that will be
    /// rendered. Allocates; call it outside the audio thread.
    ///
    /// # Errors
    /// Fails if `rubato` rejects the rate pair.
    pub fn new(host_rate: f64, max_block: usize) -> Result<Self, String> {
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a converter holds a few hundred frames"
        )]
        let lead = (worst_hold(host_rate)? * host_rate / ENGINE_RATE).ceil() as usize;
        #[allow(clippy::cast_precision_loss, reason = "a few hundred frames")]
        let lead_engine = lead as f64 * ENGINE_RATE / host_rate;
        let inner = converter(ENGINE_RATE, host_rate)?;
        let max_in = inner.input_frames_max();
        let max_out = inner.output_frames_max();
        Ok(Self {
            inner,
            input: vec![[0.0; 2]; max_in],
            output: vec![0.0; 2 * max_out],
            max_out,
            fifo: VecDeque::with_capacity(2 * (max_block + max_out + max_in)),
            host_rate,
            rendered: 0,
            missing: 0,
            d_max: 0.0,
            last_heard: 0.0,
            last_base: 0.0,
            lead,
            lead_engine,
        })
    }

    /// The engine frame the host is hearing now, in engine frames: every host frame rendered so far,
    /// converted at the host rate. It advances exactly with the host.
    fn heard(&self) -> f64 {
        #[allow(clippy::cast_precision_loss, reason = "frame counts stay far below 2^53")]
        let (rendered, missing) = (self.rendered as f64, self.missing as f64);
        rendered * ENGINE_RATE / self.host_rate - missing
    }

    /// The engine switched to a new port: the stamp state starts again from the new port's
    /// `consumed()`, which counts from 0. The converter's queued frames are kept.
    pub fn new_port(&mut self) {
        self.rendered = 0;
        self.missing = 0;
        self.d_max = 0.0;
        self.last_heard = 0.0;
        self.last_base = 0.0;
    }

    /// Engine frames to add to `port.consumed() + port.target_fill()` when stamping MIDI, so that a
    /// stamp lands on the audio the host is hearing. Call once per block, before `render`, with the
    /// port's `consumed() - skipped()`: the frames it handed out. A skip (see `AudioPort::skip_boost`)
    /// drops frames the host never hears, so they are not counted here.
    ///
    /// `consumed()` counts the engine frames the converter has popped, in whole calls, and the
    /// converter returns its output in whole calls (sometimes none). So `consumed()` moves in bursts.
    /// The host hears a smooth position, `heard`: the host frames rendered so far at the host rate,
    /// less the engine frames the port did not deliver (underruns, which the host heard as gaps and
    /// `consumed()` does not count). Let `d = consumed - heard`. It is bounded, but it sawtooths.
    /// The stamp base is `heard + d_max`, where `d_max` is a running maximum of `d`: it never falls
    /// behind `consumed`, and it moves with `heard`. `d_max` also decays by one engine frame per
    /// second of heard audio, as a safety net, so a lead left by a transient shrinks slowly. It is
    /// never below the most the converter can hold (`lead_frames`, found for blocks of any size),
    /// so with whatever blocks the host sends the stamps run exactly `lead_frames` ahead of what
    /// the host hears, which is what the plugin reports.
    /// The base is `round(heard + d_max)`, held at its last value if that would go back (`heard`
    /// steps back by whole converter calls during an underrun). The lead is `base - consumed`,
    /// clamped at 0. After a port switch (see `new_port`) the state starts again.
    /// With the host at 44.1 kHz there is no converter, and the lead is 0 (see the callers).
    #[must_use]
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "clamped to 0 or more first")]
    pub fn stamp_lead(&mut self, consumed: u64) -> u64 {
        let heard = self.heard();
        #[allow(clippy::cast_precision_loss, reason = "frame counts stay far below 2^53")]
        let d = consumed as f64 - heard;
        let progressed = (heard - self.last_heard).max(0.0);
        self.last_heard = heard;
        self.d_max = (self.d_max - progressed / ENGINE_RATE).max(d).max(self.lead_engine);
        #[allow(clippy::cast_precision_loss, reason = "frame counts stay far below 2^53")]
        // `heard` steps back by whole converter calls during an underrun, so the base is held.
        let base = (heard + self.d_max).round().max(self.last_base);
        self.last_base = base;
        #[allow(clippy::cast_precision_loss, reason = "frame counts stay far below 2^53")]
        let lead = base - consumed as f64;
        if lead > 0.0 { lead as u64 } else { 0 }
    }

    /// Frames of delay the converter adds, in host frames.
    #[must_use]
    pub fn delay_frames(&self) -> usize {
        self.inner.output_delay()
    }

    /// Host frames that notes are heard later by, beyond the fill and [`delay_frames`]: the stamp
    /// base runs ahead of what the host hears by the most engine frames the converter can hold, for
    /// blocks of any size (see `stamp_lead`), so that no stamp falls behind the machine. Part of the
    /// latency to report.
    ///
    /// [`delay_frames`]: Self::delay_frames
    #[must_use]
    pub const fn lead_frames(&self) -> usize {
        self.lead
    }

    /// Fill `out` with host-rate frames, pulling engine frames as needed. Missing engine frames are
    /// silence (and count as an underrun in the port).
    pub fn render(&mut self, audio: &mut AudioPort, out: &mut [[f32; 2]]) {
        let want = 2 * out.len();
        while self.fifo.len() < want {
            let need = self.inner.input_frames_next();
            let got = audio.pop_frames(&mut self.input[..need]);
            self.missing += u64::try_from(need - got).unwrap_or(0);
            let (Ok(input), Ok(mut output)) = (
                InterleavedSlice::new(self.input[..need].as_flattened(), 2, need),
                InterleavedSlice::new_mut(&mut self.output, 2, self.max_out),
            ) else {
                break;
            };
            let Ok((_, frames)) = self.inner.process_into_buffer(&input, &mut output, None) else {
                break;
            };
            self.fifo.extend(self.output[..2 * frames].iter().copied());
        }
        for frame in out.iter_mut() {
            *frame = [self.fifo.pop_front().unwrap_or(0.0), self.fifo.pop_front().unwrap_or(0.0)];
        }
        self.rendered += out.len() as u64;
    }
}

/// Converts host-rate stereo external audio input frames into 44.1 kHz engine frames and pushes
/// them into [`AudioPort::push_input_frames`]. Allocation-free once constructed in `initialize`.
pub struct InputResampler {
    inner: Box<dyn Resampler<f32> + Send>,
    in_fifo: VecDeque<[f32; 2]>,
    /// One call's worth of input frames, sized to the converter's largest input.
    in_chunk: Vec<[f32; 2]>,
    out_interleaved: Vec<f32>,
    out_frames: Vec<[f32; 2]>,
    max_out: usize,
}

impl InputResampler {
    /// Build the input converter from `host_rate` to 44.1 kHz. Allocates; call outside audio thread.
    ///
    /// # Errors
    /// Fails if `rubato` rejects the rate pair.
    pub fn new(host_rate: f64, max_block: usize) -> Result<Self, String> {
        let inner = converter(host_rate, ENGINE_RATE)?;
        let max_in = inner.input_frames_max();
        let max_out = inner.output_frames_max();
        Ok(Self {
            inner,
            in_fifo: VecDeque::with_capacity(max_block + max_in * 2),
            in_chunk: vec![[0.0; 2]; max_in],
            out_interleaved: vec![0.0; 2 * max_out],
            out_frames: vec![[0.0; 2]; max_out],
            max_out,
        })
    }

    /// Push host-rate stereo input frames and forward resampled 44.1 kHz frames to `audio`.
    /// Never allocates.
    pub fn push(&mut self, audio: &mut AudioPort, input: &[[f32; 2]]) {
        for &frame in input {
            if self.in_fifo.len() == self.in_fifo.capacity() {
                let _ = self.in_fifo.pop_front();
            }
            self.in_fifo.push_back(frame);
        }
        while self.in_fifo.len() >= self.inner.input_frames_next() {
            let need = self.inner.input_frames_next();
            for slot in &mut self.in_chunk[..need] {
                *slot = self.in_fifo.pop_front().unwrap_or([0.0; 2]);
            }
            let (Ok(in_buf), Ok(mut out_buf)) = (
                InterleavedSlice::new(self.in_chunk[..need].as_flattened(), 2, need),
                InterleavedSlice::new_mut(&mut self.out_interleaved, 2, self.max_out),
            ) else {
                break;
            };
            let Ok((_, frames)) = self.inner.process_into_buffer(&in_buf, &mut out_buf, None) else {
                break;
            };
            for i in 0..frames {
                self.out_frames[i] = [self.out_interleaved[i * 2], self.out_interleaved[i * 2 + 1]];
            }
            audio.push_input_frames(&self.out_frames[..frames]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::PI;

    #[global_allocator]
    static ALLOC: assert_no_alloc::AllocDisabler = assert_no_alloc::AllocDisabler;

    #[test]
    #[allow(clippy::cast_precision_loss, reason = "a test signal")]
    fn render_does_not_allocate() {
        let (mut port, mut tx) = AudioPort::detached(1 << 16);
        for i in 0..40_000u32 {
            let _ = tx.push([(i as f32 * 0.05).sin(), 0.25]);
        }
        let mut r = HostResampler::new(48_000.0, 512).expect("48 kHz ratio");
        let mut out = vec![[0.0f32; 2]; 480];
        assert_no_alloc::assert_no_alloc(|| {
            for _ in 0..40 {
                r.render(&mut port, &mut out);
            }
        });
        assert!(out.iter().any(|f| f[0].abs() > 0.01), "resampled output should carry the input");
    }

    /// Magnitude of `x` (sampled at `rate`) at `freq`, from a Blackman-windowed single-bin DFT.
    /// A sine of amplitude `a` at `freq` gives about `a`.
    #[allow(clippy::cast_precision_loss, reason = "a test signal")]
    fn level(x: &[f32], rate: f64, freq: f64) -> f64 {
        let n = x.len() as f64;
        let (mut re, mut im, mut wsum) = (0.0f64, 0.0f64, 0.0f64);
        for (i, &s) in x.iter().enumerate() {
            let t = i as f64;
            let w = 0.42 - 0.5 * (2.0 * PI * t / (n - 1.0)).cos() + 0.08 * (4.0 * PI * t / (n - 1.0)).cos();
            let phase = 2.0 * PI * freq * t / rate;
            re += f64::from(s) * w * phase.cos();
            im -= f64::from(s) * w * phase.sin();
            wsum += w;
        }
        2.0 * re.hypot(im) / wsum
    }

    #[test]
    #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation, reason = "a test signal")]
    fn render_keeps_images_out_of_the_audible_band() {
        let (mut port, mut tx) = AudioPort::detached(1 << 20);
        for n in 0..88_200u32 {
            let s = (0.5 * (2.0 * PI * 15_000.0 * f64::from(n) / ENGINE_RATE).sin()) as f32;
            let _ = tx.push([s, s]);
        }
        let mut r = HostResampler::new(48_000.0, 512).expect("48 kHz ratio");
        let mut out = vec![[0.0f32; 2]; 86_400];
        for block in out.chunks_mut(128) {
            r.render(&mut port, block);
        }
        // One second of steady state, after the converter's delay and the port's fade-in.
        let left: Vec<f32> = out[24_000..72_000].iter().map(|f| f[0]).collect();
        let tone = level(&left, 48_000.0, 15_000.0);
        let image = level(&left, 48_000.0, 18_900.0);
        let ideal: Vec<f32> = (0..48_000u32)
            .map(|n| (0.5 * (2.0 * PI * 15_000.0 * f64::from(n) / 48_000.0).sin()) as f32)
            .collect();
        let reference = level(&ideal, 48_000.0, 15_000.0);

        let spur_db = 20.0 * (image / tone).log10();
        assert!(spur_db < -90.0, "18.9 kHz image is {spur_db:.1} dB re the 15 kHz tone");
        let passband_db = 20.0 * (tone / reference).log10();
        assert!(passband_db.abs() < 0.5, "15 kHz level is {passband_db:.2} dB off an ideal sine");
    }

    #[test]
    #[allow(clippy::cast_possible_truncation, reason = "a test signal")]
    fn render_is_flat_to_20_khz() {
        let (mut port, mut tx) = AudioPort::detached(1 << 20);
        for n in 0..88_200u32 {
            let s = (0.5 * (2.0 * PI * 20_000.0 * f64::from(n) / ENGINE_RATE).sin()) as f32;
            let _ = tx.push([s, s]);
        }
        let mut r = HostResampler::new(48_000.0, 512).expect("48 kHz ratio");
        let mut out = vec![[0.0f32; 2]; 86_400];
        for block in out.chunks_mut(128) {
            r.render(&mut port, block);
        }
        let left: Vec<f32> = out[24_000..72_000].iter().map(|f| f[0]).collect();
        let tone = level(&left, 48_000.0, 20_000.0);
        let ideal: Vec<f32> = (0..48_000u32)
            .map(|n| (0.5 * (2.0 * PI * 20_000.0 * f64::from(n) / 48_000.0).sin()) as f32)
            .collect();
        let reference = level(&ideal, 48_000.0, 20_000.0);

        let passband_db = 20.0 * (tone / reference).log10();
        assert!(passband_db.abs() < 0.5, "20 kHz level is {passband_db:.2} dB off an ideal sine");
    }

    #[test]
    #[allow(clippy::cast_possible_truncation, reason = "a test signal")]
    fn fractional_host_rate_is_converted() {
        const RATE: f64 = 47_999.5;
        let (mut port, mut tx) = AudioPort::detached(1 << 20);
        for n in 0..132_300u32 {
            let s = (0.5 * (2.0 * PI * 1_000.0 * f64::from(n) / ENGINE_RATE).sin()) as f32;
            let _ = tx.push([s, s]);
        }
        let mut r = HostResampler::new(RATE, 512).expect("fractional rate");
        assert!(r.delay_frames() > 0, "the sinc converter reports a delay");
        let mut out = vec![[0.0f32; 2]; 96_000];
        for block in out.chunks_mut(128) {
            r.render(&mut port, block);
        }
        let left: Vec<f32> = out[24_000..72_000].iter().map(|f| f[0]).collect();
        let tone = level(&left, RATE, 1_000.0);
        let ideal: Vec<f32> = (0..48_000u32)
            .map(|n| (0.5 * (2.0 * PI * 1_000.0 * f64::from(n) / RATE).sin()) as f32)
            .collect();
        let reference = level(&ideal, RATE, 1_000.0);

        let passband_db = 20.0 * (tone / reference).log10();
        assert!(passband_db.abs() < 0.5, "1 kHz level is {passband_db:.2} dB off an ideal sine");
    }

    #[test]
    #[allow(clippy::cast_precision_loss, reason = "frame counts of a few hundred")]
    fn the_converter_adds_under_5_ms_at_common_rates() {
        for rate in [48_000.0, 88_200.0, 96_000.0, 192_000.0] {
            let r = HostResampler::new(rate, 512).expect("host rate");
            let ms = (r.delay_frames() + r.lead_frames()) as f64 * 1000.0 / rate;
            assert!(ms < 5.0, "{rate} Hz: delay and lead add {ms:.2} ms");
        }
    }

    /// Runs `blocks` host blocks of `block` frames at `rate` on a port that is never short, and
    /// returns, before each render, the port's `consumed()` and the converter's stamp lead.
    fn stamp_trace(rate: f64, block: usize, blocks: usize) -> (Vec<u64>, Vec<u64>) {
        let (mut port, mut tx) = AudioPort::detached(1 << 20);
        for _ in 0..200_000 {
            let _ = tx.push([0.0, 0.0]);
        }
        let mut r = HostResampler::new(rate, block).expect("host rate");
        let mut out = vec![[0.0f32; 2]; block];
        let mut consumed = Vec::with_capacity(blocks);
        let mut lead = Vec::with_capacity(blocks);
        for _ in 0..blocks {
            let c = port.consumed();
            consumed.push(c);
            lead.push(r.stamp_lead(c));
            r.render(&mut port, &mut out);
        }
        (consumed, lead)
    }

    /// Stamp bases `consumed + lead`, from block `warm` on (the running maximum settles in a few blocks).
    fn bases(consumed: &[u64], lead: &[u64], warm: usize) -> Vec<i64> {
        consumed[warm..].iter().zip(&lead[warm..]).map(|(&c, &l)| (c + l) as i64).collect()
    }

    /// The stamp base runs ahead of what the host hears by exactly the lead the plugin reports,
    /// whatever blocks the host sends: built for one block size, run with others and with blocks
    /// that change every call.
    #[test]
    #[allow(clippy::cast_precision_loss, reason = "frame counts in a test")]
    fn the_stamps_run_the_reported_lead_ahead_with_any_blocks() {
        let varying = [512usize, 333, 179, 1, 64, 960, 7, 256];
        let cases: [(f64, usize, &[usize]); 9] = [
            (48_000.0, 512, &[128]),
            (48_000.0, 128, &[512]),
            (48_000.0, 960, &varying),
            (88_200.0, 512, &[128]),
            (88_200.0, 512, &[1]),
            (96_000.0, 4096, &[64]),
            (96_000.0, 1024, &varying),
            (47_999.5, 512, &varying),
            (44_100.5, 128, &[1, 2, 3]),
        ];
        for (rate, built, blocks) in cases {
            let (mut port, mut tx) = AudioPort::detached(1 << 20);
            for _ in 0..(1 << 20) - 1 {
                let _ = tx.push([0.0, 0.0]);
            }
            let mut r = HostResampler::new(rate, built).expect("host rate");
            let mut out = vec![[0.0f32; 2]; 960];
            let want = r.lead_frames() as f64 * ENGINE_RATE / rate;
            let (mut lo, mut hi) = (f64::MAX, f64::MIN);
            let mut host = 0usize;
            let mut i = 0usize;
            // Five seconds, well within the frames queued: the port is never short.
            while (host as f64) < 5.0 * rate {
                let block = blocks[i % blocks.len()];
                let c = port.consumed();
                let lead = r.stamp_lead(c);
                let ahead = (c + lead) as f64 - r.heard();
                lo = lo.min(ahead);
                hi = hi.max(ahead);
                r.render(&mut port, &mut out[..block]);
                host += block;
                i += 1;
            }
            assert!(
                lo >= want - 1.0 && hi <= want + 1.0,
                "{rate} Hz built for {built}, blocks {blocks:?}: stamps {lo:.1}..{hi:.1} ahead, reported {want:.1}"
            );
        }
    }

    #[test]
    fn stamp_base_steps_with_the_host_frames_at_48k() {
        let (consumed, lead) = stamp_trace(48_000.0, 128, 600);
        for w in bases(&consumed, &lead, 150).windows(2) {
            let step = w[1] - w[0];
            assert!((117..=119).contains(&step), "stamp base stepped by {step}, ideal 117.6");
        }
        let plain: Vec<i64> = consumed.iter().map(|&c| c as i64).collect();
        assert!(
            !plain.windows(2).all(|w| (117..=119).contains(&(w[1] - w[0]))),
            "plain consumed() steps in converter calls, which is the bug"
        );
    }

    #[test]
    #[allow(clippy::cast_precision_loss, reason = "frame counts in a test")]
    fn stamp_base_steps_with_the_host_frames_at_a_fractional_rate() {
        const RATE: f64 = 47_999.5;
        let (consumed, lead) = stamp_trace(RATE, 128, 600);
        let ideal = 128.0 * ENGINE_RATE / RATE;
        for w in bases(&consumed, &lead, 150).windows(2) {
            let step = (w[1] - w[0]) as f64;
            assert!((step - ideal).abs() <= 1.5, "stamp base stepped by {step}, ideal {ideal:.2}");
        }
    }

    #[test]
    fn an_underrun_never_moves_the_stamp_base_back() {
        const BLOCK: usize = 128;
        let (mut port, mut tx) = AudioPort::detached(1 << 20);
        let mut feed = |n: u32| {
            for _ in 0..n {
                let _ = tx.push([0.0, 0.0]);
            }
        };
        feed(20_000);
        let mut r = HostResampler::new(48_000.0, BLOCK).expect("48 kHz ratio");
        let mut out = vec![[0.0f32; 2]; BLOCK];
        let bound = u64::try_from(r.inner.input_frames_max()).expect("fits in u64") + 400;
        let mut base = Vec::new();
        let mut consumed = Vec::new();
        let mut leads = Vec::new();
        for block in 0..600 {
            if block == 300 {
                feed(20_000);
            }
            let c = port.consumed();
            let lead = r.stamp_lead(c);
            consumed.push(c);
            leads.push(lead);
            base.push(c + lead);
            r.render(&mut port, &mut out);
        }
        // Blocks 200..250 are inside the gap: the port has run dry and `consumed` does not move.
        assert_eq!(consumed[200], consumed[250], "the stretch must really be an underrun");
        assert!(base.windows(2).all(|w| w[1] >= w[0]), "the stamp base went backwards");
        // Fed again at block 300: within 150 blocks the lead is back to its normal bound.
        assert!(leads[450..].iter().all(|&l| l <= bound), "lead still out of bound after the gap");
    }

    #[test]
    fn a_new_port_restarts_the_stamp_state() {
        const BLOCK: usize = 128;
        let mut r = HostResampler::new(48_000.0, BLOCK).expect("48 kHz ratio");
        let bound = u64::try_from(r.inner.input_frames_max()).expect("fits in u64") + 400;
        let mut out = vec![[0.0f32; 2]; BLOCK];
        let (mut port, mut tx) = AudioPort::detached(1 << 20);
        for _ in 0..200_000 {
            let _ = tx.push([0.0, 0.0]);
        }
        for _ in 0..300 {
            let c = port.consumed();
            let _ = r.stamp_lead(c);
            r.render(&mut port, &mut out);
        }
        // A fresh engine port: `consumed()` starts again at 0.
        let (mut port2, mut tx2) = AudioPort::detached(1 << 20);
        for _ in 0..200_000 {
            let _ = tx2.push([0.0, 0.0]);
        }
        r.new_port();
        let mut leads = Vec::new();
        for _ in 0..300 {
            let c = port2.consumed();
            leads.push(r.stamp_lead(c));
            r.render(&mut port2, &mut out);
        }
        assert!(leads[150..].iter().all(|&l| l <= bound), "lead after the port switch: {:?}", leads.iter().max());
    }

    /// An offline export at 48 kHz, fed by a worker that pushes in small bursts, takes every frame:
    /// the converter's pulls wait for the worker, so the port never runs dry.
    #[test]
    #[allow(clippy::cast_precision_loss, reason = "a test signal")]
    fn an_offline_render_at_48k_from_a_slow_worker_has_no_underrun() {
        let (mut port, mut tx) = AudioPort::detached(64);
        port.set_offline(true);
        let worker = std::thread::spawn(move || {
            for burst in 0..125u32 {
                for i in 0..32u32 {
                    let frame = [((burst * 32 + i) as f32 * 0.05).sin() * 0.5, 0.25];
                    while tx.push(frame).is_err() {
                        if tx.is_abandoned() {
                            return;
                        }
                        std::thread::sleep(std::time::Duration::from_micros(50));
                    }
                }
                std::thread::sleep(std::time::Duration::from_micros(500));
            }
        });
        let mut r = HostResampler::new(48_000.0, 512).expect("48 kHz ratio");
        let mut out = vec![[0.0f32; 2]; 480];
        for _ in 0..4 {
            r.render(&mut port, &mut out);
        }
        assert_eq!(r.missing, 0, "the offline render waited for every engine frame: no pull came back short");
        assert!(out.iter().any(|f| f[0].abs() > 0.01), "the output carries the signal");
        drop(port);
        worker.join().expect("worker");
    }

    #[test]
    #[allow(clippy::cast_precision_loss, reason = "a test signal")]
    fn input_resampler_push_does_not_allocate() {
        let (mut port, _tx) = AudioPort::detached(1 << 16);
        let mut r = InputResampler::new(48_000.0, 512).expect("48 kHz input ratio");
        let block: Vec<[f32; 2]> = (0..480).map(|i| [(i as f32 * 0.05).sin(), 0.25]).collect();
        assert_no_alloc::assert_no_alloc(|| {
            for _ in 0..20 {
                r.push(&mut port, &block);
            }
        });
    }
}
