// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { page as browserPage, userEvent } from "vitest/browser";
import { render } from "vitest-browser-react";

import { Root } from "@/app/Root.tsx";
import {
  connectedLink,
  reconnectingLink,
  stateUnavailableLink,
} from "@/features/hosts/test-support.ts";
import type { TerminalController } from "@/features/terminal/controller.ts";
import { paneIds } from "@/features/workspace/layout.ts";
import { HOME_TERMINAL, MAX_PANES } from "@/features/workspace/workspace.ts";
import { fakeSessions } from "@/ipc/fake.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import {
  fakeMigrationNotice,
  fakeMigrationNoticeControls,
  fakeRuntimeClient,
  fakeRuntimeControls,
} from "@/ipc/fake-runtime.ts";
import { fakeVault } from "@/ipc/fake-vault.ts";
import { fakeWorkspace } from "@/ipc/fake-workspace.ts";
import type { HostLinkClient, LinkView } from "@/ipc/host-links.ts";
import type { SessionKeyView } from "@/ipc/index.ts";
import "@/app/styles.css";

import { AppShell } from "./shell.ts";

/** Waits take patience on a loaded machine: an open is a timer and a round trip. */
const PATIENT = { timeout: 5000 };
const waitFor = (check: () => unknown, options = PATIENT) => vi.waitFor(check, options);

const shells: AppShell[] = [];
beforeEach(() => fakeRuntimeControls.reset());
afterEach(() => {
  for (const made of shells.splice(0)) made.dispose();
});

async function setup(
  options: {
    defaultRuntime?: (host: string) => "plain" | "tmux";
    hostLinks?: HostLinkClient;
  } = {},
) {
  const hosts = fakeHosts();
  await hosts.saveHost({ label: "work", address: "reconnect.test" });
  const app = new AppShell({
    sessions: fakeSessions,
    runtime: fakeRuntimeClient,
    hosts,
    vault: fakeVault(),
    userAgent: "test",
    storage: localStorage,
    root: document.documentElement,
    clipboard: undefined,
    ...options,
  });
  shells.push(app);
  await app.hosts.load();
  const host = app.hosts.getSnapshot().view.hosts[0]!;
  await render(
    <div style={{ height: 600, width: 1200 }}>
      <Root shell={app} />
    </div>,
  );
  return { app, host };
}

const keyOf = (host: string, id: string): SessionKeyView => ({
  instance: fakeRuntimeControls.instance(host),
  runtimeId: id,
});
const WITNESSES = new Map([
  ["$0", 1_700_000_100],
  ["$1", 1_700_000_101],
  ["$2", 1_700_000_102],
]);
const witness = (id: string) => WITNESSES.get(id) ?? 0;
const settle = () => new Promise<void>((resolve) => setTimeout(resolve, 25));
const attaches = () => fakeRuntimeControls.commands().filter((c) => c.startsWith("attach"));

/** The text a terminal shows. */
function screen(terminal: TerminalController): string {
  const buffer = terminal.terminal.buffer.active;
  const lines: string[] = [];
  for (let row = 0; row < buffer.length; row += 1) {
    lines.push(buffer.getLine(row)?.translateToString(true) ?? "");
  }
  return lines.join("\n");
}

describe("attaching a session by its key", () => {
  it("opens one tab, with a pane for each window of a two-window session", async () => {
    const { app, host } = await setup();
    const before = app.workspace.getSnapshot().tabs.length;
    expect(app.attachRuntimeSession(host.id, keyOf(host.id, "$0"), witness("$0")).ok).toBe(true);
    await waitFor(() => expect(app.workspace.paneCount).toBe(before + 2));
    expect(app.workspace.getSnapshot().tabs).toHaveLength(before + 1);
    await waitFor(() => expect(app.workspace.getSnapshot().tabs.at(-1)!.root.kind).toBe("split"));
    expect(fakeRuntimeControls.commands().some((c) => c.startsWith("create"))).toBe(false);
  });

  it("selects the open tab of a key and sends nothing to the host", async () => {
    const { app, host } = await setup();
    app.attachRuntimeSession(host.id, keyOf(host.id, "$1"), witness("$1"));
    await waitFor(() => expect(attaches()).toHaveLength(1));
    const first = app.workspace.activeTab!.id;
    void app.newLocalTerminal();
    expect(app.workspace.activeTab!.id).not.toBe(first);
    const commands = fakeRuntimeControls.commands().length;
    app.attachRuntimeSession(host.id, keyOf(host.id, "$1"), witness("$1"));
    await settle();
    expect(app.workspace.activeTab!.id).toBe(first);
    expect(fakeRuntimeControls.commands()).toHaveLength(commands);
  });

  it("keeps the owner of a key while a restored pane for it is refused, then selects the owner", async () => {
    const { app, host } = await setup();
    const key = keyOf(host.id, "$1");
    app.attachRuntimeSession(host.id, key, witness("$1"));
    await waitFor(() => expect(attaches()).toHaveLength(1));
    const owner = app.runtimeTabs.openTab(host.id, key)!;
    expect(owner).toBeDefined();
    void app.newLocalTerminal();
    const tabs = app.workspace.getSnapshot().tabs.length;
    // A restore opens a pane for the same key, as a saved workspace does.
    const extra = app.workspace.newTab(
      { host: host.id, project: owner.project, kind: owner.kind },
      { kind: "runtime", hostId: host.id, label: host.label, key, witness: witness("$1") },
    );
    expect(extra.ok).toBe(true);
    // The new pane does not take the key over before it holds the client.
    expect(app.runtimeTabs.openTab(host.id, key)?.id).toBe(owner.id);
    // The backend refuses the duplicate: the owner is selected and the extra
    // tab, which opened nothing, is dropped.
    await waitFor(() => expect(app.workspace.activeTab?.id).toBe(owner.id), { timeout: 4000 });
    await waitFor(() => expect(app.workspace.getSnapshot().tabs).toHaveLength(tabs), {
      timeout: 4000,
    });
    const failed = app.workspace
      .getSnapshot()
      .tabs.filter((t) =>
        paneIds(t.root).some((p) => app.workspace.terminal(p)?.getStatus().kind === "failed"),
      );
    expect(failed).toEqual([]);
    expect(app.runtimeTabs.openTab(host.id, key)?.id).toBe(owner.id);
  });

  it("drops only the refused pane of a restored split, and the saved workspace keeps its siblings", async () => {
    const { app, host } = await setup();
    const store = fakeWorkspace();
    await app.restoreWorkspace(store);
    const key = keyOf(host.id, "$1");
    app.attachRuntimeSession(host.id, key, witness("$1"));
    await waitFor(() => expect(attaches()).toHaveLength(1));
    const owner = app.runtimeTabs.openTab(host.id, key)!;
    const dup = {
      kind: "runtime" as const,
      hostId: host.id,
      label: host.label,
      key,
      witness: witness("$1"),
    };
    const local = { kind: "local" as const, project: "home" };
    const pane = (spec: typeof dup | typeof local) => ({ kind: "pane" as const, spec });
    // A tab of This computer, as a restored workspace mixes a local pane with
    // sessions in one split.
    const placement = { host: null, project: "home", kind: owner.kind };
    // Each template: a saved split holding a duplicate of the key open in the
    // owner's tab, and what must be left of it.
    const cases: {
      name: string;
      template: Parameters<typeof app.workspace.openTemplate>[0];
      left: number;
      sizes: number[] | undefined;
    }[] = [
      {
        name: "runtime duplicate and a local pane",
        template: {
          kind: "split",
          direction: "row",
          sizes: [1, 3],
          children: [pane(dup), pane(local)],
        },
        left: 1,
        sizes: undefined,
      },
      {
        name: "duplicate, another session and a local pane",
        template: {
          kind: "split",
          direction: "row",
          sizes: [1, 2, 3],
          children: [
            pane(dup),
            pane({ ...dup, key: keyOf(host.id, "$2"), witness: witness("$2") }),
            pane(local),
          ],
        },
        left: 2,
        sizes: [2, 3],
      },
      {
        name: "a nested split",
        template: {
          kind: "split",
          direction: "row",
          sizes: [2, 2],
          children: [
            pane(local),
            {
              kind: "split",
              direction: "column",
              sizes: [1, 1],
              children: [pane(dup), pane(local)],
            },
          ],
        },
        left: 2,
        sizes: undefined,
      },
    ];
    for (const { template, left, sizes } of cases) {
      const tabs = app.workspace.getSnapshot().tabs.length;
      const opened = app.workspace.openTemplate(template, placement, {});
      expect(opened.ok).toBe(true);
      // The backend refuses the duplicate: the owner is selected.
      // oxlint-disable-next-line no-await-in-loop -- one case at a time
      await waitFor(() => expect(app.workspace.activeTab?.id).toBe(owner.id), { timeout: 4000 });
      // The tab with the siblings stays, without the refused pane.
      // oxlint-disable-next-line no-await-in-loop -- one case at a time
      await waitFor(() => expect(app.workspace.getSnapshot().tabs).toHaveLength(tabs + 1), {
        timeout: 4000,
      });
      const kept = app.workspace.getSnapshot().tabs.at(-1)!;
      // oxlint-disable-next-line no-await-in-loop -- one case at a time
      await waitFor(() => expect(paneIds(kept.root).length).toBe(left), { timeout: 4000 });
      const saved = store.saved!.tabs.at(-1)!;
      const launches: string[] = [];
      const walk = (tree: (typeof saved)["tree"]) => {
        if (tree.kind === "pane") launches.push(tree.launch.kind);
        else tree.children.forEach(walk);
      };
      // oxlint-disable-next-line no-await-in-loop -- one case at a time
      await waitFor(() => {
        launches.length = 0;
        walk(store.saved!.tabs.at(-1)!.tree);
        expect(launches.filter((k) => k === "local").length).toBeGreaterThan(0);
        expect(launches.length).toBe(left);
      });
      const tree = store.saved!.tabs.at(-1)!.tree;
      const shares = tree.kind === "split" ? tree.sizes.map((n) => n ?? 0) : [];
      // Where the case names the shares that were there, the ones left keep
      // their proportion.
      const want = sizes ?? shares;
      expect(shares).toHaveLength(want.length);
      expect((shares[0] ?? 0) / (shares[1] ?? 1)).toBeCloseTo((want[0] ?? 0) / (want[1] ?? 1), 5);
      app.workspace.closeTab(app.workspace.getSnapshot().tabs.at(-1)!.id);
    }
    expect(app.runtimeTabs.openTab(host.id, key)?.id).toBe(owner.id);
  });

  it("keeps at most one live tab per key over any sequence of attaches and closes", async () => {
    const { app, host } = await setup();
    const ids = ["$0", "$1", "$2"];
    for (let seed = 1; seed <= 2; seed += 1) {
      fakeRuntimeControls.reset();
      let state = seed * 7919;
      const next = (n: number) => {
        state = (state * 1103515245 + 12345) % 2147483648;
        return state % n;
      };
      // The model: which keys are open, and how many attaches a host should have seen.
      const open = new Set<string>();
      let expected = 0;
      for (let step = 0; step < 14; step += 1) {
        const id = ids[next(ids.length)]!;
        if (next(3) === 0 && open.has(id)) {
          const tab = app.runtimeTabs.openTab(host.id, keyOf(host.id, id));
          app.workspace.closeTab(tab!.id);
          open.delete(id);
        } else {
          app.attachRuntimeSession(host.id, keyOf(host.id, id), witness(id));
          if (!open.has(id)) expected += 1;
          open.add(id);
        }
        // oxlint-disable-next-line no-await-in-loop -- each step settles before the next
        await waitFor(() => expect(attaches()).toHaveLength(expected));
        // oxlint-disable-next-line no-await-in-loop -- and then a moment for anything extra
        await settle();
        // One live tab per key, and the host heard what the model says.
        for (const key of ids) {
          const holding = app.workspace.getSnapshot().tabs.filter((tab) => {
            return app.runtimeTabs.openTab(host.id, keyOf(host.id, key))?.id === tab.id;
          });
          expect(holding.length, `${key} at step ${step}`).toBe(open.has(key) ? 1 : 0);
        }
        expect(attaches(), `seed ${seed} step ${step}`).toHaveLength(expected);
      }
      for (const id of open) {
        app.workspace.closeTab(app.runtimeTabs.openTab(host.id, keyOf(host.id, id))!.id);
      }
      // oxlint-disable-next-line no-await-in-loop -- the host frees the keys before the next seed
      await settle();
    }
  }, 90_000);

  it("selects the tab that holds a key when the backend says it is open already", async () => {
    const { app, host } = await setup();
    app.attachRuntimeSession(host.id, keyOf(host.id, "$1"), witness("$1"));
    await settle();
    const first = app.workspace.activeTab!.id;
    const tabs = app.workspace.getSnapshot().tabs.length;
    // A second pane opened for the same key without the shell's own check.
    app.workspace.newTab(HOME_TERMINAL, {
      kind: "runtime",
      hostId: host.id,
      label: host.label,
      key: keyOf(host.id, "$1"),
      witness: witness("$1"),
    });
    await waitFor(() => expect(app.workspace.getSnapshot().tabs).toHaveLength(tabs));
    expect(app.workspace.activeTab!.id).toBe(first);
  });
});

