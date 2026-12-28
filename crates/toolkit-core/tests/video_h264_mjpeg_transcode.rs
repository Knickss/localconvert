use std::f32::consts::TAU;
use std::fs;
use std::io::Cursor;

use heifer_hevc_enc::encoder::{
    encode_picture, encode_picture16, EncoderConfig as HevcEncoderConfig, Planes, Planes16,
    SpeedPreset,
};
use rusty_aac::{audio_specific_config_bytes, AacEncoder, AacEncoderConfig, Error as AacError};
use rusty_h264::{Decoder as H264Decoder, Encoder as H264Encoder, EncoderConfig as H264EncoderConfig, YuvFrame};
use rusty_opus::{Application, OpusEncoder};

use toolkit_core::engines::audio::{
    AudioConversionContext, AudioConversionOptions, AudioConverterRegistry, AudioSafetyLimits,
};
use toolkit_core::engines::video::codecs::mjpeg::MjpegFrameDecoder;
use toolkit_core::engines::video::containers::avi::{AviDemuxer, AviMuxer};
use toolkit_core::engines::video::containers::ebml::{MkvDemuxer, MkvMuxer};
use toolkit_core::engines::video::containers::isobmff::{MovMuxer, Mp4Demuxer, Mp4Muxer};
use toolkit_core::engines::video::frame::{
    rgb24_to_yuv420, rgba_to_yuv420, yuv420_from_u16_planes, yuv420_to_rgb24, yuv420_to_rgba,
    ColorMatrix,
};
use toolkit_core::engines::video::nal_bitstream::{
    annexb_sample_to_avcc, avcc_sample_to_annexb, AvccConfig,
};
use toolkit_core::engines::video::transform::{
    compute_target_dimensions, rotate_rgba, rotate_yuv420, validate_video_input,
};
use toolkit_core::engines::video::{
    AudioTrackConfig, DemuxedPacket, RgbaFrame, TrackKind, VideoConversionContext,
    VideoConversionOptions, VideoConverterRegistry, VideoDemuxer, VideoFrameDecoder, VideoMuxer,
    VideoQualityPreset, VideoResolutionPreset, VideoSafetyLimits, VideoTrackConfig, VideoTrimRange,
    Yuv420Frame,
};
use toolkit_core::engines::CancellationToken;
use toolkit_core::error::ToolkitError;
use toolkit_core::formats::{
    detect_video_format_from_bytes, probe_video_header_from_bytes, AudioCodecSummary, AudioFormat,
    VideoCodecId, VideoFormat,
};
use toolkit_core::io::TempJobDir;

// ---------------------------------------------------------------------------
// Helpers & Programmatic Fixture Builders
// ---------------------------------------------------------------------------

fn with_video_ctx<F: FnOnce(&VideoConversionContext<'_>, &TempJobDir)>(
    options: VideoConversionOptions,
    f: F,
) {
    let staging = TempJobDir::new("video-p4-test").expect("staging dir");
    let limits = VideoSafetyLimits::desktop();
    let cancel = CancellationToken::new();
    let ctx = VideoConversionContext {
        options: &options,
        limits: &limits,
        cancel: &cancel,
        staging_dir: &staging,
    };
    f(&ctx, &staging);
}

fn generate_sine_pcm(sample_rate: u32, channels: usize, frames: usize, freq_hz: f32) -> Vec<f32> {
    let mut out = Vec::with_capacity(frames * channels);
    for i in 0..frames {
        let s = (TAU * freq_hz * (i as f32) / (sample_rate as f32)).sin() * 0.4;
        for _ in 0..channels {
            out.push(s);
        }
    }
    out
}

fn encode_aac_packets(sample_rate: u32, channels: u8, frames: usize) -> (Vec<u8>, Vec<Vec<u8>>) {
    let ch = channels as usize;
    let pcm = generate_sine_pcm(sample_rate, ch, frames, 440.0);
    let mut enc = AacEncoder::new(AacEncoderConfig {
        bitrate_bps: 128_000,
        ..Default::default()
    });
    enc.set_streaming(true);
    enc.push_pcm(&pcm, channels as u16, sample_rate)
        .expect("aac push");
    enc.finish();
    let mut packets = Vec::new();
    loop {
        match enc.next_packet() {
            Ok(p) => packets.push(p.data),
            Err(AacError::Again) | Err(AacError::Eof) => break,
            Err(e) => panic!("aac encode err: {e}"),
        }
    }
    let asc = audio_specific_config_bytes(sample_rate, channels as u16);
    (asc, packets)
}

fn encode_opus_packets(sample_rate: u32, channels: u8, num_frames_20ms: usize) -> (Vec<u8>, Vec<Vec<u8>>) {
    let ch = channels as usize;
    let pcm = generate_sine_pcm(sample_rate, ch, num_frames_20ms * 960 + 312, 440.0);
    let mut enc = OpusEncoder::new(48_000, ch, Application::Audio).expect("opus encoder");
    enc.bitrate_bps = 128_000;
    let mut packets = Vec::new();
    let mut buf = [0u8; 4_000];
    for i in 0..num_frames_20ms {
        let start = i * 960 * ch;
        let end = start + 960 * ch;
        let n = enc.encode(&pcm[start..end], 960, &mut buf).expect("opus encode");
        packets.push(buf[..n].to_vec());
    }
    let mut head = Vec::with_capacity(19);
    head.extend_from_slice(b"OpusHead");
    head.push(1);
    head.push(channels);
    head.extend_from_slice(&312u16.to_le_bytes());
    head.extend_from_slice(&sample_rate.to_le_bytes());
    head.extend_from_slice(&0i16.to_le_bytes());
    head.push(0);
    (head, packets)
}

fn rms_energy_of_wav(wav_bytes: &[u8]) -> (f32, u64) {
    let mut cursor = Cursor::new(wav_bytes);
    let reader = hound::WavReader::new(&mut cursor).expect("parse wav");
    let spec = reader.spec();
    let mut sum_sq = 0.0f64;
    let mut count = 0u64;
    for s in reader.into_samples::<i16>() {
        let v = (s.expect("wav sample") as f64) / 32_768.0;
        sum_sq += v * v;
        count += 1;
    }
    let frames = count / (spec.channels.max(1) as u64);
    let duration_ms = frames.saturating_mul(1_000) / (spec.sample_rate.max(1) as u64);
    let rms = if count == 0 {
        0.0
    } else {
        (sum_sq / (count as f64)).sqrt() as f32
    };
    (rms, duration_ms)
}

fn make_quadrant_rgb24(width: u32, height: u32) -> Vec<u8> {
    let mut rgb = Vec::with_capacity((width * height * 3) as usize);
    for y in 0..height {
        for x in 0..width {
            let color = match (x < width / 2, y < height / 2) {
                (true, true) => [230, 30, 30],   // Top-left: Red
                (false, true) => [30, 210, 40],  // Top-right: Green
                (true, false) => [30, 60, 230],  // Bottom-left: Blue
                (false, false) => [235, 225, 30], // Bottom-right: Yellow
            };
            rgb.extend_from_slice(&color);
        }
    }
    rgb
}

