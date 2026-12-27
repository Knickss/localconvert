import { getPathBasename } from "./helpers";
import type {
  ImageCapabilityMatrix,
  ImageFormat,
  ImageFormatInfo,
} from "@/lib/types/image";

export function getImageFormatById(
  matrix: ImageCapabilityMatrix,
  id: ImageFormat,
): ImageFormatInfo | undefined {
  return matrix.formats.find((format) => format.id === id);
}

export function getSupportedImageTargetFormats(
  matrix: ImageCapabilityMatrix,
  source: ImageFormat,
): ImageFormatInfo[] {
  const byId = new Map<ImageFormat, ImageFormatInfo>(
    matrix.formats.map((format) => [format.id, format]),
  );
  const seen = new Set<ImageFormat>();
  const targets: ImageFormatInfo[] = [];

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

export function getOutputImageFormats(
  matrix: ImageCapabilityMatrix,
): ImageFormatInfo[] {
  return matrix.formats.filter((format) => format.isOutputSupported);
}

export function getAllAllowedImageExtensions(
  matrix: ImageCapabilityMatrix,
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

export function inferImageFormatFromFilename(
  matrix: ImageCapabilityMatrix,
  filename: string,
): ImageFormat | null {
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

export function isImagePairSupported(
  matrix: ImageCapabilityMatrix,
  source: ImageFormat,
  target: ImageFormat,
): boolean {
  if (source === target) {
    return false;
  }
  return matrix.pairs.some(
    (pair) => pair.sourceFormat === source && pair.targetFormat === target,
  );
}

export function formatPixelDimensions(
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
  return `${Math.round(width)} × ${Math.round(height)}`;
}
