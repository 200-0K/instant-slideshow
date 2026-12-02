#!/usr/bin/env python3
"""Instant Slideshow - LAN web view.

Serves the recents list from recents.json and lets a phone or tablet on the
same network browse the slideshows the desktop app plays.  Ordering (shuffle
seed, name sort, file order) and resume positions match the desktop app,
because both use slideshow_core for the list files and recents.json.

Design notes:

* Stdlib HTTP server.  Pillow is only needed to transcode formats browsers
  cannot render (TIFF, PCX, TGA); send2trash is only needed for deletes.
  Both are already dependencies of the desktop app.
* Images are addressed as "slideshow id + index" and the server resolves the
  file from its own playlist, so a URL can never name an arbitrary file.
* Every data request needs the secret token.  It is generated once and kept
  in web_token.txt, so a phone bookmark keeps working across restarts.
* Deletes mutate an in-memory playlist, mirroring the desktop app: the list
  file on disk is never edited, and a server restart reloads it as-is.
"""

import argparse
import base64
import functools
import gzip
import io
import json
import os
import re
import secrets
import shutil
import socket
import sys
import threading
import traceback
import urllib.parse
import zlib
from collections import OrderedDict
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from colorama import Fore, Style, init

import slideshow_core as core

try:
    from PIL import Image, ImageOps
except ImportError:
    Image = ImageOps = None

try:
    from send2trash import send2trash
except ImportError:
    send2trash = None

SCRIPT_DIR = os.path.dirname(os.path.abspath(__file__))
TOKEN_FILE = os.path.join(SCRIPT_DIR, 'web_token.txt')
UI_FILE = os.path.join(SCRIPT_DIR, 'web_ui.html')
# The desktop app's own font, so the page renders text the same way.
FONT_URL = '/fonts/NotoSans-Regular.ttf'
# Where web_ui.html receives the limits it shares with the desktop app.
_CONFIG_SLOT = b'<script id="config" type="application/json">{}</script>'

# Formats every browser renders natively; anything else gets transcoded to
# PNG on the way out so the web playlist matches the desktop one exactly.
NATIVE_TYPES = {
    '.jpg': 'image/jpeg',
    '.jpeg': 'image/jpeg',
    '.png': 'image/png',
    '.gif': 'image/gif',
    '.bmp': 'image/bmp',
    '.webp': 'image/webp',
}

# Token placed in the cookie once the phone opens the ?k= URL.
COOKIE_NAME = 'istk'
# What a token may contain: it is echoed into a Set-Cookie header and URLs.
_TOKEN_CHARS = re.compile(r'^[A-Za-z0-9_\-.~]{1,128}$')

DEFAULT_PORT = 8765
MAX_JSON_BODY = 1024 * 1024

_FORBIDDEN = ('forbidden - open the full URL printed by the server '
              '(it contains your token)')


class ApiError(Exception):
    """A failure that maps to one HTTP status; raised anywhere below."""

    def __init__(self, status, message):
        super().__init__(message)
        self.status = status
        self.message = message


# --- Playlists ----------------------------------------------------------------

class Playlist:
    """One ordered slide list, shared by every request for a recents entry.

    Mirrors the desktop app's in-memory playlist: built from the list file
    with the entry's sort/seed, mutated in place by deletes, and rebuilt only
    when the list file changes on disk.

    `version` changes whenever the index -> file mapping does: it is derived
    from the list file's stamp at build time and incremented by every delete.
    Clients append it to image URLs so a browser cache can never answer with
    a stale file, and send it with a delete so the server can refuse one
    aimed at an index that now names a different file.
    """

    __slots__ = ('list_path', 'sort', 'seed', 'paths', 'stamp', 'deletes')

    def __init__(self, list_path, sort, seed, stamp):
        self.list_path = list_path
        self.sort = sort
        self.stamp = stamp
        self.deletes = 0
        self.paths, _, _ = core.read_list_file(list_path)
        self.seed = core.order_paths(self.paths, sort, seed)

    @property
    def version(self):
        # Everything the index -> file mapping depends on: the order (a
        # reshuffle with a new seed keeps the same file stamp) as well as
        # the file and the deletes made since it was read.
        mtime, size = self.stamp
        return f'{self.sort}-{self.seed}-{mtime:x}-{size:x}-{self.deletes}'


