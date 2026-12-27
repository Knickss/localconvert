use std::io::Cursor;

use ::image::codecs::jpeg::JpegEncoder;
use ::image::codecs::png::PngEncoder;
use ::image::codecs::webp::WebPEncoder;
use ::image::{
    ColorType, DynamicImage, ExtendedColorType, GenericImageView, ImageEncoder, ImageReader, Rgb,
    RgbImage, Rgba, RgbaImage,
};
use ico::{IconDir, IconDirEntry, IconImage, ResourceType};
use toolkit_core::engines::image::{
    ImageConversionContext, ImageConversionOptions, ImageConverterRegistry, ImageResizeSpec,
    ImageSafetyLimits, RgbColor,
};
use toolkit_core::engines::CancellationToken;
use toolkit_core::error::ToolkitError;
use toolkit_core::formats::{
    detect_image_format_from_bytes, probe_image_header_from_bytes, ImageFormat,
};
use toolkit_core::io::TempJobDir;

const CORE_RASTER_FORMATS: [ImageFormat; 7] = [
    ImageFormat::Png,
    ImageFormat::Jpg,
    ImageFormat::Webp,
    ImageFormat::Gif,
    ImageFormat::Bmp,
    ImageFormat::Tiff,
    ImageFormat::Ico,
];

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
    let staging = TempJobDir::new("img-raster-test")?;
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

fn build_sample_rgba(width: u32, height: u32) -> RgbaImage {
    RgbaImage::from_fn(width, height, |x, y| {
        let r = ((x * 255) / width.max(1)) as u8;
        let g = ((y * 255) / height.max(1)) as u8;
        let b = (((x + y) * 127) / (width + height).max(1)) as u8;
        let a = if x < 4 && y < 4 { 0 } else { 255 };
        Rgba([r, g, b, a])
    })
}

fn build_orientation_exif_chunk(orientation: u16, make: &str) -> Vec<u8> {
    // Minimal little-endian TIFF header + IFD0 containing Make (0x010F) and Orientation (0x0112).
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

    // Next IFD offset = 0
    data.extend_from_slice(&0u32.to_le_bytes());
    if make_count > 4 {
        data.extend_from_slice(&make_bytes);
    }
    data
}

fn build_oriented_rgb_fixture(width: u32, height: u32) -> RgbImage {
    // White canvas with a solid red 16x16 square at raw top-left (0..16, 0..16).
    RgbImage::from_fn(width, height, |x, y| {
        if x < 16 && y < 16 {
            Rgb([240, 20, 20])
        } else {
            Rgb([250, 250, 250])
        }
    })
}

fn build_minimal_oriented_tiff(img: &RgbImage, orientation: u16) -> Vec<u8> {
    let width = img.width();
    let height = img.height();
    let pixels = img.as_raw();
    let ifd_offset = 8u32;
    let num_entries = 10u16;
    let bits_offset = ifd_offset + 2 + u32::from(num_entries) * 12 + 4;
    let strip_offset = bits_offset + 6;

    let mut out = Vec::new();
    out.extend_from_slice(b"II");
    out.extend_from_slice(&42u16.to_le_bytes());
    out.extend_from_slice(&ifd_offset.to_le_bytes());
    out.extend_from_slice(&num_entries.to_le_bytes());

    let push_entry = |buf: &mut Vec<u8>, tag: u16, ty: u16, count: u32, value: u32| {
        buf.extend_from_slice(&tag.to_le_bytes());
        buf.extend_from_slice(&ty.to_le_bytes());
        buf.extend_from_slice(&count.to_le_bytes());
        buf.extend_from_slice(&value.to_le_bytes());
    };

    // Tags must be sorted by ascending tag ID per TIFF 6.0.
    push_entry(&mut out, 0x0100, 4, 1, width); // ImageWidth (LONG)
    push_entry(&mut out, 0x0101, 4, 1, height); // ImageLength (LONG)
    push_entry(&mut out, 0x0102, 3, 3, bits_offset); // BitsPerSample (SHORT[3])
    push_entry(&mut out, 0x0103, 3, 1, 1); // Compression = None
    push_entry(&mut out, 0x0106, 3, 1, 2); // PhotometricInterpretation = RGB
    push_entry(&mut out, 0x0111, 4, 1, strip_offset); // StripOffsets
    push_entry(&mut out, 0x0112, 3, 1, u32::from(orientation)); // Orientation
    push_entry(&mut out, 0x0115, 3, 1, 3); // SamplesPerPixel = 3
    push_entry(&mut out, 0x0116, 4, 1, height); // RowsPerStrip (LONG)
    push_entry(&mut out, 0x0117, 4, 1, pixels.len() as u32); // StripByteCounts (LONG)
    out.extend_from_slice(&0u32.to_le_bytes()); // Next IFD = 0

    // BitsPerSample values: [8, 8, 8]
    out.extend_from_slice(&8u16.to_le_bytes());
    out.extend_from_slice(&8u16.to_le_bytes());
    out.extend_from_slice(&8u16.to_le_bytes());
    out.extend_from_slice(pixels);
    out
}