fn make_textured_yuv(width: u32, height: u32, frame_idx: u32) -> YuvFrame {
    let w = width as usize;
    let h = height as usize;
    let cw = w / 2;
    let ch = h / 2;
    let mut y = vec![0u8; w * h];
    let mut u = vec![128u8; cw * ch];
    let mut v = vec![128u8; cw * ch];
    let shift = frame_idx.wrapping_mul(13) as usize;
    for row in 0..h {
        for col in 0..w {
            let checker = (((row + shift) / 8) ^ ((col + shift) / 8)) & 1;
            let wave = (((row * 5 + col * 3 + shift * 7) % 120) as u8).saturating_add(40);
            y[row * w + col] = if checker == 0 { wave } else { 220u8.saturating_sub(wave / 2) };
        }
    }
    for row in 0..ch {
        for col in 0..cw {
            u[row * cw + col] = (80 + ((col + shift) % 90)) as u8;
            v[row * cw + col] = (80 + ((row + shift) % 90)) as u8;
        }
    }
    YuvFrame { width: w, height: h, y, u, v }
}

fn make_solid_yuv(width: u32, height: u32, y_val: u8, u_val: u8, v_val: u8) -> YuvFrame {
    let w = width as usize;
    let h = height as usize;
    YuvFrame {
        width: w,
        height: h,
        y: vec![y_val; w * h],
        u: vec![u_val; (w / 2) * (h / 2)],
        v: vec![v_val; (w / 2) * (h / 2)],
    }
}

fn encode_h264_avcc_frames(
    frames: &[YuvFrame],
    fps: f64,
    qp: u8,
) -> (Vec<u8>, Vec<(Vec<u8>, bool)>) {
    let w = frames[0].width;
    let h = frames[0].height;
    let mut cfg = H264EncoderConfig::new(w, h);
    cfg.qp = qp;
    cfg.gop_size = 10;
    cfg.mbtree = false;
    cfg.bframes = 0;
    cfg.scenecut = 0;
    cfg.framerate = fps as f32;
    let mut enc = H264Encoder::new(cfg).expect("h264 encoder");
    let mut avcc_bytes = Vec::new();
    let mut encoded = Vec::new();

    for frame in frames {
        let annexb = enc.try_encode(frame).expect("encode frame");
        let res = annexb_sample_to_avcc(&annexb, 4, true).expect("annexb to avcc");
        if avcc_bytes.is_empty() && !res.sps_list.is_empty() {
            let sps_refs: Vec<&[u8]> = res.sps_list.iter().map(Vec::as_slice).collect();
            let pps_refs: Vec<&[u8]> = res.pps_list.iter().map(Vec::as_slice).collect();
            avcc_bytes = AvccConfig::from_sps_pps(&sps_refs, &pps_refs, 4)
                .expect("avcc")
                .to_bytes()
                .expect("avcc bytes");
        }
        encoded.push((res.data, res.is_keyframe));
    }
    let _ = enc.try_flush().expect("flush");
    (avcc_bytes, encoded)
}

fn build_h264_isobmff(
    format: VideoFormat,
    rotation_degrees: u16,
    frames: &[YuvFrame],
    fps: f64,
    audio_cfg: Option<&AudioTrackConfig>,
    audio_packets: &[DemuxedPacket],
) -> Vec<u8> {
    let w = frames[0].width as u32;
    let h = frames[0].height as u32;
    let (avcc, encoded) = encode_h264_avcc_frames(frames, fps, 24);
    let dur_us = (1_000_000.0 / fps).round() as i64;
    let vcfg = VideoTrackConfig {
        codec: VideoCodecId::H264,
        coded_width: w,
        coded_height: h,
        rotation_degrees,
        fps: Some(fps),
        timescale: 90_000,
        codec_config: avcc,
    };
    let mut out = Vec::new();
    with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
        let muxer: Box<dyn VideoMuxer> = if format == VideoFormat::Mov {
            Box::new(MovMuxer)
        } else {
            Box::new(Mp4Muxer)
        };
        let mut stream = muxer.open(&vcfg, audio_cfg, &mut out, ctx).expect("open mux");
        for (i, (data, is_kf)) in encoded.into_iter().enumerate() {
            stream
                .write_packet(
                    &DemuxedPacket {
                        track: TrackKind::Video,
                        pts_us: (i as i64) * dur_us,
                        dts_us: (i as i64) * dur_us,
                        duration_us: Some(dur_us as u64),
                        is_keyframe: is_kf,
                        data,
                    },
                    ctx,
                )
                .expect("write v");
        }
        for pkt in audio_packets {
            stream.write_packet(pkt, ctx).expect("write a");
        }
        stream.finish(ctx).expect("finish");
    });
    out
}

fn build_h264_mkv(
    frames: &[YuvFrame],
    fps: f64,
    audio_cfg: Option<&AudioTrackConfig>,
    audio_packets: &[DemuxedPacket],
) -> Vec<u8> {
    let w = frames[0].width as u32;
    let h = frames[0].height as u32;
    let (avcc, encoded) = encode_h264_avcc_frames(frames, fps, 24);
    let dur_us = (1_000_000.0 / fps).round() as i64;
    let vcfg = VideoTrackConfig {
        codec: VideoCodecId::H264,
        coded_width: w,
        coded_height: h,
        rotation_degrees: 0,
        fps: Some(fps),
        timescale: 1_000_000,
        codec_config: avcc,
    };
    let mut out = Vec::new();
    with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
        let mut stream = MkvMuxer.open(&vcfg, audio_cfg, &mut out, ctx).expect("open mkv");
        for (i, (data, is_kf)) in encoded.into_iter().enumerate() {
            stream
                .write_packet(
                    &DemuxedPacket {
                        track: TrackKind::Video,
                        pts_us: (i as i64) * dur_us,
                        dts_us: (i as i64) * dur_us,
                        duration_us: Some(dur_us as u64),
                        is_keyframe: is_kf,
                        data,
                    },
                    ctx,
                )
                .expect("write v");
        }
        for pkt in audio_packets {
            stream.write_packet(pkt, ctx).expect("write a");
        }
        stream.finish(ctx).expect("finish mkv");
    });
    out
}

fn encode_h264_raw_annexb(frames: &[YuvFrame], fps: f64) -> Vec<Vec<u8>> {
    let w = frames[0].width;
    let h = frames[0].height;
    let mut cfg = H264EncoderConfig::new(w, h);
    cfg.qp = 25;
    cfg.gop_size = 5;
    cfg.mbtree = false;
    cfg.bframes = 0;
    cfg.scenecut = 0;
    cfg.framerate = fps as f32;
    let mut enc = H264Encoder::new(cfg).expect("h264 encoder");
    let mut out: Vec<Vec<u8>> = frames
        .iter()
        .map(|f| enc.try_encode(f).expect("encode"))
        .collect();
    let _ = enc.try_flush();
    for au in &mut out {
        if au.is_empty() {
            au.extend_from_slice(&[0, 0, 0, 1, 0x09, 0xF0]);
        }
    }
    out
}

