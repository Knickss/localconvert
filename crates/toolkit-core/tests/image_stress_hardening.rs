use std::collections::HashMap;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use ::image::codecs::png::{CompressionType, FilterType, PngEncoder};
use ::image::codecs::webp::WebPEncoder;
use ::image::{ExtendedColorType, ImageEncoder, RgbImage, Rgba, RgbaImage};
use toolkit_core::engines::image::{
    ImageConversionContext, ImageConversionOptions, ImageConverterRegistry, ImageResizeSpec,
    ImageSafetyLimits,
};
use toolkit_core::engines::CancellationToken;
use toolkit_core::error::ToolkitError;
use toolkit_core::formats::{
    detect_image_format_from_bytes, probe_image_header_from_bytes, FormatRole, ImageFormat,
};
use toolkit_core::io::{InputSource, TempJobDir};
use toolkit_core::jobs::{
    inspect_local_image_paths, ImageJobRequest, JobErrorCode, JobProgressEvent, JobScheduler,
    PlatformResourceProfile,
};

static STRESS_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TestDir {
    path: PathBuf,
}

impl TestDir {
    fn new(label: &str) -> Self {
        let seq = STRESS_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "localconvert-stress-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create test dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

type EventLog = Arc<(Mutex<Vec<JobProgressEvent>>, Condvar)>;

fn make_event_log() -> (EventLog, impl Fn(JobProgressEvent) + Send + Sync + 'static) {
    let log = Arc::new((Mutex::new(Vec::new()), Condvar::new()));
    let writer = Arc::clone(&log);
    let cb = move |event: JobProgressEvent| {
        let (lock, cvar) = &*writer;
        let mut guard = lock.lock().expect("lock events");
        guard.push(event);
        cvar.notify_all();
    };
    (log, cb)
}

fn count_terminal(events: &[JobProgressEvent]) -> usize {
    events
        .iter()
        .filter(|e| {
            matches!(
                e,
                JobProgressEvent::Completed { .. }
                    | JobProgressEvent::Failed { .. }
                    | JobProgressEvent::Canceled { .. }
            )
        })
        .count()
}

fn wait_for_terminal(log: &EventLog, expected: usize, timeout: Duration) -> Vec<JobProgressEvent> {
    let (lock, cvar) = &**log;
    let deadline = Instant::now() + timeout;
    let mut guard = lock.lock().expect("lock events");
    while count_terminal(&guard) < expected {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            panic!(
                "timed out waiting for {expected} terminal events; got: {:?}",
                *guard
            );
        }
        let (next, _) = cvar.wait_timeout(guard, remaining).expect("wait events");
        guard = next;
    }
    guard.clone()
}

fn wait_for_first_running(log: &EventLog, timeout: Duration) {
    let (lock, cvar) = &**log;
    let deadline = Instant::now() + timeout;
    let mut guard = lock.lock().expect("lock events");
    while !guard
        .iter()
        .any(|e| matches!(e, JobProgressEvent::Running { .. }))
    {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            panic!("timed out waiting for Running event; got: {:?}", *guard);
        }
        let (next, _) = cvar.wait_timeout(guard, remaining).expect("wait running");
        guard = next;
    }
}

fn assert_no_tmp_files(dir: &Path) {
    let leftovers: Vec<String> = fs::read_dir(dir)
        .expect("read dir")
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".tmp"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "unexpected leftover .tmp files in {}: {leftovers:?}",
        dir.display()
    );
}

fn assert_staging_empty(staging_root: &Path) {
    let entries: Vec<String> = fs::read_dir(staging_root)
        .expect("read staging root")
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        entries.is_empty(),
        "expected empty staging root {}, found: {entries:?}",
        staging_root.display()
    );
}

fn encode_fast_rgb_png(width: u32, height: u32) -> Vec<u8> {
    let img = RgbImage::from_fn(width, height, |x, y| {
        let r = ((x * 251 + y * 13) & 0xFF) as u8;
        let g = ((y * 241 + x * 7) & 0xFF) as u8;
        let b = (((x ^ y) * 19) & 0xFF) as u8;
        ::image::Rgb([r, g, b])
    });
    let mut out = Vec::new();
    let encoder =
        PngEncoder::new_with_quality(&mut out, CompressionType::Fast, FilterType::NoFilter);
    encoder
        .write_image(img.as_raw(), width, height, ExtendedColorType::Rgb8)
        .expect("encode fast rgb png");
    out
}

