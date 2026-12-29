use std::f32::consts::TAU;
use std::fs;
use std::io::Cursor;

use rusty_aac::{
    audio_specific_config_bytes, sf_index_for_rate, AacEncoder, AacEncoderConfig,
    Error as AacError,
};

use toolkit_core::engines::audio::{
    AudioConversionContext, AudioConversionOptions, AudioConverterRegistry, AudioSafetyLimits,
};
use toolkit_core::engines::video::containers::avi::{check_avi_riff_size_limit, AviDemuxer, AviMuxer};
use toolkit_core::engines::video::containers::ebml::MkvDemuxer;
use toolkit_core::engines::video::containers::flv::FlvDemuxer;
use toolkit_core::engines::video::containers::isobmff::{MovDemuxer, Mp4Demuxer, Mp4Muxer};
use toolkit_core::engines::video::containers::mpegts::TsDemuxer;
use toolkit_core::engines::video::nal_bitstream::AvccConfig;
use toolkit_core::engines::video::{
    AudioTrackConfig, DemuxedPacket, TrackKind, VideoConversionContext, VideoConversionOptions,
    VideoConverterRegistry, VideoDemuxer, VideoMuxer, VideoSafetyLimits, VideoTrackConfig,
};
use toolkit_core::engines::CancellationToken;
use toolkit_core::error::ToolkitError;
use toolkit_core::formats::{
    detect_video_format_from_bytes, probe_video_header_from_bytes, AudioCodecSummary, AudioFormat,
    VideoCodecId, VideoFormat,
};
use toolkit_core::io::TempJobDir;

// ---------------------------------------------------------------------------
// Programmatic Bitstream & Container Fixture Helpers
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
        let code = val + 1;
        let len = 32 - code.leading_zeros() as usize;
        for _ in 0..(len - 1) {
            self.bit(0);
        }
        self.bits(code, len);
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

fn build_h264_sps(width_mbs: u32, height_mbs: u32, vui_fps: Option<(u32, u32)>) -> Vec<u8> {
    let mut bw = BitWriter::new();
    bw.bits(66, 8); // Baseline
    bw.bits(0xC0, 8);
    bw.bits(30, 8); // Level 3.0
    bw.ue(0);
    bw.ue(0); // log2_max_frame_num_minus4
    bw.ue(0); // pic_order_cnt_type
    bw.ue(0); // log2_max_poc_lsb_minus4
    bw.ue(2); // max_num_ref_frames
    bw.bit(0);
    bw.ue(width_mbs - 1);
    bw.ue(height_mbs - 1);
    bw.bit(1); // frame_mbs_only_flag
    bw.bit(1); // direct_8x8_inference_flag
    bw.bit(0); // frame_cropping_flag
    if let Some((num_units, time_scale)) = vui_fps {
        bw.bit(1); // vui_parameters_present_flag
        bw.bit(0);
        bw.bit(0);
        bw.bit(0);
        bw.bit(0);
        bw.bit(1); // timing_info_present_flag
        bw.bits(num_units, 32);
        bw.bits(time_scale, 32);
        bw.bit(1);
    } else {
        bw.bit(0);
    }
    let mut nal = vec![0x67];
    nal.extend_from_slice(&add_emulation_prevention(&bw.finish()));
    nal
}

fn build_dummy_pps() -> Vec<u8> {
    vec![0x68, 0xCE, 0x3C, 0x80]
}

fn build_avcc_sample(nalus: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for nalu in nalus {
        out.extend_from_slice(&(nalu.len() as u32).to_be_bytes());
        out.extend_from_slice(nalu);
    }
    out
}

fn encode_aac_packets(sample_rate: u32, channels: u8, frames: usize) -> (Vec<u8>, Vec<Vec<u8>>) {
    let ch = channels as usize;
    let mut pcm = Vec::with_capacity(frames * ch);
    for i in 0..frames {
        let s = (TAU * 440.0 * (i as f32) / (sample_rate as f32)).sin() * 0.4;
        for _ in 0..ch {
            pcm.push(s);
        }
    }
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
    let sf_idx = sf_index_for_rate(sample_rate).expect("valid AAC rate");
    let frame_len = raw_aac.len() + 7;
    let ch = channels & 0x07;
    let mut out = Vec::with_capacity(frame_len);
    out.extend_from_slice(&[
        0xFF,
        0xF1,
        (1 << 6) | ((sf_idx & 0x0F) << 2) | ((ch >> 2) & 0x01),
        ((ch & 0x03) << 6) | (((frame_len >> 11) & 0x03) as u8),
        ((frame_len >> 3) & 0xFF) as u8,
        (((frame_len & 0x07) as u8) << 5) | 0x1F,
        0xFC,
    ]);
    out.extend_from_slice(raw_aac);
    out
}

fn rms_energy_of_wav(wav_bytes: &[u8]) -> f32 {
    let mut cursor = Cursor::new(wav_bytes);
    let reader = hound::WavReader::new(&mut cursor).expect("parse wav");
    let mut sum_sq = 0.0f64;
    let mut count = 0usize;
    for s in reader.into_samples::<i16>() {
        let v = (s.expect("wav sample") as f64) / 32_768.0;
        sum_sq += v * v;
        count += 1;
    }
    if count == 0 {
        0.0
    } else {
        (sum_sq / (count as f64)).sqrt() as f32
    }
}

fn with_video_ctx<F: FnOnce(&VideoConversionContext<'_>, &TempJobDir)>(
    options: VideoConversionOptions,
    f: F,
) {
    let staging = TempJobDir::new("video-legacy-test").expect("staging dir");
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

fn find_isobmff_box(bytes: &[u8], target: &[u8; 4]) -> Option<(usize, usize)> {
    let mut pos = 0usize;
    while pos + 8 <= bytes.len() {
        let sz = u32::from_be_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]])
            as usize;
        if sz < 8 || pos + sz > bytes.len() {
            return None;
        }
        if &bytes[pos + 4..pos + 8] == target {
            return Some((pos, pos + sz));
        }
        pos += sz;
    }
    None
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn riff_chunk(id: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len() + 1);
    out.extend_from_slice(id);
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    if (payload.len() & 1) != 0 {
        out.push(0);
    }
    out
}

// ---------------------------------------------------------------------------
// MPEG-TS / M2TS Fixture Builder
// ---------------------------------------------------------------------------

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

