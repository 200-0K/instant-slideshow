//! Text files listing one media path per line, as produced by `dir /s /b`,
//! `find`, Everything exports and the like.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use super::scan::Feed;
use super::{Msg, Sort, modified_ns};
use crate::media::format::Format;

const CHUNK: usize = 1024;

/// Decode a list file's bytes; `base` is the list's folder.
///
/// UTF-16 is only assumed with a byte-order mark: almost any even-length
/// data "decodes" as UTF-16 without one.  Otherwise each line is UTF-8 if it
/// is valid UTF-8, and in the system's legacy code page if not (see
/// `legacy_for`): lists joined from several sources mix the two, and one
/// stray byte must not garble every other line.  This never fails.
pub fn decode<'a>(data: &'a [u8], base: &Path) -> Cow<'a, str> {
    if let Some((enc, bom_len)) = encoding_rs::Encoding::for_bom(data) {
        return enc.decode_without_bom_handling(&data[bom_len..]).0;
    }
    match std::str::from_utf8(data) {
        Ok(s) => Cow::Borrowed(s),
        Err(_) => Cow::Owned(decode_lines(data, &legacy_for(data, base))),
    }
}

/// Text in a legacy (one code page) encoding.
type Legacy = Box<dyn Fn(&[u8]) -> String>;

fn decode_lines(data: &[u8], legacy: &Legacy) -> String {
    let mut out = String::with_capacity(data.len() + data.len() / 8);
    // A newline byte never occurs inside a character, in UTF-8 or in the
    // legacy code pages, so lines can be told apart before decoding.
    for line in data.split_inclusive(|&b| b == b'\n') {
        match std::str::from_utf8(line) {
            Ok(s) => out.push_str(s),
            Err(_) => out.push_str(&legacy(line)),
        }
    }
    out
}

/// Whether some of the first lines that are not UTF-8 name files that
/// exist when decoded with `legacy`.
#[cfg(any(windows, test))]
fn names_files(data: &[u8], base: &Path, legacy: &Legacy) -> bool {
    let mut odd = data.split(|&b| b == b'\n').filter(|l| std::str::from_utf8(l).is_err()).take(5);
    odd.any(|l| paths(&legacy(l), base).any(|p| Path::new(&p).exists()))
}

/// The code page of a list's non-UTF-8 lines.  Windows has two:
/// `dir /s /b > list.txt` in a console writes the OEM code page (437, 850,
/// 866...), Notepad's "ANSI" is the ANSI one (1252, 1251, 932...).
/// Whichever names files that exist wins, else OEM, which the commands that
/// make lists use.
#[cfg(windows)]
fn legacy_for(data: &[u8], base: &Path) -> Legacy {
    let in_cp = |cp: u32| -> Legacy { Box::new(move |b: &[u8]| codepage::decode(cp, b)) };
    let (oem, ansi) = (codepage::GetOEMCP(), codepage::GetACP());
    if oem != ansi && !names_files(data, base, &in_cp(oem)) && names_files(data, base, &in_cp(ansi)) {
        return in_cp(ansi);
    }
    in_cp(oem)
}

/// Elsewhere, lists not in UTF-8 come from Windows: Windows-1252, which
/// maps every byte.
#[cfg(not(windows))]
fn legacy_for(_: &[u8], _: &Path) -> Legacy {
    Box::new(|b: &[u8]| encoding_rs::WINDOWS_1252.decode_without_bom_handling(b).0.into_owned())
}

#[cfg(windows)]
mod codepage {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub safe fn GetACP() -> u32;
        pub safe fn GetOEMCP() -> u32;
        fn MultiByteToWideChar(code_page: u32, flags: u32, src: *const u8, src_len: i32, dst: *mut u16, dst_len: i32) -> i32;
    }

    /// `bytes` in Windows code page `cp`, as Windows itself converts it.
    pub fn decode(cp: u32, bytes: &[u8]) -> String {
        let len = i32::try_from(bytes.len()).unwrap_or(i32::MAX);
        // SAFETY: each buffer is valid for the length passed with it; the
        // first call only measures.
        let wide = unsafe {
            let n = MultiByteToWideChar(cp, 0, bytes.as_ptr(), len, std::ptr::null_mut(), 0).max(0);
            let mut wide = vec![0u16; n as usize];
            let n = MultiByteToWideChar(cp, 0, bytes.as_ptr(), len, wide.as_mut_ptr(), n).max(0);
            wide.truncate(n as usize);
            wide
        };
        String::from_utf16_lossy(&wide)
    }
}

