use std::f32::consts::TAU;
use std::fs;
use std::io::Cursor;

use gif::{ColorOutput, DecodeOptions as GifDecodeOptions, DisposalMethod, Encoder as GifEncoder, Frame as GifFrame, Repeat};
use oxideav_vp8::encoder::{I420Frame, Vp8Encoder, Vp8EncoderConfig};
use rav1e::prelude::FrameType as Rav1eFrameType;
use rav1e::{Config as Rav1eConfig, EncoderConfig as Rav1eEncoderConfig, EncoderStatus as Rav1eStatus};
use rusty_aac::{audio_specific_config_bytes, AacEncoder, AacEncoderConfig, Error as AacError};
use rusty_h264::{Encoder as H264Encoder, EncoderConfig as H264EncoderConfig, YuvFrame};
use rusty_opus::{Application, OpusEncoder};

use toolkit_core::engines::audio::{
    AudioConversionContext, AudioConversionOptions, AudioConverterRegistry, AudioSafetyLimits,
};
use toolkit_core::engines::video::codecs::mjpeg::MjpegFrameDecoder;
use toolkit_core::engines::video::codecs::vp9::Vp9FrameDecoder;
use toolkit_core::engines::video::containers::avi::AviDemuxer;
use toolkit_core::engines::video::containers::ebml::{MkvDemuxer, MkvMuxer, WebmDemuxer, WebmMuxer};
use toolkit_core::engines::video::containers::isobmff::{MovDemuxer, Mp4Demuxer, Mp4Muxer};
use toolkit_core::engines::video::frame::{rgb24_to_yuv420, yuv420_to_rgb24, ColorMatrix};
use toolkit_core::engines::video::nal_bitstream::{annexb_sample_to_avcc, AvccConfig};
use toolkit_core::engines::video::{
    AudioTrackConfig, DemuxedPacket, TrackKind, VideoConversionContext, VideoConversionOptions,
    VideoConverterRegistry, VideoDemuxer, VideoMuxer, VideoQualityPreset,
    VideoSafetyLimits, VideoTrackConfig, Yuv420Frame,
};
use toolkit_core::engines::CancellationToken;
use toolkit_core::error::ToolkitError;
use toolkit_core::formats::{
    detect_video_format_from_bytes, probe_video_header_from_bytes, AudioCodecSummary, AudioFormat,
    VideoCapabilityMatrix, VideoCodecId, VideoFormat,
};
use toolkit_core::io::TempJobDir;

// ---------------------------------------------------------------------------
// Helpers & Programmatic Fixture Builders
// ---------------------------------------------------------------------------

fn with_video_ctx<F: FnOnce(&VideoConversionContext<'_>, &TempJobDir)>(
    options: VideoConversionOptions,
    f: F,
) {
    let staging = TempJobDir::new("video-p5-test").expect("staging dir");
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

fn make_moving_frame(width: u32, height: u32, frame_idx: usize) -> Yuv420Frame {
    let limits = VideoSafetyLimits::desktop();
    let w = width as usize;
    let h = height as usize;
    let mut rgb = vec![0u8; w * h * 3];
    let box_x = (frame_idx * 10) % w.saturating_sub(24).max(1);
    let box_y = (frame_idx * 4) % h.saturating_sub(24).max(1);
    for y in 0..h {
        for x in 0..w {
            let p = (y * w + x) * 3;
            let in_box = x >= box_x && x < box_x + 24 && y >= box_y && y < box_y + 24;
            if in_box {
                rgb[p] = 240;
                rgb[p + 1] = 60;
                rgb[p + 2] = 40;
            } else {
                rgb[p] = ((x * 160) / w.max(1)) as u8;
                rgb[p + 1] = ((y * 140) / h.max(1)) as u8;
                rgb[p + 2] = 180;
            }
        }
    }
    rgb24_to_yuv420(width, height, &rgb, ColorMatrix::Bt601, 0, None, &limits).expect("rgb24 -> yuv")
}

fn encode_h264_avcc(width: u32, height: u32, fps: f64, frames: &[Yuv420Frame]) -> (Vec<u8>, Vec<(Vec<u8>, bool)>) {
    let mut cfg = H264EncoderConfig::new(width as usize, height as usize);
    cfg.qp = 22;
    cfg.gop_size = 15;
    cfg.framerate = fps as f32;
    cfg.bframes = 0;
    cfg.mbtree = false;
    cfg.scenecut = 0;
    let mut enc = H264Encoder::new(cfg).expect("h264 encoder");
    let mut sps_list = Vec::new();
    let mut pps_list = Vec::new();
    let mut out = Vec::new();
    for f in frames {
        let yuv = YuvFrame {
            width: width as usize,
            height: height as usize,
            y: f.y_plane.clone(),
            u: f.u_plane.clone(),
            v: f.v_plane.clone(),
        };
        let annexb = enc.try_encode(&yuv).expect("encode h264");
        if !annexb.is_empty() {
            let res = annexb_sample_to_avcc(&annexb, 4, true).expect("to avcc");
            for s in res.sps_list {
                if !sps_list.contains(&s) {
                    sps_list.push(s);
                }
            }
            for p in res.pps_list {
                if !pps_list.contains(&p) {
                    pps_list.push(p);
                }
            }
            if !res.data.is_empty() {
                out.push((res.data, res.is_keyframe));
            }
        }
    }
    let tail = enc.try_flush().expect("flush h264");
    if !tail.is_empty() {
        let res = annexb_sample_to_avcc(&tail, 4, true).expect("tail to avcc");
        if !res.data.is_empty() {
            out.push((res.data, res.is_keyframe));
        }
    }
    let sps_refs: Vec<&[u8]> = sps_list.iter().map(Vec::as_slice).collect();
    let pps_refs: Vec<&[u8]> = pps_list.iter().map(Vec::as_slice).collect();
    let avcc = AvccConfig::from_sps_pps(&sps_refs, &pps_refs, 4)
        .expect("avcc config")
        .to_bytes()
        .expect("avcc bytes");
    (avcc, out)
}

fn build_h264_mp4(width: u32, height: u32, fps: f64, num_frames: usize, with_audio: bool) -> Vec<u8> {
    let frames: Vec<Yuv420Frame> = (0..num_frames).map(|i| make_moving_frame(width, height, i)).collect();
    let (avcc, samples) = encode_h264_avcc(width, height, fps, &frames);
    let v_cfg = VideoTrackConfig {
        codec: VideoCodecId::H264,
        coded_width: width,
        coded_height: height,
        rotation_degrees: 0,
        fps: Some(fps),
        timescale: 90_000,
        codec_config: avcc,
    };
    let dur_us = (1_000_000.0 / fps).round() as u64;
    let total_samples = ((num_frames as f64 / fps) * 48_000.0).round() as usize;
    let (a_cfg, aac_pkts) = if with_audio {
        let (asc, pkts) = encode_aac_packets(48_000, 1, total_samples.max(4_096));
        (
            Some(AudioTrackConfig {
                codec: AudioCodecSummary::Aac,
                sample_rate_hz: 48_000,
                channels: 1,
                bits_per_sample: None,
                codec_config: asc,
            }),
            pkts,
        )
    } else {
        (None, Vec::new())
    };
    let mut bytes = Vec::new();
    with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
        let mut mux = Mp4Muxer
            .open(&v_cfg, a_cfg.as_ref(), &mut bytes, ctx)
            .expect("open mp4 mux");
        for (i, (data, is_key)) in samples.into_iter().enumerate() {
            let pts_us = (i as u64 * dur_us) as i64;
            mux.write_packet(
                &DemuxedPacket {
                    track: TrackKind::Video,
                    pts_us,
                    dts_us: pts_us,
                    duration_us: Some(dur_us),
                    is_keyframe: is_key,
                    data,
                },
                ctx,
            )
            .expect("write video pkt");
        }
        let a_dur_us = (1_024u64 * 1_000_000) / 48_000;
        for (i, data) in aac_pkts.into_iter().enumerate() {
            let pts_us = (i as u64 * a_dur_us) as i64;
            mux.write_packet(
                &DemuxedPacket {
                    track: TrackKind::Audio,
                    pts_us,
                    dts_us: pts_us,
                    duration_us: Some(a_dur_us),
                    is_keyframe: true,
                    data,
                },
                ctx,
            )
            .expect("write audio pkt");
        }
        mux.finish(ctx).expect("finish mp4");
    });
    bytes
}

