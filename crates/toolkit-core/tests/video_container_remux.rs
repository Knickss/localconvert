use std::f32::consts::TAU;
use std::fs;
use std::io::Cursor;

use rusty_aac::{audio_specific_config_bytes, AacEncoder, AacEncoderConfig, Error as AacError};
use rusty_opus::{Application, OpusEncoder};

use toolkit_core::engines::audio::{
    AudioConversionContext, AudioConversionOptions, AudioConverterRegistry, AudioSafetyLimits,
};
use toolkit_core::engines::video::containers::ebml::{MkvDemuxer, MkvMuxer, WebmDemuxer, WebmMuxer};
use toolkit_core::engines::video::containers::isobmff::{MovMuxer, Mp4Demuxer, Mp4Muxer};
use toolkit_core::engines::video::nal_bitstream::{
    annexb_hevc_to_hvcc_sample, annexb_sample_to_avcc, avcc_sample_to_annexb,
    hvcc_sample_to_annexb, parse_h264_sps, reframe_avcc_length_size, split_annexb_nalus,
    AvccConfig, HvccConfig,
};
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
// Bitstream & Container Fixture Builders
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

fn build_h264_sps(
    profile_idc: u8,
    width_mbs: u32,
    height_mbs: u32,
    crop_right_px: u32,
    crop_bottom_px: u32,
    vui_fps: Option<(u32, u32)>,
) -> Vec<u8> {
    let mut bw = BitWriter::new();
    bw.bits(profile_idc as u32, 8);
    bw.bits(if profile_idc == 66 { 0xC0 } else { 0x00 }, 8);
    bw.bits(31, 8); // Level 3.1
    bw.ue(0); // sps_id
    if matches!(profile_idc, 100 | 110 | 122 | 244) {
        bw.ue(1); // chroma_format_idc = 4:2:0
        bw.ue(0); // bit_depth_luma_minus8
        bw.ue(0); // bit_depth_chroma_minus8
        bw.bit(0); // qpprime_y_zero_transform_bypass_flag
        bw.bit(0); // seq_scaling_matrix_present_flag
    }
    bw.ue(0); // log2_max_frame_num_minus4
    bw.ue(0); // pic_order_cnt_type
    bw.ue(0); // log2_max_poc_lsb_minus4
    bw.ue(2); // max_num_ref_frames
    bw.bit(0); // gaps_in_frame_num_allowed
    bw.ue(width_mbs - 1);
    bw.ue(height_mbs - 1);
    bw.bit(1); // frame_mbs_only_flag
    bw.bit(1); // direct_8x8_inference_flag
    if crop_right_px > 0 || crop_bottom_px > 0 {
        bw.bit(1);
        bw.ue(0);
        bw.ue(crop_right_px / 2);
        bw.ue(0);
        bw.ue(crop_bottom_px / 2);
    } else {
        bw.bit(0);
    }
    if let Some((num_units, time_scale)) = vui_fps {
        bw.bit(1);
        bw.bit(0); // aspect_ratio
        bw.bit(0); // overscan
        bw.bit(0); // video_signal
        bw.bit(0); // chroma_loc
        bw.bit(1); // timing_info_present_flag
        bw.bits(num_units, 32);
        bw.bits(time_scale, 32);
        bw.bit(1); // fixed_frame_rate_flag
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

fn build_avcc_sample(nalus: &[&[u8]], nal_len_size: u8) -> Vec<u8> {
    let mut out = Vec::new();
    for nalu in nalus {
        match nal_len_size {
            1 => out.push(nalu.len() as u8),
            2 => out.extend_from_slice(&(nalu.len() as u16).to_be_bytes()),
            4 => out.extend_from_slice(&(nalu.len() as u32).to_be_bytes()),
            _ => panic!("invalid len size"),
        }
        out.extend_from_slice(nalu);
    }
    out
}

fn box_wrap(box_type: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
    out.extend_from_slice(box_type);
    out.extend_from_slice(payload);
    out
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
    let staging = TempJobDir::new("video-remux-test").expect("staging dir");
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

fn find_box_offset(bytes: &[u8], target: &[u8; 4]) -> Option<(usize, usize)> {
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

fn patch_mp4_with_metadata_and_brand(
    mp4_bytes: &[u8],
    new_major_brand: Option<&[u8; 4]>,
    creation_time: u32,
    udta_pii: Option<&[u8]>,
) -> Vec<u8> {
    let mut ftyp_end = 0usize;
    let mut ftyp_bytes = Vec::new();
    let mut moov_bytes = Vec::new();
    let mut mdat_bytes = Vec::new();
    let mut pos = 0usize;
    while pos + 8 <= mp4_bytes.len() {
        let sz = u32::from_be_bytes([
            mp4_bytes[pos],
            mp4_bytes[pos + 1],
            mp4_bytes[pos + 2],
            mp4_bytes[pos + 3],
        ]) as usize;
        let btype = &mp4_bytes[pos + 4..pos + 8];
        match btype {
            b"ftyp" => {
                ftyp_bytes = mp4_bytes[pos..pos + sz].to_vec();
                ftyp_end = pos + sz;
                if let Some(brand) = new_major_brand {
                    ftyp_bytes[8..12].copy_from_slice(brand);
                }
            }
            b"moov" => {
                moov_bytes = mp4_bytes[pos..pos + sz].to_vec();
            }
            b"mdat" => {
                mdat_bytes = mp4_bytes[pos..pos + sz].to_vec();
            }
            _ => {}
        }
        pos += sz;
    }
    let _ = ftyp_end;
    let old_moov_len = moov_bytes.len();
    // Patch mvhd creation_time / modification_time (version 0 inside moov).
    if moov_bytes.len() > 28 && &moov_bytes[12..16] == b"mvhd" && moov_bytes[16] == 0 {
        moov_bytes[20..24].copy_from_slice(&creation_time.to_be_bytes());
        moov_bytes[24..28].copy_from_slice(&creation_time.to_be_bytes());
    }
    let mut extra_moov = 0usize;
    if let Some(pii) = udta_pii {
        let udta = box_wrap(b"udta", &box_wrap(b"\xA9xyz", pii));
        extra_moov = udta.len();
        moov_bytes.extend_from_slice(&udta);
        let new_len = moov_bytes.len() as u32;
        moov_bytes[0..4].copy_from_slice(&new_len.to_be_bytes());
    }
    // Shift stco chunk offsets if moov grew.
    if extra_moov > 0 {
        let shift = (moov_bytes.len() - old_moov_len) as u32;
        let mut i = 8usize;
        while i + 8 <= moov_bytes.len() {
            if &moov_bytes[i + 4..i + 8] == b"stco" {
                let count = u32::from_be_bytes([
                    moov_bytes[i + 12],
                    moov_bytes[i + 13],
                    moov_bytes[i + 14],
                    moov_bytes[i + 15],
                ]) as usize;
                for c in 0..count {
                    let off = i + 16 + c * 4;
                    if off + 4 <= moov_bytes.len() {
                        let val = u32::from_be_bytes([
                            moov_bytes[off],
                            moov_bytes[off + 1],
                            moov_bytes[off + 2],
                            moov_bytes[off + 3],
                        ]);
                        moov_bytes[off..off + 4].copy_from_slice(&(val + shift).to_be_bytes());
                    }
                }
            }
            i += 1;
        }
    }

    let mut out = Vec::with_capacity(ftyp_bytes.len() + moov_bytes.len() + mdat_bytes.len());
    out.extend_from_slice(&ftyp_bytes);
    out.extend_from_slice(&moov_bytes);
    out.extend_from_slice(&mdat_bytes);
    out
}

fn ebml_vint_id(id: u64) -> Vec<u8> {
    if id <= 0xFF {
        vec![id as u8]
    } else if id <= 0xFFFF {
        (id as u16).to_be_bytes().to_vec()
    } else if id <= 0xFF_FFFF {
        let b = (id as u32).to_be_bytes();
        vec![b[1], b[2], b[3]]
    } else {
        (id as u32).to_be_bytes().to_vec()
    }
}

fn ebml_vint_size(size: u64) -> Vec<u8> {
    if size < 0x7F {
        vec![0x80 | (size as u8)]
    } else if size < 0x3FFF {
        vec![0x40 | ((size >> 8) as u8), (size & 0xFF) as u8]
    } else {
        vec![
            0x20 | ((size >> 16) as u8),
            ((size >> 8) & 0xFF) as u8,
            (size & 0xFF) as u8,
        ]
    }
}

fn ebml_wrap(id: u64, payload: &[u8]) -> Vec<u8> {
    let mut out = ebml_vint_id(id);
    out.extend_from_slice(&ebml_vint_size(payload.len() as u64));
    out.extend_from_slice(payload);
    out
}

fn ebml_u(id: u64, val: u64) -> Vec<u8> {
    if val == 0 {
        return ebml_wrap(id, &[0]);
    }
    let bytes = val.to_be_bytes();
    let start = bytes.iter().position(|&b| b != 0).unwrap_or(7);
    ebml_wrap(id, &bytes[start..])
}

fn build_synthetic_vp9_mp4(width: u16, height: u16, aac_asc: &[u8], aac_packets: &[Vec<u8>]) -> Vec<u8> {
    let vp9_frames: Vec<Vec<u8>> = (0..4)
        .map(|i| vec![0x82 + i, 0x49, 0x83, 0x42, 0x00, 0x10 + i, 0x20 + i, 0x30 + i])
        .collect();
    let mut mdat_payload = Vec::new();
    let mut v_offsets = Vec::new();
    let mut v_sizes = Vec::new();
    for f in &vp9_frames {
        v_offsets.push(mdat_payload.len() as u32);
        v_sizes.push(f.len() as u32);
        mdat_payload.extend_from_slice(f);
    }
    let mut a_offsets = Vec::new();
    let mut a_sizes = Vec::new();
    for p in aac_packets {
        a_offsets.push(mdat_payload.len() as u32);
        a_sizes.push(p.len() as u32);
        mdat_payload.extend_from_slice(p);
    }

    let build_moov = |mdat_data_off: u32| -> Vec<u8> {
        let mut mvhd = vec![0u8; 100];
        mvhd[12..16].copy_from_slice(&1_000u32.to_be_bytes());
        mvhd[16..20].copy_from_slice(&1_000u32.to_be_bytes());
        mvhd[20..24].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        mvhd[24..26].copy_from_slice(&0x0100u16.to_be_bytes());
        mvhd[36..40].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        mvhd[52..56].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        mvhd[68..72].copy_from_slice(&0x4000_0000u32.to_be_bytes());
        mvhd[96..100].copy_from_slice(&3u32.to_be_bytes());
        let mvhd_b = box_wrap(b"mvhd", &mvhd);

        // Video trak (vp09)
        let mut v_tkhd = vec![0u8; 84];
        v_tkhd[3] = 3;
        v_tkhd[12..16].copy_from_slice(&1u32.to_be_bytes());
        v_tkhd[20..24].copy_from_slice(&1_000u32.to_be_bytes());
        v_tkhd[40..44].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        v_tkhd[56..60].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        v_tkhd[72..76].copy_from_slice(&0x4000_0000u32.to_be_bytes());
        v_tkhd[76..80].copy_from_slice(&((width as u32) << 16).to_be_bytes());
        v_tkhd[80..84].copy_from_slice(&((height as u32) << 16).to_be_bytes());

        let mut v_mdhd = vec![0u8; 24];
        v_mdhd[12..16].copy_from_slice(&90_000u32.to_be_bytes());
        v_mdhd[16..20].copy_from_slice(&12_000u32.to_be_bytes());
        let mut v_hdlr = vec![0u8; 25];
        v_hdlr[8..12].copy_from_slice(b"vide");
        let vpcc = box_wrap(
            b"vpcC",
            &[1, 0, 0, 0, 0, 10, 0x82, 1, 1, 1, 0, 0], // profile 0, level 10, 8-bit 4:2:0
        );
        let mut vp09_p = vec![0u8; 78];
        vp09_p[6..8].copy_from_slice(&1u16.to_be_bytes());
        vp09_p[24..26].copy_from_slice(&width.to_be_bytes());
        vp09_p[26..28].copy_from_slice(&height.to_be_bytes());
        vp09_p[74..76].copy_from_slice(&24u16.to_be_bytes());
        vp09_p.extend_from_slice(&vpcc);
        let mut v_stsd_p = vec![0u8; 8];
        v_stsd_p[4..8].copy_from_slice(&1u32.to_be_bytes());
        v_stsd_p.extend_from_slice(&box_wrap(b"vp09", &vp09_p));

        let mut v_stts = vec![0u8; 16];
        v_stts[4..8].copy_from_slice(&1u32.to_be_bytes());
        v_stts[8..12].copy_from_slice(&(v_sizes.len() as u32).to_be_bytes());
        v_stts[12..16].copy_from_slice(&3_000u32.to_be_bytes());
        let mut v_stss = vec![0u8; 12];
        v_stss[4..8].copy_from_slice(&1u32.to_be_bytes());
        v_stss[8..12].copy_from_slice(&1u32.to_be_bytes());
        let mut v_stsc = vec![0u8; 20];
        v_stsc[4..8].copy_from_slice(&1u32.to_be_bytes());
        v_stsc[8..12].copy_from_slice(&1u32.to_be_bytes());
        v_stsc[12..16].copy_from_slice(&1u32.to_be_bytes());
        v_stsc[16..20].copy_from_slice(&1u32.to_be_bytes());
        let mut v_stsz = vec![0u8; 12];
        v_stsz[8..12].copy_from_slice(&(v_sizes.len() as u32).to_be_bytes());
        for sz in &v_sizes {
            v_stsz.extend_from_slice(&sz.to_be_bytes());
        }
        let mut v_stco = vec![0u8; 8];
        v_stco[4..8].copy_from_slice(&(v_offsets.len() as u32).to_be_bytes());
        for off in &v_offsets {
            v_stco.extend_from_slice(&(mdat_data_off + off).to_be_bytes());
        }
        let v_stbl = box_wrap(
            b"stbl",
            &[
                box_wrap(b"stsd", &v_stsd_p),
                box_wrap(b"stts", &v_stts),
                box_wrap(b"stss", &v_stss),
                box_wrap(b"stsc", &v_stsc),
                box_wrap(b"stsz", &v_stsz),
                box_wrap(b"stco", &v_stco),
            ]
            .concat(),
        );
        let v_minf = box_wrap(b"minf", &[box_wrap(b"vmhd", &[0; 12]), v_stbl].concat());
        let v_mdia = box_wrap(
            b"mdia",
            &[box_wrap(b"mdhd", &v_mdhd), box_wrap(b"hdlr", &v_hdlr), v_minf].concat(),
        );
        let v_trak = box_wrap(b"trak", &[box_wrap(b"tkhd", &v_tkhd), v_mdia].concat());

        // Audio trak (mp4a AAC)
        let mut a_tkhd = vec![0u8; 84];
        a_tkhd[3] = 3;
        a_tkhd[12..16].copy_from_slice(&2u32.to_be_bytes());
        a_tkhd[20..24].copy_from_slice(&1_000u32.to_be_bytes());
        a_tkhd[40..44].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        let mut a_mdhd = vec![0u8; 24];
        a_mdhd[12..16].copy_from_slice(&48_000u32.to_be_bytes());
        a_mdhd[16..20].copy_from_slice(&((a_sizes.len() as u32) * 1_024).to_be_bytes());
        let mut a_hdlr = vec![0u8; 25];
        a_hdlr[8..12].copy_from_slice(b"soun");
        let dcd_len = 15 + aac_asc.len();
        let esd_len = 3 + 2 + dcd_len + 3;
        let mut esds = vec![0, 0, 0, 0, 0x03, esd_len as u8, 0, 2, 0, 0x04, dcd_len as u8, 0x40, 0x15, 0, 0x18, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x05, aac_asc.len() as u8];
        esds.extend_from_slice(aac_asc);
        esds.extend_from_slice(&[0x06, 0x01, 0x02]);
        let mut mp4a = vec![0u8; 28];
        mp4a[6..8].copy_from_slice(&1u16.to_be_bytes());
        mp4a[16..18].copy_from_slice(&2u16.to_be_bytes());
        mp4a[18..20].copy_from_slice(&16u16.to_be_bytes());
        mp4a[24..28].copy_from_slice(&(48_000u32 << 16).to_be_bytes());
        mp4a.extend_from_slice(&box_wrap(b"esds", &esds));
        let mut a_stsd_p = vec![0u8; 8];
        a_stsd_p[4..8].copy_from_slice(&1u32.to_be_bytes());
        a_stsd_p.extend_from_slice(&box_wrap(b"mp4a", &mp4a));

        let mut a_stts = vec![0u8; 16];
        a_stts[4..8].copy_from_slice(&1u32.to_be_bytes());
        a_stts[8..12].copy_from_slice(&(a_sizes.len() as u32).to_be_bytes());
        a_stts[12..16].copy_from_slice(&1_024u32.to_be_bytes());
        let mut a_stsc = vec![0u8; 20];
        a_stsc[4..8].copy_from_slice(&1u32.to_be_bytes());
        a_stsc[8..12].copy_from_slice(&1u32.to_be_bytes());
        a_stsc[12..16].copy_from_slice(&1u32.to_be_bytes());
        a_stsc[16..20].copy_from_slice(&1u32.to_be_bytes());
        let mut a_stsz = vec![0u8; 12];
        a_stsz[8..12].copy_from_slice(&(a_sizes.len() as u32).to_be_bytes());
        for sz in &a_sizes {
            a_stsz.extend_from_slice(&sz.to_be_bytes());
        }
        let mut a_stco = vec![0u8; 8];
        a_stco[4..8].copy_from_slice(&(a_offsets.len() as u32).to_be_bytes());
        for off in &a_offsets {
            a_stco.extend_from_slice(&(mdat_data_off + off).to_be_bytes());
        }
        let a_stbl = box_wrap(
            b"stbl",
            &[
                box_wrap(b"stsd", &a_stsd_p),
                box_wrap(b"stts", &a_stts),
                box_wrap(b"stsc", &a_stsc),
                box_wrap(b"stsz", &a_stsz),
                box_wrap(b"stco", &a_stco),
            ]
            .concat(),
        );
        let a_minf = box_wrap(b"minf", &[box_wrap(b"smhd", &[0; 8]), a_stbl].concat());
        let a_mdia = box_wrap(
            b"mdia",
            &[box_wrap(b"mdhd", &a_mdhd), box_wrap(b"hdlr", &a_hdlr), a_minf].concat(),
        );
        let a_trak = box_wrap(b"trak", &[box_wrap(b"tkhd", &a_tkhd), a_mdia].concat());

        box_wrap(b"moov", &[mvhd_b, v_trak, a_trak].concat())
    };

    let ftyp = box_wrap(b"ftyp", b"isom\0\0\x02\0isomvp09mp41");
    let moov_len = build_moov(0).len() as u32;
    let mdat_data_off = ftyp.len() as u32 + moov_len + 8;
    let moov = build_moov(mdat_data_off);
    let mdat = box_wrap(b"mdat", &mdat_payload);
    [ftyp, moov, mdat].concat()
}

fn mux_h264_mp4(
    format: VideoFormat,
    rotation_degrees: u16,
    video_packets: &[DemuxedPacket],
    audio_cfg: Option<&AudioTrackConfig>,
    audio_packets: &[DemuxedPacket],
) -> (Vec<u8>, Vec<u8>) {
    let sps = build_h264_sps(100, 40, 23, 0, 8, Some((1, 60))); // 640x360 @ 30fps High
    let pps = build_dummy_pps();
    let avcc = AvccConfig::from_sps_pps(&[&sps], &[&pps], 4)
        .expect("build avcC")
        .to_bytes()
        .expect("serialize avcC");
    let vcfg = VideoTrackConfig {
        codec: VideoCodecId::H264,
        coded_width: 640,
        coded_height: 360,
        rotation_degrees,
        fps: Some(30.0),
        timescale: 90_000,
        codec_config: avcc.clone(),
    };
    let mut out = Vec::new();
    with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
        let muxer: Box<dyn VideoMuxer> = if format == VideoFormat::Mov {
            Box::new(MovMuxer)
        } else {
            Box::new(Mp4Muxer)
        };
        let mut stream = muxer
            .open(&vcfg, audio_cfg, &mut out, ctx)
            .expect("open muxer");
        for p in video_packets {
            stream.write_packet(p, ctx).expect("write video");
        }
        for p in audio_packets {
            stream.write_packet(p, ctx).expect("write audio");
        }
        stream.finish(ctx).expect("finish mux");
    });
    (out, avcc)
}

fn read_all_packets(demuxer: &dyn VideoDemuxer, bytes: &[u8]) -> (VideoTrackConfig, Option<AudioTrackConfig>, Vec<DemuxedPacket>, Vec<DemuxedPacket>) {
    let mut v_pkts = Vec::new();
    let mut a_pkts = Vec::new();
    let mut v_cfg = None;
    let mut a_cfg = None;
    with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
        let mut stream = demuxer
            .open(Box::new(Cursor::new(bytes.to_vec())), ctx)
            .expect("open demuxer");
        v_cfg = stream.info().video_track.clone();
        a_cfg = stream.info().audio_track.clone();
        while let Some(pkt) = stream.next_packet(ctx).expect("next packet") {
            match pkt.track {
                TrackKind::Video => v_pkts.push(pkt),
                TrackKind::Audio => a_pkts.push(pkt),
            }
        }
    });
    (v_cfg.expect("video track"), a_cfg, v_pkts, a_pkts)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn nal_bitstream_avcc_sps_and_hvcc_round_trips() {
    // Baseline cropped 640x360 @ 30fps
    let sps_base = build_h264_sps(66, 40, 23, 0, 8, Some((1, 60)));
    let info_base = parse_h264_sps(&sps_base).expect("parse baseline sps");
    assert_eq!(info_base.profile_idc, 66);
    assert_eq!((info_base.coded_width, info_base.coded_height), (640, 368));
    assert_eq!((info_base.width, info_base.height), (640, 360));
    assert!((info_base.fps.expect("fps") - 30.0).abs() < 0.01);

    // High-profile cropped 1280x720 @ 24fps
    let sps_high = build_h264_sps(100, 80, 45, 0, 0, Some((1, 48)));
    let info_high = parse_h264_sps(&sps_high).expect("parse high sps");
    assert_eq!(info_high.profile_idc, 100);
    assert_eq!((info_high.width, info_high.height), (1280, 720));
    assert_eq!(info_high.chroma_format_idc, 1);
    assert!((info_high.fps.expect("fps") - 24.0).abs() < 0.01);

    let pps = build_dummy_pps();
    let idr = vec![0x65, 0x88, 0x84, 0x00, 0x00, 0xAA]; // IDR containing legitimate 0x00 bytes

    // Reject illegal nal_length_size == 3
    let bad_avcc = [1u8, 66, 0xC0, 31, 0xFE, 0xE0, 0];
    assert!(AvccConfig::parse(&bad_avcc).is_none());

    // Round-trip 1-byte, 2-byte, and 4-byte avcC <-> Annex-B
    for len_sz in [1u8, 2u8, 4u8] {
        let avcc = AvccConfig::from_sps_pps(&[&sps_base], &[&pps], len_sz).expect("avcc");
        let serialized = avcc.to_bytes().expect("serialize");
        let parsed = AvccConfig::parse(&serialized).expect("parse back");
        assert_eq!(parsed.nal_length_size, len_sz);

        let avcc_sample = build_avcc_sample(&[&idr], len_sz);
        let annexb = avcc_sample_to_annexb(&avcc_sample, &parsed, true).expect("to annexb");
        let split = split_annexb_nalus(&annexb);
        assert_eq!(split.len(), 3); // injected SPS, PPS, then IDR
        assert_eq!(split[0], sps_base.as_slice());
        assert_eq!(split[1], pps.as_slice());
        assert_eq!(split[2], idr.as_slice());

        let back = annexb_sample_to_avcc(&annexb, len_sz, true).expect("back to avcc");
        assert!(back.is_keyframe);
        assert_eq!(back.sps_list, vec![sps_base.clone()]);
        assert_eq!(back.pps_list, vec![pps.clone()]);
        assert_eq!(back.data, avcc_sample);

        let reframed = reframe_avcc_length_size(&avcc_sample, len_sz, 4).expect("reframe");
        assert_eq!(reframed, build_avcc_sample(&[&idr], 4));
    }

    // HEVC hvcC <-> Annex-B round-trip with IRAP param-set injection
    let vps = vec![0x40, 0x01, 0x0C, 0x01];
    let hsps = vec![0x42, 0x01, 0x01, 0x01];
    let hpps = vec![0x44, 0x01, 0xC0, 0xF3];
    let hirap = vec![0x26, 0x01, 0xAF, 0x00, 0x99]; // NAL type 19 (IDR_W_RADL)
    let mut hvcc_bytes = vec![1u8; 21];
    hvcc_bytes.push(0xFF); // nal_length_size = 4
    hvcc_bytes.push(3); // 3 arrays
    for (nt, nal) in [(32u8, &vps), (33u8, &hsps), (34u8, &hpps)] {
        hvcc_bytes.push(nt);
        hvcc_bytes.extend_from_slice(&1u16.to_be_bytes());
        hvcc_bytes.extend_from_slice(&(nal.len() as u16).to_be_bytes());
        hvcc_bytes.extend_from_slice(nal);
    }
    let hvcc = HvccConfig::parse(&hvcc_bytes).expect("parse hvcc");
    assert_eq!(hvcc.nal_length_size, 4);
    let sample = build_avcc_sample(&[&hirap], 4);
    let annexb = hvcc_sample_to_annexb(&sample, &hvcc, true).expect("hevc annexb");
    let back = annexb_hevc_to_hvcc_sample(&annexb, 4, true).expect("hevc hvcc back");
    assert!(back.is_keyframe);
    assert_eq!(back.vps_list, vec![vps]);
    assert_eq!(back.sps_list, vec![hsps]);
    assert_eq!(back.pps_list, vec![hpps]);
    assert_eq!(back.data, sample);
}

#[test]
fn mp4_mkv_mp4_bframe_lossless_round_trip_and_indices() {
    let idr = build_avcc_sample(&[&[0x65, 0x11, 0x22, 0x33]], 4);
    let p_frame = build_avcc_sample(&[&[0x41, 0x44, 0x55]], 4);
    let b_frame = build_avcc_sample(&[&[0x01, 0x66, 0x77]], 4);
    let v_pkts = vec![
        DemuxedPacket {
            track: TrackKind::Video,
            pts_us: 0,
            dts_us: 0,
            duration_us: Some(33_333),
            is_keyframe: true,
            data: idr.clone(),
        },
        DemuxedPacket {
            track: TrackKind::Video,
            pts_us: 100_000,
            dts_us: 33_333,
            duration_us: Some(33_333),
            is_keyframe: false,
            data: p_frame.clone(),
        },
        DemuxedPacket {
            track: TrackKind::Video,
            pts_us: 66_666,
            dts_us: 66_666,
            duration_us: Some(33_333),
            is_keyframe: false,
            data: b_frame.clone(),
        },
    ];
    let (asc, aac_raw) = encode_aac_packets(48_000, 2, 4_096);
    let a_cfg = AudioTrackConfig {
        codec: AudioCodecSummary::Aac,
        sample_rate_hz: 48_000,
        channels: 2,
        bits_per_sample: None,
        codec_config: asc,
    };
    let a_pkts: Vec<DemuxedPacket> = aac_raw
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

    let (mp4_in, _) = mux_h264_mp4(VideoFormat::Mp4, 0, &v_pkts, Some(&a_cfg), &a_pkts);
    assert_eq!(detect_video_format_from_bytes(&mp4_in, None), Some(VideoFormat::Mp4));

    // Verify fast-start: moov appears before mdat.
    let (moov_pos, _) = find_box_offset(&mp4_in, b"moov").expect("moov");
    let (mdat_pos, _) = find_box_offset(&mp4_in, b"mdat").expect("mdat");
    assert!(moov_pos < mdat_pos);

    let registry = VideoConverterRegistry::with_builtin_engines();
    let mut mkv_out = Vec::new();
    let mut mp4_out = Vec::new();
    with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
        registry
            .convert(
                VideoFormat::Mp4,
                VideoFormat::Mkv,
                Box::new(Cursor::new(mp4_in.clone())),
                &mut mkv_out,
                ctx,
            )
            .expect("mp4 -> mkv");
        assert_eq!(detect_video_format_from_bytes(&mkv_out, None), Some(VideoFormat::Mkv));
        // Verify SeekHead (0x114D9B74) and Cues (0x1C53BB6B) exist.
        assert!(mkv_out.windows(4).any(|w| w == [0x11, 0x4D, 0x9B, 0x74]));
        assert!(mkv_out.windows(4).any(|w| w == [0x1C, 0x53, 0xBB, 0x6B]));

        registry
            .convert(
                VideoFormat::Mkv,
                VideoFormat::Mp4,
                Box::new(Cursor::new(mkv_out.clone())),
                &mut mp4_out,
                ctx,
            )
            .expect("mkv -> mp4");
    });

    let (moov2, _) = find_box_offset(&mp4_out, b"moov").expect("moov2");
    let (mdat2, _) = find_box_offset(&mp4_out, b"mdat").expect("mdat2");
    assert!(moov2 < mdat2);

    let probed = probe_video_header_from_bytes(&mp4_out, None).expect("probe mp4");
    assert_eq!(probed.video_codec, Some(VideoCodecId::H264));
    assert_eq!(probed.audio_codec, Some(AudioCodecSummary::Aac));
    assert_eq!((probed.width, probed.height), (Some(640), Some(360)));

    let (_, _, round_v, round_a) = read_all_packets(&Mp4Demuxer, &mp4_out);
    assert_eq!(round_v.len(), 3);
    assert_eq!(round_v[0].data, idr);
    assert!(round_v[0].is_keyframe);
    assert_eq!(round_v[1].data, p_frame);
    assert!(!round_v[1].is_keyframe);
    assert_eq!(round_v[2].data, b_frame);
    assert_eq!(round_a.len(), a_pkts.len());
}

