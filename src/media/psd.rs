//! Photoshop files (`.psd`, and `.psb` for big ones).
//!
//! After its layers, such a file keeps the finished picture, all layers put
//! together, for programs like this one.  Only that is read, row by row and
//! averaged down to about the size wanted: the layers before it can be
//! gigabytes.  Someone may have told Photoshop to leave it out ("Maximize
//! compatibility"); the small preview is shown then.

use std::io::{self, BufReader, Read, Seek, SeekFrom};

use flate2::bufread::ZlibDecoder;

use super::color;
use super::still::{Pixels, Result, Still, check_alloc, decode_jpeg, err, fit, resize};

/// Colour modes, by their number in the file.
const INDEXED: u16 = 2;
const RGB: u16 = 3;
const CMYK: u16 = 4;
const MULTICHANNEL: u16 = 7;
const LAB: u16 = 9;

/// Squares averaged into one pixel are this wide at most: their samples add
/// up in 32 bits.
const MAX_STEP: u32 = 2048;

struct Header {
    /// A `.psb`, which has wider length fields.
    big: bool,
    channels: usize,
    width: u32,
    height: u32,
    /// Bits per sample: 1, 8, 16 or 32.
    depth: u16,
    mode: u16,
}

/// What the image resources say about the finished picture.
struct Resources {
    icc: Option<Vec<u8>>,
    /// The small preview, a JPEG.
    preview: Option<Vec<u8>>,
    /// The file has the finished picture: else its place is taken by a
    /// blank one.
    finished: bool,
    /// The palette entry that is see-through.
    clear: Option<u16>,
}

struct Input<R>(R);

impl<R: Read + Seek> Input<R> {
    fn bytes<const N: usize>(&mut self) -> io::Result<[u8; N]> {
        let mut b = [0; N];
        self.0.read_exact(&mut b)?;
        Ok(b)
    }

    fn u16(&mut self) -> io::Result<u16> {
        self.bytes().map(u16::from_be_bytes)
    }

    fn u32(&mut self) -> io::Result<u32> {
        self.bytes().map(u32::from_be_bytes)
    }

    /// A length: eight bytes if `wide`, else four.
    fn len(&mut self, wide: bool) -> io::Result<u64> {
        if wide { self.bytes().map(u64::from_be_bytes) } else { self.u32().map(u64::from) }
    }

    fn at(&mut self) -> io::Result<u64> {
        self.0.stream_position()
    }

    fn go(&mut self, to: u64) -> io::Result<()> {
        self.0.seek(SeekFrom::Start(to)).map(drop)
    }

    /// `len` bytes; fewer if the file ends first.
    fn block(&mut self, len: u64) -> io::Result<Vec<u8>> {
        let mut data = Vec::new();
        self.0.by_ref().take(len).read_to_end(&mut data)?;
        Ok(data)
    }
}

pub fn decode(file: impl Read + Seek, bound: Option<(u32, u32)>) -> Result<Still> {
    let mut r = Input(BufReader::with_capacity(1 << 16, file));
    let head = header(&mut r).map_err(err)?.ok_or_else(|| err("not a Photoshop file"))?;
    let table = r.u32().map_err(err)?;
    let palette = r.block(table.into()).map_err(err)?;
    let res = resources(&mut r).map_err(err)?;
    let full_size = (head.width, head.height);
    let preview = |jpeg: &Vec<u8>| Ok(Still { full_size, ..decode_jpeg(jpeg, bound)? });
    if !res.finished
        && let Some(Ok(still)) = res.preview.as_ref().map(preview)
    {
        return Ok(still);
    }
    finished(&mut r, &head, &palette, &res, bound)
        .and_then(|px| Ok(Still::new(resize(px, bound)?, full_size)))
        // Damaged or cut short: its preview comes early in the file.
        .or_else(|e| res.preview.as_ref().map_or(Err(e), preview))
}

/// `None` if this is something else.
fn header(r: &mut Input<impl Read + Seek>) -> io::Result<Option<Header>> {
    let magic: [u8; 4] = r.bytes()?;
    let version = r.u16()?;
    r.bytes::<6>()?;
    let channels = usize::from(r.u16()?);
    let (height, width) = (r.u32()?, r.u32()?);
    let (depth, mode) = (r.u16()?, r.u16()?);
    let sound = &magic == b"8BPS"
        && matches!(version, 1 | 2)
        && (1..=56).contains(&channels)
        && [width, height].iter().all(|side| (1..=300_000).contains(side))
        && matches!(depth, 1 | 8 | 16 | 32);
    Ok(sound.then_some(Header { big: version == 2, channels, width, height, depth, mode }))
}