fn build_ts_with_h264(frames: &[YuvFrame], fps: f64) -> Vec<u8> {
    let aus = encode_h264_raw_annexb(frames, fps);
    let step_90k = (90_000.0 / fps).round() as u64;
    let mut out = Vec::new();
    let mut cc_pat = 0u8;
    let mut cc_pmt = 0u8;
    let mut cc_vid = 0u8;

    let push_ts_psi = |buf: &mut Vec<u8>, pid: u16, cc: &mut u8, section: &[u8]| {
        let mut pkt = [0xFFu8; 188];
        pkt[0] = 0x47;
        pkt[1] = 0x40 | ((pid >> 8) as u8 & 0x1F);
        pkt[2] = pid as u8;
        pkt[3] = 0x10 | (*cc & 0x0F);
        *cc = (*cc + 1) & 0x0F;
        pkt[4] = 0; // pointer_field
        pkt[5..5 + section.len()].copy_from_slice(section);
        buf.extend_from_slice(&pkt);
    };

    let encode_pts = |ts: u64| -> [u8; 5] {
        [
            0x21 | ((((ts >> 30) & 0x07) as u8) << 1),
            ((ts >> 22) & 0xFF) as u8,
            0x01 | ((((ts >> 15) & 0x7F) as u8) << 1),
            ((ts >> 7) & 0xFF) as u8,
            0x01 | (((ts & 0x7F) as u8) << 1),
        ]
    };

    // PAT -> PMT PID 0x0100
    let pat = [
        0x00, 0xB0, 0x0D, 0x00, 0x01, 0xC1, 0x00, 0x00, 0x00, 0x01, 0xE1, 0x00, 0x00, 0x00, 0x00,
        0x00,
    ];
    // PMT -> H.264 PID 0x0101 (stream_type 0x1B)
    let pmt = [
        0x02, 0xB0, 0x12, 0x00, 0x01, 0xC1, 0x00, 0x00, 0xE1, 0x01, 0xF0, 0x00, 0x1B, 0xE1, 0x01,
        0xF0, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];
    push_ts_psi(&mut out, 0x0000, &mut cc_pat, &pat);
    push_ts_psi(&mut out, 0x0100, &mut cc_pmt, &pmt);

    for (idx, au) in aus.iter().enumerate() {
        let mut pes = Vec::with_capacity(14 + au.len());
        pes.extend_from_slice(&[0x00, 0x00, 0x01, 0xE0, 0x00, 0x00, 0x80, 0x80, 0x05]);
        pes.extend_from_slice(&encode_pts((idx as u64) * step_90k));
        pes.extend_from_slice(au);

        let mut offset = 0usize;
        let mut first = true;
        while offset < pes.len() {
            let mut pkt = [0xFFu8; 188];
            pkt[0] = 0x47;
            pkt[1] = (if first { 0x40 } else { 0x00 }) | 0x01;
            pkt[2] = 0x01;
            let rem = pes.len() - offset;
            if rem >= 184 {
                pkt[3] = 0x10 | (cc_vid & 0x0F);
                pkt[4..188].copy_from_slice(&pes[offset..offset + 184]);
                offset += 184;
            } else {
                let stuff_len = 183 - rem;
                pkt[3] = 0x30 | (cc_vid & 0x0F);
                pkt[4] = stuff_len as u8;
                if stuff_len > 0 {
                    pkt[5] = 0x00;
                }
                pkt[5 + stuff_len..188].copy_from_slice(&pes[offset..]);
                offset = pes.len();
            }
            cc_vid = (cc_vid + 1) & 0x0F;
            out.extend_from_slice(&pkt);
            first = false;
        }
    }
    out
}

fn push_flv_tag(buf: &mut Vec<u8>, tag_type: u8, dts_ms: u32, payload: &[u8]) {
    let sz = payload.len() as u32;
    buf.push(tag_type);
    buf.push((sz >> 16) as u8);
    buf.push((sz >> 8) as u8);
    buf.push(sz as u8);
    buf.push((dts_ms >> 16) as u8);
    buf.push((dts_ms >> 8) as u8);
    buf.push(dts_ms as u8);
    buf.push((dts_ms >> 24) as u8);
    buf.extend_from_slice(&[0, 0, 0]);
    buf.extend_from_slice(payload);
    let prev_size = 11u32 + sz;
    buf.extend_from_slice(&prev_size.to_be_bytes());
}

fn build_flv_with_h264(frames: &[YuvFrame], fps: f64) -> Vec<u8> {
    let (avcc, encoded) = encode_h264_avcc_frames(frames, fps, 25);
    let step_ms = (1_000.0 / fps).round() as u32;
    let mut out = Vec::new();
    out.extend_from_slice(b"FLV\x01\x01\x00\x00\x00\x09\x00\x00\x00\x00");

    let mut seq = vec![0x17, 0x00, 0x00, 0x00, 0x00];
    seq.extend_from_slice(&avcc);
    push_flv_tag(&mut out, 9, 0, &seq);

    for (idx, (sample, is_kf)) in encoded.into_iter().enumerate() {
        let mut tag = Vec::with_capacity(5 + sample.len());
        tag.push(if is_kf { 0x17 } else { 0x27 });
        tag.push(0x01);
        tag.extend_from_slice(&[0, 0, 0]);
        tag.extend_from_slice(&sample);
        push_flv_tag(&mut out, 9, (idx as u32) * step_ms, &tag);
    }
    out
}

fn build_raw_dib_avi(width: u32, height: u32, compression: &[u8; 4], bit_count: u16, bottom_up: bool, frame_payloads: &[Vec<u8>], fps: u32) -> Vec<u8> {
    let push_chunk = |out: &mut Vec<u8>, id: &[u8; 4], payload: &[u8]| {
        out.extend_from_slice(id);
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(payload);
        if (payload.len() & 1) != 0 {
            out.push(0);
        }
    };

    let mut avih = [0u8; 56];
    let us_per_frame = 1_000_000u32 / fps.max(1);
    avih[0..4].copy_from_slice(&us_per_frame.to_le_bytes());
    avih[12..16].copy_from_slice(&0x10u32.to_le_bytes());
    avih[16..20].copy_from_slice(&(frame_payloads.len() as u32).to_le_bytes());
    avih[24..28].copy_from_slice(&1u32.to_le_bytes());
    avih[32..36].copy_from_slice(&width.to_le_bytes());
    avih[36..40].copy_from_slice(&height.to_le_bytes());

    let mut strh = [0u8; 56];
    strh[0..4].copy_from_slice(b"vids");
    strh[4..8].copy_from_slice(compression);
    strh[20..24].copy_from_slice(&1u32.to_le_bytes());
    strh[24..28].copy_from_slice(&fps.to_le_bytes());
    strh[32..36].copy_from_slice(&(frame_payloads.len() as u32).to_le_bytes());

    let mut bih = [0u8; 40];
    bih[0..4].copy_from_slice(&40u32.to_le_bytes());
    bih[4..8].copy_from_slice(&(width as i32).to_le_bytes());
    let h_signed = if bottom_up { height as i32 } else { -(height as i32) };
    bih[8..12].copy_from_slice(&h_signed.to_le_bytes());
    bih[12..14].copy_from_slice(&1u16.to_le_bytes());
    bih[14..16].copy_from_slice(&bit_count.to_le_bytes());
    bih[16..20].copy_from_slice(compression);

    let mut strl = b"strl".to_vec();
    push_chunk(&mut strl, b"strh", &strh);
    push_chunk(&mut strl, b"strf", &bih);

    let mut hdrl = b"hdrl".to_vec();
    push_chunk(&mut hdrl, b"avih", &avih);
    push_chunk(&mut hdrl, b"LIST", &strl);

    let mut movi = b"movi".to_vec();
    for p in frame_payloads {
        push_chunk(&mut movi, b"00dc", p);
    }

    let mut body = b"AVI ".to_vec();
    push_chunk(&mut body, b"LIST", &hdrl);
    push_chunk(&mut body, b"LIST", &movi);

    let mut riff = Vec::with_capacity(8 + body.len());
    riff.extend_from_slice(b"RIFF");
    riff.extend_from_slice(&(body.len() as u32).to_le_bytes());
    riff.extend_from_slice(&body);
    riff
}