describe("a session of many windows", () => {
  it("shows a pane for each window to four, then one pane under a window bar", async () => {
    const { app, host } = await setup();
    app.attachRuntimeSession(host.id, keyOf(host.id, "$0"), witness("$0"));
    const tab = () => app.workspace.activeTab!;
    const panes = () => paneIds(tab().root).length;
    await waitFor(() => expect(panes()).toBe(2));
    expect(app.runtimeTabs.getBars().size).toBe(0);
    const control = Number(
      fakeRuntimeControls
        .commands()
        .find((c) => c.startsWith("pane "))!
        .split(" ")[1],
    );
    for (const expected of [3, 4]) {
      // oxlint-disable-next-line no-await-in-loop -- one window at a time
      await fakeRuntimeClient.newWindow(control);
      // oxlint-disable-next-line no-await-in-loop -- the panes follow the windows
      await waitFor(() => expect(panes()).toBe(expected));
      expect(app.runtimeTabs.getBars().size).toBe(0);
    }
    // A fifth window crosses the line: one pane and a bar, the first window selected.
    await fakeRuntimeClient.newWindow(control);
    await waitFor(() => expect(panes()).toBe(1));
    const bar = app.runtimeTabs.getBars().get(tab().id);
    expect(bar?.windows).toHaveLength(5);
    expect(bar?.active).toBe(0);
  });

  it("keeps each window's output when the bar switches between them", async () => {
    const { app, host } = await setup();
    app.attachRuntimeSession(host.id, keyOf(host.id, "$2"), witness("$2"));
    await waitFor(() => expect(app.runtimeTabs.getBars().size).toBe(1));
    const tabId = app.workspace.activeTab!.id;
    const focused = () => app.workspace.terminal(app.workspace.activeTab!.focused)!;
    await waitFor(() => expect(focused().getStatus().kind).toBe("running"));
    focused().type("echo kept-in-editor\r");
    await waitFor(() => expect(screen(focused())).toContain("kept-in-editor"));
    expect(app.runtimeTabs.getBars().get(tabId)?.active).toBe(0);

    await app.runtimeTabs.switchWindow(tabId, 3);
    await waitFor(() => expect(screen(focused())).toContain("window 3: build"));
    expect(app.runtimeTabs.getBars().get(tabId)?.active).toBe(3);
    expect(screen(focused())).not.toContain("kept-in-editor");
    // The window that was left is gone from the tab, and tmux still has it.
    await app.runtimeTabs.switchWindow(tabId, 0);
    await waitFor(() => expect(screen(focused())).toContain("kept-in-editor"));
    // Windows switch without the client ever having no pane to show.
    expect(fakeRuntimeControls.commands().filter((c) => c.startsWith("detach"))).toEqual([]);
  });
});

describe("a session of six windows, after the bar switched windows", () => {
  it("follows windows added, renamed and closed on the host", async () => {
    const { app, host } = await setup();
    app.attachRuntimeSession(host.id, keyOf(host.id, "$2"), witness("$2"));
    await waitFor(() => expect(app.runtimeTabs.getBars().size).toBe(1));
    const tabId = app.workspace.activeTab!.id;
    const bar = () => app.runtimeTabs.getBars().get(tabId);
    const control = Number(
      fakeRuntimeControls
        .commands()
        .find((c) => c.startsWith("pane "))!
        .split(" ")[1],
    );
    expect(bar()?.windows).toHaveLength(6);
    // The pane that opened the session is replaced here.
    await app.runtimeTabs.switchWindow(tabId, 3);
    await waitFor(() => expect(bar()?.active).toBe(3));
    await app.runtimeTabs.switchWindow(tabId, 4);
    await waitFor(() => expect(bar()?.active).toBe(4));

    await fakeRuntimeClient.newWindow(control);
    await waitFor(() => expect(bar()?.windows).toHaveLength(7));
    fakeRuntimeControls.remoteRename(control, 1, "renamed-on-host");
    await waitFor(() =>
      expect(bar()?.windows.find((w) => w.window === 1)?.name).toBe("renamed-on-host"),
    );
    fakeRuntimeControls.remoteClose(control, 2);
    await waitFor(() => expect(bar()?.windows).toHaveLength(6));
    expect(bar()?.windows.some((w) => w.window === 2)).toBe(false);
    // The window being shown closes: another one takes its place.
    fakeRuntimeControls.remoteClose(control, 4);
    await waitFor(() => expect(bar()?.windows.some((w) => w.window === 4)).toBe(false));
    expect(bar()?.windows.map((w) => w.window)).toContain(bar()?.active);
  });
});

/** The host links the app sees, driven by hand: what the backend reports of the SSH link. */
function links() {
  const listeners = new Set<(link: LinkView) => void>();
  const client: HostLinkClient = {
    subscribe(_id, status) {
      listeners.add(status);
      return () => listeners.delete(status);
    },
    reconnect: async () => {},
    cancel: async () => {},
    disable: async () => {},
  };
  return {
    client,
    publish: (link: LinkView) => {
      for (const listener of listeners) listener(link);
    },
  };
}

async function attached() {
  const link = links();
  const { app, host } = await setup({ hostLinks: link.client });
  app.attachRuntimeSession(host.id, keyOf(host.id, "$0"), witness("$0"));
  await waitFor(() =>
    expect(
      paneIds(app.workspace.activeTab!.root).map(
        (pane) => app.workspace.terminal(pane)?.getStatus().kind,
      ),
    ).toEqual(["running", "running"]),
  );
  return { app, host, link, tabId: app.workspace.activeTab!.id };
}

describe("names the host wrote", () => {
  it("are shown without control or bidi characters, cut, and at most 256 windows are kept", async () => {
    const { app, host } = await setup();
    app.attachRuntimeSession(host.id, keyOf(host.id, "$2"), witness("$2"));
    await waitFor(() => expect(app.runtimeTabs.getBars().size).toBe(1));
    const tabId = app.workspace.activeTab!.id;
    const bar = () => app.runtimeTabs.getBars().get(tabId);
    const control = Number(
      fakeRuntimeControls
        .commands()
        .find((c) => c.startsWith("pane "))!
        .split(" ")[1],
    );
    fakeRuntimeControls.remoteRename(control, 1, "evil\u202Ename\u0007\n");
    await waitFor(() =>
      expect(bar()?.windows.find((w) => w.window === 1)?.name).toBe("evil<U+202E>name^G "),
    );
    fakeRuntimeControls.remoteRename(control, 1, "n".repeat(5000));
    await waitFor(() =>
      expect(
        bar()
          ?.windows.find((w) => w.window === 1)
          ?.name.startsWith("nnnn"),
      ).toBe(true),
    );
    expect(bar()?.windows.find((w) => w.window === 1)?.name.length).toBeLessThan(300);
    // A host that adds windows without end is not followed past the limit.
    for (let n = 0; n < 300; n += 1) {
      // oxlint-disable-next-line no-await-in-loop -- one window at a time
      await fakeRuntimeClient.newWindow(control);
    }
    await waitFor(() => expect(bar()?.windows.length).toBe(256));
    await settle();
    expect(bar()?.windows.length).toBe(256);
  });
});

/** Attaches `$2` grown to `count` windows, and returns what a test needs. */
async function attachedWith(count: number) {
  const { app, host } = await setup();
  fakeRuntimeControls.growSession(host.id, "$2", count);
  app.attachRuntimeSession(host.id, keyOf(host.id, "$2"), witness("$2"));
  await waitFor(() => expect(app.runtimeTabs.getBars().size).toBe(1));
  const tabId = app.workspace.activeTab!.id;
  const bar = () => app.runtimeTabs.getBars().get(tabId);
  const control = Number(
    fakeRuntimeControls
      .commands()
      .find((c) => c.startsWith("pane "))!
      .split(" ")[1],
  );
  return { app, host, tabId, bar, control };
}

/** Opens the overflow list and reads every page of it, as a person scrolling does. */
async function loadEverything(count: number) {
  document.querySelector<HTMLButtonElement>("[data-testid=window-overflow]")!.click();
  await waitFor(() => expect(document.querySelector("[data-testid=window-list]")).not.toBeNull());
  for (;;) {
    // oxlint-disable-next-line no-await-in-loop -- one page at a time
    await waitFor(() =>
      expect(document.querySelectorAll("[data-testid=window-list] li").length).toBeGreaterThan(0),
    );
    const more = [
      ...document.querySelectorAll<HTMLButtonElement>("[data-testid=window-list] button"),
    ].find((b) => b.textContent === "Show more");
    if (!more) break;
    const before = document.querySelectorAll("[data-testid=window-list] li").length;
    more.click();
    // oxlint-disable-next-line no-await-in-loop -- one page at a time
    await waitFor(() =>
      expect(document.querySelectorAll("[data-testid=window-list] li").length).toBeGreaterThan(
        before,
      ),
    );
  }
  expect(document.querySelectorAll("[data-testid=window-list] li").length).toBe(count);
}

const row = (window: number) =>
  document.querySelector<HTMLButtonElement>(
    `[data-testid=window-list] button[data-window='${window}']`,
  );

describe("a session with more windows than the bar lists", () => {
  it.each([257, 1000])(
    "lists 256 of %i windows, counts the rest and shows any of them",
    async (count) => {
      const { app, tabId, bar } = await attachedWith(count);
      expect(bar()?.windows).toHaveLength(256);
      expect(bar()?.more).toBe(count - 256);
      // The overflow control says how many, and opens a searchable list.
      const open = document.querySelector<HTMLButtonElement>("[data-testid=window-overflow]")!;
      expect(open.textContent).toContain(`${count - 256} more`);
      open.click();
      await waitFor(() =>
        expect(document.querySelector("[data-testid=window-list]")).not.toBeNull(),
      );
      const search = document.querySelector<HTMLInputElement>("[aria-label='Search windows']")!;
      expect(search).not.toBeNull();
      // Window 300 of the 1000, the last window of the 257.
      const target = count === 1000 ? 300 : 256;
      const page = await app.runtimeTabs.windowsPage(tabId, `w${target}`, 0, 10);
      expect(page?.total).toBe(count);
      const view = page!.windows.find((w) => w.window === target)!;
      expect(view).toBeDefined();
      await app.runtimeTabs.showWindow(tabId, view);
      await waitFor(() => expect(bar()?.active).toBe(target));
      const focused = app.workspace.terminal(app.workspace.activeTab!.focused)!;
      await waitFor(() => expect(screen(focused)).toContain(`window ${target}`));
      // The bar never holds more than 256 windows, and every window is still counted.
      expect(bar()!.windows.length).toBeLessThanOrEqual(256);
      expect(bar()!.windows.length + bar()!.more).toBe(count);
    },
  );

  it.each([400, 1000])(
    "shows a window of a list read to its end in a %i-window session, however many pages followed it",
    async (count) => {
      const { app, bar } = await attachedWith(count);
      // Every page was read, so the pages after the 257th dropped it from
      // what the backend tracks. What the list offers still opens.
      for (const target of [257, 300, 257]) {
        // oxlint-disable-next-line no-await-in-loop -- one list at a time
        await loadEverything(count);
        row(target)!.click();
        // oxlint-disable-next-line no-await-in-loop -- one list at a time
        await waitFor(() => expect(bar()?.active).toBe(target));
        // The pane opened and draws the window: it did not fail to attach.
        // oxlint-disable-next-line no-await-in-loop -- one list at a time
        await waitFor(() =>
          expect(screen(app.workspace.terminal(app.workspace.activeTab!.focused)!)).toContain(
            `window ${target}`,
          ),
        );
        // oxlint-disable-next-line no-await-in-loop -- one list at a time
        await waitFor(() => expect(document.querySelector("[data-testid=window-list]")).toBeNull());
      }
      expect(bar()!.windows.length).toBeLessThanOrEqual(256);
    },
    120_000,
  );

  it("drops a row whose window closed after the list was read, and rereads the page", async () => {
    const { bar, control } = await attachedWith(400);
    await loadEverything(400);
    const active = bar()?.active;
    fakeRuntimeControls.remoteClose(control, 300);
    row(300)!.click();
    await waitFor(() => expect(row(300)).toBeNull());
    // The page was read again: 399 windows, and the displayed window is as it was.
    await waitFor(() => expect(document.body.textContent).toContain("399 windows"));
    expect(bar()?.active).toBe(active);
    // The list is still there, from its first page, and another row works.
    await waitFor(() => expect(row(10)).not.toBeNull());
    row(10)!.click();
    await waitFor(() => expect(bar()?.active).toBe(10));
  });

  it("keeps the results of the search typed while a lookup was pending", async () => {
    const { app, bar, control } = await attachedWith(400);
    document.querySelector<HTMLButtonElement>("[data-testid=window-overflow]")!.click();
    await waitFor(() => expect(row(10)).not.toBeNull());
    const search = document.querySelector<HTMLInputElement>("[aria-label='Search windows']")!;
    await userEvent.fill(search, "w3");
    await waitFor(() => expect(row(300)).not.toBeNull());
    // A row is clicked and its window closes while the host looks it up.
    fakeRuntimeControls.holdResolves(true);
    fakeRuntimeControls.remoteClose(control, 300);
    row(300)!.click();
    // A new search is typed while that lookup is pending, and answered.
    await userEvent.fill(search, "w39");
    await waitFor(() => expect(row(390)).not.toBeNull());
    await waitFor(() => expect(row(300)).toBeNull());
    // The lookup comes back: window gone. The results stay those of "w39".
    fakeRuntimeControls.holdResolves(false);
    await settle();
    await settle();
    expect(search.value).toBe("w39");
    expect(row(390)).not.toBeNull();
    expect(row(399)).not.toBeNull();
    // Not a row of the old search "w3" that "w39" does not match.
    expect(row(301)).toBeNull();
    expect(bar()?.active).not.toBe(300);
    void app;
  });

  it("selects a window from the list the person searches", async () => {
    const { app, tabId, bar } = await attachedWith(1000);
    document.querySelector<HTMLButtonElement>("[data-testid=window-overflow]")!.click();
    await waitFor(() =>
      expect(document.querySelector("[aria-label='Search windows']")).not.toBeNull(),
    );
    const search = document.querySelector<HTMLInputElement>("[aria-label='Search windows']")!;
    await userEvent.fill(search, "w300");
    await waitFor(() =>
      expect(
        document.querySelector("[data-testid=window-list] button[data-window='300']"),
      ).not.toBeNull(),
    );
    document
      .querySelector<HTMLButtonElement>("[data-testid=window-list] button[data-window='300']")!
      .click();
    await waitFor(() => expect(bar()?.active).toBe(300));
    await waitFor(() => expect(document.querySelector("[data-testid=window-list]")).toBeNull());
    void app;
    void tabId;
  });

  it("follows a window added at 256, and one renamed or closed past the limit", async () => {
    const { app, tabId, bar, control } = await attachedWith(256);
    expect(bar()?.more).toBe(0);
    await fakeRuntimeClient.newWindow(control);
    await waitFor(() => expect(bar()?.more).toBe(1));
    const page = await app.runtimeTabs.windowsPage(tabId, "new", 0, 10);
    expect(page?.windows).toHaveLength(1);
    const added = page!.windows[0]!;
    fakeRuntimeControls.remoteRename(control, added.window, "renamed-past-the-limit");
    // A window the bar does not list is not tracked by name: the list reads it.
    const again = await app.runtimeTabs.windowsPage(tabId, "renamed-past", 0, 10);
    expect(again?.windows).toHaveLength(1);
    fakeRuntimeControls.remoteClose(control, added.window);
    await waitFor(() => expect(bar()?.more).toBe(0));
    expect(bar()?.windows).toHaveLength(256);
  });

  it("keeps what a tab tracks bounded however many windows are shown from the list", async () => {
    const { app, tabId, bar } = await attachedWith(1000);
    for (let n = 256; n < 700; n += 1) {
      // oxlint-disable-next-line no-await-in-loop -- one window at a time
      const page = await app.runtimeTabs.windowsPage(tabId, `w${n}`, 0, 5);
      const view = page!.windows.find((w) => w.window === n)!;
      // oxlint-disable-next-line no-await-in-loop -- one window at a time
      await app.runtimeTabs.showWindow(tabId, view);
      expect(bar()!.windows.length).toBeLessThanOrEqual(256);
    }
    expect(bar()!.windows.length + bar()!.more).toBe(1000);
  });
});

