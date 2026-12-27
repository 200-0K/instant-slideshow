<p align="center">
  <img src="assets/icon.png" width="120" alt="Instant Slideshow logo: a winking slide">
</p>

<h1 align="center">Instant Slideshow</h1>
<h3 align="center">A free photo and video slideshow app for Windows and Linux</h3>

<p align="center">Point it at a folder. Any folder. Yes, even <i>that</i> one.</p>

<p align="center">
  <a href="https://github.com/200-0K/instant-slideshow/releases/latest"><img src="https://img.shields.io/github/v/release/200-0K/instant-slideshow?label=download" alt="Latest release"></a>
  <a href="https://github.com/200-0K/instant-slideshow/actions/workflows/ci.yml"><img src="https://github.com/200-0K/instant-slideshow/actions/workflows/ci.yml/badge.svg?branch=master" alt="CI status"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/licence-GPL--3.0--or--later-green" alt="Licence: GPL-3.0-or-later"></a>
</p>

<p align="center">
  <img src="docs/images/demo.gif" alt="Instant Slideshow at real speed: Continue is clicked on a folder of 48,235 photos, the picture appears at once, the next slides follow, and a drag along the scrubber jumps from slide 30,688 to 10,701">
</p>

<p align="center">
  <sub>A folder of 48,235 files, recorded at real speed on a computer without a graphics card.</sub>
</p>

Drop a folder on the window and it starts playing: photos, GIFs and videos,
shuffled, with everything in the subfolders. The first picture shows while the
rest of the folder is still being read, so a drive with a million files starts
about as fast as last weekend's photos.

## Features

- Plays photos, GIFs and videos in one slideshow, and lets each video finish
- Plays [several folders](docs/USAGE.md#several-folders) as one, even from different drives
- Shows the first picture in 0.2 to 0.3 seconds, even from a million files ([measured](BENCHMARKS.md))
- Shuffles without repeats, or sorts by name, newest first or disk order
- Remembers where you stopped in every folder
- Deletes to the Recycle Bin or Trash while you watch, with undo
- Filters to only photos, only videos or only animations
- Plays on [your phone](#on-your-phone) over Wi-Fi
- Works as a [digital photo frame](docs/USAGE.md#as-a-digital-photo-frame)
- Tells you when there is a new version, and installs it when you click Update
- Needs no installer or account, and uploads nothing

<p align="center">
  <img src="docs/images/start-screen.png" width="80%" alt="The start screen: buttons to open folders or a file, the order and slide time, and a list of recent slideshows to continue">
</p>

## Download

Get the file for your system from the
**[latest release](https://github.com/200-0K/instant-slideshow/releases/latest)**:

| System | File | To start |
| --- | --- | --- |
| Windows 10 or 11, 64-bit | `instant-slideshow-windows-x86_64.zip` | Unzip it and run `instant-slideshow.exe` |
| Linux, x86-64 | `instant-slideshow-linux-x86_64.tar.gz` | Unpack it and run `./instant-slideshow` |

> [!NOTE]
> The app isn't code-signed, so Windows may say **"Windows protected your PC"**.
> Click **More info**, then **Run anyway**. If Smart App Control is on, Windows
> may block it without offering that button.

After that the app keeps itself current. Once a day it asks GitHub for the number
of the newest version, and if there is one it shows an **Update** button on the
start screen. Nothing installs without your click, and you can
[turn the check off](docs/USAGE.md#updating). (Version 2.0.0 can't do this yet, so
get the next one by hand.)

On Linux, videos need libmpv: `apt install libmpv2` on Debian and Ubuntu
(`libmpv1` on Ubuntu 22.04), `dnf install mpv-libs` on Fedora, `pacman -S mpv` on
Arch. Everything else works without it.

## On your phone

<p align="center">
  <img src="docs/images/phone.png" width="80%" alt="Two phones showing the web view: the list of slideshows, and a mountain photo playing with buttons for slide time, sound, home and delete">
</p>

1. While a slideshow plays, press the phone button at the top (or `P`).
2. Scan the QR code with a phone on the same Wi-Fi. The slideshow opens there, at
   the same picture.

Anyone with that link can watch your recent slideshows and, unless you turn that
off, delete files from them, so only share it with people you trust.
[More about the phone view](docs/WEB-VIEW.md).

## Keys

| Key | What it does |
| --- | --- |
| Right / Left | Next / previous slide (so do right and left click) |
| Space | Pause or play |
| `[` / `]` | Shorter / longer slides |
| `1` `2` `3` / `0` | Only photos, videos or animations / everything |
| `G` | Jump anywhere in the slideshow |
| `F` | Fullscreen |
| Delete / Ctrl+Z | Delete / undo |
| Esc | Back |

The [full guide](docs/USAGE.md) has the rest, and there are a few
[settings](docs/SETTINGS.md).

## Formats

- **Photos:** JPEG, HEIC (iPhone), PNG, WebP, AVIF, JPEG XL, TIFF, BMP, SVG,
  [some rarer ones](docs/USAGE.md#formats), and camera raw (through the preview in
  the file)
- **Artwork:** Photoshop (PSD, PSB), Illustrator, Krita, OpenRaster, OpenEXR
- **Documents:** PDF, one page after another
- **Animations:** GIF, WebP, APNG
- **Videos:** MP4, MKV, WebM, MOV, AVI and more, through [mpv](https://mpv.io)

## What it can't do

- Install on a Mac. There is no download, but it runs there if you
  [build it yourself](docs/BUILDING.md#on-a-mac).
- Play transitions or background music.
- Show Arabic and Hebrew file names in the right order. The files play fine.

## Contributing

Bug reports and ideas are welcome in the
[issues](https://github.com/200-0K/instant-slideshow/issues). For code, start with
[the contributing guide](.github/CONTRIBUTING.md), [how to build it](docs/BUILDING.md)
and [how it works](ARCHITECTURE.md). The short version is Rust 1.98 or newer, plus
[NASM](https://nasm.us) on Windows, and `cargo build --release`.

## Licence

[GPL-3.0-or-later](LICENSE). The demo photos are from [Unsplash](docs/images/CREDITS.md).
