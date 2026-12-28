use std::io::{Read, Seek, SeekFrom};

use symphonia::core::codecs::{
    CodecType, CODEC_TYPE_AAC, CODEC_TYPE_ADPCM_G722, CODEC_TYPE_ADPCM_G726,
    CODEC_TYPE_ADPCM_G726LE, CODEC_TYPE_ADPCM_IMA_QT, CODEC_TYPE_ADPCM_IMA_WAV,
    CODEC_TYPE_ADPCM_MS, CODEC_TYPE_ALAC, CODEC_TYPE_FLAC, CODEC_TYPE_MP1, CODEC_TYPE_MP2,
    CODEC_TYPE_MP3, CODEC_TYPE_NULL, CODEC_TYPE_OPUS, CODEC_TYPE_PCM_ALAW, CODEC_TYPE_PCM_F32BE,
    CODEC_TYPE_PCM_F32LE, CODEC_TYPE_PCM_F64BE, CODEC_TYPE_PCM_F64LE, CODEC_TYPE_PCM_MULAW,
    CODEC_TYPE_PCM_S16BE, CODEC_TYPE_PCM_S16LE, CODEC_TYPE_PCM_S24BE, CODEC_TYPE_PCM_S24LE,
    CODEC_TYPE_PCM_S32BE, CODEC_TYPE_PCM_S32LE, CODEC_TYPE_PCM_S8, CODEC_TYPE_PCM_U16BE,
    CODEC_TYPE_PCM_U16LE, CODEC_TYPE_PCM_U24BE, CODEC_TYPE_PCM_U24LE, CODEC_TYPE_PCM_U32BE,
    CODEC_TYPE_PCM_U32LE, CODEC_TYPE_PCM_U8,
};

use crate::error::{ToolkitError, ToolkitResult};
use crate::formats::AudioFormat;

use super::aac_m4a::{open_aac_packet_stream, ContainerAacConfig};
use super::mp3::open_mpeg_packet_stream;
use super::opus::{open_container_opus_stream, ContainerOpusConfig};
use super::symphonia_decoder::{
    estimate_frames_from_time_base, open_symphonia_track_stream, probe_symphonia_format,
};
use super::{
    AudioConversionContext, AudioDecodeStream, AudioDecoder, AudioMediaSource, AudioTags,
};

const MAX_ISOBMFF_BOXES: usize = 1_024;
const MAX_ELST_PRIMING_SAMPLES: i64 = 8_192;
const OPUS_SAMPLE_RATE_HZ: u32 = 48_000;

pub struct Mp4AudioExtractor;
pub struct MovAudioExtractor;

#[derive(Debug, Clone)]
struct TrackPreScan {
    enabled: bool,
    handler_type: Option<[u8; 4]>,
    mdhd_timescale: Option<u32>,
    mdhd_duration: Option<u64>,
    elst_segment_duration_mvhd: Option<u64>,
    elst_media_time: Option<u64>,
    sample_entry_fourcc: Option<[u8; 4]>,
    esds_oti: Option<u8>,
    channels: Option<u8>,
    sample_rate_hz: Option<u32>,
}

impl Default for TrackPreScan {
    fn default() -> Self {
        Self {
            enabled: true,
            handler_type: None,
            mdhd_timescale: None,
            mdhd_duration: None,
            elst_segment_duration_mvhd: None,
            elst_media_time: None,
            sample_entry_fourcc: None,
            esds_oti: None,
            channels: None,
            sample_rate_hz: None,
        }
    }
}

#[derive(Debug, Default)]
struct IsobmffPreScan {
    mvhd_timescale: Option<u32>,
    tracks: Vec<TrackPreScan>,
}

fn read_box_header<R: Read + Seek + ?Sized>(
    reader: &mut R,
    limit_end: u64,
    boxes_seen: &mut usize,
) -> Option<([u8; 4], u64, u64)> {
    if *boxes_seen >= MAX_ISOBMFF_BOXES {
        return None;
    }
    let pos = reader.stream_position().ok()?;
    if pos >= limit_end || limit_end.saturating_sub(pos) < 8 {
        return None;
    }

    let mut hdr = [0u8; 8];
    reader.read_exact(&mut hdr).ok()?;
    let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
    let box_type = [hdr[4], hdr[5], hdr[6], hdr[7]];

    let (payload_start, box_end) = if size32 == 1 {
        if limit_end.saturating_sub(pos) < 16 {
            return None;
        }
        let mut ext = [0u8; 8];
        reader.read_exact(&mut ext).ok()?;
        let size64 = u64::from_be_bytes(ext);
        if size64 < 16 {
            return None;
        }
        (pos.checked_add(16)?, pos.checked_add(size64)?)
    } else if size32 == 0 {
        (pos.checked_add(8)?, limit_end)
    } else {
        if size32 < 8 {
            return None;
        }
        (pos.checked_add(8)?, pos.checked_add(size32 as u64)?)
    };

    if box_end > limit_end || payload_start > box_end {
        return None;
    }

    *boxes_seen += 1;
    Some((box_type, payload_start, box_end))
}

