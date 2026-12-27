//! What paths given at once play: picked or dropped together, named on the
//! command line, or handed over by launches of the program (see `handoff`).
//! One slideshow, of all the folders among them, and a note about what it
//! leaves out.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use super::source::{self, Target};
use crate::drives::{ANSWER, Answers, ask};
use crate::roots::{Roots, in_short, name_of};
use crate::store::SourceKind;

/// One slideshow that paths given at once could play, and those of them it
/// takes in.
struct Choice {
    target: Target,
    paths: Vec<PathBuf>,
}

/// What `paths` could play, the best first: all the folders among them
/// together, from a picture given that lies in one, then each other file or
/// list.  And those that cannot play, with why.  What they are is known in
/// time to look inside them by `deadline` (see `playing`).
fn choices(paths: &[PathBuf], deadline: Instant) -> (Vec<Choice>, Vec<(PathBuf, String)>) {
    let (mut folders, mut others, mut cannot) = (Vec::new(), Vec::new(), Vec::new());
    for (path, what) in paths.iter().zip(source::classify_all(paths, deadline - ANSWER)) {
        match what {
            Ok(target) => {
                let list = if target.is_folder() { &mut folders } else { &mut others };
                list.push(Choice { target, paths: vec![path.clone()] });
            }
            Err(why) => cannot.push((path.clone(), why)),
        }
    }
    if let Some(all) = Roots::of(folders.iter().flat_map(|c| c.target.source.iter().cloned())) {
        let (inside, rest): (Vec<_>, _) =
            others.into_iter().partition(|c| c.target.start_file.as_ref().is_some_and(|f| all.holding(f, false).next().is_some()));
        let start_file = inside.first().and_then(|c| c.target.start_file.clone());
        let paths = folders.into_iter().chain(inside).flat_map(|c| c.paths).collect();
        others = rest;
        others.insert(0, Choice { target: Target { source: all, kind: SourceKind::Folder, start_file }, paths });
    }
    (others, cannot)
}

/// Whether each of `choices` is known by `deadline` to play (see
/// `source::plays`): looked into at once, so that one whose drive does not
/// answer holds up no other.
fn playing(choices: &[Choice], deadline: Instant) -> Answers<bool> {
    ask(choices.iter().map(|c| {
        let target = c.target.clone();
        move || source::plays(&target, deadline)
    }))
}

/// The first of `choices` known by `deadline` to play.
fn first_playing(choices: &[Choice], deadline: Instant) -> Option<usize> {
    let mut known = vec![None; choices.len()];
    for (i, plays) in playing(choices, deadline).by(deadline) {
        known[i] = Some(plays);
        // Those before it do not, for sure: no need to know the others.
        if let Some(at) = known.iter().position(|k| *k != Some(false)).filter(|&at| known[at].is_some()) {
            return Some(at);
        }
    }
    known.iter().position(|k| *k == Some(true))
}

/// The folders among `paths`, and the names of the rest.
pub(super) fn folders(paths: &[PathBuf]) -> (Vec<PathBuf>, Vec<String>) {
    let (mut folders, mut others) = (Vec::new(), Vec::new());
    for (path, what) in paths.iter().zip(source::classify_all(paths, Instant::now() + source::AVAILABLE_WAIT)) {
        match what {
            Ok(t) if t.is_folder() => folders.extend_from_slice(&t.source),
            _ => others.push(name_of(path)),
        }
    }
    (folders, others)
}

/// Of paths given at once, the names of those that did not open.
#[derive(Default)]
struct Left {
    /// They cannot play, or hold nothing to.
    cannot: Vec<String>,
    /// They play, but another did.
    others: Vec<String>,
}

impl Left {
    fn len(&self) -> usize {
        self.cannot.len() + self.others.len()
    }

    /// What the window says about them.
    fn note(&self) -> Option<String> {
        let mut said = Vec::new();
        if !self.cannot.is_empty() {
            said.push(format!("Can't play {}", in_short(&self.cannot)));
        }
        if !self.others.is_empty() {
            said.push(format!("Not opened: {} (one slideshow at a time)", in_short(&self.others)));
        }
        (!said.is_empty()).then(|| said.join(". "))
    }
}

