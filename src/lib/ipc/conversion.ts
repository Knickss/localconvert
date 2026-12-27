import { Channel, invoke } from "@tauri-apps/api/core";
import type {
  BatchConversionRequest,
  FileInspection,
  JobProgressEvent,
} from "@/lib/types/conversion";

export async function inspectFiles(paths: string[]): Promise<FileInspection[]> {
  if (paths.length === 0) {
    return [];
  }
  return invoke<FileInspection[]>("inspect_files", { paths });
}

export async function startBatchConversion(
  requests: BatchConversionRequest[],
  onProgress: (event: JobProgressEvent) => void,
): Promise<string[]> {
  const channel = new Channel<JobProgressEvent>();
  channel.onmessage = onProgress;
  return invoke<string[]>("start_batch_conversion", {
    requests,
    onProgress: channel,
  });
}

export async function cancelJob(jobId: string): Promise<boolean> {
  return invoke<boolean>("cancel_job", { jobId });
}

export async function cancelJobs(jobIds: string[]): Promise<number> {
  if (jobIds.length === 0) {
    return 0;
  }
  return invoke<number>("cancel_jobs", { jobIds });
}

export async function cancelAllJobs(): Promise<number> {
  return invoke<number>("cancel_all_jobs");
}

export async function revealInFolder(path: string): Promise<void> {
  await invoke<void>("reveal_in_folder", { path });
}
