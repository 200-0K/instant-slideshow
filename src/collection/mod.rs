//! A slideshow's items: everything found in a folder tree or list file,
//! kept in the session's order while the scan is still running.
//!
//! Items are compact records in one arena (about 40 bytes each, plus the
//! file name) and are addressed by a stable `u32` id, never by position:
//! positions shift as the scan inserts items, ids do not.  The order is a
//! comparator over ids (see `Store::cmp`), materialised by `OrderedIndex`.
//!
//! Orders and how they behave while a scan is in progress:
//!
//! * `Random` - by a seeded hash of the path.  Reproducible from the seed
//!   alone and unaffected by files appearing or disappearing elsewhere.
//! * `Name` - natural order of the full path, a folder's own files before
//!   its subfolders.  The scanner walks folders in this same order, so the
//!   first items are final as soon as the folders before them are read
//!   ("settled", see `Collection::is_settled`).
//! * `Date` - newest modification time first (ties by folder, then by
//!   name); final once the scan ends.
//! * `Native` - list file order, or the order the file system returns
//!   folder entries in (the fastest: nothing is sorted).

pub mod index;
pub mod listfile;
pub mod natural;
pub mod probe;
pub mod scan;

use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};

use serde::{Deserialize, Serialize};

use crate::media::anim::Wake;
use crate::media::format::{Category, Format, category_of};
use crate::roots::{in_short, name_of};
use crate::store::group;
pub use index::Mask;
use index::OrderedIndex;
use probe::Probe;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Sort {
    #[default]
    Random,
    Name,
    Date,
    /// List order for a list file, file system order for a folder.
    Native,
}

impl Sort {
    pub const ALL: [Sort; 4] = [Sort::Random, Sort::Name, Sort::Date, Sort::Native];

    pub fn label(self, list_mode: bool) -> &'static str {
        match self {
            Sort::Random => "Random",
            Sort::Name => "Name",
            Sort::Date => "Newest first",
            Sort::Native if list_mode => "List order",
            Sort::Native => "Disk order",
        }
    }

    pub fn parse(s: &str) -> Option<Sort> {
        Some(match s.to_ascii_lowercase().as_str() {
            "random" | "shuffle" => Sort::Random,
            "name" => Sort::Name,
            "date" | "newest" => Sort::Date,
            "native" | "file" | "disk" | "list" => Sort::Native,
            _ => return None,
        })
    }
}

/// One file as reported by the scanner or a list file.
#[derive(Debug)]
pub struct FileEntry {
    pub name: String,
    pub format: Format,
    /// Modification time (nanoseconds since the epoch); 0 when not needed.
    pub mtime: i64,
}

/// A folder announced by its parent's batch, not read yet.
#[derive(Debug)]
pub struct NewDir {
    pub id: u32,
    pub path: Box<str>,
    pub seqpath: Box<[u32]>,
}

/// Part of one folder's listing.  A large folder arrives in several batches;
/// the last one carries its subfolders.
#[derive(Debug)]
pub struct DirBatch {
    pub id: u32,
    pub path: Box<str>,
    /// Position of this folder in a file-system-order walk: its root's
    /// place among the roots, then the entry index of each folder on the
    /// way down from there.
    pub seqpath: Box<[u32]>,
    /// Entry index (in the folder) of `files[0]`.
    pub first_seq: u32,
    pub files: Vec<FileEntry>,
    pub subdirs: Vec<NewDir>,
    pub last: bool,
}

/// Messages from a source (scanner or list file reader) to its collection.
#[derive(Debug)]
pub enum Msg {
    Dir(DirBatch),
    /// Absolute paths from a list file, in list order from line `first_seq`,
    /// each with its modification time (0 when not needed).
    Paths {
        first_seq: u32,
        paths: Vec<(String, i64)>,
    },
    /// A folder that could not be read (permissions, vanished, I/O error).
    /// Its last batch still follows, empty.
    Unreadable(PathBuf),
    /// The same for one of the slideshow's own folders.
    Missing(Missing),
    /// Files left out: online-only placeholders that opening would
    /// download (pictures, videos and subfolders), and others that cannot be
    /// shown (names that are not valid Unicode, broken links, unreadable
    /// entries).  `folders` counts the subfolders not read because the
    /// session leaves subfolders out.
    Skipped {
        online_only: u32,
        other: u32,
        folders: u32,
    },
    /// The source failed as a whole (list file missing, every one of the
    /// slideshow's folders unreadable).
    Failed(String),
    Done,
}

/// A folder of the slideshow's own that could not be read.
#[derive(Clone, Debug, PartialEq)]
pub struct Missing {
    pub path: PathBuf,
    /// It is there; else it was moved or deleted, or its drive is not
    /// connected.
    pub found: bool,
}

#[derive(Default, Clone, Debug)]
pub struct Stats {
    /// Of the slideshow's folders, those it plays without.
    pub missing: Vec<Missing>,
    pub unreadable_dirs: u32,
    /// Pictures, videos and subfolders not downloaded yet, which
    /// `ScanOptions::include_cloud` would show.
    pub online_only: u32,
    pub skipped: u32,
    pub non_media_lines: u32,
    /// Subfolders not read, because the session leaves them out.
    pub folders_left_out: u32,
    pub failure: Option<String>,
}

fn count(n: u32, one: &str, many: &str) -> String {
    format!("{} {}", group(n as usize), if n == 1 { one } else { many })
}

impl Stats {
    /// What was left out of the slideshow, for the user: "2 folders
    /// unreadable", "1,204 not downloaded".
    pub fn notes(&self) -> Vec<String> {
        let missing = self.missing.iter().filter(|m| !m.found).count() as u32;
        [
            (missing, "folder not found", "folders not found"),
            (self.unreadable_dirs + self.missing.len() as u32 - missing, "folder unreadable", "folders unreadable"),
            (self.online_only, "not downloaded", "not downloaded"),
            (self.skipped, "file unreadable", "files unreadable"),
        ]
        .into_iter()
        .filter(|&(n, ..)| n > 0)
        .map(|(n, one, many)| count(n, one, many))
        .collect()
    }

    /// Which of its folders the slideshow plays without, for the user.
    pub fn playing_without(&self) -> Option<String> {
        let names = |found| self.missing.iter().filter(|m| m.found == found).map(|m| name_of(&m.path)).collect::<Vec<_>>();
        let said = [("Can't find", names(false)), ("Can't read", names(true))];
        let said: String =
            said.iter().filter(|(_, names)| !names.is_empty()).map(|(what, names)| format!("{what} {}. ", in_short(names))).collect();
        (!said.is_empty() && self.failure.is_none()).then(|| said + "Playing the rest.")
    }

    /// Why a source that has been read to the end shows nothing, when that
    /// is known: every reason, one a line.  Folders that are not there and
    /// left-out subfolders come first, as the likeliest, and one reason
    /// never hides another.
    pub fn why_empty(&self) -> Option<String> {
        if let Some(f) = &self.failure {
            return Some(f.clone());
        }
        if self.non_media_lines > 0 {
            // A list: nothing else is counted for it.
            return Some(format!("{} of the list: no pictures or videos", count(self.non_media_lines, "line", "lines")));
        }
        let gone = |m: &Missing| format!("{} {}", m.path.display(), if m.found { "cannot be read" } else { "was not found" });
        let mut why: Vec<String> = self.missing.iter().map(gone).collect();
        if self.folders_left_out > 0 {
            why.push("Subfolders are left out: see Folders in the menu".to_owned());
        }
        if self.online_only > 0 {
            let files = count(self.online_only, "file is", "files are");
            why.push(format!("{files} online only. To show them, tick \u{201c}Include online-only files\u{201d} on the start screen."));
        }
        // What could not be read; the rest has its line above.
        let unreadable = Stats { missing: Vec::new(), online_only: 0, ..self.clone() }.notes();
        if !unreadable.is_empty() {
            why.push(unreadable.join(", "));
        }
        (!why.is_empty()).then(|| why.join("\n"))
    }
}