/// What `paths`, given at once, play: the first of their `choices` known to
/// hold something to play (see `source::plays`), else the first that opens
/// at all, with a note about those left out.  Failing that, why the first
/// cannot.
pub fn first_playable(paths: &[PathBuf]) -> Result<(Target, Option<String>), String> {
    // Looking at them, and inside lists and folders, takes no longer than
    // this in all.
    let deadline = Instant::now() + source::AVAILABLE_WAIT;
    let (mut choices, cannot) = choices(paths, deadline);
    let plays = if choices.len() == 1 { Some(0) } else { first_playing(&choices, deadline) };
    if choices.is_empty() {
        return Err(cannot.into_iter().next().map_or_else(|| "Nothing to open".into(), |(_, why)| why));
    }
    let chosen = choices.remove(plays.unwrap_or(0));
    let mut left = Left { cannot: cannot.iter().map(|(path, _)| name_of(path)).collect(), others: Vec::new() };
    for (i, c) in choices.iter().enumerate() {
        // Another picture of its folder plays with it.
        if c.target.source.same(&chosen.target.source) {
            continue;
        }
        // Those before it were looked into, and all were if none plays.
        let list = if plays.is_none_or(|at| i < at) { &mut left.cannot } else { &mut left.others };
        list.extend(c.paths.iter().map(|p| name_of(p)));
    }
    Ok((chosen.target, left.note()))
}

/// Launches this close together are one gesture: Explorer starts one for
/// each of several selected files at once, while a user opening something
/// else takes longer.
const BURST: Duration = Duration::from_millis(500);

/// Opens that came within BURST of each other (see `handoff`): the
/// window's own launch and the launches Explorer started with it, or
/// launches handed over later.  Between them they play one slideshow, of
/// the first of their paths that plays.
pub(super) struct Burst {
    /// When its latest launch came.
    last: Instant,
    /// Its paths so far, made absolute.
    paths: Vec<PathBuf>,
    /// Whether one of them plays, and so opened or was on screen already;
    /// None until the window's own are looked at.
    plays: Option<bool>,
    left: Left,
    /// How paths are matched: as sessions are (`path_key`), so letter case
    /// does not count on Windows.
    key: fn(&str) -> String,
}

/// What a launch's paths handed over do (see `Burst::arrive`).
pub(super) struct Arrived {
    /// The slideshow to play instead of the one on screen.
    pub open: Option<Target>,
    /// What to say about those that did not open.
    pub note: Option<String>,
}

impl Burst {
    /// The window's own launch: `paths`, at `started`.
    pub fn new(started: Instant, paths: &[PathBuf]) -> Burst {
        let paths = paths.iter().map(|p| std::path::absolute(p).unwrap_or_else(|_| p.clone())).collect();
        Burst { last: started, paths, plays: None, left: Left::default(), key: crate::collection::path_key }
    }

    fn keys(&self, paths: &[PathBuf]) -> Vec<String> {
        paths.iter().map(|p| (self.key)(&p.to_string_lossy())).collect()
    }

    /// A launch's `paths`, handed over at `at`, while `on_screen` is what
    /// plays on screen (None: the start screen).  After a pause, it is the
    /// user opening something again: as a launch of its own would, the first
    /// of what they could play (see `choices`) that plays opens, unless it
    /// is on screen already.  Within a burst, only the first that plays
    /// opens, so the window changes once at most: Explorer's several
    /// selected files make one slideshow.  A path again, or of the slideshow
    /// on screen, changes nothing; the note names those that cannot play,
    /// and those that play but did not open.
    pub fn arrive(&mut self, at: Instant, paths: Vec<PathBuf>, on_screen: Option<&Roots>) -> Arrived {
        if at.saturating_duration_since(self.last) > BURST {
            *self = Burst { last: at, paths: Vec::new(), plays: Some(false), left: Left::default(), key: self.key };
        }
        self.last = self.last.max(at);
        // Looking at them, and inside lists and folders, takes no longer than
        // this in all.
        let deadline = Instant::now() + source::AVAILABLE_WAIT;
        let own = self.paths.clone();
        let own = move || playing(&choices(&own, deadline).0, deadline).by(deadline).any(|(_, plays)| plays);
        let own = ask(self.plays.is_none().then_some(own));
        let mut screen = on_screen.map(|s| self.keys(s));
        let (mut open, noted) = (None, self.left.len());
        let (before, mut seen) = (self.paths.len(), self.keys(&self.paths));
        for (key, path) in self.keys(&paths).into_iter().zip(paths) {
            if !seen.contains(&key) {
                seen.push(key);
                self.paths.push(path);
            }
        }
        let (choices, cannot) = choices(&self.paths[before..], deadline);
        self.left.cannot.extend(cannot.iter().map(|(path, _)| name_of(path)));
        let mut known = vec![false; choices.len()];
        playing(&choices, deadline).by(deadline).for_each(|(i, plays)| known[i] = plays);
        let mut plays = self.plays.unwrap_or_else(|| own.by(deadline).any(|(_, plays)| plays));
        for (Choice { target, paths }, known) in choices.into_iter().zip(known) {
            let names = paths.iter().map(|p| name_of(p));
            if !known {
                self.left.cannot.extend(names);
                continue;
            }
            let source = self.keys(&target.source);
            // A picture on its own is of the slideshow on screen if its
            // folder is one of those playing.
            let one = target.start_file.is_some() && names.len() == 1;
            if screen.as_ref().is_some_and(|on| *on == source || one && source.iter().all(|folder| on.contains(folder))) {
                plays = true;
            } else if !plays {
                plays = true;
                screen = Some(source);
                open = Some(target);
            } else {
                self.left.others.extend(names);
            }
        }
        self.plays = Some(plays);
        let note = if self.left.len() > noted { self.left.note() } else { None };
        Arrived { open, note }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            let (open, note) = self.arrive_on(b, ms, names, on_screen.map(|n| self.at(n).into()));
            (open.map(|s| s.listed(", ").into()), note)
        }

