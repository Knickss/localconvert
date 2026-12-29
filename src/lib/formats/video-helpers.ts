import { formatFileSize, getPathBasename } from "./helpers";
import type {
  VideoCapabilityMatrix,
  VideoFormat,
  VideoFormatInfo,
  VideoTrimRange,
} from "@/lib/types/video";

export function getVideoFormatById(
  matrix: VideoCapabilityMatrix,
  id: VideoFormat,
): VideoFormatInfo | undefined {
  return matrix.formats.find((format) => format.id === id);
}

export function getSupportedVideoTargetFormats(
  matrix: VideoCapabilityMatrix,
  source: VideoFormat,
): VideoFormatInfo[] {
  const byId = new Map<VideoFormat, VideoFormatInfo>(
    matrix.formats.map((format) => [format.id, format]),
  );
  const seen = new Set<VideoFormat>();
  const targets: VideoFormatInfo[] = [];

  for (const pair of matrix.pairs) {
    if (pair.sourceFormat !== source || seen.has(pair.targetFormat)) {
      continue;
    }
    const targetFormat = byId.get(pair.targetFormat);
    if (targetFormat && targetFormat.isOutputSupported) {
      seen.add(targetFormat.id);
      targets.push(targetFormat);
    }
  }

  return targets;
}

export function getOutputVideoFormats(
  matrix: VideoCapabilityMatrix,
): VideoFormatInfo[] {
  return matrix.formats.filter((format) => format.isOutputSupported);
}

export function getAllAllowedVideoExtensions(
  matrix: VideoCapabilityMatrix,
): string[] {
  const unique = new Set<string>();
  for (const format of matrix.formats) {
    for (const ext of format.extensions) {
      const normalized = ext.trim().replace(/^\./, "").toLowerCase();
      if (normalized.length > 0) {
        unique.add(normalized);
      }
    }
  }
  return Array.from(unique);
}

export function inferVideoFormatFromFilename(
  matrix: VideoCapabilityMatrix,
  filename: string,
): VideoFormat | null {
  const basename = getPathBasename(filename);
  const dotIndex = basename.lastIndexOf(".");
  if (dotIndex < 0 || dotIndex === basename.length - 1) {
    return null;
  }
  const extension = basename.slice(dotIndex + 1).toLowerCase();
  const match = matrix.formats.find((format) =>
    format.extensions.some((ext) => ext.toLowerCase() === extension),
  );
  return match ? match.id : null;
}

export function isVideoPairSupported(
  matrix: VideoCapabilityMatrix,
  source: VideoFormat,
  target: VideoFormat,
): boolean {
  if (source === target) {
    return false;
  }
  return matrix.pairs.some(
    (pair) => pair.sourceFormat === source && pair.targetFormat === target,
  );
}

export type ParsedTimestampResult =
  | { ok: true; ms: number | null }
  | { ok: false; error: string };

export function parseTimestampToMs(input: string): ParsedTimestampResult {
  const trimmed = input.trim();
  if (trimmed === "") {
    return { ok: true, ms: null };
  }

  const parts = trimmed.split(":");
  if (parts.length > 3) {
    return {
      ok: false,
      error: "Use SS, MM:SS, or HH:MM:SS (e.g., 00:15 or 12.5).",
    };
  }

  let hours = 0;
  let minutes = 0;
  let seconds = 0;

  if (parts.length === 1) {
    const secPart = parts[0] ?? "";
    if (!/^\d+(?:\.\d+)?$/.test(secPart)) {
      return {
        ok: false,
        error: "Use SS, MM:SS, or HH:MM:SS (e.g., 00:15 or 12.5).",
      };
    }
    seconds = Number.parseFloat(secPart);
  } else if (parts.length === 2) {
    const minPart = parts[0] ?? "";
    const secPart = parts[1] ?? "";
    if (!/^\d+$/.test(minPart) || !/^\d{1,2}(?:\.\d+)?$/.test(secPart)) {
      return {
        ok: false,
        error: "Use MM:SS format (e.g., 01:30 or 00:12.5).",
      };
    }
    minutes = Number.parseInt(minPart, 10);
    seconds = Number.parseFloat(secPart);
    if (seconds >= 60) {
      return {
        ok: false,
        error: "Seconds must be less than 60.",
      };
    }
  } else {
    const hourPart = parts[0] ?? "";
    const minPart = parts[1] ?? "";
    const secPart = parts[2] ?? "";
    if (
      !/^\d+$/.test(hourPart) ||
      !/^\d{1,2}$/.test(minPart) ||
      !/^\d{1,2}(?:\.\d+)?$/.test(secPart)
    ) {
      return {
        ok: false,
        error: "Use HH:MM:SS format (e.g., 01:02:30).",
      };
    }
    hours = Number.parseInt(hourPart, 10);
    minutes = Number.parseInt(minPart, 10);
    seconds = Number.parseFloat(secPart);
    if (minutes >= 60) {
      return {
        ok: false,
        error: "Minutes must be less than 60.",
      };
    }
    if (seconds >= 60) {
      return {
        ok: false,
        error: "Seconds must be less than 60.",
      };
    }
  }

  const totalMs = Math.round(((hours * 60 + minutes) * 60 + seconds) * 1000);
  if (!Number.isSafeInteger(totalMs) || totalMs < 0) {
    return {
      ok: false,
      error: "Timestamp is out of range.",
    };
  }

  return { ok: true, ms: totalMs };
}

