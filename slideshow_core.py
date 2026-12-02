"""State and playlist logic shared by the desktop app and the web server.

Everything here is free of pygame, so web_server.py can import it without
pulling in a display.  Both front ends read the same list files and the same
recents.json, and keeping the rules in one place is what keeps their slide
order and resume positions identical.

recents.json is a list of entries, most recently used first:

    {"path": <list file>, "last_used": <ISO time>, "duration": <seconds>,
     "sort": "random" | "name" | "file", "seed": <int> | null,
     "last_image": <path> | null, "last_index": <int> | null,
     "total": <int> | null}

An entry is a *session*: the same list file played with two sort orders is
two entries, each with its own position.
"""

import codecs
import errno
import json
import math
import mmap
import os
import random
import shutil
import threading
import time
from contextlib import contextmanager
from datetime import datetime

if os.name == 'nt':
    import msvcrt
else:
    import fcntl

from colorama import Fore

SCRIPT_DIR = os.path.dirname(os.path.abspath(__file__))
# Module attribute rather than a constant: web_server.py --recents rebinds it,
# and every function below resolves it at call time.
RECENTS_FILE = os.path.join(SCRIPT_DIR, 'recents.json')
LEGACY_STATE_FILE = os.path.join(SCRIPT_DIR, 'last_selected_list.txt')
# The bundled font: the desktop draws with it and the web page loads it.
FONT_PATH = os.path.join(SCRIPT_DIR, 'fonts', 'Noto_Sans', 'NotoSans-Regular.ttf')
MAX_RECENTS = 50

SORT_ORDERS = ('random', 'name', 'file')
DEFAULT_SORT = 'random'

# Seconds.  The floor only exists to stop 0 or a negative from turning the
# slide timer into "advance every frame"; sub-second values from -d are kept.
DEFAULT_DURATION = 30
MIN_DURATION = 0.1
MAX_DURATION = 3600

# How long a slide may be decoding before the centred "Loading..." indicator
# appears.  Short enough to catch a slow photo, long enough that quick ones
# don't flash a spinner.
LOADER_DELAY_MS = 120

VALID_EXTENSIONS = ('.jpg', '.jpeg', '.png', '.gif', '.bmp', '.tiff', '.tif',
                    '.webp', '.pcx', '.tga')

# Read-modify-write cycles on recents.json are serialised (see edit_recents):
# by this lock between the web server's request threads, and by an OS lock on
# recents.json.lock between the desktop app and the web server.  Without it
# two writers both read, both change different entries, and the second save
# silently drops the first one's change.
_recents_lock = threading.Lock()
_LOCK_TIMEOUT = 2.0
# errnos that mean "another process holds it", worth waiting out.  Anything
# else (ENOLCK/EOPNOTSUPP on some network mounts) won't change on retry.
_LOCK_BUSY = {errno.EAGAIN, errno.EWOULDBLOCK, errno.EACCES,
              getattr(errno, 'EDEADLOCK', errno.EDEADLK)}
_locking_unsupported = False


def warn(message):
    print(f'{Fore.YELLOW}{message}{Fore.RESET}')


# --- Values ------------------------------------------------------------------

def normalize_path(path):
    """Comparison key for a path: absolute and, on Windows, case-folded."""
    return os.path.normcase(os.path.abspath(path))


def clamp_duration(seconds):
    """Slide duration in seconds as a float within [MIN, MAX]."""
    try:
        seconds = float(seconds)
    except (TypeError, ValueError):
        seconds = float(DEFAULT_DURATION)
    if math.isnan(seconds):
        seconds = float(DEFAULT_DURATION)
    return min(MAX_DURATION, max(MIN_DURATION, seconds))


def step_duration(seconds, steps):
    """Move a duration by whole seconds, as the +/- controls and wheel do.

    Steps stop at 1s, but never raise a shorter duration set with -d:
    stepping down from 0.5s leaves it at 0.5s.
    """
    floor = min(seconds, 1)
    return max(floor, min(MAX_DURATION, seconds + steps))


def duration_for_storage(seconds):
    """A clamped duration as recents.json stores it: 30, not 30.0."""
    seconds = round(clamp_duration(seconds), 3)
    return int(seconds) if seconds.is_integer() else seconds


def _optional_int(value):
    if isinstance(value, bool):
        return None
    if isinstance(value, int):
        return value
    if isinstance(value, float) and value.is_integer():
        return int(value)
    return None


def _optional_str(value):
    return value if isinstance(value, str) and value else None


