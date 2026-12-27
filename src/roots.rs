//! What a slideshow plays: one folder, several folders, or one list file.

use std::collections::HashSet;
use std::ops::Deref;
use std::path::{Component, MAIN_SEPARATOR_STR, Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::collection::{natural, path_key};

/// A slideshow's folders, wherever they are, or its one list file.  At
/// least one, each once, in the order they play by name: the same folders
/// are the same slideshow, whatever order they were picked in.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Roots(Vec<PathBuf>);

/// Between several folders in `Roots::text`: the one character no path has
/// on any system.
const BETWEEN: char = '\0';

impl Roots {
    /// The folders `paths`; None without any.
    pub fn of(paths: impl IntoIterator<Item = PathBuf>) -> Option<Roots> {
        let mut seen = HashSet::new();
        let keyed = paths.into_iter().map(|path| (key_of(&path), path));
        let mut keyed: Vec<(String, PathBuf)> = keyed.filter(|(key, _)| seen.insert(key.clone())).collect();
        // By what they are matched by, so that no spelling of a folder
        // moves it.
        keyed.sort_by(|(a, _), (b, _)| natural::compare(a, b));
        (!keyed.is_empty()).then(|| Roots(keyed.into_iter().map(|(_, path)| path).collect()))
    }

    /// These and `more`.
    pub fn with(&self, more: impl IntoIterator<Item = PathBuf>) -> Roots {
        Roots::of(self.0.iter().cloned().chain(more)).unwrap_or_else(|| self.clone())
    }

    /// These but `root`; None if that leaves none.
    pub fn without(&self, root: &Path) -> Option<Roots> {
        let key = key_of(root);
        Roots::of(self.0.iter().filter(|r| key_of(r) != key).cloned())
    }

    /// What tells them from others: the same for the same folders, however
    /// each is spelled (see `path_key`).
    pub fn key(&self) -> String {
        Roots::key_of_text(&self.to_text())
    }

    /// The `key` of the folders whose text this is (see `to_text`), without
    /// making anything of a text that may be of none.
    pub fn key_of_text(text: &str) -> String {
        let keys: Vec<String> = text.split(BETWEEN).map(path_key).collect();
        keys.join(&BETWEEN.to_string())
    }

    pub fn same(&self, other: &Roots) -> bool {
        self.0.len() == other.0.len() && self.0.iter().zip(&other.0).all(|(a, b)| a == b || key_of(a) == key_of(b))
    }

    /// Those that hold the file `path`: in a subfolder too, if `deep`.
    pub fn holding<'a>(&'a self, path: &Path, deep: bool) -> impl Iterator<Item = &'a PathBuf> {
        let folder = path.parent().map(key_of);
        self.0.iter().filter(move |root| {
            let Some(folder) = &folder else { return false };
            let root = key_of(root);
            // A drive's root ends in its separator already.
            let inside = |rest: &str| rest.is_empty() || deep && (rest.starts_with('/') || root.ends_with('/'));
            folder.strip_prefix(&root).is_some_and(inside)
        })
    }

    /// The folders on the way to the file `path`, for the eye: from the one
    /// of these that holds it down to its own ("Travel", "Rome"), or for a
    /// file of a list, all of them.  Where another of these has the same
    /// name, it starts further up, where they differ.
    pub fn way_to(&self, path: &Path) -> Vec<String> {
        let mut way = path.parent().map(steps).unwrap_or_default();
        if let Some(root) = self.holding(path, true).next() {
            let root_steps = steps(root);
            let n = root_steps.len();
            let others: Vec<_> = self.0.iter().filter(|r| *r != root).map(|r| steps(r)).collect();
            let apart = |k: &usize| !others.iter().any(|other| other.ends_with(&root_steps[n - k..]));
            way.drain(..n - (1..n).find(apart).unwrap_or(n));
        }
        // The top of a Unix system needs no word, but on its own.
        if way.len() > 1 && way[0] == MAIN_SEPARATOR_STR {
            way.remove(0);
        }
        way
    }

    /// All of them as one text, which `from_text` reads: how they are saved
    /// and named in the web view's addresses.  One path is its own text, as
    /// saved by the versions that knew only one; they cannot play several,
    /// but keep them, as a path they do not find.
    fn text(&self) -> PathBuf {
        let mut text = self.0[0].clone().into_os_string();
        for root in &self.0[1..] {
            text.push(BETWEEN.to_string());
            text.push(root);
        }
        text.into()
    }

    pub fn to_text(&self) -> String {
        self.text().to_string_lossy().into_owned()
    }

    pub fn from_text(text: &str) -> Roots {
        let several = text.split(BETWEEN).filter(|p| !p.is_empty()).map(PathBuf::from);
        Roots::of(several).unwrap_or_else(|| PathBuf::from(text).into())
    }

    /// "Travel", "Travel + Camera", "Travel + 2 more".
    pub fn name(&self) -> String {
        match &self.0[..] {
            [a, b] => format!("{} + {}", name_of(a), name_of(b)),
            [a, more @ ..] if !more.is_empty() => format!("{} + {} more", name_of(a), more.len()),
            all => name_of(&all[0]),
        }
    }

    /// Their paths, with `between` them.
    pub fn listed(&self, between: &str) -> String {
        let paths: Vec<String> = self.0.iter().map(|r| r.display().to_string()).collect();
        paths.join(between)
    }
}

