//! Opening what the user picked: folders, a list file, or one media file
//! (whose folder becomes the slideshow, starting at that file).

use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use crate::collection::listfile::{self, ListRead};
use crate::collection::scan::{self, Inbox, Scan, ScanOptions};
use crate::collection::{Collection, Sort, modified_ns};
use crate::drives::{ask, within};
use crate::media::format::{ALL_CATEGORIES, Format};
use crate::media::loader::Wake;
use crate::roots::Roots;
use crate::store::{Session, Settings, SourceKind, State};

/// How long the window waits on a drive to learn what is there: whether a
/// session's folder or list and the file it starts at are, or what
/// several paths given at once hold.
pub(crate) const AVAILABLE_WAIT: Duration = Duration::from_millis(1500);

/// Folders or a list to play, and the file to start at, if any.
#[derive(Clone)]
pub struct Target {
    pub source: Roots,
    pub kind: SourceKind,
    pub start_file: Option<PathBuf>,
}

impl Target {
    /// A folder itself, not a file in it.
    pub fn is_folder(&self) -> bool {
        self.kind == SourceKind::Folder && self.start_file.is_none()
    }
}

/// The path to open for `path`: for a Windows shortcut, what it points to.
fn leads_to(path: &Path) -> PathBuf {
    #[cfg(windows)]
    if let Some(target) = shortcut_target(path) {
        return lexical(&target);
    }
    lexical(path)
}

fn is_shortcut(path: &Path) -> bool {
    cfg!(windows) && path.extension().is_some_and(|e| e.eq_ignore_ascii_case("lnk"))
}

/// What `path` is, as its drive says.
fn look_at(path: PathBuf) -> Result<Target, String> {
    let meta = std::fs::metadata(&path).map_err(|e| format!("Cannot open {}: {e}", path.display()))?;
    if meta.is_dir() { Ok(folder(path)) } else { file(path) }
}

/// What each of `paths` is.  One whose drive has not said by `deadline` is
/// what its name says: the scan tells what is there.
pub fn classify_all(paths: &[PathBuf], deadline: Instant) -> Vec<Result<Target, String>> {
    classify_by(paths, deadline, look_at)
}

fn classify_by(paths: &[PathBuf], deadline: Instant, look_at: fn(PathBuf) -> Result<Target, String>) -> Vec<Result<Target, String>> {
    // Known first: a shortcut and what it points to are often on two drives.
    let leads: Arc<[OnceLock<PathBuf>]> = paths.iter().map(|_| OnceLock::new()).collect();
    let asks = paths.iter().cloned().enumerate().map(|(i, path)| {
        let leads = leads.clone();
        move || look_at(leads[i].get_or_init(|| leads_to(&path)).clone())
    });
    let mut all: Vec<_> = paths.iter().map(|_| None).collect();
    for (i, what) in ask(asks).by(deadline) {
        all[i] = Some(what);
    }
    let by_name = |i: usize| match leads[i].get() {
        None if is_shortcut(&paths[i]) => Err(format!("Cannot open {}: its drive does not answer", paths[i].display())),
        to => {
            let path = to.cloned().unwrap_or_else(|| lexical(&paths[i]));
            Ok(file(path.clone()).unwrap_or_else(|_| folder(path)))
        }
    };
    all.into_iter().enumerate().map(|(i, what)| what.unwrap_or_else(|| by_name(i))).collect()
}

fn folder(path: PathBuf) -> Target {
    Target { source: path.into(), kind: SourceKind::Folder, start_file: None }
}

/// What a file plays, by its name.
fn file(path: PathBuf) -> Result<Target, String> {
    let name = path.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    if name.ends_with(".txt") || name.ends_with(".m3u") || name.ends_with(".m3u8") {
        return Ok(Target { source: path.into(), kind: SourceKind::List, start_file: None });
    }
    if Format::from_name(&name).is_none() {
        return Err(format!("{} is not an image, a video, or a list of files", path.display()));
    }
    let folder = path.parent().ok_or("the file has no folder")?;
    Ok(Target { source: folder.into(), kind: SourceKind::Folder, start_file: Some(path) })
}

/// How much of a list `plays` reads, and how many entries of a folder and
/// its subfolders it looks at.
const LOOK_BYTES: u64 = 1 << 20;
const LOOK_ENTRIES: usize = 10_000;

