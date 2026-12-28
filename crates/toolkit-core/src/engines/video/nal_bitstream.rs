//! H.264 (`avcC`) and HEVC (`hvcC`) parameter-set parsing and Annex-B framing helpers.

pub const H264_NAL_SLICE: u8 = 1;
pub const H264_NAL_IDR: u8 = 5;
pub const H264_NAL_SEI: u8 = 6;
pub const H264_NAL_SPS: u8 = 7;
pub const H264_NAL_PPS: u8 = 8;
pub const H264_NAL_AUD: u8 = 9;

pub const HEVC_NAL_VPS: u8 = 32;
pub const HEVC_NAL_SPS: u8 = 33;
pub const HEVC_NAL_PPS: u8 = 34;
pub const HEVC_NAL_AUD: u8 = 35;

const MAX_NAL_UNITS_PER_SAMPLE: usize = 4_096;
const MAX_PARAM_SETS: usize = 64;
const MAX_RBSP_BYTES: usize = 1_024;
const MAX_HVCC_ARRAYS: usize = 64;

const ANNEXB_START_CODE_4: &[u8; 4] = &[0x00, 0x00, 0x00, 0x01];

/// Parsed ISO/IEC 14496-15 `AVCDecoderConfigurationRecord` (`avcC`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvccConfig {
    pub profile_idc: u8,
    pub profile_compatibility: u8,
    pub level_idc: u8,
    /// Length field size in bytes: `1`, `2`, or `4` (never `3`).
    pub nal_length_size: u8,
    pub sps_list: Vec<Vec<u8>>,
    pub pps_list: Vec<Vec<u8>>,
    /// High-profile extension `(chroma_format, bit_depth_luma_minus8, bit_depth_chroma_minus8, sps_ext_list)`.
    pub high_profile_ext: Option<(u8, u8, u8, Vec<Vec<u8>>)>,
}

impl AvccConfig {
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < 7 || bytes[0] != 1 {
            return None;
        }
        let profile_idc = bytes[1];
        let profile_compatibility = bytes[2];
        let level_idc = bytes[3];
        let nal_length_size = (bytes[4] & 0x03).checked_add(1)?;
        if !matches!(nal_length_size, 1 | 2 | 4) {
            return None;
        }

        let num_sps = (bytes[5] & 0x1F) as usize;
        if num_sps > MAX_PARAM_SETS {
            return None;
        }
        let mut cursor = 6usize;
        let mut sps_list = Vec::with_capacity(num_sps);
        for _ in 0..num_sps {
            let len_bytes = bytes.get(cursor..cursor.checked_add(2)?)?;
            let nalu_len = u16::from_be_bytes([len_bytes[0], len_bytes[1]]) as usize;
            cursor = cursor.checked_add(2)?;
            let end = cursor.checked_add(nalu_len)?;
            let nalu = bytes.get(cursor..end)?;
            if !nalu.is_empty() {
                sps_list.push(nalu.to_vec());
            }
            cursor = end;
        }

        let num_pps = *bytes.get(cursor)? as usize;
        cursor = cursor.checked_add(1)?;
        let mut pps_list = Vec::with_capacity(num_pps.min(MAX_PARAM_SETS));
        for _ in 0..num_pps {
            let len_bytes = bytes.get(cursor..cursor.checked_add(2)?)?;
            let nalu_len = u16::from_be_bytes([len_bytes[0], len_bytes[1]]) as usize;
            cursor = cursor.checked_add(2)?;
            let end = cursor.checked_add(nalu_len)?;
            let nalu = bytes.get(cursor..end)?;
            if !nalu.is_empty() && pps_list.len() < MAX_PARAM_SETS {
                pps_list.push(nalu.to_vec());
            }
            cursor = end;
        }

