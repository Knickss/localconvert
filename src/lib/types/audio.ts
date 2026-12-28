import type {
  ConversionOptionSpec,
  EngineTier,
  FormatRole,
} from "./conversion";

export type AudioFormat =
  | "mp3"
  | "wav"
  | "flac"
  | "m4a"
  | "aac"
  | "ogg"
  | "opus"
  | "aiff"
  | "mp4"
  | "mov"
  | "mkv"
  | "webm";

export interface AudioFormatInfo {
  id: AudioFormat;
  code: string;
  displayName: string;
  role: FormatRole;
  primaryExtension: string;
  extensions: string[];
  isOutputSupported: boolean;
  isLossy: boolean;
  supportsBitDepth: boolean;
  isVideoContainer: boolean;
  defaultTarget: AudioFormat;
}

export interface AudioConversionPair {
  sourceFormat: AudioFormat;
  targetFormat: AudioFormat;
  sourceRole: FormatRole;
  engineTier: EngineTier;
  configurableOptions: ConversionOptionSpec[];
}

export interface AudioCapabilityMatrix {
  formats: AudioFormatInfo[];
  pairs: AudioConversionPair[];
}

export type AudioChannelMode = "auto" | "stereo" | "mono";

export type AudioBitDepth = "bit16" | "bit24" | "float32";

export interface AudioTrimRange {
  startMs: number | null;
  endMs: number | null;
}

export interface AudioConversionOptions {
  bitrateKbps: number;
  sampleRateHz: number | null;
  channels: AudioChannelMode;
  bitDepth: AudioBitDepth;
  stripMetadata: boolean;
  trim?: AudioTrimRange | null;
}

export interface AudioFileInspection {
  path: string;
  name: string;
  parentDir: string | null;
  sizeBytes: number | null;
  detectedFormat: AudioFormat | null;
  sourceRole: FormatRole | null;
  defaultTarget: AudioFormat | null;
  durationMs: number | null;
  sampleRateHz: number | null;
  channels: number | null;
  bitrateKbps: number | null;
  supported: boolean;
  isDirectory: boolean;
  error: string | null;
}

export interface AudioBatchConversionRequest {
  jobId: string;
  sourcePath: string;
  sourceFormat?: AudioFormat | null;
  targetFormat: AudioFormat;
  outputDir?: string | null;
  options?: AudioConversionOptions;
}