fn read_exact_at<R: Read + Seek + ?Sized>(reader: &mut R, pos: u64, buf: &mut [u8]) -> bool {
    reader.seek(SeekFrom::Start(pos)).is_ok() && reader.read_exact(buf).is_ok()
}

fn parse_mvhd_timescale<R: Read + Seek + ?Sized>(reader: &mut R, start: u64, end: u64) -> Option<u32> {
    let len = end.saturating_sub(start);
    if len < 16 {
        return None;
    }
    let mut hdr = [0u8; 24];
    let to_read = len.min(hdr.len() as u64) as usize;
    if !read_exact_at(reader, start, &mut hdr[..to_read]) {
        return None;
    }
    let version = hdr[0];
    let ts = if version == 0 && to_read >= 16 {
        u32::from_be_bytes([hdr[12], hdr[13], hdr[14], hdr[15]])
    } else if version == 1 && to_read >= 24 {
        u32::from_be_bytes([hdr[20], hdr[21], hdr[22], hdr[23]])
    } else {
        return None;
    };
    (ts > 0).then_some(ts)
}

fn parse_mdhd<R: Read + Seek + ?Sized>(reader: &mut R, start: u64, end: u64) -> (Option<u32>, Option<u64>) {
    let len = end.saturating_sub(start);
    if len < 20 {
        return (None, None);
    }
    let mut hdr = [0u8; 32];
    let to_read = len.min(hdr.len() as u64) as usize;
    if !read_exact_at(reader, start, &mut hdr[..to_read]) {
        return (None, None);
    }
    let version = hdr[0];
    let (ts, dur) = if version == 0 && to_read >= 20 {
        (
            u32::from_be_bytes([hdr[12], hdr[13], hdr[14], hdr[15]]),
            u32::from_be_bytes([hdr[16], hdr[17], hdr[18], hdr[19]]) as u64,
        )
    } else if version == 1 && to_read >= 32 {
        (
            u32::from_be_bytes([hdr[20], hdr[21], hdr[22], hdr[23]]),
            u64::from_be_bytes([
                hdr[24], hdr[25], hdr[26], hdr[27], hdr[28], hdr[29], hdr[30], hdr[31],
            ]),
        )
    } else {
        return (None, None);
    };
    ((ts > 0).then_some(ts), (dur > 0 && dur != u64::MAX).then_some(dur))
}

fn parse_tkhd_enabled<R: Read + Seek + ?Sized>(reader: &mut R, start: u64, end: u64) -> bool {
    if end.saturating_sub(start) < 4 {
        return true;
    }
    let mut full = [0u8; 4];
    if !read_exact_at(reader, start, &mut full) {
        return true;
    }
    (full[3] & 0x01) != 0
}