        let mut high_profile_ext = None;
        if matches!(profile_idc, 100 | 110 | 122 | 144) && bytes.len().saturating_sub(cursor) >= 4 {
            let chroma_format = bytes[cursor] & 0x03;
            let bit_depth_luma_minus8 = bytes[cursor + 1] & 0x07;
            let bit_depth_chroma_minus8 = bytes[cursor + 2] & 0x07;
            let num_sps_ext = bytes[cursor + 3] as usize;
            cursor = cursor.checked_add(4)?;
            let mut sps_ext_list = Vec::new();
            let mut ext_ok = true;
            for _ in 0..num_sps_ext.min(MAX_PARAM_SETS) {
                let Some(len_end) = cursor.checked_add(2) else {
                    ext_ok = false;
                    break;
                };
                let Some(len_bytes) = bytes.get(cursor..len_end) else {
                    ext_ok = false;
                    break;
                };
                let nalu_len = u16::from_be_bytes([len_bytes[0], len_bytes[1]]) as usize;
                cursor = len_end;
                let Some(end) = cursor.checked_add(nalu_len) else {
                    ext_ok = false;
                    break;
                };
                let Some(nalu) = bytes.get(cursor..end) else {
                    ext_ok = false;
                    break;
                };
                if !nalu.is_empty() {
                    sps_ext_list.push(nalu.to_vec());
                }
                cursor = end;
            }
            if ext_ok {
                high_profile_ext = Some((
                    chroma_format,
                    bit_depth_luma_minus8,
                    bit_depth_chroma_minus8,
                    sps_ext_list,
                ));
            }
        }

        Some(Self {
            profile_idc,
            profile_compatibility,
            level_idc,
            nal_length_size,
            sps_list,
            pps_list,
            high_profile_ext,
        })
    }

    pub fn to_bytes(&self) -> Option<Vec<u8>> {
        if !matches!(self.nal_length_size, 1 | 2 | 4)
            || self.sps_list.len() > 31
            || self.pps_list.len() > 255
        {
            return None;
        }
        let mut out = Vec::with_capacity(64);
        out.push(1); // configurationVersion
        out.push(self.profile_idc);
        out.push(self.profile_compatibility);
        out.push(self.level_idc);
        out.push(0xFC | (self.nal_length_size - 1));
        out.push(0xE0 | (self.sps_list.len() as u8));
        for sps in &self.sps_list {
            let len = u16::try_from(sps.len()).ok()?;
            out.extend_from_slice(&len.to_be_bytes());
            out.extend_from_slice(sps);
        }
        out.push(self.pps_list.len() as u8);
        for pps in &self.pps_list {
            let len = u16::try_from(pps.len()).ok()?;
            out.extend_from_slice(&len.to_be_bytes());
            out.extend_from_slice(pps);
        }
        if matches!(self.profile_idc, 100 | 110 | 122 | 144) {
            if let Some((chroma_fmt, bd_luma, bd_chroma, ref sps_ext)) = self.high_profile_ext {
                if sps_ext.len() > 255 {
                    return None;
                }
                out.push(0xFC | (chroma_fmt & 0x03));
                out.push(0xF8 | (bd_luma & 0x07));
                out.push(0xF8 | (bd_chroma & 0x07));
                out.push(sps_ext.len() as u8);
                for ext in sps_ext {
                    let len = u16::try_from(ext.len()).ok()?;
                    out.extend_from_slice(&len.to_be_bytes());
                    out.extend_from_slice(ext);
                }
            }
        }
        Some(out)
    }

    pub fn from_sps_pps(sps: &[&[u8]], pps: &[&[u8]], nal_length_size: u8) -> Option<Self> {
        if !matches!(nal_length_size, 1 | 2 | 4)
            || sps.is_empty()
            || sps.len() > 31
            || pps.len() > 255
        {
            return None;
        }
        let first_sps = sps[0];
        if first_sps.len() < 4 || (first_sps[0] & 0x1F) != H264_NAL_SPS {
            return None;
        }
        let profile_idc = first_sps[1];
        let profile_compatibility = first_sps[2];
        let level_idc = first_sps[3];
        let sps_info = parse_h264_sps(first_sps);
        let high_profile_ext = if matches!(profile_idc, 100 | 110 | 122 | 144) {
            sps_info.map(|info| {
                (
                    info.chroma_format_idc,
                    info.bit_depth_luma.saturating_sub(8),
                    info.bit_depth_chroma.saturating_sub(8),
                    Vec::new(),
                )
            })
        } else {
            None
        };

        let mut sps_list = Vec::with_capacity(sps.len());
        for &nal in sps {
            u16::try_from(nal.len()).ok()?;
            sps_list.push(nal.to_vec());
        }
        let mut pps_list = Vec::with_capacity(pps.len());
        for &nal in pps {
            u16::try_from(nal.len()).ok()?;
            pps_list.push(nal.to_vec());
        }

        Some(Self {
            profile_idc,
            profile_compatibility,
            level_idc,
            nal_length_size,
            sps_list,
            pps_list,
            high_profile_ext,
        })
    }

    pub fn first_sps_info(&self) -> Option<H264SpsInfo> {
        self.sps_list.first().and_then(|sps| parse_h264_sps(sps))
    }
}

