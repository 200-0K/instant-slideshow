//! Decode scheduler: a small worker pool fed by the viewer.
//!
//! The viewer says what it wants, most urgent first (the current slide,
//! then prefetch), and every call *replaces* the queue: when the user flicks
//! through a thousand files, only the latest wishes are decoded.  Decodes
//! already running are left to finish (decoders cannot be interrupted) and
//! their results are simply offered back.
//!
//! Embedded JPEG thumbnails have a lane of their own, so the blurry preview
//! of a new slide never waits behind a 200 ms decode.

use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use super::anim;
use super::format::Format;
use super::still::{self, Pixels, Still};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Want {
    /// The embedded EXIF thumbnail (JPEG only), for an instant preview.
    Thumb,
    /// Fit within this many pixels (never upscaled).
    Fit(u32, u32),
    /// Every pixel, for zooming in.
    Full,
}

#[derive(Clone, Debug)]
pub struct Job {
    pub id: u32,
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
    pub want: Want,
    pub output: Output,
    pub elapsed: Duration,
}

pub use super::anim::Wake;

#[derive(Default)]
struct Queues {
    stills: VecDeque<Job>,
    thumbs: VecDeque<Job>,
    running: HashSet<(u32, Want)>,
    quit: bool,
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
    /// Jobs already being decoded are not queued twice.
    pub fn request(&self, jobs: impl IntoIterator<Item = Job>) {
        let mut q = self.shared.q.lock().unwrap();
        q.stills.clear();
        q.thumbs.clear();
        for job in jobs {
            if q.running.contains(&(job.id, job.want)) {
                continue;
            }
            if job.want == Want::Thumb {
                q.thumbs.push_back(job);
            } else {
                q.stills.push_back(job);
            }
        }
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
        self.shared.q.lock().unwrap().quit = true;
        self.shared.work.notify_all();
    }
}

fn worker(shared: &Shared, tx: &Sender<Done>, wake: &(dyn Fn() + Send + Sync), thumbs: bool) {
    loop {
        let job = {
            let mut q = shared.q.lock().unwrap();
            loop {
                if q.quit {
                    return;
                }
                let next = if thumbs { q.thumbs.pop_front() } else { q.stills.pop_front() };
                if let Some(job) = next {
                    q.running.insert((job.id, job.want));
                    break job;
                }
                q = shared.work.wait(q).unwrap();
            }
        };
        let t = Instant::now();
        let output = run(&job, shared);
        shared.q.lock().unwrap().running.remove(&(job.id, job.want));
        if tx.send(Done { id: job.id, want: job.want, output, elapsed: t.elapsed() }).is_err() {
            return;
        }
        wake();
    }
}

fn run(job: &Job, shared: &Shared) -> Output {
    let bound = match job.want {
        Want::Thumb => return still::jpeg_thumbnail(&job.path).map_or(Output::NoThumb, Output::Thumb),
        Want::Fit(w, h) => Some((w.max(1), h.max(1))),
        Want::Full => None,
    };
    if anim::is_animated(&job.path, job.format) {
        // Animations are always fitted: a zoomed animation is scaled by the GPU.
        let fit = bound.unwrap_or((u32::MAX, u32::MAX));
        return Output::Anim(anim::start(&job.path, job.format, fit, shared.anim_budget, Some(shared.wake.clone())));
    }
    // A decoder bug must cost one slide, not the app.  (Allocations past
    // the decode budget are refused up front: running out of memory aborts.)
    match std::panic::catch_unwind(|| still::decode(&job.path, job.format, bound)) {
        Ok(Ok(mut s)) => {
            s.pixels.premultiply();
            Output::Still(s)
        }
        Ok(Err(e)) => Output::Failed(e.to_string()),
        Err(_) => Output::Failed("the decoder crashed on this file".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::exif::tests::fake_jpeg;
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
        l.request([Job { id: 7, path: p, format: Format::Png, want: Want::Fit(100, 100) }]);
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
            Job { id: 1, path: p, format: Format::Jpeg, want: Want::Thumb },
            Job { id: 2, path: bare, format: Format::Png, want: Want::Thumb },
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
        let many = (0..50).map(|i| Job { id: i, path: big.clone(), format: Format::Png, want: Want::Full });
        l.request(many);
        l.request([Job { id: 99, path: bad.clone(), format: Format::Png, want: Want::Full }]);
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
    fn animated_files_become_streams() {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/anim3.webp");
        let (l, _) = loader();
        l.request([Job { id: 3, path: p, format: Format::Webp, want: Want::Fit(64, 64) }]);
        let d = l.wait(Duration::from_secs(10)).unwrap();
        let Output::Anim(s) = d.output else { panic!("expected an animation") };
        assert!(matches!(s.rx.recv_timeout(Duration::from_secs(5)), Ok(anim::Msg::Frame(_))));
    }
}
