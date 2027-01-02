//! The CLAP wrapper with a host that passes fewer input buses than the instrument's layout declares
//! (main input and sidechain). nice-plug's wrapper does read the sidechain from past the end of
//! the host's bus array, which crashed the plugin in `process` (see `vendor/nice-plug/README.md`).

use std::ffi::{c_char, c_void};
use std::ptr;
use std::sync::Arc;

use clap_sys::audio_buffer::clap_audio_buffer;
use clap_sys::events::{clap_event_header, clap_input_events, clap_output_events};
use clap_sys::ext::render::{clap_plugin_render, CLAP_EXT_RENDER, CLAP_RENDER_OFFLINE, CLAP_RENDER_REALTIME};
use clap_sys::host::clap_host;
use clap_sys::plugin::clap_plugin;
use clap_sys::process::{CLAP_PROCESS_ERROR, clap_process};
use clap_sys::version::CLAP_VERSION;
use nice_plug::prelude::*;
use nice_plug::wrapper::clap::Wrapper;

use crate::kind::{Instrument, Kind as _};

const FRAMES: u32 = 64;

/// What the probe writes for the processing mode it sees.
const REALTIME: f32 = 0.25;
const OFFLINE: f32 = 0.75;

/// A stand-in plugin with the instrument's audio layouts. Its first output sample is the first
/// sidechain sample the wrapper hands it, so the test sees which sidechain it got, and the first of
/// its right channel is the processing mode.
#[derive(Default)]
struct Probe {
    params: Arc<ProbeParams>,
}

#[derive(Params, Default)]
struct ProbeParams {}

impl Plugin for Probe {
    const NAME: &'static str = "bus probe";
    const VENDOR: &'static str = "vxt tests";
    const URL: &'static str = "";
    const EMAIL: &'static str = "";
    const VERSION: &'static str = "0";
    const AUDIO_IO_LAYOUTS: &'static [AudioIOLayout] = Instrument::AUDIO_IO_LAYOUTS;
    type SysExMessage = ();
    type BackgroundTask = ();
    type Editor = ();

    fn params(&self) -> Arc<dyn Params> {
        self.params.clone()
    }

    fn process(
        &mut self,
        buffer: &mut Buffer,
        aux: &mut AuxiliaryBuffers,
        context: &mut impl ProcessContext<Self>,
    ) -> ProcessStatus {
        let side = aux.inputs.first_mut().map_or(f32::NAN, |b| b.as_slice()[0][0]);
        buffer.as_slice()[0][0] = side;
        buffer.as_slice()[1][0] = match context.process_mode() {
            ProcessMode::Realtime => REALTIME,
            ProcessMode::Buffered => f32::NAN,
            ProcessMode::Offline => OFFLINE,
        };
        ProcessStatus::Normal
    }
}

impl ClapPlugin for Probe {
    const CLAP_ID: &'static str = "dev.vxt.tests.bus-probe";
    const CLAP_DESCRIPTION: Option<&'static str> = None;
    const CLAP_MANUAL_URL: Option<&'static str> = None;
    const CLAP_SUPPORT_URL: Option<&'static str> = None;
    const CLAP_FEATURES: &'static [ClapFeature] = &[ClapFeature::Instrument];
}

/// The host the tests present: no extensions, and no-op callbacks.
fn test_host() -> clap_host {
    clap_host {
        clap_version: CLAP_VERSION,
        host_data: ptr::null_mut(),
        name: c"bus test".as_ptr(),
        vendor: c"vxt".as_ptr(),
        url: c"".as_ptr(),
        version: c"1".as_ptr(),
        get_extension: Some(host_get_extension),
        request_restart: Some(host_request),
        request_process: Some(host_request),
        request_callback: Some(host_request),
    }
}

unsafe extern "C" fn host_get_extension(_host: *const clap_host, _id: *const c_char) -> *const c_void {
    ptr::null()
}
unsafe extern "C" fn host_request(_host: *const clap_host) {}
unsafe extern "C" fn no_events(_list: *const clap_input_events) -> u32 {
    0
}
unsafe extern "C" fn no_event(_list: *const clap_input_events, _index: u32) -> *const clap_event_header {
    ptr::null()
}
unsafe extern "C" fn push_event(_list: *const clap_output_events, _event: *const clap_event_header) -> bool {
    true
}

/// One stereo bus whose every sample starts as `value`.
struct Bus {
    channels: [Vec<f32>; 2],
    ptrs: [*mut f32; 2],
}

impl Bus {
    fn filled(value: f32) -> Self {
        let mut channels = [vec![value; FRAMES as usize], vec![value; FRAMES as usize]];
        let ptrs = [channels[0].as_mut_ptr(), channels[1].as_mut_ptr()];
        Self { channels, ptrs }
    }

    fn buffer(&mut self) -> clap_audio_buffer {
        clap_audio_buffer {
            data32: self.ptrs.as_mut_ptr(),
            data64: ptr::null_mut(),
            channel_count: 2,
            latency: 0,
            constant_mask: 0,
        }
    }
}