_playlists = OrderedDict()   # least recently used first
_playlists_lock = threading.RLock()   # reentrant: _path_at nests under callers
_MAX_CACHED_PLAYLISTS = 8


def get_playlist(list_path, sort, seed):
    """Return the cached playlist, rebuilding it when the file changed.

    The stamp is (mtime, size) of the list file, so regenerating a list is
    picked up without restarting the server.
    """
    try:
        st = os.stat(list_path)
    except OSError:
        raise ApiError(404, f'list file not found: {list_path}') from None
    stamp = (st.st_mtime_ns, st.st_size)

    key = (core.normalize_path(list_path), sort, seed)
    with _playlists_lock:
        pl = _playlists.get(key)
        if pl is not None and pl.stamp == stamp:
            _playlists.move_to_end(key)
            return pl
        _playlists.pop(key, None)
        while len(_playlists) >= _MAX_CACHED_PLAYLISTS:
            _playlists.popitem(last=False)
        pl = Playlist(list_path, sort, seed, stamp)
        _playlists[key] = pl
        return pl


def locate_media(raw, list_path):
    """Best-effort absolute path for a list entry.

    Absolute entries are used as-is.  Relative ones are tried against the
    server's working directory first (the desktop app opens them the same
    way) and then against the list file's own folder, which is where list
    builders usually mean them to be relative to.
    """
    if os.path.isabs(raw):
        return raw
    cwd_candidate = os.path.abspath(raw)
    if os.path.exists(cwd_candidate):
        return cwd_candidate
    sibling = os.path.join(os.path.dirname(list_path), raw)
    if os.path.exists(sibling):
        return sibling
    return cwd_candidate


@functools.lru_cache(maxsize=1)
def _font_bytes():
    """{encoding: (body, etag)} for the font, read once: it never changes.

    gzip halves the 614 KB download; there is no WOFF2 encoder in the stdlib.
    Each encoding has its own ETag, as the two bodies differ.
    """
    with open(core.FONT_PATH, 'rb') as f:
        data = f.read()
    tag = f'{len(data):x}-{zlib.crc32(data):08x}'
    return {'identity': (data, f'"{tag}"'),
            'gzip': (gzip.compress(data, 9), f'"{tag}-gz"')}


@functools.lru_cache(maxsize=512)
def _animation_hold(full, mtime_ns, size):    # the stamp is only the cache key
    return min(core.animation_ms(full), core.ANIMATION_MAX_HOLD_MS)


def animation_hold_ms(full):
    """How long an animated image keeps its slide on screen, else 0.

    One loop, capped like the desktop's full-loop playback; the client shows
    the slide for whichever is longer, this or the slide duration.  Cached
    per file version, since a GIF is read whole to find its frames.
    """
    try:
        st = os.stat(full)
    except OSError:
        return 0
    return _animation_hold(full, st.st_mtime_ns, st.st_size)


# --- Token handling ----------------------------------------------------------

TOKEN = ''

_TOKEN_IN_URL = re.compile(r'([?&]k=)[^&\s"]+')


def redact_token(text):
    """Replace any ?k=<token> in a log line with ?k=<redacted>."""
    return _TOKEN_IN_URL.sub(r'\1<redacted>', text)


def token_matches(candidate):
    """Constant-time token check that also accepts arbitrary client input.

    Compared as bytes: compare_digest raises TypeError on non-ASCII str, so a
    request carrying ?k=%C3%A9 used to come back as a 500.
    """
    return bool(TOKEN) and secrets.compare_digest(
        candidate.encode('utf-8', 'surrogatepass'), TOKEN.encode('utf-8'))


