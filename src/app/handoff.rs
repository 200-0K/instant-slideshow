//! Explorer's "Open with" on several selected files, or Enter on them,
//! starts the program once for each file, all at the same moment.  Those
//! launches make one window: the first takes the paths of the others for
//! a moment after it started (`WINDOW`), over a named pipe of the user's
//! own on this desktop, and they end.  What the window does with them is
//! `app::Burst`'s to say.  A launch after that opens a window of its own,
//! as before, so that several slideshows can still play at once; so does
//! one that cannot hand over for any reason.  Windows only: elsewhere
//! every launch opens its own window.

use std::path::PathBuf;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use crate::media::loader::Wake;

/// How long after it started a window takes other launches' paths.
/// Explorer starts all of them within a second or so.
#[cfg(windows)]
const WINDOW: std::time::Duration = std::time::Duration::from_secs(3);

/// What a launch with paths, and no options, does first.
pub enum Begin {
    /// A window opened a moment ago took the paths: this launch ends.
    HandedOver,
    /// This launch opens the window, and takes other launches' paths for
    /// a moment.
    Taking(Arrivals),
    /// It opens a window of its own.
    Alone,
}

/// Paths that other launches handed to this window.
pub struct Arrivals {
    rx: Receiver<Handed>,
    wake: Arc<OnceLock<Wake>>,
}

/// One launch's paths, and when they came: launches close together are
/// one gesture.
pub type Handed = (Instant, Vec<PathBuf>);

impl Arrivals {
    /// Wake the event loop with `wake` when paths arrive.
    pub fn wake_with(&self, wake: Wake) {
        let _ = self.wake.set(wake);
    }

    /// The launches that handed over since last asked, in turn, and
    /// whether more may come.
    pub fn take(&self) -> (Vec<Handed>, bool) {
        let mut launches = Vec::new();
        loop {
            match self.rx.try_recv() {
                Ok(l) => launches.push(l),
                Err(TryRecvError::Empty) => return (launches, true),
                Err(TryRecvError::Disconnected) => return (launches, false),
            }
        }
    }
}

/// The listener's end of `Arrivals`.
#[cfg(any(windows, test))]
struct Inbound {
    tx: std::sync::mpsc::Sender<Handed>,
    wake: Arc<OnceLock<Wake>>,
}

#[cfg(any(windows, test))]
impl Inbound {
    /// Pass paths on to the window: whether it is still there to take
    /// them.
    fn deliver(&self, paths: Vec<PathBuf>) -> bool {
        let taken = self.tx.send((Instant::now(), paths)).is_ok();
        if taken && let Some(wake) = self.wake.get() {
            wake();
        }
        taken
    }
}

#[cfg(any(windows, test))]
fn channel() -> (Inbound, Arrivals) {
    let (tx, rx) = std::sync::mpsc::channel();
    let wake = Arc::new(OnceLock::new());
    (Inbound { tx, wake: wake.clone() }, Arrivals { rx, wake })
}

/// A launch's paths as one message: each in UTF-16, ended by a 0.
#[cfg(any(windows, test))]
fn encode<'a>(paths: impl IntoIterator<Item = &'a [u16]>) -> Vec<u8> {
    paths.into_iter().flat_map(|p| p.iter().chain(&[0])).flat_map(|u| u.to_le_bytes()).collect()
}

#[cfg(any(windows, test))]
fn decode(message: &[u8]) -> Vec<Vec<u16>> {
    let units: Vec<u16> = message.as_chunks::<2>().0.iter().map(|&b| u16::from_le_bytes(b)).collect();
    units.split(|&u| u == 0).filter(|p| !p.is_empty()).map(<[u16]>::to_vec).collect()
}

/// What a launch hands over: its paths, made absolute here, as the window
/// would read a relative one in its own current folder.  No disk is asked.
#[cfg(any(windows, test))]
fn message(paths: &[PathBuf]) -> Vec<u8> {
    let wide: Vec<Vec<u16>> = paths.iter().map(|p| wide(&std::path::absolute(p).unwrap_or_else(|_| p.clone()))).collect();
    encode(wide.iter().map(Vec::as_slice))
}

#[cfg(windows)]
fn wide(path: &std::path::Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().collect()
}

#[cfg(all(test, not(windows)))]
fn wide(path: &std::path::Path) -> Vec<u16> {
    path.to_string_lossy().encode_utf16().collect()
}