fn packetize_ts(
    pid: u16,
    cc: &mut u8,
    mut payload: &[u8],
    pusi_first: bool,
    m2ts: bool,
    out: &mut Vec<u8>,
) {
    let mut first = true;
    while !payload.is_empty() || first {
        let take = payload.len().min(184);
        let stuff = 184 - take;
        if m2ts {
            out.extend_from_slice(&0u32.to_be_bytes());
        }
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

fn build_pat_section(pmt_pid: u16) -> Vec<u8> {
    let mut sec = vec![
        0x00, // pointer field
        0x00, // table_id PAT
        0xB0, 0x0D, // section length = 13
        0x00, 0x01, // transport_stream_id
        0xC1, 0x00, 0x00, // flags/ver/sec/last_sec
        0x00, 0x01, // program_number = 1
        0xE0 | (((pmt_pid >> 8) & 0x1F) as u8),
        (pmt_pid & 0xFF) as u8,
    ];
    sec.extend_from_slice(&[0u8; 4]); // CRC placeholder
    sec
}

fn build_pmt_section(video_pid: u16, video_stream_type: u8, audio: Option<(u16, u8)>) -> Vec<u8> {
    let mut body = vec![
        0x00, 0x01, // program_number
        0xC1, 0x00, 0x00,
        0xE0 | (((video_pid >> 8) & 0x1F) as u8),
        (video_pid & 0xFF) as u8,
        0xF0, 0x00, // program_info_length = 0
        video_stream_type,
        0xE0 | (((video_pid >> 8) & 0x1F) as u8),
        (video_pid & 0xFF) as u8,
        0xF0, 0x00, // ES_info_length = 0
    ];
    if let Some((apid, stype)) = audio {
        body.extend_from_slice(&[
            stype,
            0xE0 | (((apid >> 8) & 0x1F) as u8),
            (apid & 0xFF) as u8,
            0xF0, 0x00,
        ]);
    }
    let sec_len = body.len() + 4;
    let mut sec = vec![
        0x00, // pointer field
        0x02, // table_id PMT
        0xB0 | (((sec_len >> 8) & 0x0F) as u8),
        (sec_len & 0xFF) as u8,
    ];
    sec.extend_from_slice(&body);
    sec.extend_from_slice(&[0u8; 4]); // CRC placeholder
    sec
}

fn build_pes(stream_id: u8, pts: u64, dts: Option<u64>, es_data: &[u8]) -> Vec<u8> {
    let (flags, hdr_len, ts_bytes): (u8, u8, Vec<u8>) = match dts {
        Some(d) => {
            let mut b = Vec::with_capacity(10);
            b.extend_from_slice(&encode_pts_33(0x03, pts));
            b.extend_from_slice(&encode_pts_33(0x01, d));
            (0xC0, 10, b)
        }
        None => (0x80, 5, encode_pts_33(0x02, pts).to_vec()),
    };
    let pes_len = if stream_id == 0xE0 {
        0u16 // Unbounded video PES (standard in MPEG-TS)
    } else {
        (3 + hdr_len as usize + es_data.len()) as u16
    };
    let mut pes = Vec::with_capacity(9 + ts_bytes.len() + es_data.len());
    pes.extend_from_slice(&[0x00, 0x00, 0x01, stream_id]);
    pes.extend_from_slice(&pes_len.to_be_bytes());
    pes.extend_from_slice(&[0x80, flags, hdr_len]);
    pes.extend_from_slice(&ts_bytes);
    pes.extend_from_slice(es_data);
    pes
}

fn build_ts_h264_aac(
    m2ts: bool,
    start_pts: u64,
    num_video_frames: usize,
    inject_dropout_after_frame: Option<usize>,
) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let sps = build_h264_sps(20, 15, Some((1, 60))); // 320x240 @ 30 fps
    let pps = build_dummy_pps();
    let (asc, raw_aac_packets) = encode_aac_packets(48_000, 2, 10_240);
    let _ = asc;

    let mut out = Vec::new();
    let mut pat_cc = 0u8;
    let mut pmt_cc = 0u8;
    let mut v_cc = 0u8;
    let mut a_cc = 0u8;

    let pmt_pid = 0x1000u16;
    let video_pid = 0x0100u16;
    let audio_pid = 0x0101u16;
    let pat = build_pat_section(pmt_pid);
    let pmt = build_pmt_section(video_pid, 0x1B, Some((audio_pid, 0x0F)));

    packetize_ts(0x0000, &mut pat_cc, &pat, true, m2ts, &mut out);
    packetize_ts(pmt_pid, &mut pmt_cc, &pmt, true, m2ts, &mut out);

    for i in 0..num_video_frames {
        let pts = start_pts.wrapping_add((i as u64) * 3_000) & ((1u64 << 33) - 1);
        let mut es = Vec::new();
        // AUD
        es.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x09, 0xF0]);
        if i == 0 {
            es.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
            es.extend_from_slice(&sps);
            es.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
            es.extend_from_slice(&pps);
            // IDR slice with first_mb_in_slice = 0 (MSB 1)
            es.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, i as u8, 0xAA, 0xBB]);
        } else {
            // Non-IDR P-slice with first_mb_in_slice = 0 (MSB 1)
            es.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x41, 0x9A, 0x22, i as u8, 0xCC, 0xDD]);
        }
        let v_pes = build_pes(0xE0, pts, Some(pts), &es);
        packetize_ts(video_pid, &mut v_cc, &v_pes, true, m2ts, &mut out);

        if inject_dropout_after_frame == Some(i) {
            out.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF, 0x11, 0x22, 0x33]);
            // Repeat PAT/PMT after dropout just like a real broadcast
            packetize_ts(0x0000, &mut pat_cc, &pat, true, m2ts, &mut out);
            packetize_ts(pmt_pid, &mut pmt_cc, &pmt, true, m2ts, &mut out);
        }

        if let Some(raw_aac) = raw_aac_packets.get(i) {
            let adts = wrap_adts(raw_aac, 48_000, 2);
            let a_pts = start_pts.wrapping_add((i as u64) * 1_920) & ((1u64 << 33) - 1);
            let a_pes = build_pes(0xC0, a_pts, None, &adts);
            packetize_ts(audio_pid, &mut a_cc, &a_pes, true, m2ts, &mut out);
        }
    }

    (out, sps, pps)
}