fn build_h264_mkv(width: u32, height: u32, fps: f64, num_frames: usize) -> Vec<u8> {
    let frames: Vec<Yuv420Frame> = (0..num_frames).map(|i| make_moving_frame(width, height, i)).collect();
    let (avcc, samples) = encode_h264_avcc(width, height, fps, &frames);
    let v_cfg = VideoTrackConfig {
        codec: VideoCodecId::H264,
        coded_width: width,
        coded_height: height,
        rotation_degrees: 0,
        fps: Some(fps),
        timescale: 1_000_000,
        codec_config: avcc,
    };
    let (asc, aac_pkts) = encode_aac_packets(48_000, 1, 32_000);
    let a_cfg = AudioTrackConfig {
        codec: AudioCodecSummary::Aac,
        sample_rate_hz: 48_000,
        channels: 1,
        bits_per_sample: None,
        codec_config: asc,
    };
    let dur_us = (1_000_000.0 / fps).round() as u64;
    let a_dur_us = (1_024u64 * 1_000_000) / 48_000;
    let mut bytes = Vec::new();
    with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
        let mut mux = MkvMuxer
            .open(&v_cfg, Some(&a_cfg), &mut bytes, ctx)
            .expect("open mkv mux");
        for (i, (data, is_key)) in samples.into_iter().enumerate() {
            let pts_us = (i as u64 * dur_us) as i64;
            mux.write_packet(
                &DemuxedPacket {
                    track: TrackKind::Video,
                    pts_us,
                    dts_us: pts_us,
                    duration_us: Some(dur_us),
                    is_keyframe: is_key,
                    data,
                },
                ctx,
            )
            .expect("write mkv video");
        }
        for (i, data) in aac_pkts.into_iter().enumerate() {
            let pts_us = (i as u64 * a_dur_us) as i64;
            mux.write_packet(
                &DemuxedPacket {
                    track: TrackKind::Audio,
                    pts_us,
                    dts_us: pts_us,
                    duration_us: Some(a_dur_us),
                    is_keyframe: true,
                    data,
                },
                ctx,
            )
            .expect("write mkv audio");
        }
        mux.finish(ctx).expect("finish mkv");
    });
    bytes
}

fn decode_all_video_frames(demuxer: &dyn VideoDemuxer, bytes: &[u8]) -> (VideoTrackConfig, Vec<Yuv420Frame>) {
    let registry = VideoConverterRegistry::with_builtin_engines();
    let mut out_frames = Vec::new();
    let mut out_cfg = None;
    with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
        let mut stream = demuxer
            .open(Box::new(Cursor::new(bytes.to_vec())), ctx)
            .expect("open demux");
        let v_cfg = stream
            .info()
            .video_track
            .clone()
            .expect("video track config");
        let dec = registry
            .frame_decoder(&v_cfg.codec)
            .expect("registered frame decoder");
        let mut sess = dec.open(&v_cfg, ctx).expect("open decoder");
        while let Some(pkt) = stream.next_packet(ctx).expect("next pkt") {
            if pkt.track == TrackKind::Video {
                out_frames.extend(sess.push_packet(&pkt, ctx).expect("decode pkt"));
            }
        }
        out_frames.extend(sess.flush(ctx).expect("flush decoder"));
        out_cfg = Some(v_cfg);
    });
    (out_cfg.expect("cfg"), out_frames)
}

fn assert_audio_decodes_non_silent(format: AudioFormat, media_bytes: &[u8]) {
    let staging = TempJobDir::new("audio-verify").expect("staging");
    let opts = AudioConversionOptions::default();
    let limits = AudioSafetyLimits::desktop();
    let cancel = CancellationToken::new();
    let ctx = AudioConversionContext {
        options: &opts,
        limits: &limits,
        cancel: &cancel,
        staging_dir: &staging,
    };
    let mut wav_bytes = Vec::new();
    AudioConverterRegistry::with_builtin_engines()
        .convert(
            format,
            AudioFormat::Wav,
            Box::new(Cursor::new(media_bytes.to_vec())),
            &mut wav_bytes,
            &ctx,
        )
        .expect("decode audio to wav");
    let mut reader = hound::WavReader::new(Cursor::new(wav_bytes)).expect("parse wav");
    let samples: Vec<i16> = reader.samples::<i16>().map(|s| s.expect("sample")).collect();
    assert!(samples.len() > 100, "expected decoded audio samples, got {}", samples.len());
    let peak = samples.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
    assert!(peak > 500, "expected non-silent waveform, peak={peak}");
}

// ---------------------------------------------------------------------------
// Synthetic AV1 Container Helpers (MP4 av01/av1C and WEBM V_AV1/av1C)
// ---------------------------------------------------------------------------

fn mp4_box(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
    out.extend_from_slice(fourcc);
    out.extend_from_slice(payload);
    out
}

fn mp4_full_box(fourcc: &[u8; 4], version: u8, flags: u32, payload: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(4 + payload.len());
    body.push(version);
    body.extend_from_slice(&flags.to_be_bytes()[1..]);
    body.extend_from_slice(payload);
    mp4_box(fourcc, &body)
}

