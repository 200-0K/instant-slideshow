import codecs
import json
import os
import threading
import time
from datetime import datetime

import pytest

import slideshow_core as core


def entry(path, **kw):
    base = {'path': path, 'last_used': '', 'duration': 30, 'sort': 'random', 'seed': None,
            'last_image': None, 'last_index': None, 'total': None}
    base.update(kw)
    return base


# --- values -----------------------------------------------------------------

@pytest.mark.parametrize('value, expected', [
    (30, 30.0), ('2.5', 2.5), (0, core.MIN_DURATION), (-5, core.MIN_DURATION),
    (float('nan'), 30.0), (float('inf'), core.MAX_DURATION), (None, 30.0), ('abc', 30.0),
    (10 ** 9, core.MAX_DURATION),
])
def test_clamp_duration(value, expected):
    assert core.clamp_duration(value) == expected


def test_duration_for_storage_keeps_fractions_and_tidies_integers():
    assert core.duration_for_storage(30.0) == 30 and isinstance(core.duration_for_storage(30.0), int)
    assert core.duration_for_storage(0.5) == 0.5   # used to be int()-truncated to 0
    assert core.duration_for_storage(0) == core.MIN_DURATION


def test_clean_entry_rejects_and_repairs_bad_fields():
    assert core.clean_entry('nope') is None
    assert core.clean_entry({'path': 3}) is None
    assert core.clean_entry({'path': ''}) is None
    cleaned = core.clean_entry({'path': 'a.txt', 'sort': 'weird', 'duration': 'x', 'seed': 'abc',
                                'last_index': -4, 'total': '12', 'last_image': 7, 'last_used': 5})
    assert cleaned == {'path': 'a.txt', 'last_used': '', 'duration': 30, 'sort': 'random',
                       'seed': None, 'last_image': None, 'last_index': None, 'total': None}
    assert core.clean_entry({'path': 'a', 'seed': True})['seed'] is None
    assert core.clean_entry({'path': 'a', 'last_index': 4.0, 'total': 9})['last_index'] == 4


def test_same_session_matches_path_and_optional_sort(tmp_path):
    e = core.clean_entry(entry(str(tmp_path / 'L.txt'), sort='name'))
    assert core.same_session(e, str(tmp_path / 'L.txt'))
    assert core.same_session(e, str(tmp_path / 'L.txt'), 'name')
    assert not core.same_session(e, str(tmp_path / 'L.txt'), 'random')
    assert not core.same_session(e, str(tmp_path / 'other.txt'))


# --- recents.json I/O --------------------------------------------------------

def test_load_missing_is_empty():
    assert core.load_recents() == []


def test_save_then_load_round_trip_without_leftovers(isolated_recents):
    data = [core.clean_entry(entry(f'/l{i}.txt')) for i in range(core.MAX_RECENTS + 5)]
    assert core.save_recents(data)
    loaded = core.load_recents()
    assert loaded == data[:core.MAX_RECENTS]
    leftovers = [f for f in os.listdir(isolated_recents.parent) if f.endswith('.tmp')]
    assert leftovers == []


def test_corrupt_main_file_recovers_from_backup(isolated_recents):
    good = [core.clean_entry(entry('/good.txt'))]
    core.save_recents(good)
    core.save_recents(good)          # second save copies the first to .bak
    isolated_recents.write_text('[{"path": "/trunc', encoding='utf-8')
    assert core.load_recents() == good


def test_non_list_json_falls_back_to_backup_or_empty(isolated_recents):
    isolated_recents.write_text('{"path": "x"}', encoding='utf-8')
    assert core.load_recents() == []


