//! Decode scheduler: a small worker pool fed by the viewer.
//!
//! The viewer says what it wants, most urgent first (the current slide,
//! then prefetch), and every call *replaces* the queue: when the user flicks
//! through a thousand files, only the latest wishes are decoded.  Decodes
//! already running are left to finish (decoders cannot be interrupted) and
//! their results are simply offered back.
//!
//! A decode too big to run beside another (see `turn`) waits for its turn
//! in the queue, not on a worker, so other files decode meanwhile, and the
//! turn goes to the most urgent one still wanted.  A JPEG XL file says in
//! its header whether it is that big, so a worker reads that first; one
//! whose turn has not come gives up before allocating anything.
//!
//! Embedded JPEG thumbnails have a lane of their own, so the blurry preview
//! of a new slide never waits behind a 200 ms decode.

use std::collections::{HashSet, VecDeque};
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use super::anim;
use super::format::Format;
use super::still::{self, Go, Pixels, Still};
use super::turn::{Asking, BigTurn, RETRY};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Want {
    /// The embedded EXIF thumbnail (JPEG only), for an instant preview.
    Thumb,
    /// Fit within this many pixels (only vector art is upscaled).  Zooming
    /// asks for more, but never more than a texture can hold.
    Fit(u32, u32),
}

#[derive(Clone, Debug)]
pub struct Job {
    pub id: u32,
    /// Which page of a document (from 0).
    pub page: u32,
    pub path: PathBuf,
    pub format: Format,
    pub want: Want,
}

pub enum Output {
    Still(Still),
    Thumb(Pixels),
    /// No embedded thumbnail: the caller waits for the real decode.
    NoThumb,
    Anim(anim::Stream),
    Failed(String),
}

pub struct Done {
    pub id: u32,
    pub page: u32,
    pub want: Want,
    pub output: Output,
    pub elapsed: Duration,
}

pub use super::anim::Wake;

/// A decode: which file, which page of it, and at which size.
type Key = ((u32, u32), Want);

fn key(job: &Job) -> Key {
    ((job.id, job.page), job.want)
}

#[derive(Default)]
struct Queues {
    stills: VecDeque<Job>,
    thumbs: VecDeque<Job>,
    running: HashSet<Key>,
    /// The still decodes of the latest request not yet done, most urgent
    /// first: queued, running, or waiting for another decode of their file.
    wanted: Vec<Job>,
    /// Running JPEG XL decodes that have not yet read whether they need the
    /// big-decode turn.
    sizing: HashSet<Key>,
    /// Wanted decodes known to need the big-decode turn.
    big: HashSet<Key>,
    /// The decode here that holds the big-decode turn.
    holder: Option<Key>,
    /// Asking for the big-decode turn, which keeps this process's place in
    /// line between tries: kept only while a worker waits to try again.
    asking: Option<Asking>,
    /// Workers waiting to ask for the big-decode turn again.
    polling: usize,
    quit: bool,
}

impl Queues {
    /// How urgent the still decode `k` is: its place in the latest request,
    /// `None` once it is no longer wanted.
    fn rank(&self, k: Key) -> Option<usize> {
        self.wanted.iter().position(|j| key(j) == k)
    }

    /// Whether the big decode `k` is the one to take the big-decode turn:
    /// it is still wanted, and every JPEG XL decode wanted before it is
    /// already decoding.  One queued, reading its header or waiting for
    /// another decode of its file may need the turn first.
    fn first_in_line(&self, k: Key) -> bool {
        let decoding = |j: &Job| self.running.contains(&key(j)) && !self.sizing.contains(&key(j));
        self.rank(k).is_some_and(|rank| self.wanted[..rank].iter().all(|j| j.format != Format::Jxl || decoding(j)))
    }

