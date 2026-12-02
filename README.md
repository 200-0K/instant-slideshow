# Instant Slideshow

A lightweight, borderless image slideshow viewer written in Python using Pygame. It reads image paths from a text file, shuffles them, and displays them with support for various formats including animated GIFs.

## Features

*   **Instant Start:** Reads paths directly from a text file (no pre-loading).
*   **Format Support:** JPG, PNG, BMP, WEBP, TIFF, PCX, TGA and **Animated GIFs** / animated WebP / APNG (streamed and prefetched in the background for near-instant playback). Phone photos are shown upright (EXIF orientation is applied).
*   **Smart Rendering:** Borderless window, automatic scaling, and centering.
*   **Font Support:** Handles filenames with CJK (Chinese/Japanese/Korean) characters and Emojis.
*   **Modern UI:** Minimalist overlay with transparent title bar, close button, "Open Folder", and "Open Media" buttons.
*   **Resume Session:** Remembers position and shuffle order per list. Continue exactly where you left off via `--last`, the picker's Continue button, or by clicking any recent list in the rich recent menu.
*   **Controls:** Keyboard and Mouse navigation.

## Installation

1.  Ensure you have Python 3.9 or newer installed.
2.  Install the required dependencies:

```bash
pip install -r requirements.txt
```

## Usage

### 1. Picker
Run the script without arguments to open the picker: resume a recent list, start one fresh, or browse for a new list file (using the duration and sort order shown at the bottom).

```bash
python slideshow.py
```

### 2. CLI Mode (Fast Start)
Pass the text file path directly. Defaults to 30 seconds per slide.

```bash
python slideshow.py "C:\path\to\list.txt"
```

### 3. Custom Duration
Specify the slide duration in seconds using the `-d` flag. Fractions such as `-d 0.5` work (minimum 0.1s, maximum 3600s) and are remembered for Continue.

```bash
python slideshow.py "C:\path\to\list.txt" -d 5
```

### 4. Sort Order
Specify the sort order using the `-s` flag. Options: `random` (default), `name`, or `file` (keeps the order of the list file).

```bash
python slideshow.py "C:\path\to\list.txt" -s name
```

### 5. Continue a Session
Resume any recent slideshow exactly where you left off: same list, saved duration/sort, same shuffled order, and the slide you were last viewing.

```bash
python slideshow.py --last
python slideshow.py "C:\path\to\list.txt" --last   # resume that particular list
```

Without `--last`, passing a list file starts it fresh (a new shuffle from slide 1). If the image you stopped on is no longer in the list, the slideshow resumes at the same slide number instead of starting over.

Or open the picker: the **Recent** list shows each saved slideshow with its filename, where you stopped (`42/1500 (3%)`), duration, sort order, and how long ago it was used. Click a row to resume it, or click the restart icon on the right to start that list fresh. The header **Continue** button is a shortcut for the most recent list. The current slide and shuffle order are saved per list and sort order in `recents.json` every 15 seconds while it moves and whenever the slideshow exits (close button or back button). `-d`/`-s` can be combined with `--last` to override the saved settings.

## Controls

| Input | Action |
| :--- | :--- |
| **Esc** | Nothing (disabled so it can't close the slideshow by accident) |
| **Space** | Pause / Resume |
| **Left Arrow** | Previous Image |
| **Right Arrow** | Next Image |
| **Left Click** | Previous Image (or interact with UI) |
| **Right Click** | Next Image |
| **Middle Click** | Pause / Resume |
| **Scroll Wheel** | Navigate Previous / Next (Adjust duration when hovering over timer) |
| **Drag Top** | Move Window |

## Web View (phone / LAN)

Open the picker's recents from any device on your Wi-Fi, with the same
ordering, duration and resume position as the desktop app.

```bash
python web_server.py
```

Or double-click `run_web.bat` (keeps the console open). The server prints a
secret URL for each LAN address, e.g. `http://192.168.1.20:8765/?k=…`. Open it
on your phone and bookmark it: the token is kept in `web_token.txt` so the
bookmark survives restarts. Every data request needs that token; the page
never serves files outside the slideshow lists.

It looks and behaves like the desktop app - same colours, font, icons and
controls - adapted for touch:

*   **Picker:** the same recents list as the desktop picker: file name, where
    you stopped (`stopped at 42/1500 (3%)`), duration, sort order and "time
    ago". **Continue** resumes the latest list; click a row to resume it, the
    restart icon to start it fresh (a new shuffle from slide 1), or the X to
    remove it. A list whose file is gone is greyed out, and clicking it removes
    it. The list refreshes itself.
*   **Viewer:** the desktop header - `Slide 3/120 - path`, `[PAUSED]`, the
    duration `- 30.0s +`, and the back, trash and open-image buttons.
    *   Mouse: left click previous, right click next, middle click pause,
        scroll wheel previous/next (over the duration it adjusts it). Arrow
        keys and Space work too.
    *   Touch: tap the left/right third of the screen for previous/next, the
        middle to pause; swipe left/right.
    *   Auto-advance waits for each image to load, and an animation longer than
        the slide duration plays through once first (up to 60s), as on the
        desktop.
*   **Delete:** the trash button moves the current image to the Recycle Bin
    straight away, like the desktop's (no confirmation). The list file on disk
    is never edited, so a deleted image only disappears from the current
    session. If the list file changed on the PC since the viewer loaded it,
    the delete is refused (nothing is trashed) and the list reloads, so you
    never delete a different image than the one on screen.
*   **Sync:** the position and duration are written back to `recents.json` and
    the list moves to the top of the recents, so the desktop app's Continue
    resumes where the phone stopped - and vice versa.
*   GIFs and animated WebP/PNG play natively in the browser; TIFF/PCX/TGA are
    converted to PNG on the fly.

Options: `--port 8765`, `--host 0.0.0.0`, `--token <value>`,
`--recents <path>`. For a different port, remember to open that port in
Windows Firewall (the first launch usually asks).

## UI Buttons
*   **Folder Icon:** Opens the file explorer to the current image's location.
*   **Image Icon:** Opens the current image/media in the default system viewer.
*   **X Icon:** Closes the application.
*   **Duration Controls:** +/- buttons to adjust slide duration on the fly.

## Development

```bash
pip install -r requirements-dev.txt
python -m pytest          # unit + live-HTTP + headless pygame tests
ruff check .
```

`slideshow_core.py` holds everything the two front ends share - list file
reading, slide ordering, resume positions and `recents.json` - so the desktop
app and the web view always agree. The tests run headless (`SDL_VIDEODRIVER`
is set to `dummy`) and never touch your real `recents.json`. They pass on
the minimum versions in `requirements.txt` (Python 3.9, Pillow 9.1, pygame
2.1.3) as well as current releases.