fn box_wrap(box_type: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
    out.extend_from_slice(box_type);
    out.extend_from_slice(payload);
    out
}

fn build_hevc_mp4(bit_depth: u8, width: u32, height: u32, luma_samples: &[u8]) -> Vec<u8> {
    let cw = (width / 2) as usize;
    let ch = (height / 2) as usize;
    let cfg = HevcEncoderConfig::default()
        .with_qp(22)
        .with_speed(SpeedPreset::Fastest)
        .with_full_range(false)
        .with_threads(1);

    let mut vps_list = Vec::new();
    let mut sps_list = Vec::new();
    let mut pps_list = Vec::new();
    let mut samples = Vec::new();

    for &y_fill in luma_samples {
        let pic = if bit_depth == 10 {
            let y10 = vec![(y_fill as u16) << 2; (width * height) as usize];
            let u10 = vec![512u16; cw * ch];
            let v10 = vec![512u16; cw * ch];
            encode_picture16(
                width,
                height,
                Planes16 {
                    y: &y10,
                    chroma: Some((&u10, &v10)),
                    bit_depth: 10,
                },
                &cfg,
            )
            .expect("encode hevc 10-bit")
        } else {
            let y8 = vec![y_fill; (width * height) as usize];
            let u8c = vec![128u8; cw * ch];
            let v8c = vec![128u8; cw * ch];
            encode_picture(
                width,
                height,
                Planes {
                    y: &y8,
                    chroma: Some((&u8c, &v8c)),
                },
                &cfg,
            )
            .expect("encode hevc 8-bit")
        };

        if vps_list.is_empty() {
            for ps in &pic.parameter_sets {
                match (ps[0] >> 1) & 0x3F {
                    32 => vps_list.push(ps.clone()),
                    33 => sps_list.push(ps.clone()),
                    34 => pps_list.push(ps.clone()),
                    _ => {}
                }
            }
        }
        let mut sample = Vec::new();
        for sl in &pic.slices {
            sample.extend_from_slice(&(sl.len() as u32).to_be_bytes());
            sample.extend_from_slice(sl);
        }
        samples.push(sample);
    }

    // Build minimal valid hvcC (23-byte header + VPS/SPS/PPS arrays).
    let mut hvcc = vec![0u8; 23];
    hvcc[0] = 1; // configurationVersion
    hvcc[21] = 0xFF; // nal_length_size = 4
    hvcc[22] = 3; // numOfArrays
    for (nt, list) in [(32u8, &vps_list), (33u8, &sps_list), (34u8, &pps_list)] {
        hvcc.push(0x80 | nt);
        hvcc.extend_from_slice(&(list.len() as u16).to_be_bytes());
        for nal in list {
            hvcc.extend_from_slice(&(nal.len() as u16).to_be_bytes());
            hvcc.extend_from_slice(nal);
        }
    }

    let mut mdat_payload = Vec::new();
    let mut offsets = Vec::new();
    let mut sizes = Vec::new();
    for s in &samples {
        offsets.push(mdat_payload.len() as u32);
        sizes.push(s.len() as u32);
        mdat_payload.extend_from_slice(s);
    }

    let build_moov = |mdat_data_off: u32| -> Vec<u8> {
        let mut mvhd = vec![0u8; 100];
        mvhd[12..16].copy_from_slice(&1_000u32.to_be_bytes());
        mvhd[16..20].copy_from_slice(&((sizes.len() as u32) * 100).to_be_bytes());
        mvhd[20..24].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        mvhd[24..26].copy_from_slice(&0x0100u16.to_be_bytes());
        mvhd[36..40].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        mvhd[52..56].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        mvhd[68..72].copy_from_slice(&0x4000_0000u32.to_be_bytes());
        mvhd[96..100].copy_from_slice(&2u32.to_be_bytes());

        let mut tkhd = vec![0u8; 84];
        tkhd[3] = 3;
        tkhd[12..16].copy_from_slice(&1u32.to_be_bytes());
        tkhd[20..24].copy_from_slice(&((sizes.len() as u32) * 100).to_be_bytes());
        tkhd[40..44].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        tkhd[56..60].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        tkhd[72..76].copy_from_slice(&0x4000_0000u32.to_be_bytes());
        tkhd[76..80].copy_from_slice(&(width << 16).to_be_bytes());
        tkhd[80..84].copy_from_slice(&(height << 16).to_be_bytes());

        let mut mdhd = vec![0u8; 24];
        mdhd[12..16].copy_from_slice(&1_000u32.to_be_bytes());
        mdhd[16..20].copy_from_slice(&((sizes.len() as u32) * 100).to_be_bytes());
        let mut hdlr = vec![0u8; 25];
        hdlr[8..12].copy_from_slice(b"vide");

        let mut hvc1 = vec![0u8; 78];
        hvc1[6..8].copy_from_slice(&1u16.to_be_bytes());
        hvc1[24..26].copy_from_slice(&(width as u16).to_be_bytes());
        hvc1[26..28].copy_from_slice(&(height as u16).to_be_bytes());
        hvc1[74..76].copy_from_slice(&24u16.to_be_bytes());
        hvc1.extend_from_slice(&box_wrap(b"hvcC", &hvcc));

        let mut stsd_p = vec![0u8; 8];
        stsd_p[4..8].copy_from_slice(&1u32.to_be_bytes());
        stsd_p.extend_from_slice(&box_wrap(b"hvc1", &hvc1));

        let mut stts = vec![0u8; 16];
        stts[4..8].copy_from_slice(&1u32.to_be_bytes());
        stts[8..12].copy_from_slice(&(sizes.len() as u32).to_be_bytes());
        stts[12..16].copy_from_slice(&100u32.to_be_bytes());

        let mut stsc = vec![0u8; 20];
        stsc[4..8].copy_from_slice(&1u32.to_be_bytes());
        stsc[8..12].copy_from_slice(&1u32.to_be_bytes());
        stsc[12..16].copy_from_slice(&1u32.to_be_bytes());
        stsc[16..20].copy_from_slice(&1u32.to_be_bytes());

        let mut stsz = vec![0u8; 12];
        stsz[8..12].copy_from_slice(&(sizes.len() as u32).to_be_bytes());
        for sz in &sizes {
            stsz.extend_from_slice(&sz.to_be_bytes());
        }

        let mut stco = vec![0u8; 8];
        stco[4..8].copy_from_slice(&(offsets.len() as u32).to_be_bytes());
        for off in &offsets {
            stco.extend_from_slice(&(mdat_data_off + off).to_be_bytes());
        }

        let stbl = box_wrap(
            b"stbl",
            &[
                box_wrap(b"stsd", &stsd_p),
                box_wrap(b"stts", &stts),
                box_wrap(b"stsc", &stsc),
                box_wrap(b"stsz", &stsz),
                box_wrap(b"stco", &stco),
            ]
            .concat(),
        );
        let minf = box_wrap(b"minf", &[box_wrap(b"vmhd", &[0; 12]), stbl].concat());
        let mdia = box_wrap(
            b"mdia",
            &[box_wrap(b"mdhd", &mdhd), box_wrap(b"hdlr", &hdlr), minf].concat(),
        );
        let trak = box_wrap(b"trak", &[box_wrap(b"tkhd", &tkhd), mdia].concat());
        box_wrap(b"moov", &[box_wrap(b"mvhd", &mvhd), trak].concat())
    };

    let ftyp = box_wrap(b"ftyp", b"qt  \x00\x00\x02\x00qt  ");
    let moov_len = build_moov(0).len() as u32;
    let moov = build_moov(ftyp.len() as u32 + moov_len + 8);
    let mdat = box_wrap(b"mdat", &mdat_payload);
    [ftyp, moov, mdat].concat()
}

