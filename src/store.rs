//! Settings and recent sessions, in one JSON file in the per-user config
//! folder (`%APPDATA%\InstantSlideshow\state.json`,
//! `~/.config/instant-slideshow/state.json`).
//!
//! The desktop app and the LAN server (`--serve`) both read and write it, so
//! every change is a locked read-modify-write (`Store::edit`): two writers
//! that each loaded the file and saved their own copy would silently drop
//! each other's changes.  Saves are atomic (temp file, fsync, rename) and
//! the previous good copy is kept as `state.json.bak` for `load` to fall
//! back on if the main file is ever unreadable.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::collection::Sort;
use crate::media::format::{ALL_CATEGORIES, filter_label};
use crate::roots::Roots;

pub const DEFAULT_DURATION: f64 = 30.0;
pub const MIN_DURATION: f64 = 0.1;
pub const MAX_DURATION: f64 = 3600.0;
const MAX_RECENTS: usize = 50;

/// Slide duration in seconds, clamped to the supported range.
pub fn clamp_duration(seconds: f64) -> f64 {
    if seconds.is_nan() { DEFAULT_DURATION } else { seconds.clamp(MIN_DURATION, MAX_DURATION) }
}

/// The durations the step controls move between: fine steps for short
/// slides, coarse ones for long.
pub const DURATION_STOPS: [f64; 27] = [
    0.5, 1.0, 1.5, 2.0, 2.5, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 10.0, 12.0, 15.0, 20.0, 25.0, 30.0, 45.0, 60.0, 90.0, 120.0, 180.0, 300.0,
    600.0, 900.0, 1800.0, 3600.0,
];

/// Move a duration `steps` stops up (or down) `DURATION_STOPS`, as the
/// step controls do.  A shorter duration than the first stop (set on the
/// command line) is not raised by a step down.
pub fn step_duration(seconds: f64, steps: i32) -> f64 {
    let mut d = seconds;
    for _ in 0..steps.unsigned_abs() {
        let next =
            if steps > 0 { DURATION_STOPS.iter().find(|&&s| s > d + 1e-9) } else { DURATION_STOPS.iter().rev().find(|&&s| s < d - 1e-9) };
        d = next.copied().unwrap_or(d);
    }
    d
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SourceKind {
    Folder,
    List,
}

/// One slideshow: its folders, or its list, played in one order, with its
/// own position.  The same folders in two orders are two sessions.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Session {
    pub source: Roots,
    pub kind: SourceKind,
    pub sort: Sort,
    pub duration: f64,
    /// Random order's seed; a session keeps it for life so its order and
    /// saved position stay meaningful.
    pub seed: u64,
    #[serde(default = "yes")]
    pub recursive: bool,
    #[serde(default = "all_categories")]
    pub filter: u8,
    #[serde(default)]
    pub last_path: Option<PathBuf>,
    /// 0-based position of `last_path` when it was saved (display, and the
    /// fallback position if that file is gone).
    #[serde(default)]
    pub last_index: Option<usize>,
    /// The page of `last_path` it was at (from 0), if that has pages.
    #[serde(default, skip_serializing_if = "is_first")]
    pub last_page: u32,
    #[serde(default)]
    pub total: Option<usize>,
    /// Unix seconds.
    #[serde(default)]
    pub last_used: i64,
}

fn is_first(page: &u32) -> bool {
    *page == 0
}

fn yes() -> bool {
    true
}

fn all_categories() -> u8 {
    ALL_CATEGORIES
}

impl Session {
    pub fn new(source: impl Into<Roots>, kind: SourceKind, sort: Sort, duration: f64, recursive: bool) -> Session {
        Session {
            source: source.into(),
            kind,
            sort,
            duration: clamp_duration(duration),
            seed: fresh_seed(),
            recursive,
            filter: ALL_CATEGORIES,
            last_path: None,
            last_index: None,
            last_page: 0,
            total: None,
            last_used: now(),
        }
    }

    pub fn same_as(&self, source: &Roots, sort: Sort) -> bool {
        self.sort == sort && self.source.same(source)
    }

