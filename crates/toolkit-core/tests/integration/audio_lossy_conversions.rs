use std::f64::consts::PI;
use std::fs;
use std::io::Cursor;

use toolkit_core::engines::audio::{
    AudioChannelMode, AudioConversionContext, AudioConversionOptions, AudioConverterRegistry,
    AudioDecoder, AudioSafetyLimits, AudioTags,
};
use toolkit_core::engines::CancellationToken;
use toolkit_core::error::ToolkitError;
use toolkit_core::formats::{detect_audio_format_from_bytes, probe_audio_header, AudioFormat};
use toolkit_core::io::TempJobDir;

fn build_wav_i16(
    sample_rate: u32,
    channels: u16,
    samples: &[i16],
    list_info: Option<&[u8]>,
) -> Vec<u8> {
    let data_len = (samples.len() * 2) as u32;
    let byte_rate = sample_rate * channels as u32 * 2;
    let block_align = channels * 2;
    let mut body = Vec::new();
    body.extend_from_slice(b"WAVE");
    body.extend_from_slice(b"fmt ");
    body.extend_from_slice(&16u32.to_le_bytes());
    body.extend_from_slice(&1u16.to_le_bytes());
    body.extend_from_slice(&channels.to_le_bytes());
    body.extend_from_slice(&sample_rate.to_le_bytes());
    body.extend_from_slice(&byte_rate.to_le_bytes());
    body.extend_from_slice(&block_align.to_le_bytes());
    body.extend_from_slice(&16u16.to_le_bytes());
    if let Some(info) = list_info {
        body.extend_from_slice(info);
    }
    body.extend_from_slice(b"data");
    body.extend_from_slice(&data_len.to_le_bytes());
    for &s in samples {
        body.extend_from_slice(&s.to_le_bytes());
    }
    if data_len & 1 == 1 {
        body.push(0);
    }
    let mut out = Vec::with_capacity(8 + body.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    out
}

fn build_list_info(entries: &[(&[u8; 4], &str)]) -> Vec<u8> {
    let mut payload = b"INFO".to_vec();
    for &(id, value) in entries {
        let bytes = value.as_bytes();
        let len = bytes.len() + 1;
        payload.extend_from_slice(id);
        payload.extend_from_slice(&(len as u32).to_le_bytes());
        payload.extend_from_slice(bytes);
        payload.push(0);
        if len & 1 == 1 {
            payload.push(0);
        }
    }
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(b"LIST");
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&payload);
    out
}

fn sine_i16(frames: usize, sample_rate: u32, freq_hz: f64, channels: u16) -> Vec<i16> {
    let mut out = Vec::with_capacity(frames * channels as usize);
    for i in 0..frames {
        let t = i as f64 / sample_rate as f64;
        for ch in 0..channels {
            let phase = (ch as f64) * 0.35;
            let val = ((2.0 * PI * freq_hz * t + phase).sin() * 18_000.0).round() as i16;
            out.push(val);
        }
    }
    out
}

fn broadband_i16(frames: usize, sample_rate: u32, channels: u16) -> Vec<i16> {
    // Rich multi-harmonic + deterministic PRNG signal so lossy rate control scales strongly.
    let mut seed: u64 = 0x1234_5678_9ABC_DEF0;
    let mut next_noise = || -> f64 {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (((seed >> 33) as f64) / (u32::MAX as f64 / 2.0)) - 1.0
    };
    let mut out = Vec::with_capacity(frames * channels as usize);
    for i in 0..frames {
        let t = i as f64 / sample_rate as f64;
        for ch in 0..channels {
            let detune = if ch == 0 { 1.0 } else { 1.015 };
            let tone = 0.25 * (2.0 * PI * 220.0 * detune * t).sin()
                + 0.20 * (2.0 * PI * 660.0 * detune * t).sin()
                + 0.15 * (2.0 * PI * 1_980.0 * detune * t).sin()
                + 0.12 * (2.0 * PI * 4_400.0 * detune * t).sin()
                + 0.10 * (2.0 * PI * 8_200.0 * detune * t).sin()
                + 0.18 * next_noise();
            let clamped = (tone * 24_000.0).clamp(-32_767.0, 32_767.0).round() as i16;
            out.push(clamped);
        }
    }
    out
}

