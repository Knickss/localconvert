# Architecture & Android-Readiness Playbook

> **Living Engineering Document:** This file defines the technical architecture of **Toolkit** with a specific mandate: **prevent Windows-only shortcuts today from becoming painful rewrites when shipping the Android version later.**
>
> **Instruction for All Coding Agents:** Read this entire document before adding crates, native C/C++ dependencies, Tauri commands, file I/O paths, or UI workflows. Whenever you discover a new cross-platform constraint, format quirk, or architectural trade-off during development, **append a dated note to Section 7 (Living Agent Log)**.

---

## 1. High-Level Workspace Architecture

To guarantee that business logic stays portable to Android (`aarch64-linux-android`, `armv7-linux-androideabi`, `x86_64-linux-android`), **processing logic must never live directly inside `src-tauri/`**.

Instead, the repository is divided into strict layers:

```text
toolkit/
├── docs/
│   ├── VISION.md                  # Product vision, roadmap, and Iteration 1 format catalog
│   └── ARCHITECTURE.md            # Cross-platform architecture & living agent notes (this file)
├── crates/
│   ├── toolkit-core/              # 100% Cross-Platform Rust Core (ZERO tauri or Win32 APIs!)
│   │   ├── src/formats/           # Magic-byte + extension detection, 12-format registry, capability matrix
│   │   ├── src/ir/                # Unified Intermediate Document AST (DocumentIR)
│   │   ├── src/engines/           # Tier 1 native/FFI converters & traits for pluggable engines
│   │   ├── src/jobs/              # Async/thread-pool scheduler, cancellation tokens, progress events
│   │   └── src/io/                # Stream/Seek abstractions & self-cleaning temp workspace manager
│   └── toolkit-desktop-ext/       # Optional desktop-only adapters (external CLI bridges, Explorer hooks)
├── src-tauri/                     # Thin Tauri v2 Shell (IPC commands, capabilities, OS storage glue)
└── src/                           # React + TypeScript + Vite + Tailwind CSS + shadcn/ui
    ├── components/ui/             # Touch- & pointer-safe shadcn/ui primitives
    ├── features/                  # Tool modules (documents/, pdf/, scrubber/, crypto/, hash/, qr/)
    └── lib/platform/              # Frontend PlatformBridge (file pickers, share/reveal, viewport hooks)
```

### The Golden Compilation Rule
`crates/toolkit-core` must compile cleanly for `aarch64-linux-android` at every milestone—even while we are only shipping the Windows `.exe`. Running `cargo check --package toolkit-core --target aarch64-linux-android` catches accidental Windows-only dependencies immediately.

---

## 2. Trap #1: The Document Engine Trap (Desktop CLI Subprocesses vs. Android Sandbox)

### Why This Is a Major Trap
Web services like CloudConvert support document conversions by running massive Linux server suites—**LibreOffice Headless**, **TeX Live**, and **Pandoc** (~2+ GB combined).

If we build Windows Iteration 1 by shelling out to `Command::new("soffice.exe")`, `pdflatex.exe`, or `pandoc.exe`:
1. **Desktop bloat:** Bundling full LibreOffice + TeX Live turns a 10 MB `.exe` into a >1 GB installer.
2. **Hard Android blocker:** Starting in Android 10 (API 29+), Android's SELinux `W^X` policy **blocks executing standalone CLI binaries** from writable directories, and LibreOffice Headless / TeX Live cannot be shipped inside a lightweight Android APK.

### Crucial Android Distinction & Why Format Pruning Matters
1. **CLI Binaries Are Blocked, Native Rust / `.so` Libraries Are Allowed:** Android forbids spawning arbitrary standalone `.exe`/ELF subprocesses, *but* natively allows pure-Rust crates and permissively licensed C/C++ libraries compiled via Android NDK (`cargo-ndk`) into `.so` shared libraries.
2. **Zero Legacy C++ / GPL Bloat via Curated Format Scope:** By pruning 11 dead/regional formats (`SDW`, `LWP`, `WPS`, `ABW`, `ZABW`, `DOT`, `WPD`, `HWP`, `HWPX`, `DJVU`, `RST`), we eliminate legacy C++ decoders (`libwpd`, `libwps`, `libstaroffice`) and GPL-encumbered `DjVuLibre`. Every single remaining format can be handled cleanly in **Pure Rust** (plus optional permissively licensed **Pdfium**)!

### Our Solution: Pluggable Conversion Architecture + `DocumentIR` (8 Core + 4 Input-Only)

1. **Unified Intermediate Document Representation (`DocumentIR`):**
   * Instead of writing $12 \times 8$ pairwise converters by hand, structured formats parse into a unified `DocumentIR` (metadata, styled paragraphs, headings, inline runs, tables, lists, embedded images, page breaks, math blocks, footnotes) and serialize out to our **8 Core Output Writers** (`PDF`, `DOCX`, `ODT`, `RTF`, `HTML`, `MD`, `TXT`, `TEX`).
   * $12$ readers + $8$ writers yields full cross-conversion coverage with clean, testable code.

2. **Tier 1 — Portable Embedded Engines (100% Windows + Android Parity):**
   * **Core Markup, Text & Open-XML Formats (`DOCX`, `ODT`, `RTF`, `HTML`, `MD`, `TXT` — Two-Way):**
     * Handled in pure Rust (`zip`, `quick-xml`, `pulldown-cmark`, HTML DOM parsers, RTF lexer/emitter, and OpenXML / ODF readers & writers).
   * **Offline PDF Typesetting & LaTeX (`* → PDF`, `TEX ↔ DocumentIR`, `TEX → PDF`):**
     * Use **Typst** (`typst` + `typst-pdf` in pure Rust) paired with `mitex` (LaTeX-to-Typst transpilation in Rust) instead of a 4 GB TeX Live installation. Typst compiles natively to both Windows and Android and renders print-ready PDFs with math, tables, and pagination in milliseconds.
   * **PDF Inspection & Reconstruction (`PDF → DOCX / ODT / HTML / MD / RTF / TXT / TEX`):**
     * Pure-Rust PDF object/text parsers (`lopdf` / `pdf-extract`) and/or FFI-linked **Pdfium** (`pdfium-render`, using `pdfium.dll` on Windows and `libpdfium.so` on Android; Apache-2.0/BSD licensed) for accurate glyph coordinates, paragraph/table grouping, and embedded image extraction.
   * **Input-Only Rescue Formats (`DOCM`, `DOTX`, `DOC`, `PAGES` → Core Outputs):**
     * **`DOCM` & `DOTX`:** Share the exact pure-Rust `DOCX` OpenXML ZIP reader while automatically ignoring/stripping `vbaProject.bin` macro payloads for safe output.
     * **`DOC` (Word 97–2003 Binary):** Read via the pure-Rust `cfb` (OLE2 Compound File Binary) crate by parsing the Word `FIB` (File Information Block) and `PieceTable` text/style streams into `DocumentIR`.
     * **`PAGES` (Apple Pages):** Read via pure-Rust `zip`: supports extracting the embedded `QuickLook/Preview.pdf` directly for instant high-fidelity `PAGES → PDF` rescue, plus Snappy-compressed `.iwa` Protobuf text/structure extraction into `DocumentIR` for editable `PAGES → DOCX / TXT / MD`.

3. **Tier 2 — Optional Desktop Power Adapters (`toolkit-desktop-ext`):**
   * Implemented via the same `ConversionEngine` trait, Windows can *optionally* detect if the user already has local installations of **LibreOffice**, **Microsoft Word**, or **Pandoc** to offer an optional *"Desktop High-Fidelity Layout Engine"* toggle for complex legacy `.doc` or macro layouts—without ever making the core app depend on them.

4. **Dynamic Runtime Capability Matrix (Never Hardcode Pairs in React):**
   * The frontend calls `invoke("get_conversion_matrix")` at startup.
   * Rust returns every supported `(source_format, target_format, role: TwoWay | InputOnly, engine_tier, configurable_options)` available on the current OS—ensuring input-only formats (`DOC`, `DOCM`, `DOTX`, `PAGES`) never appear in target dropdowns and Android/Windows UI stays 100% synchronized with backend capabilities.

---

## 3. Trap #2: Windows File Paths (`D:\...`) vs. Android Scoped Storage (`content://...`)

### Why This Is a Trap
On Windows, file pickers and drag-and-drop give raw paths like `D:\Documents\report.docx`, and naive code passes `String` paths everywhere and calls `std::fs::File::open(&path)`.
On Android 10–15+, **Scoped Storage (SAF)** returns opaque content URIs (`content://com.android.providers.downloads.documents/...`). `std::fs::File::open("content://...")` **will fail with `FileNotFound`**!

### Our Solution: Input/Output Handles & Managed Staging Workspace
1. **Abstract File Descriptors (`InputSource` / `OutputTarget`):**
   * All Tauri commands accept a platform-neutral `FileDescriptor` struct (holding either a native `path` on desktop or a `uri` + display filename + byte size on Android).
2. **Seekable Temp Workspace for Archive Formats:**
   * Formats like `PDF`, `DOCX`, `DOCM`, `DOTX`, `ODT`, and `PAGES` require **random-access seeking (`Read + Seek`)** (ZIP central directories live at the *end* of the file; PDF `xref` tables live at the *end* of the file).
   * On Windows, `InputSource` opens `std::fs::File` directly (zero copy).
   * On Android, `InputSource` converts the `content://` URI via Android `ContentResolver` into a native `ParcelFileDescriptor` (`File::from_raw_fd`) when seekable, or streams it once into the app's private sandboxed cache directory (`app_cache_dir()/staging/<job_id>/`).
3. **RAII Auto-Purge Guard (`TempJobDir`):**
   * Every conversion job gets an isolated staging directory wrapped in a Rust `Drop` guard. Whether a job succeeds, fails, or is canceled, intermediate files are immediately unlinked on `Drop`—and on startup, any orphaned staging folder from a power loss is swept clean.

