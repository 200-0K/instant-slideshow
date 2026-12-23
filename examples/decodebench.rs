//! Decode every file given to fit a 1536x864 window; print time and size.
use instant_slideshow::media::{anim, format::Format, still};
use std::time::Instant;

fn main() {
    for p in std::env::args().skip(1) {
        let path = std::path::Path::new(&p);
        let Some(fmt) = Format::from_name(&p) else { continue };
        if let Some(fmt) = anim::animated(path, fmt) {
            bench_anim(path, fmt);
            continue;
        }
        let mut best = f64::MAX;
        let mut info = String::new();
        for _ in 0..3 {
            let t = Instant::now();
            match still::decode(path, fmt, 0, Some((1536, 864))) {
                Ok(s) => {
                    info =
                        format!("{}x{}x{} (full {}x{})", s.pixels.width, s.pixels.height, s.pixels.channels, s.full_size.0, s.full_size.1)
                }
                Err(e) => info = format!("ERROR {e}"),
            }
            best = best.min(t.elapsed().as_secs_f64() * 1e3);
        }
        let t = Instant::now();
        let th = still::jpeg_thumbnail(path)
            .map(|p| format!(" thumb {}x{} in {:.2} ms", p.width, p.height, t.elapsed().as_secs_f64() * 1e3))
            .unwrap_or_default();
        println!("{:22} {:7.1} ms  {info}{th}", path.file_name().unwrap().to_string_lossy(), best);
    }
}

/// Time to first frame and to the end of the first loop, at 256 MB budget.
fn bench_anim(path: &std::path::Path, fmt: Format) {
    let t = Instant::now();
    let s = anim::start(path, fmt, (1536, 864), 256 << 20, None);
    let (mut first, mut frames, mut bytes, mut streaming) = (0.0, 0, 0usize, false);
    while let Ok(m) = s.rx.recv() {
        match m {
            anim::Msg::Frame(f) => {
                if frames == 0 {
                    first = t.elapsed().as_secs_f64() * 1e3;
                }
                frames += 1;
                bytes += f.pixels.bytes();
            }
            anim::Msg::Streaming => streaming = true,
            anim::Msg::LoopEnd { .. } => break,
            anim::Msg::Error(e) => {
                println!("{} ERROR {e}", path.display());
                return;
            }
        }
    }
    let all = t.elapsed().as_secs_f64() * 1e3;
    println!(
        "{:22} first {first:6.1} ms, loop {all:7.1} ms ({:.1} ms/frame), {frames} frames, {} MB{}",
        path.file_name().unwrap().to_string_lossy(),
        all / frames as f64,
        bytes >> 20,
        if streaming { ", streaming" } else { "" }
    );
}
