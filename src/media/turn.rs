//! The turn of a decode too big to run beside another.
//!
//! A JPEG XL photo of about 38 megapixels or more (25 with 16-bit alpha)
//! needs more than the decode budget while it decodes, up to several
//! gigabytes.  A few at once can add up to more memory than the computer
//! has, and a failed allocation aborts the app instead of failing one
//! slide.  So such decodes take turns: one at a time in the process and,
//! through a lock file next to the settings, one at a time in the window
//! and the web view (`--serve`) together.
//!
//! Processes wait for the turn in line, first come, first served.  Each
//! place in line is a lock file too: a process holds its place and moves
//! up when the place ahead is free, so none can pass another.  One that
//! wants the turn again after its own joins at the back, so with up to
//! `LINE` processes none waits for more than one turn of each other, as
//! long as a turn lasts longer than the line takes to move up (`RETRY` a
//! place at most).  Any more wait beyond the line, in no order.  A process
//! that ends, however it ends, gives up its place with its files.
//! In a process, decodes that wait (`take`) have the turn one at a time in
//! the order they came, and before the loader, which asks again
//! (`Asking`).
//!
//! A process keeps the lock files open.  On Windows they cannot be deleted
//! while open.  Elsewhere, one deleted meanwhile (with the settings folder,
//! say) is made again by the next process that opens it, and the others
//! open that one too the next time they join the line: they take turns
//! again from then on.

use std::cell::OnceCell;
use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// How often a decode waiting for the turn looks again: nothing says when
/// the process ahead moves up.
pub const RETRY: Duration = Duration::from_millis(100);

/// The turn's lock file and the places in line, each a lock file: the
/// line keeps this many processes in order.
const LINE: usize = 8;

/// How often lock files that could not be opened are tried again, at most:
/// the settings folder may be mounted later, or the disk have room again.
const REOPEN: Duration = Duration::from_secs(10);

/// The turn as one process sees it.
struct Turns {
    state: Mutex<State>,
    changed: Condvar,
}

struct State {
    /// A decode here holds the turn.
    held: bool,
    /// Decodes that came to wait in `take`, counted, and those of them that
    /// have had the turn: they have it in the order they came, and before
    /// the loader.
    came: u64,
    gone: u64,
    /// Loaders asking for the turn (`Asking`).
    asking: usize,
    /// Where this process is in line: the lock file it holds, 0 being the
    /// turn's; `LINE` when it holds none.
    at: usize,
    /// The lock files, the turn's first, then the places in line from the
    /// front, opened at the first big decode and kept, so that waiting costs
    /// no more than the locks; or when they could not be opened.
    files: OnceCell<Result<Vec<File>, Instant>>,
}

/// This process's turn.
static TURNS: Turns = Turns::new();

/// The turn, while held; dropping it hands the turn on.
pub struct BigTurn {
    /// Whether this process holds the turn's lock file: not where the lock
    /// files could not be opened or locked, which leaves the turn to this
    /// process alone.
    locked: bool,
    turns: &'static Turns,
}

impl BigTurn {
    /// Wait for the turn (the web view's conversions, copying a picture).
    pub fn take() -> BigTurn {
        TURNS.take()
    }

    /// Ask for the turn, again and again, without waiting (the window's
    /// loader).
    pub fn ask() -> Asking {
        TURNS.ask()
    }
}

/// Asking for the turn without waiting for it.  While asked, this process
/// keeps its place in line between one try and the next; dropping it gives
/// the place up, so that a process no longer asking never holds up the
/// others.
pub struct Asking {
    turns: &'static Turns,
}

impl Asking {
    /// The turn if it has come for this process, here and in line; never
    /// waits.
    pub fn try_take(&self) -> Option<BigTurn> {
        let mut state = self.turns.state();
        if state.held || state.waiting() {
            return None;
        }
        let locked = state.move_up()?;
        state.held = true;
        Some(BigTurn { locked, turns: self.turns })
    }
}

impl Drop for Asking {
    fn drop(&mut self) {
        let mut state = self.turns.state();
        state.asking -= 1;
        if state.asking == 0 && !state.waiting() && !state.held {
            state.leave();
        }
    }
}

