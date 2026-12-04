// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useMemo } from "react";

import type { HostLinkClient } from "@/ipc/index.ts";

import { useHostLinks } from "./HostLinkStatus.tsx";
import { connectionIssues, offlineText, reconnectingText } from "./host-status.ts";

/**
 * The status bar's connection counts: hosts offline and hosts reconnecting,
 * with their names in the tooltip. Nothing shows while every host is fine.
 */
export function ConnectionCounts({
  client,
  hosts,
}: {
  client: HostLinkClient | undefined;
  hosts: readonly { id: string; name: string }[];
}) {
  const ids = useMemo(() => hosts.map((host) => host.id), [hosts]);
  const views = useHostLinks(client, ids);
  const issues = connectionIssues(
    hosts.map((host) => ({ name: host.name, status: views.get(host.id) })),
  );
  return (
    <>
      {issues.offline.length > 0 && (
        <output data-testid="hosts-offline" data-tip={issues.offline.join(", ")}>
          {offlineText(issues.offline.length)}
        </output>
      )}
      {issues.reconnecting.length > 0 && (
        <output data-testid="hosts-reconnecting" data-tip={issues.reconnecting.join(", ")}>
          {reconnectingText(issues.reconnecting.length)}
        </output>
      )}
    </>
  );
}
