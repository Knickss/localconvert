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