fn encode_alpha_png(width: u32, height: u32) -> Vec<u8> {
    let img = RgbaImage::from_fn(width, height, |x, _y| {
        let alpha = if x < width / 3 { 0 } else { 255 };
        Rgba([30, 160, 120, alpha])
    });
    let mut out = Vec::new();
    let encoder =
        PngEncoder::new_with_quality(&mut out, CompressionType::Fast, FilterType::NoFilter);
    encoder
        .write_image(img.as_raw(), width, height, ExtendedColorType::Rgba8)
        .expect("encode alpha png");
    out
}

fn encode_webp(width: u32, height: u32) -> Vec<u8> {
    let img = RgbImage::from_fn(width, height, |x, y| {
        ::image::Rgb([(x * 5) as u8, (y * 7) as u8, 180])
    });
    let mut out = Vec::new();
    WebPEncoder::new_lossless(&mut out)
        .write_image(img.as_raw(), width, height, ExtendedColorType::Rgb8)
        .expect("encode webp");
    out
}

fn encode_avif_via_registry(registry: &ImageConverterRegistry, width: u32, height: u32) -> Vec<u8> {
    let png = encode_fast_rgb_png(width, height);
    let options = ImageConversionOptions::default().with_quality(80);
    let limits = ImageSafetyLimits::desktop();
    let cancel = CancellationToken::new();
    let staging = TempJobDir::new("stress-avif-fixture").expect("create staging");
    let ctx = ImageConversionContext {
        options: &options,
        limits: &limits,
        cancel: &cancel,
        staging_dir: &staging,
    };
    let mut out = Vec::new();
    registry
        .convert(
            ImageFormat::Png,
            ImageFormat::Avif,
            &mut Cursor::new(&png),
            &mut out,
            &ctx,
        )
        .expect("encode avif fixture");
    out
}

fn encode_heic_rgb(width: u32, height: u32) -> Vec<u8> {
    let mut rgb = Vec::with_capacity((width * height * 3) as usize);
    for y in 0..height {
        for x in 0..width {
            rgb.push(((x * 220) / width.max(1)) as u8);
            rgb.push(((y * 200) / height.max(1)) as u8);
            rgb.push((((x + y) * 180) / (width + height).max(1)) as u8);
        }
    }
    let opts = heifer::EncodeOptions::new()
        .with_quality(85)
        .with_max_threads(1);
    heifer::encode_rgb8(width, height, &rgb, &opts).expect("encode heic fixture")
}

fn simple_svg(width: u32, height: u32) -> Vec<u8> {
    format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}" viewBox="0 0 {width} {height}"><rect width="{width}" height="{height}" fill="#10b981"/><circle cx="{cx}" cy="{cy}" r="{r}" fill="#ffffff"/></svg>"##,
        cx = width / 2,
        cy = height / 2,
        r = width.min(height) / 4
    )
    .into_bytes()
}

fn complex_svg(width: u32, height: u32) -> Vec<u8> {
    let mut xml = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}" viewBox="0 0 {width} {height}"><rect width="{width}" height="{height}" fill="#0f172a"/>"##
    );
    for i in 0..90u32 {
        let x = (i * 11) % (width - 60);
        let y = (i * 13) % (height - 60);
        let color = if i.is_multiple_of(2) {
            "#10b981"
        } else {
            "#38bdf8"
        };
        xml.push_str(&format!(
            r##"<rect x="{x}" y="{y}" width="54" height="36" rx="6" fill="{color}" fill-opacity="0.7"/>"##
        ));
    }
    for i in 0..70u32 {
        let cx = 30 + ((i * 17) % (width - 60));
        let cy = 30 + ((i * 19) % (height - 60));
        let r = 12 + (i % 18);
        xml.push_str(&format!(
            r##"<circle cx="{cx}" cy="{cy}" r="{r}" fill="#f8fafc" fill-opacity="0.45"/>"##
        ));
    }
    xml.push_str("</svg>");
    xml.into_bytes()
}

fn build_isobmff_box(box_type: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let total = (8 + payload.len()) as u32;
    let mut out = Vec::with_capacity(total as usize);
    out.extend_from_slice(&total.to_be_bytes());
    out.extend_from_slice(box_type);
    out.extend_from_slice(payload);
    out
}

