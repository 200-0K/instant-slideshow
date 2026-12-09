//! Video slides: libmpv decodes (with hardware decoding where it can) and
//! draws each frame into a texture of ours, which is then shown like any
//! picture: fitted, zoomed and rotated by the same code.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use glow::HasContext;
use glutin::display::GlDisplay;

use crate::media::loader::Wake;
use crate::media::mpv::{Event, Mpv, Render, Value};
use crate::media::still::fit;

use super::gfx::Gfx;

const P_DURATION: u64 = 1;
const P_TIME: u64 = 2;
const P_PAUSE: u64 = 3;
const P_EOF: u64 = 4;
const P_WIDTH: u64 = 5;
const P_HEIGHT: u64 = 6;

/// The framebuffer mpv draws into, and its texture.
struct Target {
    fbo: glow::Framebuffer,
    id: egui::TextureId,
    size: (u32, u32),
}

pub struct Video {
    // Dropped before `mpv`, as libmpv requires.
    render: Option<Render>,
    mpv: Mpv,
    target: Option<Target>,
    frame_ready: Arc<AtomicBool>,
    /// mpv has a frame for us that is not drawn yet.
    frame_due: bool,
    wake: Wake,
    /// The collection item playing (or about to).
    pub item: Option<u32>,
    pending: Option<String>,
    pub duration: f64,
    pub position: f64,
    pub paused: bool,
    pub size: Option<(u32, u32)>,
    pub error: Option<String>,
    /// Times it played to the end since it was loaded.
    pub plays: u32,
    pub has_frame: bool,
    /// mpv opened the current file (it may have no video track).
    loaded: bool,
    pub volume: f64,
    pub muted: bool,
}

/// What changed in one pump.
#[derive(Default)]
pub struct Changes {
    pub redraw: bool,
    /// Played to the end just now.
    pub ended: bool,
}

impl Video {
    /// `software`: the GL renderer is a software one, on which mpv's full
    /// pipeline is slow and (with Mesa's llvmpipe) unreliable.
    pub fn new(volume: f64, muted: bool, software: bool, wake: Wake) -> Result<Video, String> {
        let vol = format!("{}", volume.clamp(0.0, 100.0));
        let options = [
            ("vo", "libmpv"),
            ("hwdec", "auto-safe"),
            // Hold the last frame at the end; the slideshow decides what next.
            ("keep-open", "yes"),
            ("idle", "yes"),
            ("config", "no"),
            ("terminal", "no"),
            ("input-default-bindings", "no"),
            ("input-vo-keyboard", "no"),
            ("osc", "no"),
            ("osd-level", "0"),
            ("load-scripts", "no"),
            ("ytdl", "no"),
            ("audio-display", "no"),
            ("volume", vol.as_str()),
            ("mute", if muted { "yes" } else { "no" }),
        ];
        let mut options = options.to_vec();
        if software {
            options.push(("gpu-dumb-mode", "yes"));
        }
        let mpv = Mpv::new(&options, wake.clone())?;
        for (id, name, v) in [
            (P_DURATION, "duration", Value::Double(0.0)),
            (P_TIME, "time-pos", Value::Double(0.0)),
            (P_PAUSE, "pause", Value::Flag(false)),
            (P_EOF, "eof-reached", Value::Flag(false)),
            (P_WIDTH, "dwidth", Value::Int(0)),
            (P_HEIGHT, "dheight", Value::Int(0)),
        ] {
            mpv.observe(id, name, &v)?;
        }
        Ok(Video {
            render: None,
            mpv,
            target: None,
            frame_ready: Arc::new(AtomicBool::new(false)),
            frame_due: false,
            wake,
            item: None,
            pending: None,
            duration: 0.0,
            position: 0.0,
            paused: false,
            size: None,
            error: None,
            plays: 0,
            has_frame: false,
            loaded: false,
            volume: volume.clamp(0.0, 100.0),
            muted,
        })
    }