def clean_entry(item):
    """A well-formed recents entry built from untrusted JSON, or None.

    recents.json is written by two programs and can be hand-edited, so every
    field is checked here once instead of at each use: a string where a
    number belongs used to raise TypeError deep inside the picker or turn
    every web request into a 500.
    """
    if not isinstance(item, dict):
        return None
    path = _optional_str(item.get('path'))
    if path is None:
        return None
    sort = item.get('sort')
    if sort not in SORT_ORDERS:
        sort = DEFAULT_SORT
    last_used = item.get('last_used')
    total = _optional_int(item.get('total'))
    last_index = _optional_int(item.get('last_index'))
    if last_index is not None and last_index < 0:
        last_index = None
    return {
        'path': path,
        'last_used': last_used if isinstance(last_used, str) else '',
        'duration': duration_for_storage(item.get('duration', DEFAULT_DURATION)),
        'sort': sort,
        'seed': _optional_int(item.get('seed')),
        'last_image': _optional_str(item.get('last_image')),
        'last_index': last_index,
        'total': total if total is not None and total >= 0 else None,
    }


def same_session(entry, path, sort=None):
    """True when entry is the session for this list file (and sort, if given)."""
    if normalize_path(entry['path']) != normalize_path(path):
        return False
    return sort is None or entry['sort'] == sort


def find_entry(recents, path, sort=None):
    return next((r for r in recents if same_session(r, path, sort)), None)


def now_iso():
    return datetime.now().isoformat(timespec='seconds')


# --- recents.json I/O --------------------------------------------------------

def read_recents_file(path):
    """Parse one recents file into cleaned entries, or None if unusable."""
    with open(path, encoding='utf-8') as f:
        data = json.load(f)
    if not isinstance(data, list):
        return None
    return [e for e in map(clean_entry, data) if e is not None]


def load_recents():
    """Load the recents list, falling back to the .bak copy save keeps.

    A missing file is an empty list.  A corrupt or truncated one (power loss
    mid-write on an older version, a bad hand edit) falls back to the backup
    instead of throwing the history away.
    """
    path = RECENTS_FILE
    backup = f'{path}.bak'
    if os.path.exists(path):
        try:
            cleaned = read_recents_file(path)
            if cleaned is not None:
                return cleaned
            warn(f'Warning: {os.path.basename(path)} has unexpected contents.')
        except (OSError, ValueError) as e:
            warn(f'Warning: could not read {os.path.basename(path)}: {e}')
    if os.path.exists(backup):
        try:
            recovered = read_recents_file(backup)
            if recovered is not None:
                warn('Recovered recents from backup.')
                return recovered
        except (OSError, ValueError) as e:
            warn(f'Warning: backup unreadable too: {e}')
    return []


def _replace(src, dst):
    """os.replace that rides out a brief Windows sharing violation.

    Replacing a file that another process has open for reading (the other
    app loading recents.json at that moment) fails on Windows with
    PermissionError; the reader is done within milliseconds.
    """
    for attempt in range(10):
        try:
            os.replace(src, dst)
            return
        except PermissionError:
            if os.name != 'nt' or attempt == 9:
                raise
            time.sleep(0.02)


def save_recents(recents):
    """Write recents.json atomically; returns True on success.

    The data goes to a temp file in the same directory, is flushed to disk,
    and is renamed over the real file, so a reader sees the whole old file or
    the whole new one.  Callers that read first go through edit_recents,
    whose lock is also what keeps two writers off the one temp file; a temp
    file left by a killed writer is simply overwritten by the next save.
    """
    path = RECENTS_FILE
    tmp = f'{path}.tmp'
    data = json.dumps(recents[:MAX_RECENTS], indent=2, ensure_ascii=False)
    try:
        with open(tmp, 'w', encoding='utf-8') as f:
            f.write(data)
            f.flush()
            os.fsync(f.fileno())   # survive power loss, not just process death
        if os.path.exists(path):
            try:
                # Keep the last good copy for load_recents to fall back on.
                shutil.copy2(path, f'{path}.bak')
            except OSError:
                pass
        _replace(tmp, path)
        return True
    except OSError as e:
        warn(f'Warning: could not save {os.path.basename(path)}: {e}')
        return False


