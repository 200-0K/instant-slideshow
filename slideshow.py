"""Instant Slideshow - borderless desktop viewer for a text file of image paths.

Run without arguments for the picker, or see --help for the command line.
Settings, positions and the recents list are shared with web_server.py
through slideshow_core.
"""

import argparse
import base64
import ctypes
import itertools
import math
import os
import queue
import subprocess
import sys
import threading

import pygame
from colorama import Fore, Style, init
from PIL import Image
from send2trash import send2trash

import slideshow_core as core

_LANCZOS = Image.Resampling.LANCZOS
_BILINEAR = Image.Resampling.BILINEAR


def fit_within(size, box):
    """Largest (w, h) with size's aspect ratio that fits inside box."""
    w, h = size
    box_w, box_h = box
    ratio = min(box_w / w, box_h / h)
    return max(1, int(w * ratio)), max(1, int(h * ratio))


def _cap_pixels(size, max_pixels):
    """Shrink `size` proportionally until it covers at most max_pixels."""
    w, h = size
    if w * h <= max_pixels:
        return size
    scale = math.sqrt(max_pixels / float(w * h))
    return (max(1, int(w * scale)), max(1, int(h * scale)))


def _is_opaque(rgba_frame):
    """True when every pixel of an RGBA frame is fully opaque.

    Lets the main thread use convert() instead of convert_alpha(); a surface
    without per-pixel alpha blits several times faster, and most GIF and photo
    frames are fully opaque.  Runs per frame, because a GIF can introduce
    transparency partway through.

    Pulling the band out first is the fast spelling, not the slow one:
    Image.getextrema() is `tuple(getband(i).getextrema() for i in range(bands))`,
    so on RGBA it materialises and scans all four bands to answer a question
    about one.  Measured 0.98ms against 3.76ms on a 1111x864 frame.
    """
    try:
        return rgba_frame.getchannel('A').getextrema()[0] == 255
    except (ValueError, OSError):
        return False


# Milliseconds per tick to spend converting queued raw bytes into pygame
# surfaces.  Keeps the main thread from starving the decoder with big
# frombytes() copies while still staying well ahead of real-time playback.
_CURRENT_DRAIN_MS = 6
_PREFETCH_DRAIN_MS = 2

# Bigger slice of the tick while the current slide has almost nothing decoded,
# so the opening frames land at once instead of trickling in at 6ms/tick.
_STARTUP_DRAIN_MS = 22
_STARTUP_FRAMES = 8

# Frames needed before a GIF starts animating.  Playback then chases the
# decoder and holds the newest decoded frame if it catches up.  Frames rather
# than milliseconds, because total duration isn't known until decode finishes.
_GIF_START_FRAMES = 2

# Ceiling on decoded-frame memory for one animation - frames are stored at
# window size at worst, ~5MB each at 1080p, so an uncapped 500 frame GIF used
# to allocate over a gigabyte.  _decode_gif explains how it is enforced.  This
# is per job, and the current slide's frames are still held while the next
# prefetches, so the process peak is up to twice this.
_GIF_MEMORY_BUDGET = 384 * 1024 * 1024

# How thin an animation's buffer is allowed to get before frames are stored
# smaller instead.  The budget above is a byte budget, so on its own the depth
# of the buffer follows the monitor: the same 200 frame GIF keeps every frame
# on a 1080p window (~5MB a frame) and is thinned to 18 on a 4K one (~21MB a
# frame) - the file animates smoothly on one machine and stutters on another.
# An animation that would not fit at window size is stored at
# _GIF_MAX_FRAME_PIXELS instead, which holds this many frames on any display.
# The cost is one smoothscale per displayed frame, the path upscaled GIFs
# already take, so it is only paid by animations that would be thinned
# otherwise.
_GIF_MIN_BUFFERED_FRAMES = 48
_GIF_MAX_FRAME_PIXELS = _GIF_MEMORY_BUDGET // (_GIF_MIN_BUFFERED_FRAMES * 4)

# How much evidence an unverified frame count needs before the decoder thins
# by another factor of two: this many source frames must have actually been
# read for every frame it is keeping.  APNG takes its frame count from the
# acTL header and WebP from the ANIM chunk, neither checked against the
# stream, so a truncated file over-reports - and a keep rate above the real
# frame count means no group ever completes and the animation collapses to
# one held frame.  Ramping up to the claimed rate instead of trusting it
# keeps at least this many frames of any animation, whatever its header says.
# GIF needs none of this: Pillow counts GIF frames by seeking to EOF.
_GIF_TRUST_SPAN = 16

# Raw frames waiting to become pygame surfaces.  Unbounded, a worker races
# ahead of the main thread and holds a second full copy of the animation as raw
# bytes - which is what prefetch, draining at 2ms/tick, did to every GIF.
# Bounded by bytes so small frames still get a deep queue; the frame floor
# keeps a huge frame from forcing lockstep, and the frame ceiling (which is
# what binds for the small frames most GIFs have) caps the queue's own size.
_DECODE_QUEUE_BYTES = 64 * 1024 * 1024
_DECODE_QUEUE_MIN = 2
_DECODE_QUEUE_MAX = 64

# How many images may be decoding at once, process-wide.  Normal playback
# needs two (the current slide and the prefetch).  A cancelled job keeps
# decoding until its current frame is done - a big photo has no cancellation
# point at all - so without a cap, scrolling quickly through large photos
# ran one full-resolution decode per notch side by side: a dozen threads and
# a few hundred MB of pixels, all fighting the slide actually wanted.
_DECODE_SLOTS = threading.BoundedSemaphore(2)

# GIF stores delays in centiseconds, so under 20ms means "unspecified" rather
# than "as fast as possible"; browsers substitute 100ms.  That is a GIF quirk
# only - a 60fps WebP or APNG with real 16ms delays must not be dragged to
# 10fps - so the floor is applied per format.  A zero or missing delay falls
# back for every format: the frame advance loop steps its clock by the frame's
# own duration, so a literal 0 would wedge it.
_GIF_MIN_FRAME_MS = 20
_GIF_DEFAULT_FRAME_MS = 100

# Ceilings on full-loop playback, applied by _gif_holds_slide: a GIF whose
# length is not known yet is held for at most FACTOR slide durations, and
# nothing is held past MS.
_GIF_MAX_HOLD_FACTOR = 3
_GIF_MAX_HOLD_MS = 60000

# gif_total_duration while the worker has not reached EOF.
_GIF_DURATION_UNKNOWN = float('inf')

# Formats where is_animated actually means "animation".  Multi-page TIFFs also
# report is_animated, and riffling through scanned pages at 10fps is not what
# anyone opening a TIFF wants.
_ANIMATED_FORMATS = ('GIF', 'WEBP', 'PNG')

# EXIF orientation -> the transpose that undoes it (as ImageOps.exif_transpose).
_EXIF_TRANSPOSE = {
    2: Image.Transpose.FLIP_LEFT_RIGHT,
    3: Image.Transpose.ROTATE_180,
    4: Image.Transpose.FLIP_TOP_BOTTOM,
    5: Image.Transpose.TRANSPOSE,
    6: Image.Transpose.ROTATE_270,
    7: Image.Transpose.TRANSVERSE,
    8: Image.Transpose.ROTATE_90,
}
_AXIS_SWAPS = frozenset({Image.Transpose.TRANSPOSE, Image.Transpose.TRANSVERSE,
                         Image.Transpose.ROTATE_90, Image.Transpose.ROTATE_270})

# How long a slide may be decoding before the centred "Loading..." indicator
# appears.  Short enough to catch a slow photo, long enough that quick ones
# don't flash a spinner.
_LOADER_DELAY_MS = 120

# How often the resume position is checkpointed to disk while running, so a
# crash or power loss costs at most this much progress.  Writes are skipped
# when the position hasn't moved, so this is cheap on a paused slideshow.
_CHECKPOINT_MS = 15000

_FONT_PATH = os.path.join(core.SCRIPT_DIR, 'fonts', 'Noto_Sans', 'NotoSans-Regular.ttf')


class SlideshowError(Exception):
    """A list that can't be played (missing file, no images)."""


def load_local_font(size):
    if os.path.exists(_FONT_PATH):
        try:
            return pygame.font.Font(_FONT_PATH, size)
        except (OSError, pygame.error) as e:
            print(f"Failed to load local font: {e}")
    return None


def ui_font(size, bold=False):
    """The bundled font, or Arial when it is missing."""
    return load_local_font(size) or pygame.font.SysFont('arial', size, bold=bold)


def draw_close_x(surface, rect, color, pad=6, width=2):
    pygame.draw.line(surface, color, (rect.left + pad, rect.top + pad), (rect.right - pad, rect.bottom - pad), width)
    pygame.draw.line(surface, color, (rect.left + pad, rect.bottom - pad), (rect.right - pad, rect.top + pad), width)


def draw_tooltip(surface, font, mouse_pos, text):
    """Draw a small tooltip near the cursor, clamped to the surface."""
    pad = 6
    width, height = surface.get_size()
    tooltip_surf = font.render(text, True, (255, 255, 255))
    tw, th = tooltip_surf.get_size()
    rect = pygame.Rect(mouse_pos[0] + 12, mouse_pos[1] + 12, tw + pad * 2, th + pad * 2)
    rect.right = min(rect.right, width - 4)
    rect.bottom = min(rect.bottom, height - 4)
    pygame.draw.rect(surface, (30, 30, 36), rect, border_radius=4)
    pygame.draw.rect(surface, (70, 70, 80), rect, 1, border_radius=4)
    surface.blit(tooltip_surf, (rect.left + pad, rect.top + pad))


def draw_spinner_arc(surface, center, radius, width):
    """One quarter-circle arc that rotates with the clock."""
    cx, cy = center
    start = math.radians((pygame.time.get_ticks() / 3) % 360)
    pygame.draw.arc(surface, (255, 255, 255),
                    (cx - radius, cy - radius, radius * 2, radius * 2),
                    start, start + math.radians(90), width)


class POINT(ctypes.Structure):
    _fields_ = [("x", ctypes.c_long), ("y", ctypes.c_long)]


def move_window_to_cursor(offset):
    """Drag the borderless window so `offset` stays under the cursor.

    Windows only: SDL has no portable way to move a window it didn't
    decorate, and other platforms simply don't drag.
    """
    if os.name != 'nt':
        return
    pt = POINT()
    ctypes.windll.user32.GetCursorPos(ctypes.byref(pt))
    hwnd = pygame.display.get_wm_info()['window']
    swp_nosize, swp_nozorder = 0x0001, 0x0004
    ctypes.windll.user32.SetWindowPos(hwnd, 0, pt.x - offset[0], pt.y - offset[1],
                                      0, 0, swp_nosize | swp_nozorder)


def button_at(buttons, pos):
    """Name of the first button whose rect contains pos.

    `buttons` maps name -> (rect, tooltip) in hit-test priority order.
    """
    return next((name for name, (rect, _) in buttons.items()
                 if rect.collidepoint(pos)), None)