fn key_of(path: &Path) -> String {
    path_key(&path.to_string_lossy())
}

/// The folders that `path` names, from the drive.
fn steps(path: &Path) -> Vec<String> {
    let mut steps = Vec::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            // Of a drive: said with its letter.
            Component::RootDir if !steps.is_empty() => {}
            c => steps.push(c.as_os_str().to_string_lossy().into_owned()),
        }
    }
    steps
}

/// What a folder or list is called: its name, or all of its path for a
/// drive.
pub fn name_of(path: &Path) -> String {
    path.file_name().map_or_else(|| path.to_string_lossy(), |n| n.to_string_lossy()).into_owned()
}

/// Names for a note: the first three, and how many more.
pub fn in_short(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [one] => one.clone(),
        [first @ .., last] if names.len() <= 3 => format!("{} and {last}", first.join(", ")),
        _ => format!("{} and {} more", names[..3].join(", "), names.len() - 3),
    }
}

impl Deref for Roots {
    type Target = [PathBuf];

    fn deref(&self) -> &[PathBuf] {
        &self.0
    }
}

impl From<PathBuf> for Roots {
    fn from(path: PathBuf) -> Roots {
        Roots(vec![path])
    }
}

impl From<&Path> for Roots {
    fn from(path: &Path) -> Roots {
        path.to_path_buf().into()
    }
}

impl From<&str> for Roots {
    fn from(path: &str) -> Roots {
        PathBuf::from(path).into()
    }
}

impl Serialize for Roots {
    fn serialize<S: Serializer>(&self, to: S) -> Result<S::Ok, S::Error> {
        self.text().serialize(to)
    }
}

impl<'de> Deserialize<'de> for Roots {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Roots, D::Error> {
        String::deserialize(from).map(|text| Roots::from_text(&text))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roots(paths: &[&str]) -> Roots {
        Roots::of(paths.iter().map(PathBuf::from)).unwrap()
    }

    #[test]
    fn the_same_folders_are_the_same_slideshow() {
        let a = roots(&["/p/Trip 10", "/p/Trip 2", "/q"]);
        assert_eq!(a.listed(", "), "/p/Trip 2, /p/Trip 10, /q");
        assert!(a.same(&roots(&["/q/", "/p/Trip 2", "/p/Trip 10", "/p/Trip 2/"])));
        assert_eq!(a.key(), roots(&["/q", "/p/Trip 10/", "/p/Trip 2"]).key());
        assert!(!a.same(&roots(&["/q", "/p/Trip 2"])));
        assert!(!roots(&["/q"]).same(&a));
        assert_eq!(roots(&["/D/a", "/d/A"]).len(), if cfg!(windows) { 1 } else { 2 });
        assert_eq!(Roots::of([]), None);
    }

