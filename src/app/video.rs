//! Video slides: libmpv decodes (with hardware decoding where it can) and
//! draws each frame into a texture of ours, which is then shown like any
//! picture: fitted, zoomed and rotated by the same code.
//!
//! mpv's events say nothing about which file they belong to, so they are
//! told apart by their order: mpv answers our `loadfile` before it starts
//! that file, and ends one file before it starts the next.  Until the new
//! file has shown its first frame, what mpv draws is the old file's, so it
//! goes into a second framebuffer while the first keeps the old picture up.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use glow::HasContext;
use glutin::display::GlDisplay;

use crate::media::loader::Wake;
use crate::media::mpv::{Event, Mpv, Render, Value};
use crate::media::still::fit;

use super::gfx::Gfx;

const P_DURATION: u64 = 1;
const P_TIME: u64 = 2;
const P_EOF: u64 = 3;
const P_WIDTH: u64 = 4;
const P_HEIGHT: u64 = 5;
const P_ROTATE: u64 = 6;
/// Not observed: read once the file plays, to learn whether it has a picture.
const P_VID: u64 = 7;
/// mpv's playback core stopped: paused, opening or seeking, or at an end.
const P_IDLE: u64 = 8;
/// mpv paused to fill its cache (a network stream).
const P_CACHE: u64 = 9;
/// Not observed: read once the file shows its first frame (see `on_property`).
const P_INTERLACED: u64 = 10;
/// mpv is seeking, or opening the file: the position waits for the data.
const P_SEEKING: u64 = 11;

/// A file that shows nothing this long after it was asked for is given up,
/// so the slideshow never stops on it; one whose playback stopped this long
/// has ended (see `NEAR_END`).
const STALL: Duration = Duration::from_secs(10);
/// The same for one whose seek has not finished.  A seek can take long:
/// over 15 seconds to decode up to an exact position far into a file with
/// few keyframes, or for a sleeping disk to answer.  A network drive that
/// stops answering is given up after about a minute by the system too.
const SEEK_STALL: Duration = Duration::from_secs(60);

/// mpv may stop without ever saying the file ended (libmpv 0.37): at the
/// very end of a file with sound, when a seek while paused landed at or past
/// the last frame, or at the real end of a file cut off before the end its
/// header claims, after a seek while paused past that.  A file that plays
/// this near its end (seconds) and whose position has not moved for `STUCK`
/// has ended all the same.  So has one, anywhere, whose position has not
/// moved for `STALL` while mpv's core stopped (not paused, seeking, nor
/// filling its cache): a still picture keeps the core busy, with sound or
/// without.
const NEAR_END: f64 = 0.5;
const STUCK: Duration = Duration::from_millis(1500);
/// A seek goes no nearer the end than this (seconds), so it lands on a
/// frame before the last one at any common frame rate.
const SEEK_END: f64 = 0.25;

/// The framebuffer mpv draws into, and its texture.
struct Target {
    fbo: glow::Framebuffer,
    id: egui::TextureId,
    size: (u32, u32),
}

/// How far mpv has got with the file we asked for.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Phase {
    /// Asked for (or about to be); mpv's events are still the old file's.
    Waiting,
    /// mpv took the `loadfile`: the next file it starts is ours.
    Starting,
    /// mpv plays our file: its events are ours.
    Playing,
    /// Our file ended, failed or was stopped (or none was asked for).
    Done,
}

pub struct Video {
    // Dropped before `mpv`, as libmpv requires.
    render: Option<Render>,
    mpv: Mpv,
    /// mpv draws into the back framebuffer, which becomes the front (shown)
    /// one once it holds a frame of the current file.
    targets: [Option<Target>; 2],
    front: usize,
    /// The item whose frame the front framebuffer holds: the current one,
    /// or, while that opens, the one before (for the viewer to hold).
    shown: Option<u32>,
    /// The front frame is the current file's since it was (re)loaded.
    fresh: bool,
    frame_ready: Arc<AtomicBool>,
    /// mpv has a frame for us that is not drawn yet.
    frame_due: bool,
    wake: Wake,
    /// The collection item playing (or about to).
    pub item: Option<u32>,
    pending: Option<String>,
    /// Tags each `loadfile`, so mpv's answer to an older one is ignored.
    load_tag: u64,
    phase: Phase,
    /// Our file plays and has a picture: what mpv draws now is its own.
    live: bool,
    asked_at: Instant,
    /// mpv's pause, as last set.
    paused: bool,
    /// When the position last moved, or playing was last asked for (see
    /// `ended_at`).
    moved_at: Instant,
    /// mpv's core stopped, whether to fill its cache, and whether it seeks.
    /// mpv's own state, kept from file to file: it only reports changes.
    idle: bool,
    buffering: bool,
    seeking: bool,
    /// The length mpv gives (0 when not known), and the one shown: shorter
    /// once the file stopped short of it (see `pump`).
    length: f64,
    pub duration: f64,
    pub position: f64,
    /// Played to the end: mpv holds the last frame.
    pub eof: bool,
    /// The file has sound but no picture.
    pub no_video: bool,
    /// The picture's size as mpv outputs it, and how far mpv turns it
    /// (degrees clockwise).  Kept from file to file: mpv only reports
    /// changes, so the next file of the same size reports nothing.
    out: (i64, i64, i64),
    pub error: Option<String>,
    /// mpv could not render into our OpenGL context: every file fails, and
    /// trying again would only fail again.
    render_failed: Option<String>,
    /// Times it played to the end since it was loaded.
    pub plays: u32,
    pub volume: f64,
    pub muted: bool,
}