fn build_ico_with_corrupt_entry(entry_payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    // ICONDIR: reserved=0, type=1 (icon), count=1
    out.extend_from_slice(&[0x00, 0x00, 0x01, 0x00, 0x01, 0x00]);
    // ICONDIRENTRY: 16x16, 0 colors, reserved=0, planes=1, bpp=32, size, offset=22
    out.extend_from_slice(&[16, 16, 0, 0]);
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&(entry_payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&22u32.to_le_bytes());
    out.extend_from_slice(entry_payload);
    out
}

fn build_bmp_header_with_corrupt_body() -> Vec<u8> {
    // Valid 40-byte BITMAPINFOHEADER declaring 16x16 24-bit RGB, followed by truncated pixel data.
    let data_offset: u32 = 54;
    let file_size: u32 = 58;
    let mut out = Vec::new();
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&file_size.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&data_offset.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes()); // biSize
    out.extend_from_slice(&16i32.to_le_bytes()); // biWidth
    out.extend_from_slice(&16i32.to_le_bytes()); // biHeight
    out.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    out.extend_from_slice(&24u16.to_le_bytes()); // biBitCount
    out.extend_from_slice(&0u32.to_le_bytes()); // biCompression = BI_RGB
    out.extend_from_slice(&[0u8; 20]); // remainder of header
    out.extend_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD]); // truncated body
    out
}

fn image_request(
    job_id: &str,
    path: &Path,
    source_format: Option<ImageFormat>,
    target_format: ImageFormat,
    output_dir: Option<&Path>,
    options: ImageConversionOptions,
) -> ImageJobRequest {
    ImageJobRequest {
        job_id: job_id.to_string(),
        input: InputSource::from_path(path),
        source_format,
        target_format,
        output_dir: output_dir.map(Path::to_path_buf),
        options,
    }
}

#[test]
fn misnamed_downloads_inspect_and_convert_by_magic_bytes_without_overwriting() {
    let work = TestDir::new("misnamed");
    let staging_root = work.path().join("staging");
    fs::create_dir_all(&staging_root).expect("create staging");

    let registry = Arc::new(ImageConverterRegistry::with_builtin_engines());

    let webp_bytes = encode_webp(48, 32);
    let png_bytes = encode_alpha_png(32, 32);
    let avif_bytes = encode_avif_via_registry(&registry, 40, 24);
    let heic_bytes = encode_heic_rgb(48, 32);
    let svg_bytes = simple_svg(64, 64);

    struct MisnamedCase<'a> {
        name: &'a str,
        bytes: &'a [u8],
        true_format: ImageFormat,
        role: FormatRole,
        dims: (u32, u32),
        target: ImageFormat,
        expected_out_name: &'a str,
    }

    let cases = [
        MisnamedCase {
            name: "photo.jpg",
            bytes: &webp_bytes,
            true_format: ImageFormat::Webp,
            role: FormatRole::TwoWay,
            dims: (48, 32),
            target: ImageFormat::Jpg,
            expected_out_name: "photo (1).jpg",
        },
        MisnamedCase {
            name: "avatar.jpeg",
            bytes: &png_bytes,
            true_format: ImageFormat::Png,
            role: FormatRole::TwoWay,
            dims: (32, 32),
            target: ImageFormat::Webp,
            expected_out_name: "avatar.webp",
        },
        MisnamedCase {
            name: "banner.png",
            bytes: &avif_bytes,
            true_format: ImageFormat::Avif,
            role: FormatRole::TwoWay,
            dims: (40, 24),
            target: ImageFormat::Png,
            expected_out_name: "banner (1).png",
        },
        MisnamedCase {
            name: "iphone.jpg",
            bytes: &heic_bytes,
            true_format: ImageFormat::Heic,
            role: FormatRole::InputOnly,
            dims: (48, 32),
            target: ImageFormat::Jpg,
            expected_out_name: "iphone (1).jpg",
        },
        MisnamedCase {
            name: "icon.png",
            bytes: &svg_bytes,
            true_format: ImageFormat::Svg,
            role: FormatRole::InputOnly,
            dims: (64, 64),
            target: ImageFormat::Png,
            expected_out_name: "icon (1).png",
        },
    ];

    let mut paths = Vec::new();
    for case in &cases {
        let p = work.path().join(case.name);
        fs::write(&p, case.bytes).expect("write misnamed input");
        paths.push(p);
    }

    let path_strings: Vec<String> = paths
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    let inspected = inspect_local_image_paths(&path_strings);
    assert_eq!(inspected.len(), cases.len());

    for (info, case) in inspected.iter().zip(cases.iter()) {
        assert!(info.supported, "expected {} supported: {info:?}", case.name);
        assert_eq!(
            info.detected_format,
            Some(case.true_format),
            "format for {}",
            case.name
        );
        assert_eq!(info.source_role, Some(case.role), "role for {}", case.name);
        assert_eq!(
            (info.width, info.height),
            (Some(case.dims.0), Some(case.dims.1)),
            "dims for {}",
            case.name
        );
        assert_eq!(info.error, None);
    }

    let scheduler = JobScheduler::with_registries(
        Arc::new(toolkit_core::engines::ConverterRegistry::new()),
        registry,
        PlatformResourceProfile::custom(4, 64 * 1024),
        staging_root.clone(),
    );

    let requests: Vec<ImageJobRequest> = paths
        .iter()
        .zip(cases.iter())
        .enumerate()
        .map(|(idx, (path, case))| {
            image_request(
                &format!("misnamed-{idx}"),
                path,
                None,
                case.target,
                None,
                ImageConversionOptions::default(),
            )
        })
        .collect();

    let (log, cb) = make_event_log();
    let job_ids = scheduler.submit_image_batch(requests, cb);
    let events = wait_for_terminal(&log, cases.len(), Duration::from_secs(30));
    assert_eq!(scheduler.active_job_count(), 0);

    for (idx, (job_id, case)) in job_ids.iter().zip(cases.iter()).enumerate() {
        let (out_path, out_size) = events
            .iter()
            .find_map(|e| match e {
                JobProgressEvent::Completed {
                    job_id: id,
                    output_path,
                    output_size,
                } if id == job_id => Some((output_path.clone(), *output_size)),
                _ => None,
            })
            .unwrap_or_else(|| panic!("case {idx} ({}) did not complete: {events:?}", case.name));

        assert_eq!(out_path, work.path().join(case.expected_out_name));
        assert!(out_size > 0);
        let out_bytes = fs::read(&out_path).expect("read output");
        assert_eq!(out_bytes.len() as u64, out_size);
        let meta = probe_image_header_from_bytes(&out_bytes, None).expect("probe output");
        assert_eq!(meta.format, case.target);
        assert_eq!((meta.width, meta.height), (Some(case.dims.0), Some(case.dims.1)));

        // Original misnamed input file must remain completely untouched.
        assert_eq!(fs::read(&paths[idx]).expect("read original"), case.bytes);
    }

    assert_no_tmp_files(work.path());
    assert_staging_empty(&staging_root);
}

