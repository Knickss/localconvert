use std::io::{Cursor, Write};

use ::image::{DynamicImage, GenericImageView, ImageReader, Rgb, RgbImage, Rgba, RgbaImage};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use flate2::write::GzEncoder;
use flate2::Compression;
use ico::IconDir;
use toolkit_core::engines::image::{
    ImageConversionContext, ImageConversionOptions, ImageConverterRegistry, ImageResizeSpec,
    ImageSafetyLimits, RgbColor,
};
use toolkit_core::engines::CancellationToken;
use toolkit_core::error::ToolkitError;
use toolkit_core::formats::{
    detect_image_format_from_bytes, probe_image_header_from_bytes, ImageCapabilityMatrix,
    ImageFormat,
};
use toolkit_core::io::TempJobDir;

fn make_ctx<'a>(
    options: &'a ImageConversionOptions,
    limits: &'a ImageSafetyLimits,
    cancel: &'a CancellationToken,
    staging: &'a TempJobDir,
) -> ImageConversionContext<'a> {
    ImageConversionContext {
        options,
        limits,
        cancel,
        staging_dir: staging,
    }
}

fn convert_bytes(
    registry: &ImageConverterRegistry,
    source: ImageFormat,
    target: ImageFormat,
    input_bytes: &[u8],
    options: &ImageConversionOptions,
    limits: &ImageSafetyLimits,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, ToolkitError> {
    let staging = TempJobDir::new("img-vec-modern-test")?;
    let ctx = make_ctx(options, limits, cancel, &staging);
    let mut input = Cursor::new(input_bytes);
    let mut output = Vec::new();
    registry.convert(source, target, &mut input, &mut output, &ctx)?;
    Ok(output)
}

fn encode_png(image: &DynamicImage) -> Vec<u8> {
    let mut out = Vec::new();
    image
        .write_to(&mut Cursor::new(&mut out), ::image::ImageFormat::Png)
        .expect("encode png fixture");
    out
}

fn decode_with_image(bytes: &[u8]) -> DynamicImage {
    ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .expect("guess format")
        .decode()
        .expect("decode image bytes")
}

fn gzip_bytes(data: &[u8]) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(data).expect("write gzip");
    encoder.finish().expect("finish gzip")
}

fn build_isobmff_box(box_type: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let total = (8 + payload.len()) as u32;
    let mut out = Vec::with_capacity(total as usize);
    out.extend_from_slice(&total.to_be_bytes());
    out.extend_from_slice(box_type);
    out.extend_from_slice(payload);
    out
}

fn build_synthetic_isobmff_with_ispe(major_brand: &[u8; 4], width: u32, height: u32) -> Vec<u8> {
    let mut ftyp_payload = Vec::new();
    ftyp_payload.extend_from_slice(major_brand);
    ftyp_payload.extend_from_slice(&0u32.to_be_bytes());
    ftyp_payload.extend_from_slice(b"mif1");
    ftyp_payload.extend_from_slice(major_brand);
    let ftyp = build_isobmff_box(b"ftyp", &ftyp_payload);

    let mut ispe_payload = Vec::new();
    ispe_payload.extend_from_slice(&0u32.to_be_bytes()); // version + flags
    ispe_payload.extend_from_slice(&width.to_be_bytes());
    ispe_payload.extend_from_slice(&height.to_be_bytes());
    let ispe = build_isobmff_box(b"ispe", &ispe_payload);
    let ipco = build_isobmff_box(b"ipco", &ispe);
    let iprp = build_isobmff_box(b"iprp", &ipco);

    let mut meta_payload = Vec::new();
    meta_payload.extend_from_slice(&0u32.to_be_bytes()); // FullBox version + flags
    meta_payload.extend_from_slice(&iprp);
    let meta = build_isobmff_box(b"meta", &meta_payload);

    let mut file = ftyp;
    file.extend_from_slice(&meta);
    file
}

