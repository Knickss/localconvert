import { Channel, invoke } from "@tauri-apps/api/core";
import type { JobProgressEvent } from "@/lib/types/conversion";
import type {
  VideoBatchConversionRequest,
  VideoFileInspection,
} from "@/lib/types/video";

export async function inspectVideoFiles(
  paths: string[],
): Promise<VideoFileInspection[]> {
  if (paths.length === 0) {
    return [];
  }
  return invoke<VideoFileInspection[]>("inspect_video_files", { paths });
}

export async function startVideoBatchConversion(
  requests: VideoBatchConversionRequest[],
  onProgress: (event: JobProgressEvent) => void,
): Promise<string[]> {
  const channel = new Channel<JobProgressEvent>();
  channel.onmessage = onProgress;
  return invoke<string[]>("start_video_batch_conversion", {
    requests,
    onProgress: channel,
  });
}
