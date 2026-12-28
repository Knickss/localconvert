use std::f64::consts::PI;
use std::fs;
use std::io::Cursor;

use ogg::reading::PacketReader as OggPacketReader;
use rusty_aac::{audio_specific_config_bytes, AacEncoder as RustyAacEncoder, AacEncoderConfig};
use rusty_opus::multistream::{ChannelLayout, OpusMSEncoder};
use rusty_opus::{Application, OpusEncoder as RustyOpusEncoder};
use toolkit_core::engines::audio::{
    AudioChannelMode, AudioConversionContext, AudioConversionOptions, AudioConverterRegistry,
    AudioDecoder, AudioSafetyLimits, AudioTags,
};
use toolkit_core::engines::CancellationToken;
use toolkit_core::error::ToolkitError;
use toolkit_core::formats::{
    detect_audio_format_from_bytes, probe_audio_header, AudioCapabilityMatrix, AudioFormat,
};
use toolkit_core::io::TempJobDir;

// ---------------------------------------------------------------------------
// Signal & Conversion Helpers
// ---------------------------------------------------------------------------

fn sine_f32(frames: usize, sample_rate: u32, freq_hz: f64, channels: usize) -> Vec<f32> {
    let mut out = Vec::with_capacity(frames * channels);
    for i in 0..frames {
        let t = i as f64 / sample_rate as f64;
        for ch in 0..channels {
            let gain = if ch == 3 { 0.0 } else { 0.5 }; // keep LFE quiet on 5.1
            let phase = (ch as f64) * 0.15;
            out.push(((2.0 * PI * freq_hz * t + phase).sin() * gain) as f32);
        }
    }
    out
}

fn f32_to_i16(samples: &[f32]) -> Vec<i16> {
    samples
        .iter()
        .map(|&s| (s * 32_767.0).round().clamp(-32_768.0, 32_767.0) as i16)
        .collect()
}