/// Parsed H.264 Sequence Parameter Set fields.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct H264SpsInfo {
    pub profile_idc: u8,
    pub constraint_set_flags: u8,
    pub level_idc: u8,
    pub coded_width: u32,
    pub coded_height: u32,
    pub width: u32,
    pub height: u32,
    pub chroma_format_idc: u8,
    pub bit_depth_luma: u8,
    pub bit_depth_chroma: u8,
    pub vui_num_units_in_tick: Option<u32>,
    pub vui_time_scale: Option<u32>,
    pub fps: Option<f64>,
}

struct BitReader<'a> {
    bytes: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, bit_pos: 0 }
    }

    fn read_bit(&mut self) -> Option<u32> {
        let byte_idx = self.bit_pos / 8;
        let bit_idx = 7 - (self.bit_pos % 8);
        let byte = *self.bytes.get(byte_idx)?;
        self.bit_pos += 1;
        Some(((byte >> bit_idx) & 1) as u32)
    }

    fn read_bits(&mut self, count: usize) -> Option<u32> {
        if count > 32 {
            return None;
        }
        let mut val = 0u32;
        for _ in 0..count {
            val = (val << 1) | self.read_bit()?;
        }
        Some(val)
    }

    fn read_ue(&mut self) -> Option<u32> {
        let mut zeros = 0usize;
        while self.read_bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        if zeros == 0 {
            return Some(0);
        }
        let suffix = self.read_bits(zeros)?;
        (1u32.checked_shl(zeros as u32))?
            .checked_sub(1)?
            .checked_add(suffix)
    }

    fn read_se(&mut self) -> Option<i32> {
        let code = self.read_ue()?;
        if (code & 1) == 1 {
            Some(((code / 2) + 1) as i32)
        } else {
            Some(-((code / 2) as i32))
        }
    }

    fn skip_scaling_list(&mut self, size: usize) -> Option<()> {
        let mut last_scale = 8i32;
        let mut next_scale = 8i32;
        for _ in 0..size {
            if next_scale != 0 {
                let delta = self.read_se()?;
                if !(-128..=127).contains(&delta) {
                    return None;
                }
                next_scale = (last_scale + delta).rem_euclid(256);
            }
            if next_scale != 0 {
                last_scale = next_scale;
            }
        }
        Some(())
    }
}

fn strip_emulation_prevention(payload: &[u8]) -> Vec<u8> {
    let mut rbsp = Vec::with_capacity(payload.len().min(MAX_RBSP_BYTES));
    let mut zeros = 0usize;
    for &byte in payload {
        if rbsp.len() >= MAX_RBSP_BYTES {
            break;
        }
        if zeros == 2 && byte == 0x03 {
            zeros = 0;
            continue;
        }
        if byte == 0x00 {
            zeros = (zeros + 1).min(2);
        } else {
            zeros = 0;
        }
        rbsp.push(byte);
    }
    rbsp
}