fn read_exif_from_bytes(bytes: &[u8]) -> Option<exif::Exif> {
    let mut cursor = Cursor::new(bytes);
    exif::Reader::new().read_from_container(&mut cursor).ok()
}

fn decode_with_image(bytes: &[u8]) -> DynamicImage {
    ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .expect("guess format")
        .decode()
        .expect("decode image bytes")
}

#[test]
fn registry_supports_all_42_core_raster_pairs_and_excludes_input_only_and_identity() {
    let registry = ImageConverterRegistry::with_builtin_engines();

    let mut supported_count = 0usize;
    for &src in &CORE_RASTER_FORMATS {
        assert!(!registry.can_convert(src, src), "identity {src} must be false");
        for &dst in &CORE_RASTER_FORMATS {
            if src == dst {
                continue;
            }
            assert!(
                registry.can_convert(src, dst),
                "expected builtin support for {src} -> {dst}"
            );
            supported_count += 1;
        }
    }
    assert_eq!(supported_count, 42);

    for input_only in [ImageFormat::Heic, ImageFormat::Svg] {
        assert!(
            !registry.can_convert(ImageFormat::Png, input_only),
            "input-only format {input_only} must never be a conversion target"
        );
    }
}

#[test]
fn all_42_core_raster_pairwise_conversions_succeed_and_redecode() {
    let registry = ImageConverterRegistry::with_builtin_engines();
    let options = ImageConversionOptions::default();
    let limits = ImageSafetyLimits::desktop();
    let cancel = CancellationToken::new();

    let seed_png = encode_png(&DynamicImage::ImageRgba8(build_sample_rgba(32, 24)));
    let mut fixtures: Vec<(ImageFormat, Vec<u8>)> = Vec::with_capacity(CORE_RASTER_FORMATS.len());
    for &fmt in &CORE_RASTER_FORMATS {
        let bytes = if fmt == ImageFormat::Png {
            seed_png.clone()
        } else {
            convert_bytes(
                &registry,
                ImageFormat::Png,
                fmt,
                &seed_png,
                &options,
                &limits,
                &cancel,
            )
            .unwrap_or_else(|err| panic!("failed to build fixture for {fmt}: {err}"))
        };
        fixtures.push((fmt, bytes));
    }

    let mut completed_pairs = 0usize;
    for (src, src_bytes) in &fixtures {
        for &dst in &CORE_RASTER_FORMATS {
            if *src == dst {
                continue;
            }
            let out = convert_bytes(&registry, *src, dst, src_bytes, &options, &limits, &cancel)
                .unwrap_or_else(|err| panic!("conversion {src} -> {dst} failed: {err}"));

            assert!(!out.is_empty(), "empty output for {src} -> {dst}");
            assert_eq!(
                detect_image_format_from_bytes(&out, None),
                Some(dst),
                "magic-byte mismatch for {src} -> {dst}"
            );
            let meta = probe_image_header_from_bytes(&out, None)
                .unwrap_or_else(|| panic!("header probe failed for {src} -> {dst}"));
            assert_eq!(meta.format, dst);
            assert!(meta.width.unwrap_or(0) > 0, "zero width for {src} -> {dst}");
            assert!(meta.height.unwrap_or(0) > 0, "zero height for {src} -> {dst}");

            let decoded = decode_with_image(&out);
            assert!(decoded.width() > 0 && decoded.height() > 0);
            completed_pairs += 1;
        }
    }

    assert_eq!(completed_pairs, 42);
}

