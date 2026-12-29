use std::f32::consts::TAU;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use gif::{Encoder as GifEncoder, Frame as GifFrame, Repeat};
use image::codecs::png::PngEncoder;
use image::{ColorType, ImageEncoder};
use rusty_aac::{
    audio_specific_config_bytes, sf_index_for_rate, AacEncoder, AacEncoderConfig,
    Error as AacError,
};
use rusty_h264::{Encoder as H264Encoder, EncoderConfig as H264EncoderConfig, YuvFrame};
use rusty_opus::{Application, OpusEncoder};

use toolkit_core::engines::audio::AudioConverterRegistry;
use toolkit_core::engines::image::{ImageConversionOptions, ImageConverterRegistry};
use toolkit_core::engines::video::containers::ebml::MkvMuxer;
use toolkit_core::engines::video::containers::isobmff::{MovMuxer, Mp4Muxer};
use toolkit_core::engines::video::frame::{rgb24_to_yuv420, ColorMatrix};
use toolkit_core::engines::video::nal_bitstream::{
    annexb_sample_to_avcc, parse_h264_sps, AvccConfig,
};
use toolkit_core::engines::video::{
    AudioTrackConfig, DemuxedPacket, TrackKind, VideoConversionContext, VideoConversionOptions,
    VideoConverterRegistry, VideoMuxer, VideoQualityPreset, VideoSafetyLimits, VideoTrackConfig,
    Yuv420Frame,
};
use toolkit_core::engines::{CancellationToken, ConversionOptions, ConverterRegistry};
use toolkit_core::error::ToolkitError;
use toolkit_core::formats::{
    detect_video_format_from_bytes, probe_video_header_from_bytes, AudioCodecSummary, DocFormat,
    ImageFormat, VideoCodecId, VideoFormat,
};
use toolkit_core::io::{InputSource, TempJobDir};
use toolkit_core::jobs::{
    inspect_local_video_path, ImageJobRequest, JobProgressEvent, JobRequest, JobScheduler,
    PlatformResourceProfile, VideoJobRequest,
};

static STRESS_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

struct TestDir {
    path: PathBuf,
}

impl TestDir {
    fn new(label: &str) -> Self {
        let seq = STRESS_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "localconvert-video-stress-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create test dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn with_video_ctx<F: FnOnce(&VideoConversionContext<'_>, &TempJobDir)>(
    options: VideoConversionOptions,
    f: F,
) {
    let staging = TempJobDir::new("video-stress-ctx").expect("staging dir");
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

fn assert_no_tmp_files(dir: &Path) {
    let leftovers: Vec<String> = fs::read_dir(dir)
        .expect("read dir")
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".tmp") || name.starts_with(".localconvert-"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "unexpected leftover temp files in {}: {leftovers:?}",
        dir.display()
    );
}

fn assert_staging_empty(staging_root: &Path) {
    let entries: Vec<String> = fs::read_dir(staging_root)
        .expect("read staging root")
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        entries.is_empty(),
        "expected empty staging root {}, found: {entries:?}",
        staging_root.display()
    );
}

// ---------------------------------------------------------------------------
// Programmatic Bitstream & Container Fixture Helpers (Zero Binary Blobs)
// ---------------------------------------------------------------------------

struct BitWriter {
    bytes: Vec<u8>,
    cur: u8,
    bits: u8,
}

impl BitWriter {
    fn new() -> Self {
        Self {
            bytes: Vec::new(),
            cur: 0,
            bits: 0,
        }
    }

    fn bit(&mut self, b: u32) {
        self.cur = (self.cur << 1) | ((b & 1) as u8);
        self.bits += 1;
        if self.bits == 8 {
            self.bytes.push(self.cur);
            self.cur = 0;
            self.bits = 0;
        }
    }

    fn bits(&mut self, val: u32, count: usize) {
        for i in (0..count).rev() {
            self.bit((val >> i) & 1);
        }
    }

    fn ue(&mut self, val: u32) {
        let code = val.wrapping_add(1);
        let len = 32 - code.leading_zeros() as usize;
        for _ in 0..(len - 1) {
            self.bit(0);
        }
        self.bits(code, len);
    }

    fn se(&mut self, val: i32) {
        let code: u32 = if val > 0 {
            ((val as u32) * 2) - 1
        } else {
            ((-val) as u32) * 2
        };
        self.ue(code);
    }

    fn finish(mut self) -> Vec<u8> {
        if self.bits > 0 {
            self.cur <<= 8 - self.bits;
            self.bytes.push(self.cur);
        }
        self.bytes
    }
}

fn add_emulation_prevention(rbsp: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rbsp.len() + 8);
    let mut zeros = 0usize;
    for &b in rbsp {
        if zeros == 2 && b <= 0x03 {
            out.push(0x03);
            zeros = 0;
        }
        if b == 0 {
            zeros = (zeros + 1).min(2);
        } else {
            zeros = 0;
        }
        out.push(b);
    }
    out
}

fn build_h264_sps_nal(width_mbs: u32, height_mbs: u32) -> Vec<u8> {
    let mut bw = BitWriter::new();
    bw.bits(66, 8); // Baseline
    bw.bits(0xC0, 8);
    bw.bits(51, 8); // Level 5.1
    bw.ue(0); // sps_id
    bw.ue(0); // log2_max_frame_num_minus4
    bw.ue(0); // pic_order_cnt_type
    bw.ue(0); // log2_max_poc_lsb_minus4
    bw.ue(1); // max_num_ref_frames
    bw.bit(0);
    bw.ue(width_mbs - 1);
    bw.ue(height_mbs - 1);
    bw.bit(1); // frame_mbs_only_flag
    bw.bit(1); // direct_8x8_inference_flag
    bw.bit(0); // frame_cropping_flag
    bw.bit(0); // vui_parameters_present_flag
    let mut nal = vec![0x67];
    nal.extend_from_slice(&add_emulation_prevention(&bw.finish()));
    nal
}

fn build_extreme_scaling_list_sps() -> Vec<u8> {
    let mut bw = BitWriter::new();
    bw.bits(100, 8); // High profile
    bw.bits(0x00, 8);
    bw.bits(40, 8);
    bw.ue(0); // sps_id
    bw.ue(1); // chroma_format_idc = 4:2:0
    bw.ue(0); // bit_depth_luma_minus8
    bw.ue(0); // bit_depth_chroma_minus8
    bw.bit(0); // qpprime_y_zero_transform_bypass_flag
    bw.bit(1); // seq_scaling_matrix_present_flag
    bw.bit(1); // seq_scaling_list_present_flag[0]
    bw.se(i32::MAX); // hostile delta_scale triggering i32 overflow if unchecked
    let mut nal = vec![0x67];
    nal.extend_from_slice(&add_emulation_prevention(&bw.finish()));
    nal
}

fn box_wrap(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
    out.extend_from_slice(fourcc);
    out.extend_from_slice(payload);
    out
}