// ---------------------------------------------------------------------------
// FLV Fixture Builder
// ---------------------------------------------------------------------------

fn push_flv_tag(out: &mut Vec<u8>, tag_type: u8, dts_ms: u32, payload: &[u8]) {
    let data_size = payload.len() as u32;
    let ts_lo = dts_ms & 0x00FF_FFFF;
    let ts_ext = (dts_ms >> 24) as u8;
    out.push(tag_type);
    out.push(((data_size >> 16) & 0xFF) as u8);
    out.push(((data_size >> 8) & 0xFF) as u8);
    out.push((data_size & 0xFF) as u8);
    out.push(((ts_lo >> 16) & 0xFF) as u8);
    out.push(((ts_lo >> 8) & 0xFF) as u8);
    out.push((ts_lo & 0xFF) as u8);
    out.push(ts_ext);
    out.extend_from_slice(&[0, 0, 0]); // stream_id
    out.extend_from_slice(payload);
    let prev_size = 11 + data_size;
    out.extend_from_slice(&prev_size.to_be_bytes());
}

fn push_amf0_num_prop(out: &mut Vec<u8>, key: &str, val: f64) {
    out.extend_from_slice(&(key.len() as u16).to_be_bytes());
    out.extend_from_slice(key.as_bytes());
    out.push(0x00);
    out.extend_from_slice(&val.to_be_bytes());
}

fn push_amf0_str_prop(out: &mut Vec<u8>, key: &str, val: &str) {
    out.extend_from_slice(&(key.len() as u16).to_be_bytes());
    out.extend_from_slice(key.as_bytes());
    out.push(0x02);
    out.extend_from_slice(&(val.len() as u16).to_be_bytes());
    out.extend_from_slice(val.as_bytes());
}

fn build_flv_h264_aac_with_bframe_cts() -> Vec<u8> {
    let sps = build_h264_sps(20, 15, Some((1, 60)));
    let pps = build_dummy_pps();
    let avcc = AvccConfig::from_sps_pps(&[&sps], &[&pps], 4)
        .expect("avcc")
        .to_bytes()
        .expect("avcc bytes");
    let (asc, raw_aac_packets) = encode_aac_packets(48_000, 2, 10_240);

    let mut flv = Vec::new();
    flv.extend_from_slice(b"FLV\x01\x05\x00\x00\x00\x09\x00\x00\x00\x00");

    // onMetaData tag containing PII strings that must NOT leak into remuxed output.
    let mut meta = Vec::new();
    meta.push(0x02);
    meta.extend_from_slice(&10u16.to_be_bytes());
    meta.extend_from_slice(b"onMetaData");
    meta.push(0x08); // ECMA array
    meta.extend_from_slice(&4u32.to_be_bytes());
    push_amf0_num_prop(&mut meta, "width", 320.0);
    push_amf0_num_prop(&mut meta, "height", 240.0);
    push_amf0_str_prop(&mut meta, "author", "SECRET_AUTHOR_PII");
    push_amf0_str_prop(&mut meta, "encoder", "PRIVATE_ENCODER_TAG");
    meta.extend_from_slice(&[0x00, 0x00, 0x09]);
    push_flv_tag(&mut flv, 18, 0, &meta);

    // AVC sequence header.
    let mut v_seq = vec![0x17, 0x00, 0x00, 0x00, 0x00];
    v_seq.extend_from_slice(&avcc);
    push_flv_tag(&mut flv, 9, 0, &v_seq);

    // AAC sequence header (deliberately set FLV header byte to 0xAE = 22.05 kHz mono,
    // while real AudioSpecificConfig is 48 kHz stereo!).
    let mut a_seq = vec![0xAE, 0x00];
    a_seq.extend_from_slice(&asc);
    push_flv_tag(&mut flv, 8, 0, &a_seq);

    // Video frames with positive (+80 ms) and negative (-20 ms) signed 24-bit CTS.
    let frames: [(u32, i32, bool, &[u8]); 4] = [
        (0, 40, true, &[0x65, 0x88, 0x01, 0x02]),
        (33, 80, false, &[0x41, 0x9A, 0x03, 0x04]),
        (66, -20, false, &[0x41, 0x9A, 0x05, 0x06]),
        (100, 0, false, &[0x41, 0x9A, 0x07, 0x08]),
    ];
    for (dts_ms, cts_ms, is_kf, nal) in frames {
        let b0 = if is_kf { 0x17 } else { 0x27 };
        let cts24 = (cts_ms as u32) & 0x00FF_FFFF;
        let mut tag = vec![
            b0,
            0x01,
            ((cts24 >> 16) & 0xFF) as u8,
            ((cts24 >> 8) & 0xFF) as u8,
            (cts24 & 0xFF) as u8,
        ];
        tag.extend_from_slice(&build_avcc_sample(&[nal]));
        push_flv_tag(&mut flv, 9, dts_ms, &tag);
    }

    for (i, aac) in raw_aac_packets.iter().take(6).enumerate() {
        let mut a_tag = vec![0xAE, 0x01];
        a_tag.extend_from_slice(aac);
        push_flv_tag(&mut flv, 8, (i as u32) * 21, &a_tag);
    }

    flv
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn avi_mjpg_pcm_roundtrip_and_headers() {
    let video_cfg = VideoTrackConfig {
        codec: VideoCodecId::Mjpeg,
        coded_width: 320,
        coded_height: 240,
        rotation_degrees: 0,
        fps: Some(29.97),
        timescale: 30_000,
        codec_config: Vec::new(),
    };
    let audio_cfg = AudioTrackConfig {
        codec: AudioCodecSummary::Pcm,
        sample_rate_hz: 48_000,
        channels: 2,
        bits_per_sample: Some(16),
        codec_config: b"sowt".to_vec(),
    };

    let frames = [
        vec![0xFF, 0xD8, 0xFF, 0xE0, 0x01, 0xFF, 0xD9], // odd length (7 bytes) tests RIFF pad
        vec![0xFF, 0xD8, 0xFF, 0xE0, 0x02, 0x03, 0xFF, 0xD9],
        vec![0xFF, 0xD8, 0xFF, 0xE0, 0x04, 0x05, 0x06, 0xFF, 0xD9],
    ];
    let pcm_chunk: Vec<u8> = (0..1600i16)
        .flat_map(|i| {
            let s = ((i as f32 * 0.05).sin() * 12_000.0) as i16;
            [s.to_le_bytes()[0], s.to_le_bytes()[1], s.to_le_bytes()[0], s.to_le_bytes()[1]]
        })
        .collect();

    let mut avi_bytes = Vec::new();
    with_video_ctx(VideoConversionOptions::default(), |ctx, staging| {
        let mut mux = AviMuxer
            .open(&video_cfg, Some(&audio_cfg), &mut avi_bytes, ctx)
            .expect("open avi mux");
        for (idx, frame) in frames.iter().enumerate() {
            mux.write_packet(
                &DemuxedPacket {
                    track: TrackKind::Video,
                    pts_us: (idx as i64) * 33_366,
                    dts_us: (idx as i64) * 33_366,
                    duration_us: Some(33_366),
                    is_keyframe: true,
                    data: frame.clone(),
                },
                ctx,
            )
            .expect("write mjpg frame");
        }
        mux.write_packet(
            &DemuxedPacket {
                track: TrackKind::Audio,
                pts_us: 0,
                dts_us: 0,
                duration_us: Some(33_333),
                is_keyframe: true,
                data: pcm_chunk.clone(),
            },
            ctx,
        )
        .expect("write pcm chunk");
        mux.finish(ctx).expect("finish avi");
        assert_eq!(fs::read_dir(staging.path()).expect("read dir").count(), 0);
    });

    assert_eq!(detect_video_format_from_bytes(&avi_bytes, Some("fake.mp4")), Some(VideoFormat::Avi));
    let meta = probe_video_header_from_bytes(&avi_bytes, None).expect("probe avi");
    assert_eq!(meta.width, Some(320));
    assert_eq!(meta.height, Some(240));
    assert_eq!(meta.video_codec, Some(VideoCodecId::Mjpeg));
    assert_eq!(meta.audio_codec, Some(AudioCodecSummary::Pcm));
    assert!(contains_subslice(&avi_bytes, b"idx1"));
    assert!(!contains_subslice(&avi_bytes, b"INFO"));

    with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
        let mut stream = AviDemuxer
            .open(Box::new(Cursor::new(avi_bytes)), ctx)
            .expect("open avi demux");
        let mut out_video = Vec::new();
        let mut out_audio = Vec::new();
        while let Some(pkt) = stream.next_packet(ctx).expect("next avi pkt") {
            match pkt.track {
                TrackKind::Video => out_video.push(pkt),
                TrackKind::Audio => out_audio.push(pkt),
            }
        }
        assert_eq!(out_video.len(), 3);
        for (idx, pkt) in out_video.iter().enumerate() {
            assert!(pkt.is_keyframe);
            assert_eq!(pkt.data, frames[idx]);
        }
        assert!((out_video[1].pts_us - 33_366).abs() <= 2);
        assert_eq!(out_audio.len(), 1);
        assert_eq!(out_audio[0].data, pcm_chunk);
    });
}

