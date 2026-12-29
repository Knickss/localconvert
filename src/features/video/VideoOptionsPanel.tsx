import { useId, useMemo, useState } from "react";
import { ChevronDown, ChevronUp, SlidersHorizontal, X } from "lucide-react";

import { Button } from "@/components/ui/button";
import { Select, type SelectOption } from "@/components/ui/select";
import type {
  VideoQualityPreset,
  VideoResolutionPreset,
} from "@/lib/types/video";
import { cn } from "@/lib/utils";

import type { VideoBatchOptionsState, VideoFpsPreset } from "./use-video-queue";

const QUALITY_OPTIONS: SelectOption<VideoQualityPreset>[] = [
  { value: "auto", label: "Smart · Auto Remux" },
  { value: "high", label: "High Quality" },
  { value: "balanced", label: "Balanced" },
  { value: "compact", label: "Compact · Smaller File" },
];

const RESOLUTION_OPTIONS: SelectOption<VideoResolutionPreset>[] = [
  { value: "original", label: "Original size" },
  { value: "1080p", label: "1080p · Full HD" },
  { value: "720p", label: "720p · HD" },
  { value: "480p", label: "480p · SD" },
  { value: "360p", label: "360p · Compact" },
];

const FPS_OPTIONS: SelectOption<VideoFpsPreset>[] = [
  { value: "original", label: "Original" },
  { value: "60", label: "60 fps" },
  { value: "30", label: "30 fps" },
  { value: "24", label: "24 fps" },
  { value: "15", label: "15 fps" },
  { value: "10", label: "10 fps" },
];

function qualitySummaryLabel(quality: VideoQualityPreset): string {
  switch (quality) {
    case "auto":
      return "Smart remux";
    case "high":
      return "High quality";
    case "balanced":
      return "Balanced";
    case "compact":
      return "Compact";
  }
}

function resolutionSummaryLabel(resolution: VideoResolutionPreset): string {
  switch (resolution) {
    case "original":
      return "Original size";
    case "1080p":
    case "720p":
    case "480p":
    case "360p":
      return resolution;
  }
}

interface OptionSwitchProps {
  label: string;
  checked: boolean;
  disabled?: boolean;
  onToggle: () => void;
}

function OptionSwitch({
  label,
  checked,
  disabled = false,
  onToggle,
}: OptionSwitchProps) {
  return (
    <button
      type="button"
      role="switch"
      aria-checked={checked}
      disabled={disabled}
      onClick={onToggle}
      className="inline-flex min-h-11 w-full items-center justify-between gap-2.5 rounded-md border border-input bg-background px-3 text-xs font-medium text-foreground transition-colors hover:bg-muted/50 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2 focus-visible:ring-offset-background disabled:cursor-not-allowed disabled:opacity-50 sm:h-9 sm:min-h-9 sm:w-auto"
    >
      <span className="whitespace-nowrap">{label}</span>
      <span
        aria-hidden="true"
        className={cn(
          "relative inline-flex h-5 w-9 shrink-0 items-center rounded-full border border-transparent transition-colors",
          checked ? "bg-primary" : "bg-muted-foreground/30",
        )}
      >
        <span
          className={cn(
            "inline-block h-3.5 w-3.5 rounded-full bg-background transition-transform",
            checked ? "translate-x-4" : "translate-x-0.5",
          )}
        />
      </span>
    </button>
  );
}

export interface VideoOptionsPanelProps {
  options: VideoBatchOptionsState;
  onChange: (patch: Partial<VideoBatchOptionsState>) => void;
  trimError: string | null;
  hasGifTarget: boolean;
  allTargetsAreGif: boolean;
  disabled?: boolean;
}

