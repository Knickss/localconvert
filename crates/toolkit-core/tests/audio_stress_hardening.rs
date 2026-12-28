use std::collections::HashMap;
use std::f64::consts::PI;
use std::fs::{self, File};
use std::io::{BufWriter, Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use rusty_aac::{audio_specific_config_bytes, AacEncoder as RustyAacEncoder, AacEncoderConfig};
use rusty_opus::{Application, OpusEncoder as RustyOpusEncoder};
use toolkit_core::engines::audio::{
    AudioConversionContext, AudioConversionOptions, AudioConverterRegistry, AudioSafetyLimits,
};
use toolkit_core::engines::{CancellationToken, ConverterRegistry, ImageConverterRegistry};
use toolkit_core::error::ToolkitError;
use toolkit_core::formats::{
    detect_audio_format_from_bytes, probe_audio_header_from_bytes, probe_audio_header_from_path,
    AudioFormat, FormatRole,
};
use toolkit_core::io::{InputSource, TempJobDir};
use toolkit_core::jobs::{
    inspect_local_audio_paths, AudioJobRequest, JobErrorCode, JobProgressEvent, JobScheduler,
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
            "localconvert-audio-stress-{label}-{}-{seq}",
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
        .filter(|name| name.ends_with(".tmp") || name.starts_with(".localconvert-"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "unexpected leftover temp files in {}: {leftovers:?}",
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

fn make_scheduler(
    audio_registry: Arc<AudioConverterRegistry>,
    max_workers: usize,
    staging_root: PathBuf,
) -> JobScheduler {
    JobScheduler::with_all_registries(
        Arc::new(ConverterRegistry::new()),
        Arc::new(ImageConverterRegistry::new()),
        audio_registry,
        PlatformResourceProfile::custom(max_workers, 64 * 1024),
        staging_root,
    )
}

fn audio_request(
    job_id: &str,
    path: &Path,
    source_format: Option<AudioFormat>,
    target_format: AudioFormat,
    output_dir: Option<&Path>,
    options: AudioConversionOptions,
) -> AudioJobRequest {
    AudioJobRequest {
        job_id: job_id.to_string(),
        input: InputSource::from_path(path),
        source_format,
        target_format,
        output_dir: output_dir.map(Path::to_path_buf),
        options,
    }
}

// ---------------------------------------------------------------------------
// Synthetic Audio & Container Fixture Builders
// ---------------------------------------------------------------------------

fn sine_f32(frames: usize, sample_rate: u32, freq_hz: f64, channels: usize) -> Vec<f32> {
    let mut out = Vec::with_capacity(frames * channels);
    for i in 0..frames {
        let t = i as f64 / sample_rate as f64;
        for ch in 0..channels {
            let phase = (ch as f64) * 0.2;
            out.push(((2.0 * PI * freq_hz * t + phase).sin() * 0.5) as f32);
        }
    }
    out
}

fn f32_to_i16(samples: &[f32]) -> Vec<i16> {
    samples
        .iter()
        .map(|&s| (s * 32_767.0).round().clamp(-32_768.0, 32_767.0) as i16)
        .collect()
}

fn build_wav_i16(sample_rate: u32, channels: u16, samples: &[i16]) -> Vec<u8> {
    let data_len = (samples.len() * 2) as u32;
    let block_align = channels * 2;
    let byte_rate = sample_rate * block_align as u32;
    let mut body = Vec::new();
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
    for &s in samples {
        body.extend_from_slice(&s.to_le_bytes());
    }
    let mut out = Vec::with_capacity(8 + body.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    out
}

fn write_streaming_wav_i16(path: &Path, sample_rate: u32, channels: u16, duration_secs: u64) {
    let total_frames = duration_secs * sample_rate as u64;
    let block_align = channels as u64 * 2;
    let byte_rate = sample_rate as u64 * block_align;
    let data_len = total_frames * block_align;
    let riff_len = 4 + (8 + 16) + (8 + data_len);

    let file = File::create(path).expect("create streaming wav");
    let mut writer = BufWriter::with_capacity(64 * 1024, file);
    writer.write_all(b"RIFF").expect("write riff");
    writer
        .write_all(&(riff_len as u32).to_le_bytes())
        .expect("write riff len");
    writer.write_all(b"WAVE").expect("write wave");
    writer.write_all(b"fmt ").expect("write fmt");
    writer.write_all(&16u32.to_le_bytes()).expect("write fmt len");
    writer.write_all(&1u16.to_le_bytes()).expect("write pcm");
    writer
        .write_all(&channels.to_le_bytes())
        .expect("write channels");
    writer
        .write_all(&sample_rate.to_le_bytes())
        .expect("write sr");
    writer
        .write_all(&(byte_rate as u32).to_le_bytes())
        .expect("write byte rate");
    writer
        .write_all(&(block_align as u16).to_le_bytes())
        .expect("write block align");
    writer.write_all(&16u16.to_le_bytes()).expect("write bps");
    writer.write_all(b"data").expect("write data");
    writer
        .write_all(&(data_len as u32).to_le_bytes())
        .expect("write data len");

    const BLOCK_FRAMES: usize = 4_096;
    let mut buf = Vec::with_capacity(BLOCK_FRAMES * channels as usize * 2);
    let mut frame_idx = 0u64;
    while frame_idx < total_frames {
        let take = (total_frames - frame_idx).min(BLOCK_FRAMES as u64) as usize;
        buf.clear();
        for i in 0..take {
            let t = (frame_idx + i as u64) as f64 / sample_rate as f64;
            let sample = ((2.0 * PI * 440.0 * t).sin() * 16_000.0).round() as i16;
            let le = sample.to_le_bytes();
            for _ in 0..channels {
                buf.extend_from_slice(&le);
            }
        }
        writer.write_all(&buf).expect("write wav block");
        frame_idx += take as u64;
    }
    writer.flush().expect("flush streaming wav");
}

fn convert_bytes(
    registry: &AudioConverterRegistry,
    source: AudioFormat,
    target: AudioFormat,
    input_bytes: &[u8],
    options: &AudioConversionOptions,
) -> Vec<u8> {
    let limits = AudioSafetyLimits::desktop();
    let cancel = CancellationToken::new();
    let staging = TempJobDir::new("audio-stress-fixture").expect("create staging");
    let ctx = AudioConversionContext {
        options,
        limits: &limits,
        cancel: &cancel,
        staging_dir: &staging,
    };
    let mut out = Vec::new();
    registry
        .convert(
            source,
            target,
            Box::new(Cursor::new(input_bytes.to_vec())),
            &mut out,
            &ctx,
        )
        .unwrap_or_else(|err| panic!("fixture {source} -> {target} failed: {err}"));
    out
}

fn build_id3v2_prefix(major_ver: u8, flags: u8, body: &[u8]) -> Vec<u8> {
    let sz = body.len() as u32;
    let mut out = Vec::with_capacity(10 + body.len());
    out.extend_from_slice(b"ID3");
    out.push(major_ver);
    out.push(0);
    out.push(flags);
    out.push(((sz >> 21) & 0x7F) as u8);
    out.push(((sz >> 14) & 0x7F) as u8);
    out.push(((sz >> 7) & 0x7F) as u8);
    out.push((sz & 0x7F) as u8);
    out.extend_from_slice(body);
    out
}

fn encode_aac_packets(pcm: &[f32], sample_rate: u32, channels: u16) -> (Vec<u8>, Vec<Vec<u8>>, u32) {
    let mut enc = RustyAacEncoder::new(AacEncoderConfig {
        bitrate_bps: 128_000,
        ..Default::default()
    });
    enc.set_streaming(true);
    enc.push_pcm(pcm, channels, sample_rate).expect("aac push");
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
    (asc, packets, enc.priming_samples())
}

fn encode_opus_stereo_packets(pcm: &[f32], pre_skip: u16) -> Vec<Vec<u8>> {
    let mut enc = RustyOpusEncoder::new(48_000, 2, Application::Audio).expect("opus enc");
    enc.bitrate_bps = 128_000;
    let mut padded = pcm.to_vec();
    padded.resize(padded.len() + (pre_skip as usize) * 2, 0.0);
    let block = 960 * 2;
    let rem = padded.len() % block;
    if rem != 0 {
        padded.resize(padded.len() + (block - rem), 0.0);
    }
    let mut scratch = [0u8; 4_000];
    let mut packets = Vec::new();
    for chunk in padded.chunks_exact(block) {
        let len = enc.encode(chunk, 960, &mut scratch).expect("opus encode");
        packets.push(scratch[..len].to_vec());
    }
    packets
}

fn build_opus_head_le(channels: u8, pre_skip: u16, input_sr: u32) -> Vec<u8> {
    let mut head = Vec::with_capacity(19);
    head.extend_from_slice(b"OpusHead");
    head.push(1);
    head.push(channels);
    head.extend_from_slice(&pre_skip.to_le_bytes());
    head.extend_from_slice(&input_sr.to_le_bytes());
    head.extend_from_slice(&0i16.to_le_bytes());
    head.push(0);
    head
}

fn ogg_crc32(data: &[u8]) -> u32 {
    let mut crc = 0u32;
    for &byte in data {
        crc ^= (byte as u32) << 24;
        for _ in 0..8 {
            if (crc & 0x8000_0000) != 0 {
                crc = (crc << 1) ^ 0x04C1_1DB7;
            } else {
                crc <<= 1;
            }
        }
    }
    crc
}

fn build_ogg_page(serial: u32, seq: u32, header_type: u8, granule: u64, packet: &[u8]) -> Vec<u8> {
    let mut segments = Vec::new();
    let mut rem = packet.len();
    while rem >= 255 {
        segments.push(255u8);
        rem -= 255;
    }
    segments.push(rem as u8);

    let mut page = Vec::with_capacity(27 + segments.len() + packet.len());
    page.extend_from_slice(b"OggS");
    page.push(0);
    page.push(header_type);
    page.extend_from_slice(&granule.to_le_bytes());
    page.extend_from_slice(&serial.to_le_bytes());
    page.extend_from_slice(&seq.to_le_bytes());
    page.extend_from_slice(&0u32.to_le_bytes()); // CRC placeholder
    page.push(segments.len() as u8);
    page.extend_from_slice(&segments);
    page.extend_from_slice(packet);

    let crc = ogg_crc32(&page);
    page[22..26].copy_from_slice(&crc.to_le_bytes());
    page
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

fn mp4_audio_sample_entry(
    fourcc: &[u8; 4],
    channels: u16,
    sample_bits: u16,
    sample_rate: u32,
    extra_box: Option<&[u8]>,
) -> Vec<u8> {
    let mut p = Vec::new();
    p.extend_from_slice(&[0u8; 6]);
    p.extend_from_slice(&1u16.to_be_bytes());
    p.extend_from_slice(&[0u8; 8]);
    p.extend_from_slice(&channels.to_be_bytes());
    p.extend_from_slice(&sample_bits.to_be_bytes());
    p.extend_from_slice(&0u32.to_be_bytes());
    p.extend_from_slice(&(sample_rate.min(65_535) << 16).to_be_bytes());
    if let Some(ext) = extra_box {
        p.extend_from_slice(ext);
    }
    mp4_box(fourcc, &p)
}

fn mp4_video_sample_entry() -> Vec<u8> {
    let mut p = vec![0u8; 78];
    p[7] = 1;
    p[24..26].copy_from_slice(&16u16.to_be_bytes());
    p[26..28].copy_from_slice(&16u16.to_be_bytes());
    mp4_box(b"avc1", &p)
}

struct Mp4TrackSpec {
    id: u32,
    handler: [u8; 4],
    timescale: u32,
    sample_delta: u32,
    sample_count: u32,
    constant_sample_size: Option<u32>,
    sample_sizes: Vec<u32>,
    sample_entry: Vec<u8>,
    edts_elst: Option<(u32, i32)>,
    chunk_offset_in_mdat: u32,
}

fn build_mp4_trak(spec: &Mp4TrackSpec, mdat_data_offset: u32, mvhd_duration: u32) -> Vec<u8> {
    let mdhd_duration = spec.sample_count.saturating_mul(spec.sample_delta);

    let mut tkhd_p = Vec::with_capacity(84);
    tkhd_p.extend_from_slice(&[0, 0, 0, 0x03]);
    tkhd_p.extend_from_slice(&0u32.to_be_bytes());
    tkhd_p.extend_from_slice(&0u32.to_be_bytes());
    tkhd_p.extend_from_slice(&spec.id.to_be_bytes());
    tkhd_p.extend_from_slice(&0u32.to_be_bytes());
    tkhd_p.extend_from_slice(&mvhd_duration.to_be_bytes());
    tkhd_p.extend_from_slice(&[0u8; 8]);
    tkhd_p.extend_from_slice(&0u16.to_be_bytes());
    tkhd_p.extend_from_slice(&0u16.to_be_bytes());
    tkhd_p.extend_from_slice(&0x0100u16.to_be_bytes());
    tkhd_p.extend_from_slice(&0u16.to_be_bytes());
    tkhd_p.extend_from_slice(&[
        0x00, 0x01, 0x00, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x00, 0x01, 0x00, 0x00, 0, 0,
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x40, 0x00, 0x00, 0x00,
    ]);
    tkhd_p.extend_from_slice(&0u32.to_be_bytes());
    tkhd_p.extend_from_slice(&0u32.to_be_bytes());
    let tkhd = mp4_box(b"tkhd", &tkhd_p);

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
    if let Some(const_sz) = spec.constant_sample_size {
        stsz_p.extend_from_slice(&const_sz.to_be_bytes());
        stsz_p.extend_from_slice(&spec.sample_count.to_be_bytes());
    } else {
        stsz_p.extend_from_slice(&0u32.to_be_bytes());
        stsz_p.extend_from_slice(&(spec.sample_sizes.len() as u32).to_be_bytes());
        for &sz in &spec.sample_sizes {
            stsz_p.extend_from_slice(&sz.to_be_bytes());
        }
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

fn build_video_aac_mp4(pcm: &[f32], sample_rate: u32, duration_ms: u32) -> Vec<u8> {
    let dummy_video = vec![0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0x00, 0x0A];
    let (asc, aac_pkts, priming) = encode_aac_packets(pcm, sample_rate, 2);
    let aac_sizes: Vec<u32> = aac_pkts.iter().map(|p| p.len() as u32).collect();
    let aac_blob: Vec<u8> = aac_pkts.into_iter().flatten().collect();

    let mut tracks = [
        Mp4TrackSpec {
            id: 1,
            handler: *b"vide",
            timescale: 1_000,
            sample_delta: duration_ms.max(33),
            sample_count: 1,
            constant_sample_size: Some(dummy_video.len() as u32),
            sample_sizes: Vec::new(),
            sample_entry: mp4_video_sample_entry(),
            edts_elst: None,
            chunk_offset_in_mdat: 0,
        },
        Mp4TrackSpec {
            id: 2,
            handler: *b"soun",
            timescale: sample_rate,
            sample_delta: 1_024,
            sample_count: aac_sizes.len() as u32,
            constant_sample_size: None,
            sample_sizes: aac_sizes,
            sample_entry: mp4_audio_sample_entry(b"mp4a", 2, 16, sample_rate, Some(&mp4_esds(&asc))),
            edts_elst: Some((duration_ms, priming as i32)),
            chunk_offset_in_mdat: 0,
        },
    ];
    let mdat_chunks = [dummy_video, aac_blob];

    let ftyp = mp4_ftyp(b"isom", &[b"isom", b"mp42"]);
    let mut mdat_payload = Vec::new();
    for (i, chunk) in mdat_chunks.iter().enumerate() {
        tracks[i].chunk_offset_in_mdat = mdat_payload.len() as u32;
        mdat_payload.extend_from_slice(chunk);
    }

    let build_moov = |mdat_data_offset: u32| {
        let mut p = Vec::with_capacity(100);
        p.extend_from_slice(&0u32.to_be_bytes());
        p.extend_from_slice(&0u32.to_be_bytes());
        p.extend_from_slice(&0u32.to_be_bytes());
        p.extend_from_slice(&1_000u32.to_be_bytes());
        p.extend_from_slice(&duration_ms.to_be_bytes());
        p.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        p.extend_from_slice(&0x0100u16.to_be_bytes());
        p.extend_from_slice(&[0u8; 10]);
        p.extend_from_slice(&[
            0x00, 0x01, 0x00, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x00, 0x01, 0x00, 0x00, 0,
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x40, 0x00, 0x00, 0x00,
        ]);
        p.extend_from_slice(&[0u8; 24]);
        p.extend_from_slice(&3u32.to_be_bytes());
        let mut moov_p = mp4_box(b"mvhd", &p);
        for t in &tracks {
            moov_p.extend_from_slice(&build_mp4_trak(t, mdat_data_offset, duration_ms));
        }
        mp4_box(b"moov", &moov_p)
    };
    let placeholder_moov = build_moov(0);
    let mdat_data_offset = (ftyp.len() + placeholder_moov.len() + 8) as u32;
    let moov = build_moov(mdat_data_offset);
    let mdat = mp4_box(b"mdat", &mdat_payload);

    let mut out = Vec::with_capacity(ftyp.len() + moov.len() + mdat.len());
    out.extend_from_slice(&ftyp);
    out.extend_from_slice(&moov);
    out.extend_from_slice(&mdat);
    out
}

fn ebml_vint_size(val: usize) -> Vec<u8> {
    if val < 0x7F {
        vec![0x80 | (val as u8)]
    } else if val < 0x3FFF {
        vec![0x40 | ((val >> 8) as u8), (val & 0xFF) as u8]
    } else if val < 0x1F_FFFF {
        vec![
            0x20 | ((val >> 16) as u8),
            ((val >> 8) & 0xFF) as u8,
            (val & 0xFF) as u8,
        ]
    } else {
        vec![
            0x10 | ((val >> 24) as u8),
            ((val >> 16) & 0xFF) as u8,
            ((val >> 8) & 0xFF) as u8,
            (val & 0xFF) as u8,
        ]
    }
}

fn ebml_elem(id: &[u8], payload: &[u8]) -> Vec<u8> {
    let sz = ebml_vint_size(payload.len());
    let mut out = Vec::with_capacity(id.len() + sz.len() + payload.len());
    out.extend_from_slice(id);
    out.extend_from_slice(&sz);
    out.extend_from_slice(payload);
    out
}

fn ebml_uint(id: &[u8], val: u64) -> Vec<u8> {
    let bytes = val.to_be_bytes();
    let start = bytes.iter().position(|&b| b != 0).unwrap_or(7);
    ebml_elem(id, &bytes[start..])
}

fn ebml_f64(id: &[u8], val: f64) -> Vec<u8> {
    ebml_elem(id, &val.to_be_bytes())
}

fn ebml_simple_block(track_num: u8, rel_ts_ms: i16, data: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(4 + data.len());
    p.push(0x80 | track_num);
    p.extend_from_slice(&rel_ts_ms.to_be_bytes());
    p.push(0x80);
    p.extend_from_slice(data);
    ebml_elem(&[0xA3], &p)
}

fn build_webm_vp9_opus(pcm_48k_stereo: &[f32], duration_ms: f64) -> Vec<u8> {
    let mut ebml_hdr_p = Vec::new();
    ebml_hdr_p.extend_from_slice(&ebml_uint(&[0x42, 0x86], 1));
    ebml_hdr_p.extend_from_slice(&ebml_uint(&[0x42, 0xF7], 1));
    ebml_hdr_p.extend_from_slice(&ebml_uint(&[0x42, 0xF2], 4));
    ebml_hdr_p.extend_from_slice(&ebml_uint(&[0x42, 0xF3], 8));
    ebml_hdr_p.extend_from_slice(&ebml_elem(&[0x42, 0x82], b"webm"));
    let ebml_hdr = ebml_elem(&[0x1A, 0x45, 0xDF, 0xA3], &ebml_hdr_p);

    let mut info_p = Vec::new();
    info_p.extend_from_slice(&ebml_uint(&[0x2A, 0xD7, 0xB1], 1_000_000));
    info_p.extend_from_slice(&ebml_f64(&[0x44, 0x89], duration_ms));
    let info = ebml_elem(&[0x15, 0x49, 0xA9, 0x66], &info_p);

    // Track 1: dummy V_VP9 video
    let mut v_te = Vec::new();
    v_te.extend_from_slice(&ebml_uint(&[0xD7], 1));
    v_te.extend_from_slice(&ebml_uint(&[0x73, 0xC5], 1));
    v_te.extend_from_slice(&ebml_uint(&[0x83], 1));
    v_te.extend_from_slice(&ebml_elem(&[0x86], b"V_VP9"));

    // Track 2: real A_OPUS stereo audio
    let mut a_audio = Vec::new();
    a_audio.extend_from_slice(&ebml_f64(&[0xB5], 48_000.0));
    a_audio.extend_from_slice(&ebml_uint(&[0x9F], 2));

    let mut a_te = Vec::new();
    a_te.extend_from_slice(&ebml_uint(&[0xD7], 2));
    a_te.extend_from_slice(&ebml_uint(&[0x73, 0xC5], 2));
    a_te.extend_from_slice(&ebml_uint(&[0x83], 2));
    a_te.extend_from_slice(&ebml_elem(&[0x86], b"A_OPUS"));
    a_te.extend_from_slice(&ebml_elem(&[0x63, 0xA2], &build_opus_head_le(2, 312, 48_000)));
    a_te.extend_from_slice(&ebml_uint(&[0x56, 0xAA], 6_500_000));
    a_te.extend_from_slice(&ebml_uint(&[0x56, 0xBB], 80_000_000));
    a_te.extend_from_slice(&ebml_elem(&[0xE1], &a_audio));

    let mut tracks_p = Vec::new();
    tracks_p.extend_from_slice(&ebml_elem(&[0xAE], &v_te));
    tracks_p.extend_from_slice(&ebml_elem(&[0xAE], &a_te));
    let tracks_elem = ebml_elem(&[0x16, 0x54, 0xAE, 0x6B], &tracks_p);

    let mut cluster_p = Vec::new();
    cluster_p.extend_from_slice(&ebml_uint(&[0xE7], 0));
    cluster_p.extend_from_slice(&ebml_simple_block(1, 0, &[0x82, 0x49, 0x83, 0x42]));
    let opus_pkts = encode_opus_stereo_packets(pcm_48k_stereo, 312);
    for (i, pkt) in opus_pkts.iter().enumerate() {
        cluster_p.extend_from_slice(&ebml_simple_block(2, (i * 20) as i16, pkt));
    }

    let mut seg_p = Vec::new();
    seg_p.extend_from_slice(&info);
    seg_p.extend_from_slice(&tracks_elem);
    seg_p.extend_from_slice(&ebml_elem(&[0x1F, 0x43, 0xB6, 0x75], &cluster_p));

    let seg = ebml_elem(&[0x18, 0x53, 0x80, 0x67], &seg_p);
    let mut out = Vec::with_capacity(ebml_hdr.len() + seg.len());
    out.extend_from_slice(&ebml_hdr);
    out.extend_from_slice(&seg);
    out
}

// ---------------------------------------------------------------------------
// Stress & Hardening Tests
// ---------------------------------------------------------------------------

#[test]
fn misnamed_real_world_audio_and_video_files_inspect_and_convert_by_magic_bytes() {
    let work = TestDir::new("misnamed");
    let staging_root = work.path().join("staging");
    fs::create_dir_all(&staging_root).expect("create staging");

    let registry = Arc::new(AudioConverterRegistry::with_builtin_engines());
    let opts = AudioConversionOptions::default();

    let pcm = sine_f32(24_000, 48_000, 440.0, 2); // 0.5 s stereo 48 kHz
    let wav_bytes = build_wav_i16(48_000, 2, &f32_to_i16(&pcm));

    let opus_bytes = convert_bytes(&registry, AudioFormat::Wav, AudioFormat::Opus, &wav_bytes, &opts);
    let flac_bytes = convert_bytes(&registry, AudioFormat::Wav, AudioFormat::Flac, &wav_bytes, &opts);
    let mut id3_flac_bytes = build_id3v2_prefix(4, 0, b"TIT2\x00\x00\x00\x05\x00\x00\x03Test");
    id3_flac_bytes.extend_from_slice(&flac_bytes);
    let m4a_bytes = convert_bytes(&registry, AudioFormat::Wav, AudioFormat::M4a, &wav_bytes, &opts);
    let mp4_bytes = build_video_aac_mp4(&pcm, 48_000, 500);
    let webm_bytes = build_webm_vp9_opus(&pcm, 500.0);

    let mut fake_utf16_bytes = vec![0xFF, 0xFE];
    for ch in "This is plain UTF-16 text disguised as MP3.\n".encode_utf16() {
        fake_utf16_bytes.extend_from_slice(&ch.to_le_bytes());
    }

    // Also verify explicit OggVorbisDecoder delegation when caller passes source_format = Ogg on Opus bytes.
    let delegated_mp3 = convert_bytes(&registry, AudioFormat::Ogg, AudioFormat::Mp3, &opus_bytes, &opts);
    let delegated_meta = probe_audio_header_from_bytes(&delegated_mp3, None).expect("probe delegated mp3");
    assert_eq!(delegated_meta.format, AudioFormat::Mp3);

    struct MisnamedCase<'a> {
        name: &'a str,
        bytes: &'a [u8],
        true_format: AudioFormat,
        role: FormatRole,
        target: AudioFormat,
        expected_out_name: &'a str,
    }

    let cases = [
        MisnamedCase {
            name: "voice.ogg",
            bytes: &opus_bytes,
            true_format: AudioFormat::Opus,
            role: FormatRole::TwoWay,
            target: AudioFormat::Mp3,
            expected_out_name: "voice.mp3",
        },
        MisnamedCase {
            name: "track.mp3",
            bytes: &id3_flac_bytes,
            true_format: AudioFormat::Flac,
            role: FormatRole::TwoWay,
            target: AudioFormat::Mp3,
            expected_out_name: "track (1).mp3",
        },
        MisnamedCase {
            name: "clip.mp4",
            bytes: &m4a_bytes,
            true_format: AudioFormat::M4a,
            role: FormatRole::TwoWay,
            target: AudioFormat::Mp3,
            expected_out_name: "clip.mp3",
        },
        MisnamedCase {
            name: "clip.m4a",
            bytes: &mp4_bytes,
            true_format: AudioFormat::Mp4,
            role: FormatRole::InputOnly,
            target: AudioFormat::M4a,
            expected_out_name: "clip (1).m4a",
        },
        MisnamedCase {
            name: "recording.mkv",
            bytes: &webm_bytes,
            true_format: AudioFormat::Webm,
            role: FormatRole::InputOnly,
            target: AudioFormat::Mp3,
            expected_out_name: "recording.mp3",
        },
    ];

    let mut paths = Vec::new();
    for case in &cases {
        let p = work.path().join(case.name);
        fs::write(&p, case.bytes).expect("write misnamed fixture");
        paths.push(p);
    }
    let fake_path = work.path().join("fake.mp3");
    fs::write(&fake_path, &fake_utf16_bytes).expect("write fake utf16 mp3");

    let mut inspect_paths: Vec<String> = paths
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    inspect_paths.push(fake_path.to_string_lossy().into_owned());

    let inspected = inspect_local_audio_paths(&inspect_paths);
    assert_eq!(inspected.len(), cases.len() + 1);

    for (info, case) in inspected.iter().zip(cases.iter()) {
        assert!(info.supported, "expected {} supported: {info:?}", case.name);
        assert_eq!(info.detected_format, Some(case.true_format), "format for {}", case.name);
        assert_eq!(info.source_role, Some(case.role), "role for {}", case.name);
        assert_eq!(info.error, None);
    }

    let fake_info = inspected.last().expect("fake info");
    assert!(!fake_info.supported, "UTF-16 BOM fake.mp3 must be rejected");
    assert_eq!(fake_info.detected_format, None);

    let scheduler = make_scheduler(registry, 4, staging_root.clone());

    let mut requests: Vec<AudioJobRequest> = paths
        .iter()
        .zip(cases.iter())
        .enumerate()
        .map(|(idx, (path, case))| {
            audio_request(
                &format!("misnamed-{idx}"),
                path,
                None,
                case.target,
                None,
                opts.clone(),
            )
        })
        .collect();
    requests.push(audio_request(
        "misnamed-fake",
        &fake_path,
        None,
        AudioFormat::Wav,
        None,
        opts,
    ));

    let (log, cb) = make_event_log();
    let job_ids = scheduler.submit_audio_batch(requests, cb);
    let events = wait_for_terminal(&log, cases.len() + 1, Duration::from_secs(30));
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
            .unwrap_or_else(|| panic!("case {idx} ({}) failed: {events:?}", case.name));

        assert_eq!(out_path, work.path().join(case.expected_out_name));
        assert!(out_size > 0);
        let meta = probe_audio_header_from_path(&out_path).expect("probe converted output");
        assert_eq!(meta.format, case.target);
        assert!(meta.has_audio_track);
        assert_eq!(fs::read(&paths[idx]).expect("read original"), case.bytes);
    }

    assert!(
        events.iter().any(|e| matches!(
            e,
            JobProgressEvent::Failed {
                job_id,
                error_code: JobErrorCode::UnsupportedFormat,
                ..
            } if job_id == "misnamed-fake"
        )),
        "expected UnsupportedFormat for fake.mp3, got: {events:?}"
    );
    assert_eq!(fs::read(&fake_path).expect("read fake"), fake_utf16_bytes);

    assert_no_tmp_files(work.path());
    assert_staging_empty(&staging_root);
}

#[test]
fn bounded_streaming_multi_minute_audio_converts_cleanly_without_temp_leaks() {
    let work = TestDir::new("streaming-2min");
    let staging_root = work.path().join("staging");
    let output_dir = work.path().join("out");
    fs::create_dir_all(&staging_root).expect("create staging");
    fs::create_dir_all(&output_dir).expect("create out");

    let wav_path = work.path().join("long_podcast.wav");
    write_streaming_wav_i16(&wav_path, 48_000, 2, 120);
    let original_size = fs::metadata(&wav_path).expect("wav metadata").len();

    let registry = Arc::new(AudioConverterRegistry::with_builtin_engines());
    let scheduler = make_scheduler(registry, 2, staging_root.clone());

    let flac_opts = AudioConversionOptions {
        sample_rate_hz: Some(44_100),
        ..AudioConversionOptions::default()
    };
    let mp3_opts = AudioConversionOptions {
        bitrate_kbps: 128,
        sample_rate_hz: Some(44_100),
        ..AudioConversionOptions::default()
    };

    let (log, cb) = make_event_log();
    let job_ids = scheduler.submit_audio_batch(
        vec![
            audio_request(
                "stream-flac",
                &wav_path,
                Some(AudioFormat::Wav),
                AudioFormat::Flac,
                Some(&output_dir),
                flac_opts,
            ),
            audio_request(
                "stream-mp3",
                &wav_path,
                Some(AudioFormat::Wav),
                AudioFormat::Mp3,
                Some(&output_dir),
                mp3_opts,
            ),
        ],
        cb,
    );

    let events = wait_for_terminal(&log, 2, Duration::from_secs(120));
    assert_eq!(scheduler.active_job_count(), 0);

    for (job_id, expected_fmt) in job_ids.iter().zip([AudioFormat::Flac, AudioFormat::Mp3]) {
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
            .unwrap_or_else(|| panic!("expected Completed for {job_id}: {events:?}"));
        assert!(out_size > 0);
        let meta = probe_audio_header_from_path(&out_path).expect("probe long output");
        assert_eq!(meta.format, expected_fmt);
        assert_eq!(meta.sample_rate_hz, Some(44_100), "sample rate for {expected_fmt}");
        assert_eq!(meta.channels, Some(2), "channels for {expected_fmt}");
        let dur = meta.duration_ms.unwrap_or(0);
        assert!(
            (119_000..=121_000).contains(&dur),
            "expected ~120s duration for {expected_fmt}, got {dur} ms"
        );
    }

    assert_eq!(
        fs::metadata(&wav_path).expect("wav metadata after").len(),
        original_size
    );
    assert_no_tmp_files(&output_dir);
    assert_staging_empty(&staging_root);
}

#[test]
fn same_stem_parallel_audio_collisions_preserve_sentinel_and_inputs() {
    let work = TestDir::new("collisions");
    let staging_root = work.path().join("staging");
    let output_dir = work.path().join("out");
    fs::create_dir_all(&staging_root).expect("create staging");
    fs::create_dir_all(&output_dir).expect("create out");

    let pcm = sine_f32(24_000, 48_000, 440.0, 2);
    let mp4_bytes = build_video_aac_mp4(&pcm, 48_000, 500);
    let wav_bytes = build_wav_i16(48_000, 2, &f32_to_i16(&pcm));

    let mp4_path = work.path().join("lecture.mp4");
    let wav_path = work.path().join("lecture.wav");
    fs::write(&mp4_path, &mp4_bytes).expect("write lecture.mp4");
    fs::write(&wav_path, &wav_bytes).expect("write lecture.wav");

    let sentinel_path = output_dir.join("lecture.mp3");
    let sentinel_bytes = b"SENTINEL_AUDIO_FILE_DO_NOT_OVERWRITE";
    fs::write(&sentinel_path, sentinel_bytes).expect("write sentinel");

    let scheduler = make_scheduler(
        Arc::new(AudioConverterRegistry::with_builtin_engines()),
        4,
        staging_root.clone(),
    );

    let (log, cb) = make_event_log();
    let job_ids = scheduler.submit_audio_batch(
        vec![
            audio_request(
                "lecture-mp4",
                &mp4_path,
                None,
                AudioFormat::Mp3,
                Some(&output_dir),
                AudioConversionOptions::default(),
            ),
            audio_request(
                "lecture-wav",
                &wav_path,
                None,
                AudioFormat::Mp3,
                Some(&output_dir),
                AudioConversionOptions::default(),
            ),
        ],
        cb,
    );

    let events = wait_for_terminal(&log, 2, Duration::from_secs(30));
    assert_eq!(scheduler.active_job_count(), 0);

    let mut out_paths: Vec<PathBuf> = job_ids
        .iter()
        .map(|id| {
            events
                .iter()
                .find_map(|e| match e {
                    JobProgressEvent::Completed {
                        job_id,
                        output_path,
                        ..
                    } if job_id == id => Some(output_path.clone()),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("missing Completed for {id}: {events:?}"))
        })
        .collect();
    out_paths.sort();

    assert_eq!(
        out_paths,
        vec![
            output_dir.join("lecture (1).mp3"),
            output_dir.join("lecture (2).mp3"),
        ]
    );
    for p in &out_paths {
        let meta = probe_audio_header_from_path(p).expect("probe collided mp3");
        assert_eq!(meta.format, AudioFormat::Mp3);
    }

    assert_eq!(fs::read(&sentinel_path).expect("read sentinel"), sentinel_bytes);
    assert_eq!(fs::read(&mp4_path).expect("read mp4"), mp4_bytes);
    assert_eq!(fs::read(&wav_path).expect("read wav"), wav_bytes);
    assert_no_tmp_files(&output_dir);
    assert_staging_empty(&staging_root);
}

#[test]
fn mid_conversion_cooperative_cancellation_aborts_audio_jobs_and_purges_staging() {
    let work = TestDir::new("cancel-heavy");
    let staging_root = work.path().join("staging");
    let output_dir = work.path().join("out");
    fs::create_dir_all(&staging_root).expect("create staging");
    fs::create_dir_all(&output_dir).expect("create out");

    let registry = Arc::new(AudioConverterRegistry::with_builtin_engines());
    let default_opts = AudioConversionOptions::default();
    let limits = AudioSafetyLimits::desktop();

    let pcm_6s = sine_f32(48_000 * 6, 48_000, 440.0, 2);
    let wav_6s = build_wav_i16(48_000, 2, &f32_to_i16(&pcm_6s));
    let flac_6s = convert_bytes(&registry, AudioFormat::Wav, AudioFormat::Flac, &wav_6s, &default_opts);
    let mp4_6s = build_video_aac_mp4(&pcm_6s, 48_000, 6_000);

    // Part A: Deterministic mid-stage cancellation at pct >= 15.
    let stage_cases: [(&str, AudioFormat, AudioFormat, &[u8]); 3] = [
        ("wav-opus", AudioFormat::Wav, AudioFormat::Opus, &wav_6s),
        ("flac-mp3", AudioFormat::Flac, AudioFormat::Mp3, &flac_6s),
        ("mp4-m4a", AudioFormat::Mp4, AudioFormat::M4a, &mp4_6s),
    ];

    for (label, src, dst, payload) in stage_cases {
        let cancel = CancellationToken::new();
        let staging = TempJobDir::in_root(&staging_root, label).expect("create staging");
        let ctx = AudioConversionContext {
            options: &default_opts,
            limits: &limits,
            cancel: &cancel,
            staging_dir: &staging,
        };
        let mut output = Vec::new();
        let cancel_handle = cancel.clone();
        let mut saw_stage = false;
        let res = registry.convert_with_progress(
            src,
            dst,
            Box::new(Cursor::new(payload.to_vec())),
            &mut output,
            &ctx,
            |pct, _| {
                if !saw_stage && pct >= 15 {
                    saw_stage = true;
                    cancel_handle.cancel();
                }
            },
        );
        assert!(saw_stage, "expected progress callback >= 15% for {label}");
        assert!(
            matches!(res, Err(ToolkitError::Canceled)),
            "expected Canceled for {label}, got: {res:?}"
        );
        drop(staging);
        assert_staging_empty(&staging_root);
    }

    // Part B: Live JobScheduler mid-flight batch cancellation across 6 jobs.
    let wav_a = work.path().join("tone_a.wav");
    let wav_b = work.path().join("tone_b.wav");
    let flac_a = work.path().join("tone_a.flac");
    let flac_b = work.path().join("tone_b.flac");
    let mp4_a = work.path().join("clip_a.mp4");
    let mp4_b = work.path().join("clip_b.mp4");
    fs::write(&wav_a, &wav_6s).expect("write wav_a");
    fs::write(&wav_b, &wav_6s).expect("write wav_b");
    fs::write(&flac_a, &flac_6s).expect("write flac_a");
    fs::write(&flac_b, &flac_6s).expect("write flac_b");
    fs::write(&mp4_a, &mp4_6s).expect("write mp4_a");
    fs::write(&mp4_b, &mp4_6s).expect("write mp4_b");

    let scheduler = make_scheduler(registry, 2, staging_root.clone());
    let (log, cb) = make_event_log();
    let requests = vec![
        audio_request("cancel-wav-a", &wav_a, Some(AudioFormat::Wav), AudioFormat::Opus, Some(&output_dir), default_opts.clone()),
        audio_request("cancel-flac-a", &flac_a, Some(AudioFormat::Flac), AudioFormat::Mp3, Some(&output_dir), default_opts.clone()),
        audio_request("cancel-mp4-a", &mp4_a, Some(AudioFormat::Mp4), AudioFormat::M4a, Some(&output_dir), default_opts.clone()),
        audio_request("cancel-wav-b", &wav_b, Some(AudioFormat::Wav), AudioFormat::Opus, Some(&output_dir), default_opts.clone()),
        audio_request("cancel-flac-b", &flac_b, Some(AudioFormat::Flac), AudioFormat::Mp3, Some(&output_dir), default_opts.clone()),
        audio_request("cancel-mp4-b", &mp4_b, Some(AudioFormat::Mp4), AudioFormat::M4a, Some(&output_dir), default_opts),
    ];

    let job_ids = scheduler.submit_audio_batch(requests, cb);
    wait_for_first_running(&log, Duration::from_secs(10));
    let _ = scheduler.cancel_jobs(&job_ids);

    let events = wait_for_terminal(&log, 6, Duration::from_secs(45));
    assert_eq!(scheduler.active_job_count(), 0);

    let canceled_ids: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            JobProgressEvent::Canceled { job_id } => Some(job_id.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        canceled_ids.len() >= 3,
        "expected at least 3 canceled jobs, got {}: {events:?}",
        canceled_ids.len()
    );

    let expected_outputs: HashMap<&str, &str> = HashMap::from([
        ("cancel-wav-a", "tone_a.opus"),
        ("cancel-flac-a", "tone_a.mp3"),
        ("cancel-mp4-a", "clip_a.m4a"),
        ("cancel-wav-b", "tone_b.opus"),
        ("cancel-flac-b", "tone_b.mp3"),
        ("cancel-mp4-b", "clip_b.m4a"),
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
fn truncated_and_corrupted_payloads_across_all_12_audio_formats_never_panic() {
    let work = TestDir::new("malformed-all");
    let staging_root = work.path().join("staging");
    let output_dir = work.path().join("out");
    fs::create_dir_all(&staging_root).expect("create staging");
    fs::create_dir_all(&output_dir).expect("create out");

    let registry = Arc::new(AudioConverterRegistry::with_builtin_engines());
    let options = AudioConversionOptions::default();
    let limits = AudioSafetyLimits::desktop();
    let cancel = CancellationToken::new();

    // Audited edge case 1: ID3v2.3 with extended header length 0xFFFF_FFFE (+ 4 overflow guard).
    let mut id3_overflow_body = vec![0xFF, 0xFF, 0xFF, 0xFE];
    id3_overflow_body.extend_from_slice(&[0u8; 12]);
    let mut mp3_mutated = build_id3v2_prefix(3, 0x40, &id3_overflow_body);
    mp3_mutated.extend_from_slice(&[0xFF, 0xFB, 0x90, 0x00, 0xAA, 0xBB]);

    // Audited edge case 2: Valid Ogg OpusHead + OpusTags with vendor_len = 0xFFFF_FFF9 (checked_add guard).
    let opus_head_pkt = build_opus_head_le(2, 312, 48_000);
    let mut bad_opus_tags = Vec::from(&b"OpusTags"[..]);
    bad_opus_tags.extend_from_slice(&0xFFFF_FFF9u32.to_le_bytes());
    bad_opus_tags.extend_from_slice(&0u32.to_le_bytes());
    let mut opus_mutated = build_ogg_page(0x1122_3344, 0, 0x02, 0, &opus_head_pkt);
    opus_mutated.extend_from_slice(&build_ogg_page(0x1122_3344, 1, 0x00, 0, &bad_opus_tags));
    let opus_overflow_tags_only = opus_mutated.clone();
    // Append a CRC-corrupted OggS audio page so decoding fails cleanly after OpusTags parsing.
    let mut bad_opus_audio_page =
        build_ogg_page(0x1122_3344, 2, 0x04, 960, &[0x01, 0x02, 0x03, 0x04]);
    bad_opus_audio_page[22] ^= 0xFF;
    opus_mutated.extend_from_slice(&bad_opus_audio_page);

    // Audited edge case 3: Truncated dOps / stbl inside ISOBMFF containers (M4A / MP4 / MOV).
    let m4a_trunc_dops = {
        let mut out = mp4_ftyp(b"M4A ", &[b"M4A ", b"isom"]);
        let dops_trunc = mp4_box(b"dOps", &[0, 2, 0x01]);
        let stbl_trunc = mp4_box(b"stbl", &mp4_box(b"stsd", &[0, 0, 0, 0, 0, 0, 0, 1]));
        let mut moov = mp4_box(b"moov", &stbl_trunc);
        moov.extend_from_slice(&dops_trunc);
        out.extend_from_slice(&moov);
        out
    };
    let mp4_trunc_stbl = {
        let mut out = mp4_ftyp(b"isom", &[b"isom", b"mp42"]);
        let stbl = mp4_box(b"stbl", &[0, 0, 0, 0x20, b's', b't', b's', b'd', 0, 0]);
        out.extend_from_slice(&mp4_box(b"moov", &mp4_box(b"trak", &stbl)));
        out
    };
    let mov_trunc_stbl = {
        let mut out = mp4_ftyp(b"qt  ", &[b"qt  "]);
        out.extend_from_slice(&mp4_box(b"moov", &mp4_box(b"trak", &mp4_box(b"mdia", &[0; 6]))));
        out
    };

    // Audited edge case 4: EBML Tracks with huge CodecPrivate size (u64 vs usize guard).
    let build_ebml_huge_codec_private = |doc_type: &str| {
        let mut ebml_hdr_p = Vec::new();
        ebml_hdr_p.extend_from_slice(&ebml_uint(&[0x42, 0x86], 1));
        ebml_hdr_p.extend_from_slice(&ebml_uint(&[0x42, 0xF7], 1));
        ebml_hdr_p.extend_from_slice(&ebml_uint(&[0x42, 0xF2], 4));
        ebml_hdr_p.extend_from_slice(&ebml_uint(&[0x42, 0xF3], 8));
        ebml_hdr_p.extend_from_slice(&ebml_elem(&[0x42, 0x82], doc_type.as_bytes()));
        let ebml_hdr = ebml_elem(&[0x1A, 0x45, 0xDF, 0xA3], &ebml_hdr_p);

        let mut te = Vec::new();
        te.extend_from_slice(&ebml_uint(&[0xD7], 1));
        te.extend_from_slice(&ebml_uint(&[0x83], 2));
        te.extend_from_slice(&ebml_elem(&[0x86], b"A_OPUS"));
        // CodecPrivate ID (0x63A2) with declared 8-byte VINT size 0x0000_0001_0000_0000 (4 GiB)
        te.extend_from_slice(&[0x63, 0xA2, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00]);
        let tracks = ebml_elem(&[0x16, 0x54, 0xAE, 0x6B], &ebml_elem(&[0xAE], &te));
        let seg = ebml_elem(&[0x18, 0x53, 0x80, 0x67], &tracks);

        let mut out = Vec::with_capacity(ebml_hdr.len() + seg.len());
        out.extend_from_slice(&ebml_hdr);
        out.extend_from_slice(&seg);
        out
    };
    let mkv_mutated = build_ebml_huge_codec_private("matroska");
    let webm_mutated = build_ebml_huge_codec_private("webm");

    let wav_half = b"RIFF\x40\x00\x00\x00WAVEfmt \x10\x00\x00\x00\x01\x00\x02\x00";
    let wav_mutated = b"RIFF\xFF\xFF\xFF\xFFWAVEfmt \x10\x00\x00\x00\x01\x00\x00\x00\x80\xBB\x00\x00\x00\x00\x00\x00\x00\x00\x10\x00data\xFF\xFF\xFF\xFF\x01\x02";
    let flac_half = b"fLaC\x80\x00\x00\x22\x10\x00\x10\x00";
    let mut flac_mutated = vec![b'f', b'L', b'a', b'C', 0x80, 0x00, 0x00, 0x22];
    flac_mutated.extend_from_slice(&[0u8; 34]);
    flac_mutated.extend_from_slice(&[0xFF, 0xF8, 0x99, 0xAA, 0xBB]);
    let aac_half = &[0xFF, 0xF1, 0x4C, 0x80, 0x02, 0x00];
    let aac_mutated = &[0xFF, 0xF1, 0x4C, 0x80, 0x02, 0x1F, 0xFC, 0xDE, 0xAD, 0xBE, 0xEF];
    let ogg_half = b"OggS\x00\x02\x00\x00\x00\x00\x00\x00\x00\x00";
    let ogg_mutated = build_ogg_page(0x5566_7788, 0, 0x02, 0, b"\x01vorbis\x00\x00\x00\x00\x02");
    let opus_half = b"OggS\x00\x02\x00\x00\x00\x00\x00\x00\x00\x00\x01\x02\x03\x04\x00\x00\x00\x00\x00\x00\x00\x00\x01\x08Opus";
    let aiff_half = b"FORM\x00\x00\x00\x40AIFFCOMM\x00\x00\x00\x12";
    let aiff_mutated = b"FORM\x00\x00\x01\x00AIFFCOMM\x00\x00\x00\x12\x00\x02\x00\x00\x10\x00\x00\x10\x40\x0E\xBB\x80\x00\x00\x00\x00\x00\x00SSND\xFF\xFF\xFF\xFF\x00\x00\x00\x00";
    let mp3_half = &[0xFF, 0xFB, 0x90, 0x00, 0x01, 0x02];
    let m4a_half = b"\x00\x00\x00\x14ftypM4A \x00\x00\x00\x00M4A ";
    let mp4_half = b"\x00\x00\x00\x14ftypisom\x00\x00\x00\x00isom";
    let mov_half = b"\x00\x00\x00\x14ftypqt  \x00\x00\x00\x00qt  ";
    let mkv_half = b"\x1A\x45\xDF\xA3\x88\x42\x82\x88matr";
    let webm_half = b"\x1A\x45\xDF\xA3\x88\x42\x82\x84webm";

    let mut per_format_cases: HashMap<AudioFormat, Vec<&[u8]>> = HashMap::new();
    per_format_cases.insert(
        AudioFormat::Mp3,
        vec![b"", b"\xFF\xFB\x90\x00", b"not-a-valid-audio-payload", mp3_half, &mp3_mutated],
    );
    per_format_cases.insert(
        AudioFormat::Wav,
        vec![b"", b"RIFF", b"not-a-valid-audio-payload", wav_half, wav_mutated],
    );
    per_format_cases.insert(
        AudioFormat::Flac,
        vec![b"", b"fLaC", b"not-a-valid-audio-payload", flac_half, &flac_mutated],
    );
    per_format_cases.insert(
        AudioFormat::M4a,
        vec![b"", b"\x00\x00\x00\x10", b"not-a-valid-audio-payload", m4a_half, &m4a_trunc_dops],
    );
    per_format_cases.insert(
        AudioFormat::Aac,
        vec![b"", b"\xFF\xF1\x4C\x80", b"not-a-valid-audio-payload", aac_half, aac_mutated],
    );
    per_format_cases.insert(
        AudioFormat::Ogg,
        vec![b"", b"OggS", b"not-a-valid-audio-payload", ogg_half, &ogg_mutated],
    );
    per_format_cases.insert(
        AudioFormat::Opus,
        vec![b"", b"OggS", b"not-a-valid-audio-payload", opus_half, &opus_mutated],
    );
    per_format_cases.insert(
        AudioFormat::Aiff,
        vec![b"", b"FORM", b"not-a-valid-audio-payload", aiff_half, aiff_mutated],
    );
    per_format_cases.insert(
        AudioFormat::Mp4,
        vec![b"", b"\x00\x00\x00\x10", b"not-a-valid-audio-payload", mp4_half, &mp4_trunc_stbl],
    );
    per_format_cases.insert(
        AudioFormat::Mov,
        vec![b"", b"\x00\x00\x00\x10", b"not-a-valid-audio-payload", mov_half, &mov_trunc_stbl],
    );
    per_format_cases.insert(
        AudioFormat::Mkv,
        vec![b"", b"\x1A\x45\xDF\xA3", b"not-a-valid-audio-payload", mkv_half, &mkv_mutated],
    );
    per_format_cases.insert(
        AudioFormat::Webm,
        vec![b"", b"\x1A\x45\xDF\xA3", b"not-a-valid-audio-payload", webm_half, &webm_mutated],
    );

    // Explicitly exercise tag-parser overflow guards with strip_metadata = false.
    let keep_tags_opts = AudioConversionOptions {
        strip_metadata: false,
        ..AudioConversionOptions::default()
    };
    for (fmt, payload) in [
        (AudioFormat::Mp3, mp3_mutated.as_slice()),
        (AudioFormat::Opus, opus_overflow_tags_only.as_slice()),
        (AudioFormat::Opus, opus_mutated.as_slice()),
    ] {
        let staging = TempJobDir::in_root(&staging_root, "malformed-tags")
            .expect("create staging dir");
        let ctx = AudioConversionContext {
            options: &keep_tags_opts,
            limits: &limits,
            cancel: &cancel,
            staging_dir: &staging,
        };
        let mut out = Vec::new();
        let res = registry.convert(
            fmt,
            AudioFormat::Wav,
            Box::new(Cursor::new(payload.to_vec())),
            &mut out,
            &ctx,
        );
        if let Err(err) = res {
            assert!(
                matches!(
                    err,
                    ToolkitError::MalformedAudio { .. }
                        | ToolkitError::NoAudioTrack { .. }
                        | ToolkitError::UnsupportedAudioFormat
                        | ToolkitError::UnsupportedAudioCodec { .. }
                ),
                "unexpected tag-guard error for {fmt}: {err:?}"
            );
        }
    }

    let mut scheduler_requests = Vec::new();
    for format in AudioFormat::ALL {
        let payloads = per_format_cases
            .get(&format)
            .expect("cases defined for every AudioFormat");
        let target = if format == AudioFormat::Wav {
            AudioFormat::Flac
        } else {
            AudioFormat::Wav
        };

        for (idx, payload) in payloads.iter().enumerate() {
            let _ = detect_audio_format_from_bytes(payload, None);
            let _ = probe_audio_header_from_bytes(payload, None);

            let staging = TempJobDir::in_root(&staging_root, "malformed-direct")
                .expect("create staging dir");
            let ctx = AudioConversionContext {
                options: &options,
                limits: &limits,
                cancel: &cancel,
                staging_dir: &staging,
            };
            let mut out = Vec::new();
            let Err(err) = registry.convert(
                format,
                target,
                Box::new(Cursor::new(payload.to_vec())),
                &mut out,
                &ctx,
            ) else {
                panic!(
                    "expected error for malformed {format} case {idx} (len={})",
                    payload.len()
                );
            };
            assert!(
                matches!(
                    err,
                    ToolkitError::MalformedAudio { .. }
                        | ToolkitError::NoAudioTrack { .. }
                        | ToolkitError::UnsupportedAudioFormat
                        | ToolkitError::UnsupportedAudioCodec { .. }
                ),
                "unexpected error variant for {format} case {idx}: {err:?}"
            );
        }

        // Write one mutated payload per format to exercise full JobScheduler error classification.
        let sample = payloads[4];
        let ext = format.primary_extension();
        let file_path = work.path().join(format!("corrupt-{ext}.{ext}"));
        fs::write(&file_path, sample).expect("write corrupt fixture");
        scheduler_requests.push(audio_request(
            &format!("bad-{ext}"),
            &file_path,
            Some(format),
            target,
            Some(&output_dir),
            options.clone(),
        ));
    }

    let scheduler = make_scheduler(registry, 4, staging_root.clone());
    let (log, cb) = make_event_log();
    let job_ids = scheduler.submit_audio_batch(scheduler_requests, cb);
    let events = wait_for_terminal(&log, AudioFormat::ALL.len(), Duration::from_secs(30));
    assert_eq!(scheduler.active_job_count(), 0);

    for job_id in &job_ids {
        assert!(
            events.iter().any(|e| matches!(
                e,
                JobProgressEvent::Failed {
                    job_id: id,
                    error_code: JobErrorCode::MalformedAudio
                        | JobErrorCode::NoAudioTrack
                        | JobErrorCode::UnsupportedFormat
                        | JobErrorCode::UnsupportedAudioCodec,
                    ..
                } if id == job_id
            )),
            "expected classified failure for {job_id}, got: {events:?}"
        );
    }

    assert_no_tmp_files(&output_dir);
    assert_staging_empty(&staging_root);
}