fn build_sample_svg_with_data_uri() -> Vec<u8> {
    let embedded_png = encode_png(&DynamicImage::ImageRgb8(RgbImage::from_pixel(
        16,
        16,
        Rgb([16, 185, 129]),
    )));
    let data_uri = format!("data:image/png;base64,{}", BASE64.encode(&embedded_png));

    let svg = format!(
        r##"<?xml version="1.0" encoding="UTF-8"?>
<svg xmlns="http://www.w3.org/2000/svg" width="240" height="120" viewBox="0 0 240 120">
  <defs>
    <linearGradient id="grad" x1="0" y1="0" x2="1" y2="0">
      <stop offset="0%" stop-color="#e11d48"/>
      <stop offset="100%" stop-color="#2563eb"/>
    </linearGradient>
  </defs>
  <rect x="0" y="0" width="240" height="120" fill="#ffffff"/>
  <rect x="8" y="8" width="90" height="24" fill="url(#grad)"/>
  <image x="190" y="10" width="32" height="32" href="{data_uri}"/>
  <image x="190" y="50" width="20" height="20" href="https://example.invalid/blocked.png"/>
  <image x="190" y="80" width="20" height="20" href="C:/Windows/win.ini"/>
  <text x="12" y="64" font-family="sans-serif" font-size="20" fill="#111111">Hello Sans</text>
  <text x="12" y="88" font-family="serif" font-size="16" fill="#111111">Serif</text>
  <text x="12" y="110" font-family="monospace" font-size="16" fill="#111111">Mono</text>
</svg>"##
    );
    svg.into_bytes()
}

fn build_heic_rgb_fixture(width: u32, height: u32) -> Vec<u8> {
    let mut rgb = Vec::with_capacity((width * height * 3) as usize);
    for y in 0..height {
        for x in 0..width {
            let r = if x < width / 2 { 220 } else { 30 };
            let g = if y < height / 2 { 190 } else { 60 };
            let b = (((x + y) * 255) / (width + height).max(1)) as u8;
            rgb.extend_from_slice(&[r, g, b]);
        }
    }
    let opts = heifer::EncodeOptions::new()
        .with_quality(85)
        .with_max_threads(1);
    heifer::encode_rgb8(width, height, &rgb, &opts).expect("encode heic rgb fixture")
}

fn build_heic_rgba_fixture(width: u32, height: u32) -> Vec<u8> {
    let mut rgba = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            let alpha = if x < width / 3 { 0 } else { 255 };
            let r = if y < height / 2 { 200 } else { 40 };
            let g = 140u8;
            let b = 80u8;
            rgba.extend_from_slice(&[r, g, b, alpha]);
        }
    }
    let opts = heifer::EncodeOptions::new()
        .with_quality(85)
        .with_max_threads(1);
    heifer::encode_rgba8(width, height, &rgba, &opts).expect("encode heic rgba fixture")
}

fn build_orientation_exif_chunk(orientation: u16, make: &str) -> Vec<u8> {
    let mut make_bytes = make.as_bytes().to_vec();
    make_bytes.push(0);
    let make_count = make_bytes.len() as u32;
    let ifd_offset: u32 = 8;
    let num_entries: u16 = 2;
    let extra_data_offset: u32 = ifd_offset + 2 + u32::from(num_entries) * 12 + 4;

    let mut data = Vec::new();
    data.extend_from_slice(b"II");
    data.extend_from_slice(&42u16.to_le_bytes());
    data.extend_from_slice(&ifd_offset.to_le_bytes());
    data.extend_from_slice(&num_entries.to_le_bytes());

    // Entry 1: Make (0x010F), ASCII (2)
    data.extend_from_slice(&0x010Fu16.to_le_bytes());
    data.extend_from_slice(&2u16.to_le_bytes());
    data.extend_from_slice(&make_count.to_le_bytes());
    if make_count <= 4 {
        let mut padded = [0u8; 4];
        padded[..make_bytes.len()].copy_from_slice(&make_bytes);
        data.extend_from_slice(&padded);
    } else {
        data.extend_from_slice(&extra_data_offset.to_le_bytes());
    }

    // Entry 2: Orientation (0x0112), SHORT (3)
    data.extend_from_slice(&0x0112u16.to_le_bytes());
    data.extend_from_slice(&3u16.to_le_bytes());
    data.extend_from_slice(&1u32.to_le_bytes());
    data.extend_from_slice(&orientation.to_le_bytes());
    data.extend_from_slice(&0u16.to_le_bytes());

    data.extend_from_slice(&0u32.to_le_bytes());
    if make_count > 4 {
        data.extend_from_slice(&make_bytes);
    }
    data
}