fn convert_bytes(
    registry: &AudioConverterRegistry,
    source: AudioFormat,
    target: AudioFormat,
    input_bytes: &[u8],
    options: &AudioConversionOptions,
) -> Vec<u8> {
    let limits = AudioSafetyLimits::desktop();
    let cancel = CancellationToken::new();
    let staging = TempJobDir::new("audio-lossy-test").expect("staging dir");
    let ctx = AudioConversionContext {
        options,
        limits: &limits,
        cancel: &cancel,
        staging_dir: &staging,
    };
    let mut output = Vec::new();
    registry
        .convert(
            source,
            target,
            Box::new(Cursor::new(input_bytes.to_vec())),
            &mut output,
            &ctx,
        )
        .unwrap_or_else(|err| panic!("failed {source} -> {target}: {err}"));
    output
}

fn decode_all_f32(format: AudioFormat, bytes: &[u8], strip_metadata: bool) -> (Vec<f32>, u32, u8, AudioTags) {
    let options = AudioConversionOptions {
        strip_metadata,
        ..AudioConversionOptions::default()
    };
    let limits = AudioSafetyLimits::desktop();
    let cancel = CancellationToken::new();
    let staging = TempJobDir::new("audio-lossy-decode").expect("staging dir");
    let ctx = AudioConversionContext {
        options: &options,
        limits: &limits,
        cancel: &cancel,
        staging_dir: &staging,
    };
    let decoder: Box<dyn AudioDecoder> = match format {
        AudioFormat::Wav => Box::new(toolkit_core::engines::audio::wav::WavDecoder),
        AudioFormat::Aiff => Box::new(toolkit_core::engines::audio::aiff::AiffDecoder),
        AudioFormat::Flac => Box::new(toolkit_core::engines::audio::flac::FlacDecoder),
        AudioFormat::Mp3 => Box::new(toolkit_core::engines::audio::mp3::Mp3Decoder),
        AudioFormat::Ogg => Box::new(toolkit_core::engines::audio::ogg_vorbis::OggVorbisDecoder),
        AudioFormat::Opus => Box::new(toolkit_core::engines::audio::opus::OpusDecoder),
        AudioFormat::Aac => Box::new(toolkit_core::engines::audio::aac_m4a::AacDecoder),
        AudioFormat::M4a => Box::new(toolkit_core::engines::audio::aac_m4a::M4aDecoder),
        other => panic!("unexpected core format {other}"),
    };
    let mut stream = decoder
        .open(Box::new(Cursor::new(bytes.to_vec())), &ctx)
        .unwrap_or_else(|err| panic!("open {format} failed: {err}"));
    let info = *stream.stream_info();
    let tags = stream.tags().clone();
    let mut samples = Vec::new();
    while let Some(chunk) = stream
        .next_chunk(&ctx)
        .unwrap_or_else(|err| panic!("next_chunk {format} failed: {err}"))
    {
        samples.extend_from_slice(chunk.interleaved());
    }
    (samples, info.sample_rate_hz, info.channels, tags)
}

fn rms_energy(samples: &[f32]) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum_sq: f64 = samples.iter().map(|&s| (s as f64) * (s as f64)).sum();
    (sum_sq / samples.len() as f64).sqrt()
}

fn goertzel_power(samples: &[f32], sample_rate: f64, freq_hz: f64) -> f64 {
    let n = samples.len();
    let k = (0.5 + (n as f64 * freq_hz) / sample_rate).floor();
    let omega = (2.0 * PI * k) / n as f64;
    let coeff = 2.0 * omega.cos();
    let mut q1 = 0.0f64;
    let mut q2 = 0.0f64;
    for &s in samples {
        let q0 = coeff * q1 - q2 + s as f64;
        q2 = q1;
        q1 = q0;
    }
    q1 * q1 + q2 * q2 - q1 * q2 * coeff
}