fn resources(r: &mut Input<impl Read + Seek>) -> io::Result<Resources> {
    let mut res = Resources { icc: None, preview: None, finished: true, clear: None };
    let len = r.u32()?;
    let end = r.at()? + u64::from(len);
    while r.at()? + 12 <= end {
        r.bytes::<4>()?;
        let id = r.u16()?;
        // A name, with its length before it, padded to an even size.
        let [name] = r.bytes()?;
        r.block(u64::from(name | 1))?;
        let len = u64::from(r.u32()?);
        let next = r.at()? + len.next_multiple_of(2);
        match id {
            1036 => res.preview = r.block(len)?.get(28..).map(<[u8]>::to_vec),
            1039 => res.icc = Some(r.block(len)?),
            1047 => res.clear = Some(r.u16()?),
            1057 => res.finished = r.bytes::<5>()?[4] != 0,
            _ => {}
        }
        r.go(next)?;
    }
    r.go(end)?;
    Ok(res)
}

/// Whether the finished picture is see-through in places: its first channel
/// after the colours says where.  Else that is a selection someone saved.
/// Reads the start of the layers section, which ends at `end`.
fn see_through(r: &mut Input<impl Read + Seek>, big: bool, end: u64) -> io::Result<bool> {
    // The number of layers, negative if it is.
    let negative = |r: &mut Input<_>| r.u16().map(|n| n >= 0x8000);
    let len = r.len(big)?;
    let next = r.at()? + len;
    if len > 0 && negative(r)? {
        return Ok(true);
    }
    r.go(next)?;
    let mask = r.u32()?;
    let mut next = r.at()? + u64::from(mask);
    // Files of 16 and 32 bits keep their layers further on.
    while next + 12 <= end {
        r.go(next)?;
        r.bytes::<4>()?;
        let key: [u8; 4] = r.bytes()?;
        let wide = big
            && matches!(
                &key,
                b"LMsk"
                    | b"Lr16"
                    | b"Lr32"
                    | b"Layr"
                    | b"Mt16"
                    | b"Mt32"
                    | b"Mtrn"
                    | b"Alph"
                    | b"FMsk"
                    | b"lnk2"
                    | b"FEid"
                    | b"FXid"
                    | b"PxSD"
            );
        let len = r.len(wide)?;
        next = r.at()? + len.next_multiple_of(4);
        if matches!(&key, b"Mtrn" | b"Mt16" | b"Mt32") || (matches!(&key, b"Lr16" | b"Lr32" | b"Layr") && len > 0 && negative(r)?) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The finished picture, in sRGB, averaged down by a whole number to no less
/// than twice the size that fits `bound`.
fn finished(
    r: &mut Input<BufReader<impl Read + Seek>>,
    head: &Header,
    palette: &[u8],
    res: &Resources,
    bound: Option<(u32, u32)>,
) -> Result<Pixels> {
    let len = r.len(head.big).map_err(err)?;
    let end = r.at().map_err(err)? + len;
    let clear = len > 0 && see_through(r, head.big, end).unwrap_or(false);
    r.go(end).map_err(err)?;

    let colors = match head.mode {
        RGB | LAB => 3,
        CMYK => 4,
        // Inks, of which the first four are nearly always CMYK.
        MULTICHANNEL if head.channels >= 3 => head.channels.min(4),
        // Greys, a palette, or a duotone, shown as the greys it is made of.
        _ => 1,
    };
    // Fewer channels than its mode has: a grey picture, whatever it says.
    let colors = if head.channels < colors { 1 } else { colors };
    let planes = colors + usize::from(clear && head.channels > colors);
    // Palette entries have no average.
    let step = match bound {
        Some(bound) if head.mode != INDEXED => (head.width / (2 * fit((head.width, head.height), bound, false).0)).clamp(1, MAX_STEP),
        _ => 1,
    };
    let size = (head.width.div_ceil(step), head.height.div_ceil(step));
    check_alloc(u64::from(size.0) * u64::from(size.1) * planes.max(3) as u64, (head.width, head.height))?;
    let mut data = read_planes(r, head, colors, planes, step, size)?;

    if head.mode == INDEXED {
        let entries = palette.len() / 3;
        let at = |i: u8, c: usize| palette.get(usize::from(i) + c * entries).copied().unwrap_or(0);
        let alpha = |i: u8| if res.clear == Some(u16::from(i)) { 0 } else { 255 };
        let data = data.iter().step_by(planes).flat_map(|&i| [at(i, 0), at(i, 1), at(i, 2), alpha(i)]).collect();
        return Ok(Pixels { width: size.0, height: size.1, channels: 4, data });
    }
    let alpha = (planes > colors).then(|| split_alpha(&mut data, colors, head.mode));
    let data = match (head.mode, colors) {
        (_, 1) => data,
        (LAB, _) => color::lab_to_srgb(&data),
        // Stored as 255 for no ink.
        (CMYK | MULTICHANNEL, _) => {
            let inks: Vec<u8> = data.iter().map(|v| 255 - v).collect();
            let icc = res.icc.as_ref().and_then(|icc| color::to_srgb(icc, colors, &inks));
            let mixed = |c: &[u8]| {
                let black = c.get(3).map_or(255, |&k| u16::from(k));
                [c[0], c[1], c[2]].map(|v| (u16::from(v) * black / 255) as u8)
            };
            icc.unwrap_or_else(|| data.chunks_exact(colors).flat_map(mixed).collect())
        }
        // 32-bit files are in linear light, and already converted.
        _ => res.icc.as_ref().filter(|_| head.depth < 32).and_then(|icc| color::to_srgb(icc, 3, &data)).unwrap_or(data),
    };
    let Some(alpha) = alpha else {
        return Ok(Pixels { width: size.0, height: size.1, channels: if colors == 1 { 1 } else { 3 }, data });
    };
    let data = match colors {
        1 => data.iter().zip(alpha).flat_map(|(&v, a)| [v, v, v, a]).collect(),
        _ => data.as_chunks::<3>().0.iter().zip(alpha).flat_map(|(&[r, g, b], a)| [r, g, b, a]).collect(),
    };
    Ok(Pixels { width: size.0, height: size.1, channels: 4, data })
}

/// Take the alpha channel out of `data`, and the white it was put on out of
/// the `colors` channels that stay.
fn split_alpha(data: &mut Vec<u8>, colors: usize, mode: u16) -> Vec<u8> {
    let planes = colors + 1;
    let alpha: Vec<u8> = data.iter().skip(colors).step_by(planes).copied().collect();
    for (px, &a) in alpha.iter().enumerate() {
        for c in 0..colors {
            let v = i32::from(data[px * planes + c]);
            let white = if mode == LAB && c > 0 { 128 } else { 255 };
            let a = i32::from(a);
            data[px * colors + c] = if a == 0 { white as u8 } else { (white + (v - white) * 255 / a).clamp(0, 255) as u8 };
        }
    }
    data.truncate(alpha.len() * colors);
    alpha
}

/// The first `planes` channels, side by side: `colors` ones and the alpha
/// channel, if any.  Each sample is the average of a square of `step`
/// pixels.  The file has them one after another.
fn read_planes(
    r: &mut Input<BufReader<impl Read + Seek>>,
    head: &Header,
    colors: usize,
    planes: usize,
    step: u32,
    size: (u32, u32),
) -> Result<Vec<u8>> {
    let (width, height, step) = (head.width as usize, head.height as usize, step as usize);
    let cols = size.0 as usize;
    let mut rows = Rows::new(&mut r.0, head).map_err(err)?;
    let mut data = vec![0; cols * size.1 as usize * planes];
    let mut samples = vec![0u8; width];
    let mut sums = vec![0u32; cols];
    for plane in 0..planes {
        for y in 0..height {
            rows.next(&mut samples, plane < colors).map_err(err)?;
            let row = &mut data[y / step * cols * planes..][..cols * planes];
            let out = row.iter_mut().skip(plane).step_by(planes);
            if step == 1 {
                out.zip(&samples).for_each(|(o, &v)| *o = v);
                continue;
            }
            for (sum, px) in sums.iter_mut().zip(samples.chunks(step)) {
                *sum += px.iter().map(|&v| u32::from(v)).sum::<u32>();
            }
            let high = y % step + 1;
            if high == step || y + 1 == height {
                for (x, (o, sum)) in out.zip(&mut sums).enumerate() {
                    let area = (step.min(width - x * step) * high) as u32;
                    *o = ((*sum + area / 2) / area) as u8;
                    *sum = 0;
                }
            }
        }
    }
    Ok(data)
}

/// The rows of every channel in turn.
struct Rows<'a, R: Read> {
    source: Source<'a, BufReader<R>>,
    depth: u16,
    /// A row as it is in the file, unpacked.
    row: Vec<u8>,
}

enum Source<'a, R> {
    Plain(&'a mut R),
    /// PackBits: a list of the rows' lengths comes first.
    Packed(&'a mut R, std::vec::IntoIter<u32>),
    /// Deflate; `true` if each sample is stored as the step from the last.
    Zipped(ZlibDecoder<&'a mut R>, bool),
}

impl<'a, R: Read + Seek> Rows<'a, R> {
    fn new(file: &'a mut BufReader<R>, head: &Header) -> io::Result<Rows<'a, R>> {
        let mut r = Input(file);
        let source = match r.u16()? {
            0 => Source::Plain(r.0),
            1 => {
                let width = if head.big { 4 } else { 2 };
                let list = r.block(head.channels as u64 * u64::from(head.height) * width)?;
                let len = |b: &[u8]| b.iter().fold(0, |n, &b| n << 8 | u32::from(b));
                Source::Packed(r.0, list.chunks_exact(width as usize).map(len).collect::<Vec<_>>().into_iter())
            }
            packing @ (2 | 3) => Source::Zipped(ZlibDecoder::new(r.0), packing == 3),
            other => return Err(io::Error::other(format!("packed in an unknown way ({other})"))),
        };
        let row = vec![0; (head.width as usize * usize::from(head.depth)).div_ceil(8)];
        Ok(Rows { source, depth: head.depth, row })
    }

    /// The next row as bytes.  32-bit colours are in linear `light`; an
    /// alpha channel is not.
    fn next(&mut self, samples: &mut [u8], light: bool) -> io::Result<()> {
        let row = &mut self.row;
        match &mut self.source {
            Source::Plain(r) => r.read_exact(row)?,
            Source::Packed(r, lens) => {
                let len = lens.next().ok_or(io::ErrorKind::UnexpectedEof)?;
                let packed = Input(r).block(len.into())?;
                if packed.len() < len as usize {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                unpack(&packed, row);
            }
            Source::Zipped(r, steps) => {
                r.read_exact(row)?;
                if *steps {
                    add_up(row, self.depth);
                }
            }
        }
        match self.depth {
            1 => samples.iter_mut().enumerate().for_each(|(x, v)| *v = if row[x / 8] << (x % 8) & 0x80 != 0 { 0 } else { 255 }),
            8 => samples.copy_from_slice(row),
            16 => samples
                .iter_mut()
                .zip(row.as_chunks::<2>().0)
                .for_each(|(v, b)| *v = ((u32::from(u16::from_be_bytes(*b)) * 255 + 32767) / 65535) as u8),
            _ => samples.iter_mut().zip(row.as_chunks::<4>().0).for_each(|(v, b)| {
                let f = f32::from_be_bytes(*b);
                *v = if light { color::from_linear(f) } else { (f * 255.0).round() as u8 };
            }),
        }
        Ok(())
    }
}

/// Undo PackBits.  What a damaged row does not fill stays black.
fn unpack(mut packed: &[u8], mut row: &mut [u8]) {
    while let Some((&n, rest)) = packed.split_first() {
        packed = rest;
        let len;
        if n < 128 {
            len = (usize::from(n) + 1).min(packed.len()).min(row.len());
            row[..len].copy_from_slice(&packed[..len]);
            packed = &packed[len..];
        } else if n > 128
            && let Some((&v, rest)) = packed.split_first()
        {
            packed = rest;
            len = (257 - usize::from(n)).min(row.len());
            row[..len].fill(v);
        } else {
            continue;
        }
        row = &mut row[len..];
    }
    row.fill(0);
}

/// Undo storing each sample as the step from the one before it.
fn add_up(row: &mut [u8], depth: u16) {
    if depth == 16 {
        let mut last = 0u16;
        for b in row.as_chunks_mut::<2>().0 {
            last = last.wrapping_add(u16::from_be_bytes(*b));
            *b = last.to_be_bytes();
        }
        return;
    }
    let mut last = 0u8;
    for b in row.iter_mut() {
        last = last.wrapping_add(*b);
        *b = last;
    }
    // 32-bit samples are also taken apart: the first bytes of all of them,
    // then the second bytes, and so on.
    if depth == 32 {
        let apart = row.to_vec();
        let width = row.len() / 4;
        for (i, b) in row.iter_mut().enumerate() {
            *b = apart[i % 4 * width + i / 4];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write};

    /// A Photoshop file to write.
    struct Sample {
        big: bool,
        mode: u16,
        depth: u16,
        size: (u32, u32),
        /// Each channel's samples as stored.
        planes: Vec<Vec<u8>>,
        packing: u16,
        palette: Vec<u8>,
        resources: Vec<(u16, Vec<u8>)>,
        /// The number of layers it claims, negative if the picture has
        /// transparency, and the block of 16-bit files it is in, if any.
        layers: (i16, Option<&'static [u8; 4]>),
    }

    impl Default for Sample {
        fn default() -> Sample {
            Sample {
                big: false,
                mode: RGB,
                depth: 8,
                size: (4, 2),
                planes: vec![],
                packing: 0,
                palette: vec![],
                resources: vec![],
                layers: (1, None),
            }
        }
    }

    impl Sample {
        fn write(&self) -> Vec<u8> {
            let mut f = b"8BPS".to_vec();
            let long = |n: usize| if self.big { (n as u64).to_be_bytes().to_vec() } else { (n as u32).to_be_bytes().to_vec() };
            let short = |n: usize| (n as u32).to_be_bytes();
            f.extend([0, if self.big { 2 } else { 1 }, 0, 0, 0, 0, 0, 0, 0, self.planes.len() as u8]);
            f.extend(self.size.1.to_be_bytes());
            f.extend(self.size.0.to_be_bytes());
            f.extend(self.depth.to_be_bytes());
            f.extend(self.mode.to_be_bytes());
            f.extend(short(self.palette.len()));
            f.extend(&self.palette);
            let mut res = Vec::new();
            for (id, data) in &self.resources {
                res.extend(b"8BIM");
                res.extend(id.to_be_bytes());
                res.extend(b"\x03abc"); // a name
                res.extend(short(data.len()));
                res.extend(data);
                res.resize(res.len().next_multiple_of(2), 0);
            }
            f.extend(short(res.len()));
            f.extend(res);
            let count = [&self.layers.0.to_be_bytes()[..], &[7; 6]].concat(); // and some layers
            let layers = match self.layers.1 {
                None => [&long(count.len())[..], &count, &short(0)].concat(),
                Some(key) => {
                    [&long(0)[..], &short(2), &[0; 2], b"8BIMabcd", &short(1), &[0; 4], b"8BIM", key, &long(count.len()), &count].concat()
                }
            };
            f.extend(long(layers.len()));
            f.extend(layers);
            f.extend(self.packing.to_be_bytes());
            f.extend(self.pack());
            f
        }

        fn pack(&self) -> Vec<u8> {
            let row = (self.size.0 as usize * usize::from(self.depth)).div_ceil(8);
            let rows = || self.planes.iter().flat_map(|p| p.chunks(row));
            match self.packing {
                0 => self.planes.concat(),
                1 => {
                    // The first byte repeated as often as it is, the rest
                    // as it comes, with a no-op between.
                    let packed: Vec<Vec<u8>> = rows()
                        .map(|r| {
                            let same = r.iter().take_while(|&&b| b == r[0]).count();
                            let mut out = if same > 1 { vec![(257 - same) as u8, r[0], 128] } else { vec![0, r[0]] };
                            if same < r.len() {
                                out.push((r.len() - same - 1) as u8);
                                out.extend(&r[same..]);
                            }
                            out
                        })
                        .collect();
                    let mut out = Vec::new();
                    for p in &packed {
                        out.extend(&(p.len() as u32).to_be_bytes()[if self.big { 0 } else { 2 }..]);
                    }
                    out.extend(packed.concat());
                    out
                }
                _ => {
                    let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
                    for r in rows() {
                        z.write_all(&if self.packing == 3 { steps(r, self.depth) } else { r.to_vec() }).unwrap();
                    }
                    z.finish().unwrap()
                }
            }
        }

        fn decode(&self, bound: Option<(u32, u32)>) -> Pixels {
            decode(Cursor::new(self.write()), bound).unwrap().pixels
        }
    }

    /// The opposite of `add_up`.
    fn steps(row: &[u8], depth: u16) -> Vec<u8> {
        if depth == 16 {
            let v: Vec<u16> = row.chunks(2).map(|b| u16::from_be_bytes([b[0], b[1]])).collect();
            return (0..v.len()).flat_map(|i| v[i].wrapping_sub(if i > 0 { v[i - 1] } else { 0 }).to_be_bytes()).collect();
        }
        let row: Vec<u8> = if depth == 32 { (0..4).flat_map(|b| row.iter().skip(b).step_by(4).copied()).collect() } else { row.to_vec() };
        (0..row.len()).map(|i| row[i].wrapping_sub(if i > 0 { row[i - 1] } else { 0 })).collect()
    }

    /// Red, green and blue of a 4x2 picture, and its pixels.
    fn picture() -> (Vec<Vec<u8>>, Vec<u8>) {
        let planes = vec![vec![9, 9, 9, 9, 1, 2, 3, 4], vec![50, 50, 60, 70, 80, 80, 80, 90], vec![200, 100, 200, 100, 0, 0, 0, 255]];
        let data = (0..8).flat_map(|i| [planes[0][i], planes[1][i], planes[2][i]]).collect();
        (planes, data)
    }

    #[test]
    fn every_depth_and_packing() {
        let (planes, want) = picture();
        for packing in 0..4 {
            for big in [false, true] {
                let s = Sample { big, packing, planes: planes.clone(), ..Sample::default() };
                assert_eq!(s.decode(None).data, want, "8-bit, packing {packing}, big {big}");
                let wide = planes.iter().map(|p| p.iter().flat_map(|&v| (u16::from(v) * 257).to_be_bytes()).collect()).collect();
                let s = Sample { depth: 16, planes: wide, layers: (2, Some(b"Lr16")), ..s };
                assert_eq!(s.decode(None).data, want, "16-bit, packing {packing}, big {big}");
                let light = planes.iter().map(|p| p.iter().flat_map(|&v| (f32::from(v) / 510.0).to_be_bytes()).collect()).collect();
                let got = Sample { depth: 32, planes: light, layers: (2, Some(b"Lr32")), ..s }.decode(None);
                let light: Vec<u8> = want.iter().map(|&v| color::from_linear(f32::from(v) / 510.0)).collect();
                assert_eq!(got.data, light, "32-bit, packing {packing}, big {big}");
            }
        }
    }

    #[test]
    fn averaged_down_with_its_edges() {
        // 5x3 pixels in squares of 2: the last column and row are half ones.
        let plane = vec![0, 10, 20, 30, 40, 10, 20, 30, 40, 50, 100, 110, 120, 130, 140];
        let head = Header { big: false, channels: 1, width: 5, height: 3, depth: 8, mode: 1 };
        let mut file = Input(BufReader::new(Cursor::new([&[0, 0][..], &plane].concat())));
        assert_eq!(read_planes(&mut file, &head, 1, 1, 2, (3, 2)).unwrap(), [10, 30, 45, 105, 125, 140]);
        // Its full size is known all the same.
        let s = Sample { mode: 1, size: (400, 200), planes: vec![vec![77; 80_000]], ..Sample::default() };
        let still = decode(Cursor::new(s.write()), Some((50, 50))).unwrap();
        assert_eq!((still.full_size, still.pixels.width, still.pixels.height), ((400, 200), 50, 25));
        assert!(still.pixels.data.iter().all(|&v| v == 77));
    }

    #[test]
    fn colour_modes() {
        let of =
            |mode, planes: &[u8]| Sample { mode, size: (1, 1), planes: planes.iter().map(|&v| vec![v]).collect(), ..Sample::default() };
        // Half a cyan and a fifth black, without a profile.
        assert_eq!(of(CMYK, &[127, 255, 255, 204]).decode(None).data, [101, 204, 204]);
        assert_eq!(of(1, &[42]).decode(None).data, [42]);
        // A duotone, as its greys.
        assert_eq!(of(8, &[42]).decode(None).data, [42]);
        let lab = of(LAB, &[255, 128, 128]).decode(None);
        assert!(lab.channels == 3 && lab.data.iter().all(|&v| v > 250), "{:?}", lab.data);
        let palette: Vec<u8> = [[1u8, 2, 3], [11, 12, 13], [21, 22, 23]].concat();
        let index = Sample { palette, resources: vec![(1047, vec![0, 1])], ..of(INDEXED, &[2]) };
        assert_eq!(index.decode(None).data, [3, 13, 23, 255]);
        let clear = Sample { planes: vec![vec![1]], ..index };
        assert_eq!(clear.decode(None).data, [2, 12, 22, 0]);
        // Bits: 1 is black.
        let bits = Sample { mode: 0, depth: 1, size: (10, 1), planes: vec![vec![0b1010_0000, 0b0100_0000]], ..Sample::default() };
        assert_eq!(bits.decode(None).data, [0, 255, 0, 255, 255, 255, 255, 255, 255, 0]);
        // An embedded profile counts: this red is redder than sRGB's.
        let p3 = moxcms::ColorProfile::new_display_p3().encode().unwrap();
        let red = Sample { resources: vec![(1039, p3)], ..of(RGB, &[200, 30, 30]) }.decode(None);
        assert!(red.data[0] > 205 && red.data[1] < 30, "{:?}", red.data);
    }

    #[test]
    fn transparency_is_told_from_a_saved_selection() {
        let (mut planes, opaque) = picture();
        planes.push(vec![0, 51, 255, 255, 255, 255, 255, 255]);
        let selection = Sample { planes, ..Sample::default() };
        assert_eq!(selection.decode(None).data, opaque);
        for layers in [(-1, None), (-3, Some(b"Lr16")), (0, Some(b"Mt16"))] {
            let px = Sample { planes: selection.planes.clone(), layers, ..Sample::default() }.decode(None);
            assert_eq!(px.channels, 4);
            // A fifth of black (and less than nothing) on white; then as is.
            assert_eq!(px.data[..12], [255, 255, 255, 0, 0, 0, 0, 51, 9, 60, 200, 255]);
        }
    }

    #[test]
    fn a_file_without_its_finished_picture_shows_its_preview() {
        let mut jpeg = vec![0; 28];
        image::codecs::jpeg::JpegEncoder::new(&mut jpeg).encode_image(&image::RgbImage::from_pixel(8, 4, image::Rgb([200, 0, 0]))).unwrap();
        let blank =
            Sample { planes: vec![vec![255; 8]; 3], resources: vec![(1036, jpeg), (1057, vec![0, 0, 0, 1, 0])], ..Sample::default() };
        let still = decode(Cursor::new(blank.write()), None).unwrap();
        assert_eq!((still.full_size, still.pixels.width), ((4, 2), 8));
        assert!(still.pixels.data[0] > 190 && still.pixels.data[1] < 20);
        // One cut short does too, if its preview is there.
        let mut whole = blank.write();
        let flag = whole.windows(6).position(|w| w == [0, 0, 0, 5, 0, 0]).unwrap() + 8;
        whole[flag] = 1;
        assert_eq!(decode(Cursor::new(&whole), None).unwrap().pixels.width, 4);
        whole.truncate(whole.len() - 1);
        assert_eq!(decode(Cursor::new(&whole), None).unwrap().pixels.width, 8);
        whole.truncate(100);
        assert!(decode(Cursor::new(&whole), None).is_err());
    }

    #[test]
    fn damaged_files_fail() {
        let whole = Sample { planes: picture().0, packing: 1, ..Sample::default() }.write();
        for cut in 0..whole.len() {
            assert!(decode(Cursor::new(&whole[..cut]), None).is_err(), "cut at {cut}");
        }
        assert!(decode(Cursor::new(b"\x89PNG\r\n\x1a\n and more than thirty bytes"), None).is_err());
        // 300000x300000, of which there is nothing.
        let mut huge = whole;
        huge[14..22].copy_from_slice(&[0, 4, 0x93, 0xE0, 0, 4, 0x93, 0xE0]);
        assert!(decode(Cursor::new(&huge), None).is_err_and(|e| e.0.contains("too large")));
        assert!(decode(Cursor::new(&huge), Some((1920, 1080))).is_err());
    }
}