fn make_moving_frame(width: u32, height: u32, frame_idx: usize) -> Yuv420Frame {
    let limits = VideoSafetyLimits::desktop();
    let w = width as usize;
    let h = height as usize;
    let mut rgb = vec![0u8; w * h * 3];
    let box_x = (frame_idx * 9) % w.saturating_sub(16).max(1);
    let box_y = (frame_idx * 5) % h.saturating_sub(16).max(1);
    for y in 0..h {
        for x in 0..w {
            let p = (y * w + x) * 3;
            let in_box = x >= box_x && x < box_x + 16 && y >= box_y && y < box_y + 16;
            if in_box {
                rgb[p] = 240;
                rgb[p + 1] = 80;
                rgb[p + 2] = 40;
            } else {
                rgb[p] = ((x * 160) / w.max(1)) as u8;
                rgb[p + 1] = ((y * 140) / h.max(1)) as u8;
                rgb[p + 2] = 180;
            }
        }
    }
    rgb24_to_yuv420(width, height, &rgb, ColorMatrix::Bt601, 0, None, &limits)
        .expect("rgb24 to yuv420")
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

fn wrap_adts(raw_aac: &[u8], sample_rate: u32, channels: u8) -> Vec<u8> {
    let sf_idx = sf_index_for_rate(sample_rate).unwrap_or(3);
    let frame_len = raw_aac.len() + 7;
    let hdr = [
        0xFF,
        0xF1,
        ((1u8) << 6) | (sf_idx << 2) | ((channels >> 2) & 0x01),
        ((channels & 0x03) << 6) | (((frame_len >> 11) & 0x03) as u8),
        ((frame_len >> 3) & 0xFF) as u8,
        (((frame_len & 0x07) as u8) << 5) | 0x1F,
        0xFC,
    ];
    let mut out = Vec::with_capacity(frame_len);
    out.extend_from_slice(&hdr);
    out.extend_from_slice(raw_aac);
    out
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

type EncodedH264Samples = Vec<(Vec<u8>, bool)>;

fn encode_h264_samples(
    width: u32,
    height: u32,
    fps: f64,
    num_frames: usize,
) -> (Vec<u8>, EncodedH264Samples, EncodedH264Samples) {
    let frames: Vec<Yuv420Frame> = (0..num_frames)
        .map(|i| make_moving_frame(width, height, i))
        .collect();
    let mut cfg = H264EncoderConfig::new(width as usize, height as usize);
    cfg.qp = 24;
    cfg.gop_size = 15;
    cfg.framerate = fps as f32;
    cfg.bframes = 0;
    cfg.mbtree = false;
    cfg.scenecut = 0;
    let mut enc = H264Encoder::new(cfg).expect("h264 encoder");
    let mut sps_list = Vec::new();
    let mut pps_list = Vec::new();
    let mut avcc_samples = Vec::new();
    let mut annexb_samples = Vec::new();

    for f in &frames {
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
                avcc_samples.push((res.data, res.is_keyframe));
                annexb_samples.push((annexb, res.is_keyframe));
            }
        }
    }
    let tail = enc.try_flush().expect("flush h264");
    if !tail.is_empty() {
        let res = annexb_sample_to_avcc(&tail, 4, true).expect("tail to avcc");
        if !res.data.is_empty() {
            avcc_samples.push((res.data, res.is_keyframe));
            annexb_samples.push((tail, res.is_keyframe));
        }
    }
    let sps_refs: Vec<&[u8]> = sps_list.iter().map(Vec::as_slice).collect();
    let pps_refs: Vec<&[u8]> = pps_list.iter().map(Vec::as_slice).collect();
    let avcc = AvccConfig::from_sps_pps(&sps_refs, &pps_refs, 4)
        .expect("avcc config")
        .to_bytes()
        .expect("avcc bytes");
    (avcc, avcc_samples, annexb_samples)
}

fn build_h264_container(
    format: VideoFormat,
    width: u32,
    height: u32,
    rotation_degrees: u16,
    fps: f64,
    num_frames: usize,
    with_audio: bool,
) -> Vec<u8> {
    let (avcc, samples, _) = encode_h264_samples(width, height, fps, num_frames);
    let v_cfg = VideoTrackConfig {
        codec: VideoCodecId::H264,
        coded_width: width,
        coded_height: height,
        rotation_degrees,
        fps: Some(fps),
        timescale: 90_000,
        codec_config: avcc,
    };
    let dur_us = (1_000_000.0 / fps).round() as u64;
    let total_samples = ((num_frames as f64 / fps) * 48_000.0).round() as usize;
    let (a_cfg, a_pkts, a_dur_us) = if with_audio && format == VideoFormat::Mkv {
        let num_20ms = (total_samples / 960).max(5);
        let (head, pkts) = encode_opus_packets(48_000, 1, num_20ms);
        (
            Some(AudioTrackConfig {
                codec: AudioCodecSummary::Opus,
                sample_rate_hz: 48_000,
                channels: 1,
                bits_per_sample: None,
                codec_config: head,
            }),
            pkts,
            20_000u64,
        )
    } else if with_audio {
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
            (1_024u64 * 1_000_000) / 48_000,
        )
    } else {
        (None, Vec::new(), 0)
    };

    let mut out = Vec::new();
    with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
        let muxer: Box<dyn VideoMuxer> = match format {
            VideoFormat::Mov => Box::new(MovMuxer),
            VideoFormat::Mkv => Box::new(MkvMuxer),
            _ => Box::new(Mp4Muxer),
        };
        let mut mux = muxer
            .open(&v_cfg, a_cfg.as_ref(), &mut out, ctx)
            .expect("open mux");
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
        for (i, data) in a_pkts.into_iter().enumerate() {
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
        mux.finish(ctx).expect("finish mux");
    });

    if format == VideoFormat::ThreeGp {
        // Patch major brand from `isom` to `3gp5`.
        if out.len() >= 12 && &out[4..8] == b"ftyp" {
            out[8..12].copy_from_slice(b"3gp5");
        }
    }
    out
}

fn build_animated_gif(width: u16, height: u16, frames: usize, delay_cs: u16) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut enc = GifEncoder::new(&mut out, width, height, &[]).expect("gif encoder");
        enc.set_repeat(Repeat::Infinite).expect("gif repeat");
        for i in 0..frames {
            let mut rgba = Vec::with_capacity((width as usize) * (height as usize) * 4);
            for y in 0..height {
                for x in 0..width {
                    let stripe = ((x as usize + y as usize + i * 7) / 8).is_multiple_of(2);
                    if stripe {
                        rgba.extend_from_slice(&[30, 180, 120, 255]);
                    } else {
                        rgba.extend_from_slice(&[240, 120, 40, 255]);
                    }
                }
            }
            let mut frame = GifFrame::from_rgba_speed(width, height, &mut rgba, 10);
            frame.delay = delay_cs;
            enc.write_frame(&frame).expect("write gif frame");
        }
    }
    out
}

fn build_png_bytes(width: u32, height: u32) -> Vec<u8> {
    let mut rgb = Vec::with_capacity((width * height * 3) as usize);
    for y in 0..height {
        for x in 0..width {
            rgb.push(((x * 255) / width.max(1)) as u8);
            rgb.push(((y * 255) / height.max(1)) as u8);
            rgb.push(140);
        }
    }
    let mut out = Vec::new();
    PngEncoder::new(&mut out)
        .write_image(&rgb, width, height, ColorType::Rgb8.into())
        .expect("encode png");
    out
}

fn encode_pts_33(marker_nibble: u8, pts: u64) -> [u8; 5] {
    let p = pts & ((1u64 << 33) - 1);
    [
        ((marker_nibble & 0x0F) << 4) | ((((p >> 30) & 0x07) as u8) << 1) | 0x01,
        ((p >> 22) & 0xFF) as u8,
        ((((p >> 15) & 0x7F) as u8) << 1) | 0x01,
        ((p >> 7) & 0xFF) as u8,
        (((p & 0x7F) as u8) << 1) | 0x01,
    ]
}

fn packetize_ts(pid: u16, cc: &mut u8, mut payload: &[u8], pusi_first: bool, out: &mut Vec<u8>) {
    let mut first = true;
    while !payload.is_empty() || first {
        let take = payload.len().min(184);
        let stuff = 184 - take;
        let mut pkt = [0xFFu8; 188];
        pkt[0] = 0x47;
        pkt[1] = (if first && pusi_first { 0x40 } else { 0x00 }) | (((pid >> 8) & 0x1F) as u8);
        pkt[2] = (pid & 0xFF) as u8;
        if stuff == 0 {
            pkt[3] = 0x10 | (*cc & 0x0F);
            pkt[4..4 + take].copy_from_slice(&payload[..take]);
        } else {
            pkt[3] = 0x30 | (*cc & 0x0F);
            pkt[4] = (stuff - 1) as u8;
            if stuff >= 2 {
                pkt[5] = 0x00;
            }
            if take > 0 {
                pkt[4 + stuff..4 + stuff + take].copy_from_slice(&payload[..take]);
            }
        }
        *cc = cc.wrapping_add(1);
        out.extend_from_slice(&pkt);
        payload = &payload[take..];
        first = false;
    }
}

fn build_h264_aac_ts(width: u32, height: u32, num_frames: usize) -> Vec<u8> {
    let (_, _, annexb_samples) = encode_h264_samples(width, height, 15.0, num_frames);
    let (_, aac_pkts) = encode_aac_packets(48_000, 1, 8_192);
    let mut out = Vec::new();
    let mut cc_pat = 0u8;
    let mut cc_pmt = 0u8;
    let mut cc_v = 0u8;
    let mut cc_a = 0u8;

    let pat = [
        0x00, 0x00, 0xB0, 0x0D, 0x00, 0x01, 0xC1, 0x00, 0x00, 0x00, 0x01, 0xF0, 0x00, 0, 0, 0, 0,
    ];
    let pmt = [
        0x00, 0x02, 0xB0, 0x17, 0x00, 0x01, 0xC1, 0x00, 0x00, 0xE1, 0x00, 0xF0, 0x00, 0x1B, 0xE1,
        0x00, 0xF0, 0x00, 0x0F, 0xE1, 0x01, 0xF0, 0x00, 0, 0, 0, 0,
    ];
    packetize_ts(0x0000, &mut cc_pat, &pat, true, &mut out);
    packetize_ts(0x1000, &mut cc_pmt, &pmt, true, &mut out);

    for (i, (annexb, _)) in annexb_samples.iter().enumerate() {
        let pts = (i as u64) * 6_000;
        let mut pes = vec![0x00, 0x00, 0x01, 0xE0, 0x00, 0x00, 0x80, 0x80, 0x05];
        pes.extend_from_slice(&encode_pts_33(0x02, pts));
        pes.extend_from_slice(annexb);
        packetize_ts(0x0100, &mut cc_v, &pes, true, &mut out);
    }
    for (i, aac) in aac_pkts.iter().take(4).enumerate() {
        let pts = (i as u64) * 1_920;
        let adts = wrap_adts(aac, 48_000, 1);
        let mut pes = vec![0x00, 0x00, 0x01, 0xC0, 0x00, 0x00, 0x80, 0x80, 0x05];
        pes.extend_from_slice(&encode_pts_33(0x02, pts));
        pes.extend_from_slice(&adts);
        packetize_ts(0x0101, &mut cc_a, &pes, true, &mut out);
    }
    out
}

