# Building, packaging and releasing

- [Building](#building)
- [What the binaries need](#what-the-binaries-need)
- [What CI does](#what-ci-does)
- [Trying a commit](#trying-a-commit)
- [Publishing a release](#publishing-a-release)
- [Third-party notices](#third-party-notices)
- [Moving to newer pins](#moving-to-newer-pins)

How the code itself fits together is in [ARCHITECTURE.md](../ARCHITECTURE.md).

## Building

You need Rust 1.98 or newer. To build on Windows you also need
[NASM](https://nasm.us), for the AV1 decoder's assembly.

```
cargo build --release          # target/release/instant-slideshow
cargo test                     # unit tests
cargo clippy --all-targets     # lints
```

CI also runs `cargo fmt --check`, and treats every lint as an error
(`cargo clippy --all-targets -- -D warnings`), so run both before you send a
change.

The program finds libmpv when it plays its first video. On Linux, install it as
[the guide](USAGE.md#installing) says. On Windows, put the `libmpv-2.dll` and
`vulkan-1.dll` from a release next to the exe you built.

## What the binaries need

On Linux the binary links only against libc. X11 or Wayland, OpenGL and libmpv
are loaded at run time, so one build runs on any desktop. CI builds it on Ubuntu
22.04, as an older glibc runs on more distributions.

The Windows exe has the C runtime built in (see `.cargo/config.toml`), so it
needs no Visual C++ Redistributable. `build.rs` gives it its icon
(`assets/icon.ico`) with the Windows SDK's `rc.exe`; when cross-building with
MinGW, `windres` does that.

## What CI does

Every push runs the tests on Windows and Linux in GitHub Actions and builds two
packages (a pull request gets the tests only):

- **the Windows zip**, with libmpv from
  [mpv-winbuild-cmake](https://github.com/shinchiro/mpv-winbuild-cmake), and the
  [Vulkan loader](https://github.com/KhronosGroup/Vulkan-Loader) it needs, built
  from source;
- **the Linux tarball**.

Each holds `packaging/README.txt`, a short plain-text version of the README, as
the README itself needs its pictures and guides beside it.

CI then runs the zip's program on a Windows machine, with Mesa's software OpenGL
standing in for a graphics card:

- a picture and a video must each reach their first frame;
- a short video must keep playing round;
- 30 s of fast stepping through videos of several sizes must leave memory level;
- a second launch must hand its file to the first one's window.

It is all in [`.github/workflows/ci.yml`](../.github/workflows/ci.yml).

## Trying a commit

Open the commit's run on the Actions tab and download
`instant-slideshow-windows-x86_64` from the **Artifacts** section at the bottom
of the run's page: a zip of the program's folder. The Linux one,
`instant-slideshow-linux-x86_64`, holds the tarball, which keeps the program
executable.

## Publishing a release

Push a tag such as `v2.0.0`. Once the tests pass, both packages are attached to a
GitHub release, which starts without notes: add them on its page.

## Third-party notices

Both packages hold `THIRD-PARTY-NOTICES.txt`: the licences of the Rust
crates and fonts built into the program, which
[cargo-about](https://github.com/EmbarkStudios/cargo-about) gathers as
`packaging/about.toml` and `packaging/about.hbs` say, then those that
cargo-about does not see (`packaging/program-notices.txt`): the Rust
standard library's, and the notices in rav1d's files, such as its
`x86inc.asm`'s. In the Windows zip,
those of the two libraries next to the exe come first
(`packaging/windows-notices.txt`): `libmpv-2.dll`, with where its
corresponding source is and the licences of its parts, which do not all
fit together (FFmpeg's GPL-3.0-or-later, OpenSSL's Apache-2.0 and a
GPL-2.0-only file of ZVBI's among them), and `vulkan-1.dll`, the Khronos
Vulkan loader, under Apache-2.0. Then come, from
`packaging/libmpv-licenses/`, a section for each library built into
`libmpv-2.dll`, with its source, commit, licence and copyright notices,
those of its files with other holders or terms, and the long licence
texts (GPL-2.0, LGPL, Apache-2.0, MPL-2.0) that the sections refer to.

## Moving to newer pins

The two libraries in the Windows zip, libmpv and the Vulkan loader, are
pinned in `.github/workflows/ci.yml`, and the Windows build fails if
`packaging/windows-notices.txt` does not name the pin, or
`packaging/libmpv-licenses/RELEASE` the libmpv file. To move to another:

- **libmpv:** mpv-winbuild-cmake keeps only its latest 30 releases (about
  two months), so a pin that old no longer downloads and the Windows build
  says so. Pick a release and set `MPV_RELEASE`, `MPV_ASSET` (its
  `mpv-dev-x86_64-….7z`) and `MPV_SHA256` (that file's `sha256sum`). In the
  notices, change the release, the file, the commit of the release's tag
  (`git ls-remote https://github.com/shinchiro/mpv-winbuild-cmake
  refs/tags/RELEASE`), and the mpv and FFmpeg versions (`strings
  libmpv-2.dll | grep -E '^(mpv v|N-[0-9]+-g)'`). The build checks that
  `libmpv-2.dll` still imports nothing but Windows' own DLLs and
  `vulkan-1.dll`. Then redo `packaging/libmpv-licenses/` for the new
  build, and only then put the file's name in its `RELEASE`. The recipe
  builds most libraries from the head of their branch, so most sections
  change with every release. Diff the recipe's `packages/*.cmake` between
  the two releases' commits for libraries added or dropped. For each
  library, take the newest commit before the release's date (and check it
  against the library's version in `strings libmpv-2.dll`, where it has
  one), run `git diff OLD NEW -- FILES` on the files its section quotes,
  and carry over what changed and the new commit. Then look through the
  headers of the files the new build compiles that the section does not
  quote yet (`licensecheck -r --copyright`), for notices of other holders
  or under other licences. subrandr's crates come from its `Cargo.lock`,
  and the Rust standard library's commit is in the DLL's `/rustc/…` paths.
- **Vulkan loader:** set `VULKAN_LOADER_TAG` and `VULKAN_LOADER_COMMIT`
  (the tag's commit), and change both in the notices.
- **rav1d:** its notices in `packaging/program-notices.txt` are for the
  commit that `Cargo.toml` pins, and the notices job fails if they name
  another. Redo them from the new commit's `src/ext/x86/x86inc.asm`,
  `src/rust_api.rs` and the `src/x86/*.asm` its `build.rs` assembles.
- **Rust:** CI builds with the stable Rust of the day, whose standard
  library texts change little. Those in `packaging/program-notices.txt`
  are from the release they name: compare its files and its
  `library/Cargo.lock` with a newer release's now and then.
- **Crates:** a crate under a licence that `packaging/about.toml` does not
  accept stops the build until it is looked at, and so does one whose
  licence file there no longer has the checksum given.
