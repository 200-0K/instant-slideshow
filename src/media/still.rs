//! Decoding a still image to pixels sized for the screen.
//!
//! Images are decoded *near* display size rather than at full resolution
//! and scaled by the GPU: a 24 MP photo is 96 MB as RGBA but 4 MB at 1080p.
//! JPEG goes further and decodes at 1/2, 1/4 or 1/8 scale inside the DCT,
//! roughly halving decode time for large photos.  Full resolution (as much
//! as a texture holds) is only decoded when the user zooms past the fit size.
//!
//! Every decoder turns its image upright the same way: fit the pixels as
//! stored, then apply the orientation (EXIF, or the container's own).

use std::io::{BufReader, Read};
use std::path::Path;
use std::sync::OnceLock;

use fast_image_resize as fr;
use image::{DynamicImage, ImageDecoder, ImageReader, Limits};

use super::format::Format;
use super::turn::BigTurn;
use super::{color, exif, heif, pdf, psd};

/// Decoded pixels, rows packed: 1 (gray), 3 (RGB) or 4 (RGBA, straight
/// alpha) bytes per pixel.  Fewer channels mean less memory and faster
/// uploads; the renderer handles all three.
pub struct Pixels {
    pub width: u32,
    pub height: u32,
    pub channels: u8,
    pub data: Vec<u8>,
}

impl Pixels {
    pub fn bytes(&self) -> usize {
        self.data.len()
    }

    /// Multiply colour by alpha, the form the renderer blends.  RGBA that
    /// turns out fully opaque is reduced to RGB (a quarter less memory).
    pub fn premultiply(&mut self) {
        if self.channels != 4 {
            return;
        }
        let mut opaque = true;
        for px in self.data.as_chunks_mut::<4>().0 {
            let a = u16::from(px[3]);
            if a != 255 {
                opaque = false;
                for c in &mut px[..3] {
                    *c = ((u16::from(*c) * a + 127) / 255) as u8;
                }
            }
        }
        if opaque {
            let mut w = 0;
            for r in (0..self.data.len()).step_by(4) {
                self.data.copy_within(r..r + 3, w);
                w += 3;
            }
            self.data.truncate(w);
            self.data.shrink_to_fit();
            self.channels = 3;
        }
    }

    fn from_dynamic(img: DynamicImage) -> Pixels {
        let (width, height) = (img.width(), img.height());
        let (channels, data) = match img {
            DynamicImage::ImageLuma8(b) => (1, b.into_raw()),
            DynamicImage::ImageRgb8(b) => (3, b.into_raw()),
            DynamicImage::ImageRgba8(b) => (4, b.into_raw()),
            img if !img.color().has_alpha() && img.color().channel_count() <= 2 => (1, img.into_luma8().into_raw()),
            img if !img.color().has_alpha() => (3, img.into_rgb8().into_raw()),
            img => (4, img.into_rgba8().into_raw()),
        };
        Pixels { width, height, channels, data }
    }
}

/// A decoded still: its pixels, and its full (upright) size, which differs
/// from the pixels' size when it was decoded smaller to fit the screen.
pub struct Still {
    pub pixels: Pixels,
    pub full_size: (u32, u32),
    /// How many pages its file has: 1 for a picture.
    pub pages: u32,
}

impl Still {
    pub fn new(pixels: Pixels, full_size: (u32, u32)) -> Still {
        Still { pixels, full_size, pages: 1 }
    }
}

#[derive(Debug)]
pub struct DecodeError(pub String);

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

pub(super) fn err(e: impl std::fmt::Display) -> DecodeError {
    DecodeError(e.to_string())
}

pub type Result<T> = std::result::Result<T, DecodeError>;

/// Largest size with `size`'s aspect ratio inside `bound`, never larger
/// than `size` itself unless `upscale`.
pub fn fit(size: (u32, u32), bound: (u32, u32), upscale: bool) -> (u32, u32) {
    let (w, h) = (f64::from(size.0.max(1)), f64::from(size.1.max(1)));
    let mut r = (f64::from(bound.0) / w).min(f64::from(bound.1) / h);
    if !upscale {
        r = r.min(1.0);
    }
    (((w * r).round() as u32).max(1), ((h * r).round() as u32).max(1))
}

/// Pixel budget for one decode; anything larger is refused rather than
/// risking the allocation (a 1 GB image would otherwise be attempted).
pub(crate) const MAX_ALLOC: u64 = 1 << 30;

pub(crate) fn limits() -> Limits {
    let mut l = Limits::default();
    l.max_alloc = Some(MAX_ALLOC);
    l
}

/// jxl-oxide counts its own working memory against the limit, not just the
/// output: it keeps every channel as f32 planes, 25 to 30 bytes a pixel, so
/// `MAX_ALLOC` would stop it at about 40 MP.  Four times that covers about
/// 150 MP.  The output is still held to the budget by `from_decoder`,
/// before anything is decoded.
fn jxl_limits() -> Limits {
    let mut l = limits();
    l.max_alloc = Some(4 * MAX_ALLOC);
    l
}

/// Whether a JPEG XL decode of this size and colour type needs more than
/// `MAX_ALLOC`, and so takes turns with other such decodes (see `turn`).
/// jxl-oxide keeps every channel as f32 planes; the peak bytes a pixel
/// measured at 39 MP are 27.6 for RGB 8-bit, 30.5 for RGB 16-bit, 32.7 for
/// RGBA 8-bit and 40.7 for RGBA 16-bit (an alpha plane, a wider output and
/// its 8-bit copy).  Charged here: 28, 34, 34 and 42.
fn jxl_needs_turn((w, h): (u32, u32), color: image::ColorType) -> bool {
    let bytes = u64::from(color.bytes_per_pixel());
    let per_pixel = 28 + 2 * bytes.saturating_sub(3) + if color.has_alpha() { 4 } else { 0 };
    u64::from(w) * u64::from(h) * per_pixel > MAX_ALLOC
}

/// Refuse a decode that needs more than `MAX_ALLOC` bytes.  A damaged
/// header can claim 65535x65535 pixels, and a failed allocation aborts the
/// whole app instead of failing one slide.
pub(crate) fn check_alloc(bytes: u64, (w, h): (u32, u32)) -> Result<()> {
    if bytes > MAX_ALLOC { Err(DecodeError(format!("image too large or damaged ({w}x{h})"))) } else { Ok(()) }
}