    /// The media categories shown: the filter, or all when it names none.
    pub fn mask(&self) -> u8 {
        match self.filter & ALL_CATEGORIES {
            0 => ALL_CATEGORIES,
            m => m,
        }
    }

    /// Forget the position and deal a new random order ("start fresh").
    pub fn restart(&mut self) {
        self.seed = fresh_seed();
        self.last_path = None;
        self.last_index = None;
        self.last_page = 0;
    }

    /// Play the folders with or without their subfolders (see `refit`).
    pub fn set_recursive(&mut self, on: bool) {
        if on != self.recursive && self.kind == SourceKind::Folder {
            self.recursive = on;
            self.refit();
        }
    }

    /// Play these folders instead (see `refit`).  What stays keeps its
    /// random order: that is each file's own.
    pub fn set_folders(&mut self, folders: Roots) {
        self.source = folders;
        self.refit();
    }

    /// The files are others now: the position stays only if its file is
    /// still in the slideshow, and the count is unknown until the scan
    /// counts again.
    fn refit(&mut self) {
        if !self.last_path.as_ref().is_some_and(|p| self.holds(p)) {
            self.last_path = None;
        }
        self.last_index = None;
        self.total = None;
    }

    /// Whether the slideshow's folders hold the file `path`.
    pub fn holds(&self, path: &Path) -> bool {
        self.source.holding(path, self.recursive).next().is_some()
    }

    pub fn name(&self) -> String {
        self.source.name()
    }

    /// The order's name: "Random", "Name", "List order"...
    pub fn order(&self) -> &'static str {
        self.sort.label(self.kind == SourceKind::List)
    }

    /// One-line summary, the order first, since it tells two sessions of
    /// one folder apart: "Random • stopped at 42/1,500 (3%) • 30s • 5m ago".
    pub fn summary(&self) -> String {
        format!("{} • {}", self.order(), self.details())
    }

    /// The summary without the order: where it stopped and how it plays.
    pub fn details(&self) -> String {
        let mut parts = Vec::new();
        match (self.last_index, self.total) {
            (Some(i), Some(t)) if self.last_path.is_some() && t > 0 => {
                // The slide it stopped at, counted from 1 (the total may
                // have shrunk since).
                let at = (i + 1).min(t);
                let pct = (at as f64 / t as f64 * 100.0).round();
                parts.push(format!("stopped at {}/{} ({pct}%)", group(at), group(t)));
            }
            (_, Some(t)) => parts.push(format!("{} items", group(t))),
            _ => parts.push("not started".to_owned()),
        }
        parts.push(format!("{}s", trim_float(self.duration)));
        // The count above is of what the filter shows.
        let mask = self.mask();
        if mask != ALL_CATEGORIES && mask.is_power_of_two() {
            parts.push(format!("{} only", filter_label(mask)));
        }
        if self.kind == SourceKind::Folder && !self.recursive {
            parts.push("no subfolders".to_owned());
        }
        let ago = format_ago(self.last_used, now());
        if !ago.is_empty() {
            parts.push(ago);
        }
        parts.join(" • ")
    }
}

pub fn fresh_seed() -> u64 {
    // RandomState is seeded from the OS's entropy source.
    use std::hash::{BuildHasher, RandomState};
    RandomState::new().hash_one(std::time::SystemTime::now())
}

pub fn now() -> i64 {
    jiff::Timestamp::now().as_second()
}

