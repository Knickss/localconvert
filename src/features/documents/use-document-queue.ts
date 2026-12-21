import { useCallback, useEffect, useRef, useState } from "react";

import {
  getFormatById,
  getSupportedTargetFormats,
  inferFormatFromFilename,
  isPairSupported,
} from "@/lib/formats/helpers";
import type { MatrixRuntime } from "@/lib/ipc/capabilities";
import {
  cancelAllJobs,
  cancelJob,
  startBatchConversion as startBatchConversionIpc,
} from "@/lib/ipc/conversion";
import type { PickedFileDescriptor } from "@/lib/platform/bridge";
import type {
  BatchConversionRequest,
  CapabilityMatrix,
  DocFormat,
  FormatRole,
  JobErrorCode,
  JobProgressEvent,
} from "@/lib/types/conversion";

export type QueueItemStatus =
  | "queued"
  | "converting"
  | "completed"
  | "canceled"
  | "error";

export interface QueuedDocumentItem {
  id: string;
  activeJobId: string | null;
  sourcePath: string;
  name: string;
  sizeBytes: number | null;
  parentDir: string | null;
  isNativeHandle: boolean;
  sourceFormat: DocFormat;
  sourceRole: FormatRole;
  targetFormat: DocFormat;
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

function resolveDefaultTarget(
  matrix: CapabilityMatrix,
  sourceFormat: DocFormat,
): DocFormat | null {
  const formatInfo = getFormatById(matrix, sourceFormat);
  const supported = getSupportedTargetFormats(matrix, sourceFormat);
  if (supported.length === 0) {
    return null;
  }
  if (
    formatInfo &&
    supported.some((target) => target.id === formatInfo.defaultTarget)
  ) {
    return formatInfo.defaultTarget;
  }
  return supported[0]?.id ?? null;
}

function formatSkippedList(names: string[]): string {
  if (names.length <= 3) {
    return names.join(", ");
  }
  return `${names.slice(0, 3).join(", ")} and ${names.length - 3} more`;
}

export function useDocumentQueue(
  matrix: CapabilityMatrix,
  runtime: MatrixRuntime,
) {
  const [items, setItems] = useState<QueuedDocumentItem[]>([]);
  const [outputDirectory, setOutputDirectory] = useState<string | null>(null);
  const [droppedWarning, setDroppedWarning] = useState<string | null>(null);

  const itemsRef = useRef<QueuedDocumentItem[]>(items);
  const jobToItemRef = useRef<Map<string, string>>(new Map());
  const mountedRef = useRef(true);

  itemsRef.current = items;

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      if (runtime === "tauri" && jobToItemRef.current.size > 0) {
        jobToItemRef.current.clear();
        void cancelAllJobs().catch(() => {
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
    (files: PickedFileDescriptor[]) => {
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
      const nextItems: QueuedDocumentItem[] = [];

      for (const file of files) {
        if (file.isDirectory) {
          skippedFolders.push(file.name);
          continue;
        }

        const detected =
          file.detectedFormat !== undefined
            ? file.detectedFormat
            : inferFormatFromFilename(matrix, file.name);
        if (!detected) {
          skippedNames.push(file.name);
          continue;
        }

        const targetFormat = resolveDefaultTarget(matrix, detected);
        const sourceInfo = getFormatById(matrix, detected);
        if (!targetFormat || !sourceInfo) {
          skippedNames.push(file.name);
          continue;
        }

        if (activePaths.has(file.path)) {
          continue;
        }
        activePaths.add(file.path);

        nextItems.push({
          id: createId("doc"),
          activeJobId: null,
          sourcePath: file.path,
          name: file.name,
          sizeBytes: file.sizeBytes,
          parentDir: file.parentDir,
          isNativeHandle: file.isNativeHandle,
          sourceFormat: detected,
          sourceRole: sourceInfo.role,
          targetFormat,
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
    (id: string, target: DocFormat) => {
      setItems((current) =>
        current.map((item) => {
          if (item.id !== id) {
            return item;
          }
          if (!isPairSupported(matrix, item.sourceFormat, target)) {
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
    const hadActive = jobToItemRef.current.size > 0;
    jobToItemRef.current.clear();
    if (runtime === "tauri" && hadActive) {
      void cancelAllJobs().catch(() => {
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
    if (jobToItemRef.current.size === 0) {
      return;
    }

    const activeIds = new Set(jobToItemRef.current.keys());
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
      void cancelAllJobs().catch(() => {
        // Let terminal events settle active rows.
      });
    }
  }, [runtime]);

  const startBatchConversion = useCallback(() => {
    const toStart = itemsRef.current.filter(
      (item) =>
        item.status === "queued" ||
        item.status === "canceled" ||
        item.status === "error",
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
        "Selected files do not have native local paths for conversion.",
      );
      return;
    }

    const jobAssignments = new Map<string, string>();
    const requests: BatchConversionRequest[] = nativeItems.map((item) => {
      const jobId = createId("job");
      jobAssignments.set(item.id, jobId);
      jobToItemRef.current.set(jobId, item.id);
      return {
        jobId,
        sourcePath: item.sourcePath,
        sourceFormat: item.sourceFormat,
        targetFormat: item.targetFormat,
        outputDir: outputDirectory,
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

    void startBatchConversionIpc(requests, handleProgressEvent).catch(
      (err: unknown) => {
        const message =
          err instanceof Error
            ? err.message
            : "Unable to start batch conversion.";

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
      item.status === "queued" ||
      item.status === "canceled" ||
      item.status === "error",
  ).length;
  const completedCount = items.filter(
    (item) => item.status === "completed",
  ).length;

  return {
    items,
    outputDirectory,
    droppedWarning,
    isConverting,
    convertibleCount,
    completedCount,
    enqueueFiles,
    setTargetFormat,
    removeItem,
    clearQueue,
    setOutputDirectory,
    startBatchConversion,
    cancelItem,
    cancelAll,
    dismissWarning,
  };
}
