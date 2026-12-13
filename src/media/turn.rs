//! The turn of a decode too big to run beside another.
//!
//! A JPEG XL photo of about 38 megapixels or more (25 with 16-bit alpha)
//! needs more than the decode budget while it decodes, up to several
//! gigabytes.  A few at once can add up to more memory than the computer
//! has, and a failed allocation aborts the app instead of failing one
//! slide.  So such decodes take turns: one at a time in the process and,
//! through a lock file in a folder of the user's own, one at a time in the
//! window and the web view (`--serve`) together.
//!
//! The processes take turns fairly.  A decode waiting for another process
//! looks at the lock file every `RETRY`, and a process that lets the turn
//! go leaves it alone for longer than that, so another process that waits
//! gets it next: neither the window nor the web view waits for more than
//! the decode under way.  In a process, a decode that waits (`take`) goes
//! before one that only asks (`try_take`, the window's loader, which asks
//! again).

use std::fs::{File, OpenOptions, TryLockError};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

/// How often a decode waiting for the turn looks again: nothing says when
/// another process lets it go.
pub const RETRY: Duration = Duration::from_millis(100);

/// How long a process that let the turn go leaves it to the others before
/// it takes it again: long enough for one that looks every `RETRY` to find
/// it free.
pub(crate) const YIELD: Duration = Duration::from_millis(250);

/// The turn as one process sees it.
struct Turns {
    state: Mutex<State>,
    changed: Condvar,
}

struct State {
    /// A decode here holds the turn, or holds it here while it waits for
    /// the lock file.
    held: bool,
    /// Decodes waiting in `take`, which go before `try_take`.
    waiting: usize,
    /// When this process last let the lock file go.
    released: Option<Instant>,
}

/// This process's turn.
static TURNS: Turns = Turns::new();

/// The turn, while held; dropping it hands the turn on.
pub struct BigTurn {
    /// The lock file, locked: `None` where it could not be opened or locked,
    /// which leaves the turn to this process alone.
    file: Option<File>,
    turns: &'static Turns,
}

impl BigTurn {
    /// Wait for the turn (the web view's conversions, copying a picture).
    pub fn take() -> BigTurn {
        TURNS.take()
    }

    /// The turn if it is free, here and in the app's other processes; never
    /// waits.
    pub fn try_take() -> Option<BigTurn> {
        TURNS.try_take()
    }
}

impl Turns {
    const fn new() -> Turns {
        Turns { state: Mutex::new(State { held: false, waiting: 0, released: None }), changed: Condvar::new() }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        // Nothing that can panic runs while it is locked.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn take(&'static self) -> BigTurn {
        let mut state = self.state();
        state.waiting += 1;
        let mut state = self.changed.wait_while(state, |s| s.held).unwrap_or_else(PoisonError::into_inner);
        state.waiting -= 1;
        state.held = true;
        let left = state.released.map_or(Duration::ZERO, |t| YIELD.saturating_sub(t.elapsed()));
        drop(state);
        // Only the holder in this process waits for the file, and only once
        // the other processes have had their chance.
        thread::sleep(left);
        let file = open().and_then(|f| {
            loop {
                match f.try_lock() {
                    Ok(()) => break Some(f),
                    Err(TryLockError::WouldBlock) => thread::sleep(RETRY),
                    Err(TryLockError::Error(e)) => break lock_failed(&e),
                }
            }
        });
        BigTurn { file, turns: self }
    }

    fn try_take(&'static self) -> Option<BigTurn> {
        let mut state = self.state();
        if state.held || state.waiting > 0 || state.released.is_some_and(|t| t.elapsed() < YIELD) {
            return None;
        }
        let file = match open().map(|f| (f.try_lock(), f)) {
            Some((Ok(()), f)) => Some(f),
            Some((Err(TryLockError::WouldBlock), _)) => return None,
            Some((Err(TryLockError::Error(e)), _)) => lock_failed(&e),
            None => None,
        };
        state.held = true;
        Some(BigTurn { file, turns: self })
    }
}

impl Drop for BigTurn {
    fn drop(&mut self) {
        let mut state = self.turns.state();
        // Closing the file unlocks it, for another process to take now.
        if self.file.take().is_some() {
            state.released = Some(Instant::now());
        }
        state.held = false;
        drop(state);
        self.turns.changed.notify_all();
    }
}

/// The lock file, opened; `None` where it cannot be.
fn open() -> Option<File> {
    let Some(path) = path() else { return unusable("there is no folder for the lock file") };
    // The cache folder of a new account may not exist yet.
    if let Some(folder) = path.parent() {
        let _ = std::fs::create_dir_all(folder);
    }
    match OpenOptions::new().create(true).truncate(false).write(true).open(&path) {
        Ok(f) => Some(f),
        Err(e) => unusable(format_args!("cannot open {}: {e}", path.display())),
    }
}

/// Without the lock file, the window and the web view may decode at once,
/// so this is said as a warning, once: the loader asks every `RETRY`.
fn unusable(why: impl std::fmt::Display) -> Option<File> {
    static SAID: AtomicBool = AtomicBool::new(false);
    if !SAID.swap(true, Ordering::Relaxed) {
        log::warn!("{why}; big decodes take turns in this process only");
    }
    None
}

