import gzip
import http.client
import io
import json
import os
import socket
import statistics
import threading
import time
import urllib.parse
from concurrent.futures import ThreadPoolExecutor

import pytest
from PIL import Image

import slideshow_core as core
import web_server as W

TOKEN = 'test-token_1'


@pytest.fixture
def server(monkeypatch):
    monkeypatch.setattr(W, 'TOKEN', TOKEN)
    W._playlists.clear()
    httpd = W.Server(('127.0.0.1', 0), W.SlideshowHandler)
    thread = threading.Thread(target=httpd.serve_forever, kwargs={'poll_interval': 0.05}, daemon=True)
    thread.start()
    yield httpd.server_address[1]
    httpd.shutdown()
    httpd.server_close()


@pytest.fixture
def slideshow(make_image, make_list):
    """A random-order session of 12 images (one TIFF) in recents.json."""
    names = [f'img{i:02d}.jpg' for i in range(11)]
    paths = [make_image(n) for n in names] + [make_image('scan.tif', size=(40, 20), orientation=6)]
    list_path = make_list(paths)
    core.save_recents([core.clean_entry({'path': list_path, 'sort': 'random', 'duration': 5})])
    return {'list': list_path, 'paths': paths, 'id': W.encode_id(list_path)}


class Client:
    def __init__(self, port):
        self.port = port

    def request(self, method, path, body=None, headers=None, token=TOKEN, raw_body=None):
        if token is not None:
            sep = '&' if '?' in path else '?'
            path = f'{path}{sep}k={urllib.parse.quote(token)}'
        conn = http.client.HTTPConnection('127.0.0.1', self.port, timeout=10)
        hdrs = dict(headers or {})
        data = raw_body
        if body is not None:
            data = json.dumps(body).encode()
            hdrs['Content-Type'] = 'application/json'
        conn.request(method, path, body=data, headers=hdrs)
        resp = conn.getresponse()
        payload = resp.read()
        conn.close()
        return resp, payload

    def json(self, method, path, **kw):
        resp, payload = self.request(method, path, **kw)
        return resp.status, json.loads(payload) if payload else None


@pytest.fixture
def client(server):
    return Client(server)


def q(ss, **kw):
    return urllib.parse.urlencode(dict({'id': ss['id'], 'sort': 'random'}, **kw))


# --- auth ----------------------------------------------------------------------

@pytest.mark.parametrize('token', [None, 'wrong', 'é', '%00'])
def test_api_requires_the_token(client, slideshow, token):
    status, data = client.json('GET', '/api/recents', token=token)
    assert status == 403 and 'forbidden' in data['error']


def test_token_accepted_from_header_and_cookie(client, slideshow):
    assert client.json('GET', '/api/recents', token=None, headers={'X-Auth-Token': TOKEN})[0] == 200
    assert client.json('GET', '/api/recents', token=None,
                       headers={'Cookie': f'other=1; {W.COOKIE_NAME}={TOKEN}'})[0] == 200


def test_ui_is_public_and_sets_cookie_only_for_the_right_token(client):
    resp, body = client.request('GET', '/', token=None)
    assert resp.status == 200 and b'<html' in body and resp.getheader('Set-Cookie') is None
    resp, _ = client.request('GET', '/')
    assert TOKEN in resp.getheader('Set-Cookie')
    assert "default-src 'none'" in resp.getheader('Content-Security-Policy')
    assert "font-src 'self'" in resp.getheader('Content-Security-Policy')


def test_font_is_public_cacheable_and_compressed(client):
    resp, body = client.request('GET', W.FONT_URL, token=None)
    assert resp.status == 200 and resp.getheader('Content-Type') == 'font/ttf'
    assert body[:4] == b'\x00\x01\x00\x00' and 'max-age' in resp.getheader('Cache-Control')
    resp, zipped = client.request('GET', W.FONT_URL, token=None, headers={'Accept-Encoding': 'br, gzip'})
    assert resp.getheader('Content-Encoding') == 'gzip' and gzip.decompress(zipped) == body
    assert len(zipped) < len(body) * 0.6
    gz_etag = resp.getheader('ETag')
    resp, _ = client.request('GET', W.FONT_URL, token=None,
                             headers={'Accept-Encoding': 'gzip', 'If-None-Match': gz_etag})
    # The 304 keeps the long cache lifetime instead of downgrading it.
    assert resp.status == 304 and 'max-age' in resp.getheader('Cache-Control')
    resp, _ = client.request('GET', W.FONT_URL, token=None,
                             headers={'Accept-Encoding': 'gzip;q=0', 'If-None-Match': gz_etag})
    assert resp.status == 200 and resp.getheader('Content-Encoding') is None