    /// Start the most urgent queued still decode that can start now.  One
    /// known to need the big-decode turn starts only with the turn, which
    /// it is handed.  `retry` is set when one waits only for a turn held
    /// outside this loader.
    fn next_still(&mut self, retry: &mut bool) -> Option<(Job, Option<BigTurn>)> {
        for at in 0..self.stills.len() {
            let k = key(&self.stills[at]);
            let mut turn = None;
            if self.big.contains(&k) {
                if self.holder.is_some() || !self.first_in_line(k) {
                    continue;
                }
                turn = self.asking.get_or_insert_with(BigTurn::ask).try_take();
                if turn.is_none() {
                    *retry = true;
                    continue;
                }
                self.holder = Some(k);
            }
            let job = self.stills.remove(at)?;
            self.running.insert(k);
            // Until it has read its header, a JPEG XL decode may need the turn.
            if job.format == Format::Jxl && turn.is_none() {
                self.sizing.insert(k);
            }
            return Some((job, turn));
        }
        None
    }

    /// `job` is done (`done`), or gave up waiting for the big-decode turn.
    fn finished(&mut self, job: &Job, done: bool) {
        let k = key(job);
        self.running.remove(&k);
        if job.want == Want::Thumb {
            return;
        }
        self.sizing.remove(&k);
        if self.holder == Some(k) {
            self.holder = None;
        }
        if done {
            self.wanted.retain(|j| key(j) != k);
        } else if self.rank(k).is_some() {
            self.big.insert(k);
        }
        // What the latest request wants of this file waited for it.
        for rank in 0..self.wanted.len() {
            let job = &self.wanted[rank];
            if key(job).0 == k.0 && !self.stills.iter().any(|s| key(s) == key(job)) {
                let at = self.stills.iter().take_while(|s| self.rank(key(s)).is_some_and(|r| r < rank)).count();
                self.stills.insert(at, job.clone());
            }
        }
    }
}

struct Shared {
    q: Mutex<Queues>,
    work: Condvar,
    anim_budget: usize,
    wake: Wake,
}

pub struct Loader {
    shared: Arc<Shared>,
    rx: Receiver<Done>,
}

impl Loader {
    /// `workers` threads decode stills; one more serves thumbnails.  `wake`
    /// is called after each result so an idle event loop notices it.
    pub fn new(workers: usize, anim_budget: usize, wake: Wake) -> Loader {
        let shared = Arc::new(Shared { q: Mutex::default(), work: Condvar::new(), anim_budget, wake: wake.clone() });
        let (tx, rx) = channel();
        for i in 0..=workers.max(1) {
            let (shared, tx, wake) = (shared.clone(), tx.clone(), wake.clone());
            let thumbs = i == 0;
            let name = if thumbs { "thumbs".to_string() } else { format!("decode-{i}") };
            thread::Builder::new().name(name).spawn(move || worker(&shared, &tx, &*wake, thumbs)).expect("spawning a decoder thread");
        }
        Loader { shared, rx }
    }

    /// A sensible pool size: enough to prefetch while the current slide
    /// decodes, without crowding the rest of the machine.
    pub fn default_workers() -> usize {
        thread::available_parallelism().map_or(2, |n| (n.get() / 2).clamp(1, 3))
    }

    /// Replace everything still queued with `jobs`, most urgent first.
    /// A page already being decoded in a lane is not queued there again,
    /// at any size: a decode cannot be stopped, and two of one page (a zoom
    /// step after another) would only add up in memory.  Such a wish is
    /// queued once the running decode is done.
    pub fn request(&self, jobs: impl IntoIterator<Item = Job>) {
        let mut q = self.shared.q.lock().unwrap();
        q.stills.clear();
        q.thumbs.clear();
        q.wanted.clear();
        for job in jobs {
            let thumb = job.want == Want::Thumb;
            if !thumb {
                q.wanted.push(job.clone());
            }
            if q.running.iter().any(|&(of, want)| of == key(&job).0 && (want == Want::Thumb) == thumb) {
                continue;
            }
            if thumb {
                q.thumbs.push_back(job);
            } else {
                q.stills.push_back(job);
            }
        }
        let Queues { wanted, big, .. } = &mut *q;
        big.retain(|&k| wanted.iter().any(|j| key(j) == k));
        drop(q);
        self.shared.work.notify_all();
    }