impl Turns {
    const fn new() -> Turns {
        let state = State { held: false, came: 0, gone: 0, asking: 0, at: LINE, files: OnceCell::new() };
        Turns { state: Mutex::new(state), changed: Condvar::new() }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        // Nothing that can panic runs while it is locked.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn take(&'static self) -> BigTurn {
        let mut state = self.state();
        let ticket = state.came;
        state.came += 1;
        let locked = loop {
            // The process joins the line only once the decode under way here
            // is done, so after a turn it goes behind those already waiting.
            if !state.held
                && state.gone == ticket
                && let Some(locked) = state.move_up()
            {
                break locked;
            }
            state = self.changed.wait_timeout(state, RETRY).unwrap_or_else(PoisonError::into_inner).0;
        };
        state.gone += 1;
        state.held = true;
        BigTurn { locked, turns: self }
    }

    fn ask(&'static self) -> Asking {
        self.state().asking += 1;
        Asking { turns: self }
    }
}

impl State {
    fn waiting(&self) -> bool {
        self.gone < self.came
    }

    /// Move up the line as far as the places ahead are free: whether this
    /// process now holds the turn's lock file, or `None` while it waits.
    /// Without usable lock files, the turn is this process's alone.
    fn move_up(&mut self) -> Option<bool> {
        // Joining the line, so holding none of the files: open them again if
        // they are no longer the ones there, or it is time to try again.
        if self.at == LINE && self.files.get().is_some_and(stale) {
            self.close();
        }
        let Ok(files) = self.files.get_or_init(open) else { return Some(false) };
        while self.at > 0 {
            match files[self.at - 1].try_lock() {
                Ok(()) => {
                    let left = files.get(self.at).is_none_or(|place| place.unlock().is_ok());
                    self.at -= 1;
                    if !left {
                        self.close();
                        return None;
                    }
                }
                Err(TryLockError::WouldBlock) => return None,
                Err(TryLockError::Error(e)) => {
                    let path = folder().unwrap_or_default().join(name(self.at - 1));
                    self.close();
                    unusable(format_args!("cannot lock {}: {e}", path.display()));
                    return Some(false);
                }
            }
        }
        Some(true)
    }

    /// Give up this process's place in line, or the turn's lock file.
    fn leave(&mut self) {
        let left = match self.files.get() {
            Some(Ok(files)) => files.get(self.at).is_none_or(|f| f.unlock().is_ok()),
            _ => true,
        };
        self.at = LINE;
        if !left {
            self.close();
        }
    }

    /// Close the lock files, which unlocks them all, should unlocking one
    /// fail; they are opened again for the next decode.
    fn close(&mut self) {
        self.files = OnceCell::new();
        self.at = LINE;
    }
}

impl Drop for BigTurn {
    fn drop(&mut self) {
        let mut state = self.turns.state();
        if self.locked {
            // For the process next in line to take now.
            state.leave();
        }
        state.held = false;
        drop(state);
        self.turns.changed.notify_all();
    }
}

/// The lock files, opened; or when they could not be.
fn open() -> Result<Vec<File>, Instant> {
    let Some(folder) = folder() else {
        unusable("there is no settings folder for the lock files");
        return Err(Instant::now());
    };
    // The settings folder of a new account may not exist yet.
    let _ = std::fs::create_dir_all(&folder);
    (0..LINE).map(|at| open_one(&folder.join(name(at)))).collect::<Result<_, _>>().map_err(|e| {
        unusable(e);
        Instant::now()
    })
}

fn open_one(path: &Path) -> Result<File, String> {
    let mut options = OpenOptions::new();
    // Not deleted, nor moved to the Recycle Bin, while open: a process
    // that opened them would take turns on files the others no longer can.
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};
        options.share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE).0);
    }
    // A file this user cannot write (left by a run as root that kept the
    // user's environment) still locks: a lock needs only a handle to it.
    options
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .or_else(|e| match e.kind() {
            std::io::ErrorKind::PermissionDenied => options.create(false).write(false).read(true).open(path).map_err(|_| e),
            _ => Err(e),
        })
        .map_err(|e| format!("cannot open {}: {e}", path.display()))
}