export function VideoOptionsPanel({
  options,
  onChange,
  trimError,
  hasGifTarget,
  allTargetsAreGif,
  disabled = false,
}: VideoOptionsPanelProps) {
  const panelId = useId();
  const trimStartId = useId();
  const trimEndId = useId();
  const trimErrorId = useId();
  const [expanded, setExpanded] = useState(true);

  const hasTrimInput =
    options.trimStartInput.trim() !== "" || options.trimEndInput.trim() !== "";
  const muteDisabled = disabled || allTargetsAreGif;

  const summary = useMemo(() => {
    const parts: string[] = [
      qualitySummaryLabel(options.quality),
      resolutionSummaryLabel(options.resolution),
    ];

    if (options.fps !== "original") {
      parts.push(`${options.fps} fps`);
    }

    if (hasTrimInput) {
      if (trimError) {
        parts.push("Invalid trim");
      } else {
        const startLabel = options.trimStartInput.trim() || "00:00";
        const endLabel = options.trimEndInput.trim() || "end";
        parts.push(`Trim ${startLabel}–${endLabel}`);
      }
    }

    if (allTargetsAreGif) {
      parts.push("Silent GIF");
      if (!options.gifLoop) {
        parts.push("Play once");
      }
    } else {
      if (options.muteAudio) {
        parts.push("Muted");
      }
      if (hasGifTarget && !options.gifLoop) {
        parts.push("GIF once");
      }
    }

    parts.push(options.stripMetadata ? "Strip tags" : "Keep tags");

    return parts.join(" · ");
  }, [allTargetsAreGif, hasGifTarget, hasTrimInput, options, trimError]);

  return (
    <div className="border-b bg-muted/15">
      <button
        type="button"
        aria-expanded={expanded}
        aria-controls={panelId}
        onClick={() => setExpanded((current) => !current)}
        className="flex min-h-11 w-full items-center justify-between gap-3 px-4 py-2 text-left transition-colors hover:bg-muted/30 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring sm:min-h-10 sm:px-5"
      >
        <span className="flex min-w-0 items-center gap-2">
          <SlidersHorizontal
            className="h-3.5 w-3.5 shrink-0 text-muted-foreground"
            aria-hidden="true"
          />
          <span className="text-xs font-medium text-foreground">
            Output Settings
          </span>
          <span className="hidden truncate text-xs text-muted-foreground sm:inline">
            {summary}
          </span>
        </span>
        {expanded ? (
          <ChevronUp
            className="h-4 w-4 shrink-0 text-muted-foreground"
            aria-hidden="true"
          />
        ) : (
          <ChevronDown
            className="h-4 w-4 shrink-0 text-muted-foreground"
            aria-hidden="true"
          />
        )}
      </button>

      {expanded && (
        <div id={panelId} className="space-y-4 px-4 pb-4 pt-1 sm:px-5">
          <div className="grid grid-cols-1 gap-4 sm:grid-cols-2 lg:grid-cols-3">
            <div className="space-y-1.5">
              <span className="block text-xs font-medium text-muted-foreground">
                Quality / Mode
              </span>
              <Select<VideoQualityPreset>
                value={options.quality}
                onValueChange={(next) => onChange({ quality: next })}
                options={QUALITY_OPTIONS}
                ariaLabel="Video quality mode"
                mono={false}
                disabled={disabled}
              />
            </div>

            <div className="space-y-1.5">
              <span className="block text-xs font-medium text-muted-foreground">
                Resolution
              </span>
              <Select<VideoResolutionPreset>
                value={options.resolution}
                onValueChange={(next) => onChange({ resolution: next })}
                options={RESOLUTION_OPTIONS}
                ariaLabel="Video resolution"
                mono={false}
                disabled={disabled}
              />
            </div>

            <div className="space-y-1.5 sm:col-span-2 lg:col-span-1">
              <div className="flex items-center justify-between gap-2">
                <span className="shrink-0 text-xs font-medium text-muted-foreground">
                  Frame rate
                </span>
                {hasGifTarget && (
                  <span className="truncate text-[11px] text-muted-foreground/80">
                    Auto (15 fps for GIF)
                  </span>
                )}
              </div>
              <Select<VideoFpsPreset>
                value={options.fps}
                onValueChange={(next) => onChange({ fps: next })}
                options={FPS_OPTIONS}
                ariaLabel="Video frame rate"
                mono={false}
                disabled={disabled}
              />
            </div>
          </div>

          <div className="flex flex-col gap-4 lg:flex-row lg:items-start lg:justify-between">
            <div className="space-y-1.5">
              <div className="flex items-center gap-2">
                <span className="text-xs font-medium text-muted-foreground">
                  Trim clip
                </span>
                <span className="text-[11px] text-muted-foreground/80">
                  MM:SS or sec
                </span>
              </div>

              <div className="flex items-center gap-2">
                <label htmlFor={trimStartId} className="sr-only">
                  Trim start time
                </label>
                <input
                  id={trimStartId}
                  type="text"
                  inputMode="text"
                  placeholder="00:00"
                  value={options.trimStartInput}
                  disabled={disabled}
                  aria-invalid={Boolean(trimError)}
                  aria-describedby={trimError ? trimErrorId : undefined}
                  onChange={(event) =>
                    onChange({ trimStartInput: event.target.value })
                  }
                  className={cn(
                    "min-h-11 min-w-0 flex-1 rounded-md border bg-background px-3 font-mono text-xs text-foreground placeholder:text-muted-foreground transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2 focus-visible:ring-offset-background disabled:cursor-not-allowed disabled:opacity-50 sm:h-9 sm:min-h-9 sm:w-28 sm:flex-none",
                    trimError ? "border-destructive" : "border-input",
                  )}
                />
                <span
                  className="shrink-0 text-xs text-muted-foreground"
                  aria-hidden="true"
                >
                  to
                </span>
                <label htmlFor={trimEndId} className="sr-only">
                  Trim end time
                </label>
                <input
                  id={trimEndId}
                  type="text"
                  inputMode="text"
                  placeholder="End"
                  value={options.trimEndInput}
                  disabled={disabled}
                  aria-invalid={Boolean(trimError)}
                  aria-describedby={trimError ? trimErrorId : undefined}
                  onChange={(event) =>
                    onChange({ trimEndInput: event.target.value })
                  }
                  className={cn(
                    "min-h-11 min-w-0 flex-1 rounded-md border bg-background px-3 font-mono text-xs text-foreground placeholder:font-sans placeholder:text-muted-foreground transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2 focus-visible:ring-offset-background disabled:cursor-not-allowed disabled:opacity-50 sm:h-9 sm:min-h-9 sm:w-28 sm:flex-none",
                    trimError ? "border-destructive" : "border-input",
                  )}
                />
                {hasTrimInput && (
                  <Button
                    type="button"
                    variant="ghost"
                    size="icon"
                    disabled={disabled}
                    aria-label="Clear trim range"
                    onClick={() =>
                      onChange({ trimStartInput: "", trimEndInput: "" })
                    }
                    className="min-h-11 min-w-11 shrink-0 text-muted-foreground hover:text-foreground sm:h-9 sm:w-9 sm:min-h-9 sm:min-w-9"
                  >
                    <X className="h-4 w-4" aria-hidden="true" />
                  </Button>
                )}
              </div>

              {trimError && (
                <p
                  id={trimErrorId}
                  role="alert"
                  className="text-xs text-destructive"
                >
                  {trimError}
                </p>
              )}
            </div>

            <div className="space-y-1.5">
              <div className="flex flex-wrap items-center gap-2">
                <span className="text-xs font-medium text-muted-foreground">
                  Audio &amp; Privacy
                </span>
                {allTargetsAreGif && (
                  <span className="text-[11px] text-muted-foreground/80">
                    GIF is always silent
                  </span>
                )}
              </div>

              <div className="flex flex-wrap items-center gap-2.5">
                <OptionSwitch
                  label="Remove audio"
                  checked={allTargetsAreGif ? true : options.muteAudio}
                  disabled={muteDisabled}
                  onToggle={() => onChange({ muteAudio: !options.muteAudio })}
                />

                {hasGifTarget && (
                  <OptionSwitch
                    label="Loop GIF"
                    checked={options.gifLoop}
                    disabled={disabled}
                    onToggle={() => onChange({ gifLoop: !options.gifLoop })}
                  />
                )}

                <OptionSwitch
                  label="Strip metadata & GPS"
                  checked={options.stripMetadata}
                  disabled={disabled}
                  onToggle={() =>
                    onChange({ stripMetadata: !options.stripMetadata })
                  }
                />
              </div>
            </div>
          </div>
        </div>
      )}
    </div>
  );
}