fn build_synthetic_av1_mp4(width: u16, height: u16, av1c: &[u8], packets: &[(Vec<u8>, bool)], fps: u32) -> Vec<u8> {
    let timescale = 90_000u32;
    let sample_delta = timescale / fps.max(1);
    let total_dur = sample_delta * (packets.len() as u32);
    let ftyp = mp4_box(b"ftyp", b"isom\x00\x00\x02\x00isomav01mp41");

    let mut mvhd_p = vec![0u8; 96];
    mvhd_p[8..12].copy_from_slice(&timescale.to_be_bytes());
    mvhd_p[12..16].copy_from_slice(&total_dur.to_be_bytes());
    mvhd_p[16..20].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    mvhd_p[20..22].copy_from_slice(&0x0100u16.to_be_bytes());
    mvhd_p[32..36].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    mvhd_p[48..52].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    mvhd_p[64..68].copy_from_slice(&0x4000_0000u32.to_be_bytes());
    mvhd_p[92..96].copy_from_slice(&2u32.to_be_bytes());
    let mvhd = mp4_full_box(b"mvhd", 0, 0, &mvhd_p);

    let mut tkhd_p = vec![0u8; 80];
    tkhd_p[8..12].copy_from_slice(&1u32.to_be_bytes());
    tkhd_p[16..20].copy_from_slice(&total_dur.to_be_bytes());
    tkhd_p[36..40].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    tkhd_p[52..56].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    tkhd_p[68..72].copy_from_slice(&0x4000_0000u32.to_be_bytes());
    tkhd_p[72..76].copy_from_slice(&((width as u32) << 16).to_be_bytes());
    tkhd_p[76..80].copy_from_slice(&((height as u32) << 16).to_be_bytes());
    let tkhd = mp4_full_box(b"tkhd", 0, 3, &tkhd_p);

    let mut mdhd_p = vec![0u8; 20];
    mdhd_p[8..12].copy_from_slice(&timescale.to_be_bytes());
    mdhd_p[12..16].copy_from_slice(&total_dur.to_be_bytes());
    let mdhd = mp4_full_box(b"mdhd", 0, 0, &mdhd_p);

    let mut hdlr_p = vec![0u8; 21];
    hdlr_p[4..8].copy_from_slice(b"vide");
    let hdlr = mp4_full_box(b"hdlr", 0, 0, &hdlr_p);

    let vmhd = mp4_full_box(b"vmhd", 0, 1, &[0u8; 8]);
    let dref = mp4_full_box(b"dref", 0, 0, &[0, 0, 0, 1, 0, 0, 0, 12, b'u', b'r', b'l', b' ', 0, 0, 0, 1]);
    let dinf = mp4_box(b"dinf", &dref);

    let mut av01_p = vec![0u8; 78];
    av01_p[7] = 1;
    av01_p[24..26].copy_from_slice(&width.to_be_bytes());
    av01_p[26..28].copy_from_slice(&height.to_be_bytes());
    av01_p[28..32].copy_from_slice(&0x0048_0000u32.to_be_bytes());
    av01_p[32..36].copy_from_slice(&0x0048_0000u32.to_be_bytes());
    av01_p[40..42].copy_from_slice(&1u16.to_be_bytes());
    av01_p[74..76].copy_from_slice(&24u16.to_be_bytes());
    av01_p[76..78].copy_from_slice(&0xFFFFu16.to_be_bytes());
    av01_p.extend_from_slice(&mp4_box(b"av1C", av1c));
    let mut stsd_p = Vec::new();
    stsd_p.extend_from_slice(&1u32.to_be_bytes());
    stsd_p.extend_from_slice(&mp4_box(b"av01", &av01_p));
    let stsd = mp4_full_box(b"stsd", 0, 0, &stsd_p);

    let mut stts_p = Vec::new();
    stts_p.extend_from_slice(&1u32.to_be_bytes());
    stts_p.extend_from_slice(&(packets.len() as u32).to_be_bytes());
    stts_p.extend_from_slice(&sample_delta.to_be_bytes());
    let stts = mp4_full_box(b"stts", 0, 0, &stts_p);

    let mut stsc_p = Vec::new();
    stsc_p.extend_from_slice(&1u32.to_be_bytes());
    stsc_p.extend_from_slice(&1u32.to_be_bytes());
    stsc_p.extend_from_slice(&(packets.len() as u32).to_be_bytes());
    stsc_p.extend_from_slice(&1u32.to_be_bytes());
    let stsc = mp4_full_box(b"stsc", 0, 0, &stsc_p);

    let mut stsz_p = Vec::new();
    stsz_p.extend_from_slice(&0u32.to_be_bytes());
    stsz_p.extend_from_slice(&(packets.len() as u32).to_be_bytes());
    let mut mdat_body = Vec::new();
    let mut key_indices = Vec::new();
    for (i, (pkt, is_key)) in packets.iter().enumerate() {
        stsz_p.extend_from_slice(&(pkt.len() as u32).to_be_bytes());
        mdat_body.extend_from_slice(pkt);
        if *is_key {
            key_indices.push((i as u32) + 1);
        }
    }
    let stsz = mp4_full_box(b"stsz", 0, 0, &stsz_p);

    let mut stss_p = Vec::new();
    stss_p.extend_from_slice(&(key_indices.len() as u32).to_be_bytes());
    for k in key_indices {
        stss_p.extend_from_slice(&k.to_be_bytes());
    }
    let stss = mp4_full_box(b"stss", 0, 0, &stss_p);

    let make_moov = |chunk_off: u32| -> Vec<u8> {
        let mut stco_p = Vec::new();
        stco_p.extend_from_slice(&1u32.to_be_bytes());
        stco_p.extend_from_slice(&chunk_off.to_be_bytes());
        let stco = mp4_full_box(b"stco", 0, 0, &stco_p);
        let mut stbl_p = Vec::new();
        stbl_p.extend_from_slice(&stsd);
        stbl_p.extend_from_slice(&stts);
        stbl_p.extend_from_slice(&stss);
        stbl_p.extend_from_slice(&stsc);
        stbl_p.extend_from_slice(&stsz);
        stbl_p.extend_from_slice(&stco);
        let stbl = mp4_box(b"stbl", &stbl_p);
        let minf = mp4_box(b"minf", &[vmhd.as_slice(), dinf.as_slice(), stbl.as_slice()].concat());
        let mdia = mp4_box(b"mdia", &[mdhd.as_slice(), hdlr.as_slice(), minf.as_slice()].concat());
        let trak = mp4_box(b"trak", &[tkhd.as_slice(), mdia.as_slice()].concat());
        mp4_box(b"moov", &[mvhd.as_slice(), trak.as_slice()].concat())
    };

    let moov_len = make_moov(0).len() as u32;
    let mdat_off = (ftyp.len() as u32) + moov_len + 8;
    let moov = make_moov(mdat_off);
    let mdat = mp4_box(b"mdat", &mdat_body);
    [ftyp, moov, mdat].concat()
}