/// Runs one block through a probe instance. The host's input array holds a silent main input and a
/// sidechain filled with `side`, and the first `inputs_passed` of the two are passed. Returns the
/// probe's first output sample: the first sidechain sample it was given.
fn first_sidechain_sample(inputs_passed: u32, side: f32) -> f32 {
    let host = test_host();
    let (mut main, mut sidechain, mut out) = (Bus::filled(0.0), Bus::filled(side), Bus::filled(0.0));
    let inputs = [main.buffer(), sidechain.buffer()];
    let mut output = out.buffer();
    let in_events = clap_input_events { ctx: ptr::null_mut(), size: Some(no_events), get: Some(no_event) };
    let out_events = clap_output_events { ctx: ptr::null_mut(), try_push: Some(push_event) };
    // SAFETY: a host's calls in the order CLAP requires, on one thread, with every pointer alive
    // until `destroy`; `destroy` releases the `Arc` that `into_raw` leaked.
    unsafe {
        let wrapper = Wrapper::<Probe>::new(&raw const host);
        let plugin: *const clap_plugin = (*Arc::into_raw(wrapper)).clap_plugin.as_ptr();
        let p = &*plugin;
        assert!(p.init.unwrap()(plugin), "init");
        assert!(p.activate.unwrap()(plugin, 48_000.0, 1, FRAMES), "activate");
        assert!(p.start_processing.unwrap()(plugin), "start_processing");
        let call = clap_process {
            steady_time: 0,
            frames_count: FRAMES,
            transport: ptr::null(),
            audio_inputs: inputs.as_ptr(),
            audio_outputs: &raw mut output,
            audio_inputs_count: inputs_passed,
            audio_outputs_count: 1,
            in_events: &raw const in_events,
            out_events: &raw const out_events,
        };
        assert_ne!(p.process.unwrap()(plugin, &raw const call), CLAP_PROCESS_ERROR, "process");
        p.stop_processing.unwrap()(plugin);
        p.deactivate.unwrap()(plugin);
        p.destroy.unwrap()(plugin);
    }
    out.channels[0][0]
}

#[test]
fn a_host_that_passes_only_the_main_input_gives_a_silent_sidechain() {
    // The sidechain bus sits right after the main input in the host's array but is not passed: the
    // wrapper must not read it.
    assert_eq!(first_sidechain_sample(1, 1000.0), 0.0);
}

#[test]
fn a_host_that_passes_both_inputs_gives_the_sidechain() {
    assert_eq!(first_sidechain_sample(2, 0.25), 0.25);
}

/// Runs one block through an active probe instance, with every input bus given and one output bus.
/// Returns the processing mode the probe saw.
///
/// # Safety
/// `plugin` must be an activated instance that is processing, and the buffers must stay alive for
/// the call.
unsafe fn run_block(plugin: *const clap_plugin, inputs: &mut [clap_audio_buffer], output: &mut clap_audio_buffer) -> f32 {
    let in_events = clap_input_events { ctx: ptr::null_mut(), size: Some(no_events), get: Some(no_event) };
    let out_events = clap_output_events { ctx: ptr::null_mut(), try_push: Some(push_event) };
    let call = clap_process {
        steady_time: 0,
        frames_count: FRAMES,
        transport: ptr::null(),
        audio_inputs: inputs.as_ptr(),
        audio_outputs: output,
        audio_inputs_count: u32::try_from(inputs.len()).expect("a few buses"),
        audio_outputs_count: 1,
        in_events: &raw const in_events,
        out_events: &raw const out_events,
    };
    // SAFETY: the caller guarantees an active instance and live buffers (see above).
    let status = unsafe { (*plugin).process.unwrap()(plugin, &raw const call) };
    assert_ne!(status, CLAP_PROCESS_ERROR, "process");
    // SAFETY: the output bus has two channels of `FRAMES` samples, alive for the call.
    unsafe { **output.data32.add(1) }
}

#[test]
fn the_plugin_sees_the_render_mode_the_host_sets_without_a_new_activation() {
    let host = test_host();
    let (mut main, mut sidechain, mut out) = (Bus::filled(0.0), Bus::filled(0.0), Bus::filled(0.0));
    let mut inputs = [main.buffer(), sidechain.buffer()];
    let mut output = out.buffer();
    // SAFETY: the same host calls, in the same order, as `first_sidechain_sample`: one instance on
    // one thread, every pointer alive until `destroy`, which releases the `Arc` that `into_raw` leaked.
    unsafe {
        let wrapper = Wrapper::<Probe>::new(&raw const host);
        let plugin: *const clap_plugin = (*Arc::into_raw(wrapper)).clap_plugin.as_ptr();
        let p = &*plugin;
        assert!(p.init.unwrap()(plugin), "init");
        assert!(p.activate.unwrap()(plugin, 48_000.0, 1, FRAMES), "activate");
        assert!(p.start_processing.unwrap()(plugin), "start_processing");

        assert_eq!(run_block(plugin, &mut inputs, &mut output), REALTIME, "a new instance renders in realtime");

        let render = p.get_extension.unwrap()(plugin, CLAP_EXT_RENDER.as_ptr()).cast::<clap_plugin_render>();
        assert!(!render.is_null(), "the render extension is offered");
        assert!((*render).set.unwrap()(plugin, CLAP_RENDER_OFFLINE), "the host sets offline");
        assert_eq!(run_block(plugin, &mut inputs, &mut output), OFFLINE, "the next block is offline");

        assert!((*render).set.unwrap()(plugin, CLAP_RENDER_REALTIME), "the host sets realtime again");
        assert_eq!(run_block(plugin, &mut inputs, &mut output), REALTIME, "and realtime again");

        p.stop_processing.unwrap()(plugin);
        p.deactivate.unwrap()(plugin);
        p.destroy.unwrap()(plugin);
    }
}
