//! The desktop app: one borderless window showing either the start screen
//! or a slideshow.
//!
//! The event loop sleeps until something changes: input, a scan or decode
//! result (which wake it through an event proxy), or the next deadline (the
//! slide timer, an animation frame, the chrome fading).  An idle slideshow
//! draws nothing and uses no CPU.

pub mod bench;
pub mod chrome;
mod gfx;
pub(crate) mod ops;
mod picker;
mod slides;
pub mod source;
mod texture;
mod video;
mod viewer;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use winit::application::ApplicationHandler;
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, MouseButton, MouseScrollDelta, StartCause, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::window::{CursorIcon, Fullscreen, ResizeDirection, WindowAttributes, WindowId};

use crate::collection::Sort;
use crate::media::loader::Wake;
use crate::store::{Session, State, Store, WindowPlace};

use bench::Bench;
use chrome::WinState;
use gfx::Gfx;
use picker::Picker;
use viewer::{Action, Viewer};

/// What the UI asked the app to do.
#[derive(Clone, Debug)]
pub enum Cmd {
    View(Action),
    Fullscreen,
    LeaveFullscreen,
    Minimize,
    Close,
    DragWindow,
    Picker,
    PickFolder,
    PickFile,
    Resume(usize),
    Restart(usize),
    Forget(usize),
    SaveSettings,
}

/// How the app was asked to start.
pub enum Launch {
    Picker,
    /// A slideshow, already scanning and decoding.
    Show(Session),
}

/// Options from the command line.
#[derive(Default)]
pub struct Options {
    /// Run a scripted benchmark and exit.
    pub bench: Option<bench::Mode>,
}

#[derive(Debug)]
pub enum UserEvent {
    Wake,
}

/// Saves state on a thread of its own: an fsync can take tens of
/// milliseconds, too long to spend between two frames.
type Change = Box<dyn FnOnce(&mut State) + Send>;

struct Saver {
    tx: Option<Sender<Change>>,
    thread: Option<JoinHandle<()>>,
}

impl Saver {
    fn new(store: Option<Store>) -> Saver {
        let (tx, rx) = channel::<Change>();
        let thread = std::thread::Builder::new()
            .name("saver".into())
            .spawn(move || {
                for change in rx {
                    if let Some(store) = &store {
                        store.edit(change);
                    }
                }
            })
            .expect("spawning the saver thread");
        Saver { tx: Some(tx), thread: Some(thread) }
    }