impl Video {
    /// `software`: the GL renderer is a software one, on which mpv's full
    /// pipeline is slow and (with Mesa's llvmpipe) unreliable.
    pub fn new(volume: f64, muted: bool, software: bool, wake: Wake) -> Result<Video, String> {
        let vol = format!("{}", volume.clamp(0.0, 100.0));
        let options = [
            ("vo", "libmpv"),
            ("hwdec", "auto-safe"),
            // Hold the last frame at the end, still playing: the slideshow
            // decides what comes next, and seeking back plays on.
            ("keep-open", "yes"),
            ("keep-open-pause", "no"),
            // Hand each frame over when it is due rather than 50 ms early,
            // so drawing it never has to wait (see `Render::render`).
            ("video-timing-offset", "0"),
            ("idle", "yes"),
            ("config", "no"),
            ("terminal", "no"),
            ("input-default-bindings", "no"),
            ("input-vo-keyboard", "no"),
            ("osc", "no"),
            ("osd-level", "0"),
            ("load-scripts", "no"),
            ("ytdl", "no"),
            // No looking for subtitle, sound or cover files beside the video:
            // that lists its whole folder first, which on a network share
            // or a big phone dump leaves a black box for seconds.
            ("sub-auto", "no"),
            ("audio-file-auto", "no"),
            ("cover-art-auto", "no"),
            ("audio-display", "no"),
            // With no sound device, a file without a picture plays silently
            // for its length rather than failing.
            ("audio-fallback-to-null", "yes"),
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
            (P_EOF, "eof-reached", Value::Flag(false)),
            (P_WIDTH, "dwidth", Value::Int(0)),
            (P_HEIGHT, "dheight", Value::Int(0)),
            (P_ROTATE, "video-out-params/rotate", Value::Int(0)),
            (P_IDLE, "core-idle", Value::Flag(false)),
            (P_CACHE, "paused-for-cache", Value::Flag(false)),
            (P_SEEKING, "seeking", Value::Flag(false)),
        ] {
            mpv.observe(id, name, &v)?;
        }
        Ok(Video {
            render: None,
            mpv,
            targets: [None, None],
            front: 0,
            shown: None,
            fresh: false,
            frame_ready: Arc::new(AtomicBool::new(false)),
            frame_due: false,
            wake,
            item: None,
            pending: None,
            load_tag: 0,
            phase: Phase::Done,
            live: false,
            asked_at: Instant::now(),
            paused: false,
            moved_at: Instant::now(),
            idle: false,
            buffering: false,
            seeking: false,
            length: 0.0,
            duration: 0.0,
            position: 0.0,
            eof: false,
            no_video: false,
            out: (0, 0, 0),
            error: None,
            render_failed: None,
            plays: 0,
            volume: volume.clamp(0.0, 100.0),
            muted,
        })
    }

    pub fn load(&mut self, id: u32, path: &Path) {
        // Deinterlacing is for the files that need it (see `on_property`).
        let _ = self.mpv.command(0, &["set", "deinterlace", "no"]);
        self.item = Some(id);
        self.fresh = false;
        self.pending = Some(path.to_string_lossy().into_owned());
        self.load_tag += 1;
        self.phase = Phase::Waiting;
        self.live = false;
        self.asked_at = Instant::now();
        self.moved_at = self.asked_at;
        self.length = 0.0;
        self.duration = 0.0;
        self.position = 0.0;
        self.eof = false;
        self.no_video = false;
        self.error = None;
        self.plays = 0;
    }

