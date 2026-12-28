import { formatFileSize, getPathBasename } from "./helpers";
import type {
  AudioCapabilityMatrix,
  AudioFormat,
  AudioFormatInfo,
} from "@/lib/types/audio";

export function getAudioFormatById(
  matrix: AudioCapabilityMatrix,
  id: AudioFormat,
): AudioFormatInfo | undefined {
  return matrix.formats.find((format) => format.id === id);
}

export function getSupportedAudioTargetFormats(
  matrix: AudioCapabilityMatrix,
  source: AudioFormat,
): AudioFormatInfo[] {
  const byId = new Map<AudioFormat, AudioFormatInfo>(
    matrix.formats.map((format) => [format.id, format]),
  );
  const seen = new Set<AudioFormat>();
  const targets: AudioFormatInfo[] = [];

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

export function getOutputAudioFormats(
  matrix: AudioCapabilityMatrix,
): AudioFormatInfo[] {
  return matrix.formats.filter((format) => format.isOutputSupported);
}

export function getAllAllowedAudioExtensions(
  matrix: AudioCapabilityMatrix,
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

export function inferAudioFormatFromFilename(
  matrix: AudioCapabilityMatrix,
  filename: string,
): AudioFormat | null {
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

export function isAudioPairSupported(
  matrix: AudioCapabilityMatrix,
  source: AudioFormat,
  target: AudioFormat,
): boolean {
  if (source === target) {
    return false;
  }
  return matrix.pairs.some(
    (pair) => pair.sourceFormat === source && pair.targetFormat === target,
  );
}

export function formatAudioDuration(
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
  const totalSeconds = Math.round(durationMs / 1000);
  const hours = Math.floor(totalSeconds / 3600);
  const minutes = Math.floor((totalSeconds % 3600) / 60);
  const seconds = totalSeconds % 60;

  if (hours > 0) {
    return `${hours}:${String(minutes).padStart(2, "0")}:${String(seconds).padStart(2, "0")}`;
  }
  return `${String(minutes).padStart(2, "0")}:${String(seconds).padStart(2, "0")}`;
}

export function formatSampleRate(
  sampleRateHz: number | null | undefined,
): string | null {
  if (
    sampleRateHz === null ||
    sampleRateHz === undefined ||
    !Number.isFinite(sampleRateHz) ||
    sampleRateHz <= 0
  ) {
    return null;
  }
  if (sampleRateHz >= 1000) {
    if (sampleRateHz % 1000 === 0) {
      return `${sampleRateHz / 1000} kHz`;
    }
    return `${Number((sampleRateHz / 1000).toFixed(2))} kHz`;
  }
  return `${Math.round(sampleRateHz)} Hz`;
}

export function formatChannels(
  channels: number | null | undefined,
): string | null {
  if (
    channels === null ||
    channels === undefined ||
    !Number.isFinite(channels) ||
    channels <= 0
  ) {
    return null;
  }
  const rounded = Math.round(channels);
  switch (rounded) {
    case 1:
      return "Mono";
    case 2:
      return "Stereo";
    case 6:
      return "5.1ch";
    case 8:
      return "7.1ch";
    default:
      return `${rounded}ch`;
  }
}

export function formatAudioRowMetadata(meta: {
  durationMs?: number | null;
  sampleRateHz?: number | null;
  channels?: number | null;
  sizeBytes: number | null;
}): string {
  const parts: string[] = [];
  const duration = formatAudioDuration(meta.durationMs);
  const sampleRate = formatSampleRate(meta.sampleRateHz);
  const channels = formatChannels(meta.channels);

  if (duration) {
    parts.push(duration);
  }
  if (sampleRate) {
    parts.push(sampleRate);
  }
  if (channels) {
    parts.push(channels);
  }
  if (meta.sizeBytes !== null || parts.length === 0) {
    parts.push(formatFileSize(meta.sizeBytes));
  }

  return parts.join(" · ");
}
