//! Pure-Rust VP8 frame decoder backed by `vp8-decoder`.

use vp8_decoder::{DecodeError, Decoder as Vp8Decoder};

use crate::engines::video::frame::yuv420_from_strided_u8;
use crate::engines::video::{
    DemuxedPacket, VideoConversionContext, VideoFrameDecodeSession, VideoFrameDecoder,
    VideoTrackConfig, Yuv420Frame,
};
use crate::error::{ToolkitError, ToolkitResult};
use crate::formats::{VideoCodecId, VideoFormat};

const VP8_SYNC_CODE: [u8; 3] = [0x9D, 0x01, 0x2A];

pub struct Vp8FrameDecoder;

struct Vp8DecodeSession {
    decoder: Vp8Decoder,
}

impl VideoFrameDecoder for Vp8FrameDecoder {
    fn codec(&self) -> VideoCodecId {
        VideoCodecId::Vp8
    }

    fn open(
        &self,
        _config: &VideoTrackConfig,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn VideoFrameDecodeSession>> {
        ctx.cancel.check()?;
        let mut decoder = Vp8Decoder::new();
        decoder.set_max_pixels(ctx.limits.max_pixels);
        Ok(Box::new(Vp8DecodeSession { decoder }))
    }
}

impl VideoFrameDecodeSession for Vp8DecodeSession {
    fn push_packet(
        &mut self,
        packet: &DemuxedPacket,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Vec<Yuv420Frame>> {
        ctx.cancel.check()?;
        if packet.data.is_empty() {
            return Ok(Vec::new());
        }

        // Pre-decode dimension guard on VP8 keyframes before allocating frame planes.
        if (packet.data[0] & 0x01) == 0
            && packet.data.len() >= 10
            && packet.data[3..6] == VP8_SYNC_CODE
        {
            let width = (u16::from_le_bytes([packet.data[6], packet.data[7]]) & 0x3FFF) as u32;
            let height = (u16::from_le_bytes([packet.data[8], packet.data[9]]) & 0x3FFF) as u32;
            ctx.limits.validate_dimensions(width, height)?;
        }

        match self.decoder.decode(&packet.data) {
            Ok(Some(pic)) => {
                let frame = yuv420_from_strided_u8(
                    pic.width,
                    pic.height,
                    pic.y,
                    pic.u,
                    pic.v,
                    pic.y_stride,
                    pic.uv_stride,
                    pic.uv_stride,
                    packet.pts_us,
                    packet.duration_us,
                    ctx.limits,
                )?;
                Ok(vec![frame])
            }
            Ok(None) => Ok(Vec::new()), // Hidden alt-ref frame updates references only.
            Err(DecodeError::NeedKeyframe) => Ok(Vec::new()),
            Err(err) => Err(ToolkitError::MalformedVideo {
                format: VideoFormat::Webm,
                reason: format!("VP8 decode error: {err}"),
            }),
        }
    }

    fn flush(&mut self, ctx: &VideoConversionContext<'_>) -> ToolkitResult<Vec<Yuv420Frame>> {
        ctx.cancel.check()?;
        Ok(Vec::new())
    }
}
