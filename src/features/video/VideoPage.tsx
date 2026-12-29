import { useCallback, useEffect, useState } from "react";
import { AlertCircle } from "lucide-react";

import { Button } from "@/components/ui/button";
import type { MatrixRuntime } from "@/lib/ipc/capabilities";
import { loadVideoConversionMatrix } from "@/lib/ipc/video-capabilities";
import type { VideoCapabilityMatrix } from "@/lib/types/video";

import { VideoConversionWorkspace } from "./VideoConversionWorkspace";
import { VideoFormatCatalog } from "./VideoFormatCatalog";

type MatrixState =
  | { status: "loading" }
  | { status: "ready"; matrix: VideoCapabilityMatrix; runtime: MatrixRuntime }
  | { status: "error"; message: string };

export interface VideoPageProps {
  isActive?: boolean;
}

export function VideoPage({ isActive = true }: VideoPageProps) {
  const [state, setState] = useState<MatrixState>({ status: "loading" });

  const loadMatrix = useCallback(async () => {
    setState({ status: "loading" });
    try {
      const result = await loadVideoConversionMatrix();
      setState({
        status: "ready",
        matrix: result.matrix,
        runtime: result.runtime,
      });
    } catch {
      setState({
        status: "error",
        message: "Unable to load the video conversion matrix from the core.",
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
          Video Converter
        </h1>
        <p className="text-sm text-muted-foreground">
          Convert, compress, trim, or export videos to GIF locally on your
          device.
        </p>
      </div>

      {state.status === "loading" && (
        <div className="rounded-lg border bg-card px-6 py-14 text-center text-sm text-muted-foreground">
          Loading supported video formats…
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
          <VideoConversionWorkspace
            matrix={state.matrix}
            runtime={state.runtime}
            isActive={isActive}
          />
          <VideoFormatCatalog matrix={state.matrix} />
        </>
      )}
    </div>
  );
}