/// The paths in a list file's text: blank lines and `#` comments (M3U
/// playlists) dropped, stray BOMs (lists concatenated with `copy a+b`) and
/// surrounding quotes removed, `file://` URIs turned into paths, relative
/// paths taken relative to the list file's folder.
pub fn paths(text: &str, base: &Path) -> impl Iterator<Item = String> {
    text.lines().filter_map(move |line| {
        let line: Cow<'_, str> = if line.contains('\u{feff}') { line.replace('\u{feff}', "").into() } else { line.into() };
        let line = line.trim().trim_matches('"').trim();
        if line.is_empty() || line.starts_with('#') {
            return None;
        }
        let line = file_uri(line).map_or(Cow::Borrowed(line), Cow::Owned);
        let line = &*line;
        let p = Path::new(line);
        Some(if p.is_absolute() { line.to_owned() } else { base.join(p).to_string_lossy().into_owned() })
    })
}

/// The path a `file://` URI names: `file:///C:/a%20b.jpg` is `C:/a b.jpg`,
/// `file://host/share/x` is the network path `//host/share/x`.
fn file_uri(line: &str) -> Option<String> {
    let rest = line.get(..7).filter(|s| s.eq_ignore_ascii_case("file://")).map(|_| &line[7..])?;
    let rest = rest.strip_prefix("localhost").filter(|r| r.starts_with('/')).unwrap_or(rest);
    let path = percent_encoding::percent_decode_str(rest).decode_utf8_lossy();
    Some(match path.strip_prefix('/') {
        // A drive letter: `/C:/x` is `C:/x`.
        Some(p) if p.as_bytes().get(1) == Some(&b':') => p.to_owned(),
        Some(_) => path.into_owned(),
        None => format!("//{path}"),
    })
}

/// Read a list file on a background thread, sending its paths in order.
pub struct ListRead {
    cancel: Arc<AtomicBool>,
}

impl Drop for ListRead {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

/// In Date order each file's modification time is read here too, so the
/// UI thread never waits on a slow or unreachable drive.
pub fn read_list(path: PathBuf, sort: Sort, feed: Feed) -> ListRead {
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    thread::Builder::new()
        .name("list-read".into())
        .spawn(move || {
            let data = match std::fs::read(&path) {
                Ok(d) => d,
                Err(e) => {
                    feed.send(Msg::Failed(format!("Cannot read {}: {e}", path.display())));
                    return;
                }
            };
            let base = path.parent().map(Path::to_path_buf).unwrap_or_default();
            let text = decode(&data, &base);
            let mut chunk = Vec::with_capacity(CHUNK);
            let mut first_seq = 0u32;
            for p in paths(&text, &base) {
                if flag.load(Ordering::Acquire) {
                    return;
                }
                let dated = sort == Sort::Date && Format::from_name(&p).is_some();
                let mtime = if dated { modified_ns(std::fs::metadata(&p)) } else { 0 };
                chunk.push((p, mtime));
                if chunk.len() == CHUNK {
                    let n = chunk.len() as u32;
                    if !feed.send(Msg::Paths { first_seq, paths: std::mem::take(&mut chunk) }) {
                        return;
                    }
                    first_seq += n;
                }
            }
            if !chunk.is_empty() {
                feed.send(Msg::Paths { first_seq, paths: chunk });
            }
            feed.send(Msg::Done);
        })
        .expect("spawning the list reader");
    ListRead { cancel }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn in_encoding(enc: &'static encoding_rs::Encoding) -> Legacy {
        Box::new(move |b: &[u8]| enc.decode_without_bom_handling(b).0.into_owned())
    }

    #[test]
    fn decodes_boms_and_utf8() {
        let base = Path::new("/lists");
        assert_eq!(decode(b"\xef\xbb\xbfa.jpg", base), "a.jpg");
        assert_eq!(decode(b"\xff\xfea\x00.\x00j\x00", base), "a.j");
        assert_eq!(decode("写真.jpg".as_bytes(), base), "写真.jpg");
        // Even-length text without a BOM is not mistaken for UTF-16.
        assert_eq!(decode(b"ab.jpg", base), "ab.jpg");
        #[cfg(not(windows))]
        assert_eq!(decode(b"caf\xe9.jpg", base), "café.jpg");
    }

    #[test]
    fn utf8_lines_survive_a_legacy_one() {
        let data = "/a/写真.jpg\n/b/caf\u{e9}.jpg\r\n".as_bytes().iter().copied().chain(*b"/c/caf\xe9.jpg\n").collect::<Vec<u8>>();
        let text = decode_lines(&data, &in_encoding(encoding_rs::WINDOWS_1252));
        assert_eq!(text, "/a/写真.jpg\n/b/café.jpg\r\n/c/café.jpg\n");
    }

    #[test]
    fn the_code_page_that_names_real_files_is_recognised() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Привет.jpg"), b"").unwrap();
        // "Привет.jpg" as `dir > list.txt` writes it in code page 866.
        let (data, _, _) = encoding_rs::IBM866.encode("Привет.jpg\r\n");
        assert!(names_files(&data, dir.path(), &in_encoding(encoding_rs::IBM866)));
        assert!(!names_files(&data, dir.path(), &in_encoding(encoding_rs::WINDOWS_1251)));
    }

