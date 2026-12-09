//! Text files listing one media path per line, as produced by `dir /s /b`,
//! `find`, Everything exports and the like.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use super::Msg;
use super::scan::Feed;

const CHUNK: usize = 1024;

/// Decode a list file's bytes.
///
/// UTF-16 is only assumed with a byte-order mark: almost any even-length
/// data "decodes" as UTF-16 without one.  UTF-8 (with or without BOM) is
/// tried next, then Windows-1252, which maps every byte, so this never fails.
pub fn decode(data: &[u8]) -> Cow<'_, str> {
    if let Some((enc, bom_len)) = encoding_rs::Encoding::for_bom(data) {
        return enc.decode_without_bom_handling(&data[bom_len..]).0;
    }
    match std::str::from_utf8(data) {
        Ok(s) => Cow::Borrowed(s),
        Err(_) => encoding_rs::WINDOWS_1252.decode_without_bom_handling(data).0,
    }
}

/// The paths in a list file's text: blank lines dropped, stray BOMs (lists
/// concatenated with `copy a+b`) and surrounding quotes removed, relative
/// paths taken relative to the list file's folder.
pub fn paths(text: &str, base: &Path) -> impl Iterator<Item = String> {
    text.lines().filter_map(move |line| {
        let line: Cow<'_, str> = if line.contains('\u{feff}') { line.replace('\u{feff}', "").into() } else { line.into() };
        let line = line.trim().trim_matches('"').trim();
        if line.is_empty() {
            return None;
        }
        let p = Path::new(line);
        Some(if p.is_absolute() { line.to_owned() } else { base.join(p).to_string_lossy().into_owned() })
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

pub fn read_list(path: PathBuf, feed: Feed) -> ListRead {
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
            let text = decode(&data);
            let base = path.parent().map(Path::to_path_buf).unwrap_or_default();
            let mut chunk = Vec::with_capacity(CHUNK);
            let mut first_seq = 0u32;
            for p in paths(&text, &base) {
                chunk.push(p);
                if chunk.len() == CHUNK {
                    if flag.load(Ordering::Acquire) {
                        return;
                    }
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

    #[test]
    fn decodes_boms_utf8_and_cp1252() {
        assert_eq!(decode(b"\xef\xbb\xbfa.jpg"), "a.jpg");
        assert_eq!(decode(b"\xff\xfea\x00.\x00j\x00"), "a.j");
        assert_eq!(decode("写真.jpg".as_bytes()), "写真.jpg");
        assert_eq!(decode(b"caf\xe9.jpg"), "café.jpg");
        // Even-length text without a BOM is not mistaken for UTF-16.
        assert_eq!(decode(b"ab.jpg"), "ab.jpg");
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
}