    /// Stop and let go of the file (it may be about to be deleted).
    pub fn stop(&mut self) {
        if self.item.take().is_some() {
            let _ = self.mpv.command(0, &["stop"]);
        }
        self.pending = None;
        self.phase = Phase::Done;
        self.live = false;
    }

    /// Play on as item `id` of a slideshow rebuilt around the same file (in
    /// another order, see `Viewer::adopt`), or with None let go of the file:
    /// the old slideshow's item numbers mean nothing there.  `held` is the
    /// old and new number of the slide held on screen while the file opens,
    /// whose last frame the front framebuffer may hold.
    pub fn adopt(&mut self, id: Option<u32>, held: Option<(u32, u32)>) {
        let renumber = [self.item.zip(id), held];
        if id.is_none() {
            self.stop();
        }
        self.item = id;
        self.shown = self.shown.and_then(|s| renumber.into_iter().flatten().find(|&(old, _)| old == s)).map(|(_, new)| new);
    }

    /// mpv never pauses or resumes by itself (`keep-open-pause=no`), so
    /// this is the one place its pause state is decided.
    pub fn set_pause(&mut self, paused: bool) {
        let _ = self.mpv.set_flag("pause", paused);
        self.paused = paused;
        self.moved_at = Instant::now();
    }

    /// Jump to `seconds`; `exact` for the final position of a drag.  From
    /// there the file plays to its end before the slideshow moves on, as
    /// if it had not played yet.
    pub fn seek(&mut self, seconds: f64, exact: bool) {
        let at = seek_target(seconds, self.duration);
        let t = format!("{at:.3}");
        let _ = self.mpv.command(0, &["seek", &t, if exact { "absolute+exact" } else { "absolute+keyframes" }]);
        self.position = at;
        self.moved_at = Instant::now();
        self.eof = false;
        self.plays = 0;
    }

    /// Play from the start.
    pub fn restart(&mut self) {
        let _ = self.mpv.command(0, &["seek", "0", "absolute+exact"]);
        self.set_pause(false);
        self.eof = false;
    }

