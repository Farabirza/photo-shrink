# Photo Shrink

A fast Windows desktop app for shrinking photos in bulk. Point it at a folder (for example a removable hard disk full of photos), pick your settings, and it converts every image while showing live progress.

Written in Rust with [egui](https://github.com/emilk/egui). The conversion engine is a separate library crate so it can be reused for an Android version later.

## Features

- **Pick the input formats**: JPG, PNG, WebP, BMP, TIFF, with an option to include subfolders
- **Choose the output format**: JPG (mozjpeg), WebP, AVIF or PNG, with a quality slider
- **Max width and height**: scales images down to fit while keeping their proportions, and never enlarges
- **Metadata**: keep EXIF (date taken, camera, GPS) or wipe it. Rotation is applied to the pixels either way, so photos never end up sideways
- **Output**: write to a new folder that mirrors the source structure, or replace the originals
- **Safety first**:
  - Every new file is decoded and checked before an original is touched
  - Files are written to a temp file and then renamed, so an unplugged drive never leaves a half-written photo
  - If the result isn't smaller, the original is kept
  - Original file dates are preserved
  - Name clashes (`photo.jpg` and `photo.png` → JPG) are resolved automatically
- **Resumable**: rerunning on the same folder skips files that are already done
- **Dry run**: converts a sample in memory, writes nothing, and estimates the total space you'll save
- **Progress**: overall progress, one bar per file being processed, space saved, time left, pause and cancel

## Building

Requirements:

- [Rust](https://rustup.rs) (stable, MSVC toolchain)
- Visual Studio C++ Build Tools
- [NASM](https://www.nasm.us), needed by the SIMD-optimized JPEG and AVIF encoders. Put it on `PATH` or set the `NASM` environment variable to `nasm.exe`'s full path (for example in `.cargo/config.toml` under `[env]`).

```powershell
cargo build --release -p photo-shrink
```

The app is built to `target\release\photo-shrink.exe`.

## Usage

Run the app, choose or drop a folder, then press **Dry run** or **Start**.

From the command line:

```powershell
photo-shrink.exe "E:\Photos"            # preselect a folder
photo-shrink.exe "E:\Photos" --start    # start right away (new folder, nothing overwritten)
```

## Project layout

| Path | What it is |
|---|---|
| `core/` | Conversion engine: scanning, decode, resize, encode, metadata, verification |
| `desktop/` | egui desktop app |
| `core/examples/` | `make_samples` (generates test images) and `smoke` (headless test runner) |

## Known limitations

- AVIF encoding is slow (about 20–30 s per large photo), and AVIF output doesn't keep EXIF
- AVIF and HEIC files can't be used as input yet