fn build_rotated_exif_heic_fixture() -> Vec<u8> {
    let width = 64u32;
    let height = 32u32;
    let mut data = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            // Solid red square at raw top-left (0..16, 0..16) on white background.
            let (r, g, b) = if x < 16 && y < 16 {
                (235u16, 25u16, 25u16)
            } else {
                (250u16, 250u16, 250u16)
            };
            data.extend_from_slice(&[r, g, b, 255]);
        }
    }
    let img = heifer::Image::new(width, height, 8, false, data);
    let exif = build_orientation_exif_chunk(6, "TestPhone");
    let meta = heifer::Metadata::new().with_exif(exif);
    let opts = heifer::EncodeOptions::new()
        .with_quality(90)
        .with_max_threads(1);
    let raw_heic =
        heifer::encode_with_metadata(&img, &meta, &opts).expect("encode heic with exif");
    let patch = heifer::MetadataPatch::new().with_rotation(heifer::TransformAction::Set(1));
    heifer::remux_metadata(&raw_heic, &patch).expect("remux irot=1 onto heic")
}

fn count_dark_pixels(img: &RgbaImage, x0: u32, y0: u32, x1: u32, y1: u32) -> usize {
    let mut count = 0usize;
    for y in y0..y1.min(img.height()) {
        for x in x0..x1.min(img.width()) {
            let [r, g, b, a] = img.get_pixel(x, y).0;
            if a > 128 && r < 120 && g < 120 && b < 120 {
                count += 1;
            }
        }
    }
    count
}

#[test]
fn registry_covers_all_72_matrix_pairs_and_excludes_input_only_and_identity() {
    let registry = ImageConverterRegistry::with_builtin_engines();
    let matrix = ImageCapabilityMatrix::default();
    assert_eq!(matrix.pairs.len(), 72);

    for pair in &matrix.pairs {
        assert!(
            registry.can_convert(pair.source_format, pair.target_format),
            "expected builtin support for {} -> {}",
            pair.source_format,
            pair.target_format
        );
    }

    for fmt in ImageFormat::ALL {
        assert!(!registry.can_convert(fmt, fmt), "identity {fmt} must be false");
    }
    for input_only in ImageFormat::INPUT_ONLY {
        for source in ImageFormat::ALL {
            assert!(
                !registry.can_convert(source, input_only),
                "input-only {input_only} must never be a target"
            );
        }
    }
}

