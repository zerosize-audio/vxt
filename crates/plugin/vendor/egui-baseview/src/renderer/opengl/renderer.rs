use super::OpenGlError;
use baseview::WindowContext;
use baseview::dpi::PhysicalSize;
use baseview::gl::{GlConfig, GlContext};
use egui::FullOutput;
use egui_glow::Painter;
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq)]
pub struct GraphicsConfig {
    pub gl_config: GlConfig,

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
            gl_config: GlConfig::default(),
            shader_version: None,
            dithering: true,
        }
    }
}

/// Our OpenGL context, current until this is dropped. On macOS the one that was current before comes back:
/// it is the host's when the host draws with OpenGL too, as VCV Rack does, and baseview would leave none.
struct Current<'a> {
    context: &'a GlContext,
    #[cfg(target_os = "macos")]
    before: *mut std::ffi::c_void,
}

#[cfg(target_os = "macos")]
#[link(name = "OpenGL", kind = "framework")]
unsafe extern "C" {
    fn CGLGetCurrentContext() -> *mut std::ffi::c_void;
    fn CGLSetCurrentContext(context: *mut std::ffi::c_void) -> i32;
}

impl<'a> Current<'a> {
    fn new(context: &'a GlContext) -> Result<Self, baseview::Error> {
        #[cfg(target_os = "macos")]
        let before = unsafe { CGLGetCurrentContext() };
        unsafe { context.make_current()? };
        Ok(Self {
            context,
            #[cfg(target_os = "macos")]
            before,
        })
    }
}

impl Drop for Current<'_> {
    fn drop(&mut self) {
        unsafe {
            let _ = self.context.make_not_current();
            #[cfg(target_os = "macos")]
            CGLSetCurrentContext(self.before);
        }
    }
}

/// Ask the driver to run the GL calls on the calling thread.
///
/// NVIDIA's Windows driver hands them to a thread of its own, which then spins between frames and
/// takes a whole core for a small window. Synchronous debug output needs each call to finish before
/// it returns, so the driver stops using that thread. This is a side effect NVIDIA does not promise;
/// without it nothing changes but the CPU time. No debug callback is set, so nothing is reported.
#[cfg(target_os = "windows")]
fn keep_driver_on_this_thread(gl: &egui_glow::glow::Context) {
    use egui_glow::glow::{DEBUG_OUTPUT, DEBUG_OUTPUT_SYNCHRONOUS, HasContext as _};
    if gl.supports_debug() {
        // SAFETY: the context is current, and it has both capabilities when it supports debug output.
        unsafe {
            gl.enable(DEBUG_OUTPUT);
            gl.enable(DEBUG_OUTPUT_SYNCHRONOUS);
        }
    }
}

pub struct Renderer {
    pub glow_context: Arc<egui_glow::glow::Context>,
    painter: Painter,
    /// Kept for `drop`, which deletes the painter's objects in it.
    context: GlContext,
}

impl Renderer {
    pub fn new(window: WindowContext, config: GraphicsConfig) -> Result<Self, OpenGlError> {
        let context = window.gl_context().ok_or(OpenGlError::NoContext)?;
        let current = Current::new(&context)?;

        let glow_context = Arc::new(unsafe {
            egui_glow::glow::Context::from_loader_function_cstr(|s| context.get_proc_address(s))
        });

        // Without a graphics driver Windows has only its own OpenGL 1.1, which has no shaders. The painter
        // would call functions that are not there.
        {
            use egui_glow::glow::HasContext as _;
            let version = glow_context.version();
            if version.major < 2 {
                return Err(OpenGlError::TooOld(version.major, version.minor));
            }
        }
        #[cfg(target_os = "windows")]
        keep_driver_on_this_thread(&glow_context);

        let painter = egui_glow::Painter::new(
            Arc::clone(&glow_context),
            "",
            config.shader_version,
            config.dithering,
        )
        .map_err(OpenGlError::CreatePainter)?;

        drop(current);

        Ok(Self {
            glow_context,
            painter,
            context,
        })
    }

    pub fn max_texture_side(&self) -> usize {
        self.painter.max_texture_side()
    }

    pub fn render(
        &mut self,
        window: &WindowContext,
        clear_color: egui::Rgba,
        physical_size: PhysicalSize<u32>,
        pixels_per_point: f32,
        egui_ctx: &mut egui::Context,
        full_output: &mut FullOutput,
    ) -> Result<(), OpenGlError> {
        let PhysicalSize {
            width: canvas_width,
            height: canvas_height,
        } = physical_size;

        let context = window.gl_context().ok_or(OpenGlError::NoContext)?;
        let _current = Current::new(&context)?;

        let shapes = std::mem::take(&mut full_output.shapes);
        let textures_delta = &mut full_output.textures_delta;

        unsafe {
            use egui_glow::glow::HasContext as _;
            self.glow_context.clear_color(
                clear_color.r(),
                clear_color.g(),
                clear_color.b(),
                clear_color.a(),
            );
            self.glow_context.clear(egui_glow::glow::COLOR_BUFFER_BIT);
        }

        #[expect(clippy::iter_over_hash_type)] // Order doesn't matter here
        for (id, image_deltas) in textures_delta.set.drain() {
            for image_delta in image_deltas {
                self.painter.set_texture(id, &image_delta);
            }
        }

        let clipped_primitives = egui_ctx.tessellate(shapes, pixels_per_point);
        let dimensions: [u32; 2] = [canvas_width, canvas_height];

        self.painter
            .paint_primitives(dimensions, pixels_per_point, &clipped_primitives);

        #[expect(clippy::iter_over_hash_type)] // Order doesn't matter here
        for id in textures_delta.free.drain() {
            self.painter.free_texture(id);
        }

        context.swap_buffers()?;
        Ok(())
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        // In our own context: with the host's current, this would delete the host's objects. If ours is
        // gone, so are its objects.
        if let Ok(_current) = Current::new(&self.context) {
            self.painter.destroy();
        }
    }
}
