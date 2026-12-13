//! Animated GIF, WebP and APNG.
//!
//! Frames are decoded on a thread of their own and handed over through a
//! bounded channel; the viewer uploads them as textures.  Memory stays
//! bounded without ever dropping frames:
//!
//! * An animation whose frames fit the budget is decoded once, kept whole,
//!   and loops for free.
//! * One that would not fit is *streamed*: the decoder runs just ahead of
//!   playback (the channel's bound is the backpressure) and decodes the file
//!   again for each loop.
//!
//! Every animation plays its full length; the slideshow waits for the first
//! loop to finish before moving on.

use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::thread;
use std::time::Duration;

use image::{AnimationDecoder, Frames, ImageDecoder};

use super::format::Format;
use super::still::{self, Pixels, resize};

/// GIF stores delays in centiseconds, and browsers treat anything under
/// 20 ms as "unspecified" and use 100 ms.  WebP and APNG store honest
/// millisecond delays, so only a missing (zero) delay is replaced there.
pub const GIF_MIN_FRAME_MS: u32 = 20;
pub const DEFAULT_FRAME_MS: u32 = 100;

pub fn frame_delay_ms(delay: u32, is_gif: bool) -> u32 {
    if delay == 0 || (is_gif && delay < GIF_MIN_FRAME_MS) { DEFAULT_FRAME_MS } else { delay }
}

pub struct Frame {
    pub pixels: Pixels,
    pub delay_ms: u32,
}

pub enum Msg {
    Frame(Frame),
    /// The frames sent so far exceeded the budget: from here on the decoder
    /// streams, and the receiver must not keep frames it has shown.
    Streaming,
    /// One full loop has been sent (`frames` frames).  In streaming mode the
    /// next loop's frames follow.
    LoopEnd {
        frames: usize,
    },
    Error(String),
}

