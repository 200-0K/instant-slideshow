import os
import threading
import time

import pygame
import pytest

import slideshow as S
import slideshow_core as core
import web_server as W


@pytest.fixture(autouse=True)
def pygame_display():
    pygame.init()
    pygame.display.set_mode((800, 600))
    yield
    pygame.quit()


class FakeClock:
    """Stands in for pygame.time.get_ticks so timing tests are exact."""

    def __init__(self):
        self.now = 10_000

    def __call__(self):
        return self.now


@pytest.fixture
def clock(monkeypatch):
    fake = FakeClock()
    monkeypatch.setattr(pygame.time, 'get_ticks', fake)
    return fake


def wait_for(predicate, show=None, timeout=10.0):
    end = time.time() + timeout
    while time.time() < end:
        if show is not None:
            show._drain_jobs()
        if predicate():
            return True
        time.sleep(0.005)
    raise AssertionError('condition not reached')


def start(show):
    """Open the window and load the first slide without entering the loop."""
    show._begin()
    return show


class StepClock:
    """Replaces the frame clock: no waiting, and a hook on every iteration."""

    def __init__(self, on_tick):
        self.count = 0
        self.on_tick = on_tick

    def tick(self, fps=0):
        self.count += 1
        self.on_tick(self.count)
        return 0


def drive(show, iterations, events=()):
    """Run the real main loop for a number of iterations."""
    for event in events:
        pygame.event.post(event)

    def stop_after(count):
        if count >= iterations:
            show.running = False

    show.clock = StepClock(stop_after)
    show.running = True
    show.run()


# --- helpers -------------------------------------------------------------------

def test_fit_within():
    assert S.fit_within((400, 200), (800, 600)) == (800, 400)
    assert S.fit_within((200, 400), (800, 600)) == (300, 600)
    assert S.fit_within((1, 1), (5, 5)) == (5, 5)


def test_char_kind():
    assert [S._char_kind(c) for c in 'a漢😀ㅎ☀'] == [0, 1, 2, 1, 2]


# --- decoding --------------------------------------------------------------------

def make_job(path, window=(800, 600)):
    is_gif, native = S.InstantSlideshow._probe_media(path)
    return S.MediaLoadJob(path, native, window, is_gif, 0)


def finish(job):
    wait_for(lambda: (job.drain(50), job.done)[1])
    return job


def test_static_decode_fits_window(make_image):
    job = finish(make_job(make_image('a.png', (400, 200))))
    assert job.error is None and job.surfaces[0].get_size() == (800, 400)


@pytest.mark.parametrize('orientation, expected', [(1, (800, 400)), (3, (800, 400)), (6, (300, 600)), (8, (300, 600))])
@pytest.mark.parametrize('ext', ['jpg', 'png', 'tif'])
def test_exif_orientation_is_applied(make_image, orientation, expected, ext):
    """TIFF covers loaders that rotate during load(), which varies by Pillow version."""
    job = finish(make_job(make_image(f'o{orientation}.{ext}', (400, 200), orientation=orientation)))
    assert job.display_size == expected
    assert job.surfaces[0].get_size() == expected


def test_broken_file_reports_error(tmp_path):
    bad = tmp_path / 'bad.png'
    bad.write_bytes(b'\x89PNG\r\n\x1a\n' + b'\0' * 40)
    with pytest.raises((OSError, SyntaxError)):     # caught by the caller's probe
        make_job(str(bad))


