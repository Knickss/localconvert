import { useId, useMemo, useState } from "react";
import { ChevronDown, ChevronUp, SlidersHorizontal } from "lucide-react";

import { Select, type SelectOption } from "@/components/ui/select";
import { formatSampleRate } from "@/lib/formats/audio-helpers";
import type { AudioBitDepth, AudioChannelMode } from "@/lib/types/audio";
import { cn } from "@/lib/utils";

import type {
  AudioBatchOptionsState,
  AudioBitratePreset,
  AudioSampleRatePreset,
} from "./use-audio-queue";

const BITRATE_OPTIONS: SelectOption<string>[] = [
  { value: "64", label: "64 kbps · Voice" },
  { value: "128", label: "128 kbps · Standard" },
  { value: "192", label: "192 kbps · High" },
  { value: "256", label: "256 kbps · Studio" },
  { value: "320", label: "320 kbps · Max" },
];

const SAMPLE_RATE_OPTIONS: SelectOption<AudioSampleRatePreset>[] = [
  { value: "original", label: "Original" },
  { value: "48000", label: "48 kHz" },
  { value: "44100", label: "44.1 kHz" },
  { value: "24000", label: "24 kHz" },
  { value: "16000", label: "16 kHz" },
];

const CHANNEL_PRESETS: readonly {
  id: AudioChannelMode;
  label: string;
}[] = [
  { id: "auto", label: "Original" },
  { id: "stereo", label: "Stereo" },
  { id: "mono", label: "Mono" },
];

const BIT_DEPTH_PRESETS: readonly {
  id: AudioBitDepth;
  label: string;
}[] = [
  { id: "bit16", label: "16-bit" },
  { id: "bit24", label: "24-bit" },
  { id: "float32", label: "32-bit Float" },
];

function formatBitDepthLabel(bitDepth: AudioBitDepth): string {
  switch (bitDepth) {
    case "bit16":
      return "16-bit";
    case "bit24":
      return "24-bit";
    case "float32":
      return "32-bit Float";
  }
}

export interface AudioOptionsPanelProps {
  options: AudioBatchOptionsState;
  onChange: (patch: Partial<AudioBatchOptionsState>) => void;
  hasLossyTarget: boolean;
  hasLosslessDepthTarget: boolean;
  hasNonWavLosslessTarget: boolean;
  disabled?: boolean;
}