#[test]
fn svg_and_svgz_rasterize_offline_with_fonts_straight_alpha_and_blocked_refs() {
    let registry = ImageConverterRegistry::with_builtin_engines();
    let options = ImageConversionOptions::default();
    let limits = ImageSafetyLimits::desktop();
    let cancel = CancellationToken::new();

    let svg = build_sample_svg_with_data_uri();
    assert_eq!(detect_image_format_from_bytes(&svg, None), Some(ImageFormat::Svg));

    // Convert SVG to PNG, JPG, WEBP, ICO, and AVIF.
    for target in [
        ImageFormat::Png,
        ImageFormat::Jpg,
        ImageFormat::Webp,
        ImageFormat::Ico,
        ImageFormat::Avif,
    ] {
        let out = convert_bytes(&registry, ImageFormat::Svg, target, &svg, &options, &limits, &cancel)
            .unwrap_or_else(|err| panic!("svg -> {target} failed: {err}"));
        assert_eq!(detect_image_format_from_bytes(&out, None), Some(target));
        let meta = probe_image_header_from_bytes(&out, None).expect("probe output");
        assert_eq!(meta.format, target);
        assert!(meta.width.unwrap_or(0) > 0 && meta.height.unwrap_or(0) > 0);
    }

    let png_out = convert_bytes(
        &registry,
        ImageFormat::Svg,
        ImageFormat::Png,
        &svg,
        &options,
        &limits,
        &cancel,
    )
    .expect("svg -> png");
    let decoded = decode_with_image(&png_out).to_rgba8();
    assert_eq!(decoded.dimensions(), (240, 120));

    // Offline bundled fonts must produce dark glyphs in sans-serif, serif, and monospace bands.
    assert!(
        count_dark_pixels(&decoded, 10, 44, 150, 70) > 40,
        "sans-serif text band appears blank"
    );
    assert!(
        count_dark_pixels(&decoded, 10, 72, 100, 94) > 15,
        "serif text band appears blank"
    );
    assert!(
        count_dark_pixels(&decoded, 10, 94, 100, 116) > 15,
        "monospace text band appears blank"
    );

    // Embedded data: PNG should render emerald (#10B981) at (206, 26).
    let data_px = decoded.get_pixel(206, 26).0;
    assert!(
        data_px[1] > 150 && data_px[0] < 60 && data_px[2] > 90,
        "expected emerald data-uri image, got {data_px:?}"
    );

    // Semi-transparent fill must be demultiplied to straight RGBA (not darkened premultiplied).
    let alpha_svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16">
      <rect x="0" y="0" width="16" height="16" fill="rgb(200, 100, 50)" fill-opacity="0.5"/>
    </svg>"#;
    let alpha_png = convert_bytes(
        &registry,
        ImageFormat::Svg,
        ImageFormat::Png,
        alpha_svg,
        &options,
        &limits,
        &cancel,
    )
    .expect("semi-transparent svg -> png");
    let alpha_px = decode_with_image(&alpha_png).to_rgba8().get_pixel(8, 8).0;
    assert!((i16::from(alpha_px[3]) - 128).abs() <= 2, "unexpected alpha {alpha_px:?}");
    assert!((i16::from(alpha_px[0]) - 200).abs() <= 5, "expected straight R~200, got {alpha_px:?}");
    assert!((i16::from(alpha_px[1]) - 100).abs() <= 5, "expected straight G~100, got {alpha_px:?}");
    assert!((i16::from(alpha_px[2]) - 50).abs() <= 5, "expected straight B~50, got {alpha_px:?}");

    // Compressed .svgz converts cleanly to PNG and WEBP.
    let svgz = gzip_bytes(&svg);
    assert_eq!(detect_image_format_from_bytes(&svgz, None), Some(ImageFormat::Svg));
    for target in [ImageFormat::Png, ImageFormat::Webp] {
        let out = convert_bytes(&registry, ImageFormat::Svg, target, &svgz, &options, &limits, &cancel)
            .unwrap_or_else(|err| panic!("svgz -> {target} failed: {err}"));
        assert_eq!(detect_image_format_from_bytes(&out, None), Some(target));
        assert_eq!(decode_with_image(&out).dimensions(), (240, 120));
    }
}

