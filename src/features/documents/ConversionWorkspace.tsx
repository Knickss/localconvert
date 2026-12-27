import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  AlertCircle,
  ArrowRight,
  FileUp,
  FolderOpen,
  Plus,
  X,
} from "lucide-react";

import { Button } from "@/components/ui/button";
import { getAllAllowedExtensions } from "@/lib/formats/helpers";
import type { MatrixRuntime } from "@/lib/ipc/capabilities";
import { platformBridge, type Unsubscribe } from "@/lib/platform/bridge";
import type { CapabilityMatrix } from "@/lib/types/conversion";
import { cn } from "@/lib/utils";

import { QueueFileRow } from "./QueueFileRow";
import { useDocumentQueue } from "./use-document-queue";

export interface ConversionWorkspaceProps {
  matrix: CapabilityMatrix;
  runtime: MatrixRuntime;
  isActive?: boolean;
}

export function ConversionWorkspace({
  matrix,
  runtime,
  isActive = true,
}: ConversionWorkspaceProps) {
  const {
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
  } = useDocumentQueue(matrix, runtime);

  const [isDraggingOver, setIsDraggingOver] = useState(false);
  const [actionError, setActionError] = useState<string | null>(null);
  const enqueueFilesRef = useRef(enqueueFiles);
  const mountedRef = useRef(true);
  enqueueFilesRef.current = enqueueFiles;

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const allowedExtensions = useMemo(
    () => getAllAllowedExtensions(matrix),
    [matrix],
  );

  useEffect(() => {
    if (!isActive) {
      setIsDraggingOver(false);
      return;
    }

    let active = true;
    let unlisten: Unsubscribe | undefined;

    void platformBridge
      .subscribeFileDrop((event) => {
        if (!active) {
          return;
        }
        if (event.type === "enter") {
          setIsDraggingOver(true);
          return;
        }
        if (event.type === "leave") {
          setIsDraggingOver(false);
          return;
        }
        if (event.type === "drop") {
          setIsDraggingOver(false);
          if (mountedRef.current) {
            enqueueFilesRef.current(event.files);
          }
        }
      })
      .then((fn) => {
        if (!active) {
          fn();
          return;
        }
        unlisten = fn;
      })
      .catch(() => {
        // Ignore drag-drop registration errors in unsupported environments.
      });

    return () => {
      active = false;
      setIsDraggingOver(false);
      if (unlisten) {
        unlisten();
      }
    };
  }, [isActive]);

  const handleSelectFiles = useCallback(async () => {
    setActionError(null);
    try {
      const picked = await platformBridge.pickDocumentFiles(allowedExtensions);
      if (picked.length > 0) {
        enqueueFiles(picked);
      }
    } catch {
      setActionError("Unable to open the file picker. Please try again.");
    }
  }, [allowedExtensions, enqueueFiles]);

  const handleChooseOutputDirectory = useCallback(async () => {
    setActionError(null);
    try {
      const selected = await platformBridge.pickOutputDirectory(
        outputDirectory ?? undefined,
      );
      if (selected) {
        setOutputDirectory(selected);
      }
    } catch {
      setActionError("Unable to open the folder picker.");
    }
  }, [outputDirectory, setOutputDirectory]);

  const handleRevealOutput = useCallback(async (filePath: string) => {
    setActionError(null);
    const revealed = await platformBridge.revealOutputFile(filePath);
    if (!revealed) {
      setActionError("Unable to reveal this file in the system folder view.");
    }
  }, []);

  const coreCount = useMemo(
    () => matrix.formats.filter((format) => format.isOutputSupported).length,
    [matrix.formats],
  );
  const rescueCount = matrix.formats.length - coreCount;

  const noticeMessage = actionError ?? droppedWarning;

  return (
    <section
      aria-label="Document conversion workspace"
      className="space-y-3"
    >
      <div
        className={cn(
          "rounded-lg border bg-card transition-colors",
          isDraggingOver
            ? "border-primary bg-accent/30"
            : "border-border",
        )}
      >
        {items.length === 0 ? (
          <div className="flex flex-col items-center justify-center px-6 py-12 text-center sm:py-16">
            <div
              className={cn(
                "mb-4 flex h-12 w-12 items-center justify-center rounded-lg border bg-muted/60 text-muted-foreground transition-colors",
                isDraggingOver && "border-primary/50 bg-accent text-primary",
              )}
            >
              <FileUp className="h-5 w-5" aria-hidden="true" />
            </div>

            <h2 className="text-lg font-semibold tracking-tight text-foreground sm:text-xl">
              {isDraggingOver
                ? "Release files to add them"
                : "Select your file to convert"}
            </h2>
            <p className="mt-1 text-sm text-muted-foreground">
              or drop your files here.
            </p>

            <Button
              type="button"
              size="lg"
              onClick={() => void handleSelectFiles()}
              className="mt-6 min-h-11 px-7"
            >
              Select File
            </Button>

            <p className="mt-4 text-xs text-muted-foreground">
              {matrix.formats.length} document formats · {coreCount} two-way ·{" "}
              {rescueCount} rescue inputs
            </p>
          </div>
        ) : (
          <div>
            <div className="flex flex-wrap items-center justify-between gap-2 border-b px-4 py-3 sm:px-5">
              <div className="text-sm text-muted-foreground">
                <span className="font-medium text-foreground">
                  {items.length} {items.length === 1 ? "file" : "files"}
                </span>
                {completedCount > 0 && (
                  <span> · {completedCount} completed</span>
                )}
              </div>

              <div className="flex items-center gap-2">
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  onClick={() => void handleSelectFiles()}
                  className="min-h-11 gap-1.5 sm:min-h-9"
                >
                  <Plus className="h-3.5 w-3.5" aria-hidden="true" />
                  <span>Add more Files</span>
                </Button>
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  onClick={clearQueue}
                  className="min-h-11 sm:min-h-9"
                >
                  Clear
                </Button>
              </div>
            </div>

            <div className="divide-y">
              {items.map((item) => (
                <QueueFileRow
                  key={item.id}
                  item={item}
                  matrix={matrix}
                  onTargetChange={setTargetFormat}
                  onCancel={cancelItem}
                  onRemove={removeItem}
                  onReveal={(filePath) => void handleRevealOutput(filePath)}
                />
              ))}
            </div>

            <div className="flex flex-col gap-3 border-t bg-muted/20 px-4 py-3.5 sm:flex-row sm:items-center sm:justify-between sm:px-5">
              <div className="flex min-w-0 flex-wrap items-center gap-2.5">
                <span className="shrink-0 text-xs font-medium text-muted-foreground">
                  Save to
                </span>

                <div className="inline-flex min-h-11 max-w-full min-w-0 items-stretch overflow-hidden rounded-md border border-input bg-background sm:h-10 sm:min-h-10">
                  <div
                    title={
                      outputDirectory ??
                      "Each converted file is saved in the same folder as its original file."
                    }
                    className="flex min-w-0 items-center gap-2 px-3"
                  >
                    <FolderOpen
                      className="h-4 w-4 shrink-0 text-muted-foreground"
                      aria-hidden="true"
                    />
                    <span
                      className={cn(
                        "max-w-[260px] truncate text-xs font-medium text-foreground",
                        outputDirectory && "font-mono",
                      )}
                    >
                      {outputDirectory ?? "Same folder as original"}
                    </span>
                  </div>

                  <button
                    type="button"
                    disabled={runtime !== "tauri" || isConverting}
                    title={
                      runtime === "tauri"
                        ? "Choose a custom output folder"
                        : "Folder selection is available in the desktop app"
                    }
                    onClick={() => void handleChooseOutputDirectory()}
                    className="inline-flex shrink-0 items-center border-l border-input px-3 text-xs font-medium text-foreground transition-colors hover:bg-accent hover:text-accent-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring disabled:cursor-not-allowed disabled:opacity-50"
                  >
                    {outputDirectory ? "Change" : "Choose"}
                  </button>
                </div>

                {outputDirectory && (
                  <Button
                    type="button"
                    variant="outline"
                    size="sm"
                    disabled={isConverting}
                    onClick={() => setOutputDirectory(null)}
                    className="min-h-11 sm:h-10 sm:min-h-10"
                  >
                    Reset
                  </Button>
                )}
              </div>

              <div className="flex flex-wrap items-center justify-end gap-2">
                {isConverting && (
                  <Button
                    type="button"
                    variant="outline"
                    onClick={cancelAll}
                    className="min-h-11 w-full sm:w-auto sm:min-h-10"
                  >
                    Cancel all
                  </Button>
                )}
                {(!isConverting || convertibleCount > 0) && (
                  <Button
                    type="button"
                    disabled={convertibleCount === 0}
                    onClick={startBatchConversion}
                    className="min-h-11 w-full gap-2 px-6 sm:w-auto sm:min-h-10"
                  >
                    <span>Convert</span>
                    <ArrowRight className="h-4 w-4" aria-hidden="true" />
                  </Button>
                )}
              </div>
            </div>
          </div>
        )}
      </div>

      {noticeMessage && (
        <div
          role="status"
          className="flex items-center justify-between gap-3 rounded-md border bg-muted/40 px-3.5 py-2 text-xs text-foreground"
        >
          <span className="flex items-center gap-2">
            <AlertCircle
              className="h-3.5 w-3.5 shrink-0 text-muted-foreground"
              aria-hidden="true"
            />
            <span>{noticeMessage}</span>
          </span>
          <Button
            type="button"
            variant="ghost"
            size="icon"
            onClick={() => {
              setActionError(null);
              dismissWarning();
            }}
            aria-label="Dismiss notice"
            className="h-8 w-8 shrink-0"
          >
            <X className="h-3.5 w-3.5" aria-hidden="true" />
          </Button>
        </div>
      )}
    </section>
  );
}
