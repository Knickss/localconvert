import type {
  ConversionOptionSpec,
  EngineTier,
  FormatRole,
} from "./conversion";

export type ImageFormat =
  | "png"
  | "jpg"
  | "webp"
  | "avif"
  | "gif"
  | "bmp"
  | "tiff"
  | "ico"
  | "heic"
  | "svg";

export interface ImageFormatInfo {
  id: ImageFormat;
  code: string;
  displayName: string;
  role: FormatRole;
  primaryExtension: string;
  extensions: string[];
  isOutputSupported: boolean;
  supportsLossyQuality: boolean;
  supportsAlpha: boolean;
  defaultTarget: ImageFormat;
}

export interface ImageConversionPair {
  sourceFormat: ImageFormat;
  targetFormat: ImageFormat;
  sourceRole: FormatRole;
  engineTier: EngineTier;
  configurableOptions: ConversionOptionSpec[];
}

export interface ImageCapabilityMatrix {
  formats: ImageFormatInfo[];
  pairs: ImageConversionPair[];
}

export interface RgbColor {
  r: number;
  g: number;
  b: number;
}

export type ImageResizeMode = "original" | "fit_within" | "scale_percent";

export type ImageResizeSpec =
  | { mode: "original" }
  | {
      mode: "fit_within";
      maxWidth: number | null;
      maxHeight: number | null;
      doNotUpscale: boolean;
    }
  | { mode: "scale_percent"; percent: number };

export interface ImageConversionOptions {
  quality: number;
  resize: ImageResizeSpec;
  background: RgbColor;
  stripMetadata: boolean;
  icoMultiSize: boolean;
}

export interface ImageFileInspection {
  path: string;
  name: string;
  parentDir: string | null;
  sizeBytes: number | null;
  detectedFormat: ImageFormat | null;
  sourceRole: FormatRole | null;
  defaultTarget: ImageFormat | null;
  width: number | null;
  height: number | null;
  supported: boolean;
  isDirectory: boolean;
  error: string | null;
}

export interface ImageBatchConversionRequest {
  jobId: string;
  sourcePath: string;
  sourceFormat?: ImageFormat | null;
  targetFormat: ImageFormat;
  outputDir?: string | null;
  options?: ImageConversionOptions;
}