fn parse_edts_elst<R: Read + Seek + ?Sized>(
    reader: &mut R,
    edts_start: u64,
    edts_end: u64,
    boxes_seen: &mut usize,
) -> Option<(u64, u64)> {
    reader.seek(SeekFrom::Start(edts_start)).ok()?;
    while let Some((child_type, child_start, child_end)) =
        read_box_header(reader, edts_end, boxes_seen)
    {
        if &child_type == b"elst" {
            let len = child_end.saturating_sub(child_start);
            if len < 20 {
                return None;
            }
            let mut hdr = [0u8; 8];
            if !read_exact_at(reader, child_start, &mut hdr) {
                return None;
            }
            let version = hdr[0];
            let entry_count = u32::from_be_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
            if entry_count != 1 {
                return None;
            }
            let (seg_dur, media_time, rate_int, rate_frac) = if version == 0 && len >= 20 {
                let mut e = [0u8; 12];
                if reader.read_exact(&mut e).is_err() {
                    return None;
                }
                (
                    u32::from_be_bytes([e[0], e[1], e[2], e[3]]) as u64,
                    i32::from_be_bytes([e[4], e[5], e[6], e[7]]) as i64,
                    i16::from_be_bytes([e[8], e[9]]),
                    i16::from_be_bytes([e[10], e[11]]),
                )
            } else if version == 1 && len >= 28 {
                let mut e = [0u8; 20];
                if reader.read_exact(&mut e).is_err() {
                    return None;
                }
                (
                    u64::from_be_bytes([e[0], e[1], e[2], e[3], e[4], e[5], e[6], e[7]]),
                    i64::from_be_bytes([
                        e[8], e[9], e[10], e[11], e[12], e[13], e[14], e[15],
                    ]),
                    i16::from_be_bytes([e[16], e[17]]),
                    i16::from_be_bytes([e[18], e[19]]),
                )
            } else {
                return None;
            };
            if rate_int == 1
                && rate_frac == 0
                && seg_dur > 0
                && (0..=MAX_ELST_PRIMING_SAMPLES).contains(&media_time)
            {
                return Some((seg_dur, media_time as u64));
            }
            return None;
        }
        reader.seek(SeekFrom::Start(child_end)).ok()?;
    }
    None
}

fn read_esds_descriptor_header(bytes: &[u8], pos: &mut usize) -> Option<(u8, usize)> {
    let &tag = bytes.get(*pos)?;
    *pos += 1;
    let mut size = 0usize;
    for _ in 0..4 {
        let &b = bytes.get(*pos)?;
        *pos += 1;
        size = size.checked_shl(7)?.checked_add((b & 0x7F) as usize)?;
        if (b & 0x80) == 0 {
            return Some((tag, size));
        }
    }
    None
}

fn parse_esds_oti<R: Read + Seek + ?Sized>(reader: &mut R, start: u64, end: u64) -> Option<u8> {
    let len = end.saturating_sub(start).min(4_096) as usize;
    if len < 8 {
        return None;
    }
    let mut data = vec![0u8; len];
    if !read_exact_at(reader, start, &mut data) {
        return None;
    }
    let mut pos = 4usize; // FullBox version + flags
    while pos < data.len() {
        let (tag, desc_len) = read_esds_descriptor_header(&data, &mut pos)?;
        let desc_end = pos.checked_add(desc_len)?.min(data.len());
        if tag == 0x03 {
            // ES_Descriptor: ES_ID (2), flags (1), optional deps
            if desc_end.saturating_sub(pos) < 3 {
                return None;
            }
            let es_flags = data[pos + 2];
            pos += 3;
            if (es_flags & 0x80) != 0 {
                pos = pos.checked_add(2)?;
            }
            if (es_flags & 0x40) != 0 {
                let url_len = *data.get(pos)? as usize;
                pos = pos.checked_add(1)?.checked_add(url_len)?;
            }
            if (es_flags & 0x20) != 0 {
                pos = pos.checked_add(2)?;
            }
            while pos < desc_end {
                let (inner_tag, inner_len) = read_esds_descriptor_header(&data, &mut pos)?;
                let inner_end = pos.checked_add(inner_len)?.min(desc_end);
                if inner_tag == 0x04 && pos < inner_end {
                    return data.get(pos).copied();
                }
                pos = inner_end;
            }
            return None;
        }
        pos = desc_end;
    }
    None
}

