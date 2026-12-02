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
import glob
import json
import math
import os
import random
import shutil
import tempfile
import threading
import time
from datetime import datetime

from colorama import Fore

SCRIPT_DIR = os.path.dirname(os.path.abspath(__file__))
# Module attribute rather than a constant: web_server.py --recents rebinds it,
# and every function below resolves it at call time.
RECENTS_FILE = os.path.join(SCRIPT_DIR, 'recents.json')
LEGACY_STATE_FILE = os.path.join(SCRIPT_DIR, 'last_selected_list.txt')
MAX_RECENTS = 50

SORT_ORDERS = ('random', 'name', 'file')
DEFAULT_SORT = 'random'

# Seconds.  The floor only exists to stop 0 or a negative from turning the
# slide timer into "advance every frame"; sub-second values from -d are kept.
DEFAULT_DURATION = 30
MIN_DURATION = 0.1
MAX_DURATION = 3600

VALID_EXTENSIONS = ('.jpg', '.jpeg', '.png', '.gif', '.bmp', '.tiff', '.tif',
                    '.webp', '.pcx', '.tga')

# Serialises read-modify-write cycles on recents.json within one process.  The
# web server handles requests on many threads; without this two of them can
# both read, both change different fields, and the second save silently drops
# the first one's change.
_recents_lock = threading.RLock()


def warn(message):
    print(f'{Fore.YELLOW}{message}{Fore.RESET}')


# --- Values ------------------------------------------------------------------

def normalize_path(path):
    """Comparison key for a path: absolute and, on Windows, case-folded."""
    return os.path.normcase(os.path.abspath(path))


def clamp_duration(seconds, default=DEFAULT_DURATION):
    """Slide duration in seconds as a float within [MIN, MAX]."""
    try:
        seconds = float(seconds)
    except (TypeError, ValueError):
        seconds = float(default)
    if math.isnan(seconds):
        seconds = float(default)
    return min(MAX_DURATION, max(MIN_DURATION, seconds))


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

    The data goes to a uniquely named temp file in the same directory, is
    flushed to disk, and is renamed over the real file, so a reader sees the
    whole old file or the whole new one.  The temp name is unique per write:
    a shared name let two concurrent writers interleave into one file, and let
    one writer's cleanup delete another's file before its rename.
    """
    path = RECENTS_FILE
    data = json.dumps(recents[:MAX_RECENTS], indent=2, ensure_ascii=False)
    directory = os.path.dirname(path) or '.'
    tmp = None
    try:
        fd, tmp = tempfile.mkstemp(prefix=f'{os.path.basename(path)}.',
                                   suffix='.tmp', dir=directory)
        with os.fdopen(fd, 'w', encoding='utf-8') as f:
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
        if tmp:
            try:
                os.remove(tmp)
            except OSError:
                pass
        return False


def update_recents(mutate):
    """Load, mutate in place, save if mutate returned truthy; returns the list.

    The whole cycle runs under one lock, so concurrent updates in this
    process apply one after the other instead of overwriting each other.
    """
    with _recents_lock:
        recents = load_recents()
        if mutate(recents):
            save_recents(recents)
        return recents


def cleanup_stale_temp_files(max_age=60):
    """Remove temp files a killed writer left behind.

    Only files older than max_age seconds: a younger one may belong to a
    write in progress in the other app.  Run once at startup, not per load.
    """
    pattern = f'{glob.escape(RECENTS_FILE)}.*tmp'
    cutoff = time.time() - max_age
    for tmp in glob.glob(pattern):
        try:
            if os.path.getmtime(tmp) < cutoff:
                os.remove(tmp)
        except OSError:
            pass


def migrate_legacy_state():
    """Turn the pre-recents last_selected_list.txt into a recents entry."""
    if os.path.exists(RECENTS_FILE) or not os.path.exists(LEGACY_STATE_FILE):
        return
    try:
        with open(LEGACY_STATE_FILE, encoding='utf-8') as f:
            legacy_path = f.read().strip()
        if legacy_path:
            save_recents([clean_entry({'path': legacy_path,
                                       'last_used': now_iso()})])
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
    written = []

    def mutate(recents):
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
        written.append(entry)
        return True

    update_recents(mutate)
    return bool(written)


def remove_session(path, sort):
    """Drop one session from recents.json."""
    def mutate(recents):
        entry = find_entry(recents, path, sort)
        if entry is None:
            return False
        recents.remove(entry)
        return True
    return update_recents(mutate)


def ensure_seed(path, sort):
    """The session's shuffle seed, generating and saving one if it has none.

    A random-order session must keep one seed for its whole life, or every
    rebuild deals the slides out in a new order and saved indices point at
    different files.  Check and write happen under the lock: two requests
    that both saw "no seed" used to save different ones, and each built its
    playlist from its own.
    """
    result = []

    def mutate(recents):
        entry = find_entry(recents, path, sort)
        if entry is None:
            return False
        if entry['seed'] is None:
            entry['seed'] = random.randrange(2**31)
            result.append(entry['seed'])
            return True
        result.append(entry['seed'])
        return False

    update_recents(mutate)
    return result[0] if result else None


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
    total = entry.get('total')
    if entry.get('last_image') is None or not total:
        return None
    return int(round((entry.get('last_index') or 0) / total * 100))


def row_meta(entry):
    """The one-line summary shown under a recents row on both front ends."""
    total = entry.get('total')
    last_index = entry.get('last_index')
    parts = []
    if entry.get('last_image') is None:
        if total:
            parts.append(f'{total} images')
        parts.append('not started')
    elif last_index is not None and total:
        parts.append(f'stopped at {last_index + 1}/{total} '
                     f'({progress_percent(entry)}%)')
    elif total:
        parts.append(f'{total} images')
    if entry.get('duration') is not None:
        parts.append(f"{entry['duration']}s")
    if entry.get('sort'):
        parts.append(entry['sort'])
    ago = format_ago(entry.get('last_used'))
    if ago:
        parts.append(ago)
    return ' • '.join(parts)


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
    lines = [line.strip() for line in text.splitlines()]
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