const INDEXED: u8 = 1;
const DELETED: u8 = 2;
/// `seq` of an item that is known but not found by the source yet.
const UNSEEN: u32 = u32::MAX;

struct Dir {
    path: Box<str>,
    seqpath: Box<[u32]>,
}

struct Item {
    dir: u32,
    name_at: u32,
    name_len: u16,
    format: u8,
    cat: u8,
    flags: u8,
    seq: u32,
    hash: u64,
    mtime: i64,
}

/// Everything the order comparator needs, kept apart from the index so the
/// index can be mutated while the comparator borrows this.
struct Store {
    sort: Sort,
    list_mode: bool,
    dirs: Vec<Option<Dir>>,
    items: Vec<Item>,
    names: String,
}

impl Store {
    /// A GIF, WebP or PNG whose category was guessed from its extension:
    /// (id, path, format) to check.
    fn may_animate(&self, id: u32) -> Option<(u32, PathBuf, Format)> {
        let it = &self.items[id as usize];
        let format = Format::from_u8(it.format);
        (matches!(format, Format::Gif | Format::Webp | Format::Png) && it.flags & DELETED == 0)
            .then(|| (id, Path::new(&*self.dir(id).path).join(self.name(id)), format))
    }

    fn name(&self, id: u32) -> &str {
        let it = &self.items[id as usize];
        &self.names[it.name_at as usize..it.name_at as usize + it.name_len as usize]
    }

    fn dir(&self, id: u32) -> &Dir {
        self.dirs[self.items[id as usize].dir as usize].as_ref().expect("an item's folder is registered before the item")
    }

    fn cmp(&self, a: u32, b: u32) -> Ordering {
        if a == b {
            return Ordering::Equal;
        }
        let (x, y) = (&self.items[a as usize], &self.items[b as usize]);
        let by_order = match self.sort {
            Sort::Random => x.hash.cmp(&y.hash),
            // Equal times (a burst, an unzipped folder) must not fall back
            // to the order the scan happened to deliver them in.  Any fixed
            // folder order will do, and a byte compare is cheap: a big tree
            // in Date order compares tied paths about 20 times per item.
            Sort::Date => y.mtime.cmp(&x.mtime).then_with(|| self.by_path(a, b, str::cmp)),
            Sort::Name => self.by_path(a, b, natural::compare),
            Sort::Native if self.list_mode || x.dir == y.dir => x.seq.cmp(&y.seq),
            Sort::Native => self.dir(a).seqpath.cmp(&self.dir(b).seqpath),
        };
        by_order.then(a.cmp(&b))
    }

    /// By folder, in the order `dirs` puts their paths, then by name in
    /// natural order.
    fn by_path(&self, a: u32, b: u32, dirs: fn(&str, &str) -> Ordering) -> Ordering {
        if self.items[a as usize].dir == self.items[b as usize].dir {
            return natural::compare(self.name(a), self.name(b));
        }
        self.against(a, &self.dir(b).path, self.name(b), dirs)
    }

    /// How `id` compares with the file `name` in `dir`, as `by_path` does.
    fn against(&self, id: u32, dir: &str, name: &str, dirs: fn(&str, &str) -> Ordering) -> Ordering {
        dirs(&self.dir(id).path, dir).then_with(|| natural::compare(self.name(id), name))
    }
}

/// Folder key in the order a scan is walked, for the "settled" frontier.
#[derive(PartialEq, Eq)]
enum PendingKey {
    /// With the folder's id: one given by its own path may be listed again
    /// by the walk of another, and is read once.
    Name(Box<str>, u32),
    Seq(Box<[u32]>),
}

impl Ord for PendingKey {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (PendingKey::Name(a, i), PendingKey::Name(b, j)) => natural::compare(a, b).then(i.cmp(j)),
            (PendingKey::Seq(a), PendingKey::Seq(b)) => a.cmp(b),
            _ => unreachable!("one collection uses one kind of key"),
        }
    }
}

impl PartialOrd for PendingKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// The folder and the name of the file that a line of a list names.
fn split_line(path: &str) -> Option<(&str, &str)> {
    let i = path.rfind(['/', '\\'])?;
    // A drive's root keeps its separator: "C:" alone means that drive's
    // current folder.
    let dir = if path[..i].ends_with(':') { &path[..i + 1] } else { &path[..i] };
    let name = &path[i + 1..];
    (!name.is_empty()).then_some((if dir.is_empty() { "/" } else { dir }, name))
}

/// Key used to match paths: case-insensitive where the file system is.
pub fn path_key(path: &str) -> String {
    let unified: String = path.chars().map(|c| if c == '\\' { '/' } else { c }).collect();
    let trimmed = unified.trim_end_matches('/');
    let trimmed = if trimmed.is_empty() { "/" } else { trimmed };
    if cfg!(windows) { trimmed.to_lowercase() } else { trimmed.to_owned() }
}

/// Feed `s` to the hasher exactly as `path_key(s)` would spell it, without
/// allocating: this runs once per item, a million times on a big folder.
fn hash_key_part(h: &mut xxhash_rust::xxh3::Xxh3, s: &str) {
    let s = s.trim_end_matches(['/', '\\']);
    let s = if s.is_empty() { "/" } else { s };
    let mut buf = [0u8; 256];
    let mut n = 0;
    for c in s.chars() {
        let c = if c == '\\' { '/' } else { c };
        let mut fold = |c: char| {
            if n + 4 > buf.len() {
                h.update(&buf[..n]);
                n = 0;
            }
            n += c.encode_utf8(&mut buf[n..]).len();
        };
        if cfg!(windows) && !c.is_ascii() {
            c.to_lowercase().for_each(&mut fold);
        } else if cfg!(windows) {
            fold(c.to_ascii_lowercase());
        } else {
            fold(c);
        }
    }
    h.update(&buf[..n]);
}

fn path_hash(seed: u64, dir: &str, name: &str) -> u64 {
    let mut h = xxhash_rust::xxh3::Xxh3::with_seed(seed);
    hash_key_part(&mut h, dir);
    h.update(b"/");
    hash_key_part(&mut h, name);
    h.digest()
}

pub struct Collection {
    pub seed: u64,
    st: Store,
    index: OrderedIndex,
    /// Files shown before the source reached them, by folder key then name.
    prereg: HashMap<String, Vec<(String, u32)>>,
    /// Folders announced but not read yet (Name and Native orders only).
    pending: BTreeSet<PendingKey>,
    /// List mode: folder id by folder key.
    list_dirs: HashMap<String, u32>,
    last_list_dir: Option<u32>,
    next_dir: Arc<AtomicU32>,
    /// Reads GIF, WebP and PNG headers while a media filter is on.
    probe: Option<Probe>,
    pub done: bool,
    pub stats: Stats,
}

impl Collection {
    fn new(sort: Sort, seed: u64, list_mode: bool) -> Collection {
        Collection {
            seed,
            st: Store { sort, list_mode, dirs: Vec::new(), items: Vec::new(), names: String::new() },
            index: OrderedIndex::default(),
            prereg: HashMap::new(),
            pending: BTreeSet::new(),
            list_dirs: HashMap::new(),
            last_list_dir: None,
            next_dir: Arc::new(AtomicU32::new(0)),
            probe: None,
            done: false,
            stats: Stats::default(),
        }
    }

    /// A collection fed by a scan of the folders `roots`, whose places among
    /// them are their ids.
    pub fn for_folders(roots: &[PathBuf], sort: Sort, seed: u64) -> Collection {
        let mut c = Collection::new(sort, seed, false);
        for root in roots {
            let id = c.alloc_dir();
            c.track_pending(id, &root.to_string_lossy(), &[id]);
        }
        c
    }

    pub fn for_list(sort: Sort, seed: u64) -> Collection {
        Collection::new(sort, seed, true)
    }