/// Parses an H.264 SPS NAL unit (including the leading 1-byte NAL header).
pub fn parse_h264_sps(nal_unit: &[u8]) -> Option<H264SpsInfo> {
    let (&hdr, payload) = nal_unit.split_first()?;
    if (hdr & 0x1F) != H264_NAL_SPS || payload.len() < 3 {
        return None;
    }

    let rbsp = strip_emulation_prevention(payload);
    let mut br = BitReader::new(&rbsp);
    let profile_idc = br.read_bits(8)? as u8;
    let constraint_set_flags = br.read_bits(8)? as u8;
    let level_idc = br.read_bits(8)? as u8;
    let _sps_id = br.read_ue()?;

    let mut chroma_format_idc = 1u32;
    let mut separate_colour_plane_flag = 0u32;
    let mut bit_depth_luma = 8u8;
    let mut bit_depth_chroma = 8u8;

    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        chroma_format_idc = br.read_ue()?;
        if chroma_format_idc > 3 {
            return None;
        }
        if chroma_format_idc == 3 {
            separate_colour_plane_flag = br.read_bit()?;
        }
        let bd_luma_minus8 = br.read_ue()?;
        let bd_chroma_minus8 = br.read_ue()?;
        bit_depth_luma = 8u8.saturating_add(bd_luma_minus8.min(6) as u8);
        bit_depth_chroma = 8u8.saturating_add(bd_chroma_minus8.min(6) as u8);
        let _qpprime_y_zero = br.read_bit()?;
        if br.read_bit()? == 1 {
            let count = if chroma_format_idc != 3 { 8 } else { 12 };
            for i in 0..count {
                if br.read_bit()? == 1 {
                    let size = if i < 6 { 16 } else { 64 };
                    br.skip_scaling_list(size)?;
                }
            }
        }
    }

    let _log2_max_frame_num_minus4 = br.read_ue()?;
    let pic_order_cnt_type = br.read_ue()?;
    if pic_order_cnt_type == 0 {
        let _log2_max_poc_lsb_minus4 = br.read_ue()?;
    } else if pic_order_cnt_type == 1 {
        let _delta_pic_order_always_zero = br.read_bit()?;
        let _offset_for_non_ref_pic = br.read_se()?;
        let _offset_for_top_to_bottom = br.read_se()?;
        let num_ref = br.read_ue()?;
        for _ in 0..num_ref.min(256) {
            let _offset = br.read_se()?;
        }
    } else if pic_order_cnt_type != 2 {
        return None;
    }

    let _max_num_ref_frames = br.read_ue()?;
    let _gaps_in_frame_num_allowed = br.read_bit()?;
    let pic_width_in_mbs_minus1 = br.read_ue()?;
    let pic_height_in_map_units_minus1 = br.read_ue()?;
    let frame_mbs_only_flag = br.read_bit()?;
    if frame_mbs_only_flag == 0 {
        let _mb_adaptive_frame_field = br.read_bit()?;
    }
    let _direct_8x8_inference = br.read_bit()?;

    let (crop_left, crop_right, crop_top, crop_bottom) = if br.read_bit()? == 1 {
        (br.read_ue()?, br.read_ue()?, br.read_ue()?, br.read_ue()?)
    } else {
        (0, 0, 0, 0)
    };

    let chroma_array_type = if separate_colour_plane_flag == 1 {
        0
    } else {
        chroma_format_idc
    };
    let (crop_unit_x, crop_unit_y) = match chroma_array_type {
        0 => (1u32, 2 - frame_mbs_only_flag),
        1 => (2u32, 2 * (2 - frame_mbs_only_flag)),
        2 => (2u32, 2 - frame_mbs_only_flag),
        3 => (1u32, 2 - frame_mbs_only_flag),
        _ => return None,
    };

    let coded_width = pic_width_in_mbs_minus1.checked_add(1)?.checked_mul(16)?;
    let coded_height = (2 - frame_mbs_only_flag)
        .checked_mul(pic_height_in_map_units_minus1.checked_add(1)?)?
        .checked_mul(16)?;
    let crop_x = crop_left.checked_add(crop_right)?.checked_mul(crop_unit_x)?;
    let crop_y = crop_top.checked_add(crop_bottom)?.checked_mul(crop_unit_y)?;
    let width = coded_width.checked_sub(crop_x).filter(|&w| w > 0)?;
    let height = coded_height.checked_sub(crop_y).filter(|&h| h > 0)?;

    let (vui_num_units_in_tick, vui_time_scale, fps) =
        parse_h264_vui_timing(&mut br).unwrap_or((None, None, None));

    Some(H264SpsInfo {
        profile_idc,
        constraint_set_flags,
        level_idc,
        coded_width,
        coded_height,
        width,
        height,
        chroma_format_idc: chroma_format_idc as u8,
        bit_depth_luma,
        bit_depth_chroma,
        vui_num_units_in_tick,
        vui_time_scale,
        fps,
    })
}

