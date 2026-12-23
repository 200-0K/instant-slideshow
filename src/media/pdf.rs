//! PDF files, one page at a time.  Illustrator's files are PDFs too, unless
//! someone turned that off.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::SystemTime;

use hayro::hayro_interpret::InterpreterSettings;
use hayro::hayro_interpret::font::{FallbackFontQuery, FontData, FontQuery};
use hayro::hayro_interpret::hayro_cmap::CidFamily;
use hayro::hayro_syntax::{DecryptionError, LoadPdfError, Pdf};
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::{PixmapSettings, RenderCache, RenderSettings, render};
use resvg::usvg::fontdb;
use skrifa::{FontRef, MetadataProvider};

use super::still::{Pixels, Result, Still, check_alloc, drawn_size, err};

/// Sizes in a PDF are in points, 72 to the inch.  Its full size in pixels,
/// which it has none of its own, is that of a good scan.
const DPI: f32 = 200.0;

/// Draw page `page` (from 0; the last one if there are fewer) to fit
/// `bound`.
pub fn decode(path: &Path, page: u32, bound: Option<(u32, u32)>) -> Result<Still> {
    let pdf = open(path)?;
    let pages = pdf.pages().len() as u32;
    let page = pdf.pages().get(page.min(pages.saturating_sub(1)) as usize).ok_or_else(|| err("it has no pages"))?;
    let (width, height) = page.render_dimensions();
    let full = |side: f32| (side * DPI / 72.0).ceil().clamp(1.0, 60_000.0) as u32;
    let full_size = (full(width), full(height));
    let (w, h) = drawn_size(full_size, bound);
    // A little more, as the renderer rounds down.
    let scale = |px: u32, side: f32| (px as f32 + 0.01) / side;
    let size = PixmapSettings { x_scale: scale(w, width), y_scale: scale(h, height), bg_color: WHITE };
    let settings = InterpreterSettings { font_resolver: Arc::new(font), ..InterpreterSettings::default() };
    let drawn = render(page, &RenderCache::new(), &settings, &RenderSettings::default(), &size);
    let data = drawn.data().iter().flat_map(|p| [p.r, p.g, p.b]).collect();
    let pixels = Pixels { width: drawn.width().into(), height: drawn.height().into(), channels: 3, data };
    Ok(Still { pixels, full_size, pages })
}

/// How many pages the file has.
pub fn pages(path: &Path) -> Result<u32> {
    Ok(open(path)?.pages().len() as u32)
}

/// A PDF kept open, with what tells whether its file has changed since.
struct Kept {
    path: PathBuf,
    changed: (u64, Option<SystemTime>),
    pdf: Arc<Pdf>,
}

/// The PDF opened last.  Its pages follow one another, and a big one on a
/// slow drive must not be read again for each.
static KEPT: Mutex<Option<Kept>> = Mutex::new(None);

/// Let go of the PDF kept open: none is about to be shown.  Never waits:
/// one being opened now is let go of the next time.
pub fn let_go() {
    if let Ok(mut kept) = KEPT.try_lock() {
        *kept = None;
    }
}

fn open(path: &Path) -> Result<Arc<Pdf>> {
    let meta = std::fs::metadata(path).map_err(err)?;
    let changed = (meta.len(), meta.modified().ok());
    // Held while reading: the next page is often asked for meanwhile.
    let mut kept = KEPT.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(k) = kept.as_ref().filter(|k| k.path == path && k.changed == changed) {
        return Ok(k.pdf.clone());
    }
    *kept = None;
    check_alloc(meta.len(), (0, 0)).map_err(|_| err("the file is too large"))?;
    let data = std::fs::read(path).map_err(err)?;
    let pdf = Arc::new(Pdf::new(data).map_err(|e| match e {
        LoadPdfError::Decryption(DecryptionError::PasswordProtected) => err("it needs a password"),
        LoadPdfError::Decryption(_) => err("it is encrypted in a way this app cannot read"),
        LoadPdfError::Invalid => err("not a PDF, or damaged"),
    })?);
    *kept = Some(Kept { path: path.to_owned(), changed, pdf: pdf.clone() });
    Ok(pdf)
}

/// The font for text whose own font is not in the file: the installed one
/// of that name, one for its script, or a lookalike that comes with the app.
fn font(query: &FontQuery) -> Option<(FontData, u32)> {
    match query {
        FontQuery::Standard(s) => Some(s.get_font_data()),
        FontQuery::Fallback(f) => installed(f).or_else(|| Some(f.pick_standard_font().get_font_data())),
    }
}

