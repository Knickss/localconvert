# Project Vision — Local Privacy & File Utility Toolkit

## 1. Core Motivation & Philosophy

Free online file converters and utility websites come with an unacceptable trade-off: **you must upload your files to someone else's server**. For tax records, signed contracts, personal IDs, medical documents, private photos, or proprietary work files, a website's "we delete your files after 1 hour" promise is meaningless—once a file leaves your machine, you no longer control it.

**Toolkit** is an open-source, 100% offline, native local application built for personal reliability and public transparency. Every byte stays on your own hardware.

### Non-Negotiable Principles
1. **Strict Local Privacy (Zero Network Required):** All conversions, redactions, scrubbing, and cryptographic operations execute locally on-device. Network permissions are disabled at the application capability boundary—there is no telemetry, no analytics, and no cloud fallback.
2. **Open Source & Auditable:** Built in the open so any user or security reviewer can inspect how sensitive files are read, processed, and cleaned up.
3. **Native Hardware Performance:** Fast startup, zero UI freezing during heavy jobs, multi-core parallel batch processing, and streaming disk I/O to keep RAM usage low even on multi-gigabyte files.
4. **Desktop First, Mobile Next:** Shipped first as a fast Windows executable (`.exe`), and architected from Day 1 to compile and run cleanly as a native Android application (`.apk` / `.aab`) from the same core codebase.

---

## 2. Technology Stack

| Layer | Technology | Role |
| :--- | :--- | :--- |
| **App Runtime & Shell** | **Tauri v2** | Produces lightweight Windows `.exe` (WebView2) now and Android `.apk`/`.aab` (Android System WebView) next |
| **Core Processing Engine** | **Rust** | Memory-safe, native-speed file conversion, PDF processing, cryptography, hashing, and streaming I/O |
| **Frontend Framework** | **React + TypeScript + Vite** | Modular, responsive, fast-loading tool interfaces |
| **UI Component System** | **`shadcn/ui` + Tailwind CSS** | Full visual control, zero runtime CSS overhead, pointer- and touch-friendly primitives |

*(Note: Visual UI design and layout direction will be finalized separately by the project designer before frontend view implementation.)*

---

## 3. Complete Feature Roadmap

Toolkit is designed as an all-in-one local utility suite organized into modular services:

### A. Universal File Format Converters
* **Documents *(Iteration 1 Focus)*** — Conversion across a curated lineup of **12 practical document formats**: 8 full two-way core formats (`PDF`, `DOCX`, `ODT`, `RTF`, `HTML`, `MD`, `TXT`, `TEX`) plus 4 input-only rescue formats (`DOC`, `DOCM`, `DOTX`, `PAGES`)—trimmed from CloudConvert's 23-format list to cut dead 1990s bloat (see Section 4).
* **Images** — Batch format conversion, resizing, quality/compression tuning (e.g., PNG, JPEG, WebP, AVIF, BMP, TIFF, GIF, ICO, HEIC, SVG).
* **Audio** — Local audio transcoding, bitrate/sample-rate adjustment, and audio track extraction (e.g., MP3, WAV, FLAC, AAC, OGG, OPUS, M4A).
* **Video** — Container and codec conversion, compression, trimming, and video-to-GIF export (e.g., MP4, MKV, WebM, MOV, AVI).
* *(Future Optional Format Categories)* — Spreadsheets, Presentations/Slides, E-books, Archives, Vectors, Fonts.

### B. Offline PDF Utility Suite
* **Merge PDFs:** Combine multiple PDF documents into one file in custom order.
* **Split PDFs:** Extract specific pages, page ranges, or split every *N* pages into separate files.
* **Reorder, Rotate & Delete Pages:** Interactive page-level organization before saving.
* **True Text & Area Redaction:** Permanently strip underlying text glyphs, vector objects, and hidden metadata under redacted regions (never a superficial black rectangle overlay).
* **Offline PDF Compression:** Downsample embedded images, deduplicate streams, and strip bloat without uploading confidential PDFs anywhere.

