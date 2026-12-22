<p align="center">
  <img src="assets/icon.png" width="120" alt="Instant Slideshow logo">
</p>

<h1 align="center">Instant Slideshow</h1>
<h3 align="center">The photo and video slideshow app for Windows and Linux</h3>

<p align="center">Point it at a folder. Any folder. Yes, even <i>that</i> one.</p>

<p align="center">
  <a href="https://github.com/200-0K/instant-slideshow/releases/latest"><img src="https://img.shields.io/github/v/release/200-0K/instant-slideshow?label=download" alt="Latest release"></a>
  <a href="https://github.com/200-0K/instant-slideshow/actions/workflows/ci.yml"><img src="https://github.com/200-0K/instant-slideshow/actions/workflows/ci.yml/badge.svg" alt="CI status"></a>
  <img src="https://img.shields.io/badge/platform-Windows%20%7C%20Linux-blue" alt="Platforms: Windows and Linux">
  <a href="LICENSE"><img src="https://img.shields.io/badge/licence-GPL--3.0--or--later-green" alt="Licence: GPL-3.0-or-later"></a>
</p>

<p align="center">
  <a href="#download-for-windows-and-linux">Download</a> ·
  <a href="#watch-your-pcs-photos-on-your-phone">On your phone</a> ·
  <a href="#the-keys-that-matter">Keys</a> ·
  <a href="#questions-people-ask">Questions</a> ·
  <a href="docs/USAGE.md">Full guide</a>
</p>

<p align="center">
  <img src="docs/images/demo.gif" alt="Instant Slideshow at real speed: Continue is clicked on a folder of 48,235 photos, the picture appears at once, the next slides follow, and a drag along the scrubber jumps from slide 30,688 to 10,701">
</p>

<p align="center">
  <sub>Real speed, on a computer without a graphics card: a folder of 48,235 files, picked up where it stopped.</sub>
</p>

You know the folder. Ten years of holidays, three old phones, some GIFs, a few
videos nobody ever renamed. You don't want to organise it. You want to sit back
and watch it.

Instant Slideshow is a free, open-source slideshow app and image viewer for
exactly that. Drop the folder on the window and it plays: shuffled, subfolders
and all, whether it holds a thousand files or a million. It began as a small
Python script with one idea, *no waiting*, and is now rewritten in Rust.

## Why you might like it

- **It starts now.** The first picture is up while the rest of the folder is
  still being read. In [our benchmarks](BENCHMARKS.md), a folder of one million
  files showed its first picture 188 ms after launch (281 ms with nothing
  cached), on a test machine without a graphics card.
- **It plays everything in one go.** Photos, animated GIFs and videos share one
  slideshow, and a GIF or video always gets to finish before the next slide.
- **It shuffles like a deck of cards.** Random order shows every file once
  before it starts again. Or go by name, newest first, or disk order.
- **It keeps your place.** Every folder has its own bookmark. Come back next
  week, press Enter, carry on.
