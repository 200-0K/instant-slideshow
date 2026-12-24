//! File operations that may block: delete to the Recycle Bin and back,
//! copying to the clipboard, opening a file in its default app or showing it
//! in its folder.  They run on one thread of their own, in order, and report
//! back.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::SystemTime;

use super::viewer::MAX_UNDO;
use crate::collection::path_key;
use crate::media::format::Format;
use crate::media::loader::Wake;
use crate::media::still;

pub enum Request {
    Delete {
        id: u32,
        path: PathBuf,
    },
    /// `id`: the item to bring back into the slideshow, if it has one.
    Restore {
        id: Option<u32>,
        path: PathBuf,
    },
    Copy {
        path: PathBuf,
        format: Format,
        /// Which page of a document (from 0).
        page: u32,
    },
    /// In the program the desktop opens such files with.
    Open(PathBuf),
    Reveal(PathBuf),
}

pub enum Reply {
    Deleted {
        path: PathBuf,
    },
    /// The trash refused the file, which can still be deleted for good;
    /// `why` it refused.
    Refused {
        id: u32,
        path: PathBuf,
        why: &'static str,
    },
    DeleteFailed {
        id: u32,
        path: PathBuf,
        error: String,
    },
    /// The file was no longer there to delete: another program deleted or
    /// moved it.
    Gone {
        id: u32,
        path: PathBuf,
    },
    Restored {
        id: Option<u32>,
        path: PathBuf,
    },
    RestoreFailed {
        id: Option<u32>,
        path: PathBuf,
        error: RestoreError,
    },
    /// Done; show this message if it is not empty.
    Info(String),
    Failed(String),
}

pub struct Ops {
    tx: Sender<Request>,
    rx: Receiver<Reply>,
}

impl Ops {
    pub fn new(wake: Wake) -> Ops {
        let (tx, jobs) = channel::<Request>();
        let (done, rx) = channel();
        thread::Builder::new()
            .name("file-ops".into())
            .spawn(move || {
                // Kept for the app's life: on X11 the clipboard's owner has
                // to stay alive to hand the data over.
                let mut clipboard = None;
                for req in jobs {
                    let reply = handle(req, &mut clipboard);
                    if done.send(reply).is_err() {
                        return;
                    }
                    wake();
                }
            })
            .expect("spawning the file-ops thread");
        Ops { tx, rx }
    }

    pub fn send(&self, r: Request) {
        let _ = self.tx.send(r);
    }

    pub fn poll(&self) -> impl Iterator<Item = Reply> + '_ {
        self.rx.try_iter()
    }
}

/// Undo needs the trash to give a file back; macOS offers no way to.
pub const CAN_RESTORE: bool = cfg!(any(target_os = "windows", all(unix, not(target_os = "macos"), not(target_os = "android"))));

fn handle(req: Request, clipboard: &mut Option<arboard::Clipboard>) -> Reply {
    match req {
        Request::Delete { id, path } => match delete(&path) {
            Ok(()) => Reply::Deleted { path },
            Err(e) => match refusal(&e) {
                Some(why) => Reply::Refused { id, path, why },
                None => {
                    log::warn!("could not delete {}: {e}", path.display());
                    if gone(&path) { Reply::Gone { id, path } } else { Reply::DeleteFailed { id, path, error: reason(&e) } }
                }
            },
        },
        Request::Restore { id, path } => match restore(&path) {
            Ok(()) => Reply::Restored { id, path },
            Err(error) => Reply::RestoreFailed { id, path, error },
        },
        Request::Copy { path, format, page } => match copy(&path, format, page, clipboard) {
            Ok(what) => Reply::Info(what),
            Err(e) => Reply::Failed(format!("Copy failed: {e}")),
        },
        Request::Open(path) => match opener::open(&path) {
            Ok(()) => Reply::Info(String::new()),
            Err(e) => Reply::Failed(format!("Cannot open the file: {e}")),
        },
        Request::Reveal(path) => match opener::reveal(&path) {
            Ok(()) => Reply::Info(String::new()),
            Err(e) => Reply::Failed(format!("Cannot show the file: {e}")),
        },
    }
}

/// Whether nothing is at `path` any more, after a delete failed.
pub(crate) fn gone(path: &Path) -> bool {
    path.symlink_metadata().is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

/// Why the Recycle Bin refused a file that can still be deleted for good:
/// Windows' reasons (its copy engine's codes) for drives without one, USB
/// sticks, memory cards and network shares, and for files too big for it.
fn refusal(e: &trash::Error) -> Option<&'static str> {
    let trash::Error::Os { code, .. } = e else { return None };
    match *code as u32 {
        0x8027_0036 | 0x8027_003A => Some("this drive has no Recycle Bin"),
        0x8027_0037 => Some("it is too big for the Recycle Bin"),
        0x8027_0038 => Some("its path is too long for the Recycle Bin"),
        _ => None,
    }
}

/// Why a file did not come back from the trash.
pub struct RestoreError {
    /// Said after the file's name, so short and without it.
    pub message: String,
    /// The file is still in the trash, so trying again may work (once the
    /// file in its place has moved, say).
    pub retry: bool,
}

impl RestoreError {
    fn failed(message: impl Into<String>) -> RestoreError {
        RestoreError { message: message.into(), retry: true }
    }

