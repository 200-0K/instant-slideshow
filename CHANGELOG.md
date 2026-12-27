# Changes

What is new in each version. The files are on the
[releases page](https://github.com/200-0K/instant-slideshow/releases).

## 2.4.0

Play several folders as one slideshow.

- **Open folders.** Select several at once with Ctrl or Shift, or drop them on the window together. They can be on different drives.
- **Change them while it plays.** **Folders…** in the ☰ menu adds folders and takes them out, and the picture on screen stays. Include subfolders is there now too.
- **A drive that isn't connected** doesn't stop the slideshow. The app says which folder is missing and plays the rest.
- **See which folder a picture is in.** It is in small print under the file's name.
- Your phone plays them as well, as one slideshow like any other.

Several things dropped at once used to open only the first. Now all the folders among them play.

Fixed: a double-click on the file's name in the top bar goes fullscreen, as on the rest of the bar.

## 2.3.0

Watch on your phone with one click.

- **Play on phone.** Press the new phone button, or P, and scan the code on the screen with your phone's camera. The slideshow you were watching opens on the phone, at the same picture. No terminal needed.
- The phone and the computer must be on the same Wi-Fi, and the app must stay open while you watch. The computer stays awake meanwhile.
- The panel shows which phones are connected and what they play. **Continue here** picks up on the computer where a phone is.
- You decide what phones may do: untick **Phones can delete files**, make a **New link** to end the old one, or **Turn off** to shut them out. Nothing is on the network until you press the button.

Starting it from a terminal with `--serve` works as before.

## 2.2.0

The app now opens Photoshop files, PDFs and more.

- **Photoshop** (PSD, PSB) and **Illustrator** (AI saved with a PDF inside).
- **PDF**, one page after another. Each page gets its slide time. Shift+Right skips to the next file, and the app remembers the page you were on.
- **Krita and OpenRaster** (KRA, ORA), **JPEG 2000** (JP2), **OpenEXR and Radiance HDR**, **DDS**, **ICNS**, **SGI**, **XBM** and **XPM**.

All of them work in the web view too.

PDFs in your photo folders now play along with the photos. A PDF that needs a password can't be shown, and neither can GIMP's own files (XCF).

## 2.1.0

The app can now update itself.

- **Updates.** When a newer version is out, the start screen says so. Press **Update**: the app downloads it, checks it, puts it in place and starts again. Your settings and recent slideshows stay. If anything goes wrong, the version you have stays.
- **Quiet by default.** It asks GitHub at most once a day, only on the start screen, and never interrupts a slideshow. You can turn it off in the new menu at the top right, which also has "Check for updates now".

## 2.0.0

A new app, written from scratch in Rust to replace the old Python one.

- Plays photos, GIFs and videos in one slideshow, and lets each video finish.
- Shows the first picture while a big folder is still being read.
- Shuffles without repeats, or sorts by name, newest first or disk order.
- Remembers where you stopped in every folder.
- Deletes to the Recycle Bin or Trash while you watch, with undo.
- Shows HEIC photos from iPhones, along with JPEG, PNG, WebP, AVIF, JPEG XL, camera raw and more.
- Plays on your phone over Wi-Fi.

Coming from the Python version? Run `instant-slideshow --import recents.json` once to bring your old slideshows and your place in them.
