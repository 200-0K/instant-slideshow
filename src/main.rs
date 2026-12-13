// No console window on Windows (see `attach_console` for the command line).
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::io::{IsTerminal, Write};
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use clap::Parser;
use winit::event_loop::{EventLoop, EventLoopProxy};

use instant_slideshow::app::handoff::{self, Begin};
use instant_slideshow::app::{self, App, Launch, Options, source};
use instant_slideshow::collection::Sort;
use instant_slideshow::store::{self, Store};

/// A fast slideshow for folders of any size.
#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// A folder, a picture or video (its folder plays, starting there), or a
    /// .txt list of files.  Of several, the first that holds something to
    /// play opens.  Without one, the start screen opens.
    #[arg(value_name = "PATH")]
    paths: Vec<PathBuf>,
    /// Seconds per slide.
    #[arg(short, long)]
    duration: Option<f64>,
    /// Order: random, name, date or native (disk or list order).
    #[arg(short, long, value_parser = app::parse_sort)]
    sort: Option<Sort>,
    /// Continue the most recent slideshow (in another order with -s).
    #[arg(long, conflicts_with = "paths")]
    last: bool,
    /// Only the folder itself, not its subfolders.
    #[arg(long)]
    no_recursive: bool,
    /// The folder and its subfolders (what the start screen sets otherwise).
    #[arg(long, conflicts_with = "no_recursive")]
    recursive: bool,
    /// Import sessions from the old version's recents.json.
    #[arg(long, value_name = "FILE")]
    import: Option<PathBuf>,
    /// Serve the recent slideshows to phones and tablets on this network
    /// (a web page; no window opens).
    #[arg(long, conflicts_with_all = ["paths", "last"])]
    serve: bool,
    /// Address to serve on (with --serve); 127.0.0.1 keeps it to this computer.
    #[arg(long, default_value = "0.0.0.0", requires = "serve")]
    host: String,
    /// Port to serve on (with --serve).
    #[arg(long, default_value_t = instant_slideshow::serve::DEFAULT_PORT, requires = "serve")]
    port: u16,
    /// Access token (with --serve); by default one is made and kept.
    #[arg(long, requires = "serve")]
    token: Option<String>,
    /// Run a scripted benchmark, print its results and exit.
    #[arg(long, hide = true, value_name = "MODE", value_parser = app::bench::Mode::parse)]
    bench: Option<app::bench::Mode>,
}

fn main() {
    let started = Instant::now();
    no_dlls_from_current_folder();
    attach_console();
    tune_allocator();
    init_log();
    log_panics();
    // A crash ends the program once its window is gone; the Windows build,
    // with no terminal, then says so in a box.
    if let Err(panic) = std::panic::catch_unwind(AssertUnwindSafe(|| run(started))) {
        let what = panic.downcast_ref::<&str>().copied().or(panic.downcast_ref::<String>().map(String::as_str)).unwrap_or("a crash");
        let log = LOG.get().and_then(|l| l.path.as_ref()).map(|p| format!("\n\nThe details are in {}.", p.display())).unwrap_or_default();
        message_box(rfd::MessageLevel::Error, &format!("Instant Slideshow stopped unexpectedly: {what}{log}"));
        std::process::exit(101);
    }
}

