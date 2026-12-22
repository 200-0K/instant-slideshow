"""Build nested trees of hardlinks: real directory entries, ~zero disk use.

Mix: mostly small.jpg (fast to decode, like a typical collection), sprinkled
with the heavy samples, plus 1 in 50 non-media files (sidecars, .txt) that a
scanner must skip.
"""
import os, sys
media = os.path.abspath(sys.argv[1]); out = sys.argv[2]
top, sub, per = map(int, sys.argv[3:6])
heavy = ['photo_24mp.jpg', 'photo_12mp.jpg', 'shot_4k.png', 'photo_4k.webp', 'anim_120f.gif', 'rotated_12mp.jpg']
os.makedirs(out, exist_ok=True)
side = os.path.join(out, '.sidecar.txt'); open(side, 'w').write('x')
n = 0
paths = []
for t in range(top):
    for s in range(sub):
        d = os.path.join(out, f'album{t:03d}', f'set{s:04d}')
        os.makedirs(d, exist_ok=True)
        for i in range(per):
            n += 1
            if n % 50 == 0:
                os.link(side, os.path.join(d, f'notes{i:05d}.txt')); continue
            src = heavy[n % len(heavy)] if n % 20 == 0 else 'small.jpg'
            ext = os.path.splitext(src)[1]
            p = os.path.join(d, f'IMG_{i:05d}{ext}')
            pool = os.path.join(media, 'pool'); os.makedirs(pool, exist_ok=True)
            copy = os.path.join(pool, f'{os.path.basename(out)}_{n // 50000}_{src}')
            if not os.path.exists(copy):
                import shutil; shutil.copy(os.path.join(media, src), copy)
            os.link(copy, p)
            paths.append(p)
with open(out + '.txt', 'w', encoding='utf-8') as f:   # list file for the original app
    f.write('\n'.join(paths))
print(out, n)
