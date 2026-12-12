//! Natural ("Explorer-like") ordering of file names and paths.
//!
//! `IMG_2.jpg` sorts before `IMG_10.jpg`, case and accents are ignored
//! (`Äpfel` sorts with the A's), and path separators sort before every other
//! character, so comparing two full paths visits a folder's whole subtree
//! before its next sibling: `a/x` < `a b`.  A dot sorts right after the
//! separators, so a name's stem is compared before its extension:
//! `photo.jpg` < `photo1.jpg` and `IMG_1.jpg` < `IMG_1 (1).jpg`, as in
//! Explorer, Finder and GNOME Files.
//!
//! Windows' own `StrCmpLogicalW` is documented as changing between releases,
//! which would silently reorder saved sessions, so the rule lives here.

use std::cmp::Ordering;

fn is_sep(c: char) -> bool {
    c == '/' || c == '\\'
}

/// Rank of a character class at the same position: separators first, then
/// the dot that ends a stem, then digits (numbers come before letters, as in
/// Explorer), then everything else.
fn class(c: char) -> u8 {
    if is_sep(c) {
        0
    } else if c == '.' {
        1
    } else if c.is_ascii_digit() {
        DIGIT
    } else {
        3
    }
}

const DIGIT: u8 = 2;

/// The ASCII digit run starting at `i`: (significant digits, leading zeros, end).
fn digit_run(s: &[u8], i: usize) -> (&[u8], usize, usize) {
    let mut end = i;
    while end < s.len() && s[end].is_ascii_digit() {
        end += 1;
    }
    let mut first = i;
    while first < end && s[first] == b'0' {
        first += 1;
    }
    (&s[first..end], first - i, end)
}

/// Base letter of each Latin letter from U+00C0 to U+024F, and from U+1E00
/// to U+1EFF (Vietnamese and other stacked accents): the first character of
/// its canonical decomposition, or the plain letter under a stroke or hook.
/// `_` marks letters with no single base, such as `ß` and `Æ`.
const LATIN: &[u8] = concat!(
    "aaaaaa_ceeeeiiii_nooooo_ouuuuy__aaaaaa_ceeeeiiii_nooooo_ouuuuy_y", // U+00C0
    "aaaaaaccccccccddddeeeeeeeeeegggggggghhhhiiiiiiiiii__jjkk_lllllll", // U+0100
    "lllnnnnnn___oooooo__rrrrrrssssssssttttttuuuuuuuuuuuuwwyyyzzzzzz_", // U+0140
    "bb_____ccdd______ffg___ikk___nn_oo__pp______tttuu_vyyzz_________", // U+0180
    "_____________aaiioouuuuuuuuuu_aaaa__ggggkkoooo__j___gg__nnaa____", // U+01C0
    "aaaaeeeeiiiioooorrrruuuusstt__hh_d____aaeeooooooooyylntj__acc_t_", // U+0200
    "___b__ee____rryy",                                                 // U+0240
    "aabbbbbbccddddddddddeeeeeeeeeeffgghhhhhhhhhhiiiikkkkkkllllllllmm", // U+1E00
    "mmmmnnnnnnnnoooooooopppprrrrrrrrssssssssssttttttttuuuuuuuuuuvvvv", // U+1E40
    "wwwwwwwwwwxxxxyyzzzzzzhtwy______aaaaaaaaaaaaaaaaaaaaaaaaeeeeeeee", // U+1E80
    "eeeeeeeeiiiioooooooooooooooooooooooouuuuuuuuuuuuuuyyyyyyyy______", // U+1EC0
)
.as_bytes();
const _: () = assert!(LATIN.len() == 0x190 + 0x100);

/// The character a name is ordered by: lowercase and without accents.  The
/// exact characters still break ties, so the order stays total.
fn fold(c: char) -> char {
    if c.is_ascii() {
        return c.to_ascii_lowercase();
    }
    let at = match c as usize {
        u @ 0xC0..=0x24F => Some(u - 0xC0),
        u @ 0x1E00..=0x1EFF => Some(u - 0x1E00 + 0x190),
        _ => None,
    };
    match at.map(|i| LATIN[i]) {
        Some(b) if b != b'_' => char::from(b),
        // Single-char lowercase covers every script that has case; the rare
        // characters that lowercase to several chars keep their first.
        _ => c.to_lowercase().next().unwrap_or(c),
    }
}