class WindowDrag:
    """Drag-to-move for a borderless window, from a press on its title bar.

    The press only becomes a drag once the mouse travels a few pixels, so a
    plain click is still a click.
    """

    THRESHOLD = 6

    def __init__(self):
        self.reset()

    def reset(self):
        self.pending = False
        self.dragging = False
        self.start = (0, 0)

    def press(self, pos):
        self.pending = True
        self.dragging = False
        self.start = pos

    def motion(self, pos):
        if self.pending and not self.dragging:
            dx = abs(pos[0] - self.start[0])
            dy = abs(pos[1] - self.start[1])
            self.dragging = max(dx, dy) >= self.THRESHOLD
        if self.dragging:
            move_window_to_cursor(self.start)


def open_with_system(path, reveal=False):
    """Open `path` in its default app, or with reveal, show it in its folder."""
    try:
        if os.name == 'nt':
            if reveal:
                subprocess.Popen(['explorer', '/select,', os.path.normpath(path)])
            else:
                os.startfile(path)
            return
        # Selecting the file isn't portable outside Windows; open the folder.
        target = os.path.dirname(path) if reveal else path
        opener = 'open' if sys.platform == 'darwin' else 'xdg-open'
        subprocess.Popen([opener, target])
    except OSError as e:
        print(f"Error opening {path}: {e}")


