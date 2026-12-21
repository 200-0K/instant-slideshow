# Instant Slideshow

A fast, minimal slideshow for folders of any size: photos, animations and
videos. It opens in about a tenth of a second and shows the first picture
while the folder is still being read, whether the folder holds a thousand
files or a million. It is written in Rust and draws with OpenGL.

- **Instant start.** The first slide shows after reading only the folders on
  the way to it; the rest of the scan continues in the background.
- **Formats.**
  - Stills: JPEG, PNG, WebP, AVIF, JPEG XL, TIFF, BMP, TGA, PCX, ICO, QOI,
    PNM and SVG, plus camera raw (via its embedded preview).
  - Animations: animated GIF, WebP and APNG.
  - Video: MP4, MKV, WebM, MOV, AVI, camcorder (MTS, M2TS, M2T, TOD, DV),
    DVD (VOB) and more, through libmpv with hardware decoding. Camcorder
    `.MOD` and `.ts` files are left out, because Go modules, tracker music
    and TypeScript share those names; rename them to `.mpg` and `.m2ts`.
  - Phone photos are shown upright.
- **Playback rules.** Each slide shows for its slide time. An animation or a
  video always plays to its end first, then loops until the slide time is up.
  A video file with only sound plays with its name on screen (silently when
  there is no sound device). Slides change instantly, with no transition.
  While a slideshow plays, the screen stays on (on Linux, through the
  desktop's screen saver).
- **Sources.** A folder (with or without subfolders; links and junctions to
  folders are followed, each folder once), a list of files
  (`.txt`, `.m3u`, `.m3u8`: one path or `file://` URI per line, `#` lines
  skipped), or one file (its folder plays, starting there).
- **Orders.** Random (reproducible), Name (natural, like Explorer), Date,
  and Native (disk order, or the list's own order).
- **Sessions.** Every folder or list, in each order, remembers where you
  stopped, and the start screen lists them. Changing the order in a
  slideshow keeps the picture on screen.
- **Bounded memory.** Decoded slides live in a fixed-size cache; long
  animations stream instead of filling memory; JPEG XL photos big enough
  to need gigabytes while they decode take turns, in the slideshow and the
  web view together.
- **Web view.** `--serve` lets a phone or tablet on the same network browse
  and play the same slideshows.

## Install

Download a build from the project's Releases page:

- **Windows:** unzip `instant-slideshow-windows-x86_64.zip` and run
  `instant-slideshow.exe`. `libmpv-2.dll` sits next to it for video, with
  the `vulkan-1.dll` it needs.
- **Linux:** unpack `instant-slideshow-linux-x86_64.tar.gz`. For video,
  install libmpv from your distribution:
  - Debian/Ubuntu: `apt install libmpv2`
  - Fedora: `dnf install mpv-libs`
  - Arch: `pacman -S mpv`

  The Open buttons use the desktop's file dialog, through xdg-desktop-portal
  or zenity; without either, drop a folder or file onto the window.

Without libmpv everything else still works; video slides show a short
message instead.

## Use

```
instant-slideshow                       # the start screen
instant-slideshow D:\Photos             # play a folder (and its subfolders)
instant-slideshow list.txt -d 5 -s name # a list file, 5 s per slide, by name
instant-slideshow photo.jpg             # that photo's folder, starting there
instant-slideshow --last                # continue the most recent slideshow
instant-slideshow --last -s name        # the same, by name, from the same picture
```

A folder or file you open shows everything in it, in the order, slide time
and choice of subfolders set on the start screen, unless options say
otherwise. A recent slideshow continued from the start screen, or with
`--last`, keeps its own, and its choice of what to show (videos only, say).

| Option | Meaning |
| --- | --- |
| `-d, --duration SECONDS` | Seconds per slide (0.1 to 3600). |
| `-s, --sort ORDER` | `random`, `name`, `date` or `native`. |
| `--no-recursive`, `--recursive` | Only the folder itself, or its subfolders too. |
| `--last` | Continue the most recent slideshow (in another order with `-s`). |
| `--import FILE` | Import sessions from the old version's `recents.json`. |
| `--serve` | Start the web view instead of the window (see below). |

You can also drop a folder or file onto the window, or a shortcut to one
on Windows. Of several at once, whether dropped onto the window or onto
the exe, sent to it from Explorer or given on the command line, the first
that holds something to play opens, with a note saying so: a list or
folder with no pictures or videos in it is passed over. Explorer's "Open
with" (or Enter) on several selected files starts the program once for
each; the window that opens first takes the others' files and they exit,
so one slideshow opens, not one per file. For 3 s after it opens, that
window also takes what you open next, and comes to the front: a file of
the slideshow it plays changes nothing, another that plays opens, and one
it cannot play is named in a note.

### Keys and mouse

| Input | Action |
| --- | --- |
| Right arrow, right click, wheel down | Next slide |
| Left arrow, left click, wheel up | Previous slide (each click at once, however quick) |
| Space, middle click | Pause or resume |
| Home / End | First / last slide |
| Page Up / Page Down | 100 slides back / forward |
| `[` / `]` | Shorter / longer slide time |
| `G` | Scrubber: jump anywhere in the slideshow; `G` or Esc closes it |
| `1` `2` `3` / `0` | Only images / videos / animations; `0` shows all |
| `+` `-`, Ctrl+wheel, Ctrl+0 | Zoom in, zoom out, reset (drag to pan) |
| `R` / Shift+`R` | Rotate the view |
| `M` | Mute video |
| Delete, Ctrl+Z | Move to the Recycle Bin or Trash; undo |
| Ctrl+C | Copy the picture (a video's path) |
| `O` | Open the file in its default app (Photos, say); the slideshow pauses |
| `F`, F11, double-click on the top bar | Fullscreen, and leave it; the slide stays as it was, a video included |
| Esc | Close the scrubber or a menu, leave fullscreen, or go back to the start screen |
| Ctrl+O | Start screen |
| Ctrl+Q, Ctrl+W | Quit |

The keys work in any keyboard layout. Letters are the ones on the keys,
except with a layout that has no Latin letters (Russian, Greek, Arabic and
so on): there, press the keys where the letters are on an English keyboard.
The number keys work without Shift, also on AZERTY, and `+` `-` `[` `]`
wherever the layout types them (AltGr+8 for `[` on a German keyboard, say).

USB sticks, memory cards and network drives have no Recycle Bin on Windows:
there, Delete asks before it deletes the file for good, which cannot be
undone.

Moving the mouse, or stepping through the slides yourself (arrow keys,
clicks, the wheel), shows the controls; they stay while the pointer is on
them. The counter in the top bar says where you are and how many there
are, and a line along the bar's bottom edge shows how far through you are.
The controls include a button back to the start screen, buttons for
Previous, Play or Pause and Next, opening the file in its default app,
Delete (to the Recycle Bin or Trash) and Undo (lit while there is a delete
to undo; in a window too narrow for them, the menu has these three), the
seek bar for
videos (the slide stays while its handle is held, and a video plays to its
end from where it is put), the slide time (click it for a choice, or scroll
over it), the order and what to show, and a menu with the actions above and
Include subfolders.
Changing the order or Include subfolders keeps the slide on screen as it
was, paused or playing. The taskbar shows the name of the folder or list
that is playing. On the start screen, Tab moves through the buttons and the
Recent list, and outlines the one that Enter or Space will press; with none
outlined, Enter continues the most recent slideshow.

On a touch screen, tap the left or right third of the picture, or swipe, to
go back or on. Tap the middle to show the controls, and again to pause.

### Web view (phones and tablets)

```
instant-slideshow --serve [--port 8765] [--host 0.0.0.0] [--token SECRET]
```

The server prints a link such as `http://192.168.1.20:8765/?k=…`, and in a
terminal also a QR code of it to scan with the phone's camera. The home
network (Wi-Fi or Ethernet) comes first, even when a VPN holds the default
route; Tailscale and ZeroTier addresses follow, and VPN tunnels and virtual
adapters (WSL, Hyper-V, Docker) are only named. On Windows, started from a
shortcut, it opens a console window for it; closing that window stops the
server. Open the link on a phone on the same network, then pick a slideshow
(of two with the same name, each shows the folder it is in):

- Tap the left or right third of the screen, or swipe, to go back or
  forward; tap the middle to pause. On a computer, the arrow keys, Space
  and Esc work as in the app.
- The `-` and `+` buttons change the slide time in the app's steps.
- The speaker button (or `M`) turns video sound on or off. Browsers start
  videos with sound only after a tap, so a video may start muted until you
  tap the speaker.
- The trash button moves the slide's file to the Recycle Bin or Trash; the
  message that follows has an Undo button, and after an undo, one for the
  delete before (except on macOS, where it asks first instead). An undo
  that fails while the file is still in the trash offers Retry. A file
  that was already gone (deleted on the PC, say) just leaves the slideshow.
- The screen stays on while a slideshow plays. Over the LAN link the page
  does it by playing a tiny silent video, which may pause music playing in
  another app.
- Positions are shared with the desktop app. A slide deleted from another
  phone or browser drops out within a few seconds, and so does a folder's
  file deleted or renamed in the app or a file manager (it comes back
  under its new name, and under its own name once put back, by an undo in
  the app, say). A list file written again is read again as soon.
- Formats browsers cannot show (TIFF, PCX, JPEG XL, raw, and so on) are
  converted on the fly.
- Videos play in the browser if it supports their format: MP4 and WebM
  almost always do.

The link's token is created once and kept in `web_token.txt` next to the
settings, so bookmarks keep working. Anyone with the link can view, and
delete, the slideshows in your recent list, so share it only with devices you
trust; the addresses of pictures opened from the page do not contain it. Use
`--host 127.0.0.1` to keep it to this computer.

### Settings

Settings and sessions live in one file:

- Windows: `%APPDATA%\InstantSlideshow\state.json`
- Linux: `~/.config/instant-slideshow/state.json`

Besides what the app changes itself, you can edit these settings:

| Key | Default | Meaning |
| --- | --- | --- |
| `cache_mb` | 384 | Memory for decoded slides. |
| `animation_budget_mb` | 256 | Animations up to this size are kept whole; longer ones stream. |
| `include_hidden` | false | Scan hidden files and folders. |
| `include_cloud_files` | false | Include OneDrive and other files that are not downloaded yet (showing them downloads them). On Windows the start screen has a checkbox for it. |

The first run imports the old Python version's `recents.json` if it finds one
next to the program or in the current folder.

Warnings, errors and crashes are written to `log.txt` in the same folder.
The `.lock` files there let windows and the web view take turns: at
saving, and at decoding photos big enough to need gigabytes. On Windows
the `big-decode` ones cannot be deleted while a window or the web view
that decoded such a photo runs.
On Windows, an error that stops the program at start-up shows in a message
box; a folder or file that cannot be opened shows on the start screen.

## Build from source

You need Rust 1.98 or newer. To build on Windows you also need
[NASM](https://nasm.us), for the AV1 decoder's assembly.

```
cargo build --release          # target/release/instant-slideshow
cargo test                     # unit tests
cargo clippy --all-targets     # lints
```

On Linux the binary links only against libc. X11 or Wayland, OpenGL and
libmpv are loaded at run time, so one build runs on any desktop. The
Windows exe has the C runtime built in (see `.cargo/config.toml`), so it
needs no Visual C++ Redistributable. `build.rs` gives it its icon
(`assets/icon.ico`) with the Windows SDK's `rc.exe`; when cross-building
with MinGW, `windres` does that.

Every push runs the tests on Windows and Linux in GitHub Actions and builds
the Windows zip (with libmpv from
[mpv-winbuild-cmake](https://github.com/shinchiro/mpv-winbuild-cmake), and
the [Vulkan loader](https://github.com/KhronosGroup/Vulkan-Loader) it
needs, built from source) and the Linux tarball. CI then runs the zip's
program on a Windows machine, with Mesa's software OpenGL standing in for
a graphics card: a picture and a video must each reach their first frame,
a short video must keep playing round, and 30 s of fast stepping through
videos of several sizes must leave memory level. To try a commit, open its
run on the Actions tab and download `instant-slideshow-windows-x86_64` from
the **Artifacts** section at the bottom of the run's page: a zip of the
program's folder (the Linux one holds the tarball, which keeps the program
executable). To publish a release, push a tag such as
`v2.0.0`: once the tests pass, both packages are attached to a GitHub
release. See `.github/workflows/ci.yml`.

## More

- [ARCHITECTURE.md](ARCHITECTURE.md): how it works, and how to extend it
  (a new format, order, action or setting).
- [BENCHMARKS.md](BENCHMARKS.md): measurements against the previous Python
  version, and how to repeat them.

## License

GPL-3.0-or-later. See [LICENSE](LICENSE).

Both packages hold `THIRD-PARTY-NOTICES.txt`: the licences of the Rust
crates and fonts built into the program, which
[cargo-about](https://github.com/EmbarkStudios/cargo-about) gathers as
`packaging/about.toml` and `packaging/about.hbs` say, then those that
cargo-about does not see (`packaging/program-notices.txt`): the Rust
standard library's, and the notices in rav1d's files, such as its
`x86inc.asm`'s. In the Windows zip,
those of the two libraries next to the exe come first
(`packaging/windows-notices.txt`): `libmpv-2.dll`, with where its
corresponding source is and the licences of its parts, which do not all
fit together (FFmpeg's GPL-3.0-or-later, OpenSSL's Apache-2.0 and a
GPL-2.0-only file of ZVBI's among them), and `vulkan-1.dll`, the Khronos
Vulkan loader, under Apache-2.0. Then come, from
`packaging/libmpv-licenses/`, a section for each library built into
`libmpv-2.dll`, with its source, commit, licence and copyright notices,
those of its files with other holders or terms, and the long licence
texts (GPL-2.0, LGPL, Apache-2.0, MPL-2.0) that the sections refer to.

Both libraries are pinned in `.github/workflows/ci.yml`, and the Windows
build fails if `packaging/windows-notices.txt` does not name the pin, or
`packaging/libmpv-licenses/RELEASE` the libmpv file. To move to another:

- **libmpv:** mpv-winbuild-cmake keeps only its latest 30 releases (about
  two months), so a pin that old no longer downloads and the Windows build
  says so. Pick a release and set `MPV_RELEASE`, `MPV_ASSET` (its
  `mpv-dev-x86_64-….7z`) and `MPV_SHA256` (that file's `sha256sum`). In the
  notices, change the release, the file, the commit of the release's tag
  (`git ls-remote https://github.com/shinchiro/mpv-winbuild-cmake
  refs/tags/RELEASE`), and the mpv and FFmpeg versions (`strings
  libmpv-2.dll | grep -E '^(mpv v|N-[0-9]+-g)'`). The build checks that
  `libmpv-2.dll` still imports nothing but Windows' own DLLs and
  `vulkan-1.dll`. Then redo `packaging/libmpv-licenses/` for the new
  build, and only then put the file's name in its `RELEASE`. The recipe
  builds most libraries from the head of their branch, so most sections
  change with every release. Diff the recipe's `packages/*.cmake` between
  the two releases' commits for libraries added or dropped. For each
  library, take the newest commit before the release's date (and check it
  against the library's version in `strings libmpv-2.dll`, where it has
  one), run `git diff OLD NEW -- FILES` on the files its section quotes,
  and carry over what changed and the new commit. Then look through the
  headers of the files the new build compiles that the section does not
  quote yet (`licensecheck -r --copyright`), for notices of other holders
  or under other licences. subrandr's crates come from its `Cargo.lock`,
  and the Rust standard library's commit is in the DLL's `/rustc/…` paths.
- **Vulkan loader:** set `VULKAN_LOADER_TAG` and `VULKAN_LOADER_COMMIT`
  (the tag's commit), and change both in the notices.
- **rav1d:** its notices in `packaging/program-notices.txt` are for the
  commit that `Cargo.toml` pins, and the notices job fails if they name
  another. Redo them from the new commit's `src/ext/x86/x86inc.asm`,
  `src/rust_api.rs` and the `src/x86/*.asm` its `build.rs` assembles.
- **Rust:** CI builds with the stable Rust of the day, whose standard
  library texts change little. Those in `packaging/program-notices.txt`
  are from the release they name: compare its files and its
  `library/Cargo.lock` with a newer release's now and then.
- **Crates:** a crate under a licence that `packaging/about.toml` does not
  accept stops the build until it is looked at, and so does one whose
  licence file there no longer has the checksum given.