#[test]
fn avi_opendml_avix_dib_vbr_audio_and_riff_limit() {
    // Verify 32-bit RIFF boundary check directly without writing 4 GiB.
    assert!(check_avi_riff_size_limit(200, 1024, 10).is_ok());
    let over = check_avi_riff_size_limit(200, u32::MAX as u64 - 16, 10);
    assert!(matches!(
        over,
        Err(ToolkitError::VideoOutputTooLarge {
            format: VideoFormat::Avi,
            ..
        })
    ));

    // Build OpenDML AVI with top-down DIB (negative biHeight), 0-byte drop frame,
    // VBR MP3 audio (dwSampleSize == 0), AVIX continuation, and chunk indx keyframes.
    let mut avih = vec![0u8; 56];
    avih[0..4].copy_from_slice(&40_000u32.to_le_bytes()); // 25 fps
    avih[16..20].copy_from_slice(&4u32.to_le_bytes());
    avih[24..28].copy_from_slice(&2u32.to_le_bytes());
    avih[32..36].copy_from_slice(&16u32.to_le_bytes());
    avih[36..40].copy_from_slice(&16u32.to_le_bytes());

    let mut v_strh = vec![0u8; 56];
    v_strh[0..4].copy_from_slice(b"vids");
    v_strh[4..8].copy_from_slice(b"DIB ");
    v_strh[20..24].copy_from_slice(&1u32.to_le_bytes());
    v_strh[24..28].copy_from_slice(&25u32.to_le_bytes());
    v_strh[32..36].copy_from_slice(&4u32.to_le_bytes());

    let mut bih = vec![0u8; 40];
    bih[0..4].copy_from_slice(&40u32.to_le_bytes());
    bih[4..8].copy_from_slice(&16i32.to_le_bytes());
    bih[8..12].copy_from_slice(&(-16i32).to_le_bytes()); // top-down DIB
    bih[12..14].copy_from_slice(&1u16.to_le_bytes());
    bih[14..16].copy_from_slice(&24u16.to_le_bytes());

    // OpenDML chunk index: [keyframe, delta, drop-frame-delta, keyframe-in-AVIX]
    let mut indx = vec![0u8; 24 + 4 * 8];
    indx[0..2].copy_from_slice(&2u16.to_le_bytes()); // wLongsPerEntry = 2
    indx[3] = 0x01; // AVI_INDEX_OF_CHUNKS
    indx[4..8].copy_from_slice(&4u32.to_le_bytes()); // nEntriesInUse = 4
    indx[8..12].copy_from_slice(b"00db");
    let sizes = [4u32, 0x8000_0004u32, 0x8000_0000u32, 4u32];
    for (i, sz) in sizes.iter().enumerate() {
        let base = 24 + i * 8;
        indx[base + 4..base + 8].copy_from_slice(&sz.to_le_bytes());
    }

    let mut v_strl = b"strl".to_vec();
    v_strl.extend_from_slice(&riff_chunk(b"strh", &v_strh));
    v_strl.extend_from_slice(&riff_chunk(b"strf", &bih));
    v_strl.extend_from_slice(&riff_chunk(b"indx", &indx));

    // VBR MP3 audio stream (dwSampleSize == 0, scale=1152, rate=48000)
    let mut a_strh = vec![0u8; 56];
    a_strh[0..4].copy_from_slice(b"auds");
    a_strh[20..24].copy_from_slice(&1152u32.to_le_bytes());
    a_strh[24..28].copy_from_slice(&48_000u32.to_le_bytes());
    a_strh[44..48].copy_from_slice(&0u32.to_le_bytes()); // VBR

    let mut wf = vec![0u8; 18];
    wf[0..2].copy_from_slice(&0x0055u16.to_le_bytes()); // MP3
    wf[2..4].copy_from_slice(&2u16.to_le_bytes());
    wf[4..8].copy_from_slice(&48_000u32.to_le_bytes());

    let mut a_strl = b"strl".to_vec();
    a_strl.extend_from_slice(&riff_chunk(b"strh", &a_strh));
    a_strl.extend_from_slice(&riff_chunk(b"strf", &wf));

    let mut hdrl = b"hdrl".to_vec();
    hdrl.extend_from_slice(&riff_chunk(b"avih", &avih));
    hdrl.extend_from_slice(&riff_chunk(b"LIST", &v_strl));
    hdrl.extend_from_slice(&riff_chunk(b"LIST", &a_strl));

    let mut movi1 = b"movi".to_vec();
    movi1.extend_from_slice(&riff_chunk(b"00db", &[1, 2, 3, 4]));
    movi1.extend_from_slice(&riff_chunk(b"01wb", &[0xFF, 0xFB, 0x90, 0x64]));
    movi1.extend_from_slice(&riff_chunk(b"00db", &[5, 6, 7, 8]));
    movi1.extend_from_slice(&riff_chunk(b"00db", &[])); // 0-byte drop frame
    movi1.extend_from_slice(&riff_chunk(b"01wb", &[0xFF, 0xFB, 0x90, 0x64, 0x00]));

    let mut avi_body = b"AVI ".to_vec();
    avi_body.extend_from_slice(&riff_chunk(b"LIST", &hdrl));
    avi_body.extend_from_slice(&riff_chunk(b"LIST", &movi1));

    let mut movi2 = b"movi".to_vec();
    movi2.extend_from_slice(&riff_chunk(b"00db", &[9, 10, 11, 12]));
    let mut avix_body = b"AVIX".to_vec();
    avix_body.extend_from_slice(&riff_chunk(b"LIST", &movi2));

    let mut full = riff_chunk(b"RIFF", &avi_body);
    full.extend_from_slice(&riff_chunk(b"RIFF", &avix_body));

    with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
        let mut stream = AviDemuxer
            .open(Box::new(Cursor::new(full)), ctx)
            .expect("open opendml avi");
        let vcfg = stream.info().video_track.as_ref().expect("vcfg");
        assert_eq!(vcfg.codec, VideoCodecId::RawVideo);
        assert_eq!(vcfg.codec_config.len(), 40);
        assert_eq!(i32::from_le_bytes(vcfg.codec_config[8..12].try_into().unwrap()), -16);

        let mut videos = Vec::new();
        let mut audios = Vec::new();
        while let Some(pkt) = stream.next_packet(ctx).expect("next pkt") {
            match pkt.track {
                TrackKind::Video => videos.push(pkt),
                TrackKind::Audio => audios.push(pkt),
            }
        }
        assert_eq!(videos.len(), 3); // drop frame omitted from output
        assert_eq!(videos[0].pts_us, 0);
        assert!(videos[0].is_keyframe);
        assert_eq!(videos[1].pts_us, 40_000);
        assert!(!videos[1].is_keyframe);
        // Frame 3 jumps over 0-byte drop frame at 80_000 -> 120_000 us!
        assert_eq!(videos[2].pts_us, 120_000);
        assert!(videos[2].is_keyframe);
        assert_eq!(videos[2].data, vec![9, 10, 11, 12]);

        assert_eq!(audios.len(), 2);
        assert_eq!(audios[0].pts_us, 0);
        assert_eq!(audios[1].pts_us, 24_000); // 1152 / 48000 = 24 ms
    });

    // Unsupported AVI FourCC (DIV3) -> UnsupportedVideoCodec
    let mut bad_bih = vec![0u8; 40];
    bad_bih[0..4].copy_from_slice(&40u32.to_le_bytes());
    bad_bih[4..8].copy_from_slice(&320i32.to_le_bytes());
    bad_bih[8..12].copy_from_slice(&240i32.to_le_bytes());
    bad_bih[16..20].copy_from_slice(b"DIV3");
    let mut bad_strh = vec![0u8; 56];
    bad_strh[0..4].copy_from_slice(b"vids");
    bad_strh[4..8].copy_from_slice(b"DIV3");
    let mut bad_strl = b"strl".to_vec();
    bad_strl.extend_from_slice(&riff_chunk(b"strh", &bad_strh));
    bad_strl.extend_from_slice(&riff_chunk(b"strf", &bad_bih));
    let mut bad_hdrl = b"hdrl".to_vec();
    bad_hdrl.extend_from_slice(&riff_chunk(b"avih", &avih));
    bad_hdrl.extend_from_slice(&riff_chunk(b"LIST", &bad_strl));
    let mut bad_avi_body = b"AVI ".to_vec();
    bad_avi_body.extend_from_slice(&riff_chunk(b"LIST", &bad_hdrl));
    bad_avi_body.extend_from_slice(&riff_chunk(b"LIST", &movi1));
    let bad_avi = riff_chunk(b"RIFF", &bad_avi_body);
    with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
        let err = AviDemuxer.open(Box::new(Cursor::new(bad_avi)), ctx);
        assert!(matches!(
            err,
            Err(ToolkitError::UnsupportedVideoCodec {
                format: VideoFormat::Avi,
                ..
            })
        ));
    });
}