- **It comes to the sofa.** Scan a QR code and the same slideshows play
  [on your phone](#watch-your-pcs-photos-on-your-phone).
- **It forgives.** Delete moves a file to the Recycle Bin or Trash, and Ctrl+Z
  brings it back. Handy for weeding out the blurry ones as you watch.
- **It minds its own business.** No account, no ads, no tracking, no uploads.
  The controls fade away, and the screen stays awake while a slideshow plays.

<p align="center">
  <img src="docs/images/start-screen.png" width="80%" alt="The start screen: buttons to open a folder or a file, the order and slide time, and a list of recent slideshows to continue">
</p>

## Download for Windows and Linux

Both are on the **[latest release](https://github.com/200-0K/instant-slideshow/releases/latest)**
page. There is no installer: just unpack and run.

**Windows 10 and 11 (64-bit).** Download `instant-slideshow-windows-x86_64.zip`,
unzip it, and run `instant-slideshow.exe`. Keep the `.dll` files next to it: they
play your videos.

> [!NOTE]
> Windows may say **"Windows protected your PC"**. It says so about apps it
> hasn't met, and this one has no code-signing certificate to introduce itself
> with. Click **More info**, then **Run anyway**. Rather not take our word for
> it? [Build it yourself](#build-it-yourself). On PCs with Smart App Control
> switched on, Windows may block the app without offering that button.

**Linux (64-bit Intel or AMD; Ubuntu 22.04, or as recent).** Download
`instant-slideshow-linux-x86_64.tar.gz`, then:

```sh
tar xzf instant-slideshow-linux-x86_64.tar.gz
./instant-slideshow-linux-x86_64/instant-slideshow ~/Pictures
```

Videos need libmpv: `apt install libmpv2` on Debian and Ubuntu (`libmpv1` on
Ubuntu 22.04), `dnf install mpv-libs` on Fedora, `pacman -S mpv` on Arch. There is
no AUR, Flathub, Scoop or winget package. Packagers, you are very welcome.

## Watch your PC's photos on your phone

<p align="center">
  <img src="docs/images/phone.png" width="80%" alt="Two phones showing the web view: the list of slideshows, and a mountain photo playing with buttons for slide time, sound, home and delete">
</p>

Play a folder on the computer once, so that it is in your recent list. Then open
a terminal in the app's folder and run:

```sh
./instant-slideshow --serve           # on Windows: .\instant-slideshow.exe --serve
```

Up comes a QR code. Scan it with a phone or tablet on the same Wi-Fi, pick a
slideshow, and swipe. There is nothing to install on the phone and no cloud in
between: the pictures come straight from your computer.

Whoever has the link can watch your recent slideshows and delete files from
them, so treat it like a house key. More in the [web view guide](docs/WEB-VIEW.md).

## The keys that matter

| Press | To |
| --- | --- |
| Right arrow, or right-click | Go to the next slide |
| Left arrow, or left-click | Go back one |
| Space | Pause, and play again |
| `[` and `]` | Make slides shorter or longer |
| `1` `2` `3` `0` | Show only pictures, only videos, only animations, or everything |
| `G` | Jump anywhere in the slideshow |
| `F` | Go fullscreen |
| Delete, then Ctrl+Z | Bin it, then change your mind |
| Esc | Step back: out of fullscreen, then to the start screen |

The rest are in the [full guide](docs/USAGE.md), and the settings have
[a page of their own](docs/SETTINGS.md).

## Photos, GIFs and videos it plays

- **Photos:** JPEG, PNG, WebP, AVIF, JPEG XL, TIFF, BMP, SVG and
  [a few more](docs/USAGE.md#formats), plus camera raw files, shown through the
  preview stored inside them.
- **Animations:** GIF, WebP and APNG.
- **Videos:** MP4, MKV, WebM, MOV, AVI, camcorder and DVD files and more, thanks
  to [mpv](https://mpv.io).

## What it doesn't do

Better you hear it from us:

- **No HEIC.** iPhone photos saved in that format are skipped.
- **No macOS build**, no transitions and no background music. Slides change in a
  blink, and videos keep their own sound.
- **No editing, albums or tags.** It plays your folders; it doesn't manage them.
- **Arabic and Hebrew file names** show in the wrong order on screen. The files
  themselves play normally.

## Questions people ask

### How do I play a random slideshow of a folder and its subfolders?

Drop the folder on the window. Random order and subfolders are on from the
start; you can change both on the start screen.

### How do I change how long each photo stays?

Press `[` or `]`, or click the time in the top bar. It starts at 30 seconds and
goes from a tenth of a second to an hour.

### Can I use it as a digital photo frame?

Yes. Put it in fullscreen once and it stays that way. Then have the computer run
`instant-slideshow --last` when you log in, and it carries on by itself.

### Does it change or upload my photos?

No. Rotating and zooming change only what you see, and only Delete touches a
file. Nothing is uploaded, and the phone view runs only when you start it.

## Build it yourself

With [Rust](https://rustup.rs) 1.98 or newer (and [NASM](https://nasm.us) on
Windows), run `cargo build --release` in a clone of this repository. The app is
then in `target/release`. [docs/BUILDING.md](docs/BUILDING.md) has the rest.

## Lend a hand

Found a file that won't open, or something that annoys you?
[Open an issue](https://github.com/200-0K/instant-slideshow/issues). Write Rust?
[ARCHITECTURE.md](ARCHITECTURE.md) shows where a new format or key would go.

## Licence

[GPL-3.0-or-later](LICENSE). Each download lists the licences of the work it
builds on in `THIRD-PARTY-NOTICES.txt`. The photos in the pictures above are from
[Unsplash](docs/images/CREDITS.md).
