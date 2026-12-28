use std::f64::consts::PI;
use std::fs;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use lopdf::content::{Content, Operation};
use lopdf::{dictionary, Document, EncryptionState, EncryptionVersion, Object, Permissions, Stream};
use rusty_aac::{audio_specific_config_bytes, AacEncoder as RustyAacEncoder, AacEncoderConfig};
use toolkit_core::engines::{
    AudioConversionContext, AudioConversionOptions, AudioConverterRegistry, AudioDecodeStream,
    AudioDecoder, AudioEncodeSpec, AudioEncodeStream, AudioEncoder, AudioMediaSource,
    AudioSafetyLimits, AudioStreamInfo, AudioTags, ConversionContext, ConversionOptions,
    ConverterRegistry, DecodedImage, DirectVideoEngine, DocumentReader, DocumentWriter,
    ImageConversionContext, ImageConversionOptions, ImageConverterRegistry, ImageReader,
    ImageResizeSpec, ImageSafetyLimits, ImageWriter, PcmChunk, ReadSeek, VideoConversionContext,
    VideoConversionOptions, VideoConverterRegistry, VideoMediaSource, VideoSafetyLimits,
    VideoTrimRange,
};
use toolkit_core::error::{ToolkitError, ToolkitResult};
use toolkit_core::formats::{
    detect_audio_format_from_bytes, detect_format_from_bytes, detect_image_format_from_bytes,
    detect_video_format_from_bytes, probe_image_header_from_bytes, AudioFormat, DocFormat,
    EngineTier, FormatRole, ImageFormat, VideoFormat,
};
use toolkit_core::io::{InputSource, TempJobDir};
use toolkit_core::ir::{Block, DocumentIR, DocumentMeta, Inline};
use toolkit_core::jobs::{
    classify_error, inspect_local_audio_paths, inspect_local_image_paths, inspect_local_paths,
    inspect_local_video_paths, AudioJobRequest, ImageJobRequest, JobErrorCode, JobProgressEvent,
    JobRequest, JobScheduler, PlatformResourceProfile, VideoJobRequest,
};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TestDir {
    path: PathBuf,
}

impl TestDir {
    fn new(label: &str) -> Self {
        let seq = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "localconvert-scheduler-{label}-{}-{seq}",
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

fn build_request(
    job_id: &str,
    source_path: &Path,
    source_format: Option<DocFormat>,
    target_format: DocFormat,
    output_dir: Option<&Path>,
) -> JobRequest {
    JobRequest {
        job_id: job_id.to_string(),
        input: InputSource::from_path(source_path),
        source_format,
        target_format,
        output_dir: output_dir.map(Path::to_path_buf),
        options: ConversionOptions::default(),
    }
}

type EventCollector = Arc<(Mutex<Vec<JobProgressEvent>>, Condvar)>;

fn wait_for_terminal_events(
    events: &EventCollector,
    expected_terminal_count: usize,
    timeout: Duration,
) -> Vec<JobProgressEvent> {
    let (lock, condvar) = &**events;
    let deadline = Instant::now() + timeout;
    let mut guard = lock.lock().expect("lock events");
    while count_terminal(&guard) < expected_terminal_count {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            panic!(
                "timed out waiting for {expected_terminal_count} terminal events; got: {:?}",
                *guard
            );
        }
        let (next_guard, _) = condvar.wait_timeout(guard, remaining).expect("wait events");
        guard = next_guard;
    }
    guard.clone()
}

fn count_terminal(events: &[JobProgressEvent]) -> usize {
    events
        .iter()
        .filter(|event| {
            matches!(
                event,
                JobProgressEvent::Completed { .. }
                    | JobProgressEvent::Failed { .. }
                    | JobProgressEvent::Canceled { .. }
            )
        })
        .count()
}

fn make_event_collector() -> (
    EventCollector,
    impl Fn(JobProgressEvent) + Send + Sync + 'static,
) {
    let collector = Arc::new((Mutex::new(Vec::new()), Condvar::new()));
    let writer = Arc::clone(&collector);
    let callback = move |event: JobProgressEvent| {
        let (lock, condvar) = &*writer;
        let mut guard = lock.lock().expect("lock events");
        guard.push(event);
        condvar.notify_all();
    };
    (collector, callback)
}

fn build_scanned_image_only_pdf() -> Vec<u8> {
    let mut doc = Document::with_version("1.5");
    let pages_id = doc.new_object_id();
    let image_stream = Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => 2,
            "Height" => 2,
            "ColorSpace" => "DeviceRGB",
            "BitsPerComponent" => 8,
        },
        vec![255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255],
    );
    let image_id = doc.add_object(image_stream);
    let content = Content {
        operations: vec![
            Operation::new("q", vec![]),
            Operation::new(
                "cm",
                vec![
                    200.into(),
                    0.into(),
                    0.into(),
                    100.into(),
                    72.into(),
                    600.into(),
                ],
            ),
            Operation::new("Do", vec![Object::Name(b"Im0".to_vec())]),
            Operation::new("Q", vec![]),
        ],
    };
    let content_id = doc.add_object(Stream::new(dictionary! {}, content.encode().unwrap()));
    let resources_id = doc.add_object(dictionary! {
        "XObject" => dictionary! { "Im0" => image_id },
    });
    let page_id = doc.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
        "Resources" => resources_id,
        "Contents" => content_id,
    });
    let pages = dictionary! {
        "Type" => "Pages",
        "Kids" => vec![page_id.into()],
        "Count" => 1,
    };
    doc.objects.insert(pages_id, Object::Dictionary(pages));
    let catalog_id = doc.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
    });
    doc.trailer.set("Root", catalog_id);
    doc.compress();
    let mut out = Vec::new();
    doc.save_to(&mut out).expect("save scanned PDF");
    out
}

fn build_encrypted_pdf() -> Vec<u8> {
    let mut doc = Document::with_version("1.5");
    let pages_id = doc.new_object_id();
    let content = Content {
        operations: vec![
            Operation::new("BT", vec![]),
            Operation::new("Tf", vec!["F1".into(), 12.into()]),
            Operation::new("Td", vec![72.into(), 720.into()]),
            Operation::new("Tj", vec![Object::string_literal("Confidential")]),
            Operation::new("ET", vec![]),
        ],
    };
    let content_id = doc.add_object(Stream::new(dictionary! {}, content.encode().unwrap()));
    let font_id = doc.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type1",
        "BaseFont" => "Helvetica",
    });
    let resources_id = doc.add_object(dictionary! {
        "Font" => dictionary! { "F1" => font_id },
    });
    let page_id = doc.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        "Resources" => resources_id,
        "Contents" => content_id,
    });
    let pages = dictionary! {
        "Type" => "Pages",
        "Kids" => vec![page_id.into()],
        "Count" => 1,
    };
    doc.objects.insert(pages_id, Object::Dictionary(pages));
    let catalog_id = doc.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
    });
    doc.trailer.set("Root", catalog_id);
    doc.trailer.set(
        "ID",
        vec![
            Object::String(b"0123456789abcdef".to_vec(), lopdf::StringFormat::Hexadecimal),
            Object::String(b"0123456789abcdef".to_vec(), lopdf::StringFormat::Hexadecimal),
        ],
    );

    let state = EncryptionState::try_from(EncryptionVersion::V1 {
        document: &doc,
        owner_password: "owner-password",
        user_password: "user-secret",
        permissions: Permissions::empty(),
    })
    .expect("create V1 encryption state");
    doc.encrypt(&state).expect("encrypt PDF fixture");

    let mut out = Vec::new();
    doc.save_to(&mut out).expect("save encrypted PDF");
    out
}

fn build_docm_bytes() -> Vec<u8> {
    let cursor = Cursor::new(Vec::new());
    let mut writer = ZipWriter::new(cursor);
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    writer
        .start_file("[Content_Types].xml", options)
        .expect("start content types");
    writer
        .write_all(
            br#"<Types><Override ContentType="application/vnd.ms-word.document.macroEnabled.main+xml"/></Types>"#,
        )
        .expect("write content types");
    writer
        .start_file("word/document.xml", options)
        .expect("start word doc");
    writer.write_all(b"<w:document/>").expect("write word doc");
    writer
        .start_file("word/vbaProject.bin", options)
        .expect("start macro");
    writer.write_all(b"macro payload").expect("write macro");
    writer.finish().expect("finish docm").into_inner()
}

struct SlowCancellableReader {
    started: Arc<(Mutex<usize>, Condvar)>,
}

impl DocumentReader for SlowCancellableReader {
    fn format(&self) -> DocFormat {
        DocFormat::Txt
    }

    fn read(
        &self,
        _input: &mut dyn ReadSeek,
        ctx: &ConversionContext<'_>,
    ) -> ToolkitResult<DocumentIR> {
        {
            let (lock, condvar) = &*self.started;
            let mut count = lock.lock().expect("lock started");
            *count += 1;
            condvar.notify_all();
        }
        // Write a temp artifact inside staging_dir to confirm cancellation cleans it up.
        fs::write(ctx.staging_dir.file_path("partial.work"), b"working")?;
        for _ in 0..400 {
            ctx.cancel.check()?;
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(DocumentIR {
            meta: DocumentMeta::default(),
            blocks: vec![Block::Paragraph(vec![Inline::plain("completed")])],
        })
    }
}

struct SimpleMdWriter;

impl DocumentWriter for SimpleMdWriter {
    fn format(&self) -> DocFormat {
        DocFormat::Md
    }