fn parse_stsd_entry<R: Read + Seek + ?Sized>(
    reader: &mut R,
    stsd_start: u64,
    stsd_end: u64,
    boxes_seen: &mut usize,
    track: &mut TrackPreScan,
) {
    let Some(entries_start) = stsd_start.checked_add(8) else {
        return;
    };
    if entries_start >= stsd_end || reader.seek(SeekFrom::Start(entries_start)).is_err() {
        return;
    }
    let Some((fourcc, entry_start, entry_end)) =
        read_box_header(reader, stsd_end, boxes_seen)
    else {
        return;
    };
    track.sample_entry_fourcc = Some(fourcc);

    let is_audio = track.handler_type == Some(*b"soun");
    if !is_audio {
        return;
    }

    let entry_len = entry_end.saturating_sub(entry_start);
    if entry_len < 28 {
        return;
    }
    let mut base = [0u8; 28];
    if !read_exact_at(reader, entry_start, &mut base) {
        return;
    }
    let version = u16::from_be_bytes([base[8], base[9]]);
    let channels_v0 = u16::from_be_bytes([base[16], base[17]]);
    let sr_fixed = u32::from_be_bytes([base[24], base[25], base[26], base[27]]);

    let mut sub_start = entry_start.saturating_add(28);
    match version {
        0 => {
            track.channels = u8::try_from(channels_v0).ok().filter(|&c| c > 0);
            let sr = sr_fixed >> 16;
            track.sample_rate_hz = (sr > 0).then_some(sr);
        }
        1 => {
            sub_start = sub_start.saturating_add(16);
            track.channels = u8::try_from(channels_v0).ok().filter(|&c| c > 0);
            let sr = sr_fixed >> 16;
            track.sample_rate_hz = (sr > 0).then_some(sr);
        }
        2 => {
            // AudioSampleEntry v2: 4-byte sizeOfStructOnly + f64 sampleRate + u32 numChannels + ... (36 bytes total)
            if entry_len >= 64 {
                let mut ext = [0u8; 16];
                if read_exact_at(reader, entry_start.saturating_add(28), &mut ext) {
                    let sr_f64 = f64::from_be_bytes([
                        ext[4], ext[5], ext[6], ext[7], ext[8], ext[9], ext[10], ext[11],
                    ]);
                    let ch_u32 = u32::from_be_bytes([ext[12], ext[13], ext[14], ext[15]]);
                    if sr_f64.is_finite() && sr_f64 >= 1.0 && sr_f64 <= u32::MAX as f64 {
                        track.sample_rate_hz = Some(sr_f64.round() as u32);
                    }
                    track.channels = u8::try_from(ch_u32).ok().filter(|&c| c > 0);
                }
            }
            sub_start = sub_start.saturating_add(36);
        }
        _ => return,
    }

    if &fourcc == b"mp4a" && sub_start < entry_end && reader.seek(SeekFrom::Start(sub_start)).is_ok()
    {
        while let Some((child_type, child_start, child_end)) =
            read_box_header(reader, entry_end, boxes_seen)
        {
            if &child_type == b"esds" {
                track.esds_oti = parse_esds_oti(reader, child_start, child_end);
                break;
            } else if &child_type == b"wave" {
                if reader.seek(SeekFrom::Start(child_start)).is_ok() {
                    while let Some((w_type, w_start, w_end)) =
                        read_box_header(reader, child_end, boxes_seen)
                    {
                        if &w_type == b"esds" {
                            track.esds_oti = parse_esds_oti(reader, w_start, w_end);
                            break;
                        }
                        if reader.seek(SeekFrom::Start(w_end)).is_err() {
                            break;
                        }
                    }
                }
                if track.esds_oti.is_some() {
                    break;
                }
            }
            if reader.seek(SeekFrom::Start(child_end)).is_err() {
                break;
            }
        }
    }
}

fn parse_trak_prescan<R: Read + Seek + ?Sized>(
    reader: &mut R,
    trak_start: u64,
    trak_end: u64,
    boxes_seen: &mut usize,
) -> TrackPreScan {
    let mut track = TrackPreScan::default();
    let mut stsd_span: Option<(u64, u64)> = None;

    if reader.seek(SeekFrom::Start(trak_start)).is_err() {
        return track;
    }
    while let Some((child_type, child_start, child_end)) =
        read_box_header(reader, trak_end, boxes_seen)
    {
        match &child_type {
            b"tkhd" => {
                track.enabled = parse_tkhd_enabled(reader, child_start, child_end);
            }
            b"edts" => {
                if let Some((seg_dur, media_time)) =
                    parse_edts_elst(reader, child_start, child_end, boxes_seen)
                {
                    track.elst_segment_duration_mvhd = Some(seg_dur);
                    track.elst_media_time = Some(media_time);
                }
            }
            b"mdia" if reader.seek(SeekFrom::Start(child_start)).is_ok() => {
                while let Some((m_type, m_start, m_end)) =
                    read_box_header(reader, child_end, boxes_seen)
                {
                    match &m_type {
                        b"mdhd" => {
                            let (ts, dur) = parse_mdhd(reader, m_start, m_end);
                            track.mdhd_timescale = ts;
                            track.mdhd_duration = dur;
                        }
                        b"hdlr" => {
                            if m_end.saturating_sub(m_start) >= 12 {
                                let mut hdlr = [0u8; 12];
                                if read_exact_at(reader, m_start, &mut hdlr) {
                                    track.handler_type =
                                        Some([hdlr[8], hdlr[9], hdlr[10], hdlr[11]]);
                                }
                            }
                        }
                        b"minf" if reader.seek(SeekFrom::Start(m_start)).is_ok() => {
                            while let Some((mi_type, mi_start, mi_end)) =
                                read_box_header(reader, m_end, boxes_seen)
                            {
                                if &mi_type == b"stbl"
                                    && reader.seek(SeekFrom::Start(mi_start)).is_ok()
                                {
                                    while let Some((s_type, s_start, s_end)) =
                                        read_box_header(reader, mi_end, boxes_seen)
                                    {
                                        if &s_type == b"stsd" {
                                            stsd_span = Some((s_start, s_end));
                                            break;
                                        }
                                        if reader.seek(SeekFrom::Start(s_end)).is_err() {
                                            break;
                                        }
                                    }
                                }
                                if reader.seek(SeekFrom::Start(mi_end)).is_err() {
                                    break;
                                }
                            }
                        }
                        _ => {}
                    }
                    if reader.seek(SeekFrom::Start(m_end)).is_err() {
                        break;
                    }
                }
            }
            _ => {}
        }
        if reader.seek(SeekFrom::Start(child_end)).is_err() {
            break;
        }
    }

    // Parse stsd after hdlr is known regardless of box order inside mdia.
    if let Some((s_start, s_end)) = stsd_span {
        parse_stsd_entry(reader, s_start, s_end, boxes_seen, &mut track);
    }

    track
}

