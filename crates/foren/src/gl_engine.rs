//! Headless EGL/OpenGL ES 3 rendering backend.
//!
//! This module owns an off-screen EGL pbuffer surface and an OpenGL ES 3
//! context that can render WebGL frames without a window system. It is used by
//! the JS worker thread (the thread that owns the [`GlContext`] for its whole
//! lifetime) to execute WebGL draw calls and read the result back as RGBA8
//! pixels for the UI to upload as a texture.
//!
//! Platform support:
//! - Linux: real implementation using dynamically loaded `libEGL` (Mesa
//!   surfaceless platform preferred, default display as fallback).
//! - Everywhere else (including desktop Windows/macOS): compiles, but
//!   [`GlContext::new`] and friends return an "unsupported" error. Desktop
//!   Windows will use ANGLE later.
//!
//! Threading: EGL contexts and pbuffer surfaces are thread-affine. Create,
//! use and drop a [`GlContext`] on the same thread (the type is intentionally
//! not `Send`). Multiple contexts can exist on one thread or across worker
//! threads; each context has its own EGL context (no sharing) and the
//! per-display init/terminate lifecycle is reference counted process-wide.
//! Methods that need GL temporarily make their context current and restore
//! whichever context was current before; raw [`GlContext::gl`] commands should
//! be preceded by [`GlContext::make_current`] when multiple contexts exist on
//! the same thread.
//!
//! Mesa can be forced onto the software `llvmpipe` renderer for fallback
//! testing by launching with `LIBGL_ALWAYS_SOFTWARE=1`; on the desktop GPU the
//! surfaceless platform normally picks the hardware driver (for example
//! `radeonsi`) automatically.

pub use glow;

use std::marker::PhantomData;

/// Largest edge length accepted for a pbuffer / readback, in pixels. Larger
/// requests are clamped to this so a hostile page cannot ask for an unbounded
/// off-screen surface.
pub const MAX_DIMENSION: u32 = 4096;

/// Capability snapshot queried from the current OpenGL ES 3 context.
///
/// Exposed so the WebGL bridge and wgpu/egui can see the real driver limits
/// (hardware radeonsi or llvmpipe software rendering) instead of guessing.
#[derive(Clone, Debug, PartialEq)]
#[allow(dead_code)] // diagnostics API exercised by the gl_engine tests
pub struct GlCapabilities {
    pub vendor: String,
    pub renderer: String,
    pub version: String,
    pub glsl_version: String,
    /// Space-separated `GL_EXTENSIONS` string.
    pub extensions: String,
    pub max_texture_size: i32,
    pub max_cube_map_texture_size: i32,
    pub max_renderbuffer_size: i32,
    pub max_3d_texture_size: i32,
    pub max_array_texture_layers: i32,
    pub max_texture_image_units: i32,
    pub max_vertex_texture_image_units: i32,
    pub max_combined_texture_image_units: i32,
    pub max_vertex_attribs: i32,
    pub max_vertex_uniform_vectors: i32,
    pub max_fragment_uniform_vectors: i32,
    pub max_varying_vectors: i32,
    pub max_vertex_uniform_components: i32,
    pub max_fragment_uniform_components: i32,
    pub max_vertex_output_components: i32,
    pub max_fragment_input_components: i32,
    pub max_vertex_uniform_blocks: i32,
    pub max_fragment_uniform_blocks: i32,
    pub max_uniform_buffer_bindings: i32,
    pub max_uniform_block_size: i32,
    pub uniform_buffer_offset_alignment: i32,
    pub max_viewport_dims: [i32; 2],
    pub max_draw_buffers: i32,
    pub max_color_attachments: i32,
    pub max_samples: i32,
    pub max_elements_vertices: i32,
    pub max_elements_indices: i32,
    pub max_texture_lod_bias: f32,
    pub aliased_line_width_range: [f32; 2],
    pub aliased_point_size_range: [f32; 2],
    /// OpenGL ES 3 has vertex array objects in core.
    pub supports_vertex_array_objects: bool,
    /// OpenGL ES 3 has instanced draw calls / vertex attrib divisors in core.
    pub supports_instancing: bool,
    /// Uniform buffer objects are usable (bindings and block size > 0).
    pub supports_uniform_buffers: bool,
    /// `GL_EXT_clip_control` is advertised (not core in GLES 3.0).
    pub supports_clip_control: bool,
}

impl Default for GlCapabilities {
    fn default() -> Self {
        Self {
            vendor: String::new(),
            renderer: String::new(),
            version: String::new(),
            glsl_version: String::new(),
            extensions: String::new(),
            max_texture_size: 0,
            max_cube_map_texture_size: 0,
            max_renderbuffer_size: 0,
            max_3d_texture_size: 0,
            max_array_texture_layers: 0,
            max_texture_image_units: 0,
            max_vertex_texture_image_units: 0,
            max_combined_texture_image_units: 0,
            max_vertex_attribs: 0,
            max_vertex_uniform_vectors: 0,
            max_fragment_uniform_vectors: 0,
            max_varying_vectors: 0,
            max_vertex_uniform_components: 0,
            max_fragment_uniform_components: 0,
            max_vertex_output_components: 0,
            max_fragment_input_components: 0,
            max_vertex_uniform_blocks: 0,
            max_fragment_uniform_blocks: 0,
            max_uniform_buffer_bindings: 0,
            max_uniform_block_size: 0,
            uniform_buffer_offset_alignment: 0,
            max_viewport_dims: [0, 0],
            max_draw_buffers: 0,
            max_color_attachments: 0,
            max_samples: 0,
            max_elements_vertices: 0,
            max_elements_indices: 0,
            max_texture_lod_bias: 0.0,
            aliased_line_width_range: [0.0, 0.0],
            aliased_point_size_range: [0.0, 0.0],
            supports_vertex_array_objects: false,
            supports_instancing: false,
            supports_uniform_buffers: false,
            supports_clip_control: false,
        }
    }
}

#[allow(dead_code)] // diagnostics API exercised by the gl_engine tests
impl GlCapabilities {
    /// Shorthand for the GLSL ES version string.
    pub fn glsl(&self) -> &str {
        &self.glsl_version
    }

    /// True when `GL_EXTENSIONS` advertises the given extension token.
    pub fn has_extension(&self, name: &str) -> bool {
        self.extensions.split_whitespace().any(|ext| ext == name)
    }
}

/// Wrapper around the platform EGL/GLES3 context.
pub struct GlContext {
    inner: platform::GlContext,
    /// EGL is thread-affine; make sure the handle can never be moved to
    /// another thread by accident.
    _thread_affine: PhantomData<*mut ()>,
}

impl GlContext {
    /// Create a headless OpenGL ES 3 context backed by an EGL pbuffer.
    ///
    /// Starts at 1x1; call [`resize`](Self::resize) before rendering a real
    /// canvas. Must be called on the thread that will own the context.
    pub fn new() -> Result<Self, String> {
        platform::GlContext::new().map(|inner| Self {
            inner,
            _thread_affine: PhantomData,
        })
    }

    /// Resize the pbuffer backing store (clamped to `1..=min(4096, driver max)`),
    /// make the new surface current for this context, and set the GL viewport.
    ///
    /// If another context was current on this thread, it is restored as current
    /// after the resize; the resized context stays current only when it already
    /// was current.
    pub fn resize(&mut self, width: u32, height: u32) -> Result<(), String> {
        self.inner.resize(width, height)
    }

    /// Current drawing size in pixels (surface width, height).
    pub fn drawing_size(&self) -> (u32, u32) {
        self.inner.drawing_size()
    }

#[allow(dead_code)] // diagnostics/test API, exercised by the gl_engine tests
    /// Largest pbuffer edge sizes this context accepts (after EGL config and
    /// [`MAX_DIMENSION`] clamping).
    pub fn max_drawing_size(&self) -> (u32, u32) {
        self.inner.max_drawing_size()
    }

    /// Read the current frame back as RGBA8, top-left origin (rows flipped
    /// from GL's bottom-left convention). Returns `(width, height, pixels)`.
    pub fn read_pixels_rgba(&mut self) -> Result<(u32, u32, Vec<u8>), String> {
        self.inner.read_pixels_rgba()
    }

#[allow(dead_code)] // WebGL/diagnostic API exercised by the gl_engine tests
    /// Read a sub-rectangle of the current read framebuffer as RGBA8.
    ///
    /// `x`/`y` use GL's bottom-left origin; returned rows are flipped to the
    /// same top-left origin as [`read_pixels_rgba`](Self::read_pixels_rgba).
    /// The rectangle must lie inside the current drawing size.
    pub fn read_pixels_rgba_region(
        &mut self,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
    ) -> Result<Vec<u8>, String> {
        self.inner.read_pixels_rgba_region(x, y, width, height)
    }

#[allow(dead_code)] // WebGL/diagnostic API exercised by the gl_engine tests
    /// Alias for [`read_pixels_rgba`](Self::read_pixels_rgba) used when
    /// presenting a finished WebGL frame back to the UI.
    pub fn present_readback(&mut self) -> Result<(u32, u32, Vec<u8>), String> {
        self.inner.read_pixels_rgba()
    }

