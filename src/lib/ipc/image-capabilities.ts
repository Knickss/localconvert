import { invoke, isTauri } from "@tauri-apps/api/core";
import type { MatrixRuntime } from "./capabilities";
import type { ConversionOptionSpec } from "@/lib/types/conversion";
import type {
  ImageCapabilityMatrix,
  ImageConversionPair,
  ImageFormat,
  ImageFormatInfo,
} from "@/lib/types/image";

const PREVIEW_IMAGE_FORMATS: ImageFormatInfo[] = [
  {
    id: "png",
    code: "PNG",
    displayName: "Portable Network Graphics",
    role: "two_way",
    primaryExtension: "png",
    extensions: ["png"],
    isOutputSupported: true,
    supportsLossyQuality: false,
    supportsAlpha: true,
    defaultTarget: "webp",
  },
  {
    id: "jpg",
    code: "JPG",
    displayName: "JPEG Image",
    role: "two_way",
    primaryExtension: "jpg",
    extensions: ["jpg", "jpeg", "jfif"],
    isOutputSupported: true,
    supportsLossyQuality: true,
    supportsAlpha: false,
    defaultTarget: "webp",
  },
  {
    id: "webp",
    code: "WEBP",
    displayName: "WebP Image",
    role: "two_way",
    primaryExtension: "webp",
    extensions: ["webp"],
    isOutputSupported: true,
    supportsLossyQuality: false,
    supportsAlpha: true,
    defaultTarget: "png",
  },
  {
    id: "avif",
    code: "AVIF",
    displayName: "AV1 Image File Format",
    role: "two_way",
    primaryExtension: "avif",
    extensions: ["avif"],
    isOutputSupported: true,
    supportsLossyQuality: true,
    supportsAlpha: true,
    defaultTarget: "png",
  },
  {
    id: "gif",
    code: "GIF",
    displayName: "Graphics Interchange Format",
    role: "two_way",
    primaryExtension: "gif",
    extensions: ["gif"],
    isOutputSupported: true,
    supportsLossyQuality: false,
    supportsAlpha: true,
    defaultTarget: "png",
  },
  {
    id: "bmp",
    code: "BMP",
    displayName: "Bitmap Image",
    role: "two_way",
    primaryExtension: "bmp",
    extensions: ["bmp", "dib"],
    isOutputSupported: true,
    supportsLossyQuality: false,
    supportsAlpha: true,
    defaultTarget: "png",
  },
  {
    id: "tiff",
    code: "TIFF",
    displayName: "Tagged Image File Format",
    role: "two_way",
    primaryExtension: "tiff",
    extensions: ["tiff", "tif"],
    isOutputSupported: true,
    supportsLossyQuality: false,
    supportsAlpha: true,
    defaultTarget: "png",
  },
  {
    id: "ico",
    code: "ICO",
    displayName: "Windows / Web Icon",
    role: "two_way",
    primaryExtension: "ico",
    extensions: ["ico"],
    isOutputSupported: true,
    supportsLossyQuality: false,
    supportsAlpha: true,
    defaultTarget: "png",
  },
  {
    id: "heic",
    code: "HEIC",
    displayName: "High Efficiency Image Container",
    role: "input_only",
    primaryExtension: "heic",
    extensions: ["heic", "heif"],
    isOutputSupported: false,
    supportsLossyQuality: false,
    supportsAlpha: true,
    defaultTarget: "jpg",
  },
  {
    id: "svg",
    code: "SVG",
    displayName: "Scalable Vector Graphics",
    role: "input_only",
    primaryExtension: "svg",
    extensions: ["svg", "svgz"],
    isOutputSupported: false,
    supportsLossyQuality: false,
    supportsAlpha: true,
    defaultTarget: "png",
  },
];

function defaultOptionsForImageTarget(
  target: ImageFormat,
): ConversionOptionSpec[] {
  const options: ConversionOptionSpec[] = [];

  if (target === "jpg" || target === "avif") {
    options.push({
      id: "quality",
      label: "Quality",
      kind: "number",
      defaultValue: target === "avif" ? "80" : "85",
      allowedValues: ["60", "75", "80", "85", "95"],
    });
  }

  if (target === "jpg" || target === "bmp") {
    options.push({
      id: "background",
      label: "Background fill",
      kind: "select",
      defaultValue: "#ffffff",
      allowedValues: ["#ffffff", "#000000"],
    });
  }

  if (target === "ico") {
    options.push({
      id: "icoPreset",
      label: "Icon sizes",
      kind: "select",
      defaultValue: "multi",
      allowedValues: ["multi", "single"],
    });
  }

  options.push({
    id: "resize",
    label: "Resize",
    kind: "select",
    defaultValue: "original",
    allowedValues: ["original", "fit_within", "scale_percent"],
  });
  options.push({
    id: "stripMetadata",
    label: "Strip EXIF & GPS metadata",
    kind: "boolean",
    defaultValue: "true",
    allowedValues: ["true", "false"],
  });

  return options;
}

function buildPreviewImagePairs(): ImageConversionPair[] {
  const twoWayTargets = PREVIEW_IMAGE_FORMATS.filter(
    (fmt) => fmt.isOutputSupported,
  );
  const pairs: ImageConversionPair[] = [];

  for (const source of PREVIEW_IMAGE_FORMATS) {
    for (const target of twoWayTargets) {
      if (source.id === target.id) {
        continue;
      }
      pairs.push({
        sourceFormat: source.id,
        targetFormat: target.id,
        sourceRole: source.role,
        engineTier: "embedded",
        configurableOptions: defaultOptionsForImageTarget(target.id),
      });
    }
  }

  return pairs;
}

const PREVIEW_IMAGE_CAPABILITY_MATRIX: ImageCapabilityMatrix = {
  formats: PREVIEW_IMAGE_FORMATS,
  pairs: buildPreviewImagePairs(),
};

export async function fetchImageConversionMatrix(): Promise<ImageCapabilityMatrix> {
  return invoke<ImageCapabilityMatrix>("get_image_conversion_matrix");
}

export async function loadImageConversionMatrix(): Promise<{
  matrix: ImageCapabilityMatrix;
  runtime: MatrixRuntime;
}> {
  if (isTauri()) {
    const matrix = await fetchImageConversionMatrix();
    return { matrix, runtime: "tauri" };
  }

  return { matrix: PREVIEW_IMAGE_CAPABILITY_MATRIX, runtime: "preview" };
}
