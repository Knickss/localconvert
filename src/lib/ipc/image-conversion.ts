import { Channel, invoke } from "@tauri-apps/api/core";
import type { JobProgressEvent } from "@/lib/types/conversion";
import type {
  ImageBatchConversionRequest,
  ImageFileInspection,
} from "@/lib/types/image";

export async function inspectImageFiles(
  paths: string[],
): Promise<ImageFileInspection[]> {
  if (paths.length === 0) {
    return [];
  }
  return invoke<ImageFileInspection[]>("inspect_image_files", { paths });
}

export async function startImageBatchConversion(
  requests: ImageBatchConversionRequest[],
  onProgress: (event: JobProgressEvent) => void,
): Promise<string[]> {
  const channel = new Channel<JobProgressEvent>();
  channel.onmessage = onProgress;
  return invoke<string[]>("start_image_batch_conversion", {
    requests,
    onProgress: channel,
  });
}