/** Two attached tabs of big sessions: `$2` of 300 windows, and `$0` of 260. */
async function twoTabs() {
  const { app, host } = await setup();
  fakeRuntimeControls.growSession(host.id, "$2", 300);
  fakeRuntimeControls.growSession(host.id, "$0", 260, "z");
  app.attachRuntimeSession(host.id, keyOf(host.id, "$2"), witness("$2"));
  await waitFor(() => expect(app.runtimeTabs.getBars().size).toBe(1));
  const first = app.workspace.activeTab!.id;
  app.attachRuntimeSession(host.id, keyOf(host.id, "$0"), witness("$0"));
  await waitFor(() => expect(app.runtimeTabs.getBars().size).toBe(2));
  const second = app.workspace.activeTab!.id;
  return { app, first, second, bars: () => app.runtimeTabs.getBars() };
}

const listOpen = () => document.querySelector("[data-testid=window-list]") !== null;
const openList = async () => {
  document.querySelector<HTMLButtonElement>("[data-testid=window-overflow]")!.click();
  await waitFor(() => expect(row(10)).not.toBeNull());
};

const shows = () => fakeRuntimeControls.commands().filter((c) => c.startsWith("show "));
const barButton = (window: number) =>
  document.querySelector<HTMLButtonElement>(
    `[data-testid=window-bar] button[data-window='${window}']`,
  );

describe("a window whose pane another client replaced", () => {
  it("is attached by the pane the host answers with, from the bar", async () => {
    const { app, host } = await setup();
    app.attachRuntimeSession(host.id, keyOf(host.id, "$2"), witness("$2"));
    await waitFor(() => expect(app.runtimeTabs.getBars().size).toBe(1));
    const tabId = app.workspace.activeTab!.id;
    const bar = () => app.runtimeTabs.getBars().get(tabId);
    const control = Number(
      fakeRuntimeControls
        .commands()
        .find((c) => c.startsWith("pane "))!
        .split(" ")[1],
    );
    await app.runtimeTabs.switchWindow(tabId, 5);
    await waitFor(() => expect(bar()?.active).toBe(5));
    await app.runtimeTabs.switchWindow(tabId, 1);
    await waitFor(() => expect(bar()?.active).toBe(1));
    await waitFor(() => expect(shows().some((c) => c.endsWith(" 1 %2"))).toBe(true));
    // Another client replaces window 5's pane (6) with 905; the view is not told.
    const before = shows().length;
    fakeRuntimeControls.replacePane(control, 5, 905);
    barButton(5)!.click();
    await waitFor(() => expect(bar()?.active).toBe(5));
    const focused = () => app.workspace.terminal(app.workspace.activeTab!.focused)!;
    await waitFor(() => expect(focused().getStatus().kind).toBe("running"));
    await waitFor(() => expect(screen(focused())).toContain("window 5"));
    // The new pane was asked for, and the retired one never again.
    const asked = shows().slice(before);
    expect(asked.some((c) => c.endsWith("5 %905"))).toBe(true);
    expect(asked.some((c) => c.endsWith("5 %6"))).toBe(false);
    // It is the window shown now, replaced again by yet another pane: clicking
    // its entry shows the newest.
    fakeRuntimeControls.replacePane(control, 5, 906);
    barButton(5)!.click();
    await waitFor(() => expect(shows().some((c) => c.endsWith("5 %906"))).toBe(true));
    await waitFor(() => expect(focused().getStatus().kind).toBe("running"));
  });

  it("is attached by the pane the host answers with, from the overflow list and a search", async () => {
    const { app, tabId, bar, control } = await attachedWith(300);
    const pick = async (window: number) => {
      document.querySelector<HTMLButtonElement>("[data-testid=window-overflow]")!.click();
      await waitFor(() => expect(row(10)).not.toBeNull());
      const search = document.querySelector<HTMLInputElement>("[aria-label='Search windows']")!;
      await userEvent.fill(search, `w${window}`);
      await waitFor(() => expect(row(window)).not.toBeNull());
      row(window)!.click();
      await waitFor(() => expect(bar()?.active).toBe(window));
      await waitFor(() => expect(document.querySelector("[data-testid=window-list]")).toBeNull());
    };
    await pick(280);
    await app.runtimeTabs.switchWindow(tabId, 1);
    await waitFor(() => expect(bar()?.active).toBe(1));
    await waitFor(() => expect(shows().some((c) => c.endsWith(" 280 %281"))).toBe(true));
    await waitFor(() => expect(shows().some((c) => c.endsWith(" 1 %2"))).toBe(true));
    // Its entry is in the bar now, with pane 281. Another client replaces it.
    const before = shows().length;
    fakeRuntimeControls.replacePane(control, 280, 981);
    await pick(280);
    const focused = app.workspace.terminal(app.workspace.activeTab!.focused)!;
    await waitFor(() => expect(focused.getStatus().kind).toBe("running"));
    await waitFor(() => expect(screen(focused)).toContain("window 280"));
    const asked = shows().slice(before);
    expect(asked.some((c) => c.endsWith("280 %981"))).toBe(true);
    expect(asked.some((c) => c.endsWith("280 %281"))).toBe(false);
  });

  it("that really closed is gone, and its entry leaves the bar", async () => {
    const { app, host } = await setup();
    app.attachRuntimeSession(host.id, keyOf(host.id, "$2"), witness("$2"));
    await waitFor(() => expect(app.runtimeTabs.getBars().size).toBe(1));
    const tabId = app.workspace.activeTab!.id;
    const control = Number(
      fakeRuntimeControls
        .commands()
        .find((c) => c.startsWith("pane "))!
        .split(" ")[1],
    );
    fakeRuntimeControls.vanish(control, 3);
    expect(barButton(3)).not.toBeNull();
    barButton(3)!.click();
    await waitFor(() => expect(barButton(3)).toBeNull());
    expect(
      app.runtimeTabs
        .getBars()
        .get(tabId)
        ?.windows.some((w) => w.window === 3),
    ).toBe(false);
  });
});

describe("the window list of one tab never acts on another", () => {
  it.each([
    ["the first tab, then the second", 0],
    ["the second tab, then the first", 1],
  ])("starts the list afresh when the tab changes: %s", async (_name, from) => {
    const { app, first, second } = await twoTabs();
    const tabs = [first, second];
    app.workspace.activateTab(tabs[from]!);
    await waitFor(() =>
      expect(document.querySelector("[data-testid=window-overflow]")).not.toBeNull(),
    );
    await openList();
    // A window only the first session has, while the first tab's list is open.
    const input = document.querySelector<HTMLInputElement>("[aria-label='Search windows']")!;
    const own = from === 0 ? 290 : 200;
    await userEvent.fill(input, from === 0 ? "w290" : "z200");
    await waitFor(() => expect(row(own)).not.toBeNull());
    app.workspace.activateTab(tabs[1 - from]!);
    // The other tab shows its own bar: list closed, search empty, no page of the old one.
    await waitFor(() => expect(listOpen()).toBe(false));
    await waitFor(() =>
      expect(document.querySelector("[data-testid=window-overflow]")).not.toBeNull(),
    );
    await openList();
    expect(document.querySelector<HTMLInputElement>("[aria-label='Search windows']")!.value).toBe(
      "",
    );
    expect(row(own)).toBeNull();
    // Back to the first tab: also afresh.
    app.workspace.activateTab(tabs[from]!);
    await waitFor(() => expect(listOpen()).toBe(false));
  });

  it("drops a page that arrives after the tab changed", async () => {
    const { app, first, second } = await twoTabs();
    app.workspace.activateTab(first);
    await waitFor(() =>
      expect(document.querySelector("[data-testid=window-overflow]")).not.toBeNull(),
    );
    fakeRuntimeControls.holdPages(true);
    document.querySelector<HTMLButtonElement>("[data-testid=window-overflow]")!.click();
    // The first page is on its way when the tab changes.
    await waitFor(() => expect(listOpen()).toBe(true));
    app.workspace.activateTab(second);
    await waitFor(() => expect(listOpen()).toBe(false));
    fakeRuntimeControls.holdPages(false);
    await settle();
    // Nothing of the first tab's page reaches the second tab's switcher.
    expect(listOpen()).toBe(false);
    await openList();
    expect(document.querySelectorAll("[data-testid=window-list] li").length).toBeLessThanOrEqual(
      50,
    );
    expect(row(290)).toBeNull();
  });

  it("refuses a window offered under another tab's client, and replaces nothing", async () => {
    const { app, first, second, bars } = await twoTabs();
    const offeredUnder = bars().get(first)!.client;
    const view = { window: 290, pane: 291, name: "w290" };
    app.workspace.activateTab(second);
    const before = app.workspace.getSnapshot();
    const active = bars().get(second)!.active;
    const commands = fakeRuntimeControls.commands().length;
    // The second tab was asked to show a window of the first's list.
    expect(await app.runtimeTabs.showWindow(second, view, offeredUnder)).toBe("unavailable");
    expect(await app.runtimeTabs.windowsPage(second, "", 0, 10, offeredUnder)).toBeUndefined();
    await settle();
    // Nothing was asked of the host, no pane was replaced, the bar is as it was.
    expect(fakeRuntimeControls.commands()).toHaveLength(commands);
    expect(app.workspace.getSnapshot().tabs).toEqual(before.tabs);
    expect(bars().get(second)!.active).toBe(active);
    expect(app.workspace.terminal(app.workspace.activeTab!.focused)!.getStatus().kind).not.toBe(
      "failed",
    );
  });
});