/// Receiving end of an animation.  Dropping it stops the decoder.
pub struct Stream {
    pub rx: Receiver<Msg>,
    stop: Arc<AtomicBool>,
    pub path: PathBuf,
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

/// Whether a GIF/WebP/PNG file is animated, from its headers alone, and
/// in which of the three formats (see `open`).
pub fn animated(path: &Path, format: Format) -> Option<Format> {
    let (mut r, format) = open(path, format)?;
    let yes = match format {
        // The animation flag, which the WebP decoders themselves go by.
        Format::Webp => {
            let mut h = [0u8; 21];
            r.read_exact(&mut h).is_ok() && &h[0..4] == b"RIFF" && &h[8..16] == b"WEBPVP8X" && h[20] & 0x02 != 0
        }
        _ => frame_delays(&mut r, format, 2).is_some_and(|d| d.len() >= 2),
    };
    yes.then_some(format)
}

/// Length of one loop of an animated GIF, WebP or PNG in milliseconds, read
/// from the frame headers without decoding pixels; `None` for a still (or
/// an unreadable file).  A truncated file counts the frames before the
/// damage.
pub fn loop_ms(path: &Path, format: Format) -> Option<u64> {
    let (mut r, format) = open(path, format)?;
    let delays = frame_delays(&mut r, format, usize::MAX)?;
    let gif = format == Format::Gif;
    (delays.len() >= 2).then(|| delays.iter().map(|&d| u64::from(frame_delay_ms(d, gif))).sum())
}

/// A GIF, WebP or PNG file opened, and its format as its first bytes say
/// (see `sniff`); `None` for formats that cannot animate, or an unreadable
/// file.
fn open(path: &Path, format: Format) -> Option<(BufReader<File>, Format)> {
    if !matches!(format, Format::Gif | Format::Webp | Format::Png) {
        return None;
    }
    let mut r = BufReader::new(File::open(path).ok()?);
    let format = sniff(r.fill_buf().ok()?, format);
    Some((r, format))
}

/// Which of the formats that can animate a file is in, from its first
/// bytes `head`: phones, browsers and chat apps save WebP under a `.gif`
/// name, and GIF under a `.webp` one.  `format`, the one its name says, if
/// they say none of them.
fn sniff(head: &[u8], format: Format) -> Format {
    match head {
        [b'G', b'I', b'F', b'8', ..] => Format::Gif,
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => Format::Webp,
        [0x89, b'P', b'N', b'G', ..] => Format::Png,
        _ => format,
    }
}

/// The first `limit` frames' delays as file `r` in `format` states them
/// (`None` for an unreadable file).  A still yields at most one.
fn frame_delays<R: Read + Seek>(r: &mut BufReader<R>, format: Format, limit: usize) -> Option<Vec<u32>> {
    let mut out = Vec::new();
    let walk = match format {
        Format::Gif => gif_frames(r, &mut out, limit),
        Format::Webp => webp_frames(r, &mut out, limit),
        _ => apng_frames(r, &mut out, limit),
    };
    match walk {
        Err(e) if e.kind() != std::io::ErrorKind::UnexpectedEof => None,
        _ => Some(out),
    }
}

fn skip_sub_blocks<R: Read + Seek>(r: &mut BufReader<R>) -> std::io::Result<()> {
    let mut len = [0u8; 1];
    loop {
        r.read_exact(&mut len)?;
        if len[0] == 0 {
            return Ok(());
        }
        r.seek_relative(i64::from(len[0]))?;
    }
}

fn gif_frames<R: Read + Seek>(r: &mut BufReader<R>, out: &mut Vec<u32>, limit: usize) -> std::io::Result<()> {
    let mut h = [0u8; 13];
    r.read_exact(&mut h)?;
    if &h[..3] != b"GIF" {
        return Ok(());
    }
    if h[10] & 0x80 != 0 {
        r.seek_relative(3 << ((h[10] & 7) + 1))?;
    }
    let mut delay = 0;
    let mut b = [0u8; 1];
    while out.len() < limit {
        r.read_exact(&mut b)?;
        match b[0] {
            0x21 => {
                r.read_exact(&mut b)?; // label
                if b[0] == 0xF9 {
                    // Graphic control: size, flags, delay (centiseconds), ...
                    let mut g = [0u8; 4];
                    r.read_exact(&mut g)?;
                    if g[0] >= 4 {
                        delay = u32::from(u16::from_le_bytes([g[2], g[3]])) * 10;
                    }
                    r.seek_relative(i64::from(g[0]) - 3)?;
                }
                skip_sub_blocks(r)?;
            }
            0x2C => {
                let mut d = [0u8; 9];
                r.read_exact(&mut d)?;
                if d[8] & 0x80 != 0 {
                    r.seek_relative(3 << ((d[8] & 7) + 1))?;
                }
                r.read_exact(&mut b)?; // LZW minimum code size
                skip_sub_blocks(r)?;
                // A control extension applies to the one image after it.
                out.push(std::mem::take(&mut delay));
            }
            // The trailer, or garbage: browsers stop there too.
            _ => return Ok(()),
        }
    }
    Ok(())
}

fn webp_frames<R: Read + Seek>(r: &mut BufReader<R>, out: &mut Vec<u32>, limit: usize) -> std::io::Result<()> {
    let mut h = [0u8; 12];
    r.read_exact(&mut h)?;
    if &h[..4] != b"RIFF" || &h[8..] != b"WEBP" {
        return Ok(());
    }
    let mut c = [0u8; 8];
    while out.len() < limit {
        r.read_exact(&mut c)?;
        let mut size = i64::from(u32::from_le_bytes([c[4], c[5], c[6], c[7]]));
        if &c[..4] == b"ANMF" {
            let mut f = [0u8; 16];
            r.read_exact(&mut f)?;
            out.push(u32::from_le_bytes([f[12], f[13], f[14], 0]));
            size -= 16;
        }
        // Chunks are padded to an even size.
        r.seek_relative(size + (size & 1))?;
    }
    Ok(())
}

/// An APNG's frames are announced by `acTL` before the image data; without
/// it the file is a still, whatever follows.
fn apng_frames<R: Read + Seek>(r: &mut BufReader<R>, out: &mut Vec<u32>, limit: usize) -> std::io::Result<()> {
    let mut sig = [0u8; 8];
    r.read_exact(&mut sig)?;
    if sig != *b"\x89PNG\r\n\x1a\n" {
        return Ok(());
    }
    let mut animated = false;
    let mut h = [0u8; 8];
    while out.len() < limit {
        r.read_exact(&mut h)?;
        let mut len = i64::from(u32::from_be_bytes([h[0], h[1], h[2], h[3]]));
        match &h[4..] {
            b"IEND" => return Ok(()),
            b"IDAT" if !animated => return Ok(()),
            b"acTL" => animated = true,
            b"fcTL" => {
                let mut f = [0u8; 26];
                r.read_exact(&mut f)?;
                let num = u32::from(u16::from_be_bytes([f[20], f[21]]));
                // A zero denominator means hundredths of a second.
                let den = match u16::from_be_bytes([f[22], f[23]]) {
                    0 => 100,
                    d => u32::from(d),
                };
                out.push(num * 1000 / den);
                len -= 26;
            }
            _ => {}
        }
        r.seek_relative(len + 4)?; // + the CRC
    }
    Ok(())
}

/// One decoded, full-canvas RGBA frame and how long it shows.
struct RawFrame {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
    delay_ms: u32,
}

/// Where frames come from: the image crate for GIF and APNG, libwebp's
/// animation decoder for WebP (several times faster than the pure-Rust one).
enum Source {
    Image(Frames<'static>),
    Webp(WebpAnim),
}

/// Refuse a canvas over the decode budget before anything allocates it: a
/// damaged header can claim 65535x65535, and a failed allocation aborts.
fn check_canvas((w, h): (u32, u32)) -> Result<(), String> {
    still::check_alloc(u64::from(w) * u64::from(h) * 4, (w, h)).map_err(|e| e.0)
}

/// Frames from one of the image crate's decoders, within the decode budget.
fn image_frames<D: ImageDecoder + AnimationDecoder<'static>>(mut dec: D) -> Result<Source, String> {
    check_canvas(dec.dimensions())?;
    dec.set_limits(still::limits()).map_err(|e| e.to_string())?;
    Ok(Source::Image(dec.into_frames()))
}

impl Source {
    fn open(path: &Path, format: Format) -> Result<Source, String> {
        let e = |e: image::ImageError| e.to_string();
        let reader = || File::open(path).map(BufReader::new).map_err(|e| e.to_string());
        match format {
            Format::Webp => WebpAnim::new(std::fs::read(path).map_err(|e| e.to_string())?).map(Source::Webp).or_else(|why| {
                // libwebp refuses a file that is cut short; the pure-Rust
                // decoder plays the frames before the damage.
                let dec = image::codecs::webp::WebPDecoder::new(reader()?).map_err(|_| why.clone())?;
                image_frames(dec).map_err(|_| why)
            }),
            Format::Gif => image_frames(image::codecs::gif::GifDecoder::new(reader()?).map_err(e)?),
            _ => {
                let png = image::codecs::png::PngDecoder::with_limits(reader()?, still::limits()).map_err(e)?;
                check_canvas(png.dimensions())?;
                Ok(Source::Image(png.apng().map_err(e)?.into_frames()))
            }
        }
    }