    #[cfg(windows)]
    #[test]
    fn windows_code_pages_decode() {
        assert_eq!(codepage::decode(850, b"Caf\x82.jpg"), "Café.jpg");
        assert_eq!(codepage::decode(1252, b"caf\xe9.jpg"), "café.jpg");
    }

    #[test]
    fn date_order_has_times_to_the_nanosecond() {
        use crate::collection::{Collection, scan};
        use std::time::{Duration, SystemTime};
        let dir = tempfile::tempdir().unwrap();
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        // All within one second: whole seconds would leave them in name order.
        for (name, ms) in [("a.jpg", 500), ("b.jpg", 900), ("c.jpg", 100)] {
            let f = std::fs::File::create(dir.path().join(name)).unwrap();
            f.set_modified(t0 + Duration::from_millis(ms)).unwrap();
        }
        let list = dir.path().join("list.txt");
        std::fs::write(&list, "a.jpg\nb.jpg\nc.jpg\n").unwrap();
        let mut c = Collection::for_list(Sort::Date, 0);
        let (feed, inbox) = scan::channel(Arc::new(|| {}));
        let _read = read_list(list, Sort::Date, feed);
        inbox.drain_to_end(|m| c.apply(m));
        let names: Vec<_> = (0..c.count(0xff)).map(|k| c.name(c.at_rank(k, 0xff).unwrap()).to_owned()).collect();
        assert_eq!(names, ["b.jpg", "a.jpg", "c.jpg"]);
    }

    #[test]
    fn lines_are_cleaned_and_resolved() {
        let base = Path::new("/lists");
        let got: Vec<String> = paths("\u{feff}/a/1.jpg\r\n\n  \"rel/2.png\"  \n\u{feff}/b/3.gif", base).collect();
        assert_eq!(got[0], "/a/1.jpg");
        assert_eq!(Path::new(&got[1]), Path::new("/lists/rel/2.png"));
        assert_eq!(got[2], "/b/3.gif");
        assert_eq!(got.len(), 3);
    }

    #[test]
    fn comments_are_skipped_and_file_uris_become_paths() {
        let text = "#EXTM3U\n#EXTINF:5,x\nfile:///home/u/a%20b.jpg\nFILE://localhost/c.png\nfile://nas/share/e.jpg";
        let got: Vec<String> = paths(text, Path::new("/lists")).collect();
        assert_eq!(got, ["/home/u/a b.jpg", "/c.png", "//nas/share/e.jpg"]);
        // A drive path, which is only absolute on Windows.
        assert_eq!(file_uri("file:///D:/p/d.gif").as_deref(), Some("D:/p/d.gif"));
    }
}
