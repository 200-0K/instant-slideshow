# Contributing

Thanks for your interest. These all help:

- **Bug reports.** [Open an issue](https://github.com/200-0K/instant-slideshow/issues/new/choose).
  If a file won't open, attach it if you can.
- **Ideas.** Open an issue and say what you were trying to do. Please ask before
  you write anything big.
- **Packages** for winget, Scoop, the AUR or Flathub, and fixes.

## Before you send code

```
cargo fmt
cargo clippy --all-targets -- -D warnings
cargo test
```

CI runs the same on Windows and Linux. [docs/BUILDING.md](../docs/BUILDING.md)
says what you need to build, and [ARCHITECTURE.md](../ARCHITECTURE.md) has a
short recipe for the usual changes: a new format, order, key or setting.

Two rules shape most decisions here:

1. **Nothing waits for the whole folder**, and nothing blocks the window.
2. **Memory stays bounded**, whatever the folder holds.

If a change makes something faster or slower, [BENCHMARKS.md](../BENCHMARKS.md)
shows how to measure it.

Contributions are under the project's licence, GPL-3.0-or-later.
