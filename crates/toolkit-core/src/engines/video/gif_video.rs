//! Two-way pure-Rust animated GIF engine (`Video ↔ GIF`) backed by `gif` and `color_quant`.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, SeekFrom, Write};
use std::num::NonZeroU64;
use std::path::PathBuf;

use color_quant::NeuQuant;
use gif::{ColorOutput, DecodeOptions, Decoder, DisposalMethod, Encoder, Frame, MemoryLimit, Repeat};

use crate::engines::audio::{stream_copy_with_cancel, StagingFileGuard, STREAM_COPY_CHUNK_BYTES};
use crate::engines::video::frame::{rgba_to_yuv420, yuv420_to_rgba, ColorMatrix};
use crate::engines::video::{
    next_video_stage_seq, DemuxedPacket, RgbaFrame, TrackKind, VideoContainerInfo,
    VideoConversionContext, VideoDemuxStream, VideoDemuxer, VideoFrameDecodeSession,
    VideoFrameDecoder, VideoFrameEncodeSession, VideoFrameEncoder, VideoMediaSource,
    VideoMuxStream, VideoMuxer, VideoQualityPreset, VideoTrackConfig, Yuv420Frame,
};
use crate::error::{ToolkitError, ToolkitResult};
use crate::formats::{probe_video_header, VideoCodecId, VideoFormat};

const GIF_TIMESCALE: u32 = 1_000_000;
const MIN_GIF_MEMORY_LIMIT: u64 = 4 * 1024 * 1024;
const MAX_GIF_MEMORY_LIMIT: u64 = 256 * 1024 * 1024;
const MIN_GIF_DELAY_CS: u64 = 2; // >= 20 ms avoids browsers slowing 0/1 cs frames to 100 ms.

fn gif_malformed(reason: String) -> ToolkitError {
    ToolkitError::MalformedVideo {
        format: VideoFormat::Gif,
        reason,
    }
}

// ---------------------------------------------------------------------------
// GIF -> Video (GifDemuxer + GifFrameDecoder)
// ---------------------------------------------------------------------------

pub struct GifDemuxer;

struct GifDemuxStream {
    decoder: Decoder<Box<dyn VideoMediaSource>>,
    info: VideoContainerInfo,
    canvas_w: usize,
    canvas_h: usize,
    canvas: Vec<u8>,
    prev_snapshot: Vec<u8>,
    current_pts_us: i64,
}

impl VideoDemuxer for GifDemuxer {
    fn format(&self) -> VideoFormat {
        VideoFormat::Gif
    }

    fn open(
        &self,
        mut input: Box<dyn VideoMediaSource>,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn VideoDemuxStream>> {
        ctx.cancel.check()?;
        let probed = probe_video_header(&mut input, None);
        input.seek(SeekFrom::Start(0))?;

        let mem_bytes = ctx
            .limits
            .max_pixels
            .saturating_mul(4)
            .clamp(MIN_GIF_MEMORY_LIMIT, MAX_GIF_MEMORY_LIMIT);
        let mut opts = DecodeOptions::new();
        opts.set_color_output(ColorOutput::RGBA);
        if let Some(nz) = NonZeroU64::new(mem_bytes) {
            opts.set_memory_limit(MemoryLimit::Bytes(nz));
        }

        let decoder = opts
            .read_info(input)
            .map_err(|err| gif_malformed(format!("Invalid GIF header: {err}")))?;

        let canvas_w = decoder.width() as u32;
        let canvas_h = decoder.height() as u32;
        ctx.limits.validate_dimensions(canvas_w, canvas_h)?;

        let canvas_len = (canvas_w as usize)
            .checked_mul(canvas_h as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| gif_malformed("GIF canvas buffer size overflow.".to_string()))?;

        let video_track = VideoTrackConfig {
            codec: VideoCodecId::Gif,
            coded_width: canvas_w,
            coded_height: canvas_h,
            rotation_degrees: 0,
            fps: probed.as_ref().and_then(|p| p.fps).or(Some(10.0)),
            timescale: GIF_TIMESCALE,
            codec_config: Vec::new(),
        };

        Ok(Box::new(GifDemuxStream {
            decoder,
            info: VideoContainerInfo {
                format: VideoFormat::Gif,
                duration_ms: probed.and_then(|p| p.duration_ms),
                video_track: Some(video_track),
                audio_track: None,
            },
            canvas_w: canvas_w as usize,
            canvas_h: canvas_h as usize,
            canvas: vec![0u8; canvas_len],
            prev_snapshot: Vec::new(),
            current_pts_us: 0,
        }))
    }
}

impl VideoDemuxStream for GifDemuxStream {
    fn info(&self) -> &VideoContainerInfo {
        &self.info
    }