    fn write(
        &self,
        doc: &DocumentIR,
        output: &mut dyn Write,
        _ctx: &ConversionContext<'_>,
    ) -> ToolkitResult<()> {
        output.write_all(doc.plain_text().as_bytes())?;
        Ok(())
    }
}

#[test]
fn resource_profile_enforces_desktop_mobile_and_custom_bounds() {
    let desktop = PlatformResourceProfile::desktop();
    assert!(desktop.max_concurrent_jobs() >= 1);
    assert_eq!(desktop.io_buffer_bytes(), 256 * 1024);

    let mobile = PlatformResourceProfile::mobile();
    assert!((1..=2).contains(&mobile.max_concurrent_jobs()));
    assert_eq!(mobile.io_buffer_bytes(), 64 * 1024);

    let custom = PlatformResourceProfile::custom(0, 100);
    assert_eq!(custom.max_concurrent_jobs(), 1);
    assert_eq!(custom.io_buffer_bytes(), 8 * 1024);
}

#[test]
fn scheduler_converts_mixed_batch_in_parallel_and_cleans_staging() {
    let work = TestDir::new("mixed-batch");
    let staging_root = work.path().join("staging");
    let output_dir = work.path().join("out");
    fs::create_dir_all(&staging_root).expect("create staging");
    fs::create_dir_all(&output_dir).expect("create output");

    let md_path = work.path().join("notes.md");
    let md_bytes = b"# Release Plan\n\nAll conversions run offline.\n";
    fs::write(&md_path, md_bytes).expect("write md");

    let html_path = work.path().join("page.html");
    let html_bytes = b"<!DOCTYPE html><html><body><h1>Hello</h1><p>World</p></body></html>";
    fs::write(&html_path, html_bytes).expect("write html");

    let txt_path = work.path().join("readme.txt");
    let txt_bytes = b"Plain text sample for RTF export.\n";
    fs::write(&txt_path, txt_bytes).expect("write txt");

    let registry = Arc::new(ConverterRegistry::with_builtin_engines());

    // Prepare a real DOCX and PDF input via the registry for DOCX -> ODT and PDF -> TXT.
    let docx_path = work.path().join("sample.docx");
    let pdf_path = work.path().join("sample.pdf");
    {
        let options = ConversionOptions::default();
        let cancel = toolkit_core::engines::CancellationToken::new();
        let staging = TempJobDir::in_root(&staging_root, "prep").expect("prep staging");
        let ctx = ConversionContext {
            options: &options,
            cancel: &cancel,
            staging_dir: &staging,
        };
        let mut docx_bytes = Vec::new();
        registry
            .convert(
                DocFormat::Md,
                DocFormat::Docx,
                &mut Cursor::new(md_bytes),
                &mut docx_bytes,
                &ctx,
            )
            .expect("generate docx input");
        fs::write(&docx_path, &docx_bytes).expect("write docx");

        let mut pdf_bytes = Vec::new();
        registry
            .convert(
                DocFormat::Md,
                DocFormat::Pdf,
                &mut Cursor::new(md_bytes),
                &mut pdf_bytes,
                &ctx,
            )
            .expect("generate pdf input");
        fs::write(&pdf_path, &pdf_bytes).expect("write pdf");
    }

    let docx_orig = fs::read(&docx_path).expect("read docx orig");
    let pdf_orig = fs::read(&pdf_path).expect("read pdf orig");

    let scheduler = JobScheduler::with_staging_root(
        registry,
        PlatformResourceProfile::custom(3, 64 * 1024),
        staging_root.clone(),
    );

    let (events, callback) = make_event_collector();
    let requests = vec![
        build_request("md-pdf", &md_path, Some(DocFormat::Md), DocFormat::Pdf, Some(&output_dir)),
        build_request("html-docx", &html_path, Some(DocFormat::Html), DocFormat::Docx, Some(&output_dir)),
        build_request("docx-odt", &docx_path, Some(DocFormat::Docx), DocFormat::Odt, Some(&output_dir)),
        build_request("txt-rtf", &txt_path, Some(DocFormat::Txt), DocFormat::Rtf, Some(&output_dir)),
        build_request("pdf-txt", &pdf_path, Some(DocFormat::Pdf), DocFormat::Txt, Some(&output_dir)),
    ];

    let ids = scheduler.submit_batch(requests, callback);
    assert_eq!(ids.len(), 5);

    let captured = wait_for_terminal_events(&events, 5, Duration::from_secs(30));
    assert_eq!(scheduler.active_job_count(), 0);

    for job_id in &ids {
        assert!(
            captured
                .iter()
                .any(|e| matches!(e, JobProgressEvent::Queued { job_id: id } if id == job_id)),
            "missing Queued for {job_id}"
        );
        assert!(
            captured
                .iter()
                .any(|e| matches!(e, JobProgressEvent::Running { job_id: id, .. } if id == job_id)),
            "missing Running for {job_id}"
        );
        let completed = captured.iter().find_map(|e| match e {
            JobProgressEvent::Completed {
                job_id: id,
                output_path,
                output_size,
            } if id == job_id => Some((output_path, *output_size)),
            _ => None,
        });
        let (output_path, output_size) =
            completed.unwrap_or_else(|| panic!("missing Completed for {job_id}: {captured:?}"));
        assert!(output_path.exists(), "output missing: {output_path:?}");
        assert!(output_size > 0, "output empty: {output_path:?}");
        let out_bytes = fs::read(output_path).expect("read output");
        assert_eq!(out_bytes.len() as u64, output_size);
        let expected_fmt = match job_id.as_str() {
            "md-pdf" => DocFormat::Pdf,
            "html-docx" => DocFormat::Docx,
            "docx-odt" => DocFormat::Odt,
            "txt-rtf" => DocFormat::Rtf,
            "pdf-txt" => DocFormat::Txt,
            _ => unreachable!(),
        };
        assert_eq!(
            detect_format_from_bytes(&out_bytes, output_path.file_name().and_then(|s| s.to_str())),
            Some(expected_fmt)
        );
    }

    // Confirm input files remain completely untouched.
    assert_eq!(fs::read(&md_path).expect("read md"), md_bytes);
    assert_eq!(fs::read(&html_path).expect("read html"), html_bytes);
    assert_eq!(fs::read(&txt_path).expect("read txt"), txt_bytes);
    assert_eq!(fs::read(&docx_path).expect("read docx"), docx_orig);
    assert_eq!(fs::read(&pdf_path).expect("read pdf"), pdf_orig);

    // Confirm zero leftover staging entries.
    assert_eq!(fs::read_dir(&staging_root).expect("read staging").count(), 0);
}

#[test]
fn scheduler_disambiguates_concurrent_and_existing_output_collisions() {
    let work = TestDir::new("collisions");
    let staging_root = work.path().join("staging");
    let dir_a = work.path().join("a");
    let dir_b = work.path().join("b");
    let output_dir = work.path().join("out");
    fs::create_dir_all(&staging_root).expect("create staging");
    fs::create_dir_all(&dir_a).expect("create dir a");
    fs::create_dir_all(&dir_b).expect("create dir b");
    fs::create_dir_all(&output_dir).expect("create output");

    let input_a = dir_a.join("report.md");
    let input_b = dir_b.join("report.md");
    fs::write(&input_a, b"# Report Alpha\n").expect("write input a");
    fs::write(&input_b, b"# Report Beta\n").expect("write input b");

    let preexisting = output_dir.join("report.txt");
    fs::write(&preexisting, b"keep-existing").expect("write preexisting");

    let scheduler = JobScheduler::with_staging_root(
        Arc::new(ConverterRegistry::with_builtin_engines()),
        PlatformResourceProfile::custom(2, 64 * 1024),
        staging_root.clone(),
    );

    let (events, callback) = make_event_collector();
    let ids = scheduler.submit_batch(
        vec![
            build_request("r-1", &input_a, Some(DocFormat::Md), DocFormat::Txt, Some(&output_dir)),
            build_request("r-2", &input_b, Some(DocFormat::Md), DocFormat::Txt, Some(&output_dir)),
        ],
        callback,
    );
    assert_eq!(ids.len(), 2);

    let captured = wait_for_terminal_events(&events, 2, Duration::from_secs(15));
    let mut paths: Vec<PathBuf> = captured
        .iter()
        .filter_map(|e| match e {
            JobProgressEvent::Completed { output_path, .. } => Some(output_path.clone()),
            _ => None,
        })
        .collect();
    paths.sort();

    assert_eq!(
        paths,
        vec![
            output_dir.join("report (1).txt"),
            output_dir.join("report (2).txt"),
        ]
    );
    assert_eq!(fs::read(&preexisting).expect("read preexisting"), b"keep-existing");
    assert_eq!(fs::read_dir(&staging_root).expect("read staging").count(), 0);
}

#[test]
fn scheduler_cancels_running_and_pending_jobs_without_leftovers() {
    let work = TestDir::new("cancel");
    let staging_root = work.path().join("staging");
    let output_dir = work.path().join("out");
    fs::create_dir_all(&staging_root).expect("create staging");
    fs::create_dir_all(&output_dir).expect("create output");

    let input_1 = work.path().join("one.txt");
    let input_2 = work.path().join("two.txt");
    fs::write(&input_1, b"first").expect("write one");
    fs::write(&input_2, b"second").expect("write two");

    let started = Arc::new((Mutex::new(0usize), Condvar::new()));
    let mut registry = ConverterRegistry::new();
    registry.register_reader(Arc::new(SlowCancellableReader {
        started: Arc::clone(&started),
    }));
    registry
        .register_writer(Arc::new(SimpleMdWriter))
        .expect("register md writer");

    let scheduler = JobScheduler::with_staging_root(
        Arc::new(registry),
        PlatformResourceProfile::custom(1, 16 * 1024),
        staging_root.clone(),
    );

    let (events, callback) = make_event_collector();
    let ids = scheduler.submit_batch(
        vec![
            build_request("slow-1", &input_1, Some(DocFormat::Txt), DocFormat::Md, Some(&output_dir)),
            build_request("slow-2", &input_2, Some(DocFormat::Txt), DocFormat::Md, Some(&output_dir)),
        ],
        callback,
    );
    assert_eq!(ids.len(), 2);

    // Wait until worker starts the first job so slow-1 is running and slow-2 is still queued.
    {
        let (lock, condvar) = &*started;
        let mut count = lock.lock().expect("lock started");
        while *count < 1 {
            let (next, _) = condvar
                .wait_timeout(count, Duration::from_secs(5))
                .expect("wait start");
            count = next;
        }
    }

    // Cancel pending job first, then running job.
    assert!(scheduler.cancel_job("slow-2"));
    assert!(scheduler.cancel_job("slow-1"));

    let captured = wait_for_terminal_events(&events, 2, Duration::from_secs(5));
    let canceled_ids: Vec<&str> = captured
        .iter()
        .filter_map(|e| match e {
            JobProgressEvent::Canceled { job_id } => Some(job_id.as_str()),
            _ => None,
        })
        .collect();
    assert!(canceled_ids.contains(&"slow-1"), "expected slow-1 canceled: {captured:?}");
    assert!(canceled_ids.contains(&"slow-2"), "expected slow-2 canceled: {captured:?}");
    assert_eq!(scheduler.active_job_count(), 0);
    assert_eq!(fs::read_dir(&output_dir).expect("read output").count(), 0);
    assert_eq!(fs::read_dir(&staging_root).expect("read staging").count(), 0);

    // Also verify cancel_all on a fresh batch.
    let (events2, callback2) = make_event_collector();
    scheduler.submit_batch(
        vec![
            build_request("all-1", &input_1, Some(DocFormat::Txt), DocFormat::Md, Some(&output_dir)),
            build_request("all-2", &input_2, Some(DocFormat::Txt), DocFormat::Md, Some(&output_dir)),
        ],
        callback2,
    );
    let canceled_count = scheduler.cancel_all();
    assert_eq!(canceled_count, 2);
    let captured2 = wait_for_terminal_events(&events2, 2, Duration::from_secs(5));
    assert_eq!(
        captured2
            .iter()
            .filter(|e| matches!(e, JobProgressEvent::Canceled { .. }))
            .count(),
        2
    );
    assert_eq!(fs::read_dir(&output_dir).expect("read output").count(), 0);
    assert_eq!(fs::read_dir(&staging_root).expect("read staging").count(), 0);
}

#[test]
fn scheduler_isolates_encrypted_and_scanned_pdf_errors_in_mixed_batch() {
    let work = TestDir::new("mixed-errors");
    let staging_root = work.path().join("staging");
    let output_dir = work.path().join("out");
    fs::create_dir_all(&staging_root).expect("create staging");
    fs::create_dir_all(&output_dir).expect("create output");

    let valid_md = work.path().join("valid.md");
    fs::write(&valid_md, b"# Valid Document\n\nStill converts cleanly.\n").expect("write md");

    let encrypted_pdf = work.path().join("locked.pdf");
    fs::write(&encrypted_pdf, build_encrypted_pdf()).expect("write encrypted pdf");

    let scanned_pdf = work.path().join("scan.pdf");
    fs::write(&scanned_pdf, build_scanned_image_only_pdf()).expect("write scanned pdf");

    let scheduler = JobScheduler::with_staging_root(
        Arc::new(ConverterRegistry::with_builtin_engines()),
        PlatformResourceProfile::custom(2, 64 * 1024),
        staging_root.clone(),
    );

    let (events, callback) = make_event_collector();
    scheduler.submit_batch(
        vec![
            build_request("ok-md", &valid_md, Some(DocFormat::Md), DocFormat::Txt, Some(&output_dir)),
            build_request("err-enc", &encrypted_pdf, Some(DocFormat::Pdf), DocFormat::Docx, Some(&output_dir)),
            build_request("err-scan", &scanned_pdf, Some(DocFormat::Pdf), DocFormat::Docx, Some(&output_dir)),
        ],
        callback,
    );

    let captured = wait_for_terminal_events(&events, 3, Duration::from_secs(15));

    assert!(captured.iter().any(|e| matches!(
        e,
        JobProgressEvent::Completed { job_id, output_size, .. }
            if job_id == "ok-md" && *output_size > 0
    )));
    assert!(captured.iter().any(|e| matches!(
        e,
        JobProgressEvent::Failed { job_id, error_code, message }
            if job_id == "err-enc"
                && *error_code == JobErrorCode::EncryptedPdf
                && message.to_ascii_lowercase().contains("password")
    )));
    assert!(captured.iter().any(|e| matches!(
        e,
        JobProgressEvent::Failed { job_id, error_code, message }
            if job_id == "err-scan"
                && *error_code == JobErrorCode::ScannedPdfNoTextLayer
                && message.to_ascii_lowercase().contains("scanned")
    )));
    assert_eq!(fs::read_dir(&staging_root).expect("read staging").count(), 0);
}

#[test]
fn inspect_local_paths_uses_magic_bytes_and_flags_invalid_entries() {
    let work = TestDir::new("inspect");
    let renamed_pdf = work.path().join("disguised.bin");
    fs::write(&renamed_pdf, b"%PDF-1.7\n1 0 obj\n").expect("write pdf");

    let disguised_docm = work.path().join("macro.docx");
    fs::write(&disguised_docm, build_docm_bytes()).expect("write docm");

    let unsupported_png = work.path().join("image.png");
    fs::write(
        &unsupported_png,
        [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00],
    )
    .expect("write png");

    let folder = work.path().join("subdir");
    fs::create_dir_all(&folder).expect("create subdir");

    let missing = work.path().join("does-not-exist.pdf");

    let results = inspect_local_paths(&[
        renamed_pdf.to_string_lossy().into_owned(),
        disguised_docm.to_string_lossy().into_owned(),
        unsupported_png.to_string_lossy().into_owned(),
        folder.to_string_lossy().into_owned(),
        missing.to_string_lossy().into_owned(),
    ]);
    assert_eq!(results.len(), 5);

    assert!(results[0].supported);
    assert_eq!(results[0].detected_format, Some(DocFormat::Pdf));
    assert_eq!(results[0].source_role, Some(FormatRole::TwoWay));
    assert_eq!(results[0].default_target, Some(DocFormat::Docx));

    assert!(results[1].supported);
    assert_eq!(results[1].detected_format, Some(DocFormat::Docm));
    assert_eq!(results[1].source_role, Some(FormatRole::InputOnly));
    assert_eq!(results[1].default_target, Some(DocFormat::Pdf));

    assert!(!results[2].supported);
    assert!(!results[2].is_directory);
    assert_eq!(results[2].detected_format, None);
    assert!(results[2].error.is_some());

    assert!(!results[3].supported);
    assert!(results[3].is_directory);
    assert!(results[3].error.is_some());

    assert!(!results[4].supported);
    assert!(!results[4].is_directory);
    assert_eq!(results[4].size_bytes, None);
    assert!(results[4].error.is_some());
}

fn build_png_bytes(width: u32, height: u32) -> Vec<u8> {
    let mut img = image::RgbaImage::new(width, height);
    for (x, y, pixel) in img.enumerate_pixels_mut() {
        *pixel = image::Rgba([
            ((x * 7) % 256) as u8,
            ((y * 11) % 256) as u8,
            180,
            255,
        ]);
    }
    let mut out = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(img)
        .write_to(&mut out, image::ImageFormat::Png)
        .expect("encode png fixture");
    out.into_inner()
}

fn build_svg_bytes(width: u32, height: u32) -> Vec<u8> {
    format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}" viewBox="0 0 {width} {height}"><rect x="0" y="0" width="{width}" height="{height}" fill="#10b981"/></svg>"##
    )
    .into_bytes()
}

fn build_image_request(
    job_id: &str,
    source_path: &Path,
    source_format: Option<ImageFormat>,
    target_format: ImageFormat,
    output_dir: Option<&Path>,
    options: ImageConversionOptions,
) -> ImageJobRequest {
    ImageJobRequest {
        job_id: job_id.to_string(),
        input: InputSource::from_path(source_path),
        source_format,
        target_format,
        output_dir: output_dir.map(Path::to_path_buf),
        options,
    }
}

struct GatedDocumentReader {
    started: Arc<(Mutex<usize>, Condvar)>,
    gate: Arc<(Mutex<bool>, Condvar)>,
}

impl DocumentReader for GatedDocumentReader {
    fn format(&self) -> DocFormat {
        DocFormat::Txt
    }

    fn read(
        &self,
        input: &mut dyn ReadSeek,
        ctx: &ConversionContext<'_>,
    ) -> ToolkitResult<DocumentIR> {
        {
            let (lock, condvar) = &*self.started;
            let mut count = lock.lock().expect("lock doc started");
            *count += 1;
            condvar.notify_all();
        }
        {
            let (lock, condvar) = &*self.gate;
            let mut open = lock.lock().expect("lock doc gate");
            while !*open {
                ctx.cancel.check()?;
                let (next, _) = condvar
                    .wait_timeout(open, Duration::from_millis(25))
                    .expect("wait doc gate");
                open = next;
            }
        }
        let mut text = String::new();
        input.read_to_string(&mut text)?;
        Ok(DocumentIR {
            meta: DocumentMeta::default(),
            blocks: vec![Block::Paragraph(vec![Inline::plain(text)])],
        })
    }
}

struct SlowCancellableImageReader {
    started: Arc<(Mutex<usize>, Condvar)>,
}

impl ImageReader for SlowCancellableImageReader {
    fn format(&self) -> ImageFormat {
        ImageFormat::Png
    }

    fn read(
        &self,
        _input: &mut dyn ReadSeek,
        ctx: &ImageConversionContext<'_>,
    ) -> ToolkitResult<DecodedImage> {
        {
            let (lock, condvar) = &*self.started;
            let mut count = lock.lock().expect("lock image started");
            *count += 1;
            condvar.notify_all();
        }
        fs::write(ctx.staging_dir.file_path("partial-img.work"), b"working")?;
        for _ in 0..400 {
            ctx.cancel.check()?;
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(DecodedImage::new(
            image::DynamicImage::new_rgba8(2, 2),
            ImageFormat::Png,
        ))
    }
}

struct SimpleWebpStubWriter;

impl ImageWriter for SimpleWebpStubWriter {
    fn format(&self) -> ImageFormat {
        ImageFormat::Webp
    }

