#!/usr/bin/env bash
# Builds libmpv-2.dll for the Windows zip, from the sources in sources.txt,
# with only what the app plays videos with.  Runs on Ubuntu 24.04 with
#
#   apt install g++-mingw-w64-x86-64 libvulkan-dev meson nasm pkg-config python3-jinja2
#
# Usage: build.sh WORK_DIR
#
# WORK_DIR/out then holds the DLL, the licences of what is in it, and its
# source: this folder and the archives in sources.txt.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$1"/{dl,src,build,out}
work=$(cd "$1" && pwd)
prefix=$work/prefix
host=x86_64-w64-mingw32
export PKG_CONFIG_LIBDIR=$prefix/lib/pkgconfig PKG_CONFIG_PATH=
# Dates in the DLL are this one, not the day of the build.
export SOURCE_DATE_EPOCH=1767225600

# --- sources ---------------------------------------------------------------
# Debian keeps current versions on its mirrors and every file it ever had,
# by its SHA-1, on snapshot.debian.org.
while read -r sha256 sha1 path; do
  file=$work/dl/${path##*/}
  if ! echo "$sha256  $file" | sha256sum -c --quiet - 2>/dev/null; then
    curl -fsSL --retry 3 -o "$file" "https://deb.debian.org/debian/pool/main/$path" ||
      curl -fsSL --retry 3 -o "$file" "https://snapshot.debian.org/file/$sha1"
    echo "$sha256  $file" | sha256sum -c --quiet -
  fi
done < "$here/sources.txt"

# Unpacks a source into src/NAME, once.
unpack() {
  [ -e "$work/src/$1" ] && return
  mkdir "$work/src/$1.tmp"
  tar xf "$work"/dl/"${2:-$1}"_*.orig.tar.* -C "$work/src/$1.tmp" --strip-components=1
  mv "$work/src/$1.tmp" "$work/src/$1"
}

# --- tools -----------------------------------------------------------------
cat > "$work/cross.txt" <<CROSS
[binaries]
c = '$host-gcc'
cpp = '$host-g++'
ar = '$host-ar'
strip = '$host-strip'
windres = '$host-windres'
dlltool = '$host-dlltool'
nasm = 'nasm'
pkg-config = 'pkg-config'
[host_machine]
system = 'windows'
cpu_family = 'x86_64'
cpu = 'x86_64'
endian = 'little'
[built-in options]
c_args = ['-D_WIN32_WINNT=0x0A00', '-ffile-prefix-map=$work=.']
cpp_args = ['-D_WIN32_WINNT=0x0A00', '-ffile-prefix-map=$work=.']
c_link_args = ['-static']
cpp_link_args = ['-static']
CROSS

# Builds src/NAME with meson and installs it: NAME, then its options.
with_meson() {
  local name=$1
  shift
  [ -e "$work/build/$name.done" ] && return
  rm -rf "$work/build/$name"
  meson setup "$work/build/$name" "$work/src/$name" --cross-file "$work/cross.txt" \
    --prefix "$prefix" --libdir lib --buildtype release --default-library static \
    --wrap-mode nodownload "$@"
  meson compile -C "$work/build/$name"
  meson install -C "$work/build/$name"
  touch "$work/build/$name.done"
}

# --- the libraries ---------------------------------------------------------
unpack zlib
if [ ! -e "$work/build/zlib.done" ]; then
  # Debian leaves out zlib's Windows makefile; these are its sources, less
  # those for .gz files.
  mkdir -p "$work/build/zlib" "$prefix/lib"
  (cd "$work/build/zlib" && $host-gcc -O2 -c "$work"/src/zlib/{adler32,compress,crc32,deflate,infback,inffast,inflate,inftrees,trees,uncompr,zutil}.c)
  $host-ar rcsD "$prefix/lib/libz.a" "$work"/build/zlib/*.o
  install -Dm644 -t "$prefix/include" "$work/src/zlib/"{zlib,zconf}.h
  mkdir -p "$prefix/lib/pkgconfig"
  printf 'prefix=%s\nName: zlib\nDescription: zlib\nVersion: 1.3.2\nLibs: -L${prefix}/lib -lz\nCflags: -I${prefix}/include\n' \
    "$prefix" > "$prefix/lib/pkgconfig/zlib.pc"
  touch "$work/build/zlib.done"
fi

unpack nv-codec-headers
make -s -C "$work/src/nv-codec-headers" PREFIX="$prefix" install

unpack dav1d
with_meson dav1d -Denable_tools=false -Denable_tests=false

unpack freetype
with_meson freetype -Dbrotli=disabled -Dbzip2=disabled -Dharfbuzz=disabled -Dpng=disabled -Dzlib=system

unpack fribidi
with_meson fribidi -Dbin=false -Ddocs=false -Dtests=false

unpack harfbuzz
with_meson harfbuzz -Dfreetype=enabled -Dglib=disabled -Dgobject=disabled -Dcairo=disabled \
  -Dicu=disabled -Dsubset=disabled -Dtests=disabled -Ddocs=disabled -Dutilities=disabled

# Fonts for subtitles come from Windows (DirectWrite).
unpack libass
with_meson libass -Dfontconfig=disabled -Ddirectwrite=enabled -Dasm=enabled -Dlibunibreak=disabled

# Decoders and what feeds them; no encoders, no network, no devices, and
# nothing that would need --enable-gpl.
unpack ffmpeg
if [ ! -e "$work/build/ffmpeg.done" ]; then
  mkdir -p "$work/build/ffmpeg"
  (
    cd "$work/build/ffmpeg"
    "$work/src/ffmpeg/configure" --prefix="$prefix" --arch=x86_64 --target-os=mingw32 \
      --cross-prefix=$host- --pkg-config=pkg-config --pkg-config-flags=--static \
      --extra-cflags="-D_WIN32_WINNT=0x0A00 -ffile-prefix-map=$work=." --extra-ldflags=-static \
      --disable-shared --enable-static --disable-programs --disable-doc --disable-debug \
      --disable-autodetect --disable-avdevice --disable-network --disable-encoders --disable-muxers \
      --disable-protocols --enable-protocol=file \
      --enable-w32threads --enable-zlib --enable-libdav1d \
      --enable-d3d11va --enable-dxva2 --enable-ffnvcodec --enable-nvdec --enable-cuvid
    make -j"$(nproc)"
    make install
  )
  touch "$work/build/ffmpeg.done"
fi

# Two folders that libplacebo's source archive leaves empty: glad, which
# writes its OpenGL loader, and Vulkan's headers, which it includes even
# without Vulkan.
unpack glad python-glad
unpack libplacebo
rm -rf "$work"/src/libplacebo/3rdparty/{glad,Vulkan-Headers}
ln -s ../../glad "$work/src/libplacebo/3rdparty/glad"
mkdir -p "$work/src/libplacebo/3rdparty/Vulkan-Headers/include"
ln -s /usr/include/{vulkan,vk_video} "$work/src/libplacebo/3rdparty/Vulkan-Headers/include/"
with_meson libplacebo -Dvulkan=disabled -Dopengl=enabled -Dd3d11=disabled \
  -Dglslang=disabled -Dshaderc=disabled -Dlcms=disabled -Dlibdovi=disabled -Dunwind=disabled \
  -Dxxhash=disabled -Ddemos=false

# libplacebo is C++ and does not say so.
grep -q stdc++ "$prefix/lib/pkgconfig/libplacebo.pc" ||
  sed -i 's/^Libs: .*/& -l:libstdc++.a/' "$prefix/lib/pkgconfig/libplacebo.pc"

unpack mpv
# Its Direct3D decoding uses two functions of a file that it only builds for
# Direct3D output.
sed -i "s/^if features\['d3d11'\] or features\['egl-angle-win32'\] or .*/if win32/" "$work/src/mpv/meson.build"
grep -B1 "^    sources += files('video/out/gpu/d3d11_helpers.c')" "$work/src/mpv/meson.build" | grep -qx 'if win32'
with_meson mpv --default-library shared --auto-features disabled \
  -Dcplayer=false -Dlibmpv=true -Dbuild-date=false \
  -Dwin32-threads=enabled -Dzlib=enabled -Dwasapi=enabled \
  -Dgl=enabled -Dgl-win32=enabled -Dplain-gl=enabled -Dgl-dxinterop=enabled \
  -Dd3d-hwaccel=enabled -Dd3d9-hwaccel=enabled -Dgl-dxinterop-d3d9=enabled \
  -Dcuda-hwaccel=enabled -Dcuda-interop=enabled

$host-strip -o "$work/out/libmpv-2.dll" "$prefix/bin/libmpv-2.dll"
python3 -I "$here/notices.py" "$work" > "$work/out/libmpv-notices.txt"
(
  cd "$work/dl"
  sed 's|.*/||' "$here/sources.txt" |
    tar cf "$work/out/libmpv-source.tar" --owner=0 --group=0 --transform 's|.*\.orig\.tar|dl/&|' -T - -C "$here/.." libmpv
)
ls -l "$work/out"