fn build_wav_i16(sample_rate: u32, channels: u16, samples: &[i16]) -> Vec<u8> {
    let data_len = (samples.len() * 2) as u32;
    let block_align = channels * 2;
    let byte_rate = sample_rate * block_align as u32;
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

fn encode_aac_packets(pcm: &[f32], sample_rate: u32, channels: u16) -> (Vec<u8>, Vec<Vec<u8>>, u32) {
    let mut enc = RustyAacEncoder::new(AacEncoderConfig {
        bitrate_bps: 128_000,
        ..Default::default()
    });
    enc.set_streaming(true);
    enc.push_pcm(pcm, channels, sample_rate).expect("aac push");
    enc.finish();
    let mut packets = Vec::new();
    loop {
        match enc.next_packet() {
            Ok(pkt) => packets.push(pkt.data),
            Err(rusty_aac::Error::Again) | Err(rusty_aac::Error::Eof) => break,
            Err(err) => panic!("aac encode error: {err}"),
        }
    }
    let asc = audio_specific_config_bytes(sample_rate, channels);
    (asc, packets, enc.priming_samples())
}

fn encode_opus_stereo_packets(pcm: &[f32], pre_skip: u16) -> Vec<Vec<u8>> {
    let mut enc = RustyOpusEncoder::new(48_000, 2, Application::Audio).expect("opus enc");
    enc.bitrate_bps = 128_000;
    let mut padded = pcm.to_vec();
    padded.resize(padded.len() + (pre_skip as usize) * 2, 0.0);
    let block = 960 * 2;
    let rem = padded.len() % block;
    if rem != 0 {
        padded.resize(padded.len() + (block - rem), 0.0);
    }
    let mut scratch = [0u8; 4_000];
    let mut packets = Vec::new();
    for chunk in padded.chunks_exact(block) {
        let len = enc.encode(chunk, 960, &mut scratch).expect("opus encode");
        packets.push(scratch[..len].to_vec());
    }
    packets
}

fn encode_opus_51_packets(pcm_51: &[f32], pre_skip: u16) -> (Vec<u8>, Vec<Vec<u8>>) {
    let layout = ChannelLayout::surround(6, 1).expect("5.1 layout");
    let mut enc = OpusMSEncoder::new(48_000, 6, 1, Application::Audio).expect("opus ms enc");
    enc.set_bitrate(256_000);
    // Remap ITU [FL, FR, C, LFE, RL, RR] -> Vorbis [FL, C, FR, RL, RR, LFE]
    let mut vorbis_pcm = Vec::with_capacity(pcm_51.len() + (pre_skip as usize) * 6);
    for frame in pcm_51.as_chunks::<6>().0 {
        vorbis_pcm.extend_from_slice(&[frame[0], frame[2], frame[1], frame[4], frame[5], frame[3]]);
    }
    vorbis_pcm.resize(vorbis_pcm.len() + (pre_skip as usize) * 6, 0.0);
    let block = 960 * 6;
    let rem = vorbis_pcm.len() % block;
    if rem != 0 {
        vorbis_pcm.resize(vorbis_pcm.len() + (block - rem), 0.0);
    }
    let mut packets = Vec::new();
    for chunk in vorbis_pcm.chunks_exact(block) {
        packets.push(enc.encode(chunk, 960).expect("opus ms encode"));
    }
    let mut head = Vec::with_capacity(27);
    head.extend_from_slice(b"OpusHead");
    head.push(1);
    head.push(6);
    head.extend_from_slice(&pre_skip.to_le_bytes());
    head.extend_from_slice(&48_000u32.to_le_bytes());
    head.extend_from_slice(&0i16.to_le_bytes());
    head.push(1);
    head.push(layout.nb_streams as u8);
    head.push(layout.nb_coupled_streams as u8);
    head.extend_from_slice(&layout.mapping);
    (head, packets)
}

fn build_opus_head_le(channels: u8, pre_skip: u16, input_sr: u32) -> Vec<u8> {
    let mut head = Vec::with_capacity(19);
    head.extend_from_slice(b"OpusHead");
    head.push(1);
    head.push(channels);
    head.extend_from_slice(&pre_skip.to_le_bytes());
    head.extend_from_slice(&input_sr.to_le_bytes());
    head.extend_from_slice(&0i16.to_le_bytes());
    head.push(0);
    head
}

fn build_dops_be(channels: u8, pre_skip: u16, input_sr: u32) -> Vec<u8> {
    let mut p = Vec::with_capacity(11);
    p.push(0); // ISO BMFF Opus version 0
    p.push(channels);
    p.extend_from_slice(&pre_skip.to_be_bytes());
    p.extend_from_slice(&input_sr.to_be_bytes());
    p.extend_from_slice(&0i16.to_be_bytes());
    p.push(0); // mapping family 0
    p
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
    let staging = TempJobDir::new("audio-extract-test").expect("staging dir");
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
    let staging = TempJobDir::new("audio-extract-decode").expect("staging dir");
    let ctx = AudioConversionContext {
        options: &options,
        limits: &limits,
        cancel: &cancel,
        staging_dir: &staging,
    };
    let decoder: Box<dyn AudioDecoder> = match format {
        AudioFormat::Wav => Box::new(toolkit_core::engines::audio::wav::WavDecoder),
        AudioFormat::Flac => Box::new(toolkit_core::engines::audio::flac::FlacDecoder),
        AudioFormat::Mp3 => Box::new(toolkit_core::engines::audio::mp3::Mp3Decoder),
        AudioFormat::Opus => Box::new(toolkit_core::engines::audio::opus::OpusDecoder),
        AudioFormat::M4a => Box::new(toolkit_core::engines::audio::aac_m4a::M4aDecoder),
        other => panic!("unexpected decode format {other}"),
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

fn assert_has_440hz_tone(samples: &[f32], sr: u32, ch: u8, label: &str) {
    assert!(rms_energy(samples) > 0.05, "{label}: audio unexpectedly silent");
    let ch0: Vec<f32> = samples.iter().copied().step_by(ch as usize).collect();
    let pad = (ch0.len() / 10).min(sr as usize / 10);
    let interior = if ch0.len() > pad * 2 + 128 {
        &ch0[pad..ch0.len() - pad]
    } else {
        &ch0[..]
    };
    let p_440 = goertzel_power(interior, sr as f64, 440.0);
    let p_1000 = goertzel_power(interior, sr as f64, 1_000.0);
    assert!(
        p_440 > p_1000 * 100.0,
        "{label}: expected strong 440 Hz tone (p440={p_440:.2}, p1000={p_1000:.2})"
    );
}

// ---------------------------------------------------------------------------
// Minimal Programmatic ISOBMFF (MP4 / MOV) Builder
// ---------------------------------------------------------------------------

fn mp4_box(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
    out.extend_from_slice(fourcc);
    out.extend_from_slice(payload);
    out
}

fn mp4_ftyp(major: &[u8; 4], compat: &[&[u8; 4]]) -> Vec<u8> {
    let mut p = Vec::new();
    p.extend_from_slice(major);
    p.extend_from_slice(&0u32.to_be_bytes());
    for c in compat {
        p.extend_from_slice(*c);
    }
    mp4_box(b"ftyp", &p)
}

fn mp4_mvhd(timescale: u32, duration: u32) -> Vec<u8> {
    let mut p = Vec::with_capacity(100);
    p.extend_from_slice(&0u32.to_be_bytes());
    p.extend_from_slice(&0u32.to_be_bytes());
    p.extend_from_slice(&0u32.to_be_bytes());
    p.extend_from_slice(&timescale.to_be_bytes());
    p.extend_from_slice(&duration.to_be_bytes());
    p.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    p.extend_from_slice(&0x0100u16.to_be_bytes());
    p.extend_from_slice(&[0u8; 10]);
    p.extend_from_slice(&[
        0x00, 0x01, 0x00, 0x00, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 0, 0, 0, 0x00, 0x01, 0x00, 0x00, 0, 0, 0, 0,
        0, 0, 0, 0, 0, 0, 0, 0, 0x40, 0x00, 0x00, 0x00,
    ]);
    p.extend_from_slice(&[0u8; 24]);
    p.extend_from_slice(&3u32.to_be_bytes());
    mp4_box(b"mvhd", &p)
}

fn mp4_tkhd(track_id: u32, duration: u32, enabled: bool) -> Vec<u8> {
    let mut p = Vec::with_capacity(84);
    p.extend_from_slice(&[0, 0, 0, if enabled { 0x03 } else { 0x00 }]);
    p.extend_from_slice(&0u32.to_be_bytes());
    p.extend_from_slice(&0u32.to_be_bytes());
    p.extend_from_slice(&track_id.to_be_bytes());
    p.extend_from_slice(&0u32.to_be_bytes());
    p.extend_from_slice(&duration.to_be_bytes());
    p.extend_from_slice(&[0u8; 8]);
    p.extend_from_slice(&0u16.to_be_bytes());
    p.extend_from_slice(&0u16.to_be_bytes());
    p.extend_from_slice(&0x0100u16.to_be_bytes());
    p.extend_from_slice(&0u16.to_be_bytes());
    p.extend_from_slice(&[
        0x00, 0x01, 0x00, 0x00, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 0, 0, 0, 0x00, 0x01, 0x00, 0x00, 0, 0, 0, 0,
        0, 0, 0, 0, 0, 0, 0, 0, 0x40, 0x00, 0x00, 0x00,
    ]);
    p.extend_from_slice(&0u32.to_be_bytes());
    p.extend_from_slice(&0u32.to_be_bytes());
    mp4_box(b"tkhd", &p)
}

fn mp4_esds(asc: &[u8]) -> Vec<u8> {
    let dcd_len = 13 + 2 + asc.len();
    let esd_len = 3 + 2 + dcd_len + 3;
    let mut p = Vec::new();
    p.extend_from_slice(&0u32.to_be_bytes());
    p.extend_from_slice(&[0x03, esd_len as u8, 0, 1, 0]);
    p.extend_from_slice(&[0x04, dcd_len as u8, 0x40, 0x15, 0, 0x18, 0]);
    p.extend_from_slice(&128_000u32.to_be_bytes());
    p.extend_from_slice(&128_000u32.to_be_bytes());
    p.extend_from_slice(&[0x05, asc.len() as u8]);
    p.extend_from_slice(asc);
    p.extend_from_slice(&[0x06, 0x01, 0x02]);
    mp4_box(b"esds", &p)
}

fn mp4_audio_sample_entry(
    fourcc: &[u8; 4],
    channels: u16,
    sample_bits: u16,
    sample_rate: u32,
    extra_box: Option<&[u8]>,
) -> Vec<u8> {
    let mut p = Vec::new();
    p.extend_from_slice(&[0u8; 6]);
    p.extend_from_slice(&1u16.to_be_bytes());
    p.extend_from_slice(&[0u8; 8]);
    p.extend_from_slice(&channels.to_be_bytes());
    p.extend_from_slice(&sample_bits.to_be_bytes());
    p.extend_from_slice(&0u32.to_be_bytes());
    p.extend_from_slice(&(sample_rate.min(65_535) << 16).to_be_bytes());
    if let Some(ext) = extra_box {
        p.extend_from_slice(ext);
    }
    mp4_box(fourcc, &p)
}

fn mp4_video_sample_entry() -> Vec<u8> {
    // 78-byte minimal VisualSampleEntry ("avc1")
    let mut p = vec![0u8; 78];
    p[7] = 1; // data_reference_index
    p[24..26].copy_from_slice(&16u16.to_be_bytes()); // width
    p[26..28].copy_from_slice(&16u16.to_be_bytes()); // height
    mp4_box(b"avc1", &p)
}

fn mp4_udta_tags(title: &str, artist: &str) -> Vec<u8> {
    let item = |atom: &[u8; 4], val: &str| {
        let mut d = Vec::new();
        d.extend_from_slice(&1u32.to_be_bytes());
        d.extend_from_slice(&0u32.to_be_bytes());
        d.extend_from_slice(val.as_bytes());
        mp4_box(atom, &mp4_box(b"data", &d))
    };
    let mut ilst_p = Vec::new();
    ilst_p.extend_from_slice(&item(b"\xA9nam", title));
    ilst_p.extend_from_slice(&item(b"\xA9ART", artist));
    let ilst = mp4_box(b"ilst", &ilst_p);
    let mut hdlr_p = vec![0u8; 24];
    hdlr_p[8..12].copy_from_slice(b"mdir");
    hdlr_p.push(0);
    let hdlr = mp4_box(b"hdlr", &hdlr_p);
    let mut meta_p = vec![0u8; 4];
    meta_p.extend_from_slice(&hdlr);
    meta_p.extend_from_slice(&ilst);
    mp4_box(b"udta", &mp4_box(b"meta", &meta_p))
}

struct Mp4TrackSpec {
    id: u32,
    handler: [u8; 4],
    timescale: u32,
    sample_delta: u32,
    sample_count: u32,
    constant_sample_size: Option<u32>,
    sample_sizes: Vec<u32>,
    sample_entry: Vec<u8>,
    edts_elst: Option<(u32, i32)>,
    chunk_offset_in_mdat: u32,
    enabled: bool,
}

fn build_mp4_trak(spec: &Mp4TrackSpec, mdat_data_offset: u32, mvhd_duration: u32) -> Vec<u8> {
    let mdhd_duration = spec.sample_count.saturating_mul(spec.sample_delta);
    let tkhd = mp4_tkhd(spec.id, mvhd_duration, spec.enabled);

    let edts = spec.edts_elst.map(|(seg_dur, media_time)| {
        let mut elst_p = Vec::new();
        elst_p.extend_from_slice(&0u32.to_be_bytes());
        elst_p.extend_from_slice(&1u32.to_be_bytes());
        elst_p.extend_from_slice(&seg_dur.to_be_bytes());
        elst_p.extend_from_slice(&media_time.to_be_bytes());
        elst_p.extend_from_slice(&1i16.to_be_bytes());
        elst_p.extend_from_slice(&0i16.to_be_bytes());
        mp4_box(b"edts", &mp4_box(b"elst", &elst_p))
    });

    let mut mdhd_p = Vec::new();
    mdhd_p.extend_from_slice(&0u32.to_be_bytes());
    mdhd_p.extend_from_slice(&0u32.to_be_bytes());
    mdhd_p.extend_from_slice(&0u32.to_be_bytes());
    mdhd_p.extend_from_slice(&spec.timescale.to_be_bytes());
    mdhd_p.extend_from_slice(&mdhd_duration.to_be_bytes());
    mdhd_p.extend_from_slice(&0x55C4u16.to_be_bytes());
    mdhd_p.extend_from_slice(&0u16.to_be_bytes());
    let mdhd = mp4_box(b"mdhd", &mdhd_p);

    let mut hdlr_p = vec![0u8; 24];
    hdlr_p[8..12].copy_from_slice(&spec.handler);
    hdlr_p.push(0);
    let hdlr = mp4_box(b"hdlr", &hdlr_p);

    let mut stsd_p = Vec::new();
    stsd_p.extend_from_slice(&0u32.to_be_bytes());
    stsd_p.extend_from_slice(&1u32.to_be_bytes());
    stsd_p.extend_from_slice(&spec.sample_entry);
    let stsd = mp4_box(b"stsd", &stsd_p);

    let mut stts_p = Vec::new();
    stts_p.extend_from_slice(&0u32.to_be_bytes());
    stts_p.extend_from_slice(&1u32.to_be_bytes());
    stts_p.extend_from_slice(&spec.sample_count.to_be_bytes());
    stts_p.extend_from_slice(&spec.sample_delta.to_be_bytes());
    let stts = mp4_box(b"stts", &stts_p);

    // All samples in 1 contiguous chunk per track.
    let mut stsc_p = Vec::new();
    stsc_p.extend_from_slice(&0u32.to_be_bytes());
    stsc_p.extend_from_slice(&1u32.to_be_bytes());
    stsc_p.extend_from_slice(&1u32.to_be_bytes());
    stsc_p.extend_from_slice(&spec.sample_count.to_be_bytes());
    stsc_p.extend_from_slice(&1u32.to_be_bytes());
    let stsc = mp4_box(b"stsc", &stsc_p);

    let mut stsz_p = Vec::new();
    stsz_p.extend_from_slice(&0u32.to_be_bytes());
    if let Some(const_sz) = spec.constant_sample_size {
        stsz_p.extend_from_slice(&const_sz.to_be_bytes());
        stsz_p.extend_from_slice(&spec.sample_count.to_be_bytes());
    } else {
        stsz_p.extend_from_slice(&0u32.to_be_bytes());
        stsz_p.extend_from_slice(&(spec.sample_sizes.len() as u32).to_be_bytes());
        for &sz in &spec.sample_sizes {
            stsz_p.extend_from_slice(&sz.to_be_bytes());
        }
    }
    let stsz = mp4_box(b"stsz", &stsz_p);

    let mut stco_p = Vec::new();
    stco_p.extend_from_slice(&0u32.to_be_bytes());
    stco_p.extend_from_slice(&1u32.to_be_bytes());
    stco_p.extend_from_slice(&(mdat_data_offset + spec.chunk_offset_in_mdat).to_be_bytes());
    let stco = mp4_box(b"stco", &stco_p);

    let mut stbl_p = Vec::new();
    stbl_p.extend_from_slice(&stsd);
    stbl_p.extend_from_slice(&stts);
    stbl_p.extend_from_slice(&stsc);
    stbl_p.extend_from_slice(&stsz);
    stbl_p.extend_from_slice(&stco);
    let stbl = mp4_box(b"stbl", &stbl_p);

    let hdr_box = if &spec.handler == b"soun" {
        mp4_box(b"smhd", &[0u8; 8])
    } else {
        mp4_box(b"vmhd", &[0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0])
    };
    let url = mp4_box(b"url ", &[0, 0, 0, 1]);
    let mut dref_p = vec![0u8; 4];
    dref_p.extend_from_slice(&1u32.to_be_bytes());
    dref_p.extend_from_slice(&url);
    let dinf = mp4_box(b"dinf", &mp4_box(b"dref", &dref_p));

    let mut minf_p = Vec::new();
    minf_p.extend_from_slice(&hdr_box);
    minf_p.extend_from_slice(&dinf);
    minf_p.extend_from_slice(&stbl);
    let minf = mp4_box(b"minf", &minf_p);

    let mut mdia_p = Vec::new();
    mdia_p.extend_from_slice(&mdhd);
    mdia_p.extend_from_slice(&hdlr);
    mdia_p.extend_from_slice(&minf);
    let mdia = mp4_box(b"mdia", &mdia_p);

    let mut trak_p = Vec::new();
    trak_p.extend_from_slice(&tkhd);
    if let Some(edts_box) = edts {
        trak_p.extend_from_slice(&edts_box);
    }
    trak_p.extend_from_slice(&mdia);
    mp4_box(b"trak", &trak_p)
}

fn assemble_isobmff(
    major: &[u8; 4],
    compat: &[&[u8; 4]],
    mvhd_duration_ms: u32,
    tracks: &mut [Mp4TrackSpec],
    mdat_chunks: &[Vec<u8>],
    udta: Option<&[u8]>,
) -> Vec<u8> {
    let ftyp = mp4_ftyp(major, compat);
    let mut mdat_payload = Vec::new();
    for (i, chunk) in mdat_chunks.iter().enumerate() {
        tracks[i].chunk_offset_in_mdat = mdat_payload.len() as u32;
        mdat_payload.extend_from_slice(chunk);
    }
    let build_moov = |mdat_data_offset: u32| {
        let mut p = mp4_mvhd(1_000, mvhd_duration_ms);
        for t in tracks.iter() {
            p.extend_from_slice(&build_mp4_trak(t, mdat_data_offset, mvhd_duration_ms));
        }
        if let Some(u) = udta {
            p.extend_from_slice(u);
        }
        mp4_box(b"moov", &p)
    };
    let placeholder_moov = build_moov(0);
    let mdat_data_offset = (ftyp.len() + placeholder_moov.len() + 8) as u32;
    let moov = build_moov(mdat_data_offset);
    let mdat = mp4_box(b"mdat", &mdat_payload);

    let mut out = Vec::with_capacity(ftyp.len() + moov.len() + mdat.len());
    out.extend_from_slice(&ftyp);
    out.extend_from_slice(&moov);
    out.extend_from_slice(&mdat);
    out
}

// ---------------------------------------------------------------------------
// Minimal Programmatic EBML (MKV / WEBM) Builder
// ---------------------------------------------------------------------------

fn ebml_vint_size(val: usize) -> Vec<u8> {
    if val < 0x7F {
        vec![0x80 | (val as u8)]
    } else if val < 0x3FFF {
        vec![0x40 | ((val >> 8) as u8), (val & 0xFF) as u8]
    } else if val < 0x1F_FFFF {
        vec![
            0x20 | ((val >> 16) as u8),
            ((val >> 8) & 0xFF) as u8,
            (val & 0xFF) as u8,
        ]
    } else {
        vec![
            0x10 | ((val >> 24) as u8),
            ((val >> 16) & 0xFF) as u8,
            ((val >> 8) & 0xFF) as u8,
            (val & 0xFF) as u8,
        ]
    }
}

fn ebml_elem(id: &[u8], payload: &[u8]) -> Vec<u8> {
    let sz = ebml_vint_size(payload.len());
    let mut out = Vec::with_capacity(id.len() + sz.len() + payload.len());
    out.extend_from_slice(id);
    out.extend_from_slice(&sz);
    out.extend_from_slice(payload);
    out
}

fn ebml_uint(id: &[u8], val: u64) -> Vec<u8> {
    let bytes = val.to_be_bytes();
    let start = bytes.iter().position(|&b| b != 0).unwrap_or(7);
    ebml_elem(id, &bytes[start..])
}

fn ebml_f64(id: &[u8], val: f64) -> Vec<u8> {
    ebml_elem(id, &val.to_be_bytes())
}

fn ebml_simple_block(track_num: u8, rel_ts_ms: i16, data: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(4 + data.len());
    p.push(0x80 | track_num); // 1-byte VINT track number
    p.extend_from_slice(&rel_ts_ms.to_be_bytes());
    p.push(0x80); // keyframe, no lacing
    p.extend_from_slice(data);
    ebml_elem(&[0xA3], &p)
}

struct MkvTrackBuilder {
    number: u8,
    track_type: u8, // 1=video, 2=audio
    flag_enabled: bool,
    flag_default: bool,
    codec_id: &'static str,
    codec_private: Option<Vec<u8>>,
    codec_delay_ns: u64,
    seek_pre_roll_ns: u64,
    sample_rate: f64,
    channels: u64,
    bit_depth: Option<u64>,
}

fn build_mkv_container(
    doc_type: &str,
    duration_ms: f64,
    tracks: &[MkvTrackBuilder],
    blocks: &[(u8, i16, Vec<u8>)],
    tags: Option<(&str, &str)>,
) -> Vec<u8> {
    let mut ebml_hdr_p = Vec::new();
    ebml_hdr_p.extend_from_slice(&ebml_uint(&[0x42, 0x86], 1));
    ebml_hdr_p.extend_from_slice(&ebml_uint(&[0x42, 0xF7], 1));
    ebml_hdr_p.extend_from_slice(&ebml_uint(&[0x42, 0xF2], 4));
    ebml_hdr_p.extend_from_slice(&ebml_uint(&[0x42, 0xF3], 8));
    ebml_hdr_p.extend_from_slice(&ebml_elem(&[0x42, 0x82], doc_type.as_bytes()));
    let ebml_hdr = ebml_elem(&[0x1A, 0x45, 0xDF, 0xA3], &ebml_hdr_p);

    let mut info_p = Vec::new();
    info_p.extend_from_slice(&ebml_uint(&[0x2A, 0xD7, 0xB1], 1_000_000));
    info_p.extend_from_slice(&ebml_f64(&[0x44, 0x89], duration_ms));
    let info = ebml_elem(&[0x15, 0x49, 0xA9, 0x66], &info_p);

    let mut tracks_p = Vec::new();
    for t in tracks {
        let mut te = Vec::new();
        te.extend_from_slice(&ebml_uint(&[0xD7], t.number as u64));
        te.extend_from_slice(&ebml_uint(&[0x73, 0xC5], t.number as u64));
        te.extend_from_slice(&ebml_uint(&[0x83], t.track_type as u64));
        te.extend_from_slice(&ebml_uint(&[0xB9], if t.flag_enabled { 1 } else { 0 }));
        te.extend_from_slice(&ebml_uint(&[0x88], if t.flag_default { 1 } else { 0 }));
        te.extend_from_slice(&ebml_elem(&[0x86], t.codec_id.as_bytes()));
        if let Some(cp) = &t.codec_private {
            te.extend_from_slice(&ebml_elem(&[0x63, 0xA2], cp));
        }
        if t.codec_delay_ns > 0 {
            te.extend_from_slice(&ebml_uint(&[0x56, 0xAA], t.codec_delay_ns));
        }
        if t.seek_pre_roll_ns > 0 {
            te.extend_from_slice(&ebml_uint(&[0x56, 0xBB], t.seek_pre_roll_ns));
        }
        if t.track_type == 2 {
            let mut audio_p = Vec::new();
            audio_p.extend_from_slice(&ebml_f64(&[0xB5], t.sample_rate));
            audio_p.extend_from_slice(&ebml_uint(&[0x9F], t.channels));
            if let Some(bd) = t.bit_depth {
                audio_p.extend_from_slice(&ebml_uint(&[0x62, 0x64], bd));
            }
            te.extend_from_slice(&ebml_elem(&[0xE1], &audio_p));
        }
        tracks_p.extend_from_slice(&ebml_elem(&[0xAE], &te));
    }
    let tracks_elem = ebml_elem(&[0x16, 0x54, 0xAE, 0x6B], &tracks_p);

    let mut seg_p = Vec::new();
    seg_p.extend_from_slice(&info);
    seg_p.extend_from_slice(&tracks_elem);

    if let Some((title, artist)) = tags {
        let mut tag_p = Vec::new();
        for (k, v) in [("TITLE", title), ("ARTIST", artist)] {
            let mut st = Vec::new();
            st.extend_from_slice(&ebml_elem(&[0x45, 0xA3], k.as_bytes()));
            st.extend_from_slice(&ebml_elem(&[0x44, 0x87], v.as_bytes()));
            tag_p.extend_from_slice(&ebml_elem(&[0x67, 0xC8], &st));
        }
        let tags_elem = ebml_elem(&[0x12, 0x54, 0xC3, 0x67], &ebml_elem(&[0x73, 0x73], &tag_p));
        seg_p.extend_from_slice(&tags_elem);
    }

    let mut cluster_p = Vec::new();
    cluster_p.extend_from_slice(&ebml_uint(&[0xE7], 0));
    for (track_num, rel_ts, data) in blocks {
        cluster_p.extend_from_slice(&ebml_simple_block(*track_num, *rel_ts, data));
    }
    seg_p.extend_from_slice(&ebml_elem(&[0x1F, 0x43, 0xB6, 0x75], &cluster_p));

    let seg = ebml_elem(&[0x18, 0x53, 0x80, 0x67], &seg_p);
    let mut out = Vec::with_capacity(ebml_hdr.len() + seg.len());
    out.extend_from_slice(&ebml_hdr);
    out.extend_from_slice(&seg);
    out
}

fn xiph_encode_len(len: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut rem = len;
    while rem >= 255 {
        out.push(255);
        rem -= 255;
    }
    out.push(rem as u8);
    out
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn registry_covers_all_88_audio_conversion_pairs() {
    let matrix = AudioCapabilityMatrix::default();
    let registry = AudioConverterRegistry::with_builtin_engines();

    assert_eq!(matrix.pairs.len(), 88);
    for pair in &matrix.pairs {
        assert!(
            registry.can_convert(pair.source_format, pair.target_format),
            "missing engine pair {} -> {}",
            pair.source_format,
            pair.target_format
        );
    }

    for src in AudioFormat::ALL {
        assert!(!registry.can_convert(src, src));
        for video in AudioFormat::INPUT_ONLY {
            assert!(!registry.can_convert(src, video));
        }
    }
}

#[test]
fn mp4_aac_and_isobmff_dops_opus_extract_cleanly() {
    let registry = AudioConverterRegistry::with_builtin_engines();
    let pcm = sine_f32(48_000, 48_000, 440.0, 2); // 1.0 s stereo 48 kHz
    let (asc, aac_pkts, priming) = encode_aac_packets(&pcm, 48_000, 2);
    let aac_sizes: Vec<u32> = aac_pkts.iter().map(|p| p.len() as u32).collect();
    let aac_blob: Vec<u8> = aac_pkts.into_iter().flatten().collect();
    let dummy_video = vec![0x00, 0x00, 0x00, 0x02, 0x09, 0x10];

    let mut mp4_tracks = vec![
        Mp4TrackSpec {
            id: 1,
            handler: *b"vide",
            timescale: 1_000,
            sample_delta: 33,
            sample_count: 1,
            constant_sample_size: Some(dummy_video.len() as u32),
            sample_sizes: Vec::new(),
            sample_entry: mp4_video_sample_entry(),
            edts_elst: None,
            chunk_offset_in_mdat: 0,
            enabled: true,
        },
        Mp4TrackSpec {
            id: 2,
            handler: *b"soun",
            timescale: 48_000,
            sample_delta: 1_024,
            sample_count: aac_sizes.len() as u32,
            constant_sample_size: None,
            sample_sizes: aac_sizes,
            sample_entry: mp4_audio_sample_entry(b"mp4a", 2, 16, 48_000, Some(&mp4_esds(&asc))),
            edts_elst: Some((1_000, priming as i32)),
            chunk_offset_in_mdat: 0,
            enabled: true,
        },
    ];
    let mp4 = assemble_isobmff(
        b"isom",
        &[b"isom", b"mp42"],
        1_000,
        &mut mp4_tracks,
        &[dummy_video.clone(), aac_blob],
        Some(&mp4_udta_tags("Lecture One", "Alice")),
    );

    assert_eq!(detect_audio_format_from_bytes(&mp4, Some("video.mp4")), Some(AudioFormat::Mp4));
    let probed = probe_audio_header(&mut Cursor::new(&mp4), Some("video.mp4")).expect("probe mp4");
    assert!(probed.has_audio_track);

    let opts = AudioConversionOptions::default();
    for target in [AudioFormat::Mp3, AudioFormat::Wav, AudioFormat::M4a] {
        let out = convert_bytes(&registry, AudioFormat::Mp4, target, &mp4, &opts);
        let (samples, sr, ch, _) = decode_all_f32(target, &out, true);
        assert_eq!(ch, 2, "MP4 -> {target} channels");
        let dur_ms = (samples.len() as f64 / 2.0 * 1_000.0) / sr as f64;
        assert!(
            (dur_ms - 1_000.0).abs() <= 60.0,
            "MP4 -> {target} duration {dur_ms:.2} ms out of range"
        );
        assert_has_440hz_tone(&samples, sr, ch, &format!("MP4 -> {target}"));
    }

    // Verify metadata stripping vs preservation on MP4.
    let stripped_mp3 = convert_bytes(&registry, AudioFormat::Mp4, AudioFormat::Mp3, &mp4, &opts);
    let (_, _, _, s_tags) = decode_all_f32(AudioFormat::Mp3, &stripped_mp3, false);
    assert!(s_tags.is_empty(), "stripped MP4->MP3 kept tags: {s_tags:?}");

    let keep_opts = AudioConversionOptions {
        strip_metadata: false,
        ..AudioConversionOptions::default()
    };
    let kept_mp3 = convert_bytes(&registry, AudioFormat::Mp4, AudioFormat::Mp3, &mp4, &keep_opts);
    let (_, _, _, k_tags) = decode_all_f32(AudioFormat::Mp3, &kept_mp3, false);
    assert_eq!(k_tags.title.as_deref(), Some("Lecture One"));
    assert_eq!(k_tags.artist.as_deref(), Some("Alice"));

    // Verify ISO BMFF big-endian dOps Opus inside MP4.
    let opus_pkts = encode_opus_stereo_packets(&pcm, 312);
    let opus_sizes: Vec<u32> = opus_pkts.iter().map(|p| p.len() as u32).collect();
    let opus_blob: Vec<u8> = opus_pkts.into_iter().flatten().collect();
    let dops_box = mp4_box(b"dOps", &build_dops_be(2, 312, 48_000));
    let mut opus_mp4_tracks = vec![
        Mp4TrackSpec {
            id: 1,
            handler: *b"vide",
            timescale: 1_000,
            sample_delta: 33,
            sample_count: 1,
            constant_sample_size: Some(dummy_video.len() as u32),
            sample_sizes: Vec::new(),
            sample_entry: mp4_video_sample_entry(),
            edts_elst: None,
            chunk_offset_in_mdat: 0,
            enabled: true,
        },
        Mp4TrackSpec {
            id: 2,
            handler: *b"soun",
            timescale: 48_000,
            sample_delta: 960,
            sample_count: opus_sizes.len() as u32,
            constant_sample_size: None,
            sample_sizes: opus_sizes,
            sample_entry: mp4_audio_sample_entry(b"Opus", 2, 16, 48_000, Some(&dops_box)),
            edts_elst: None,
            chunk_offset_in_mdat: 0,
            enabled: true,
        },
    ];
    let mp4_opus = assemble_isobmff(
        b"isom",
        &[b"isom", b"mp42"],
        1_000,
        &mut opus_mp4_tracks,
        &[dummy_video, opus_blob],
        None,
    );
    let wav_from_opus_mp4 = convert_bytes(&registry, AudioFormat::Mp4, AudioFormat::Wav, &mp4_opus, &opts);
    let (samples, sr, ch, _) = decode_all_f32(AudioFormat::Wav, &wav_from_opus_mp4, true);
    assert_eq!((sr, ch), (48_000, 2));
    let dur_ms = (samples.len() as f64 / 2.0 * 1_000.0) / 48_000.0;
    assert!(
        (dur_ms - 1_000.0).abs() <= 45.0,
        "MP4(dOps Opus) -> WAV duration {dur_ms:.2} ms (big-endian pre_skip bug?)"
    );
    assert_has_440hz_tone(&samples, sr, ch, "MP4(dOps Opus) -> WAV");
}

#[test]
fn mov_pcm_and_aac_extract_cleanly() {
    let registry = AudioConverterRegistry::with_builtin_engines();
    let frames = 24_000usize; // 0.5 s stereo 48 kHz
    let pcm_f32 = sine_f32(frames, 48_000, 440.0, 2);
    let pcm_i16 = f32_to_i16(&pcm_f32);
    let mut pcm_bytes = Vec::with_capacity(pcm_i16.len() * 2);
    for &s in &pcm_i16 {
        pcm_bytes.extend_from_slice(&s.to_le_bytes());
    }
    let dummy_video = vec![0xDE, 0xAD, 0xBE, 0xEF];

    let mut mov_pcm_tracks = vec![
        Mp4TrackSpec {
            id: 1,
            handler: *b"vide",
            timescale: 1_000,
            sample_delta: 33,
            sample_count: 1,
            constant_sample_size: Some(dummy_video.len() as u32),
            sample_sizes: Vec::new(),
            sample_entry: mp4_video_sample_entry(),
            edts_elst: None,
            chunk_offset_in_mdat: 0,
            enabled: true,
        },
        Mp4TrackSpec {
            id: 2,
            handler: *b"soun",
            timescale: 48_000,
            sample_delta: 1,
            sample_count: frames as u32,
            constant_sample_size: Some(4), // 2 ch * 16-bit LE
            sample_sizes: Vec::new(),
            sample_entry: mp4_audio_sample_entry(b"sowt", 2, 16, 48_000, None),
            edts_elst: None,
            chunk_offset_in_mdat: 0,
            enabled: true,
        },
    ];
    let mov_pcm = assemble_isobmff(
        b"qt  ",
        &[b"qt  "],
        500,
        &mut mov_pcm_tracks,
        &[dummy_video.clone(), pcm_bytes],
        None,
    );
    assert_eq!(detect_audio_format_from_bytes(&mov_pcm, Some("clip.mov")), Some(AudioFormat::Mov));

    let opts = AudioConversionOptions::default();
    let flac_out = convert_bytes(&registry, AudioFormat::Mov, AudioFormat::Flac, &mov_pcm, &opts);
    let (flac_samples, sr, ch, _) = decode_all_f32(AudioFormat::Flac, &flac_out, true);
    assert_eq!((sr, ch), (48_000, 2));
    assert_eq!(flac_samples.len(), pcm_i16.len(), "MOV(sowt) -> FLAC must be sample-exact");
    assert_has_440hz_tone(&flac_samples, sr, ch, "MOV(sowt) -> FLAC");

    let mp3_out = convert_bytes(&registry, AudioFormat::Mov, AudioFormat::Mp3, &mov_pcm, &opts);
    let (mp3_samples, mp3_sr, mp3_ch, _) = decode_all_f32(AudioFormat::Mp3, &mp3_out, true);
    assert_eq!(mp3_ch, 2);
    assert_has_440hz_tone(&mp3_samples, mp3_sr, mp3_ch, "MOV(sowt) -> MP3");

    // MOV with AAC track -> WAV.
    let (asc, aac_pkts, priming) = encode_aac_packets(&pcm_f32, 48_000, 2);
    let aac_sizes: Vec<u32> = aac_pkts.iter().map(|p| p.len() as u32).collect();
    let aac_blob: Vec<u8> = aac_pkts.into_iter().flatten().collect();
    let mut mov_aac_tracks = vec![
        Mp4TrackSpec {
            id: 1,
            handler: *b"vide",
            timescale: 1_000,
            sample_delta: 33,
            sample_count: 1,
            constant_sample_size: Some(dummy_video.len() as u32),
            sample_sizes: Vec::new(),
            sample_entry: mp4_video_sample_entry(),
            edts_elst: None,
            chunk_offset_in_mdat: 0,
            enabled: true,
        },
        Mp4TrackSpec {
            id: 2,
            handler: *b"soun",
            timescale: 48_000,
            sample_delta: 1_024,
            sample_count: aac_sizes.len() as u32,
            constant_sample_size: None,
            sample_sizes: aac_sizes,
            sample_entry: mp4_audio_sample_entry(b"mp4a", 2, 16, 48_000, Some(&mp4_esds(&asc))),
            edts_elst: Some((500, priming as i32)),
            chunk_offset_in_mdat: 0,
            enabled: true,
        },
    ];
    let mov_aac = assemble_isobmff(
        b"qt  ",
        &[b"qt  "],
        500,
        &mut mov_aac_tracks,
        &[dummy_video, aac_blob],
        None,
    );
    let wav_out = convert_bytes(&registry, AudioFormat::Mov, AudioFormat::Wav, &mov_aac, &opts);
    let (wav_samples, wav_sr, wav_ch, _) = decode_all_f32(AudioFormat::Wav, &wav_out, true);
    assert_eq!(wav_ch, 2);
    assert_has_440hz_tone(&wav_samples, wav_sr, wav_ch, "MOV(AAC) -> WAV");
}

#[test]
fn webm_opus_extracts_full_duration_ignoring_video_and_info_ticks() {
    let registry = AudioConverterRegistry::with_builtin_engines();
    let pcm = sine_f32(48_000, 48_000, 440.0, 2); // 1.0 s stereo
    let opus_pkts = encode_opus_stereo_packets(&pcm, 312);

    let tracks = vec![
        MkvTrackBuilder {
            number: 1,
            track_type: 1,
            flag_enabled: true,
            flag_default: true,
            codec_id: "V_VP9",
            codec_private: None,
            codec_delay_ns: 0,
            seek_pre_roll_ns: 0,
            sample_rate: 0.0,
            channels: 0,
            bit_depth: None,
        },
        MkvTrackBuilder {
            number: 2,
            track_type: 2,
            flag_enabled: true,
            flag_default: true,
            codec_id: "A_OPUS",
            codec_private: Some(build_opus_head_le(2, 312, 48_000)),
            codec_delay_ns: 6_500_000, // 312 samples @ 48 kHz
            seek_pre_roll_ns: 80_000_000,
            sample_rate: 48_000.0,
            channels: 2,
            bit_depth: None,
        },
    ];
    let mut blocks = Vec::new();
    for (i, pkt) in opus_pkts.into_iter().enumerate() {
        let ts = (i * 20) as i16;
        if i % 2 == 0 {
            blocks.push((1, ts, vec![0x82, 0x49, 0x83, 0x42])); // dummy VP9 frame
        }
        blocks.push((2, ts, pkt));
    }
    let webm = build_mkv_container("webm", 1_000.0, &tracks, &blocks, None);
    assert_eq!(detect_audio_format_from_bytes(&webm, Some("rec.webm")), Some(AudioFormat::Webm));

    let opts = AudioConversionOptions::default();
    for target in [AudioFormat::Mp3, AudioFormat::Opus, AudioFormat::Wav] {
        let out = convert_bytes(&registry, AudioFormat::Webm, target, &webm, &opts);
        let (samples, sr, ch, _) = decode_all_f32(target, &out, true);
        assert_eq!(ch, 2, "WEBM -> {target} channels");
        let dur_ms = (samples.len() as f64 / 2.0 * 1_000.0) / sr as f64;
        // Proves MkvReader's n_frames=1000 ticks never truncates 48,000 audio samples to 20.8 ms!
        assert!(
            (940.0..=1_080.0).contains(&dur_ms),
            "WEBM -> {target} duration {dur_ms:.2} ms (expected ~1000 ms)"
        );
        assert_has_440hz_tone(&samples, sr, ch, &format!("WEBM -> {target}"));
    }
}

#[test]
fn mkv_surround_downmix_multi_codecs_track_selection_and_tags() {
    let registry = AudioConverterRegistry::with_builtin_engines();
    let opts = AudioConversionOptions::default();

    // 1. 6-channel 5.1 A_OPUS MKV -> Stereo MP3 & Stereo FLAC
    let pcm_51 = sine_f32(24_000, 48_000, 440.0, 6); // 0.5 s 5.1
    let (head_51, pkts_51) = encode_opus_51_packets(&pcm_51, 312);
    let tracks_51 = vec![
        MkvTrackBuilder {
            number: 1,
            track_type: 1,
            flag_enabled: true,
            flag_default: true,
            codec_id: "V_MPEG4/ISO/AVC",
            codec_private: None,
            codec_delay_ns: 0,
            seek_pre_roll_ns: 0,
            sample_rate: 0.0,
            channels: 0,
            bit_depth: None,
        },
        MkvTrackBuilder {
            number: 2,
            track_type: 2,
            flag_enabled: true,
            flag_default: true,
            codec_id: "A_OPUS",
            codec_private: Some(head_51),
            codec_delay_ns: 6_500_000,
            seek_pre_roll_ns: 80_000_000,
            sample_rate: 48_000.0,
            channels: 6,
            bit_depth: None,
        },
    ];
    let blocks_51: Vec<(u8, i16, Vec<u8>)> = pkts_51
        .into_iter()
        .enumerate()
        .map(|(i, p)| (2, (i * 20) as i16, p))
        .collect();
    let mkv_opus_51 = build_mkv_container(
        "matroska",
        500.0,
        &tracks_51,
        &blocks_51,
        Some(("Surround Demo", "Studio")),
    );
    assert_eq!(detect_audio_format_from_bytes(&mkv_opus_51, Some("movie.mkv")), Some(AudioFormat::Mkv));

    let mp3_51 = convert_bytes(&registry, AudioFormat::Mkv, AudioFormat::Mp3, &mkv_opus_51, &opts);
    let (s, sr, ch, tags_s) = decode_all_f32(AudioFormat::Mp3, &mp3_51, false);
    assert_eq!(ch, 2, "5.1 MKV(Opus) -> MP3 Auto must fold to stereo");
    assert!(tags_s.is_empty(), "stripped MKV->MP3 must drop tags");
    assert_has_440hz_tone(&s, sr, ch, "MKV 5.1 Opus -> Stereo MP3");

    let keep_opts = AudioConversionOptions {
        strip_metadata: false,
        channels: AudioChannelMode::Stereo,
        ..AudioConversionOptions::default()
    };
    let flac_51 = convert_bytes(&registry, AudioFormat::Mkv, AudioFormat::Flac, &mkv_opus_51, &keep_opts);
    let (fs, fsr, fch, ftags) = decode_all_f32(AudioFormat::Flac, &flac_51, false);
    assert_eq!(fch, 2, "5.1 MKV(Opus) -> FLAC Stereo");
    assert_eq!(ftags.title.as_deref(), Some("Surround Demo"));
    assert_eq!(ftags.artist.as_deref(), Some("Studio"));
    assert_has_440hz_tone(&fs, fsr, fch, "MKV 5.1 Opus -> Stereo FLAC");

    // 2. 6-channel 5.1 A_PCM/INT/LIT 16-bit MKV -> Auto preserves 6ch FLAC, Stereo folds to 2ch MP3
    let pcm_51_i16 = f32_to_i16(&pcm_51);
    let mut pcm_51_bytes = Vec::with_capacity(pcm_51_i16.len() * 2);
    for &v in &pcm_51_i16 {
        pcm_51_bytes.extend_from_slice(&v.to_le_bytes());
    }
    let pcm_blocks: Vec<(u8, i16, Vec<u8>)> = pcm_51_bytes
        .chunks(4_096 * 12)
        .enumerate()
        .map(|(i, c)| (1, (i * 85) as i16, c.to_vec()))
        .collect();
    let mkv_pcm_51 = build_mkv_container(
        "matroska",
        500.0,
        &[MkvTrackBuilder {
            number: 1,
            track_type: 2,
            flag_enabled: true,
            flag_default: true,
            codec_id: "A_PCM/INT/LIT",
            codec_private: None,
            codec_delay_ns: 0,
            seek_pre_roll_ns: 0,
            sample_rate: 48_000.0,
            channels: 6,
            bit_depth: Some(16),
        }],
        &pcm_blocks,
        None,
    );
    let flac_6ch = convert_bytes(&registry, AudioFormat::Mkv, AudioFormat::Flac, &mkv_pcm_51, &opts);
    let (s6, sr6, ch6, _) = decode_all_f32(AudioFormat::Flac, &flac_6ch, true);
    assert_eq!((sr6, ch6), (48_000, 6), "MKV 5.1 PCM -> FLAC Auto preserves 6ch");
    assert_has_440hz_tone(&s6, sr6, ch6, "MKV 5.1 PCM -> 6ch FLAC");

    let mp3_from_pcm51 = convert_bytes(&registry, AudioFormat::Mkv, AudioFormat::Mp3, &mkv_pcm_51, &opts);
    let (s2, sr2, ch2, _) = decode_all_f32(AudioFormat::Mp3, &mp3_from_pcm51, true);
    assert_eq!(ch2, 2);
    assert_has_440hz_tone(&s2, sr2, ch2, "MKV 5.1 PCM -> Stereo MP3");

    // 3. MKV multi-codec checks: A_AAC, A_VORBIS, A_FLAC, A_MPEG/L3
    let stereo_f32 = sine_f32(24_000, 48_000, 440.0, 2);
    let wav_seed = build_wav_i16(48_000, 2, &f32_to_i16(&stereo_f32));

    // A_AAC
    let (asc, aac_pkts, _) = encode_aac_packets(&stereo_f32, 48_000, 2);
    let mkv_aac = build_mkv_container(
        "matroska",
        500.0,
        &[MkvTrackBuilder {
            number: 1,
            track_type: 2,
            flag_enabled: true,
            flag_default: true,
            codec_id: "A_AAC",
            codec_private: Some(asc),
            codec_delay_ns: 0,
            seek_pre_roll_ns: 0,
            sample_rate: 48_000.0,
            channels: 2,
            bit_depth: None,
        }],
        &aac_pkts
            .into_iter()
            .enumerate()
            .map(|(i, p)| (1, (i * 21) as i16, p))
            .collect::<Vec<_>>(),
        None,
    );
    let wav_aac = convert_bytes(&registry, AudioFormat::Mkv, AudioFormat::Wav, &mkv_aac, &opts);
    let (sa, sra, cha, _) = decode_all_f32(AudioFormat::Wav, &wav_aac, true);
    assert_eq!(cha, 2);
    assert_has_440hz_tone(&sa, sra, cha, "MKV A_AAC -> WAV");

    // A_VORBIS (extracted from WAV -> OGG)
    let ogg_bytes = convert_bytes(&registry, AudioFormat::Wav, AudioFormat::Ogg, &wav_seed, &opts);
    let mut ogg_reader = OggPacketReader::new(Cursor::new(ogg_bytes));
    let mut ogg_pkts = Vec::new();
    while let Some(pkt) = ogg_reader.read_packet().expect("ogg read") {
        ogg_pkts.push(pkt.data);
    }
    assert!(ogg_pkts.len() > 3);
    let mut vorbis_cp = Vec::new();
    vorbis_cp.push(2u8); // 3 packets - 1
    vorbis_cp.extend_from_slice(&xiph_encode_len(ogg_pkts[0].len()));
    vorbis_cp.extend_from_slice(&xiph_encode_len(ogg_pkts[1].len()));
    vorbis_cp.extend_from_slice(&ogg_pkts[0]);
    vorbis_cp.extend_from_slice(&ogg_pkts[1]);
    vorbis_cp.extend_from_slice(&ogg_pkts[2]);
    let mkv_vorbis = build_mkv_container(
        "matroska",
        500.0,
        &[MkvTrackBuilder {
            number: 1,
            track_type: 2,
            flag_enabled: true,
            flag_default: true,
            codec_id: "A_VORBIS",
            codec_private: Some(vorbis_cp),
            codec_delay_ns: 0,
            seek_pre_roll_ns: 0,
            sample_rate: 48_000.0,
            channels: 2,
            bit_depth: None,
        }],
        &ogg_pkts[3..]
            .iter()
            .enumerate()
            .map(|(i, p)| (1, (i * 20) as i16, p.clone()))
            .collect::<Vec<_>>(),
        None,
    );
    let wav_vorbis = convert_bytes(&registry, AudioFormat::Mkv, AudioFormat::Wav, &mkv_vorbis, &opts);
    let (sv, srv, chv, _) = decode_all_f32(AudioFormat::Wav, &wav_vorbis, true);
    assert_eq!(chv, 2);
    assert_has_440hz_tone(&sv, srv, chv, "MKV A_VORBIS -> WAV");

    // A_FLAC (extracted from WAV -> FLAC)
    let flac_bytes = convert_bytes(&registry, AudioFormat::Wav, AudioFormat::Flac, &wav_seed, &opts);
    let mut flac_cp = flac_bytes[..42].to_vec();
    flac_cp[4] |= 0x80; // ensure STREAMINFO marked last in CodecPrivate
    let flac_audio = &flac_bytes[42..];
    let mkv_flac = build_mkv_container(
        "matroska",
        500.0,
        &[MkvTrackBuilder {
            number: 1,
            track_type: 2,
            flag_enabled: true,
            flag_default: true,
            codec_id: "A_FLAC",
            codec_private: Some(flac_cp),
            codec_delay_ns: 0,
            seek_pre_roll_ns: 0,
            sample_rate: 48_000.0,
            channels: 2,
            bit_depth: Some(16),
        }],
        &[(1, 0, flac_audio.to_vec())],
        None,
    );
    let wav_flac = convert_bytes(&registry, AudioFormat::Mkv, AudioFormat::Wav, &mkv_flac, &opts);
    let (sf, srf, chf, _) = decode_all_f32(AudioFormat::Wav, &wav_flac, true);
    assert_eq!(chf, 2);
    assert_has_440hz_tone(&sf, srf, chf, "MKV A_FLAC -> WAV");

    // A_MPEG/L3 (extracted from WAV -> MP3)
    let mp3_bytes = convert_bytes(&registry, AudioFormat::Wav, AudioFormat::Mp3, &wav_seed, &opts);
    let mkv_mp3 = build_mkv_container(
        "matroska",
        500.0,
        &[MkvTrackBuilder {
            number: 1,
            track_type: 2,
            flag_enabled: true,
            flag_default: true,
            codec_id: "A_MPEG/L3",
            codec_private: None,
            codec_delay_ns: 0,
            seek_pre_roll_ns: 0,
            sample_rate: 48_000.0,
            channels: 2,
            bit_depth: None,
        }],
        &mp3_bytes
            .chunks(1_024)
            .enumerate()
            .map(|(i, c)| (1, (i * 20) as i16, c.to_vec()))
            .collect::<Vec<_>>(),
        None,
    );
    let wav_mp3 = convert_bytes(&registry, AudioFormat::Mkv, AudioFormat::Wav, &mkv_mp3, &opts);
    let (sm, srm, chm, _) = decode_all_f32(AudioFormat::Wav, &wav_mp3, true);
    assert_eq!(chm, 2);
    assert_has_440hz_tone(&sm, srm, chm, "MKV A_MPEG/L3 -> WAV");

    // 4. Track selection: skips unsupported A_AC3 and picks supported A_OPUS; prefers FlagDefault=1.
    let opus_pkts_440 = encode_opus_stereo_packets(&sine_f32(14_400, 48_000, 440.0, 2), 312);
    let opus_pkts_880 = encode_opus_stereo_packets(&sine_f32(14_400, 48_000, 880.0, 2), 312);
    let mut sel_blocks = Vec::new();
    sel_blocks.push((1, 0, vec![0x0B, 0x77, 0x00, 0x00])); // dummy AC-3
    for (i, p) in opus_pkts_880.into_iter().enumerate() {
        sel_blocks.push((2, (i * 20) as i16, p));
    }
    for (i, p) in opus_pkts_440.into_iter().enumerate() {
        sel_blocks.push((3, (i * 20) as i16, p));
    }
    let mkv_sel = build_mkv_container(
        "matroska",
        300.0,
        &[
            MkvTrackBuilder {
                number: 1,
                track_type: 2,
                flag_enabled: true,
                flag_default: true,
                codec_id: "A_AC3",
                codec_private: None,
                codec_delay_ns: 0,
                seek_pre_roll_ns: 0,
                sample_rate: 48_000.0,
                channels: 6,
                bit_depth: None,
            },
            MkvTrackBuilder {
                number: 2,
                track_type: 2,
                flag_enabled: true,
                flag_default: false,
                codec_id: "A_OPUS",
                codec_private: Some(build_opus_head_le(2, 312, 48_000)),
                codec_delay_ns: 6_500_000,
                seek_pre_roll_ns: 80_000_000,
                sample_rate: 48_000.0,
                channels: 2,
                bit_depth: None,
            },
            MkvTrackBuilder {
                number: 3,
                track_type: 2,
                flag_enabled: true,
                flag_default: true,
                codec_id: "A_OPUS",
                codec_private: Some(build_opus_head_le(2, 312, 48_000)),
                codec_delay_ns: 6_500_000,
                seek_pre_roll_ns: 80_000_000,
                sample_rate: 48_000.0,
                channels: 2,
                bit_depth: None,
            },
        ],
        &sel_blocks,
        None,
    );
    let wav_sel = convert_bytes(&registry, AudioFormat::Mkv, AudioFormat::Wav, &mkv_sel, &opts);
    let (ssel, srsel, chsel, _) = decode_all_f32(AudioFormat::Wav, &wav_sel, true);
    assert_has_440hz_tone(&ssel, srsel, chsel, "MKV track selection (skip AC3 + prefer FlagDefault)");
}

#[test]
fn silent_videos_unsupported_codecs_cancellation_and_corrupt_containers() {
    let registry = AudioConverterRegistry::with_builtin_engines();
    let opts = AudioConversionOptions::default();
    let limits = AudioSafetyLimits::desktop();
    let dummy_video = vec![0x01, 0x02, 0x03, 0x04];

    // Silent video-only MP4, MOV, WEBM, MKV -> NoAudioTrack
    let silent_video_track = || Mp4TrackSpec {
        id: 1,
        handler: *b"vide",
        timescale: 1_000,
        sample_delta: 33,
        sample_count: 1,
        constant_sample_size: Some(dummy_video.len() as u32),
        sample_sizes: Vec::new(),
        sample_entry: mp4_video_sample_entry(),
        edts_elst: None,
        chunk_offset_in_mdat: 0,
        enabled: true,
    };
    let silent_mp4 = assemble_isobmff(
        b"isom",
        &[b"isom", b"mp42"],
        100,
        &mut [silent_video_track()],
        std::slice::from_ref(&dummy_video),
        None,
    );
    let silent_mov = assemble_isobmff(
        b"qt  ",
        &[b"qt  "],
        100,
        &mut [silent_video_track()],
        std::slice::from_ref(&dummy_video),
        None,
    );
    let silent_mkv_track = |codec_id: &'static str| MkvTrackBuilder {
        number: 1,
        track_type: 1,
        flag_enabled: true,
        flag_default: true,
        codec_id,
        codec_private: None,
        codec_delay_ns: 0,
        seek_pre_roll_ns: 0,
        sample_rate: 0.0,
        channels: 0,
        bit_depth: None,
    };
    let silent_webm = build_mkv_container(
        "webm",
        100.0,
        &[silent_mkv_track("V_VP9")],
        &[(1, 0, dummy_video.clone())],
        None,
    );
    let silent_mkv = build_mkv_container(
        "matroska",
        100.0,
        &[silent_mkv_track("V_MPEG4/ISO/AVC")],
        &[(1, 0, dummy_video.clone())],
        None,
    );

    for (fmt, bytes) in [
        (AudioFormat::Mp4, silent_mp4),
        (AudioFormat::Mov, silent_mov),
        (AudioFormat::Webm, silent_webm),
        (AudioFormat::Mkv, silent_mkv),
    ] {
        let cancel = CancellationToken::new();
        let staging = TempJobDir::new("audio-silent-test").expect("staging");
        let ctx = AudioConversionContext {
            options: &opts,
            limits: &limits,
            cancel: &cancel,
            staging_dir: &staging,
        };
        let mut out = Vec::new();
        let err = registry
            .convert(fmt, AudioFormat::Mp3, Box::new(Cursor::new(bytes)), &mut out, &ctx)
            .expect_err("silent video must error");
        assert!(
            matches!(err, ToolkitError::NoAudioTrack { format } if format == fmt),
            "expected NoAudioTrack for {fmt}, got {err:?}"
        );
    }

    // Unsupported codecs: MP4 ac-3 & MKV A_AC3 -> UnsupportedAudioCodec mentioning AC-3
    let ac3_mp4 = assemble_isobmff(
        b"isom",
        &[b"isom", b"mp42"],
        100,
        &mut [Mp4TrackSpec {
            id: 1,
            handler: *b"soun",
            timescale: 48_000,
            sample_delta: 1_536,
            sample_count: 1,
            constant_sample_size: Some(4),
            sample_sizes: Vec::new(),
            sample_entry: mp4_audio_sample_entry(b"ac-3", 6, 16, 48_000, None),
            edts_elst: None,
            chunk_offset_in_mdat: 0,
            enabled: true,
        }],
        &[vec![0x0B, 0x77, 0x00, 0x00]],
        None,
    );
    let ac3_mkv = build_mkv_container(
        "matroska",
        100.0,
        &[MkvTrackBuilder {
            number: 1,
            track_type: 2,
            flag_enabled: true,
            flag_default: true,
            codec_id: "A_AC3",
            codec_private: None,
            codec_delay_ns: 0,
            seek_pre_roll_ns: 0,
            sample_rate: 48_000.0,
            channels: 6,
            bit_depth: None,
        }],
        &[(1, 0, vec![0x0B, 0x77, 0x00, 0x00])],
        None,
    );
    for (fmt, bytes) in [(AudioFormat::Mp4, ac3_mp4), (AudioFormat::Mkv, ac3_mkv)] {
        let cancel = CancellationToken::new();
        let staging = TempJobDir::new("audio-ac3-test").expect("staging");
        let ctx = AudioConversionContext {
            options: &opts,
            limits: &limits,
            cancel: &cancel,
            staging_dir: &staging,
        };
        let mut out = Vec::new();
        let err = registry
            .convert(fmt, AudioFormat::Wav, Box::new(Cursor::new(bytes)), &mut out, &ctx)
            .expect_err("AC-3 must fail");
        assert!(
            matches!(&err, ToolkitError::UnsupportedAudioCodec { format, codec } if *format == fmt && codec.contains("AC-3")),
            "expected AC-3 UnsupportedAudioCodec for {fmt}, got {err:?}"
        );
    }

    // Mid-stream cancellation on MP4 -> MP3 and WEBM -> WAV leaves TempJobDir clean.
    let long_pcm = sine_f32(48_000 * 2, 48_000, 440.0, 2);
    let (asc, aac_pkts, priming) = encode_aac_packets(&long_pcm, 48_000, 2);
    let aac_sizes: Vec<u32> = aac_pkts.iter().map(|p| p.len() as u32).collect();
    let aac_blob: Vec<u8> = aac_pkts.into_iter().flatten().collect();
    let long_mp4 = assemble_isobmff(
        b"isom",
        &[b"isom", b"mp42"],
        2_000,
        &mut [Mp4TrackSpec {
            id: 1,
            handler: *b"soun",
            timescale: 48_000,
            sample_delta: 1_024,
            sample_count: aac_sizes.len() as u32,
            constant_sample_size: None,
            sample_sizes: aac_sizes,
            sample_entry: mp4_audio_sample_entry(b"mp4a", 2, 16, 48_000, Some(&mp4_esds(&asc))),
            edts_elst: Some((2_000, priming as i32)),
            chunk_offset_in_mdat: 0,
            enabled: true,
        }],
        &[aac_blob],
        None,
    );
    let opus_pkts = encode_opus_stereo_packets(&long_pcm, 312);
    let long_webm = build_mkv_container(
        "webm",
        2_000.0,
        &[MkvTrackBuilder {
            number: 1,
            track_type: 2,
            flag_enabled: true,
            flag_default: true,
            codec_id: "A_OPUS",
            codec_private: Some(build_opus_head_le(2, 312, 48_000)),
            codec_delay_ns: 6_500_000,
            seek_pre_roll_ns: 80_000_000,
            sample_rate: 48_000.0,
            channels: 2,
            bit_depth: None,
        }],
        &opus_pkts
            .into_iter()
            .enumerate()
            .map(|(i, p)| (1, (i * 20) as i16, p))
            .collect::<Vec<_>>(),
        None,
    );

    for (src, dst, bytes) in [
        (AudioFormat::Mp4, AudioFormat::Mp3, long_mp4),
        (AudioFormat::Webm, AudioFormat::Wav, long_webm),
    ] {
        let cancel = CancellationToken::new();
        let staging = TempJobDir::new("audio-extract-cancel").expect("staging");
        let staging_path = staging.path().to_path_buf();
        let ctx = AudioConversionContext {
            options: &opts,
            limits: &limits,
            cancel: &cancel,
            staging_dir: &staging,
        };
        let mut out = Vec::new();
        let err = registry
            .convert_with_progress(src, dst, Box::new(Cursor::new(bytes)), &mut out, &ctx, |pct, _| {
                if pct >= 20 {
                    cancel.cancel();
                }
            })
            .expect_err("canceled extraction must fail");
        assert!(matches!(err, ToolkitError::Canceled), "expected Canceled for {src}->{dst}, got {err:?}");
        assert!(out.is_empty());
        assert_eq!(fs::read_dir(&staging_path).expect("read staging").count(), 0);
    }

    // Corrupt / truncated containers fail cleanly without panicking.
    for (fmt, bytes) in [
        (AudioFormat::Mp4, b"".as_slice()),
        (AudioFormat::Mp4, b"not an mp4".as_slice()),
        (AudioFormat::Mov, b"\x00\x00\x00\x14ftypqt  \x00\x00\x00\x00qt  ".as_slice()),
        (AudioFormat::Mkv, b"\x1A\x45\xDF\xA3\x84\x42\x82\x82".as_slice()),
        (AudioFormat::Webm, b"\x1A\x45\xDF\xA3\x88\x42\x82\x84webm".as_slice()),
    ] {
        let cancel = CancellationToken::new();
        let staging = TempJobDir::new("audio-extract-corrupt").expect("staging");
        let ctx = AudioConversionContext {
            options: &opts,
            limits: &limits,
            cancel: &cancel,
            staging_dir: &staging,
        };
        let mut out = Vec::new();
        let err = registry
            .convert(fmt, AudioFormat::Wav, Box::new(Cursor::new(bytes.to_vec())), &mut out, &ctx)
            .expect_err("corrupt container must fail");
        assert!(
            matches!(
                err,
                ToolkitError::MalformedAudio { .. }
                    | ToolkitError::UnsupportedAudioCodec { .. }
                    | ToolkitError::NoAudioTrack { .. }
            ),
            "unexpected error for corrupt {fmt}: {err:?}"
        );
    }
}
