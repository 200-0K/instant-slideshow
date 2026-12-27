//! The slideshow: what is shown, what is decoded next, and what the keys do.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::collection::{Missing, Navigator, Sort};
use crate::media::format::{ALL_CATEGORIES, Category, Format, filter_label};
use crate::media::loader::{self, Job, Loader, Output, Wake, Want};
use crate::media::pdf;
use crate::media::still::fit;
use crate::roots::name_of;
use crate::store::{self, Session, Settings};

use super::gfx::Gfx;
use super::ops::{self, Ops, Reply, Request};
use super::slides::{AnimPlayer, Cache, Img, Known, Slide};
use super::source::{self, Source};
use super::texture::Graveyard;
use super::video::Video;

/// Something the user asked for, by key, mouse or button.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action {
    Next,
    Prev,
    /// The next file (`true`) or the one before, past the pages that are
    /// left of a document.
    File(bool),
    First,
    Last,
    Skip(i64),
    JumpRank(usize),
    TogglePause,
    Zoom(f32, Option<egui::Pos2>),
    ZoomReset,
    Pan(egui::Vec2),
    Rotate(i32),
    Copy,
    Delete,
    Undo,
    Mute,
    /// Steps up or down the slide-time ladder (`store::step_duration`).
    Duration(i32),
    /// Seconds per slide.
    SetDuration(f64),
    Filter(u8),
    ToggleScrubber,
    /// Open the file in its default app, and pause meanwhile.
    OpenDefault,
    Reveal,
    /// Video position in seconds, for the video of item `id` only; `true`
    /// for an exact (final) seek.
    Seek(u32, f64, bool),
    /// Video volume, 0-100.
    Volume(f64),
}

#[derive(Clone, Copy, Debug, Default)]
pub struct View {
    /// 1.0 = fit the window.
    pub zoom: f32,
    pub pan: egui::Vec2,
    /// Clockwise quarter turns.
    pub turns: u8,
}

/// A file moved to the trash, for undo.
pub struct Deleted {
    /// Its item in this slideshow's collection; None once carried over
    /// from another slideshow, where the id meant something else.
    pub id: Option<u32>,
    pub path: PathBuf,
    pub name: String,
}

/// A delete the Recycle Bin refused (see `Viewer::refused`).
pub struct Refusal {
    pub id: u32,
    pub path: PathBuf,
    /// Why, to tell the user.
    pub why: &'static str,
}

/// What a slideshow rebuilt in another order or set of folders takes over
/// from the old one (see `Viewer::adopt`): the slide on screen, its clock
/// and view, the pause, the video player, and which files failed.
pub struct Carry {
    /// The slide on screen, by its old item number, and its file.
    slide: Option<(Slide, PathBuf)>,
    /// How many pages that file has, if it is known.
    pages: Option<u32>,
    /// Its picture, or why it has none.
    known: Known,
    player: Option<AnimPlayer>,
    /// The slide before, while it stays on screen until the current one
    /// has a picture (see `HOLD_FOR_VIDEO`).
    held: Option<Held>,
    video: Option<Result<Video, String>>,
    paused: bool,
    paused_elapsed: Duration,
    shown_at: Option<Instant>,
    nav_at: Instant,
    view: View,
    /// The files that failed, and when, for the count of failed files.
    failed: Vec<(PathBuf, Instant)>,
    /// The decodes that came back, which `known` holds the outcome of.
    tried: Vec<Want>,
    told_missing: Vec<Missing>,
}

/// A slide held on screen while the next opens, carried to a rebuilt
/// slideshow: its old item number, its file, and its picture (a video's
/// last frame stays with the player).
struct Held {
    slide: Slide,
    path: PathBuf,
    known: Known,
    player: Option<AnimPlayer>,
}

/// How far `Viewer::refit` looks for a slide that stays.
const REFIT_STEPS: usize = 10_000;

/// Deletes that can be undone, at most.
pub const MAX_UNDO: usize = 100;

/// A slide with no picture yet keeps the previous one on screen this long,
/// so fast decodes swap instantly instead of flashing black.
const HOLD_PREVIOUS: Duration = Duration::from_millis(150);
/// The same for a video, which takes longer to open than a picture to decode.
const HOLD_FOR_VIDEO: Duration = Duration::from_secs(1);
/// A file that cannot be shown is skipped after this long.
const FAILED_SLIDE: Duration = Duration::from_secs(2);
/// A file that failed is tried again when it comes round after this long
/// (a cloud file may have finished downloading), not straight away.
const RETRY_FAILED: Duration = Duration::from_secs(10);
/// A scan that found nothing new for this long may never finish (a stalled
/// network share): the slideshow wraps round anyway.
const SCAN_IDLE: Duration = Duration::from_secs(5);
/// Chrome stays this long after the last mouse movement, then fades.
pub const CHROME_HOLD: Duration = Duration::from_millis(1500);
pub const CHROME_FADE: Duration = Duration::from_millis(300);
const TOAST: Duration = Duration::from_millis(2500);
/// How much scan work to fold in per event-loop turn.
const DRAIN_BUDGET: Duration = Duration::from_millis(4);

pub struct Viewer {
    pub session: Session,
    /// The session as last saved: a checkpoint writes only what changed
    /// since (see `State::merge`).
    saved: Session,
    pub src: Source,
    pub nav: Navigator,
    /// The page on screen of the current file (from 0).
    page: u32,
    /// How many pages the documents seen so far have.
    pages: HashMap<u32, u32>,
    /// The saved file is not there: go on from its place instead.
    resuming: bool,
    loader: Loader,
    ops: Ops,
    /// Decode size: the screen, so going fullscreen needs no new decode.
    pub bound: (u32, u32),
    pub max_texture: u32,
    pub cache: Cache,
    pub players: HashMap<u32, AnimPlayer>,
    pub graveyard: Graveyard,
    /// The current slide and the ones prefetched around it.
    keep: Vec<Slide>,
    plan_needed: bool,
    planned_at: Instant,
    /// Decodes of the current slide that came back (or failed): asking for
    /// one again would give the same.
    tried: Vec<Want>,
    /// When the scan last found something.
    grew_at: Instant,
    /// When the current slide's picture first appeared (the slide clock).
    pub shown_at: Option<Instant>,
    pub nav_at: Instant,
    /// The slide whose picture is on screen, kept briefly while the next loads.
    pub last_drawn: Option<Slide>,
    /// Since when nothing at all has been drawn (see `blank_until`).
    pub blank_since: Option<Instant>,
    pub paused: bool,
    paused_elapsed: Duration,
    pub view: View,
    /// Centre of the area the slide is laid out in, from the last frame
    /// (zooming about the pointer needs it).
    pub stage_center: Option<egui::Pos2>,
    pub activity: Instant,
    /// Scrolling over the slide-time control not yet turned into steps.
    pub duration_wheel: f32,
    pub scrubber: bool,
    /// Rank under the scrubber while it is dragged.
    pub scrub: Option<usize>,
    /// Deleted files that Ctrl+Z restores, oldest first.  The app keeps them
    /// from one slideshow to the next.
    pub undo: Vec<Deleted>,
    /// Deletes the Recycle Bin refused, oldest first.  The app asks whether
    /// to delete the first for good; it stays here until `settle`d.
    pub refused: Vec<Refusal>,
    pub toast: Option<(String, Instant)>,
    pub dirty: bool,
    pub session_dirty: bool,
    /// Files that could not be decoded, and when they last failed.
    pub failed_files: HashMap<u32, Instant>,
    /// The video player, made on the first video slide (or why it can't be).
    pub video: Option<Result<Video, String>>,
    volume: f64,
    muted: bool,
    /// Volume or mute changed: the app saves them.
    pub audio_changed: bool,
    /// Video position under the seek bar's handle while it is held: the
    /// slide and its video wait (see `slide_due`).
    pub seek_drag: Option<f64>,
    wake: Wake,
    /// The scan sent more than one turn's budget: come back at once for the
    /// rest (no new message may come to wake the loop).
    pub backlog: bool,
    /// The filter was said to show nothing (see `filter_empty`).
    told_empty: bool,
    /// The folders said not to be there (see `tell_missing`).
    told_missing: Vec<Missing>,
}

impl Viewer {
    /// Play `session`, showing `start` (its file, known to be there) at
    /// once.
    pub fn new(mut session: Session, start: Option<source::StartFile>, settings: &Settings, wake: Wake, bound: (u32, u32)) -> Viewer {
        let src = source::open(&session, start, settings, wake.clone());
        let resuming = src.start.is_none() && session.last_path.is_some();
        let mask = session.mask();
        session.filter = mask;
        let now = Instant::now();
        Viewer {
            nav: Navigator::new(mask),
            page: 0,
            pages: HashMap::new(),
            resuming,
            loader: Loader::new(Loader::default_workers(), settings.animation_budget_mb as usize * (1 << 20), wake.clone()),
            ops: Ops::new(wake.clone()),
            bound,
            max_texture: 8192,
            cache: Cache::new(settings.cache_mb.max(64) as usize * (1 << 20)),
            players: HashMap::new(),
            graveyard: Graveyard::default(),
            keep: Vec::new(),
            plan_needed: true,
            planned_at: now,
            tried: Vec::new(),
            grew_at: now,
            shown_at: None,
            nav_at: now,
            last_drawn: None,
            blank_since: None,
            paused: false,
            paused_elapsed: Duration::ZERO,
            view: View { zoom: 1.0, ..View::default() },
            stage_center: None,
            activity: now,
            duration_wheel: 0.0,
            scrubber: false,
            scrub: None,
            undo: Vec::new(),
            refused: Vec::new(),
            toast: None,
            dirty: true,
            session_dirty: false,
            failed_files: HashMap::new(),
            video: None,
            volume: settings.volume,
            muted: settings.muted,
            audio_changed: false,
            seek_drag: None,
            wake: wake.clone(),
            backlog: false,
            told_empty: false,
            told_missing: Vec::new(),
            saved: session.clone(),
            session,
            src,
        }
    }

    pub fn current(&self) -> Option<u32> {
        self.nav.current
    }

    /// The current file, and its page on screen.
    pub fn slide(&self) -> Option<Slide> {
        self.nav.current.map(|id| Slide { id, page: self.page })
    }