export function AudioOptionsPanel({
  options,
  onChange,
  hasLossyTarget,
  hasLosslessDepthTarget,
  hasNonWavLosslessTarget,
  disabled = false,
}: AudioOptionsPanelProps) {
  const panelId = useId();
  const [expanded, setExpanded] = useState(true);

  const summary = useMemo(() => {
    const parts: string[] = [];

    if (hasLossyTarget) {
      parts.push(`${options.bitrateKbps} kbps`);
    }

    if (options.sampleRateHz === "original") {
      parts.push("Original Hz");
    } else {
      const formatted = formatSampleRate(
        Number.parseInt(options.sampleRateHz, 10),
      );
      parts.push(formatted ?? "Original Hz");
    }

    if (options.channels === "mono") {
      parts.push("Mono");
    } else if (options.channels === "stereo") {
      parts.push("Stereo");
    } else {
      parts.push("Original ch");
    }

    if (hasLosslessDepthTarget) {
      parts.push(formatBitDepthLabel(options.bitDepth));
    }

    parts.push(options.stripMetadata ? "Strip tags" : "Keep tags");

    return parts.join(" · ");
  }, [hasLosslessDepthTarget, hasLossyTarget, options]);

  const bitrateDisabled = disabled || !hasLossyTarget;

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
          <div className="grid grid-cols-1 gap-4 sm:grid-cols-2 xl:grid-cols-[minmax(0,1.2fr)_minmax(0,0.85fr)_auto_auto]">
            <div className="space-y-1.5">
              <div className="flex items-center justify-between gap-2">
                <span
                  className={cn(
                    "shrink-0 text-xs font-medium",
                    bitrateDisabled
                      ? "text-muted-foreground/70"
                      : "text-muted-foreground",
                  )}
                >
                  Bitrate
                </span>
                {!hasLossyTarget && (
                  <span
                    title="Applies to MP3, M4A, AAC, OGG, and OPUS"
                    className="truncate text-[11px] text-muted-foreground/80"
                  >
                    MP3, M4A, AAC, OGG, OPUS
                  </span>
                )}
              </div>
              <Select<string>
                value={String(options.bitrateKbps)}
                onValueChange={(next) => {
                  const numeric = Number.parseInt(next, 10);
                  if (
                    numeric === 64 ||
                    numeric === 128 ||
                    numeric === 192 ||
                    numeric === 256 ||
                    numeric === 320
                  ) {
                    onChange({ bitrateKbps: numeric as AudioBitratePreset });
                  }
                }}
                options={BITRATE_OPTIONS}
                ariaLabel="Audio bitrate"
                mono={false}
                disabled={bitrateDisabled}
              />
            </div>

            <div className="space-y-1.5">
              <span className="block text-xs font-medium text-muted-foreground">
                Sample rate
              </span>
              <Select<AudioSampleRatePreset>
                value={options.sampleRateHz}
                onValueChange={(next) => onChange({ sampleRateHz: next })}
                options={SAMPLE_RATE_OPTIONS}
                ariaLabel="Audio sample rate"
                mono={false}
                disabled={disabled}
              />
            </div>

            <div className="space-y-1.5">
              <span className="block text-xs font-medium text-muted-foreground">
                Channels
              </span>
              <div
                role="group"
                aria-label="Audio channels"
                className="inline-flex w-full overflow-hidden rounded-md border border-input bg-background sm:w-auto"
              >
                {CHANNEL_PRESETS.map((preset, index) => {
                  const active = options.channels === preset.id;
                  return (
                    <button
                      key={preset.id}
                      type="button"
                      disabled={disabled}
                      aria-pressed={active}
                      onClick={() => onChange({ channels: preset.id })}
                      className={cn(
                        "inline-flex min-h-11 flex-1 items-center justify-center px-3 text-xs font-medium transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring disabled:cursor-not-allowed disabled:opacity-50 sm:h-9 sm:min-h-9 sm:flex-none",
                        index > 0 && "border-l border-input",
                        active
                          ? "bg-accent text-accent-foreground"
                          : "text-foreground hover:bg-muted/50",
                      )}
                    >
                      {preset.label}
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
                  Strip ID3 &amp; metadata tags
                </span>
                <span
                  aria-hidden="true"
                  className={cn(
                    "relative inline-flex h-5 w-9 shrink-0 items-center rounded-full border border-transparent transition-colors",
                    options.stripMetadata
                      ? "bg-primary"
                      : "bg-muted-foreground/30",
                  )}
                >
                  <span
                    className={cn(
                      "inline-block h-3.5 w-3.5 rounded-full bg-background transition-transform",
                      options.stripMetadata
                        ? "translate-x-4"
                        : "translate-x-0.5",
                    )}
                  />
                </span>
              </button>
            </div>
          </div>

          {hasLosslessDepthTarget && (
            <div className="flex flex-wrap items-center gap-2.5">
              <span className="text-xs font-medium text-muted-foreground">
                Bit depth
              </span>
              <div
                role="group"
                aria-label="Lossless bit depth"
                className="inline-flex overflow-hidden rounded-md border border-input bg-background"
              >
                {BIT_DEPTH_PRESETS.map((preset, index) => {
                  const active = options.bitDepth === preset.id;
                  return (
                    <button
                      key={preset.id}
                      type="button"
                      disabled={disabled}
                      aria-pressed={active}
                      onClick={() => onChange({ bitDepth: preset.id })}
                      className={cn(
                        "inline-flex min-h-11 items-center justify-center px-3 text-xs font-medium transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring disabled:cursor-not-allowed disabled:opacity-50 sm:h-9 sm:min-h-9",
                        index > 0 && "border-l border-input",
                        active
                          ? "bg-accent text-accent-foreground"
                          : "text-foreground hover:bg-muted/50",
                      )}
                    >
                      {preset.label}
                    </button>
                  );
                })}
              </div>
              {options.bitDepth === "float32" && hasNonWavLosslessTarget && (
                <span className="text-xs text-muted-foreground">
                  WAV uses 32-bit Float; FLAC &amp; AIFF save as 24-bit.
                </span>
              )}
            </div>
          )}
        </div>
      )}
    </div>
  );
}
