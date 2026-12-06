// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { beforeEach, describe, expect, it } from "vitest";
import { page } from "vitest/browser";
import { render } from "vitest-browser-react";

import "@/design/tokens.css";
import "@/design/primitives.css";
import { fakeInventory, fakePreflight } from "@/ipc/fake-preflight.ts";
import type { InstallClient, InventoryView, PreflightClient } from "@/ipc/index.ts";
import { FakeInstalls } from "@/ipc/fake-install.ts";
import { fakeSettings } from "@/ipc/fake-settings.ts";

import { SettingsDialog } from "./SettingsDialog.tsx";

const HOSTS = [
  { id: "h1", name: "dev-box", ssh: true },
  { id: "h2", name: "router", ssh: false },
];

beforeEach(() => fakeInventory.reset());

function open(host?: string) {
  return render(
    <SettingsDialog
      client={fakeSettings()}
      hosts={HOSTS}
      group="terminal"
      host={host}
      preflight={fakePreflight()}
      onClose={() => undefined}
    />,
  );
}

describe("Terminal group environment", () => {
  it("reads the stored inventory without checking, then shows what a check found", async () => {
    await open();
    await expect.element(page.getByText("Not checked yet.")).toBeVisible();
    expect(fakeInventory.now).toBe(1_700_000_000_000);
    await page.getByRole("button", { name: "Check environment" }).click();
    await expect.element(page.getByText("Shells")).toBeVisible();
    await expect.element(page.getByText(/codex, codex 1.0, installed, Signed in/)).toBeVisible();
    await expect.element(page.getByText(/opencode, 1.0, installed, Sign-in unknown/)).toBeVisible();
  });

  it("shows a failed check with its reason and keeps the last known shells", async () => {
    await open();
    await page.getByRole("button", { name: "Check environment" }).click();
    await expect.element(page.getByText("Shells")).toBeVisible();
    fakeInventory.failChecksWith = "connection refused";
    await page.getByRole("button", { name: "Check environment" }).click();
    await expect.element(page.getByText("Check failed").first()).toBeVisible();
    await expect.element(page.getByText("connection refused").first()).toBeVisible();
    await expect.element(page.getByText(/bash, bash 5/)).toBeVisible();
  });

  it("keeps each host's inventory apart", async () => {
    await fakePreflight().run(null);
    await open("h1");
    await expect.element(page.getByText("Not checked yet.")).toBeVisible();
  });

  it("offers no check for a non-SSH host", async () => {
    await open("h2");
    await expect.element(page.getByText(/is not an SSH host/)).toBeVisible();
  });

  it("labels a fact kept from an earlier check with its own time, and not a fresh one", async () => {
    const capability = { enabled: true, needsUpdate: false, reason: null };
    const view: InventoryView = {
      defaultShell: null,
      tmuxControl: capability,
      herdrBackgroundSessions: capability,
      probes: [
        {
          group: "shells",
          status: "found",
          reason: "no account entry: the login shell is unverified",
          checkedMs: 2_000_000,
          observedMs: 2_000_000,
          data: [
            {
              name: "bash",
              path: "/bin/bash",
              version: "5.2",
              signedIn: "unknown",
              login: false,
              args: [],
              observedMs: 2_000_000,
            },
            {
              name: "zsh",
              path: "/opt/x/zsh",
              version: "5.9",
              signedIn: "unknown",
              login: true,
              args: [],
              observedMs: 1_000_000,
            },
          ],
        },
      ],
    };
    const client: PreflightClient = {
      get: () => Promise.resolve(view),
      run: () => Promise.resolve(view),
      setDefaultShell: () => Promise.resolve(view),
    };
    await render(
      <SettingsDialog
        client={fakeSettings()}
        hosts={HOSTS}
        group="terminal"
        preflight={client}
        onClose={() => undefined}
      />,
    );
    await expect.element(page.getByText(/zsh, 5.9, last seen/)).toBeVisible();
    await expect.element(page.getByText(/^bash, 5.2$/)).toBeVisible();
  });
});

const CAP = { enabled: true, needsUpdate: false, reason: null };

function runtimesView(
  status: string,
  data: InventoryView["probes"][number]["data"],
): InventoryView {
  return {
    defaultShell: null,
    tmuxControl: CAP,
    herdrBackgroundSessions: CAP,
    probes: [{ group: "runtimes", status, reason: null, checkedMs: 1, observedMs: 1, data }],
  };
}

/** A status that answers when the test says so. */
function slowStatus() {
  const slow: { promise: Promise<number | null>; answer: (v: number | null) => void } = {
    promise: Promise.resolve(null),
    answer: () => undefined,
  };
  slow.promise = new Promise<number | null>((resolve) => {
    slow.answer = resolve;
  });
  return slow;
}

