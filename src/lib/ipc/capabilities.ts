import { invoke, isTauri } from "@tauri-apps/api/core";
import type {
  CapabilityMatrix,
  ConversionOptionSpec,
  ConversionPair,
  FormatInfo,
} from "@/lib/types/conversion";

export type MatrixRuntime = "tauri" | "preview";

const PDF_OPTIONS: ConversionOptionSpec[] = [
  {
    id: "pageSize",
    label: "Page size",
    kind: "select",
    defaultValue: "a4",
    allowedValues: ["a4", "letter"],
  },
];

const PREVIEW_FORMATS: FormatInfo[] = [
  {
    id: "pdf",
    code: "PDF",
    displayName: "Portable Document Format",
    role: "two_way",
    primaryExtension: "pdf",
    extensions: ["pdf"],
    isOutputSupported: true,
    defaultTarget: "docx",
  },
  {
    id: "docx",
    code: "DOCX",
    displayName: "Microsoft Word Open XML",
    role: "two_way",
    primaryExtension: "docx",
    extensions: ["docx"],
    isOutputSupported: true,
    defaultTarget: "pdf",
  },
  {
    id: "odt",
    code: "ODT",
    displayName: "OpenDocument Text",
    role: "two_way",
    primaryExtension: "odt",
    extensions: ["odt"],
    isOutputSupported: true,
    defaultTarget: "pdf",
  },
  {
    id: "rtf",
    code: "RTF",
    displayName: "Rich Text Format",
    role: "two_way",
    primaryExtension: "rtf",
    extensions: ["rtf"],
    isOutputSupported: true,
    defaultTarget: "pdf",
  },
  {
    id: "html",
    code: "HTML",
    displayName: "HyperText Markup Language",
    role: "two_way",
    primaryExtension: "html",
    extensions: ["html", "htm"],
    isOutputSupported: true,
    defaultTarget: "pdf",
  },
  {
    id: "md",
    code: "MD",
    displayName: "Markdown",
    role: "two_way",
    primaryExtension: "md",
    extensions: ["md", "markdown"],
    isOutputSupported: true,
    defaultTarget: "pdf",
  },
  {
    id: "txt",
    code: "TXT",
    displayName: "Plain Text",
    role: "two_way",
    primaryExtension: "txt",
    extensions: ["txt", "text"],
    isOutputSupported: true,
    defaultTarget: "pdf",
  },
  {
    id: "tex",
    code: "TEX",
    displayName: "LaTeX Source",
    role: "two_way",
    primaryExtension: "tex",
    extensions: ["tex", "latex"],
    isOutputSupported: true,
    defaultTarget: "pdf",
  },
  {
    id: "doc",
    code: "DOC",
    displayName: "Word 97–2003 Binary Document",
    role: "input_only",
    primaryExtension: "doc",
    extensions: ["doc"],
    isOutputSupported: false,
    defaultTarget: "pdf",
  },
  {
    id: "docm",
    code: "DOCM",
    displayName: "Word Macro-Enabled Open XML",
    role: "input_only",
    primaryExtension: "docm",
    extensions: ["docm"],
    isOutputSupported: false,
    defaultTarget: "pdf",
  },
  {
    id: "dotx",
    code: "DOTX",
    displayName: "Word Open XML Template",
    role: "input_only",
    primaryExtension: "dotx",
    extensions: ["dotx"],
    isOutputSupported: false,
    defaultTarget: "pdf",
  },
  {
    id: "pages",
    code: "PAGES",
    displayName: "Apple Pages Document",
    role: "input_only",
    primaryExtension: "pages",
    extensions: ["pages"],
    isOutputSupported: false,
    defaultTarget: "pdf",
  },
];

function buildPreviewPairs(): ConversionPair[] {
  const twoWayTargets = PREVIEW_FORMATS.filter((fmt) => fmt.isOutputSupported);
  const pairs: ConversionPair[] = [];

  for (const source of PREVIEW_FORMATS) {
    for (const target of twoWayTargets) {
      if (source.id === target.id) {
        continue;
      }
      pairs.push({
        sourceFormat: source.id,
        targetFormat: target.id,
        sourceRole: source.role,
        engineTier: "embedded",
        configurableOptions: target.id === "pdf" ? PDF_OPTIONS : [],
      });
    }
  }

  return pairs;
}

const PREVIEW_CAPABILITY_MATRIX: CapabilityMatrix = {
  formats: PREVIEW_FORMATS,
  pairs: buildPreviewPairs(),
};

export async function fetchConversionMatrix(): Promise<CapabilityMatrix> {
  return invoke<CapabilityMatrix>("get_conversion_matrix");
}

export async function loadConversionMatrix(): Promise<{
  matrix: CapabilityMatrix;
  runtime: MatrixRuntime;
}> {
  if (isTauri()) {
    const matrix = await fetchConversionMatrix();
    return { matrix, runtime: "tauri" };
  }

  return { matrix: PREVIEW_CAPABILITY_MATRIX, runtime: "preview" };
}
