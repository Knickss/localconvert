import { useMemo, useState } from "react";
import { ArrowRight } from "lucide-react";

import { getSupportedImageTargetFormats } from "@/lib/formats/image-helpers";
import type { ImageCapabilityMatrix, ImageFormat } from "@/lib/types/image";
import { cn } from "@/lib/utils";

interface CommonImagePairDescriptor {
  source: ImageFormat;
  target: ImageFormat;
  description: string;
}

const COMMON_IMAGE_CONVERSION_PAIRS: CommonImagePairDescriptor[] = [
  { source: "heic", target: "jpg", description: "Universal iPhone photo export" },
  { source: "svg", target: "png", description: "Crisp raster graphic" },
  { source: "png", target: "webp", description: "Compact lossless web image" },
  { source: "png", target: "ico", description: "Multi-size Windows & web icon" },
  { source: "jpg", target: "avif", description: "High-efficiency next-gen image" },
];

export interface ImageFormatCatalogProps {
  matrix: ImageCapabilityMatrix;
}

export function ImageFormatCatalog({ matrix }: ImageFormatCatalogProps) {
  const [selectedId, setSelectedId] = useState<ImageFormat | null>(null);

  const sortedFormats = useMemo(
    () => [...matrix.formats].sort((a, b) => a.code.localeCompare(b.code)),
    [matrix.formats],
  );

  const selectedFormat = useMemo(
    () => sortedFormats.find((format) => format.id === selectedId) ?? null,
    [selectedId, sortedFormats],
  );

  const selectedTargetCount = useMemo(() => {
    if (!selectedFormat) {
      return 0;
    }
    return getSupportedImageTargetFormats(matrix, selectedFormat.id).length;
  }, [matrix, selectedFormat]);

  const selectedCapabilities = useMemo(() => {
    if (!selectedFormat) {
      return "";
    }
    const tags: string[] = [];
    if (selectedFormat.supportsLossyQuality) {
      tags.push("Lossy quality");
    }
    if (selectedFormat.supportsAlpha) {
      tags.push("Transparency");
    }
    return tags.length > 0 ? ` · ${tags.join(", ")}` : "";
  }, [selectedFormat]);

  const commonPairs = useMemo(() => {
    const byId = new Map(matrix.formats.map((format) => [format.id, format]));
    return COMMON_IMAGE_CONVERSION_PAIRS.filter((entry) =>
      matrix.pairs.some(
        (pair) =>
          pair.sourceFormat === entry.source &&
          pair.targetFormat === entry.target,
      ),
    ).map((entry) => ({
      ...entry,
      sourceCode: byId.get(entry.source)?.code ?? entry.source.toUpperCase(),
      targetCode: byId.get(entry.target)?.code ?? entry.target.toUpperCase(),
    }));
  }, [matrix]);

  return (
    <section
      aria-labelledby="image-format-catalog-heading"
      className="border-t pt-8"
    >
      <div className="space-y-1">
        <h2
          id="image-format-catalog-heading"
          className="text-lg font-semibold tracking-tight text-foreground"
        >
          Format Catalog
        </h2>
        <p className="text-sm text-muted-foreground">
          Supported offline image formats reported by the runtime capability
          matrix.
        </p>
      </div>

      <div className="mt-6 grid gap-8 md:grid-cols-[1.25fr_1fr]">
        <div className="space-y-3">
          <div className="flex items-baseline justify-between gap-2">
            <h3 className="text-xs font-semibold uppercase tracking-wider text-muted-foreground">
              Image Formats
            </h3>
            <span className="text-xs text-muted-foreground">
              {sortedFormats.length} listed
            </span>
          </div>

          <div className="flex flex-wrap gap-2">
            {sortedFormats.map((format) => {
              const isInputOnly = format.role === "input_only";
              const isSelected = format.id === selectedId;
              const inputKind = format.id === "svg" ? "vector" : "rescue";
              const tooltip = isInputOnly
                ? `${format.displayName} (input-only ${inputKind} format)`
                : `${format.displayName} (input & output)`;

              return (
                <button
                  key={format.id}
                  type="button"
                  title={tooltip}
                  aria-pressed={isSelected}
                  onClick={() =>
                    setSelectedId((current) =>
                      current === format.id ? null : format.id,
                    )
                  }
                  className={cn(
                    "inline-flex min-h-11 items-center gap-1.5 rounded-md border px-2.5 py-1 font-mono text-xs font-medium transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2 focus-visible:ring-offset-background sm:min-h-8",
                    isInputOnly
                      ? "border-dashed bg-muted/30 text-muted-foreground hover:text-foreground"
                      : "border-solid bg-card text-foreground hover:bg-muted/60",
                    isSelected && "border-primary bg-accent text-accent-foreground",
                  )}
                >
                  <span>{format.code}</span>
                  {isInputOnly && (
                    <span className="font-sans text-[10px] font-normal lowercase opacity-75">
                      in
                    </span>
                  )}
                </button>
              );
            })}
          </div>

          <p className="text-xs text-muted-foreground">
            {selectedFormat ? (
              <>
                <span className="font-mono font-medium text-foreground">
                  {selectedFormat.code}
                </span>
                {" — "}
                {selectedFormat.displayName} ·{" "}
                {selectedFormat.role === "input_only"
                  ? `Input-only ${selectedFormat.id === "svg" ? "vector" : "rescue"} (converts to ${selectedTargetCount} formats)`
                  : `Two-way format (converts to ${selectedTargetCount} formats)`}
                {selectedCapabilities}
              </>
            ) : (
              "Solid: input & output · Dashed: input-only rescue & vector"
            )}
          </p>
        </div>

        <div className="space-y-3">
          <h3 className="text-xs font-semibold uppercase tracking-wider text-muted-foreground">
            Common Conversion Types
          </h3>

          <ul className="divide-y">
            {commonPairs.map((pair) => (
              <li
                key={`${pair.source}-${pair.target}`}
                className="flex flex-wrap items-center justify-between gap-2 py-2.5 first:pt-0 last:pb-0"
              >
                <span className="inline-flex items-center gap-1.5 font-mono text-xs font-medium text-foreground">
                  <span>{pair.sourceCode}</span>
                  <ArrowRight
                    className="h-3.5 w-3.5 text-primary"
                    aria-hidden="true"
                  />
                  <span>{pair.targetCode}</span>
                </span>
                <span className="text-xs text-muted-foreground">
                  {pair.description}
                </span>
              </li>
            ))}
          </ul>
        </div>
      </div>
    </section>
  );
}
