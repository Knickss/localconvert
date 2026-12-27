use std::fs;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use lopdf::content::{Content, Operation};
use lopdf::{dictionary, Document, EncryptionState, EncryptionVersion, Object, Permissions, Stream};
use toolkit_core::engines::{
    ConversionContext, ConversionOptions, ConverterRegistry, DecodedImage, DocumentReader,
    DocumentWriter, ImageConversionContext, ImageConversionOptions, ImageConverterRegistry,
    ImageReader, ImageResizeSpec, ImageSafetyLimits, ImageWriter, ReadSeek,
};
use toolkit_core::error::{ToolkitError, ToolkitResult};
use toolkit_core::formats::{
    detect_format_from_bytes, detect_image_format_from_bytes, probe_image_header_from_bytes,
    DocFormat, FormatRole, ImageFormat,
};
use toolkit_core::io::{InputSource, TempJobDir};
use toolkit_core::ir::{Block, DocumentIR, DocumentMeta, Inline};
use toolkit_core::jobs::{
    classify_error, inspect_local_image_paths, inspect_local_paths, ImageJobRequest, JobErrorCode,
    JobProgressEvent, JobRequest, JobScheduler, PlatformResourceProfile,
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
