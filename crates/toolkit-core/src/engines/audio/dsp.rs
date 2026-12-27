use rubato::{
    FftFixedIn, Resampler, SincFixedIn, SincInterpolationParameters, SincInterpolationType,
    WindowFunction,
};
use symphonia::core::audio::{AudioBuffer, AudioBufferRef, Signal};
use symphonia::core::conv::IntoSample;
use symphonia::core::sample::Sample;

use crate::error::{ToolkitError, ToolkitResult};
use crate::formats::AudioFormat;

use super::{
    AudioBitDepth, AudioConversionContext, AudioEncodeSpec, AudioEncodeStream, AudioStreamInfo,
    AudioTrimRange, PcmChunk,
};

const INV_SQRT2: f32 = core::f32::consts::FRAC_1_SQRT_2;
const MAX_FFT_RATIO_TERM: u64 = 2_048;
const MAX_FFT_OUTPUT_SIZE: u64 = 32_768;
const RESAMPLER_CHUNK_FRAMES: usize = 1_024;
const RESAMPLER_SUB_CHUNKS: usize = 2;
const MAX_FLUSH_ROUNDS: usize = 64;
const TPDF_DEFAULT_SEED: u64 = 0x9E37_79B9_7F4A_7C15;

#[inline]
pub fn sanitize_finite(sample: f32) -> f32 {
    if sample.is_nan() {
        0.0
    } else if sample.is_infinite() {
        sample.signum()
    } else {
        sample
    }
}

#[inline]
pub fn sanitize_sample(sample: f32) -> f32 {
    if sample.is_nan() {
        0.0
    } else {
        sample.clamp(-1.0, 1.0)
    }
}

fn copy_typed_interleaved_f32<F>(
    buf: &AudioBuffer<F>,
    expected_channels: usize,
    format: AudioFormat,
    out: &mut Vec<f32>,
) -> ToolkitResult<usize>
where
    F: Sample + IntoSample<f32>,
{
    let actual_channels = buf.spec().channels.count();
    if actual_channels != expected_channels {
        return Err(ToolkitError::MalformedAudio {
            format,
            reason: format!(
                "Channel count changed mid-stream (expected {expected_channels}, got {actual_channels})."
            ),
        });
    }
    let frames = buf.frames();
    let total_samples = frames.checked_mul(actual_channels).ok_or_else(|| {
        ToolkitError::MalformedAudio {
            format,
            reason: "Decoded audio buffer size overflow.".to_string(),
        }
    })?;
    out.reserve(total_samples);

    match actual_channels {
        1 => {
            for &sample in buf.chan(0) {
                out.push(sanitize_finite(sample.into_sample()));
            }
        }
        2 => {
            let left = buf.chan(0);
            let right = buf.chan(1);
            for (&l, &r) in left.iter().zip(right.iter()) {
                out.push(sanitize_finite(l.into_sample()));
                out.push(sanitize_finite(r.into_sample()));
            }
        }
        _ => {
            let planes: Vec<&[F]> = (0..actual_channels).map(|ch| buf.chan(ch)).collect();
            for frame_idx in 0..frames {
                for plane in &planes {
                    let sample = plane.get(frame_idx).copied().unwrap_or(F::MID);
                    out.push(sanitize_finite(sample.into_sample()));
                }
            }
        }
    }

    Ok(frames)
}

pub fn audio_buffer_ref_to_interleaved_f32(
    buf: AudioBufferRef<'_>,
    expected_channels: usize,
    format: AudioFormat,
    out: &mut Vec<f32>,
) -> ToolkitResult<usize> {
    match buf {
        AudioBufferRef::U8(b) => copy_typed_interleaved_f32(&b, expected_channels, format, out),
        AudioBufferRef::U16(b) => copy_typed_interleaved_f32(&b, expected_channels, format, out),
        AudioBufferRef::U24(b) => copy_typed_interleaved_f32(&b, expected_channels, format, out),
        AudioBufferRef::U32(b) => copy_typed_interleaved_f32(&b, expected_channels, format, out),
        AudioBufferRef::S8(b) => copy_typed_interleaved_f32(&b, expected_channels, format, out),
        AudioBufferRef::S16(b) => copy_typed_interleaved_f32(&b, expected_channels, format, out),
        AudioBufferRef::S24(b) => copy_typed_interleaved_f32(&b, expected_channels, format, out),
        AudioBufferRef::S32(b) => copy_typed_interleaved_f32(&b, expected_channels, format, out),
        AudioBufferRef::F32(b) => copy_typed_interleaved_f32(&b, expected_channels, format, out),
        AudioBufferRef::F64(b) => copy_typed_interleaved_f32(&b, expected_channels, format, out),
    }
}