def get_or_create_token(path):
    """Read the persistent token, generating it on first run."""
    try:
        with open(path, encoding='utf-8') as f:
            token = f.read().strip()
        if _TOKEN_CHARS.match(token):
            return token
        if token:
            print(f"{Fore.YELLOW}Ignoring the token in {path}: it may only use "
                  "A-Z a-z 0-9 - _ . ~; generating a new one.")
    except OSError:
        pass
    token = secrets.token_urlsafe(12)
    try:
        with open(path, 'w', encoding='utf-8') as f:
            f.write(token + '\n')
        os.chmod(path, 0o600)
    except OSError as e:
        print(f"{Fore.YELLOW}Warning: could not save {path}: {e}")
    return token


def encode_id(path):
    return base64.urlsafe_b64encode(path.encode('utf-8')).decode('ascii').rstrip('=')


def decode_id(value):
    try:
        padded = value + '=' * (-len(value) % 4)
        return base64.urlsafe_b64decode(padded.encode('ascii')).decode('utf-8')
    except (ValueError, UnicodeError):
        raise ApiError(400, 'invalid slideshow id') from None


def detect_lan_ips():
    """Every non-loopback IPv4 address this machine can be reached on."""
    ips = set()
    try:
        for info in socket.getaddrinfo(socket.gethostname(), None):
            ip = info[4][0]
            if ':' not in ip and not ip.startswith('127.'):
                ips.add(ip)
    except OSError:
        pass
    try:
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as s:
            # UDP connect sends nothing; it just picks the outbound interface.
            s.connect(('8.8.8.8', 80))
            ip = s.getsockname()[0]
            if not ip.startswith('127.'):
                ips.add(ip)
    except OSError:
        pass
    return sorted(ips)


# --- HTTP handler ------------------------------------------------------------

