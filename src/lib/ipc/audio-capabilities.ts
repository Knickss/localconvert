import { invoke, isTauri } from "@tauri-apps/api/core";
import type { MatrixRuntime } from "./capabilities";
import type {
  AudioCapabilityMatrix,
  AudioConversionPair,
  AudioFormat,
  AudioFormatInfo,
} from "@/lib/types/audio";
import type { ConversionOptionSpec } from "@/lib/types/conversion";

const PREVIEW_AUDIO_FORMATS: AudioFormatInfo[] = [
  {
    id: "mp3",
    code: "MP3",
    displayName: "MPEG Audio Layer III",
    role: "two_way",
    primaryExtension: "mp3",
    extensions: ["mp3"],
    isOutputSupported: true,
    isLossy: true,
    supportsBitDepth: false,
    isVideoContainer: false,
    defaultTarget: "wav",
  },
  {
    id: "wav",
    code: "WAV",
    displayName: "Waveform Audio File Format",
    role: "two_way",
    primaryExtension: "wav",
    extensions: ["wav", "wave"],
    isOutputSupported: true,
    isLossy: false,
    supportsBitDepth: true,
    isVideoContainer: false,
    defaultTarget: "flac",
  },
  {
    id: "flac",
    code: "FLAC",
    displayName: "Free Lossless Audio Codec",
    role: "two_way",
    primaryExtension: "flac",
    extensions: ["flac"],
    isOutputSupported: true,
    isLossy: false,
    supportsBitDepth: true,
    isVideoContainer: false,
    defaultTarget: "mp3",
  },
  {
    id: "m4a",
    code: "M4A",
    displayName: "MPEG-4 Audio Container",
    role: "two_way",
    primaryExtension: "m4a",
    extensions: ["m4a", "m4b"],
    isOutputSupported: true,
    isLossy: true,
    supportsBitDepth: false,
    isVideoContainer: false,
    defaultTarget: "mp3",
  },
  {
    id: "aac",
    code: "AAC",
    displayName: "Advanced Audio Coding (ADTS)",
    role: "two_way",
    primaryExtension: "aac",
    extensions: ["aac"],
    isOutputSupported: true,
    isLossy: true,
    supportsBitDepth: false,
    isVideoContainer: false,
    defaultTarget: "m4a",
  },
  {
    id: "ogg",
    code: "OGG",
    displayName: "Ogg Vorbis Audio",
    role: "two_way",
    primaryExtension: "ogg",
    extensions: ["ogg", "oga"],
    isOutputSupported: true,
    isLossy: true,
    supportsBitDepth: false,
    isVideoContainer: false,
    defaultTarget: "mp3",
  },
  {
    id: "opus",
    code: "OPUS",
    displayName: "Ogg Opus Audio",
    role: "two_way",
    primaryExtension: "opus",
    extensions: ["opus"],
    isOutputSupported: true,
    isLossy: true,
    supportsBitDepth: false,
    isVideoContainer: false,
    defaultTarget: "mp3",
  },
  {
    id: "aiff",
    code: "AIFF",
    displayName: "Audio Interchange File Format",
    role: "two_way",
    primaryExtension: "aiff",
    extensions: ["aiff", "aif", "aifc"],
    isOutputSupported: true,
    isLossy: false,
    supportsBitDepth: true,
    isVideoContainer: false,
    defaultTarget: "flac",
  },
  {
    id: "mp4",
    code: "MP4",
    displayName: "MPEG-4 Video (Audio Extract)",
    role: "input_only",
    primaryExtension: "mp4",
    extensions: ["mp4", "m4v"],
    isOutputSupported: false,
    isLossy: false,
    supportsBitDepth: false,
    isVideoContainer: true,
    defaultTarget: "mp3",
  },
  {
    id: "mov",
    code: "MOV",
    displayName: "Apple QuickTime Video (Audio Extract)",
    role: "input_only",
    primaryExtension: "mov",
    extensions: ["mov", "qt"],
    isOutputSupported: false,
    isLossy: false,
    supportsBitDepth: false,
    isVideoContainer: true,
    defaultTarget: "mp3",
  },
  {
    id: "mkv",
    code: "MKV",
    displayName: "Matroska Container (Audio Extract)",
    role: "input_only",
    primaryExtension: "mkv",
    extensions: ["mkv", "mka"],
    isOutputSupported: false,
    isLossy: false,
    supportsBitDepth: false,
    isVideoContainer: true,
    defaultTarget: "mp3",
  },
  {
    id: "webm",
    code: "WEBM",
    displayName: "WebM Media Container (Audio Extract)",
    role: "input_only",
    primaryExtension: "webm",
    extensions: ["webm"],
    isOutputSupported: false,
    isLossy: false,
    supportsBitDepth: false,
    isVideoContainer: true,
    defaultTarget: "mp3",
  },
];

