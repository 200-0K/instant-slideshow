//! Decoded slides held by the viewer: a byte-budgeted cache of stills and
//! the players of animated ones.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use crate::media::anim;
use crate::media::still::Pixels;

use super::gfx::Gfx;
use super::texture::{Graveyard, Texture};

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

/// Decoded stills by item id, least recently used dropped first.
pub struct Cache {
    map: HashMap<u32, Entry>,
    pub thumbs: HashMap<u32, Img>,
    pub no_thumb: HashSet<u32>,
    pub failed: HashMap<u32, String>,
    bytes: usize,
    budget: usize,
    tick: u64,
}

const MAX_THUMBS: usize = 32;

impl Cache {
    pub fn new(budget: usize) -> Cache {
        Cache { map: HashMap::new(), thumbs: HashMap::new(), no_thumb: HashSet::new(), failed: HashMap::new(), bytes: 0, budget, tick: 0 }
    }

    /// Mark `id` as just used (shown), so it is evicted last.
    pub fn touch(&mut self, id: u32) {
        self.tick += 1;
        if let Some(e) = self.map.get_mut(&id) {
            e.used = self.tick;
        }
    }

    pub fn peek(&self, id: u32) -> Option<&Entry> {
        self.map.get(&id)
    }

    pub fn contains(&self, id: u32) -> bool {
        self.map.contains_key(&id)
    }

    /// Store a decoded still, then drop the least recently used entries
    /// (never those in `keep`) until the cache fits its budget again.
    pub fn insert(&mut self, id: u32, img: Img, full_size: (u32, u32), keep: &[u32], g: &mut Graveyard) {
        self.tick += 1;
        self.bytes += img.bytes();
        if let Some(old) = self.map.insert(id, Entry { img, full_size, used: self.tick }) {
            self.bytes -= old.img.bytes();
            old.img.bury(g);
        }
        if let Some(t) = self.thumbs.remove(&id) {
            t.bury(g);
        }
        while self.bytes > self.budget {
            let Some(victim) = self.map.iter().filter(|(k, _)| !keep.contains(k)).min_by_key(|(_, e)| e.used).map(|(&k, _)| k) else {
                break;
            };
            self.remove(victim, g);
        }
    }

    pub fn insert_thumb(&mut self, id: u32, img: Img, keep: &[u32], g: &mut Graveyard) {
        if self.map.contains_key(&id) {
            img.bury(g);
            return;
        }
        if self.thumbs.len() >= MAX_THUMBS {
            let stale: Vec<u32> = self.thumbs.keys().copied().filter(|k| !keep.contains(k)).collect();
            for k in stale {
                if let Some(t) = self.thumbs.remove(&k) {
                    t.bury(g);
                }
            }
        }
        self.thumbs.insert(id, img);
    }

    pub fn remove(&mut self, id: u32, g: &mut Graveyard) {
        if let Some(e) = self.map.remove(&id) {
            self.bytes -= e.img.bytes();
            e.img.bury(g);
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
        AnimPlayer { stream, frames: VecDeque::new(), pos: 0, streaming: false, complete: false, next_at: None, loops: 0, error: None }
    }

    /// Take frames from the decoder.  `active` is false for a prefetched
    /// animation, which only needs its first frame for now.
    pub fn receive(&mut self, mut gfx: Option<&mut Gfx>, active: bool, g: &mut Graveyard) -> bool {
        let mut changed = false;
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
            let Ok(msg) = self.stream.rx.try_recv() else { break };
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

    pub fn next_frame_at(&self) -> Option<Instant> {
        if self.frames.is_empty() || (self.complete && !self.streaming && self.frames.len() == 1) {
            return None;
        }
        self.next_at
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