#[test]
fn svg_vector_first_sizing_ico_frames_and_safety_limits() {
    let registry = ImageConverterRegistry::with_builtin_engines();
    let limits = ImageSafetyLimits::desktop();
    let cancel = CancellationToken::new();

    let icon_svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24">
      <circle cx="12" cy="12" r="10" fill="#10b981"/>
    </svg>"##;

    // FitWithin with upscaling renders directly at 256x256.
    let fit_opts = ImageConversionOptions {
        resize: ImageResizeSpec::FitWithin {
            max_width: Some(256),
            max_height: Some(256),
            do_not_upscale: false,
        },
        ..ImageConversionOptions::default()
    };
    let fitted = convert_bytes(
        &registry,
        ImageFormat::Svg,
        ImageFormat::Png,
        icon_svg,
        &fit_opts,
        &limits,
        &cancel,
    )
    .expect("svg fit 256x256");
    assert_eq!(decode_with_image(&fitted).dimensions(), (256, 256));

    // ScalePercent(400) renders 24x24 -> 96x96.
    let scale_opts = ImageConversionOptions {
        resize: ImageResizeSpec::ScalePercent { percent: 400 },
        ..ImageConversionOptions::default()
    };
    let scaled = convert_bytes(
        &registry,
        ImageFormat::Svg,
        ImageFormat::Png,
        icon_svg,
        &scale_opts,
        &limits,
        &cancel,
    )
    .expect("svg scale 400%");
    assert_eq!(decode_with_image(&scaled).dimensions(), (96, 96));

    // 24x24 SVG -> ICO (Original, multi_size = true) produces crisp [16, 32, 48, 256] entries.
    let ico_bytes = convert_bytes(
        &registry,
        ImageFormat::Svg,
        ImageFormat::Ico,
        icon_svg,
        &ImageConversionOptions::default(),
        &limits,
        &cancel,
    )
    .expect("svg -> multi ico");
    let dir = IconDir::read(Cursor::new(&ico_bytes)).expect("read ico dir");
    let sizes: Vec<(u32, u32)> = dir
        .entries()
        .iter()
        .map(|entry| (entry.width(), entry.height()))
        .collect();
    assert_eq!(sizes, vec![(16, 16), (32, 32), (48, 48), (256, 256)]);

    // Gzip bomb exceeding tight max_svg_xml_bytes returns MalformedImage.
    let huge_comment = "a".repeat(20_000);
    let bomb_svg = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16"><!--{huge_comment}--></svg>"#
    );
    let bomb_svgz = gzip_bytes(bomb_svg.as_bytes());
    let tight_limits = ImageSafetyLimits {
        max_svg_xml_bytes: 2048,
        ..ImageSafetyLimits::desktop()
    };
    assert!(matches!(
        convert_bytes(
            &registry,
            ImageFormat::Svg,
            ImageFormat::Png,
            &bomb_svgz,
            &ImageConversionOptions::default(),
            &tight_limits,
            &cancel,
        ),
        Err(ToolkitError::MalformedImage {
            format: ImageFormat::Svg,
            ..
        })
    ));

    // Oversized viewBox SVG fails safety limit before pixmap allocation.
    let oversized_svg = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20000 20000"><rect width="10" height="10"/></svg>"#;
    assert!(matches!(
        convert_bytes(
            &registry,
            ImageFormat::Svg,
            ImageFormat::Png,
            oversized_svg,
            &ImageConversionOptions::default(),
            &limits,
            &cancel,
        ),
        Err(ToolkitError::ImageDimensionsTooLarge { .. })
    ));
}

