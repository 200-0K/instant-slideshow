# Benchmarks

These compare the new Rust app with the original Python/Pygame app
(commit `e3afb34`), using the same input at the same moments on the same
files.

## Setup

- **Machine:** 4-core Intel Xeon at 2.1 GHz, 15 GB RAM, Linux 6.18.
- **Display:** Xvfb at 1920x1080 with openbox.
- **Old app:** Python 3.13 and pygame 2.6.1 (SDL 2.28).
- **New app:** a release build (`lto = "fat"`).
- **No GPU.** OpenGL is Mesa's software rasteriser (llvmpipe), so:
  - drawing costs CPU time that a real GPU would take over;
  - textures live in ordinary RAM and count towards the process's memory.

  Both effects penalise the new app, which keeps decoded slides as
  textures. On real hardware, expect lower CPU use and lower RSS than shown
  here.

### Test media

Made by `bench/make_media.py`:
- photos of 24 MP, 12 MP, 4K and 1080p as JPEG, plus 4K and 1080p PNG and
  WebP;
- a 12 MP JPEG with EXIF rotation;
- a 120-frame 480x270 GIF at 40 ms per frame.

The photos are noisy gradients, so they compress like real photos.

### Trees

Made by `bench/make_tree.py` from hard links:
- 1k, 100k and 1M entries, nested `album/set` folders;
- mostly an 800x600 JPEG, with one entry in 20 a heavy sample;
- one in 50 a `.txt` sidecar the scanner must skip.

Each tree also has a list file of its media, for the old app, which could
only play lists.

### Timing

Times run from a nanosecond stamp the shell takes just before starting the
process (`T0`). Interpreter start, library loading and window creation all
count, as a user would experience them.

- **The new app** is driven by its hidden `--bench MODE` option
  (`src/app/bench.rs`).
- **The old app** is driven by `bench/bench_original.py`, which wraps its
  main loop and posts the same key events without modifying the app.

## Results

Medians; the number of runs is in brackets.

### Start-up: launch to the first picture on screen

| Source | Old | New |
| --- | --- | --- |
| List of 1k files [3/5] | 465 ms | **120 ms** |
| List of 100k files [3/5] | 491 ms | **141 ms** |
| List of 1M files [3/5] | 893 ms (420 ms to read the list) | **155 ms** |
| Folder of 1k files [5] | n/a | **135 ms** |
| Folder of 100k files [5] | n/a | **132 ms** |
| Folder of 1M files [5] | n/a | **188 ms** |
| 24 MP JPEG first [5/5] | 585 ms | **274 ms** |
| Folder of 1M, cold page cache [3] | n/a | **281 ms** |

The new app's start-up barely depends on the source's size. A folder shows
its first slide after the scanner reaches the first folder, while the scan
goes on in the background.

### Discovery: reading a whole source into the collection

Measured with `cargo run --release --example scanbench -- PATH ORDER`.
The old app had no folder scanning; its users made a list first, for
example with `os.walk` (`bench/walk_list.py`).

| Files | `os.walk` to a list | New folder scan, Name | New folder scan, Native | New list read |
| --- | --- | --- | --- | --- |
| 1k | <10 ms | 1 ms | 1 ms | 1 ms |
| 100k | 70 ms | 33 ms | 27 ms | 43 ms |
| 1M | 880 ms (1.36 s cold) | 391 ms (358 ms cold) | 264 ms | 478 ms |

Random order over 1M items takes 1.9 s to complete, because items keep
landing all over the order. That cost is spread out: the scan feeds the
window in slices of about 4 ms, so the window stays responsive, and the
first slide appears within 10 ms. The collection of 1M items takes 96 to
124 MB.

### Navigation

| Scenario | Old | New |
| --- | --- | --- |
| Next slide among heavy photos, key to picture, median (max) [21 presses] | 9 ms (**354 ms**) | 13 ms (**22 ms**) |
| 20 key presses 50 ms apart: settle after the last key [3] | 340 ms | **24 ms** |
| Pictures shown during that burst | 1 | **15** |
| Longest main-thread stall during the burst | 48 ms | 20 ms |

The old app is fast while its prefetched neighbour is ready. Its slow
cases happen when a decode, done on the main thread, runs into the next
key. The new app decodes on worker threads and shows each slide's EXIF
thumbnail first, so its worst case stays near one frame. Its 13 ms median
is mostly llvmpipe drawing a 1080p frame on the CPU.

### Steady state

| Scenario | Old | New |
| --- | --- | --- |
| Idle on one picture: CPU [2] | 0.4 % | **0.1 %** |
| Idle on one picture: frames drawn per second | 0 | 0 |
| 25 fps GIF: CPU [2] | 82.5 % | **21.5 %** |
| 25 fps GIF: frames drawn per second | 62 (redraws at 60 Hz) | **25.0** (one per frame) |
| 25 fps GIF: gap between frames, p50 / p99 | 16 / 22 ms | 40.0 / 41.2 ms |

The new app draws only when something changes, so an idle slideshow
draws nothing. The old app's idle window starts 1 s after the first
picture; the new app's starts after 3 s, once its controls have faded out.

### Memory

| Scenario | Old | New |
| --- | --- | --- |
| Start-up, one 24 MP photo (peak) | 202 MB | 209 MB |
| List of 1M files (peak) | 330 MB | 284 MB |
| Navigation scenario (peak) | 394 MB | **214 MB** |
| Burst of 20 heavy photos (peak) | 444 MB | **354 MB** |

**Soak test:** a slide every 250 ms through the 1k tree, with RSS sampled
each second.

- The old app ran 60 s and stayed between 199 and 287 MB. Its cache holds
  only a few slides.
- The new app levels off at about 690 MB within a minute and then stays
  there; a 4-minute run (939 slides) ranged between 666 and 709 MB.
- That is the design: 384 MB of decoded slides (`cache_mb`, plus mipmaps),
  so going back is instant.
  - On a machine with a GPU those textures are in video memory, not in RSS.
  - Lowering `cache_mb` lowers the plateau.

The soak found and fixed two problems:

1. **A redraw bug.** A timed wake-up redrew before the frame was brought up
   to date, so animations drew every frame twice. Fixing it halved CPU use
   for GIFs.
2. **Memory creep from glibc.** Its adaptive mmap threshold let freed image
   buffers fragment the heap, and RSS crept up by about 14 MB a minute. The
   app now pins the threshold at 1 MB on glibc systems, and the creep is
   gone.

## Repeating the measurements

You need Xvfb and openbox; for the old app, also Python 3 with pygame,
Pillow and numpy.

```
B=/tmp/bench
python3 bench/make_media.py $B/media
python3 bench/make_tree.py $B/media $B/tree_1k 1 10 100
python3 bench/make_tree.py $B/media $B/tree_100k 10 10 1000
python3 bench/make_tree.py $B/media $B/tree_1m 10 100 1000
bench/make_lists.sh $B
cargo build --release
git worktree add /tmp/old-app e3afb34          # the original app
Xvfb :99 -screen 0 1920x1080x24 & DISPLAY=:99 openbox &
OLD_APP=/tmp/old-app bench/run.sh $B $B/results.jsonl
python3 bench/summarize.py $B/results.jsonl
```

To time a single mode:

```
T0=$(date +%s%N) target/release/instant-slideshow LIST -s native -d 3600 --bench MODE
```

`MODE` is `startup`, `nav`, `rapid`, `idle`, `anim` or `soak`; set
`BENCH_SOAK_S` to change the soak's length. The run prints one `RESULT`
line of JSON.