fn push_flv_tag(out: &mut Vec<u8>, tag_type: u8, ts_ms: u32, payload: &[u8]) {
    let sz = payload.len() as u32;
    out.push(tag_type);
    out.push(((sz >> 16) & 0xFF) as u8);
    out.push(((sz >> 8) & 0xFF) as u8);
    out.push((sz & 0xFF) as u8);
    out.push(((ts_ms >> 16) & 0xFF) as u8);
    out.push(((ts_ms >> 8) & 0xFF) as u8);
    out.push((ts_ms & 0xFF) as u8);
    out.push(((ts_ms >> 24) & 0xFF) as u8);
    out.extend_from_slice(&[0, 0, 0]);
    out.extend_from_slice(payload);
    out.extend_from_slice(&(11 + sz).to_be_bytes());
}

fn build_h264_aac_flv(width: u32, height: u32, num_frames: usize) -> Vec<u8> {
    let (avcc, samples, _) = encode_h264_samples(width, height, 15.0, num_frames);
    let (asc, aac_pkts) = encode_aac_packets(48_000, 1, 8_192);
    let mut flv = Vec::new();
    flv.extend_from_slice(b"FLV\x01\x05");
    flv.extend_from_slice(&9u32.to_be_bytes());
    flv.extend_from_slice(&0u32.to_be_bytes());

    let mut v_seq = vec![0x17, 0x00, 0x00, 0x00, 0x00];
    v_seq.extend_from_slice(&avcc);
    push_flv_tag(&mut flv, 9, 0, &v_seq);

    let mut a_seq = vec![0xAF, 0x00];
    a_seq.extend_from_slice(&asc);
    push_flv_tag(&mut flv, 8, 0, &a_seq);

    for (i, (data, is_kf)) in samples.iter().enumerate() {
        let b0 = if *is_kf { 0x17 } else { 0x27 };
        let mut tag = vec![b0, 0x01, 0x00, 0x00, 0x00];
        tag.extend_from_slice(data);
        push_flv_tag(&mut flv, 9, (i as u32) * 67, &tag);
    }
    for (i, aac) in aac_pkts.iter().take(4).enumerate() {
        let mut tag = vec![0xAF, 0x01];
        tag.extend_from_slice(aac);
        push_flv_tag(&mut flv, 8, (i as u32) * 21, &tag);
    }
    flv
}

fn build_audio_only_isobmff(major: &[u8; 4], compat: &[&[u8; 4]]) -> Vec<u8> {
    let mut ftyp_p = Vec::new();
    ftyp_p.extend_from_slice(major);
    ftyp_p.extend_from_slice(&0u32.to_be_bytes());
    for c in compat {
        ftyp_p.extend_from_slice(*c);
    }
    let ftyp = box_wrap(b"ftyp", &ftyp_p);

    let mut mvhd_p = vec![0u8; 100];
    mvhd_p[12..16].copy_from_slice(&1000u32.to_be_bytes());
    mvhd_p[16..20].copy_from_slice(&1000u32.to_be_bytes());
    let mut tkhd_p = vec![0u8; 84];
    tkhd_p[3] = 3;
    let mut mdhd_p = vec![0u8; 24];
    mdhd_p[12..16].copy_from_slice(&48_000u32.to_be_bytes());
    mdhd_p[16..20].copy_from_slice(&48_000u32.to_be_bytes());
    let mut hdlr_p = vec![0u8; 24];
    hdlr_p[8..12].copy_from_slice(b"soun");
    let mp4a = box_wrap(b"mp4a", &[0u8; 28]);
    let mut stsd_p = vec![0u8; 8];
    stsd_p[4..8].copy_from_slice(&1u32.to_be_bytes());
    stsd_p.extend_from_slice(&mp4a);
    let stbl = box_wrap(b"stbl", &box_wrap(b"stsd", &stsd_p));
    let minf = box_wrap(b"minf", &stbl);
    let mut mdia_p = box_wrap(b"mdhd", &mdhd_p);
    mdia_p.extend_from_slice(&box_wrap(b"hdlr", &hdlr_p));
    mdia_p.extend_from_slice(&minf);
    let mut trak_p = box_wrap(b"tkhd", &tkhd_p);
    trak_p.extend_from_slice(&box_wrap(b"mdia", &mdia_p));
    let mut moov_p = box_wrap(b"mvhd", &mvhd_p);
    moov_p.extend_from_slice(&box_wrap(b"trak", &trak_p));

    let mut out = ftyp;
    out.extend_from_slice(&box_wrap(b"moov", &moov_p));
    out
}

fn ebml_vint_size(size: usize) -> Vec<u8> {
    if size < 0x7F {
        vec![0x80 | (size as u8)]
    } else if size < 0x3FFF {
        ((size as u16) | 0x4000).to_be_bytes().to_vec()
    } else {
        ((size as u32) | 0x2000_0000).to_be_bytes().to_vec()
    }
}

fn ebml_elem(id: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(id);
    out.extend_from_slice(&ebml_vint_size(payload.len()));
    out.extend_from_slice(payload);
    out
}

fn build_audio_only_webm() -> Vec<u8> {
    let hdr = ebml_elem(&[0x1A, 0x45, 0xDF, 0xA3], &ebml_elem(&[0x42, 0x82], b"webm"));
    let info = ebml_elem(
        &[0x15, 0x49, 0xA9, 0x66],
        &ebml_elem(&[0x2A, 0xD7, 0xB1], &1_000_000u32.to_be_bytes()),
    );
    let mut entry = ebml_elem(&[0xD7], &[1u8]); // TrackNumber = 1
    entry.extend_from_slice(&ebml_elem(&[0x83], &[2u8])); // TrackType = 2 (audio)
    entry.extend_from_slice(&ebml_elem(&[0x86], b"A_OPUS"));
    let tracks = ebml_elem(&[0x16, 0x54, 0xAE, 0x6B], &ebml_elem(&[0xAE], &entry));
    let mut seg = info;
    seg.extend_from_slice(&tracks);
    let mut out = hdr;
    out.extend_from_slice(&ebml_elem(&[0x18, 0x53, 0x80, 0x67], &seg));
    out
}

fn build_mkv_with_empty_fixed_lacing() -> Vec<u8> {
    let hdr = ebml_elem(
        &[0x1A, 0x45, 0xDF, 0xA3],
        &ebml_elem(&[0x42, 0x82], b"matroska"),
    );
    let info = ebml_elem(
        &[0x15, 0x49, 0xA9, 0x66],
        &ebml_elem(&[0x2A, 0xD7, 0xB1], &1_000_000u32.to_be_bytes()),
    );
    let mut vid = ebml_elem(&[0xB0], &64u16.to_be_bytes());
    vid.extend_from_slice(&ebml_elem(&[0xBA], &64u16.to_be_bytes()));
    let mut entry = ebml_elem(&[0xD7], &[1u8]); // TrackNumber = 1
    entry.extend_from_slice(&ebml_elem(&[0x83], &[1u8])); // TrackType = 1 (video)
    entry.extend_from_slice(&ebml_elem(&[0x86], b"V_VP9"));
    entry.extend_from_slice(&ebml_elem(&[0xE0], &vid));
    let tracks = ebml_elem(&[0x16, 0x54, 0xAE, 0x6B], &ebml_elem(&[0xAE], &entry));
    // SimpleBlock: track=1 (0x81), rel_ts=0 (0x00 0x00), flags=0x84 (keyframe + fixed-size lacing),
    // payload=[0x00] (1 frame, 0 data bytes -> would trigger chunks_exact(0) without fix).
    let simple_block = ebml_elem(&[0xA3], &[0x81, 0x00, 0x00, 0x84, 0x00]);
    let mut cluster_p = ebml_elem(&[0xE7], &[0x00]);
    cluster_p.extend_from_slice(&simple_block);
    let cluster = ebml_elem(&[0x1F, 0x43, 0xB6, 0x75], &cluster_p);

    let mut seg = info;
    seg.extend_from_slice(&tracks);
    seg.extend_from_slice(&cluster);
    let mut out = hdr;
    out.extend_from_slice(&ebml_elem(&[0x18, 0x53, 0x80, 0x67], &seg));
    out
}