    pub fn load(&mut self, id: u32, path: &Path) {
        self.item = Some(id);
        self.pending = Some(path.to_string_lossy().into_owned());
        self.duration = 0.0;
        self.position = 0.0;
        self.size = None;
        self.error = None;
        self.plays = 0;
        self.has_frame = false;
        self.loaded = false;
        self.frame_due = false;
        self.paused = false;
    }

    /// Stop and let go of the file (it may be about to be deleted).
    pub fn stop(&mut self) {
        if self.item.take().is_some() {
            let _ = self.mpv.command(&["stop"]);
        }
        self.pending = None;
        self.has_frame = false;
        self.loaded = false;
    }

    pub fn set_pause(&mut self, paused: bool) {
        self.paused = paused;
        let _ = self.mpv.set_flag("pause", paused);
    }

    /// Jump to `seconds`; `exact` for the final position of a drag.
    pub fn seek(&mut self, seconds: f64, exact: bool) {
        let t = format!("{:.3}", seconds.max(0.0));
        let _ = self.mpv.command_async(&["seek", &t, if exact { "absolute+exact" } else { "absolute+keyframes" }]);
        self.position = seconds;
    }

    pub fn restart(&mut self) {
        let _ = self.mpv.command(&["seek", "0", "absolute+exact"]);
        self.set_pause(false);
    }