fn parse_top_level_isobmff_boxes(bytes: &[u8]) -> Vec<[u8; 4]> {
    let mut out = Vec::new();
    let mut offset = 0usize;
    while offset + 8 <= bytes.len() {
        let size32 = u32::from_be_bytes([
            bytes[offset],
            bytes[offset + 1],
            bytes[offset + 2],
            bytes[offset + 3],
        ]) as usize;
        let box_type = [
            bytes[offset + 4],
            bytes[offset + 5],
            bytes[offset + 6],
            bytes[offset + 7],
        ];
        out.push(box_type);
        let box_len = if size32 == 1 && offset + 16 <= bytes.len() {
            u64::from_be_bytes([
                bytes[offset + 8],
                bytes[offset + 9],
                bytes[offset + 10],
                bytes[offset + 11],
                bytes[offset + 12],
                bytes[offset + 13],
                bytes[offset + 14],
                bytes[offset + 15],
            ]) as usize
        } else if size32 == 0 {
            break;
        } else {
            size32
        };
        if box_len < 8 || offset.saturating_add(box_len) > bytes.len() {
            break;
        }
        offset += box_len;
    }
    out
}

#[test]
fn core_matrix_all_56_pairwise_conversions_decode_cleanly_within_tolerance() {
    let registry = AudioConverterRegistry::with_builtin_engines();

    for src in AudioFormat::CORE_TWO_WAY {
        for dst in AudioFormat::CORE_TWO_WAY {
            if src == dst {
                assert!(!registry.can_convert(src, dst));
            } else {
                assert!(registry.can_convert(src, dst), "missing pair {src} -> {dst}");
            }
        }
        for video in AudioFormat::INPUT_ONLY {
            assert!(!registry.can_convert(src, video));
        }
    }

    let pcm = sine_i16(48_000, 48_000, 440.0, 2); // exactly 1.0 s stereo 48 kHz
    let wav_seed = build_wav_i16(48_000, 2, &pcm, None);
    let opts = AudioConversionOptions::default();

    let mut seeds = Vec::with_capacity(AudioFormat::CORE_TWO_WAY.len());
    for src in AudioFormat::CORE_TWO_WAY {
        let bytes = if src == AudioFormat::Wav {
            wav_seed.clone()
        } else {
            convert_bytes(&registry, AudioFormat::Wav, src, &wav_seed, &opts)
        };
        assert_eq!(
            detect_audio_format_from_bytes(&bytes, None),
            Some(src),
            "seed sniff mismatch for {src}"
        );
        seeds.push((src, bytes));
    }

    let mut tested_pairs = 0usize;
    for (src, src_bytes) in &seeds {
        for dst in AudioFormat::CORE_TWO_WAY {
            if *src == dst {
                continue;
            }
            let out = convert_bytes(&registry, *src, dst, src_bytes, &opts);
            assert_eq!(
                detect_audio_format_from_bytes(&out, None),
                Some(dst),
                "output sniff mismatch for {src} -> {dst}"
            );
            let probed = probe_audio_header(&mut Cursor::new(&out), None)
                .unwrap_or_else(|| panic!("probe failed for {src} -> {dst}"));
            assert!(probed.has_audio_track, "missing audio track for {src} -> {dst}");
            assert!(probed.sample_rate_hz.is_some(), "missing sample rate for {src} -> {dst}");
            assert_eq!(probed.channels, Some(2), "channel mismatch in probe for {src} -> {dst}");

            let (samples, sr, ch, _) = decode_all_f32(dst, &out, true);
            assert_eq!(ch, 2, "decoded channel mismatch for {src} -> {dst}");
            assert!(sr >= 8_000, "unexpected decoded rate {sr} for {src} -> {dst}");
            assert!(
                samples.iter().all(|s| s.is_finite()),
                "non-finite sample for {src} -> {dst}"
            );
            let rms = rms_energy(&samples);
            assert!(
                rms > 0.05,
                "nearly silent output (rms={rms:.4}) for {src} -> {dst}"
            );
            let frames = samples.len() / (ch as usize);
            let duration_ms = (frames as f64 * 1_000.0) / (sr as f64);
            // Allow wider tolerance only when raw ADTS AAC (which has no edit list) is involved.
            let tolerance_ms = if *src == AudioFormat::Aac || dst == AudioFormat::Aac {
                120.0
            } else {
                60.0
            };
            assert!(
                (duration_ms - 1_000.0).abs() <= tolerance_ms,
                "duration {duration_ms:.2} ms out of ±{tolerance_ms} ms tolerance for {src} -> {dst}"
            );
            tested_pairs += 1;
        }
    }
    assert_eq!(tested_pairs, 56);
}