fn run(started: Instant) {
    let cli = Cli::try_parse().unwrap_or_else(|e| {
        // Help, the version or a mistake.
        let level = if e.use_stderr() { rfd::MessageLevel::Error } else { rfd::MessageLevel::Info };
        message_box(level, &e.to_string());
        e.exit()
    });
    // Explorer's "Open with" on several files, or Enter on them, starts
    // the program once for each: the first window takes them all.
    let arrivals = match only_paths(&cli).then(|| handoff::begin(&cli.paths, started)) {
        Some(Begin::HandedOver) => return,
        Some(Begin::Taking(arrivals)) => Some(arrivals),
        Some(Begin::Alone) | None => None,
    };

    let store = Store::default_location();
    if let Some(store) = &store {
        if let Some(file) = &cli.import {
            match store::import_legacy(file) {
                Ok(sessions) => {
                    let n = sessions.len();
                    store.edit(|st| store::add_imported(st, sessions));
                    let msg = format!("Imported {n} sessions from {}", file.display());
                    println!("{msg}");
                    message_box(rfd::MessageLevel::Info, &msg);
                }
                Err(e) => fatal(&format!("Cannot import {}: {e}", file.display())),
            }
            if cli.paths.is_empty() && !cli.last {
                return;
            }
        }
        // First run after the Python version: bring its sessions along.
        let mut candidates = vec![PathBuf::from("recents.json")];
        if let Some(dir) = std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.to_path_buf())) {
            candidates.insert(0, dir.join("recents.json"));
        }
        if let Some(n) = store::import_legacy_once(store, &candidates) {
            log::info!("imported {n} sessions from the previous version");
        }
    }
    if cli.serve {
        let Some(store) = store else { fatal("No settings folder: there are no slideshows to serve.") };
        alloc_console();
        let opts = instant_slideshow::serve::Options { host: cli.host, port: cli.port, token: cli.token };
        if let Err(e) = instant_slideshow::serve::run(store, opts) {
            fatal(&e.to_string());
        }
        return;
    }
    let state = store.as_ref().map(Store::load).unwrap_or_default();

    // Explorer passes every file dropped onto the exe or its shortcut, or
    // sent to it, at once.
    let launch = if !cli.paths.is_empty() {
        match app::first_playable(&cli.paths) {
            Ok((target, note)) => {
                let mut s = source::open_session(&target, &state, cli.sort);
                apply_cli(&cli, &mut s);
                let start = source::start_opened(&target, &s);
                Launch::Show(s, start, note)
            }
            // A script learns from the exit code; "Open with" or a stale
            // shortcut gets the start screen saying why.
            Err(e) => {
                eprintln!("{e}");
                if CONSOLE.load(Ordering::Relaxed) {
                    std::process::exit(2);
                }
                Launch::Error(e)
            }
        }
    } else if cli.last {
        match state.recents.first() {
            Some(last) => {
                // In another order, from the picture it stopped at.
                let mut s = match cli.sort {
                    Some(sort) if sort != last.sort => source::reorder(last, last.last_path.clone(), &state, sort),
                    _ => last.clone(),
                };
                apply_cli(&cli, &mut s);
                let start = source::start(&s);
                Launch::Show(s, start, None)
            }
            None => Launch::Picker,
        }
    } else {
        Launch::Picker
    };

    let event_loop = match EventLoop::<app::UserEvent>::with_user_event().build() {
        Ok(l) => l,
        Err(e) => fatal(&format!("Cannot open a window: {e}")),
    };
    end_on_signals(event_loop.create_proxy());
    let mut app = App::new(&event_loop, store, state, Options { bench: cli.bench }, started);
    // Scanning and decoding start before the window exists.
    app.launch(launch);
    if let Some(arrivals) = arrivals {
        app.listen(arrivals, cli.paths.clone());
    }
    // The terminal may close while the window stays: let go of it, or
    // closing it would end the slideshow unsaved.  Logs and benchmark
    // results still need it.
    if cli.bench.is_none() && std::env::var_os("RUST_LOG").is_none() {
        free_console();
    }
    if let Err(e) = event_loop.run_app(&mut app) {
        fatal(&e.to_string());
    }
    if let Some(e) = app.failure() {
        fatal(&format!("Instant Slideshow cannot start: {e}"));
    }
}

/// Whether the command line holds paths and nothing else, as Explorer's
/// launches do: only those take part in a hand-over (see `handoff`).
fn only_paths(cli: &Cli) -> bool {
    let Cli { paths, duration, sort, last: _, no_recursive, recursive, import, serve: _, host: _, port: _, token: _, bench } = cli;
    !paths.is_empty() && duration.is_none() && sort.is_none() && !no_recursive && !recursive && import.is_none() && bench.is_none()
}

fn apply_cli(cli: &Cli, s: &mut store::Session) {
    if let Some(d) = cli.duration {
        s.duration = store::clamp_duration(d);
    }
    if cli.no_recursive || cli.recursive {
        s.set_recursive(cli.recursive);
    }
}

