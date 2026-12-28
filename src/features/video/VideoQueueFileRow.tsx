import { useMemo } from "react";
import {
  AlertCircle,
  ArrowRight,
  CheckCircle2,
  FolderOpen,
  X,
} from "lucide-react";

import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Progress } from "@/components/ui/progress";
import { Select, type SelectOption } from "@/components/ui/select";
import { formatFileSize, getPathBasename } from "@/lib/formats/helpers";
import {
  formatVideoRowMetadata,
  getSupportedVideoTargetFormats,
  getVideoFormatById,
} from "@/lib/formats/video-helpers";
import type { VideoCapabilityMatrix, VideoFormat } from "@/lib/types/video";
import { cn } from "@/lib/utils";

import type { QueuedVideoItem } from "./use-video-queue";

export interface VideoQueueFileRowProps {
  item: QueuedVideoItem;
  matrix: VideoCapabilityMatrix;
  onTargetChange: (id: string, target: VideoFormat) => void;
  onCancel: (id: string) => void;
  onRemove: (id: string) => void;
  onReveal: (path: string) => void;
}

export function VideoQueueFileRow({
  item,
  matrix,
  onTargetChange,
  onCancel,
  onRemove,
  onReveal,
}: VideoQueueFileRowProps) {
  const sourceFormatInfo = useMemo(
    () => getVideoFormatById(matrix, item.sourceFormat),
    [matrix, item.sourceFormat],
  );

  const targetOptions = useMemo<SelectOption<VideoFormat>[]>(() => {
    return getSupportedVideoTargetFormats(matrix, item.sourceFormat).map(
      (format) => ({
        value: format.id,
        label: format.code,
        description: format.displayName,
      }),
    );
  }, [matrix, item.sourceFormat]);

  const isInputOnly = item.sourceRole === "input_only";
  const isCanceling =
    item.status === "converting" && item.stage === "Canceling…";
  const canRevealOutput =
    item.status === "completed" &&
    item.outputPath !== null &&
    item.isNativeHandle;

  const metadataText = useMemo(
    () =>
      formatVideoRowMetadata({
        sourceFormat: item.sourceFormat,
        width: item.width,
        height: item.height,
        durationMs: item.durationMs,
        fps: item.fps,
        frameCount: item.frameCount,
        videoCodec: item.videoCodec,
        hasAudioTrack: item.hasAudioTrack,
        sizeBytes: item.sizeBytes,
      }),
    [
      item.durationMs,
      item.fps,
      item.frameCount,
      item.hasAudioTrack,
      item.height,
      item.sizeBytes,
      item.sourceFormat,
      item.videoCodec,
      item.width,
    ],
  );

  const completedSummary = useMemo(() => {
    if (!item.outputPath) {
      return item.stage;
    }
    const outputName = getPathBasename(item.outputPath);
    if (item.outputSizeBytes !== null) {
      return `Saved ${outputName} · ${formatFileSize(item.outputSizeBytes)}`;
    }
    return `Saved ${outputName}`;
  }, [item.outputPath, item.outputSizeBytes, item.stage]);

  return (
    <div className="flex flex-col gap-3 px-4 py-3.5 sm:px-5 lg:flex-row lg:items-center lg:justify-between">
      <div className="min-w-0 flex-1 space-y-1">
        <div className="flex flex-wrap items-center gap-2">
          <p
            title={item.name}
            className="max-w-full truncate text-sm font-medium text-foreground"
          >
            {item.name}
          </p>
          <Badge
            variant="outline"
            title={
              isInputOnly
                ? `${sourceFormatInfo?.displayName ?? item.sourceFormat.toUpperCase()} — Input-only rescue format`
                : sourceFormatInfo?.displayName
            }
            className={cn(
              "gap-1 px-2 py-0 font-mono text-[11px] font-medium uppercase",
              isInputOnly && "border-dashed text-muted-foreground",
            )}
          >
            <span>{sourceFormatInfo?.code ?? item.sourceFormat}</span>
            {isInputOnly && (
              <span className="font-sans text-[10px] font-normal normal-case tracking-normal opacity-80">
                Rescue
              </span>
            )}
          </Badge>
          <span className="font-mono text-xs text-muted-foreground">
            {metadataText}
          </span>
        </div>

        {item.status === "converting" && (
          <div className="max-w-sm space-y-1 pt-0.5">
            <Progress
              value={item.progress}
              ariaLabel={`Conversion progress for ${item.name}`}
            />
            <div className="flex items-center justify-between gap-2 text-xs text-muted-foreground">
              <span className="truncate">{item.stage}</span>
              <span className="shrink-0 font-mono">
                {Math.round(item.progress)}%
              </span>
            </div>
          </div>
        )}

        {item.status === "completed" && (
          <p
            title={item.outputPath ?? undefined}
            className="flex min-w-0 items-center gap-1.5 text-xs text-primary"
          >
            <CheckCircle2 className="h-3.5 w-3.5 shrink-0" aria-hidden="true" />
            <span className="truncate">{completedSummary}</span>
          </p>
        )}

        {item.status === "canceled" && (
          <p className="text-xs text-muted-foreground">Canceled</p>
        )}

        {item.status === "error" && (
          <p
            role="alert"
            className="flex items-start gap-1.5 text-xs leading-relaxed text-destructive"
          >
            <AlertCircle
              className="mt-0.5 h-3.5 w-3.5 shrink-0"
              aria-hidden="true"
            />
            <span className="break-words">
              {item.errorMessage ?? "Unable to convert video file."}
            </span>
          </p>
        )}
      </div>

      <div className="flex flex-wrap items-center justify-between gap-2 sm:justify-end">
        <div className="flex items-center gap-2">
          <ArrowRight
            className="hidden h-4 w-4 shrink-0 text-muted-foreground sm:block"
            aria-hidden="true"
          />
          <span className="text-xs text-muted-foreground sm:sr-only">
            Convert to
          </span>
          <Select<VideoFormat>
            value={item.targetFormat}
            onValueChange={(nextTarget) => onTargetChange(item.id, nextTarget)}
            options={targetOptions}
            placeholder="Select…"
            ariaLabel={`Convert ${item.name} to`}
            disabled={item.status === "converting"}
            className="w-[120px]"
          />
        </div>

        <div className="flex items-center gap-1.5">
          {item.status === "converting" && (
            <Button
              type="button"
              variant="outline"
              size="sm"
              disabled={isCanceling}
              onClick={() => onCancel(item.id)}
              className="min-h-11 sm:min-h-9"
            >
              {isCanceling ? "Canceling…" : "Cancel"}
            </Button>
          )}

          {item.status === "completed" && (
            <Button
              type="button"
              variant="outline"
              size="sm"
              disabled={!canRevealOutput}
              title={
                canRevealOutput
                  ? "Show converted video file in folder"
                  : "Available in the desktop app"
              }
              onClick={() => {
                if (item.outputPath) {
                  onReveal(item.outputPath);
                }
              }}
              className="min-h-11 gap-1.5 sm:min-h-9"
            >
              <FolderOpen className="h-3.5 w-3.5" aria-hidden="true" />
              <span>Show in Folder</span>
            </Button>
          )}

          {item.status !== "converting" && (
            <Button
              type="button"
              variant="outline"
              size="icon"
              onClick={() => onRemove(item.id)}
              aria-label={`Remove ${item.name}`}
              className="min-h-11 min-w-11 border-destructive/50 text-destructive hover:border-destructive hover:bg-destructive/15 hover:text-destructive sm:h-9 sm:w-9 sm:min-h-9 sm:min-w-9"
            >
              <X className="h-4 w-4" aria-hidden="true" />
            </Button>
          )}
        </div>
      </div>
    </div>
  );
}
