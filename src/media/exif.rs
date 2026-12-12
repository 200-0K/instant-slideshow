//! The two EXIF facts a viewer needs from a JPEG: which way up it goes, and
//! the small preview image cameras and phones embed (usually 160x120).
//!
//! Only the APP1 segment at the start of the file is read, so this is cheap
//! enough to run for every image the user scrolls past.

/// EXIF orientation 1-8 (1 = upright) and the embedded thumbnail, if any.
#[derive(Debug, Default, PartialEq)]
pub struct JpegMeta {
    pub orientation: u16,
    pub thumbnail: Option<std::ops::Range<usize>>,
}

/// The marker segments of a JPEG before its image data, as (marker, offset
/// of the body, body).
pub(super) fn segments(jpeg: &[u8]) -> impl Iterator<Item = (u8, usize, &[u8])> {
    let mut pos = if jpeg.starts_with(&[0xFF, 0xD8]) { 2 } else { jpeg.len() };
    std::iter::from_fn(move || {
        while pos + 4 <= jpeg.len() && jpeg[pos] == 0xFF {
            let marker = jpeg[pos + 1];
            if marker == 0xFF {
                pos += 1; // fill byte
                continue;
            }
            if marker == 0xDA || marker == 0xD9 {
                return None; // image data starts
            }
            let len = u16::from_be_bytes([jpeg[pos + 2], jpeg[pos + 3]]) as usize;
            let body = pos + 4;
            // `get`: a damaged length can put the end before the start.
            let seg = jpeg.get(body..(pos + 2 + len).min(jpeg.len())).unwrap_or_default();
            pos += 2 + len;
            return Some((marker, body, seg));
        }
        None
    })
}

/// Locate the EXIF block ("Exif\0\0" + TIFF data) in JPEG bytes.
fn exif_block(jpeg: &[u8]) -> Option<(usize, &[u8])> {
    segments(jpeg).filter(|s| s.0 == 0xE1).find_map(|(_, at, body)| body.strip_prefix(b"Exif\0\0").map(|tiff| (at + 6, tiff)))
}

struct Tiff<'a> {
    data: &'a [u8],
    le: bool,
}

impl Tiff<'_> {
    fn u16(&self, at: usize) -> Option<u16> {
        let b = self.data.get(at..at + 2)?;
        Some(if self.le { u16::from_le_bytes([b[0], b[1]]) } else { u16::from_be_bytes([b[0], b[1]]) })
    }

    fn u32(&self, at: usize) -> Option<u32> {
        let b: [u8; 4] = self.data.get(at..at + 4)?.try_into().ok()?;
        Some(if self.le { u32::from_le_bytes(b) } else { u32::from_be_bytes(b) })
    }

    /// (tag, value) pairs of the IFD at `at` whose value fits in the entry
    /// (SHORT or LONG), plus the offset of the next IFD.
    fn ifd(&self, at: usize) -> Option<(Vec<(u16, u32)>, u32)> {
        let n = self.u16(at)? as usize;
        if n > 512 {
            return None; // corrupt
        }
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            let e = at + 2 + i * 12;
            let (tag, kind) = (self.u16(e)?, self.u16(e + 2)?);
            let value = match kind {
                3 => u32::from(self.u16(e + 8)?),
                4 => self.u32(e + 8)?,
                _ => continue,
            };
            out.push((tag, value));
        }
        Some((out, self.u32(at + 2 + n * 12).unwrap_or(0)))
    }
}