fn decode_first_rgb_from_h264_container(demuxer: &dyn VideoDemuxer, bytes: &[u8]) -> (u32, u32, Vec<u8>) {
    let mut first_rgb = None;
    let mut dims = (0u32, 0u32);
    with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
        let mut stream = demuxer
            .open(Box::new(Cursor::new(bytes.to_vec())), ctx)
            .expect("open h264 container");
        let vcfg = stream.info().video_track.clone().expect("video track");
        let avcc = AvccConfig::parse(&vcfg.codec_config).expect("avcc");
        let mut dec = H264Decoder::new();
        while let Some(pkt) = stream.next_packet(ctx).expect("packet") {
            if pkt.track != TrackKind::Video {
                continue;
            }
            let annexb = avcc_sample_to_annexb(&pkt.data, &avcc, true).expect("to annexb");
            if let Some(frame) = dec.decode(&annexb).expect("decode h264") {
                dims = (frame.width as u32, frame.height as u32);
                let yuv = Yuv420Frame {
                    width: dims.0,
                    height: dims.1,
                    y_plane: frame.y,
                    u_plane: frame.u,
                    v_plane: frame.v,
                    y_stride: frame.width,
                    u_stride: frame.width / 2,
                    v_stride: frame.width / 2,
                    pts_us: 0,
                    duration_us: None,
                };
                first_rgb = Some(yuv420_to_rgb24(&yuv, ColorMatrix::Bt601).expect("rgb"));
                break;
            }
        }
    });
    (dims.0, dims.1, first_rgb.expect("decoded first frame"))
}

fn decode_first_rgb_from_avi(avi_bytes: &[u8]) -> (u32, u32, Vec<u8>) {
    let mut first_rgb = None;
    let mut dims = (0u32, 0u32);
    with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
        let mut stream = AviDemuxer
            .open(Box::new(Cursor::new(avi_bytes.to_vec())), ctx)
            .expect("open avi");
        let vcfg = stream.info().video_track.clone().expect("video track");
        let mut dec = MjpegFrameDecoder.open(&vcfg, ctx).expect("mjpeg dec");
        while let Some(pkt) = stream.next_packet(ctx).expect("packet") {
            if pkt.track != TrackKind::Video {
                continue;
            }
            let frames = dec.push_packet(&pkt, ctx).expect("decode mjpeg");
            if let Some(frame) = frames.into_iter().next() {
                dims = (frame.width, frame.height);
                first_rgb = Some(yuv420_to_rgb24(&frame, ColorMatrix::Bt601).expect("rgb"));
                break;
            }
        }
    });
    (dims.0, dims.1, first_rgb.expect("decoded first avi frame"))
}

fn total_video_payload_bytes(demuxer: &dyn VideoDemuxer, bytes: &[u8]) -> (usize, usize) {
    let mut count = 0usize;
    let mut total = 0usize;
    with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
        let mut stream = demuxer
            .open(Box::new(Cursor::new(bytes.to_vec())), ctx)
            .expect("open demux");
        while let Some(pkt) = stream.next_packet(ctx).expect("next pkt") {
            if pkt.track == TrackKind::Video {
                count += 1;
                total += pkt.data.len();
            }
        }
    });
    (count, total)
}

fn sample_pixel(rgb: &[u8], width: u32, x: u32, y: u32) -> [u8; 3] {
    let idx = ((y * width + x) * 3) as usize;
    [rgb[idx], rgb[idx + 1], rgb[idx + 2]]
}

