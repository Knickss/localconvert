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
import {
  formatFileSize,
  getFormatById,
  getSupportedTargetFormats,
} from "@/lib/formats/helpers";
import type { CapabilityMatrix, DocFormat } from "@/lib/types/conversion";
import { cn } from "@/lib/utils";

import type { QueuedDocumentItem } from "./use-document-queue";

export interface QueueFileRowProps {
  item: QueuedDocumentItem;
  matrix: CapabilityMatrix;
  onTargetChange: (id: string, target: DocFormat) => void;
  onCancel: (id: string) => void;
  onRemove: (id: string) => void;
  onReveal: (path: string) => void;
}

export function QueueFileRow({
  item,
  matrix,
  onTargetChange,
  onCancel,
  onRemove,
  onReveal,
}: QueueFileRowProps) {
  const sourceFormatInfo = useMemo(
    () => getFormatById(matrix, item.sourceFormat),
    [matrix, item.sourceFormat],
  );

  const targetOptions = useMemo<SelectOption<DocFormat>[]>(() => {
    return getSupportedTargetFormats(matrix, item.sourceFormat).map(
      (format) => ({
        value: format.id,
        label: format.code,
        description: format.displayName,
      }),
    );
  }, [matrix, item.sourceFormat]);

  const isRescueInput = item.sourceRole === "input_only";
  const revealPath = item.outputPath ?? item.sourcePath;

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
              isRescueInput
                ? `${sourceFormatInfo?.displayName ?? item.sourceFormat.toUpperCase()} — Input-only rescue format`
                : sourceFormatInfo?.displayName
            }
            className={cn(
              "gap-1 px-2 py-0 font-mono text-[11px] font-medium uppercase",
              isRescueInput && "border-dashed text-muted-foreground",
            )}
          >
            <span>{sourceFormatInfo?.code ?? item.sourceFormat}</span>
            {isRescueInput && (
              <span className="font-sans text-[10px] font-normal normal-case tracking-normal opacity-80">
                Rescue
              </span>
            )}
          </Badge>
          <span className="text-xs text-muted-foreground">
            {formatFileSize(item.sizeBytes)}
          </span>
        </div>

        {item.status === "converting" && (
          <div className="max-w-sm space-y-1 pt-0.5">
            <Progress
              value={item.progress}
              ariaLabel={`Conversion progress for ${item.name}`}
            />
            <div className="flex items-center justify-between gap-2 text-xs text-muted-foreground">
              <span>{item.stage}</span>
              <span className="font-mono">{Math.round(item.progress)}%</span>
            </div>
          </div>
        )}

        {item.status === "completed" && (
          <p className="flex items-center gap-1.5 text-xs text-primary">
            <CheckCircle2 className="h-3.5 w-3.5 shrink-0" aria-hidden="true" />
            <span>{item.stage}</span>
          </p>
        )}

        {item.status === "canceled" && (
          <p className="text-xs text-muted-foreground">Canceled</p>
        )}

        {item.status === "error" && (
          <p className="flex items-center gap-1.5 text-xs text-destructive">
            <AlertCircle className="h-3.5 w-3.5 shrink-0" aria-hidden="true" />
            <span>{item.errorMessage ?? "Unable to convert file."}</span>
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
          <Select<DocFormat>
            value={item.targetFormat}
            onValueChange={(nextTarget) => onTargetChange(item.id, nextTarget)}
            options={targetOptions}
            ariaLabel={`Convert ${item.name} to`}
            disabled={item.status === "converting"}
            className="w-[116px]"
          />
        </div>

        <div className="flex items-center gap-1.5">
          {item.status === "converting" && (
            <Button
              type="button"
              variant="outline"
              size="sm"
              onClick={() => onCancel(item.id)}
              className="min-h-11 sm:min-h-9"
            >
              Cancel
            </Button>
          )}

          {item.status === "completed" && (
            <Button
              type="button"
              variant="outline"
              size="sm"
              disabled={!item.isNativeHandle}
              title={
                item.isNativeHandle
                  ? "Reveal file in folder (shows source file in Phase 2 preview)"
                  : "Available in the desktop app"
              }
              onClick={() => onReveal(revealPath)}
              className="min-h-11 gap-1.5 sm:min-h-9"
            >
              <FolderOpen className="h-3.5 w-3.5" aria-hidden="true" />
              <span>Show in Folder</span>
            </Button>
          )}

          {item.status !== "converting" && (
            <Button
              type="button"
              variant="ghost"
              size="icon"
              onClick={() => onRemove(item.id)}
              aria-label={`Remove ${item.name}`}
              className="min-h-11 min-w-11 text-muted-foreground hover:text-foreground sm:h-9 sm:w-9 sm:min-h-9 sm:min-w-9"
            >
              <X className="h-4 w-4" aria-hidden="true" />
            </Button>
          )}
        </div>
      </div>
    </div>
  );
}