    fn write(
        &self,
        _image: &DecodedImage,
        output: &mut dyn Write,
        _ctx: &ImageConversionContext<'_>,
    ) -> ToolkitResult<()> {
        output.write_all(b"stub-webp")?;
        Ok(())
    }
}

#[test]
fn resource_profile_exposes_platform_image_safety_limits() {
    let desktop = PlatformResourceProfile::desktop();
    assert_eq!(desktop.image_safety_limits(), ImageSafetyLimits::desktop());

    let mobile = PlatformResourceProfile::mobile();
    assert_eq!(mobile.image_safety_limits(), ImageSafetyLimits::mobile());

    let custom_limits = ImageSafetyLimits {
        max_dimension: 2048,
        max_pixels: 4_000_000,
        max_decoded_bytes: 32 * 1024 * 1024,
        max_svg_xml_bytes: 2 * 1024 * 1024,
    };
    let custom = PlatformResourceProfile::custom(2, 32 * 1024).with_image_safety_limits(custom_limits);
    assert_eq!(custom.image_safety_limits(), custom_limits);
}

#[test]
fn inspect_local_image_paths_probes_magic_bytes_and_dimensions() {
    let work = TestDir::new("inspect-images");

    let renamed_png = work.path().join("disguised.jpg");
    fs::write(&renamed_png, build_png_bytes(32, 20)).expect("write png");

    let svg_file = work.path().join("badge.svg");
    fs::write(&svg_file, build_svg_bytes(120, 80)).expect("write svg");

    let text_file = work.path().join("notes.txt");
    fs::write(&text_file, b"plain text, not an image").expect("write txt");

    let folder = work.path().join("folder");
    fs::create_dir_all(&folder).expect("create dir");

    let missing = work.path().join("missing.png");

    let results = inspect_local_image_paths(&[
        renamed_png.to_string_lossy().into_owned(),
        svg_file.to_string_lossy().into_owned(),
        text_file.to_string_lossy().into_owned(),
        folder.to_string_lossy().into_owned(),
        missing.to_string_lossy().into_owned(),
    ]);
    assert_eq!(results.len(), 5);

    assert!(results[0].supported);
    assert_eq!(results[0].detected_format, Some(ImageFormat::Png));
    assert_eq!(results[0].source_role, Some(FormatRole::TwoWay));
    assert_eq!(results[0].default_target, Some(ImageFormat::Webp));
    assert_eq!(results[0].width, Some(32));
    assert_eq!(results[0].height, Some(20));
    assert!(!results[0].is_directory);
    assert_eq!(results[0].error, None);

    assert!(results[1].supported);
    assert_eq!(results[1].detected_format, Some(ImageFormat::Svg));
    assert_eq!(results[1].source_role, Some(FormatRole::InputOnly));
    assert_eq!(results[1].default_target, Some(ImageFormat::Png));
    assert_eq!(results[1].width, Some(120));
    assert_eq!(results[1].height, Some(80));
    assert_eq!(results[1].error, None);

    assert!(!results[2].supported);
    assert!(!results[2].is_directory);
    assert_eq!(results[2].detected_format, None);
    assert_eq!(results[2].width, None);
    assert_eq!(results[2].height, None);
    assert!(results[2].error.is_some());

    assert!(!results[3].supported);
    assert!(results[3].is_directory);
    assert_eq!(results[3].size_bytes, None);
    assert!(results[3].error.is_some());

    assert!(!results[4].supported);
    assert!(!results[4].is_directory);
    assert_eq!(results[4].size_bytes, None);
    assert!(results[4].error.is_some());
}

#[test]
fn scheduler_runs_mixed_document_and_image_batches_with_collision_safety() {
    let work = TestDir::new("mixed-doc-image");
    let staging_root = work.path().join("staging");
    let output_dir = work.path().join("out");
    fs::create_dir_all(&staging_root).expect("create staging");
    fs::create_dir_all(&output_dir).expect("create out");

    let md_path = work.path().join("notes.md");
    let md_bytes = b"# Mixed Queue\n\nDocument and image jobs share workers.\n";
    fs::write(&md_path, md_bytes).expect("write md");

    let html_path = work.path().join("page.html");
    let html_bytes = b"<!DOCTYPE html><html><body><h1>Title</h1><p>Body</p></body></html>";
    fs::write(&html_path, html_bytes).expect("write html");

    let logo_png_path = work.path().join("logo.png");
    let logo_png_bytes = build_png_bytes(48, 32);
    fs::write(&logo_png_path, &logo_png_bytes).expect("write logo.png");

    let logo_svg_path = work.path().join("logo.svg");
    let logo_svg_bytes = build_svg_bytes(64, 64);
    fs::write(&logo_svg_path, &logo_svg_bytes).expect("write logo.svg");

    let auto_png_path = work.path().join("photo.bin");
    let auto_png_bytes = build_png_bytes(80, 40);
    fs::write(&auto_png_path, &auto_png_bytes).expect("write photo.bin");

    let scheduler = JobScheduler::with_registries(
        Arc::new(ConverterRegistry::with_builtin_engines()),
        Arc::new(ImageConverterRegistry::with_builtin_engines()),
        PlatformResourceProfile::custom(4, 64 * 1024),
        staging_root.clone(),
    );

    let (events, callback) = make_event_collector();
    let doc_ids = scheduler.submit_batch(
        vec![
            build_request("doc-md-txt", &md_path, Some(DocFormat::Md), DocFormat::Txt, Some(&output_dir)),
            build_request("doc-html-md", &html_path, Some(DocFormat::Html), DocFormat::Md, Some(&output_dir)),
        ],
        callback,
    );
    let callback_img = {
        let writer = Arc::clone(&events);
        move |event: JobProgressEvent| {
            let (lock, condvar) = &*writer;
            let mut guard = lock.lock().expect("lock events");
            guard.push(event);
            condvar.notify_all();
        }
    };
    let img_ids = scheduler.submit_image_batch(
        vec![
            build_image_request(
                "img-logo-png",
                &logo_png_path,
                Some(ImageFormat::Png),
                ImageFormat::Webp,
                Some(&output_dir),
                ImageConversionOptions::default(),
            ),
            build_image_request(
                "img-logo-svg",
                &logo_svg_path,
                Some(ImageFormat::Svg),
                ImageFormat::Webp,
                Some(&output_dir),
                ImageConversionOptions::default(),
            ),
            build_image_request(
                "img-auto-jpg",
                &auto_png_path,
                None,
                ImageFormat::Jpg,
                Some(&output_dir),
                ImageConversionOptions {
                    quality: 80,
                    resize: ImageResizeSpec::FitWithin {
                        max_width: Some(40),
                        max_height: Some(40),
                        do_not_upscale: true,
                    },
                    ..ImageConversionOptions::default()
                },
            ),
        ],
        callback_img,
    );

    assert_eq!(doc_ids.len(), 2);
    assert_eq!(img_ids.len(), 3);

    let captured = wait_for_terminal_events(&events, 5, Duration::from_secs(30));
    assert_eq!(scheduler.active_job_count(), 0);

    for job_id in doc_ids.iter().chain(img_ids.iter()) {
        assert!(
            captured
                .iter()
                .any(|e| matches!(e, JobProgressEvent::Queued { job_id: id } if id == job_id)),
            "missing Queued for {job_id}"
        );
        assert!(
            captured
                .iter()
                .any(|e| matches!(e, JobProgressEvent::Running { job_id: id, .. } if id == job_id)),
            "missing Running for {job_id}"
        );
        let completed = captured.iter().find_map(|e| match e {
            JobProgressEvent::Completed {
                job_id: id,
                output_path,
                output_size,
            } if id == job_id => Some((output_path, *output_size)),
            _ => None,
        });
        let (output_path, output_size) =
            completed.unwrap_or_else(|| panic!("missing Completed for {job_id}: {captured:?}"));
        assert!(output_path.exists());
        assert_eq!(fs::metadata(output_path).expect("meta").len(), output_size);
        assert!(output_size > 0);
    }

    let mut logo_outputs: Vec<PathBuf> = captured
        .iter()
        .filter_map(|e| match e {
            JobProgressEvent::Completed {
                job_id,
                output_path,
                ..
            } if job_id == "img-logo-png" || job_id == "img-logo-svg" => Some(output_path.clone()),
            _ => None,
        })
        .collect();
    logo_outputs.sort();
    assert_eq!(
        logo_outputs,
        vec![
            output_dir.join("logo (1).webp"),
            output_dir.join("logo.webp"),
        ]
    );
    for path in &logo_outputs {
        let bytes = fs::read(path).expect("read webp output");
        assert_eq!(
            detect_image_format_from_bytes(&bytes, path.file_name().and_then(|s| s.to_str())),
            Some(ImageFormat::Webp)
        );
    }

    let jpg_output = captured
        .iter()
        .find_map(|e| match e {
            JobProgressEvent::Completed {
                job_id,
                output_path,
                ..
            } if job_id == "img-auto-jpg" => Some(output_path.clone()),
            _ => None,
        })
        .expect("img-auto-jpg output");
    let jpg_bytes = fs::read(&jpg_output).expect("read jpg output");
    let jpg_meta = probe_image_header_from_bytes(&jpg_bytes, None).expect("probe jpg");
    assert_eq!(jpg_meta.format, ImageFormat::Jpg);
    assert_eq!(jpg_meta.width, Some(40));
    assert_eq!(jpg_meta.height, Some(20));

    // Confirm no input mutation, no temp leftovers, and empty staging root.
    assert_eq!(fs::read(&md_path).expect("read md"), md_bytes);
    assert_eq!(fs::read(&html_path).expect("read html"), html_bytes);
    assert_eq!(fs::read(&logo_png_path).expect("read logo.png"), logo_png_bytes);
    assert_eq!(fs::read(&logo_svg_path).expect("read logo.svg"), logo_svg_bytes);
    assert_eq!(fs::read(&auto_png_path).expect("read photo.bin"), auto_png_bytes);

    let leftover_tmps = fs::read_dir(&output_dir)
        .expect("read out dir")
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .count();
    assert_eq!(leftover_tmps, 0);
    assert_eq!(fs::read_dir(&staging_root).expect("read staging").count(), 0);
}

#[test]
fn scheduler_cancel_jobs_is_scoped_and_preserves_other_domain_jobs() {
    let work = TestDir::new("scoped-cancel");
    let staging_root = work.path().join("staging");
    let output_dir = work.path().join("out");
    fs::create_dir_all(&staging_root).expect("create staging");
    fs::create_dir_all(&output_dir).expect("create out");

    let doc_input_1 = work.path().join("d1.txt");
    let doc_input_2 = work.path().join("d2.txt");
    fs::write(&doc_input_1, b"doc one").expect("write d1");
    fs::write(&doc_input_2, b"doc two").expect("write d2");

    let img_input_1 = work.path().join("i1.png");
    let img_input_2 = work.path().join("i2.png");
    fs::write(&img_input_1, b"img one").expect("write i1");
    fs::write(&img_input_2, b"img two").expect("write i2");

    let doc_started = Arc::new((Mutex::new(0usize), Condvar::new()));
    let img_started = Arc::new((Mutex::new(0usize), Condvar::new()));
    let doc_gate = Arc::new((Mutex::new(false), Condvar::new()));

    let mut doc_registry = ConverterRegistry::new();
    doc_registry.register_reader(Arc::new(GatedDocumentReader {
        started: Arc::clone(&doc_started),
        gate: Arc::clone(&doc_gate),
    }));
    doc_registry
        .register_writer(Arc::new(SimpleMdWriter))
        .expect("register md writer");

    let mut img_registry = ImageConverterRegistry::new();
    img_registry.register_reader(Arc::new(SlowCancellableImageReader {
        started: Arc::clone(&img_started),
    }));
    img_registry
        .register_writer(Arc::new(SimpleWebpStubWriter))
        .expect("register webp stub writer");

    let scheduler = JobScheduler::with_registries(
        Arc::new(doc_registry),
        Arc::new(img_registry),
        PlatformResourceProfile::custom(2, 16 * 1024),
        staging_root.clone(),
    );

    let (events, doc_cb) = make_event_collector();
    let img_cb = {
        let writer = Arc::clone(&events);
        move |event: JobProgressEvent| {
            let (lock, condvar) = &*writer;
            let mut guard = lock.lock().expect("lock events");
            guard.push(event);
            condvar.notify_all();
        }
    };

    // Start one running doc job and one running image job.
    scheduler.submit_batch(
        vec![build_request("doc-1", &doc_input_1, Some(DocFormat::Txt), DocFormat::Md, Some(&output_dir))],
        doc_cb,
    );
    scheduler.submit_image_batch(
        vec![build_image_request(
            "img-1",
            &img_input_1,
            Some(ImageFormat::Png),
            ImageFormat::Webp,
            Some(&output_dir),
            ImageConversionOptions::default(),
        )],
        img_cb,
    );

    // Wait until both worker threads have picked up doc-1 and img-1.
    {
        let (lock, condvar) = &*doc_started;
        let mut count = lock.lock().expect("lock doc started");
        while *count < 1 {
            let (next, _) = condvar
                .wait_timeout(count, Duration::from_secs(5))
                .expect("wait doc start");
            count = next;
        }
    }
    {
        let (lock, condvar) = &*img_started;
        let mut count = lock.lock().expect("lock img started");
        while *count < 1 {
            let (next, _) = condvar
                .wait_timeout(count, Duration::from_secs(5))
                .expect("wait img start");
            count = next;
        }
    }

    // Queue one pending doc job and one pending image job behind the two running jobs.
    let doc_cb2 = {
        let writer = Arc::clone(&events);
        move |event: JobProgressEvent| {
            let (lock, condvar) = &*writer;
            let mut guard = lock.lock().expect("lock events");
            guard.push(event);
            condvar.notify_all();
        }
    };
    let img_cb2 = {
        let writer = Arc::clone(&events);
        move |event: JobProgressEvent| {
            let (lock, condvar) = &*writer;
            let mut guard = lock.lock().expect("lock events");
            guard.push(event);
            condvar.notify_all();
        }
    };
    scheduler.submit_batch(
        vec![build_request("doc-2", &doc_input_2, Some(DocFormat::Txt), DocFormat::Md, Some(&output_dir))],
        doc_cb2,
    );
    scheduler.submit_image_batch(
        vec![build_image_request(
            "img-2",
            &img_input_2,
            Some(ImageFormat::Png),
            ImageFormat::Webp,
            Some(&output_dir),
            ImageConversionOptions::default(),
        )],
        img_cb2,
    );

    let canceled = scheduler.cancel_jobs(&[
        "img-1".to_string(),
        "img-2".to_string(),
        "img-2".to_string(),
        "missing".to_string(),
    ]);
    assert_eq!(canceled, 2);

    // Release document gate so doc-1 and doc-2 finish uninterrupted.
    {
        let (lock, condvar) = &*doc_gate;
        *lock.lock().expect("lock doc gate") = true;
        condvar.notify_all();
    }

    let captured = wait_for_terminal_events(&events, 4, Duration::from_secs(10));
    assert_eq!(scheduler.active_job_count(), 0);

    for img_id in ["img-1", "img-2"] {
        assert!(
            captured
                .iter()
                .any(|e| matches!(e, JobProgressEvent::Canceled { job_id } if job_id == img_id)),
            "expected {img_id} canceled: {captured:?}"
        );
    }
    for doc_id in ["doc-1", "doc-2"] {
        let output_path = captured
            .iter()
            .find_map(|e| match e {
                JobProgressEvent::Completed {
                    job_id,
                    output_path,
                    ..
                } if job_id == doc_id => Some(output_path),
                _ => None,
            })
            .unwrap_or_else(|| panic!("expected {doc_id} completed: {captured:?}"));
        assert!(output_path.exists());
    }

    assert!(!output_dir.join("i1.webp").exists());
    assert!(!output_dir.join("i2.webp").exists());
    assert_eq!(fs::read_dir(&staging_root).expect("read staging").count(), 0);
}

#[test]
fn scheduler_classifies_image_errors_and_enforces_profile_safety_limits() {
    let work = TestDir::new("image-errors");
    let staging_root = work.path().join("staging");
    let output_dir = work.path().join("out");
    fs::create_dir_all(&staging_root).expect("create staging");
    fs::create_dir_all(&output_dir).expect("create out");

    let small_png = work.path().join("small.png");
    fs::write(&small_png, build_png_bytes(12, 12)).expect("write small png");

    let large_png = work.path().join("large.png");
    fs::write(&large_png, build_png_bytes(32, 32)).expect("write large png");

    let corrupt_png = work.path().join("corrupt.png");
    fs::write(
        &corrupt_png,
        [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00],
    )
    .expect("write corrupt png");

    let unknown_txt = work.path().join("unknown.txt");
    fs::write(&unknown_txt, b"definitely not an image").expect("write unknown txt");

    let tight_limits = ImageSafetyLimits {
        max_dimension: 16,
        max_pixels: 256,
        max_decoded_bytes: 1024 * 1024,
        max_svg_xml_bytes: 1024 * 1024,
    };
    let profile = PlatformResourceProfile::custom(2, 64 * 1024)
        .with_image_safety_limits(tight_limits);
    let scheduler = JobScheduler::with_registries(
        Arc::new(ConverterRegistry::with_builtin_engines()),
        Arc::new(ImageConverterRegistry::with_builtin_engines()),
        profile,
        staging_root.clone(),
    );

    let (events, callback) = make_event_collector();
    scheduler.submit_image_batch(
        vec![
            build_image_request(
                "ok-small",
                &small_png,
                Some(ImageFormat::Png),
                ImageFormat::Webp,
                Some(&output_dir),
                ImageConversionOptions::default(),
            ),
            build_image_request(
                "err-dim",
                &large_png,
                Some(ImageFormat::Png),
                ImageFormat::Webp,
                Some(&output_dir),
                ImageConversionOptions::default(),
            ),
            build_image_request(
                "err-malformed",
                &corrupt_png,
                Some(ImageFormat::Png),
                ImageFormat::Webp,
                Some(&output_dir),
                ImageConversionOptions::default(),
            ),
            build_image_request(
                "err-unknown",
                &unknown_txt,
                None,
                ImageFormat::Png,
                Some(&output_dir),
                ImageConversionOptions::default(),
            ),
            build_image_request(
                "err-heic-target",
                &small_png,
                Some(ImageFormat::Png),
                ImageFormat::Heic,
                Some(&output_dir),
                ImageConversionOptions::default(),
            ),
        ],
        callback,
    );

    let captured = wait_for_terminal_events(&events, 5, Duration::from_secs(15));
    assert!(captured.iter().any(|e| matches!(
        e,
        JobProgressEvent::Completed { job_id, output_size, .. }
            if job_id == "ok-small" && *output_size > 0
    )));
    assert!(captured.iter().any(|e| matches!(
        e,
        JobProgressEvent::Failed { job_id, error_code, .. }
            if job_id == "err-dim" && *error_code == JobErrorCode::ImageDimensionsTooLarge
    )));
    assert!(captured.iter().any(|e| matches!(
        e,
        JobProgressEvent::Failed { job_id, error_code, .. }
            if job_id == "err-malformed" && *error_code == JobErrorCode::MalformedImage
    )));
    assert!(captured.iter().any(|e| matches!(
        e,
        JobProgressEvent::Failed { job_id, error_code, .. }
            if job_id == "err-unknown" && *error_code == JobErrorCode::UnsupportedFormat
    )));
    assert!(captured.iter().any(|e| matches!(
        e,
        JobProgressEvent::Failed { job_id, error_code, .. }
            if job_id == "err-heic-target" && *error_code == JobErrorCode::UnsupportedConversion
    )));

    let (feature_code, feature_msg) = classify_error(&ToolkitError::UnsupportedImageFeature {
        format: ImageFormat::Heic,
        reason: "image sequence track".to_string(),
    });
    assert_eq!(feature_code, JobErrorCode::UnsupportedImageFeature);
    assert!(feature_msg.contains("HEIC"));

    let (dim_code, dim_msg) = classify_error(&ToolkitError::ImageDimensionsTooLarge {
        width: 20_000,
        height: 20_000,
        max_dimension: 16_384,
        max_pixels: 100_000_000,
    });
    assert_eq!(dim_code, JobErrorCode::ImageDimensionsTooLarge);
    assert!(dim_msg.contains("100 MP"));

    assert_eq!(fs::read_dir(&staging_root).expect("read staging").count(), 0);
}

// ---------------------------------------------------------------------------
// Iteration 3 Phase 5: Unified 3-Domain (Document + Image + Audio) Tests
// ---------------------------------------------------------------------------

fn build_wav_sine_bytes(sample_rate: u32, channels: u16, frames: usize, freq_hz: f64) -> Vec<u8> {
    let mut pcm = Vec::with_capacity(frames * channels as usize);
    for i in 0..frames {
        let t = i as f64 / sample_rate as f64;
        let sample = ((2.0 * PI * freq_hz * t).sin() * 0.5 * 32_767.0)
            .round()
            .clamp(-32_768.0, 32_767.0) as i16;
        for _ in 0..channels {
            pcm.push(sample);
        }
    }
    let data_len = (pcm.len() * 2) as u32;
    let block_align = channels * 2;
    let byte_rate = sample_rate * block_align as u32;

    let mut body = Vec::with_capacity(36 + pcm.len() * 2);
    body.extend_from_slice(b"WAVE");
    body.extend_from_slice(b"fmt ");
    body.extend_from_slice(&16u32.to_le_bytes());
    body.extend_from_slice(&1u16.to_le_bytes());
    body.extend_from_slice(&channels.to_le_bytes());
    body.extend_from_slice(&sample_rate.to_le_bytes());
    body.extend_from_slice(&byte_rate.to_le_bytes());
    body.extend_from_slice(&block_align.to_le_bytes());
    body.extend_from_slice(&16u16.to_le_bytes());
    body.extend_from_slice(b"data");
    body.extend_from_slice(&data_len.to_le_bytes());
    for s in pcm {
        body.extend_from_slice(&s.to_le_bytes());
    }

    let mut out = Vec::with_capacity(8 + body.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    out
}

fn mp4_box(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
    out.extend_from_slice(fourcc);
    out.extend_from_slice(payload);
    out
}

fn mp4_ftyp(major: &[u8; 4], compat: &[&[u8; 4]]) -> Vec<u8> {
    let mut p = Vec::new();
    p.extend_from_slice(major);
    p.extend_from_slice(&0u32.to_be_bytes());
    for c in compat {
        p.extend_from_slice(*c);
    }
    mp4_box(b"ftyp", &p)
}

fn mp4_mvhd(timescale: u32, duration: u32) -> Vec<u8> {
    let mut p = Vec::with_capacity(100);
    p.extend_from_slice(&0u32.to_be_bytes());
    p.extend_from_slice(&0u32.to_be_bytes());
    p.extend_from_slice(&0u32.to_be_bytes());
    p.extend_from_slice(&timescale.to_be_bytes());
    p.extend_from_slice(&duration.to_be_bytes());
    p.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    p.extend_from_slice(&0x0100u16.to_be_bytes());
    p.extend_from_slice(&[0u8; 10]);
    p.extend_from_slice(&[
        0x00, 0x01, 0x00, 0x00, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 0, 0, 0, 0x00, 0x01, 0x00, 0x00, 0, 0, 0, 0,
        0, 0, 0, 0, 0, 0, 0, 0, 0x40, 0x00, 0x00, 0x00,
    ]);
    p.extend_from_slice(&[0u8; 24]);
    p.extend_from_slice(&3u32.to_be_bytes());
    mp4_box(b"mvhd", &p)
}

fn mp4_tkhd(track_id: u32, duration: u32) -> Vec<u8> {
    let mut p = Vec::with_capacity(84);
    p.extend_from_slice(&[0, 0, 0, 0x03]);
    p.extend_from_slice(&0u32.to_be_bytes());
    p.extend_from_slice(&0u32.to_be_bytes());
    p.extend_from_slice(&track_id.to_be_bytes());
    p.extend_from_slice(&0u32.to_be_bytes());
    p.extend_from_slice(&duration.to_be_bytes());
    p.extend_from_slice(&[0u8; 8]);
    p.extend_from_slice(&0u16.to_be_bytes());
    p.extend_from_slice(&0u16.to_be_bytes());
    p.extend_from_slice(&0x0100u16.to_be_bytes());
    p.extend_from_slice(&0u16.to_be_bytes());
    p.extend_from_slice(&[
        0x00, 0x01, 0x00, 0x00, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 0, 0, 0, 0x00, 0x01, 0x00, 0x00, 0, 0, 0, 0,
        0, 0, 0, 0, 0, 0, 0, 0, 0x40, 0x00, 0x00, 0x00,
    ]);
    p.extend_from_slice(&0u32.to_be_bytes());
    p.extend_from_slice(&0u32.to_be_bytes());
    mp4_box(b"tkhd", &p)
}

fn mp4_esds(asc: &[u8]) -> Vec<u8> {
    let dcd_len = 13 + 2 + asc.len();
    let esd_len = 3 + 2 + dcd_len + 3;
    let mut p = Vec::new();
    p.extend_from_slice(&0u32.to_be_bytes());
    p.extend_from_slice(&[0x03, esd_len as u8, 0, 1, 0]);
    p.extend_from_slice(&[0x04, dcd_len as u8, 0x40, 0x15, 0, 0x18, 0]);
    p.extend_from_slice(&128_000u32.to_be_bytes());
    p.extend_from_slice(&128_000u32.to_be_bytes());
    p.extend_from_slice(&[0x05, asc.len() as u8]);
    p.extend_from_slice(asc);
    p.extend_from_slice(&[0x06, 0x01, 0x02]);
    mp4_box(b"esds", &p)
}

struct Mp4TrackFixture {
    id: u32,
    handler: [u8; 4],
    timescale: u32,
    sample_delta: u32,
    sample_count: u32,
    sample_sizes: Vec<u32>,
    sample_entry: Vec<u8>,
    edts_elst: Option<(u32, i32)>,
    chunk_offset_in_mdat: u32,
}

fn build_mp4_trak_fixture(
    spec: &Mp4TrackFixture,
    mdat_data_offset: u32,
    mvhd_duration: u32,
) -> Vec<u8> {
    let mdhd_duration = spec.sample_count.saturating_mul(spec.sample_delta);
    let tkhd = mp4_tkhd(spec.id, mvhd_duration);

    let edts = spec.edts_elst.map(|(seg_dur, media_time)| {
        let mut elst_p = Vec::new();
        elst_p.extend_from_slice(&0u32.to_be_bytes());
        elst_p.extend_from_slice(&1u32.to_be_bytes());
        elst_p.extend_from_slice(&seg_dur.to_be_bytes());
        elst_p.extend_from_slice(&media_time.to_be_bytes());
        elst_p.extend_from_slice(&1i16.to_be_bytes());
        elst_p.extend_from_slice(&0i16.to_be_bytes());
        mp4_box(b"edts", &mp4_box(b"elst", &elst_p))
    });

    let mut mdhd_p = Vec::new();
    mdhd_p.extend_from_slice(&0u32.to_be_bytes());
    mdhd_p.extend_from_slice(&0u32.to_be_bytes());
    mdhd_p.extend_from_slice(&0u32.to_be_bytes());
    mdhd_p.extend_from_slice(&spec.timescale.to_be_bytes());
    mdhd_p.extend_from_slice(&mdhd_duration.to_be_bytes());
    mdhd_p.extend_from_slice(&0x55C4u16.to_be_bytes());
    mdhd_p.extend_from_slice(&0u16.to_be_bytes());
    let mdhd = mp4_box(b"mdhd", &mdhd_p);

    let mut hdlr_p = vec![0u8; 24];
    hdlr_p[8..12].copy_from_slice(&spec.handler);
    hdlr_p.push(0);
    let hdlr = mp4_box(b"hdlr", &hdlr_p);

    let mut stsd_p = Vec::new();
    stsd_p.extend_from_slice(&0u32.to_be_bytes());
    stsd_p.extend_from_slice(&1u32.to_be_bytes());
    stsd_p.extend_from_slice(&spec.sample_entry);
    let stsd = mp4_box(b"stsd", &stsd_p);

    let mut stts_p = Vec::new();
    stts_p.extend_from_slice(&0u32.to_be_bytes());
    stts_p.extend_from_slice(&1u32.to_be_bytes());
    stts_p.extend_from_slice(&spec.sample_count.to_be_bytes());
    stts_p.extend_from_slice(&spec.sample_delta.to_be_bytes());
    let stts = mp4_box(b"stts", &stts_p);

    let mut stsc_p = Vec::new();
    stsc_p.extend_from_slice(&0u32.to_be_bytes());
    stsc_p.extend_from_slice(&1u32.to_be_bytes());
    stsc_p.extend_from_slice(&1u32.to_be_bytes());
    stsc_p.extend_from_slice(&spec.sample_count.to_be_bytes());
    stsc_p.extend_from_slice(&1u32.to_be_bytes());
    let stsc = mp4_box(b"stsc", &stsc_p);

    let mut stsz_p = Vec::new();
    stsz_p.extend_from_slice(&0u32.to_be_bytes());
    stsz_p.extend_from_slice(&0u32.to_be_bytes());
    stsz_p.extend_from_slice(&(spec.sample_sizes.len() as u32).to_be_bytes());
    for &sz in &spec.sample_sizes {
        stsz_p.extend_from_slice(&sz.to_be_bytes());
    }
    let stsz = mp4_box(b"stsz", &stsz_p);

    let mut stco_p = Vec::new();
    stco_p.extend_from_slice(&0u32.to_be_bytes());
    stco_p.extend_from_slice(&1u32.to_be_bytes());
    stco_p.extend_from_slice(&(mdat_data_offset + spec.chunk_offset_in_mdat).to_be_bytes());
    let stco = mp4_box(b"stco", &stco_p);

    let mut stbl_p = Vec::new();
    stbl_p.extend_from_slice(&stsd);
    stbl_p.extend_from_slice(&stts);
    stbl_p.extend_from_slice(&stsc);
    stbl_p.extend_from_slice(&stsz);
    stbl_p.extend_from_slice(&stco);
    let stbl = mp4_box(b"stbl", &stbl_p);

    let hdr_box = if &spec.handler == b"soun" {
        mp4_box(b"smhd", &[0u8; 8])
    } else {
        mp4_box(b"vmhd", &[0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0])
    };
    let url = mp4_box(b"url ", &[0, 0, 0, 1]);
    let mut dref_p = vec![0u8; 4];
    dref_p.extend_from_slice(&1u32.to_be_bytes());
    dref_p.extend_from_slice(&url);
    let dinf = mp4_box(b"dinf", &mp4_box(b"dref", &dref_p));

    let mut minf_p = Vec::new();
    minf_p.extend_from_slice(&hdr_box);
    minf_p.extend_from_slice(&dinf);
    minf_p.extend_from_slice(&stbl);
    let minf = mp4_box(b"minf", &minf_p);

    let mut mdia_p = Vec::new();
    mdia_p.extend_from_slice(&mdhd);
    mdia_p.extend_from_slice(&hdlr);
    mdia_p.extend_from_slice(&minf);
    let mdia = mp4_box(b"mdia", &mdia_p);

    let mut trak_p = Vec::new();
    trak_p.extend_from_slice(&tkhd);
    if let Some(edts_box) = edts {
        trak_p.extend_from_slice(&edts_box);
    }
    trak_p.extend_from_slice(&mdia);
    mp4_box(b"trak", &trak_p)
}

fn assemble_mp4_fixture(
    mvhd_duration_ms: u32,
    tracks: &mut [Mp4TrackFixture],
    mdat_chunks: &[Vec<u8>],
) -> Vec<u8> {
    let ftyp = mp4_ftyp(b"isom", &[b"isom", b"mp42"]);
    let mut mdat_payload = Vec::new();
    for (i, chunk) in mdat_chunks.iter().enumerate() {
        tracks[i].chunk_offset_in_mdat = mdat_payload.len() as u32;
        mdat_payload.extend_from_slice(chunk);
    }
    let build_moov = |mdat_data_offset: u32| {
        let mut p = mp4_mvhd(1_000, mvhd_duration_ms);
        for t in tracks.iter() {
            p.extend_from_slice(&build_mp4_trak_fixture(t, mdat_data_offset, mvhd_duration_ms));
        }
        mp4_box(b"moov", &p)
    };
    let placeholder = build_moov(0);
    let mdat_data_offset = (ftyp.len() + placeholder.len() + 8) as u32;
    let moov = build_moov(mdat_data_offset);
    let mdat = mp4_box(b"mdat", &mdat_payload);

    let mut out = Vec::with_capacity(ftyp.len() + moov.len() + mdat.len());
    out.extend_from_slice(&ftyp);
    out.extend_from_slice(&moov);
    out.extend_from_slice(&mdat);
    out
}

fn build_mp4_video_with_aac_bytes(sample_rate: u32, channels: u16, frames: usize) -> Vec<u8> {
    let mut pcm = Vec::with_capacity(frames * channels as usize);
    for i in 0..frames {
        let t = i as f64 / sample_rate as f64;
        let sample = ((2.0 * PI * 440.0 * t).sin() * 0.5) as f32;
        for _ in 0..channels {
            pcm.push(sample);
        }
    }
    let mut enc = RustyAacEncoder::new(AacEncoderConfig {
        bitrate_bps: 128_000,
        ..Default::default()
    });
    enc.set_streaming(true);
    enc.push_pcm(&pcm, channels, sample_rate).expect("aac push");
    enc.finish();
    let mut packets = Vec::new();
    loop {
        match enc.next_packet() {
            Ok(pkt) => packets.push(pkt.data),
            Err(rusty_aac::Error::Again) | Err(rusty_aac::Error::Eof) => break,
            Err(err) => panic!("aac encode error: {err}"),
        }
    }
    let asc = audio_specific_config_bytes(sample_rate, channels);
    let priming = enc.priming_samples();
    let duration_ms = ((frames as u64) * 1_000 / sample_rate as u64).max(1) as u32;

    let mut video_entry_p = vec![0u8; 78];
    video_entry_p[7] = 1;
    video_entry_p[24..26].copy_from_slice(&16u16.to_be_bytes());
    video_entry_p[26..28].copy_from_slice(&16u16.to_be_bytes());
    let video_entry = mp4_box(b"avc1", &video_entry_p);

    let mut audio_entry_p = Vec::new();
    audio_entry_p.extend_from_slice(&[0u8; 6]);
    audio_entry_p.extend_from_slice(&1u16.to_be_bytes());
    audio_entry_p.extend_from_slice(&[0u8; 8]);
    audio_entry_p.extend_from_slice(&channels.to_be_bytes());
    audio_entry_p.extend_from_slice(&16u16.to_be_bytes());
    audio_entry_p.extend_from_slice(&0u32.to_be_bytes());
    audio_entry_p.extend_from_slice(&(sample_rate.min(65_535) << 16).to_be_bytes());
    audio_entry_p.extend_from_slice(&mp4_esds(&asc));
    let audio_entry = mp4_box(b"mp4a", &audio_entry_p);

    let mut audio_mdat = Vec::new();
    let mut audio_sizes = Vec::with_capacity(packets.len());
    for pkt in &packets {
        audio_sizes.push(pkt.len() as u32);
        audio_mdat.extend_from_slice(pkt);
    }

    let video_chunk = vec![0u8; 32];
    let mut tracks = vec![
        Mp4TrackFixture {
            id: 1,
            handler: *b"vide",
            timescale: 30,
            sample_delta: 1,
            sample_count: 1,
            sample_sizes: vec![video_chunk.len() as u32],
            sample_entry: video_entry,
            edts_elst: None,
            chunk_offset_in_mdat: 0,
        },
        Mp4TrackFixture {
            id: 2,
            handler: *b"soun",
            timescale: sample_rate,
            sample_delta: 1024,
            sample_count: packets.len() as u32,
            sample_sizes: audio_sizes,
            sample_entry: audio_entry,
            edts_elst: Some((duration_ms, priming as i32)),
            chunk_offset_in_mdat: 0,
        },
    ];
    assemble_mp4_fixture(duration_ms, &mut tracks, &[video_chunk, audio_mdat])
}

fn build_silent_video_mp4_bytes() -> Vec<u8> {
    let mut video_entry_p = vec![0u8; 78];
    video_entry_p[7] = 1;
    video_entry_p[24..26].copy_from_slice(&16u16.to_be_bytes());
    video_entry_p[26..28].copy_from_slice(&16u16.to_be_bytes());
    let video_entry = mp4_box(b"avc1", &video_entry_p);
    let video_chunk = vec![0u8; 32];
    let mut tracks = vec![Mp4TrackFixture {
        id: 1,
        handler: *b"vide",
        timescale: 30,
        sample_delta: 1,
        sample_count: 1,
        sample_sizes: vec![video_chunk.len() as u32],
        sample_entry: video_entry,
        edts_elst: None,
        chunk_offset_in_mdat: 0,
    }];
    assemble_mp4_fixture(1_000, &mut tracks, &[video_chunk])
}

fn build_audio_request(
    job_id: &str,
    source_path: &Path,
    source_format: Option<AudioFormat>,
    target_format: AudioFormat,
    output_dir: Option<&Path>,
    options: AudioConversionOptions,
) -> AudioJobRequest {
    AudioJobRequest {
        job_id: job_id.to_string(),
        input: InputSource::from_path(source_path),
        source_format,
        target_format,
        output_dir: output_dir.map(Path::to_path_buf),
        options,
    }
}

struct GatedImageReader {
    started: Arc<(Mutex<usize>, Condvar)>,
    gate: Arc<(Mutex<bool>, Condvar)>,
}

impl ImageReader for GatedImageReader {
    fn format(&self) -> ImageFormat {
        ImageFormat::Png
    }

    fn read(
        &self,
        _input: &mut dyn ReadSeek,
        ctx: &ImageConversionContext<'_>,
    ) -> ToolkitResult<DecodedImage> {
        {
            let (lock, condvar) = &*self.started;
            let mut count = lock.lock().expect("lock img started");
            *count += 1;
            condvar.notify_all();
        }
        {
            let (lock, condvar) = &*self.gate;
            let mut open = lock.lock().expect("lock img gate");
            while !*open {
                ctx.cancel.check()?;
                let (next, _) = condvar
                    .wait_timeout(open, Duration::from_millis(25))
                    .expect("wait img gate");
                open = next;
            }
        }
        Ok(DecodedImage::new(
            image::DynamicImage::new_rgba8(2, 2),
            ImageFormat::Png,
        ))
    }
}

struct SlowCancellableAudioDecoder {
    started: Arc<(Mutex<usize>, Condvar)>,
}

impl AudioDecoder for SlowCancellableAudioDecoder {
    fn format(&self) -> AudioFormat {
        AudioFormat::Wav
    }

    fn open(
        &self,
        _input: Box<dyn AudioMediaSource>,
        ctx: &AudioConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn AudioDecodeStream>> {
        {
            let (lock, condvar) = &*self.started;
            let mut count = lock.lock().expect("lock audio started");
            *count += 1;
            condvar.notify_all();
        }
        fs::write(ctx.staging_dir.file_path("partial-aud.work"), b"working")?;
        for _ in 0..400 {
            ctx.cancel.check()?;
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(Box::new(StubAudioDecodeStream {
            info: AudioStreamInfo {
                source_format: AudioFormat::Wav,
                sample_rate_hz: 44_100,
                channels: 2,
                total_frames: Some(44_100),
                bits_per_sample: Some(16),
            },
            tags: AudioTags::default(),
            emitted: false,
        }))
    }
}

struct StubAudioDecodeStream {
    info: AudioStreamInfo,
    tags: AudioTags,
    emitted: bool,
}

impl AudioDecodeStream for StubAudioDecodeStream {
    fn stream_info(&self) -> &AudioStreamInfo {
        &self.info
    }

    fn tags(&self) -> &AudioTags {
        &self.tags
    }

    fn next_chunk(
        &mut self,
        _ctx: &AudioConversionContext<'_>,
    ) -> ToolkitResult<Option<PcmChunk>> {
        if self.emitted {
            return Ok(None);
        }
        self.emitted = true;
        Ok(PcmChunk::new_interleaved(vec![0.0; 256], 2))
    }
}

struct SimpleFlacStubEncoder;

impl AudioEncoder for SimpleFlacStubEncoder {
    fn format(&self) -> AudioFormat {
        AudioFormat::Flac
    }

    fn negotiate_spec(
        &self,
        source_info: &AudioStreamInfo,
        options: &AudioConversionOptions,
    ) -> AudioEncodeSpec {
        AudioEncodeSpec {
            sample_rate_hz: source_info.sample_rate_hz,
            source_sample_rate_hz: source_info.sample_rate_hz,
            channels: source_info.channels,
            bit_depth: options.bit_depth,
            bitrate_kbps: options.bitrate_kbps,
            dither: false,
        }
    }

    fn open<'w>(
        &self,
        _spec: AudioEncodeSpec,
        _tags: &AudioTags,
        output: &'w mut dyn Write,
        _ctx: &AudioConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn AudioEncodeStream + 'w>> {
        Ok(Box::new(SimpleFlacStubStream { output }))
    }
}

struct SimpleFlacStubStream<'w> {
    output: &'w mut dyn Write,
}

impl AudioEncodeStream for SimpleFlacStubStream<'_> {
    fn write_chunk(
        &mut self,
        _chunk: &PcmChunk,
        _ctx: &AudioConversionContext<'_>,
    ) -> ToolkitResult<()> {
        Ok(())
    }

    fn finish(self: Box<Self>, _ctx: &AudioConversionContext<'_>) -> ToolkitResult<()> {
        self.output.write_all(b"stub-flac")?;
        Ok(())
    }
}

#[test]
fn resource_profile_exposes_platform_audio_safety_limits() {
    let desktop = PlatformResourceProfile::desktop();
    assert_eq!(desktop.audio_safety_limits(), AudioSafetyLimits::desktop());

    let mobile = PlatformResourceProfile::mobile();
    assert_eq!(mobile.audio_safety_limits(), AudioSafetyLimits::mobile());

    let custom_limits = AudioSafetyLimits {
        max_sample_rate_hz: 48_000,
        max_channels: 2,
        max_duration_secs: 60,
        max_chunk_frames: 2_048,
    };
    let custom =
        PlatformResourceProfile::custom(2, 32 * 1024).with_audio_safety_limits(custom_limits);
    assert_eq!(custom.audio_safety_limits(), custom_limits);
}

#[test]
fn inspect_local_audio_paths_probes_metadata_and_flags_silent_video() {
    let work = TestDir::new("inspect-audio");

    let renamed_wav = work.path().join("disguised.bin");
    fs::write(&renamed_wav, build_wav_sine_bytes(48_000, 2, 48_000, 440.0)).expect("write wav");

    let mp4_with_audio = work.path().join("clip.mp4");
    fs::write(&mp4_with_audio, build_mp4_video_with_aac_bytes(44_100, 2, 22_050))
        .expect("write mp4");

    let silent_mp4 = work.path().join("silent.mp4");
    fs::write(&silent_mp4, build_silent_video_mp4_bytes()).expect("write silent mp4");

    let text_file = work.path().join("notes.txt");
    fs::write(&text_file, b"plain text, not audio").expect("write txt");

    let folder = work.path().join("folder");
    fs::create_dir_all(&folder).expect("create dir");

    let missing = work.path().join("missing.wav");

    let results = inspect_local_audio_paths(&[
        renamed_wav.to_string_lossy().into_owned(),
        mp4_with_audio.to_string_lossy().into_owned(),
        silent_mp4.to_string_lossy().into_owned(),
        text_file.to_string_lossy().into_owned(),
        folder.to_string_lossy().into_owned(),
        missing.to_string_lossy().into_owned(),
    ]);
    assert_eq!(results.len(), 6);

    assert!(results[0].supported);
    assert_eq!(results[0].detected_format, Some(AudioFormat::Wav));
    assert_eq!(results[0].source_role, Some(FormatRole::TwoWay));
    assert_eq!(results[0].default_target, Some(AudioFormat::Flac));
    assert_eq!(results[0].duration_ms, Some(1_000));
    assert_eq!(results[0].sample_rate_hz, Some(48_000));
    assert_eq!(results[0].channels, Some(2));
    assert_eq!(results[0].bitrate_kbps, Some(1_536));
    assert!(!results[0].is_directory);
    assert_eq!(results[0].error, None);

    assert!(results[1].supported);
    assert_eq!(results[1].detected_format, Some(AudioFormat::Mp4));
    assert_eq!(results[1].source_role, Some(FormatRole::InputOnly));
    assert_eq!(results[1].default_target, Some(AudioFormat::Mp3));
    assert_eq!(results[1].sample_rate_hz, Some(44_100));
    assert_eq!(results[1].channels, Some(2));
    assert!(results[1].duration_ms.is_some());
    assert_eq!(results[1].error, None);

    assert!(!results[2].supported);
    assert_eq!(results[2].detected_format, Some(AudioFormat::Mp4));
    assert_eq!(results[2].source_role, Some(FormatRole::InputOnly));
    assert_eq!(results[2].duration_ms, None);
    assert_eq!(results[2].sample_rate_hz, None);
    assert_eq!(results[2].channels, None);
    assert!(
        results[2]
            .error
            .as_deref()
            .is_some_and(|msg| msg.to_ascii_lowercase().contains("no audio track")),
        "expected no-audio-track message, got {:?}",
        results[2].error
    );

    assert!(!results[3].supported);
    assert!(!results[3].is_directory);
    assert_eq!(results[3].detected_format, None);
    assert!(results[3].error.is_some());

    assert!(!results[4].supported);
    assert!(results[4].is_directory);
    assert_eq!(results[4].size_bytes, None);
    assert!(results[4].error.is_some());

    assert!(!results[5].supported);
    assert!(!results[5].is_directory);
    assert_eq!(results[5].size_bytes, None);
    assert!(results[5].error.is_some());
}

#[test]
fn scheduler_runs_mixed_document_image_and_audio_batches_with_collision_safety() {
    let work = TestDir::new("mixed-3-domain");
    let staging_root = work.path().join("staging");
    let output_dir = work.path().join("out");
    fs::create_dir_all(&staging_root).expect("create staging");
    fs::create_dir_all(&output_dir).expect("create out");

    let md_path = work.path().join("notes.md");
    let md_bytes = b"# Three-Domain Queue\n\nDocuments, images, and audio share workers.\n";
    fs::write(&md_path, md_bytes).expect("write md");

    let png_path = work.path().join("banner.png");
    let png_bytes = build_png_bytes(48, 32);
    fs::write(&png_path, &png_bytes).expect("write png");

    let rec_mp4_path = work.path().join("recording.mp4");
    let rec_mp4_bytes = build_mp4_video_with_aac_bytes(44_100, 2, 22_050);
    fs::write(&rec_mp4_path, &rec_mp4_bytes).expect("write recording.mp4");

    let rec_wav_path = work.path().join("recording.wav");
    let rec_wav_bytes = build_wav_sine_bytes(44_100, 2, 22_050, 440.0);
    fs::write(&rec_wav_path, &rec_wav_bytes).expect("write recording.wav");

    let auto_wav_path = work.path().join("clip.bin");
    let auto_wav_bytes = build_wav_sine_bytes(48_000, 1, 24_000, 880.0);
    fs::write(&auto_wav_path, &auto_wav_bytes).expect("write clip.bin");

    let scheduler = JobScheduler::with_all_registries(
        Arc::new(ConverterRegistry::with_builtin_engines()),
        Arc::new(ImageConverterRegistry::with_builtin_engines()),
        Arc::new(AudioConverterRegistry::with_builtin_engines()),
        PlatformResourceProfile::custom(4, 64 * 1024),
        staging_root.clone(),
    );

    let (events, doc_cb) = make_event_collector();
    let img_cb = {
        let writer = Arc::clone(&events);
        move |event: JobProgressEvent| {
            let (lock, condvar) = &*writer;
            let mut guard = lock.lock().expect("lock events");
            guard.push(event);
            condvar.notify_all();
        }
    };
    let aud_cb = {
        let writer = Arc::clone(&events);
        move |event: JobProgressEvent| {
            let (lock, condvar) = &*writer;
            let mut guard = lock.lock().expect("lock events");
            guard.push(event);
            condvar.notify_all();
        }
    };

    let doc_ids = scheduler.submit_batch(
        vec![build_request(
            "doc-md-txt",
            &md_path,
            Some(DocFormat::Md),
            DocFormat::Txt,
            Some(&output_dir),
        )],
        doc_cb,
    );
    let img_ids = scheduler.submit_image_batch(
        vec![build_image_request(
            "img-png-webp",
            &png_path,
            Some(ImageFormat::Png),
            ImageFormat::Webp,
            Some(&output_dir),
            ImageConversionOptions::default(),
        )],
        img_cb,
    );
    let aud_ids = scheduler.submit_audio_batch(
        vec![
            build_audio_request(
                "aud-rec-mp4",
                &rec_mp4_path,
                Some(AudioFormat::Mp4),
                AudioFormat::Mp3,
                Some(&output_dir),
                AudioConversionOptions::default(),
            ),
            build_audio_request(
                "aud-rec-wav",
                &rec_wav_path,
                Some(AudioFormat::Wav),
                AudioFormat::Mp3,
                Some(&output_dir),
                AudioConversionOptions::default(),
            ),
            build_audio_request(
                "aud-auto-flac",
                &auto_wav_path,
                None,
                AudioFormat::Flac,
                Some(&output_dir),
                AudioConversionOptions::default(),
            ),
        ],
        aud_cb,
    );

    assert_eq!(doc_ids.len(), 1);
    assert_eq!(img_ids.len(), 1);
    assert_eq!(aud_ids.len(), 3);

    let captured = wait_for_terminal_events(&events, 5, Duration::from_secs(30));
    assert_eq!(scheduler.active_job_count(), 0);

    for job_id in doc_ids.iter().chain(img_ids.iter()).chain(aud_ids.iter()) {
        assert!(
            captured
                .iter()
                .any(|e| matches!(e, JobProgressEvent::Queued { job_id: id } if id == job_id)),
            "missing Queued for {job_id}"
        );
        assert!(
            captured
                .iter()
                .any(|e| matches!(e, JobProgressEvent::Running { job_id: id, .. } if id == job_id)),
            "missing Running for {job_id}"
        );
        let (output_path, output_size) = captured
            .iter()
            .find_map(|e| match e {
                JobProgressEvent::Completed {
                    job_id: id,
                    output_path,
                    output_size,
                } if id == job_id => Some((output_path, *output_size)),
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing Completed for {job_id}: {captured:?}"));
        assert!(output_path.exists());
        assert_eq!(fs::metadata(output_path).expect("meta").len(), output_size);
        assert!(output_size > 0);
    }

    let mut recording_outputs: Vec<PathBuf> = captured
        .iter()
        .filter_map(|e| match e {
            JobProgressEvent::Completed {
                job_id,
                output_path,
                ..
            } if job_id == "aud-rec-mp4" || job_id == "aud-rec-wav" => Some(output_path.clone()),
            _ => None,
        })
        .collect();
    recording_outputs.sort();
    assert_eq!(
        recording_outputs,
        vec![
            output_dir.join("recording (1).mp3"),
            output_dir.join("recording.mp3"),
        ]
    );
    for path in &recording_outputs {
        let bytes = fs::read(path).expect("read mp3 output");
        assert_eq!(
            detect_audio_format_from_bytes(&bytes, path.file_name().and_then(|s| s.to_str())),
            Some(AudioFormat::Mp3)
        );
    }

    let flac_output = captured
        .iter()
        .find_map(|e| match e {
            JobProgressEvent::Completed {
                job_id,
                output_path,
                ..
            } if job_id == "aud-auto-flac" => Some(output_path.clone()),
            _ => None,
        })
        .expect("aud-auto-flac output");
    let flac_bytes = fs::read(&flac_output).expect("read flac output");
    assert_eq!(
        detect_audio_format_from_bytes(&flac_bytes, flac_output.file_name().and_then(|s| s.to_str())),
        Some(AudioFormat::Flac)
    );

    // Confirm input files remain completely untouched.
    assert_eq!(fs::read(&md_path).expect("read md"), md_bytes);
    assert_eq!(fs::read(&png_path).expect("read png"), png_bytes);
    assert_eq!(fs::read(&rec_mp4_path).expect("read recording.mp4"), rec_mp4_bytes);
    assert_eq!(fs::read(&rec_wav_path).expect("read recording.wav"), rec_wav_bytes);
    assert_eq!(fs::read(&auto_wav_path).expect("read clip.bin"), auto_wav_bytes);

    let leftover_tmps = fs::read_dir(&output_dir)
        .expect("read out dir")
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .count();
    assert_eq!(leftover_tmps, 0);
    assert_eq!(fs::read_dir(&staging_root).expect("read staging").count(), 0);
}

#[test]
fn scheduler_cancel_jobs_cancels_audio_without_disrupting_document_or_image_jobs() {
    let work = TestDir::new("scoped-cancel-3-domain");
    let staging_root = work.path().join("staging");
    let output_dir = work.path().join("out");
    fs::create_dir_all(&staging_root).expect("create staging");
    fs::create_dir_all(&output_dir).expect("create out");

    let doc_input_1 = work.path().join("d1.txt");
    let doc_input_2 = work.path().join("d2.txt");
    fs::write(&doc_input_1, b"doc one").expect("write d1");
    fs::write(&doc_input_2, b"doc two").expect("write d2");

    let img_input_1 = work.path().join("i1.png");
    let img_input_2 = work.path().join("i2.png");
    fs::write(&img_input_1, b"img one").expect("write i1");
    fs::write(&img_input_2, b"img two").expect("write i2");

    let aud_input_1 = work.path().join("a1.wav");
    let aud_input_2 = work.path().join("a2.wav");
    fs::write(&aud_input_1, b"aud one").expect("write a1");
    fs::write(&aud_input_2, b"aud two").expect("write a2");

    let doc_started = Arc::new((Mutex::new(0usize), Condvar::new()));
    let img_started = Arc::new((Mutex::new(0usize), Condvar::new()));
    let aud_started = Arc::new((Mutex::new(0usize), Condvar::new()));
    let doc_gate = Arc::new((Mutex::new(false), Condvar::new()));
    let img_gate = Arc::new((Mutex::new(false), Condvar::new()));

    let mut doc_registry = ConverterRegistry::new();
    doc_registry.register_reader(Arc::new(GatedDocumentReader {
        started: Arc::clone(&doc_started),
        gate: Arc::clone(&doc_gate),
    }));
    doc_registry
        .register_writer(Arc::new(SimpleMdWriter))
        .expect("register md writer");

    let mut img_registry = ImageConverterRegistry::new();
    img_registry.register_reader(Arc::new(GatedImageReader {
        started: Arc::clone(&img_started),
        gate: Arc::clone(&img_gate),
    }));
    img_registry
        .register_writer(Arc::new(SimpleWebpStubWriter))
        .expect("register webp stub writer");

    let mut aud_registry = AudioConverterRegistry::new();
    aud_registry.register_decoder(Arc::new(SlowCancellableAudioDecoder {
        started: Arc::clone(&aud_started),
    }));
    aud_registry
        .register_encoder(Arc::new(SimpleFlacStubEncoder))
        .expect("register flac stub encoder");

    let scheduler = JobScheduler::with_all_registries(
        Arc::new(doc_registry),
        Arc::new(img_registry),
        Arc::new(aud_registry),
        PlatformResourceProfile::custom(3, 16 * 1024),
        staging_root.clone(),
    );

    let (events, doc_cb) = make_event_collector();
    let make_cb = || {
        let writer = Arc::clone(&events);
        move |event: JobProgressEvent| {
            let (lock, condvar) = &*writer;
            let mut guard = lock.lock().expect("lock events");
            guard.push(event);
            condvar.notify_all();
        }
    };

    scheduler.submit_batch(
        vec![build_request(
            "doc-1",
            &doc_input_1,
            Some(DocFormat::Txt),
            DocFormat::Md,
            Some(&output_dir),
        )],
        doc_cb,
    );
    scheduler.submit_image_batch(
        vec![build_image_request(
            "img-1",
            &img_input_1,
            Some(ImageFormat::Png),
            ImageFormat::Webp,
            Some(&output_dir),
            ImageConversionOptions::default(),
        )],
        make_cb(),
    );
    scheduler.submit_audio_batch(
        vec![build_audio_request(
            "aud-1",
            &aud_input_1,
            Some(AudioFormat::Wav),
            AudioFormat::Flac,
            Some(&output_dir),
            AudioConversionOptions::default(),
        )],
        make_cb(),
    );

    // Wait until all 3 worker threads have picked up doc-1, img-1, and aud-1.
    for (label, started) in [
        ("doc", &doc_started),
        ("img", &img_started),
        ("aud", &aud_started),
    ] {
        let (lock, condvar) = &**started;
        let mut count = lock.lock().expect("lock started");
        while *count < 1 {
            let (next, _) = condvar
                .wait_timeout(count, Duration::from_secs(5))
                .unwrap_or_else(|_| panic!("wait {label} start"));
            count = next;
        }
    }

    scheduler.submit_batch(
        vec![build_request(
            "doc-2",
            &doc_input_2,
            Some(DocFormat::Txt),
            DocFormat::Md,
            Some(&output_dir),
        )],
        make_cb(),
    );
    scheduler.submit_image_batch(
        vec![build_image_request(
            "img-2",
            &img_input_2,
            Some(ImageFormat::Png),
            ImageFormat::Webp,
            Some(&output_dir),
            ImageConversionOptions::default(),
        )],
        make_cb(),
    );
    scheduler.submit_audio_batch(
        vec![build_audio_request(
            "aud-2",
            &aud_input_2,
            Some(AudioFormat::Wav),
            AudioFormat::Flac,
            Some(&output_dir),
            AudioConversionOptions::default(),
        )],
        make_cb(),
    );

    let canceled = scheduler.cancel_jobs(&[
        "aud-1".to_string(),
        "aud-2".to_string(),
        "aud-2".to_string(),
        "missing".to_string(),
    ]);
    assert_eq!(canceled, 2);

    // Release document and image gates so all non-audio jobs complete uninterrupted.
    for gate in [&doc_gate, &img_gate] {
        let (lock, condvar) = &**gate;
        *lock.lock().expect("lock gate") = true;
        condvar.notify_all();
    }

    let captured = wait_for_terminal_events(&events, 6, Duration::from_secs(10));
    assert_eq!(scheduler.active_job_count(), 0);

    for aud_id in ["aud-1", "aud-2"] {
        assert!(
            captured
                .iter()
                .any(|e| matches!(e, JobProgressEvent::Canceled { job_id } if job_id == aud_id)),
            "expected {aud_id} canceled: {captured:?}"
        );
    }
    for ok_id in ["doc-1", "doc-2", "img-1", "img-2"] {
        let output_path = captured
            .iter()
            .find_map(|e| match e {
                JobProgressEvent::Completed {
                    job_id,
                    output_path,
                    ..
                } if job_id == ok_id => Some(output_path),
                _ => None,
            })
            .unwrap_or_else(|| panic!("expected {ok_id} completed: {captured:?}"));
        assert!(output_path.exists());
    }

    assert!(!output_dir.join("a1.flac").exists());
    assert!(!output_dir.join("a2.flac").exists());
    assert_eq!(fs::read_dir(&staging_root).expect("read staging").count(), 0);
}

#[test]
fn scheduler_classifies_audio_errors_and_enforces_profile_safety_limits() {
    let work = TestDir::new("audio-errors");
    let staging_root = work.path().join("staging");
    let output_dir = work.path().join("out");
    fs::create_dir_all(&staging_root).expect("create staging");
    fs::create_dir_all(&output_dir).expect("create out");

    let short_wav = work.path().join("short.wav");
    fs::write(&short_wav, build_wav_sine_bytes(16_000, 1, 8_000, 440.0)).expect("write short wav");

    let long_wav = work.path().join("long.wav");
    fs::write(&long_wav, build_wav_sine_bytes(16_000, 1, 48_000, 440.0)).expect("write long wav");

    let silent_mp4 = work.path().join("silent.mp4");
    fs::write(&silent_mp4, build_silent_video_mp4_bytes()).expect("write silent mp4");

    let corrupt_wav = work.path().join("corrupt.wav");
    fs::write(&corrupt_wav, b"RIFF\x24\x00\x00\x00WAVEfmt \x10\x00\x00\x00")
        .expect("write corrupt wav");

    let unknown_txt = work.path().join("unknown.txt");
    fs::write(&unknown_txt, b"definitely not audio").expect("write unknown txt");

    let tight_limits = AudioSafetyLimits {
        max_sample_rate_hz: 48_000,
        max_channels: 2,
        max_duration_secs: 1,
        max_chunk_frames: 4_096,
    };
    let profile = PlatformResourceProfile::custom(2, 64 * 1024)
        .with_audio_safety_limits(tight_limits);
    let scheduler = JobScheduler::with_all_registries(
        Arc::new(ConverterRegistry::with_builtin_engines()),
        Arc::new(ImageConverterRegistry::with_builtin_engines()),
        Arc::new(AudioConverterRegistry::with_builtin_engines()),
        profile,
        staging_root.clone(),
    );

    let (events, callback) = make_event_collector();
    scheduler.submit_audio_batch(
        vec![
            build_audio_request(
                "ok-short",
                &short_wav,
                Some(AudioFormat::Wav),
                AudioFormat::Flac,
                Some(&output_dir),
                AudioConversionOptions::default(),
            ),
            build_audio_request(
                "err-duration",
                &long_wav,
                Some(AudioFormat::Wav),
                AudioFormat::Flac,
                Some(&output_dir),
                AudioConversionOptions::default(),
            ),
            build_audio_request(
                "err-silent",
                &silent_mp4,
                Some(AudioFormat::Mp4),
                AudioFormat::Mp3,
                Some(&output_dir),
                AudioConversionOptions::default(),
            ),
            build_audio_request(
                "err-malformed",
                &corrupt_wav,
                Some(AudioFormat::Wav),
                AudioFormat::Flac,
                Some(&output_dir),
                AudioConversionOptions::default(),
            ),
            build_audio_request(
                "err-unknown",
                &unknown_txt,
                None,
                AudioFormat::Mp3,
                Some(&output_dir),
                AudioConversionOptions::default(),
            ),
            build_audio_request(
                "err-mp4-target",
                &short_wav,
                Some(AudioFormat::Wav),
                AudioFormat::Mp4,
                Some(&output_dir),
                AudioConversionOptions::default(),
            ),
        ],
        callback,
    );

    let captured = wait_for_terminal_events(&events, 6, Duration::from_secs(15));
    assert!(captured.iter().any(|e| matches!(
        e,
        JobProgressEvent::Completed { job_id, output_size, .. }
            if job_id == "ok-short" && *output_size > 0
    )));
    assert!(captured.iter().any(|e| matches!(
        e,
        JobProgressEvent::Failed { job_id, error_code, .. }
            if job_id == "err-duration" && *error_code == JobErrorCode::AudioDurationTooLong
    )));
    assert!(captured.iter().any(|e| matches!(
        e,
        JobProgressEvent::Failed { job_id, error_code, message }
            if job_id == "err-silent"
                && *error_code == JobErrorCode::NoAudioTrack
                && message.to_ascii_lowercase().contains("no audio track")
    )));
    assert!(captured.iter().any(|e| matches!(
        e,
        JobProgressEvent::Failed { job_id, error_code, .. }
            if job_id == "err-malformed" && *error_code == JobErrorCode::MalformedAudio
    )));
    assert!(captured.iter().any(|e| matches!(
        e,
        JobProgressEvent::Failed { job_id, error_code, .. }
            if job_id == "err-unknown" && *error_code == JobErrorCode::UnsupportedFormat
    )));
    assert!(captured.iter().any(|e| matches!(
        e,
        JobProgressEvent::Failed { job_id, error_code, .. }
            if job_id == "err-mp4-target" && *error_code == JobErrorCode::UnsupportedConversion
    )));

    let (codec_code, codec_msg) = classify_error(&ToolkitError::UnsupportedAudioCodec {
        format: AudioFormat::Mp4,
        codec: "AC-3".to_string(),
    });
    assert_eq!(codec_code, JobErrorCode::UnsupportedAudioCodec);
    assert!(codec_msg.contains("AC-3"));
    assert!(codec_msg.contains("MP4"));

    let (size_code, size_msg) = classify_error(&ToolkitError::AudioOutputTooLarge {
        format: AudioFormat::Wav,
        max_bytes: 4 * 1024 * 1024 * 1024,
    });
    assert_eq!(size_code, JobErrorCode::AudioOutputTooLarge);
    assert!(size_msg.contains("4 GiB"));
    assert!(size_msg.contains("WAV"));

    let (dur_code, dur_msg) = classify_error(&ToolkitError::AudioDurationTooLong {
        duration_secs: 50_000,
        max_duration_secs: 43_200,
    });
    assert_eq!(dur_code, JobErrorCode::AudioDurationTooLong);
    assert!(dur_msg.contains("12 hours"));

    assert_eq!(fs::read_dir(&staging_root).expect("read staging").count(), 0);
}

// ---------------------------------------------------------------------------
// Iteration 4 Phase 6: Unified 4-Domain (Doc + Image + Audio + Video) Tests
// ---------------------------------------------------------------------------

fn build_animated_gif_bytes(width: u16, height: u16, frame_count: usize, delay_cs: u16) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut encoder = gif::Encoder::new(&mut out, width, height, &[]).expect("create gif encoder");
        encoder
            .set_repeat(gif::Repeat::Infinite)
            .expect("set gif repeat");
        for i in 0..frame_count {
            let mut rgba = vec![0u8; (width as usize) * (height as usize) * 4];
            let r = ((i * 80) % 255) as u8;
            let g = ((255usize.saturating_sub(i * 60)) % 255) as u8;
            let b = 140u8;
            for px in rgba.as_chunks_mut::<4>().0 {
                px[0] = r;
                px[1] = g;
                px[2] = b;
                px[3] = 255;
            }
            let mut frame = gif::Frame::from_rgba(width, height, &mut rgba);
            frame.delay = delay_cs;
            encoder.write_frame(&frame).expect("write gif frame");
        }
    }
    out
}

fn build_audio_only_webm_bytes() -> Vec<u8> {
    // EBML Header (DocType = "webm") + Segment -> Tracks -> TrackEntry (TrackType=2, A_OPUS)
    let mut out = Vec::new();
    out.extend_from_slice(&[0x1A, 0x45, 0xDF, 0xA3, 0x87]);
    out.extend_from_slice(&[0x42, 0x82, 0x84]);
    out.extend_from_slice(b"webm");

    let mut track_entry = Vec::new();
    track_entry.extend_from_slice(&[0xD7, 0x81, 0x01]); // TrackNumber = 1
    track_entry.extend_from_slice(&[0x83, 0x81, 0x02]); // TrackType = 2 (audio)
    track_entry.extend_from_slice(&[0x86, 0x86]); // CodecID len 6
    track_entry.extend_from_slice(b"A_OPUS");

    let mut tracks = Vec::new();
    tracks.push(0xAE);
    tracks.push(0x80 | (track_entry.len() as u8));
    tracks.extend_from_slice(&track_entry);

    let seg_payload_len = 4 + 1 + tracks.len();
    out.extend_from_slice(&[0x18, 0x53, 0x80, 0x67, 0x80 | (seg_payload_len as u8)]);
    out.extend_from_slice(&[0x16, 0x54, 0xAE, 0x6B, 0x80 | (tracks.len() as u8)]);
    out.extend_from_slice(&tracks);
    out
}

fn build_audio_only_m4a_bytes() -> Vec<u8> {
    let wav = build_wav_sine_bytes(44_100, 1, 8_820, 440.0);
    let staging = TempJobDir::new("phase6-m4a-fixture").expect("create m4a staging");
    let options = AudioConversionOptions::default();
    let limits = AudioSafetyLimits::desktop();
    let cancel = toolkit_core::engines::CancellationToken::new();
    let ctx = AudioConversionContext {
        options: &options,
        limits: &limits,
        cancel: &cancel,
        staging_dir: &staging,
    };
    let mut out = Vec::new();
    AudioConverterRegistry::with_builtin_engines()
        .convert(
            AudioFormat::Wav,
            AudioFormat::M4a,
            Box::new(Cursor::new(wav)),
            &mut out,
            &ctx,
        )
        .expect("encode m4a fixture");
    out
}

fn build_audio_only_mp4_bytes(m4a_bytes: &[u8]) -> Vec<u8> {
    let mut out = m4a_bytes.to_vec();
    let ftyp_end = if out.len() >= 8 {
        (u32::from_be_bytes([out[0], out[1], out[2], out[3]]) as usize).min(out.len())
    } else {
        out.len()
    };
    let mut idx = 8;
    while idx + 4 <= ftyp_end {
        if &out[idx..idx + 4] == b"M4A " {
            out[idx..idx + 4].copy_from_slice(b"isom");
        }
        idx += 4;
    }
    out
}

fn build_video_fixture_from_gif(
    gif_bytes: &[u8],
    target: VideoFormat,
    registry: &VideoConverterRegistry,
) -> Vec<u8> {
    let staging = TempJobDir::new("phase6-video-fixture").expect("create video fixture staging");
    let options = VideoConversionOptions::default();
    let limits = VideoSafetyLimits::desktop();
    let cancel = toolkit_core::engines::CancellationToken::new();
    let ctx = VideoConversionContext {
        options: &options,
        limits: &limits,
        cancel: &cancel,
        staging_dir: &staging,
    };
    let mut out = Vec::new();
    registry
        .convert(
            VideoFormat::Gif,
            target,
            Box::new(Cursor::new(gif_bytes.to_vec())),
            &mut out,
            &ctx,
        )
        .expect("convert gif fixture to video container");
    out
}

fn build_video_request(
    job_id: &str,
    source_path: &Path,
    source_format: Option<VideoFormat>,
    target_format: VideoFormat,
    output_dir: Option<&Path>,
    options: VideoConversionOptions,
) -> VideoJobRequest {
    VideoJobRequest {
        job_id: job_id.to_string(),
        input: InputSource::from_path(source_path),
        source_format,
        target_format,
        output_dir: output_dir.map(Path::to_path_buf),
        options,
    }
}

struct GatedAudioDecoder {
    started: Arc<(Mutex<usize>, Condvar)>,
    gate: Arc<(Mutex<bool>, Condvar)>,
}

impl AudioDecoder for GatedAudioDecoder {
    fn format(&self) -> AudioFormat {
        AudioFormat::Wav
    }