    /// The page on screen of a document, counted from 1, and how many it
    /// has.
    pub fn page(&self) -> Option<(u32, u32)> {
        self.nav.current.and_then(|id| self.pages.get(&id)).filter(|&&n| n > 1).map(|&n| (self.page + 1, n))
    }

    /// The last page of a file.  One past them all stands for that of a
    /// document not seen yet, until `on_decoded` learns it.
    fn last_page(&self, id: u32) -> u32 {
        match self.pages.get(&id) {
            Some(n) => n - 1,
            None if self.src.coll.format(id) == Format::Pdf => u32::MAX,
            None => 0,
        }
    }

    /// The session with `change` made to what it plays: from the slide on
    /// screen, or if that leaves, from the next one that stays.
    pub fn refit(&self, change: impl FnOnce(&mut Session)) -> Session {
        let mut s = self.session.clone();
        change(&mut s);
        let Some(current) = self.nav.current else {
            // Still looking for the saved file: it, or what follows it, is
            // what the new slideshow looks for.
            s.last_path.clone_from(&self.session.last_path);
            return s;
        };
        let coll = &self.src.coll;
        // Whether a folder stays, by its number.
        let mut folders = HashMap::new();
        let mut stays = |id: &u32| *folders.entry(coll.dir_id(*id)).or_insert_with(|| s.holds(&coll.path(*id)));
        let next = if stays(&current) {
            Some(current)
        } else {
            coll.following(current, self.nav.mask, self.nav.hint).take(REFIT_STEPS).find(stays)
        };
        s.last_page = if next == Some(current) { self.page } else { 0 };
        // A whole library leaves: the new slideshow finds what follows.
        s.last_path = Some(coll.path(next.unwrap_or(current)));
        s
    }

    /// Hand the slide on screen over to the same slideshow rebuilt (see
    /// `adopt`); this one is about to be left.
    pub fn carry(&mut self) -> Carry {
        let slide = self.slide();
        let known = slide.map(|s| self.cache.take(s)).unwrap_or_default();
        let player = slide.and_then(|s| self.players.remove(&s.id));
        let held = self.last_drawn.filter(|_| slide.is_some_and(|s| !self.has_picture(s))).map(|h| Held {
            slide: h,
            path: self.src.coll.path(h.id),
            known: self.cache.take(h),
            player: self.players.remove(&h.id),
        });
        Carry {
            slide: slide.map(|s| (s, self.src.coll.path(s.id))),
            pages: slide.and_then(|s| self.pages.get(&s.id).copied()),
            known,
            player,
            held,
            video: self.video.take(),
            paused: self.paused,
            paused_elapsed: self.paused_elapsed,
            shown_at: self.shown_at,
            nav_at: self.nav_at,
            view: self.view,
            failed: self.failed_files.drain().map(|(id, at)| (self.src.coll.path(id), at)).collect(),
            tried: std::mem::take(&mut self.tried),
            told_missing: std::mem::take(&mut self.told_missing),
        }
    }

    /// Take over from the slideshow this one replaces (in another order,
    /// of other folders, with or without subfolders).  If it starts on the same file, that
    /// file stays on screen as it was: no blank frame, a video plays on from
    /// where it was, and its slide time goes on; while it opens, the slide
    /// before stays up as it would have.  It stays paused if it was.
    pub fn adopt(&mut self, c: Carry) {
        self.paused = c.paused;
        self.told_missing = c.told_missing;
        self.try_start();
        let start = self.nav.current.map(|id| (id, self.src.coll.path(id)));
        let same = match (&start, &c.slide) {
            (Some((id, path)), Some((old, was))) if path == was => Some((*id, *old)),
            _ => None,
        };
        // A file's number in this slideshow, which joins it when the scan
        // finds it there (if it does), with its time.  Until then it is
        // no slide of this one, so its place in the order does not matter.
        let renumber = |coll: &mut crate::collection::Collection, path: &Path| match &start {
            Some((id, p)) if p == path => Some(*id),
            _ => coll.preregister(path, 0),
        };
        // The slide held on screen, unless the slideshow starts elsewhere.
        let (held, gone) = match c.held {
            Some(h) if same.is_some() => match renumber(&mut self.src.coll, &h.path) {
                Some(id) => (Some((id, h)), None),
                None => (None, Some(h)),
            },
            h => (None, h),
        };
        // Files that failed still count, under this slideshow's numbers:
        // each one joins it when the scan finds it (see `counter`).
        for (path, at) in c.failed {
            let id = match &held {
                Some((id, h)) if h.path == path => Some(*id),
                _ => renumber(&mut self.src.coll, &path),
            };
            if let Some(id) = id {
                self.failed_files.insert(id, at);
            }
        }
        self.video = c.video;
        if let Some(Ok(v)) = &mut self.video {
            let item = same.filter(|&(_, old)| v.item == Some(old.id)).map(|(id, _)| id);
            v.adopt(item, held.as_ref().map(|(id, h)| (h.slide.id, *id)));
        }
        if let Some(h) = gone {
            h.known.bury(&mut self.graveyard);
            if let Some(p) = h.player {
                p.bury(&mut self.graveyard);
            }
        }
        let Some((id, old)) = same else {
            // It starts elsewhere: what was on screen goes.
            c.known.bury(&mut self.graveyard);
            if let Some(p) = c.player {
                p.bury(&mut self.graveyard);
            }
            return;
        };
        self.page = old.page;
        if let Some(n) = c.pages {
            self.pages.insert(id, n);
        }
        let slide = Slide { id, page: old.page };
        self.cache.put(slide, c.known, &[slide], &mut self.graveyard);
        if let Some(p) = c.player {
            self.players.insert(id, p);
        }
        if let Some((h, held)) = held {
            if let Some(p) = held.player {
                self.players.insert(h, p);
            }
            let h = Slide { id: h, page: held.slide.page };
            self.cache.put(h, held.known, &[slide, h], &mut self.graveyard);
            self.last_drawn = Some(h);
        }
        self.shown_at = c.shown_at;
        self.nav_at = c.nav_at;
        self.paused_elapsed = c.paused_elapsed;
        self.view = c.view;
        self.tried = c.tried;
    }

    /// How long the current slide has shown, while paused.
    pub fn paused_elapsed(&self) -> Duration {
        self.paused_elapsed
    }

    pub fn duration(&self) -> Duration {
        Duration::from_secs_f64(self.session.duration)
    }

    pub fn set_bound(&mut self, bound: (u32, u32)) {
        if bound != self.bound && bound.0 > 0 && bound.1 > 0 {
            self.bound = bound;
            self.plan_needed = true;
        }
    }

