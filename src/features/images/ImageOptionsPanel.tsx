import { useEffect, useId, useMemo, useState } from "react";
import { ChevronDown, ChevronUp, SlidersHorizontal } from "lucide-react";

import { Select, type SelectOption } from "@/components/ui/select";
import type { ImageResizeMode } from "@/lib/types/image";
import { cn } from "@/lib/utils";

import type {
  ImageBackgroundPreset,
  ImageBatchOptionsState,
} from "./use-image-queue";

type QualityPresetValue = "95" | "85" | "75" | "60" | "custom";

const QUALITY_PRESET_VALUES = new Set<string>(["95", "85", "75", "60"]);
const SCALE_PRESETS: readonly number[] = [25, 50, 75];

const QUALITY_OPTIONS: SelectOption<QualityPresetValue>[] = [
  { value: "95", label: "95 · Best" },
  { value: "85", label: "85 · Balanced" },
  { value: "75", label: "75 · Compact" },
  { value: "60", label: "60 · Small" },
  { value: "custom", label: "Custom" },
];

const RESIZE_MODE_OPTIONS: SelectOption<ImageResizeMode>[] = [
  { value: "original", label: "Original size" },
  { value: "fit_within", label: "Fit within (px)" },
  { value: "scale_percent", label: "Scale (%)" },
];

function sanitizeDigits(raw: string, maxLength: number): string {
  return raw.replace(/\D+/g, "").slice(0, maxLength);
}

export interface ImageOptionsPanelProps {
  options: ImageBatchOptionsState;
  onChange: (patch: Partial<ImageBatchOptionsState>) => void;
  hasLossyTarget: boolean;
  hasBackgroundTarget: boolean;
  hasIcoTarget: boolean;
  disabled?: boolean;
}

