# Iteration 4 Implementation Plan — LocalConvert v0.4 (Video File Converter)

> **Multi-Session Execution Protocol (Anti-Context-Rot Rule)**
>
> **CRITICAL:** Every phase in this plan MUST be executed in its **own brand-new chat session**. **Never** implement more than one phase in a single chat session, even if context seems available. Video demuxers, muxers, codecs, frame transforms, IPC wiring, and React UI span distinct technical layers—isolating one phase per fresh chat session prevents context window exhaustion, context rot, and cross-layer regressions.
>
> ### Workflow for Starting Each New Session
> 1. **Open a brand-new chat session** and paste the exact starter prompt shown at the top of the target phase:
>    > *"Read `AGENTS.md`, `docs/VISION.md`, `docs/ARCHITECTURE.md`, and `docs/VIDEO_IMPLEMENTATION_PLAN.md`, then implement Phase X."*
> 2. **Before writing any code**, the agent must:
>    * Confirm in the **Phase Status Tracker** below that every preceding phase is marked `[x] Completed` and the requested phase is `[ ] Pending`.
>    * Read the latest entries at the bottom of `docs/ARCHITECTURE.md` (**Section 7 — Living Agent Log**) to pick up crate quirks, MSVC `vcvars64.bat` setup, `-j 2` debug-link RAM bounds, and cross-platform caveats recorded by prior sessions.
>    * Follow each phase's **Targeted Context Scope**: inspect **only** the files listed for that phase instead of reading unrelated Document, Image, or Audio engine modules into the context window.
> 3. **During implementation**, keep changes strictly scoped to the active phase:
>    * Do **not** prematurely scaffold or implement tasks belonging to later phases.
>    * Keep all existing Iteration 1 Document (`12` formats, `88` pairs), Iteration 2 Image (`10` formats, `72` pairs), and Iteration 3 Audio (`12` formats, `88` pairs) functionality and tests 100% green at every phase.
> 4. **Before ending the session (Mandatory Session Handoff)**, the agent must:
>    * Run every command listed under **Verification & Exit Criteria** for the active phase and resolve all errors and warnings. *(Windows sandbox note: when `link.exe` is not on the default shell `PATH`, source MSVC `vcvars64.bat` before running Cargo build/test/target commands, and pass `-j 2` to `cargo test --workspace` to bound parallel PDB link RAM.)*
>    * Check off completed tasks (`[x]`) and update the active row in the **Phase Status Tracker** in `docs/VIDEO_IMPLEMENTATION_PLAN.md` to `[x] Completed`.
>    * Append a dated entry to `docs/ARCHITECTURE.md` (**Section 7 — Living Agent Log**) documenting crate versions, bitstream/container quirks, and Android portability verification.
>    * Provide a ready-to-paste commit message in the final reply per `AGENTS.md` (do **not** run `git commit` unless explicitly requested by the user), then **stop** so the next phase begins in a fresh chat session.

---

## Phase Status Tracker

| Phase | Title | Primary Layer | Status |
| :--- | :--- | :--- | :--- |
| **Phase 1** | Video Format Registry, Magic-Byte/Container Sniffing, `< 3 ms` Header Probing & Domain Types | `crates/toolkit-core` | `[x] Completed` |
| **Phase 2** | Modern Container Demuxers, Fast-Start/Indexed Muxers & Smart Lossless Remuxing (`MP4`, `MOV`, `3GP`, `MKV`, `WEBM`) | `crates/toolkit-core` | `[x] Completed` |
| **Phase 3** | Legacy & Broadcast Rescue Containers (`AVI` Two-Way + `TS` & `FLV` Rescue Demuxers) | `crates/toolkit-core` | `[x] Completed` |
| **Phase 4** | Bounded $O(1)$-Memory Video Frame Transform Pipeline & Core Transcoding Codecs (`H.264`, `MJPEG`, `HEVC` Rescue) | `crates/toolkit-core` | `[x] Completed` |
| **Phase 5** | Open Web Codecs (`VP9`, `VP8`, `AV1`) & Two-Way Animated `GIF` Engine (`Video ↔ GIF`) — Completing All 48 Pairs | `crates/toolkit-core` | `[x] Completed` |
| **Phase 6** | Unified 4-Domain `JobScheduler` (`Documents` + `Images` + `Audio` + `Video`) & Zero-Byte Video Tauri IPC | `toolkit-core` + `src-tauri` | `[x] Completed` |
| **Phase 7** | Sidebar Activation, 4-Tab Queue Isolation & Video Converter Workspace UI | `src/` (React + TS) | `[x] Completed` |
| **Phase 8** | End-to-End Stress Hardening, Panic Audit, `README.md` Update & `v0.4.0` Production Windows Build | Full Workspace & CI | `[x] Completed` |

---

## Scope, Architecture & UI Specification (Iteration 4 Reference)

Iteration 4 activates the **`Video`** category in LocalConvert (`v0.4.0`)—completing all four Universal File Format Converter tabs (`Documents`, `Images`, `Audio`, `Video`) defined in `docs/VISION.md` Section 3A (*"Container and codec conversion, compression, trimming, and video-to-GIF export (e.g., MP4, MKV, WebM, MOV, AVI)"*).

Just like Iterations 1–3, Iteration 4 delivers 100% offline local conversion—combining **instant zero-loss packet remuxing** (when codecs and geometry already match the target container) with **full pure-Rust frame transcoding, compression, resolution scaling, rotation normalization, sample-accurate A/V trimming, audio muting, metadata stripping, and two-way animated GIF conversion**—while keeping `crates/toolkit-core` 100% portable to `aarch64-linux-android` with zero Android NDK C/C++ compiler and zero external `ffmpeg.exe` dependency.

### 1. Curated Video Format Lineup (`9 Formats` → `48 Conversion Pairs`)

Following LocalConvert's high-signal pruning philosophy, Iteration 4 supports **9 high-demand video & animation formats** split into **6 Core Two-Way Formats** and **3 Input-Only Rescue Formats**:

#### A. Core Two-Way Video & Animation Formats (`6 Formats — Input ↔ Output`)

| Format | Extensions | Name | Capabilities & Notes |
| :--- | :--- | :--- | :--- |
| **`MP4`** | `.mp4`, `.m4v` | MPEG-4 Video Container | Universal hardware/browser standard. Encodes fast-start (`moov`-before-`mdat`) `H.264 / AVC` (`YUV 4:2:0`) + `AAC-LC` audio (or zero-loss packet remux when compatible); decodes `H.264`, `HEVC / H.265`, `VP9`, `AV1`, and `MJPEG` video + `AAC`/`HE-AAC`/`ALAC`/`MP3`/`Opus`/`FLAC`/`PCM` audio |
| **`MKV`** | `.mkv` | Matroska Multimedia Container | Open archival & OBS recording container. Encodes indexed EBML (`SeekHead` + `Cues`) carrying `H.264` or `VP9` video + `Opus` or `AAC` audio (with lossless stream-copy from `MP4`/`MOV`/`WEBM`/`TS`/`FLV`); decodes `H.264`, `HEVC`, `VP9`, `VP8`, `AV1`, `MJPEG` + all supported audio codecs |
| **`WEBM`** | `.webm` | WebM Open Web Media | Royalty-free HTML5 `<video>`, `MediaRecorder`, and chat-embed container. Encodes indexed WebM (`Cues`) carrying `VP9` video + `Opus` (`48 kHz`) audio (or lossless remux from `VP9`/`VP8` + `Opus`/`Vorbis`); decodes `VP8`, `VP9`, and `AV1` + `Opus`/`Vorbis` |
| **`MOV`** | `.mov`, `.qt` | Apple QuickTime Movie | Apple camera, screen-recording, and NLE container. Encodes fast-start QuickTime (`qt  ` brand) carrying `H.264` + `AAC-LC` (or `Linear PCM`) audio; decodes `H.264`, `HEVC` (iPhone 4K/60fps), `MJPEG`, `VP9`, `AV1` + `AAC`/`ALAC`/`PCM`/`MP3`/`Opus` with automatic `tkhd` rotation matrix normalization |
| **`AVI`** | `.avi` | Audio Video Interleave | Legacy Windows, dashcam, industrial/medical, and OpenCV RIFF container. Encodes indexed `RIFF....AVI ` (`idx1`) carrying universally playable `MJPEG` (`MJPG`) video + `16-bit PCM` audio; decodes `MJPG`, `H.264`, `VP8`, `VP9`, and raw uncompressed `DIB` frames + `PCM`/`MP3`/`AAC`/`ADPCM` audio |
| **`GIF`** | `.gif` | Animated GIF (`GIF89a`) | **Two-way animation workflow:** exports high-quality animated `GIF89a` from any video (`NeuQuant` adaptive 256-color palettes + dithering, dirty-rect delta optimization, `10–24 fps`, loop control), **and** converts bloated multi-megabyte animated `.gif` files into compact silent `MP4` / `WEBM` / `MKV` / `MOV` / `AVI` clips (`90%+` size reduction) |

#### B. Input-Only Rescue Video Formats (`3 Formats — Input → Core Output`)

Exposed as accepted inputs (with dashed `Rescue` badges) to rescue broadcast, streaming, camcorder, and legacy mobile captures into modern containers—**never** cluttering `"Convert to"` target dropdowns:

| Format | Extensions | Name | Rescue Purpose |
| :--- | :--- | :--- | :--- |
| **`TS`** | `.ts`, `.mts`, `.m2ts` | MPEG Transport Stream / AVCHD | Rescues HLS/stream captures, OBS crash-safe `.ts` recordings, and Sony/Canon/Panasonic `.mts`/`.m2ts` camcorder clips (`188`/`192`-byte packets carrying `H.264`/`HEVC` + `AAC`/`MP3`) into `MP4`, `MKV`, `WEBM`, or `GIF` |
| **`FLV`** | `.flv`, `.f4v` | Flash Video / RTMP Recording | Rescues archived `.flv`/`.f4v` downloads and RTMP stream dumps (`H.264` + `AAC`/`MP3`/`PCM`, plus Enhanced-RTMP `HEVC`/`VP9`/`AV1`) that modern Windows 11, macOS, and Android players no longer open natively |
| **`3GP`** | `.3gp`, `.3g2` | 3GPP Mobile Video | Rescues older mobile phone, dashcam, and MMS video attachments (`3gp*`/`3g2*` ISOBMFF containers carrying `H.264`/`HEVC`/`MJPEG` + `AAC`) into modern `MP4`, `WEBM`, `MKV`, or `GIF` |

#### C. Explicitly Excluded Legacy & Proprietary Formats

Formats such as `WMV` / `ASF` (proprietary Microsoft VC-1/WMV9 + WMA lacking permissive pure-Rust decoders), `MPG` / `MPEG` / `VOB` (1990s DVD/VCD MPEG-1/2 Program Streams tied to MPEG-2/AC-3 patents and GPL C decoders like `libmpeg2`), `OGV` (obsolete 2004 Theora video), and `RM` / `RMVB` / `SWF` / `DIVX` are intentionally excluded to preserve zero-C/zero-GPL purity and compact standalone binary size.

*(Total valid conversion pairs: $6 \times 5 + 3 \times 6 = 48$ pairs; identity $X \to X$ and `InputOnly` targets are excluded by `VideoCapabilityMatrix`, matching Iterations 1–3.)*

---

### 2. Non-Negotiable Cross-Platform, Streaming, Crate & License Guardrails

