use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use ::image::metadata::Orientation;
use ::image::{DynamicImage, RgbImage, RgbaImage};
use heifer::{DecodeControl, Error as HeiferError, Image as HeiferImage, Options as HeiferOptions};

use crate::engines::ReadSeek;
use crate::error::{ToolkitError, ToolkitResult};
use crate::formats::{detect_image_format_from_bytes, ImageFormat};

use super::transform::{check_header_limits, sanitize_preserved_exif};
use super::{DecodedImage, ImageConversionContext};

const STREAM_CHUNK_BYTES: usize = 64 * 1024;
const MAX_ISOBMFF_CONTAINER_BYTES: u64 = 256 * 1024 * 1024;

struct CancelBridgeGuard {
    state: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<JoinHandle<()>>,
}

impl Drop for CancelBridgeGuard {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.state;
        if let Ok(mut done) = lock.lock() {
            *done = true;
            cvar.notify_one();
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Decodes a still AVIF or HEIC/HEIF container through `heifer` with strict
/// pre-decode dimension checks, memory budgets, single-threaded execution,
/// and cooperative cancellation.
pub(super) fn read_isobmff_image(
    input: &mut dyn ReadSeek,
    format: ImageFormat,
    ctx: &ImageConversionContext<'_>,
) -> ToolkitResult<DecodedImage> {
    ctx.cancel.check()?;
    let _dims_hint = check_header_limits(input, format, ctx.limits)?;

    let max_container_bytes = ctx.limits.max_decoded_bytes.min(MAX_ISOBMFF_CONTAINER_BYTES);
    let raw_bytes = read_container_bounded(input, format, max_container_bytes, ctx)?;

    if detect_image_format_from_bytes(&raw_bytes, None) != Some(format) {
        return Err(ToolkitError::MalformedImage {
            format,
            reason: format!("Container bytes do not match {format} format."),
        });
    }

    if let Ok(info) = heifer::read_info(&raw_bytes) {
        ctx.limits
            .validate_dimensions_for_format(format, info.width, info.height)?;
        if !info.has_primary_image && info.has_sequence {
            return Err(ToolkitError::UnsupportedImageFeature {
                format,
                reason: "Image sequences without a primary still image are not supported."
                    .to_string(),
            });
        }
    }

    ctx.cancel.check()?;

    let options = HeiferOptions::new()
        .with_max_threads(1)
        .with_max_pixels(ctx.limits.max_pixels)
        .with_max_memory_bytes(ctx.limits.max_decoded_bytes)
        .with_fallback_to_coded_color(true);

    // Attach a tile-boundary progress callback capturing only the raw AtomicBool flags
    // (never DecodeControl itself, avoiding an Arc reference cycle).
    let base_control = DecodeControl::new();
    let heifer_cancel_flag = base_control.cancel_flag();
    let cancel_for_cb = ctx.cancel.as_atomic();
    let heifer_control = base_control.with_progress(move |_| {
        if cancel_for_cb.load(Ordering::Acquire) {
            heifer_cancel_flag.store(true, Ordering::Release);
        }
    });

    let bridge_state = Arc::new((Mutex::new(false), Condvar::new()));
    let cancel_handle = ctx.cancel.as_atomic();
    let watcher_state = Arc::clone(&bridge_state);
    let watcher_flag = heifer_control.cancel_flag();
    let handle = thread::Builder::new()
        .name("heifer-cancel-bridge".to_string())
        .spawn(move || {
            let (lock, cvar) = &*watcher_state;
            let mut done = match lock.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            while !*done {
                if cancel_handle.load(Ordering::Acquire) {
                    watcher_flag.store(true, Ordering::Release);
                    return;
                }
                let (guard, _) = match cvar.wait_timeout(done, Duration::from_millis(10)) {
                    Ok(res) => res,
                    Err(poisoned) => poisoned.into_inner(),
                };
                done = guard;
            }
        })
        .ok();
    let bridge_guard = CancelBridgeGuard {
        state: bridge_state,
        handle,
    };

    let decode_result =
        heifer::decode_srgb_rgba8_with_control(&raw_bytes, &options, &heifer_control);
    drop(bridge_guard);

    ctx.cancel.check()?;
    let decoded_heifer = decode_result.map_err(|err| map_heifer_error(err, format, ctx))?;
    ctx.limits
        .validate_dimensions_for_format(format, decoded_heifer.width, decoded_heifer.height)?;

    let dynamic = heifer_image_to_dynamic(decoded_heifer, format)?;

    // heifer applies container irot/imir/clap transforms during decode and explicitly
    // notes in Exif::orientation() docs not to rotate decoded HEIF pixels again.
    let (exif_metadata, icc_profile) = if ctx.options.strip_metadata {
        (None, None)
    } else {
        let exif = heifer::read_metadata(&raw_bytes)
            .ok()
            .and_then(|meta| meta.exif)
            .and_then(|raw| {
                let exif_orient = heifer::Exif::parse(&raw)
                    .and_then(|parsed| parsed.orientation())
                    .unwrap_or(1);
                let applied_orient =
                    Orientation::from_exif(exif_orient as u8).unwrap_or(Orientation::NoTransforms);
                sanitize_preserved_exif(Some(raw), applied_orient)
            });
        // Pixels are already converted to sRGB by decode_srgb_rgba8_with_control,
        // so do not attach the original source ICC profile (e.g. Display P3).
        (exif, None)
    };

    let mut decoded = DecodedImage::new(dynamic, format);
    decoded.exif_metadata = exif_metadata;
    decoded.icc_profile = icc_profile;
    Ok(decoded)
}

fn read_container_bounded(
    input: &mut dyn ReadSeek,
    format: ImageFormat,
    max_bytes: u64,
    ctx: &ImageConversionContext<'_>,
) -> ToolkitResult<Vec<u8>> {
    let mut out = Vec::new();
    let mut chunk = [0u8; STREAM_CHUNK_BYTES];

    loop {
        ctx.cancel.check()?;
        let n = match input.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err.into()),
        };

        let next_len = (out.len() as u64).saturating_add(n as u64);
        if next_len > max_bytes {
            return Err(ToolkitError::ImageDimensionsTooLarge {
                width: 0,
                height: 0,
                max_dimension: ctx.limits.max_dimension,
                max_pixels: ctx.limits.max_pixels,
            });
        }
        out.extend_from_slice(&chunk[..n]);
    }

