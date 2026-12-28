# Iteration 3 Implementation Plan — LocalConvert v0.3 (Audio File Converter)

> **Multi-Session Execution Protocol (Anti-Context-Rot Rule)**
>
> **CRITICAL:** Every phase in this plan MUST be executed in its **own brand-new chat session**. Never combine two phases into a single session. Keeping each phase in an isolated chat window prevents context window exhaustion, context rot, and cross-layer regressions.
>
> ### Workflow for Starting Each New Session
> 1. **Start a fresh chat session** and paste the exact starter prompt for the target phase:
>    > *"Read `AGENTS.md`, `docs/VISION.md`, `docs/ARCHITECTURE.md`, and `docs/AUDIO_IMPLEMENTATION_PLAN.md`, then implement Phase X."*
> 2. **Before writing code**, the agent must:
>    * Verify in the **Phase Status Tracker** below that all preceding phases are `[x] Completed` and the target phase is `[ ] Pending`.
>    * Read the latest entries in `docs/ARCHITECTURE.md` (**Section 7 — Living Agent Log**) to pick up crate quirks, MSVC `vcvars64.bat` / `-j 2` debug-link RAM notes, and cross-platform caveats recorded by earlier sessions.
>    * Inspect only the files relevant to the active phase rather than reading the entire repository into context.
> 3. **During implementation**, keep all changes strictly scoped to the active phase:
>    * Do **not** prematurely scaffold or implement tasks belonging to later phases.
>    * Preserve all Iteration 1 Document Converter (`12` formats, `88` pairs) and Iteration 2 Image Converter (`10` formats, `72` pairs) behavior and tests green at every phase.
> 4. **Before ending the session**, the agent must:
>    * Run every command listed under **Verification & Exit Criteria** for that phase and fix all errors/warnings (note: on Windows sandbox shells where `link.exe` is not on default `PATH`, source MSVC `vcvars64.bat` before running Cargo test/target checks, and pass `-j 2` to `cargo test --workspace` if parallel PDB linking spikes RAM).
>    * Mark completed tasks (`[x]`) and update the Phase Status in **this file** (`docs/AUDIO_IMPLEMENTATION_PLAN.md`).
>    * Append any newly discovered crate quirks, codec/container edge cases, or Android portability notes to `docs/ARCHITECTURE.md` (**Section 7 — Living Agent Log**).
>    * Include a ready-to-paste commit message in the final reply per `AGENTS.md` (do **not** run `git commit` unless explicitly requested by the user).

---

## Phase Status Tracker

| Phase | Title | Primary Layer | Status |
| :--- | :--- | :--- | :--- |
| **Phase 1** | Audio Format Registry, Magic-Byte/Container Sniffing, `< 2 ms` Header Probing & Domain Types | `crates/toolkit-core` | `[x] Completed` |
| **Phase 2** | Streaming $O(1)$-Memory PCM DSP Pipeline (`rubato` Resampling & Channel Mixing) & Lossless Codecs (`WAV`, `AIFF`, `FLAC`) | `crates/toolkit-core` | `[x] Completed` |
| **Phase 3** | Pure-Rust Lossy Audio Codecs & Fast-Start Container Muxers (`MP3`, `OGG`, `OPUS`, `AAC`, `M4A`) | `crates/toolkit-core` | `[x] Completed` |
| **Phase 4** | Video-Container Audio Track Extraction (`MP4`, `MOV`, `MKV`, `WEBM`) & Full 88-Pair Registry Completion | `crates/toolkit-core` | `[x] Completed` |
| **Phase 5** | Unified 3-Domain `JobScheduler` (`Documents` + `Images` + `Audio`) & Zero-Byte Audio Tauri IPC | `toolkit-core` + `src-tauri` | `[x] Completed` |
| **Phase 6** | Sidebar Activation, 3-Tab Queue Isolation & Audio Converter Workspace UI | `src/` (React + TS) | `[x] Completed` |
| **Phase 7** | End-to-End Stress Hardening, Panic Audit, `README.md` Update & `v0.3.0` Production Windows Build | Full Workspace & CI | `[x] Completed` |

---

## Scope, Architecture & UI Specification (Iteration 3 Reference)

Iteration 3 activates the **`Audio`** category in LocalConvert (`v0.3.0`), delivering 100% offline batch audio transcoding, bitrate/sample-rate/channel/bit-depth tuning, video-to-audio track extraction, and privacy-first tag/cover-art stripping—while keeping `crates/toolkit-core` 100% portable to `aarch64-linux-android` without an Android NDK C/C++ compiler or external `ffmpeg.exe` dependency.

### 1. Curated Audio Format Lineup (`12 Formats` → `88 Conversion Pairs`)

Following LocalConvert's high-signal pruning philosophy and the audio scope in `docs/VISION.md` Section 3A (*"Local audio transcoding, bitrate/sample-rate adjustment, and audio track extraction (e.g., MP3, WAV, FLAC, AAC, OGG, OPUS, M4A)"*), Iteration 3 supports **12 practical audio & media-extraction formats** split into **8 Core Two-Way Audio Formats** and **4 Input-Only Audio-Extraction Formats**:

#### A. Core Two-Way Audio Formats (`8 Formats — Input ↔ Output`)

| Format | Extensions | Name | Capabilities & Notes |
| :--- | :--- | :--- | :--- |
| **`MP3`** | `.mp3` | MPEG Audio Layer III | Universal lossy audio (`64–320 kbps` CBR/VBR, default `192 kbps`); emits Xing/Info seek header; decodes MPEG-1/2/2.5 Layer I/II/III |
| **`WAV`** | `.wav`, `.wave` | Waveform Audio File Format | Uncompressed RIFF WAVE (`16-bit PCM` default, `24-bit PCM`, or `32-bit IEEE Float`); decodes standard PCM, IEEE Float, and MS/IMA ADPCM `.wav` |
| **`FLAC`** | `.flac` | Free Lossless Audio Codec | Archival lossless compression (`16-bit` / `24-bit`) with `STREAMINFO` exact sample count and 16-byte PCM MD5 verification |
| **`M4A`** | `.m4a`, `.m4b` | MPEG-4 Audio Container | Decodes `AAC-LC`, `HE-AAC v1/v2`, and `ALAC` (Apple Lossless) `.m4a`/`.m4b` files; encodes fast-start (`moov`-before-`mdat`) `.m4a` wrapping `AAC-LC` (`64–320 kbps`) |
| **`AAC`** | `.aac` | Advanced Audio Coding (ADTS) | Decodes `AAC-LC` and `HE-AAC v1/v2` ADTS streams; encodes raw streamable ADTS `.aac` (`64–320 kbps`) |
| **`OGG`** | `.ogg`, `.oga` | Ogg Vorbis Audio | Open-source lossy Vorbis (`64–320 kbps`); transparently decodes Ogg Vorbis (and rescues Ogg Opus / Ogg FLAC files misnamed `.ogg`) |
| **`OPUS`** | `.opus` | Ogg Opus Audio (RFC 6716 / 7845) | High-efficiency voice & music codec (`24–256 kbps`, default `128 kbps`); RFC 7845 `OpusHead`/`OpusTags` framing at `48 kHz` with transparent `rubato` resampling |
| **`AIFF`** | `.aiff`, `.aif`, `.aifc` | Audio Interchange File Format | Apple/DAW uncompressed big-endian PCM (`16-bit` / `24-bit`); decodes both `AIFF` and compressed/float `AIFC` (`fl32`, `sowt`, `twos`, `in24`) |

#### B. Input-Only Audio-Extraction Formats (`4 Formats — Input → Core Output`)

Directly delivering **audio track extraction** inside the Audio Converter (`docs/VISION.md` Section 3A), exposed as accepted inputs (with dashed `Extract` badges) and **never** shown in `"Convert to"` target dropdowns:

| Format | Extensions | Name | Audio-Extraction Purpose |
| :--- | :--- | :--- | :--- |
| **`MP4`** | `.mp4`, `.m4v` | MPEG-4 Video (Audio Extract) | Demuxes & transcodes the primary audio track (`AAC`, `ALAC`, `MP3`, `Opus`, `FLAC`, `PCM`) from meetings, lectures, and videos with zero video-frame decoding |
| **`MOV`** | `.mov`, `.qt` | Apple QuickTime Video (Audio Extract) | Extracts `AAC`, `ALAC`, or `Linear PCM` audio tracks from iPhone, iPad, and macOS screen/camera `.mov` recordings |
| **`MKV`** | `.mkv`, `.mka` | Matroska Container (Audio Extract) | Extracts `Opus`, `AAC`, `Vorbis`, `FLAC`, `MP3`, or `PCM` audio tracks from OBS recordings and `.mkv`/`.mka` media files |
| **`WEBM`** | `.webm` | WebM Media Container (Audio Extract) | Extracts `Opus` or `Vorbis` audio tracks from browser `MediaRecorder` clips and web video downloads |