1. **Zero C/C++/ASM Build Scripts & Pluggable `MediaEngine` Trait Boundary (`docs/ARCHITECTURE.md` Section 6.1):**
   * `.github/workflows/ci.yml` and `release.yml` run `cargo check --package toolkit-core --target aarch64-linux-android` and `cargo clippy --package toolkit-core --target aarch64-linux-android` on standard runners **without** an Android NDK C compiler, `cmake`, `nasm`, `yasm`, or `clang`.
   * Define clean pluggable `VideoDemuxer`, `VideoMuxer`, `VideoFrameDecoder`, `VideoFrameEncoder`, and `DirectVideoEngine` (`MediaEngine`) traits inside `crates/toolkit-core` (keeping optional future Tier 2 desktop/hardware adapters isolated in `crates/toolkit-desktop-ext`), while implementing **100% of all 9 formats (`48` pairs) as Tier 1 `EngineTier::Embedded` pure-Rust engines inside `toolkit-core`**—requiring **no** `ffmpeg.exe` sidecar on Windows and **no** CLI subprocess spawning on Android.
   * Explicitly do **NOT** pull C/ASM/FFI crates (`ffmpeg-next`, `ffmpeg-sys-next`, `openh264-sys`, `x264`, `vpx-sys`, `libvpx`, `dav1d-sys`, `aom-sys`, `gstreamer`).
2. **Strict Permissive License Enforcement (`.github/workflows/ci.yml` `pr-guardrails`):**
   * CI rejects any package in `Cargo.lock` matching `\b(A?L?GPL)\b` unless dual-licensed with `MIT` or `Apache-2.0`.
   * **Strictly forbid** `rav1d-safe` (`AGPL-3.0-or-later`), `zenavif`/`zenwebp` (`AGPL-3.0`), `x264`/`x265` (`GPL`), and `ffmpeg` bindings (`LGPL`/`GPL`).
   * Reuse crates **already locked in `Cargo.lock`** first (`gif 0.14.2`, `color_quant 1.1.0`, `image 0.25.10`, `zune-jpeg 0.5.17`, `heifer 1.11.0` / `heifer-hevc-dec` / `heifer-av1-dec`, `rav1e 0.8.1`, `rusty_aac 2.3`, `rusty-opus 1.2`, `rusty_mp3 1.8`, `rusty_vorbis 0.6`, `rusty_flac 0.6`, `rubato 0.16`, `symphonia 0.5.5`), and add only verified permissive pure-Rust video codec crates:
     * **`H.264 / AVC` (Decode & Encode):** `rusty_h264` (`BSD-2-Clause`, `#![forbid(unsafe_code)]` core) configured with **`default-features = false, features = ["std", "asm"]`** so its optional `global-alloc` feature **never** overrides the process-wide `#[global_allocator]`!
     * **`VP9` (Decode & Encode):** `rusty_vp9` (`Apache-2.0`, zero transitive dependencies, zero build scripts).
     * **`VP8` (Decode):** `vp8-decoder` (`(MIT OR Apache-2.0) AND BSD-3-Clause`, pure Rust, zero dependencies) or `oxideav-vp8` (`MIT`).
     * **`HEVC / H.265` & `AV1` (Decode Rescue):** `rusty_h265` (`Apache-2.0`) or already-locked `heifer-hevc-dec` (`MIT OR Apache-2.0`), and `rusty_av1d` (`BSD-2-Clause`) or already-locked `heifer-av1-dec` (`MIT OR Apache-2.0`).
     * Every newly added crate must pass `cargo metadata` license verification and `cargo check --package toolkit-core --target aarch64-linux-android` immediately upon addition.
3. **Bounded $O(1)$-Memory Streaming Packet & Frame Architecture (Android LMKD Protection):**
   * **Never buffer all video frames or full `mdat`/`Cluster` streams in RAM!** Decoding 60 seconds of `1080p @ 30fps` into `Vec<RgbaImage>` would consume `~15 GB` of RAM and crash desktop and mobile devices instantly.
   * Demuxers must pull one compressed packet at a time from `Read + Seek` handles; transcoders must decode, rotate/resize, and encode one frame at a time; fast-start (`MP4`, `MOV`) and indexed (`MKV`, `WEBM`, `AVI`) muxers must stream encoded packet payloads to `StagingFileGuard`-protected scratch files inside `TempJobDir`, retaining only compact `16–24 byte` packet-index records in memory before finalizing headers and `64 KiB` cancel-checked chunk copying.
   * Throttle concurrent heavy video jobs inside `JobScheduler` via `PlatformResourceProfile::max_concurrent_video_jobs` (`clamp(logical_cpus / 2, 1, 4)` on desktop; `1` on mobile) so parallel software video encoders never exhaust RAM while allowing lightweight Document/Image/Audio jobs to continue on remaining workers.
4. **Smart Zero-Loss Stream Copy vs. Full Transcode + Rotation & Even-Dimension Integrity:**
   * When `options.quality == VideoQualityPreset::Auto` (*Smart*), `resolution == Original`, `fps == None`, `trim == None`, source rotation is `0°`, and the source video codec is natively valid in the target container (`H.264` in `MP4`/`MOV`/`MKV`; `VP9`/`VP8` in `WEBM`/`MKV`), **stream-copy the compressed video bitstream losslessly** (remuxing audio directly if compatible, or transcoding only the audio stream—e.g., `MKV (H.264 + Opus) → MP4 (H.264 copied + AAC encoded)`—or stripping audio when `mute_audio == true`).
   * Whenever the user chooses an explicit compression preset (`High`, `Balanced`, `Compact`), resizes (`1080p`/`720p`/`480p`/`360p`), caps FPS, trims `[start_ms, end_ms)`, converts rotated mobile video (`tkhd` `90°`/`180°`/`270°`), or changes codec families (`MP4 → WEBM`, `MOV HEVC → MP4 H.264`, `* → AVI`, `* ↔ GIF`), run the full frame-accurate transcode pipeline:
     * Bake `90°`/`180°`/`270°` rotation into canonical upright pixels before scaling, and emit an identity (`0°`) `tkhd` matrix on output.
     * Align target `(width, height)` to **even integers `>= 2`** for `YUV 4:2:0` (`H.264` and `VP9`) so odd-sized GIFs or crops never fail chroma subsampling.
5. **Privacy-Default Metadata Stripping & Zero-Byte IPC:**
   * Default `strip_metadata: true`: omit GPS coordinates (`©xyz` / `com.apple.quicktime.location.ISO6709`), device serial/model atoms, creation timestamps, user/account tags, Matroska `Tags`/muxing-app PII, RIFF `LIST/INFO`, and FLV `onMetaData` user strings by default.
   * Never pass video frames, thumbnails, or raw bytes across Tauri IPC—only paths, lightweight header metadata, and `Channel<JobProgressEvent>` progress updates.

---

### 3. Visual & UX Specification (`Video` Page)

* **Design Language (`AGENTS.md`):** Reuse LocalConvert's established visual system (dark default + full light mode, Vault Emerald primary accents, zero decorative gradients, sparing borders, clear typographic hierarchy, and `min-h-11` mobile touch targets down to `360px` width).
* **Sidebar Completion & 4-Tab Queue Isolation:**
  * Enable **`Video`** in `AppSidebar.tsx` (`available: true` — removing the final `"Soon"` badge so all 4 converter categories `Documents`, `Images`, `Audio`, and `Video` are active!).
  * Keep `DocumentsPage`, `ImagesPage`, `AudioPage`, and `VideoPage` mounted simultaneously in `src/App.tsx` so switching across any of the 4 tabs mid-conversion preserves queued rows and active IPC channels without unmounting, while routing window drag-and-drop strictly to the active tab and scoping `Cancel all` / `Clear` via `cancelJobs(ownActiveJobIds)`.