#[test]
fn transparent_png_to_jpg_composites_onto_configured_background() {
    let registry = ImageConverterRegistry::with_builtin_engines();
    let limits = ImageSafetyLimits::desktop();
    let cancel = CancellationToken::new();

    let img = RgbaImage::from_fn(24, 16, |x, _| {
        if x < 8 {
            Rgba([200, 100, 50, 0])
        } else if x < 16 {
            Rgba([200, 100, 50, 128])
        } else {
            Rgba([200, 100, 50, 255])
        }
    });
    let png_bytes = encode_png(&DynamicImage::ImageRgba8(img));

    // Default white background (#FFFFFF)
    let white_opts = ImageConversionOptions::default().with_quality(95);
    let white_jpg = convert_bytes(
        &registry,
        ImageFormat::Png,
        ImageFormat::Jpg,
        &png_bytes,
        &white_opts,
        &limits,
        &cancel,
    )
    .expect("png -> jpg on white");
    let decoded_white = decode_with_image(&white_jpg).to_rgb8();
    let trans_w = decoded_white.get_pixel(2, 8).0;
    let semi_w = decoded_white.get_pixel(12, 8).0;
    let opaque_w = decoded_white.get_pixel(21, 8).0;

    assert!(trans_w.iter().all(|&c| c >= 245), "expected white, got {trans_w:?}");
    assert!((i16::from(semi_w[0]) - 227).abs() <= 15, "unexpected semi white {semi_w:?}");
    assert!((i16::from(semi_w[1]) - 177).abs() <= 15, "unexpected semi white {semi_w:?}");
    assert!((i16::from(semi_w[2]) - 152).abs() <= 15, "unexpected semi white {semi_w:?}");
    assert!((i16::from(opaque_w[0]) - 200).abs() <= 15, "unexpected opaque white {opaque_w:?}");

    // Custom black background (#000000)
    let black_opts = ImageConversionOptions {
        background: RgbColor::BLACK,
        ..ImageConversionOptions::default().with_quality(95)
    };
    let black_jpg = convert_bytes(
        &registry,
        ImageFormat::Png,
        ImageFormat::Jpg,
        &png_bytes,
        &black_opts,
        &limits,
        &cancel,
    )
    .expect("png -> jpg on black");
    let decoded_black = decode_with_image(&black_jpg).to_rgb8();
    let trans_b = decoded_black.get_pixel(2, 8).0;
    let semi_b = decoded_black.get_pixel(12, 8).0;
    let opaque_b = decoded_black.get_pixel(21, 8).0;

    assert!(trans_b.iter().all(|&c| c <= 10), "expected black, got {trans_b:?}");
    assert!((i16::from(semi_b[0]) - 100).abs() <= 15, "unexpected semi black {semi_b:?}");
    assert!((i16::from(opaque_b[0]) - 200).abs() <= 15, "unexpected opaque black {opaque_b:?}");
}

