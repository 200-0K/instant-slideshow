//! The turn of a decode too big to run beside another.
//!
//! A JPEG XL photo of about 38 megapixels or more (25 with 16-bit alpha)
//! needs more than the decode budget while it decodes, up to several
//! gigabytes.  A few at once can add up to more memory than the computer
//! has, and a failed allocation aborts the app instead of failing one
//! slide.  So such decodes take turns: one at a time in the process and,
//! through a lock file in the temp folder, one at a time in the window and
//! the web view (`--serve`) together.

use std::fs::{File, OpenOptions, TryLockError};
use std::path::PathBuf;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};

/// Whether a decode in this process holds the turn, and its changes.
static HELD: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());

/// The turn, while held; dropping it hands the turn on.
pub struct BigTurn {
    /// The lock file, locked: `None` where it could not be opened or locked,
    /// which leaves the turn to this process alone.
    file: Option<File>,
}

impl BigTurn {
    /// Wait for the turn (the web view's conversions, copying a picture).
    pub fn take() -> BigTurn {
        let mut held = HELD.1.wait_while(held(), |h| *h).unwrap_or_else(PoisonError::into_inner);
        *held = true;
        drop(held);
        // Only the holder in this process waits on the file.
        let file = open().filter(|f| f.lock().inspect_err(|e| log::info!("cannot lock {}: {e}", path().display())).is_ok());
        BigTurn { file }
    }

    /// The turn if it is free, here and in the app's other processes; never
    /// waits.
    pub fn try_take() -> Option<BigTurn> {
        let mut held = held();
        if *held {
            return None;
        }
        let file = match open().map(|f| (f.try_lock(), f)) {
            Some((Ok(()), f)) => Some(f),
            Some((Err(TryLockError::WouldBlock), _)) => return None,
            Some((Err(TryLockError::Error(e)), _)) => {
                log::info!("cannot lock {}: {e}", path().display());
                None
            }
            None => None,
        };
        *held = true;
        Some(BigTurn { file })
    }
}

impl Drop for BigTurn {
    fn drop(&mut self) {
        // Closing the file unlocks it.
        self.file.take();
        *held() = false;
        HELD.1.notify_all();
    }
}

fn held() -> MutexGuard<'static, bool> {
    // Nothing that can panic runs while it is locked.
    HELD.0.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The lock file, opened; `None` where it cannot be (another user's file).
fn open() -> Option<File> {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path())
        .inspect_err(|e| log::info!("cannot open {}: {e}; big decodes take turns in this process only", path().display()))
        .ok()
}

fn path() -> PathBuf {
    // Tests keep to a file of their own, so that a slideshow running
    // meanwhile never holds them up.
    let name = if cfg!(test) {
        format!("instant-slideshow-big-decode-{}.lock", std::process::id())
    } else {
        "instant-slideshow-big-decode.lock".into()
    };
    std::env::temp_dir().join(name)
}

/// Tests that take the turn run one at a time (the turn is the whole
/// process's), and leave no lock file behind.
#[cfg(test)]
pub(crate) struct Serial {
    _one: MutexGuard<'static, ()>,
}

#[cfg(test)]
impl Serial {
    pub(crate) fn new() -> Serial {
        static ONE: Mutex<()> = Mutex::new(());
        Serial { _one: ONE.lock().unwrap_or_else(PoisonError::into_inner) }
    }
}

#[cfg(test)]
impl Drop for Serial {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(path());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn another_process_holding_the_lock_file_holds_the_turn() {
        let _serial = Serial::new();
        // Another process's lock looks the same as a lock through a second
        // open of the file.
        let other = open().expect("the lock file opens");
        other.lock().unwrap();
        assert!(BigTurn::try_take().is_none());
        let waiting = std::thread::spawn(BigTurn::take);
        std::thread::sleep(Duration::from_millis(300));
        assert!(!waiting.is_finished(), "it waits for the other process");
        drop(other);
        let turn = waiting.join().unwrap();
        // Held here now: by the turn in this process, and by the file.
        assert!(BigTurn::try_take().is_none());
        assert_eq!(open().unwrap().try_lock().err().map(|e| matches!(e, TryLockError::WouldBlock)), Some(true));
        drop(turn);
        assert!(BigTurn::try_take().is_some());
    }
}