    pub fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
        let _ = self.mpv.set_flag("mute", muted);
    }

    pub fn set_volume(&mut self, v: f64) {
        self.volume = v.clamp(0.0, 100.0);
        let _ = self.mpv.set_double("volume", self.volume);
    }

    /// Whether the current file shows something: its own frame, or why it
    /// has none.
    pub fn has_picture(&self) -> bool {
        self.item.is_some() && (self.fresh || self.no_video || self.error.is_some())
    }

    /// Whether the current file failed to play, as opposed to the player
    /// (no way to draw, see `render_failed`), which fails every file.
    pub fn file_failed(&self) -> bool {
        self.item.is_some() && self.error.is_some() && self.render_failed.is_none()
    }

    /// When the current file is given up if it still shows nothing.
    fn give_up_at(&self) -> Option<Instant> {
        (self.item.is_some() && !self.has_picture()).then_some(self.asked_at + STALL)
    }

    /// When the current file counts as ended though mpv has not said so: it
    /// plays, and stopped (see `NEAR_END`).
    fn ended_at(&self) -> Option<Instant> {
        let playing = self.phase == Phase::Playing && (self.live || self.no_video) && !self.paused;
        if playing && !self.eof && self.error.is_none() {
            stopped_at(self.position, self.duration, (self.idle, self.buffering, self.seeking), self.moved_at)
        } else {
            None
        }
    }

    /// The next moment the player changes on its own, with no word from
    /// mpv to wake the app.
    pub fn deadline(&self) -> Option<Instant> {
        self.give_up_at().into_iter().chain(self.ended_at()).min()
    }

    /// Handle mpv's events and draw a new frame if one is due.  `bound` is
    /// the largest size the frame needs (the screen).  Returns whether the
    /// slide needs drawing again.
    pub fn pump(&mut self, gfx: Option<&mut Gfx>, bound: (u32, u32)) -> bool {
        let mut redraw = false;
        while let Some(ev) = self.mpv.next_event() {
            redraw |= self.on_event(ev);
        }
        let now = Instant::now();
        if self.give_up_at().is_some_and(|t| now >= t) {
            self.error = Some(format!("no picture after {} seconds", STALL.as_secs()));
            redraw = true;
        }
        // As at a real end: the viewer plays it again or moves on.
        if self.ended_at().is_some_and(|t| now >= t) {
            log::info!("the video stopped at {:.2} s of {:.2} s: taken as its end", self.position, self.duration);
            // The file ends there, whatever its header said: the seek bar
            // shows what there is to see.  Not where a seek never got.
            if !self.seeking {
                self.duration = self.position;
            }
            self.eof = true;
            self.plays += 1;
            redraw = true;
        }
        let Some(gfx) = gfx else { return redraw };
        if self.render.is_none() {
            if self.render_failed.is_none() {
                self.render_failed = self.start_render(gfx).err();
            }
            if let Some(e) = &self.render_failed {
                // Each file loaded fails, once: nothing else changes.
                let fresh = self.item.is_some() && self.error.is_none();
                if fresh {
                    self.error = Some(e.clone());
                    self.pending = None;
                }
                return redraw || fresh;
            }
        }
        // The render context must exist before a file is loaded.
        if let Some(path) = self.pending.take()
            && let Err(e) = self.mpv.command(self.load_tag, &["loadfile", &path, "replace"])
        {
            self.error = Some(e);
            self.phase = Phase::Done;
        }
        if self.frame_ready.swap(false, Ordering::AcqRel) && self.render.as_ref().is_some_and(Render::update) {
            self.frame_due = true;
        }
        let size = self.frame_size(bound);
        // A new size (the file's, or the screen's) needs the frame again.
        if self.live && self.targets[self.front].as_ref().is_some_and(|t| t.size != size) {
            self.frame_due = true;
        }
        // Draw whatever mpv hands over, even an old file's frame: mpv waits
        // for each frame to be taken before it moves on.
        if self.frame_due {
            self.frame_due = false;
            redraw |= self.draw(gfx, size);
        }
        redraw
    }

    /// Make mpv's render context on our OpenGL context.
    fn start_render(&mut self, gfx: &Gfx) -> Result<(), String> {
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
                log::warn!("{e}");
                return Err(e);
            }
        }
        Ok(())
    }

    fn on_event(&mut self, ev: Event) -> bool {
        match ev {
            Event::CommandReply { tag, error } if tag == self.load_tag && self.phase == Phase::Waiting => match error {
                Some(e) => {
                    self.error = Some(e);
                    self.phase = Phase::Done;
                }
                None => self.phase = Phase::Starting,
            },
            Event::StartFile if self.phase == Phase::Starting => self.phase = Phase::Playing,
            Event::EndFile { error } if self.phase == Phase::Playing => {
                self.phase = Phase::Done;
                self.live = false;
                if error.is_some() {
                    self.error = error;
                }
            }
            // Its first frame is up if it has a picture: ask whether it has.
            Event::PlaybackRestart if self.phase == Phase::Playing && !self.live && !self.no_video => {
                let _ = self.mpv.get(P_VID, "vid", &Value::Str(String::new()));
            }
            Event::Property { id, value } => self.on_property(id, value),
            _ => return false,
        }
        true
    }

    fn on_property(&mut self, id: u64, value: Value) {
        let int = |v: Value| if let Value::Int(n) = v { n } else { 0 };
        match (id, value) {
            (P_WIDTH, v) => self.out.0 = int(v),
            (P_HEIGHT, v) => self.out.1 = int(v),
            (P_ROTATE, v) => self.out.2 = int(v),
            (P_IDLE, Value::Flag(b)) => self.idle = b,
            (P_CACHE, Value::Flag(b)) => self.buffering = b,
            (P_SEEKING, Value::Flag(b)) => self.seeking = b,
            // The rest describe the file playing, which may not be ours yet.
            _ if self.phase != Phase::Playing => {}
            (P_DURATION, Value::Double(d)) => {
                self.length = d;
                self.duration = d;
            }
            (P_TIME, Value::Double(t)) => {
                self.position = t;
                self.moved_at = Instant::now();
                self.duration = shown_length(self.duration, self.length, t);
            }
            (P_EOF, Value::Flag(eof)) => {
                if eof && !self.eof {
                    self.plays += 1;
                }
                self.eof = eof;
            }
            // A track number, or "no"; "auto" means the file is already
            // ending (it failed), and the error follows.
            (P_VID, Value::Str(vid)) => {
                self.no_video = vid == "no";
                // From now on mpv draws this file: draw its first frame.
                self.live = vid.parse::<u32>().is_ok();
                self.frame_due |= self.live;
                if self.live {
                    let _ = self.mpv.get(P_INTERLACED, "video-frame-info/interlaced", &Value::Flag(false));
                }
            }
            // Interlaced video (from a camcorder, say) shows combs on what
            // moves unless deinterlaced.  Not every file: an older libmpv
            // would filter progressive video too, at a cost in sharpness and
            // speed.  Asked once: deinterlaced frames say they are not.
            (P_INTERLACED, Value::Flag(true)) => {
                let _ = self.mpv.command(0, &["set", "deinterlace", "yes"]);
            }
            _ => {}
        }
    }

    /// The size to draw frames at: the picture's own, turned as mpv turns
    /// it, within `bound`.
    fn frame_size(&self, bound: (u32, u32)) -> (u32, u32) {
        let (w, h, rotate) = self.out;
        let (w, h) = if rotate.rem_euclid(180) == 90 { (h, w) } else { (w, h) };
        if w > 0 && h > 0 { fit((w as u32, h as u32), bound, false) } else { bound }
    }

    /// Draw mpv's frame into the back framebuffer; once mpv draws the
    /// current file, that becomes the front one.  Returns whether the shown
    /// frame changed.
    fn draw(&mut self, gfx: &mut Gfx, size: (u32, u32)) -> bool {
        let back = 1 - self.front;
        let fbo = self.target(gfx, back, size);
        let Some(render) = &self.render else { return false };
        clean_state(&gfx.gl);
        let drawn = render.render(fbo, size.0, size.1);
        // SAFETY: restore the default framebuffer for egui.
        unsafe { gfx.gl.bind_framebuffer(glow::FRAMEBUFFER, None) };
        match drawn {
            Err(e) => {
                log::warn!("{e}");
                false
            }
            Ok(()) if self.live => {
                self.front = back;
                self.shown = self.item;
                self.fresh = true;
                true
            }
            Ok(()) => false,
        }
    }

    /// Framebuffer `slot` for frames of `size`, (re)made as needed.
    fn target(&mut self, gfx: &mut Gfx, slot: usize, size: (u32, u32)) -> u32 {
        if let Some(t) = &self.targets[slot]
            && t.size == size
        {
            return t.fbo.0.get();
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
        // The old one goes now: egui's painter would keep a texture it
        // replaces until the app quits, one per change of frame size.
        if let Some(old) = self.targets[slot].take() {
            free(gfx, old);
        }
        let id = gfx.painter.register_native_texture(tex);
        self.targets[slot] = Some(Target { fbo, id, size });
        fbo.0.get()
    }

    /// The current file's frame, if `id` is the current file and it has
    /// one, and the size to lay it out at.  None once the file failed, so
    /// the viewer says why instead.
    pub fn picture(&self, id: u32) -> Option<(egui::TextureId, (u32, u32))> {
        if self.item == Some(id) && self.fresh && self.error.is_none() { self.held(id) } else { None }
    }

    /// The last frame drawn of `id`, to hold on screen while the next file
    /// (or `id` again, from the start) opens.
    pub fn held(&self, id: u32) -> Option<(egui::TextureId, (u32, u32))> {
        let t = self.targets[self.front].as_ref()?;
        (self.shown == Some(id)).then_some((t.id, t.size))
    }

    /// Free the GL objects (on the GL thread).
    pub fn dispose(mut self, gfx: &mut Gfx) {
        self.render = None;
        for t in self.targets.iter_mut().filter_map(Option::take) {
            free(gfx, t);
        }
    }
}

