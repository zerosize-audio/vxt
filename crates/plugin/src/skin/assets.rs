//! The editor's embedded fonts.

/// `JetBrains Mono` Medium, for the live readouts. Its licence is in `assets/fonts`.
pub const JETBRAINS_MONO: &[u8] = include_bytes!("../../assets/fonts/JetBrainsMono-Medium.ttf");
/// Roboto Condensed Regular and Bold: the loading screen's text.
pub const ROBOTO_CONDENSED: &[u8] = include_bytes!("../../assets/fonts/RobotoCondensed-Regular.ttf");
pub const ROBOTO_CONDENSED_BOLD: &[u8] = include_bytes!("../../assets/fonts/RobotoCondensed-Bold.ttf");