    pub fn toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now()));
        self.dirty = true;
    }

    // --- The event-loop turn ------------------------------------------

    /// Fold in whatever arrived (scan results, decodes, file operations),
    /// advance animations and the slideshow.  `gfx` is `None` until the
    /// window exists.
    pub fn pump(&mut self, mut gfx: Option<&mut Gfx>, now: Instant) {
        let before = (self.src.coll.len(), self.src.coll.done);
        // The slide on screen, while the filter shows it.
        let inside = self.nav.current.filter(|&id| self.src.coll.matches(id, self.nav.mask));
        {
            let coll = &mut self.src.coll;
            self.backlog = self.src.inbox.drain(DRAIN_BUDGET, |m| coll.apply(m));
        }
        // A filter needs GIF, WebP and PNG files filed by what they are.
        let refiled = self.src.coll.check_categories(self.nav.mask, &self.wake);
        let grew = (self.src.coll.len(), self.src.coll.done) != before || refiled;
        if grew {
            self.dirty = true; // the position counter
            self.grew_at = now;
        }
        // While the scan may still find what follows the last slide, the
        // slideshow waits for it rather than starting over.
        self.nav.wrap = self.src.coll.done || now.duration_since(self.grew_at) > SCAN_IDLE;
        self.try_start();
        self.tell_missing();
        // Prefetch neighbours change as the scan inserts items; re-plan at a
        // gentle pace while it runs.
        if grew && now.duration_since(self.planned_at) > Duration::from_millis(250) {
            self.plan_needed = true;
        }

        for done in self.loader.poll().collect::<Vec<_>>() {
            self.on_decoded(done, gfx.as_deref_mut());
        }
        // A GIF, WebP or PNG on screen that turned out, read or decoded, not
        // to be what the filter shows gives way to one that is.
        if let Some(id) = inside
            && self.nav.current == Some(id)
            && !self.src.coll.matches(id, self.nav.mask)
            && self.nav.onward(&self.src.coll).is_some()
        {
            self.went_to(now);
        }
        // A filter that shows nothing says so once the scan is done, as
        // choosing it does: also when a slideshow is continued with it.
        let empty = self.filter_empty();
        if empty && !self.told_empty {
            self.toast(none_found(self.nav.mask, true));
        }
        self.told_empty = empty;
        for reply in self.ops.poll().collect::<Vec<_>>() {
            self.on_reply(reply);
        }

        self.pump_video(gfx.as_deref_mut());

        let cur = self.nav.current;
        for (&id, p) in &mut self.players {
            let active = Some(id) == cur;
            if p.receive(gfx.as_deref_mut(), active, &mut self.graveyard) && active {
                self.dirty = true;
            }
            if p.error.is_some() {
                self.dirty |= note_failure(&mut self.failed_files, id);
            }
            if active && !self.paused && p.tick(now, &mut self.graveyard) {
                self.dirty = true;
            }
        }

        if let Some(slide) = self.slide()
            && self.shown_at.is_none()
            && self.has_picture(slide)
        {
            self.shown_at = Some(now - self.paused_elapsed.min(self.duration()));
            self.paused_elapsed = Duration::ZERO;
            // The slide held until now may let go of its frames (see `plan`).
            self.plan_needed = true;
            self.dirty = true;
        }

        if let Some(due) = self.slide_due()
            && now >= due
        {
            self.step(true, now);
        }
        self.replay_video(now);
        if self.plan_needed {
            self.plan(now);
        }
        if let Some(gfx) = gfx {
            self.cache.upload_all(gfx);
        }
        if self.toast.as_ref().is_some_and(|(_, at)| now.duration_since(*at) > TOAST) {
            self.toast = None;
            self.dirty = true;
        }
    }

    /// The next moment something will change on its own.
    pub fn deadline(&self, now: Instant) -> Option<Instant> {
        let mut d: Option<Instant> = None;
        let mut at = |t: Instant| d = Some(d.map_or(t, |x| x.min(t)));
        if let Some(t) = self.slide_due() {
            at(t);
        }
        if let Some(p) = self.nav.current.and_then(|id| self.players.get(&id))
            && !self.paused
            && let Some(t) = p.next_frame_at(now)
        {
            at(t);
        }
        if self.slide().is_some_and(|s| !self.has_picture(s)) {
            for t in [self.nav_at + self.hold(), self.blank_until()] {
                if now < t {
                    at(t);
                }
            }
        }
        if let Some(t) = self.current_video().and_then(Video::deadline) {
            at(t);
        }
        let quiet = now.duration_since(self.activity);
        if quiet < CHROME_HOLD {
            at(self.activity + CHROME_HOLD);
        } else if quiet < CHROME_HOLD + CHROME_FADE {
            at(now + Duration::from_millis(16));
        }
        if let Some((_, t)) = &self.toast {
            at(*t + TOAST);
        }
        // The slide's progress line moves; a few updates a second is plenty.
        if self.shown_at.is_some() && !self.paused && self.chrome_alpha(now) > 0.0 {
            at(now + Duration::from_millis(250));
        }
        d
    }

    pub fn chrome_alpha(&self, now: Instant) -> f32 {
        if self.nav.current.is_none() || self.scrubber {
            return 1.0;
        }
        let quiet = now.duration_since(self.activity);
        if quiet <= CHROME_HOLD { 1.0 } else { 1.0 - ((quiet - CHROME_HOLD).as_secs_f32() / CHROME_FADE.as_secs_f32()).min(1.0) }
    }

    /// Say which folders the slideshow plays without, as they turn out not
    /// to be there.
    fn tell_missing(&mut self) {
        let missing = &self.src.coll.stats.missing;
        if missing.iter().all(|m| self.told_missing.contains(m)) {
            return;
        }
        self.told_missing.clone_from(missing);
        // Without any, that is what is on screen instead of a slide.
        if missing.len() < self.session.source.len()
            && let Some(note) = self.src.coll.stats.playing_without()
        {
            self.toast(note);
        }
    }

    fn try_start(&mut self) {
        if self.nav.current.is_some() {
            return;
        }
        let coll = &self.src.coll;
        let mask = self.nav.mask;
        let mut back = false;
        let id = if let Some(id) = self.src.start.take() {
            self.nav.jump(id);
            self.nav.hint = self.session.last_index;
            self.went_to(Instant::now());
            self.page = self.session.last_page;
            return;
        } else if self.resuming {
            let saved = self.session.last_path.as_deref().unwrap_or(Path::new(""));
            // By its position only where its path says nothing: a folder
            // that is not there takes its files' numbers with it, but leaves
            // the others in their order.
            let id = if let Some(place) = coll.place(saved) {
                coll.from(place, mask)
            } else {
                let at = self.session.last_index.unwrap_or(0);
                coll.at_rank(if coll.done { at.min(coll.count(mask).saturating_sub(1)) } else { at }, mask)
            };
            // It is there after all: its drive took its time.
            back = id.is_some_and(|id| coll.path(id) == saved);
            let settled_order = matches!(coll.sort(), Sort::Name | Sort::Native);
            if !(back || coll.done || settled_order && id.is_some_and(|id| coll.is_settled(id))) {
                return;
            }
            self.resuming = false;
            id
        } else {
            coll.start_item(mask).or_else(|| if coll.done { coll.at_rank(0, mask) } else { None })
        };
        if let Some(id) = id {
            self.nav.jump(id);
            self.went_to(Instant::now());
            if back {
                self.page = self.session.last_page;
            }
        }
    }

    /// Turn to another page of the file on screen, turned (`R`) as this one.
    fn turn_to(&mut self, page: u32, now: Instant) {
        let turns = self.view.turns;
        self.went_to(now);
        self.page = page;
        self.view.turns = turns;
    }

    /// Bookkeeping after the current file changed: its first page shows.
    fn went_to(&mut self, now: Instant) {
        self.page = 0;
        self.shown_at = None;
        self.seek_drag = None;
        self.nav_at = now;
        self.view = View { zoom: 1.0, ..View::default() };
        self.plan_needed = true;
        self.dirty = true;
        self.session_dirty = true;
        self.paused_elapsed = Duration::ZERO;
        self.tried.clear();
        let Some(id) = self.nav.current else { return };
        // A file that failed may be readable now (a cloud file finished
        // downloading): try it again when it comes round.
        if self.failed_files.get(&id).is_some_and(|t| now.duration_since(*t) > RETRY_FAILED) {
            self.cache.failed.retain(|s, _| s.id != id);
        }
        // An animation plays from its start each time it is shown.
        if self.players.get_mut(&id).is_some_and(|p| !p.rewind())
            && let Some(p) = self.players.remove(&id)
        {
            p.bury(&mut self.graveyard);
        }
    }

    pub fn has_picture(&self, slide: Slide) -> bool {
        let id = slide.id;
        if self.src.coll.format(id).is_video() {
            return match &self.video {
                Some(Ok(v)) => v.item == Some(id) && v.has_picture(),
                Some(Err(_)) => true,
                None => false,
            };
        }
        self.cache.contains(slide)
            || self.cache.failed.contains_key(&slide)
            || self.players.get(&id).is_some_and(|p| p.frame().is_some() || p.error.is_some())
    }

    /// How long the previous slide may stay up while the current one has no
    /// picture yet.
    pub fn hold(&self) -> Duration {
        if self.nav.current.is_some_and(|id| self.src.coll.format(id).is_video()) { HOLD_FOR_VIDEO } else { HOLD_PREVIOUS }
    }

    /// Until when the screen may stay blank while the current slide has no
    /// picture: counted from the first blank frame, not the latest step, so
    /// a held arrow key cannot keep it blank without a word.
    pub fn blank_until(&self) -> Instant {
        self.blank_since.map_or(self.nav_at, |b| b.min(self.nav_at)) + self.hold()
    }

    /// The current slide's video, if it is one and it is playing.
    pub fn current_video(&self) -> Option<&Video> {
        let id = self.nav.current?;
        match &self.video {
            Some(Ok(v)) if v.item == Some(id) => Some(v),
            _ => None,
        }
    }

    fn current_video_mut(&mut self) -> Option<&mut Video> {
        let id = self.nav.current?;
        match &mut self.video {
            Some(Ok(v)) if v.item == Some(id) => Some(v),
            _ => None,
        }
    }

    /// Why the current slide's video cannot play, if it is a video and
    /// cannot.  No player (no libmpv) fails video slides only.
    pub fn video_error(&self) -> Option<&str> {
        let id = self.nav.current.filter(|&id| self.src.coll.format(id).is_video())?;
        match &self.video {
            Some(Err(e)) => Some(e),
            Some(Ok(v)) if v.item == Some(id) => v.error.as_deref(),
            _ => None,
        }
    }

    /// Start and stop the video player to match the current slide.
    fn pump_video(&mut self, gfx: Option<&mut Gfx>) {
        let cur = self.nav.current.filter(|&id| self.src.coll.format(id).is_video());
        if cur.is_some()
            && self.video.is_none()
            && let Some(g) = &gfx
        {
            self.video = Some(Video::new(self.volume, self.muted, g.software, self.wake.clone()));
            if let Some(Err(e)) = &self.video {
                log::warn!("{e}");
            }
        }
        let Some(Ok(video)) = &mut self.video else { return };
        match cur {
            Some(id) if video.item != Some(id) => {
                video.load(id, &self.src.coll.path(id));
                video.set_pause(self.paused);
            }
            None if video.item.is_some() => video.stop(),
            _ => {}
        }
        if video.pump(gfx, self.bound) {
            self.dirty = true;
        }
        // A file mpv cannot play failed, as a picture that cannot be decoded
        // does (the counter in the top bar).  No player at all is no fault
        // of the files.
        if let Some(id) = video.item {
            if video.file_failed() {
                self.dirty |= note_failure(&mut self.failed_files, id);
            } else if video.has_picture() {
                self.dirty |= self.failed_files.remove(&id).is_some();
            }
        }
    }

    /// A video shorter than the slide plays again until the slide's time is
    /// up (as animations loop); a longer one plays to its end.  This looks at
    /// where the video is, not at it just ending, so a video that ended while
    /// the slideshow was paused plays again when it resumes.  Not while the
    /// seek bar's handle is held: the user is choosing where it plays from.
    fn replay_video(&mut self, now: Instant) {
        if !self.paused
            && self.seek_drag.is_none()
            && let Some(at) = self.shown_at
            && now < at + self.duration()
            && let Some(v) = self.current_video_mut()
            && v.eof
        {
            v.restart();
        }
    }

    /// When the slide timer moves on.  Not while the scrubber or the seek
    /// bar's handle is held.
    fn slide_due(&self) -> Option<Instant> {
        if self.paused || self.scrub.is_some() || self.seek_drag.is_some() {
            return None;
        }
        let slide = self.slide()?;
        let id = slide.id;
        let at = self.shown_at?;
        if self.cache.failed.contains_key(&slide)
            || self.players.get(&id).is_some_and(|p| p.error.is_some())
            || self.video_error().is_some()
        {
            return Some(at + FAILED_SLIDE.min(self.duration()));
        }
        // Videos are always seen to their end.
        if let Some(v) = self.current_video()
            && v.plays == 0
        {
            return None;
        }
        // Animations play through at least once, however long they are.
        if let Some(p) = self.players.get(&id)
            && p.loops == 0
        {
            return None;
        }
        Some(at + self.duration())
    }

    /// The slide after `slide`, or the one before: its file's next page, or
    /// `file`, which is the next file.  Going back, a document shows its
    /// last page.
    fn beside(&self, slide: Slide, forward: bool, file: Option<u32>) -> Option<Slide> {
        let Some(last) = self.pages.get(&slide.id).map(|n| n - 1) else {
            return file.map(|id| Slide { id, page: if forward { 0 } else { self.last_page(id) } });
        };
        match (forward, file) {
            (true, _) if slide.page < last => Some(Slide { page: slide.page + 1, ..slide }),
            (false, _) if slide.page > 0 => Some(Slide { page: slide.page - 1, ..slide }),
            (true, Some(id)) => Some(id.into()),
            (false, Some(id)) => Some(Slide { id, page: self.last_page(id) }),
            // A document on its own starts over.
            (_, None) if self.nav.wrap && last > 0 => Some(Slide { page: if forward { 0 } else { last }, ..slide }),
            (_, None) => None,
        }
    }

    /// Next/previous slide; returns whether it moved.
    fn step(&mut self, forward: bool, now: Instant) -> bool {
        let coll = &self.src.coll;
        let file = if forward { self.nav.peek_next(coll) } else { self.nav.peek_prev(coll) };
        match self.slide().and_then(|s| self.beside(s, forward, file).filter(|to| to.id == s.id)) {
            Some(to) => {
                self.turn_to(to.page, now);
                true
            }
            None => {
                let moved = self.step_file(forward, now);
                if let Some(id) = self.nav.current.filter(|_| moved && !forward) {
                    self.page = self.last_page(id);
                }
                moved
            }
        }
    }

    /// Next/previous file, at its first page; returns whether it moved.
    fn step_file(&mut self, forward: bool, now: Instant) -> bool {
        let moved = if forward { self.nav.next(&self.src.coll) } else { self.nav.prev(&self.src.coll) };
        if moved.is_some() {
            self.went_to(now);
        } else if self.shown_at.is_some() {
            // Nothing else to show (yet): show this one for another round
            // (`replay_video` starts a finished video again).
            self.shown_at = Some(now);
        }
        moved.is_some()
    }

    /// Go to the slide at `rank`.  The slide on screen stays as it is.
    fn jump_rank(&mut self, rank: usize) {
        let mask = self.nav.mask;
        let n = self.src.coll.count(mask);
        if n == 0 {
            return;
        }
        if let Some(id) = self.src.coll.at_rank(rank.min(n - 1), mask)
            && self.nav.current != Some(id)
        {
            self.nav.jump(id);
            self.went_to(Instant::now());
        }
    }

    /// 0-based position of the current slide among the filtered ones; none
    /// for a slide the filter does not show.  A slideshow's saved place has
    /// its saved number until the scan reaches it.
    pub fn position(&self) -> Option<usize> {
        let id = self.nav.current.filter(|&id| self.src.coll.matches(id, self.nav.mask))?;
        self.src.coll.rank(id, self.nav.mask).or(self.nav.hint)
    }

    /// Whether the slide on screen stays only because the filter shows
    /// nothing else: the scan is done and found nothing it shows.
    fn filter_empty(&self) -> bool {
        let coll = &self.src.coll;
        coll.done && coll.count(self.nav.mask) == 0 && self.nav.current.is_some_and(|id| !coll.matches(id, self.nav.mask))
    }

    // --- Decoding -------------------------------------------------------

    /// Ask the loader for the current slide and its neighbours.
    fn plan(&mut self, now: Instant) {
        self.plan_needed = false;
        self.planned_at = now;
        let coll = &self.src.coll;
        let Some(slide) = self.slide() else {
            self.loader.request([]);
            return;
        };
        let cur = slide.id;
        let file = self.nav.peek_next(coll);
        let next = self.beside(slide, true, file);
        let after = next.and_then(|n| {
            // Past the last page of this file comes the one after it.
            let file = if n.id == cur { file } else { coll.neighbour(n.id, self.nav.mask, true, None, self.nav.wrap) };
            self.beside(n, true, file.filter(|&f| f != n.id))
        });
        let prev = self.beside(slide, false, self.nav.peek_prev(coll));
        let mut keep = vec![slide];
        for s in [next, after, prev].into_iter().flatten() {
            if !keep.contains(&s) {
                keep.push(s);
            }
        }

        let mut jobs = Vec::new();
        let job = |s: Slide, want: Want| Job { id: s.id, page: s.page, path: coll.path(s.id), format: coll.format(s.id), want };
        let fmt = coll.format(cur);
        if !fmt.is_video() && !self.players.contains_key(&cur) && !self.cache.failed.contains_key(&slide) {
            if matches!(fmt, Format::Jpeg | Format::Heic)
                && !self.cache.contains(slide)
                && !self.cache.thumbs.contains_key(&cur)
                && !self.cache.no_thumb.contains(&cur)
            {
                jobs.push(job(slide, Want::Thumb));
            }
            if let Some(want) = self.wanted(slide) {
                jobs.push(job(slide, want));
            }
        }
        for &s in &keep[1..] {
            let f = coll.format(s.id);
            if !f.is_video() && !self.cache.contains(s) && !self.players.contains_key(&s.id) && !self.cache.failed.contains_key(&s) {
                jobs.push(job(s, Want::Fit(self.bound.0, self.bound.1)));
            }
        }
        self.loader.request(jobs);
        if !keep.iter().any(|s| coll.format(s.id) == Format::Pdf) {
            pdf::let_go();
        }

        // The slide held on screen while this one opens keeps its picture
        // or frames until this one has a picture (from wherever it was, see
        // `adopt`): stepping fast must not evict it and leave the screen
        // black.
        keep.extend(self.last_drawn.filter(|_| !self.has_picture(slide)));
        let stale: Vec<u32> = self.players.keys().copied().filter(|&id| !keep.contains(&id.into())).collect();
        for id in stale {
            if let Some(p) = self.players.remove(&id) {
                p.bury(&mut self.graveyard);
            }
        }
        self.keep = keep;
    }

    /// What decode the current slide still needs at the current zoom and
    /// turn, if what is cached is not sharp enough and asking would give
    /// more.  Never more than a texture holds.
    fn wanted(&self, slide: Slide) -> Option<Want> {
        let zoom = self.view.zoom.max(1.0);
        let max = self.max_texture;
        let bound = turned(self.bound, self.view.turns);
        // Vector art and pages are drawn at the size shown; pixels are never
        // upscaled.
        let vector = matches!(self.src.coll.format(slide.id), Format::Svg | Format::Pdf);
        let scale = if vector { vector_scale(zoom, bound) } else { zoom };
        let target = (((bound.0 as f32 * scale) as u32).min(max), ((bound.1 as f32 * scale) as u32).min(max));
        if let Some(e) = self.cache.peek(slide) {
            let need = fit(e.full_size, target, vector);
            let have = e.img.size();
            if have.0 + 2 >= need.0 && have.1 + 2 >= need.1 {
                return None;
            }
        }
        // Zoomed pixels are decoded as large as a texture allows, once,
        // rather than again at every zoom step.
        let want = if zoom > 1.01 && !vector { Want::Fit(max, max) } else { Want::Fit(target.0, target.1) };
        (!self.tried.contains(&want)).then_some(want)
    }

    /// Learn from a decode of `asked` how many pages its file has, and which
    /// one it is of: the last one when it asked for one past that (see
    /// `last_page`, or the document has fewer than when last open).
    fn settle_page(&mut self, asked: Slide, output: &Output) -> Slide {
        if let Output::Still(s) = output
            && self.src.coll.format(asked.id) == Format::Pdf
            && self.pages.insert(asked.id, s.pages) != Some(s.pages)
        {
            // What comes next may be another page, not another file.
            self.plan_needed = true;
        }
        // One that did not open has only the page that says so.
        let last = self.pages.get(&asked.id).map_or(0, |n| n - 1);
        let slide = Slide { page: asked.page.min(last), ..asked };
        if slide != asked {
            if self.slide() == Some(asked) {
                self.page = slide.page;
            }
            for k in self.keep.iter_mut().filter(|k| **k == asked) {
                *k = slide;
            }
        }
        slide
    }

    fn on_decoded(&mut self, done: loader::Done, gfx: Option<&mut Gfx>) {
        let id = done.id;
        let asked = Slide { id, page: done.page };
        let current = self.slide() == Some(asked);
        let slide = self.settle_page(asked, &done.output);
        log::debug!("decoded {id} {:?} in {:.1} ms", done.want, done.elapsed.as_secs_f64() * 1e3);
        if current && done.want != Want::Thumb {
            self.tried.push(done.want);
            // The zoom may have moved on meanwhile, and the loader decodes
            // one size of a file at a time.
            self.plan_needed = true;
        }
        match done.output {
            Output::Still(s) => {
                self.failed_files.remove(&id);
                // A decode settles whether a GIF, WebP or PNG animates.
                self.dirty |= self.src.coll.set_category(id, Category::Image);
                // A smaller one than is cached came too late to be of use, as
                // did one of a slide passed meanwhile: kept, it would push
                // out the pictures around the current slide.
                if (!current && !self.keep.contains(&slide))
                    || self.cache.peek(slide).is_some_and(|e| covers(e.img.size(), (s.pixels.width, s.pixels.height)))
                {
                    return;
                }
                let mut img = Img::Cpu(s.pixels);
                if let Some(gfx) = gfx {
                    img.upload(gfx, true);
                }
                self.cache.insert(slide, img, s.full_size, &self.keep, &mut self.graveyard);
                if current {
                    self.dirty = true;
                }
            }
            Output::Thumb(px) => {
                let mut img = Img::Cpu(px);
                if let Some(gfx) = gfx {
                    img.upload(gfx, false);
                }
                self.cache.insert_thumb(id, img, &self.keep, &mut self.graveyard);
                if current {
                    self.dirty = true;
                }
            }
            Output::NoThumb => {
                self.cache.no_thumb.insert(id);
            }
            Output::Anim(stream) => {
                self.failed_files.remove(&id);
                self.dirty |= self.src.coll.set_category(id, Category::Animation);
                if self.keep.contains(&slide) && !self.players.contains_key(&id) {
                    self.players.insert(id, AnimPlayer::new(stream));
                }
            }
            // A sharper decode (zooming in) that failed leaves the picture
            // shown as it is: the file itself is fine.
            Output::Failed(e) if done.want != Want::Thumb && self.cache.contains(slide) => {
                log::info!("{}: no sharper picture: {e}", self.src.coll.path(id).display());
            }
            Output::Failed(e) => {
                log::info!("{}: {e}", self.src.coll.path(id).display());
                if done.want != Want::Thumb {
                    self.failed_files.insert(id, Instant::now());
                    self.cache.failed.insert(slide, e);
                    if current {
                        self.dirty = true;
                    }
                }
            }
        }
    }

    fn on_reply(&mut self, reply: Reply) {
        match reply {
            Reply::Deleted { path } => {
                let hint = if ops::CAN_RESTORE { " — Ctrl+Z to undo" } else { "" };
                self.toast(format!("Moved {} to the trash{hint}", name_of(&path)));
            }
            Reply::Refused { id, path, why } => {
                // Not in the trash, so not for undo.
                self.undo.retain(|d| d.path != path);
                self.refused.push(Refusal { id, path, why });
            }
            Reply::DeleteFailed { id, path, error } => {
                self.src.coll.restore(id);
                self.undo.retain(|d| d.id != Some(id));
                self.toast(format!("Could not delete {}: {error}", name_of(&path)));
                self.plan_needed = true;
            }
            Reply::Gone { id, path } => {
                // Out of the slideshow already, and in no trash to undo.
                self.undo.retain(|d| d.id != Some(id));
                self.toast(format!("{} was already gone", name_of(&path)));
            }
            Reply::Restored { id, path } => {
                // A file deleted in another slideshow comes back in the
                // folder only: this one's collection never had it.
                if let Some(id) = id {
                    self.src.coll.restore(id);
                    self.nav.jump(id);
                    self.went_to(Instant::now());
                }
                self.toast(format!("Restored {}", name_of(&path)));
            }
            Reply::RestoreFailed { id, path, error } => {
                let again = if error.retry { " — Ctrl+Z to try again" } else { "" };
                self.toast(format!("Could not restore {}: {error}{again}", name_of(&path)));
                // Still in the trash: back on top, for the next Ctrl+Z.
                if error.retry {
                    let name = name_of(&path);
                    self.undo.push(Deleted { id, path, name });
                    if self.undo.len() > MAX_UNDO {
                        self.undo.remove(0);
                    }
                }
            }
            Reply::Info(msg) => {
                if !msg.is_empty() {
                    self.toast(msg);
                }
            }
            Reply::Failed(msg) => self.toast(msg),
        }
    }

    // --- Actions --------------------------------------------------------

    pub fn apply(&mut self, a: Action) {
        let now = Instant::now();
        self.dirty = true;
        let coll = &self.src.coll;
        let mask = self.nav.mask;
        // A move the user makes shows the controls for a moment, with the
        // counter: where they are, and how many are left.
        if matches!(a, Action::Next | Action::Prev | Action::File(_) | Action::First | Action::Last | Action::Skip(_) | Action::JumpRank(_))
        {
            self.activity = now;
        }
        match a {
            // While the scan runs, there may be no neighbour yet: a resumed
            // slide it has not reached has none either way.
            Action::Next | Action::Prev => {
                if !self.step(a == Action::Next, now) && !self.src.coll.done {
                    self.toast("Still looking for more…");
                }
            }
            Action::File(forward) => {
                if !self.step_file(forward, now) && !self.src.coll.done {
                    self.toast("Still looking for more…");
                }
            }
            // In the first or the last file already, its first or last page.
            Action::First if self.page > 0 && self.position() == Some(0) => self.turn_to(0, now),
            Action::First => self.jump_rank(0),
            Action::Last => {
                let last = coll.count(mask).saturating_sub(1);
                match self.nav.current.map(|id| self.last_page(id)) {
                    Some(page) if self.page < page && self.position() == Some(last) => self.turn_to(page, now),
                    _ => self.jump_rank(last),
                }
            }
            Action::Skip(n) => {
                let at = self.position().unwrap_or(0) as i64 + n;
                let last = coll.count(mask).saturating_sub(1) as i64;
                self.jump_rank(at.clamp(0, last.max(0)) as usize);
            }
            Action::JumpRank(k) => self.jump_rank(k),
            Action::TogglePause => {
                self.set_paused(!self.paused, now);
                self.toast(if self.paused { "Paused" } else { "Playing" });
            }
            Action::Zoom(f, anchor) => {
                let old = self.view.zoom;
                self.view.zoom = (old * f).clamp(0.2, 64.0);
                if let (Some(center), Some(anchor)) = (self.stage_center, anchor) {
                    self.view.pan = super::chrome::zoom_pan(self.view.pan, center, anchor, self.view.zoom / old);
                }
                self.plan_needed = true;
            }
            Action::ZoomReset => {
                self.view = View { turns: self.view.turns, ..View { zoom: 1.0, ..View::default() } };
                self.plan_needed = true;
            }
            Action::Pan(d) => self.view.pan += d,
            Action::Rotate(q) => {
                self.view.turns = ((i32::from(self.view.turns) + q).rem_euclid(4)) as u8;
                self.view.pan = egui::Vec2::ZERO;
                // Turned, the picture may be shown larger: decode it so.
                self.plan_needed = true;
            }
            Action::Copy => {
                if let Some(id) = self.nav.current {
                    self.ops.send(Request::Copy { path: coll.path(id), format: coll.format(id), page: self.page });
                    self.toast("Copying…");
                }
            }
            Action::OpenDefault => {
                if let Some(id) = self.nav.current {
                    self.ops.send(Request::Open(coll.path(id)));
                    // The slide is still here on the way back, and a video
                    // does not play in both.
                    self.set_paused(true, now);
                    self.toast("Paused — opening in the default app…");
                }
            }
            Action::Reveal => {
                if let Some(id) = self.nav.current {
                    self.ops.send(Request::Reveal(coll.path(id)));
                }
            }
            Action::Delete => self.delete_current(now),
            Action::Undo => self.undo_delete(),
            Action::Mute => {
                self.muted = !self.muted;
                self.audio_changed = true;
                let muted = self.muted;
                if let Some(Ok(v)) = &mut self.video {
                    v.set_muted(muted);
                }
                self.toast(if muted { "Sound off" } else { "Sound on" });
            }
            Action::Volume(vol) => {
                self.volume = vol.clamp(0.0, 100.0);
                self.audio_changed = true;
                let vol = self.volume;
                if let Some(Ok(v)) = &mut self.video {
                    v.set_volume(vol);
                }
            }
            Action::Seek(id, t, exact) => {
                if self.nav.current == Some(id)
                    && let Some(v) = self.current_video_mut()
                {
                    v.seek(t, exact);
                }
            }
            Action::Duration(steps) => self.set_duration(store::step_duration(self.session.duration, steps)),
            Action::SetDuration(seconds) => self.set_duration(store::clamp_duration(seconds)),
            Action::Filter(m) => self.set_filter(m, now),
            Action::ToggleScrubber => {
                self.scrubber = !self.scrubber;
                self.scrub = None;
            }
        }
    }

    pub fn set_paused(&mut self, paused: bool, now: Instant) {
        if paused == self.paused {
            return;
        }
        self.paused = paused;
        if paused {
            self.paused_elapsed = self.shown_at.map_or(Duration::ZERO, |t| now.duration_since(t));
        } else if self.shown_at.is_some() {
            self.shown_at = Some(now - self.paused_elapsed.min(self.duration()));
            self.paused_elapsed = Duration::ZERO;
        }
        if let Some(v) = self.current_video_mut() {
            v.set_pause(paused);
        }
        if let Some(p) = self.nav.current.and_then(|id| self.players.get_mut(&id))
            && !paused
        {
            p.resume(now);
        }
    }

    fn set_duration(&mut self, seconds: f64) {
        self.session.duration = seconds;
        self.session_dirty = true;
        self.toast(format!("{} s per slide", store::trim_float(seconds)));
    }

    fn set_filter(&mut self, mask: u8, now: Instant) {
        let mask = if mask & ALL_CATEGORIES == 0 { ALL_CATEGORIES } else { mask & ALL_CATEGORIES };
        if mask == self.nav.mask {
            return;
        }
        self.nav.mask = mask;
        self.session.filter = mask;
        self.session_dirty = true;
        let n = self.src.coll.count(mask);
        if let Some(cur) = self.nav.current
            && !self.src.coll.matches(cur, mask)
            && let Some(next) = self.src.coll.neighbour(cur, mask, true, None, true)
        {
            self.nav.jump(next);
            self.went_to(now);
        }
        self.plan_needed = true;
        if n == 0 {
            self.toast(none_found(mask, self.src.coll.done));
        } else {
            self.toast(format!("{} ({})", filter_label(mask), store::group(n)));
        }
        // Said already: `pump` need not say it again.
        self.told_empty = self.filter_empty();
    }

    fn delete_current(&mut self, now: Instant) {
        let Some(id) = self.nav.current else { return };
        let path = self.src.coll.path(id);
        let name = self.src.coll.name(id).to_owned();
        if let Some(Ok(v)) = &mut self.video
            && v.item == Some(id)
        {
            v.stop(); // let go of the file before it moves
        }
        if !self.src.coll.remove(id) {
            return;
        }
        self.nav.leave_deleted(&self.src.coll);
        self.cache.remove(id, &mut self.graveyard);
        if let Some(p) = self.players.remove(&id) {
            p.bury(&mut self.graveyard);
        }
        self.failed_files.remove(&id);
        self.went_to(now);
        self.last_drawn = None;
        self.ops.send(Request::Delete { id, path: path.clone() });
        self.undo.push(Deleted { id: Some(id), path, name });
        if self.undo.len() > MAX_UNDO {
            self.undo.remove(0);
        }
    }

    /// The user's answer about a file the Recycle Bin refused: `erased` is
    /// None if they kept it, else how deleting it for good went.
    pub fn settle(&mut self, path: &Path, erased: Option<Result<(), String>>) {
        let Some(at) = self.refused.iter().position(|r| r.path == path) else { return };
        let id = self.refused.remove(at).id;
        let name = name_of(path);
        if let Some(Ok(())) = erased {
            self.toast(format!("Deleted {name}"));
            return;
        }
        self.src.coll.restore(id);
        self.plan_needed = true;
        self.toast(match erased {
            Some(Err(e)) => format!("Could not delete {name}: {e}"),
            _ => format!("Kept {name}"),
        });
    }

    fn undo_delete(&mut self) {
        if !ops::CAN_RESTORE {
            self.toast("Undo is not available here: the file is in the Trash");
            return;
        }
        match self.undo.pop() {
            Some(d) => {
                self.toast(format!("Restoring {}…", d.name));
                self.ops.send(Request::Restore { id: d.id, path: d.path });
            }
            None => self.toast("Nothing to undo"),
        }
    }

    /// The session as last saved and as it stands, to save if it changed.
    pub fn checkpoint(&mut self) -> Option<(Session, Session)> {
        if !self.session_dirty {
            return None;
        }
        self.session_dirty = false;
        // A source that could not be read (a drive unplugged) keeps what
        // was known about it.
        let coll = &self.src.coll;
        if coll.done && coll.is_empty() && !(coll.stats.failure.is_none() && coll.stats.missing.is_empty()) {
            return None;
        }
        if let Some(id) = self.nav.current {
            self.session.last_path = Some(coll.path(id));
            self.session.last_index = self.position();
            self.session.last_page = self.page;
        }
        let total = coll.count(self.nav.mask);
        if coll.done || self.session.total.is_none_or(|t| total > t) {
            self.session.total = Some(total);
        }
        self.session.last_used = store::now();
        let base = std::mem::replace(&mut self.saved, self.session.clone());
        Some((base, self.session.clone()))
    }

    /// Free every GPU texture (leaving the viewer).
    pub fn dispose(mut self, gfx: &mut Gfx) {
        if let Some(Ok(v)) = self.video.take() {
            v.dispose(gfx);
        }
        self.cache.clear(&mut self.graveyard);
        for (_, p) in self.players.drain() {
            p.bury(&mut self.graveyard);
        }
        self.graveyard.clear(gfx);
    }

    /// Upload what the next frame needs and free what it no longer does.
    pub fn prepare(&mut self, gfx: &mut Gfx) {
        self.max_texture = gfx.max_texture_side();
        self.cache.upload_all(gfx);
        for p in self.players.values_mut() {
            p.upload_all(gfx);
        }
        self.graveyard.clear(gfx);
    }

    pub fn audio(&self) -> (f64, bool) {
        (self.volume, self.muted)
    }

    pub fn category(&self, id: u32) -> Category {
        self.src.coll.category(id)
    }
}