#[test]
fn mpegts_188_and_m2ts_192_pts_wraparound_and_resync() {
    let start_pts = (1u64 << 33) - 6_000;
    for m2ts in [false, true] {
        let (ts_bytes, _, _) = build_ts_h264_aac(m2ts, start_pts, 5, Some(1));
        assert_eq!(detect_video_format_from_bytes(&ts_bytes, Some("clip.mp4")), Some(VideoFormat::Ts));

        with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
            let mut stream = TsDemuxer
                .open(Box::new(Cursor::new(ts_bytes)), ctx)
                .expect("open ts");
            let vcfg = stream.info().video_track.as_ref().expect("vcfg");
            assert_eq!(vcfg.codec, VideoCodecId::H264);
            assert_eq!(vcfg.coded_width, 320);
            assert_eq!(vcfg.coded_height, 240);
            let acfg = stream.info().audio_track.as_ref().expect("acfg");
            assert_eq!(acfg.codec, AudioCodecSummary::Aac);
            assert_eq!(acfg.sample_rate_hz, 48_000);
            assert_eq!(acfg.channels, 2);
            assert_eq!(acfg.codec_config.len(), 2);

            let mut v_pts = Vec::new();
            let mut a_count = 0usize;
            while let Some(pkt) = stream.next_packet(ctx).expect("next ts pkt") {
                match pkt.track {
                    TrackKind::Video => {
                        v_pts.push((pkt.pts_us, pkt.is_keyframe));
                    }
                    TrackKind::Audio => {
                        assert!(pkt.data[0] != 0xFF || (pkt.data[1] & 0xF6) != 0xF0, "ADTS header should be stripped");
                        a_count += 1;
                    }
                }
            }
            // Frame 1 was followed by dropout garbage bytes; resync recovers frames 2..4 cleanly.
            assert_eq!(v_pts.len(), 5, "m2ts={m2ts}");
            assert!(v_pts[0].1);
            assert!(!v_pts[1].1);
            assert_eq!(v_pts[0].0, 0);
            assert_eq!(v_pts[1].0, 33_333);
            assert_eq!(v_pts[2].0, 66_666); // exactly across 2^33 wrap!
            assert_eq!(v_pts[3].0, 100_000);
            assert_eq!(v_pts[4].0, 133_333);
            assert!(a_count >= 4, "m2ts={m2ts}");
        });
    }
}

