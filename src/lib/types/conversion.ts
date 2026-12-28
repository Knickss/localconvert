export type DocFormat =
  | "pdf"
  | "docx"
  | "odt"
  | "rtf"
  | "html"
  | "md"
  | "txt"
  | "tex"
  | "doc"
  | "docm"
  | "dotx"
  | "pages";

export type FormatRole = "two_way" | "input_only";

export type EngineTier = "embedded" | "desktop_ext";

export interface ConversionOptionSpec {
  id: string;
  label: string;
  kind: string;
  defaultValue: string;
  allowedValues: string[];
}

export interface FormatInfo {
  id: DocFormat;
  code: string;
  displayName: string;
  role: FormatRole;
  primaryExtension: string;
  extensions: string[];
  isOutputSupported: boolean;
  defaultTarget: DocFormat;
}

export interface ConversionPair {
  sourceFormat: DocFormat;
  targetFormat: DocFormat;
  sourceRole: FormatRole;
  engineTier: EngineTier;
  configurableOptions: ConversionOptionSpec[];
}

export interface CapabilityMatrix {
  formats: FormatInfo[];
  pairs: ConversionPair[];
}

export type PageSize = "a4" | "letter";

export interface ConversionOptions {
  pageSize: PageSize;
  marginPt: number;
}

export interface FileInspection {
  path: string;
  name: string;
  parentDir: string | null;
  sizeBytes: number | null;
  detectedFormat: DocFormat | null;
  sourceRole: FormatRole | null;
  defaultTarget: DocFormat | null;
  supported: boolean;
  isDirectory: boolean;
  error: string | null;
}

export interface BatchConversionRequest {
  jobId: string;
  sourcePath: string;
  sourceFormat?: DocFormat | null;
  targetFormat: DocFormat;
  outputDir?: string | null;
  options?: ConversionOptions;
}

export type JobErrorCode =
  | "encrypted_pdf"
  | "scanned_pdf_no_text_layer"
  | "unsupported_format"
  | "unsupported_conversion"
  | "malformed_document"
  | "image_dimensions_too_large"
  | "malformed_image"
  | "unsupported_image_feature"
  | "no_audio_track"
  | "malformed_audio"
  | "unsupported_audio_codec"
  | "audio_duration_too_long"
  | "audio_output_too_large"
  | "no_video_track"
  | "malformed_video"
  | "unsupported_video_codec"
  | "video_dimensions_too_large"
  | "video_duration_too_long"
  | "video_output_too_large"
  | "invalid_video_trim_range"
  | "io_error"
  | "internal_error";

export type JobProgressEvent =
  | { kind: "queued"; jobId: string }
  | { kind: "running"; jobId: string; percent: number; stage: string }
  | {
      kind: "completed";
      jobId: string;
      outputPath: string;
      outputSize: number;
    }
  | {
      kind: "failed";
      jobId: string;
      message: string;
      errorCode: JobErrorCode;
    }
  | { kind: "canceled"; jobId: string };
