//! Input-only streaming MPEG Transport Stream (`.ts`, `.mts`, `.m2ts`) rescue demuxer.

use std::collections::VecDeque;
use std::io::{Read, Seek, SeekFrom};

use crate::engines::video::nal_bitstream::{
    is_hevc_irap_type, parse_h264_sps, split_annexb_nalus, H264_NAL_AUD, H264_NAL_IDR,
    H264_NAL_PPS, H264_NAL_SEI, H264_NAL_SPS, HEVC_NAL_AUD, HEVC_NAL_PPS, HEVC_NAL_SPS,
    HEVC_NAL_VPS,
};
use crate::engines::video::{
    AudioTrackConfig, DemuxedPacket, TrackKind, VideoContainerInfo, VideoConversionContext,
    VideoDemuxStream, VideoDemuxer, VideoMediaSource, VideoTrackConfig,
};
use crate::error::{ToolkitError, ToolkitResult};
use crate::formats::{AudioCodecSummary, VideoCodecId, VideoFormat};

const TS_PACKET_SIZE: usize = 188;
const M2TS_PACKET_SIZE: usize = 192;
const TS_SYNC_BYTE: u8 = 0x47;
const TS_MIN_CONSECUTIVE_PACKETS: usize = 5;
const TS_SCAN_WINDOW_BYTES: usize = 4_096;
const TS_READ_BUF_BYTES: usize = 64 * 1024;
const TS_RESYNC_LIMIT_BYTES: usize = 64 * 1024;

const MAX_HEAD_PROBE_BYTES: usize = 4 * 1024 * 1024;
const MAX_TAIL_PROBE_BYTES: usize = 256 * 1024;
const MAX_PES_PACKET_BYTES: usize = 16 * 1024 * 1024;
const MAX_ADTS_BUF_BYTES: usize = 256 * 1024;
const MAX_PSI_SECTION_BYTES: usize = 4_096;
const MAX_MPEG_AUDIO_BUF_BYTES: usize = 256 * 1024;

const PTS_MOD_33: i64 = 1i64 << 33;
const PTS_HALF_33: i64 = 1i64 << 32;
const PTS_MASK_33: u64 = (1u64 << 33) - 1;
const DEFAULT_TS_TIMESCALE: u32 = 90_000;

const MPEG4_SAMPLE_RATES: [u32; 13] = [
    96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025, 8_000,
    7_350,
];

pub struct TsDemuxer;

impl VideoDemuxer for TsDemuxer {
    fn format(&self) -> VideoFormat {
        VideoFormat::Ts
    }