/// Whether stderr reaches a terminal.
static CONSOLE: AtomicBool = AtomicBool::new(false);

/// Report an error that ends the program, where the user can see it, and
/// exit.
fn fatal(msg: &str) -> ! {
    eprintln!("{msg}");
    if let Some(log) = LOG.get() {
        log.to_file(log::Level::Error, "instant_slideshow", &msg);
    }
    message_box(rfd::MessageLevel::Error, msg);
    std::process::exit(1);
}

/// A Windows build started without a terminal has nowhere to print: it
/// shows messages in a box instead.
fn message_box(level: rfd::MessageLevel, msg: &str) {
    if cfg!(windows) && !CONSOLE.load(Ordering::Relaxed) {
        rfd::MessageDialog::new().set_level(level).set_title("Instant Slideshow").set_description(msg).show();
    }
}

/// Windows looks for a DLL in the current folder too, after the system's:
/// "Open with" makes that the folder of the picture opened, where a planted
/// vulkan-1.dll or mpv-2.dll would run with the user's rights.  This takes
/// it out of the search for everything the program loads, libmpv's own
/// imports included, and keeps PATH, where an installed mpv may be.
fn no_dlls_from_current_folder() {
    #[cfg(windows)]
    {
        use windows::Win32::System::LibraryLoader::SetDllDirectoryW;
        // SAFETY: a plain call with a static string.
        let _ = unsafe { SetDllDirectoryW(windows::core::w!("")) };
    }
}

/// Started from a terminal, a Windows GUI program can still print to it.
fn attach_console() {
    #[cfg(windows)]
    {
        use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
        // Fails harmlessly when there is no console (started from Explorer).
        // SAFETY: a plain call.
        let _ = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
    }
    CONSOLE.store(std::io::stderr().is_terminal(), Ordering::Relaxed);
}

/// Let go of the terminal the window was started from: Windows ends every
/// program attached to a console when it closes.
fn free_console() {
    // SAFETY: a plain call; errors from here on go to a box.
    #[cfg(all(windows, not(debug_assertions)))]
    if unsafe { windows::Win32::System::Console::FreeConsole() }.is_ok() {
        CONSOLE.store(false, Ordering::Relaxed);
    }
}

/// SIGTERM (a logout, a shutdown, `kill`), SIGINT (Ctrl+C) and SIGHUP (the
/// terminal closed) end the window as closing it does, so that where the
/// slideshow got to is saved; a second one ends it at once.  One that was
/// ignored when the slideshow started (`nohup`) stays ignored.  The handler
/// only writes a byte, which a thread waiting for it passes on.
#[cfg(unix)]
fn end_on_signals(proxy: EventLoopProxy<app::UserEvent>) {
    use std::io::Read;
    use std::os::fd::IntoRawFd;
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::AtomicI32;

    static NOTE: AtomicI32 = AtomicI32::new(-1);
    extern "C" fn note(_: libc::c_int) {
        // SAFETY: write is async-signal-safe, and the socket never blocks.
        let _ = unsafe { libc::write(NOTE.load(Ordering::Relaxed), [0u8].as_ptr().cast(), 1) };
    }
    let ignored = |s| {
        // SAFETY: only reads the signal's action.
        unsafe {
            let mut was: libc::sigaction = std::mem::zeroed();
            libc::sigaction(s, std::ptr::null(), &mut was) == 0 && was.sa_sigaction == libc::SIG_IGN
        }
    };
    let signals: Vec<libc::c_int> = [libc::SIGTERM, libc::SIGINT, libc::SIGHUP].into_iter().filter(|&s| !ignored(s)).collect();
    let Ok((mut rx, tx)) = UnixStream::pair() else { return };
    if tx.set_nonblocking(true).is_err() {
        return;
    }
    NOTE.store(tx.into_raw_fd(), Ordering::Relaxed);
    let caught = signals.clone();
    let wait = move || {
        if rx.read(&mut [0]).is_ok_and(|n| n > 0) {
            for s in caught {
                // SAFETY: back to the default action.
                unsafe { libc::signal(s, libc::SIG_DFL) };
            }
            let _ = proxy.send_event(app::UserEvent::Quit);
        }
    };
    if std::thread::Builder::new().name("signals".into()).spawn(wait).is_ok() {
        for s in signals {
            // SAFETY: the handler only writes to the socket.
            unsafe { libc::signal(s, note as extern "C" fn(libc::c_int) as libc::sighandler_t) };
        }
    }
}