fn inspect_isobmff_tracks(reader: &mut dyn AudioMediaSource) -> IsobmffPreScan {
    let mut scan = IsobmffPreScan::default();
    let Ok(stream_end) = reader.seek(SeekFrom::End(0)) else {
        let _ = reader.seek(SeekFrom::Start(0));
        return scan;
    };
    if reader.seek(SeekFrom::Start(0)).is_err() {
        return scan;
    }

    let mut boxes_seen = 0usize;
    while let Some((box_type, payload_start, box_end)) =
        read_box_header(reader, stream_end, &mut boxes_seen)
    {
        if &box_type == b"moov" {
            if reader.seek(SeekFrom::Start(payload_start)).is_ok() {
                while let Some((child_type, child_start, child_end)) =
                    read_box_header(reader, box_end, &mut boxes_seen)
                {
                    if &child_type == b"mvhd" && scan.mvhd_timescale.is_none() {
                        scan.mvhd_timescale = parse_mvhd_timescale(reader, child_start, child_end);
                    } else if &child_type == b"trak" {
                        let trak = parse_trak_prescan(reader, child_start, child_end, &mut boxes_seen);
                        scan.tracks.push(trak);
                    }
                    if reader.seek(SeekFrom::Start(child_end)).is_err() {
                        break;
                    }
                }
            }
            break;
        }
        if reader.seek(SeekFrom::Start(box_end)).is_err() {
            break;
        }
    }

    let _ = reader.seek(SeekFrom::Start(0));
    scan
}

fn is_supported_isobmff_codec(codec: CodecType) -> bool {
    matches!(
        codec,
        CODEC_TYPE_AAC
            | CODEC_TYPE_OPUS
            | CODEC_TYPE_MP1
            | CODEC_TYPE_MP2
            | CODEC_TYPE_MP3
            | CODEC_TYPE_ALAC
            | CODEC_TYPE_FLAC
            | CODEC_TYPE_PCM_S32LE
            | CODEC_TYPE_PCM_S32BE
            | CODEC_TYPE_PCM_S24LE
            | CODEC_TYPE_PCM_S24BE
            | CODEC_TYPE_PCM_S16LE
            | CODEC_TYPE_PCM_S16BE
            | CODEC_TYPE_PCM_S8
            | CODEC_TYPE_PCM_U32LE
            | CODEC_TYPE_PCM_U32BE
            | CODEC_TYPE_PCM_U24LE
            | CODEC_TYPE_PCM_U24BE
            | CODEC_TYPE_PCM_U16LE
            | CODEC_TYPE_PCM_U16BE
            | CODEC_TYPE_PCM_U8
            | CODEC_TYPE_PCM_F32LE
            | CODEC_TYPE_PCM_F32BE
            | CODEC_TYPE_PCM_F64LE
            | CODEC_TYPE_PCM_F64BE
            | CODEC_TYPE_PCM_ALAW
            | CODEC_TYPE_PCM_MULAW
            | CODEC_TYPE_ADPCM_G722
            | CODEC_TYPE_ADPCM_G726
            | CODEC_TYPE_ADPCM_G726LE
            | CODEC_TYPE_ADPCM_MS
            | CODEC_TYPE_ADPCM_IMA_WAV
            | CODEC_TYPE_ADPCM_IMA_QT
    )
}