/// Delete a framebuffer and its texture.  A frame already drawn with the
/// texture is unaffected: OpenGL deletes it once that frame is done with it.
fn free(gfx: &mut Gfx, t: Target) {
    // SAFETY: ours; egui looks texture ids up afresh each frame.
    unsafe { gfx.gl.delete_framebuffer(t.fbo) };
    gfx.painter.free_texture(t.id);
}

/// When a file playing at `position` of `duration` seconds, whose position
/// last moved at `moved_at`, has ended though mpv has not said so: soon near
/// its end, and later anywhere while mpv's core is `idle`, other than to
/// fill its cache (`buffering`), and much later while it is `seeking`.
/// None while it plays on, or may be waiting on a slow network.
fn stopped_at(position: f64, duration: f64, (idle, buffering, seeking): (bool, bool, bool), moved_at: Instant) -> Option<Instant> {
    if duration > 0.0 && position >= duration - NEAR_END {
        Some(moved_at + STUCK)
    } else {
        (idle && !buffering).then_some(moved_at + if seeking { SEEK_STALL } else { STALL })
    }
}

/// The length to show of a file whose length is `length` (0 when not
/// known), shown as `shown`, once it plays at `position`.  A file taken to
/// end where it stopped short of its length gets it back by playing on past
/// there: that was a slow disk.  Not for the fraction of a second by which
/// the end of a cut-off file differs from one play to the next.
fn shown_length(shown: f64, length: f64, position: f64) -> f64 {
    if shown != length && position > shown + NEAR_END { length } else { shown }
}

