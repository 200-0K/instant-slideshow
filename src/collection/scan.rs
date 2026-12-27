//! Progressive, parallel folder scanning.
//!
//! Worker threads share one priority queue of folders to read.  Folders are
//! taken in the session's walk order (natural path order for Name, file
//! system order otherwise), so the first items in the order are found after
//! reading only the folders on the way down to them; the other workers read
//! ahead in parallel, which is where the throughput comes from (per-folder
//! latency, not CPU, dominates directory listing).
//!
//! A slideshow of several folders is one scan of them all.  Each file is
//! listed once, also when one of the folders lies in another, or is another
//! by a different path (see `queue_roots`), and one that cannot be read (its
//! drive is not connected) leaves the others playing.
//!
//! Scanning never opens or stats files except for their modification time
//! in Date order (free on Windows, one `statx` per file elsewhere) and the
//! targets of symbolic links: opening is what is slow under antivirus, and
//! on cloud drives it downloads.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use super::{DirBatch, FileEntry, Missing, Msg, NewDir, Sort, modified_ns, natural};
use crate::drives::{ANSWER, ask};
use crate::media::format::Format;

/// Files per message: big enough to amortise channel traffic, small enough
/// that applying one never stalls a frame.
const CHUNK: usize = 1024;
/// Several folders have a thread each and one more, as far as this goes: a
/// drive that does not answer holds up its own folder only.
const MAX_THREADS: usize = 16;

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
    roots: Vec<PathBuf>,
    /// Why each folder of `roots` that cannot be read cannot.
    missing: Mutex<Vec<String>>,
    links: Mutex<Links>,
    /// Whether `Links::skip` has anything in it, so that otherwise nothing
    /// takes the lock.
    skipping: AtomicBool,
}

