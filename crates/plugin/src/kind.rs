//! The two plugins this crate exports: the instrument and the audio effect. Both run the same
//! emulator, so one generic plugin struct serves them and a [`Kind`] supplies what differs, which
//! is the identity a host lists them by, the audio layouts they offer and the V-Card a new
//! instance starts on.

use std::num::NonZeroU32;

use nice_plug::prelude::{AudioIOLayout, ClapFeature, PortNames, Vst3SubCategory, new_nonzero_u32};
use vxt_engine::CardMode;

/// What sets one exported plugin apart from the other.
pub trait Kind: Send + Sync + 'static {
    /// The name the host lists the plugin by.
    const NAME: &'static str;
    /// The CLAP plugin id.
    const CLAP_ID: &'static str;
    /// The CLAP feature tags, which hosts use to file the plugin.
    const CLAP_FEATURES: &'static [ClapFeature];
    /// The VST3 class id; it must differ between kinds, or a host sees one plugin.
    const VST3_CLASS_ID: [u8; 16];
    /// The VST3 subcategories, which hosts use to file the plugin.
    const VST3_SUBCATEGORIES: &'static [Vst3SubCategory];
    /// The audio layouts the plugin offers the host.
    const AUDIO_IO_LAYOUTS: &'static [AudioIOLayout];
    /// The V-Card a new instance starts on. A saved `card` field takes precedence.
    const START_CARD: CardMode;
}

/// The instrument: plays the V-Synth, with the host's audio optionally routed to its input.
pub struct Instrument;

impl Kind for Instrument {
    const NAME: &'static str = "VXT Emulator";
    const CLAP_ID: &'static str = "dev.vxt.emulator";
    const CLAP_FEATURES: &'static [ClapFeature] =
        &[ClapFeature::Instrument, ClapFeature::Synthesizer, ClapFeature::Stereo];
    const VST3_CLASS_ID: [u8; 16] = *b"VXTEmulatorXT001";
    const VST3_SUBCATEGORIES: &'static [Vst3SubCategory] = &[Vst3SubCategory::Instrument, Vst3SubCategory::Synth];
    // The sidechain layout keeps a main input. In nice-plug's VST3 `set_bus_arrangements` the
    // `aux_input_start_idx` check is inverted. With a main input it checks the main bus twice and
    // never the aux bus, so a stereo main plus a mono sidechain matches layout 0 and nice-plug
    // zero-pads the aux: the mono sidechain reaches the left channel only. Without a main input
    // it would read past the host's bus array.
    const AUDIO_IO_LAYOUTS: &'static [AudioIOLayout] = &[
        AudioIOLayout {
            main_input_channels: NonZeroU32::new(2),
            main_output_channels: NonZeroU32::new(2),
            aux_input_ports: &[new_nonzero_u32(2)],
            names: PortNames { aux_inputs: &["Sidechain"], ..PortNames::const_default() },
            ..AudioIOLayout::const_default()
        },
        AudioIOLayout {
            main_input_channels: NonZeroU32::new(2),
            main_output_channels: NonZeroU32::new(2),
            ..AudioIOLayout::const_default()
        },
        AudioIOLayout {
            main_input_channels: None,
            main_output_channels: NonZeroU32::new(2),
            ..AudioIOLayout::const_default()
        },
    ];
    const START_CARD: CardMode = CardMode::VSynth;
}

/// The audio effect: sits on an audio track, takes MIDI, and starts on the VC-2 vocoder.
pub struct Effect;

impl Kind for Effect {
    const NAME: &'static str = "VXT Emulator FX";
    const CLAP_ID: &'static str = "dev.vxt.emulator.fx";
    const CLAP_FEATURES: &'static [ClapFeature] = &[ClapFeature::AudioEffect, ClapFeature::Stereo];
    const VST3_CLASS_ID: [u8; 16] = *b"VXTEmulatorFX001";
    const VST3_SUBCATEGORIES: &'static [Vst3SubCategory] = &[Vst3SubCategory::Fx];
    const AUDIO_IO_LAYOUTS: &'static [AudioIOLayout] = &[AudioIOLayout {
        main_input_channels: NonZeroU32::new(2),
        main_output_channels: NonZeroU32::new(2),
        ..AudioIOLayout::const_default()
    }];
    const START_CARD: CardMode = CardMode::Vc2;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_instrument_keeps_its_identity() {
        assert_eq!(Instrument::NAME, "VXT Emulator");
        assert_eq!(Instrument::CLAP_ID, "dev.vxt.emulator");
        assert_eq!(&Instrument::VST3_CLASS_ID, b"VXTEmulatorXT001");
        assert_eq!(
            Instrument::CLAP_FEATURES,
            &[ClapFeature::Instrument, ClapFeature::Synthesizer, ClapFeature::Stereo]
        );
        assert_eq!(Instrument::VST3_SUBCATEGORIES, &[Vst3SubCategory::Instrument, Vst3SubCategory::Synth]);
        assert_eq!(Instrument::START_CARD, CardMode::VSynth);
        let layouts = Instrument::AUDIO_IO_LAYOUTS;
        assert_eq!(layouts.len(), 3);
        assert_eq!(layouts[0].main_input_channels, NonZeroU32::new(2));
        assert_eq!(layouts[0].aux_input_ports, &[new_nonzero_u32(2)]);
        assert_eq!(layouts[0].names.aux_inputs, &["Sidechain"]);
        assert_eq!(layouts[1].main_input_channels, NonZeroU32::new(2));
        assert!(layouts[1].aux_input_ports.is_empty());
        assert_eq!(layouts[2].main_input_channels, None);
        assert!(layouts[2].aux_input_ports.is_empty());
        assert!(layouts.iter().all(|l| l.main_output_channels == NonZeroU32::new(2)));
    }

    #[test]
    fn the_effect_has_its_own_identity() {
        assert_eq!(Effect::NAME, "VXT Emulator FX");
        assert_eq!(Effect::CLAP_ID, "dev.vxt.emulator.fx");
        assert_eq!(&Effect::VST3_CLASS_ID, b"VXTEmulatorFX001");
        assert_eq!(Effect::CLAP_FEATURES, &[ClapFeature::AudioEffect, ClapFeature::Stereo]);
        assert_eq!(Effect::VST3_SUBCATEGORIES, &[Vst3SubCategory::Fx]);
        assert_eq!(Effect::START_CARD, CardMode::Vc2);
        assert_eq!(Effect::AUDIO_IO_LAYOUTS.len(), 1);
        assert_eq!(Effect::AUDIO_IO_LAYOUTS[0].main_input_channels, NonZeroU32::new(2));
    }
}