#[test]
fn lossy_bitrate_scaling_increases_file_size_significantly() {
    let registry = AudioConverterRegistry::with_builtin_engines();
    let pcm = broadband_i16(96_000, 48_000, 2); // 2.0 s broadband stereo
    let wav = build_wav_i16(48_000, 2, &pcm, None);

    let cases: &[(AudioFormat, u16, u16)] = &[
        (AudioFormat::Mp3, 64, 320),
        (AudioFormat::M4a, 64, 320),
        (AudioFormat::Aac, 64, 320),
        (AudioFormat::Ogg, 64, 320),
        (AudioFormat::Opus, 64, 256),
    ];

    for &(target, low_kbps, high_kbps) in cases {
        let low = convert_bytes(
            &registry,
            AudioFormat::Wav,
            target,
            &wav,
            &AudioConversionOptions::default().with_bitrate_kbps(low_kbps),
        );
        let high = convert_bytes(
            &registry,
            AudioFormat::Wav,
            target,
            &wav,
            &AudioConversionOptions::default().with_bitrate_kbps(high_kbps),
        );
        assert!(
            high.len() > low.len() * 2,
            "expected {target} {high_kbps} kbps ({} B) > 2x {low_kbps} kbps ({} B)",
            high.len(),
            low.len()
        );
    }
}

#[test]
fn non_48khz_wav_to_opus_roundtrip_sets_opus_head_and_preserves_tone() {
    let registry = AudioConverterRegistry::with_builtin_engines();
    let pcm = sine_i16(44_100, 44_100, 440.0, 2); // exactly 1.0 s stereo 44.1 kHz
    let wav = build_wav_i16(44_100, 2, &pcm, None);

    let opus_opts = AudioConversionOptions::default().with_bitrate_kbps(128);
    let opus = convert_bytes(&registry, AudioFormat::Wav, AudioFormat::Opus, &wav, &opus_opts);
    assert_eq!(detect_audio_format_from_bytes(&opus, None), Some(AudioFormat::Opus));

    // Verify RFC 7845 OpusHead records input_sample_rate == 44_100 and non-zero pre_skip.
    let seg_count = opus[26] as usize;
    let head = &opus[27 + seg_count..];
    assert_eq!(&head[0..8], b"OpusHead");
    let pre_skip = u16::from_le_bytes([head[10], head[11]]);
    let input_sr = u32::from_le_bytes([head[12], head[13], head[14], head[15]]);
    assert!(pre_skip > 0, "OpusHead pre_skip must be positive");
    assert_eq!(input_sr, 44_100, "OpusHead must preserve original 44.1 kHz input rate");

    let probed = probe_audio_header(&mut Cursor::new(&opus), None).expect("probe opus");
    assert_eq!(probed.sample_rate_hz, Some(48_000));
    assert_eq!(probed.channels, Some(2));
    let probed_dur = probed.duration_ms.expect("opus duration");
    assert!(
        (probed_dur as i64 - 1_000).abs() <= 5,
        "expected probed opus duration ~1000 ms, got {probed_dur} ms"
    );

    let wav_back = convert_bytes(
        &registry,
        AudioFormat::Opus,
        AudioFormat::Wav,
        &opus,
        &AudioConversionOptions::default(),
    );
    let (decoded, sr, ch, _) = decode_all_f32(AudioFormat::Wav, &wav_back, true);
    assert_eq!((sr, ch), (48_000, 2));
    let frames = decoded.len() / 2;
    let dur_ms = (frames as f64 * 1_000.0) / 48_000.0;
    assert!(
        (dur_ms - 1_000.0).abs() <= 5.0,
        "expected decoded roundtrip duration ~1000 ms, got {dur_ms:.2} ms"
    );

    // Check left-channel interior window retains dominant 440 Hz peak.
    let left: Vec<f32> = decoded.iter().copied().step_by(2).collect();
    let interior = &left[4_800..(left.len() - 4_800)];
    let p_440 = goertzel_power(interior, 48_000.0, 440.0);
    let p_1000 = goertzel_power(interior, 48_000.0, 1_000.0);
    assert!(p_440 > p_1000 * 500.0, "440 Hz fundamental weak after Opus roundtrip");
}