---

## 4. Trap #3: IPC Memory Bottlenecks, Concurrency & Mobile Lifecycle

### 1. The Zero-Byte IPC Rule
* **Never** serialize raw file bytes (`Vec<u8>`, `Uint8Array`, or Base64 strings) across Tauri `invoke()` JSON calls. Passing a 150 MB PDF over WebView IPC balloons memory 3–4× and crashes Android System WebView.
* **Rule:** Only lightweight control payloads, file handles/URIs, and progress structs (`{ job_id, percent, stage }`) cross the JS ↔ Rust bridge (using Tauri v2 `Channel` streaming for high-frequency progress updates).

### 2. Platform-Tuned Job Concurrency (`JobScheduler`)
* Converting 20 documents across 16 threads is great on a desktop Ryzen/Core CPU with 32 GB RAM, but running 8 heavy PDF rasterizations simultaneously on an Android phone triggers Android's **LMKD (Low Memory Killer Daemon)** and terminates the app immediately.
* `JobScheduler` must configure worker concurrency via a `PlatformResourceProfile`:
  * **Windows Desktop:** `max(1, logical_cpus - 1)` concurrent jobs.
  * **Android Mobile:** `1` to `2` concurrent heavy jobs, bounded chunk buffers (`64 KB–256 KB` streaming buffers).

### 3. Cooperative Cancellation & Android Background Execution
* Every long-running loop in `toolkit-core` must check a `CancellationToken` between pages/chunks so clicking **Cancel** stops CPU/disk work immediately rather than letting orphaned threads run.
* **Android Foreground Service Hook:** On Windows, minimizing the app keeps threads running normally. On Android, switching apps suspends background execution within seconds. Because all conversions go through `JobScheduler`, our Android target will attach a thin Android **Foreground Service** notification whenever `active_jobs > 0` so multi-file batches finish reliably even if the user switches apps.

---

## 5. Trap #4: Font Availability in Offline Document Conversion

### Why This Breaks on Android
When converting `DOCX`, `HTML`, `MD`, `RTF`, or `TEX` → `PDF` on Windows, developers often rely on `C:\Windows\Fonts` (`Arial`, `Calibri`, `Times New Roman`, `Consolas`, `Segoe UI`).
**Android does not have Microsoft Windows fonts** (typically only `Roboto` and `Noto` variants, often in vendor-specific paths). Assuming system fonts exist causes missing glyphs (`□□□` tofu boxes), broken line wrapping, or panics on Android.

### Our Solution: `FontProvider` + Bundled Metric-Compatible Fallback Fonts
* `toolkit-core` resolves fonts through a `FontProvider` trait:
  1. Embedded fonts inside the source document itself (e.g., embedded fonts in `DOCX`/`ODT`/`PDF`).
  2. Compact bundled open-source metric-compatible fallback fonts (e.g., Liberation Sans/Serif/Mono or Inter + JetBrains Mono) packaged directly as app resources so baseline Latin/math PDF rendering looks **identical** on Windows and Android offline.
  3. Optional OS system font scanning (`C:\Windows\Fonts` on Windows, `/system/fonts` on Android) for CJK and regional scripts.

---

## 6. Trap #5: Future Roadmap Traps to Pre-Empt Now

Even though Iteration 1 is Document Conversion, keep these rules intact so future modules slot in cleanly:

1. **Audio & Video (`MediaEngine` Trait):**
   * Never scatter `Command::new("ffmpeg")` calls outside an adapter crate. Define a `MediaEngine` trait in `toolkit-core`: Windows can use an `ffmpeg.exe` sidecar (or `ffmpeg-next`), while Android implements the trait via JNI-linked FFmpeg `.so` libraries or Android `MediaCodec`.
2. **PDF Redaction Integrity:**
   * True redaction must parse and rewrite PDF content streams to delete underlying text/image operators inside the bounding box *and* strip incremental-save revisions + XMP metadata—never draw an opaque rectangle over live text.
3. **Secure File Shredder Honesty on SSDs & Android Flash:**
   * Modern NVMe SSDs and Android UFS/eMMC flash controllers use Copy-on-Write wear-leveling; logical overwrites do not guarantee physical NAND block erasure, and Android SAF `content://` URIs disallow block-level in-place overwriting. Keep shredder capabilities behind a `ShredCapability` check and surface transparent UX warnings recommending **Local File Encryption** before storing files on flash/cloud media.
4. **Frontend UI Rules (`shadcn/ui` + Tailwind):**
   * Isolate OS calls (`pickFiles`, `pickOutputFolder`, `revealOrShareOutput`) behind `src/lib/platform/bridge.ts` (e.g., *"Show in File Explorer"* on Windows maps to *"Share / Save to Downloads"* on Android).
   * Support Android incoming **Share Intents** (`ACTION_SEND` / `ACTION_VIEW`) through the exact same `enqueueFiles()` store action as Windows drag-and-drop.
   * No hover-only actions (`:hover` without touch trigger), no right-click-only actions, minimum `44px` touch targets on mobile breakpoints, use `100dvh` (not `100vh`), and respect `env(safe-area-inset-*)`.

---

## 7. Living Agent Log & Cross-Platform Notes

> **How to Use This Section (Required for All Agents):**
> Whenever you implement a feature, evaluate a Rust crate, bind a C library, or uncover an OS/format edge case that affects performance, security, or future Android compatibility, add a concise entry below using the format:
> `### [YYYY-MM-DD] Topic — Short Summary`
> Include: **Context**, **Decision / Constraint**, and **Android Impact**.

### [2026-12-14] Architecture Baseline — Workspace Split & Cross-Platform Core
* **Context:** Project initialized targeting Tauri v2 + Rust + React/TypeScript + Tailwind + `shadcn/ui`, shipping Windows `.exe` first and Android `.apk`/`.aab` next.
* **Decision / Constraint:**
  * All portable conversion logic will reside in `crates/toolkit-core` with zero dependencies on `tauri` or Windows-specific crates (`windows-sys`, `winapi`).
  * Conversions will use a `DocumentIR` intermediate AST + pluggable `ConversionEngine` traits + Typst (`typst-pdf`) for native pure-Rust PDF typesetting rather than relying on heavyweight CLI installations like LibreOffice or TeX Live.
* **Android Impact:** Prevents hitting Android 10+ SELinux `W^X` CLI execution blocks, prevents Scoped Storage `content://` path failures, and ensures the React frontend dynamically queries supported format pairs at runtime.

### [2026-12-14] Iteration 1 Format Pruning — 23 CloudConvert Formats Trimmed to 8 Core + 4 Input-Only
* **Context:** Audited CloudConvert's 23 document formats against real-world modern usage, cross-platform library maturity, and open-source license compatibility.
* **Decision / Constraint:**
  * **8 Core Two-Way Formats (`Input ↔ Output`):** `PDF`, `DOCX`, `ODT`, `RTF`, `HTML`, `MD`, `TXT`, `TEX`.
  * **4 Input-Only Rescue Formats (`Input → Core Output`):** `DOC`, `DOCM`, `DOTX`, `PAGES` (never exposed as target output formats).
  * **11 Dropped Formats:** `SDW`, `LWP`, `WPS`, `ABW`, `ZABW`, `DOT`, `WPD`, `HWP`, `HWPX`, `DJVU`, `RST`. Do **not** pull in C++ legacy filter libraries (`libwpd`, `libwps`, `libstaroffice`) or GPLv2 `DjVuLibre`.
* **Android Impact:** Eliminates legacy C++ NDK cross-compilation headaches and GPL license contamination; allows the entire Tier 1 document engine to build cleanly in **Pure Rust** (plus optional Apache/BSD-licensed Pdfium `.dll`/`.so`) across Windows and Android.

### [2026-12-21] Phase 1 Foundation — Pure-Rust ZIP Sniffing & Strict Offline Capabilities
* **Context:** Scaffolded the Cargo workspace (`toolkit-core`, `toolkit-desktop-ext`, `src-tauri`), Vite + React 19 + TypeScript + Tailwind v3.4 + `shadcn/ui` frontend, platform icon bundles, and Tauri v2 offline capability configuration.
* **Decision / Constraint:**
  * Configured `zip` v2 in `crates/toolkit-core/Cargo.toml` with `default-features = false, features = ["deflate"]` (resolved to `zip 2.6.1` backed by `flate2` + pure-Rust `miniz_oxide`) to avoid C `bzip2-sys`/`zstd-sys` build dependencies.
  * Implemented extension-independent container sniffing in `toolkit-core::formats` reading bounded `[Content_Types].xml`, `mimetype`, `META-INF/manifest.xml`, `content.xml`, and `index.xml` entries (capped at 256 KB) and prioritizing `word/vbaProject.bin` so macro-enabled `.docm` files are detected as `Docm` even if renamed to `.docx`.
  * Scoped `src-tauri/capabilities/default.json` to `["core:default", "dialog:default", "fs:default", "opener:allow-reveal-item-in-dir"]` instead of `opener:default` (which would enable opening external URLs) and locked `tauri.conf.json` CSP to local/IPC/asset origins only.
  * Verified the workspace on Rust 1.100.1; note that Rust 1.100 emits `cargo::unused_dependencies` warnings by default, so unused `serde_json` was removed from `toolkit-core` while `toolkit-desktop-ext` remains wired in `src-tauri` for upcoming desktop engine discovery.
  * Used Tailwind CSS v3.4 pure-JS PostCSS pipeline with `tailwind.config.ts` and `.dark` class CSS variables to match `shadcn/ui` conventions without native `@tailwindcss/oxide` binary overhead.