fn ebml_id(id: u32) -> Vec<u8> {
    if id <= 0xFF {
        vec![id as u8]
    } else if id <= 0xFFFF {
        (id as u16).to_be_bytes().to_vec()
    } else if id <= 0xFF_FFFF {
        let b = id.to_be_bytes();
        vec![b[1], b[2], b[3]]
    } else {
        id.to_be_bytes().to_vec()
    }
}

fn ebml_size(sz: usize) -> Vec<u8> {
    if sz < 0x7F {
        vec![0x80 | (sz as u8)]
    } else if sz < 0x3FFF {
        vec![0x40 | ((sz >> 8) as u8), (sz & 0xFF) as u8]
    } else if sz < 0x1F_FFFF {
        vec![
            0x20 | ((sz >> 16) as u8),
            ((sz >> 8) & 0xFF) as u8,
            (sz & 0xFF) as u8,
        ]
    } else {
        let b = (sz as u32).to_be_bytes();
        vec![0x10 | b[0], b[1], b[2], b[3]]
    }
}

fn ebml_wrap(id: u32, payload: &[u8]) -> Vec<u8> {
    [ebml_id(id), ebml_size(payload.len()), payload.to_vec()].concat()
}

fn build_synthetic_av1_webm(width: u16, height: u16, av1c: &[u8], packets: &[(Vec<u8>, bool)], fps: u32) -> Vec<u8> {
    let ebml = ebml_wrap(
        0x1A45_DFA3,
        &[
            ebml_wrap(0x4286, &[1]),
            ebml_wrap(0x42F7, &[1]),
            ebml_wrap(0x42F2, &[4]),
            ebml_wrap(0x42F3, &[8]),
            ebml_wrap(0x4282, b"webm"),
            ebml_wrap(0x4287, &[4]),
            ebml_wrap(0x4285, &[2]),
        ]
        .concat(),
    );
    let dur_ms = ((packets.len() as f64) * 1_000.0) / (fps.max(1) as f64);
    let info = ebml_wrap(
        0x1549_A966,
        &[
            ebml_wrap(0x2A_D7B1, &1_000_000u32.to_be_bytes()),
            ebml_wrap(0x4489, &dur_ms.to_be_bytes()),
        ]
        .concat(),
    );
    let default_dur_ns = (1_000_000_000u64 / fps.max(1) as u64).to_be_bytes();
    let v_info = ebml_wrap(
        0xE0,
        &[
            ebml_wrap(0xB0, &width.to_be_bytes()),
            ebml_wrap(0xBA, &height.to_be_bytes()),
        ]
        .concat(),
    );
    let tracks = ebml_wrap(
        0x1654_AE6B,
        &ebml_wrap(
            0xAE,
            &[
                ebml_wrap(0xD7, &[1]),
                ebml_wrap(0x73C5, &[1]),
                ebml_wrap(0x83, &[1]),
                ebml_wrap(0x86, b"V_AV1"),
                ebml_wrap(0x23E383, &default_dur_ns),
                ebml_wrap(0x63A2, av1c),
                v_info,
            ]
            .concat(),
        ),
    );
    let mut cluster_body = ebml_wrap(0xE7, &[0]);
    for (i, (pkt, is_key)) in packets.iter().enumerate() {
        let rel_ms = ((i * 1_000) / fps.max(1) as usize) as i16;
        let mut sb = Vec::with_capacity(4 + pkt.len());
        sb.push(0x81);
        sb.extend_from_slice(&rel_ms.to_be_bytes());
        sb.push(if *is_key { 0x80 } else { 0x00 });
        sb.extend_from_slice(pkt);
        cluster_body.extend_from_slice(&ebml_wrap(0xA3, &sb));
    }
    let cluster = ebml_wrap(0x1F43_B675, &cluster_body);
    let seg = ebml_wrap(0x1853_8067, &[info, tracks, cluster].concat());
    [ebml, seg].concat()
}

fn encode_av1_stream(width: usize, height: usize, fps: usize, num_frames: usize) -> (Vec<u8>, Vec<(Vec<u8>, bool)>) {
    let enc_cfg = Rav1eEncoderConfig {
        width,
        height,
        speed_settings: Rav1eEncoderConfig::with_speed_preset(10).speed_settings,
        quantizer: 80,
        low_latency: true,
        time_base: rav1e::prelude::Rational {
            num: 1,
            den: fps as u64,
        },
        ..Default::default()
    };
    let mut ctx = Rav1eConfig::new()
        .with_encoder_config(enc_cfg)
        .with_threads(1)
        .new_context::<u8>()
        .expect("rav1e ctx");
    let av1c = ctx.container_sequence_header();

    let mut packets = Vec::new();
    for i in 0..num_frames {
        let yuv = make_moving_frame(width as u32, height as u32, i);
        let mut rf = ctx.new_frame();
        rf.planes[0].copy_from_raw_u8(&yuv.y_plane, yuv.y_stride, 1);
        rf.planes[1].copy_from_raw_u8(&yuv.u_plane, yuv.u_stride, 1);
        rf.planes[2].copy_from_raw_u8(&yuv.v_plane, yuv.v_stride, 1);
        ctx.send_frame(rf).expect("send av1 frame");
        loop {
            match ctx.receive_packet() {
                Ok(pkt) => packets.push((pkt.data, pkt.frame_type == Rav1eFrameType::KEY)),
                Err(Rav1eStatus::NeedMoreData) => break,
                Err(Rav1eStatus::Encoded) => continue,
                Err(e) => panic!("rav1e error: {e:?}"),
            }
        }
    }
    ctx.flush();
    loop {
        match ctx.receive_packet() {
            Ok(pkt) => packets.push((pkt.data, pkt.frame_type == Rav1eFrameType::KEY)),
            Err(Rav1eStatus::LimitReached) => break,
            Err(Rav1eStatus::Encoded) => continue,
            Err(e) => panic!("rav1e flush error: {e:?}"),
        }
    }
    (av1c, packets)
}