/// Orientation and thumbnail location (as a byte range of `jpeg`).
pub fn read_jpeg_meta(jpeg: &[u8]) -> JpegMeta {
    let mut meta = JpegMeta { orientation: 1, thumbnail: None };
    let Some((base, block)) = exif_block(jpeg) else {
        return meta;
    };
    let le = match block.get(..4) {
        Some(b"II*\0") => true,
        Some(b"MM\0*") => false,
        _ => return meta,
    };
    let tiff = Tiff { data: block, le };
    let Some(ifd0) = tiff.u32(4) else {
        return meta;
    };
    let Some((entries, ifd1)) = tiff.ifd(ifd0 as usize) else {
        return meta;
    };
    if let Some(&(_, o)) = entries.iter().find(|(t, _)| *t == 0x0112)
        && (1..=8).contains(&o)
    {
        meta.orientation = o as u16;
    }
    if ifd1 != 0
        && let Some((entries, _)) = tiff.ifd(ifd1 as usize)
    {
        let get = |tag| entries.iter().find(|(t, _)| *t == tag).map(|&(_, v)| v as usize);
        if let (Some(off), Some(len)) = (get(0x0201), get(0x0202)) {
            let range = base + off..base + off + len;
            if len > 0 && range.end <= jpeg.len() && jpeg.get(range.start..range.start + 2) == Some(&[0xFF, 0xD8]) {
                meta.thumbnail = Some(range);
            }
        }
    }
    meta
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A JPEG header with an EXIF block holding `orientation` and a
    /// thumbnail of `thumb` bytes.
    pub(crate) fn fake_jpeg(orientation: u16, thumb: &[u8]) -> Vec<u8> {
        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II*\0");
        tiff.extend_from_slice(&8u32.to_le_bytes());
        // IFD0: one entry (orientation), next IFD at 26.
        tiff.extend_from_slice(&1u16.to_le_bytes());
        tiff.extend_from_slice(&0x0112u16.to_le_bytes());
        tiff.extend_from_slice(&3u16.to_le_bytes());
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&u32::from(orientation).to_le_bytes());
        tiff.extend_from_slice(&26u32.to_le_bytes());
        // IFD1 at 26: thumbnail offset/length, data right after (at 56).
        tiff.extend_from_slice(&2u16.to_le_bytes());
        for (tag, v) in [(0x0201u16, 56u32), (0x0202, thumb.len() as u32)] {
            tiff.extend_from_slice(&tag.to_le_bytes());
            tiff.extend_from_slice(&4u16.to_le_bytes());
            tiff.extend_from_slice(&1u32.to_le_bytes());
            tiff.extend_from_slice(&v.to_le_bytes());
        }
        tiff.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(tiff.len(), 56);
        tiff.extend_from_slice(thumb);
        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE1];
        jpeg.extend_from_slice(&((tiff.len() + 8) as u16).to_be_bytes());
        jpeg.extend_from_slice(b"Exif\0\0");
        jpeg.extend_from_slice(&tiff);
        jpeg.extend_from_slice(&[0xFF, 0xD9]);
        jpeg
    }

    /// Just the APP1 segment (no SOI/EOI), to splice into a real JPEG.
    pub(crate) fn fake_jpeg_app1(orientation: u16) -> Vec<u8> {
        let j = fake_jpeg(orientation, &[]);
        j[2..j.len() - 2].to_vec()
    }

    #[test]
    fn finds_orientation_and_thumbnail() {
        let jpeg = fake_jpeg(6, &[0xFF, 0xD8, 1, 2, 3]);
        let meta = read_jpeg_meta(&jpeg);
        assert_eq!(meta.orientation, 6);
        let r = meta.thumbnail.unwrap();
        assert_eq!(&jpeg[r], &[0xFF, 0xD8, 1, 2, 3]);
    }

    #[test]
    fn tolerates_missing_and_garbage() {
        assert_eq!(read_jpeg_meta(b"not a jpeg").orientation, 1);
        assert_eq!(read_jpeg_meta(&[0xFF, 0xD8, 0xFF, 0xDA, 0, 2]).thumbnail, None);
        let mut jpeg = fake_jpeg(9, &[0xFF, 0xD8]);
        assert_eq!(read_jpeg_meta(&jpeg).orientation, 1);
        jpeg.truncate(40);
        let _ = read_jpeg_meta(&jpeg); // truncated: no panic
    }
}
