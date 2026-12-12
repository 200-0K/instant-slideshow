//! Which GIF, WebP and PNG files really animate.
//!
//! The scan files these by extension, since it never opens files: GIF and
//! WebP as animations, PNG as an image (`.apng` as an animation).  That is
//! wrong for a still WebP or an animated PNG, and only the media filter
//! cares, so while a filter is on their headers are read on a thread of
//! their own.  Decoding a file settles its category too.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;
use std::time::{Duration, Instant};

use crate::media::anim::{self, Wake};
use crate::media::format::{Category, Format};

/// What a file is, from its headers.  `None` for a file that is not
/// downloaded: reading its header would download all of it.
pub fn category(path: &Path, format: Format) -> Option<Category> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if std::fs::metadata(path).is_ok_and(|m| super::scan::online_only(m.file_attributes())) {
            return None;
        }
    }
    Some(if anim::is_animated(path, format) { Category::Animation } else { Category::Image })
}

/// The header reader.  Dropping it stops the thread at its next file.
pub struct Probe {
    jobs: Sender<Vec<(u32, PathBuf, Format)>>,
    found: Receiver<(u32, Category)>,
    /// Items before this one have been handed over.
    pub next: usize,
}

impl Probe {
    pub fn start(wake: Wake) -> Probe {
        let (jobs, todo) = channel::<Vec<(u32, PathBuf, Format)>>();
        let (tx, found) = channel();
        thread::Builder::new()
            .name("categories".into())
            .spawn(move || {
                let mut woke = Instant::now();
                for batch in todo {
                    for (id, path, format) in batch {
                        let Some(cat) = category(&path, format) else { continue };
                        if tx.send((id, cat)).is_err() {
                            return;
                        }
                        // A few updates a second keep the counts moving
                        // without a redraw per file.
                        if woke.elapsed() > Duration::from_millis(200) {
                            wake();
                            woke = Instant::now();
                        }
                    }
                    wake();
                }
            })
            .expect("spawning the category probe");
        Probe { jobs, found, next: 0 }
    }

    /// Queue `jobs`, and take the categories read since the last call.
    pub fn exchange(&self, jobs: Vec<(u32, PathBuf, Format)>) -> Vec<(u32, Category)> {
        if !jobs.is_empty() {
            let _ = self.jobs.send(jobs);
        }
        self.found.try_iter().collect()
    }
}