fn installed(f: &FallbackFontQuery) -> Option<(FontData, u32)> {
    /// What tells one missing font from another.
    type Asked = ([Option<String>; 3], Option<char>, bool, bool);
    #[derive(Default)]
    struct Found {
        ids: HashMap<Asked, Option<fontdb::ID>>,
        data: HashMap<fontdb::ID, (FontData, u32)>,
    }
    static FONTS: LazyLock<fontdb::Database> = LazyLock::new(|| {
        let mut db = fontdb::Database::new();
        db.load_system_fonts();
        db
    });
    static FOUND: LazyLock<Mutex<Found>> = LazyLock::new(Mutex::default);

    let script = f.character_collection.as_ref().and_then(|c| script(&c.family));
    let names = [&f.post_script_name, &f.font_name, &f.font_family].map(Clone::clone);
    // Each page asks for its fonts again.
    let mut found = FOUND.lock().unwrap_or_else(PoisonError::into_inner);
    let asked = (names, script.map(|(letter, _)| letter), f.is_bold, f.is_italic);
    let id = match found.ids.get(&asked) {
        Some(&id) => id,
        None => {
            let id = pick(&FONTS, &asked.0, script, f.is_bold, f.is_italic);
            found.ids.insert(asked, id);
            id
        }
    }?;
    if let Some(font) = found.data.get(&id) {
        return Some(font.clone());
    }
    let font: (FontData, u32) = FONTS.with_face_data(id, |data, index| (Arc::new(data.to_vec()) as FontData, index))?;
    found.data.insert(id, font.clone());
    Some(font)
}

/// The font of one of `names`, or for `script` (see there): one of its
/// families, or whichever has its letters.
fn pick(
    fonts: &fontdb::Database,
    names: &[Option<String>; 3],
    script: Option<(char, &[&str])>,
    bold: bool,
    italic: bool,
) -> Option<fontdb::ID> {
    let own = || names.iter().flatten().find_map(|name| fonts.faces().find(|face| face.post_script_name == *name)).map(|face| face.id);
    let family = |name: &str| {
        fonts.query(&fontdb::Query {
            families: &[fontdb::Family::Name(name)],
            weight: if bold { fontdb::Weight::BOLD } else { fontdb::Weight::NORMAL },
            style: if italic { fontdb::Style::Italic } else { fontdb::Style::Normal },
            ..fontdb::Query::default()
        })
    };
    own().or_else(|| names.iter().flatten().find_map(|name| family(name))).or_else(|| {
        let (letter, families) = script?;
        let has_it = |id: &fontdb::ID| {
            let look = |data: &[u8], index| FontRef::from_index(data, index).is_ok_and(|f| f.charmap().map(letter).is_some());
            fonts.with_face_data(*id, look).unwrap_or(false)
        };
        let usual = families.iter().filter_map(|name| family(name)).find(has_it);
        usual.or_else(|| fonts.faces().map(|face| face.id).find(has_it))
    })
}