fn lock_failed(e: &std::io::Error) -> Option<File> {
    unusable(format_args!("cannot lock {}: {e}", path().unwrap_or_default().display()))
}

/// Where the lock file is: in a folder of the user's own, so that no other
/// user's file (or one left by a run as root) can be in the way, as it can
/// in a shared /tmp.  The runtime folder ($XDG_RUNTIME_DIR) where there is
/// one, else the user's cache folder (on Windows, the local app data).
fn path() -> Option<PathBuf> {
    // Tests keep to a file of their own, so that a slideshow running
    // meanwhile never holds them up.
    let name = if cfg!(test) {
        format!("instant-slideshow-big-decode-{}.lock", std::process::id())
    } else {
        "instant-slideshow-big-decode.lock".into()
    };
    Some(dirs::runtime_dir().or_else(dirs::cache_dir)?.join(name))
}

/// Tests that take the turn run one at a time (the turn is the whole
/// process's).  Each leaves no lock file behind, and the turn as a new
/// process finds it, with nothing left to wait for.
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
        if let Some(path) = path() {
            let _ = std::fs::remove_file(&path).or_else(|_| std::fs::remove_dir(&path));
        }
        TURNS.state().released = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Another process's lock looks the same as a lock through a second
    /// open of the file.
    fn locked_elsewhere() -> File {
        let other = open().expect("the lock file opens");
        other.lock().unwrap();
        other
    }

    #[test]
    fn another_process_holding_the_lock_file_holds_the_turn() {
        let _serial = Serial::new();
        let other = locked_elsewhere();
        assert!(BigTurn::try_take().is_none());
        let waiting = thread::spawn(BigTurn::take);
        thread::sleep(3 * RETRY);
        assert!(!waiting.is_finished(), "it waits for the other process");
        drop(other);
        let turn = waiting.join().unwrap();
        // Held here now: by the turn in this process, and by the file.
        assert!(BigTurn::try_take().is_none());
        assert_eq!(open().unwrap().try_lock().err().map(|e| matches!(e, TryLockError::WouldBlock)), Some(true));
        drop(turn);
        // Left to the other processes for a moment, then free.
        assert!(BigTurn::try_take().is_none());
        thread::sleep(YIELD);
        assert!(BigTurn::try_take().is_some());
    }

    #[test]
    fn processes_take_turns() {
        let _serial = Serial::new();
        // The turn as another process sees it: it shares the lock file.
        static OTHER: Turns = Turns::new();
        const HOLD: Duration = Duration::from_millis(200);
        let order = Mutex::new(String::new());
        let note = |who| order.lock().unwrap().push(who);
        thread::scope(|s| {
            // The web view converts three big pictures, each waiting for
            // the turn as soon as the one before is done.
            s.spawn(|| {
                for _ in 0..3 {
                    let turn = OTHER.take();
                    note('w');
                    thread::sleep(HOLD);
                    drop(turn);
                }
            });
            while order.lock().unwrap().is_empty() {
                thread::sleep(Duration::from_millis(1));
            }
            // The window's loader, asking every RETRY, wants three too.
            for _ in 0..3 {
                let turn = loop {
                    match BigTurn::try_take() {
                        Some(turn) => break turn,
                        None => thread::sleep(RETRY),
                    }
                };
                note('d');
                thread::sleep(HOLD);
                drop(turn);
            }
        });
        assert_eq!(order.into_inner().unwrap(), "wdwdwd");
    }

    #[test]
    fn a_decode_that_waits_goes_before_one_that_asks() {
        let _serial = Serial::new();
        // Without a lock file (a folder in its place), nothing is left to
        // other processes: only this process's own order counts.
        std::fs::create_dir_all(path().unwrap()).unwrap();
        let held = BigTurn::take();
        let copy = thread::spawn(|| {
            let turn = BigTurn::take();
            thread::sleep(3 * RETRY);
            drop(turn);
        });
        while TURNS.state().waiting == 0 {
            thread::sleep(Duration::from_millis(1));
        }
        drop(held);
        // The loader, asking right away and again, waits for the copy.
        let until = Instant::now() + 2 * RETRY;
        while Instant::now() < until {
            assert!(BigTurn::try_take().is_none(), "the copy goes first");
            thread::sleep(Duration::from_millis(1));
        }
        copy.join().unwrap();
        assert!(BigTurn::try_take().is_some());
    }

    #[cfg(unix)]
    #[test]
    fn the_lock_file_is_in_a_folder_of_the_users_own() {
        use std::os::unix::fs::MetadataExt;
        let _serial = Serial::new();
        drop(open().expect("the lock file opens"));
        let folder = std::fs::metadata(path().unwrap().parent().unwrap()).unwrap();
        // Not a shared /tmp, where another user's file could be in the way.
        assert_eq!(folder.uid(), unsafe { libc::geteuid() });
        assert_eq!(folder.mode() & 0o002, 0, "others cannot write there");
    }
}