/// Whether a decode may go on, once its header has said whether it needs
/// the turn of a big decode (see `decode_when`).
pub enum Go {
    /// Go on, holding the turn if it needs one.
    Now(Option<BigTurn>),
    /// Not now: it needs the turn and it is not its turn.
    NotNow,
}

/// Decode page `page` (from 0; only documents have more) of `path` to fit
/// inside `bound` (physical pixels), or at full resolution when `bound` is
/// `None`.  A decode too big to run beside another waits for its turn.
pub fn decode(path: &Path, format: Format, page: u32, bound: Option<(u32, u32)>) -> Result<Still> {
    let wait = &mut |big: bool| Go::Now(big.then(BigTurn::take));
    Ok(decode_when(path, format, page, bound, wait)?.expect("a decode that waits for its turn goes on"))
}

/// `decode`, but a decode that may need the turn of a big decode (only
/// JPEG XL does) asks `go` once it has read the header, saying whether it
/// does.  `Ok(None)` when `go` says not now: nothing has been decoded.
pub fn decode_when(
    path: &Path,
    format: Format,
    page: u32,
    bound: Option<(u32, u32)>,
    go: &mut dyn FnMut(bool) -> Go,
) -> Result<Option<Still>> {
    let still = match format {
        Format::Jpeg => {
            let data = std::fs::read(path).map_err(err)?;
            decode_jpeg(&data, bound).or_else(|e| {
                // jpeg-decoder does not do arithmetic coding or 12-bit; the
                // image crate's decoder covers some of what it rejects.
                log::debug!("scaled JPEG decode failed ({e}), using the general decoder");
                generic_from_bytes(&data, bound)
            })
        }
        Format::Webp => {
            let data = std::fs::read(path).map_err(err)?;
            decode_webp(&data, bound).or_else(|e| {
                log::debug!("libwebp decode failed ({e}), using the general decoder");
                generic_from_bytes(&data, bound)
            })
        }
        Format::Heic => {
            let data = std::fs::read(path).map_err(err)?;
            // Some apps leave a JPEG under the name of the photo they
            // converted.
            decode_heic(&data, bound).or_else(|e| generic_from_bytes(&data, bound).map_err(|_| e))
        }
        Format::Psd => psd::decode(std::fs::File::open(path).map_err(err)?, bound),
        Format::Pdf => pdf::decode(path, page, bound),
        Format::Krita => decode_krita(path, bound),
        Format::Jp2 => decode_jp2(path, bound),
        Format::Hdr => decode_hdr(path, bound),
        Format::Svg => decode_svg(path, bound),
        Format::Avif => decode_avif(path, bound),
        Format::Jxl => return decode_jxl(path, bound, go),
        Format::Raw => decode_raw(path, bound),
        Format::Video => Err(DecodeError("not an image".into())),
        _ => {
            register_extra_formats();
            let reader = ImageReader::open(path).map_err(err)?.with_guessed_format().map_err(err)?;
            generic_from_reader(reader, bound)
        }
    };
    still.map(Some)
}

fn decode_jxl(path: &Path, bound: Option<(u32, u32)>, go: &mut dyn FnMut(bool) -> Go) -> Result<Option<Still>> {
    let file = std::fs::File::open(path).map_err(err)?;
    let mut dec = jxl_oxide::integration::JxlDecoder::new(BufReader::new(file)).map_err(err)?;
    dec.set_limits(jxl_limits()).map_err(err)?;
    // A damaged header claiming more than the budget fails at once, with no
    // turn to wait for.
    check_alloc(dec.total_bytes(), dec.dimensions())?;
    // Held through the decode and the resize.
    let Go::Now(_turn) = go(jxl_needs_turn(dec.dimensions(), dec.color_type())) else { return Ok(None) };
    // Already upright: jxl-oxide applies the codestream's orientation,
    // which the format makes authoritative.  The Exif copy that
    // `orientation()` would apply again is only kept for rebuilding the
    // original JPEG.
    from_decoder(dec, bound, 1).map(Some)
}

fn register_extra_formats() {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(image_extras::register);
}

fn generic_from_bytes(data: &[u8], bound: Option<(u32, u32)>) -> Result<Still> {
    generic_from_reader(ImageReader::new(std::io::Cursor::new(data)).with_guessed_format().map_err(err)?, bound)
}

fn generic_from_reader<R: std::io::BufRead + std::io::Seek>(mut reader: ImageReader<R>, bound: Option<(u32, u32)>) -> Result<Still> {
    reader.limits(limits());
    let mut dec = reader.into_decoder().map_err(err)?;
    let orientation = dec.orientation().map_or(1, |o| u16::from(o.to_exif()));
    from_decoder(dec, bound, orientation)
}

/// Decode the whole image, then fit it and apply the EXIF `orientation`.
fn from_decoder(dec: impl ImageDecoder, bound: Option<(u32, u32)>, orientation: u16) -> Result<Still> {
    // image's decoders only check the dimensions against the limits; the
    // pixel buffer itself is allocated without asking.
    let stored = dec.dimensions();
    check_alloc(dec.total_bytes(), stored)?;
    let img = DynamicImage::from_decoder(dec).map_err(err)?;
    upright(Pixels::from_dynamic(img), stored, bound, &[orientation])
}

/// Fit pixels into `bound`, then turn them upright by applying the EXIF
/// orientations `steps` in order.  `stored` is the full size as stored,
/// which `px` may already be smaller than (a scaled JPEG decode).
fn upright(px: Pixels, stored: (u32, u32), bound: Option<(u32, u32)>, steps: &[u16]) -> Result<Still> {
    let turned = steps.iter().filter(|o| (5..=8).contains(*o)).count() % 2 == 1;
    let swap = |(w, h): (u32, u32)| if turned { (h, w) } else { (w, h) };
    let px = resize(px, bound.map(swap))?;
    Ok(Still::new(steps.iter().fold(px, |p, &o| orient(p, o)), swap(stored)))
}