* **Android Impact:** `cargo check --package toolkit-core --target aarch64-linux-android` succeeds with zero warnings and zero errors without an Android NDK C compiler, and Tauri icon generation emitted Android `mipmap-*` adaptive launcher resources alongside Windows `.ico` bundles.

### [2026-12-21] Phase 2 UI Shell — Theme, PlatformBridge & Responsive Documents Workspace
* **Context:** Implemented the dark-default React UI shell, `PlatformBridge` OS boundary, touch-safe `shadcn/ui` primitives (`Select`, `Sheet`, `Progress`), CloudConvert-inspired Documents dropzone/queue workspace, and runtime `get_conversion_matrix`-driven Format Catalog without adding npm dependencies or modifying `src-tauri/`.
* **Decision / Constraint:**
  * Because `src-tauri/tauri.conf.json` enforces a strict CSP (`default-src 'self'`) without `'unsafe-inline'` for scripts, theme initialization keeps `<html lang="en" class="dark">` in `index.html` and runs `applyThemeToDocument(getInitialTheme())` synchronously in `src/main.tsx` before mounting React—avoiding white flash without loosening CSP. Added `color-scheme: light` / `color-scheme: dark` in `src/index.css` so native scrollbars follow the theme.
  * Isolated `@tauri-apps/plugin-dialog`, `@tauri-apps/plugin-fs`, `@tauri-apps/plugin-opener`, and `@tauri-apps/api/webview` exclusively inside `src/lib/platform/bridge.ts`. Native `stat()` calls are wrapped in `try/catch` (`sizeBytes: null` on failure) and never read file contents; browser preview mode uses metadata-only `<input type="file">` and drag-drop listeners with a fallback preview matrix gated strictly by `!isTauri()`.
  * Built `Select` with `createPortal(..., document.body)` fixed positioning and full keyboard/listbox support to avoid clipping inside bordered containers, paired with a mobile `Sheet` drawer (`< 768px`), tap-to-inspect Format Catalog badges (no hover-only tooltips), and `min-h-11` touch targets across mobile breakpoints.
  * Phase 2's queue runner simulates progress/cancellation cleanly with tracked timers and writes no files to disk; Phase 6 replaces it with live Zero-Byte IPC against `JobScheduler`.
* **Android Impact:** Zero direct desktop-only Tauri plugin imports exist in React views, all interactive elements meet touch-target and safe-area (`100dvh`, `env(safe-area-inset-*)`) rules down to `360px` width, and `PlatformBridge` is structured to map `revealOutputFile` and file/folder pickers directly to Android Share/SAF adapters.

### [2026-12-21] Phase 3 Text, Markup & Typesetting Converters — Pure-Rust Engines & Direct `html5ever` Arena
* **Context:** Implemented full two-way `DocumentReader` and `DocumentWriter` engines for `TXT`, `MD`, `HTML`, `RTF`, and `TEX` in `crates/toolkit-core/src/engines/`, wired all `5 × 4 = 20` pairs via `ConverterRegistry::with_builtin_engines()`, and added an integration test suite verifying encoding decoding, escaping, embedded data-URI images, and cross-format round-trips.
* **Decision / Constraint:**
  * Added only `base64 = "0.23"`, `encoding_rs = "0.8"`, `html5ever = "0.40"`, and `pulldown-cmark = { version = "0.13", default-features = false }` to `toolkit-core`—reusing `base64 0.23.1` and `html5ever 0.40.1` already locked in `Cargo.lock` instead of pulling `scraper`/`selectors`/`cssparser`.
  * Implemented a safe index-based `RefCell<Vec<DomNode>>` `TreeSink` directly against `html5ever 0.40` (note that `string_cache::atom::Atom` shadows `str::eq_ignore_ascii_case` and `str::to_ascii_lowercase`, requiring explicit `str::...` calls).
  * Built a pure-Rust RTF 1.9 reader/writer with `encoding_rs` codepage decoding for buffered `\'hh` runs, signed 16-bit `\uN` surrogate-pair recombination with `\uc` fallback skipping, `\fonttbl` monospace/codepage detection, `{\*\fldinst HYPERLINK}` link handling, and `\trowd`/`\cell`/`\row` tables.
  * Built a structural recursive-descent LaTeX reader/writer that preserves raw `%` comments inside `verbatim`/`lstlisting`/`minted` environments, shifts section levels when `\chapter` is present, supports `longtable`/`booktabs`/`tabular` tables and `\multicolumn`, and escapes/unescapes all 10 LaTeX special characters.
  * Note for Windows sandbox builds: when `link.exe` is not on the default shell `PATH`, sourcing MSVC's `vcvars64.bat` enables local compilation and linking cleanly inside the sandbox.
* **Android Impact:** All 4 new dependencies are 100% pure Rust (zero C/C++ or NDK dependencies), `cargo check --package toolkit-core --target aarch64-linux-android` compiles cleanly with zero warnings, and all 5 engines check `CancellationToken` cooperatively on long loops/chunked reads.

### [2026-12-21] Phase 4 Office & Rescue Document Converters — Pure-Rust OOXML, ODF, OLE2 & iWork Engines
* **Context:** Implemented two-way `DOCX` and `ODT` readers/writers plus input-only rescue readers for `DOCM`, `DOTX`, `DOC`, and `PAGES` in `crates/toolkit-core/src/engines/`, wired all `7 × 6 + 4 × 7 = 70` non-PDF pairs in `ConverterRegistry::with_builtin_engines()`, and verified package compliance, macro stripping, piece-table decoding, and `.iwa` extraction.
* **Decision / Constraint:**
  * Added only `cfb = "0.14"`, `quick-xml = "0.42"`, and `snap = "1.1"` (`snap 1.1.2` locked with zero transitive dependencies) to `toolkit-core`. Note that `snap` includes a pure-Rust `build.rs` script, so Windows builds running `cargo check --target aarch64-linux-android` also require `vcvars64.bat` on `PATH` to link the host build script.
  * **`quick-xml 0.42` API quirks:** `Reader::from_str(xml)` returns `Reader<&[u8]>`, `BytesText::xml10_content()` returns `Cow<'_, str>` directly (infallible), entity/character references arrive as separate `Event::GeneralRef(BytesRef)` events rather than inside `Event::Text`, and attribute decoding uses `attr.normalized_value(XmlVersion::Implicit1_0)` (since `unescape_value()` is deprecated in `0.42`). Added `xml_util::sanitize_xml_chars` to strip illegal XML 1.0 control bytes rescued from legacy binary `.doc`/`.pages` files before writing `.docx`/`.odt`.
  * **Container sniffing ordering fix:** Moved `is_zip_signature(&prefix)` before the 1 KB `%PDF-` magic scan in `toolkit-core::formats::detect_format` so compact `.pages` ZIP archives carrying `QuickLook/Preview.pdf` near the start of the container are never misclassified as `PDF`.
  * **OOXML & ODF compliance:** `DocxReader`/`DocmReader`/`DotxReader` ignore `word/vbaProject.bin`, `word/vbaData.xml`, macro/template/OLE/ActiveX relationships, tracked `<w:del>` deletions, and `<mc:Fallback>` duplicates; `OdtWriter` writes `mimetype` as entry `0` with `CompressionMethod::Stored` and preserves multi-space/indentation runs via `<text:s text:c="N"/>` and `<text:tab/>`.
  * **Legacy `.doc` & Apple `.pages`:** `DocReader` reads `[MS-DOC]` FIB/`Clx` (`Prc` + `Pcdt`) compressed CP1252 and UTF-16LE piece tables plus best-effort `STSH`/`PAPX`/`CHPX` FKP formatting and `\x05SummaryInformation`, returning `MalformedDocument` on encrypted (`fEncrypted`) files. `PagesReader` decodes Apple's CRC-less 4-byte Snappy `.iwa` chunks (with standard framed CRC fallback), reads `ArchiveInfo`/`DocumentArchive`/`TSWP.StorageArchive` via a zero-codegen bounds-checked Protobuf wire reader, skips preview thumbnails under `Data/*`, falls back to legacy iWork '09 `index.xml`, and exposes `extract_quicklook_preview_pdf()` for Phase 5's `PAGES → PDF` fast path.
* **Android Impact:** `cfb`, `quick-xml`, and `snap` are 100% pure Rust (zero C/C++ or NDK dependencies), and `cargo check --package toolkit-core --target aarch64-linux-android` compiles cleanly with zero warnings and zero errors.

