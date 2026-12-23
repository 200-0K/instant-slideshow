//! What a file is, judged from its name alone.
//!
//! Scanning never opens files: that is what keeps it fast on huge folders,
//! cheap under antivirus, and safe on cloud drives where opening a file
//! downloads it.  So the extension decides which decoder will get the file;
//! the decoder still verifies the contents and reports a mismatch.

/// Decoder family for a file.  Stored as a `u8` in every collection item.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Format {
    Jpeg,
    Png,
    Gif,
    Webp,
    Bmp,
    Tiff,
    Tga,
    Pcx,
    Ico,
    Qoi,
    Pnm,
    Avif,
    Heic,
    Jxl,
    Svg,
    /// Photoshop.
    Psd,
    /// Krita and OpenRaster.
    Krita,
    /// PDF, and Illustrator: the one format with pages.
    Pdf,
    /// JPEG 2000.
    Jp2,
    /// High dynamic range: OpenEXR and Radiance.
    Hdr,
    /// Rarer formats, which the general decoder tells apart by their
    /// contents.
    Other,
    /// Camera raw: shown through the full-size preview JPEG every raw
    /// format embeds, not by developing the sensor data.
    Raw,
    Video,
}

/// Coarse kind used by the media filter (`1`/`2`/`3`/`0` keys).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Category {
    Image = 0,
    Video = 1,
    /// Animated GIF, WebP and PNG.  Until a file's headers are read (see
    /// `collection::probe`) or it is decoded, GIF and WebP are guessed to
    /// animate and PNG not to, unless named `.apng`.
    Animation = 2,
}

pub const ALL_CATEGORIES: u8 = 0b111;

/// What a filter mask shows, as the filter menu names it.
pub fn filter_label(mask: u8) -> &'static str {
    match mask {
        1 => "Images",
        2 => "Videos",
        4 => "Animations",
        _ => "Everything",
    }
}

/// Every file extension handled, lower case, and its format.  Not `.mod` or
/// `.ts`, though camcorders write them: Go modules, tracker music and
/// TypeScript sources share those names, and telling them apart means opening
/// every such file (see the module comment).
pub const EXTENSIONS: &[(&str, Format)] = &[
    ("jpg", Format::Jpeg),
    ("jpeg", Format::Jpeg),
    ("jpe", Format::Jpeg),
    ("jfif", Format::Jpeg),
    ("png", Format::Png),
    ("apng", Format::Png),
    ("gif", Format::Gif),
    ("webp", Format::Webp),
    ("bmp", Format::Bmp),
    ("dib", Format::Bmp),
    ("tif", Format::Tiff),
    ("tiff", Format::Tiff),
    ("tga", Format::Tga),
    ("pcx", Format::Pcx),
    ("ico", Format::Ico),
    ("qoi", Format::Qoi),
    ("pbm", Format::Pnm),
    ("pgm", Format::Pnm),
    ("ppm", Format::Pnm),
    ("pnm", Format::Pnm),
    ("avif", Format::Avif),
    ("heic", Format::Heic),
    ("heif", Format::Heic),
    ("hif", Format::Heic),
    ("jxl", Format::Jxl),
    ("svg", Format::Svg),
    ("psd", Format::Psd),
    ("psb", Format::Psd),
    ("kra", Format::Krita),
    ("ora", Format::Krita),
    ("pdf", Format::Pdf),
    ("ai", Format::Pdf),
    ("jp2", Format::Jp2),
    ("j2k", Format::Jp2),
    ("j2c", Format::Jp2),
    ("jpc", Format::Jp2),
    ("jpf", Format::Jp2),
    ("jpx", Format::Jp2),
    ("exr", Format::Hdr),
    ("hdr", Format::Hdr),
    ("dds", Format::Other),
    ("icns", Format::Other),
    ("sgi", Format::Other),
    ("xbm", Format::Other),
    ("xpm", Format::Other),
    ("3fr", Format::Raw),
    ("arw", Format::Raw),
    ("cr2", Format::Raw),
    ("cr3", Format::Raw),
    ("crw", Format::Raw),
    ("dcr", Format::Raw),
    ("dng", Format::Raw),
    ("erf", Format::Raw),
    ("iiq", Format::Raw),
    ("kdc", Format::Raw),
    ("mef", Format::Raw),
    ("mos", Format::Raw),
    ("mrw", Format::Raw),
    ("nef", Format::Raw),
    ("nrw", Format::Raw),
    ("orf", Format::Raw),
    ("pef", Format::Raw),
    ("raf", Format::Raw),
    ("rw2", Format::Raw),
    ("rwl", Format::Raw),
    ("sr2", Format::Raw),
    ("srf", Format::Raw),
    ("srw", Format::Raw),
    ("x3f", Format::Raw),
    ("3g2", Format::Video),
    ("3gp", Format::Video),
    ("asf", Format::Video),
    ("avi", Format::Video),
    ("dv", Format::Video),
    ("flv", Format::Video),
    ("m2t", Format::Video),
    ("m2ts", Format::Video),
    ("m4v", Format::Video),
    ("mkv", Format::Video),
    ("mov", Format::Video),
    ("mp4", Format::Video),
    ("mpeg", Format::Video),
    ("mpg", Format::Video),
    ("mts", Format::Video),
    ("ogv", Format::Video),
    ("tod", Format::Video),
    ("vob", Format::Video),
    ("webm", Format::Video),
    ("wmv", Format::Video),
];