pub fn should_enable_dither(
    source: &AudioStreamInfo,
    target_rate: u32,
    target_channels: u8,
    target_bit_depth: AudioBitDepth,
) -> bool {
    let target_bits = match target_bit_depth {
        AudioBitDepth::Bit16 => 16u8,
        AudioBitDepth::Bit24 => 24u8,
        AudioBitDepth::Float32 => return false,
    };

    let precision_reduced = source.bits_per_sample.is_none_or(|src| src > target_bits);
    let dsp_modified = source.sample_rate_hz != target_rate
        || (source.channels != target_channels
            && !(source.channels == 1 && target_channels == 2));

    precision_reduced || dsp_modified
}

#[derive(Debug, Clone)]
pub struct TpdfDither {
    state: u64,
}

impl Default for TpdfDither {
    fn default() -> Self {
        Self::new()
    }
}

impl TpdfDither {
    pub const fn new() -> Self {
        Self {
            state: TPDF_DEFAULT_SEED,
        }
    }

    #[inline]
    fn next_uniform(&mut self) -> f32 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        ((z >> 40) as u32) as f32 * (1.0 / 16_777_216.0)
    }

    #[inline]
    pub fn next_lsb(&mut self) -> f32 {
        self.next_uniform() - self.next_uniform()
    }
}

#[inline]
pub fn quantize_i16(sample: f32, dither: Option<&mut TpdfDither>) -> i16 {
    let mut scaled = sanitize_sample(sample) * 32_768.0;
    if let Some(rng) = dither {
        scaled += rng.next_lsb();
    }
    scaled.round().clamp(-32_768.0, 32_767.0) as i16
}

#[inline]
pub fn quantize_i24(sample: f32, dither: Option<&mut TpdfDither>) -> i32 {
    let mut scaled = (sanitize_sample(sample) as f64) * 8_388_608.0;
    if let Some(rng) = dither {
        scaled += rng.next_lsb() as f64;
    }
    scaled.round().clamp(-8_388_608.0, 8_388_607.0) as i32
}

#[inline]
pub fn quantize_f32(sample: f32) -> f32 {
    sanitize_sample(sample)
}

#[inline]
fn fold_frame_to_stereo(frame: &[f32]) -> (f32, f32) {
    match frame.len() {
        0 => (0.0, 0.0),
        1 => (frame[0], frame[0]),
        2 => (frame[0], frame[1]),
        3 => {
            let norm = 1.0 / (1.0 + INV_SQRT2);
            (
                (frame[0] + INV_SQRT2 * frame[2]) * norm,
                (frame[1] + INV_SQRT2 * frame[2]) * norm,
            )
        }
        4 => {
            let norm = 1.0 / (1.0 + INV_SQRT2);
            (
                (frame[0] + INV_SQRT2 * frame[2]) * norm,
                (frame[1] + INV_SQRT2 * frame[3]) * norm,
            )
        }
        5 => {
            let norm = 1.0 / (1.0 + 2.0 * INV_SQRT2);
            (
                (frame[0] + INV_SQRT2 * frame[2] + INV_SQRT2 * frame[3]) * norm,
                (frame[1] + INV_SQRT2 * frame[2] + INV_SQRT2 * frame[4]) * norm,
            )
        }
        6 => {
            // 5.1 ITU-R BS.775: FL, FR, C, LFE (omitted), RL, RR
            let norm = 1.0 / (1.0 + 2.0 * INV_SQRT2);
            (
                (frame[0] + INV_SQRT2 * frame[2] + INV_SQRT2 * frame[4]) * norm,
                (frame[1] + INV_SQRT2 * frame[2] + INV_SQRT2 * frame[5]) * norm,
            )
        }
        7 => {
            // 6.1: FL, FR, C, LFE (omitted), RC, SL, SR
            let norm = 1.0 / (1.5 + 2.0 * INV_SQRT2);
            (
                (frame[0] + INV_SQRT2 * frame[2] + INV_SQRT2 * frame[5] + 0.5 * frame[4]) * norm,
                (frame[1] + INV_SQRT2 * frame[2] + INV_SQRT2 * frame[6] + 0.5 * frame[4]) * norm,
            )
        }
        8 => {
            // 7.1: FL, FR, C, LFE (omitted), RL, RR, SL, SR
            let norm = 1.0 / (1.0 + 3.0 * INV_SQRT2);
            (
                (frame[0]
                    + INV_SQRT2 * frame[2]
                    + INV_SQRT2 * frame[4]
                    + INV_SQRT2 * frame[6])
                    * norm,
                (frame[1]
                    + INV_SQRT2 * frame[2]
                    + INV_SQRT2 * frame[5]
                    + INV_SQRT2 * frame[7])
                    * norm,
            )
        }
        _ => {
            let mut left_sum = 0.0f32;
            let mut right_sum = 0.0f32;
            let mut left_count = 0usize;
            let mut right_count = 0usize;
            for (idx, &sample) in frame.iter().enumerate() {
                if idx % 2 == 0 {
                    left_sum += sample;
                    left_count += 1;
                } else {
                    right_sum += sample;
                    right_count += 1;
                }
            }
            let l = if left_count > 0 {
                left_sum / left_count as f32
            } else {
                0.0
            };
            let r = if right_count > 0 {
                right_sum / right_count as f32
            } else {
                l
            };
            (l, r)
        }
    }
}

