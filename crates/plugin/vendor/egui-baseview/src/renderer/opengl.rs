use egui_glow::PainterError;
use thiserror::Error;

pub mod renderer;

#[derive(Error, Debug)]
pub enum OpenGlError {
    #[error("Failed to get baseview's GL context")]
    NoContext,
    #[error("OpenGL {0}.{1} is too old")]
    TooOld(u32, u32),
    #[error("Error occured when initializing painter: \n {0}")]
    CreatePainter(PainterError),
    #[error("{0}")]
    Baseview(#[from] baseview::Error),
}