### C. Privacy & Security Tools
* **Metadata & EXIF Scrubber:** Inspect and strip hidden metadata—GPS coordinates, device serial numbers, author names, edit history, XMP/IPTC/EXIF tags—from images, PDFs, Office files, and media.
* **Local File Encryption:** Password- or keyfile-based authenticated encryption (e.g., AES-256-GCM / XChaCha20-Poly1305 with Argon2id key derivation) so sensitive archives or documents can be safely stored or backed up anywhere.
* **Secure File Shredder:** Overwrite, truncate, rename, and unlink sensitive local files to prevent trivial file-recovery carving, accompanied by clear flash/SSD storage guidance.

### D. Verification & Generation Utilities
* **Hash & Checksum Verifier:** Compute and compare file digests (`MD5`, `SHA-1`, `SHA-256`, `SHA-512`, `BLAKE3`, `CRC32`) using streaming I/O for instant verification of large ISOs, installers, or backups.
* **Offline QR Code Generator:** Generate customizable QR codes (URLs, plain text, Wi-Fi login payloads, vCards) and export crisp `SVG`, `PNG`, or `PDF` outputs offline.

---

## 4. Iteration 1 Scope — Document File Converter

Iteration 1 focuses exclusively on building the **core application foundation** and the **Document File Converter**. Starting from CloudConvert's 23-format catalog, we audited real-world usage and pruned 11 dead, hyper-regional, or obsolete formats—landing on a high-signal **12-format lineup** split into **8 Core Two-Way Formats** and **4 Input-Only Rescue Formats**:

### A. Core Two-Way Formats (8 Formats — Full Input & Output)

| Format | Name | Primary Use Cases |
| :--- | :--- | :--- |
| **`PDF`** | Portable Document Format | Universal sharing, contracts, forms, print-ready output |
| **`DOCX`** | Microsoft Word Open XML | Global standard for editable office documents |
| **`ODT`** | OpenDocument Text | LibreOffice & public-sector open office standard |
| **`RTF`** | Rich Text Format | Lightweight cross-OS styled text supported natively everywhere |
| **`HTML`** | HyperText Markup Language | Web publishing, email templates, rich structured documents |
| **`MD`** | Markdown | Universal notes, documentation, Obsidian/Notion/GitHub/AI workflows |
| **`TXT`** | Plain Text | Universal unformatted text extraction and clean notes |
| **`TEX`** | LaTeX Source | Academic papers, STEM typesetting, math, and resumes |

### B. Input-Only "Rescue" Formats (4 Formats — Convert *From* Only)
Users never need to create *new* legacy binary `.doc` files, macro-enabled files, or proprietary Apple `.pages` archives—so these never clutter the **"Convert To"** output menu, while still rescuing files users receive or download:

| Format | Name | Rescue Purpose |
| :--- | :--- | :--- |
| **`DOC`** | Word 97–2003 Binary Document | Rescue older `.doc` downloads and legacy attachments into `PDF`, `DOCX`, or `TXT` |
| **`DOCM`** | Word Macro-Enabled Open XML | Convert macro-bearing `.docm` files into safe, macro-free `PDF` or `DOCX` |
| **`DOTX`** | Word Open XML Template | Convert `.dotx` document templates into standard `DOCX` or `PDF` files |
| **`PAGES`** | Apple Pages Document | Rescue `.pages` attachments sent by Mac/iPhone/iPad users on Windows & Android |

### C. Explicitly Excluded Formats (11 Dropped)
The remaining 11 formats from CloudConvert (`SDW`, `LWP`, `WPS`, `ABW`, `ZABW`, `DOT`, `WPD`, `HWP`, `HWPX`, `DJVU`, `RST`) are intentionally excluded due to 15–25+ year obsolescence, near-zero global usage outside single-country government systems, or GPL C++ library bloat (`DjVuLibre`).

### Flagship Iteration 1 Workflows & Capabilities
* High-demand conversions such as **`PDF → DOCX`** (editable Word export), **`DOCX → PDF`** (print-ready PDF), and **`HTML / MD → PDF / DOCX / TXT`**.
* Multi-file **batch conversion queue** with real-time per-file progress, cancellation, and clear error reporting.
* Runtime **capability matrix** so the UI accurately reflects every valid `Source → Target` conversion pair and any format-specific options (page size, margins, encoding, font fallback).
* Zero leftover temporary data—any intermediate staging files created during complex conversions are immediately purged upon completion or cancellation.