describe("a session whose SSH link was lost", () => {
  const down: LinkView = reconnectingLink(1, Date.now() + 1000);
  const up: LinkView = connectedLink();

  it("shows Session info as disconnected until the control client reattaches", async () => {
    const { app, host, link } = await twoWindows();
    const { id, focused } = app.workspace.activeTab!;
    expect(app.runtimeTabs.runtimeInfo(focused)).toMatchObject({
      path: "control",
      control: expect.any(Number),
      attachState: "Attached",
    });

    fakeRuntimeControls.loseLink(host.id);
    link.publish(down);
    await waitFor(() => expect(app.workspace.terminal(focused)?.getStatus().kind).toBe("cached"));
    app.showSessionInfo(id);

    const label = browserPage.getByRole("dialog").getByText("Attach state", { exact: true });
    await waitFor(() =>
      expect(label.element().nextElementSibling?.textContent).toBe("Disconnected"),
    );

    link.publish(up);
    await waitFor(() => expect(label.element().nextElementSibling?.textContent).toBe("Attached"));
  });

  it("attaches its saved key again when the link returns, and never creates", async () => {
    const link = links();
    const { app, host } = await setup({ hostLinks: link.client });
    const key = keyOf(host.id, "$0");
    app.attachRuntimeSession(host.id, key, witness("$0"));
    await waitFor(() => expect(app.runtimeTabs.focused()).toMatchObject({ kind: "control" }));
    await waitFor(() => expect(paneIds(app.workspace.activeTab!.root)).toHaveLength(2));
    await waitFor(() =>
      expect(
        paneIds(app.workspace.activeTab!.root).map(
          (pane) => app.workspace.terminal(pane)?.getStatus().kind,
        ),
      ).toEqual(["running", "running"]),
    );
    const tabId = app.workspace.activeTab!.id;
    const attachesBefore = attaches().length;

    fakeRuntimeControls.loseLink(host.id);
    link.publish(down);
    await waitFor(() =>
      expect(
        paneIds(app.workspace.activeTab!.root).map(
          (pane) => app.workspace.terminal(pane)?.getStatus().kind,
        ),
      ).toEqual(["cached", "cached"]),
    );
    // The link stays down: nothing is tried.
    await settle();
    expect(attaches()).toHaveLength(attachesBefore);

    link.publish(up);
    await waitFor(() => expect(attaches()).toHaveLength(attachesBefore + 1));
    // The same tab, attached again by the same key, with a pane for each window.
    await waitFor(() => {
      const panes = paneIds(app.workspace.getSnapshot().tabs.find((t) => t.id === tabId)!.root);
      expect(panes).toHaveLength(2);
      expect(panes.map((p) => app.workspace.terminal(p)?.getStatus().kind)).toEqual([
        "running",
        "running",
      ]);
    });
    expect(app.workspace.getSnapshot().tabs.find((t) => t.id === tabId)).toBeDefined();
    expect(app.runtimeTabs.focused()).toMatchObject({ kind: "control" });
    expect(fakeRuntimeControls.commands().some((c) => c.startsWith("create"))).toBe(false);
    expect(attaches().every((c) => c === "attach $0")).toBe(true);
  });

  it("shows the changed-instance error with New session when the server differs", async () => {
    const link = links();
    const { app, host } = await setup({ hostLinks: link.client });
    app.attachRuntimeSession(host.id, keyOf(host.id, "$0"), witness("$0"));
    await waitFor(() =>
      expect(
        paneIds(app.workspace.activeTab!.root).map(
          (pane) => app.workspace.terminal(pane)?.getStatus().kind,
        ),
      ).toEqual(["running", "running"]),
    );
    const tabId = app.workspace.activeTab!.id;

    fakeRuntimeControls.loseLink(host.id);
    link.publish(down);
    // The server restarts while the link is down.
    fakeRuntimeControls.restart(host.id);
    link.publish(up);
    const controller = () =>
      app.workspace.terminal(
        paneIds(app.workspace.getSnapshot().tabs.find((t) => t.id === tabId)!.root)[0]!,
      )!;
    await waitFor(() =>
      expect(controller().getStatus()).toMatchObject({ kind: "failed", code: "session_changed" }),
    );
    expect(controller().newSession).toBeDefined();
    // Nothing was created by the reattach.
    expect(fakeRuntimeControls.commands().some((c) => c.startsWith("create"))).toBe(false);
    // New session is the person's choice, and then it creates one.
    controller().newSession?.();
    await waitFor(() =>
      expect(fakeRuntimeControls.commands().some((c) => c.startsWith("create"))).toBe(true),
    );
  });

  it("reattaches a session shown under a window bar after the bar switched windows", async () => {
    const link = links();
    const { app, host } = await setup({ hostLinks: link.client });
    app.attachRuntimeSession(host.id, keyOf(host.id, "$2"), witness("$2"));
    await waitFor(() => expect(app.runtimeTabs.getBars().size).toBe(1));
    const tabId = app.workspace.activeTab!.id;
    const bar = () => app.runtimeTabs.getBars().get(tabId);
    const kind = () => app.workspace.terminal(app.workspace.activeTab!.focused)?.getStatus().kind;
    await waitFor(() => expect(kind()).toBe("running"));
    // The pane that opened the client is replaced by the switch.
    await app.runtimeTabs.switchWindow(tabId, 3);
    await waitFor(() => expect(bar()?.active).toBe(3));
    await waitFor(() => expect(kind()).toBe("running"));
    const before = attaches().length;

    fakeRuntimeControls.loseLink(host.id);
    link.publish(down);
    await waitFor(() => expect(kind()).toBe("cached"));
    link.publish(up);
    await waitFor(() => expect(attaches()).toHaveLength(before + 1));
    await waitFor(() => expect(kind()).toBe("running"));
    await waitFor(() => expect(bar()?.windows).toHaveLength(6));
    expect(fakeRuntimeControls.commands().some((c) => c.startsWith("create"))).toBe(false);
  });

  it("keeps the window the bar showed when the link returns", async () => {
    const link = links();
    const { app, host } = await setup({ hostLinks: link.client });
    app.attachRuntimeSession(host.id, keyOf(host.id, "$2"), witness("$2"));
    await waitFor(() => expect(app.runtimeTabs.getBars().size).toBe(1));
    const tabId = app.workspace.activeTab!.id;
    const bar = () => app.runtimeTabs.getBars().get(tabId);
    const kind = () => app.workspace.terminal(app.workspace.activeTab!.focused)?.getStatus().kind;
    await waitFor(() => expect(kind()).toBe("running"));
    await app.runtimeTabs.switchWindow(tabId, 3);
    await waitFor(() => expect(bar()?.active).toBe(3));
    await waitFor(() => expect(kind()).toBe("running"));
    const before = attaches().length;
    fakeRuntimeControls.loseLink(host.id);
    link.publish(down);
    await waitFor(() => expect(kind()).toBe("cached"));
    link.publish(up);
    await waitFor(() => expect(attaches()).toHaveLength(before + 1));
    await waitFor(() => expect(kind()).toBe("running"));
    await waitFor(() => expect(bar()?.windows).toHaveLength(6));
    await settle();
    expect(bar()?.active).toBe(3);
    // The pane that shows it is window 3's.
    const shown = app.workspace.terminal(app.workspace.activeTab!.focused)!;
    await waitFor(() => expect(screen(shown)).toContain("window 3"));
  });

  it("keeps the pane made for the window the bar showed locked until its own fresh screen", async () => {
    const link = links();
    const { app, host } = await setup({ hostLinks: link.client });
    app.attachRuntimeSession(host.id, keyOf(host.id, "$2"), witness("$2"));
    await waitFor(() => expect(app.runtimeTabs.getBars().size).toBe(1));
    const tabId = app.workspace.activeTab!.id;
    const bar = () => app.runtimeTabs.getBars().get(tabId);
    const focused = () => app.workspace.terminal(app.workspace.activeTab!.focused)!;
    await waitFor(() => expect(focused().getStatus().kind).toBe("running"));
    await app.runtimeTabs.switchWindow(tabId, 3);
    await waitFor(() => expect(bar()?.active).toBe(3));
    await waitFor(() => expect(focused().getStatus().kind).toBe("running"));
    const before = attaches().length;
    fakeRuntimeControls.loseLink(host.id);
    link.publish(down);
    await waitFor(() => expect(focused().getStatus().kind).toBe("cached"));
    // The link is up: the session attaches again, and the pane made for
    // window 3 in place of the one that opened the client is locked, as the
    // cached pane was, until its own session marks its first screen.
    fakeRuntimeControls.holdMarks();
    link.publish(stateUnavailableLink("state is not read yet"));
    await waitFor(() => expect(attaches()).toHaveLength(before + 1));
    await waitFor(() => expect(screen(focused())).toContain("window 3"));
    await settle();
    expect(bar()?.active).toBe(3);
    expect(focused().awaitingFreshScreen).toBe(true);
    expect(focused().terminal.options.disableStdin).toBe(true);
    // Its mark is in: keys go to it, though the host's inventory is still
    // not read, which its row says.
    fakeRuntimeControls.releaseMarks();
    await waitFor(() => expect(focused().awaitingFreshScreen).toBe(false));
    expect(focused().terminal.options.disableStdin).toBe(false);
  });

  // The link channel and the terminal loss are two streams: either may speak
  // first, and each may repeat.
  const orderings: [string, (link: ReturnType<typeof links>, lose: () => void) => void][] = [
    [
      "the loss first, then the link down and up",
      (l, lose) => {
        lose();
        l.publish(down);
        l.publish(up);
      },
    ],
    [
      "the link down and up first, then the loss",
      (l, lose) => {
        l.publish(down);
        l.publish(up);
        lose();
      },
    ],
    [
      "the link up while output is paused, then the loss",
      (l, lose) => {
        l.publish(down);
        l.publish(stateUnavailableLink("state is not read yet"));
        lose();
        // The host's state read again: the pane's lock was its own screen's.
        l.publish(up);
      },
    ],
    [
      "duplicate events before and after the loss",
      (l, lose) => {
        l.publish(down);
        l.publish(down);
        l.publish(up);
        l.publish(up);
        lose();
        l.publish(up);
        l.publish(up);
      },
    ],
    [
      "the link down, the loss, then the link up",
      (l, lose) => {
        l.publish(down);
        lose();
        l.publish(up);
      },
    ],
  ];

  it.each(orderings)(
    "reattaches the same server once, whatever the order: %s",
    async (_name, play) => {
      const { app, host, link, tabId } = await attached();
      const before = attaches().length;
      play(link, () => fakeRuntimeControls.loseLink(host.id));
      await waitFor(() => expect(attaches()).toHaveLength(before + 1), PATIENT);
      await waitFor(() => {
        const panes = paneIds(app.workspace.getSnapshot().tabs.find((t) => t.id === tabId)!.root);
        expect(panes.map((p) => app.workspace.terminal(p)?.getStatus().kind)).toEqual([
          "running",
          "running",
        ]);
      }, PATIENT);
      // One reattach only: nothing more follows, and nothing was created.
      await settle();
      expect(attaches()).toHaveLength(before + 1);
      expect(fakeRuntimeControls.commands().some((c) => c.startsWith("create"))).toBe(false);
    },
  );

  it.each(orderings)(
    "shows the changed instance with New session once, whatever the order: %s",
    async (_name, play) => {
      const { app, host, link, tabId } = await attached();
      const before = attaches().length;
      // The server restarts while the link is away, before anything is heard.
      fakeRuntimeControls.restart(host.id);
      play(link, () => fakeRuntimeControls.loseLink(host.id));
      const first = () =>
        app.workspace.terminal(
          paneIds(app.workspace.getSnapshot().tabs.find((t) => t.id === tabId)!.root)[0]!,
        )!;
      await waitFor(
        () =>
          expect(first().getStatus()).toMatchObject({ kind: "failed", code: "session_changed" }),
        PATIENT,
      );
      expect(first().newSession).toBeDefined();
      await settle();
      expect(attaches()).toHaveLength(before + 1);
      expect(fakeRuntimeControls.commands().some((c) => c.startsWith("create"))).toBe(false);
    },
  );

  it("reattaches a pty session by its key when the link returns", async () => {
    const link = links();
    const { app, host } = await setup({ hostLinks: link.client });
    // `$2`'s windows hold panes, and a split makes tmux draw it itself.
    fakeRuntimeControls.add(host.id, {
      id: "$7",
      name: "split",
      witness: 1_700_000_300,
      windows: [{ index: 0, name: "shell", panes: 2 }],
    });
    app.attachRuntimeSession(host.id, keyOf(host.id, "$7"), 1_700_000_300);
    await waitFor(() => expect(attaches()).toHaveLength(1));
    await waitFor(() =>
      expect(app.workspace.terminal(app.workspace.activeTab!.focused)?.getStatus().kind).toBe(
        "running",
      ),
    );
    fakeRuntimeControls.loseLink(host.id);
    link.publish(down);
    await waitFor(() =>
      expect(app.workspace.terminal(app.workspace.activeTab!.focused)?.getStatus().kind).toBe(
        "cached",
      ),
    );
    link.publish(up);
    await waitFor(() => expect(attaches()).toHaveLength(2));
    await waitFor(() =>
      expect(app.workspace.terminal(app.workspace.activeTab!.focused)?.getStatus().kind).toBe(
        "running",
      ),
    );
    expect(fakeRuntimeControls.commands().some((c) => c.startsWith("create"))).toBe(false);
  });
});

async function atTheLimit() {
  const { app, host } = await setup();
  app.attachRuntimeSession(host.id, keyOf(host.id, "$2"), witness("$2"));
  await waitFor(() => expect(app.runtimeTabs.getBars().size).toBe(1));
  const tabId = app.workspace.activeTab!.id;
  const kind = () => app.workspace.terminal(app.workspace.activeTab!.focused)?.getStatus().kind;
  await waitFor(() => expect(kind()).toBe("running"));
  const control = Number(
    fakeRuntimeControls
      .commands()
      .find((c) => c.startsWith("pane "))!
      .split(" ")[1],
  );
  // Fill the workspace with local tabs, then come back to the session.
  while (app.workspace.paneCount < MAX_PANES) app.workspace.newTab(HOME_TERMINAL);
  expect(app.workspace.paneCount).toBe(MAX_PANES);
  app.workspace.activateTab(tabId);
  return { app, tabId, control, kind, bar: () => app.runtimeTabs.getBars().get(tabId) };
}

/**
 * The rule, written again here: with four windows or fewer, and a free slot
 * for each pane beyond the one the tab has, all of them are panes; otherwise
 * one pane under a bar.
 */
const expectedPanes = (windows: number, free: number) =>
  windows <= 4 && windows - 1 <= free ? windows : 1;

