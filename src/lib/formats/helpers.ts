import type {
  CapabilityMatrix,
  DocFormat,
  FormatInfo,
} from "@/lib/types/conversion";

export function getFormatById(
  matrix: CapabilityMatrix,
  id: DocFormat,
): FormatInfo | undefined {
  return matrix.formats.find((format) => format.id === id);
}

export function getSupportedTargetFormats(
  matrix: CapabilityMatrix,
  source: DocFormat,
): FormatInfo[] {
  const byId = new Map<DocFormat, FormatInfo>(
    matrix.formats.map((format) => [format.id, format]),
  );
  const seen = new Set<DocFormat>();
  const targets: FormatInfo[] = [];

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

export function getAllAllowedExtensions(matrix: CapabilityMatrix): string[] {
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

export function inferFormatFromFilename(
  matrix: CapabilityMatrix,
  filename: string,
): DocFormat | null {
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

export function isPairSupported(
  matrix: CapabilityMatrix,
  source: DocFormat,
  target: DocFormat,
): boolean {
  if (source === target) {
    return false;
  }
  return matrix.pairs.some(
    (pair) => pair.sourceFormat === source && pair.targetFormat === target,
  );
}

export function formatFileSize(bytes: number | null): string {
  if (bytes === null || !Number.isFinite(bytes) || bytes < 0) {
    return "—";
  }
  if (bytes < 1024) {
    return `${Math.round(bytes)} B`;
  }
  const units = ["KB", "MB", "GB", "TB"];
  let value = bytes / 1024;
  let unitIndex = 0;
  while (value >= 1024 && unitIndex < units.length - 1) {
    value /= 1024;
    unitIndex += 1;
  }
  const precision = value >= 100 ? 0 : 1;
  return `${value.toFixed(precision)} ${units[unitIndex]}`;
}

export function getPathBasename(filePath: string): string {
  const normalized = filePath.replace(/[/\\]+$/, "");
  const lastSeparator = Math.max(
    normalized.lastIndexOf("\\"),
    normalized.lastIndexOf("/"),
  );
  if (lastSeparator < 0) {
    return normalized;
  }
  return normalized.slice(lastSeparator + 1);
}

export function getPathParentDir(filePath: string): string | null {
  const normalized = filePath.replace(/[/\\]+$/, "");
  const lastSeparator = Math.max(
    normalized.lastIndexOf("\\"),
    normalized.lastIndexOf("/"),
  );
  if (lastSeparator < 0) {
    return null;
  }
  if (lastSeparator === 0) {
    return normalized[0] ?? null;
  }
  if (lastSeparator === 2 && /^[a-zA-Z]:/.test(normalized)) {
    return `${normalized.slice(0, 2)}\\`;
  }
  return normalized.slice(0, lastSeparator);
}
