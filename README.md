# LocalConvert

**100% offline, native local document and image converter** built with Rust and Tauri v2. Every file stays on your machine — no uploads, no accounts, no telemetry, and no network access required.

## Download for Windows (`.exe`)

**[Download the latest Windows release](https://github.com/Knickss/localconvert/releases/latest)**

Each release includes:
- **`LocalConvert_0.2.0_x64-setup.exe`** — Standard Windows NSIS installer (per-user install, no administrator rights required).
- **`localconvert.exe`** — Standalone portable executable.
- **`SHA256SUMS.txt`** — SHA-256 checksums for verifying download integrity.

To verify your download on Windows PowerShell:

```powershell
Get-FileHash -Algorithm SHA256 .\LocalConvert_0.2.0_x64-setup.exe
Get-Content .\SHA256SUMS.txt
```

## Offline Privacy & Architecture Highlights

- **Strictly offline:** Network permissions are omitted from the Tauri capability boundary, and the WebView enforces a locked-down CSP with zero telemetry, analytics, or cloud fallbacks.
- **Native Rust performance:** Multi-core parallel batch conversion queue with live progress streaming, cooperative cancellation, and Zero-Byte IPC (only file paths, job metadata, and progress events cross the JS ↔ Rust bridge — never raw file bytes).
- **Safe file handling:** Original source files are never mutated or overwritten. Output filename collisions are automatically disambiguated (`report (1).pdf`, `photo (1).jpg`), writes are committed atomically via temp file + rename, and temporary staging directories are automatically purged on completion, error, or cancellation.
- **Privacy-first image handling:** EXIF orientation is baked into canonical upright pixels before re-encoding, and EXIF/GPS metadata is stripped by default so portrait photos never rotate sideways and private camera/location tags are removed.
- **Zero heavyweight external dependencies:** Built with pure-Rust document and image converters, embedded Typst PDF typesetting, and offline SVG rasterization using bundled metric-compatible fonts — no LibreOffice, TeX Live, Pandoc, ImageMagick, or `libwebp` installation needed.
- **Android-ready core:** All portable conversion logic lives in `crates/toolkit-core` (zero `tauri` or Win32 dependencies) and is continuously checked against `aarch64-linux-android`.

## Supported Document Formats (v0.1 — 12 Formats, 88 Conversion Pairs)

### Core Two-Way Formats (Input ↔ Output)

| Format | Name | Notes |
| :--- | :--- | :--- |
| **`PDF`** | Portable Document Format | Print-ready export via Typst + bundled fonts; text, layout, table, and image reconstruction on import |
| **`DOCX`** | Microsoft Word Open XML | Paragraphs, headings, run styles, lists, tables, hyperlinks, and embedded images |
| **`ODT`** | OpenDocument Text | Standards-compliant ODF ZIP container (`mimetype` stored uncompressed) |
| **`RTF`** | Rich Text Format | RTF 1.9 reader/writer with Unicode and legacy codepage decoding |
| **`HTML`** | HyperText Markup Language | Semantic HTML5 output with embedded data-URI images and print-friendly CSS |
| **`MD`** | Markdown | CommonMark + GFM tables, lists, fenced code blocks, math, and images |
| **`TXT`** | Plain Text | Encoding detection (`UTF-8`, `UTF-16LE/BE`, `Windows-1252` fallback) |
| **`TEX`** | LaTeX Source | Structural parser/emitter with math transpilation via `mitex` for PDF export |

### Input-Only Rescue Formats (Input → Core Output)

Accepted as input files to rescue legacy, macro-enabled, or Apple attachments into safe core formats — never shown in **Convert to** target dropdowns.

| Format | Name | Rescue Behavior |
| :--- | :--- | :--- |
| **`DOC`** | Word 97–2003 Binary | Pure-Rust OLE2/FIB piece-table text and basic formatting extraction |
| **`DOCM`** | Word Macro-Enabled Open XML | Converts via the OpenXML reader while stripping `vbaProject.bin` and macro relationships |
| **`DOTX`** | Word Open XML Template | Converts templates into standard editable or print-ready documents |
| **`PAGES`** | Apple Pages Document | Uses embedded `QuickLook/Preview.pdf` fast path for `PAGES → PDF`, and `.iwa`/Snappy extraction for editable outputs |

## Supported Image Formats (v0.2 — 10 Formats, 72 Conversion Pairs)

### Core Two-Way Formats (Input ↔ Output)

| Format | Name | Notes |
| :--- | :--- | :--- |
| **`PNG`** | Portable Network Graphics | Lossless 8/16-bit RGB/RGBA/Grayscale with full alpha transparency |
| **`JPG`** | JPEG Image | Configurable quality (`1–100`, default `85`); composites alpha onto background fill (`#FFFFFF` default) |
| **`WEBP`** | WebP Image | Lossy + lossless decode; pure-Rust lossless RGB/RGBA encode |
| **`AVIF`** | AV1 Image File Format | Pure-Rust AV1 encode/decode with quality tuning (`1–100`) and alpha support |
| **`GIF`** | Graphics Interchange Format | 256-color quantized output with transparency; imports static or first composited animated frame |
| **`BMP`** | Bitmap Image | Uncompressed 24-bit RGB / 32-bit RGBA OS bitmap |
| **`TIFF`** | Tagged Image File Format | Lossless RGB/RGBA/Grayscale raster container |
| **`ICO`** | Windows / Web Icon | Decodes highest-resolution directory entry; exports multi-size (`16`, `32`, `48`, `256` px) or single `256px` icons |

### Input-Only Rescue & Vector Formats (Input → Core Output)

Accepted as input files to rescue Apple photos or rasterize vector graphics into core formats — never shown in **Convert to** target dropdowns.

| Format | Name | Notes |
| :--- | :--- | :--- |
| **`HEIC`** | High Efficiency Image Container | Pure-Rust rescue for `.heic` / `.heif` photos into `JPG`, `PNG`, `WEBP`, `AVIF`, and more |
| **`SVG`** | Scalable Vector Graphics | Offline `.svg` / `.svgz` vector rasterization using bundled fonts (external URLs and local file hrefs blocked) |

### Built-in Image Options

- **Quality (`1–100`):** Presets (`95`, `85`, `75`, `60`) or custom numeric value for `JPG` and `AVIF` outputs.
- **Resize:** Keep `Original size`, `Fit within W × H` (preserving aspect ratio with optional *"Don't enlarge"*), or `Scale (%)` (`25%`, `50%`, `75%`). Vector `SVG` inputs rasterize directly at the target resolution for sharp output.
- **Icon presets:** Export multi-size (`16–256px`) or single `256px` `.ico` files from any source dimension.
- **Background fill:** Composite transparent inputs onto `White (#FFFFFF)` or `Black (#000000)` when targeting opaque `JPG` / `BMP`.
- **Orientation & privacy:** Automatic EXIF `Orientation` (`1–8`) normalization plus **Strip EXIF & GPS metadata** enabled by default.

## Building from Source

### Prerequisites

- **Node.js** 20+ (and npm)
- **Rust** stable toolchain (`rustup`)
- **Windows:** Visual Studio Build Tools with the C++ desktop development workload (and WebView2, preinstalled on Windows 10/11)

### Commands

```bash
# Install frontend dependencies
npm install

# Launch development desktop app
npm run tauri dev

# Build production Windows executable & NSIS installer
npm run tauri build

# Run Rust tests across the workspace
cargo test --workspace

# Check Android portability of the core library
cargo check --package toolkit-core --target aarch64-linux-android
```

## Roadmap

See [`docs/VISION.md`](docs/VISION.md) for the broader roadmap, including **Audio** and **Video** converters, an offline **PDF utility suite** (merge, split, reorder, true redaction, compression), **privacy & verification tools** (metadata scrubber, file encryption, shredder, checksum verifier, QR generator), and native **Android (`.apk` / `.aab`)** builds. *(Document and Image converters are shipped in v0.2.)*

## License

MIT