    fn next(&mut self) -> Option<Result<RawFrame, String>> {
        match self {
            Source::Image(frames) => Some(frames.next()?.map_err(|e| e.to_string()).map(|f| {
                let (n, d) = f.delay().numer_denom_ms();
                let buf = f.into_buffer();
                RawFrame { width: buf.width(), height: buf.height(), delay_ms: n.checked_div(d).unwrap_or(0), rgba: buf.into_raw() }
            })),
            Source::Webp(w) => w.next(),
        }
    }
}

/// libwebp's `WebPAnimDecoder`, which composites frames onto the canvas.
struct WebpAnim {
    dec: *mut libwebp_sys::WebPAnimDecoder,
    width: u32,
    height: u32,
    last_ts: i32,
    /// The file; the decoder reads from it until `Drop` deletes the decoder.
    _data: Vec<u8>,
}

// SAFETY: the decoder is used from one thread at a time and owns its state.
unsafe impl Send for WebpAnim {}

impl WebpAnim {
    fn new(data: Vec<u8>) -> Result<WebpAnim, String> {
        use libwebp_sys as w;
        // SAFETY: plain FFI; `data` outlives the decoder (both live in `Self`,
        // and `Drop` deletes the decoder first).
        unsafe {
            let mut opt = std::mem::zeroed::<w::WebPAnimDecoderOptions>();
            if w::WebPAnimDecoderOptionsInit(&mut opt) == 0 {
                return Err("libwebp version mismatch".into());
            }
            opt.color_mode = w::WEBP_CSP_MODE::MODE_RGBA;
            opt.use_threads = 1;
            let wd = w::WebPData { bytes: data.as_ptr(), size: data.len() };
            let dec = w::WebPAnimDecoderNew(&wd, &opt);
            if dec.is_null() {
                return Err("not a valid animated WebP".into());
            }
            let mut info = std::mem::zeroed::<w::WebPAnimInfo>();
            w::WebPAnimDecoderGetInfo(dec, &mut info);
            let (width, height) = (info.canvas_width, info.canvas_height);
            if let Err(e) = check_canvas((width, height)) {
                w::WebPAnimDecoderDelete(dec);
                return Err(e);
            }
            Ok(WebpAnim { dec, width, height, last_ts: 0, _data: data })
        }
    }