    /// Shared folder id counter: the scanner numbers the folders it finds.
    pub fn dir_ids(&self) -> Arc<AtomicU32> {
        self.next_dir.clone()
    }

    pub fn sort(&self) -> Sort {
        self.st.sort
    }

    pub fn list_mode(&self) -> bool {
        self.st.list_mode
    }

    fn alloc_dir(&self) -> u32 {
        self.next_dir.fetch_add(1, AtomicOrdering::Relaxed)
    }

    fn set_dir(&mut self, id: u32, path: Box<str>, seqpath: Box<[u32]>) {
        let i = id as usize;
        if self.st.dirs.len() <= i {
            self.st.dirs.resize_with(i + 1, || None);
        }
        self.st.dirs[i] = Some(Dir { path, seqpath });
    }

    fn pending_key(&self, id: u32, path: &str, seqpath: &[u32]) -> Option<PendingKey> {
        match self.st.sort {
            Sort::Name => Some(PendingKey::Name(path.into(), id)),
            Sort::Native => Some(PendingKey::Seq(seqpath.into())),
            Sort::Random | Sort::Date => None,
        }
    }

    fn track_pending(&mut self, id: u32, path: &str, seqpath: &[u32]) {
        if let Some(k) = self.pending_key(id, path, seqpath) {
            self.pending.insert(k);
        }
    }

    fn push_item(&mut self, dir: u32, dir_path: &str, name: &str, format: Format, seq: u32, mtime: i64) -> Option<u32> {
        let id = u32::try_from(self.st.items.len()).ok().filter(|&id| id < u32::MAX)?;
        let name_at = u32::try_from(self.st.names.len()).ok()?;
        let name_len = u16::try_from(name.len()).ok()?;
        self.st.names.push_str(name);
        self.st.items.push(Item {
            dir,
            name_at,
            name_len,
            format: format as u8,
            cat: category_of(name, format) as u8,
            flags: 0,
            seq,
            hash: path_hash(self.seed, dir_path, name),
            mtime,
        });
        Some(id)
    }

    /// Make a file known before the source finds it, so it can be shown at
    /// once (the file a session resumes at, or the one the user opened).
    /// It joins the order when the scan reaches it, keeping this id; until
    /// then Date order places it by `mtime`, which the caller read (0 if it
    /// does not matter, or is not known).  Nothing here asks the drive: the
    /// window's thread calls this.
    pub fn preregister(&mut self, path: &Path, mtime: i64) -> Option<u32> {
        let (dir_path, name) = self.split(path)?;
        let format = Format::from_name(name)?;
        let dir = self.alloc_dir();
        self.set_dir(dir, dir_path.into(), Box::new([]));
        let id = self.push_item(dir, dir_path, name, format, UNSEEN, mtime)?;
        self.prereg.entry(path_key(dir_path)).or_default().push((path_key(name), id));
        Some(id)
    }