/// "1,500,000".
pub fn group(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// "30", "0.5": a duration as typed, without a trailing ".0".
pub fn trim_float(v: f64) -> String {
    let s = format!("{:.1}", v);
    s.strip_suffix(".0").map_or(s.clone(), str::to_owned)
}

pub fn format_ago(then: i64, now: i64) -> String {
    if then <= 0 {
        return String::new();
    }
    let s = (now - then).max(0);
    match s {
        0..60 => "just now".to_owned(),
        60..3600 => format!("{}m ago", s / 60),
        3600..86_400 => format!("{}h ago", s / 3600),
        86_400..2_592_000 => format!("{}d ago", s / 86_400),
        _ => jiff::Timestamp::from_second(then)
            .map(|t| t.to_zoned_datetime(jiff::tz::TimeZone::system()).strftime("%Y-%m-%d").to_string())
            .unwrap_or_default(),
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Defaults for new sessions.
    pub duration: f64,
    pub sort: Sort,
    pub recursive: bool,
    pub include_cloud_files: bool,
    pub include_hidden: bool,
    /// Ask GitHub for the newest version now and then (see `update`).
    pub check_for_updates: bool,
    /// Whether the web view may move files to the trash.
    pub phones_can_delete: bool,
    /// Video volume 0-100, and mute.
    pub volume: f64,
    pub muted: bool,
    /// Decoded-image cache, in megabytes.
    pub cache_mb: u32,
    /// Animations whose frames fit in this many megabytes are kept whole
    /// (free looping); longer ones are streamed.
    pub animation_budget_mb: u32,
    /// Where the window was, to open there again (see `app::place`).
    pub window: Option<WindowPlace>,
    /// The screen's size in pixels at the last run: slides are decoded to
    /// fit it before the window exists.
    pub screen: Option<(u32, u32)>,
}

/// The window's normal rectangle, and whether it was maximised or
/// fullscreen over it.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct WindowPlace {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub fullscreen: bool,
    #[serde(default)]
    pub maximized: bool,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            duration: DEFAULT_DURATION,
            sort: Sort::Random,
            recursive: true,
            include_cloud_files: false,
            include_hidden: false,
            check_for_updates: true,
            phones_can_delete: true,
            volume: 100.0,
            muted: false,
            cache_mb: 384,
            animation_budget_mb: 256,
            window: None,
            screen: None,
        }
    }
}

impl Settings {
    /// Write over these settings (as the file has them) the ones that
    /// differ between `base` and `now`, and only those: the file may hold
    /// newer values of the rest, from a hand edit or the other process.
    pub fn apply_changes(&mut self, base: &Settings, now: &Settings) {
        use serde_json::{Value, to_value};
        let (Ok(Value::Object(base)), Ok(Value::Object(now)), Ok(Value::Object(mut merged))) =
            (to_value(base), to_value(now), to_value(&*self))
        else {
            return;
        };
        for (key, value) in now {
            if base.get(&key) != Some(&value) {
                merged.insert(key, value);
            }
        }
        if let Ok(s) = serde_json::from_value(Value::Object(merged)) {
            *self = s;
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    pub settings: Settings,
    /// Most recently used first.
    pub recents: Vec<Session>,
    pub updates: Updates,
}

/// The newest version as last heard, so that the start screen shows it
/// without asking again.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Updates {
    /// "2.1.0", if that was newer.
    pub newest: Option<String>,
    /// Ask again from this time on.
    pub ask_after: i64,
}

impl State {
    pub fn find(&self, source: &Roots, sort: Sort) -> Option<&Session> {
        self.recents.iter().find(|s| s.same_as(source, sort))
    }

    pub fn find_mut(&mut self, source: &Roots, sort: Sort) -> Option<&mut Session> {
        self.recents.iter_mut().find(|s| s.same_as(source, sort))
    }

    /// The session for `source` in `sort`, or without one, its most recent.
    pub fn find_any(&self, source: &Roots, sort: Option<Sort>) -> Option<&Session> {
        match sort {
            Some(sort) => self.find(source, sort),
            None => self.recents.iter().find(|s| s.source.same(source)),
        }
    }

    /// Save a slideshow's progress into the listed session, as the most
    /// recent, writing only what changed since `base` (the session as last
    /// saved): what the web view changed meanwhile stays.  A session
    /// removed elsewhere stays removed, and one started over elsewhere (a
    /// new seed) keeps its fresh start.
    pub fn merge(&mut self, base: &Session, s: Session) {
        let Some(at) = self.recents.iter().position(|x| x.same_as(&s.source, s.sort)) else { return };
        let mut x = self.recents.remove(at);
        let place = |s: &Session| (s.last_path.clone(), s.last_index, s.last_page);
        if x.seed == s.seed && place(&s) != place(base) {
            (x.last_path, x.last_index, x.last_page) = place(&s);
        }
        if s.total != base.total {
            x.total = s.total;
        }
        if s.duration != base.duration {
            x.duration = s.duration;
        }
        if s.filter != base.filter {
            x.filter = s.filter;
        }
        x.last_used = now();
        self.recents.insert(0, x);
    }

