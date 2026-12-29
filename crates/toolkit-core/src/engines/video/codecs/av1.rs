//! Pure-Rust AV1 OBU frame decoder backed by `heifer-av1-dec`.

use heifer_av1_dec::{
    obus, Decoder as Av1Decoder, Error as Av1Error, FrameParser, NativePicture, ObuType,
    SamplePlanes,
};

use crate::engines::video::frame::{yuv420_from_strided_u8, yuv420_from_u16_planes};
use crate::engines::video::{
    DemuxedPacket, VideoConversionContext, VideoFrameDecodeSession, VideoFrameDecoder,
    VideoSafetyLimits, VideoTrackConfig, Yuv420Frame,
};
use crate::error::{ToolkitError, ToolkitResult};
use crate::formats::{VideoCodecId, VideoFormat};

const MAX_AV1_FRAMES_PER_TU: usize = 32;

pub struct Av1FrameDecoder;

struct Av1DecodeSession {
    decoder: Av1Decoder,
    parser: FrameParser,
}

fn av1_malformed(reason: String) -> ToolkitError {
    ToolkitError::MalformedVideo {
        format: VideoFormat::Mp4,
        reason,
    }
}

fn map_av1_error(err: Av1Error, limits: &VideoSafetyLimits) -> ToolkitError {
    match err {
        Av1Error::Unsupported(msg)
            if msg.contains("pixel") || msg.contains("size") || msg.contains("limit") =>
        {
            ToolkitError::VideoDimensionsTooLarge {
                width: 0,
                height: 0,
                max_dimension: limits.max_dimension,
                max_pixels: limits.max_pixels,
            }
        }
        other => av1_malformed(format!("AV1 decode error: {other}")),
    }
}

fn open_frame_parser(codec_config: &[u8]) -> FrameParser {
    // ISOBMFF `av1C` / Matroska `V_AV1` CodecPrivate / Enhanced-RTMP `av01`:
    // marker bit (1) + version (1) => leading byte 0x81, followed by 3 header bytes + config_obus.
    if codec_config.len() >= 4 && codec_config[0] == 0x81 {
        let config_obus = &codec_config[4..];
        if !config_obus.is_empty() {
            if let Ok(parser) = FrameParser::from_config(config_obus) {
                return parser;
            }
        }
        return FrameParser::default();
    }

    if !codec_config.is_empty() {
        if let Ok(parser) = FrameParser::from_config(codec_config) {
            return parser;
        }
    }

    FrameParser::default()
}

fn is_non_frame_obu_packet(data: &[u8]) -> bool {
    let mut saw_any = false;
    for res in obus(data) {
        let Ok(obu) = res else {
            return false;
        };
        saw_any = true;
        if matches!(
            obu.obu_type,
            ObuType::FrameHeader | ObuType::Frame | ObuType::TileGroup
        ) {
            return false;
        }
    }
    saw_any
}

fn av1_picture_to_yuv420(
    pic: NativePicture,
    full_range: bool,
    pts_us: i64,
    duration_us: Option<u64>,
    limits: &VideoSafetyLimits,
) -> ToolkitResult<Yuv420Frame> {
    limits.validate_dimensions(pic.width, pic.height)?;
    let w = pic.width as usize;
    let h = pic.height as usize;
    let cw = (w + usize::from(pic.subsampling_x)) >> usize::from(pic.subsampling_x);
    let ch = (h + usize::from(pic.subsampling_y)) >> usize::from(pic.subsampling_y);
    let is_440 = !pic.subsampling_x && pic.subsampling_y;

    // Fast path for standard 8-bit 4:2:0 studio-range pictures.
    if let SamplePlanes::U8(ref planes) = pic.planes {
        if pic.bit_depth == 8
            && planes.len() >= 3
            && pic.subsampling_x
            && pic.subsampling_y
            && !full_range
        {
            return yuv420_from_strided_u8(
                pic.width,
                pic.height,
                &planes[0],
                &planes[1],
                &planes[2],
                w,
                cw,
                cw,
                pts_us,
                duration_us,
                limits,
            );
        }
    }

    let (y_u16, u_u16, v_u16, is_mono) = match pic.planes {
        SamplePlanes::U8(planes) => {
            let y_src = planes
                .first()
                .ok_or_else(|| av1_malformed("AV1 decoded frame is missing luma plane.".to_string()))?;
            let y: Vec<u16> = y_src.iter().map(|&b| b as u16).collect();
            if planes.len() < 3 {
                (y, Vec::new(), Vec::new(), true)
            } else {
                let u: Vec<u16> = planes[1].iter().map(|&b| b as u16).collect();
                let v: Vec<u16> = planes[2].iter().map(|&b| b as u16).collect();
                (y, u, v, false)
            }
        }
        SamplePlanes::U16(planes) => {
            let mut iter = planes.into_iter();
            let y = iter
                .next()
                .ok_or_else(|| av1_malformed("AV1 decoded frame is missing luma plane.".to_string()))?;
            match (iter.next(), iter.next()) {
                (Some(u), Some(v)) => (y, u, v, false),
                _ => (y, Vec::new(), Vec::new(), true),
            }
        }
    };

    let bit_depth = pic.bit_depth.clamp(8, 12);
    if is_mono {
        return yuv420_from_u16_planes(
            pic.width,
            pic.height,
            &y_u16,
            &[],
            &[],
            w,
            0,
            0,
            bit_depth,
            bit_depth,
            0,
            full_range,
            pts_us,
            duration_us,
            limits,
        );
    }

    if is_440 {
        let dst_cw = w.div_ceil(2);
        let c_len = dst_cw
            .checked_mul(ch)
            .ok_or_else(|| av1_malformed("AV1 4:4:0 chroma buffer overflow.".to_string()))?;
        let mut u_420 = Vec::with_capacity(c_len);
        let mut v_420 = Vec::with_capacity(c_len);
        for row in 0..ch {
            let base = row * cw;
            for cx in 0..dst_cw {
                let x0 = cx * 2;
                let x1 = (x0 + 1).min(cw.saturating_sub(1));
                let ua = (*u_u16
                    .get(base + x0)
                    .ok_or_else(|| av1_malformed("AV1 U plane truncated.".to_string()))?
                    as u32
                    + *u_u16
                        .get(base + x1)
                        .ok_or_else(|| av1_malformed("AV1 U plane truncated.".to_string()))?
                        as u32)
                    .div_ceil(2) as u16;
                let va = (*v_u16
                    .get(base + x0)
                    .ok_or_else(|| av1_malformed("AV1 V plane truncated.".to_string()))?
                    as u32
                    + *v_u16
                        .get(base + x1)
                        .ok_or_else(|| av1_malformed("AV1 V plane truncated.".to_string()))?
                        as u32)
                    .div_ceil(2) as u16;
                u_420.push(ua);
                v_420.push(va);
            }
        }
        return yuv420_from_u16_planes(
            pic.width,
            pic.height,
            &y_u16,
            &u_420,
            &v_420,
            w,
            dst_cw,
            dst_cw,
            bit_depth,
            bit_depth,
            1,
            full_range,
            pts_us,
            duration_us,
            limits,
        );
    }

    let chroma_format = match (pic.subsampling_x, pic.subsampling_y) {
        (true, true) => 1,
        (true, false) => 2,
        _ => 3,
    };

    yuv420_from_u16_planes(
        pic.width,
        pic.height,
        &y_u16,
        &u_u16,
        &v_u16,
        w,
        cw,
        cw,
        bit_depth,
        bit_depth,
        chroma_format,
        full_range,
        pts_us,
        duration_us,
        limits,
    )
}