def test_truncated_file_fails_in_the_worker(make_image):
    path = make_image('t.jpg', (800, 600))
    with open(path, 'rb') as f:
        data = f.read()
    with open(path, 'wb') as f:
        f.write(data[: len(data) // 3])     # header intact, pixels missing
    job = finish(make_job(path))
    assert job.error and not job.surfaces


def test_gif_decode_keeps_frames_and_timing(make_image):
    job = finish(make_job(make_image('a.gif', (64, 48), frames=12, duration=40)))
    assert job.is_gif and len(job.surfaces) == 12
    assert job.total_frames == 12 and job.total_duration == 480


def test_decimate_preserves_total_duration(make_image):
    job = finish(make_job(make_image('b.gif', frames=9, duration=30)))
    total = sum(job.durations)
    job._decimate(2)
    assert len(job.surfaces) == 5 and sum(job.durations) == total and job.shrink_total == 2


def test_decode_concurrency_is_capped(make_image, monkeypatch):
    """Rapid navigation must not run one full decode per keypress at once."""
    path = make_image('big.png', (3000, 2000))
    running = []
    peak = [0]
    real = S.MediaLoadJob._decode_static

    def tracked(self, im):
        running.append(1)
        peak[0] = max(peak[0], len(running))
        try:
            time.sleep(0.05)
            real(self, im)
        finally:
            running.pop()

    monkeypatch.setattr(S.MediaLoadJob, '_decode_static', tracked)
    jobs = [make_job(path) for _ in range(8)]
    for job in jobs[:-1]:
        job.cancel()
    finish(jobs[-1])
    for job in jobs:
        job.thread.join(5)
    assert peak[0] <= 2


# --- sessions ----------------------------------------------------------------------

def test_unplayable_lists_raise(make_list, tmp_path):
    with pytest.raises(S.SlideshowError):
        S.InstantSlideshow(str(tmp_path / 'missing.txt'))
    with pytest.raises(S.SlideshowError):
        S.InstantSlideshow(make_list(['readme.md', 'notes.txt']))


@pytest.mark.parametrize('sort', core.SORT_ORDERS)
def test_desktop_and_web_orders_match(make_list, sort):
    lines = [f'C:/p/{n}.jpg' for n in 'qwertyuiopasdfgh']
    path = make_list(lines, encoding='utf-8-sig')     # Notepad-style BOM
    show = S.InstantSlideshow(path, sort_order=sort, seed=1234)
    playlist = W.Playlist(path, sort, show.seed, (0, 0))
    assert show.image_paths == playlist.paths
    assert all(not p.startswith('\ufeff') for p in show.image_paths)


def test_resume_by_image_then_by_index(make_list):
    lines = [f'C:/p/{i}.jpg' for i in range(10)]
    path = make_list(lines)
    assert S.InstantSlideshow(path, sort_order='file', start_image='C:/p/6.jpg').current_index == 6
    # The saved image left the list: keep the position instead of restarting.
    assert S.InstantSlideshow(path, sort_order='file', start_image='C:/p/gone.jpg',
                              start_index=4).current_index == 4
    assert S.InstantSlideshow(path, sort_order='file').current_index == 0


@pytest.mark.parametrize('duration, expected_ms', [(None, 30000), (0, 100), (-3, 100), (0.5, 500), (10 ** 7, 3600000)])
def test_duration_is_clamped(make_list, duration, expected_ms):
    show = S.InstantSlideshow(make_list(['a.jpg']), duration=duration)
    assert show.slide_duration == expected_ms


def test_step_duration_never_raises_a_short_duration(make_list):
    show = S.InstantSlideshow(make_list(['a.jpg']), duration=0.5)
    show._step_duration(-1)
    assert show.slide_duration == 500
    show._step_duration(1)
    assert show.slide_duration == 1500
    show._step_duration(-1)
    assert show.slide_duration == 1000


def test_pause_after_navigating_restarts_the_slide_clock(make_list, clock):
    show = S.InstantSlideshow(make_list(['a.jpg', 'b.jpg']), duration=1)
    show.last_switch_time = clock.now
    show.toggle_pause()
    clock.now += 60_000          # long pause...
    show.last_switch_time = clock.now   # ...during which a new slide is shown
    clock.now += 300
    show.toggle_pause()
    # The slide was on screen for 300ms of pause; none of it counts.
    assert show.last_switch_time == clock.now


def test_plain_pause_extends_by_the_pause_length(make_list, clock):
    show = S.InstantSlideshow(make_list(['a.jpg', 'b.jpg']), duration=1)
    show.last_switch_time = clock.now
    clock.now += 400
    show.toggle_pause()
    clock.now += 5000
    show.toggle_pause()
    assert clock.now - show.last_switch_time == 400


def test_broken_next_slide_is_probed_once(make_image, make_list, tmp_path, monkeypatch):
    broken = tmp_path / 'broken.jpg'
    broken.write_bytes(b'not an image')
    show = start(S.InstantSlideshow(make_list([make_image('a.jpg'), str(broken)]), sort_order='file'))
    probes = []
    real = S.InstantSlideshow._probe_media
    monkeypatch.setattr(S.InstantSlideshow, '_probe_media',
                        staticmethod(lambda p: (probes.append(p), real(p))[1]))
    wait_for(lambda: show.current_job is None or show.current_job.done, show)
    for _ in range(50):
        show._drain_jobs()
    assert probes.count(str(broken)) == 1
    show._finish()


def test_play_cancels_workers_and_saves_position(make_image, make_list):
    long_gif = make_image('long.gif', (320, 240), frames=120, duration=40)
    path = make_list([long_gif, make_image('b.jpg'), make_image('c.jpg')])
    before = threading.active_count()
    show = S.InstantSlideshow(path, sort_order='file')

    def on_tick(count):
        if count == 3:
            show.next_image()
            pygame.event.post(pygame.event.Event(pygame.QUIT))

    show.clock = StepClock(on_tick)
    assert show.play() == 'exit'
    wait_for(lambda: threading.active_count() <= before, timeout=3)
    entry = core.load_recents()[0]
    assert entry['last_index'] == 1 and entry['total'] == 3
    assert entry['last_image'] == show.image_paths[1]


def test_idle_static_slide_is_drawn_once(make_image, make_list, monkeypatch):
    show = start(S.InstantSlideshow(make_list([make_image('a.jpg'), make_image('b.jpg')]), sort_order='file'))
    wait_for(lambda: show.current_job and show.current_job.done and show.prefetch_job
             and show.prefetch_job.done, show)
    drive(show, 3)
    flips = []
    monkeypatch.setattr(pygame.display, 'flip', lambda: flips.append(1))
    drive(show, 30)
    assert flips == []
    drive(show, 2, events=[pygame.event.Event(pygame.MOUSEMOTION, pos=(5, 5), rel=(1, 1), buttons=(0, 0, 0))])
    assert flips, 'input must still redraw'
    show._finish()


def test_keyboard_and_buttons_through_the_loop(make_image, make_list):
    show = start(S.InstantSlideshow(make_list([make_image(f'{i}.jpg') for i in range(3)]),
                                    sort_order='file'))
    drive(show, 2, events=[pygame.event.Event(pygame.KEYDOWN, key=pygame.K_RIGHT, mod=0, unicode='', scancode=0)])
    assert show.current_index == 1
    drive(show, 2, events=[pygame.event.Event(pygame.KEYDOWN, key=pygame.K_SPACE, mod=0, unicode=' ', scancode=0)])
    assert show.paused
    pos = show.buttons['back'][0].center
    drive(show, 2, events=[pygame.event.Event(pygame.MOUSEBUTTONDOWN, button=1, pos=pos),
                           pygame.event.Event(pygame.MOUSEBUTTONUP, button=1, pos=pos)])
    assert not show.running and show.next_action == 'picker'
    show._finish()


def test_delete_adopts_next_and_survives_failure(make_image, make_list, monkeypatch):
    paths = [make_image(f'{i}.jpg') for i in range(3)]
    show = start(S.InstantSlideshow(make_list(paths), sort_order='file'))
    wait_for(lambda: show.current_job and show.current_job.done, show)

    monkeypatch.setattr(S, 'send2trash', lambda p: (_ for _ in ()).throw(OSError('locked')))
    show.delete_image_at(0)
    assert show.image_paths == paths and show.current_job is not None

    trashed = []
    monkeypatch.setattr(S, 'send2trash', trashed.append)
    show.delete_image_at(0)
    assert [os.path.normpath(p) for p in trashed] == [os.path.normpath(paths[0])]
    assert show.image_paths == paths[1:] and show.current_index == 0
    show._finish()


# --- command line --------------------------------------------------------------------

def test_main_missing_file_exits_1(tmp_path):
    assert S.main([str(tmp_path / 'nope.txt')]) == 1


def test_main_last_with_file_resumes_that_list(make_list, monkeypatch):
    lines = [f'C:/p/{i}.jpg' for i in range(10)]
    path = make_list(lines)
    core.upsert_session(path, 'file', create=True, last_image='C:/p/7.jpg', last_index=7,
                        total=10, duration=2.5)
    seen = {}

    def fake_play(self):
        seen.update(index=self.current_index, duration=self.slide_duration, sort=self.sort_order)
        return 'exit'

    monkeypatch.setattr(S.InstantSlideshow, 'play', fake_play)
    assert S.main([path, '--last']) == 0
    assert seen == {'index': 7, 'duration': 2500, 'sort': 'file'}


def test_main_without_recents_or_selection_exits_cleanly(monkeypatch):
    monkeypatch.setattr(S.FilePicker, 'run', lambda self: None)
    assert S.main(['--last']) == 0


def test_picker_reuses_existence_checks_when_removing(make_list, monkeypatch):
    lists = [make_list([f'{i}.jpg']) for i in range(3)]
    for path in lists:
        core.upsert_session(path, 'file', create=True)
    picker = S.FilePicker()
    checked = []
    real_exists = os.path.exists
    monkeypatch.setattr(S.os.path, 'exists', lambda p: (checked.append(p), real_exists(p))[1])
    picker._remove_recent(0)
    assert not set(checked) & set(lists)       # no list file re-checked
    assert len(picker.recents) == 2 and all(picker._existence)


def test_window_drag_needs_a_real_move():
    drag = S.WindowDrag()
    drag.press((10, 10))
    drag.motion((12, 13))
    assert not drag.dragging
    drag.motion((10, 17))
    assert drag.dragging
    drag.reset()
    assert not drag.pending and not drag.dragging


def test_deleting_the_last_slide_ignores_the_rest_of_the_event_batch(make_image, make_list, monkeypatch):
    """Regression: a key press queued behind the delete divided by len([])."""
    show = start(S.InstantSlideshow(make_list([make_image('only.jpg')])))
    wait_for(lambda: show.current_job and show.current_job.done, show)
    monkeypatch.setattr(S, 'send2trash', lambda p: None)
    pos = show.buttons['trash'][0].center
    drive(show, 5, events=[
        pygame.event.Event(pygame.MOUSEBUTTONDOWN, button=1, pos=pos),
        pygame.event.Event(pygame.MOUSEBUTTONUP, button=1, pos=pos),
        pygame.event.Event(pygame.KEYDOWN, key=pygame.K_RIGHT, mod=0, unicode='', scancode=0),
    ])
    assert show.image_paths == [] and not show.running
    show._finish()


def test_redraws_once_more_when_decoding_finishes(make_image, make_list, monkeypatch):
    """Regression: the corner spinner stayed on screen after the decode ended."""
    show = start(S.InstantSlideshow(make_list([make_image('a.jpg')])))
    wait_for(lambda: show.current_job and show.current_job.surfaces, show)
    job = show.current_job
    job.done, done = False, job.done
    flips = []
    monkeypatch.setattr(pygame.display, 'flip', lambda: flips.append(1))
    show._render(force=False)          # still decoding: drawn with the spinner
    job.done = True
    show._render(force=False)          # finished: must redraw without it
    show._render(force=False)          # and then go idle
    assert len(flips) == 2
    job.done = done
    show._finish()


def test_picker_survives_removing_the_hovered_last_row(make_list, monkeypatch):
    lists = [make_list([f'{i}.jpg']) for i in range(2)]
    for path in lists:
        core.upsert_session(path, 'file', create=True)
    picker = S.FilePicker()
    last = picker._remove_rect(1).center
    monkeypatch.setattr(pygame.mouse, 'get_pos', lambda: last)
    pygame.event.post(pygame.event.Event(pygame.MOUSEBUTTONDOWN, button=1, pos=last))
    pygame.event.post(pygame.event.Event(pygame.MOUSEBUTTONUP, button=1, pos=last))
    picker._update_hover(last)
    picker._handle_events()
    picker._draw()
    assert len(picker.recents) == 1