fn parse_h264_vui_timing(br: &mut BitReader<'_>) -> Option<(Option<u32>, Option<u32>, Option<f64>)> {
    if br.read_bit()? == 0 {
        return None;
    }
    if br.read_bit()? == 1 {
        let aspect_ratio_idc = br.read_bits(8)?;
        if aspect_ratio_idc == 255 {
            let _sar_w = br.read_bits(16)?;
            let _sar_h = br.read_bits(16)?;
        }
    }
    if br.read_bit()? == 1 {
        let _overscan_appropriate = br.read_bit()?;
    }
    if br.read_bit()? == 1 {
        let _video_format = br.read_bits(3)?;
        let _video_full_range = br.read_bit()?;
        if br.read_bit()? == 1 {
            let _colour_primaries = br.read_bits(8)?;
            let _transfer_chars = br.read_bits(8)?;
            let _matrix_coeffs = br.read_bits(8)?;
        }
    }
    if br.read_bit()? == 1 {
        let _chroma_sample_loc_top = br.read_ue()?;
        let _chroma_sample_loc_bottom = br.read_ue()?;
    }
    if br.read_bit()? == 1 {
        let num_units_in_tick = br.read_bits(32)?;
        let time_scale = br.read_bits(32)?;
        if num_units_in_tick > 0 && time_scale > 0 {
            let raw_fps = (time_scale as f64) / (2.0 * (num_units_in_tick as f64));
            let fps = (raw_fps.is_finite() && raw_fps > 0.0 && raw_fps <= 240.0).then_some(raw_fps);
            return Some((Some(num_units_in_tick), Some(time_scale), fps));
        }
    }
    None
}

pub fn is_annexb_stream(bytes: &[u8]) -> bool {
    bytes.starts_with(ANNEXB_START_CODE_4) || bytes.starts_with(&[0x00, 0x00, 0x01])
}

pub fn iter_length_prefixed_nalus(sample: &[u8], nal_length_size: u8) -> Option<Vec<&[u8]>> {
    if !matches!(nal_length_size, 1 | 2 | 4) {
        return None;
    }
    let len_width = nal_length_size as usize;
    let mut cursor = 0usize;
    let mut nalus = Vec::new();

    while cursor < sample.len() {
        if nalus.len() >= MAX_NAL_UNITS_PER_SAMPLE {
            return None;
        }
        let header_end = cursor.checked_add(len_width)?;
        let len_bytes = sample.get(cursor..header_end)?;
        let nalu_len = match nal_length_size {
            1 => len_bytes[0] as usize,
            2 => u16::from_be_bytes([len_bytes[0], len_bytes[1]]) as usize,
            4 => u32::from_be_bytes([len_bytes[0], len_bytes[1], len_bytes[2], len_bytes[3]])
                as usize,
            _ => return None,
        };
        let payload_end = header_end.checked_add(nalu_len)?;
        let nalu = sample.get(header_end..payload_end)?;
        if !nalu.is_empty() {
            nalus.push(nalu);
        }
        cursor = payload_end;
    }

    Some(nalus)
}

fn find_next_start_code(stream: &[u8], from: usize) -> Option<(usize, usize)> {
    let mut i = from;
    while i + 3 <= stream.len() {
        if stream[i] == 0x00 && stream[i + 1] == 0x00 {
            if i + 4 <= stream.len() && stream[i + 2] == 0x00 && stream[i + 3] == 0x01 {
                return Some((i, 4));
            }
            if stream[i + 2] == 0x01 {
                return Some((i, 3));
            }
        }
        i += 1;
    }
    None
}

/// Splits an Annex-B byte stream into individual NAL units (without start codes).
///
/// Always checks 4-byte `0x00 00 00 01` before 3-byte `0x00 00 01` so preceding
/// NAL units never inherit an extra trailing `0x00` byte from a 4-byte start code.
pub fn split_annexb_nalus(stream: &[u8]) -> Vec<&[u8]> {
    let mut nalus = Vec::new();
    let Some((first_pos, first_len)) = find_next_start_code(stream, 0) else {
        return nalus;
    };
    let mut nalu_start = first_pos + first_len;

    while nalu_start <= stream.len() && nalus.len() < MAX_NAL_UNITS_PER_SAMPLE {
        match find_next_start_code(stream, nalu_start) {
            Some((next_pos, next_len)) => {
                if next_pos > nalu_start {
                    nalus.push(&stream[nalu_start..next_pos]);
                }
                nalu_start = next_pos + next_len;
            }
            None => {
                if nalu_start < stream.len() {
                    nalus.push(&stream[nalu_start..]);
                }
                break;
            }
        }
    }

    nalus
}