/// Vector art and pages are drawn this large at most (pixels: 256 MB), however far
/// it is zoomed into.
const VECTOR_PIXELS: f32 = 64e6;

/// How many times the screen's size to draw vector art at for `zoom`: the
/// whole doublings, so a zoom gesture draws it once or twice rather than at
/// every step, and never more than `VECTOR_PIXELS`.
fn vector_scale(zoom: f32, bound: (u32, u32)) -> f32 {
    let most = (VECTOR_PIXELS / (bound.0 as f32 * bound.1 as f32).max(1.0)).sqrt().max(1.0);
    // A little slack for zoom factors that multiply back to about 1.
    let doublings = (zoom.log2() - 0.01).ceil().max(0.0);
    doublings.exp2().min(most)
}

/// Whether a picture of size `have` is at least as large as `other`.
fn covers(have: (u32, u32), other: (u32, u32)) -> bool {
    have.0 >= other.0 && have.1 >= other.1
}

/// Count `id` as failed, unless it already is; says whether it was new.
fn note_failure(failed: &mut HashMap<u32, Instant>, id: u32) -> bool {
    let new = !failed.contains_key(&id);
    if new {
        failed.insert(id, Instant::now());
    }
    new
}

/// The screen as a picture turned `turns` quarter turns sees it.
fn turned(bound: (u32, u32), turns: u8) -> (u32, u32) {
    if turns % 2 == 1 { (bound.1, bound.0) } else { bound }
}

