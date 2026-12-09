//! Progressive, parallel folder scanning.
//!
//! Worker threads share one priority queue of folders to read.  Folders are
//! taken in the session's walk order (natural path order for Name, file
//! system order otherwise), so the first items in the order are found after
//! reading only the folders on the way down to them; the other workers read
//! ahead in parallel, which is where the throughput comes from (per-folder
//! latency, not CPU, dominates directory listing).
//!
//! Scanning never opens or stats files except for their modification time
//! in Date order (free on Windows, one `statx` per file elsewhere): opening
//! is what is slow under antivirus, and on cloud drives it downloads.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use super::{DirBatch, FileEntry, Msg, NewDir, Sort, natural};
use crate::media::format::Format;

/// Files per message: big enough to amortise channel traffic, small enough
/// that applying one never stalls a frame.
const CHUNK: usize = 1024;

/// The sending half of a source: a channel plus a coalesced wake-up, so a
/// scan producing thousands of messages a second wakes the UI once per
/// drain rather than once per message.
#[derive(Clone)]
pub struct Feed {
    tx: Sender<Msg>,
    signalled: Arc<AtomicBool>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

pub struct Inbox {
    rx: Receiver<Msg>,
    signalled: Arc<AtomicBool>,
}

pub fn channel(wake: Arc<dyn Fn() + Send + Sync>) -> (Feed, Inbox) {
    let (tx, rx) = mpsc::channel();
    let signalled = Arc::new(AtomicBool::new(false));
    (Feed { tx, signalled: signalled.clone(), wake }, Inbox { rx, signalled })
}

impl Feed {
    /// Send a message; false once the receiver is gone (session closed).
    pub fn send(&self, msg: Msg) -> bool {
        if self.tx.send(msg).is_err() {
            return false;
        }
        if !self.signalled.swap(true, Ordering::AcqRel) {
            (self.wake)();
        }
        true
    }
}

impl Inbox {
    /// Apply messages until the inbox is empty or `budget` has passed.
    /// Returns true if messages remain (the caller should come back soon).
    pub fn drain(&self, budget: Duration, mut apply: impl FnMut(Msg)) -> bool {
        // Cleared before reading, so a message sent after this point is
        // guaranteed to signal again.
        self.signalled.store(false, Ordering::Release);
        let start = Instant::now();
        loop {
            match self.rx.try_recv() {
                Ok(msg) => apply(msg),
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => return false,
            }
            if start.elapsed() >= budget {
                return true;
            }
        }
    }