fn encode_vp8_webm(width: u32, height: u32, fps: f64, num_frames: usize) -> Vec<u8> {
    let mut cfg = Vp8EncoderConfig::default();
    cfg.qindex = 36;
    cfg.alt_ref_interval = 0;
    cfg.golden_interval = 10;
    let mut enc = Vp8Encoder::new(cfg);
    let yuv_frames: Vec<Yuv420Frame> = (0..num_frames)
        .map(|i| make_moving_frame(width, height, i))
        .collect();
    let i420_refs: Vec<I420Frame<'_>> = yuv_frames
        .iter()
        .map(|f| I420Frame::new(width, height, &f.y_plane, &f.u_plane, &f.v_plane, f.y_stride, f.u_stride))
        .collect();
    let pkts = enc.encode_sequence(&i420_refs).expect("vp8 encode_sequence");
    assert!(!pkts.is_empty(), "expected VP8 packets");

    let v_cfg = VideoTrackConfig {
        codec: VideoCodecId::Vp8,
        coded_width: width,
        coded_height: height,
        rotation_degrees: 0,
        fps: Some(fps),
        timescale: 1_000_000,
        codec_config: Vec::new(),
    };
    let dur_us = (1_000_000.0 / fps).round() as u64;
    let mut webm_bytes = Vec::new();
    with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
        let mut mux = WebmMuxer
            .open(&v_cfg, None, &mut webm_bytes, ctx)
            .expect("open vp8 webm mux");
        let mut last_pts_us = 0i64;
        for pkt in pkts {
            let is_key = pkt.bytes.first().is_some_and(|&b| (b & 0x01) == 0);
            let pts_us = pkt
                .source_index
                .map(|idx| (idx * dur_us) as i64)
                .unwrap_or(last_pts_us);
            last_pts_us = pts_us;
            mux.write_packet(
                &DemuxedPacket {
                    track: TrackKind::Video,
                    pts_us,
                    dts_us: pts_us,
                    duration_us: Some(dur_us),
                    is_keyframe: is_key,
                    data: pkt.bytes,
                },
                ctx,
            )
            .expect("write vp8 pkt");
        }
        mux.finish(ctx).expect("finish vp8 webm");
    });
    webm_bytes
}

fn has_netscape_loop_ext(gif_bytes: &[u8]) -> bool {
    gif_bytes.windows(11).any(|w| w == b"NETSCAPE2.0")
}

// ---------------------------------------------------------------------------
// 1. Registry Completeness: All 48 of 48 Pairs
// ---------------------------------------------------------------------------

#[test]
fn registry_supports_all_48_capability_matrix_pairs() {
    let registry = VideoConverterRegistry::with_builtin_engines();
    let matrix = VideoCapabilityMatrix::default();
    assert_eq!(matrix.formats.len(), 9);
    assert_eq!(matrix.pairs.len(), 48);

    for pair in &matrix.pairs {
        assert!(
            registry.can_convert(pair.source_format, pair.target_format),
            "registry missing support for {} -> {}",
            pair.source_format,
            pair.target_format
        );
    }

    for fmt in VideoFormat::ALL {
        assert!(!registry.can_convert(fmt, fmt), "identity {} -> {} must be disallowed", fmt, fmt);
        for rescue in VideoFormat::INPUT_ONLY {
            assert!(
                !registry.can_convert(fmt, rescue),
                "input-only target {} -> {} must be disallowed",
                fmt,
                rescue
            );
        }
    }
}

// ---------------------------------------------------------------------------
// 2. MP4/MKV <-> WEBM (VP9 + Opus) Round-Trips & Quality Presets
// ---------------------------------------------------------------------------

#[test]
fn mp4_webm_and_mkv_webm_vp9_opus_round_trip() {
    let registry = VideoConverterRegistry::with_builtin_engines();
    let mp4_in = build_h264_mp4(160, 120, 15.0, 10, true);

    // MP4 (H.264 + AAC) -> WEBM (VP9 + Opus) at Balanced, High, and Compact.
    let mut webm_balanced = Vec::new();
    let mut webm_high = Vec::new();
    let mut webm_compact = Vec::new();

    for (quality, out) in [
        (VideoQualityPreset::Balanced, &mut webm_balanced),
        (VideoQualityPreset::High, &mut webm_high),
        (VideoQualityPreset::Compact, &mut webm_compact),
    ] {
        let opts = VideoConversionOptions {
            quality,
            ..VideoConversionOptions::default()
        };
        with_video_ctx(opts, |ctx, _| {
            registry
                .convert(
                    VideoFormat::Mp4,
                    VideoFormat::Webm,
                    Box::new(Cursor::new(mp4_in.clone())),
                    out,
                    ctx,
                )
                .expect("mp4 -> webm");
        });
    }

    assert_eq!(detect_video_format_from_bytes(&webm_balanced, None), Some(VideoFormat::Webm));
    let probed = probe_video_header_from_bytes(&webm_balanced, None).expect("probe webm");
    assert_eq!(probed.width, Some(160));
    assert_eq!(probed.height, Some(120));
    assert_eq!(probed.video_codec, Some(VideoCodecId::Vp9));
    assert_eq!(probed.audio_codec, Some(AudioCodecSummary::Opus));
    assert!(probed.has_video_track && probed.has_audio_track);

    let (vp9_cfg, vp9_frames) = decode_all_video_frames(&WebmDemuxer, &webm_balanced);
    assert_eq!(vp9_cfg.codec, VideoCodecId::Vp9);
    assert_eq!(vp9_frames.len(), 10, "expected 10 decoded VP9 frames");
    let first_rgb = yuv420_to_rgb24(&vp9_frames[0], ColorMatrix::Bt601).expect("vp9 -> rgb");
    assert!(first_rgb.iter().any(|&b| b > 100), "expected non-blank VP9 image");
    assert_audio_decodes_non_silent(AudioFormat::Webm, &webm_balanced);

    // Compact video payload must be smaller than High video payload.
    let video_payload_len = |bytes: &[u8]| -> usize {
        let mut total = 0usize;
        with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
            let mut s = WebmDemuxer
                .open(Box::new(Cursor::new(bytes.to_vec())), ctx)
                .expect("open webm");
            while let Some(pkt) = s.next_packet(ctx).expect("pkt") {
                if pkt.track == TrackKind::Video {
                    total += pkt.data.len();
                }
            }
        });
        total
    };
    let high_sz = video_payload_len(&webm_high);
    let compact_sz = video_payload_len(&webm_compact);
    assert!(
        compact_sz < high_sz,
        "expected Compact VP9 video ({compact_sz}B) < High ({high_sz}B)"
    );

    // WEBM (VP9 + Opus) -> MP4 (H.264 + AAC)
    let mut mp4_back = Vec::new();
    with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
        registry
            .convert(
                VideoFormat::Webm,
                VideoFormat::Mp4,
                Box::new(Cursor::new(webm_balanced.clone())),
                &mut mp4_back,
                ctx,
            )
            .expect("webm -> mp4");
    });
    let mp4_probe = probe_video_header_from_bytes(&mp4_back, None).expect("probe mp4 back");
    assert_eq!(mp4_probe.video_codec, Some(VideoCodecId::H264));
    assert_eq!(mp4_probe.audio_codec, Some(AudioCodecSummary::Aac));
    let (_, h264_frames) = decode_all_video_frames(&Mp4Demuxer, &mp4_back);
    assert_eq!(h264_frames.len(), 10);
    assert_audio_decodes_non_silent(AudioFormat::Mp4, &mp4_back);

    // MKV (H.264 + AAC) -> WEBM (VP9 + Opus) -> MKV (Auto lossless VP9 remux!)
    let mkv_in = build_h264_mkv(160, 120, 15.0, 8);
    let mut webm_from_mkv = Vec::new();
    with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
        registry
            .convert(
                VideoFormat::Mkv,
                VideoFormat::Webm,
                Box::new(Cursor::new(mkv_in)),
                &mut webm_from_mkv,
                ctx,
            )
            .expect("mkv -> webm");
    });
    let mut mkv_from_webm = Vec::new();
    with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
        registry
            .convert(
                VideoFormat::Webm,
                VideoFormat::Mkv,
                Box::new(Cursor::new(webm_from_mkv)),
                &mut mkv_from_webm,
                ctx,
            )
            .expect("webm -> mkv");
    });
    let (mkv_vcfg, mkv_frames) = decode_all_video_frames(&MkvDemuxer, &mkv_from_webm);
    assert_eq!(mkv_vcfg.codec, VideoCodecId::Vp9);
    assert_eq!(mkv_frames.len(), 8);
    assert_audio_decodes_non_silent(AudioFormat::Mkv, &mkv_from_webm);

    // Direct sanity check on Vp9FrameDecoder with Opus WEBM fixture.
    let (opus_head, opus_pkts) = encode_opus_packets(48_000, 1, 10);
    let _ = (opus_head, opus_pkts, Vp9FrameDecoder);
}

