//! The desktop app: one borderless window showing either the start screen
//! or a slideshow.
//!
//! The event loop sleeps until something changes: input, a scan or decode
//! result (which wake it through an event proxy), or the next deadline (the
//! slide timer, an animation frame, the chrome fading).  An idle slideshow
//! draws nothing and uses no CPU.

mod awake;
pub mod bench;
pub mod chrome;
mod gfx;
pub mod handoff;
pub(crate) mod ops;
mod picker;
mod place;
mod slides;
pub mod source;
mod texture;
mod video;
mod viewer;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition};
use winit::event::{ElementState, KeyEvent, MouseButton, MouseScrollDelta, StartCause, Touch, TouchPhase, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, KeyCode, ModifiersState, NamedKey, PhysicalKey};
use winit::window::{CursorIcon, Fullscreen, Icon, ResizeDirection, WindowAttributes, WindowId};

use crate::collection::Sort;
use crate::media::loader::Wake;
use crate::store::{Session, Settings, State, Store, WindowPlace};

use bench::Bench;
use chrome::WinState;
use gfx::Gfx;
use picker::Picker;
use viewer::{Action, Deleted, MAX_UNDO, Viewer};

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
    /// Open what a file dialog picked.
    Open(PathBuf),
    /// No file dialog could be shown.
    NoDialog,
    /// What the user said about a file the Recycle Bin refused: see
    /// `Viewer::settle`.
    Settle {
        path: PathBuf,
        erased: Option<Result<(), String>>,
    },
    Resume(usize),
    Restart(usize),
    Forget(usize),
    /// Save the start screen's settings: what changed since these, the
    /// settings as last saved.
    SaveSettings(Settings),
    /// Play the slideshow on screen in this order, from the same picture.
    Reorder(Sort),
    /// Play the folder on screen with or without its subfolders.
    Subfolders(bool),
}

/// How the app was asked to start.
pub enum Launch {
    Picker,
    /// The start screen, saying why what was asked cannot open.
    Error(String),
    /// A slideshow, already scanning and decoding, the file it starts at
    /// (see `source::start`) and a note to show over it.
    Show(Session, Option<source::StartFile>, Option<String>),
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
    /// End as closing the window does: the system asked (SIGTERM, say).
    Quit,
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

/// The saved sessions as the store has them, with the `recents_gen` they
/// were asked for in.
type FreshRecents = Arc<Mutex<Option<(u64, Vec<Session>)>>>;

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
    store: Option<Store>,
    saver: Saver,
    /// A fresh reading of the saved sessions for the start screen:
    /// `--serve` may have moved one on.
    fresh_recents: FreshRecents,
    /// Counts this window's own changes to the list: a reading asked for
    /// before one is out of date.
    recents_gen: u64,
    refreshed_at: Instant,
    gfx: Option<Gfx>,
    /// Where the window is, as it would be saved (see `place`), and whether
    /// it moved or changed size since that was worked out.
    place: Option<WindowPlace>,
    place_changed: bool,
    minimized: bool,
    /// Keeps the display on while a slideshow plays.
    awake: awake::Awake,
    screen: Screen,
    picker: Picker,
    modifiers: ModifiersState,
    cursor: Option<PhysicalPosition<f64>>,
    /// Left button held on the picture while zoomed: panning from here.
    panning: Option<PhysicalPosition<f64>>,
    /// Scrolling not yet turned into slides, in wheel notches, and when it
    /// last came: a touchpad splits a notch into many small events.
    wheel: f64,
    wheel_at: Instant,
    /// The window has the keyboard focus, and since when: the click that
    /// brings it to the front does only that.
    focused: bool,
    focused_at: Option<Instant>,
    /// The last left press or tap, which the next may make a double click,
    /// and how soon (see `double_click_time`).
    last_click: Option<Click>,
    double_click: Duration,
    /// A left press, and a finger, that go nowhere until let go (see
    /// `Click::away`).
    ignored_press: bool,
    ignored_finger: Option<u64>,
    /// The finger on the picture, while one is.
    finger: Option<Finger>,
    /// Deletes that can still be undone, from slideshows left.
    undo: Vec<Deleted>,
    /// What a dialog open on its own thread answered (see `ask`), and
    /// whether one is open.
    answers: (Sender<Option<Cmd>>, Receiver<Option<Cmd>>),
    asking: bool,
    /// Files dropped this turn: winit reports each item on its own.
    dropped: Vec<PathBuf>,
    /// The launch's paths, while other launches may still add theirs.
    batch: Option<Batch>,
    cursor_hidden: bool,
    resize_cursor: Option<ResizeDirection>,
    deadline: Option<Instant>,
    egui_repaint: Option<Instant>,
    last_save: Instant,
    fonts_loaded: bool,
    first_picture: bool,
    failure: Option<String>,
}

const CHECKPOINT: Duration = Duration::from_secs(15);
/// The start screen reads the saved sessions this often, to show what the
/// web view changed.
const RECENTS_REFRESH: Duration = Duration::from_secs(5);
/// A file dialog that returns sooner was never shown: no user cancels one
/// this fast.
const NO_DIALOG: Duration = Duration::from_millis(300);
/// Scrolling that pauses this long starts a new gesture.
const WHEEL_GESTURE: Duration = Duration::from_millis(300);
/// Most slides one scroll event moves.
const WHEEL_MAX_STEPS: u32 = 5;
/// A press this soon after the window got the focus is the click that
/// brought it to the front.
const ACTIVATION: Duration = Duration::from_millis(250);
/// Two left clicks this close in place (points), and in time (see
/// `double_click_time`), are a double click.
const DOUBLE_CLICK_SLOP: f32 = 6.0;
/// A touch that moves less than this (points), this briefly, is a tap.
const TAP_SLOP: f32 = 10.0;
const TAP_TIME: Duration = Duration::from_millis(400);
/// A sideways touch movement this long (points) is a swipe.
const SWIPE: f32 = 60.0;

/// Width of the invisible frame that resizes the borderless window.
const RESIZE_BORDER: f64 = 6.0;

/// A left press or a tap: when, where, and what it hit.
struct Click {
    at: Instant,
    /// Where (points); None once the window moved or changed size under
    /// it, as where it was in the window says nothing about the next press.
    pos: Option<egui::Pos2>,
    hit: Hit,
    /// Its click took away what it hit: it showed the other screen, moved
    /// the window, took its row off the list, or closed the menu, list or
    /// panel it was in.  The rest of its burst lands on something the user
    /// never aimed at, so it goes nowhere, not even to egui.
    away: bool,
}

impl Click {
    /// A burst whose rest goes nowhere, wherever the pointer is: at `at`
    /// what lay under the pointer went away, as the window moved or a
    /// dialog over it closed (see `away`).
    fn nowhere(at: Instant) -> Click {
        Click { at, pos: None, hit: Hit::Control, away: true }
    }

    /// Whether a press at `at`, `pos` is the next of this one's burst: within
    /// the double-click time of it, and close to it unless the window moved
    /// since.
    fn followed_by(&self, at: Instant, pos: Option<egui::Pos2>, within: Duration) -> bool {
        let near = match (self.pos, pos) {
            (None, _) => true,
            (Some(a), Some(b)) => (b - a).length() < DOUBLE_CLICK_SLOP,
            (Some(_), None) => false,
        };
        at.duration_since(self.at) < within && near
    }
}

/// What a press hit.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Hit {
    /// The picture: anywhere on the slideshow that no control took.
    Picture,
    /// Only the window: it brought the window to the front, or closed a
    /// menu.
    Window,
    /// A control, which took the press, or the window's frame.
    Control,
}

/// What a left press turned out to be.
#[derive(PartialEq, Debug)]
enum Pressed {
    /// The second press of a double click on the picture: fullscreen.
    Double,
    /// A first press on the picture: it steps back, or pans when zoomed.
    Picture,
    /// Anything else, which the slideshow leaves alone.
    Other,
}

/// The paths this window was launched with, and those other launches of
/// the same gesture handed over so far (see `handoff`), while more may
/// come; and the folder or list it opened for them (None: none).
struct Batch {
    arrivals: handoff::Arrivals,
    paths: Vec<PathBuf>,
    on_screen: Option<PathBuf>,
}