    /// Results finished since the last call.
    pub fn poll(&self) -> impl Iterator<Item = Done> + '_ {
        self.rx.try_iter()
    }

    /// Wait for one result (tests and benchmarks).
    pub fn wait(&self, timeout: Duration) -> Option<Done> {
        self.rx.recv_timeout(timeout).ok()
    }
}

/// Workers are told to stop, not waited for: one may be in the middle of a
/// slow (or stuck) decode, and leaving a slideshow must never wait on it.
/// It exits when that decode returns.
impl Drop for Loader {
    fn drop(&mut self) {
        let mut q = self.shared.q.lock().unwrap();
        q.quit = true;
        q.asking = None;
        drop(q);
        self.shared.work.notify_all();
    }
}

impl Shared {
    /// The JPEG XL decode `job` has read whether it needs the big-decode
    /// turn (`big`): may it go on?  `turn` is the turn it was started with,
    /// if any.  A big one goes on only while it is first in line for the
    /// turn, and gives the turn up otherwise.
    fn go(&self, job: &Job, big: bool, turn: &mut Option<BigTurn>) -> Go {
        let k = key(job);
        let mut q = self.q.lock().unwrap();
        // Less urgent decodes may have waited for it to know.
        q.sizing.remove(&k);
        self.work.notify_all();
        if big && q.first_in_line(k) {
            if turn.is_none() && q.holder.is_none() {
                *turn = q.asking.get_or_insert_with(BigTurn::ask).try_take();
                q.holder = turn.as_ref().map(|_| k);
            }
            if turn.is_some() {
                return Go::Now(turn.take());
            }
        } else if turn.take().is_some() {
            q.holder = None;
        }
        if big { Go::NotNow } else { Go::Now(None) }
    }
}

fn worker(shared: &Shared, tx: &Sender<Done>, wake: &(dyn Fn() + Send + Sync), thumbs: bool) {
    loop {
        let (job, turn) = {
            let mut q = shared.q.lock().unwrap();
            loop {
                if q.quit {
                    return;
                }
                let mut retry = false;
                let next = if thumbs {
                    q.thumbs.pop_front().map(|job| {
                        q.running.insert(key(&job));
                        (job, None)
                    })
                } else {
                    q.next_still(&mut retry)
                };
                // A place in line that no worker will try from would hold up
                // the other processes.
                if !thumbs && q.polling == 0 && (next.is_some() || !retry) {
                    q.asking = None;
                }
                if let Some(next) = next {
                    break next;
                }
                // A turn held elsewhere frees without a word.
                q = if retry {
                    q.polling += 1;
                    let mut q = shared.work.wait_timeout(q, RETRY).unwrap().0;
                    q.polling -= 1;
                    q
                } else {
                    shared.work.wait(q).unwrap()
                };
            }
        };
        let t = Instant::now();
        let output = run(&job, turn, shared);
        let sent = {
            let mut q = shared.q.lock().unwrap();
            q.finished(&job, output.is_some());
            // Sent under the lock, so that a decode started after this one
            // ended cannot send its result first.
            output.map(|output| tx.send(Done { id: job.id, page: job.page, want: job.want, output, elapsed: t.elapsed() }).is_ok())
        };
        shared.work.notify_all();
        match sent {
            Some(true) => wake(),
            // The loader is gone.
            Some(false) => return,
            // It gave up waiting for the big-decode turn.
            None => {}
        }
    }
}