    /// The folder and the name of the file `path`, as the source tells them
    /// apart: a list's lines by their text ("./a.jpg" is in "/list/.").
    fn split<'a>(&self, path: &'a Path) -> Option<(&'a str, &'a str)> {
        if self.st.list_mode {
            return split_line(path.to_str()?);
        }
        Some((path.parent()?.to_str()?, path.file_name()?.to_str()?))
    }

    fn take_prereg(&mut self, dir_path: &str, name: &str) -> Option<u32> {
        if self.prereg.is_empty() {
            return None;
        }
        let key = path_key(dir_path);
        let list = self.prereg.get_mut(&key)?;
        let at = list.iter().position(|(n, _)| *n == path_key(name))?;
        let (_, id) = list.swap_remove(at);
        if list.is_empty() {
            self.prereg.remove(&key);
        }
        Some(id)
    }

    /// Add whatever a source sent.  Cheap per message; the caller decides how
    /// many to apply per frame.
    pub fn apply(&mut self, msg: Msg) {
        match msg {
            Msg::Dir(batch) => self.apply_dir(batch),
            Msg::Paths { first_seq, paths } => self.apply_paths(first_seq, paths),
            Msg::Unreadable(_) => self.stats.unreadable_dirs += 1,
            Msg::Missing(m) => self.stats.missing.push(m),
            Msg::Skipped { online_only, other, folders } => {
                self.stats.online_only += online_only;
                self.stats.skipped += other;
                self.stats.folders_left_out += folders;
            }
            Msg::Failed(why) => {
                self.stats.failure = Some(why);
                self.done = true;
            }
            Msg::Done => {
                self.done = true;
                self.pending.clear();
            }
        }
    }

    fn apply_dir(&mut self, b: DirBatch) {
        self.set_dir(b.id, b.path.clone(), b.seqpath.clone());
        if b.last {
            if let Some(k) = self.pending_key(b.id, &b.path, &b.seqpath) {
                self.pending.remove(&k);
            }
            for sub in &b.subdirs {
                self.track_pending(sub.id, &sub.path, &sub.seqpath);
            }
        }
        let mut ids = Vec::with_capacity(b.files.len());
        let mut cats = Vec::with_capacity(b.files.len());
        for (k, f) in b.files.into_iter().enumerate() {
            let seq = b.first_seq + k as u32;
            let id = match self.take_prereg(&b.path, &f.name) {
                Some(id) => {
                    let it = &mut self.st.items[id as usize];
                    it.dir = b.id;
                    it.seq = seq;
                    if f.mtime != 0 {
                        it.mtime = f.mtime;
                    }
                    if it.flags & DELETED != 0 {
                        continue;
                    }
                    id
                }
                None => match self.push_item(b.id, &b.path, &f.name, f.format, seq, f.mtime) {
                    Some(id) => id,
                    None => {
                        self.stats.skipped += 1;
                        continue;
                    }
                },
            };
            self.st.items[id as usize].flags |= INDEXED;
            ids.push(id);
            cats.push(self.st.items[id as usize].cat);
        }
        let st = &self.st;
        match st.sort {
            // One folder's files are adjacent in these orders.
            Sort::Name | Sort::Native => self.index.insert_run(&ids, &cats, |a, b| st.cmp(a, b)),
            Sort::Random | Sort::Date => {
                for (&id, &cat) in ids.iter().zip(&cats) {
                    self.index.insert(id, cat, |a, b| st.cmp(a, b));
                }
            }
        }
    }

    fn apply_paths(&mut self, first_seq: u32, paths: Vec<(String, i64)>) {
        for (k, (path, mtime)) in paths.into_iter().enumerate() {
            let seq = first_seq + k as u32;
            let Some((dir_path, name)) = split_line(&path) else {
                self.stats.non_media_lines += 1;
                continue;
            };
            let Some(format) = Format::from_name(name) else {
                self.stats.non_media_lines += 1;
                continue;
            };
            // Lists are usually grouped by folder: try the last one first.
            let dir = match self.last_list_dir {
                Some(d) if *self.st.dirs[d as usize].as_ref().expect("list folder").path == *dir_path => d,
                _ => {
                    let key = path_key(dir_path);
                    match self.list_dirs.get(&key) {
                        Some(&d) => d,
                        None => {
                            let d = self.alloc_dir();
                            self.set_dir(d, dir_path.into(), Box::new([]));
                            self.list_dirs.insert(key, d);
                            d
                        }
                    }
                }
            };
            self.last_list_dir = Some(dir);
            let id = match self.take_prereg(dir_path, name) {
                Some(id) => {
                    // It joins its folder, to sort among its neighbours.
                    let it = &mut self.st.items[id as usize];
                    it.seq = seq;
                    it.dir = dir;
                    if mtime != 0 {
                        it.mtime = mtime;
                    }
                    id
                }
                None => match self.push_item(dir, dir_path, name, format, seq, mtime) {
                    Some(id) => id,
                    None => {
                        self.stats.skipped += 1;
                        continue;
                    }
                },
            };
            if self.st.items[id as usize].flags & DELETED != 0 {
                continue;
            }
            if self.st.sort == Sort::Random {
                self.key_apart(id, seq);
            }
            let it = &mut self.st.items[id as usize];
            it.flags |= INDEXED;
            let cat = it.cat;
            let st = &self.st;
            self.index.insert(id, cat, |a, b| st.cmp(a, b));
        }
    }

    /// A path listed twice has the same Random key twice, so it would play
    /// twice in a row: a later copy gets a key of its own, from its line.
    /// The first keeps the plain path key, so resuming finds it as before.
    fn key_apart(&mut self, id: u32, seq: u32) {
        let st = &self.st;
        let hash = st.items[id as usize].hash;
        let around = self.index.around(|x| st.cmp(x, id) == Ordering::Less);
        if around.into_iter().flatten().any(|x| st.items[x as usize].hash == hash) {
            self.st.items[id as usize].hash = hash ^ xxhash_rust::xxh3::xxh3_64_with_seed(&seq.to_le_bytes(), self.seed);
        }
    }

    // --- Queries --------------------------------------------------------

    pub fn path(&self, id: u32) -> PathBuf {
        Path::new(&*self.st.dir(id).path).join(self.st.name(id))
    }

    pub fn name(&self, id: u32) -> &str {
        self.st.name(id)
    }

    /// The number of the folder it is in.
    pub fn dir_id(&self, id: u32) -> u32 {
        self.st.items[id as usize].dir
    }

    pub fn format(&self, id: u32) -> Format {
        Format::from_u8(self.st.items[id as usize].format)
    }

    pub fn category(&self, id: u32) -> Category {
        match self.st.items[id as usize].cat {
            0 => Category::Image,
            1 => Category::Video,
            _ => Category::Animation,
        }
    }

    /// File `id` under `cat`, what it turned out to be once opened (a still
    /// WebP is an image, an animated PNG an animation).  Its place in the
    /// order stays.  Returns whether anything changed.
    pub fn set_category(&mut self, id: u32, cat: Category) -> bool {
        let Some(it) = self.st.items.get_mut(id as usize).filter(|it| it.cat != cat as u8) else {
            return false;
        };
        it.cat = cat as u8;
        if it.flags & INDEXED != 0 {
            let st = &self.st;
            self.index.set_category(id, cat as u8, |a, b| st.cmp(a, b));
        }
        true
    }

    /// While filter `mask` tells images from animations: have the headers
    /// of the GIF, WebP and PNG files found so far read on a thread of
    /// their own (see `probe`), and refile those read since the last call.
    /// Returns whether any category changed.
    pub fn check_categories(&mut self, mask: Mask, wake: &Wake) -> bool {
        if !tells_animations_apart(mask) {
            return false;
        }
        let probe = self.probe.get_or_insert_with(|| Probe::start(wake.clone()));
        let new = probe.next..self.st.items.len();
        probe.next = new.end;
        let jobs: Vec<_> = new.filter_map(|i| self.st.may_animate(i as u32)).collect();
        let found = probe.exchange(jobs);
        found.into_iter().fold(false, |changed, (id, cat)| self.set_category(id, cat) || changed)
    }

    /// `check_categories` for everything at once, waiting for the reads
    /// (the web view, which builds a playlist in one go).
    pub fn check_categories_now(&mut self, mask: Mask) {
        if !tells_animations_apart(mask) {
            return;
        }
        let files: Vec<_> = (0..self.st.items.len() as u32).filter_map(|id| self.st.may_animate(id)).collect();
        for (id, cat) in probe::categories(&files) {
            self.set_category(id, cat);
        }
    }

    pub fn is_live(&self, id: u32) -> bool {
        self.st.items.get(id as usize).is_some_and(|it| it.flags & DELETED == 0)
    }

    pub fn is_indexed(&self, id: u32) -> bool {
        self.st.items.get(id as usize).is_some_and(|it| it.flags & INDEXED != 0)
    }

    pub fn matches(&self, id: u32, mask: Mask) -> bool {
        mask & (1 << self.st.items[id as usize].cat) != 0
    }

    /// Items in the order (found so far) matching `mask`.
    pub fn count(&self, mask: Mask) -> usize {
        self.index.count(mask)
    }

    /// Every item found so far, media or not filtered.
    pub fn len(&self) -> usize {
        self.index.len()
    }

    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    /// 0-based position of `id` among items matching `mask`.
    pub fn rank(&self, id: u32, mask: Mask) -> Option<usize> {
        if !self.is_indexed(id) || !self.matches(id, mask) {
            return None;
        }
        let st = &self.st;
        let pos = self.index.position(id, |a, b| st.cmp(a, b))?;
        Some(self.index.rank(pos, mask))
    }

    /// The `k`-th item (0-based) among items matching `mask`.
    pub fn at_rank(&self, k: usize, mask: Mask) -> Option<u32> {
        self.index.select(k, mask).and_then(|p| self.index.get(p))
    }

    /// Whether `id`'s place in the order is final: nothing still to be read
    /// can sort before it.  Always true once the source is done.
    pub fn is_settled(&self, id: u32) -> bool {
        if self.done {
            return true;
        }
        match self.st.sort {
            Sort::Random | Sort::Date => false,
            Sort::Native if self.st.list_mode => self.is_indexed(id),
            Sort::Name if self.st.list_mode => false,
            Sort::Name | Sort::Native => match self.pending.first() {
                None => true,
                Some(PendingKey::Name(p, _)) => natural::compare(&self.st.dir(id).path, p) == Ordering::Less,
                Some(PendingKey::Seq(s)) => *self.st.dir(id).seqpath < **s,
            },
        }
    }

    /// Where a fresh session starts: the first item matching `mask` once it
    /// can no longer be displaced (Name, Native), or the first in the order
    /// found so far (Random: whatever the scan found by the time the window
    /// is ready, so each fresh session starts somewhere new; Date: newest so
    /// far).  `None` means "not yet".
    pub fn start_item(&self, mask: Mask) -> Option<u32> {
        let id = self.index.next_match(0, mask).and_then(|p| self.index.get(p))?;
        match self.st.sort {
            Sort::Name | Sort::Native if !self.is_settled(id) => None,
            _ => Some(id),
        }
    }

    /// The item after (or before) `id` in the order among items matching
    /// `mask`, wrapping around at the ends if `wrap`.  `id` need not be in the order
    /// any more (deleted) or yet (pre-registered): its neighbours are found
    /// by its sort key, except in Native order where an unseen item has no
    /// key and `hint` (its last known rank) is used.
    pub fn neighbour(&self, id: u32, mask: Mask, forward: bool, hint: Option<usize>, wrap: bool) -> Option<u32> {
        let st = &self.st;
        let ix = &self.index;
        let pos = match ix.position(id, |a, b| st.cmp(a, b)) {
            Some(p) => p + usize::from(forward),
            None if st.sort == Sort::Native && st.items[id as usize].seq == UNSEEN => {
                match ix.select(hint.unwrap_or(0), mask) {
                    Some(at) => at,
                    // The scan has not reached its place yet: nothing found
                    // so far is next to it, either way.
                    None if !self.done => return None,
                    None => ix.len(),
                }
            }
            None => ix.partition(|x| st.cmp(x, id) == Ordering::Less),
        };
        let found = if forward {
            ix.next_match(pos, mask).or_else(|| ix.next_match(0, mask).filter(|_| wrap))
        } else {
            ix.prev_match(pos, mask).or_else(|| ix.prev_match(ix.len(), mask).filter(|_| wrap))
        };
        found.and_then(|p| ix.get(p))
    }

    /// Items matching `mask` in the order, from the one after `id` round to
    /// where that started, each once.
    pub fn following(&self, id: u32, mask: Mask, hint: Option<usize>) -> impl Iterator<Item = u32> + '_ {
        let first = self.neighbour(id, mask, true, hint, true).and_then(|next| self.rank(next, mask));
        let n = first.map_or(0, |_| self.count(mask));
        (0..n).filter_map(move |k| self.at_rank((first? + k) % n, mask))
    }

    /// Where in the order the file `path` is, or would be if it were there
    /// (its drive is not connected, say): what `from` goes by.  None in an
    /// order that a path alone has no place in.
    pub fn place(&self, path: &Path) -> Option<usize> {
        let (dir, name) = self.split(path)?;
        let (st, ix) = (&self.st, &self.index);
        match st.sort {
            Sort::Random => {
                let hash = path_hash(self.seed, dir, name);
                Some(ix.partition(|x| st.items[x as usize].hash < hash))
            }
            Sort::Name => Some(ix.partition(|x| st.against(x, dir, name, natural::compare) == Ordering::Less)),
            Sort::Date | Sort::Native => None,
        }
    }

    /// The item at `place`, or the first after it that matches `mask`: once
    /// everything is found, round again from the start.
    pub fn from(&self, place: usize, mask: Mask) -> Option<u32> {
        let ix = &self.index;
        let again = || if self.done { ix.next_match(0, mask) } else { None };
        ix.next_match(place, mask).or_else(again).and_then(|p| ix.get(p))
    }

    /// Take an item out of the order (its file was deleted).  Returns false
    /// if it was already gone.
    pub fn remove(&mut self, id: u32) -> bool {
        let Some(it) = self.st.items.get_mut(id as usize) else {
            return false;
        };
        if it.flags & DELETED != 0 {
            return false;
        }
        it.flags |= DELETED;
        let was_indexed = it.flags & INDEXED != 0;
        it.flags &= !INDEXED;
        if was_indexed {
            let st = &self.st;
            self.index.remove(id, |a, b| st.cmp(a, b));
        }
        true
    }

    /// Put a removed item back (its deletion was undone).
    pub fn restore(&mut self, id: u32) {
        let Some(it) = self.st.items.get_mut(id as usize) else {
            return;
        };
        if it.flags & DELETED == 0 {
            return;
        }
        it.flags &= !DELETED;
        if it.seq != UNSEEN {
            it.flags |= INDEXED;
            let cat = it.cat;
            let st = &self.st;
            self.index.insert(id, cat, |a, b| st.cmp(a, b));
        }
    }

    /// Unread folders and pending pre-registrations, for debugging/tests.
    #[cfg(test)]
    fn pending_count(&self) -> usize {
        self.pending.len()
    }
}

