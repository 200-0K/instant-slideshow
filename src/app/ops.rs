//! File operations that may block: delete to the Recycle Bin and back,
//! copying to the clipboard, showing a file in its folder.  They run on one
//! thread of their own, in order, and report back.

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
    },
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
                    if gone(&path) { Reply::Gone { id, path } } else { Reply::DeleteFailed { id, path, error: e.to_string() } }
                }
            },
        },
        Request::Restore { id, path } => match restore(&path) {
            Ok(()) => Reply::Restored { id, path },
            Err(error) => Reply::RestoreFailed { id, path, error },
        },
        Request::Copy { path, format } => match copy(&path, format, clipboard) {
            Ok(what) => Reply::Info(what),
            Err(e) => Reply::Failed(format!("Copy failed: {e}")),
        },
        Request::Reveal(path) => match opener::reveal(&path) {
            Ok(()) => Reply::Info(String::new()),
            Err(e) => Reply::Failed(format!("Cannot show the file: {e}")),
        },
    }
}

/// Whether nothing is at `path` any more, after a delete failed.
fn gone(path: &Path) -> bool {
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
    trash::delete(path)?;
    if let Some(t) = modified {
        keep_modified(path, t);
    }
    Ok(())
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

/// The Recycle Bin moves the file back itself, time and all.
#[cfg(target_os = "windows")]
fn put_back(item: trash::TrashItem, _: Option<SystemTime>) -> Result<(), RestoreError> {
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
#[cfg(all(unix, not(target_os = "macos"), not(target_os = "android")))]
fn io_failure(e: std::io::Error) -> RestoreError {
    RestoreError::failed(e.to_string())
}

/// A trash error, said plainly: the crate's own text is a debug dump.
#[cfg(any(target_os = "windows", all(unix, not(target_os = "macos"), not(target_os = "android"))))]
fn failure(e: trash::Error) -> RestoreError {
    match e {
        trash::Error::RestoreCollision { .. } => RestoreError::failed(TAKEN),
        #[cfg(not(target_os = "windows"))]
        trash::Error::FileSystem { source, .. } => io_failure(source),
        trash::Error::Os { description, .. } | trash::Error::Unknown { description } => RestoreError::failed(description),
        e => RestoreError::failed(e.to_string()),
    }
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

/// Images go on the clipboard as pixels, at full size; videos as their path.
fn copy(path: &Path, format: Format, clipboard: &mut Option<arboard::Clipboard>) -> Result<String, String> {
    let cb = match clipboard {
        Some(c) => c,
        None => clipboard.insert(arboard::Clipboard::new().map_err(|e| e.to_string())?),
    };
    if format.is_video() {
        cb.set_text(path.to_string_lossy()).map_err(|e| e.to_string())?;
        return Ok("Copied the video's path".into());
    }
    let s = still::decode(path, format, Some((16384, 16384))).map_err(|e| e.to_string())?;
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