    fn next(&mut self) -> Option<Result<RawFrame, String>> {
        use libwebp_sys as w;
        // SAFETY: `dec` is valid until drop; the returned buffer holds
        // width*height*4 bytes and stays valid until the next call, so it is
        // copied out at once.
        unsafe {
            if w::WebPAnimDecoderHasMoreFrames(self.dec) == 0 {
                return None;
            }
            let mut buf = std::ptr::null_mut();
            let mut ts = 0;
            if w::WebPAnimDecoderGetNext(self.dec, &mut buf, &mut ts) == 0 || buf.is_null() {
                return Some(Err("corrupt WebP frame".into()));
            }
            let len = self.width as usize * self.height as usize * 4;
            let rgba = std::slice::from_raw_parts(buf, len).to_vec();
            // Timestamps are when each frame ends.
            let delay_ms = (ts - self.last_ts).max(0) as u32;
            self.last_ts = ts;
            Some(Ok(RawFrame { width: self.width, height: self.height, rgba, delay_ms }))
        }
    }
}

impl Drop for WebpAnim {
    fn drop(&mut self) {
        // SAFETY: created by WebPAnimDecoderNew and deleted only here.
        unsafe { libwebp_sys::WebPAnimDecoderDelete(self.dec) }
    }
}

/// Frames buffered ahead of playback.
const AHEAD: usize = 6;

/// Start decoding an animation, frames scaled to fit `bound`.  `budget` is
/// how many bytes of frames may be kept for free looping.
/// `wake`, if given, is called after each message so an idle event loop
/// notices it.
pub fn start(path: &Path, format: Format, bound: (u32, u32), budget: usize, wake: Option<Wake>) -> Stream {
    let (tx, rx) = sync_channel(AHEAD);
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let owned = path.to_path_buf();
    thread::Builder::new()
        .name("anim".into())
        .spawn(move || {
            let wake = wake.unwrap_or_else(|| Arc::new(|| {}));
            run(&owned, format, bound, budget, &Out { tx, stop: &flag, wake: &*wake });
        })
        .expect("spawning an animation thread");
    Stream { rx, stop, path: path.to_path_buf() }
}

pub type Wake = Arc<dyn Fn() + Send + Sync>;

struct Out<'a> {
    tx: SyncSender<Msg>,
    stop: &'a AtomicBool,
    wake: &'a (dyn Fn() + Send + Sync),
}

impl Out<'_> {
    /// Blocking send that still notices `stop` (the viewer moved on).
    fn send(&self, mut msg: Msg) -> bool {
        loop {
            if self.stop.load(Ordering::Acquire) {
                return false;
            }
            match self.tx.try_send(msg) {
                Ok(()) => {
                    (self.wake)();
                    return true;
                }
                Err(TrySendError::Disconnected(_)) => return false,
                Err(TrySendError::Full(m)) => {
                    msg = m;
                    thread::sleep(Duration::from_millis(4));
                }
            }
        }
    }
}