/// Hand `paths` to a window that started a moment ago, or become that
/// window.  `started` is when this launch started.
#[cfg(windows)]
pub fn begin(paths: &[PathBuf], started: Instant) -> Begin {
    let Some(name) = pipe::name() else { return Begin::Alone };
    let message = message(paths);
    // Launches that start together may all find no window yet: the one
    // that makes the pipe first is it, and the others hand over to it.
    for _ in 0..2 {
        match pipe::hand_over(&name, message.clone()) {
            Some(true) => {
                log::info!("handed over to the window that opened a moment ago");
                return Begin::HandedOver;
            }
            Some(false) => return Begin::Alone,
            None => {}
        }
        if let Some(server) = pipe::Server::create(&name) {
            log::info!("taking the paths of other launches for {} s", WINDOW.as_secs());
            let (inbound, arrivals) = channel();
            let until = started + WINDOW;
            let serve = move || server.serve(until, |paths| inbound.deliver(paths));
            return match std::thread::Builder::new().name("handoff".into()).spawn(serve) {
                Ok(_) => Begin::Taking(arrivals),
                Err(_) => Begin::Alone,
            };
        }
    }
    Begin::Alone
}

#[cfg(not(windows))]
pub fn begin(_: &[PathBuf], _: Instant) -> Begin {
    Begin::Alone
}