    fn open(
        &self,
        _input: Box<dyn AudioMediaSource>,
        ctx: &AudioConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn AudioDecodeStream>> {
        {
            let (lock, condvar) = &*self.started;
            let mut count = lock.lock().expect("lock audio gate started");
            *count += 1;
            condvar.notify_all();
        }
        {
            let (lock, condvar) = &*self.gate;
            let mut open = lock.lock().expect("lock audio gate");
            while !*open {
                ctx.cancel.check()?;
                let (next, _) = condvar
                    .wait_timeout(open, Duration::from_millis(25))
                    .expect("wait audio gate");
                open = next;
            }
        }
        Ok(Box::new(StubAudioDecodeStream {
            info: AudioStreamInfo {
                source_format: AudioFormat::Wav,
                sample_rate_hz: 44_100,
                channels: 2,
                total_frames: Some(256),
                bits_per_sample: Some(16),
            },
            tags: AudioTags::default(),
            emitted: false,
        }))
    }
}

struct TrackingGatedVideoEngine {
    started: Arc<(Mutex<usize>, Condvar)>,
    current_active: Arc<Mutex<usize>>,
    peak_active: Arc<Mutex<usize>>,
    gate: Arc<(Mutex<bool>, Condvar)>,
}

struct ActiveCounterGuard {
    current_active: Arc<Mutex<usize>>,
}

impl Drop for ActiveCounterGuard {
    fn drop(&mut self) {
        if let Ok(mut cur) = self.current_active.lock() {
            *cur = cur.saturating_sub(1);
        }
    }
}

impl DirectVideoEngine for TrackingGatedVideoEngine {
    fn name(&self) -> &str {
        "tracking-gated-video"
    }

