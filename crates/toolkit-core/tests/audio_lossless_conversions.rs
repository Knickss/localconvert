use std::f64::consts::PI;
use std::fs;
use std::io::Cursor;

use toolkit_core::engines::audio::{
    AudioBitDepth, AudioChannelMode, AudioConversionContext, AudioConversionOptions,
    AudioConverterRegistry, AudioSafetyLimits, AudioTags, AudioTrimRange,
};
use toolkit_core::engines::CancellationToken;
use toolkit_core::error::ToolkitError;
use toolkit_core::formats::{detect_audio_format_from_bytes, probe_audio_header, AudioFormat};
use toolkit_core::io::TempJobDir;

fn encode_f80_be(sample_rate_hz: u32) -> [u8; 10] {
    if sample_rate_hz == 0 {
        return [0u8; 10];
    }
    let lz = sample_rate_hz.leading_zeros();
    let exp = 16_383u16 + (31u16 - lz as u16);
    let mant = (sample_rate_hz as u64) << (32 + lz);
    let mut out = [0u8; 10];
    out[0..2].copy_from_slice(&exp.to_be_bytes());
    out[2..10].copy_from_slice(&mant.to_be_bytes());
    out
}

fn build_wav_i16(sample_rate: u32, channels: u16, samples: &[i16], list_info: Option<&[u8]>, info_after_data: bool) -> Vec<u8> {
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
    if !info_after_data {
        if let Some(info) = list_info {
            body.extend_from_slice(info);
        }
    }
    body.extend_from_slice(b"data");
    body.extend_from_slice(&data_len.to_le_bytes());
    for &s in samples {
        body.extend_from_slice(&s.to_le_bytes());
    }
    if data_len & 1 == 1 {
        body.push(0);
    }
    if info_after_data {
        if let Some(info) = list_info {
            body.extend_from_slice(info);
        }
    }
    let mut out = Vec::with_capacity(8 + body.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    out
}

fn build_wav_i24(sample_rate: u32, channels: u16, samples: &[i32]) -> Vec<u8> {
    let data_len = (samples.len() * 3) as u32;
    let byte_rate = sample_rate * channels as u32 * 3;
    let block_align = channels * 3;
    let mut body = Vec::new();
    body.extend_from_slice(b"WAVE");
    body.extend_from_slice(b"fmt ");
    body.extend_from_slice(&16u32.to_le_bytes());
    body.extend_from_slice(&1u16.to_le_bytes());
    body.extend_from_slice(&channels.to_le_bytes());
    body.extend_from_slice(&sample_rate.to_le_bytes());
    body.extend_from_slice(&byte_rate.to_le_bytes());
    body.extend_from_slice(&block_align.to_le_bytes());
    body.extend_from_slice(&24u16.to_le_bytes());
    body.extend_from_slice(b"data");
    body.extend_from_slice(&data_len.to_le_bytes());
    for &s in samples {
        let clamped = s.clamp(-8_388_608, 8_388_607);
        let le = clamped.to_le_bytes();
        body.extend_from_slice(&le[0..3]);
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

fn build_wav_f32(sample_rate: u32, channels: u16, samples: &[f32]) -> Vec<u8> {
    let data_len = (samples.len() * 4) as u32;
    let byte_rate = sample_rate * channels as u32 * 4;
    let block_align = channels * 4;
    let mut body = Vec::new();
    body.extend_from_slice(b"WAVE");
    body.extend_from_slice(b"fmt ");
    body.extend_from_slice(&16u32.to_le_bytes());
    body.extend_from_slice(&3u16.to_le_bytes()); // IEEE_FLOAT
    body.extend_from_slice(&channels.to_le_bytes());
    body.extend_from_slice(&sample_rate.to_le_bytes());
    body.extend_from_slice(&byte_rate.to_le_bytes());
    body.extend_from_slice(&block_align.to_le_bytes());
    body.extend_from_slice(&32u16.to_le_bytes());
    body.extend_from_slice(b"data");
    body.extend_from_slice(&data_len.to_le_bytes());
    for &s in samples {
        body.extend_from_slice(&s.to_le_bytes());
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

fn build_aifc(
    sample_rate: u32,
    channels: u16,
    sample_bits: u16,
    num_frames: u32,
    compression: &[u8; 4],
    audio_bytes: &[u8],
) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(b"AIFC");
    // COMM: 22 bytes + 1-byte pascal len (0) + 1 pad = 24 bytes
    body.extend_from_slice(b"COMM");
    body.extend_from_slice(&24u32.to_be_bytes());
    body.extend_from_slice(&channels.to_be_bytes());
    body.extend_from_slice(&num_frames.to_be_bytes());
    body.extend_from_slice(&sample_bits.to_be_bytes());
    body.extend_from_slice(&encode_f80_be(sample_rate));
    body.extend_from_slice(compression);
    body.extend_from_slice(&[0, 0]); // empty pascal string + pad

    body.extend_from_slice(b"SSND");
    body.extend_from_slice(&((8 + audio_bytes.len()) as u32).to_be_bytes());
    body.extend_from_slice(&0u32.to_be_bytes());
    body.extend_from_slice(&0u32.to_be_bytes());
    body.extend_from_slice(audio_bytes);
    if audio_bytes.len() & 1 == 1 {
        body.push(0);
    }

    let mut out = Vec::with_capacity(8 + body.len());
    out.extend_from_slice(b"FORM");
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    out.extend_from_slice(&body);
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
    let staging = TempJobDir::new("audio-lossless-test").expect("staging dir");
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

fn decode_all_f32(
    registry: &AudioConverterRegistry,
    format: AudioFormat,
    bytes: &[u8],
    strip_metadata: bool,
) -> (Vec<f32>, u32, u8, AudioTags) {
    let options = AudioConversionOptions {
        strip_metadata,
        ..AudioConversionOptions::default()
    };
    let limits = AudioSafetyLimits::desktop();
    let cancel = CancellationToken::new();
    let staging = TempJobDir::new("audio-decode-test").expect("staging dir");
    let ctx = AudioConversionContext {
        options: &options,
        limits: &limits,
        cancel: &cancel,
        staging_dir: &staging,
    };
    let decoder: Box<dyn toolkit_core::engines::audio::AudioDecoder> = match format {
        AudioFormat::Wav => Box::new(toolkit_core::engines::audio::wav::WavDecoder),
        AudioFormat::Aiff => Box::new(toolkit_core::engines::audio::aiff::AiffDecoder),
        AudioFormat::Flac => Box::new(toolkit_core::engines::audio::flac::FlacDecoder),
        other => panic!("unexpected format {other}"),
    };
    let mut stream = decoder
        .open(Box::new(Cursor::new(bytes.to_vec())), &ctx)
        .unwrap_or_else(|err| panic!("open {format} failed: {err}"));
    let info = *stream.stream_info();
    let tags = stream.tags().clone();
    let mut samples = Vec::new();
    while let Some(chunk) = stream.next_chunk(&ctx).expect("next_chunk") {
        samples.extend_from_slice(chunk.interleaved());
    }
    assert!(registry.has_decoder(format));
    (samples, info.sample_rate_hz, info.channels, tags)
}

fn compute_snr_db(reference: &[f32], actual: &[f32]) -> f64 {
    assert_eq!(reference.len(), actual.len());
    let mut sig_pow = 0.0f64;
    let mut err_pow = 0.0f64;
    for (&r, &a) in reference.iter().zip(actual.iter()) {
        let rf = r as f64;
        let af = a as f64;
        sig_pow += rf * rf;
        err_pow += (rf - af) * (rf - af);
    }
    if err_pow == 0.0 {
        return f64::INFINITY;
    }
    10.0 * (sig_pow / err_pow).log10()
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

fn sine_i16(frames: usize, sample_rate: u32, freq_hz: f64, channels: u16) -> Vec<i16> {
    let mut out = Vec::with_capacity(frames * channels as usize);
    for i in 0..frames {
        let t = i as f64 / sample_rate as f64;
        for ch in 0..channels {
            let phase = (ch as f64) * 0.4;
            let val = ((2.0 * PI * freq_hz * t + phase).sin() * 20_000.0).round() as i16;
            out.push(val);
        }
    }
    out
}

#[test]
fn lossless_matrix_all_six_pairs_and_bit_exact_roundtrips() {
    let registry = AudioConverterRegistry::with_builtin_engines();
    let formats = [AudioFormat::Wav, AudioFormat::Aiff, AudioFormat::Flac];
    for &src in &formats {
        for &dst in &formats {
            if src == dst {
                assert!(!registry.can_convert(src, dst));
            } else {
                assert!(registry.can_convert(src, dst), "missing {src} -> {dst}");
            }
        }
    }

    // 16-bit bit-exact cycle: WAV -> FLAC -> AIFF -> WAV
    let pcm16 = sine_i16(5_120, 48_000, 440.0, 2);
    let wav16 = build_wav_i16(48_000, 2, &pcm16, None, false);
    let opts16 = AudioConversionOptions {
        bit_depth: AudioBitDepth::Bit16,
        ..AudioConversionOptions::default()
    };

    let flac16 = convert_bytes(&registry, AudioFormat::Wav, AudioFormat::Flac, &wav16, &opts16);
    assert_eq!(detect_audio_format_from_bytes(&flac16, None), Some(AudioFormat::Flac));
    // Verify FLAC STREAMINFO exact total_samples (5120) and non-zero 16-byte PCM MD5.
    assert_eq!(&flac16[0..4], b"fLaC");
    let info = &flac16[8..42];
    let total_samples = (((info[13] & 0x0F) as u64) << 32)
        | ((info[14] as u64) << 24)
        | ((info[15] as u64) << 16)
        | ((info[16] as u64) << 8)
        | (info[17] as u64);
    assert_eq!(total_samples, 5_120);
    assert!(info[18..34].iter().any(|&b| b != 0), "FLAC MD5 must be populated");

    let aiff16 = convert_bytes(&registry, AudioFormat::Flac, AudioFormat::Aiff, &flac16, &opts16);
    assert_eq!(detect_audio_format_from_bytes(&aiff16, None), Some(AudioFormat::Aiff));
    let wav16_back = convert_bytes(&registry, AudioFormat::Aiff, AudioFormat::Wav, &aiff16, &opts16);
    assert_eq!(detect_audio_format_from_bytes(&wav16_back, None), Some(AudioFormat::Wav));

    let probed = probe_audio_header(&mut Cursor::new(&wav16_back), None).expect("probe wav16");
    assert_eq!(probed.sample_rate_hz, Some(48_000));
    assert_eq!(probed.channels, Some(2));
    assert_eq!(probed.duration_ms, Some(106));

    let (orig_f32, _, _, _) = decode_all_f32(&registry, AudioFormat::Wav, &wav16, true);
    let (back_f32, _, _, _) = decode_all_f32(&registry, AudioFormat::Wav, &wav16_back, true);
    assert_eq!(orig_f32, back_f32, "16-bit WAV -> FLAC -> AIFF -> WAV must be bit-exact");

    // 24-bit bit-exact cycle: WAV -> FLAC -> AIFF -> WAV (including extreme min/max values)
    let mut pcm24 = Vec::with_capacity(4_096 * 2);
    for i in 0..4_096 {
        let l = match i {
            0 => -8_388_608,
            1 => 8_388_607,
            _ => (((i as f64 * 0.037).sin()) * 6_000_000.0).round() as i32,
        };
        let r = match i {
            0 => 8_388_607,
            1 => -8_388_608,
            _ => (((i as f64 * 0.019).cos()) * 6_000_000.0).round() as i32,
        };
        pcm24.push(l);
        pcm24.push(r);
    }
    let wav24 = build_wav_i24(44_100, 2, &pcm24);
    let opts24 = AudioConversionOptions {
        bit_depth: AudioBitDepth::Bit24,
        ..AudioConversionOptions::default()
    };
    let flac24 = convert_bytes(&registry, AudioFormat::Wav, AudioFormat::Flac, &wav24, &opts24);
    let aiff24 = convert_bytes(&registry, AudioFormat::Flac, AudioFormat::Aiff, &flac24, &opts24);
    let wav24_back = convert_bytes(&registry, AudioFormat::Aiff, AudioFormat::Wav, &aiff24, &opts24);
    let (orig24_f32, _, _, _) = decode_all_f32(&registry, AudioFormat::Wav, &wav24, true);
    let (back24_f32, _, _, _) = decode_all_f32(&registry, AudioFormat::Wav, &wav24_back, true);
    assert_eq!(orig24_f32, back24_f32, "24-bit WAV -> FLAC -> AIFF -> WAV must be bit-exact");

    // Verify remaining direct pairs also succeed and probe cleanly.
    let wav_from_flac = convert_bytes(&registry, AudioFormat::Flac, AudioFormat::Wav, &flac16, &opts16);
    assert_eq!(detect_audio_format_from_bytes(&wav_from_flac, None), Some(AudioFormat::Wav));
    let flac_from_aiff = convert_bytes(&registry, AudioFormat::Aiff, AudioFormat::Flac, &aiff16, &opts16);
    assert_eq!(detect_audio_format_from_bytes(&flac_from_aiff, None), Some(AudioFormat::Flac));
    let aiff_from_wav = convert_bytes(&registry, AudioFormat::Wav, AudioFormat::Aiff, &wav16, &opts16);
    assert_eq!(detect_audio_format_from_bytes(&aiff_from_wav, None), Some(AudioFormat::Aiff));

    // 32-bit Float WAV -> 16-bit and 24-bit FLAC/AIFF with TPDF dithering + high SNR
    let pcm_f32: Vec<f32> = (0..8_192)
        .map(|i| ((2.0 * PI * 440.0 * (i as f64) / 48_000.0).sin() * 0.7) as f32)
        .collect();
    let wav_f32 = build_wav_f32(48_000, 1, &pcm_f32);
    let flac_from_f32_16 = convert_bytes(&registry, AudioFormat::Wav, AudioFormat::Flac, &wav_f32, &opts16);
    let (dec_16, _, _, _) = decode_all_f32(&registry, AudioFormat::Flac, &flac_from_f32_16, true);
    let snr16 = compute_snr_db(&pcm_f32, &dec_16);
    assert!(snr16 > 80.0, "expected > 80 dB SNR on f32 -> 16-bit FLAC, got {snr16:.2} dB");

    let aiff_from_f32_24 = convert_bytes(&registry, AudioFormat::Wav, AudioFormat::Aiff, &wav_f32, &opts24);
    let (dec_24, _, _, _) = decode_all_f32(&registry, AudioFormat::Aiff, &aiff_from_f32_24, true);
    let snr24 = compute_snr_db(&pcm_f32, &dec_24);
    assert!(snr24 > 120.0, "expected > 120 dB SNR on f32 -> 24-bit AIFF, got {snr24:.2} dB");

    // Identity pair must be rejected by the registry even when options request Float32.
    let opts_f32 = AudioConversionOptions {
        bit_depth: AudioBitDepth::Float32,
        ..AudioConversionOptions::default()
    };
    let limits = AudioSafetyLimits::desktop();
    let cancel = CancellationToken::new();
    let staging = TempJobDir::new("audio-identity-test").expect("staging dir");
    let ctx = AudioConversionContext {
        options: &opts_f32,
        limits: &limits,
        cancel: &cancel,
        staging_dir: &staging,
    };
    let mut ignored = Vec::new();
    let err = registry
        .convert(
            AudioFormat::Wav,
            AudioFormat::Wav,
            Box::new(Cursor::new(wav_f32)),
            &mut ignored,
            &ctx,
        )
        .expect_err("identity WAV -> WAV must be rejected");
    assert!(matches!(err, ToolkitError::UnsupportedAudioConversion { .. }));
}

#[test]
fn aifc_variants_decode_accurately_to_wav_and_flac() {
    let registry = AudioConverterRegistry::with_builtin_engines();
    let frames = 256usize;
    let ref_f32: Vec<f32> = (0..frames)
        .map(|i| ((2.0 * PI * 523.25 * (i as f64) / 48_000.0).sin() * 0.5) as f32)
        .collect();

    // fl32
    let mut fl32_bytes = Vec::with_capacity(frames * 4);
    for &s in &ref_f32 {
        fl32_bytes.extend_from_slice(&s.to_be_bytes());
    }
    let aifc_fl32 = build_aifc(48_000, 1, 32, frames as u32, b"fl32", &fl32_bytes);
    let opts_f32 = AudioConversionOptions {
        bit_depth: AudioBitDepth::Float32,
        ..AudioConversionOptions::default()
    };
    let wav_out = convert_bytes(&registry, AudioFormat::Aiff, AudioFormat::Wav, &aifc_fl32, &opts_f32);
    let (dec, sr, ch, _) = decode_all_f32(&registry, AudioFormat::Wav, &wav_out, true);
    assert_eq!((sr, ch), (48_000, 1));
    assert!(compute_snr_db(&ref_f32, &dec) > 120.0);

    // sowt (16-bit LE)
    let mut sowt_bytes = Vec::with_capacity(frames * 2);
    for &s in &ref_f32 {
        sowt_bytes.extend_from_slice(&((s * 32_768.0).round() as i16).to_le_bytes());
    }
    let aifc_sowt = build_aifc(48_000, 1, 16, frames as u32, b"sowt", &sowt_bytes);
    let flac_sowt = convert_bytes(
        &registry,
        AudioFormat::Aiff,
        AudioFormat::Flac,
        &aifc_sowt,
        &AudioConversionOptions::default(),
    );
    let (dec_sowt, _, _, _) = decode_all_f32(&registry, AudioFormat::Flac, &flac_sowt, true);
    assert!(compute_snr_db(&ref_f32, &dec_sowt) > 80.0);

    // twos (16-bit BE)
    let mut twos_bytes = Vec::with_capacity(frames * 2);
    for &s in &ref_f32 {
        twos_bytes.extend_from_slice(&((s * 32_768.0).round() as i16).to_be_bytes());
    }
    let aifc_twos = build_aifc(48_000, 1, 16, frames as u32, b"twos", &twos_bytes);
    let wav_twos = convert_bytes(
        &registry,
        AudioFormat::Aiff,
        AudioFormat::Wav,
        &aifc_twos,
        &AudioConversionOptions::default(),
    );
    let (dec_twos, _, _, _) = decode_all_f32(&registry, AudioFormat::Wav, &wav_twos, true);
    assert!(compute_snr_db(&ref_f32, &dec_twos) > 80.0);

    // in24 (24-bit BE)
    let mut in24_bytes = Vec::with_capacity(frames * 3);
    for &s in &ref_f32 {
        let q = (s as f64 * 8_388_608.0).round() as i32;
        in24_bytes.extend_from_slice(&q.to_be_bytes()[1..4]);
    }
    let aifc_in24 = build_aifc(48_000, 1, 24, frames as u32, b"in24", &in24_bytes);
    let opts24 = AudioConversionOptions {
        bit_depth: AudioBitDepth::Bit24,
        ..AudioConversionOptions::default()
    };
    let flac_in24 = convert_bytes(&registry, AudioFormat::Aiff, AudioFormat::Flac, &aifc_in24, &opts24);
    let (dec_in24, _, _, _) = decode_all_f32(&registry, AudioFormat::Flac, &flac_in24, true);
    assert!(compute_snr_db(&ref_f32, &dec_in24) > 120.0);
}

#[test]
fn resampling_preserves_duration_and_440hz_fundamental_including_sinc_fallback() {
    let registry = AudioConverterRegistry::with_builtin_engines();
    let src_rate = 44_100u32;
    let pcm = sine_i16(src_rate as usize, src_rate, 440.0, 1); // exactly 1.0 s
    let wav = build_wav_i16(src_rate, 1, &pcm, None, false);

    for target_rate in [48_000u32, 16_000u32] {
        let opts = AudioConversionOptions {
            sample_rate_hz: Some(target_rate),
            bit_depth: AudioBitDepth::Bit24,
            ..AudioConversionOptions::default()
        };
        let flac = convert_bytes(&registry, AudioFormat::Wav, AudioFormat::Flac, &wav, &opts);
        let (samples, sr, ch, _) = decode_all_f32(&registry, AudioFormat::Flac, &flac, true);
        assert_eq!((sr, ch), (target_rate, 1));
        let duration_ms = (samples.len() as f64 * 1000.0) / target_rate as f64;
        assert!(
            (duration_ms - 1000.0).abs() <= 2.0,
            "rate {target_rate}: duration {duration_ms:.2} ms out of ±2 ms tolerance"
        );
        // Check interior window (avoid filter edges) has dominant 440 Hz peak.
        let margin = (target_rate / 10) as usize;
        let interior = &samples[margin..(samples.len() - margin)];
        let p_440 = goertzel_power(interior, target_rate as f64, 440.0);
        let p_880 = goertzel_power(interior, target_rate as f64, 880.0);
        let p_1000 = goertzel_power(interior, target_rate as f64, 1_000.0);
        assert!(
            p_440 > p_880 * 1_000.0 && p_440 > p_1000 * 1_000.0,
            "rate {target_rate}: fundamental weak (p440={p_440}, p880={p_880}, p1000={p_1000})"
        );
    }

    // Coprime non-standard sample rate triggers SincFixedIn fallback (gcd(44101, 48000) == 1).
    let coprime_rate = 44_101u32;
    let pcm_cp = sine_i16(coprime_rate as usize / 2, coprime_rate, 440.0, 1); // 0.5 s
    let wav_cp = build_wav_i16(coprime_rate, 1, &pcm_cp, None, false);
    let opts_cp = AudioConversionOptions {
        sample_rate_hz: Some(48_000),
        bit_depth: AudioBitDepth::Bit16,
        ..AudioConversionOptions::default()
    };
    let aiff_cp = convert_bytes(&registry, AudioFormat::Wav, AudioFormat::Aiff, &wav_cp, &opts_cp);
    let (samples_cp, sr_cp, ch_cp, _) = decode_all_f32(&registry, AudioFormat::Aiff, &aiff_cp, true);
    assert_eq!((sr_cp, ch_cp), (48_000, 1));
    let dur_cp_ms = (samples_cp.len() as f64 * 1000.0) / 48_000.0;
    assert!((dur_cp_ms - 500.0).abs() <= 2.0, "sinc fallback duration {dur_cp_ms:.2} ms");
    let p_440 = goertzel_power(&samples_cp[4800..19200], 48_000.0, 440.0);
    let p_1000 = goertzel_power(&samples_cp[4800..19200], 48_000.0, 1_000.0);
    assert!(p_440 > p_1000 * 1_000.0);
}

#[test]
fn channel_mixing_stereo_mono_and_surround_51() {
    let registry = AudioConverterRegistry::with_builtin_engines();

    // Stereo -> Mono
    let mut stereo_samples = Vec::with_capacity(1_024 * 2);
    for _ in 0..1_024 {
        stereo_samples.push(16_000i16);
        stereo_samples.push(8_000i16);
    }
    let wav_stereo = build_wav_i16(48_000, 2, &stereo_samples, None, false);
    let mono_opts = AudioConversionOptions {
        channels: AudioChannelMode::Mono,
        ..AudioConversionOptions::default()
    };
    let flac_mono = convert_bytes(&registry, AudioFormat::Wav, AudioFormat::Flac, &wav_stereo, &mono_opts);
    let (mono_dec, _, ch, _) = decode_all_f32(&registry, AudioFormat::Flac, &flac_mono, true);
    assert_eq!(ch, 1);
    assert_eq!(mono_dec.len(), 1_024);
    let expected = 12_000.0 / 32_768.0;
    assert!((mono_dec[512] - expected).abs() < 0.001);

    // Mono -> Stereo
    let mono_src = vec![10_000i16; 1_024];
    let wav_mono = build_wav_i16(48_000, 1, &mono_src, None, false);
    let stereo_opts = AudioConversionOptions {
        channels: AudioChannelMode::Stereo,
        ..AudioConversionOptions::default()
    };
    let aiff_stereo = convert_bytes(&registry, AudioFormat::Wav, AudioFormat::Aiff, &wav_mono, &stereo_opts);
    let (stereo_dec, _, ch, _) = decode_all_f32(&registry, AudioFormat::Aiff, &aiff_stereo, true);
    assert_eq!(ch, 2);
    assert_eq!(stereo_dec.len(), 2_048);
    assert_eq!(stereo_dec[100], stereo_dec[101]);
    assert!((stereo_dec[100] - 10_000.0 / 32_768.0).abs() < 0.001);

    // 6-channel 5.1 WAV -> Stereo FLAC & -> Mono AIFF
    let mut surround = Vec::with_capacity(1_024 * 6);
    for i in 0..1_024 {
        let base = ((i as f64 * 0.05).sin() * 24_000.0) as i16;
        // FL, FR, C, LFE, RL, RR
        surround.extend_from_slice(&[base, base / 2, base / 2, 30_000, base / 3, base / 4]);
    }
    let wav_51 = build_wav_i16(48_000, 6, &surround, None, false);
    let flac_st = convert_bytes(&registry, AudioFormat::Wav, AudioFormat::Flac, &wav_51, &stereo_opts);
    let (st_dec, _, st_ch, _) = decode_all_f32(&registry, AudioFormat::Flac, &flac_st, true);
    assert_eq!((st_ch, st_dec.len()), (2, 2_048));
    assert!(st_dec.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
    let st_rms = (st_dec.iter().map(|&s| (s * s) as f64).sum::<f64>() / st_dec.len() as f64).sqrt();
    assert!(st_rms > 0.05);

    let aiff_mn = convert_bytes(&registry, AudioFormat::Wav, AudioFormat::Aiff, &wav_51, &mono_opts);
    let (mn_dec, _, mn_ch, _) = decode_all_f32(&registry, AudioFormat::Aiff, &aiff_mn, true);
    assert_eq!((mn_ch, mn_dec.len()), (1, 1_024));
    assert!(mn_dec.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
    let mn_rms = (mn_dec.iter().map(|&s| (s * s) as f64).sum::<f64>() / mn_dec.len() as f64).sqrt();
    assert!(mn_rms > 0.05);
}

#[test]
fn sample_accurate_trim_extracts_middle_segment_and_handles_empty_range() {
    let registry = AudioConverterRegistry::with_builtin_engines();
    let sr = 48_000u32;
    let total_frames = sr as usize;
    let mut pcm = Vec::with_capacity(total_frames);
    for i in 0..total_frames {
        // First 250ms silent, middle 500ms 1000Hz tone, last 250ms silent.
        let sample = if (12_000..36_000).contains(&i) {
            ((2.0 * PI * 1_000.0 * (i as f64) / sr as f64).sin() * 20_000.0).round() as i16
        } else {
            0
        };
        pcm.push(sample);
    }
    let wav = build_wav_i16(sr, 1, &pcm, None, false);

    let trim_opts = AudioConversionOptions {
        trim: Some(AudioTrimRange {
            start_ms: Some(250),
            end_ms: Some(750),
        }),
        ..AudioConversionOptions::default()
    };
    let flac_trimmed = convert_bytes(&registry, AudioFormat::Wav, AudioFormat::Flac, &wav, &trim_opts);
    let (dec, out_sr, ch, _) = decode_all_f32(&registry, AudioFormat::Flac, &flac_trimmed, true);
    assert_eq!((out_sr, ch), (48_000, 1));
    assert!((dec.len() as i64 - 24_000).abs() <= 1, "expected ~24000 frames, got {}", dec.len());
    let rms = (dec.iter().map(|&s| (s * s) as f64).sum::<f64>() / dec.len() as f64).sqrt();
    assert!(rms > 0.4, "trimmed segment should contain full tone, rms={rms}");

    // Trim starting past EOF yields a valid 0-frame file without panicking.
    let empty_trim = AudioConversionOptions {
        trim: Some(AudioTrimRange {
            start_ms: Some(5_000),
            end_ms: Some(6_000),
        }),
        ..AudioConversionOptions::default()
    };
    for target in [AudioFormat::Flac, AudioFormat::Aiff] {
        let out = convert_bytes(&registry, AudioFormat::Wav, target, &wav, &empty_trim);
        assert_eq!(detect_audio_format_from_bytes(&out, None), Some(target));
    }
}

#[test]
fn metadata_strip_and_preserve_across_wav_flac_aiff() {
    let registry = AudioConverterRegistry::with_builtin_engines();
    let pcm = sine_i16(2_048, 48_000, 440.0, 2);
    let list_info = build_list_info(&[
        (b"INAM", "Secret Title"),
        (b"IART", "Private Artist"),
        (b"IPRD", "Demo Album"),
        (b"ICRD", "2026"),
        (b"IPRT", "3"),
        (b"IGNR", "Ambient"),
    ]);

    // Test both pre-data and post-data LIST/INFO chunks.
    for info_after_data in [false, true] {
        let wav = build_wav_i16(48_000, 2, &pcm, Some(&list_info), info_after_data);

        // strip_metadata = true (default) removes all tags and raw substrings.
        let strip_opts = AudioConversionOptions::default();
        let flac_stripped = convert_bytes(&registry, AudioFormat::Wav, AudioFormat::Flac, &wav, &strip_opts);
        let (_, _, _, flac_tags) = decode_all_f32(&registry, AudioFormat::Flac, &flac_stripped, false);
        assert!(flac_tags.is_empty(), "stripped FLAC must have empty tags");
        assert!(!String::from_utf8_lossy(&flac_stripped).contains("Secret Title"));
        assert!(!String::from_utf8_lossy(&flac_stripped).contains("Private Artist"));

        let aiff_stripped = convert_bytes(&registry, AudioFormat::Wav, AudioFormat::Aiff, &wav, &strip_opts);
        let (_, _, _, aiff_tags) = decode_all_f32(&registry, AudioFormat::Aiff, &aiff_stripped, false);
        assert!(aiff_tags.is_empty(), "stripped AIFF must have empty tags");
        assert!(!String::from_utf8_lossy(&aiff_stripped).contains("Secret Title"));

        // strip_metadata = false preserves safe tags across WAV <-> FLAC <-> AIFF.
        let keep_opts = AudioConversionOptions {
            strip_metadata: false,
            ..AudioConversionOptions::default()
        };
        let flac_kept = convert_bytes(&registry, AudioFormat::Wav, AudioFormat::Flac, &wav, &keep_opts);
        let (_, _, _, f_tags) = decode_all_f32(&registry, AudioFormat::Flac, &flac_kept, false);
        assert_eq!(f_tags.title.as_deref(), Some("Secret Title"));
        assert_eq!(f_tags.artist.as_deref(), Some("Private Artist"));
        assert_eq!(f_tags.album.as_deref(), Some("Demo Album"));
        assert_eq!(f_tags.year.as_deref(), Some("2026"));
        assert_eq!(f_tags.track_number.as_deref(), Some("3"));
        assert_eq!(f_tags.genre.as_deref(), Some("Ambient"));

        let wav_roundtrip = convert_bytes(&registry, AudioFormat::Flac, AudioFormat::Wav, &flac_kept, &keep_opts);
        let (_, _, _, w_tags) = decode_all_f32(&registry, AudioFormat::Wav, &wav_roundtrip, false);
        assert_eq!(w_tags.title.as_deref(), Some("Secret Title"));
        assert_eq!(w_tags.artist.as_deref(), Some("Private Artist"));
        assert_eq!(w_tags.album.as_deref(), Some("Demo Album"));
        assert_eq!(w_tags.year.as_deref(), Some("2026"));
        assert_eq!(w_tags.track_number.as_deref(), Some("3"));
        assert_eq!(w_tags.genre.as_deref(), Some("Ambient"));

        let aiff_kept = convert_bytes(&registry, AudioFormat::Flac, AudioFormat::Aiff, &flac_kept, &keep_opts);
        let (_, _, _, a_tags) = decode_all_f32(&registry, AudioFormat::Aiff, &aiff_kept, false);
        assert_eq!(a_tags.title.as_deref(), Some("Secret Title"));
        assert_eq!(a_tags.artist.as_deref(), Some("Private Artist"));
    }
}

#[test]
fn mid_stream_cancellation_aborts_and_cleans_staging_dir() {
    let registry = AudioConverterRegistry::with_builtin_engines();
    let pcm = sine_i16(48_000, 48_000, 440.0, 2); // multiple chunks
    let wav = build_wav_i16(48_000, 2, &pcm, None, false);

    let options = AudioConversionOptions::default();
    let limits = AudioSafetyLimits::desktop();
    let cancel = CancellationToken::new();
    let staging = TempJobDir::new("audio-cancel-test").expect("staging dir");
    let staging_path = staging.path().to_path_buf();
    let ctx = AudioConversionContext {
        options: &options,
        limits: &limits,
        cancel: &cancel,
        staging_dir: &staging,
    };

    let mut output = Vec::new();
    let err = registry
        .convert_with_progress(
            AudioFormat::Wav,
            AudioFormat::Flac,
            Box::new(Cursor::new(wav)),
            &mut output,
            &ctx,
            |pct, _| {
                if pct >= 25 {
                    cancel.cancel();
                }
            },
        )
        .expect_err("canceled conversion must return error");
    assert!(matches!(err, ToolkitError::Canceled));
    assert!(output.is_empty());
    assert_eq!(
        fs::read_dir(&staging_path).expect("read staging dir").count(),
        0,
        "StagingFileGuard must delete staged files immediately on cancel"
    );
    drop(staging);
    assert!(!staging_path.exists());
}

#[test]
fn truncated_and_corrupt_inputs_return_malformed_audio_without_panicking() {
    let registry = AudioConverterRegistry::with_builtin_engines();
    let limits = AudioSafetyLimits::desktop();
    let cancel = CancellationToken::new();
    let staging = TempJobDir::new("audio-corrupt-test").expect("staging dir");
    let options = AudioConversionOptions::default();
    let ctx = AudioConversionContext {
        options: &options,
        limits: &limits,
        cancel: &cancel,
        staging_dir: &staging,
    };

    let cases: &[(AudioFormat, AudioFormat, &[u8])] = &[
        (AudioFormat::Wav, AudioFormat::Flac, b"RIFF\x10\x00\x00\x00WAVEfmt "),
        (AudioFormat::Aiff, AudioFormat::Wav, b"FORM\x00\x00\x00\x10AIFFCOMM"),
        (AudioFormat::Flac, AudioFormat::Wav, b"fLaC\x80\x00\x00\x22\x00\x10"),
        (AudioFormat::Wav, AudioFormat::Aiff, b"not a wav file"),
        (AudioFormat::Aiff, AudioFormat::Flac, b"not an aiff file"),
        (AudioFormat::Flac, AudioFormat::Aiff, b"not a flac file"),
    ];

    for &(src, dst, payload) in cases {
        let mut out = Vec::new();
        let err = registry
            .convert(src, dst, Box::new(Cursor::new(payload.to_vec())), &mut out, &ctx)
            .expect_err("corrupt input must fail");
        assert!(
            matches!(err, ToolkitError::MalformedAudio { .. } | ToolkitError::UnsupportedAudioCodec { .. }),
            "unexpected error for {src} -> {dst}: {err:?}"
        );
    }
}