def test_update_recents_serialises_concurrent_writers():
    """Each thread adds its own session; none may be lost to an interleaving."""
    def worker(i):
        core.upsert_session(f'/list{i}.txt', 'file', create=True, last_index=i)

    threads = [threading.Thread(target=worker, args=(i,)) for i in range(20)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    recents = core.load_recents()
    assert sorted(e['last_index'] for e in recents) == list(range(20))


def test_ensure_seed_is_consistent_under_concurrency(isolated_recents):
    core.save_recents([core.clean_entry(entry('/l.txt'))])
    seeds = []
    threads = [threading.Thread(target=lambda: seeds.append(core.ensure_seed('/l.txt', 'random')))
               for _ in range(16)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    assert len(set(seeds)) == 1
    assert core.load_recents()[0]['seed'] == seeds[0]


def test_ensure_seed_unknown_session_returns_none():
    assert core.ensure_seed('/nope.txt', 'random') is None


def test_upsert_session_moves_to_top_and_stamps(isolated_recents):
    core.save_recents([core.clean_entry(entry('/a.txt')), core.clean_entry(entry('/b.txt'))])
    assert core.upsert_session('/b.txt', 'random', last_index=4, total=10, duration=0.5)
    first = core.load_recents()[0]
    assert first['path'] == os.path.abspath('/b.txt')
    assert first['last_index'] == 4 and first['total'] == 10 and first['duration'] == 0.5
    assert datetime.fromisoformat(first['last_used'])


def test_upsert_session_without_create_ignores_unknown_sessions():
    assert not core.upsert_session('/nope.txt', 'random', last_index=1)
    assert core.load_recents() == []


def test_remove_session_only_removes_that_sort():
    core.save_recents([core.clean_entry(entry('/a.txt', sort='name')),
                       core.clean_entry(entry('/a.txt', sort='random'))])
    remaining = core.remove_session('/a.txt', 'name')
    assert [e['sort'] for e in remaining] == ['random']


def test_cleanup_stale_temp_files_keeps_fresh_ones(isolated_recents):
    old = f'{isolated_recents}.abc.tmp'
    fresh = f'{isolated_recents}.def.tmp'
    for p in (old, fresh):
        with open(p, 'w') as f:
            f.write('x')
    past = time.time() - 3600
    os.utime(old, (past, past))
    core.cleanup_stale_temp_files()
    assert not os.path.exists(old) and os.path.exists(fresh)


def test_migrate_legacy_state(isolated_recents):
    with open(core.LEGACY_STATE_FILE, 'w', encoding='utf-8') as f:
        f.write('C:/lists/old.txt\n')
    core.migrate_legacy_state()
    assert [e['path'] for e in core.load_recents()] == ['C:/lists/old.txt']
    assert not os.path.exists(core.LEGACY_STATE_FILE)


# --- display text --------------------------------------------------------------

def test_format_ago():
    now = datetime(2026, 6, 1, 12, 0, 0)
    assert core.format_ago('2026-06-01T11:59:30', now) == 'just now'
    assert core.format_ago('2026-06-01T11:00:00', now) == '1h ago'
    assert core.format_ago('2026-05-29T12:00:00', now) == '3d ago'
    assert core.format_ago('2025-01-01T00:00:00', now) == '2025-01-01'
    assert core.format_ago('garbage', now) == ''
    assert core.format_ago('', now) == ''


def test_row_meta_variants():
    assert core.row_meta(entry('/a', total=10)).startswith('10 images • not started • 30s • random')
    started = entry('/a', last_image='x.jpg', last_index=4, total=10, duration=2.5, sort='name')
    assert core.row_meta(started) == 'stopped at 5/10 (40%) • 2.5s • name'
    assert core.progress_percent(started) == 40
    assert core.progress_percent(entry('/a')) is None


# --- list files and ordering ----------------------------------------------------

@pytest.mark.parametrize('encoding', ['utf-8', 'utf-8-sig', 'utf-16', 'utf-16-le', 'cp1252'])
def test_read_list_file_encodings(tmp_path, encoding):
    lines = ['C:\\Fotos\\café.jpg', 'C:\\Fotos\\naïve.PNG', 'notes.txt', '', '  C:\\x\\y.gif  ']
    data = '\r\n'.join(lines).encode(encoding)
    if encoding == 'utf-16-le':
        data = codecs.BOM_UTF16_LE + data
    path = tmp_path / 'l.txt'
    path.write_bytes(data)
    images, line_count, _ = core.read_list_file(str(path))
    # The BOM is gone (it used to stay glued to the first path) and only
    # image extensions survive.
    assert images == ['C:\\Fotos\\café.jpg', 'C:\\Fotos\\naïve.PNG', 'C:\\x\\y.gif']
    assert line_count == 4


def test_decode_without_bom_never_guesses_utf16():
    data = 'C:\\photos\\café.jpg\r\nC:\\photos\\naïve1.png\r\n'.encode('cp1252')
    text, encoding = core.decode_list_bytes(data)
    assert encoding == 'cp1252' and 'café' in text


def test_order_paths():
    paths = [f'P{i}.jpg' for i in range(20)]
    a, b = list(paths), list(paths)
    assert core.order_paths(a, 'random', 42) == 42
    core.order_paths(b, 'random', 42)
    assert a == b and a != paths
    names = ['b.jpg', 'A.jpg', 'c.jpg']
    assert core.order_paths(names, 'name') is None and names == ['A.jpg', 'b.jpg', 'c.jpg']
    keep = ['z', 'a']
    assert core.order_paths(keep, 'file') is None and keep == ['z', 'a']
    fresh = list(paths)
    assert isinstance(core.order_paths(fresh, 'random'), int)


def test_resume_index():
    paths = ['a', 'b', 'c', 'd']
    assert core.resume_index(paths, 'c', 0) == 2
    assert core.resume_index(paths, 'gone.jpg', 3) == 3      # falls back to the index
    assert core.resume_index(paths, 'gone.jpg', 99) == 3     # clamped
    assert core.resume_index(paths, None, None) == 0
    assert core.resume_index([], 'a', 2) == 0


def test_recents_file_written_as_utf8_json(isolated_recents):
    core.upsert_session('/リスト.txt', 'random', create=True)
    raw = json.loads(isolated_recents.read_text(encoding='utf-8'))
    assert raw[0]['path'].endswith('リスト.txt')