class SlideshowHandler(BaseHTTPRequestHandler):
    server_version = 'InstantSlideshowWeb/1.1'
    protocol_version = 'HTTP/1.1'
    timeout = 60
    # Headers and body go out as separate writes.  With Nagle's algorithm on,
    # the body of a small response waits for the client to ACK the headers,
    # and clients delay that ACK (40ms on Linux/Android, up to 200ms on
    # Windows) - so every request on a kept-alive connection, which is what
    # browsers use, stalled for the delayed-ACK timer.  Measured 44ms per
    # /api/item before, well under 1ms after.
    disable_nagle_algorithm = True

    # -- plumbing ---------------------------------------------------------

    def log_message(self, format, *args):  # noqa: A002 - base class signature
        # Never write the query string verbatim: ?k= carries the only secret,
        # and this console's scrollback should not hold it.
        sys.stderr.write(f"{self.address_string()} - {redact_token(format % args)}\n")

    def handle(self):
        # A kept-alive connection the phone drops between requests (sleep,
        # Wi-Fi change) fails in the stdlib's request-line read, before
        # _dispatch can see it - and socketserver prints a traceback for it.
        try:
            super().handle()
        except ConnectionError:
            pass

    def send_response(self, code, message=None):
        self._response_started = True
        super().send_response(code, message)

    def _common_headers(self):
        self.send_header('X-Content-Type-Options', 'nosniff')
        self.send_header('Referrer-Policy', 'no-referrer')
        if self.close_connection:
            self.send_header('Connection', 'close')

    def _send(self, status, body=b'', ctype=None, cache=None, extra_headers=None):
        self.send_response(status)
        if ctype:
            self.send_header('Content-Type', ctype)
        self.send_header('Content-Length', str(len(body)))
        self._common_headers()
        if cache:
            self.send_header('Cache-Control', cache)
        for key, value in (extra_headers or {}).items():
            self.send_header(key, value)
        self.end_headers()
        if body:
            self.wfile.write(body)

    def _send_json(self, status, obj):
        body = json.dumps(obj, ensure_ascii=False).encode('utf-8')
        self._send(status, body, 'application/json; charset=utf-8', cache='no-store')

    def _send_not_modified(self, etag, cache='private, no-cache', extra_headers=None):
        # No Content-Length: on a 304 it must describe the 200 body or be
        # absent, and "0" would claim the image is empty.  The caching
        # headers repeat the 200's, which a 304 updates in the browser cache.
        self.send_response(304)
        self.send_header('ETag', etag)
        self.send_header('Cache-Control', cache)
        for key, value in (extra_headers or {}).items():
            self.send_header(key, value)
        self._common_headers()
        self.end_headers()

    def _send_file(self, full, ctype, etag):
        """Stream a file from disk, so big images never sit in memory twice.

        Opened before any header goes out: once the status line is sent, a
        failure can no longer be reported as a clean error response.
        """
        try:
            f = open(full, 'rb')
        except OSError:
            raise ApiError(404, f'file not found: {os.path.basename(full)}') from None
        with f:
            size = os.fstat(f.fileno()).st_size
            self.send_response(200)
            self.send_header('Content-Type', ctype)
            self.send_header('Content-Length', str(size))
            # no-cache, not a max-age: an index in the URL points at a
            # different file after a delete, so stale bytes must never be
            # reused without a revalidation.  The ETag makes that a cheap 304.
            self.send_header('Cache-Control', 'private, no-cache')
            self.send_header('ETag', etag)
            self._common_headers()
            self.end_headers()
            shutil.copyfileobj(f, self.wfile, 256 * 1024)

    def _dispatch(self, handler):
        """Run one request handler, turning failures into a JSON response.

        A client that goes away mid-response (a phone swiping past an image
        that is still loading - routine) raises ConnectionAbortedError on
        Windows and BrokenPipe/ConnectionReset elsewhere; all are
        ConnectionError and need nothing but closing the socket.  An error
        after the status line was sent can't be reported either: a second
        response would corrupt the stream, so the connection is dropped.
        """
        self._response_started = False
        try:
            handler()
        except ConnectionError:
            self.close_connection = True
        except ApiError as e:
            self._fail(e.status, e.message)
        except Exception:
            traceback.print_exc()
            self._fail(500, 'internal error (details in the server console)')

    def _fail(self, status, message):
        if self._response_started:
            self.close_connection = True
            return
        try:
            self._send_json(status, {'error': message})
        except ConnectionError:
            self.close_connection = True

    def _transcode(self, full):
        """Convert a format browsers cannot show (TIFF/PCX/TGA) to PNG."""
        ext = os.path.splitext(full)[1].lower()
        if Image is None:
            raise ApiError(415, f'Pillow is not installed; cannot serve {ext} files')
        try:
            with Image.open(full) as im:
                # Browsers apply EXIF orientation to the formats they render
                # themselves; do the same here so a converted TIFF agrees.
                frame = im
                if core.load_oriented(im) != 1:
                    frame = ImageOps.exif_transpose(im)
                frame = frame.convert('RGBA' if 'A' in frame.getbands()
                                      or 'transparency' in frame.info else 'RGB')
            buf = io.BytesIO()
            frame.save(buf, 'PNG')
            return buf.getvalue()
        except (OSError, ValueError, Image.DecompressionBombError) as e:
            raise ApiError(500, f'could not convert {os.path.basename(full)}: {e}') from None

    @staticmethod
    def _first(params, name):
        values = params.get(name)
        return values[0] if values else None

    @staticmethod
    def _int(value, name):
        if isinstance(value, bool):
            value = None
        try:
            return int(value)
        except (TypeError, ValueError):
            raise ApiError(400, f'missing or invalid "{name}"') from None

    def _is_authorized(self, params):
        """Token from ?k=, the X-Auth-Token header, or the cookie."""
        candidates = [self._first(params, 'k'), self.headers.get('X-Auth-Token')]
        for part in (self.headers.get('Cookie') or '').split(';'):
            name, _, value = part.strip().partition('=')
            if name == COOKIE_NAME:
                candidates.append(value)
        return any(token_matches(c) for c in candidates if c)

    def _read_body(self):
        """The request body as bytes, bounded by MAX_JSON_BODY."""
        try:
            length = int(self.headers.get('Content-Length') or 0)
        except ValueError:
            length = -1
        if length < 0 or length > MAX_JSON_BODY:
            # The body is left unread, so this connection can't carry
            # another request: its bytes would be parsed as one.
            self.close_connection = True
            raise ApiError(400, 'expected a JSON body under 1 MB')
        return self.rfile.read(length)

    @staticmethod
    def _parse_json(raw):
        try:
            data = json.loads(raw.decode('utf-8'))
        except (UnicodeDecodeError, ValueError):
            raise ApiError(400, 'invalid JSON body') from None
        if not isinstance(data, dict):
            raise ApiError(400, 'expected a JSON object')
        return data

    @staticmethod
    def _find_entry(data):
        """The recents entry a request's id + sort name."""
        raw_id = data.get('id')
        if not isinstance(raw_id, str) or not raw_id:
            raise ApiError(400, 'missing "id"')
        list_path = decode_id(raw_id)
        wanted_sort = data.get('sort')
        if wanted_sort not in core.SORT_ORDERS:
            wanted_sort = None
        entry = core.find_entry(core.load_recents(), list_path, wanted_sort)
        if entry is None:
            raise ApiError(404, 'slideshow is no longer in recents.json')
        return entry

    def _resolve(self, data):
        """(entry, playlist) for a request carrying id + sort."""
        entry = self._find_entry(data)
        seed = entry['seed']
        if entry['sort'] == 'random' and seed is None:
            seed = core.ensure_seed(entry['path'], entry['sort'])
            entry['seed'] = seed
        return entry, get_playlist(entry['path'], entry['sort'], seed)

    def _resolve_params(self, params):
        return self._resolve({'id': self._first(params, 'id'),
                              'sort': self._first(params, 'sort')})

    @staticmethod
    def _path_at(pl, idx, version=None):
        """The file at index idx, checked against the client's version.

        An index only means something against the mapping the client was
        looking at.  Once the list file is regenerated or another device
        deletes a slide, index i names a different file; with a version
        given, that is refused (409) instead of silently answering about -
        or deleting - the wrong file.
        """
        with _playlists_lock:
            if version is not None and version != pl.version:
                raise ApiError(409, 'the playlist changed since it was loaded; '
                                    'reload it and try again')
            if not 0 <= idx < len(pl.paths):
                raise ApiError(404, 'index out of range')
            return pl.paths[idx]

    # -- GET --------------------------------------------------------------

    def do_GET(self):
        self._dispatch(self._handle_get)

    def _handle_get(self):
        parsed = urllib.parse.urlsplit(self.path)
        params = urllib.parse.parse_qs(parsed.query)
        # The shell page itself is public - it holds no data, and serving it
        # lets a tokenless visitor see a friendly error instead of raw JSON.
        # Every data endpoint below requires the token.
        if parsed.path == '/':
            return self._serve_ui(params)
        if parsed.path == FONT_URL:
            return self._serve_font()
        if not parsed.path.startswith('/api/'):
            raise ApiError(404, 'not found')
        if not self._is_authorized(params):
            raise ApiError(403, _FORBIDDEN)
        route = {
            '/api/recents': self._api_recents,
            '/api/playlist': lambda: self._api_playlist(params),
            '/api/item': lambda: self._api_item(params),
            '/api/image': lambda: self._api_image(params),
        }.get(parsed.path)
        if route is None:
            raise ApiError(404, 'not found')
        route()

    def _serve_ui(self, params):
        try:
            with open(UI_FILE, 'rb') as f:
                body = f.read()
        except OSError as e:
            print(f"{Fore.RED}Cannot read {UI_FILE}: {e}")
            raise ApiError(500, 'web_ui.html is missing next to web_server.py') from None
        # The limits the page shares with the desktop app, from the one place
        # they are defined, so the two can't drift apart.  A page without the
        # slot would run on undefined limits (NaN durations), so say so.
        if _CONFIG_SLOT not in body:
            raise ApiError(500, 'web_ui.html lost its config slot: ' + _CONFIG_SLOT.decode())
        body = body.replace(_CONFIG_SLOT, _CONFIG_SLOT.replace(b'{}', json.dumps({
            'default_duration': core.DEFAULT_DURATION,
            'max_duration': core.MAX_DURATION,
            'loader_delay_ms': core.LOADER_DELAY_MS,
        }).encode()))
        extra = {'Content-Security-Policy': (
            "default-src 'none'; img-src 'self' data:; style-src 'unsafe-inline'; font-src 'self'; "
            "script-src 'unsafe-inline'; connect-src 'self'; base-uri 'none'; "
            "form-action 'none'")}
        k = self._first(params, 'k')
        if k and token_matches(k):
            extra['Set-Cookie'] = (f'{COOKIE_NAME}={TOKEN}; Path=/; HttpOnly; '
                                   'SameSite=Lax; Max-Age=31536000')
        self._send(200, body, 'text/html; charset=utf-8', cache='no-store',
                   extra_headers=extra)

    def _serve_font(self):
        """The bundled Noto Sans; public like the page itself (an OFL font)."""
        try:
            variants = _font_bytes()
        except OSError:
            raise ApiError(404, 'font not found') from None
        encoding = 'gzip' if self._accepts_gzip() else 'identity'
        body, etag = variants[encoding]
        cache = 'public, max-age=604800'
        headers = {'Vary': 'Accept-Encoding'}
        if self.headers.get('If-None-Match') == etag:
            self._send_not_modified(etag, cache, headers)
            return
        headers['ETag'] = etag
        if encoding == 'gzip':
            headers['Content-Encoding'] = 'gzip'
        self._send(200, body, 'font/ttf', cache=cache, extra_headers=headers)

    def _accepts_gzip(self):
        """Accept-Encoding lists gzip with a non-zero q-value."""
        for part in (self.headers.get('Accept-Encoding') or '').split(','):
            name, _, params = part.strip().partition(';')
            if name.strip().lower() == 'gzip':
                q = params.strip().partition('q=')[2]
                try:
                    return float(q) > 0 if q else True
                except ValueError:
                    return False
        return False

    def _api_recents(self):
        items = []
        for entry in core.load_recents():
            exists = os.path.exists(entry['path'])
            items.append({
                'id': encode_id(entry['path']),
                'name': core.row_name(entry),
                'sort': entry['sort'],
                'meta': core.row_meta(entry),
                'details': core.row_details(entry, exists),
                'exists': exists,
            })
        self._send_json(200, {'items': items})

    def _api_playlist(self, params):
        entry, pl = self._resolve_params(params)
        with _playlists_lock:
            total = len(pl.paths)
            index = core.resume_index(pl.paths, entry['last_image'],
                                      entry['last_index'])
            version = pl.version
        self._send_json(200, {
            'id': encode_id(entry['path']),
            'name': os.path.basename(entry['path']),
            'path': entry['path'],
            'sort': pl.sort,
            'seed': pl.seed,
            'total': total,
            'index': index,
            'version': version,
            'duration': entry['duration'],
            'meta': core.row_meta(entry),
        })

    def _api_item(self, params):
        _, pl = self._resolve_params(params)
        idx = self._int(self._first(params, 'i'), 'i')
        raw = self._path_at(pl, idx, self._first(params, 'v'))
        full = locate_media(raw, pl.list_path)
        self._send_json(200, {
            'i': idx,
            'name': os.path.basename(raw),
            'path': raw,
            'exists': os.path.exists(full),
            'hold_ms': animation_hold_ms(full),
        })

    def _api_image(self, params):
        _, pl = self._resolve_params(params)
        idx = self._int(self._first(params, 'i'), 'i')
        raw = self._path_at(pl, idx)
        full = locate_media(raw, pl.list_path)
        try:
            st = os.stat(full)
        except OSError:
            raise ApiError(404, f'file not found: {os.path.basename(raw)}') from None

        etag = f'"{st.st_mtime_ns:x}-{st.st_size:x}"'
        if self.headers.get('If-None-Match') == etag:
            self._send_not_modified(etag)
            return

        ext = os.path.splitext(full)[1].lower()
        if ext in NATIVE_TYPES:
            self._send_file(full, NATIVE_TYPES[ext], etag)
        else:
            # The ETag describes the source file, which is what the client
            # gets a fresh conversion of; it must match the value compared
            # above, or revalidation could never produce a 304.
            self._send(200, self._transcode(full), 'image/png',
                       cache='private, no-cache', extra_headers={'ETag': etag})

    # -- POST -------------------------------------------------------------

    def do_POST(self):
        self._dispatch(self._handle_post)

    def _handle_post(self):
        parsed = urllib.parse.urlsplit(self.path)
        params = urllib.parse.parse_qs(parsed.query)
        # Consume the (bounded) body before anything can fail, so the reply
        # goes out on a clean connection instead of racing a TCP reset.
        raw = self._read_body()
        if not self._is_authorized(params):
            raise ApiError(403, _FORBIDDEN)
        route = {
            '/api/delete': self._api_delete,
            '/api/session': self._api_session,
            '/api/restart': self._api_restart,
            '/api/remove': self._api_remove,
        }.get(parsed.path)
        if route is None:
            raise ApiError(404, 'not found')
        route(self._parse_json(raw))

    def _api_delete(self, data):
        _, pl = self._resolve(data)
        idx = self._int(data.get('i'), 'i')
        if send2trash is None:
            raise ApiError(501, 'send2trash is not installed on the server')

        # The version is required here: a missing one never matches, so a
        # delete can't land on whatever file the index names by now.
        raw = self._path_at(pl, idx, str(data.get('v')))
        full = locate_media(raw, pl.list_path)
        try:
            send2trash(os.path.normpath(full))
            print(f"{Fore.YELLOW}Moved to Recycle Bin: {Style.BRIGHT}{raw}")
        except Exception as e:
            raise ApiError(500, f'could not delete {os.path.basename(raw)}: {e}') from None

        # Drop it from the in-memory playlist, mirroring delete_image_at, so
        # the client's indices stay aligned with the rest of the session.
        # Bumping the version changes every image URL, which is what keeps a
        # browser from answering the shifted indices out of its cache.
        with _playlists_lock:
            if idx < len(pl.paths) and pl.paths[idx] == raw:
                del pl.paths[idx]
            elif raw in pl.paths:
                pl.paths.remove(raw)
            pl.deletes += 1
            total = len(pl.paths)
            version = pl.version

        # Deleting the current slide leaves the index pointing at what was the
        # next one; deleting the last one wraps to the first, like the desktop
        # app's delete_image_at does.
        self._send_json(200, {
            'ok': True,
            'total': total,
            'index': idx if idx < total else 0,
            'version': version,
            'path': raw,
        })

    def _api_session(self, data):
        """Checkpoint the web viewer's position (and duration) into recents.json."""
        entry, pl = self._resolve(data)
        idx = self._int(data.get('i'), 'i')
        with _playlists_lock:   # clamp and look up against one snapshot
            total = len(pl.paths)
            if not total:
                raise ApiError(404, 'playlist is empty')
            idx = max(0, min(idx, total - 1))
            # Unchecked on purpose: resume falls back to the index anyway, and
            # a stale save still keeps the position instead of losing it.
            raw = self._path_at(pl, idx)
        fields = {'last_image': raw, 'last_index': idx, 'total': total}
        if 'duration' in data:
            fields['duration'] = data['duration']      # clamped by upsert_session
        updated = core.upsert_session(entry['path'], entry['sort'], **fields)
        self._send_json(200, {'ok': updated, 'index': idx, 'total': total})

    def _api_restart(self, data):
        """Start a session over, like the picker's restart icon on the PC.

        Clearing the seed has the next playlist request deal a fresh shuffle
        (_resolve -> ensure_seed); the position goes back to the first slide.
        """
        entry = self._find_entry(data)
        core.upsert_session(entry['path'], entry['sort'], seed=None,
                            last_image=None, last_index=0)
        self._send_json(200, {'ok': True})

    def _api_remove(self, data):
        """Drop a session from recents, like the picker's remove icon."""
        entry = self._find_entry(data)
        core.remove_session(entry['path'], entry['sort'])
        self._send_json(200, {'ok': True})