    fn open(
        &self,
        input: Box<dyn VideoMediaSource>,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn VideoDemuxStream>> {
        open_ts_demuxer(input, ctx)
    }
}

// ---------------------------------------------------------------------------
// Sync detection & buffered packet reader
// ---------------------------------------------------------------------------

fn is_valid_ts_header(ts: &[u8]) -> bool {
    ts.len() >= 4
        && ts[0] == TS_SYNC_BYTE
        && (ts[1] & 0x80) == 0
        && (ts[3] & 0xC0) == 0
        && ((ts[3] >> 4) & 0x03) != 0b00
}

fn read_up_to<R: Read + ?Sized>(reader: &mut R, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut total = 0usize;
    while total < buf.len() {
        match reader.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(total)
}

fn detect_ts_layout<R: Read + Seek + ?Sized>(
    reader: &mut R,
    stream_end: u64,
) -> Option<(u64, usize, usize)> {
    reader.seek(SeekFrom::Start(0)).ok()?;
    let mut probe = vec![0u8; TS_SCAN_WINDOW_BYTES + TS_MIN_CONSECUTIVE_PACKETS * M2TS_PACKET_SIZE];
    let n = read_up_to(reader, &mut probe).ok()?;
    probe.truncate(n);
    if probe.is_empty() {
        return None;
    }

    let scan_limit = TS_SCAN_WINDOW_BYTES.min(probe.len());
    for offset in 0..scan_limit {
        let end_188 = offset.saturating_add(TS_MIN_CONSECUTIVE_PACKETS * TS_PACKET_SIZE);
        if end_188 <= probe.len()
            && (0..TS_MIN_CONSECUTIVE_PACKETS)
                .all(|k| is_valid_ts_header(&probe[offset + k * TS_PACKET_SIZE..]))
        {
            return Some((offset as u64, TS_PACKET_SIZE, 0));
        }
        let end_192 = offset.saturating_add(TS_MIN_CONSECUTIVE_PACKETS * M2TS_PACKET_SIZE);
        if end_192 <= probe.len()
            && (0..TS_MIN_CONSECUTIVE_PACKETS)
                .all(|k| is_valid_ts_header(&probe[offset + 4 + k * M2TS_PACKET_SIZE..]))
        {
            return Some((offset as u64, M2TS_PACKET_SIZE, 4));
        }
    }

    // Small exact-multiple streams (2..4 packets).
    for &(packet_size, sync_shift) in &[(TS_PACKET_SIZE, 0usize), (M2TS_PACKET_SIZE, 4usize)] {
        if stream_end >= (2 * packet_size) as u64
            && stream_end.is_multiple_of(packet_size as u64)
            && probe.len() >= 2 * packet_size
        {
            let count = (probe.len() / packet_size).min(TS_MIN_CONSECUTIVE_PACKETS);
            if count >= 2
                && (0..count).all(|k| is_valid_ts_header(&probe[sync_shift + k * packet_size..]))
            {
                return Some((0, packet_size, sync_shift));
            }
        }
    }

    None
}

fn ts_packet_payload(ts: &[u8; TS_PACKET_SIZE]) -> Option<&[u8]> {
    let afc = (ts[3] >> 4) & 0x03;
    match afc {
        0b01 => Some(&ts[4..TS_PACKET_SIZE]),
        0b11 => {
            let af_len = ts[4] as usize;
            let start = 5usize.checked_add(af_len)?;
            (start < TS_PACKET_SIZE).then(|| &ts[start..TS_PACKET_SIZE])
        }
        _ => None,
    }
}

struct TsPacketReader {
    input: Box<dyn VideoMediaSource>,
    packet_size: usize,
    sync_shift: usize,
    buf: Vec<u8>,
    pos: usize,
    filled: usize,
    eof: bool,
}

impl TsPacketReader {
    fn new(input: Box<dyn VideoMediaSource>, packet_size: usize, sync_shift: usize) -> Self {
        Self {
            input,
            packet_size,
            sync_shift,
            buf: vec![0u8; TS_READ_BUF_BYTES],
            pos: 0,
            filled: 0,
            eof: false,
        }
    }

    fn rewind_to(&mut self, offset: u64) -> ToolkitResult<()> {
        self.input.seek(SeekFrom::Start(offset))?;
        self.pos = 0;
        self.filled = 0;
        self.eof = false;
        Ok(())
    }

    fn ensure_bytes(&mut self, min_needed: usize) -> ToolkitResult<bool> {
        while self.filled.saturating_sub(self.pos) < min_needed {
            if self.eof {
                return Ok(false);
            }
            if self.pos > 0 {
                let rem = self.filled.saturating_sub(self.pos);
                self.buf.copy_within(self.pos..self.filled, 0);
                self.pos = 0;
                self.filled = rem;
            }
            if self.filled >= self.buf.len() {
                return Ok(false);
            }
            let n = read_up_to(self.input.as_mut(), &mut self.buf[self.filled..])?;
            if n == 0 {
                self.eof = true;
                return Ok(self.filled.saturating_sub(self.pos) >= min_needed);
            }
            self.filled += n;
        }
        Ok(true)
    }

    fn next_packet(
        &mut self,
        cancel: &crate::engines::CancellationToken,
    ) -> ToolkitResult<Option<[u8; TS_PACKET_SIZE]>> {
        let mut skipped = 0usize;
        loop {
            cancel.check()?;
            if !self.ensure_bytes(self.packet_size)? {
                return Ok(None);
            }
            let sync_idx = self.pos + self.sync_shift;
            if self.buf[sync_idx] == TS_SYNC_BYTE {
                let mut pkt = [0u8; TS_PACKET_SIZE];
                pkt.copy_from_slice(&self.buf[sync_idx..sync_idx + TS_PACKET_SIZE]);
                let tei = (pkt[1] & 0x80) != 0;
                let tsc = (pkt[3] >> 6) & 0x03;
                let afc = (pkt[3] >> 4) & 0x03;
                if !tei && tsc == 0 && afc != 0b00 {
                    self.pos += self.packet_size;
                    return Ok(Some(pkt));
                }
                // If the next stride boundary also holds a sync byte, skip only this bad packet.
                let avail = self.filled.saturating_sub(self.pos);
                if avail < 2 * self.packet_size
                    || self.buf[sync_idx + self.packet_size] == TS_SYNC_BYTE
                {
                    self.pos += self.packet_size;
                    skipped = skipped.saturating_add(self.packet_size);
                    if skipped > TS_RESYNC_LIMIT_BYTES {
                        return Ok(None);
                    }
                    continue;
                }
            }

            // Resync across mid-stream transport dropouts.
            let _ = self.ensure_bytes(2 * self.packet_size);
            let avail = self.filled.saturating_sub(self.pos);
            let mut found = None;
            if avail >= self.packet_size {
                let search_end = avail.saturating_sub(self.packet_size);
                for rel in 1..=search_end {
                    let s0 = self.pos + rel + self.sync_shift;
                    if s0 + TS_PACKET_SIZE > self.filled {
                        break;
                    }
                    if !is_valid_ts_header(&self.buf[s0..s0 + 4]) {
                        continue;
                    }
                    let s1 = s0 + self.packet_size;
                    if s1 + 4 <= self.filled {
                        if is_valid_ts_header(&self.buf[s1..s1 + 4]) {
                            found = Some(rel);
                            break;
                        }
                    } else if self.eof {
                        found = Some(rel);
                        break;
                    }
                }
            }

            match found {
                Some(rel) => {
                    self.pos += rel;
                    skipped = skipped.saturating_add(rel);
                    if skipped > TS_RESYNC_LIMIT_BYTES {
                        return Ok(None);
                    }
                }
                None => {
                    let advance = avail.saturating_sub(self.packet_size.saturating_sub(1)).max(1);
                    self.pos = self.pos.saturating_add(advance).min(self.filled);
                    skipped = skipped.saturating_add(advance);
                    if skipped > TS_RESYNC_LIMIT_BYTES {
                        return Ok(None);
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// PSI (PAT / PMT) assembly & parsing
// ---------------------------------------------------------------------------

#[derive(Default)]
struct PsiAssembler {
    buf: Vec<u8>,
    active: bool,
}

impl PsiAssembler {
    fn push(&mut self, pusi: bool, payload: &[u8]) -> Option<Vec<u8>> {
        if payload.is_empty() {
            return None;
        }
        let data = if pusi {
            let ptr = payload[0] as usize;
            let start = 1usize.checked_add(ptr)?;
            if start > payload.len() {
                self.buf.clear();
                self.active = false;
                return None;
            }
            self.buf.clear();
            self.active = true;
            &payload[start..]
        } else {
            if !self.active {
                return None;
            }
            payload
        };

        let remaining = MAX_PSI_SECTION_BYTES.saturating_sub(self.buf.len());
        let take = data.len().min(remaining);
        self.buf.extend_from_slice(&data[..take]);
        if self.buf.len() < 3 {
            return None;
        }
        let section_len = (((self.buf[1] & 0x0F) as usize) << 8) | (self.buf[2] as usize);
        let total_len = 3usize.saturating_add(section_len);
        if total_len > MAX_PSI_SECTION_BYTES {
            self.buf.clear();
            self.active = false;
            return None;
        }
        if self.buf.len() >= total_len {
            let out = self.buf[..total_len].to_vec();
            self.buf.clear();
            self.active = false;
            return Some(out);
        }
        None
    }
}

fn parse_pat_section(sec: &[u8]) -> Option<u16> {
    if sec.len() < 12 || sec[0] != 0x00 {
        return None;
    }
    let section_len = (((sec[1] & 0x0F) as usize) << 8) | (sec[2] as usize);
    if section_len < 9 {
        return None;
    }
    let end = (3 + section_len).min(sec.len()).saturating_sub(4);
    let mut idx = 8usize;
    while idx + 4 <= end {
        let program_number = u16::from_be_bytes([sec[idx], sec[idx + 1]]);
        let pmt_pid = u16::from_be_bytes([sec[idx + 2], sec[idx + 3]]) & 0x1FFF;
        if program_number != 0 && pmt_pid != 0 {
            return Some(pmt_pid);
        }
        idx += 4;
    }
    None
}

#[derive(Debug, Default)]
struct PmtInfo {
    video: Option<(u16, VideoCodecId)>,
    unsupported_video: Option<String>,
    audio: Option<(u16, AudioCodecSummary, u8)>, // (pid, codec, stream_type)
}

fn parse_pmt_section(sec: &[u8]) -> PmtInfo {
    let mut info = PmtInfo::default();
    if sec.len() < 16 || sec[0] != 0x02 {
        return info;
    }
    let section_len = (((sec[1] & 0x0F) as usize) << 8) | (sec[2] as usize);
    if section_len < 13 {
        return info;
    }
    let end = (3 + section_len).min(sec.len()).saturating_sub(4);
    let prog_info_len = (((sec[10] & 0x0F) as usize) << 8) | (sec[11] as usize);
    let mut idx = 12usize.saturating_add(prog_info_len);

    while idx + 5 <= end {
        let stream_type = sec[idx];
        let elem_pid = (((sec[idx + 1] & 0x1F) as u16) << 8) | (sec[idx + 2] as u16);
        let es_info_len = (((sec[idx + 3] & 0x0F) as usize) << 8) | (sec[idx + 4] as usize);

        match stream_type {
            0x1B if info.video.is_none() => info.video = Some((elem_pid, VideoCodecId::H264)),
            0x24 if info.video.is_none() => info.video = Some((elem_pid, VideoCodecId::Hevc)),
            0x01 if info.unsupported_video.is_none() => {
                info.unsupported_video = Some("MPEG-1".to_string());
            }
            0x02 if info.unsupported_video.is_none() => {
                info.unsupported_video = Some("MPEG-2".to_string());
            }
            0x10 if info.unsupported_video.is_none() => {
                info.unsupported_video = Some("MPEG-4 Visual".to_string());
            }
            0xEA if info.unsupported_video.is_none() => {
                info.unsupported_video = Some("VC-1".to_string());
            }
            0x0F | 0x11 if info.audio.is_none() => {
                info.audio = Some((elem_pid, AudioCodecSummary::Aac, stream_type));
            }
            0x03 | 0x04 if info.audio.is_none() => {
                info.audio = Some((elem_pid, AudioCodecSummary::Mp3, stream_type));
            }
            0x81 if info.audio.is_none() => {
                info.audio = Some((
                    elem_pid,
                    AudioCodecSummary::Other("AC-3".to_string()),
                    stream_type,
                ));
            }
            _ => {}
        }

        idx = idx.saturating_add(5).saturating_add(es_info_len);
    }

    info
}

// ---------------------------------------------------------------------------
// PES parsing & 33-bit 90 kHz PTS/DTS wrap-around unwrapping
// ---------------------------------------------------------------------------

fn decode_ts_33(b: &[u8]) -> Option<u64> {
    if b.len() < 5 {
        return None;
    }
    if (b[0] & 0x01) != 1 || (b[2] & 0x01) != 1 || (b[4] & 0x01) != 1 {
        return None;
    }
    Some(
        (((b[0] >> 1) as u64 & 0x07) << 30)
            | ((b[1] as u64) << 22)
            | (((b[2] >> 1) as u64) << 15)
            | ((b[3] as u64) << 7)
            | ((b[4] >> 1) as u64),
    )
}

struct ParsedPes<'a> {
    raw_pts: Option<u64>,
    raw_dts: Option<u64>,
    payload: &'a [u8],
}

fn parse_pes_packet(pes: &[u8]) -> Option<ParsedPes<'_>> {
    if pes.len() < 9 || pes[0..3] != [0x00, 0x00, 0x01] {
        return None;
    }
    let stream_id = pes[3];
    if matches!(
        stream_id,
        0xBC | 0xBE | 0xBF | 0xF0 | 0xF1 | 0xFF | 0xF2 | 0xF8
    ) {
        return None;
    }
    let pes_packet_len = u16::from_be_bytes([pes[4], pes[5]]) as usize;
    let pts_dts_flags = (pes[7] >> 6) & 0x03;
    let hdr_len = pes[8] as usize;
    let payload_start = 9usize.checked_add(hdr_len)?;
    if payload_start > pes.len() {
        return None;
    }
    let payload_end = if pes_packet_len > 0 {
        6usize.saturating_add(pes_packet_len).min(pes.len())
    } else {
        pes.len()
    };
    if payload_end < payload_start {
        return None;
    }
    let raw_pts = if (pts_dts_flags & 0x02) != 0 && hdr_len >= 5 {
        decode_ts_33(pes.get(9..14)?)
    } else {
        None
    };
    let raw_dts = if pts_dts_flags == 0x03 && hdr_len >= 10 {
        decode_ts_33(pes.get(14..19)?)
    } else {
        None
    };
    Some(ParsedPes {
        raw_pts,
        raw_dts,
        payload: &pes[payload_start..payload_end],
    })
}

fn unwrap_33bit(raw: u64, anchor: i64) -> i64 {
    let raw_i = (raw & PTS_MASK_33) as i64;
    let mut delta = raw_i - anchor.rem_euclid(PTS_MOD_33);
    if delta < -PTS_HALF_33 {
        delta += PTS_MOD_33;
    } else if delta > PTS_HALF_33 {
        delta -= PTS_MOD_33;
    }
    anchor.saturating_add(delta)
}

fn ticks_to_us(ticks: i64, base_ticks: i64) -> i64 {
    let rel = (ticks as i128).saturating_sub(base_ticks as i128);
    (rel.saturating_mul(1_000_000) / (DEFAULT_TS_TIMESCALE as i128))
        .clamp(i64::MIN as i128, i64::MAX as i128) as i64
}

#[derive(Default)]
struct PtsUnwrapper {
    last_dts: Option<i64>,
}

impl PtsUnwrapper {
    fn unwrap_pts_dts(
        &mut self,
        raw_pts: u64,
        raw_dts: Option<u64>,
        fallback_anchor: i64,
    ) -> (i64, i64) {
        let anchor = self.last_dts.unwrap_or(fallback_anchor);
        let dts = match raw_dts {
            Some(rd) => unwrap_33bit(rd, anchor),
            None => unwrap_33bit(raw_pts, anchor),
        };
        self.last_dts = Some(dts);
        let pts = unwrap_33bit(raw_pts, dts);
        (pts, dts)
    }
}

struct PesAccumulator {
    buf: Vec<u8>,
    expected_total: Option<usize>,
    active: bool,
}

impl PesAccumulator {
    fn new() -> Self {
        Self {
            buf: Vec::new(),
            expected_total: None,
            active: false,
        }
    }

    fn push_ts_payload(
        &mut self,
        pusi: bool,
        payload: &[u8],
    ) -> ToolkitResult<Vec<Vec<u8>>> {
        let mut completed = Vec::new();
        if pusi {
            if self.active && !self.buf.is_empty() {
                completed.push(core::mem::take(&mut self.buf));
            }
            self.buf.clear();
            self.expected_total = None;
            self.active = true;
        }
        if !self.active || payload.is_empty() {
            return Ok(completed);
        }
        if self.buf.len().saturating_add(payload.len()) > MAX_PES_PACKET_BYTES {
            return Err(ToolkitError::MalformedVideo {
                format: VideoFormat::Ts,
                reason: "PES packet exceeds safety limit (16 MiB).".to_string(),
            });
        }
        self.buf.extend_from_slice(payload);
        if self.expected_total.is_none() && self.buf.len() >= 6 && self.buf[0..3] == [0, 0, 1] {
            let len = u16::from_be_bytes([self.buf[4], self.buf[5]]) as usize;
            if len > 0 {
                self.expected_total = Some(6usize.saturating_add(len));
            }
        }
        if let Some(total) = self.expected_total {
            if self.buf.len() >= total {
                completed.push(core::mem::take(&mut self.buf));
                self.expected_total = None;
                self.active = false;
            }
        }
        Ok(completed)
    }

    fn flush(&mut self) -> Option<Vec<u8>> {
        if self.active && !self.buf.is_empty() {
            self.expected_total = None;
            self.active = false;
            Some(core::mem::take(&mut self.buf))
        } else {
            self.buf.clear();
            self.expected_total = None;
            self.active = false;
            None
        }
    }
}

// ---------------------------------------------------------------------------
// ADTS AAC & MPEG Audio header helpers
// ---------------------------------------------------------------------------

struct AdtsHeader {
    header_len: usize,
    frame_len: usize,
    sample_rate_hz: u32,
    channels: u8,
    asc: Vec<u8>,
}

fn parse_adts_header(bytes: &[u8]) -> Option<AdtsHeader> {
    if bytes.len() < 7 || bytes[0] != 0xFF || (bytes[1] & 0xF6) != 0xF0 {
        return None;
    }
    let protection_absent = (bytes[1] & 0x01) != 0;
    let header_len = if protection_absent { 7 } else { 9 };
    let profile = (bytes[2] >> 6) & 0x03;
    let aot = profile + 1;
    let sf_idx = (bytes[2] >> 2) & 0x0F;
    let sample_rate_hz = *MPEG4_SAMPLE_RATES.get(sf_idx as usize)?;
    let ch_cfg = ((bytes[2] & 0x01) << 2) | ((bytes[3] >> 6) & 0x03);
    let channels = match ch_cfg {
        1..=6 => ch_cfg,
        7 => 8,
        _ => 2,
    };
    let frame_len =
        (((bytes[3] & 0x03) as usize) << 11) | ((bytes[4] as usize) << 3) | ((bytes[5] >> 5) as usize);
    if frame_len <= header_len || frame_len > 8_191 {
        return None;
    }
    let asc = vec![
        (aot << 3) | (sf_idx >> 1),
        ((sf_idx & 0x01) << 7) | (ch_cfg << 3),
    ];
    Some(AdtsHeader {
        header_len,
        frame_len,
        sample_rate_hz,
        channels,
        asc,
    })
}

fn find_first_adts(bytes: &[u8]) -> Option<AdtsHeader> {
    for i in 0..bytes.len().saturating_sub(6) {
        if let Some(hdr) = parse_adts_header(&bytes[i..]) {
            return Some(hdr);
        }
    }
    None
}

fn parse_mpeg_audio_frame_header(bytes: &[u8]) -> Option<(usize, u32, u8)> {
    if bytes.len() < 4 || bytes[0] != 0xFF || (bytes[1] & 0xE0) != 0xE0 {
        return None;
    }
    let ver_bits = (bytes[1] >> 3) & 0x03;
    let layer_bits = (bytes[1] >> 1) & 0x03;
    let bitrate_idx = (bytes[2] >> 4) & 0x0F;
    let sr_idx = (bytes[2] >> 2) & 0x03;
    let padding = ((bytes[2] >> 1) & 0x01) as usize;
    let ch_mode = (bytes[3] >> 6) & 0x03;
    if ver_bits == 1 || layer_bits == 0 || bitrate_idx == 0 || bitrate_idx == 15 || sr_idx == 3 {
        return None;
    }

    let base_sr = match sr_idx {
        0 => 44_100u32,
        1 => 48_000,
        2 => 32_000,
        _ => return None,
    };
    let sample_rate_hz = match ver_bits {
        3 => base_sr,     // MPEG 1
        2 => base_sr / 2, // MPEG 2
        0 => base_sr / 4, // MPEG 2.5
        _ => return None,
    };
    let channels = if ch_mode == 3 { 1 } else { 2 };

    let kbps = match (ver_bits, layer_bits) {
        (3, 3) => [0, 32, 64, 96, 128, 160, 192, 224, 256, 288, 320, 352, 384, 416, 448, 0]
            [bitrate_idx as usize],
        (3, 2) => [0, 32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 0]
            [bitrate_idx as usize],
        (3, 1) => [0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 0]
            [bitrate_idx as usize],
        (_, 3) => [0, 32, 48, 56, 64, 80, 96, 112, 128, 144, 160, 176, 192, 224, 256, 0]
            [bitrate_idx as usize],
        (_, _) => [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160, 0]
            [bitrate_idx as usize],
    };
    if kbps == 0 {
        return None;
    }
    let bitrate_bps = kbps * 1_000;
    let frame_len = if layer_bits == 3 {
        ((12 * bitrate_bps / sample_rate_hz) + padding as u32) as usize * 4
    } else if layer_bits == 1 && ver_bits != 3 {
        ((72 * bitrate_bps / sample_rate_hz) + padding as u32) as usize
    } else {
        ((144 * bitrate_bps / sample_rate_hz) + padding as u32) as usize
    };
    (4..=4_096).contains(&frame_len).then_some((frame_len, sample_rate_hz, channels))
}

fn find_first_mpeg_audio(bytes: &[u8]) -> Option<(u32, u8)> {
    for i in 0..bytes.len().saturating_sub(3) {
        if let Some((_, sr, ch)) = parse_mpeg_audio_frame_header(&bytes[i..]) {
            return Some((sr, ch));
        }
    }
    None
}

// ---------------------------------------------------------------------------
// TS Demux Stream
// ---------------------------------------------------------------------------

struct TsDemuxStream {
    reader: TsPacketReader,
    info: VideoContainerInfo,
    video_pid: u16,
    video_codec: VideoCodecId,
    video_default_dur_us: Option<u64>,
    audio_pid: Option<u16>,
    audio_codec: Option<AudioCodecSummary>,
    audio_stream_type: u8,
    audio_sample_rate_hz: u32,
    base_ticks: i64,
    video_pes: PesAccumulator,
    audio_pes: PesAccumulator,
    video_pts: PtsUnwrapper,
    audio_pts: PtsUnwrapper,
    // Annex-B AU assembly state
    pending_au: Vec<u8>,
    pending_au_has_vcl: bool,
    pending_au_is_keyframe: bool,
    pending_au_pts_us: i64,
    pending_au_dts_us: i64,
    pending_au_has_ts: bool,
    // ADTS AAC frame splitting state
    adts_buf: Vec<u8>,
    adts_anchor_pts_us: Option<i64>,
    adts_frames_since_anchor: u64,
    // MPEG audio frame splitting state
    mpeg_buf: Vec<u8>,
    mpeg_anchor_pts_us: Option<i64>,
    mpeg_frames_since_anchor: u64,
    ready: VecDeque<DemuxedPacket>,
    eof: bool,
}

impl TsDemuxStream {
    fn flush_pending_au(&mut self) {
        if !self.pending_au.is_empty() && self.pending_au_has_vcl {
            self.ready.push_back(DemuxedPacket {
                track: TrackKind::Video,
                pts_us: self.pending_au_pts_us,
                dts_us: self.pending_au_dts_us,
                duration_us: self.video_default_dur_us,
                is_keyframe: self.pending_au_is_keyframe,
                data: core::mem::take(&mut self.pending_au),
            });
        } else {
            self.pending_au.clear();
        }
        self.pending_au_has_vcl = false;
        self.pending_au_is_keyframe = false;
        self.pending_au_has_ts = false;
    }

    fn process_video_pes(&mut self, pes_bytes: &[u8]) -> ToolkitResult<()> {
        let Some(parsed) = parse_pes_packet(pes_bytes) else {
            return Ok(());
        };
        let pes_ts = parsed.raw_pts.map(|raw_pts| {
            let (pts_t, dts_t) = self
                .video_pts
                .unwrap_pts_dts(raw_pts, parsed.raw_dts, self.base_ticks);
            (
                ticks_to_us(pts_t, self.base_ticks),
                ticks_to_us(dts_t, self.base_ticks),
            )
        });

        // In MPEG-TS, a new video PES carrying a timestamp starts a new access unit.
        if self.pending_au_has_vcl && pes_ts.is_some() {
            self.flush_pending_au();
        }

        let nalus = split_annexb_nalus(parsed.payload);
        for nalu in nalus {
            if nalu.is_empty() {
                continue;
            }
            let (is_vcl, is_keyframe, is_first_slice, is_new_au_delim) = match self.video_codec {
                VideoCodecId::H264 => {
                    let nt = nalu[0] & 0x1F;
                    let vcl = matches!(nt, 1..=5);
                    let kf = nt == H264_NAL_IDR;
                    let first = vcl && nalu.get(1).is_some_and(|&b| (b & 0x80) != 0);
                    let delim = matches!(nt, H264_NAL_SEI | H264_NAL_SPS | H264_NAL_PPS | H264_NAL_AUD);
                    (vcl, kf, first, delim)
                }
                VideoCodecId::Hevc => {
                    let nt = (nalu[0] >> 1) & 0x3F;
                    let vcl = nt <= 31;
                    let kf = is_hevc_irap_type(nt);
                    let first = vcl && nalu.get(2).is_some_and(|&b| (b & 0x80) != 0);
                    let delim = matches!(
                        nt,
                        HEVC_NAL_VPS | HEVC_NAL_SPS | HEVC_NAL_PPS | HEVC_NAL_AUD | 39 | 40
                    );
                    (vcl, kf, first, delim)
                }
                _ => (true, false, false, false),
            };

            if self.pending_au_has_vcl && (is_new_au_delim || is_first_slice) {
                self.flush_pending_au();
            }

            if let Some((pts_us, dts_us)) = pes_ts {
                if !self.pending_au_has_ts || (is_vcl && !self.pending_au_has_vcl) {
                    self.pending_au_pts_us = pts_us;
                    self.pending_au_dts_us = dts_us;
                    self.pending_au_has_ts = true;
                }
            }

            if self.pending_au.len().saturating_add(4).saturating_add(nalu.len())
                > MAX_PES_PACKET_BYTES
            {
                return Err(ToolkitError::MalformedVideo {
                    format: VideoFormat::Ts,
                    reason: "MPEG-TS video access unit exceeds safety limit.".to_string(),
                });
            }
            self.pending_au.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
            self.pending_au.extend_from_slice(nalu);
            if is_vcl {
                self.pending_au_has_vcl = true;
            }
            if is_keyframe {
                self.pending_au_is_keyframe = true;
            }
        }
        Ok(())
    }

    fn drain_adts_frames(&mut self, flush_all: bool) {
        let _ = flush_all;
        loop {
            if self.adts_buf.len() < 7 {
                break;
            }
            if self.adts_buf[0] != 0xFF || (self.adts_buf[1] & 0xF6) != 0xF0 {
                if let Some(pos) = self
                    .adts_buf
                    .windows(2)
                    .position(|w| w[0] == 0xFF && (w[1] & 0xF6) == 0xF0)
                {
                    self.adts_buf.drain(..pos);
                } else {
                    let keep = self.adts_buf.last() == Some(&0xFF);
                    self.adts_buf.clear();
                    if keep {
                        self.adts_buf.push(0xFF);
                    }
                    break;
                }
                continue;
            }

            let Some(hdr) = parse_adts_header(&self.adts_buf) else {
                self.adts_buf.drain(..1);
                continue;
            };
            if self.adts_buf.len() < hdr.frame_len {
                break;
            }
            let frame_bytes: Vec<u8> = self.adts_buf.drain(..hdr.frame_len).collect();
            let raw_aac = frame_bytes[hdr.header_len..].to_vec();
            let sr = hdr.sample_rate_hz.max(1);
            let anchor = self.adts_anchor_pts_us.unwrap_or(0);
            let offset_us = ((self.adts_frames_since_anchor as i128)
                .saturating_mul(1_024)
                .saturating_mul(1_000_000)
                / (sr as i128)) as i64;
            let pts_us = anchor.saturating_add(offset_us);
            let dur_us = ((1_024u128).saturating_mul(1_000_000) / (sr as u128)) as u64;
            self.adts_frames_since_anchor = self.adts_frames_since_anchor.saturating_add(1);

            self.ready.push_back(DemuxedPacket {
                track: TrackKind::Audio,
                pts_us,
                dts_us: pts_us,
                duration_us: Some(dur_us),
                is_keyframe: true,
                data: raw_aac,
            });
        }
    }

    fn drain_mpeg_audio_frames(&mut self, flush_tail: bool) {
        loop {
            if self.mpeg_buf.len() < 4 {
                break;
            }
            if let Some((frame_len, sr, _ch)) = parse_mpeg_audio_frame_header(&self.mpeg_buf) {
                if self.mpeg_buf.len() < frame_len {
                    break;
                }
                let data: Vec<u8> = self.mpeg_buf.drain(..frame_len).collect();
                let anchor = self.mpeg_anchor_pts_us.unwrap_or(0);
                let spf = if sr >= 32_000 { 1_152i128 } else { 576i128 };
                let offset_us = ((self.mpeg_frames_since_anchor as i128)
                    .saturating_mul(spf)
                    .saturating_mul(1_000_000)
                    / (sr.max(1) as i128)) as i64;
                let pts_us = anchor.saturating_add(offset_us);
                let dur_us = ((spf as u128).saturating_mul(1_000_000) / (sr.max(1) as u128)) as u64;
                self.mpeg_frames_since_anchor = self.mpeg_frames_since_anchor.saturating_add(1);

                self.ready.push_back(DemuxedPacket {
                    track: TrackKind::Audio,
                    pts_us,
                    dts_us: pts_us,
                    duration_us: Some(dur_us),
                    is_keyframe: true,
                    data,
                });
            } else if let Some(pos) = self.mpeg_buf[1..]
                .windows(2)
                .position(|w| w[0] == 0xFF && (w[1] & 0xE0) == 0xE0)
            {
                self.mpeg_buf.drain(..pos + 1);
            } else {
                if flush_tail {
                    self.mpeg_buf.clear();
                } else {
                    let keep = self.mpeg_buf.last() == Some(&0xFF);
                    self.mpeg_buf.clear();
                    if keep {
                        self.mpeg_buf.push(0xFF);
                    }
                }
                break;
            }
        }
    }

    fn process_audio_pes(&mut self, pes_bytes: &[u8]) {
        let Some(parsed) = parse_pes_packet(pes_bytes) else {
            return;
        };
        let pes_ts = parsed.raw_pts.map(|raw_pts| {
            let (pts_t, _) = self
                .audio_pts
                .unwrap_pts_dts(raw_pts, parsed.raw_dts, self.base_ticks);
            ticks_to_us(pts_t, self.base_ticks)
        });

        match self.audio_codec {
            Some(AudioCodecSummary::Aac) if self.audio_stream_type == 0x0F => {
                if self.adts_buf.is_empty() {
                    if let Some(pts_us) = pes_ts {
                        self.adts_anchor_pts_us = Some(pts_us);
                        self.adts_frames_since_anchor = 0;
                    }
                }
                let avail = MAX_ADTS_BUF_BYTES.saturating_sub(self.adts_buf.len());
                let take = parsed.payload.len().min(avail);
                self.adts_buf.extend_from_slice(&parsed.payload[..take]);
                self.drain_adts_frames(false);
            }
            Some(AudioCodecSummary::Mp3) => {
                if self.mpeg_buf.is_empty() {
                    if let Some(pts_us) = pes_ts {
                        self.mpeg_anchor_pts_us = Some(pts_us);
                        self.mpeg_frames_since_anchor = 0;
                    }
                }
                let avail = MAX_MPEG_AUDIO_BUF_BYTES.saturating_sub(self.mpeg_buf.len());
                let take = parsed.payload.len().min(avail);
                self.mpeg_buf.extend_from_slice(&parsed.payload[..take]);
                self.drain_mpeg_audio_frames(false);
                // If no valid frame sync was found at all, forward raw payload for decoder recovery.
                if self.ready.is_empty() && !self.mpeg_buf.is_empty() && self.audio_sample_rate_hz > 0
                {
                    if let Some(pts_us) = pes_ts {
                        if find_first_mpeg_audio(&self.mpeg_buf).is_none() {
                            self.ready.push_back(DemuxedPacket {
                                track: TrackKind::Audio,
                                pts_us,
                                dts_us: pts_us,
                                duration_us: None,
                                is_keyframe: true,
                                data: core::mem::take(&mut self.mpeg_buf),
                            });
                        }
                    }
                }
            }
            _ => {
                if !parsed.payload.is_empty() {
                    let pts_us = pes_ts.unwrap_or(0);
                    self.ready.push_back(DemuxedPacket {
                        track: TrackKind::Audio,
                        pts_us,
                        dts_us: pts_us,
                        duration_us: None,
                        is_keyframe: true,
                        data: parsed.payload.to_vec(),
                    });
                }
            }
        }
    }
}

impl VideoDemuxStream for TsDemuxStream {
    fn info(&self) -> &VideoContainerInfo {
        &self.info
    }

    fn next_packet(
        &mut self,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Option<DemuxedPacket>> {
        loop {
            ctx.cancel.check()?;
            if let Some(pkt) = self.ready.pop_front() {
                return Ok(Some(pkt));
            }
            if self.eof {
                return Ok(None);
            }

            let Some(ts) = self.reader.next_packet(ctx.cancel)? else {
                self.eof = true;
                if let Some(v_pes) = self.video_pes.flush() {
                    self.process_video_pes(&v_pes)?;
                }
                self.flush_pending_au();
                if let Some(a_pes) = self.audio_pes.flush() {
                    self.process_audio_pes(&a_pes);
                }
                if self.audio_codec == Some(AudioCodecSummary::Aac) && self.audio_stream_type == 0x0F
                {
                    self.drain_adts_frames(true);
                } else if self.audio_codec == Some(AudioCodecSummary::Mp3) {
                    self.drain_mpeg_audio_frames(true);
                }
                continue;
            };

            let pusi = (ts[1] & 0x40) != 0;
            let pid = (((ts[1] & 0x1F) as u16) << 8) | (ts[2] as u16);
            if pid == 0x1FFF {
                continue;
            }
            let Some(payload) = ts_packet_payload(&ts) else {
                continue;
            };

            if pid == self.video_pid {
                let completed = self.video_pes.push_ts_payload(pusi, payload)?;
                for pes in completed {
                    self.process_video_pes(&pes)?;
                }
            } else if Some(pid) == self.audio_pid {
                let completed = self.audio_pes.push_ts_payload(pusi, payload)?;
                for pes in completed {
                    self.process_audio_pes(&pes);
                }
            }
        }
    }
}

fn scan_tail_last_pts<R: Read + Seek + ?Sized>(
    reader: &mut R,
    ts_offset: u64,
    stream_end: u64,
    packet_size: usize,
    sync_shift: usize,
    target_pid: u16,
) -> Option<u64> {
    let available = stream_end.saturating_sub(ts_offset);
    let total_packets = available / (packet_size as u64);
    let tail_packets = (MAX_TAIL_PROBE_BYTES / packet_size) as u64;
    let skip_packets = total_packets.saturating_sub(tail_packets);
    let tail_start = ts_offset.saturating_add(skip_packets.saturating_mul(packet_size as u64));
    let tail_len = stream_end
        .saturating_sub(tail_start)
        .min(MAX_TAIL_PROBE_BYTES as u64) as usize;
    if tail_len < packet_size {
        return None;
    }
    reader.seek(SeekFrom::Start(tail_start)).ok()?;
    let mut tail_buf = vec![0u8; tail_len];
    let n = read_up_to(reader, &mut tail_buf).ok()?;
    tail_buf.truncate(n);

    let mut last_pts = None;
    for chunk in tail_buf.chunks_exact(packet_size) {
        let ts = &chunk[sync_shift..sync_shift + TS_PACKET_SIZE];
        if !is_valid_ts_header(ts) {
            continue;
        }
        let pusi = (ts[1] & 0x40) != 0;
        let pid = (((ts[1] & 0x1F) as u16) << 8) | (ts[2] as u16);
        if pid == target_pid && pusi {
            let mut fixed = [0u8; TS_PACKET_SIZE];
            fixed.copy_from_slice(ts);
            if let Some(payload) = ts_packet_payload(&fixed) {
                if let Some(parsed) = parse_pes_packet(payload) {
                    if let Some(pts) = parsed.raw_pts {
                        last_pts = Some(pts);
                    }
                }
            }
        }
    }
    last_pts
}

fn open_ts_demuxer(
    mut input: Box<dyn VideoMediaSource>,
    ctx: &VideoConversionContext<'_>,
) -> ToolkitResult<Box<dyn VideoDemuxStream>> {
    ctx.cancel.check()?;
    let stream_end = input.seek(SeekFrom::End(0))?;
    let Some((ts_offset, packet_size, sync_shift)) = detect_ts_layout(input.as_mut(), stream_end)
    else {
        return Err(ToolkitError::MalformedVideo {
            format: VideoFormat::Ts,
            reason: "Missing valid MPEG-TS (188-byte) or BDAV M2TS (192-byte) sync packets."
                .to_string(),
        });
    };

    input.seek(SeekFrom::Start(ts_offset))?;
    let mut reader = TsPacketReader::new(input, packet_size, sync_shift);

    let mut pat_asm = PsiAssembler::default();
    let mut pmt_asm = PsiAssembler::default();
    let mut pmt_pid: Option<u16> = None;
    let mut pmt_info: Option<PmtInfo> = None;

    let mut probe_video_pes = PesAccumulator::new();
    let mut probe_audio_pes = PesAccumulator::new();
    let mut video_first_dts: Option<u64> = None;
    let mut video_first_pts: Option<u64> = None;
    let mut audio_first_dts: Option<u64> = None;

    let mut coded_width = 0u32;
    let mut coded_height = 0u32;
    let mut video_fps: Option<f64> = None;
    let mut aac_asc = Vec::new();
    let mut audio_sr = 0u32;
    let mut audio_ch = 0u8;
    let mut found_audio_info = false;
    let mut bytes_probed = 0usize;

    while bytes_probed < MAX_HEAD_PROBE_BYTES {
        ctx.cancel.check()?;
        let Some(ts) = reader.next_packet(ctx.cancel)? else {
            break;
        };
        bytes_probed = bytes_probed.saturating_add(packet_size);
        let pusi = (ts[1] & 0x40) != 0;
        let pid = (((ts[1] & 0x1F) as u16) << 8) | (ts[2] as u16);
        let Some(payload) = ts_packet_payload(&ts) else {
            continue;
        };

        if pmt_info.is_none() {
            if pid == 0x0000 && pmt_pid.is_none() {
                if let Some(sec) = pat_asm.push(pusi, payload) {
                    pmt_pid = parse_pat_section(&sec);
                }
            } else if Some(pid) == pmt_pid {
                if let Some(sec) = pmt_asm.push(pusi, payload) {
                    let parsed = parse_pmt_section(&sec);
                    if parsed.video.is_none() {
                        if let Some(unsupported) = parsed.unsupported_video {
                            return Err(ToolkitError::UnsupportedVideoCodec {
                                format: VideoFormat::Ts,
                                codec: unsupported,
                            });
                        }
                        return Err(ToolkitError::NoVideoTrack {
                            format: VideoFormat::Ts,
                        });
                    }
                    if parsed.audio.is_none() {
                        found_audio_info = true;
                    }
                    pmt_info = Some(parsed);
                }
            }
            continue;
        }

        let Some(ref pmt) = pmt_info else {
            continue;
        };
        if let Some((vpid, ref vcodec)) = pmt.video {
            if pid == vpid {
                if pusi && video_first_pts.is_none() {
                    if let Some(parsed) = parse_pes_packet(payload) {
                        video_first_pts = parsed.raw_pts;
                        video_first_dts = parsed.raw_dts.or(parsed.raw_pts);
                    }
                }
                if let Ok(completed) = probe_video_pes.push_ts_payload(pusi, payload) {
                    for pes in completed {
                        if coded_width == 0 && *vcodec == VideoCodecId::H264 {
                            if let Some(parsed) = parse_pes_packet(&pes) {
                                for nalu in split_annexb_nalus(parsed.payload) {
                                    if (nalu[0] & 0x1F) == 7 {
                                        if let Some(sps) = parse_h264_sps(nalu) {
                                            coded_width = sps.width;
                                            coded_height = sps.height;
                                            video_fps = sps.fps;
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        if let Some((apid, ref acodec, stype)) = pmt.audio {
            if pid == apid {
                if pusi && audio_first_dts.is_none() {
                    if let Some(parsed) = parse_pes_packet(payload) {
                        audio_first_dts = parsed.raw_dts.or(parsed.raw_pts);
                    }
                }
                if !found_audio_info {
                    if let Ok(completed) = probe_audio_pes.push_ts_payload(pusi, payload) {
                        for pes in completed {
                            if let Some(parsed) = parse_pes_packet(&pes) {
                                match acodec {
                                    AudioCodecSummary::Aac if stype == 0x0F => {
                                        if let Some(hdr) = find_first_adts(parsed.payload) {
                                            aac_asc = hdr.asc;
                                            audio_sr = hdr.sample_rate_hz;
                                            audio_ch = hdr.channels;
                                            found_audio_info = true;
                                        }
                                    }
                                    AudioCodecSummary::Mp3 => {
                                        if let Some((sr, ch)) = find_first_mpeg_audio(parsed.payload) {
                                            audio_sr = sr;
                                            audio_ch = ch;
                                            found_audio_info = true;
                                        }
                                    }
                                    _ => {
                                        found_audio_info = true;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        let got_video_info = coded_width > 0
            || !matches!(pmt.video.as_ref().map(|(_, c)| c), Some(VideoCodecId::H264));
        if got_video_info && video_first_dts.is_some() && found_audio_info {
            break;
        }
    }

    // Flush probe PES buffers in case the stream was short and had only 1 PES per PID.
    if let Some(ref pmt) = pmt_info {
        if let Some(v_pes) = probe_video_pes.flush() {
            if coded_width == 0 && matches!(pmt.video.as_ref().map(|(_, c)| c), Some(VideoCodecId::H264))
            {
                if let Some(parsed) = parse_pes_packet(&v_pes) {
                    if video_first_pts.is_none() {
                        video_first_pts = parsed.raw_pts;
                        video_first_dts = parsed.raw_dts.or(parsed.raw_pts);
                    }
                    for nalu in split_annexb_nalus(parsed.payload) {
                        if (nalu[0] & 0x1F) == 7 {
                            if let Some(sps) = parse_h264_sps(nalu) {
                                coded_width = sps.width;
                                coded_height = sps.height;
                                video_fps = sps.fps;
                                break;
                            }
                        }
                    }
                }
            }
        }
        if let Some(a_pes) = probe_audio_pes.flush() {
            if !found_audio_info {
                if let Some(parsed) = parse_pes_packet(&a_pes) {
                    if audio_first_dts.is_none() {
                        audio_first_dts = parsed.raw_dts.or(parsed.raw_pts);
                    }
                    if let Some((_, ref acodec, stype)) = pmt.audio {
                        match acodec {
                            AudioCodecSummary::Aac if stype == 0x0F => {
                                if let Some(hdr) = find_first_adts(parsed.payload) {
                                    aac_asc = hdr.asc;
                                    audio_sr = hdr.sample_rate_hz;
                                    audio_ch = hdr.channels;
                                }
                            }
                            AudioCodecSummary::Mp3 => {
                                if let Some((sr, ch)) = find_first_mpeg_audio(parsed.payload) {
                                    audio_sr = sr;
                                    audio_ch = ch;
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    }

    let Some(pmt) = pmt_info else {
        return Err(ToolkitError::MalformedVideo {
            format: VideoFormat::Ts,
            reason: "MPEG-TS stream is missing a valid PAT/PMT program table.".to_string(),
        });
    };
    let Some((video_pid, video_codec)) = pmt.video else {
        return Err(ToolkitError::NoVideoTrack {
            format: VideoFormat::Ts,
        });
    };

    // Anchor shared zero-based timeline at the earliest unwrapped initial DTS.
    let base_ticks: i64 = match (video_first_dts, audio_first_dts) {
        (Some(vd), Some(ad)) => {
            let v_i = (vd & PTS_MASK_33) as i64;
            let a_unwrapped = unwrap_33bit(ad, v_i);
            v_i.min(a_unwrapped)
        }
        (Some(vd), None) => (vd & PTS_MASK_33) as i64,
        (None, Some(ad)) => (ad & PTS_MASK_33) as i64,
        (None, None) => 0,
    };

    let duration_ms = video_first_pts.and_then(|start_pts| {
        let end_pts = scan_tail_last_pts(
            reader.input.as_mut(),
            ts_offset,
            stream_end,
            packet_size,
            sync_shift,
            video_pid,
        )?;
        let delta = end_pts.wrapping_sub(start_pts) & PTS_MASK_33;
        (delta > 0).then_some(delta / 90)
    });

    reader.rewind_to(ts_offset)?;

    let video_default_dur_us = video_fps
        .filter(|f| f.is_finite() && *f > 0.0)
        .map(|f| (1_000_000.0 / f).round().max(1.0) as u64);

    // Leave H.264 codec_config empty so remux.rs extracts avcC from the Annex-B SPS/PPS stream.
    let video_track = VideoTrackConfig {
        codec: video_codec.clone(),
        coded_width,
        coded_height,
        rotation_degrees: 0,
        fps: video_fps,
        timescale: DEFAULT_TS_TIMESCALE,
        codec_config: Vec::new(),
    };

    let (audio_pid, audio_codec, audio_stream_type, audio_track) = match pmt.audio {
        Some((apid, acodec, stype)) => {
            let cfg = AudioTrackConfig {
                codec: acodec.clone(),
                sample_rate_hz: if audio_sr > 0 { audio_sr } else { 48_000 },
                channels: if audio_ch > 0 { audio_ch } else { 2 },
                bits_per_sample: None,
                codec_config: aac_asc,
            };
            (Some(apid), Some(acodec), stype, Some(cfg))
        }
        None => (None, None, 0, None),
    };

    let info = VideoContainerInfo {
        format: VideoFormat::Ts,
        duration_ms,
        video_track: Some(video_track),
        audio_track,
    };

    Ok(Box::new(TsDemuxStream {
        reader,
        info,
        video_pid,
        video_codec,
        video_default_dur_us,
        audio_pid,
        audio_codec,
        audio_stream_type,
        audio_sample_rate_hz: audio_sr,
        base_ticks,
        video_pes: PesAccumulator::new(),
        audio_pes: PesAccumulator::new(),
        video_pts: PtsUnwrapper::default(),
        audio_pts: PtsUnwrapper::default(),
        pending_au: Vec::new(),
        pending_au_has_vcl: false,
        pending_au_is_keyframe: false,
        pending_au_pts_us: 0,
        pending_au_dts_us: 0,
        pending_au_has_ts: false,
        adts_buf: Vec::new(),
        adts_anchor_pts_us: None,
        adts_frames_since_anchor: 0,
        mpeg_buf: Vec::new(),
        mpeg_anchor_pts_us: None,
        mpeg_frames_since_anchor: 0,
        ready: VecDeque::new(),
        eof: false,
    }))
}