#[test]
fn mp4_mov_rotation_pcm_and_3gp_rescue_remux() {
    let idr = build_avcc_sample(&[&[0x65, 0xAA, 0xBB]], 4);
    let v_pkts = vec![DemuxedPacket {
        track: TrackKind::Video,
        pts_us: 0,
        dts_us: 0,
        duration_us: Some(33_333),
        is_keyframe: true,
        data: idr.clone(),
    }];
    let pcm_samples: Vec<u8> = generate_sine_pcm(48_000, 2, 1_024, 440.0)
        .into_iter()
        .flat_map(|s| ((s * 32_767.0) as i16).to_le_bytes())
        .collect();
    let pcm_cfg = AudioTrackConfig {
        codec: AudioCodecSummary::Pcm,
        sample_rate_hz: 48_000,
        channels: 2,
        bits_per_sample: Some(16),
        codec_config: b"sowt".to_vec(),
    };
    let pcm_pkts = vec![DemuxedPacket {
        track: TrackKind::Audio,
        pts_us: 0,
        dts_us: 0,
        duration_us: Some(21_333),
        is_keyframe: true,
        data: pcm_samples,
    }];

    // MOV with 90° rotation + sowt 16-bit PCM
    let (mov_in, _) = mux_h264_mp4(VideoFormat::Mov, 90, &v_pkts, Some(&pcm_cfg), &pcm_pkts);
    assert_eq!(detect_video_format_from_bytes(&mov_in, None), Some(VideoFormat::Mov));
    let probed_mov = probe_video_header_from_bytes(&mov_in, None).expect("probe mov");
    assert_eq!(probed_mov.rotation_degrees, 90);
    assert_eq!((probed_mov.width, probed_mov.height), (Some(360), Some(640)));

    let registry = VideoConverterRegistry::with_builtin_engines();
    let mut mp4_from_mov = Vec::new();
    let mut mov_back = Vec::new();
    let mut mp4_from_3gp = Vec::new();
    let mut mkv_from_3gp = Vec::new();
    with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
        // MOV (H.264 + sowt, 90°) -> MP4 (H.264 copied, 90° preserved, PCM -> AAC)
        registry
            .convert(
                VideoFormat::Mov,
                VideoFormat::Mp4,
                Box::new(Cursor::new(mov_in.clone())),
                &mut mp4_from_mov,
                ctx,
            )
            .expect("mov -> mp4");
        let p = probe_video_header_from_bytes(&mp4_from_mov, None).expect("probe");
        assert_eq!(p.rotation_degrees, 90);
        assert_eq!((p.width, p.height), (Some(360), Some(640)));
        assert_eq!(p.audio_codec, Some(AudioCodecSummary::Aac));

        // MP4 -> MOV round-trip preserves 90° rotation
        registry
            .convert(
                VideoFormat::Mp4,
                VideoFormat::Mov,
                Box::new(Cursor::new(mp4_from_mov.clone())),
                &mut mov_back,
                ctx,
            )
            .expect("mp4 -> mov");
        assert_eq!(
            probe_video_header_from_bytes(&mov_back, None)
                .expect("probe mov back")
                .rotation_degrees,
            90
        );

        // 3GP (unrotated) -> MP4 and MKV
        let (base_mp4, _) = mux_h264_mp4(VideoFormat::Mp4, 0, &v_pkts, None, &[]);
        let three_gp = patch_mp4_with_metadata_and_brand(&base_mp4, Some(b"3gp5"), 0, None);
        assert_eq!(
            detect_video_format_from_bytes(&three_gp, None),
            Some(VideoFormat::ThreeGp)
        );
        registry
            .convert(
                VideoFormat::ThreeGp,
                VideoFormat::Mp4,
                Box::new(Cursor::new(three_gp.clone())),
                &mut mp4_from_3gp,
                ctx,
            )
            .expect("3gp -> mp4");
        registry
            .convert(
                VideoFormat::ThreeGp,
                VideoFormat::Mkv,
                Box::new(Cursor::new(three_gp)),
                &mut mkv_from_3gp,
                ctx,
            )
            .expect("3gp -> mkv");
    });

    let (_, _, v_3gp_mp4, _) = read_all_packets(&Mp4Demuxer, &mp4_from_3gp);
    let (_, _, v_3gp_mkv, _) = read_all_packets(&MkvDemuxer, &mkv_from_3gp);
    assert_eq!(v_3gp_mp4[0].data, idr);
    assert_eq!(v_3gp_mkv[0].data, idr);
}