fn write_length_prefix(out: &mut Vec<u8>, nal_length_size: u8, nalu_len: usize) -> Option<()> {
    match nal_length_size {
        1 => {
            let v = u8::try_from(nalu_len).ok()?;
            out.push(v);
        }
        2 => {
            let v = u16::try_from(nalu_len).ok()?;
            out.extend_from_slice(&v.to_be_bytes());
        }
        4 => {
            let v = u32::try_from(nalu_len).ok()?;
            out.extend_from_slice(&v.to_be_bytes());
        }
        _ => return None,
    }
    Some(())
}

/// Converts a length-prefixed H.264 AVCC access unit into Annex-B format.
pub fn avcc_sample_to_annexb(
    sample: &[u8],
    avcc: &AvccConfig,
    inject_param_sets_on_idr: bool,
) -> Option<Vec<u8>> {
    let nalus = iter_length_prefixed_nalus(sample, avcc.nal_length_size)?;
    let has_idr = nalus.iter().any(|n| (n[0] & 0x1F) == H264_NAL_IDR);
    let has_sps = nalus.iter().any(|n| (n[0] & 0x1F) == H264_NAL_SPS);
    let has_pps = nalus.iter().any(|n| (n[0] & 0x1F) == H264_NAL_PPS);
    let need_inject = inject_param_sets_on_idr && has_idr && (!has_sps || !has_pps);

    let extra_bytes: usize = if need_inject {
        let sps_b: usize = if !has_sps {
            avcc.sps_list.iter().map(|s| 4 + s.len()).sum()
        } else {
            0
        };
        let pps_b: usize = if !has_pps {
            avcc.pps_list.iter().map(|p| 4 + p.len()).sum()
        } else {
            0
        };
        sps_b.saturating_add(pps_b)
    } else {
        0
    };

    let mut out = Vec::with_capacity(
        sample
            .len()
            .saturating_add(nalus.len().saturating_mul(4))
            .saturating_add(extra_bytes),
    );
    let mut injected = !need_inject;

    for nalu in nalus {
        let nal_type = nalu[0] & 0x1F;
        if !injected && nal_type != H264_NAL_AUD {
            if !has_sps {
                for sps in &avcc.sps_list {
                    out.extend_from_slice(ANNEXB_START_CODE_4);
                    out.extend_from_slice(sps);
                }
            }
            if !has_pps {
                for pps in &avcc.pps_list {
                    out.extend_from_slice(ANNEXB_START_CODE_4);
                    out.extend_from_slice(pps);
                }
            }
            injected = true;
        }
        out.extend_from_slice(ANNEXB_START_CODE_4);
        out.extend_from_slice(nalu);
    }

    Some(out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnnexbToAvccResult {
    pub data: Vec<u8>,
    pub is_keyframe: bool,
    pub sps_list: Vec<Vec<u8>>,
    pub pps_list: Vec<Vec<u8>>,
}

/// Converts an H.264 Annex-B access unit into length-prefixed AVCC format.
pub fn annexb_sample_to_avcc(
    annexb: &[u8],
    nal_length_size: u8,
    strip_param_sets: bool,
) -> Option<AnnexbToAvccResult> {
    if !matches!(nal_length_size, 1 | 2 | 4) {
        return None;
    }
    let nalus = split_annexb_nalus(annexb);
    let mut data = Vec::with_capacity(annexb.len().saturating_add(nalus.len()));
    let mut is_keyframe = false;
    let mut sps_list = Vec::new();
    let mut pps_list = Vec::new();

    for nalu in nalus {
        let nal_type = nalu[0] & 0x1F;
        match nal_type {
            H264_NAL_SPS => {
                if sps_list.len() < MAX_PARAM_SETS {
                    sps_list.push(nalu.to_vec());
                }
                if strip_param_sets {
                    continue;
                }
            }
            H264_NAL_PPS => {
                if pps_list.len() < MAX_PARAM_SETS {
                    pps_list.push(nalu.to_vec());
                }
                if strip_param_sets {
                    continue;
                }
            }
            H264_NAL_AUD if strip_param_sets => continue,
            H264_NAL_IDR => is_keyframe = true,
            _ => {}
        }
        write_length_prefix(&mut data, nal_length_size, nalu.len())?;
        data.extend_from_slice(nalu);
    }

    Some(AnnexbToAvccResult {
        data,
        is_keyframe,
        sps_list,
        pps_list,
    })
}

/// Re-frames a length-prefixed AVCC sample from `src_len_size` to `dst_len_size`.
pub fn reframe_avcc_length_size(
    sample: &[u8],
    src_len_size: u8,
    dst_len_size: u8,
) -> Option<Vec<u8>> {
    if src_len_size == dst_len_size && matches!(src_len_size, 1 | 2 | 4) {
        return Some(sample.to_vec());
    }
    if !matches!(dst_len_size, 1 | 2 | 4) {
        return None;
    }
    let nalus = iter_length_prefixed_nalus(sample, src_len_size)?;
    let mut out = Vec::with_capacity(
        sample
            .len()
            .saturating_add(nalus.len().saturating_mul(dst_len_size as usize)),
    );
    for nalu in nalus {
        write_length_prefix(&mut out, dst_len_size, nalu.len())?;
        out.extend_from_slice(nalu);
    }
    Some(out)
}

pub fn h264_avcc_sample_is_keyframe(sample: &[u8], nal_length_size: u8) -> bool {
    iter_length_prefixed_nalus(sample, nal_length_size)
        .is_some_and(|nalus| nalus.iter().any(|n| (n[0] & 0x1F) == H264_NAL_IDR))
}

/// Parsed ISO/IEC 14496-15 `HEVCDecoderConfigurationRecord` (`hvcC`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HvccConfig {
    pub nal_length_size: u8,
    pub vps_list: Vec<Vec<u8>>,
    pub sps_list: Vec<Vec<u8>>,
    pub pps_list: Vec<Vec<u8>>,
}

impl HvccConfig {
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < 23 || bytes[0] != 1 {
            return None;
        }
        let nal_length_size = (bytes[21] & 0x03).checked_add(1)?;
        if !matches!(nal_length_size, 1 | 2 | 4) {
            return None;
        }
        let num_arrays = (bytes[22] as usize).min(MAX_HVCC_ARRAYS);
        let mut cursor = 23usize;
        let mut vps_list = Vec::new();
        let mut sps_list = Vec::new();
        let mut pps_list = Vec::new();

        for _ in 0..num_arrays {
            let header = bytes.get(cursor..cursor.checked_add(3)?)?;
            let nal_unit_type = header[0] & 0x3F;
            let num_nalus = u16::from_be_bytes([header[1], header[2]]) as usize;
            cursor = cursor.checked_add(3)?;

            for _ in 0..num_nalus.min(MAX_PARAM_SETS) {
                let len_bytes = bytes.get(cursor..cursor.checked_add(2)?)?;
                let nalu_len = u16::from_be_bytes([len_bytes[0], len_bytes[1]]) as usize;
                cursor = cursor.checked_add(2)?;
                let end = cursor.checked_add(nalu_len)?;
                let nalu = bytes.get(cursor..end)?;
                if !nalu.is_empty() {
                    match nal_unit_type {
                        HEVC_NAL_VPS if vps_list.len() < MAX_PARAM_SETS => {
                            vps_list.push(nalu.to_vec());
                        }
                        HEVC_NAL_SPS if sps_list.len() < MAX_PARAM_SETS => {
                            sps_list.push(nalu.to_vec());
                        }
                        HEVC_NAL_PPS if pps_list.len() < MAX_PARAM_SETS => {
                            pps_list.push(nalu.to_vec());
                        }
                        _ => {}
                    }
                }
                cursor = end;
            }
        }

        Some(Self {
            nal_length_size,
            vps_list,
            sps_list,
            pps_list,
        })
    }
}