#[test]
fn same_stem_parallel_image_collisions_never_overwrite_and_leave_no_temp_artifacts() {
    let work = TestDir::new("collisions");
    let staging_root = work.path().join("staging");
    let output_dir_1 = work.path().join("out-parallel");
    let output_dir_2 = work.path().join("out-sentinel");
    fs::create_dir_all(&staging_root).expect("create staging");
    fs::create_dir_all(&output_dir_1).expect("create out1");
    fs::create_dir_all(&output_dir_2).expect("create out2");

    let heic_bytes = encode_heic_rgb(48, 32);
    let png_bytes = encode_fast_rgb_png(40, 30);
    let webp_bytes = encode_webp(36, 28);
    let svg_bytes = simple_svg(64, 64);

    let sources = [
        ("photo.heic", heic_bytes.as_slice()),
        ("photo.png", png_bytes.as_slice()),
        ("photo.webp", webp_bytes.as_slice()),
        ("photo.svg", svg_bytes.as_slice()),
    ];
    let mut source_paths = Vec::new();
    for (name, bytes) in &sources {
        let p = work.path().join(name);
        fs::write(&p, bytes).expect("write same-stem source");
        source_paths.push(p);
    }

    let scheduler = JobScheduler::with_registries(
        Arc::new(toolkit_core::engines::ConverterRegistry::new()),
        Arc::new(ImageConverterRegistry::with_builtin_engines()),
        PlatformResourceProfile::custom(4, 64 * 1024),
        staging_root.clone(),
    );

    // Parallel conversion of 4 distinct same-stem inputs into an empty folder.
    let (log1, cb1) = make_event_log();
    let reqs1 = source_paths
        .iter()
        .enumerate()
        .map(|(idx, p)| {
            image_request(
                &format!("collide-{idx}"),
                p,
                None,
                ImageFormat::Jpg,
                Some(&output_dir_1),
                ImageConversionOptions::default(),
            )
        })
        .collect();
    let ids1 = scheduler.submit_image_batch(reqs1, cb1);
    let events1 = wait_for_terminal(&log1, 4, Duration::from_secs(30));

    let mut out_paths_1: Vec<PathBuf> = ids1
        .iter()
        .map(|id| {
            events1
                .iter()
                .find_map(|e| match e {
                    JobProgressEvent::Completed {
                        job_id,
                        output_path,
                        ..
                    } if job_id == id => Some(output_path.clone()),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("missing Completed for {id}: {events1:?}"))
        })
        .collect();
    out_paths_1.sort();
    assert_eq!(
        out_paths_1,
        vec![
            output_dir_1.join("photo (1).jpg"),
            output_dir_1.join("photo (2).jpg"),
            output_dir_1.join("photo (3).jpg"),
            output_dir_1.join("photo.jpg"),
        ]
    );

    let mut observed_dims: Vec<(u32, u32)> = out_paths_1
        .iter()
        .map(|p| {
            let bytes = fs::read(p).expect("read collided jpg");
            let meta = probe_image_header_from_bytes(&bytes, None).expect("probe jpg");
            assert_eq!(meta.format, ImageFormat::Jpg);
            (meta.width.unwrap_or(0), meta.height.unwrap_or(0))
        })
        .collect();
    observed_dims.sort();
    assert_eq!(observed_dims, vec![(36, 28), (40, 30), (48, 32), (64, 64)]);

    // Pre-seeded sentinel photo.jpg must remain untouched.
    let sentinel_path = output_dir_2.join("photo.jpg");
    let sentinel_bytes = b"SENTINEL_USER_FILE_DO_NOT_OVERWRITE";
    fs::write(&sentinel_path, sentinel_bytes).expect("write sentinel");

    let (log2, cb2) = make_event_log();
    let reqs2 = vec![
        image_request(
            "sentinel-heic",
            &source_paths[0],
            None,
            ImageFormat::Jpg,
            Some(&output_dir_2),
            ImageConversionOptions::default(),
        ),
        image_request(
            "sentinel-png",
            &source_paths[1],
            None,
            ImageFormat::Jpg,
            Some(&output_dir_2),
            ImageConversionOptions::default(),
        ),
    ];
    let ids2 = scheduler.submit_image_batch(reqs2, cb2);
    let events2 = wait_for_terminal(&log2, 2, Duration::from_secs(30));

    let mut out_paths_2: Vec<PathBuf> = ids2
        .iter()
        .map(|id| {
            events2
                .iter()
                .find_map(|e| match e {
                    JobProgressEvent::Completed {
                        job_id,
                        output_path,
                        ..
                    } if job_id == id => Some(output_path.clone()),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("missing Completed for {id}: {events2:?}"))
        })
        .collect();
    out_paths_2.sort();
    assert_eq!(
        out_paths_2,
        vec![
            output_dir_2.join("photo (1).jpg"),
            output_dir_2.join("photo (2).jpg"),
        ]
    );
    assert_eq!(
        fs::read(&sentinel_path).expect("read sentinel"),
        sentinel_bytes
    );

    // Originals, temp files, and staging dir checks.
    for (path, (_, bytes)) in source_paths.iter().zip(sources.iter()) {
        assert_eq!(fs::read(path).expect("read original"), *bytes);
    }
    assert_no_tmp_files(&output_dir_1);
    assert_no_tmp_files(&output_dir_2);
    assert_staging_empty(&staging_root);
}

#[test]
fn mid_conversion_cooperative_cancellation_aborts_heavy_jobs_and_purges_staging() {
    let work = TestDir::new("cancel-heavy");
    let staging_root = work.path().join("staging");
    let output_dir = work.path().join("out");
    fs::create_dir_all(&staging_root).expect("create staging");
    fs::create_dir_all(&output_dir).expect("create out");

    let png_4k = encode_fast_rgb_png(3840, 2160);
    let png_avif_src = encode_fast_rgb_png(256, 256);
    let svg_complex = complex_svg(1024, 1024);
    let heic_large = encode_heic_rgb(256, 192);

    let registry = Arc::new(ImageConverterRegistry::with_builtin_engines());
    let limits = ImageSafetyLimits::desktop();

    // Part A: Deterministic mid-stage cancellation at the first progress callback (20% or 25%).
    let resize_opts = ImageConversionOptions {
        resize: ImageResizeSpec::FitWithin {
            max_width: Some(1920),
            max_height: Some(1080),
            do_not_upscale: true,
        },
        ..ImageConversionOptions::default()
    };
    let default_opts = ImageConversionOptions::default();

    let stage_cases: [(&str, ImageFormat, ImageFormat, &[u8], &ImageConversionOptions); 5] = [
        ("4k-png-jpg", ImageFormat::Png, ImageFormat::Jpg, &png_4k, &resize_opts),
        ("png-avif", ImageFormat::Png, ImageFormat::Avif, &png_avif_src, &default_opts),
        ("svg-ico", ImageFormat::Svg, ImageFormat::Ico, &svg_complex, &default_opts),
        ("svg-png", ImageFormat::Svg, ImageFormat::Png, &svg_complex, &default_opts),
        ("heic-png", ImageFormat::Heic, ImageFormat::Png, &heic_large, &default_opts),
    ];

    for (label, src, dst, payload, options) in stage_cases {
        let cancel = CancellationToken::new();
        let staging = TempJobDir::in_root(&staging_root, label).expect("create job staging");
        let ctx = ImageConversionContext {
            options,
            limits: &limits,
            cancel: &cancel,
            staging_dir: &staging,
        };
        let mut output = Vec::new();
        let cancel_handle = cancel.clone();
        let mut saw_first_stage = false;
        let result = registry.convert_with_progress(
            src,
            dst,
            &mut Cursor::new(payload),
            &mut output,
            &ctx,
            |pct, _| {
                if !saw_first_stage && pct >= 20 {
                    saw_first_stage = true;
                    cancel_handle.cancel();
                }
            },
        );
        assert!(saw_first_stage, "expected first progress callback for {label}");
        assert!(
            matches!(result, Err(ToolkitError::Canceled)),
            "expected Canceled for {label}, got: {result:?}"
        );
        drop(staging);
        assert_staging_empty(&staging_root);
    }

    // Part B: Live JobScheduler mid-flight batch cancellation.
    let uhd_path = work.path().join("uhd.png");
    let avif_src_path = work.path().join("avif_src.png");
    let vector_path = work.path().join("vector.svg");
    let heic_src_path = work.path().join("heic_src.heic");
    fs::write(&uhd_path, &png_4k).expect("write uhd");
    fs::write(&avif_src_path, &png_avif_src).expect("write avif_src");
    fs::write(&vector_path, &svg_complex).expect("write vector");
    fs::write(&heic_src_path, &heic_large).expect("write heic_src");

    let scheduler = JobScheduler::with_registries(
        Arc::new(toolkit_core::engines::ConverterRegistry::new()),
        registry,
        PlatformResourceProfile::custom(2, 64 * 1024),
        staging_root.clone(),
    );

    let (log, cb) = make_event_log();
    let requests = vec![
        image_request(
            "heavy-avif",
            &avif_src_path,
            Some(ImageFormat::Png),
            ImageFormat::Avif,
            Some(&output_dir),
            default_opts.clone(),
        ),
        image_request(
            "heavy-uhd",
            &uhd_path,
            Some(ImageFormat::Png),
            ImageFormat::Jpg,
            Some(&output_dir),
            resize_opts,
        ),
        image_request(
            "heavy-svg-ico",
            &vector_path,
            Some(ImageFormat::Svg),
            ImageFormat::Ico,
            Some(&output_dir),
            default_opts.clone(),
        ),
        image_request(
            "heavy-heic",
            &heic_src_path,
            Some(ImageFormat::Heic),
            ImageFormat::Png,
            Some(&output_dir),
            default_opts,
        ),
    ];

    let job_ids = scheduler.submit_image_batch(requests, cb);
    wait_for_first_running(&log, Duration::from_secs(10));
    let _ = scheduler.cancel_jobs(&job_ids);

    let events = wait_for_terminal(&log, 4, Duration::from_secs(45));
    assert_eq!(scheduler.active_job_count(), 0);

    let canceled_ids: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            JobProgressEvent::Canceled { job_id } => Some(job_id.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        canceled_ids.len() >= 2,
        "expected at least 2 canceled heavy jobs, got {}: {events:?}",
        canceled_ids.len()
    );

    let expected_outputs: HashMap<&str, &str> = HashMap::from([
        ("heavy-avif", "avif_src.avif"),
        ("heavy-uhd", "uhd.jpg"),
        ("heavy-svg-ico", "vector.ico"),
        ("heavy-heic", "heic_src.png"),
    ]);
    for id in canceled_ids {
        let filename = expected_outputs[id];
        assert!(
            !output_dir.join(filename).exists(),
            "canceled job {id} must not leave output file {filename}"
        );
    }

    assert_no_tmp_files(&output_dir);
    assert_staging_empty(&staging_root);
}

#[test]
fn truncated_and_corrupted_headers_for_all_10_formats_return_malformed_image_without_panicking() {
    let work = TestDir::new("malformed-all");
    let staging_root = work.path().join("staging");
    let output_dir = work.path().join("out");
    fs::create_dir_all(&staging_root).expect("create staging");
    fs::create_dir_all(&output_dir).expect("create out");

    let registry = Arc::new(ImageConverterRegistry::with_builtin_engines());
    let options = ImageConversionOptions::default();
    let limits = ImageSafetyLimits::desktop();
    let cancel = CancellationToken::new();

    let png_trunc = b"\x89PNG\r\n\x1A\n\x00\x00\x00\x0DIHDR\x00\x00\x00\x10";
    let jpg_trunc = &[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F'];
    let webp_trunc = b"RIFF\x20\x00\x00\x00WEBPVP8 \x10\x00\x00\x00\xAA\xBB";
    let avif_ftyp = build_isobmff_box(b"ftyp", b"avif\0\0\0\0mif1avif");
    let avif_corrupt = {
        let mut v = avif_ftyp.clone();
        v.extend_from_slice(&build_isobmff_box(b"meta", &[0, 0, 0, 0, 0, 0, 0, 1]));
        v
    };
    let heic_ftyp = build_isobmff_box(b"ftyp", b"heic\0\0\0\0mif1heic");
    let heic_corrupt = {
        let mut v = heic_ftyp.clone();
        v.extend_from_slice(&build_isobmff_box(b"meta", &[0, 0, 0, 0, 0, 0, 0, 1]));
        v
    };
    let gif_trunc = b"GIF89a\x10\x00\x10\x00\x80\x00\x00\x00\x00\x00";
    let bmp_trunc_hdr = b"BM\x36\x00\x00\x00\x00\x00\x00\x00\x36\x00\x00\x00";
    let bmp_corrupt_body = build_bmp_header_with_corrupt_body();
    let tiff_trunc = b"II\x2A\x00\x08\x00\x00\x00";
    let tiff_corrupt = b"II\x2A\x00\x08\x00\x00\x00\x01\x00\x00\x01\x03\x00\x01\x00\x00\x00\x10\x00\x00\x00\x00\x00\x00\x00";
    let ico_trunc_dir = &[0x00, 0x00, 0x01, 0x00, 0x02, 0x00, 16, 16, 0, 0];
    let ico_corrupt_png = build_ico_with_corrupt_entry(png_trunc);
    let ico_corrupt_bmp = build_ico_with_corrupt_entry(b"\x28\x00\x00\x00\x10\x00\x00\x00\x20\x00");
    let svg_trunc_xml = br#"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32"><rect"#;
    let svgz_trunc = &[0x1F, 0x8B, 0x08, 0x00, 0x00];

    let mut per_format_cases: HashMap<ImageFormat, Vec<&[u8]>> = HashMap::new();
    per_format_cases.insert(
        ImageFormat::Png,
        vec![
            b"",
            b"not-a-valid-image-payload",
            b"\x89PNG\r\n",
            png_trunc,
        ],
    );
    per_format_cases.insert(
        ImageFormat::Jpg,
        vec![b"", b"not-a-valid-image-payload", &[0xFF, 0xD8], jpg_trunc],
    );
    per_format_cases.insert(
        ImageFormat::Webp,
        vec![b"", b"not-a-valid-image-payload", b"RIFF\x04\x00", webp_trunc],
    );
    per_format_cases.insert(
        ImageFormat::Avif,
        vec![
            b"",
            b"not-a-valid-image-payload",
            &avif_ftyp[..8],
            &avif_ftyp,
            &avif_corrupt,
        ],
    );
    per_format_cases.insert(
        ImageFormat::Gif,
        vec![b"", b"not-a-valid-image-payload", b"GIF8", gif_trunc],
    );
    per_format_cases.insert(
        ImageFormat::Bmp,
        vec![
            b"",
            b"not-a-valid-image-payload",
            b"BM",
            bmp_trunc_hdr,
            &bmp_corrupt_body,
        ],
    );
    per_format_cases.insert(
        ImageFormat::Tiff,
        vec![
            b"",
            b"not-a-valid-image-payload",
            b"II\x2A",
            tiff_trunc,
            tiff_corrupt,
        ],
    );
    per_format_cases.insert(
        ImageFormat::Ico,
        vec![
            b"",
            b"not-a-valid-image-payload",
            &[0x00, 0x00, 0x01],
            ico_trunc_dir,
            &ico_corrupt_png,
            &ico_corrupt_bmp,
        ],
    );
    per_format_cases.insert(
        ImageFormat::Heic,
        vec![
            b"",
            b"not-a-valid-image-payload",
            &heic_ftyp[..8],
            &heic_ftyp,
            &heic_corrupt,
        ],
    );
    per_format_cases.insert(
        ImageFormat::Svg,
        vec![
            b"",
            b"not-a-valid-image-payload",
            b"<svg",
            svg_trunc_xml,
            svgz_trunc,
        ],
    );

    let mut scheduler_requests = Vec::new();
    for format in ImageFormat::ALL {
        let payloads = per_format_cases
            .get(&format)
            .expect("cases defined for every ImageFormat");
        let target = if format == ImageFormat::Png {
            ImageFormat::Webp
        } else {
            ImageFormat::Png
        };

        for (idx, payload) in payloads.iter().enumerate() {
            let _ = detect_image_format_from_bytes(payload, None);
            let _ = probe_image_header_from_bytes(payload, None);

            let staging = TempJobDir::in_root(&staging_root, "malformed-direct")
                .expect("create staging dir");
            let ctx = ImageConversionContext {
                options: &options,
                limits: &limits,
                cancel: &cancel,
                staging_dir: &staging,
            };
            let mut out = Vec::new();
            let err = registry
                .convert(format, target, &mut Cursor::new(payload), &mut out, &ctx)
                .expect_err("malformed payload must fail");
            assert!(
                matches!(err, ToolkitError::MalformedImage { format: got, .. } if got == format),
                "expected MalformedImage({format}) for case {idx}, got: {err:?}"
            );

            if format == ImageFormat::Svg {
                let mut ico_out = Vec::new();
                let ico_err = registry
                    .convert(
                        ImageFormat::Svg,
                        ImageFormat::Ico,
                        &mut Cursor::new(payload),
                        &mut ico_out,
                        &ctx,
                    )
                    .expect_err("malformed SVG -> ICO must fail");
                assert!(
                    matches!(
                        ico_err,
                        ToolkitError::MalformedImage {
                            format: ImageFormat::Svg,
                            ..
                        }
                    ),
                    "expected MalformedImage(SVG) for SVG->ICO case {idx}, got: {ico_err:?}"
                );
            }
        }

        // Write one truncated payload per format to exercise full JobScheduler error classification.
        let truncated_sample = payloads[3];
        let file_path = work
            .path()
            .join(format!("corrupt-{}.{}", format.primary_extension(), format.primary_extension()));
        fs::write(&file_path, truncated_sample).expect("write corrupt fixture");
        scheduler_requests.push(image_request(
            &format!("bad-{}", format.primary_extension()),
            &file_path,
            Some(format),
            target,
            Some(&output_dir),
            options.clone(),
        ));
    }

    let scheduler = JobScheduler::with_registries(
        Arc::new(toolkit_core::engines::ConverterRegistry::new()),
        registry,
        PlatformResourceProfile::custom(4, 64 * 1024),
        staging_root.clone(),
    );

    let (log, cb) = make_event_log();
    let job_ids = scheduler.submit_image_batch(scheduler_requests, cb);
    let events = wait_for_terminal(&log, ImageFormat::ALL.len(), Duration::from_secs(30));
    assert_eq!(scheduler.active_job_count(), 0);

    for job_id in &job_ids {
        assert!(
            events.iter().any(|e| matches!(
                e,
                JobProgressEvent::Failed {
                    job_id: id,
                    error_code: JobErrorCode::MalformedImage,
                    ..
                } if id == job_id
            )),
            "expected Failed(MalformedImage) for {job_id}, got: {events:?}"
        );
    }

    assert_no_tmp_files(&output_dir);
    assert_staging_empty(&staging_root);
}