#[test]
fn flv_h264_bframe_signed_cts_aac_enhanced_and_f4v() {
    let flv_bytes = build_flv_h264_aac_with_bframe_cts();
    assert_eq!(detect_video_format_from_bytes(&flv_bytes, Some("fake.avi")), Some(VideoFormat::Flv));

    with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
        let mut stream = FlvDemuxer
            .open(Box::new(Cursor::new(flv_bytes)), ctx)
            .expect("open flv");
        let vcfg = stream.info().video_track.as_ref().expect("vcfg");
        assert_eq!(vcfg.codec, VideoCodecId::H264);
        assert_eq!(vcfg.coded_width, 320);
        assert_eq!(vcfg.coded_height, 240);
        let acfg = stream.info().audio_track.as_ref().expect("acfg");
        assert_eq!(acfg.codec, AudioCodecSummary::Aac);
        assert_eq!(acfg.sample_rate_hz, 48_000, "must ignore dummy FLV 22.05 kHz byte");
        assert_eq!(acfg.channels, 2, "must ignore dummy FLV mono bit");

        let mut videos = Vec::new();
        let mut audios = Vec::new();
        while let Some(pkt) = stream.next_packet(ctx).expect("next flv pkt") {
            match pkt.track {
                TrackKind::Video => videos.push(pkt),
                TrackKind::Audio => audios.push(pkt),
            }
        }
        assert_eq!(videos.len(), 4);
        assert_eq!((videos[0].dts_us, videos[0].pts_us, videos[0].is_keyframe), (0, 40_000, true));
        assert_eq!((videos[1].dts_us, videos[1].pts_us, videos[1].is_keyframe), (33_000, 113_000, false));
        assert_eq!((videos[2].dts_us, videos[2].pts_us, videos[2].is_keyframe), (66_000, 46_000, false));
        assert_eq!((videos[3].dts_us, videos[3].pts_us, videos[3].is_keyframe), (100_000, 100_000, false));
        assert_eq!(audios.len(), 6);
    });

    // Enhanced-RTMP video tags: hvc1 with signed CTS, vp09, av01.
    for (fourcc, expected_codec) in [
        (*b"hvc1", VideoCodecId::Hevc),
        (*b"vp09", VideoCodecId::Vp9),
        (*b"av01", VideoCodecId::Av1),
    ] {
        let mut enh = b"FLV\x01\x01\x00\x00\x00\x09\x00\x00\x00\x00".to_vec();
        // SequenceStart (IsExHeader=1, Keyframe=1, PacketType=0 => 0x90)
        let mut seq = vec![0x90];
        seq.extend_from_slice(&fourcc);
        seq.extend_from_slice(&[0x01, 0x02, 0x03]);
        push_flv_tag(&mut enh, 9, 0, &seq);
        // CodedFrames (IsExHeader=1, Keyframe=1, PacketType=1 => 0x91)
        let mut frame = vec![0x91];
        frame.extend_from_slice(&fourcc);
        if &fourcc == b"hvc1" {
            // Negative signed 24-bit CTS (-10 ms = 0xFFFFF6)
            frame.extend_from_slice(&[0xFF, 0xFF, 0xF6]);
        }
        frame.extend_from_slice(&[0xAA, 0xBB, 0xCC]);
        push_flv_tag(&mut enh, 9, 50, &frame);

        with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
            let mut stream = FlvDemuxer
                .open(Box::new(Cursor::new(enh)), ctx)
                .expect("open enhanced flv");
            let vcfg = stream.info().video_track.as_ref().expect("vcfg");
            assert_eq!(vcfg.codec, expected_codec);
            assert_eq!(vcfg.codec_config, vec![0x01, 0x02, 0x03]);
            let pkt = stream
                .next_packet(ctx)
                .expect("next enh pkt")
                .expect("some enh pkt");
            assert!(pkt.is_keyframe);
            assert_eq!(pkt.data, vec![0xAA, 0xBB, 0xCC]);
            if expected_codec == VideoCodecId::Hevc {
                assert_eq!(pkt.pts_us - pkt.dts_us, -10_000);
            }
        });
    }

    // `.f4v` (ISOBMFF brand `f4v `) delegates transparently through FlvDemuxer.
    let sps = build_h264_sps(20, 15, Some((1, 60)));
    let pps = build_dummy_pps();
    let avcc = AvccConfig::from_sps_pps(&[&sps], &[&pps], 4)
        .expect("avcc")
        .to_bytes()
        .expect("avcc bytes");
    let vcfg = VideoTrackConfig {
        codec: VideoCodecId::H264,
        coded_width: 320,
        coded_height: 240,
        rotation_degrees: 0,
        fps: Some(30.0),
        timescale: 90_000,
        codec_config: avcc,
    };
    let mut f4v_bytes = Vec::new();
    with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
        let mut mux = Mp4Muxer
            .open(&vcfg, None, &mut f4v_bytes, ctx)
            .expect("open mp4 mux");
        mux.write_packet(
            &DemuxedPacket {
                track: TrackKind::Video,
                pts_us: 0,
                dts_us: 0,
                duration_us: Some(33_333),
                is_keyframe: true,
                data: build_avcc_sample(&[&[0x65, 0x88, 0x01]]),
            },
            ctx,
        )
        .expect("write frame");
        mux.finish(ctx).expect("finish mp4");
    });
    // Rewrite major brand `isom` -> `f4v `.
    f4v_bytes[8..12].copy_from_slice(b"f4v ");
    assert_eq!(detect_video_format_from_bytes(&f4v_bytes, Some("old.f4v")), Some(VideoFormat::Flv));

    with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
        let mut stream = FlvDemuxer
            .open(Box::new(Cursor::new(f4v_bytes)), ctx)
            .expect("open f4v via FlvDemuxer");
        assert_eq!(stream.info().format, VideoFormat::Flv);
        let pkt = stream
            .next_packet(ctx)
            .expect("next f4v pkt")
            .expect("some f4v pkt");
        assert!(pkt.is_keyframe);
    });
}