    fn gone() -> RestoreError {
        RestoreError { message: "it is no longer in the trash".into(), retry: false }
    }
}

impl std::fmt::Display for RestoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// What a restore says when another file already has the name.
const TAKEN: &str = "a file with that name is already there";

/// When the files this process moved to the trash were last modified,
/// newest last, for `restore` to give back: Linux's trash keeps the time
/// when it moves a file, but not when it copies one to another filesystem.
/// One list for every slideshow's ops thread, as deletes stay undoable in
/// the next slideshow.
static MODIFIED: Mutex<Vec<(PathBuf, SystemTime)>> = Mutex::new(Vec::new());

/// Move a file to the trash, noting its time for `restore`.
pub(crate) fn delete(path: &Path) -> Result<(), trash::Error> {
    let modified = std::fs::metadata(path).and_then(|m| m.modified()).ok();
    to_trash(path)?;
    if let Some(t) = modified {
        keep_modified(path, t);
    }
    Ok(())
}

#[cfg(not(all(unix, not(target_os = "macos"), not(target_os = "android"))))]
fn to_trash(path: &Path) -> Result<(), trash::Error> {
    trash::delete(path)
}

/// The trash crate puts a file into a trash on another filesystem (the
/// home trash, for a disk mounted where the user cannot write) by copying
/// it there and then removing it.  When the file cannot be removed, the
/// delete fails, yet the copy stays in the trash without its record, where
/// no trash shows it: a video's worth of disk lost on every try.  (A rename
/// that fails leaves the empty file that claimed the name, in the disk's own
/// trash or the home one.)  So a file its folder will not let go of is not
/// handed to the trash, and whatever a failed delete still left in a trash
/// is removed.
#[cfg(all(unix, not(target_os = "macos"), not(target_os = "android")))]
fn to_trash(path: &Path) -> Result<(), trash::Error> {
    to_trash_by(path, trash_folders, |path| trash::delete(path))
}

/// `to_trash`, with `trashes` the trash folders a delete from a folder may
/// use and `delete` the trash crate's, or in tests ones that fail as they
/// can.
#[cfg(all(unix, not(target_os = "macos"), not(target_os = "android")))]
fn to_trash_by(
    path: &Path,
    trashes: impl FnOnce(&Path) -> Vec<PathBuf>,
    delete: impl FnOnce(&Path) -> Result<(), trash::Error>,
) -> Result<(), trash::Error> {
    let folder = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    if let Err(source) = can_change(folder, path) {
        return Err(trash::Error::FileSystem { path: path.into(), source });
    }
    let since = SystemTime::now();
    let deleted = delete(path);
    if deleted.is_err() && path.symlink_metadata().is_ok() {
        for trash in trashes(folder) {
            clear_leftovers(&trash, path, since);
        }
    }
    deleted
}

/// The trash folders a delete from `folder` may use: the home trash, and
/// the disk's own, `.Trash/$uid` or `.Trash-$uid` at the top of its mount,
/// which the trash crate tries first.  That top is one of the folders above
/// the folder's real path, so each of them is looked in, without touching
/// other mounts, which may be asleep.
#[cfg(all(unix, not(target_os = "macos"), not(target_os = "android")))]
fn trash_folders(folder: &Path) -> Vec<PathBuf> {
    // SAFETY: no arguments, and it cannot fail.  The crate names the folders
    // by the real user, as this does.
    let uid = unsafe { libc::getuid() };
    let real = folder.canonicalize().ok();
    let disks = real
        .iter()
        .flat_map(|f| f.ancestors())
        .flat_map(|top| [top.join(".Trash").join(uid.to_string()), top.join(format!(".Trash-{uid}"))]);
    home_trash().into_iter().chain(disks).collect()
}

