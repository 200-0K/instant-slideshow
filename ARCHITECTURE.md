# Architecture

Instant Slideshow is one Rust binary. It has two front ends, a desktop
window and a LAN web server, over a shared core: the collection, media
decoding and the settings store.

```
src/
  main.rs            command line, log, errors; starts the window or server
  store.rs           settings + recent sessions (state.json), locked edits
  roots.rs           what a slideshow plays: its folders, or its list file
  drives.rs          asking drives that may not answer, for a set time
  update.rs          the newest release, and putting it in the program's place
  collection/        what a slideshow contains, in its order
    mod.rs           Collection: item arena, orders, filter, rank/select
    index.rs         OrderedIndex: blocked ordered list that grows in place
    natural.rs       natural ("Explorer") path ordering
    scan.rs          progressive parallel folder scan  ──┐  Msg batches
    listfile.rs      .txt / .m3u list reader           ──┘  over a channel
    probe.rs         which GIF / WebP / PNG files animate, while filtering
  media/             turning files into pixels
    format.rs        type by extension (scanning never opens files)
    still.rs         still decoders, decoded near screen size
    psd.rs           Photoshop: the finished picture, averaged down as read
    pdf.rs           PDF and Illustrator pages, drawn by hayro
    jp2.rs           JPEG 2000, refused when its headers claim too much
    hdr.rs           OpenEXR and Radiance, checked in the same way
    color.rs         ICC profiles, Lab and linear light to sRGB
    exif.rs          orientation + embedded JPEG thumbnail
    heif.rs          AVIF rotation and mirroring (irot / imir)
    anim.rs          GIF / WebP / APNG frame streams, loop length
    loader.rs        decode worker pool with a replace-on-request queue
    turn.rs          one big decode at a time, across processes
    mpv.rs           libmpv bindings, loaded at run time
  app/               the desktop window (winit + glutin + glow + egui)
    mod.rs           event loop: sleeps until input, a result or a deadline
    awake.rs         keeps the display on while a slideshow plays, and the
                     computer while a phone watches
    gfx.rs           window, GL context, egui integration
    viewer.rs        the slideshow: navigation, prefetch, timer, actions
    slides.rs        byte-budgeted cache of decoded stills; animation players
    video.rs         a video slide: mpv renders into our texture
    chrome.rs        drawing: the slide, fading controls, seek bar, scrubber
    picker.rs        the start screen
    updates.rs       updates as the start screen shows them
    panel.rs         a panel in front of the window, as the next two are
    folders.rs       "Folders": what the slideshow on screen is made of
    phone.rs         "Play on phone": the web view in the app, its QR code
    place.rs         where the window opens; its place, saved
    source.rs        opening folders, a list or a file as a session
    given.rs         what paths given at once play, and what is left out
    handoff.rs       Windows: one window for Explorer's several launches
    ops.rs           blocking file operations on their own thread
    texture.rs       GPU textures, freed only between frames
    bench.rs         scripted runs for BENCHMARKS.md (hidden --bench)
  serve.rs           the web view: tiny_http server for assets/web_ui.html
  serve/banner.rs    what --serve prints: links by reach, QR code
build.rs             the Windows exe's icon and name (assets/icon.ico)
assets/logo/         the logo's drawings; icon.ico and icon.png are made from
                     mark-small.svg (up to 32 px) and mark.svg (larger)
packaging/           what the packages hold besides the program (README.txt,
                     the third-party notices), release.sh, which publishes a
                     version, and winget.sh (see docs/BUILDING.md)
docs/                the guides: using, web view, settings, building
```

## Main ideas

**Nothing waits for the whole folder.** The scanner sends items in batches
while the viewer is already showing them. Items are addressed by a stable
`u32` id, never by position, because positions shift as the scan inserts
items. `OrderedIndex` keeps ids in the session's order and answers "what is
at position k" and "where is id x" in O(log n + n/block). It does this under a
media filter too, because each block counts its items per category. While
the scan runs, the last slide found may not be the last: Next waits there
rather than starting over, unless the scan has found nothing new for a few
seconds (a stalled network share).