/// The linked folders a scan reads besides its roots (see `Shared::follow`).
#[derive(Default)]
struct Links {
    /// The real paths of the roots being read, as far as they are known.
    roots: Vec<Option<PathBuf>>,
    /// Real paths of the linked folders followed.
    trees: Vec<PathBuf>,
    /// Where the walk of a linked folder, or of a root that joined late,
    /// would reach one of `roots` or `trees` a second time (as walked), to
    /// be left out there.
    skip: HashSet<PathBuf>,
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

/// Read the folders `roots` into the collection made for them (see
/// `Collection::for_folders`).
pub fn scan_folders(roots: &[PathBuf], dir_ids: Arc<AtomicU32>, opts: ScanOptions, feed: Feed) -> Scan {
    start(roots, dir_ids, opts, feed, queue_roots)
}

/// Start the workers, the first with `queue_roots`.
fn start(roots: &[PathBuf], dir_ids: Arc<AtomicU32>, opts: ScanOptions, feed: Feed, queue_roots: fn(&Shared)) -> Scan {
    let threads = match roots.len() {
        1 => opts.threads.max(1),
        n => opts.threads.max((n + 1).min(MAX_THREADS)),
    };
    let shared = Arc::new(Shared {
        // The first worker is busy: it queues the roots.
        queue: Mutex::new(Queue { heap: BinaryHeap::new(), busy: 1 }),
        ready: Condvar::new(),
        cancel: AtomicBool::new(false),
        live_workers: AtomicUsize::new(threads),
        dir_ids,
        opts,
        feed,
        roots: roots.to_vec(),
        missing: Mutex::default(),
        links: Mutex::new(Links { roots: vec![None; roots.len()], ..Links::default() }),
        skipping: AtomicBool::new(false),
    });
    for i in 0..threads {
        let shared = shared.clone();
        let run = move || {
            if i == 0 {
                queue_roots(&shared);
                done_queueing(&shared);
            }
            worker(&shared);
        };
        thread::Builder::new().name(format!("scan-{i}")).spawn(run).expect("spawning a scan thread");
    }
    Scan { shared }
}

/// A folder's place in the order the scan reads them in.
fn walk_key(sort: Sort, path: &str, seqpath: &[u32]) -> WalkKey {
    match sort {
        Sort::Name => WalkKey::Name(NaturalKey(path.into())),
        Sort::Native => WalkKey::Seq(seqpath.into()),
        // Any order does.  The root last: from every root in turn, so that
        // the first pictures are not all of one.
        Sort::Random | Sort::Date => WalkKey::Seq([&seqpath[1..], &seqpath[..1]].concat().into()),
    }
}

/// Queue the roots.  Several may lie in each other, or be the same one by
/// different paths (a link, a drive letter for a network share), which only
/// their drives can tell.  Those that say soon are looked at together, so
/// that each file is listed by the same path every time; one whose drive
/// takes longer (a hard disk that was asleep) joins when it says, and holds
/// up no other.
fn queue_roots(sh: &Shared) {
    if sh.roots.len() == 1 {
        // On its own, only a link needs to know (see `Shared::follow`).
        return queue(sh, vec![root_job(sh, 0)]);
    }
    let asked = ask(sh.roots.iter().cloned().map(|root| move || real_path(&root)));
    let mut soon: Vec<_> = asked.by(Instant::now() + ANSWER).map(|(i, real)| (real, i)).collect();
    // A folder comes before those in it, which are left to it.
    soon.sort_by(|(a, i), (b, j)| a.as_ref().ok().cmp(&b.as_ref().ok()).then(i.cmp(j)));
    queue(sh, root_jobs(sh, soon));
    for (i, real) in asked.rest() {
        if sh.cancel.load(Ordering::Acquire) {
            return;
        }
        queue(sh, root_jobs(sh, [(real, i)]));
    }
}

fn root_job(sh: &Shared, i: usize) -> Job {
    let path: Box<str> = sh.roots[i].to_string_lossy().into();
    let seqpath: Box<[u32]> = Box::new([i as u32]);
    Job { key: walk_key(sh.opts.sort, &path, &seqpath), id: i as u32, path, seqpath }
}

/// The jobs for `roots`, by their real paths, but for those that the walk of
/// another reaches: every file is listed once.
fn root_jobs(sh: &Shared, roots: impl IntoIterator<Item = (io::Result<PathBuf>, usize)>) -> Vec<Job> {
    let mut links = sh.links.lock().expect("scan links poisoned");
    let mut jobs = Vec::new();
    for (real, i) in roots {
        let job = root_job(sh, i);
        match real {
            Ok(real) if sh.claim(&mut links, &sh.roots[i], &real) => {
                links.roots[i] = Some(real);
                jobs.push(job);
            }
            Ok(_) => send_batch(sh, &job, 0, Vec::new(), Vec::new(), true),
            Err(e) => unreadable(sh, &job, &e),
        }
    }
    jobs
}

/// The real path of a folder, or its path as it is where the drive tells no
/// other: some virtual ones do not, and Windows then says "not found" of a
/// folder that is there.  An error if it is not.
fn real_path(folder: &Path) -> io::Result<PathBuf> {
    fs::canonicalize(folder).or_else(|_| fs::metadata(folder).map(|_| folder.to_path_buf()))
}

/// The folder of `job` cannot be read: `e` is why.
fn unreadable(sh: &Shared, job: &Job, e: &io::Error) {
    let path = PathBuf::from(&*job.path);
    if job.seqpath.len() == 1 {
        sh.feed.send(Msg::Missing(Missing { path, found: e.kind() != io::ErrorKind::NotFound }));
        sh.missing.lock().expect("scan failures poisoned").push(format!("Cannot read {}: {e}", job.path));
    } else {
        sh.feed.send(Msg::Unreadable(path));
    }
    // Its (empty) last batch marks it read: until then, nothing that sorts
    // after it would count as settled.
    send_batch(sh, job, 0, Vec::new(), Vec::new(), true);
}

fn worker(sh: &Shared) {
    while let Some(job) = next_job(sh) {
        let children = read_folder(sh, &job);
        queue(sh, children);
        done_queueing(sh);
    }
    if sh.live_workers.fetch_sub(1, Ordering::AcqRel) == 1 && !sh.cancel.load(Ordering::Acquire) {
        let missing = std::mem::take(&mut *sh.missing.lock().expect("scan failures poisoned"));
        sh.feed.send(if missing.len() == sh.roots.len() { Msg::Failed(missing.join("\n")) } else { Msg::Done });
    }
}

/// Add what a busy worker found to the folders to read.
fn queue(sh: &Shared, jobs: Vec<Job>) {
    sh.queue.lock().expect("scan queue poisoned").heap.extend(jobs.into_iter().map(Reverse));
    sh.ready.notify_all();
}

/// A busy worker has no more to add, for now.
fn done_queueing(sh: &Shared) {
    sh.queue.lock().expect("scan queue poisoned").busy -= 1;
    sh.ready.notify_all();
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

/// Whether Windows file attributes mark a file as online-only (OneDrive and
/// the like): reading it downloads it.
#[cfg(windows)]
pub fn online_only(attrs: u32) -> bool {
    const OFFLINE: u32 = 0x1000;
    const RECALL_ON_OPEN: u32 = 0x4_0000;
    const RECALL_ON_DATA_ACCESS: u32 = 0x40_0000;
    attrs & (OFFLINE | RECALL_ON_OPEN | RECALL_ON_DATA_ACCESS) != 0
}

/// Why an entry is left out, if its attributes say so (only Windows has
/// attributes that do).
#[cfg_attr(not(windows), allow(dead_code))]
enum Skip {
    Hidden,
    /// Counted: the user may want to know.
    OnlineOnly,
    Unreadable,
}

/// `meta` gives the entry's own metadata, not its link target's; it is only
/// asked for where attributes exist.
#[cfg(windows)]
fn skip_by_attributes(meta: impl FnOnce() -> io::Result<fs::Metadata>, opts: &ScanOptions) -> Option<Skip> {
    use std::os::windows::fs::MetadataExt;
    const HIDDEN: u32 = 0x2;
    const SYSTEM: u32 = 0x4;
    let Ok(meta) = meta() else { return Some(Skip::Unreadable) };
    let attrs = meta.file_attributes();
    if !opts.include_hidden && attrs & (HIDDEN | SYSTEM) != 0 {
        return Some(Skip::Hidden);
    }
    (!opts.include_cloud && online_only(attrs)).then_some(Skip::OnlineOnly)
}

#[cfg(not(windows))]
fn skip_by_attributes(_: impl FnOnce() -> io::Result<fs::Metadata>, _: &ScanOptions) -> Option<Skip> {
    None
}

impl Shared {
    /// Whether to read the folder a link (or junction) in the walk of root
    /// `home` leads to: not when it holds `home` (a loop), or is being read
    /// already (see `claim`).
    fn follow(&self, link: &Path, home: usize) -> bool {
        let Ok(target) = fs::canonicalize(link) else { return false };
        let mut links = self.links.lock().expect("scan links poisoned");
        let root = &self.roots[home];
        if links.roots[home].get_or_insert_with(|| fs::canonicalize(root).unwrap_or_else(|_| root.clone())).starts_with(&target) {
            return false;
        }
        let claimed = self.claim(&mut links, link, &target);
        if claimed {
            links.trees.push(target);
        }
        claimed
    }

    /// Whether the walk may read the folder `path`, whose real path is
    /// `real`: not if a walk already under way reaches it.  Folders inside it
    /// that are being read already are left out of its walk.
    fn claim(&self, links: &mut Links, path: &Path, real: &Path) -> bool {
        let read = || links.roots.iter().flatten().chain(&links.trees);
        if read().any(|t| t == real || self.opts.recursive && self.walk_reaches(t, real)) {
            return false;
        }
        let inner: Vec<PathBuf> = read().filter_map(|t| t.strip_prefix(real).ok()).map(|rel| path.join(rel)).collect();
        if !inner.is_empty() {
            links.skip.extend(inner);
            self.skipping.store(true, Ordering::Release);
        }
        true
    }

    /// Whether walking the folder `tree` reaches `target`, both real paths:
    /// not when `target` lies in a folder the walk leaves out (hidden,
    /// online-only, not named in Unicode, or unreadable, as is one that can
    /// be entered but not listed).  A link into such a folder is the only
    /// way its files are shown.
    fn walk_reaches(&self, tree: &Path, target: &Path) -> bool {
        let Ok(rel) = target.strip_prefix(tree) else { return false };
        // Real paths: every step is a plain folder that `read_folder` meets.
        let mut at = tree.to_path_buf();
        rel.components().all(|step| {
            // `read_folder` must list `at` to meet `step`; one it cannot
            // list counts as unreadable, and the walk goes no further.
            let listed = fs::read_dir(&at).is_ok();
            at.push(step);
            listed
                && step.as_os_str().to_str().is_some_and(|name| self.opts.include_hidden || !name.starts_with('.'))
                && skip_by_attributes(|| fs::symlink_metadata(&at), &self.opts).is_none()
        })
    }

    /// Whether the walk must leave out subfolder `name` of `parent`: the scan
    /// reads it by another path.
    fn skipped(&self, parent: &str, name: &str) -> bool {
        self.skipping.load(Ordering::Acquire)
            && self.links.lock().expect("scan links poisoned").skip.contains(&Path::new(parent).join(name))
    }
}

/// Read one folder, send its contents, and return its subfolders as jobs.
fn read_folder(sh: &Shared, job: &Job) -> Vec<Job> {
    let opts = &sh.opts;
    let rd = match fs::read_dir(&*job.path) {
        Ok(rd) => rd,
        Err(e) => {
            unreadable(sh, job, &e);
            return Vec::new();
        }
    };
    let streaming = opts.sort != Sort::Name; // Name sorts the whole folder first
    let mut files: Vec<FileEntry> = Vec::new();
    let mut subdirs: Vec<String> = Vec::new();
    let mut sent = 0u32;
    let (mut online_only, mut skipped, mut left_out) = (0u32, 0u32, 0u32);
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
        let Ok(mut ft) = entry.file_type() else {
            skipped += 1;
            continue;
        };
        // Free on Windows: the attributes come with the directory listing.
        match skip_by_attributes(|| entry.metadata(), opts) {
            None => {}
            Some(Skip::Hidden) => continue,
            Some(Skip::OnlineOnly) => {
                // Counted only where ticking "Include online-only files"
                // would show more: a picture or video, or a subfolder the
                // session reads.  Other subfolders are left out either way.
                match (ft.is_dir(), opts.recursive) {
                    (true, true) => online_only += 1,
                    (true, false) => left_out += 1,
                    (false, _) => online_only += u32::from(Format::from_name(name).is_some()),
                }
                continue;
            }
            Some(Skip::Unreadable) => {
                skipped += 1;
                continue;
            }
        }
        // A link counts as what it leads to; a dangling one cannot be shown.
        let mut target = None;
        if ft.is_symlink() {
            match fs::metadata(entry.path()) {
                Ok(m) => {
                    ft = m.file_type();
                    target = Some(m);
                }
                Err(_) => {
                    skipped += 1;
                    continue;
                }
            }
        }
        if ft.is_dir() {
            if !opts.recursive {
                left_out += 1;
                continue;
            }
            let read = match target {
                Some(_) => sh.follow(&entry.path(), job.seqpath[0] as usize),
                None => !sh.skipped(&job.path, name),
            };
            if read {
                subdirs.push(name.to_owned());
            }
            continue;
        }
        let Some(format) = Format::from_name(name) else {
            continue;
        };
        let mtime = match (opts.sort, target) {
            (Sort::Date, Some(m)) => modified_ns(Ok(m)),
            (Sort::Date, None) => modified_ns(entry.metadata()),
            _ => 0,
        };
        files.push(FileEntry { name: name.to_owned(), format, mtime });
        if streaming && files.len() >= CHUNK {
            let chunk = std::mem::take(&mut files);
            let n = chunk.len() as u32;
            send_batch(sh, job, sent, chunk, Vec::new(), false);
            sent += n;
        }
    }
    if online_only + skipped + left_out > 0 {
        sh.feed.send(Msg::Skipped { online_only, other: skipped, folders: left_out });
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
        run_all(&[root.to_path_buf()], ScanOptions::new(sort, recursive))
    }

    fn run_all(roots: &[PathBuf], opts: ScanOptions) -> Collection {
        let mut c = Collection::for_folders(roots, opts.sort, 7);
        let (feed, inbox) = channel(Arc::new(|| {}));
        let _scan = scan_folders(roots, c.dir_ids(), opts, feed);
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

    /// A folder joins the scan after one in it that is being read, or before:
    /// the drive that holds them was slow to say where one is.
    #[test]
    fn a_folder_that_joins_late_lists_nothing_twice() {
        let dir = tempfile::tempdir().unwrap();
        tree(dir.path());
        let real = fs::canonicalize(dir.path()).unwrap();
        fn join(sh: &Shared, order: [usize; 2]) {
            for i in order {
                queue(sh, root_jobs(sh, [(real_path(&sh.roots[i]), i)]));
                // Read to the end before the next one joins.
                while !sh.queue.lock().unwrap().heap.is_empty() || sh.queue.lock().unwrap().busy > 1 {
                    thread::yield_now();
                }
            }
        }
        for (first, queue_roots) in [("outer", (|sh| join(sh, [0, 1])) as fn(&Shared)), ("inner", |sh| join(sh, [1, 0]))] {
            for sort in [Sort::Name, Sort::Random] {
                let roots = [real.clone(), real.join("sub2")];
                let mut c = Collection::for_folders(&roots, sort, 7);
                let (feed, inbox) = channel(Arc::new(|| {}));
                let _scan = start(&roots, c.dir_ids(), ScanOptions::new(sort, true), feed, queue_roots);
                inbox.drain_to_end(|m| c.apply(m));
                let mut found = rel(&c, &real);
                found.sort();
                let all = ["a.png", "b.jpg", "sub10/x.jpg", "sub2/deep/w.webp", "sub2/y.gif", "sub2/z.mp4"];
                assert_eq!(found, all, "{first} first, {sort:?}");
            }
        }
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

    #[cfg(unix)]
    #[test]
    fn an_unreadable_subfolder_is_closed_at_once() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (locked, open) = (dir.path().join("a"), dir.path().join("b"));
        fs::create_dir_all(&locked).unwrap();
        fs::create_dir_all(&open).unwrap();
        fs::write(open.join("1.jpg"), b"").unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read_dir(&locked).is_ok() {
            return; // running as root: nothing is unreadable
        }
        let roots = [dir.path().to_path_buf()];
        let mut c = Collection::for_folders(&roots, Sort::Name, 7);
        let (feed, inbox) = channel(Arc::new(|| {}));
        let _scan = scan_folders(&roots, c.dir_ids(), ScanOptions::new(Sort::Name, true), feed);
        let mut msgs = Vec::new();
        inbox.drain_to_end(|m| msgs.push(m));
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        // Everything but the end of the scan: 1.jpg must already count as
        // settled, though it sorts after the folder that failed.
        for m in msgs.into_iter().filter(|m| !matches!(m, Msg::Done)) {
            c.apply(m);
        }
        assert_eq!(c.stats.unreadable_dirs, 1);
        assert_eq!(c.start_item(0xff).map(|id| c.name(id)), Some("1.jpg"));
    }

    #[cfg(unix)]
    #[test]
    fn links_are_followed_once_and_loops_are_not() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let (root, outside) = (dir.path().join("root"), dir.path().join("outside"));
        fs::create_dir_all(root.join("pics")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(root.join("pics/1.jpg"), b"").unwrap();
        fs::write(outside.join("o.jpg"), b"").unwrap();
        symlink(outside.join("o.jpg"), root.join("f.jpg")).unwrap();
        symlink(&outside, root.join("out")).unwrap();
        symlink(&outside, root.join("out2")).unwrap(); // the same folder again
        symlink(&root, root.join("loop")).unwrap();
        symlink(root.join("pics"), root.join("again")).unwrap();
        symlink(root.join("gone.jpg"), root.join("dangling.jpg")).unwrap();
        let c = run(&root, Sort::Name, true);
        let found = rel(&c, &root);
        // Whichever link to `outside` is read first is followed.
        assert!(
            matches!(&found[..], [f, o, p] if f == "f.jpg" && (o == "out/o.jpg" || o == "out2/o.jpg") && p == "pics/1.jpg"),
            "{found:?}"
        );
        assert_eq!(c.stats.skipped, 1, "the dangling link");
    }

    /// Assert that a scan of the folders `roots` lists the files named
    /// `expected` (in name order), in every order, with 1, 2 and 8 threads,
    /// five times each: the workers reach links in a different order every
    /// time.  By the same paths each time, unless a link in them leads there.
    #[cfg(unix)]
    fn assert_listed_once(roots: &[PathBuf], include_hidden: bool, expected: &[&str]) -> Vec<PathBuf> {
        let mut listed = Vec::new();
        for sort in Sort::ALL {
            for threads in [1, 2, 8] {
                for _ in 0..5 {
                    let c = run_all(roots, ScanOptions { threads, include_hidden, ..ScanOptions::new(sort, true) });
                    let mut paths: Vec<PathBuf> = (0..c.count(0xff)).map(|k| c.path(c.at_rank(k, 0xff).unwrap())).collect();
                    paths.sort();
                    let mut names: Vec<_> = paths.iter().map(|p| p.file_name().unwrap().to_str().unwrap()).collect();
                    names.sort();
                    assert_eq!(names, expected, "{roots:?} {sort:?} {threads} hidden {include_hidden}: {paths:?}");
                    listed.push(paths);
                }
            }
        }
        listed.dedup();
        if listed.len() == 1 { listed.remove(0) } else { Vec::new() }
    }

    /// Make each empty file of `files` under `dir`, and each link of
    /// `links` (to a path under `dir`), with the folders on their way.
    #[cfg(unix)]
    fn make(dir: &Path, files: &[&str], links: &[(&str, &str)]) {
        for f in files {
            fs::create_dir_all(dir.join(f).parent().unwrap()).unwrap();
            fs::write(dir.join(f), b"").unwrap();
        }
        for (link, to) in links {
            fs::create_dir_all(dir.join(link).parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(dir.join(to), dir.join(link)).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn links_to_nested_folders_list_every_file_once() {
        let dir = tempfile::tempdir().unwrap();
        make(dir.path(), &["lib/top1.jpg", "lib/top2.jpg", "lib/sub/s1.jpg", "hid/t.jpg", "hid/.h/sub/s.jpg"], &[]);
        let (lib, hid) = (["s1.jpg", "top1.jpg", "top2.jpg"], ["s.jpg", "t.jpg"]);
        // One link to a whole library and one into it, each name first in
        // turn: whichever the scan follows first, nothing is lost or listed
        // twice.  The library's walk does not enter its hidden folder, so
        // a link into that folder is followed too, as the only way to show
        // it; with hidden folders included, the library's walk shows it.
        for (root, links, expected) in [
            ("r1", &[("r1/a/all", "lib"), ("r1/b/fav", "lib/sub")][..], &lib[..]),
            ("r2", &[("r2/b/all", "lib"), ("r2/a/fav", "lib/sub")], &lib),
            ("r3", &[("r3/a/fav", "hid/.h/sub"), ("r3/z/all", "hid")], &hid),
            ("r4", &[("r4/z/fav", "hid/.h/sub"), ("r4/a/all", "hid")], &hid),
            ("r5", &[("r5/a", "hid/.h/sub"), ("r5/b", "hid"), ("r5/c", "hid/.h/sub")], &hid),
        ] {
            make(dir.path(), &[], links);
            for include_hidden in [false, true] {
                assert_listed_once(&[dir.path().join(root)], include_hidden, expected);
            }
        }
        // Links into the root's own hidden folders, the inner one first by
        // name or not.
        make(dir.path(), &["r6/t.jpg", "r6/.h/sub/s.jpg"], &[("r6/fav", "r6/.h/sub")]);
        make(dir.path(), &["r7/t.jpg", "r7/.h/x.jpg", "r7/.h/sub/s.jpg"], &[("r7/fav", "r7/.h/sub"), ("r7/more", "r7/.h")]);
        make(dir.path(), &["r8/t.jpg", "r8/.h/x.jpg", "r8/.h/sub/s.jpg"], &[("r8/fav", "r8/.h/sub"), ("r8/a", "r8/.h")]);
        for include_hidden in [false, true] {
            assert_listed_once(&[dir.path().join("r6")], include_hidden, &hid);
            assert_listed_once(&[dir.path().join("r7")], include_hidden, &["s.jpg", "t.jpg", "x.jpg"]);
            assert_listed_once(&[dir.path().join("r8")], include_hidden, &["s.jpg", "t.jpg", "x.jpg"]);
        }
    }

    /// Folders in each other, or the same by other paths, list every file
    /// once, and by the same path each time.
    #[cfg(unix)]
    #[test]
    fn several_folders_list_every_file_once() {
        let dir = tempfile::tempdir().unwrap();
        let files = ["a/1.jpg", "a/sub/2.jpg", "a/sub/deep/3.jpg", "a/.h/4.jpg", "b/5.jpg", "x/6.jpg", "x/in/7.jpg", "x/in/8/9.jpg"];
        let links =
            [("again", "a"), ("inner", "a/sub"), ("b/out", "x"), ("c/up", ""), ("x/in/back", "x"), ("d/fav", "a/sub"), ("d/b", "b")];
        make(dir.path(), &files, &links);
        make(dir.path(), &["c/c.jpg"], &[]);
        let at = |names: &[&str]| -> Vec<PathBuf> { names.iter().map(|n| dir.path().join(n)).collect() };
        for (roots, hidden, expected, places) in [
            (&["a", "b"][..], false, &["1.jpg", "2.jpg", "3.jpg", "5.jpg", "6.jpg", "7.jpg", "9.jpg"][..], None),
            // One in another, in either order, and by a link.
            (&["a", "a/sub"], false, &["1.jpg", "2.jpg", "3.jpg"], Some(&["a/1.jpg", "a/sub/2.jpg", "a/sub/deep/3.jpg"][..])),
            (&["a/sub/deep", "a"], false, &["1.jpg", "2.jpg", "3.jpg"], Some(&["a/1.jpg", "a/sub/2.jpg", "a/sub/deep/3.jpg"])),
            (&["inner", "a"], false, &["1.jpg", "2.jpg", "3.jpg"], Some(&["a/1.jpg", "a/sub/2.jpg", "a/sub/deep/3.jpg"])),
            // One twice, by a link: as the first.
            (&["again", "a"], false, &["1.jpg", "2.jpg", "3.jpg"], Some(&["again/1.jpg", "again/sub/2.jpg", "again/sub/deep/3.jpg"])),
            // One that the other's walk leaves out plays for itself, once.
            (&["a", "a/.h"], false, &["1.jpg", "2.jpg", "3.jpg", "4.jpg"], None),
            (&["a", "a/.h"], true, &["1.jpg", "2.jpg", "3.jpg", "4.jpg"], None),
            // A link in one leads to another, into one, or to a folder that
            // holds one, which itself has a link back out.
            (&["b", "x"], false, &["5.jpg", "6.jpg", "7.jpg", "9.jpg"], Some(&["b/5.jpg", "x/6.jpg", "x/in/7.jpg", "x/in/8/9.jpg"])),
            (&["b", "x/in"], false, &["5.jpg", "6.jpg", "7.jpg", "9.jpg"], None),
            (&["d", "a"], false, &["1.jpg", "2.jpg", "3.jpg", "5.jpg", "6.jpg", "7.jpg", "9.jpg"], None),
            // A link up to the folder that holds them all is no way round.
            (&["c", "a"], false, &["1.jpg", "2.jpg", "3.jpg", "c.jpg"], Some(&["a/1.jpg", "a/sub/2.jpg", "a/sub/deep/3.jpg", "c/c.jpg"])),
        ] {
            let listed = assert_listed_once(&at(roots), hidden, expected);
            if let Some(places) = places {
                assert_eq!(listed, at(places), "{roots:?}");
            }
        }
    }

    #[test]
    fn several_folders_play_one_after_the_other_by_name() {
        let dir = tempfile::tempdir().unwrap();
        tree(dir.path());
        fs::write(dir.path().join("sub2/deep/a.jpg"), b"").unwrap();
        let roots = ["sub2/deep", "sub10"].map(|n| dir.path().join(n));
        for sort in [Sort::Name, Sort::Native] {
            let c = run_all(&roots, ScanOptions::new(sort, true));
            let mut names = rel(&c, dir.path());
            assert_eq!(names.pop().as_deref(), Some("sub10/x.jpg"), "{sort:?}");
            names.sort();
            assert_eq!(names, ["sub2/deep/a.jpg", "sub2/deep/w.webp"], "{sort:?}");
        }
        // Without subfolders, one in another plays for itself.
        let c = run_all(&["", "sub2"].map(|n| dir.path().join(n)), ScanOptions::new(Sort::Name, false));
        assert_eq!(rel(&c, dir.path()), ["a.png", "b.jpg", "sub2/y.gif", "sub2/z.mp4"]);
        // And by its own path twice, once.
        let c = run_all(&["sub2", "sub2/../sub2"].map(|n| dir.path().join(n)), ScanOptions::new(Sort::Name, false));
        assert_eq!(c.count(0xff), 2);
    }

    /// The others play without a folder that is not there.
    /// As on a Windows drive without a letter of its own.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_folder_whose_real_path_cannot_be_told_is_there_all_the_same() {
        use std::os::fd::AsRawFd;
        let dir = tempfile::tempdir().unwrap();
        tree(dir.path());
        // Linux leads to a deleted folder that is still open, by a path that
        // names none.
        let gone = dir.path().join("gone");
        fs::create_dir(&gone).unwrap();
        let open = fs::File::open(&gone).unwrap();
        fs::remove_dir(&gone).unwrap();
        let folder = PathBuf::from(format!("/proc/{}/fd/{}", std::process::id(), open.as_raw_fd()));
        assert_eq!(fs::canonicalize(&folder).unwrap_err().kind(), io::ErrorKind::NotFound);

        assert_eq!(real_path(&folder).unwrap(), folder);
        assert_eq!(real_path(&gone).unwrap_err().kind(), io::ErrorKind::NotFound);
        let roots = [folder, dir.path().to_path_buf()];
        let c = run_all(&roots, ScanOptions::new(Sort::Name, true));
        assert_eq!((&c.stats.missing[..], c.is_empty()), (&[][..], false));
    }

    #[test]
    fn a_missing_folder_leaves_the_others_playing() {
        let dir = tempfile::tempdir().unwrap();
        tree(dir.path());
        let [gone, sub, inner] = ["gone", "sub2", "sub2/gone"].map(|n| dir.path().join(n));
        for sort in Sort::ALL {
            let c = run_all(&[gone.clone(), sub.clone(), inner.clone()], ScanOptions::new(sort, true));
            assert_eq!(c.count(0xff), 3);
            let mut missing = c.stats.missing.clone();
            missing.sort_by(|a, b| a.path.cmp(&b.path));
            assert_eq!(missing, [&gone, &inner].map(|p| Missing { path: p.clone(), found: false }), "{sort:?}");
            assert_eq!((c.stats.notes(), c.stats.failure.is_some()), (vec!["2 folders not found".to_owned()], false));
            assert!(c.start_item(0xff).is_some());
        }
        // None is there: that is a failure, and says so of each.
        let why = run_all(&[gone.clone(), inner.clone()], ScanOptions::new(Sort::Name, true)).stats.failure.unwrap();
        assert!([&gone, &inner].iter().all(|p| why.contains(&*p.to_string_lossy())), "{why}");
        // The one that is there is empty.
        let empty = dir.path().join("empty");
        fs::create_dir(&empty).unwrap();
        let why = run_all(&[empty, gone.clone()], ScanOptions::new(Sort::Name, true)).stats.why_empty();
        assert_eq!(why, Some(format!("{} was not found", gone.display())));
    }

    #[cfg(unix)]
    #[test]
    fn a_link_past_a_folder_that_cannot_be_listed_is_followed() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        make(dir.path(), &["top.jpg", "locked/sub/a.jpg"], &[("fav", "locked/sub")]);
        // Entered, but not listed: the walk cannot reach `sub`, the link can.
        let locked = dir.path().join("locked");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o311)).unwrap();
        let listed = fs::read_dir(&locked).is_ok();
        let c = (!listed).then(|| run(dir.path(), Sort::Name, true));
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        let Some(c) = c else { return }; // running as root: everything is listed
        assert_eq!(rel(&c, dir.path()), ["top.jpg", "fav/a.jpg"]);
        assert_eq!(c.stats.unreadable_dirs, 1);
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_files_do_not_hide_that_subfolders_are_left_out() {
        let dir = tempfile::tempdir().unwrap();
        make(dir.path(), &["s1/x.jpg"], &[("a.jpg", "gone.jpg"), ("b.jpg", "gone.jpg")]);
        let c = run(dir.path(), Sort::Name, false);
        assert_eq!(c.count(0xff), 0);
        let why = c.stats.why_empty().unwrap();
        assert_eq!(why, "Subfolders are left out: see Folders in the menu\n2 files unreadable");
    }

    #[cfg(windows)]
    #[test]
    fn online_only_counts_what_including_it_would_show() {
        use std::os::windows::{ffi::OsStrExt, fs::MetadataExt};
        use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_OFFLINE, SetFileAttributesW};
        use windows::core::PCWSTR;
        let dir = tempfile::tempdir().unwrap();
        for f in ["a.jpg", "b.mp4", "notes.txt", "pics/x.jpg"] {
            fs::create_dir_all(dir.path().join(f).parent().unwrap()).unwrap();
            fs::write(dir.path().join(f), b"").unwrap();
        }
        for p in ["a.jpg", "b.mp4", "notes.txt", "pics"] {
            let p = dir.path().join(p);
            let wide: Vec<u16> = p.as_os_str().encode_wide().chain([0]).collect();
            let set = unsafe { SetFileAttributesW(PCWSTR(wide.as_ptr()), FILE_ATTRIBUTE_OFFLINE) };
            if set.is_err() || fs::symlink_metadata(&p).unwrap().file_attributes() & FILE_ATTRIBUTE_OFFLINE.0 == 0 {
                return; // a file system that does not keep the attribute
            }
        }
        // Not notes.txt, which would not show either way; nor the folder
        // without subfolders, which is left out either way.
        let st = run(dir.path(), Sort::Name, true).stats;
        assert_eq!((st.online_only, st.folders_left_out), (3, 0));
        let st = run(dir.path(), Sort::Name, false).stats;
        assert_eq!((st.online_only, st.folders_left_out), (2, 1));
    }

    #[test]
    fn subfolders_left_out_are_counted() {
        let dir = tempfile::tempdir().unwrap();
        tree(dir.path());
        assert_eq!(run(dir.path(), Sort::Name, false).stats.folders_left_out, 2, "sub10 and sub2; not .hidden");
        assert_eq!(run(dir.path(), Sort::Name, true).stats.folders_left_out, 0);
    }
}