    fn save(&self, change: impl FnOnce(&mut State) + Send + 'static) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(Box::new(change));
        }
    }

    /// Finish pending saves (on exit).
    fn finish(&mut self) {
        self.tx = None;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

enum Screen {
    Picker,
    Viewer(Box<Viewer>),
}

pub struct App {
    started: Instant,
    bench: Option<Bench>,
    wake: Wake,
    woken: Arc<AtomicBool>,
    state: State,
    saver: Saver,
    /// The saved sessions as the store has them now (`--serve` may have
    /// moved one on), for the start screen.
    fresh_recents: Arc<Mutex<Option<Vec<Session>>>>,
    gfx: Option<Gfx>,
    screen: Screen,
    picker: Picker,
    modifiers: ModifiersState,
    cursor: Option<PhysicalPosition<f64>>,
    /// Left button held on the picture while zoomed: panning from here.
    panning: Option<PhysicalPosition<f64>>,
    wheel: f64,
    cursor_hidden: bool,
    resize_cursor: Option<ResizeDirection>,
    deadline: Option<Instant>,
    egui_repaint: Option<Instant>,
    last_save: Instant,
    fonts_loaded: bool,
    first_picture: bool,
}

const CHECKPOINT: Duration = Duration::from_secs(15);
/// Width of the invisible frame that resizes the borderless window.
const RESIZE_BORDER: f64 = 6.0;

impl App {
    pub fn new(event_loop: &EventLoop<UserEvent>, store: Option<Store>, state: State, opts: Options, started: Instant) -> App {
        let proxy: EventLoopProxy<UserEvent> = event_loop.create_proxy();
        let woken = Arc::new(AtomicBool::new(false));
        let flag = woken.clone();
        // Many results can arrive between two turns of the loop; one wake
        // is enough for all of them.
        let wake: Wake = Arc::new(move || {
            if !flag.swap(true, Ordering::AcqRel) {
                let _ = proxy.send_event(UserEvent::Wake);
            }
        });
        App {
            started,
            bench: opts.bench.map(|m| Bench::new(m, started)),
            wake,
            woken,
            state,
            saver: Saver::new(store),
            fresh_recents: Arc::default(),
            gfx: None,
            screen: Screen::Picker,
            picker: Picker::default(),
            modifiers: ModifiersState::empty(),
            cursor: None,
            panning: None,
            wheel: 0.0,
            cursor_hidden: false,
            resize_cursor: None,
            deadline: None,
            egui_repaint: None,
            last_save: Instant::now(),
            fonts_loaded: false,
            first_picture: false,
        }
    }

    /// Start a slideshow now, before the window exists, so scanning and the
    /// first decode overlap with creating the window.
    pub fn launch(&mut self, launch: Launch) {
        if let Launch::Show(session) = launch {
            self.show(session);
        }
    }

    fn bound(&self) -> (u32, u32) {
        if let Some(gfx) = &self.gfx
            && let Some(m) = gfx.window.current_monitor()
        {
            let s = m.size();
            return (s.width.max(1), s.height.max(1));
        }
        self.state.settings.screen.unwrap_or((1920, 1080))
    }

    fn show(&mut self, session: Session) {
        self.leave_viewer();
        let bound = self.bound();
        let v = Viewer::new(session.clone(), &self.state.settings, self.wake.clone(), bound);
        self.state.upsert(session.clone());
        self.saver.save(move |st| st.upsert(session));
        self.picker.error = None;
        self.screen = Screen::Viewer(Box::new(v));
        self.redraw();
    }

    fn open_path(&mut self, path: PathBuf) {
        match source::classify(&path) {
            Ok(t) => {
                let s = source::session_for(&t, &self.state, None);
                self.show(s);
            }
            Err(e) => {
                if let Screen::Viewer(v) = &mut self.screen {
                    v.toast(e);
                } else {
                    self.picker.error = Some(e);
                }
                self.redraw();
            }
        }
    }

    /// Save the slideshow's position and free its textures.
    fn leave_viewer(&mut self) {
        if let Screen::Viewer(mut v) = std::mem::replace(&mut self.screen, Screen::Picker) {
            v.session_dirty = true;
            self.checkpoint(&mut v);
            if std::mem::take(&mut v.audio_changed) {
                self.save_audio(v.audio());
            }
            if let Some(gfx) = &mut self.gfx {
                v.dispose(gfx);
            }
            self.refresh_recents();
        }
    }

    /// Read the saved sessions again, after the saves still pending.
    fn refresh_recents(&self) {
        let (slot, wake) = (self.fresh_recents.clone(), self.wake.clone());
        self.saver.save(move |st| {
            *slot.lock().unwrap() = Some(st.recents.clone());
            wake();
        });
    }

    /// Remember the video volume and mute for next time.
    fn save_audio(&mut self, (volume, muted): (f64, bool)) {
        self.state.settings.volume = volume;
        self.state.settings.muted = muted;
        self.saver.save(move |st| {
            st.settings.volume = volume;
            st.settings.muted = muted;
        });
    }

    fn checkpoint(&mut self, v: &mut Viewer) {
        if let Some(s) = v.checkpoint() {
            self.state.upsert(s.clone());
            self.saver.save(move |st| st.upsert(s));
        }
        self.last_save = Instant::now();
    }

    fn redraw(&self) {
        if let Some(g) = &self.gfx {
            g.window.request_redraw();
        }
    }

    fn quit(&mut self, event_loop: &ActiveEventLoop) {
        self.leave_viewer();
        if let Some(g) = &self.gfx {
            let fullscreen = g.window.fullscreen().is_some();
            let size = g.window.inner_size();
            let pos = g.window.outer_position().unwrap_or_default();
            let mut place = self.state.settings.window.unwrap_or(WindowPlace {
                x: pos.x,
                y: pos.y,
                width: size.width,
                height: size.height,
                fullscreen,
            });
            place.fullscreen = fullscreen;
            if !fullscreen && !g.window.is_maximized() {
                place = WindowPlace { x: pos.x, y: pos.y, width: size.width, height: size.height, fullscreen };
            }
            let screen = g.window.current_monitor().map(|m| (m.size().width, m.size().height));
            self.saver.save(move |st| {
                st.settings.window = Some(place);
                if screen.is_some() {
                    st.settings.screen = screen;
                }
            });
        }
        self.saver.finish();
        event_loop.exit();
    }

    fn create_window(&mut self, event_loop: &ActiveEventLoop) {
        let place = self.state.settings.window;
        let mut attrs = WindowAttributes::default()
            .with_title("Instant Slideshow")
            .with_decorations(false)
            .with_visible(false)
            .with_min_inner_size(PhysicalSize::new(360, 240))
            .with_inner_size(place.map_or(PhysicalSize::new(1280, 800), |p| PhysicalSize::new(p.width.max(360), p.height.max(240))));
        if let Some(p) = place {
            attrs = attrs.with_position(PhysicalPosition::new(p.x, p.y));
        }
        let gfx = match Gfx::new(event_loop, attrs) {
            Ok(g) => g,
            Err(e) => {
                eprintln!("Instant Slideshow cannot start: {e}");
                log::error!("{e}");
                event_loop.exit();
                return;
            }
        };
        gfx.egui.set_visuals(egui::Visuals::dark());
        gfx.window.set_ime_allowed(false);
        if place.is_some_and(|p| p.fullscreen) {
            gfx.window.set_fullscreen(Some(Fullscreen::Borderless(None)));
        }
        self.gfx = Some(gfx);
        let bound = self.bound();
        if let Screen::Viewer(v) = &mut self.screen {
            v.set_bound(bound);
        }
        log::info!("window ready after {:.1} ms", self.started.elapsed().as_secs_f64() * 1e3);
        // Draw before showing, so the window never flashes white.
        self.draw(event_loop);
        if let Some(g) = &self.gfx {
            g.window.set_visible(true);
            g.window.focus_window();
        }
    }

    fn draw(&mut self, event_loop: &ActiveEventLoop) {
        let Some(gfx) = &mut self.gfx else { return };
        let mut cmds = Vec::new();
        let win = WinState { fullscreen: gfx.window.fullscreen().is_some() };
        let mut picture = false;
        let out = match &mut self.screen {
            Screen::Viewer(v) => {
                v.prepare(gfx);
                let out = gfx.frame(|ui| v.ui(ui, &mut cmds, win));
                picture = v.current().is_some_and(|id| v.shown_at.is_some() && v.has_picture(id));
                out
            }
            Screen::Picker => {
                let (picker, state) = (&mut self.picker, &mut self.state);
                gfx.frame(|ui| picker.ui(ui, state, &mut cmds, win.fullscreen))
            }
        };
        self.egui_repaint =
            if out.repaint_after == Duration::ZERO { Some(Instant::now()) } else { Instant::now().checked_add(out.repaint_after) };
        if !self.fonts_loaded {
            // System fonts (for names in any script) load in the background
            // once the first frame is up, so they never delay it.
            self.fonts_loaded = true;
            gfx.egui.add_font_provider(Arc::new(egui_system_font_provider::SystemFontProvider::new()));
        }
        if picture && !self.first_picture {
            self.first_picture = true;
            log::info!("first picture after {:.1} ms", self.started.elapsed().as_secs_f64() * 1e3);
        }
        if let (Some(b), Screen::Viewer(v)) = (&mut self.bench, &self.screen) {
            b.on_frame(Instant::now(), v.current(), v.position(), picture);
        }
        for c in cmds {
            self.run(c, event_loop);
        }
    }

    fn run(&mut self, cmd: Cmd, event_loop: &ActiveEventLoop) {
        match cmd {
            Cmd::View(a) => {
                if let Screen::Viewer(v) = &mut self.screen {
                    v.apply(a);
                }
                self.redraw();
            }
            Cmd::Fullscreen => {
                if let Some(g) = &self.gfx {
                    let fs = g.window.fullscreen().is_some();
                    g.window.set_fullscreen(if fs { None } else { Some(Fullscreen::Borderless(None)) });
                }
            }
            Cmd::LeaveFullscreen => {
                if let Some(g) = &self.gfx {
                    g.window.set_fullscreen(None);
                }
            }
            Cmd::Minimize => {
                if let Some(g) = &self.gfx {
                    g.window.set_minimized(true);
                }
            }
            Cmd::Close => {
                log::info!("close requested");
                self.quit(event_loop);
            }
            Cmd::DragWindow => {
                if let Some(g) = &mut self.gfx {
                    let _ = g.window.drag_window();
                    g.release_pointer();
                }
            }
            Cmd::Picker => {
                self.leave_viewer();
                self.redraw();
            }
            Cmd::PickFolder => {
                if let Some(p) = rfd::FileDialog::new().set_title("Open a folder").pick_folder() {
                    self.open_path(p);
                }
            }
            Cmd::PickFile => {
                let exts: Vec<&str> = crate::media::format::EXTENSIONS.iter().map(|(e, _)| *e).chain(["txt", "m3u", "m3u8"]).collect();
                if let Some(p) = rfd::FileDialog::new()
                    .set_title("Open a picture, video or list")
                    .add_filter("Pictures, videos and lists", &exts)
                    .pick_file()
                {
                    self.open_path(p);
                }
            }
            Cmd::Resume(i) => {
                if let Some(s) = self.state.recents.get(i).cloned() {
                    self.show(s);
                }
            }
            Cmd::Restart(i) => {
                if let Some(mut s) = self.state.recents.get(i).cloned() {
                    s.restart();
                    self.show(s);
                }
            }
            Cmd::Forget(i) => {
                if i < self.state.recents.len() {
                    let s = self.state.recents.remove(i);
                    self.saver.save(move |st| st.remove(&s.source, s.sort));
                }
                self.redraw();
            }
            Cmd::SaveSettings => {
                let settings = self.state.settings.clone();
                self.saver.save(move |st| {
                    let (window, screen) = (st.settings.window, st.settings.screen);
                    st.settings = settings;
                    st.settings.window = window;
                    st.settings.screen = screen;
                });
            }
        }
    }

    fn on_key(&mut self, key: &Key, repeat: bool, event_loop: &ActiveEventLoop) {
        log::debug!("key {key:?} {:?} repeat={repeat}", self.modifiers);
        let ctrl = self.modifiers.control_key() || self.modifiers.super_key();
        let shift = self.modifiers.shift_key();
        let cmd = match key {
            Key::Named(NamedKey::F11) => Some(Cmd::Fullscreen),
            Key::Named(NamedKey::Escape) => Some(Cmd::LeaveFullscreen),
            Key::Character(c) if ctrl && c.eq_ignore_ascii_case("o") => Some(Cmd::Picker),
            Key::Character(c) if ctrl && (c.eq_ignore_ascii_case("q") || c.eq_ignore_ascii_case("w")) => Some(Cmd::Close),
            _ => None,
        };
        if let Some(c) = cmd {
            if !repeat {
                self.run(c, event_loop);
            }
            return;
        }
        let Screen::Viewer(_) = self.screen else {
            if let Key::Named(NamedKey::Enter) = key
                && !self.state.recents.is_empty()
            {
                self.run(Cmd::Resume(0), event_loop);
            }
            return;
        };
        let action = match key {
            Key::Named(NamedKey::ArrowRight) => Some(Action::Next),
            Key::Named(NamedKey::ArrowLeft) => Some(Action::Prev),
            Key::Named(NamedKey::Space) if !repeat => Some(Action::TogglePause),
            Key::Named(NamedKey::Home) => Some(Action::First),
            Key::Named(NamedKey::End) => Some(Action::Last),
            Key::Named(NamedKey::PageUp) => Some(Action::Skip(-100)),
            Key::Named(NamedKey::PageDown) => Some(Action::Skip(100)),
            Key::Named(NamedKey::Delete) if !repeat => Some(Action::Delete),
            Key::Character(c) => match (c.to_lowercase().as_str(), ctrl) {
                ("c", true) => Some(Action::Copy),
                ("z", true) => Some(Action::Undo),
                ("0", true) => Some(Action::ZoomReset),
                ("=" | "+", _) => Some(Action::Zoom(1.25, None)),
                ("-" | "_", _) => Some(Action::Zoom(0.8, None)),
                ("f", false) if !repeat => {
                    self.run(Cmd::Fullscreen, event_loop);
                    None
                }
                ("r", false) => Some(Action::Rotate(if shift { -1 } else { 1 })),
                ("m", false) => Some(Action::Mute),
                ("[", false) => Some(Action::Duration(-1)),
                ("]", false) => Some(Action::Duration(1)),
                ("g", false) if !repeat => Some(Action::ToggleScrubber),
                ("1", false) => Some(Action::Filter(1)),
                ("2", false) => Some(Action::Filter(2)),
                ("3", false) => Some(Action::Filter(4)),
                ("0", false) => Some(Action::Filter(7)),
                _ => None,
            },
            _ => None,
        };
        if let Some(a) = action {
            self.run(Cmd::View(a), event_loop);
        }
    }

    /// Which edge of the borderless window the pointer is on, if any.
    fn resize_edge(&self, pos: PhysicalPosition<f64>) -> Option<ResizeDirection> {
        let g = self.gfx.as_ref()?;
        if g.window.fullscreen().is_some() || g.window.is_maximized() {
            return None;
        }
        let size = g.window.inner_size();
        let b = RESIZE_BORDER * g.window.scale_factor();
        let (w, h) = (f64::from(size.width), f64::from(size.height));
        let (l, r, t, bo) = (pos.x < b, pos.x > w - b, pos.y < b, pos.y > h - b);
        use ResizeDirection as D;
        Some(match (l, r, t, bo) {
            (true, _, true, _) => D::NorthWest,
            (_, true, true, _) => D::NorthEast,
            (true, _, _, true) => D::SouthWest,
            (_, true, _, true) => D::SouthEast,
            (true, ..) => D::West,
            (_, true, ..) => D::East,
            (_, _, true, _) => D::North,
            (.., true) => D::South,
            _ => return None,
        })
    }

    fn points(&self, p: PhysicalPosition<f64>) -> egui::Pos2 {
        let ppp = self.gfx.as_ref().map_or(1.0, |g| g.egui.pixels_per_point());
        egui::pos2(p.x as f32 / ppp, p.y as f32 / ppp)
    }

    fn viewer(&mut self) -> Option<&mut Viewer> {
        match &mut self.screen {
            Screen::Viewer(v) => Some(v),
            Screen::Picker => None,
        }
    }

    fn on_mouse_moved(&mut self, pos: PhysicalPosition<f64>) {
        let prev = self.cursor.replace(pos);
        let edge = self.resize_edge(pos);
        if edge != self.resize_cursor
            && let Some(g) = &self.gfx
        {
            g.window.set_cursor(edge.map_or(CursorIcon::Default, resize_icon));
            self.resize_cursor = edge;
        }
        if self.cursor_hidden
            && let Some(g) = &self.gfx
        {
            g.window.set_cursor_visible(true);
            self.cursor_hidden = false;
        }
        let pan = self.panning.zip(prev).map(|(_, p)| self.points(pos) - self.points(p));
        if let Some(v) = self.viewer() {
            v.activity = Instant::now();
            if let Some(d) = pan {
                v.apply(Action::Pan(d));
            }
        }
        self.redraw();
    }

    fn on_click(&mut self, button: MouseButton, pressed: bool, event_loop: &ActiveEventLoop) {
        if !pressed {
            if button == MouseButton::Left {
                self.panning = None;
            }
            return;
        }
        let Screen::Viewer(v) = &self.screen else { return };
        let zoomed = v.view.zoom > 1.0;
        let action = match button {
            MouseButton::Left if zoomed => {
                self.panning = self.cursor;
                None
            }
            MouseButton::Left | MouseButton::Back => Some(Action::Prev),
            MouseButton::Right | MouseButton::Forward => Some(Action::Next),
            MouseButton::Middle => Some(Action::TogglePause),
            _ => None,
        };
        if let Some(a) = action {
            self.run(Cmd::View(a), event_loop);
        }
    }

    fn on_wheel(&mut self, delta: MouseScrollDelta, event_loop: &ActiveEventLoop) {
        let steps = match delta {
            MouseScrollDelta::LineDelta(_, y) => f64::from(y),
            MouseScrollDelta::PixelDelta(p) => {
                // Touchpads scroll in pixels: a step per 60 of them.
                self.wheel += p.y;
                let s = (self.wheel / 60.0).trunc();
                self.wheel -= s * 60.0;
                s
            }
        };
        if steps == 0.0 {
            return;
        }
        let anchor = self.cursor.map(|c| self.points(c));
        let ctrl = self.modifiers.control_key();
        let Screen::Viewer(_) = self.screen else { return };
        let action = if ctrl {
            Action::Zoom(1.15f32.powf(steps as f32), anchor)
        } else if steps > 0.0 {
            Action::Prev
        } else {
            Action::Next
        };
        self.run(Cmd::View(action), event_loop);
    }
}

fn resize_icon(d: ResizeDirection) -> CursorIcon {
    use ResizeDirection as D;
    match d {
        D::East | D::West => CursorIcon::EwResize,
        D::North | D::South => CursorIcon::NsResize,
        D::NorthEast | D::SouthWest => CursorIcon::NeswResize,
        D::NorthWest | D::SouthEast => CursorIcon::NwseResize,
    }
}

impl ApplicationHandler<UserEvent> for App {
    fn new_events(&mut self, _: &ActiveEventLoop, _: StartCause) {
        if let Some(b) = &mut self.bench {
            b.begin_turn(Instant::now());
        }
    }

    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.gfx.is_none() {
            self.create_window(event_loop);
        }
    }

    fn user_event(&mut self, _: &ActiveEventLoop, _: UserEvent) {
        self.woken.store(false, Ordering::Release);
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        if self.gfx.is_none() {
            return;
        }
        // Pressing on the window's edge resizes it; egui never sees that.
        if let WindowEvent::MouseInput { state: ElementState::Pressed, button: MouseButton::Left, .. } = event
            && let Some(dir) = self.cursor.and_then(|c| self.resize_edge(c))
        {
            if let Some(g) = &self.gfx {
                let _ = g.window.drag_resize_window(dir);
            }
            return;
        }
        let consumed = self.gfx.as_mut().is_some_and(|g| g.on_event(&event));
        match event {
            WindowEvent::CloseRequested => {
                log::info!("window closed");
                self.quit(event_loop);
            }
            WindowEvent::RedrawRequested => self.draw(event_loop),
            WindowEvent::Focused(true) if matches!(self.screen, Screen::Picker) => {
                self.refresh_recents();
                self.redraw();
            }
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } | WindowEvent::Focused(_) => self.redraw(),
            WindowEvent::Moved(_) => {
                let bound = self.bound();
                if let Some(v) = self.viewer() {
                    v.set_bound(bound);
                }
            }
            WindowEvent::ModifiersChanged(m) => self.modifiers = m.state(),
            WindowEvent::DroppedFile(p) => self.open_path(p),
            WindowEvent::KeyboardInput { event, is_synthetic: false, .. } if event.state == ElementState::Pressed && !consumed => {
                self.on_key(&event.logical_key, event.repeat, event_loop);
            }
            WindowEvent::CursorMoved { position, .. } => self.on_mouse_moved(position),
            WindowEvent::CursorLeft { .. } => {
                self.cursor = None;
                self.redraw();
            }
            WindowEvent::MouseInput { state, button, .. } => {
                if !consumed || state == ElementState::Released {
                    self.on_click(button, state == ElementState::Pressed, event_loop);
                }
                self.redraw();
            }
            WindowEvent::MouseWheel { delta, .. } if !consumed => self.on_wheel(delta, event_loop),
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if let Some(recents) = self.fresh_recents.lock().unwrap().take()
            && matches!(self.screen, Screen::Picker)
            && recents != self.state.recents
        {
            self.state.recents = recents;
            self.redraw();
        }
        let now = Instant::now();
        // A deadline passed: something on screen changes with time.  Drawn
        // after the pump below, which brings it up to date (an animation's
        // next frame, say).
        let due = self.deadline.is_some_and(|d| d <= now);
        // When something on screen next changes, and when to wake up anyway.
        let mut deadline = self.egui_repaint;
        let mut wake = None;
        let mut save = None;
        let mut audio = None;
        if let Screen::Viewer(v) = &mut self.screen {
            v.pump(self.gfx.as_mut(), now);
            if v.dirty
                && let Some(g) = &self.gfx
            {
                g.window.request_redraw();
            }
            if let Some(d) = v.deadline(now) {
                deadline = Some(deadline.map_or(d, |x| x.min(d)));
            }
            // Hide the pointer with the chrome, over the picture.
            let hide = v.chrome_alpha(now) == 0.0 && self.cursor.is_some() && self.panning.is_none();
            if hide != self.cursor_hidden
                && let Some(g) = &self.gfx
            {
                g.window.set_cursor_visible(!hide);
                self.cursor_hidden = hide;
            }
            if now.duration_since(self.last_save) >= CHECKPOINT {
                audio = std::mem::take(&mut v.audio_changed).then(|| v.audio());
                save = v.checkpoint();
                self.last_save = now;
            }
            wake = Some(self.last_save + CHECKPOINT);
        }
        if due {
            self.redraw();
        }
        if let Some(s) = save {
            self.state.upsert(s.clone());
            self.saver.save(move |st| st.upsert(s));
        }
        if let Some(a) = audio {
            self.save_audio(a);
        }
        if let Some(b) = &mut self.bench {
            let (action, done) = b.tick(now);
            if done {
                println!("RESULT {}", b.report(now));
                self.quit(event_loop);
                return;
            }
            wake = wake.into_iter().chain(Some(b.deadline(now))).min();
            if let Some(a) = action {
                self.run(Cmd::View(a), event_loop);
            }
        }
        self.deadline = deadline;
        // A deadline already passed wakes the loop at once, and `due` draws.
        event_loop.set_control_flow(match deadline.into_iter().chain(wake).min() {
            Some(d) => ControlFlow::WaitUntil(d),
            None => ControlFlow::Wait,
        });
        if let Some(b) = &mut self.bench {
            b.end_turn(Instant::now());
        }
    }

    fn exiting(&mut self, _: &ActiveEventLoop) {
        log::debug!("event loop exiting");
        self.leave_viewer();
        self.saver.finish();
    }
}

/// Parse a sort order name from the command line.
pub fn parse_sort(s: &str) -> Result<Sort, String> {
    Sort::parse(s).ok_or_else(|| format!("unknown order {s:?} (random, name, date, native)"))
}
