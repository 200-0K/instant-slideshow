# Architecture

Instant Slideshow is one Rust binary. It has two front ends, a desktop
window and a LAN web server, over a shared core: the collection, media
decoding and the settings store.

```
src/
  main.rs            command line; starts the window or the server
  store.rs           settings + recent sessions (state.json), locked edits
  collection/        what a slideshow contains, in its order
    mod.rs           Collection: item arena, orders, filter, rank/select
    index.rs         OrderedIndex: blocked ordered list that grows in place
    natural.rs       natural ("Explorer") path ordering
    scan.rs          progressive parallel folder scan  ──┐  Msg batches
    listfile.rs      .txt / .m3u list reader           ──┘  over a channel
  media/             turning files into pixels
    format.rs        type by extension (scanning never opens files)
    still.rs         still decoders, decoded near screen size
    exif.rs          orientation + embedded JPEG thumbnail
    anim.rs          GIF / WebP / APNG frame streams, loop length
    loader.rs        decode worker pool with a replace-on-request queue
    mpv.rs           libmpv bindings, loaded at run time
  app/               the desktop window (winit + glutin + glow + egui)
    mod.rs           event loop: sleeps until input, a result or a deadline
    gfx.rs           window, GL context, egui integration
    viewer.rs        the slideshow: navigation, prefetch, timer, actions
    slides.rs        byte-budgeted cache of decoded stills; animation players
    video.rs         a video slide: mpv renders into our texture
    chrome.rs        drawing: the slide, fading controls, seek bar, scrubber
    picker.rs        the start screen
    source.rs        opening a folder, list or file as a session
    ops.rs           blocking file operations on their own thread
    texture.rs       GPU textures, freed only between frames
    bench.rs         scripted runs for BENCHMARKS.md (hidden --bench)
  serve.rs           --serve: tiny_http server for assets/web_ui.html
```

## Main ideas

**Nothing waits for the whole folder.** The scanner sends items in batches
while the viewer is already showing them. Items are addressed by a stable
`u32` id, never by position, because positions shift as the scan inserts
items. `OrderedIndex` keeps ids in the session's order and answers "what is
at position k" and "where is id x" in O(log n + n/block). It does this under a
media filter too, because each block counts its items per category.

The scanner reads folders in the session's own walk order. For Name order,
the first slide is known once the folders on the way down to it have been
read. For the other orders, the saved position (the file path) is registered
up front and shown at once. Scanning never opens files, because opening is
what is slow under antivirus and what downloads cloud placeholders. The file
type comes from the extension, and the decoder checks the contents.

**The event loop sleeps.** `App::about_to_wait` gathers the next moment
anything changes on its own and sleeps until then, or until input or a
worker result arrives through the event proxy. The candidates are the slide
timer, an animation frame, the controls fading and egui's own requests. A
paused or idle slideshow draws nothing.

**Decode near display size, on workers.** `loader` keeps a queue that each
request *replaces*: when the user flicks through a thousand slides, only the
latest wishes are decoded. JPEGs decode at 1/2, 1/4 or 1/8 scale inside the
DCT when the screen is smaller, and the GPU does the final scaling. The
embedded EXIF thumbnail has its own lane, so a blurry preview appears within
milliseconds while the full decode runs.

**Bounded memory.**
- Decoded stills go into a least-recently-used cache with a byte budget
  (`cache_mb`); the current slide and its neighbours are never evicted.
- Animations whose frames fit `animation_budget_mb` are kept whole and loop
  for free. Longer ones are *streamed*: the decoder runs a bounded channel
  ahead of playback and decodes the file again for each loop. Frames are
  never dropped.
- Video is mpv's business; it draws into one framebuffer of ours.

**Video through libmpv, loaded on demand.** `media/mpv.rs` binds the few
functions used, through `libloading`, when the first video appears. mpv
renders each frame into a framebuffer object (FBO) of ours, which is then
drawn like any picture, so zoom, rotation and fit are shared. Hardware
decoding is `auto-safe`. On software OpenGL (llvmpipe and the like) the
`gpu-dumb-mode` option is set, because mpv's full pipeline renders black
frames there at random.

