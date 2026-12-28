use std::io::{BufWriter, SeekFrom, Write};

use ogg::writing::{PacketWriteEndInfo, PacketWriter};
use rusty_vorbis::frame::encode_long_packet;
use rusty_vorbis::setup::{self, SetupTables};
use rusty_vorbis::{quality01_from_vorbis_q, write_ident_header, BlockSizes};

use crate::error::{ToolkitError, ToolkitResult};
use crate::formats::AudioFormat;

use super::mp3::skip_id3v2_and_read_tags;
use super::opus::{build_vorbis_comment_payload, open_ogg_opus_stream};
use super::symphonia_decoder::open_symphonia_stream;
use super::{
    AudioBitDepth, AudioChannelMode, AudioConversionContext, AudioConversionOptions,
    AudioDecodeStream, AudioDecoder, AudioEncodeSpec, AudioEncodeStream, AudioEncoder,
    AudioMediaSource, AudioStreamInfo, AudioTags, PcmChunk, STREAM_COPY_CHUNK_BYTES,
};

const VORBIS_STREAM_SERIAL: u32 = 0x4C43_564F; // "LCVO"
const MIN_VORBIS_SAMPLE_RATE_HZ: u32 = 8_000;
const MAX_VORBIS_SAMPLE_RATE_HZ: u32 = 48_000;
const LOUDEST_SAMPLE: f32 = 1e6;

pub struct OggVorbisDecoder;
pub struct OggVorbisEncoder;

fn bitrate_kbps_to_vorbis_q(bitrate_kbps: u16) -> f64 {
    const ANCHORS: &[(f64, f64)] = &[
        (45.0, -1.0),
        (64.0, 0.0),
        (80.0, 1.0),
        (96.0, 2.0),
        (112.0, 3.0),
        (128.0, 4.0),
        (160.0, 5.0),
        (192.0, 6.0),
        (224.0, 7.0),
        (256.0, 8.0),
        (320.0, 9.0),
    ];
    let target = bitrate_kbps as f64;
    if target <= ANCHORS[0].0 {
        return ANCHORS[0].1;
    }
    for pair in ANCHORS.windows(2) {
        let (br0, q0) = pair[0];
        let (br1, q1) = pair[1];
        if target <= br1 {
            let t = (target - br0) / (br1 - br0);
            return q0 + t * (q1 - q0);
        }
    }
    9.0
}