#[test]
fn webm_mkv_round_trip_and_all_lacing_modes_with_seekhead() {
    let vp9_cfg = VideoTrackConfig {
        codec: VideoCodecId::Vp9,
        coded_width: 320,
        coded_height: 240,
        rotation_degrees: 0,
        fps: Some(25.0),
        timescale: 1_000_000,
        codec_config: vec![1, 1, 0, 2, 1, 10, 3, 1, 8, 4, 1, 1],
    };
    let (opus_head, opus_pkts) = encode_opus_packets(48_000, 2, 5);
    let opus_cfg = AudioTrackConfig {
        codec: AudioCodecSummary::Opus,
        sample_rate_hz: 48_000,
        channels: 2,
        bits_per_sample: None,
        codec_config: opus_head,
    };

    let mut webm_bytes = Vec::new();
    with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
        let mut w = WebmMuxer
            .open(&vp9_cfg, Some(&opus_cfg), &mut webm_bytes, ctx)
            .expect("open webm muxer");
        w.write_packet(
            &DemuxedPacket {
                track: TrackKind::Video,
                pts_us: 0,
                dts_us: 0,
                duration_us: Some(40_000),
                is_keyframe: true,
                data: vec![0x82, 0x49, 0x83, 0x42, 0x01, 0x02],
            },
            ctx,
        )
        .expect("v0");
        for (i, p) in opus_pkts.iter().enumerate() {
            w.write_packet(
                &DemuxedPacket {
                    track: TrackKind::Audio,
                    pts_us: (i as i64) * 20_000,
                    dts_us: (i as i64) * 20_000,
                    duration_us: Some(20_000),
                    is_keyframe: true,
                    data: p.clone(),
                },
                ctx,
            )
            .expect("opus");
        }
        w.finish(ctx).expect("finish webm");
    });

    let registry = VideoConverterRegistry::with_builtin_engines();
    let mut mkv_bytes = Vec::new();
    let mut webm_back = Vec::new();
    with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
        registry
            .convert(
                VideoFormat::Webm,
                VideoFormat::Mkv,
                Box::new(Cursor::new(webm_bytes.clone())),
                &mut mkv_bytes,
                ctx,
            )
            .expect("webm -> mkv");
        registry
            .convert(
                VideoFormat::Mkv,
                VideoFormat::Webm,
                Box::new(Cursor::new(mkv_bytes.clone())),
                &mut webm_back,
                ctx,
            )
            .expect("mkv -> webm");
    });
    let (_, _, v_out, a_out) = read_all_packets(&WebmDemuxer, &webm_back);
    assert_eq!(v_out.len(), 1);
    assert_eq!(v_out[0].data, vec![0x82, 0x49, 0x83, 0x42, 0x01, 0x02]);
    assert_eq!(a_out.len(), opus_pkts.len());

    // Synthetic MKV with Info/Tracks placed AFTER Cluster (resolved via SeekHead),
    // testing Xiph lacing, fixed-size lacing, EBML differential lacing, and BlockGroup keyframes.
    let ebml_hdr = ebml_wrap(
        0x1A45_DFA3,
        &[
            ebml_u(0x4286, 1),
            ebml_u(0x42F7, 1),
            ebml_u(0x42F2, 4),
            ebml_u(0x42F3, 8),
            ebml_wrap(0x4282, b"matroska"),
            ebml_u(0x4287, 4),
            ebml_u(0x4285, 2),
        ]
        .concat(),
    );
    let info = ebml_wrap(0x1549_A966, &ebml_u(0x2A_D7B1, 1_000_000));
    let v_entry = ebml_wrap(
        0xAE,
        &[
            ebml_u(0xD7, 1),
            ebml_u(0x83, 1),
            ebml_wrap(0x86, b"V_VP8"),
            ebml_wrap(0xE0, &[ebml_u(0xB0, 160), ebml_u(0xBA, 120)].concat()),
        ]
        .concat(),
    );
    let tracks = ebml_wrap(0x1654_AE6B, &v_entry);

    // BlockGroup without ReferenceBlock (keyframe)
    let bg_key = ebml_wrap(
        0xA0,
        &ebml_wrap(0xA1, &[0x81, 0x00, 0x00, 0x00, 0xAA, 0xBB]),
    );
    // BlockGroup with ReferenceBlock (non-keyframe)
    let bg_ref = ebml_wrap(
        0xA0,
        &[
            ebml_wrap(0xA1, &[0x81, 0x00, 0x28, 0x00, 0xCC]),
            ebml_wrap(0xFB, &[0xD8]),
        ]
        .concat(),
    );
    // Xiph lacing (2 frames: len 3 + len 2)
    let sb_xiph = ebml_wrap(
        0xA3,
        &[0x81, 0x00, 0x50, 0x82, 1, 3, 1, 2, 3, 4, 5],
    );
    // Fixed-size lacing (2 frames of 2 bytes each)
    let sb_fixed = ebml_wrap(0xA3, &[0x81, 0x00, 0x78, 0x04, 1, 6, 7, 8, 9]);
    // EBML differential lacing (3 frames: 3, 4 (+1), 2 (-2))
    // 1-byte bias = 63 => +1 is 64 (0x80 | 64 = 0xC0)
    let sb_ebml = ebml_wrap(
        0xA3,
        &[0x81, 0x00, 0xA0, 0x06, 2, 0x83, 0xC0, 10, 11, 12, 13, 14, 15, 16, 17, 18],
    );

    let cluster = ebml_wrap(
        0x1F43_B675,
        &[ebml_u(0xE7, 0), bg_key, bg_ref, sb_xiph, sb_fixed, sb_ebml].concat(),
    );
    let make_seek_head = |info_pos: u64, tracks_pos: u64| -> Vec<u8> {
        let e1 = ebml_wrap(
            0x4DBB,
            &[
                ebml_wrap(0x53AB, &ebml_vint_id(0x1549_A966)),
                ebml_wrap(0x53AC, &info_pos.to_be_bytes()),
            ]
            .concat(),
        );
        let e2 = ebml_wrap(
            0x4DBB,
            &[
                ebml_wrap(0x53AB, &ebml_vint_id(0x1654_AE6B)),
                ebml_wrap(0x53AC, &tracks_pos.to_be_bytes()),
            ]
            .concat(),
        );
        ebml_wrap(0x114D_9B74, &[e1, e2].concat())
    };
    let sh_len = make_seek_head(0, 0).len() as u64;
    let info_pos = sh_len + cluster.len() as u64;
    let tracks_pos = info_pos + info.len() as u64;
    let seek_head = make_seek_head(info_pos, tracks_pos);
    let seg_payload = [seek_head, cluster, info, tracks].concat();
    let mkv_laced = [ebml_hdr, ebml_wrap(0x1853_8067, &seg_payload)].concat();

    let (_, _, pkts, _) = read_all_packets(&MkvDemuxer, &mkv_laced);
    assert_eq!(pkts.len(), 9);
    assert!(pkts[0].is_keyframe);
    assert!(!pkts[1].is_keyframe);
    assert_eq!(pkts[2].data, vec![1, 2, 3]);
    assert_eq!(pkts[3].data, vec![4, 5]);
    assert_eq!(pkts[4].data, vec![6, 7]);
    assert_eq!(pkts[5].data, vec![8, 9]);
    assert_eq!(pkts[6].data, vec![10, 11, 12]);
    assert_eq!(pkts[7].data, vec![13, 14, 15, 16]);
    assert_eq!(pkts[8].data, vec![17, 18]);
}