def test_page_gets_the_shared_limits(client):
    _, body = client.request('GET', '/')
    tag = b'<script id="config" type="application/json">'
    start = body.index(tag) + len(tag)
    config = json.loads(body[start:body.index(b'</script>', start)])
    assert config == {'default_duration': core.DEFAULT_DURATION, 'max_duration': core.MAX_DURATION,
                      'loader_delay_ms': core.LOADER_DELAY_MS}


def test_unknown_paths_404(client):
    assert client.json('GET', '/nope')[0] == 404
    assert client.json('GET', '/api/nope')[0] == 404
    assert client.json('POST', '/api/nope', body={})[0] == 404


# --- reading -------------------------------------------------------------------

def test_recents_listing(client, slideshow):
    status, data = client.json('GET', '/api/recents')
    item = data['items'][0]
    assert status == 200 and item['id'] == slideshow['id'] and item['exists']
    assert item['meta'].startswith('not started')
    assert item['details'] == [slideshow['list']]           # never used: no settings line
    assert item['name'] == os.path.basename(slideshow['list'])


def test_playlist_and_items_match_the_shared_ordering(client, slideshow):
    status, pl = client.json('GET', f'/api/playlist?{q(slideshow)}')
    assert status == 200 and pl['total'] == 12 and pl['index'] == 0
    seed = core.load_recents()[0]['seed']
    assert pl['seed'] == seed is not None           # generated once and persisted
    expected = list(slideshow['paths'])
    core.order_paths(expected, 'random', seed)
    names = [client.json('GET', f'/api/item?{q(slideshow, i=i)}')[1]['name'] for i in range(12)]
    assert names == [os.path.basename(p) for p in expected]


def test_invalid_requests(client, slideshow):
    assert client.json('GET', f'/api/item?{q(slideshow, i=99)}')[0] == 404
    assert client.json('GET', f'/api/item?{q(slideshow, i="x")}')[0] == 400
    assert client.json('GET', '/api/playlist?id=!!!&sort=random')[0] in (400, 404)
    assert client.json('GET', f'/api/playlist?id={W.encode_id("/not/in/recents.txt")}')[0] == 404


def test_concurrent_first_requests_agree_on_one_order(client, slideshow):
    """Regression: a seedless entry used to get a different seed per request."""
    with ThreadPoolExecutor(16) as pool:
        names = set(pool.map(
            lambda _: client.json('GET', f'/api/item?{q(slideshow, i=0)}')[1]['name'], range(16)))
    assert len(names) == 1


# --- images --------------------------------------------------------------------

def jpeg_index(client, slideshow):
    """An index holding a JPEG (the order is a fresh shuffle each test)."""
    return next(i for i in range(12)
                if client.json('GET', f'/api/item?{q(slideshow, i=i)}')[1]['name'].endswith('.jpg'))


def test_image_is_streamed_and_revalidates_with_304(client, slideshow):
    i = jpeg_index(client, slideshow)
    resp, body = client.request('GET', f'/api/image?{q(slideshow, i=i, v="1")}')
    assert resp.status == 200 and resp.getheader('Content-Type') == 'image/jpeg'
    assert body[:2] == b'\xff\xd8' and int(resp.getheader('Content-Length')) == len(body)
    etag = resp.getheader('ETag')
    resp, body = client.request('GET', f'/api/image?{q(slideshow, i=i, v="1")}',
                                headers={'If-None-Match': etag})
    assert resp.status == 304 and body == b''
    # A 304 must not claim a zero-length representation.
    assert resp.getheader('Content-Length') is None


