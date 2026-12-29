import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import type { QueueItemStatus } from "@/features/documents/use-document-queue";
import {
  getSupportedVideoTargetFormats,
  getVideoFormatById,
  inferVideoFormatFromFilename,
  isVideoPairSupported,
  validateTrimInputs,
} from "@/lib/formats/video-helpers";
import type { MatrixRuntime } from "@/lib/ipc/capabilities";
import { cancelJob, cancelJobs } from "@/lib/ipc/conversion";
import { startVideoBatchConversion as startVideoBatchConversionIpc } from "@/lib/ipc/video-conversion";
import type { PickedVideoDescriptor } from "@/lib/platform/bridge";
import type {
  FormatRole,
  JobErrorCode,
  JobProgressEvent,
} from "@/lib/types/conversion";
import type {
  VideoBatchConversionRequest,
  VideoCapabilityMatrix,
  VideoConversionOptions,
  VideoFormat,
  VideoQualityPreset,
  VideoResolutionPreset,
} from "@/lib/types/video";

export type VideoFpsPreset = "original" | "60" | "30" | "24" | "15" | "10";

export interface VideoBatchOptionsState {
  quality: VideoQualityPreset;
  resolution: VideoResolutionPreset;
  fps: VideoFpsPreset;
  trimStartInput: string;
  trimEndInput: string;
  muteAudio: boolean;
  gifLoop: boolean;
  stripMetadata: boolean;
}

export const DEFAULT_VIDEO_OPTIONS_STATE: VideoBatchOptionsState = {
  quality: "auto",
  resolution: "original",
  fps: "original",
  trimStartInput: "",
  trimEndInput: "",
  muteAudio: false,
  gifLoop: true,
  stripMetadata: true,
};

export interface QueuedVideoItem {
  id: string;
  activeJobId: string | null;
  sourcePath: string;
  name: string;
  sizeBytes: number | null;
  parentDir: string | null;
  isNativeHandle: boolean;
  sourceFormat: VideoFormat;
  sourceRole: FormatRole;
  width: number | null;
  height: number | null;
  durationMs: number | null;
  fps: number | null;
  frameCount: number | null;
  videoCodec: string | null;
  audioCodec: string | null;
  hasAudioTrack: boolean | null;
  targetFormat: VideoFormat | null;
  status: QueueItemStatus;
  progress: number;
  stage: string;
  outputPath: string | null;
  outputSizeBytes: number | null;
  errorCode: JobErrorCode | null;
  errorMessage: string | null;
}

