//! The window, its OpenGL context, and egui on top of it.
//!
//! A thin integration of our own instead of `EguiGlow`: we need egui's
//! repaint deadline (to sleep until something actually changes) and full
//! control of when frames are drawn.

use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

use glow::HasContext;
use glutin::config::{Config, ConfigTemplateBuilder, GlConfig};
use glutin::context::{ContextApi, ContextAttributesBuilder, NotCurrentGlContext, PossiblyCurrentContext, Version};
use glutin::display::{GetGlDisplay, GlDisplay};
use glutin::surface::{GlSurface, Surface, SwapInterval, WindowSurface};
use glutin_winit::{DisplayBuilder, GlWindow};
use raw_window_handle::HasWindowHandle;
use winit::event::WindowEvent;
use winit::event_loop::ActiveEventLoop;
use winit::window::{Window, WindowAttributes};

/// Fields drop in this order: the GL objects go before the window they
/// were made for, which is last.
pub struct Gfx {
    input: egui_winit::State,
    pub egui: egui::Context,
    pub painter: egui_glow::Painter,
    pub gl: Arc<glow::Context>,
    context: PossiblyCurrentContext,
    surface: Surface<WindowSurface>,
    /// For looking up GL functions (libmpv needs them).
    pub display: glutin::display::Display,
    /// Drawing in software (no GPU driver): video then takes the simple path.
    pub software: bool,
    pub window: Window,
}

/// What one frame of UI asked for.
pub struct FrameOutput {
    /// egui wants to be drawn again after this long (an animation, a
    /// tooltip delay); `Duration::MAX` means "only on input".
    pub repaint_after: Duration,
}

impl Gfx {
    pub fn new(event_loop: &ActiveEventLoop, attrs: WindowAttributes) -> Result<Gfx, String> {
        let template = ConfigTemplateBuilder::new().with_alpha_size(8).with_depth_size(0).with_stencil_size(0);
        let (window, config) = DisplayBuilder::new()
            .with_window_attributes(Some(attrs))
            .build(event_loop, template, pick_config)
            .map_err(|e| format!("no usable OpenGL configuration: {e}"))?;
        let window = window.ok_or("the window could not be created")?;
        let raw = window.window_handle().ok().map(|h| h.as_raw());
        let display = config.display();

        // Desktop GL 3.3 core, then GLES 3, then whatever the driver offers.
        let tries = [
            ContextAttributesBuilder::new().with_context_api(ContextApi::OpenGl(Some(Version::new(3, 3)))).build(raw),
            ContextAttributesBuilder::new().with_context_api(ContextApi::Gles(Some(Version::new(3, 0)))).build(raw),
            ContextAttributesBuilder::new().build(raw),
        ];
        // SAFETY: `raw` is the live window's handle.
        let context = tries
            .iter()
            .find_map(|a| unsafe { display.create_context(&config, a) }.ok())
            .ok_or("this graphics driver offers no OpenGL 3.3 or OpenGL ES 3.0. A graphics driver update may help.")?;
        let surface_attrs = window.build_surface_attributes(Default::default()).map_err(|e| e.to_string())?;
        // SAFETY: the surface is created for this window and dropped before it.
        let surface = unsafe { display.create_window_surface(&config, &surface_attrs) }.map_err(|e| e.to_string())?;
        let context = context.make_current(&surface).map_err(|e| e.to_string())?;
        // Vsync: frames are paced by the display, and idle costs nothing
        // because we only draw when something changed.
        if let Err(e) = surface.set_swap_interval(&context, SwapInterval::Wait(NonZeroU32::MIN)) {
            log::debug!("vsync unavailable: {e}");
        }
        // SAFETY: the context is current on this thread for the app's life.
        let gl = Arc::new(unsafe { glow::Context::from_loader_function_cstr(|s| display.get_proc_address(s)) });
        let display = display.clone();
        // SAFETY: plain state queries on the current context.
        let (version, renderer) = unsafe { (gl.get_parameter_string(glow::VERSION), gl.get_parameter_string(glow::RENDERER)) };
        log::info!("OpenGL {version} on {renderer}");
        let software =
            ["llvmpipe", "softpipe", "swiftshader", "software", "gdi generic"].iter().any(|n| renderer.to_lowercase().contains(n));
        let painter = egui_glow::Painter::new(gl.clone(), "", None, false)
            .map_err(|e| format!("OpenGL {version} on {renderer} cannot draw it ({e}). A graphics driver update may help."))?;

        let egui = egui::Context::default();
        // Inter for the controls and messages, before egui's own fonts and
        // the system's (for names in other scripts), which fill its gaps.
        egui.add_font(egui::epaint::text::FontInsert::new(
            "Inter",
            egui::FontData::from_static(include_bytes!("../../fonts/Inter/Inter-Regular.ttf")),
            vec![egui::epaint::text::InsertFontFamily {
                family: egui::FontFamily::Proportional,
                priority: egui::epaint::text::FontPriority::Highest,
            }],
        ));
        let input = egui_winit::State::new(
            egui.clone(),
            egui::ViewportId::ROOT,
            event_loop,
            Some(window.scale_factor() as f32),
            None,
            Some(painter.max_texture_side()),
        );
        Ok(Gfx { input, egui, painter, gl, context, surface, display, software, window })
    }