fn peek_ogg_bos_magic(input: &mut dyn AudioMediaSource, payload_pos: u64) -> Option<Vec<u8>> {
    input.seek(SeekFrom::Start(payload_pos)).ok()?;
    let mut header = [0u8; 27];
    input.read_exact(&mut header).ok()?;
    if &header[0..4] != b"OggS" || header[4] != 0 {
        return None;
    }
    let seg_count = header[26] as usize;
    let mut seg_table = vec![0u8; seg_count];
    input.read_exact(&mut seg_table).ok()?;
    let mut magic = [0u8; 8];
    let mut got = 0usize;
    while got < magic.len() {
        match input.read(&mut magic[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    let _ = input.seek(SeekFrom::Start(0));
    Some(magic[..got].to_vec())
}

impl AudioDecoder for OggVorbisDecoder {
    fn format(&self) -> AudioFormat {
        AudioFormat::Ogg
    }

    fn open(
        &self,
        mut input: Box<dyn AudioMediaSource>,
        ctx: &AudioConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn AudioDecodeStream>> {
        ctx.cancel.check()?;
        let (payload_pos, _) = skip_id3v2_and_read_tags(input.as_mut(), true);
        let bos_magic = peek_ogg_bos_magic(input.as_mut(), payload_pos).ok_or_else(|| {
            ToolkitError::MalformedAudio {
                format: AudioFormat::Ogg,
                reason: "Missing valid OggS BOS page header.".to_string(),
            }
        })?;
        let _ = input.seek(SeekFrom::Start(0));

        if bos_magic.starts_with(b"OpusHead") {
            open_ogg_opus_stream(AudioFormat::Ogg, input, ctx)
        } else if bos_magic.starts_with(b"\x01vorbis") || bos_magic.starts_with(b"\x7FFLAC") {
            open_symphonia_stream(AudioFormat::Ogg, input, AudioTags::default(), ctx)
        } else {
            Err(ToolkitError::UnsupportedAudioCodec {
                format: AudioFormat::Ogg,
                codec: format!("Ogg bitstream {:02X?}", bos_magic),
            })
        }
    }
}

struct OggVorbisEncodeStream<'w> {
    tables: SetupTables,
    packet_writer: PacketWriter<'static, BufWriter<&'w mut dyn Write>>,
    sample_rate_hz: u32,
    channels: usize,
    block_len: usize,
    hop: usize,
    quality: f32,
    window: Vec<Vec<f32>>,
    block_buf: Vec<Vec<f32>>,
    pending_audio: Option<(Vec<u8>, u64)>,
    total_input_frames: u64,
    blocks_emitted: u64,
}

impl OggVorbisEncodeStream<'_> {
    fn encode_next_window(&mut self, granule_pos: u64) -> ToolkitResult<()> {
        for ch in 0..self.channels {
            self.block_buf[ch].clear();
            self.block_buf[ch].extend_from_slice(&self.window[ch][..self.block_len]);
        }
        let packet = encode_long_packet(
            &self.tables,
            &self.block_buf,
            self.sample_rate_hz,
            self.quality,
        )
        .map_err(|err| ToolkitError::MalformedAudio {
            format: AudioFormat::Ogg,
            reason: format!("Vorbis encode failed: {err}"),
        })?;

        if let Some((prev_data, prev_granule)) = self.pending_audio.replace((packet, granule_pos)) {
            self.packet_writer.write_packet(
                prev_data,
                VORBIS_STREAM_SERIAL,
                PacketWriteEndInfo::NormalPacket,
                prev_granule,
            )?;
        }

        for ch in 0..self.channels {
            self.window[ch].drain(..self.hop);
        }
        self.blocks_emitted = self.blocks_emitted.saturating_add(1);
        Ok(())
    }
}

impl AudioEncodeStream for OggVorbisEncodeStream<'_> {
    fn write_chunk(
        &mut self,
        chunk: &PcmChunk,
        ctx: &AudioConversionContext<'_>,
    ) -> ToolkitResult<()> {
        ctx.cancel.check()?;
        if chunk.is_empty() {
            return Ok(());
        }

        let interleaved = chunk.interleaved();
        for frame in interleaved.chunks_exact(self.channels) {
            for (ch, &raw) in frame.iter().enumerate() {
                let sample = if raw.is_finite() && raw.abs() <= LOUDEST_SAMPLE {
                    raw
                } else {
                    0.0
                };
                self.window[ch].push(sample);
            }
        }
        self.total_input_frames = self.total_input_frames.saturating_add(chunk.frames() as u64);

        while self.window[0].len() >= self.block_len {
            ctx.cancel.check()?;
            let granule = self.blocks_emitted.saturating_mul(self.hop as u64);
            self.encode_next_window(granule)?;
        }

        Ok(())
    }

    fn finish(mut self: Box<Self>, ctx: &AudioConversionContext<'_>) -> ToolkitResult<()> {
        ctx.cancel.check()?;
        if self.total_input_frames == 0 {
            for ch in 0..self.channels {
                self.window[ch].resize(self.block_len.saturating_add(self.hop), 0.0);
            }
            self.encode_next_window(0)?;
            self.encode_next_window(0)?;
        } else {
            while self.blocks_emitted == 0
                || self
                    .blocks_emitted
                    .saturating_sub(1)
                    .saturating_mul(self.hop as u64)
                    < self.total_input_frames
            {
                ctx.cancel.check()?;
                for ch in 0..self.channels {
                    if self.window[ch].len() < self.block_len {
                        self.window[ch].resize(self.block_len, 0.0);
                    }
                }
                let raw_granule = self.blocks_emitted.saturating_mul(self.hop as u64);
                let granule = raw_granule.min(self.total_input_frames);
                self.encode_next_window(granule)?;
            }
        }

        if let Some((last_data, _)) = self.pending_audio.take() {
            self.packet_writer.write_packet(
                last_data,
                VORBIS_STREAM_SERIAL,
                PacketWriteEndInfo::EndStream,
                self.total_input_frames,
            )?;
        }

        let mut writer = self.packet_writer.into_inner();
        writer.flush()?;
        Ok(())
    }
}

impl AudioEncoder for OggVorbisEncoder {
    fn format(&self) -> AudioFormat {
        AudioFormat::Ogg
    }

    fn negotiate_spec(
        &self,
        source_info: &AudioStreamInfo,
        options: &AudioConversionOptions,
    ) -> AudioEncodeSpec {
        let sample_rate_hz = options
            .sample_rate_hz
            .unwrap_or(source_info.sample_rate_hz)
            .clamp(MIN_VORBIS_SAMPLE_RATE_HZ, MAX_VORBIS_SAMPLE_RATE_HZ);
        let channels = match options.channels {
            AudioChannelMode::Mono => 1,
            AudioChannelMode::Stereo => 2,
            AudioChannelMode::Auto => source_info.channels.clamp(1, 2),
        };
        let bitrate_kbps = options.clamped_bitrate_kbps().clamp(48, 320);

        AudioEncodeSpec {
            sample_rate_hz,
            source_sample_rate_hz: source_info.sample_rate_hz,
            channels,
            bit_depth: AudioBitDepth::Bit16,
            bitrate_kbps,
            dither: false,
        }
    }

    fn open<'w>(
        &self,
        spec: AudioEncodeSpec,
        tags: &AudioTags,
        output: &'w mut dyn Write,
        ctx: &AudioConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn AudioEncodeStream + 'w>> {
        let sizes = BlockSizes::for_rate(spec.sample_rate_hz);
        let setup_bytes: &'static [u8] = match (sizes, spec.channels == 1) {
            (BlockSizes::LOW, true) => setup::SETUP_LOW_MONO,
            (BlockSizes::LOW, false) => setup::SETUP_LOW_STEREO,
            (BlockSizes::MIDDLE, true) => setup::SETUP_MIDDLE_MONO,
            (BlockSizes::MIDDLE, false) => setup::SETUP_MIDDLE_STEREO,
            (_, true) => setup::SETUP_MONO,
            (_, false) => setup::SETUP_Q4_STEREO,
        };
        let mut tables = setup::parse_setup(setup_bytes, spec.channels).map_err(|err| {
            ToolkitError::MalformedAudio {
                format: AudioFormat::Ogg,
                reason: format!("Failed to initialize Vorbis setup tables: {err}"),
            }
        })?;
        tables.sizes = sizes;

        let vorbis_q = bitrate_kbps_to_vorbis_q(spec.bitrate_kbps);
        let q01 = quality01_from_vorbis_q(vorbis_q);
        let mono_adj = if spec.channels == 1 { 0.5 } else { 0.0 };
        let far_adj = if (20_000..=64_000).contains(&spec.sample_rate_hz) {
            0.0
        } else {
            1.0
        };
        let quality = (q01 - (mono_adj + far_adj) / 11.0).clamp(0.0, 2.0);

        let buf_writer = BufWriter::with_capacity(STREAM_COPY_CHUNK_BYTES, output);
        let mut packet_writer = PacketWriter::new(buf_writer);

        // 1. Identification header (BOS page, granule 0).
        let ident = write_ident_header(
            spec.channels,
            spec.sample_rate_hz,
            sizes.short.ilog2() as u8,
            sizes.long.ilog2() as u8,
            (spec.bitrate_kbps as i32) * 1_000,
        );
        packet_writer.write_packet(ident, VORBIS_STREAM_SERIAL, PacketWriteEndInfo::EndPage, 0)?;

        // 2. Sanitized comment header (must end with 0x01 framing bit).
        let mut comment = Vec::from(&b"\x03vorbis"[..]);
        comment.extend_from_slice(&build_vorbis_comment_payload(tags, ctx.options.strip_metadata));
        comment.push(0x01);
        packet_writer.write_packet(
            comment,
            VORBIS_STREAM_SERIAL,
            PacketWriteEndInfo::NormalPacket,
            0,
        )?;

        // 3. Setup header (ends header page, granule 0).
        packet_writer.write_packet(
            setup_bytes.to_vec(),
            VORBIS_STREAM_SERIAL,
            PacketWriteEndInfo::EndPage,
            0,
        )?;

        let block_len = sizes.long;
        let hop = block_len / 2;
        let channels = spec.channels as usize;

        Ok(Box::new(OggVorbisEncodeStream {
            tables,
            packet_writer,
            sample_rate_hz: spec.sample_rate_hz,
            channels,
            block_len,
            hop,
            quality,
            window: vec![vec![0.0f32; hop]; channels],
            block_buf: vec![Vec::with_capacity(block_len); channels],
            pending_audio: None,
            total_input_frames: 0,
            blocks_emitted: 0,
        }))
    }
}
