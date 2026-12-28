import { useCallback, useEffect, useRef, useState } from "react";

import type { QueueItemStatus } from "@/features/documents/use-document-queue";
import {
  getAudioFormatById,
  getSupportedAudioTargetFormats,
  inferAudioFormatFromFilename,
  isAudioPairSupported,
} from "@/lib/formats/audio-helpers";
import { startAudioBatchConversion as startAudioBatchConversionIpc } from "@/lib/ipc/audio-conversion";
import type { MatrixRuntime } from "@/lib/ipc/capabilities";
import { cancelJob, cancelJobs } from "@/lib/ipc/conversion";
import type { PickedAudioDescriptor } from "@/lib/platform/bridge";
import type {
  AudioBatchConversionRequest,
  AudioBitDepth,
  AudioCapabilityMatrix,
  AudioChannelMode,
  AudioConversionOptions,
  AudioFormat,
} from "@/lib/types/audio";
import type {
  FormatRole,
  JobErrorCode,
  JobProgressEvent,
} from "@/lib/types/conversion";

export type AudioBitratePreset = 64 | 128 | 192 | 256 | 320;
export type AudioSampleRatePreset =
  | "original"
  | "48000"
  | "44100"
  | "24000"
  | "16000";

export interface AudioBatchOptionsState {
  bitrateKbps: AudioBitratePreset;
  sampleRateHz: AudioSampleRatePreset;
  channels: AudioChannelMode;
  bitDepth: AudioBitDepth;
  stripMetadata: boolean;
}

export const DEFAULT_AUDIO_OPTIONS_STATE: AudioBatchOptionsState = {
  bitrateKbps: 192,
  sampleRateHz: "original",
  channels: "auto",
  bitDepth: "bit16",
  stripMetadata: true,
};

export interface QueuedAudioItem {
  id: string;
  activeJobId: string | null;
  sourcePath: string;
  name: string;
  sizeBytes: number | null;
  parentDir: string | null;
  isNativeHandle: boolean;
  sourceFormat: AudioFormat;
  sourceRole: FormatRole;
  durationMs: number | null;
  sampleRateHz: number | null;
  channels: number | null;
  bitrateKbps: number | null;
  targetFormat: AudioFormat | null;
  status: QueueItemStatus;
  progress: number;
  stage: string;
  outputPath: string | null;
  outputSizeBytes: number | null;
  errorCode: JobErrorCode | null;
  errorMessage: string | null;
}

function createId(prefix: string): string {
  if (typeof crypto !== "undefined" && typeof crypto.randomUUID === "function") {
    return `${prefix}-${crypto.randomUUID()}`;
  }
  return `${prefix}-${Date.now()}-${Math.random().toString(36).slice(2, 9)}`;
}

function formatSkippedList(names: string[]): string {
  if (names.length <= 3) {
    return names.join(", ");
  }
  return `${names.slice(0, 3).join(", ")} and ${names.length - 3} more`;
}

export function buildAudioConversionOptions(
  state: AudioBatchOptionsState,
): AudioConversionOptions {
  const rawBitrate = Number.isFinite(state.bitrateKbps)
    ? Math.round(state.bitrateKbps)
    : 192;
  const bitrateKbps = Math.min(320, Math.max(24, rawBitrate));

  let sampleRateHz: number | null = null;
  if (state.sampleRateHz !== "original") {
    const parsed = Number.parseInt(state.sampleRateHz, 10);
    if (Number.isFinite(parsed) && parsed > 0) {
      sampleRateHz = parsed;
    }
  }

  return {
    bitrateKbps,
    sampleRateHz,
    channels: state.channels,
    bitDepth: state.bitDepth,
    stripMetadata: state.stripMetadata,
  };
}