#[inline]
fn fold_frame_to_mono(frame: &[f32]) -> f32 {
    match frame.len() {
        0 => 0.0,
        1 => frame[0],
        2 => 0.5 * (frame[0] + frame[1]),
        3 => (INV_SQRT2 * (frame[0] + frame[1]) + frame[2]) / (1.0 + 2.0 * INV_SQRT2),
        4 => 0.25 * (frame[0] + frame[1] + frame[2] + frame[3]),
        5..=8 => {
            let (l, r) = fold_frame_to_stereo(frame);
            0.5 * (l + r)
        }
        n => frame.iter().copied().sum::<f32>() / (n as f32),
    }
}

pub fn mix_channels(chunk: &PcmChunk, target_channels: usize) -> PcmChunk {
    let src_channels = chunk.channels();
    if src_channels == target_channels || target_channels == 0 {
        return chunk.clone();
    }

    let frames = chunk.frames();
    let total_samples = match frames.checked_mul(target_channels) {
        Some(n) => n,
        None => return chunk.clone(),
    };
    let mut out = Vec::with_capacity(total_samples);

    match target_channels {
        1 => {
            for frame in chunk.interleaved().chunks_exact(src_channels) {
                out.push(fold_frame_to_mono(frame));
            }
        }
        2 => {
            for frame in chunk.interleaved().chunks_exact(src_channels) {
                let (l, r) = fold_frame_to_stereo(frame);
                out.push(l);
                out.push(r);
            }
        }
        _ => {
            let copy_count = src_channels.min(target_channels);
            for frame in chunk.interleaved().chunks_exact(src_channels) {
                out.extend_from_slice(&frame[..copy_count]);
                out.resize(out.len() + (target_channels - copy_count), 0.0);
            }
        }
    }

    PcmChunk::new_interleaved(out, target_channels).unwrap_or_else(|| chunk.clone())
}

fn gcd_u64(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a.max(1)
}

enum ResamplerBackend {
    Fft(FftFixedIn<f32>),
    Sinc(SincFixedIn<f32>),
}

impl ResamplerBackend {
    fn input_frames_next(&self) -> usize {
        match self {
            ResamplerBackend::Fft(r) => r.input_frames_next(),
            ResamplerBackend::Sinc(r) => r.input_frames_next(),
        }
    }

    fn output_delay(&self) -> usize {
        match self {
            ResamplerBackend::Fft(r) => r.output_delay(),
            ResamplerBackend::Sinc(r) => r.output_delay(),
        }
    }

    fn output_buffer_allocate(&self, filled: bool) -> Vec<Vec<f32>> {
        match self {
            ResamplerBackend::Fft(r) => r.output_buffer_allocate(filled),
            ResamplerBackend::Sinc(r) => r.output_buffer_allocate(filled),
        }
    }