#[cfg(not(unix))]
fn end_on_signals(_: EventLoopProxy<app::UserEvent>) {}

/// A console of its own for `--serve` when its output would go nowhere
/// (started from a shortcut): it shows the link, and closing it stops the
/// server.
fn alloc_console() {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        if std::io::stdout().as_raw_handle().is_null() {
            // SAFETY: a plain call; the standard handles then lead to it.
            let _ = unsafe { windows::Win32::System::Console::AllocConsole() };
        }
    }
}

/// glibc raises its mmap threshold each time a large block is freed, after
/// which decoded images (megabytes each) come from the heap and fragment
/// it: memory then creeps up over a long slideshow.  A fixed threshold keeps
/// every image buffer a mapping of its own, returned to the system on free.
fn tune_allocator() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        unsafe extern "C" {
            fn mallopt(param: i32, value: i32) -> i32;
        }
        const M_MMAP_THRESHOLD: i32 = -3;
        // SAFETY: called before any other thread exists.
        unsafe { mallopt(M_MMAP_THRESHOLD, 1 << 20) };
    }
}

/// Log to stderr in debug builds and when `RUST_LOG` is set, and warnings
/// and errors (and panics) also to `log.txt` next to the settings, so there
/// is something to send when the window build misbehaves.
fn init_log() {
    let level = match std::env::var("RUST_LOG").ok().as_deref() {
        Some("trace") => log::LevelFilter::Trace,
        Some("debug") => log::LevelFilter::Debug,
        Some("info") => log::LevelFilter::Info,
        Some(_) => log::LevelFilter::Warn,
        None if cfg!(debug_assertions) => log::LevelFilter::Info,
        None => log::LevelFilter::Warn,
    };
    let path = Store::default_location().map(|s| s.path().with_file_name("log.txt"));
    let logger = LOG.get_or_init(|| Logger { level, started: Instant::now(), path, file: Mutex::new(None) });
    if log::set_logger(logger).is_ok() {
        log::set_max_level(level);
    }
}

static LOG: OnceLock<Logger> = OnceLock::new();

struct Logger {
    level: log::LevelFilter,
    started: Instant,
    path: Option<PathBuf>,
    /// Opened at the first message, so a quiet run leaves no file; with the
    /// room left in it.
    file: Mutex<Option<(std::fs::File, u64)>>,
}

/// The log file starts over at start-up once it is this big, and takes no
/// more than this in one run.
const LOG_LIMIT: u64 = 1 << 20;

impl Logger {
    /// Add a line to the log file, which the window and the web server may
    /// share.
    fn to_file(&self, level: log::Level, target: &str, msg: &dyn std::fmt::Display) {
        let Some(path) = &self.path else { return };
        let mut file = self.file.lock().unwrap_or_else(|e| e.into_inner());
        if file.is_none() {
            let fresh = std::fs::metadata(path).is_ok_and(|m| m.len() > LOG_LIMIT);
            let _ = std::fs::create_dir_all(path.parent().unwrap_or(path));
            let opened = std::fs::OpenOptions::new().create(true).append(!fresh).write(true).truncate(fresh).open(path);
            *file = opened.ok().map(|f| (f, LOG_LIMIT));
        }
        if let Some((f, room)) = file.as_mut() {
            let now = jiff::Timestamp::now().to_zoned_datetime(jiff::tz::TimeZone::system()).strftime("%Y-%m-%d %H:%M:%S");
            let line = format!("[{now} {} {level} {target}] {msg}\n", std::process::id());
            if let Some(left) = room.checked_sub(line.len() as u64) {
                *room = left;
                let _ = f.write_all(line.as_bytes());
            }
        }
    }
}

