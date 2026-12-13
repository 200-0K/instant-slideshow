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
//! in Date order (free on Windows, one `statx` per file elsewhere) and the
//! targets of symbolic links: opening is what is slow under antivirus, and
//! on cloud drives it downloads.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use super::{DirBatch, FileEntry, Msg, NewDir, Sort, modified_ns, natural};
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
    root: PathBuf,
    links: Mutex<Links>,
    /// Whether `Links::skip` has anything in it, so that a tree without
    /// links never takes the lock.
    skipping: AtomicBool,
}

/// The linked folders a scan reads besides the root (see `Shared::follow`).
#[derive(Default)]
struct Links {
    /// The root's real path, once a link needs it.
    root: Option<PathBuf>,
    /// Real paths of the linked folders followed.
    trees: Vec<PathBuf>,
    /// Where a linked folder's walk would reach one of `trees` a second
    /// time (as walked), to be left out there.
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
        root: root.to_path_buf(),
        links: Mutex::default(),
        skipping: AtomicBool::new(false),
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
fn skip_by_attributes(meta: impl FnOnce() -> std::io::Result<fs::Metadata>, opts: &ScanOptions) -> Option<Skip> {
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
fn skip_by_attributes(_: impl FnOnce() -> std::io::Result<fs::Metadata>, _: &ScanOptions) -> Option<Skip> {
    None
}

impl Shared {
    /// Whether to read the folder a link (or junction) leads to: not when
    /// the walk of the root or of a tree already being read reaches it, or
    /// when it holds the root (a loop).  A folder that holds a tree followed
    /// earlier is read, all but that tree: every file is listed once,
    /// whichever link the scan reaches first.
    fn follow(&self, link: &Path) -> bool {
        let Ok(target) = fs::canonicalize(link) else { return false };
        let mut links = self.links.lock().expect("scan links poisoned");
        let Links { root, trees, skip } = &mut *links;
        let root = root.get_or_insert_with(|| fs::canonicalize(&self.root).unwrap_or_else(|_| self.root.clone()));
        if root.starts_with(&target) || std::iter::once(&*root).chain(trees.iter()).any(|t| self.walk_reaches(t, &target)) {
            return false;
        }
        let inner: Vec<PathBuf> = trees.iter().filter_map(|t| t.strip_prefix(&target).ok()).map(|rel| link.join(rel)).collect();
        if !inner.is_empty() {
            skip.extend(inner);
            self.skipping.store(true, Ordering::Release);
        }
        trees.push(target);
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

    /// Whether the walk must leave out subfolder `name` of `parent`: a link
    /// leads to it, and the scan reads it there.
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
        Err(e) if job.id == sh.root_id => {
            sh.feed.send(Msg::Failed(format!("Cannot read {}: {e}", job.path)));
            return Vec::new();
        }
        Err(_) => {
            sh.feed.send(Msg::Unreadable(PathBuf::from(&*job.path)));
            // Its (empty) last batch marks it read: until then, nothing that
            // sorts after it would count as settled.
            send_batch(sh, job, 0, Vec::new(), Vec::new(), true);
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
                Some(_) => sh.follow(&entry.path()),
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
        let (mut c, root_id) = Collection::for_folder(&dir.path().to_string_lossy(), Sort::Name, 7);
        let (feed, inbox) = channel(Arc::new(|| {}));
        let _scan = scan_folder(dir.path(), root_id, c.dir_ids(), ScanOptions::new(Sort::Name, true), feed);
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

    /// Assert that a scan of `root` lists the files named `expected` (in
    /// name order), in every order, with 1, 2 and 8 threads, five times
    /// each: the workers reach links in a different order every time.
    #[cfg(unix)]
    fn assert_listed_once(root: &Path, include_hidden: bool, expected: &[&str]) {
        for sort in Sort::ALL {
            for threads in [1, 2, 8] {
                for _ in 0..5 {
                    let (mut c, root_id) = Collection::for_folder(&root.to_string_lossy(), sort, 7);
                    let (feed, inbox) = channel(Arc::new(|| {}));
                    let opts = ScanOptions { threads, include_hidden, ..ScanOptions::new(sort, true) };
                    let _scan = scan_folder(root, root_id, c.dir_ids(), opts, feed);
                    inbox.drain_to_end(|m| c.apply(m));
                    let mut names: Vec<_> = rel(&c, root).iter().map(|p| p.rsplit('/').next().unwrap().to_owned()).collect();
                    names.sort();
                    let at = format!("{} {sort:?} {threads} hidden {include_hidden}", root.display());
                    assert_eq!(names, expected, "{at}: {:?}", rel(&c, root));
                }
            }
        }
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
                assert_listed_once(&dir.path().join(root), include_hidden, expected);
            }
        }
        // Links into the root's own hidden folders, the inner one first by
        // name or not.
        make(dir.path(), &["r6/t.jpg", "r6/.h/sub/s.jpg"], &[("r6/fav", "r6/.h/sub")]);
        make(dir.path(), &["r7/t.jpg", "r7/.h/x.jpg", "r7/.h/sub/s.jpg"], &[("r7/fav", "r7/.h/sub"), ("r7/more", "r7/.h")]);
        make(dir.path(), &["r8/t.jpg", "r8/.h/x.jpg", "r8/.h/sub/s.jpg"], &[("r8/fav", "r8/.h/sub"), ("r8/a", "r8/.h")]);
        for include_hidden in [false, true] {
            assert_listed_once(&dir.path().join("r6"), include_hidden, &hid);
            assert_listed_once(&dir.path().join("r7"), include_hidden, &["s.jpg", "t.jpg", "x.jpg"]);
            assert_listed_once(&dir.path().join("r8"), include_hidden, &["s.jpg", "t.jpg", "x.jpg"]);
        }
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
        assert_eq!(why, "Subfolders are left out: see Include subfolders in the menu\n2 files unreadable");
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