fn build_mp4_with_uniform_stsz_overflow() -> Vec<u8> {
    let mut ftyp_p = b"isom\x00\x00\x02\x00isom".to_vec();
    ftyp_p.truncate(12);
    let ftyp = box_wrap(b"ftyp", &ftyp_p);

    let mut mvhd_p = vec![0u8; 100];
    mvhd_p[12..16].copy_from_slice(&1000u32.to_be_bytes());
    let mut tkhd_p = vec![0u8; 84];
    tkhd_p[3] = 3;
    let mut mdhd_p = vec![0u8; 24];
    mdhd_p[12..16].copy_from_slice(&30_000u32.to_be_bytes());
    let mut hdlr_p = vec![0u8; 24];
    hdlr_p[8..12].copy_from_slice(b"vide");
    let mut avc1_p = vec![0u8; 78];
    avc1_p[24..26].copy_from_slice(&64u16.to_be_bytes());
    avc1_p[26..28].copy_from_slice(&64u16.to_be_bytes());
    let mut stsd_p = vec![0u8; 8];
    stsd_p[4..8].copy_from_slice(&1u32.to_be_bytes());
    stsd_p.extend_from_slice(&box_wrap(b"avc1", &avc1_p));
    let mut stsz_p = vec![0u8; 12];
    stsz_p[4..8].copy_from_slice(&1u32.to_be_bytes()); // uniform_size = 1
    stsz_p[8..12].copy_from_slice(&u32::MAX.to_be_bytes()); // count = u32::MAX
    let mut stsc_p = vec![0u8; 20];
    stsc_p[4..8].copy_from_slice(&1u32.to_be_bytes());
    stsc_p[8..12].copy_from_slice(&1u32.to_be_bytes());
    stsc_p[12..16].copy_from_slice(&u32::MAX.to_be_bytes());
    stsc_p[16..20].copy_from_slice(&1u32.to_be_bytes());
    let mut stco_p = vec![0u8; 12];
    stco_p[4..8].copy_from_slice(&1u32.to_be_bytes());

    let mut stbl_p = box_wrap(b"stsd", &stsd_p);
    stbl_p.extend_from_slice(&box_wrap(b"stsz", &stsz_p));
    stbl_p.extend_from_slice(&box_wrap(b"stsc", &stsc_p));
    stbl_p.extend_from_slice(&box_wrap(b"stco", &stco_p));
    let mut mdia_p = box_wrap(b"mdhd", &mdhd_p);
    mdia_p.extend_from_slice(&box_wrap(b"hdlr", &hdlr_p));
    mdia_p.extend_from_slice(&box_wrap(b"minf", &box_wrap(b"stbl", &stbl_p)));
    let mut trak_p = box_wrap(b"tkhd", &tkhd_p);
    trak_p.extend_from_slice(&box_wrap(b"mdia", &mdia_p));
    let mut moov_p = box_wrap(b"mvhd", &mvhd_p);
    moov_p.extend_from_slice(&box_wrap(b"trak", &trak_p));

    let mut out = ftyp;
    out.extend_from_slice(&box_wrap(b"moov", &moov_p));
    out
}

fn build_yuy2_width1_avi() -> Vec<u8> {
    let mut avih = vec![0u8; 56];
    avih[0..4].copy_from_slice(&33_333u32.to_le_bytes());
    avih[16..20].copy_from_slice(&1u32.to_le_bytes());
    avih[32..36].copy_from_slice(&1u32.to_le_bytes());
    avih[36..40].copy_from_slice(&4u32.to_le_bytes());

    let mut strh = vec![0u8; 56];
    strh[0..4].copy_from_slice(b"vids");
    strh[4..8].copy_from_slice(b"YUY2");
    strh[20..24].copy_from_slice(&1u32.to_le_bytes());
    strh[24..28].copy_from_slice(&30u32.to_le_bytes());
    strh[32..36].copy_from_slice(&1u32.to_le_bytes());

    let mut strf = vec![0u8; 40];
    strf[0..4].copy_from_slice(&40u32.to_le_bytes());
    strf[4..8].copy_from_slice(&1i32.to_le_bytes()); // width = 1
    strf[8..12].copy_from_slice(&4i32.to_le_bytes()); // height = 4
    strf[12..14].copy_from_slice(&1u16.to_le_bytes());
    strf[14..16].copy_from_slice(&16u16.to_le_bytes());
    strf[16..20].copy_from_slice(b"YUY2");

    let chunk = |id: &[u8; 4], p: &[u8]| {
        let mut out = Vec::with_capacity(8 + p.len() + 1);
        out.extend_from_slice(id);
        out.extend_from_slice(&(p.len() as u32).to_le_bytes());
        out.extend_from_slice(p);
        if (p.len() & 1) != 0 {
            out.push(0);
        }
        out
    };
    let mut strl_p = b"strl".to_vec();
    strl_p.extend_from_slice(&chunk(b"strh", &strh));
    strl_p.extend_from_slice(&chunk(b"strf", &strf));

    let mut hdrl_p = b"hdrl".to_vec();
    hdrl_p.extend_from_slice(&chunk(b"avih", &avih));
    hdrl_p.extend_from_slice(&chunk(b"LIST", &strl_p));

    let mut movi_p = b"movi".to_vec();
    movi_p.extend_from_slice(&chunk(b"00dc", &[0u8; 8]));

    let mut body = b"AVI ".to_vec();
    body.extend_from_slice(&chunk(b"LIST", &hdrl_p));
    body.extend_from_slice(&chunk(b"LIST", &movi_p));

    let mut out = b"RIFF".to_vec();
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    out
}

fn build_webm_with_raw_vp9_packet(packet: &[u8], header_w: u16, header_h: u16) -> Vec<u8> {
    let hdr = ebml_elem(&[0x1A, 0x45, 0xDF, 0xA3], &ebml_elem(&[0x42, 0x82], b"webm"));
    let info = ebml_elem(
        &[0x15, 0x49, 0xA9, 0x66],
        &ebml_elem(&[0x2A, 0xD7, 0xB1], &1_000_000u32.to_be_bytes()),
    );
    let mut vid = ebml_elem(&[0xB0], &header_w.to_be_bytes());
    vid.extend_from_slice(&ebml_elem(&[0xBA], &header_h.to_be_bytes()));
    let mut entry = ebml_elem(&[0xD7], &[1u8]); // TrackNumber = 1
    entry.extend_from_slice(&ebml_elem(&[0x83], &[1u8])); // TrackType = 1 (video)
    entry.extend_from_slice(&ebml_elem(&[0x86], b"V_VP9"));
    entry.extend_from_slice(&ebml_elem(&[0xE0], &vid));
    let tracks = ebml_elem(&[0x16, 0x54, 0xAE, 0x6B], &ebml_elem(&[0xAE], &entry));
    let mut block = vec![0x81, 0x00, 0x00, 0x80];
    block.extend_from_slice(packet);
    let mut cluster_p = ebml_elem(&[0xE7], &[0x00]);
    cluster_p.extend_from_slice(&ebml_elem(&[0xA3], &block));
    let cluster = ebml_elem(&[0x1F, 0x43, 0xB6, 0x75], &cluster_p);
    let mut seg = info;
    seg.extend_from_slice(&tracks);
    seg.extend_from_slice(&cluster);
    let mut out = hdr;
    out.extend_from_slice(&ebml_elem(&[0x18, 0x53, 0x80, 0x67], &seg));
    out
}

fn build_oversized_vp9_keyframe(width: u32, height: u32) -> Vec<u8> {
    let mut bw = BitWriter::new();
    bw.bits(2, 2); // frame_marker
    bw.bit(0); // profile_low
    bw.bit(0); // profile_high
    bw.bit(0); // show_existing_frame
    bw.bit(0); // frame_type = KEY_FRAME
    bw.bit(1); // show_frame
    bw.bit(0); // error_resilient_mode
    bw.bits(0x49_83_42, 24); // sync code
    bw.bits(0, 3); // color_space
    bw.bit(0); // color_range
    bw.bits(width - 1, 16);
    bw.bits(height - 1, 16);
    bw.finish()
}

