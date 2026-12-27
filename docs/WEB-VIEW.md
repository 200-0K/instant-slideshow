# Watch your slideshows on a phone or tablet

The web view plays your computer's slideshows in the browser of any phone,
tablet or computer on the same network. There is nothing to install on the
phone, and nothing is uploaded: the pictures come straight from your computer.

- [Start it](#start-it)
- [Without the window](#without-the-window)
- [On the phone](#on-the-phone)
- [Who can see it](#who-can-see-it)
- [What it shows, and how](#what-it-shows-and-how)
- [If the phone cannot connect](#if-the-phone-cannot-connect)

## Start it

1. Press the phone button at the top of the window. In a slideshow, `P` does it
   too.
2. With the phone on the same network, point its camera at the QR code and open
   the link. Or type the link that is shown beside it.

<p align="center">
  <img src="images/play-on-phone.png" width="80%" alt="The app's Play on phone panel: a QR code, the link, an iPhone that is connected with a Continue here button, and a checkbox to let phones delete files">
</p>

The slideshow opens on the phone at the picture that was on the screen, and the
computer stays paused there. If no phone comes, it goes on when you close the
panel. From the start screen, pick one of your recent slideshows on the phone.
(Of two with the same name, each shows the folder it is in.) A slideshow of
[several folders](USAGE.md#several-folders) is one of them; change its folders on
the computer.

The panel also has:

- **The connected phones**, each with the slideshow it plays and its picture.
  One that was locked or closed leaves the list within a minute.
- **Continue here** plays a phone's slideshow on the computer, from the phone's
  picture.
- **Copy link**, to send it to the phone some other way.
- **New link** makes the old one useless, also for phones connected now.
- **Turn off** shuts the phones out. When you press the phone button again, those
  still open carry on by themselves.
- **Phones can delete files:** take the tick away, and the delete button on the
  phones goes too.

The phone view stays on, with a blue dot on the button, until you turn it off or
close the app. The computer does not go to sleep while a phone is watching.
Nothing listens on the network before you first press the button.

If your computer is on several networks, the panel lets you choose one. The home
network (Wi-Fi or Ethernet) comes first, even when a VPN holds the default route.
Tailscale and ZeroTier addresses follow. VPN tunnels and virtual adapters (WSL,
Hyper-V, Docker) are left out.

## Without the window

The web view also runs by itself, on a computer without a screen, say. In a
terminal:

```
instant-slideshow --serve
```

On Windows, open the terminal in the app's folder and type
`.\instant-slideshow.exe --serve`. Or make a shortcut to the exe with `--serve`
at the end of its target: it then opens a console window for the server, and
closing that window stops it. In a terminal, Ctrl+C stops it.

The server prints a link such as `http://192.168.1.20:8765/?k=…` and, in a
terminal, a QR code of it. On several networks there are several links. The page
offers the slideshows in the app's Recent list, so play a folder in the app once
first.

```
instant-slideshow --serve [--port 8765] [--host 0.0.0.0] [--token SECRET]
```

| Option | Meaning |
| --- | --- |
| `--port` | The port to serve on. The default is 8765. |
| `--host` | The address to serve on. The default, `0.0.0.0`, is every network the computer is on; `127.0.0.1` keeps it to this computer. |
| `--token` | A secret of your own for the link: up to 128 characters out of `A-Z a-z 0-9 - _ . ~`. By default one is made for you and kept. |

## On the phone

- **Back and forward:** tap the left or right third of the screen, or swipe.
- **Pause:** tap the middle.
- **Slide time:** the `-` and `+` buttons change it in the app's steps.
- **Sound:** the speaker button (or `M`) turns video sound on or off. Browsers
  start videos with sound only after a tap, so a video may start muted until you
  tap the speaker.
- **Delete** (unless you turned it off in the app): the trash button moves the
  slide's file to the computer's Recycle Bin or Trash. The message that follows
  has an Undo button and, after an undo, one for the delete before (except when
  the server runs on macOS, where it asks first instead). An undo that fails
  while the file is still in the trash offers Retry. A file that was already gone
  (deleted on the PC, say) just leaves the slideshow.
- **Open image:** the picture button opens the file by itself.

On a computer, the arrow keys, Space and Esc work as in the app.

The screen stays on while a slideshow plays. Over the network link the page does
it by playing a tiny silent video, which may pause music playing in another app.

## Who can see it

Anyone with the link can view the slideshows in your recent list, **and delete
their files** unless you turn that off, so share it only with devices you trust.

- The secret in the link (its token) is created once and kept in `web_token.txt`
  next to the [settings](SETTINGS.md), so bookmarks keep working. To lock out
  everyone who has the old link, press **New link** in the panel. It counts for
  every open window too, and for a running `--serve`, unless that has a
  `--token` of its own: then start it again with another. Without the window,
  delete that file and start the server again.
- The addresses of pictures opened from the page do not contain the token.
- The link is plain `http`, not encrypted. That is fine on your own network;
  don't use it on a café's Wi-Fi, and don't open the port to the internet.
- With `--serve`, `--host 127.0.0.1` keeps the web view to this computer.

## What it shows, and how

- **Positions are shared with the desktop app.** Stop on the phone, carry on at
  the computer, or the other way round.
- **It keeps up with your files.** A slide deleted from another phone or browser
  drops out within a few seconds, and so does a folder's file deleted or renamed
  in the app or a file manager. It comes back under its new name, and under its
  own name once put back, by an undo in the app, say. A list file written again
  is read again as soon.
- **Pictures browsers cannot show** (Photoshop, PDF pages, TIFF, JPEG XL, raw, and so on) are
  converted on the fly.
- **Videos play in the browser** if it supports their format: MP4 and WebM almost
  always do.

## If the phone cannot connect

- Check that both are on the same network. Guest Wi-Fi often keeps devices apart,
  and so does mobile data.
- Keep the app open on the computer, and the computer awake.
- Let the app through the computer's firewall. Windows may ask the first time:
  choose Allow. If you chose Cancel, search the Start menu for "Allow an app
  through Windows Firewall" and tick Instant Slideshow there, for private and
  public networks: Windows counts many home networks as public.
- "Could not listen" (with `--serve`) means that the port is taken, perhaps by another copy that
  is already serving. Close it, or choose another with `--port`.
- "This link does not work" means that the link lost its secret, or that there is
  a new one. Scan the code again, or open the whole link shown on the computer,
  with the part after `?k=`.
