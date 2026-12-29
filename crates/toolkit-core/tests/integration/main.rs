// Consolidated integration test harness so Cargo links a single test binary
// instead of duplicating the full dependency graph across 16 separate executables.

mod audio_extraction_conversions;
mod audio_lossless_conversions;
mod audio_lossy_conversions;
mod audio_stress_hardening;
mod image_raster_conversions;
mod image_stress_hardening;
mod image_vector_modern_conversions;
mod job_scheduler;
mod office_rescue_conversions;
mod pdf_conversions;
mod text_markup_conversions;
mod video_container_remux;
mod video_h264_mjpeg_transcode;
mod video_legacy_containers;
mod video_stress_hardening;
mod video_webm_gif_conversions;