fn build_zero_hdr_mp4_with_oversized_sps(width_mbs: u32, height_mbs: u32) -> Vec<u8> {
    let sps = build_h264_sps_nal(width_mbs, height_mbs);
    let avcc = AvccConfig::from_sps_pps(&[sps.as_slice()], &[], 4)
        .expect("avcc")
        .to_bytes()
        .expect("avcc bytes");
    let v_cfg = VideoTrackConfig {
        codec: VideoCodecId::H264,
        coded_width: 64,
        coded_height: 64,
        rotation_degrees: 0,
        fps: Some(15.0),
        timescale: 90_000,
        codec_config: avcc,
    };
    let mut out = Vec::new();
    with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
        let mut mux = Mp4Muxer.open(&v_cfg, None, &mut out, ctx).expect("open mp4");
        mux.write_packet(
            &DemuxedPacket {
                track: TrackKind::Video,
                pts_us: 0,
                dts_us: 0,
                duration_us: Some(66_667),
                is_keyframe: true,
                data: vec![0, 0, 0, 2, 0x65, 0x88],
            },
            ctx,
        )
        .expect("write pkt");
        mux.finish(ctx).expect("finish");
    });
    // Rewrite avc1 sample entry width/height to 0x0 to mimic container header lying 0x0.
    if let Some(pos) = out.windows(4).position(|w| w == b"avc1") {
        let w_off = pos + 4 + 24;
        if w_off + 4 <= out.len() {
            out[w_off..w_off + 4].fill(0);
        }
    }
    out
}

fn build_mov_with_zero_rate_pcm() -> Vec<u8> {
    let (avcc, samples, _) = encode_h264_samples(64, 48, 15.0, 2);
    let v_cfg = VideoTrackConfig {
        codec: VideoCodecId::H264,
        coded_width: 64,
        coded_height: 48,
        rotation_degrees: 0,
        fps: Some(15.0),
        timescale: 90_000,
        codec_config: avcc,
    };
    let a_cfg = AudioTrackConfig {
        codec: AudioCodecSummary::Pcm,
        sample_rate_hz: 48_000,
        channels: 1,
        bits_per_sample: Some(16),
        codec_config: b"sowt".to_vec(),
    };
    let mut out = Vec::new();
    with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
        let mut mux = MovMuxer
            .open(&v_cfg, Some(&a_cfg), &mut out, ctx)
            .expect("open mov");
        for (i, (data, is_key)) in samples.into_iter().enumerate() {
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
            .expect("write v");
        }
        mux.write_packet(
            &DemuxedPacket {
                track: TrackKind::Audio,
                pts_us: 0,
                dts_us: 0,
                duration_us: Some(20_000),
                is_keyframe: true,
                data: vec![0u8; 64],
            },
            ctx,
        )
        .expect("write a");
        mux.finish(ctx).expect("finish mov");
    });
    // Zero both the `sowt` sample rate field and the audio `mdhd` timescale so the
    // track reports 1 Hz and verifies the resampler OOM guard rejects it cleanly.
    if let Some(pos) = out.windows(4).position(|w| w == b"sowt") {
        let sr_off = pos + 4 + 24;
        if sr_off + 4 <= out.len() {
            out[sr_off..sr_off + 4].fill(0);
        }
    }
    let audio_ts_bytes = 48_000u32.to_be_bytes();
    for i in 0..out.len().saturating_sub(24) {
        if &out[i..i + 4] == b"mdhd" && out[i + 16..i + 20] == audio_ts_bytes {
            out[i + 16..i + 20].copy_from_slice(&1u32.to_be_bytes());
        }
    }
    out
}

fn convert_bytes(
    reg: &VideoConverterRegistry,
    source: VideoFormat,
    target: VideoFormat,
    input: &[u8],
    options: VideoConversionOptions,
) -> Result<Vec<u8>, ToolkitError> {
    let staging = TempJobDir::new("video-stress-conv").expect("staging dir");
    let limits = VideoSafetyLimits::desktop();
    let cancel = CancellationToken::new();
    let ctx = VideoConversionContext {
        options: &options,
        limits: &limits,
        cancel: &cancel,
        staging_dir: &staging,
    };
    let mut out = Vec::new();
    reg.convert(source, target, Box::new(Cursor::new(input.to_vec())), &mut out, &ctx)?;
    Ok(out)
}

type EventLog = Arc<(Mutex<Vec<JobProgressEvent>>, Condvar)>;

fn make_event_log() -> (EventLog, impl Fn(JobProgressEvent) + Send + Sync + 'static) {
    let log = Arc::new((Mutex::new(Vec::new()), Condvar::new()));
    let writer = Arc::clone(&log);
    let cb = move |event: JobProgressEvent| {
        let (lock, cvar) = &*writer;
        let mut guard = lock.lock().expect("lock events");
        guard.push(event);
        cvar.notify_all();
    };
    (log, cb)
}

fn wait_for_terminal(log: &EventLog, expected: usize, timeout: Duration) -> Vec<JobProgressEvent> {
    let (lock, cvar) = &**log;
    let deadline = Instant::now() + timeout;
    let mut guard = lock.lock().expect("lock events");
    while guard
        .iter()
        .filter(|e| {
            matches!(
                e,
                JobProgressEvent::Completed { .. }
                    | JobProgressEvent::Failed { .. }
                    | JobProgressEvent::Canceled { .. }
            )
        })
        .count()
        < expected
    {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            panic!("timed out waiting for {expected} terminal events: {:?}", *guard);
        }
        let (next, _) = cvar.wait_timeout(guard, remaining).expect("wait events");
        guard = next;
    }
    guard.clone()
}

// ---------------------------------------------------------------------------
// 1. Misnamed real-world files & non-video rejections
// ---------------------------------------------------------------------------

#[test]
fn misnamed_video_files_and_non_video_rejections() {
    let work = TestDir::new("misnamed");
    let reg = VideoConverterRegistry::with_builtin_engines();

    // Generate genuine WebM bytes via MP4 -> WEBM conversion.
    let mp4_bytes = build_h264_container(VideoFormat::Mp4, 64, 48, 0, 15.0, 4, true);
    let webm_bytes = convert_bytes(
        &reg,
        VideoFormat::Mp4,
        VideoFormat::Webm,
        &mp4_bytes,
        VideoConversionOptions::default(),
    )
    .expect("mp4 -> webm fixture");
    let ts_bytes = build_h264_aac_ts(64, 48, 4);
    let flv_bytes = build_h264_aac_flv(64, 48, 4);
    let three_gp_bytes = build_h264_container(VideoFormat::ThreeGp, 64, 48, 0, 15.0, 4, true);
    let gif_bytes = build_animated_gif(64, 48, 3, 10);

    let cases = [
        ("clip.mp4", webm_bytes, VideoFormat::Webm),
        ("stream.mp4", ts_bytes, VideoFormat::Ts),
        ("archive.mkv", flv_bytes, VideoFormat::Flv),
        ("phone.mp4", three_gp_bytes, VideoFormat::ThreeGp),
        ("meme.mp4", gif_bytes, VideoFormat::Gif),
    ];

    for (name, bytes, expected_src) in cases {
        let path = work.path().join(name);
        fs::write(&path, &bytes).expect("write misnamed file");
        let insp = inspect_local_video_path(&path);
        assert!(insp.supported, "{name} should be supported: {insp:?}");
        assert_eq!(insp.detected_format, Some(expected_src), "wrong format for {name}");

        let out_mp4 = convert_bytes(
            &reg,
            expected_src,
            VideoFormat::Mp4,
            &bytes,
            VideoConversionOptions::default(),
        )
        .unwrap_or_else(|e| panic!("convert {name} ({expected_src:?}) -> MP4 failed: {e}"));
        assert_eq!(
            detect_video_format_from_bytes(&out_mp4, None),
            Some(VideoFormat::Mp4)
        );
    }

    // Plain text starting with "Git " (0x47): 376-byte (2x188) and 1024-byte files rejected.
    let mut text_376 = vec![b' '; 376];
    text_376[0..4].copy_from_slice(b"Git ");
    text_376[188..192].copy_from_slice(b"Git ");
    let text_1024 = b"Git commit history and notes ".repeat(40);
    for (name, bytes) in [
        ("fake_376.ts", text_376),
        ("fake_1024.ts", text_1024[..1024].to_vec()),
    ] {
        assert_eq!(detect_video_format_from_bytes(&bytes, Some(name)), None);
        let path = work.path().join(name);
        fs::write(&path, &bytes).expect("write fake ts");
        let insp = inspect_local_video_path(&path);
        assert!(!insp.supported, "{name} must be rejected");
    }

    // Audio-only M4A, ISOBMFF MP4, 3GP, and WebM rejected cleanly with "Audio tab" hint.
    let m4a_audio = build_audio_only_isobmff(b"M4A ", &[b"isom"]);
    let mp4_audio = build_audio_only_isobmff(b"isom", &[b"mp42"]);
    let three_gp_audio = build_audio_only_isobmff(b"3gp4", &[b"isom"]);
    let webm_audio = build_audio_only_webm();

    for (name, bytes) in [
        ("podcast.mp4", m4a_audio),
        ("audio_only.mp4", mp4_audio),
        ("memo.3gp", three_gp_audio),
        ("voice.webm", webm_audio.clone()),
    ] {
        let path = work.path().join(name);
        fs::write(&path, &bytes).expect("write audio-only file");
        let insp = inspect_local_video_path(&path);
        assert!(!insp.supported, "{name} should be rejected");
        assert!(
            insp.error.as_deref().is_some_and(|e| e.contains("Audio tab")),
            "expected Audio tab hint for {name}: {:?}",
            insp.error
        );
    }
    let err = convert_bytes(
        &reg,
        VideoFormat::Webm,
        VideoFormat::Mp4,
        &webm_audio,
        VideoConversionOptions::default(),
    )
    .expect_err("audio-only webm conversion must fail");
    assert!(
        matches!(err, ToolkitError::NoVideoTrack { .. }),
        "expected NoVideoTrack, got {err:?}"
    );
}