/// Downscale to fit `bound` (never up: the GPU does that for free).
pub fn resize(p: Pixels, bound: Option<(u32, u32)>) -> Result<Pixels> {
    let Some(bound) = bound else {
        return Ok(p);
    };
    let (tw, th) = fit((p.width, p.height), bound, false);
    if (tw, th) == (p.width, p.height) {
        return Ok(p);
    }
    let pt = match p.channels {
        1 => fr::PixelType::U8,
        3 => fr::PixelType::U8x3,
        _ => fr::PixelType::U8x4,
    };
    let src = fr::images::Image::from_vec_u8(p.width, p.height, p.data, pt).map_err(err)?;
    let mut dst = fr::images::Image::new(tw, th, pt);
    // Lanczos would ring on hard edges; Catmull-Rom is sharp without it.
    // Alpha is premultiplied during the resize, so transparent edges don't
    // bleed colour.
    let opts = fr::ResizeOptions::new().resize_alg(fr::ResizeAlg::Convolution(fr::FilterType::CatmullRom));
    fr::Resizer::new().resize(&src, &mut dst, &opts).map_err(err)?;
    Ok(Pixels { width: tw, height: th, channels: p.channels, data: dst.into_vec() })
}

pub(super) fn decode_jpeg(data: &[u8], bound: Option<(u32, u32)>) -> Result<Still> {
    let meta = exif::read_jpeg_meta(data);
    let mut dec = jpeg_decoder::Decoder::new(data);
    dec.set_max_decoding_buffer_size(MAX_ALLOC as usize);
    dec.read_info().map_err(err)?;
    let info = dec.info().ok_or_else(|| err("no JPEG header"))?;
    let channels: u8 = match info.pixel_format {
        jpeg_decoder::PixelFormat::L8 => 1,
        jpeg_decoder::PixelFormat::RGB24 => 3,
        other => return Err(DecodeError(format!("unsupported JPEG pixel format {other:?}"))),
    };
    let stored = (u32::from(info.width), u32::from(info.height));
    // Progressive and lossless JPEGs hold every sample (two bytes each) at
    // full size, however small the output.
    let samples = match info.coding_process {
        jpeg_decoder::CodingProcess::DctSequential => 0,
        jpeg_decoder::CodingProcess::DctProgressive => coefficients(data).unwrap_or(u64::MAX),
        jpeg_decoder::CodingProcess::Lossless => u64::from(stored.0) * u64::from(stored.1) * u64::from(channels),
    };
    check_alloc(samples.saturating_mul(2), stored)?;
    let (w, h) = match bound {
        Some(bound) => {
            // The target in stored (pre-rotation) pixels.
            let swaps = (5..=8).contains(&meta.orientation);
            let target = fit(stored, if swaps { (bound.1, bound.0) } else { bound }, false);
            let eighths = dct_eighths(stored, target, channels);
            let size = |len: u32| u16::try_from(dct_scaled(len, eighths)).unwrap_or(u16::MAX);
            let (sw, sh) = dec.scale(size(stored.0), size(stored.1)).map_err(err)?;
            (u32::from(sw), u32::from(sh))
        }
        None => stored,
    };
    let data = dec.decode().map_err(err)?;
    upright(Pixels { width: w, height: h, channels, data }, stored, bound, &[meta.orientation])
}

/// The DCT scale, in eighths (1, 2, 4 or 8), at which to decode a JPEG of
/// `stored` size for `target`: the smallest that reaches the target, as
/// jpeg-decoder would pick, or the largest that fits the decode budget when
/// that one does not.  Zooming into a gigapixel panorama then shows it at
/// half or a quarter of its size rather than failing.
fn dct_eighths(stored: (u32, u32), target: (u32, u32), channels: u8) -> u32 {
    let reaches = |s: u32| dct_scaled(stored.0, s) >= target.0 || dct_scaled(stored.1, s) >= target.1;
    let mut s = [1, 2, 4].into_iter().find(|&s| reaches(s)).unwrap_or(8);
    while s > 1 && u64::from(dct_scaled(stored.0, s)) * u64::from(dct_scaled(stored.1, s)) * u64::from(channels) > MAX_ALLOC {
        s /= 2;
    }
    s
}

/// A side of `len` pixels decoded at `eighths`/8 scale.
fn dct_scaled(len: u32, eighths: u32) -> u32 {
    (len * eighths).div_ceil(8)
}

/// How many DCT coefficients a progressive decode of this JPEG keeps: 64
/// per block of every component, its subsampling included, read from the
/// frame header.
fn coefficients(jpeg: &[u8]) -> Option<u64> {
    let is_frame = |m: u8| matches!(m, 0xC0..=0xCF) && !matches!(m, 0xC4 | 0xC8 | 0xCC);
    let (_, _, sof) = exif::segments(jpeg).find(|s| is_frame(s.0))?;
    let be = |at: usize| Some(u64::from(u16::from_be_bytes([*sof.get(at)?, *sof.get(at + 1)?])));
    let (h, w) = (be(1)?, be(3)?);
    let sampling: Vec<(u64, u64)> = sof
        .get(6..6 + 3 * usize::from(*sof.get(5)?))?
        .chunks(3)
        .map(|c| (u64::from(c[1] >> 4).max(1), u64::from(c[1] & 15).max(1)))
        .collect();
    let (hmax, vmax) = (sampling.iter().map(|s| s.0).max()?, sampling.iter().map(|s| s.1).max()?);
    // Blocks come in whole MCUs, as the decoder allocates them.
    let mcus = w.div_ceil(hmax * 8) * h.div_ceil(vmax * 8);
    Some(sampling.iter().map(|(sh, sv)| mcus * sh * sv * 64).sum())
}

/// The embedded EXIF preview of a JPEG, read from the first bytes of the
/// file only.  `None` if it has none.  Already upright.
pub fn jpeg_thumbnail(path: &Path) -> Option<Pixels> {
    let mut head = Vec::with_capacity(70_000);
    std::fs::File::open(path).ok()?.take(70_000).read_to_end(&mut head).ok()?;
    let meta = exif::read_jpeg_meta(&head);
    let thumb = &head[meta.thumbnail?];
    let mut dec = jpeg_decoder::Decoder::new(thumb);
    let data = dec.decode().ok()?;
    let info = dec.info()?;
    let channels = match info.pixel_format {
        jpeg_decoder::PixelFormat::L8 => 1,
        jpeg_decoder::PixelFormat::RGB24 => 3,
        _ => return None,
    };
    let px = Pixels { width: u32::from(info.width), height: u32::from(info.height), channels, data };
    Some(orient(px, meta.orientation))
}

/// The small preview inside a HEIC photo, without reading the photo itself.
/// `None` if it has none.  Already upright.
pub fn heic_thumbnail(path: &Path) -> Option<Pixels> {
    let file = std::fs::File::open(path).ok()?;
    heifer::decode_thumbnail_reader_srgb_rgba8(file, &heifer::Options::new()).ok()?.map(heic_pixels)
}