function withRuntimes(view: InventoryView, installs: InstallClient) {
  const client: PreflightClient = {
    get: () => Promise.resolve(view),
    run: () => Promise.resolve(view),
    setDefaultShell: () => Promise.resolve(view),
  };
  return render(
    <SettingsDialog
      client={fakeSettings()}
      hosts={HOSTS}
      group="terminal"
      preflight={client}
      installs={installs}
      onClose={() => undefined}
    />,
  );
}

/** An install client whose slot is `phase` and whose pending-check state is `unknownSinceMs`. */
async function pending(phase: string, unknownSinceMs: () => number | null): Promise<InstallClient> {
  const installs = new FakeInstalls();
  const base = await installs.status(null);
  return {
    plan: (host, runtime) => installs.plan(host, runtime),
    run: (host, id, name, on) => installs.run(host, id, name, on),
    status: () =>
      Promise.resolve({
        ...base,
        phase,
        outcome:
          phase === "ended"
            ? {
                kind: "interrupted",
                message: "Tauminus was closed during the install.",
                retry: true,
                exit: null,
                version: null,
              }
            : null,
        unknownSinceMs: unknownSinceMs(),
      }),
    postpone: (host, id) => installs.postpone(host, id),
    cancel: (host) => installs.cancel(host),
    recheck: (host) => installs.recheck(host),
    dismiss: (host) => installs.dismiss(host),
  };
}