#[test]
fn hybrid_audio_transcode_and_mute_audio() {
    let registry = VideoConverterRegistry::with_builtin_engines();
    let audio_reg = AudioConverterRegistry::with_builtin_engines();

    // 1. MKV (H.264 + real Opus sine tone) -> MP4 (H.264 copied + AAC encoded)
    let sps = build_h264_sps(66, 20, 15, 0, 0, Some((1, 60)));
    let pps = build_dummy_pps();
    let avcc = AvccConfig::from_sps_pps(&[&sps], &[&pps], 4)
        .expect("avcc")
        .to_bytes()
        .expect("avcc bytes");
    let h264_v = VideoTrackConfig {
        codec: VideoCodecId::H264,
        coded_width: 320,
        coded_height: 240,
        rotation_degrees: 0,
        fps: Some(30.0),
        timescale: 90_000,
        codec_config: avcc,
    };
    let h264_idr = build_avcc_sample(&[&[0x65, 0xDE, 0xAD, 0xBE, 0xEF]], 4);
    let (opus_head, opus_pkts) = encode_opus_packets(48_000, 2, 25); // 500 ms tone
    let opus_cfg = AudioTrackConfig {
        codec: AudioCodecSummary::Opus,
        sample_rate_hz: 48_000,
        channels: 2,
        bits_per_sample: None,
        codec_config: opus_head,
    };

    let mut mkv_in = Vec::new();
    let mut mp4_out = Vec::new();
    let mut mp4_muted = Vec::new();
    with_video_ctx(VideoConversionOptions::default(), |ctx, staging| {
        let mut w = MkvMuxer
            .open(&h264_v, Some(&opus_cfg), &mut mkv_in, ctx)
            .expect("open mkv");
        w.write_packet(
            &DemuxedPacket {
                track: TrackKind::Video,
                pts_us: 0,
                dts_us: 0,
                duration_us: Some(33_333),
                is_keyframe: true,
                data: h264_idr.clone(),
            },
            ctx,
        )
        .expect("write v");
        for (i, p) in opus_pkts.iter().enumerate() {
            w.write_packet(
                &DemuxedPacket {
                    track: TrackKind::Audio,
                    pts_us: (i as i64) * 20_000,
                    dts_us: (i as i64) * 20_000,
                    duration_us: Some(20_000),
                    is_keyframe: true,
                    data: p.clone(),
                },
                ctx,
            )
            .expect("write opus");
        }
        w.finish(ctx).expect("finish mkv");

        registry
            .convert(
                VideoFormat::Mkv,
                VideoFormat::Mp4,
                Box::new(Cursor::new(mkv_in.clone())),
                &mut mp4_out,
                ctx,
            )
            .expect("mkv -> mp4 hybrid");

        // Verify audio decodes via AudioConverterRegistry (Mp4 -> Wav) with real signal energy.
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
                Box::new(Cursor::new(mp4_out.clone())),
                &mut wav_out,
                &a_ctx,
            )
            .expect("decode remuxed mp4 aac");
        assert!(
            rms_energy_of_wav(&wav_out) > 0.05,
            "expected audible AAC tone"
        );

        let mute_opts = VideoConversionOptions {
            mute_audio: true,
            ..VideoConversionOptions::default()
        };
        let mute_ctx = VideoConversionContext {
            options: &mute_opts,
            limits: ctx.limits,
            cancel: ctx.cancel,
            staging_dir: staging,
        };
        registry
            .convert(
                VideoFormat::Mkv,
                VideoFormat::Mp4,
                Box::new(Cursor::new(mkv_in)),
                &mut mp4_muted,
                &mute_ctx,
            )
            .expect("muted remux");
    });

    let (_, _, v_copied, a_transcoded) = read_all_packets(&Mp4Demuxer, &mp4_out);
    assert_eq!(v_copied[0].data, h264_idr);
    assert!(!a_transcoded.is_empty());

    let muted_probe = probe_video_header_from_bytes(&mp4_muted, None).expect("probe muted");
    assert!(!muted_probe.has_audio_track);

    // 2. MP4 (VP9 + real AAC-LC sine tone) -> WEBM (VP9 copied + Opus encoded)
    let (aac_asc, aac_pkts) = encode_aac_packets(48_000, 2, 24_000); // 500 ms tone
    let vp9_mp4 = build_synthetic_vp9_mp4(320, 240, &aac_asc, &aac_pkts);
    let mut webm_out = Vec::new();
    with_video_ctx(VideoConversionOptions::default(), |ctx, staging| {
        registry
            .convert(
                VideoFormat::Mp4,
                VideoFormat::Webm,
                Box::new(Cursor::new(vp9_mp4)),
                &mut webm_out,
                ctx,
            )
            .expect("mp4 vp9+aac -> webm vp9+opus");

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
                AudioFormat::Webm,
                AudioFormat::Wav,
                Box::new(Cursor::new(webm_out.clone())),
                &mut wav_out,
                &a_ctx,
            )
            .expect("decode remuxed webm opus");
        assert!(
            rms_energy_of_wav(&wav_out) > 0.05,
            "expected audible Opus tone"
        );
    });
    let (_, a_cfg_webm, v_vp9_copied, _) = read_all_packets(&WebmDemuxer, &webm_out);
    assert_eq!(v_vp9_copied.len(), 4);
    assert_eq!(v_vp9_copied[0].data, vec![0x82, 0x49, 0x83, 0x42, 0x00, 0x10, 0x20, 0x30]);
    assert_eq!(a_cfg_webm.expect("opus cfg").codec, AudioCodecSummary::Opus);
}

