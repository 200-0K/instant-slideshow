# Settings

The app remembers the order, slide time and subfolder choice from the start
screen, the window's place, the volume, and where every slideshow stopped. A few
more settings are in a file you can edit.

## Where they are

Settings and sessions live in one file:

- Windows: `%APPDATA%\InstantSlideshow\state.json`
- Linux: `~/.config/instant-slideshow/state.json`

Delete it (and `state.json.bak`, the last good copy) to start afresh.

## Settings you can edit

They are under `settings` in that file. The app reads them when it starts, so
close it, change the file, and open it again.

| Key | Default | Meaning |
| --- | --- | --- |
| `cache_mb` | 384 | Memory for decoded slides, in megabytes (at least 64). |
| `animation_budget_mb` | 256 | Animations up to this size, in megabytes, are kept whole; longer ones stream. |
| `check_for_updates` | true | Ask GitHub once a day whether there is a newer version. The menu on the start screen has a checkbox for it. |
| `phones_can_delete` | true | Let the [web view](WEB-VIEW.md) move files to the Recycle Bin or Trash. The **Play on phone** panel has a checkbox for it. |
| `include_hidden` | false | Scan hidden files and folders. |
| `include_cloud_files` | false | Include OneDrive and other files that are not downloaded yet (showing them downloads them). On Windows the start screen has a checkbox for it. |

For example:

```json
{
  "settings": {
    "cache_mb": 1024,
    "include_hidden": true
  }
}
```

Your file has more keys than these. Change only the ones in the table.

A bigger `cache_mb` keeps more slides ready to go back to. A smaller one suits a
computer that is short of memory.

## Coming from the old Python version

The first run imports the old version's `recents.json` if it finds one next to
the program or in the current folder. To import one from elsewhere, run
`instant-slideshow --import FILE`.

## The other files in that folder

- **`log.txt`**: warnings, errors and crashes. If you report a problem, this is
  the file to look at. (It can name your files and folders, so read it before you
  post it.)
- **`web_token.txt`**: the secret in the [web view's](WEB-VIEW.md) link.
- **`state.json.bak`**: the last good copy of `state.json`, used if that one is
  ever damaged.
- **The `.lock` files** let windows and the web view take turns: at saving, and
  at decoding photos big enough to need gigabytes. On Windows the `big-decode`
  ones cannot be deleted while a window or the web view that decoded such a photo
  runs.

## When something goes wrong

On Windows, an error that stops the program at start-up shows in a message box.
A folder or file that cannot be opened shows on the start screen, on Windows and
Linux alike.