/// Whether filter `mask` shows images or animations but not both: only
/// then does it matter which GIF, WebP and PNG files animate.
fn tells_animations_apart(mask: Mask) -> bool {
    let shows = |cat: Category| mask & (1 << cat as u8) != 0;
    shows(Category::Image) != shows(Category::Animation)
}

/// Modification time in nanoseconds since the epoch, 0 if unknown.  Whole
/// seconds would tie photos taken in the same second.
pub(crate) fn modified_ns(meta: std::io::Result<std::fs::Metadata>) -> i64 {
    meta.and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
}

/// Where the user is in a collection, and how they got there.
///
/// "Previous" walks back through the slides stepped through (like a
/// browser's Back), so it stays meaningful while the scan is still inserting
/// items between the ones already seen.  A jump (to a position, the first or
/// last slide, another filter) starts afresh, and with nothing to go back to
/// "Previous" is the order's predecessor.
pub struct Navigator {
    pub current: Option<u32>,
    back: Vec<u32>,
    forward: Vec<u32>,
    pub mask: Mask,
    /// Last known rank of `current`, for Native order before the scan has
    /// reached a resumed item.
    pub hint: Option<usize>,
    /// Stepping past the last item goes to the first, and back.  Off while
    /// the scan may still find what comes next.
    pub wrap: bool,
    /// The last step went back (see `onward`).
    backward: bool,
}

const HISTORY_MAX: usize = 10_000;

impl Navigator {
    pub fn new(mask: Mask) -> Navigator {
        Navigator { current: None, back: Vec::new(), forward: Vec::new(), mask, hint: None, wrap: true, backward: false }
    }

    fn usable(&self, c: &Collection, id: u32) -> bool {
        c.is_live(id) && c.matches(id, self.mask) && Some(id) != self.current
    }

    fn push_back(&mut self, id: u32) {
        self.back.push(id);
        if self.back.len() > HISTORY_MAX {
            self.back.drain(..HISTORY_MAX / 10);
        }
    }

    /// Show `id` as a jump (picking a position, a fresh start).
    pub fn jump(&mut self, id: u32) {
        if self.current == Some(id) {
            return;
        }
        self.back.clear();
        self.forward.clear();
        self.current = Some(id);
        self.hint = None;
        self.backward = false;
    }

    /// Step forward; returns the new current item if it changed.
    pub fn next(&mut self, c: &Collection) -> Option<u32> {
        self.backward = false;
        while let Some(id) = self.forward.pop() {
            if self.usable(c, id) {
                if let Some(cur) = self.current {
                    self.push_back(cur);
                }
                self.current = Some(id);
                return Some(id);
            }
        }
        let next = match self.current {
            Some(cur) => c.neighbour(cur, self.mask, true, self.hint, self.wrap)?,
            None => c.start_item(self.mask).or_else(|| c.at_rank(0, self.mask))?,
        };
        if Some(next) == self.current {
            return None;
        }
        if let Some(cur) = self.current {
            self.push_back(cur);
        }
        self.hint = self.hint.map(|h| h + 1);
        self.current = Some(next);
        Some(next)
    }

    /// Step back; returns the new current item if it changed.
    pub fn prev(&mut self, c: &Collection) -> Option<u32> {
        self.backward = true;
        while let Some(id) = self.back.pop() {
            if self.usable(c, id) {
                if let Some(cur) = self.current {
                    self.forward.push(cur);
                }
                self.current = Some(id);
                return Some(id);
            }
        }
        let cur = self.current?;
        let prev = c.neighbour(cur, self.mask, false, self.hint, self.wrap)?;
        if prev == cur {
            return None;
        }
        self.forward.push(cur);
        self.hint = self.hint.and_then(|h| h.checked_sub(1));
        self.current = Some(prev);
        Some(prev)
    }

    /// Step on from a slide that turned out not to be in the filter (a
    /// still WebP under Animations): the way the last step went, forward
    /// after a jump, or else the other way.  Returns the new current item,
    /// None if nothing in the filter is found.
    pub fn onward(&mut self, c: &Collection) -> Option<u32> {
        if self.backward { self.prev(c).or_else(|| self.next(c)) } else { self.next(c).or_else(|| self.prev(c)) }
    }

    /// What `next` would show, without moving (for prefetching).
    pub fn peek_next(&self, c: &Collection) -> Option<u32> {
        if let Some(&id) = self.forward.iter().rev().find(|&&id| self.usable(c, id)) {
            return Some(id);
        }
        match self.current {
            Some(cur) => c.neighbour(cur, self.mask, true, self.hint, self.wrap).filter(|&n| n != cur),
            None => c.start_item(self.mask).or_else(|| c.at_rank(0, self.mask)),
        }
    }

    /// What `prev` would show, without moving.
    pub fn peek_prev(&self, c: &Collection) -> Option<u32> {
        if let Some(&id) = self.back.iter().rev().find(|&&id| self.usable(c, id)) {
            return Some(id);
        }
        let cur = self.current?;
        c.neighbour(cur, self.mask, false, self.hint, self.wrap).filter(|&n| n != cur)
    }

