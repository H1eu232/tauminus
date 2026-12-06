// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useEffect, useState } from "react";
import { agentKeyId, type AgentRowView, type AgentsClient } from "@/ipc/index.ts";

const activityLabels: Record<AgentRowView["activity"], string> = {
  starting: "Starting",
  working: "Working",
  needsInput: "Needs input",
  idle: "Idle",
  unknown: "Unknown",
};

/** Reads the native list shared by all tabs. No wall-clock estimate of activity. */
export function AgentTabStatus({
  agents,
  session,
  id,
}: {
  agents: () => Promise<AgentsClient>;
  session: string;
  id: string;
}) {
  const [label, setLabel] = useState("Starting");
  useEffect(() => {
    let active = true;
    let stop: (() => void) | undefined;
    void agents()
      .then((client) =>
        client.list((event) => {
          if (!active) return;
          let row: AgentRowView | undefined;
          if (event.kind === "rows")
            row = event.rows.find((item) => agentKeyId(item.key) === session);
          else if (event.kind === "row" && agentKeyId(event.row.key) === session) row = event.row;
          else if (event.kind !== "removed" || agentKeyId(event.key) !== session) return;
          const status = row ? activityLabels[row.activity] : "Unknown";
          setLabel(row?.stale ? `${status} (cached)` : status);
        }),
      )
      .then(
        (unsubscribe) => {
          if (active) stop = unsubscribe;
          else unsubscribe();
        },
        () => {
          if (active) setLabel("Unknown");
        },
      );
    return () => {
      active = false;
      stop?.();
    };
  }, [agents, session]);
  return (
    <span id={id} className="shrink-0 text-xs text-muted">
      {label}
    </span>
  );
}