def test_tiff_is_transcoded_upright(client, slideshow):
    _, pl = client.json('GET', f'/api/playlist?{q(slideshow)}')
    idx = next(i for i in range(pl['total'])
               if client.json('GET', f'/api/item?{q(slideshow, i=i)}')[1]['name'] == 'scan.tif')
    resp, body = client.request('GET', f'/api/image?{q(slideshow, i=idx)}')
    assert resp.status == 200 and resp.getheader('Content-Type') == 'image/png'
    assert Image.open(io.BytesIO(body)).size == (20, 40)   # EXIF orientation 6 applied


def test_missing_image_is_404(client, slideshow):
    os.remove(slideshow['paths'][0])
    _, pl = client.json('GET', f'/api/playlist?{q(slideshow)}')
    statuses = {client.request('GET', f'/api/image?{q(slideshow, i=i)}')[0].status
                for i in range(pl['total'])}
    assert 404 in statuses


# --- writes --------------------------------------------------------------------

def test_delete_checks_the_version(client, slideshow, monkeypatch):
    trashed = []
    monkeypatch.setattr(W, 'send2trash', trashed.append)
    _, pl = client.json('GET', f'/api/playlist?{q(slideshow)}')
    _, item = client.json('GET', f'/api/item?{q(slideshow, i=3)}')

    status, data = client.json('POST', '/api/delete',
                               body={'id': slideshow['id'], 'sort': 'random', 'i': 3, 'v': 'stale'})
    assert status == 409 and trashed == []

    status, data = client.json('POST', '/api/delete',
                               body={'id': slideshow['id'], 'sort': 'random', 'i': 3, 'v': pl['version']})
    assert status == 200 and data['total'] == 11 and data['index'] == 3
    assert data['version'] != pl['version']
    assert [os.path.basename(p) for p in trashed] == [item['name']]


def test_stale_version_is_refused_for_items(client, slideshow):
    _, pl = client.json('GET', f'/api/playlist?{q(slideshow)}')
    assert client.json('GET', f'/api/item?{q(slideshow, i=0, v=pl["version"])}')[0] == 200
    assert client.json('GET', f'/api/item?{q(slideshow, i=0, v="stale")}')[0] == 409


def test_item_reports_how_long_an_animation_holds_its_slide(client, make_image, make_list):
    gif = make_image('long.gif', frames=30, duration=100)      # one loop: 3s
    lp = make_list([gif, make_image('still.jpg')])
    core.save_recents([core.clean_entry({'path': lp, 'sort': 'file'})])
    ss = {'id': W.encode_id(lp)}
    holds = [client.json('GET', f'/api/item?{q(ss, sort="file", i=i)}')[1]['hold_ms'] for i in range(2)]
    assert holds == [3000, 0]


@pytest.fixture
def fresh_hold_cache():
    W._animation_hold.cache_clear()
    yield
    W._animation_hold.cache_clear()


def test_animation_hold_is_capped(make_image, monkeypatch, fresh_hold_cache):
    monkeypatch.setattr(core, 'animation_ms', lambda path: 10 ** 7)
    assert W.animation_hold_ms(make_image('x.gif', frames=3)) == core.ANIMATION_MAX_HOLD_MS


def test_session_save_records_duration(client, slideshow):
    status, _ = client.json('POST', '/api/session',
                            body={'id': slideshow['id'], 'sort': 'random', 'i': 1, 'duration': 2.5})
    assert status == 200 and core.load_recents()[0]['duration'] == 2.5
    client.json('POST', '/api/session', body={'id': slideshow['id'], 'sort': 'random', 'i': 1, 'duration': 0})
    assert core.load_recents()[0]['duration'] == core.MIN_DURATION


def test_restart_deals_a_new_order_from_the_first_slide(client, slideshow):
    _, pl = client.json('GET', f'/api/playlist?{q(slideshow)}')
    client.json('POST', '/api/session', body={'id': slideshow['id'], 'sort': 'random', 'i': 6})
    status, _ = client.json('POST', '/api/restart', body={'id': slideshow['id'], 'sort': 'random'})
    _, pl2 = client.json('GET', f'/api/playlist?{q(slideshow)}')
    assert status == 200 and pl2['index'] == 0 and pl2['seed'] != pl['seed']
    assert core.load_recents()[0]['last_image'] is None


