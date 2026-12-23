//! Decoded slides held by the viewer: a byte-budgeted cache of stills and
//! the players of animated ones.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use crate::media::anim;
use crate::media::still::Pixels;

use super::gfx::Gfx;
use super::texture::{Graveyard, Texture};

/// Something to show: a file, by its item number, and which of its pages
/// (from 0).  Only documents have more than the first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Slide {
    pub id: u32,
    pub page: u32,
}

impl From<u32> for Slide {
    fn from(id: u32) -> Slide {
        Slide { id, page: 0 }
    }
}

/// Pixels on their way to the GPU.  Results can arrive before the window
/// exists; they wait in memory until there is a GL context to upload to.
pub enum Img {
    Cpu(Pixels),
    Gpu(Texture),
}

impl Img {
    pub fn size(&self) -> (u32, u32) {
        match self {
            Img::Cpu(p) => (p.width, p.height),
            Img::Gpu(t) => t.size,
        }
    }

    pub fn bytes(&self) -> usize {
        match self {
            Img::Cpu(p) => p.bytes(),
            Img::Gpu(t) => t.bytes,
        }
    }

    pub fn upload(&mut self, gfx: &mut Gfx, mipmaps: bool) {
        if let Img::Cpu(p) = self {
            *self = Img::Gpu(Texture::upload(gfx, p, mipmaps));
        }
    }

    pub fn texture(&self) -> Option<&Texture> {
        match self {
            Img::Gpu(t) => Some(t),
            Img::Cpu(_) => None,
        }
    }

    pub fn bury(self, g: &mut Graveyard) {
        if let Img::Gpu(t) = self {
            g.bury(t);
        }
    }
}

pub struct Entry {
    pub img: Img,
    /// The image's real (upright) size; `img` may be smaller.
    pub full_size: (u32, u32),
    used: u64,
}

/// All a cache knows of one slide (see `Cache::take`): its picture, or what
/// its decodes found instead.  It moves to another cache whole, with the
/// list of decodes that came back: a slide that kept the list without what
/// they found would wait for a picture never asked for again.
#[derive(Default)]
pub struct Known {
    still: Option<Entry>,
    thumb: Option<Img>,
    no_thumb: bool,
    /// Why it cannot be shown.
    failed: Option<String>,
}

impl Known {
    /// Free its textures: the file is not on screen any more.
    pub fn bury(self, g: &mut Graveyard) {
        if let Some(e) = self.still {
            e.img.bury(g);
        }
        if let Some(t) = self.thumb {
            t.bury(g);
        }
    }
}

/// Decoded stills, least recently used dropped first.  Previews (`thumbs`)
/// are by item id: files with pages have none.
pub struct Cache {
    map: HashMap<Slide, Entry>,
    pub thumbs: HashMap<u32, Img>,
    pub no_thumb: HashSet<u32>,
    pub failed: HashMap<Slide, String>,
    bytes: usize,
    budget: usize,
    tick: u64,
}

const MAX_THUMBS: usize = 32;

impl Cache {
    pub fn new(budget: usize) -> Cache {
        Cache { map: HashMap::new(), thumbs: HashMap::new(), no_thumb: HashSet::new(), failed: HashMap::new(), bytes: 0, budget, tick: 0 }
    }

    /// Mark `slide` as just used (shown), so it is evicted last.
    pub fn touch(&mut self, slide: Slide) {
        self.tick += 1;
        if let Some(e) = self.map.get_mut(&slide) {
            e.used = self.tick;
        }
    }

    pub fn peek(&self, slide: Slide) -> Option<&Entry> {
        self.map.get(&slide)
    }

    pub fn contains(&self, slide: Slide) -> bool {
        self.map.contains_key(&slide)
    }

