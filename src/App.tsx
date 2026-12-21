import { useEffect, useState } from "react";
import { ShieldCheck } from "lucide-react";

import { Badge } from "@/components/ui/badge";
import { fetchConversionMatrix } from "@/lib/ipc/capabilities";
import type { CapabilityMatrix } from "@/lib/types/conversion";

type MatrixStatus =
  | { state: "loading" }
  | { state: "ready"; matrix: CapabilityMatrix }
  | { state: "standalone" };

export function App() {
  const [status, setStatus] = useState<MatrixStatus>({ state: "loading" });

  useEffect(() => {
    let cancelled = false;

    fetchConversionMatrix()
      .then((matrix) => {
        if (!cancelled) {
          setStatus({ state: "ready", matrix });
        }
      })
      .catch(() => {
        if (!cancelled) {
          setStatus({ state: "standalone" });
        }
      });

    return () => {
      cancelled = true;
    };
  }, []);

  const coreCount =
    status.state === "ready"
      ? status.matrix.formats.filter((fmt) => fmt.role === "two_way").length
      : 0;
  const rescueCount =
    status.state === "ready"
      ? status.matrix.formats.filter((fmt) => fmt.role === "input_only").length
      : 0;

  return (
    <div className="flex min-h-[100dvh] flex-col bg-background text-foreground">
      <header className="flex h-14 items-center justify-between border-b px-6">
        <span className="text-lg font-semibold tracking-tight">
          localconvert
        </span>
        <Badge variant="muted" className="gap-1.5">
          <ShieldCheck className="h-3.5 w-3.5 text-primary" aria-hidden="true" />
          Offline Ready
        </Badge>
      </header>

      <main className="mx-auto flex w-full max-w-3xl flex-1 flex-col justify-center gap-6 px-6 py-12">
        <div className="space-y-2">
          <h1 className="text-2xl font-semibold tracking-tight">
            Core Foundation Ready
          </h1>
          <p className="max-w-xl text-sm leading-relaxed text-muted-foreground">
            The cross-platform document core, offline Tauri shell, and typed IPC
            bridge are initialized. All processing stays local on your device.
          </p>
        </div>

        <section
          aria-label="Runtime capability status"
          className="rounded-lg border bg-card p-5"
        >
          {status.state === "loading" && (
            <p className="text-sm text-muted-foreground">
              Checking runtime capability matrix…
            </p>
          )}

          {status.state === "ready" && (
            <div className="grid gap-4 sm:grid-cols-3">
              <div>
                <p className="text-xs font-medium uppercase tracking-wider text-muted-foreground">
                  Formats Registered
                </p>
                <p className="mt-1 font-mono text-2xl font-semibold">
                  {status.matrix.formats.length}
                </p>
                <p className="text-xs text-muted-foreground">
                  {coreCount} two-way · {rescueCount} input-only
                </p>
              </div>
              <div>
                <p className="text-xs font-medium uppercase tracking-wider text-muted-foreground">
                  Valid Pairs
                </p>
                <p className="mt-1 font-mono text-2xl font-semibold">
                  {status.matrix.pairs.length}
                </p>
                <p className="text-xs text-muted-foreground">
                  Reported via Tauri IPC
                </p>
              </div>
              <div>
                <p className="text-xs font-medium uppercase tracking-wider text-muted-foreground">
                  Network Policy
                </p>
                <p className="mt-1 font-mono text-2xl font-semibold text-primary">
                  Local Only
                </p>
                <p className="text-xs text-muted-foreground">
                  External requests disabled
                </p>
              </div>
            </div>
          )}

          {status.state === "standalone" && (
            <div className="space-y-1">
              <p className="text-sm font-medium">
                Standalone browser preview mode
              </p>
              <p className="text-xs text-muted-foreground">
                Launch inside the Tauri desktop shell to query the live Rust
                capability matrix.
              </p>
            </div>
          )}
        </section>
      </main>
    </div>
  );
}

export default App;