**One settings file, many writers.** The window and the web server may run
at the same time. Every change goes through `Store::edit`, a locked
read-modify-write with an atomic save and a `.bak` copy, so neither drops the
other's changes.

## The web view

`serve.rs` is a small blocking HTTP server: `tiny_http`, with a thread per
request, so a client that stops reading (a paused video, a phone that left
the network) or a decoder that panics holds up only its own request. It
builds each session's playlist with the same collection code as the window,
so positions mean the same file in both.

- **Addressing.** Media is addressed as session + position, never by path,
  so a URL cannot name an arbitrary file.
- **Version check.** Each playlist has a `version` that changes whenever the
  position-to-file mapping changes, for example after a delete. A delete that
  carries a stale version gets 409, rather than trashing whatever now sits
  at that position. The page then reloads the playlist, naming the file it
  shows, and stays on that file.
- **Undo.** The server remembers its 20 latest deletes. Undo names one of
  them, so a client cannot restore anything else from the trash.
- **Rescans.** A folder opened again after five minutes, or a list file
  that changed, is read again in the background; the old playlist serves
  until the new one is swapped in.
- **Access.** Every API call needs the token, given as `?k=`, the
  `X-Auth-Token` header or the cookie the page sets. Tokens are compared in
  constant time. Changes (POST) must carry a JSON body and must not come
  from another origin, so a page on another port of the same computer
  cannot act through the cookie.
- **Serving files.** Formats browsers show natively are served as they are,
  with ETag/304 and byte ranges for video seeking. A range is answered with
  at most 8 MB; the browser asks for the rest as it plays. Other formats are
  decoded and re-encoded as JPEG, or as PNG when they have alpha, two at a
  time, as one decode may take up to a gigabyte.

The page is `assets/web_ui.html`, one self-contained file compiled into the
binary with `include_str!`; the font comes from `fonts/` the same way, and
so does `assets/keepawake.mp4` (and `.webm`), a tiny silent video the page
plays to keep a phone's screen on where the Wake Lock API is missing (it
needs https).

## Extending it

The code favours plain functions and enums over plugin machinery. Each
common change has one place to start:

- **A new still format.**
  1. Add the extension and a `Format` variant in `media/format.rs`.
  2. Decode it in `still::decode`.
  3. If browsers cannot show it, nothing else is needed: `serve::native_type`
     falls back to converting it.
- **A new animated format.** Give `anim::run` a frame source for it, and
  `anim::loop_ms` a header reader so the web view knows its length.
- **A new order.**
  1. Add a `Sort` variant (`collection/mod.rs`) and its comparator in
     `Collection`.
  2. Give it a walk order in `scan.rs`.
  3. Add its name to `Sort::parse` and `Sort::label`.
- **A new key or action.** Add an `Action` in `viewer.rs`, map a key to it
  in `App::on_key`, and add a button in `chrome.rs` if it deserves one.
  Actions that block, such as file operations, go through `ops.rs` so the UI
  never stalls.
- **A new setting.** Add a field to `store::Settings` with a default. Old
  files keep loading, because `#[serde(default)]` fills in missing fields.
- **A new API call for the web view.** Add a route in `serve::route`. Media
  must be resolved through `Playlist::at`, never from a client-supplied path.

## Tests

`cargo test` covers:
- natural ordering, the ordered index under random inserts and removals,
  and collection orders and filters;
- the scanner against real temporary trees;
- list parsing (encodings, cleaned and relative lines);
- decoders (orientation, scaled JPEG, animations and their loop lengths);
- the loader's queue replacement;
- the store's edits, backup copy and legacy import;
- the server's range parsing, tokens and ids.

The window and the web page are checked by driving the real program. See
BENCHMARKS.md for the scripted runs, which double as end-to-end tests.
