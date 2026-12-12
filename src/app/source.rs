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

/// The session to play `target` with: the remembered one for that source
/// (most recent order first), or a new one with the default settings.
pub fn session_for(target: &Target, state: &State, sort: Option<Sort>) -> Session {
    let key = crate::collection::path_key(&target.source.to_string_lossy());
    let same = |s: &&Session| crate::collection::path_key(&s.source.to_string_lossy()) == key && s.kind == target.kind;
    let found = match sort {
        Some(sort) => state.recents.iter().filter(same).find(|s| s.sort == sort),
        None => state.recents.iter().find(same),
    };
    let st = &state.settings;
    let mut s = found
        .cloned()
        .unwrap_or_else(|| Session::new(target.source.clone(), target.kind, sort.unwrap_or(st.sort), st.duration, st.recursive));
    if let Some(file) = &target.start_file {
        s.last_path = Some(file.clone());
        s.last_index = None;
    }
    s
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
            (coll, None, Some(listfile::read_list(session.source.clone(), session.sort, feed)))
        }
    };
    let start = session.last_path.as_deref().filter(|p| p.is_file()).and_then(|p| coll.preregister(p));
    Source { coll, inbox, _scan: scan, _list: list, start }
}