/// Decode `job`, handed the big-decode `turn` if it is known to need it;
/// `None` when it gave up waiting for that turn.
fn run(job: &Job, mut turn: Option<BigTurn>, shared: &Shared) -> Option<Output> {
    let bound = match job.want {
        Want::Thumb => {
            let thumb = if job.format == Format::Heic { still::heic_thumbnail(&job.path) } else { still::jpeg_thumbnail(&job.path) };
            return Some(thumb.map_or(Output::NoThumb, Output::Thumb));
        }
        Want::Fit(w, h) => (w.max(1), h.max(1)),
    };
    if let Some(format) = anim::animated(&job.path, job.format) {
        return Some(Output::Anim(anim::start(&job.path, format, bound, shared.anim_budget, Some(shared.wake.clone()))));
    }
    let go = &mut |big| shared.go(job, big, &mut turn);
    // A decoder bug must cost one slide, not the app.  (Allocations past
    // the decode budget are refused up front: running out of memory aborts.)
    // The turn is only ever taken whole, and the queue is locked only
    // briefly, in `go`: a panic leaves both sound.
    match std::panic::catch_unwind(AssertUnwindSafe(|| still::decode_when(&job.path, job.format, job.page, Some(bound), go))) {
        Ok(Ok(Some(mut s))) => {
            s.pixels.premultiply();
            Some(Output::Still(s))
        }
        Ok(Ok(None)) => None,
        Ok(Err(e)) => Some(Output::Failed(e.to_string())),
        Err(_) => Some(Output::Failed("the decoder crashed on this file".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::exif::tests::fake_jpeg;
    use crate::media::still::tests::big_header;
    use crate::media::turn::Serial;
    use crate::media::turn::tests::lock_file;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn loader() -> (Loader, Arc<AtomicUsize>) {
        let wakes = Arc::new(AtomicUsize::new(0));
        let w = wakes.clone();
        (
            Loader::new(
                2,
                1 << 20,
                Arc::new(move || {
                    w.fetch_add(1, Ordering::SeqCst);
                }),
            ),
            wakes,
        )
    }

    fn png(path: &std::path::Path, w: u32, h: u32) {
        image::RgbImage::from_pixel(w, h, image::Rgb([9, 9, 9])).save(path).unwrap();
    }

    #[test]
    fn decodes_fitted_stills_and_wakes() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.png");
        png(&p, 400, 200);
        let (l, wakes) = loader();
        l.request([Job { id: 7, page: 0, path: p, format: Format::Png, want: Want::Fit(100, 100) }]);
        let d = l.wait(Duration::from_secs(10)).expect("a result");
        assert_eq!((d.id, d.want), (7, Want::Fit(100, 100)));
        let Output::Still(s) = d.output else { panic!("expected a still") };
        assert_eq!((s.pixels.width, s.pixels.height, s.full_size), (100, 50, (400, 200)));
        // The wake follows the result.
        let until = Instant::now() + Duration::from_secs(5);
        while wakes.load(Ordering::SeqCst) == 0 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(wakes.load(Ordering::SeqCst) >= 1);
    }

    #[test]
    fn thumbs_have_their_own_lane() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("t.jpg");
        let mut thumb = Vec::new();
        image::RgbImage::from_pixel(16, 12, image::Rgb([200, 9, 9]))
            .write_to(&mut std::io::Cursor::new(&mut thumb), image::ImageFormat::Jpeg)
            .unwrap();
        std::fs::write(&p, fake_jpeg(1, &thumb)).unwrap();
        let bare = dir.path().join("b.png");
        png(&bare, 4, 4);
        let (l, _) = loader();
        l.request([
            Job { id: 1, page: 0, path: p, format: Format::Jpeg, want: Want::Thumb },
            Job { id: 2, page: 0, path: bare, format: Format::Png, want: Want::Thumb },
        ]);
        let mut got = [l.wait(Duration::from_secs(10)).unwrap(), l.wait(Duration::from_secs(10)).unwrap()];
        got.sort_by_key(|d| d.id);
        assert!(matches!(got[0].output, Output::Thumb(_)));
        assert!(matches!(got[1].output, Output::NoThumb));
    }

    #[test]
    fn requests_replace_the_queue_and_failures_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        let bad = dir.path().join("bad.png");
        std::fs::write(&bad, b"not a png").unwrap();
        // Slow enough to decode that the queue is still full when replaced.
        let big = dir.path().join("big.png");
        png(&big, 3000, 3000);
        let (l, _) = loader();
        let want = Want::Fit(4000, 4000);
        let many = (0..50).map(|i| Job { id: i, page: 0, path: big.clone(), format: Format::Png, want });
        l.request(many);
        l.request([Job { id: 99, page: 0, path: bad.clone(), format: Format::Png, want }]);
        let mut ids = Vec::new();
        while let Some(d) = l.wait(Duration::from_secs(5)) {
            if d.id == 99 {
                assert!(matches!(d.output, Output::Failed(_)));
            }
            ids.push(d.id);
            if ids.contains(&99) && l.wait(Duration::from_millis(300)).is_none() {
                break;
            }
        }
        assert!(ids.contains(&99));
        // At most the jobs already started (one per worker) ran besides it.
        assert!(ids.len() <= 3, "replaced jobs were run: {ids:?}");
    }

    #[test]
    fn a_file_is_decoded_at_one_size_at_a_time() {
        let (l, _) = loader();
        let job = |id, want| Job { id, page: 0, path: PathBuf::from("/nonexistent/x.png"), format: Format::Png, want };
        let running = ((1, 0), Want::Fit(100, 100));
        l.shared.q.lock().unwrap().running.insert(running);
        // A zoom step while file 1 decodes: not a second decode of it.  Its
        // thumbnail has a lane of its own.
        l.request([job(1, Want::Fit(2000, 2000)), job(2, Want::Fit(100, 100)), job(1, Want::Thumb)]);
        let mut got = [l.wait(Duration::from_secs(10)).unwrap(), l.wait(Duration::from_secs(10)).unwrap()];
        got.sort_by_key(|d| d.id);
        assert_eq!([(got[0].id, got[0].want), (got[1].id, got[1].want)], [(1, Want::Thumb), (2, Want::Fit(100, 100))]);
        assert!(l.wait(Duration::from_millis(300)).is_none());
        // Once it is done, the next size is decoded.
        l.shared.q.lock().unwrap().running.remove(&running);
        l.request([job(1, Want::Fit(2000, 2000))]);
        assert_eq!(l.wait(Duration::from_secs(10)).map(|d| d.want), Some(Want::Fit(2000, 2000)));
    }

    /// Wait until `l` knows that decode `k` needs the big-decode turn.
    fn known_big(l: &Loader, k: Key) {
        let until = Instant::now() + Duration::from_secs(5);
        while !l.shared.q.lock().unwrap().big.contains(&k) {
            assert!(Instant::now() < until, "{k:?} is not known to need the turn");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn big_decodes_wait_in_the_queue_not_on_a_worker() {
        let _serial = Serial::new();
        let dir = tempfile::tempdir().unwrap();
        let big = big_header(dir.path(), "big.jxl");
        let small = dir.path().join("small.png");
        png(&small, 40, 20);
        let fit = Want::Fit(100, 100);
        let job = |id, path: &PathBuf, format| Job { id, page: 0, path: path.clone(), format, want: fit };
        let (l, _) = loader();
        // The turn is held elsewhere, as by the web view in another process.
        let held = BigTurn::take();
        // Two prefetches that need it hold no worker: the small picture
        // behind them decodes at once.
        l.request([job(1, &big, Format::Jxl), job(2, &big, Format::Jxl), job(9, &small, Format::Png)]);
        assert_eq!(l.wait(Duration::from_secs(5)).map(|d| d.id), Some(9));
        known_big(&l, ((1, 0), fit));
        known_big(&l, ((2, 0), fit));
        // The slide on screen, asked for later, goes first once the turn
        // frees; prefetch 2, no longer wanted, never runs.
        l.request([job(0, &big, Format::Jxl), job(1, &big, Format::Jxl)]);
        known_big(&l, ((0, 0), fit));
        drop(held);
        let order: Vec<u32> = std::iter::from_fn(|| l.wait(Duration::from_secs(1)).map(|d| d.id)).collect();
        assert_eq!(order, [0, 1]);
    }

    #[test]
    fn a_window_that_no_longer_wants_a_big_decode_leaves_the_line() {
        let _serial = Serial::new();
        let dir = tempfile::tempdir().unwrap();
        let big = big_header(dir.path(), "big.jxl");
        let small = dir.path().join("small.png");
        png(&small, 40, 20);
        let fit = Want::Fit(100, 100);
        let (l, _) = loader();
        // Another process holds the turn: the window waits first in line.
        let holder = lock_file(0);
        holder.lock().unwrap();
        l.request([Job { id: 1, page: 0, path: big, format: Format::Jxl, want: fit }]);
        known_big(&l, ((1, 0), fit));
        let first = lock_file(1);
        let until = Instant::now() + Duration::from_secs(5);
        while first.try_lock().is_ok() {
            first.unlock().unwrap();
            assert!(Instant::now() < until, "the window is not in line");
            std::thread::sleep(Duration::from_millis(5));
        }
        // The user moves on to a small picture: the place goes to the
        // processes behind.
        l.request([Job { id: 9, page: 0, path: small, format: Format::Png, want: fit }]);
        assert_eq!(l.wait(Duration::from_secs(5)).map(|d| d.id), Some(9));
        while first.try_lock().is_err() {
            assert!(Instant::now() < until, "the window keeps its place");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn the_big_decode_turn_goes_by_urgency_and_never_to_a_stale_decode() {
        let _serial = Serial::new();
        // No workers: the queue is driven by hand.
        let shared = Shared { q: Mutex::default(), work: Condvar::new(), anim_budget: 0, wake: Arc::new(|| {}) };
        let l = Loader { shared: Arc::new(shared), rx: channel().1 };
        let sh = &l.shared;
        let start = || sh.q.lock().unwrap().next_still(&mut false);
        let job = |id| Job { id, page: 0, path: PathBuf::from("x.jxl"), format: Format::Jxl, want: Want::Fit(100, 100) };
        l.request([job(0), job(1)]);
        let ((shown, _), (next, _)) = (start().unwrap(), start().unwrap());
        // The prefetch has read its header first: though the turn is free,
        // it waits for the slide on screen, which may need it too.
        assert!(matches!(sh.go(&next, true, &mut None), Go::NotNow));
        sh.q.lock().unwrap().finished(&next, false);
        let Go::Now(Some(turn)) = sh.go(&shown, true, &mut None) else { panic!("the slide on screen takes the turn") };
        assert!(start().is_none(), "the prefetch waits in the queue");
        drop(turn);
        sh.q.lock().unwrap().finished(&shown, true);
        let (next, mut turn) = start().expect("then the prefetch starts");
        assert!(next.id == 1 && turn.is_some(), "with the turn");
        // The user moves on before it has read its header: it gives the
        // turn up and is not queued again.
        l.request([job(2)]);
        assert!(matches!(sh.go(&next, true, &mut turn), Go::NotNow));
        sh.q.lock().unwrap().finished(&next, false);
        assert!(turn.is_none());
        assert!(BigTurn::ask().try_take().is_some(), "the turn is free");
        let q = sh.q.lock().unwrap();
        assert!(q.holder.is_none() && q.stills.iter().map(|j| j.id).eq([2]));
    }

    #[test]
    fn animated_files_become_streams() {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/anim3.webp");
        let (l, _) = loader();
        l.request([Job { id: 3, page: 0, path: p, format: Format::Webp, want: Want::Fit(64, 64) }]);
        let d = l.wait(Duration::from_secs(10)).unwrap();
        let Output::Anim(s) = d.output else { panic!("expected an animation") };
        assert!(matches!(s.rx.recv_timeout(Duration::from_secs(5)), Ok(anim::Msg::Frame(_))));
    }
}