/// The decoder always gives an alpha channel; photos have no use for it.
fn heic_pixels(img: heifer::Image<u8>) -> Pixels {
    let (width, height) = (img.width, img.height);
    if img.has_alpha {
        return Pixels { width, height, channels: 4, data: img.data };
    }
    Pixels { width, height, channels: 3, data: img.data.as_chunks::<4>().0.iter().flat_map(|p| [p[0], p[1], p[2]]).collect() }
}

/// Apply an EXIF orientation (1-8) to packed pixels.
pub fn orient(p: Pixels, orientation: u16) -> Pixels {
    if !(2..=8).contains(&orientation) {
        return p;
    }
    let (w, h, c) = (p.width as usize, p.height as usize, p.channels as usize);
    let swaps = orientation >= 5;
    let (nw, nh) = if swaps { (h, w) } else { (w, h) };
    let mut out = vec![0u8; p.data.len()];
    for y in 0..h {
        for x in 0..w {
            // Destination of source pixel (x, y), per the EXIF definitions.
            let (dx, dy) = match orientation {
                2 => (w - 1 - x, y),
                3 => (w - 1 - x, h - 1 - y),
                4 => (x, h - 1 - y),
                5 => (y, x),
                6 => (h - 1 - y, x),
                7 => (h - 1 - y, w - 1 - x),
                _ => (y, w - 1 - x), // 8
            };
            let s = (y * w + x) * c;
            let d = (dy * nw + dx) * c;
            out[d..d + c].copy_from_slice(&p.data[s..s + c]);
        }
    }
    Pixels { width: nw as u32, height: nh as u32, channels: p.channels, data: out }
}

/// Still WebP through libwebp, which scales inside the decoder (about 1.7x
/// faster than decoding full size and resizing).  Animated WebP goes
/// through `anim` instead.
fn decode_webp(data: &[u8], bound: Option<(u32, u32)>) -> Result<Still> {
    use libwebp_sys as w;
    // SAFETY: plain FFI on a config struct libwebp initialises itself; the
    // output buffer is owned by libwebp until WebPFreeDecBuffer, and is
    // copied out before that.
    unsafe {
        let mut cfg: w::WebPDecoderConfig = std::mem::zeroed();
        if !w::WebPInitDecoderConfig(&mut cfg) {
            return Err(err("libwebp version mismatch"));
        }
        if w::WebPGetFeatures(data.as_ptr(), data.len(), &mut cfg.input) != w::VP8StatusCode::VP8_STATUS_OK {
            return Err(err("not a WebP file"));
        }
        let full = (cfg.input.width as u32, cfg.input.height as u32);
        let alpha = cfg.input.has_alpha != 0;
        let (tw, th) = bound.map_or(full, |b| fit(full, b, false));
        check_alloc(u64::from(tw) * u64::from(th) * 4, full)?;
        if (tw, th) != full {
            cfg.options.use_scaling = 1;
            cfg.options.scaled_width = tw as i32;
            cfg.options.scaled_height = th as i32;
        }
        cfg.output.colorspace = if alpha { w::WEBP_CSP_MODE::MODE_RGBA } else { w::WEBP_CSP_MODE::MODE_RGB };
        let status = w::WebPDecode(data.as_ptr(), data.len(), &mut cfg);
        if status != w::VP8StatusCode::VP8_STATUS_OK {
            w::WebPFreeDecBuffer(&mut cfg.output);
            return Err(DecodeError(format!("WebP decode failed: {status:?}")));
        }
        let rgba = &cfg.output.u.RGBA;
        let channels: u8 = if alpha { 4 } else { 3 };
        let (ow, oh) = (cfg.output.width as usize, cfg.output.height as usize);
        let row = ow * channels as usize;
        let mut out = Vec::with_capacity(row * oh);
        for y in 0..oh {
            let src = std::slice::from_raw_parts(rgba.rgba.add(y * rgba.stride as usize), row);
            out.extend_from_slice(src);
        }
        w::WebPFreeDecBuffer(&mut cfg.output);
        Ok(Still::new(Pixels { width: ow as u32, height: oh as u32, channels, data: out }, full))
    }
}

fn decode_svg(path: &Path, bound: Option<(u32, u32)>) -> Result<Still> {
    use resvg::{tiny_skia, usvg};
    // System fonts load the first time an SVG actually contains text.
    static FONTS: OnceLock<usvg::FontdbResolver> = OnceLock::new();
    let data = std::fs::read(path).map_err(err)?;
    let resolvers = usvg::Resolvers { font: FONTS.get_or_init(usvg::FontdbResolver::system), ..usvg::Resolvers::default() };
    let opt = usvg::Options { resources_dir: path.parent().map(Path::to_path_buf), ..usvg::Options::default() };
    let tree = usvg::Tree::from_data(&data, &opt, &resolvers).map_err(err)?;
    let size = tree.size();
    let full = (size.width().ceil() as u32, size.height().ceil() as u32);
    let (w, h) = drawn_size(full, bound);
    let mut pixmap = tiny_skia::Pixmap::new(w, h).ok_or_else(|| err("SVG has no area"))?;
    let t = tiny_skia::Transform::from_scale(w as f32 / size.width(), h as f32 / size.height());
    resvg::render(&tree, t, &mut pixmap.as_mut());
    let data = pixmap
        .pixels()
        .iter()
        .flat_map(|p| {
            let c = p.demultiply();
            [c.red(), c.green(), c.blue(), c.alpha()]
        })
        .collect();
    Ok(Still::new(Pixels { width: w, height: h, channels: 4, data }, full))
}

/// Vector art and pages are drawn at the size they are shown, upscaling
/// included, but never past the decode budget: the declared size can be
/// anything.
pub(super) fn drawn_size(full: (u32, u32), bound: Option<(u32, u32)>) -> (u32, u32) {
    let (w, h) = match bound {
        Some(b) => fit(full, b, true),
        None => full,
    };
    let bytes = u64::from(w) * u64::from(h) * 4;
    if bytes <= MAX_ALLOC {
        return (w, h);
    }
    let r = (MAX_ALLOC as f64 / bytes as f64).sqrt();
    (((f64::from(w) * r) as u32).max(1), ((f64::from(h) * r) as u32).max(1))
}