    pub fn max_texture_side(&self) -> u32 {
        self.painter.max_texture_side() as u32
    }

    /// Feed a window event to egui.  Says whether egui used it (a click on
    /// a button, typing in a field) and the app should ignore it, and
    /// whether egui needs a frame to show its effect.
    pub fn on_event(&mut self, event: &WindowEvent) -> egui_winit::EventResponse {
        if let WindowEvent::Resized(size) = event
            && let (Some(w), Some(h)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height))
        {
            self.surface.resize(&self.context, w, h);
        }
        self.input.on_window_event(&self.window, event)
    }

    /// After a window drag or resize the system swallows the button's
    /// release; tell egui, or it would think the button is still down.
    pub fn release_pointer(&mut self) {
        let pos = self.egui.input(|i| i.pointer.latest_pos()).unwrap_or_default();
        let modifiers = self.egui.input(|i| i.modifiers);
        self.input.egui_input_mut().events.push(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers,
        });
    }

    /// Run the UI and draw a frame.
    pub fn frame(&mut self, mut ui: impl FnMut(&mut egui::Ui)) -> FrameOutput {
        let raw = self.input.take_egui_input(&self.window);
        let out = self.egui.run_ui(raw, |u| ui(u));
        self.input.handle_platform_output(&self.window, out.platform_output);
        let repaint_after = out.viewport_output.get(&egui::ViewportId::ROOT).map_or(Duration::MAX, |v| v.repaint_delay);
        let size = self.window.inner_size();
        let prims = self.egui.tessellate(out.shapes, out.pixels_per_point);
        let mut delta = out.textures_delta;
        // SAFETY: drawing on the current context.
        unsafe {
            self.gl.disable(glow::SCISSOR_TEST);
            self.gl.viewport(0, 0, size.width as i32, size.height as i32);
            self.gl.clear_color(0.0, 0.0, 0.0, 1.0);
            self.gl.clear(glow::COLOR_BUFFER_BIT);
        }
        self.painter.paint_and_update_textures([size.width, size.height], out.pixels_per_point, &prims, &mut delta);
        // Let the window manager show the frame before we look busy again.
        self.window.pre_present_notify();
        if let Err(e) = self.surface.swap_buffers(&self.context) {
            log::warn!("swap_buffers failed: {e}");
        }
        FrameOutput { repaint_after }
    }
}

impl Drop for Gfx {
    fn drop(&mut self) {
        self.painter.destroy();
    }
}

/// Prefer a plain, non-multisampled config: we draw images, not geometry.
fn pick_config(configs: Box<dyn Iterator<Item = Config> + '_>) -> Config {
    configs.min_by_key(|c| c.num_samples()).expect("the display offered no OpenGL configuration")
}