/// Whether this process may take `file` out of `folder`, as the system
/// decides it: it needs to write and search the folder, and the folder's
/// sticky bit must not keep it out.
#[cfg(all(unix, not(target_os = "macos"), not(target_os = "android")))]
fn can_change(folder: &Path, file: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(folder.as_os_str().as_bytes()).map_err(|_| std::io::ErrorKind::InvalidInput)?;
    // SAFETY: a valid C string, only read.
    if unsafe { libc::faccessat(libc::AT_FDCWD, c.as_ptr(), libc::W_OK | libc::X_OK, libc::AT_EACCESS) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: no arguments, and it cannot fail.
    let me = unsafe { libc::geteuid() };
    match (folder.metadata(), file.symlink_metadata()) {
        (Ok(folder), Ok(file)) if sticky_keeps(&folder, &file, me) => Err(std::io::Error::from_raw_os_error(libc::EPERM)),
        _ => Ok(()),
    }
}

/// Whether a folder with the sticky bit (as /tmp has) keeps user `me` from
/// taking `file` out of it: only the file's owner and the folder's may, and
/// root.
#[cfg(all(unix, not(target_os = "macos"), not(target_os = "android")))]
fn sticky_keeps(folder: &std::fs::Metadata, file: &std::fs::Metadata, me: u32) -> bool {
    use std::os::unix::fs::MetadataExt;
    folder.mode() & 0o1000 != 0 && ![0, folder.uid(), file.uid()].contains(&me)
}

/// The home trash, found as the trash crate finds it.
#[cfg(all(unix, not(target_os = "macos"), not(target_os = "android")))]
fn home_trash() -> Option<PathBuf> {
    let set = |name| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    Some(set("XDG_DATA_HOME").or_else(|| set("HOME").map(|home| home.join(".local/share")))?.join("Trash"))
}

/// Remove what a failed delete of `path`, begun at `since`, left in
/// `trash`: a file under its name (`a.jpg`, `a.jpg.2`...) made since then,
/// with no record.  A record is written before its file, so a delete under
/// way elsewhere is not touched.
#[cfg(all(unix, not(target_os = "macos"), not(target_os = "android")))]
fn clear_leftovers(trash: &Path, path: &Path, since: SystemTime) {
    let Some(name) = path.file_name() else { return };
    // File times may lag the clock by a tick.
    let since = since.checked_sub(std::time::Duration::from_secs(1)).unwrap_or(since);
    for n in 1.. {
        let mut entry = name.to_os_string();
        if n > 1 {
            entry.push(format!(".{n}"));
        }
        let file = trash.join("files").join(&entry);
        entry.push(".trashinfo");
        let recorded = trash.join("info").join(&entry).symlink_metadata().is_ok();
        let Ok(meta) = file.symlink_metadata() else {
            if recorded {
                continue;
            }
            break;
        };
        if !recorded && meta.is_file() && meta.modified().is_ok_and(|t| t >= since) {
            match std::fs::remove_file(&file) {
                Ok(()) => log::info!("removed {}, left in the trash by the failed delete", file.display()),
                Err(e) => log::warn!("{} stays in the trash, left there by the failed delete: {e}", file.display()),
            }
        }
    }
}

/// Note `t` as `path`'s time before its latest delete, for as many deletes
/// as the window can undo.
fn keep_modified(path: &Path, t: SystemTime) {
    let mut kept = MODIFIED.lock().unwrap_or_else(PoisonError::into_inner);
    kept.push((path.to_path_buf(), t));
    let over = kept.len().saturating_sub(MAX_UNDO);
    kept.drain(..over);
}

/// `path`'s time before its latest delete, if noted, which is then
/// forgotten.
#[cfg(any(target_os = "windows", all(unix, not(target_os = "macos"), not(target_os = "android"))))]
fn take_modified(path: &Path) -> Option<SystemTime> {
    let mut kept = MODIFIED.lock().unwrap_or_else(PoisonError::into_inner);
    let at = kept.iter().rposition(|(p, _)| p == path)?;
    Some(kept.remove(at).1)
}

/// Bring back the latest delete of `path`, with the time it had before.
#[cfg(any(target_os = "windows", all(unix, not(target_os = "macos"), not(target_os = "android"))))]
pub(crate) fn restore(path: &Path) -> Result<(), RestoreError> {
    let modified = take_modified(path);
    let restored = latest(path).and_then(|item| put_back(item, modified));
    if let Err(e) = &restored {
        log::warn!("could not restore {}: {e}", path.display());
        // Still in the trash: the next try gives the time back too.
        if let Some(t) = modified.filter(|_| e.retry) {
            keep_modified(path, t);
        }
    }
    restored
}

/// The trash's item for the most recent deletion of `path`, the one to
/// bring back.
#[cfg(any(target_os = "windows", all(unix, not(target_os = "macos"), not(target_os = "android"))))]
fn latest(path: &Path) -> Result<trash::TrashItem, RestoreError> {
    let keys = trash_keys(path);
    let items = trash::os_limited::list().map_err(failure)?;
    items
        .into_iter()
        .filter(|i| keys.contains(&path_key(&i.original_path().to_string_lossy())))
        .max_by_key(|i| i.time_deleted)
        .ok_or_else(RestoreError::gone)
}

/// The Recycle Bin moves the file back itself, time and all, but only into
/// a folder that is there: its own, gone meanwhile, is made again first, as
/// Explorer's Restore does.
#[cfg(target_os = "windows")]
fn put_back(item: trash::TrashItem, _: Option<SystemTime>) -> Result<(), RestoreError> {
    std::fs::create_dir_all(&item.original_parent).map_err(io_failure)?;
    trash::os_limited::restore_all([item]).map_err(failure)
}

/// The trash crate moves a file back by renaming it, which cannot cross
/// filesystems or mount points, yet a volume without a trash of its own (a
/// disk or NAS mounted where the user cannot write) has its files copied
/// to the home trash.  Those are copied back, with `modified`, their time
/// before the delete.  A failed restore leaves nothing under the file's
/// name, so it can be tried again.
#[cfg(all(unix, not(target_os = "macos"), not(target_os = "android")))]
fn put_back(item: trash::TrashItem, modified: Option<SystemTime>) -> Result<(), RestoreError> {
    put_back_by(item, modified, |item| trash::os_limited::restore_all([item]))
}

/// `put_back`, moving the file with `restore_all`: the trash crate's, or in
/// tests one that fails as it can.
#[cfg(all(unix, not(target_os = "macos"), not(target_os = "android")))]
fn put_back_by(
    item: trash::TrashItem,
    modified: Option<SystemTime>,
    restore_all: impl FnOnce(trash::TrashItem) -> Result<(), trash::Error>,
) -> Result<(), RestoreError> {
    use std::io::ErrorKind;
    use std::os::unix::fs::MetadataExt;
    // The trash keeps the file in `files`, beside `info` with its record,
    // under the record's name less `.trashinfo`.
    let info = PathBuf::from(&item.id);
    let trashed = info.parent().and_then(Path::parent).zip(info.file_stem()).map(|(trash, name)| trash.join("files").join(name));
    let trashed = trashed.ok_or_else(RestoreError::gone)?;
    let meta = trashed.symlink_metadata().map_err(|e| match e.kind() {
        ErrorKind::NotFound => RestoreError::gone(),
        _ => io_failure(e),
    })?;
    let to = item.original_path();
    // Its folder may have gone meanwhile, as `restore_all` allows for.
    std::fs::create_dir_all(&item.original_parent).map_err(io_failure)?;
    let folder = std::fs::metadata(&item.original_parent).map_err(io_failure)?;
    if meta.is_file() && meta.dev() != folder.dev() {
        return copy_back(&trashed, &to, &info, modified);
    }
    // `restore_all` claims the name with an empty file before it renames
    // the trashed file over it, and leaves that file if the rename fails.
    let free = to.symlink_metadata().is_err();
    let Err(e) = restore_all(item) else { return Ok(()) };
    let placeholder = || to.symlink_metadata().is_ok_and(|m| m.is_file() && m.len() == 0);
    let cleared = free
        && !matches!(e, trash::Error::RestoreCollision { .. })
        && trashed.symlink_metadata().is_ok()
        && placeholder()
        && std::fs::remove_file(&to).is_ok();
    // Two mounts of one filesystem (a bind mount, say) have the same
    // device number, yet a rename cannot cross from one to the other.
    let crossed = matches!(&e, trash::Error::FileSystem { source, .. } if source.kind() == ErrorKind::CrossesDevices);
    if cleared && crossed && meta.is_file() {
        return copy_back(&trashed, &to, &info, modified);
    }
    Err(failure(e))
}

/// Copy a trashed file back to `to`, where nothing may be yet, then take it
/// and its record out of the trash, as a move would.  A copy cut short is
/// removed.
#[cfg(all(unix, not(target_os = "macos"), not(target_os = "android")))]
fn copy_back(from: &Path, to: &Path, info: &Path, modified: Option<SystemTime>) -> Result<(), RestoreError> {
    let mut out = std::fs::OpenOptions::new().write(true).create_new(true).open(to).map_err(|e| match e.kind() {
        std::io::ErrorKind::AlreadyExists => RestoreError::failed(TAKEN),
        _ => io_failure(e),
    })?;
    let copied = std::fs::File::open(from).and_then(|mut file| {
        std::io::copy(&mut file, &mut out)?;
        // Its mode as the trash kept it, and its time from before the
        // delete (the trash's copy has the time it was made), where this
        // filesystem can keep them.
        let meta = file.metadata()?;
        let _ = out.set_permissions(meta.permissions());
        let _ = modified.map_or_else(|| meta.modified(), Ok).and_then(|t| out.set_modified(t));
        // On disk before the trash's copy goes.
        out.sync_all()
    });
    if let Err(e) = copied {
        drop(out);
        let _ = std::fs::remove_file(to);
        return Err(RestoreError::failed(format!("copying it back failed: {e}")));
    }
    for left in [from, info] {
        if let Err(e) = std::fs::remove_file(left) {
            log::warn!("{} is back, but {} stays in the trash: {e}", to.display(), left.display());
        }
    }
    Ok(())
}

/// A file system error, said without its path: the message follows the
/// file's name, and a path in the trash would only make it long.
#[cfg(any(target_os = "windows", all(unix, not(target_os = "macos"), not(target_os = "android"))))]
fn io_failure(e: std::io::Error) -> RestoreError {
    RestoreError::failed(e.to_string())
}

/// A trash error, as the reason a restore failed.
#[cfg(any(target_os = "windows", all(unix, not(target_os = "macos"), not(target_os = "android"))))]
fn failure(e: trash::Error) -> RestoreError {
    RestoreError::failed(reason(&e))
}

/// Why the trash failed, said plainly and without paths, to follow the
/// file's name: the crate's own text is a debug dump that repeats them.
pub(crate) fn reason(e: &trash::Error) -> String {
    if let Some(why) = refusal(e) {
        return why.into();
    }
    match e {
        trash::Error::RestoreCollision { .. } => TAKEN.into(),
        #[cfg(all(unix, not(target_os = "macos"), not(target_os = "android")))]
        trash::Error::FileSystem { source, .. } => source.to_string(),
        // Windows' reasons come as "windows error: " and the system's text,
        // after its path for an item the shell skipped.
        trash::Error::Os { description, .. } | trash::Error::Unknown { description } => {
            without_item_path(description.strip_prefix("windows error: ").unwrap_or(description)).trim().to_owned()
        }
        // The file's folder, whose real path the system did not give (a
        // folder that is gone took its file along, which callers tell
        // first): unreachable, not ready, or on a drive that cannot say.
        // The crate drops the system's reason, so it is asked again.
        trash::Error::CanonicalizePath { original } if original.is_absolute() => {
            std::fs::canonicalize(original).err().map_or_else(|| "its folder cannot be reached".into(), |e| e.to_string())
        }
        // The home trash's, from an XDG_DATA_HOME that is not absolute.
        trash::Error::CanonicalizePath { .. } => "the trash cannot be found".into(),
        // The working folder, for a path that is not absolute.
        trash::Error::CouldNotAccess { .. } => "its folder cannot be reached".into(),
        _ => "the trash refused it".into(),
    }
}

/// The reason the trash crate gives for an item the Windows shell skipped,
/// without the item's path in front (`C:\…\a.jpg: `, `\\nas\…: `, or just
/// `: ` when it had none): the reason follows the file's name.  Other text
/// stays as it is.
fn without_item_path(s: &str) -> &str {
    let b = s.as_bytes();
    let drive = b.len() > 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/');
    let from = if s.starts_with(": ") {
        0
    } else if drive || s.starts_with(r"\\") {
        2
    } else {
        return s;
    };
    // Windows names cannot hold ':', so the first ": " past a drive's ends
    // the path.
    s[from..].find(": ").map_or(s, |i| &s[from + i + 2..])
}

/// The keys the trash may know `path` by: as the slideshow spells it, and
/// as the trash recorded it, through its folder's real path (links and
/// junctions resolved; on Windows, in the case on disk).
fn trash_keys(path: &Path) -> Vec<String> {
    let real = path.parent().and_then(|p| std::fs::canonicalize(p).ok()).zip(path.file_name()).map(|(p, n)| plain(&p).join(n));
    std::iter::once(path).chain(real.as_deref()).map(|p| path_key(&p.to_string_lossy())).collect()
}

/// A path without Windows' verbatim prefix, which `canonicalize` adds and
/// the Recycle Bin does not use: `\\?\C:\x` is `C:\x`.
fn plain(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    match s.strip_prefix(r"\\?\UNC\") {
        Some(share) => PathBuf::from(format!(r"\\{share}")),
        None => s.strip_prefix(r"\\?\").map_or_else(|| path.to_path_buf(), PathBuf::from),
    }
}

#[cfg(not(any(target_os = "windows", all(unix, not(target_os = "macos"), not(target_os = "android")))))]
pub(crate) fn restore(_: &Path) -> Result<(), RestoreError> {
    Err(RestoreError { message: "restoring from the trash is not supported on this system".into(), retry: false })
}

/// The clipboard, opened at its first use.  Whoever copies keeps it, as on
/// Linux what was copied lives only as long as it does.
pub fn open_clipboard(slot: &mut Option<arboard::Clipboard>) -> Result<&mut arboard::Clipboard, String> {
    match slot {
        Some(c) => Ok(c),
        None => Ok(slot.insert(arboard::Clipboard::new().map_err(|e| e.to_string())?)),
    }
}

/// Images go on the clipboard as pixels, at full size; videos as their path.
fn copy(path: &Path, format: Format, page: u32, clipboard: &mut Option<arboard::Clipboard>) -> Result<String, String> {
    let cb = open_clipboard(clipboard)?;
    if format.is_video() {
        cb.set_text(path.to_string_lossy()).map_err(|e| e.to_string())?;
        return Ok("Copied the video's path".into());
    }
    let s = still::decode(path, format, page, Some((16384, 16384))).map_err(|e| e.to_string())?;
    let p = s.pixels;
    let rgba: Cow<[u8]> = match p.channels {
        4 => Cow::Owned(p.data),
        3 => Cow::Owned(p.data.as_chunks::<3>().0.iter().flat_map(|c| [c[0], c[1], c[2], 255]).collect()),
        _ => Cow::Owned(p.data.iter().flat_map(|&v| [v, v, v, 255]).collect()),
    };
    cb.set_image(arboard::ImageData { width: p.width as usize, height: p.height as usize, bytes: rgba }).map_err(|e| e.to_string())?;
    Ok(format!("Copied ({}×{})", p.width, p.height))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_recycle_bin_refusing_a_drive_is_told_apart() {
        let os = |code: u32| trash::Error::Os { code: code as i32, description: String::new() };
        assert_eq!(refusal(&os(0x8027_0036)), Some("this drive has no Recycle Bin"));
        assert_eq!(refusal(&os(0x8027_0037)), Some("it is too big for the Recycle Bin"));
        // In use, or access denied: deleting for good would not help.
        assert_eq!(refusal(&os(0x8027_0027)), None);
        assert_eq!(refusal(&os(0x8027_0021)), None);
        assert_eq!(refusal(&trash::Error::Unknown { description: String::new() }), None);
    }

    #[test]
    fn trash_errors_are_said_plainly_without_paths() {
        let os = |code: u32, description: &str| trash::Error::Os { code: code as i32, description: description.into() };
        let in_use = "The process cannot access the file because it is being used by another process. (0x80070020)";
        // An item the shell skipped, named as the trash crate names it: by
        // its path on a drive, on a share or past the length limit, or by
        // none when the shell gave none.
        for item in [r"C:\Users\a\Pictures\a.jpg", r"\\nas\share\a.jpg", r"\\?\C:\Users\a\Pictures\a.jpg", ""] {
            assert_eq!(reason(&os(0x8007_0020, &format!("windows error: {item}: {in_use}"))), in_use);
        }
        let denied = r"windows error: \\nas\share\a.jpg: Access is denied. (0x80070005)";
        assert_eq!(reason(&os(0x8007_0005, denied)), "Access is denied. (0x80070005)");
        let busy = "windows error: : the source is in use by another process (0x80270021)";
        assert_eq!(reason(&os(0x8027_0021, busy)), "the source is in use by another process (0x80270021)");
        // An error for no item in particular: the system's text alone.
        assert_eq!(reason(&os(0x8007_0020, &format!("windows error: {in_use}\r\n"))), in_use);
        assert_eq!(reason(&os(0x8007_0005, "windows error: Access is denied.")), "Access is denied.");
        assert_eq!(reason(&os(0x8027_0036, "windows error: x")), "this drive has no Recycle Bin");
        assert_eq!(reason(&trash::Error::TargetedRoot), "the trash refused it");
        // A folder whose real path the system did not give: its reason, as
        // the crate drops it; one reached by now cannot say.
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("Photos");
        let canonicalize = |original: &Path| reason(&trash::Error::CanonicalizePath { original: original.into() });
        assert_eq!(canonicalize(&missing), std::fs::canonicalize(&missing).unwrap_err().to_string());
        assert_eq!(canonicalize(dir.path()), "its folder cannot be reached");
        // The home trash's, found from a relative XDG_DATA_HOME.
        assert_eq!(canonicalize(Path::new("")), "the trash cannot be found");
        assert_eq!(reason(&trash::Error::CouldNotAccess { target: "[Current working directory]".into() }), "its folder cannot be reached");
        #[cfg(all(unix, not(target_os = "macos"), not(target_os = "android")))]
        {
            let denied = trash::Error::FileSystem { path: "/photos/a.jpg".into(), source: std::io::Error::from_raw_os_error(libc::EACCES) };
            assert_eq!(reason(&denied), "Permission denied (os error 13)");
        }
    }

    #[test]
    fn verbatim_paths_are_spelled_plainly() {
        assert_eq!(plain(Path::new(r"\\?\D:\Photos")), Path::new(r"D:\Photos"));
        assert_eq!(plain(Path::new(r"\\?\UNC\nas\share\Photos")), Path::new(r"\\nas\share\Photos"));
        assert_eq!(plain(Path::new("/home/me/Photos")), Path::new("/home/me/Photos"));
    }

    #[cfg(unix)]
    #[test]
    fn a_file_reached_through_a_link_is_known_by_its_real_folder() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().canonicalize().unwrap().join("Real");
        std::fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, dir.path().join("link")).unwrap();
        let keys = trash_keys(&dir.path().join("link").join("a.jpg"));
        assert!(keys.contains(&path_key(&real.join("a.jpg").to_string_lossy())));
        assert!(keys.contains(&path_key(&dir.path().join("link/a.jpg").to_string_lossy())));
    }

    /// A trash on another filesystem than a photo folder, as the home trash
    /// is for a disk mounted where the user cannot write: None where
    /// /dev/shm is not one.
    #[cfg(all(unix, not(target_os = "macos"), not(target_os = "android")))]
    fn trash_elsewhere() -> Option<(tempfile::TempDir, tempfile::TempDir)> {
        use std::os::unix::fs::MetadataExt;
        let trash = tempfile::tempdir_in("/dev/shm").ok()?;
        let photos = tempfile::tempdir().unwrap();
        let dev = |d: &tempfile::TempDir| std::fs::metadata(d.path()).unwrap().dev();
        if dev(&trash) == dev(&photos) {
            return None;
        }
        make_trash(trash.path());
        Some((trash, photos))
    }

    #[cfg(all(unix, not(target_os = "macos"), not(target_os = "android")))]
    fn make_trash(trash: &Path) {
        std::fs::create_dir(trash.join("files")).unwrap();
        std::fs::create_dir(trash.join("info")).unwrap();
    }

    /// `name`'s entry in the trash, as the trash crate lists it.
    #[cfg(all(unix, not(target_os = "macos"), not(target_os = "android")))]
    fn trashed(trash: &Path, photos: &Path, name: &str) -> trash::TrashItem {
        let info = trash.join("info").join(format!("{name}.trashinfo"));
        std::fs::write(&info, "[Trash Info]\n").unwrap();
        trash::TrashItem { id: info.into(), name: name.into(), original_parent: photos.to_path_buf(), time_deleted: 0 }
    }

    #[cfg(all(unix, not(target_os = "macos"), not(target_os = "android")))]
    fn at(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(secs)
    }

    #[cfg(all(unix, not(target_os = "macos"), not(target_os = "android")))]
    fn modified(path: &Path) -> SystemTime {
        std::fs::metadata(path).and_then(|m| m.modified()).unwrap()
    }

    /// 2020-05-01, long before the trash's copy was made.
    #[cfg(all(unix, not(target_os = "macos"), not(target_os = "android")))]
    const BEFORE: u64 = 1_588_334_400;

    #[cfg(all(unix, not(target_os = "macos"), not(target_os = "android")))]
    #[test]
    fn a_file_trashed_across_filesystems_is_copied_back() {
        let Some((trash, photos)) = trash_elsewhere() else { return };
        let (trash, photos) = (trash.path(), photos.path());
        // The trash's copy has the time it was made; the file's own, noted
        // at the delete, is the one it gets back.
        std::fs::write(trash.join("files/a.jpg"), b"picture").unwrap();
        assert!(put_back(trashed(trash, photos, "a.jpg"), Some(at(BEFORE))).is_ok());
        assert_eq!(std::fs::read(photos.join("a.jpg")).unwrap(), b"picture");
        assert_eq!(modified(&photos.join("a.jpg")), at(BEFORE));
        assert!(!trash.join("files/a.jpg").exists());
        assert!(!trash.join("info/a.jpg.trashinfo").exists());

        // Another file has the name: it stays, and so does the trash's copy.
        std::fs::write(trash.join("files/b.jpg"), b"picture").unwrap();
        std::fs::write(photos.join("b.jpg"), b"other").unwrap();
        let e = put_back(trashed(trash, photos, "b.jpg"), None).err().unwrap();
        assert_eq!((e.message.as_str(), e.retry), (TAKEN, true));
        assert_eq!(std::fs::read(photos.join("b.jpg")).unwrap(), b"other");
        assert!(trash.join("files/b.jpg").exists());

        // Emptied from the trash meanwhile: no use trying again.
        assert!(!put_back(trashed(trash, photos, "c.jpg"), None).err().unwrap().retry);
    }

    /// Two mounts of one filesystem (a bind mount) have the same device
    /// number, yet the trash crate's rename between them fails as between
    /// filesystems, once it has claimed the name with an empty file.
    #[cfg(all(unix, not(target_os = "macos"), not(target_os = "android")))]
    #[test]
    fn a_rename_refused_between_mounts_is_copied_back() {
        let (trash, photos) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (trash, photos) = (trash.path(), photos.path());
        make_trash(trash);
        let fail = |kind: std::io::ErrorKind| {
            move |item: trash::TrashItem| {
                std::fs::File::create_new(item.original_path()).unwrap();
                Err(trash::Error::FileSystem { path: item.original_path(), source: kind.into() })
            }
        };
        std::fs::write(trash.join("files/a.jpg"), b"picture").unwrap();
        let crossed = fail(std::io::ErrorKind::CrossesDevices);
        assert!(put_back_by(trashed(trash, photos, "a.jpg"), Some(at(BEFORE)), crossed).is_ok());
        assert_eq!(std::fs::read(photos.join("a.jpg")).unwrap(), b"picture");
        assert_eq!(modified(&photos.join("a.jpg")), at(BEFORE));
        assert!(!trash.join("files/a.jpg").exists());
        assert!(!trash.join("info/a.jpg.trashinfo").exists());

        // Refused for another reason: nothing is left under the name, the
        // file stays in the trash, and the message is the reason alone.
        std::fs::write(trash.join("files/b.jpg"), b"picture").unwrap();
        let denied = fail(std::io::ErrorKind::PermissionDenied);
        let e = put_back_by(trashed(trash, photos, "b.jpg"), None, denied).err().unwrap();
        assert_eq!((e.message.as_str(), e.retry), ("permission denied", true));
        assert!(photos.join("b.jpg").symlink_metadata().is_err());
        assert!(trash.join("files/b.jpg").exists());
    }

    #[cfg(all(unix, not(target_os = "macos"), not(target_os = "android")))]
    #[test]
    fn a_failed_restore_leaves_nothing_under_the_name() {
        let Some((trash, photos)) = trash_elsewhere() else { return };
        let (trash, photos) = (trash.path(), photos.path());
        // A copy cut short (a folder cannot be read as a file).
        std::fs::create_dir(trash.join("files/a.jpg")).unwrap();
        let e = copy_back(&trash.join("files/a.jpg"), &photos.join("a.jpg"), &trash.join("info/a.jpg.trashinfo"), None).err().unwrap();
        assert!(e.retry);
        assert!(!photos.join("a.jpg").exists());
        // A rename across filesystems, which the trash crate tries for
        // anything but a file: its empty stand-in goes.
        std::os::unix::fs::symlink("/nowhere", trash.join("files/b.jpg")).unwrap();
        assert!(put_back(trashed(trash, photos, "b.jpg"), None).err().unwrap().retry);
        assert!(photos.join("b.jpg").symlink_metadata().is_err());
        assert!(trash.join("files/b.jpg").symlink_metadata().is_ok());
    }

    #[cfg(all(unix, not(target_os = "macos"), not(target_os = "android")))]
    #[test]
    fn a_file_its_folder_will_not_let_go_of_stays_out_of_the_trash() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let photos = dir.path().join("photos");
        std::fs::create_dir(&photos).unwrap();
        std::fs::write(photos.join("a.jpg"), b"picture").unwrap();
        let mode = |m| std::fs::set_permissions(&photos, std::fs::Permissions::from_mode(m)).unwrap();
        mode(0o555);
        // Root may change it all the same.
        let root = std::fs::write(photos.join("probe"), b"").is_ok();
        if !root {
            let e = to_trash_by(&photos.join("a.jpg"), |_| Vec::new(), |_| panic!("handed to the trash")).err().unwrap();
            assert_eq!(reason(&e), "Permission denied (os error 13)");
            assert_eq!(std::fs::read(photos.join("a.jpg")).unwrap(), b"picture");
        }
        mode(0o755);
    }

    #[cfg(all(unix, not(target_os = "macos"), not(target_os = "android")))]
    #[test]
    fn a_sticky_folder_keeps_other_users_files() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.jpg"), b"picture").unwrap();
        let file = dir.path().join("a.jpg").symlink_metadata().unwrap();
        let mode = |m| {
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(m)).unwrap();
            dir.path().metadata().unwrap()
        };
        // The folder and the file are this user's own.
        let (owner, other) = (file.uid(), file.uid() + 1);
        let sticky = mode(0o1777);
        assert!(sticky_keeps(&sticky, &file, other));
        assert!(!sticky_keeps(&sticky, &file, owner));
        assert!(!sticky_keeps(&sticky, &file, 0), "root may");
        assert!(!sticky_keeps(&mode(0o777), &file, other));
    }

    #[cfg(all(unix, not(target_os = "macos"), not(target_os = "android")))]
    #[test]
    fn what_a_failed_delete_left_in_the_trash_goes() {
        let (trash, disk, photos) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (trash, disk, photos) = (trash.path(), disk.path(), photos.path());
        make_trash(trash);
        make_trash(disk);
        let a = photos.join("a.jpg");
        std::fs::write(&a, b"picture").unwrap();
        let file = |name: &str| trash.join("files").join(name);
        // In the disk's own trash, which is tried first: another file's,
        // with its record, kept.
        std::fs::write(disk.join("files/b.jpg"), b"other").unwrap();
        trashed(disk, photos, "b.jpg");
        // Trashed before, with its record: kept.
        std::fs::write(file("a.jpg"), b"older").unwrap();
        trashed(trash, photos, "a.jpg");
        // Left without a record by an earlier failure: not this one's.
        std::fs::write(file("a.jpg.2"), b"picture").unwrap();
        std::fs::File::options().write(true).open(file("a.jpg.2")).unwrap().set_modified(at(BEFORE)).unwrap();
        // Another file's, as new: kept.
        std::fs::write(file("b.jpg"), b"other").unwrap();
        // The trash crate claims the name in the disk's trash with an empty
        // file, cannot rename the file over it and takes back only the
        // record; then it copies the file into the home trash, and cannot
        // remove it.
        let copied_in = |path: &Path| {
            std::fs::File::create_new(disk.join("files/a.jpg")).unwrap();
            std::fs::copy(path, file("a.jpg.3")).unwrap();
            Err(trash::Error::FileSystem { path: path.into(), source: std::io::ErrorKind::PermissionDenied.into() })
        };
        let trashes = |_: &Path| vec![trash.to_path_buf(), disk.to_path_buf()];
        assert!(to_trash_by(&a, trashes, copied_in).is_err());
        assert!(!file("a.jpg.3").exists(), "the copy goes");
        assert!(!disk.join("files/a.jpg").exists(), "the empty file goes");
        assert!(file("a.jpg").exists() && file("a.jpg.2").exists() && file("b.jpg").exists());
        assert!(disk.join("files/b.jpg").exists());
        assert_eq!(std::fs::read(&a).unwrap(), b"picture");
    }

    /// The disk's own trash is at the top of its mount, which is one of the
    /// folders above the photos' real path, as the trash crate sees them.
    #[cfg(all(unix, not(target_os = "macos"), not(target_os = "android")))]
    #[test]
    fn a_failed_delete_looks_in_the_disks_own_trash() {
        let dir = tempfile::tempdir().unwrap();
        let top = dir.path().canonicalize().unwrap();
        std::fs::create_dir(top.join("Photos")).unwrap();
        std::os::unix::fs::symlink(top.join("Photos"), top.join("link")).unwrap();
        // SAFETY: no arguments, and it cannot fail.
        let uid = unsafe { libc::getuid() };
        for folder in [top.join("Photos"), top.join("link")] {
            let found = trash_folders(&folder);
            assert!(home_trash().is_none_or(|home| found.contains(&home)));
            for trash in
                [top.join(format!(".Trash-{uid}")), top.join(".Trash").join(uid.to_string()), PathBuf::from(format!("/.Trash-{uid}"))]
            {
                assert!(found.contains(&trash), "{} not in {found:?}", trash.display());
            }
            assert!(!found.contains(&top.join(format!("link/.Trash-{uid}"))));
        }
    }

    #[cfg(all(unix, not(target_os = "macos"), not(target_os = "android")))]
    #[test]
    fn a_time_noted_at_a_delete_is_given_back_once() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a.jpg"), dir.path().join("b.jpg"));
        keep_modified(&a, at(1));
        keep_modified(&b, at(2));
        keep_modified(&a, at(3));
        // The latest delete of a path first.
        assert_eq!(take_modified(&a), Some(at(3)));
        assert_eq!(take_modified(&a), Some(at(1)));
        assert_eq!(take_modified(&a), None);
        // Kept for as many deletes as can be undone.
        for i in 0..MAX_UNDO {
            keep_modified(&dir.path().join(i.to_string()), at(4));
        }
        assert_eq!(take_modified(&b), None);
    }
}
