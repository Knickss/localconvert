import { useCallback, useEffect, useState } from "react";
import { AlertCircle } from "lucide-react";

import { Button } from "@/components/ui/button";
import type { MatrixRuntime } from "@/lib/ipc/capabilities";
import { loadImageConversionMatrix } from "@/lib/ipc/image-capabilities";
import type { ImageCapabilityMatrix } from "@/lib/types/image";

import { ImageConversionWorkspace } from "./ImageConversionWorkspace";
import { ImageFormatCatalog } from "./ImageFormatCatalog";

type MatrixState =
  | { status: "loading" }
  | { status: "ready"; matrix: ImageCapabilityMatrix; runtime: MatrixRuntime }
  | { status: "error"; message: string };

export interface ImagesPageProps {
  isActive?: boolean;
}

export function ImagesPage({ isActive = true }: ImagesPageProps) {
  const [state, setState] = useState<MatrixState>({ status: "loading" });

  const loadMatrix = useCallback(async () => {
    setState({ status: "loading" });
    try {
      const result = await loadImageConversionMatrix();
      setState({
        status: "ready",
        matrix: result.matrix,
        runtime: result.runtime,
      });
    } catch {
      setState({
        status: "error",
        message: "Unable to load the image conversion matrix from the core.",
      });
    }
  }, []);

  useEffect(() => {
    void loadMatrix();
  }, [loadMatrix]);

  return (
    <div className="mx-auto flex w-full max-w-4xl flex-col gap-10 px-4 py-8 sm:px-6 sm:py-10 lg:px-8">
      <div className="space-y-1.5">
        <h1 className="text-2xl font-semibold tracking-tight text-foreground">
          Image Converter
        </h1>
        <p className="text-sm text-muted-foreground">
          Convert, resize, and optimize images locally on your device.
        </p>
      </div>

      {state.status === "loading" && (
        <div className="rounded-lg border bg-card px-6 py-14 text-center text-sm text-muted-foreground">
          Loading supported image formats…
        </div>
      )}

      {state.status === "error" && (
        <div
          role="alert"
          className="flex flex-col items-center gap-3 rounded-lg border bg-card px-6 py-12 text-center"
        >
          <AlertCircle
            className="h-5 w-5 text-destructive"
            aria-hidden="true"
          />
          <p className="text-sm text-foreground">{state.message}</p>
          <Button
            type="button"
            variant="outline"
            onClick={() => void loadMatrix()}
            className="min-h-11 sm:min-h-9"
          >
            Retry
          </Button>
        </div>
      )}

      {state.status === "ready" && (
        <>
          <ImageConversionWorkspace
            matrix={state.matrix}
            runtime={state.runtime}
            isActive={isActive}
          />
          <ImageFormatCatalog matrix={state.matrix} />
        </>
      )}
    </div>
  );
}