impl Format {
    /// The format for a file name, or `None` for files that are not media.
    pub fn from_name(name: &str) -> Option<Format> {
        let ext = name.rsplit_once('.')?.1;
        if ext.len() > 4 || ext.is_empty() {
            return None;
        }
        let mut buf = [0u8; 4];
        for (dst, src) in buf.iter_mut().zip(ext.bytes()) {
            *dst = src.to_ascii_lowercase();
        }
        let ext = std::str::from_utf8(&buf[..ext.len()]).ok()?;
        EXTENSIONS.iter().find(|(e, _)| *e == ext).map(|&(_, f)| f)
    }

    pub fn from_u8(v: u8) -> Format {
        assert!(v <= Format::Video as u8, "invalid format tag {v}");
        // SAFETY: `Format` is `repr(u8)` with contiguous discriminants
        // 0..=Video, and `v` was checked to be in that range.
        unsafe { std::mem::transmute::<u8, Format>(v) }
    }

    pub fn category(self) -> Category {
        match self {
            Format::Video => Category::Video,
            Format::Gif | Format::Webp => Category::Animation,
            _ => Category::Image,
        }
    }

    pub fn is_video(self) -> bool {
        self == Format::Video
    }
}

/// Like `Format::category`, but `.apng` counts as an animation even though
/// it shares the PNG decoder.
pub fn category_of(name: &str, format: Format) -> Category {
    let bytes = name.as_bytes();
    if format == Format::Png && bytes.len() > 5 && bytes[bytes.len() - 5..].eq_ignore_ascii_case(b".apng") {
        Category::Animation
    } else {
        format.category()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_by_extension_case_insensitively() {
        assert_eq!(Format::from_name("IMG_0001.JPG"), Some(Format::Jpeg));
        assert_eq!(Format::from_name("clip.Mp4"), Some(Format::Video));
        assert_eq!(Format::from_name("raw.NEF"), Some(Format::Raw));
        assert_eq!(Format::from_name("IMG_0001.HEIC"), Some(Format::Heic));
        assert_eq!(Format::from_name("DSC00001.HIF"), Some(Format::Heic));
        assert_eq!(Format::from_name("notes.txt"), None);
        assert_eq!(Format::from_name("jpg"), None);
        assert_eq!(Format::from_name("archive.tar.gz"), None);
        assert_eq!(Format::from_name("写真.jpeg"), Some(Format::Jpeg));
    }

    #[test]
    fn dvd_and_camcorder_files_are_videos() {
        for name in ["VTS_01_1.VOB", "MOV001.TOD", "tape01.dv", "hdv01.m2t", "clip.ASF"] {
            assert_eq!(Format::from_name(name), Some(Format::Video), "{name}");
        }
        // Left out on purpose: see `EXTENSIONS`.
        for name in ["MOV001.MOD", "go.mod", "index.ts", "types.d.ts"] {
            assert_eq!(Format::from_name(name), None, "{name}");
        }
    }

    #[test]
    fn categories() {
        assert_eq!(category_of("a.gif", Format::Gif), Category::Animation);
        assert_eq!(category_of("a.APNG", Format::Png), Category::Animation);
        assert_eq!(category_of("a.png", Format::Png), Category::Image);
        assert_eq!(category_of("a.mkv", Format::Video), Category::Video);
        for v in 0..=Format::Video as u8 {
            assert_eq!(Format::from_u8(v) as u8, v);
        }
    }
}