// ---------------------------------------------------------------------------
// 2. Rotation (90°/270°), odd-dimension GIFs, silent inputs & mute_audio
// ---------------------------------------------------------------------------

#[test]
fn rotation_odd_dimensions_silent_and_mute_audio_stress() {
    let reg = VideoConverterRegistry::with_builtin_engines();

    for rot in [90u16, 270u16] {
        let mov = build_h264_container(VideoFormat::Mov, 64, 48, rot, 15.0, 4, false);
        let meta = probe_video_header_from_bytes(&mov, None).expect("probe rotated mov");
        assert_eq!((meta.width, meta.height, meta.rotation_degrees), (Some(48), Some(64), rot));

        for target in [VideoFormat::Webm, VideoFormat::Gif, VideoFormat::Avi] {
            let out = convert_bytes(&reg, VideoFormat::Mov, target, &mov, VideoConversionOptions::default())
                .unwrap_or_else(|e| panic!("rot {rot} MOV -> {target:?} failed: {e}"));
            let om = probe_video_header_from_bytes(&out, None).expect("probe rotated output");
            assert_eq!(
                (om.width, om.height, om.rotation_degrees),
                (Some(48), Some(64), 0),
                "expected upright 48x64 with 0° matrix for rot {rot} -> {target:?}"
            );
        }

        let mp4_balanced = convert_bytes(
            &reg,
            VideoFormat::Mov,
            VideoFormat::Mp4,
            &mov,
            VideoConversionOptions {
                quality: VideoQualityPreset::Balanced,
                ..VideoConversionOptions::default()
            },
        )
        .expect("rot MOV -> MP4 balanced");
        let om = probe_video_header_from_bytes(&mp4_balanced, None).expect("probe balanced mp4");
        assert_eq!((om.width, om.height, om.rotation_degrees), (Some(48), Some(64), 0));
    }

    // Odd-dimension 133x99 animated GIF -> even 134x100 MP4 and WEBM without chroma panic.
    let odd_gif = build_animated_gif(133, 99, 4, 10);
    for target in [VideoFormat::Mp4, VideoFormat::Webm] {
        let out = convert_bytes(&reg, VideoFormat::Gif, target, &odd_gif, VideoConversionOptions::default())
            .unwrap_or_else(|e| panic!("odd gif -> {target:?} failed: {e}"));
        let om = probe_video_header_from_bytes(&out, None).expect("probe odd gif output");
        assert_eq!((om.width, om.height), (Some(134), Some(100)));
        assert!(!om.has_audio_track);
    }

    // Silent input transcodes cleanly and mute_audio strips audio across all 5 video containers.
    let av_mp4 = build_h264_container(VideoFormat::Mp4, 64, 48, 0, 15.0, 4, true);
    let av_mov = build_h264_container(VideoFormat::Mov, 64, 48, 0, 15.0, 4, true);
    let silent_mp4 = build_h264_container(VideoFormat::Mp4, 64, 48, 0, 15.0, 4, false);
    for (source, input, target) in [
        (VideoFormat::Mov, av_mov.as_slice(), VideoFormat::Mp4),
        (VideoFormat::Mp4, av_mp4.as_slice(), VideoFormat::Mkv),
        (VideoFormat::Mp4, av_mp4.as_slice(), VideoFormat::Webm),
        (VideoFormat::Mp4, av_mp4.as_slice(), VideoFormat::Mov),
        (VideoFormat::Mp4, av_mp4.as_slice(), VideoFormat::Avi),
    ] {
        let muted = convert_bytes(
            &reg,
            source,
            target,
            input,
            VideoConversionOptions {
                mute_audio: true,
                ..VideoConversionOptions::default()
            },
        )
        .unwrap_or_else(|e| panic!("mute_audio {source:?} -> {target:?} failed: {e}"));
        let mm = probe_video_header_from_bytes(&muted, None).expect("probe muted");
        assert!(!mm.has_audio_track, "expected no audio for muted {target:?}");

        if target != VideoFormat::Mp4 {
            let from_silent = convert_bytes(
                &reg,
                VideoFormat::Mp4,
                target,
                &silent_mp4,
                VideoConversionOptions::default(),
            )
            .unwrap_or_else(|e| panic!("silent MP4 -> {target:?} failed: {e}"));
            let sm = probe_video_header_from_bytes(&from_silent, None).expect("probe silent");
            assert!(!sm.has_audio_track);
        }
    }
}

// ---------------------------------------------------------------------------
// 3. Parallel cross-tab output collisions & source preservation
// ---------------------------------------------------------------------------

