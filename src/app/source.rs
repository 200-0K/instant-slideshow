//! Opening what the user picked: a folder, a list file, or one media file
//! (whose folder becomes the slideshow, starting at that file).

use std::path::{Path, PathBuf};

use crate::collection::listfile::{self, ListRead};
use crate::collection::scan::{self, Inbox, Scan, ScanOptions};
use crate::collection::{Collection, Sort};
use crate::media::format::Format;
use crate::media::loader::Wake;
use crate::store::{Session, Settings, SourceKind, State};

/// A folder or list to play, and the file to start at, if any.
pub struct Target {
    pub source: PathBuf,
    pub kind: SourceKind,
    pub start_file: Option<PathBuf>,
}

/// Work out what `path` is.
pub fn classify(path: &Path) -> Result<Target, String> {
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let meta = std::fs::metadata(&path).map_err(|e| format!("Cannot open {}: {e}", path.display()))?;
    if meta.is_dir() {
        return Ok(Target { source: path, kind: SourceKind::Folder, start_file: None });
    }
    let name = path.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    if name.ends_with(".txt") || name.ends_with(".m3u") || name.ends_with(".m3u8") {
        return Ok(Target { source: path, kind: SourceKind::List, start_file: None });
    }
    if Format::from_name(&name).is_none() {
        return Err(format!("{} is not an image, a video, or a list of files", path.display()));
    }
    let folder = path.parent().ok_or("the file has no folder")?.to_path_buf();
    Ok(Target { source: folder, kind: SourceKind::Folder, start_file: Some(path) })
}

/// The session to play `target` with in `sort`: the remembered one for
/// that source and order, or a new one with the default settings.
pub fn session_for(target: &Target, state: &State, sort: Sort) -> Session {
    let key = crate::collection::path_key(&target.source.to_string_lossy());
    let found = state
        .recents
        .iter()
        .find(|s| s.sort == sort && s.kind == target.kind && crate::collection::path_key(&s.source.to_string_lossy()) == key);
    let st = &state.settings;
    let mut s = found.cloned().unwrap_or_else(|| Session::new(target.source.clone(), target.kind, sort, st.duration, st.recursive));
    if let Some(file) = &target.start_file {
        s.last_path = Some(file.clone());
        s.last_index = None;
    }
    s
}

/// The session a folder or file opened by the user plays (picked, dropped
/// or named on the command line): the one remembered for that source in
/// `sort`, or by default the start screen's order, with the start
/// screen's slide time and choice of subfolders.  A recent slideshow
/// continued from the start screen keeps its own.
pub fn open_session(target: &Target, state: &State, sort: Option<Sort>) -> Session {
    let st = &state.settings;
    let mut s = session_for(target, state, sort.unwrap_or(st.sort));
    s.duration = st.duration;
    s.set_recursive(st.recursive);
    s
}

/// `s` played in another order from the file `at`: the session remembered
/// for that order (so a random order is the same one as before), or a new
/// one, with `s`'s slide time, filter and choice of subfolders.
pub fn reorder(s: &Session, at: Option<PathBuf>, state: &State, sort: Sort) -> Session {
    let target = Target { source: s.source.clone(), kind: s.kind, start_file: at };
    let mut r = session_for(&target, state, sort);
    r.duration = s.duration;
    r.filter = s.filter;
    r.recursive = s.recursive;
    r
}

/// A source being read: the collection fills in as messages arrive.
pub struct Source {
    pub coll: Collection,
    pub inbox: Inbox,
    _scan: Option<Scan>,
    _list: Option<ListRead>,
    /// The file the session resumes at (or the user opened), shown at once.
    pub start: Option<u32>,
}

pub fn open(session: &Session, settings: &Settings, wake: Wake) -> Source {
    let (feed, inbox) = scan::channel(wake);
    let (mut coll, scan, list) = match session.kind {
        SourceKind::Folder => {
            let (coll, root) = Collection::for_folder(&session.source.to_string_lossy(), session.sort, session.seed);
            let mut opts = ScanOptions::new(session.sort, session.recursive);
            opts.include_hidden = settings.include_hidden;
            opts.include_cloud = settings.include_cloud_files;
            let scan = scan::scan_folder(&session.source, root, coll.dir_ids(), opts, feed);
            (coll, Some(scan), None)
        }
        SourceKind::List => {
            let coll = Collection::for_list(session.sort, session.seed);
            (coll, None, Some(listfile::read_list(session.source.clone(), feed)))
        }
    };
    let start = session.last_path.as_deref().filter(|p| p.is_file()).and_then(|p| coll.preregister(p));
    Source { coll, inbox, _scan: scan, _list: list, start }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(sort: Sort, duration: f64, recursive: bool) -> Session {
        Session::new("/pics".into(), SourceKind::Folder, sort, duration, recursive)
    }

    #[test]
    fn opening_uses_the_start_screen_settings() {
        let mut state = State::default();
        let random = folder(Sort::Random, 5.0, false);
        state.recents.push(random.clone());
        let target = Target { source: "/pics/".into(), kind: SourceKind::Folder, start_file: None };
        // The remembered session in the chosen order, played as the start
        // screen says.
        let s = open_session(&target, &state, None);
        assert_eq!((s.sort, s.seed, s.duration, s.recursive), (Sort::Random, random.seed, 30.0, true));
        state.settings.sort = Sort::Name;
        state.settings.recursive = false;
        let s = open_session(&target, &state, None);
        assert_eq!((s.sort, s.recursive), (Sort::Name, false));
        assert_eq!(open_session(&target, &state, Some(Sort::Date)).sort, Sort::Date);
    }

    #[test]
    fn reordering_stays_on_the_picture_and_keeps_how_it_plays() {
        let mut state = State::default();
        let name = folder(Sort::Name, 9.0, true);
        state.recents.push(name.clone());
        let mut random = folder(Sort::Random, 3.0, false);
        random.filter = 2;
        let at = PathBuf::from("/pics/b.mp4");
        let s = reorder(&random, Some(at.clone()), &state, Sort::Name);
        assert_eq!((s.sort, s.seed, s.last_path.as_ref(), s.last_index), (Sort::Name, name.seed, Some(&at), None));
        assert_eq!((s.duration, s.filter, s.recursive), (3.0, 2, false));
        // No session in that order yet: a new one.
        assert_eq!(reorder(&random, None, &state, Sort::Date).sort, Sort::Date);
    }
}