#[test]
fn exif_orientation_is_baked_and_metadata_stripped_or_reset() {
    let registry = ImageConverterRegistry::with_builtin_engines();
    let limits = ImageSafetyLimits::desktop();
    let cancel = CancellationToken::new();

    let raw_img = build_oriented_rgb_fixture(80, 40);
    let exif_chunk = build_orientation_exif_chunk(6, "TestCam");

    // Encode JPEG with Orientation = 6 (90° CW) and Make = "TestCam".
    let mut oriented_jpg = Vec::new();
    let mut jpg_enc = JpegEncoder::new_with_quality(&mut oriented_jpg, 95);
    jpg_enc
        .set_exif_metadata(exif_chunk.clone())
        .expect("set jpg exif");
    jpg_enc
        .write_image(raw_img.as_raw(), 80, 40, ExtendedColorType::Rgb8)
        .expect("encode oriented jpg");

    let parsed_src = read_exif_from_bytes(&oriented_jpg).expect("src jpg has exif");
    assert_eq!(
        parsed_src
            .get_field(exif::Tag::Orientation, exif::In::PRIMARY)
            .and_then(|f| f.value.get_uint(0)),
        Some(6)
    );

    // Strip metadata (default true): oriented JPG -> PNG, WEBP must be 40x80 upright with zero EXIF.
    let strip_opts = ImageConversionOptions::default().with_quality(95);
    for target in [ImageFormat::Png, ImageFormat::Webp] {
        let out = convert_bytes(
            &registry,
            ImageFormat::Jpg,
            target,
            &oriented_jpg,
            &strip_opts,
            &limits,
            &cancel,
        )
        .unwrap_or_else(|err| panic!("oriented jpg -> {target} failed: {err}"));

        let decoded = decode_with_image(&out).to_rgb8();
        assert_eq!(decoded.dimensions(), (40, 80), "expected rotated dims for {target}");
        let top_right = decoded.get_pixel(32, 8).0;
        let top_left = decoded.get_pixel(8, 8).0;
        assert!(
            top_right[0] > 180 && top_right[1] < 70 && top_right[2] < 70,
            "marker should rotate to top-right for {target}, got {top_right:?}"
        );
        assert!(
            top_left[0] > 200 && top_left[1] > 200 && top_left[2] > 200,
            "top-left should be white for {target}, got {top_left:?}"
        );
        assert!(
            read_exif_from_bytes(&out).is_none(),
            "EXIF metadata must be stripped for {target}"
        );
    }

    // Preserve metadata (strip_metadata = false): non-orientation tags survive, Orientation = 1.
    let keep_opts = ImageConversionOptions {
        strip_metadata: false,
        ..ImageConversionOptions::default().with_quality(95)
    };
    for target in [ImageFormat::Png, ImageFormat::Webp] {
        let out = convert_bytes(
            &registry,
            ImageFormat::Jpg,
            target,
            &oriented_jpg,
            &keep_opts,
            &limits,
            &cancel,
        )
        .expect("keep metadata conversion");
        let parsed = read_exif_from_bytes(&out)
            .unwrap_or_else(|| panic!("expected preserved EXIF in {target}"));
        assert_eq!(
            parsed
                .get_field(exif::Tag::Orientation, exif::In::PRIMARY)
                .and_then(|f| f.value.get_uint(0)),
            Some(1),
            "orientation must be reset to 1 in {target}"
        );
        assert!(
            parsed.get_field(exif::Tag::Make, exif::In::PRIMARY).is_some(),
            "Make tag must survive in {target}"
        );
    }

    // Oriented PNG (eXIf), WebP (EXIF), and TIFF (IFD Orientation = 6).
    let mut oriented_png = Vec::new();
    let mut png_enc = PngEncoder::new(&mut oriented_png);
    png_enc.set_exif_metadata(exif_chunk.clone()).expect("set png exif");
    png_enc
        .write_image(raw_img.as_raw(), 80, 40, ExtendedColorType::Rgb8)
        .expect("encode oriented png");

    // Verify oriented PNG -> JPG exercises JpgWriter EXIF stripping and reset.
    let png_to_jpg_stripped = convert_bytes(
        &registry,
        ImageFormat::Png,
        ImageFormat::Jpg,
        &oriented_png,
        &strip_opts,
        &limits,
        &cancel,
    )
    .expect("oriented png -> jpg stripped");
    let decoded_pj = decode_with_image(&png_to_jpg_stripped).to_rgb8();
    assert_eq!(decoded_pj.dimensions(), (40, 80));
    let top_right_pj = decoded_pj.get_pixel(32, 8).0;
    assert!(top_right_pj[0] > 180 && top_right_pj[1] < 70 && top_right_pj[2] < 70);
    assert!(read_exif_from_bytes(&png_to_jpg_stripped).is_none());

    let png_to_jpg_kept = convert_bytes(
        &registry,
        ImageFormat::Png,
        ImageFormat::Jpg,
        &oriented_png,
        &keep_opts,
        &limits,
        &cancel,
    )
    .expect("oriented png -> jpg kept");
    let parsed_pj = read_exif_from_bytes(&png_to_jpg_kept).expect("preserved EXIF in jpg");
    assert_eq!(
        parsed_pj
            .get_field(exif::Tag::Orientation, exif::In::PRIMARY)
            .and_then(|f| f.value.get_uint(0)),
        Some(1)
    );
    assert!(parsed_pj.get_field(exif::Tag::Make, exif::In::PRIMARY).is_some());

    let mut oriented_webp = Vec::new();
    let mut webp_enc = WebPEncoder::new_lossless(&mut oriented_webp);
    webp_enc
        .set_exif_metadata(exif_chunk)
        .expect("set webp exif");
    webp_enc
        .write_image(raw_img.as_raw(), 80, 40, ExtendedColorType::Rgb8)
        .expect("encode oriented webp");

    let oriented_tiff = build_minimal_oriented_tiff(&raw_img, 6);

    for (src, dst, bytes) in [
        (ImageFormat::Png, ImageFormat::Webp, oriented_png),
        (ImageFormat::Webp, ImageFormat::Png, oriented_webp),
        (ImageFormat::Tiff, ImageFormat::Png, oriented_tiff),
    ] {
        let out = convert_bytes(&registry, src, dst, &bytes, &strip_opts, &limits, &cancel)
            .unwrap_or_else(|err| panic!("oriented {src} -> {dst} failed: {err}"));
        let decoded = decode_with_image(&out).to_rgb8();
        assert_eq!(
            decoded.dimensions(),
            (40, 80),
            "expected rotated dims for {src} -> {dst}"
        );
        let top_right = decoded.get_pixel(32, 8).0;
        assert!(top_right[0] > 180 && top_right[1] < 70 && top_right[2] < 70);
        assert!(read_exif_from_bytes(&out).is_none());
    }
}

