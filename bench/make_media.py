"""Generate a realistic media sample set: high-res photos, PNGs, animations."""
import os, sys, random
import numpy as np
from PIL import Image
out = sys.argv[1]; os.makedirs(out, exist_ok=True)
rng = np.random.default_rng(1)
def photo(w, h):
    # smooth gradients + noise: compresses like a real photo, not like flat colour
    y, x = np.mgrid[0:h, 0:w].astype(np.float32)
    r = (np.sin(x / 97) + np.cos(y / 53)) * 60 + 128
    g = (np.sin((x + y) / 151)) * 80 + 128
    b = (np.cos(x / 211) * np.sin(y / 73)) * 90 + 128
    img = np.stack([r, g, b], -1) + rng.normal(0, 12, (h, w, 3))
    return Image.fromarray(np.clip(img, 0, 255).astype(np.uint8))
sizes = {'24mp': (6000, 4000), '12mp': (4032, 3024), '4k': (3840, 2160), '1080p': (1920, 1080)}
for name, (w, h) in sizes.items():
    im = photo(w, h)
    im.save(f'{out}/photo_{name}.jpg', quality=90)
    if name in ('4k', '1080p'):
        im.save(f'{out}/shot_{name}.png')
        im.save(f'{out}/photo_{name}.webp', quality=85)
# EXIF-rotated phone photo (orientation 6)
im = photo(4032, 3024); ex = im.getexif(); ex[0x0112] = 6
im.save(f'{out}/rotated_12mp.jpg', quality=90, exif=ex)
# Animated GIF 480x270 x 120 frames, animated WebP 1280x720 x 90 frames
frames = [photo(480, 270).quantize(64) for _ in range(30)] * 4
frames[0].save(f'{out}/anim_120f.gif', save_all=True, append_images=frames[1:], duration=40, loop=0)
wf = [photo(1280, 720) for _ in range(30)] * 3
wf[0].save(f'{out}/anim_90f.webp', save_all=True, append_images=wf[1:], duration=33, loop=0, quality=70)
# small thumbnail-sized file used for the 1M hardlink tree
photo(800, 600).save(f'{out}/small.jpg', quality=85)
print('ok')