    /// Store a decoded still, then drop the least recently used entries
    /// (never those in `keep`) until the cache fits its budget again.
    pub fn insert(&mut self, slide: Slide, img: Img, full_size: (u32, u32), keep: &[Slide], g: &mut Graveyard) {
        self.tick += 1;
        self.bytes += img.bytes();
        if let Some(old) = self.map.insert(slide, Entry { img, full_size, used: self.tick }) {
            self.bytes -= old.img.bytes();
            old.img.bury(g);
        }
        if let Some(t) = self.thumbs.remove(&slide.id) {
            t.bury(g);
        }
        while self.bytes > self.budget {
            let Some(victim) = self.map.iter().filter(|(k, _)| !keep.contains(k)).min_by_key(|(_, e)| e.used).map(|(&k, _)| k) else {
                break;
            };
            self.drop_still(victim, g);
        }
    }

    pub fn insert_thumb(&mut self, id: u32, img: Img, keep: &[Slide], g: &mut Graveyard) {
        if self.map.contains_key(&id.into()) {
            img.bury(g);
            return;
        }
        if self.thumbs.len() >= MAX_THUMBS {
            let stale: Vec<u32> = self.thumbs.keys().copied().filter(|&k| !keep.contains(&k.into())).collect();
            for k in stale {
                if let Some(t) = self.thumbs.remove(&k) {
                    t.bury(g);
                }
            }
        }
        self.thumbs.insert(id, img);
    }

    /// Take out all that is known of `slide`, to move it to another cache.
    pub fn take(&mut self, slide: Slide) -> Known {
        let id = slide.id;
        let still = self.map.remove(&slide);
        if let Some(e) = &still {
            self.bytes -= e.img.bytes();
        }
        Known { still, thumb: self.thumbs.remove(&id), no_thumb: self.no_thumb.remove(&id), failed: self.failed.remove(&slide) }
    }

    /// Hold what `take` took out of another cache, as `slide`.
    pub fn put(&mut self, slide: Slide, k: Known, keep: &[Slide], g: &mut Graveyard) {
        let id = slide.id;
        if let Some(e) = k.still {
            self.insert(slide, e.img, e.full_size, keep, g);
        }
        if let Some(t) = k.thumb {
            self.insert_thumb(id, t, keep, g);
        }
        if k.no_thumb {
            self.no_thumb.insert(id);
        }
        if let Some(e) = k.failed {
            self.failed.insert(slide, e);
        }
    }

    fn drop_still(&mut self, slide: Slide, g: &mut Graveyard) {
        if let Some(e) = self.map.remove(&slide) {
            self.bytes -= e.img.bytes();
            e.img.bury(g);
        }
    }

    /// Forget a file that has left the slideshow.
    pub fn remove(&mut self, id: u32, g: &mut Graveyard) {
        let pages: Vec<Slide> = self.map.keys().copied().filter(|s| s.id == id).collect();
        for slide in pages {
            self.drop_still(slide, g);
        }
        if let Some(t) = self.thumbs.remove(&id) {
            t.bury(g);
        }
    }

    /// Upload everything still in memory (results that came before the
    /// window, or since the last frame).
    pub fn upload_all(&mut self, gfx: &mut Gfx) {
        for e in self.map.values_mut() {
            if let Img::Cpu(p) = &e.img {
                self.bytes -= p.bytes();
                e.img.upload(gfx, true);
                self.bytes += e.img.bytes();
            }
        }
        for t in self.thumbs.values_mut() {
            t.upload(gfx, false);
        }
    }

    pub fn clear(&mut self, g: &mut Graveyard) {
        for (_, e) in self.map.drain() {
            e.img.bury(g);
        }
        for (_, t) in self.thumbs.drain() {
            t.bury(g);
        }
        self.bytes = 0;
    }
}

struct AnimFrame {
    img: Img,
    delay: Duration,
    /// The last frame of a loop.
    loop_end: bool,
}

/// Plays an animation as its frames arrive.
///
/// While the frames fit the budget they are all kept (on the GPU) and the
/// animation loops for free.  Past the budget the decoder streams: frames
/// are dropped once shown and each loop is decoded again.
pub struct AnimPlayer {
    stream: anim::Stream,
    frames: VecDeque<AnimFrame>,
    /// Shown frame (kept mode; in streaming mode the front is shown).
    pos: usize,
    streaming: bool,
    /// A whole loop has arrived.
    complete: bool,
    /// The decoder had nothing more when last asked: it wakes the event
    /// loop with its next message.
    drained: bool,
    next_at: Option<Instant>,
    /// Loops shown to the end; the slideshow waits for the first.
    pub loops: u32,
    pub error: Option<String>,
}