* **Video Workspace (`Video Converter`):**
  * **Empty Dropzone:** Centered rectangular card (`"Select your video to convert"` / `"or drop video clips or animated GIFs here."`, `"Select Video"` primary button, concise format count footer).
  * **Queued Video State:**
    * Header bar: file count + completed count, batch **"Set all to"** target format quick-selector (when ≥ 2 compatible files are queued), **"+ Add more Videos"**, and **"Clear"**.
    * Collapsible inline **Output Settings** strip (`VideoOptionsPanel.tsx` — matching `ImageOptionsPanel` and `AudioOptionsPanel`'s clean `border-b bg-muted/15` layout with concise collapsed summary text, zero nested card clutter):
      * **Quality / Mode** (`Smart · Auto Remux` default, `High Quality`, `Balanced`, `Compact · Smaller File`).
      * **Resolution** (`Original` default, `1080p (1920×1080)`, `720p (1280×720)`, `480p (854×480)`, `360p (640×360)` — fit within bounding box preserving aspect ratio, never enlarging smaller sources).
      * **Frame Rate** (`Original` default — automatically capped at `15 fps` for `GIF` targets unless overridden; `60 fps`, `30 fps`, `24 fps`, `15 fps`, `10 fps`).
      * **Trim Clip** (compact optional `Start` and `End` timestamp inputs accepting `MM:SS`, `HH:MM:SS`, or seconds, e.g., `00:05` to `00:20`, with inline validation when `end <= start`).
      * **Audio & Privacy Switches:** `Remove audio` (`Mute` switch; subtly notes `GIF is always silent` when all targets are `GIF`), `Loop GIF` switch (conditionally shown when any queued target is `GIF`, enabled by default), and `Strip metadata & GPS` switch (**enabled by default**).
    * Per-video row (`VideoQueueFileRow.tsx`): filename, source format badge (`Two-Way` solid vs `TS Rescue` / `FLV Rescue` / `3GP Rescue` dashed), **`1920×1080 · 01:24 · 30 fps · H.264 · 24.6 MB`** probed header summary (showing `Animated · 48 frames` or `Silent` cleanly when applicable), `"Convert to"` target `Select<VideoFormat>`, live stage & progress bar (`Remuxing packets…`, `Transcoding frame 180/450…`, `Quantizing GIF frames…`), actionable inline `role="alert"` errors, and `Cancel` / `Show in Folder` / `Remove` buttons.
    * Footer bar: `"Save to"` output folder control (`Same folder as original` or custom folder) + `Cancel all` (scoped to video jobs) + primary `Convert` CTA.
  * **Format Catalog Section Underneath:**
    * Left: **`VIDEO FORMATS` (`9 listed`)** tap-to-inspect badges (`3GP`, `AVI`, `FLV`, `GIF`, `MKV`, `MOV`, `MP4`, `TS`, `WEBM`).
    * Right: **`COMMON CONVERSION TYPES`** (`MKV → MP4` *fast lossless OBS remux*, `MOV → MP4` *universal iPhone & QuickTime playback*, `MP4 → GIF` *animated clip export*, `GIF → MP4` *compact silent video*, `MP4 → WEBM` *royalty-free web video*).

---

## Phase 1 — Video Format Registry, Magic-Byte/Container Sniffing, `< 3 ms` Header Probing & Domain Types

> **Session Prompt:** *"Read `AGENTS.md`, `docs/VISION.md`, `docs/ARCHITECTURE.md`, and `docs/VIDEO_IMPLEMENTATION_PLAN.md`, then implement Phase 1."*
>
> **Targeted Context Scope (Do Not Bloat Context):** Read only `crates/toolkit-core/Cargo.toml`, `crates/toolkit-core/src/lib.rs`, `crates/toolkit-core/src/error.rs`, `crates/toolkit-core/src/formats/mod.rs`, `crates/toolkit-core/src/formats/audio.rs` (for ISOBMFF/EBML helper patterns), and `crates/toolkit-core/src/engines/mod.rs`. Do **not** read `src-tauri/`, `src/`, or document/image codec files.

### Objective
Establish the cross-platform video format domain strictly inside `crates/toolkit-core`—including the 9-format registry, `VideoCapabilityMatrix` (`48` pairs), extension-independent magic-byte & container sniffing, `< 3 ms` zero-frame-decode video header probing (including upright `tkhd` rotation dimensions), `VideoConversionOptions`, `VideoSafetyLimits`, error variants, and the `VideoConverterRegistry` / `MediaEngine` trait skeleton—without adding Cargo dependencies or touching `src-tauri/` or `src/`.

### Implementation Tasks
- [x] **Create `VideoFormat` & `VideoCapabilityMatrix` (`crates/toolkit-core/src/formats/video.rs`, re-exported from `formats`):**
  - Define `VideoFormat`:
    - Core Two-Way (`6`): `Mp4`, `Mkv`, `Webm`, `Mov`, `Avi`, `Gif` (`#[serde(rename_all = "lowercase")]`).
    - Input-Only Rescue (`3`): `Ts`, `Flv`, and `#[serde(rename = "3gp")] ThreeGp`.
  - Reuse `FormatRole` (`TwoWay` for the 6 core formats; `InputOnly` for `Ts`, `Flv`, `ThreeGp`) and `EngineTier` (`Embedded`).
  - Provide `ALL` (`9`), `CORE_TWO_WAY` (`6`), `INPUT_ONLY` (`3`), `code()` (`"MP4"`, `"MKV"`, `"WEBM"`, `"MOV"`, `"AVI"`, `"GIF"`, `"TS"`, `"FLV"`, `"3GP"`), `display_name()`, `primary_extension()`, `extensions()` (including `.m4v`, `.qt`, `.mts`, `.m2ts`, `.f4v`, `.3g2`), `from_extension()`, `supports_audio()` (`false` for `Gif`, `true` for all video containers), `supports_stream_copy()`, and sensible `default_target()` (`Mp4 → Webm`, `Mkv → Mp4`, `Webm → Mp4`, `Mov → Mp4`, `Avi → Mp4`, `Gif → Mp4`, `Ts → Mp4`, `Flv → Mp4`, `ThreeGp → Mp4`).
  - Build `VideoFormatInfo`, `VideoConversionPair`, and `VideoCapabilityMatrix::default()` generating all `48` valid pairs (`source != target` and `target.is_output_supported()`), attaching `ConversionOptionSpec` metadata per target format (`quality`, `resolution`, `fps`, `trim`, `stripMetadata` on all targets; `muteAudio` on `Mp4`/`Mkv`/`Webm`/`Mov`/`Avi`; `gifLoop` on `Gif`).
- [x] **Implement Extension-Independent Video Magic-Byte & Container Sniffing (`detect_video_format`):**
  - Implement `detect_video_format<R: Read + Seek>`, `detect_video_format_from_path`, and `detect_video_format_from_bytes` ignoring misleading file extensions:
    - **`GIF`:** `b"GIF87a"` or `b"GIF89a"` with non-zero logical screen `width` and `height` (`u16` LE at bytes `6..10`).
    - **`AVI`:** `b"RIFF"` + 4-byte size + (`b"AVI "` or `b"AVIX"`), explicitly never matching `RIFF....WAVE` or `RIFF....WEBP`.
    - **`FLV`:** `b"FLV\x01"` + valid flags byte (`(flags & 0xFA) == 0`) + big-endian `data_offset >= 9` (bounded `<= 1024`) + verified 4-byte `PreviousTagSize0 == 0` at `data_offset` so plain text beginning with `"FLV"` never false-matches.
    - **ISOBMFF `ftyp` & Atom Sniffing (`MP4` vs `MOV` vs `3GP` vs `FLV`/`.f4v`, rejecting `AVIF`/`HEIC` & audio-only `M4A`):**
      - Parse 32-bit, `size == 0`, and 64-bit extended `ftyp` boxes:
      - Explicitly return `None` for still-image brands (`avif`, `avis`, `heic`, `heix`, `hevc`, `hevx`, `mif1`, `msf1`) and dedicated audio-only brands (`M4A `, `M4B `, `M4R `).
      - Major brand `qt  ` (or `ftyp`-less legacy QuickTime starting with valid `moov`/`mdat`/`wide`/`free` boxes containing a `vide` handler track) → `VideoFormat::Mov`.
      - Major brand starting with `3gp` or `3g2` (`3gp1`..`3gp9`, `3ge6`, `3gg6`, `3g2a`..`3g2c`) → `VideoFormat::ThreeGp`.
      - Major brand `f4v ` / `F4V ` → `VideoFormat::Flv`.
      - Generic ISOBMFF brands (`isom`, `iso2`..`iso6`, `mp41`, `mp42`, `avc1`, `hvc1`, `M4V `, `dash`, `mp71`, `MSNV`, `XAVC`): walk bounded `moov -> trak -> mdia -> hdlr` (`<= 1024` boxes); if *only* `soun` track(s) exist and **zero** `vide` tracks exist, return `None` (it is an audio-only `.m4a`/`.mp4`, not a video); otherwise return `VideoFormat::Mp4`.
    - **EBML `DocType` Sniffing (`MKV` vs `WEBM`):**
      - Match `\x1A\x45\xDF\xA3`, parse bounded VINT header elements within `4 KiB` for `DocType` (`0x4282`): `"webm"` → `VideoFormat::Webm`; `"matroska"` → `VideoFormat::Mkv`.
    - **MPEG Transport Stream Multi-Packet Sync Sniffing (`TS` / `.mts` / `.m2ts`):**
      - **Never** match a single `0x47` (`'G'`) byte (which would misclassify plain text like `"Git..."` or `"GET /..."`!).
      - Scan within the first `4 KiB` for either `188`-byte stride (`sync at offset + k * 188`) or `192`-byte BDAV `.m2ts` stride (`sync at offset + 4 + k * 192`), requiring **at least 5 consecutive `0x47` sync packets** (or `>= 2` packets if total stream length is `< 5 * 188`, `>= 376` bytes, and an exact multiple of `188`/`192`) with `transport_error_indicator == 0` and legal `adaptation_field_control != 0b00`.
- [x] **Implement `< 3 ms` Zero-Frame-Decode Video Header Prober (`probe_video_header`):**
  - Define `VideoCodecId` (`H264`, `Hevc`, `Vp9`, `Vp8`, `Av1`, `Mjpeg`, `RawVideo`, `Gif`, `Other(String)`), `AudioCodecSummary` (`Aac`, `Opus`, `Mp3`, `Vorbis`, `Flac`, `Alac`, `Pcm`, `Adpcm`, `Other(String)`), and `VideoHeaderMetadata`:
    - `format: VideoFormat`, `width: Option<u32>`, `height: Option<u32>` (**canonical upright display dimensions** after applying `90°`/`270°` rotation swap!), `coded_width: Option<u32>`, `coded_height: Option<u32>`, `rotation_degrees: u16` (`0`, `90`, `180`, `270`), `duration_ms: Option<u64>`, `fps: Option<f64>`, `frame_count: Option<u64>`, `video_codec: Option<VideoCodecId>`, `audio_codec: Option<AudioCodecSummary>`, `has_video_track: bool`, `has_audio_track: bool`.
  - Implement bounded header parsers (`<= 512 KiB` head/tail reads, zero pixel decode):
    - **ISOBMFF (`MP4`, `MOV`, `3GP`, `.f4v`):** Parse `mvhd` duration, `trak` (`hdlr == vide` and `hdlr == soun`), `tkhd` 3×3 fixed-point matrix (`0°`/`90°`/`180°`/`270°` rotation) & track dimensions, `mdhd` timescale/duration, `stsd` sample entry FourCC (`avc1`/`avc3`, `hvc1`/`hev1`, `vp09`, `av01`, `jpeg`/`mp4v`; `mp4a`, `Opus`, `alac`, `sowt`/`twos`/`lpcm`, `.mp3`, `fLaC`), and `stts` total sample count → exact average `fps`.
    - **EBML (`MKV`, `WEBM`):** Bounded scan (following `SeekHead` if `Info`/`Tracks` appear after `Cluster`) extracting `TimestampScale` + `Duration`, video track `PixelWidth`/`PixelHeight`, `DefaultDuration` (`1e9 / ns` → `fps`), `CodecID` (`V_MPEG4/ISO/AVC`, `V_MPEGH/ISO/HEVC`, `V_VP9`, `V_VP8`, `V_AV1`, `V_MJPEG`; `A_OPUS`, `A_AAC`, `A_VORBIS`, `A_FLAC`, `A_MPEG/L3`, `A_PCM/*`), and setting `has_video_track = false` on audio-only `.mka`/`.webm` files.
    - **`AVI`:** Parse `avih` / `strh` (`vids` FourCC, `dwScale`/`dwRate` → `fps`, `dwLength` → `duration_ms`), `BITMAPINFOHEADER` (`biWidth`, `biHeight.unsigned_abs()`), and `auds` `WAVEFORMATEX` `wFormatTag`.
    - **`GIF`:** Read logical screen `(width, height)` and perform a fast bounded block-skip walk (skipping LZW sub-blocks by byte length without decompressing LZW!) to count `frame_count` and sum `GraphicControlExtension` frame delays into `duration_ms` and effective `fps`.
    - **`FLV`:** Inspect header flags, optional `onMetaData` AMF0 numbers (`width`, `height`, `duration`, `framerate`), first Video Tag (`CodecID` / Enhanced FourCC + `avcC` SPS dimensions if present), and first Audio Tag (`SoundFormat`), plus tail tag timestamp read for exact `duration_ms`.
    - **`TS`:** Bounded head+tail packet scan (`<= 256 KiB` each) reading `PAT` → `PMT` stream types (`0x1B` H.264, `0x24` HEVC, `0x0F`/`0x11` AAC, `0x03`/`0x04` MP3), first video PES SPS dimensions (for H.264), and `(last_pts - first_pts) / 90` for `duration_ms`.
- [x] **Define Video Options, Safety Limits, Error Variants & Registry Skeleton (`crates/toolkit-core/src/engines/video/mod.rs`):**
  - Extend `ToolkitError` (`crates/toolkit-core/src/error.rs`) with video variants: `UnsupportedVideoFormat`, `UnsupportedVideoConversion { source_format: VideoFormat, target_format: VideoFormat }`, `MissingVideoEngine { source_format: VideoFormat, target_format: VideoFormat }`, `CannotRegisterInputOnlyVideoWriter(VideoFormat)`, `MalformedVideo { format: VideoFormat, reason: String }`, `UnsupportedVideoCodec { format: VideoFormat, codec: String }`, `NoVideoTrack { format: VideoFormat }`, `VideoDimensionsTooLarge { width: u32, height: u32, max_dimension: u32, max_pixels: u64 }`, `VideoDurationTooLong { duration_secs: u64, max_duration_secs: u64 }`, `VideoOutputTooLarge { format: VideoFormat, max_bytes: u64 }`, `InvalidVideoTrimRange { start_ms: u64, end_ms: Option<u64> }`.
  - Define `VideoQualityPreset` (`Auto` default, `High`, `Balanced`, `Compact`), `VideoResolutionPreset` (`Original` default, `P1080`, `P720`, `P480`, `P360`), `VideoTrimRange` (`start_ms: Option<u64>`, `end_ms: Option<u64>`), `VideoConversionOptions` (`quality`, `resolution`, `fps: Option<u16>`, `mute_audio: bool` default `false`, `strip_metadata: bool` default `true`, `trim: Option<VideoTrimRange>`, `gif_loop: bool` default `true` — all with `#[serde(default)]` camelCase support), and `VideoSafetyLimits` (`desktop()`: max `4096 × 4096` / `8.9 MP`, `2h` duration, `600` max GIF frames / `960 px` max default GIF width; `mobile()`: max `2560 × 1440` / `3.7 MP`, `30m` duration, `300` max GIF frames / `640 px` max default GIF width).
  - Define `VideoMediaSource` (`Read + Seek + Send + Sync`), `DemuxedPacket`, `Yuv420Frame`, `RgbaFrame`, `VideoConversionContext<'a>`, pluggable `VideoDemuxer` / `VideoMuxer` / `VideoFrameDecoder` / `VideoFrameEncoder` / `DirectVideoEngine` traits (`MediaEngine` boundary), and `VideoConverterRegistry` rejecting `InputOnly` target registrations.

### Verification & Exit Criteria
- Unit tests in `crates/toolkit-core` verify:
  - All 9 `VideoFormat` definitions, `48` pairs in `VideoCapabilityMatrix`, exclusion of `Ts`/`Flv`/`ThreeGp` from outputs, and exclusion of identity pairs.
  - Extension-independent magic-byte sniffing across all 9 formats: misnamed containers detected by bytes, `"Git commit..."` / `"FLV notes..."` plain text rejected, `RIFF....WAVE` and `RIFF....WEBP` rejected as non-AVI, `HEIC`/`AVIF` and audio-only `M4A` / audio-only `isom` rejected as non-video, `3gp5` classified as `ThreeGp`, `qt  ` classified as `Mov`, and `188`-byte `.ts` + `192`-byte `.m2ts` detected accurately.
  - `probe_video_header` extracts accurate dimensions (including `90°` `tkhd` rotation swapping `1920×1080` → `1080×1920`), duration, FPS, and codec IDs across synthetic `MP4`, `MOV`, `MKV`, `WEBM`, `AVI`, `GIF`, `FLV`, and `TS` headers, and sets `has_video_track = false` on audio-only `WEBM`/`MKV`.
- `cargo test --workspace` (with `-j 2`) and `cargo clippy --workspace --all-targets` pass with zero warnings/errors.
- `cargo check --package toolkit-core --target aarch64-linux-android` and `cargo clippy --package toolkit-core --target aarch64-linux-android` pass with zero warnings/errors.
- Update Phase 1 status in `docs/VIDEO_IMPLEMENTATION_PLAN.md`, append notes to `docs/ARCHITECTURE.md` Section 7, output a ready-to-paste commit message, and end the session.

---

## Phase 2 — Modern Container Demuxers, Fast-Start/Indexed Muxers & Smart Lossless Remuxing (`MP4`, `MOV`, `3GP`, `MKV`, `WEBM`)

> **Session Prompt:** *"Read `AGENTS.md`, `docs/VISION.md`, `docs/ARCHITECTURE.md`, and `docs/VIDEO_IMPLEMENTATION_PLAN.md`, then implement Phase 2."*
>
> **Targeted Context Scope:** Read only `crates/toolkit-core/src/formats/video.rs`, `crates/toolkit-core/src/engines/video/mod.rs`, `crates/toolkit-core/src/io/mod.rs`, and `crates/toolkit-core/src/engines/audio/` (`aac_m4a.rs`, `opus.rs`, `dsp.rs` — only as needed to reuse audio mux/transcode helpers). Do **not** read `src-tauri/` or `src/`.

### Objective
Implement pure-Rust, $O(1)$-memory streaming demuxers and `TempJobDir`-staged muxers for ISOBMFF (**`MP4`**, **`MOV`**, **`3GP`**) and EBML (**`MKV`**, **`WEBM`**), H.264/HEVC NAL bitstream framing helpers (`avcC`/`hvcC` ↔ Annex-B), and the **Smart Lossless Stream-Copy Remuxer** (including hybrid video-stream-copy + audio-transcode when only the audio codec differs).

### Implementation Tasks
- [x] **Implement NAL Bitstream & Parameter-Set Helper (`crates/toolkit-core/src/engines/video/nal_bitstream.rs`):**
  - Convert H.264 `AVCDecoderConfigurationRecord` (`avcC`) and length-prefixed NALU samples (`nal_length_size` of `1`, `2`, or `4` bytes—never hardcoding `4`!) cleanly to and from Annex-B start-code (`0x00 00 00 01`) byte streams, extracting/injecting `SPS` (`NAL 7`) and `PPS` (`NAL 8`) on IDR keyframes (`NAL 5`).
  - Parse H.264 `SPS` Exp-Golomb fields (profile, level, coded `pic_width`/`pic_height` minus `frame_crop_*` offsets, and optional VUI `num_units_in_tick`/`time_scale`) and basic HEVC `hvcC` ↔ Annex-B (`VPS`/`SPS`/`PPS`) framing with strict bounds checks (zero `unwrap()`).
- [x] **Implement Streaming ISOBMFF Video Demuxer & Fast-Start Muxer (`crates/toolkit-core/src/engines/video/containers/isobmff.rs`):**
  - **Demuxer (`MP4`, `MOV`, `3GP`):**
    - Flatten sample tables (`stts`, signed & unsigned `ctts`, `stss`, `stsc`, `stsz`/`stz2`, `stco`/`co64`, and single-entry `elst` media-time offset) into a compact streaming cursor yielding interleaved `DemuxedPacket`s in monotonic decode/file-offset order without loading `mdat` into RAM (cap sample-count table allocations safely against corrupt billion-entry headers!).
    - Extract codec configuration payloads (`avcC`, `hvcC`, `vpcC`, `av1C`, `esds` `AudioSpecificConfig`, `dOps` normalized to little-endian `OpusHead` v1) and `tkhd` rotation (`0°`/`90°`/`180°`/`270°`).
    - Return `ToolkitError::NoVideoTrack` if no `vide` track exists, or `ToolkitError::UnsupportedVideoCodec` on unknown FourCCs (e.g., legacy `h263`, `drmi` encrypted FairPlay/CENC `encv`).
  - **Fast-Start Muxer (`MP4` major brand `isom`/`mp42` & `MOV` major brand `qt  `):**
    - Stream encoded video (`avc1`) and optional audio (`mp4a` AAC-LC, or `sowt` 16-bit PCM for `MOV`) access units directly to a `StagingFileGuard`-protected payload file in `TempJobDir` while recording compact `PacketIndexEntry` structs (`size: u32`, `pts_us: i64`, `dts_us: i64`, `is_keyframe: bool`, `track: TrackKind`).
    - Finalize output in fast-start order (`ftyp` → `moov` → `mdat`), building `stts`, `ctts` (only emitted when B-frame `pts != dts` offsets exist!), `stss`, `stsc`, `stsz`, and `stco` (automatically upgrading to 64-bit `co64` and 64-bit extended `mdat` size whenever file offsets exceed `u32::MAX`), then streaming the staged `mdat` payload in `64 KiB` cancel-checked chunks.
    - Enforce `strip_metadata: true` by omitting `udta`/`meta` GPS/device/timestamp atoms (`creation_time = 0`, `modification_time = 0`).
- [x] **Implement Streaming Matroska / WebM Demuxer & Indexed Muxer (`crates/toolkit-core/src/engines/video/containers/ebml.rs`):**
  - **Demuxer (`MKV`, `WEBM`):**
    - Stream `Segment` → `Info` / `Tracks` / `Cluster` elements sequentially via bounded VINT readers (following `SeekHead` if `Tracks` lies after `Cluster`), supporting `SimpleBlock` and `BlockGroup` (`Block`), signed `i16` cluster-relative timecodes scaled to microseconds via `TimestampScale`, and all 4 Matroska block lacing modes (no lacing, Xiph, fixed-size, and EBML differential lacing).
    - Check `ContentEncodings` / `ContentEncryption` and return a clear `MalformedVideo` / unsupported encrypted error rather than feeding encrypted bytes to decoders.
  - **Indexed Muxer (`MKV` `DocType = "matroska"` & `WEBM` `DocType = "webm"`):**
    - Stage `Cluster` payloads (starting a new `Cluster` on video keyframes or every `<= 5 seconds` so `i16` relative block timestamps never overflow `±32,767` ticks!) to `TempJobDir` while recording keyframe `CuePoint` offsets.
    - Write `EBMLHeader` → `Segment` → `SeekHead` → `Info` (`MuxingApp = "LocalConvert"` / omitted PII when `strip_metadata == true`) → `Tracks` (`V_MPEG4/ISO/AVC` with `avcC` `CodecPrivate` or `V_VP9`, plus optional `A_OPUS` with `OpusHead`/`CodecDelay`/`SeekPreRoll` or `A_AAC` with `AudioSpecificConfig`) → `64 KiB` cancel-checked `Cluster` stream → trailing `Cues` seek index so output `.mkv`/`.webm` files scrub instantaneously in VLC, mpv, browsers, and Windows Media Player.
- [x] **Implement Smart Zero-Loss Remux & Hybrid Audio-Transcode Engine (`crates/toolkit-core/src/engines/video/remux.rs`):**
  - Determine stream-copy eligibility: `quality == Auto`, `resolution == Original`, `fps == None`, `trim == None`, `rotation_degrees == 0` (or `MP4 ↔ MOV` preserving `tkhd`), and source video codec compatible with target container (`H.264` → `MP4`/`MOV`/`MKV`; `VP9`/`VP8` → `WEBM`/`MKV`).
  - When eligible:
    - Copy video packets with zero pixel re-encoding (converting Annex-B ↔ length-prefixed AVCC if needed and preserving keyframe flags + `PTS`/`DTS`).
    - For audio: omit audio if `options.mute_audio == true` or source is silent; stream-copy audio packets when compatible (`AAC` in `MP4`/`MOV`/`MKV`, `Opus`/`Vorbis` in `WEBM`/`MKV`); or **transcode only the audio track** via Iteration 3's streaming `AudioDspPipeline` + `rusty_aac` / `rusty-opus` (e.g., `MKV (H.264 + Opus) → MP4 (H.264 copied + AAC)` or `MP4 (VP9 + AAC) → WEBM (VP9 copied + Opus)`).

### Verification & Exit Criteria
- Integration test suite `crates/toolkit-core/tests/video_container_remux.rs` (using compact programmatic bitstream fixtures—zero binary blobs committed to git!) verifying:
  - `nal_bitstream` round-trips 2-byte and 4-byte `avcC` ↔ Annex-B frames and parses SPS dimensions accurately.
  - Lossless remux round-trips across `MP4 ↔ MKV`, `MP4 ↔ MOV`, `3GP → MP4`, and `WEBM ↔ MKV` preserve exact video packet payloads, timestamps, keyframe flags, and fast-start (`moov` before `mdat`) / `Cues` seek index structure.
  - Hybrid remux `MKV (H.264 + Opus) → MP4` copies `H.264` video packets untouched while transcoding `Opus` audio into valid `AAC-LC`, and `mute_audio: true` produces a clean video-only output.
  - `strip_metadata: true` strips container metadata/timestamps cleanly, and `CancellationToken` aborts mid-remux with zero leftover `TempJobDir` files.
- `cargo test --workspace` (`-j 2`), `cargo clippy --workspace --all-targets`, `cargo check --package toolkit-core --target aarch64-linux-android`, and `cargo clippy --package toolkit-core --target aarch64-linux-android` pass with zero warnings/errors.
- Update Phase 2 status in `docs/VIDEO_IMPLEMENTATION_PLAN.md`, append findings to `docs/ARCHITECTURE.md` Section 7, output a ready-to-paste commit message, and end the session.

---

## Phase 3 — Legacy & Broadcast Rescue Containers (`AVI` Two-Way + `TS` & `FLV` Rescue Demuxers)

> **Session Prompt:** *"Read `AGENTS.md`, `docs/VISION.md`, `docs/ARCHITECTURE.md`, and `docs/VIDEO_IMPLEMENTATION_PLAN.md`, then implement Phase 3."*
>
> **Targeted Context Scope:** Read only `crates/toolkit-core/src/formats/video.rs`, `crates/toolkit-core/src/engines/video/mod.rs`, `nal_bitstream.rs`, `remux.rs`, and `containers/isobmff.rs` (for trait interfaces). Do **not** read `src-tauri/` or `src/`.

### Objective
Complete all binary video container parsers and muxers in `crates/toolkit-core` by implementing the two-way **`AVI`** demuxer/muxer and the input-only **`TS`** (`.ts`/`.mts`/`.m2ts`) and **`FLV`** (`.flv`/`.f4v`) rescue demuxers, connecting `TS` and `FLV` (`H.264 + AAC`) immediately to Phase 2's lossless `MP4`/`MKV`/`MOV` remux fast path.

### Implementation Tasks
- [x] **Implement Two-Way `AVI` Streaming Demuxer & Muxer (`crates/toolkit-core/src/engines/video/containers/avi.rs`):**
  - **Demuxer:** Parse `RIFF....AVI ` `hdrl` (`avih`, per-stream `strl`/`strh`/`strf` `BITMAPINFOHEADER` and `WAVEFORMATEX`), stream interleaved `##dc`/`##db` video chunks and `##wb` audio chunks from `movi` (supporting OpenDML `AVIX` continuation RIFF chunks and `idx1`/`indx` keyframe flags, plus variable-bitrate MP3/AAC block framing and uncompressed `DIB` bottom-up/top-down RGB/BGR/YUY2 frames).
  - **Muxer:** Stream interleaved `00dc` video frames (`MJPG` primary FourCC for universal zero-codec-pack playback across Windows, macOS, Linux, and OpenCV) and optional `01wb` `16-bit Little-Endian PCM` audio chunks to a `StagingFileGuard`-protected temp file inside `TempJobDir`, enforce the 32-bit `< 4 GiB` RIFF boundary cleanly (`ToolkitError::VideoOutputTooLarge`), write `idx1` keyframe/chunk offsets, back-patch `RIFF`, `avih.dwTotalFrames`, `strh.dwLength`, and `movi` byte sizes, and omit `LIST/INFO` tags when `strip_metadata == true`.
- [x] **Implement Input-Only MPEG-TS / BDAV `.m2ts` Rescue Demuxer (`crates/toolkit-core/src/engines/video/containers/mpegts.rs`):**
  - Stream `188`-byte TS packets (and `192`-byte `.m2ts` packets by skipping the 4-byte `TP_extra_header`) with resync tolerance over minor transport dropouts.
  - Parse `PAT` (`PID 0x0000`) → first active program `PMT` (`table_id 0x02`) to discover primary video PID (`0x1B` `H.264`, `0x24` `HEVC`) and primary audio PID (`0x0F` ADTS `AAC`, `0x03`/`0x04` `MP3`; reporting readable `ToolkitError::UnsupportedVideoCodec` on legacy MPEG-2 `0x02`).
  - Reassemble bounded `PES` packets (`0x000001` start code, capped against malformed unbounded PES streams), decode 33-bit `90 kHz` `PTS`/`DTS` timestamps with wrap-around unwrapping (`2^33` ticks ≈ `26.5 hours`) normalized to zero-based `pts_us` / `dts_us`, split Annex-B access units (`AUD` / SPS+IDR detection) and ADTS AAC frames, and plug `H.264 + AAC` TS streams directly into `remux.rs` for instant `TS → MP4 / MKV / MOV` rescue!
- [x] **Implement Input-Only `FLV` / `.f4v` Rescue Demuxer (`crates/toolkit-core/src/engines/video/containers/flv.rs`):**
  - If the input is ISOBMFF-based `.f4v` (`ftyp` box), transparently delegate to `containers::isobmff`.
  - For classic/Enhanced `FLV\x01`: stream 11-byte tag headers sequentially (`TagType 18` script data skipped when `strip_metadata == true`):
    - **Video (`TagType 9`):** Support classic `CodecID == 7` (`AVC/H.264`: `AVCPacketType == 0` `avcC` sequence header, `1` NALU payload with 32-bit extended timestamp `DTS` and signed 24-bit `CompositionTime` ms offset `PTS = DTS + CTS`, `2` end-of-sequence) plus Enhanced-RTMP (`IsExHeader` bit `0x80`) FourCC packets (`hvc1`, `vp09`, `av01`). Reject legacy Sorenson `H.263` (`CodecID == 2`) / `VP6` (`CodecID == 4`) cleanly with `ToolkitError::UnsupportedVideoCodec`.
    - **Audio (`TagType 8`):** Support `SoundFormat == 10` (`AAC`: `AACPacketType == 0` `AudioSpecificConfig`, `1` raw AAC frame), `SoundFormat == 2` / `14` (`MP3`), and `SoundFormat == 0` / `3` (`Linear PCM`), plugging `H.264 + AAC` FLV streams straight into `remux.rs` for instant `FLV → MP4 / MKV / MOV` rescue!

### Verification & Exit Criteria
- Integration test suite `crates/toolkit-core/tests/video_legacy_containers.rs` verifying:
  - Programmatic `AVI` (`MJPG` + `PCM`), `TS` (`188`-byte & `192`-byte `.m2ts` carrying `H.264` Annex-B + ADTS `AAC`, including a 33-bit `90 kHz` PTS wrap-around test!), and `FLV` (`H.264` with non-zero signed B-frame `CTS` offset + `AAC`) container round-trips and demux accuracy.
  - Lossless fast-remux rescue paths `TS (H.264 + AAC) → MP4`, `TS → MKV`, `FLV (H.264 + AAC) → MP4`, and `FLV → MKV` produce valid playable containers with accurate timestamps and zero temp-file leaks.
  - Unsupported legacy codecs inside `TS` (MPEG-2 `0x02`) and `FLV` (Sorenson Spark `CodecID 2`) return clean `ToolkitError::UnsupportedVideoCodec` errors without panicking.
- `cargo test --workspace` (`-j 2`), `cargo clippy --workspace --all-targets`, `cargo check --package toolkit-core --target aarch64-linux-android`, and `cargo clippy --package toolkit-core --target aarch64-linux-android` pass with zero warnings/errors.
- Update Phase 3 status in `docs/VIDEO_IMPLEMENTATION_PLAN.md`, append findings to `docs/ARCHITECTURE.md` Section 7, output a ready-to-paste commit message, and end the session.

---

## Phase 4 — Bounded $O(1)$-Memory Video Frame Transform Pipeline & Core Transcoding Codecs (`H.264`, `MJPEG`, `HEVC` Rescue)

> **Session Prompt:** *"Read `AGENTS.md`, `docs/VISION.md`, `docs/ARCHITECTURE.md`, and `docs/VIDEO_IMPLEMENTATION_PLAN.md`, then implement Phase 4."*
>
> **Targeted Context Scope:** Read only `crates/toolkit-core/Cargo.toml`, `crates/toolkit-core/src/engines/video/` (`mod.rs`, `nal_bitstream.rs`, `remux.rs`, `containers/*`), `crates/toolkit-core/src/engines/image/isobmff_heifer.rs` (to see how `heifer` is configured), and `crates/toolkit-core/src/engines/audio/dsp.rs`. Do **not** read `src-tauri/` or `src/`.

### Objective
Build the constant-memory single-frame video processing pipeline (`YUV 4:2:0` ↔ `RGBA` conversion, `90°`/`180°`/`270°` rotation bake-in, aspect-ratio downscaling with even-dimension alignment, VFR→CFR timestamp pacing, and keyframe-pre-roll A/V synchronized trimming) and implement pure-Rust **`H.264`** (two-way), **`MJPEG`** (two-way), and **`HEVC / H.265`** (input rescue) video codecs coupled with synchronized streaming audio transcoding.

### Implementation Tasks
- [x] **Add & Audit Pure-Rust `H.264` & `HEVC` Codec Crates (`crates/toolkit-core/Cargo.toml`):**
  - Add `rusty_h264 = { version = "0.7", default-features = false, features = ["std", "asm"] }` (`BSD-2-Clause` — **critical:** keep `default-features = false` so `global-alloc` is NOT enabled!). *(Upgraded to `rusty_h264 = { version = "1.0", default-features = false, features = ["std", "asm"] }`, which removed `nasm`/`cc` assembly entirely in favor of pure-Rust portable SIMD.)*
  - For `HEVC / H.265` video frame rescue decoding (`hvc1`/`hev1`/`V_MPEGH/ISO/HEVC`), evaluate `rusty_h265` (`Apache-2.0`) or `heifer-hevc-dec` (already locked at `1.11.0`, `MIT OR Apache-2.0`) and pick the cleaner multi-frame P/B-slice video decoder with single-thread worker control. *(Selected already-locked `heifer-hevc-dec = "1.11"` with `heifer-hevc-enc = "1.11"` in `[dev-dependencies]`.)*
  - **Mandatory Immediate Check:** Run `cargo metadata` license verification (confirming zero `GPL`/`LGPL`/`AGPL` crates) and `cargo check --package toolkit-core --target aarch64-linux-android` before writing codec wrappers!
- [x] **Implement Bounded Frame Buffers, Color Conversion & Transform Pipeline (`frame.rs` & `transform.rs`):**
  - **Pre-Decode Safety Check:** Validate source `(width, height)` and `duration` against `VideoSafetyLimits` (`desktop()` vs `mobile()`) **before** allocating frame planes, returning `ToolkitError::VideoDimensionsTooLarge` or `VideoDurationTooLong`.
  - **Planar `Yuv420Frame` ↔ `RgbaFrame` Conversion:** Fast fixed-point BT.709 (for HD `>= 720p`) / BT.601 (for SD) conversion supporting arbitrary plane strides and 10-bit (`u16` → 8-bit `u8`) downshifting for HDR/10-bit HEVC phone clips.
  - **Canonical Rotation Normalization (`0°`, `90°`, `180°`, `270°`):** Rotate decoded `Yuv420Frame` / `RgbaFrame` planes into upright display orientation prior to scaling so vertical iPhone `.mov` / Android `.mp4` videos never come out sideways in `AVI`, `WEBM`, `MKV`, or `GIF`.
  - **Aspect-Ratio Downscaler & Even-Dimension Alignment:**
    - Resolve `VideoResolutionPreset` (`Original`, `P1080` `1920×1080`, `P720` `1280×720`, `P480` `854×480`, `P360` `640×360` — swapping the bounding box to portrait `1080×1920` / `720×1280` when upright `height > width` so vertical phone videos at `"720p"` scale to crisp `720×1280` instead of shrinking to `404×720`!), never enlarging smaller inputs (`do_not_upscale: true`).
    - When target codec uses `YUV 4:2:0` (`H.264`, `VP9`), align output `(width, height)` to even integers `>= 2` (`(dim + 1) & !1`, clamped to `max_dimension & !1`).
  - **Timestamp-Driven Frame Pacer & Sample-Accurate Trim Window (`[start_ms, end_ms)`):**
    - Validate `trim`: return `ToolkitError::InvalidVideoTrimRange` if `end_ms <= start_ms` or `start_ms` exceeds file duration.
    - Seek demuxer to the nearest keyframe at or before `start_ms`, decode reference frames silently up to `start_ms`, shift emitted frame timestamps by `-start_ms`, pace/decimate frames cleanly when `options.fps` is set (or target requires CFR like `AVI`), and stop decoding immediately once `pts_ms >= end_ms`!
- [x] **Implement `H.264`, `MJPEG`, and `HEVC` Video Codecs + Synchronized A/V Transcoder (`codecs/h264.rs`, `codecs/mjpeg.rs`, `codecs/hevc.rs`, `transcode.rs`):**
  - **`H.264` (`codecs/h264.rs`):**
    - Decode Baseline/Main/High (`CAVLC` & `CABAC`, B-frame PTS reorder buffer) via `rusty_h264`.
    - Encode `YUV 4:2:0` via `rusty_h264` (configured single-threaded per job so `JobScheduler` controls total CPU concurrency), mapping `VideoQualityPreset` cleanly (`High` → `QP 20`, `Auto`/`Balanced` → `QP 25`, `Compact` → `QP 31`, keyframe GOP interval every `2 seconds`) and emitting both `avcC` configuration + frame packets.
  - **`MJPEG` & Raw `DIB` (`codecs/mjpeg.rs`):**
    - Decode sequential JPEG frames via `image` (`zune-jpeg`) and raw `AVI` `DIB` (`RGB24`/`BGR24`/`BGRA32`/`YUY2`) frames.
    - Encode JPEG frames for `AVI` (`High` → quality `90`, `Auto`/`Balanced` → `80`, `Compact` → `65`).
  - **`HEVC / H.265` Rescue Decoder (`codecs/hevc.rs`):**
    - Decode 8-bit and 10-bit `hvc1`/`hev1`/Annex-B HEVC video streams into `Yuv420Frame` with cooperative `CancellationToken` checks every frame.
  - **Synchronized A/V Transcode Loop (`transcode.rs`):**
    - Transcode video packets frame-by-frame (reporting live progress `10%–92%` proportional to `processed_pts / target_duration`) while streaming audio packets through Iteration 3's `AudioDspPipeline` (with matching `AudioTrimRange` `[start_ms, end_ms)`) into `AAC-LC` (`MP4`/`MOV`/`MKV`), `Opus` (`MKV`/`WEBM`), or `16-bit PCM` (`AVI`), honoring `options.mute_audio` and `CancellationToken` on every packet!

### Verification & Exit Criteria
- Integration test suite `crates/toolkit-core/tests/video_h264_mjpeg_transcode.rs` verifying:
  - End-to-end transcoding across `MP4 ↔ AVI`, `MOV ↔ AVI`, `MKV ↔ AVI`, `TS → AVI`, `FLV → AVI`, and forced-compression `MP4 (High) → MP4/MKV (Compact)` (verifying `Compact` produces smaller video payload size than `High` and `720p`/`360p` downscaling produces exact even dimensions, including portrait `720×1280` on vertical inputs!).
  - Rotated `90°` `tkhd` `.mov` (`320×180` coded with `90°` matrix) transcodes into upright `180×320` `.mp4` and `.avi` with identity `0°` output matrix.
  - `HEVC` (`hvc1`) `.mov`/`.mp4` input rescues cleanly to playable `H.264` `.mp4` and `MJPEG` `.avi`.
  - Sample-accurate `trim` (`start_ms: 500, end_ms: 1500` on a `2500 ms` A/V clip) outputs `~1000 ms` of synchronized video and audio starting cleanly at `t = 0`.
- `cargo test --workspace` (`-j 2`), `cargo clippy --workspace --all-targets`, `cargo check --package toolkit-core --target aarch64-linux-android`, and `cargo clippy --package toolkit-core --target aarch64-linux-android` pass with zero warnings/errors.
- Update Phase 4 status in `docs/VIDEO_IMPLEMENTATION_PLAN.md`, append findings to `docs/ARCHITECTURE.md` Section 7, output a ready-to-paste commit message, and end the session.

---

## Phase 5 — Open Web Codecs (`VP9`, `VP8`, `AV1`) & Two-Way Animated `GIF` Engine (`Video ↔ GIF`) — Completing All 48 Pairs

> **Session Prompt:** *"Read `AGENTS.md`, `docs/VISION.md`, `docs/ARCHITECTURE.md`, and `docs/VIDEO_IMPLEMENTATION_PLAN.md`, then implement Phase 5."*
>
> **Targeted Context Scope:** Read only `crates/toolkit-core/Cargo.toml`, `crates/toolkit-core/src/formats/video.rs`, and `crates/toolkit-core/src/engines/video/` (`mod.rs`, `frame.rs`, `transform.rs`, `transcode.rs`, `containers/ebml.rs`). Do **not** read `src-tauri/` or `src/`.

### Objective
Add pure-Rust **`VP9`** (two-way decode + encode for `WEBM` and `MKV`), **`VP8`** (decode), and **`AV1`** (decode), plus the full two-way animated **`GIF`** engine (`Video → GIF` adaptive palette/dithered exporter and `GIF → Video` disposal-aware canvas compositor), completing all **9 formats and 48 conversion pairs** in `VideoConverterRegistry::with_builtin_engines()`.

### Implementation Tasks
- [x] **Add & Audit Pure-Rust Open Web Codec Crates (`crates/toolkit-core/Cargo.toml`):**
  - Add `rusty_vp9 = "0.4"` (`Apache-2.0`, zero dependencies, zero build scripts) for `VP9` decoding and encoding.
  - Add `vp8-decoder` (`(MIT OR Apache-2.0) AND BSD-3-Clause`, zero dependencies) or `oxideav-vp8` (`MIT`) for `VP8` decoding. *(Selected `vp8-decoder = "0.1"` (`0.1.3`) for decoding and `oxideav-vp8 = { version = "0.2", default-features = false }` (`0.2.13`) in `[dev-dependencies]` for test fixtures.)*
  - Add `rusty_av1d` (`BSD-2-Clause`) or use locked `heifer-av1-dec` (`MIT OR Apache-2.0`) for `AV1` OBU video stream decoding (**never** `AGPL-3.0` `rav1d-safe`!). *(Selected already-locked `heifer-av1-dec = "1.10"` (`1.10.0`) with `rav1e = { version = "0.8", default-features = false }` (`0.8.1`) in `[dev-dependencies]` for test fixtures.)*
  - Reuse already-locked `gif = "0.14"` and `color_quant = "1.1"` (`MIT` / `Apache-2.0`) for two-way animated `GIF`.
  - **Mandatory Immediate Check:** Verify `cargo metadata` permissive licenses and `cargo check --package toolkit-core --target aarch64-linux-android` before proceeding.
- [x] **Implement `VP9`, `VP8`, and `AV1` Codec Wrappers (`codecs/vp9.rs`, `codecs/vp8.rs`, `codecs/av1.rs`):**
  - **`VP9` (`codecs/vp9.rs`):** Decode Profile 0–3 (`8/10/12-bit`, including WebM/MKV invisible alt-ref superframes!) into `Yuv420Frame`; encode `YUV 4:2:0` `VP9` frames for `WEBM` (and optional `MKV`) mapping `VideoQualityPreset` (`High`, `Balanced`/`Auto`, `Compact`) with balanced single-thread speed preset and `2-second` keyframe interval, coupled with `48 kHz` `Opus` audio (`rusty-opus` + `rubato`).
  - **`VP8` (`codecs/vp8.rs`):** Decode RFC 6386 `V_VP8` keyframes and interframes from legacy `.webm`, `.mkv`, and `.avi` files into `Yuv420Frame`.
  - **`AV1` (`codecs/av1.rs`):** Decode `av01` (`MP4`/`MOV`/`FLV`) and `V_AV1` (`WEBM`/`MKV`) OBU temporal units into `Yuv420Frame` with single-thread worker bounds and frame-level `CancellationToken` checks.
- [x] **Implement Two-Way Animated `GIF` Video Engine (`crates/toolkit-core/src/engines/video/gif_video.rs`):**
  - **`* → GIF` (`Video → Animated GIF`):**
    - Default target frame rate to `15 fps` when `options.fps` is `None` (honoring explicit user `10`/`15`/`20`/`24`/`30` fps when set), and cap default `Original` width to `VideoSafetyLimits::max_gif_dimension` (or explicit `VideoResolutionPreset` if chosen), enforcing `max_gif_frames` cleanly so accidental multi-hour video-to-GIF submissions return an actionable limit error instead of multi-gigabyte RAM/disk bloat.
    - Quantize each `RgbaFrame` via `color_quant::NeuQuant` (tuned sampling factor: higher precision on `High`, faster on `Compact`) with serpentine Floyd-Steinberg / ordered error-diffusion dithering to eliminate gradient banding.
    - Compute inter-frame changed pixel bounding-box crops (emitting only the dirty sub-rectangle with transparent unchanged pixels when smaller!) to cut output `.gif` file size dramatically on screen recordings and UI demos!
    - Accumulate frame durations with a Bresenham centisecond (`10 ms`) remainder accumulator so `15 fps` (`66.67 ms`) alternates `6 cs` and `7 cs` delays with **zero cumulative time drift**, and configure `gif::Repeat::Infinite` when `options.gif_loop == true`.
  - **`GIF → *` (`Animated GIF → MP4 / WEBM / MKV / MOV / AVI`):**
    - Stream frames through `gif::DecodeOptions` maintaining a single RGBA canvas buffer applying `DisposalMethod` (`Any`/`Keep`, `Background` clear, `Previous` snapshot restore) accurately per frame.
    - Convert centisecond frame delays to microsecond `pts_us` timestamps (treating `0` or `1 cs` delays as the standard `100 ms` / `10 fps` browser convention so zero-delay GIFs play at natural speed!), composite any remaining canvas transparency onto clean solid dark/white matte, align `(width, height)` to even integers `>= 2` for `YUV 4:2:0`, and encode into silent `MP4`, `WEBM`, `MKV`, `MOV`, or `AVI`.
- [x] **Wire All 9 Formats (`48` Conversion Pairs) into `VideoConverterRegistry::with_builtin_engines()`.**

### Verification & Exit Criteria
- Integration test suite `crates/toolkit-core/tests/video_webm_gif_conversions.rs` verifying:
  - `MP4 (H.264 + AAC) ↔ WEBM (VP9 + Opus)` and `MKV ↔ WEBM` full transcode round-trips decode cleanly with valid video frames and non-silent Opus/AAC audio.
  - `WEBM (VP8)` and `MP4/WEBM (AV1)` rescue inputs decode and convert cleanly into `MP4 (H.264)` and `GIF`.
  - `MP4 → GIF` and `WEBM → GIF` produce valid multi-frame `GIF89a` animations with accurate total duration (`±50 ms`), infinite loop extension (`NETSCAPE2.0` when `gif_loop: true`), and cooperative mid-job cancellation.
  - Multi-frame animated `GIF` (testing `DisposalMethod::Background` and `DisposalMethod::Keep` with odd `101 × 77` dimensions!) converts cleanly to even-dimension `102 × 78` silent `MP4`, `WEBM`, `MKV`, `MOV`, and `AVI`.
  - **Registry Completeness Assertion:** `registry.can_convert(pair.source_format, pair.target_format)` is `true` for all **48 of 48** pairs in `VideoCapabilityMatrix::default()`.
- Automated `cargo metadata` license check confirming zero `GPL`/`LGPL`/`AGPL` crates in the workspace.
- `cargo test --workspace` (`-j 2`), `cargo clippy --workspace --all-targets`, `cargo check --package toolkit-core --target aarch64-linux-android`, and `cargo clippy --package toolkit-core --target aarch64-linux-android` pass with zero warnings/errors.
- Update Phase 5 status in `docs/VIDEO_IMPLEMENTATION_PLAN.md`, append findings to `docs/ARCHITECTURE.md` Section 7, output a ready-to-paste commit message, and end the session.

---

## Phase 6 — Unified 4-Domain `JobScheduler` (`Documents` + `Images` + `Audio` + `Video`) & Zero-Byte Video Tauri IPC

> **Session Prompt:** *"Read `AGENTS.md`, `docs/VISION.md`, `docs/ARCHITECTURE.md`, and `docs/VIDEO_IMPLEMENTATION_PLAN.md`, then implement Phase 6."*
>
> **Targeted Context Scope:** Read only `crates/toolkit-core/src/io/mod.rs`, `crates/toolkit-core/src/jobs/mod.rs`, `crates/toolkit-core/src/formats/video.rs`, `crates/toolkit-core/src/engines/video/mod.rs`, `crates/toolkit-core/tests/job_scheduler.rs`, and `src-tauri/src/lib.rs`. Do **not** read `src/` or internal document/image/audio codec implementations.

### Objective
Connect `VideoConverterRegistry` (all `9` formats, `48` pairs) to `toolkit-core::jobs::JobScheduler` with bounded video concurrency throttling and expose Zero-Byte Tauri v2 video IPC commands in `src-tauri`, sharing one worker pool, one `TempJobDir` staging lifecycle, and one `reserved_outputs` collision table across `Documents`, `Images`, `Audio`, and `Video` without altering any existing IPC contracts.

### Implementation Tasks
- [x] **Extend `InputSource` & `PlatformResourceProfile` (`crates/toolkit-core/src/io/mod.rs` & `jobs/mod.rs`):**
  - Add `InputSource::open_video_source(&self) -> ToolkitResult<Box<dyn VideoMediaSource>>` in `io/mod.rs` (preserving `open_seekable` and `open_audio_source` unchanged).
  - Extend `PlatformResourceProfile` with `#[serde(default)] video_safety_limits: VideoSafetyLimits` and `max_concurrent_video_jobs: usize`:
    - **Desktop:** `max_concurrent_video_jobs = (logical_cpus / 2).clamp(1, 4)` (preventing 16 simultaneous software video encoders from thrashing RAM/cache while allowing remaining workers to drain Document/Image/Audio jobs!).
    - **Mobile (`android`/`ios`):** `max_concurrent_video_jobs = 1` (protecting against Android LMKD termination).
    - Keep `PlatformResourceProfile::custom(max_concurrent_jobs, io_buffer_bytes)` 100% backward-compatible (defaulting `max_concurrent_video_jobs` to `max_concurrent_jobs.clamp(1, 4)` on desktop / `1` on mobile, plus builder setters `with_video_safety_limits` and `with_max_concurrent_video_jobs`).
- [x] **Extend `toolkit-core::jobs` for 4-Domain Unified Scheduling (`crates/toolkit-core/src/jobs/mod.rs`):**
  - Add `VideoFileInspection` (`#[serde(rename_all = "camelCase")]`: `path`, `name`, `parent_dir`, `size_bytes`, `detected_format: Option<VideoFormat>`, `source_role: Option<FormatRole>`, `default_target: Option<VideoFormat>`, `width: Option<u32>`, `height: Option<u32>`, `duration_ms: Option<u64>`, `fps: Option<f64>`, `frame_count: Option<u64>`, `video_codec: Option<String>`, `audio_codec: Option<String>`, `has_audio_track: bool`, `supported: bool`, `is_directory: bool`, `error: Option<String>`) and `inspect_local_video_path` / `inspect_local_video_paths`:
    - Single `File::open` running `detect_video_format` + `probe_video_header` (`< 3 ms`, zero frame decode).
    - If a dropped container (`.m4a`, audio-only `.mp4`, `.mka`, audio-only `.webm`) has `has_video_track == false`, return `supported: false` with actionable `error: Some("This media file contains no video track. Use the Audio tab to convert it.")` right at inspection time!
  - Add `VideoJobRequest` (`job_id`, `input: InputSource`, `source_format: Option<VideoFormat>`, `target_format: VideoFormat`, `output_dir: Option<PathBuf>`, `options: VideoConversionOptions`).
  - Extend `JobErrorCode` with 6 snake_case video variants (`no_video_track`, `malformed_video`, `unsupported_video_codec`, `video_dimensions_too_large`, `video_duration_too_long`, `video_output_too_large`, plus mapping `InvalidVideoTrimRange` to `invalid_options` or `invalid_video_trim_range`) and update `classify_error` with concise, user-friendly messages.
  - Upgrade `JobScheduler` to dispatch `QueuedPayload::Document | Image | Audio | Video`:
    - Keep `new()`, `with_staging_root()`, `with_registries(...)`, and `with_all_registries(...)` backward-compatible (defaulting `VideoConverterRegistry::with_builtin_engines()`), and add `with_four_registries(...)` (or `with_domain_registries(...)`) + `submit_video_batch(...)`.
    - In the worker dequeue loop, track `active_video_jobs`: when `active_video_jobs >= profile.max_concurrent_video_jobs()`, skip queued `Video` entries in favor of runnable `Document`/`Image`/`Audio` entries (waiting on `Condvar` only if no non-video entries are queued), ensuring zero starvation and zero deadlocks!
    - Flush and drop `BufWriter<File>` on the staged output before calling `commit_output_atomically` (preventing Windows file-handle lock errors).
- [x] **Expose Zero-Byte Video Tauri v2 Commands (`src-tauri/src/lib.rs`):**
  - Keep all 13 existing Document, Image, and Audio Tauri commands 100% intact with identical JSON schemas.
  - Wire `VideoConverterRegistry::with_builtin_engines()` into `AppState`'s `JobScheduler` in `.setup(...)` with zero startup I/O overhead.
  - Register new commands in `tauri::generate_handler![...]`:
    - `get_video_conversion_matrix() -> VideoCapabilityMatrix`
    - `inspect_video_files(paths: Vec<String>) -> Result<Vec<VideoFileInspection>, String>` (on `tauri::async_runtime::spawn_blocking`)
    - `start_video_batch_conversion(state: State<'_, AppState>, requests: Vec<VideoBatchConversionRequest>, on_progress: Channel<JobProgressEvent>) -> Result<Vec<String>, String>`

### Verification & Exit Criteria
- Integration tests in `crates/toolkit-core/tests/job_scheduler.rs` verifying:
  - Concurrent 4-domain (`Document` + `Image` + `Audio` + `Video`) batch submissions share the worker pool cleanly, honor `max_concurrent_video_jobs` while non-video jobs still execute on remaining workers, disambiguate colliding output filenames (`demo.mkv` + `demo.mov` → `demo.mp4` and `demo (1).mp4`, and `clip.mp4 → clip.gif` vs `clip.png → clip.gif` across Video and Image tabs!), purge `TempJobDir` on completion/error/cancellation, and never mutate original files.
  - `cancel_jobs(&video_job_ids)` cancels queued/running video jobs while concurrent Document, Image, and Audio jobs complete uninterrupted.
  - `inspect_local_video_path` populates `width`, `height`, `duration_ms`, `fps`, `video_codec`, and `has_audio_track`, and rejects audio-only `.m4a` / audio-only `.webm` files with `supported: false` and an actionable message.
- Unit tests in `src-tauri/src/lib.rs` verifying camelCase serde JSON schemas for `get_video_conversion_matrix` (`9` formats, `48` pairs), `VideoFileInspection`, `VideoBatchConversionRequest` (full, partial, and minimal defaults), and video `JobErrorCode` variants.
- `cargo test --workspace` (`-j 2`), `cargo clippy --workspace --all-targets`, `cargo check --package toolkit-core --target aarch64-linux-android`, and `cargo clippy --package toolkit-core --target aarch64-linux-android` pass with zero warnings/errors.
- Update Phase 6 status in `docs/VIDEO_IMPLEMENTATION_PLAN.md`, append findings to `docs/ARCHITECTURE.md` Section 7, output a ready-to-paste commit message, and end the session.

---

## Phase 7 — Sidebar Activation, 4-Tab Queue Isolation & Video Converter Workspace UI

> **Session Prompt:** *"Read `AGENTS.md`, `docs/VISION.md`, `docs/ARCHITECTURE.md`, and `docs/VIDEO_IMPLEMENTATION_PLAN.md`, then implement Phase 7."*
>
> **Targeted Context Scope:** Read only `src/App.tsx`, `src/components/layout/AppSidebar.tsx`, `src/lib/platform/bridge.ts`, `src/lib/types/conversion.ts`, `src/lib/types/audio.ts`, `src/features/audio/` (`AudioPage.tsx`, `AudioConversionWorkspace.tsx`, `AudioOptionsPanel.tsx`, `AudioQueueFileRow.tsx`, `AudioFormatCatalog.tsx`, `use-audio-queue.ts`), and `src-tauri/src/lib.rs` (lines defining `VideoBatchConversionRequest` and serde tests). Do **not** read Rust engine internals or modify `Cargo.toml`/`package.json`.

### Objective
Activate the **`Video`** navigation tab in the React frontend (completing all 4 sidebar converter categories), preserve mounted 4-tab queue isolation and active-tab drag-and-drop routing across `Documents`, `Images`, `Audio`, and `Video`, and build the responsive, touch- and keyboard-accessible **Video Converter** workspace (`src/features/video/`) without modifying Rust crates or adding npm dependencies.

### Implementation Tasks
- [x] **TypeScript Types, Formatting Helpers, IPC Client & `PlatformBridge` Extension (`src/lib/`):**
  - Extend `JobErrorCode` in `src/lib/types/conversion.ts` with the new video error codes (`no_video_track`, `malformed_video`, `unsupported_video_codec`, `video_dimensions_too_large`, `video_duration_too_long`, `video_output_too_large`, `invalid_video_trim_range`).
  - Create `src/lib/types/video.ts` defining `VideoFormat` (`"mp4" | "mkv" | "webm" | "mov" | "avi" | "gif" | "ts" | "flv" | "3gp"`), `VideoFormatInfo`, `VideoConversionPair`, `VideoCapabilityMatrix`, `VideoQualityPreset` (`"auto" | "high" | "balanced" | "compact"`), `VideoResolutionPreset` (`"original" | "p1080" | "p720" | "p480" | "p360"`), `VideoTrimRange`, `VideoConversionOptions`, `VideoFileInspection`, and `VideoBatchConversionRequest` (strict TypeScript, zero `any`).
  - Create `src/lib/formats/video-helpers.ts` providing format lookup helpers, `parseTimestampToMs(input)` / `formatVideoDuration(durationMs)` (parsing `SS`, `MM:SS`, `HH:MM:SS`, and fractional `MM:SS.s` cleanly with validation), `formatVideoFps(fps)` (`30 fps`, `23.98 fps`, `60 fps`), and concise row metadata summary (`1920×1080 · 01:24 · 30 fps · H.264 · 24.6 MB`, gracefully handling animated GIF frame counts and silent clips).
  - Add `src/lib/ipc/video-capabilities.ts` (`loadVideoConversionMatrix` calling `get_video_conversion_matrix` in Tauri, with an accurate 9-format / 48-pair preview fallback matrix gated strictly behind `!isTauri()`) and `src/lib/ipc/video-conversion.ts` (`inspectVideoFiles`, `startVideoBatchConversion`).
  - Extend `src/lib/platform/bridge.ts` (`PlatformBridge`) with `PickedVideoDescriptor`, `VideoFileDropEvent`, `pickVideoFiles(allowedExtensions)`, and `subscribeVideoFileDrop(handler)` calling `inspectVideoFiles` natively and sharing the existing browser input/drop helpers—keeping all `@tauri-apps/*` imports strictly inside `bridge.ts` and `src/lib/ipc/*`.
- [x] **4-Tab Sidebar Activation & Mounted Queue Isolation (`src/components/layout/AppSidebar.tsx`, `src/App.tsx`):**
  - Set `{ id: "video", label: "Video", icon: Video, available: true }` in `AppSidebar.tsx` (all 4 categories `Documents`, `Images`, `Audio`, and `Video` are now active!).
  - Mount `<VideoPage isActive={activeCategory === "video"} />` alongside `<DocumentsPage />`, `<ImagesPage />`, and `<AudioPage />` inside `src/App.tsx` (using `hidden`, `aria-hidden`, and `className="hidden"` when inactive) so switching across all 4 tabs mid-conversion preserves queued rows and active IPC channels without unmounting.
- [x] **Build the Video Converter Feature Module (`src/features/video/`):**
  - `use-video-queue.ts`: Manages queued video items (checking `file.supported === false` first so audio-only `.m4a`/`.webm` rejections surface actionable alerts immediately!), shared batch `VideoBatchOptionsState` (`quality: "auto"`, `resolution: "original"`, `fps: "original"`, `trimStartInput: ""`, `trimEndInput: ""`, `muteAudio: false`, `gifLoop: true`, `stripMetadata: true`), `"Set all to"` bulk target selector, trim validation before submission, active `jobId` tracking to ignore stale progress events after cancel/retry, and scoped `cancelJobs(ownActiveIds)` on `cancelAll`, `clearQueue`, and unmount.
  - `VideoOptionsPanel.tsx`: Clean, restrained collapsible inline settings bar (`border-b bg-muted/15`, adhering strictly to `AGENTS.md` UI guidelines—no nested rounded containers, no decorative gradients, `min-h-11` mobile touch targets, `aria-expanded` summary header such as `Smart remux · Original size · Strip tags`):
    - **Quality / Mode** `Select` (`Smart · Auto Remux`, `High Quality`, `Balanced`, `Compact · Smaller File`).
    - **Resolution** `Select` (`Original size`, `1080p · Full HD`, `720p · HD`, `480p · SD`, `360p · Compact`).
    - **Frame rate** `Select` (`Original` — showing `Auto (15 fps for GIF)` hint when `GIF` is targeted, `60 fps`, `30 fps`, `24 fps`, `15 fps`, `10 fps`).
    - **Trim clip** (`Start` and `End` compact monospace inputs with placeholder `00:00` / `End`, clear button when populated, and accessible inline validation message if `End <= Start` or format is invalid).
    - **Audio & Privacy toggles:** `Remove audio` switch (disabled/auto-noted when *only* `GIF` targets are queued), conditional `Loop GIF` switch (rendered when `hasGifTarget` is `true`, active by default), and `Strip metadata & GPS` switch (**active by default**).
  - `VideoQueueFileRow.tsx`: Displays filename, source format badge (`Two-Way` solid vs `TS Rescue` / `FLV Rescue` / `3GP Rescue` dashed), **`1920×1080 · 01:24 · 30 fps · H.264 · 24.6 MB`** metadata summary, `"Convert to"` `Select<VideoFormat>`, progress bar + live stage text, inline `role="alert"` errors, and `Cancel` / `Show in Folder` / `Remove` actions.
  - `VideoConversionWorkspace.tsx` (gating `subscribeVideoFileDrop` strictly on `isActive`), `VideoFormatCatalog.tsx` (`9 listed` tap-to-inspect badges + 5 `Common Conversion Types`), and `VideoPage.tsx` (`Video Converter` heading + `"Convert, compress, trim, or export videos to GIF locally on your device."` subtitle).

### Verification & Exit Criteria
- `npm run typecheck` (`tsc --noEmit`) and `npm run build` succeed with zero errors and zero `any` types.
- `cargo test --workspace` (`-j 2`) and `cargo check --package toolkit-core --target aarch64-linux-android` remain green.
- Visual & interaction verification (desktop `1280×800`, narrow desktop `1024×768` with `224px` sidebar, and mobile `360×780`):
  - All 4 sidebar tabs (`Documents`, `Images`, `Audio`, `Video`) and the mobile `< 768px` `Sheet` drawer switch smoothly with `>= 44px` (`min-h-11`) touch targets, zero horizontal overflow, and zero console errors.
  - Switching across all 4 tabs preserves independent queues; drag-and-drop only enqueues files into the currently visible tab; `Cancel all` in `Video` never cancels `Documents`, `Images`, or `Audio`.
  - `VideoFormatCatalog` displays all 9 formats (`6` solid two-way, `3` dashed `Rescue` input-only) and 5 common conversion pairs; `"Convert to"` dropdowns never show `TS`, `FLV`, `3GP`, or identity `X → X`.
- Update Phase 7 status in `docs/VIDEO_IMPLEMENTATION_PLAN.md`, append findings to `docs/ARCHITECTURE.md` Section 7, output a ready-to-paste commit message, and end the session.

---

## Phase 8 — End-to-End Stress Hardening, Panic Audit, `README.md` Update & `v0.4.0` Production Windows Build

> **Session Prompt:** *"Read `AGENTS.md`, `docs/VISION.md`, `docs/ARCHITECTURE.md`, and `docs/VIDEO_IMPLEMENTATION_PLAN.md`, then implement Phase 8."*
>
> **Targeted Context Scope:** Read `crates/toolkit-core/src/formats/video.rs`, all files under `crates/toolkit-core/src/engines/video/` (specifically auditing error/bounds handling), `Cargo.toml`, `package.json`, `src-tauri/tauri.conf.json`, `crates/toolkit-core/Cargo.toml`, `src-tauri/Cargo.toml`, `.github/workflows/ci.yml`, and `README.md`.

### Objective
Audit every video sniffing, demuxing, muxing, frame-transform, codec, and GIF module for panics and integer/timestamp overflows, add the end-to-end video stress & fuzz hardening test suite, bump the workspace version to **`v0.4.0`**, update `README.md` and bundle metadata for Document + Image + Audio + Video conversion, verify all CI `pr-guardrails`, and build the production fat-LTO Windows `.exe` and NSIS installer with `SHA256SUMS.txt`.

### Implementation Tasks
- [x] **Panic & Arithmetic Overflow Audit (`formats/video.rs` & `engines/video/**`):**
  - Audit every file in `crates/toolkit-core/src/formats/video.rs` and `crates/toolkit-core/src/engines/video/` to confirm **zero** non-test `unwrap()`, `expect()`, `panic!()`, `unreachable!()`, `todo!()`, `unimplemented!()`, `assert!()`, or unchecked slice indexing / unchecked timestamp arithmetic (`pts`/`dts`/box-size additions) on untrusted input bytes.
- [x] **End-to-End Stress & Fuzz Hardening Suite (`crates/toolkit-core/tests/video_stress_hardening.rs`):**
  - **Misnamed real-world files:** `.webm` bytes saved as `clip.mp4`, `.ts` segment saved as `stream.mp4`, `.flv` recording saved as `archive.mkv`, `.3gp` saved as `phone.mp4`, animated `.gif` saved as `meme.mp4`, plain text starting with `"Git..."` (`0x47`) saved as `fake.ts` (cleanly rejected), and audio-only `.m4a` saved as `podcast.mp4` (cleanly rejected with `NoVideoTrack`).
  - **Geometry, rotation & odd-dimension stress:** Vertical `90°` and `270°` `tkhd` `.mov` → upright `.webm` / `.gif` / `.avi`; odd-dimension `133 × 99` animated `.gif` → `134 × 100` `MP4` and `WEBM` without chroma panic; silent video transcoding (`has_audio_track == false`) and `mute_audio: true` stripping audio cleanly across all 5 video containers.
  - **Parallel cross-tab output collision & input preservation:** Simultaneous `demo.mkv → MP4` + `demo.mov → MP4` + pre-existing sentinel `demo.mp4` in the same folder produce `demo (1).mp4` and `demo (2).mp4` without touching `demo.mp4` or source files, plus concurrent `Video` (`clip.mp4 → GIF`) + `Image` (`clip.png → GIF`) jobs disambiguating `clip.gif` and `clip (1).gif` cleanly with zero leftover `.localconvert-*.tmp` or staging directories.
  - **Live `JobScheduler` mid-flight cancellation & video concurrency cap:** Submit multiple multi-second `MP4 → WEBM`, `MOV → GIF`, and `AVI → MP4` transcode jobs alongside lightweight `TXT → MD` document jobs, confirming `max_concurrent_video_jobs` bounds active video encoders while document jobs still finish promptly and `cancel_jobs` aborts mid-transcode and purges `TempJobDir` immediately.
  - **Truncated & corrupted byte resilience:** Feed `0`-byte, `4`-byte, half-header, oversized-atom/sample-count, and bit-flipped payloads across all 9 video formats (`MP4`, `MKV`, `WEBM`, `MOV`, `AVI`, `GIF`, `TS`, `FLV`, `3GP`), asserting clean `MalformedVideo` / `NoVideoTrack` / `UnsupportedVideoFormat` errors with zero panics and bounded RAM.
- [x] **Bump Workspace Version & Metadata to `0.4.0`:**
  - Update version from `0.3.0` to `0.4.0` in root `Cargo.toml`, `package.json`, and `src-tauri/tauri.conf.json` (syncing `Cargo.lock` via `cargo check`).
  - Update package/bundle descriptions in `crates/toolkit-core/Cargo.toml`, `src-tauri/Cargo.toml`, and `src-tauri/tauri.conf.json` (`shortDescription` and `longDescription`) to cover **Document, Image, Audio, and Video** conversion.
- [x] **Update Public `README.md` & Run All CI Guardrail Checks:**
  - Update `README.md` for LocalConvert `v0.4.0` (**100% offline, native local document, image, audio, and video converter**):
    - Update release installer filename references to `LocalConvert_0.4.0_x64-setup.exe`.
    - Add a **Supported Video Formats (v0.4 — 9 Formats, 48 Conversion Pairs)** section documenting the 6 Core Two-Way formats (`MP4`, `MKV`, `WEBM`, `MOV`, `AVI`, `GIF`), the 3 Input-Only Rescue formats (`TS`, `FLV`, `3GP`), smart zero-loss stream copy vs pure-Rust transcoding, and built-in offline options (quality/compression presets, `1080p`/`720p`/`480p`/`360p` downscaling, frame-rate capping, sample-accurate clip trimming, audio muting, animated GIF export, automatic mobile rotation normalization, and default metadata/GPS stripping).
    - Update the `Roadmap` footer note to reflect that Document, Image, Audio, and Video converters are all shipped in `v0.4`.
  - Execute the exact guardrail validations from `.github/workflows/ci.yml` (`pr-guardrails`: version sync across `Cargo.toml`/`package.json`/`tauri.conf.json`, offline CSP/capabilities intact, permissive licenses across all `cargo metadata` packages, and zero `tauri`/`winapi`/`windows-sys` in `cargo tree -p toolkit-core --target aarch64-linux-android`).
- [x] **Production Windows Release Build & Checksums *(Hold Git Commit/Tag/Push for User Approval)*:**
  - Run `npm run tauri build` to compile the fat-LTO standalone `target/release/localconvert.exe` and NSIS `LocalConvert_0.4.0_x64-setup.exe` (note: if running inside an offline sandbox where `tauri-bundler` hits DNS `os error 11001` checking cached NSIS, run `npx tauri bundle --bundles nsis` outside the sandbox after compiling `localconvert.exe` inside the sandbox).
  - Generate `SHA256SUMS.txt` for `LocalConvert_0.4.0_x64-setup.exe` and `localconvert.exe` and record exact byte sizes, size deltas vs `v0.3.0`, and SHA-256 digests in `docs/ARCHITECTURE.md` (Section 7 — Living Agent Log).
  - **Git Safety (`AGENTS.md`):** Do **not** commit, tag `v0.4.0`, push, or run `gh release create` unless explicitly requested by the user.

### Verification & Exit Criteria
- `npm run typecheck` and `npm run build` succeed with zero warnings/errors.
- `cargo test --workspace` (`-j 2`) and `cargo clippy --workspace --all-targets` pass 100% of Document, Image, Audio, and Video tests with zero warnings.
- `cargo check --package toolkit-core --target aarch64-linux-android` and `cargo clippy --package toolkit-core --target aarch64-linux-android` pass with zero warnings/errors.
- All `.github/workflows/ci.yml` `pr-guardrails` checks (version sync `0.4.0`, offline CSP/capabilities, permissive licenses, and `toolkit-core` purity) pass.
- Production `localconvert.exe` and `LocalConvert_0.4.0_x64-setup.exe` build cleanly with `SHA256SUMS.txt` generated.
- All 8 phases in `docs/VIDEO_IMPLEMENTATION_PLAN.md` are marked `[x] Completed`, and final binary sizing / packaging notes are recorded in `docs/ARCHITECTURE.md`.