fn friendly_isobmff_codec_name(
    fourcc: Option<[u8; 4]>,
    esds_oti: Option<u8>,
    codec: CodecType,
) -> String {
    if let Some(oti) = esds_oti {
        match oti {
            0xA5 => return "AC-3 (Dolby Digital)".to_string(),
            0xA6 => return "E-AC-3 (Dolby Digital Plus)".to_string(),
            0xA9 => return "DTS".to_string(),
            _ => {}
        }
    }
    if let Some(cc) = fourcc {
        match &cc {
            b"ac-3" => return "AC-3 (Dolby Digital)".to_string(),
            b"ec-3" => return "E-AC-3 (Dolby Digital Plus)".to_string(),
            b"ac-4" => return "AC-4 (Dolby AC-4)".to_string(),
            b"dtsc" | b"dtsh" | b"dtsl" | b"dtse" | b"dtsx" => return "DTS".to_string(),
            b"mlpa" => return "Dolby TrueHD (MLP)".to_string(),
            b"samr" => return "AMR-NB".to_string(),
            b"sawb" => return "AMR-WB".to_string(),
            b"alaw" => return "G.711 A-law".to_string(),
            b"ulaw" => return "G.711 mu-law".to_string(),
            b"ima4" => return "IMA4 ADPCM".to_string(),
            _ => {
                if cc.iter().all(|b| b.is_ascii_graphic() || *b == b' ') {
                    let s = String::from_utf8_lossy(&cc).trim().to_string();
                    if !s.is_empty() {
                        return s;
                    }
                }
            }
        }
    }
    if codec == CODEC_TYPE_NULL {
        "unknown audio codec".to_string()
    } else {
        codec.to_string()
    }
}