describe("a session of six windows at the pane limit", () => {
  it("switches windows one for one, keeping the client", async () => {
    const { app, tabId, kind, bar } = await atTheLimit();
    await app.runtimeTabs.switchWindow(tabId, 3);
    await waitFor(() => expect(bar()?.active).toBe(3));
    await waitFor(() => expect(kind()).toBe("running"));
    expect(app.workspace.paneCount).toBe(MAX_PANES);
    const focused = app.workspace.terminal(app.workspace.activeTab!.focused)!;
    await waitFor(() => expect(screen(focused)).toContain("window 3: build"));
    await app.runtimeTabs.switchWindow(tabId, 0);
    await waitFor(() => expect(bar()?.active).toBe(0));
    await waitFor(() => expect(kind()).toBe("running"));
    expect(app.workspace.paneCount).toBe(MAX_PANES);
    expect(fakeRuntimeControls.commands().filter((c) => c.startsWith("detach"))).toEqual([]);
  });

  it("keeps the bar while the surviving windows cannot all be panes, and shows them all once capacity frees", async () => {
    const { app, tabId, control, kind, bar } = await atTheLimit();
    const panesOfTab = () =>
      paneIds(app.workspace.getSnapshot().tabs.find((t) => t.id === tabId)!.root);
    // Two hidden windows close on the host: five windows, still a bar.
    fakeRuntimeControls.remoteClose(control, 4);
    await waitFor(() => expect(bar()?.windows).toHaveLength(5));
    // And one more: four windows, which fit as panes in a roomy workspace.
    // With no slot free the bar stays, with every surviving window on it.
    fakeRuntimeControls.remoteClose(control, 5);
    await waitFor(() => expect(bar()?.windows).toHaveLength(4));
    await settle();
    expect(bar()).toBeDefined();
    expect(panesOfTab()).toHaveLength(1);
    await waitFor(() => expect(kind()).toBe("running"));
    // A window of the bar can still be reached.
    const other = bar()!.windows.find((w) => w.window !== bar()!.active)!.window;
    await app.runtimeTabs.switchWindow(tabId, other);
    await waitFor(() => expect(bar()?.active).toBe(other));
    await waitFor(() => expect(kind()).toBe("running"));

    // Capacity frees later: the other tabs close, and all four windows
    // become panes of the tab, with no bar.
    for (const tab of app.workspace.getSnapshot().tabs) {
      if (tab.id !== tabId) app.workspace.closeTab(tab.id);
    }
    await waitFor(() => expect(panesOfTab()).toHaveLength(4));
    expect(bar()).toBeUndefined();
    await waitFor(() =>
      expect(panesOfTab().map((p) => app.workspace.terminal(p)?.getStatus().kind)).toEqual([
        "running",
        "running",
        "running",
        "running",
      ]),
    );
  });

  it("puts the surviving windows back as panes when the topology shrinks into the room that is left", async () => {
    // 63 of 64 panes: one slot is free. Six windows shrink to four, which
    // cannot all fit, then to two, which can.
    const { app, host } = await setup();
    app.attachRuntimeSession(host.id, keyOf(host.id, "$2"), witness("$2"));
    await waitFor(() => expect(app.runtimeTabs.getBars().size).toBe(1));
    const tabId = app.workspace.activeTab!.id;
    const bar = () => app.runtimeTabs.getBars().get(tabId);
    const panes = () => paneIds(app.workspace.getSnapshot().tabs.find((t) => t.id === tabId)!.root);
    const control = Number(
      fakeRuntimeControls
        .commands()
        .find((c) => c.startsWith("pane "))!
        .split(" ")[1],
    );
    while (app.workspace.paneCount < MAX_PANES - 1) app.workspace.newTab(HOME_TERMINAL);
    app.workspace.activateTab(tabId);
    fakeRuntimeControls.remoteClose(control, 3);
    fakeRuntimeControls.remoteClose(control, 4);
    await waitFor(() => expect(bar()?.windows).toHaveLength(4));
    await settle();
    // Four do not fit in the one free slot: a bar and one pane.
    expect(bar()).toBeDefined();
    expect(panes()).toHaveLength(1);
    // Two more hidden windows close. The workspace pane count did not move,
    // but two windows fit now: they are panes again, and the bar is gone.
    fakeRuntimeControls.remoteClose(control, 2);
    fakeRuntimeControls.remoteClose(control, 5);
    await waitFor(() => expect(panes()).toHaveLength(2));
    expect(bar()).toBeUndefined();
    expect(app.workspace.paneCount).toBe(MAX_PANES);
  });

  it("lays out as the rule says for every room and every shrink of the windows", async () => {
    const { app, host } = await setup();
    app.attachRuntimeSession(host.id, keyOf(host.id, "$2"), witness("$2"));
    await waitFor(() => expect(app.runtimeTabs.getBars().size).toBe(1));
    const tabId = app.workspace.activeTab!.id;
    const bar = () => app.runtimeTabs.getBars().get(tabId);
    const panes = () => paneIds(app.workspace.getSnapshot().tabs.find((t) => t.id === tabId)!.root);
    const control = Number(
      fakeRuntimeControls
        .commands()
        .find((c) => c.startsWith("pane "))!
        .split(" ")[1],
    );
    const windowsOnHost = () =>
      fakeRuntimeControls.sessions(host.id).find((s) => s.id === "$2")!.windows.length;
    const settleTo = async (windows: number, free: number, label: string) => {
      const want = expectedPanes(windows, free);
      await waitFor(() => expect(panes()).toHaveLength(want));
      expect(bar() !== undefined, `bar ${label}`).toBe(want < windows);
      expect(app.workspace.paneCount, `count ${label}`).toBe(MAX_PANES - free - 1 + want);
    };
    // Every room (free slots beyond the tab's one pane) and every two-step
    // shrink from six windows. Between scenarios the tab goes back to six
    // windows and one pane under the bar.
    for (const free of [0, 1, 2, 3, 5]) {
      for (const first of [5, 4, 3, 2, 1]) {
        for (let second = first; second >= 1; second -= 1) {
          // Room first: other tabs, as many as leave `free` slots.
          const wantOthers = MAX_PANES - free - 1;
          const othersNow = () => app.workspace.paneCount - panes().length;
          while (othersNow() > wantOthers) {
            const other = app.workspace.getSnapshot().tabs.find((t) => t.id !== tabId)!;
            app.workspace.closeTab(other.id);
          }
          while (othersNow() < wantOthers) app.workspace.newTab(HOME_TERMINAL);
          app.workspace.activateTab(tabId);
          // Six windows, and the tab shows the first layout again.
          while (windowsOnHost() < 6) {
            // oxlint-disable-next-line no-await-in-loop -- one window at a time
            await fakeRuntimeClient.newWindow(control);
          }
          // oxlint-disable-next-line no-await-in-loop -- the tab settles first
          await settle();
          // oxlint-disable-next-line no-await-in-loop -- and holds one pane
          await waitFor(() => expect(panes()).toHaveLength(1));
          const label = `free ${free}, ${first} then ${second}`;
          const shrink = async (to: number) => {
            while (windowsOnHost() > to) {
              const alive = fakeRuntimeControls
                .sessions(host.id)
                .find((s) => s.id === "$2")!
                .windows.map((w) => w.index);
              fakeRuntimeControls.remoteClose(control, alive.at(-1)!);
              // oxlint-disable-next-line no-await-in-loop -- one window at a time
              await settle();
            }
          };
          // oxlint-disable-next-line no-await-in-loop -- the cases run one after another
          await shrink(first);
          // oxlint-disable-next-line no-await-in-loop -- and each settles to the rule
          await settleTo(first, free, `${label} (first)`);
          if (second < first) {
            // oxlint-disable-next-line no-await-in-loop -- as above
            await shrink(second);
            // oxlint-disable-next-line no-await-in-loop -- as above
            await settleTo(second, free, `${label} (second)`);
          }
        }
      }
    }
  }, 280_000);

  it("shows another window when the displayed one closes on the host", async () => {
    const { app, tabId, control, kind, bar } = await atTheLimit();
    fakeRuntimeControls.remoteClose(control, 0);
    await waitFor(() => expect(bar()?.windows.some((w) => w.window === 0)).toBe(false));
    // The tab stays, with the next window shown on the same client.
    await waitFor(() => expect(kind()).toBe("running"));
    expect(app.workspace.getSnapshot().tabs.some((t) => t.id === tabId)).toBe(true);
    expect(bar()?.windows).toHaveLength(5);
    expect(bar()?.windows.map((w) => w.window)).toContain(bar()?.active);
    expect(app.workspace.paneCount).toBe(MAX_PANES);
    expect(fakeRuntimeControls.commands().filter((c) => c.startsWith("detach"))).toEqual([]);
  });
});

describe("a session whose control client ended while its tab was in the background", () => {
  afterEach(() => vi.useRealTimers());

  it("attaches the tab again by its key and witness when the person returns after the grace", async () => {
    const { app, host } = await setup();
    app.attachRuntimeSession(host.id, keyOf(host.id, "$2"), witness("$2"));
    await waitFor(() => expect(app.runtimeTabs.getBars().size).toBe(1));
    const tabId = app.workspace.activeTab!.id;
    const bar = () => app.runtimeTabs.getBars().get(tabId);
    const kind = () => app.workspace.terminal(app.workspace.activeTab!.focused)?.getStatus().kind;
    await waitFor(() => expect(kind()).toBe("running"));
    const control = Number(
      fakeRuntimeControls
        .commands()
        .find((c) => c.startsWith("pane "))!
        .split(" ")[1],
    );
    const attachesBefore = attaches().length;

    // The person goes to another tab. The runtime tab is not shown, so a
    // pane made for it cannot open.
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"], shouldAdvanceTime: true });
    void app.newLocalTerminal();
    expect(app.workspace.activeTab!.id).not.toBe(tabId);
    // The displayed window closes on the host: its replacement waits unopened.
    fakeRuntimeControls.remoteClose(control, 0);
    await waitFor(() => expect(bar()?.windows.some((w) => w.window === 0)).toBe(false));
    // The grace passes with nothing shown: the backend detaches the client.
    await vi.advanceTimersByTimeAsync(10_500);
    expect(fakeRuntimeControls.commands().some((c) => c.includes("(grace)"))).toBe(true);
    vi.useRealTimers();

    // The person returns. The tab attaches again by the same key: one more
    // attach, with a control of its own, and the surviving windows are there.
    app.workspace.activateTab(tabId);
    await waitFor(() => expect(attaches()).toHaveLength(attachesBefore + 1));
    await waitFor(() => expect(kind()).toBe("running"));
    await waitFor(() => expect(bar()?.windows).toHaveLength(5));
    const controls = new Set(
      fakeRuntimeControls
        .commands()
        .filter((c) => c.startsWith("pane "))
        .map((c) => c.split(" ")[1]),
    );
    expect(controls.size).toBe(2);
    expect(controls.has(String(control))).toBe(true);
    // Nothing opened the ended control again after it ended.
    const afterEnd = fakeRuntimeControls
      .commands()
      .slice(fakeRuntimeControls.commands().findIndex((c) => c.includes("(grace)")))
      .filter((c) => c.startsWith("pane "));
    expect(afterEnd.every((c) => !c.startsWith(`pane ${control} `))).toBe(true);
    expect(fakeRuntimeControls.commands().some((c) => c.startsWith("create"))).toBe(false);
  });
});

const detaches = () => fakeRuntimeControls.commands().filter((c) => /^detach \d+$/u.test(c));

async function attachedZero() {
  const { app, host } = await setup();
  app.attachRuntimeSession(host.id, keyOf(host.id, "$0"), witness("$0"));
  await waitFor(() =>
    expect(
      paneIds(app.workspace.activeTab!.root).map(
        (pane) => app.workspace.terminal(pane)?.getStatus().kind,
      ),
    ).toEqual(["running", "running"]),
  );
  return { app, host };
}

describe("Detach from tmux, chosen by the person", () => {
  it("leaves the tab detached and attaches nothing while the session runs on", async () => {
    const { app, host } = await attachedZero();
    const before = attaches().length;
    app.commands.run("tmux.detach");
    await waitFor(() => expect(detaches()).toHaveLength(1));
    await settle();
    await settle();
    // No recovery ran: no attach, and the session is still on the host.
    expect(attaches()).toHaveLength(before);
    expect(fakeRuntimeControls.sessions(host.id).map((s) => s.id)).toContain("$0");
    expect(app.focusedDetached()).toBe(true);
    // The person attaches again, on purpose: the same key, a control of its own.
    app.commands.run("tmux.attachAgain");
    await waitFor(() => expect(attaches()).toHaveLength(before + 1));
    await waitFor(() => expect(app.focusedDetached()).toBe(false));
    await waitFor(() => expect(app.runtimeTabs.focused()).toMatchObject({ kind: "control" }));
    expect(fakeRuntimeControls.commands().some((c) => c.startsWith("create"))).toBe(false);
  });

  it("attaches the detached tab of a key instead of opening a second one", async () => {
    const { app, host } = await attachedZero();
    const tabs = app.workspace.getSnapshot().tabs.length;
    const before = attaches().length;
    app.commands.run("tmux.detach");
    await waitFor(() => expect(app.focusedDetached()).toBe(true));
    // Attaching the key by name from the palette, not the tab's own button.
    expect(app.attachRuntimeSession(host.id, keyOf(host.id, "$0"), witness("$0")).ok).toBe(true);
    await waitFor(() => expect(attaches()).toHaveLength(before + 1));
    await waitFor(() => expect(app.focusedDetached()).toBe(false));
    await waitFor(() => expect(app.runtimeTabs.focused()).toMatchObject({ kind: "control" }));
    await settle();
    expect(app.workspace.getSnapshot().tabs).toHaveLength(tabs);
    expect(attaches()).toHaveLength(before + 1);
  });

  it("holds over any order of detach and attach: only an explicit attach attaches", async () => {
    const { app } = await attachedZero();
    // The model: attached or not. Only attachAgain on a detached tab attaches.
    let live = true;
    let expected = attaches().length;
    let state = 12_345;
    for (let step = 0; step < 24; step += 1) {
      state = (state * 1_103_515_245 + 12_345) % 2_147_483_648;
      const op = state % 3;
      if (op === 0 && live) {
        app.commands.run("tmux.detach");
        live = false;
      } else if (op === 1 && !live) {
        app.commands.run("tmux.attachAgain");
        live = true;
        expected += 1;
      }
      // Whatever came, the tab settles in the model's state, and nothing
      // attached by itself.
      // oxlint-disable-next-line no-await-in-loop -- each step settles before the next
      await waitFor(() =>
        expect(live ? app.runtimeTabs.focused()?.kind === "control" : app.focusedDetached()).toBe(
          true,
        ),
      );
      // oxlint-disable-next-line no-await-in-loop -- a moment for anything extra
      await settle();
      expect(attaches(), `step ${step}`).toHaveLength(expected);
    }
  });

  it("reports Failed, not Ended, when the reattach after a detach fails", async () => {
    const { app, host } = await attachedZero();
    const focused = app.workspace.activeTab!.focused;
    app.commands.run("tmux.detach");
    await waitFor(() => expect(detaches()).toHaveLength(1));
    // The old client ended: the tab is detached and holds no control.
    await waitFor(() =>
      expect(app.runtimeTabs.runtimeInfo(focused)).toMatchObject({
        attachState: "Detached",
        control: undefined,
      }),
    );
    // The host is unreachable for the next attach, so the fresh pane fails.
    const before = attaches().length;
    fakeRuntimeControls.failNextCheck("The host did not answer.");
    app.commands.run("tmux.attachAgain");
    await waitFor(() => expect(attaches()).toHaveLength(before + 1));
    // The reattach replaces the pane, so re-read the focused pane.
    const kind = () => app.workspace.terminal(app.workspace.activeTab!.focused)?.getStatus().kind;
    await waitFor(() => expect(kind()).toBe("failed"));
    const current = app.workspace.activeTab!.focused;
    // The current attach's failure wins over the old client's exit.
    expect(app.runtimeTabs.runtimeInfo(current)?.attachState).toBe("Failed");
    // The session is still on the host.
    expect(fakeRuntimeControls.sessions(host.id).map((s) => s.id)).toContain("$0");
  });

  it("ends the session through the host when End is chosen while a reattach is still starting", async () => {
    const { app, host } = await attachedZero();
    const focused = app.workspace.activeTab!.focused;
    app.commands.run("tmux.detach");
    await waitFor(() => expect(detaches()).toHaveLength(1));
    // The old client ended: the tab is detached and holds no control.
    await waitFor(() =>
      expect(app.runtimeTabs.runtimeInfo(focused)).toMatchObject({
        attachState: "Detached",
        control: undefined,
      }),
    );
    // Attach again, then End before the new client has attached: the old
    // client's exit must not be taken for the session having ended.
    app.commands.run("tmux.attachAgain");
    const outcome = await app.runtimeTabs.end(app.workspace.activeTab!.focused);
    expect(outcome.kind).not.toBe("none");
    await waitFor(() => expect(fakeRuntimeControls.commands()).toContain("end $0"));
    expect(fakeRuntimeControls.sessions(host.id).map((s) => s.id)).not.toContain("$0");
    // Let the in-flight reattach settle so it does not leak into the next test.
    await settle();
    await settle();
  });

  it("ends the session through the host when End is chosen after the reattach failed", async () => {
    const { app, host } = await attachedZero();
    const focused = app.workspace.activeTab!.focused;
    app.commands.run("tmux.detach");
    await waitFor(() => expect(detaches()).toHaveLength(1));
    await waitFor(() =>
      expect(app.runtimeTabs.runtimeInfo(focused)).toMatchObject({
        attachState: "Detached",
        control: undefined,
      }),
    );
    // The reattach fails, but End still reaches the host: the old client's exit
    // is not proof the current session ended.
    const before = attaches().length;
    fakeRuntimeControls.failNextCheck("The host did not answer.");
    app.commands.run("tmux.attachAgain");
    await waitFor(() => expect(attaches()).toHaveLength(before + 1));
    const kind = () => app.workspace.terminal(app.workspace.activeTab!.focused)?.getStatus().kind;
    await waitFor(() => expect(kind()).toBe("failed"));
    const current = app.workspace.activeTab!.focused;
    const outcome = await app.runtimeTabs.end(current);
    expect(outcome.kind).not.toBe("none");
    await waitFor(() => expect(fakeRuntimeControls.commands()).toContain("end $0"));
    expect(fakeRuntimeControls.sessions(host.id).map((s) => s.id)).not.toContain("$0");
  });
});

