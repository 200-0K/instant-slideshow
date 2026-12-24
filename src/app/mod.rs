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
mod phone;
mod picker;
mod place;
mod slides;
pub mod source;
mod texture;
mod updates;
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

use awake::Need;
use bench::Bench;
use chrome::WinState;
use gfx::Gfx;
use phone::Phone;
use picker::Picker;
use updates::Updates;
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
    Update(updates::Ask),
    Phone(phone::Ask),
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
    updates: Updates,
    phone: Phone,
    /// Start the program again after this: it was updated.
    restart: bool,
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
    /// what lay under the pointer went away, as a dialog over it closed
    /// (see `away`).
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
    /// A press on the picture steps back at once.  Quick presses each step:
    /// a double click is no fullscreen, which a user going back fast would
    /// get by mistake.
    Back,
    /// A press on the zoomed-in picture starts panning it.
    Pan,
    /// Anything else, which the slideshow leaves alone.
    Other,
}

/// Other launches' paths, while more may come (see `handoff`), and the
/// latest burst of them.
struct Batch {
    arrivals: handoff::Arrivals,
    burst: Burst,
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
        let updates = Updates::new(&state.updates, wake.clone());
        if opts.bench.is_none() {
            updates.tidy_up();
        }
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
            updates,
            phone: Phone::default(),
            restart: false,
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

    /// Take the paths that other launches hand over (see `handoff`);
    /// `paths` are this window's own.
    pub fn listen(&mut self, arrivals: handoff::Arrivals, paths: &[PathBuf]) {
        arrivals.wake_with(self.wake.clone());
        self.batch = Some(Batch { arrivals, burst: Burst::new(self.started, paths) });
    }

    /// Why the window could not be made, if it could not.
    pub fn failure(&self) -> Option<&str> {
        self.failure.as_deref()
    }