        fn arrive_on(&self, b: &mut Burst, ms: u64, names: &[&str], on_screen: Option<Roots>) -> (Option<Roots>, Option<String>) {
            let paths = names.iter().map(|n| self.at(n)).collect();
            let a = b.arrive(self.start + Duration::from_millis(ms), paths, on_screen.as_ref());
            (a.open.map(|t| t.source), a.note)
        }
    }

    /// Nothing says what is in it: a list that cannot be read to its end.
    #[cfg(unix)]
    #[test]
    fn one_that_does_not_answer_holds_up_no_other() {
        let h = Handing::new();
        assert!(std::process::Command::new("mkfifo").arg(h.at("silent.txt")).status().unwrap().success());
        let paths = ["silent.txt", "photos.txt"].map(|n| h.at(n));
        let (t, note) = first_playable(&paths).unwrap();
        assert_eq!((&t.source[0], note), (&h.at("photos.txt"), Some("Can't play silent.txt".into())));
        // Nor handed over, or as the window's own.
        let mut b = h.burst(&["silent.txt"]);
        assert_eq!(h.arrive(&mut b, 100, &["silent.txt", "photos.txt"], None).0, Some(h.at("photos.txt")));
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

    /// Folders given together are one slideshow, however they are given.
    #[test]
    fn several_folders_play_together() {
        let h = Handing::new();
        let set = |names: &[&str]| Roots::of(names.iter().map(|n| h.at(n)));
        let first = |names: &[&str]| {
            let paths: Vec<PathBuf> = names.iter().map(|n| h.at(n)).collect();
            first_playable(&paths).map(|(t, note)| (Some(t.source), t.start_file, note)).unwrap()
        };
        assert_eq!(first(&["y", "x"]), (set(&["x", "y"]), None, None));
        // Those with nothing in them yet too.
        assert_eq!(first(&["y", "empty"]), (set(&["empty", "y"]), None, None));
        // A picture in one is where it starts; others are left out.
        let note = "Can't play notes.docx. Not opened: b.jpg and photos.txt (one slideshow at a time)";
        assert_eq!(
            first(&["b.jpg", "x", "notes.docx", "y/d.png", "y", "photos.txt"]),
            (set(&["x", "y"]), Some(h.at("y/d.png")), Some(note.into()))
        );
        // Folders with nothing to play give way to what has.
        assert_eq!(first(&["empty", "photos.txt"]), (set(&["photos.txt"]), None, Some("Can't play empty".into())));
        // Handed over: they are on screen already, or open.
        let mut b = h.burst(&["x", "y"]);
        assert_eq!(h.arrive_on(&mut b, 100, &["y", "x"], set(&["x", "y"])), (None, None));
        assert_eq!(h.arrive_on(&mut b, 1000, &["y", "x"], set(&["x", "y"])), (None, None));
        assert_eq!(h.arrive_on(&mut b, 2000, &["y", "x"], set(&["x"])), (set(&["x", "y"]), None));
        // So is a picture in one of them; not one of them by itself.
        assert_eq!(h.arrive_on(&mut b, 2100, &["x/c.png"], set(&["x", "y"])), (None, None));
        assert_eq!(h.arrive_on(&mut b, 3000, &["y/d.png"], set(&["x", "y"])), (None, None));
        assert_eq!(h.arrive_on(&mut b, 4000, &["y"], set(&["x", "y"])), (set(&["y"]), None));
    }
}