/// A finger on the picture: where and when it touched down, where it is
/// now, and whether the chrome showed then.
struct Finger {
    id: u64,
    start: PhysicalPosition<f64>,
    last: PhysicalPosition<f64>,
    at: Instant,
    chrome: bool,
}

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
            saver: Saver::new(store.clone()),
            store,
            fresh_recents: Arc::default(),
            recents_gen: 0,
            refreshed_at: Instant::now(),
            gfx: None,
            place: None,
            place_changed: false,
            minimized: false,
            awake: awake::Awake::default(),
            screen: Screen::Picker,
            picker: Picker::default(),
            modifiers: ModifiersState::empty(),
            cursor: None,
            panning: None,
            wheel: 0.0,
            wheel_at: Instant::now(),
            focused: true,
            focused_at: None,
            last_click: None,
            double_click: double_click_time(),
            ignored_press: false,
            ignored_finger: None,
            finger: None,
            undo: Vec::new(),
            answers: channel(),
            asking: false,
            dropped: Vec::new(),
            batch: None,
            cursor_hidden: false,
            resize_cursor: None,
            deadline: None,
            egui_repaint: None,
            last_save: Instant::now(),
            fonts_loaded: false,
            first_picture: false,
            failure: None,
        }
    }

    /// Start a slideshow now, before the window exists, so scanning and the
    /// first decode overlap with creating the window.
    pub fn launch(&mut self, launch: Launch) {
        match launch {
            Launch::Picker => {}
            Launch::Error(e) => self.picker.error = Some(e),
            Launch::Show(session, start, note) => self.show_noted(session, start, note),
        }
    }

    /// Take the paths that other launches of the same gesture hand over
    /// (see `handoff`); `paths` are this window's own.
    pub fn listen(&mut self, arrivals: handoff::Arrivals, paths: Vec<PathBuf>) {
        arrivals.wake_with(self.wake.clone());
        self.batch = Some(Batch { arrivals, paths, on_screen: self.showing() });
    }

    /// Why the window could not be made, if it could not.
    pub fn failure(&self) -> Option<&str> {
        self.failure.as_deref()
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

    /// Play `session`, from `start` (its file, known to be there) if given.
    fn show(&mut self, session: Session, start: Option<source::StartFile>) {
        self.leave_viewer();
        let bound = self.bound();
        let mut v = Viewer::new(session.clone(), start, &self.state.settings, self.wake.clone(), bound);
        v.undo = std::mem::take(&mut self.undo);
        self.state.upsert(session.clone());
        self.saver.save(move |st| st.upsert(session));
        self.picker.error = None;
        self.screen = Screen::Viewer(Box::new(v));
        self.retitle();
        self.redraw();
    }

    fn show_noted(&mut self, session: Session, start: Option<source::StartFile>, note: Option<String>) {
        self.show(session, start);
        if let Some(note) = note
            && let Screen::Viewer(v) = &mut self.screen
        {
            v.toast(note);
        }
    }

    /// The window's title: what is playing, so that windows and taskbar
    /// buttons can be told apart.
    fn title(&self) -> String {
        match &self.screen {
            Screen::Viewer(v) => format!("{} — Instant Slideshow", v.session.name()),
            Screen::Picker => "Instant Slideshow".into(),
        }
    }

    fn retitle(&self) {
        if let Some(g) = &self.gfx {
            g.window.set_title(&self.title());
        }
    }

    /// Open a folder or file the user picked or dropped, as the start
    /// screen's settings say.
    fn open_paths(&mut self, paths: Vec<PathBuf>) {
        match first_playable(&paths) {
            Ok((t, note)) => self.open(&t, note),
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

    /// Play `t`, a folder or file the user opened, with `note` over it.
    fn open(&mut self, t: &source::Target, note: Option<String>) {
        self.reload_recents();
        let s = source::open_session(t, &self.state, None);
        let start = source::start_opened(t, &s);
        self.show_noted(s, start, note);
    }

    /// The folder or list on screen; None on the start screen.
    fn showing(&self) -> Option<PathBuf> {
        match &self.screen {
            Screen::Viewer(v) => Some(v.session.source.clone()),
            Screen::Picker => None,
        }
    }

    /// Paths that other launches handed over: the slideshow is what all of
    /// them together open, unless the user has moved on.
    fn arrived(&mut self, b: &mut Batch, paths: Vec<PathBuf>) {
        b.paths.extend(paths);
        if self.showing() != b.on_screen {
            return;
        }
        match rechoose(&b.paths, b.on_screen.as_deref()) {
            Some((Some(t), note)) => {
                b.on_screen = Some(t.source.clone());
                self.open(&t, Some(note));
            }
            Some((None, note)) => {
                if let Screen::Viewer(v) = &mut self.screen {
                    v.toast(note);
                }
            }
            None => {}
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
            // Deletes stay undoable in the next slideshow, whose items are
            // numbered differently.
            self.undo.extend(v.undo.drain(..).map(|d| Deleted { id: None, ..d }));
            self.undo.drain(..self.undo.len().saturating_sub(MAX_UNDO));
            if let Some(gfx) = &mut self.gfx {
                v.dispose(gfx);
            }
            // The slideshow just left is now at the top of the list.
            self.picker.scroll_to_top = true;
            self.refresh_recents();
            self.retitle();
        }
    }

    /// Read the saved sessions again, after the saves still pending.
    fn refresh_recents(&mut self) {
        let (slot, wake, generation) = (self.fresh_recents.clone(), self.wake.clone(), self.recents_gen);
        self.refreshed_at = Instant::now();
        self.saver.save(move |st| {
            *slot.lock().unwrap() = Some((generation, st.recents.clone()));
            wake();
        });
    }

    /// Read the saved sessions now, before acting on one: the web view may
    /// have moved one on, started it over or removed it since this window
    /// read them.  A session of ours that is newer stays: its save may not
    /// have reached the file yet.
    fn reload_recents(&mut self) {
        let Some(store) = &self.store else { return };
        let mut recents = store.load().recents;
        for s in &mut recents {
            if let Some(ours) = self.state.find(&s.source, s.sort).filter(|o| o.last_used > s.last_used) {
                *s = ours.clone();
            }
        }
        self.state.recents = recents;
        self.recents_gen += 1;
    }

    /// Continue (or start over) a recent slideshow as the store has it now,
    /// unless its folder or list is gone: then say so and stay here.
    fn resume(&mut self, i: usize, restart: bool) {
        let Some(row) = self.state.recents.get(i).cloned() else { return };
        self.reload_recents();
        let mut s = self.state.find(&row.source, row.sort).cloned().unwrap_or(row);
        if restart {
            s.restart();
        }
        match source::check(&s) {
            Ok(start) => self.show(s, start),
            Err(why) => {
                self.picker.error = Some(why);
                self.redraw();
            }
        }
    }

    /// Play the slideshow on screen in another order, from the picture on
    /// screen.
    fn reorder(&mut self, sort: Sort) {
        self.reload_recents();
        let Screen::Viewer(v) = &self.screen else { return };
        if v.session.sort == sort {
            return;
        }
        let at = v.current().map(|id| v.src.coll.path(id));
        let s = source::reorder(&v.session, at, &self.state, sort);
        self.replay(s);
    }

    /// Play the folder on screen again with or without its subfolders,
    /// from the picture on screen if it is still in.
    fn subfolders(&mut self, on: bool) {
        let Screen::Viewer(v) = &self.screen else { return };
        let mut s = v.session.clone();
        s.last_path = v.current().map(|id| v.src.coll.path(id));
        s.set_recursive(on);
        self.replay(s);
    }

    /// Play the slideshow on screen as `s` instead: a new collection, but the
    /// slide on screen stays as it is (see `Viewer::adopt`).
    fn replay(&mut self, s: Session) {
        // The slide on screen was there a moment ago.
        let shown = self.viewer().and_then(|v| v.current().map(|id| v.src.coll.path(id)));
        let start = if shown.is_some() && shown == s.last_path { source::start_seen(&s) } else { source::start(&s) };
        let carry = self.viewer().map(Viewer::carry);
        self.show(s, start);
        if let (Some(c), Screen::Viewer(v)) = (carry, &mut self.screen) {
            v.adopt(c);
        }
    }

    /// Show a dialog on a thread of its own, one at a time; its answer
    /// comes back as a command.  The event loop must not wait in a dialog:
    /// the window would freeze, and on Windows spin a core whenever it is
    /// asked to paint meanwhile.
    fn ask(&mut self, dialog: impl FnOnce() -> Option<Cmd> + Send + 'static) {
        if self.asking {
            return;
        }
        let (tx, wake) = (self.answers.0.clone(), self.wake.clone());
        let run = move || {
            let _ = tx.send(dialog());
            wake();
        };
        self.asking = std::thread::Builder::new().name("dialog".into()).spawn(run).is_ok();
    }

    /// Ask a file dialog, owned by the window so that it stays in front
    /// of it, for a path to open.  rfd answers None both for Cancel and
    /// when no dialog could be shown (Linux without xdg-desktop-portal or
    /// zenity); only the second is that quick.
    fn pick(&mut self, dialog: rfd::FileDialog, pick: fn(rfd::FileDialog) -> Option<PathBuf>) {
        let dialog = match &self.gfx {
            Some(g) => dialog.set_parent(&g.window),
            None => dialog,
        };
        self.ask(move || {
            let asked = Instant::now();
            match pick(dialog) {
                Some(path) => Some(Cmd::Open(path)),
                None if cfg!(target_os = "linux") && asked.elapsed() < NO_DIALOG => Some(Cmd::NoDialog),
                None => None,
            }
        });
    }

    /// Ask whether to delete for good a file the Recycle Bin refused, and
    /// do so if the user says yes.
    fn confirm_erase(&mut self, path: PathBuf, why: &str) {
        let mut dialog = rfd::MessageDialog::new()
            .set_level(rfd::MessageLevel::Warning)
            .set_title("Delete permanently?")
            .set_description(format!(
                "{} cannot go to the Recycle Bin: {}.\n\nDelete it permanently? This cannot be undone.",
                viewer::file_name(&path),
                why
            ))
            .set_buttons(rfd::MessageButtons::YesNo);
        if let Some(g) = &self.gfx {
            dialog = dialog.set_parent(&g.window);
        }
        self.ask(move || {
            let yes = dialog.show() == rfd::MessageDialogResult::Yes;
            let erased = yes.then(|| std::fs::remove_file(&path).map_err(|e| e.to_string()));
            Some(Cmd::Settle { path, erased })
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
        if let Some((base, s)) = v.checkpoint() {
            self.save_progress(base, s);
        }
        self.last_save = Instant::now();
    }

    /// Save a slideshow's progress over what is saved (see `State::merge`).
    fn save_progress(&mut self, base: Session, s: Session) {
        self.state.merge(&base, s.clone());
        self.saver.save(move |st| st.merge(&base, s));
    }

    fn redraw(&self) {
        if let Some(g) = &self.gfx {
            g.window.request_redraw();
        }
    }

    fn quit(&mut self, event_loop: &ActiveEventLoop) {
        self.leave_viewer();
        self.track_place();
        if let Some(g) = &self.gfx {
            let place = self.place;
            let screen = g.window.current_monitor().map(|m| (m.size().width, m.size().height));
            self.saver.save(move |st| {
                if place.is_some() {
                    st.settings.window = place;
                }
                if screen.is_some() {
                    st.settings.screen = screen;
                }
            });
        }
        self.saver.finish();
        event_loop.exit();
    }

    /// Note where the window is now (see `place::observe`), and whether it
    /// is minimised.
    fn track_place(&mut self) {
        if let Some(g) = &self.gfx {
            self.minimized = g.window.is_minimized() == Some(true);
            self.place = place::observe(self.place, &g.window);
        }
    }

    /// Save the window's place if it changed, now and then and not only on
    /// quitting: Windows ends a session without closing the window.
    fn save_place(&mut self) {
        if self.place.is_none() || self.place == self.state.settings.window {
            return;
        }
        let place = self.place;
        self.state.settings.window = place;
        self.saver.save(move |st| st.settings.window = place);
    }

    fn create_window(&mut self, event_loop: &ActiveEventLoop) {
        let monitors: Vec<_> = event_loop.available_monitors().map(|m| (m.position(), m.size(), m.scale_factor())).collect();
        let main = event_loop.primary_monitor().map(|m| (m.position(), m.size(), m.scale_factor()));
        let place = place::opening(self.state.settings.window, &monitors, main);
        let mut attrs = WindowAttributes::default()
            .with_title(self.title())
            .with_window_icon(window_icon())
            .with_decorations(false)
            .with_visible(false)
            .with_min_inner_size(place::MIN_SIZE);
        attrs = match place {
            Some(p) => attrs.with_inner_size(place::size(&p)).with_position(PhysicalPosition::new(p.x, p.y)),
            None => attrs.with_inner_size(LogicalSize::new(1280.0, 800.0)),
        };
        #[cfg(windows)]
        {
            use winit::platform::windows::WindowAttributesExtWindows;
            attrs = attrs.with_taskbar_icon(window_icon());
        }
        let gfx = match Gfx::new(event_loop, attrs) {
            Ok(g) => g,
            Err(e) => {
                self.failure = Some(e);
                event_loop.exit();
                return;
            }
        };
        gfx.egui.set_visuals(egui::Visuals::dark());
        // Double clicks on the bars and the recent list count by the same time.
        let double_click = self.double_click.as_secs_f64();
        gfx.egui.options_mut(|o| o.input_options.max_double_click_delay = double_click);
        gfx.window.set_ime_allowed(false);
        #[cfg(windows)]
        if let Some(p) = &place {
            place::reapply(&gfx.window, p);
        }
        let (fullscreen, maximized) = place.map_or((false, false), |p| (p.fullscreen, p.maximized));
        if fullscreen {
            gfx.window.set_fullscreen(Some(Fullscreen::Borderless(None)));
        }
        self.place = place;
        self.gfx = Some(gfx);
        self.track_place();
        let bound = self.bound();
        if let Screen::Viewer(v) = &mut self.screen {
            v.set_bound(bound);
        }
        log::info!("window ready after {:.1} ms", self.started.elapsed().as_secs_f64() * 1e3);
        // Draw before showing, so the window never flashes white.
        self.draw(event_loop);
        if let Some(g) = &self.gfx {
            g.window.set_visible(true);
            // Only once shown: on Windows maximising shows the window, blank.
            if maximized && !fullscreen {
                g.window.set_maximized(true);
            }
            g.window.focus_window();
        }
    }

    fn draw(&mut self, event_loop: &ActiveEventLoop) {
        let Some(gfx) = &mut self.gfx else { return };
        let mut cmds = Vec::new();
        let win = WinState { fullscreen: gfx.window.fullscreen().is_some() };
        let mut picture = false;
        let menu = egui::Popup::is_any_open(&gfx.egui);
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
        // A click closed the menu or list that was open.
        if menu && !egui::Popup::is_any_open(&gfx.egui) && gfx.egui.input(|i| i.pointer.primary_clicked()) {
            closed_menu(&mut self.last_click);
        }
        self.egui_repaint =
            if out.repaint_after == Duration::ZERO { Some(Instant::now()) } else { Instant::now().checked_add(out.repaint_after) };
        if !self.fonts_loaded {
            // System fonts (for names in any script) load in the background
            // once the first frame is up, so they never delay it.
            self.fonts_loaded = true;
            gfx.egui.add_font_provider(Arc::new(egui_system_font_provider::SystemFontProvider::new()));
            // A note given at launch (several paths on the command line)
            // counts from when it can first be seen, not from before the
            // window existed.
            if let Screen::Viewer(v) = &mut self.screen
                && let Some((_, at)) = &mut v.toast
            {
                *at = Instant::now();
            }
        }
        if picture && !self.first_picture {
            self.first_picture = true;
            log::info!("first picture after {:.1} ms", self.started.elapsed().as_secs_f64() * 1e3);
        }
        if let (Some(b), Screen::Viewer(v)) = (&mut self.bench, &self.screen) {
            b.on_frame(Instant::now(), v.current(), v.position(), picture);
        }
        for c in cmds {
            let away = takes_away(&c);
            self.run(c, event_loop);
            if let Some(moved) = away {
                took_away(&mut self.last_click, moved);
            }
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
                // A fullscreen window stays where it is.
                if let Some(g) = self.gfx.as_mut().filter(|g| g.window.fullscreen().is_none()) {
                    let _ = g.window.drag_window();
                    g.release_pointer();
                }
            }
            Cmd::Picker => {
                self.leave_viewer();
                self.redraw();
            }
            Cmd::PickFolder => self.pick(rfd::FileDialog::new().set_title("Open a folder"), rfd::FileDialog::pick_folder),
            Cmd::PickFile => {
                let dialog = rfd::FileDialog::new()
                    .set_title("Open a picture, video or list")
                    .add_filter("Pictures, videos and lists", &dialog_extensions())
                    .add_filter("All files", &["*"]);
                self.pick(dialog, rfd::FileDialog::pick_file);
            }
            Cmd::Open(path) => self.open_paths(vec![path]),
            Cmd::NoDialog => {
                self.picker.error = Some(
                    "No file dialog is available: install xdg-desktop-portal or zenity, or drop a folder or file onto this window.".into(),
                );
                self.redraw();
            }
            Cmd::Settle { path, erased } => {
                if let Screen::Viewer(v) = &mut self.screen {
                    v.settle(&path, erased);
                }
                self.redraw();
            }
            Cmd::Resume(i) => self.resume(i, false),
            Cmd::Restart(i) => self.resume(i, true),
            Cmd::Forget(i) => {
                if i < self.state.recents.len() {
                    let s = self.state.recents.remove(i);
                    self.recents_gen += 1;
                    self.saver.save(move |st| st.remove(&s.source, s.sort));
                }
                self.redraw();
            }
            Cmd::SaveSettings(base) => {
                let now = self.state.settings.clone();
                self.saver.save(move |st| st.settings.apply_changes(&base, &now));
            }
            Cmd::Reorder(sort) => self.reorder(sort),
            Cmd::Subfolders(on) => self.subfolders(on),
        }
    }

    fn on_key(&mut self, event: &KeyEvent, event_loop: &ActiveEventLoop) {
        let (key, repeat) = (&event.logical_key, event.repeat);
        log::debug!("key {key:?} at {:?} {:?} repeat={repeat}", event.physical_key, self.modifiers);
        let ctrl = self.modifiers.control_key() || self.modifiers.super_key();
        let shift = self.modifiers.shift_key();
        let ch = shortcut_char(key, event.physical_key);
        let cmd = match (key, ch) {
            (Key::Named(NamedKey::F11), _) => Some(Cmd::Fullscreen),
            (Key::Named(NamedKey::Escape), _) => {
                if !repeat && let Some(c) = self.escape() {
                    self.run(c, event_loop);
                }
                return;
            }
            (_, Some('o')) if ctrl => Some(Cmd::Picker),
            (_, Some('q' | 'w')) if ctrl => Some(Cmd::Close),
            _ => None,
        };
        if let Some(c) = cmd {
            if !repeat {
                self.run(c, event_loop);
            }
            return;
        }
        let Screen::Viewer(_) = self.screen else {
            // Enter continues the most recent slideshow, unless a button has
            // the keyboard (Tab), which egui presses instead.
            let focus = self.gfx.as_ref().is_some_and(|g| g.egui.memory(|m| m.focused().is_some()));
            if let Key::Named(NamedKey::Enter) = key
                && !focus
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
            _ => match (ch, ctrl) {
                (Some('c'), true) => Some(Action::Copy),
                (Some('z'), true) => Some(Action::Undo),
                (Some('0'), true) => Some(Action::ZoomReset),
                (Some('=' | '+'), _) => Some(Action::Zoom(1.25, None)),
                (Some('-' | '_'), _) => Some(Action::Zoom(0.8, None)),
                (Some('f'), false) if !repeat => {
                    self.run(Cmd::Fullscreen, event_loop);
                    None
                }
                (Some('r'), false) => Some(Action::Rotate(if shift { -1 } else { 1 })),
                (Some('m'), false) => Some(Action::Mute),
                (Some('['), false) => Some(Action::Duration(-1)),
                (Some(']'), false) => Some(Action::Duration(1)),
                (Some('g'), false) if !repeat => Some(Action::ToggleScrubber),
                (Some('1'), false) => Some(Action::Filter(1)),
                (Some('2'), false) => Some(Action::Filter(2)),
                (Some('3'), false) => Some(Action::Filter(4)),
                (Some('0'), false) => Some(Action::Filter(7)),
                _ => None,
            },
        };
        if let Some(a) = action {
            self.run(Cmd::View(a), event_loop);
        }
    }

    /// What Esc does: it steps back one level.  An open menu closes first
    /// (egui does that), then the scrubber, then fullscreen, and then the
    /// slideshow, back to the start screen.
    fn escape(&self) -> Option<Cmd> {
        let g = self.gfx.as_ref()?;
        let viewer = match &self.screen {
            Screen::Viewer(v) => Some(v),
            Screen::Picker => None,
        };
        if egui::Popup::is_any_open(&g.egui) {
            None
        } else if viewer.is_some_and(|v| v.scrubber) {
            Some(Cmd::View(Action::ToggleScrubber))
        } else if g.window.fullscreen().is_some() {
            Some(Cmd::LeaveFullscreen)
        } else {
            viewer.map(|_| Cmd::Picker)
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

    /// Whether a press is the click that brought the window to the front.
    fn activation_click(&mut self) -> bool {
        let just_focused = self.focused_at.take().is_some_and(|t| t.elapsed() < ACTIVATION);
        !self.focused || just_focused
    }

    /// The viewer's keys work whatever egui thinks: it has no text fields,
    /// and Tab or an arrow key in a menu would otherwise take the keyboard.
    fn keys_are_ours(&self) -> bool {
        matches!(self.screen, Screen::Viewer(_)) && !self.gfx.as_ref().is_some_and(|g| g.egui.text_edit_focused())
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

    /// A press of `button` that hit `hit`.
    fn on_press(&mut self, button: MouseButton, hit: Hit, event_loop: &ActiveEventLoop) {
        let pos = self.cursor.map(|c| self.points(c));
        let v = match &mut self.screen {
            Screen::Viewer(v) => Some(&mut **v),
            Screen::Picker => None,
        };
        if button == MouseButton::Left {
            let zoomed = v.as_ref().is_some_and(|v| v.view.zoom > 1.0);
            match left_press(&mut self.last_click, v, Instant::now(), pos, hit, self.double_click) {
                Pressed::Double => self.run(Cmd::Fullscreen, event_loop),
                Pressed::Picture if zoomed => self.panning = self.cursor,
                _ => {}
            }
            return;
        }
        // Another button between two left presses makes them no double
        // click.
        self.last_click = None;
        // As with the left button, a press on a control calls off a step
        // still waiting, and one that only brought the window to the
        // front or closed a menu does nothing more.
        match (hit, v) {
            (Hit::Picture, Some(_)) => {}
            (Hit::Control, Some(v)) => {
                v.back_at = None;
                return;
            }
            _ => return,
        }
        let action = match button {
            MouseButton::Back => Some(Action::Prev),
            MouseButton::Right | MouseButton::Forward => Some(Action::Next),
            MouseButton::Middle => Some(Action::TogglePause),
            _ => None,
        };
        if let Some(a) = action {
            self.run(Cmd::View(a), event_loop);
        }
    }

    fn on_wheel(&mut self, delta: MouseScrollDelta, event_loop: &ActiveEventLoop) {
        let Screen::Viewer(_) = self.screen else { return };
        // In notches; touchpads scroll in pixels, a notch per 60 of them.
        let notches = match delta {
            MouseScrollDelta::LineDelta(_, y) => f64::from(y),
            MouseScrollDelta::PixelDelta(p) => p.y / 60.0,
        };
        if self.modifiers.control_key() {
            let anchor = self.cursor.map(|c| self.points(c));
            self.run(Cmd::View(Action::Zoom(1.15f32.powf(notches as f32), anchor)), event_loop);
            return;
        }
        // A slide per notch, however finely it comes.  What is left over
        // belongs to this gesture only.
        let now = Instant::now();
        if now.duration_since(self.wheel_at) > WHEEL_GESTURE || notches * self.wheel < 0.0 {
            self.wheel = 0.0;
        }
        self.wheel_at = now;
        self.wheel += notches;
        let steps = self.wheel.trunc();
        self.wheel -= steps;
        let action = if steps > 0.0 { Action::Prev } else { Action::Next };
        for _ in 0..(steps.abs() as u32).min(WHEEL_MAX_STEPS) {
            self.run(Cmd::View(action), event_loop);
        }
    }

    /// Whether `event` belongs to a left press or a finger that goes
    /// nowhere: the rest of a burst whose first click took away what it hit
    /// (see `Click::away`).
    fn ignored(&mut self, event: &WindowEvent) -> bool {
        match event {
            WindowEvent::MouseInput { state: ElementState::Pressed, button: MouseButton::Left, .. } => {
                let pos = self.cursor.map(|c| self.points(c));
                self.ignored_press = lands_away(&mut self.last_click, Instant::now(), pos, self.double_click);
                self.ignored_press
            }
            WindowEvent::MouseInput { state: ElementState::Released, button: MouseButton::Left, .. } => {
                std::mem::take(&mut self.ignored_press)
            }
            WindowEvent::Touch(t) if t.phase == TouchPhase::Started => {
                let pos = self.points(t.location);
                let away = touch_down(&mut self.last_click, Instant::now(), pos, self.double_click);
                if away {
                    self.ignored_finger = Some(t.id);
                }
                away
            }
            WindowEvent::Touch(t) if self.ignored_finger == Some(t.id) => {
                if matches!(t.phase, TouchPhase::Ended | TouchPhase::Cancelled) {
                    self.ignored_finger = None;
                }
                true
            }
            _ => false,
        }
    }

    /// Touch on the picture: a tap on the left or right third, or a swipe,
    /// steps back or on; a tap in the middle shows the controls, or pauses
    /// while they show.  While zoomed in, a finger pans instead of swiping.
    fn on_touch(&mut self, t: Touch, consumed: bool, event_loop: &ActiveEventLoop) {
        let now = Instant::now();
        let Screen::Viewer(v) = &self.screen else { return };
        let (zoomed, chrome) = (v.view.zoom > 1.0, v.chrome_alpha(now) > 0.0);
        match t.phase {
            TouchPhase::Started if self.finger.is_none() && !consumed => {
                self.finger = Some(Finger { id: t.id, start: t.location, last: t.location, at: now, chrome });
            }
            // A second finger makes it neither a tap nor a swipe.
            TouchPhase::Started | TouchPhase::Cancelled => self.finger = None,
            // A control under the finger took it: by now egui knows, though
            // it could not when the finger came down (a finger does not
            // hover first).
            TouchPhase::Moved | TouchPhase::Ended if consumed => {
                self.finger.take_if(|f| f.id == t.id);
            }
            TouchPhase::Moved => {
                let Some(f) = self.finger.as_mut().filter(|f| f.id == t.id) else { return };
                let last = std::mem::replace(&mut f.last, t.location);
                if zoomed {
                    let d = self.points(t.location) - self.points(last);
                    self.run(Cmd::View(Action::Pan(d)), event_loop);
                }
            }
            TouchPhase::Ended => {
                let Some(f) = self.finger.take_if(|f| f.id == t.id) else { return };
                if let Some(a) = self.touch_action(&f, t.location, zoomed) {
                    self.run(Cmd::View(a), event_loop);
                }
            }
        }
    }

    /// What a finger lifted at `end` asks for.  A tap in the middle while
    /// the controls are hidden shows them.
    fn touch_action(&mut self, f: &Finger, end: PhysicalPosition<f64>, zoomed: bool) -> Option<Action> {
        let width = f64::from(self.gfx.as_ref()?.window.inner_size().width);
        let (start, end, width) = (self.points(f.start), self.points(end), self.points(PhysicalPosition::new(width, 0.0)).x);
        let d = end - start;
        if !zoomed && d.x.abs() > SWIPE && d.x.abs() > d.y.abs() {
            return Some(if d.x < 0.0 { Action::Next } else { Action::Prev });
        }
        if d.length() >= TAP_SLOP || f.at.elapsed() >= TAP_TIME {
            return None;
        }
        let action = tap_action(end.x, width, f.chrome);
        if action.is_none() {
            if let Some(v) = self.viewer() {
                v.activity = Instant::now();
            }
            self.redraw();
        }
        action
    }
}

/// A left press at `pos` (points) that hit `hit`, on the slideshow `v` or
/// on the start screen, as the slideshow takes it.  Within the double-click
/// time `within` of the last press and close to it, it is the second of a
/// double click.  On the picture, that toggles fullscreen and leaves the
/// slide as it is, video and clock included, whether the first press hit
/// the picture or only brought the window to the front or closed a menu;
/// the rest of the burst goes nowhere, as the window moved under it.  A
/// burst that began on a control (or with a tap) does nothing here, however
/// long it goes on.
///
/// A single press on the picture steps back, but only once `within` has
/// passed, so that a double click never shows the slide before for a
/// moment and then starts this one over.  Zoomed in, it pans instead.  A
/// press on a control calls off a step still waiting: the user has moved
/// on.
fn left_press(
    last: &mut Option<Click>,
    v: Option<&mut Viewer>,
    at: Instant,
    pos: Option<egui::Pos2>,
    hit: Hit,
    within: Duration,
) -> Pressed {
    let first = last.take().filter(|c| c.followed_by(at, pos, within));
    match (first.map(|c| c.hit), v) {
        (Some(Hit::Control), _) => {
            *last = pos.map(|pos| Click { at, pos: Some(pos), hit: Hit::Control, away: false });
            Pressed::Other
        }
        (Some(_), Some(v)) if hit != Hit::Control => {
            v.back_at = None;
            // Fullscreen moves the window under the pointer.
            *last = Some(Click::nowhere(at));
            Pressed::Double
        }
        (_, v) => {
            *last = pos.map(|pos| Click { at, pos: Some(pos), hit, away: false });
            match (hit, v) {
                (Hit::Picture, Some(v)) => {
                    if v.view.zoom <= 1.0 {
                        v.step_back_at(at + within);
                    }
                    Pressed::Picture
                }
                (Hit::Control, Some(v)) => {
                    v.back_at = None;
                    Pressed::Other
                }
                _ => Pressed::Other,
            }
        }
    }
}

/// What a tap at `x` across a picture `width` wide asks for: back or on at
/// the sides, and in the middle a pause while the controls show, or else
/// only to show them (None).
fn tap_action(x: f32, width: f32, chrome: bool) -> Option<Action> {
    if x < width / 3.0 {
        Some(Action::Prev)
    } else if x > width * 2.0 / 3.0 {
        Some(Action::Next)
    } else {
        chrome.then_some(Action::TogglePause)
    }
}

/// Whether a click that asks for `cmd` takes away what it hit (see
/// `Click::away`), and whether (true) it moves the window under the
/// pointer: another screen, fullscreen, the row taken off the list (the
/// next moves up into its place), or the scrubber shown or closed.  A
/// button that stays where it is keeps its burst: a double-click on Pause
/// pauses and plays again.
fn takes_away(cmd: &Cmd) -> Option<bool> {
    match cmd {
        Cmd::Fullscreen => Some(true),
        Cmd::Picker | Cmd::Resume(_) | Cmd::Restart(_) | Cmd::Forget(_) | Cmd::View(Action::ToggleScrubber) => Some(false),
        _ => None,
    }
}

/// The click `last` remembers took away what it hit (see `Click::away`),
/// and (`moved`) moved the window under the pointer.
fn took_away(last: &mut Option<Click>, moved: bool) {
    if let Some(c) = last {
        c.away = true;
        if moved {
            c.pos = None;
        }
    }
}

/// The click `last` remembers closed the menu or list it was in, as a
/// choice in one does: the choice is gone from under the pointer.  A press
/// beside the menu that only closed it (`Hit::Window`) leaves the picture
/// there, and may begin a double click.
fn closed_menu(last: &mut Option<Click>) {
    if last.as_ref().is_some_and(|c| c.hit == Hit::Control) {
        took_away(last, false);
    }
}

/// A dialog's answer came at `at`.  The dialog closed over the window a
/// moment before, with the click that answered it: the rest of that
/// click's burst goes nowhere, whatever lies under the pointer now.
fn answered(last: &mut Option<Click>, at: Instant) {
    *last = Some(Click::nowhere(at));
}

/// A finger came down at `at`, `pos`: whether it goes nowhere (see
/// `lands_away`).  If not, it is remembered: a tap acts by itself, on a
/// control or in `App::on_touch`, so a press that follows it in a burst
/// does nothing more.
fn touch_down(last: &mut Option<Click>, at: Instant, pos: egui::Pos2, within: Duration) -> bool {
    if lands_away(last, at, Some(pos), within) {
        return true;
    }
    *last = Some(Click { at, pos: Some(pos), hit: Hit::Control, away: false });
    false
}

/// Whether a left press or a tap at `at`, `pos` goes nowhere: it comes in a
/// burst (each press within `within` of the one before) after a click that
/// took away what it hit (see `Click::away`).  The burst goes on from it,
/// so a triple click is one burst too.
fn lands_away(last: &mut Option<Click>, at: Instant, pos: Option<egui::Pos2>, within: Duration) -> bool {
    let Some(c) = last.as_mut().filter(|c| c.away && c.followed_by(at, pos, within)) else { return false };
    c.at = at;
    if pos.is_some() {
        c.pos = pos;
    }
    true
}

/// How soon a second click makes a double click: on Windows, the time set
/// in the system's mouse settings, within the 200 to 900 ms they offer;
/// elsewhere 400 ms.
fn double_click_time() -> Duration {
    #[cfg(windows)]
    {
        // SAFETY: no arguments, and it cannot fail.
        let ms = unsafe { windows::Win32::UI::Input::KeyboardAndMouse::GetDoubleClickTime() };
        Duration::from_millis(u64::from(ms).clamp(200, 900))
    }
    #[cfg(not(windows))]
    Duration::from_millis(400)
}

/// The window's icon.  On Windows, the exe's (build.rs puts it there in
/// every size); elsewhere, drawn from the PNG.
fn window_icon() -> Option<Icon> {
    #[cfg(windows)]
    {
        use winit::platform::windows::IconExtWindows;
        Icon::from_resource(1, None).ok()
    }
    #[cfg(not(windows))]
    {
        let png = image::load_from_memory_with_format(include_bytes!("../../assets/icon.png"), image::ImageFormat::Png).ok()?;
        let png = png.into_rgba8();
        let (w, h) = png.dimensions();
        Icon::from_rgba(png.into_raw(), w, h).ok()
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

/// The character a key stands for in shortcuts.  Mostly the one it types,
/// so on QWERTZ or AZERTY the key labelled Z is Z, and the zoom and slide
/// time marks (+ - _ = [ ]) are wherever the layout types them, even on
/// the digit row (AZERTY's -, AltGr+8 for [ on QWERTZ).  Otherwise the
/// digit row is its digits (AZERTY types & é " à there without Shift).  A
/// key that types no Latin character (Russian, Greek, Arabic, Hebrew
/// layouts), or a dead key (AZERTY's ^), is the one at its place on a US
/// keyboard, as in other programs.
fn shortcut_char(key: &Key, place: PhysicalKey) -> Option<char> {
    let at = key_place(place);
    let s = match key {
        Key::Character(s) => s,
        Key::Dead(_) => return at,
        _ => return None,
    };
    let mut chars = s.chars().flat_map(char::to_lowercase);
    let typed = chars.next().filter(|_| chars.next().is_none());
    match typed {
        Some(c @ ('+' | '-' | '_' | '=' | '[' | ']')) => Some(c),
        _ if at.is_some_and(|c| c.is_ascii_digit()) => at,
        Some(c) if c.is_ascii() => Some(c),
        _ => at,
    }
}

/// What a key types on a US keyboard: letters, digits, - = [ ].
fn key_place(key: PhysicalKey) -> Option<char> {
    use KeyCode as K;
    #[rustfmt::skip]
    const LETTERS: [KeyCode; 26] = [
        K::KeyA, K::KeyB, K::KeyC, K::KeyD, K::KeyE, K::KeyF, K::KeyG, K::KeyH, K::KeyI, K::KeyJ, K::KeyK, K::KeyL, K::KeyM,
        K::KeyN, K::KeyO, K::KeyP, K::KeyQ, K::KeyR, K::KeyS, K::KeyT, K::KeyU, K::KeyV, K::KeyW, K::KeyX, K::KeyY, K::KeyZ,
    ];
    const DIGITS: [KeyCode; 10] =
        [K::Digit0, K::Digit1, K::Digit2, K::Digit3, K::Digit4, K::Digit5, K::Digit6, K::Digit7, K::Digit8, K::Digit9];
    let PhysicalKey::Code(code) = key else { return None };
    let nth = |keys: &[KeyCode], first: u8| keys.iter().position(|&k| k == code).map(|i| char::from(first + i as u8));
    nth(&LETTERS, b'a').or_else(|| nth(&DIGITS, b'0')).or(match code {
        K::Minus => Some('-'),
        K::Equal => Some('='),
        K::BracketLeft => Some('['),
        K::BracketRight => Some(']'),
        _ => None,
    })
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

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::Wake => self.woken.store(false, Ordering::Release),
            UserEvent::Quit => {
                log::info!("asked to quit");
                self.quit(event_loop);
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        if self.gfx.is_none() || self.ignored(&event) {
            return;
        }
        // Pressing on the window's edge resizes it; egui never sees that.
        if let WindowEvent::MouseInput { state: ElementState::Pressed, button: MouseButton::Left, .. } = event
            && let Some(cursor) = self.cursor
            && let Some(dir) = self.resize_edge(cursor)
        {
            if let Some(g) = &self.gfx {
                let _ = g.window.drag_resize_window(dir);
            }
            self.last_click = Some(Click { at: Instant::now(), pos: Some(self.points(cursor)), hit: Hit::Control, away: false });
            return;
        }
        // Read before egui sees the event: a click that closes a menu does
        // only that.
        let popup = self.gfx.as_ref().is_some_and(|g| egui::Popup::is_any_open(&g.egui));
        let response = self.gfx.as_mut().map(|g| g.on_event(&event)).unwrap_or_default();
        let consumed = response.consumed;
        // egui needs a frame for this input (a scroll, a key) even where
        // nothing else draws one, as on the start screen.
        if response.repaint && !matches!(event, WindowEvent::RedrawRequested) {
            self.redraw();
        }
        match event {
            WindowEvent::CloseRequested => {
                log::info!("window closed");
                self.quit(event_loop);
            }
            WindowEvent::RedrawRequested => self.draw(event_loop),
            WindowEvent::Focused(focused) => {
                self.focused = focused;
                self.focused_at = focused.then(Instant::now);
                if focused && matches!(self.screen, Screen::Picker) {
                    self.refresh_recents();
                }
            }
            WindowEvent::Moved(_) => {
                self.place_changed = true;
                let bound = self.bound();
                if let Some(v) = self.viewer() {
                    v.set_bound(bound);
                }
            }
            // Minimising may say only this (X11).
            WindowEvent::Resized(_) | WindowEvent::Occluded(_) => self.place_changed = true,
            WindowEvent::ModifiersChanged(m) => self.modifiers = m.state(),
            WindowEvent::DroppedFile(p) => self.dropped.push(p),
            WindowEvent::KeyboardInput { event, is_synthetic: false, .. }
                if event.state == ElementState::Pressed && (!consumed || self.keys_are_ours()) =>
            {
                self.on_key(&event, event_loop);
            }
            WindowEvent::CursorMoved { position, .. } => self.on_mouse_moved(position),
            WindowEvent::CursorLeft { .. } => self.cursor = None,
            WindowEvent::MouseInput { state: ElementState::Released, button, .. } => {
                if button == MouseButton::Left {
                    self.panning = None;
                }
            }
            WindowEvent::MouseInput { button, .. } => {
                let activation = self.activation_click();
                let hit = if consumed {
                    Hit::Control
                } else if popup || activation {
                    Hit::Window
                } else {
                    Hit::Picture
                };
                self.on_press(button, hit, event_loop);
            }
            WindowEvent::Touch(t) => self.on_touch(t, consumed, event_loop),
            WindowEvent::MouseWheel { delta, .. } if !consumed => self.on_wheel(delta, event_loop),
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        while let Ok(answer) = self.answers.1.try_recv() {
            self.asking = false;
            answered(&mut self.last_click, Instant::now());
            if let Some(c) = answer {
                self.run(c, event_loop);
            }
        }
        if !self.dropped.is_empty() {
            let dropped = std::mem::take(&mut self.dropped);
            self.open_paths(dropped);
        }
        if let Some(mut b) = self.batch.take() {
            let (paths, more) = b.arrivals.take();
            if !paths.is_empty() {
                self.arrived(&mut b, paths);
            }
            self.batch = more.then_some(b);
        }
        // Once the turn's events are in: a maximise moves the window before
        // the system says it is maximised.
        if std::mem::take(&mut self.place_changed) {
            self.track_place();
        }
        if let Some((generation, recents)) = self.fresh_recents.lock().unwrap().take()
            && generation == self.recents_gen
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
        // When something on screen next changes, and when to wake up anyway:
        // to save the slideshow's place, or to read the saved sessions.
        let mut deadline = self.egui_repaint;
        let mut wake;
        let mut save = None;
        let mut audio = None;
        if let Screen::Viewer(v) = &mut self.screen {
            v.pump(self.gfx.as_mut(), now);
            let backlog = v.backlog;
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
                self.save_place();
            }
            wake = Some(if backlog { now } else { self.last_save + CHECKPOINT });
        } else {
            if now.duration_since(self.refreshed_at) >= RECENTS_REFRESH {
                self.refresh_recents();
                self.save_place();
            }
            wake = Some(self.refreshed_at + RECENTS_REFRESH);
        }
        // After the replies the pump brought in; one question at a time.
        if !self.asking
            && let Screen::Viewer(v) = &self.screen
            && let Some(r) = v.refused.first()
        {
            self.confirm_erase(r.path.clone(), r.why);
        }
        if due {
            self.redraw();
        }
        if let Some((base, s)) = save {
            self.save_progress(base, s);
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
        self.awake.set(matches!(&self.screen, Screen::Viewer(v) if !v.paused) && !self.minimized);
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

/// The extensions the Open file dialog lists.  Linux dialogs match them
/// case by case, so there each letter takes both cases ("*.[jJ][pP][gG]"),
/// or IMG_0001.JPG would be hidden; Windows matches them either way.
fn dialog_extensions() -> Vec<String> {
    let exts = crate::media::format::EXTENSIONS.iter().map(|(e, _)| *e).chain(["txt", "m3u", "m3u8"]);
    if cfg!(target_os = "linux") { exts.map(any_case).collect() } else { exts.map(str::to_owned).collect() }
}

/// "jpg" as a glob that matches it in any case: "[jJ][pP][gG]".
fn any_case(ext: &str) -> String {
    ext.chars()
        .map(|c| if c.is_ascii_alphabetic() { format!("[{}{}]", c.to_ascii_lowercase(), c.to_ascii_uppercase()) } else { c.to_string() })
        .collect()
}

/// Of several folders or files given at once (dropped, or on the command
/// line), the first known to hold something to play (see
/// `source::plays`), else the first that opens at all, with a note saying
/// so: one slideshow, not one after another.  Failing that, why the first
/// cannot.  One path opens as it is.
pub fn first_playable(paths: &[PathBuf]) -> Result<(source::Target, Option<String>), String> {
    let note = |path: &PathBuf| (paths.len() > 1).then(|| format!("Opened {}: drop one folder or file at a time", viewer::file_name(path)));
    // Looking inside lists and folders takes no longer than this in all.
    let deadline = Instant::now() + source::AVAILABLE_WAIT;
    let (mut first, mut error) = (None, None);
    for path in paths {
        match source::classify(path) {
            Ok(t) if paths.len() == 1 || source::plays(&t, deadline) => return Ok((t, note(path))),
            Ok(t) => {
                first.get_or_insert((t, path));
            }
            Err(e) => {
                error.get_or_insert(e);
            }
        }
    }
    match first {
        Some((t, path)) => Ok((t, note(path))),
        None => Err(error.unwrap_or_else(|| "Nothing to open".into())),
    }
}

/// What paths that other launches handed over change (see `handoff`):
/// `paths` are the window's own and every one that arrived, `on_screen`
/// the folder or list it shows.  The slideshow to open instead, if any,
/// and the note naming what plays.
pub fn rechoose(paths: &[PathBuf], on_screen: Option<&Path>) -> Option<(Option<source::Target>, String)> {
    let (t, note) = first_playable(paths).ok()?;
    let other = Some(t.source.as_path()) != on_screen;
    Some((other.then_some(t), note?))
}

/// Parse a sort order name from the command line.
pub fn parse_sort(s: &str) -> Result<Sort, String> {
    Sort::parse(s).ok_or_else(|| format!("unknown order {s:?} (random, name, date, native)"))
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use egui::pos2;
    use winit::keyboard::{Key, KeyCode, NamedKey, PhysicalKey};

    use super::{Cmd, Hit, Pressed, answered, closed_menu, lands_away, left_press, takes_away, tap_action, took_away, touch_down};
    use crate::app::viewer::Action;
    use crate::app::viewer::tests::{folder, name, scanned, shown, viewer};
    use crate::collection::Sort;

    /// The double-click time the tests are written for, whatever the
    /// system's.
    const DOUBLE_CLICK: Duration = Duration::from_millis(400);

    #[test]
    fn a_double_click_leaves_the_slide_its_clock_and_its_pause() {
        let dir = folder();
        let mut v = viewer(dir.path(), Sort::Name, "b.png");
        shown(&mut v);
        for paused in [false, true] {
            if paused {
                v.apply(Action::TogglePause);
            }
            let mut last = None;
            let (clock, elapsed) = (v.shown_at, v.paused_elapsed());
            let t = Instant::now();
            assert_eq!(left_press(&mut last, Some(&mut v), t, Some(pos2(300.0, 200.0)), Hit::Picture, DOUBLE_CLICK), Pressed::Picture);
            // Nothing moves while a second click may still come.
            v.pump(None, t + DOUBLE_CLICK / 2);
            assert_eq!(name(&v), "b.png");
            let second = left_press(&mut last, Some(&mut v), t + DOUBLE_CLICK / 2, Some(pos2(302.0, 201.0)), Hit::Picture, DOUBLE_CLICK);
            assert_eq!(second, Pressed::Double);
            v.pump(None, t + DOUBLE_CLICK * 3);
            assert_eq!((name(&v).as_str(), v.shown_at, v.paused_elapsed(), v.paused), ("b.png", clock, elapsed, paused));
        }
    }

    /// Something the user does, at a time (ms) after the first.
    enum Input {
        /// A left press at x (y is 200) that hit this, in the slideshow.
        Press(Hit, u64, f32),
        /// A left press at x where a control is, which must go nowhere
        /// (false) or reach the control (true).
        Aimed(u64, f32, bool),
        /// A left press on a control of the start screen.
        StartScreen(u64, f32),
        /// The click of the press or tap before asked for this.
        Clicked(Cmd),
        /// The click of the press or tap before closed the menu or list it
        /// was in.
        ClosedMenu,
        /// A dialog's answer came: a folder or file to open, or none.
        Answer(u64),
        /// A tap at x on the picture, in a window 1280 wide, with the
        /// controls showing.
        Tap(u64, f32),
        /// A tap at x that a control took.
        TapControl(u64, f32),
        /// A key, the wheel, or another mouse button.
        Do(Action, u64),
    }

    #[test]
    fn presses_step_back_or_go_fullscreen_as_the_user_meant() {
        use Hit::{Control, Picture, Window};
        use Input::{Aimed, Answer, Clicked, ClosedMenu, Do, Press, StartScreen, Tap, TapControl};
        let dir = folder();
        for (name, grey) in [("d.png", 60), ("e.png", 180)] {
            image::GrayImage::from_pixel(256, 256, image::Luma([grey])).save(dir.path().join(name)).unwrap();
        }
        // From the slide shown, what the inputs leave on screen, and
        // whether they toggled fullscreen.
        #[rustfmt::skip]
        let table: Vec<(&str, Vec<Input>, &str, bool)> = vec![
            ("d.png", vec![Press(Picture, 0, 300.0)], "c.png", false),
            ("d.png", vec![Press(Picture, 0, 300.0), Press(Picture, 120, 302.0)], "d.png", true),
            ("d.png", vec![Press(Picture, 0, 300.0), Press(Picture, 120, 500.0)], "b.png", false),
            ("d.png", vec![Press(Picture, 0, 300.0), Press(Picture, 500, 300.0)], "b.png", false),
            // Another move while the click waits: as if it had stepped at once.
            ("d.png", vec![Press(Picture, 0, 300.0), Do(Action::Prev, 150)], "b.png", false),
            ("d.png", vec![Press(Picture, 0, 300.0), Do(Action::Prev, 150), Do(Action::Prev, 160)], "a.png", false),
            ("d.png", vec![Press(Picture, 0, 300.0), Do(Action::Next, 120)], "d.png", false),
            ("d.png", vec![Press(Picture, 0, 300.0), Do(Action::Next, 120), Do(Action::Next, 130)], "e.png", false),
            ("d.png", vec![Press(Picture, 0, 300.0), Do(Action::Skip(-100), 100)], "a.png", false),
            ("e.png", vec![Press(Picture, 0, 300.0), Do(Action::Skip(100), 100)], "e.png", false),
            ("d.png", vec![Press(Picture, 0, 300.0), Do(Action::First, 100)], "a.png", false),
            ("a.png", vec![Press(Picture, 0, 300.0), Do(Action::First, 100)], "a.png", false),
            ("e.png", vec![Press(Picture, 0, 300.0), Do(Action::Last, 100)], "e.png", false),
            ("d.png", vec![Press(Picture, 0, 300.0), Do(Action::TogglePause, 100), Do(Action::TogglePause, 200)], "c.png", false),
            // A press on a control calls the step off.
            ("d.png", vec![Press(Picture, 0, 300.0), Press(Control, 100, 600.0)], "d.png", false),
            // The second press of a double click on Continue or Start over
            // lands on the slideshow they opened.
            ("d.png", vec![StartScreen(0, 300.0), Clicked(Cmd::Resume(0)), Press(Picture, 120, 301.0)], "d.png", false),
            ("d.png", vec![StartScreen(0, 300.0), Clicked(Cmd::Resume(0)), Press(Picture, 120, 301.0), Press(Picture, 600, 301.0)], "c.png", false),
            ("d.png", vec![StartScreen(0, 300.0), Clicked(Cmd::Restart(0)), Press(Picture, 120, 500.0)], "c.png", false),
            ("d.png", vec![Press(Control, 0, 300.0), Press(Control, 120, 300.0)], "d.png", false),
            // A burst that began there does nothing, however long.
            ("d.png", vec![StartScreen(0, 300.0), Clicked(Cmd::Resume(0)), Press(Picture, 150, 301.0), Press(Picture, 300, 301.0)], "d.png", false),
            ("d.png", vec![StartScreen(0, 300.0), Clicked(Cmd::Resume(0)), Press(Picture, 150, 301.0), Press(Picture, 300, 301.0), Press(Picture, 450, 300.0)], "d.png", false),
            ("d.png", vec![StartScreen(0, 300.0), Clicked(Cmd::Resume(0)), Press(Picture, 300, 301.0), Press(Picture, 600, 301.0), Press(Picture, 900, 301.0)], "d.png", false),
            // Nor does one that began on a control which then went away by
            // itself (the video bar, as the video's slide ends).
            ("d.png", vec![Press(Control, 0, 300.0), Press(Picture, 150, 301.0), Press(Picture, 300, 301.0)], "d.png", false),
            ("d.png", vec![Press(Control, 0, 300.0), Press(Picture, 150, 301.0), Press(Picture, 300, 301.0), Press(Picture, 450, 300.0)], "d.png", false),
            // The top bar's fullscreen button moves the window under the
            // pointer: the rest of the burst lands elsewhere in it.
            ("d.png", vec![Press(Control, 0, 1218.0), Clicked(Cmd::Fullscreen), Press(Picture, 120, 1378.0)], "d.png", false),
            ("d.png", vec![Press(Control, 0, 1218.0), Clicked(Cmd::Fullscreen), Press(Picture, 120, 1378.0), Press(Picture, 240, 1379.0)], "d.png", false),
            ("d.png", vec![Press(Control, 0, 1218.0), Clicked(Cmd::Fullscreen), Press(Control, 120, 1378.0), Press(Picture, 240, 1378.0)], "d.png", false),
            // So does a double click on the bar, for a triple click.
            ("d.png", vec![Press(Control, 0, 300.0), Press(Control, 120, 300.0), Clicked(Cmd::Fullscreen), Press(Picture, 240, 460.0)], "d.png", false),
            ("d.png", vec![Press(Control, 0, 1218.0), Clicked(Cmd::Fullscreen), Press(Picture, 600, 1378.0)], "c.png", false),
            // A press that brought the window to the front or closed a menu
            // does only that, but can begin a double click.
            ("d.png", vec![Press(Window, 0, 300.0)], "d.png", false),
            ("d.png", vec![Press(Window, 0, 300.0), Press(Picture, 120, 302.0)], "d.png", true),
            ("d.png", vec![Press(Window, 0, 300.0), ClosedMenu, Press(Picture, 120, 302.0)], "d.png", true),
            ("d.png", vec![Press(Window, 0, 300.0), Press(Window, 120, 302.0)], "d.png", true),
            ("d.png", vec![Press(Window, 0, 300.0), Press(Picture, 120, 500.0)], "c.png", false),
            ("d.png", vec![Press(Window, 0, 300.0), Press(Picture, 500, 300.0)], "c.png", false),
            // Zoomed in, a press pans; two still go fullscreen.
            ("d.png", vec![Do(Action::Zoom(2.0, None), 0), Press(Picture, 10, 300.0)], "d.png", false),
            ("d.png", vec![Do(Action::Zoom(2.0, None), 0), Press(Picture, 10, 300.0), Press(Picture, 130, 300.0)], "d.png", true),
            // A double click on the picture moves the window under the
            // pointer too: the rest of the burst goes nowhere, not even to
            // the Close button now where the picture was in fullscreen.
            ("d.png", vec![Press(Picture, 0, 300.0), Press(Picture, 120, 300.0), Press(Picture, 240, 300.0)], "d.png", true),
            ("d.png", vec![Press(Picture, 0, 300.0), Press(Picture, 120, 300.0), Press(Picture, 240, 300.0), Press(Picture, 360, 300.0)], "d.png", true),
            ("d.png", vec![Press(Picture, 0, 1414.0), Press(Picture, 300, 1414.0), Aimed(600, 1254.0, false)], "d.png", true),
            ("d.png", vec![Press(Picture, 0, 1414.0), Press(Picture, 300, 1414.0), Aimed(600, 1255.0, false), Aimed(900, 1255.0, false)], "d.png", true),
            ("d.png", vec![Press(Picture, 0, 300.0), Press(Picture, 120, 300.0), Press(Picture, 600, 300.0)], "c.png", true),
            // A dialog closes over the window with the click that answered
            // it: the rest of a double click on its Open or Cancel goes
            // nowhere, on the slideshow opened or the start screen.
            ("d.png", vec![Answer(0), Press(Picture, 300, 640.0)], "d.png", false),
            ("d.png", vec![Answer(0), Press(Picture, 200, 640.0), Press(Picture, 500, 641.0)], "d.png", false),
            ("d.png", vec![Answer(0), Press(Picture, 300, 640.0), Press(Picture, 900, 640.0)], "c.png", false),
            ("d.png", vec![Answer(0), Press(Picture, 450, 640.0)], "c.png", false),
            ("d.png", vec![Answer(0), Aimed(250, 1000.0, false)], "d.png", false),
            // A recent slideshow's X takes its row off the list, and the next
            // moves up under the pointer: slow double and triple clicks
            // remove one row.
            ("d.png", vec![StartScreen(0, 1250.0), Clicked(Cmd::Forget(1)), Aimed(350, 1250.0, false)], "d.png", false),
            ("d.png", vec![StartScreen(0, 1250.0), Clicked(Cmd::Forget(1)), Aimed(150, 1250.0, false), Aimed(300, 1250.0, false)], "d.png", false),
            ("d.png", vec![StartScreen(0, 1250.0), Clicked(Cmd::Forget(1)), Aimed(300, 1250.0, false), Aimed(600, 1250.0, false)], "d.png", false),
            ("d.png", vec![StartScreen(0, 1250.0), Clicked(Cmd::Forget(1)), Aimed(150, 1250.0, false), Aimed(600, 1250.0, true)], "d.png", false),
            // A choice in a menu or list closes it: the rest of a double
            // click on one (Delete, say) goes nowhere, not to the seek bar,
            // the volume or the scrubber under it, nor to Continue under the
            // start screen's Order list.
            ("d.png", vec![Press(Control, 0, 640.0), ClosedMenu, Aimed(300, 640.0, false)], "d.png", false),
            ("d.png", vec![Press(Control, 0, 1190.0), ClosedMenu, Aimed(300, 1190.0, false)], "d.png", false),
            ("d.png", vec![Press(Control, 0, 400.0), ClosedMenu, Aimed(150, 400.0, false), Aimed(300, 400.0, false)], "d.png", false),
            ("d.png", vec![StartScreen(0, 150.0), ClosedMenu, Aimed(250, 150.0, false)], "d.png", false),
            ("d.png", vec![Press(Control, 0, 300.0), ClosedMenu, Press(Picture, 150, 301.0), Press(Picture, 600, 301.0)], "c.png", false),
            // The scrubber shown or closed takes the burst too; a button that
            // stays (Pause) keeps it.
            ("d.png", vec![Press(Control, 0, 640.0), Clicked(Cmd::View(Action::ToggleScrubber)), Aimed(150, 640.0, false)], "d.png", false),
            ("d.png", vec![Press(Control, 0, 1100.0), Clicked(Cmd::View(Action::TogglePause)), Aimed(150, 1100.0, true)], "d.png", false),
            // Taps follow the same rule.  The second tap of a double tap on
            // Start over (69% across) or Continue (63%), on the fullscreen
            // button, on an X or on a menu's choice neither steps nor pauses.
            ("d.png", vec![TapControl(0, 889.0), Clicked(Cmd::Restart(0)), Tap(120, 889.0)], "d.png", false),
            ("d.png", vec![TapControl(0, 803.0), Clicked(Cmd::Resume(0)), Tap(120, 803.0)], "d.png", false),
            ("d.png", vec![TapControl(0, 803.0), Clicked(Cmd::Resume(0)), Tap(120, 803.0), Tap(240, 804.0)], "d.png", false),
            ("d.png", vec![TapControl(0, 1218.0), Clicked(Cmd::Fullscreen), Tap(120, 1378.0)], "d.png", false),
            ("d.png", vec![TapControl(0, 803.0), Clicked(Cmd::Resume(0)), Tap(500, 1000.0)], "e.png", false),
            ("d.png", vec![TapControl(0, 1000.0), Clicked(Cmd::Forget(0)), Tap(150, 1000.0)], "d.png", false),
            ("d.png", vec![TapControl(0, 640.0), ClosedMenu, Tap(150, 640.0)], "d.png", false),
            ("d.png", vec![TapControl(0, 1000.0), ClosedMenu, Tap(150, 1000.0), Tap(300, 1000.0)], "d.png", false),
            // Quick taps on the picture step each time; a press made of a
            // tap does nothing more.
            ("c.png", vec![Tap(0, 1000.0), Tap(150, 1001.0)], "e.png", false),
            ("c.png", vec![Tap(0, 100.0), Tap(150, 101.0)], "a.png", false),
            ("c.png", vec![Tap(0, 1000.0), Press(Picture, 30, 1000.0)], "d.png", false),
        ];
        for (row, (from, inputs, to, fullscreen)) in table.into_iter().enumerate() {
            let mut v = viewer(dir.path(), Sort::Name, from);
            shown(&mut v);
            scanned(&mut v);
            let clock = v.shown_at;
            let (mut last, mut toggled) = (None, false);
            let t = Instant::now();
            let mut end = t;
            for input in inputs {
                let at = |ms| t + Duration::from_millis(ms);
                match input {
                    Press(hit, ms, x) => {
                        v.pump(None, at(ms));
                        let pos = Some(pos2(x, 200.0));
                        if !lands_away(&mut last, at(ms), pos, DOUBLE_CLICK) {
                            toggled ^= left_press(&mut last, Some(&mut v), at(ms), pos, hit, DOUBLE_CLICK) == Pressed::Double;
                        }
                        end = at(ms);
                    }
                    Aimed(ms, x, reaches) => {
                        v.pump(None, at(ms));
                        let pos = Some(pos2(x, 200.0));
                        let nowhere = lands_away(&mut last, at(ms), pos, DOUBLE_CLICK);
                        assert_eq!(!nowhere, reaches, "row {row} at {ms} ms");
                        if !nowhere {
                            left_press(&mut last, Some(&mut v), at(ms), pos, Control, DOUBLE_CLICK);
                        }
                        end = at(ms);
                    }
                    StartScreen(ms, x) => {
                        assert_eq!(left_press(&mut last, None, at(ms), Some(pos2(x, 200.0)), Control, DOUBLE_CLICK), Pressed::Other);
                        end = at(ms);
                    }
                    Clicked(cmd) => {
                        if let Some(moved) = takes_away(&cmd) {
                            took_away(&mut last, moved);
                        }
                    }
                    ClosedMenu => closed_menu(&mut last),
                    Answer(ms) => {
                        answered(&mut last, at(ms));
                        end = at(ms);
                    }
                    Tap(ms, x) | TapControl(ms, x) => {
                        v.pump(None, at(ms));
                        if !touch_down(&mut last, at(ms), pos2(x, 200.0), DOUBLE_CLICK)
                            && matches!(input, Tap(..))
                            && let Some(a) = tap_action(x, 1280.0, true)
                        {
                            v.apply(a);
                        }
                        end = at(ms);
                    }
                    Do(a, ms) => {
                        v.pump(None, at(ms));
                        v.apply(a);
                        end = at(ms);
                    }
                }
            }
            v.pump(None, end + DOUBLE_CLICK * 2);
            assert_eq!((name(&v).as_str(), toggled, v.paused), (to, fullscreen, false), "row {row}");
            // Staying is staying: the slide is not shown anew.
            if from == to {
                assert_eq!(v.shown_at, clock, "row {row}");
            }
        }
    }

    fn shortcut(typed: &str, place: KeyCode) -> Option<char> {
        super::shortcut_char(&Key::Character(typed.into()), PhysicalKey::Code(place))
    }

    #[test]
    fn shortcuts_follow_the_layout_where_it_types_latin() {
        assert_eq!(shortcut("c", KeyCode::KeyC), Some('c'));
        assert_eq!(shortcut("F", KeyCode::KeyF), Some('f'));
        // AZERTY: Z sits where US has W, and Ctrl+Z must not quit.
        assert_eq!(shortcut("z", KeyCode::KeyW), Some('z'));
        assert_eq!(shortcut("a", KeyCode::KeyQ), Some('a'));
        // QWERTZ: Z sits where US has Y.
        assert_eq!(shortcut("z", KeyCode::KeyY), Some('z'));
        assert_eq!(shortcut("+", KeyCode::NumpadAdd), Some('+'));
        assert_eq!(shortcut("]", KeyCode::BracketRight), Some(']'));
    }

    #[test]
    fn shortcuts_use_the_place_where_the_layout_types_other_scripts() {
        assert_eq!(shortcut("с", KeyCode::KeyC), Some('c')); // Russian
        assert_eq!(shortcut("я", KeyCode::KeyZ), Some('z'));
        assert_eq!(shortcut("ق", KeyCode::KeyF), Some('f')); // Arabic
        assert_eq!(shortcut("х", KeyCode::BracketLeft), Some('['));
        assert_eq!(shortcut("ς", KeyCode::KeyW), Some('w')); // Greek
        assert_eq!(shortcut("ש", KeyCode::KeyA), Some('a')); // Hebrew
        assert_eq!(shortcut("ё", KeyCode::Backquote), None); // no shortcut there
    }

    #[test]
    fn the_digit_row_is_digits_on_any_layout() {
        // AZERTY types & é " à there without Shift.
        assert_eq!(shortcut("&", KeyCode::Digit1), Some('1'));
        assert_eq!(shortcut("é", KeyCode::Digit2), Some('2'));
        assert_eq!(shortcut("\"", KeyCode::Digit3), Some('3'));
        assert_eq!(shortcut("à", KeyCode::Digit0), Some('0'));
        assert_eq!(shortcut("(", KeyCode::Digit5), Some('5'));
        assert_eq!(shortcut("1", KeyCode::Numpad1), Some('1'));
    }

    #[test]
    fn zoom_and_slide_time_marks_are_where_the_layout_types_them() {
        // AZERTY: - and _ on the digit row, AltGr+5 for [.
        assert_eq!(shortcut("-", KeyCode::Digit6), Some('-'));
        assert_eq!(shortcut("_", KeyCode::Digit8), Some('_'));
        assert_eq!(shortcut("[", KeyCode::Digit5), Some('['));
        // QWERTZ: AltGr+8 and AltGr+9; its ] key types +.
        assert_eq!(shortcut("[", KeyCode::Digit8), Some('['));
        assert_eq!(shortcut("]", KeyCode::Digit9), Some(']'));
        assert_eq!(shortcut("+", KeyCode::BracketRight), Some('+'));
        // Czech + on Digit1; Swiss German Shift+1 and Shift+0.
        assert_eq!(shortcut("+", KeyCode::Digit1), Some('+'));
        assert_eq!(shortcut("=", KeyCode::Digit0), Some('='));
        assert_eq!(shortcut(")", KeyCode::Minus), Some(')'));
    }

    #[test]
    fn dead_keys_are_the_key_at_their_place() {
        let dead = |c, place| super::shortcut_char(&Key::Dead(Some(c)), PhysicalKey::Code(place));
        assert_eq!(dead('^', KeyCode::BracketLeft), Some('[')); // AZERTY
        assert_eq!(dead('`', KeyCode::Backquote), None);
    }

    #[test]
    fn named_keys_are_no_characters() {
        let place = PhysicalKey::Code(KeyCode::Numpad4);
        assert_eq!(super::shortcut_char(&Key::Named(NamedKey::ArrowLeft), place), None);
    }

    #[test]
    fn dialog_globs_take_both_cases() {
        assert_eq!(super::any_case("jpg"), "[jJ][pP][gG]");
        assert_eq!(super::any_case("m3u8"), "[mM]3[uU]8");
    }
}