#[test]
fn lossless_remux_ts_and_flv_to_mp4_mkv_mov() {
    let registry = VideoConverterRegistry::with_builtin_engines();
    let audio_reg = AudioConverterRegistry::with_builtin_engines();

    let (ts_188, _, _) = build_ts_h264_aac(false, 90_000, 6, None);
    let (m2ts_192, _, _) = build_ts_h264_aac(true, 90_000, 6, None);
    let flv_bytes = build_flv_h264_aac_with_bframe_cts();

    // TS (188-byte) -> MP4 (fast-start moov before mdat + valid audio decode)
    let mut ts_mp4 = Vec::new();
    with_video_ctx(VideoConversionOptions::default(), |ctx, staging| {
        registry
            .convert(
                VideoFormat::Ts,
                VideoFormat::Mp4,
                Box::new(Cursor::new(ts_188.clone())),
                &mut ts_mp4,
                ctx,
            )
            .expect("ts -> mp4");
        assert_eq!(fs::read_dir(staging.path()).expect("read dir").count(), 0);
    });
    let moov_pos = find_isobmff_box(&ts_mp4, b"moov").expect("moov").0;
    let mdat_pos = find_isobmff_box(&ts_mp4, b"mdat").expect("mdat").0;
    assert!(moov_pos < mdat_pos, "MP4 must be fast-start");
    let mut wav = Vec::new();
    let a_staging = TempJobDir::new("ts-mp4-audio-check").expect("a staging");
    let a_ctx = AudioConversionContext {
        options: &AudioConversionOptions::default(),
        limits: &AudioSafetyLimits::desktop(),
        cancel: &CancellationToken::new(),
        staging_dir: &a_staging,
    };
    audio_reg
        .convert(
            AudioFormat::Mp4,
            AudioFormat::Wav,
            Box::new(Cursor::new(ts_mp4.clone())),
            &mut wav,
            &a_ctx,
        )
        .expect("extract audio from remuxed ts->mp4");
    assert!(rms_energy_of_wav(&wav) > 0.05, "expected non-silent decoded AAC audio");

    // M2TS (192-byte) -> MKV and TS -> MOV
    let mut m2ts_mkv = Vec::new();
    let mut ts_mov = Vec::new();
    with_video_ctx(VideoConversionOptions::default(), |ctx, staging| {
        registry
            .convert(
                VideoFormat::Ts,
                VideoFormat::Mkv,
                Box::new(Cursor::new(m2ts_192)),
                &mut m2ts_mkv,
                ctx,
            )
            .expect("m2ts -> mkv");
        registry
            .convert(
                VideoFormat::Ts,
                VideoFormat::Mov,
                Box::new(Cursor::new(ts_188)),
                &mut ts_mov,
                ctx,
            )
            .expect("ts -> mov");
        assert_eq!(fs::read_dir(staging.path()).expect("read dir").count(), 0);
    });
    assert_eq!(detect_video_format_from_bytes(&m2ts_mkv, None), Some(VideoFormat::Mkv));
    assert!(contains_subslice(&m2ts_mkv, b"V_MPEG4/ISO/AVC"));
    assert!(contains_subslice(&m2ts_mkv, b"A_AAC"));
    assert_eq!(detect_video_format_from_bytes(&ts_mov, None), Some(VideoFormat::Mov));
    with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
        let mut s = MkvDemuxer
            .open(Box::new(Cursor::new(m2ts_mkv)), ctx)
            .expect("demux m2ts->mkv");
        assert_eq!(s.info().video_track.as_ref().unwrap().codec, VideoCodecId::H264);
        assert!(s.next_packet(ctx).expect("pkt").is_some());
        let mut m = MovDemuxer
            .open(Box::new(Cursor::new(ts_mov)), ctx)
            .expect("demux ts->mov");
        assert_eq!(m.info().video_track.as_ref().unwrap().codec, VideoCodecId::H264);
        assert!(m.next_packet(ctx).expect("pkt").is_some());
    });

    // FLV -> MP4 (preserves ctts offsets, strips onMetaData PII, valid audio)
    let mut flv_mp4 = Vec::new();
    with_video_ctx(VideoConversionOptions::default(), |ctx, staging| {
        registry
            .convert(
                VideoFormat::Flv,
                VideoFormat::Mp4,
                Box::new(Cursor::new(flv_bytes.clone())),
                &mut flv_mp4,
                ctx,
            )
            .expect("flv -> mp4");
        assert_eq!(fs::read_dir(staging.path()).expect("read dir").count(), 0);
    });
    assert!(!contains_subslice(&flv_mp4, b"SECRET_AUTHOR_PII"));
    assert!(!contains_subslice(&flv_mp4, b"PRIVATE_ENCODER_TAG"));
    assert!(contains_subslice(&flv_mp4, b"ctts"), "B-frame CTS offsets must produce ctts");
    with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
        let mut s = Mp4Demuxer
            .open(Box::new(Cursor::new(flv_mp4.clone())), ctx)
            .expect("demux flv->mp4");
        let mut v_pkts = Vec::new();
        while let Some(p) = s.next_packet(ctx).expect("pkt") {
            if p.track == TrackKind::Video {
                v_pkts.push(p);
            }
        }
        assert_eq!(v_pkts.len(), 4);
        // Check relative PTS-DTS offsets survived intact (+40, +80, -20, 0 ms)
        assert_eq!(v_pkts[0].pts_us - v_pkts[0].dts_us, 40_000);
        assert_eq!(v_pkts[1].pts_us - v_pkts[1].dts_us, 80_000);
        assert_eq!(v_pkts[2].pts_us - v_pkts[2].dts_us, -20_000);
        assert_eq!(v_pkts[3].pts_us - v_pkts[3].dts_us, 0);
    });
    let mut flv_wav = Vec::new();
    audio_reg
        .convert(
            AudioFormat::Mp4,
            AudioFormat::Wav,
            Box::new(Cursor::new(flv_mp4)),
            &mut flv_wav,
            &a_ctx,
        )
        .expect("extract audio from remuxed flv->mp4");
    assert!(rms_energy_of_wav(&flv_wav) > 0.05);

    // FLV -> MKV, FLV -> MOV, and mute_audio: true
    let mut flv_mkv = Vec::new();
    let mut flv_mov = Vec::new();
    let mut flv_muted = Vec::new();
    let mute_opts = VideoConversionOptions {
        mute_audio: true,
        ..VideoConversionOptions::default()
    };
    with_video_ctx(VideoConversionOptions::default(), |ctx, staging| {
        registry
            .convert(
                VideoFormat::Flv,
                VideoFormat::Mkv,
                Box::new(Cursor::new(flv_bytes.clone())),
                &mut flv_mkv,
                ctx,
            )
            .expect("flv -> mkv");
        registry
            .convert(
                VideoFormat::Flv,
                VideoFormat::Mov,
                Box::new(Cursor::new(flv_bytes.clone())),
                &mut flv_mov,
                ctx,
            )
            .expect("flv -> mov");
        assert_eq!(fs::read_dir(staging.path()).expect("read dir").count(), 0);
    });
    with_video_ctx(mute_opts, |ctx, staging| {
        registry
            .convert(
                VideoFormat::Flv,
                VideoFormat::Mp4,
                Box::new(Cursor::new(flv_bytes.clone())),
                &mut flv_muted,
                ctx,
            )
            .expect("flv -> mp4 muted");
        assert_eq!(fs::read_dir(staging.path()).expect("read dir").count(), 0);
    });
    assert_eq!(detect_video_format_from_bytes(&flv_mkv, None), Some(VideoFormat::Mkv));
    assert_eq!(detect_video_format_from_bytes(&flv_mov, None), Some(VideoFormat::Mov));
    with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
        let s = Mp4Demuxer
            .open(Box::new(Cursor::new(flv_muted)), ctx)
            .expect("demux muted");
        assert!(s.info().audio_track.is_none());
    });

    // Mid-stream cancellation leaves zero staging files.
    let staging = TempJobDir::new("video-legacy-cancel").expect("cancel staging");
    let cancel = CancellationToken::new();
    let opts = VideoConversionOptions::default();
    let limits = VideoSafetyLimits::desktop();
    let ctx = VideoConversionContext {
        options: &opts,
        limits: &limits,
        cancel: &cancel,
        staging_dir: &staging,
    };
    let cancel_err = registry.convert_with_progress(
        VideoFormat::Flv,
        VideoFormat::Mp4,
        Box::new(Cursor::new(flv_bytes)),
        &mut Vec::new(),
        &ctx,
        |pct, _| {
            if pct >= 15 {
                cancel.cancel();
            }
        },
    );
    assert!(matches!(cancel_err, Err(ToolkitError::Canceled)));
    assert_eq!(fs::read_dir(staging.path()).expect("read dir").count(), 0);
}

