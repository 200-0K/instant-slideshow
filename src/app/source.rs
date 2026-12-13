//! Opening what the user picked: a folder, a list file, or one media file
//! (whose folder becomes the slideshow, starting at that file).

use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use crate::collection::listfile::{self, ListRead};
use crate::collection::scan::{self, Inbox, Scan, ScanOptions};
use crate::collection::{Collection, Sort};
use crate::media::format::Format;
use crate::media::loader::Wake;
use crate::store::{Session, Settings, SourceKind, State};

/// How long opening a remembered session waits to learn whether its
/// folder or list is there.
const AVAILABLE_WAIT: Duration = Duration::from_millis(1500);

/// A folder or list to play, and the file to start at, if any.
pub struct Target {
    pub source: PathBuf,
    pub kind: SourceKind,
    pub start_file: Option<PathBuf>,
}

/// Work out what `path` is: for a Windows shortcut, what it points to.
pub fn classify(path: &Path) -> Result<Target, String> {
    #[cfg(windows)]
    let path = &shortcut_target(path).unwrap_or_else(|| path.to_path_buf());
    let path = lexical(&std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()));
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

/// The file or folder a shortcut (.lnk) points to; None if `path` is not
/// one, or it points to something that is not a file (a printer, say).
/// Explorer hands over the shortcut itself when one is dropped.
#[cfg(windows)]
fn shortcut_target(path: &Path) -> Option<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize, IPersistFile, STGM_READ,
    };
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
    use windows::core::{Interface, PCWSTR};

    if !path.extension().is_some_and(|e| e.eq_ignore_ascii_case("lnk")) {
        return None;
    }
    let link: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut target = vec![0u16; 32768];
    // The window's thread has COM already (winit sets it up for drops):
    // this only counts one more user, undone below.  Before the window
    // exists, it sets COM up for the call.
    let com = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok();
    let read = (|| unsafe {
        let shell: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        shell.cast::<IPersistFile>()?.Load(PCWSTR(link.as_ptr()), STGM_READ)?;
        shell.GetPath(&mut target, std::ptr::null_mut(), 0)
    })();
    if com {
        unsafe { CoUninitialize() };
    }
    read.ok()?;
    let len = target.iter().position(|&c| c == 0)?;
    (len > 0).then(|| PathBuf::from(OsString::from_wide(&target[..len])))
}

/// `path` with "." and ".." worked out from the text, as `absolute` does
/// on Windows but not elsewhere: "Trip/.." is the session of the folder
/// above Trip.  Symbolic links stay, so a folder opened through one keeps
/// its sessions.
fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    out
}

/// Why `path` cannot be opened, if it cannot: a folder or list deleted,
/// moved or on a drive that is not connected.  A network drive that does
/// not answer at once gets the benefit of the doubt (the scan reports what
/// it finds), so the window never waits on it for long.
pub fn unavailable(path: &Path) -> Option<String> {
    let (tx, rx) = std::sync::mpsc::channel();
    let p = path.to_path_buf();
    let check = move || {
        let _ = tx.send(std::fs::metadata(&p).map(|_| ()));
    };
    std::thread::Builder::new().name("check".into()).spawn(check).ok()?;
    match rx.recv_timeout(AVAILABLE_WAIT) {
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => {
            Some(format!("{} is not available: it was moved or deleted, or its drive is not connected.", path.display()))
        }
        Ok(Err(e)) => Some(format!("Cannot open {}: {e}", path.display())),
        _ => None,
    }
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
/// one, with `s`'s slide time, filter and choice of subfolders, and so its
/// count too: the same files, in another order.
pub fn reorder(s: &Session, at: Option<PathBuf>, state: &State, sort: Sort) -> Session {
    let target = Target { source: s.source.clone(), kind: s.kind, start_file: at };
    let mut r = session_for(&target, state, sort);
    r.duration = s.duration;
    r.filter = s.filter;
    r.recursive = s.recursive;
    r.total = s.total;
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
            (coll, None, Some(listfile::read_list(session.source.clone(), session.sort, feed)))
        }
    };
    let start = session.last_path.as_deref().filter(|p| p.is_file()).and_then(|p| coll.preregister(p));
    Source { coll, inbox, _scan: scan, _list: list, start }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dots_in_paths_are_worked_out() {
        assert_eq!(lexical(Path::new("/a/b/../c/./d")), PathBuf::from("/a/c/d"));
        assert_eq!(lexical(Path::new("/a/..")), PathBuf::from("/"));
        assert_eq!(lexical(Path::new("/..")), PathBuf::from("/"));
    }

    #[cfg(windows)]
    #[test]
    fn a_shortcut_opens_what_it_points_to() {
        use std::os::windows::ffi::OsStrExt;
        use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, IPersistFile};
        use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
        use windows::core::{Interface, PCWSTR};

        let dir = tempfile::tempdir().unwrap();
        let photos = dir.path().join("Photos");
        std::fs::create_dir(&photos).unwrap();
        let lnk = dir.path().join("Photos.lnk");
        let wide = |p: &Path| p.as_os_str().encode_wide().chain([0]).collect::<Vec<u16>>();
        let (to, at) = (wide(&photos), wide(&lnk));
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let shell: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).unwrap();
            shell.SetPath(PCWSTR(to.as_ptr())).unwrap();
            shell.cast::<IPersistFile>().unwrap().Save(PCWSTR(at.as_ptr()), true).unwrap();
        }
        let t = classify(&lnk).unwrap();
        // The temporary folder may be spelled in 8.3 names, the target not.
        assert_eq!(t.source.canonicalize().unwrap(), photos.canonicalize().unwrap());
        assert_eq!(t.kind, SourceKind::Folder);
        // Not a shortcut: left as it is.
        assert_eq!(shortcut_target(&dir.path().join("Photos")), None);
    }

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
        random.total = Some(40);
        let at = PathBuf::from("/pics/b.mp4");
        let s = reorder(&random, Some(at.clone()), &state, Sort::Name);
        assert_eq!((s.sort, s.seed, s.last_path.as_ref(), s.last_index), (Sort::Name, name.seed, Some(&at), None));
        assert_eq!((s.duration, s.filter, s.recursive, s.total), (3.0, 2, false, Some(40)));
        // No session in that order yet: a new one.
        assert_eq!(reorder(&random, None, &state, Sort::Date).sort, Sort::Date);
    }
}