### [2026-12-21] Phase 5 Offline PDF Engine — Pure-Rust Typst/MiTeX Writer, Bundled Fonts & lopdf Layout Reconstruction
* **Context:** Implemented `FontProvider` (`DefaultFontProvider`), `* → PDF` via in-memory Typst + `mitex`, the `PAGES → PDF` `QuickLook/Preview.pdf` fast path (`PagesToPdfEngine`), and `PDF → DocumentIR` via `lopdf` in `crates/toolkit-core`, completing all **88** conversion pairs in `CapabilityMatrix`.
* **Decision / Constraint:**
  * Added `image = { version = "0.25", default-features = false, features = ["png", "jpeg", "gif", "webp"] }`, `lopdf = { version = "0.48", default-features = false }`, `mitex = "0.2.4"`, `notosans = "0.1"`, `typst = "=0.15.1"`, `typst-assets = { version = "=0.15.1", features = ["fonts"] }`, `typst-layout = "=0.15.1"` (required directly because `PagedDocument` lives in `typst_layout`), and `typst-pdf = "=0.15.1"`.
  * **Zero-NDK `psm` shim (`crates/psm-pure`):** `typst-eval` pulls in `stacker 0.1.25 -> psm 0.1.32`, whose `build.rs` runs `cc::Build` on assembly files and fails `cargo check --target aarch64-linux-android` without an Android NDK C compiler. Patched `psm` via `[patch.crates-io]` in root `Cargo.toml` to `crates/psm-pure`, a `#![no_std]` zero-build-script shim matching `psm`'s safe `no`-branch macro surface plus a pure-Rust `stack_pointer()` (`core::arch::asm!` on `x86_64`/`aarch64`, `MaybeUninit` fallback elsewhere) so `stacker`'s Windows Win32 Fiber backend still compiles and works natively.
  * **Offline `FontProvider` (`src/fonts.rs`):** Bundles `Noto Sans` (SIL OFL 1.1) plus `typst-assets` fonts (`Libertinus Serif`, `New Computer Modern` / Math, `DejaVu Sans Mono`) in `FontBook` first, followed by pure-`std::fs` lazy scanning of OS font directories (Windows `%SystemRoot%\Fonts` + user fonts, Android `/system/fonts` + `/product/fonts` + `/system_ext/fonts`, Unix standard paths) capped at 64 MB per file with no `windows-sys` dependency.
  * **Typst 0.15 API & safe emission (`engines/pdf/writer.rs`):** Uses `FileId::new(RootedPath::new(VirtualRoot::Project, VirtualPath::new(...)?))` with fixed bounded `/assets/img_N.ext` paths so batch jobs never leak toward `FileId`'s 65,535 global interner limit. Emits literal text via `#("...")` string coercion to eliminate markup injection, validates/decodes images before embedding (falling back to alt captions for truncated stubs), runs `mitex::convert_math` with raw-literal retry fallback on exotic LaTeX macros, enforces `PageSize` (`A4`/`Letter`) and `margin_pt`, and exports tagged PDF (`PdfOptions { tagged: true, .. }`).
  * **`lopdf 0.48` quirks & reconstruction (`engines/pdf/cmap.rs`, `reader.rs`, `layout.rs`):** `Object::Real` holds `f64` (cast to `f32`); `decode_text_string` decodes `PDFDocEncoding`/`UTF-16BE`/`UTF-8`; `PdfReader` handles encryption detection (attempting empty-password decryption before returning `ToolkitError::EncryptedPdf`), `/ToUnicode` UTF-16BE CMaps + `WinAnsi`/`MacRoman`/`Standard`/`Differences` fallbacks, `/ActualText` marked-content deduplication, bounded recursive Form XObject traversal, JPEG/Flate/CMYK/1-bit/SMask PNG image extraction, and `ToolkitError::ScannedPdfNoTextLayer` detection. Geometric layout reconstruction joins wrapped paragraphs, infers `H1`–`H3`, separates bullet/numbered lists (including nested lists) before table column clustering, groups monospace code blocks, and interleaves page images with `PageBreak`s.
* **Android Impact:** `cargo check --package toolkit-core --target aarch64-linux-android` passes with zero warnings and zero errors without an Android NDK C compiler, and bundled fonts guarantee identical baseline Latin/monospace/math PDF output offline on Android and Windows. Note: on future Android NDK builds, if deeply nested Typst expressions ever need dynamic stack switching, the real `psm` crate can be gated back in when the NDK toolchain is configured.

### [2026-12-21] Phase 6 Batch Job Scheduler & Live Zero-Byte IPC — Stdlib Pool, Atomic Cross-Volume Commit & Lazy Fonts
* **Context:** Connected `toolkit-core`'s full 88-pair conversion engine to the React frontend through a bounded multi-core `JobScheduler`, Zero-Byte Tauri v2 IPC (`inspect_files`, `start_batch_conversion` with `Channel<JobProgressEvent>`, `cancel_job`, `cancel_all_jobs`, `reveal_in_folder`), magic-byte file inspection, and non-destructive atomic output writing.
* **Decision / Constraint:**
  * Built `JobScheduler` in `crates/toolkit-core/src/jobs/mod.rs` purely with `std::thread`, `Mutex`, and `Condvar` (zero new Cargo dependencies) bounded by `PlatformResourceProfile`: desktop uses `max(1, logical_cpus - 1)` workers with `256 KB` buffers; mobile (`android`/`ios`) uses `(logical_cpus / 4).clamp(1, 2)` workers with `64 KB` buffers.
  * Made `PdfWriter::default()` initialize `DefaultFontProvider::global()` lazily via `OnceLock` so constructing `ConverterRegistry::with_builtin_engines()` during Tauri `.setup()` never blocks app launch scanning `C:\Windows\Fonts`.
  * Added `ConverterRegistry::convert_with_progress()` for live stage/percentage callbacks, keeping `convert()` as a zero-overhead delegating wrapper.
  * **Windows cross-volume rename & case-insensitive collisions:** `commit_staged_file_atomically` writes through a unique sibling temporary file in the destination directory (fast `fs::rename` when same-volume, falling back to cooperatively canceled chunked copy across volumes) with an RAII cleanup guard before atomic final rename; `BufWriter<File>` on the staged file is explicitly flushed and dropped first so Windows file locks never block the commit. `normalize_path_reservation_key` lowercases path components on Windows so parallel workers converting `Report.md` and `report.md` into the same folder never collide.
  * Routed `revealOutputFile` in `src/lib/platform/bridge.ts` through the `reveal_in_folder` Tauri command (`tauri_plugin_opener::OpenerExt::reveal_item_in_dir`) and tracked per-submission `activeJobId` on the frontend queue to prevent stale progress events after cancel, remove, or retry.
  * Sweeps both `app_cache_dir()/localconvert-staging` and `default_staging_root()` on startup, and calls `scheduler.cancel_all()` on `RunEvent::Exit`.
* **Android Impact:** `toolkit-core` remains 100% pure cross-platform Rust with zero `tauri` or Windows-only crates, `cargo check --package toolkit-core --target aarch64-linux-android` compiles cleanly with zero warnings, and `PlatformResourceProfile::mobile()` is already wired via `cfg(any(target_os = "android", target_os = "ios"))`. Note: `src/lib/ipc/conversion.ts` uses `Channel<JobProgressEvent>` with zero raw file bytes crossing IPC, and `reveal_in_folder` remains isolated behind `PlatformBridge` for future Android Share/SAF mapping.

### [2026-12-21] Phase 7 Production Windows Build & Release Pipeline — LTO Release Sizing, NSIS Bundling & CI Guards
* **Context:** Tuned the workspace release profile, configured Windows NSIS installer metadata in `src-tauri/tauri.conf.json`, added GitHub Actions CI (`ci.yml`) and release (`release.yml`) workflows, created `README.md`, built the production Windows release artifacts, and generated `SHA256SUMS.txt` (holding git push/tag/`gh release create` for user confirmation).
* **Decision / Constraint:**
  * Added `[profile.release]` (`lto = true`, `codegen-units = 1`, `strip = true`, intentionally omitting `panic = "abort"` so `catch_unwind` inside `typst`/`tauri` stays intact) to the root `Cargo.toml`. On Rust 1.100.1 / MSVC, the full fat LTO link takes ~6–9 minutes and produces a `60,983,296`-byte (`58.16 MiB`) standalone `localconvert.exe` (reflecting bundled fonts and embedded Typst/MiTeX/lopdf engines), which NSIS LZMA compresses down to an `18,237,618`-byte (`17.39 MiB`) `LocalConvert_0.1.0_x64-setup.exe`.
  * Scoped Windows bundle targets to `["nsis"]` with `installMode: "currentUser"`, `compression: "lzma"`, and Vault Emerald `icons/icon.ico` for installer/uninstaller icons, leaving `src-tauri/capabilities/default.json` and the strict offline CSP untouched. WebView2 uses Tauri's default `downloadBootstrapper` (silent) install mode for legacy Windows machines lacking WebView2; Windows 10/11 already include WebView2, and the installed app itself makes zero network requests.
  * **First-run NSIS bundler download:** `tauri-bundler` fetches `nsis-3.13.zip` and `nsis_tauri_utils-v0.6.1/nsis_tauri_utils.zip` on first run and caches them under `%LOCALAPPDATA%\tauri`; restricted offline build sandboxes fail the bundling step with DNS/network errors after compiling `localconvert.exe`.
  * **CI ordering & identifier note:** In `.github/workflows/ci.yml` and `release.yml`, `npm run build` must run before `cargo test --workspace` on `windows-latest` so `../dist` exists for `tauri::generate_context!()`. Note that Tauri CLI 2.13.1 warns that bundle identifier `com.localconvert.app` ends with `.app` (relevant only if macOS bundles are added later).
* **Android Impact:** `crates/toolkit-core` remains unchanged and strictly pure cross-platform Rust; `.github/workflows/ci.yml` now enforces `cargo check --package toolkit-core --target aarch64-linux-android` on both `ubuntu-latest` and `windows-latest` for every push and pull request.