/// After a stall (a slow decoder, a busy machine) resume from now instead
/// of racing through the frames that were late.
const MAX_LAG: Duration = Duration::from_millis(250);

impl AnimPlayer {
    pub fn new(stream: anim::Stream) -> AnimPlayer {
        AnimPlayer {
            stream,
            frames: VecDeque::new(),
            pos: 0,
            streaming: false,
            complete: false,
            drained: false,
            next_at: None,
            loops: 0,
            error: None,
        }
    }

    /// Take frames from the decoder.  `active` is false for a prefetched
    /// animation, which only needs its first frame for now.
    pub fn receive(&mut self, mut gfx: Option<&mut Gfx>, active: bool, g: &mut Graveyard) -> bool {
        let mut changed = false;
        self.drained = false;
        for _ in 0..8 {
            let enough = if !active {
                !self.frames.is_empty()
            } else if self.streaming {
                self.frames.len() >= 3
            } else {
                false
            };
            if enough {
                break;
            }
            let Ok(msg) = self.stream.rx.try_recv() else {
                self.drained = true;
                break;
            };
            changed = true;
            match msg {
                anim::Msg::Frame(f) => {
                    let mut img = Img::Cpu(f.pixels);
                    if let Some(gfx) = gfx.as_deref_mut() {
                        img.upload(gfx, false);
                    }
                    self.frames.push_back(AnimFrame { img, delay: Duration::from_millis(u64::from(f.delay_ms)), loop_end: false });
                }
                anim::Msg::Streaming => {
                    self.streaming = true;
                    // Frames already shown are not needed again.
                    for _ in 0..self.pos {
                        if let Some(f) = self.frames.pop_front() {
                            f.img.bury(g);
                        }
                    }
                    self.pos = 0;
                }
                anim::Msg::LoopEnd { .. } => {
                    if let Some(f) = self.frames.back_mut() {
                        f.loop_end = true;
                    }
                    self.complete = true;
                }
                anim::Msg::Error(e) => {
                    if self.frames.is_empty() {
                        self.error = Some(e);
                    } else {
                        // Keep what played; treat it as the whole animation.
                        if let Some(f) = self.frames.back_mut() {
                            f.loop_end = true;
                        }
                        self.complete = true;
                        self.streaming = false;
                    }
                }
            }
        }
        changed
    }

    /// Move to the frame due at `now`.  Returns whether the shown frame
    /// changed.
    pub fn tick(&mut self, now: Instant, g: &mut Graveyard) -> bool {
        if self.frames.is_empty() {
            return false;
        }
        let Some(mut at) = self.next_at else {
            self.next_at = Some(now + self.frames[self.pos].delay);
            return true;
        };
        if self.complete && !self.streaming && self.frames.len() == 1 {
            self.loops = self.loops.max(1);
            return false;
        }
        let mut changed = false;
        while at <= now {
            let ended = self.frames[self.pos].loop_end;
            if self.streaming {
                if self.frames.len() < 2 {
                    break; // the decoder is behind: hold this frame
                }
                if let Some(f) = self.frames.pop_front() {
                    f.img.bury(g);
                }
            } else if self.pos + 1 < self.frames.len() {
                self.pos += 1;
            } else if self.complete {
                self.pos = 0;
            } else {
                break;
            }
            if ended {
                self.loops += 1;
            }
            changed = true;
            let delay = self.frames[self.pos].delay;
            at = if now.duration_since(at) > MAX_LAG { now + delay } else { at + delay };
        }
        self.next_at = Some(at);
        changed
    }

    /// After a pause: show the current frame for its whole time from `now`.
    pub fn resume(&mut self, now: Instant) {
        if let (Some(at), Some(f)) = (&mut self.next_at, self.frames.get(self.pos)) {
            *at = now + f.delay;
        }
    }