@contextmanager
def _interprocess_lock():
    """Exclusive OS lock on recents.json.lock, shared with the other app.

    Best effort: if it can't be had within _LOCK_TIMEOUT (a stuck process)
    the edit goes ahead unlocked rather than losing the save altogether.  A
    filesystem that can't lock at all fails at once, and is not asked again.
    """
    global _locking_unsupported
    fd = None
    if not _locking_unsupported:
        try:
            fd = os.open(f'{RECENTS_FILE}.lock', os.O_RDWR | os.O_CREAT, 0o600)
            deadline = time.monotonic() + _LOCK_TIMEOUT
            while True:
                try:
                    if os.name == 'nt':
                        msvcrt.locking(fd, msvcrt.LK_NBLCK, 1)
                    else:
                        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    break
                except OSError as e:
                    if e.errno not in _LOCK_BUSY:
                        _locking_unsupported = True
                        raise
                    if time.monotonic() > deadline:
                        raise
                    time.sleep(0.01)
        except OSError as e:
            warn(f'Warning: could not lock {os.path.basename(RECENTS_FILE)}: {e}')
            if fd is not None:
                os.close(fd)
            fd = None
    try:
        yield
    finally:
        if fd is not None:
            try:
                if os.name == 'nt':
                    msvcrt.locking(fd, msvcrt.LK_UNLCK, 1)
            finally:
                os.close(fd)     # closing also releases a flock


@contextmanager
def edit_recents():
    """Load recents for changing in place; saves on exit if anything changed.

        with edit_recents() as recents:
            recents.insert(0, entry)

    The whole cycle holds the locks above, so concurrent edits - other
    request threads, or the other app - apply one after the other.  Not
    reentrant.  An exception inside the block discards the edit.
    """
    with _recents_lock, _interprocess_lock():
        recents = load_recents()
        before = [dict(e) for e in recents]
        yield recents
        if recents != before:
            save_recents(recents)


def migrate_legacy_state():
    """Turn the pre-recents last_selected_list.txt into a recents entry."""
    if not os.path.exists(LEGACY_STATE_FILE):
        return
    try:
        with open(LEGACY_STATE_FILE, encoding='utf-8') as f:
            legacy_path = f.read().strip()
        if legacy_path:
            with edit_recents() as recents:
                if not recents:
                    recents.append(clean_entry({'path': legacy_path,
                                                'last_used': now_iso()}))
                    print('Migrated legacy state file to recents.json')
    except OSError as e:
        warn(f'Warning: could not migrate legacy state file: {e}')
    try:
        os.remove(LEGACY_STATE_FILE)
    except OSError:
        pass


def upsert_session(path, sort, create=False, **fields):
    """Record a session's settings/position and move it to the top.

    Used by both apps whenever a slideshow starts or checkpoints.  Moving the
    entry to the top and stamping last_used is what makes "Continue" (the
    first entry) resume whatever was watched last, on either device.  Without
    `create` a session that is no longer in recents is left alone; returns
    whether an entry was written.
    """
    path = os.path.abspath(path)
    with edit_recents() as recents:
        entry = find_entry(recents, path, sort)
        if entry is None:
            if not create:
                return False
            entry = clean_entry({'path': path, 'sort': sort})
        else:
            recents.remove(entry)
        entry.update(fields)
        entry['last_used'] = now_iso()
        if 'duration' in fields:
            entry['duration'] = duration_for_storage(fields['duration'])
        recents.insert(0, entry)
    return True


def remove_session(path, sort):
    """Drop one session from recents.json; returns the remaining list."""
    with edit_recents() as recents:
        entry = find_entry(recents, path, sort)
        if entry is not None:
            recents.remove(entry)
    return recents


def ensure_seed(path, sort):
    """The session's shuffle seed, generating and saving one if it has none.

    A random-order session must keep one seed for its whole life, or every
    rebuild deals the slides out in a new order and saved indices point at
    different files.  Check and write happen under the lock: two requests
    that both saw "no seed" used to save different ones, and each built its
    playlist from its own.  Returns None for an unknown session.
    """
    with edit_recents() as recents:
        entry = find_entry(recents, path, sort)
        if entry is None:
            return None
        if entry['seed'] is None:
            entry['seed'] = random.randrange(2**31)
    return entry['seed']


# --- Display text -------------------------------------------------------------

def format_ago(iso, now=None):
    """Friendly relative time ('5m ago') for an ISO-8601 timestamp."""
    if not iso:
        return ''
    try:
        then = datetime.fromisoformat(iso)
        delta = (now or datetime.now()) - then
    except (TypeError, ValueError):
        return ''
    seconds = max(0, int(delta.total_seconds()))
    if seconds < 60:
        return 'just now'
    if seconds < 3600:
        return f'{seconds // 60}m ago'
    if seconds < 86400:
        return f'{seconds // 3600}h ago'
    if seconds < 2592000:
        return f'{seconds // 86400}d ago'
    return then.strftime('%Y-%m-%d')