    /// Have a listed session go on where `s` is, whatever was saved for it
    /// meanwhile.
    pub fn go_on_at(&mut self, s: &Session) {
        if let Some(x) = self.touch(&s.source, s.sort) {
            (x.last_path, x.last_index, x.last_page) = (s.last_path.clone(), s.last_index, s.last_page);
        }
    }

    /// Record a session (new or updated) as the most recent.
    pub fn upsert(&mut self, mut session: Session) {
        session.last_used = now();
        self.recents.retain(|s| !s.same_as(&session.source, session.sort));
        self.recents.insert(0, session);
        self.recents.truncate(MAX_RECENTS);
    }

    /// Record `session` as the most recent: the slideshow of the folders
    /// `before`, which plays others now.  One of several folders is still
    /// itself, and plays them in its other orders too; a folder of its own
    /// stays listed beside the new one.
    pub fn change_folders(&mut self, before: &Roots, session: Session) {
        let now = &session.source;
        if before.len() > 1 && !before.same(now) {
            let taken: Vec<Sort> = self.recents.iter().filter(|s| s.source.same(now)).map(|s| s.sort).collect();
            for s in self.recents.iter_mut().filter(|s| s.source.same(before) && !taken.contains(&s.sort)) {
                s.set_folders(now.clone());
            }
            self.recents.retain(|s| !s.source.same(before));
        }
        self.upsert(session);
    }

    pub fn remove(&mut self, source: &Roots, sort: Sort) {
        self.recents.retain(|s| !s.same_as(source, sort));
    }

    /// Make a listed session the most recent, as using it does, and return
    /// it for changing.
    pub fn touch(&mut self, source: &Roots, sort: Sort) -> Option<&mut Session> {
        let pos = self.recents.iter().position(|s| s.same_as(source, sort))?;
        self.recents[..=pos].rotate_right(1);
        let s = &mut self.recents[0];
        s.last_used = now();
        Some(s)
    }
}

/// Handle on the state file.
#[derive(Clone)]
pub struct Store {
    path: PathBuf,
}

impl Store {
    pub fn new(path: PathBuf) -> Store {
        Store { path }
    }