/// Whether the lock files kept open, or the failure to open them, are out
/// of date.
fn stale(files: &Result<Vec<File>, Instant>) -> bool {
    match files {
        Ok(files) => moved(files),
        Err(failed) => failed.elapsed() >= REOPEN,
    }
}

/// Whether lock files kept open are no longer the ones at their paths:
/// one was deleted, and maybe made again by another process.  Not when
/// that cannot be told: they still lock.
#[cfg(unix)]
fn moved(files: &[File]) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Some(folder) = folder() else { return false };
    files.iter().enumerate().any(|(at, file)| {
        let Ok(kept) = file.metadata() else { return false };
        match std::fs::metadata(folder.join(name(at))) {
            Ok(now) => (now.dev(), now.ino()) != (kept.dev(), kept.ino()),
            Err(e) => e.kind() == std::io::ErrorKind::NotFound,
        }
    })
}

/// On Windows, lock files cannot be deleted while open (see `open_one`).
#[cfg(not(unix))]
fn moved(_: &[File]) -> bool {
    false
}

/// Without the lock files, the window and the web view may decode at once,
/// so this is said as a warning, once: the loader asks every `RETRY`.
fn unusable(why: impl std::fmt::Display) {
    static SAID: AtomicBool = AtomicBool::new(false);
    if !SAID.swap(true, Ordering::Relaxed) {
        log::warn!("{why}; big decodes take turns in this process only");
    }
}

/// Where the lock files are: next to the settings (`state.json`), in the
/// folder that the window and the web view must share anyway to show the
/// same slideshows, whatever started them.  (The runtime folder is set only
/// in a desktop session: not for a service, cron or `sudo -u`.)  It is the
/// user's own, unlike a shared /tmp, where another user's file could be in
/// the way.
fn folder() -> Option<PathBuf> {
    // Tests keep out of the user's real settings folder.
    if cfg!(test) {
        return Some(std::env::temp_dir().join(format!("instant-slideshow-test-{}", std::process::id())));
    }
    settings_folder()
}

fn settings_folder() -> Option<PathBuf> {
    Some(crate::store::Store::default_location()?.path().parent()?.to_path_buf())
}

/// The turn's lock file (`at` 0), or a place in line.
fn name(at: usize) -> String {
    if at == 0 { "big-decode.lock".into() } else { format!("big-decode.{at}.lock") }
}

