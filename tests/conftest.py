import os
import sys

# Headless SDL before anything imports pygame.
os.environ.setdefault('SDL_VIDEODRIVER', 'dummy')
os.environ.setdefault('SDL_AUDIODRIVER', 'dummy')
os.environ.setdefault('PYGAME_HIDE_SUPPORT_PROMPT', '1')

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))

import pytest  # noqa: E402
from PIL import Image  # noqa: E402

import slideshow_core as core  # noqa: E402


@pytest.fixture(autouse=True)
def isolated_recents(tmp_path, monkeypatch):
    """Every test gets its own recents.json; the repo's is never touched."""
    path = tmp_path / 'state' / 'recents.json'
    path.parent.mkdir()
    monkeypatch.setattr(core, 'RECENTS_FILE', str(path))
    monkeypatch.setattr(core, 'LEGACY_STATE_FILE', str(path.parent / 'last_selected_list.txt'))
    return path


@pytest.fixture
def make_image(tmp_path):
    """Write an image and return its path: make_image('a.jpg', (w, h), orientation=6)."""
    folder = tmp_path / 'imgs'
    folder.mkdir(exist_ok=True)

    def make(name, size=(64, 48), color=(200, 40, 40), orientation=None, frames=None, duration=50):
        path = folder / name
        if frames:
            imgs = [Image.new('RGB', size, (i * 7 % 255, 80, 120)) for i in range(frames)]
            imgs[0].save(path, save_all=True, append_images=imgs[1:], duration=duration, loop=0)
            return str(path)
        im = Image.new('RGB', size, color)
        if orientation:
            exif = Image.Exif()
            exif[0x0112] = orientation
            im.save(path, exif=exif)
        else:
            im.save(path)
        return str(path)

    return make


@pytest.fixture
def make_list(tmp_path):
    """Write a list file of the given lines and return its path."""
    counter = [0]

    def make(lines, encoding='utf-8'):
        counter[0] += 1
        path = tmp_path / f'list{counter[0]}.txt'
        path.write_text('\n'.join(lines) + '\n', encoding=encoding)
        return str(path)

    return make
