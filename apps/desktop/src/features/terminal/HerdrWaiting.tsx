// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useState } from "react";

interface HerdrWaitingProps {
  /** The host the session runs on, as the tab names it. */
  host: string;
  /** Checks the session with the Herdr command and attaches it. */
  onRescan: () => void;
  /** Runs `hc server start` on the host; absent where the backend cannot. */
  onStartCore?: (() => Promise<void>) | undefined;
}

type Start =
  | { readonly kind: "idle" }
  | { readonly kind: "starting" }
  | { readonly kind: "started" }
  | { readonly kind: "failed"; readonly message: string };

/**
 * A Herdr tab restored on launch, or whose link came back (ADR 0044). No
 * Herdr command has run: every one of them can start a stopped core, so the
 * pane says so before the person chooses Rescan or Start core.
 */
export function HerdrWaiting({ host, onRescan, onStartCore }: HerdrWaitingProps) {
  const [start, setStart] = useState<Start>({ kind: "idle" });
  const startCore = () => {
    if (!onStartCore) return;
    setStart({ kind: "starting" });
    onStartCore().then(
      () => setStart({ kind: "started" }),
      (error: unknown) =>
        setStart({
          kind: "failed",
          message: error instanceof Error ? error.message : String(error),
        }),
    );
  };
  return (
    <div className="border-t border-line bg-background p-2">
      <div
        role="alert"
        className="w-[min(560px,100%)] rounded-lg border border-current/15 p-4 text-sm"
      >
        <h2 className="mb-2 font-semibold">
          Waiting for you. Rescan or start the Herdr core on {host}.
        </h2>
        <p className="mb-4 opacity-80">
          Nothing was attached and no Herdr command ran. Rescan checks this session with the Herdr
          command on {host}, then attaches it. The Herdr command starts the Herdr core when it is
          stopped.
        </p>
        {start.kind === "started" && (
          <p className="mb-4 text-xs opacity-80">
            The Herdr core runs on {host}. Rescan to attach.
          </p>
        )}
        {start.kind === "failed" && (
          <p className="mb-4 font-mono text-xs break-words opacity-70">
            Could not start the Herdr core: {start.message}
          </p>
        )}
        <button type="button" onClick={onRescan} className="btn btn-primary mr-2">
          Rescan
        </button>
        {onStartCore && (
          <button
            type="button"
            onClick={startCore}
            disabled={start.kind === "starting"}
            className="btn"
          >
            {start.kind === "starting" ? "Starting core…" : "Start core"}
          </button>
        )}
      </div>
    </div>
  );
}
