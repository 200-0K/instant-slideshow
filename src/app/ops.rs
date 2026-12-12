//! File operations that may block: delete to the Recycle Bin and back,
//! copying to the clipboard, showing a file in its folder.  They run on one
//! thread of their own, in order, and report back.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;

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
    Restored {
        id: Option<u32>,
        path: PathBuf,
    },
    RestoreFailed {
        path: PathBuf,
        error: String,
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
        Request::Delete { id, path } => match trash::delete(&path) {
            Ok(()) => Reply::Deleted { path },
            Err(e) => match refusal(&e) {
                Some(why) => Reply::Refused { id, path, why },
                None => Reply::DeleteFailed { id, path, error: e.to_string() },
            },
        },
        Request::Restore { id, path } => match restore(&path) {
            Ok(()) => Reply::Restored { id, path },
            Err(error) => Reply::RestoreFailed { path, error },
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

#[cfg(any(target_os = "windows", all(unix, not(target_os = "macos"), not(target_os = "android"))))]
pub(crate) fn restore(path: &Path) -> Result<(), String> {
    let items = trash::os_limited::list().map_err(|e| e.to_string())?;
    let keys = trash_keys(path);
    // The most recent deletion of that path is the one to bring back.
    let item = items
        .into_iter()
        .filter(|i| keys.contains(&path_key(&i.original_path().to_string_lossy())))
        .max_by_key(|i| i.time_deleted)
        .ok_or("it is no longer in the trash")?;
    trash::os_limited::restore_all([item]).map_err(|e| e.to_string())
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
pub(crate) fn restore(_: &Path) -> Result<(), String> {
    Err("restoring from the trash is not supported on this system".into())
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
}