async function twoWindows(link = links()) {
  const { app, host } = await setup({ hostLinks: link.client });
  app.attachRuntimeSession(host.id, keyOf(host.id, "$0"), witness("$0"));
  await waitFor(() =>
    expect(
      paneIds(app.workspace.activeTab!.root).map(
        (pane) => app.workspace.terminal(pane)?.getStatus().kind,
      ),
    ).toEqual(["running", "running"]),
  );
  return { app, host, link };
}

const DOWN: LinkView = reconnectingLink(1, Date.now() + 1000);
const UP: LinkView = connectedLink();

describe("a detach the person asked for survives every way of reattaching", () => {
  it("does not reattach when the link drops after the request and returns before the end arrived", async () => {
    const { app, host, link } = await twoWindows();
    const before = attaches().length;
    fakeRuntimeControls.loseNextDetach();
    app.commands.run("tmux.detach");
    await waitFor(() => expect(detaches()).toHaveLength(1));
    // The request was sent, the link drops before the end came, and returns.
    fakeRuntimeControls.loseLink(host.id);
    link.publish(DOWN);
    await settle();
    link.publish(UP);
    await settle();
    await settle();
    // The original pane did not open itself again, and nothing else attached.
    expect(attaches()).toHaveLength(before);
    expect(app.focusedDetached()).toBe(true);
    // Only the explicit attach attaches.
    app.commands.run("tmux.attachAgain");
    await waitFor(() => expect(attaches()).toHaveLength(before + 1));
    await waitFor(() => expect(app.focusedDetached()).toBe(false));
  });

  it.each([
    ["$7", 1, "one window"],
    ["$0", 2, "two windows"],
    ["$2", 1, "six windows, one pane under a bar"],
  ])(
    "leaves no old pane behind over repeated detach and attach: %s (%d panes) with %s",
    async (id, want) => {
      const { app, host } = await setup();
      fakeRuntimeControls.add(host.id, {
        id: "$7",
        name: "solo",
        witness: 1_700_000_400,
        windows: [{ index: 0, name: "shell", panes: 1 }],
      });
      app.attachRuntimeSession(
        host.id,
        keyOf(host.id, id),
        id === "$7" ? 1_700_000_400 : witness(id),
      );
      const tabId = () => app.workspace.activeTab!.id;
      const panes = () =>
        paneIds(app.workspace.getSnapshot().tabs.find((t) => t.id === tabId())!.root);
      const kinds = () => panes().map((pane) => app.workspace.terminal(pane)?.getStatus().kind);
      await waitFor(() => expect(kinds()).toEqual(Array(want).fill("running")));
      const tab = tabId();
      const baseline = app.workspace.paneCount;
      const tabs = app.workspace.getSnapshot().tabs.length;
      let seen = new Set(panes());
      for (let cycle = 0; cycle < 4; cycle += 1) {
        app.commands.run("tmux.detach");
        // oxlint-disable-next-line no-await-in-loop -- each step settles before the next
        await waitFor(() => expect(app.focusedDetached()).toBe(true));
        app.commands.run("tmux.attachAgain");
        // oxlint-disable-next-line no-await-in-loop -- and the new client shows
        await waitFor(() => expect(kinds()).toEqual(Array(want).fill("running")));
        // oxlint-disable-next-line no-await-in-loop -- and the old panes are gone
        await settle();
        // The same tab, the same number of panes everywhere, none exited, and
        // every pane the workspace holds is one of the tab's.
        expect(tabId()).toBe(tab);
        expect(panes()).toHaveLength(want);
        expect(new Set(panes()).size).toBe(want);
        expect(kinds()).not.toContain("exited");
        expect(app.workspace.paneCount).toBe(baseline);
        expect(app.workspace.getSnapshot().tabs).toHaveLength(tabs);
        // A new client made new panes: no pane of an earlier cycle is back.
        for (const pane of panes()) expect(seen.has(pane)).toBe(false);
        seen = new Set(panes());
      }
      expect(fakeRuntimeControls.commands().some((c) => c.startsWith("create"))).toBe(false);
    },
  );

  it("holds for every sequence of up to three of detach, a detach whose end is lost, a link bounce and the explicit attach", async () => {
    type Op = "detach" | "detachLost" | "bounce" | "attachAgain";
    const ops: Op[] = ["detach", "detachLost", "bounce", "attachAgain"];
    const sequences: Op[][] = [];
    const grow = (prefix: Op[]) => {
      if (prefix.length > 0) sequences.push(prefix);
      if (prefix.length === 3) return;
      for (const op of ops) grow([...prefix, op]);
    };
    grow([]);
    // One app for all of them: each sequence starts from the same place, an
    // hosted tab with no intent, and the model says where each step leads.
    const { app, host, link } = await twoWindows();
    let hosted = true;
    let detached = false;
    let expected = attaches().length;
    const normalise = async () => {
      if (detached && hosted) {
        // A detach whose end never came: the link taking the client down ends it.
        fakeRuntimeControls.loseLink(host.id);
        link.publish(DOWN);
        link.publish(UP);
        hosted = false;
        await settle();
      }
      if (detached) {
        app.commands.run("tmux.attachAgain");
        detached = false;
        hosted = true;
        expected += 1;
      }
      await settle();
      await waitFor(() => expect(attaches()).toHaveLength(expected));
      await waitFor(() => expect(app.focusedDetached()).toBe(false));
      await waitFor(() =>
        expect(
          paneIds(app.workspace.activeTab!.root).map(
            (pane) => app.workspace.terminal(pane)?.getStatus().kind,
          ),
        ).toEqual(["running", "running"]),
      );
    };
    for (const sequence of sequences) {
      // oxlint-disable-next-line no-await-in-loop -- each sequence starts from a settled tab
      await normalise();
      for (const op of sequence) {
        if (op === "detach" && hosted && !detached) {
          app.commands.run("tmux.detach");
          hosted = false;
          detached = true;
        } else if (op === "detachLost" && hosted && !detached) {
          fakeRuntimeControls.loseNextDetach();
          app.commands.run("tmux.detach");
          detached = true;
        } else if (op === "bounce") {
          fakeRuntimeControls.loseLink(host.id);
          link.publish(DOWN);
          link.publish(UP);
          // The link took the client down; with no intent the tab attaches again.
          if (!detached && hosted) expected += 1;
          if (detached) hosted = false;
        } else if (op === "attachAgain" && detached && !hosted) {
          // While the old client is still on the host the key is held, and an
          // attach would be refused: the model only attaches once it is gone.
          app.commands.run("tmux.attachAgain");
          detached = false;
          hosted = true;
          expected += 1;
        }
        // oxlint-disable-next-line no-await-in-loop -- the tab settles before the next step
        await settle();
        // oxlint-disable-next-line no-await-in-loop -- and anything extra has landed
        await waitFor(() => expect(attaches()).toHaveLength(expected));
        expect(app.focusedDetached()).toBe(detached);
      }
    }
  }, 600_000);
});

describe("closing a tab of a session", () => {
  it("tells a control client to detach and never ends the session", async () => {
    const { app, host } = await setup();
    app.attachRuntimeSession(host.id, keyOf(host.id, "$0"), witness("$0"));
    await waitFor(() => expect(app.runtimeTabs.focused()).toMatchObject({ kind: "control" }));
    app.workspace.closeTab(app.workspace.activeTab!.id);
    await waitFor(() =>
      expect(fakeRuntimeControls.commands().some((c) => /^detach \d+/u.test(c))).toBe(true),
    );
    expect(fakeRuntimeControls.sessions(host.id).map((s) => s.id)).toContain("$0");
    // The key is free: the same session attaches again.
    expect(app.attachRuntimeSession(host.id, keyOf(host.id, "$0"), witness("$0")).ok).toBe(true);
  });

  it("closes the session of a tmux client on a PTY with its terminal", async () => {
    const { app, host } = await setup();
    app.attachRuntimeSession(host.id, keyOf(host.id, "$1"), witness("$1"));
    await waitFor(() => expect(app.runtimeTabs.focused()).toMatchObject({ kind: "pty" }));
    await settle();
    app.workspace.closeTab(app.workspace.activeTab!.id);
    await settle();
    expect(app.runtimeTabs.openTab(host.id, keyOf(host.id, "$1"))).toBeUndefined();
    expect(fakeRuntimeControls.sessions(host.id).map((s) => s.id)).toContain("$1");
  });
});

describe("ending a runtime session via RuntimeTabs.end", () => {
  it("ends the session once for a multi-pane tab and never detaches or reattaches", async () => {
    const { app, host } = await setup();
    app.attachRuntimeSession(host.id, keyOf(host.id, "$0"), witness("$0"));
    await waitFor(() => expect(paneIds(app.workspace.activeTab!.root)).toHaveLength(2));
    const panes = paneIds(app.workspace.activeTab!.root);
    const [first, second] = await Promise.all([
      app.runtimeTabs.end(panes[0]!),
      app.runtimeTabs.end(panes[1]!),
    ]);
    expect(first).toEqual({ kind: "requested" });
    expect(second).toEqual({ kind: "requested" });
    // Calling end on the second pane afterwards does not send a second end command.
    expect(await app.runtimeTabs.end(panes[1]!)).toEqual({ kind: "none" });
    expect(fakeRuntimeControls.commands().filter((c) => c === "end $0")).toHaveLength(1);
    expect(fakeRuntimeControls.sessions(host.id).map((s) => s.id)).not.toContain("$0");

    // Closing the tab now sends no detach, and the session never reattaches on %exit.
    app.workspace.closeTab(app.workspace.activeTab!.id);
    await settle();
    expect(detaches()).toEqual([]);
    expect(attaches()).toHaveLength(1);
  });

  it("reports alreadyGone, failed/unconfirmed, and cancelled outcomes honestly", async () => {
    const { app, host } = await setup();
    const toasts: string[] = [];
    app.onToast((message) => toasts.push(message));
    app.attachRuntimeSession(host.id, keyOf(host.id, "$0"), witness("$0"));
    await waitFor(() => expect(app.runtimeTabs.focused()).toMatchObject({ kind: "control" }));
    const pane = app.workspace.activeTab!.focused;

    fakeRuntimeControls.failNextEnd({ code: "cancelled", message: "cancelled" });
    expect(await app.runtimeTabs.end(pane)).toEqual({ kind: "cancelled" });
    expect(toasts).toEqual([]);
    expect(fakeRuntimeControls.sessions(host.id).map((s) => s.id)).toContain("$0");

    fakeRuntimeControls.failNextEnd({ code: "unconfirmed", message: "unconfirmed" });
    expect(await app.runtimeTabs.end(pane)).toEqual({
      kind: "failed",
      message: "work: could not confirm the session ended; the next scan decides",
    });
    expect(toasts.at(-1)).toBe("work: could not confirm the session ended; the next scan decides");
    expect(fakeRuntimeControls.sessions(host.id).map((s) => s.id)).toContain("$0");

    fakeRuntimeControls.failNextEnd("alreadyGone");
    expect(await app.runtimeTabs.end(pane)).toEqual({ kind: "alreadyGone" });
    expect(toasts.at(-1)).toBe("work: the session had already ended on the host");
  });
});