#[test]
fn parallel_cross_tab_output_collisions_and_input_preservation() {
    let work = TestDir::new("collisions");
    let staging_root = work.path().join("staging");
    let output_dir = work.path().join("out");
    fs::create_dir_all(&staging_root).expect("staging");
    fs::create_dir_all(&output_dir).expect("out");

    let sentinel_path = output_dir.join("demo.mp4");
    let sentinel_bytes = b"SENTINEL-DO-NOT-TOUCH";
    fs::write(&sentinel_path, sentinel_bytes).expect("write sentinel");

    let mkv_bytes = build_h264_container(VideoFormat::Mkv, 64, 48, 0, 15.0, 4, true);
    let mov_bytes = build_h264_container(VideoFormat::Mov, 64, 48, 0, 15.0, 4, true);
    let mp4_bytes = build_h264_container(VideoFormat::Mp4, 64, 48, 0, 15.0, 4, false);
    let png_bytes = build_png_bytes(48, 48);

    let demo_mkv = work.path().join("demo.mkv");
    let demo_mov = work.path().join("demo.mov");
    let clip_mp4 = work.path().join("clip.mp4");
    let clip_png = work.path().join("clip.png");
    fs::write(&demo_mkv, &mkv_bytes).expect("write demo.mkv");
    fs::write(&demo_mov, &mov_bytes).expect("write demo.mov");
    fs::write(&clip_mp4, &mp4_bytes).expect("write clip.mp4");
    fs::write(&clip_png, &png_bytes).expect("write clip.png");

    let scheduler = JobScheduler::with_domain_registries(
        Arc::new(ConverterRegistry::with_builtin_engines()),
        Arc::new(ImageConverterRegistry::with_builtin_engines()),
        Arc::new(AudioConverterRegistry::with_builtin_engines()),
        Arc::new(VideoConverterRegistry::with_builtin_engines()),
        PlatformResourceProfile::custom(4, 64 * 1024),
        staging_root.clone(),
    );

    let (events, cb1) = make_event_log();
    let cb2 = {
        let writer = Arc::clone(&events);
        move |event: JobProgressEvent| {
            let (lock, cvar) = &*writer;
            lock.lock().expect("lock").push(event);
            cvar.notify_all();
        }
    };

    scheduler.submit_video_batch(
        vec![
            VideoJobRequest {
                job_id: "vid-mkv".into(),
                input: InputSource::from_path(&demo_mkv),
                source_format: Some(VideoFormat::Mkv),
                target_format: VideoFormat::Mp4,
                output_dir: Some(output_dir.clone()),
                options: VideoConversionOptions::default(),
            },
            VideoJobRequest {
                job_id: "vid-mov".into(),
                input: InputSource::from_path(&demo_mov),
                source_format: Some(VideoFormat::Mov),
                target_format: VideoFormat::Mp4,
                output_dir: Some(output_dir.clone()),
                options: VideoConversionOptions::default(),
            },
            VideoJobRequest {
                job_id: "vid-gif".into(),
                input: InputSource::from_path(&clip_mp4),
                source_format: Some(VideoFormat::Mp4),
                target_format: VideoFormat::Gif,
                output_dir: Some(output_dir.clone()),
                options: VideoConversionOptions::default(),
            },
        ],
        cb1,
    );
    scheduler.submit_image_batch(
        vec![ImageJobRequest {
            job_id: "img-gif".into(),
            input: InputSource::from_path(&clip_png),
            source_format: Some(ImageFormat::Png),
            target_format: ImageFormat::Gif,
            output_dir: Some(output_dir.clone()),
            options: ImageConversionOptions::default(),
        }],
        cb2,
    );

    let captured = wait_for_terminal(&events, 4, Duration::from_secs(30));
    let mut mp4_outputs: Vec<PathBuf> = Vec::new();
    let mut gif_outputs: Vec<PathBuf> = Vec::new();
    for ev in &captured {
        match ev {
            JobProgressEvent::Completed {
                job_id,
                output_path,
                output_size,
            } => {
                assert!(*output_size > 0);
                if job_id == "vid-mkv" || job_id == "vid-mov" {
                    mp4_outputs.push(output_path.clone());
                } else {
                    gif_outputs.push(output_path.clone());
                }
            }
            JobProgressEvent::Failed { job_id, message, .. } => {
                panic!("unexpected failure for {job_id}: {message}");
            }
            JobProgressEvent::Canceled { job_id } => {
                panic!("unexpected cancel for {job_id}");
            }
            _ => {}
        }
    }

    mp4_outputs.sort();
    gif_outputs.sort();
    assert_eq!(
        mp4_outputs,
        vec![output_dir.join("demo (1).mp4"), output_dir.join("demo (2).mp4")]
    );
    assert_eq!(
        gif_outputs,
        vec![output_dir.join("clip (1).gif"), output_dir.join("clip.gif")]
    );

    // Sentinel and all source files remain byte-for-byte untouched.
    assert_eq!(fs::read(&sentinel_path).expect("sentinel"), sentinel_bytes);
    assert_eq!(fs::read(&demo_mkv).expect("demo.mkv"), mkv_bytes);
    assert_eq!(fs::read(&demo_mov).expect("demo.mov"), mov_bytes);
    assert_eq!(fs::read(&clip_mp4).expect("clip.mp4"), mp4_bytes);
    assert_eq!(fs::read(&clip_png).expect("clip.png"), png_bytes);

    assert_no_tmp_files(&output_dir);
    assert_staging_empty(&staging_root);
}

// ---------------------------------------------------------------------------
// 4. Live JobScheduler mid-flight cancellation & video concurrency cap
// ---------------------------------------------------------------------------

#[test]
fn live_scheduler_mid_flight_cancellation_and_video_concurrency_cap() {
    let work = TestDir::new("cancel-cap");
    let staging_root = work.path().join("staging");
    let output_dir = work.path().join("out");
    fs::create_dir_all(&staging_root).expect("staging");
    fs::create_dir_all(&output_dir).expect("out");

    let reg = VideoConverterRegistry::with_builtin_engines();
    let mp4_heavy = build_h264_container(VideoFormat::Mp4, 160, 120, 0, 15.0, 24, false);
    let mov_heavy = build_h264_container(VideoFormat::Mov, 160, 120, 0, 15.0, 24, false);
    let avi_heavy = convert_bytes(
        &reg,
        VideoFormat::Mp4,
        VideoFormat::Avi,
        &mp4_heavy,
        VideoConversionOptions::default(),
    )
    .expect("mp4 -> avi fixture");

    let mp4_path = work.path().join("heavy.mp4");
    let mov_path = work.path().join("heavy.mov");
    let avi_path = work.path().join("heavy.avi");
    let txt_1 = work.path().join("note1.txt");
    let txt_2 = work.path().join("note2.txt");
    fs::write(&mp4_path, &mp4_heavy).expect("write mp4");
    fs::write(&mov_path, &mov_heavy).expect("write mov");
    fs::write(&avi_path, &avi_heavy).expect("write avi");
    fs::write(&txt_1, b"Hello world doc 1").expect("write txt1");
    fs::write(&txt_2, b"Hello world doc 2").expect("write txt2");

    // Pre-canceled token check on direct converter calls.
    for (src, dst, data) in [
        (VideoFormat::Mp4, VideoFormat::Webm, mp4_heavy.as_slice()),
        (VideoFormat::Mov, VideoFormat::Gif, mov_heavy.as_slice()),
        (VideoFormat::Avi, VideoFormat::Mp4, avi_heavy.as_slice()),
    ] {
        let staging = TempJobDir::new("video-precancel").expect("staging");
        let cancel = CancellationToken::new();
        cancel.cancel();
        let limits = VideoSafetyLimits::desktop();
        let opts = VideoConversionOptions::default();
        let ctx = VideoConversionContext {
            options: &opts,
            limits: &limits,
            cancel: &cancel,
            staging_dir: &staging,
        };
        let mut out = Vec::new();
        let err = reg
            .convert(src, dst, Box::new(Cursor::new(data.to_vec())), &mut out, &ctx)
            .expect_err("pre-canceled conversion must return Canceled");
        assert!(matches!(err, ToolkitError::Canceled), "got {err:?}");
    }

    let profile = PlatformResourceProfile::custom(3, 64 * 1024).with_max_concurrent_video_jobs(1);
    let scheduler = JobScheduler::with_domain_registries(
        Arc::new(ConverterRegistry::with_builtin_engines()),
        Arc::new(ImageConverterRegistry::with_builtin_engines()),
        Arc::new(AudioConverterRegistry::with_builtin_engines()),
        Arc::new(reg),
        profile,
        staging_root.clone(),
    );

    let (events, v_cb) = make_event_log();
    let d_cb = {
        let writer = Arc::clone(&events);
        move |event: JobProgressEvent| {
            let (lock, cvar) = &*writer;
            lock.lock().expect("lock").push(event);
            cvar.notify_all();
        }
    };

    let video_ids = vec!["v-webm".to_string(), "v-gif".to_string(), "v-mp4".to_string()];
    scheduler.submit_video_batch(
        vec![
            VideoJobRequest {
                job_id: "v-webm".into(),
                input: InputSource::from_path(&mp4_path),
                source_format: Some(VideoFormat::Mp4),
                target_format: VideoFormat::Webm,
                output_dir: Some(output_dir.clone()),
                options: VideoConversionOptions::default(),
            },
            VideoJobRequest {
                job_id: "v-gif".into(),
                input: InputSource::from_path(&mov_path),
                source_format: Some(VideoFormat::Mov),
                target_format: VideoFormat::Gif,
                output_dir: Some(output_dir.clone()),
                options: VideoConversionOptions::default(),
            },
            VideoJobRequest {
                job_id: "v-mp4".into(),
                input: InputSource::from_path(&avi_path),
                source_format: Some(VideoFormat::Avi),
                target_format: VideoFormat::Mp4,
                output_dir: Some(output_dir.clone()),
                options: VideoConversionOptions::default(),
            },
        ],
        v_cb,
    );
    scheduler.submit_batch(
        vec![
            JobRequest {
                job_id: "d-1".into(),
                input: InputSource::from_path(&txt_1),
                source_format: Some(DocFormat::Txt),
                target_format: DocFormat::Md,
                output_dir: Some(output_dir.clone()),
                options: ConversionOptions::default(),
            },
            JobRequest {
                job_id: "d-2".into(),
                input: InputSource::from_path(&txt_2),
                source_format: Some(DocFormat::Txt),
                target_format: DocFormat::Md,
                output_dir: Some(output_dir.clone()),
                options: ConversionOptions::default(),
            },
        ],
        d_cb,
    );

    // Both TXT -> MD jobs should finish promptly even while heavy video jobs occupy 1 slot.
    let doc_wait = wait_for_terminal(&events, 2, Duration::from_secs(10));
    for doc_id in ["d-1", "d-2"] {
        assert!(
            doc_wait
                .iter()
                .any(|e| matches!(e, JobProgressEvent::Completed { job_id, .. } if job_id == doc_id)),
            "expected {doc_id} to complete despite queued video jobs: {doc_wait:?}"
        );
    }

    // Cancel all video jobs mid-flight and confirm zero leftovers.
    let _ = scheduler.cancel_jobs(&video_ids);
    let final_events = wait_for_terminal(&events, 5, Duration::from_secs(30));
    assert_eq!(scheduler.active_job_count(), 0);
    for vid_id in &video_ids {
        let was_canceled = final_events
            .iter()
            .any(|e| matches!(e, JobProgressEvent::Canceled { job_id } if job_id == vid_id));
        let completed_ok = final_events
            .iter()
            .any(|e| matches!(e, JobProgressEvent::Completed { job_id, .. } if job_id == vid_id));
        assert!(
            was_canceled || completed_ok,
            "expected {vid_id} to cancel or complete cleanly: {final_events:?}"
        );
    }
    assert_no_tmp_files(&output_dir);
    assert_staging_empty(&staging_root);
}