def test_remove_drops_the_session(client, slideshow):
    status, _ = client.json('POST', '/api/remove', body={'id': slideshow['id'], 'sort': 'random'})
    assert status == 200 and core.load_recents() == []
    assert client.json('POST', '/api/remove', body={'id': slideshow['id'], 'sort': 'random'})[0] == 404


def test_session_saves_are_kept_even_with_a_stale_version(client, slideshow):
    status, _ = client.json('POST', '/api/session',
                            body={'id': slideshow['id'], 'sort': 'random', 'i': 2, 'v': 'stale'})
    assert status == 200 and core.load_recents()[0]['last_index'] == 2


def test_reshuffle_on_the_pc_changes_the_version(client, slideshow, monkeypatch):
    """Regression: a new seed kept the old version, so stale deletes passed."""
    trashed = []
    monkeypatch.setattr(W, 'send2trash', trashed.append)
    _, pl = client.json('GET', f'/api/playlist?{q(slideshow)}')
    core.upsert_session(slideshow['list'], 'random', seed=pl['seed'] + 1)   # "start fresh" on the PC
    _, pl2 = client.json('GET', f'/api/playlist?{q(slideshow)}')
    assert pl2['version'] != pl['version']
    status, _ = client.json('POST', '/api/delete',
                            body={'id': slideshow['id'], 'sort': 'random', 'i': 5, 'v': pl['version']})
    assert status == 409 and trashed == []


def test_delete_after_list_regenerated_is_refused(client, slideshow, monkeypatch):
    """Regression: index i named a different file once the list changed."""
    trashed = []
    monkeypatch.setattr(W, 'send2trash', trashed.append)
    _, pl = client.json('GET', f'/api/playlist?{q(slideshow)}')
    time.sleep(0.01)
    with open(slideshow['list'], 'w', encoding='utf-8') as f:
        f.write('\n'.join(reversed(slideshow['paths'])))
    status, _ = client.json('POST', '/api/delete',
                            body={'id': slideshow['id'], 'sort': 'random', 'i': 5, 'v': pl['version']})
    assert status == 409 and trashed == []


def test_delete_failure_keeps_the_slide(client, slideshow, monkeypatch):
    def fail(_):
        raise OSError('in use')
    monkeypatch.setattr(W, 'send2trash', fail)
    _, pl = client.json('GET', f'/api/playlist?{q(slideshow)}')
    status, data = client.json('POST', '/api/delete',
                               body={'id': slideshow['id'], 'sort': 'random', 'i': 0, 'v': pl['version']})
    assert status == 500 and 'in use' in data['error']
    assert client.json('GET', f'/api/playlist?{q(slideshow)}')[1]['total'] == 12


def test_session_save_records_position_and_moves_to_top(client, slideshow, make_list):
    other = make_list(['x.jpg'])
    core.upsert_session(other, 'file', create=True)    # now first
    status, data = client.json('POST', '/api/session',
                               body={'id': slideshow['id'], 'sort': 'random', 'i': 7})
    assert status == 200 and data == {'ok': True, 'index': 7, 'total': 12}
    top = core.load_recents()[0]
    assert top['path'] == slideshow['list'] and top['last_index'] == 7 and top['total'] == 12
    _, item = client.json('GET', f'/api/item?{q(slideshow, i=7)}')
    assert top['last_image'] == item['path']
    # ...and the resume index comes back from it.
    assert client.json('GET', f'/api/playlist?{q(slideshow)}')[1]['index'] == 7


@pytest.mark.parametrize('raw, status', [(b'not json', 400), (b'[1, 2]', 400), (b'', 400)])
def test_bad_post_bodies(client, slideshow, raw, status):
    resp, _ = client.request('POST', '/api/session', raw_body=raw,
                             headers={'Content-Type': 'application/json'})
    assert resp.status == status


def test_oversized_body_closes_the_connection(server, slideshow):
    with socket.create_connection(('127.0.0.1', server), timeout=5) as s:
        s.sendall(f'POST /api/session?k={TOKEN} HTTP/1.1\r\nHost: x\r\n'
                  f'Content-Length: {W.MAX_JSON_BODY + 1}\r\n\r\n'.encode() + b'x' * 64)
        reply = s.recv(65536).decode('latin-1')
    assert reply.startswith('HTTP/1.1 400') and 'Connection: close' in reply