    fn next_packet(
        &mut self,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Option<DemuxedPacket>> {
        ctx.cancel.check()?;
        let frame_opt = self
            .decoder
            .read_next_frame()
            .map_err(|err| gif_malformed(format!("GIF frame decode error: {err}")))?;
        let Some(frame) = frame_opt else {
            return Ok(None);
        };

        let left = (frame.left as usize).min(self.canvas_w);
        let top = (frame.top as usize).min(self.canvas_h);
        let fw = frame.width as usize;
        let fh = frame.height as usize;
        let right = left.saturating_add(fw).min(self.canvas_w);
        let bottom = top.saturating_add(fh).min(self.canvas_h);

        let restore_prev = frame.dispose == DisposalMethod::Previous;
        if restore_prev {
            self.prev_snapshot.clear();
            self.prev_snapshot.extend_from_slice(&self.canvas);
        }

        // Composite non-transparent pixels onto the persistent canvas.
        for cy in top..bottom {
            let fy = cy - top;
            let src_row_off = fy.saturating_mul(fw).saturating_mul(4);
            let dst_row_off = cy.saturating_mul(self.canvas_w).saturating_mul(4);
            for cx in left..right {
                let fx = cx - left;
                let s = src_row_off.saturating_add(fx.saturating_mul(4));
                let Some(s_end) = s.checked_add(4) else {
                    break;
                };
                let Some(px) = frame.buffer.get(s..s_end) else {
                    break;
                };
                if px[3] != 0 {
                    let d = dst_row_off.saturating_add(cx.saturating_mul(4));
                    if let Some(d_end) = d.checked_add(4) {
                        if let Some(dst) = self.canvas.get_mut(d..d_end) {
                            dst[0] = px[0];
                            dst[1] = px[1];
                            dst[2] = px[2];
                            dst[3] = 255;
                        }
                    }
                }
            }
        }

        // Flatten canvas transparency onto a clean solid black matte for video encoding.
        let mut flattened = Vec::with_capacity(self.canvas.len());
        for px in self.canvas.as_chunks::<4>().0 {
            if px[3] == 0 {
                flattened.extend_from_slice(&[0, 0, 0, 255]);
            } else {
                flattened.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
        }

        // Apply post-frame disposal to canvas.
        match frame.dispose {
            DisposalMethod::Any | DisposalMethod::Keep => {}
            DisposalMethod::Background => {
                for cy in top..bottom {
                    let dst_row_off = cy.saturating_mul(self.canvas_w).saturating_mul(4);
                    for cx in left..right {
                        let d = dst_row_off.saturating_add(cx.saturating_mul(4));
                        if let Some(d_end) = d.checked_add(4) {
                            if let Some(dst) = self.canvas.get_mut(d..d_end) {
                                dst.fill(0);
                            }
                        }
                    }
                }
            }
            DisposalMethod::Previous => {
                if self.prev_snapshot.len() == self.canvas.len() {
                    self.canvas.copy_from_slice(&self.prev_snapshot);
                }
            }
        }

        // Standard browser convention: 0 or 1 cs delays play at 100 ms (10 fps).
        let delay_ms = if frame.delay <= 1 {
            100u64
        } else {
            (frame.delay as u64).saturating_mul(10)
        };
        let duration_us = delay_ms.saturating_mul(1_000);
        let pts_us = self.current_pts_us;
        self.current_pts_us = self.current_pts_us.saturating_add(duration_us as i64);
        ctx.limits
            .validate_duration_ms((self.current_pts_us.max(0) as u64) / 1_000)?;

        Ok(Some(DemuxedPacket {
            track: TrackKind::Video,
            pts_us,
            dts_us: pts_us,
            duration_us: Some(duration_us),
            is_keyframe: true,
            data: flattened,
        }))
    }
}

pub struct GifFrameDecoder;

struct GifDecodeSession {
    width: u32,
    height: u32,
}

impl VideoFrameDecoder for GifFrameDecoder {
    fn codec(&self) -> VideoCodecId {
        VideoCodecId::Gif
    }

    fn open(
        &self,
        config: &VideoTrackConfig,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn VideoFrameDecodeSession>> {
        ctx.cancel.check()?;
        ctx.limits
            .validate_dimensions(config.coded_width, config.coded_height)?;
        Ok(Box::new(GifDecodeSession {
            width: config.coded_width,
            height: config.coded_height,
        }))
    }
}

impl VideoFrameDecodeSession for GifDecodeSession {
    fn push_packet(
        &mut self,
        packet: &DemuxedPacket,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Vec<Yuv420Frame>> {
        ctx.cancel.check()?;
        if packet.data.is_empty() {
            return Ok(Vec::new());
        }
        let mut rgba = RgbaFrame::new(self.width, self.height, packet.data.clone(), packet.pts_us)
            .ok_or_else(|| gif_malformed("GIF RGBA packet size does not match canvas.".to_string()))?;
        rgba.duration_us = packet.duration_us;
        let matrix = ColorMatrix::for_dimensions(self.width, self.height);
        Ok(vec![rgba_to_yuv420(&rgba, matrix)?])
    }

    fn flush(&mut self, ctx: &VideoConversionContext<'_>) -> ToolkitResult<Vec<Yuv420Frame>> {
        ctx.cancel.check()?;
        Ok(Vec::new())
    }
}

// ---------------------------------------------------------------------------
// Video -> GIF (GifFrameEncoder + GifMuxer)
// ---------------------------------------------------------------------------

pub struct GifFrameEncoder;

struct GifEncodeSession {
    track_config: VideoTrackConfig,
}

impl VideoFrameEncoder for GifFrameEncoder {
    fn codec(&self) -> VideoCodecId {
        VideoCodecId::Gif
    }

    fn open(
        &self,
        width: u32,
        height: u32,
        fps: f64,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn VideoFrameEncodeSession>> {
        ctx.cancel.check()?;
        ctx.limits.validate_dimensions(width, height)?;
        if width == 0 || height == 0 || width > u16::MAX as u32 || height > u16::MAX as u32 {
            return Err(gif_malformed(
                "GIF dimensions must be within 1..=65535.".to_string(),
            ));
        }
        let safe_fps = if fps.is_finite() && fps > 0.0 {
            fps.clamp(1.0, 50.0)
        } else {
            crate::engines::video::DEFAULT_GIF_FPS as f64
        };
        Ok(Box::new(GifEncodeSession {
            track_config: VideoTrackConfig {
                codec: VideoCodecId::Gif,
                coded_width: width,
                coded_height: height,
                rotation_degrees: 0,
                fps: Some(safe_fps),
                timescale: GIF_TIMESCALE,
                codec_config: Vec::new(),
            },
        }))
    }
}

impl VideoFrameEncodeSession for GifEncodeSession {
    fn track_config(&self) -> &VideoTrackConfig {
        &self.track_config
    }

    fn push_frame(
        &mut self,
        frame: &Yuv420Frame,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Vec<DemuxedPacket>> {
        ctx.cancel.check()?;
        let matrix = ColorMatrix::for_dimensions(frame.width, frame.height);
        let rgba = yuv420_to_rgba(frame, matrix, false)?;
        Ok(vec![DemuxedPacket {
            track: TrackKind::Video,
            pts_us: frame.pts_us,
            dts_us: frame.pts_us,
            duration_us: frame.duration_us,
            is_keyframe: true,
            data: rgba.pixels,
        }])
    }

    fn finish(self: Box<Self>, ctx: &VideoConversionContext<'_>) -> ToolkitResult<Vec<DemuxedPacket>> {
        ctx.cancel.check()?;
        Ok(Vec::new())
    }
}

pub struct GifMuxer;

struct GifMuxStream<'w> {
    width: usize,
    height: usize,
    // Field drop order matters on Windows: close encoder writer handle before StagingFileGuard removes the file.
    encoder: Option<Encoder<BufWriter<File>>>,
    staged_path: PathBuf,
    _guard: StagingFileGuard,
    output: &'w mut dyn Write,
    pending: Option<(Vec<u8>, i64, u64)>,
    prev_canvas_rgb: Option<Vec<u8>>,
    emitted_cs: u64,
    frames_written: usize,
    samplefac: i32,
    dirty_threshold: i32,
    default_dur_us: u64,
}

#[derive(Clone, Copy)]
struct DirtyRect {
    left: usize,
    top: usize,
    width: usize,
    height: usize,
}

fn gif_quality_params(quality: VideoQualityPreset) -> (i32, i32) {
    match quality {
        VideoQualityPreset::High => (5, 0),
        VideoQualityPreset::Auto | VideoQualityPreset::Balanced => (10, 6),
        VideoQualityPreset::Compact => (20, 12),
    }
}

fn rgb_l1_diff(a: [u8; 3], b: [u8; 3]) -> i32 {
    (a[0] as i32 - b[0] as i32).abs()
        + (a[1] as i32 - b[1] as i32).abs()
        + (a[2] as i32 - b[2] as i32).abs()
}

fn find_dirty_rect(
    curr_rgba: &[u8],
    prev_rgb: &[u8],
    width: usize,
    height: usize,
    threshold: i32,
) -> Option<DirtyRect> {
    let mut min_x = width;
    let mut min_y = height;
    let mut max_x = 0usize;
    let mut max_y = 0usize;

    for y in 0..height {
        let row_px = y * width;
        for x in 0..width {
            let idx = row_px + x;
            let p4 = idx * 4;
            let p3 = idx * 3;
            let cur = [curr_rgba[p4], curr_rgba[p4 + 1], curr_rgba[p4 + 2]];
            let prev = [prev_rgb[p3], prev_rgb[p3 + 1], prev_rgb[p3 + 2]];
            if rgb_l1_diff(cur, prev) > threshold {
                if x < min_x {
                    min_x = x;
                }
                if x > max_x {
                    max_x = x;
                }
                if y < min_y {
                    min_y = y;
                }
                if y > max_y {
                    max_y = y;
                }
            }
        }
    }

    if min_x > max_x || min_y > max_y {
        None
    } else {
        Some(DirtyRect {
            left: min_x,
            top: min_y,
            width: max_x - min_x + 1,
            height: max_y - min_y + 1,
        })
    }
}

type ExactPalette = (Vec<u8>, HashMap<[u8; 3], u8>);

fn collect_exact_palette(
    curr_rgba: &[u8],
    canvas_width: usize,
    rect: DirtyRect,
    changed: &[bool],
    max_colors: usize,
) -> Option<ExactPalette> {
    let mut map: HashMap<[u8; 3], u8> = HashMap::new();
    let mut palette_rgb = Vec::new();
    for ry in 0..rect.height {
        let cy = rect.top + ry;
        let row_base = cy * canvas_width;
        let mask_base = ry * rect.width;
        for rx in 0..rect.width {
            if !changed[mask_base + rx] {
                continue;
            }
            let p4 = (row_base + rect.left + rx) * 4;
            let rgb = [curr_rgba[p4], curr_rgba[p4 + 1], curr_rgba[p4 + 2]];
            if !map.contains_key(&rgb) {
                if map.len() >= max_colors {
                    return None;
                }
                let idx = map.len() as u8;
                map.insert(rgb, idx);
                palette_rgb.extend_from_slice(&rgb);
            }
        }
    }
    Some((palette_rgb, map))
}

#[allow(clippy::too_many_arguments)]
fn quantize_and_encode_frame(
    curr_rgba: &[u8],
    prev_canvas_rgb: &mut Option<Vec<u8>>,
    canvas_width: usize,
    canvas_height: usize,
    delay_cs: u16,
    base_samplefac: i32,
    dirty_threshold: i32,
) -> ToolkitResult<Frame<'static>> {
    let is_first = prev_canvas_rgb.is_none();
    let (rect, changed, has_transparent) = if let Some(prev_rgb) = prev_canvas_rgb.as_ref() {
        let Some(dirty) = find_dirty_rect(curr_rgba, prev_rgb, canvas_width, canvas_height, dirty_threshold) else {
            // Identical frame: emit a minimal 1x1 transparent delta frame to preserve exact timing.
            return Ok(Frame {
                delay: delay_cs,
                dispose: DisposalMethod::Keep,
                transparent: Some(0),
                needs_user_input: false,
                top: 0,
                left: 0,
                width: 1,
                height: 1,
                interlaced: false,
                palette: Some(vec![0, 0, 0, 0, 0, 0]),
                buffer: Cow::Owned(vec![0u8]),
            });
        };
        let mut mask = vec![false; dirty.width * dirty.height];
        let mut any_unchanged = false;
        for ry in 0..dirty.height {
            let cy = dirty.top + ry;
            for rx in 0..dirty.width {
                let cx = dirty.left + rx;
                let idx = cy * canvas_width + cx;
                let cur = [curr_rgba[idx * 4], curr_rgba[idx * 4 + 1], curr_rgba[idx * 4 + 2]];
                let prev = [prev_rgb[idx * 3], prev_rgb[idx * 3 + 1], prev_rgb[idx * 3 + 2]];
                if rgb_l1_diff(cur, prev) > dirty_threshold {
                    mask[ry * dirty.width + rx] = true;
                } else {
                    any_unchanged = true;
                }
            }
        }
        (dirty, mask, any_unchanged)
    } else {
        let rect = DirtyRect {
            left: 0,
            top: 0,
            width: canvas_width,
            height: canvas_height,
        };
        (rect, vec![true; canvas_width * canvas_height], false)
    };

    let max_colors = if has_transparent { 255 } else { 256 };
    let rect_pixels = rect.width * rect.height;
    let mut indices = vec![0u8; rect_pixels];

    let canvas_buf = prev_canvas_rgb.get_or_insert_with(|| vec![0u8; canvas_width * canvas_height * 3]);

    let (mut palette_rgb, transparent_idx) = if let Some((exact_pal, map)) =
        collect_exact_palette(curr_rgba, canvas_width, rect, &changed, max_colors)
    {
        let mut pal = exact_pal;
        let t_idx = if has_transparent {
            let idx = (pal.len() / 3) as u8;
            pal.extend_from_slice(&[0, 0, 0]);
            Some(idx)
        } else {
            None
        };
        for ry in 0..rect.height {
            let cy = rect.top + ry;
            for rx in 0..rect.width {
                let m = ry * rect.width + rx;
                if !changed[m] {
                    if let Some(ti) = t_idx {
                        indices[m] = ti;
                    }
                    continue;
                }
                let cx = rect.left + rx;
                let c_idx = cy * canvas_width + cx;
                let rgb = [
                    curr_rgba[c_idx * 4],
                    curr_rgba[c_idx * 4 + 1],
                    curr_rgba[c_idx * 4 + 2],
                ];
                let pi = map.get(&rgb).copied().unwrap_or(0);
                indices[m] = pi;
                canvas_buf[c_idx * 3] = rgb[0];
                canvas_buf[c_idx * 3 + 1] = rgb[1];
                canvas_buf[c_idx * 3 + 2] = rgb[2];
            }
        }
        (pal, t_idx)
    } else {
        // Train NeuQuant exclusively on dirty pixels.
        let mut training_rgba = Vec::with_capacity(rect_pixels * 4);
        for ry in 0..rect.height {
            let cy = rect.top + ry;
            for rx in 0..rect.width {
                if !changed[ry * rect.width + rx] {
                    continue;
                }
                let p4 = (cy * canvas_width + rect.left + rx) * 4;
                training_rgba.extend_from_slice(&[
                    curr_rgba[p4],
                    curr_rgba[p4 + 1],
                    curr_rgba[p4 + 2],
                    255,
                ]);
            }
        }
        let dirty_count = (training_rgba.len() / 4).max(1);
        let eff_samplefac = base_samplefac.min(dirty_count as i32).clamp(1, 30);
        let nq = NeuQuant::new(eff_samplefac, max_colors, &training_rgba);
        let mut pal = nq.color_map_rgb();
        let t_idx = if has_transparent {
            let idx = (pal.len() / 3).min(255) as u8;
            if idx as usize == pal.len() / 3 {
                pal.extend_from_slice(&[0, 0, 0]);
            }
            Some(idx)
        } else {
            None
        };

        // Serpentine Floyd-Steinberg error diffusion over changed pixels.
        let mut err_curr = vec![[0i16; 3]; rect.width];
        let mut err_next = vec![[0i16; 3]; rect.width];

        for ry in 0..rect.height {
            let cy = rect.top + ry;
            let reverse = (ry & 1) == 1;
            let dir: isize = if reverse { -1 } else { 1 };

            for step in 0..rect.width {
                let rx = if reverse { rect.width - 1 - step } else { step };
                let m = ry * rect.width + rx;
                if !changed[m] {
                    if let Some(ti) = t_idx {
                        indices[m] = ti;
                    }
                    continue;
                }

                let cx = rect.left + rx;
                let c_idx = cy * canvas_width + cx;
                let e = err_curr[rx];
                let r = (curr_rgba[c_idx * 4] as i16 + e[0].clamp(-64, 64)).clamp(0, 255) as u8;
                let g = (curr_rgba[c_idx * 4 + 1] as i16 + e[1].clamp(-64, 64)).clamp(0, 255) as u8;
                let b = (curr_rgba[c_idx * 4 + 2] as i16 + e[2].clamp(-64, 64)).clamp(0, 255) as u8;

                let raw_idx = nq.index_of(&[r, g, b, 255]).min(max_colors.saturating_sub(1));
                let idx = raw_idx as u8;
                indices[m] = idx;

                let pal_off = raw_idx * 3;
                let qr = pal.get(pal_off).copied().unwrap_or(r);
                let qg = pal.get(pal_off + 1).copied().unwrap_or(g);
                let qb = pal.get(pal_off + 2).copied().unwrap_or(b);

                canvas_buf[c_idx * 3] = qr;
                canvas_buf[c_idx * 3 + 1] = qg;
                canvas_buf[c_idx * 3 + 2] = qb;

                let er = r as i16 - qr as i16;
                let eg = g as i16 - qg as i16;
                let eb = b as i16 - qb as i16;

                let nx = rx as isize + dir;
                if nx >= 0 && (nx as usize) < rect.width {
                    let u = nx as usize;
                    err_curr[u][0] = err_curr[u][0].saturating_add((er * 7) / 16);
                    err_curr[u][1] = err_curr[u][1].saturating_add((eg * 7) / 16);
                    err_curr[u][2] = err_curr[u][2].saturating_add((eb * 7) / 16);
                }
                if ry + 1 < rect.height {
                    let bx = rx as isize - dir;
                    if bx >= 0 && (bx as usize) < rect.width {
                        let u = bx as usize;
                        err_next[u][0] = err_next[u][0].saturating_add((er * 3) / 16);
                        err_next[u][1] = err_next[u][1].saturating_add((eg * 3) / 16);
                        err_next[u][2] = err_next[u][2].saturating_add((eb * 3) / 16);
                    }
                    err_next[rx][0] = err_next[rx][0].saturating_add((er * 5) / 16);
                    err_next[rx][1] = err_next[rx][1].saturating_add((eg * 5) / 16);
                    err_next[rx][2] = err_next[rx][2].saturating_add((eb * 5) / 16);
                    if nx >= 0 && (nx as usize) < rect.width {
                        let u = nx as usize;
                        err_next[u][0] = err_next[u][0].saturating_add(er / 16);
                        err_next[u][1] = err_next[u][1].saturating_add(eg / 16);
                        err_next[u][2] = err_next[u][2].saturating_add(eb / 16);
                    }
                }
            }

            core::mem::swap(&mut err_curr, &mut err_next);
            err_next.fill([0, 0, 0]);
        }

        (pal, t_idx)
    };

    if palette_rgb.len() < 6 {
        palette_rgb.resize(6, 0);
    }

    let _ = is_first;
    Ok(Frame {
        delay: delay_cs,
        dispose: DisposalMethod::Keep,
        transparent: transparent_idx,
        needs_user_input: false,
        top: rect.top as u16,
        left: rect.left as u16,
        width: rect.width as u16,
        height: rect.height as u16,
        interlaced: false,
        palette: Some(palette_rgb),
        buffer: Cow::Owned(indices),
    })
}

impl GifMuxStream<'_> {
    fn emit_pending(
        &mut self,
        ideal_end_us: u64,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<()> {
        let Some((rgba, _pts_us, _dur_us)) = self.pending.take() else {
            return Ok(());
        };
        if self.frames_written >= ctx.limits.max_gif_frames {
            let max_secs = (ctx.limits.max_gif_frames as u64)
                .saturating_mul(self.default_dur_us)
                .div_ceil(1_000_000)
                .max(1);
            let cur_secs = self.emitted_cs.div_ceil(100).max(max_secs.saturating_add(1));
            return Err(ToolkitError::VideoDurationTooLong {
                duration_secs: cur_secs,
                max_duration_secs: max_secs,
            });
        }

        // Bresenham centisecond accumulator prevents cumulative drift at fractional frame rates (e.g., 15 fps).
        let delta_us = ideal_end_us.saturating_sub(self.emitted_cs.saturating_mul(10_000));
        let delay_cs = delta_us
            .saturating_add(5_000)
            .div_euclid(10_000)
            .clamp(MIN_GIF_DELAY_CS, u16::MAX as u64) as u16;
        self.emitted_cs = self.emitted_cs.saturating_add(delay_cs as u64);

        let frame = quantize_and_encode_frame(
            &rgba,
            &mut self.prev_canvas_rgb,
            self.width,
            self.height,
            delay_cs,
            self.samplefac,
            self.dirty_threshold,
        )?;

        let enc = self
            .encoder
            .as_mut()
            .ok_or_else(|| gif_malformed("GIF encoder is already finalized.".to_string()))?;
        enc.write_frame(&frame)
            .map_err(|err| gif_malformed(format!("GIF frame encode failed: {err}")))?;
        self.frames_written = self.frames_written.saturating_add(1);
        Ok(())
    }
}

impl VideoMuxer for GifMuxer {
    fn format(&self) -> VideoFormat {
        VideoFormat::Gif
    }

    fn open<'w>(
        &self,
        video_track: &VideoTrackConfig,
        _audio_track: Option<&crate::engines::video::AudioTrackConfig>,
        output: &'w mut dyn Write,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn VideoMuxStream + 'w>> {
        ctx.cancel.check()?;
        if video_track.codec != VideoCodecId::Gif {
            return Err(ToolkitError::UnsupportedVideoCodec {
                format: VideoFormat::Gif,
                codec: video_track.codec.label().to_string(),
            });
        }
        ctx.limits
            .validate_dimensions(video_track.coded_width, video_track.coded_height)?;
        if video_track.coded_width == 0
            || video_track.coded_height == 0
            || video_track.coded_width > u16::MAX as u32
            || video_track.coded_height > u16::MAX as u32
        {
            return Err(gif_malformed(
                "GIF dimensions must be within 1..=65535.".to_string(),
            ));
        }

        let staged_path = ctx
            .staging_dir
            .file_path(&format!("gif-out-{}.gif", next_video_stage_seq()));
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staged_path)?;
        let guard = StagingFileGuard {
            path: staged_path.clone(),
        };

        let bw = BufWriter::with_capacity(STREAM_COPY_CHUNK_BYTES, file);
        let mut encoder = Encoder::new(
            bw,
            video_track.coded_width as u16,
            video_track.coded_height as u16,
            &[],
        )
        .map_err(|err| gif_malformed(format!("Failed to initialize GIF encoder: {err}")))?;

        if ctx.options.gif_loop {
            encoder
                .set_repeat(Repeat::Infinite)
                .map_err(|err| gif_malformed(format!("Failed to write GIF repeat flag: {err}")))?;
        }

        let (samplefac, dirty_threshold) = gif_quality_params(ctx.options.quality);
        let fps = video_track
            .fps
            .filter(|f| f.is_finite() && *f > 0.0)
            .unwrap_or(crate::engines::video::DEFAULT_GIF_FPS as f64)
            .clamp(1.0, 50.0);
        let default_dur_us = (1_000_000.0 / fps).round().max(20_000.0) as u64;

        Ok(Box::new(GifMuxStream {
            width: video_track.coded_width as usize,
            height: video_track.coded_height as usize,
            encoder: Some(encoder),
            staged_path,
            _guard: guard,
            output,
            pending: None,
            prev_canvas_rgb: None,
            emitted_cs: 0,
            frames_written: 0,
            samplefac,
            dirty_threshold,
            default_dur_us,
        }))
    }
}

impl VideoMuxStream for GifMuxStream<'_> {
    fn write_packet(
        &mut self,
        packet: &DemuxedPacket,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<()> {
        ctx.cancel.check()?;
        if packet.track != TrackKind::Video {
            return Ok(());
        }
        let expected_len = self
            .width
            .checked_mul(self.height)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| gif_malformed("GIF frame buffer overflow.".to_string()))?;
        if packet.data.len() != expected_len {
            return Err(gif_malformed(
                "GIF frame RGBA payload length does not match canvas dimensions.".to_string(),
            ));
        }

        if let Some((_, prev_pts, _)) = self.pending.as_ref() {
            let ideal_end_us = packet.pts_us.max(prev_pts.saturating_add(20_000)).max(0) as u64;
            self.emit_pending(ideal_end_us, ctx)?;
        }

        let dur_us = packet.duration_us.unwrap_or(self.default_dur_us).max(20_000);
        self.pending = Some((packet.data.clone(), packet.pts_us.max(0), dur_us));
        Ok(())
    }

    fn finish(mut self: Box<Self>, ctx: &VideoConversionContext<'_>) -> ToolkitResult<()> {
        ctx.cancel.check()?;
        if let Some((_, last_pts, last_dur)) = self.pending.as_ref() {
            let ideal_end_us = (*last_pts as u64).saturating_add(*last_dur);
            self.emit_pending(ideal_end_us, ctx)?;
        }

        if self.frames_written == 0 {
            return Err(gif_malformed(
                "Cannot finalize GIF output with zero frames.".to_string(),
            ));
        }

        let enc = self
            .encoder
            .take()
            .ok_or_else(|| gif_malformed("GIF encoder is already finalized.".to_string()))?;
        let mut bw = enc
            .into_inner()
            .map_err(|err| gif_malformed(format!("Failed to finalize GIF stream: {err}")))?;
        bw.flush()?;
        drop(bw);

        let mut staged_file = File::open(&self.staged_path)?;
        stream_copy_with_cancel(&mut staged_file, self.output, ctx.cancel)?;
        self.output.flush()?;
        Ok(())
    }
}