    /// Start the new version, if the window closed to do that.  Returns
    /// only if there is none, or on Windows.
    pub fn restart(&self) -> std::io::Result<()> {
        if self.restart { self.updates.restart() } else { Ok(()) }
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
            Err(e) => self.say(e),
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

    /// A launch's paths, handed over at `at` (see `handoff`): what they
    /// open plays (see `Burst::arrive`), and as the user opened them, the
    /// window comes to the front even when nothing changes.
    fn arrived(&mut self, burst: &mut Burst, at: Instant, paths: Vec<PathBuf>) {
        let n = paths.len();
        let Arrived { open, note } = burst.arrive(at, paths, self.showing().as_deref());
        let opens = open.as_ref().map_or("nothing new".into(), |t| t.source.display().to_string());
        log::info!("paths handed over: {n}, opening {opens}{}", note.as_ref().map(|n| format!(", noting {n:?}")).unwrap_or_default());
        match (open, note) {
            (Some(t), note) => self.open(&t, note),
            (None, Some(note)) => self.say(note),
            (None, None) => {}
        }
        if let Some(g) = &self.gfx {
            if g.window.is_minimized() == Some(true) {
                g.window.set_minimized(false);
            }
            g.window.focus_window();
        }
    }

    /// Save the slideshow's position and free its textures.
    fn leave_viewer(&mut self) {
        self.phone.close();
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

    /// Continue (or start over) a recent slideshow, unless its folder or
    /// list is gone: then say so and stay here.
    fn resume(&mut self, mut s: Session, restart: bool) {
        if restart {
            s.restart();
        }
        match source::check(&s) {
            Ok(start) => self.show(s, start),
            Err(why) => self.say(why),
        }
    }

    /// Show a message over what is on screen.
    fn say(&mut self, note: String) {
        match &mut self.screen {
            Screen::Viewer(v) => v.toast(note),
            Screen::Picker => self.picker.error = Some(note),
        }
        self.redraw();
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
        s.last_page = v.slide().map_or(0, |s| s.page);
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

    /// What came of an update, or of looking for one.
    fn updated(&mut self, news: updates::News, event_loop: &ActiveEventLoop) {
        if let Some(heard) = news.heard {
            self.state.updates = heard.clone();
            self.saver.save(move |st| st.updates = heard);
        }
        if news.error.is_some() {
            self.picker.error = news.error;
        }
        // A slideshow goes on, here or on a phone, and so does a dialog: the
        // start screen offers the new version then.
        let busy = self.asking || self.phone.is_on();
        if news.installed && matches!(self.screen, Screen::Picker) && !busy {
            self.run(Cmd::Update(updates::Ask::Restart), event_loop);
        } else if matches!(self.screen, Screen::Picker) {
            self.redraw();
        }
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
        self.updates.stop();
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
        let win = WinState { fullscreen: gfx.window.fullscreen().is_some(), phone: self.phone.is_on() };
        let mut picture = false;
        let menu = egui::Popup::is_any_open(&gfx.egui);
        let phone = &mut self.phone;
        let out = match &mut self.screen {
            Screen::Viewer(v) => {
                v.prepare(gfx);
                let settings = &mut self.state.settings;
                let out = gfx.frame(|ui| {
                    v.ui(ui, &mut cmds, win);
                    phone.ui(ui.ctx(), settings, &mut cmds);
                });
                picture = v.slide().is_some_and(|s| v.shown_at.is_some() && v.has_picture(s));
                out
            }
            Screen::Picker => {
                let (picker, state, updates) = (&mut self.picker, &mut self.state, &self.updates.status);
                gfx.frame(|ui| {
                    picker.ui(ui, state, updates, &mut cmds, win);
                    phone.ui(ui.ctx(), &mut state.settings, &mut cmds);
                })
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
            Cmd::Resume(i) | Cmd::Restart(i) => {
                if let Some(row) = self.state.recents.get(i).cloned() {
                    self.reload_recents();
                    self.resume(self.state.find(&row.source, row.sort).cloned().unwrap_or(row), matches!(cmd, Cmd::Restart(_)));
                }
            }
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
            Cmd::Update(updates::Ask::Restart) => {
                self.restart = true;
                self.quit(event_loop);
            }
            Cmd::Update(ask) => {
                self.picker.error = None;
                self.updates.ask(ask);
                self.redraw();
            }
            Cmd::Phone(ask) => {
                self.ask_phone(ask);
                self.redraw();
            }
        }
    }

    fn ask_phone(&mut self, ask: phone::Ask) {
        match ask {
            phone::Ask::Show => self.play_on_phone(),
            phone::Ask::Network(at) => self.phone.network(at),
            phone::Ask::CopyLink => self.phone.copy_link(),
            phone::Ask::Close => self.close_phone(),
            phone::Ask::TurnOff => {
                self.close_phone();
                self.phone.turn_off();
            }
            phone::Ask::NewLink => self.phone.new_link(),
            phone::Ask::Here(there) => {
                self.reload_recents();
                let mut s = self.state.find(&there.source, there.sort).cloned().unwrap_or_else(|| (*there).clone());
                (s.last_path, s.last_index, s.last_page) = (there.last_path, there.last_index, there.last_page);
                self.resume(s, false);
                // Still open if that failed: what it paused goes on.
                self.close_phone();
            }
        }
    }

    fn close_phone(&mut self) {
        if self.phone.close()
            && let Some(v) = self.viewer()
        {
            v.set_paused(false, Instant::now());
        }
    }

    /// Show the link that plays the slideshow on screen on a phone, from the
    /// same picture.  It pauses here, and goes on if no phone takes over.
    fn play_on_phone(&mut self) {
        if self.phone.panel_open() {
            return;
        }
        let mut playing = None;
        if let Screen::Viewer(v) = &mut self.screen {
            let paused = !v.paused;
            v.set_paused(true, Instant::now());
            let save = v.checkpoint();
            let s = v.session.clone();
            playing = Some(phone::Playing { name: s.name(), source: s.source.clone(), sort: s.sort, paused });
            if let Some((base, s)) = save {
                self.save_progress(base, s);
            }
            // Also when a phone has gone on from here since.
            self.state.go_on_at(&s);
            self.saver.save(move |st| st.go_on_at(&s));
        }
        self.phone.show(self.store.as_ref(), playing);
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
        // Over a panel the keys are the panel's: Tab and Enter, in egui.
        if self.phone.panel_open() {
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
            Key::Named(NamedKey::ArrowRight | NamedKey::ArrowLeft) if shift => Some(Action::File(*key == Key::Named(NamedKey::ArrowRight))),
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
                (Some('o'), false) if !repeat => Some(Action::OpenDefault),
                (Some('p'), false) if !repeat => {
                    self.run(Cmd::Phone(phone::Ask::Show), event_loop);
                    None
                }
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
    /// (egui does that), then the phone's panel, the scrubber, then fullscreen, and then the
    /// slideshow, back to the start screen.
    fn escape(&self) -> Option<Cmd> {
        let g = self.gfx.as_ref()?;
        let viewer = match &self.screen {
            Screen::Viewer(v) => Some(v),
            Screen::Picker => None,
        };
        if egui::Popup::is_any_open(&g.egui) {
            None
        } else if self.phone.panel_open() {
            Some(Cmd::Phone(phone::Ask::Close))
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
    /// So does Esc in the phone's panel, wherever it is open.
    fn keys_are_ours(&self) -> bool {
        (matches!(self.screen, Screen::Viewer(_)) || self.phone.panel_open())
            && !self.gfx.as_ref().is_some_and(|g| g.egui.text_edit_focused())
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
        let zoomed = match &self.screen {
            Screen::Viewer(v) => Some(v.view.zoom > 1.0),
            Screen::Picker => None,
        };
        if button == MouseButton::Left {
            match left_press(&mut self.last_click, zoomed, Instant::now(), pos, hit, self.double_click) {
                Pressed::Pan => self.panning = self.cursor,
                Pressed::Back => self.run(Cmd::View(Action::Prev), event_loop),
                Pressed::Other => {}
            }
            return;
        }
        // Another button between two left presses makes them no burst.
        self.last_click = None;
        // As with the left button, a press that only brought the window to
        // the front or closed a menu does nothing more.
        if hit != Hit::Picture || zoomed.is_none() {
            return;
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

/// A left press at `pos` (points) that hit `hit`, in the slideshow
/// (`zoomed` says whether its picture is zoomed in) or on the start screen
/// (None).  Within the double-click time
/// `within` of the last press and close to it, it is the next of that
/// press's burst: a burst that began on a control (or with a tap) does
/// nothing here, however long it goes on, as what it was aimed at went
/// away under it.  Otherwise a press on the picture steps back at once (or
/// pans when zoomed in), however quick the one before.
fn left_press(last: &mut Option<Click>, zoomed: Option<bool>, at: Instant, pos: Option<egui::Pos2>, hit: Hit, within: Duration) -> Pressed {
    let first = last.take().filter(|c| c.followed_by(at, pos, within));
    if first.is_some_and(|c| c.hit == Hit::Control) {
        *last = pos.map(|pos| Click { at, pos: Some(pos), hit: Hit::Control, away: false });
        return Pressed::Other;
    }
    *last = pos.map(|pos| Click { at, pos: Some(pos), hit, away: false });
    match (zoomed, hit) {
        (Some(true), Hit::Picture) => Pressed::Pan,
        (Some(false), Hit::Picture) => Pressed::Back,
        _ => Pressed::Other,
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
/// next moves up into its place), the slide deleted (the next comes up
/// under the Delete button), the file opened in another app (once is
/// enough), the scrubber or the phone's panel shown or closed, or an update begun (its Cancel
/// button is where Update was).  A button
/// that stays where it is keeps its burst: a double-click on Pause pauses
/// and plays again.
fn takes_away(cmd: &Cmd) -> Option<bool> {
    match cmd {
        Cmd::Fullscreen => Some(true),
        Cmd::Picker
        | Cmd::Resume(_)
        | Cmd::Restart(_)
        | Cmd::Forget(_)
        | Cmd::Update(_)
        | Cmd::Phone(phone::Ask::Show | phone::Ask::Close | phone::Ask::TurnOff | phone::Ask::Here(..))
        | Cmd::View(Action::ToggleScrubber | Action::Delete | Action::OpenDefault) => Some(false),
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
/// there, for the next press to step back as usual.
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
            UserEvent::Wake => {
                self.woken.store(false, Ordering::Release);
            }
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
            let (launches, more) = b.arrivals.take();
            for (at, paths) in launches {
                self.arrived(&mut b.burst, at, paths);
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
        while let Some(news) = self.updates.news() {
            self.updated(news, event_loop);
        }
        let now = Instant::now();
        // A deadline passed: something on screen changes with time.  Drawn
        // after the pump below, which brings it up to date (an animation's
        // next frame, say).
        let due = self.deadline.is_some_and(|d| d <= now);
        // Asked for once: a hidden window may not be drawn for long, and the
        // loop must not spin until it is.
        self.egui_repaint.take_if(|t| due && *t <= now);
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
            let hide = v.chrome_alpha(now) == 0.0 && !self.phone.panel_open() && self.cursor.is_some() && self.panning.is_none();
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
            if self.bench.is_none() {
                self.updates.look_if_due(&self.state.settings, &self.state.updates);
            }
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
        // What is played here needs the display, and a phone only the computer.
        self.awake.set(if matches!(&self.screen, Screen::Viewer(v) if !v.paused) && !self.minimized {
            Need::Display
        } else if self.phone.watched() {
            Need::System
        } else {
            Need::Nothing
        });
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
        self.updates.stop();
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

/// Launches this close together are one gesture: Explorer starts one for
/// each of several selected files at once, while a user opening something
/// else takes longer.
const BURST: Duration = Duration::from_millis(500);

/// Opens that came within BURST of each other (see `handoff`): the
/// window's own launch and the launches Explorer started with it, or
/// launches handed over later.  Between them they play one slideshow, of
/// the first of their paths that plays.
struct Burst {
    /// When its latest launch came.
    last: Instant,
    /// Its paths so far, made absolute.
    paths: Vec<PathBuf>,
    /// Whether one of them plays, and so opened or was on screen already;
    /// None until the window's own are looked at.
    plays: Option<bool>,
    /// The names of those that cannot play, and of those that play but did
    /// not open, as another one had.
    cannot: Vec<String>,
    others: Vec<String>,
    /// How paths are matched: as sessions are (`path_key`), so letter case
    /// does not count on Windows.
    key: fn(&str) -> String,
}

/// What a launch's paths handed over do (see `Burst::arrive`).
struct Arrived {
    /// The slideshow to play instead of the one on screen.
    open: Option<source::Target>,
    /// What to say about those that did not open.
    note: Option<String>,
}

impl Burst {
    /// The window's own launch: `paths`, at `started`.
    fn new(started: Instant, paths: &[PathBuf]) -> Burst {
        let paths = paths.iter().map(|p| std::path::absolute(p).unwrap_or_else(|_| p.clone())).collect();
        Burst { last: started, paths, plays: None, cannot: Vec::new(), others: Vec::new(), key: crate::collection::path_key }
    }

    fn key(&self, path: &Path) -> String {
        (self.key)(&path.to_string_lossy())
    }

    /// A launch's `paths`, handed over at `at`, while `on_screen` is the
    /// folder or list on screen (None: the start screen).  After a pause, it
    /// is the user opening something again: as a launch of its own would,
    /// the first of its paths that plays opens, unless it is on screen
    /// already.  Within a burst, only the first that plays opens, so the
    /// window changes once at most: Explorer's several selected files make
    /// one slideshow.  A path again, or of the slideshow on screen, changes
    /// nothing; the note names those that cannot play, and those that play
    /// but did not open.
    fn arrive(&mut self, at: Instant, paths: Vec<PathBuf>, on_screen: Option<&Path>) -> Arrived {
        if at.saturating_duration_since(self.last) > BURST {
            *self = Burst { last: at, paths: Vec::new(), plays: Some(false), cannot: Vec::new(), others: Vec::new(), key: self.key };
        }
        self.last = self.last.max(at);
        // Looking inside lists and folders takes no longer than this in all.
        let deadline = Instant::now() + source::AVAILABLE_WAIT;
        let playable = |path: &Path| source::classify(path).ok().filter(|t| source::plays(t, deadline));
        let mut plays = self.plays.unwrap_or_else(|| self.paths.iter().any(|p| playable(p).is_some()));
        let mut screen = on_screen.map(|s| self.key(s));
        let (mut open, noted) = (None, self.cannot.len() + self.others.len());
        for path in paths {
            let key = self.key(&path);
            if self.paths.iter().any(|p| self.key(p) == key) {
                continue;
            }
            match playable(&path) {
                None => self.cannot.push(named(&path)),
                Some(t) => {
                    let source = self.key(&t.source);
                    if screen.as_ref() == Some(&source) {
                        plays = true;
                    } else if !plays {
                        plays = true;
                        screen = Some(source);
                        open = Some(t);
                    } else {
                        self.others.push(named(&path));
                    }
                }
            }
            self.paths.push(path);
        }
        self.plays = Some(plays);
        let note = (self.cannot.len() + self.others.len() > noted).then(|| self.note());
        Arrived { open, note }
    }

    /// What the window says about the paths of the burst that did not open.
    fn note(&self) -> String {
        let mut said = Vec::new();
        if !self.cannot.is_empty() {
            said.push(format!("Can't play {}", listed(&self.cannot)));
        }
        if !self.others.is_empty() {
            said.push(format!("Not opened: {} (one slideshow at a time)", listed(&self.others)));
        }
        said.join(". ")
    }
}

/// What a note calls `path`: its name, or all of it for a drive.
fn named(path: &Path) -> String {
    let name = viewer::file_name(path);
    if name.is_empty() { path.display().to_string() } else { name }
}

/// Names for a note: the first three, and how many more.
fn listed(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [one] => one.clone(),
        [first @ .., last] if names.len() <= 3 => format!("{} and {last}", first.join(", ")),
        _ => format!("{} and {} more", names[..3].join(", "), names.len() - 3),
    }
}

/// Parse a sort order name from the command line.
pub fn parse_sort(s: &str) -> Result<Sort, String> {
    Sort::parse(s).ok_or_else(|| format!("unknown order {s:?} (random, name, date, native)"))
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    use egui::pos2;
    use winit::keyboard::{Key, KeyCode, NamedKey, PhysicalKey};

    use super::{Burst, Cmd, Hit, Pressed, answered, closed_menu, lands_away, left_press, takes_away, tap_action, took_away, touch_down};
    use crate::app::viewer::Action;
    use crate::app::viewer::tests::{folder, name, scanned, shown, viewer};
    use crate::collection::Sort;

    /// The double-click time the tests are written for, whatever the
    /// system's.
    const DOUBLE_CLICK: Duration = Duration::from_millis(400);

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
    fn presses_step_back_as_the_user_meant() {
        use Hit::{Control, Picture, Window};
        use Input::{Aimed, Answer, Clicked, ClosedMenu, Do, Press, StartScreen, Tap, TapControl};
        let dir = folder();
        for (name, grey) in [("d.png", 60), ("e.png", 180)] {
            image::GrayImage::from_pixel(256, 256, image::Luma([grey])).save(dir.path().join(name)).unwrap();
        }
        // From the slide shown, what the inputs leave on screen.
        #[rustfmt::skip]
        let table: Vec<(&str, Vec<Input>, &str)> = vec![
            ("d.png", vec![Press(Picture, 0, 300.0)], "c.png"),
            // Quick presses each step back at once: a double click is no
            // fullscreen.
            ("d.png", vec![Press(Picture, 0, 300.0), Press(Picture, 120, 302.0)], "b.png"),
            ("d.png", vec![Press(Picture, 0, 300.0), Press(Picture, 120, 300.0), Press(Picture, 240, 300.0)], "a.png"),
            ("d.png", vec![Press(Picture, 0, 300.0), Press(Picture, 120, 500.0)], "b.png"),
            ("d.png", vec![Press(Picture, 0, 300.0), Press(Picture, 500, 300.0)], "b.png"),
            // Other moves go on from where the press went.
            ("d.png", vec![Press(Picture, 0, 300.0), Do(Action::Prev, 150)], "b.png"),
            ("d.png", vec![Press(Picture, 0, 300.0), Do(Action::Next, 120), Do(Action::Next, 130)], "e.png"),
            ("d.png", vec![Press(Picture, 0, 300.0), Do(Action::Skip(-100), 100)], "a.png"),
            ("d.png", vec![Press(Picture, 0, 300.0), Do(Action::Skip(100), 100)], "e.png"),
            ("d.png", vec![Press(Picture, 0, 300.0), Do(Action::TogglePause, 100), Do(Action::TogglePause, 200)], "c.png"),
            // The second press of a double click on Continue or Start over
            // lands on the slideshow they opened.
            ("d.png", vec![StartScreen(0, 300.0), Clicked(Cmd::Resume(0)), Press(Picture, 120, 301.0)], "d.png"),
            ("d.png", vec![StartScreen(0, 300.0), Clicked(Cmd::Resume(0)), Press(Picture, 120, 301.0), Press(Picture, 600, 301.0)], "c.png"),
            ("d.png", vec![StartScreen(0, 300.0), Clicked(Cmd::Restart(0)), Press(Picture, 120, 500.0)], "c.png"),
            ("d.png", vec![Press(Control, 0, 300.0), Press(Control, 120, 300.0)], "d.png"),
            // A burst that began there does nothing, however long.
            ("d.png", vec![StartScreen(0, 300.0), Clicked(Cmd::Resume(0)), Press(Picture, 150, 301.0), Press(Picture, 300, 301.0)], "d.png"),
            ("d.png", vec![StartScreen(0, 300.0), Clicked(Cmd::Resume(0)), Press(Picture, 150, 301.0), Press(Picture, 300, 301.0), Press(Picture, 450, 300.0)], "d.png"),
            ("d.png", vec![StartScreen(0, 300.0), Clicked(Cmd::Resume(0)), Press(Picture, 300, 301.0), Press(Picture, 600, 301.0), Press(Picture, 900, 301.0)], "d.png"),
            // Nor does one that began on a control which then went away by
            // itself (the video bar, as the video's slide ends).
            ("d.png", vec![Press(Control, 0, 300.0), Press(Picture, 150, 301.0), Press(Picture, 300, 301.0)], "d.png"),
            ("d.png", vec![Press(Control, 0, 300.0), Press(Picture, 150, 301.0), Press(Picture, 300, 301.0), Press(Picture, 450, 300.0)], "d.png"),
            // The top bar's fullscreen button moves the window under the
            // pointer: the rest of the burst lands elsewhere in it.
            ("d.png", vec![Press(Control, 0, 1218.0), Clicked(Cmd::Fullscreen), Press(Picture, 120, 1378.0)], "d.png"),
            ("d.png", vec![Press(Control, 0, 1218.0), Clicked(Cmd::Fullscreen), Press(Picture, 120, 1378.0), Press(Picture, 240, 1379.0)], "d.png"),
            ("d.png", vec![Press(Control, 0, 1218.0), Clicked(Cmd::Fullscreen), Press(Control, 120, 1378.0), Press(Picture, 240, 1378.0)], "d.png"),
            // So does a double click on the bar, for a triple click.
            ("d.png", vec![Press(Control, 0, 300.0), Press(Control, 120, 300.0), Clicked(Cmd::Fullscreen), Press(Picture, 240, 460.0)], "d.png"),
            ("d.png", vec![Press(Control, 0, 1218.0), Clicked(Cmd::Fullscreen), Press(Picture, 600, 1378.0)], "c.png"),
            // A press that brought the window to the front or closed a menu
            // does only that.
            ("d.png", vec![Press(Window, 0, 300.0)], "d.png"),
            ("d.png", vec![Press(Window, 0, 300.0), Press(Window, 120, 302.0)], "d.png"),
            ("d.png", vec![Press(Window, 0, 300.0), Press(Picture, 120, 302.0)], "c.png"),
            ("d.png", vec![Press(Window, 0, 300.0), ClosedMenu, Press(Picture, 120, 302.0)], "c.png"),
            ("d.png", vec![Press(Window, 0, 300.0), Press(Picture, 500, 300.0)], "c.png"),
            // Zoomed in, presses pan.
            ("d.png", vec![Do(Action::Zoom(2.0, None), 0), Press(Picture, 10, 300.0)], "d.png"),
            ("d.png", vec![Do(Action::Zoom(2.0, None), 0), Press(Picture, 10, 300.0), Press(Picture, 130, 300.0)], "d.png"),
            // A dialog closes over the window with the click that answered
            // it: the rest of a double click on its Open or Cancel goes
            // nowhere, on the slideshow opened or the start screen.
            ("d.png", vec![Answer(0), Press(Picture, 300, 640.0)], "d.png"),
            ("d.png", vec![Answer(0), Press(Picture, 200, 640.0), Press(Picture, 500, 641.0)], "d.png"),
            ("d.png", vec![Answer(0), Press(Picture, 300, 640.0), Press(Picture, 900, 640.0)], "c.png"),
            ("d.png", vec![Answer(0), Press(Picture, 450, 640.0)], "c.png"),
            ("d.png", vec![Answer(0), Aimed(250, 1000.0, false)], "d.png"),
            // The top bar's Delete stays where it is and the next slide
            // comes up under it: the rest of a double click on it goes
            // nowhere, rather than delete that one too.
            ("d.png", vec![Press(Control, 0, 900.0), Clicked(Cmd::View(Action::Delete)), Aimed(150, 900.0, false)], "d.png"),
            ("d.png", vec![Press(Control, 0, 900.0), Clicked(Cmd::View(Action::Delete)), Aimed(150, 900.0, false), Aimed(300, 900.0, false)], "d.png"),
            ("d.png", vec![Press(Control, 0, 900.0), Clicked(Cmd::View(Action::Delete)), Aimed(700, 900.0, true)], "d.png"),
            // A double click opens the file in the other app once.
            ("d.png", vec![Press(Control, 0, 860.0), Clicked(Cmd::View(Action::OpenDefault)), Aimed(150, 860.0, false)], "d.png"),
            // A recent slideshow's X takes its row off the list, and the next
            // moves up under the pointer: slow double and triple clicks
            // remove one row.
            ("d.png", vec![StartScreen(0, 1250.0), Clicked(Cmd::Forget(1)), Aimed(350, 1250.0, false)], "d.png"),
            ("d.png", vec![StartScreen(0, 1250.0), Clicked(Cmd::Forget(1)), Aimed(150, 1250.0, false), Aimed(300, 1250.0, false)], "d.png"),
            ("d.png", vec![StartScreen(0, 1250.0), Clicked(Cmd::Forget(1)), Aimed(300, 1250.0, false), Aimed(600, 1250.0, false)], "d.png"),
            ("d.png", vec![StartScreen(0, 1250.0), Clicked(Cmd::Forget(1)), Aimed(150, 1250.0, false), Aimed(600, 1250.0, true)], "d.png"),
            // A choice in a menu or list closes it: the rest of a double
            // click on one (Delete, say) goes nowhere, not to the seek bar,
            // the volume or the scrubber under it, nor to Continue under the
            // start screen's Order list.
            ("d.png", vec![Press(Control, 0, 640.0), ClosedMenu, Aimed(300, 640.0, false)], "d.png"),
            ("d.png", vec![Press(Control, 0, 1190.0), ClosedMenu, Aimed(300, 1190.0, false)], "d.png"),
            ("d.png", vec![Press(Control, 0, 400.0), ClosedMenu, Aimed(150, 400.0, false), Aimed(300, 400.0, false)], "d.png"),
            ("d.png", vec![StartScreen(0, 150.0), ClosedMenu, Aimed(250, 150.0, false)], "d.png"),
            ("d.png", vec![Press(Control, 0, 300.0), ClosedMenu, Press(Picture, 150, 301.0), Press(Picture, 600, 301.0)], "c.png"),
            // The scrubber shown or closed takes the burst too; a button that
            // stays (Pause) keeps it.
            ("d.png", vec![Press(Control, 0, 640.0), Clicked(Cmd::View(Action::ToggleScrubber)), Aimed(150, 640.0, false)], "d.png"),
            ("d.png", vec![Press(Control, 0, 1100.0), Clicked(Cmd::View(Action::TogglePause)), Aimed(150, 1100.0, true)], "d.png"),
            // Taps follow the same rule.  The second tap of a double tap on
            // Start over (69% across) or Continue (63%), on the fullscreen
            // button, on an X or on a menu's choice neither steps nor pauses.
            ("d.png", vec![TapControl(0, 889.0), Clicked(Cmd::Restart(0)), Tap(120, 889.0)], "d.png"),
            ("d.png", vec![TapControl(0, 803.0), Clicked(Cmd::Resume(0)), Tap(120, 803.0)], "d.png"),
            ("d.png", vec![TapControl(0, 803.0), Clicked(Cmd::Resume(0)), Tap(120, 803.0), Tap(240, 804.0)], "d.png"),
            ("d.png", vec![TapControl(0, 1218.0), Clicked(Cmd::Fullscreen), Tap(120, 1378.0)], "d.png"),
            ("d.png", vec![TapControl(0, 803.0), Clicked(Cmd::Resume(0)), Tap(500, 1000.0)], "e.png"),
            ("d.png", vec![TapControl(0, 1000.0), Clicked(Cmd::Forget(0)), Tap(150, 1000.0)], "d.png"),
            ("d.png", vec![TapControl(0, 640.0), ClosedMenu, Tap(150, 640.0)], "d.png"),
            ("d.png", vec![TapControl(0, 1000.0), ClosedMenu, Tap(150, 1000.0), Tap(300, 1000.0)], "d.png"),
            // Quick taps on the picture step each time; a press made of a
            // tap does nothing more.
            ("c.png", vec![Tap(0, 1000.0), Tap(150, 1001.0)], "e.png"),
            ("c.png", vec![Tap(0, 100.0), Tap(150, 101.0)], "a.png"),
            ("c.png", vec![Tap(0, 1000.0), Press(Picture, 30, 1000.0)], "d.png"),
        ];
        for (row, (from, inputs, to)) in table.into_iter().enumerate() {
            let mut v = viewer(dir.path(), Sort::Name, from);
            shown(&mut v);
            scanned(&mut v);
            let clock = v.shown_at;
            let mut last = None;
            let t = Instant::now();
            let mut end = t;
            for input in inputs {
                let at = |ms| t + Duration::from_millis(ms);
                match input {
                    Press(hit, ms, x) => {
                        v.pump(None, at(ms));
                        let pos = Some(pos2(x, 200.0));
                        if !lands_away(&mut last, at(ms), pos, DOUBLE_CLICK)
                            && left_press(&mut last, Some(v.view.zoom > 1.0), at(ms), pos, hit, DOUBLE_CLICK) == Pressed::Back
                        {
                            v.apply(Action::Prev);
                        }
                        end = at(ms);
                    }
                    Aimed(ms, x, reaches) => {
                        v.pump(None, at(ms));
                        let pos = Some(pos2(x, 200.0));
                        let nowhere = lands_away(&mut last, at(ms), pos, DOUBLE_CLICK);
                        assert_eq!(!nowhere, reaches, "row {row} at {ms} ms");
                        if !nowhere {
                            left_press(&mut last, Some(false), at(ms), pos, Control, DOUBLE_CLICK);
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
            assert_eq!((name(&v).as_str(), v.paused), (to, false), "row {row}");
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

    /// A folder to hand paths over from: a.jpg and b.jpg, x/c.png and
    /// y/d.png, a list that plays and one that names nothing there, an empty
    /// folder and a document.
    struct Handing {
        dir: tempfile::TempDir,
        start: Instant,
    }

    impl Handing {
        fn new() -> Handing {
            let dir = tempfile::tempdir().unwrap();
            for sub in ["x", "y", "empty"] {
                std::fs::create_dir(dir.path().join(sub)).unwrap();
            }
            for name in ["a.jpg", "b.jpg", "x/c.png", "y/d.png", "notes.docx"] {
                std::fs::write(dir.path().join(name), b"").unwrap();
            }
            std::fs::write(dir.path().join("photos.txt"), "b.jpg\n").unwrap();
            std::fs::write(dir.path().join("nothing.txt"), "milk\neggs\n").unwrap();
            Handing { dir, start: Instant::now() }
        }

        /// The path of `name`; "" is the folder itself.
        fn at(&self, name: &str) -> PathBuf {
            if name.is_empty() { self.dir.path().to_path_buf() } else { self.dir.path().join(name) }
        }

        /// The window's own launch, with `names`.
        fn burst(&self, names: &[&str]) -> Burst {
            Burst::new(self.start, &names.iter().map(|n| self.at(n)).collect::<Vec<_>>())
        }

        /// `names` handed over `ms` after the window started, while
        /// `on_screen` plays (None: the start screen): the folder or list
        /// that opens, and the note.
        fn arrive(&self, b: &mut Burst, ms: u64, names: &[&str], on_screen: Option<&str>) -> (Option<PathBuf>, Option<String>) {
            let paths = names.iter().map(|n| self.at(n)).collect();
            let a = b.arrive(self.start + Duration::from_millis(ms), paths, on_screen.map(|n| self.at(n)).as_deref());
            (a.open.map(|t| t.source), a.note)
        }
    }

    fn not_opened(names: &str) -> Option<String> {
        Some(format!("Not opened: {names} (one slideshow at a time)"))
    }

    /// Explorer's several selected files of one folder are all in the
    /// slideshow its first opened; so is a file opened twice.
    #[test]
    fn handed_over_paths_on_screen_change_nothing() {
        let h = Handing::new();
        let mut b = h.burst(&["a.jpg"]);
        assert_eq!(h.arrive(&mut b, 50, &["b.jpg"], Some("")), (None, None));
        assert_eq!(h.arrive(&mut b, 80, &["a.jpg", "b.jpg", "a.jpg"], Some("")), (None, None));
        // Opened again a moment later, as an impatient double click does.
        assert_eq!(h.arrive(&mut b, 1500, &["a.jpg"], Some("")), (None, None));
        assert_eq!(h.arrive(&mut b, 2500, &["b.jpg"], Some("")), (None, None));
        // A list on screen, opened again.
        let mut b = h.burst(&["photos.txt"]);
        assert_eq!(h.arrive(&mut b, 100, &["photos.txt"], Some("photos.txt")), (None, None));
        assert_eq!(h.arrive(&mut b, 1000, &["photos.txt"], Some("photos.txt")), (None, None));
    }

    /// After a pause the user is opening something else: as a launch of its
    /// own would, it plays, even when the user has moved on since.
    #[test]
    fn a_later_open_plays_as_a_launch_of_its_own() {
        let h = Handing::new();
        let mut b = h.burst(&["a.jpg"]);
        assert_eq!(h.arrive(&mut b, 1500, &["x/c.png"], Some("")), (Some(h.at("x")), None));
        // The start screen, or another slideshow, is on screen.
        assert_eq!(h.arrive(&mut b, 2200, &["a.jpg"], None), (Some(h.at("")), None));
        assert_eq!(h.arrive(&mut b, 2900, &["y/d.png"], Some("photos.txt")), (Some(h.at("y")), None));
        // Of several in one launch, the first that plays.
        let note = "Can't play gone.jpg. Not opened: b.jpg (one slideshow at a time)";
        assert_eq!(h.arrive(&mut b, 3600, &["gone.jpg", "x/c.png", "b.jpg"], Some("y")), (Some(h.at("x")), Some(note.into())));
    }

    /// Launches close together are one gesture, Explorer's several selected
    /// files: they play one slideshow, the window's own if it plays, and the
    /// window changes once at most.
    #[test]
    fn a_burst_of_launches_plays_one_slideshow() {
        let h = Handing::new();
        let mut b = h.burst(&["a.jpg"]);
        assert_eq!(h.arrive(&mut b, 100, &["x/c.png"], Some("")), (None, not_opened("c.png")));
        assert_eq!(h.arrive(&mut b, 300, &["b.jpg"], Some("")), (None, None));
        // Each within BURST of the one before, however long they go on.
        assert_eq!(h.arrive(&mut b, 700, &["y/d.png"], Some("")), (None, not_opened("c.png and d.png")));
        assert_eq!(h.arrive(&mut b, 1100, &["x/c.png"], Some("")), (None, None));
        assert_eq!(h.arrive(&mut b, 1700, &["x/c.png"], Some("")), (Some(h.at("x")), None));
        // The window's own has nothing to play (it did not open, or holds
        // nothing): the first of them that plays opens.
        for (own, on_screen) in [("gone.jpg", None), ("notes.docx", None), ("empty", Some("empty")), ("nothing.txt", Some("nothing.txt"))] {
            let mut b = h.burst(&[own]);
            assert_eq!(h.arrive(&mut b, 100, &["x/c.png"], on_screen), (Some(h.at("x")), None), "{own}");
            assert_eq!(h.arrive(&mut b, 200, &["y/d.png", "x/c.png"], Some("x")), (None, not_opened("d.png")), "{own}");
            assert_eq!(h.arrive(&mut b, 1000, &["x/c.png"], Some("x")), (None, None), "{own}");
        }
    }

    /// What cannot play is named, never told to be dropped one at a time.
    #[test]
    fn handed_over_paths_that_cannot_play_are_named() {
        let h = Handing::new();
        let mut b = h.burst(&["a.jpg"]);
        assert_eq!(h.arrive(&mut b, 1000, &["notes.docx"], Some("")), (None, Some("Can't play notes.docx".into())));
        let note = "Can't play notes.docx, gone.jpg, empty and 1 more";
        assert_eq!(h.arrive(&mut b, 1100, &["gone.jpg", "empty", "nothing.txt"], Some("")), (None, Some(note.into())));
        assert_eq!(h.arrive(&mut b, 1200, &["notes.docx"], Some("")), (None, None));
        assert_eq!(h.arrive(&mut b, 3000, &["empty"], None), (None, Some("Can't play empty".into())));
        assert_eq!(h.arrive(&mut b, 3100, &["notes.docx"], None), (None, Some("Can't play empty and notes.docx".into())));
        assert_eq!(super::named(Path::new("/")), "/");
    }

    /// Paths match as sessions do: on Windows letter case does not count,
    /// and the slideshow on screen keeps the spelling it was first played
    /// with (see `source::session_for`).
    #[test]
    fn handed_over_paths_match_as_sessions_do() {
        let h = Handing::new();
        let mut b = h.burst(&["x/c.png"]);
        b.key = |p| crate::collection::path_key(p).to_lowercase();
        assert_eq!(h.arrive(&mut b, 100, &["X/C.PNG"], Some("X")), (None, None));
        assert_eq!(h.arrive(&mut b, 1000, &["x/c.png"], Some("X")), (None, None));
        // Where case counts, they are another folder and file.
        #[cfg(not(windows))]
        {
            let mut b = h.burst(&["x/c.png"]);
            assert_eq!(h.arrive(&mut b, 100, &["X/C.PNG"], Some("x")), (None, Some("Can't play C.PNG".into())));
            assert_eq!(h.arrive(&mut b, 1000, &["x/c.png"], Some("X")), (Some(h.at("x")), None));
        }
    }
}