# --- robustness ----------------------------------------------------------------

def test_error_after_headers_does_not_send_a_second_response(client, slideshow, monkeypatch):
    def half_sent(self):
        self.send_response(200)
        self.send_header('Content-Length', '5')
        self.end_headers()
        self.wfile.write(b'ab')
        raise RuntimeError('boom')
    monkeypatch.setattr(W.SlideshowHandler, '_api_recents', half_sent)
    conn = http.client.HTTPConnection('127.0.0.1', client.port, timeout=5)
    conn.request('GET', f'/api/recents?k={TOKEN}')
    resp = conn.getresponse()
    assert resp.status == 200
    with pytest.raises(http.client.IncompleteRead):
        resp.read()             # connection dropped; no "500" glued onto the body


def test_client_abort_is_quiet(client, slideshow, monkeypatch, capsys):
    def aborted(self):
        raise ConnectionAbortedError(10053, 'aborted by the software in your host machine')
    monkeypatch.setattr(W.SlideshowHandler, '_api_recents', aborted)
    with pytest.raises((http.client.RemoteDisconnected, ConnectionError)):
        client.request('GET', '/api/recents')
    assert 'Traceback' not in capsys.readouterr().err


def test_connection_reset_between_requests_is_quiet(server, capsys):
    import struct
    with socket.create_connection(('127.0.0.1', server), timeout=5) as s:
        s.sendall(b'GET / HTTP/1.1\r\nHost: x\r\n\r\n')
        s.recv(65536)
        # RST instead of FIN: the server's next request-line read fails.
        s.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack('ii', 1, 0))
    time.sleep(0.3)
    assert 'Traceback' not in capsys.readouterr().err


def test_keep_alive_requests_are_not_delayed_by_nagle(client, slideshow):
    """Regression: ~44ms per request on a kept-alive connection."""
    conn = http.client.HTTPConnection('127.0.0.1', client.port, timeout=5)
    path = f'/api/item?{q(slideshow, i=1)}&k={TOKEN}'
    timings = []
    for _ in range(15):
        t = time.perf_counter()
        conn.request('GET', path)
        conn.getresponse().read()
        timings.append(time.perf_counter() - t)
    conn.close()
    assert statistics.median(timings) < 0.02


# --- helpers -------------------------------------------------------------------

def test_playlist_cache_is_lru(make_list, monkeypatch):
    monkeypatch.setattr(W, '_MAX_CACHED_PLAYLISTS', 2)
    W._playlists.clear()
    a, b, c = (make_list([f'{n}.jpg']) for n in 'abc')
    pa = W.get_playlist(a, 'file', None)
    W.get_playlist(b, 'file', None)
    assert W.get_playlist(a, 'file', None) is pa      # hit refreshes a
    W.get_playlist(c, 'file', None)                   # evicts b, not a
    assert W.get_playlist(a, 'file', None) is pa
    assert len(W._playlists) == 2


def test_token_file_round_trip(tmp_path):
    path = str(tmp_path / 'tok.txt')
    token = W.get_or_create_token(path)
    assert W._TOKEN_CHARS.match(token) and W.get_or_create_token(path) == token
    with open(path, 'w') as f:
        f.write('bad token; x=y')
    assert W.get_or_create_token(path) != 'bad token; x=y'


def test_main_rejects_unsafe_token():
    with pytest.raises(SystemExit):
        W.main(['--token', 'a;b', '--port', '0'])


def test_redact_token():
    assert W.redact_token('GET /api/x?id=1&k=secret HTTP/1.1') == 'GET /api/x?id=1&k=<redacted> HTTP/1.1'


def test_locate_media_prefers_list_folder_for_relative_paths(tmp_path, monkeypatch):
    (tmp_path / 'sub').mkdir()
    (tmp_path / 'sub' / 'a.jpg').write_bytes(b'x')
    monkeypatch.chdir(tmp_path)
    assert W.locate_media('a.jpg', str(tmp_path / 'sub' / 'list.txt')) == str(tmp_path / 'sub' / 'a.jpg')
    assert W.locate_media('/abs/a.jpg', 'x') == '/abs/a.jpg'