### [2026-12-27] Iteration 2 Phase 1 — Image Format Registry, Sniffing & Header Probing
* **Context:** Established the Iteration 2 image domain strictly inside `crates/toolkit-core` (`formats/image.rs`, `engines/image/mod.rs`, and `ToolkitError` image variants) without touching `src-tauri/` or `src/` or disturbing any Iteration 1 document behavior (12 doc formats, 88 pairs).
* **Decision / Constraint:**
  * Added only two already-locked pure-Rust dependencies to `crates/toolkit-core/Cargo.toml`: `flate2 = { version = "1.1", default-features = false, features = ["rust_backend"] }` (`1.1.11`, `MIT OR Apache-2.0`) and `imagesize = { version = "0.14", default-features = false, features = ["png", "jpeg", "webp", "gif", "bmp", "tiff", "ico", "heif"] }` (`0.14.0`, `MIT`). Verified `Cargo.lock` only added the two edge links under `toolkit-core` with zero new crates or GPL/LGPL/AGPL additions (the only copyleft string in `cargo metadata` is pre-existing multi-licensed `r-efi`: `MIT OR Apache-2.0 OR LGPL-2.1-or-later`).
  * Implemented `ImageFormat` (8 `TwoWay` + 2 `InputOnly` `Heic`/`Svg`), `ImageCapabilityMatrix` (`72` pairs), `ImageConversionOptions`, `ImageSafetyLimits` (`desktop()` / `mobile()`), `DecodedImage`, and the `ImageConverterRegistry` skeleton rejecting `InputOnly` writers.
  * **`imagesize 0.14.0` quirks bypassed with bounded parsers:** `imagesize`'s BMP reader reads height as unsigned `u32` (breaking negative top-down BMP heights) and ignores 12-byte OS/2 `BITMAPCOREHEADER`; its ICO reader calls `Vec::with_capacity(img_count as usize)`; and its HEIF/AVIF walker fails to decrement `ipco_size` on `ispe`/`irot` boxes and rejects 64-bit extended (`size == 1`) boxes. `probe_image_header` uses custom bounded parsers for `BMP`, `ICO` (capped at 256 entries, mapping `0 → 256`, tie-breaking by `bpp`), and ISOBMFF `meta`/`iprp`/`ipco` (`ispe` + `irot` 90°/270° swap, capped at 1024 boxes), delegating `PNG`/`JPG`/`WEBP`/`GIF`/`TIFF` to `imagesize::reader_size` via a relative-offset `SubStream`.
  * **Strict extension-independent sniffing:** `detect_image_format` ignores renamed extensions, parses ISOBMFF `ftyp` (32-bit, `size == 0`, and 64-bit extended boxes) scanning compatible brands so `mif1`+`avif` classifies as `Avif` vs `mif1`+`heic` as `Heic`, validates BMP headers so `"BM..."` plain text is rejected, validates ICO directory bounds (rejecting CUR `0x02`), and parses standalone SVG/SVGZ root tags via `quick-xml 0.42` + bounded 64 KB `flate2::read::GzDecoder` (rejecting HTML documents and prose containing `<svg>`).
* **Android Impact:** `crates/toolkit-core` remains 100% pure cross-platform Rust with zero C/NDK build dependencies, `ImageSafetyLimits::mobile()` (`8,192` px max dim, `36 MP`, `192 MiB` decoded cap) is gated via `cfg(any(target_os = "android", target_os = "ios"))`, and `cargo check --package toolkit-core --target aarch64-linux-android` passes with zero warnings and zero errors.

### [2026-12-27] Iteration 2 Phase 2 — Core Raster Pipeline, EXIF Auto-Orientation, Resizing & Multi-Size ICO
* **Context:** Implemented the pure-Rust decode, safety validation, EXIF orientation normalization, resizing, alpha-flattening, and encode pipeline for the 7 core raster and icon formats (`PNG`, `JPG`, `WEBP`, `GIF`, `BMP`, `TIFF`, `ICO` — `42` pairs) inside `crates/toolkit-core/src/engines/image/` (`transform.rs`, `raster.rs`, `ico_codec.rs`, wired via `ImageConverterRegistry::with_builtin_engines()`).
* **Decision / Constraint:**
  * Enabled `"bmp"`, `"tiff"`, and `"ico"` on `image 0.25.10` and added `ico 0.6.0` (`MIT`) and `kamadak-exif 0.6.2` (`BSD-2-Clause`, crate lib name `exif`); `tiff` resolved to pure-Rust `tiff 0.11.3` (`MIT`) + `fax 0.2.7` (`MIT`) with zero C/ASM build scripts and zero new copyleft licenses.
  * **`TiffEncoder` quirks:** `TiffEncoder<W>` requires `W: Write + Seek` and rejects `La8`/`La16`. `TiffWriter` encodes through an RAII-guarded temp file inside `TempJobDir` (stream-copied in `64 KiB` chunks with cooperative cancellation) and promotes `La8`/`La16` to `Rgba8`/`Rgba16`.
  * **`ico 0.6.0` quirks:** `IconDir::read` eagerly allocates by `num_entries` and rejects `.NET` entries with `reserved != 0`, while `ico::IconImage::read_png` rejects indexed/16-bit PNGs and `image`'s `IcoDecoder` rejects 24-bit RGB PNG entries (which `ico::IconDirEntry::encode` emits for opaque icons). `IcoReader` performs a bounded directory pre-check (`<= 256` entries, spans within file & `max_decoded_bytes`), selects max `(area, bpp)`, decodes PNG entries via `PngDecoder::with_limits`, and falls back to `image::codecs::ico::IcoDecoder` on non-zero reserved bytes.
  * **Pre-decode safety & EXIF:** `check_header_limits` probes dimensions before `JpegDecoder::new` (which calls `read_to_end`) and `BmpDecoder::new` (hardcoded `65535` `DecodingError`). EXIF orientation (`1..=8`) is baked into upright pixels via `kamadak-exif` (and `TiffDecoder::orientation()` for TIFF without slurping the file), metadata is stripped by default, and preserved EXIF (`strip_metadata: false`) has its `Orientation` tag reset to `1` via `Orientation::remove_from_exif_chunk` (with JPEG APP1 guarded to `<= 65,520` bytes). Used `GifEncoder::new_with_speed(..., 10)` to avoid NeuQuant speed-1 stalls.
  * **Windows MSVC debug-link RAM note:** Because each `toolkit-core` integration test binary generates a ~570 MB PDB (statically linking `typst` + `typst-assets`), running `cargo test --workspace` unbounded on high-core-count machines can briefly spike RAM; using `-j 2` keeps peak link RAM low.
* **Android Impact:** `crates/toolkit-core` remains 100% pure cross-platform Rust with zero C/NDK build dependencies, TIFF staging avoids duplicating large buffers in RAM on mobile, and `cargo check --package toolkit-core --target aarch64-linux-android` compiles cleanly with zero warnings and zero errors.

### [2026-12-27] Iteration 2 Phase 3 — Offline SVG/SVGZ Rasterizer & Pure-Rust AVIF/HEIC Codecs
* **Context:** Completed all 10 image formats (`72` conversion pairs) in `crates/toolkit-core/src/engines/image/` by adding offline `SVG`/`SVGZ` vector rasterization (`svg.rs`), two-way `AVIF` (`avif.rs`), and input-only `HEIC`/`HEIF` rescue decoding (`heic.rs`, sharing `isobmff_heifer.rs`).
* **Decision / Constraint:**
  * Added `resvg = "0.47"` (already locked at `0.47.0`, re-exporting `resvg::usvg`, `fontdb`, and `tiny_skia` `0.12.0`—avoiding a duplicate `tiny-skia 0.11`), enabled `"avif"` (without `"avif-native"`, `"nasm"`, or `"rayon"`) on `image 0.25.10` (`ravif 0.13.0` `BSD-3-Clause` + `rav1e 0.8.1` `BSD-2-Clause` pure-Rust fallback), and added `heifer = { version = "1", default-features = false, features = ["heic", "avif"] }` (`1.11.0`, `MIT OR Apache-2.0`, `#![forbid(unsafe_code)]`; `encoder` enabled strictly in `[dev-dependencies]` for HEIC test fixtures). Verified zero GPL/LGPL/AGPL packages (excluding pre-existing `r-efi`) and zero C/ASM build scripts active for `aarch64-linux-android`.
  * **SVG offline & security guards (`svg.rs`):** Decompresses `.svgz` manually in bounded `64 KiB` chunks against `max_svg_xml_bytes` to stop gzip bombs before `usvg::Tree::from_data`; seeds a lazy `fontdb::Database` from `fonts::bundled_font_slices()` (mapping `sans-serif` → `Noto Sans`, `serif` → `Libertinus Serif`, `monospace` → `DejaVu Sans Mono`, `cursive` → `Libertinus Serif`, `fantasy` → `Noto Sans`) plus optional OS font dirs; sets `resources_dir: None` and overrides `image_href_resolver.resolve_string = Box::new(|_, _| None)` to block network URLs and local file reads while keeping embedded `data:` URIs. Always demultiplies `tiny-skia::Pixmap` pixels (`px.demultiply()`) into straight RGBA for `image::RgbaImage`, and provides `SvgToIcoEngine` so icons rasterize crisp vector frames at `[16, 32, 48, 256]` (or `256`).
  * **`heifer` orientation & concurrency (`isobmff_heifer.rs`):** Calls `heifer::decode_srgb_rgba8_with_control` with `max_threads(1)`, `max_pixels`, `max_memory_bytes`, and `fallback_to_coded_color(true)`. Propagates `CancellationToken` immediately at tile boundaries via `DecodeControl::with_progress` (capturing only `Arc<AtomicBool>` flags to avoid reference cycles) paired with an RAII `Condvar` watcher guard for zero-sleep teardown. Because `heifer` already applies ISOBMFF `irot`/`imir`/`clap` transforms and converts ICC/nclx pixels to sRGB, orientation is never applied twice and source ICC profiles are omitted when re-encoding; preserved EXIF chunks pass through `transform::sanitize_preserved_exif` so `Orientation` is reset to `1` (or dropped if unpatchable).
  * Added `ToolkitError::UnsupportedImageFeature` for sequence-only or unsupported codec features, and `AvifWriter` uses `AvifEncoder::new_with_speed_quality(..., 7, quality).with_num_threads(Some(1))` to respect `JobScheduler` concurrency budgets.
* **Android Impact:** `crates/toolkit-core` remains 100% pure cross-platform Rust with zero C/NDK/ASM dependencies; `cargo check --package toolkit-core --target aarch64-linux-android` compiles cleanly with zero warnings and zero errors.