    /// Apply every message until the source has finished, waiting while it
    /// works (for readers that need the whole source, not the UI).
    pub fn drain_to_end(&self, mut apply: impl FnMut(Msg)) {
        while let Ok(msg) = self.rx.recv() {
            let last = matches!(msg, Msg::Done | Msg::Failed(_));
            apply(msg);
            if last {
                return;
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct ScanOptions {
    pub recursive: bool,
    pub include_hidden: bool,
    /// Include cloud-only placeholder files (OneDrive and the like).  Off by
    /// default: viewing one downloads it.
    pub include_cloud: bool,
    pub sort: Sort,
    pub threads: usize,
}

impl ScanOptions {
    pub fn new(sort: Sort, recursive: bool) -> ScanOptions {
        let cores = thread::available_parallelism().map_or(4, |n| n.get());
        ScanOptions { recursive, include_hidden: false, include_cloud: false, sort, threads: cores.clamp(2, 8) }
    }
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum WalkKey {
    Name(NaturalKey),
    Seq(Box<[u32]>),
}

#[derive(PartialEq, Eq)]
struct NaturalKey(Box<str>);

impl Ord for NaturalKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        natural::compare(&self.0, &other.0)
    }
}

impl PartialOrd for NaturalKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

struct Job {
    key: WalkKey,
    id: u32,
    path: Box<str>,
    seqpath: Box<[u32]>,
}

impl PartialEq for Job {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
    }
}
impl Eq for Job {}
impl PartialOrd for Job {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Job {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.key.cmp(&other.key)
    }
}

struct Queue {
    heap: BinaryHeap<Reverse<Job>>,
    busy: usize,
}

struct Shared {
    queue: Mutex<Queue>,
    ready: Condvar,
    cancel: AtomicBool,
    live_workers: AtomicUsize,
    dir_ids: Arc<AtomicU32>,
    opts: ScanOptions,
    feed: Feed,
    root_id: u32,
}

/// A running scan.  Dropping it cancels the workers (they finish the folder
/// they are reading and exit); it never blocks.
pub struct Scan {
    shared: Arc<Shared>,
}

impl Drop for Scan {
    fn drop(&mut self) {
        self.shared.cancel.store(true, Ordering::Release);
        self.shared.ready.notify_all();
    }
}

pub fn scan_folder(root: &Path, root_id: u32, dir_ids: Arc<AtomicU32>, opts: ScanOptions, feed: Feed) -> Scan {
    let root_str: Box<str> = root.to_string_lossy().into();
    let key = walk_key(opts.sort, &root_str, &[]);
    let threads = opts.threads.max(1);
    let shared = Arc::new(Shared {
        queue: Mutex::new(Queue {
            heap: BinaryHeap::from([Reverse(Job { key, id: root_id, path: root_str, seqpath: Box::new([]) })]),
            busy: 0,
        }),
        ready: Condvar::new(),
        cancel: AtomicBool::new(false),
        live_workers: AtomicUsize::new(threads),
        dir_ids,
        opts,
        feed,
        root_id,
    });
    for i in 0..threads {
        let shared = shared.clone();
        thread::Builder::new().name(format!("scan-{i}")).spawn(move || worker(&shared)).expect("spawning a scan thread");
    }
    Scan { shared }
}

fn walk_key(sort: Sort, path: &str, seqpath: &[u32]) -> WalkKey {
    match sort {
        Sort::Name => WalkKey::Name(NaturalKey(path.into())),
        _ => WalkKey::Seq(seqpath.into()),
    }
}

fn worker(sh: &Shared) {
    while let Some(job) = next_job(sh) {
        let children = read_folder(sh, &job);
        let mut q = sh.queue.lock().expect("scan queue poisoned");
        q.heap.extend(children.into_iter().map(Reverse));
        q.busy -= 1;
        drop(q);
        sh.ready.notify_all();
    }
    if sh.live_workers.fetch_sub(1, Ordering::AcqRel) == 1 && !sh.cancel.load(Ordering::Acquire) {
        sh.feed.send(Msg::Done);
    }
}

/// The next folder to read, or `None` when the scan is finished or cancelled.
fn next_job(sh: &Shared) -> Option<Job> {
    let mut q = sh.queue.lock().expect("scan queue poisoned");
    loop {
        if sh.cancel.load(Ordering::Acquire) {
            return None;
        }
        if let Some(Reverse(job)) = q.heap.pop() {
            q.busy += 1;
            return Some(job);
        }
        if q.busy == 0 {
            return None; // nothing queued and nobody left to queue more
        }
        q = sh.ready.wait(q).expect("scan queue poisoned");
    }
}

#[cfg(windows)]
fn skip_by_attributes(entry: &fs::DirEntry, opts: &ScanOptions) -> Option<bool> {
    use std::os::windows::fs::MetadataExt;
    const HIDDEN: u32 = 0x2;
    const SYSTEM: u32 = 0x4;
    const OFFLINE: u32 = 0x1000;
    const RECALL_ON_OPEN: u32 = 0x4_0000;
    const RECALL_ON_DATA_ACCESS: u32 = 0x40_0000;
    // Free on Windows: the attributes come with the directory listing.
    let attrs = entry.metadata().ok()?.file_attributes();
    if !opts.include_hidden && attrs & (HIDDEN | SYSTEM) != 0 {
        return Some(true);
    }
    if !opts.include_cloud && attrs & (OFFLINE | RECALL_ON_OPEN | RECALL_ON_DATA_ACCESS) != 0 {
        return None; // counted as skipped
    }
    Some(false)
}

#[cfg(not(windows))]
fn skip_by_attributes(_: &fs::DirEntry, _: &ScanOptions) -> Option<bool> {
    Some(false)
}

fn mtime_of(entry: &fs::DirEntry) -> i64 {
    entry
        .metadata()
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs() as i64)
}

/// Read one folder, send its contents, and return its subfolders as jobs.
fn read_folder(sh: &Shared, job: &Job) -> Vec<Job> {
    let opts = &sh.opts;
    let rd = match fs::read_dir(&*job.path) {
        Ok(rd) => rd,
        Err(e) => {
            sh.feed.send(if job.id == sh.root_id {
                Msg::Failed(format!("Cannot read {}: {e}", job.path))
            } else {
                Msg::Unreadable(PathBuf::from(&*job.path))
            });
            return Vec::new();
        }
    };
    let streaming = opts.sort != Sort::Name; // Name sorts the whole folder first
    let mut files: Vec<FileEntry> = Vec::new();
    let mut subdirs: Vec<String> = Vec::new();
    let mut sent = 0u32;
    let mut skipped = 0u32;
    for entry in rd {
        if sh.cancel.load(Ordering::Relaxed) {
            return Vec::new();
        }
        let Ok(entry) = entry else {
            skipped += 1;
            continue;
        };
        let os_name = entry.file_name();
        let Some(name) = os_name.to_str() else {
            skipped += 1; // not valid Unicode: cannot be shown or matched reliably
            continue;
        };
        if !opts.include_hidden && name.starts_with('.') {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            skipped += 1;
            continue;
        };
        if ft.is_symlink() {
            continue; // links and junctions are not followed: no loops
        }
        match skip_by_attributes(&entry, opts) {
            Some(false) => {}
            Some(true) => continue,
            None => {
                skipped += 1;
                continue;
            }
        }
        if ft.is_dir() {
            if opts.recursive {
                subdirs.push(name.to_owned());
            }
            continue;
        }
        let Some(format) = Format::from_name(name) else {
            continue;
        };
        let mtime = if opts.sort == Sort::Date { mtime_of(&entry) } else { 0 };
        files.push(FileEntry { name: name.to_owned(), format, mtime });
        if streaming && files.len() >= CHUNK {
            let chunk = std::mem::take(&mut files);
            let n = chunk.len() as u32;
            send_batch(sh, job, sent, chunk, Vec::new(), false);
            sent += n;
        }
    }
    if skipped > 0 {
        sh.feed.send(Msg::Skipped(skipped));
    }
    if opts.sort == Sort::Name {
        files.sort_by(|a, b| natural::compare(&a.name, &b.name));
        subdirs.sort_by(|a, b| natural::compare(a, b));
    }
    // A big sorted folder still goes out in chunks: consecutive, so each
    // lands in the index as one contiguous run.
    while files.len() > CHUNK {
        let rest = files.split_off(CHUNK);
        let chunk = std::mem::replace(&mut files, rest);
        let n = chunk.len() as u32;
        send_batch(sh, job, sent, chunk, Vec::new(), false);
        sent += n;
    }
    let jobs: Vec<Job> = subdirs
        .into_iter()
        .enumerate()
        .map(|(i, name)| {
            let path: Box<str> = Path::new(&*job.path).join(&name).to_string_lossy().into();
            let mut seqpath = job.seqpath.to_vec();
            seqpath.push(i as u32);
            let seqpath: Box<[u32]> = seqpath.into();
            Job { key: walk_key(opts.sort, &path, &seqpath), id: sh.dir_ids.fetch_add(1, Ordering::Relaxed), path, seqpath }
        })
        .collect();
    let announced = jobs.iter().map(|j| NewDir { id: j.id, path: j.path.clone(), seqpath: j.seqpath.clone() }).collect();
    send_batch(sh, job, sent, files, announced, true);
    jobs
}

fn send_batch(sh: &Shared, job: &Job, first_seq: u32, files: Vec<FileEntry>, subdirs: Vec<NewDir>, last: bool) {
    sh.feed.send(Msg::Dir(DirBatch { id: job.id, path: job.path.clone(), seqpath: job.seqpath.clone(), first_seq, files, subdirs, last }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collection::Collection;

    fn tree(root: &Path) {
        for (dir, files) in [
            ("", vec!["b.jpg", "a.png", "notes.txt"]),
            ("sub10", vec!["x.jpg"]),
            ("sub2", vec!["y.gif", "z.mp4"]),
            ("sub2/deep", vec!["w.webp"]),
            (".hidden", vec!["secret.jpg"]),
        ] {
            let d = root.join(dir);
            fs::create_dir_all(&d).unwrap();
            for f in files {
                fs::write(d.join(f), b"").unwrap();
            }
        }
    }

    fn run(root: &Path, sort: Sort, recursive: bool) -> Collection {
        let (mut c, root_id) = Collection::for_folder(&root.to_string_lossy(), sort, 7);
        let (feed, inbox) = channel(Arc::new(|| {}));
        let _scan = scan_folder(root, root_id, c.dir_ids(), ScanOptions::new(sort, recursive), feed);
        inbox.drain_to_end(|m| c.apply(m));
        assert!(c.done);
        c
    }

    fn rel(c: &Collection, root: &Path) -> Vec<String> {
        (0..c.count(0xff))
            .map(|k| {
                let p = c.path(c.at_rank(k, 0xff).unwrap());
                p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/")
            })
            .collect()
    }

    #[test]
    fn name_order_walks_tree_files_first() {
        let dir = tempfile::tempdir().unwrap();
        tree(dir.path());
        let c = run(dir.path(), Sort::Name, true);
        assert_eq!(rel(&c, dir.path()), ["a.png", "b.jpg", "sub2/y.gif", "sub2/z.mp4", "sub2/deep/w.webp", "sub10/x.jpg"]);
    }

    #[test]
    fn non_recursive_and_random_cover_the_same_files() {
        let dir = tempfile::tempdir().unwrap();
        tree(dir.path());
        assert_eq!(run(dir.path(), Sort::Name, false).count(0xff), 2);
        let mut all = rel(&run(dir.path(), Sort::Random, true), dir.path());
        all.sort();
        assert_eq!(all.len(), 6);
    }

    #[test]
    fn missing_root_fails_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let c = run(&dir.path().join("nope"), Sort::Name, true);
        assert!(c.stats.failure.is_some());
        assert_eq!(c.count(0xff), 0);
    }

    #[test]
    fn big_folder_in_chunks_keeps_name_order() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..5000 {
            fs::write(dir.path().join(format!("img{i}.jpg")), b"").unwrap();
        }
        let c = run(dir.path(), Sort::Name, true);
        let names = rel(&c, dir.path());
        assert_eq!(names.len(), 5000);
        assert_eq!(names[0], "img0.jpg");
        assert_eq!(names[9], "img9.jpg");
        assert_eq!(names[10], "img10.jpg");
        assert_eq!(names[4999], "img4999.jpg");
    }
}