impl log::Log for Logger {
    fn enabled(&self, m: &log::Metadata) -> bool {
        m.level() <= self.level && (m.target().starts_with("instant_slideshow") || m.level() <= log::Level::Warn)
    }

    fn log(&self, r: &log::Record) {
        if self.enabled(r.metadata()) {
            let t = self.started.elapsed().as_secs_f64();
            eprintln!("[{t:8.3} {} {}] {}", r.level(), r.target(), r.args());
        }
        if r.level() <= log::Level::Warn {
            self.to_file(r.level(), r.target(), r.args());
        }
    }

    fn flush(&self) {}
}

/// Panics go to stderr as usual, and to the log file.
fn log_panics() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        default(info);
        if let Some(log) = LOG.get() {
            let thread = std::thread::current();
            log.to_file(log::Level::Error, "panic", &format_args!("thread '{}' {info}", thread.name().unwrap_or("?")));
        }
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("instant-slideshow").chain(args.iter().copied()))
    }

    /// Explorer starts the program once with every file dropped onto it.
    #[test]
    fn several_paths_are_taken() {
        let cli = parse(&["a.jpg", "-d", "5", "b.jpg", r"C:\Photos"]).unwrap();
        assert_eq!(cli.paths, [PathBuf::from("a.jpg"), "b.jpg".into(), r"C:\Photos".into()]);
        assert_eq!(cli.duration, Some(5.0));
        assert!(parse(&[]).unwrap().paths.is_empty());
    }

    #[test]
    fn paths_conflict_with_last_and_serve() {
        for args in [&["--last", "a.jpg"][..], &["a.jpg", "b.jpg", "--last"], &["--serve", "a.jpg"], &["--serve", "--last"]] {
            assert_eq!(parse(args).err().map(|e| e.kind()), Some(clap::error::ErrorKind::ArgumentConflict), "{args:?}");
        }
        assert!(parse(&["--last", "-s", "name"]).is_ok());
        assert!(parse(&["--serve", "--port", "9000"]).is_ok());
        assert!(parse(&["--import", "recents.json", "a.jpg", "b.jpg"]).is_ok());
    }

    #[test]
    fn only_a_launch_with_nothing_but_paths_hands_over() {
        assert!(only_paths(&parse(&["a.jpg"]).unwrap()));
        assert!(only_paths(&parse(&["a.jpg", r"C:\Photos"]).unwrap()));
        for args in
            [&[][..], &["-d", "5", "a.jpg"], &["a.jpg", "-s", "name"], &["--no-recursive", "a.jpg"], &["--bench", "startup", "a.jpg"]]
        {
            assert!(!only_paths(&parse(args).unwrap()), "{args:?}");
        }
    }

    #[test]
    fn the_first_path_that_plays_opens_with_a_note() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["b.jpg", "c.png", "notes.docx"] {
            std::fs::write(dir.path().join(name), b"").unwrap();
        }
        let paths: Vec<PathBuf> = ["gone.jpg", "notes.docx", "b.jpg", "c.png"].iter().map(|n| dir.path().join(n)).collect();
        let (target, note) = app::first_playable(&paths).unwrap();
        assert_eq!(target.start_file, Some(dir.path().join("b.jpg")));
        assert_eq!(note.as_deref(), Some("Opened b.jpg: drop one folder or file at a time"));
        // One path is no news.
        let (target, note) = app::first_playable(&paths[3..]).unwrap();
        assert_eq!((target.start_file, note), (Some(dir.path().join("c.png")), None));
        // None plays: why the first does not.
        let why = app::first_playable(&paths[..2]).err().unwrap();
        assert!(why.starts_with("Cannot open") && why.contains("gone.jpg"), "{why}");
    }

    /// A list or folder with nothing to play does not stand in the way of
    /// the path after it; with nothing better, it opens as one path would.
    #[test]
    fn lists_and_folders_with_nothing_to_play_are_passed_over() {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        std::fs::create_dir_all(at("empty")).unwrap();
        std::fs::create_dir_all(at("docs/sub")).unwrap();
        std::fs::create_dir_all(at("deep/2024/05")).unwrap();
        std::fs::create_dir_all(at("hidden/.thumbnails")).unwrap();
        for name in ["b.jpg", "docs/readme.md", "docs/sub/notes.pdf", "deep/2024/05/c.png", "hidden/.thumbnails/t.png", "hidden/.x.jpg"] {
            std::fs::write(at(name), b"").unwrap();
        }
        let lists = [
            ("notes.txt", "Shopping list\nmilk\neggs\n".to_owned()),
            ("blank.txt", String::new()),
            ("missing.m3u", format!("#EXTM3U\n{}\ngone.jpg\n", at("gone.png").display())),
            ("photos.txt", format!("# mine\nb.jpg\n{}\n", at("gone.png").display())),
        ];
        for (name, text) in &lists {
            std::fs::write(at(name), text).unwrap();
        }
        let first = |names: &[&str]| {
            let paths: Vec<PathBuf> = names.iter().map(|n| at(n)).collect();
            app::first_playable(&paths).map(|(t, note)| (t.source, t.start_file, note.unwrap_or_default()))
        };
        let b = (dir.path().to_path_buf(), Some(at("b.jpg")), "Opened b.jpg: drop one folder or file at a time".to_owned());
        for before in ["notes.txt", "blank.txt", "missing.m3u", "empty", "docs", "hidden", "gone.jpg"] {
            assert_eq!(first(&[before, "b.jpg"]), Ok(b.clone()), "{before} first");
        }
        assert_eq!(first(&["notes.txt", "empty", "gone.jpg", "docs", "b.jpg", "photos.txt"]), Ok(b));
        // A list or folder that does hold something opens, subfolders too.
        assert_eq!(first(&["notes.txt", "photos.txt", "b.jpg"]).unwrap().0, at("photos.txt"));
        assert_eq!(first(&["empty", "deep", "b.jpg"]).unwrap().0, at("deep"));
        // Nothing plays: the first that opens at all, as on its own.
        let none = first(&["gone.jpg", "notes.txt", "empty"]).unwrap();
        assert_eq!((none.0, none.2.as_str()), (at("notes.txt"), "Opened notes.txt: drop one folder or file at a time"));
        assert_eq!(first(&["empty"]).unwrap(), (at("empty"), None, String::new()));
        assert!(first(&["gone.jpg", "nope"]).unwrap_err().contains("gone.jpg"));
    }

    /// Paths another launch hands over move the window on only when what
    /// it opened for its own could not play.
    #[test]
    fn handed_over_paths_open_only_what_the_window_could_not() {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        std::fs::create_dir_all(at("x")).unwrap();
        for name in ["a.jpg", "b.jpg", "x/c.png"] {
            std::fs::write(at(name), b"").unwrap();
        }
        std::fs::write(at("notes.txt"), "milk\n").unwrap();
        let rechoose = |names: &[&str], on_screen: Option<PathBuf>| {
            let paths: Vec<PathBuf> = names.iter().map(|n| at(n)).collect();
            app::rechoose(&paths, on_screen.as_deref()).map(|(t, note)| (t.map(|t| t.source), note))
        };
        let note = |name: &str| format!("Opened {name}: drop one folder or file at a time");
        // Its own picture plays: what arrives is only noted.
        assert_eq!(rechoose(&["a.jpg", "b.jpg"], Some(dir.path().into())), Some((None, note("a.jpg"))));
        assert_eq!(rechoose(&["x", "a.jpg"], Some(at("x"))), Some((None, note("x"))));
        // Its own did not open, or holds nothing: the first that plays opens.
        assert_eq!(rechoose(&["gone.jpg", "x/c.png"], None), Some((Some(at("x")), note("c.png"))));
        assert_eq!(rechoose(&["notes.txt", "b.jpg"], Some(at("notes.txt"))), Some((Some(dir.path().to_path_buf()), note("b.jpg"))));
        // Nothing opens at all: nothing changes.
        assert_eq!(rechoose(&["gone.jpg", "nope"], None), None);
    }
}