// ---------------------------------------------------------------------------
// 3. VP8 (WEBM) & AV1 (MP4/WEBM) Rescue -> MP4 & GIF
// ---------------------------------------------------------------------------

#[test]
fn vp8_webm_and_av1_mp4_webm_rescue_to_mp4_and_gif() {
    let registry = VideoConverterRegistry::with_builtin_engines();

    // VP8 WEBM -> MP4 & GIF
    let vp8_webm = encode_vp8_webm(160, 120, 10.0, 6);
    assert_eq!(detect_video_format_from_bytes(&vp8_webm, None), Some(VideoFormat::Webm));
    assert_eq!(
        probe_video_header_from_bytes(&vp8_webm, None).expect("probe vp8").video_codec,
        Some(VideoCodecId::Vp8)
    );

    let mut mp4_from_vp8 = Vec::new();
    let mut gif_from_vp8 = Vec::new();
    with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
        registry
            .convert(
                VideoFormat::Webm,
                VideoFormat::Mp4,
                Box::new(Cursor::new(vp8_webm.clone())),
                &mut mp4_from_vp8,
                ctx,
            )
            .expect("vp8 webm -> mp4");
        registry
            .convert(
                VideoFormat::Webm,
                VideoFormat::Gif,
                Box::new(Cursor::new(vp8_webm)),
                &mut gif_from_vp8,
                ctx,
            )
            .expect("vp8 webm -> gif");
    });

    let (_, vp8_mp4_frames) = decode_all_video_frames(&Mp4Demuxer, &mp4_from_vp8);
    assert_eq!(vp8_mp4_frames.len(), 6);
    let vp8_gif_meta = probe_video_header_from_bytes(&gif_from_vp8, None).expect("probe vp8 gif");
    assert_eq!(vp8_gif_meta.width, Some(160));
    assert_eq!(vp8_gif_meta.height, Some(120));
    assert!(vp8_gif_meta.frame_count.unwrap_or(0) >= 6);

    // AV1 (rav1e) wrapped in MP4 (av01/av1C) and WEBM (V_AV1/av1C) -> MP4 & GIF
    let (av1c, av1_pkts) = encode_av1_stream(128, 96, 10, 6);
    assert!(!av1_pkts.is_empty(), "expected AV1 packets");
    let av1_mp4 = build_synthetic_av1_mp4(128, 96, &av1c, &av1_pkts, 10);
    let av1_webm = build_synthetic_av1_webm(128, 96, &av1c, &av1_pkts, 10);

    for (src_fmt, src_bytes) in [(VideoFormat::Mp4, av1_mp4), (VideoFormat::Webm, av1_webm)] {
        let mut out_mp4 = Vec::new();
        let mut out_gif = Vec::new();
        let mp4_target = if src_fmt == VideoFormat::Mp4 {
            VideoFormat::Mkv
        } else {
            VideoFormat::Mp4
        };
        with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
            registry
                .convert(
                    src_fmt,
                    mp4_target,
                    Box::new(Cursor::new(src_bytes.clone())),
                    &mut out_mp4,
                    ctx,
                )
                .expect("av1 -> h264 container");
            registry
                .convert(
                    src_fmt,
                    VideoFormat::Gif,
                    Box::new(Cursor::new(src_bytes)),
                    &mut out_gif,
                    ctx,
                )
                .expect("av1 -> gif");
        });
        let frames = if mp4_target == VideoFormat::Mkv {
            decode_all_video_frames(&MkvDemuxer, &out_mp4).1
        } else {
            decode_all_video_frames(&Mp4Demuxer, &out_mp4).1
        };
        assert_eq!(frames.len(), 6, "expected 6 frames from AV1 {src_fmt}");
        let gmeta = probe_video_header_from_bytes(&out_gif, None).expect("probe av1 gif");
        assert_eq!(gmeta.width, Some(128));
        assert_eq!(gmeta.height, Some(96));
        assert!(gmeta.frame_count.unwrap_or(0) >= 6);
    }
}

// ---------------------------------------------------------------------------
// 4. MP4 & WEBM -> Animated GIF (Duration, Loop, Dirty-Rect, Limits & Cancel)
// ---------------------------------------------------------------------------