    if out.is_empty() {
        return Err(ToolkitError::MalformedImage {
            format,
            reason: "Image stream is empty.".to_string(),
        });
    }

    Ok(out)
}

fn heifer_image_to_dynamic(
    image: HeiferImage<u8>,
    format: ImageFormat,
) -> ToolkitResult<DynamicImage> {
    let expected_len = (image.width as usize)
        .checked_mul(image.height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| ToolkitError::MalformedImage {
            format,
            reason: "Decoded image buffer length overflow.".to_string(),
        })?;

    if image.data.len() != expected_len {
        return Err(ToolkitError::MalformedImage {
            format,
            reason: "Decoded image buffer length did not match dimensions.".to_string(),
        });
    }

    if image.has_alpha {
        let rgba = RgbaImage::from_raw(image.width, image.height, image.data).ok_or_else(|| {
            ToolkitError::MalformedImage {
                format,
                reason: "Failed to construct RGBA image buffer.".to_string(),
            }
        })?;
        Ok(DynamicImage::ImageRgba8(rgba))
    } else {
        let width = image.width;
        let height = image.height;
        let rgb_raw = image.into_rgb8();
        let rgb = RgbImage::from_raw(width, height, rgb_raw).ok_or_else(|| {
            ToolkitError::MalformedImage {
                format,
                reason: "Failed to construct RGB image buffer.".to_string(),
            }
        })?;
        Ok(DynamicImage::ImageRgb8(rgb))
    }
}

fn map_heifer_error(
    err: HeiferError,
    format: ImageFormat,
    ctx: &ImageConversionContext<'_>,
) -> ToolkitError {
    match err {
        HeiferError::Cancelled => ToolkitError::Canceled,
        HeiferError::LimitExceeded(_) => ToolkitError::ImageDimensionsTooLarge {
            width: 0,
            height: 0,
            max_dimension: ctx.limits.max_dimension,
            max_pixels: ctx.limits.max_pixels,
        },
        HeiferError::Unsupported(reason) => ToolkitError::UnsupportedImageFeature { format, reason },
        other => ToolkitError::MalformedImage {
            format,
            reason: other.to_string(),
        },
    }
}
