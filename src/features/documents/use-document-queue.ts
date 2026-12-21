import { useCallback, useEffect, useRef, useState } from "react";

import {
  getFormatById,
  getSupportedTargetFormats,
  inferFormatFromFilename,
  isPairSupported,
} from "@/lib/formats/helpers";
import type { PickedFileDescriptor } from "@/lib/platform/bridge";
import type {
  CapabilityMatrix,
  DocFormat,
  FormatRole,
} from "@/lib/types/conversion";

export type QueueItemStatus =
  | "queued"
  | "converting"
  | "completed"
  | "canceled"
  | "error";

export interface QueuedDocumentItem {
  id: string;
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
  errorMessage: string | null;
}

const PREVIEW_TICK_MS = 140;
const PREVIEW_STEP_MIN = 18;
const PREVIEW_STEP_MAX = 26;

function createItemId(): string {
  if (typeof crypto !== "undefined" && typeof crypto.randomUUID === "function") {
    return crypto.randomUUID();
  }
  return `doc-${Date.now()}-${Math.random().toString(36).slice(2, 9)}`;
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

function getPreviewStage(progress: number): string {
  if (progress < 35) {
    return "Inspecting document…";
  }
  if (progress < 75) {
    return "Simulating conversion…";
  }
  return "Finalizing preview…";
}

export function useDocumentQueue(matrix: CapabilityMatrix) {
  const [items, setItems] = useState<QueuedDocumentItem[]>([]);
  const [outputDirectory, setOutputDirectory] = useState<string | null>(null);
  const [droppedWarning, setDroppedWarning] = useState<string | null>(null);
  const timersRef = useRef<Map<string, number>>(new Map());
  const itemsRef = useRef<QueuedDocumentItem[]>(items);

  itemsRef.current = items;

  const stopTimer = useCallback((id: string) => {
    const timerId = timersRef.current.get(id);
    if (timerId !== undefined) {
      window.clearInterval(timerId);
      timersRef.current.delete(id);
    }
  }, []);

  const stopAllTimers = useCallback(() => {
    timersRef.current.forEach((timerId) => {
      window.clearInterval(timerId);
    });
    timersRef.current.clear();
  }, []);

  useEffect(() => {
    return () => {
      stopAllTimers();
    };
  }, [stopAllTimers]);

  const enqueueFiles = useCallback(
    (files: PickedFileDescriptor[]) => {
      if (files.length === 0) {
        return;
      }

      const skippedNames: string[] = [];
      const activePaths = new Set(
        itemsRef.current
          .filter((item) => item.status !== "completed")
          .map((item) => item.sourcePath),
      );
      const nextItems: QueuedDocumentItem[] = [];

      for (const file of files) {
        const inferred = inferFormatFromFilename(matrix, file.name);
        if (!inferred) {
          skippedNames.push(file.name);
          continue;
        }
        const targetFormat = resolveDefaultTarget(matrix, inferred);
        const sourceInfo = getFormatById(matrix, inferred);
        if (!targetFormat || !sourceInfo) {
          skippedNames.push(file.name);
          continue;
        }
        if (activePaths.has(file.path)) {
          continue;
        }
        activePaths.add(file.path);

        nextItems.push({
          id: createItemId(),
          sourcePath: file.path,
          name: file.name,
          sizeBytes: file.sizeBytes,
          parentDir: file.parentDir,
          isNativeHandle: file.isNativeHandle,
          sourceFormat: inferred,
          sourceRole: sourceInfo.role,
          targetFormat,
          status: "queued",
          progress: 0,
          stage: "Ready",
          outputPath: null,
          errorMessage: null,
        });
      }

      if (nextItems.length > 0) {
        setItems((current) => [...current, ...nextItems]);
      }

      if (skippedNames.length > 0) {
        const previewList =
          skippedNames.length <= 3
            ? skippedNames.join(", ")
            : `${skippedNames.slice(0, 3).join(", ")} and ${skippedNames.length - 3} more`;
        setDroppedWarning(`Skipped unsupported file(s): ${previewList}.`);
      } else {
        setDroppedWarning(null);
      }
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
            targetFormat: target,
            status: "queued",
            progress: 0,
            stage: "Ready",
            outputPath: null,
            errorMessage: null,
          };
        }),
      );
    },
    [matrix],
  );

  const removeItem = useCallback(
    (id: string) => {
      stopTimer(id);
      setItems((current) => current.filter((item) => item.id !== id));
    },
    [stopTimer],
  );

  const clearQueue = useCallback(() => {
    stopAllTimers();
    setItems([]);
    setDroppedWarning(null);
  }, [stopAllTimers]);

  const cancelItem = useCallback(
    (id: string) => {
      stopTimer(id);
      setItems((current) =>
        current.map((item) => {
          if (item.id !== id || item.status !== "converting") {
            return item;
          }
          return {
            ...item,
            status: "canceled",
            stage: "Canceled",
          };
        }),
      );
    },
    [stopTimer],
  );

  const cancelAll = useCallback(() => {
    const activeIds = Array.from(timersRef.current.keys());
    if (activeIds.length === 0) {
      return;
    }
    const canceledSet = new Set(activeIds);
    stopAllTimers();
    setItems((current) =>
      current.map((item) => {
        if (!canceledSet.has(item.id) || item.status !== "converting") {
          return item;
        }
        return {
          ...item,
          status: "canceled",
          stage: "Canceled",
        };
      }),
    );
  }, [stopAllTimers]);

  // Phase 2 preview runner — replaced with live Rust JobScheduler IPC in Phase 6.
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

    const startIds = new Set(toStart.map((item) => item.id));
    setItems((current) =>
      current.map((item) => {
        if (!startIds.has(item.id)) {
          return item;
        }
        return {
          ...item,
          status: "converting",
          progress: 8,
          stage: getPreviewStage(8),
          outputPath: null,
          errorMessage: null,
        };
      }),
    );

    toStart.forEach((item, index) => {
      stopTimer(item.id);
      let currentProgress = 8;
      const step =
        PREVIEW_STEP_MIN +
        ((index * 5) % Math.max(1, PREVIEW_STEP_MAX - PREVIEW_STEP_MIN + 1));

      const timerId = window.setInterval(() => {
        currentProgress = Math.min(100, currentProgress + step);
        if (currentProgress >= 100) {
          stopTimer(item.id);
          setItems((current) =>
            current.map((entry) => {
              if (entry.id !== item.id || entry.status !== "converting") {
                return entry;
              }
              return {
                ...entry,
                status: "completed",
                progress: 100,
                stage: "Preview ready (engine wired in Phase 6)",
                outputPath: null,
                errorMessage: null,
              };
            }),
          );
          return;
        }

        const nextProgress = currentProgress;
        setItems((current) =>
          current.map((entry) => {
            if (entry.id !== item.id || entry.status !== "converting") {
              return entry;
            }
            return {
              ...entry,
              progress: nextProgress,
              stage: getPreviewStage(nextProgress),
            };
          }),
        );
      }, PREVIEW_TICK_MS);

      timersRef.current.set(item.id, timerId);
    });
  }, [stopTimer]);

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