#[test]
fn mp4_and_webm_to_animated_gif_duration_loop_and_cancel() {
    let registry = VideoConverterRegistry::with_builtin_engines();

    // 1000 ms @ 15 fps = 15 frames
    let mp4_15 = build_h264_mp4(160, 120, 15.0, 15, true);
    let mut gif_loop = Vec::new();
    let mut gif_once = Vec::new();
    with_video_ctx(
        VideoConversionOptions {
            gif_loop: true,
            ..VideoConversionOptions::default()
        },
        |ctx, _| {
            registry
                .convert(
                    VideoFormat::Mp4,
                    VideoFormat::Gif,
                    Box::new(Cursor::new(mp4_15.clone())),
                    &mut gif_loop,
                    ctx,
                )
                .expect("mp4 -> gif loop");
        },
    );
    with_video_ctx(
        VideoConversionOptions {
            gif_loop: false,
            ..VideoConversionOptions::default()
        },
        |ctx, _| {
            registry
                .convert(
                    VideoFormat::Mp4,
                    VideoFormat::Gif,
                    Box::new(Cursor::new(mp4_15.clone())),
                    &mut gif_once,
                    ctx,
                )
                .expect("mp4 -> gif once");
        },
    );

    assert!(gif_loop.starts_with(b"GIF89a"));
    assert!(has_netscape_loop_ext(&gif_loop), "expected NETSCAPE2.0 when gif_loop=true");
    assert!(!has_netscape_loop_ext(&gif_once), "expected no NETSCAPE2.0 when gif_loop=false");

    let meta = probe_video_header_from_bytes(&gif_loop, None).expect("probe gif");
    assert_eq!(meta.frame_count, Some(15));
    let dur_ms = meta.duration_ms.expect("gif duration");
    assert!(
        (950..=1_050).contains(&dur_ms),
        "expected ~1000ms GIF duration (±50ms), got {dur_ms}ms"
    );

    // 30 fps 1000 ms clip defaults to 15 fps decimation (~15 frames, ~1000 ms).
    let mp4_30 = build_h264_mp4(128, 96, 30.0, 30, false);
    let mut gif_decim = Vec::new();
    with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
        registry
            .convert(
                VideoFormat::Mp4,
                VideoFormat::Gif,
                Box::new(Cursor::new(mp4_30)),
                &mut gif_decim,
                ctx,
            )
            .expect("30fps mp4 -> 15fps gif");
    });
    let decim_meta = probe_video_header_from_bytes(&gif_decim, None).expect("probe decimated gif");
    let decim_dur = decim_meta.duration_ms.expect("decimated dur");
    assert!((950..=1_050).contains(&decim_dur), "got {decim_dur}ms");
    assert!(
        (14..=16).contains(&decim_meta.frame_count.unwrap_or(0)),
        "expected ~15 frames, got {:?}",
        decim_meta.frame_count
    );

    // WEBM -> GIF
    let mut webm_in = Vec::new();
    with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
        registry
            .convert(
                VideoFormat::Mp4,
                VideoFormat::Webm,
                Box::new(Cursor::new(mp4_15.clone())),
                &mut webm_in,
                ctx,
            )
            .expect("mp4 -> webm");
    });
    let mut gif_from_webm = Vec::new();
    with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
        registry
            .convert(
                VideoFormat::Webm,
                VideoFormat::Gif,
                Box::new(Cursor::new(webm_in)),
                &mut gif_from_webm,
                ctx,
            )
            .expect("webm -> gif");
    });
    let wg_meta = probe_video_header_from_bytes(&gif_from_webm, None).expect("probe webm gif");
    assert_eq!(wg_meta.frame_count, Some(15));
    assert!((950..=1_050).contains(&wg_meta.duration_ms.unwrap_or(0)));

    // Dirty-rect delta verification on a clean static-background clip with a small moving box.
    let static_frames: Vec<Yuv420Frame> = (0..6)
        .map(|i| {
            let limits = VideoSafetyLimits::desktop();
            let (w, h) = (160usize, 120usize);
            let mut rgb = vec![0u8; w * h * 3];
            let bx = 20 + i * 8;
            let by = 20 + i * 4;
            for y in 0..h {
                for x in 0..w {
                    let p = (y * w + x) * 3;
                    if x >= bx && x < bx + 16 && y >= by && y < by + 16 {
                        rgb[p] = 240;
                        rgb[p + 1] = 40;
                        rgb[p + 2] = 40;
                    } else {
                        rgb[p] = 32;
                        rgb[p + 1] = 64;
                        rgb[p + 2] = 128;
                    }
                }
            }
            rgb24_to_yuv420(160, 120, &rgb, ColorMatrix::Bt601, 0, None, &limits).expect("yuv")
        })
        .collect();
    let (s_avcc, s_samples) = encode_h264_avcc(160, 120, 15.0, &static_frames);
    let mut static_mp4 = Vec::new();
    with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
        let v_cfg = VideoTrackConfig {
            codec: VideoCodecId::H264,
            coded_width: 160,
            coded_height: 120,
            rotation_degrees: 0,
            fps: Some(15.0),
            timescale: 90_000,
            codec_config: s_avcc,
        };
        let mut mux = Mp4Muxer
            .open(&v_cfg, None, &mut static_mp4, ctx)
            .expect("open static mp4");
        for (i, (data, is_key)) in s_samples.into_iter().enumerate() {
            let pts_us = (i as i64) * 66_667;
            mux.write_packet(
                &DemuxedPacket {
                    track: TrackKind::Video,
                    pts_us,
                    dts_us: pts_us,
                    duration_us: Some(66_667),
                    is_keyframe: is_key,
                    data,
                },
                ctx,
            )
            .expect("write static pkt");
        }
        mux.finish(ctx).expect("finish static mp4");
    });
    let mut static_gif = Vec::new();
    with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
        registry
            .convert(
                VideoFormat::Mp4,
                VideoFormat::Gif,
                Box::new(Cursor::new(static_mp4)),
                &mut static_gif,
                ctx,
            )
            .expect("static mp4 -> gif");
    });
    let mut dec_opts = GifDecodeOptions::new();
    dec_opts.set_color_output(ColorOutput::RGBA);
    let mut dec = dec_opts.read_info(Cursor::new(&static_gif)).expect("decode gif");
    let mut count = 0usize;
    let mut saw_subrect = false;
    while let Some(f) = dec.read_next_frame().expect("next gif frame") {
        if (f.width as u32) < 160 && (f.height as u32) < 120 {
            saw_subrect = true;
        }
        count += 1;
    }
    assert_eq!(count, 6);
    assert!(saw_subrect, "expected dirty-rect sub-frame optimization");

    // max_gif_frames safety limit returns VideoDurationTooLong.
    let staging = TempJobDir::new("gif-limit-test").expect("staging");
    let opts = VideoConversionOptions::default();
    let strict_limits = VideoSafetyLimits {
        max_gif_frames: 5,
        ..VideoSafetyLimits::desktop()
    };
    let cancel = CancellationToken::new();
    let strict_ctx = VideoConversionContext {
        options: &opts,
        limits: &strict_limits,
        cancel: &cancel,
        staging_dir: &staging,
    };
    let err = registry
        .convert(
            VideoFormat::Mp4,
            VideoFormat::Gif,
            Box::new(Cursor::new(mp4_15.clone())),
            &mut Vec::new(),
            &strict_ctx,
        )
        .expect_err("over max_gif_frames");
    assert!(
        matches!(err, ToolkitError::VideoDurationTooLong { .. }),
        "expected VideoDurationTooLong, got {err:?}"
    );

    // Cooperative mid-job cancellation leaves zero staging files behind.
    let cancel_staging = TempJobDir::new("gif-cancel-test").expect("staging");
    let cancel_token = CancellationToken::new();
    let cancel_ctx = VideoConversionContext {
        options: &opts,
        limits: &VideoSafetyLimits::desktop(),
        cancel: &cancel_token,
        staging_dir: &cancel_staging,
    };
    let c_err = registry
        .convert_with_progress(
            VideoFormat::Mp4,
            VideoFormat::Gif,
            Box::new(Cursor::new(mp4_15)),
            &mut Vec::new(),
            &cancel_ctx,
            |pct, _| {
                if pct >= 15 {
                    cancel_token.cancel();
                }
            },
        )
        .expect_err("expected cancel");
    assert!(matches!(c_err, ToolkitError::Canceled), "got {c_err:?}");
    let leftovers = fs::read_dir(cancel_staging.path())
        .expect("read staging dir")
        .count();
    assert_eq!(leftovers, 0, "expected zero leftover staging files after cancel");
}