fn assert_rgb_near(actual: [u8; 3], expected: [u8; 3], tol: i32, label: &str) {
    for ch in 0..3 {
        let diff = (actual[ch] as i32 - expected[ch] as i32).abs();
        assert!(
            diff <= tol,
            "{label}: channel {ch} actual={actual:?} expected={expected:?} (diff={diff} > {tol})"
        );
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn frame_color_rotation_downscale_and_safety_limits() {
    let limits = VideoSafetyLimits::desktop();

    // BT.601 & BT.709 round-trip accuracy using uniform 2x2 chroma blocks (lossless under 4:2:0)
    for matrix in [ColorMatrix::Bt601, ColorMatrix::Bt709] {
        let block_colors = [[200u8, 40, 60], [40, 190, 50], [30, 70, 210], [235, 220, 40]];
        let mut rgb = Vec::with_capacity(4 * 4 * 3);
        for y in 0..4usize {
            for x in 0..4usize {
                let c = block_colors[(y / 2) * 2 + (x / 2)];
                rgb.extend_from_slice(&c);
            }
        }
        let yuv = rgb24_to_yuv420(4, 4, &rgb, matrix, 0, None, &limits).expect("rgb->yuv");
        let back = yuv420_to_rgb24(&yuv, matrix).expect("yuv->rgb");
        for i in 0..16 {
            assert_rgb_near(
                [back[i * 3], back[i * 3 + 1], back[i * 3 + 2]],
                [rgb[i * 3], rgb[i * 3 + 1], rgb[i * 3 + 2]],
                4,
                "rgb round-trip",
            );
        }
    }

    // 10-bit full-range u16 plane downshift & studio-range normalization
    let y10 = [1023u16; 16];
    let u10 = [512u16; 4];
    let v10 = [512u16; 4];
    let yuv10 = yuv420_from_u16_planes(4, 4, &y10, &u10, &v10, 4, 2, 2, 10, 10, 1, true, 0, None, &limits)
        .expect("u16->yuv");
    assert_eq!(yuv10.y_plane[0], 235);
    assert_eq!(yuv10.u_plane[0], 128);

    // Quadrant rotation (90° CW, 180°, 270° CW)
    let quad_rgb = make_quadrant_rgb24(64, 32);
    let mut quad_rgba = Vec::with_capacity(64 * 32 * 4);
    for px in quad_rgb.as_chunks::<3>().0 {
        quad_rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
    }
    let rf = RgbaFrame::new(64, 32, quad_rgba, 0).expect("rgba frame");
    let r90 = rotate_rgba(&rf, 90).expect("rot90");
    assert_eq!((r90.width, r90.height), (32, 64));
    // Old top-left (Red) -> new top-right
    assert_eq!(r90.pixels[30 * 4], 230);
    let r180 = rotate_rgba(&rf, 180).expect("rot180");
    assert_eq!((r180.width, r180.height), (64, 32));
    // Old top-left (Red) -> new bottom-right
    assert_eq!(r180.pixels[(31 * 64 + 63) * 4], 230);
    let r270 = rotate_rgba(&rf, 270).expect("rot270");
    assert_eq!((r270.width, r270.height), (32, 64));
    // Old top-left (Red) -> new bottom-left
    assert_eq!(r270.pixels[(63 * 32) * 4], 230);

    let yuv_q = rgba_to_yuv420(&rf, ColorMatrix::Bt601).expect("rgba->yuv");
    let y90 = rotate_yuv420(&yuv_q, 90).expect("yuv rot90");
    assert_eq!((y90.width, y90.height), (32, 64));
    let y90_rgba = yuv420_to_rgba(&y90, ColorMatrix::Bt601, false).expect("yuv->rgba");
    assert_rgb_near(
        [y90_rgba.pixels[30 * 4], y90_rgba.pixels[30 * 4 + 1], y90_rgba.pixels[30 * 4 + 2]],
        [230, 30, 30],
        20,
        "yuv rot90 top-right",
    );

    // Portrait downscaling, no upscale, and odd->even alignment
    assert_eq!(
        compute_target_dimensions(1080, 1920, VideoResolutionPreset::P720, true, &limits).expect("portrait 720p"),
        (720, 1280)
    );
    assert_eq!(
        compute_target_dimensions(320, 240, VideoResolutionPreset::P1080, true, &limits).expect("no upscale"),
        (320, 240)
    );
    assert_eq!(
        compute_target_dimensions(101, 77, VideoResolutionPreset::Original, true, &limits).expect("even align"),
        (102, 78)
    );

    // Pre-decode safety limits
    assert!(matches!(
        validate_video_input(5_000, 5_000, Some(1_000), &limits),
        Err(ToolkitError::VideoDimensionsTooLarge { .. })
    ));
    assert!(matches!(
        validate_video_input(320, 240, Some(7_201_000), &limits),
        Err(ToolkitError::VideoDurationTooLong { .. })
    ));
}

#[test]
fn cross_container_h264_mjpeg_and_raw_dib_transcoding() {
    let registry = VideoConverterRegistry::with_builtin_engines();
    let audio_reg = AudioConverterRegistry::with_builtin_engines();

    let frames: Vec<YuvFrame> = (0..6).map(|i| make_textured_yuv(160, 120, i)).collect();
    let (aac_asc, aac_raw) = encode_aac_packets(48_000, 2, 24_000);
    let aac_cfg = AudioTrackConfig {
        codec: AudioCodecSummary::Aac,
        sample_rate_hz: 48_000,
        channels: 2,
        bits_per_sample: None,
        codec_config: aac_asc,
    };
    let aac_pkts: Vec<DemuxedPacket> = aac_raw
        .into_iter()
        .enumerate()
        .map(|(i, data)| DemuxedPacket {
            track: TrackKind::Audio,
            pts_us: (i as i64) * 21_333,
            dts_us: (i as i64) * 21_333,
            duration_us: Some(21_333),
            is_keyframe: true,
            data,
        })
        .collect();

    let (opus_head, opus_raw) = encode_opus_packets(48_000, 2, 25);
    let opus_cfg = AudioTrackConfig {
        codec: AudioCodecSummary::Opus,
        sample_rate_hz: 48_000,
        channels: 2,
        bits_per_sample: None,
        codec_config: opus_head,
    };
    let opus_pkts: Vec<DemuxedPacket> = opus_raw
        .into_iter()
        .enumerate()
        .map(|(i, data)| DemuxedPacket {
            track: TrackKind::Audio,
            pts_us: (i as i64) * 20_000,
            dts_us: (i as i64) * 20_000,
            duration_us: Some(20_000),
            is_keyframe: true,
            data,
        })
        .collect();

    let mp4_in = build_h264_isobmff(VideoFormat::Mp4, 0, &frames, 15.0, Some(&aac_cfg), &aac_pkts);
    let mov_in = build_h264_isobmff(VideoFormat::Mov, 0, &frames, 15.0, Some(&aac_cfg), &aac_pkts);
    let mkv_in = build_h264_mkv(&frames, 15.0, Some(&opus_cfg), &opus_pkts);
    let ts_in = build_ts_with_h264(&frames, 15.0);
    let flv_in = build_flv_with_h264(&frames, 15.0);

    with_video_ctx(VideoConversionOptions::default(), |ctx, staging| {
        for (src_fmt, data, expect_audio) in [
            (VideoFormat::Mp4, &mp4_in, true),
            (VideoFormat::Mov, &mov_in, true),
            (VideoFormat::Mkv, &mkv_in, true),
            (VideoFormat::Ts, &ts_in, false),
            (VideoFormat::Flv, &flv_in, false),
        ] {
            let mut avi_out = Vec::new();
            registry
                .convert(src_fmt, VideoFormat::Avi, Box::new(Cursor::new(data.clone())), &mut avi_out, ctx)
                .expect("convert to avi");
            assert_eq!(detect_video_format_from_bytes(&avi_out, None), Some(VideoFormat::Avi));
            let probed = probe_video_header_from_bytes(&avi_out, None).expect("probe avi");
            assert_eq!(probed.video_codec, Some(VideoCodecId::Mjpeg));
            assert_eq!((probed.width, probed.height), (Some(160), Some(120)));
            assert_eq!(probed.has_audio_track, expect_audio);
            let (dw, dh, _) = decode_first_rgb_from_avi(&avi_out);
            assert_eq!((dw, dh), (160, 120));

            if src_fmt == VideoFormat::Mp4 {
                // AVI -> MP4, MOV, MKV round-trips with audible audio check
                for target in [VideoFormat::Mp4, VideoFormat::Mov, VideoFormat::Mkv] {
                    let mut back = Vec::new();
                    registry
                        .convert(VideoFormat::Avi, target, Box::new(Cursor::new(avi_out.clone())), &mut back, ctx)
                        .expect("avi -> container");
                    assert_eq!(detect_video_format_from_bytes(&back, None), Some(target));
                    let p = probe_video_header_from_bytes(&back, None).expect("probe back");
                    assert_eq!(p.video_codec, Some(VideoCodecId::H264));
                    assert_eq!((p.width, p.height), (Some(160), Some(120)));
                    assert!(p.has_audio_track);

                    if target == VideoFormat::Mp4 {
                        let mut wav_out = Vec::new();
                        let a_opts = AudioConversionOptions::default();
                        let a_limits = AudioSafetyLimits::desktop();
                        let a_cancel = CancellationToken::new();
                        let a_ctx = AudioConversionContext {
                            options: &a_opts,
                            limits: &a_limits,
                            cancel: &a_cancel,
                            staging_dir: staging,
                        };
                        audio_reg
                            .convert(
                                AudioFormat::Mp4,
                                AudioFormat::Wav,
                                Box::new(Cursor::new(back)),
                                &mut wav_out,
                                &a_ctx,
                            )
                            .expect("mp4 -> wav");
                        let (rms, _) = rms_energy_of_wav(&wav_out);
                        assert!(rms > 0.05, "expected audible tone after MP4->AVI->MP4, got rms={rms}");
                    }
                }
            }
        }

        // Raw bottom-up BGR24 DIB AVI -> MP4
        let (w, h) = (64u32, 32u32);
        let row_stride = ((w * 3) + 3) & !3;
        let mut bgr = vec![0u8; (row_stride * h) as usize];
        let quad = make_quadrant_rgb24(w, h);
        for y in 0..h {
            let dst_y = h - 1 - y; // bottom-up
            for x in 0..w {
                let s = ((y * w + x) * 3) as usize;
                let d = (dst_y * row_stride + x * 3) as usize;
                bgr[d] = quad[s + 2];
                bgr[d + 1] = quad[s + 1];
                bgr[d + 2] = quad[s];
            }
        }
        let dib_avi = build_raw_dib_avi(w, h, &[0, 0, 0, 0], 24, true, &[bgr], 15);
        let mut dib_mp4 = Vec::new();
        registry
            .convert(VideoFormat::Avi, VideoFormat::Mp4, Box::new(Cursor::new(dib_avi)), &mut dib_mp4, ctx)
            .expect("dib avi -> mp4");
        let (dw, dh, dib_rgb) = decode_first_rgb_from_h264_container(&Mp4Demuxer, &dib_mp4);
        assert_eq!((dw, dh), (64, 32));
        assert_rgb_near(sample_pixel(&dib_rgb, 64, 8, 8), [230, 30, 30], 25, "dib top-left red");

        // Raw YUY2 AVI -> MP4
        let mut yuy2 = Vec::with_capacity((w * h * 2) as usize);
        for _ in 0..h {
            for _ in 0..(w / 2) {
                yuy2.extend_from_slice(&[180, 128, 180, 128]);
            }
        }
        let yuy2_avi = build_raw_dib_avi(w, h, b"YUY2", 16, false, &[yuy2], 15);
        let mut yuy2_mp4 = Vec::new();
        registry
            .convert(VideoFormat::Avi, VideoFormat::Mp4, Box::new(Cursor::new(yuy2_avi)), &mut yuy2_mp4, ctx)
            .expect("yuy2 avi -> mp4");
        let (yw, yh, _) = decode_first_rgb_from_h264_container(&Mp4Demuxer, &yuy2_mp4);
        assert_eq!((yw, yh), (64, 32));
    });

    // Also verify AviMuxer stays green (unused warning prevention check)
    let _ = AviMuxer;
}

#[test]
fn quality_compression_and_portrait_downscaling() {
    let registry = VideoConverterRegistry::with_builtin_engines();

    // 1. High vs Compact on textured clip
    let frames: Vec<YuvFrame> = (0..8).map(|i| make_textured_yuv(256, 192, i)).collect();
    let mp4_in = build_h264_isobmff(VideoFormat::Mp4, 0, &frames, 15.0, None, &[]);
    let mut high_mkv = Vec::new();
    let mut compact_mkv = Vec::new();

    with_video_ctx(
        VideoConversionOptions {
            quality: VideoQualityPreset::High,
            ..VideoConversionOptions::default()
        },
        |ctx, _| {
            registry
                .convert(VideoFormat::Mp4, VideoFormat::Mkv, Box::new(Cursor::new(mp4_in.clone())), &mut high_mkv, ctx)
                .expect("high mkv");
        },
    );
    with_video_ctx(
        VideoConversionOptions {
            quality: VideoQualityPreset::Compact,
            ..VideoConversionOptions::default()
        },
        |ctx, _| {
            registry
                .convert(VideoFormat::Mp4, VideoFormat::Mkv, Box::new(Cursor::new(mp4_in)), &mut compact_mkv, ctx)
                .expect("compact mkv");
        },
    );
    let (_, high_bytes) = total_video_payload_bytes(&MkvDemuxer, &high_mkv);
    let (_, compact_bytes) = total_video_payload_bytes(&MkvDemuxer, &compact_mkv);
    assert!(
        compact_bytes < high_bytes,
        "expected Compact ({compact_bytes}) < High ({high_bytes})"
    );

    // 2. Portrait clip downscaling to 360p -> exact even portrait dimensions (360x640)
    let portrait_frames = vec![make_solid_yuv(540, 960, 140, 110, 160)];
    let portrait_mp4 = build_h264_isobmff(VideoFormat::Mp4, 0, &portrait_frames, 15.0, None, &[]);
    let mut portrait_out = Vec::new();
    with_video_ctx(
        VideoConversionOptions {
            quality: VideoQualityPreset::Balanced,
            resolution: VideoResolutionPreset::P360,
            ..VideoConversionOptions::default()
        },
        |ctx, _| {
            registry
                .convert(VideoFormat::Mp4, VideoFormat::Mkv, Box::new(Cursor::new(portrait_mp4)), &mut portrait_out, ctx)
                .expect("portrait 360p");
        },
    );
    let p = probe_video_header_from_bytes(&portrait_out, None).expect("probe portrait");
    assert_eq!((p.width, p.height), (Some(360), Some(640)));
}

#[test]
fn rotated_90_mov_bakes_upright_pixels_with_identity_matrix() {
    let registry = VideoConverterRegistry::with_builtin_engines();
    let limits = VideoSafetyLimits::desktop();
    let quad_rgb = make_quadrant_rgb24(320, 180);
    let yuv420 = rgb24_to_yuv420(320, 180, &quad_rgb, ColorMatrix::Bt601, 0, None, &limits).expect("yuv");
    let frame = YuvFrame {
        width: 320,
        height: 180,
        y: yuv420.y_plane,
        u: yuv420.u_plane,
        v: yuv420.v_plane,
    };
    let mov_in = build_h264_isobmff(VideoFormat::Mov, 90, &[frame], 15.0, None, &[]);

    let mut mp4_out = Vec::new();
    let mut avi_out = Vec::new();
    with_video_ctx(
        VideoConversionOptions {
            quality: VideoQualityPreset::Balanced,
            ..VideoConversionOptions::default()
        },
        |ctx, _| {
            registry
                .convert(VideoFormat::Mov, VideoFormat::Mp4, Box::new(Cursor::new(mov_in.clone())), &mut mp4_out, ctx)
                .expect("mov -> mp4 balanced");
        },
    );
    with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
        registry
            .convert(VideoFormat::Mov, VideoFormat::Avi, Box::new(Cursor::new(mov_in)), &mut avi_out, ctx)
            .expect("mov -> avi auto");
    });

    let p_mp4 = probe_video_header_from_bytes(&mp4_out, None).expect("probe mp4");
    assert_eq!(p_mp4.rotation_degrees, 0);
    assert_eq!((p_mp4.width, p_mp4.height), (Some(180), Some(320)));

    let (mw, mh, mp4_rgb) = decode_first_rgb_from_h264_container(&Mp4Demuxer, &mp4_out);
    assert_eq!((mw, mh), (180, 320));
    // 90° CW: TL(Red)->TR, TR(Green)->BR, BR(Yellow)->BL, BL(Blue)->TL
    assert_rgb_near(sample_pixel(&mp4_rgb, 180, 140, 60), [230, 30, 30], 30, "mp4 TR red");
    assert_rgb_near(sample_pixel(&mp4_rgb, 180, 40, 60), [30, 60, 230], 30, "mp4 TL blue");
    assert_rgb_near(sample_pixel(&mp4_rgb, 180, 140, 260), [30, 210, 40], 30, "mp4 BR green");
    assert_rgb_near(sample_pixel(&mp4_rgb, 180, 40, 260), [235, 225, 30], 30, "mp4 BL yellow");

    let (aw, ah, avi_rgb) = decode_first_rgb_from_avi(&avi_out);
    assert_eq!((aw, ah), (180, 320));
    assert_rgb_near(sample_pixel(&avi_rgb, 180, 140, 60), [230, 30, 30], 35, "avi TR red");
    assert_rgb_near(sample_pixel(&avi_rgb, 180, 40, 60), [30, 60, 230], 35, "avi TL blue");
}

