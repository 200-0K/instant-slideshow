INSTANT SLIDESHOW
Plays the photos, GIFs and videos of any folder.

START
  Windows   Run instant-slideshow.exe. Keep libmpv-2.dll next to it: it plays
            your videos. If Windows says it protected your PC, click
            "More info", then "Run anyway".
  Linux     Run ./instant-slideshow. Videos need libmpv from your
            distribution: libmpv2 (Debian, Ubuntu), mpv-libs (Fedora) or
            mpv (Arch).

  Then drop a folder on the window.

UPDATES
  When a new version is out, the start screen shows an Update button. To turn
  the daily check off, use the menu at its top right.

KEYS
  Right, Left     next and previous slide
  Shift+Right     skip the rest of a PDF
  Space           pause, and play again
  [ and ]         shorter and longer slides
  1 2 3 0         only pictures, videos or animations; everything
  G               jump anywhere
  F               fullscreen
  Delete, Ctrl+Z  move the file to the Recycle Bin or Trash; undo
  Esc             back

ON YOUR PHONE
  Play a folder on the computer once. Then open a terminal in this folder and
  run
      .\instant-slideshow.exe --serve      (Windows)
      ./instant-slideshow --serve          (Linux)
  and scan the code it shows, with the phone on the same Wi-Fi.

MORE
  Guide      https://github.com/200-0K/instant-slideshow/blob/HEAD/docs/USAGE.md
  Problems   https://github.com/200-0K/instant-slideshow/issues

Free software under the GNU GPL, version 3 or later: see LICENSE. The licences
of the work it builds on are in THIRD-PARTY-NOTICES.txt.