#[test]
fn fast_start_m4a_layout_and_metadata_privacy_across_lossy_codecs() {
    let registry = AudioConverterRegistry::with_builtin_engines();
    let pcm = sine_i16(24_000, 48_000, 440.0, 2); // 0.5 s
    let info = build_list_info(&[
        (b"INAM", "Confidential Track"),
        (b"IART", "Private Speaker"),
        (b"IPRD", "Internal Memo"),
        (b"ICRD", "2026"),
        (b"IPRT", "7"),
        (b"IGNR", "Voice"),
    ]);
    let wav = build_wav_i16(48_000, 2, &pcm, Some(&info));

    let strip_opts = AudioConversionOptions::default();
    let keep_opts = AudioConversionOptions {
        strip_metadata: false,
        ..AudioConversionOptions::default()
    };

    // Fast-start M4A structure check (stripped).
    let m4a_stripped = convert_bytes(&registry, AudioFormat::Wav, AudioFormat::M4a, &wav, &strip_opts);
    let top_boxes = parse_top_level_isobmff_boxes(&m4a_stripped);
    assert_eq!(top_boxes, vec![*b"ftyp", *b"moov", *b"mdat"]);
    assert_eq!(&m4a_stripped[8..12], b"M4A ");
    for forbidden in [b"udta", b"ilst", b"apID", b"ownr"] {
        assert!(
            !m4a_stripped.windows(4).any(|w| w == forbidden),
            "stripped M4A must not contain atom {:?}",
            String::from_utf8_lossy(forbidden)
        );
    }

    // Verify strip_metadata=true removes all tags, and strip_metadata=false preserves safe tags.
    for target in [
        AudioFormat::M4a,
        AudioFormat::Mp3,
        AudioFormat::Ogg,
        AudioFormat::Opus,
        AudioFormat::Aac,
    ] {
        let stripped = convert_bytes(&registry, AudioFormat::Wav, target, &wav, &strip_opts);
        let (_, _, _, s_tags) = decode_all_f32(target, &stripped, false);
        assert!(s_tags.is_empty(), "stripped {target} retained tags: {s_tags:?}");
        let raw = String::from_utf8_lossy(&stripped);
        assert!(
            !raw.contains("Confidential Track") && !raw.contains("Private Speaker"),
            "stripped {target} leaked raw tag substring"
        );

        let kept = convert_bytes(&registry, AudioFormat::Wav, target, &wav, &keep_opts);
        let (_, _, _, k_tags) = decode_all_f32(target, &kept, false);
        assert_eq!(k_tags.title.as_deref(), Some("Confidential Track"), "{target} title");
        assert_eq!(k_tags.artist.as_deref(), Some("Private Speaker"), "{target} artist");
        assert_eq!(k_tags.album.as_deref(), Some("Internal Memo"), "{target} album");
        assert_eq!(k_tags.year.as_deref(), Some("2026"), "{target} year");
        assert_eq!(k_tags.track_number.as_deref(), Some("7"), "{target} track");
        assert_eq!(k_tags.genre.as_deref(), Some("Voice"), "{target} genre");
    }
}