describe("Terminal group install offer", () => {
  it("offers Install tmux and Install Herdr Core when the check found no runtime", async () => {
    const installs = new FakeInstalls();
    await withRuntimes(runtimesView("notFound", []), installs);
    await expect.element(page.getByRole("button", { name: "Install tmux" })).toBeVisible();
    await expect.element(page.getByRole("button", { name: "Install Herdr Core" })).toBeVisible();
    expect(installs.calls).toHaveLength(0);
  });

  it("offers no tmux when tmux is there, and nothing when the check failed", async () => {
    const tmux = {
      name: "tmux",
      path: "/usr/bin/tmux",
      version: "3.4",
      signedIn: "unknown",
      login: false,
      args: [],
      observedMs: 1,
    };
    const found = await withRuntimes(runtimesView("found", [tmux]), new FakeInstalls());
    await expect.element(page.getByText("tmux and Herdr")).toBeVisible();
    expect(page.getByRole("button", { name: "Install tmux" }).elements()).toHaveLength(0);
    // Herdr Core keeps its entry, with the manual way, whatever tmux is.
    await expect.element(page.getByRole("button", { name: "Install Herdr Core" })).toBeVisible();
    await found.unmount();
    await withRuntimes(runtimesView("failed", []), new FakeInstalls());
    await expect.element(page.getByText("tmux and Herdr")).toBeVisible();
    expect(page.getByRole("button", { name: "Install tmux" }).elements()).toHaveLength(0);
    expect(page.getByRole("button", { name: "Install Herdr Core" }).elements()).toHaveLength(0);
  });

  it("reads a click as the only start: the dialog plans, and nothing runs before Install", async () => {
    const installs = new FakeInstalls();
    await withRuntimes(runtimesView("notFound", []), installs);
    expect(installs.calls).toHaveLength(0);
    await page.getByRole("button", { name: "Install tmux" }).click();
    await expect.element(page.getByLabelText("Commands")).toBeVisible();
    expect(installs.calls.filter((c) => c.startsWith("run"))).toHaveLength(0);
    expect(installs.calls[0]).toBe("plan h1 tmux".replace("h1", "local"));
  });

  it.each([
    ["neither runtime", "notFound", false],
    ["tmux installed", "found", true],
  ])(
    "explains Herdr Core is not installable and shows the manual way with %s",
    async (_, status, hasTmux) => {
      const tmux = {
        name: "tmux",
        path: "/usr/bin/tmux",
        version: "3.4",
        signedIn: "unknown",
        login: false,
        args: [],
        observedMs: 1,
      };
      const installs = new FakeInstalls();
      await withRuntimes(runtimesView(status, hasTmux ? [tmux] : []), installs);
      await page.getByRole("button", { name: "Install Herdr Core" }).click();
      await expect.element(page.getByText(/no package-manager source/)).toBeVisible();
      await expect
        .element(
          page.getByText(/curl -fsSL https:\/\/releases\.herdr\.dev\/core\/install\.sh \| sh/),
        )
        .toBeVisible();
      await expect
        .element(page.getByText(/not an independently signed release manifest/))
        .toBeVisible();
      await expect.element(page.getByText(/hc update/)).toBeVisible();
      await expect.element(page.getByText(/PowerShell/)).toBeVisible();
      // Nothing was planned or run beyond the refused plan.
      expect(installs.calls).toEqual(["plan local herdr-core"]);
    },
  );

  it("asks for Herdr Core's manual way after a tmux install was hidden on the same host", async () => {
    const installs = new FakeInstalls();
    installs.script = { hold: new Promise<void>(() => undefined) };
    await withRuntimes(runtimesView("notFound", []), installs);
    await page.getByRole("button", { name: "Install tmux" }).click();
    await page.getByRole("button", { name: "Install tmux", exact: true }).last().click();
    await expect.element(page.getByText(/Step 2 of 2/)).toBeVisible();
    await page.getByRole("button", { name: "Hide" }).click();
    await page.getByRole("button", { name: "Install Herdr Core" }).click();
    await expect.element(page.getByText("Install Herdr Core on This computer")).toBeVisible();
    await expect.element(page.getByText(/no package-manager source/)).toBeVisible();
    await expect.element(page.getByText(/releases\.herdr\.dev\/core\/install\.sh/)).toBeVisible();
    // The tmux run is not shown under the Herdr title.
    expect(page.getByText(/Step 2 of 2/).elements()).toHaveLength(0);
    expect(installs.calls.filter((c) => c.startsWith("plan"))).toEqual([
      "plan local tmux",
      "plan local herdr-core",
    ]);
  });

  it("says an install was interrupted after a restart, before any check, over the cached state", async () => {
    // The backend read its record at start: a run that was open is held, with its start time.
    const installs = new FakeInstalls();
    const base = await installs.status(null);
    const restarted: InstallClient = {
      plan: (host, runtime) => installs.plan(host, runtime),
      run: (host, id, name, on) => installs.run(host, id, name, on),
      status: () =>
        Promise.resolve({
          ...base,
          phase: "held",
          note: "Tauminus could not confirm that the installer stopped.",
          sinceMs: Date.UTC(2026, 11, 4, 9, 30),
          unknownSinceMs: Date.UTC(2026, 11, 4, 9, 30),
        }),
      postpone: (host, id) => installs.postpone(host, id),
      cancel: (host) => installs.cancel(host),
      recheck: (host) => installs.recheck(host),
      dismiss: (host) => installs.dismiss(host),
    };
    // The cached check still says no runtime was found.
    await withRuntimes(runtimesView("notFound", []), restarted);
    await expect
      .element(page.getByText(/An install on This computer was interrupted/))
      .toBeVisible();
    await expect.element(page.getByText(/it started at/)).toBeVisible();
    await expect
      .element(page.getByText(/unknown until the installer is confirmed gone/))
      .toBeVisible();
  });

  it.each(["ended", "idle", "offered"])(
    "keeps the warning while the host is unknown, with the slot %s",
    async (phase) => {
      // The installer is gone with no check since; the result is shown, dismissed (idle) or an
      // offer is open: the warning does not depend on it.
      const since = Date.UTC(2026, 11, 4, 9, 30);
      await withRuntimes(runtimesView("notFound", []), await pending(phase, () => since));
      await expect
        .element(page.getByText(/An install on This computer was interrupted/))
        .toBeVisible();
    },
  );

  it("names an interruption on another endpoint and leaves this endpoint's result alone", async () => {
    // The saved host points at endpoint B, whose own check is verified. Endpoint A has an
    // interrupted install that still waits for a check of A.
    const installs = new FakeInstalls();
    const base = await installs.status(null);
    const elsewhere: InstallClient = {
      plan: (host, runtime) => installs.plan(host, runtime),
      run: (host, id, name, on) => installs.run(host, id, name, on),
      status: () =>
        Promise.resolve({
          ...base,
          unknownSinceMs: null,
          interrupted: [
            { endpoint: "ops@a.example:22", sinceMs: Date.UTC(2026, 11, 4, 9, 30), current: false },
          ],
        }),
      postpone: (host, id) => installs.postpone(host, id),
      cancel: (host) => installs.cancel(host),
      recheck: (host) => installs.recheck(host),
      dismiss: (host) => installs.dismiss(host),
    };
    await withRuntimes(runtimesView("notFound", []), elsewhere);
    await expect
      .element(page.getByText(/An interrupted install on ops@a\.example:22/))
      .toBeVisible();
    await expect.element(page.getByText(/The check shown for .* is not affected/)).toBeVisible();
    // B's verified result is not marked unknown.
    expect(page.getByText(/unknown until the installer is confirmed gone/).elements()).toHaveLength(
      0,
    );
    await expect.element(page.getByRole("button", { name: "Install tmux" })).toBeVisible();
  });

  it("says nothing once the host is reported known, even beside an interrupted result", async () => {
    await withRuntimes(runtimesView("notFound", []), await pending("ended", () => null));
    await expect.element(page.getByRole("button", { name: "Install tmux" })).toBeVisible();
    expect(page.getByText(/was interrupted/).elements()).toHaveLength(0);
  });

  it("drops the warning when a check run from the open panel ends the unknown state", async () => {
    let unknown: number | null = Date.UTC(2026, 11, 4, 9, 30);
    const installs = await pending("ended", () => unknown);
    const view = runtimesView("notFound", []);
    const client: PreflightClient = {
      get: () => Promise.resolve(view),
      // The check stores an inventory, and the backend ends the unknown state with it.
      run: () => {
        unknown = null;
        return Promise.resolve(view);
      },
      setDefaultShell: () => Promise.resolve(view),
    };
    void render(
      <SettingsDialog
        client={fakeSettings()}
        hosts={HOSTS}
        group="terminal"
        preflight={client}
        installs={installs}
        onClose={() => undefined}
      />,
    );
    await expect
      .element(page.getByText(/An install on This computer was interrupted/))
      .toBeVisible();
    await page.getByRole("button", { name: "Check environment" }).click();
    await expect.poll(() => page.getByText(/was interrupted/).elements().length).toBe(0);
  });

  it("does not let a slow read of the host left behind erase the warning of the new one", async () => {
    // Host A (h1) answers late, saying nothing is pending. By then the scope is host B (h3),
    // which said an interrupted install is waiting for a check.
    const installs = new FakeInstalls();
    const base = await installs.status(null);
    const slow = slowStatus();
    const client: InstallClient = {
      plan: (host, runtime) => installs.plan(host, runtime),
      run: (host, id, name, on) => installs.run(host, id, name, on),
      postpone: (host, id) => installs.postpone(host, id),
      cancel: (host) => installs.cancel(host),
      recheck: (host) => installs.recheck(host),
      dismiss: (host) => installs.dismiss(host),
      status: (host) =>
        host === "h1"
          ? slow.promise.then((unknownSinceMs) => ({ ...base, unknownSinceMs }))
          : Promise.resolve({ ...base, unknownSinceMs: Date.UTC(2026, 11, 4, 9, 30) }),
    };
    const preflight: PreflightClient = {
      get: () => Promise.resolve(runtimesView("notFound", [])),
      run: () => Promise.resolve(runtimesView("notFound", [])),
      setDefaultShell: () => Promise.resolve(runtimesView("notFound", [])),
    };
    const shown = (host: string) => (
      <SettingsDialog
        client={fakeSettings()}
        hosts={[...HOSTS, { id: "h3", name: "db-box", ssh: true }]}
        group="terminal"
        host={host}
        preflight={preflight}
        installs={client}
        onClose={() => undefined}
      />
    );
    const view = await render(shown("h1"));
    await view.rerender(shown("h3"));
    await expect.element(page.getByText(/was interrupted/)).toBeVisible();
    slow.answer(null);
    await new Promise((resolve) => setTimeout(resolve, 50));
    await expect.element(page.getByText(/was interrupted/)).toBeVisible();
  });

  it("does not bring a cleared warning back from a read that began before a check", async () => {
    // The first read (at mount) is slow and says unknown. A check from the open panel reads
    // again, fast, and says nothing is pending. The slow answer then arrives.
    const installs = new FakeInstalls();
    const base = await installs.status(null);
    const slow = slowStatus();
    let reads = 0;
    const client: InstallClient = {
      plan: (host, runtime) => installs.plan(host, runtime),
      run: (host, id, name, on) => installs.run(host, id, name, on),
      postpone: (host, id) => installs.postpone(host, id),
      cancel: (host) => installs.cancel(host),
      recheck: (host) => installs.recheck(host),
      dismiss: (host) => installs.dismiss(host),
      status: () =>
        reads++ === 0
          ? slow.promise.then((unknownSinceMs) => ({ ...base, unknownSinceMs }))
          : Promise.resolve({ ...base, unknownSinceMs: null }),
    };
    await withRuntimes(runtimesView("notFound", []), client);
    await page.getByRole("button", { name: "Check environment" }).click();
    await expect.poll(() => reads).toBeGreaterThan(1);
    slow.answer(Date.UTC(2026, 11, 4, 9, 30));
    await new Promise((resolve) => setTimeout(resolve, 50));
    expect(page.getByText(/was interrupted/).elements()).toHaveLength(0);
  });

  it("says nothing of an interruption when no install is held", async () => {
    await withRuntimes(runtimesView("notFound", []), new FakeInstalls());
    await expect.element(page.getByRole("button", { name: "Install tmux" })).toBeVisible();
    expect(page.getByText(/was interrupted/).elements()).toHaveLength(0);
  });

  it("returns focus to the button that opened the dialog", async () => {
    await withRuntimes(runtimesView("notFound", []), new FakeInstalls());
    const opener = page.getByRole("button", { name: "Install tmux" });
    await opener.click();
    await page.getByRole("button", { name: "Cancel" }).click();
    await expect.element(opener).toHaveFocus();
  });
});