function createId(prefix: string): string {
  if (
    typeof crypto !== "undefined" &&
    typeof crypto.randomUUID === "function"
  ) {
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

export type BuildVideoOptionsResult =
  | { ok: true; options: VideoConversionOptions }
  | { ok: false; error: string };

export function buildVideoConversionOptions(
  state: VideoBatchOptionsState,
): BuildVideoOptionsResult {
  const trimValidation = validateTrimInputs(
    state.trimStartInput,
    state.trimEndInput,
  );
  if (!trimValidation.valid) {
    return { ok: false, error: trimValidation.error };
  }

  let fps: number | null = null;
  if (state.fps !== "original") {
    const parsed = Number.parseInt(state.fps, 10);
    if (Number.isFinite(parsed) && parsed > 0) {
      fps = parsed;
    }
  }

  return {
    ok: true,
    options: {
      quality: state.quality,
      resolution: state.resolution,
      fps,
      muteAudio: state.muteAudio,
      stripMetadata: state.stripMetadata,
      trim: trimValidation.trim,
      gifLoop: state.gifLoop,
    },
  };
}

export function useVideoQueue(
  matrix: VideoCapabilityMatrix,
  runtime: MatrixRuntime,
) {
  const [items, setItems] = useState<QueuedVideoItem[]>([]);
  const [options, setOptions] = useState<VideoBatchOptionsState>(
    DEFAULT_VIDEO_OPTIONS_STATE,
  );
  const [outputDirectory, setOutputDirectory] = useState<string | null>(null);
  const [droppedWarning, setDroppedWarning] = useState<string | null>(null);

  const itemsRef = useRef<QueuedVideoItem[]>(items);
  const optionsRef = useRef<VideoBatchOptionsState>(options);
  const jobToItemRef = useRef<Map<string, string>>(new Map());
  const mountedRef = useRef(true);

  itemsRef.current = items;
  optionsRef.current = options;

  const trimValidation = useMemo(
    () => validateTrimInputs(options.trimStartInput, options.trimEndInput),
    [options.trimStartInput, options.trimEndInput],
  );
  const trimError = trimValidation.valid ? null : trimValidation.error;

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
              stage: item.stage === "Canceling…" ? item.stage : event.stage,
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
    (files: PickedVideoDescriptor[]) => {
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
      const nextItems: QueuedVideoItem[] = [];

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
            : inferVideoFormatFromFilename(matrix, file.name);
        if (!detected) {
          skippedNames.push(file.name);
          continue;
        }

        const supportedTargets = getSupportedVideoTargetFormats(
          matrix,
          detected,
        );
        const sourceInfo = getVideoFormatById(matrix, detected);
        if (supportedTargets.length === 0 || !sourceInfo) {
          skippedNames.push(file.name);
          continue;
        }

        if (activePaths.has(file.path)) {
          continue;
        }
        activePaths.add(file.path);

        nextItems.push({
          id: createId("vid"),
          activeJobId: null,
          sourcePath: file.path,
          name: file.name,
          sizeBytes: file.sizeBytes,
          parentDir: file.parentDir,
          isNativeHandle: file.isNativeHandle,
          sourceFormat: detected,
          sourceRole: sourceInfo.role,
          width: file.width ?? null,
          height: file.height ?? null,
          durationMs: file.durationMs ?? null,
          fps: file.fps ?? null,
          frameCount: file.frameCount ?? null,
          videoCodec: file.videoCodec ?? null,
          audioCodec: file.audioCodec ?? null,
          hasAudioTrack:
            file.hasAudioTrack !== undefined ? file.hasAudioTrack : null,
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
    (id: string, target: VideoFormat) => {
      setItems((current) =>
        current.map((item) => {
          if (item.id !== id) {
            return item;
          }
          if (!isVideoPairSupported(matrix, item.sourceFormat, target)) {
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
    (target: VideoFormat) => {
      const targetInfo = getVideoFormatById(matrix, target);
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
        if (!isVideoPairSupported(matrix, item.sourceFormat, target)) {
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
            if (!isVideoPairSupported(matrix, item.sourceFormat, target)) {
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
    (patch: Partial<VideoBatchOptionsState>) => {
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
      (item): item is QueuedVideoItem & { targetFormat: VideoFormat } =>
        item.targetFormat !== null &&
        (item.status === "queued" ||
          item.status === "canceled" ||
          item.status === "error"),
    );
    if (toStart.length === 0) {
      return;
    }

    const builtOptions = buildVideoConversionOptions(optionsRef.current);
    if (!builtOptions.ok) {
      setDroppedWarning(builtOptions.error);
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
        "Selected video files do not have native local paths for conversion.",
      );
      return;
    }

    const jobAssignments = new Map<string, string>();
    const requests: VideoBatchConversionRequest[] = nativeItems.map((item) => {
      const jobId = createId("vid-job");
      jobAssignments.set(item.id, jobId);
      jobToItemRef.current.set(jobId, item.id);
      return {
        jobId,
        sourcePath: item.sourcePath,
        sourceFormat: item.sourceFormat,
        targetFormat: item.targetFormat,
        outputDir: outputDirectory,
        options: builtOptions.options,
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

    void startVideoBatchConversionIpc(requests, handleProgressEvent).catch(
      (err: unknown) => {
        const message =
          err instanceof Error
            ? err.message
            : "Unable to start batch video conversion.";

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
    trimError,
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