#[test]
fn misnamed_ogg_opus_rescues_cleanly_to_wav_and_mp3() {
    let registry = AudioConverterRegistry::with_builtin_engines();
    let pcm = sine_i16(24_000, 48_000, 440.0, 2);
    let wav = build_wav_i16(48_000, 2, &pcm, None);
    let opus_bytes = convert_bytes(
        &registry,
        AudioFormat::Wav,
        AudioFormat::Opus,
        &wav,
        &AudioConversionOptions::default(),
    );

    // Feed Ogg Opus payload as AudioFormat::Ogg.
    let wav_out = convert_bytes(
        &registry,
        AudioFormat::Ogg,
        AudioFormat::Wav,
        &opus_bytes,
        &AudioConversionOptions::default(),
    );
    let (dec_wav, sr, ch, _) = decode_all_f32(AudioFormat::Wav, &wav_out, true);
    assert_eq!((sr, ch), (48_000, 2));
    assert!(rms_energy(&dec_wav) > 0.1);
    let dur_ms = (dec_wav.len() as f64 / 2.0 * 1_000.0) / 48_000.0;
    assert!((dur_ms - 500.0).abs() <= 5.0);

    let mp3_out = convert_bytes(
        &registry,
        AudioFormat::Ogg,
        AudioFormat::Mp3,
        &opus_bytes,
        &AudioConversionOptions::default(),
    );
    assert_eq!(detect_audio_format_from_bytes(&mp3_out, None), Some(AudioFormat::Mp3));
    let (dec_mp3, _, mp3_ch, _) = decode_all_f32(AudioFormat::Mp3, &mp3_out, true);
    assert_eq!(mp3_ch, 2);
    assert!(rms_energy(&dec_mp3) > 0.1);
}

