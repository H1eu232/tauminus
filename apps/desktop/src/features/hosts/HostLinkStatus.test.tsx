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
    freshness: { kind: "cached", atMs: 1_000 },
    runtimes: [],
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

const ignore = () => {};

function Row({
  client,
  onEditHost = ignore,
  onVerifyIdentity = ignore,
}: {
  client: HostLinkClient;
  onEditHost?: () => void;
  onVerifyIdentity?: () => void;
}) {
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
          onVerifyIdentity={onVerifyIdentity}
          onEditHost={onEditHost}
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
    const onVerifyIdentity = vi.fn<() => void>();
    const view = await render(<Row client={client} onVerifyIdentity={onVerifyIdentity} />);
    await view.getByRole("button", { name: /^db: Needs attention/ }).click();
    const dialog = view.getByRole("dialog", { name: "Review host key: db" });
    await expect.element(dialog).toBeVisible();
    await expect
      .element(dialog.getByText("The host key does not match the one on record."))
      .toBeVisible();
    await expect.element(dialog.getByText("the host key for db:22 has changed")).toBeVisible();
    // A reconnect would only meet the same changed key: the review goes on
    // to Verify identity, which compares the keys, and to nothing else.
    await expect
      .element(dialog.getByRole("button", { name: "Review and connect" }))
      .not.toBeInTheDocument();
    await expect.element(dialog.getByRole("button", { name: "Reconnect" })).not.toBeInTheDocument();
    await dialog.getByRole("button", { name: "Verify identity" }).click();
    expect(onVerifyIdentity).toHaveBeenCalledOnce();
    expect(reconnect).not.toHaveBeenCalled();
    await expect.element(dialog).not.toBeInTheDocument();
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

describe("a refused jump host", () => {
  it("keeps Reconnect on the row and opens the jump host fix from it", async () => {
    const { client, reconnect } = fakeClient({
      db: status({
        kind: "unreachable",
        sinceMs: 0,
        reason: "the jump host bastion refused forwarding",
        class: "proxyOrJump",
      }),
    });
    const onEditHost = vi.fn<() => void>();
    const view = await render(<Row client={client} onEditHost={onEditHost} />);
    await expect
      .element(view.getByRole("button", { name: /^Reconnect db\. Unreachable/ }))
      .toBeVisible();
    await view.getByRole("button", { name: "Check jump hosts for db" }).click();
    const dialog = view.getByRole("dialog", { name: "Check jump hosts: db" });
    await expect
      .element(dialog.getByText("The proxy or jump host did not pass the connection on."))
      .toBeVisible();
    // Both the class's own fix and Reconnect are there.
    await expect.element(dialog.getByRole("button", { name: "Edit host" })).toBeVisible();
    await dialog.getByRole("button", { name: "Reconnect" }).click();
    expect(reconnect).toHaveBeenCalledWith("db", expect.any(Function));
  });
});

describe("HostFixDialog", () => {
  it("shows attempt, next try and reason with runtime and freshness", async () => {
    const reconnecting: HostStatusView = {
      kind: "status",
      connection: {
        kind: "reconnecting",
        attempt: 3,
        retryAtMs: Date.UTC(2026, 0, 1, 12),
        reason: "The SSH link stopped answering",
        class: "timeout",
      },
      runtime: { kind: "running", version: "3.6a" },
      freshness: { kind: "cached", atMs: Date.UTC(2026, 0, 1, 11) },
      runtimes: [],
      survivesLogout: "yes",
      survivesReboot: "unknown",
    };
    const view = await render(
      <HostFixDialog
        name="db"
        status={reconnecting}
        onReconnect={async () => {}}
        onVerifyIdentity={() => {}}
        onEditHost={() => {}}
        onClose={() => {}}
      />,
    );
    const dialog = view.getByRole("dialog", { name: "Reconnect: db" });
    await expect
      .element(
        dialog.getByText(
          /^Reconnecting, attempt 3, next try .+: The host did not answer in time\.$/,
        ),
      )
      .toBeVisible();
    await expect.element(dialog.getByText("The SSH link stopped answering")).toBeVisible();
    await expect.element(dialog.getByText("Running 3.6a")).toBeVisible();
    await expect.element(dialog.getByText(/^Cached at /)).toBeVisible();
    await expect.element(dialog.getByRole("button", { name: "Reconnect" })).toBeVisible();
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