/// Where a seek to `seconds` goes in a file of `duration` seconds (0 when
/// not known yet): not past the last frame, nor before the start.
fn seek_target(seconds: f64, duration: f64) -> f64 {
    let last = if duration > 0.0 { duration - SEEK_END } else { f64::INFINITY };
    seconds.min(last).max(0.0)
}

/// libmpv expects OpenGL's default state for these; egui leaves them changed.
fn clean_state(gl: &glow::Context) {
    // SAFETY: plain state changes on the current context.
    unsafe {
        gl.disable(glow::BLEND);
        gl.disable(glow::SCISSOR_TEST);
        gl.disable(glow::FRAMEBUFFER_SRGB);
        gl.color_mask(true, true, true, true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_seek_lands_before_the_last_frame() {
        // A click at the far end of the seek bar of an 8 s file at 30 fps,
        // whose last frame starts at 7.967 s.
        assert!(seek_target(8.0, 8.0) < 8.0 - 2.0 / 30.0);
        assert!(seek_target(9.0, 8.0) < 8.0 - 2.0 / 30.0);
        assert_eq!(seek_target(3.0, 8.0), 3.0);
        assert_eq!(seek_target(-1.0, 8.0), 0.0);
        // Shorter than the margin, or of a length not known yet.
        assert_eq!(seek_target(0.2, 0.2), 0.0);
        assert_eq!(seek_target(5.0, 0.0), 5.0);
    }

    #[test]
    fn a_file_that_stops_moving_at_its_end_has_ended() {
        let t = Instant::now();
        // Where a seek to the very end lands, and mpv stopped there.
        for idle in [false, true] {
            assert_eq!(stopped_at(seek_target(8.0, 8.0), 8.0, (idle, false, false), t), Some(t + STUCK));
            assert_eq!(stopped_at(1199.99, 1200.0, (idle, false, false), t), Some(t + STUCK));
        }
        // Anywhere else, while mpv plays on (a still picture, with sound or
        // without) or fills its cache, it may be waiting on a slow network.
        for state in [(false, false, false), (true, true, false), (false, true, false), (true, true, true)] {
            assert_eq!(stopped_at(4.0, 8.0, state, t), None);
            assert_eq!(stopped_at(0.0, 0.0, state, t), None);
        }
    }

    #[test]
    fn a_file_whose_playback_stopped_short_of_its_end_has_ended() {
        let t = Instant::now();
        // A file cut off at 4.933 s of the 10.02 s its header claims: a seek
        // while paused to 8 s shows its last frame, and playing on stops.
        assert_eq!(stopped_at(4.933, 10.02, (true, false, false), t), Some(t + STALL));
        // Of a length not known, too.
        assert_eq!(stopped_at(4.933, 0.0, (true, false, false), t), Some(t + STALL));
    }

    #[test]
    fn a_slow_seek_is_waited_for() {
        let t = Instant::now();
        // mpv's core is idle until the data at 0:45 of a 1:00 file comes
        // from a slow disk, or an exact seek has decoded up to there.
        assert_eq!(stopped_at(45.0, 60.0, (true, false, true), t), Some(t + SEEK_STALL));
        assert_eq!(stopped_at(0.0, 0.0, (true, false, true), t), Some(t + SEEK_STALL));
        assert!(SEEK_STALL > STALL);
    }

    #[test]
    fn a_file_that_plays_past_where_it_stopped_gets_its_length_back() {
        // Taken to end at 0:45 of a 1:00 file, it plays on from there.
        assert_eq!(shown_length(45.0, 60.0, 30.0), 45.0);
        assert_eq!(shown_length(45.0, 60.0, 45.3), 45.0);
        assert_eq!(shown_length(45.0, 60.0, 46.0), 60.0);
        // A cut-off file stops a little further on the next time round.
        assert_eq!(shown_length(4.757, 10.0, 4.928), 4.757);
        // Of a length not known.
        assert_eq!(shown_length(4.9, 0.0, 6.0), 0.0);
        // Not cut.
        assert_eq!(shown_length(60.0, 60.0, 61.0), 60.0);
        assert_eq!(shown_length(0.0, 0.0, 6.0), 0.0);
    }
}