def progress_percent(entry):
    """Rounded percentage through the list, or None if not started."""
    total = entry['total']
    if entry['last_image'] is None or not total:
        return None
    return int(round((entry['last_index'] or 0) / total * 100))


def row_name(entry):
    """A recents row's title: the list file's name."""
    return os.path.basename(entry['path']) or entry['path']


def row_details(entry, exists):
    """The hover lines for a recents row: where the list is, and its settings."""
    lines = [entry['path'] + ('' if exists else '  (missing \u2014 click to remove)')]
    if entry['last_used']:
        lines.append(f"last used: {entry['last_used']} | saved: {entry['duration']}s {entry['sort']}")
    return lines


def row_meta(entry):
    """The one-line summary shown under a recents row on both front ends.

    Takes a cleaned entry (see clean_entry), so every field is present.
    """
    total = entry['total']
    parts = []
    if entry['last_image'] is None:
        if total:
            parts.append(f'{total} images')
        parts.append('not started')
    elif entry['last_index'] is not None and total:
        parts.append(f"stopped at {entry['last_index'] + 1}/{total} "
                     f'({progress_percent(entry)}%)')
    elif total:
        parts.append(f'{total} images')
    parts += [f"{entry['duration']}s", entry['sort']]
    ago = format_ago(entry['last_used'])
    if ago:
        parts.append(ago)
    return ' • '.join(parts)


# --- Images -------------------------------------------------------------------

EXIF_ORIENTATION = 0x0112


def exif_orientation(im):
    """EXIF orientation (1-8) of a Pillow image, 1 when absent or unreadable."""
    try:
        return im.getexif().get(EXIF_ORIENTATION, 1)
    except Exception:       # malformed EXIF must not stop the image showing
        return 1


def load_oriented(im):
    """Load a Pillow image; return the EXIF orientation still to apply.

    Read before load() as well as after, because Pillow differs by version:
    older ones can't read a TIFF's EXIF once load() has closed the file (the
    first read caches it), and newer ones rotate a TIFF while loading and
    drop the tag - so only the read after load() says what is left to do.
    """
    exif_orientation(im)
    im.load()
    return exif_orientation(im)


# --- Animations ------------------------------------------------------------------

# GIF stores delays in centiseconds, so under 20ms means "unspecified" rather
# than "as fast as possible"; browsers substitute 100ms.  That is a GIF quirk
# only - a 60fps WebP or APNG with real 16ms delays must not be dragged to
# 10fps - so the floor is applied per format.  A zero or missing delay falls
# back for every format: the desktop's frame loop steps its clock by the
# frame's own duration, so a literal 0 would wedge it.
GIF_MIN_FRAME_MS = 20
DEFAULT_FRAME_MS = 100

# Full-loop playback: an animation longer than the slide duration holds the
# slide until it has played through once, but never longer than this.
ANIMATION_MAX_HOLD_MS = 60000


def frame_delay_ms(delay, is_gif):
    """A frame's delay as both front ends play it (see GIF_MIN_FRAME_MS)."""
    if not delay or delay <= 0 or (is_gif and delay < GIF_MIN_FRAME_MS):
        return DEFAULT_FRAME_MS
    return delay


def _skip_gif_sub_blocks(data, pos):
    while data[pos]:
        pos += data[pos] + 1
    return pos + 1


def _gif_delays(data):
    """Per-frame delays (ms) from a GIF's Graphic Control Extensions.

    Anything but an extension, an image or the trailer between blocks ends
    the walk.  Pillow skips such stray bytes, but Chrome and Firefox treat
    the file as ending there - and the browser is what plays the animation
    whose length this measures.
    """
    delays, delay = [], 0
    try:
        pos = 13
        if data[10] & 0x80:                          # global colour table
            pos += 3 << ((data[10] & 7) + 1)
        while pos < len(data):
            block = data[pos]
            if block == 0x21:                        # extension
                if data[pos + 1] == 0xF9 and data[pos + 2] >= 4:
                    delay = int.from_bytes(data[pos + 4:pos + 6], 'little') * 10
                pos = _skip_gif_sub_blocks(data, pos + 2)
            elif block == 0x2C:                      # image
                flags = data[pos + 9]
                pos += 10
                if flags & 0x80:                     # local colour table
                    pos += 3 << ((flags & 7) + 1)
                pos = _skip_gif_sub_blocks(data, pos + 1)   # +1: LZW code size
                delays.append(delay)
                delay = 0      # a control extension applies to one image
            else:                                    # trailer, or garbage
                break
    except IndexError:         # truncated: keep the frames before the damage
        pass
    return delays


