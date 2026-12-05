<p align="center">
  <img alt="PackCraft" src="src/assets/playstore.png" width="160">
</p>

<h1 align="center">PackCraft</h1>

<p align="center"><a href="README.MD">English</a> | <a href="README.uk.MD">Українська</a></p>

**PackCraft** is a fast desktop archiver for Windows with a modern interface and Rust-based compression libraries.

The interface is available in Ukrainian and English. The application can create archives, browse their contents, extract selected files or folders, test integrity, and update existing archives.

![Version](https://img.shields.io/badge/version-0.1.3-blue)
![Windows](https://img.shields.io/badge/platform-Windows-0078D4)
![Rust](https://img.shields.io/badge/Rust-1.85%2B-orange)
![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-green)

## Screenshot

<p align="center">
  <img alt="PackCraft main window" src="docs/screenshots/main.png" width="900">
</p>

## Features

- Create and browse archives in an explorer-style interface.
- 7z, ZIP, TAR, TAR.GZ, TAR.BZ2, TAR.XZ, and TAR.ZST support.
- Standalone GZIP, BZIP2, XZ, and ZSTD stream support.
- Store, Deflate, LZMA, LZMA2, PPMd, BZip2, and Zstandard compression methods.
- Store, Fast, Normal, Maximum, and Ultra compression levels.
- Multithreaded ZIP and 7z compression.
- Multi-volume archives such as `archive.7z.001`, `archive.7z.002`, and so on.
- AES-256 encryption for ZIP and 7z.
- 7z encrypted-header support.
- Preserve timestamps and file attributes.
- CRC and archive integrity testing.
- Extract individual entries or complete folder structures.
- Ask, overwrite, skip, and auto-rename conflict modes.
- Update, delete, and rename entries inside ZIP and 7z archives.
- Preview files and drag entries out of archives.
- Pause, resume, and cancel background operations.
- Keyboard shortcuts, themes, and context menus.

## Formats

| Format | Create | Read | Encryption | Multi-volume |
|---|:---:|:---:|:---:|:---:|
| 7z | Yes | Yes | AES-256 | Yes |
| ZIP | Yes | Yes | AES-256 | Yes |
| TAR | Yes | Yes | — | Yes |
| TAR.GZ | Yes | Yes | — | Yes |
| TAR.BZ2 | Yes | Yes | — | Yes |
| TAR.XZ | Yes | Yes | — | Yes |
| TAR.ZST | Yes | Yes | — | Yes |
| GZ | One file | Yes | — | Yes |
| BZ2 | One file | Yes | — | Yes |
| XZ | One file | Yes | — | Yes |
| ZST | One file | Yes | — | Yes |
| RAR | No | No | — | No |

> RAR is detected, but this build does not include the native `unrar` library. Use WinRAR or 7-Zip to extract RAR archives.

## Requirements

- Windows 10 or newer.
- Rust 1.85 or newer when building from source.
- MSVC or a compatible GNU/LLD toolchain for Windows development.

No compiler or Python installation is required when using a prebuilt executable.

## Build from Source

Clone the repository and run:

```powershell
cargo build --release
```

The executable is created at:

```text
target\release\packcraft.exe
```

Run a development build with:

```powershell
cargo run
```

## Testing

Run all unit tests:

```powershell
cargo test
```

Run strict Clippy analysis:

```powershell
cargo clippy --all-targets -- -D warnings
```

The tests cover:

- splitting and reassembling volume archives;
- ZIP, 7z, and TAR output;
- ZIP Deflate, Zstandard, and AES;
- 7z LZMA2 and encrypted volumes;
- incorrect passwords;
- filename decoding and sanitization;
- virtual directory aggregation.

## Usage

### Create an archive

1. Click **Add** or press `Alt+A`.
2. Select files and folders.
3. Choose a format, method, and compression level.
4. Optionally set a password and volume size.
5. Click **Create**.

### Update an existing archive

Open an archive and click **Add**. Files with matching archive names are replaced by the selected versions.

### Extract files

- Click **Extract** or press `Alt+E` to select a destination folder.
- Click **Extract Here** to extract into the current folder.
- Use the context menu to extract only selected entries.
- Password-protected entries prompt for a password before extraction.

### Test an archive

Open an archive and click **Test** or press `Alt+T`. The operation reads the complete content without writing extracted files.

### Keyboard Shortcuts

| Keys | Action |
|---|---|
| `Enter` | Open the selected item |
| `Backspace` | Go to the parent folder |
| `F5` | Copy or extract |
| `F6` | Move |
| `F2` | Rename |
| `F7` | Create a folder |
| `Delete` | Move selected items to Recycle Bin |
| `Alt+Enter` | Properties |
| `Ctrl+A` | Select all |
| `Alt+A` | Add to archive |
| `Alt+E` | Extract |
| `Alt+T` | Test |

## Architecture

```text
src/
├── main.rs          Entry point and window setup
├── i18n.rs          Ukrainian and English localization
├── core/
│   ├── mod.rs       Shared format types and archive wrappers
│   ├── ops.rs       Create, extract, test, and update operations
│   ├── names.rs     Filename decoding and sanitization
│   ├── volume.rs    Multi-volume archive read/write support
│   ├── zip_fmt.rs   ZIP implementation
│   ├── sevenz_fmt.rs 7z implementation
│   └── tar_fmt.rs   TAR and stream format implementation
├── fs/
│   ├── ops.rs       Copy, move, and delete operations
│   └── vfs.rs       Virtual archive directory structure
├── ui/
│   ├── mod.rs       Main window and task coordination
│   ├── dialogs.rs   Create, extract, and settings dialogs
│   └── drag_out.rs  Windows drag-out integration
└── worker/
    └── mod.rs       Threads, progress, pause, and cancellation
```

## Main Technologies

- [Rust](https://www.rust-lang.org/) — implementation language.
- [egui](https://github.com/emilk/egui) and [eframe](https://docs.rs/eframe/) — graphical interface.
- [Rayon](https://github.com/rayon-rs/rayon) — parallel ZIP processing.
- [sevenz-rust2](https://crates.io/crates/sevenz-rust2) — 7z reading and writing.
- [zip](https://crates.io/crates/zip) — ZIP reading and writing.
- [tar](https://crates.io/crates/tar), [flate2](https://crates.io/crates/flate2), [bzip2](https://crates.io/crates/bzip2), [lzma-rust2](https://crates.io/crates/lzma-rust2), and [zstd](https://crates.io/crates/zstd) — TAR and stream formats.
- [rfd](https://crates.io/crates/rfd) — native file dialogs.
- [trash](https://crates.io/crates/trash) — Windows Recycle Bin integration.

## File Handling and Safety

- Archive paths are normalized to `/` separators.
- `..`, absolute paths, drive prefixes, and control characters are not added to output paths.
- Existing destination files can be overwritten, skipped, or automatically renamed.
- Temporary multi-volume files are written separately before moving to final names.
- Preview files are stored in the system temporary directory.

## Current Limitations

- RAR is detected but is not read in the current build.
- Multi-volume archive modification is not supported.
- GZ, BZ2, XZ, and ZST compress only one file.
- Some compression methods may not be interchangeable between archive tools.
- CP866, Windows-1251, and CP437 are available for legacy filenames.
- The GUI is primarily validated on Windows.

## Roadmap

- RAR support through an optional native library.
- Atomic commit and rollback for modified multi-volume archives.
- Extraction limits for protection against ZIP bombs.
- Reserved Windows filename validation.
- Free disk-space checks before operations.
- Automated graphical interface smoke tests.
- CI builds and automated releases.
- Installer and portable package.
- Additional interface languages.

## Contributing

1. Create a branch from the current version.
2. Follow Rust edition 2024 conventions.
3. Add focused unit tests for changed modules.
4. Before submitting changes, run:

```powershell
cargo fmt --check
cargo test
cargo clippy --all-targets -- -D warnings
```

## License

PackCraft is dual-licensed under either of:

- [MIT license](LICENSE-MIT)
- [Apache License, Version 2.0](LICENSE-APACHE)

at your option.

## Project

PackCraft is a Windows desktop archiver implemented with the Rust ecosystem.