#[test]
fn avif_two_way_alpha_quality_roundtrips_and_errors() {
    let registry = ImageConverterRegistry::with_builtin_engines();
    let options = ImageConversionOptions::default().with_quality(85);
    let limits = ImageSafetyLimits::desktop();
    let cancel = CancellationToken::new();

    // Transparent PNG -> AVIF -> PNG preserves alpha and dimensions.
    let rgba = RgbaImage::from_fn(48, 32, |x, _| {
        if x < 16 {
            Rgba([200, 50, 50, 0])
        } else {
            Rgba([20, 180, 120, 255])
        }
    });
    let png_bytes = encode_png(&DynamicImage::ImageRgba8(rgba));
    let avif_bytes = convert_bytes(
        &registry,
        ImageFormat::Png,
        ImageFormat::Avif,
        &png_bytes,
        &options,
        &limits,
        &cancel,
    )
    .expect("png -> avif");
    assert_eq!(detect_image_format_from_bytes(&avif_bytes, None), Some(ImageFormat::Avif));
    let avif_meta = probe_image_header_from_bytes(&avif_bytes, None).expect("probe avif");
    assert_eq!((avif_meta.width, avif_meta.height), (Some(48), Some(32)));

    let png_back = convert_bytes(
        &registry,
        ImageFormat::Avif,
        ImageFormat::Png,
        &avif_bytes,
        &options,
        &limits,
        &cancel,
    )
    .expect("avif -> png");
    let decoded = decode_with_image(&png_back).to_rgba8();
    assert_eq!(decoded.dimensions(), (48, 32));
    assert!(
        decoded.get_pixel(4, 16)[3] <= 10,
        "expected transparent pixel, got {:?}",
        decoded.get_pixel(4, 16)
    );
    let opaque_px = decoded.get_pixel(36, 16).0;
    assert!(
        opaque_px[3] >= 245 && opaque_px[1] > 140,
        "expected opaque green pixel, got {opaque_px:?}"
    );

    // JPG -> AVIF -> JPG and WEBP -> AVIF -> WEBP round-trips.
    let opaque_src = encode_png(&DynamicImage::ImageRgb8(RgbImage::from_fn(40, 28, |x, y| {
        Rgb([(x * 6) as u8, (y * 8) as u8, 120])
    })));
    for format in [ImageFormat::Jpg, ImageFormat::Webp] {
        let seed = convert_bytes(
            &registry,
            ImageFormat::Png,
            format,
            &opaque_src,
            &options,
            &limits,
            &cancel,
        )
        .unwrap_or_else(|err| panic!("png -> {format} failed: {err}"));
        let to_avif = convert_bytes(
            &registry,
            format,
            ImageFormat::Avif,
            &seed,
            &options,
            &limits,
            &cancel,
        )
        .unwrap_or_else(|err| panic!("{format} -> avif failed: {err}"));
        assert_eq!(detect_image_format_from_bytes(&to_avif, None), Some(ImageFormat::Avif));
        let back = convert_bytes(
            &registry,
            ImageFormat::Avif,
            format,
            &to_avif,
            &options,
            &limits,
            &cancel,
        )
        .unwrap_or_else(|err| panic!("avif -> {format} failed: {err}"));
        assert_eq!(detect_image_format_from_bytes(&back, None), Some(format));
        assert_eq!(decode_with_image(&back).dimensions(), (40, 28));
    }

    // Quality parameter impacts output size on detailed pixels.
    let detailed = RgbImage::from_fn(128, 128, |x, y| {
        let v = x.wrapping_mul(37).wrapping_add(y.wrapping_mul(91)) ^ (x.wrapping_mul(y));
        Rgb([
            (v & 0xFF) as u8,
            ((v >> 3) & 0xFF) as u8,
            ((v >> 6) & 0xFF) as u8,
        ])
    });
    let detailed_png = encode_png(&DynamicImage::ImageRgb8(detailed));
    let avif_high = convert_bytes(
        &registry,
        ImageFormat::Png,
        ImageFormat::Avif,
        &detailed_png,
        &ImageConversionOptions::default().with_quality(95),
        &limits,
        &cancel,
    )
    .expect("avif q=95");
    let avif_low = convert_bytes(
        &registry,
        ImageFormat::Png,
        ImageFormat::Avif,
        &detailed_png,
        &ImageConversionOptions::default().with_quality(20),
        &limits,
        &cancel,
    )
    .expect("avif q=20");
    assert!(
        avif_high.len() > avif_low.len(),
        "expected q=95 ({}) > q=20 ({})",
        avif_high.len(),
        avif_low.len()
    );

    // Oversized synthetic AVIF ispe header returns ImageDimensionsTooLarge.
    let bomb_avif = build_synthetic_isobmff_with_ispe(b"avif", 20_000, 20_000);
    assert!(matches!(
        convert_bytes(
            &registry,
            ImageFormat::Avif,
            ImageFormat::Png,
            &bomb_avif,
            &options,
            &limits,
            &cancel,
        ),
        Err(ToolkitError::ImageDimensionsTooLarge {
            width: 20_000,
            height: 20_000,
            ..
        })
    ));

    // Truncated AVIF returns MalformedImage without panicking.
    let truncated_avif = build_isobmff_box(b"ftyp", b"avif\0\0\0\0mif1avif");
    assert!(matches!(
        convert_bytes(
            &registry,
            ImageFormat::Avif,
            ImageFormat::Png,
            &truncated_avif,
            &options,
            &limits,
            &cancel,
        ),
        Err(ToolkitError::MalformedImage {
            format: ImageFormat::Avif,
            ..
        })
    ));
}