#### C. Explicitly Excluded Legacy, Proprietary & Synthesizer Formats

Formats such as `WMA` (proprietary Microsoft ASF audio lacking a permissive pure-Rust decoder), `AMR` / `3GP` (legacy 2G/3G telephony), `RA` / `RM` (obsolete RealAudio), `AC3` / `DTS` (cinema surround bitstreams), and `MID` / `MIDI` (note-event instructions requiring multi-megabyte SoundFont synthesizers rather than waveform transcoding) are intentionally excluded to preserve zero-C/zero-GPL purity and compact standalone binary size.

*(Total valid conversion pairs: $8 \times 7 + 4 \times 8 = 88$ pairs; identity $X \to X$ and `InputOnly` targets are excluded by `AudioCapabilityMatrix`, matching Iteration 1 and Iteration 2.)*

### 2. Non-Negotiable Cross-Platform, Streaming, Crate & License Guardrails

1. **Zero C/C++/ASM Build Scripts & Pluggable `MediaEngine` Trait Architecture (`docs/ARCHITECTURE.md` Section 6.1):**
   * `.github/workflows/ci.yml` and `release.yml` run `cargo check --package toolkit-core --target aarch64-linux-android` and `cargo clippy --package toolkit-core --target aarch64-linux-android` **without** an Android NDK C compiler, `cmake`, `nasm`, or `bindgen`.
   * Define clean pluggable `AudioDecoder`, `AudioEncoder`, and `DirectAudioEngine` / `MediaEngine` traits in `crates/toolkit-core` (keeping optional Tier 2 desktop adapters isolated in `crates/toolkit-desktop-ext`), while implementing **100% of all 12 formats (`88` pairs) as Tier 1 `EngineTier::Embedded` pure-Rust engines inside `toolkit-core`**—requiring **no** `ffmpeg.exe` sidecar on Windows and **no** CLI subprocess spawning on Android.
   * Explicitly do **NOT** pull C/FFI wrapper crates (`libopus_sys`, `audiopus_sys`, `vorbis_sys`, `ogg-sys`, `flac-sys`, `minimp3-sys`, `fdk-aac`, `ffmpeg-next`).
2. **Strict Permissive License Enforcement (`.github/workflows/ci.yml` `pr-guardrails`):**
   * `.github/workflows/ci.yml` fails the build if **any** package in `Cargo.lock` matches `\b(A?L?GPL)\b` without offering `MIT` or `Apache-2.0`.
   * **Strictly forbid** `mp3lame-sys` / `mp3lame-encoder` (`LGPL`), `shine-rs` (`LGPL`), `ffmpeg` C bindings (`LGPL`/`GPL`), or `AGPL` audio crates.
   * Use verified permissive pure-Rust crates (`MIT`, `Apache-2.0`, `BSD-2-Clause`, `BSD-3-Clause`, `ISC`, `Zlib`, `MPL-2.0`—note `MPL-2.0` is already permitted in `Cargo.lock` alongside `resvg`/`usvg`):
     * **Container Demuxing & Multi-Format Decoding:** `symphonia = { version = "0.5", default-features = false, features = ["pcm", "adpcm", "wav", "aiff", "flac", "mp3", "ogg", "vorbis", "isomp4", "aac", "alac", "mkv"] }` (`MPL-2.0`), complemented by `rusty-opus` (`BSD-3-Clause`) for Opus streams and `rusty_aac` (`Apache-2.0`) for HE-AAC v1/v2 SBR+PS streams.
     * **Streaming Resampling:** `rubato` (`MIT OR Apache-2.0`).
     * **Pure-Rust Encoders & Muxers:** `hound` (`Apache-2.0`, WAV), `rusty_flac` or `flacenc` (`Apache-2.0`, FLAC), `rusty_mp3` (`Apache-2.0`, MP3 CBR/VBR), `rusty_vorbis` (`Apache-2.0`, Vorbis), `rusty-opus` (`BSD-3-Clause`, Opus), `rusty_aac` (`Apache-2.0`, AAC-LC ADTS & M4A), and `ogg = { version = "0.9", default-features = false }` (`BSD-3-Clause`, disabling `async`/Tokio dependencies). Every newly added crate must pass `cargo metadata` license verification and `aarch64-linux-android` compilation immediately.
3. **Bounded $O(1)$-Memory Chunked Streaming Pipeline (Android LMKD & Long-Recording Protection):**
   * **Never decode an entire audio file into a single `Vec<f32>` in RAM!** A 3-hour stereo `48 kHz` podcast decoded to `f32` would allocate `> 4.1 GB` per worker thread, crashing desktop batches and triggering Android's Low Memory Killer Daemon (LMKD).
   * All decoding, channel mixing, `rubato` resampling, and encoding must stream fixed, bounded `PcmChunk` buffers (`2,048`–`8,192` frames, `< 128 KB` working memory per job).
   * Formats requiring header back-patching (`WAV` RIFF/data sizes, `AIFF` FORM/COMM/SSND counts, `FLAC` `STREAMINFO` total samples + 16-byte PCM MD5, `MP3` Xing/Info TOC) or fast-start layout (`M4A` placing `moov` before `mdat`) must stream payloads through seekable staging files inside `TempJobDir` rather than buffering encoded files in RAM.
4. **Automatic Codec Constraint Negotiation & Privacy-Default Tag Stripping:**
   * Automatically negotiate legal encoder sample rates and channel counts: e.g., resample `44.1 kHz` inputs to `48 kHz` for `OPUS` (recording original input rate in `OpusHead`), snap `96 kHz` / `192 kHz` inputs to legal MPEG-1 (`48 kHz` / `44.1 kHz`) rates for `MP3`, and downmix `> 2` surround channels (`5.1` / `7.1` from `.mkv`/`.mp4` movies) to `Stereo` using clipping-safe ITU-R BS.775 coefficients when the target codec or user option requires `1–2` channels.
   * Default `strip_metadata: true`: strip all ID3v1/ID3v2 tags, Vorbis comments, embedded album art, encoder history, and identifying MP4/iTunes atoms (such as `apID`/`ownr` purchase emails). When `strip_metadata: false`, carry over only safe standard descriptive tags (`title`, `artist`, `album`, `year`, `track_number`, `genre`) while still omitting account-identifying atoms.
5. **Zero-Byte IPC & Shared 3-Domain Concurrency Budget:**
   * Never transmit raw audio samples, waveform arrays, or Base64 audio payloads across Tauri IPC.
   * `Documents`, `Images`, and `Audio` share one `JobScheduler` worker pool, one `TempJobDir` staging lifecycle, and one `reserved_outputs` path reservation table so concurrent tabs never oversubscribe CPU cores or collide on output filenames (e.g., `clip.mp4` in Audio and `clip.md` in Documents).

### 3. Visual & UX Specification (`Audio` Page)

* **Design Language (`AGENTS.md`):** Reuse the exact theme tokens (dark default + full light mode, Vault Emerald primary accents, zero decorative gradients, restrained borders), typography hierarchy, and responsive `min-h-11` mobile touch targets down to `360px` width.
* **Sidebar & 3-Tab Isolation:**
  * Enable **`Audio`** in `AppSidebar` (removing `"Soon"` on `Audio`; only `Video` remains `"Soon"`).
  * Keep `DocumentsPage`, `ImagesPage`, and `AudioPage` mounted simultaneously in `App.tsx` so switching tabs mid-conversion preserves queued rows and active IPC channels in all three workspaces, while routing window drag-and-drop exclusively to the active tab and scoping `Cancel all` / `Clear` via `cancelJobs(ownActiveJobIds)`.
