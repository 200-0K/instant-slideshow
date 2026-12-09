"""Instrument the original Pygame app without modifying it.

Usage (under Xvfb):  T0=<epoch ns at launch> python bench_original.py MODE LIST
MODE: startup | nav | rapid | idle | gif | soak
Prints one JSON line of results.  Timings are wall-clock from the shell's
launch stamp (T0), so interpreter + import cost is included, like a user sees.
"""
import json
import os
import resource
import sys
import time

T0 = int(os.environ['T0']) / 1e9
sys.path.insert(0, os.environ['APP_DIR'])
os.environ.setdefault('SDL_VIDEODRIVER', 'x11')

import pygame  # noqa: E402

import slideshow  # noqa: E402

mode, list_path = sys.argv[1], sys.argv[2]
out = {'mode': mode, 'list': os.path.basename(list_path)}
flip_times = []
state = {'first': None, 'last_img': None, 'shown': [], 'start_cpu': None}
_orig_flip = pygame.display.flip


def rss_mb():
    with open('/proc/self/status') as f:
        for line in f:
            if line.startswith('VmRSS'):
                return int(line.split()[1]) / 1024
    return 0


def cpu_s():
    r = resource.getrusage(resource.RUSAGE_SELF)
    return r.ru_utime + r.ru_stime


def patched_flip():
    _orig_flip()
    now = time.time()
    flip_times.append(now)
    show = SHOW[0]
    if show is None:
        return
    img = show.current_image
    if img is not None and id(img) != state['last_img'] and not show.is_gif:
        state['last_img'] = id(img)
        state['shown'].append((now, show.current_index))
        if state['first'] is None:
            state['first'] = now


pygame.display.flip = patched_flip
SHOW = [None]

orig_init = slideshow.InstantSlideshow.__init__


def init(self, *a, **k):
    t = time.time()
    orig_init(self, *a, **k)
    out['list_load_ms'] = round((time.time() - t) * 1000, 1)
    SHOW[0] = self


slideshow.InstantSlideshow.__init__ = init

orig_run = slideshow.InstantSlideshow.run


def run(self):
    # Drive the main loop ourselves so we can inject input at precise times.
    nav_marks = []
    end_at = None
    while self.running:
        now_t = time.time()
        if mode == 'startup' and state['first']:
            self.running = False
            break
        if mode == 'nav':
            # Wait for the previous slide to appear, then 300ms, then press Right.
            if state['first'] and len(nav_marks) < 7:
                last_shown = state['shown'][-1][0]
                if len(state['shown']) == len(nav_marks) + 1 and now_t - last_shown > 0.3:
                    pygame.event.post(pygame.event.Event(pygame.KEYDOWN, key=pygame.K_RIGHT))
                    nav_marks.append(now_t)
            if len(state['shown']) >= 8 and end_at is None:
                end_at = now_t
                self.running = False
                break
            if now_t - T0 > 60:
                self.running = False
        if mode == 'rapid' and state['first']:
            if len(nav_marks) < 20 and (not nav_marks or now_t - nav_marks[-1] >= 0.05):
                pygame.event.post(pygame.event.Event(pygame.KEYDOWN, key=pygame.K_RIGHT))
                nav_marks.append(now_t)
            if len(nav_marks) == 20 and state['shown'][-1][1] == 20:
                out['settle_after_last_key_ms'] = round((state['shown'][-1][0] - nav_marks[-1]) * 1000, 1)
                out['images_shown_during_burst'] = len(state['shown']) - 1
                out['max_loop_stall_ms'] = round(max(b - a for a, b in zip(flip_times, flip_times[1:])) * 1000, 1)
                self.running = False
                break
            if now_t - T0 > 60:
                self.running = False
        if mode == 'soak' and state['first']:
            if not state.get('rss') or now_t - state['rss'][-1][0] >= 1.0:
                state.setdefault('rss', []).append((now_t, rss_mb()))
            if now_t - state['first'] >= 60:
                rs = [r for _, r in state['rss']]
                out['slides_shown'] = len(state['shown'])
                out['rss_mb_start'], out['rss_mb_max'], out['rss_mb_end'] = round(rs[0]), round(max(rs)), round(rs[-1])
                self.running = False
                break
            if not nav_marks or now_t - nav_marks[-1] >= 0.25:
                pygame.event.post(pygame.event.Event(pygame.KEYDOWN, key=pygame.K_RIGHT))
                nav_marks.append(now_t)
        if mode in ('idle', 'gif'):
            if state['first'] and state['start_cpu'] is None and now_t - state['first'] > 1.0:
                state['start_cpu'] = (now_t, cpu_s(), len(flip_times))
            if state['start_cpu'] and now_t - state['start_cpu'][0] > 10:
                t1, c1, f1 = state['start_cpu']
                out['cpu_pct'] = round((cpu_s() - c1) / (now_t - t1) * 100, 1)
                ft = flip_times[f1:]
                gaps = [b - a for a, b in zip(ft, ft[1:])]
                out['flips_per_s'] = round(len(ft) / (now_t - t1), 1)
                if gaps:
                    gaps.sort()
                    out['frame_gap_ms_p50'] = round(gaps[len(gaps) // 2] * 1000, 1)
                    out['frame_gap_ms_p99'] = round(gaps[int(len(gaps) * 0.99)] * 1000, 1)
                    out['frame_gap_ms_max'] = round(gaps[-1] * 1000, 1)
                self.running = False
                break
        self._drain_jobs()
        self._maybe_auto_advance(pygame.time.get_ticks())
        self._advance_gif(pygame.time.get_ticks())
        had = False
        for event in pygame.event.get():
            had = True
            self._handle_event(event)
        busy = self._render(force=had)
        self.clock.tick(60 if busy else 30)
        if mode == 'gif' and state['first'] is None and self.scaled_gif_frames:
            state['first'] = time.time()
    if mode == 'nav':
        lat = [round((s[0] - m) * 1000, 1) for m, s in zip(nav_marks, state['shown'][1:])]
        out['nav_latency_ms'] = lat
    out['rss_mb'] = round(rss_mb(), 1)


slideshow.InstantSlideshow.run = run
# Never touch the real recents file.
import slideshow_core as core  # noqa: E402

core.RECENTS_FILE = os.path.join(os.environ.get('TMPDIR', '/tmp'), 'bench_recents.json')

sys.argv = ['slideshow.py', list_path, '-d', '3600', '-s', 'file']
try:
    slideshow.main(sys.argv[1:])
except SystemExit:
    pass
if state['first']:
    out['first_image_ms'] = round((state['first'] - T0) * 1000, 1)
out['peak_rss_mb'] = round(resource.getrusage(resource.RUSAGE_SELF).ru_maxrss / 1024, 1)
print('RESULT ' + json.dumps(out))