fn run(path: &Path, format: Format, bound: (u32, u32), budget: usize, out: &Out) {
    let is_gif = format == Format::Gif;
    let mut streaming = false;
    let mut sent_bytes = 0usize;
    loop {
        let mut frames = match Source::open(path, format) {
            Ok(f) => f,
            Err(e) => {
                out.send(Msg::Error(e));
                return;
            }
        };
        let mut count = 0usize;
        while let Some(frame) = frames.next() {
            let frame = match frame {
                Ok(f) => f,
                // A truncated file: keep the frames before the damage.
                Err(e) if count > 0 => {
                    log::debug!("{}: animation ends early: {e}", path.display());
                    break;
                }
                Err(e) => {
                    out.send(Msg::Error(e));
                    return;
                }
            };
            if out.stop.load(Ordering::Acquire) {
                return;
            }
            let delay_ms = frame_delay_ms(frame.delay_ms, is_gif);
            let px = Pixels { width: frame.width, height: frame.height, channels: 4, data: frame.rgba };
            let mut px = match resize(px, Some(bound)) {
                Ok(p) => p,
                Err(e) => {
                    out.send(Msg::Error(e.to_string()));
                    return;
                }
            };
            px.premultiply();
            if !streaming {
                sent_bytes += px.bytes();
                if sent_bytes > budget {
                    streaming = true;
                    if !out.send(Msg::Streaming) {
                        return;
                    }
                }
            }
            if !out.send(Msg::Frame(Frame { pixels: px, delay_ms })) {
                return;
            }
            count += 1;
        }
        if count == 0 {
            out.send(Msg::Error("no frames".into()));
            return;
        }
        if !out.send(Msg::LoopEnd { frames: count }) || !streaming {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loop_length_from_headers() {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/anim3.webp");
        assert_eq!(loop_ms(&fixture, Format::Webp), Some(120));
        let dir = tempfile::tempdir().unwrap();
        // GIF: delays of 0 and 1 cs become 100 ms; 5 cs stays 50 ms.
        let gif = dir.path().join("a.gif");
        {
            let mut enc = image::codecs::gif::GifEncoder::new(std::fs::File::create(&gif).unwrap());
            for cs in [0u32, 1, 5] {
                let f = image::Frame::from_parts(image::RgbaImage::new(2, 2), 0, 0, image::Delay::from_numer_denom_ms(cs * 10, 1));
                enc.encode_frame(f).unwrap();
            }
        }
        assert_eq!(loop_ms(&gif, Format::Gif), Some(250));
        let still = dir.path().join("s.png");
        image::RgbImage::new(2, 2).save(&still).unwrap();
        assert_eq!(loop_ms(&still, Format::Png), None);
    }
    use image::{Delay, Frame as ImgFrame, RgbaImage};

    fn write_gif(path: &Path, n: usize, delay_ms: u32) {
        let f = File::create(path).unwrap();
        let mut enc = image::codecs::gif::GifEncoder::new(f);
        for i in 0..n {
            let img = RgbaImage::from_pixel(8, 8, image::Rgba([i as u8 * 20, 0, 0, 255]));
            enc.encode_frame(ImgFrame::from_parts(img, 0, 0, Delay::from_numer_denom_ms(delay_ms, 1))).unwrap();
        }
    }

    fn collect(s: &Stream, max: usize) -> Vec<Msg> {
        let mut out = Vec::new();
        while out.len() < max {
            match s.rx.recv_timeout(Duration::from_secs(5)) {
                Ok(m) => {
                    let end = matches!(m, Msg::LoopEnd { .. } | Msg::Error(_));
                    out.push(m);
                    if end && max == usize::MAX {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        out
    }

    #[test]
    fn detects_animation_from_headers() {
        let dir = tempfile::tempdir().unwrap();
        let (one, many) = (dir.path().join("1.gif"), dir.path().join("n.gif"));
        write_gif(&one, 1, 50);
        write_gif(&many, 3, 50);
        assert_eq!(animated(&one, Format::Gif), None);
        assert_eq!(animated(&many, Format::Gif), Some(Format::Gif));
    }

    #[test]
    fn an_animation_under_another_name_animates_as_what_it_is() {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let dir = tempfile::tempdir().unwrap();
        let gif = dir.path().join("a.gif");
        write_gif(&gif, 3, 50);
        for (from, format, real) in [
            (fixtures.join("anim3.webp"), Format::Webp, Format::Webp),
            (fixtures.join("anim2.png"), Format::Png, Format::Png),
            (gif, Format::Gif, Format::Gif),
        ] {
            let ms = loop_ms(&from, format);
            assert!(ms.is_some());
            for (name, named) in [("x.gif", Format::Gif), ("x.webp", Format::Webp), ("x.apng", Format::Png), ("x.png", Format::Png)] {
                let p = dir.path().join(name);
                std::fs::copy(&from, &p).unwrap();
                assert_eq!(animated(&p, named), Some(real), "{} as {name}", from.display());
                assert_eq!(loop_ms(&p, named), ms, "{} as {name}", from.display());
                let msgs = collect(&start(&p, real, (100, 100), 1 << 20, None), usize::MAX);
                assert!(matches!(msgs.last(), Some(Msg::LoopEnd { frames: 2.. })), "{} as {name}", from.display());
            }
        }
        // Stills stay stills, whatever their name: a GIF of one frame, a
        // PNG and a WebP without the animation flag.
        let one = dir.path().join("1.gif");
        write_gif(&one, 1, 50);
        let png = dir.path().join("s.png");
        image::RgbImage::new(2, 2).save(&png).unwrap();
        let webp = dir.path().join("s.webp");
        image::RgbaImage::new(2, 2).save(&webp).unwrap();
        for from in [one, png, webp] {
            for (name, named) in [("y.gif", Format::Gif), ("y.webp", Format::Webp), ("y.png", Format::Png)] {
                let p = dir.path().join(name);
                std::fs::copy(&from, &p).unwrap();
                assert_eq!(animated(&p, named), None, "{} as {name}", from.display());
                assert_eq!(loop_ms(&p, named), None, "{} as {name}", from.display());
            }
        }
        // Other formats are never read.
        assert_eq!(animated(&dir.path().join("x.gif"), Format::Jpeg), None);
    }

    #[test]
    fn small_animation_is_sent_once_with_delays() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.gif");
        write_gif(&p, 3, 10); // 10 ms in a GIF means "unspecified": 100 ms
        let s = start(&p, Format::Gif, (100, 100), 1 << 20, None);
        let msgs = collect(&s, usize::MAX);
        let delays: Vec<u32> = msgs.iter().filter_map(|m| if let Msg::Frame(f) = m { Some(f.delay_ms) } else { None }).collect();
        assert_eq!(delays, [100, 100, 100]);
        assert!(matches!(msgs.last(), Some(Msg::LoopEnd { frames: 3 })));
    }

    #[test]
    fn over_budget_animation_streams_and_loops() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.gif");
        write_gif(&p, 4, 50);
        let s = start(&p, Format::Gif, (100, 100), 300, None); // 8x8x4 = 256 bytes a frame
        let msgs = collect(&s, 12);
        assert!(msgs.iter().any(|m| matches!(m, Msg::Streaming)));
        let loops = msgs.iter().filter(|m| matches!(m, Msg::LoopEnd { .. })).count();
        assert!(loops >= 1, "streams past the first loop");
        assert!(matches!(msgs.last(), Some(Msg::Frame(_)) | Some(Msg::LoopEnd { .. })));
    }

    #[test]
    fn animated_webp_through_libwebp() {
        let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/anim3.webp");
        assert_eq!(animated(&p, Format::Webp), Some(Format::Webp));
        let s = start(&p, Format::Webp, (100, 100), 1 << 20, None);
        let msgs = collect(&s, usize::MAX);
        let frames: Vec<&Frame> = msgs.iter().filter_map(|m| if let Msg::Frame(f) = m { Some(f) } else { None }).collect();
        assert_eq!(frames.len(), 3);
        assert!(frames.iter().all(|f| (f.pixels.width, f.pixels.height, f.delay_ms) == (16, 12, 40)));
    }

    #[test]
    fn truncated_webp_keeps_the_frames_before_the_damage() {
        let data = std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/anim3.webp")).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("cut.webp");
        std::fs::write(&p, &data[..data.len() - 40]).unwrap();
        let msgs = collect(&start(&p, Format::Webp, (100, 100), 1 << 20, None), usize::MAX);
        let frames = msgs.iter().filter(|m| matches!(m, Msg::Frame(_))).count();
        assert!(frames >= 1, "{} messages", msgs.len());
        assert!(matches!(msgs.last(), Some(Msg::LoopEnd { frames: n }) if *n == frames));
    }

    #[test]
    fn huge_canvas_is_refused_before_allocating() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("huge.gif");
        write_gif(&p, 2, 50);
        // Claim a 60000x60000 logical screen for the two 8x8 frames.
        let mut data = std::fs::read(&p).unwrap();
        data[6..10].copy_from_slice(&[0x60, 0xea, 0x60, 0xea]);
        std::fs::write(&p, data).unwrap();
        let msgs = collect(&start(&p, Format::Gif, (100, 100), 1 << 20, None), usize::MAX);
        assert!(matches!(&msgs[..], [Msg::Error(e)] if e.contains("too large")), "{} messages", msgs.len());
    }
}