export function ImageOptionsPanel({
  options,
  onChange,
  hasLossyTarget,
  hasBackgroundTarget,
  hasIcoTarget,
  disabled = false,
}: ImageOptionsPanelProps) {
  const panelId = useId();
  const qualityInputId = useId();
  const maxWidthId = useId();
  const maxHeightId = useId();
  const doNotUpscaleId = useId();
  const [expanded, setExpanded] = useState(true);
  const [qualityDraft, setQualityDraft] = useState(String(options.quality));

  useEffect(() => {
    setQualityDraft(String(options.quality));
  }, [options.quality]);

  const qualityPreset: QualityPresetValue = QUALITY_PRESET_VALUES.has(
    String(options.quality),
  )
    ? (String(options.quality) as QualityPresetValue)
    : "custom";

  const summary = useMemo(() => {
    const parts: string[] = [];

    if (hasLossyTarget) {
      parts.push(`Q${options.quality}`);
    }

    if (options.resizeMode === "fit_within") {
      const w = options.maxWidth.trim();
      const h = options.maxHeight.trim();
      if (w && h) {
        parts.push(`Fit ${w}×${h}`);
      } else if (w) {
        parts.push(`Max W ${w}px`);
      } else if (h) {
        parts.push(`Max H ${h}px`);
      } else {
        parts.push("Original");
      }
    } else if (options.resizeMode === "scale_percent") {
      parts.push(`${options.scalePercent}%`);
    } else {
      parts.push("Original");
    }

    if (hasBackgroundTarget) {
      parts.push(options.background === "black" ? "Black bg" : "White bg");
    }

    if (hasIcoTarget) {
      parts.push(options.icoMultiSize ? "Multi ICO" : "256px ICO");
    }

    parts.push(options.stripMetadata ? "Strip EXIF" : "Keep EXIF");

    return parts.join(" · ");
  }, [hasBackgroundTarget, hasIcoTarget, hasLossyTarget, options]);

  const qualityDisabled = disabled || !hasLossyTarget;
  const backgroundDisabled = disabled || !hasBackgroundTarget;
  const fitDimensionsEmpty =
    options.resizeMode === "fit_within" &&
    options.maxWidth.trim() === "" &&
    options.maxHeight.trim() === "";

  const commitQualityDraft = () => {
    const trimmed = qualityDraft.trim();
    if (!/^\d+$/.test(trimmed)) {
      setQualityDraft(String(options.quality));
      return;
    }
    const parsed = Number.parseInt(trimmed, 10);
    const clamped = Math.min(100, Math.max(1, Number.isFinite(parsed) ? parsed : 85));
    setQualityDraft(String(clamped));
    onChange({ quality: clamped });
  };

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
        <div
          id={panelId}
          className="space-y-4 px-4 pb-4 pt-1 sm:px-5"
        >
          <div className="grid grid-cols-1 gap-4 sm:grid-cols-2 lg:grid-cols-[minmax(0,1.05fr)_minmax(0,1.15fr)_auto_auto]">
            <div className="space-y-1.5">
              <div className="flex items-center justify-between gap-2">
                <label
                  htmlFor={qualityInputId}
                  className={cn(
                    "text-xs font-medium",
                    qualityDisabled
                      ? "text-muted-foreground/70"
                      : "text-muted-foreground",
                  )}
                >
                  Quality
                </label>
                {!hasLossyTarget && (
                  <span className="text-[11px] text-muted-foreground/80">
                    JPG &amp; AVIF
                  </span>
                )}
              </div>
              <div className="flex items-center gap-2">
                <Select<QualityPresetValue>
                  value={qualityPreset}
                  onValueChange={(next) => {
                    if (next === "custom") {
                      document.getElementById(qualityInputId)?.focus();
                      return;
                    }
                    const numeric = Number.parseInt(next, 10);
                    setQualityDraft(String(numeric));
                    onChange({ quality: numeric });
                  }}
                  options={QUALITY_OPTIONS}
                  ariaLabel="Quality preset"
                  mono={false}
                  disabled={qualityDisabled}
                  className="min-w-0 flex-1"
                />
                <input
                  id={qualityInputId}
                  type="text"
                  inputMode="numeric"
                  pattern="[0-9]*"
                  value={qualityDraft}
                  disabled={qualityDisabled}
                  aria-label="Custom quality from 1 to 100"
                  onChange={(event) => {
                    setQualityDraft(sanitizeDigits(event.target.value, 3));
                  }}
                  onBlur={commitQualityDraft}
                  onKeyDown={(event) => {
                    if (event.key === "Enter") {
                      event.currentTarget.blur();
                    }
                  }}
                  className="min-h-11 w-16 shrink-0 rounded-md border border-input bg-background px-2.5 text-center font-mono text-xs text-foreground transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2 focus-visible:ring-offset-background disabled:cursor-not-allowed disabled:opacity-50 sm:h-9 sm:min-h-9"
                />
              </div>
            </div>

            <div className="space-y-1.5">
              <span className="block text-xs font-medium text-muted-foreground">
                Resize
              </span>
              <Select<ImageResizeMode>
                value={options.resizeMode}
                onValueChange={(next) => onChange({ resizeMode: next })}
                options={RESIZE_MODE_OPTIONS}
                ariaLabel="Resize mode"
                mono={false}
                disabled={disabled}
              />
            </div>

            <div className="space-y-1.5">
              <div className="flex items-center justify-between gap-2">
                <span
                  className={cn(
                    "text-xs font-medium",
                    backgroundDisabled
                      ? "text-muted-foreground/70"
                      : "text-muted-foreground",
                  )}
                >
                  Background
                </span>
                {!hasBackgroundTarget && (
                  <span className="text-[11px] text-muted-foreground/80">
                    JPG &amp; BMP
                  </span>
                )}
              </div>
              <div
                role="group"
                aria-label="Transparency background fill"
                className="inline-flex w-full overflow-hidden rounded-md border border-input bg-background sm:w-auto"
              >
                {(
                  [
                    { id: "white", label: "White", swatch: "bg-white border-border" },
                    { id: "black", label: "Black", swatch: "bg-black border-muted-foreground/50" },
                  ] as const satisfies readonly {
                    id: ImageBackgroundPreset;
                    label: string;
                    swatch: string;
                  }[]
                ).map((preset, index) => {
                  const active = options.background === preset.id;
                  return (
                    <button
                      key={preset.id}
                      type="button"
                      disabled={backgroundDisabled}
                      aria-pressed={active}
                      onClick={() => onChange({ background: preset.id })}
                      className={cn(
                        "inline-flex min-h-11 flex-1 items-center justify-center gap-1.5 px-3 text-xs font-medium transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring disabled:cursor-not-allowed disabled:opacity-50 sm:h-9 sm:min-h-9 sm:flex-none",
                        index > 0 && "border-l border-input",
                        active
                          ? "bg-accent text-accent-foreground"
                          : "text-foreground hover:bg-muted/50",
                      )}
                    >
                      <span
                        aria-hidden="true"
                        className={cn(
                          "h-3 w-3 shrink-0 rounded-sm border",
                          preset.swatch,
                        )}
                      />
                      <span>{preset.label}</span>
                    </button>
                  );
                })}
              </div>
            </div>

            <div className="space-y-1.5">
              <span className="block text-xs font-medium text-muted-foreground">
                Privacy
              </span>
              <button
                type="button"
                role="switch"
                aria-checked={options.stripMetadata}
                disabled={disabled}
                onClick={() =>
                  onChange({ stripMetadata: !options.stripMetadata })
                }
                className="inline-flex min-h-11 w-full items-center justify-between gap-2.5 rounded-md border border-input bg-background px-3 text-xs font-medium text-foreground transition-colors hover:bg-muted/50 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2 focus-visible:ring-offset-background disabled:cursor-not-allowed disabled:opacity-50 sm:h-9 sm:min-h-9 sm:w-auto"
              >
                <span className="whitespace-nowrap">
                  Strip EXIF &amp; GPS metadata
                </span>
                <span
                  aria-hidden="true"
                  className={cn(
                    "relative inline-flex h-5 w-9 shrink-0 items-center rounded-full border border-transparent transition-colors",
                    options.stripMetadata ? "bg-primary" : "bg-muted-foreground/30",
                  )}
                >
                  <span
                    className={cn(
                      "inline-block h-3.5 w-3.5 rounded-full bg-background transition-transform",
                      options.stripMetadata ? "translate-x-4" : "translate-x-0.5",
                    )}
                  />
                </span>
              </button>
            </div>
          </div>

          {options.resizeMode === "fit_within" && (
            <div className="flex flex-wrap items-center gap-3">
              <div className="flex items-center gap-2">
                <label htmlFor={maxWidthId} className="sr-only">
                  Maximum width in pixels
                </label>
                <input
                  id={maxWidthId}
                  type="text"
                  inputMode="numeric"
                  pattern="[0-9]*"
                  placeholder="Width"
                  value={options.maxWidth}
                  disabled={disabled}
                  onChange={(event) =>
                    onChange({
                      maxWidth: sanitizeDigits(event.target.value, 5),
                    })
                  }
                  className="min-h-11 w-24 rounded-md border border-input bg-background px-3 font-mono text-xs text-foreground placeholder:font-sans placeholder:text-muted-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2 focus-visible:ring-offset-background disabled:cursor-not-allowed disabled:opacity-50 sm:h-9 sm:min-h-9"
                />
                <span className="text-xs text-muted-foreground" aria-hidden="true">
                  ×
                </span>
                <label htmlFor={maxHeightId} className="sr-only">
                  Maximum height in pixels
                </label>
                <input
                  id={maxHeightId}
                  type="text"
                  inputMode="numeric"
                  pattern="[0-9]*"
                  placeholder="Height"
                  value={options.maxHeight}
                  disabled={disabled}
                  onChange={(event) =>
                    onChange({
                      maxHeight: sanitizeDigits(event.target.value, 5),
                    })
                  }
                  className="min-h-11 w-24 rounded-md border border-input bg-background px-3 font-mono text-xs text-foreground placeholder:font-sans placeholder:text-muted-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2 focus-visible:ring-offset-background disabled:cursor-not-allowed disabled:opacity-50 sm:h-9 sm:min-h-9"
                />
                <span className="text-xs text-muted-foreground">px</span>
              </div>

              <label
                htmlFor={doNotUpscaleId}
                className={cn(
                  "inline-flex min-h-11 cursor-pointer items-center gap-2 text-xs text-foreground sm:min-h-9",
                  disabled && "cursor-not-allowed opacity-50",
                )}
              >
                <input
                  id={doNotUpscaleId}
                  type="checkbox"
                  checked={options.doNotUpscale}
                  disabled={disabled}
                  onChange={(event) =>
                    onChange({ doNotUpscale: event.target.checked })
                  }
                  className="h-4 w-4 rounded border-input accent-primary focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2 focus-visible:ring-offset-background"
                />
                <span>Don&apos;t enlarge</span>
              </label>

              {fitDimensionsEmpty && (
                <span className="text-xs text-muted-foreground">
                  Enter width, height, or both.
                </span>
              )}
            </div>
          )}

          {options.resizeMode === "scale_percent" && (
            <div className="flex flex-wrap items-center gap-2.5">
              <span className="text-xs text-muted-foreground">Scale</span>
              <div
                role="group"
                aria-label="Scale percentage presets"
                className="inline-flex overflow-hidden rounded-md border border-input bg-background"
              >
                {SCALE_PRESETS.map((percent, index) => {
                  const active = options.scalePercent === percent;
                  return (
                    <button
                      key={percent}
                      type="button"
                      disabled={disabled}
                      aria-pressed={active}
                      onClick={() => onChange({ scalePercent: percent })}
                      className={cn(
                        "min-h-11 min-w-[3.5rem] px-3 font-mono text-xs font-medium transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring disabled:cursor-not-allowed disabled:opacity-50 sm:h-9 sm:min-h-9",
                        index > 0 && "border-l border-input",
                        active
                          ? "bg-accent text-accent-foreground"
                          : "text-foreground hover:bg-muted/50",
                      )}
                    >
                      {percent}%
                    </button>
                  );
                })}
              </div>
            </div>
          )}

          {hasIcoTarget && (
            <div className="flex flex-wrap items-center gap-2.5">
              <span className="text-xs font-medium text-muted-foreground">
                Icon sizes
              </span>
              <div
                role="group"
                aria-label="ICO output size preset"
                className="inline-flex overflow-hidden rounded-md border border-input bg-background"
              >
                <button
                  type="button"
                  disabled={disabled}
                  aria-pressed={options.icoMultiSize}
                  onClick={() => onChange({ icoMultiSize: true })}
                  className={cn(
                    "min-h-11 px-3 text-xs font-medium transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring disabled:cursor-not-allowed disabled:opacity-50 sm:h-9 sm:min-h-9",
                    options.icoMultiSize
                      ? "bg-accent text-accent-foreground"
                      : "text-foreground hover:bg-muted/50",
                  )}
                >
                  Multi (16–256px)
                </button>
                <button
                  type="button"
                  disabled={disabled}
                  aria-pressed={!options.icoMultiSize}
                  onClick={() => onChange({ icoMultiSize: false })}
                  className={cn(
                    "min-h-11 border-l border-input px-3 text-xs font-medium transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring disabled:cursor-not-allowed disabled:opacity-50 sm:h-9 sm:min-h-9",
                    !options.icoMultiSize
                      ? "bg-accent text-accent-foreground"
                      : "text-foreground hover:bg-muted/50",
                  )}
                >
                  Single (256px)
                </button>
              </div>
            </div>
          )}
        </div>
      )}
    </div>
  );
}
