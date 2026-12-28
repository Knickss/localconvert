# LocalConvert

**100% offline, native local document, image, audio, and video converter** built with Rust and Tauri v2. Every file stays on your machine — no uploads, no accounts, no telemetry, and no network access required.

## Download for Windows (`.exe`)

**[Download the latest Windows release](https://github.com/Knickss/localconvert/releases/latest)**

Each release includes:
- **`LocalConvert_0.4.0_x64-setup.exe`** — Standard Windows NSIS installer (per-user install, no administrator rights required).
- **`localconvert.exe`** — Standalone portable executable.
- **`SHA256SUMS.txt`** — SHA-256 checksums for verifying download integrity.

To verify your download on Windows PowerShell:

```powershell
Get-FileHash -Algorithm SHA256 .\LocalConvert_0.4.0_x64-setup.exe
Get-Content .\SHA256SUMS.txt
```

## Offline Privacy & Architecture Highlights

- **Strictly offline:** Network permissions are omitted from the Tauri capability boundary, and the WebView enforces a locked-down CSP with zero telemetry, analytics, or cloud fallbacks.
- **Native Rust performance:** Multi-core parallel batch conversion queue with live progress streaming, cooperative cancellation, bounded video encoder concurrency, bounded $O(1)$-memory streaming audio and video processing, and Zero-Byte IPC (only file paths, job metadata, and progress events cross the JS ↔ Rust bridge — never raw file bytes).
- **Safe file handling:** Original source files are never mutated or overwritten. Output filename collisions are automatically disambiguated (`report (1).pdf`, `photo (1).jpg`, `recording (1).mp3`, `clip (1).mp4`), writes are committed atomically via temp file + rename, and temporary staging directories are automatically purged on completion, error, or cancellation.
- **Privacy-first image, audio & video handling:** EXIF orientation and mobile video rotation matrices are baked into canonical upright pixels before re-encoding, EXIF/GPS metadata is stripped by default from images, ID3/Vorbis/MP4 metadata tags and album art are stripped by default from audio outputs, and GPS/location, device, timestamp, and container tags are stripped by default from video outputs.
- **Zero heavyweight external dependencies:** Built with pure-Rust document, image, audio, and video converters (including smart lossless packet remuxing and full frame transcoding), embedded Typst PDF typesetting, and offline SVG rasterization using bundled metric-compatible fonts — no LibreOffice, TeX Live, Pandoc, ImageMagick, `libwebp`, or FFmpeg installation needed.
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

## Supported Audio Formats (v0.3 — 12 Formats, 88 Conversion Pairs)

### Core Two-Way Formats (Input ↔ Output)

| Format | Name | Notes |
| :--- | :--- | :--- |
| **`MP3`** | MPEG Audio Layer III | Pure-Rust MPEG-1/2/2.5 decode and CBR/VBR encode (`64–320 kbps`) with LAME Info/Xing seek header |
| **`WAV`** | Waveform Audio File Format | Uncompressed RIFF WAVE (`16-bit`, `24-bit`, or `32-bit Float` PCM); decodes PCM, float, and ADPCM |
| **`FLAC`** | Free Lossless Audio Codec | Lossless compression (`16-bit` / `24-bit`) with `STREAMINFO` sample count and PCM MD5 verification |
| **`M4A`** | MPEG-4 Audio Container | Decodes `AAC-LC`, `HE-AAC v1/v2`, `ALAC`, and `Opus`; encodes fast-start (`moov`-before-`mdat`) `AAC-LC` `.m4a` |
| **`AAC`** | Advanced Audio Coding (ADTS) | Decodes `AAC-LC` and `HE-AAC v1/v2` ADTS streams; encodes streamable ADTS `.aac` |
| **`OGG`** | Ogg Vorbis Audio | Streaming Ogg Vorbis decode/encode (`64–320 kbps`); rescues misnamed Ogg Opus/FLAC `.ogg` files |
| **`OPUS`** | Ogg Opus Audio | RFC 6716 / 7845 (`24–256 kbps` mono / `320 kbps` stereo) at `48 kHz` with transparent resampling |
| **`AIFF`** | Audio Interchange File Format | Big-endian uncompressed PCM (`16-bit` / `24-bit`); decodes `AIFF` and `AIFC` variants |

### Input-Only Audio-Extraction Formats (Input → Core Output)

Accepted as input files to extract and transcode audio tracks directly with zero video-frame decoding — never shown in **Convert to** target dropdowns.

| Format | Name | Extraction Behavior |
| :--- | :--- | :--- |
| **`MP4`** | MPEG-4 Video (Audio Extract) | Demuxes and transcodes `AAC`, `ALAC`, `MP3`, `Opus`, `FLAC`, or `PCM` audio tracks from `.mp4` / `.m4v` |
| **`MOV`** | Apple QuickTime Video (Audio Extract) | Extracts `AAC`, `ALAC`, or `Linear PCM` audio tracks from iPhone, iPad, and macOS `.mov` / `.qt` recordings |
| **`MKV`** | Matroska Container (Audio Extract) | Extracts `Opus`, `AAC`, `Vorbis`, `FLAC`, `MP3`, or `PCM` audio tracks from `.mkv` / `.mka` recordings |
| **`WEBM`** | WebM Media Container (Audio Extract) | Extracts `Opus` or `Vorbis` audio tracks from `.webm` recordings and browser clips |

### Built-in Audio Options

- **Bitrate (`64–320 kbps`):** Presets (`64`, `128`, `192` default, `256`, `320 kbps`) for lossy `MP3`, `M4A`, `AAC`, `OGG`, and `OPUS` outputs (with automatic encoder-range negotiation).
- **Sample rate:** Keep `Original` or resample to `48 kHz`, `44.1 kHz`, `24 kHz`, or `16 kHz` via pure-Rust `rubato` streaming DSP (automatically negotiates legal codec rates such as `48 kHz` for `OPUS` and MPEG-1 rates for `MP3`).
- **Channels:** Keep `Original`, convert to `Stereo (2.0)`, or downmix to `Mono (1.0)` with clipping-safe ITU-R BS.775 surround (`5.1` / `7.1`) fold-down.
- **Bit depth:** Export `16-bit`, `24-bit`, or `32-bit Float` (`WAV`) for lossless `WAV`, `FLAC`, and `AIFF` targets.
- **Privacy:** **Strip ID3 & metadata tags** is enabled by default, removing ID3v1/v2 tags, Vorbis comments, album art, and identifying MP4/iTunes atoms.

## Supported Video Formats (v0.4 — 9 Formats, 48 Conversion Pairs)

### Core Two-Way Formats (Input ↔ Output)

| Format | Name | Notes |
| :--- | :--- | :--- |
| **`MP4`** | MPEG-4 Video Container | Fast-start (`moov`-before-`mdat`) `H.264` + `AAC-LC` output (or lossless stream copy); decodes `H.264`, `HEVC`, `VP9`, `AV1`, and `MJPEG` |
| **`MKV`** | Matroska Multimedia Container | Indexed EBML (`SeekHead` + `Cues`) carrying `H.264` or `VP9` + `Opus`/`AAC` (with lossless remux from compatible sources) |
| **`WEBM`** | WebM Open Web Media | Royalty-free HTML5 web container encoding indexed `VP9` + `48 kHz` `Opus`; decodes `VP8`, `VP9`, and `AV1` + `Opus`/`Vorbis` |
| **`MOV`** | Apple QuickTime Movie | Fast-start QuickTime (`qt  `) encoding `H.264` + `AAC-LC` or `Linear PCM`; decodes `H.264`, `HEVC`, `MJPEG`, `VP9`, and `AV1` with automatic `tkhd` rotation normalization |
| **`AVI`** | Audio Video Interleave | Indexed `RIFF....AVI ` (`idx1`) encoding `MJPEG` + `16-bit PCM`; decodes `MJPG`, `H.264`, `VP8`, `VP9`, and raw `DIB` frames |
| **`GIF`** | Animated GIF (`GIF89a`) | Two-way animation: exports `NeuQuant` dithered, dirty-rect optimized animated GIFs (`10–24 fps` / custom FPS, loop toggle), and converts animated `.gif` clips into compact silent `MP4` / `WEBM` / `MKV` / `MOV` / `AVI` |

### Input-Only Rescue Formats (Input → Core Output)

Accepted as input files to rescue broadcast, streaming, camcorder, and legacy mobile captures into modern containers — never shown in **Convert to** target dropdowns.

| Format | Name | Rescue Behavior |
| :--- | :--- | :--- |
| **`TS`** | MPEG Transport Stream / AVCHD | Rescues `188`/`192`-byte `.ts` / `.mts` / `.m2ts` recordings (`H.264`/`HEVC` + `AAC`/`MP3`) with lossless remux for `H.264 + AAC` |
| **`FLV`** | Flash Video / RTMP Recording | Rescues archived `.flv` / `.f4v` stream dumps (`H.264` + `AAC`/`MP3`/`PCM` and Enhanced-RTMP `HEVC`/`VP9`/`AV1`) |
| **`3GP`** | 3GPP Mobile Video | Rescues legacy mobile and dashcam `.3gp` / `.3g2` captures (`H.264`/`HEVC`/`MJPEG` + `AAC`) |

### Built-in Video Options

- **Quality / Mode:** `Smart · Auto Remux` (zero-loss packet stream copy when codec, geometry, rotation, and trim permit), `High Quality`, `Balanced`, or `Compact · Smaller File`.
- **Resolution:** Keep `Original` or downscale within `1080p`, `720p`, `480p`, or `360p` (aspect-ratio preserving, portrait-aware, never enlarging smaller sources, and even-dimension aligned for `YUV 4:2:0`).
- **Frame rate:** Keep `Original` (automatically capped at `15 fps` for `GIF` exports unless overridden) or select `60`, `30`, `24`, `15`, or `10 fps`.
- **Sample-accurate trim:** Optional `Start` and `End` timestamps (`MM:SS`, `HH:MM:SS`, or seconds) for cutting clips with synchronized A/V output.
- **Audio & GIF controls:** Toggle **Remove audio** (`Mute`) and conditional **Loop GIF** (enabled by default for `GIF` targets).
- **Rotation & privacy:** Automatic `90°`/`180°`/`270°` mobile rotation normalization plus **Strip metadata & GPS** enabled by default.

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

See [`docs/VISION.md`](docs/VISION.md) for the broader roadmap, including an offline **PDF utility suite** (merge, split, reorder, true redaction, compression), **privacy & verification tools** (metadata scrubber, file encryption, shredder, checksum verifier, QR generator), and native **Android (`.apk` / `.aab`)** builds. *(Document, Image, Audio, and Video converters are shipped in v0.4.)*

## License

MIT