#[test]
fn heic_rescue_decodes_rgb_alpha_and_rejects_oversized_or_corrupt_inputs() {
    let registry = ImageConverterRegistry::with_builtin_engines();
    let options = ImageConversionOptions::default();
    let limits = ImageSafetyLimits::desktop();
    let cancel = CancellationToken::new();

    let heic_rgb = build_heic_rgb_fixture(64, 48);
    assert_eq!(detect_image_format_from_bytes(&heic_rgb, None), Some(ImageFormat::Heic));
    let meta = probe_image_header_from_bytes(&heic_rgb, None).expect("probe heic");
    assert_eq!((meta.format, meta.width, meta.height), (ImageFormat::Heic, Some(64), Some(48)));

    for target in [
        ImageFormat::Jpg,
        ImageFormat::Png,
        ImageFormat::Webp,
        ImageFormat::Avif,
    ] {
        let out = convert_bytes(
            &registry,
            ImageFormat::Heic,
            target,
            &heic_rgb,
            &options,
            &limits,
            &cancel,
        )
        .unwrap_or_else(|err| panic!("heic -> {target} failed: {err}"));
        assert_eq!(detect_image_format_from_bytes(&out, None), Some(target));
        let out_meta = probe_image_header_from_bytes(&out, None).expect("probe heic output");
        assert_eq!((out_meta.width, out_meta.height), (Some(64), Some(48)));
    }

    // Alpha HEIC -> PNG keeps transparency; -> JPG composites onto white.
    let heic_rgba = build_heic_rgba_fixture(48, 32);
    let png_from_heic = convert_bytes(
        &registry,
        ImageFormat::Heic,
        ImageFormat::Png,
        &heic_rgba,
        &options,
        &limits,
        &cancel,
    )
    .expect("alpha heic -> png");
    let decoded_png = decode_with_image(&png_from_heic).to_rgba8();
    assert_eq!(decoded_png.dimensions(), (48, 32));
    assert!(
        decoded_png.get_pixel(4, 16)[3] <= 10,
        "expected transparent pixel from HEIC alpha, got {:?}",
        decoded_png.get_pixel(4, 16)
    );
    assert!(
        decoded_png.get_pixel(36, 16)[3] >= 245,
        "expected opaque pixel from HEIC alpha, got {:?}",
        decoded_png.get_pixel(36, 16)
    );

    let jpg_from_heic = convert_bytes(
        &registry,
        ImageFormat::Heic,
        ImageFormat::Jpg,
        &heic_rgba,
        &ImageConversionOptions {
            background: RgbColor::WHITE,
            ..ImageConversionOptions::default().with_quality(95)
        },
        &limits,
        &cancel,
    )
    .expect("alpha heic -> jpg");
    let decoded_jpg = decode_with_image(&jpg_from_heic).to_rgb8();
    assert!(
        decoded_jpg.get_pixel(4, 16).0.iter().all(|&c| c >= 240),
        "expected white composite, got {:?}",
        decoded_jpg.get_pixel(4, 16)
    );

    // Oversized synthetic HEIC ispe header returns ImageDimensionsTooLarge.
    let bomb_heic = build_synthetic_isobmff_with_ispe(b"heic", 20_000, 20_000);
    assert!(matches!(
        convert_bytes(
            &registry,
            ImageFormat::Heic,
            ImageFormat::Png,
            &bomb_heic,
            &options,
            &limits,
            &cancel,
        ),
        Err(ToolkitError::ImageDimensionsTooLarge {
            width: 20_000,
            height: 20_000,
            ..
        })
    ));

    // Truncated / malformed HEIC returns MalformedImage or UnsupportedImageFeature cleanly.
    let truncated_heic = build_isobmff_box(b"ftyp", b"heic\0\0\0\0mif1heic");
    assert!(matches!(
        convert_bytes(
            &registry,
            ImageFormat::Heic,
            ImageFormat::Png,
            &truncated_heic,
            &options,
            &limits,
            &cancel,
        ),
        Err(ToolkitError::MalformedImage {
            format: ImageFormat::Heic,
            ..
        }) | Err(ToolkitError::UnsupportedImageFeature {
            format: ImageFormat::Heic,
            ..
        })
    ));
}

