use baseview::{PhySize, Window};
use egui::FullOutput;
use egui_glow::Painter;
use std::mem::ManuallyDrop;
use std::sync::Arc;

use super::OpenGlError;

#[derive(Debug, Clone)]
pub struct GraphicsConfig {
    /// Controls whether to apply dithering to minimize banding artifacts.
    ///
    /// Dithering assumes an sRGB output and thus will apply noise to any input value that lies between
    /// two 8bit values after applying the sRGB OETF function, i.e. if it's not a whole 8bit value in "gamma space".
    /// This means that only inputs from texture interpolation and vertex colors should be affected in practice.
    ///
    /// Defaults to true.
    pub dithering: bool,

    /// Needed for cross compiling for VirtualBox VMSVGA driver with OpenGL ES 2.0 and OpenGL 2.1 which doesn't support SRGB texture.
    /// See <https://github.com/emilk/egui/pull/1993>.
    ///
    /// For OpenGL ES 2.0: set this to [`egui_glow::ShaderVersion::Es100`] to solve blank texture problem (by using the "fallback shader").
    pub shader_version: Option<egui_glow::ShaderVersion>,
}

impl Default for GraphicsConfig {
    fn default() -> Self {
        Self {
            shader_version: None,
            dithering: true,
        }
    }
}

/// Ask the driver to run the GL calls on the calling thread. vxt-plugin.
///
/// NVIDIA's Windows driver hands them to a thread of its own, which then spins between frames and
/// takes a whole core for a small window. Synchronous debug output needs each call to finish before
/// it returns, so the driver stops using that thread. This is a side effect NVIDIA does not promise;
/// without it nothing changes but the CPU time. No debug callback is set, so nothing is reported.
#[cfg(target_os = "windows")]
fn keep_driver_on_this_thread(gl: &egui_glow::glow::Context) {
    use egui_glow::glow::{HasContext as _, DEBUG_OUTPUT, DEBUG_OUTPUT_SYNCHRONOUS};
    if gl.supports_debug() {
        // SAFETY: the context is current, and it has both capabilities when it supports debug output.
        unsafe {
            gl.enable(DEBUG_OUTPUT);
            gl.enable(DEBUG_OUTPUT_SYNCHRONOUS);
        }
    }
}

pub struct Renderer {
    glow_context: Arc<egui_glow::glow::Context>,
    /// Dropped by hand in `Drop`, and only after `destroy` ran in this renderer's own context.
    painter: ManuallyDrop<Painter>,
    destroyed: bool,
}

impl Renderer {
    pub fn new(window: &Window, config: GraphicsConfig) -> Result<Self, OpenGlError> {
        let context = window.gl_context().ok_or(OpenGlError::NoContext)?;
        unsafe {
            context.make_current();
        }

        #[allow(clippy::arc_with_non_send_sync)]
        let glow_context = Arc::new(unsafe {
            egui_glow::glow::Context::from_loader_function(|s| context.get_proc_address(s))
        });
        #[cfg(target_os = "windows")]
        keep_driver_on_this_thread(&glow_context);

        let painter = egui_glow::Painter::new(
            Arc::clone(&glow_context),
            "",
            config.shader_version,
            config.dithering,
        )
        .map_err(OpenGlError::CreatePainter)?;

        unsafe {
            context.make_not_current();
        }

        Ok(Self {
            glow_context,
            painter: ManuallyDrop::new(painter),
            destroyed: false,
        })
    }

    /// Delete the painter's GL objects, made current in baseview's context and restored after.
    /// Called from the window's `WillClose`, while that context still exists. Patched in by
    /// vxt-plugin (see crates/plugin/README.md).
    pub fn destroy(&mut self, window: &Window) {
        if self.destroyed {
            return;
        }
        if let Some(context) = window.gl_context() {
            unsafe {
                context.make_current();
                self.painter.destroy();
                context.make_not_current();
            }
        }
        self.destroyed = true;
    }

    pub fn max_texture_side(&self) -> usize {
        self.painter.max_texture_side()
    }

    pub fn render(
        &mut self,
        window: &Window,
        bg_color: egui::Rgba,
        physical_size: PhySize,
        pixels_per_point: f32,
        egui_ctx: &mut egui::Context,
        full_output: &mut FullOutput,
    ) {
        let PhySize {
            width: canvas_width,
            height: canvas_height,
        } = physical_size;

        let shapes = std::mem::take(&mut full_output.shapes);
        let textures_delta = &mut full_output.textures_delta;

        let context = window
            .gl_context()
            .expect("failed to get baseview gl context");
        unsafe {
            context.make_current();
        }

        unsafe {
            use egui_glow::glow::HasContext as _;
            self.glow_context
                .clear_color(bg_color.r(), bg_color.g(), bg_color.b(), bg_color.a());
            self.glow_context.clear(egui_glow::glow::COLOR_BUFFER_BIT);
        }

        for (id, image_deltas) in textures_delta.set.drain() {
            for image_delta in image_deltas {
                self.painter.set_texture(id, &image_delta);
            }
        }

        let clipped_primitives = egui_ctx.tessellate(shapes, pixels_per_point);
        let dimensions: [u32; 2] = [canvas_width, canvas_height];

        self.painter
            .paint_primitives(dimensions, pixels_per_point, &clipped_primitives);

        for id in textures_delta.free.drain() {
            self.painter.free_texture(id);
        }

        unsafe {
            context.swap_buffers();
            context.make_not_current();
        }
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        if self.destroyed {
            // SAFETY: `painter` is not used again, and `destroy` already ran in its context.
            unsafe { ManuallyDrop::drop(&mut self.painter) };
        }
        // Otherwise `destroy` never ran (the window was dropped without `WillClose`). Dropping the
        // painter here would issue GL deletes on whatever context the host has current, which can
        // be the host's own objects, so its objects are leaked instead. They are freed with the
        // NSOpenGLContext.
    }
}
