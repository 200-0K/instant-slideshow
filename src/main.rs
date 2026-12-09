// No console window on Windows; messages go to the log file instead.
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
    /// Continue the most recent slideshow.
    #[arg(long, conflicts_with = "path")]
    last: bool,
    /// Only the folder itself, not its subfolders.
    #[arg(long)]
    no_recursive: bool,
    /// Import sessions from the old version's recents.json.
    #[arg(long, value_name = "FILE")]
    import: Option<PathBuf>,
    /// Print the time until the first picture shows, then exit.
    #[arg(long, hide = true)]
    bench_startup: bool,
}

fn main() {
    let started = Instant::now();
    let cli = Cli::parse();
    init_log();

    let store = Store::default_location();
    if let Some(store) = &store {
        if let Some(file) = &cli.import {
            match store::import_legacy(file) {
                Ok(sessions) => {
                    let n = sessions.len();
                    store.edit(|st| sessions.into_iter().rev().for_each(|s| st.upsert(s)));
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
    let state = store.as_ref().map(Store::load).unwrap_or_default();

    let launch = if let Some(path) = &cli.path {
        match source::classify(path) {
            Ok(target) => {
                let mut s = source::session_for(&target, &state, cli.sort);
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
            Some(s) => {
                let mut s = s.clone();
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
    let mut app = App::new(&event_loop, store, state, Options { bench_startup: cli.bench_startup }, started);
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
    if cli.no_recursive {
        s.recursive = false;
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
