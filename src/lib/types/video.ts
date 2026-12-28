import type {
  ConversionOptionSpec,
  EngineTier,
  FormatRole,
} from "./conversion";

export type VideoFormat =
  | "mp4"
  | "mkv"
  | "webm"
  | "mov"
  | "avi"
  | "gif"
  | "ts"
  | "flv"
  | "3gp";

export interface VideoFormatInfo {
  id: VideoFormat;
  code: string;
  displayName: string;
  role: FormatRole;
  primaryExtension: string;
  extensions: string[];
  isOutputSupported: boolean;
  supportsAudio: boolean;
  supportsStreamCopy: boolean;
  defaultTarget: VideoFormat;
}

export interface VideoConversionPair {
  sourceFormat: VideoFormat;
  targetFormat: VideoFormat;
  sourceRole: FormatRole;
  engineTier: EngineTier;
  configurableOptions: ConversionOptionSpec[];
}

export interface VideoCapabilityMatrix {
  formats: VideoFormatInfo[];
  pairs: VideoConversionPair[];
}

export type VideoQualityPreset = "auto" | "high" | "balanced" | "compact";

export type VideoResolutionPreset =
  | "original"
  | "1080p"
  | "720p"
  | "480p"
  | "360p";

export interface VideoTrimRange {
  startMs: number | null;
  endMs: number | null;
}

export interface VideoConversionOptions {
  quality: VideoQualityPreset;
  resolution: VideoResolutionPreset;
  fps: number | null;
  muteAudio: boolean;
  stripMetadata: boolean;
  trim: VideoTrimRange | null;
  gifLoop: boolean;
}

export interface VideoFileInspection {
  path: string;
  name: string;
  parentDir: string | null;
  sizeBytes: number | null;
  detectedFormat: VideoFormat | null;
  sourceRole: FormatRole | null;
  defaultTarget: VideoFormat | null;
  width: number | null;
  height: number | null;
  durationMs: number | null;
  fps: number | null;
  frameCount: number | null;
  videoCodec: string | null;
  audioCodec: string | null;
  hasAudioTrack: boolean;
  supported: boolean;
  isDirectory: boolean;
  error: string | null;
}

export interface VideoBatchConversionRequest {
  jobId: string;
  sourcePath: string;
  sourceFormat?: VideoFormat | null;
  targetFormat: VideoFormat;
  outputDir?: string | null;
  options?: VideoConversionOptions;
}