#[cfg(windows)]
mod pipe {
    use std::ffi::OsString;
    use std::io::{Read, Write};
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use windows::Win32::Foundation::{
        CloseHandle, ERROR_IO_PENDING, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, HANDLE, HLOCAL, LocalFree, WAIT_OBJECT_0,
    };
    use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
    use windows::Win32::Storage::FileSystem::{
        FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX, ReadFile, WriteFile,
    };
    use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
    use windows::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeServerProcessId, PIPE_READMODE_MESSAGE,
        PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_MESSAGE, PIPE_WAIT,
    };
    use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    use windows::Win32::System::Threading::{
        CreateEventW, GetCurrentProcess, GetCurrentProcessId, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
        WaitForSingleObject,
    };
    use windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;
    use windows::core::{PCWSTR, PWSTR};

    use super::decode;

    /// How long a launch tries to hand over, in all.
    const HAND_OVER_WAIT: Duration = Duration::from_secs(2);
    /// How long a launch that connected has to say what it opens, and then
    /// to read the answer.
    const LAUNCH_WAIT: Duration = Duration::from_secs(1);
    /// The longest message: a command line holds at most 32767 characters.
    const MESSAGE_MAX: usize = 1 << 17;

    /// The pipe of this user's launches on this desktop:
    /// `\\.\pipe\InstantSlideshow-<session>-<user's SID>`.
    pub fn name() -> Option<String> {
        let mut session = 0u32;
        // SAFETY: a plain call with a place for its answer.
        unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) }.ok()?;
        // SAFETY: the pseudo handle needs no closing.
        let me = user(unsafe { GetCurrentProcess() })?;
        Some(format!(r"\\.\pipe\InstantSlideshow-{session}-{me}"))
    }

    /// The user `process` runs as: the text of its SID.
    fn user(process: HANDLE) -> Option<String> {
        // SAFETY: each call gets buffers of the sizes it is told; the token
        // is closed and the SID's text freed once read.
        unsafe {
            let mut token = HANDLE::default();
            OpenProcessToken(process, TOKEN_QUERY, &mut token).ok()?;
            // TOKEN_USER and the SID it points into, aligned for the pointer.
            let mut user = [0usize; 64];
            let mut len = 0u32;
            let read = GetTokenInformation(token, TokenUser, Some(user.as_mut_ptr().cast()), size_of_val(&user) as u32, &mut len);
            let _ = CloseHandle(token);
            read.ok()?;
            let mut sid = PWSTR::null();
            ConvertSidToStringSidW((*user.as_ptr().cast::<TOKEN_USER>()).User.Sid, &mut sid).ok()?;
            let text = sid.to_string().ok();
            LocalFree(Some(HLOCAL(sid.0.cast())));
            text
        }
    }

    /// The process of the window at the other end of `pipe`, if it runs as
    /// this user: any program may make a pipe of any name first.
    fn ours(pipe: &std::fs::File) -> Option<u32> {
        let mut pid = 0u32;
        // SAFETY: `pipe` is an open pipe; the process handle is closed once
        // read.
        unsafe {
            GetNamedPipeServerProcessId(HANDLE(pipe.as_raw_handle()), &mut pid).ok()?;
            let server = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
            let theirs = user(server);
            let _ = CloseHandle(server);
            (theirs.is_some() && theirs == user(GetCurrentProcess())).then_some(pid)
        }
    }

    /// Hand `message` to the window at the pipe `name`: whether it took it,
    /// or None if there is no such window.  It gives up after
    /// HAND_OVER_WAIT, as if refused.
    pub fn hand_over(name: &str, message: Vec<u8>) -> Option<bool> {
        let until = Instant::now() + HAND_OVER_WAIT;
        let name = name.to_owned();
        crate::app::source::within(until, move || send(&name, &message, until)).unwrap_or(Some(false))
    }

    fn send(name: &str, message: &[u8], until: Instant) -> Option<bool> {
        let mut pipe = loop {
            match std::fs::OpenOptions::new().read(true).write(true).open(name) {
                Ok(pipe) => break pipe,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
                // The window is taking another launch's paths.
                Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY.0 as i32) && Instant::now() < until => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => return Some(false),
            }
        };
        let Some(window) = ours(&pipe) else { return Some(false) };
        // The user opened something: the window may come to the front.
        // Windows lets it only if this launch, which the user started,
        // passes that on, and before the window tries.  It fails harmlessly
        // when this launch may not either.
        // SAFETY: a plain call.
        let _ = unsafe { AllowSetForegroundWindow(window) };
        Some(pipe.write_all(message).is_ok() && pipe.read(&mut [0]).is_ok_and(|n| n == 1))
    }

    /// The pipe's one instance, overlapped so that every wait on it ends
    /// in time, and the event its operations signal.
    pub struct Server {
        pipe: HANDLE,
        event: HANDLE,
    }

    // SAFETY: the handles are used by one thread at a time.
    unsafe impl Send for Server {}

    impl Drop for Server {
        fn drop(&mut self) {
            // SAFETY: both handles are ours, and no operation is under way.
            unsafe {
                let _ = CloseHandle(self.pipe);
                let _ = CloseHandle(self.event);
            }
        }
    }

    impl Server {
        /// The pipe, if no other window has it: the first instance of a
        /// name is the only one.  Only this computer's programs may connect,
        /// and the default security lets only this user's write to it.
        pub fn create(name: &str) -> Option<Server> {
            let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
            // SAFETY: `wide` is a terminated string that outlives the call.
            unsafe {
                let pipe = CreateNamedPipeW(
                    PCWSTR(wide.as_ptr()),
                    PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE | FILE_FLAG_OVERLAPPED,
                    PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                    1,
                    512,
                    MESSAGE_MAX as u32,
                    0,
                    None,
                );
                if pipe.is_invalid() {
                    return None;
                }
                match CreateEventW(None, true, false, PCWSTR::null()) {
                    Ok(event) => Some(Server { pipe, event }),
                    Err(_) => {
                        let _ = CloseHandle(pipe);
                        None
                    }
                }
            }
        }

        /// Take launches' paths until `until`, passing each launch's to
        /// `deliver`, and answer the launch once delivered.  The pipe goes
        /// when this returns.
        pub fn serve(self, until: Instant, deliver: impl Fn(Vec<PathBuf>) -> bool) {
            let mut message = vec![0u8; MESSAGE_MAX];
            while Instant::now() < until && self.connect(until) {
                let soon = Instant::now() + LAUNCH_WAIT;
                if let Some(n) = self.read(&mut message, soon) {
                    let paths: Vec<PathBuf> = decode(&message[..n]).iter().map(|p| OsString::from_wide(p).into()).collect();
                    log::info!("paths from another launch: {}", paths.len());
                    // The answer must be read before the launch is let go,
                    // which would drop it: the launch closes its end then.
                    if !paths.is_empty() && deliver(paths) && self.write(&[1], soon) {
                        let _ = self.read(&mut [0], soon);
                    }
                }
                // SAFETY: a plain call on our pipe.
                let _ = unsafe { DisconnectNamedPipe(self.pipe) };
            }
        }

        /// Wait until `until` for a launch to connect.
        fn connect(&self, until: Instant) -> bool {
            let mut ov = OVERLAPPED { hEvent: self.event, ..Default::default() };
            // SAFETY: `ov` lives until `finish` has seen the operation end.
            match unsafe { ConnectNamedPipe(self.pipe, Some(&raw mut ov)) } {
                // It connected before this asked.
                Err(e) if e.code() == ERROR_PIPE_CONNECTED.to_hresult() => true,
                begun => self.finish(&mut ov, begun, until).is_some(),
            }
        }

        /// Read one message into `buf` by `until`: its length.
        fn read(&self, buf: &mut [u8], until: Instant) -> Option<usize> {
            let mut ov = OVERLAPPED { hEvent: self.event, ..Default::default() };
            // SAFETY: `buf` and `ov` live until `finish` has seen the read
            // end.
            let begun = unsafe { ReadFile(self.pipe, Some(buf), None, Some(&raw mut ov)) };
            self.finish(&mut ov, begun, until).map(|n| n as usize)
        }

        fn write(&self, data: &[u8], until: Instant) -> bool {
            let mut ov = OVERLAPPED { hEvent: self.event, ..Default::default() };
            // SAFETY: `data` and `ov` live until `finish` has seen the write
            // end.
            let begun = unsafe { WriteFile(self.pipe, Some(data), None, Some(&raw mut ov)) };
            self.finish(&mut ov, begun, until).is_some()
        }

        /// See an operation begun with `ov` to its end, waiting for it until
        /// `until` and cancelling it then: the bytes it moved, if it
        /// succeeded.
        fn finish(&self, ov: &mut OVERLAPPED, begun: windows::core::Result<()>, until: Instant) -> Option<u32> {
            match begun {
                Ok(()) => {}
                Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {
                    let ms = until.saturating_duration_since(Instant::now()).as_millis().min(60_000) as u32;
                    // SAFETY: the event is ours; `ov` is the operation's.
                    unsafe {
                        if WaitForSingleObject(self.event, ms) != WAIT_OBJECT_0 {
                            let _ = CancelIoEx(self.pipe, Some(std::ptr::from_ref(ov)));
                        }
                    }
                }
                Err(_) => return None,
            }
            let mut moved = 0u32;
            // SAFETY: this waits for the operation to end (done or
            // cancelled), after which its buffer and `ov` may go.
            unsafe { GetOverlappedResult(self.pipe, ov, &mut moved, true) }.ok().map(|()| moved)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_launch_message_holds_its_paths() {
        let paths: Vec<Vec<u16>> =
            [r"C:\Photos\a b.jpg", "D:\\été\\ü.png", r"\\nas\share\x"].iter().map(|p| p.encode_utf16().collect()).collect();
        let message = encode(paths.iter().map(Vec::as_slice));
        assert_eq!(decode(&message), paths);
        assert!(decode(&[]).is_empty());
        // Cut short or padded, it still yields whole paths only.
        assert_eq!(decode(&message[..message.len() - 1]), paths);
        assert_eq!(decode(&[message.as_slice(), &[0, 0, 0, 0, 7]].concat()), paths);
    }

    /// The window resolves a relative path in its own current folder, which
    /// is not the launch's.
    #[test]
    fn a_launch_hands_over_its_paths_absolute() {
        let here = std::env::current_dir().unwrap();
        let elsewhere = here.join("x").join("a b.jpg");
        let sent: Vec<PathBuf> =
            decode(&message(&["b.jpg".into(), elsewhere.clone()])).iter().map(|p| String::from_utf16(p).unwrap().into()).collect();
        assert_eq!(sent, [here.join("b.jpg"), elsewhere]);
    }

    #[test]
    fn arrivals_reach_the_window_and_wake_it() {
        let start = Instant::now();
        let (inbound, arrivals) = channel();
        // Before the window is there to wake, they wait.
        assert!(inbound.deliver(vec!["a.jpg".into()]));
        let woken = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = woken.clone();
        arrivals.wake_with(Arc::new(move || {
            count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }));
        assert!(inbound.deliver(vec!["b.jpg".into(), "c".into()]));
        assert_eq!(woken.load(std::sync::atomic::Ordering::Relaxed), 1);
        // Each launch's paths, in turn, with when they came.
        let (launches, more) = arrivals.take();
        assert!(more);
        assert_eq!(
            launches.iter().map(|(_, p)| p.clone()).collect::<Vec<_>>(),
            [vec![PathBuf::from("a.jpg")], vec!["b.jpg".into(), "c".into()]]
        );
        assert!(start <= launches[0].0 && launches[0].0 <= launches[1].0 && launches[1].0 <= Instant::now());
        assert!(arrivals.take().0.is_empty());
        // The window's moment is over.
        drop(inbound);
        assert_eq!(arrivals.take(), (vec![], false));
        // A window that closed takes nothing: the launch opens its own.
        let (inbound, arrivals) = channel();
        drop(arrivals);
        assert!(!inbound.deliver(vec!["a.jpg".into()]));
    }
}