    fn tier(&self) -> EngineTier {
        EngineTier::Embedded
    }

    fn supports(&self, source: VideoFormat, target: VideoFormat) -> bool {
        source == VideoFormat::Mp4 && target == VideoFormat::Webm
    }

    fn convert(
        &self,
        _source: VideoFormat,
        _target: VideoFormat,
        _input: Box<dyn VideoMediaSource>,
        output: &mut dyn Write,
        ctx: &VideoConversionContext<'_>,
        on_progress: &mut dyn FnMut(u8, &str),
    ) -> ToolkitResult<()> {
        {
            let mut cur = self.current_active.lock().expect("lock current video");
            *cur += 1;
            let mut peak = self.peak_active.lock().expect("lock peak video");
            if *cur > *peak {
                *peak = *cur;
            }
        }
        let _guard = ActiveCounterGuard {
            current_active: Arc::clone(&self.current_active),
        };
        {
            let (lock, condvar) = &*self.started;
            let mut count = lock.lock().expect("lock video started");
            *count += 1;
            condvar.notify_all();
        }
        on_progress(25, "Transcoding video…");
        {
            let (lock, condvar) = &*self.gate;
            let mut open = lock.lock().expect("lock video gate");
            while !*open {
                ctx.cancel.check()?;
                let (next, _) = condvar
                    .wait_timeout(open, Duration::from_millis(25))
                    .expect("wait video gate");
                open = next;
            }
        }
        output.write_all(b"stub-webm")?;
        on_progress(95, "Finalizing output…");
        Ok(())
    }
}

struct SlowCancellableVideoEngine {
    started: Arc<(Mutex<usize>, Condvar)>,
}

impl DirectVideoEngine for SlowCancellableVideoEngine {
    fn name(&self) -> &str {
        "slow-cancellable-video"
    }

