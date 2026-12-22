"""Writes the licences of what build.sh put into libmpv-2.dll.

Usage: notices.py WORK_DIR > NOTICES.txt

For each library: its licence files, whole, then the notices in the files
that were compiled, headers included.  Files under the same terms share one
entry, which lists every copyright line found in them.
"""

import re
import subprocess
import sys
from pathlib import Path

# Name, folder, what the licence is as built here, licence files.
LIBRARIES = [
    ("mpv (libmpv)", "mpv", "GPL-2.0-or-later", ["Copyright", "LICENSE.GPL"]),
    ("FFmpeg", "ffmpeg", "LGPL-2.1-or-later (built without --enable-gpl)", ["LICENSE.md", "COPYING.LGPLv2.1"]),
    ("libplacebo", "libplacebo", "LGPL-2.1-or-later (the text is FFmpeg's COPYING.LGPLv2.1)", []),
    ("libass", "libass", "ISC", ["COPYING"]),
    ("HarfBuzz", "harfbuzz", "MIT (Old Style)", ["COPYING"]),
    ("FriBidi", "fribidi", "LGPL-2.1-or-later (the text is FFmpeg's COPYING.LGPLv2.1)", []),
    ("FreeType", "freetype", "FreeType License (FTL)", ["LICENSE.TXT", "docs/FTL.TXT"]),
    ("dav1d", "dav1d", "BSD-2-Clause", ["COPYING"]),
    ("zlib", "zlib", "Zlib", ["LICENSE"]),
    ("nv-codec-headers", "nv-codec-headers", "MIT", []),
]
# Ubuntu's compiler puts its runtime into the DLL too.
RUNTIMES = [
    ("MinGW-w64 runtime", "/usr/share/doc/mingw-w64-common/copyright"),
    ("GCC runtime (libgcc, libstdc++): GPL-3.0-or-later with the GCC Runtime Library Exception",
     "/usr/share/doc/gcc-mingw-w64-base/copyright"),
]
SOURCE = re.compile(r"\.(?:c|cc|cpp|h|hh|hpp|inc|asm|S|glsl)$")
HOLDER = re.compile(r"copyright|\(c\) *\d|©", re.I)
TERMS = re.compile(r"free software|permission|redistribut|licen[sc]ed?\b|public domain|file is part of|SPDX-Lic|warranty", re.I)
NOTICE = re.compile(r"copyright|permission is|redistribut|public domain|SPDX-Lic", re.I)
COMMENT = re.compile(r"/\*.*?\*/|(?:^[ \t]*(?://|;|#(?![ \t]*(?:if|el|en|de|un|in|pr|er|li)))[^\n]*\n)+", re.S | re.M)


def rule(title, char="="):
    print(f"\n{char * 74}\n{title}\n{char * 74}\n")


def compiled(work, name):
    """The files of a library that its build read."""
    src, build = work / "src" / name, work / "build" / name
    found = set()
    if (build / "build.ninja").exists():
        for tool in ("deps", "commands"):
            out = subprocess.run(["ninja", "-C", build, "-t", tool], capture_output=True, text=True, check=True).stdout
            found |= {build / w for w in re.findall(r"[^\s'\"]+", out) if SOURCE.search(w)}
    for d in build.rglob("*.d"):
        found |= {build / w for w in d.read_text(errors="replace").split() if SOURCE.search(w)}
    if not found:
        found = {f for f in src.rglob("*") if SOURCE.search(f.name)}
    # What assembly includes: the build tools do not say.
    asm = {f.name: f for f in src.rglob("*.asm")}
    todo = [f for f in found if f.suffix == ".asm" and f.exists()]
    while todo:
        for inc in re.findall(r'^\s*%include\s+"([^"]+)"', todo.pop().read_text(errors="replace"), re.M):
            f = asm.get(Path(inc).name)
            if f and f not in found:
                found.add(f)
                todo.append(f)
    real = {f.resolve() for f in found if f.exists()}
    return sorted(f for f in real if src.resolve() in f.parents or build.resolve() in f.parents)


def notices(text):
    """The notices in a file: (copyright lines, terms)."""
    for comment in COMMENT.findall(text):
        if not NOTICE.search(comment):
            continue
        lines = [re.sub(r"^[ \t]*(?:/\*+|\*+/?|//+[!<]?|;+|#+)?[ \t]?|[ \t]*\**/?[ \t]*$", "", x) for x in comment.splitlines()]
        start = next((i for i, x in enumerate(lines) if TERMS.search(x) and not HOLDER.search(x)), len(lines))
        holders = [x.strip() for x in lines[:start] if HOLDER.search(x)]
        yield holders, "\n".join(lines[start:]).strip()


def main():
    work = Path(sys.argv[1]).resolve()
    for title, name, licence, files in LIBRARIES:
        rule(f"{title}, in libmpv-2.dll\nLicence: {licence}")
        for f in files:
            print(f"-- {f} ".ljust(74, "-") + "\n")
            print((work / "src" / name / f).read_text(errors="replace").strip("\n") + "\n")
        groups = {}
        sources = compiled(work, name)
        assert sources, f"no sources found for {name}"
        for f in sources:
            for holders, terms in notices(f.read_text(encoding="utf-8", errors="replace")):
                key = re.sub(r"\W+", " ", terms).lower()
                entry = groups.setdefault(key, (terms, set(), set()))
                entry[1].update(holders)
                entry[2].add(f.name)
        for terms, holders, names in sorted(groups.values(), key=lambda g: -len(g[2])):
            shown = ", ".join(sorted(names)[:8]) + (f" and {len(names) - 8} more" if len(names) > 8 else "")
            print(f"-- {shown} ".ljust(74, "-") + "\n")
            print("\n".join(sorted(holders, key=str.lower)) + ("\n" if holders else ""))
            print(terms + "\n" if terms else "(under the library's licence)\n")
    for title, path in RUNTIMES:
        rule(f"{title}, in libmpv-2.dll")
        print(Path(path).read_text(errors="replace"))


main()