/// Tests that take the turn run one at a time (the turn is the whole
/// process's).  Each leaves no lock file behind, and the turn as a new
/// process finds it, with no file open.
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
        TURNS.state().close();
        if let Some(folder) = folder() {
            for at in 0..LINE {
                let path = folder.join(name(at));
                let _ = std::fs::remove_file(&path).or_else(|_| std::fs::remove_dir(&path));
            }
            let _ = std::fs::remove_dir(&folder);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::thread;

    /// One of the lock files, opened as another process would.
    pub(crate) fn lock_file(at: usize) -> File {
        let folder = folder().unwrap();
        std::fs::create_dir_all(&folder).unwrap();
        open_one(&folder.join(name(at))).unwrap()
    }

    /// Another process's lock looks the same as a lock through a second
    /// open of the file.
    fn locked_elsewhere(at: usize) -> File {
        let other = lock_file(at);
        other.lock().unwrap();
        other
    }

    /// A process of the test's making ends: its files close.
    fn ends(turns: &Turns) {
        turns.state().close();
    }

    #[test]
    fn another_process_holding_the_lock_file_holds_the_turn() {
        let _serial = Serial::new();
        let other = locked_elsewhere(0);
        let asking = BigTurn::ask();
        assert!(asking.try_take().is_none());
        let waiting = thread::spawn(BigTurn::take);
        thread::sleep(3 * RETRY);
        assert!(!waiting.is_finished(), "it waits for the other process");
        drop(other);
        let turn = waiting.join().unwrap();
        // Held here now: by the turn in this process, and by the file.
        assert!(asking.try_take().is_none());
        assert!(matches!(lock_file(0).try_lock(), Err(TryLockError::WouldBlock)));
        drop(turn);
        assert!(lock_file(0).try_lock().is_ok(), "free for the other processes");
        assert!(asking.try_take().is_some());
    }

    #[test]
    fn processes_take_turns() {
        let _serial = Serial::new();
        // The turn as another process sees it: it shares the lock files.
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
            let asking = BigTurn::ask();
            for _ in 0..3 {
                let turn = loop {
                    match asking.try_take() {
                        Some(turn) => break turn,
                        None => thread::sleep(RETRY),
                    }
                };
                note('d');
                thread::sleep(HOLD);
                drop(turn);
            }
        });
        ends(&OTHER);
        assert_eq!(order.into_inner().unwrap(), "wdwdwd");
    }

    #[test]
    fn processes_wait_in_line() {
        let _serial = Serial::new();
        // Three more processes, each with the lock files open on its own:
        // the web view, which waits, and windows, whose loaders ask again.
        static WEB: Turns = Turns::new();
        static B: Turns = Turns::new();
        static C: Turns = Turns::new();
        const HOLD: Duration = Duration::from_millis(100);
        let order = Mutex::new(String::new());
        // They all come while yet another process decodes.
        let holder = locked_elsewhere(0);
        thread::scope(|s| {
            for (who, turns) in [('w', &WEB), ('a', &TURNS), ('b', &B), ('c', &C)] {
                let order = &order;
                s.spawn(move || {
                    let asking = (who != 'w').then(|| turns.ask());
                    for _ in 0..3 {
                        let turn = match &asking {
                            None => turns.take(),
                            Some(asking) => loop {
                                match asking.try_take() {
                                    Some(turn) => break turn,
                                    None => thread::sleep(RETRY),
                                }
                            },
                        };
                        order.lock().unwrap().push(who);
                        thread::sleep(HOLD);
                        drop(turn);
                    }
                });
            }
            thread::sleep(5 * RETRY);
            drop(holder);
        });
        for turns in [&WEB, &B, &C] {
            ends(turns);
        }
        // They have their turns in the order they came, again and again:
        // none waits for more than one turn of each other.
        let order: Vec<char> = order.into_inner().unwrap().chars().collect();
        assert!(order.iter().enumerate().all(|(i, &who)| who == order[i % 4]), "{order:?}");
    }

    #[test]
    fn the_process_first_in_line_goes_first_unless_it_ends() {
        let _serial = Serial::new();
        // Another process holds the turn, and a third waits first in line.
        let holder = locked_elsewhere(0);
        let first = locked_elsewhere(1);
        let waiting = thread::spawn(BigTurn::take);
        thread::sleep(3 * RETRY);
        drop(holder);
        thread::sleep(3 * RETRY);
        assert!(!waiting.is_finished(), "the process first in line goes first");
        // That process ends before its turn: its files close.
        drop(first);
        drop(waiting.join().unwrap());
    }

    #[test]
    fn a_loader_no_longer_asking_leaves_the_line() {
        let _serial = Serial::new();
        let holder = locked_elsewhere(0);
        let asking = BigTurn::ask();
        assert!(asking.try_take().is_none());
        assert!(matches!(lock_file(1).try_lock(), Err(TryLockError::WouldBlock)), "first in line");
        drop(asking);
        assert!(lock_file(1).try_lock().is_ok(), "the place is left to others");
        drop(holder);
    }

    #[test]
    fn decodes_that_wait_have_the_turn_in_the_order_they_came() {
        let _serial = Serial::new();
        let order = Mutex::new(String::new());
        let note = |who| order.lock().unwrap().push(who);
        let held = BigTurn::take();
        thread::scope(|s| {
            // The web view's conversions come one after another.
            for (came, who) in (1..).zip(['a', 'b', 'c']) {
                s.spawn(move || {
                    let _turn = BigTurn::take();
                    note(who);
                });
                while {
                    let state = TURNS.state();
                    state.came - state.gone < came
                } {
                    thread::sleep(Duration::from_millis(1));
                }
            }
            // The one that held the turn wants it again at once.
            drop(held);
            let _turn = BigTurn::take();
            note('d');
        });
        assert_eq!(order.into_inner().unwrap(), "abcd");
    }

    #[test]
    fn a_decode_that_waits_goes_before_one_that_asks() {
        let _serial = Serial::new();
        // Without lock files (a folder in place of one), nothing is left to
        // other processes: only this process's own order counts.
        std::fs::create_dir_all(folder().unwrap().join(name(0))).unwrap();
        let held = BigTurn::take();
        let copy = thread::spawn(|| {
            let turn = BigTurn::take();
            thread::sleep(3 * RETRY);
            drop(turn);
        });
        while !TURNS.state().waiting() {
            thread::sleep(Duration::from_millis(1));
        }
        drop(held);
        // The loader, asking right away and again, waits for the copy.
        let asking = BigTurn::ask();
        let until = Instant::now() + 2 * RETRY;
        while Instant::now() < until {
            assert!(asking.try_take().is_none(), "the copy goes first");
            thread::sleep(Duration::from_millis(1));
        }
        copy.join().unwrap();
        assert!(asking.try_take().is_some());
    }

    #[test]
    fn the_lock_files_are_next_to_the_settings() {
        // Where any process that shows the user's slideshows looks, whether
        // or not it has a runtime folder (XDG_RUNTIME_DIR).
        let settings = crate::store::Store::default_location().unwrap();
        assert_eq!(settings_folder().as_deref(), settings.path().parent());
    }

    #[test]
    fn lock_files_deleted_while_kept_open_still_take_turns() {
        let _serial = Serial::new();
        let folder = folder().unwrap();
        // The files on their own, then the settings folder with them.
        type Delete = fn(&Path) -> bool;
        let files: Delete = |folder| (0..LINE).all(|at| std::fs::remove_file(folder.join(name(at))).is_ok());
        let all: Delete = |folder| std::fs::remove_dir_all(folder).is_ok();
        for delete in [files, all] {
            // A turn opens the files, which stay open.
            drop(BigTurn::take());
            // Windows does not let them go while open.
            assert_eq!(delete(&folder), cfg!(unix));
            // Another process opens them, made again, and takes the turn.
            let other = locked_elsewhere(0);
            let asking = BigTurn::ask();
            assert!(asking.try_take().is_none(), "the other process holds the turn");
            drop(other);
            assert!(asking.try_take().is_some());
        }
    }

    #[test]
    fn lock_files_that_could_not_be_opened_are_tried_again() {
        let _serial = Serial::new();
        // A folder in the way of the turn's lock file, for a while.
        let in_the_way = folder().unwrap().join(name(0));
        std::fs::create_dir_all(&in_the_way).unwrap();
        drop(BigTurn::take());
        std::fs::remove_dir(&in_the_way).unwrap();
        let other = locked_elsewhere(0);
        let asking = BigTurn::ask();
        // Until it tries again, the turn is this process's alone.
        drop(asking.try_take().expect("no lock files to wait for"));
        TURNS.state().files = OnceCell::from(Err(Instant::now().checked_sub(REOPEN).unwrap()));
        assert!(asking.try_take().is_none(), "the other process holds the turn");
        drop(other);
        assert!(asking.try_take().is_some());
    }

    #[cfg(unix)]
    #[test]
    fn the_lock_files_are_in_a_folder_of_the_users_own() {
        use std::os::unix::fs::MetadataExt;
        let _serial = Serial::new();
        assert!(open().is_ok(), "the lock files open");
        let folder = std::fs::metadata(folder().unwrap()).unwrap();
        // Not a shared /tmp, where another user's file could be in the way.
        assert_eq!(folder.uid(), unsafe { libc::geteuid() });
        assert_eq!(folder.mode() & 0o002, 0, "others cannot write there");
    }

    /// Lock files this user cannot write, as left by a run as root that
    /// kept the user's settings folder, still take turns.  (Root may write
    /// them anyway: run as another user, this checks more.)
    #[test]
    fn lock_files_this_user_cannot_write_still_take_turns() {
        let _serial = Serial::new();
        for at in 0..LINE {
            let f = lock_file(at);
            let mut read_only = f.metadata().unwrap().permissions();
            read_only.set_readonly(true);
            f.set_permissions(read_only).unwrap();
        }
        let other = File::open(folder().unwrap().join(name(0))).unwrap();
        other.lock().unwrap();
        let asking = BigTurn::ask();
        assert!(asking.try_take().is_none(), "the other process holds the turn");
        drop(other);
        assert!(asking.try_take().is_some());
    }
}