    fn tier(&self) -> EngineTier {
        EngineTier::Embedded
    }

    fn supports(&self, source: VideoFormat, target: VideoFormat) -> bool {
        source == VideoFormat::Mp4 && target == VideoFormat::Webm
    }

    fn convert(
        &self,
        _source: VideoFormat,
        _target: VideoFormat,
        _input: Box<dyn VideoMediaSource>,
        output: &mut dyn Write,
        ctx: &VideoConversionContext<'_>,
        on_progress: &mut dyn FnMut(u8, &str),
    ) -> ToolkitResult<()> {
        {
            let (lock, condvar) = &*self.started;
            let mut count = lock.lock().expect("lock slow video started");
            *count += 1;
            condvar.notify_all();
        }
        fs::write(ctx.staging_dir.file_path("partial-vid.work"), b"working")?;
        on_progress(30, "Encoding video…");
        for _ in 0..400 {
            ctx.cancel.check()?;
            std::thread::sleep(Duration::from_millis(10));
        }
        output.write_all(b"stub-webm")?;
        Ok(())
    }
}

struct FastPassThroughDocReader;

impl DocumentReader for FastPassThroughDocReader {
    fn format(&self) -> DocFormat {
        DocFormat::Txt
    }

    fn read(
        &self,
        input: &mut dyn ReadSeek,
        _ctx: &ConversionContext<'_>,
    ) -> ToolkitResult<DocumentIR> {
        let mut text = String::new();
        input.read_to_string(&mut text)?;
        Ok(DocumentIR {
            meta: DocumentMeta::default(),
            blocks: vec![Block::Paragraph(vec![Inline::plain(text)])],
        })
    }
}

struct FastStubImageReader;

impl ImageReader for FastStubImageReader {
    fn format(&self) -> ImageFormat {
        ImageFormat::Png
    }

    fn read(
        &self,
        _input: &mut dyn ReadSeek,
        _ctx: &ImageConversionContext<'_>,
    ) -> ToolkitResult<DecodedImage> {
        Ok(DecodedImage::new(
            image::DynamicImage::new_rgba8(2, 2),
            ImageFormat::Png,
        ))
    }
}

struct FastStubAudioDecoder;

impl AudioDecoder for FastStubAudioDecoder {
    fn format(&self) -> AudioFormat {
        AudioFormat::Wav
    }