#[test]
fn hevc_8bit_and_10bit_rescue_to_mp4_and_avi() {
    let registry = VideoConverterRegistry::with_builtin_engines();

    for bit_depth in [8u8, 10u8] {
        let mov_hevc = build_hevc_mp4(bit_depth, 64, 64, &[48, 180]);
        let mut mp4_out = Vec::new();
        let mut avi_out = Vec::new();
        with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
            registry
                .convert(VideoFormat::Mov, VideoFormat::Mp4, Box::new(Cursor::new(mov_hevc.clone())), &mut mp4_out, ctx)
                .expect("hevc -> mp4");
            registry
                .convert(VideoFormat::Mov, VideoFormat::Avi, Box::new(Cursor::new(mov_hevc)), &mut avi_out, ctx)
                .expect("hevc -> avi");
        });

        let p_mp4 = probe_video_header_from_bytes(&mp4_out, None).expect("probe hevc->mp4");
        assert_eq!(p_mp4.video_codec, Some(VideoCodecId::H264));
        assert_eq!((p_mp4.width, p_mp4.height), (Some(64), Some(64)));

        let (_, _, rgb_mp4) = decode_first_rgb_from_h264_container(&Mp4Demuxer, &mp4_out);
        let px_mp4 = sample_pixel(&rgb_mp4, 64, 32, 32);
        assert!(
            px_mp4[0] < 90,
            "bit_depth={bit_depth} expected dark first frame in MP4, got {px_mp4:?}"
        );

        let (_, _, rgb_avi) = decode_first_rgb_from_avi(&avi_out);
        let px_avi = sample_pixel(&rgb_avi, 64, 32, 32);
        assert!(
            px_avi[0] < 90,
            "bit_depth={bit_depth} expected dark first frame in AVI, got {px_avi:?}"
        );
    }
}