#[test]
fn unsupported_legacy_codecs_and_malformed_inputs() {
    // TS with MPEG-2 (stream_type 0x02) -> UnsupportedVideoCodec
    let mut mpeg2_ts = Vec::new();
    let mut cc0 = 0u8;
    let mut cc1 = 0u8;
    let mut cc2 = 0u8;
    let pat = build_pat_section(0x1000);
    let pmt = build_pmt_section(0x0100, 0x02, None);
    packetize_ts(0x0000, &mut cc0, &pat, true, false, &mut mpeg2_ts);
    packetize_ts(0x1000, &mut cc1, &pmt, true, false, &mut mpeg2_ts);
    packetize_ts(0x0100, &mut cc2, &[0x00; 100], true, false, &mut mpeg2_ts);
    packetize_ts(0x0100, &mut cc2, &[0x00; 100], false, false, &mut mpeg2_ts);
    packetize_ts(0x0100, &mut cc2, &[0x00; 100], false, false, &mut mpeg2_ts);

    with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
        let err = TsDemuxer.open(Box::new(Cursor::new(mpeg2_ts)), ctx);
        assert!(matches!(
            err,
            Err(ToolkitError::UnsupportedVideoCodec {
                format: VideoFormat::Ts,
                ..
            })
        ));
    });

    // FLV with Sorenson Spark (CodecID 2) and On2 VP6 (CodecID 4) -> UnsupportedVideoCodec
    for codec_byte in [0x12u8, 0x14u8] {
        let mut flv = b"FLV\x01\x01\x00\x00\x00\x09\x00\x00\x00\x00".to_vec();
        push_flv_tag(&mut flv, 9, 0, &[codec_byte, 0x01, 0x02, 0x03]);
        with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
            let err = FlvDemuxer.open(Box::new(Cursor::new(flv)), ctx);
            assert!(matches!(
                err,
                Err(ToolkitError::UnsupportedVideoCodec {
                    format: VideoFormat::Flv,
                    ..
                })
            ));
        });
    }

    // Truncated / garbage inputs return clean errors without panicking.
    with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
        for bad in [
            Vec::new(),
            b"RIFF\x04\x00\x00\x00AVI ".to_vec(),
            b"not-a-video-at-all".to_vec(),
            b"FLV\x01\xFF\x00\x00\x00\x09\x00\x00\x00\x00".to_vec(),
            vec![0x47u8; 188],
        ] {
            assert!(AviDemuxer.open(Box::new(Cursor::new(bad.clone())), ctx).is_err());
            assert!(TsDemuxer.open(Box::new(Cursor::new(bad.clone())), ctx).is_err());
            assert!(FlvDemuxer.open(Box::new(Cursor::new(bad)), ctx).is_err());
        }
    });
}
