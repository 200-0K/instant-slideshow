//! High dynamic range pictures, OpenEXR and Radiance: linear light, with
//! shades brighter than white.

use std::io::BufReader;
use std::path::Path;

use exr::block::chunk::CompressedBlock;
use exr::compression::Compression;
use exr::meta::MetaData;
use exr::meta::header::Header;
use image::{DynamicImage, ImageDecoder, ImageReader};

use super::color;
use super::still::{MAX_ALLOC, Pixels, Result, Still, check_alloc, err, limits, upright};

pub fn decode(path: &Path, bound: Option<(u32, u32)>) -> Result<Still> {
    let file = || std::fs::File::open(path).map(BufReader::new).map_err(err);
    if let Ok(meta) = MetaData::read_from_buffered(file()?, false) {
        holds_its_claims(&meta.headers, file()?)?;
    }
    let mut reader = ImageReader::new(file()?).with_guessed_format().map_err(err)?;
    reader.limits(limits());
    let dec = reader.into_decoder().map_err(|e| match e.to_string() {
        // Depth maps, masks, and renders with only layers.
        e if e.contains("rgb channels") => err("it has no red, green and blue picture inside, only other layers"),
        e => err(e),
    })?;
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

/// Refuse an OpenEXR file that claims more than the decode budget where its
/// decoder would believe it.
fn holds_its_claims(layers: &[Header], file: BufReader<std::fs::File>) -> Result<()> {
    // The area it has pixels of can be larger than the picture shown, and is
    // made room for whole.
    for layer in layers {
        let (w, h) = (layer.layer_size.width() as u64, layer.layer_size.height() as u64);
        let bytes = w.saturating_mul(h).saturating_mul(layer.channels.bytes_per_pixel as u64);
        check_alloc(bytes.max(layer.max_block_byte_size() as u64), (w as u32, h as u32))?;
    }
    // A block in DWA compression starts with the sizes of its parts.
    let dwa = |layer: &Header| matches!(layer.compression, Compression::DWAA(_) | Compression::DWAB(_));
    if !layers.iter().any(dwa) {
        return Ok(());
    }
    for chunk in exr::block::read(file, false).and_then(|r| r.all_chunks(false)).map_err(err)? {
        let chunk = chunk.map_err(err)?;
        let Some(layer) = layers.get(chunk.layer_index).filter(|l| dwa(l)) else { continue };
        let data = match &chunk.compressed_block {
            CompressedBlock::ScanLine(b) => &b.compressed_pixels_le,
            CompressedBlock::Tile(b) => &b.compressed_pixels_le,
            _ => continue,
        };
        let tile = layer.get_block_data_indices(&chunk.compressed_block);
        let area = tile.and_then(|t| layer.get_absolute_block_pixel_coordinates(t)).map_err(err)?.size.area();
        // One that would not get smaller is stored as it is.
        let stored = data.len() == area * layer.channels.bytes_per_pixel;
        let mut sizes = data.as_chunks::<8>().0.iter().take(11).map(|b| u64::from_le_bytes(*b));
        if !stored && sizes.any(|size| size > MAX_ALLOC / 4) {
            return Err(err("damaged: a part of it claims to be far too large"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn light_becomes_shades() {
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
        let s = decode(&exr, None).unwrap();
        assert_eq!((s.full_size, s.pixels.channels), ((5, 1), 4));
        assert_eq!(s.pixels.data, [0, 0, 0, 255, 128, 128, 128, 255, 231, 231, 231, 255, 255, 255, 255, 255, 128, 0, 0, 128]);
        // Claiming pixels for 536,870,917 columns behind a picture of 5.
        let mut data = std::fs::read(&exr).unwrap();
        let window = data.windows(17).position(|w| w == b"dataWindow\0box2i\0").unwrap() + 17 + 4 + 8;
        data[window + 3] = 0x20;
        std::fs::write(&exr, data).unwrap();
        assert!(decode(&exr, None).is_err_and(|e| e.0.contains("too large")));
        image::Rgb32FImage::from_pixel(8, 8, image::Rgb([0.25, 0.25, 0.25])).save(&hdr).unwrap();
        let s = decode(&hdr, Some((4, 4))).unwrap();
        assert_eq!((s.full_size, s.pixels.width, s.pixels.channels), ((8, 8), 4, 3));
        assert!(s.pixels.data.iter().all(|&v| v.abs_diff(137) < 2), "{:?}", s.pixels.data);
    }

    #[test]
    fn sizes_inside_a_block_are_not_believed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.exr");
        let whole = std::fs::read("tests/fixtures/dwa.exr").unwrap();
        std::fs::write(&path, &whole).unwrap();
        assert_eq!(decode(&path, None).unwrap().full_size, (40, 20));
        // The block's sizes come after its line number and length: version
        // 2, then that of the part packed as it is.
        let sizes = whole.windows(8).rposition(|w| w == [2, 0, 0, 0, 0, 0, 0, 0]).unwrap();
        for at in 1..=8 {
            let mut data = whole.clone();
            data[sizes + 8 * at + 7] = 2;
            std::fs::write(&path, data).unwrap();
            assert!(decode(&path, None).is_err_and(|e| e.0.contains("far too large")), "size {at}");
        }
    }
}
