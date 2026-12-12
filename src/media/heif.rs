//! The rotation and mirroring of an AVIF (HEIF) image, from its boxes.
//!
//! AVIF keeps orientation out of the pixels, in `irot` and `imir` properties
//! of the image item; converters move a phone photo's EXIF orientation there.
//! The AVIF decoder ignores them, so they are read here.

/// The boxes in an ISOBMFF byte range, as (type, contents).  Stops at the
/// first box that does not fit, so damaged data ends the walk early.
fn boxes(mut data: &[u8]) -> impl Iterator<Item = ([u8; 4], &[u8])> {
    std::iter::from_fn(move || {
        let kind: [u8; 4] = data.get(4..8)?.try_into().ok()?;
        let (head, size) = match be(data, 0, 4)? {
            0 => (8, data.len() as u64),
            1 => (16, u64::from(be(data, 8, 4)?) << 32 | u64::from(be(data, 12, 4)?)),
            n => (8, u64::from(n)),
        };
        let size = usize::try_from(size).ok().filter(|&s| s >= head && s <= data.len())?;
        let body = &data[head..size];
        data = &data[size..];
        Some((kind, body))
    })
}

fn child<'a>(data: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    boxes(data).find(|(k, _)| k == kind).map(|(_, body)| body)
}

/// `n` (1 to 4) big-endian bytes at `at`.
fn be(data: &[u8], at: usize, n: usize) -> Option<u32> {
    Some(data.get(at..at.checked_add(n)?)?.iter().fold(0, |v, &b| v << 8 | u32::from(b)))
}

/// The property indices (1-based) associated with `item` by an `ipma` box,
/// in their order.
fn associations(ipma: &[u8], item: u32) -> Vec<usize> {
    let (Some(&version), Some(&flags), Some(count)) = (ipma.first(), ipma.get(3), be(ipma, 4, 4)) else {
        return Vec::new();
    };
    let id_len = if version < 1 { 2 } else { 4 };
    let (ix_len, ix_mask) = if flags & 1 != 0 { (2, 0x7fff) } else { (1, 0x7f) };
    let mut at = 8;
    let mut out = Vec::new();
    for _ in 0..count {
        let (Some(id), Some(&n)) = (be(ipma, at, id_len), ipma.get(at + id_len)) else { break };
        at += id_len + 1;
        for _ in 0..n {
            let Some(v) = be(ipma, at, ix_len) else { return out };
            at += ix_len;
            // The top bit only says whether the property is essential.
            if id == item {
                out.push((v & ix_mask) as usize);
            }
        }
    }
    out
}

/// The primary image's rotations and mirrorings, as EXIF orientations in the
/// order they apply (the order of association, by the HEIF rules).  Empty
/// when it has none, or the data cannot be read.
pub fn transforms(file: &[u8]) -> Vec<u16> {
    // `meta` and `pitm` are full boxes: version and flags come first.
    let Some(meta) = child(file, b"meta").and_then(|m| m.get(4..)) else { return Vec::new() };
    let primary = child(meta, b"pitm").and_then(|p| be(p, 4, if p.first() == Some(&0) { 2 } else { 4 }));
    let (Some(primary), Some(iprp)) = (primary, child(meta, b"iprp")) else { return Vec::new() };
    let props: Vec<([u8; 4], &[u8])> = child(iprp, b"ipco").map(|c| boxes(c).collect()).unwrap_or_default();
    let mut steps = Vec::new();
    for (_, ipma) in boxes(iprp).filter(|(kind, _)| kind == b"ipma") {
        for index in associations(ipma, primary) {
            let Some((kind, body)) = index.checked_sub(1).and_then(|i| props.get(i)) else { continue };
            let Some(&b) = body.first() else { continue };
            match kind {
                // Quarter turns anticlockwise.
                b"irot" => steps.push([1, 8, 3, 6][usize::from(b & 3)]),
                // 0: top and bottom exchanged; 1: left and right.
                b"imir" => steps.push(if b & 1 == 0 { 4 } else { 2 }),
                _ => {}
            }
        }
    }
    steps
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bx(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = (8 + body.len() as u32).to_be_bytes().to_vec();
        v.extend_from_slice(kind);
        v.extend_from_slice(body);
        v
    }

    /// A file whose item 1 has properties [ispe, irot 3, imir 0], associated
    /// in the order `order`; item 2 gets a rotation that must be ignored.
    fn file(order: &[u8]) -> Vec<u8> {
        let ipco = [bx(b"ispe", &[0; 12]), bx(b"irot", &[3]), bx(b"imir", &[0])].concat();
        let mut ipma = vec![0, 0, 0, 0, 0, 0, 0, 2, 0, 1, order.len() as u8];
        ipma.extend(order.iter().map(|&i| 0x80 | i));
        ipma.extend([0, 2, 1, 2]);
        let iprp = [bx(b"ipco", &ipco), bx(b"ipma", &ipma)].concat();
        let meta = [vec![0, 0, 0, 0], bx(b"hdlr", &[0; 20]), bx(b"pitm", &[0, 0, 0, 0, 0, 1]), bx(b"iprp", &iprp)].concat();
        [bx(b"ftyp", b"avif"), bx(b"meta", &meta), bx(b"mdat", &[1, 2, 3])].concat()
    }

    #[test]
    fn reads_rotation_then_mirror_in_association_order() {
        assert_eq!(transforms(&file(&[1, 2, 3])), [6, 4]);
        assert_eq!(transforms(&file(&[1, 3, 2])), [4, 6]);
        assert_eq!(transforms(&file(&[1])), Vec::<u16>::new());
    }

    #[test]
    fn damaged_data_reads_as_upright() {
        let f = file(&[1, 2, 3]);
        for cut in [0, 10, 40, f.len() - 20] {
            let _ = transforms(&f[..cut]);
        }
        assert!(transforms(b"\0\0\0\x01meta").is_empty());
    }
}
