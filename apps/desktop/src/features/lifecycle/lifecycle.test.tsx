// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import "@/app/styles.css";

import { afterEach, describe, expect, it } from "vitest";
import { page, userEvent } from "vitest/browser";
import { render } from "vitest-browser-react";

import { Root } from "@/app/Root.tsx";
import { AppShell, specFor } from "@/app/shell.ts";
import { tooltipText } from "@/design/Tooltip.tsx";
import { resetTheme } from "@/design/test-support.tsx";
import { connectedLink, connectingLink, unreachableLink } from "@/features/hosts/test-support.ts";
import { SettingsDialog } from "@/features/settings-dialog/SettingsDialog.tsx";
import { NO_TRAY_CLOSE_REASON } from "@/features/settings-dialog/catalog.ts";
import { FakeLifecycle } from "@/ipc/fake-lifecycle.ts";
import { fakeFiles } from "@/ipc/fake-files.ts";
import { fakeForwards } from "@/ipc/fake-forwards.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import { fakeSettings } from "@/ipc/fake-settings.ts";
import { fakeVault } from "@/ipc/fake-vault.ts";
import type {
  FilesClient,
  ForwardsClient,
  HostLinkClient,
  HostView,
  LinkView,
  SessionClient,
  SettingsClient,
  TerminalSession,
  TransferView,
} from "@/ipc/index.ts";

import { QuitDialog } from "./QuitDialog.tsx";
import { computeQuitImpact } from "./quit-impact.ts";

const shells: AppShell[] = [];
afterEach(() => {
  for (const made of shells.splice(0)) made.dispose();
  resetTheme();
});

function makeHost(id: string, label: string): HostView {
  return {
    id,
    label,
    address: `${label}.example`,
    notes: "",
    favourite: false,
    group: null,
    tags: [],
    settings: {},
    target: null,
    problem: null,
    guarded: false,
    forwardsAgent: false,
    forwards: [],
    startup: [],
    protocol: "ssh",
  };
}

function makeFakeSessions() {
  let nextId = 1;
  const closed: number[] = [];
  const client: SessionClient = {
    async localShells() {
      return [];
    },
    async open(): Promise<TerminalSession> {
      const id = nextId++;
      return {
        id,
        async write() {},
        async writeBytes() {},
        async resize() {},
        async acknowledge() {},
        async close() {
          closed.push(id);
        },
      };
    },
  };
  return { client, closed };
}

function makeShell(
  options: {
    trayAvailable?: boolean;
    linuxTrayFallback?: boolean;
    settings?: SettingsClient;
    files?: FilesClient;
    forwards?: ForwardsClient;
    hosts?: HostView[];
    hostLinks?: HostLinkClient;
  } = {},
) {
  const settings = options.settings ?? fakeSettings();
  const { client: sessions, closed } = makeFakeSessions();
  let closeChoice: "tray" | "quit" = "tray";
  let minChoice: "taskbar" | "tray" = "taskbar";

  const lifecycle = new FakeLifecycle({
    trayAvailable: options.trayAvailable ?? true,
    linuxTrayFallback: options.linuxTrayFallback ?? false,
    closeSetting: () => closeChoice,
    minimizeSetting: () => minChoice,
  });

  const hostsClient = fakeHosts();
  if (options.hosts) {
    const seeded = options.hosts;
    hostsClient.list = async () => ({
      hosts: seeded,
      groups: [],
      order: seeded.map((h) => h.id),
      revision: 1,
    });
  }

  const shell = new AppShell({
    sessions,
    hosts: hostsClient,
    ...(options.hostLinks ? { hostLinks: options.hostLinks } : {}),
    vault: fakeVault(),
    ...(options.files ? { files: options.files } : {}),
    ...(options.forwards ? { forwards: options.forwards } : {}),
    userAgent: "Mozilla/5.0 (X11; Linux x86_64)",
    storage: undefined,
    root: document.documentElement,
    clipboard: undefined,
    settings,
    lifecycle,
  });

  shell.subscribe(() => {
    closeChoice = shell.settings.closeBehavior;
    minChoice = shell.settings.minimizeBehavior;
  });
  shells.push(shell);
  return { shell, lifecycle, settings, closed };
}

function asHtml(el: Element): HTMLElement {
  if (!(el instanceof HTMLElement)) throw new Error("expected an HTMLElement");
  return el;
}

