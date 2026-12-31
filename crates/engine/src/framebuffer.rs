//! Where the emulated display's pixels sit in VRAM. The machine tests and the `poc` tool render the
//! display chip through this window.

/// Description of the emulated display: a window of VRAM read through the palette.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Framebuffer {
    /// VRAM offset of the first pixel.
    pub base: usize,
    /// Bytes between the starts of consecutive rows.
    pub stride: usize,
    /// Pixels per row.
    pub width: usize,
    /// Rows.
    pub height: usize,
}

impl Default for Framebuffer {
    fn default() -> Self {
        Self { base: 0, stride: 320, width: 320, height: 240 }
    }
}

impl Framebuffer {
    /// Pixels in one frame.
    #[must_use]
    pub const fn pixels(&self) -> usize {
        self.width * self.height
    }
}
