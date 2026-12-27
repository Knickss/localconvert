# Iteration 2 Implementation Plan — LocalConvert v0.2 (Image File Converter)

> **Multi-Session Execution Protocol (Anti-Context-Rot Rule)**
>
> **CRITICAL:** Every phase in this plan MUST be executed in its **own brand-new chat session**. Never combine two phases into a single session. Keeping each phase in an isolated chat window prevents context window exhaustion, context rot, and cross-layer regressions.
>
> ### Workflow for Starting Each New Session
> 1. **Start a fresh chat session** and paste the exact starter prompt for the target phase:
>    > *"Read `AGENTS.md`, `docs/VISION.md`, `docs/ARCHITECTURE.md`, and `docs/IMAGE_IMPLEMENTATION_PLAN.md`, then implement Phase X."*
> 2. **Before writing code**, the agent must:
>    * Verify in the **Phase Status Tracker** below that all preceding phases are `[x] Completed` and the target phase is `[ ] Pending`.
>    * Read the latest entries in `docs/ARCHITECTURE.md` (**Section 7 — Living Agent Log**) to pick up any crate quirks, build flags, or cross-platform notes recorded by previous sessions.
>    * Inspect only the files relevant to the active phase rather than reading the entire repository.
> 3. **During implementation**, keep all changes strictly scoped to the active phase:
>    * Do **not** prematurely scaffold or implement tasks belonging to later phases.
>    * Preserve all Iteration 1 Document Converter behavior (12 formats, 88 conversion pairs, and existing tests must stay green at every phase).
> 4. **Before ending the session**, the agent must:
>    * Run every command listed under **Verification & Exit Criteria** for that phase and fix all errors/warnings (note: on Windows sandbox shells where `link.exe` is not on default `PATH`, source MSVC `vcvars64.bat` before running Cargo test/target checks).
>    * Mark completed tasks (`[x]`) and update the Phase Status in **this file** (`docs/IMAGE_IMPLEMENTATION_PLAN.md`).
>    * Append any newly discovered crate quirks, codec edge cases, or Android portability notes to `docs/ARCHITECTURE.md` (**Section 7 — Living Agent Log**).
>    * Include a ready-to-paste commit message in the final reply per `AGENTS.md` (do **not** run `git commit` unless explicitly requested by the user).

---

## Phase Status Tracker

| Phase | Title | Primary Layer | Status |
| :--- | :--- | :--- | :--- |
| **Phase 1** | Image Format Registry, Magic-Byte Sniffing, Header Dimension Probing & Domain Types | `crates/toolkit-core` | `[x] Completed` |
| **Phase 2** | Core Raster Pipeline, EXIF Auto-Orientation, Resizing & Multi-Size `ICO` Engine (`PNG`, `JPG`, `WEBP`, `GIF`, `BMP`, `TIFF`, `ICO`) | `crates/toolkit-core` | `[x] Completed` |
| **Phase 3** | Offline Vector `SVG` Rasterizer (Bundled Fonts) & Next-Gen Pure-Rust Codecs (`SVG`, `AVIF`, `HEIC`) | `crates/toolkit-core` | `[x] Completed` |
| **Phase 4** | Unified Multi-Domain `JobScheduler` & Zero-Byte Image Tauri IPC | `toolkit-core` + `src-tauri` | `[x] Completed` |
| **Phase 5** | Sidebar Activation, Multi-Tab Queue Isolation & Images Converter Workspace UI | `src/` (React + TS) | `[x] Completed` |
| **Phase 6** | End-to-End Stress Hardening, `README.md` Update & `v0.2.0` Production Windows Build | Full Workspace & CI | `[x] Completed` |

---

## Scope, Architecture & UI Specification (Iteration 2 Reference)

Iteration 2 activates the **`Images`** category in LocalConvert (`v0.2.0`), delivering 100% offline batch image format conversion, optional dimension resizing, quality/compression tuning, automatic EXIF orientation normalization, and privacy-first metadata stripping—while keeping `crates/toolkit-core` 100% portable to `aarch64-linux-android` without an Android NDK C/C++ compiler.

### 1. Curated Image Format Lineup (`10 Formats` → `72 Conversion Pairs`)

Following Iteration 1's high-signal pruning philosophy (and the format lineup in `docs/VISION.md` Section 3A), LocalConvert supports **10 modern, practical image formats** split into **8 Core Two-Way Formats** and **2 Input-Only Rescue / Vector Formats**:

#### A. Core Two-Way Formats (`8 Formats — Input ↔ Output`)

| Format | Extensions | Name | Capabilities & Notes |
| :--- | :--- | :--- | :--- |
| **`PNG`** | `.png` | Portable Network Graphics | Lossless 8/16-bit RGB/RGBA/Grayscale with full alpha transparency |
| **`JPG`** | `.jpg`, `.jpeg`, `.jfif` | JPEG Image | Configurable quality (`1–100`, default `85`); composites alpha onto background fill (`#FFFFFF` default) |
| **`WEBP`** | `.webp` | WebP Image | Full lossy + lossless decode; pure-Rust lossless RGBA/RGB encode (compact web assets, zero `libwebp` C dependency) |
| **`AVIF`** | `.avif` | AV1 Image File Format | High-efficiency next-gen compression with quality tuning (`1–100`, default `80`) and alpha support |
| **`GIF`** | `.gif` | Graphics Interchange Format | 256-color quantized palette output with transparency; decodes static & animated GIFs (first composited frame) |
| **`BMP`** | `.bmp`, `.dib` | Bitmap Image | Uncompressed 24-bit RGB / 32-bit RGBA OS bitmap |
| **`TIFF`** | `.tif`, `.tiff` | Tagged Image File Format | Lossless print, scan, and archival raster container |
| **`ICO`** | `.ico` | Windows / Web Icon | Decodes highest-resolution directory entry; encodes multi-size (`16`, `32`, `48`, `256` px) or single `256×256` icon cleanly from any input dimension |

#### B. Input-Only Rescue & Vector Formats (`2 Formats — Input → Core Output`)

Exposed as accepted inputs (with dashed `Rescue` / `Vector` badges) and **never** shown in `"Convert to"` target dropdowns:

| Format | Extensions | Name | Why Input-Only |
| :--- | :--- | :--- | :--- |
| **`HEIC`** | `.heic`, `.heif` | High Efficiency Image Container | Rescues iPhone/iPad/macOS `.heic` photos on Windows & Android into `JPG`, `PNG`, `WEBP`, or `AVIF` without creating new patent-encumbered HEVC files |
| **`SVG`** | `.svg`, `.svgz` | Scalable Vector Graphics | Renders true vector paths & offline `<text>` via `usvg`/`resvg` + bundled fonts to any raster size (`PNG`, `ICO`, `WEBP`, `AVIF`, `JPG`, etc.); avoids fake base64-PNG-inside-SVG wrappers |

*(Total valid conversion pairs: $8 \times 7 + 2 \times 8 = 72$ pairs; identity $X \to X$ and `InputOnly` targets are excluded by `ImageCapabilityMatrix`, matching Iteration 1's `CapabilityMatrix` contract.)*

### 2. Non-Negotiable Cross-Platform, Crate & License Guardrails

1. **Zero C/C++/ASM Build Dependencies in `toolkit-core`:**
   * `.github/workflows/ci.yml` runs `cargo check --package toolkit-core --target aarch64-linux-android` on `ubuntu-latest` and `windows-latest` **without** an Android NDK C compiler, `cmake`, or `nasm`.
   * Do **NOT** enable `image`'s `avif-native` feature (`dav1d-sys` C build), `libwebp-sys` (`webp` crate), or `libheif-rs` / `libheif-sys` (C++ `libheif` + LGPL `libde265`).
   * Reuse crates **already compiled in `Cargo.lock`** wherever possible: `image 0.25.10`, `image-webp 0.2.5`, `png 0.18.1`, `gif 0.14.2`, `zune-jpeg 0.5.17`, `ico 0.6.0`, `imagesize 0.14.0`, `kamadak-exif 0.6.2`, `usvg 0.47.0`, `resvg 0.47.0`, `tiny-skia`, and `flate2`.
2. **Strict Permissive License Enforcement (`MIT` / `Apache-2.0` / `BSD` / `ISC` / `Zlib` Only):**
   * LocalConvert is `MIT`-licensed. **Strictly forbid** `GPL`, `LGPL`, and `AGPL-3.0` crates—specifically avoid Imazen's `AGPL-3.0-only` crate family (`zenwebp`, `zenavif`, `zenravif`, `rav1d-safe`, `heic`). Every newly added dependency in `Cargo.toml` must have its `license` field verified before proceeding.
3. **Decompression Bomb & Mobile LMKD Protection:**
   * Check image header dimensions (`width`, `height`) against platform-aware pixel/memory budgets **before** allocating decoded RGBA pixel buffers (`PlatformResourceProfile`: e.g. max `16,384 × 16,384` and `100 MP` on desktop; max `8,192 × 8,192` and `36 MP` on mobile) to prevent OOM crashes and Android Low Memory Killer Daemon terminations.
4. **EXIF Orientation Normalization + Privacy-Default Metadata Stripping:**
   * Always parse EXIF `Orientation` (`1..=8`) on input and rotate/flip decoded pixels into canonical upright orientation *before* encoding. Because orientation is baked into the pixels, stripping EXIF/XMP/GPS metadata (`strip_metadata: true` by default) removes private location/device tags while never leaving portrait photos sideways.
5. **Zero-Byte IPC & Shared Concurrency Budget:**
   * Never send raw image bytes, thumbnails, or Base64 buffers across Tauri IPC.
   * Document and Image jobs must share a single `JobScheduler` worker pool and `reserved_outputs` path table so concurrent tabs never oversubscribe CPU cores or collide on output filenames.

### 3. Visual & UX Specification (`Images` Page)

* **Design Language (`AGENTS.md`):** Reuse the exact theme tokens (dark default + full light mode, Vault Emerald primary accents, zero decorative gradients, restrained borders), typography hierarchy, and responsive `min-h-11` mobile touch targets down to `360px` width.
* **Sidebar & Multi-Tab Behavior:**
  * Enable **`Images`** in `AppSidebar` (removing `"Soon"` on `Images`; `Audio` and `Video` remain `"Soon"`).
  * Switching between `Documents` and `Images` preserves queued and in-flight jobs in both tabs without canceling them, while routing window drag-and-drop events exclusively to the currently visible tab.
* **Images Workspace (`Image Converter`):**
  * **Empty Dropzone:** Centered rectangular card (`"Select your image to convert"` / `"or drop your images here."`, `"Select Image"` primary button, concise format count footer).
  * **Queued Images State:**
    * Header bar: file count + completed count, batch **"Set all to"** target format quick-selector (when ≥ 2 compatible files are queued), **"+ Add more Images"**, and **"Clear"**.
    * Compact, collapsible/inline **Output Settings** strip (no modal clutter, no unnecessary nested rounded boxes):
      * **Quality** (`1–100`, presets or clean numeric/select control, active when any queued target supports lossy quality such as `JPG` or `AVIF`).
      * **Resize** (`Original size` default, `Fit within W × H` preserving aspect ratio without enlarging smaller images, or `Scale %`: `25%`, `50%`, `75%`).
      * **Background** (`White #FFFFFF` default or `Black #000000`, applied automatically when flattening transparent inputs into opaque `JPG` / `BMP`).
      * **Privacy** (`Strip EXIF & GPS metadata` toggle, **enabled by default**).
    * Per-image row: filename, source format badge (`PNG`, `HEIC Rescue`, `SVG Vector`), **`width × height` pixel dimensions** + human-readable file size, `"Convert to"` target `Select`, live progress/status, and `Cancel` / `Show in Folder` / `Remove` buttons.
    * Footer bar: `"Save to"` output folder control (`Same folder as original` or custom folder) + `Cancel all` (scoped to image jobs) + primary `Convert` CTA.
  * **Format Catalog Section Underneath:**
    * Left: **`IMAGE FORMATS` (`10 listed`)** tap-to-inspect badges (`AVIF`, `BMP`, `GIF`, `HEIC`, `ICO`, `JPG`, `PNG`, `SVG`, `TIFF`, `WEBP`).
    * Right: **`COMMON CONVERSION TYPES`** (`HEIC → JPG`, `SVG → PNG`, `PNG → WEBP`, `PNG → ICO`, `JPG → AVIF`).

---

## Phase 1 — Image Format Registry, Magic-Byte Sniffing, Header Dimension Probing & Domain Types

> **Session Prompt:** *"Read `AGENTS.md`, `docs/VISION.md`, `docs/ARCHITECTURE.md`, and `docs/IMAGE_IMPLEMENTATION_PLAN.md`, then implement Phase 1."*

### Objective
Establish the complete cross-platform image format domain in `crates/toolkit-core`—including the 10-format registry, `ImageCapabilityMatrix` (`72` pairs), extension-independent magic-byte/ISOBMFF/SVG sniffing, fast `< 1 ms` header dimension probing, `ImageConversionOptions`, safety limits, and `ImageConverterRegistry` traits—without modifying the frontend or `src-tauri` yet.

### Implementation Tasks
- [x] **Create `ImageFormat` & `ImageCapabilityMatrix` (`crates/toolkit-core/src/formats/image.rs`, re-exported from `formats`):**
  - Define `ImageFormat` (`Png`, `Jpg`, `Webp`, `Avif`, `Gif`, `Bmp`, `Tiff`, `Ico`, `Heic`, `Svg`) with `#[serde(rename_all = "lowercase")]`.
  - Reuse `FormatRole` (`TwoWay` for the 8 core formats; `InputOnly` for `Heic` and `Svg`) and `EngineTier` (`Embedded`).
  - Provide `ALL` (`10`), `CORE_TWO_WAY` (`8`), `INPUT_ONLY` (`2`), `code()`, `display_name()`, `primary_extension()`, `extensions()` (including `.jpeg`/`.jfif`, `.tif`, `.dib`, `.heif`, `.svgz`), `from_extension()`, `supports_lossy_quality()`, `supports_alpha()`, and sensible `default_target()` (`Heic → Jpg`, `Svg → Png`, `Png → Webp`, `Jpg → Webp`, other formats `→ Png`).
  - Build `ImageFormatInfo`, `ImageConversionPair`, and `ImageCapabilityMatrix::default()` generating all `72` valid pairs (`source != target` and `target.is_output_supported()`), attaching `ConversionOptionSpec` metadata per target format (`quality` for `Jpg`/`Avif`, `background` for `Jpg`/`Bmp`, `icoPreset` for `Ico`, plus universal `resize` and `stripMetadata`).
- [x] **Implement Extension-Independent Image Magic-Byte & Container Sniffing (`detect_image_format`):**
  - Support `detect_image_format<R: Read + Seek>`, `detect_image_format_from_path`, and `detect_image_format_from_bytes` without trusting renamed file extensions (e.g., a WebP or HEIC file saved as `.jpg` must detect as `Webp` or `Heic`):
    - `PNG` (`\x89PNG\r\n\x1A\n`), `JPG` (`\xFF\xD8\xFF`), `GIF` (`GIF87a` / `GIF89a`), `WEBP` (`RIFF` + 4-byte length + `WEBP`).
    - `BMP` (`BM` header with plausible file/header offset checks so arbitrary text starting with `"BM"` is never misclassified as `BMP`!).
    - `TIFF` (`II*\x00`, `MM\x00*`, BigTIFF `II+\x00` / `MM\x00+`).
    - `ICO` (`\x00\x00\x01\x00` with non-zero image count and valid 16-byte directory entry structure).
    - ISOBMFF `ftyp` box parser (`[size: u32 BE][b"ftyp"][major_brand: 4B][minor_version: 4B][compatible_brands...]` within bounded header bytes): classify `avif`/`avis` as `ImageFormat::Avif`, and `heic`/`heix`/`hevc`/`hevx`/`mif1`/`msf1` (preferring brand scan across compatible brands when `mif1` wraps `avif` vs `heic`!) as `ImageFormat::Heic`.
    - `SVG` & `.svgz`: bounded UTF-8/UTF-16 XML probe (`64 KB` max) detecting `<svg` root element (explicitly distinguishing standalone `<svg>` from `<!DOCTYPE html>` / `<html>` documents with inline SVGs!) plus gzip `\x1F\x8B` bounded header decompression via `flate2::read::GzDecoder` for `.svgz`.
- [x] **Implement Zero-Decode Header Dimension Prober (`probe_image_header`):**
  - Add `imagesize = "0.14"` to `crates/toolkit-core/Cargo.toml` (already locked at `0.14.0` in `Cargo.lock` and `flate2` via `zip` / direct pure-Rust dep if needed for `.svgz`).
  - Implement `ImageHeaderMetadata { format: ImageFormat, width: Option<u32>, height: Option<u32> }`:
    - Use `imagesize::reader_size` / custom bounded header fallback for `ICO` (reporting the largest entry's dimensions, noting `0` in an ICO entry header means `256`!), ISOBMFF `ispe` box dimensions if `imagesize` returns early, and bounded XML attribute parsing (`width`, `height`, or `viewBox`) for `SVG`/`SVGZ`.
- [x] **Define Image Options, Safety Limits, Error Variants & Engine Registry Skeleton (`crates/toolkit-core/src/engines/image/`):**
  - Extend `ToolkitError` (`crates/toolkit-core/src/error.rs`) with clear image variants: `UnsupportedImageFormat`, `UnsupportedImageConversion { source_format: ImageFormat, target_format: ImageFormat }`, `MalformedImage { format: ImageFormat, reason: String }`, `ImageDimensionsTooLarge { width: u32, height: u32, max_dimension: u32, max_pixels: u64 }` (preserving all existing document error variants untouched).
  - Define `ImageConversionOptions` (`quality: u8` clamped `1..=100`, `resize: ImageResizeSpec`, `background: RgbColor` default `#FFFFFF`, `strip_metadata: bool` default `true`, `ico_multi_size: bool` default `true`), `ImageSafetyLimits` (`desktop()` vs `mobile()`), `ImageConversionContext<'a>`, and `ImageConverterRegistry` skeleton enforcing `CannotRegisterInputOnlyImageWriter`.

### Verification & Exit Criteria
- Unit tests in `crates/toolkit-core` verify:
  - All 10 `ImageFormat` definitions, `72` pairs in `ImageCapabilityMatrix`, exclusion of `Heic`/`Svg` from outputs, and exclusion of identity pairs.
  - Magic-byte detection across all 10 formats (including misnamed extensions like WebP named `.jpg`, `mif1`+`heic` vs `mif1`+`avif` ISOBMFF containers, text starting with `"BM..."` rejected as non-BMP, HTML containing inline `<svg>` rejected by `detect_image_format`, and gzipped `.svgz` detected as `Svg`).
  - `probe_image_header` accurately extracts `(width, height)` across PNG, JPEG, WebP, GIF, BMP, ICO (`0 → 256`), and SVG `viewBox`.
- `cargo test --workspace` passes with zero warnings/errors.
- `cargo check --package toolkit-core --target aarch64-linux-android` passes with zero warnings/errors.

---

## Phase 2 — Core Raster Pipeline, EXIF Auto-Orientation, Resizing & Multi-Size `ICO` Engine (`PNG`, `JPG`, `WEBP`, `GIF`, `BMP`, `TIFF`, `ICO`)

> **Session Prompt:** *"Read `AGENTS.md`, `docs/VISION.md`, `docs/ARCHITECTURE.md`, and `docs/IMAGE_IMPLEMENTATION_PLAN.md`, then implement Phase 2."*

### Objective
Implement the pure-Rust raster image decoding, safety validation, EXIF orientation normalization, resizing, alpha-flattening, and encoding pipeline in `crates/toolkit-core` for all **7 core raster & icon two-way formats** (`PNG`, `JPG`, `WEBP`, `GIF`, `BMP`, `TIFF`, `ICO` — `42` pairwise conversions).

### Implementation Tasks
- [x] **Enable Pure-Rust Raster Crates Already Present in `Cargo.lock`:**
  - Update `crates/toolkit-core/Cargo.toml` to enable `"bmp"`, `"tiff"`, and `"ico"` on `image = "0.25"` (alongside existing `"png"`, `"jpeg"`, `"gif"`, `"webp"`), and add `ico = "0.6"` and `kamadak-exif = "0.6"` (both already locked in `Cargo.lock` at `0.6.0` and `0.6.2`, 100% pure Rust, permissive MIT / BSD-2-Clause).
- [x] **Build Shared `ImageTransformPipeline` (`crates/toolkit-core/src/engines/image/transform.rs`):**
  - **Pre-Decode Safety Check:** Enforce `ImageSafetyLimits` using reader dimensions / `image::ImageReader::limits(...)` **before** allocating pixel memory, returning `ToolkitError::ImageDimensionsTooLarge` on decompression bombs.
  - **EXIF Orientation Normalization (`1..=8`):** Inspect raw input stream with `exif::Reader` before/alongside decode; apply exact lossless orientation transforms (`rotate90`, `rotate180`, `rotate270`, `fliph`, `flipv`, transpose/transverse) to the `DynamicImage` so camera photos are canonically upright prior to pixel re-encoding (guaranteeing `strip_metadata: true` never causes rotated portrait photos).
  - **Resizing Engine:** Implement `ImageResizeSpec`:
    - `Original`: keep upright dimensions unchanged.
    - `FitWithin { max_width: Option<u32>, max_height: Option<u32>, do_not_upscale: bool }`: compute aspect-ratio-preserving target dimensions (clamped to `>= 1` px, skipping enlargement when `do_not_upscale` is `true`, and checking output dimensions against `ImageSafetyLimits`).
    - `ScalePercent { percent: u16 }`: clamp cleanly (e.g., `1..=400%`) and check `ImageSafetyLimits`.
    - Resample using `FilterType::Lanczos3` with cooperative `CancellationToken` checks before and after resampling.
  - **Alpha-Channel Flattening Helper:** Composite `Rgba8` / `Rgba16` / `LumaA8` pixels cleanly onto `options.background` (`#FFFFFF` white by default, `#000000` black, or custom RGB) using integer/premultiplied-safe alpha blending whenever the target format does not support transparency (`JPG`).
- [x] **Implement All 7 Core Raster Format Codecs (`crates/toolkit-core/src/engines/image/raster.rs` & `ico_codec.rs`):**
  - **`PNG`:** Decode 8/16-bit RGB/RGBA/Grayscale; encode lossless `PngEncoder` preserving alpha and 16-bit depth when applicable.
  - **`JPG`:** Decode via `image` (`zune-jpeg`); flatten alpha over `options.background`; encode via `JpegEncoder::new_with_quality(&mut output, options.quality)`.
  - **`WEBP`:** Decode lossy/lossless/alpha WebP; encode lossless RGBA/RGB WebP via pure-Rust `WebPEncoder::new_lossless`.
  - **`GIF`:** Decode static or first composited frame of animated GIFs (`GifDecoder` via `AnimationDecoder::into_frames().next()`); encode via `GifEncoder` preserving binary alpha transparency.
  - **`BMP`:** Decode standard Windows/OS bitmaps; encode 24-bit RGB (or 32-bit RGBA when source carries alpha, or flattened RGB if opaque background requested) via `BmpEncoder`.
  - **`TIFF`:** Decode & encode lossless RGB/RGBA/Grayscale TIFF streams via `TiffEncoder`.
  - **`ICO` (`ico_codec.rs`):**
    - **Decode (`ICO → *`):** Open `ico::IconDir::read`, select the entry with the largest `(width * height, bits_per_pixel)` so `favicon.ico → PNG` extracts the crispest high-res frame rather than a `16×16` frame, and decode it to `DynamicImage`.
    - **Encode (`* → ICO`):** Never fail when source dimensions exceed `256×256`! Fit/center the image onto a transparent square canvas (preserving aspect ratio) using `FilterType::Lanczos3` and emit an `ico::IconDir` containing either the standard multi-resolution set `[16, 32, 48, 256]` (skipping sizes larger than the source's max dimension unless all are `< 16`, always including at least one crisp frame `<= 256`) when `ico_multi_size` is `true`, or a single `min(256, max_dim)` frame when `false`.
- [x] **Wire Builtin Raster Engines into `ImageConverterRegistry::with_builtin_engines()`:**
  - Emit clear progress callbacks (`20%` reading/decoding, `55%` transforming/resizing, `75%` encoding, `90%` finalizing) and honor `CancellationToken` at every stage boundary.

### Verification & Exit Criteria
- Integration test suite `crates/toolkit-core/tests/image_raster_conversions.rs` covering:
  - All `7 × 6 = 42` pairwise conversions among `PNG`, `JPG`, `WEBP`, `GIF`, `BMP`, `TIFF`, and `ICO`.
  - Transparent `PNG → JPG` composites onto white `#FFFFFF` (and custom `#000000` black) rather than producing black artifacts on transparent pixels.
  - EXIF-rotated (`Orientation = 6` 90° CW) JPEG input converts to upright `PNG`/`WEBP`/`JPG` with dimensions swapped (`W × H` → `H × W`) and zero EXIF tags remaining when `strip_metadata` is `true`.
  - Large `1200 × 800` `PNG → ICO` succeeds and produces a valid multi-entry `.ico` directory (`16`, `32`, `48`, `256` px) whose `ICO → PNG` round-trip recovers the `256 × 256` entry.
  - `FitWithin` (`do_not_upscale: true`) downscales larger images proportionally while leaving smaller images untouched, and oversized synthetic headers trigger `ToolkitError::ImageDimensionsTooLarge`.
- `cargo test --workspace` and `cargo check --package toolkit-core --target aarch64-linux-android` pass with zero warnings/errors.

---

## Phase 3 — Offline Vector `SVG` Rasterizer (Bundled Fonts) & Next-Gen Pure-Rust Codecs (`SVG`, `AVIF`, `HEIC`)

> **Session Prompt:** *"Read `AGENTS.md`, `docs/VISION.md`, `docs/ARCHITECTURE.md`, and `docs/IMAGE_IMPLEMENTATION_PLAN.md`, then implement Phase 3."*

### Objective
Complete all **10 image formats (`72` conversion pairs)** in `crates/toolkit-core` by adding offline vector `SVG`/`SVGZ` rasterization (backed by bundled fonts) and 100% pure-Rust, permissively licensed `AVIF` (`TwoWay`) and `HEIC` (`InputOnly`) engines that pass Android portability checks without any C/NDK compiler.

### Implementation Tasks
- [x] **`SVG` / `SVGZ` Input-Only Vector Rasterizer (`crates/toolkit-core/src/engines/image/svg.rs`):**
  - Add `resvg = "0.47"`, `usvg = "0.47"`, `tiny-skia = "0.11"` (matching the exact versions already present in `Cargo.lock`—inspect `Cargo.lock` first so zero duplicate crate versions are pulled!), and `flate2` (for `.svgz` decompression, bounded to `ImageSafetyLimits` max XML byte cap e.g. `32 MB` to block gzip bombs).
  - Configure `usvg::Options` strictly offline:
    - Share/populate an offline `fontdb::Database` (initialized lazily via `OnceLock`) loaded with LocalConvert's bundled fonts (`Noto Sans`, `Libertinus Serif`, `DejaVu Sans Mono` from `fonts.rs` / `typst-assets` + lazy local OS font scan) so `<text>` nodes inside SVGs render identically offline on Windows and Android.
    - Set custom `resources_dir: None` and ensure external `http://` / `https://` `<image>` href resolvers never perform network access (only embedded `data:` URIs are resolved).
  - **Vector-First Target Sizing:** Before allocating a `tiny_skia::Pixmap`, compute the final raster dimensions directly from `tree.size()` combined with `options.resize` (`Original`, `FitWithin`, or `ScalePercent`) so converting a `24 × 24` SVG icon with `FitWithin 1024 × 1024` (when upscaling or rendering to `ICO` `256 × 256`) rasterizes vector curves directly at sharp target resolution instead of upscaling a blurry `24 × 24` bitmap! Validate final `(width, height)` against `ImageSafetyLimits` before `Pixmap::new`.
- [x] **Permissive Pure-Rust `AVIF` Two-Way Engine (`crates/toolkit-core/src/engines/image/avif.rs`):**
  - **License & NDK Pre-Check:** Before locking dependencies, verify every crate and transitive dependency in `Cargo.lock` uses only permissive licenses (`MIT`, `Apache-2.0`, `BSD-2-Clause`, `BSD-3-Clause`, `ISC`, `Zlib`) and invokes **zero** `cc` / `cmake` / `nasm` C/ASM build scripts on `aarch64-linux-android`. (Explicitly do **not** use `avif-native` / `dav1d-sys` or `AGPL-3.0` `zenavif` / `rav1d-safe`).
  - **Encode (`* → AVIF`):** Enable `image`'s pure-Rust `"avif"` feature (or `ravif` directly with `default-features = false` so single-threaded/Rayon worker control respects `JobScheduler` concurrency without spawning nested thread storms!), mapping `options.quality` (`1..=100`, default `80`) and balanced speed preset (e.g. speed `6`–`7` for responsive offline desktop/mobile encoding) with full RGB/RGBA alpha support.
  - **Decode (`AVIF → *`):** Integrate a verified permissive pure-Rust AV1/AVIF decoder (e.g., `heifer` or `avif-decode` + pure-Rust `rav1d` / `oxideav-avif` verified `MIT`/`Apache-2.0`/`BSD`), supporting 8/10/12-bit YUV/RGB + alpha plane conversion to `DynamicImage`, EXIF orientation extraction, and `ImageSafetyLimits` dimension enforcement before frame allocation.
- [x] **Permissive Pure-Rust `HEIC` / `HEIF` Input-Only Rescue Engine (`crates/toolkit-core/src/engines/image/heic.rs`):**
  - **License & NDK Pre-Check:** Select a verified permissive (`MIT OR Apache-2.0`) pure-Rust HEIC/HEIF still-image decoder (such as `heic-rs` or `heifer`—explicitly rejecting C++ `libheif-rs` and `AGPL-3.0` `heic`).
  - Support real-world Apple iPhone/iPad `.heic` / `.heif` containers: primary item resolution (`pitm`), grid tile compositing (`grid` + `iref` `dimg`), spatial transforms (`irot` rotation, `imir` mirror, `clap` clean aperture crop) + EXIF orientation, 8-bit and 10-bit YCbCr/monochrome to sRGB `DynamicImage` conversion, optional auxiliary alpha plane compositing, and strict grid-dimension bounds checks against `ImageSafetyLimits` + cooperative `CancellationToken` checks between grid tiles.
  - Return descriptive `ToolkitError::MalformedImage { format: ImageFormat::Heic, reason }` (or `UnsupportedImageFeature`) on unsupported video-track HEIF sequences or corrupted bitstreams rather than panicking.
- [x] **Register `SVG`, `AVIF`, and `HEIC` in `ImageConverterRegistry::with_builtin_engines()`:**
  - Confirm `ImageConverterRegistry::with_builtin_engines()` supports every single pair in `ImageCapabilityMatrix::default()` (`72` of `72` pairs).

### Verification & Exit Criteria
- Integration test suite `crates/toolkit-core/tests/image_vector_modern_conversions.rs` covering:
  - `SVG` (with vector shapes, gradients, and `<text>` elements) and `.svgz` → `PNG`, `JPG`, `WEBP`, `ICO`, and `AVIF`, verifying crisp dimensions and offline text rendering.
  - Gzip-bomb / oversized `viewBox` SVG inputs cleanly rejected by `ImageSafetyLimits`.
  - Round-trip `PNG ↔ AVIF` and `JPG ↔ AVIF` (including RGBA alpha preservation on `PNG → AVIF → PNG` and quality parameter impact on output byte size).
  - `HEIC → JPG`, `HEIC → PNG`, and `HEIC → WEBP` decoding tests (using a compact synthetic/fixture HEIC container plus malformed/truncated HEIC fuzz/error-handling tests).
  - Registry completeness test asserting `registry.can_convert(pair.source_format, pair.target_format)` is `true` for all `72` pairs in `ImageCapabilityMatrix::default()`.
- Automated license check (`cargo metadata --format-version 1` script/assertion) confirming zero `GPL`, `LGPL`, or `AGPL` packages exist in the dependency graph.
- `cargo test --workspace` and `cargo check --package toolkit-core --target aarch64-linux-android` pass with zero warnings/errors.

---

## Phase 4 — Unified Multi-Domain `JobScheduler` & Zero-Byte Image Tauri IPC

> **Session Prompt:** *"Read `AGENTS.md`, `docs/VISION.md`, `docs/ARCHITECTURE.md`, and `docs/IMAGE_IMPLEMENTATION_PLAN.md`, then implement Phase 4."*

### Objective
Wire `ImageConverterRegistry` into `toolkit-core::jobs::JobScheduler` and expose Zero-Byte Tauri v2 IPC commands in `src-tauri`, sharing one platform-bounded worker pool and output-path reservation table across both `Documents` and `Images` without breaking any existing Document IPC contracts.

### Implementation Tasks
- [x] **Extend `toolkit-core::jobs` for Unified Document + Image Scheduling (`crates/toolkit-core/src/jobs/mod.rs`):**
  - Add `ImageFileInspection` (`path`, `name`, `parent_dir`, `size_bytes`, `detected_format: Option<ImageFormat>`, `source_role: Option<FormatRole>`, `default_target: Option<ImageFormat>`, `width: Option<u32>`, `height: Option<u32>`, `supported: bool`, `is_directory: bool`, `error: Option<String>`) and `inspect_local_image_path` / `inspect_local_image_paths` (using `detect_image_format_from_path` + `probe_image_header` so dimensions are returned in `< 1 ms` with zero pixel decoding).
  - Add `ImageJobRequest` (`job_id`, `input: InputSource`, `source_format: Option<ImageFormat>`, `target_format: ImageFormat`, `output_dir: Option<PathBuf>`, `options: ImageConversionOptions`).
  - Extend `JobErrorCode` with image error codes (`image_dimensions_too_large`, `malformed_image`, `unsupported_image_feature`, reusing `unsupported_format`, `unsupported_conversion`, `io_error`, `internal_error`) and update `classify_error` with clear, human-friendly messages.
  - Upgrade `JobScheduler` internally to hold both `Arc<ConverterRegistry>` and `Arc<ImageConverterRegistry>` (keeping `JobScheduler::new` / `with_staging_root` backward-compatible by defaulting `ImageConverterRegistry::with_builtin_engines()`, plus `with_registries(...)` constructor) and dispatch queued payloads (`QueuedPayload::Document(JobRequest)` | `QueuedPayload::Image(ImageJobRequest)`) across the **same worker threads**, **same `TempJobDir` staging lifecycle**, **same atomic `commit_staged_file_atomically` pipeline**, and **same `reserved_outputs` collision guard**.
  - Pass platform-appropriate `ImageSafetyLimits` derived from `PlatformResourceProfile` (`desktop()` vs `mobile()`) into `ImageConversionContext`.
  - Add `JobScheduler::cancel_jobs(&self, job_ids: &[String]) -> usize` alongside `cancel_job` and `cancel_all` so the frontend can cancel all jobs belonging to a single tab (`Documents` or `Images`) without aborting jobs running in the other tab!
- [x] **Expose Zero-Byte Image Tauri v2 Commands (`src-tauri/src/lib.rs`):**
  - Keep all existing Document Tauri commands (`get_conversion_matrix`, `inspect_files`, `start_batch_conversion`, `cancel_job`, `cancel_all_jobs`, `reveal_in_folder`) 100% intact with identical JSON schemas.
  - Register new commands in `tauri::generate_handler![...]`:
    - `get_image_conversion_matrix() -> ImageCapabilityMatrix`
    - `inspect_image_files(paths: Vec<String>) -> Result<Vec<ImageFileInspection>, String>` (executed on `tauri::async_runtime::spawn_blocking`)
    - `start_image_batch_conversion(state: State<'_, AppState>, requests: Vec<ImageBatchConversionRequest>, on_progress: Channel<JobProgressEvent>) -> Result<Vec<String>, String>`
    - `cancel_jobs(state: State<'_, AppState>, job_ids: Vec<String>) -> usize`

### Verification & Exit Criteria
- Integration tests in `crates/toolkit-core/tests/job_scheduler.rs` (or `image_job_scheduler.rs`) verifying:
  - Mixed concurrent Document + Image batch submissions share the bounded worker pool cleanly, disambiguate colliding output filenames (`logo.png` + `logo.svg` → `logo.webp` and `logo (1).webp`), clean up `TempJobDir` on completion/error/cancellation, and leave original input files untouched.
  - `cancel_jobs(&image_job_ids)` cancels queued/running image jobs while concurrent document jobs complete uninterrupted.
- Unit tests in `src-tauri/src/lib.rs` verifying camelCase serde JSON schemas for `get_image_conversion_matrix`, `ImageFileInspection` (including `width` and `height`), `ImageBatchConversionRequest`, and `JobErrorCode`.
- `cargo test --workspace` and `cargo check --package toolkit-core --target aarch64-linux-android` pass with zero warnings/errors.

---

## Phase 5 — Sidebar Activation, Multi-Tab Queue Isolation & Images Converter Workspace UI

> **Session Prompt:** *"Read `AGENTS.md`, `docs/VISION.md`, `docs/ARCHITECTURE.md`, and `docs/IMAGE_IMPLEMENTATION_PLAN.md`, then implement Phase 5."*

### Objective
Activate the **`Images`** navigation tab in the React frontend, ensure multi-tab queue persistence & drag-drop isolation between `Documents` and `Images`, and build the responsive, touch- and keyboard-accessible **Image Converter** workspace (`src/features/images/`).

### Implementation Tasks
- [x] **TypeScript Types, IPC Client & `PlatformBridge` Extension (`src/lib/`):**
  - Create `src/lib/types/image.ts` defining `ImageFormat`, `ImageFormatInfo`, `ImageConversionPair`, `ImageCapabilityMatrix`, `ImageResizeMode`, `ImageConversionOptions`, `ImageFileInspection`, and `ImageBatchConversionRequest` (strict TypeScript, zero `any`), and extend `JobErrorCode` in `src/lib/types/conversion.ts` with the new image error codes.
  - Add `src/lib/ipc/image-capabilities.ts` (`loadImageConversionMatrix` calling `get_image_conversion_matrix` in Tauri, with an accurate 10-format preview matrix gated strictly by `!isTauri()`) and `src/lib/ipc/image-conversion.ts` (`inspectImageFiles`, `startImageBatchConversion`, plus `cancelJobs` in `conversion.ts`).
  - Extend `src/lib/platform/bridge.ts` (`PlatformBridge`) with `pickImageFiles(allowedExtensions)` and `inspectDroppedImagePaths(paths)` (or category-aware drop inspection so `subscribeFileDrop` provides raw dropped paths / category-inspected descriptors without misclassifying dropped `.png`/`.heic`/`.svg` files through the document inspector!).
    - **Important Detail:** Notice `buildNativeDescriptors` in `src/lib/platform/bridge.ts` currently calls `inspectFiles(paths)` (the document inspector!). Refactor `subscribeFileDrop` / `PlatformBridge` cleanly so `Documents` inspects dropped paths with `inspectFiles` and `Images` inspects dropped paths with `inspectImageFiles`, keeping React views 100% free of direct `@tauri-apps/*` plugin imports.
- [x] **Multi-Tab Navigation & Queue Isolation (`src/components/layout/AppSidebar.tsx`, `src/App.tsx`, `src/features/documents/`):**
  - Set `{ id: "images", label: "Images", icon: Image, available: true }` in `AppSidebar.tsx` (`Audio` and `Video` remain `available: false` with `"Soon"`).
  - Update `App.tsx` to keep both `<DocumentsPage isActive={activeCategory === "documents"} />` and `<ImagesPage isActive={activeCategory === "images"} />` mounted (hiding the inactive view with `hidden` / `aria-hidden`) so switching tabs mid-conversion **never** drops queue state or triggers unmount cancellation.
  - Pass `isActive` into `DocumentsPage` → `ConversionWorkspace` so `subscribeFileDrop` only processes drag/drop events when `isActive` is `true`, and update `useDocumentQueue`'s `clearQueue` / `cancelAll` to call `cancelJobs(ownActiveJobIds)` instead of global `cancelAllJobs()` so canceling documents never aborts active image jobs.
- [x] **Build the Images Converter Feature Module (`src/features/images/`):**
  - `use-image-queue.ts`: Manages queued image items (including `width`, `height`, `sourceFormat`, `sourceRole`, `targetFormat`, status, progress, output info, error state), shared batch `ImageConversionOptions` (`quality: 85`, `resizeMode: "original"`, `maxWidth` / `maxHeight` / `scalePercent`, `doNotUpscale: true`, `backgroundHex: "#ffffff"`, `stripMetadata: true`, `icoMultiSize: true`), `"Set all to"` bulk target assignment (applying a chosen target format across all compatible idle/queued rows where `sourceFormat !== target`), live Zero-Byte `Channel<JobProgressEvent>` handling, and scoped `cancelJobs` cancellation.
  - `ImageOptionsPanel.tsx`: Clean, restrained inline settings bar inside the queue card (respecting `AGENTS.md` UI rules—no nested card clutter, no decorative gradients, `min-h-11` mobile touch targets, accessible labels):
    - **Quality** control (`1–100`, e.g. quick presets / clean numeric input or select: `95 Best`, `85 Balanced`, `75 Compact`, `60 Small`, or custom `1–100`; subtly indicates it applies to `JPG` & `AVIF` outputs).
    - **Resize** control (`Original`, `Fit within (px)` with Width/Height inputs + `"Don't enlarge"` checkbox, `Scale (%)` `25% / 50% / 75%`).
    - **Background** selector (`White` `#FFFFFF` / `Black` `#000000` — shown/enabled when converting alpha-capable sources to `JPG` / `BMP`).
    - **Strip EXIF** toggle (`Strip EXIF & GPS` active by default).
  - `ImageQueueFileRow.tsx`: Displays filename, source format badge (`Two-Way` solid vs `HEIC Rescue` / `SVG Vector` dashed), **`3840 × 2160 · 4.2 MB`** dimensions + size metadata, `"Convert to"` `Select<ImageFormat>`, progress bar, inline errors, and `Cancel` / `Show in Folder` / `Remove` actions.
  - `ImageConversionWorkspace.tsx`, `ImageFormatCatalog.tsx` (`10 listed` formats + `Common Conversion Types`), and `ImagesPage.tsx` (`Image Converter` heading + `"Convert, resize, and optimize images locally on your device."` subtitle).
  - Add accessible Checkbox/Input/Toggle UI primitives under `src/components/ui/` only if needed, reusing existing Tailwind tokens and `Button`/`Select`/`Badge`/`Progress` primitives without adding new npm packages.

### Verification & Exit Criteria
- `npm run typecheck` (`tsc --noEmit`) and `npm run build` succeed with zero errors and zero `any` types.
- `cargo test --workspace` and `cargo check --package toolkit-core --target aarch64-linux-android` remain green.
- Visual & interaction verification (in browser preview / `tauri dev`):
  - Sidebar switches smoothly between `Documents` and `Images` (and mobile drawer `< 768px` works cleanly at `360px` width).
  - Switching tabs preserves queued items in both workspaces; drag-and-drop only enqueues files into the active tab.
  - `ImageFormatCatalog` displays all 10 formats (`8` solid two-way, `2` dashed input-only) and 5 common conversion pairs; `"Convert to"` dropdowns never show `HEIC`, `SVG`, or identity `X → X`.

---

## Phase 6 — End-to-End Stress Hardening, `README.md` Update & `v0.2.0` Production Windows Build

> **Session Prompt:** *"Read `AGENTS.md`, `docs/VISION.md`, `docs/ARCHITECTURE.md`, and `docs/IMAGE_IMPLEMENTATION_PLAN.md`, then implement Phase 6."*

### Objective
Harden edge cases across the full Document + Image suite, update documentation and version metadata to **`v0.2.0`**, verify CI workflows, and compile the production Windows `.exe` and NSIS setup installer with updated `SHA256SUMS.txt`.

### Implementation Tasks
- [x] **End-to-End & Edge-Case Hardening Suite (`crates/toolkit-core/tests/`):**
  - Add cross-cutting stress & regression tests verifying:
    - Misnamed real-world downloads (e.g., `WEBP` bytes named `photo.jpg`, `PNG` bytes named `avatar.jpeg`, `AVIF` bytes named `banner.png`) inspect and convert based on true magic bytes rather than extension.
    - Non-destructive output safety when converting same-stem inputs simultaneously (`photo.heic` + `photo.png` both targeting `JPG` in the same folder produce `photo.jpg` and `photo (1).jpg` with zero overwrite and zero leftover `.localconvert-*.tmp` or staging folders).
    - Mid-conversion cooperative cancellation on heavy `AVIF` / `SVG` / `HEIC` / `4K` resize jobs aborts promptly and purges `TempJobDir` completely.
    - Truncated/corrupted headers for every one of the 10 image formats return clean `MalformedImage` errors without panicking (`unwrap()`/`expect()` audit across `crates/toolkit-core/src/engines/image/`).
- [x] **Bump Version to `0.2.0`:**
  - Update workspace version from `0.1.0` to `0.2.0` in root `Cargo.toml`, `package.json`, and `src-tauri/tauri.conf.json` (updating `Cargo.lock` workspace member version cleanly via `cargo check`).
- [x] **Update Public `README.md` & CI Verification:**
  - Update `README.md` to reflect LocalConvert `v0.2.0` (**Offline Document & Image Converter**):
    - Update artifact filenames (`LocalConvert_0.2.0_x64-setup.exe`, `localconvert.exe`, `SHA256SUMS.txt`).
    - Add a concise **Supported Image Formats (v0.2 — 10 Formats, 72 Conversion Pairs)** section covering the 8 Core Two-Way formats (`PNG`, `JPG`, `WEBP`, `AVIF`, `GIF`, `BMP`, `TIFF`, `ICO`), 2 Input-Only formats (`HEIC`, `SVG`), and built-in offline resize, quality tuning, multi-size `.ico` generation, EXIF auto-orientation, and default EXIF/GPS metadata stripping.
  - Review `.github/workflows/ci.yml` and `.github/workflows/release.yml` to confirm `v0.2.0` builds and `aarch64-linux-android` checks require zero extra runner dependencies.
- [x] **Production Windows Release Build & Checksums *(Hold Git Tag/Push for User Approval)*:**
  - Run `npm run tauri build` to produce optimized LTO `localconvert.exe` and NSIS `LocalConvert_0.2.0_x64-setup.exe` (note: if running inside an offline sandbox where NSIS cache is unavailable, run the final bundling command outside the sandbox only if needed).
  - Generate `SHA256SUMS.txt` for `LocalConvert_0.2.0_x64-setup.exe` and `localconvert.exe` and report exact binary sizes in `docs/ARCHITECTURE.md` (Living Agent Log).
  - **Git Safety (`AGENTS.md`):** Do **not** commit, tag `v0.2.0`, push, or run `gh release create` unless explicitly requested by the user.

### Verification & Exit Criteria
- `npm run typecheck` and `npm run build` succeed with zero warnings/errors.
- `cargo test --workspace` passes 100% of Document and Image unit/integration tests.
- `cargo check --package toolkit-core --target aarch64-linux-android` passes with zero warnings/errors.
- Production `localconvert.exe` and `LocalConvert_0.2.0_x64-setup.exe` build cleanly with `SHA256SUMS.txt` generated.
- All 6 phases in `docs/IMAGE_IMPLEMENTATION_PLAN.md` are marked `[x] Completed`, and final binary sizing / packaging notes are recorded in `docs/ARCHITECTURE.md`.