### [2026-12-27] Iteration 2 Phase 4 — Unified Multi-Domain JobScheduler & Zero-Byte Image Tauri IPC
* **Context:** Connected `ImageConverterRegistry` (all 10 formats, 72 pairs) to `toolkit-core::jobs::JobScheduler` and exposed Zero-Byte Tauri v2 IPC commands in `src-tauri` without altering any existing Document IPC contracts, dependencies, or frontend files.
* **Decision / Constraint:**
  * Extended `PlatformResourceProfile` with a defaulted `image_safety_limits: ImageSafetyLimits` field (`desktop()` / `mobile()` matching `for_current_platform()`, plus `with_image_safety_limits()` and `image_safety_limits()`), keeping `PlatformResourceProfile::custom(max_concurrent_jobs, io_buffer_bytes)` backward-compatible.
  * Upgraded `JobScheduler` to dispatch `QueuedPayload::Document(JobRequest)` and `QueuedPayload::Image(ImageJobRequest)` across one shared worker pool, one `TempJobDir` staging lifecycle, and one `reserved_outputs` collision guard via `commit_output_atomically`, keeping `new()` / `with_staging_root()` intact and adding `with_registries(...)`, `submit_image_batch(...)`, and deduplicated FIFO-preserving `cancel_jobs(&[String])` (emitting `JobProgressEvent::Canceled` outside the queue mutex).
  * Added zero-decode `inspect_local_image_path` / `inspect_local_image_paths` (single `File::open` + `probe_image_header` for magic-byte format detection and `< 1 ms` header dimensions), added `#[serde(default = "default_quality")]` on `ImageConversionOptions::quality` for partial IPC payloads, and extended `JobErrorCode` / `classify_error` with `image_dimensions_too_large`, `malformed_image`, and `unsupported_image_feature`.
  * Registered `get_image_conversion_matrix`, `inspect_image_files` (on `spawn_blocking`), `start_image_batch_conversion` (via `Channel<JobProgressEvent>`), and `cancel_jobs` in `src-tauri/src/lib.rs`, preserving all 6 existing Document commands unchanged.
* **Android Impact:** `toolkit-core` remains 100% pure cross-platform Rust with zero new dependencies, `JobScheduler` enforces mobile concurrency and `ImageSafetyLimits::mobile()` budgets across both document and image jobs together, and `cargo check --package toolkit-core --target aarch64-linux-android` passes with zero warnings and zero errors.

### [2026-12-27] Iteration 2 Phase 5 — Multi-Tab Queue Isolation & Images Converter Workspace UI
* **Context:** Activated the `Images` navigation category in the React frontend, built the responsive `src/features/images/` workspace with inline output settings (quality, fit/scale resize, transparency background fill, EXIF/GPS stripping, and conditional ICO preset), and isolated queue state, drag-and-drop events, and cancellation between `Documents` and `Images` without modifying Rust crates or adding npm dependencies.
* **Decision / Constraint:**
  * Kept both `DocumentsPage` and `ImagesPage` mounted inside `src/App.tsx`, hiding the inactive view via `hidden`, `aria-hidden`, and `className="hidden"` so switching tabs mid-conversion preserves queued rows and active IPC channels without triggering unmount cleanup.
  * Extended `src/lib/platform/bridge.ts` with `pickImageFiles` and `subscribeImageFileDrop` (sharing generic browser picker/drop helpers with Documents) so dropped image files are inspected via `inspect_image_files` (magic bytes + `< 1 ms` header dimensions) rather than the document inspector, while keeping all `@tauri-apps/*` plugin imports out of `src/components/` and `src/features/`.
  * Gated drag-and-drop subscriptions in both `ConversionWorkspace` and `ImageConversionWorkspace` strictly on `isActive`, and switched unmount cleanup, `clearQueue`, and `cancelAll` in both `useDocumentQueue` and `useImageQueue` to scoped `cancelJobs(ownActiveIds)` so canceling one tab never aborts active conversions in the other.
  * Mirrored `toolkit-core`'s 10-format / 72-pair `ImageCapabilityMatrix` in `src/lib/ipc/image-capabilities.ts` strictly behind `!isTauri()` for browser preview mode, added an optional `mono?: boolean` prop to `Select` for non-code option labels, and matched Rust's exact serde shapes (`ImageResizeSpec` tagged snake_case + camelCase fields, `RgbColor` `{ r, g, b }`).
* **Android Impact:** Zero direct desktop-only Tauri imports exist in React views, all interactive controls use `min-h-11` mobile touch targets with no hover-only or right-click-only interactions, and the layout wraps cleanly down to `360px` width while `PlatformBridge` remains ready to map `pickImageFiles` and `revealOutputFile` to Android SAF/Share adapters.