#[test]
fn large_png_to_multi_and_single_ico_roundtrips_and_picks_largest_entry() {
    let registry = ImageConverterRegistry::with_builtin_engines();
    let limits = ImageSafetyLimits::desktop();
    let cancel = CancellationToken::new();

    let large = RgbaImage::from_pixel(1200, 800, Rgba([16, 185, 129, 255]));
    let png_bytes = encode_png(&DynamicImage::ImageRgba8(large));

    // Multi-size ICO (16, 32, 48, 256)
    let multi_opts = ImageConversionOptions {
        ico_multi_size: true,
        ..ImageConversionOptions::default()
    };
    let ico_bytes = convert_bytes(
        &registry,
        ImageFormat::Png,
        ImageFormat::Ico,
        &png_bytes,
        &multi_opts,
        &limits,
        &cancel,
    )
    .expect("1200x800 png -> multi ico");

    let dir = IconDir::read(Cursor::new(&ico_bytes)).expect("read ico dir");
    let sizes: Vec<(u32, u32)> = dir
        .entries()
        .iter()
        .map(|e| (e.width(), e.height()))
        .collect();
    assert_eq!(sizes, vec![(16, 16), (32, 32), (48, 48), (256, 256)]);

    let probed = probe_image_header_from_bytes(&ico_bytes, None).expect("probe ico");
    assert_eq!((probed.width, probed.height), (Some(256), Some(256)));

    let roundtrip_png = convert_bytes(
        &registry,
        ImageFormat::Ico,
        ImageFormat::Png,
        &ico_bytes,
        &ImageConversionOptions::default(),
        &limits,
        &cancel,
    )
    .expect("ico -> png roundtrip");
    let decoded = decode_with_image(&roundtrip_png).to_rgba8();
    assert_eq!(decoded.dimensions(), (256, 256));
    assert_eq!(decoded.get_pixel(128, 10)[3], 0, "expected transparent top letterbox");
    let center = decoded.get_pixel(128, 128).0;
    assert_eq!(center[3], 255);
    assert!((i16::from(center[0]) - 16).abs() <= 2);
    assert!((i16::from(center[1]) - 185).abs() <= 2);
    assert!((i16::from(center[2]) - 129).abs() <= 2);

    // Single-size ICO (256x256 only)
    let single_opts = ImageConversionOptions {
        ico_multi_size: false,
        ..ImageConversionOptions::default()
    };
    let single_ico = convert_bytes(
        &registry,
        ImageFormat::Png,
        ImageFormat::Ico,
        &png_bytes,
        &single_opts,
        &limits,
        &cancel,
    )
    .expect("1200x800 png -> single ico");
    let single_dir = IconDir::read(Cursor::new(&single_ico)).expect("read single ico");
    assert_eq!(single_dir.entries().len(), 1);
    assert_eq!(
        (single_dir.entries()[0].width(), single_dir.entries()[0].height()),
        (256, 256)
    );

    // Multi-entry ICO where 16x16 is 32bpp RGBA and 64x64 is 24bpp RGB PNG -> must pick 64x64.
    let small_rgba = IconImage::from_rgba_data(16, 16, vec![255; 16 * 16 * 4]);
    let big_rgb = IconImage::from_rgba_data(
        64,
        64,
        std::iter::repeat_n([30u8, 144, 255, 255], 64 * 64)
            .flatten()
            .collect(),
    );
    let mut mixed_dir = IconDir::new(ResourceType::Icon);
    mixed_dir.add_entry(IconDirEntry::encode_as_bmp(&small_rgba).expect("16x16 bmp"));
    mixed_dir.add_entry(IconDirEntry::encode_as_png(&big_rgb).expect("64x64 rgb png"));
    let mut mixed_bytes = Vec::new();
    mixed_dir.write(&mut mixed_bytes).expect("write mixed ico");

    let mixed_png = convert_bytes(
        &registry,
        ImageFormat::Ico,
        ImageFormat::Png,
        &mixed_bytes,
        &ImageConversionOptions::default(),
        &limits,
        &cancel,
    )
    .expect("mixed ico -> png");
    assert_eq!(decode_with_image(&mixed_png).dimensions(), (64, 64));
}