class MediaLoadJob:
    """Background decode/resize job for one image or animated GIF.

    GIFs that will be upscaled are kept at native resolution in the worker and
    only scaled once per displayed frame on the main thread.  GIFs that will be
    downscaled are resized in the worker so memory stays bounded.  Statics are
    resized to display size (one-off cost).  Raw RGBA bytes are pushed through
    a queue; the main loop converts them to pygame surfaces on the main thread
    because SDL surfaces are not thread-safe.
    """

    def __init__(self, path, native_size, window_size, is_gif, start_ticks):
        self.path = path
        self.native_size = native_size
        self.window_size = window_size
        # Where the slide lands on screen.  Like the worker size below, the
        # worker may change it before the first frame (EXIF rotation).
        self.display_size = fit_within(native_size, window_size)
        self.is_gif = is_gif
        self.start_ticks = start_ticks
        # Frame count is discovered by the worker as it decodes.  Asking Pillow
        # for n_frames walks the whole file and stalls the main thread, which
        # is exactly the freeze we're trying to remove.
        self.total_frames = None if is_gif else 1

        # Only an UPSCALED GIF is kept at native size in the worker, so we scale
        # once per displayed frame instead of storing giant frames.  Everything
        # else - downscaled GIFs and all statics - is resized in the worker.
        # (The old condition was `is_gif and display < native`, which silently
        # sent every static down the native-size branch and blitted it
        # unresized at the display-size offset: a zoomed top-left crop.)
        # An animation may shrink this again once the worker knows how many
        # frames it has to hold at once - see _decode_gif.
        if is_gif and self.display_size[0] >= native_size[0]:
            self._set_worker_size(native_size)
        else:
            self._set_worker_size(self.display_size)

        # Bounded queue - see _DECODE_QUEUE_BYTES for why.
        self.cancel_event = threading.Event()
        self.queue = queue.Queue(maxsize=max(
            _DECODE_QUEUE_MIN,
            min(_DECODE_QUEUE_MAX, _DECODE_QUEUE_BYTES // self.frame_bytes)))
        self.surfaces = []
        self.durations = []

        # How much the buffer has been thinned in total, as a factor.  Only
        # _decimate writes it: a viewer divides its own frame index by however
        # much it has grown since that viewer last looked, so nothing has to
        # reach in and clear it, and a viewer that adopts the job later simply
        # starts from the value it finds.
        self.shrink_total = 1
        self.logged = False

        self.done = False
        self.error = None
        self.total_duration = 0
        # Running length estimate while the decode is in flight, so the slide
        # can be held for roughly the right time before EOF is reached.  The
        # worker writes it and the main thread reads it: one float, so there is
        # no half-updated state to see.
        self.est_total_duration = None
        self.first_frame_ticks = None
        self.done_ticks = None

        self.thread = threading.Thread(target=self._run, daemon=True)
        self.thread.start()

    def _set_worker_size(self, size):
        """Set the size decoded frames are stored at, and what follows from it.

        The worker may call this again before it queues its first frame; the
        main thread reads these only once a frame has arrived, so it never
        sees the size change under it.  The queue keeps the depth it was built
        with, which can only leave it more conservative.
        """
        self.worker_size = size
        self.worker_w, self.worker_h = size
        self.frame_bytes = max(1, self.worker_w * self.worker_h * 4)
        self.needs_display_scale = (size != self.display_size)

    def _run(self):
        # Wait for a decode slot (see _DECODE_SLOTS), giving up as soon as the
        # job is cancelled.  The file isn't opened until a slot is held, so a
        # queued job never keeps a handle that would block a delete.
        while not _DECODE_SLOTS.acquire(timeout=0.05):
            if self.cancel_event.is_set():
                return
        try:
            if self.cancel_event.is_set():
                return
            with Image.open(self.path) as im:
                if self.is_gif:
                    self._decode_gif(im)
                else:
                    self._decode_static(im)
        except Exception as e:
            # _put, not queue.put: the queue is bounded, and a cancelled job
            # has nobody draining it - a plain put would block this thread
            # forever with the source file still open.
            self._put(('error', str(e)))
        finally:
            _DECODE_SLOTS.release()

    def _put(self, item):
        """Blocking put that still honours cancellation.

        Where a worker waits for the main thread to catch up.  Returns False if
        the job was cancelled while waiting; the caller should stop decoding.
        """
        while not self.cancel_event.is_set():
            try:
                self.queue.put(item, timeout=0.1)
                return True
            except queue.Full:
                pass
        return False

    def _decode_static(self, im):
        # The orientation read before loading only steers draft() below; for
        # most formats it's in the header (PNG may load here, in the worker).
        stored_orientation = core.exif_orientation(im)

        # draft() lets JPEGs decode at a reduced DCT scale when we're
        # downscaling anyway - roughly 2x faster on a large photo, and visually
        # identical once LANCZOS runs. It's a no-op for formats that can't do
        # it, and passing mode=None leaves the mode alone.  The request is in
        # stored (pre-rotation) pixels, so a quarter-turned photo asks for the
        # target the other way round.
        draft_size = self.worker_size
        if stored_orientation in (5, 6, 7, 8):
            draft_size = draft_size[::-1]
        try:
            im.draft(None, draft_size)
        except (ValueError, OSError):
            pass

        # Phone photos are stored sideways with an EXIF tag saying so;
        # browsers (and so the web view) honour it.  load_oriented says what
        # is left to do once loaded - some loaders (TIFF, depending on the
        # Pillow version) rotate while loading.  The rotation runs on the
        # display-size result rather than the full-size source.
        transpose = _EXIF_TRANSPOSE.get(core.load_oriented(im))
        # So the on-screen box comes from the loaded pixels, not from the
        # header the job was sized with: a rotating loader changes the shape
        # during load(), and a quarter turn still to do swaps it again.  The
        # main thread reads the box only once this frame arrives.
        swaps = transpose in _AXIS_SWAPS
        self.display_size = fit_within(im.size[::-1] if swaps else im.size,
                                       self.window_size)
        self._set_worker_size(self.display_size)
        target = self.display_size[::-1] if swaps else self.display_size

        frame = im
        # Palette / bilevel / LA modes must be promoted before a smooth resize,
        # or we'd interpolate palette indices instead of colours.
        if frame.mode not in ('RGB', 'RGBA', 'L'):
            frame = frame.convert('RGBA')
        if frame.size != target:
            frame = frame.resize(target, _LANCZOS)
        if transpose is not None:
            frame = frame.transpose(transpose)
        frame = frame.convert('RGBA')

        if self._put(('frame', frame.tobytes(), 0, _is_opaque(frame))):
            self._put(('done', 1, 0))

    def _decode_gif(self, im):
        """Walk frames until EOF; the count is a by-product, not a prerequisite.

        Memory is capped rather than trusted: at most max_buffered frames are
        kept, so an arbitrarily long animation stays bounded instead of
        allocating one window-sized surface per source frame forever.  Only
        every keep_every'th frame is converted and resized, and the delays of
        the frames in between are added to the one that survives them, so
        playback keeps its real length and speed - it just gets choppier.
        """
        total_duration = 0
        count = 0        # source frames read
        emitted = 0      # frames handed to the main thread
        group = 0        # source frames folded into the pending frame so far
        pending_bytes = None
        pending_opaque = False
        pending_duration = 0
        # The "delay under 20ms means unspecified" rule is a GIF centisecond
        # quirk; WebP and APNG store honest millisecond delays.
        src_is_gif = (im.format == 'GIF')

        # Ask for the frame count first: it decides both how big the frames
        # are stored and how many of them are kept.  n_frames walks the frame
        # headers without rastering them - measured 0.02-1.4ms across 6-frame
        # to 700-frame files, under a tenth of one decode - and this runs on
        # the worker, so the main-thread stall the rest of the code avoids
        # n_frames for does not apply here.
        try:
            n_frames = im.n_frames
        except Exception:
            n_frames = 0

        # Store the frames smaller only when the animation would not fit at
        # window size anyway (see _GIF_MIN_BUFFERED_FRAMES); a short one keeps
        # its full resolution and the blit path that needs no per-frame
        # scaling.  An unknown or under-reported count just means no cap here
        # and a thinner buffer, which the rate backstop below handles.
        if n_frames * self.frame_bytes > _GIF_MEMORY_BUDGET:
            self._set_worker_size(_cap_pixels(self.worker_size,
                                              _GIF_MAX_FRAME_PIXELS))
        max_buffered = max(2, _GIF_MEMORY_BUDGET // self.frame_bytes)

        # Deciding the keep rate before decoding is what spares the dropped
        # frames their convert/resize/tobytes, and spares the main thread the
        # surfaces it would build and immediately throw away in a decimation.
        # It does NOT spare the raster: im.load() below runs for every source
        # frame either way, because a frame is only complete once the frames
        # it is composited on top of have been decoded.
        #
        # How far the count is trusted depends on where Pillow got it.  For
        # GIF it counts by seeking to EOF, so even a truncated file reports
        # what is really there and the rate can be set from it at once.  APNG
        # and WebP read it from a header field instead, so they start at 1 and
        # ramp towards it as the frames turn up - see _GIF_TRUST_SPAN.
        target_keep = 1
        if n_frames > max_buffered:
            target_keep = -(-n_frames // max_buffered)   # ceil
        keep_every = target_keep if src_is_gif else 1

        # A truncated or corrupt file raises out of the loop instead of
        # signalling EOF - Pillow reports "Truncated File Read" - and the
        # frames decoded before that point are still perfectly good.  So
        # the error is held rather than thrown: the tail below still ships
        # the pending group and a length, and _run reports the error after
        # that.  Otherwise a file that goes bad on its last frame plays as
        # a still with no duration at all.
        err = None
        try:
            while True:
                if self.cancel_event.is_set():
                    return
                try:
                    im.seek(count)
                except EOFError:
                    break

                # Pillow's WebP seek() is lazy - it only records the
                # requested frame index, and info['duration'] is refreshed
                # by load().  Reading the delay straight after seek()
                # therefore yields the PREVIOUS frame's delay (and None for
                # frame 0), and once frames start being skipped it yields
                # the last loaded frame's delay.  GIF and APNG fill info in
                # during seek, so this is a no-op for them beyond the decode
                # they already do on the next seek.
                try:
                    im.load()
                except Exception:
                    pass

                duration = im.info.get('duration') or 0
                if (duration <= 0
                        or (src_is_gif and duration < _GIF_MIN_FRAME_MS)):
                    duration = _GIF_DEFAULT_FRAME_MS
                total_duration += duration
                count += 1
                if n_frames > count:
                    # Keep the main thread's slide-hold decision honest
                    # before EOF (see _update_gif_duration_estimate).
                    # Measured per SOURCE frame, so thinning the buffer
                    # doesn't skew it; a header that over-reports only makes
                    # the estimate long, and the hold has its own ceiling.
                    self.est_total_duration = total_duration * n_frames / count

                if group == 0:
                    # First source frame of a group is the one we keep.
                    frame = im.convert('RGBA')
                    if frame.size != self.worker_size:
                        frame = frame.resize(self.worker_size, _BILINEAR)
                    pending_bytes = frame.tobytes()
                    # A frame with no alpha band and no transparency index
                    # can only convert to alpha=255 everywhere, and resizing
                    # a constant band leaves it constant - so the scan is
                    # skippable.  That is the common case for GIF, where it
                    # saves a full pass per frame.
                    pending_opaque = (('transparency' not in im.info
                                       and 'A' not in im.getbands())
                                      or _is_opaque(frame))
                    pending_duration = 0
                pending_duration += duration
                group += 1

                if group >= keep_every:
                    if not self._put(('frame', pending_bytes, pending_duration,
                                      pending_opaque)):
                        return
                    emitted += 1
                    group = 0

                    if (emitted > max_buffered
                            or (keep_every * 2 <= target_keep
                                and count >= keep_every * _GIF_TRUST_SPAN)):
                        # Halve the rate from here, and have the main thread
                        # thin what it already holds by the same factor.
                        # Either the buffer is full - the file has more frames
                        # than its header promised, or promised nothing - or
                        # enough source frames have now turned up to believe
                        # the next step towards the rate the header asked for.
                        # Strictly greater above, so a rate that lands exactly
                        # on the budget isn't halved again for being on target.
                        keep_every *= 2
                        emitted = (emitted + 1) // 2
                        if not self._put(('decimate', 2)):
                            return
        except Exception as e:
            err = e

        # Trailing partial group, so the last frames aren't dropped.
        if group and not self._put(('frame', pending_bytes, pending_duration,
                                    pending_opaque)):
            return

        self._put(('done', count, total_duration))
        if err is not None:
            raise err

    def _decimate(self, factor):
        """Thin the buffered frames by `factor`, merging the dropped delays.

        The batch form of the rule _decode_gif applies while streaming: the
        first frame of each group survives and takes the whole group's delay.
        The two must agree, or the already-buffered prefix and the tail decoded
        after it play at different speeds.

        Mutates the lists in place: InstantSlideshow aliases them as
        scaled_gif_frames / gif_durations, so rebinding here would leave it
        pointing at the old buffer.

        Only a factor below 2 returns early, and only because it is a no-op.
        Anything that thins the buffer MUST fall through to shrink_total, or
        the main thread keeps an index into a buffer that has moved under it.
        Slicing already handles a buffer too short to thin.
        """
        if factor < 2:
            return
        self.surfaces[:] = self.surfaces[::factor]
        self.durations[:] = [sum(self.durations[i:i + factor])
                             for i in range(0, len(self.durations), factor)]
        self.shrink_total *= factor

    def drain(self, max_ms):
        """Convert queued raw frames into pygame surfaces for up to max_ms.

        The time box keeps the main thread from starving the decoder with big
        frombytes() copies.  Returns True if at least one surface was added.
        """
        added = 0
        start = pygame.time.get_ticks()
        while pygame.time.get_ticks() - start < max_ms:
            try:
                item = self.queue.get_nowait()
            except queue.Empty:
                break

            kind = item[0]
            if kind == 'frame':
                _, data, duration, opaque = item
                surf = pygame.image.frombytes(data, self.worker_size, 'RGBA')
                # Convert to the display's pixel format.  Without this every
                # blit has to reorder channels and alpha-blend in software,
                # which costs ~20x more than the blit itself.  A fully opaque
                # frame drops the alpha channel entirely and blits several
                # times cheaper again; the background is filled black before
                # every blit anyway, so there is nothing to blend with.
                try:
                    surf = surf.convert() if opaque else surf.convert_alpha()
                except pygame.error:
                    pass  # display not ready; unconverted still renders
                self.surfaces.append(surf)
                self.durations.append(duration)
                if self.first_frame_ticks is None:
                    self.first_frame_ticks = pygame.time.get_ticks()
                added += 1
            elif kind == 'decimate':
                self._decimate(item[1])
            elif kind == 'done':
                _, self.total_frames, self.total_duration = item
                self.done = True
                self.done_ticks = pygame.time.get_ticks()
            elif kind == 'error':
                self.error = item[1]
                self.done = True
                self.done_ticks = pygame.time.get_ticks()
        return added > 0

    def cancel(self):
        self.cancel_event.set()
        # Drop queued raw data so the cancelled job releases memory quickly.
        while True:
            try:
                self.queue.get_nowait()
            except queue.Empty:
                break


def _char_kind(char):
    """Which font renders a character: 0 Latin/local, 1 CJK, 2 emoji/symbol."""
    code = ord(char)
    # Supplementary planes (most emoji), Misc Symbols and Dingbats.
    if code > 0xFFFF or 0x2600 <= code <= 0x27BF:
        return 2
    if (0x4E00 <= code <= 0x9FFF        # CJK Unified Ideographs
            or 0x3000 <= code <= 0x30FF  # CJK punctuation, Hiragana, Katakana
            or 0x1100 <= code <= 0x11FF  # Hangul Jamo
            or 0x3130 <= code <= 0x318F  # Hangul Compatibility Jamo
            or 0xAC00 <= code <= 0xD7AF):  # Hangul Syllables
        return 1
    return 0


class InstantSlideshow:
    """One slideshow session: a list file, its order, and the window."""

    # Header buttons and tooltips, right to left on screen: hit-test order.
    _BUTTON_TIPS = {
        'close': 'Close',
        'folder': 'Open folder',
        'media': 'Open image',
        'trash': 'Move to trash',
        'back': 'Back to picker',
        'plus': 'Increase duration',
        'minus': 'Decrease duration',
    }

    def __init__(self, file_path, duration=None, sort_order=None,
                 start_image=None, seed=None, start_index=None):
        """Load and order the list.  Raises SlideshowError if unplayable.

        start_image / start_index resume a saved session: the image is looked
        up first and the index is the fallback, like the web view does.
        """
        self.list_path = os.path.abspath(file_path.strip().strip('"'))
        self.slide_duration = int(core.clamp_duration(
            core.DEFAULT_DURATION if duration is None else duration) * 1000)
        self.sort_order = sort_order if sort_order in core.SORT_ORDERS else core.DEFAULT_SORT
        self.resumed = start_image is not None or start_index is not None

        self.image_paths = self._load_paths()
        self.seed = core.order_paths(self.image_paths, self.sort_order, seed)
        print(f"{Fore.MAGENTA}Order: {self.sort_order}"
              + (f" (seed {self.seed})" if self.seed is not None else ''))

        self.current_index = 0
        if self.resumed:
            self.current_index = core.resume_index(self.image_paths, start_image,
                                                   start_index)
            print(f"{Fore.CYAN}Resuming at slide {Style.BRIGHT}"
                  f"{self.current_index + 1}/{len(self.image_paths)}")

        self.current_image = None
        self.img_x = 0
        self.img_y = 0
        self.display_surface = None
        self.width = self.height = 0
        self.clock = pygame.time.Clock()
        self.running = True

        # Fonts covering CJK and emoji filenames on Windows, in priority order.
        # SysFont takes the first installed name; Arial is the last resort.
        self.font_cjk = pygame.font.SysFont([
            'malgun gothic', 'microsoft yahei', 'msyahei', 'microsoft jhenghei',
            'gulim', 'meiryo', 'ms gothic', 'arial unicode ms', 'arial'], 16)
        self.font_emoji = pygame.font.SysFont(['segoe ui emoji', 'apple color emoji', 'arial'], 16)
        self.font_local = load_local_font(16)
        self.font_text = self.font_local or self.font_cjk
        self.tooltip_font = ui_font(11)

        self.last_switch_time = 0
        self.paused = False
        self.pause_start_time = 0
        self.drag = WindowDrag()
        self.pressed_control = None
        self.pending_delete_index = -1
        self.next_action = 'exit'  # 'picker' returns to the picker on exit

        self.caption_text = ""
        self._caption_cache_key = None
        self._caption_cache_surf = None
        self._header_bg = None
        self._dim_overlay = None
        self._last_saved_state = None
        self._last_save_ticks = 0
        self._last_frame_key = None
        # The file whose prefetch failed, so a broken next slide is tried
        # once per visit to this slide instead of on every frame.  Cleared
        # whenever the current slide changes (_show_index).
        self._prefetch_failed = None

        # Image / GIF playback state (updated from the active MediaLoadJob).
        # _reset_playback_state owns every field of it except last_gif_update,
        # which is a clock rather than a description of the current slide.
        self.last_gif_update = 0
        self._reset_playback_state()

        # Async loading jobs.  current_job is what we are currently displaying
        # (or about to display); prefetch_job warms up current_index + 1.
        self.current_job = None
        self.prefetch_job = None

    def _load_paths(self):
        if not os.path.isfile(self.list_path):
            raise SlideshowError(f"File not found: {self.list_path}")
        print(f"{Fore.CYAN}Reading paths from {Style.BRIGHT}{self.list_path}")
        try:
            paths, line_count, encoding = core.read_list_file(self.list_path)
        except OSError as e:
            raise SlideshowError(f"Could not read {self.list_path}: {e}") from None
        print(f"{Fore.GREEN}Loaded {Style.BRIGHT}{len(paths)}{Style.NORMAL}{Fore.GREEN} "
              f"valid images from {line_count} lines ({encoding}).")
        if not paths:
            raise SlideshowError(f"No images found in {self.list_path}")
        return paths

    # -- lifecycle ------------------------------------------------------

    def play(self):
        """Open the window and run until closed; returns next_action."""
        self._begin()
        try:
            self.run()
        finally:
            self._finish()
        return self.next_action

    def _begin(self):
        self._record_session(self.image_paths[self.current_index] if self.resumed else None)
        self.setup_window()
        self.load_current_image()

    def _finish(self):
        # Stop the workers: a worker blocked on a full queue that nobody will
        # drain again would otherwise spin forever holding its decoded frames,
        # an open file handle and a decode slot.
        self._cancel_jobs()
        try:
            self._save_session_state()
        except Exception as e:
            print(f"{Fore.YELLOW}Warning: could not save session state: {e}")

    def setup_window(self):
        os.environ['SDL_VIDEO_CENTERED'] = '1'

        # Reinit display so Info() reports the monitor size, not a prior
        # window's size (e.g. the 420x420 picker).
        pygame.display.quit()
        pygame.display.init()

        info = pygame.display.Info()
        self.width = int(info.current_w * 0.8)
        self.height = int(info.current_h * 0.8)

        self.display_surface = pygame.display.set_mode((self.width, self.height), pygame.NOFRAME)
        pygame.display.set_caption("Instant Slideshow")
        self._compute_header_layout()

    def _compute_header_layout(self):
        width = self.display_surface.get_width()
        self.header_h = 50
        btn_size = 24
        margin = 12
        spacing = 10

        # Button areas (right-to-left): [close] [folder] [media] [trash] [back] [+ dur -]
        self.close_rect = pygame.Rect(width - btn_size - margin, margin, btn_size, btn_size)
        self.folder_rect = pygame.Rect(self.close_rect.left - spacing - btn_size, margin, btn_size, btn_size)
        self.media_rect = pygame.Rect(self.folder_rect.left - spacing - btn_size, margin, btn_size, btn_size)
        self.trash_rect = pygame.Rect(self.media_rect.left - spacing - btn_size, margin, btn_size, btn_size)
        self.back_rect = pygame.Rect(self.trash_rect.left - spacing - btn_size, margin, btn_size, btn_size)

        dur_btn_w = 20
        dur_text_w = 50
        self.plus_rect = pygame.Rect(self.back_rect.left - spacing - dur_btn_w, margin, dur_btn_w, btn_size)
        self.dur_text_rect = pygame.Rect(self.plus_rect.left - dur_text_w, margin, dur_text_w, btn_size)
        self.minus_rect = pygame.Rect(self.dur_text_rect.left - dur_btn_w, margin, dur_btn_w, btn_size)
        self.dur_control_rect = pygame.Rect(self.minus_rect.left, margin, self.plus_rect.right - self.minus_rect.left, btn_size)

        hit_padding = 12
        self.dur_control_hit_rect = self.dur_control_rect.inflate(hit_padding, hit_padding)
        self.buttons = {name: (getattr(self, f'{name}_rect').inflate(hit_padding, hit_padding), tip)
                        for name, tip in self._BUTTON_TIPS.items()}
        # The caption stops short of the controls instead of running under them.
        self._caption_width = max(0, self.minus_rect.left - 25)

    # -- jobs -----------------------------------------------------------

    @staticmethod
    def _same_file(a, b):
        return core.normalize_path(a) == core.normalize_path(b)

    def _cancel_jobs(self):
        """Cancel every in-flight loading job and detach it.

        Returns without waiting: the workers notice the flag at the top of
        their next frame and exit on their own.  The delete path, which needs
        a file handle actually closed, uses _cancel_job_holding instead.
        """
        for job in (self.current_job, self.prefetch_job):
            if job:
                job.cancel()
        self.current_job = None
        self.prefetch_job = None

    def _cancel_job_holding(self, path):
        """Cancel and detach only the job that is decoding `path`, and join it.

        A worker only notices the cancel flag at the top of its next frame,
        and until it returns it is still inside `with Image.open(path)` - on
        Windows that open handle makes send2trash fail with a sharing
        violation, so the delete path waits for the thread to let go.  The
        other job is left running on purpose, and joining it would be wrong
        twice over: it does not hold the file, and after a delete it is
        usually the prefetch of the slide that replaces the deleted one.
        """
        for attr in ('current_job', 'prefetch_job'):
            job = getattr(self, attr)
            if job and self._same_file(job.path, path):
                job.cancel()
                # A static photo has no cancellation point inside its decode,
                # so allow for a large one finishing.
                job.thread.join(timeout=2.0)
                setattr(self, attr, None)

    def _show_index(self, index):
        """Make `index` the current slide.

        Adopts the prefetch job when it already holds that file, which saves
        decoding from scratch an image the background worker has frames for -
        the ordinary case when advancing, and after a delete, where the slide
        taking the deleted one's place is exactly the file being prefetched.
        Otherwise the slide is decoded from scratch.
        """
        self.current_index = index
        self._prefetch_failed = None
        if not (self.prefetch_job
                and self.prefetch_job.surfaces
                and self._same_file(self.prefetch_job.path,
                                    self.image_paths[index])):
            self.load_current_image()
            return
        if self.current_job:
            self.current_job.cancel()
        self.current_job = self.prefetch_job
        self.prefetch_job = None
        self._activate_job(self.current_job)
        # Prefetch for the new current slide will be started by _drain_jobs
        # once this job finishes decoding.
        self._set_caption()

    @staticmethod
    def _probe_media(path):
        """Read the header only: (is_animated, native_size).

        is_animated seeks a single frame, which is cheap.  n_frames is
        deliberately NOT touched - it scans the whole file and stalls the main
        thread, which is exactly the freeze we're trying to remove.  Raises
        whatever Pillow raises; callers decide how to report it.
        """
        with Image.open(path) as im:
            # The format gate matters as much as the flag - see _ANIMATED_FORMATS.
            is_gif = (getattr(im, "is_animated", False)
                      and im.format in _ANIMATED_FORMATS)
            return is_gif, im.size

    def _reset_playback_state(self):
        """Clear everything that describes the slide currently on screen.

        The decoded surface in current_image is deliberately left alone: the
        old image stays visible until the incoming job's first frame lands.
        """
        self.is_gif = False
        self.scaled_gif_frames = []
        self.gif_durations = []
        self.current_gif_frame = 0
        self.gif_total_duration = 0
        self.gif_loop_done = True
        self._gif_display_size = None
        self._last_displayed_frame = None
        self._scaled_dests = {}
        # How much thinning of the current job's buffer is already reflected
        # in current_gif_frame - see _drain_jobs.
        self._shrink_seen = 1

    def _start_prefetch(self):
        """Begin decoding the next slide in the background."""
        if len(self.image_paths) <= 1:
            return
        path = self.image_paths[(self.current_index + 1) % len(self.image_paths)]
        if path == self._prefetch_failed:
            return
        try:
            is_gif, native_size = self._probe_media(path)
        except Exception:
            self._prefetch_failed = path
            return
        self.prefetch_job = MediaLoadJob(path, native_size, (self.width, self.height),
                                         is_gif, pygame.time.get_ticks())

    def _activate_job(self, job):
        """Point playback state at a job whose first frame has arrived."""
        now = pygame.time.get_ticks()

        # _reset_playback_state owns the per-slide fields, index-keyed caches
        # included; what the job defines is bound after it.  Thinning the job
        # did before it was adopted is already baked into the buffer it hands
        # over, so the cursor starts from where the job is now - a job
        # decimated while it was still the prefetch must not have that factor
        # applied again to an index that starts at 0.
        self._reset_playback_state()
        self._shrink_seen = job.shrink_total

        self.img_x = (self.width - job.display_size[0]) // 2
        self.img_y = (self.height - job.display_size[1]) // 2
        self.is_gif = job.is_gif
        self.scaled_gif_frames = job.surfaces
        self.gif_durations = job.durations
        self._gif_display_size = (job.display_size
                                  if job.needs_display_scale else None)
        self.last_gif_update = now
        self.last_switch_time = now

        if job.surfaces:
            self.current_image = self._gif_display_surface(0)

        if job.is_gif:
            self.gif_loop_done = False
            self._update_gif_duration_estimate()
        else:
            self.gif_total_duration = 0
            self.gif_loop_done = True

    def _gif_display_surface(self, index):
        """Return the current GIF frame scaled to display size when needed.

        Caches the last scaled frame so we only scale once per displayed frame,
        and reuses the destination surfaces so we aren't allocating a multi-MB
        surface every tick during playback.
        """
        if (index == self._last_displayed_frame
                and self.current_image is not None):
            return self.current_image

        surf = self.scaled_gif_frames[index]
        if self._gif_display_size is not None:
            # The destination must match the frame's pixel format exactly.
            # Frames are converted individually - opaque ones with convert(),
            # transparent ones with convert_alpha() - so a GIF that fills in its
            # holes partway through switches format mid-animation.  pygame does
            # NOT reject a mismatched destination of the same bit depth: it
            # writes the RGB through and leaves the alpha byte at 0, so every
            # opaque frame scaled into an SRCALPHA destination blits as fully
            # transparent, i.e. the animation goes black.
            # One destination per format, not one overall: an animation whose
            # frames alternate between opaque and transparent would otherwise
            # miss the cache on every single frame and allocate a display-sized
            # surface 60 times a second - the exact cost this reuse exists to
            # avoid.  There are only ever two formats, so the dict stays tiny.
            key = (surf.get_bitsize(), surf.get_masks())
            dest = self._scaled_dests.get(key)
            if dest is not None:
                try:
                    pygame.transform.smoothscale(surf, self._gif_display_size,
                                                 dest)
                except (ValueError, pygame.error):
                    dest = None     # no longer compatible; mint a fresh one
            if dest is None:
                # Let smoothscale mint the destination on the first frame, then
                # reuse it.  Building it with pygame.Surface(size, flags, surf)
                # looks equivalent but is NOT: with SRCALPHA set at 32bpp pygame
                # ignores the source masks and hands back its own channel order,
                # which swaps red and blue.
                dest = pygame.transform.smoothscale(surf,
                                                    self._gif_display_size)
                self._scaled_dests[key] = dest
            surf = dest
        self._last_displayed_frame = index
        return surf

    def _update_gif_duration_estimate(self):
        """Keep gif_total_duration reasonable while a GIF is still decoding.

        The running estimate comes from the worker, the only side that knows
        how far through the source file it is; the exact total replaces it at
        EOF, and a file whose header carries no frame count stays unknown for
        the whole decode.
        """
        if not self.current_job or not self.is_gif:
            return
        if self.current_job.done:
            self.gif_total_duration = self.current_job.total_duration
        elif self.current_job.est_total_duration:
            self.gif_total_duration = int(self.current_job.est_total_duration)
        else:
            # No frame count in the header, so the length stays unknown until
            # the worker hits EOF.
            self.gif_total_duration = _GIF_DURATION_UNKNOWN

    def _gif_holds_slide(self, now):
        """True while the current GIF should keep the slide from advancing.

        Full-loop playback: an animation longer than the slide duration holds
        the slide until it has played through once.  A GIF that is still
        decoding has no known length - gif_total_duration is
        _GIF_DURATION_UNKNOWN - so it gets the tighter ceiling, or it would
        hold the slide for the whole decode and then the whole animation.
        Nothing is held past _GIF_MAX_HOLD_MS, including when the slide
        duration is longer than that: the ordinary slide timer governs from
        there, and it has not elapsed yet.
        """
        if (not self.is_gif or self.gif_loop_done
                or self.gif_total_duration <= self.slide_duration):
            return False
        max_hold = _GIF_MAX_HOLD_MS
        if self.gif_total_duration == _GIF_DURATION_UNKNOWN:
            max_hold = min(max_hold,
                           self.slide_duration * _GIF_MAX_HOLD_FACTOR)
        return now - self.last_switch_time < max_hold

    @staticmethod
    def _log_job_done(job):
        """Print decode timing for the current slide once it finishes."""
        if job.done_ticks is None:
            return
        first_ms = (job.first_frame_ticks - job.start_ticks
                    if job.first_frame_ticks else None)
        total_ms = job.done_ticks - job.start_ticks
        name = os.path.basename(job.path)
        if job.is_gif:
            # What was kept, not what was read: total_frames counts source
            # frames (and is None when the decode errored out before EOF),
            # so on its own it hides the one thing worth seeing here - that
            # the animation was thinned to fit the memory budget.
            kept = len(job.surfaces)
            source = job.total_frames
            frames = (f"{kept} of {source} frames" if source and source != kept
                      else f"{kept} frames")
            print(f"{Fore.CYAN}Decoded GIF {name}: first frame {first_ms}ms, "
                  f"full decode {total_ms}ms ({frames})"
                  f"{Style.RESET_ALL}")
        else:
            print(f"{Fore.CYAN}Decoded {name}: {total_ms}ms{Style.RESET_ALL}")

    def _drain_jobs(self):
        """Pull decoded frames from the worker threads into pygame surfaces."""
        # Current job: time-boxed drain so the main thread never starves the
        # decoder with big frombytes() copies, while still staying ahead of
        # real-time playback.  The budget is larger while the slide has barely
        # any frames, so the opening frames land together instead of trickling.
        job = self.current_job
        if job:
            had_any = bool(job.surfaces)
            job.drain(_STARTUP_DRAIN_MS if len(job.surfaces) < _STARTUP_FRAMES
                      else _CURRENT_DRAIN_MS)

            if self.scaled_gif_frames is job.surfaces:
                shrink = job.shrink_total // self._shrink_seen
                if shrink > 1:
                    # The decoder thinned the buffer under us.  Remap the frame
                    # we're showing and drop the scaled-frame cache, which is
                    # keyed by index.  The clamp is unreachable given the index
                    # is always in range before the divide, but an IndexError
                    # here would take the window down.
                    self._shrink_seen = job.shrink_total
                    self.current_gif_frame = min(
                        self.current_gif_frame // shrink,
                        max(0, len(self.scaled_gif_frames) - 1))
                    self._last_displayed_frame = None

            if not had_any and job.surfaces:
                # First frame just arrived - switch to it.
                self._activate_job(job)
            elif self.is_gif and job.surfaces:
                self._update_gif_duration_estimate()

            if job.done and not job.logged:
                job.logged = True
                self._log_job_done(job)

            if job.error and not job.surfaces:
                print(f"Error loading image {job.path}: {job.error}")
                self._reset_playback_state()
                self.current_image = None
                self.current_job = None

        # Prefetch: lower priority, time-boxed even more.
        if self.prefetch_job:
            self.prefetch_job.drain(_PREFETCH_DRAIN_MS)
            if self.prefetch_job.error:
                self._prefetch_failed = self.prefetch_job.path
                self.prefetch_job.cancel()
                self.prefetch_job = None

        # Don't start prefetching the next slide until the current one is fully
        # decoded (or errored).  This keeps the current GIF decoder from losing
        # the GIL to a second worker during the critical first-loop playback.
        if ((self.current_job is None or self.current_job.done)
                and self.prefetch_job is None):
            self._start_prefetch()

    def _set_caption(self):
        """Refresh the window title and overlay caption for the current slide."""
        # Forward slashes: a backslash renders as a Yen symbol in CJK fonts.
        display_path = self.image_paths[self.current_index].replace('\\', '/')
        self.caption_text = (f"Slide {self.current_index + 1}/"
                             f"{len(self.image_paths)} - {display_path}")
        pygame.display.set_caption(self.caption_text)

    def load_current_image(self):
        path = self.image_paths[self.current_index]
        self._set_caption()

        self._cancel_jobs()

        # Reset playback state.  The old image stays on screen until the new
        # one has decoded its first frame.
        self._reset_playback_state()

        now = pygame.time.get_ticks()
        self.last_switch_time = now
        self.last_gif_update = now

        try:
            is_gif, native_size = self._probe_media(path)
        except Exception as e:
            print(f"Error loading image {path}: {e}")
            self.current_image = None
            return

        # img_x/img_y are deliberately NOT updated here.  The previous image is
        # still on screen until this job's first frame arrives, so moving the
        # offsets now would yank it to the incoming image's centring - a visible
        # jump whenever the two have different aspect ratios.  _activate_job
        # sets them at the moment the new frame is actually swapped in.

        if is_gif:
            self.is_gif = True
            self.gif_loop_done = False
            self.gif_total_duration = _GIF_DURATION_UNKNOWN

        # Statics go through the same background job as GIFs.  Decoding a 20MB+
        # photo inline used to block the event loop for ~1s, so the window
        # froze and the click that triggered it wasn't processed until after -
        # which read as "the button didn't work".
        self.current_job = MediaLoadJob(path, native_size, (self.width, self.height),
                                        is_gif, now)
        # Prefetch is intentionally NOT started here; _drain_jobs starts it once
        # the current slide has finished decoding, so the two decoders don't
        # fight over the GIL while the user is waiting on this one.

    def next_image(self):
        self._show_index((self.current_index + 1) % len(self.image_paths))

    def prev_image(self):
        self._show_index((self.current_index - 1) % len(self.image_paths))

    # -- actions --------------------------------------------------------

    def toggle_pause(self):
        self.paused = not self.paused
        now = pygame.time.get_ticks()
        if self.paused:
            self.pause_start_time = now
        else:
            # Push the deadline forward by the time this slide spent paused.
            # A slide shown during the pause (navigating, or a decode that
            # finished) restarted the clock then, so only the part of the
            # pause after that counts - adding the whole pause held such a
            # slide for the entire pause length again on resume.
            self.last_switch_time += now - max(self.pause_start_time,
                                               self.last_switch_time)

    def _step_duration(self, steps):
        seconds = core.step_duration(self.slide_duration / 1000, steps)
        self.slide_duration = round(seconds * 1000)

    def _activate_button(self, name):
        if name == 'close':
            self.running = False
        elif name == 'folder':
            open_with_system(self.image_paths[self.current_index], reveal=True)
        elif name == 'media':
            open_with_system(self.image_paths[self.current_index])
        elif name == 'trash':
            self.delete_image_at(self.pending_delete_index)
        elif name == 'back':
            self.next_action = 'picker'
            self.running = False
        elif name == 'plus':
            self._step_duration(1)
        elif name == 'minus':
            self._step_duration(-1)

    def delete_image_at(self, idx):
        if not 0 <= idx < len(self.image_paths):
            return
        path = self.image_paths[idx]

        # Paint the overlay BEFORE the cancel/join below, which can hold the
        # main thread for a moment - otherwise the longest part of the delete
        # is a frozen window with no feedback at all.
        self._draw_busy_overlay("Deleting...")

        # Stop the worker holding the file being deleted and release its
        # frames: send2trash can block for a while, and on Windows it fails
        # outright while a worker still has the file open, so this waits for
        # that thread.  The other job is deliberately left alone - it is
        # normally the prefetch of the slide that replaces this one, which
        # _show_index below adopts instead of decoding it twice.
        self._cancel_job_holding(path)
        self._reset_playback_state()

        try:
            send2trash(os.path.normpath(path))
            print(f"{Fore.YELLOW}Moved to Recycle Bin: {Style.BRIGHT}{path}")
        except Exception as e:
            print(f"{Fore.RED}Error deleting {path}: {e}")
            # The current slide's job was cancelled above and its frames
            # dropped, so without this the slide is frozen on a stale surface
            # with no live decoder - permanently, if the slideshow is paused.
            self.load_current_image()
            return
        finally:
            # Drop clicks that queued up during the blocking delete so
            # they don't replay as extra deletes on the next image.
            pygame.event.clear([pygame.MOUSEBUTTONDOWN, pygame.MOUSEBUTTONUP])

        del self.image_paths[idx]

        if not self.image_paths:
            print(f"{Fore.YELLOW}Playlist is empty. Exiting.")
            self.running = False
            return

        if idx < self.current_index:
            self.current_index -= 1
        if self.current_index >= len(self.image_paths):
            self.current_index = 0
        # Deleting the current slide leaves current_index pointing at what was
        # the next one - the file the prefetch has been decoding - so this
        # usually adopts a slide that is already decoded.  Either way it has to
        # go through _show_index: the cancelled job left no live decoder
        # behind, and _reset_playback_state dropped its frames.
        self._show_index(self.current_index)

    # -- persistence ----------------------------------------------------

    def _save_session_state(self, force=True):
        """Persist the resume position.

        Called periodically as well as on exit, so a crash loses at most one
        checkpoint interval instead of the whole session.  Skips the write when
        nothing has changed, so idle slides don't touch the disk.
        """
        if not self.image_paths:
            return
        last_image = self.image_paths[self.current_index]
        state = (last_image, self.current_index, len(self.image_paths),
                 self.slide_duration)
        if not force and state == self._last_saved_state:
            return
        self._record_session(last_image)
        self._last_saved_state = state
        self._last_save_ticks = pygame.time.get_ticks()

    def _record_session(self, last_image):
        """Write this session's settings and position to recents.json."""
        core.upsert_session(self.list_path, self.sort_order, create=True,
                            duration=self.slide_duration / 1000, seed=self.seed,
                            last_image=last_image, last_index=self.current_index,
                            total=len(self.image_paths))

    def _maybe_checkpoint(self, now):
        """Save the resume position on an interval, if it moved."""
        if now - self._last_save_ticks < _CHECKPOINT_MS:
            return
        # Reset the clock even when nothing changed, so an idle slideshow
        # isn't re-checking every single tick.
        self._last_save_ticks = now
        self._save_session_state(force=False)

    # -- main loop ------------------------------------------------------

    def run(self):
        while self.running:
            now = pygame.time.get_ticks()

            # Pull frames from the background decode threads into pygame
            # surfaces.  Current job is drained fully; prefetch is throttled.
            self._drain_jobs()
            self._maybe_checkpoint(now)
            self._maybe_auto_advance(now)
            self._advance_gif(now)
            had_events = False
            for event in pygame.event.get():
                had_events = True
                self._handle_event(event)
                if not self.running:
                    # Closing (or deleting the last slide) ends the session
                    # here: later events in the batch would act on a list
                    # that may now be empty.
                    break
            busy = self._render(force=had_events)
            # 30fps quantises GIF frame changes to 33ms, which judders common
            # 40/50/60ms timings.  Run at 60 while a GIF is animating or the
            # loader is spinning; idle static slides don't need it.
            self.clock.tick(60 if busy else 30)

    def _maybe_auto_advance(self, now):
        # Don't let the timer advance past a slide the user never saw - a
        # slow photo would otherwise be skipped while still decoding.
        still_loading = bool(self.current_job
                             and not self.current_job.surfaces
                             and not self.current_job.error)
        # Freeze auto-advance while a UI button is held so the release
        # acts on the image the user was looking at when they pressed.
        if (not self.paused
                and self.pressed_control is None
                and now - self.last_switch_time > self.slide_duration
                and not self._gif_holds_slide(now)
                and not still_loading):
            self.next_image()

    def _advance_gif(self, now):
        if not (self.is_gif and self.scaled_gif_frames):
            return
        job = self.current_job
        # Start animating as soon as a couple of frames exist; playback then
        # chases the decoder rather than waiting on a buffer.
        if len(self.scaled_gif_frames) < _GIF_START_FRAMES and not (job and job.done):
            # Only one frame so far - hold it, but don't let the clock drift
            # or we'll fast-forward the moment frame 2 lands.
            self.last_gif_update = now
            return

        # Cap catch-up to one pass over the buffer.  After a stall (a folder
        # dialog, send2trash, a long startup drain) the clock can be seconds
        # behind, and stepping frame by frame to catch up would fast-forward
        # the animation; resync instead.  Zero-length delays can't get here -
        # they are clamped at decode time - so this is purely about stalls.
        steps = 0
        max_steps = len(self.scaled_gif_frames) + 1
        while now - self.last_gif_update > self.gif_durations[self.current_gif_frame]:
            steps += 1
            if steps > max_steps:
                self.last_gif_update = now
                break
            frame_duration = self.gif_durations[self.current_gif_frame]
            next_frame = self.current_gif_frame + 1

            if next_frame >= len(self.scaled_gif_frames):
                # Only wrap to frame 0 once the whole GIF is decoded.  Until
                # then, slide the clock forward and wait for the decoder so
                # playback stays smooth.
                if job and not job.done:
                    self.last_gif_update = now
                    break
                next_frame = 0
                self.gif_loop_done = True

            self.current_gif_frame = next_frame
            self.last_gif_update += frame_duration

        # Scale only the final frame we landed on this tick, and only if its
        # index actually changed.
        self.current_image = self._gif_display_surface(self.current_gif_frame)

    def _handle_event(self, event):
        if event.type == pygame.QUIT:
            self.running = False
        elif event.type == pygame.KEYDOWN:
            # Esc deliberately does nothing: it closed the window by accident.
            if event.key == pygame.K_RIGHT:
                self.next_image()
            elif event.key == pygame.K_LEFT:
                self.prev_image()
            elif event.key == pygame.K_SPACE:
                self.toggle_pause()
        elif event.type == pygame.MOUSEBUTTONDOWN:
            self._handle_mouse_down(event)
        elif event.type == pygame.MOUSEBUTTONUP and event.button == 1:
            pressed = self.pressed_control
            if (pressed and not self.drag.dragging
                    and self.buttons[pressed][0].collidepoint(event.pos)):
                self._activate_button(pressed)
            self.pressed_control = None
            self.drag.reset()
        elif event.type == pygame.MOUSEMOTION:
            self.drag.motion(event.pos)

    def _handle_mouse_down(self, event):
        on_duration = self.dur_control_rect.collidepoint(event.pos)
        if event.button == 1:
            self.pressed_control = None
            self.drag.reset()
            name = button_at(self.buttons, event.pos)
            if name:
                self.pressed_control = name
                if name == 'trash':
                    self.pending_delete_index = self.current_index
            elif event.pos[1] < self.header_h:
                # The title bar drags the window, except over the duration.
                if not self.dur_control_hit_rect.collidepoint(event.pos):
                    self.drag.press(event.pos)
            else:
                self.prev_image()
        elif event.button == 2:
            self.toggle_pause()
        elif event.button == 3:
            self.next_image()
        elif event.button == 4:     # wheel up
            if on_duration:
                self._step_duration(1)
            else:
                self.prev_image()
        elif event.button == 5:     # wheel down
            if on_duration:
                self._step_duration(-1)
            else:
                self.next_image()

    # -- drawing --------------------------------------------------------

    def _render(self, force):
        """Draw the frame if anything on it can have changed.

        Returns whether something is animating.  A static slide with no
        input is the same picture every tick, so it is drawn once instead of
        30 times a second - an idle slideshow spends most of its life there.
        Any event (mouse motion for hover and tooltips, window exposure)
        forces a redraw.
        """
        job = self.current_job
        awaiting_first = bool(job and not job.surfaces and not job.error)
        # Any slow media - photo or GIF - gets the centred loader once it has
        # been decoding longer than the flicker threshold.
        show_loader = (awaiting_first
                       and pygame.time.get_ticks() - job.start_ticks
                       >= _LOADER_DELAY_MS)
        decoding = bool(job and not job.done)
        playing_gif = self.is_gif and len(self.scaled_gif_frames) > 1
        animating = show_loader or decoding or playing_gif

        # What can change without an event (events force a redraw anyway):
        # the slide advancing on its timer, or its decode finishing.
        frame_key = (id(self.current_image), self.img_x, self.img_y,
                     self.caption_text, awaiting_first, decoding)
        if not (force or animating or frame_key != self._last_frame_key):
            return False
        self._last_frame_key = frame_key

        self.display_surface.fill((0, 0, 0))
        if self.current_image:
            self.display_surface.blit(self.current_image, (self.img_x, self.img_y))
        elif not awaiting_first:
            err_surf = self.font_cjk.render("Could not load image", True, (255, 255, 255))
            self.display_surface.blit(err_surf, err_surf.get_rect(center=(self.width // 2, self.height // 2)))

        if show_loader:
            self._draw_pending_loader()
        self._draw_header()
        # Subtle corner spinner for a GIF that's playing but still decoding.
        if not show_loader and decoding:
            draw_spinner_arc(self.display_surface,
                             (self.width - 24, self.height - 24), 10, 3)
        pygame.display.flip()
        return playing_gif or show_loader

    def draw_text_mixed(self, surface, text, pos, color):
        """Render text, switching fonts for CJK and emoji runs."""
        fonts = (self.font_text, self.font_cjk, self.font_emoji)
        x, y = pos
        for kind, chars in itertools.groupby(text, key=_char_kind):
            try:
                surf = fonts[kind].render(''.join(chars), True, color)
            except (pygame.error, ValueError):
                continue    # a glyph run the font can't render
            surface.blit(surf, (x, y))
            x += surf.get_width()

    def _draw_busy_overlay(self, message):
        w, h = self.display_surface.get_size()
        overlay = pygame.Surface((w, h), pygame.SRCALPHA)
        overlay.fill((0, 0, 0, 140))
        self.display_surface.blit(overlay, (0, 0))
        txt = self.font_text.render(message, True, (255, 255, 255))
        self.display_surface.blit(txt, txt.get_rect(center=(w // 2, h // 2)))
        self._draw_header()
        pygame.display.flip()

    def _draw_pending_loader(self):
        """Prominent loader while the next slide's first frame is still decoding.

        Drawn over whatever is still on screen, before the header, so the
        controls stay crisp and clickable.
        """
        w, h = self.display_surface.get_size()
        if self._dim_overlay is None or self._dim_overlay.get_size() != (w, h):
            self._dim_overlay = pygame.Surface((w, h), pygame.SRCALPHA)
            self._dim_overlay.fill((0, 0, 0, 120))
        self.display_surface.blit(self._dim_overlay, (0, 0))

        cx, cy = w // 2, h // 2
        r = 22
        pygame.draw.circle(self.display_surface, (70, 70, 80), (cx, cy), r, 3)
        draw_spinner_arc(self.display_surface, (cx, cy), r, 4)
        txt = self.font_text.render("Loading...", True, (220, 220, 220))
        self.display_surface.blit(txt, txt.get_rect(center=(cx, cy + r + 20)))

    def _draw_header(self):
        surface = self.display_surface
        mouse_pos = pygame.mouse.get_pos()
        hover = {name for name, (rect, _) in self.buttons.items()
                 if rect.collidepoint(mouse_pos)}

        width = surface.get_width()
        if self._header_bg is None or self._header_bg.get_width() != width:
            self._header_bg = pygame.Surface((width, self.header_h), pygame.SRCALPHA)
            self._header_bg.fill((0, 0, 0, 180))
        surface.blit(self._header_bg, (0, 0))

        if self.caption_text:
            display_text = self.caption_text + (" [PAUSED]" if self.paused else "")
            cache_key = (display_text, self._caption_width)
            if cache_key != self._caption_cache_key:
                self._caption_cache_surf = pygame.Surface(
                    (self._caption_width, self.header_h - 10), pygame.SRCALPHA)
                self.draw_text_mixed(self._caption_cache_surf, display_text,
                                     (0, 0), (0, 255, 0))
                self._caption_cache_key = cache_key
            surface.blit(self._caption_cache_surf, (15, 15))

        idle = (180, 180, 180)
        draw_close_x(surface, self.close_rect, (255, 80, 80) if 'close' in hover else idle)

        folder_color = (100, 200, 255) if 'folder' in hover else idle
        pygame.draw.rect(surface, folder_color, (self.folder_rect.left + 2, self.folder_rect.top + 3, 9, 4))
        pygame.draw.rect(surface, folder_color, (self.folder_rect.left + 2, self.folder_rect.top + 7, 20, 13))

        media_color = (100, 255, 100) if 'media' in hover else idle
        m = self.media_rect
        pygame.draw.rect(surface, media_color, (m.left + 2, m.top + 4, 20, 16), 2)
        pygame.draw.circle(surface, media_color, (m.left + 8, m.top + 9), 2)
        pygame.draw.line(surface, media_color, (m.left + 4, m.bottom - 6), (m.left + 10, m.bottom - 12), 2)
        pygame.draw.line(surface, media_color, (m.left + 10, m.bottom - 12), (m.right - 4, m.bottom - 6), 2)

        back_color = (255, 200, 100) if 'back' in hover else idle
        b = self.back_rect
        pygame.draw.polygon(surface, back_color, [
            (b.centerx, b.top + 3), (b.left + 3, b.top + 11), (b.right - 3, b.top + 11)], 2)
        body = pygame.Rect(b.left + 5, b.top + 11, b.width - 10, b.height - 14)
        pygame.draw.rect(surface, back_color, body, 2)
        pygame.draw.rect(surface, back_color, pygame.Rect(b.centerx - 2, body.bottom - 6, 4, 6), 2)

        if self.pressed_control == 'trash' and 'trash' in hover:
            pygame.draw.rect(surface, (90, 25, 25), self.trash_rect.inflate(6, 6), border_radius=4)
            trash_color = (255, 60, 60)
        elif 'trash' in hover:
            trash_color = (255, 90, 90)
        else:
            trash_color = (200, 120, 120)
        tl, tt = self.trash_rect.left, self.trash_rect.top
        pygame.draw.rect(surface, trash_color, (tl + 9, tt + 3, 6, 2))
        pygame.draw.rect(surface, trash_color, (tl + 4, tt + 6, 16, 2))
        pygame.draw.rect(surface, trash_color, (tl + 6, tt + 9, 12, 12), 2)
        pygame.draw.line(surface, trash_color, (tl + 10, tt + 12), (tl + 10, tt + 18), 2)
        pygame.draw.line(surface, trash_color, (tl + 14, tt + 12), (tl + 14, tt + 18), 2)

        on_duration = self.dur_control_hit_rect.collidepoint(mouse_pos)
        minus, plus = self.minus_rect, self.plus_rect
        minus_color = (255, 255, 255) if 'minus' in hover else (150, 150, 150)
        pygame.draw.line(surface, minus_color, (minus.left + 5, minus.centery), (minus.right - 5, minus.centery), 2)
        plus_color = (255, 255, 255) if 'plus' in hover else (150, 150, 150)
        pygame.draw.line(surface, plus_color, (plus.left + 5, plus.centery), (plus.right - 5, plus.centery), 2)
        pygame.draw.line(surface, plus_color, (plus.centerx, plus.top + 5), (plus.centerx, plus.bottom - 5), 2)

        text_surf = self.font_text.render(f"{self.slide_duration / 1000:.1f}s", True,
                                          (255, 255, 255) if on_duration else idle)
        surface.blit(text_surf, text_surf.get_rect(center=self.dur_text_rect.center))

        tooltip = next((tip for name, (_, tip) in self.buttons.items() if name in hover), None)
        if tooltip is None and on_duration:
            tooltip = 'Scroll to adjust duration'
        if tooltip:
            draw_tooltip(surface, self.tooltip_font, mouse_pos, tooltip)


class FilePicker:
    """Compact pygame picker for selecting a slideshow list from recents."""

    BG = (18, 18, 22)
    PANEL = (28, 28, 34)
    ROW_HOVER = (40, 44, 56)
    TEXT = (220, 220, 220)
    TEXT_DIM = (130, 130, 130)
    TEXT_MISSING = (110, 90, 90)
    ACCENT = (100, 200, 255)
    CLOSE_HOVER = (255, 80, 80)
    BORDER = (50, 50, 60)

    def __init__(self):
        self.width = 420
        self.height = 420
        os.environ['SDL_VIDEO_CENTERED'] = '1'
        self.surface = pygame.display.set_mode((self.width, self.height), pygame.NOFRAME)
        pygame.display.set_caption("Instant Slideshow - Select List")
        self.clock = pygame.time.Clock()

        self.font = ui_font(14)
        self.font_bold = ui_font(15, bold=True)
        self.font_small = ui_font(11)

        self.recents = []
        self._existence = []
        self._set_recents(core.load_recents())

        self.duration = core.DEFAULT_DURATION
        self.sort_order = core.DEFAULT_SORT

        self.header_h = 34
        self.row_h = 40
        self.rows_max = 7
        self.rows_y = self.header_h + 4
        self.rows_area = pygame.Rect(0, self.rows_y, self.width, self.row_h * self.rows_max)
        self.controls_y = self.rows_area.bottom + 8
        self.path_bar_y = self.controls_y + 36
        self.scroll_offset = 0

        # Constant rects (the picker size never changes).
        self.close_rect = pygame.Rect(self.width - 28, 6, 22, 22)
        self.continue_rect = pygame.Rect(self.close_rect.left - 8 - 96, 6, 96, 22)
        y = self.controls_y
        self.browse_rect = pygame.Rect(10, y, 92, 28)
        self.minus_rect = pygame.Rect(self.browse_rect.right + 18, y, 22, 28)
        self.duration_rect = pygame.Rect(self.minus_rect.right, y, 58, 28)
        self.plus_rect = pygame.Rect(self.duration_rect.right, y, 22, 28)
        self.sort_rect = pygame.Rect(self.plus_rect.right + 18, y, self.width - (self.plus_rect.right + 18) - 10, 28)
        # Header and control buttons in hit-test order: name -> (rect, tooltip).
        self.buttons = {
            'close': (self.close_rect, 'Close'),
            'continue': (self.continue_rect, 'Resume latest'),
            'browse': (self.browse_rect, 'Browse for list'),
            'minus': (self.minus_rect, 'Decrease duration'),
            'plus': (self.plus_rect, 'Increase duration'),
            'sort': (self.sort_rect, None),     # tooltip names the current order
        }

        self.hover_row = -1
        self.hover_remove_row = -1
        self.hover_restart_row = -1
        self.tooltip_text = None
        self.pressed = None

        self.drag = WindowDrag()

        self.result = None
        self.running = True

    def _set_recents(self, recents):
        """Show `recents`, checking only list files not already checked.

        os.path.exists on a disconnected network drive can block for seconds,
        and missing lists are exactly what gets removed - so a removal must
        not re-check every row.
        """
        known = {core.normalize_path(r['path']): exists
                 for r, exists in zip(self.recents, self._existence)}

        def exists(entry):
            key = core.normalize_path(entry['path'])
            return known[key] if key in known else os.path.exists(entry['path'])

        self.recents = recents
        self._existence = [exists(r) for r in recents]

    def _row_rect(self, visible_idx):
        return pygame.Rect(8, self.rows_y + visible_idx * self.row_h, self.width - 16, self.row_h - 2)

    def _remove_rect(self, visible_idx):
        r = self._row_rect(visible_idx)
        return pygame.Rect(r.right - 22, r.top + (r.height - 16) // 2, 16, 16)

    def _restart_rect(self, visible_idx):
        r = self._row_rect(visible_idx)
        rm = self._remove_rect(visible_idx)
        return pygame.Rect(rm.left - 22, r.top + (r.height - 16) // 2, 16, 16)

    @staticmethod
    def _draw_restart_icon(surface, rect, color):
        cx, cy = rect.center
        r = min(rect.width, rect.height) // 2 - 2
        rect_arc = pygame.Rect(cx - r, cy - r, r * 2, r * 2)
        pygame.draw.arc(surface, color, rect_arc, math.radians(60), math.radians(300), 2)
        tip_x = cx + r
        tip_y = cy
        pygame.draw.polygon(surface, color, [
            (tip_x, tip_y),
            (tip_x - 5, tip_y - 3),
            (tip_x - 5, tip_y + 3),
        ])

    def _continue_entry(self):
        """First recent whose list file still exists, or None."""
        for entry, exists in zip(self.recents, self._existence):
            if exists:
                return entry
        return None

    def _scrollbar_rect(self):
        if len(self.recents) <= self.rows_max:
            return None
        track = pygame.Rect(self.width - 6, self.rows_y, 4, self.rows_area.height)
        total = len(self.recents)
        thumb_h = max(24, int(track.height * self.rows_max / total))
        max_scroll = total - self.rows_max
        frac = self.scroll_offset / max_scroll if max_scroll else 0
        thumb_y = track.top + int((track.height - thumb_h) * frac)
        return pygame.Rect(track.left, thumb_y, track.width, thumb_h)

    def _scroll(self, delta):
        max_scroll = max(0, len(self.recents) - self.rows_max)
        self.scroll_offset = max(0, min(max_scroll, self.scroll_offset + delta))

    def _visible_recents(self):
        end = min(len(self.recents), self.scroll_offset + self.rows_max)
        for i in range(self.scroll_offset, end):
            yield i - self.scroll_offset, i, self.recents[i]

    def _pick_row_at(self, pos):
        if not self.rows_area.collidepoint(pos):
            return -1, -1
        for vi, ri, _ in self._visible_recents():
            if self._row_rect(vi).collidepoint(pos):
                return vi, ri
        return -1, -1

    def _launch(self, entry, resume):
        self.result = (entry['path'], entry['duration'], entry['sort'], resume)
        self.running = False

    @staticmethod
    def _open_file_dialog():
        if os.name == 'nt':
            try:
                return FilePicker._win32_file_dialog()
            except (OSError, subprocess.SubprocessError, ValueError) as e:
                print(f"{Fore.RED}Windows file dialog failed: {e}")
        try:
            import tkinter as tk
            from tkinter import filedialog
            root = tk.Tk()
            root.withdraw()
            root.attributes('-topmost', True)
            root.lift()
            root.focus_force()
            path = filedialog.askopenfilename(
                title="Select list file",
                filetypes=[("Text files", "*.txt"), ("All files", "*.*")],
            )
            root.destroy()
            return path or None
        except Exception as e:
            print(f"{Fore.RED}Browse dialog failed: {e}")
            return None

    @staticmethod
    def _win32_file_dialog():
        # The path comes back base64-encoded: PowerShell writes stdout in the
        # console's OEM code page, which mangles any name outside it - and
        # CJK file names are exactly what this app is meant to handle.
        ps_script = (
            'Add-Type -AssemblyName System.Windows.Forms;'
            '$f=New-Object System.Windows.Forms.OpenFileDialog;'
            '$f.Filter="Text files (*.txt)|*.txt|All files (*.*)|*.*";'
            '$f.Title="Select list file";'
            'if($f.ShowDialog() -eq "OK"){'
            '[Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($f.FileName))}'
        )
        proc = subprocess.run(
            ['powershell', '-NoProfile', '-Command', ps_script],
            capture_output=True, text=True, check=True,
        )
        encoded = proc.stdout.strip()
        return base64.b64decode(encoded).decode('utf-8') if encoded else None

    def _remove_recent(self, idx):
        """Drop recents[idx], re-reading the file rather than saving our copy.

        The picker's list is a snapshot from when it opened; writing it back
        would also undo whatever the web view saved in the meantime.
        """
        if not 0 <= idx < len(self.recents):
            return
        entry = self.recents[idx]
        self._set_recents(core.remove_session(entry['path'], entry['sort']))
        self._scroll(0)

    def _open_recent(self, idx, resume):
        if not 0 <= idx < len(self.recents):
            return
        if not self._existence[idx]:
            self._remove_recent(idx)   # a missing list: clicking it tidies it away
            return
        self._launch(self.recents[idx], resume)

    def _update_hover(self, mouse_pos):
        self.hover_row = -1
        self.hover_remove_row = -1
        self.hover_restart_row = -1
        self.tooltip_text = None
        vi, ri = self._pick_row_at(mouse_pos)
        if ri >= 0:
            self.hover_row = ri
            if self._restart_rect(vi).collidepoint(mouse_pos):
                self.hover_restart_row = ri
                self.tooltip_text = 'Start fresh'
            elif self._remove_rect(vi).collidepoint(mouse_pos):
                self.hover_remove_row = ri
                self.tooltip_text = 'Remove from recents'
            return
        name = button_at(self.buttons, mouse_pos)
        if name == 'sort':
            self.tooltip_text = f'Cycle sort order ({self.sort_order})'
        elif name:
            self.tooltip_text = self.buttons[name][1]

    def _press(self, pos):
        name = button_at(self.buttons, pos)
        if name:
            self.pressed = (name,)
            return
        vi, ri = self._pick_row_at(pos)
        if ri >= 0:
            if self._restart_rect(vi).collidepoint(pos):
                self.pressed = ('restart', ri)
            elif self._remove_rect(vi).collidepoint(pos):
                self.pressed = ('remove', ri)
            else:
                self.pressed = ('row', ri)
        elif pos[1] < self.header_h:
            self.drag.press(pos)

    def _release(self, pos):
        """Act on the pressed control if the release is still over it."""
        kind = self.pressed[0]
        if kind in self.buttons:
            if not self.buttons[kind][0].collidepoint(pos):
                return
            if kind == 'close':
                self.running = False
            elif kind == 'continue':
                entry = self._continue_entry()
                if entry:
                    self._launch(entry, True)
            elif kind == 'browse':
                path = self._open_file_dialog()
                if path:
                    self.result = (path, self.duration, self.sort_order, False)
                    self.running = False
            elif kind in ('minus', 'plus'):
                self.duration = core.step_duration(self.duration, 1 if kind == 'plus' else -1)
            elif kind == 'sort':
                order = core.SORT_ORDERS
                self.sort_order = order[(order.index(self.sort_order) + 1) % len(order)]
            return

        idx = self.pressed[1]
        vi = idx - self.scroll_offset
        if not 0 <= vi < self.rows_max:
            return
        rect = {'restart': self._restart_rect, 'remove': self._remove_rect,
                'row': self._row_rect}[kind](vi)
        if not rect.collidepoint(pos):
            return
        if kind == 'remove':
            self._remove_recent(idx)
        else:
            self._open_recent(idx, resume=(kind == 'row'))

    def _handle_events(self):
        for event in pygame.event.get():
            if event.type == pygame.QUIT:
                self.running = False
            elif event.type == pygame.MOUSEBUTTONDOWN:
                if event.button == 1:
                    self.pressed = None
                    self.drag.reset()
                    self._press(event.pos)
                elif event.button == 4:
                    self._scroll(-1)
                elif event.button == 5:
                    self._scroll(1)
            elif event.type == pygame.MOUSEBUTTONUP and event.button == 1:
                if self.pressed and not self.drag.dragging:
                    self._release(event.pos)
                self.pressed = None
                self.drag.reset()
            elif event.type == pygame.MOUSEMOTION:
                self.drag.motion(event.pos)
        # After the events, which may have removed rows: hover indexes the
        # current list when _draw runs.
        self._update_hover(pygame.mouse.get_pos())

    @staticmethod
    def _truncate(text, max_w, font):
        if font.size(text)[0] <= max_w:
            return text
        ellipsis = '...'
        lo, hi = 0, len(text)
        while lo < hi:
            mid = (lo + hi) // 2
            if font.size(text[:mid] + ellipsis)[0] <= max_w:
                lo = mid + 1
            else:
                hi = mid
        return text[: max(0, lo - 1)] + ellipsis

    def _draw_button(self, rect, label, hover):
        pygame.draw.rect(self.surface, self.ROW_HOVER if hover else self.PANEL, rect, border_radius=4)
        pygame.draw.rect(self.surface, self.BORDER, rect, 1, border_radius=4)
        txt = self.font.render(label, True, self.ACCENT if hover else self.TEXT)
        self.surface.blit(txt, txt.get_rect(center=rect.center))

    def _draw(self):
        mouse_pos = pygame.mouse.get_pos()
        self.surface.fill(self.BG)

        # Header
        pygame.draw.rect(self.surface, self.PANEL, (0, 0, self.width, self.header_h))
        pygame.draw.line(self.surface, self.BORDER, (0, self.header_h), (self.width, self.header_h))
        title = self.font_bold.render("Select Slideshow", True, self.TEXT)
        self.surface.blit(title, (12, (self.header_h - title.get_height()) // 2))

        # Close button
        close_hover = self.close_rect.collidepoint(mouse_pos)
        draw_close_x(self.surface, self.close_rect, self.CLOSE_HOVER if close_hover else self.TEXT_DIM)

        # Continue button (resume most recent existing list)
        cont = self.continue_rect
        cont_entry = self._continue_entry()
        cont_hover = cont_entry is not None and cont.collidepoint(mouse_pos)
        pygame.draw.rect(self.surface, self.ROW_HOVER if cont_hover else self.PANEL, cont, border_radius=4)
        pygame.draw.rect(self.surface, self.BORDER, cont, 1, border_radius=4)
        if cont_entry is None:
            cont_color = self.TEXT_MISSING
        elif cont_hover:
            cont_color = self.ACCENT
        else:
            cont_color = self.TEXT
        tri_cx = cont.left + 14
        pygame.draw.polygon(self.surface, cont_color, [
            (tri_cx - 3, cont.centery - 5),
            (tri_cx - 3, cont.centery + 5),
            (tri_cx + 5, cont.centery),
        ])
        ctxt = self.font.render("Continue", True, cont_color)
        self.surface.blit(ctxt, ctxt.get_rect(midleft=(tri_cx + 10, cont.centery)))

        # Rows
        if not self.recents:
            msg = self.font.render("No recent lists. Click Browse to select one.", True, self.TEXT_DIM)
            self.surface.blit(msg, (self.rows_area.centerx - msg.get_width() // 2,
                                    self.rows_area.centery - msg.get_height() // 2))
        else:
            for vi, ri, entry in self._visible_recents():
                row = self._row_rect(vi)
                is_hover = (ri == self.hover_row)
                if is_hover:
                    pygame.draw.rect(self.surface, self.ROW_HOVER, row, border_radius=4)

                filename = os.path.basename(entry['path']) or entry['path']
                color = self.TEXT if self._existence[ri] else self.TEXT_MISSING
                text_max_w = row.width - 62
                filename_r = self.font.render(self._truncate(filename, text_max_w, self.font), True, color)
                self.surface.blit(filename_r, (row.left + 10, row.top + 6))

                meta = core.row_meta(entry)
                if meta:
                    meta_r = self.font_small.render(self._truncate(meta, text_max_w, self.font_small), True, self.TEXT_DIM)
                    self.surface.blit(meta_r, (row.left + 10, row.top + 22))

                if is_hover:
                    rcol = self.ACCENT if ri == self.hover_restart_row else self.TEXT_DIM
                    self._draw_restart_icon(self.surface, self._restart_rect(vi), rcol)
                    rc = self.CLOSE_HOVER if ri == self.hover_remove_row else self.TEXT_DIM
                    draw_close_x(self.surface, self._remove_rect(vi), rc, pad=4)

            sb = self._scrollbar_rect()
            if sb:
                pygame.draw.rect(self.surface, self.BORDER, sb, border_radius=2)

        # Controls panel
        self._draw_button(self.browse_rect, "Browse...", self.browse_rect.collidepoint(mouse_pos))

        # Duration: - [30s] +
        minus, plus = self.minus_rect, self.plus_rect
        mcol = self.TEXT if minus.collidepoint(mouse_pos) else self.TEXT_DIM
        pcol = self.TEXT if plus.collidepoint(mouse_pos) else self.TEXT_DIM
        pygame.draw.line(self.surface, mcol, (minus.left + 6, minus.centery), (minus.right - 6, minus.centery), 2)
        pygame.draw.line(self.surface, pcol, (plus.left + 6, plus.centery), (plus.right - 6, plus.centery), 2)
        pygame.draw.line(self.surface, pcol, (plus.centerx, plus.top + 6), (plus.centerx, plus.bottom - 6), 2)
        dur_txt = self.font.render(f"{self.duration}s", True, self.TEXT)
        self.surface.blit(dur_txt, dur_txt.get_rect(center=self.duration_rect.center))

        self._draw_button(self.sort_rect, f"Sort: {self.sort_order}", self.sort_rect.collidepoint(mouse_pos))

        # Hover path bar
        pygame.draw.line(self.surface, self.BORDER, (0, self.path_bar_y), (self.width, self.path_bar_y))
        lines = []
        if self.hover_row >= 0:
            entry = self.recents[self.hover_row]
            path = entry['path']
            if not self._existence[self.hover_row]:
                path += "  (missing — click to remove)"
            lines.append(path)
            if entry['last_used']:
                lines.append(f"last used: {entry['last_used']} | saved: {entry['duration']}s {entry['sort']}")
        elif cont_hover:
            name = os.path.basename(cont_entry['path']) or cont_entry['path']
            lines.append(f"Resume where you left off: {name}")
        else:
            lines.append("Click a recent list to resume, or click the restart icon "
                         "to start fresh. Browse uses the settings below.")
        for i, line in enumerate(lines):
            txt = self.font_small.render(self._truncate(line, self.width - 20, self.font_small),
                                         True, self.TEXT_DIM)
            self.surface.blit(txt, (10, self.path_bar_y + 6 + 16 * i))

        if self.tooltip_text:
            draw_tooltip(self.surface, self.font_small, mouse_pos, self.tooltip_text)

    def run(self):
        while self.running:
            self._handle_events()
            self._draw()
            pygame.display.flip()
            self.clock.tick(30)
        return self.result


def find_resumable_entry():
    """The most recent session whose list file still exists, or None."""
    return next((r for r in core.load_recents() if os.path.exists(r['path'])), None)


def parse_args(argv=None):
    parser = argparse.ArgumentParser(description="Instant Slideshow from a text file of paths.")
    parser.add_argument("file", nargs="?", help="Path to the text file containing image paths")
    parser.add_argument("-d", "--duration", type=float, help="Slide duration in seconds")
    parser.add_argument('-s', '--sort', choices=core.SORT_ORDERS,
                        help='Sort order: random (default), name, or file (keep list order)')
    parser.add_argument("--last", action="store_true",
                        help="Resume where you left off: the given list, or the most recent one")
    return parser.parse_args(argv)


def main(argv=None):
    init(autoreset=True)
    args = parse_args(argv)
    pygame.init()
    core.migrate_legacy_state()

    file_path, duration, sort_order = args.file, args.duration, args.sort
    resume = args.last
    if resume and not file_path:
        entry = find_resumable_entry()
        if entry:
            file_path = entry['path']
            print(f"{Fore.CYAN}Continuing last slideshow: {Style.BRIGHT}{file_path}")
        else:
            print(f"{Fore.YELLOW}No recent lists to continue. Falling back to picker.")
            resume = False

    from_picker = False
    try:
        while True:
            if not file_path:
                picker_result = FilePicker().run()
                if not picker_result:
                    print(f"{Fore.YELLOW}No list selected. Exiting.")
                    return 0
                file_path, duration, sort_order, resume = picker_result
                from_picker = True

            start = {}
            if resume:
                entry = core.find_entry(core.load_recents(), file_path, sort_order)
                if entry:
                    # Explicit -d/-s win; otherwise the session's own settings.
                    duration = entry['duration'] if duration is None else duration
                    sort_order = entry['sort']
                    start = {'start_image': entry['last_image'],
                             'start_index': entry['last_index'],
                             'seed': entry['seed']}

            try:
                slideshow = InstantSlideshow(file_path, duration=duration,
                                             sort_order=sort_order, **start)
            except SlideshowError as e:
                print(f"{Fore.RED}{e}")
                if not from_picker:
                    return 1
                file_path = None      # back to the picker to choose another
                continue

            if slideshow.play() != 'picker':
                return 0
            file_path = duration = sort_order = None
            resume = False
    finally:
        pygame.quit()


if __name__ == "__main__":
    sys.exit(main())