// ---------------------------------------------------------------------------
// 5. Truncated/corrupted byte resilience across all 9 formats + audit regressions
// ---------------------------------------------------------------------------

#[test]
fn truncated_corrupted_and_audit_regression_resilience_all_nine_formats() {
    let reg = VideoConverterRegistry::with_builtin_engines();

    let headers: [(VideoFormat, &[u8]); 9] = [
        (VideoFormat::Mp4, b"\x00\x00\x00\x18ftypisom\x00\x00\x02\x00isommp42"),
        (VideoFormat::Mkv, b"\x1A\x45\xDF\xA3\x93\x42\x82\x88matroska"),
        (VideoFormat::Webm, b"\x1A\x45\xDF\xA3\x8F\x42\x82\x84webm"),
        (VideoFormat::Mov, b"\x00\x00\x00\x14ftypqt  \x00\x00\x02\x00qt  "),
        (VideoFormat::Avi, b"RIFF\x24\x00\x00\x00AVI LIST\x18\x00\x00\x00hdrl"),
        (VideoFormat::Gif, b"GIF89a\x10\x00\x10\x00\x00\x00\x00"),
        (VideoFormat::Ts, b"\x47\x40\x00\x10\x00\x00\xB0\x0D\x00\x01\xC1\x00\x00"),
        (VideoFormat::Flv, b"FLV\x01\x05\x00\x00\x00\x09\x00\x00\x00\x00"),
        (VideoFormat::ThreeGp, b"\x00\x00\x00\x14ftyp3gp5\x00\x00\x02\x00isom"),
    ];

    for (fmt, hdr) in headers {
        let target = fmt.default_target();
        let half = &hdr[..hdr.len() / 2];
        let mut flipped = hdr.to_vec();
        for b in flipped.iter_mut().skip(4) {
            *b ^= 0xFF;
        }
        let mut oversized = hdr.to_vec();
        oversized.extend_from_slice(&[0xFF; 64]);

        for payload in [b"".as_slice(), &hdr[..hdr.len().min(4)], half, &flipped, &oversized] {
            let _ = detect_video_format_from_bytes(payload, None);
            let _ = probe_video_header_from_bytes(payload, None);
            let err = convert_bytes(&reg, fmt, target, payload, VideoConversionOptions::default())
                .expect_err("corrupt/truncated payload must error cleanly");
            assert!(
                matches!(
                    err,
                    ToolkitError::MalformedVideo { .. }
                        | ToolkitError::NoVideoTrack { .. }
                        | ToolkitError::UnsupportedVideoFormat
                        | ToolkitError::UnsupportedVideoCodec { .. }
                        | ToolkitError::VideoDimensionsTooLarge { .. }
                        | ToolkitError::Io(_)
                ),
                "unexpected error for {fmt:?}: {err:?}"
            );
        }
    }

    // Regression 1: MKV fixed-size lacing with 1-byte payload (no chunks_exact(0) panic).
    let bad_lacing_mkv = build_mkv_with_empty_fixed_lacing();
    let err = convert_bytes(
        &reg,
        VideoFormat::Mkv,
        VideoFormat::Mp4,
        &bad_lacing_mkv,
        VideoConversionOptions::default(),
    )
    .expect_err("empty fixed-size lacing must fail");
    assert!(
        matches!(err, ToolkitError::MalformedVideo { ref reason, .. } if reason.contains("Fixed lacing")),
        "expected MalformedVideo(Fixed lacing) for empty fixed lacing, got {err:?}"
    );

    // Regression 2: High-profile H.264 SPS with delta_scale = i32::MAX (no i32 overflow panic).
    let bad_sps = build_extreme_scaling_list_sps();
    assert!(parse_h264_sps(&bad_sps).is_none());

    // Regression 3: MP4 uniform stsz with count = u32::MAX immediately rejected.
    let bad_stsz_mp4 = build_mp4_with_uniform_stsz_overflow();
    let err = convert_bytes(
        &reg,
        VideoFormat::Mp4,
        VideoFormat::Mkv,
        &bad_stsz_mp4,
        VideoConversionOptions::default(),
    )
    .expect_err("uniform stsz u32::MAX must fail");
    assert!(
        matches!(err, ToolkitError::MalformedVideo { .. }),
        "expected MalformedVideo for uniform stsz overflow, got {err:?}"
    );

    // Regression 4: AVI YUY2 with width = 1 rejected cleanly (no OOB panic).
    let bad_yuy2_avi = build_yuy2_width1_avi();
    let err = convert_bytes(
        &reg,
        VideoFormat::Avi,
        VideoFormat::Mp4,
        &bad_yuy2_avi,
        VideoConversionOptions::default(),
    )
    .expect_err("YUY2 width=1 must fail");
    assert!(
        matches!(err, ToolkitError::MalformedVideo { .. }),
        "expected MalformedVideo for YUY2 width=1, got {err:?}"
    );

    // Regression 5: Crafted 10-byte VP9 superframe (32-bit rusty_vp9 overflow guard).
    let bad_sf_pkt = [0xD9u8, 0xFF, 0xFF, 0xFF, 0xFF, 0x02, 0x00, 0x00, 0x00, 0xD9];
    let bad_sf_webm = build_webm_with_raw_vp9_packet(&bad_sf_pkt, 64, 64);
    let err = convert_bytes(
        &reg,
        VideoFormat::Webm,
        VideoFormat::Mp4,
        &bad_sf_webm,
        VideoConversionOptions::default(),
    )
    .expect_err("malformed VP9 superframe must fail");
    assert!(
        matches!(err, ToolkitError::MalformedVideo { ref reason, .. } if reason.contains("superframe")),
        "expected MalformedVideo(superframe) for bad VP9 superframe, got {err:?}"
    );

    // Regression 6: 8192x8192 VP9 keyframe header inside a 64x64 WebM rejected pre-decode.
    let huge_vp9_kf = build_oversized_vp9_keyframe(8_192, 8_192);
    let huge_vp9_webm = build_webm_with_raw_vp9_packet(&huge_vp9_kf, 64, 64);
    let err = convert_bytes(
        &reg,
        VideoFormat::Webm,
        VideoFormat::Mp4,
        &huge_vp9_webm,
        VideoConversionOptions::default(),
    )
    .expect_err("8192x8192 VP9 keyframe must fail pre-decode");
    assert!(
        matches!(err, ToolkitError::VideoDimensionsTooLarge { .. }),
        "expected VideoDimensionsTooLarge for 8192x8192 VP9, got {err:?}"
    );

    // Regression 7: 6144x6144 H.264 avcC SPS inside a 0x0 MP4 rejected pre-decode.
    let huge_h264_mp4 = build_zero_hdr_mp4_with_oversized_sps(384, 384);
    let err = convert_bytes(
        &reg,
        VideoFormat::Mp4,
        VideoFormat::Avi,
        &huge_h264_mp4,
        VideoConversionOptions::default(),
    )
    .expect_err("6144x6144 H.264 SPS must fail pre-decode");
    assert!(
        matches!(err, ToolkitError::VideoDimensionsTooLarge { .. }),
        "expected VideoDimensionsTooLarge for 6144x6144 H.264, got {err:?}"
    );

    // Regression 8: Corrupt MOV with sample_rate_hz = 0 PCM audio rejected without OOM.
    let zero_sr_mov = build_mov_with_zero_rate_pcm();
    let err = convert_bytes(
        &reg,
        VideoFormat::Mov,
        VideoFormat::Webm,
        &zero_sr_mov,
        VideoConversionOptions::default(),
    )
    .expect_err("0 Hz PCM audio must fail cleanly without OOM");
    assert!(
        matches!(
            err,
            ToolkitError::MalformedAudio { .. } | ToolkitError::MalformedVideo { .. }
        ),
        "expected MalformedAudio/MalformedVideo for 0 Hz PCM, got {err:?}"
    );
}