export type TrimValidationResult =
  | { valid: true; trim: VideoTrimRange | null; error: null }
  | { valid: false; trim: null; error: string };

export function validateTrimInputs(
  startInput: string,
  endInput: string,
): TrimValidationResult {
  const start = parseTimestampToMs(startInput);
  if (!start.ok) {
    return {
      valid: false,
      trim: null,
      error: `Invalid start time: ${start.error}`,
    };
  }

  const end = parseTimestampToMs(endInput);
  if (!end.ok) {
    return {
      valid: false,
      trim: null,
      error: `Invalid end time: ${end.error}`,
    };
  }

  if (start.ms === null && end.ms === null) {
    return { valid: true, trim: null, error: null };
  }

  if (start.ms === null && end.ms === 0) {
    return {
      valid: false,
      trim: null,
      error: "End time must be greater than 00:00.",
    };
  }

  if (start.ms !== null && end.ms !== null && end.ms <= start.ms) {
    return {
      valid: false,
      trim: null,
      error: "End time must be after start time.",
    };
  }

  return {
    valid: true,
    trim: {
      startMs: start.ms,
      endMs: end.ms,
    },
    error: null,
  };
}

export function formatVideoDuration(
  durationMs: number | null | undefined,
): string | null {
  if (
    durationMs === null ||
    durationMs === undefined ||
    !Number.isFinite(durationMs) ||
    durationMs < 0
  ) {
    return null;
  }

  if (durationMs > 0 && durationMs < 1000) {
    return `${(durationMs / 1000).toFixed(1)}s`;
  }

  const totalSeconds = Math.round(durationMs / 1000);
  const hours = Math.floor(totalSeconds / 3600);
  const minutes = Math.floor((totalSeconds % 3600) / 60);
  const seconds = totalSeconds % 60;

  if (hours > 0) {
    return `${hours}:${String(minutes).padStart(2, "0")}:${String(seconds).padStart(2, "0")}`;
  }
  return `${String(minutes).padStart(2, "0")}:${String(seconds).padStart(2, "0")}`;
}

export function formatVideoFps(fps: number | null | undefined): string | null {
  if (
    fps === null ||
    fps === undefined ||
    !Number.isFinite(fps) ||
    fps <= 0
  ) {
    return null;
  }

  if (Math.abs(fps - Math.round(fps)) < 0.05) {
    return `${Math.round(fps)} fps`;
  }
  return `${Number(fps.toFixed(2))} fps`;
}

export function formatVideoDimensions(
  width: number | null | undefined,
  height: number | null | undefined,
): string | null {
  if (
    width === null ||
    width === undefined ||
    height === null ||
    height === undefined ||
    !Number.isFinite(width) ||
    !Number.isFinite(height) ||
    width <= 0 ||
    height <= 0
  ) {
    return null;
  }
  return `${Math.round(width)}×${Math.round(height)}`;
}

export function formatVideoRowMetadata(meta: {
  sourceFormat?: VideoFormat;
  width?: number | null;
  height?: number | null;
  durationMs?: number | null;
  fps?: number | null;
  frameCount?: number | null;
  videoCodec?: string | null;
  hasAudioTrack?: boolean | null;
  sizeBytes: number | null;
}): string {
  const parts: string[] = [];
  const dimensions = formatVideoDimensions(meta.width, meta.height);
  const duration = formatVideoDuration(meta.durationMs);

  if (dimensions) {
    parts.push(dimensions);
  }
  if (duration) {
    parts.push(duration);
  }

  const isGif = meta.sourceFormat === "gif" || meta.videoCodec === "GIF";
  if (isGif) {
    if (
      meta.frameCount !== null &&
      meta.frameCount !== undefined &&
      Number.isFinite(meta.frameCount) &&
      meta.frameCount > 0
    ) {
      const frames = Math.round(meta.frameCount);
      parts.push(frames === 1 ? "1 frame" : `Animated · ${frames} frames`);
    } else {
      const fpsLabel = formatVideoFps(meta.fps);
      if (fpsLabel) {
        parts.push(fpsLabel);
      }
    }
  } else {
    const fpsLabel = formatVideoFps(meta.fps);
    if (fpsLabel) {
      parts.push(fpsLabel);
    }
    if (meta.videoCodec) {
      parts.push(meta.videoCodec);
    }
    if (meta.hasAudioTrack === false) {
      parts.push("Silent");
    }
  }

  if (meta.sizeBytes !== null || parts.length === 0) {
    parts.push(formatFileSize(meta.sizeBytes));
  }

  return parts.join(" · ");
}