describe("a new terminal", () => {
  it("opens a plain connection on a host whose default runtime is plain", async () => {
    const { app, host } = await setup();
    app.connectHost(host);
    expect(app.workspace.focusedSpec()?.kind).toBe("host");
    await settle();
    expect(fakeRuntimeControls.commands()).toEqual([]);
  });

  it("creates a detached session and attaches it where the default runtime is tmux", async () => {
    const { app, host } = await setup({ defaultRuntime: () => "tmux" });
    app.connectHost(host);
    expect(app.workspace.focusedSpec()?.kind).toBe("runtime-new");
    await waitFor(() =>
      expect(fakeRuntimeControls.commands().filter((c) => c.startsWith("create"))).toHaveLength(1),
    );
    await waitFor(() => expect(app.workspace.focusedSpec()?.kind).toBe("runtime-new"));
    // Once attached, the pane holds the key of the session it made, so a
    // reconnect attaches it and a retry cannot create another.
    const controller = app.workspace.terminal(app.workspace.activeTab!.focused)!;
    await waitFor(() => expect(controller.spec.kind).toBe("runtime"));
    expect(controller.spec).toMatchObject({ key: { runtimeId: expect.stringMatching(/^\$/u) } });
  });
  it("is kept by its key as soon as it is made, with no other change to the tabs", async () => {
    const { app, host } = await setup({ defaultRuntime: () => "tmux" });
    const store = fakeWorkspace();
    await app.restoreWorkspace(store);
    await settle();
    app.connectHost(host);
    const controller = () => app.workspace.terminal(app.workspace.activeTab!.focused)!;
    await waitFor(() => expect(controller().spec.kind).toBe("runtime"));
    const tabs = app.workspace.getSnapshot().tabs.length;
    // Nothing else changes: quitting now must keep the session, not a
    // placeholder from before it existed.
    await settle();
    await settle();
    const saved = store.saved!;
    expect(saved.tabs).toHaveLength(tabs);
    expect(saved.tabs.at(-1)!.tree).toMatchObject({
      kind: "pane",
      launch: { kind: "session", runtimeId: expect.stringMatching(/^\$/u) },
    });
  });
});

const creates = () => fakeRuntimeControls.commands().filter((c) => c.startsWith("create"));

async function creating() {
  const { app, host } = await setup({ defaultRuntime: () => "tmux" });
  app.connectHost(host);
  const controller = () => app.workspace.terminal(app.workspace.activeTab!.focused)!;
  return { app, host, controller };
}

describe("a create that fails after the host made the session", () => {
  it("keeps the key when the link drops before the first window attaches, and a retry attaches", async () => {
    fakeRuntimeControls.failNextFirstPaneAttach();
    const { host, controller } = await creating();
    await waitFor(() => expect(controller().getStatus().kind).toBe("failed"));
    // The reply came: the pane holds the session it made, as an attach.
    expect(controller().spec).toMatchObject({ kind: "runtime", hostId: host.id });
    expect(creates()).toHaveLength(1);
    controller().retry();
    await waitFor(() => expect(controller().getStatus().kind).toBe("running"));
    // Retry never created a second session.
    expect(creates()).toHaveLength(1);
    expect(
      fakeRuntimeControls.sessions(host.id).filter((s) => s.name.startsWith("tauminus-")),
    ).toHaveLength(1);
    expect(attaches()).toHaveLength(1);
  });

  it("finds the session a lost reply made, and never creates a second one", async () => {
    fakeRuntimeControls.loseNextCreateReply();
    const { host, controller } = await creating();
    await waitFor(() => expect(controller().getStatus().kind).toBe("failed"));
    // The session exists on the host, and the pane has no key for it.
    expect(controller().spec.kind).toBe("runtime-new");
    expect(creates()).toHaveLength(1);
    const made = () =>
      fakeRuntimeControls.sessions(host.id).filter((s) => s.name.startsWith("tauminus-"));
    expect(made()).toHaveLength(1);
    controller().retry();
    await waitFor(() => expect(controller().getStatus().kind).toBe("running"));
    // The same token found it: one create in all, one session on the host.
    expect(creates()).toHaveLength(1);
    expect(made()).toHaveLength(1);
    expect(fakeRuntimeControls.commands().some((c) => c.startsWith("find "))).toBe(true);
  });

  it("makes nothing while it cannot tell whether an earlier try made the session", async () => {
    fakeRuntimeControls.failNextCheck("The host could not be reached.");
    const { host, controller } = await creating();
    await waitFor(() => expect(controller().getStatus().kind).toBe("failed"));
    expect(creates()).toHaveLength(0);
    const made = () =>
      fakeRuntimeControls.sessions(host.id).filter((s) => s.name.startsWith("tauminus-"));
    expect(made()).toHaveLength(0);
    // The host answers again: verified absent, so one create.
    controller().retry();
    await waitFor(() => expect(controller().getStatus().kind).toBe("running"));
    expect(creates()).toHaveLength(1);
    expect(made()).toHaveLength(1);
  });
});

function noticeShell() {
  const app = new AppShell({
    sessions: fakeSessions,
    hosts: fakeHosts(),
    vault: fakeVault(),
    migrationNotice: fakeMigrationNotice,
    userAgent: "test",
    storage: localStorage,
    root: document.documentElement,
    clipboard: undefined,
  });
  shells.push(app);
  return app;
}

describe("the notice for dropped settings", () => {
  const TEXT =
    "Tauminus no longer joins a tmux session when it connects. Open one with the command palette: Attach tmux session.";

  it("stays until it is dismissed, through a close and a reopen", async () => {
    fakeMigrationNoticeControls.set(TEXT);
    const first = noticeShell();
    await waitFor(() => expect(first.migration?.getSnapshot()).toBe(TEXT));
    // Shown, and not acknowledged: nothing told the backend.
    expect(fakeMigrationNoticeControls.calls).toEqual(["get"]);
    // The window closes with the sidebar hidden. The next start shows it.
    first.dispose();
    const second = noticeShell();
    await waitFor(() => expect(second.migration?.getSnapshot()).toBe(TEXT));
    expect(fakeMigrationNoticeControls.calls).toEqual(["get", "get"]);
    // The words point to the palette, and no other notice replaces them.
    expect(TEXT).toContain("command palette");
    second.hosts.notify("Something else");
    expect(second.migration?.getSnapshot()).toBe(TEXT);
  });

  it("is gone after the dismissal, which tells the backend once", async () => {
    fakeMigrationNoticeControls.set(TEXT);
    const app = noticeShell();
    await waitFor(() => expect(app.migration?.getSnapshot()).toBe(TEXT));
    await Promise.all([app.migration?.dismiss(), app.migration?.dismiss()]);
    expect(app.migration?.getSnapshot()).toBeUndefined();
    expect(fakeMigrationNoticeControls.calls).toEqual(["get", "dismiss"]);
    const again = noticeShell();
    await settle();
    expect(again.migration?.getSnapshot()).toBeUndefined();
  });
  it("dismisses the notice on screen, never one stored after it", async () => {
    fakeMigrationNoticeControls.set(TEXT, "a");
    const app = noticeShell();
    await waitFor(() => expect(app.migration?.getSnapshot()).toBe(TEXT));
    // A host reload stores another report while A is on screen, and the
    // view has not read it yet.
    const later = `${TEXT} (another host)`;
    fakeMigrationNoticeControls.set(later, "b");
    await app.migration?.dismiss();
    expect(app.migration?.getSnapshot()).toBeUndefined();
    // B was not dismissed: it is there for the next read, and shows.
    await app.migration?.load();
    expect(app.migration?.getSnapshot()).toBe(later);
    // The one on screen, dismissed with its own identity, goes for good.
    await app.migration?.dismiss();
    await app.migration?.load();
    expect(app.migration?.getSnapshot()).toBeUndefined();
  });
});

describe("a pane swap between resolving a window and attaching it", () => {
  it("never shows the pane of the other window", async () => {
    const { app, tabId, bar, control } = await attachedWith(8);
    const focused = () => app.workspace.terminal(app.workspace.activeTab!.focused)!;
    // Window 5 holds pane 6 and window 1 pane 2. Another client swaps them
    // after the lookup answered and before the attach reaches the host.
    let swapped = false;
    fakeRuntimeControls.onAttach((c, window) => {
      if (window !== 5 || swapped) return;
      swapped = true;
      fakeRuntimeControls.swapPanes(c, 5, 1);
    });
    const before = shows().length;
    await app.runtimeTabs.switchWindow(tabId, 5);
    await waitFor(() => expect(bar()?.active).toBe(5));
    await waitFor(() => expect(focused().getStatus().kind).toBe("running"));
    const asked = shows().slice(before);
    // The old pane of window 5 was refused for it; its own pane now was attached.
    expect(asked.filter((c) => c.endsWith(" 5 %6"))).toHaveLength(1);
    expect(asked.some((c) => c.endsWith(" 5 %2"))).toBe(true);
    expect(fakeRuntimeControls.commands().filter((c) => c.endsWith(" 1 %6"))).toHaveLength(0);
    expect(swapped).toBe(true);
    void control;
  });
});

const focusedScreen = (app: AppShell) =>
  screen(app.workspace.terminal(app.workspace.activeTab!.focused)!);
const lookupsWaiting = (count: number) =>
  waitFor(() => expect(fakeRuntimeControls.waitingResolves()).toBe(count));

describe("a window chosen while an earlier choice is still being looked up", () => {
  it("keeps the later choice when the earlier answer arrives last, from the bar", async () => {
    const { app, tabId, bar } = await attachedWith(8);
    fakeRuntimeControls.holdResolves(true);
    barButton(1)!.click();
    barButton(5)!.click();
    await waitFor(() => expect(fakeRuntimeControls.waitingResolves()).toBe(2));
    fakeRuntimeControls.releaseResolve(1);
    await waitFor(() => expect(bar()?.active).toBe(5));
    await waitFor(() => expect(focusedScreen(app)).toContain("window 5"));
    const asked = shows().length;
    fakeRuntimeControls.releaseResolve(0);
    await settle();
    await settle();
    expect(bar()?.active).toBe(5);
    expect(focusedScreen(app)).toContain("window 5");
    expect(
      shows()
        .slice(asked)
        .filter((c) => / 1 %/.test(c)),
    ).toHaveLength(0);
    void tabId;
  });

  it("keeps the later choice when the earlier attach had already started", async () => {
    const { app, bar } = await attachedWith(8);
    fakeRuntimeControls.holdResolves(true);
    barButton(1)!.click();
    await waitFor(() => expect(fakeRuntimeControls.waitingResolves()).toBe(1));
    fakeRuntimeControls.releaseResolve(0);
    await waitFor(() => expect(bar()?.active).toBe(1));
    barButton(5)!.click();
    await waitFor(() => expect(fakeRuntimeControls.waitingResolves()).toBe(1));
    fakeRuntimeControls.releaseResolve(0);
    await waitFor(() => expect(bar()?.active).toBe(5));
    await waitFor(() => expect(focusedScreen(app)).toContain("window 5"));
    await settle();
    expect(bar()?.active).toBe(5);
    expect(app.workspace.getSnapshot().tabs.length).toBe(1);
  });

  it("keeps a bar choice when the overflow list answers last", async () => {
    const { app, bar } = await attachedWith(300);
    document.querySelector<HTMLButtonElement>("[data-testid=window-overflow]")!.click();
    await waitFor(() => expect(row(10)).not.toBeNull());
    const search = document.querySelector<HTMLInputElement>("[aria-label='Search windows']")!;
    await userEvent.fill(search, "w280");
    await waitFor(() => expect(row(280)).not.toBeNull());
    fakeRuntimeControls.holdResolves(true);
    row(280)!.click();
    barButton(1)!.click();
    await waitFor(() => expect(fakeRuntimeControls.waitingResolves()).toBe(2));
    fakeRuntimeControls.releaseResolve(1);
    await waitFor(() => expect(bar()?.active).toBe(1));
    fakeRuntimeControls.releaseResolve(0);
    await settle();
    await settle();
    expect(bar()?.active).toBe(1);
    expect(focusedScreen(app)).toContain("window 1");
  });
});

describe("the order of selections and answers", () => {
  /**
   * Windows 1 (A) and 5 (B) are each chosen at most once and each answer
   * arrives at most once, in every order that keeps an answer after its choice:
   * up to four steps. Whenever the last choice has been answered, it is the
   * window shown; at the end it always is.
   */
  it("always shows the latest choice", async () => {
    type Step = "selA" | "selB" | "resA" | "resB";
    const orders: Step[][] = [];
    const walk = (done: Step[]) => {
      orders.push(done);
      for (const step of ["selA", "selB", "resA", "resB"] as const) {
        if (done.includes(step)) continue;
        if (step === "resA" && !done.includes("selA")) continue;
        if (step === "resB" && !done.includes("selB")) continue;
        walk([...done, step]);
      }
    };
    walk([]);
    const { app, tabId, bar } = await attachedWith(8);
    let ran = 0;
    for (const order of orders) {
      if (!order.some((s) => s.startsWith("sel"))) continue;
      ran += 1;
      // Back to window 0 between runs, with nothing held.
      fakeRuntimeControls.holdResolves(false);
      // oxlint-disable-next-line no-await-in-loop -- one run at a time
      await app.runtimeTabs.switchWindow(tabId, 0);
      // oxlint-disable-next-line no-await-in-loop -- one run at a time
      await waitFor(() => expect(bar()?.active).toBe(0));
      fakeRuntimeControls.holdResolves(true);
      const waiting: Step[] = [];
      const answered = new Set<Step>();
      let latest: number | undefined;
      const pending: Promise<unknown>[] = [];
      for (const step of order) {
        if (step === "selA" || step === "selB") {
          latest = step === "selA" ? 1 : 5;
          waiting.push(step === "selA" ? "resA" : "resB");
          pending.push(app.runtimeTabs.switchWindow(tabId, latest));
          // oxlint-disable-next-line no-await-in-loop -- the lookup must be waiting
          await lookupsWaiting(waiting.length);
        } else {
          fakeRuntimeControls.releaseResolve(waiting.indexOf(step));
          waiting.splice(waiting.indexOf(step), 1);
          answered.add(step);
          // oxlint-disable-next-line no-await-in-loop -- let the answer land
          await settle();
        }
        const lastAnswered = latest === 1 ? answered.has("resA") : answered.has("resB");
        const shownNow = latest !== undefined && lastAnswered ? latest : bar()?.active;
        expect(bar()?.active).toBe(shownNow);
      }
      // Every answer arrives; the latest choice is shown.
      fakeRuntimeControls.holdResolves(false);
      // oxlint-disable-next-line no-await-in-loop -- one run at a time
      await Promise.all(pending);
      // oxlint-disable-next-line no-await-in-loop -- one run at a time
      await waitFor(() => expect(bar()?.active).toBe(latest));
    }
    expect(ran).toBeGreaterThan(10);
  });
});