#[test]
fn privacy_stripping_safety_errors_and_cancellation_cleanup() {
    let registry = VideoConverterRegistry::with_builtin_engines();

    // 1. Metadata & GPS stripping in ISOBMFF
    let idr = build_avcc_sample(&[&[0x65, 0x01, 0x02, 0x03]], 4);
    let v_pkts = vec![DemuxedPacket {
        track: TrackKind::Video,
        pts_us: 0,
        dts_us: 0,
        duration_us: Some(33_333),
        is_keyframe: true,
        data: idr,
    }];
    let (clean_mp4, _) = mux_h264_mp4(VideoFormat::Mp4, 0, &v_pkts, None, &[]);
    let secret_gps = b"+37.7749-122.4194/";
    let dirty_mp4 = patch_mp4_with_metadata_and_brand(
        &clean_mp4,
        None,
        0xD4B5_1234,
        Some(secret_gps),
    );
    let mut stripped_mov = Vec::new();
    with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
        registry
            .convert(
                VideoFormat::Mp4,
                VideoFormat::Mov,
                Box::new(Cursor::new(dirty_mp4)),
                &mut stripped_mov,
                ctx,
            )
            .expect("strip remux");
    });
    assert!(!stripped_mov.windows(secret_gps.len()).any(|w| w == secret_gps));
    assert!(!stripped_mov.windows(4).any(|w| w == b"udta"));
    let (moov_start, _) = find_box_offset(&stripped_mov, b"moov").expect("moov");
    assert_eq!(&stripped_mov[moov_start + 20..moov_start + 24], &[0, 0, 0, 0]);
    assert_eq!(&stripped_mov[moov_start + 24..moov_start + 28], &[0, 0, 0, 0]);

    // 2. Encrypted MKV -> MalformedVideo
    let enc_ebml_hdr = ebml_wrap(
        0x1A45_DFA3,
        &[ebml_wrap(0x4282, b"matroska")].concat(),
    );
    let enc_track = ebml_wrap(
        0xAE,
        &[
            ebml_u(0xD7, 1),
            ebml_u(0x83, 1),
            ebml_wrap(0x86, b"V_VP9"),
            ebml_wrap(
                0x6D80,
                &ebml_wrap(0x6240, &[ebml_u(0x5033, 1), ebml_wrap(0x5035, &[0])].concat()),
            ),
        ]
        .concat(),
    );
    let enc_seg = ebml_wrap(0x1853_8067, &ebml_wrap(0x1654_AE6B, &enc_track));
    let enc_mkv = [enc_ebml_hdr, enc_seg].concat();
    with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
        let err = match MkvDemuxer.open(Box::new(Cursor::new(enc_mkv)), ctx) {
            Ok(_) => panic!("encrypted mkv must fail"),
            Err(e) => e,
        };
        assert!(matches!(err, ToolkitError::MalformedVideo { .. }));
    });

    // 3. Audio-only MP4 -> NoVideoTrack
    let mut mvhd = vec![0u8; 100];
    mvhd[12..16].copy_from_slice(&1000u32.to_be_bytes());
    let mut hdlr = vec![0u8; 25];
    hdlr[8..12].copy_from_slice(b"soun");
    let audio_only_mp4 = [
        box_wrap(b"ftyp", b"isom\0\0\x02\0isommp41"),
        box_wrap(
            b"moov",
            &[
                box_wrap(b"mvhd", &mvhd),
                box_wrap(
                    b"trak",
                    &box_wrap(
                        b"mdia",
                        &[
                            box_wrap(b"hdlr", &hdlr),
                            box_wrap(b"minf", &box_wrap(b"stbl", &[])),
                        ]
                        .concat(),
                    ),
                ),
            ]
            .concat(),
        ),
    ]
    .concat();
    with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
        let err = match Mp4Demuxer.open(Box::new(Cursor::new(audio_only_mp4)), ctx) {
            Ok(_) => panic!("audio-only mp4 must fail"),
            Err(e) => e,
        };
        assert!(matches!(err, ToolkitError::NoVideoTrack { .. }));
    });

    // 4. Unsupported / encrypted video FourCC (encv & h263) -> UnsupportedVideoCodec
    for bad_fourcc in [b"encv", b"h263"] {
        let mut hdlr = vec![0u8; 25];
        hdlr[8..12].copy_from_slice(b"vide");
        let entry = vec![0u8; 78];
        let mut stsd_p = vec![0u8; 8];
        stsd_p[4..8].copy_from_slice(&1u32.to_be_bytes());
        stsd_p.extend_from_slice(&box_wrap(bad_fourcc, &entry));
        let bad_mp4 = [
            box_wrap(b"ftyp", b"isom\0\0\x02\0isommp41"),
            box_wrap(
                b"moov",
                &[
                    box_wrap(b"mvhd", &mvhd),
                    box_wrap(
                        b"trak",
                        &box_wrap(
                            b"mdia",
                            &[
                                box_wrap(b"hdlr", &hdlr),
                                box_wrap(b"minf", &box_wrap(b"stbl", &box_wrap(b"stsd", &stsd_p))),
                            ]
                            .concat(),
                        ),
                    ),
                ]
                .concat(),
            ),
        ]
        .concat();
        with_video_ctx(VideoConversionOptions::default(), |ctx, _| {
            let err = match Mp4Demuxer.open(Box::new(Cursor::new(bad_mp4)), ctx) {
                Ok(_) => panic!("unsupported video fourcc must fail"),
                Err(e) => e,
            };
            assert!(matches!(err, ToolkitError::UnsupportedVideoCodec { .. }));
        });
    }

    // 5. Mid-remux cancellation leaves zero staging files
    let staging = TempJobDir::new("video-cancel-test").expect("staging");
    let options = VideoConversionOptions::default();
    let limits = VideoSafetyLimits::desktop();
    let cancel = CancellationToken::new();
    let ctx = VideoConversionContext {
        options: &options,
        limits: &limits,
        cancel: &cancel,
        staging_dir: &staging,
    };
    let err = registry
        .convert_with_progress(
            VideoFormat::Mp4,
            VideoFormat::Mkv,
            Box::new(Cursor::new(clean_mp4.clone())),
            &mut Vec::new(),
            &ctx,
            |pct, _| {
                if pct >= 15 {
                    cancel.cancel();
                }
            },
        )
        .expect_err("mid-remux cancel");
    assert!(matches!(err, ToolkitError::Canceled));
    let leftovers = fs::read_dir(staging.path()).expect("read staging").count();
    assert_eq!(leftovers, 0);

    // 6. Pre-canceled returns Canceled immediately
    let err_pre = registry
        .convert(
            VideoFormat::Mp4,
            VideoFormat::Mkv,
            Box::new(Cursor::new(clean_mp4)),
            &mut Vec::new(),
            &ctx,
        )
        .expect_err("pre-canceled");
    assert!(matches!(err_pre, ToolkitError::Canceled));
}