#[inline]
pub fn hevc_nal_type(nalu: &[u8]) -> Option<u8> {
    nalu.first().map(|&b| (b >> 1) & 0x3F)
}

#[inline]
pub fn is_hevc_irap_type(nal_type: u8) -> bool {
    (16..=21).contains(&nal_type)
}

/// Converts a length-prefixed HEVC HVCC access unit into Annex-B format.
pub fn hvcc_sample_to_annexb(
    sample: &[u8],
    hvcc: &HvccConfig,
    inject_param_sets_on_irap: bool,
) -> Option<Vec<u8>> {
    let nalus = iter_length_prefixed_nalus(sample, hvcc.nal_length_size)?;
    let has_irap = nalus
        .iter()
        .any(|n| hevc_nal_type(n).is_some_and(is_hevc_irap_type));
    let has_vps = nalus.iter().any(|n| hevc_nal_type(n) == Some(HEVC_NAL_VPS));
    let has_sps = nalus.iter().any(|n| hevc_nal_type(n) == Some(HEVC_NAL_SPS));
    let has_pps = nalus.iter().any(|n| hevc_nal_type(n) == Some(HEVC_NAL_PPS));
    let need_inject = inject_param_sets_on_irap && has_irap && (!has_vps || !has_sps || !has_pps);

    let mut out = Vec::with_capacity(
        sample
            .len()
            .saturating_add(nalus.len().saturating_mul(4)),
    );
    let mut injected = !need_inject;

    for nalu in nalus {
        let nt = hevc_nal_type(nalu);
        if !injected && nt != Some(HEVC_NAL_AUD) {
            if !has_vps {
                for vps in &hvcc.vps_list {
                    out.extend_from_slice(ANNEXB_START_CODE_4);
                    out.extend_from_slice(vps);
                }
            }
            if !has_sps {
                for sps in &hvcc.sps_list {
                    out.extend_from_slice(ANNEXB_START_CODE_4);
                    out.extend_from_slice(sps);
                }
            }
            if !has_pps {
                for pps in &hvcc.pps_list {
                    out.extend_from_slice(ANNEXB_START_CODE_4);
                    out.extend_from_slice(pps);
                }
            }
            injected = true;
        }
        out.extend_from_slice(ANNEXB_START_CODE_4);
        out.extend_from_slice(nalu);
    }

    Some(out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnnexbHevcToHvccResult {
    pub data: Vec<u8>,
    pub is_keyframe: bool,
    pub vps_list: Vec<Vec<u8>>,
    pub sps_list: Vec<Vec<u8>>,
    pub pps_list: Vec<Vec<u8>>,
}

/// Converts an HEVC Annex-B access unit into length-prefixed HVCC format.
pub fn annexb_hevc_to_hvcc_sample(
    annexb: &[u8],
    nal_length_size: u8,
    strip_param_sets: bool,
) -> Option<AnnexbHevcToHvccResult> {
    if !matches!(nal_length_size, 1 | 2 | 4) {
        return None;
    }
    let nalus = split_annexb_nalus(annexb);
    let mut data = Vec::with_capacity(annexb.len().saturating_add(nalus.len()));
    let mut is_keyframe = false;
    let mut vps_list = Vec::new();
    let mut sps_list = Vec::new();
    let mut pps_list = Vec::new();

    for nalu in nalus {
        let Some(nt) = hevc_nal_type(nalu) else {
            continue;
        };
        match nt {
            HEVC_NAL_VPS => {
                if vps_list.len() < MAX_PARAM_SETS {
                    vps_list.push(nalu.to_vec());
                }
                if strip_param_sets {
                    continue;
                }
            }
            HEVC_NAL_SPS => {
                if sps_list.len() < MAX_PARAM_SETS {
                    sps_list.push(nalu.to_vec());
                }
                if strip_param_sets {
                    continue;
                }
            }
            HEVC_NAL_PPS => {
                if pps_list.len() < MAX_PARAM_SETS {
                    pps_list.push(nalu.to_vec());
                }
                if strip_param_sets {
                    continue;
                }
            }
            HEVC_NAL_AUD if strip_param_sets => continue,
            other if is_hevc_irap_type(other) => is_keyframe = true,
            _ => {}
        }
        write_length_prefix(&mut data, nal_length_size, nalu.len())?;
        data.extend_from_slice(nalu);
    }

    Some(AnnexbHevcToHvccResult {
        data,
        is_keyframe,
        vps_list,
        sps_list,
        pps_list,
    })
}