    fn process_into_buffer(
        &mut self,
        wave_in: &[Vec<f32>],
        wave_out: &mut [Vec<f32>],
    ) -> Result<(usize, usize), rubato::ResampleError> {
        match self {
            ResamplerBackend::Fft(r) => r.process_into_buffer(wave_in, wave_out, None),
            ResamplerBackend::Sinc(r) => r.process_into_buffer(wave_in, wave_out, None),
        }
    }

    fn process_partial_into_buffer(
        &mut self,
        wave_in: Option<&[Vec<f32>]>,
        wave_out: &mut [Vec<f32>],
    ) -> Result<(usize, usize), rubato::ResampleError> {
        match self {
            ResamplerBackend::Fft(r) => r.process_partial_into_buffer(wave_in, wave_out, None),
            ResamplerBackend::Sinc(r) => r.process_partial_into_buffer(wave_in, wave_out, None),
        }
    }
}

pub struct StreamingResampler {
    backend: ResamplerBackend,
    fs_in: u32,
    fs_out: u32,
    channels: usize,
    chunk_size: usize,
    max_chunk_frames: usize,
    pending_in: Vec<Vec<f32>>,
    in_buf: Vec<Vec<f32>>,
    out_buf: Vec<Vec<f32>>,
    interleave_buf: Vec<f32>,
    total_input_frames: u64,
    remaining_delay_to_skip: usize,
    emitted_output_frames: u64,
}

impl StreamingResampler {
    pub fn new(
        fs_in: u32,
        fs_out: u32,
        channels: usize,
        max_chunk_frames: usize,
        format: AudioFormat,
    ) -> ToolkitResult<Self> {
        if fs_in == 0 || fs_out == 0 || channels == 0 {
            return Err(ToolkitError::MalformedAudio {
                format,
                reason: "Invalid resampler configuration (zero sample rate or channels)."
                    .to_string(),
            });
        }

        let g = gcd_u64(fs_in as u64, fs_out as u64);
        let ratio_in = (fs_in as u64) / g;
        let ratio_out = (fs_out as u64) / g;
        let wanted_subsize = (RESAMPLER_CHUNK_FRAMES / RESAMPLER_SUB_CHUNKS) as u64;
        let fft_chunks = wanted_subsize.div_ceil(ratio_in.max(1)).max(1);
        let est_fft_out = fft_chunks.saturating_mul(ratio_out);

        let use_fft = ratio_in <= MAX_FFT_RATIO_TERM
            && ratio_out <= MAX_FFT_RATIO_TERM
            && est_fft_out <= MAX_FFT_OUTPUT_SIZE;

        let backend = if use_fft {
            let resampler = FftFixedIn::<f32>::new(
                fs_in as usize,
                fs_out as usize,
                RESAMPLER_CHUNK_FRAMES,
                RESAMPLER_SUB_CHUNKS,
                channels,
            )
            .map_err(|err| ToolkitError::MalformedAudio {
                format,
                reason: format!("Failed to initialize FFT resampler: {err}"),
            })?;
            ResamplerBackend::Fft(resampler)
        } else {
            let params = SincInterpolationParameters {
                sinc_len: 128,
                f_cutoff: 0.95,
                interpolation: SincInterpolationType::Linear,
                oversampling_factor: 128,
                window: WindowFunction::BlackmanHarris2,
            };
            let resampler = SincFixedIn::<f32>::new(
                (fs_out as f64) / (fs_in as f64),
                1.0,
                params,
                RESAMPLER_CHUNK_FRAMES,
                channels,
            )
            .map_err(|err| ToolkitError::MalformedAudio {
                format,
                reason: format!("Failed to initialize Sinc resampler: {err}"),
            })?;
            ResamplerBackend::Sinc(resampler)
        };

        let chunk_size = backend.input_frames_next().max(1);
        let out_buf = backend.output_buffer_allocate(true);
        let remaining_delay_to_skip = backend.output_delay();

        Ok(Self {
            backend,
            fs_in,
            fs_out,
            channels,
            chunk_size,
            max_chunk_frames: max_chunk_frames.max(1),
            pending_in: vec![Vec::with_capacity(chunk_size * 2); channels],
            in_buf: vec![vec![0.0; chunk_size]; channels],
            out_buf,
            interleave_buf: Vec::new(),
            total_input_frames: 0,
            remaining_delay_to_skip,
            emitted_output_frames: 0,
        })
    }