* **Audio Workspace (`Audio Converter`):**
  * **Empty Dropzone:** Centered rectangular card (`"Select your audio to convert"` / `"or drop audio or video files here to extract audio."`, `"Select Audio"` primary button, concise format count footer).
  * **Queued Audio State:**
    * Header bar: file count + completed count, batch **"Set all to"** target format quick-selector (when ≥ 2 compatible files are queued), **"+ Add more Audio"**, and **"Clear"**.
    * Collapsible inline **Output Settings** strip (`AudioOptionsPanel.tsx` — matching `ImageOptionsPanel`'s clean `border-b bg-muted/15` pattern, zero nested card clutter):
      * **Bitrate** (`64 kbps · Voice`, `128 kbps · Standard`, `192 kbps · High` default, `256 kbps · Studio`, `320 kbps · Max` — active when any queued target is lossy: `MP3`, `M4A`, `AAC`, `OGG`, `OPUS`).
      * **Sample Rate** (`Original` default, `48 kHz`, `44.1 kHz`, `24 kHz`, `16 kHz`).
      * **Channels** (`Original` default, `Stereo (2.0)`, `Mono (1.0)`).
      * **Bit Depth** (`16-bit` default, `24-bit`, `32-bit Float` — conditionally shown when any queued target is lossless: `WAV`, `FLAC`, `AIFF`).
      * **Privacy** (`Strip ID3 & metadata tags` switch, **enabled by default**).
    * Per-audio row (`AudioQueueFileRow.tsx`): filename, source format badge (`Two-Way` solid vs `MP4 Extract` / `MOV Extract` / `MKV Extract` / `WEBM Extract` dashed), **`03:42 · 44.1 kHz · Stereo · 8.4 MB`** probed header summary + file size, `"Convert to"` target `Select<AudioFormat>`, live progress/stage, actionable inline errors (e.g., silent video without audio stream), and `Cancel` / `Show in Folder` / `Remove` buttons.
    * Footer bar: `"Save to"` output folder control (`Same folder as original` or custom folder) + `Cancel all` (scoped to audio jobs) + primary `Convert` CTA.
  * **Format Catalog Section Underneath:**
    * Left: **`AUDIO FORMATS` (`12 listed`)** tap-to-inspect badges (`AAC`, `AIFF`, `FLAC`, `M4A`, `MKV`, `MOV`, `MP3`, `MP4`, `OGG`, `OPUS`, `WAV`, `WEBM`).
    * Right: **`COMMON CONVERSION TYPES`** (`MP4 → MP3` *extract audio from video*, `WAV → FLAC` *lossless archival compression*, `M4A → MP3` *universal voice & music audio*, `OPUS → MP3` *voice-note rescue*, `FLAC → M4A` *compact mobile playback*).

---

## Phase 1 — Audio Format Registry, Magic-Byte/Container Sniffing, `< 2 ms` Header Probing & Domain Types

> **Session Prompt:** *"Read `AGENTS.md`, `docs/VISION.md`, `docs/ARCHITECTURE.md`, and `docs/AUDIO_IMPLEMENTATION_PLAN.md`, then implement Phase 1."*

### Objective
Establish the cross-platform audio format domain inside `crates/toolkit-core`—including the 12-format registry, `AudioCapabilityMatrix` (`88` pairs), extension-independent magic-byte & container sniffing, `< 2 ms` zero-full-decode audio header probing, `AudioConversionOptions`, `AudioSafetyLimits`, error variants, and the `AudioConverterRegistry` / `MediaEngine` trait skeleton—without modifying `src-tauri` or `src/`.

### Implementation Tasks
- [x] **Create `AudioFormat` & `AudioCapabilityMatrix` (`crates/toolkit-core/src/formats/audio.rs`, re-exported from `formats`):**
  - Define `AudioFormat` (`Mp3`, `Wav`, `Flac`, `M4a`, `Aac`, `Ogg`, `Opus`, `Aiff`, `Mp4`, `Mov`, `Mkv`, `Webm`) with `#[serde(rename_all = "lowercase")]`.
  - Reuse `FormatRole` (`TwoWay` for the 8 core audio formats; `InputOnly` for `Mp4`, `Mov`, `Mkv`, `Webm`) and `EngineTier` (`Embedded`).
  - Provide `ALL` (`12`), `CORE_TWO_WAY` (`8`), `INPUT_ONLY` (`4`), `code()`, `display_name()`, `primary_extension()`, `extensions()` (including `.wave`, `.m4b`, `.oga`, `.aif`, `.aifc`, `.m4v`, `.qt`, `.mka`), `from_extension()`, `is_lossy()`, `supports_bit_depth()`, `is_video_container()`, and sensible `default_target()` (`Wav → Flac`, `Aiff → Flac`, `Flac → Mp3`, `Mp3 → Wav`, `M4a → Mp3`, `Aac → M4a`, `Ogg → Mp3`, `Opus → Mp3`, and all 4 video extraction formats `Mp4`/`Mov`/`Mkv`/`Webm → Mp3`).
  - Build `AudioFormatInfo`, `AudioConversionPair`, and `AudioCapabilityMatrix::default()` generating all `88` valid pairs (`source != target` and `target.is_output_supported()`), attaching `ConversionOptionSpec` metadata per target format (`bitrateKbps` for `Mp3`/`M4a`/`Aac`/`Ogg`/`Opus`, `bitDepth` for `Wav`/`Flac`/`Aiff`, plus universal `sampleRateHz`, `channels`, and `stripMetadata`).
- [x] **Implement Extension-Independent Audio Magic-Byte & Container Sniffing (`detect_audio_format`):**
  - Support `detect_audio_format<R: Read + Seek>`, `detect_audio_format_from_path`, and `detect_audio_format_from_bytes` without trusting renamed file extensions:
    - **ID3v2 Prefix Unwrapping:** When input starts with `b"ID3"` (valid version `< 0xFF`, flags, and 4 synchsafe bytes `< 0x80`), compute tag length (`10 + synchsafe_u28 + 10_if_footer_flag`), seek past the ID3v2 block and up to `64 KiB` of zero padding (bounded to stream length), and inspect the underlying audio magic bytes so ID3v2-tagged `.flac`, `.aac`, or `.wav` files are never misclassified as `Mp3`!
    - **`FLAC`:** `b"fLaC"` followed by a valid metadata block header type (`0..=6`, first block type `0` `STREAMINFO` of length `34`).
    - **`WAV`:** `b"RIFF"` (or `b"RF64"`) + 4-byte size + `b"WAVE"` (never matching `RIFF....WEBP` or `RIFF....AVI `).
    - **`AIFF`:** `b"FORM"` + 4-byte size + (`b"AIFF"` or `b"AIFC"`).
    - **`OggS` Logical Bitstream Inspection (`OGG` vs `OPUS`):** Verify `b"OggS"` version `0` capture pattern, read `page_segments` at offset `26`, and inspect the first BOS packet payload at `27 + page_segments`: `b"OpusHead"` → `AudioFormat::Opus`; `b"\x01vorbis"` → `AudioFormat::Ogg`; `b"\x7FFLAC"` → `AudioFormat::Ogg` (Ogg-encapsulated audio rescued cleanly on decode).
    - **ADTS `AAC` vs Raw MPEG `MP3` Multi-Frame Sync Verification:**
      - Never classify arbitrary binary data or UTF-16LE `0xFF 0xFE` BOM text files from a single 2-byte sync word!
      - For ADTS `AAC` (`0xFFF` sync, `layer == 0b00`, `sampling_freq_index < 13`, `frame_length >= 7`), compute `frame_length` and confirm either clean EOF directly at `frame_length` or a second valid ADTS `0xFFF` sync header at `offset + frame_length`.
      - For MPEG Audio `MP3` (`0xFFE` 11-bit sync, `version != 0b01`, `layer != 0b00`, `bitrate_index` not `0b0000`/`0b1111`, `sample_rate_index != 0b11`), compute exact frame byte size and confirm at least **2 consecutive valid MPEG frames** (or clean EOF on single-frame micro-fixtures).
    - **ISOBMFF `ftyp` & Track Handler Sniffing (`M4A` vs `MP4` vs `MOV`, rejecting `AVIF`/`HEIC`):**
      - Parse 32-bit, `size == 0`, and 64-bit extended `ftyp` boxes: explicitly return `None` for image brands (`avif`, `avis`, `heic`, `heix`, `hevc`, `hevx`, `mif1`, `msf1`).
      - Major brand `M4A `, `M4B `, `M4R ` → `AudioFormat::M4a`.
      - Major brand `qt  ` (or legacy QuickTime `moov`+`mdat`/`wide` root atoms) → `AudioFormat::Mov`.
      - Generic MP4 brands (`isom`, `iso2`, `mp41`, `mp42`, `avc1`, `dash`, `M4V `, `mp71`, `3gp4`, `3gp5`): perform a bounded box walk (`<= 1024` boxes) into `moov` → `trak` → `mdia` → `hdlr` to check `handler_type`: if any `vide` track exists (or major brand is `M4V `) → `AudioFormat::Mp4`; if *only* `soun` track(s) exist → `AudioFormat::M4a` (falling back to `Mp4` if `moov` is truncated/unreadable).
    - **EBML `DocType` Sniffing (`WEBM` vs `MKV`):**
      - Match EBML header `\x1A\x45\xDF\xA3`, parse VINT element IDs/sizes within the first `4 KiB` for `DocType` (`0x4282`): `"webm"` → `AudioFormat::Webm`; `"matroska"` → `AudioFormat::Mkv`.
- [x] **Implement `< 2 ms` Zero-Full-Decode Audio Header Prober (`probe_audio_header`):**
  - Add `symphonia = { version = "0.5", default-features = false, features = ["pcm", "adpcm", "wav", "aiff", "flac", "mp3", "ogg", "vorbis", "isomp4", "aac", "alac", "mkv"] }` to `crates/toolkit-core/Cargo.toml` (100% pure Rust, `MPL-2.0`, zero C/build scripts; verify immediately with `cargo check -p toolkit-core --target aarch64-linux-android`).
  - Define `AudioHeaderMetadata { format: AudioFormat, duration_ms: Option<u64>, sample_rate_hz: Option<u32>, channels: Option<u8>, bitrate_kbps: Option<u32>, has_audio_track: bool }`.
  - Extract sample rate, channel count, and duration in `< 2 ms` using bounded header/footer reads (`WAV` `fmt `/`data` chunks, `AIFF` `COMM` 80-bit extended float sample rate & `numSampleFrames`, `FLAC` 34-byte `STREAMINFO`, `OPUS` `OpusHead` + bounded tail scan for final Ogg page `granulepos` at `48 kHz`, `MP3` Xing/Info/VBRI frame count or CBR file-size estimate, and `symphonia` container track probing for `OGG`/`M4A`/`AAC`/`MP4`/`MOV`/`MKV`/`WEBM`—setting `has_audio_track = false` when a video container has zero audio tracks!).
- [x] **Define Audio Options, Safety Limits, Error Variants & Engine Registry Skeleton (`crates/toolkit-core/src/engines/audio/mod.rs`):**
  - Extend `ToolkitError` (`crates/toolkit-core/src/error.rs`) with audio variants: `UnsupportedAudioFormat`, `UnsupportedAudioConversion { source_format: AudioFormat, target_format: AudioFormat }`, `MissingAudioReader(AudioFormat)`, `MissingAudioWriter(AudioFormat)`, `CannotRegisterInputOnlyAudioWriter(AudioFormat)`, `MalformedAudio { format: AudioFormat, reason: String }`, `UnsupportedAudioCodec { format: AudioFormat, codec: String }`, `NoAudioTrack { format: AudioFormat }`, `AudioDurationTooLong { duration_secs: u64, max_duration_secs: u64 }`, `AudioOutputTooLarge { format: AudioFormat, max_bytes: u64 }`.
  - Define `AudioChannelMode` (`Auto`, `Stereo`, `Mono`), `AudioBitDepth` (`Bit16`, `Bit24`, `Float32`), `AudioTrimRange` (`start_ms: Option<u64>`, `end_ms: Option<u64>`), `AudioConversionOptions` (`bitrate_kbps: u16` default `192` clamped `24..=320`, `sample_rate_hz: Option<u32>`, `channels: AudioChannelMode` default `Auto`, `bit_depth: AudioBitDepth` default `Bit16`, `strip_metadata: bool` default `true`, `trim: Option<AudioTrimRange>` default `None`), and `AudioSafetyLimits` (`desktop()` vs `mobile()`).
  - Define `AudioStreamInfo`, `AudioTags` (safe descriptive fields: `title`, `artist`, `album`, `year`, `track_number`, `genre`), bounded `PcmChunk` (`frames`, `channels`, planar/interleaved `f32` samples), `AudioConversionContext<'a>`, pluggable `AudioDecoder` / `AudioEncoder` / `DirectAudioEngine` traits (honoring `docs/ARCHITECTURE.md` Section 6.1 `MediaEngine` boundary), and `AudioConverterRegistry` rejecting `InputOnly` writers.

### Verification & Exit Criteria
- Unit tests in `crates/toolkit-core` verify:
  - All 12 `AudioFormat` definitions, `88` pairs in `AudioCapabilityMatrix`, exclusion of `Mp4`/`Mov`/`Mkv`/`Webm` from target outputs, and exclusion of identity pairs.
  - Extension-independent magic-byte detection across all 12 formats: ID3v2-prefixed `FLAC` and `AAC` classified accurately (not misclassified as `MP3`), UTF-16 `0xFF 0xFE` BOM text and random single-sync bytes rejected as non-MP3/non-AAC, `OggS` `OpusHead` vs `\x01vorbis` distinguished regardless of `.ogg`/`.opus` extension, `RIFF....WEBP` rejected as non-WAV, `HEIC`/`AVIF` ISOBMFF rejected as non-audio, audio-only `isom` classified as `M4a` vs video+audio `isom` classified as `Mp4`, and `webm` vs `matroska` EBML `DocType` separated cleanly.
  - `probe_audio_header` returns accurate `(sample_rate_hz, channels, duration_ms, has_audio_track)` across `WAV`, `AIFF`, `FLAC`, `OPUS`, `MP3`, and silent video `MP4` headers.
- `cargo test --workspace` and `cargo clippy --workspace --all-targets` pass with zero warnings/errors.
- `cargo check --package toolkit-core --target aarch64-linux-android` and `cargo clippy --package toolkit-core --target aarch64-linux-android` pass with zero warnings/errors.

---

## Phase 2 — Streaming $O(1)$-Memory PCM DSP Pipeline (`rubato` Resampling & Channel Mixing) & Lossless Codecs (`WAV`, `AIFF`, `FLAC`)

> **Session Prompt:** *"Read `AGENTS.md`, `docs/VISION.md`, `docs/ARCHITECTURE.md`, and `docs/AUDIO_IMPLEMENTATION_PLAN.md`, then implement Phase 2."*

### Objective
Build the constant-memory streaming PCM digital signal processing pipeline (sample normalization, clipping-safe channel mixing, `rubato` resampling, optional trim windowing, and tag sanitization) and implement full two-way lossless decoding & encoding for **`WAV`**, **`AIFF`**, and **`FLAC`** (`3 × 2 = 6` lossless pairs) in `crates/toolkit-core`.

### Implementation Tasks
- [x] **Add Verified Permissive Pure-Rust Lossless & DSP Crates:**
  - Add `hound = "3.5"` (`Apache-2.0`), `rubato` (`MIT OR Apache-2.0`), and `rusty_flac` (or `flacenc`, `Apache-2.0`) to `crates/toolkit-core/Cargo.toml`.
  - Immediately run `cargo metadata` license verification and `cargo check --package toolkit-core --target aarch64-linux-android` to confirm zero C/ASM build scripts and zero copyleft transitive dependencies.
- [x] **Implement Streaming PCM DSP Pipeline (`crates/toolkit-core/src/engines/audio/dsp.rs`):**
  - **Bounded Streaming Guarantee:** Process audio strictly in fixed chunks (`4,096` frames per chunk, `< 128 KiB` working memory) via pull/push chunk iterators/sinks—never collecting all frames of a file into a single `Vec<f32>`.
  - **Pre-Stream Safety Validation:** Enforce `AudioSafetyLimits` (`max_sample_rate_hz`, `max_channels`, `max_duration_secs`) before decoding packets, and enforce container byte caps (`4 GiB` 32-bit RIFF/FORM limit on `WAV`/`AIFF`) continuously during streaming writes.
  - **Sample Format Conversion & Dithering:** Convert `symphonia` `AudioBufferRef` variants (`U8`, `U16`, `U24`, `U32`, `S8`, `S16`, `S24`, `S32`, `F32`, `F64`) cleanly into normalized `[-1.0, 1.0]` planar/interleaved `f32` chunks, and quantize back to `i16` (with lightweight triangular TPDF dithering so 24-bit/float → 16-bit conversions stay free of quantization distortion!), `i24`, or `f32` with hard `[-1.0, 1.0]` NaN/Inf-safe clamping.
  - **Channel Mixer (`AudioChannelMode`):**
    - `Mono`: `0.5 * (L + R)` for stereo; ITU-R BS.775 normalized downmix for `3..=16` surround channels (`5.1`, `7.1`) scaled to prevent clipping.
    - `Stereo`: `L = M, R = M` for mono; ITU-R BS.775 stereo fold-down (`L' = L + 0.707*C + 0.707*Ls`, `R' = R + 0.707*C + 0.707*Rs` with headroom normalization) for `> 2` channels.
    - `Auto`: preserve source channel count when supported by the target encoder, automatically folding `> 2` surround channels down to `Stereo` (`2ch`) whenever the target encoder only accepts mono/stereo.
  - **Streaming Sample-Rate Converter (`rubato`):**
    - Wrap `rubato` (`FftFixedIn` synchronous resampler) in a stateful chunk adapter that buffers arbitrary decoder packet sizes into `rubato`'s fixed input chunk size, flushes trailing tail frames cleanly at EOF with exact expected output sample length (trimming FFT filter delay / zero-padding overhang!), and checks `CancellationToken` on every chunk.
    - Bypass `rubato` with zero overhead when `effective_target_rate == source_rate`.
  - **Optional Sample-Accurate Trim Window (`AudioTrimRange`):** Skip/slice decoded PCM frames outside `[start_ms, end_ms)` cleanly at sample precision when `options.trim` is set.
- [x] **Implement Two-Way `WAV`, `AIFF`, and `FLAC` Codecs (`crates/toolkit-core/src/engines/audio/`):**
  - **Shared `SymphoniaDecoder` (`symphonia_decoder.rs`):** Stream packets from `symphonia` format readers (`wav`, `aiff`, `flac`), decode via `symphonia::default::get_codecs()`, extract safe `AudioTags` when `strip_metadata == false`, handle recoverable frame errors cleanly without aborting the entire file on trailing junk bytes, and honor `CancellationToken` every packet.
  - **`WAV` Encoder (`wav.rs`):** Stream `16-bit PCM`, `24-bit PCM`, or `32-bit IEEE Float` WAVE via `TempJobDir` seekable staged file (`hound::WavWriter` / RIFF writer), guarding against `> 4 GiB` overflow (`ToolkitError::AudioOutputTooLarge`), and omitting INFO/ID3 chunks when `strip_metadata == true` (writing clean RIFF `LIST/INFO` tags only when `strip_metadata == false`).
  - **`AIFF` Encoder (`aiff.rs`):** Pure-Rust streaming IFF `FORM....AIFF` writer supporting `16-bit` and `24-bit` big-endian signed PCM (`BitDepth::Float32` maps cleanly to `24-bit` PCM in standard `AIFF`), writing exact 10-byte IEEE 754 80-bit extended-precision sample rate in `COMM`, streaming `SSND` blocks to `TempJobDir`, and back-patching `FORM`, `COMM.numSampleFrames`, and `SSND` sizes on finish.
  - **`FLAC` Encoder (`flac.rs`):** Pure-Rust streaming FLAC encoder (`rusty_flac` / `flacenc`, supporting `16-bit` and `24-bit` PCM; `Float32` maps to `24-bit`), writing Vorbis Comment block only when `strip_metadata == false` and ensuring valid `STREAMINFO` (sample rate, channels, bits-per-sample, exact `total_samples`, and 16-byte PCM MD5 checksum).
- [x] **Register Lossless Codecs in `AudioConverterRegistry::with_builtin_engines()`:**
  - Emit clear stage progress callbacks (`10%` probing stream, `15%–90%` streaming & encoding proportional to processed frames vs total frames, `95%` finalizing container headers).

### Verification & Exit Criteria
- Integration test suite `crates/toolkit-core/tests/audio_lossless_conversions.rs` covering:
  - All `3 × 2 = 6` pairwise conversions among `WAV`, `AIFF`, and `FLAC` across `16-bit`, `24-bit`, and `32-bit Float` inputs (verifying high SNR / bit-exact integer round-trip on `16-bit` & `24-bit` `WAV ↔ FLAC ↔ AIFF` when dither/resampling is inactive).
  - Resampling accuracy (`44,100 Hz` 440 Hz sine wave → `48,000 Hz` and `16,000 Hz` preserves exact duration within `±2 ms` and fundamental 440 Hz frequency without clicks or trailing garbage).
  - Channel mixing (`Stereo → Mono`, `Mono → Stereo`, and synthetic `6-channel 5.1 WAV → Stereo FLAC`).
  - Metadata stripping (`strip_metadata: true` removes embedded tags; `strip_metadata: false` preserves safe `title`/`artist`).
  - Mid-stream `CancellationToken` trigger aborts immediately and cleans up `TempJobDir`.
- `cargo test --workspace`, `cargo clippy --workspace --all-targets`, `cargo check --package toolkit-core --target aarch64-linux-android`, and `cargo clippy --package toolkit-core --target aarch64-linux-android` all pass with zero warnings/errors.

---

## Phase 3 — Pure-Rust Lossy Audio Codecs & Fast-Start Container Muxers (`MP3`, `OGG`, `OPUS`, `AAC`, `M4A`)

> **Session Prompt:** *"Read `AGENTS.md`, `docs/VISION.md`, `docs/ARCHITECTURE.md`, and `docs/AUDIO_IMPLEMENTATION_PLAN.md`, then implement Phase 3."*

### Objective
Implement pure-Rust two-way decoding, encoding, and standards-compliant container muxing for all **5 lossy core audio formats** (`MP3`, `OGG`, `OPUS`, `AAC`, `M4A`), completing all **8 Core Two-Way Audio Formats (`8 × 7 = 56` core audio conversion pairs)** in `crates/toolkit-core` with zero C/FFI or copyleft dependencies.

### Implementation Tasks
- [x] **Add & Audit Pure-Rust Lossy Codec Crates:**
  - Add `ogg = { version = "0.9", default-features = false }` (`BSD-3-Clause`), `rusty-opus` (`BSD-3-Clause`), `rusty_mp3` (`Apache-2.0`), `rusty_vorbis` (`Apache-2.0`), and `rusty_aac` (`Apache-2.0`) to `crates/toolkit-core/Cargo.toml`.
  - Verify `cargo metadata` has zero `GPL`/`LGPL`/`AGPL` additions and `cargo check --package toolkit-core --target aarch64-linux-android` succeeds with zero warnings before proceeding.
- [x] **`MP3` Two-Way Engine (`crates/toolkit-core/src/engines/audio/mp3.rs`):**
  - **Decode:** Decode MPEG-1/2/2.5 Layer I/II/III via `symphonia` (`mp3`) / `rusty_mp3`, skipping leading ID3v2 tags, trailing ID3v1/APEv2 tags, and Xing/Info silent padding frames cleanly.
  - **Encode:** Negotiate nearest legal MPEG-1/2/2.5 sample rate (`32000`/`44100`/`48000` Hz for `>= 28 kHz`, `16000`/`22050`/`24000` Hz, or `8000`/`11025`/`12000` Hz) and `1–2` channels; stream `1,152`-sample (or `576`-sample MPEG-2) PCM frames through `rusty_mp3` at the requested `options.bitrate_kbps` (`64..=320 kbps`), write a valid Xing/Info header frame for instant duration & seeking in players, and prepend a minimal UTF-8 ID3v2.4 tag **only** when `strip_metadata == false` and tags are non-empty.
- [x] **`OGG` Vorbis Two-Way Engine (`crates/toolkit-core/src/engines/audio/ogg_vorbis.rs`):**
  - **Decode:** Decode Ogg Vorbis via `symphonia` / `rusty_vorbis`. If an input file named `.ogg` actually contains an `OpusHead` or Ogg `FLAC` logical bitstream, seamlessly route packets to the Opus or FLAC decoder so real-world misnamed `.ogg` files always succeed!
  - **Encode:** Map `options.bitrate_kbps` (`64..=320 kbps`) cleanly to Vorbis quality (`q` `-1.0..=9.0`), feed streaming PCM chunks into `rusty_vorbis`, and mux identification, comment (empty vendor-only when `strip_metadata == true`), setup, and audio packets into valid Ogg pages via `ogg::writing::PacketWriter` (`PacketWriteEndInfo::EndPage` on the 3 header packets, monotonically increasing `granulepos` on audio packets, and `PacketWriteEndInfo::EndStream` on the final packet).
- [x] **`OPUS` Two-Way Engine (`crates/toolkit-core/src/engines/audio/opus.rs`):**
  - **Decode:** Demux Ogg Opus (`ogg::reading::PacketReader`), parse RFC 7845 `OpusHead` (channel count, `pre_skip`, output gain `Q7.8` dB, channel mapping family `0`/`1`) and `OpusTags`, decode packets via `rusty-opus` at `48,000 Hz`, discard the initial `pre_skip` samples and honor final-page `granulepos` end-trimming for sample-accurate duration, and apply header `output_gain` if non-zero.
  - **Encode:** Negotiate `48,000 Hz` via `rubato` (storing the original source sample rate in `OpusHead.input_sample_rate` per RFC 7845!), clamp `options.bitrate_kbps` to legal Opus bitrates (`24..=256 kbps` mono / `24..=320 kbps` stereo), encode `20 ms` (`960`-sample at `48 kHz`) frames via `rusty-opus`, and mux RFC 7845 `OpusHead` (`BOS` page) + `OpusTags` (separate header page) + audio pages (`48 kHz` granule positions including `pre_skip`, `EOS` on last packet).
- [x] **`AAC` (ADTS) & `M4A` (Fast-Start ISOBMFF) Two-Way Engines (`crates/toolkit-core/src/engines/audio/aac_m4a.rs`):**
  - **Decode (`AAC` & `M4A`):**
    - For `.aac`: parse raw ADTS streams via `rusty_aac` (supporting both `AAC-LC` and `HE-AAC v1/v2` SBR+PS, skipping optional ID3v2 prefix).
    - For `.m4a` / `.m4b`: demux `isomp4` via `symphonia` (`alac` decoded via `symphonia`; `aac` packets + `esds` `AudioSpecificConfig` decoded via `rusty_aac` so `HE-AAC v1/v2` podcasts/voice memos decode alongside `AAC-LC`!).
  - **Encode (`* → AAC` & `* → M4A`):**
    - Negotiate legal MPEG-4 AAC-LC sample rate (`8000..=96000` Hz, `1–2` channels) and stream `1,024`-sample frames into `rusty_aac` at `options.bitrate_kbps` (`64..=320 kbps`).
    - **`AAC` Output:** Emit standard 7-byte ADTS frame headers wrapping each encoded AAC access unit directly to the output stream.
    - **`M4A` Output (Pure-Rust Fast-Start ISOBMFF Muxer):** Stream raw encoded AAC access units to a temporary payload scratch file inside `TempJobDir` while recording compact `u32` packet sizes, then emit a standards-compliant fast-start `.m4a` (`ftyp` major brand `M4A ` + compatible `isom`/`mp42`, `moov` placed **before** `mdat` containing `mvhd`, `trak`/`tkhd`/`mdia`/`mdhd`/`hdlr=soun`/`minf`/`smhd`/`dinf`/`stbl` with `mp4a` + `esds` `AudioSpecificConfig`, `stts`, `stsc`, `stsz`, `stco`—automatically upgrading to 64-bit `co64` if `mdat` offset exceeds `u32::MAX`—and optional `udta`/`meta`/`ilst` safe tags only when `strip_metadata == false`, followed by streaming `mdat` in `64 KiB` chunks).
- [x] **Wire All 8 Core Two-Way Formats into `AudioConverterRegistry::with_builtin_engines()`.**

### Verification & Exit Criteria
- Integration test suite `crates/toolkit-core/tests/audio_lossy_conversions.rs` covering:
  - All `8 × 7 = 56` pairwise conversions across `MP3`, `WAV`, `FLAC`, `M4A`, `AAC`, `OGG`, `OPUS`, and `AIFF`, verifying every output re-decodes cleanly with non-silent RMS energy, matching channel count, and duration within codec frame tolerance (`<= 60 ms`).
  - Bitrate impact test confirming `320 kbps` vs `64 kbps` outputs on `WAV → MP3`, `WAV → M4A`, `WAV → OGG`, and `WAV → OPUS` scale file size proportionally.
  - Non-48kHz (`44,100 Hz`) `WAV → OPUS → WAV` round-trip succeeds transparently via `rubato` and `OpusHead` pre-skip trimming.
  - Fast-start `.m4a` structural test confirming `ftyp` is at offset `0`, `moov` precedes `mdat`, and zero `apID`/`ownr` or metadata `ilst` atoms exist when `strip_metadata == true`.
  - Misnamed Ogg Opus file saved with `.ogg` extension decodes cleanly to `WAV`/`MP3`.
- Automated `cargo metadata` license test confirming zero `GPL`/`LGPL`/`AGPL` crates in the workspace.
- `cargo test --workspace`, `cargo clippy --workspace --all-targets`, `cargo check --package toolkit-core --target aarch64-linux-android`, and `cargo clippy --package toolkit-core --target aarch64-linux-android` pass with zero warnings/errors.

---

## Phase 4 — Video-Container Audio Track Extraction (`MP4`, `MOV`, `MKV`, `WEBM`) & Full 88-Pair Registry Completion

> **Session Prompt:** *"Read `AGENTS.md`, `docs/VISION.md`, `docs/ARCHITECTURE.md`, and `docs/AUDIO_IMPLEMENTATION_PLAN.md`, then implement Phase 4."*

### Objective
Complete all **12 formats (`88` of `88` conversion pairs)** in `crates/toolkit-core` by adding pure-Rust audio-track extraction readers for **`MP4`**, **`MOV`**, **`MKV`**, and **`WEBM`** containers—demuxing only the audio stream while skipping all video frames—with clear typed errors for silent/video-only files.

### Implementation Tasks
- [x] **Implement ISOBMFF / QuickTime Video Audio-Track Extractor (`MP4` & `MOV` in `crates/toolkit-core/src/engines/audio/extract_isobmff.rs`):**
  - Open `.mp4`, `.m4v`, `.mov`, and `.qt` containers via `symphonia` (`isomp4`), inspect `FormatReader::tracks()`, ignore all video/subtitle/timecode tracks without allocating video decoders, and select the primary/default audio track (`CODEC_TYPE_NULL` video tracks skipped).
  - If the container is valid `MP4`/`MOV` but contains **zero audio tracks** (e.g., silent screen recording or muted GIF-to-MP4 clip), return `ToolkitError::NoAudioTrack { format }` immediately!
  - Route extracted audio packets by codec ID:
    - `AAC` (`mp4a` `0x40`): decode via `rusty_aac` (handling both `AAC-LC` and `HE-AAC v1/v2` SBR+PS using the track's `extra_data` `AudioSpecificConfig`).
    - `ALAC`, `MP3`, `FLAC`, `PCM` (`lpcm`/`sowt`/`twos`/`in24`/`fl32` common in iPhone/macOS `.mov` recordings), and `ADPCM`: decode via `symphonia` codecs.
    - `Opus` (`Opus` box inside `.mp4`/`.mov`): decode via `rusty-opus`.
    - Unknown/proprietary audio track codec (e.g., Dolby `ac-3` / `ec-3`): return `ToolkitError::UnsupportedAudioCodec { format, codec }` with a clear human-readable codec name.
- [x] **Implement Matroska / WebM Audio-Track Extractor (`MKV` & `WEBM` in `crates/toolkit-core/src/engines/audio/extract_mkv.rs`):**
  - Open `.mkv`, `.mka`, and `.webm` containers via `symphonia` (`mkv`), select the default (or first supported) audio track while skipping all `V_VP8`/`V_VP9`/`V_AV1`/`V_MPEG4/*` video packets at the demuxer level, and return `ToolkitError::NoAudioTrack { format }` when no audio track exists.
  - Route audio packets by Matroska/WebM codec:
    - `A_OPUS` (`CODEC_TYPE_OPUS` — the primary audio codec in `.webm` browser recordings and modern `.mkv` files!): parse `CodecPrivate` (`OpusHead`) + track `CodecDelay`/`SeekPreRoll` and decode packets via `rusty-opus`!
    - `A_AAC`: decode via `rusty_aac` using `CodecPrivate` `AudioSpecificConfig`.
    - `A_VORBIS`, `A_FLAC`, `A_MPEG/L3` (`MP3`), and `A_PCM/*`: decode via `symphonia` / `rusty_vorbis` / `rusty_flac` / `rusty_mp3`.
- [x] **Register `MP4`, `MOV`, `MKV`, and `WEBM` Readers in `AudioConverterRegistry::with_builtin_engines()`:**
  - Pipe extracted `PcmChunk` streams directly through Phase 2's `AudioDspPipeline` (automatically folding `5.1` / `7.1` movie audio tracks down to `Stereo` or `Mono` and resampling cleanly!) into any of the 8 core audio encoders.
  - Confirm `AudioConverterRegistry::with_builtin_engines()` satisfies `can_convert` for all **88** pairs in `AudioCapabilityMatrix::default()`.

### Verification & Exit Criteria
- Integration test suite `crates/toolkit-core/tests/audio_extraction_conversions.rs` covering:
  - Compact programmatic test container builders generating real valid `MP4` (dummy video `trak` + `AAC` audio `trak`), `MOV` (`qt  ` brand + `PCM`/`AAC` audio `trak`), `WEBM` (`webm` EBML + dummy `V_VP9` video track + `A_OPUS` audio track), and `MKV` (`matroska` EBML + `5.1` 6-channel audio track) fixtures—zero external multi-megabyte binary blobs committed to git!
  - `MP4 → MP3`, `MP4 → WAV`, `MP4 → M4A`, `MOV → FLAC`, `WEBM → MP3`, `WEBM → OPUS`, `WEBM → WAV`, and `MKV (5.1ch) → Stereo MP3 / FLAC` all succeed and recover accurate audio waveforms while ignoring dummy video packets.
  - Video-only silent `MP4` and silent `WEBM` fixtures return `ToolkitError::NoAudioTrack` cleanly.
  - Registry completeness test asserting `registry.can_convert(pair.source_format, pair.target_format)` is `true` for all `88` pairs in `AudioCapabilityMatrix::default()`.
- `cargo test --workspace`, `cargo clippy --workspace --all-targets`, `cargo check --package toolkit-core --target aarch64-linux-android`, and `cargo clippy --package toolkit-core --target aarch64-linux-android` pass with zero warnings/errors.

---

## Phase 5 — Unified 3-Domain `JobScheduler` (`Documents` + `Images` + `Audio`) & Zero-Byte Audio Tauri IPC

> **Session Prompt:** *"Read `AGENTS.md`, `docs/VISION.md`, `docs/ARCHITECTURE.md`, and `docs/AUDIO_IMPLEMENTATION_PLAN.md`, then implement Phase 5."*

### Objective
Connect `AudioConverterRegistry` (all 12 formats, 88 pairs) to `toolkit-core::jobs::JobScheduler` and expose Zero-Byte Tauri v2 IPC commands in `src-tauri`, sharing one platform-bounded worker pool, one `TempJobDir` staging lifecycle, and one `reserved_outputs` path-collision table across `Documents`, `Images`, and `Audio` without altering existing Document or Image IPC contracts.

### Implementation Tasks
- [x] **Extend `toolkit-core::jobs` for 3-Domain Unified Scheduling (`crates/toolkit-core/src/jobs/mod.rs`):**
  - Extend `PlatformResourceProfile` with `#[serde(default)] audio_safety_limits: AudioSafetyLimits` (`desktop()` / `mobile()` matching `for_current_platform()`, plus `with_audio_safety_limits()` and `audio_safety_limits()`), preserving backward compatibility on `PlatformResourceProfile::custom(...)`.
  - Add `AudioFileInspection` (`path`, `name`, `parent_dir`, `size_bytes`, `detected_format: Option<AudioFormat>`, `source_role: Option<FormatRole>`, `default_target: Option<AudioFormat>`, `duration_ms: Option<u64>`, `sample_rate_hz: Option<u32>`, `channels: Option<u8>`, `bitrate_kbps: Option<u32>`, `supported: bool`, `is_directory: bool`, `error: Option<String>`) and `inspect_local_audio_path` / `inspect_local_audio_paths` (single `File::open` running `detect_audio_format` + `probe_audio_header`; if `has_audio_track == false` on a video container, set `supported: false` with a clear actionable `error: Some("This video file contains no audio track to extract.")` right at inspection time!).
  - Add `AudioJobRequest` (`job_id`, `input: InputSource`, `source_format: Option<AudioFormat>`, `target_format: AudioFormat`, `output_dir: Option<PathBuf>`, `options: AudioConversionOptions`).
  - Extend `JobErrorCode` with `no_audio_track`, `malformed_audio`, `unsupported_audio_codec`, `audio_duration_too_long`, and `audio_output_too_large`, updating `classify_error` with concise, user-friendly error messages.
  - Upgrade `JobScheduler` to hold `Arc<ConverterRegistry>`, `Arc<ImageConverterRegistry>`, and `Arc<AudioConverterRegistry>` (keeping `new()`, `with_staging_root()`, and `with_registries(...)` backward-compatible and adding `with_all_registries(...)` + `submit_audio_batch(...)`), dispatching `QueuedPayload::Document` | `QueuedPayload::Image` | `QueuedPayload::Audio` across the **same worker threads**, **`TempJobDir` staging lifecycle**, **`commit_output_atomically` pipeline**, and **`reserved_outputs` table**.
- [x] **Expose Zero-Byte Audio Tauri v2 Commands (`src-tauri/src/lib.rs`):**
  - Keep all existing Document and Image Tauri commands (`get_conversion_matrix`, `get_image_conversion_matrix`, `inspect_files`, `inspect_image_files`, `start_batch_conversion`, `start_image_batch_conversion`, `cancel_job`, `cancel_jobs`, `cancel_all_jobs`, `reveal_in_folder`) 100% intact.
  - Wire `AudioConverterRegistry::with_builtin_engines()` into `AppState`'s `JobScheduler` inside `.setup(...)` (ensuring zero heavy startup scanning on app launch).
  - Register new commands in `tauri::generate_handler![...]`:
    - `get_audio_conversion_matrix() -> AudioCapabilityMatrix`
    - `inspect_audio_files(paths: Vec<String>) -> Result<Vec<AudioFileInspection>, String>` (executed on `tauri::async_runtime::spawn_blocking`)
    - `start_audio_batch_conversion(state: State<'_, AppState>, requests: Vec<AudioBatchConversionRequest>, on_progress: Channel<JobProgressEvent>) -> Result<Vec<String>, String>`

### Verification & Exit Criteria
- Integration tests in `crates/toolkit-core/tests/job_scheduler.rs` verifying:
  - Mixed concurrent Document + Image + Audio batch submissions share the bounded worker pool cleanly, disambiguate colliding output filenames (`recording.mp4` + `recording.wav` → `recording.mp3` and `recording (1).mp3`), purge `TempJobDir` on completion/error/cancellation, and never mutate input files.
  - `cancel_jobs(&audio_job_ids)` cancels queued/running audio jobs while concurrent document and image jobs complete uninterrupted.
  - `inspect_local_audio_path` populates `duration_ms`, `sample_rate_hz`, and `channels` on valid audio/video inputs and flags silent video-only `.mp4` files with `supported: false` and a clear message.
- Unit tests in `src-tauri/src/lib.rs` verifying camelCase serde JSON schemas for `get_audio_conversion_matrix` (`12` formats, `88` pairs), `AudioFileInspection`, `AudioBatchConversionRequest` (full, partial, and minimal defaults), and audio `JobErrorCode` variants.
- `cargo test --workspace`, `cargo clippy --workspace --all-targets`, `cargo check --package toolkit-core --target aarch64-linux-android`, and `cargo clippy --package toolkit-core --target aarch64-linux-android` pass with zero warnings/errors.

---

## Phase 6 — Sidebar Activation, 3-Tab Queue Isolation & Audio Converter Workspace UI

> **Session Prompt:** *"Read `AGENTS.md`, `docs/VISION.md`, `docs/ARCHITECTURE.md`, and `docs/AUDIO_IMPLEMENTATION_PLAN.md`, then implement Phase 6."*

### Objective
Activate the **`Audio`** navigation tab in the React frontend, preserve isolated multi-tab queues and drag-and-drop routing across `Documents`, `Images`, and `Audio`, and build the responsive, touch- and keyboard-accessible **Audio Converter** workspace (`src/features/audio/`) without modifying Rust crates or adding npm packages.

### Implementation Tasks
- [x] **TypeScript Types, Formatting Helpers, IPC Client & `PlatformBridge` Extension (`src/lib/`):**
  - Create `src/lib/types/audio.ts` defining `AudioFormat`, `AudioFormatInfo`, `AudioConversionPair`, `AudioCapabilityMatrix`, `AudioChannelMode`, `AudioBitDepth`, `AudioConversionOptions`, `AudioFileInspection`, and `AudioBatchConversionRequest` (strict TypeScript, zero `any`), and extend `JobErrorCode` in `src/lib/types/conversion.ts` with the 5 new audio error codes.
  - Create `src/lib/formats/audio-helpers.ts` providing format lookup helpers plus `formatAudioDuration(durationMs)` (`0:08`, `03:42`, `1:14:05`), `formatSampleRate(sampleRateHz)` (`44.1 kHz`, `48 kHz`), `formatChannels(channels)` (`Mono`, `Stereo`, `5.1ch`), and combined row metadata summary (`03:42 · 44.1 kHz · Stereo · 8.4 MB`).
  - Add `src/lib/ipc/audio-capabilities.ts` (`loadAudioConversionMatrix` calling `get_audio_conversion_matrix` in Tauri, with an accurate 12-format / 88-pair preview fallback matrix gated strictly behind `!isTauri()`) and `src/lib/ipc/audio-conversion.ts` (`inspectAudioFiles`, `startAudioBatchConversion`).
  - Extend `src/lib/platform/bridge.ts` (`PlatformBridge`) with `PickedAudioDescriptor`, `AudioFileDropEvent`, `pickAudioFiles(allowedExtensions)`, and `subscribeAudioFileDrop(handler)` calling `inspectAudioFiles` natively and sharing the existing browser input/drop helpers—keeping all `@tauri-apps/*` imports strictly inside `bridge.ts`.
- [x] **3-Tab Sidebar Activation & Mounted Queue Isolation (`src/components/layout/AppSidebar.tsx`, `src/App.tsx`):**
  - Set `{ id: "audio", label: "Audio", icon: Music, available: true }` in `AppSidebar.tsx` (`Documents`, `Images`, and `Audio` active; only `Video` remains `available: false` with `"Soon"`).
  - Mount `<AudioPage isActive={activeCategory === "audio"} />` alongside `<DocumentsPage />` and `<ImagesPage />` inside `src/App.tsx` (using `hidden`, `aria-hidden`, and `className="hidden"` when inactive) so switching across any of the 3 tabs mid-conversion preserves queued rows and active IPC channels without unmounting.
- [x] **Build the Audio Converter Feature Module (`src/features/audio/`):**
  - `use-audio-queue.ts`: Manages queued audio items (including `durationMs`, `sampleRateHz`, `channels`, `bitrateKbps`, `sourceFormat`, `sourceRole`, `targetFormat`, status, live stage/progress, output info, error state), shared batch `AudioBatchOptionsState` (`bitrateKbps: 192`, `sampleRateHz: "original"`, `channels: "auto"`, `bitDepth: "bit16"`, `stripMetadata: true`), `"Set all to"` bulk target selector, active `jobId` tracking to ignore stale events after cancel/retry, and scoped `cancelJobs(ownActiveIds)` on `cancelAll`, `clearQueue`, and unmount.
  - `AudioOptionsPanel.tsx`: Clean, restrained collapsible inline settings bar (`border-b bg-muted/15`, respecting `AGENTS.md` UI rules—no nested rounded containers, no decorative gradients, `min-h-11` mobile touch targets, `aria-expanded` summary header like `192 kbps · Original Hz · Auto ch · Strip tags`):
    - **Bitrate** `Select` (`64 kbps · Voice`, `128 kbps · Standard`, `192 kbps · High`, `256 kbps · Studio`, `320 kbps · Max` — active when `hasLossyTarget`, subtly noting `MP3, M4A, AAC, OGG, OPUS` when only lossless targets are selected).
    - **Sample rate** `Select` (`Original`, `48 kHz`, `44.1 kHz`, `24 kHz`, `16 kHz`).
    - **Channels** segmented group or `Select` (`Original`, `Stereo`, `Mono`).
    - **Bit depth** segmented group (`16-bit`, `24-bit`, `32-bit Float` — conditionally rendered when `hasLosslessDepthTarget` is `true` for `WAV`, `FLAC`, or `AIFF`).
    - **Privacy** switch (`Strip ID3 & metadata tags`, active by default).
  - `AudioQueueFileRow.tsx`: Displays filename, source format badge (`Two-Way` solid vs `MP4 Extract` / `MOV Extract` / `MKV Extract` / `WEBM Extract` dashed), **`03:42 · 44.1 kHz · Stereo · 8.4 MB`** metadata summary, `"Convert to"` `Select<AudioFormat>`, progress bar, inline `role="alert"` errors, and `Cancel` / `Show in Folder` / `Remove` actions.
  - `AudioConversionWorkspace.tsx` (gating `subscribeAudioFileDrop` strictly on `isActive`), `AudioFormatCatalog.tsx` (`12 listed` tap-to-inspect badges + 5 `Common Conversion Types`), and `AudioPage.tsx` (`Audio Converter` heading + `"Transcode audio, adjust bitrate and sample rate, or extract audio tracks locally on your device."` subtitle).

### Verification & Exit Criteria
- `npm run typecheck` (`tsc --noEmit`) and `npm run build` succeed with zero errors and zero `any` types.
- `cargo test --workspace` and `cargo check --package toolkit-core --target aarch64-linux-android` remain green.
- Visual & interaction verification (in browser preview / `tauri dev`):
  - Sidebar switches smoothly across `Documents`, `Images`, and `Audio` (and mobile `Sheet` drawer `< 768px` works cleanly down to `360px` width with `min-h-11` touch targets and zero horizontal overflow).
  - Switching across all 3 tabs preserves independent queues; drag-and-drop only enqueues files into the currently visible tab; `Cancel all` in `Audio` never cancels `Documents` or `Images`.
  - `AudioFormatCatalog` displays all 12 formats (`8` solid two-way, `4` dashed `Extract` input-only) and 5 common conversion pairs; `"Convert to"` dropdowns never show `MP4`, `MOV`, `MKV`, `WEBM`, or identity `X → X`.

---

## Phase 7 — End-to-End Stress Hardening, Panic Audit, `README.md` Update & `v0.3.0` Production Windows Build

> **Session Prompt:** *"Read `AGENTS.md`, `docs/VISION.md`, `docs/ARCHITECTURE.md`, and `docs/AUDIO_IMPLEMENTATION_PLAN.md`, then implement Phase 7."*

### Objective
Audit all audio sniffing, demuxing, DSP, and codec code for panics, add the end-to-end stress & fuzz hardening test suite, bump the workspace version to **`v0.3.0`**, update `README.md` and bundle metadata for Document + Image + Audio conversion, verify all CI guardrails, and build the production LTO Windows `.exe` and NSIS installer with `SHA256SUMS.txt`.

### Implementation Tasks
- [x] **Panic Audit & End-to-End Stress Hardening Suite (`crates/toolkit-core/tests/audio_stress_hardening.rs`):**
  - Audit every file under `crates/toolkit-core/src/formats/audio.rs` and `crates/toolkit-core/src/engines/audio/` to confirm **zero** non-test `unwrap()`, `expect()`, `panic!()`, or unchecked slice indexing on untrusted input bytes.
  - Add cross-cutting stress & regression tests covering:
    - **Misnamed real-world files:** WhatsApp/Telegram `.opus` voice note saved as `voice.ogg`, ID3v2-prefixed `.flac` saved as `track.mp3`, `.m4a` audio saved as `clip.mp4` vs video `.mp4` saved as `clip.m4a`, `.webm` saved as `recording.mkv`, and UTF-16 BOM text saved as `fake.mp3` (cleanly rejected).
    - **Bounded streaming memory & multi-minute audio:** Synthesize/stream a multi-minute stereo `48 kHz` waveform through resampling + lossy/lossless conversion, verifying clean output and zero temp-file leaks.
    - **Parallel output collision & input preservation:** Simultaneous `lecture.mp4` + `lecture.wav` + pre-existing sentinel `lecture.mp3` in the same destination folder produce `lecture (1).mp3` and `lecture (2).mp3` without touching `lecture.mp3` or original inputs, leaving zero `.localconvert-*.tmp` or staging directories behind.
    - **Live `JobScheduler` mid-flight cancellation:** Cancel active multi-second `WAV → OPUS`, `FLAC → MP3`, and `MP4 → M4A` jobs mid-conversion, confirming rapid cooperative termination and complete `TempJobDir` cleanup.
    - **Truncated & corrupted byte resilience:** Feed 0-byte, 4-byte, half-header, and mutated-payload inputs across all 12 audio/video formats (`MP3`, `WAV`, `FLAC`, `M4A`, `AAC`, `OGG`, `OPUS`, `AIFF`, `MP4`, `MOV`, `MKV`, `WEBM`), asserting clean `MalformedAudio` / `NoAudioTrack` / `UnsupportedAudioFormat` errors with zero panics.
- [x] **Bump Workspace Version & Metadata to `0.3.0`:**
  - Update version from `0.2.0` to `0.3.0` in root `Cargo.toml`, `package.json`, and `src-tauri/tauri.conf.json` (syncing `Cargo.lock` via `cargo check`).
  - Update package/bundle descriptions in `crates/toolkit-core/Cargo.toml`, `src-tauri/Cargo.toml`, and `src-tauri/tauri.conf.json` (`shortDescription` and `longDescription`) to cover **Document, Image, and Audio** conversion.
- [x] **Update Public `README.md` & Verify CI Guardrails:**
  - Update `README.md` for LocalConvert `v0.3.0` (**100% offline, native local document, image, and audio converter**):
    - Update release installer filename references to `LocalConvert_0.3.0_x64-setup.exe`.
    - Add a **Supported Audio Formats (v0.3 — 12 Formats, 88 Conversion Pairs)** section documenting the 8 Core Two-Way formats (`MP3`, `WAV`, `FLAC`, `M4A`, `AAC`, `OGG`, `OPUS`, `AIFF`), the 4 Input-Only Audio-Extraction formats (`MP4`, `MOV`, `MKV`, `WEBM`), and built-in offline options (bitrate `64–320 kbps`, `rubato` sample-rate conversion, mono/stereo/surround mixing, `16`/`24`/`32-bit float` lossless depth, and default ID3/metadata tag stripping).
  - Run the exact Python validation checks from `.github/workflows/ci.yml` (`pr-guardrails`: version alignment across all 3 manifests, offline capabilities/CSP intact, permissive licenses in `cargo metadata`, and zero `tauri`/`winapi`/`windows-sys` in `cargo tree -p toolkit-core --target aarch64-linux-android`).
- [x] **Production Windows Release Build & Checksums *(Hold Git Commit/Tag/Push for User Approval)*:**
  - Run `npm run tauri build` to compile the fat-LTO standalone `target/release/localconvert.exe` and NSIS `LocalConvert_0.3.0_x64-setup.exe` (note: if running inside an offline sandbox where cached NSIS bundling fails DNS lookup, run `npx tauri bundle --bundles nsis` outside the sandbox after compiling `localconvert.exe` inside the sandbox).
  - Generate `SHA256SUMS.txt` for `LocalConvert_0.3.0_x64-setup.exe` and `localconvert.exe` and record exact byte sizes and SHA-256 digests in `docs/ARCHITECTURE.md` (Section 7 — Living Agent Log).
  - **Git Safety (`AGENTS.md`):** Do **not** commit, tag `v0.3.0`, push, or run `gh release create` unless explicitly requested by the user.

### Verification & Exit Criteria
- `npm run typecheck` and `npm run build` succeed with zero warnings/errors.
- `cargo test --workspace` and `cargo clippy --workspace --all-targets` pass 100% of Document, Image, and Audio tests with zero warnings.
- `cargo check --package toolkit-core --target aarch64-linux-android` and `cargo clippy --package toolkit-core --target aarch64-linux-android` pass with zero warnings/errors.
- All `.github/workflows/ci.yml` `pr-guardrails` checks (version sync, offline CSP/capabilities, permissive licenses, and `toolkit-core` purity) pass.
- Production `localconvert.exe` and `LocalConvert_0.3.0_x64-setup.exe` build cleanly with `SHA256SUMS.txt` generated.
- All 7 phases in `docs/AUDIO_IMPLEMENTATION_PLAN.md` are marked `[x] Completed`, and final binary sizing / packaging notes are recorded in `docs/ARCHITECTURE.md`.
