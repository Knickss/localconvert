import { useCallback, useEffect, useRef, useState } from "react";

import type { QueueItemStatus } from "@/features/documents/use-document-queue";
import {
  getImageFormatById,
  getSupportedImageTargetFormats,
  inferImageFormatFromFilename,
  isImagePairSupported,
} from "@/lib/formats/image-helpers";
import type { MatrixRuntime } from "@/lib/ipc/capabilities";
import { cancelJob, cancelJobs } from "@/lib/ipc/conversion";
import { startImageBatchConversion as startImageBatchConversionIpc } from "@/lib/ipc/image-conversion";
import type { PickedImageDescriptor } from "@/lib/platform/bridge";
import type {
  FormatRole,
  JobErrorCode,
  JobProgressEvent,
} from "@/lib/types/conversion";
import type {
  ImageBatchConversionRequest,
  ImageCapabilityMatrix,
  ImageConversionOptions,
  ImageFormat,
  ImageResizeMode,
  ImageResizeSpec,
} from "@/lib/types/image";

export type ImageBackgroundPreset = "white" | "black";

export interface ImageBatchOptionsState {
  quality: number;
  resizeMode: ImageResizeMode;
  maxWidth: string;
  maxHeight: string;
  doNotUpscale: boolean;
  scalePercent: number;
  background: ImageBackgroundPreset;
  stripMetadata: boolean;
  icoMultiSize: boolean;
}

export const DEFAULT_IMAGE_OPTIONS_STATE: ImageBatchOptionsState = {
  quality: 85,
  resizeMode: "original",
  maxWidth: "",
  maxHeight: "",
  doNotUpscale: true,
  scalePercent: 50,
  background: "white",
  stripMetadata: true,
  icoMultiSize: true,
};

export interface QueuedImageItem {
  id: string;
  activeJobId: string | null;
  sourcePath: string;
  name: string;
  sizeBytes: number | null;
  parentDir: string | null;
  isNativeHandle: boolean;
  sourceFormat: ImageFormat;
  sourceRole: FormatRole;
  width: number | null;
  height: number | null;
  targetFormat: ImageFormat | null;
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

function parsePositiveDimension(raw: string): number | null {
  const trimmed = raw.trim();
  if (!/^\d+$/.test(trimmed)) {
    return null;
  }
  const value = Number.parseInt(trimmed, 10);
  if (!Number.isFinite(value) || value <= 0) {
    return null;
  }
  return value;
}

export function buildImageConversionOptions(
  state: ImageBatchOptionsState,
): ImageConversionOptions {
  const rawQuality = Number.isFinite(state.quality)
    ? Math.round(state.quality)
    : 85;
  const quality = Math.min(100, Math.max(1, rawQuality));

  let resize: ImageResizeSpec;
  if (state.resizeMode === "fit_within") {
    const maxWidth = parsePositiveDimension(state.maxWidth);
    const maxHeight = parsePositiveDimension(state.maxHeight);
    if (maxWidth === null && maxHeight === null) {
      resize = { mode: "original" };
    } else {
      resize = {
        mode: "fit_within",
        maxWidth,
        maxHeight,
        doNotUpscale: state.doNotUpscale,
      };
    }
  } else if (state.resizeMode === "scale_percent") {
    const rawPercent = Number.isFinite(state.scalePercent)
      ? Math.round(state.scalePercent)
      : 100;
    resize = {
      mode: "scale_percent",
      percent: Math.min(400, Math.max(1, rawPercent)),
    };
  } else {
    resize = { mode: "original" };
  }

  return {
    quality,
    resize,
    background:
      state.background === "black"
        ? { r: 0, g: 0, b: 0 }
        : { r: 255, g: 255, b: 255 },
    stripMetadata: state.stripMetadata,
    icoMultiSize: state.icoMultiSize,
  };
}

export function useImageQueue(
  matrix: ImageCapabilityMatrix,
  runtime: MatrixRuntime,
) {
  const [items, setItems] = useState<QueuedImageItem[]>([]);
  const [options, setOptions] = useState<ImageBatchOptionsState>(
    DEFAULT_IMAGE_OPTIONS_STATE,
  );
  const [outputDirectory, setOutputDirectory] = useState<string | null>(null);
  const [droppedWarning, setDroppedWarning] = useState<string | null>(null);

  const itemsRef = useRef<QueuedImageItem[]>(items);
  const optionsRef = useRef<ImageBatchOptionsState>(options);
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
    (files: PickedImageDescriptor[]) => {
      if (files.length === 0) {
        return;
      }

      const skippedNames: string[] = [];
      const skippedFolders: string[] = [];
      const activePaths = new Set(
        itemsRef.current
          .filter((item) => item.status !== "completed")
          .map((item) => item.sourcePath),
      );
      const nextItems: QueuedImageItem[] = [];

      for (const file of files) {
        if (file.isDirectory) {
          skippedFolders.push(file.name);
          continue;
        }

        const detected =
          file.detectedFormat !== undefined
            ? file.detectedFormat
            : inferImageFormatFromFilename(matrix, file.name);
        if (!detected) {
          skippedNames.push(file.name);
          continue;
        }

        const supportedTargets = getSupportedImageTargetFormats(
          matrix,
          detected,
        );
        const sourceInfo = getImageFormatById(matrix, detected);
        if (supportedTargets.length === 0 || !sourceInfo) {
          skippedNames.push(file.name);
          continue;
        }

        if (activePaths.has(file.path)) {
          continue;
        }
        activePaths.add(file.path);

        nextItems.push({
          id: createId("img"),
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
    (id: string, target: ImageFormat) => {
      setItems((current) =>
        current.map((item) => {
          if (item.id !== id) {
            return item;
          }
          if (!isImagePairSupported(matrix, item.sourceFormat, target)) {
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
    (target: ImageFormat) => {
      const targetInfo = getImageFormatById(matrix, target);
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
        if (!isImagePairSupported(matrix, item.sourceFormat, target)) {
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
            if (!isImagePairSupported(matrix, item.sourceFormat, target)) {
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
          `Applied ${targetInfo.code} to ${appliedCount} ${appliedCount === 1 ? "image" : "images"}. Skipped ${skippedSameCount} already in ${targetInfo.code}.`,
        );
      } else {
        setDroppedWarning(null);
      }
    },
    [matrix],
  );

  const updateOptions = useCallback(
    (patch: Partial<ImageBatchOptionsState>) => {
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
      (item): item is QueuedImageItem & { targetFormat: ImageFormat } =>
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
        "Selected images do not have native local paths for conversion.",
      );
      return;
    }

    const conversionOptions = buildImageConversionOptions(optionsRef.current);
    const jobAssignments = new Map<string, string>();
    const requests: ImageBatchConversionRequest[] = nativeItems.map((item) => {
      const jobId = createId("img-job");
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

    void startImageBatchConversionIpc(requests, handleProgressEvent).catch(
      (err: unknown) => {
        const message =
          err instanceof Error
            ? err.message
            : "Unable to start batch image conversion.";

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