    #[test]
    fn the_way_to_a_file_starts_at_the_folder_that_plays() {
        let way = |all: &Roots, path: &str| all.way_to(Path::new(path)).join(" > ");
        let one = roots(&["/p/Travel"]);
        assert_eq!(way(&one, "/p/Travel/a.jpg"), "Travel");
        assert_eq!(way(&one, "/p/Travel/Rome/Day 1/a.jpg"), "Travel > Rome > Day 1");
        // Of two with one name, from where they differ.
        let two = roots(&["/phone/DCIM/Camera", "/backup/DCIM/Camera", "/p/Travel"]);
        assert_eq!(way(&two, "/phone/DCIM/Camera/a.jpg"), "phone > DCIM > Camera");
        assert_eq!(way(&two, "/p/Travel/Rome/a.jpg"), "Travel > Rome");
        let two = roots(&["/Camera", "/p/Camera"]);
        assert_eq!(way(&two, "/Camera/x/a.jpg"), "Camera > x");
        assert_eq!(way(&two, "/p/Camera/a.jpg"), "p > Camera");
        // One in another that plays, and all there is.
        assert_eq!(way(&roots(&["/p", "/p/Travel"]), "/p/Travel/a.jpg"), "p > Travel");
        assert_eq!(way(&roots(&["/"]), "/a.jpg"), MAIN_SEPARATOR_STR);
        // A list's file may be anywhere.
        let list = roots(&["/lists/best.txt"]);
        assert_eq!(way(&list, "/lists/./Rome/a.jpg"), "lists > Rome");
        if cfg!(windows) {
            assert_eq!(way(&roots(&["D:\\"]), "D:\\a.jpg"), "D:");
            assert_eq!(way(&roots(&["D:\\Photos"]), "D:\\Photos\\Rome\\a.jpg"), "Photos > Rome");
            assert_eq!(way(&list, "D:\\Photos\\a.jpg"), "D: > Photos");
        }
    }

    #[test]
    fn folders_come_and_go() {
        let a = Roots::from("/p").with(["/a".into(), "/p/".into()]);
        assert_eq!(a.listed(" "), "/a /p");
        let p = a.without(Path::new("/a/")).unwrap();
        assert_eq!(p, "/p".into());
        assert_eq!(p.without(Path::new("/p")), None);
    }

    /// One path is saved as it always was, so an older version reads it.
    #[test]
    fn they_are_saved_as_one_text() {
        for (r, json) in [(Roots::from("/p/Ünï 1/"), r#""/p/Ünï 1/""#), (roots(&["/q", "/p"]), r#""/p\u0000/q""#)] {
            assert_eq!(serde_json::to_string(&r).unwrap(), json);
            assert_eq!(serde_json::from_str::<Roots>(json).unwrap(), r);
            assert_eq!(Roots::from_text(&r.to_text()), r);
        }
        assert_eq!(Roots::from_text(""), "".into());
        assert_eq!(Roots::from_text("\0/a\0\0"), "/a".into());
        for r in [Roots::from("/a"), Roots::of(["/b/".into(), "/".into()]).unwrap()] {
            assert_eq!(Roots::key_of_text(&r.to_text()), r.key());
        }
    }

    #[test]
    fn names_tell_how_many() {
        assert_eq!(Roots::from("/p/Travel/").name(), "Travel");
        assert_eq!(Roots::from("/").name(), "/");
        assert_eq!(roots(&["/p/Travel", "/p/Camera"]).name(), "Camera + Travel");
        assert_eq!(roots(&["/p/Travel", "/p/Camera", "/z"]).name(), "Camera + 2 more");
    }

    #[test]
    fn a_file_is_in_the_folders_that_hold_it() {
        let r = roots(&["/p", "/p/a", "/q"]);
        let holding = |path: &str, deep| r.holding(Path::new(path), deep).map(|r| r.display().to_string()).collect::<Vec<_>>();
        assert_eq!(holding("/p/a/x.jpg", true), ["/p", "/p/a"]);
        assert_eq!(holding("/p/a/x.jpg", false), ["/p/a"]);
        assert_eq!(holding("/p/ab/x.jpg", true), ["/p"]);
        assert!(holding("/pp/x.jpg", true).is_empty());
        let all = Roots::from("/");
        assert_eq!((all.holding(Path::new("/p/x.jpg"), true).count(), all.holding(Path::new("/p/x.jpg"), false).count()), (1, 0));
        assert_eq!(all.holding(Path::new("/x.jpg"), false).count(), 1);
    }
}