    /// The underlying `glow` context for issuing GL calls. Only valid on the
    /// thread that created this `GlContext`, with this context current (see
    /// [`make_current`](Self::make_current) and [`is_current`](Self::is_current)).
    pub fn gl(&self) -> &glow::Context {
        self.inner.gl()
    }

#[allow(dead_code)] // diagnostics/test API, exercised by the gl_engine tests
    /// `(GL_VERSION, GL_RENDERER, GL_SHADING_LANGUAGE_VERSION)` for
    /// diagnostics (cached at context creation, safe to call regardless of
    /// which context is currently bound).
    pub fn gl_strings(&self) -> (String, String, String) {
        self.inner.gl_strings()
    }

#[allow(dead_code)] // diagnostics/test API, exercised by the gl_engine tests
    /// Human-readable EGL version of the display this context was created on
    /// (e.g. `"EGL 1.5"`).
    pub fn egl_version(&self) -> &str {
        self.inner.egl_version()
    }

#[allow(dead_code)] // WebGL/diagnostic API exercised by the gl_engine tests
    /// True when this context is the current EGL rendering context on this
    /// thread (verified against EGL's current draw/read surfaces).
    pub fn is_current(&self) -> bool {
        self.inner.is_current()
    }

#[allow(dead_code)] // WebGL/diagnostic API exercised by the gl_engine tests
    /// Make this context current on this thread. Other methods temporarily
    /// switch current and restore the previously current context; call this
    /// directly before issuing raw [`gl`](Self::gl) commands when multiple
    /// contexts exist on the same thread.
    pub fn make_current(&self) -> Result<(), String> {
        self.inner.make_current()
    }

#[allow(dead_code)] // diagnostics/test API, exercised by the gl_engine tests
    /// Pop the next pending GL error for this context (0 when none). The
    /// context is temporarily made current when needed, preserving whichever
    /// other context was current.
    pub fn get_error(&mut self) -> u32 {
        self.inner.get_error()
    }

#[allow(dead_code)] // diagnostics/test API, exercised by the gl_engine tests
    /// Query driver capabilities/limits for the current context.
    pub fn gl_capabilities(&mut self) -> Result<GlCapabilities, String> {
        self.inner.gl_capabilities()
    }

#[allow(dead_code)] // WebGL/diagnostic API exercised by the gl_engine tests
    /// True when the most recent GL error indicates `GL_CONTEXT_LOST`.
    pub fn is_context_lost(&mut self) -> bool {
        self.get_error() == glow::CONTEXT_LOST
    }

#[allow(dead_code)] // diagnostics/test API, exercised by the gl_engine tests
    /// Recreate the EGL surface/context after context loss (or to reset all GL
    /// state). The drawing size is preserved and all GL objects from the old
    /// context are gone; callers must recreate their GL resources.
    pub fn recover(&mut self) -> Result<(), String> {
        self.inner.recover()
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::{glow, GlCapabilities, MAX_DIMENSION};
    use glow::HasContext;
    use khronos_egl as egl;
    use std::cell::RefCell;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Mutex, MutexGuard, OnceLock};

    /// EGL_PLATFORM_SURFACELESS_MESA (EGL_MESA_platform_surfaceless). Not
    /// exposed by khronos-egl's core constants.
    const EGL_PLATFORM_SURFACELESS_MESA: egl::Enum = 0x31DD;

    /// EGL_MAX_PBUFFER_WIDTH / EGL_MAX_PBUFFER_HEIGHT / EGL_MAX_PBUFFER_PIXELS
    /// config attributes.
    const EGL_MAX_PBUFFER_WIDTH: egl::Int = 0x302E;
    const EGL_MAX_PBUFFER_HEIGHT: egl::Int = 0x302F;
    const EGL_MAX_PBUFFER_PIXELS: egl::Int = 0x302B;

    /// Resources produced by a successful setup on one display.
    struct Setup {
        display: egl::Display,
        config: egl::Config,
        surface: egl::Surface,
        context: egl::Context,
        gl: glow::Context,
        max_width: u32,
        max_height: u32,
        max_pixels: u64,
        gl_version: String,
        gl_renderer: String,
        gl_sl_version: String,
        egl_version: String,
    }

