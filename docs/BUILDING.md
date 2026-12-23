# Building, packaging and releasing

- [Building](#building)
- [On a Mac](#on-a-mac)
- [What the binaries need](#what-the-binaries-need)
- [What CI does](#what-ci-does)
- [Trying a commit](#trying-a-commit)
- [Publishing a release](#publishing-a-release)
- [Putting a version on winget](#putting-a-version-on-winget)
- [Third-party notices](#third-party-notices)
- [Moving to newer versions](#moving-to-newer-versions)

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
[the guide](USAGE.md#installing) says. On Windows, put the `libmpv-2.dll` from a
release next to the exe you built.

## On a Mac

There is no package for macOS, and CI does not test there, but the program builds
with the same `cargo build --release`. It was last tried in December 2026, on macOS
26 (Apple silicon) and macOS 15 (Intel), where it opened and showed pictures.

- **Videos** need `brew install mpv`. They played on Apple silicon. Homebrew has no
  ready-made mpv for Intel, and building one there takes well over half an hour.
- **On Intel**, install [NASM](https://nasm.us) first (`brew install nasm`).
- **Not there yet:** undoing a delete (take the file out of the Trash instead), and
  keeping the display on while a slideshow plays.
- **Not tried yet:** deleting files, and a Mac with its own graphics chip in use
  (GitHub's Macs draw in software).

One unit test, `handed_over_paths_match_as_sessions_do`, fails there: it expects
file names that differ only in letter case to be different files.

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

- **the Windows zip**, with a libmpv built from source by
  [`packaging/libmpv/build.sh`](../packaging/libmpv/build.sh), which has only
  what the app needs. CI keeps the result until something in that folder changes;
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

A new version is published by itself when it reaches `master`:

1. Raise `version` in `Cargo.toml`, and run `cargo check` so `Cargo.lock` follows.
2. Say what is new in `CHANGELOG.md`, under a heading of only the version, such as
   `## 2.2.0`. CI fails without it.
3. Merge to `master`.

Once the tests pass and the packages are built, CI makes the tag and the GitHub
release (`packaging/release.sh`): your notes, how to download, both packages, and
the source of the zip's libmpv (`libmpv-source.tar`). Nothing asks again, so merge
a new version only when it may go out. A merge that leaves the version alone
publishes nothing.

By hand works too: publish a release with the tag `v2.2.0` on GitHub's page, or push
the tag, and CI adds the files.

The app in people's hands updates itself from that release (`src/update.rs`), so:

- The tag must be `v` and three numbers, and `Cargo.toml` must have the same
  version: an update that says another version than its release is refused.
- The packages must keep their names, the one folder in them, and the program's name
  in it. `README.txt` must go on beginning with `INSTANT SLIDESHOW`, which is how an
  update knows the app's own folder.
- `instant-slideshow --version` must print the version last and exit without a
  window.
- A release that is a draft or marked as a pre-release is offered to nobody, and
  neither is one whose package is still being built.

To take a bad release back, delete it or mark it as a pre-release: the app then
offers the one before it to those who are on an older one. Whoever has it already
needs a release with a higher number.

## Putting a version on winget

[winget](https://learn.microsoft.com/windows/package-manager/) installs programs on
Windows with one command. It knows a program by three small files in Microsoft's
public list, and each version needs its own. Once a version is published:

1. `packaging/winget.sh 2.2.0 out` writes them to `out/2.2.0`.
2. On Windows, get Microsoft's tool with `winget install Microsoft.WingetCreate`, and
   run `wingetcreate submit out\2.2.0`. It asks you to sign in to GitHub and opens the
   pull request in your name. Microsoft's checks and a reviewer do the rest.

To try the files first, run `winget settings --enable LocalManifestFiles` as an
administrator, then `winget install --manifest out\2.2.0`.

They were tried on Windows with winget 1.11, as an administrator and as an ordinary
user. What to know before changing them:

- Without `ArchiveBinariesDependOnPath`, winget starts the program through a link in
  another folder. It then finds no `libmpv-2.dll`, and videos do not play.
- With it, installing over an older version takes the program's folder off the `PATH`,
  and the command is gone. `UpgradeBehavior: uninstallPrevious` avoids that.
- The app's own Update button works in a winget installation too. winget goes on
  showing the version it installed, and still updates and removes the program.
- There is no Start menu entry: winget makes none for a program in a zip.

## Third-party notices

Both packages hold `THIRD-PARTY-NOTICES.txt`: the licences of the Rust
crates and fonts built into the program, which
[cargo-about](https://github.com/EmbarkStudios/cargo-about) gathers as
`packaging/about.toml` and `packaging/about.hbs` say, then those that
cargo-about does not see (`packaging/program-notices.txt`): the Rust
standard library's, and the notices in rav1d's files, such as its
`x86inc.asm`'s.

In the Windows zip, those of `libmpv-2.dll` come first: what it is and where its
source is (`packaging/windows-notices.txt`), then a section for each library in
it. `packaging/libmpv/notices.py` writes those as the DLL is built, from the
licence files of the sources and the notices in every file that was compiled.

## Moving to newer versions

- **libmpv:** `packaging/libmpv/sources.txt` lists the archives it is built from,
  by SHA-256, SHA-1 and path. They are Debian's copies of the released sources:
  the mirror has current versions, and
  [snapshot.debian.org](https://snapshot.debian.org) has every version there ever
  was, by SHA-1. Change the lines, run `packaging/libmpv/build.sh` on Ubuntu 24.04
  and put the new mpv and FFmpeg versions in `packaging/windows-notices.txt`. For
  a library that is new, add a line to `LIBRARIES` in `notices.py`, and check that
  its licence fits the GPL's version 3.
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
