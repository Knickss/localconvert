import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  AlertCircle,
  ArrowRight,
  AudioLines,
  FolderOpen,
  Plus,
  X,
} from "lucide-react";

import { Button } from "@/components/ui/button";
import { Select, type SelectOption } from "@/components/ui/select";
import {
  getAllAllowedAudioExtensions,
  getAudioFormatById,
  getOutputAudioFormats,
  isAudioPairSupported,
} from "@/lib/formats/audio-helpers";
import type { MatrixRuntime } from "@/lib/ipc/capabilities";
import { platformBridge, type Unsubscribe } from "@/lib/platform/bridge";
import type { AudioCapabilityMatrix, AudioFormat } from "@/lib/types/audio";
import { cn } from "@/lib/utils";

import { AudioOptionsPanel } from "./AudioOptionsPanel";
import { AudioQueueFileRow } from "./AudioQueueFileRow";
import { useAudioQueue } from "./use-audio-queue";

export interface AudioConversionWorkspaceProps {
  matrix: AudioCapabilityMatrix;
  runtime: MatrixRuntime;
  isActive?: boolean;
}

export function AudioConversionWorkspace({
  matrix,
  runtime,
  isActive = true,
}: AudioConversionWorkspaceProps) {
  const {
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
  } = useAudioQueue(matrix, runtime);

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
    () => getAllAllowedAudioExtensions(matrix),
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
      .subscribeAudioFileDrop((event) => {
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

  const handleSelectAudio = useCallback(async () => {
    setActionError(null);
    try {
      const picked = await platformBridge.pickAudioFiles(allowedExtensions);
      if (picked.length > 0) {
        enqueueFiles(picked);
      }
    } catch {
      setActionError("Unable to open the audio file picker. Please try again.");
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
  const inputOnlyCount = matrix.formats.length - coreCount;

  const hasLossyTarget = useMemo(
    () =>
      items.some(
        (item) =>
          item.targetFormat !== null &&
          Boolean(getAudioFormatById(matrix, item.targetFormat)?.isLossy),
      ),
    [items, matrix],
  );

  const hasLosslessDepthTarget = useMemo(
    () =>
      items.some(
        (item) =>
          item.targetFormat !== null &&
          Boolean(
            getAudioFormatById(matrix, item.targetFormat)?.supportsBitDepth,
          ),
      ),
    [items, matrix],
  );

  const hasNonWavLosslessTarget = useMemo(
    () =>
      items.some(
        (item) => item.targetFormat === "flac" || item.targetFormat === "aiff",
      ),
    [items],
  );

  const { setAllOptions, sharedSetAllTarget, canUseSetAll } = useMemo(() => {
    const outputFormats = getOutputAudioFormats(matrix);
    const nonConverting = items.filter((item) => item.status !== "converting");
    const pending = nonConverting.filter((item) => item.status !== "completed");
    const pool = pending.length > 0 ? pending : nonConverting;

    const optionsList: SelectOption<AudioFormat>[] = [];
    for (const format of outputFormats) {
      const compatibleCount = pool.filter((item) =>
        isAudioPairSupported(matrix, item.sourceFormat, format.id),
      ).length;
      if (compatibleCount === 0) {
        continue;
      }
      optionsList.push({
        value: format.id,
        label: format.code,
        description:
          compatibleCount < pool.length
            ? `${format.displayName} · ${compatibleCount} of ${pool.length} files`
            : format.displayName,
      });
    }

    let sharedTarget: AudioFormat | null = null;
    if (pool.length > 0) {
      const firstTarget = pool[0]?.targetFormat ?? null;
      if (
        firstTarget !== null &&
        pool.every((item) => item.targetFormat === firstTarget)
      ) {
        sharedTarget = firstTarget;
      }
    }

    return {
      setAllOptions: optionsList,
      sharedSetAllTarget: sharedTarget,
      canUseSetAll: nonConverting.length > 0 && optionsList.length > 0,
    };
  }, [items, matrix]);

  const noticeMessage = actionError ?? droppedWarning;
  const allRowsConverting =
    items.length > 0 && items.every((item) => item.status === "converting");

  return (
    <section aria-label="Audio conversion workspace" className="space-y-3">
      <div
        className={cn(
          "rounded-lg border bg-card transition-colors",
          isDraggingOver ? "border-primary bg-accent/30" : "border-border",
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
              <AudioLines className="h-5 w-5" aria-hidden="true" />
            </div>

            <h2 className="text-lg font-semibold tracking-tight text-foreground sm:text-xl">
              {isDraggingOver
                ? "Release audio files to add them"
                : "Select your audio to convert"}
            </h2>
            <p className="mt-1 text-sm text-muted-foreground">
              or drop audio or video files here to extract audio.
            </p>

            <Button
              type="button"
              size="lg"
              onClick={() => void handleSelectAudio()}
              className="mt-6 min-h-11 px-7"
            >
              Select Audio
            </Button>

            <p className="mt-4 text-xs text-muted-foreground">
              {matrix.formats.length} audio formats · {coreCount} two-way ·{" "}
              {inputOnlyCount} video-extract inputs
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

              <div className="flex flex-wrap items-center gap-2">
                {items.length >= 2 && (canUseSetAll || allRowsConverting) && (
                  <div className="flex items-center gap-2">
                    <span className="hidden text-xs text-muted-foreground sm:inline">
                      Set all to
                    </span>
                    <Select<AudioFormat>
                      value={sharedSetAllTarget}
                      onValueChange={setAllTargetFormat}
                      options={setAllOptions}
                      placeholder="Set all to…"
                      ariaLabel="Set target format for all compatible audio files"
                      disabled={!canUseSetAll}
                      className="w-[132px]"
                    />
                  </div>
                )}
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  onClick={() => void handleSelectAudio()}
                  className="min-h-11 gap-1.5 sm:min-h-9"
                >
                  <Plus className="h-3.5 w-3.5" aria-hidden="true" />
                  <span>Add more Audio</span>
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

            <AudioOptionsPanel
              options={options}
              onChange={updateOptions}
              hasLossyTarget={hasLossyTarget}
              hasLosslessDepthTarget={hasLosslessDepthTarget}
              hasNonWavLosslessTarget={hasNonWavLosslessTarget}
              disabled={isConverting}
            />

            <div className="divide-y">
              {items.map((item) => (
                <AudioQueueFileRow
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
                      "Each converted audio file is saved in the same folder as its original file."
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
