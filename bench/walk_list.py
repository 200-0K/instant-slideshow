import os, sys, time
t = time.time(); n = 0
ext = ('.jpg','.jpeg','.png','.gif','.bmp','.tiff','.tif','.webp','.pcx','.tga')
with open(sys.argv[2], 'w', encoding='utf-8') as f:
    for root, dirs, files in os.walk(sys.argv[1]):
        for name in files:
            if name.lower().endswith(ext):
                f.write(os.path.join(root, name) + '\n'); n += 1
print(f'{sys.argv[1]}: {n} files listed in {time.time()-t:.2f}s')