#[test]
fn codec_negotiation_surround_downmix_cancellation_and_corrupt_inputs() {
    let registry = AudioConverterRegistry::with_builtin_engines();

    // 96 kHz stereo WAV -> MP3 snaps cleanly to 48 kHz.
    let pcm_96k = sine_i16(48_000, 96_000, 440.0, 2);
    let wav_96k = build_wav_i16(96_000, 2, &pcm_96k, None);
    let mp3_from_96 = convert_bytes(
        &registry,
        AudioFormat::Wav,
        AudioFormat::Mp3,
        &wav_96k,
        &AudioConversionOptions::default(),
    );
    let probed_mp3 = probe_audio_header(&mut Cursor::new(&mp3_from_96), None).expect("probe mp3");
    assert_eq!(probed_mp3.sample_rate_hz, Some(48_000));

    // 16 kHz mono WAV -> MP3 / AAC / M4A (MPEG-2 / low-rate ISO AAC bitrate clamping).
    let pcm_16k = sine_i16(16_000, 16_000, 440.0, 1);
    let wav_16k = build_wav_i16(16_000, 1, &pcm_16k, None);
    for target in [AudioFormat::Mp3, AudioFormat::Aac, AudioFormat::M4a] {
        let out = convert_bytes(
            &registry,
            AudioFormat::Wav,
            target,
            &wav_16k,
            &AudioConversionOptions::default().with_bitrate_kbps(320),
        );
        let (samples, sr, ch, _) = decode_all_f32(target, &out, true);
        assert_eq!((sr, ch), (16_000, 1), "negotiated 16k mono mismatch for {target}");
        assert!(rms_energy(&samples) > 0.1);
    }

    // 6-channel 5.1 WAV -> all 5 lossy codecs auto-downmixes to stereo cleanly.
    let mut surround = Vec::with_capacity(12_000 * 6);
    for i in 0..12_000 {
        let base = ((2.0 * PI * 440.0 * (i as f64) / 48_000.0).sin() * 20_000.0) as i16;
        surround.extend_from_slice(&[base, base / 2, base / 2, 16_000, base / 3, base / 4]);
    }
    let wav_51 = build_wav_i16(48_000, 6, &surround, None);
    let auto_opts = AudioConversionOptions {
        channels: AudioChannelMode::Auto,
        ..AudioConversionOptions::default()
    };
    for target in [
        AudioFormat::Mp3,
        AudioFormat::Ogg,
        AudioFormat::Opus,
        AudioFormat::Aac,
        AudioFormat::M4a,
    ] {
        let out = convert_bytes(&registry, AudioFormat::Wav, target, &wav_51, &auto_opts);
        let (samples, _, ch, _) = decode_all_f32(target, &out, true);
        assert_eq!(ch, 2, "5.1 -> {target} must fold to stereo");
        assert!(rms_energy(&samples) > 0.05);
    }

    // Mid-stream cancellation returns Canceled and leaves TempJobDir clean.
    let long_pcm = sine_i16(48_000 * 2, 48_000, 440.0, 2);
    let long_wav = build_wav_i16(48_000, 2, &long_pcm, None);
    for target in [AudioFormat::Mp3, AudioFormat::M4a, AudioFormat::Opus] {
        let cancel = CancellationToken::new();
        let staging = TempJobDir::new("audio-lossy-cancel").expect("staging dir");
        let staging_path = staging.path().to_path_buf();
        let limits = AudioSafetyLimits::desktop();
        let ctx = AudioConversionContext {
            options: &auto_opts,
            limits: &limits,
            cancel: &cancel,
            staging_dir: &staging,
        };
        let mut out = Vec::new();
        let err = registry
            .convert_with_progress(
                AudioFormat::Wav,
                target,
                Box::new(Cursor::new(long_wav.clone())),
                &mut out,
                &ctx,
                |pct, _| {
                    if pct >= 25 {
                        cancel.cancel();
                    }
                },
            )
            .expect_err("canceled conversion must fail");
        assert!(matches!(err, ToolkitError::Canceled), "expected Canceled for {target}, got {err:?}");
        assert!(out.is_empty());
        assert_eq!(
            fs::read_dir(&staging_path).expect("read staging").count(),
            0,
            "staging dir must be empty after cancel for {target}"
        );
    }

    // Corrupt / truncated inputs fail gracefully without panicking.
    let corrupt_cases: &[(AudioFormat, &[u8])] = &[
        (AudioFormat::Mp3, b""),
        (AudioFormat::Mp3, b"not an mp3"),
        (AudioFormat::Ogg, b"OggS\x00\x02\x00\x00"),
        (AudioFormat::Opus, b"OggS\x00\x02\x00\x00\x00\x00\x00\x00\x00\x00\x01\x02\x03\x04\x00\x00\x00\x00\x00\x00\x00\x00\x01\x08OpusHead"),
        (AudioFormat::Aac, b"\xFF\xF1\x50\x80"),
        (AudioFormat::M4a, b"\x00\x00\x00\x14ftypM4A \x00\x00\x00\x00M4A "),
    ];
    for &(src, bytes) in corrupt_cases {
        let cancel = CancellationToken::new();
        let staging = TempJobDir::new("audio-lossy-corrupt").expect("staging dir");
        let limits = AudioSafetyLimits::desktop();
        let ctx = AudioConversionContext {
            options: &auto_opts,
            limits: &limits,
            cancel: &cancel,
            staging_dir: &staging,
        };
        let mut out = Vec::new();
        let err = registry
            .convert(
                src,
                AudioFormat::Wav,
                Box::new(Cursor::new(bytes.to_vec())),
                &mut out,
                &ctx,
            )
            .expect_err("corrupt input must return error");
        assert!(
            matches!(
                err,
                ToolkitError::MalformedAudio { .. } | ToolkitError::UnsupportedAudioCodec { .. }
            ),
            "unexpected error for corrupt {src}: {err:?}"
        );
    }
}
