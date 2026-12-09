//! Scan a folder (or list file) into a collection and report timings:
//!   cargo run --release --example scanbench -- <folder|list.txt> [sort]
use std::sync::Arc;
use std::time::{Duration, Instant};

use instant_slideshow::collection::{Collection, Sort, listfile, scan};

fn rss_mb() -> f64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines().find(|l| l.starts_with("VmRSS")).map(|l| l.split_whitespace().nth(1).unwrap().parse::<f64>().unwrap() / 1024.0)
        })
        .unwrap_or(0.0)
}

fn main() {
    let mut args = std::env::args().skip(1);
    let target = std::path::PathBuf::from(args.next().expect("path"));
    let sort = args.next().and_then(|s| Sort::parse(&s)).unwrap_or(Sort::Random);
    let t0 = Instant::now();
    let (feed, inbox) = scan::channel(Arc::new(|| {}));
    let is_list = target.is_file();
    let (mut c, _scan, _list);
    if is_list {
        c = Collection::for_list(sort, 1);
        _list = Some(listfile::read_list(target.clone(), feed));
        _scan = None;
    } else {
        let (col, root) = Collection::for_folder(&target.to_string_lossy(), sort, 1);
        c = col;
        _scan = Some(scan::scan_folder(&target, root, c.dir_ids(), scan::ScanOptions::new(sort, true), feed));
        _list = None;
    }
    let mut first = None;
    let mut settled = None;
    let mut max_slice = Duration::ZERO;
    while !c.done {
        let s = Instant::now();
        inbox.drain(Duration::from_millis(4), |m| c.apply(m));
        max_slice = max_slice.max(s.elapsed());
        if first.is_none() && !c.is_empty() {
            first = Some(t0.elapsed());
        }
        if settled.is_none() && c.start_item(0xff).is_some() {
            settled = Some(t0.elapsed());
        }
        std::thread::sleep(Duration::from_micros(200));
    }
    let total = t0.elapsed();
    println!(
        "{:?} {:?}: {} items | first item {:.1} ms | start item {:.1} ms | done {:.0} ms | {:.0} items/s | max apply slice {:.1} ms | RSS {:.0} MB | unreadable {} skipped {}",
        target.file_name().unwrap(),
        sort,
        c.len(),
        first.unwrap_or_default().as_secs_f64() * 1e3,
        settled.unwrap_or_default().as_secs_f64() * 1e3,
        total.as_secs_f64() * 1e3,
        c.len() as f64 / total.as_secs_f64(),
        max_slice.as_secs_f64() * 1e3,
        rss_mb(),
        c.stats.unreadable_dirs,
        c.stats.skipped
    );
}