export function useAudioQueue(
  matrix: AudioCapabilityMatrix,
  runtime: MatrixRuntime,
) {
  const [items, setItems] = useState<QueuedAudioItem[]>([]);
  const [options, setOptions] = useState<AudioBatchOptionsState>(
    DEFAULT_AUDIO_OPTIONS_STATE,
  );
  const [outputDirectory, setOutputDirectory] = useState<string | null>(null);
  const [droppedWarning, setDroppedWarning] = useState<string | null>(null);

  const itemsRef = useRef<QueuedAudioItem[]>(items);
  const optionsRef = useRef<AudioBatchOptionsState>(options);
  const jobToItemRef = useRef<Map<string, string>>(new Map());
  const mountedRef = useRef(true);

  itemsRef.current = items;
  optionsRef.current = options;

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      const activeIds = Array.from(jobToItemRef.current.keys());
      jobToItemRef.current.clear();
      if (runtime === "tauri" && activeIds.length > 0) {
        void cancelJobs(activeIds).catch(() => {
          // App may already be tearing down.
        });
      }
    };
  }, [runtime]);

  const handleProgressEvent = useCallback((event: JobProgressEvent) => {
    if (!mountedRef.current) {
      return;
    }

    const itemId = jobToItemRef.current.get(event.jobId);
    if (!itemId) {
      return;
    }

    if (
      event.kind === "completed" ||
      event.kind === "failed" ||
      event.kind === "canceled"
    ) {
      jobToItemRef.current.delete(event.jobId);
    }

    setItems((current) =>
      current.map((item) => {
        if (item.id !== itemId || item.activeJobId !== event.jobId) {
          return item;
        }

        switch (event.kind) {
          case "queued":
            return {
              ...item,
              status: "converting",
              progress: Math.max(item.progress, 2),
              stage: "Queued…",
              errorCode: null,
              errorMessage: null,
            };
          case "running":
            return {
              ...item,
              status: "converting",
              progress: Math.min(99, Math.max(item.progress, event.percent)),
              stage:
                item.stage === "Canceling…" ? item.stage : event.stage,
            };
          case "completed":
            return {
              ...item,
              activeJobId: null,
              status: "completed",
              progress: 100,
              stage: "Completed",
              outputPath: event.outputPath,
              outputSizeBytes: event.outputSize,
              errorCode: null,
              errorMessage: null,
            };
          case "failed":
            return {
              ...item,
              activeJobId: null,
              status: "error",
              progress: 0,
              stage: "Failed",
              outputPath: null,
              outputSizeBytes: null,
              errorCode: event.errorCode,
              errorMessage: event.message,
            };
          case "canceled":
            return {
              ...item,
              activeJobId: null,
              status: "canceled",
              progress: 0,
              stage: "Canceled",
              outputPath: null,
              outputSizeBytes: null,
              errorCode: null,
              errorMessage: null,
            };
        }
      }),
    );
  }, []);

  const enqueueFiles = useCallback(
    (files: PickedAudioDescriptor[]) => {
      if (files.length === 0) {
        return;
      }

      const skippedNames: string[] = [];
      const skippedFolders: string[] = [];
      const rejectedReasons: Array<{ name: string; reason: string }> = [];
      const activePaths = new Set(
        itemsRef.current
          .filter((item) => item.status !== "completed")
          .map((item) => item.sourcePath),
      );
      const nextItems: QueuedAudioItem[] = [];

      for (const file of files) {
        if (file.isDirectory) {
          skippedFolders.push(file.name);
          continue;
        }

        if (file.supported === false) {
          if (
            file.inspectionError &&
            ((file.detectedFormat !== null &&
              file.detectedFormat !== undefined) ||
              !file.inspectionError.toLowerCase().includes("unsupported"))
          ) {
            rejectedReasons.push({
              name: file.name,
              reason: file.inspectionError,
            });
          } else {
            skippedNames.push(file.name);
          }
          continue;
        }

        const detected =
          file.detectedFormat !== undefined
            ? file.detectedFormat
            : inferAudioFormatFromFilename(matrix, file.name);
        if (!detected) {
          skippedNames.push(file.name);
          continue;
        }

        const supportedTargets = getSupportedAudioTargetFormats(
          matrix,
          detected,
        );
        const sourceInfo = getAudioFormatById(matrix, detected);
        if (supportedTargets.length === 0 || !sourceInfo) {
          skippedNames.push(file.name);
          continue;
        }

        if (activePaths.has(file.path)) {
          continue;
        }
        activePaths.add(file.path);

        nextItems.push({
          id: createId("aud"),
          activeJobId: null,
          sourcePath: file.path,
          name: file.name,
          sizeBytes: file.sizeBytes,
          parentDir: file.parentDir,
          isNativeHandle: file.isNativeHandle,
          sourceFormat: detected,
          sourceRole: sourceInfo.role,
          durationMs: file.durationMs ?? null,
          sampleRateHz: file.sampleRateHz ?? null,
          channels: file.channels ?? null,
          bitrateKbps: file.bitrateKbps ?? null,
          targetFormat: null,
          status: "queued",
          progress: 0,
          stage: "Ready",
          outputPath: null,
          outputSizeBytes: null,
          errorCode: null,
          errorMessage: null,
        });
      }

      if (nextItems.length > 0) {
        setItems((current) => [...current, ...nextItems]);
      }

      const warnings: string[] = [];
      if (skippedFolders.length > 0) {
        warnings.push(
          `Skipped folder(s): ${formatSkippedList(skippedFolders)}.`,
        );
      }
      if (rejectedReasons.length > 0) {
        const uniqueReasons = new Set(rejectedReasons.map((r) => r.reason));
        if (uniqueReasons.size === 1) {
          const singleReason = rejectedReasons[0]?.reason ?? "";
          const names = formatSkippedList(rejectedReasons.map((r) => r.name));
          warnings.push(`${singleReason} (${names})`);
        } else {
          const formatted = rejectedReasons
            .slice(0, 3)
            .map((entry) => `${entry.name}: ${entry.reason}`);
          if (rejectedReasons.length > 3) {
            formatted.push(`and ${rejectedReasons.length - 3} more`);
          }
          warnings.push(formatted.join(" "));
        }
      }
      if (skippedNames.length > 0) {
        warnings.push(
          `Skipped unsupported file(s): ${formatSkippedList(skippedNames)}.`,
        );
      }
      setDroppedWarning(warnings.length > 0 ? warnings.join(" ") : null);
    },
    [matrix],
  );

  const setTargetFormat = useCallback(
    (id: string, target: AudioFormat) => {
      setItems((current) =>
        current.map((item) => {
          if (item.id !== id) {
            return item;
          }
          if (!isAudioPairSupported(matrix, item.sourceFormat, target)) {
            return item;
          }
          if (item.status === "converting") {
            return item;
          }
          return {
            ...item,
            activeJobId: null,
            targetFormat: target,
            status: "queued",
            progress: 0,
            stage: "Ready",
            outputPath: null,
            outputSizeBytes: null,
            errorCode: null,
            errorMessage: null,
          };
        }),
      );
    },
    [matrix],
  );

  const setAllTargetFormat = useCallback(
    (target: AudioFormat) => {
      const targetInfo = getAudioFormatById(matrix, target);
      if (!targetInfo || !targetInfo.isOutputSupported) {
        return;
      }

      const currentItems = itemsRef.current;
      const pendingItems = currentItems.filter(
        (item) =>
          item.status === "queued" ||
          item.status === "canceled" ||
          item.status === "error",
      );
      const completedItems = currentItems.filter(
        (item) => item.status === "completed",
      );

      const usePendingPool = pendingItems.length > 0;
      const pool = usePendingPool ? pendingItems : completedItems;
      if (pool.length === 0) {
        return;
      }

      const poolIds = new Set(pool.map((item) => item.id));
      let appliedCount = 0;
      let skippedSameCount = 0;

      for (const item of pool) {
        if (!isAudioPairSupported(matrix, item.sourceFormat, target)) {
          if (item.sourceFormat === target) {
            skippedSameCount += 1;
          }
          continue;
        }
        if (!usePendingPool && item.targetFormat === target) {
          continue;
        }
        appliedCount += 1;
      }

      if (appliedCount > 0) {
        setItems((current) =>
          current.map((item) => {
            if (!poolIds.has(item.id) || item.status === "converting") {
              return item;
            }
            if (!isAudioPairSupported(matrix, item.sourceFormat, target)) {
              return item;
            }
            if (!usePendingPool && item.targetFormat === target) {
              return item;
            }
            return {
              ...item,
              activeJobId: null,
              targetFormat: target,
              status: "queued",
              progress: 0,
              stage: "Ready",
              outputPath: null,
              outputSizeBytes: null,
              errorCode: null,
              errorMessage: null,
            };
          }),
        );
      }

      if (skippedSameCount > 0 && appliedCount > 0) {
        setDroppedWarning(
          `Applied ${targetInfo.code} to ${appliedCount} ${appliedCount === 1 ? "file" : "files"}. Skipped ${skippedSameCount} already in ${targetInfo.code}.`,
        );
      } else {
        setDroppedWarning(null);
      }
    },
    [matrix],
  );

  const updateOptions = useCallback(
    (patch: Partial<AudioBatchOptionsState>) => {
      setOptions((current) => ({ ...current, ...patch }));
    },
    [],
  );

  const removeItem = useCallback(
    (id: string) => {
      const target = itemsRef.current.find((item) => item.id === id);
      if (target?.activeJobId) {
        const jobId = target.activeJobId;
        jobToItemRef.current.delete(jobId);
        if (runtime === "tauri") {
          void cancelJob(jobId).catch(() => {
            // Job may have already finished.
          });
        }
      }
      setItems((current) => current.filter((item) => item.id !== id));
    },
    [runtime],
  );

  const clearQueue = useCallback(() => {
    const activeIds = Array.from(jobToItemRef.current.keys());
    jobToItemRef.current.clear();
    if (runtime === "tauri" && activeIds.length > 0) {
      void cancelJobs(activeIds).catch(() => {
        // Ignore cleanup failure when no jobs remain.
      });
    }
    setItems([]);
    setDroppedWarning(null);
  }, [runtime]);

  const cancelItem = useCallback(
    (id: string) => {
      const target = itemsRef.current.find((item) => item.id === id);
      if (!target || target.status !== "converting" || !target.activeJobId) {
        return;
      }

      const jobId = target.activeJobId;
      setItems((current) =>
        current.map((item) => {
          if (item.id !== id || item.activeJobId !== jobId) {
            return item;
          }
          return {
            ...item,
            stage: "Canceling…",
          };
        }),
      );

      if (runtime === "tauri") {
        void cancelJob(jobId).catch(() => {
          // If cancel IPC fails, let terminal event settle the row.
        });
      }
    },
    [runtime],
  );

  const cancelAll = useCallback(() => {
    const activeIdList = Array.from(jobToItemRef.current.keys());
    if (activeIdList.length === 0) {
      return;
    }

    const activeIds = new Set(activeIdList);
    setItems((current) =>
      current.map((item) => {
        if (!item.activeJobId || !activeIds.has(item.activeJobId)) {
          return item;
        }
        return {
          ...item,
          stage: "Canceling…",
        };
      }),
    );

    if (runtime === "tauri") {
      void cancelJobs(activeIdList).catch(() => {
        // Let terminal events settle active rows.
      });
    }
  }, [runtime]);

  const startBatchConversion = useCallback(() => {
    const toStart = itemsRef.current.filter(
      (item): item is QueuedAudioItem & { targetFormat: AudioFormat } =>
        item.targetFormat !== null &&
        (item.status === "queued" ||
          item.status === "canceled" ||
          item.status === "error"),
    );
    if (toStart.length === 0) {
      return;
    }

    if (runtime !== "tauri") {
      setDroppedWarning(
        "Offline conversion runs in the LocalConvert desktop app.",
      );
      return;
    }

    const nativeItems = toStart.filter((item) => item.isNativeHandle);
    if (nativeItems.length === 0) {
      setDroppedWarning(
        "Selected audio files do not have native local paths for conversion.",
      );
      return;
    }

    const conversionOptions = buildAudioConversionOptions(optionsRef.current);
    const jobAssignments = new Map<string, string>();
    const requests: AudioBatchConversionRequest[] = nativeItems.map((item) => {
      const jobId = createId("aud-job");
      jobAssignments.set(item.id, jobId);
      jobToItemRef.current.set(jobId, item.id);
      return {
        jobId,
        sourcePath: item.sourcePath,
        sourceFormat: item.sourceFormat,
        targetFormat: item.targetFormat,
        outputDir: outputDirectory,
        options: conversionOptions,
      };
    });

    setDroppedWarning(null);
    setItems((current) =>
      current.map((item) => {
        const jobId = jobAssignments.get(item.id);
        if (!jobId) {
          return item;
        }
        return {
          ...item,
          activeJobId: jobId,
          status: "converting",
          progress: 0,
          stage: "Queued…",
          outputPath: null,
          outputSizeBytes: null,
          errorCode: null,
          errorMessage: null,
        };
      }),
    );

    void startAudioBatchConversionIpc(requests, handleProgressEvent).catch(
      (err: unknown) => {
        const message =
          err instanceof Error
            ? err.message
            : "Unable to start batch audio conversion.";

        const failedJobIds = new Set(jobAssignments.values());
        failedJobIds.forEach((jobId) => {
          jobToItemRef.current.delete(jobId);
        });

        if (!mountedRef.current) {
          return;
        }

        setItems((current) =>
          current.map((item) => {
            if (!item.activeJobId || !failedJobIds.has(item.activeJobId)) {
              return item;
            }
            return {
              ...item,
              activeJobId: null,
              status: "error",
              progress: 0,
              stage: "Failed",
              outputPath: null,
              outputSizeBytes: null,
              errorCode: "internal_error",
              errorMessage: message,
            };
          }),
        );
      },
    );
  }, [handleProgressEvent, outputDirectory, runtime]);

  const dismissWarning = useCallback(() => {
    setDroppedWarning(null);
  }, []);

  const isConverting = items.some((item) => item.status === "converting");
  const convertibleCount = items.filter(
    (item) =>
      item.targetFormat !== null &&
      (item.status === "queued" ||
        item.status === "canceled" ||
        item.status === "error"),
  ).length;
  const completedCount = items.filter(
    (item) => item.status === "completed",
  ).length;

  return {
    items,
    options,
    outputDirectory,
    droppedWarning,
    isConverting,
    convertibleCount,
    completedCount,
    enqueueFiles,
    setTargetFormat,
    setAllTargetFormat,
    updateOptions,
    removeItem,
    clearQueue,
    setOutputDirectory,
    startBatchConversion,
    cancelItem,
    cancelAll,
    dismissWarning,
  };
}