The scanner reads folders in the session's own walk order. For Name order,
the first slide is known once the folders on the way down to it have been
read. For the other orders, the saved position (the file path) is registered
up front and shown at once. Whether it and its folder are still there is
asked on a thread of their own, for 1.5 s at most, so a sleeping or
unplugged drive does not freeze the window: without an answer, a slideshow
resumes at its saved place in the order instead, and a file just opened, or
the slide on screen when the order changes, shows all the same. Of several
paths opened at once (`app/given.rs`), the folders are one slideshow, and
they, the files and the lists are looked into the same way (a list's first
MiB, a folder's first 10,000 entries, 1.5 s for all of them) for the first
that holds something to play. Scanning never opens files,
because opening is what is slow under antivirus and what downloads cloud
placeholders. The file type comes from the extension, and the decoder checks
the contents: a GIF, WebP or PNG file decodes and animates as whichever of
the three its first bytes say, as WebP saved under a `.gif` name does in a
browser. The one exception is the media filter: whether a GIF, WebP or
PNG animates is in its headers, so while a filter shows images or animations
but not both, `collection/probe.rs` reads them on a thread of its own and
refiles what the extension guessed wrong (the web view, which needs the
whole playlist at once, reads them eight at a time). A slide on screen that
turns out, read or decoded, not to be what the filter shows gives way to the
next one that is, the way the user was stepping. For the same reason
camcorder `.mod` and `.ts` files are left out: Go modules, tracker music and
TypeScript share those names, and only opening a file tells them apart (a
cold scan of 48,000 TypeScript files took 70 ms, and 1 s when it looked
inside each).

**Several folders are one source.** A session's `source` is a `Roots`: a set
of folders in natural order of their paths, so the same folders are the same
slideshow whatever order they were picked in. It is saved as one text, the
paths joined by NUL, which no path holds. Version 2.3.0 writes the whole file
again from what it understood: it keeps such a text as it is (a folder it does
not find), while a list in its place would make it start the file afresh, and
it would drop a field of its own. One folder is saved as it always was. One
scan reads them all into one collection. It first asks for their real paths,
all at once, and leaves a folder that another one's walk reaches, or that is
another one by a different path, to that one, so every file is listed once.
One whose drive takes more than 0.5 s to say joins when it does, and holds up
no other. A folder that cannot be read is told of (`Msg::Missing`) and leaves
the others playing; only when none can is the source gone. The place of a
file that is not there still follows from its path by name and at random
(`Collection::place`), so a slideshow continues beside it, once the scan has
got that far: its position alone would be off by the files its folder took
along.

A new order, other folders or the subfolder setting builds the slideshow
again, starting at the current file as at a saved position. The slide on
screen is carried across (`Viewer::carry`, `Viewer::adopt`): its picture,
animation or playing video (or why it cannot be shown), the pause, the slide
timer and the zoom, so nothing blinks or starts over. While a video still
opens, the picture held before it is carried too. Files that failed are
carried by path and count again as the scan finds them.

**The event loop sleeps.** `App::about_to_wait` gathers the next moment
anything changes on its own and sleeps until then, or until input or a
worker result arrives through the event proxy. The candidates are the slide
timer, an animation frame, the controls fading, and egui's own requests. A
paused or idle slideshow draws nothing. Nothing waits inside the loop
either: file dialogs run on a thread of their own, owned by the window so
they stay in front of it, and their answer comes back as a command
(`App::ask`).

**Decode near display size, on workers.** `loader` keeps a queue that each
request *replaces*: when the user flicks through a thousand slides, only the
latest wishes are decoded. JPEGs decode at 1/2, 1/4 or 1/8 scale inside the
DCT when the screen is smaller, and the GPU does the final scaling. The
embedded EXIF thumbnail has its own lane, so a blurry preview appears within
milliseconds while the full decode runs. HEIC photos have such a preview too,
and their tiles are scaled down one by one, never whole in memory. Zooming in asks for at most what
a texture holds; vector art (SVG, PDF) is drawn again only once per doubling of
the zoom, up to 64 megapixels, and a JPEG too big for the decode budget at
full size is decoded at the largest DCT scale that fits. A file is decoded
at one size at a time, and a sharper decode that fails leaves the picture on
screen rather than failing the slide. Every decoder refuses an image whose
claimed size would need more than the decode budget, before allocating it:
a damaged or hostile file costs one slide, not the app.

**A slide is a file and a page.** The collection, the counter and the filter
know files only. The viewer steps through the pages of a document before it
steps to the next file, and the cache and the loader go by both
(`slides::Slide`). How many pages a PDF has is not known until its first
decode, as scanning opens no files, so stepping back into one asks for a page
past them all: the decode gives the last one, and says which it was
(`Viewer::settle_page`). The PDF opened last stays open, as its pages follow one
another and must not each read a big file from a slow drive again. The web view
does the same: `/api/item` says how many pages, and each page is converted as a
picture of its own.

**Bounded memory.**
- Decoded stills go into a least-recently-used cache with a byte budget
  (`cache_mb`); the current slide and its neighbours are never evicted,
  nor is the picture held on screen while the current slide decodes, so
  stepping fast through big photos never leaves the screen black. A still
  that comes back after its slide was passed is not kept. If nothing can
  be held, the file's name and "Loading…" show after a moment, counted from
  the first blank frame rather than the latest step.
- A JPEG XL photo above about 38 MP (25 MP with 16-bit alpha) needs more
  than the decode budget while it decodes, up to four times as much, so
  such photos decode one at a time, in the window and the web view
  together. `media/turn.rs` holds the turn: a lock in the process, and
  between processes a lock file next to the settings. Every process that
  shows the user's slideshows shares that folder, however it was started,
  and no other user's file can be in the way there, as in a shared /tmp;
  a lock file the user cannot write (left by a run as root) still locks.
  The cost per pixel depends on the colour type and bit depth. Processes
  wait for the turn in line, first come, first served: each of the seven
  places in line is a lock file too, a process holds its place and moves
  up when the place ahead is free (it looks every 100 ms), so none can
  pass another, and after its turn it joins at the back. So with up to
  eight processes none waits for more than one turn of each other, as
  long as a turn lasts longer than the line takes to move up, up to
  100 ms a place; big decodes take seconds. A process keeps the lock files
  open. On Windows they cannot be deleted while open; elsewhere a process
  opens them again when it joins the line if they were deleted (with the
  settings folder, say), so processes that had them open take turns again
  with the others from their next turn on. Lock files that could not be
  opened are tried again at the first big decode 10 seconds on. A process
  that ends, however it ends, gives up its place with its files, and a
  window whose loader has no worker left to ask again (all busy with other
  files) leaves the line and joins it again at the back. Not promised:
  more processes than that wait beyond the line and go in no order, one
  stopped (not ended) while in line holds up those behind it, as one
  stopped with the turn holds up all, and a turn under way or a place in
  line when the lock files were deleted still goes on with them. In a
  process, decodes that wait (copying, and web conversions, of which one
  waits for all) have the turn in the order they came, and before the
  loader, which asks again. The loader keeps such a decode in its queue,
  not on a worker, until its turn: other files decode meanwhile, the turn
  goes to the most urgent one still wanted, and one no longer wanted never
  takes it.
- Animations whose frames fit `animation_budget_mb` are kept whole and loop
  for free. Longer ones are *streamed*: the decoder runs a bounded channel
  ahead of playback and decodes the file again for each loop. Frames are
  never dropped.
- Video is mpv's business; it draws into two framebuffers of ours, made
  again (the old texture deleted at once) when the frame size changes.

**Video through libmpv, loaded on demand.** `media/mpv.rs` binds the few
functions used, through `libloading`, when the first video appears. mpv
renders each frame into a framebuffer object (FBO) of ours, which is then
drawn like any picture, so zoom, rotation and fit are shared. Hardware
decoding is `auto-safe`. On software OpenGL (llvmpipe and the like) the
`gpu-dumb-mode` option is set, because mpv's full pipeline renders black
frames there at random. mpv does not look for subtitle, sound or cover
files beside a video: that lists the whole folder before the first frame,
seconds on a network share.

- Frames are drawn on the window's thread, so every other call to mpv is
  asynchronous: a synchronous one can wait on mpv while mpv waits for its
  frame, which drops frames. Rendering never waits for a frame's display
  time either (`video-timing-offset=0`).
- mpv's events do not say which file they are about. `video.rs` tells them
  apart by order: mpv answers our `loadfile` (tagged), then ends the old
  file, then starts ours.
- Until the new file's first frame is up, whatever mpv draws is the old
  file's. It goes into the second framebuffer while the first keeps the
  previous picture on screen, for up to a second, then "Loading…".
- A file without a picture says "Sound only" and runs on the slide clock; a
  file that shows nothing within 10 seconds counts as failed, so the
  slideshow never stops on it.
- mpv keeps the last frame at the end of a file and stays unpaused
  (`keep-open-pause=no`): the viewer alone decides about pause, replays and
  moving on. A seek never goes past the last frame, where mpv may stop
  without ever saying the file ended (libmpv 0.37 with sound, after such a
  seek while paused); a file that plays, near its end, and has not moved
  for 1.5 seconds counts as ended all the same. So does one whose playback
  stopped anywhere for 10 seconds (mpv's core idle, not seeking and not
  waiting for a network cache), as a cut-off file does after a paused seek
  past its real end; its seek bar then ends where it stopped, until it
  plays on past there. A seek waits for its data, from a slow disk or from
  decoding far into a file with few keyframes, for up to a minute.
- With no sound device, sound plays silently (`audio-fallback-to-null`),
  so a file without a picture still runs for its length. Interlaced video
  (a camcorder's 1080i) is deinterlaced, file by file: an older libmpv
  told to deinterlace filters progressive video too.
- A seek bar belongs to its file, and while its handle is held the slide
  stays and its video neither replays nor moves on. From where it is put,
  a video plays to its end before the slideshow moves on.

**libmpv on Windows.** The zip carries a `libmpv-2.dll` that CI builds from
source (`packaging/libmpv/build.sh`). Ready-made builds are for all of mpv:
120 MB, with a licence in them that does not fit the GPL's version 3, and
an import of `vulkan-1.dll`, which only graphics drivers install. Ours is a
quarter of that. It has every decoder of FFmpeg, dav1d for AV1, subtitles
(libass, with Windows' fonts), sound through WASAPI and hardware decoding
(DXVA2, D3D11 and NVIDIA's), and leaves out what the app never asks for:
encoders, the network, discs, scripts, and Direct3D and Vulkan output, as
mpv draws through the window's OpenGL context. CI checks that the zip's
exe and DLL import nothing but Windows' own DLLs, then runs the zip's
program (the hidden `--bench` modes, on a picture and the videos in
`tests/fixtures/video`) under Mesa's llvmpipe, so that libmpv is seen to
load and play on Windows before a user tries. At start, `main` takes the
current folder out of the DLL search (`SetDllDirectoryW("")`, which keeps
PATH): "Open with" makes it the folder of the picture opened, where a
planted `mpv-2.dll` would otherwise load with the user's rights.

**Updates move files and overwrite none.** While the start screen is up, and
at most once a day (`state.json` has the time and the answer), a thread asks
GitHub's API for the newest release; a release whose package for this system
is not there yet does not count. HTTPS is rustls, checked against the
system's certificates, and the request holds nothing but the program's name.
On Update, `update::install` makes a work folder next to the program, which
shows that the folder can be written to and is on the same disk. Into it go
the package, checked by the size and SHA-256 in GitHub's answer, and its
files, by plain names only; then the new program is run with `--version`, so
one that this system cannot run never takes the old one's place. Then files
are renamed: the old ones into the work folder, the new ones into their
places, the program last. Windows lets a program that runs and a DLL in use
be renamed, but not deleted or overwritten. If a rename fails, those before
it are undone. The texts (`README.txt`, the licences) are replaced only in a
folder whose `README.txt` is the program's own: someone who keeps the exe
among other files has theirs left alone. With the state saved and the window
gone, `main` starts the new program (on Unix by `exec`). The next start
removes the work folder once the old program has ended. One that holds the
only copy of something, as nothing marks it as done, stays.

"Open with" on several selected files, and Enter on them, start the
program once for each file, all within a moment. A launch given paths and
no options first offers them, made absolute (the window's current folder
is not the launch's), over a named pipe of the user's own
(`\\.\pipe\InstantSlideshow-<session>-<SID>`; under its default access
rights other users' programs cannot write to it, and a launch hands over
only to a window that runs as the same user, since any program may make a
pipe of any name first); when a window takes them, the launch exits,
having let that window come to the front (`AllowSetForegroundWindow`).
Otherwise it makes the pipe (the first to do so wins) and, for 3 s after
it started, takes other launches' paths (`app/handoff.rs`), each with when
it came. Each is the user opening something: the window comes to the
front, restored if minimised, and `Burst` (`app/given.rs`) decides the rest.
Launches within 0.5 s of each other, the window's own first among them,
are one gesture and play one slideshow, the first of their paths that
plays (folders handed over together count as one), so Explorer's several files change the window once at most. A path
already on screen (the same file again, a file of the folder on screen, or
the list on screen), matched as sessions are, so letter case aside on
Windows, changes nothing. After a pause, a path that plays elsewhere
opens, as a launch of its own would: the latest open wins, even after the
user moved on. What cannot play, or plays elsewhere but did not open, is
named in a note. Later launches open windows of their own, as before, and
anything that fails leaves each launch to open its own. CI starts two
launches of the zip's program, with two files of one folder and then with
one file twice, to see the second hand over to the first, and the window
take it in with nothing to open or say.

**One settings file, many writers.** The window and the web server may run
at the same time. Every change goes through `Store::edit`, a locked
read-modify-write with an atomic save and a `.bak` copy, so neither drops the
other's changes. The window also writes only what it changed:

- A slideshow's checkpoint is merged (`State::merge`) against the session as
  the window last saved it. Only the fields that changed since then are
  written, and the position only if the file still has the same random
  order, so a restart or a new slide time from a phone survives. A session
  removed elsewhere stays removed.
- Checkpoints are written every 15 seconds and on leaving the slideshow or
  quitting, which SIGTERM, SIGINT and SIGHUP do as closing the window does.
  Windows ends a session without closing the window, so there the latest
  checkpoint is what stays.
- The start screen's settings are saved as the fields that changed
  (`Settings::apply_changes`), so a hand edit of another key survives, and a
  dragged slide time is saved once, when the drag ends.
- Before it opens or continues a slideshow, the window reads the file
  again, and the start screen rereads it every 5 seconds, so it never acts
  on a position the phone has moved on.

## The web view

`serve.rs` is a small blocking HTTP server: `tiny_http`, with a thread per
request, so a client that stops reading (a paused video, a phone that left
the network) or a decoder that panics holds up only its own request. It
builds each session's playlist with the same collection code as the window,
so positions mean the same file in both.

`--serve` runs it alone. "Play on phone" runs it inside the app
(`serve::PhoneView`, `app/phone.rs`): started by the first press, on the first
free port from 8765, and kept until the app ends. Turned off, it answers
data requests with 423, which the page shows and waits out: tiny_http leaves
requests on open connections hanging once its server is gone. The panel's list of
phones is who asked for something with the right token in the last 45 seconds, by
address and browser: a page on screen asks every 20, also while the phone view
is off, so phones still show when it is on again. When nothing changed on the
page, that request saves nothing (`still`), so a phone lying there cannot undo
what was watched elsewhere since. The link's `play` opens what was on screen,
which the recent list marks, so the QR code holds no path. The page then drops it
from its address, so a bookmark shows the list.

The token is read from `web_token.txt` for each request: a new link made in one
window ends the old one in every other, and in `--serve` without a `--token`.

- **Addressing.** Slides are addressed as session + position, and their
  pictures and videos as session + build + file id, never by path, so a URL
  cannot name an arbitrary file. A session's id holds its folders' paths, and
  is only compared with those of the saved sessions. When the window changes a
  slideshow's folders, the old id leads to the new ones for as long as the app
  runs, so a phone that plays it goes on.
- **Version check.** Each playlist has a `version` that changes whenever the
  position-to-file mapping changes, for example after a delete. A delete that
  carries a stale version gets 409, rather than trashing whatever now sits
  at that position; the slide leaves the playlist before its file goes to
  the trash, so a second delete of it gets 409 too. The page then reloads
  the playlist, naming the file it shows, and stays on that file. A page
  that already has every slide's details asks for nothing that could get a
  409, so its position saves, which go out at least every few seconds
  while the slides move on (one that names the same slide as the last, in
  a short loop, too, and the server writes nothing for it), are answered
  with the version, and a new one makes it reload the same way. A save
  names the file on screen, which is saved wherever it now is. A file id
  holds until the playlist is built again or its own file leaves (409), so
  a delete or undo of another file does not cut off a video that is
  playing.
- **Gone files.** A file that is no longer there to delete (another program
  deleted or moved it) leaves the playlist with nothing to undo, as in the
  window. So does one found gone while pages play, as a delete here would,
  so the version moves on: each position save looks at the files the page
  shows next (the one before the slide on screen, it and the next eight),
  outside the playlist's lock, and a request for a file's details or its
  picture finds its own file gone. The folder is then scanned again, for a
  file under a new name. Gone means nothing at the path at all, in a folder
  that is there: a file that is there but cannot be opened stays, so the
  next scan cannot list it again and again, and so do the files of a folder
  whose drive was unplugged. A list keeps its missing files in their
  places, as the window does; it changes when the list file does. The
  playlist remembers the 32 latest files it took out as gone, and position
  saves and opens look for them, outside the lock: one that is back (the
  window's Ctrl+Z, a restore from the trash, a move back) has the folder
  scanned again, so it plays again within a few seconds. Only a file
  there again counts, so a drive that cannot be reached starts no scan.
- **Undo.** The server remembers its 20 latest deletes. Undo names one of
  them, so a client cannot restore anything else from the trash. The page
  keeps them too, and after an undo offers the one before. An undo that
  fails while the file is still in the trash keeps its delete, here and in
  the window, to be tried again. On Linux the trash copies a file from a
  volume without a trash of its own (a disk mounted where the user cannot
  write) to the home trash, without its modified time, but only moves files
  back by renaming, which cannot cross filesystems or mount points (a bind
  mount of the same disk). So `ops::restore` copies those back itself, with
  the time `ops::delete` noted before the delete. Such a copy into the home
  trash stays there, without its record, when the file then cannot be
  removed, so `ops::delete` first checks that the file's folder lets it go
  (write and search rights, and the sticky bit). A failed rename leaves the
  empty file that claimed the name, in the disk's own trash (`.Trash-$uid`
  at the top of its mount, tried first) or the home one, so `ops::delete`
  removes whatever a failed delete still left in either. The disk's trash
  is looked for in each folder above the file's real path, rather than on
  every mount, which may be asleep. On Windows a restore first makes the
  file's folder again if it was removed, as Explorer's Restore and the
  trash crate on Linux do. A failure is told by its reason alone, after the
  file's name, never the trash crate's own text, which repeats the paths
  (on Windows it puts the file's path before the system's reason); the log
  has it all, once.
- **Rescans.** A folder opened again after five minutes, or a list file that
  changed, is read again in the background; the old playlist serves until
  the new one is swapped in. A playing page's position saves look for a
  changed list file too, and rescan a folder where a file was found gone
  or came back, but leave rescans by age to opens: a big folder is not
  read every five minutes while a phone plays it. A rescan that finds the
  same files in the same order keeps the old playlist, so clients keep
  their version. One during which a delete or undo began or finished is
  dropped, as its scan may have read the folder before the file left or
  came back; the next open scans again. An open of a slideshow made without a
  folder that can be read again waits for the new scan, so that it plays at
  once.
- **Access.** Every API call needs the token, given as `?k=`, the
  `X-Auth-Token` header or the cookie the page sets. Tokens are compared in
  constant time. Changes (POST) must carry a JSON body and must not come
  from another origin, so a page on another port of the same computer
  cannot act through the cookie.
- **Serving files.** Formats browsers show natively are served as they are,
  with ETag/304 and byte ranges for video seeking. A range is answered with
  at most 8 MB; the browser asks for the rest as it plays. Other formats are
  decoded and re-encoded as JPEG, or as PNG when they have alpha, two at a
  time, as one decode may take up to a gigabyte. A big JPEG XL waits for
  its turn without being one of the two, so smaller pictures convert
  meanwhile. A client is a page: its address and a random id it makes
  when it loads, which it adds to the addresses of the pictures the server
  converts (only those, as it keeps the browser's cache from sharing them
  with other pages), so two tabs or browsers on one device are two
  clients. Of those waiting, the newest a client asked for goes first, and
  clients take turns; but one passed over twice goes next, so a page that
  keeps asking for more cannot hold back the one it shows. One with two
  newer of its client waiting behind it is answered 503 without being
  decoded: the page wants only the slide on screen and one neighbour still
  to load, so it has moved on, and browsers give no sign that they dropped
  a picture. A page never shows that 503: while it still wants the slide
  (it came back to it), it asks again a second later, as the newest. The
  four latest conversions (up to 64 MB) are kept, so a page asking again,
  another page, or the one-byte probe of a page asking why a picture did
  not load is answered without converting it again; a failure is kept only
  for that probe. One asked for while its conversion is under way waits
  for that conversion rather than starting its own. Converted pictures are served with byte ranges too. The
  page preloads the next slide before the one before it, and loads a
  picture again once when it failed but the server sends it when asked
  why.

The page is `assets/web_ui.html`, one self-contained file compiled into the
binary with `include_str!`; its font (Noto Sans) comes from `fonts/` the
same way, as does the window's (Inter, ahead of egui's fonts and the
system's, which fill in other scripts), and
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
- **A new API call for the web view.** Add a route in `serve::route`. Files
  must be resolved through `Playlist::at` or `Playlist::file`, never from a
  client-supplied path.

## Tests

`cargo test` covers:
- natural ordering, the ordered index under random inserts and removals,
  and collection orders and filters;
- the scanner against real temporary trees (links, links into linked or
  hidden folders in every order, links past a folder that cannot be
  listed, unreadable folders), and of several folders, in each other, by
  links or missing, each file listed once;
- sets of folders: the same however spelled, their text, their names, and
  the folders that hold a file (`roots.rs`);
- list parsing (encodings and code pages, cleaned and relative lines);
- decoders (orientation in every container, scaled JPEG, size limits, big
  JPEG XL photos one at a time and what each colour type costs,
  animations and their loop lengths, also under another format's name,
  truncated and damaged files);
- the big-decode turn: held by another process through the lock file,
  taken in turns by two processes and in line by four, the process first
  in line going first unless it ends, a loader no longer asking leaving
  the line, decodes that wait going in the order they came and before one
  that asks, and the lock files next to the settings, in a folder of the
  user's own, also when this user cannot write them, deleted while open, or
  not opened at first;
- the loader's queue replacement, one size of a file at a time, and big
  decodes waiting in the queue for the turn by urgency, giving up when no
  longer wanted, and their place in line with them;
- the viewer keeping its slide, or its failure, across a rebuild, and the
  picture held before a video that opens, failed sharper decodes, vector
  zoom steps, which files count as failed, a deleted file that was already
  gone, a held seek bar keeping the slide, a slide the filter turns out not
  to show giving way, a filter that shows nothing saying so, a folder that
  is missing told of once, changed folders playing on from the slide on
  screen or the next that stays, and the counter placing no slide beyond its count (`app/viewer.rs`), where a
  seek in a video lands and when one that stopped, at its end or short of
  it or in a slow seek, counts as ended, and the length it then shows
  (`app/video.rs`), and an animation waiting for its decoder
  (`app/slides.rs`);
- presses and what follows them, as a table: each click on the picture
  stepping back at once, quick ones too (a double click is no fullscreen,
  which a user going back fast would get by mistake), but not after a
  press that only brought the window to the front or closed a menu; a
  burst of presses or taps that began on
  a control (Continue, a menu item, the fullscreen button, the bar) doing
  nothing however long, also when the window moved under it; and the rest
  of a burst going nowhere once its click took away what it hit: the
  window moved, another screen, a
  recent row removed, a menu, list or the scrubber closed, or a dialog
  closed over the window (`app/mod.rs`);
- the controls taking the pointer only where they are drawn, a tap
  setting the volume also once the finger lifted, but a click on a menu
  item over it not, and messages and toasts wrapped to the window, clear
  of each other (`app/chrome.rs`), and the start screen's help line staying
  in view however long the Recent list, and its title bar going fullscreen
  only when both clicks are on it (`app/picker.rs`);
- the store's edits, backup copy and legacy import, checkpoint merges and
  settings changes, and session summaries;
- opening (everything, from the file opened), reordering and the start
  screen's defaults, the start file and folder checked within a time
  limit, and on Windows following a shortcut (`app/source.rs`);
- several paths on the command line, of which the folders together or the
  first known to hold something to play opens, only launches with nothing
  but paths handing them over, and `--last` and `--serve` refusing them
  (`main.rs`), what paths other launches handed over open and say: in
  bursts, again, on screen, elsewhere, after the user moved on, unplayable,
  and in another letter case on Windows (`app/given.rs`), the hand-over's message, its
  paths made absolute (`app/handoff.rs`), and why libmpv did not load
  (`media/mpv.rs`);
- an update from a server of the test's own, in the place of a program that
  runs (`tests/update.rs`): downloads that are damaged, cut short or not the
  version they should be changing nothing, and cancelling; a swap that fails
  put back, work folders removed or kept (`update.rs`), and what the start
  screen says, which moves nothing on it (`app/updates.rs`, `app/picker.rs`);
- where the window opens (`app/place.rs`) and which character a key
  stands for in shortcuts;
- restoring from a trash on another filesystem or mount, with the file's
  own time, and a failed restore leaving nothing behind; a delete the
  file's folder refuses (or its sticky bit) never reaching the trash, what
  a failed delete left in the home trash or the disk's own removed, and
  trash errors said plainly, without Windows' item paths (`app/ops.rs`);
- the server's range parsing, tokens and ids, deletes and undos across
  rescans, a delete of a file already gone, position saves keeping the file
  on screen, files deleted or renamed elsewhere leaving before a page shows
  them, a list keeping its missing files and read again when written, saves
  that change nothing writing nothing, a folder that is not there keeping
  its files, several folders played as one, without one that is missing and
  with it again once it is back, failed undos kept for another try, which rescans are swapped
  in, files found gone coming back once put back, and a big conversion
  waiting for its turn without a place, the newest picture of a page going
  first, two pages on one address told apart, one passed over twice going
  next, one it moved on from giving up the turn, and conversions kept for a
  page asking again.

The window and the web page are checked by driving the real program. See
BENCHMARKS.md for the scripted runs, which double as end-to-end tests.