### [2026-12-27] Iteration 2 Phase 6 — End-to-End Hardening, v0.2.0 Packaging & Binary Sizing
* **Context:** Audited all image engine and sniffing code for panics, added the end-to-end stress/hardening integration test suite (`crates/toolkit-core/tests/image_stress_hardening.rs`), bumped the workspace to `0.2.0`, updated `README.md` and bundle metadata for Document + Image conversion, verified CI workflows and license compliance, and built the production LTO Windows release artifacts with `SHA256SUMS.txt` (holding git commit/tag/push/`gh release create` for user approval).
* **Decision / Constraint:**
  * Confirmed zero non-test `unwrap()`/`expect()`/`panic!()` calls across `crates/toolkit-core/src/engines/image/*.rs` and `crates/toolkit-core/src/formats/image.rs`. Fixed one real UTF-8 char-boundary slicing panic in `RgbColor::from_hex` (e.g., `"€€"` / `"#€€"`) by parsing raw ASCII bytes directly, and replaced `map_or(true, ...)` with `is_none_or(...)` in `ico_codec.rs`.
  * Hardening tests cover misnamed real-world files (`photo.jpg` containing WebP, `avatar.jpeg` PNG, `banner.png` AVIF, `iphone.jpg` HEIC, `icon.png` SVG), parallel same-stem output collisions + pre-seeded sentinel preservation, deterministic and live `JobScheduler` mid-flight cancellation on `4K` resize / `AVIF` / complex `SVG` / `HEIC` jobs, and truncated/corrupted payloads across all 10 image formats returning `MalformedImage` without panicking. All 82 workspace tests pass (with `-j 2` to bound MSVC PDB link RAM), and `cargo metadata` shows zero GPL/LGPL/AGPL additions (only pre-existing multi-licensed `r-efi`).
  * **Production `v0.2.0` Windows build sizing & checksums:** Fat LTO (`lto = true`, `codegen-units = 1`, `strip = true`) compiles `localconvert.exe` in ~12m 38s (adding `resvg`/`rav1e`/`ravif`/`heifer` alongside `typst`):
    * `localconvert.exe`: `69,767,168` bytes (`66.54 MiB`, +`8.38 MiB` vs `v0.1.0`'s `60,983,296` bytes / `58.16 MiB`) — SHA-256 `472d54b72d687325e833d85dcb81e6ddbd36c560681957c866e46b662646385b`
    * `LocalConvert_0.2.0_x64-setup.exe`: `20,607,819` bytes (`19.65 MiB`, +`2.26 MiB` vs `v0.1.0`'s `18,237,618` bytes / `17.39 MiB`) — SHA-256 `7492320cfbf4eb21db440361d38ee7c79a7efbc85641847e165663e32cd1b6f9`
  * **Offline sandbox NSIS bundling note:** `npm run tauri build` inside the sandbox compiled `localconvert.exe` cleanly but could not reach the cached NSIS toolchain (`os error 11001` downloading `nsis-3.13.zip`); running `npx tauri bundle --bundles nsis` outside the sandbox packaged the already-compiled executable immediately in 24s using cached `NSIS-3.13` with zero relink (emitting a benign `__TAURI_BUNDLE_TYPE` patch warning that applies only to the unused updater plugin).
  * Verified `.github/workflows/ci.yml` and `release.yml` require zero changes for `v0.2.0` (both resolve `tauri.conf.json` version and `*-setup.exe` dynamically).
* **Android Impact:** `crates/toolkit-core` remains 100% pure cross-platform Rust with zero `tauri`, Win32, C/NDK, or copyleft additions; both `cargo check --package toolkit-core --target aarch64-linux-android` and `cargo clippy --package toolkit-core --target aarch64-linux-android` pass cleanly.

### [2026-12-27] Iteration 3 Phase 1 — Audio Format Registry, Sniffing, Header Probing & Domain Types
* **Context:** Established the Iteration 3 audio domain strictly inside `crates/toolkit-core` (`formats/audio.rs`, `engines/audio/mod.rs`, and `ToolkitError` audio variants) without touching `src-tauri/`, `src/`, `jobs/mod.rs`, or disturbing any Iteration 1 document (`12` formats, `88` pairs) or Iteration 2 image (`10` formats, `72` pairs) behavior.
* **Decision / Constraint:**
  * Added `symphonia = { version = "0.5", default-features = false, features = ["pcm", "adpcm", "wav", "aiff", "flac", "mp3", "ogg", "vorbis", "isomp4", "aac", "alac", "mkv"] }` (`0.5.5`, all 15 resolved `symphonia*` crates `MPL-2.0`, zero custom build scripts, zero C/ASM dependencies, and zero disallowed copyleft crates in `cargo metadata`).
  * Implemented `AudioFormat` (`8` `TwoWay` core formats + `4` `InputOnly` video-extraction containers `Mp4`/`Mov`/`Mkv`/`Webm`), `AudioCapabilityMatrix` (`88` pairs), `AudioHeaderMetadata`, `AudioConversionOptions`, `AudioSafetyLimits` (`desktop()` / `mobile()`), `AudioTags`, `PcmChunk`, `AudioMediaSource` (`Read + Seek + Send + Sync`), streaming `AudioDecoder`/`AudioEncoder`/`DirectAudioEngine` traits, and `AudioConverterRegistry` rejecting `InputOnly` encoders.
  * **Sniffing edge cases:** Unwraps up to 4 stacked ID3v2 tags (including ID3v2.4 footer flag) and up to `64 KiB` of zero padding before inspecting payload magic so ID3v2-prefixed `FLAC`/`AAC`/`WAV` are never misclassified as `MP3`; restricts single-frame EOF MPEG sync fallback strictly to Layer III so UTF-16LE `0xFF 0xFE` BOM text (Layer I bits) can never false-match `MP3`; rejects `RIFF....WEBP`/`AVI ` and image ISOBMFF brands (`avif`, `heic`, `mif1`, etc.); inspects `moov -> trak -> mdia -> hdlr` to split audio-only `isom` (`M4a`) from video-bearing `isom` (`Mp4`) and supports legacy `ftyp`-less QuickTime `MOV` plus bounded EBML `DocType` parsing (`webm`/`matroska`).
  * **Header probing:** Uses bounded chunk/footer parsers for `WAV` (including `RF64`/`ds64` and `fact`), `AIFF` (80-bit IEEE 754 extended float sample rate), `FLAC`, `OPUS` (`OpusHead` `pre_skip` subtracted from tail `OggS` `granulepos` at `48 kHz`), and `MP3` (`Xing`/`Info`/`VBRI` or CBR minus trailing ID3v1), plus `symphonia` probing (with bounded `AAC` ADTS, `ISOBMFF` `moov`, and `OGG` head+tail fallbacks) for container formats. Note: `probe_audio_header_from_file` consumes the `File` handle via `symphonia` for direct zero-copy seeking on large media files.
* **Android Impact:** `crates/toolkit-core` remains 100% pure cross-platform Rust with zero `tauri`, Win32, or C/NDK build dependencies, `AudioSafetyLimits::mobile()` (`192 kHz`, `8` ch, `4h`, `4,096`-frame chunks) is gated via `cfg(any(target_os = "android", target_os = "ios"))`, and both `cargo check` and `cargo clippy` pass cleanly on `aarch64-linux-android`.

### [2026-12-28] Iteration 3 Phase 2 — Streaming PCM DSP Pipeline & Lossless Audio Codecs (WAV, AIFF, FLAC)
* **Context:** Implemented the constant-memory streaming PCM DSP pipeline (`dsp.rs`) and full two-way `WAV`, `AIFF`, and `FLAC` codecs (`3 × 2 = 6` pairs) in `crates/toolkit-core`, plus integration tests (`tests/audio_lossless_conversions.rs`), without touching `src-tauri/`, `src/`, or `jobs/`.
* **Decision / Constraint:**
  * Added `hound 3.5.1` (`Apache-2.0`), `rubato 0.16.2` (`MIT`), and `rusty_flac 0.6.1` (`Apache-2.0`, zero required dependencies, pure Rust); verified zero disallowed GPL/LGPL/AGPL additions in `cargo metadata` and zero `tauri`/`winapi`/`windows-sys` in Android dependency tree.
  * **`symphonia 0.5.5` quirks bypassed:** `symphonia-format-riff`'s `AiffReader` has an off-by-8 `SSND` length bug (fails to subtract the 8-byte `offset + block_size` header), ignores `NAME`/`AUTH` metadata, and omits `AIFC` `in24`, so `AiffDecoder` is implemented directly in pure Rust supporting `AIFF` (`8/16/24/32`-bit BE) and `AIFC` (`NONE`/`twos`/`sowt`/`in24`/`in32`/`fl32`/`fl64`/`alaw`/`ulaw`). `symphonia`'s `WavReader` stops scanning chunks at `data` (missing post-`data` `LIST/INFO`) and `symphonia_metadata::riff` retains trailing NUL terminators on RIFF INFO values—addressed via a bounded pre-scan in `WavDecoder`, pre-`data` `LIST/INFO` injection in `WavEncoder`, and NUL trimming in `symphonia_decoder.rs`.
  * **Streaming DSP & lossless fidelity:** `AudioDspPipeline` processes fixed `<= max_chunk_frames` chunks with sample-accurate trimming, ITU-R BS.775 clipping-safe channel mixing, `rubato::FftFixedIn` (with `SincFixedIn` fallback for coprime/large-ratio rates) including `output_delay()` trimming and exact-length tail flushing, and conditional deterministic SplitMix64 TPDF dithering (disabled on pass-through `16-bit`/`24-bit` integer conversions so `WAV ↔ FLAC ↔ AIFF` round-trips are bit-exact, enabled on precision reduction or DSP arithmetic).
  * **Streaming staging & `rusty_flac`:** `WavEncoder`, `AiffEncoder`, and `FlacEncoder` stream through `StagingFileGuard`-protected temp files inside `TempJobDir` with `64 KiB` cancel-checked copy to output; `WavEncoder`/`AiffEncoder` enforce 32-bit `4 GiB` container limits continuously; `FlacEncoder` writes `fLaC` + `STREAMINFO` (offset `8..42`) + optional `VORBIS_COMMENT` (`0x84`) and back-patches final `STREAMINFO` (exact `total_samples` + 16-byte PCM MD5).
* **Android Impact:** `crates/toolkit-core` remains 100% pure cross-platform Rust with zero C/ASM build scripts or NDK/desktop dependencies; `cargo check` and `cargo clippy` pass on `aarch64-linux-android` with zero errors and zero warnings in Phase 2 code.

### [2026-12-28] Iteration 3 Phase 3 — Pure-Rust Lossy Audio Codecs & Fast-Start M4A Muxer
* **Context:** Implemented full two-way pure-Rust engines for `MP3`, `OGG` Vorbis, `OPUS`, `AAC` (ADTS), and `M4A` (fast-start ISOBMFF) in `crates/toolkit-core/src/engines/audio/` (`mp3.rs`, `opus.rs`, `ogg_vorbis.rs`, `aac_m4a.rs`), completing all `8 × 7 = 56` core two-way audio conversion pairs without touching `src-tauri/`, `src/`, or `jobs/`.
* **Decision / Constraint:**
  * Added `ogg 0.9.2` (`BSD-3-Clause`, `default-features = false` to exclude async/Tokio), `rusty-opus 1.2.4` (`BSD-3-Clause`), `rusty_aac 2.3.1` (`Apache-2.0`), `rusty_mp3 1.8.1` (`Apache-2.0`), and `rusty_vorbis 0.6.0` (`Apache-2.0`)—zero transitive dependencies, zero custom build scripts, and zero disallowed copyleft crates in `cargo metadata`.
  * **`rusty_vorbis 0.6.0` streaming workaround:** High-level `VorbisEncoder` buffers the entire file's PCM in `self.chans` until `finish()`. To uphold $O(1)$ working RAM on desktop and Android, `OggVorbisEncoder` drives `rusty_vorbis`'s public low-level API (`setup::parse_setup`, `BlockSizes::for_rate`, `write_ident_header`, `frame::encode_long_packet`) over a streaming `blocksize_long` sliding window advancing by `blocksize_long / 2` (with `hop` leading zeros and trailing zero-padding), replacing the comment header with sanitized `build_vorbis_comment_payload` + `0x01` framing byte. `OggVorbisDecoder` peeks the BOS page payload and transparently delegates misnamed Ogg Opus streams to `open_ogg_opus_stream`.
  * **`rusty_mp3 1.8.1`, `rusty-opus 1.2.4`, and `rusty_aac 2.3.1` streaming details:** `Mp3Encoder` streams packets to a `StagingFileGuard`-protected temp file and overwrites packet 0 with `lame_tag_frame()` on `finish()` for gapless Info/Xing metadata; `Mp3Decoder` routes Layer I/II to `rusty_mp3::Mp3Decoder` and Layer III to `symphonia`. `OpusEncoder` stages Ogg pages via `StagingFileGuard` (preventing `BufWriter::drop` from flushing partial bytes on cancel) with `OPUS_PRE_SKIP = 312`, `48 kHz` resampling, and `OpusHead.input_sample_rate` preservation; `OpusDecoder` applies `pre_skip`, EOS `absgp_page()` trimming, `output_gain`, and Vorbis→ITU channel remapping for family 1 surround. `AacEncoder`/`M4aEncoder` enable `enc.set_streaming(true)` and clamp bitrate to ISO 14496-3 per-channel maximums; `M4aEncoder` emits fast-start `ftyp` → `moov` (`edts`/`elst` priming + `stco` auto-upgrading to `co64` + safe-only `udta`/`meta`/`ilst`) → `mdat` (64-bit extended header when `> u32::MAX`). `symphonia_decoder.rs` now exposes `probe_symphonia_format` and `open_symphonia_track_stream` for single-pass container demuxing (`M4aDecoder` routes `AAC` to `rusty_aac` for HE-AAC v1/v2 SBR+PS and `ALAC`/PCM to `symphonia`).
  * Audited all four new engine files (`mp3.rs`, `opus.rs`, `ogg_vorbis.rs`, `aac_m4a.rs`) for zero non-test `unwrap()`/`expect()`/`panic!()` calls; zero clippy warnings remain across all Phase 3 files and all 104 workspace tests pass (with `-j 2`).
* **Android Impact:** `crates/toolkit-core` remains 100% pure cross-platform Rust with zero `tauri`, Win32, C/ASM, or NDK dependencies; both `cargo check --package toolkit-core --target aarch64-linux-android` and `cargo clippy --package toolkit-core --target aarch64-linux-android` pass cleanly with zero warnings in Phase 3 code.

### [2026-12-28] Iteration 3 Phase 4 — Video-Container Audio Track Extraction (MP4, MOV, MKV, WEBM)
* **Context:** Implemented pure-Rust audio-track extractors for `MP4`, `MOV`, `MKV`, and `WEBM` (`extract_isobmff.rs` and `extract_mkv.rs`) and upgraded shared container decode helpers (`opus.rs`, `aac_m4a.rs`, `mp3.rs`, `symphonia_decoder.rs`), completing all `12` audio/media formats (`88` of `88` pairs) in `AudioConverterRegistry::with_builtin_engines()` without touching `Cargo.toml`, `Cargo.lock`, `src-tauri/`, `src/`, or `jobs/`.
* **Decision / Constraint:**
  * **ISOBMFF `dOps` big-endian quirk (`symphonia-format-isomp4 0.5.5`):** `OpusAtom` prepends `b"OpusHead"` directly to raw ISO BMFF `dOps` bytes (version `0`, big-endian `pre_skip`, `input_sample_rate`, and `output_gain`). Added `parse_isobmff_opus_head` in `opus.rs` to normalize `dOps` into RFC 7845 little-endian `OpusHead` v1 before invoking `rusty_opus::multistream::ChannelLayout::from_opus_head` so `pre_skip` and surround layouts stay intact.
  * **Matroska / WebM quirks (`symphonia-format-mkv 0.5.5`):** `MkvReader` sets `codec_params.n_frames` to container `Info.Duration` in `TimestampScale` ticks (e.g., `1000` ms ticks rather than audio sample frames), omits `max_frames_per_packet` (causing `symphonia-codec-pcm` to reject all `A_PCM/*`), drops `8-bit` PCM and `4/5/7/8`-channel layouts, drops `TrackType`/`FlagEnabled`/`FlagDefault`/`CodecDelay`/`SeekPreRoll`, and emits `Tag::new(None, ...)` with `std_key: None`. Added a bounded EBML header pre-scan (following `SeekHead` pointers when `Info`/`Tracks` appear after `Cluster`), a dedicated streaming `ContainerPcmDecodeStream` (1–16ch `U8`/`S16`/`S24`/`S32`/`F32`/`F64`), `enforce_frame_limit: false` for MKV/WebM so container ticks never truncate audio, and case-insensitive `tag.key` fallback in `symphonia_decoder.rs`.
  * **Unsupported codec reporting & packet framing:** Both `StsdAtom` and `MkvReader` collapse video tracks and unsupported audio codecs (`ac-3`, `ec-3`, `dts`, `A_AC3`, `A_EAC3`, `A_DTS`, etc.) to `CODEC_TYPE_NULL`; bounded header pre-scans separate silent video-only containers (`ToolkitError::NoAudioTrack`) from unsupported audio codecs (`ToolkitError::UnsupportedAudioCodec` with readable codec names). Added `open_mpeg_packet_stream` (routing container Layer I/II/III through `rusty_mp3::Mp3Decoder`) and `1,024`-frame batching in `SymphoniaDecodeStream::next_chunk` for 1-frame QuickTime PCM packets.
  * **Surround channel order:** Kept Vorbis (`symphonia-codec-vorbis`) and FLAC in native ITU order without double-remapping; only `rusty-opus` mapping family 1 (`channels >= 3`) calls `remap_vorbis_surround_to_itu`.
  * Added programmatic integration test suite `crates/toolkit-core/tests/audio_extraction_conversions.rs` (zero binary blobs) verifying all `88` registry pairs, `MP4` (`AAC` + `dOps` `Opus`), `MOV` (`sowt` PCM + `AAC`), `WEBM` (`Opus` full duration), `MKV` (`5.1` `Opus`/`PCM` downmix + `A_AAC`/`A_VORBIS`/`A_FLAC`/`A_MPEG/L3` + track selection), tags privacy, silent videos, `AC-3` errors, mid-stream cancellation, and corrupt containers.
* **Android Impact:** `crates/toolkit-core` remains 100% pure cross-platform Rust with zero new dependencies and zero C/ASM/NDK requirements; all extraction pre-scans are bounded and streaming decode keeps $O(1)$ working memory.

### [2026-12-28] Iteration 3 Phase 5 — Unified 3-Domain JobScheduler & Zero-Byte Audio Tauri IPC
* **Context:** Connected `AudioConverterRegistry` (all `12` formats, `88` pairs) to `toolkit-core::jobs::JobScheduler` and exposed Zero-Byte Tauri v2 audio IPC commands in `src-tauri` without touching `src/`, `Cargo.toml`, `Cargo.lock`, `tauri.conf.json`, or `capabilities/default.json`.
* **Decision / Constraint:**
  * Added `InputSource::open_audio_source(&self) -> ToolkitResult<Box<dyn AudioMediaSource>>` in `crates/toolkit-core/src/io/mod.rs` (leaving `open_seekable` unchanged) so audio conversion jobs pass a `Read + Seek + Send + Sync` source handle directly to `AudioConverterRegistry`.
  * **File-probe fallback/hint parity (`formats/audio.rs`):** Updated `probe_container_header_owned_file` to compute `fill_container_fallbacks` and any `Ogg` tail `granulepos` *before* moving `File` into `Box::new(file)`, pass `None` instead of the caller's filename extension into `probe_with_symphonia` (preventing hint mismatch on misnamed files), and merge fallback metadata when Symphonia omits fields or tracks.
  * Extended `PlatformResourceProfile` with `#[serde(default)] audio_safety_limits: AudioSafetyLimits` (`desktop()` / `mobile()` matching `for_current_platform()`, plus `with_audio_safety_limits()` / `audio_safety_limits()`), keeping `PlatformResourceProfile::custom(max_concurrent_jobs, io_buffer_bytes)` backward-compatible.
  * Added `AudioFileInspection` + `inspect_local_audio_path` / `inspect_local_audio_paths` (single `File::open` returning `supported: false` with an actionable `"This video file contains no audio track to extract."` error on silent video containers), `AudioJobRequest`, and 5 new `JobErrorCode` variants (`no_audio_track`, `malformed_audio`, `unsupported_audio_codec`, `audio_duration_too_long`, `audio_output_too_large`) with `classify_error` messages.
  * Upgraded `JobScheduler` to dispatch `QueuedPayload::Document | Image | Audio` across the same shared worker pool, `TempJobDir` staging lifecycle, `commit_output_atomically` pipeline, and `reserved_outputs` table (keeping `new()`, `with_staging_root()`, and `with_registries(...)` intact and adding `with_all_registries(...)` + `submit_audio_batch(...)`). `run_audio_job_inner` flushes and drops `BufWriter<File>` before atomic commit and emits monotonic `96%` `"Saving output file…"` after `AudioConverterRegistry`'s `95%`.
  * Wired `AudioConverterRegistry::with_builtin_engines()` into `src-tauri`'s `.setup(...)` and registered `get_audio_conversion_matrix`, `inspect_audio_files` (on `spawn_blocking`), and `start_audio_batch_conversion` (via `Channel<JobProgressEvent>`), keeping all 10 existing Document and Image commands unchanged.
* **Android Impact:** `crates/toolkit-core` remains 100% pure cross-platform Rust with zero new dependencies and zero `tauri`/Win32 crates; `JobScheduler` enforces mobile concurrency and `AudioSafetyLimits::mobile()` across Documents, Images, and Audio together, and `cargo check --package toolkit-core --target aarch64-linux-android` passes with zero warnings and zero errors.

### [2026-12-28] Iteration 3 Phase 6 — Sidebar Activation, 3-Tab Queue Isolation & Audio Converter Workspace UI
* **Context:** Activated the `Audio` navigation tab in the React frontend, preserved mounted 3-tab queue isolation and active-tab drag-and-drop routing across `Documents`, `Images`, and `Audio`, and built the responsive `src/features/audio/` workspace UI without modifying Rust crates, `package.json`, or lockfiles.
* **Decision / Constraint:**
  * Extended `src/lib/types/conversion.ts` with the 5 audio `JobErrorCode` values (`no_audio_track`, `malformed_audio`, `unsupported_audio_codec`, `audio_duration_too_long`, `audio_output_too_large`), added strict zero-`any` audio types (`src/lib/types/audio.ts`), format/duration/sample-rate/channel formatters (`src/lib/formats/audio-helpers.ts`), Tauri IPC clients (`src/lib/ipc/audio-capabilities.ts` with `!isTauri()` 12-format / 88-pair preview fallback, `src/lib/ipc/audio-conversion.ts`), and `PlatformBridge` `pickAudioFiles` / `subscribeAudioFileDrop` hooks keeping all `@tauri-apps/*` imports isolated inside `src/lib/platform/bridge.ts` and `src/lib/ipc/*`.
  * Handled silent video container rejections directly in `useAudioQueue.enqueueFiles` by checking `file.supported === false` before inspecting `detectedFormat` so videos with `detectedFormat: "mp4"` and `inspectionError: "This video file contains no audio track to extract."` surface actionable errors instead of entering the queue.
  * Used a 4-control grid breakpoint of `sm:grid-cols-2 xl:grid-cols-[minmax(0,1.2fr)_minmax(0,0.85fr)_auto_auto]` in `AudioOptionsPanel` so the `224px` desktop sidebar at `1024px` never cramps `Channels` + `Privacy`, and displayed a clear helper note when `32-bit Float` is selected alongside `FLAC` or `AIFF` targets.
  * Verified `npm run typecheck`, `npm run build`, `cargo check --package toolkit-core --target aarch64-linux-android`, `cargo test --workspace -j 2` (with MSVC `vcvars64.bat`), and live desktop (`1280×800`) + mobile (`360×780`) preview checks confirming 3-tab queue preservation, target filtering, conditional Bit depth/Bitrate activation, `>= 44px` touch targets, zero horizontal overflow, and zero console errors.
* **Android Impact:** Zero desktop-only Tauri plugin imports exist in React views or components; all audio UI actions meet touch-target (`min-h-11`), safe-area (`100dvh`), and no-hover-only constraints down to `360px` width, and `PlatformBridge` cleanly isolates `pickAudioFiles`, `subscribeAudioFileDrop`, and `revealOutputFile` for future Android SAF/Share mapping.