    /// The per-user default location.
    pub fn default_location() -> Option<Store> {
        let base = dirs::config_dir()?;
        let dir = if cfg!(windows) || cfg!(target_os = "macos") { "InstantSlideshow" } else { "instant-slideshow" };
        Some(Store::new(base.join(dir).join("state.json")))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn sibling(&self, ext: &str) -> PathBuf {
        let mut p = self.path.clone().into_os_string();
        p.push(ext);
        PathBuf::from(p)
    }

    pub fn exists(&self) -> bool {
        self.path.exists()
    }

    /// Current state; a missing file is the default state, a damaged one
    /// falls back to the backup copy.
    pub fn load(&self) -> State {
        for path in [self.path.clone(), self.sibling(".bak")] {
            match fs::read(&path) {
                Ok(data) => match serde_json::from_slice::<State>(&data) {
                    Ok(mut state) => {
                        state.settings.duration = clamp_duration(state.settings.duration);
                        return state;
                    }
                    Err(e) => log::warn!("{} is damaged ({e}); trying the backup", path.display()),
                },
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => log::warn!("cannot read {}: {e}", path.display()),
            }
        }
        State::default()
    }

    fn save(&self, state: &State) -> std::io::Result<()> {
        if let Some(dir) = self.path.parent() {
            fs::create_dir_all(dir)?;
        }
        let tmp = self.sibling(".tmp");
        let data = serde_json::to_vec_pretty(state).map_err(std::io::Error::other)?;
        {
            let mut f = File::create(&tmp)?;
            f.write_all(&data)?;
            f.sync_all()?; // survive power loss, not just a crash
        }
        if self.path.exists() {
            // Keep the last good copy for `load` to fall back on.
            if let Err(e) = fs::copy(&self.path, self.sibling(".bak")) {
                log::warn!("could not back up {}: {e}", self.path.display());
            }
        }
        replace(&tmp, &self.path)
    }

    /// Exclusive lock shared with every other process using this file.  Best
    /// effort: a file system that cannot lock, or a holder stuck for longer
    /// than the timeout, lets the edit go ahead rather than lose it.
    fn lock(&self) -> Option<File> {
        if let Some(dir) = self.path.parent() {
            fs::create_dir_all(dir).ok()?;
        }
        let f = OpenOptions::new().create(true).truncate(false).write(true).open(self.sibling(".lock")).ok()?;
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            match f.try_lock() {
                Ok(()) => return Some(f),
                Err(fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => {
                    log::warn!("could not lock {}: {e:?}", self.path.display());
                    return None;
                }
            }
        }
    }

    /// Load, change and save under the lock.  Saves only if something
    /// changed; returns the state as saved.
    pub fn edit(&self, change: impl FnOnce(&mut State)) -> State {
        let _lock = self.lock();
        let mut state = self.load();
        let before = state.clone();
        change(&mut state);
        if state != before
            && let Err(e) = self.save(&state)
        {
            log::warn!("could not save {}: {e}", self.path.display());
        }
        state
    }
}

/// `fs::rename` that rides out a brief Windows sharing violation (the other
/// process reading the file at that moment).
pub fn replace(src: &Path, dst: &Path) -> std::io::Result<()> {
    let mut attempt = 0;
    loop {
        match fs::rename(src, dst) {
            Err(e) if cfg!(windows) && e.kind() == std::io::ErrorKind::PermissionDenied && attempt < 10 => {
                attempt += 1;
                std::thread::sleep(Duration::from_millis(20));
            }
            other => return other,
        }
    }
}

// --- Import from the Python version -------------------------------------

fn legacy_time(iso: &str) -> i64 {
    iso.parse::<jiff::civil::DateTime>()
        .ok()
        .and_then(|dt| dt.to_zoned_datetime(jiff::tz::TimeZone::system()).ok())
        .map_or(0, |z| z.timestamp().as_second())
}

/// Sessions from the Python version's `recents.json`: list file, duration,
/// order and the image it stopped at.  Its random order came from Python's
/// shuffle and is not reproduced; the session resumes on the same image.
pub fn import_legacy(path: &Path) -> std::io::Result<Vec<Session>> {
    let data = fs::read(path)?;
    let entries: Vec<serde_json::Value> = serde_json::from_slice(&data).map_err(std::io::Error::other)?;
    // Field by field: the old app tolerated hand-edited files, so one bad
    // field drops that field, not the session.
    Ok(entries
        .iter()
        .filter_map(|v| {
            let path = v.get("path")?.as_str().filter(|p| !p.is_empty())?;
            let text = |k: &str| v.get(k).and_then(|x| x.as_str()).filter(|x| !x.is_empty());
            let count = |k: &str| v.get(k).and_then(serde_json::Value::as_u64).and_then(|n| usize::try_from(n).ok());
            let sort = match text("sort") {
                Some("name") => Sort::Name,
                Some("file") => Sort::Native,
                _ => Sort::Random,
            };
            let duration = v.get("duration").and_then(serde_json::Value::as_f64).unwrap_or(DEFAULT_DURATION);
            let mut s = Session::new(PathBuf::from(path), SourceKind::List, sort, duration, true);
            s.last_path = text("last_image").map(PathBuf::from);
            s.last_index = count("last_index");
            s.total = count("total");
            s.last_used = text("last_used").map_or(0, legacy_time);
            Some(s)
        })
        .collect())
}

/// Add imported sessions (newest first), keeping when each was last used.
pub fn add_imported(st: &mut State, sessions: Vec<Session>) {
    for s in sessions.into_iter().rev() {
        let last_used = s.last_used;
        st.upsert(s);
        st.recents[0].last_used = last_used;
    }
}

/// On first run, bring over the Python version's sessions if its
/// `recents.json` is next to the program or in the working folder.
pub fn import_legacy_once(store: &Store, candidates: &[PathBuf]) -> Option<usize> {
    if store.exists() {
        return None;
    }
    let file = candidates.iter().find(|p| p.is_file())?;
    match import_legacy(file) {
        Ok(sessions) => {
            let n = sessions.len();
            store.edit(|st| add_imported(st, sessions));
            log::info!("imported {n} sessions from {}", file.display());
            Some(n)
        }
        Err(e) => {
            log::warn!("could not import {}: {e}", file.display());
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_round_trips_and_keeps_a_backup() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("cfg").join("state.json"));
        assert_eq!(store.load(), State::default());
        store.edit(|st| st.upsert(Session::new("/a", SourceKind::Folder, Sort::Name, 5.0, true)));
        store.edit(|st| st.upsert(Session::new("/b", SourceKind::List, Sort::Random, 0.01, true)));
        let st = store.load();
        assert_eq!(st.recents.len(), 2);
        assert_eq!(st.recents[0].source, "/b".into());
        assert_eq!(st.recents[0].duration, MIN_DURATION);
        // Damage the main file: the backup (previous save) is used.
        fs::write(store.path(), b"{not json").unwrap();
        assert_eq!(store.load().recents.len(), 1);
    }

    #[test]
    fn sessions_are_per_source_and_order() {
        let mut st = State::default();
        st.upsert(Session::new("/a", SourceKind::Folder, Sort::Name, 5.0, true));
        st.upsert(Session::new("/a", SourceKind::Folder, Sort::Random, 5.0, true));
        st.upsert(Session::new("/a/", SourceKind::Folder, Sort::Name, 7.0, true));
        assert_eq!(st.recents.len(), 2);
        assert_eq!(st.find(&"/a".into(), Sort::Name).unwrap().duration, 7.0);
    }

    #[test]
    fn checkpoints_keep_what_changed_elsewhere() {
        let mut st = State::default();
        let mut opened = Session::new("/a", SourceKind::Folder, Sort::Random, 30.0, true);
        opened.last_path = Some("/a/1.jpg".into());
        st.upsert(opened.clone());
        // The web view starts it over and sets its own slide time.
        let web = &mut st.recents[0];
        web.restart();
        web.duration = 5.0;
        let mut desktop = opened.clone();
        desktop.last_path = Some("/a/9.jpg".into());
        desktop.filter = 2;
        st.merge(&opened, desktop.clone());
        let s = &st.recents[0];
        assert_eq!((s.last_path.as_ref(), s.duration, s.filter), (None, 5.0, 2));
        assert_ne!(s.seed, opened.seed);
        // Same seed: the position moves, the web's slide time stays.
        let mut base = st.recents[0].clone();
        base.duration = 30.0;
        let mut moved = base.clone();
        moved.last_path = Some("/a/3.jpg".into());
        st.merge(&base, moved);
        assert_eq!((st.recents[0].last_path.as_deref(), st.recents[0].duration), (Some(Path::new("/a/3.jpg")), 5.0));
        // A phone went on from there, and is to show the desktop's place.
        st.recents[0].last_path = Some("/a/50.jpg".into());
        st.merge(&base, base.clone());
        assert_eq!(st.recents[0].last_path.as_deref(), Some(Path::new("/a/50.jpg")));
        base.last_path = Some("/a/10.jpg".into());
        st.go_on_at(&base);
        assert_eq!((st.recents[0].last_path.as_deref(), st.recents[0].duration), (Some(Path::new("/a/10.jpg")), 5.0));
        // Removed elsewhere: stays removed.
        st.remove(&"/a".into(), Sort::Random);
        st.merge(&opened, desktop);
        assert!(st.recents.is_empty());
    }

    #[test]
    fn settings_changes_leave_the_rest_alone() {
        let base = Settings::default();
        let mut now = base.clone();
        now.sort = Sort::Name;
        now.duration = 5.0;
        let mut file = base.clone();
        file.cache_mb = 999;
        file.duration = 7.0;
        file.apply_changes(&base, &now);
        assert_eq!((file.sort, file.duration, file.cache_mb, file.recursive), (Sort::Name, 5.0, 999, true));
    }

    #[test]
    fn summary_counts_from_one_and_says_what_is_left_out() {
        let mut s = Session::new("/a", SourceKind::Folder, Sort::Name, 30.0, false);
        s.last_used = 0;
        s.last_path = Some("/a/8.jpg".into());
        s.last_index = Some(7);
        s.total = Some(8);
        s.filter = 2;
        assert_eq!(s.summary(), "Name • stopped at 8/8 (100%) • 30s • Videos only • no subfolders");
        s.last_index = Some(3);
        s.total = Some(2);
        s.filter = ALL_CATEGORIES;
        s.recursive = true;
        assert_eq!(s.details(), "stopped at 2/2 (100%) • 30s");
    }

    #[test]
    fn leaving_out_subfolders_keeps_only_a_position_still_in() {
        let mut s = Session::new("/a", SourceKind::Folder, Sort::Name, 30.0, true);
        let stopped = |s: &mut Session, path: &str| {
            s.last_path = Some(path.into());
            s.last_index = Some(4);
            s.total = Some(9);
        };
        stopped(&mut s, "/a/x.jpg");
        s.set_recursive(false);
        assert_eq!((s.recursive, s.last_path.as_deref(), s.last_index, s.total), (false, Some(Path::new("/a/x.jpg")), None, None));
        s.set_recursive(true);
        stopped(&mut s, "/a/sub/y.jpg");
        s.set_recursive(false);
        assert_eq!(s.last_path, None);
        // No change, nothing forgotten.
        stopped(&mut s, "/a/sub/y.jpg");
        s.set_recursive(false);
        assert_eq!(s.last_index, Some(4));
    }

    #[test]
    fn a_slideshow_keeps_its_place_when_its_folders_change() {
        let set = |paths: &[&str]| Roots::of(paths.iter().map(PathBuf::from)).unwrap();
        let at = |source: Roots, sort, file: &str| {
            let mut s = Session::new(source, SourceKind::Folder, sort, 5.0, true);
            (s.last_path, s.last_index, s.total) = (Some(file.into()), Some(4), Some(9));
            s
        };
        let rows = |st: &State| st.recents.iter().map(|s| (s.name(), s.sort)).collect::<Vec<_>>();
        let place = |st: &State, i: usize| (st.recents[i].last_path.clone(), st.recents[i].last_index, st.recents[i].total);
        let mut st = State::default();
        st.upsert(at("/a".into(), Sort::Random, "/a/1.jpg"));
        // A folder gets another: the slideshow of its own stays.
        let mut s = st.recents[0].clone();
        s.set_folders(set(&["/a", "/b"]));
        assert_eq!((s.last_path.as_deref(), s.last_index, s.total), (Some(Path::new("/a/1.jpg")), None, None));
        st.change_folders(&"/a".into(), s.clone());
        assert_eq!(rows(&st), [("a + b".into(), Sort::Random), ("a".into(), Sort::Random)]);
        assert_eq!(place(&st, 1), (Some("/a/1.jpg".into()), Some(4), Some(9)));
        // Several get another, in all their orders.
        st.upsert(at(set(&["/a", "/b"]), Sort::Name, "/b/2.jpg"));
        st.upsert(at(set(&["/a", "/b"]), Sort::Date, "/a/3.jpg"));
        let before = s.source.clone();
        s.set_folders(before.with(["/c".into()]));
        st.change_folders(&before, s.clone());
        let all = "a + 2 more".to_owned();
        assert_eq!(rows(&st), [(all.clone(), Sort::Random), (all.clone(), Sort::Date), (all, Sort::Name), ("a".into(), Sort::Random)]);
        assert_eq!(place(&st, 2), (Some("/b/2.jpg".into()), None, None));
        // One leaves, and with it the place that was in it.
        let before = s.source.clone();
        s.set_folders(before.without(Path::new("/b")).unwrap());
        st.change_folders(&before, s.clone());
        assert_eq!((place(&st, 1).0, place(&st, 2).0), (Some("/a/3.jpg".into()), None));
        // Down to one that has a slideshow already: that one, from here.
        s.set_folders("/a".into());
        s.last_path = Some("/a/7.jpg".into());
        st.change_folders(&set(&["/a", "/c"]), s);
        assert_eq!(rows(&st), [("a".into(), Sort::Random), ("a".into(), Sort::Date), ("a".into(), Sort::Name)]);
        assert_eq!(place(&st, 0).0.as_deref(), Some(Path::new("/a/7.jpg")));
    }

    #[test]
    fn touching_a_session_makes_it_the_most_recent() {
        let mut st = State::default();
        for p in ["/a", "/b", "/c"] {
            st.upsert(Session::new(p, SourceKind::Folder, Sort::Name, 5.0, true));
        }
        st.recents[2].last_used = 0;
        st.touch(&"/a".into(), Sort::Name).unwrap().last_index = Some(3);
        let order: Vec<_> = st.recents.iter().map(|s| s.source.to_text()).collect();
        assert_eq!(order, ["/a", "/c", "/b"]);
        assert_eq!(st.recents[0].last_index, Some(3));
        assert!(st.recents[0].last_used > 0);
        assert!(st.touch(&"/a".into(), Sort::Random).is_none());
    }

    #[test]
    fn imports_python_recents() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("recents.json");
        fs::write(
            &legacy,
            r#"[{"path": "C:\\lists\\a.txt", "last_used": "2025-01-02T03:04:05", "duration": 7.5,
                 "sort": "file", "seed": 3, "last_image": "C:\\p\\x.jpg", "last_index": 41, "total": 100},
                {"path": "/b.txt", "sort": "bogus", "duration": "x"},
                {"nonsense": true}]"#,
        )
        .unwrap();
        let store = Store::new(dir.path().join("new").join("state.json"));
        assert_eq!(import_legacy_once(&store, std::slice::from_ref(&legacy)), Some(2));
        let st = store.load();
        let a = &st.recents[0];
        assert_eq!(a.kind, SourceKind::List);
        assert_eq!(a.sort, Sort::Native);
        assert_eq!(a.duration, 7.5);
        assert_eq!(a.last_index, Some(41));
        assert!(a.last_used > 0);
        assert_eq!(st.recents[1].sort, Sort::Random);
        // Only ever once.
        assert_eq!(import_legacy_once(&store, &[legacy]), None);
    }

    #[test]
    fn text_helpers() {
        assert_eq!(group(1_500_000), "1,500,000");
        assert_eq!(group(999), "999");
        assert_eq!(trim_float(30.0), "30");
        assert_eq!(trim_float(0.5), "0.5");
        assert_eq!(format_ago(100, 130), "just now");
        assert_eq!(format_ago(100, 100 + 7200), "2h ago");
    }

    #[test]
    fn duration_steps_grow_with_the_duration() {
        assert_eq!(step_duration(5.0, 1), 6.0);
        assert_eq!(step_duration(5.0, -1), 4.0);
        assert_eq!(step_duration(30.0, 1), 45.0);
        assert_eq!(step_duration(1.0, -1), 0.5);
        // Off the ladder: to the nearest stop that way.
        assert_eq!(step_duration(7.3, 1), 8.0);
        assert_eq!(step_duration(7.3, -1), 7.0);
        assert_eq!(step_duration(5.0, 3), 8.0);
        // The ends hold, and a shorter time from the command line stays.
        assert_eq!(step_duration(5.0, -20), 0.5);
        assert_eq!(step_duration(3600.0, 1), 3600.0);
        assert_eq!(step_duration(0.2, -1), 0.2);
        assert_eq!(step_duration(0.2, 1), 0.5);
    }
}
