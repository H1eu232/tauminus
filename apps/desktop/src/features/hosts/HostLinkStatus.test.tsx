// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useState } from "react";
import { describe, expect, it, vi } from "vitest";
import { render } from "vitest-browser-react";

import type { ConnectionView, HostLinkClient, LinkView } from "@/ipc/index.ts";

import { ConnectionCounts } from "./ConnectionCounts.tsx";
import { HostFixDialog, HostLinkStatus } from "./HostLinkStatus.tsx";
import type { HostStatusView } from "./host-status.ts";

function status(connection: ConnectionView): LinkView {
  return {
    kind: "status",
    connection,
    runtime: { kind: "unchecked" },
    cachedAtMs: 1_000,
    survivesLogout: "unknown",
    survivesReboot: "unknown",
  };
}

/** A client whose statuses the test sets per host. */
function fakeClient(initial: Record<string, LinkView>) {
  const current = new Map(Object.entries(initial));
  const listeners = new Map<string, Set<(view: LinkView) => void>>();
  const reconnect = vi.fn<HostLinkClient["reconnect"]>(async () => {});
  const client: HostLinkClient = {
    subscribe(id, listener) {
      const set = listeners.get(id) ?? new Set();
      listeners.set(id, set);
      set.add(listener);
      const view = current.get(id);
      if (view) listener(view);
      return () => set.delete(listener);
    },
    reconnect,
    cancel: vi.fn<HostLinkClient["cancel"]>(async () => {}),
    disable: vi.fn<HostLinkClient["disable"]>(async () => {}),
  };
  const publish = (id: string, view: LinkView) => {
    current.set(id, view);
    for (const listener of listeners.get(id) ?? []) listener(view);
  };
  return { client, publish, reconnect };
}

function Row({ client }: { client: HostLinkClient }) {
  const [fixing, setFixing] = useState<HostStatusView>();
  const reconnect = vi.fn<() => void>();
  return (
    <>
      <HostLinkStatus
        client={client}
        id="db"
        name="db"
        descriptionId="db-status"
        onReconnect={reconnect}
        onNeedsAttention={setFixing}
      />
      {fixing && (
        <HostFixDialog
          name="db"
          status={fixing}
          onReconnect={() => client.reconnect("db", async () => ({ kind: "cancel" }))}
          onEditHost={() => {}}
          onClose={() => setFixing(undefined)}
        />
      )}
    </>
  );
}

describe("HostLinkStatus", () => {
  it("opens the key review for a changed host key, not a toast", async () => {
    const { client, reconnect } = fakeClient({
      db: status({
        kind: "needsAttention",
        reason: "the host key for db:22 has changed",
        retryAtMs: null,
        class: "hostKey",
      }),
    });
    const view = await render(<Row client={client} />);
    await view.getByRole("button", { name: /^db: Needs attention/ }).click();
    const dialog = view.getByRole("dialog", { name: "Review host key: db" });
    await expect.element(dialog).toBeVisible();
    await expect
      .element(dialog.getByText("The host key does not match the one on record."))
      .toBeVisible();
    await expect.element(dialog.getByText("the host key for db:22 has changed")).toBeVisible();
    await dialog.getByRole("button", { name: "Review and connect" }).click();
    expect(reconnect).toHaveBeenCalledWith("db", expect.any(Function));
  });

  it("names its status by text and shape, and offers Reconnect when unreachable", async () => {
    const { client, publish } = fakeClient({ db: status({ kind: "connected" }) });
    const view = await render(<Row client={client} />);
    await expect.element(view.getByText("Connected", { exact: true })).toBeInTheDocument();
    publish(
      "db",
      status({ kind: "unreachable", sinceMs: 0, reason: "refused", class: "networkOrDns" }),
    );
    await expect
      .element(view.getByRole("button", { name: /^Reconnect db\. Unreachable/ }))
      .toBeVisible();
    publish("db", status({ kind: "disabled" }));
    await expect.element(view.getByText("Disabled")).toBeVisible();
  });
});

describe("ConnectionCounts", () => {
  it("reads N hosts offline and N reconnecting with names in the tooltip", async () => {
    const { client, publish } = fakeClient({
      a: status({ kind: "unreachable", sinceMs: 0, reason: "x", class: "timeout" }),
      b: status({ kind: "needsAttention", reason: "x", retryAtMs: null, class: "authentication" }),
      c: status({ kind: "connected" }),
    });
    const hosts = [
      { id: "a", name: "alpha" },
      { id: "b", name: "beta" },
      { id: "c", name: "gamma" },
    ];
    const view = await render(<ConnectionCounts client={client} hosts={hosts} />);
    await expect.element(view.getByText("2 hosts offline")).toBeVisible();
    await expect
      .element(view.getByTestId("hosts-offline"))
      .toHaveAttribute("data-tip", "alpha, beta");
    publish(
      "c",
      status({
        kind: "reconnecting",
        attempt: 2,
        retryAtMs: 0,
        reason: "x",
        class: "proxyOrJump",
      }),
    );
    await expect.element(view.getByText("1 reconnecting")).toBeVisible();
    await expect
      .element(view.getByTestId("hosts-reconnecting"))
      .toHaveAttribute("data-tip", "gamma");
  });
});