/// Krita's and OpenRaster files: a zip with the layers, and the finished
/// picture beside them.
fn decode_krita(path: &Path, bound: Option<(u32, u32)>) -> Result<Still> {
    let file = std::fs::File::open(path).map_err(err)?;
    let mut zip = zip::ZipArchive::new(BufReader::new(file)).map_err(|_| err("not a Krita or OpenRaster file, or damaged"))?;
    // Krita can be told to leave the finished picture out; its preview is
    // a small one.
    let name = ["mergedimage.png", "preview.png", "Thumbnails/thumbnail.png"].into_iter().find(|n| zip.index_for_name(n).is_some());
    let entry = zip.by_name(name.ok_or_else(|| err("it has no finished picture inside"))?).map_err(err)?;
    let size = entry.size();
    check_alloc(size, (0, 0)).map_err(|_| err("the picture inside is too large"))?;
    let mut png = Vec::new();
    entry.take(size).read_to_end(&mut png).map_err(err)?;
    generic_from_bytes(&png, bound)
}

/// JPEG 2000, which holds its picture at a half, a quarter and so on of its
/// size as well.
fn decode_jp2(path: &Path, bound: Option<(u32, u32)>) -> Result<Still> {
    use hayro_jpeg2000::{DecodeSettings, Image};
    let data = std::fs::read(path).map_err(err)?;
    let whole = Image::new(&data, &DecodeSettings::default()).map_err(err)?;
    let full_size = (whole.width(), whole.height());
    // Twice the size leaves the sharper resize something to work with.
    let target_resolution = bound.map(|b| fit(full_size, (b.0.saturating_mul(2), b.1.saturating_mul(2)), false));
    let sized = Image::new(&data, &DecodeSettings { target_resolution, ..DecodeSettings::default() }).map_err(err)?;
    // It works in 32-bit samples.
    let size = (sized.width(), sized.height());
    check_alloc(u64::from(size.0) * u64::from(size.1) * 4 * u64::from(sized.color_space().num_channels()), full_size)?;
    Ok(Still { full_size, ..from_decoder(sized, bound, 1)? })
}

/// OpenEXR and Radiance pictures, in linear light with shades brighter than
/// white.
fn decode_hdr(path: &Path, bound: Option<(u32, u32)>) -> Result<Still> {
    let mut reader = ImageReader::open(path).map_err(err)?.with_guessed_format().map_err(err)?;
    reader.limits(limits());
    let dec = reader.into_decoder().map_err(err)?;
    let stored = dec.dimensions();
    check_alloc(dec.total_bytes(), stored)?;
    let img = DynamicImage::from_decoder(dec).map_err(err)?;
    let data = if img.color().has_alpha() {
        // Colours are stored multiplied by their alpha.
        let px = img.into_rgba32f();
        px.pixels()
            .flat_map(|p| {
                let [r, g, b, a] = p.0;
                let whole = |v: f32| color::from_linear(if a > 0.0 { v / a } else { v });
                [whole(r), whole(g), whole(b), (a * 255.0).round() as u8]
            })
            .collect()
    } else {
        img.into_rgb32f().into_raw().into_iter().map(color::from_linear).collect::<Vec<_>>()
    };
    let channels = (data.len() / (stored.0 as usize * stored.1 as usize).max(1)) as u8;
    upright(Pixels { width: stored.0, height: stored.1, channels, data }, stored, bound, &[1])
}

/// Camera raw, through the preview JPEG it embeds (or, without one, the
/// developed sensor data).  Neither is upright: the orientation is in the
/// raw file's own tags.
fn decode_raw(path: &Path, bound: Option<(u32, u32)>) -> Result<Still> {
    let params = rawler::decoders::RawDecodeParams::default();
    let src = rawler::rawsource::RawSource::new(path).map_err(err)?;
    let dec = rawler::get_decoder(&src).map_err(err)?;
    let img = match dec.preview_image(&src, &params).map_err(err)? {
        Some(img) => img,
        None => rawler::analyze::extract_full_pixels(path, &params).map_err(err)?,
    };
    let orientation = dec.raw_metadata(&src, &params).ok().and_then(|m| m.exif.orientation).unwrap_or(1);
    let px = Pixels::from_dynamic(img);
    let stored = (px.width, px.height);
    upright(px, stored, bound, &[orientation])
}

/// HEIC, the photos of iPhones and some cameras.  The decoder turns them
/// upright and converts their colours (iPhones use Display P3) to sRGB.
fn decode_heic(data: &[u8], bound: Option<(u32, u32)>) -> Result<Still> {
    let info = heifer::read_info(data).map_err(err)?;
    let full_size = (info.width, info.height);
    check_alloc(u64::from(info.width) * u64::from(info.height) * 4, full_size)?;
    let img = match bound {
        // Tiles are averaged down as they are decoded, so a 48 MP photo is
        // never whole in memory.  Twice the size leaves the sharper resize
        // something to work with.
        Some((w, h)) => heifer::decode_preview_rgba8(data, &heifer::PreviewOptions::new(w.saturating_mul(2), h.saturating_mul(2))),
        None => heifer::decode_srgb_rgba8(data, &heifer::Options::new()),
    };
    Ok(Still::new(resize(heic_pixels(img.map_err(err)?), bound)?, full_size))
}

fn decode_avif(path: &Path, bound: Option<(u32, u32)>) -> Result<Still> {
    let data = std::fs::read(path).map_err(err)?;
    check_avif_claims(&avif_parse::read_avif(&mut &data[..]).map_err(err)?)?;
    let img = avif_decode::Decoder::from_avif(&data).map_err(err)?.to_image().map_err(err)?;
    let px = match img {
        avif_decode::Image::Rgb8(i) => {
            let (w, h) = (i.width() as u32, i.height() as u32);
            Pixels { width: w, height: h, channels: 3, data: i.pixels().flat_map(|p| [p.r, p.g, p.b]).collect() }
        }
        avif_decode::Image::Rgba8(i) => {
            let (w, h) = (i.width() as u32, i.height() as u32);
            Pixels { width: w, height: h, channels: 4, data: i.pixels().flat_map(|p| [p.r, p.g, p.b, p.a]).collect() }
        }
        avif_decode::Image::Rgb16(i) => {
            let (w, h) = (i.width() as u32, i.height() as u32);
            let to8 = |v: u16| (v >> 8) as u8;
            Pixels { width: w, height: h, channels: 3, data: i.pixels().flat_map(|p| [to8(p.r), to8(p.g), to8(p.b)]).collect() }
        }
        avif_decode::Image::Rgba16(i) => {
            let (w, h) = (i.width() as u32, i.height() as u32);
            let to8 = |v: u16| (v >> 8) as u8;
            Pixels { width: w, height: h, channels: 4, data: i.pixels().flat_map(|p| [to8(p.r), to8(p.g), to8(p.b), to8(p.a)]).collect() }
        }
        avif_decode::Image::Gray8(i) => {
            let (w, h) = (i.width() as u32, i.height() as u32);
            Pixels { width: w, height: h, channels: 1, data: i.pixels().map(|p| p.value()).collect() }
        }
        avif_decode::Image::Gray16(i) => {
            let (w, h) = (i.width() as u32, i.height() as u32);
            Pixels { width: w, height: h, channels: 1, data: i.pixels().map(|p| (p.value() >> 8) as u8).collect() }
        }
    };
    let stored = (px.width, px.height);
    // The decoder ignores the container's rotation and mirroring, which is
    // where converters put a phone photo's orientation.
    upright(px, stored, bound, &heif::transforms(&data))
}

