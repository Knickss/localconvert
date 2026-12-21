# Iteration 1 Implementation Plan — LocalConvert v0.1 (Document Converter)

> **Multi-Session Execution Protocol (Anti-Context-Rot Rule)**
>
> **CRITICAL:** Every phase in this plan MUST be executed in its **own brand-new chat session**. Never combine two phases into a single session.
>
> ### Workflow for Starting Each New Session
> 1. **Start a fresh chat session** and instruct the agent:
>    > *"Read `AGENTS.md`, `docs/VISION.md`, `docs/ARCHITECTURE.md`, and `docs/IMPLEMENTATION_PLAN.md`, then implement Phase X."*
> 2. **Before writing code**, the agent must check the **Phase Status Tracker** below and read any new notes added by prior sessions in `docs/ARCHITECTURE.md` (Section 7 — Living Agent Log).
> 3. **During implementation**, keep changes strictly scoped to the active phase. Do not prematurely build later phases.
> 4. **Before ending the session**, the agent must:
>    * Run all **Verification & Exit Criteria** listed for that phase and ensure the workspace compiles and passes tests cleanly.
>    * Check off completed tasks (`[x]`) and update the Phase Status in **this file** (`docs/IMPLEMENTATION_PLAN.md`).
>    * Append any newly discovered crate quirks, format edge cases, or Android portability notes to `docs/ARCHITECTURE.md` (Living Agent Log).
>    * Provide a ready-to-paste commit message per `AGENTS.md` (do not commit unless explicitly requested by the user).

---

## Phase Status Tracker

| Phase | Title | Status |
| :--- | :--- | :--- |
| **Phase 1** | Workspace Scaffold, Icons, Offline Tauri Shell & `toolkit-core` Foundation | `[x] Completed` |
| **Phase 2** | UI Shell, Dark/Light Theme & CloudConvert-Inspired Documents Workspace | `[x] Completed` |
| **Phase 3** | Text, Markup & Typesetting Converters (`TXT`, `MD`, `HTML`, `RTF`, `TEX`) | `[x] Completed` |
| **Phase 4** | Office & Rescue Document Converters (`DOCX`, `ODT` + `DOCM`, `DOTX`, `DOC`, `PAGES`) | `[x] Completed` |
| **Phase 5** | Offline PDF Engine (`* → PDF` via Typst & Bundled Fonts + `PDF → *` Reconstruction) | `[x] Completed` |
| **Phase 6** | Batch Job Scheduler, Live Zero-Byte IPC Wiring & End-to-End Integration | `[x] Completed` |
| **Phase 7** | Production Windows `.exe` Build, `README.md` & GitHub Releases Setup | `[x] Completed` |

---

## Scope & UI Design Specification (Iteration 1 Reference)

All phases work toward the first complete, shippable Windows `.exe` focused on **Document File Conversion** while keeping `crates/toolkit-core` 100% portable to Android.

### 1. Document Format Lineup (from `docs/VISION.md`)
* **8 Core Two-Way Formats (`Input ↔ Output`):** `PDF`, `DOCX`, `ODT`, `RTF`, `HTML`, `MD`, `TXT`, `TEX`
* **4 Input-Only Rescue Formats (`Input → Core Output`):** `DOC`, `DOCM`, `DOTX`, `PAGES` *(accepted as input files, never shown in "Convert to" target dropdowns)*

### 2. Visual & Layout Specification (CloudConvert-Inspired, Adapted for LocalConvert)
* **Theme:** **Dark mode by default** (deep neutral charcoal surfaces, crisp typography, Vault Emerald `#047857` / `#10b981` accent, zero decorative gradients per `AGENTS.md`), with full Light mode support.
* **Top Header:**
  * Left: **`localconvert`** text wordmark (**no icon/logo next to the text**).
  * Right: **Dark / Light mode selector toggle button** (plus mobile navigation drawer trigger on `< 768px` viewports for Android readiness).
* **Left Sidebar Navigation:**
  * File conversion category selector containing four items:
    1. **`Documents`** *(active and fully working in v0.1)*
    2. **`Images`** *(placeholder navigation button — non-destructive "Coming soon" indicator/disabled state)*
    3. **`Audio`** *(placeholder navigation button)*
    4. **`Video`** *(placeholder navigation button)*