impl VideoFrameDecoder for Av1FrameDecoder {
    fn codec(&self) -> VideoCodecId {
        VideoCodecId::Av1
    }

    fn open(
        &self,
        config: &VideoTrackConfig,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn VideoFrameDecodeSession>> {
        ctx.cancel.check()?;
        if ctx.limits.max_pixels == 0 {
            return Err(ToolkitError::VideoDimensionsTooLarge {
                width: 0,
                height: 0,
                max_dimension: ctx.limits.max_dimension,
                max_pixels: 0,
            });
        }
        let decoder = Av1Decoder::new()
            .with_threads(1)
            .with_max_pixels(ctx.limits.max_pixels);
        let parser = open_frame_parser(&config.codec_config);
        Ok(Box::new(Av1DecodeSession { decoder, parser }))
    }
}

impl VideoFrameDecodeSession for Av1DecodeSession {
    fn push_packet(
        &mut self,
        packet: &DemuxedPacket,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Vec<Yuv420Frame>> {
        ctx.cancel.check()?;
        if packet.data.is_empty() {
            return Ok(Vec::new());
        }

        let coded_frames = match self.parser.parse(&packet.data) {
            Ok(frames) => frames,
            Err(Av1Error::Invalid("no frame")) if is_non_frame_obu_packet(&packet.data) => {
                return Ok(Vec::new());
            }
            Err(err) => return Err(map_av1_error(err, ctx.limits)),
        };

        if coded_frames.len() > MAX_AV1_FRAMES_PER_TU {
            return Err(av1_malformed(
                "AV1 temporal unit exceeds maximum coded frame count.".to_string(),
            ));
        }

        let is_spatial_layered = coded_frames
            .windows(2)
            .any(|pair| pair[1].spatial_id > pair[0].spatial_id);

        let mut out = Vec::new();
        let mut last_layered: Option<Yuv420Frame> = None;

        for coded in &coded_frames {
            ctx.cancel.check()?;
            if coded.header.show_existing_frame.is_none() {
                ctx.limits.validate_dimensions(
                    coded.header.upscaled_width,
                    coded.header.frame_height,
                )?;
            }
            let maybe_pic = self
                .decoder
                .decode_native(coded)
                .map_err(|err| map_av1_error(err, ctx.limits))?;
            if let Some(pic) = maybe_pic {
                let yuv = av1_picture_to_yuv420(
                    pic,
                    coded.sequence.color.full_range,
                    packet.pts_us,
                    packet.duration_us,
                    ctx.limits,
                )?;
                if is_spatial_layered {
                    last_layered = Some(yuv);
                } else {
                    out.push(yuv);
                }
            }
        }

        if let Some(frame) = last_layered {
            out.push(frame);
        }
        Ok(out)
    }

    fn flush(&mut self, ctx: &VideoConversionContext<'_>) -> ToolkitResult<Vec<Yuv420Frame>> {
        ctx.cancel.check()?;
        Ok(Vec::new())
    }
}