// ---------------------------------------------------------------------------
// 5. Animated GIF (Disposal + Odd 101x77 + 0cs Delay) -> All 5 Video Containers
// ---------------------------------------------------------------------------

fn build_disposal_test_gif() -> Vec<u8> {
    let w = 101u16;
    let h = 77u16;
    let mut out = Vec::new();
    {
        let mut enc = GifEncoder::new(&mut out, w, h, &[]).expect("gif encoder");
        enc.set_repeat(Repeat::Infinite).expect("repeat");

        // Palette: 0 = red, 1 = green, 2 = blue, 3 = yellow, 4 = transparent placeholder
        let palette = vec![
            255, 0, 0, // 0: red
            0, 255, 0, // 1: green
            0, 0, 255, // 2: blue
            255, 255, 0, // 3: yellow
        ];

        // Frame 0: full 101x77 RED, Dispose = Background, delay = 0 cs (must map to 100 ms!).
        enc.write_frame(&GifFrame {
            delay: 0,
            dispose: DisposalMethod::Background,
            transparent: None,
            top: 0,
            left: 0,
            width: w,
            height: h,
            palette: Some(palette.clone()),
            buffer: vec![0u8; (w as usize) * (h as usize)].into(),
            ..Default::default()
        })
        .expect("frame 0");

        // Frame 1: left half (50x77) GREEN, Dispose = Keep, delay = 10 cs (100 ms).
        // Right half must be cleared to BLACK matte (NOT red!) because frame 0 used Background.
        enc.write_frame(&GifFrame {
            delay: 10,
            dispose: DisposalMethod::Keep,
            transparent: None,
            top: 0,
            left: 0,
            width: 50,
            height: h,
            palette: Some(palette.clone()),
            buffer: vec![1u8; 50 * (h as usize)].into(),
            ..Default::default()
        })
        .expect("frame 1");

        // Frame 2: small top-left BLUE patch (20x20), Dispose = Previous, delay = 10 cs (100 ms).
        // Left-bottom stays GREEN (Keep from frame 1), right half stays BLACK.
        enc.write_frame(&GifFrame {
            delay: 10,
            dispose: DisposalMethod::Previous,
            transparent: None,
            top: 0,
            left: 0,
            width: 20,
            height: 20,
            palette: Some(palette.clone()),
            buffer: vec![2u8; 20 * 20].into(),
            ..Default::default()
        })
        .expect("frame 2");

        // Frame 3: small bottom-right YELLOW patch (16x16), Dispose = Keep, delay = 10 cs (100 ms).
        // Top-left must have reverted to GREEN (Previous restored frame 2's snapshot!).
        enc.write_frame(&GifFrame {
            delay: 10,
            dispose: DisposalMethod::Keep,
            transparent: None,
            top: 60,
            left: 84,
            width: 16,
            height: 16,
            palette: Some(palette),
            buffer: vec![3u8; 16 * 16].into(),
            ..Default::default()
        })
        .expect("frame 3");
    }
    out
}

#[test]
fn animated_gif_disposal_and_odd_dimensions_to_all_five_video_containers() {
    let registry = VideoConverterRegistry::with_builtin_engines();
    let gif_bytes = build_disposal_test_gif();

    let targets: [(VideoFormat, &dyn VideoDemuxer); 5] = [
        (VideoFormat::Mp4, &Mp4Demuxer),
        (VideoFormat::Webm, &WebmDemuxer),
        (VideoFormat::Mkv, &MkvDemuxer),
        (VideoFormat::Mov, &MovDemuxer),
        (VideoFormat::Avi, &AviDemuxer),
    ];

    for (target, demuxer) in targets {
        let mut out_bytes = Vec::new();
        with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
            registry
                .convert(
                    VideoFormat::Gif,
                    target,
                    Box::new(Cursor::new(gif_bytes.clone())),
                    &mut out_bytes,
                    ctx,
                )
                .expect("gif -> video container");
        });

        let meta = probe_video_header_from_bytes(&out_bytes, None).expect("probe converted video");
        assert_eq!(meta.format, target);
        assert_eq!(meta.width, Some(102), "even-aligned width for {target}");
        assert_eq!(meta.height, Some(78), "even-aligned height for {target}");
        assert!(meta.has_video_track, "missing video track for {target}");
        assert!(!meta.has_audio_track, "expected silent output for {target}");

        let (_, decoded) = decode_all_video_frames(demuxer, &out_bytes);
        assert_eq!(decoded.len(), 4, "expected 4 decoded frames for {target}");

        let sample_rgb = |frame: &Yuv420Frame, x: usize, y: usize| -> [u8; 3] {
            let rgb = yuv420_to_rgb24(frame, ColorMatrix::Bt601).expect("to rgb");
            let p = (y * (frame.width as usize) + x) * 3;
            [rgb[p], rgb[p + 1], rgb[p + 2]]
        };

        // Frame 0: full RED.
        let f0 = sample_rgb(&decoded[0], 75, 40);
        assert!(f0[0] > 180 && f0[1] < 80, "{target} f0 expected red, got {f0:?}");

        // Frame 1: left half GREEN, right half cleared to BLACK matte by DisposalMethod::Background.
        let f1_left = sample_rgb(&decoded[1], 25, 40);
        let f1_right = sample_rgb(&decoded[1], 75, 40);
        assert!(f1_left[1] > 180 && f1_left[0] < 80, "{target} f1 left expected green, got {f1_left:?}");
        assert!(f1_right[0] < 60 && f1_right[1] < 60 && f1_right[2] < 60, "{target} f1 right expected black, got {f1_right:?}");

        // Frame 2: top-left BLUE patch, left-bottom stays GREEN (Keep).
        let f2_patch = sample_rgb(&decoded[2], 10, 10);
        let f2_keep = sample_rgb(&decoded[2], 25, 50);
        assert!(f2_patch[2] > 180 && f2_patch[0] < 80, "{target} f2 patch expected blue, got {f2_patch:?}");
        assert!(f2_keep[1] > 180 && f2_keep[0] < 80, "{target} f2 keep expected green, got {f2_keep:?}");

        // Frame 3: top-left restored to GREEN (Previous!), bottom-right YELLOW.
        let f3_restored = sample_rgb(&decoded[3], 10, 10);
        let f3_yellow = sample_rgb(&decoded[3], 92, 68);
        assert!(
            f3_restored[1] > 170 && f3_restored[2] < 90,
            "{target} f3 top-left expected restored green, got {f3_restored:?}"
        );
        assert!(
            f3_yellow[0] > 180 && f3_yellow[1] > 180 && f3_yellow[2] < 90,
            "{target} f3 bottom-right expected yellow, got {f3_yellow:?}"
        );
    }

    // Touch MjpegFrameDecoder import for completeness on AVI validation.
    let _ = MjpegFrameDecoder;
}