const notice = () => document.querySelector("[data-testid=window-split-notice]");
const fullView = () =>
  document.querySelector<HTMLButtonElement>("[data-testid=open-full-tmux-view]");

describe("a window another client split", () => {
  it("keeps its pane attached, tells the person once and offers the full view", async () => {
    const { app, tabId, bar, control } = await attachedWith(8);
    const focused = () => app.workspace.terminal(app.workspace.activeTab!.focused)!;
    await waitFor(() => expect(focused().getStatus().kind).toBe("running"));
    const before = shows().length;
    fakeRuntimeControls.splitWindow(control, 0, 77);
    await waitFor(() => expect(app.runtimeTabs.getSplits().get(tabId)).toEqual([0]));
    await waitFor(() => expect(notice()?.textContent).toContain("Window 0 now has several panes"));
    // The focused terminal is the pane it was: nothing was replaced or shown.
    expect(shows().slice(before)).toEqual([]);
    expect(bar()?.active).toBe(0);
    focused().type("echo still-here\r");
    await waitFor(() => expect(screen(focused())).toContain("still-here"));
    // Dismissed, it goes.
    document.querySelectorAll("button").forEach((b) => {
      if (b.textContent === "Dismiss") b.click();
    });
    await waitFor(() => expect(notice()).toBeNull());
    void tabId;
  });

  it("opens tmux's own view through the PTY path from the notice", async () => {
    const { app, bar, control } = await attachedWith(8);
    fakeRuntimeControls.splitWindow(control, 0, 77);
    await waitFor(() => expect(fullView()).not.toBeNull());
    fullView()!.click();
    await waitFor(() => expect(fakeRuntimeControls.commands()).toContain(`detach ${control}`));
    // The session attaches again and tmux draws its own layout in one terminal.
    await waitFor(() => expect(app.runtimeTabs.focused()).toEqual({ kind: "pty" }), PATIENT);
    expect(bar()).toBeUndefined();
    expect(notice()).toBeNull();
  });

  it("reports no control windows to Session info after the PTY attaches", async () => {
    const { app, control } = await attachedWith(8);
    fakeRuntimeControls.splitWindow(control, 0, 77);
    await waitFor(() => expect(fullView()).not.toBeNull());
    fullView()!.click();
    await waitFor(() => expect(fakeRuntimeControls.commands()).toContain(`detach ${control}`));
    await waitFor(() => expect(app.runtimeTabs.focused()).toEqual({ kind: "pty" }), PATIENT);
    // The control client is gone: its old window list must not reach Session
    // info, which then falls through to the verified inventory.
    const pane = app.workspace.activeTab!.focused;
    expect(app.runtimeTabs.runtimeInfo(pane)?.windows).toEqual([]);
    expect(app.runtimeTabs.runtimeInfo(pane)?.active).toBeUndefined();
  });
});

/** A session of `count` windows, as panes of the tab: windows past it close on the host. */
async function fewWindows(count: number) {
  const made = await attachedWith(6);
  for (let window = 5; window >= count; window -= 1) {
    fakeRuntimeControls.remoteClose(made.control, window);
  }
  await waitFor(() => expect(made.bar()).toBeUndefined());
  return made;
}

describe("a window another client split, in a tab with no window bar", () => {
  it.each([1, 3])("shows the notice and the action on the tab of %i windows", async (count) => {
    const { app, tabId, control } = await fewWindows(count);
    expect(document.querySelector("[data-testid=window-bar]")).toBeNull();
    fakeRuntimeControls.splitWindow(control, 0, 77);
    await waitFor(() => expect(notice()?.textContent).toContain("Window 0 now has several panes"));
    expect(app.runtimeTabs.getSplits().get(tabId)).toEqual([0]);
    expect(document.querySelectorAll("[data-testid=window-split-notice]")).toHaveLength(1);
    // Dismiss works there too.
    [...document.querySelectorAll("button")].find((b) => b.textContent === "Dismiss")!.click();
    await waitFor(() => expect(notice()).toBeNull());
  });

  it.each([1, 3])(
    "shows the banner again for a second split of the tab of %i windows after one pane",
    async (count) => {
      const { app, tabId, control } = await fewWindows(count);
      const split = async (pane: number) => {
        fakeRuntimeControls.splitWindow(control, 0, pane);
        await waitFor(() => expect(notice()).not.toBeNull());
      };
      const collapse = async () => {
        fakeRuntimeControls.collapseWindow(control, 0);
        await waitFor(() => expect(app.runtimeTabs.getSplits().get(tabId)).toBeUndefined());
      };
      await split(71);
      // Dismissed, the first split does not hold the second back.
      [...document.querySelectorAll("button")].find((b) => b.textContent === "Dismiss")!.click();
      await waitFor(() => expect(notice()).toBeNull());
      await collapse();
      await split(72);
      await collapse();
      expect(notice()).toBeNull();
    },
  );

  it("opens tmux's own view from the banner of a one-window tab", async () => {
    const { app, control } = await fewWindows(1);
    fakeRuntimeControls.splitWindow(control, 0, 77);
    await waitFor(() => expect(fullView()).not.toBeNull());
    fullView()!.click();
    await waitFor(() => expect(fakeRuntimeControls.commands()).toContain(`detach ${control}`));
    await waitFor(() => expect(app.runtimeTabs.focused()).toEqual({ kind: "pty" }), PATIENT);
    expect(notice()).toBeNull();
  });
});

describe("the end of the control client that opened the full tmux view", () => {
  it("arriving after the PTY attached leaves the working terminal alone", async () => {
    const { app, control } = await attachedWith(8);
    // The old client's end is held: tmux's `%exit` comes late.
    fakeRuntimeControls.holdEnds(true);
    fakeRuntimeControls.splitWindow(control, 0, 77);
    await waitFor(() => expect(fullView()).not.toBeNull());
    fullView()!.click();
    // The wait for the end runs out, and the session attaches by the PTY.
    await waitFor(() => expect(app.runtimeTabs.focused()).toEqual({ kind: "pty" }), {
      timeout: 8000,
    });
    const terminal = () => app.workspace.terminal(app.workspace.activeTab!.focused)!;
    await waitFor(() => expect(terminal().getStatus().kind).toBe("running"));
    const before = attaches().length;
    // The old end arrives now: it is not the record's client any more.
    fakeRuntimeControls.releaseEnds();
    await waitFor(() =>
      expect(app.runtimeTabs.staleEvents.some((e) => e.startsWith("ended"))).toBe(true),
    );
    await settle();
    expect(attaches()).toHaveLength(before);
    expect(app.runtimeTabs.focused()).toEqual({ kind: "pty" });
    expect(terminal().getStatus().kind).toBe("running");
    fakeRuntimeControls.holdEnds(false);
  });
});

describe("Open full tmux view while the tab's windows are chosen", () => {
  it("attaches the tab's current pane after the handoff and drops the choice made before it", async () => {
    const { app, bar, control } = await attachedWith(8);
    fakeRuntimeControls.holdEnds(true);
    fakeRuntimeControls.splitWindow(control, 0, 77);
    await waitFor(() => expect(fullView()).not.toBeNull());
    // A window chosen before the handoff is still waiting for the host.
    fakeRuntimeControls.holdResolves(true);
    barButton(4)!.click();
    await waitFor(() => expect(fakeRuntimeControls.waitingResolves()).toBe(1));
    fullView()!.click();
    await waitFor(() => expect(fakeRuntimeControls.commands()).toContain(`detach ${control}`));
    // Its answer comes during the handoff: it is discarded.
    const before = shows().length;
    fakeRuntimeControls.releaseResolves();
    await settle();
    expect(bar()?.active).toBe(0);
    expect(shows().slice(before)).toEqual([]);
    // A window chosen during the handoff does replace the pane.
    fakeRuntimeControls.holdResolves(false);
    barButton(3)!.click();
    await waitFor(() => expect(bar()?.active).toBe(3));
    // The old client ends: the full view opens for the pane the tab has now.
    fakeRuntimeControls.releaseEnds();
    await waitFor(() => expect(app.runtimeTabs.focused()).toEqual({ kind: "pty" }), PATIENT);
    fakeRuntimeControls.holdEnds(false);
  });

  it("says so, and keeps its notice, when the tab is gone by then", async () => {
    const { app, tabId, control } = await attachedWith(8);
    fakeRuntimeControls.holdEnds(true);
    fakeRuntimeControls.splitWindow(control, 0, 77);
    await waitFor(() => expect(fullView()).not.toBeNull());
    const opened = app.runtimeTabs.openFullView(tabId);
    await waitFor(() => expect(fakeRuntimeControls.commands()).toContain(`detach ${control}`));
    // The tab closes during the wait.
    app.workspace.closeTab(tabId);
    fakeRuntimeControls.releaseEnds();
    await expect(opened).resolves.toBe(false);
    expect(app.hosts.getSnapshot().notice).toContain("could not open the full tmux view");
    fakeRuntimeControls.holdEnds(false);
  });
});

const dismissNotice = () =>
  [...document.querySelectorAll("button")].find((b) => b.textContent === "Dismiss")!.click();

describe("two windows of one tab split by another client", () => {
  it("keeps the notice and the action for the window still split", async () => {
    const { app, tabId, control } = await attachedWith(8);
    fakeRuntimeControls.splitWindow(control, 0, 71);
    fakeRuntimeControls.splitWindow(control, 3, 72);
    await waitFor(() => expect(app.runtimeTabs.getSplits().get(tabId)).toEqual([0, 3]));
    expect(notice()?.textContent).toContain("2 windows were split");
    // Only the window that split last collapses: the other is still split.
    fakeRuntimeControls.collapseWindow(control, 3);
    await waitFor(() => expect(app.runtimeTabs.getSplits().get(tabId)).toEqual([0]));
    expect(notice()?.textContent).toContain("Window 0 now has several panes");
    expect(fullView()).not.toBeNull();
    fakeRuntimeControls.collapseWindow(control, 0);
    await waitFor(() => expect(notice()).toBeNull());
  });

  it("keeps a dismissed window dismissed until it collapses and splits again", async () => {
    const { app, tabId, control } = await attachedWith(8);
    fakeRuntimeControls.splitWindow(control, 0, 71);
    fakeRuntimeControls.splitWindow(control, 3, 72);
    await waitFor(() => expect(notice()).not.toBeNull());
    dismissNotice();
    await waitFor(() => expect(notice()).toBeNull());
    // Window 3 collapses: window 0 stays split, and stays dismissed.
    fakeRuntimeControls.collapseWindow(control, 3);
    await settle();
    expect(notice()).toBeNull();
    // Window 0 collapses and splits again: the notice returns.
    fakeRuntimeControls.collapseWindow(control, 0);
    await settle();
    fakeRuntimeControls.splitWindow(control, 0, 73);
    await waitFor(() => expect(app.runtimeTabs.getSplits().get(tabId)).toEqual([0]));
    expect(notice()).not.toBeNull();
  });
});

const detached = () =>
  expect(fakeRuntimeControls.commands().some((c) => c.startsWith("detach"))).toBe(true);

describe("split notices across control clients", () => {
  it("tells a window split again under the client that attached after a collapse", async () => {
    const { app, tabId, control } = await attachedWith(8);
    fakeRuntimeControls.splitWindow(control, 0, 71);
    await waitFor(() => expect(notice()).not.toBeNull());
    dismissNotice();
    await waitFor(() => expect(notice()).toBeNull());
    app.commands.run("tmux.detach");
    await waitFor(detached);
    await waitFor(() => expect(app.focusedDetached()).toBe(true));
    // Another client closes the added pane while the tab is detached.
    fakeRuntimeControls.collapseWindow(control, 0);
    app.commands.run("tmux.attachAgain");
    // A control client of its own, not the one that was detached.
    let next = control;
    await waitFor(() => {
      const focused = app.runtimeTabs.focused();
      expect(focused?.kind).toBe("control");
      next = focused?.kind === "control" ? focused.control : control;
      expect(next).not.toBe(control);
    }, PATIENT);
    expect(app.runtimeTabs.getSplits().get(tabId)).toBeUndefined();
    // The same window splits again: the dismissed notice of the old client
    // does not hold it back.
    fakeRuntimeControls.splitWindow(next, 0, 72);
    await waitFor(() => expect(notice()).not.toBeNull());
    expect(fullView()).not.toBeNull();
  });

  it("does not carry a dismissed notice to the client of a session that is still split", async () => {
    const { app, tabId, control } = await attachedWith(8);
    fakeRuntimeControls.splitWindow(control, 0, 71);
    await waitFor(() => expect(notice()).not.toBeNull());
    dismissNotice();
    app.commands.run("tmux.detach");
    await waitFor(() => expect(app.focusedDetached()).toBe(true));
    // Still split on the host: the session attaches through tmux's own client,
    // which has nothing to dismiss, and the old dismissal is gone.
    app.commands.run("tmux.attachAgain");
    await waitFor(() => expect(app.runtimeTabs.focused()).toEqual({ kind: "pty" }), PATIENT);
    expect(app.runtimeTabs.getSplits().get(tabId)).toBeUndefined();
    expect(notice()).toBeNull();
  });
});