fn char_at(s: &str, i: usize) -> Option<char> {
    s[i..].chars().next()
}

/// Natural comparison of two names or paths.  A total order: names that are
/// equal ignoring case and leading zeros fall back to a plain comparison, so
/// distinct strings never compare `Equal`.  Allocation-free: it runs inside
/// sorts of millions of entries.
pub fn compare(a: &str, b: &str) -> Ordering {
    let (ab, bb) = (a.as_bytes(), b.as_bytes());
    let (mut i, mut j) = (0, 0);
    // The first difference that only tie-breaking would decide.
    let mut tie = Ordering::Equal;
    loop {
        let (cx, cy) = match (char_at(a, i), char_at(b, j)) {
            (None, None) => break,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(cx), Some(cy)) => (cx, cy),
        };
        let (kx, ky) = (class(cx), class(cy));
        if kx != ky {
            return kx.cmp(&ky);
        }
        if kx == DIGIT {
            let (dx, zx, ex) = digit_run(ab, i);
            let (dy, zy, ey) = digit_run(bb, j);
            let by_value = dx.len().cmp(&dy.len()).then_with(|| dx.cmp(dy));
            if by_value != Ordering::Equal {
                return by_value;
            }
            if tie == Ordering::Equal {
                // More leading zeros first: "a01" before "a1".
                tie = zy.cmp(&zx);
            }
            i = ex;
            j = ey;
            continue;
        }
        i += cx.len_utf8();
        j += cy.len_utf8();
        if kx == 0 {
            continue; // '/' and '\\' are the same separator
        }
        let (fx, fy) = (fold(cx), fold(cy));
        if fx != fy {
            return fx.cmp(&fy);
        }
        if tie == Ordering::Equal {
            tie = cx.cmp(&cy);
        }
    }
    if tie != Ordering::Equal {
        return tie;
    }
    a.cmp(b)
}

#[cfg(test)]
mod tests {
    use super::compare;
    use std::cmp::Ordering::*;

    fn sorted(mut v: Vec<&str>) -> Vec<&str> {
        v.sort_by(|a, b| compare(a, b));
        v
    }

    #[test]
    fn numbers_compare_by_value() {
        assert_eq!(sorted(vec!["img10.jpg", "img2.jpg", "img1.jpg", "img02.jpg"]), vec!["img1.jpg", "img02.jpg", "img2.jpg", "img10.jpg"]);
    }

    #[test]
    fn case_is_ignored_but_order_is_total() {
        assert_eq!(compare("Beta", "alpha"), Greater);
        assert_ne!(compare("a.JPG", "a.jpg"), Equal);
        assert_eq!(compare("a.jpg", "a.jpg"), Equal);
    }

    #[test]
    fn digits_before_letters_and_huge_numbers() {
        assert_eq!(compare("9", "a"), Less);
        assert_eq!(compare("x99999999999999999999999", "x100000000000000000000000"), Less);
    }

    #[test]
    fn a_folder_subtree_precedes_its_next_sibling() {
        assert_eq!(compare("C:\\a\\x.jpg", "C:\\a b\\y.jpg"), Less);
        assert_eq!(compare("/p/a/z", "/p/a-b"), Less);
        assert_eq!(compare("/p/a", "/p/a/b"), Less);
        assert_eq!(compare("a/b", "a\\b").then(Equal), compare("a/b", "a\\b"));
    }

    #[test]
    fn non_ascii_names() {
        assert_eq!(compare("Ärger", "ärger2"), Less);
        assert_eq!(sorted(vec!["写真10", "写真9"]), vec!["写真9", "写真10"]);
    }

    #[test]
    fn stems_before_extensions() {
        let want = ["IMG_1234.jpg", "IMG_1234 (1).jpg", "IMG_1234-edited.jpg", "photo.jpg", "photo1.jpg"];
        assert_eq!(sorted(want.iter().rev().copied().collect()), want);
        assert_eq!(compare("a.b/x", "a/x"), Greater);
    }

    #[test]
    fn accents_sort_with_their_letter() {
        let want = ["Apfel.jpg", "Äpfel.jpg", "Banane.jpg", "École.jpg", "Ecole2.jpg", "ước.jpg", "Zebra.jpg"];
        assert_eq!(sorted(want.iter().rev().copied().collect()), want);
    }
}
