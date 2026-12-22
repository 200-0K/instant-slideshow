#!/bin/bash
# Write the scenario lists into BENCHDIR (after make_media.py).
# Usage: make_lists.sh BENCHDIR
B=$(cd "$1" && pwd); M=$B/media
heavy="photo_24mp.jpg photo_12mp.jpg shot_4k.png photo_4k.webp rotated_12mp.jpg photo_1080p.jpg shot_1080p.png photo_4k.jpg"
: > "$B/nav.txt"; for f in $heavy; do echo "$M/$f" >> "$B/nav.txt"; done
: > "$B/rapid.txt"; for _ in 1 2 3 4; do cat "$B/nav.txt" >> "$B/rapid.txt"; done
echo "$M/photo_1080p.jpg" > "$B/idle.txt"
echo "$M/anim_120f.gif" > "$B/gif.txt"
