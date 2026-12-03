// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useEffect, useState } from "react";

import type { HostLinkClient, LinkView } from "@/ipc/index.ts";

export function useHostLink(
  client: HostLinkClient | undefined,
  id: string | undefined,
): LinkView | undefined {
  const [snapshot, setSnapshot] = useState<{ id: string; view: LinkView }>();
  useEffect(() => {
    if (!client || id === undefined) return undefined;
    return client.subscribe(
      id,
      (view) => setSnapshot({ id, view }),
      () => setSnapshot(undefined),
    );
  }, [client, id]);
  return snapshot?.id === id ? snapshot?.view : undefined;
}

export function HostLinkStatus({
  client,
  id,
  descriptionId,
}: {
  client: HostLinkClient;
  id: string;
  descriptionId: string;
}) {
  const link = useHostLink(client, id);
  const label = describeLink(link);
  return (
    <span
      id={descriptionId}
      data-tip={label}
      data-status={link?.kind ?? "unknown"}
      className={`size-1.5 shrink-0 rounded-full ${tone(link)}`}
    >
      <span className="tm-sr">{label}</span>
    </span>
  );
}

function describeLink(link: LinkView | undefined): string {
  switch (link?.kind) {
    case "connecting":
      return "Connecting";
    case "syncing":
      return "Reading host state";
    case "connected":
      return "Connected";
    case "stateUnavailable":
      return `SSH is available. ${link.reason}`;
    case "reconnecting":
      return "Reconnecting";
    case "needsAttention":
    case "unreachable":
      return link.reason;
    case "disabled":
      return "Disabled";
    case "removed":
      return "Saved host removed";
    default:
      return "Host connection status unknown";
  }
}

function tone(link: LinkView | undefined): string {
  switch (link?.kind) {
    case "connected":
      return "bg-accent";
    case "reconnecting":
    case "needsAttention":
    case "stateUnavailable":
      return "bg-warn";
    case "unreachable":
      return "bg-error";
    default:
      return "bg-faint";
  }
}