* **Main Content Area (`Documents` Page):**
  1. **Centered File-Selection Rectangle (Primary Action Zone):**
     * Modeled after CloudConvert's centered rectangular dropzone card: clean subtle surface contrast and border, upload/file prompt icon, **"Select your file to convert"** heading, **"or drop your files here."** subtitle, and a prominent **"Select File"** button supporting multi-file selection and drag-and-drop.
     * When one or more files are selected/dropped, displays the active **Conversion Queue** cleanly in this central workspace: each row shows filename, detected source format badge, file size, dynamic **"Convert to"** dropdown (filtered to valid core output formats), status/progress indicator, cancel/remove controls, an **"+ Add more Files"** action, output destination control, primary **"Convert"** CTA, and **"Show in Folder"** upon completion.
  2. **Format Catalog Section (Underneath the Central Rectangle):**
     * Full-width section below the dropzone (**do NOT include CloudConvert's "Data Security" assurance block/column**).
     * Displays **`Format Catalog`** with concise supporting copy, followed by a clean two-part breakdown:
       * **Left — `DOCUMENT FORMATS` (`12 listed`):** Monospace format badges for all 12 supported document formats (`DOC`, `DOCM`, `DOCX`, `DOTX`, `HTML`, `MD`, `ODT`, `PAGES`, `PDF`, `RTF`, `TEX`, `TXT`), subtly distinguishing input-only rescue formats on tooltip/label.
       * **Right — `COMMON CONVERSION TYPES`:** Highlighted everyday conversion pairs with short descriptions (e.g., `PDF → DOCX` *editable Word document*, `DOCX → PDF` *print-ready PDF*, `MD → PDF` *formatted document*, `HTML → TXT` *plain text export*).

---

## Phase 1 — Workspace Scaffold, Icons, Offline Tauri Shell & `toolkit-core` Foundation

### Objective
Initialize the Tauri v2 + Rust Cargo workspace + Vite/React/TypeScript/Tailwind/`shadcn/ui` frontend, generate all app icons from `assets/icon.png`, enforce strict offline Tauri capabilities, and define the foundational cross-platform types in `crates/toolkit-core`.

### Implementation Tasks
- [x] **Scaffold Frontend & Tauri v2 Shell:**
  - Set up Vite + React 19 + TypeScript (`strict: true`) + Tailwind CSS + `shadcn/ui` base configuration and Lucide icons (`lucide-react`).
  - Configure `src-tauri/` for Tauri v2 with product name `LocalConvert`, identifier `com.localconvert.app`, sensible default window dimensions (e.g., `1120×760`, min `360×600`), and **strictly offline capabilities** (no external HTTP/fetch permissions; enable only local dialog/fs/reveal-in-folder capabilities needed).
- [x] **Generate Platform Icons:**
  - Run `tauri icon assets/icon.png` so Windows `.ico`, `.png` bundles, and mobile icon targets are generated into `src-tauri/icons/` and wired into `tauri.conf.json`.
- [x] **Create Rust Cargo Workspace (`Cargo.toml` at repo root):**
  - `crates/toolkit-core`: Pure cross-platform Rust library (**zero** `tauri`, `windows-sys`, or `winapi` dependencies).
  - `crates/toolkit-desktop-ext`: Optional desktop adapter crate stub.
  - `src-tauri`: Depends on `toolkit-core` (and `toolkit-desktop-ext` on desktop targets).
- [x] **Build `toolkit-core` Foundational Modules:**
  - `formats`: `DocFormat` enum covering all 12 formats (`Pdf`, `Docx`, `Odt`, `Rtf`, `Html`, `Md`, `Txt`, `Tex`, `Doc`, `Docm`, `Dotx`, `Pages`), `FormatRole` (`TwoWay` vs `InputOnly`), extensions, human-readable names, magic-byte + ZIP-entry sniffing (`detect_format`), and `CapabilityMatrix` (`get_supported_targets(source)` returning valid output formats—excluding `InputOnly` targets and identity `X → X`).
  - `ir`: `DocumentIR` intermediate AST (`DocumentMeta`, `Block` variants for headings, paragraphs, rich `Inline` runs with bold/italic/underline/strikethrough/code/links, ordered/unordered lists, tables, code blocks, math blocks, embedded images, horizontal rules, page breaks).
  - `io`: Platform-neutral `InputSource` / `OutputTarget` descriptors and RAII `TempJobDir` staging directory guard that automatically deletes temp files on `Drop` plus `sweep_orphaned_staging_dirs()` on startup.
  - `engines`: `DocumentReader`, `DocumentWriter`, and direct `ConversionEngine` traits + central `ConverterRegistry` skeleton.
- [x] **Expose Initial Health/Capability Tauri Command:**
  - Wire `get_conversion_matrix` in `src-tauri` returning serialized format catalog & valid conversion pairs from `toolkit-core` to verify end-to-end Rust ↔ TypeScript IPC types.

### Verification & Exit Criteria
- `cargo test --workspace` passes (including unit tests for magic-byte format detection, capability matrix rules confirming the 4 rescue formats never appear as outputs, and `TempJobDir` auto-deletion on drop).
- `npm run typecheck` (or `tsc --noEmit`) and frontend build succeed with zero errors.
- `cargo check --package toolkit-core --target aarch64-linux-android` passes (install the rustup target via `rustup target add aarch64-linux-android`—no NDK linker needed for `cargo check` on pure Rust!).

---

## Phase 2 — UI Shell, Dark/Light Theme & CloudConvert-Inspired Documents Workspace

### Objective
Build the complete responsive frontend UI shell, dark-default theme toggle, sidebar navigation, CloudConvert-inspired file selection dropzone + conversion queue UI, Format Catalog section, and `PlatformBridge` abstraction.

### Implementation Tasks
- [x] **Theme Infrastructure (Dark Default):**
  - Implement a clean `ThemeProvider` defaulting to **`dark`** mode on first launch, persisting selection in `localStorage`, and toggling `.dark` cleanly without white flash on startup.
  - Configure Tailwind / `shadcn/ui` CSS variables for crisp dark and light surfaces, restrained borders, clear typography hierarchy, and Vault Emerald primary interactive accents (no decorative gradients).
- [x] **Frontend Platform Bridge (`src/lib/platform/bridge.ts`):**
  - Isolate all OS interactions behind typed methods: `pickDocumentFiles()`, `pickOutputDirectory()`, `subscribeFileDrop()`, and `revealOutputFile()`—keeping React view components 100% free of direct desktop-only Tauri plugin imports.
- [x] **Application Layout Shell (`Header` + `Sidebar` + `Main`):**
  - **Header:** Left side renders **`localconvert`** wordmark text only (**no logo/icon beside it**). Right side renders the **Dark / Light mode selector button** (accessible, keyboard- & touch-friendly). On narrow viewports (`< 768px`), include a clean sidebar sheet/drawer button.
  - **Sidebar:** Vertical navigation list for file categories:
    - **`Documents`** (active route/view).
    - **`Images`**, **`Audio`**, **`Video`** (placeholder nav buttons styled cleanly with subtle *"Soon"* label or non-jarring disabled/placeholder state—no broken routes).
- [x] **Documents Page — Central Selection Rectangle & Queue States:**
  - **Empty Dropzone State:** Centered rectangular component prompting `"Select your file to convert"` / `"or drop your files here."` with the primary `"Select File"` button and active drag-over visual feedback.
  - **Queued Files State:** Clean file list inside the central workspace when files are picked or dropped:
    - Per-file row: filename, source format badge, human-readable file size, `"Convert to"` target format selector (`shadcn/ui` Select populated dynamically from `get_conversion_matrix`!), status badge/progress bar, and remove/cancel/reveal action buttons.
    - Batch controls bar: `"+ Add more Files"`, output folder selector (defaults to same directory with safe non-overwriting filename, or user-chosen output folder), and primary `"Convert"` action button.
- [x] **Documents Page — Format Catalog Underneath:**
  - Render the **`Format Catalog`** section directly below the central rectangle (full content width—**no Data Security assurance section**).
  - Left side: **`DOCUMENT FORMATS`** (`12 listed`) grid of crisp badges (`DOC`, `DOCM`, `DOCX`, `DOTX`, `HTML`, `MD`, `ODT`, `PAGES`, `PDF`, `RTF`, `TEX`, `TXT`) with subtle indicator/tooltip distinguishing Core Two-Way vs. Input-Only Rescue formats.
  - Right side: **`COMMON CONVERSION TYPES`** list (`PDF → DOCX`, `DOCX → PDF`, `MD → PDF`, `HTML → TXT`) with concise 3–4 word descriptions.

### Verification & Exit Criteria
- `npm run typecheck` and `npm run build` succeed cleanly with zero `any` violations.
- Launching `tauri dev` renders the desktop window with the `localconvert` text-only header, working dark/light mode toggle (dark by default), sidebar with `Documents` + 3 placeholders, centered file picker/dropzone rectangle, live `get_conversion_matrix`-driven format catalog & target dropdowns, and responsive behavior down to `360px` width without hover-only traps.

---

## Phase 3 — Text, Markup & Typesetting Converters (`TXT`, `MD`, `HTML`, `RTF`, `TEX`)

### Objective
Implement full two-way `DocumentReader` and `DocumentWriter` engines in `crates/toolkit-core` for all 5 text, markup, and typesetting formats via `DocumentIR`.

### Implementation Tasks
- [x] **`TXT` Reader & Writer:**
  - Reader: Detect character encoding (`UTF-8`, `UTF-16LE/BE` BOM, `Windows-1252` fallback via `encoding_rs`), normalize line endings, and segment double-newline paragraphs & lists into `DocumentIR`.
  - Writer: Emit clean UTF-8 plain text preserving heading spacing, list bullets/numbering, and readable ASCII/tabulated table alignment.
- [x] **`MD` (Markdown) Reader & Writer:**
  - Reader: Parse CommonMark + GFM extensions (`pulldown-cmark`: headings, bold/italic/strikethrough/code/links, nested lists, GFM tables, fenced code blocks, math spans/blocks, local/data-URI images) into `DocumentIR`.
  - Writer: Serialize `DocumentIR` back into clean, idiomatic GitHub-Flavored Markdown.
- [x] **`HTML` Reader & Writer:**
  - Reader: Parse HTML documents/fragments (`scraper` / `html5ever`), ignore `<script>`/`<style>` noise, extract `<title>` metadata, semantic headings (`h1`–`h6`), paragraphs, inline formatting (`strong`/`b`, `em`/`i`, `u`, `s`, `code`, `a`), lists (`ul`/`ol`), `<table>` structures, `<pre><code>`, and base64/embedded images into `DocumentIR`.
  - Writer: Emit a standalone, semantic HTML5 document with proper escaping, embedded images as data URIs (when present), and a clean minimal print-friendly CSS stylesheet.
- [x] **`RTF` Reader & Writer:**
  - Reader: Pure-Rust RTF lexer/parser handling control groups `{...}`, font/encoding tables, Unicode escapes (`\uN?`) and hex escapes (`\'hh`), paragraphs (`\par`), bold/italic/underline, headings/font sizes, and basic `\trowd`/`\cell` tables into `DocumentIR`.
  - Writer: Emit standards-compliant RTF 1.9 (`{\rtf1\ansi\ansicpg1252\uc1 ...}`) with proper Unicode `\uN?` escaping so non-ASCII/CJK/accented text opens flawlessly in Word, WordPad, TextEdit, and LibreOffice.
- [x] **`TEX` (LaTeX) Reader & Writer:**
  - Reader: Structural LaTeX parser extracting document title/author metadata, sectioning commands (`\chapter`, `\section`..`\paragraph`), inline commands (`\textbf`, `\textit`, `\underline`, `\texttt`, `\href`), `itemize`/`enumerate` lists, `verbatim`/`lstlisting` code blocks, `tabular` tables, and inline/display math (`$...$`, `\[...\]`, `equation`) into `DocumentIR`.
  - Writer: Emit clean, well-structured compilable LaTeX (`\documentclass{article}` with `utf8`, `amsmath`, `hyperref`, `booktabs`/`longtable`, and proper special-character escaping for `%`, `$`, `&`, `_`, `#`, `{`, `}`, `~`, `^`, `\`).
- [x] **Register All 5 Formats in `ConverterRegistry`:**
  - Enable all `5 × 4 = 20` pairwise conversions among `TXT`, `MD`, `HTML`, `RTF`, and `TEX`.

### Verification & Exit Criteria
- Comprehensive unit & round-trip test suite in `crates/toolkit-core` verifying headings, Unicode text, nested lists, tables, code blocks, and math across all 20 pairwise combinations of `TXT`, `MD`, `HTML`, `RTF`, and `TEX`.
- `cargo test --workspace` and `cargo check --package toolkit-core --target aarch64-linux-android` pass with zero warnings/errors.

---

## Phase 4 — Office & Rescue Document Converters (`DOCX`, `ODT` + `DOCM`, `DOTX`, `DOC`, `PAGES`)

### Objective
Implement two-way OpenXML (`DOCX`) and OpenDocument (`ODT`) readers/writers plus the four input-only rescue readers (`DOCM`, `DOTX`, `DOC`, `PAGES`) in pure cross-platform Rust inside `crates/toolkit-core`.

### Implementation Tasks
- [x] **`DOCX` Two-Way Reader & Writer:**
  - Reader: Open `.docx` ZIP archive (`zip` + `quick-xml`), parse `word/document.xml`, `word/styles.xml` (heading styles), `word/numbering.xml` (ordered/unordered lists), `word/_rels/document.xml.rels` (hyperlinks & image relationships), and `word/media/*` embedded images into `DocumentIR` (including paragraphs, run formatting, tables, page breaks).
  - Writer: Construct valid OOXML `.docx` archives (`[Content_Types].xml`, `_rels/.rels`, `word/document.xml`, `word/styles.xml`, `word/numbering.xml`, `word/_rels/document.xml.rels`, and embedded `word/media/*` images) verified against MS Word & LibreOffice schema expectations.
- [x] **`DOCM` & `DOTX` Input-Only Rescue Readers:**
  - Route `.docm` and `.dotx` inputs through the OpenXML reader while explicitly ignoring/stripping `word/vbaProject.bin` and macro relationships so rescued outputs are 100% macro-free.
- [x] **`ODT` Two-Way Reader & Writer:**
  - Reader: Parse ODF ZIP archives (`content.xml`, `styles.xml`, `meta.xml`, `Pictures/*`) handling `text:h`, `text:p`, `text:span` automatic styles, `text:list`, `table:table`, hyperlinks, and `draw:image` into `DocumentIR`.
  - Writer: Emit valid ODF 1.2/1.3 `.odt` ZIP packages (ensuring `mimetype` is the very first ZIP entry stored uncompressed with `CompressionMethod::Stored`, plus `META-INF/manifest.xml`, `styles.xml`, `content.xml`, and `Pictures/*`).
- [x] **`DOC` (Word 97–2003 Binary) Input-Only Rescue Reader:**
  - Parse OLE2 Compound File Binary containers via the pure-Rust `cfb` crate: read `WordDocument` File Information Block (FIB) and `1Table`/`0Table` `Clx` Piece Table to decode compressed CP1252 and uncompressed UTF-16LE character streams, mapping paragraph boundaries (`\r`), table cell markers (`\x07`), and core character/heading properties into `DocumentIR` (with graceful error handling for encrypted/corrupted legacy `.doc` files).
- [x] **`PAGES` (Apple Pages) Input-Only Rescue Reader:**
  - Inspect `.pages` packages via pure-Rust `zip`:
    1. Detect and expose embedded `QuickLook/Preview.pdf` bytes when present (enabling lossless visual rescue in Phase 5's `PAGES → PDF` fast path).
    2. Decode Apple iWork `.iwa` streams (framed Snappy compression via `snap` crate + Protobuf wire-format reader over `Index/Document.iwa` & archive chunks, plus XML fallback for legacy iWork '09 `index.xml`) to extract document text, paragraph hierarchy, and embedded media into `DocumentIR` for editable `PAGES → DOCX / ODT / MD / TXT / HTML / RTF / TEX` conversions.
- [x] **Register All Office & Rescue Formats in `ConverterRegistry`.**

### Verification & Exit Criteria
- Unit & integration tests in `crates/toolkit-core` testing `DOCX ↔ ODT`, `DOCX ↔ MD/HTML/RTF/TXT/TEX`, macro-stripping on `DOCM`/`DOTX`, OLE2 `.doc` piece-table extraction, and `.pages` archive extraction.
- `cargo test --workspace` and `cargo check --package toolkit-core --target aarch64-linux-android` pass cleanly.

---

## Phase 5 — Offline PDF Engine (`* → PDF` via Typst & Bundled Fonts + `PDF → *` Reconstruction)

### Objective
Deliver high-quality, 100% offline PDF generation and PDF-to-editable-document reconstruction in `crates/toolkit-core` without relying on Windows-only fonts or external CLI installations.

### Implementation Tasks
- [x] **Cross-Platform `FontProvider` & Bundled Fallback Fonts:**
  - Embed a compact, permissively licensed (SIL OFL / Apache-2.0) metric-compatible font set (Sans, Serif, Monospace, and Math—e.g., Liberation / Typst default New Computer Modern Math subset) so `* → PDF` and `TEX → PDF` work identically offline on Windows and Android without requiring `C:\Windows\Fonts`.
  - Add optional non-fatal system font discovery on desktop for extended CJK/regional Unicode scripts.
- [x] **`* → PDF` Writer (Pure-Rust `typst` + `typst-pdf`):**
  - Implement an in-memory Typst `World` backed by `FontProvider` and virtual staging assets (for embedded images from `DocumentIR`).
  - Translate `DocumentIR` blocks (headings, styled runs, hyperlinks, nested lists, multi-column tables, code blocks, math equations—using `mitex` or native LaTeX-math-to-Typst translation for `TEX` math, page breaks, and images) into clean Typst markup/content and compile directly to PDF bytes via `typst-pdf`.
  - Support configurable PDF options (`PageSize`: `A4` / `Letter`, margins).
  - Wire the **`PAGES → PDF` Fast Path**: if a `.pages` archive contains an embedded `QuickLook/Preview.pdf`, extract it directly (falling back to `DocumentIR → Typst PDF` when absent).
- [x] **`PDF → DocumentIR` Reader (`PDF → DOCX / ODT / RTF / HTML / MD / TXT / TEX`):**
  - Implement pure-Rust PDF parsing (`lopdf` / PDF content-stream interpreter with ToUnicode CMap & standard encoding decoding):
    - Extract positioned text spans `(x, y, width, font_size, is_bold, is_italic, text)` per page.
    - Reconstruct reading order, join soft-wrapped lines into paragraphs while preserving true paragraph/section breaks, infer heading levels (`H1`–`H3`) from relative font-size clusters, detect bulleted/numbered list prefixes, reconstruct aligned tabular rows/columns into `Block::Table`, and extract embedded JPEG/PNG XObject images.
  - Detect encrypted/password-protected PDFs and **scanned image-only PDFs** (pages with images but zero extractable text glyphs) and return clear, actionable typed error variants (`ConversionError::EncryptedPdf`, `ConversionError::ScannedPdfNoTextLayer`) rather than silently outputting blank documents.

### Verification & Exit Criteria
- Integration tests verifying:
  - `DOCX → PDF`, `MD → PDF`, `HTML → PDF`, `TEX → PDF`, `ODT → PDF`, `RTF → PDF`, `TXT → PDF` produce valid, multi-page parseable PDFs with non-empty text layers and embedded fonts.
  - `PDF → DOCX`, `PDF → MD`, `PDF → HTML`, `PDF → TXT` accurately recover headings, paragraphs, lists, and tables from generated test PDFs.
  - Encrypted or image-only PDFs return clear user-facing errors.
- `cargo test --workspace` and `cargo check --package toolkit-core --target aarch64-linux-android` pass cleanly.

---

## Phase 6 — Batch Job Scheduler, Live Zero-Byte IPC Wiring & End-to-End Integration

### Objective
Connect the full `toolkit-core` document conversion engine to the React UI with multi-core parallel batch execution, live progress streaming, instant cancellation, and non-destructive output file safety.

### Implementation Tasks
- [x] **Platform-Aware `JobScheduler` (`crates/toolkit-core/src/jobs`):**
  - Implement multi-core parallel job execution bounded by `PlatformResourceProfile` (`max(1, logical_cpus - 1)` workers on Windows desktop; `1–2` workers profile ready for Android).
  - Support cooperative `CancellationToken` checks before/during parsing, typesetting, and writing so canceling a job aborts work promptly and purges its `TempJobDir`.
  - **Non-Destructive Output File Safety:** Never overwrite the user's input file. Default output saves alongside the source file (or inside the user-selected output folder) and automatically disambiguates filename collisions (`contract.pdf` → `contract (1).pdf`). Write output atomically via temp file + rename so canceled/failed jobs never leave half-written corrupt output files in the user's folder.
- [x] **Zero-Byte Tauri v2 IPC Commands (`src-tauri`):**
  - `inspect_files(paths)`: Validates selected/dropped files, detects true format via `toolkit-core`, checks file size, and returns lightweight metadata descriptors.
  - `start_batch_conversion(requests, on_progress: Channel<JobProgressEvent>)`: Enqueues batch jobs and streams `Queued`, `Running { percent, stage }`, `Completed { output_path, output_size }`, `Failed { message }`, and `Canceled` events to the frontend with zero file bytes crossing IPC.
  - `cancel_job(job_id)` / `cancel_all_jobs()`.
  - `reveal_in_folder(path)`: Opens Windows File Explorer highlighting the converted file.
- [x] **End-to-End Frontend Queue Integration & UX Polish:**
  - Replace any Phase 2 mock conversion actions with live `inspect_files`, `start_batch_conversion`, `cancel_job`, and `reveal_in_folder` calls.
  - Wire Tauri window drag-and-drop (`onDragDropEvent`) so dragging multiple mixed documents (`.pdf`, `.docx`, `.md`, `.pages`, `.tex`, etc.) anywhere onto the dropzone queues them immediately with smart default target formats (e.g., `PDF` defaults to `DOCX`; all non-PDF formats default to `PDF`).
  - Surface clear, human-friendly inline error messages per file (e.g., scanned PDF notice, password-protected file notice) without failing the rest of a multi-file batch.
  - Run startup `sweep_orphaned_staging_dirs()` on app launch.

### Verification & Exit Criteria
- Full test suite (`cargo test --workspace`), clippy/lints, frontend `tsc --noEmit`, Vite build, and Android portability check (`cargo check --package toolkit-core --target aarch64-linux-android`) pass with zero errors.
- Interactive end-to-end batch conversion, cancellation, drag-and-drop, and `Show in Folder` verified in `tauri dev`.

---

## Phase 7 — Production Windows `.exe` Build, `README.md` & GitHub Releases Setup

### Objective
Compile and optimize the production Windows `.exe` and installer, set up automated GitHub Releases workflows, add a public `README.md` with a direct download link, and publish the `v0.1.0` GitHub Release page on `Knickss/localconvert` so downloading the `.exe` is effortless.

### Implementation Tasks
- [x] **Production Binary & Installer Configuration:**
  - Tune Cargo `[profile.release]` (`lto = true`, `codegen-units = 1`, `strip = true`) for compact binary size and peak conversion speed.
  - Verify Windows bundle metadata in `src-tauri/tauri.conf.json` (version `0.1.0`, publisher/description metadata, Vault Emerald `.ico`, NSIS setup `.exe` target) and run a clean production `tauri build`.
  - Generate `SHA256SUMS.txt` checksums for the built Windows NSIS setup `.exe` and standalone `localconvert.exe` so users can verify download integrity.
- [x] **GitHub Actions CI & Automated Release Workflow (`.github/workflows/`):**
  - `ci.yml`: Runs `cargo test --workspace`, `cargo check -p toolkit-core --target aarch64-linux-android`, and frontend type-check/build on pushes and PRs.
  - `release.yml`: Triggered on `v*` tags (and `workflow_dispatch`); builds the Windows release binaries on `windows-latest`, generates `SHA256SUMS.txt`, and uploads the `.exe` artifacts directly to the GitHub Releases page so future versions publish automatically.
- [x] **Public `README.md` with Direct Download Access:**
  - Create a concise root `README.md` featuring a prominent **Download for Windows (`.exe`)** link pointing straight to `https://github.com/Knickss/localconvert/releases/latest`, offline privacy highlights, the v0.1 12-format document support table, and local build instructions.
- [x] **Publish `v0.1.0` on GitHub Releases *(with user confirmation before push/release per `AGENTS.md`)*:**
  - Once confirmed by the user, tag `v0.1.0` and publish the GitHub Release via `gh release create v0.1.0` attaching the Windows installer `.exe`, standalone portable `localconvert.exe`, and `SHA256SUMS.txt` with clean release notes.

### Verification & Exit Criteria
- Production `tauri build` completes cleanly and produces a working `localconvert.exe` and Windows NSIS setup `.exe` with embedded icons and strict offline permissions.
- GitHub Releases page (`https://github.com/Knickss/localconvert/releases`) is live (upon user approval to push/publish) with one-click `.exe` downloads and `SHA256SUMS.txt`, linked directly from `README.md`.
- All 7 phases in this document are marked `[x] Completed`, and any final release/packaging lessons are recorded in `docs/ARCHITECTURE.md`.
