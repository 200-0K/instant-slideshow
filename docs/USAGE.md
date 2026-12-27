# The full guide to Instant Slideshow

Everything the app does. For a short introduction, see the
[README](../README.md).

- [Installing](#installing)
- [Updating](#updating)
- [Opening something](#opening-something)
- [Command line options](#command-line-options)
- [What it can play from](#what-it-can-play-from)
- [Several folders](#several-folders)
- [What is left out](#what-is-left-out)
- [Orders](#orders)
- [How slides are timed](#how-slides-are-timed)
- [Formats](#formats)
- [Keys and mouse](#keys-and-mouse)
- [The controls on screen](#the-controls-on-screen)
- [Touch screens](#touch-screens)
- [Deleting and undoing](#deleting-and-undoing)
- [Picking up where you stopped](#picking-up-where-you-stopped)
- [As a digital photo frame](#as-a-digital-photo-frame)
- [Several files at once](#several-files-at-once)
- [Big folders and memory](#big-folders-and-memory)

Elsewhere: [the web view for phones](WEB-VIEW.md), [settings](SETTINGS.md),
[building from source](BUILDING.md).

## Installing

Download a build from the
[latest release](https://github.com/200-0K/instant-slideshow/releases/latest).
There is no installer; the app runs from wherever you unpack it.

**Windows 10 and 11, 64-bit.** Unzip `instant-slideshow-windows-x86_64.zip` and
run `instant-slideshow.exe`. Keep `libmpv-2.dll` next to it: it plays the videos.

**Linux, x86-64.** Unpack `instant-slideshow-linux-x86_64.tar.gz`. For video,
install libmpv from your distribution:

- Debian and Ubuntu: `apt install libmpv2` (on Ubuntu 22.04, `libmpv1`)
- Fedora: `dnf install mpv-libs`
- Arch: `pacman -S mpv`

The Open buttons use the desktop's file dialog, through xdg-desktop-portal or
zenity. With neither, drop folders or a file onto the window instead.

Without libmpv everything else still works; video slides show a short message.

The app draws with OpenGL, and needs a graphics driver with OpenGL 3.3 or
OpenGL ES 3.0.

## Updating

When a newer version is out, the start screen says so next to its title. **What's
new** opens that version's page in your browser. **Update** downloads it, puts it
in the place of the one you have, and starts the app again. Your settings, your
recent slideshows and where they stopped stay as they are.

- **It leaves a slideshow alone.** If you start one while the update downloads, the
  update finishes quietly, and the start screen has a **Restart now** button when
  you come back.
- **It checks before it changes anything.** The download must match the checksum
  GitHub lists for it, and the new version must start on your computer. If either
  fails, you keep the version you have and the app says why.
- **It needs a folder it can write to.** If the app is somewhere it can't change,
  such as Program Files, the button opens the download page instead.

The app checks at most once a day, while the start screen is up. It asks GitHub for
the newest version and sends nothing about you or your files, though GitHub sees
your IP address, as any website does. To stop it, open the menu at the top right of
the start screen and clear **Check for updates once a day**. **Check for updates
now** is in the same menu, and so is the version you have. The
[web view](WEB-VIEW.md) never checks.

Version 2.0.0 and older can't update themselves: download the new version once, and
unpack it over the old one.

## Opening something

Start the app and you get the start screen: open folders or a file, or carry
on with a recent slideshow. You can also drop them onto the window or, on
Windows, onto a shortcut to the app.

Or say what you want from a terminal:

```
instant-slideshow                       # the start screen
instant-slideshow D:\Photos             # play a folder (and its subfolders)
instant-slideshow D:\Photos E:\Trips    # play both together
instant-slideshow list.txt -d 5 -s name # a list file, 5 s per slide, by name
instant-slideshow photo.jpg             # that photo's folder, starting there
instant-slideshow --last                # continue the most recent slideshow
instant-slideshow --last -s name        # the same, by name, from the same picture
```

What you open shows everything in it, in the order, slide time and
choice of subfolders set on the start screen, unless the options below say
otherwise. A recent slideshow that you continue, from the start screen or with
`--last`, keeps its own order, slide time and subfolders, and its choice of what
to show (videos only, say).

Out of the box, that is random order, 30 seconds a slide, subfolders included.

On the start screen, Tab moves through the buttons and the Recent list, and
outlines the one that Enter or Space will press. With none outlined, Enter
continues the most recent slideshow.

## Command line options

| Option | Meaning |
| --- | --- |
| `-d, --duration SECONDS` | Seconds per slide (0.1 to 3600). |
| `-s, --sort ORDER` | `random`, `name`, `date` or `native`: see [Orders](#orders). |
| `--no-recursive`, `--recursive` | Only the folders themselves, or their subfolders too. |
| `--last` | Continue the most recent slideshow (in another order with `-s`). |
| `--import FILE` | Import sessions from the old Python version's `recents.json`. |
| `--serve` | Start the web view without the window. It has its own options, `--port`, `--host` and `--token`: see [the web view](WEB-VIEW.md). |
| `-h, --help` and `-V, --version` | Help, and the version. |

## What it can play from

- **A folder**, with or without its subfolders. Links and junctions to folders
  are followed, and each folder plays once however many links lead to it.
- **[Several folders](#several-folders)**, as one slideshow.
- **One file.** Its folder plays, starting at that file.
- **A list of files**: a `.txt`, `.m3u` or `.m3u8` file with one path or
  `file://` URI per line. Lines that start with `#` are skipped, and a relative
  path starts from the list's own folder.

Lists are handy when a folder is not quite what you want. This makes one of
every JPEG under a folder:

```
dir /s /b D:\Photos\*.jpg > list.txt            Windows (Command Prompt)
find ~/Pictures -iname '*.jpg' > list.txt       Linux
```

## Several folders

**Open folders…** takes one or several: hold Ctrl or Shift to select them. Or
drop them on the window together. They play as one slideshow, which remembers
its place like any other and shows on the start screen as "Camera + Travel" or
"Camera + 2 more".

To change what plays, open **Folders…** in the ☰ menu:

<p align="center">
  <img src="images/folders.png" width="80%" alt="The Folders panel over a slideshow: three folders with their paths, a button on each to leave it out, an Add folders button and an Include subfolders checkbox">
</p>

- **Add folders…** adds more, from any drive. You can also drop them on the
  window while the panel is open.
- **×** leaves a folder out of the slideshow. No file is deleted.
- **Include subfolders** goes for all of them.

The picture on screen stays, unless its folder left. If you add folders to a
slideshow of one, that one stays on the start screen too, with its own place.

If a folder can't be found, because its drive isn't connected, say, the app
tells you and plays the rest. It plays again the next time you open the
slideshow with the drive connected.

By name, the folders play one after the other, in the order the panel lists
them. A folder inside another one doesn't play twice.

## What is left out

Hidden files and folders are left out, and so are OneDrive and other cloud
files that have not been downloaded yet. [Settings](SETTINGS.md) can bring both
in.

## Orders

| On screen | `--sort` | What it does |
| --- | --- | --- |
| Random | `random` | A shuffle: every file once, then round again. The slideshow keeps its shuffle, so it continues in the same order next time. **Start over** deals a new one. |
| Name | `name` | Natural order, like Explorer: `IMG_2` comes before `IMG_10`. |
| Newest first | `date` | By the date the file was last modified. |
| Disk order, or List order | `native` | As the files lie on the disk or, for a list, the list's own order. |

Changing the order in a slideshow keeps the picture on screen, paused or
playing as it was. So does changing its [folders](#several-folders), as long as the
picture's own folder stays.

## How slides are timed

- Each slide shows for its slide time.
- An animation or a video always plays to its end first, then loops until the
  slide time is up.
- A video file that has only sound plays with its name on screen (silently, if
  there is no sound device).
- Slides change instantly, with no transition.
- After the last slide, the slideshow starts again from the first.
- While a slideshow plays, the screen stays on. On Linux this goes through the
  desktop's screen saver.

## Formats

| Kind | What plays |
| --- | --- |
| Pictures | JPEG, HEIC (HEIF, HIF), PNG, WebP, AVIF, JPEG XL, JPEG 2000 (JP2, J2K, JPX, JPF, J2C, JPC), TIFF, BMP, SVG, TGA, PCX, ICO, ICNS, QOI, DDS, SGI, XBM, XPM and PNM (PBM, PGM, PPM) |
| Artwork | Photoshop (PSD, PSB), Illustrator (AI), Krita (KRA), OpenRaster (ORA), OpenEXR (EXR) and Radiance (HDR) |
| Documents | PDF |
| Camera raw | 3FR, ARW, CR2, CR3, CRW, DCR, DNG, ERF, IIQ, KDC, MEF, MOS, MRW, NEF, NRW, ORF, PEF, RAF, RW2, RWL, SR2, SRF, SRW and X3F, through the preview stored in the file |
| Animations | Animated GIF, WebP and APNG |
| Video | MP4, M4V, MKV, WebM, MOV, AVI, WMV, ASF, FLV, MPG, MPEG, OGV, 3GP, 3G2, camcorder files (MTS, M2TS, M2T, TOD, DV) and DVD files (VOB), through libmpv with hardware decoding |

Phone photos are shown upright.

**PDF pages turn like slides.** Each page gets its slide time, and the next file
follows the last page. Shift+Right skips the rest of a long one. A PDF that needs
a password can't be shown.

**Artwork shows as its program last saved it.** The layers themselves aren't
read, so these need the finished picture in the file, which their programs store
unless told not to:

- Photoshop: "Maximize Compatibility". Without it you see the small preview, if
  the file has one.
- Illustrator: "Create PDF Compatible File".
- OpenEXR: plain red, green and blue channels, not just named layers.

GIMP's XCF files hold only layers, so they don't play. Export them as PNG.

**Left out: camcorder `.MOD` and `.ts` files.** Go modules, tracker music and
TypeScript share those names, and only opening every file would tell them apart.
Rename yours to `.mpg` and `.m2ts` and they play.

## Keys and mouse

| Input | Action |
| --- | --- |
| Right arrow, right click, wheel down | Next slide |
| Left arrow, left click, wheel up | Previous slide (each click at once, however quick) |
| Forward and Back buttons of a mouse | Next and previous slide |
| Shift+Right / Shift+Left | Next / previous file, past the other pages of a PDF |
| Space, middle click | Pause or resume |
| Home / End | First / last slide (in a PDF, press again for its first / last page) |
| Page Up / Page Down | 100 slides back / forward |
| `[` / `]` | Shorter / longer slide time |
| `G` | Scrubber: jump anywhere in the slideshow; `G` or Esc closes it |
| `1` `2` `3` / `0` | Only images / videos / animations; `0` shows all |
| `+` `-`, Ctrl+wheel, Ctrl+0 | Zoom in, zoom out, reset (drag to move a zoomed picture) |
| `R` / Shift+`R` | Rotate the view clockwise / anticlockwise (the file stays as it is) |
| `M` | Mute video |
| Delete, Ctrl+Z | Move to the Recycle Bin or Trash; undo |
| Ctrl+C | Copy the picture (for a video, its path) |
| `O` | Open the file in its default app (Photos, say); the slideshow pauses |
| `P` | [Play on a phone](WEB-VIEW.md): shows a code to scan |
| `F`, F11, double-click on the top bar | Fullscreen, and leave it; the slide stays as it was, a video included |
| Esc | Close the scrubber, a menu or the phone's code, leave fullscreen, or go back to the start screen |
| Ctrl+O | Start screen |
| Ctrl+Q, Ctrl+W | Quit |

**On any keyboard layout.** Letters are the ones printed on the keys. If your
layout has no Latin letters (Russian, Greek, Arabic and so on), press the keys
where the letters are on an English keyboard. The number keys work without
Shift, on AZERTY too, and `+` `-` `[` `]` work wherever your layout types them
(AltGr+8 for `[` on a German keyboard, say).

## The controls on screen

Move the mouse, or step through the slides yourself (arrow keys, clicks, the
wheel), and the controls appear. They stay while the pointer is on them, then
fade.

The top bar shows the file's name and a counter: where you are, and how many
there are. Below the name is the folder it is in, from the one you are playing
(`Travel › Rome`). A line along the bar's bottom edge shows how far through
you are. On the bar are:

- a button back to the start screen;
- Previous, Play or Pause, and Next;
- open the file in its default app;
- play on a phone, with a blue dot while [the phone view](WEB-VIEW.md) is on;
- Delete (to the Recycle Bin or Trash), and Undo, which lights up when there is
  a delete to undo;
- the slide time: click it for a choice, or scroll over it;
- the order, and what to show;
- a menu: Start screen, Jump to, Folders, Copy picture, Open in the
  default app, Show in folder, Play on phone, Rotate, Delete and Undo.

In a window too narrow for all of them, Previous and Next make way (the keys
still work), and the order and what to show move into the menu.

Videos get a seek bar at the bottom, with the volume beside it. The slide stays
while you hold the seek bar's handle, and the video then plays to its end from
where you let go.

The taskbar shows the name of the folders or list that are playing.

## Touch screens

- Tap the left or right third of the picture, or swipe, to go back or on.
- Tap the middle to show the controls, and again to pause.

## Deleting and undoing

Delete moves the file to the Recycle Bin or Trash, and Ctrl+Z puts it back.

USB sticks, memory cards and network drives have no Recycle Bin on Windows.
There, Delete asks first, because it then deletes the file for good, and that
cannot be undone.

## Picking up where you stopped

Every slideshow, in each order, remembers where you stopped, and the start
screen lists them, up to the 50 most recent. The same folder by name and in
random order counts as two slideshows, each with its own place.

Positions are shared with [the web view](WEB-VIEW.md), so you can start on the
computer and continue on a phone.

## As a digital photo frame

Play your folder, set the slide time, and switch to fullscreen once: the app
opens fullscreen from then on. Then have the computer run
`instant-slideshow --last` when you log in. It continues the same slideshow from
where it stopped, and keeps the screen on while it plays.

## Several files at once

**Drop or pass several things**, onto the window or the exe, from Explorer's
Send to, or on the command line, and the folders among them play together. If
there are none, the first file or list that holds something to play opens. A note
names what was left out.

**Explorer's "Open with"** (or Enter) on several selected files starts the
program once for each. The window that opens first takes the others' files and
they exit, so one slideshow opens, not one per file. For 3 seconds after it
opens, that window also takes whatever you open next, and comes to the front:

- a file of the slideshow it plays changes nothing;
- another that plays, opens;
- one it cannot play is named in a note.

## Big folders and memory

The first slide shows after reading only the folders on the way to it. The rest
of the scan carries on in the background, and the counter grows as it goes.

Memory stays bounded however large the folder or its files:

- Decoded slides live in a cache of a fixed size, which you can
  [change](SETTINGS.md).
- Long animations stream, rather than fill memory.
- JPEG XL photos so big that they need gigabytes while they decode take turns,
  in the slideshow and the web view together.

[BENCHMARKS.md](../BENCHMARKS.md) has the measurements, and
[ARCHITECTURE.md](../ARCHITECTURE.md) how it works.