/// For the scripts whose fonts PDFs most often leave out: a letter that a
/// font for it must have, and the families that Windows, macOS and Linux
/// have for it.
fn script(family: &CidFamily) -> Option<(char, &'static [&'static str])> {
    Some(match family {
        CidFamily::AdobeJapan1 => {
            ('の', &["Yu Gothic", "Meiryo", "MS Gothic", "Hiragino Sans", "Noto Sans CJK JP", "Noto Sans JP", "IPAGothic"])
        }
        CidFamily::AdobeGB1 => {
            ('测', &["Microsoft YaHei", "SimSun", "PingFang SC", "Noto Sans CJK SC", "Noto Sans SC", "WenQuanYi Zen Hei"])
        }
        CidFamily::AdobeCNS1 => {
            ('測', &["Microsoft JhengHei", "MingLiU", "PingFang TC", "Noto Sans CJK TC", "Noto Sans TC", "WenQuanYi Zen Hei"])
        }
        CidFamily::AdobeKorea1 => {
            ('한', &["Malgun Gothic", "Gulim", "Apple SD Gothic Neo", "Noto Sans CJK KR", "Noto Sans KR", "NanumGothic"])
        }
        _ => return None,
    })
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A PDF of pages of these sizes, each with its left half painted: red,
    /// green, blue, red...
    pub fn document(pages: &[(u32, u32)]) -> Vec<u8> {
        let kids: String = (0..pages.len()).map(|i| format!("{} 0 R ", 3 + 2 * i)).collect();
        let mut objects = vec!["<</Type/Catalog/Pages 2 0 R>>".to_owned(), format!("<</Type/Pages/Kids[{kids}]/Count {}>>", pages.len())];
        for (i, (w, h)) in pages.iter().enumerate() {
            objects.push(format!("<</Type/Page/Parent 2 0 R/MediaBox[0 0 {w} {h}]/Contents {} 0 R>>", 4 + 2 * i));
            let paint = format!("{} rg 0 0 {} {h} re f", ["1 0 0", "0 1 0", "0 0 1"][i % 3], w / 2);
            objects.push(format!("<</Length {}>>stream\n{paint}\nendstream", paint.len()));
        }
        let mut out = "%PDF-1.4\n".to_owned();
        let mut places = String::new();
        for (i, object) in objects.iter().enumerate() {
            places += &format!("{:010} 00000 n \n", out.len());
            out += &format!("{} 0 obj\n{object}\nendobj\n", i + 1);
        }
        let (n, start) = (objects.len() + 1, out.len());
        out += &format!("xref\n0 {n}\n0000000000 65535 f \n{places}trailer\n<</Size {n}/Root 1 0 R>>\nstartxref\n{start}\n%%EOF\n");
        out.into_bytes()
    }

    /// The colours of the left and the right half.
    fn halves(px: &Pixels) -> [[u8; 3]; 2] {
        let at = |x: u32| {
            let i = (px.height / 2 * px.width + x) as usize * 3;
            [px.data[i], px.data[i + 1], px.data[i + 2]]
        };
        [at(px.width / 4), at(px.width * 3 / 4)]
    }

    #[test]
    fn pages_are_drawn_to_fit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.pdf");
        std::fs::write(&path, document(&[(72, 36), (100, 200)])).unwrap();
        assert_eq!(pages(&path).unwrap(), 2);
        let first = decode(&path, 0, Some((640, 640))).unwrap();
        assert_eq!((first.pages, first.full_size), (2, (200, 100)));
        // Drawn larger than its full size, as nothing gets blurred by it.
        assert_eq!((first.pixels.width, first.pixels.height), (640, 320));
        assert_eq!(halves(&first.pixels), [[255, 0, 0], [255; 3]]);
        let full = decode(&path, 0, None).unwrap().pixels;
        assert_eq!((full.width, full.height), (200, 100));
        // Past the end: the last page.
        for page in [1, 2, u32::MAX] {
            let px = decode(&path, page, Some((500, 500))).unwrap().pixels;
            assert_eq!((px.width, px.height, halves(&px)[0]), (250, 500, [0, 255, 0]));
        }
        // Saved again meanwhile: read again.
        std::fs::write(&path, document(&[(50, 50)])).unwrap();
        assert_eq!(pages(&path).unwrap(), 1);
    }

    #[test]
    fn a_missing_font_is_replaced_by_one_with_its_letters() {
        let mut fonts = fontdb::Database::new();
        fonts.load_system_fonts();
        let has = |id, letter: char| {
            fonts.with_face_data(id, |data, index| FontRef::from_index(data, index).unwrap().charmap().map(letter).is_some()).unwrap()
        };
        let missing = [Some("NoSuchFont-Bold".to_owned()), None, Some("No Such Font".to_owned())];
        for family in [CidFamily::AdobeJapan1, CidFamily::AdobeGB1, CidFamily::AdobeCNS1, CidFamily::AdobeKorea1] {
            let (letter, _) = script(&family).unwrap();
            // Whether this computer has one at all.
            let any = fonts.faces().any(|face| has(face.id, letter));
            let picked = pick(&fonts, &missing, script(&family), true, false);
            assert_eq!(picked.map(|id| has(id, letter)), any.then_some(true), "{letter}");
        }
        assert_eq!(pick(&fonts, &missing, None, false, false), None);
        // The font itself, when it is installed.
        if let Some(face) = fonts.faces().last() {
            let names = [Some(face.post_script_name.clone()), None, None];
            let picked = pick(&fonts, &names, None, false, false).and_then(|id| fonts.face(id));
            assert_eq!(picked.map(|f| &f.post_script_name), Some(&face.post_script_name));
        }
    }

    #[test]
    fn what_cannot_be_shown_says_why() {
        let why = |path: &Path| decode(path, 0, None).err().map(|e| e.0).unwrap_or_default();
        assert_eq!(why(Path::new("tests/fixtures/locked.pdf")), "it needs a password");
        let dir = tempfile::tempdir().unwrap();
        for (name, data) in [("cut.pdf", &document(&[(9, 9)])[..60]), ("no.ai", b"%!PS-Adobe-3.0"), ("empty.pdf", b"")] {
            let path = dir.path().join(name);
            std::fs::write(&path, data).unwrap();
            assert_eq!(why(&path), "not a PDF, or damaged", "{name}");
        }
        // No size at all, and one no screen has.
        for size in [(0, 0), (4_000_000, 1)] {
            let path = dir.path().join("size.pdf");
            std::fs::write(&path, document(&[size])).unwrap();
            let _ = decode(&path, 0, Some((640, 480)));
        }
    }
}
