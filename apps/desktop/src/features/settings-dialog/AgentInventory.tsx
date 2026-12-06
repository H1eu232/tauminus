// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useEffect, useState } from "react";
import { Button } from "@/design/index.ts";
import type { InventoryView, PreflightClient } from "@/ipc/index.ts";

const agentNames: Record<string, string> = {
  claude: "Claude Code",
  codex: "Codex",
  opencode: "OpenCode",
  gemini: "Gemini CLI",
};

export function AgentInventory({
  client,
  host,
  online,
}: {
  client: PreflightClient;
  host: string | null;
  online: boolean;
}) {
  const [inventory, setInventory] = useState<InventoryView>();
  const [error, setError] = useState("");
  const [scan, setScan] = useState(0);
  const [busy, setBusy] = useState(true);
  useEffect(() => {
    let active = true;
    setBusy(true);
    setError("");
    const request = scan ? client.run(host) : client.get(host);
    void request
      .then(
        (value) => {
          if (active) setInventory(value);
        },
        (reason) => {
          if (active) setError(reason instanceof Error ? reason.message : String(reason));
        },
      )
      .finally(() => {
        if (active) setBusy(false);
      });
    return () => {
      active = false;
    };
  }, [client, host, scan]);
  const probes = inventory?.probes.filter((p) => Object.hasOwn(agentNames, p.group)) ?? [];
  return (
    <section aria-label="Agent CLIs">
      <h3>Agent CLIs</h3>
      <Button size="sm" disabled={busy || !online} onClick={() => setScan((n) => n + 1)}>
        Rescan
      </Button>
      {error && <p role="alert">{error}</p>}
      {!busy && !error && !probes.length && <p>Agent CLIs have not been checked yet.</p>}
      {probes.map((probe) => (
        <div key={probe.group} className="tm-set-row">
          <strong>{agentNames[probe.group]}</strong>
          {probe.data.length ? (
            probe.data.map((item) => (
              <span key={item.path}>
                {item.path}
                {item.version && " · " + item.version}
              </span>
            ))
          ) : (
            <span>
              {probe.status === "notFound" ? "Not installed" : (probe.reason ?? "Not checked")}
            </span>
          )}
        </div>
      ))}
    </section>
  );
}
