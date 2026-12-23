//! JPEG 2000, which holds its picture at a half, a quarter and so on of its
//! size as well.

use std::path::Path;

use hayro_jpeg2000::{DecodeSettings, Image};

use super::still::{Result, Still, check_alloc, err, fit, from_decoder};

pub fn decode(path: &Path, bound: Option<(u32, u32)>) -> Result<Still> {
    let data = std::fs::read(path).map_err(err)?;
    if holds_its_claims(&data) == Some(false) {
        return Err(err("damaged: the file is too short for the picture it claims"));
    }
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

/// Whether the file is long enough for the tiles and packets its headers
/// claim.  The decoder makes room for them all before it looks for them, and
/// a few damaged bytes can claim billions.  `None` if the headers make no
/// sense, which the decoder says better.
fn holds_its_claims(data: &[u8]) -> Option<bool> {
    let short = |at: usize| Some(u64::from(u16::from_be_bytes(*data.get(at..)?.first_chunk()?)));
    let long = |at: usize| Some(u64::from(u32::from_be_bytes(*data.get(at..)?.first_chunk()?)));
    let len = data.len() as u64;
    // Where the picture's data starts, in its box or on its own.
    let start = data.windows(4).position(|w| w == [0xFF, 0x4F, 0xFF, 0x51])? + 2;
    let size = |field: usize| long(start + 6 + 4 * field);
    let tile = (size(4)?, size(5)?);
    let across = |total: u64, first: u64, tile: u64| total.checked_sub(first).filter(|_| tile > 0).map(|n| n.div_ceil(tile));
    let tiles = across(size(0)?, size(6)?, tile.0)? * across(size(1)?, size(7)?, tile.1)?;
    let components = short(start + 38)?;
    // Each tile has a header of its own, of 14 bytes at least.
    if tiles.saturating_mul(14) > len {
        return Some(false);
    }
    let tile = (tile.0.min(size(0)?), tile.1.min(size(1)?));

    // How the picture is cut up is told for all tiles before the first, and
    // in the header of a tile for itself.
    let mut at = start;
    let mut next_tile = None;
    let mut layers = 1;
    while let Some(marker) = short(at) {
        let marker_len = match marker {
            // The tile's data: on to the next tile.
            0xFF93 => {
                at = next_tile?;
                continue;
            }
            0xFFD9 => break,
            _ => short(at + 2)? as usize,
        };
        match marker {
            0xFF90 => next_tile = Some(at + long(at + 6)?.max(14) as usize),
            // For all components, or for one of them.
            0xFF52 | 0xFF53 => {
                let all = marker == 0xFF52;
                if all {
                    layers = short(at + 6)?;
                }
                let style = at + if all { 4 } else { 4 + if components < 257 { 1 } else { 2 } };
                let levels = style + if all { 5 } else { 1 };
                let precincts = data.get(levels + 5..at + 2 + marker_len)?;
                let count = |resolution: usize, sizes: u8| {
                    let smaller = precincts.len() - 1 - resolution;
                    let along = |side: u64, shift: u8| ((side >> smaller.min(63)) >> shift) + 1;
                    along(tile.0, sizes & 15).saturating_mul(along(tile.1, sizes >> 4))
                };
                if data.get(style)? & 1 == 1 {
                    let precincts: u64 = precincts.iter().enumerate().map(|(r, &s)| count(r, s)).fold(0, u64::saturating_add);
                    // A packet, even an empty one, takes a byte.
                    let packets = precincts.saturating_mul(layers).saturating_mul(if all { components } else { 1 });
                    // Those at the edges may hold nothing.
                    if packets > len.saturating_mul(4) {
                        return Some(false);
                    }
                }
            }
            _ => {}
        }
        at += 2 + marker_len.max(2);
    }
    Some(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claims_are_held_against_the_files_length() {
        let whole = std::fs::read("tests/fixtures/small.jp2").unwrap();
        assert_eq!(holds_its_claims(&whole), Some(true));
        let start = whole.windows(4).position(|w| w == [0xFF, 0x4F, 0xFF, 0x51]).unwrap() + 2;
        let with = |at: usize, bytes: &[u8]| {
            let mut data = whole.clone();
            data[at..at + bytes.len()].copy_from_slice(bytes);
            data
        };
        // 268,435,476 pixels tall, in tiles of 40x20; tiles of one pixel;
        // and tiles of none.
        assert_eq!(holds_its_claims(&with(start + 10, &[0x10, 0, 0, 20])), Some(false));
        assert_eq!(holds_its_claims(&with(start + 22, &[0, 0, 0, 1, 0, 0, 0, 1])), Some(false));
        assert_eq!(holds_its_claims(&with(start + 22, &[0; 8])), None);

        // One tile of 30,000x30,000, in precincts of 32,768 pixels, and of
        // one.
        let mut big = with(start + 6, &[0, 0, 0x75, 0x30, 0, 0, 0x75, 0x30]);
        big[start + 22..start + 30].copy_from_slice(&[0, 0, 0x75, 0x30, 0, 0, 0x75, 0x30]);
        assert_eq!(holds_its_claims(&big), Some(true));
        let cod = big.windows(2).position(|w| w == [0xFF, 0x52]).unwrap();
        let levels = usize::from(big[cod + 9]);
        big[cod + 3] += levels as u8 + 1;
        big[cod + 4] |= 1;
        big.splice(cod + 14..cod + 14, vec![0xFF; levels + 1]);
        assert_eq!(holds_its_claims(&big), Some(true));
        big[cod + 14..cod + 15 + levels].fill(0);
        assert_eq!(holds_its_claims(&big), Some(false));

        // Cut anywhere, it does not go wrong.
        for cut in 0..whole.len() {
            holds_its_claims(&whole[..cut]);
        }
    }
}