function defaultOptionsForAudioTarget(
  target: AudioFormat,
): ConversionOptionSpec[] {
  const options: ConversionOptionSpec[] = [];
  const info = PREVIEW_AUDIO_FORMATS.find((fmt) => fmt.id === target);

  if (info?.isLossy) {
    if (target === "opus") {
      options.push({
        id: "bitrateKbps",
        label: "Bitrate",
        kind: "select",
        defaultValue: "128",
        allowedValues: ["64", "128", "192", "256"],
      });
    } else {
      options.push({
        id: "bitrateKbps",
        label: "Bitrate",
        kind: "select",
        defaultValue: "192",
        allowedValues: ["64", "128", "192", "256", "320"],
      });
    }
  }

  if (info?.supportsBitDepth) {
    options.push({
      id: "bitDepth",
      label: "Bit depth",
      kind: "select",
      defaultValue: "bit16",
      allowedValues:
        target === "wav"
          ? ["bit16", "bit24", "float32"]
          : ["bit16", "bit24"],
    });
  }

  options.push({
    id: "sampleRateHz",
    label: "Sample rate",
    kind: "select",
    defaultValue: "original",
    allowedValues: ["original", "48000", "44100", "24000", "16000"],
  });
  options.push({
    id: "channels",
    label: "Channels",
    kind: "select",
    defaultValue: "auto",
    allowedValues: ["auto", "stereo", "mono"],
  });
  options.push({
    id: "stripMetadata",
    label: "Strip ID3 & metadata tags",
    kind: "boolean",
    defaultValue: "true",
    allowedValues: ["true", "false"],
  });

  return options;
}

function buildPreviewAudioPairs(): AudioConversionPair[] {
  const twoWayTargets = PREVIEW_AUDIO_FORMATS.filter(
    (fmt) => fmt.isOutputSupported,
  );
  const pairs: AudioConversionPair[] = [];

  for (const source of PREVIEW_AUDIO_FORMATS) {
    for (const target of twoWayTargets) {
      if (source.id === target.id) {
        continue;
      }
      pairs.push({
        sourceFormat: source.id,
        targetFormat: target.id,
        sourceRole: source.role,
        engineTier: "embedded",
        configurableOptions: defaultOptionsForAudioTarget(target.id),
      });
    }
  }

  return pairs;
}

const PREVIEW_AUDIO_CAPABILITY_MATRIX: AudioCapabilityMatrix = {
  formats: PREVIEW_AUDIO_FORMATS,
  pairs: buildPreviewAudioPairs(),
};

export async function fetchAudioConversionMatrix(): Promise<AudioCapabilityMatrix> {
  return invoke<AudioCapabilityMatrix>("get_audio_conversion_matrix");
}

export async function loadAudioConversionMatrix(): Promise<{
  matrix: AudioCapabilityMatrix;
  runtime: MatrixRuntime;
}> {
  if (isTauri()) {
    const matrix = await fetchAudioConversionMatrix();
    return { matrix, runtime: "tauri" };
  }

  return { matrix: PREVIEW_AUDIO_CAPABILITY_MATRIX, runtime: "preview" };
}
