import { Channel, invoke } from "@tauri-apps/api/core";
import type {
  AudioBatchConversionRequest,
  AudioFileInspection,
} from "@/lib/types/audio";
import type { JobProgressEvent } from "@/lib/types/conversion";

export async function inspectAudioFiles(
  paths: string[],
): Promise<AudioFileInspection[]> {
  if (paths.length === 0) {
    return [];
  }
  return invoke<AudioFileInspection[]>("inspect_audio_files", { paths });
}

export async function startAudioBatchConversion(
  requests: AudioBatchConversionRequest[],
  onProgress: (event: JobProgressEvent) => void,
): Promise<string[]> {
  const channel = new Channel<JobProgressEvent>();
  channel.onmessage = onProgress;
  return invoke<string[]>("start_audio_batch_conversion", {
    requests,
    onProgress: channel,
  });
}
