# LocalConvert

**100% offline, native local document converter** built with Rust and Tauri v2. Every file stays on your machine — no uploads, no accounts, no telemetry, and no network access required.

## Download for Windows (`.exe`)

**[Download the latest Windows release](https://github.com/Knickss/localconvert/releases/latest)**

Each release includes:
- **`LocalConvert_0.1.0_x64-setup.exe`** — Standard Windows NSIS installer (per-user install, no administrator rights required).
- **`localconvert.exe`** — Standalone portable executable.
- **`SHA256SUMS.txt`** — SHA-256 checksums for verifying download integrity.

To verify your download on Windows PowerShell:

```powershell
Get-FileHash -Algorithm SHA256 .\LocalConvert_0.1.0_x64-setup.exe
Get-Content .\SHA256SUMS.txt
```

## Offline Privacy & Architecture Highlights

- **Strictly offline:** Network permissions are omitted from the Tauri capability boundary, and the WebView enforces a locked-down CSP with zero telemetry, analytics, or cloud fallbacks.
- **Native Rust performance:** Multi-core parallel batch conversion queue with live progress streaming, cooperative cancellation, and Zero-Byte IPC (only file paths, job metadata, and progress events cross the JS ↔ Rust bridge — never raw file bytes).
- **Safe file handling:** Original source files are never mutated or overwritten. Output filename collisions are automatically disambiguated (`report (1).pdf`), writes are committed atomically via temp file + rename, and temporary staging directories are automatically purged on completion, error, or cancellation.
- **Zero heavyweight external dependencies:** Built with pure-Rust converters and embedded Typst PDF typesetting using bundled metric-compatible offline fonts — no LibreOffice, TeX Live, or Pandoc installation needed.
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

See [`docs/VISION.md`](docs/VISION.md) for the broader roadmap, including **Images**, **Audio**, and **Video** converters, an offline **PDF utility suite** (merge, split, reorder, true redaction, compression), **privacy & verification tools** (metadata scrubber, file encryption, shredder, checksum verifier, QR generator), and native **Android (`.apk` / `.aab`)** builds.

## License

MIT