    /// Cleans up surface/context if a later setup step fails. Disarmed by
    /// taking both fields out on success.
    struct PendingResources<'a> {
        egl: &'a egl::DynamicInstance<egl::EGL1_5>,
        display: egl::Display,
        surface: Option<egl::Surface>,
        context: Option<egl::Context>,
    }

    impl Drop for PendingResources<'_> {
        fn drop(&mut self) {
            if self.surface.is_some() || self.context.is_some() {
                let _ = self.egl.make_current(self.display, None, None, None);
                set_current_binding(None);
            }
            if let Some(surface) = self.surface.take() {
                let _ = self.egl.destroy_surface(self.display, surface);
            }
            if let Some(context) = self.context.take() {
                let _ = self.egl.destroy_context(self.display, context);
            }
        }
    }

    /// The EGL binding currently current on this thread, as tracked by us.
    /// Used to restore a previously current context after temporarily
    /// switching contexts for a method call on a non-current context.
    #[derive(Clone, Copy, Debug)]
    struct CurrentBinding {
        key: u64,
        display: egl::Display,
        draw: egl::Surface,
        read: egl::Surface,
        context: egl::Context,
    }

    thread_local! {
        static CURRENT_BINDING: RefCell<Option<CurrentBinding>> = const { RefCell::new(None) };
    }

    fn current_binding() -> Option<CurrentBinding> {
        CURRENT_BINDING.with(|cell| *cell.borrow())
    }

    fn set_current_binding(binding: Option<CurrentBinding>) {
        CURRENT_BINDING.with(|cell| *cell.borrow_mut() = binding);
    }

    fn next_context_key() -> u64 {
        static NEXT_KEY: AtomicU64 = AtomicU64::new(1);
        NEXT_KEY.fetch_add(1, Ordering::Relaxed).max(1)
    }

    /// Process-wide bookkeeping for EGL displays we have initialized.
    ///
    /// `eglGetPlatformDisplay`/`eglGetDisplay` return the same display handle
    /// for the whole process, and `eglTerminate` tears that display down for
    /// every context using it. Multiple `GlContext`s (e.g. worker threads,
    /// or parallel tests) therefore share one initialize/terminate lifecycle:
    /// the first owner initializes, the last owner releases.
    struct DisplayEntry {
        key: usize,
        refs: usize,
        terminate_on_zero: bool,
        version: String,
    }

    fn display_refs() -> &'static Mutex<Vec<DisplayEntry>> {
        static REFS: OnceLock<Mutex<Vec<DisplayEntry>>> = OnceLock::new();
        REFS.get_or_init(|| Mutex::new(Vec::new()))
    }

    fn lock_display_refs() -> MutexGuard<'static, Vec<DisplayEntry>> {
        display_refs().lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Initialize (or retain) an EGL display and return its version string.
    ///
    /// `terminate_on_zero` should be true only for displays we exclusively own
    /// (the surfaceless platform display). The process default display may be
    /// shared with the host EGL implementation (eframe/glutin), so we never
    /// terminate it.
    fn acquire_display(
        egl: &egl::DynamicInstance<egl::EGL1_5>,
        display: egl::Display,
        terminate_on_zero: bool,
    ) -> Result<String, String> {
        let key = display.as_ptr() as usize;
        let mut refs = lock_display_refs();
        if let Some(entry) = refs.iter_mut().find(|e| e.key == key) {
            entry.refs += 1;
            return Ok(entry.version.clone());
        }
        let (major, minor) = egl
            .initialize(display)
            .map_err(|e| format!("eglInitialize: {e}"))?;
        let version = format!("EGL {major}.{minor}");
        refs.push(DisplayEntry {
            key,
            refs: 1,
            terminate_on_zero,
            version: version.clone(),
        });
        Ok(version)
    }

    /// Drop one reference to an EGL display, terminating it only when the
    /// last owner goes away and the display is exclusively ours.
    fn release_display(egl: &egl::DynamicInstance<egl::EGL1_5>, display: egl::Display) {
        let key = display.as_ptr() as usize;
        let mut refs = lock_display_refs();
        let Some(pos) = refs.iter().position(|e| e.key == key) else {
            return;
        };
        if refs[pos].refs > 1 {
            refs[pos].refs -= 1;
            return;
        }
        let terminate = refs[pos].terminate_on_zero;
        refs.remove(pos);
        if terminate {
            let _ = egl.terminate(display);
        }
    }

    pub struct GlContext {
        egl: egl::DynamicInstance<egl::EGL1_5>,
        key: u64,
        display: egl::Display,
        config: egl::Config,
        surface: egl::Surface,
        context: egl::Context,
        gl: glow::Context,
        width: u32,
        height: u32,
        max_width: u32,
        max_height: u32,
        max_pixels: u64,
        gl_version: String,
        gl_renderer: String,
        gl_sl_version: String,
        egl_version: String,
    }

    impl GlContext {
        pub fn new() -> Result<Self, String> {
            let egl = unsafe { egl::DynamicInstance::<egl::EGL1_5>::load_required() }
                .map_err(|e| format!("failed to load libEGL: {e}"))?;

            let mut errors: Vec<String> = Vec::new();

            // Preferred: Mesa's surfaceless platform. It does not touch X11 or
            // Wayland, so it is safe to create on a worker thread and works in
            // fully headless sessions too.
            match try_surfaceless(&egl) {
                Ok(setup) => return Ok(Self::from_setup(egl, setup)),
                Err(e) => errors.push(format!("surfaceless platform: {e}")),
            }

            // Fallback: the process default display (X11/Wayland/device).
            match try_default_display(&egl) {
                Ok(setup) => return Ok(Self::from_setup(egl, setup)),
                Err(e) => errors.push(format!("default display: {e}")),
            }

            Err(format!(
                "no usable EGL/OpenGL ES 3 display: {}",
                errors.join("; ")
            ))
        }

        fn from_setup(egl: egl::DynamicInstance<egl::EGL1_5>, setup: Setup) -> Self {
            let key = next_context_key();
            let ctx = Self {
                egl,
                key,
                display: setup.display,
                config: setup.config,
                surface: setup.surface,
                context: setup.context,
                gl: setup.gl,
                width: 1,
                height: 1,
                max_width: setup.max_width,
                max_height: setup.max_height,
                max_pixels: setup.max_pixels,
                gl_version: setup.gl_version,
                gl_renderer: setup.gl_renderer,
                gl_sl_version: setup.gl_sl_version,
                egl_version: setup.egl_version,
            };
            // `setup_on_display` left this context current on the creating
            // thread; record that so `is_current` / restore-after-temporary
            // switches work.
            set_current_binding(Some(CurrentBinding {
                key,
                display: ctx.display,
                draw: ctx.surface,
                read: ctx.surface,
                context: ctx.context,
            }));
            ctx
        }

        /// True when this context is current on this thread, verified against
        /// both our thread-local binding record and EGL's current surfaces.
        pub fn is_current(&self) -> bool {
            let tracked = current_binding().is_some_and(|binding| binding.key == self.key);
            if !tracked {
                return false;
            }
            self.egl.get_current_surface(egl::DRAW) == Some(self.surface)
                && self.egl.get_current_surface(egl::READ) == Some(self.surface)
        }

        /// Make this context current on this thread.
        pub fn make_current(&self) -> Result<(), String> {
            self.egl
                .make_current(
                    self.display,
                    Some(self.surface),
                    Some(self.surface),
                    Some(self.context),
                )
                .map_err(|e| format!("eglMakeCurrent: {e}"))?;
            set_current_binding(Some(CurrentBinding {
                key: self.key,
                display: self.display,
                draw: self.surface,
                read: self.surface,
                context: self.context,
            }));
            Ok(())
        }

        fn restore_binding(&self, previous: Option<CurrentBinding>) -> Result<(), String> {
            match previous {
                Some(binding) => {
                    self.egl
                        .make_current(
                            binding.display,
                            Some(binding.draw),
                            Some(binding.read),
                            Some(binding.context),
                        )
                        .map_err(|e| format!("restore eglMakeCurrent: {e}"))?;
                    set_current_binding(Some(binding));
                }
                None => {
                    self.egl
                        .make_current(self.display, None, None, None)
                        .map_err(|e| format!("release eglMakeCurrent: {e}"))?;
                    set_current_binding(None);
                }
            }
            Ok(())
        }

        /// Run `f` with this context current. If another context was current,
        /// it is restored afterward (whether `f` succeeded or failed).
        fn with_current<R>(
            &mut self,
            f: impl FnOnce(&mut Self) -> Result<R, String>,
        ) -> Result<R, String> {
            if self.is_current() {
                return f(self);
            }
            let previous = current_binding();
            self.make_current()?;
            let result = f(self);
            // Only restore if `f` did not itself switch to another context.
            let restore = if self.is_current() {
                self.restore_binding(previous)
            } else {
                Ok(())
            };
            match (result, restore) {
                (Ok(value), Ok(())) => Ok(value),
                (Ok(_), Err(err)) => Err(err),
                (Err(err), _) => Err(err),
            }
        }

        /// Clamp a requested drawing size to the driver pbuffer limits and the
        /// fixed [`MAX_DIMENSION`] safety cap, including `MAX_PBUFFER_PIXELS`.
        fn clamp_requested(&self, width: u32, height: u32) -> (u32, u32) {
            let max_w = self.max_width.clamp(1, MAX_DIMENSION);
            let max_h = self.max_height.clamp(1, MAX_DIMENSION);
            let mut w = width.clamp(1, max_w) as u64;
            let mut h = height.clamp(1, max_h) as u64;
            if self.max_pixels > 0 {
                while w.saturating_mul(h) > self.max_pixels {
                    let scale = (self.max_pixels as f64 / (w as f64 * h as f64)).sqrt();
                    let nw = ((w as f64 * scale).floor() as u64).clamp(1, w);
                    let nh = ((h as f64 * scale).floor() as u64).clamp(1, h);
                    if nw == w && nh == h {
                        if w >= h && w > 1 {
                            w -= 1;
                        } else if h > 1 {
                            h -= 1;
                        } else {
                            break;
                        }
                    } else {
                        w = nw;
                        h = nh;
                    }
                }
            }
            (w as u32, h as u32)
        }

        pub fn resize(&mut self, width: u32, height: u32) -> Result<(), String> {
            let (width, height) = self.clamp_requested(width, height);
            if (width, height) == (self.width, self.height) {
                return Ok(());
            }
            self.with_current(|this| {
                let attrs = [
                    egl::WIDTH,
                    width as egl::Int,
                    egl::HEIGHT,
                    height as egl::Int,
                    egl::NONE,
                ];
                let new_surface = this
                    .egl
                    .create_pbuffer_surface(this.display, this.config, &attrs)
                    .map_err(|e| format!("eglCreatePbufferSurface({width}x{height}): {e}"))?;

                // Bind the new surface first so the old one is no longer
                // current; only then destroy the old surface.
                if let Err(e) = this.egl.make_current(
                    this.display,
                    Some(new_surface),
                    Some(new_surface),
                    Some(this.context),
                ) {
                    let _ = this.egl.destroy_surface(this.display, new_surface);
                    return Err(format!("eglMakeCurrent after resize: {e}"));
                }
                set_current_binding(Some(CurrentBinding {
                    key: this.key,
                    display: this.display,
                    draw: new_surface,
                    read: new_surface,
                    context: this.context,
                }));

                let old_surface = std::mem::replace(&mut this.surface, new_surface);
                // The old surface is no longer current on this context. Its
                // destruction result is best-effort (the new surface is live).
                let _ = this.egl.destroy_surface(this.display, old_surface);

                this.width = width;
                this.height = height;
                unsafe {
                    this.gl.viewport(0, 0, width as i32, height as i32);
                }
                Ok(())
            })
        }

        pub fn drawing_size(&self) -> (u32, u32) {
            (self.width, self.height)
        }

        pub fn max_drawing_size(&self) -> (u32, u32) {
            (
                self.max_width.clamp(1, MAX_DIMENSION),
                self.max_height.clamp(1, MAX_DIMENSION),
            )
        }

        pub fn read_pixels_rgba(&mut self) -> Result<(u32, u32, Vec<u8>), String> {
            let width = self.width.clamp(1, self.max_width.max(1));
            let height = self.height.clamp(1, self.max_height.max(1));
            let pixels = self.read_pixels_rgba_region(0, 0, width, height)?;
            Ok((width, height, pixels))
        }

        pub fn read_pixels_rgba_region(
            &mut self,
            x: i32,
            y: i32,
            width: u32,
            height: u32,
        ) -> Result<Vec<u8>, String> {
            if width == 0 || height == 0 {
                return Ok(Vec::new());
            }
            if x < 0 || y < 0 {
                return Err(format!("readback region origin ({x},{y}) is negative"));
            }
            let right = i64::from(x) + i64::from(width);
            let top = i64::from(y) + i64::from(height);
            if right > i64::from(self.width) || top > i64::from(self.height) {
                return Err(format!(
                    "readback region ({x},{y}) {width}x{height} exceeds drawing size {}x{}",
                    self.width, self.height
                ));
            }
            if width > MAX_DIMENSION || height > MAX_DIMENSION {
                return Err(format!(
                    "readback region {width}x{height} exceeds cap {MAX_DIMENSION}"
                ));
            }
            let len = (width as usize)
                .checked_mul(height as usize)
                .and_then(|n| n.checked_mul(4))
                .ok_or_else(|| format!("readback size {width}x{height} overflows"))?;

            self.with_current(|this| {
                // GL stores bottom-up; write directly into the result buffer
                // and flip rows in place to avoid a second allocation/copy.
                let mut pixels = vec![0u8; len];
                let gl = &this.gl;
                unsafe {
                    gl.finish();
                    // Drain stale errors so the check below isolates our read.
                    for _ in 0..16 {
                        if gl.get_error() == glow::NO_ERROR {
                            break;
                        }
                    }
                    // RGBA8 rows are tightly packed when PACK_ALIGNMENT=1.
                    // Save/restore the caller's alignment (the WebGL bridge
                    // tracks pixelStorei state) instead of clobbering it.
                    let previous_alignment = gl.get_parameter_i32(glow::PACK_ALIGNMENT);
                    gl.pixel_store_i32(glow::PACK_ALIGNMENT, 1);
                    gl.read_pixels(
                        x,
                        y,
                        width as i32,
                        height as i32,
                        glow::RGBA,
                        glow::UNSIGNED_BYTE,
                        glow::PixelPackData::Slice(Some(&mut pixels)),
                    );
                    let restore_alignment = if matches!(previous_alignment, 1 | 2 | 4 | 8) {
                        previous_alignment
                    } else {
                        4
                    };
                    gl.pixel_store_i32(glow::PACK_ALIGNMENT, restore_alignment);
                }
                let err = unsafe { gl.get_error() };
                if err != glow::NO_ERROR {
                    let hint = if err == glow::CONTEXT_LOST {
                        " (context lost; call GlContext::recover)"
                    } else {
                        ""
                    };
                    return Err(format!(
                        "glReadPixels failed (GL error 0x{err:04x}) for {width}x{height} region at ({x},{y}){hint}"
                    ));
                }
                if pixels.len() != len {
                    return Err(format!(
                        "readback length mismatch: got {}, expected {len}",
                        pixels.len()
                    ));
                }
                // Flip rows in place: GL origin is bottom-left, canvas/UI
                // origin is top-left.
                let row_bytes = width as usize * 4;
                let rows = height as usize;
                for y in 0..rows / 2 {
                    let top_row = y * row_bytes;
                    let bottom_row = (rows - 1 - y) * row_bytes;
                    let (head, tail) = pixels.split_at_mut(bottom_row);
                    head[top_row..top_row + row_bytes].swap_with_slice(&mut tail[..row_bytes]);
                }
                Ok(pixels)
            })
        }

        pub fn gl(&self) -> &glow::Context {
            &self.gl
        }

        pub fn gl_strings(&self) -> (String, String, String) {
            (
                self.gl_version.clone(),
                self.gl_renderer.clone(),
                self.gl_sl_version.clone(),
            )
        }

        pub fn egl_version(&self) -> &str {
            &self.egl_version
        }

        pub fn get_error(&mut self) -> u32 {
            match self.with_current(|this| Ok(unsafe { this.gl.get_error() })) {
                Ok(err) => err,
                Err(_) => glow::CONTEXT_LOST,
            }
        }

        pub fn gl_capabilities(&mut self) -> Result<GlCapabilities, String> {
            self.with_current(|this| {
                let gl = &this.gl;
                unsafe {
                    for _ in 0..16 {
                        if gl.get_error() == glow::NO_ERROR {
                            break;
                        }
                    }
                    let vendor = gl.get_parameter_string(glow::VENDOR);
                    let extensions = gl.get_parameter_string(glow::EXTENSIONS);
                    let mut viewport = [0i32; 2];
                    gl.get_parameter_i32_slice(glow::MAX_VIEWPORT_DIMS, &mut viewport);
                    let mut line_width = [0f32; 2];
                    gl.get_parameter_f32_slice(glow::ALIASED_LINE_WIDTH_RANGE, &mut line_width);
                    let mut point_size = [0f32; 2];
                    gl.get_parameter_f32_slice(glow::ALIASED_POINT_SIZE_RANGE, &mut point_size);
                    let max_uniform_buffer_bindings =
                        gl.get_parameter_i32(glow::MAX_UNIFORM_BUFFER_BINDINGS);
                    let max_uniform_block_size =
                        gl.get_parameter_i32(glow::MAX_UNIFORM_BLOCK_SIZE);
                    let capabilities = GlCapabilities {
                        vendor,
                        renderer: this.gl_renderer.clone(),
                        version: this.gl_version.clone(),
                        glsl_version: this.gl_sl_version.clone(),
                        extensions,
                        max_texture_size: gl.get_parameter_i32(glow::MAX_TEXTURE_SIZE),
                        max_cube_map_texture_size: gl
                            .get_parameter_i32(glow::MAX_CUBE_MAP_TEXTURE_SIZE),
                        max_renderbuffer_size: gl.get_parameter_i32(glow::MAX_RENDERBUFFER_SIZE),
                        max_3d_texture_size: gl.get_parameter_i32(glow::MAX_3D_TEXTURE_SIZE),
                        max_array_texture_layers: gl
                            .get_parameter_i32(glow::MAX_ARRAY_TEXTURE_LAYERS),
                        max_texture_image_units: gl
                            .get_parameter_i32(glow::MAX_TEXTURE_IMAGE_UNITS),
                        max_vertex_texture_image_units: gl
                            .get_parameter_i32(glow::MAX_VERTEX_TEXTURE_IMAGE_UNITS),
                        max_combined_texture_image_units: gl
                            .get_parameter_i32(glow::MAX_COMBINED_TEXTURE_IMAGE_UNITS),
                        max_vertex_attribs: gl.get_parameter_i32(glow::MAX_VERTEX_ATTRIBS),
                        max_vertex_uniform_vectors: gl
                            .get_parameter_i32(glow::MAX_VERTEX_UNIFORM_VECTORS),
                        max_fragment_uniform_vectors: gl
                            .get_parameter_i32(glow::MAX_FRAGMENT_UNIFORM_VECTORS),
                        max_varying_vectors: gl.get_parameter_i32(glow::MAX_VARYING_VECTORS),
                        max_vertex_uniform_components: gl
                            .get_parameter_i32(glow::MAX_VERTEX_UNIFORM_COMPONENTS),
                        max_fragment_uniform_components: gl
                            .get_parameter_i32(glow::MAX_FRAGMENT_UNIFORM_COMPONENTS),
                        max_vertex_output_components: gl
                            .get_parameter_i32(glow::MAX_VERTEX_OUTPUT_COMPONENTS),
                        max_fragment_input_components: gl
                            .get_parameter_i32(glow::MAX_FRAGMENT_INPUT_COMPONENTS),
                        max_vertex_uniform_blocks: gl
                            .get_parameter_i32(glow::MAX_VERTEX_UNIFORM_BLOCKS),
                        max_fragment_uniform_blocks: gl
                            .get_parameter_i32(glow::MAX_FRAGMENT_UNIFORM_BLOCKS),
                        max_uniform_buffer_bindings,
                        max_uniform_block_size,
                        uniform_buffer_offset_alignment: gl
                            .get_parameter_i32(glow::UNIFORM_BUFFER_OFFSET_ALIGNMENT),
                        max_viewport_dims: viewport,
                        max_draw_buffers: gl.get_parameter_i32(glow::MAX_DRAW_BUFFERS),
                        max_color_attachments: gl.get_parameter_i32(glow::MAX_COLOR_ATTACHMENTS),
                        max_samples: gl.get_parameter_i32(glow::MAX_SAMPLES),
                        max_elements_vertices: gl.get_parameter_i32(glow::MAX_ELEMENTS_VERTICES),
                        max_elements_indices: gl.get_parameter_i32(glow::MAX_ELEMENTS_INDICES),
                        max_texture_lod_bias: gl.get_parameter_f32(glow::MAX_TEXTURE_LOD_BIAS),
                        aliased_line_width_range: line_width,
                        aliased_point_size_range: point_size,
                        supports_vertex_array_objects: this
                            .gl_version
                            .contains("OpenGL ES 3"),
                        supports_instancing: this.gl_version.contains("OpenGL ES 3"),
                        supports_uniform_buffers: max_uniform_buffer_bindings > 0
                            && max_uniform_block_size > 0,
                        supports_clip_control: false,
                    };
                    let mut capabilities = capabilities;
                    capabilities.supports_clip_control =
                        capabilities.has_extension("GL_EXT_clip_control");
                    let err = gl.get_error();
                    if err != glow::NO_ERROR {
                        return Err(format!(
                            "GL capability query failed (GL error 0x{err:04x})"
                        ));
                    }
                    Ok(capabilities)
                }
            })
        }

        /// Recreate surface/context, preserving the drawing size. If this
        /// context was not current, whatever else was current is restored.
        pub fn recover(&mut self) -> Result<(), String> {
            let size = (self.width, self.height);
            let was_current = self.is_current();
            let previous = current_binding();
            let mut fresh = GlContext::new()?;
            if size != (1, 1) {
                if let Err(err) = fresh.resize(size.0, size.1) {
                    drop(fresh);
                    if !was_current {
                        let _ = self.restore_binding(previous);
                    }
                    return Err(err);
                }
            }
            if !was_current {
                if let Err(err) = fresh.restore_binding(previous) {
                    drop(fresh);
                    return Err(err);
                }
            }
            // `fresh` is current (if we were current) or has restored the
            // previous binding; the old context is no longer current either
            // way, so replacing it cannot disturb the active binding.
            let old = std::mem::replace(self, fresh);
            drop(old);
            Ok(())
        }
    }

    impl Drop for GlContext {
        fn drop(&mut self) {
            // Only release the thread's current binding if this context is the
            // one currently bound; dropping a non-current context must not
            // clear another context's current state.
            let tracked_is_self = current_binding().is_some_and(|b| b.key == self.key);
            if tracked_is_self {
                if self.is_current() {
                    let _ = self.egl.make_current(self.display, None, None, None);
                }
                set_current_binding(None);
            }
            let _ = self.egl.destroy_surface(self.display, self.surface);
            let _ = self.egl.destroy_context(self.display, self.context);
            release_display(&self.egl, self.display);
        }
    }

    fn try_surfaceless(egl: &egl::DynamicInstance<egl::EGL1_5>) -> Result<Setup, String> {
        let display = unsafe {
            egl.get_platform_display(
                EGL_PLATFORM_SURFACELESS_MESA,
                egl::DEFAULT_DISPLAY,
                &[egl::ATTRIB_NONE],
            )
        }
        .map_err(|e| format!("eglGetPlatformDisplay(SURFACELESS_MESA): {e}"))?;

        let egl_version = acquire_display(egl, display, true)?;

        match setup_on_display(egl, display, egl_version) {
            Ok(setup) => Ok(setup),
            Err(e) => {
                release_display(egl, display);
                Err(e)
            }
        }
    }

    fn try_default_display(egl: &egl::DynamicInstance<egl::EGL1_5>) -> Result<Setup, String> {
        let display = unsafe { egl.get_display(egl::DEFAULT_DISPLAY) }
            .ok_or_else(|| "eglGetDisplay(DEFAULT_DISPLAY) returned no display".to_string())?;

        // Shared with the host EGL implementation (eframe/glutin), so do not
        // terminate it when our last context drops.
        let egl_version = acquire_display(egl, display, false)?;

        match setup_on_display(egl, display, egl_version) {
            Ok(setup) => Ok(setup),
            Err(e) => {
                release_display(egl, display);
                Err(e)
            }
        }
    }

    fn setup_on_display(
        egl: &egl::DynamicInstance<egl::EGL1_5>,
        display: egl::Display,
        egl_version: String,
    ) -> Result<Setup, String> {
        egl.bind_api(egl::OPENGL_ES_API)
            .map_err(|e| format!("eglBindAPI(OPENGL_ES_API): {e}"))?;

        let config = choose_config(egl, display)?;

        // Request an OpenGL ES 3 context; fall back to explicit 3.0 attributes.
        let context = match egl.create_context(
            display,
            config,
            None,
            &[egl::CONTEXT_CLIENT_VERSION, 3, egl::NONE],
        ) {
            Ok(context) => context,
            Err(first_err) => egl
                .create_context(
                    display,
                    config,
                    None,
                    &[
                        egl::CONTEXT_MAJOR_VERSION,
                        3,
                        egl::CONTEXT_MINOR_VERSION,
                        0,
                        egl::NONE,
                    ],
                )
                .map_err(|e| format!("eglCreateContext (ES3): {first_err}; fallback: {e}"))?,
        };

        let mut pending = PendingResources {
            egl,
            display,
            surface: None,
            context: Some(context),
        };

        // Initial 1x1 pbuffer; callers resize to the canvas dimensions.
        let surface_attrs = [egl::WIDTH, 1, egl::HEIGHT, 1, egl::NONE];
        let surface = egl
            .create_pbuffer_surface(display, config, &surface_attrs)
            .map_err(|e| format!("eglCreatePbufferSurface(1x1): {e}"))?;
        pending.surface = Some(surface);

        egl.make_current(display, Some(surface), Some(surface), Some(context))
            .map_err(|e| format!("eglMakeCurrent: {e}"))?;

        // Build the glow context through EGL's GL proc resolver.
        let gl = unsafe {
            glow::Context::from_loader_function(|name| {
                egl.get_proc_address(name)
                    .map(|f| f as *const () as *const std::ffi::c_void)
                    .unwrap_or(std::ptr::null())
            })
        };

        let version = unsafe { gl.get_parameter_string(glow::VERSION) };
        let renderer = unsafe { gl.get_parameter_string(glow::RENDERER) };
        if !version.contains("OpenGL ES 3") {
            return Err(format!(
                "unexpected GL context: GL_VERSION={version:?} GL_RENDERER={renderer:?} (expected OpenGL ES 3)"
            ));
        }
        let gl_sl_version = unsafe { gl.get_parameter_string(glow::SHADING_LANGUAGE_VERSION) };

        let max_width = config_attrib_clamped(
            egl,
            display,
            config,
            EGL_MAX_PBUFFER_WIDTH,
            MAX_DIMENSION,
        );
        let max_height = config_attrib_clamped(
            egl,
            display,
            config,
            EGL_MAX_PBUFFER_HEIGHT,
            MAX_DIMENSION,
        );
        let max_pixels = match egl.get_config_attrib(display, config, EGL_MAX_PBUFFER_PIXELS) {
            Ok(value) if value > 0 => value as u64,
            _ => 0,
        };

        unsafe {
            gl.viewport(0, 0, 1, 1);
        }

        // Disarm the cleanup guard.
        let surface = pending.surface.take().unwrap();
        let context = pending.context.take().unwrap();

        Ok(Setup {
            display,
            config,
            surface,
            context,
            gl,
            max_width,
            max_height,
            max_pixels,
            gl_version: version,
            gl_renderer: renderer,
            gl_sl_version,
            egl_version,
        })
    }

    fn choose_config(
        egl: &egl::DynamicInstance<egl::EGL1_5>,
        display: egl::Display,
    ) -> Result<egl::Config, String> {
        let pbuffer = egl::PBUFFER_BIT;
        let es3 = egl::OPENGL_ES3_BIT;
        // Preferred: RGBA8 + depth24 + stencil8, ES3 pbuffer. Next: RGBA8 ES3.
        // Last resort: any ES3 pbuffer config (GL will pick actual bit depths).
        let attempts: [&[egl::Int]; 3] = [
            &[
                egl::SURFACE_TYPE,
                pbuffer,
                egl::RENDERABLE_TYPE,
                es3,
                egl::RED_SIZE,
                8,
                egl::GREEN_SIZE,
                8,
                egl::BLUE_SIZE,
                8,
                egl::ALPHA_SIZE,
                8,
                egl::DEPTH_SIZE,
                24,
                egl::STENCIL_SIZE,
                8,
                egl::NONE,
            ],
            &[
                egl::SURFACE_TYPE,
                pbuffer,
                egl::RENDERABLE_TYPE,
                es3,
                egl::RED_SIZE,
                8,
                egl::GREEN_SIZE,
                8,
                egl::BLUE_SIZE,
                8,
                egl::ALPHA_SIZE,
                8,
                egl::NONE,
            ],
            &[
                egl::SURFACE_TYPE,
                pbuffer,
                egl::RENDERABLE_TYPE,
                es3,
                egl::NONE,
            ],
        ];

        let mut errors = Vec::new();
        for (i, attrs) in attempts.iter().enumerate() {
            let mut configs = Vec::with_capacity(16);
            match egl.choose_config(display, attrs, &mut configs) {
                Ok(()) => {
                    if let Some(config) = configs.first().copied() {
                        return Ok(config);
                    }
                    errors.push(format!("attempt {}: no matching config", i + 1));
                }
                Err(e) => errors.push(format!("attempt {}: {e}", i + 1)),
            }
        }

        Err(format!(
            "eglChooseConfig found no OpenGL ES 3 pbuffer config ({})",
            errors.join("; ")
        ))
    }

    /// Query a config attribute and clamp it to `1..=cap`; falls back to `cap`
    /// if the query fails or reports a non-positive value.
    fn config_attrib_clamped(
        egl: &egl::DynamicInstance<egl::EGL1_5>,
        display: egl::Display,
        config: egl::Config,
        attribute: egl::Int,
        cap: u32,
    ) -> u32 {
        match egl.get_config_attrib(display, config, attribute) {
            Ok(value) if value > 0 => (value as u32).clamp(1, cap),
            _ => cap,
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod platform {
    use super::{glow, GlCapabilities, MAX_DIMENSION};

    const UNSUPPORTED: &str = "headless EGL/OpenGL ES 3 backend is not supported on this platform yet (currently Linux only; desktop Windows will use ANGLE later)";

    /// Stub so the rest of the crate (and the UI) still compiles on
    /// non-Linux targets; constructing a context always fails with a clear
    /// error.
    pub struct GlContext {
        _private: (),
    }

    impl GlContext {
        pub fn new() -> Result<Self, String> {
            Err(UNSUPPORTED.to_string())
        }

        pub fn resize(&mut self, _width: u32, _height: u32) -> Result<(), String> {
            Err(UNSUPPORTED.to_string())
        }

        pub fn drawing_size(&self) -> (u32, u32) {
            (1, 1)
        }

        pub fn max_drawing_size(&self) -> (u32, u32) {
            (MAX_DIMENSION, MAX_DIMENSION)
        }

        pub fn read_pixels_rgba(&mut self) -> Result<(u32, u32, Vec<u8>), String> {
            Err(UNSUPPORTED.to_string())
        }

        pub fn read_pixels_rgba_region(
            &mut self,
            _x: i32,
            _y: i32,
            _width: u32,
            _height: u32,
        ) -> Result<Vec<u8>, String> {
            Err(UNSUPPORTED.to_string())
        }

        pub fn present_readback(&mut self) -> Result<(u32, u32, Vec<u8>), String> {
            Err(UNSUPPORTED.to_string())
        }

        pub fn gl(&self) -> &glow::Context {
            // Unreachable: no `GlContext` value can ever be constructed on
            // this platform because `new` always returns `Err`.
            unreachable!("{UNSUPPORTED}")
        }

        pub fn gl_strings(&self) -> (String, String, String) {
            unreachable!("{UNSUPPORTED}")
        }

        pub fn egl_version(&self) -> &str {
            unreachable!("{UNSUPPORTED}")
        }

        pub fn is_current(&self) -> bool {
            false
        }

        pub fn make_current(&self) -> Result<(), String> {
            Err(UNSUPPORTED.to_string())
        }

        pub fn get_error(&mut self) -> u32 {
            0
        }

        pub fn gl_capabilities(&mut self) -> Result<GlCapabilities, String> {
            Err(UNSUPPORTED.to_string())
        }

        pub fn is_context_lost(&mut self) -> bool {
            false
        }

        pub fn recover(&mut self) -> Result<(), String> {
            Err(UNSUPPORTED.to_string())
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use glow::HasContext;

    fn pixel(buf: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * width + x) * 4) as usize;
        [buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]
    }

    fn assert_redish(p: [u8; 4], what: &str) {
        assert!(
            p[0] >= 250 && p[1] <= 5 && p[2] <= 5 && p[3] == 255,
            "{what}: expected opaque red, got {p:?}"
        );
    }

    fn assert_blueish(p: [u8; 4], what: &str) {
        assert!(
            p[0] <= 5 && p[1] <= 5 && p[2] >= 250 && p[3] == 255,
            "{what}: expected opaque blue, got {p:?}"
        );
    }

    fn assert_greenish(p: [u8; 4], what: &str) {
        assert!(
            p[0] <= 5 && p[1] >= 250 && p[2] <= 5 && p[3] == 255,
            "{what}: expected opaque green, got {p:?}"
        );
    }

    unsafe fn compile_shader(gl: &glow::Context, kind: u32, source: &str) -> glow::Shader {
        let shader = gl.create_shader(kind).expect("create shader");
        gl.shader_source(shader, source);
        gl.compile_shader(shader);
        assert!(
            gl.get_shader_compile_status(shader),
            "shader compile failed: {}",
            gl.get_shader_info_log(shader)
        );
        shader
    }

    #[test]
    fn gl_engine_new_reports_real_gl() {
        let ctx = GlContext::new().expect("headless EGL/GLES3 context");
        let (version, renderer, glsl) = ctx.gl_strings();
        let vendor = unsafe { ctx.gl().get_parameter_string(glow::VENDOR) };
        eprintln!(
            "EGL={} GL_VENDOR={:?} GL_VERSION={:?} GL_RENDERER={:?} GLSL={:?}",
            ctx.egl_version(),
            vendor,
            version,
            renderer,
            glsl
        );
        assert!(
            version.starts_with("OpenGL ES 3"),
            "expected OpenGL ES 3.x, got {version:?}"
        );
        // Usually Mesa (llvmpipe on GPU-less machines, or the real Mesa
        // driver when a DRM device is available); accept any non-empty
        // renderer string and print it for diagnostics.
        assert!(!vendor.is_empty());
        assert!(!renderer.is_empty());
        assert!(
            glsl.starts_with("OpenGL ES GLSL ES 3"),
            "expected GLSL ES 3.x, got {glsl:?}"
        );
        assert_eq!(ctx.drawing_size(), (1, 1));
    }

    #[test]
    fn gl_engine_clear_and_readback() {
        let mut ctx = GlContext::new().expect("headless EGL/GLES3 context");
        ctx.resize(64, 32).expect("resize to 64x32");
        assert_eq!(ctx.drawing_size(), (64, 32));

        unsafe {
            let gl = ctx.gl();
            gl.clear_color(1.0, 0.0, 0.0, 1.0);
            gl.clear(glow::COLOR_BUFFER_BIT);
        }

        let (w, h, pixels) = ctx.read_pixels_rgba().expect("readback");
        assert_eq!((w, h), (64, 32));
        assert_eq!(pixels.len(), 64 * 32 * 4);
        assert_redish(pixel(&pixels, w, 0, 0), "top-left");
        assert_redish(pixel(&pixels, w, 32, 16), "center");
        assert_redish(pixel(&pixels, w, 63, 31), "bottom-right");
    }

    #[test]
    fn gl_engine_readback_flips_rows_to_top_left_origin() {
        let mut ctx = GlContext::new().expect("headless EGL/GLES3 context");
        ctx.resize(8, 4).expect("resize to 8x4");

        // GL scissor coordinates are bottom-left origin: rows 0..2 are the
        // bottom half, rows 2..4 the top half.
        unsafe {
            let gl = ctx.gl();
            gl.enable(glow::SCISSOR_TEST);
            gl.scissor(0, 0, 8, 2);
            gl.clear_color(1.0, 0.0, 0.0, 1.0);
            gl.clear(glow::COLOR_BUFFER_BIT);
            gl.scissor(0, 2, 8, 2);
            gl.clear_color(0.0, 1.0, 0.0, 1.0);
            gl.clear(glow::COLOR_BUFFER_BIT);
            gl.disable(glow::SCISSOR_TEST);
        }

        let (w, h, pixels) = ctx.read_pixels_rgba().expect("readback");
        assert_eq!((w, h), (8, 4));
        // Top rows of the returned buffer must be the green (GL top) half.
        assert_greenish(pixel(&pixels, w, 0, 0), "row 0 is GL top half");
        assert_greenish(pixel(&pixels, w, w - 1, 1), "row 1 is GL top half");
        assert_redish(pixel(&pixels, w, 0, 2), "row 2 is GL bottom half");
        assert_redish(pixel(&pixels, w, w - 1, h - 1), "last row is GL bottom");
    }

    #[test]
    fn gl_engine_fullscreen_triangle_shader() {
        let mut ctx = GlContext::new().expect("headless EGL/GLES3 context");
        ctx.resize(64, 32).expect("resize to 64x32");

        unsafe {
            let gl = ctx.gl();

            let vs_src = r#"#version 300 es
layout(location = 0) in vec2 a_pos;
void main() {
    gl_Position = vec4(a_pos, 0.0, 1.0);
}
"#;
            let fs_src = r#"#version 300 es
precision mediump float;
out vec4 out_color;
void main() {
    out_color = vec4(0.0, 0.0, 1.0, 1.0);
}
"#;

            let vs = compile_shader(gl, glow::VERTEX_SHADER, vs_src);
            let fs = compile_shader(gl, glow::FRAGMENT_SHADER, fs_src);

            let program = gl.create_program().expect("create program");
            gl.attach_shader(program, vs);
            gl.attach_shader(program, fs);
            gl.link_program(program);
            assert!(
                gl.get_program_link_status(program),
                "program link failed: {}",
                gl.get_program_info_log(program)
            );
            gl.detach_shader(program, vs);
            gl.detach_shader(program, fs);
            gl.delete_shader(vs);
            gl.delete_shader(fs);

            let vao = gl.create_vertex_array().expect("create VAO");
            let vbo = gl.create_buffer().expect("create VBO");
            gl.bind_vertex_array(Some(vao));
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(vbo));

            // One large triangle covering the whole clip square.
            let verts: [f32; 6] = [-1.0, -1.0, 3.0, -1.0, -1.0, 3.0];
            let mut bytes = Vec::with_capacity(verts.len() * 4);
            for v in verts {
                bytes.extend_from_slice(&v.to_ne_bytes());
            }
            gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, &bytes, glow::STATIC_DRAW);
            gl.enable_vertex_attrib_array(0);
            gl.vertex_attrib_pointer_f32(0, 2, glow::FLOAT, false, 8, 0);

            gl.viewport(0, 0, 64, 32);
            gl.clear_color(1.0, 0.0, 0.0, 1.0);
            gl.clear(glow::COLOR_BUFFER_BIT);
            gl.use_program(Some(program));
            gl.draw_arrays(glow::TRIANGLES, 0, 3);

            gl.bind_vertex_array(None);
            gl.use_program(None);
            gl.bind_buffer(glow::ARRAY_BUFFER, None);
            gl.delete_buffer(vbo);
            gl.delete_vertex_array(vao);
            gl.delete_program(program);
        }

        let (w, h, pixels) = ctx.read_pixels_rgba().expect("readback");
        assert_eq!((w, h), (64, 32));
        assert_eq!(pixels.len(), 64 * 32 * 4);
        for (x, y) in [(0, 0), (32, 16), (63, 31), (63, 0), (0, 31)] {
            assert_blueish(pixel(&pixels, w, x, y), &format!("pixel ({x},{y})"));
        }
    }

    #[test]
    fn gl_engine_resize_smaller_larger_and_clamps() {
        let mut ctx = GlContext::new().expect("headless EGL/GLES3 context");

        ctx.resize(64, 32).expect("resize 64x32");
        assert_eq!(ctx.drawing_size(), (64, 32));

        // Shrink.
        ctx.resize(16, 8).expect("resize 16x8");
        assert_eq!(ctx.drawing_size(), (16, 8));
        unsafe {
            let gl = ctx.gl();
            gl.clear_color(0.0, 1.0, 0.0, 1.0);
            gl.clear(glow::COLOR_BUFFER_BIT);
        }
        let (w, h, pixels) = ctx.read_pixels_rgba().expect("readback after shrink");
        assert_eq!((w, h), (16, 8));
        assert_eq!(pixels.len(), 16 * 8 * 4);
        assert_greenish(pixel(&pixels, w, 15, 7), "shrink readback");

        // Grow.
        ctx.resize(128, 64).expect("resize 128x64");
        assert_eq!(ctx.drawing_size(), (128, 64));
        let (w, h, pixels) = ctx.read_pixels_rgba().expect("readback after grow");
        assert_eq!((w, h), (128, 64));
        assert_eq!(pixels.len(), 128 * 64 * 4);

        // Same size is a no-op.
        ctx.resize(128, 64).expect("resize same size");
        assert_eq!(ctx.drawing_size(), (128, 64));

        // Minimum clamp.
        ctx.resize(0, 0).expect("clamp to 1x1");
        assert_eq!(ctx.drawing_size(), (1, 1));
        let (w, h, pixels) = ctx.read_pixels_rgba().expect("readback 1x1");
        assert_eq!((w, h), (1, 1));
        assert_eq!(pixels.len(), 4);

        // Maximum clamp.
        ctx.resize(MAX_DIMENSION * 4 + 7, MAX_DIMENSION * 2)
            .expect("clamp to max");
        assert_eq!(ctx.drawing_size(), (MAX_DIMENSION, MAX_DIMENSION));
        let (w, h, pixels) = ctx.read_pixels_rgba().expect("readback max");
        assert_eq!((w, h), (MAX_DIMENSION, MAX_DIMENSION));
        assert_eq!(
            pixels.len(),
            MAX_DIMENSION as usize * MAX_DIMENSION as usize * 4
        );

        ctx.resize(8, 8).expect("resize back to small");
        assert_eq!(ctx.drawing_size(), (8, 8));
    }

    #[test]
    fn gl_engine_drop_and_recreate() {
        {
            let mut ctx = GlContext::new().expect("headless EGL/GLES3 context");
            ctx.resize(32, 32).expect("resize 32x32");
            let (w, h, pixels) = ctx.read_pixels_rgba().expect("readback");
            assert_eq!((w, h), (32, 32));
            assert_eq!(pixels.len(), 32 * 32 * 4);
            // ctx dropped here: tears down surface/context/display.
        }

        // A fresh context must still come up cleanly after the first was torn
        // down, and start back at 1x1.
        let mut ctx = GlContext::new().expect("context after drop");
        assert_eq!(ctx.drawing_size(), (1, 1));
        let (w, h, pixels) = ctx.read_pixels_rgba().expect("readback after recreate");
        assert_eq!((w, h), (1, 1));
        assert_eq!(pixels.len(), 4);
        drop(ctx);
    }

    #[test]
    fn gl_engine_worker_thread_ownership() {
        // The context is created, used and dropped entirely on one worker
        // thread, matching how the JS worker thread will own it.
        let handle = std::thread::spawn(|| -> Result<(String, String), String> {
            let mut ctx = GlContext::new()?;
            ctx.resize(16, 16)?;
            unsafe {
                let gl = ctx.gl();
                gl.clear_color(0.0, 0.0, 1.0, 1.0);
                gl.clear(glow::COLOR_BUFFER_BIT);
            }
            let (w, h, pixels) = ctx.read_pixels_rgba()?;
            if (w, h) != (16, 16) || pixels.len() != 16 * 16 * 4 {
                return Err(format!("unexpected readback shape {w}x{h} len {}", pixels.len()));
            }
            assert_blueish(pixel(&pixels, w, 0, 0), "worker thread pixel");
            let (version, renderer, _) = ctx.gl_strings();
            Ok((version, renderer))
        });
        let (version, renderer) = handle
            .join()
            .expect("worker thread panicked")
            .expect("worker thread GL failed");
        assert!(version.starts_with("OpenGL ES 3"), "version {version:?}");
        assert!(!renderer.is_empty());
    }

    #[test]
    fn gl_engine_capabilities_query_real_driver() {
        let mut ctx = GlContext::new().expect("headless EGL/GLES3 context");
        let caps = ctx.gl_capabilities().expect("capability query");
        let (version, renderer, glsl) = ctx.gl_strings();
        assert_eq!(caps.version, version);
        assert_eq!(caps.renderer, renderer);
        assert_eq!(caps.glsl_version, glsl);
        assert_eq!(caps.glsl(), glsl);
        assert!(!caps.has_extension("GL_NOT_A_REAL_EXTENSION"));
        assert!(!caps.vendor.is_empty(), "empty GL_VENDOR");
        assert!(caps.version.starts_with("OpenGL ES 3"), "{}", caps.version);
        assert!(caps.glsl_version.starts_with("OpenGL ES GLSL ES 3"));
        // Minimums mandated by OpenGL ES 3.0.
        assert!(caps.max_texture_size >= 2048, "{}", caps.max_texture_size);
        assert!(caps.max_texture_image_units >= 16);
        assert!(caps.max_combined_texture_image_units >= 32);
        assert!(caps.max_vertex_attribs >= 16);
        assert!(caps.max_vertex_uniform_vectors >= 256);
        assert!(caps.max_fragment_uniform_vectors >= 224);
        assert!(caps.max_varying_vectors >= 15);
        assert!(caps.max_viewport_dims[0] > 0 && caps.max_viewport_dims[1] > 0);
        assert!(caps.uniform_buffer_offset_alignment > 0);
        assert!(caps.supports_vertex_array_objects);
        assert!(caps.supports_instancing);
        assert!(
            caps.supports_uniform_buffers,
            "ES3 requires UBOs: bindings={} block={}",
            caps.max_uniform_buffer_bindings, caps.max_uniform_block_size
        );
        assert!(!caps.extensions.is_empty());
        assert!(caps.aliased_line_width_range[0] > 0.0);
        assert!(caps.aliased_point_size_range[0] > 0.0);
        eprintln!(
            "GL capabilities: vendor={:?} renderer={:?} version={:?} tex={} units={}/{} ubo_bindings={} ubo_block={} clip_control={} extensions={}",
            caps.vendor,
            caps.renderer,
            caps.version,
            caps.max_texture_size,
            caps.max_texture_image_units,
            caps.max_combined_texture_image_units,
            caps.max_uniform_buffer_bindings,
            caps.max_uniform_block_size,
            caps.supports_clip_control,
            caps.extensions.split_whitespace().count()
        );
        assert_eq!(ctx.get_error(), glow::NO_ERROR);
        assert!(!ctx.is_context_lost());
        let (mw, mh) = ctx.max_drawing_size();
        assert!(mw >= 1 && mw <= MAX_DIMENSION);
        assert!(mh >= 1 && mh <= MAX_DIMENSION);
    }

    #[test]
    fn gl_engine_multiple_contexts_current_and_error_isolation() {
        let mut a = GlContext::new().expect("context a");
        a.resize(8, 8).expect("resize a");
        unsafe {
            a.gl().clear_color(1.0, 0.0, 0.0, 1.0);
            a.gl().clear(glow::COLOR_BUFFER_BIT);
        }
        assert!(a.is_current());

        let mut b = GlContext::new().expect("context b");
        b.resize(8, 8).expect("resize b");
        unsafe {
            b.gl().clear_color(0.0, 0.0, 1.0, 1.0);
            b.gl().clear(glow::COLOR_BUFFER_BIT);
        }
        // Creating b makes it current and displaces a.
        assert!(b.is_current());
        assert!(!a.is_current());

        // Resizing the non-current context must preserve b as current.
        a.resize(16, 16).expect("resize a while b current");
        assert_eq!(a.drawing_size(), (16, 16));
        assert!(b.is_current(), "resize must preserve the current context");
        assert!(!a.is_current());

        // Explicitly clear a with its new viewport, then switch back to b.
        a.make_current().expect("make a current");
        assert!(a.is_current() && !b.is_current());
        unsafe {
            a.gl().viewport(0, 0, 16, 16);
            a.gl().clear_color(1.0, 0.0, 0.0, 1.0);
            a.gl().clear(glow::COLOR_BUFFER_BIT);
        }
        b.make_current().expect("make b current");
        assert!(b.is_current() && !a.is_current());
        unsafe {
            b.gl().viewport(0, 0, 8, 8);
            b.gl().clear_color(0.0, 0.0, 1.0, 1.0);
            b.gl().clear(glow::COLOR_BUFFER_BIT);
        }

        // Reading a while b is current temporarily switches to a, returns
        // a's pixels, and restores b as current.
        let (w, h, pixels) = a.read_pixels_rgba().expect("read a");
        assert_eq!((w, h), (16, 16));
        assert_eq!(pixels.len(), 16 * 16 * 4);
        assert_redish(pixel(&pixels, w, 0, 0), "a pixel");
        assert!(
            b.is_current(),
            "readback on another context must restore the current binding"
        );
        assert!(!a.is_current());

        let (w, h, pixels) = b.read_pixels_rgba().expect("read b");
        assert_eq!((w, h), (8, 8));
        assert_blueish(pixel(&pixels, w, 0, 0), "b pixel");
        assert!(b.is_current());

        // GL errors are per-context: generate INVALID_ENUM on a, switch to b,
        // and confirm a.get_error() reads a's error without disturbing b.
        a.make_current().expect("make a current for error");
        unsafe {
            a.gl().enable(0x7FFF_FFF0);
        }
        b.make_current().expect("make b current again");
        assert!(b.is_current());
        assert_eq!(a.get_error(), glow::INVALID_ENUM);
        assert!(b.is_current(), "get_error must restore current context");
        assert_eq!(a.get_error(), glow::NO_ERROR);
        assert_eq!(b.get_error(), glow::NO_ERROR);
        assert!(b.is_current());

        // Dropping the non-current context must not clear b's current state.
        drop(a);
        assert!(b.is_current());
        let (w, h, pixels) = b.read_pixels_rgba().expect("read b after drop a");
        assert_eq!((w, h), (8, 8));
        assert_blueish(pixel(&pixels, w, 0, 0), "b pixel after drop a");
        drop(b);

        // A fresh context still comes up cleanly after both were dropped.
        let mut c = GlContext::new().expect("context c");
        assert!(c.is_current());
        c.resize(4, 4).expect("resize c");
        unsafe {
            c.gl().clear_color(0.0, 1.0, 0.0, 1.0);
            c.gl().clear(glow::COLOR_BUFFER_BIT);
        }
        let (w, h, pixels) = c.read_pixels_rgba().expect("read c");
        assert_eq!((w, h), (4, 4));
        assert_greenish(pixel(&pixels, w, 3, 3), "c pixel");
    }

    #[test]
    fn gl_engine_region_readback_bounds_flip_and_errors() {
        let mut ctx = GlContext::new().expect("context");
        ctx.resize(8, 4).expect("resize 8x4");
        unsafe {
            let gl = ctx.gl();
            gl.clear_color(1.0, 0.0, 0.0, 1.0);
            gl.clear(glow::COLOR_BUFFER_BIT);
            gl.enable(glow::SCISSOR_TEST);
            gl.scissor(0, 0, 2, 2);
            gl.clear_color(0.0, 0.0, 1.0, 1.0);
            gl.clear(glow::COLOR_BUFFER_BIT);
            gl.disable(glow::SCISSOR_TEST);
        }
        // Bottom-left 2x2 region is blue.
        let region = ctx
            .read_pixels_rgba_region(0, 0, 2, 2)
            .expect("bottom-left region");
        assert_eq!(region.len(), 2 * 2 * 4);
        for y in 0..2 {
            for x in 0..2 {
                assert_blueish(pixel(&region, 2, x, y), "bottom-left region");
            }
        }
        // Top-right 2x2 region is red.
        let region = ctx
            .read_pixels_rgba_region(6, 2, 2, 2)
            .expect("top-right region");
        for y in 0..2 {
            for x in 0..2 {
                assert_redish(pixel(&region, 2, x, y), "top-right region");
            }
        }
        // One-pixel-wide full-height strip checks row flipping in region mode:
        // top-left rows are red, bottom rows are blue.
        let strip = ctx
            .read_pixels_rgba_region(0, 0, 1, 4)
            .expect("strip");
        assert_eq!(strip.len(), 4 * 4);
        assert_redish(pixel(&strip, 1, 0, 0), "strip row 0 (GL top)");
        assert_redish(pixel(&strip, 1, 0, 1), "strip row 1");
        assert_blueish(pixel(&strip, 1, 0, 2), "strip row 2");
        assert_blueish(pixel(&strip, 1, 0, 3), "strip row 3 (GL bottom)");
        // Zero-sized regions return empty without touching GL errors.
        assert!(ctx
            .read_pixels_rgba_region(0, 0, 0, 4)
            .unwrap()
            .is_empty());
        assert!(ctx
            .read_pixels_rgba_region(3, 3, 4, 0)
            .unwrap()
            .is_empty());
        // Out-of-bounds / negative / oversized region requests are rejected.
        assert!(ctx.read_pixels_rgba_region(-1, 0, 1, 1).is_err());
        assert!(ctx.read_pixels_rgba_region(0, -1, 1, 1).is_err());
        assert!(ctx.read_pixels_rgba_region(0, 0, 9, 1).is_err());
        assert!(ctx.read_pixels_rgba_region(7, 3, 2, 1).is_err());
        assert!(ctx.read_pixels_rgba_region(0, 0, 8, 5).is_err());
        assert!(ctx
            .read_pixels_rgba_region(0, 0, MAX_DIMENSION + 1, 1)
            .is_err());
        // Full readback still matches the region path and the caller's
        // PACK_ALIGNMENT (as set through WebGL pixelStorei) is preserved.
        unsafe {
            ctx.gl().pixel_store_i32(glow::PACK_ALIGNMENT, 8);
        }
        let odd = ctx
            .read_pixels_rgba_region(0, 0, 3, 2)
            .expect("odd-width region with alignment 8");
        assert_eq!(odd.len(), 3 * 2 * 4);
        assert_eq!(
            unsafe { ctx.gl().get_parameter_i32(glow::PACK_ALIGNMENT) },
            8,
            "readback must restore caller PACK_ALIGNMENT"
        );
        unsafe {
            ctx.gl().pixel_store_i32(glow::PACK_ALIGNMENT, 4);
        }
        let (w, h, pixels) = ctx.present_readback().expect("present readback");
        assert_eq!((w, h), (8, 4));
        assert_redish(pixel(&pixels, w, 7, 0), "top-right full pixel");
        assert_blueish(pixel(&pixels, w, 0, 3), "bottom-left full pixel");
        assert_eq!(
            unsafe { ctx.gl().get_parameter_i32(glow::PACK_ALIGNMENT) },
            4
        );
    }

    #[test]
    fn gl_engine_recover_replaces_context_and_preserves_size() {
        let mut ctx = GlContext::new().expect("context");
        ctx.resize(24, 16).expect("resize 24x16");
        unsafe {
            ctx.gl().clear_color(1.0, 0.0, 0.0, 1.0);
            ctx.gl().clear(glow::COLOR_BUFFER_BIT);
        }
        assert!(ctx.is_current());
        ctx.recover().expect("recover current context");
        assert!(ctx.is_current(), "recovered context should be current");
        assert_eq!(ctx.drawing_size(), (24, 16));
        let (w, h, _) = ctx.read_pixels_rgba().expect("read after recover");
        assert_eq!((w, h), (24, 16));
        // Fresh context state: clear and read back a new color.
        unsafe {
            let gl = ctx.gl();
            gl.viewport(0, 0, 24, 16);
            gl.clear_color(0.0, 0.0, 1.0, 1.0);
            gl.clear(glow::COLOR_BUFFER_BIT);
        }
        let (w, h, pixels) = ctx.read_pixels_rgba().expect("read blue after recover");
        assert_eq!((w, h), (24, 16));
        assert_blueish(pixel(&pixels, w, 23, 15), "recovered pixel");
        assert!(ctx.gl_strings().0.starts_with("OpenGL ES 3"));

        // Recovering a non-current context preserves the other current one
        // and its surface contents.
        let mut other = GlContext::new().expect("other context");
        other.resize(8, 8).expect("resize other");
        unsafe {
            other.gl().clear_color(0.0, 1.0, 0.0, 1.0);
            other.gl().clear(glow::COLOR_BUFFER_BIT);
        }
        assert!(other.is_current());
        assert!(!ctx.is_current());
        ctx.recover().expect("recover non-current context");
        assert_eq!(ctx.drawing_size(), (24, 16));
        assert!(other.is_current(), "recover must restore other current context");
        assert!(!ctx.is_current());
        let (w, h, pixels) = other.read_pixels_rgba().expect("read other");
        assert_eq!((w, h), (8, 8));
        assert_greenish(pixel(&pixels, w, 0, 0), "other pixel after recover");
        // Recovered context can be made current and used.
        ctx.make_current().expect("make recovered current");
        unsafe {
            ctx.gl().clear_color(1.0, 1.0, 0.0, 1.0);
            ctx.gl().clear(glow::COLOR_BUFFER_BIT);
        }
        let (w, h, pixels) = ctx.read_pixels_rgba().expect("read recovered");
        assert_eq!((w, h), (24, 16));
        let p = pixel(&pixels, w, 0, 0);
        assert!(p[0] >= 250 && p[1] >= 250 && p[2] <= 5 && p[3] == 255, "yellow: {p:?}");
    }

    #[test]
    fn gl_engine_concurrent_threads_display_refcount() {
        use std::sync::{Arc, Barrier};

        let created = Arc::new(Barrier::new(2));
        let dropped_first = Arc::new(Barrier::new(2));
        let created_b = Arc::clone(&created);
        let dropped_b = Arc::clone(&dropped_first);
        let first = std::thread::spawn(move || -> Result<(), String> {
            let mut ctx = GlContext::new()?;
            ctx.resize(16, 16)?;
            unsafe {
                ctx.gl().clear_color(1.0, 0.0, 0.0, 1.0);
                ctx.gl().clear(glow::COLOR_BUFFER_BIT);
            }
            let (w, h, pixels) = ctx.read_pixels_rgba()?;
            if (w, h) != (16, 16) {
                return Err(format!("unexpected shape {w}x{h}"));
            }
            assert_redish(pixel(&pixels, w, 15, 15), "thread A pixel");
            created_b.wait();
            // Drop while the other thread's context is still alive.
            drop(ctx);
            dropped_b.wait();
            Ok(())
        });
        let second = std::thread::spawn(move || -> Result<(), String> {
            let mut ctx = GlContext::new()?;
            ctx.resize(16, 16)?;
            unsafe {
                ctx.gl().clear_color(0.0, 0.0, 1.0, 1.0);
                ctx.gl().clear(glow::COLOR_BUFFER_BIT);
            }
            created.wait();
            // Wait until thread A dropped its context, then keep using ours:
            // the shared EGL display must not have been terminated.
            dropped_first.wait();
            unsafe {
                ctx.gl().clear_color(0.0, 1.0, 0.0, 1.0);
                ctx.gl().clear(glow::COLOR_BUFFER_BIT);
            }
            let (w, h, pixels) = ctx.read_pixels_rgba()?;
            if (w, h) != (16, 16) {
                return Err(format!("unexpected shape {w}x{h}"));
            }
            assert_greenish(pixel(&pixels, w, 0, 0), "thread B pixel after A drop");
            Ok(())
        });
        first
            .join()
            .expect("thread A panicked")
            .expect("thread A GL failed");
        second
            .join()
            .expect("thread B panicked")
            .expect("thread B GL failed");

        // Main thread can still create a context after both worker contexts
        // (and their display references) went away.
        let mut ctx = GlContext::new().expect("main context after workers");
        ctx.resize(8, 8).expect("resize main");
        unsafe {
            ctx.gl().clear_color(0.0, 1.0, 0.0, 1.0);
            ctx.gl().clear(glow::COLOR_BUFFER_BIT);
        }
        let (w, h, pixels) = ctx.read_pixels_rgba().expect("main readback");
        assert_eq!((w, h), (8, 8));
        assert_greenish(pixel(&pixels, w, 7, 7), "main pixel");
    }
}

#[cfg(all(test, not(target_os = "linux")))]
mod tests {
    use super::*;

    #[test]
    fn gl_engine_unsupported_is_a_clear_error() {
        let err = GlContext::new().err().expect("must be unsupported");
        assert!(err.contains("not supported"), "unexpected error: {err}");
    }
}
