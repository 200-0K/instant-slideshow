// No console window on Windows (see `attach_console` for the command line).
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::path::PathBuf;
use std::time::Instant;

use clap::Parser;
use winit::event_loop::EventLoop;

use instant_slideshow::app::{self, App, Launch, Options, source};
use instant_slideshow::collection::Sort;
use instant_slideshow::store::{self, Store};

/// A fast slideshow for folders of any size.
#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// A folder, a picture or video (its folder plays, starting there), or a
    /// .txt list of files.  Without one, the start screen opens.
    path: Option<PathBuf>,
    /// Seconds per slide.
    #[arg(short, long)]
    duration: Option<f64>,
    /// Order: random, name, date or native (disk or list order).
    #[arg(short, long, value_parser = app::parse_sort)]
    sort: Option<Sort>,
    /// Continue the most recent slideshow (in another order with -s).
    #[arg(long, conflicts_with = "path")]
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
    #[arg(long, conflicts_with_all = ["path", "last"])]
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
    attach_console();
    tune_allocator();
    let cli = Cli::parse();
    init_log();

    let store = Store::default_location();
    if let Some(store) = &store {
        if let Some(file) = &cli.import {
            match store::import_legacy(file) {
                Ok(sessions) => {
                    let n = sessions.len();
                    store.edit(|st| store::add_imported(st, sessions));
                    println!("Imported {n} sessions from {}", file.display());
                }
                Err(e) => {
                    eprintln!("Cannot import {}: {e}", file.display());
                    std::process::exit(1);
                }
            }
            if cli.path.is_none() && !cli.last {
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
        let Some(store) = store else {
            eprintln!("No settings folder: there are no slideshows to serve.");
            std::process::exit(1);
        };
        let opts = instant_slideshow::serve::Options { host: cli.host, port: cli.port, token: cli.token };
        if let Err(e) = instant_slideshow::serve::run(store, opts) {
            eprintln!("{e}");
            std::process::exit(1);
        }
        return;
    }
    let state = store.as_ref().map(Store::load).unwrap_or_default();

    let launch = if let Some(path) = &cli.path {
        match source::classify(path) {
            Ok(target) => {
                let mut s = source::open_session(&target, &state, cli.sort);
                apply_cli(&cli, &mut s);
                Launch::Show(s)
            }
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(2);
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
                Launch::Show(s)
            }
            None => Launch::Picker,
        }
    } else {
        Launch::Picker
    };

    let event_loop = match EventLoop::<app::UserEvent>::with_user_event().build() {
        Ok(l) => l,
        Err(e) => {
            eprintln!("Cannot open a window: {e}");
            std::process::exit(1);
        }
    };
    let mut app = App::new(&event_loop, store, state, Options { bench: cli.bench }, started);
    // Scanning and decoding start before the window exists.
    app.launch(launch);
    if let Err(e) = event_loop.run_app(&mut app) {
        eprintln!("{e}");
        std::process::exit(1);
    }
}

fn apply_cli(cli: &Cli, s: &mut store::Session) {
    if let Some(d) = cli.duration {
        s.duration = store::clamp_duration(d);
    }
    if cli.no_recursive || cli.recursive {
        s.set_recursive(cli.recursive);
    }
}

/// Started from a terminal, a Windows GUI program can still print to it.
fn attach_console() {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn AttachConsole(process: u32) -> i32;
        }
        const PARENT: u32 = u32::MAX;
        // Fails harmlessly when there is no console (started from Explorer).
        unsafe { AttachConsole(PARENT) };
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

/// Log to stderr in debug builds and when `RUST_LOG` is set.
fn init_log() {
    struct Stderr(log::LevelFilter, std::time::Instant);
    impl log::Log for Stderr {
        fn enabled(&self, m: &log::Metadata) -> bool {
            m.level() <= self.0 && (m.target().starts_with("instant_slideshow") || m.level() <= log::Level::Warn)
        }
        fn log(&self, r: &log::Record) {
            if self.enabled(r.metadata()) {
                let t = self.1.elapsed().as_secs_f64();
                eprintln!("[{t:8.3} {} {}] {}", r.level(), r.target(), r.args());
            }
        }
        fn flush(&self) {}
    }
    let level = match std::env::var("RUST_LOG").ok().as_deref() {
        Some("trace") => log::LevelFilter::Trace,
        Some("debug") => log::LevelFilter::Debug,
        Some("info") => log::LevelFilter::Info,
        Some(_) => log::LevelFilter::Warn,
        None if cfg!(debug_assertions) => log::LevelFilter::Info,
        None => log::LevelFilter::Warn,
    };
    let logger = Box::leak(Box::new(Stderr(level, std::time::Instant::now())));
    if log::set_logger(logger).is_ok() {
        log::set_max_level(level);
    }
}