/// Whether `t` is known to hold something to play: a picture or video, a
/// list that names one that is there, or a folder where one turns up soon
/// (in a subfolder too).  Looked for until `deadline`; what does not answer
/// by then is not known to.
pub fn plays(t: &Target, deadline: Instant) -> bool {
    if t.start_file.is_some() {
        return true;
    }
    let look = match t.kind {
        SourceKind::List => list_plays,
        SourceKind::Folder => folder_plays,
    };
    ask(t.source.iter().cloned().map(|path| move || look(&path, deadline))).by(deadline).any(|(_, plays)| plays)
}

fn list_plays(list: &Path, deadline: Instant) -> bool {
    use std::io::Read;
    let mut data = Vec::new();
    let read = std::fs::File::open(list).and_then(|f| f.take(LOOK_BYTES).read_to_end(&mut data));
    let base = list.parent().unwrap_or(list);
    read.is_ok()
        && listfile::paths(&listfile::decode(&data, base), base)
            .take_while(|_| Instant::now() < deadline)
            .any(|p| Format::from_name(&p).is_some() && Path::new(&p).is_file())
}

/// As the scan does, it leaves out names that start with a dot and follows
/// links.
fn folder_plays(folder: &Path, deadline: Instant) -> bool {
    let mut folders = std::collections::VecDeque::from([folder.to_path_buf()]);
    let mut entries = 0;
    while let Some(dir) = folders.pop_front() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            entries += 1;
            if entries > LOOK_ENTRIES || Instant::now() >= deadline {
                return false;
            }
            let name = entry.file_name();
            let Some(name) = name.to_str().filter(|n| !n.starts_with('.')) else { continue };
            let Ok(mut kind) = entry.file_type() else { continue };
            if kind.is_symlink() {
                match std::fs::metadata(entry.path()) {
                    Ok(m) => kind = m.file_type(),
                    Err(_) => continue,
                }
            }
            if kind.is_dir() {
                folders.push_back(entry.path());
            } else if Format::from_name(name).is_some() {
                return true;
            }
        }
    }
    false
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

    if !is_shortcut(path) {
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

/// `path` made absolute, with "." and ".." worked out from the text, as
/// `absolute` does on Windows but not elsewhere: "Trip/.." is the session of
/// the folder above Trip.  Symbolic links stay, so a folder opened through
/// one keeps its sessions.
fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()).components() {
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

/// Whether a remembered session can be played, and the file it starts at
/// (see `start`), asked together.  A folder or list deleted, moved or on a
/// drive that is not connected cannot be played; of several folders, those
/// that are there can.  A drive that does not answer at once gets the
/// benefit of the doubt (the scan reports what it finds), so the window
/// never waits on it for long: AVAILABLE_WAIT in all.
pub fn check(session: &Session) -> Result<Option<StartFile>, String> {
    let deadline = Instant::now() + AVAILABLE_WAIT;
    let asks = session.source.iter().cloned().map(|path| move || std::fs::metadata(path).map(|_| ()));
    let mut cannot = Vec::new();
    for (i, there) in ask(asks).by(deadline) {
        let path = session.source[i].display();
        cannot.push(match there {
            Ok(()) => return Ok(start_by(session, deadline)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                format!("{path} is not available: it was moved or deleted, or its drive is not connected.")
            }
            Err(e) => format!("Cannot open {path}: {e}"),
        });
    }
    // One that did not answer may play; its start file would not answer.
    if cannot.len() == session.source.len() { Err(cannot.join("\n")) } else { Ok(None) }
}

/// The file a session starts at, known to be there, and when it was
/// modified: Date order places it by that until the scan reaches it.
#[derive(Debug)]
pub struct StartFile {
    path: PathBuf,
    mtime: i64,
}

/// The file `session` starts at (`Session::last_path`), if it is there.
/// It waits for the drive: on the window's thread, use `start` instead.
pub fn start_file(session: &Session) -> Option<StartFile> {
    start_at(in_it(session)?)
}

/// The file `session` starts at, unless its folders no longer hold it: one
/// that left with a folder only marks the place.
fn in_it(session: &Session) -> Option<PathBuf> {
    session.last_path.clone().filter(|path| session.holds(path))
}

fn start_at(path: PathBuf) -> Option<StartFile> {
    let meta = std::fs::metadata(&path).ok().filter(|m| m.is_file())?;
    Some(StartFile { path, mtime: modified_ns(Ok(meta)) })
}

/// `start_file`, if the drive says within AVAILABLE_WAIT.  Without it the
/// slideshow starts at its place in the order once the scan has got that far
/// (see `Viewer::try_start`).
pub fn start(session: &Session) -> Option<StartFile> {
    start_by(session, Instant::now() + AVAILABLE_WAIT)
}

fn start_by(session: &Session, deadline: Instant) -> Option<StartFile> {
    let path = in_it(session)?;
    within(deadline, move || start_at(path)).flatten()
}

/// `start`, for a file seen there a moment ago (the one the user opened,
/// or the slide on screen): if the drive does not answer in time, it is
/// shown all the same, and Date order places it once the scan reaches it.
pub fn start_seen(session: &Session) -> Option<StartFile> {
    let path = in_it(session)?;
    let found = path.clone();
    within(Instant::now() + AVAILABLE_WAIT, move || start_at(found)).unwrap_or(Some(StartFile { path, mtime: 0 }))
}

/// The file a session opened from `t` starts at: the file the user
/// opened, or else the remembered one if it is still there.
pub fn start_opened(t: &Target, session: &Session) -> Option<StartFile> {
    if t.start_file.is_some() { start_seen(session) } else { start(session) }
}

/// The session to play `target` with in `sort`: the remembered one for
/// that source and order, or a new one with the default settings.
pub fn session_for(target: &Target, state: &State, sort: Sort) -> Session {
    let found = state.find(&target.source, sort).filter(|s| s.kind == target.kind);
    let st = &state.settings;
    let mut s = found.cloned().unwrap_or_else(|| Session::new(target.source.clone(), target.kind, sort, st.duration, st.recursive));
    if let Some(file) = &target.start_file {
        if s.last_path.as_ref() != Some(file) {
            s.last_page = 0;
        }
        s.last_path = Some(file.clone());
        s.last_index = None;
    }
    s
}

/// The session a folder or file opened by the user plays (picked, dropped
/// or named on the command line): the one remembered for that source in
/// `sort`, or by default the start screen's order, with the start
/// screen's slide time and choice of subfolders, showing everything (the
/// start screen has no filter, and the file opened must be in what plays).
/// A recent slideshow continued from the start screen keeps its own.
pub fn open_session(target: &Target, state: &State, sort: Option<Sort>) -> Session {
    let st = &state.settings;
    let mut s = session_for(target, state, sort.unwrap_or(st.sort));
    s.duration = st.duration;
    s.set_recursive(st.recursive);
    if s.mask() != ALL_CATEGORIES {
        s.filter = ALL_CATEGORIES;
        // Its place's number and its count were of what the filter showed.
        s.last_index = None;
        s.total = None;
    }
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

/// Start reading `session`'s folders or list, showing `start` at once.
pub fn open(session: &Session, start: Option<StartFile>, settings: &Settings, wake: Wake) -> Source {
    let (feed, inbox) = scan::channel(wake);
    let (mut coll, scan, list) = match session.kind {
        SourceKind::Folder => {
            let coll = Collection::for_folders(&session.source, session.sort, session.seed);
            let mut opts = ScanOptions::new(session.sort, session.recursive);
            opts.include_hidden = settings.include_hidden;
            opts.include_cloud = settings.include_cloud_files;
            let scan = scan::scan_folders(&session.source, coll.dir_ids(), opts, feed);
            (coll, Some(scan), None)
        }
        SourceKind::List => {
            let coll = Collection::for_list(session.sort, session.seed);
            (coll, None, Some(listfile::read_list(session.source[0].clone(), session.sort, feed)))
        }
    };
    let start = start.and_then(|s| coll.preregister(&s.path, s.mtime));
    Source { coll, inbox, _scan: scan, _list: list, start }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn classify(path: &Path) -> Result<Target, String> {
        look_at(leads_to(path))
    }

    #[test]
    fn dots_in_paths_are_worked_out() {
        // On Windows, on the drive in use.
        let whole = |path: &str| std::path::absolute(path).unwrap();
        assert_eq!(lexical(Path::new("/a/b/../c/./d")), whole("/a/c/d"));
        assert_eq!(lexical(Path::new("/a/..")), whole("/"));
        assert_eq!(lexical(Path::new("/..")), whole("/"));
        assert_eq!(lexical(Path::new("d/../e")), whole("e"));
    }

    /// What `paths` are if their drives say nothing.
    fn unanswered(paths: &[PathBuf]) -> Vec<Result<Target, String>> {
        classify_by(paths, Instant::now() + Duration::from_secs(2), |_| {
            std::thread::sleep(Duration::from_secs(60));
            Err("too late".into())
        })
    }

    #[test]
    fn what_does_not_answer_is_what_its_name_says() {
        let paths = ["/nas/Trip", "/nas/Trip/a.jpg", "/nas/best.m3u"].map(|p| std::path::absolute(p).unwrap());
        let all: Vec<_> =
            unanswered(&paths).into_iter().map(|what| what.unwrap()).map(|t| (t.kind, t.source[0].clone(), t.start_file)).collect();
        let [trip, a, best] = paths;
        let wanted = [(SourceKind::Folder, trip.clone(), None), (SourceKind::Folder, trip, Some(a)), (SourceKind::List, best, None)];
        assert_eq!(all, wanted);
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
        assert_eq!(t.source[0].canonicalize().unwrap(), photos.canonicalize().unwrap());
        assert_eq!(t.kind, SourceKind::Folder);
        // Its target's drive does not answer: still the target, not the link.
        let t = unanswered(std::slice::from_ref(&lnk)).remove(0).unwrap();
        assert!(t.is_folder() && t.source[0].ends_with("Photos"));
        // Not a shortcut: left as it is.
        assert_eq!(shortcut_target(&dir.path().join("Photos")), None);
    }

    fn folder(sort: Sort, duration: f64, recursive: bool) -> Session {
        Session::new("/pics", SourceKind::Folder, sort, duration, recursive)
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
    fn opening_plays_everything_starting_at_the_file_opened() {
        let mut state = State::default();
        let mut videos = folder(Sort::Random, 5.0, true);
        videos.filter = 2;
        videos.last_path = Some("/pics/clip.mp4".into());
        videos.last_index = Some(0);
        videos.total = Some(1);
        state.recents.push(videos.clone());
        // A photo of the folder, opened: it is in what plays.
        let photo = Target { source: "/pics".into(), kind: SourceKind::Folder, start_file: Some("/pics/x.jpg".into()) };
        let s = open_session(&photo, &state, None);
        assert_eq!((s.seed, s.filter, s.mask()), (videos.seed, ALL_CATEGORIES, ALL_CATEGORIES));
        assert_eq!((s.last_path.as_deref(), s.last_index, s.total), (Some(Path::new("/pics/x.jpg")), None, None));
        // The folder itself: at the remembered file, whose number was among
        // the videos only.
        let whole = Target { source: "/pics".into(), kind: SourceKind::Folder, start_file: None };
        let s = open_session(&whole, &state, None);
        assert_eq!((s.filter, s.last_path, s.last_index, s.total), (ALL_CATEGORIES, videos.last_path, None, None));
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

    #[test]
    fn a_session_is_checked_with_the_file_it_starts_at() {
        let dir = tempfile::tempdir().unwrap();
        let photo = dir.path().join("b.jpg");
        std::fs::write(&photo, b"").unwrap();
        let mut s = Session::new(dir.path().to_path_buf(), SourceKind::Folder, Sort::Date, 5.0, true);
        assert!(check(&s).unwrap().is_none());
        s.last_path = Some(photo.clone());
        let found = check(&s).unwrap().unwrap();
        let mtime = modified_ns(std::fs::metadata(&photo));
        assert_eq!((&found.path, found.mtime), (&photo, mtime));
        assert!(mtime > 0);
        assert_eq!(start_seen(&s).map(|f| f.mtime), Some(mtime));
        // Gone since: the slideshow starts at the saved number instead.
        s.last_path = Some(dir.path().join("gone.jpg"));
        assert!(check(&s).unwrap().is_none() && start_file(&s).is_none() && start_seen(&s).is_none());
        s.last_path = Some(dir.path().to_path_buf());
        assert!(start(&s).is_none());
        // The folder gone too.
        s.source = dir.path().join("gone").into();
        assert!(check(&s).unwrap_err().contains("is not available"));
        // Of several folders, one that is there will do.
        s.source = s.source.with([dir.path().join("lost")]);
        assert_eq!(check(&s).unwrap_err().lines().count(), 2);
        s.source = s.source.with([dir.path().to_path_buf()]);
        s.last_path = Some(photo.clone());
        assert_eq!(check(&s).unwrap().map(|f| f.path), Some(photo));
        // A file its folders do not hold is not where it starts.
        s.last_path = Some(dir.path().parent().unwrap().join("b.jpg"));
        assert!(start_seen(&s).is_none());
    }

    #[test]
    fn what_does_not_answer_in_time_is_not_waited_for() {
        // A folder not looked into in time is not known to play; a picture
        // is, with no look.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.jpg"), b"").unwrap();
        let folder = classify(dir.path()).unwrap();
        assert!(plays(&folder, Instant::now() + Duration::from_secs(5)));
        assert!(!plays(&folder, Instant::now()));
        assert!(plays(&classify(&dir.path().join("a.jpg")).unwrap(), Instant::now()));
    }
}