#[test]
fn heic_irot_rotation_and_exif_stripping_or_reset_behave_accurately() {
    let registry = ImageConverterRegistry::with_builtin_engines();
    let limits = ImageSafetyLimits::desktop();
    let cancel = CancellationToken::new();
    let rotated_heic = build_rotated_exif_heic_fixture();

    let meta = probe_image_header_from_bytes(&rotated_heic, None).expect("probe rotated heic");
    assert_eq!(meta.format, ImageFormat::Heic);
    assert_eq!((meta.width, meta.height), (Some(32), Some(64)));

    // Default strip_metadata = true: upright swapped dimensions (32x64), red marker rotated
    // from top-left (0..16, 0..16) to bottom-left (0..16, 48..64) under irot=1 (90° CCW),
    // and zero EXIF tags remaining.
    let strip_opts = ImageConversionOptions::default().with_quality(95);
    for target in [ImageFormat::Png, ImageFormat::Jpg] {
        let out = convert_bytes(
            &registry,
            ImageFormat::Heic,
            target,
            &rotated_heic,
            &strip_opts,
            &limits,
            &cancel,
        )
        .unwrap_or_else(|err| panic!("rotated heic -> {target} stripped failed: {err}"));
        let decoded = decode_with_image(&out).to_rgb8();
        assert_eq!(
            decoded.dimensions(),
            (32, 64),
            "expected swapped upright dims for {target}"
        );
        let bottom_left = decoded.get_pixel(8, 56).0;
        let top_left = decoded.get_pixel(8, 8).0;
        assert!(
            bottom_left[0] > 180 && bottom_left[1] < 80 && bottom_left[2] < 80,
            "marker should rotate to bottom-left for {target}, got {bottom_left:?}"
        );
        assert!(
            top_left[0] > 200 && top_left[1] > 200 && top_left[2] > 200,
            "top-left should be white for {target}, got {top_left:?}"
        );
        assert!(
            exif::Reader::new()
                .read_from_container(&mut Cursor::new(&out))
                .is_err(),
            "EXIF metadata must be stripped for {target}"
        );
    }

    // strip_metadata = false: non-orientation EXIF tags survive with Orientation reset to 1.
    let keep_opts = ImageConversionOptions {
        strip_metadata: false,
        ..ImageConversionOptions::default().with_quality(95)
    };
    let kept_png = convert_bytes(
        &registry,
        ImageFormat::Heic,
        ImageFormat::Png,
        &rotated_heic,
        &keep_opts,
        &limits,
        &cancel,
    )
    .expect("rotated heic -> png kept");
    let decoded_kept = decode_with_image(&kept_png).to_rgb8();
    assert_eq!(decoded_kept.dimensions(), (32, 64));
    let parsed = exif::Reader::new()
        .read_from_container(&mut Cursor::new(&kept_png))
        .expect("preserved EXIF expected in png");
    assert_eq!(
        parsed
            .get_field(exif::Tag::Make, exif::In::PRIMARY)
            .map(|f| f.display_value().to_string()),
        Some("\"TestPhone\"".to_string())
    );
    assert_eq!(
        parsed
            .get_field(exif::Tag::Orientation, exif::In::PRIMARY)
            .and_then(|f| f.value.get_uint(0)),
        Some(1),
        "Orientation must be reset to 1"
    );
}

#[test]
fn phase3_engines_respect_pre_canceled_token() {
    let registry = ImageConverterRegistry::with_builtin_engines();
    let options = ImageConversionOptions::default();
    let limits = ImageSafetyLimits::desktop();
    let canceled = CancellationToken::new();
    canceled.cancel();

    let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16"/>"#;
    let png = encode_png(&DynamicImage::ImageRgb8(RgbImage::from_pixel(
        16,
        16,
        Rgb([10, 20, 30]),
    )));
    let avif_hdr = build_isobmff_box(b"ftyp", b"avif\0\0\0\0mif1avif");
    let heic_hdr = build_isobmff_box(b"ftyp", b"heic\0\0\0\0mif1heic");

    for (src, dst, payload) in [
        (ImageFormat::Svg, ImageFormat::Png, &svg[..]),
        (ImageFormat::Png, ImageFormat::Avif, &png[..]),
        (ImageFormat::Avif, ImageFormat::Png, &avif_hdr[..]),
        (ImageFormat::Heic, ImageFormat::Jpg, &heic_hdr[..]),
    ] {
        assert!(
            matches!(
                convert_bytes(&registry, src, dst, payload, &options, &limits, &canceled),
                Err(ToolkitError::Canceled)
            ),
            "expected Canceled for {src} -> {dst}"
        );
    }
}