#[test]
fn resize_modes_and_safety_limits_behave_accurately() {
    let registry = ImageConverterRegistry::with_builtin_engines();
    let limits = ImageSafetyLimits::desktop();
    let cancel = CancellationToken::new();

    let wide_png = encode_png(&DynamicImage::ImageRgb8(RgbImage::from_pixel(
        400,
        200,
        Rgb([100, 150, 200]),
    )));
    let small_png = encode_png(&DynamicImage::ImageRgb8(RgbImage::from_pixel(
        60,
        40,
        Rgb([100, 150, 200]),
    )));

    let fit_no_upscale = ImageConversionOptions {
        resize: ImageResizeSpec::FitWithin {
            max_width: Some(100),
            max_height: Some(100),
            do_not_upscale: true,
        },
        ..ImageConversionOptions::default()
    };
    let downscaled = convert_bytes(
        &registry,
        ImageFormat::Png,
        ImageFormat::Png,
        &wide_png,
        &fit_no_upscale,
        &limits,
        &cancel,
    );
    assert!(matches!(downscaled, Err(ToolkitError::UnsupportedImageConversion { .. })));

    let downscaled = convert_bytes(
        &registry,
        ImageFormat::Png,
        ImageFormat::Webp,
        &wide_png,
        &fit_no_upscale,
        &limits,
        &cancel,
    )
    .expect("downscale 400x200");
    assert_eq!(decode_with_image(&downscaled).dimensions(), (100, 50));

    let untouched = convert_bytes(
        &registry,
        ImageFormat::Png,
        ImageFormat::Webp,
        &small_png,
        &fit_no_upscale,
        &limits,
        &cancel,
    )
    .expect("do not upscale 60x40");
    assert_eq!(decode_with_image(&untouched).dimensions(), (60, 40));

    let fit_upscale = ImageConversionOptions {
        resize: ImageResizeSpec::FitWithin {
            max_width: Some(200),
            max_height: Some(200),
            do_not_upscale: false,
        },
        ..ImageConversionOptions::default()
    };
    let upscaled = convert_bytes(
        &registry,
        ImageFormat::Png,
        ImageFormat::Webp,
        &small_png,
        &fit_upscale,
        &limits,
        &cancel,
    )
    .expect("upscale 60x40");
    assert_eq!(decode_with_image(&upscaled).dimensions(), (200, 133));

    let scale_50 = ImageConversionOptions {
        resize: ImageResizeSpec::ScalePercent { percent: 50 },
        ..ImageConversionOptions::default()
    };
    let scaled = convert_bytes(
        &registry,
        ImageFormat::Png,
        ImageFormat::Webp,
        &wide_png,
        &scale_50,
        &limits,
        &cancel,
    )
    .expect("scale 50%");
    assert_eq!(decode_with_image(&scaled).dimensions(), (200, 100));

    // Upscaling beyond ImageSafetyLimits must return ImageDimensionsTooLarge.
    let tight_limits = ImageSafetyLimits {
        max_dimension: 1000,
        max_pixels: 500_000,
        max_decoded_bytes: 16 * 1024 * 1024,
        max_svg_xml_bytes: 1024 * 1024,
    };
    let scale_400 = ImageConversionOptions {
        resize: ImageResizeSpec::ScalePercent { percent: 400 },
        ..ImageConversionOptions::default()
    };
    let err = convert_bytes(
        &registry,
        ImageFormat::Png,
        ImageFormat::Webp,
        &wide_png,
        &scale_400,
        &tight_limits,
        &cancel,
    )
    .expect_err("upscale past limit must fail");
    assert!(matches!(err, ToolkitError::ImageDimensionsTooLarge { .. }));

    // Synthetic oversized PNG header (20,000 x 20,000).
    let mut bomb_png = Vec::new();
    bomb_png.extend_from_slice(b"\x89PNG\r\n\x1A\n");
    bomb_png.extend_from_slice(&13u32.to_be_bytes());
    bomb_png.extend_from_slice(b"IHDR");
    bomb_png.extend_from_slice(&20_000u32.to_be_bytes());
    bomb_png.extend_from_slice(&20_000u32.to_be_bytes());
    bomb_png.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
    assert!(matches!(
        convert_bytes(
            &registry,
            ImageFormat::Png,
            ImageFormat::Webp,
            &bomb_png,
            &ImageConversionOptions::default(),
            &limits,
            &cancel,
        ),
        Err(ToolkitError::ImageDimensionsTooLarge {
            width: 20_000,
            height: 20_000,
            ..
        })
    ));

    // Synthetic oversized BMP header (20,000 x 20,000).
    let mut bomb_bmp = Vec::new();
    bomb_bmp.extend_from_slice(b"BM");
    bomb_bmp.extend_from_slice(&0u32.to_le_bytes()); // file size
    bomb_bmp.extend_from_slice(&0u16.to_le_bytes());
    bomb_bmp.extend_from_slice(&0u16.to_le_bytes());
    bomb_bmp.extend_from_slice(&54u32.to_le_bytes()); // data offset
    bomb_bmp.extend_from_slice(&40u32.to_le_bytes()); // BITMAPINFOHEADER
    bomb_bmp.extend_from_slice(&20_000i32.to_le_bytes());
    bomb_bmp.extend_from_slice(&20_000i32.to_le_bytes());
    bomb_bmp.extend_from_slice(&1u16.to_le_bytes()); // planes
    bomb_bmp.extend_from_slice(&24u16.to_le_bytes()); // bpp
    bomb_bmp.resize(54, 0);
    assert!(matches!(
        convert_bytes(
            &registry,
            ImageFormat::Bmp,
            ImageFormat::Png,
            &bomb_bmp,
            &ImageConversionOptions::default(),
            &limits,
            &cancel,
        ),
        Err(ToolkitError::ImageDimensionsTooLarge {
            width: 20_000,
            height: 20_000,
            ..
        })
    ));

    // Synthetic oversized JPEG SOF0 header (12,000 x 10,000 = 120 MP > 100 MP).
    let bomb_jpg: Vec<u8> = vec![
        0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x11, 0x08, 0x27, 0x10, 0x2E, 0xE0, 0x03, 0x01, 0x11, 0x00,
        0x02, 0x11, 0x01, 0x03, 0x11, 0x01, 0xFF, 0xD9,
    ];
    assert!(matches!(
        convert_bytes(
            &registry,
            ImageFormat::Jpg,
            ImageFormat::Png,
            &bomb_jpg,
            &ImageConversionOptions::default(),
            &limits,
            &cancel,
        ),
        Err(ToolkitError::ImageDimensionsTooLarge {
            width: 12_000,
            height: 10_000,
            ..
        })
    ));

    // Mobile budget rejects 9,000 x 100 PNG header (> 8,192).
    let mut mobile_bomb_png = Vec::new();
    mobile_bomb_png.extend_from_slice(b"\x89PNG\r\n\x1A\n");
    mobile_bomb_png.extend_from_slice(&13u32.to_be_bytes());
    mobile_bomb_png.extend_from_slice(b"IHDR");
    mobile_bomb_png.extend_from_slice(&9_000u32.to_be_bytes());
    mobile_bomb_png.extend_from_slice(&100u32.to_be_bytes());
    mobile_bomb_png.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
    assert!(matches!(
        convert_bytes(
            &registry,
            ImageFormat::Png,
            ImageFormat::Webp,
            &mobile_bomb_png,
            &ImageConversionOptions::default(),
            &ImageSafetyLimits::mobile(),
            &cancel,
        ),
        Err(ToolkitError::ImageDimensionsTooLarge { .. })
    ));
}