    fn open(
        &self,
        _input: Box<dyn AudioMediaSource>,
        _ctx: &AudioConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn AudioDecodeStream>> {
        Ok(Box::new(StubAudioDecodeStream {
            info: AudioStreamInfo {
                source_format: AudioFormat::Wav,
                sample_rate_hz: 44_100,
                channels: 2,
                total_frames: Some(256),
                bits_per_sample: Some(16),
            },
            tags: AudioTags::default(),
            emitted: false,
        }))
    }
}

#[test]
fn resource_profile_exposes_platform_video_limits_and_concurrency_cap() {
    let desktop = PlatformResourceProfile::desktop();
    assert_eq!(desktop.video_safety_limits(), VideoSafetyLimits::desktop());
    assert!((1..=4).contains(&desktop.max_concurrent_video_jobs()));
    assert!(desktop.max_concurrent_video_jobs() <= desktop.max_concurrent_jobs());

    let mobile = PlatformResourceProfile::mobile();
    assert_eq!(mobile.video_safety_limits(), VideoSafetyLimits::mobile());
    assert_eq!(mobile.max_concurrent_video_jobs(), 1);

    let custom_limits = VideoSafetyLimits {
        max_dimension: 1280,
        max_pixels: 921_600,
        max_duration_secs: 120,
        max_gif_frames: 60,
        max_default_gif_width: 480,
    };
    let clamped_low = PlatformResourceProfile::custom(3, 32 * 1024)
        .with_video_safety_limits(custom_limits)
        .with_max_concurrent_video_jobs(0);
    assert_eq!(clamped_low.video_safety_limits(), custom_limits);
    assert_eq!(clamped_low.max_concurrent_video_jobs(), 1);

    let clamped_high =
        PlatformResourceProfile::custom(2, 32 * 1024).with_max_concurrent_video_jobs(99);
    assert_eq!(clamped_high.max_concurrent_video_jobs(), 2);

    let default_custom = PlatformResourceProfile::custom(8, 32 * 1024);
    assert_eq!(default_custom.max_concurrent_video_jobs(), 4);
}

#[test]
fn inspect_local_video_paths_probes_metadata_and_rejects_audio_only_containers() {
    let work = TestDir::new("inspect-video");

    let renamed_mp4 = work.path().join("disguised.bin");
    fs::write(&renamed_mp4, build_mp4_video_with_aac_bytes(44_100, 2, 22_050))
        .expect("write disguised mp4");

    let anim_gif = work.path().join("clip.gif");
    fs::write(&anim_gif, build_animated_gif_bytes(32, 24, 3, 10)).expect("write gif");

    let m4a_bytes = build_audio_only_m4a_bytes();
    let m4a_path = work.path().join("podcast.m4a");
    fs::write(&m4a_path, &m4a_bytes).expect("write m4a");

    let audio_only_mp4 = work.path().join("audio_only.mp4");
    fs::write(&audio_only_mp4, build_audio_only_mp4_bytes(&m4a_bytes))
        .expect("write audio-only mp4");

    let audio_only_webm = work.path().join("voice.webm");
    fs::write(&audio_only_webm, build_audio_only_webm_bytes()).expect("write audio-only webm");

    let text_file = work.path().join("notes.txt");
    fs::write(&text_file, b"Git commit notes, not a transport stream").expect("write txt");

    let folder = work.path().join("subdir");
    fs::create_dir_all(&folder).expect("create dir");

    let missing = work.path().join("missing.mp4");

    let results = inspect_local_video_paths(&[
        renamed_mp4.to_string_lossy().into_owned(),
        anim_gif.to_string_lossy().into_owned(),
        m4a_path.to_string_lossy().into_owned(),
        audio_only_mp4.to_string_lossy().into_owned(),
        audio_only_webm.to_string_lossy().into_owned(),
        text_file.to_string_lossy().into_owned(),
        folder.to_string_lossy().into_owned(),
        missing.to_string_lossy().into_owned(),
    ]);
    assert_eq!(results.len(), 8);

    // Renamed H.264 + AAC MP4
    assert!(results[0].supported);
    assert_eq!(results[0].detected_format, Some(VideoFormat::Mp4));
    assert_eq!(results[0].source_role, Some(FormatRole::TwoWay));
    assert_eq!(results[0].default_target, Some(VideoFormat::Webm));
    assert_eq!(results[0].width, Some(16));
    assert_eq!(results[0].height, Some(16));
    assert_eq!(results[0].duration_ms, Some(500));
    assert_eq!(results[0].fps, Some(30.0));
    assert_eq!(results[0].video_codec.as_deref(), Some("H.264"));
    assert_eq!(results[0].audio_codec.as_deref(), Some("AAC"));
    assert!(results[0].has_audio_track);
    assert_eq!(results[0].error, None);

    // Animated GIF
    assert!(results[1].supported);
    assert_eq!(results[1].detected_format, Some(VideoFormat::Gif));
    assert_eq!(results[1].default_target, Some(VideoFormat::Mp4));
    assert_eq!(results[1].width, Some(32));
    assert_eq!(results[1].height, Some(24));
    assert_eq!(results[1].frame_count, Some(3));
    assert_eq!(results[1].duration_ms, Some(300));
    assert_eq!(results[1].fps, Some(10.0));
    assert!(!results[1].has_audio_track);
    assert_eq!(results[1].error, None);

    // Audio-only M4A, audio-only MP4, and audio-only WEBM all return actionable hint
    for idx in [2usize, 3, 4] {
        assert!(!results[idx].supported, "expected index {idx} rejected");
        assert!(results[idx].has_audio_track, "expected has_audio_track for index {idx}");
        let msg = results[idx].error.as_deref().unwrap_or("");
        assert!(
            msg.to_ascii_lowercase().contains("no video track") && msg.contains("Audio tab"),
            "unexpected error for index {idx}: {msg}"
        );
    }
    assert_eq!(results[4].detected_format, Some(VideoFormat::Webm));
    assert_eq!(results[4].audio_codec.as_deref(), Some("Opus"));

    // Plain text, folder, missing file
    assert!(!results[5].supported);
    assert!(!results[5].is_directory);
    assert_eq!(results[5].detected_format, None);
    assert!(!results[5].has_audio_track);
    assert!(results[5].error.is_some());

    assert!(!results[6].supported);
    assert!(results[6].is_directory);
    assert_eq!(results[6].size_bytes, None);
    assert!(results[6].error.is_some());

    assert!(!results[7].supported);
    assert!(!results[7].is_directory);
    assert_eq!(results[7].size_bytes, None);
    assert!(results[7].error.is_some());
}

#[test]
fn scheduler_runs_four_domain_batches_and_disambiguates_cross_tab_collisions() {
    let work = TestDir::new("mixed-4-domain");
    let staging_root = work.path().join("staging");
    let output_dir = work.path().join("out");
    fs::create_dir_all(&staging_root).expect("create staging");
    fs::create_dir_all(&output_dir).expect("create out");

    let video_registry = Arc::new(VideoConverterRegistry::with_builtin_engines());
    let gif_bytes = build_animated_gif_bytes(16, 16, 2, 10);
    let mp4_bytes = build_video_fixture_from_gif(&gif_bytes, VideoFormat::Mp4, &video_registry);
    let mkv_bytes = build_video_fixture_from_gif(&gif_bytes, VideoFormat::Mkv, &video_registry);
    let mov_bytes = build_video_fixture_from_gif(&gif_bytes, VideoFormat::Mov, &video_registry);

    let md_path = work.path().join("notes.md");
    let md_bytes = b"# Four-Domain Queue\n\nAll domains share one scheduler.\n";
    fs::write(&md_path, md_bytes).expect("write md");

    let png_path = work.path().join("clip.png");
    let png_bytes = build_png_bytes(16, 16);
    fs::write(&png_path, &png_bytes).expect("write png");

    let wav_path = work.path().join("tone.wav");
    let wav_bytes = build_wav_sine_bytes(44_100, 1, 8_820, 440.0);
    fs::write(&wav_path, &wav_bytes).expect("write wav");

    let clip_mp4_path = work.path().join("clip.mp4");
    fs::write(&clip_mp4_path, &mp4_bytes).expect("write clip.mp4");

    let demo_mkv_path = work.path().join("demo.mkv");
    fs::write(&demo_mkv_path, &mkv_bytes).expect("write demo.mkv");

    let demo_mov_path = work.path().join("demo.mov");
    fs::write(&demo_mov_path, &mov_bytes).expect("write demo.mov");

    let mystery_path = work.path().join("mystery.bin");
    fs::write(&mystery_path, &gif_bytes).expect("write mystery.bin");

    let scheduler = JobScheduler::with_domain_registries(
        Arc::new(ConverterRegistry::with_builtin_engines()),
        Arc::new(ImageConverterRegistry::with_builtin_engines()),
        Arc::new(AudioConverterRegistry::with_builtin_engines()),
        video_registry,
        PlatformResourceProfile::custom(4, 64 * 1024),
        staging_root.clone(),
    );

    let (events, doc_cb) = make_event_collector();
    let make_cb = || {
        let writer = Arc::clone(&events);
        move |event: JobProgressEvent| {
            let (lock, condvar) = &*writer;
            let mut guard = lock.lock().expect("lock events");
            guard.push(event);
            condvar.notify_all();
        }
    };

    let doc_ids = scheduler.submit_batch(
        vec![build_request(
            "doc-notes",
            &md_path,
            Some(DocFormat::Md),
            DocFormat::Txt,
            Some(&output_dir),
        )],
        doc_cb,
    );
    let img_ids = scheduler.submit_image_batch(
        vec![build_image_request(
            "img-clip-gif",
            &png_path,
            Some(ImageFormat::Png),
            ImageFormat::Gif,
            Some(&output_dir),
            ImageConversionOptions::default(),
        )],
        make_cb(),
    );
    let aud_ids = scheduler.submit_audio_batch(
        vec![build_audio_request(
            "aud-tone-flac",
            &wav_path,
            Some(AudioFormat::Wav),
            AudioFormat::Flac,
            Some(&output_dir),
            AudioConversionOptions::default(),
        )],
        make_cb(),
    );
    let vid_ids = scheduler.submit_video_batch(
        vec![
            build_video_request(
                "vid-clip-gif",
                &clip_mp4_path,
                Some(VideoFormat::Mp4),
                VideoFormat::Gif,
                Some(&output_dir),
                VideoConversionOptions::default(),
            ),
            build_video_request(
                "vid-demo-mkv",
                &demo_mkv_path,
                Some(VideoFormat::Mkv),
                VideoFormat::Mp4,
                Some(&output_dir),
                VideoConversionOptions::default(),
            ),
            build_video_request(
                "vid-demo-mov",
                &demo_mov_path,
                Some(VideoFormat::Mov),
                VideoFormat::Mp4,
                Some(&output_dir),
                VideoConversionOptions::default(),
            ),
            build_video_request(
                "vid-auto-mystery",
                &mystery_path,
                None,
                VideoFormat::Mp4,
                Some(&output_dir),
                VideoConversionOptions::default(),
            ),
        ],
        make_cb(),
    );

    let all_ids: Vec<&String> = doc_ids
        .iter()
        .chain(img_ids.iter())
        .chain(aud_ids.iter())
        .chain(vid_ids.iter())
        .collect();
    assert_eq!(all_ids.len(), 7);

    let captured = wait_for_terminal_events(&events, 7, Duration::from_secs(60));
    assert_eq!(scheduler.active_job_count(), 0);

    for job_id in &all_ids {
        let (output_path, output_size) = captured
            .iter()
            .find_map(|e| match e {
                JobProgressEvent::Completed {
                    job_id: id,
                    output_path,
                    output_size,
                } if id == *job_id => Some((output_path, *output_size)),
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing Completed for {job_id}: {captured:?}"));
        assert!(output_path.exists());
        assert_eq!(fs::metadata(output_path).expect("meta").len(), output_size);
        assert!(output_size > 0);
    }

    let mut demo_outputs: Vec<PathBuf> = captured
        .iter()
        .filter_map(|e| match e {
            JobProgressEvent::Completed {
                job_id,
                output_path,
                ..
            } if job_id == "vid-demo-mkv" || job_id == "vid-demo-mov" => Some(output_path.clone()),
            _ => None,
        })
        .collect();
    demo_outputs.sort();
    assert_eq!(
        demo_outputs,
        vec![output_dir.join("demo (1).mp4"), output_dir.join("demo.mp4")]
    );
    for path in &demo_outputs {
        let bytes = fs::read(path).expect("read demo mp4");
        assert_eq!(
            detect_video_format_from_bytes(&bytes, path.file_name().and_then(|s| s.to_str())),
            Some(VideoFormat::Mp4)
        );
    }

    // Cross-tab collision between Image (clip.png -> clip.gif) and Video (clip.mp4 -> clip.gif)
    let mut clip_gifs: Vec<PathBuf> = captured
        .iter()
        .filter_map(|e| match e {
            JobProgressEvent::Completed {
                job_id,
                output_path,
                ..
            } if job_id == "img-clip-gif" || job_id == "vid-clip-gif" => Some(output_path.clone()),
            _ => None,
        })
        .collect();
    clip_gifs.sort();
    assert_eq!(
        clip_gifs,
        vec![output_dir.join("clip (1).gif"), output_dir.join("clip.gif")]
    );

    let mystery_out = captured
        .iter()
        .find_map(|e| match e {
            JobProgressEvent::Completed {
                job_id,
                output_path,
                ..
            } if job_id == "vid-auto-mystery" => Some(output_path.clone()),
            _ => None,
        })
        .expect("mystery output");
    assert_eq!(mystery_out, output_dir.join("mystery.mp4"));
    let mystery_bytes = fs::read(&mystery_out).expect("read mystery.mp4");
    assert_eq!(
        detect_video_format_from_bytes(&mystery_bytes, None),
        Some(VideoFormat::Mp4)
    );

    // Original inputs remain untouched.
    assert_eq!(fs::read(&md_path).expect("read md"), md_bytes);
    assert_eq!(fs::read(&png_path).expect("read png"), png_bytes);
    assert_eq!(fs::read(&wav_path).expect("read wav"), wav_bytes);
    assert_eq!(fs::read(&clip_mp4_path).expect("read clip.mp4"), mp4_bytes);
    assert_eq!(fs::read(&demo_mkv_path).expect("read demo.mkv"), mkv_bytes);
    assert_eq!(fs::read(&demo_mov_path).expect("read demo.mov"), mov_bytes);
    assert_eq!(fs::read(&mystery_path).expect("read mystery.bin"), gif_bytes);

    let leftover_tmps = fs::read_dir(&output_dir)
        .expect("read out dir")
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .count();
    assert_eq!(leftover_tmps, 0);
    assert_eq!(fs::read_dir(&staging_root).expect("read staging").count(), 0);
}

#[test]
fn scheduler_enforces_max_concurrent_video_jobs_while_running_non_video_jobs() {
    let work = TestDir::new("video-concurrency-cap");
    let staging_root = work.path().join("staging");
    let output_dir = work.path().join("out");
    fs::create_dir_all(&staging_root).expect("create staging");
    fs::create_dir_all(&output_dir).expect("create out");

    let doc_path = work.path().join("note.txt");
    let img_path = work.path().join("pic.png");
    let aud_path = work.path().join("snd.wav");
    let vid_1 = work.path().join("v1.mp4");
    let vid_2 = work.path().join("v2.mp4");
    let vid_3 = work.path().join("v3.mp4");
    for (p, b) in [
        (&doc_path, b"hello".as_slice()),
        (&img_path, b"png".as_slice()),
        (&aud_path, b"wav".as_slice()),
        (&vid_1, b"v1".as_slice()),
        (&vid_2, b"v2".as_slice()),
        (&vid_3, b"v3".as_slice()),
    ] {
        fs::write(p, b).expect("write fixture");
    }

    let video_started = Arc::new((Mutex::new(0usize), Condvar::new()));
    let current_active = Arc::new(Mutex::new(0usize));
    let peak_active = Arc::new(Mutex::new(0usize));
    let gate = Arc::new((Mutex::new(false), Condvar::new()));

    let mut doc_reg = ConverterRegistry::new();
    doc_reg.register_reader(Arc::new(FastPassThroughDocReader));
    doc_reg.register_writer(Arc::new(SimpleMdWriter)).expect("md writer");

    let mut img_reg = ImageConverterRegistry::new();
    img_reg.register_reader(Arc::new(FastStubImageReader));
    img_reg
        .register_writer(Arc::new(SimpleWebpStubWriter))
        .expect("webp writer");

    let mut aud_reg = AudioConverterRegistry::new();
    aud_reg.register_decoder(Arc::new(FastStubAudioDecoder));
    aud_reg
        .register_encoder(Arc::new(SimpleFlacStubEncoder))
        .expect("flac encoder");

    let mut vid_reg = VideoConverterRegistry::new();
    vid_reg.register_direct_engine(Arc::new(TrackingGatedVideoEngine {
        started: Arc::clone(&video_started),
        current_active: Arc::clone(&current_active),
        peak_active: Arc::clone(&peak_active),
        gate: Arc::clone(&gate),
    }));

    let profile =
        PlatformResourceProfile::custom(4, 16 * 1024).with_max_concurrent_video_jobs(1);
    let scheduler = JobScheduler::with_domain_registries(
        Arc::new(doc_reg),
        Arc::new(img_reg),
        Arc::new(aud_reg),
        Arc::new(vid_reg),
        profile,
        staging_root.clone(),
    );

    let (events, make_base_cb) = make_event_collector();
    let make_cb = || {
        let writer = Arc::clone(&events);
        move |event: JobProgressEvent| {
            let (lock, condvar) = &*writer;
            let mut guard = lock.lock().expect("lock events");
            guard.push(event);
            condvar.notify_all();
        }
    };

    // Submit 3 video jobs BEFORE any non-video jobs so throttling is proven under head-of-line blocking.
    scheduler.submit_video_batch(
        vec![
            build_video_request("vid-1", &vid_1, Some(VideoFormat::Mp4), VideoFormat::Webm, Some(&output_dir), VideoConversionOptions::default()),
            build_video_request("vid-2", &vid_2, Some(VideoFormat::Mp4), VideoFormat::Webm, Some(&output_dir), VideoConversionOptions::default()),
            build_video_request("vid-3", &vid_3, Some(VideoFormat::Mp4), VideoFormat::Webm, Some(&output_dir), VideoConversionOptions::default()),
        ],
        make_base_cb,
    );

    // Wait for the first video job to enter the engine, then confirm v2/v3 stay throttled.
    {
        let (lock, condvar) = &*video_started;
        let mut count = lock.lock().expect("lock video started");
        while *count < 1 {
            let (next, _) = condvar
                .wait_timeout(count, Duration::from_secs(5))
                .expect("wait video start");
            count = next;
        }
    }
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(*current_active.lock().expect("cur"), 1);
    assert_eq!(*peak_active.lock().expect("peak"), 1);

    // Submit Document, Image, and Audio jobs; all 3 must bypass the throttled video jobs immediately.
    scheduler.submit_batch(
        vec![build_request("doc-1", &doc_path, Some(DocFormat::Txt), DocFormat::Md, Some(&output_dir))],
        make_cb(),
    );
    scheduler.submit_image_batch(
        vec![build_image_request("img-1", &img_path, Some(ImageFormat::Png), ImageFormat::Webp, Some(&output_dir), ImageConversionOptions::default())],
        make_cb(),
    );
    scheduler.submit_audio_batch(
        vec![build_audio_request("aud-1", &aud_path, Some(AudioFormat::Wav), AudioFormat::Flac, Some(&output_dir), AudioConversionOptions::default())],
        make_cb(),
    );

    let mid = wait_for_terminal_events(&events, 3, Duration::from_secs(5));
    for id in ["doc-1", "img-1", "aud-1"] {
        assert!(
            mid.iter()
                .any(|e| matches!(e, JobProgressEvent::Completed { job_id, .. } if job_id == id)),
            "expected {id} to complete while video jobs remain gated: {mid:?}"
        );
    }
    assert_eq!(*current_active.lock().expect("cur"), 1);
    assert_eq!(*peak_active.lock().expect("peak"), 1);

    // Release video gate; all 3 video jobs finish one at a time.
    {
        let (lock, condvar) = &*gate;
        *lock.lock().expect("lock video gate") = true;
        condvar.notify_all();
    }

    let final_events = wait_for_terminal_events(&events, 6, Duration::from_secs(10));
    assert_eq!(*peak_active.lock().expect("peak"), 1);
    assert_eq!(*current_active.lock().expect("cur"), 0);
    assert_eq!(scheduler.active_job_count(), 0);

    for id in ["vid-1", "vid-2", "vid-3"] {
        assert!(
            final_events
                .iter()
                .any(|e| matches!(e, JobProgressEvent::Completed { job_id, .. } if job_id == id)),
            "expected {id} completed: {final_events:?}"
        );
    }
    assert_eq!(fs::read_dir(&staging_root).expect("read staging").count(), 0);
}

#[test]
fn scheduler_cancel_jobs_cancels_video_without_disrupting_other_domains() {
    let work = TestDir::new("scoped-cancel-4-domain");
    let staging_root = work.path().join("staging");
    let output_dir = work.path().join("out");
    fs::create_dir_all(&staging_root).expect("create staging");
    fs::create_dir_all(&output_dir).expect("create out");

    let doc_1 = work.path().join("d1.txt");
    let doc_2 = work.path().join("d2.txt");
    let img_1 = work.path().join("i1.png");
    let img_2 = work.path().join("i2.png");
    let aud_1 = work.path().join("a1.wav");
    let aud_2 = work.path().join("a2.wav");
    let vid_1 = work.path().join("v1.mp4");
    let vid_2 = work.path().join("v2.mp4");
    for path in [&doc_1, &doc_2, &img_1, &img_2, &aud_1, &aud_2, &vid_1, &vid_2] {
        fs::write(path, b"fixture").expect("write fixture");
    }

    let doc_started = Arc::new((Mutex::new(0usize), Condvar::new()));
    let img_started = Arc::new((Mutex::new(0usize), Condvar::new()));
    let aud_started = Arc::new((Mutex::new(0usize), Condvar::new()));
    let vid_started = Arc::new((Mutex::new(0usize), Condvar::new()));
    let doc_gate = Arc::new((Mutex::new(false), Condvar::new()));
    let img_gate = Arc::new((Mutex::new(false), Condvar::new()));
    let aud_gate = Arc::new((Mutex::new(false), Condvar::new()));

    let mut doc_reg = ConverterRegistry::new();
    doc_reg.register_reader(Arc::new(GatedDocumentReader {
        started: Arc::clone(&doc_started),
        gate: Arc::clone(&doc_gate),
    }));
    doc_reg.register_writer(Arc::new(SimpleMdWriter)).expect("md writer");

    let mut img_reg = ImageConverterRegistry::new();
    img_reg.register_reader(Arc::new(GatedImageReader {
        started: Arc::clone(&img_started),
        gate: Arc::clone(&img_gate),
    }));
    img_reg
        .register_writer(Arc::new(SimpleWebpStubWriter))
        .expect("webp writer");

    let mut aud_reg = AudioConverterRegistry::new();
    aud_reg.register_decoder(Arc::new(GatedAudioDecoder {
        started: Arc::clone(&aud_started),
        gate: Arc::clone(&aud_gate),
    }));
    aud_reg
        .register_encoder(Arc::new(SimpleFlacStubEncoder))
        .expect("flac encoder");

    let mut vid_reg = VideoConverterRegistry::new();
    vid_reg.register_direct_engine(Arc::new(SlowCancellableVideoEngine {
        started: Arc::clone(&vid_started),
    }));

    let scheduler = JobScheduler::with_domain_registries(
        Arc::new(doc_reg),
        Arc::new(img_reg),
        Arc::new(aud_reg),
        Arc::new(vid_reg),
        PlatformResourceProfile::custom(4, 16 * 1024),
        staging_root.clone(),
    );

    let (events, first_cb) = make_event_collector();
    let make_cb = || {
        let writer = Arc::clone(&events);
        move |event: JobProgressEvent| {
            let (lock, condvar) = &*writer;
            let mut guard = lock.lock().expect("lock events");
            guard.push(event);
            condvar.notify_all();
        }
    };

    scheduler.submit_batch(
        vec![build_request("doc-1", &doc_1, Some(DocFormat::Txt), DocFormat::Md, Some(&output_dir))],
        first_cb,
    );
    scheduler.submit_image_batch(
        vec![build_image_request("img-1", &img_1, Some(ImageFormat::Png), ImageFormat::Webp, Some(&output_dir), ImageConversionOptions::default())],
        make_cb(),
    );
    scheduler.submit_audio_batch(
        vec![build_audio_request("aud-1", &aud_1, Some(AudioFormat::Wav), AudioFormat::Flac, Some(&output_dir), AudioConversionOptions::default())],
        make_cb(),
    );
    scheduler.submit_video_batch(
        vec![build_video_request("vid-1", &vid_1, Some(VideoFormat::Mp4), VideoFormat::Webm, Some(&output_dir), VideoConversionOptions::default())],
        make_cb(),
    );

    for (label, started) in [
        ("doc", &doc_started),
        ("img", &img_started),
        ("aud", &aud_started),
        ("vid", &vid_started),
    ] {
        let (lock, condvar) = &**started;
        let mut count = lock.lock().expect("lock started");
        while *count < 1 {
            let (next, _) = condvar
                .wait_timeout(count, Duration::from_secs(5))
                .unwrap_or_else(|_| panic!("wait {label} start"));
            count = next;
        }
    }

    scheduler.submit_batch(
        vec![build_request("doc-2", &doc_2, Some(DocFormat::Txt), DocFormat::Md, Some(&output_dir))],
        make_cb(),
    );
    scheduler.submit_image_batch(
        vec![build_image_request("img-2", &img_2, Some(ImageFormat::Png), ImageFormat::Webp, Some(&output_dir), ImageConversionOptions::default())],
        make_cb(),
    );
    scheduler.submit_audio_batch(
        vec![build_audio_request("aud-2", &aud_2, Some(AudioFormat::Wav), AudioFormat::Flac, Some(&output_dir), AudioConversionOptions::default())],
        make_cb(),
    );
    scheduler.submit_video_batch(
        vec![build_video_request("vid-2", &vid_2, Some(VideoFormat::Mp4), VideoFormat::Webm, Some(&output_dir), VideoConversionOptions::default())],
        make_cb(),
    );

    let canceled = scheduler.cancel_jobs(&[
        "vid-1".to_string(),
        "vid-2".to_string(),
        "vid-2".to_string(),
        "missing".to_string(),
    ]);
    assert_eq!(canceled, 2);

    for gate in [&doc_gate, &img_gate, &aud_gate] {
        let (lock, condvar) = &**gate;
        *lock.lock().expect("lock gate") = true;
        condvar.notify_all();
    }

    let captured = wait_for_terminal_events(&events, 8, Duration::from_secs(10));
    assert_eq!(scheduler.active_job_count(), 0);

    for vid_id in ["vid-1", "vid-2"] {
        assert!(
            captured
                .iter()
                .any(|e| matches!(e, JobProgressEvent::Canceled { job_id } if job_id == vid_id)),
            "expected {vid_id} canceled: {captured:?}"
        );
    }
    for ok_id in ["doc-1", "doc-2", "img-1", "img-2", "aud-1", "aud-2"] {
        let output_path = captured
            .iter()
            .find_map(|e| match e {
                JobProgressEvent::Completed {
                    job_id,
                    output_path,
                    ..
                } if job_id == ok_id => Some(output_path),
                _ => None,
            })
            .unwrap_or_else(|| panic!("expected {ok_id} completed: {captured:?}"));
        assert!(output_path.exists());
    }

    assert!(!output_dir.join("v1.webm").exists());
    assert!(!output_dir.join("v2.webm").exists());
    assert_eq!(fs::read_dir(&staging_root).expect("read staging").count(), 0);
}

#[test]
fn scheduler_classifies_video_errors_and_enforces_profile_safety_limits() {
    let work = TestDir::new("video-errors");
    let staging_root = work.path().join("staging");
    let output_dir = work.path().join("out");
    fs::create_dir_all(&staging_root).expect("create staging");
    fs::create_dir_all(&output_dir).expect("create out");

    let small_gif = work.path().join("small.gif");
    fs::write(&small_gif, build_animated_gif_bytes(16, 16, 2, 10)).expect("write small gif");

    let large_gif = work.path().join("large.gif");
    fs::write(&large_gif, build_animated_gif_bytes(32, 32, 2, 10)).expect("write large gif");

    let audio_only_webm = work.path().join("voice.webm");
    fs::write(&audio_only_webm, build_audio_only_webm_bytes()).expect("write audio webm");

    let corrupt_mp4 = work.path().join("corrupt.mp4");
    fs::write(
        &corrupt_mp4,
        b"\x00\x00\x00\x14ftypisom\x00\x00\x02\x00isom\x00\x00\x00\x10moov\x00\x00",
    )
    .expect("write corrupt mp4");

    let unknown_txt = work.path().join("notes.txt");
    fs::write(&unknown_txt, b"definitely not a video").expect("write txt");

    let tight_limits = VideoSafetyLimits {
        max_dimension: 24,
        max_pixels: 576,
        max_duration_secs: 60,
        max_gif_frames: 100,
        max_default_gif_width: 64,
    };
    let profile = PlatformResourceProfile::custom(2, 64 * 1024)
        .with_video_safety_limits(tight_limits);
    let scheduler = JobScheduler::with_domain_registries(
        Arc::new(ConverterRegistry::with_builtin_engines()),
        Arc::new(ImageConverterRegistry::with_builtin_engines()),
        Arc::new(AudioConverterRegistry::with_builtin_engines()),
        Arc::new(VideoConverterRegistry::with_builtin_engines()),
        profile,
        staging_root.clone(),
    );

    let invalid_trim_opts = VideoConversionOptions {
        trim: Some(VideoTrimRange {
            start_ms: Some(500),
            end_ms: Some(200),
        }),
        ..VideoConversionOptions::default()
    };

    let (events, callback) = make_event_collector();
    scheduler.submit_video_batch(
        vec![
            build_video_request("ok-small", &small_gif, Some(VideoFormat::Gif), VideoFormat::Mp4, Some(&output_dir), VideoConversionOptions::default()),
            build_video_request("err-dim", &large_gif, Some(VideoFormat::Gif), VideoFormat::Mp4, Some(&output_dir), VideoConversionOptions::default()),
            build_video_request("err-trim", &small_gif, Some(VideoFormat::Gif), VideoFormat::Mp4, Some(&output_dir), invalid_trim_opts),
            build_video_request("err-no-video", &audio_only_webm, Some(VideoFormat::Webm), VideoFormat::Mp4, Some(&output_dir), VideoConversionOptions::default()),
            build_video_request("err-malformed", &corrupt_mp4, Some(VideoFormat::Mp4), VideoFormat::Mkv, Some(&output_dir), VideoConversionOptions::default()),
            build_video_request("err-unknown", &unknown_txt, None, VideoFormat::Mp4, Some(&output_dir), VideoConversionOptions::default()),
            build_video_request("err-ts-target", &small_gif, Some(VideoFormat::Gif), VideoFormat::Ts, Some(&output_dir), VideoConversionOptions::default()),
        ],
        callback,
    );

    let captured = wait_for_terminal_events(&events, 7, Duration::from_secs(30));
    assert!(captured.iter().any(|e| matches!(
        e,
        JobProgressEvent::Completed { job_id, output_size, .. }
            if job_id == "ok-small" && *output_size > 0
    )));
    assert!(captured.iter().any(|e| matches!(
        e,
        JobProgressEvent::Failed { job_id, error_code, .. }
            if job_id == "err-dim" && *error_code == JobErrorCode::VideoDimensionsTooLarge
    )));
    assert!(captured.iter().any(|e| matches!(
        e,
        JobProgressEvent::Failed { job_id, error_code, .. }
            if job_id == "err-trim" && *error_code == JobErrorCode::InvalidVideoTrimRange
    )));
    assert!(captured.iter().any(|e| matches!(
        e,
        JobProgressEvent::Failed { job_id, error_code, message }
            if job_id == "err-no-video"
                && *error_code == JobErrorCode::NoVideoTrack
                && message.contains("Audio tab")
    )));
    assert!(captured.iter().any(|e| matches!(
        e,
        JobProgressEvent::Failed { job_id, error_code, .. }
            if job_id == "err-malformed" && *error_code == JobErrorCode::MalformedVideo
    )));
    assert!(captured.iter().any(|e| matches!(
        e,
        JobProgressEvent::Failed { job_id, error_code, .. }
            if job_id == "err-unknown" && *error_code == JobErrorCode::UnsupportedFormat
    )));
    assert!(captured.iter().any(|e| matches!(
        e,
        JobProgressEvent::Failed { job_id, error_code, .. }
            if job_id == "err-ts-target" && *error_code == JobErrorCode::UnsupportedConversion
    )));

    let (codec_code, codec_msg) = classify_error(&ToolkitError::UnsupportedVideoCodec {
        format: VideoFormat::Flv,
        codec: "H.263".to_string(),
    });
    assert_eq!(codec_code, JobErrorCode::UnsupportedVideoCodec);
    assert!(codec_msg.contains("H.263") && codec_msg.contains("FLV"));

    let (dur_code, dur_msg) = classify_error(&ToolkitError::VideoDurationTooLong {
        duration_secs: 8_000,
        max_duration_secs: 7_200,
    });
    assert_eq!(dur_code, JobErrorCode::VideoDurationTooLong);
    assert!(dur_msg.contains("2 hours"));

    let (size_code, size_msg) = classify_error(&ToolkitError::VideoOutputTooLarge {
        format: VideoFormat::Avi,
        max_bytes: 4 * 1024 * 1024 * 1024,
    });
    assert_eq!(size_code, JobErrorCode::VideoOutputTooLarge);
    assert!(size_msg.contains("4 GiB") && size_msg.contains("AVI"));

    let (dim_code, dim_msg) = classify_error(&ToolkitError::VideoDimensionsTooLarge {
        width: 8_192,
        height: 4_320,
        max_dimension: 4_096,
        max_pixels: 8_900_000,
    });
    assert_eq!(dim_code, JobErrorCode::VideoDimensionsTooLarge);
    assert!(dim_msg.contains("8.9 MP"));

    let (trim_code, trim_msg) = classify_error(&ToolkitError::InvalidVideoTrimRange {
        start_ms: 5_000,
        end_ms: Some(2_000),
    });
    assert_eq!(trim_code, JobErrorCode::InvalidVideoTrimRange);
    assert!(trim_msg.contains("2000") && trim_msg.contains("5000"));

    let (trim_dur_code, trim_dur_msg) = classify_error(&ToolkitError::InvalidVideoTrimRange {
        start_ms: 10_000,
        end_ms: None,
    });
    assert_eq!(trim_dur_code, JobErrorCode::InvalidVideoTrimRange);
    assert!(trim_dur_msg.contains("duration"));

    assert_eq!(fs::read_dir(&staging_root).expect("read staging").count(), 0);
}