fn open_isobmff_audio_stream(
    format: AudioFormat,
    mut input: Box<dyn AudioMediaSource>,
    ctx: &AudioConversionContext<'_>,
) -> ToolkitResult<Box<dyn AudioDecodeStream>> {
    ctx.cancel.check()?;
    let pre_scan = inspect_isobmff_tracks(input.as_mut());
    input.seek(SeekFrom::Start(0))?;

    let (format_reader, tags) = match probe_symphonia_format(format, input, AudioTags::default(), ctx)
    {
        Ok(res) => res,
        Err(ToolkitError::UnsupportedAudioCodec { codec, .. })
            if codec.contains("missing ftyp atom") || codec.contains("missing moov atom") =>
        {
            return Err(ToolkitError::MalformedAudio {
                format,
                reason: codec,
            });
        }
        Err(err) => return Err(err),
    };

    // Collect audio tracks while ignoring all video/subtitle/timecode/meta/hint tracks.
    let mut audio_indices: Vec<usize> = Vec::new();
    for (idx, track) in format_reader.tracks().iter().enumerate() {
        let is_audio = if let Some(meta) = pre_scan.tracks.get(idx) {
            meta.handler_type == Some(*b"soun")
        } else {
            track.codec_params.codec != CODEC_TYPE_NULL
                || track.codec_params.sample_rate.is_some()
        };
        if is_audio {
            audio_indices.push(idx);
        }
    }

    if audio_indices.is_empty() {
        return Err(ToolkitError::NoAudioTrack { format });
    }

    // Prefer first enabled audio track with a supported codec, else any supported audio track.
    let selected_idx = audio_indices
        .iter()
        .copied()
        .find(|&idx| {
            let enabled = pre_scan.tracks.get(idx).is_none_or(|m| m.enabled);
            enabled && is_supported_isobmff_codec(format_reader.tracks()[idx].codec_params.codec)
        })
        .or_else(|| {
            audio_indices
                .iter()
                .copied()
                .find(|&idx| is_supported_isobmff_codec(format_reader.tracks()[idx].codec_params.codec))
        });

    let Some(track_idx) = selected_idx else {
        let first_idx = audio_indices[0];
        let first_codec = format_reader.tracks()[first_idx].codec_params.codec;
        let meta = pre_scan.tracks.get(first_idx);
        let name = friendly_isobmff_codec_name(
            meta.and_then(|m| m.sample_entry_fourcc),
            meta.and_then(|m| m.esds_oti),
            first_codec,
        );
        return Err(ToolkitError::UnsupportedAudioCodec {
            format,
            codec: name,
        });
    };

    let track = &format_reader.tracks()[track_idx];
    let track_id = track.id;
    let codec_params = track.codec_params.clone();
    let meta = pre_scan.tracks.get(track_idx);

    let fallback_channels = codec_params
        .channels
        .map(|c| c.count())
        .or_else(|| codec_params.channel_layout.map(|l| l.into_channels().count()))
        .and_then(|c| u8::try_from(c).ok())
        .or_else(|| meta.and_then(|m| m.channels));
    let fallback_sr = codec_params
        .sample_rate
        .or_else(|| meta.and_then(|m| m.sample_rate_hz));

    match codec_params.codec {
        CODEC_TYPE_AAC => {
            let sr_for_hint = fallback_sr.unwrap_or(0);
            let coded_frames = estimate_frames_from_time_base(
                codec_params.n_frames,
                codec_params.time_base,
                sr_for_hint,
            );
            let mut priming_delay = codec_params.delay.unwrap_or(0) as u64;
            let mut total_frames_hint = coded_frames;

            if let (Some(mvhd_ts), Some(meta_ref)) = (pre_scan.mvhd_timescale, meta) {
                if let (Some(seg_dur), Some(media_time)) =
                    (meta_ref.elst_segment_duration_mvhd, meta_ref.elst_media_time)
                {
                    if mvhd_ts > 0 && sr_for_hint > 0 {
                        let elst_dur_samples = (((seg_dur as u128)
                            .saturating_mul(sr_for_hint as u128))
                            / (mvhd_ts as u128))
                            .min(u64::MAX as u128) as u64;
                        let fits_coded = coded_frames.is_none_or(|coded| {
                            elst_dur_samples.saturating_add(media_time) <= coded.saturating_add(1_024)
                        });
                        if elst_dur_samples > 0 && fits_coded {
                            priming_delay = media_time;
                            total_frames_hint = Some(elst_dur_samples);
                        }
                    }
                }
            }

            let enforce_frame_limit = total_frames_hint.is_some();
            open_aac_packet_stream(
                format,
                format_reader,
                track_id,
                codec_params,
                tags,
                ContainerAacConfig {
                    total_frames_hint,
                    enforce_frame_limit,
                    priming_delay_samples: priming_delay,
                    fallback_sample_rate_hz: fallback_sr,
                    fallback_channels,
                },
                ctx,
            )
        }
        CODEC_TYPE_OPUS => {
            let total_frames_hint = estimate_frames_from_time_base(
                codec_params.n_frames,
                codec_params.time_base,
                OPUS_SAMPLE_RATE_HZ,
            );
            let enforce_frame_limit = total_frames_hint.is_some();
            open_container_opus_stream(
                format,
                format_reader,
                track_id,
                codec_params,
                tags,
                ContainerOpusConfig {
                    is_isobmff_dops: true,
                    codec_delay_samples: None,
                    total_frames_hint,
                    enforce_frame_limit,
                    fallback_channels: fallback_channels.unwrap_or(2),
                },
                ctx,
            )
        }
        CODEC_TYPE_MP1 | CODEC_TYPE_MP2 => {
            open_mpeg_packet_stream(format, format_reader, track_id, codec_params, tags, ctx)
        }
        _ => open_symphonia_track_stream(format, format_reader, track_id, codec_params, tags, ctx),
    }
}

impl AudioDecoder for Mp4AudioExtractor {
    fn format(&self) -> AudioFormat {
        AudioFormat::Mp4
    }

    fn open(
        &self,
        input: Box<dyn AudioMediaSource>,
        ctx: &AudioConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn AudioDecodeStream>> {
        open_isobmff_audio_stream(AudioFormat::Mp4, input, ctx)
    }
}

impl AudioDecoder for MovAudioExtractor {
    fn format(&self) -> AudioFormat {
        AudioFormat::Mov
    }

    fn open(
        &self,
        input: Box<dyn AudioMediaSource>,
        ctx: &AudioConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn AudioDecodeStream>> {
        open_isobmff_audio_stream(AudioFormat::Mov, input, ctx)
    }
}