    pub fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
        let _ = self.mpv.set_flag("mute", muted);
    }

    pub fn set_volume(&mut self, v: f64) {
        self.volume = v.clamp(0.0, 100.0);
        let _ = self.mpv.set_double("volume", self.volume);
    }

    /// Handle mpv's events and draw a new frame if one is due.  `bound` is
    /// the largest size the frame needs (the screen).
    pub fn pump(&mut self, gfx: Option<&mut Gfx>, bound: (u32, u32)) -> Changes {
        let mut ch = Changes::default();
        while let Some(ev) = self.mpv.next_event() {
            match ev {
                Event::FileLoaded => {
                    // Only once the current file was sent: an earlier one's
                    // event may still be queued.
                    self.loaded = self.item.is_some() && self.pending.is_none();
                    ch.redraw = true;
                }
                Event::EndFile { error: Some(e) } if self.item.is_some() => {
                    self.error = Some(e);
                    ch.redraw = true;
                }
                Event::EndFile { .. } | Event::Shutdown => {}
                Event::Property { id, value } => {
                    match (id, value) {
                        (P_DURATION, Value::Double(d)) => self.duration = d,
                        (P_TIME, Value::Double(t)) => self.position = t,
                        (P_PAUSE, Value::Flag(p)) => self.paused = p,
                        (P_EOF, Value::Flag(true)) if self.item.is_some() && (self.has_frame || self.loaded) => {
                            self.plays += 1;
                            ch.ended = true;
                        }
                        (P_WIDTH, Value::Int(w)) if w > 0 => self.size = Some((w as u32, self.size.map_or(0, |s| s.1))),
                        (P_HEIGHT, Value::Int(h)) if h > 0 => self.size = Some((self.size.map_or(0, |s| s.0), h as u32)),
                        _ => {}
                    }
                    ch.redraw = true;
                }
            }
        }
        let Some(gfx) = gfx else { return ch };
        if self.render.is_none() {
            let display = gfx.display.clone();
            let ready = self.frame_ready.clone();
            let wake = self.wake.clone();
            let on_frame: Wake = Arc::new(move || {
                ready.store(true, Ordering::Release);
                wake();
            });
            match Render::new(&self.mpv, Box::new(move |name| display.get_proc_address(name)), on_frame) {
                Ok(r) => self.render = Some(r),
                Err(e) => {
                    self.error = Some(e);
                    return ch;
                }
            }
        }
        // The render context must exist before a file is loaded.
        if let Some(path) = self.pending.take() {
            if let Err(e) = self.mpv.command(&["loadfile", &path, "replace"]) {
                self.error = Some(e);
            }
            let _ = self.mpv.set_flag("pause", false);
        }
        if self.frame_ready.swap(false, Ordering::AcqRel) && self.render.as_ref().is_some_and(Render::update) {
            self.frame_due = true;
        }
        // Draw at once: mpv waits only briefly for each frame.  Until the
        // picture size is known, draw at the bound's size.
        if self.frame_due && self.item.is_some() {
            let size = self.size.filter(|s| s.0 > 0 && s.1 > 0).map_or(bound, |s| fit(s, bound, false));
            let (fbo, (w, h)) = self.target(gfx, size);
            clean_state(&gfx.gl);
            if let Some(render) = &self.render
                && let Err(e) = render.render(fbo, w, h)
            {
                log::warn!("{e}");
            }
            // SAFETY: restore the default framebuffer for egui.
            unsafe { gfx.gl.bind_framebuffer(glow::FRAMEBUFFER, None) };
            self.frame_due = false;
            self.has_frame = true;
            ch.redraw = true;
        }
        ch
    }

    /// The framebuffer for frames of `size`, (re)made as needed.
    fn target(&mut self, gfx: &mut Gfx, size: (u32, u32)) -> (u32, (u32, u32)) {
        if let Some(t) = &self.target
            && t.size == size
        {
            return (t.fbo.0.get(), size);
        }
        let gl = gfx.gl.clone();
        // SAFETY: plain object creation on the current context.
        let (fbo, tex) = unsafe {
            let tex = gl.create_texture().expect("creating a texture");
            gl.bind_texture(glow::TEXTURE_2D, Some(tex));
            gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA8 as i32,
                size.0 as i32,
                size.1 as i32,
                0,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(None),
            );
            for (k, v) in [
                (glow::TEXTURE_MIN_FILTER, glow::LINEAR),
                (glow::TEXTURE_MAG_FILTER, glow::LINEAR),
                (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE),
                (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
            ] {
                gl.tex_parameter_i32(glow::TEXTURE_2D, k, v as i32);
            }
            gl.bind_texture(glow::TEXTURE_2D, None);
            let fbo = gl.create_framebuffer().expect("creating a framebuffer");
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
            gl.framebuffer_texture_2d(glow::FRAMEBUFFER, glow::COLOR_ATTACHMENT0, glow::TEXTURE_2D, Some(tex), 0);
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            (fbo, tex)
        };
        let id = match self.target.take() {
            Some(old) => {
                // SAFETY: the old framebuffer is ours and unused now.
                unsafe { gl.delete_framebuffer(old.fbo) };
                gfx.painter.replace_native_texture(old.id, tex);
                old.id
            }
            None => gfx.painter.register_native_texture(tex),
        };
        self.target = Some(Target { fbo, id, size });
        (fbo.0.get(), size)
    }

    /// The frame to draw, and the size to lay it out at.
    pub fn texture(&self) -> Option<(egui::TextureId, (u32, u32))> {
        let t = self.target.as_ref()?;
        (self.has_frame && self.item.is_some()).then(|| (t.id, self.size.unwrap_or(t.size)))
    }

    /// Free the GL objects (on the GL thread).
    pub fn dispose(mut self, gfx: &mut Gfx) {
        self.render = None;
        if let Some(t) = self.target.take() {
            // SAFETY: ours, and no longer drawn.
            unsafe { gfx.gl.delete_framebuffer(t.fbo) };
            gfx.painter.free_texture(t.id);
        }
    }
}

/// mpv sets the state each of its passes needs, but some of its steps
/// (clearing, copying a cached frame) assume state egui leaves changed.
fn clean_state(gl: &glow::Context) {
    // SAFETY: plain state changes on the current context.
    unsafe {
        gl.disable(glow::SCISSOR_TEST);
        gl.disable(glow::FRAMEBUFFER_SRGB);
        gl.color_mask(true, true, true, true);
    }
}