#[test]
fn sample_accurate_av_trim_invalid_trim_and_cancel_cleanup() {
    let registry = VideoConverterRegistry::with_builtin_engines();
    let audio_reg = AudioConverterRegistry::with_builtin_engines();

    // 25 frames @ 10 fps = 2500 ms; frame luma increases by 9 per frame (frame 5 ≈ luma 65 -> visible shift).
    let frames: Vec<YuvFrame> = (0..25)
        .map(|i| make_solid_yuv(96, 64, (20 + i * 9).min(235) as u8, 128, 128))
        .collect();
    let (aac_asc, aac_raw) = encode_aac_packets(48_000, 2, 120_000); // 2500 ms
    let aac_cfg = AudioTrackConfig {
        codec: AudioCodecSummary::Aac,
        sample_rate_hz: 48_000,
        channels: 2,
        bits_per_sample: None,
        codec_config: aac_asc,
    };
    let aac_pkts: Vec<DemuxedPacket> = aac_raw
        .into_iter()
        .enumerate()
        .map(|(i, data)| DemuxedPacket {
            track: TrackKind::Audio,
            pts_us: (i as i64) * 21_333,
            dts_us: (i as i64) * 21_333,
            duration_us: Some(21_333),
            is_keyframe: true,
            data,
        })
        .collect();
    let mp4_in = build_h264_isobmff(VideoFormat::Mp4, 0, &frames, 10.0, Some(&aac_cfg), &aac_pkts);

    let trim_opts = VideoConversionOptions {
        trim: Some(VideoTrimRange {
            start_ms: Some(500),
            end_ms: Some(1_500),
        }),
        ..VideoConversionOptions::default()
    };

    let mut trimmed_mkv = Vec::new();
    let mut trimmed_avi = Vec::new();
    with_video_ctx(trim_opts, |ctx, staging| {
        registry
            .convert(VideoFormat::Mp4, VideoFormat::Mkv, Box::new(Cursor::new(mp4_in.clone())), &mut trimmed_mkv, ctx)
            .expect("trim mp4 -> mkv");
        registry
            .convert(VideoFormat::Mp4, VideoFormat::Avi, Box::new(Cursor::new(mp4_in.clone())), &mut trimmed_avi, ctx)
            .expect("trim mp4 -> avi");

        // Verify trimmed audio duration (~1000 ms) and audible tone via AudioConverterRegistry.
        let mut wav_out = Vec::new();
        let a_opts = AudioConversionOptions::default();
        let a_limits = AudioSafetyLimits::desktop();
        let a_cancel = CancellationToken::new();
        let a_ctx = AudioConversionContext {
            options: &a_opts,
            limits: &a_limits,
            cancel: &a_cancel,
            staging_dir: staging,
        };
        audio_reg
            .convert(AudioFormat::Mkv, AudioFormat::Wav, Box::new(Cursor::new(trimmed_mkv.clone())), &mut wav_out, &a_ctx)
            .expect("trimmed mkv -> wav");
        let (rms, dur_ms) = rms_energy_of_wav(&wav_out);
        assert!(rms > 0.05, "expected audible trimmed audio, got rms={rms}");
        assert!(
            (850..=1_150).contains(&dur_ms),
            "expected ~1000ms trimmed audio, got {dur_ms}ms"
        );
    });

    let (mkv_frames, _) = total_video_payload_bytes(&MkvDemuxer, &trimmed_mkv);
    assert!((9..=11).contains(&mkv_frames), "expected ~10 trimmed MKV frames, got {mkv_frames}");
    let (_, _, mkv_rgb0) = decode_first_rgb_from_h264_container(&MkvDemuxer, &trimmed_mkv);
    let px0 = sample_pixel(&mkv_rgb0, 96, 48, 32);
    // Frame 5 (t = 500ms) has Y = 20 + 5*9 = 65 -> RGB ≈ (57, 57, 57); frame 0 would be RGB ≈ (5, 5, 5).
    assert!(
        (35..=90).contains(&px0[0]),
        "expected trimmed t=0 frame to match source t=500ms (~57), got {px0:?}"
    );

    let (avi_frames, _) = total_video_payload_bytes(&AviDemuxer, &trimmed_avi);
    assert!((9..=11).contains(&avi_frames), "expected ~10 trimmed AVI frames, got {avi_frames}");

    // Invalid trims
    for bad in [
        VideoTrimRange {
            start_ms: Some(1_500),
            end_ms: Some(500),
        },
        VideoTrimRange {
            start_ms: Some(5_000),
            end_ms: None,
        },
    ] {
        with_video_ctx(
            VideoConversionOptions {
                trim: Some(bad),
                ..VideoConversionOptions::default()
            },
            |ctx, _| {
                let err = registry
                    .convert(VideoFormat::Mp4, VideoFormat::Mkv, Box::new(Cursor::new(mp4_in.clone())), &mut Vec::new(), ctx)
                    .expect_err("invalid trim");
                assert!(matches!(err, ToolkitError::InvalidVideoTrimRange { .. }));
            },
        );
    }

    // Mid-transcode cancellation leaves zero staging files
    let staging = TempJobDir::new("video-p4-cancel").expect("staging");
    let opts = VideoConversionOptions {
        quality: VideoQualityPreset::Balanced,
        ..VideoConversionOptions::default()
    };
    let limits = VideoSafetyLimits::desktop();
    let cancel = CancellationToken::new();
    let ctx = VideoConversionContext {
        options: &opts,
        limits: &limits,
        cancel: &cancel,
        staging_dir: &staging,
    };
    let err = registry
        .convert_with_progress(
            VideoFormat::Mp4,
            VideoFormat::Avi,
            Box::new(Cursor::new(mp4_in)),
            &mut Vec::new(),
            &ctx,
            |pct, _| {
                if pct >= 15 {
                    cancel.cancel();
                }
            },
        )
        .expect_err("canceled");
    assert!(matches!(err, ToolkitError::Canceled));
    let leftovers = fs::read_dir(staging.path()).expect("read staging").count();
    assert_eq!(leftovers, 0);
}