#[test]
fn edge_cases_animated_gif_16bit_tiff_jpeg_quality_cancel_and_truncation() {
    let registry = ImageConverterRegistry::with_builtin_engines();
    let options = ImageConversionOptions::default();
    let limits = ImageSafetyLimits::desktop();
    let cancel = CancellationToken::new();

    // 1. Multi-frame animated GIF: frame 1 is solid red 16x16, frame 2 is blue 8x8 at (4,4).
    let mut gif_bytes = Vec::new();
    {
        let mut encoder = ::image::codecs::gif::GifEncoder::new_with_speed(&mut gif_bytes, 10);
        let frame1 = ::image::Frame::new(RgbaImage::from_pixel(16, 16, Rgba([255, 0, 0, 255])));
        let frame2 = ::image::Frame::from_parts(
            RgbaImage::from_pixel(8, 8, Rgba([0, 0, 255, 255])),
            4,
            4,
            ::image::Delay::from_numer_denom_ms(100, 1),
        );
        encoder.encode_frame(frame1).expect("encode frame 1");
        encoder.encode_frame(frame2).expect("encode frame 2");
    }
    let gif_to_png = convert_bytes(
        &registry,
        ImageFormat::Gif,
        ImageFormat::Png,
        &gif_bytes,
        &options,
        &limits,
        &cancel,
    )
    .expect("animated gif -> png");
    let decoded_gif = decode_with_image(&gif_to_png).to_rgba8();
    assert_eq!(decoded_gif.dimensions(), (16, 16));
    let center = decoded_gif.get_pixel(8, 8).0;
    assert!(center[0] > 200 && center[2] < 40, "expected frame 1 red, got {center:?}");

    // 2. 16-bit PNG -> TIFF -> PNG preserves 16-bit RGB depth.
    let img16 = ::image::ImageBuffer::<Rgb<u16>, Vec<u16>>::from_pixel(
        8,
        8,
        Rgb([40_000, 20_000, 10_000]),
    );
    let png16 = encode_png(&DynamicImage::ImageRgb16(img16));
    let tiff16 = convert_bytes(
        &registry,
        ImageFormat::Png,
        ImageFormat::Tiff,
        &png16,
        &options,
        &limits,
        &cancel,
    )
    .expect("16-bit png -> tiff");
    let png16_roundtrip = convert_bytes(
        &registry,
        ImageFormat::Tiff,
        ImageFormat::Png,
        &tiff16,
        &options,
        &limits,
        &cancel,
    )
    .expect("16-bit tiff -> png");
    let decoded16 = decode_with_image(&png16_roundtrip);
    assert_eq!(decoded16.color(), ColorType::Rgb16);
    assert_eq!(decoded16.to_rgb16().get_pixel(0, 0).0, [40_000, 20_000, 10_000]);

    // 3. JPEG quality=95 produces strictly larger output than quality=20 on detailed pixels.
    let detailed = RgbImage::from_fn(128, 128, |x, y| {
        let v = x.wrapping_mul(37).wrapping_add(y.wrapping_mul(91)) ^ (x.wrapping_mul(y));
        Rgb([
            (v & 0xFF) as u8,
            ((v >> 3) & 0xFF) as u8,
            ((v >> 6) & 0xFF) as u8,
        ])
    });
    let detailed_png = encode_png(&DynamicImage::ImageRgb8(detailed));
    let jpg_high = convert_bytes(
        &registry,
        ImageFormat::Png,
        ImageFormat::Jpg,
        &detailed_png,
        &ImageConversionOptions::default().with_quality(95),
        &limits,
        &cancel,
    )
    .expect("jpg q=95");
    let jpg_low = convert_bytes(
        &registry,
        ImageFormat::Png,
        ImageFormat::Jpg,
        &detailed_png,
        &ImageConversionOptions::default().with_quality(20),
        &limits,
        &cancel,
    )
    .expect("jpg q=20");
    assert!(
        jpg_high.len() > jpg_low.len(),
        "expected q=95 ({}) > q=20 ({})",
        jpg_high.len(),
        jpg_low.len()
    );

    // 4. Pre-canceled token aborts cleanly.
    let canceled = CancellationToken::new();
    canceled.cancel();
    assert!(matches!(
        convert_bytes(
            &registry,
            ImageFormat::Png,
            ImageFormat::Webp,
            &detailed_png,
            &options,
            &limits,
            &canceled,
        ),
        Err(ToolkitError::Canceled)
    ));

    // 5. Truncated inputs for all 7 formats return MalformedImage without panicking.
    let truncated_samples: [(ImageFormat, &[u8]); 7] = [
        (ImageFormat::Png, b"\x89PNG\r\n\x1A\n\x00\x00\x00\rIHDR"),
        (ImageFormat::Jpg, b"\xFF\xD8\xFF\xE0\x00\x10JFIF"),
        (ImageFormat::Webp, b"RIFF\x10\x00\x00\x00WEBPVP8 "),
        (ImageFormat::Gif, b"GIF89a\x02\x00\x02\x00"),
        (ImageFormat::Bmp, b"BM\x36\x00\x00\x00\x00\x00\x00\x00\x36\x00"),
        (ImageFormat::Tiff, b"II\x2A\x00\x08\x00\x00\x00\x01"),
        (ImageFormat::Ico, b"\x00\x00\x01\x00\x01\x00\x10\x10"),
    ];
    for (fmt, payload) in truncated_samples {
        let target = fmt.default_target();
        let err = convert_bytes(&registry, fmt, target, payload, &options, &limits, &cancel)
            .expect_err("truncated sample must fail");
        assert!(
            matches!(err, ToolkitError::MalformedImage { format, .. } if format == fmt),
            "expected MalformedImage({fmt}), got {err:?}"
        );
    }
}