    /// The current item is being deleted: move to what follows it.
    pub fn leave_deleted(&mut self, c: &Collection) -> Option<u32> {
        let cur = self.current?;
        let next = c.neighbour(cur, self.mask, true, self.hint, true).filter(|&n| n != cur);
        self.current = next;
        next
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::format::ALL_CATEGORIES;

    fn batch(id: u32, path: &str, seqpath: &[u32], files: &[&str], subdirs: Vec<NewDir>) -> Msg {
        Msg::Dir(DirBatch {
            id,
            path: path.into(),
            seqpath: seqpath.into(),
            first_seq: 0,
            files: files.iter().map(|n| FileEntry { name: n.to_string(), format: Format::from_name(n).unwrap(), mtime: 0 }).collect(),
            subdirs,
            last: true,
        })
    }

    fn sub(id: u32, path: &str, seqpath: &[u32]) -> NewDir {
        NewDir { id, path: path.into(), seqpath: seqpath.into() }
    }

    /// A list file's lines, from its first.
    fn lines(paths: &[&str]) -> Msg {
        Msg::Paths { first_seq: 0, paths: paths.iter().map(|p| (p.to_string(), 0)).collect() }
    }

    fn names(c: &Collection) -> Vec<String> {
        (0..c.count(0xff)).map(|k| c.name(c.at_rank(k, 0xff).unwrap()).to_owned()).collect()
    }

    #[test]
    fn name_order_streams_and_settles_folder_by_folder() {
        let mut c = Collection::for_folders(&["/r".into()], Sort::Name, 1);
        assert_eq!(c.start_item(0xff), None);
        // Root holds b.jpg and two subfolders; "a" sorts first but files of
        // the root itself come before any subfolder.
        c.apply(batch(0, "/r", &[0], &["b.jpg", "a10.jpg", "a2.jpg"], vec![sub(1, "/r/z", &[0, 0]), sub(2, "/r/a", &[0, 1])]));
        let first = c.start_item(0xff).expect("root files are settled");
        assert_eq!(c.name(first), "a2.jpg");
        // /r/z arrives before /r/a: its files are not settled yet.
        c.apply(batch(1, "/r/z", &[0, 0], &["z.jpg"], vec![]));
        let z = c.at_rank(3, 0xff).unwrap();
        assert!(!c.is_settled(z));
        c.apply(batch(2, "/r/a", &[0, 1], &["x.jpg"], vec![]));
        assert!(c.is_settled(z));
        assert_eq!(names(&c), ["a2.jpg", "a10.jpg", "b.jpg", "x.jpg", "z.jpg"]);
        assert_eq!(c.pending_count(), 0);
    }

    /// A folder given, which joined the scan late and is left to the walk of
    /// the one it is in: that has yet to read it.
    #[test]
    fn a_folder_left_to_another_is_waited_for() {
        let mut c = Collection::for_folders(&["/r".into(), "/r/2020".into()], Sort::Name, 1);
        c.apply(batch(0, "/r", &[0], &[], vec![sub(2, "/r/2020", &[0, 0]), sub(3, "/r/2021", &[0, 1])]));
        c.apply(batch(1, "/r/2020", &[1], &[], vec![]));
        c.apply(batch(3, "/r/2021", &[0, 1], &["b.jpg"], vec![]));
        assert_eq!(c.start_item(0xff), None);
        c.apply(batch(2, "/r/2020", &[0, 0], &["a.jpg"], vec![]));
        assert_eq!(c.start_item(0xff).map(|id| c.name(id)), Some("a.jpg"));
    }

    /// The lines of a list are as `find .` writes them.
    #[test]
    fn a_list_s_file_is_found_by_its_line() {
        for sort in [Sort::Name, Sort::Random] {
            let mut c = Collection::for_list(sort, 1);
            let early = c.preregister(Path::new("/l/./c.jpg"), 0);
            c.apply(lines(&["/l/./b.jpg", "/l/./a.jpg", "/l/./c.jpg", "/l/./sub/d.jpg"]));
            c.apply(Msg::Done);
            assert_eq!(c.count(0xff), 4);
            for name in ["a.jpg", "b.jpg", "c.jpg", "sub/d.jpg"] {
                let path = Path::new("/l/.").join(name);
                let found = c.from(c.place(&path).unwrap(), 0xff).unwrap();
                assert_eq!(c.path(found), path);
                assert!(name != "c.jpg" || early == Some(found));
            }
        }
    }

    #[test]
    fn random_order_is_a_pure_function_of_seed_and_paths() {
        let build = |order: &[&str]| {
            let mut c = Collection::for_folders(&["/r".into()], Sort::Random, 42);
            for (i, n) in order.iter().enumerate() {
                c.apply(Msg::Dir(DirBatch {
                    id: 0,
                    path: "/r".into(),
                    seqpath: Box::new([0]),
                    first_seq: i as u32,
                    files: vec![FileEntry { name: n.to_string(), format: Format::Jpeg, mtime: 0 }],
                    subdirs: vec![],
                    last: false,
                }));
            }
            names(&c)
        };
        let files = ["1.jpg", "2.jpg", "3.jpg", "4.jpg", "5.jpg", "6.jpg"];
        let mut reversed = files;
        reversed.reverse();
        assert_eq!(build(&files), build(&reversed));
        assert_ne!(build(&files), files.map(String::from).to_vec());
    }

    #[test]
    fn preregistered_item_keeps_its_id_when_found() {
        let mut c = Collection::for_folders(&["/r".into()], Sort::Name, 1);
        let id = c.preregister(Path::new("/r/b.jpg"), 0).unwrap();
        assert!(!c.is_indexed(id));
        // Before discovery its neighbours are found by key.
        c.apply(batch(0, "/r", &[0], &["a.jpg", "b.jpg", "c.jpg"], vec![]));
        assert!(c.is_indexed(id));
        assert_eq!(c.count(0xff), 3);
        assert_eq!(c.rank(id, 0xff), Some(1));
        assert_eq!(c.path(id), PathBuf::from("/r/b.jpg"));
    }

    /// A file that is not there has the place it had: before what followed.
    #[test]
    fn what_follows_a_file_is_known_without_it() {
        let all = ["b.jpg", "a10.jpg", "a9.jpg", "c.jpg", "d.jpg"];
        let of = |sort, files: &[&str]| {
            let mut c = Collection::for_folders(&["/r".into()], sort, 1);
            c.apply(batch(0, "/r", &[0], files, vec![]));
            assert_eq!(c.from(files.len(), 0xff), None, "more may come");
            c.apply(Msg::Done);
            c
        };
        for sort in [Sort::Name, Sort::Random] {
            let whole = names(&of(sort, &all));
            for (i, gone) in whole.iter().enumerate() {
                let at =
                    |c: &Collection| c.place(&Path::new("/r").join(gone)).and_then(|at| c.from(at, 0xff)).map(|id| c.name(id).to_owned());
                assert_eq!(at(&of(sort, &all)).as_ref(), Some(gone), "{sort:?}");
                let rest: Vec<&str> = all.into_iter().filter(|n| n != gone).collect();
                assert_eq!(at(&of(sort, &rest)).as_ref(), Some(&whole[(i + 1) % all.len()]), "{sort:?}");
            }
        }
        for sort in [Sort::Date, Sort::Native] {
            assert_eq!(of(sort, &all).place(Path::new("/r/b.jpg")), None, "{sort:?}");
        }
        assert_eq!(of(Sort::Name, &[]).from(0, 0xff), None);
    }

    #[test]
    fn list_files_keep_line_order_and_skip_non_media() {
        let mut c = Collection::for_list(Sort::Native, 0);
        c.apply(lines(&["/x/2.jpg", "/y/notes.txt", "/x/1.png", "C:\\w\\v.MP4"]));
        c.apply(Msg::Done);
        assert_eq!(names(&c), ["2.jpg", "1.png", "v.MP4"]);
        assert_eq!(c.stats.non_media_lines, 1);
        assert_eq!(c.count(1 << Category::Video as u8), 1);
    }

    #[test]
    fn resumed_list_entry_sorts_among_its_folder() {
        // The file a session resumes at is registered before the list is
        // read; it must still land in its name position.
        let mut c = Collection::for_list(Sort::Name, 0);
        let early = c.preregister(Path::new("/p/c.jpg"), 0).unwrap();
        c.apply(lines(&["/p/a.jpg", "/p/b.jpg", "/p/c.jpg"]));
        c.apply(Msg::Done);
        assert_eq!(names(&c), ["a.jpg", "b.jpg", "c.jpg"]);
        assert_eq!(c.rank(early, 0xff), Some(2));
    }

    #[test]
    fn resumed_list_entry_takes_its_time_from_the_list_reader() {
        // Registered before its time was known, as when the drive was slow
        // to say: the reader's time places it, newest first.
        let mut c = Collection::for_list(Sort::Date, 0);
        let early = c.preregister(Path::new("/p/c.jpg"), 0).unwrap();
        let dated = [("/p/a.jpg", 3), ("/p/b.jpg", 1), ("/p/c.jpg", 2)];
        c.apply(Msg::Paths { first_seq: 0, paths: dated.iter().map(|&(p, t)| (p.to_owned(), t)).collect() });
        c.apply(Msg::Done);
        assert_eq!(names(&c), ["a.jpg", "c.jpg", "b.jpg"]);
        assert_eq!(c.rank(early, 0xff), Some(1));
    }

    #[test]
    fn list_entries_at_a_drive_root_keep_the_root() {
        let mut c = Collection::for_list(Sort::Native, 0);
        c.apply(lines(&["D:\\photo.jpg"]));
        c.apply(Msg::Done);
        let id = c.at_rank(0, 0xff).unwrap();
        // On Windows "D:photo.jpg" would mean the drive's current folder.
        assert!(c.path(id).starts_with("D:\\"), "{:?}", c.path(id));
    }

    #[test]
    fn navigation_history_filter_delete_and_undo() {
        let mut c = Collection::for_list(Sort::Native, 0);
        c.apply(lines(&["/a/0.jpg", "/a/1.mp4", "/a/2.jpg", "/a/3.jpg"]));
        c.apply(Msg::Done);
        let mut nav = Navigator::new(0xff);
        let n0 = nav.next(&c).unwrap();
        assert_eq!(c.name(n0), "0.jpg");
        nav.next(&c);
        let n2 = nav.next(&c).unwrap();
        assert_eq!(c.name(n2), "2.jpg");
        // Jump to the end, then Back returns to where we jumped from.
        let last = c.at_rank(3, 0xff).unwrap();
        nav.jump(last);
        assert_eq!(nav.prev(&c), Some(n2));
        assert_eq!(nav.next(&c), Some(last));
        // Wrap around.
        assert_eq!(nav.next(&c), Some(n0));
        // Images only: the video is skipped.
        nav.mask = 1 << Category::Image as u8;
        let after = nav.next(&c).unwrap();
        assert_eq!(c.name(after), "2.jpg");
        // Delete current; the next one takes its place; undo restores it.
        let next = nav.leave_deleted(&c).unwrap();
        assert!(c.remove(after));
        assert_eq!(c.name(next), "3.jpg");
        assert_eq!(c.count(0xff), 3);
        c.restore(after);
        assert_eq!(c.rank(after, 0xff), Some(2));
    }

    #[test]
    fn previous_after_a_jump_is_the_one_before_in_the_order() {
        let mut c = Collection::for_folders(&["/r".into()], Sort::Name, 1);
        let files: Vec<String> = (0..20).map(|k| format!("{k:02}.jpg")).collect();
        let names: Vec<&str> = files.iter().map(String::as_str).collect();
        c.apply(batch(0, "/r", &[0], &names, vec![]));
        c.apply(Msg::Done);
        let mut nav = Navigator::new(0xff);
        nav.jump(c.at_rank(1, 0xff).unwrap());
        nav.jump(c.at_rank(14, 0xff).unwrap());
        assert_eq!(nav.prev(&c), c.at_rank(13, 0xff));
        // Steps are still walked back.
        nav.next(&c);
        nav.next(&c);
        assert_eq!(nav.prev(&c), c.at_rank(14, 0xff));
    }

    #[test]
    fn no_wrapping_while_the_scan_may_find_more() {
        let mut c = Collection::for_folders(&["/r".into()], Sort::Name, 1);
        c.apply(batch(0, "/r", &[0], &["a.jpg", "b.jpg"], vec![sub(1, "/r/sub", &[0, 0])]));
        let mut nav = Navigator::new(0xff);
        nav.wrap = false;
        let a = nav.next(&c).unwrap();
        let b = nav.next(&c).unwrap();
        assert_eq!(nav.next(&c), None);
        assert_eq!(nav.peek_next(&c), None);
        assert_eq!(nav.current, Some(b));
        // Once the scan is done (or stalls), the end wraps to the start.
        c.apply(batch(1, "/r/sub", &[0, 0], &[], vec![]));
        c.apply(Msg::Done);
        nav.wrap = true;
        assert_eq!(nav.next(&c), Some(a));
    }

    #[test]
    fn hash_matches_path_key_spelling() {
        let expect = |dir: &str, name: &str| {
            let mut h = xxhash_rust::xxh3::Xxh3::with_seed(9);
            h.update(path_key(dir).as_bytes());
            h.update(b"/");
            h.update(path_key(name).as_bytes());
            h.digest()
        };
        let long = "x".repeat(600);
        for (d, n) in [("/a/b/", "C.jpg"), ("C:\\Fotos\\", "Äpfel.JPG"), ("/", "a.png"), (long.as_str(), "写真.jpg")] {
            assert_eq!(path_hash(9, d, n), expect(d, n), "{d} {n}");
        }
    }

    #[test]
    fn date_order_newest_first_and_ties_by_name() {
        let mut c = Collection::for_folders(&["/r".into()], Sort::Date, 0);
        c.apply(Msg::Dir(DirBatch {
            id: 0,
            path: "/r".into(),
            seqpath: Box::new([0]),
            first_seq: 0,
            files: [("old.jpg", 10), ("new.jpg", 30), ("mid2.jpg", 20), ("mid1.jpg", 20)]
                .iter()
                .map(|&(n, t)| FileEntry { name: n.into(), format: Format::Jpeg, mtime: t })
                .collect(),
            subdirs: vec![],
            last: true,
        }));
        assert_eq!(names(&c), ["new.jpg", "mid1.jpg", "mid2.jpg", "old.jpg"]);
    }

    #[test]
    fn date_ties_across_folders_do_not_depend_on_delivery() {
        let build = |first_b: bool| {
            let mut c = Collection::for_folders(&["/r".into()], Sort::Date, 0);
            c.apply(batch(0, "/r", &[0], &[], vec![sub(1, "/r/b", &[0, 0]), sub(2, "/r/a10", &[0, 1]), sub(3, "/r/a9", &[0, 2])]));
            let mut dirs = vec![batch(1, "/r/b", &[0, 0], &["y.jpg", "x.jpg"], vec![]), batch(2, "/r/a10", &[0, 1], &["z.jpg"], vec![])];
            dirs.push(batch(3, "/r/a9", &[0, 2], &["w.jpg"], vec![]));
            if !first_b {
                dirs.reverse();
            }
            dirs.into_iter().for_each(|m| c.apply(m));
            (0..c.count(0xff)).map(|k| c.path(c.at_rank(k, 0xff).unwrap())).collect::<Vec<_>>()
        };
        // Every time is 0: folders in byte order, names naturally within.
        let order = ["/r/a10/z.jpg", "/r/a9/w.jpg", "/r/b/x.jpg", "/r/b/y.jpg"].map(PathBuf::from);
        assert_eq!(build(true), order);
        assert_eq!(build(false), order);
    }

    #[test]
    fn an_unreadable_folder_does_not_hold_back_its_siblings() {
        let mut c = Collection::for_folders(&["/r".into()], Sort::Name, 1);
        c.apply(batch(0, "/r", &[0], &[], vec![sub(1, "/r/a", &[0, 0]), sub(2, "/r/b", &[0, 1])]));
        c.apply(batch(2, "/r/b", &[0, 1], &["1.jpg"], vec![]));
        assert_eq!(c.start_item(0xff), None, "/r/a is still to come");
        // What the scanner sends for a folder it cannot read.
        c.apply(Msg::Unreadable("/r/a".into()));
        c.apply(batch(1, "/r/a", &[0, 0], &[], vec![]));
        assert!(!c.done);
        assert_eq!(c.start_item(0xff).map(|id| c.name(id)), Some("1.jpg"));
        assert_eq!(c.stats.notes(), ["1 folder unreadable"]);
    }

    #[test]
    fn a_path_listed_twice_is_not_shown_twice_in_a_row() {
        let paths = ["/p/a.jpg", "/p/b.jpg", "/p/c.jpg", "/p/d.jpg", "/p/b.jpg", "/p/e.jpg", "/p/f.jpg", "/p/g.jpg"];
        let adjacent = (1..=20)
            .filter(|&seed| {
                let mut c = Collection::for_list(Sort::Random, seed);
                c.apply(lines(&paths));
                let order = names(&c);
                assert_eq!(order.len(), 8);
                order.windows(2).any(|w| w[0] == "b.jpg" && w[1] == "b.jpg")
            })
            .count();
        // Every time when both had the same key; now about one seed in four.
        assert!(adjacent < 10, "{adjacent} of 20");
    }

    #[test]
    fn a_slide_that_turns_out_not_to_be_in_the_filter_is_stepped_past() {
        let mut c = Collection::for_list(Sort::Native, 0);
        c.apply(lines(&["/p/a.gif", "/p/b.webp", "/p/c.gif", "/p/d.jpg"]));
        c.apply(Msg::Done);
        let anim = 1 << Category::Animation as u8;
        let [a, b, gif] = [0, 1, 2].map(|k| c.at_rank(k, 0xff).unwrap());
        let mut nav = Navigator::new(anim);
        // Stepped back onto a still WebP: on back, past it, and passed by
        // forward again.
        nav.jump(gif);
        assert_eq!(nav.prev(&c), Some(b));
        c.set_category(b, Category::Image);
        assert_eq!(nav.onward(&c), Some(a));
        assert_eq!(nav.next(&c), Some(gif));
        // After a jump, forward; with nothing that way while the scan may
        // find more, back.
        nav.wrap = false;
        nav.jump(gif);
        c.set_category(gif, Category::Image);
        assert_eq!(nav.onward(&c), Some(a));
        // Nothing left in the filter: it stays.
        c.set_category(a, Category::Image);
        assert_eq!((nav.onward(&c), nav.current), (None, Some(a)));
    }

    #[test]
    fn a_resumed_slide_the_scan_has_not_reached_has_no_neighbours_yet() {
        let mut c = Collection::for_list(Sort::Native, 0);
        let resumed = c.preregister(Path::new("/p/z900.jpg"), 0).unwrap();
        let mut nav = Navigator::new(0xff);
        nav.jump(resumed);
        nav.hint = Some(900);
        let names: Vec<String> = (0..100).map(|k| format!("/p/a{k:03}.jpg")).collect();
        c.apply(lines(&names.iter().map(String::as_str).collect::<Vec<_>>()));
        // Neither way: the last found so far is 800 slides before it.
        assert_eq!((nav.prev(&c), nav.next(&c), nav.current), (None, None, Some(resumed)));
        c.apply(Msg::Done);
        // The scan ended without it: from where it would be, the last.
        assert_eq!(nav.prev(&c), c.at_rank(99, 0xff));
    }

    #[test]
    fn refiled_categories_move_between_filters() {
        let mut c = Collection::for_list(Sort::Name, 0);
        c.apply(lines(&["/p/a.webp", "/p/b.png", "/p/c.jpg"]));
        let (img, anim) = (1 << Category::Image as u8, 1 << Category::Animation as u8);
        assert_eq!((c.count(img), c.count(anim)), (2, 1));
        let (webp, png) = (c.at_rank(0, 0xff).unwrap(), c.at_rank(1, 0xff).unwrap());
        assert!(c.set_category(webp, Category::Image));
        assert!(c.set_category(png, Category::Animation));
        assert!(!c.set_category(png, Category::Animation));
        assert_eq!((c.count(img), c.count(anim)), (2, 1));
        assert_eq!(c.at_rank(0, anim), Some(png));
        assert_eq!((c.rank(webp, img), c.category(webp)), (Some(0), Category::Image));
    }

    #[test]
    fn headers_settle_which_files_animate() {
        let dir = tempfile::tempdir().unwrap();
        let still = dir.path().join("still.webp");
        image::RgbaImage::new(2, 2).save(&still).unwrap();
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let files = [still, fixtures.join("anim2.png"), fixtures.join("anim3.webp")];
        let paths = files.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>();
        let anim = 1 << Category::Animation as u8;
        let animated = |c: &Collection| (0..c.count(anim)).map(|k| c.name(c.at_rank(k, anim).unwrap()).to_owned()).collect::<Vec<_>>();
        let mut c = Collection::for_list(Sort::Native, 0);
        c.apply(lines(&paths.iter().map(|p| &**p).collect::<Vec<_>>()));
        // By extension: both WebPs.
        assert_eq!(animated(&c), ["still.webp", "anim3.webp"]);
        let wake: Wake = Arc::new(|| {});
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while animated(&c) != ["anim2.png", "anim3.webp"] && std::time::Instant::now() < until {
            c.check_categories(anim, &wake);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(animated(&c), ["anim2.png", "anim3.webp"]);
        // The web view's way: all at once.
        let mut c = Collection::for_list(Sort::Native, 0);
        c.apply(lines(&paths.iter().map(|p| &**p).collect::<Vec<_>>()));
        c.check_categories_now(anim);
        assert_eq!(animated(&c), ["anim2.png", "anim3.webp"]);
        // Videos only, or images and animations alike: which is which does
        // not change what shows, so nothing is read.
        for mask in [1 << Category::Video as u8, ALL_CATEGORIES & !(1 << Category::Video as u8), ALL_CATEGORIES] {
            let mut c = Collection::for_list(Sort::Native, 0);
            c.apply(lines(&paths.iter().map(|p| &**p).collect::<Vec<_>>()));
            c.check_categories_now(mask);
            assert!(!c.check_categories(mask, &wake));
            assert_eq!(animated(&c), ["still.webp", "anim3.webp"], "{mask}");
        }
    }

    #[test]
    fn says_what_was_left_out() {
        let mut st = Stats::default();
        assert_eq!(st.why_empty(), None);
        let subfolders = "Subfolders are left out: see Folders in the menu";
        let online = "1 file is online only. To show them, tick \u{201c}Include online-only files\u{201d} on the start screen.";
        let unreadable = "2 folders unreadable, 1,204 files unreadable";
        st.folders_left_out = 3;
        assert_eq!(st.why_empty().as_deref(), Some(subfolders));
        // Every reason shows, one a line: unreadable or online-only files
        // at the top never hide that the pictures may be in subfolders.
        st.unreadable_dirs = 2;
        st.skipped = 1204;
        assert_eq!(st.notes(), ["2 folders unreadable", "1,204 files unreadable"]);
        assert_eq!(st.why_empty().unwrap(), [subfolders, unreadable].join("\n"));
        st.online_only = 1;
        assert_eq!(st.notes(), ["2 folders unreadable", "1 not downloaded", "1,204 files unreadable"]);
        assert_eq!(st.why_empty().unwrap(), [subfolders, online, unreadable].join("\n"));
        st.folders_left_out = 0;
        assert_eq!(st.why_empty().unwrap(), [online, unreadable].join("\n"));
        (st.unreadable_dirs, st.skipped) = (0, 0);
        assert_eq!(st.why_empty().as_deref(), Some(online));
        // A failure says it all.
        st.failure = Some("Cannot read /r".into());
        assert_eq!(st.why_empty().as_deref(), Some("Cannot read /r"));
        let list = Stats { non_media_lines: 2, ..Stats::default() };
        assert_eq!(list.why_empty().as_deref(), Some("2 lines of the list: no pictures or videos"));
    }
}
