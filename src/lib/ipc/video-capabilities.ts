import { invoke, isTauri } from "@tauri-apps/api/core";
import type { MatrixRuntime } from "./capabilities";
import type { ConversionOptionSpec } from "@/lib/types/conversion";
import type {
  VideoCapabilityMatrix,
  VideoConversionPair,
  VideoFormat,
  VideoFormatInfo,
} from "@/lib/types/video";

const PREVIEW_VIDEO_FORMATS: VideoFormatInfo[] = [
  {
    id: "mp4",
    code: "MP4",
    displayName: "MPEG-4 Video Container",
    role: "two_way",
    primaryExtension: "mp4",
    extensions: ["mp4", "m4v"],
    isOutputSupported: true,
    supportsAudio: true,
    supportsStreamCopy: true,
    defaultTarget: "webm",
  },
  {
    id: "mkv",
    code: "MKV",
    displayName: "Matroska Multimedia Container",
    role: "two_way",
    primaryExtension: "mkv",
    extensions: ["mkv"],
    isOutputSupported: true,
    supportsAudio: true,
    supportsStreamCopy: true,
    defaultTarget: "mp4",
  },
  {
    id: "webm",
    code: "WEBM",
    displayName: "WebM Open Web Media",
    role: "two_way",
    primaryExtension: "webm",
    extensions: ["webm"],
    isOutputSupported: true,
    supportsAudio: true,
    supportsStreamCopy: true,
    defaultTarget: "mp4",
  },
  {
    id: "mov",
    code: "MOV",
    displayName: "Apple QuickTime Movie",
    role: "two_way",
    primaryExtension: "mov",
    extensions: ["mov", "qt"],
    isOutputSupported: true,
    supportsAudio: true,
    supportsStreamCopy: true,
    defaultTarget: "mp4",
  },
  {
    id: "avi",
    code: "AVI",
    displayName: "Audio Video Interleave",
    role: "two_way",
    primaryExtension: "avi",
    extensions: ["avi"],
    isOutputSupported: true,
    supportsAudio: true,
    supportsStreamCopy: false,
    defaultTarget: "mp4",
  },
  {
    id: "gif",
    code: "GIF",
    displayName: "Animated GIF (GIF89a)",
    role: "two_way",
    primaryExtension: "gif",
    extensions: ["gif"],
    isOutputSupported: true,
    supportsAudio: false,
    supportsStreamCopy: false,
    defaultTarget: "mp4",
  },
  {
    id: "ts",
    code: "TS",
    displayName: "MPEG Transport Stream / AVCHD",
    role: "input_only",
    primaryExtension: "ts",
    extensions: ["ts", "mts", "m2ts"],
    isOutputSupported: false,
    supportsAudio: true,
    supportsStreamCopy: true,
    defaultTarget: "mp4",
  },
  {
    id: "flv",
    code: "FLV",
    displayName: "Flash Video / RTMP Recording",
    role: "input_only",
    primaryExtension: "flv",
    extensions: ["flv", "f4v"],
    isOutputSupported: false,
    supportsAudio: true,
    supportsStreamCopy: true,
    defaultTarget: "mp4",
  },
  {
    id: "3gp",
    code: "3GP",
    displayName: "3GPP Mobile Video",
    role: "input_only",
    primaryExtension: "3gp",
    extensions: ["3gp", "3g2"],
    isOutputSupported: false,
    supportsAudio: true,
    supportsStreamCopy: true,
    defaultTarget: "mp4",
  },
];

function defaultOptionsForVideoTarget(
  target: VideoFormat,
): ConversionOptionSpec[] {
  const info = PREVIEW_VIDEO_FORMATS.find((fmt) => fmt.id === target);
  const options: ConversionOptionSpec[] = [
    {
      id: "quality",
      label: "Quality / Mode",
      kind: "select",
      defaultValue: "auto",
      allowedValues: ["auto", "high", "balanced", "compact"],
    },
    {
      id: "resolution",
      label: "Resolution",
      kind: "select",
      defaultValue: "original",
      allowedValues: ["original", "1080p", "720p", "480p", "360p"],
    },
    {
      id: "fps",
      label: "Frame rate",
      kind: "select",
      defaultValue: "original",
      allowedValues: ["original", "60", "30", "24", "15", "10"],
    },
    {
      id: "trim",
      label: "Trim clip",
      kind: "range",
      defaultValue: "",
      allowedValues: [],
    },
  ];

  if (info?.supportsAudio) {
    options.push({
      id: "muteAudio",
      label: "Remove audio",
      kind: "boolean",
      defaultValue: "false",
      allowedValues: ["true", "false"],
    });
  }

  if (target === "gif") {
    options.push({
      id: "gifLoop",
      label: "Loop GIF",
      kind: "boolean",
      defaultValue: "true",
      allowedValues: ["true", "false"],
    });
  }

  options.push({
    id: "stripMetadata",
    label: "Strip metadata & GPS",
    kind: "boolean",
    defaultValue: "true",
    allowedValues: ["true", "false"],
  });

  return options;
}

function buildPreviewVideoPairs(): VideoConversionPair[] {
  const twoWayTargets = PREVIEW_VIDEO_FORMATS.filter(
    (fmt) => fmt.isOutputSupported,
  );
  const pairs: VideoConversionPair[] = [];

  for (const source of PREVIEW_VIDEO_FORMATS) {
    for (const target of twoWayTargets) {
      if (source.id === target.id) {
        continue;
      }
      pairs.push({
        sourceFormat: source.id,
        targetFormat: target.id,
        sourceRole: source.role,
        engineTier: "embedded",
        configurableOptions: defaultOptionsForVideoTarget(target.id),
      });
    }
  }

  return pairs;
}

const PREVIEW_VIDEO_CAPABILITY_MATRIX: VideoCapabilityMatrix = {
  formats: PREVIEW_VIDEO_FORMATS,
  pairs: buildPreviewVideoPairs(),
};

export async function fetchVideoConversionMatrix(): Promise<VideoCapabilityMatrix> {
  return invoke<VideoCapabilityMatrix>("get_video_conversion_matrix");
}

export async function loadVideoConversionMatrix(): Promise<{
  matrix: VideoCapabilityMatrix;
  runtime: MatrixRuntime;
}> {
  if (isTauri()) {
    const matrix = await fetchVideoConversionMatrix();
    return { matrix, runtime: "tauri" };
  }

  return { matrix: PREVIEW_VIDEO_CAPABILITY_MATRIX, runtime: "preview" };
}