def _webp_delays(f):
    """Per-frame delays (ms) from a WebP's ANMF chunks."""
    delays = []
    f.seek(12)
    while len(header := f.read(8)) == 8:
        size = int.from_bytes(header[4:], 'little')
        if header[:4] == b'ANMF':
            delays.append(int.from_bytes(f.read(16)[12:15], 'little'))
            size -= 16
        f.seek(size + (size & 1), 1)                 # chunks are padded to even
    return delays


def _apng_delays(f):
    """Per-frame delays (ms) from an APNG's fcTL chunks."""
    delays = []
    f.seek(8)
    while len(header := f.read(8)) == 8 and header[4:] != b'IEND':
        size = int.from_bytes(header[:4], 'big')
        if header[4:] == b'fcTL':
            body = f.read(26)
            num = int.from_bytes(body[20:22], 'big')
            den = int.from_bytes(body[22:24], 'big') or 100   # 0 means 1/100s
            delays.append(num * 1000 // den)
            size -= 26
        f.seek(size + 4, 1)                          # +4: the CRC
    return delays


def animation_ms(path):
    """Length of one loop of an animated GIF/WebP/PNG in ms; 0 for a still.

    Read from the container's frame headers without decoding any pixels:
    Pillow can only report the same number by decoding every frame, about a
    second for a 400-frame GIF.  A truncated file counts the frames found
    before the damage; anything unreadable counts as a still.
    """
    try:
        with open(path, 'rb') as f:
            head = f.read(12)
            is_gif = head[:6] in (b'GIF87a', b'GIF89a')
            if is_gif:
                # Mapped rather than read: a GIF can be hundreds of MB, and
                # only its block headers are looked at.
                with mmap.mmap(f.fileno(), 0, access=mmap.ACCESS_READ) as data:
                    delays = _gif_delays(data)
            elif head[:4] == b'RIFF' and head[8:12] == b'WEBP':
                delays = _webp_delays(f)
            elif head[:8] == b'\x89PNG\r\n\x1a\n':
                delays = _apng_delays(f)
            else:
                return 0
    except OSError:
        return 0
    if len(delays) < 2:
        return 0
    return sum(frame_delay_ms(d, is_gif) for d in delays)


# --- List files and ordering -------------------------------------------------

def decode_list_bytes(data):
    """Decode a list file, returning (text, encoding name).

    The file is read once as bytes instead of re-opened per encoding.  UTF-16
    is only tried when the data starts with its byte-order mark: bytes.decode
    ('utf-16') accepts almost any even-length input without one, and would
    turn a cp1252 list into CJK garbage.  utf-8-sig drops a UTF-8 BOM (as
    Notepad writes), which plain utf-8 leaves glued to the first path.
    """
    candidates = ['utf-8-sig', 'cp1252']
    if data.startswith((codecs.BOM_UTF16_LE, codecs.BOM_UTF16_BE)):
        candidates.insert(0, 'utf-16')
    for encoding in candidates:
        try:
            return data.decode(encoding), encoding
        except UnicodeDecodeError:
            continue
    return data.decode('latin-1'), 'latin-1'   # maps every byte; cannot fail


def read_list_file(path):
    """(image paths, line count, encoding) for a slideshow list file."""
    with open(path, 'rb') as f:
        text, encoding = decode_list_bytes(f.read())
    # A byte-order mark can also sit mid-file (lists joined with `copy a+b`);
    # it is never part of a real path.
    lines = [line.replace('\ufeff', '').strip() for line in text.splitlines()]
    lines = [line for line in lines if line]
    images = [p for p in lines if p.lower().endswith(VALID_EXTENSIONS)]
    return images, len(lines), encoding


def order_paths(paths, sort, seed=None):
    """Order paths in place for a sort mode; returns the seed actually used.

    'random' shuffles with `seed` (or a fresh one), 'name' sorts
    case-insensitively, 'file' keeps the list file's order.
    """
    if sort == 'name':
        paths.sort(key=str.lower)
        return None
    if sort == 'file':
        return None
    if seed is None:
        seed = random.randrange(2**31)
    random.Random(seed).shuffle(paths)
    return seed


def resume_index(paths, last_image=None, last_index=None):
    """Where to resume: the saved image if still listed, else the saved index.

    Falling back to the index matters when the saved image has left the
    list (the list was regenerated, or the file was deleted elsewhere):
    restarting from slide 1 would lose the whole session's progress.
    """
    if not paths:
        return 0
    if last_image:
        try:
            return paths.index(last_image)
        except ValueError:
            pass
    if last_index is None:
        return 0
    return max(0, min(last_index, len(paths) - 1))