    /// Back to the first frame, to play from the start as when first shown.
    /// Returns false for a streamed animation that has moved on: its first
    /// frames are gone, so it has to be decoded again.
    pub fn rewind(&mut self) -> bool {
        if self.next_at.is_none() {
            return true; // not started
        }
        if self.streaming {
            return false;
        }
        self.pos = 0;
        self.next_at = None;
        self.loops = 0;
        true
    }

    /// When the next frame is due, if one is.  Not while the decoder is
    /// behind and has nothing ready: its wake brings the next frame in, and a
    /// time already passed would only spin the event loop until then.
    pub fn next_frame_at(&self, now: Instant) -> Option<Instant> {
        if self.frames.is_empty() || (self.complete && !self.streaming && self.frames.len() == 1) {
            return None;
        }
        self.next_at.filter(|&t| t > now || !self.starved())
    }

    /// Playback has caught up with the decoder, which has no frame ready.
    fn starved(&self) -> bool {
        let short = if self.streaming { self.frames.len() < 2 } else { !self.complete && self.pos + 1 >= self.frames.len() };
        short && self.drained
    }

    pub fn frame(&self) -> Option<&Img> {
        self.frames.get(self.pos).map(|f| &f.img)
    }

    pub fn upload_all(&mut self, gfx: &mut Gfx) {
        for f in &mut self.frames {
            f.img.upload(gfx, false);
        }
    }

    pub fn bury(self, g: &mut Graveyard) {
        for f in self.frames {
            f.img.bury(g);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::format::Format;
    use std::path::Path;

    /// A player holding the whole three-frame test animation.
    fn player() -> AnimPlayer {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/anim3.webp");
        let mut p = AnimPlayer::new(anim::start(&fixture, Format::Webp, (64, 64), 1 << 20, None));
        let give_up = Instant::now() + Duration::from_secs(5);
        while !p.complete && Instant::now() < give_up {
            p.receive(None, true, &mut Graveyard::default());
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(p.complete && p.frames.len() == 3);
        p
    }

    #[test]
    fn animation_resumes_on_its_frame_and_rewinds_to_the_first() {
        let mut p = player();
        let g = &mut Graveyard::default();
        let t = Instant::now();
        assert!(p.tick(t, g)); // starts on the first frame
        let first = p.frames[0].delay;
        assert!(p.tick(t + first, g));
        assert_eq!(p.pos, 1);
        // Paused for a minute: the second frame still gets its whole time.
        let later = t + Duration::from_secs(60);
        p.resume(later);
        let second = p.frames[1].delay;
        assert!(!p.tick(later + second / 2, g));
        assert!(p.tick(later + second, g));
        assert_eq!(p.pos, 2);
        // Shown again, it plays from the start.
        assert!(p.rewind());
        assert_eq!((p.pos, p.loops, p.next_frame_at(later)), (0, 0, None));
    }

    #[test]
    fn an_animation_behind_its_decoder_waits_for_it_without_a_deadline() {
        let mut p = player();
        let g = &mut Graveyard::default();
        // As if the rest of the loop were still being decoded.
        p.complete = false;
        let t = Instant::now();
        let mut now = t;
        p.tick(now, g);
        while p.pos < 2 {
            now += Duration::from_secs(1);
            p.tick(now, g);
        }
        // The last frame there is has had its time.
        now += Duration::from_secs(1);
        assert!(!p.tick(now, g));
        // Frames may be waiting in the channel: come back for them at once.
        p.drained = false;
        assert!(p.next_frame_at(now).is_some_and(|d| d <= now));
        // The decoder has nothing: no deadline, its wake brings the next.
        p.receive(None, true, g);
        assert!(p.drained);
        assert_eq!(p.next_frame_at(now), None);
        // A frame not yet due keeps its time.
        assert!(p.rewind());
        p.tick(t, g);
        assert!(p.next_frame_at(t).is_some_and(|d| d > t));
    }
}