    pub fn push_chunk<F>(
        &mut self,
        chunk: &PcmChunk,
        format: AudioFormat,
        ctx: &AudioConversionContext<'_>,
        mut on_output: F,
    ) -> ToolkitResult<()>
    where
        F: FnMut(&PcmChunk, &AudioConversionContext<'_>) -> ToolkitResult<()>,
    {
        if chunk.is_empty() {
            return Ok(());
        }
        if chunk.channels() != self.channels {
            return Err(ToolkitError::MalformedAudio {
                format,
                reason: format!(
                    "Resampler input channel mismatch (expected {}, got {}).",
                    self.channels,
                    chunk.channels()
                ),
            });
        }

        for frame in chunk.interleaved().chunks_exact(self.channels) {
            for (ch, &sample) in frame.iter().enumerate() {
                self.pending_in[ch].push(sample);
            }
        }
        self.total_input_frames = self.total_input_frames.saturating_add(chunk.frames() as u64);

        while self.pending_in[0].len() >= self.chunk_size {
            ctx.cancel.check()?;
            for ch in 0..self.channels {
                self.in_buf[ch][..self.chunk_size]
                    .copy_from_slice(&self.pending_in[ch][..self.chunk_size]);
                self.pending_in[ch].drain(..self.chunk_size);
            }
            let (_, out_len) = self
                .backend
                .process_into_buffer(&self.in_buf, &mut self.out_buf)
                .map_err(|err| ToolkitError::MalformedAudio {
                    format,
                    reason: format!("Audio resampling failed: {err}"),
                })?;
            self.emit_output_frames(out_len, None, ctx, &mut on_output)?;
        }

        Ok(())
    }

    pub fn finish<F>(
        &mut self,
        format: AudioFormat,
        ctx: &AudioConversionContext<'_>,
        mut on_output: F,
    ) -> ToolkitResult<()>
    where
        F: FnMut(&PcmChunk, &AudioConversionContext<'_>) -> ToolkitResult<()>,
    {
        if self.total_input_frames == 0 {
            return Ok(());
        }

        let expected_output_frames = (((self.total_input_frames as u128)
            .saturating_mul(self.fs_out as u128)
            .saturating_add((self.fs_in as u128) / 2))
            / (self.fs_in as u128))
            .max(1)
            .min(u64::MAX as u128) as u64;

        if !self.pending_in[0].is_empty() {
            ctx.cancel.check()?;
            let (_, out_len) = self
                .backend
                .process_partial_into_buffer(Some(&self.pending_in), &mut self.out_buf)
                .map_err(|err| ToolkitError::MalformedAudio {
                    format,
                    reason: format!("Audio resampler tail processing failed: {err}"),
                })?;
            for ch in &mut self.pending_in {
                ch.clear();
            }
            let remaining_cap = expected_output_frames.saturating_sub(self.emitted_output_frames);
            self.emit_output_frames(out_len, Some(remaining_cap), ctx, &mut on_output)?;
        }

        for _ in 0..MAX_FLUSH_ROUNDS {
            if self.emitted_output_frames >= expected_output_frames {
                break;
            }
            ctx.cancel.check()?;
            let (_, out_len) = self
                .backend
                .process_partial_into_buffer(None::<&[Vec<f32>]>, &mut self.out_buf)
                .map_err(|err| ToolkitError::MalformedAudio {
                    format,
                    reason: format!("Audio resampler flush failed: {err}"),
                })?;
            if out_len == 0 {
                break;
            }
            let remaining_cap = expected_output_frames.saturating_sub(self.emitted_output_frames);
            self.emit_output_frames(out_len, Some(remaining_cap), ctx, &mut on_output)?;
        }

        Ok(())
    }

    fn emit_output_frames<F>(
        &mut self,
        produced_frames: usize,
        cap: Option<u64>,
        ctx: &AudioConversionContext<'_>,
        on_output: &mut F,
    ) -> ToolkitResult<()>
    where
        F: FnMut(&PcmChunk, &AudioConversionContext<'_>) -> ToolkitResult<()>,
    {
        let skip = self.remaining_delay_to_skip.min(produced_frames);
        self.remaining_delay_to_skip -= skip;
        let available = produced_frames.saturating_sub(skip);
        let to_emit = match cap {
            Some(limit) => available.min(limit.min(usize::MAX as u64) as usize),
            None => available,
        };
        if to_emit == 0 {
            return Ok(());
        }

        let mut offset = skip;
        let end = skip + to_emit;
        while offset < end {
            ctx.cancel.check()?;
            let slice_len = (end - offset).min(self.max_chunk_frames);
            self.interleave_buf.clear();
            self.interleave_buf
                .reserve(slice_len.saturating_mul(self.channels));
            for frame_idx in offset..(offset + slice_len) {
                for ch in 0..self.channels {
                    let sample = self.out_buf[ch]
                        .get(frame_idx)
                        .copied()
                        .unwrap_or(0.0);
                    self.interleave_buf.push(sanitize_finite(sample));
                }
            }
            if let Some(chunk) =
                PcmChunk::new_interleaved(core::mem::take(&mut self.interleave_buf), self.channels)
            {
                on_output(&chunk, ctx)?;
                self.emitted_output_frames =
                    self.emitted_output_frames.saturating_add(slice_len as u64);
            }
            offset += slice_len;
        }

        Ok(())
    }
}

pub struct AudioDspPipeline {
    source_format: AudioFormat,
    input_cursor: u64,
    trim_start_frame: u64,
    trim_end_frame: Option<u64>,
    finished: bool,
    pre_mix_target: Option<usize>,
    post_upmix_stereo: bool,
    resampler: Option<StreamingResampler>,
    max_chunk_frames: usize,
}

impl AudioDspPipeline {
    pub fn new(
        source: &AudioStreamInfo,
        spec: &AudioEncodeSpec,
        trim: Option<AudioTrimRange>,
        max_chunk_frames: usize,
    ) -> ToolkitResult<Self> {
        let max_chunk_frames = max_chunk_frames.max(1);
        let sr = source.sample_rate_hz as u128;
        let (trim_start_frame, trim_end_frame) = match trim {
            Some(range) if !range.is_empty() && range.is_valid() => {
                let start = range
                    .start_ms
                    .map(|ms| ((ms as u128).saturating_mul(sr) / 1000).min(u64::MAX as u128) as u64)
                    .unwrap_or(0);
                let end = range
                    .end_ms
                    .map(|ms| ((ms as u128).saturating_mul(sr) / 1000).min(u64::MAX as u128) as u64);
                (start, end)
            }
            _ => (0, None),
        };

        let src_ch = source.channels as usize;
        let dst_ch = spec.channels as usize;
        let (pre_mix_target, post_upmix_stereo) = if src_ch == 1 && dst_ch == 2 {
            // Up-mix mono -> stereo after resampling to cut FFT/sinc work in half.
            (None, true)
        } else if src_ch != dst_ch {
            (Some(dst_ch), false)
        } else {
            (None, false)
        };

        let resampler_channels = pre_mix_target.unwrap_or(src_ch);
        let resampler = if source.sample_rate_hz != spec.sample_rate_hz {
            Some(StreamingResampler::new(
                source.sample_rate_hz,
                spec.sample_rate_hz,
                resampler_channels,
                max_chunk_frames,
                source.source_format,
            )?)
        } else {
            None
        };

        Ok(Self {
            source_format: source.source_format,
            input_cursor: 0,
            trim_start_frame,
            trim_end_frame,
            finished: false,
            pre_mix_target,
            post_upmix_stereo,
            resampler,
            max_chunk_frames,
        })
    }

    pub fn is_finished(&self) -> bool {
        self.finished
    }

    pub fn trim_end_frame(&self) -> Option<u64> {
        self.trim_end_frame
    }

    pub fn push_chunk(
        &mut self,
        chunk: &PcmChunk,
        encode_stream: &mut dyn AudioEncodeStream,
        ctx: &AudioConversionContext<'_>,
    ) -> ToolkitResult<()> {
        if self.finished || chunk.is_empty() {
            return Ok(());
        }

        let chunk_start = self.input_cursor;
        let chunk_end = chunk_start.saturating_add(chunk.frames() as u64);
        self.input_cursor = chunk_end;

        let effective_start = chunk_start.max(self.trim_start_frame);
        let effective_end = match self.trim_end_frame {
            Some(limit) => {
                if chunk_end >= limit {
                    self.finished = true;
                }
                chunk_end.min(limit)
            }
            None => chunk_end,
        };

        if effective_end <= effective_start {
            return Ok(());
        }

        let channels = chunk.channels();
        let needs_slice = effective_start != chunk_start || effective_end != chunk_end;
        let needs_sanitize = chunk.interleaved().iter().any(|s| !s.is_finite());

        let owned_stage: Option<PcmChunk> = if needs_slice || needs_sanitize {
            let start_frame = (effective_start - chunk_start) as usize;
            let end_frame = (effective_end - chunk_start) as usize;
            let start_idx = start_frame.saturating_mul(channels);
            let end_idx = end_frame
                .saturating_mul(channels)
                .min(chunk.interleaved().len());
            let mut samples = chunk.interleaved()[start_idx..end_idx].to_vec();
            if needs_sanitize {
                for sample in &mut samples {
                    *sample = sanitize_finite(*sample);
                }
            }
            Some(
                PcmChunk::new_interleaved(samples, channels).ok_or_else(|| {
                    ToolkitError::MalformedAudio {
                        format: self.source_format,
                        reason: "Trimmed audio chunk is not aligned to channel count.".to_string(),
                    }
                })?,
            )
        } else {
            None
        };

        let trimmed = owned_stage.as_ref().unwrap_or(chunk);
        let mixed_stage = self
            .pre_mix_target
            .map(|target_ch| mix_channels(trimmed, target_ch));
        let ready_for_resample = mixed_stage.as_ref().unwrap_or(trimmed);

        let post_upmix = self.post_upmix_stereo;
        let max_frames = self.max_chunk_frames;

        if let Some(resampler) = self.resampler.as_mut() {
            resampler.push_chunk(
                ready_for_resample,
                self.source_format,
                ctx,
                |out_chunk, inner_ctx| {
                    emit_with_optional_upmix(out_chunk, post_upmix, max_frames, encode_stream, inner_ctx)
                },
            )?;
        } else {
            emit_with_optional_upmix(
                ready_for_resample,
                post_upmix,
                max_frames,
                encode_stream,
                ctx,
            )?;
        }

        Ok(())
    }

    pub fn finish(
        &mut self,
        encode_stream: &mut dyn AudioEncodeStream,
        ctx: &AudioConversionContext<'_>,
    ) -> ToolkitResult<()> {
        let post_upmix = self.post_upmix_stereo;
        let max_frames = self.max_chunk_frames;
        if let Some(resampler) = self.resampler.as_mut() {
            resampler.finish(self.source_format, ctx, |out_chunk, inner_ctx| {
                emit_with_optional_upmix(out_chunk, post_upmix, max_frames, encode_stream, inner_ctx)
            })?;
        }
        Ok(())
    }
}

fn emit_with_optional_upmix(
    chunk: &PcmChunk,
    upmix_to_stereo: bool,
    max_chunk_frames: usize,
    encode_stream: &mut dyn AudioEncodeStream,
    ctx: &AudioConversionContext<'_>,
) -> ToolkitResult<()> {
    if chunk.is_empty() {
        return Ok(());
    }

    let upmixed = if upmix_to_stereo && chunk.channels() == 1 {
        Some(mix_channels(chunk, 2))
    } else {
        None
    };
    let target = upmixed.as_ref().unwrap_or(chunk);

    if target.frames() <= max_chunk_frames {
        return encode_stream.write_chunk(target, ctx);
    }

    let channels = target.channels();
    let samples = target.interleaved();
    let mut offset_frames = 0usize;
    while offset_frames < target.frames() {
        ctx.cancel.check()?;
        let take_frames = (target.frames() - offset_frames).min(max_chunk_frames);
        let start = offset_frames * channels;
        let end = start + take_frames * channels;
        if let Some(slice_chunk) = PcmChunk::new_interleaved(samples[start..end].to_vec(), channels)
        {
            encode_stream.write_chunk(&slice_chunk, ctx)?;
        }
        offset_frames += take_frames;
    }

    Ok(())
}