/// What a filter that shows nothing says ("Videos: none found yet"); once
/// the scan is done, how to see everything again.
fn none_found(mask: u8, done: bool) -> String {
    let what = filter_label(mask);
    if done { format!("{what}: none found — 0 to show everything") } else { format!("{what}: none found yet") }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::media::still::{Pixels, Still};
    use crate::roots::Roots;
    use crate::store::SourceKind;
    use std::sync::Arc;

    /// A folder of three 256-pixel PNGs, shown no larger than 64 pixels.
    pub fn folder() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, grey) in [("a.png", 10), ("b.png", 120), ("c.png", 240)] {
            image::GrayImage::from_pixel(256, 256, image::Luma([grey])).save(dir.path().join(name)).unwrap();
        }
        dir
    }

    pub fn viewer(dir: &Path, sort: Sort, at: &str) -> Viewer {
        let mut s = Session::new(dir.to_path_buf(), SourceKind::Folder, sort, 5.0, false);
        s.last_path = Some(dir.join(at));
        let start = source::start_file(&s);
        Viewer::new(s, start, &Settings::default(), Arc::new(|| {}), (64, 64))
    }

    /// Run the viewer's turns until its slide is on screen.
    pub fn shown(v: &mut Viewer) -> u32 {
        let give_up = Instant::now() + Duration::from_secs(10);
        while v.shown_at.is_none() && Instant::now() < give_up {
            v.pump(None, Instant::now());
            std::thread::sleep(Duration::from_millis(2));
        }
        v.current().filter(|_| v.shown_at.is_some()).expect("a slide on screen")
    }

    /// Run the viewer's turns until its scan is done.
    pub fn scanned(v: &mut Viewer) {
        let give_up = Instant::now() + Duration::from_secs(10);
        while !v.src.coll.done && Instant::now() < give_up {
            v.pump(None, Instant::now());
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(v.src.coll.done, "the scan finished");
    }

    /// The file on screen.
    pub fn name(v: &Viewer) -> String {
        v.current().map(|id| name_of(&v.src.coll.path(id))).unwrap_or_default()
    }

    /// A step, and the file and page then on screen.
    fn then(v: &mut Viewer, a: Action) -> (String, Option<(u32, u32)>) {
        v.apply(a);
        shown(v);
        (name(v), v.page())
    }

    #[test]
    fn a_documents_pages_turn_like_slides() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["a.png", "d.png"] {
            image::GrayImage::from_pixel(8, 8, image::Luma([9])).save(dir.path().join(name)).unwrap();
        }
        std::fs::write(dir.path().join("b.pdf"), pdf::tests::document(&[(100, 50); 3])).unwrap();
        std::fs::write(dir.path().join("c.pdf"), "damaged").unwrap();
        let at = |file: &str, page: u32| (file.to_owned(), (page > 0).then_some((page, 3)));
        let mut v = viewer(dir.path(), Sort::Name, "a.png");
        scanned(&mut v);
        for want in [at("b.pdf", 1), at("b.pdf", 2), at("b.pdf", 3), at("c.pdf", 0), at("d.png", 0), at("a.png", 0), at("b.pdf", 1)] {
            assert_eq!(then(&mut v, Action::Next), want);
        }
        assert!(v.counter().starts_with("2 / 4   page 1 of 3"), "{}", v.counter());
        // Past the rest of it, and back to where it starts.
        assert_eq!(then(&mut v, Action::File(true)), at("c.pdf", 0));
        assert_eq!(then(&mut v, Action::File(false)), at("b.pdf", 1));
        assert_eq!(then(&mut v, Action::Prev), at("a.png", 0));

        // Back into one that was never open: its last page all the same.
        let mut v = viewer(dir.path(), Sort::Name, "d.png");
        scanned(&mut v);
        shown(&mut v);
        assert_eq!(then(&mut v, Action::Prev), at("c.pdf", 0));
        assert_eq!(then(&mut v, Action::Prev), at("b.pdf", 3));
        v.apply(Action::Rotate(1));
        assert_eq!(then(&mut v, Action::Prev), at("b.pdf", 2));
        assert_eq!(v.view.turns, 1);

        // Another order keeps the page, and so does the next start.
        let mut w = viewer(dir.path(), Sort::Random, "b.pdf");
        w.adopt(v.carry());
        assert_eq!((name(&w), w.page()), at("b.pdf", 2));
        scanned(&mut w);
        w.checkpoint();
        assert_eq!(w.session.last_page, 1);
        let start = source::start_file(&w.session);
        let mut x = Viewer::new(w.session.clone(), start, &Settings::default(), Arc::new(|| {}), (64, 64));
        shown(&mut x);
        assert_eq!((name(&x), x.page()), at("b.pdf", 2));

        // On its own it goes round.
        for name in ["a.png", "c.pdf", "d.png"] {
            std::fs::remove_file(dir.path().join(name)).unwrap();
        }
        let mut v = viewer(dir.path(), Sort::Name, "b.pdf");
        scanned(&mut v);
        shown(&mut v);
        assert_eq!(then(&mut v, Action::Prev), at("b.pdf", 3));
        assert_eq!(then(&mut v, Action::Next), at("b.pdf", 1));
        assert_eq!(then(&mut v, Action::Last), at("b.pdf", 3));
        assert_eq!(then(&mut v, Action::First), at("b.pdf", 1));
    }

    #[test]
    fn a_rebuilt_slideshow_keeps_the_slide_on_screen_and_the_pause() {
        let dir = folder();
        let mut v = viewer(dir.path(), Sort::Name, "b.png");
        shown(&mut v);
        v.apply(Action::TogglePause);
        std::thread::sleep(Duration::from_millis(20));
        let (elapsed, shown_at) = (v.paused_elapsed(), v.shown_at);

        // Another order, from the same picture: it is there at once.
        let mut w = viewer(dir.path(), Sort::Random, "b.png");
        w.adopt(v.carry());
        let id = w.current().expect("the same slide");
        assert_eq!(name(&w), "b.png");
        assert!(w.cache.contains(id.into()) && w.has_picture(id.into()));
        assert!(w.paused);
        assert_eq!((w.paused_elapsed(), w.shown_at), (elapsed, shown_at));

        // Starting on another file, only the pause is kept.
        let mut x = viewer(dir.path(), Sort::Name, "c.png");
        x.adopt(w.carry());
        assert_eq!(name(&x), "c.png");
        assert!(x.paused && x.paused_elapsed() == Duration::ZERO && x.cache.peek(id.into()).is_none());
    }

    /// A slideshow of the folders `names` in `dir`, at `at`.
    fn of(dir: &Path, names: &[&str], sort: Sort, at: &str) -> Viewer {
        let folders = Roots::of(names.iter().map(|n| dir.join(n))).unwrap();
        let mut s = Session::new(folders, SourceKind::Folder, sort, 5.0, true);
        s.seed = 7;
        s.last_path = Some(dir.join(at));
        begin(s)
    }

    fn begin(s: Session) -> Viewer {
        let start = source::start_file(&s);
        Viewer::new(s, start, &Settings::default(), Arc::new(|| {}), (64, 64))
    }

    /// The folders a, b and c, of two pictures each.
    fn folders() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for name in ["a/1.png", "a/2.png", "b/3.png", "b/4.png", "c/5.png", "c/6.png"] {
            std::fs::create_dir_all(dir.path().join(name).parent().unwrap()).unwrap();
            image::GrayImage::new(8, 8).save(dir.path().join(name)).unwrap();
        }
        dir
    }

    #[test]
    fn a_folder_that_is_not_there_is_told_of_once_and_the_others_play_on() {
        let dir = folders();
        let order = |v: &mut Viewer| {
            scanned(v);
            (0..v.src.coll.count(v.nav.mask))
                .map(|i| name_of(&v.src.coll.path(v.src.coll.at_rank(i, v.nav.mask).unwrap())))
                .collect::<Vec<_>>()
        };
        let random = order(&mut of(dir.path(), &["a", "b", "c"], Sort::Random, "a/1.png"));
        std::fs::rename(dir.path().join("b"), dir.path().join("away")).unwrap();

        let mut v = of(dir.path(), &["a", "b", "c"], Sort::Name, "b/4.png");
        shown(&mut v);
        scanned(&mut v);
        // On from where it was, not from the start.
        assert_eq!(name(&v), "5.png");
        assert_eq!(v.toast.take().map(|t| t.0).as_deref(), Some("Can't find b. Playing the rest."));
        let mut w = begin(v.refit(|s| s.sort = Sort::Date));
        w.adopt(v.carry());
        shown(&mut w);
        scanned(&mut w);
        assert_eq!((name(&w).as_str(), w.toast.is_none()), ("5.png", true));

        // In random order too: the others keep theirs.
        let left: Vec<_> = random.iter().filter(|n| !["3.png", "4.png"].contains(&n.as_str())).cloned().collect();
        for at in ["3.png", "4.png"] {
            let mut v = of(dir.path(), &["a", "b", "c"], Sort::Random, &format!("b/{at}"));
            shown(&mut v);
            assert_eq!(order(&mut v), left);
            let after = random.iter().cycle().skip_while(|n| *n != at).find(|n| left.contains(n));
            assert_eq!(Some(&name(&v)), after);
        }

        // None is there: that is what the window says, and nothing is saved.
        let mut v = of(dir.path(), &["b", "d"], Sort::Name, "b/4.png");
        scanned(&mut v);
        v.session_dirty = true;
        assert!(v.toast.is_none() && v.checkpoint().is_none() && v.src.coll.stats.why_empty().is_some());
    }

    /// However little of the scan has come in, it does not start elsewhere
    /// and save that as its place.
    #[test]
    fn a_slideshow_whose_file_is_gone_waits_for_what_follows_it() {
        use crate::collection::{Collection, scan};
        let dir = folders();
        let roots = [dir.path().to_path_buf()];
        for sort in [Sort::Name, Sort::Random] {
            let mut s = Session::new(roots[0].clone(), SourceKind::Folder, sort, 5.0, true);
            let gone = dir.path().join("b/3a.png");
            (s.seed, s.last_path) = (7, Some(gone.clone()));
            let mut v = begin(s);
            v.src.coll = Collection::for_folders(&roots, sort, 7);
            let (feed, inbox) = scan::channel(Arc::new(|| {}));
            let _scan = scan::scan_folders(&roots, v.src.coll.dir_ids(), scan::ScanOptions::new(sort, true), feed);
            let mut messages = Vec::new();
            inbox.drain_to_end(|m| messages.push(m));
            let (feed, inbox) = scan::channel(Arc::new(|| {}));
            v.src.inbox = inbox;
            for m in messages {
                feed.send(m);
                v.pump(None, Instant::now());
            }
            let coll = &v.src.coll;
            let next = coll.from(coll.place(&gone).unwrap(), v.nav.mask);
            assert!(coll.done && v.current() == next, "{sort:?}: {}", name(&v));
            assert!(sort != Sort::Name || name(&v) == "4.png");
        }
    }

    #[test]
    fn folders_changed_before_a_slide_shows_leave_the_place() {
        let dir = folders();
        for (sort, gone) in [(Sort::Random, "b"), (Sort::Date, "a"), (Sort::Name, "c")] {
            let v = of(dir.path(), &["a", "b", "c"], sort, "b/gone.png");
            assert_eq!(v.current(), None);
            let rest = v.session.source.without(&dir.path().join(gone)).unwrap();
            let s = v.refit(|s| s.set_folders(rest));
            assert_eq!((s.last_path, s.source.len()), (Some(dir.path().join("b/gone.png")), 2), "{sort:?}");
        }
    }

    #[test]
    fn changed_folders_play_on_from_the_slide_on_screen_or_the_next_that_stays() {
        let dir = folders();
        let without = |v: &Viewer, name: &str| {
            let rest = v.session.source.without(&dir.path().join(name)).unwrap();
            v.refit(|s| s.set_folders(rest))
        };
        for sort in [Sort::Name, Sort::Random, Sort::Date, Sort::Native] {
            let mut v = of(dir.path(), &["a", "b", "c"], sort, "b/3.png");
            shown(&mut v);
            scanned(&mut v);
            let mut stays = begin(without(&v, "a"));
            shown(&mut stays);
            assert_eq!(name(&stays), "3.png", "{sort:?}");
            // The next one on from it, as it would have come.
            let next = without(&v, "b");
            while v.src.coll.path(v.current().unwrap()).starts_with(dir.path().join("b")) {
                v.apply(Action::Next);
            }
            assert_eq!(next.last_path, v.current().map(|id| v.src.coll.path(id)), "{sort:?}");
            let mut leaves = begin(next);
            shown(&mut leaves);
            assert_eq!(name(&leaves), name(&v), "{sort:?}");
            // Folders added: the same slide.
            let more = v.session.source.with([dir.path().join("d")]);
            let mut added = begin(v.refit(|s| s.set_folders(more)));
            shown(&mut added);
            assert_eq!(name(&added), name(&v), "{sort:?}");
        }
    }

    #[test]
    fn a_rebuilt_slideshow_keeps_a_failed_slide_failed() {
        let dir = folder();
        std::fs::write(dir.path().join("b.png"), [7u8; 2000]).unwrap();
        let mut v = viewer(dir.path(), Sort::Name, "b.png");
        let old = shown(&mut v);
        assert!(v.cache.failed.contains_key(&old.into()));
        v.apply(Action::TogglePause);

        let mut w = viewer(dir.path(), Sort::Random, "b.png");
        w.adopt(v.carry());
        let id = w.current().expect("the same slide");
        // Its error stays on screen, rather than "Loading…" for a decode
        // never asked for again, and it still counts.
        assert!(w.cache.failed.contains_key(&id.into()) && w.has_picture(id.into()));
        assert!(w.counter().ends_with("1 file failed"));
        // Playing again, it is passed by as soon as any failed slide.
        w.apply(Action::TogglePause);
        assert_eq!(w.slide_due(), w.shown_at.map(|t| t + FAILED_SLIDE.min(w.duration())));
    }

    #[test]
    fn files_that_failed_still_count_in_a_rebuilt_slideshow_that_has_them() {
        let dir = folder();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("sub/d.png"), [7u8; 2000]).unwrap();
        let open = |sort, recursive, at: &str| {
            let mut s = Session::new(dir.path().to_path_buf(), SourceKind::Folder, sort, 5.0, recursive);
            s.last_path = Some(dir.path().join(at));
            let start = source::start_file(&s);
            Viewer::new(s, start, &Settings::default(), Arc::new(|| {}), (64, 64))
        };
        let mut v = open(Sort::Name, true, "sub/d.png");
        shown(&mut v);
        scanned(&mut v);
        v.apply(Action::First);
        let at = name(&v);
        assert!(v.counter().ends_with("1 file failed") && at != "d.png");

        // In another order, from another picture: it counts once found.
        let mut w = open(Sort::Random, true, &at);
        w.adopt(v.carry());
        scanned(&mut w);
        assert!(w.counter().ends_with("1 file failed"), "{}", w.counter());
        // Without the subfolder that holds it, it is not in the slideshow.
        let mut x = open(Sort::Name, false, &at);
        x.adopt(w.carry());
        scanned(&mut x);
        assert!(!x.counter().contains("failed"), "{}", x.counter());
    }

    #[test]
    fn a_sharper_decode_that_fails_leaves_the_picture_and_is_not_asked_again() {
        let dir = folder();
        let mut v = viewer(dir.path(), Sort::Name, "a.png");
        let id = shown(&mut v);
        v.apply(Action::Zoom(4.0, None));
        let want = v.wanted(id.into()).expect("a sharper decode");
        v.on_decoded(loader::Done { id, page: 0, want, output: Output::Failed("too large".into()), elapsed: Duration::ZERO }, None);
        assert!(v.failed_files.is_empty() && v.cache.failed.is_empty() && v.has_picture(id.into()));
        assert_eq!(v.slide_due(), v.shown_at.map(|t| t + v.duration()));
        assert_eq!(v.wanted(id.into()), None);
        // A late, smaller result does not replace the picture either.
        let small = Still::new(Pixels { width: 8, height: 8, channels: 1, data: vec![0; 64] }, (256, 256));
        let done = loader::Done { id, page: 0, want: Want::Fit(8, 8), output: Output::Still(small), elapsed: Duration::ZERO };
        v.on_decoded(done, None);
        assert_eq!(v.cache.peek(id.into()).map(|e| e.img.size()), Some((64, 64)));
    }

    #[test]
    fn vector_art_is_drawn_again_per_doubling_of_the_zoom_up_to_a_size() {
        let hd = (1920, 1080);
        assert_eq!(vector_scale(1.0, hd), 1.0);
        assert_eq!(vector_scale(1.0 / 0.8 * 0.8, hd), 1.0);
        assert_eq!(vector_scale(1.25, hd), 2.0);
        assert_eq!(vector_scale(2.0, hd), 2.0);
        assert_eq!(vector_scale(3.0, hd), 4.0);
        let most = vector_scale(64.0, hd);
        assert!(most > 4.0 && most * most * 1920.0 * 1080.0 <= VECTOR_PIXELS * 1.001);
        // A 4K screen gets fewer doublings.
        assert!(vector_scale(4.0, (3840, 2160)) < 3.0);
    }

    #[test]
    fn a_file_already_gone_leaves_the_slideshow_with_no_undo() {
        let dir = tempfile::tempdir().unwrap();
        let photos = dir.path().join("photos");
        std::fs::create_dir(&photos).unwrap();
        for name in ["a.png", "b.png", "c.png"] {
            image::GrayImage::new(8, 8).save(photos.join(name)).unwrap();
        }
        let mut v = viewer(&photos, Sort::Name, "c.png");
        let id = shown(&mut v);
        scanned(&mut v);
        // Its whole folder went, so no trash is asked to take it.
        std::fs::remove_dir_all(&photos).unwrap();
        v.apply(Action::Delete);
        let give_up = Instant::now() + Duration::from_secs(10);
        while v.toast.is_none() && Instant::now() < give_up {
            v.pump(None, Instant::now());
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(v.toast.as_ref().map(|(msg, _)| msg.as_str()), Some("c.png was already gone"));
        assert!(v.undo.is_empty());
        assert!(!v.src.coll.is_live(id) && !v.failed_files.contains_key(&id));
        assert_eq!(v.src.coll.count(v.nav.mask), 2);
    }

    #[test]
    fn a_held_seek_bar_keeps_the_slide_until_let_go_or_left() {
        let dir = folder();
        let mut v = viewer(dir.path(), Sort::Name, "b.png");
        shown(&mut v);
        scanned(&mut v);
        let due = v.slide_due().expect("a slide timer");
        // The handle is pressed: the slide waits past its time.
        v.seek_drag = Some(1.0);
        assert_eq!(v.slide_due(), None);
        v.pump(None, due + Duration::from_secs(1));
        assert_eq!(name(&v), "b.png");
        // Let go, its time goes on as it was.
        v.seek_drag = None;
        assert_eq!(v.slide_due(), Some(due));
        // Another slide ends the drag.
        v.seek_drag = Some(1.0);
        v.apply(Action::Next);
        assert_eq!((name(&v).as_str(), v.seek_drag), ("c.png", None));
    }

    #[test]
    fn a_rebuilt_slideshow_holds_the_slide_before_a_video_that_opens() {
        let dir = folder();
        std::fs::write(dir.path().join("d.mp4"), [0u8; 64]).unwrap();
        let mut v = viewer(dir.path(), Sort::Name, "c.png");
        let c = shown(&mut v);
        scanned(&mut v);
        v.last_drawn = Some(c.into()); // on screen
        // A video comes next and opens (in a test it never does).
        v.apply(Action::Next);
        assert_eq!(name(&v), "d.mp4");
        let nav_at = v.nav_at;

        // In another order the picture before stays up, for what is left
        // of its time.
        let mut w = viewer(dir.path(), Sort::Random, "d.mp4");
        w.adopt(v.carry());
        let held = w.last_drawn.expect("a slide held");
        assert_eq!(name_of(&w.src.coll.path(held.id)), "c.png");
        assert!(w.cache.contains(held) && w.nav_at == nav_at);

        // Starting elsewhere, nothing is held.
        let mut x = viewer(dir.path(), Sort::Name, "a.png");
        x.adopt(w.carry());
        assert_eq!(x.last_drawn, None);
    }

    #[test]
    fn an_animation_held_before_a_video_keeps_its_frames_until_the_video_shows() {
        let dir = folder();
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/anim3.webp");
        std::fs::copy(fixture, dir.path().join("0.webp")).unwrap();
        for name in ["d.mp4", "e.png", "f.png"] {
            std::fs::copy(dir.path().join("a.png"), dir.path().join(name)).unwrap();
        }
        let open = |recursive, at: &str| {
            let mut s = Session::new(dir.path().to_path_buf(), SourceKind::Folder, Sort::Name, 5.0, recursive);
            s.last_path = Some(dir.path().join(at));
            let start = source::start_file(&s);
            Viewer::new(s, start, &Settings::default(), Arc::new(|| {}), (64, 64))
        };
        let mut v = open(false, "0.webp");
        let anim = shown(&mut v);
        scanned(&mut v);
        assert!(v.players.contains_key(&anim));
        v.last_drawn = Some(anim.into()); // on screen
        // Far from it, to a video: the animation is no neighbour of it, but
        // stays on screen while the video opens.
        v.apply(Action::JumpRank(4));
        assert_eq!(name(&v), "d.mp4");
        v.pump(None, Instant::now());
        assert!(v.players.contains_key(&anim));

        // So it does in the slideshow rebuilt with subfolders.
        let mut w = open(true, "d.mp4");
        w.adopt(v.carry());
        let held = w.last_drawn.expect("a slide held");
        assert_eq!(name_of(&w.src.coll.path(held.id)), "0.webp");
        scanned(&mut w);
        assert!(w.players.contains_key(&held.id));
        // Once the video shows (here: why it cannot), it lets go.
        w.video = Some(Err("libmpv was not found".into()));
        w.pump(None, Instant::now());
        assert!(!w.players.contains_key(&held.id));
    }

    #[test]
    fn no_player_fails_video_slides_only() {
        let dir = folder();
        let mut v = viewer(dir.path(), Sort::Name, "a.png");
        shown(&mut v);
        v.video = Some(Err("libmpv was not found".into()));
        assert_eq!(v.video_error(), None);
        assert_eq!(v.slide_due(), v.shown_at.map(|t| t + v.duration()));
    }

    /// Run the viewer's turns until `done` holds; false if it never does.
    fn until(v: &mut Viewer, done: impl Fn(&Viewer) -> bool) -> bool {
        let give_up = Instant::now() + Duration::from_secs(10);
        while !done(v) && Instant::now() < give_up {
            v.pump(None, Instant::now());
            std::thread::sleep(Duration::from_millis(2));
        }
        done(v)
    }

    const ANIMATIONS: u8 = 1 << Category::Animation as u8;

    /// WebPs b (still) and c (animated), which both animate by their
    /// names, among PNGs a and d to g.  Shown from e, they are not decoded
    /// ahead.
    fn animations() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for name in ["a.png", "d.png", "e.png", "f.png", "g.png"] {
            image::GrayImage::new(8, 8).save(dir.path().join(name)).unwrap();
        }
        image::RgbaImage::new(4, 4).save(dir.path().join("b.webp")).unwrap();
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        std::fs::copy(fixtures.join("anim3.webp"), dir.path().join("c.webp")).unwrap();
        dir
    }

    #[test]
    fn a_slide_the_filter_turns_out_not_to_show_gives_way_to_one_it_does() {
        let dir = animations();
        let mut v = viewer(dir.path(), Sort::Name, "e.png");
        // Paused: the slide timer moves on from nothing.
        v.paused = true;
        shown(&mut v);
        scanned(&mut v);
        // Animations: the still WebP first, by its name, until it is read.
        v.apply(Action::Filter(ANIMATIONS));
        assert_eq!(name(&v), "b.webp");
        assert!(until(&mut v, |v| name(v) == "c.webp"), "on {}", name(&v));
        assert_eq!((v.position(), v.counter().as_str()), (Some(0), "1 / 1"));
        // An animation the user is on stays.
        for _ in 0..100 {
            v.pump(None, Instant::now());
            std::thread::sleep(Duration::from_millis(3));
        }
        assert_eq!(name(&v), "c.webp");

        // Started over with that filter: the same.
        let mut s = Session::new(dir.path().to_path_buf(), SourceKind::Folder, Sort::Name, 5.0, false);
        s.filter = ANIMATIONS;
        let mut v = Viewer::new(s, None, &Settings::default(), Arc::new(|| {}), (64, 64));
        v.paused = true;
        assert!(until(&mut v, |v| name(v) == "c.webp" && v.position() == Some(0)), "on {}", name(&v));

        // Nothing else the filter shows: the slide stays, with no place, and
        // says why.
        std::fs::remove_file(dir.path().join("c.webp")).unwrap();
        let mut v = viewer(dir.path(), Sort::Name, "e.png");
        v.paused = true;
        shown(&mut v);
        scanned(&mut v);
        v.apply(Action::Filter(ANIMATIONS));
        assert_eq!(name(&v), "b.webp");
        let told = |v: &Viewer| v.toast.as_ref().is_some_and(|(t, _)| t == "Animations: none found — 0 to show everything");
        assert!(until(&mut v, told));
        assert_eq!((name(&v), v.position(), v.counter().as_str()), ("b.webp".into(), None, "0"));
    }

    #[test]
    fn a_slideshow_continued_with_a_filter_that_shows_nothing_says_so_and_has_no_place() {
        let dir = folder();
        let mut s = Session::new(dir.path().to_path_buf(), SourceKind::Folder, Sort::Name, 5.0, false);
        s.filter = 1 << Category::Video as u8;
        s.last_path = Some(dir.path().join("b.png"));
        (s.last_index, s.total) = (Some(1), Some(0));
        let start = source::start_file(&s);
        let mut v = Viewer::new(s, start, &Settings::default(), Arc::new(|| {}), (64, 64));
        scanned(&mut v);
        assert_eq!(name(&v), "b.png");
        assert_eq!((v.position(), v.counter().as_str()), (None, "0"));
        assert_eq!(v.toast.as_ref().map(|(t, _)| t.as_str()), Some("Videos: none found — 0 to show everything"));
        // Said once.
        v.toast = None;
        v.pump(None, Instant::now());
        assert!(v.toast.is_none());
        // Its place is not saved as a number it does not have.
        v.session_dirty = true;
        let (_, saved) = v.checkpoint().unwrap();
        assert_eq!((saved.last_index, saved.total), (None, Some(0)));
        v.apply(Action::Filter(ALL_CATEGORIES));
        assert_eq!(v.counter(), "2 / 3");
    }

    #[test]
    fn the_counter_shows_no_place_beyond_the_count() {
        let dir = folder();
        let mut s = Session::new(dir.path().to_path_buf(), SourceKind::Folder, Sort::Name, 5.0, false);
        // Saved when the folder held more.
        s.last_path = Some(dir.path().join("b.png"));
        s.last_index = Some(7);
        let start = source::start_file(&s);
        let mut v = Viewer::new(s, start, &Settings::default(), Arc::new(|| {}), (64, 64));
        // Not reached by the scan yet: its saved number, but no more than
        // has been counted.
        v.try_start();
        assert_eq!((v.position(), v.counter().as_str()), (Some(7), "0 …"));
        scanned(&mut v);
        assert_eq!(v.counter(), "2 / 3");
    }
}