describe("window lifecycle, tray, Close and Quit (#145)", () => {
  it("Close with the default setting hides the window, keeps sessions and shows the tray icon", async () => {
    const { shell, lifecycle, closed } = makeShell();
    await shell.settings.load();
    await shell.newLocalTerminal();

    await render(<Root shell={shell} />);
    await userEvent.click(page.getByRole("button", { name: "Close to tray" }));

    await expect.poll(() => lifecycle.windowState).toBe("tray");
    expect(lifecycle.trayIconVisible).toBe(true);
    expect(closed).toHaveLength(0);
    expect(shell.workspace.getSnapshot().tabs).toHaveLength(1);
  });

  it("restoring from the tray shows the same tabs and panes", async () => {
    const { shell, lifecycle } = makeShell();
    await shell.settings.load();
    await shell.newLocalTerminal();
    await shell.newLocalTerminal();
    const beforeTabs = shell.workspace.getSnapshot().tabs.map((t) => ({
      id: t.id,
      focused: t.focused,
    }));

    await render(<Root shell={shell} />);
    await userEvent.click(page.getByRole("button", { name: "Close to tray" }));
    await expect.poll(() => lifecycle.windowState).toBe("tray");

    lifecycle.triggerTrayShow();
    await expect.poll(() => lifecycle.windowState).toBe("open");

    const afterTabs = shell.workspace.getSnapshot().tabs.map((t) => ({
      id: t.id,
      focused: t.focused,
    }));
    expect(afterTabs).toEqual(beforeTabs);
  });

  it("Quit dialog lists counts for local tabs, forwards, transfers and plain SSH sessions per host", async () => {
    const staging = makeHost("h-staging", "staging");
    const edge = makeHost("h-edge", "edge");
    const transfer: TransferView = {
      id: 1,
      session: 1,
      direction: "upload",
      name: "bundle.tar.gz",
      source: "/tmp/bundle.tar.gz",
      destination: "/srv/bundle.tar.gz",
      done: 50,
      total: 100,
      resumedFrom: null,
      status: { kind: "transferring" },
      note: null,
      stopping: false,
      resume: null,
      speed: 10,
      secondsLeft: 5,
      leftover: null,
      cleaning: false,
      revision: 1,
    };

    const impact = computeQuitImpact({
      tabs: [
        {
          id: "t1",
          host: null,
          project: "home",
          kind: "terminal",
          root: { kind: "pane", id: "p1" },
          focused: "p1",
        },
        {
          id: "t2",
          host: null,
          project: "home",
          kind: "agent",
          root: { kind: "pane", id: "p2" },
          focused: "p2",
        },
        {
          id: "t3",
          host: "h-staging",
          project: "api",
          kind: "terminal",
          root: {
            kind: "split",
            id: "s1",
            direction: "row",
            sizes: [0.5, 0.5],
            children: [
              { kind: "pane", id: "p3" },
              { kind: "pane", id: "p4" },
            ],
          },
          focused: "p3",
        },
        {
          id: "t4",
          host: "h-edge",
          project: "web",
          kind: "terminal",
          root: { kind: "pane", id: "p5" },
          focused: "p5",
        },
      ],
      specOf: (paneId) => {
        if (paneId === "p1" || paneId === "p2") return { kind: "local", project: "home" };
        if (paneId === "p3" || paneId === "p4") {
          return {
            kind: "host",
            hostId: "h-staging",
            label: "staging",
            target: {
              destination: { host: "staging.example", port: 22, user: "dev" },
              route: { kind: "direct" },
            },
          };
        }
        return {
          kind: "host",
          hostId: "h-edge",
          label: "edge",
          target: {
            destination: { host: "edge.example", port: 22, user: "dev" },
            route: { kind: "direct" },
          },
        };
      },
      hosts: [staging, edge],
      links: new Map(),
      inventory: new Map(),
      activeForwards: 2,
      transfers: [transfer],
    });

    await render(<QuitDialog impact={impact} onKeepRunning={() => {}} onConfirmQuit={() => {}} />);
    await expect.element(page.getByText("2 local terminal and agent tabs")).toBeVisible();
    await expect.element(page.getByText("2 active port forwards")).toBeVisible();
    await expect.element(page.getByText("1 running SFTP transfer")).toBeVisible();
    await expect.element(page.getByText("2 plain SSH sessions on staging")).toBeVisible();
    await expect.element(page.getByText("1 plain SSH session on edge")).toBeVisible();
  });

  it("an offline tmux host reads 'last seen <time>, state unknown until reconnect'", async () => {
    const devBox = makeHost("h-dev", "dev-box");
    const prodBox = makeHost("h-prod", "prod-box");
    const impact = computeQuitImpact({
      tabs: [],
      specOf: () => undefined,
      hosts: [devBox, prodBox],
      links: new Map<string, LinkView>([
        ["h-dev", connectedLink()],
        ["h-prod", unreachableLink(1_700_000_000_000, "timeout")],
      ]),
      inventory: new Map([
        [
          "h-dev",
          {
            scanning: false,
            error: undefined,
            seen: new Set(),
            view: {
              scanning: false,
              scannedMs: 1_700_000_000_000,
              runtimes: [{ kind: "tmux", state: "running", version: "3.4", reason: null }],
              sessions: [],
              skipped: 0,
              unassigned: 0,
              new: 0,
              spaces: [],
              failure: null,
            },
          },
        ],
        [
          "h-prod",
          {
            scanning: false,
            error: undefined,
            seen: new Set(),
            view: {
              scanning: false,
              scannedMs: 1_700_000_000_000,
              runtimes: [{ kind: "tmux", state: "running", version: "3.4", reason: null }],
              sessions: [],
              skipped: 0,
              unassigned: 0,
              new: 0,
              spaces: [],
              failure: null,
            },
          },
        ],
      ]),
      activeForwards: 0,
      transfers: [],
      formatTime: () => "14:32",
    });

    await render(<QuitDialog impact={impact} onKeepRunning={() => {}} onConfirmQuit={() => {}} />);
    await expect.element(page.getByText("dev-box: tmux session keeps running")).toBeVisible();
    await expect
      .element(page.getByText("prod-box: last seen 14:32, state unknown until reconnect"))
      .toBeVisible();
  });

  it("Keep running has focus and Quit is the danger button", async () => {
    const impact = computeQuitImpact({
      tabs: [],
      specOf: () => undefined,
      hosts: [],
      links: new Map(),
      inventory: new Map(),
      activeForwards: 0,
      transfers: [],
    });

    await render(<QuitDialog impact={impact} onKeepRunning={() => {}} onConfirmQuit={() => {}} />);

    const keepRunning = page.getByRole("button", { name: "Keep running" });
    const quitBtn = page.getByRole("button", { name: "Quit tauminus" });

    await expect.element(keepRunning).toHaveFocus();
    expect(quitBtn.element().className).toContain("tm-btn-danger");
  });

  it("window control tooltips match the setting in effect", async () => {
    const { shell, settings } = makeShell();
    await shell.settings.load();

    await render(<Root shell={shell} />);
    const closeDefault = asHtml(page.getByRole("button", { name: "Close to tray" }).element());
    const minDefault = asHtml(page.getByRole("button", { name: "Minimize" }).element());
    expect(tooltipText(closeDefault)).toBe("Close to tray");
    expect(tooltipText(minDefault)).toBe("Minimize");

    await settings.set("workspace.closeButton", "quit");
    const updated = await settings.set("workspace.minimizeButton", "tray");
    shell.settings.take(updated);

    await expect.element(page.getByRole("button", { name: "Quit Tauminus" })).toBeVisible();
    await expect.element(page.getByRole("button", { name: "Minimize to tray" })).toBeVisible();
    expect(tooltipText(asHtml(page.getByRole("button", { name: "Quit Tauminus" }).element()))).toBe(
      "Quit Tauminus",
    );
    expect(
      tooltipText(asHtml(page.getByRole("button", { name: "Minimize to tray" }).element())),
    ).toBe("Minimize to tray");
  });

  it("tray menu has Show and Quit which opens the same Quit dialog", async () => {
    const { shell, lifecycle } = makeShell();
    await shell.settings.load();

    expect(lifecycle.trayMenu).toEqual(["Show", "Quit"]);

    await render(<Root shell={shell} />);
    await userEvent.click(page.getByRole("button", { name: "Close to tray" }));
    await expect.poll(() => lifecycle.windowState).toBe("tray");

    lifecycle.triggerTrayQuit();

    await expect.poll(() => lifecycle.windowState).toBe("open");
    await expect.element(page.getByRole("dialog", { name: "Quit tauminus?" })).toBeVisible();
  });

  it("on Linux without a tray Close falls back to minimize and Settings says so", async () => {
    const { shell, lifecycle, settings } = makeShell({
      trayAvailable: false,
      linuxTrayFallback: true,
    });
    await shell.settings.load();

    const mounted = await render(<Root shell={shell} />);
    await expect.poll(() => shell.getState().lifecycleStatus.trayAvailable).toBe(false);

    const group = page.getByRole("group", { name: "Window" }).element();
    const closeBtn = group.querySelectorAll("button")[2]!;
    expect(tooltipText(closeBtn)).toBe("Minimize");

    closeBtn.click();
    await expect.poll(() => lifecycle.windowState).toBe("minimized");

    await mounted.unmount();
    await render(
      <SettingsDialog
        client={settings}
        hosts={[]}
        group="workspace"
        trayAvailable={false}
        onClose={() => {}}
      />,
    );
    await expect.element(page.getByText(new RegExp(NO_TRAY_CLOSE_REASON))).toBeVisible();
  });

  it("shows loading, failure, and live updates for SFTP transfers while Quit is open", async () => {
    const activeTransfer: TransferView = {
      id: 1,
      session: 1,
      direction: "upload",
      name: "release.tar.gz",
      source: "/tmp/release.tar.gz",
      destination: "/srv/release.tar.gz",
      done: 50,
      total: 100,
      resumedFrom: null,
      status: { kind: "transferring" },
      note: null,
      stopping: false,
      resume: null,
      speed: 10,
      secondsLeft: 5,
      leftover: null,
      cleaning: false,
      revision: 1,
    };
    const completedTransfer: TransferView = {
      ...activeTransfer,
      done: 100,
      status: { kind: "completed" },
      revision: 2,
    };

    let resolveFirst: ((list: TransferView[]) => void) | undefined;
    let call = 0;
    const files: FilesClient = {
      ...fakeFiles(),
      transfers: () => {
        call += 1;
        if (call === 1) {
          return new Promise<TransferView[]>((resolve) => {
            resolveFirst = resolve;
          });
        }
        if (call === 2) return Promise.resolve([completedTransfer]);
        return Promise.reject(new Error("SFTP queue offline"));
      },
    };

    const { shell } = makeShell({ files });
    await shell.settings.load();
    await render(<Root shell={shell} />);

    // Delayed lookup: shows loading state and disables Quit until transfers are known.
    shell.openQuitDialog();
    await expect.element(page.getByText("Checking active SFTP transfers…")).toBeVisible();
    const quitWhileLoading = page.getByRole("button", { name: "Quit tauminus" });
    await expect.element(quitWhileLoading).toHaveAttribute("aria-disabled", "true");

    resolveFirst?.([activeTransfer]);
    await expect.element(page.getByText("1 running SFTP transfer")).toBeVisible();
    await expect.element(quitWhileLoading).not.toHaveAttribute("aria-disabled", "true");

    // Live refresh while dialog remains open: completed transfer drops the count.
    await expect.poll(() => call, { timeout: 2500 }).toBeGreaterThanOrEqual(2);
    await expect.poll(() => shell.quitImpact().activeTransfers).toBe(0);

    // Re-opening resets state, reports lookup errors with warning, and allows deliberate Quit.
    shell.closeQuitDialog();
    shell.openQuitDialog();
    await expect
      .element(
        page.getByText(
          "Could not check active SFTP transfers: SFTP queue offline. Quitting may stop active transfers.",
        ),
      )
      .toBeVisible();
    const quitOnError = page.getByRole("button", { name: "Quit tauminus" });
    await expect.element(quitOnError).not.toHaveAttribute("aria-disabled", "true");
  });

  it("classifies runtime sessions vs plain SSH and requires confirmed runtime evidence", async () => {
    const tmuxHost: HostView = makeHost("h-tmux", "tmux-box");
    const staleHost: HostView = makeHost("h-stale", "stale-box");

    const impact = computeQuitImpact({
      tabs: [
        // Attached persistent runtime session: NOT a plain SSH session.
        {
          id: "t1",
          host: "h-tmux",
          project: "api",
          kind: "terminal",
          root: { kind: "pane", id: "p-tmux-shell" },
          focused: "p-tmux-shell",
        },
        // Explicit plain SSH pane on the same host: IS counted as plain SSH.
        {
          id: "t2",
          host: "h-tmux",
          project: "api",
          kind: "terminal",
          root: { kind: "pane", id: "p-explicit-plain" },
          focused: "p-explicit-plain",
        },
        // Restored runtime placeholder on a host whose clean scan says tmux is not running.
        {
          id: "t3",
          host: "h-stale",
          project: "web",
          kind: "terminal",
          root: { kind: "pane", id: "p-stale-tmux" },
          focused: "p-stale-tmux",
        },
      ],
      specOf: (paneId) => {
        if (paneId === "p-tmux-shell") {
          return {
            kind: "runtime",
            hostId: "h-tmux",
            label: "tmux-box",
            key: { instance: "i-tmux", runtimeId: "$1" },
            witness: 1_700_000_000,
          };
        }
        if (paneId === "p-explicit-plain") {
          return {
            kind: "host",
            hostId: "h-tmux",
            label: "tmux-box",
            plain: true,
            target: {
              destination: { host: "tmux-box.example", port: 22, user: "dev" },
              route: { kind: "direct" },
            },
          };
        }
        return {
          kind: "runtime",
          hostId: "h-stale",
          label: "stale-box",
          key: { instance: "i-stale", runtimeId: "$2" },
          witness: 1_700_000_000,
        };
      },
      hosts: [tmuxHost, staleHost],
      links: new Map<string, LinkView>([
        ["h-tmux", connectedLink()],
        ["h-stale", connectedLink()],
      ]),
      inventory: new Map([
        [
          "h-tmux",
          {
            scanning: false,
            error: undefined,
            seen: new Set(),
            view: {
              scanning: false,
              scannedMs: 1_700_000_000_000,
              runtimes: [{ kind: "tmux", state: "running", version: "3.4", reason: null }],
              sessions: [],
              skipped: 0,
              unassigned: 0,
              new: 0,
              spaces: [],
              failure: null,
            },
          },
        ],
        [
          "h-stale",
          {
            scanning: false,
            error: undefined,
            seen: new Set(),
            view: {
              scanning: false,
              scannedMs: 1_700_000_000_000,
              runtimes: [{ kind: "tmux", state: "notRunning", version: "3.4", reason: null }],
              sessions: [],
              skipped: 0,
              unassigned: 0,
              new: 0,
              spaces: [],
              failure: null,
            },
          },
        ],
      ]),
      activeForwards: 0,
      transfers: [],
    });

    await render(<QuitDialog impact={impact} onKeepRunning={() => {}} onConfirmQuit={() => {}} />);
    await expect.element(page.getByText("1 plain SSH session on tmux-box")).toBeVisible();
    await expect.element(page.getByText("tmux-box: tmux session keeps running")).toBeVisible();
    expect(impact.keeping.some((h) => h.hostId === "h-stale")).toBe(false);
    expect(impact.unknown.some((h) => h.hostId === "h-stale")).toBe(false);
  });

  it("counts only listening port forwards and ignores failed forward rows", async () => {
    const forwards: ForwardsClient = {
      ...fakeForwards(() => "ok"),
      status: async () => [
        {
          host: "h1",
          rule: "ok",
          port: 5432,
          starting: false,
          open: 1,
          total: 1,
          resets: 0,
          ended: null,
          transportConnected: true,
          phase: "active",
          spaces: [],
          failure: null,
          service: { state: "answering", at: null, cause: null },
          running: null,
          exposed: false,
          applying: false,
        },
        {
          host: "h1",
          rule: "failed-bind",
          port: null,
          starting: false,
          open: 0,
          total: 0,
          resets: 0,
          ended: "address already in use",
          transportConnected: false,
          phase: "failed",
          spaces: [],
          failure: {
            kind: "portInUse",
            message: "address already in use",
            port: 8080,
            owner: null,
            suggestion: null,
          },
          service: { state: "notChecked", at: null, cause: null },
          running: null,
          exposed: false,
          applying: false,
        },
      ],
    };

    const { shell } = makeShell({ forwards });
    await shell.forwards?.refresh();
    expect(shell.quitImpact().activeForwards).toBe(1);
  });

  it("updates Close tooltip and Settings live when a Linux tray host disappears", async () => {
    const { shell, lifecycle } = makeShell({ trayAvailable: true, linuxTrayFallback: false });
    await shell.settings.load();

    await render(<Root shell={shell} />);
    expect(tooltipText(asHtml(page.getByRole("button", { name: "Close to tray" }).element()))).toBe(
      "Close to tray",
    );

    // Tray host disappears while the window is visible.
    lifecycle.setTrayAvailable(false, true);

    await expect.poll(() => shell.getState().lifecycleStatus.trayAvailable).toBe(false);
    const group = page.getByRole("group", { name: "Window" }).element();
    const closeBtn = group.querySelectorAll("button")[2]!;
    expect(tooltipText(closeBtn)).toBe("Minimize");

    // Opening Settings now explains the Linux minimize fallback.
    shell.settings.open({ group: "workspace" });
    await expect.element(page.getByText(new RegExp(NO_TRAY_CLOSE_REASON))).toBeVisible();
  });

  it("keeps one transfer lookup in flight so slow (>1s) lookups are never discarded by polling", async () => {
    const activeTransfer: TransferView = {
      id: 9,
      session: 1,
      direction: "download",
      name: "backup.sql",
      source: "/srv/backup.sql",
      destination: "/tmp/backup.sql",
      done: 10,
      total: 100,
      resumedFrom: null,
      status: { kind: "transferring" },
      note: null,
      stopping: false,
      resume: null,
      speed: 10,
      secondsLeft: 9,
      leftover: null,
      cleaning: false,
      revision: 1,
    };

    let calls = 0;
    let resolveFirst: ((list: TransferView[]) => void) | undefined;
    let resolveSecond: ((list: TransferView[]) => void) | undefined;
    const files: FilesClient = {
      ...fakeFiles(),
      transfers: () => {
        calls += 1;
        if (calls === 1) {
          return new Promise<TransferView[]>((resolve) => {
            resolveFirst = resolve;
          });
        }
        return new Promise<TransferView[]>((resolve) => {
          resolveSecond = resolve;
        });
      },
    };

    const { shell } = makeShell({ files });
    await shell.settings.load();
    await render(<Root shell={shell} />);

    shell.openQuitDialog();
    await expect.element(page.getByText("Checking active SFTP transfers…")).toBeVisible();

    // Wait past the 1s poll tick while the first lookup is still in flight.
    await new Promise((r) => setTimeout(r, 1150));
    expect(calls).toBe(1);

    // First slow response lands instead of being discarded.
    resolveFirst?.([activeTransfer]);
    await expect.element(page.getByText("1 running SFTP transfer")).toBeVisible();

    // Next poll starts a second lookup; when it finishes with 0 active transfers, count updates.
    await expect.poll(() => calls, { timeout: 2000 }).toBe(2);
    resolveSecond?.([{ ...activeTransfer, status: { kind: "completed" }, revision: 2 }]);
    await expect.poll(() => shell.quitImpact().activeTransfers).toBe(0);
  });

  it("counts specFor(host) as plain SSH, rejects stale rescanning inventory, and lists Herdr-only hosts", async () => {
    const baseHost: HostView = {
      ...makeHost("h-edited", "edited-box"),
      target: {
        destination: { host: "edited-box.example", port: 22, user: "dev" },
        route: { kind: "direct" },
      },
    };
    const openedSpec = specFor(baseHost);
    if (typeof openedSpec === "string") throw new Error("expected SessionSpec");

    const reconnectingHost: HostView = makeHost("h-reconn", "reconn-box");
    const herdrHost: HostView = makeHost("h-herdr", "herdr-box");

    const impact = computeQuitImpact({
      tabs: [
        {
          id: "t-edited",
          host: "h-edited",
          project: "api",
          kind: "terminal",
          root: { kind: "pane", id: "p-edited" },
          focused: "p-edited",
        },
      ],
      specOf: (paneId) => (paneId === "p-edited" ? openedSpec : undefined),
      hosts: [baseHost, reconnectingHost, herdrHost],
      links: new Map<string, LinkView>([
        ["h-edited", connectingLink()],
        ["h-reconn", connectedLink()],
        ["h-herdr", connectedLink(["herdr"])],
      ]),
      inventory: new Map([
        [
          "h-reconn",
          {
            // Reconnected, new scan still running: old view must NOT be treated as confirmed.
            scanning: true,
            error: undefined,
            seen: new Set(),
            view: {
              scanning: true,
              scannedMs: 1_700_000_000_000,
              runtimes: [{ kind: "tmux", state: "running", version: "3.4", reason: null }],
              sessions: [],
              skipped: 0,
              unassigned: 0,
              new: 0,
              spaces: [],
              failure: null,
            },
          },
        ],
      ]),
      activeForwards: 0,
      transfers: [],
      formatTime: () => "15:10",
    });

    await render(<QuitDialog impact={impact} onKeepRunning={() => {}} onConfirmQuit={() => {}} />);
    // Already-open plain SSH pane stays counted as stopping even after host.joinsTmux was edited.
    await expect.element(page.getByText("1 plain SSH session on edited-box")).toBeVisible();
    // Reconnecting host whose new scan is still running is shown as state unknown, not keeping.
    await expect
      .element(page.getByText("reconn-box: last seen 15:10, state unknown until reconnect"))
      .toBeVisible();
    expect(impact.keeping.some((h) => h.hostId === "h-reconn")).toBe(false);
    // Connected Herdr-only host is listed as keeping its Herdr session running.
    await expect.element(page.getByText("herdr-box: herdr session keeps running")).toBeVisible();
  });

  it("overrides older connection tmux snapshot after a no-server rescan and keeps offline Herdr hosts visible", async () => {
    const stoppedTmuxHost: HostView = makeHost("h-stopped", "stopped-tmux");
    const offlineHerdrHost: HostView = makeHost("h-herdr-off", "herdr-offline");

    const impact = computeQuitImpact({
      tabs: [],
      specOf: () => undefined,
      hosts: [stoppedTmuxHost, offlineHerdrHost],
      links: new Map<string, LinkView>([
        // Initial connection snapshot had tmux, but a newer settled scan says tmux stopped.
        ["h-stopped", connectedLink(["tmux"])],
        // Previously confirmed Herdr-only host is now unreachable.
        ["h-herdr-off", unreachableLink(1_700_000_000_000, "network down")],
      ]),
      inventory: new Map([
        [
          "h-stopped",
          {
            scanning: false,
            error: undefined,
            seen: new Set(),
            view: {
              scanning: false,
              scannedMs: 1_700_000_005_000,
              runtimes: [{ kind: "tmux", state: "notRunning", version: "3.4", reason: null }],
              sessions: [],
              skipped: 0,
              unassigned: 0,
              new: 0,
              spaces: [],
              failure: null,
            },
          },
        ],
      ]),
      lastConfirmed: new Map([
        ["h-herdr-off", { runtime: "herdr", observedMs: 1_700_000_000_000 }],
      ]),
      activeForwards: 0,
      transfers: [],
      formatTime: () => "16:45",
    });

    await render(<QuitDialog impact={impact} onKeepRunning={() => {}} onConfirmQuit={() => {}} />);
    // Newer no-server rescan overrides the older connection tmux snapshot.
    expect(impact.keeping.some((h) => h.hostId === "h-stopped")).toBe(false);
    // Offline Herdr-only host retains its last confirmed runtime and shows last seen / unknown.
    await expect
      .element(page.getByText("herdr-offline: last seen 16:45, state unknown until reconnect"))
      .toBeVisible();
  });

  it("preserves live window maximize state across tray availability changes and Quit cancellation", async () => {
    const { shell, lifecycle, settings } = makeShell({
      trayAvailable: true,
      linuxTrayFallback: false,
    });
    await shell.settings.load();
    const updated = await settings.set("workspace.closeButton", "quit");
    shell.settings.take(updated);

    await render(<Root shell={shell} />);
    // Start unmaximized -> maximize the window.
    await userEvent.click(page.getByRole("button", { name: "Maximize" }));
    await expect.element(page.getByRole("button", { name: "Restore down" })).toBeVisible();

    // Lose the tray while maximized.
    lifecycle.setTrayAvailable(false, true);
    await expect.poll(() => shell.getState().lifecycleStatus.trayAvailable).toBe(false);

    // Close with Quit configured -> Keep running: maximize state must remain "Restore down".
    await userEvent.click(page.getByRole("button", { name: "Quit Tauminus" }));
    await expect.element(page.getByRole("dialog", { name: "Quit tauminus?" })).toBeVisible();
    await userEvent.click(page.getByRole("button", { name: "Keep running" }));

    await expect.element(page.getByRole("button", { name: "Restore down" })).toBeVisible();
  });

  it("retains confirmed Herdr runtime before the first Quit and does not revive older tmux after a failed rescan", async () => {
    const herdrHost = makeHost("h-herdr-early", "early-herdr");
    const listeners = new Map<string, (view: LinkView) => void>();
    const hostLinks: HostLinkClient = {
      subscribe(id, status) {
        listeners.set(id, status);
        return () => {
          listeners.delete(id);
        };
      },
      async reconnect() {},
      async cancel() {},
      async disable() {},
    };

    const { shell } = makeShell({ hosts: [herdrHost], hostLinks });
    await shell.hosts.load();
    await expect.poll(() => listeners.has("h-herdr-early")).toBe(true);

    // Host connects with Herdr, then goes unreachable BEFORE Quit is ever opened.
    listeners.get("h-herdr-early")?.(connectedLink(["herdr"], 1_700_000_000_000));
    listeners.get("h-herdr-early")?.(unreachableLink(1_700_000_060_000, "lost link"));

    const earlyImpact = shell.quitImpact(() => "17:01");
    expect(earlyImpact.unknown).toEqual([
      {
        hostId: "h-herdr-early",
        hostName: "early-herdr",
        runtime: "herdr",
        text: "last seen 17:01, state unknown until reconnect",
      },
    ]);

    // After a clean scan at t=2000 confirms tmux stopped, a later failed scan
    // must NOT revive the older t=1000 connection snapshot as "keeps running".
    const flappedTmuxHost: HostView = makeHost("h-flap", "flap-tmux");
    const failedAfterStop = computeQuitImpact({
      tabs: [],
      specOf: () => undefined,
      hosts: [flappedTmuxHost],
      links: new Map<string, LinkView>([["h-flap", connectedLink(["tmux"], 1_000)]]),
      inventory: new Map([
        [
          "h-flap",
          {
            scanning: false,
            error: undefined,
            seen: new Set(),
            view: {
              scanning: false,
              scannedMs: 2_000,
              runtimes: [{ kind: "tmux", state: "notRunning", version: "3.4", reason: null }],
              sessions: [],
              skipped: 0,
              unassigned: 0,
              new: 0,
              spaces: [],
              failure: {
                kind: "timeout",
                message: "rescan timed out",
                atMs: 3_000,
              },
            },
          },
        ],
      ]),
      activeForwards: 0,
      transfers: [],
    });
    expect(failedAfterStop.keeping).toHaveLength(0);
    expect(failedAfterStop.unknown).toHaveLength(0);

    // Conversely, a failed FIRST inventory scan (`scannedMs: null`, no prior
    // successful scan) must NOT discard a positive tmux result from the current connection.
    const failedFirstScanHost: HostView = makeHost("h-first-fail", "first-fail-tmux");
    const failedFirstImpact = computeQuitImpact({
      tabs: [],
      specOf: () => undefined,
      hosts: [failedFirstScanHost],
      links: new Map<string, LinkView>([["h-first-fail", connectedLink(["tmux"], 1_000)]]),
      inventory: new Map([
        [
          "h-first-fail",
          {
            scanning: false,
            error: undefined,
            seen: new Set(),
            view: {
              scanning: false,
              scannedMs: null,
              runtimes: [],
              sessions: [],
              skipped: 0,
              unassigned: null,
              new: 0,
              spaces: [],
              failure: {
                kind: "timeout",
                message: "first scan timed out",
                atMs: 1_500,
              },
            },
          },
        ],
      ]),
      activeForwards: 0,
      transfers: [],
    });
    expect(failedFirstImpact.keeping).toEqual([
      { hostId: "h-first-fail", hostName: "first-fail-tmux", runtime: "tmux" },
    ]);
  });

  it("routes menu and palette Quit through native cancellation so a pending Close probe cannot hide the Quit dialog", async () => {
    const { shell, lifecycle } = makeShell({ trayAvailable: true });
    await shell.newLocalTerminal();
    await render(<Root shell={shell} />);

    // Native Close starts an async tray probe.
    const probeToken = lifecycle.beginDeferredClose();
    // Before the probe completes, the user invokes Quit from the app menu or command palette.
    shell.commands.run("app.quit");
    await expect.element(page.getByRole("dialog", { name: "Quit tauminus?" })).toBeVisible();
    expect(lifecycle.quitRequestedCount).toBe(1);

    // The earlier Close probe resolves (both success and fallback): it must be ignored.
    expect(lifecycle.resolveDeferredClose(probeToken, true)).toBe(false);
    expect(lifecycle.resolveDeferredClose(probeToken, false)).toBe(false);
    expect(lifecycle.windowState).toBe("open");
    await expect.element(page.getByRole("dialog", { name: "Quit tauminus?" })).toBeVisible();
  });
});