/// The AV1 decoder allocates whatever size a stream claims, and the colour
/// and the alpha image are separate streams.  Above 8 bits the decoder's
/// output has two bytes a sample.
fn check_avif_claims(avif: &avif_parse::AvifData) -> Result<()> {
    let alpha = avif.alpha_item_metadata().map_err(err)?;
    for m in std::iter::once(avif.primary_item_metadata().map_err(err)?).chain(alpha) {
        let (w, h) = (m.max_frame_width.get(), m.max_frame_height.get());
        let sample = if m.bit_depth > 8 { 2 } else { 1 };
        check_alloc(u64::from(w) * u64::from(h) * 4 * sample, (w, h))?;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn premultiply_and_drop_opaque_alpha() {
        let mut p = Pixels { width: 2, height: 1, channels: 4, data: vec![200, 100, 50, 128, 1, 2, 3, 255] };
        p.premultiply();
        assert_eq!(p.data, [100, 50, 25, 128, 1, 2, 3, 255]);
        let mut o = Pixels { width: 2, height: 1, channels: 4, data: vec![1, 2, 3, 255, 4, 5, 6, 255] };
        o.premultiply();
        assert_eq!((o.channels, o.data), (3, vec![1, 2, 3, 4, 5, 6]));
    }

    #[test]
    fn fit_keeps_aspect_and_never_upscales() {
        assert_eq!(fit((6000, 4000), (1920, 1080), false), (1620, 1080));
        assert_eq!(fit((100, 50), (1920, 1080), false), (100, 50));
        assert_eq!(fit((100, 50), (1920, 1080), true), (1920, 960));
    }

    #[test]
    fn orientation_matches_exif_definitions() {
        // 2x1 image: pixel values 1, 2.
        let px = || Pixels { width: 2, height: 1, channels: 1, data: vec![1, 2] };
        let o6 = orient(px(), 6); // rotate 90 CW: becomes 1x2, top=1
        assert_eq!((o6.width, o6.height, o6.data.clone()), (1, 2, vec![1, 2]));
        let o8 = orient(px(), 8); // rotate 90 CCW: top=2
        assert_eq!((o8.width, o8.height, o8.data.clone()), (1, 2, vec![2, 1]));
        assert_eq!(orient(px(), 2).data, vec![2, 1]);
        assert_eq!(orient(px(), 3).data, vec![2, 1]);
        assert_eq!(orient(px(), 1).data, vec![1, 2]);
    }

    #[test]
    fn jpeg_decodes_scaled_and_upright() {
        // 64x32 JPEG with orientation 6 (to show as 32x64).
        let img = image::RgbImage::from_fn(64, 32, |x, _| image::Rgb([x as u8 * 4, 0, 0]));
        let mut plain = Vec::new();
        image::codecs::jpeg::JpegEncoder::new(&mut plain).encode_image(&img).unwrap();
        // Splice an EXIF APP1 (orientation 6, no thumbnail) after SOI.
        let exif = crate::media::exif::tests::fake_jpeg_app1(6);
        let mut jpeg = plain[..2].to_vec();
        jpeg.extend_from_slice(&exif);
        jpeg.extend_from_slice(&plain[2..]);
        let full = decode_jpeg(&jpeg, None).unwrap();
        assert_eq!((full.pixels.width, full.pixels.height), (32, 64));
        assert_eq!(full.full_size, (32, 64));
        let small = decode_jpeg(&jpeg, Some((16, 16))).unwrap();
        assert_eq!((small.pixels.width, small.pixels.height), (8, 16));
        // Left edge of the stored image (dark) is now the top.
        assert!(small.pixels.data[0] < small.pixels.data[small.pixels.data.len() - 3]);
    }

    /// Whether the pixel at (x, y) is the fixtures' red corner marker.
    fn red(p: &Pixels, x: u32, y: u32) -> bool {
        let i = ((y * p.width + x) * u32::from(p.channels)) as usize;
        p.data[i] > 200 && p.data[i + 1] < 60
    }

    fn fixture(name: &str) -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)
    }

    #[test]
    fn rarer_formats() {
        // Red at the top, blue at the foot.
        for (name, format) in
            [("small.jp2", Format::Jp2), ("small.dds", Format::Other), ("small.sgi", Format::Other), ("small.xpm", Format::Other)]
        {
            for (bound, size) in [(None, (40, 20)), (Some((10, 10)), (10, 5))] {
                let s = decode(&fixture(name), format, 0, bound).unwrap();
                assert_eq!((s.full_size, s.pixels.width, s.pixels.height), ((40, 20), size.0, size.1), "{name}");
                let c = usize::from(s.pixels.channels);
                let (top, foot) = (&s.pixels.data[..c], &s.pixels.data[s.pixels.data.len() - c..]);
                assert!(top[0] > 200 && top[2] < 60 && foot[0] < 60 && foot[2] > 200, "{name}: {top:?} {foot:?}");
            }
        }
        assert_eq!(decode(&fixture("small.xbm"), Format::Other, 0, None).unwrap().full_size, (40, 20));
        let dir = tempfile::tempdir().unwrap();
        for (name, format) in [("a.jp2", Format::Jp2), ("a.kra", Format::Krita), ("a.exr", Format::Hdr), ("a.dds", Format::Other)] {
            let path = dir.path().join(name);
            std::fs::write(&path, b"nothing of the kind, though it has some length").unwrap();
            assert!(decode(&path, format, 0, Some((100, 100))).is_err(), "{name}");
        }
    }

    #[test]
    fn paintings_show_their_finished_picture() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.kra");
        let write = |entries: &[(&str, u32)]| {
            let mut zip = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
            for &(name, side) in entries {
                zip.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
                let mut png = std::io::Cursor::new(Vec::new());
                image::RgbaImage::from_pixel(side, side, image::Rgba([1, 2, 3, 128])).write_to(&mut png, image::ImageFormat::Png).unwrap();
                zip.write_all(png.get_ref()).unwrap();
            }
            zip.finish().unwrap();
        };
        let width = || decode(&path, Format::Krita, 0, None).map(|s| s.pixels.width).map_err(|e| e.0);
        write(&[("preview.png", 3), ("mergedimage.png", 9)]);
        assert_eq!(width(), Ok(9));
        write(&[("Thumbnails/thumbnail.png", 3)]);
        assert_eq!(width(), Ok(3));
        write(&[("maindoc.xml", 3)]);
        assert_eq!(width(), Err("it has no finished picture inside".to_owned()));
    }

    #[test]
    fn high_dynamic_range() {
        let dir = tempfile::tempdir().unwrap();
        let (exr, hdr) = (dir.path().join("a.exr"), dir.path().join("a.hdr"));
        // Black, mid-grey, near white, five times as bright; and half clear
        // red, stored multiplied by its alpha.
        let px = image::Rgba32FImage::from_fn(5, 1, |x, _| {
            image::Rgba(
                [
                    [0.0, 0.0, 0.0, 1.0],
                    [0.2159, 0.2159, 0.2159, 1.0],
                    [0.8, 0.8, 0.8, 1.0],
                    [5.0, 5.0, 5.0, 1.0],
                    [0.107_95, 0.0, 0.0, 0.5],
                ][x as usize],
            )
        });
        px.save(&exr).unwrap();
        let s = decode(&exr, Format::Hdr, 0, None).unwrap();
        assert_eq!((s.full_size, s.pixels.channels), ((5, 1), 4));
        assert_eq!(s.pixels.data, [0, 0, 0, 255, 128, 128, 128, 255, 231, 231, 231, 255, 255, 255, 255, 255, 128, 0, 0, 128]);
        image::Rgb32FImage::from_pixel(8, 8, image::Rgb([0.25, 0.25, 0.25])).save(&hdr).unwrap();
        let s = decode(&hdr, Format::Hdr, 0, Some((4, 4))).unwrap();
        assert_eq!((s.full_size, s.pixels.width, s.pixels.channels), ((8, 8), 4, 3));
        assert!(s.pixels.data.iter().all(|&v| v.abs_diff(137) < 2), "{:?}", s.pixels.data);
    }

    /// A JPEG XL file `name` in `dir` whose header claims 8256x5504, cut
    /// short there: it asks for the big-decode turn as the whole file does,
    /// then fails at once.
    pub(crate) fn big_header(dir: &Path, name: &str) -> std::path::PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, &std::fs::read(fixture("flat45mp.jxl")).unwrap()[..32]).unwrap();
        path
    }

    #[test]
    fn jpeg_xl_is_not_turned_twice() {
        // A 40x20 JPEG with orientation 6 (marker top left), transcoded
        // losslessly: the codestream and an Exif copy both say 6.
        let s = decode(&fixture("orient6.jxl"), Format::Jxl, 0, Some((100, 100))).unwrap();
        let p = &s.pixels;
        assert_eq!(((p.width, p.height), s.full_size), ((20, 40), (20, 40)));
        assert!(red(p, p.width - 2, 1), "the marker is top right");
    }

    #[test]
    fn avif_rotation_and_mirror_are_applied() {
        // Stored 40x20 with the marker top left, plus irot 3 then imir 0:
        // EXIF orientation 7, which puts the marker bottom right.
        let s = decode(&fixture("orient7.avif"), Format::Avif, 0, Some((10, 10))).unwrap();
        assert_eq!(((s.pixels.width, s.pixels.height), s.full_size), ((5, 10), (20, 40)));
        let s = decode(&fixture("orient7.avif"), Format::Avif, 0, None).unwrap();
        let p = &s.pixels;
        assert!(red(p, p.width - 2, p.height - 2) && !red(p, 1, 1));
    }

    #[test]
    fn heic_is_upright_with_its_preview() {
        // Stored 64x32 with the marker top left, turned right by `irot`.
        let path = fixture("turned.heic");
        let s = decode(&path, Format::Heic, 0, None).unwrap();
        let p = &s.pixels;
        assert_eq!(((p.width, p.height, p.channels), s.full_size), ((32, 64, 3), (32, 64)));
        assert!(red(p, 28, 4) && !red(p, 4, 4), "the marker is top right");
        let s = decode(&path, Format::Heic, 0, Some((16, 16))).unwrap();
        assert_eq!(((s.pixels.width, s.pixels.height), s.full_size), ((8, 16), (32, 64)));
        assert!(red(&s.pixels, 7, 1));
        let t = heic_thumbnail(&path).unwrap();
        assert_eq!((t.width, t.height), (16, 32));
        assert!(red(&t, 14, 2));
    }

    #[test]
    fn heic_that_is_a_jpeg_or_damaged() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("IMG_0001.HEIC");
        image::RgbImage::new(8, 4).save_with_format(&path, image::ImageFormat::Jpeg).unwrap();
        assert_eq!(decode(&path, Format::Heic, 0, None).unwrap().full_size, (8, 4));
        assert!(heic_thumbnail(&path).is_none());
        let whole = std::fs::read(fixture("turned.heic")).unwrap();
        for cut in [0, 20, 300, whole.len() - 40] {
            std::fs::write(&path, &whole[..cut]).unwrap();
            assert!(decode(&path, Format::Heic, 0, Some((100, 100))).is_err(), "cut at {cut}");
        }
    }

    #[test]
    fn huge_claims_are_refused_not_allocated() {
        let dir = tempfile::tempdir().unwrap();
        let too_large = |r: Result<Still>| matches!(r, Err(DecodeError(e)) if e.contains("too large"));
        // 60000x60000 RGB is 10.8 GB.
        let ppm = dir.path().join("huge.ppm");
        std::fs::write(&ppm, b"P6\n60000 60000\n255\n\x01\x02\x03").unwrap();
        assert!(too_large(decode(&ppm, Format::Pnm, 0, Some((1920, 1080)))));
        // A progressive JPEG keeps full-size coefficients however small the
        // decode: claim 65535x65535 in its frame header.
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new(&mut jpeg).encode_image(&image::RgbImage::new(8, 8)).unwrap();
        let sof = jpeg.windows(2).position(|w| w == [0xFF, 0xC0]).unwrap();
        jpeg[sof + 1] = 0xC2;
        jpeg[sof + 5..sof + 9].copy_from_slice(&[0xFF; 4]);
        assert!(too_large(decode_jpeg(&jpeg, Some((1920, 1080)))));
        let path = dir.path().join("huge.jpg");
        std::fs::write(&path, &jpeg).unwrap();
        assert!(decode(&path, Format::Jpeg, 0, Some((1920, 1080))).is_err());
        // A 300x300 JPEG XL whose size header was rewritten to 8192x65535.
        assert!(too_large(decode(&fixture("huge.jxl"), Format::Jxl, 0, Some((1920, 1080)))));
        // A 64x64 AVIF whose alpha stream claims 65535x65535: the colour
        // stream alone passes.
        assert!(too_large(decode(&fixture("huge_alpha.avif"), Format::Avif, 0, Some((1920, 1080)))));
        // A HEIC labelled 65535x65535: its coded picture says 32x64.
        let mut heic = std::fs::read(fixture("turned.heic")).unwrap();
        let ispe = heic.windows(4).position(|w| w == b"ispe").unwrap();
        heic[ispe + 8..ispe + 16].copy_from_slice(&[0, 0, 0xFF, 0xFF, 0, 0, 0xFF, 0xFF]);
        assert_eq!(decode_heic(&heic, Some((1920, 1080))).unwrap().full_size, (32, 64));
    }

    #[test]
    fn jpeg_xl_beyond_40_mp_decodes_one_at_a_time() {
        let _serial = crate::media::turn::Serial::new();
        // 8256x5504 in one flat colour (6 KB): jxl-oxide's own working set
        // for it is about a gigabyte, more than the output budget.
        let s = decode(&fixture("flat45mp.jxl"), Format::Jxl, 0, Some((1920, 1080))).unwrap();
        assert_eq!(((s.pixels.width, s.pixels.height), s.full_size), ((1620, 1080), (8256, 5504)));
        // Such a decode waits while another has the turn.
        let dir = tempfile::tempdir().unwrap();
        let cut = big_header(dir.path(), "cut.jxl");
        let turn = BigTurn::take();
        let waiting = std::thread::spawn(move || decode(&cut, Format::Jxl, 0, None).is_err());
        std::thread::sleep(std::time::Duration::from_millis(500));
        assert!(!waiting.is_finished(), "it waits for the turn taken above");
        drop(turn);
        assert!(waiting.join().unwrap());
        // Asked rather than waiting, it gives up before decoding anything.
        let mut asked = Vec::new();
        let not_now = decode_when(&fixture("flat45mp.jxl"), Format::Jxl, 0, None, &mut |big| {
            asked.push(big);
            Go::NotNow
        });
        assert!(matches!(not_now, Ok(None)) && asked == [true]);
        // A header that claims 8192x65535 fails at once, without asking.
        assert!(decode_when(&fixture("huge.jxl"), Format::Jxl, 0, None, &mut |_| panic!("asked")).is_err());
    }

    #[test]
    fn jpeg_xl_turns_are_charged_by_colour_type_and_depth() {
        use image::ColorType::{Rgb8, Rgb16, Rgba8, Rgba16};
        // 39 MP takes turns, 24 MP does not.  At 36 MP only RGB 8-bit fits
        // the budget: RGBA 16-bit needs half again as much.
        assert!(jxl_needs_turn((7680, 5120), Rgb8));
        assert!(!jxl_needs_turn((6000, 4000), Rgba16));
        assert!(!jxl_needs_turn((7360, 4912), Rgb8));
        for color in [Rgb16, Rgba8, Rgba16] {
            assert!(jxl_needs_turn((7360, 4912), color), "{color:?}");
        }
    }

    #[test]
    fn damaged_avif_fails_without_aborting() {
        // Three bits flipped in the AV1 data of a 64x64 RGBA AVIF: rav1d
        // 1.1.0 panicked inside its C API on this, which aborts.
        assert!(decode(&fixture("damaged.avif"), Format::Avif, 0, Some((1920, 1080))).is_err());
    }

    #[test]
    fn jpeg_dct_scale_stays_within_budget() {
        // The smallest scale that reaches the target, as jpeg-decoder picks.
        assert_eq!(dct_eighths((6000, 4000), (1620, 1080), 3), 4);
        assert_eq!(dct_eighths((6000, 4000), (750, 500), 3), 1);
        assert_eq!(dct_eighths((6000, 4000), (6000, 4000), 3), 8);
        // A 25000x15000 panorama zoomed to a 16384 texture: full scale is
        // 1.125 GB, half scale (12500x7500) fits.
        assert_eq!(dct_eighths((25000, 15000), (16384, 9830), 3), 4);
        assert_eq!(dct_eighths((25000, 15000), (16384, 9830), 1), 8);
        // The largest JPEG there can be, at full size, steps down to 1/4.
        assert_eq!(dct_eighths((65535, 65535), (65535, 65535), 3), 2);
        assert_eq!((dct_scaled(25000, 4), dct_scaled(7, 1)), (12500, 1));
    }

    #[test]
    fn progressive_jpeg_memory_counts_subsampled_blocks() {
        // 100x60, 4:2:0: 7x4 MCUs of four luma blocks and one block each
        // of the two chroma components.
        let sof = [0xFF, 0xD8, 0xFF, 0xC2, 0, 17, 8, 0, 60, 0, 100, 3, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1];
        assert_eq!(coefficients(&sof), Some(28 * 6 * 64));
        assert_eq!(coefficients(&sof[..12]), None);
    }

    #[test]
    fn drawn_size_stays_within_budget() {
        assert_eq!(drawn_size((24, 24), Some((1920, 1080))), (1080, 1080));
        let (w, h) = drawn_size((200_000, 100_000), None);
        assert!(u64::from(w) * u64::from(h) * 4 <= MAX_ALLOC);
        assert_eq!(w / h, 2);
    }
}
