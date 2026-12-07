// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useState } from "react";
import { describe, expect, it, vi } from "vitest";
import { render } from "vitest-browser-react";

import type { ConnectionView, ErrorClassView, HostLinkClient, LinkView } from "@/ipc/index.ts";

import { ConnectionCounts } from "./ConnectionCounts.tsx";
import { HostFixDialog, HostLinkStatus } from "./HostLinkStatus.tsx";
import { ERROR_CLASSES, type HostStatusView } from "./host-status.ts";

function status(connection: ConnectionView): HostStatusView {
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

const isClass = (key: string): key is ErrorClassView => key in ERROR_CLASSES;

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
          onOpenUpdates={ignore}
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
        onOpenUpdates={() => {}}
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

  type Leads = "reconnect" | "verifyIdentity" | "editHost" | "openUpdates" | "requirements";

  /**
   * Each class's own action in the dialog and where it leads (spec 4.3-R1).
   * A Record, so a ninth class fails to compile until it has a row.
   */
  const CLASS_ACTIONS: Record<ErrorClassView, { title: string; button: string; leads: Leads }> = {
    networkOrDns: { title: "Reconnect", button: "Reconnect", leads: "reconnect" },
    timeout: { title: "Reconnect", button: "Reconnect", leads: "reconnect" },
    proxyOrJump: { title: "Check jump hosts", button: "Edit host", leads: "editHost" },
    authentication: { title: "Sign in", button: "Sign in", leads: "reconnect" },
    hostKey: { title: "Review host key", button: "Verify identity", leads: "verifyIdentity" },
    missingPermission: { title: "Review access", button: "Review access", leads: "reconnect" },
    runtimeNeedsUpdate: {
      title: "Update the runtime",
      button: "Open updates",
      leads: "openUpdates",
    },
    unsupportedPlatform: {
      title: "Unsupported platform",
      button: "Show requirements",
      leads: "requirements",
    },
  };

  type Spies = Record<Exclude<Leads, "requirements">, () => void>;

  function Fix({ klass, spies }: { klass: ErrorClassView; spies: Spies }) {
    const [open, setOpen] = useState(true);
    if (!open) return <p>closed</p>;
    return (
      <HostFixDialog
        name="db"
        status={status({ kind: "needsAttention", reason: "x", retryAtMs: null, class: klass })}
        onReconnect={async () => spies.reconnect()}
        onVerifyIdentity={spies.verifyIdentity}
        onEditHost={spies.editHost}
        onOpenUpdates={spies.openUpdates}
        onClose={() => setOpen(false)}
      />
    );
  }

  const rows = Object.entries(CLASS_ACTIONS).flatMap(([klass, row]) =>
    isClass(klass) ? [[klass, row] as const] : [],
  );

  it.each(rows)("gives %s its own action", async (klass, { title, button, leads }) => {
    const spies = {
      reconnect: vi.fn<() => void>(),
      verifyIdentity: vi.fn<() => void>(),
      editHost: vi.fn<() => void>(),
      openUpdates: vi.fn<() => void>(),
    };
    const view = await render(<Fix klass={klass} spies={spies} />);
    const dialog = view.getByRole("dialog", { name: `${title}: db` });
    await expect.element(dialog.getByText(ERROR_CLASSES[klass].message)).toBeVisible();
    // The generic label is gone: every class names its own fix.
    await expect
      .element(dialog.getByRole("button", { name: "Review and connect" }))
      .not.toBeInTheDocument();
    await dialog.getByRole("button", { name: button, exact: true }).click();
    // Show requirements opens them in place; every other action leaves the dialog.
    const stays = leads === "requirements";
    const shown = stays
      ? dialog.getByRole("region", { name: "Platform requirements" })
      : view.getByText("closed");
    await expect.element(shown).toBeVisible();
    expect(dialog.query() !== null).toBe(stays);
    const calls = Object.fromEntries(
      Object.entries(spies).map(([name, spy]) => [name, spy.mock.calls.length]),
    );
    expect(calls).toEqual({
      reconnect: leads === "reconnect" ? 1 : 0,
      verifyIdentity: leads === "verifyIdentity" ? 1 : 0,
      editHost: leads === "editHost" ? 1 : 0,
      openUpdates: leads === "openUpdates" ? 1 : 0,
    });
  });

  /**
   * The link's status for a Herdr core outside the supported range, as the
   * backend gives it (`host_links.rs` `runtime_of` and `runtime_view`, and
   * its test
   * `a_connected_host_whose_herdr_core_needs_an_update_says_so_on_the_runtime_axis`):
   * connected and live, the issue on the runtime axis only.
   */
  const HERDR_TOO_OLD: HostStatusView = {
    kind: "status",
    connection: { kind: "connected" },
    runtime: {
      kind: "needsUpdate",
      name: "herdr",
      version: "0.1.20",
      reason:
        "Herdr 0.1.20 needs an update. Tauminus supports Herdr core protocol generation 1, version 0.1.22 or later",
    },
    freshness: { kind: "live", atMs: 1_000 },
    runtimes: [],
    survivesLogout: "unknown",
    survivesReboot: "unknown",
  };

  it("offers Open updates for a connected host whose runtime needs an update", async () => {
    const onOpenUpdates = vi.fn<() => void>();
    const onReconnect = vi.fn<() => Promise<void>>(async () => {});
    const onClose = vi.fn<() => void>();
    const view = await render(
      <HostFixDialog
        name="db"
        status={HERDR_TOO_OLD}
        onReconnect={onReconnect}
        onVerifyIdentity={ignore}
        onEditHost={ignore}
        onOpenUpdates={onOpenUpdates}
        onClose={onClose}
      />,
    );
    const dialog = view.getByRole("dialog", { name: "Update the runtime: db" });
    await expect
      .element(dialog.getByText("The runtime on the host needs an update."))
      .toBeVisible();
    await expect.element(dialog.getByText(/^Herdr 0\.1\.20 needs an update\./u)).toBeVisible();
    // Connected: nothing to reconnect.
    await expect.element(dialog.getByRole("button", { name: "Reconnect" })).not.toBeInTheDocument();
    await dialog.getByRole("button", { name: "Open updates" }).click();
    expect(onOpenUpdates).toHaveBeenCalledOnce();
    expect(onClose).toHaveBeenCalledOnce();
    expect(onReconnect).not.toHaveBeenCalled();
  });

  it("offers each axis's fix once: a runtime to update on a host that is down", async () => {
    const onOpenUpdates = vi.fn<() => void>();
    const view = await render(
      <HostFixDialog
        name="db"
        status={{
          ...HERDR_TOO_OLD,
          connection: {
            kind: "unreachable",
            sinceMs: 1_000,
            reason: "no route",
            class: "networkOrDns",
          },
          freshness: { kind: "cached", atMs: 1_000 },
        }}
        onReconnect={async () => {}}
        onVerifyIdentity={ignore}
        onEditHost={ignore}
        onOpenUpdates={onOpenUpdates}
        onClose={ignore}
      />,
    );
    // The connection's fix names the dialog; the runtime's stays beside it.
    const dialog = view.getByRole("dialog", { name: "Reconnect: db" });
    await expect.element(dialog.getByRole("button", { name: "Reconnect" })).toBeVisible();
    await expect
      .element(dialog.getByText("The runtime on the host needs an update."))
      .toBeVisible();
    await expect.element(dialog.getByRole("button", { name: "Open updates" })).toBeVisible();
    // A connection class whose fix is Open updates and a runtime that needs
    // one give one button.
    await view.rerender(
      <HostFixDialog
        name="db"
        status={{
          ...HERDR_TOO_OLD,
          connection: {
            kind: "needsAttention",
            reason: "x",
            retryAtMs: null,
            class: "runtimeNeedsUpdate",
          },
        }}
        onReconnect={async () => {}}
        onVerifyIdentity={ignore}
        onEditHost={ignore}
        onOpenUpdates={onOpenUpdates}
        onClose={ignore}
      />,
    );
    const both = view.getByRole("dialog", { name: "Update the runtime: db" });
    await expect.element(both.getByRole("button", { name: "Open updates" })).toBeVisible();
    expect(both.getByRole("button", { name: "Open updates" }).elements()).toHaveLength(1);
    expect(both.getByText("The runtime on the host needs an update.").elements()).toHaveLength(1);
  });

  it("offers no update for a runtime with nothing to fix", async () => {
    const view = await render(
      <HostFixDialog
        name="db"
        status={{ ...HERDR_TOO_OLD, runtime: { kind: "running", version: "0.1.22" } }}
        onReconnect={async () => {}}
        onVerifyIdentity={ignore}
        onEditHost={ignore}
        onOpenUpdates={ignore}
        onClose={ignore}
      />,
    );
    const dialog = view.getByRole("dialog", { name: "Connection: db" });
    await expect.element(dialog.getByText("Running 0.1.22")).toBeVisible();
    await expect
      .element(dialog.getByRole("button", { name: "Open updates" }))
      .not.toBeInTheDocument();
  });

  it("shows the platform requirements in place, and edits the host from them", async () => {
    const onEditHost = vi.fn<() => void>();
    const onReconnect = vi.fn<() => Promise<void>>(async () => {});
    const view = await render(
      <HostFixDialog
        name="db"
        status={status({
          kind: "needsAttention",
          reason: "This host uses a different connection protocol",
          retryAtMs: null,
          class: "unsupportedPlatform",
        })}
        onReconnect={onReconnect}
        onVerifyIdentity={ignore}
        onEditHost={onEditHost}
        onOpenUpdates={ignore}
        onClose={ignore}
      />,
    );
    const dialog = view.getByRole("dialog", { name: "Unsupported platform: db" });
    await expect.element(dialog.getByText("The host's platform is not supported.")).toBeVisible();
    await expect
      .element(dialog.getByText("This host uses a different connection protocol"))
      .toBeVisible();
    const show = dialog.getByRole("button", { name: "Show requirements" });
    await expect.element(show).toHaveAttribute("aria-expanded", "false");
    await expect
      .element(dialog.getByRole("region", { name: "Platform requirements" }))
      .not.toBeInTheDocument();
    // Reconnect stays beside it, for after the protocol is changed back.
    await expect.element(dialog.getByRole("button", { name: "Reconnect" })).toBeVisible();

    await show.click();
    const requirements = dialog.getByRole("region", { name: "Platform requirements" });
    await expect.element(requirements).toBeVisible();
    await expect
      .element(requirements.getByText("The host is saved with the SSH protocol."))
      .toBeVisible();
    await expect
      .element(
        requirements.getByText(
          "Telnet and Mosh hosts open terminals, but the app does not watch their link.",
        ),
      )
      .toBeVisible();
    await expect
      .element(
        requirements.getByText(
          "To watch this host, edit it and choose SSH as its protocol, then reconnect.",
        ),
      )
      .toBeVisible();
    const hide = dialog.getByRole("button", { name: "Hide requirements" });
    await expect.element(hide).toHaveAttribute("aria-expanded", "true");
    await expect
      .element(hide)
      .toHaveAttribute("aria-controls", requirements.element().getAttribute("id") ?? "");

    await requirements.getByRole("button", { name: "Edit host" }).click();
    expect(onEditHost).toHaveBeenCalledOnce();
    expect(onReconnect).not.toHaveBeenCalled();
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