# --- Entry point -------------------------------------------------------------

def print_banner(host, port, token, token_source):
    print(f"{Fore.CYAN}{Style.BRIGHT}Instant Slideshow - web view{Style.RESET_ALL}")
    print(f"Serving recents from: {core.RECENTS_FILE}")
    print()
    print(f"{Style.BRIGHT}Open on your phone (same Wi-Fi):{Style.RESET_ALL}")
    wildcard = host in ('0.0.0.0', '::')
    hosts = (detect_lan_ips() or ['<this-pc-ip>']) if wildcard else [host]
    for h in hosts:
        print(f"  {Fore.GREEN}http://{h}:{port}/?k={token}{Style.RESET_ALL}")
    print()
    print(f"Token: {token}  ({token_source})")
    if Image is None:
        print(f"{Fore.YELLOW}Pillow not installed: TIFF/PCX/TGA images will not load.")
    if send2trash is None:
        print(f"{Fore.YELLOW}send2trash not installed: the delete button will not work.")
    print("Press Ctrl+C to stop.")


class Server(ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = True


def main(argv=None):
    global TOKEN
    init(autoreset=True)
    parser = argparse.ArgumentParser(
        description='Instant Slideshow LAN web view: browse recents from any device.')
    parser.add_argument('--host', default='0.0.0.0',
                        help='interface to bind (default: 0.0.0.0, all interfaces)')
    parser.add_argument('--port', type=int, default=DEFAULT_PORT,
                        help=f'port to listen on (default: {DEFAULT_PORT})')
    parser.add_argument('--token', help='override the token stored in web_token.txt')
    parser.add_argument('--recents', help='path to recents.json (default: next to this script)')
    args = parser.parse_args(argv)

    if args.recents:
        core.RECENTS_FILE = os.path.abspath(args.recents)

    if args.token:
        if not _TOKEN_CHARS.match(args.token):
            parser.error('--token may only use the characters A-Z a-z 0-9 - _ . ~')
        TOKEN = args.token
        token_source = 'from --token'
    else:
        TOKEN = get_or_create_token(TOKEN_FILE)
        token_source = f'stored in {os.path.basename(TOKEN_FILE)}'

    try:
        httpd = Server((args.host, args.port), SlideshowHandler)
    except OSError as e:
        print(f"{Fore.RED}Could not listen on {args.host}:{args.port}: {e}")
        print("Is another copy of the web server already running?")
        return 1

    print_banner(args.host, args.port, TOKEN, token_source)
    try:
        httpd.serve_forever()
    except KeyboardInterrupt:
        print(f"\n{Fore.CYAN}Stopping...")
    finally:
        httpd.server_close()
    return 0


if __name__ == '__main__':
    sys.exit(main())
