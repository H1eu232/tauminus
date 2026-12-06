// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it, vi } from "vitest";

import { assertValid, paneIds } from "./layout.ts";
import {
  HOME_TERMINAL,
  MAX_PANES,
  MAX_PANES_PER_TAB,
  MAX_TAB_NAME_BYTES,
  type PaneTerminal,
  type Placement,
  Workspace,
} from "./workspace.ts";

class FakeTerminal implements PaneTerminal {
  status: { kind: string; code?: number | null } = { kind: "running" };
  disposed = 0;
  focused = 0;
  #listeners = new Set<() => void>();

  getStatus() {
    return this.status;
  }

  subscribe(listener: () => void) {
    this.#listeners.add(listener);
    return () => this.#listeners.delete(listener);
  }

  focus() {
    this.focused += 1;
  }

  dispose() {
    this.disposed += 1;
  }

  closed: Promise<void> = Promise.resolve();
  heldUntil: Promise<unknown> | undefined;

  /** Whether the terminal opened its session: after what it waited for settled. */
  opened = true;

  holdOpenUntil(until: Promise<unknown>) {
    this.heldUntil = until;
    this.opened = false;
    void until.then(() => {
      this.opened = true;
    });
  }

  exit(code: number | null) {
    this.status = { kind: "exited", code };
    for (const listener of this.#listeners) listener();
  }
}

/** A promise the test settles by hand. */
function deferred() {
  let resolve!: () => void;
  const promise = new Promise<void>((done) => {
    resolve = done;
  });
  return { promise, resolve };
}

function setup() {
  const terminals = new Map<string, FakeTerminal>();
  const workspace = new Workspace((paneId) => {
    const terminal = new FakeTerminal();
    terminals.set(paneId, terminal);
    return terminal;
  });
  return { workspace, terminals };
}

const tabIds = (w: Workspace) => w.getSnapshot().tabs.map((t) => t.id);

describe("Workspace tabs", () => {
  it("opens tabs and activates the newest", () => {
    const { workspace } = setup();
    workspace.newTab(HOME_TERMINAL);
    workspace.newTab(HOME_TERMINAL);
    const { tabs, activeTabId } = workspace.getSnapshot();
    expect(tabs).toHaveLength(2);
    expect(activeTabId).toBe(tabs[1]?.id);
  });

  it("closing the active tab shows the tab it was opened from, else the last tab", () => {
    const { workspace } = setup();
    workspace.newTab(HOME_TERMINAL);
    workspace.newTab(HOME_TERMINAL);
    workspace.newTab(HOME_TERMINAL);
    const [a, b, c] = tabIds(workspace);
    // b was opened from a, c from b.
    workspace.closeTab(c!);
    expect(workspace.getSnapshot().activeTabId).toBe(b);
    workspace.newTab(HOME_TERMINAL);
    const [, , d] = tabIds(workspace);
    workspace.activateTab(a!);
    workspace.activateTab(d!);
    // d's opener b is still open: it wins over the last tab.
    workspace.closeTab(d!);
    expect(workspace.getSnapshot().activeTabId).toBe(b);
    // b's opener a is still open.
    workspace.closeTab(b!);
    expect(workspace.getSnapshot().activeTabId).toBe(a);
  });

  it("gives a restored tab no opener, so closing it shows the last tab", () => {
    const { workspace } = setup();
    workspace.newTab(HOME_TERMINAL, undefined, { restored: true });
    workspace.newTab(HOME_TERMINAL, undefined, { restored: true });
    workspace.newTab(HOME_TERMINAL, undefined, { restored: true });
    expect(workspace.getSnapshot().tabs.map((t) => t.opener)).toEqual([
      undefined,
      undefined,
      undefined,
    ]);
    const [, b] = tabIds(workspace);
    workspace.activateTab(b!);
    workspace.closeTab(b!);
    expect(workspace.getSnapshot().activeTabId).toBe(tabIds(workspace)[1]);
  });

  it("closing the active tab whose opener is gone shows the last tab of its group", () => {
    const { workspace } = setup();
    const other: Placement = { host: null, project: "api", kind: "terminal" };
    workspace.newTab(HOME_TERMINAL);
    workspace.newTab(HOME_TERMINAL);
    workspace.newTab(HOME_TERMINAL);
    workspace.newTab(other);
    const [a, b, c, d] = tabIds(workspace);
    workspace.closeTab(b!);
    workspace.activateTab(c!);
    // c was opened from b, which is closed: the last Home tab, a, shows; d is another project.
    workspace.moveTab(c!, 0);
    workspace.closeTab(c!);
    expect(workspace.getSnapshot().activeTabId).toBe(a);
    // The last tab of a group leaves none active, never one of another project.
    workspace.closeTab(a!);
    expect(workspace.getSnapshot().activeTabId).toBeUndefined();
    expect(tabIds(workspace)).toEqual([d]);
  });

  it("closing a tab that is not active keeps the active one", () => {
    const { workspace } = setup();
    workspace.newTab(HOME_TERMINAL);
    workspace.newTab(HOME_TERMINAL);
    const [a, b] = tabIds(workspace);
    workspace.closeTab(a!);
    expect(workspace.getSnapshot().activeTabId).toBe(b);
  });

  it("closing a tab disposes each of its terminals once", () => {
    const { workspace, terminals } = setup();
    workspace.newTab(HOME_TERMINAL);
    workspace.split("row");
    const tab = workspace.activeTab!;
    workspace.closeTab(tab.id);
    for (const id of paneIds(tab.root)) {
      expect(terminals.get(id)?.disposed).toBe(1);
    }
    expect(workspace.paneCount).toBe(0);
  });

  it("cycles through tabs in both directions with wrap-around", () => {
    const { workspace } = setup();
    workspace.newTab(HOME_TERMINAL);
    workspace.newTab(HOME_TERMINAL);
    const [a, b] = tabIds(workspace);
    workspace.cycleTab(1);
    expect(workspace.getSnapshot().activeTabId).toBe(a);
    workspace.cycleTab(-1);
    expect(workspace.getSnapshot().activeTabId).toBe(b);
  });

  it("moves tabs and clamps the target position", () => {
    const { workspace } = setup();
    workspace.newTab(HOME_TERMINAL);
    workspace.newTab(HOME_TERMINAL);
    workspace.newTab(HOME_TERMINAL);
    const [a, b, c] = tabIds(workspace);
    workspace.moveTab(a!, 2);
    expect(tabIds(workspace)).toEqual([b, c, a]);
    workspace.moveTab(a!, -5);
    expect(tabIds(workspace)).toEqual([a, b, c]);
    workspace.activateTab(c!);
    workspace.moveActiveTab(-1);
    expect(tabIds(workspace)).toEqual([a, c, b]);
    workspace.moveTab(a!, Number.NaN);
    expect(tabIds(workspace)).toEqual([a, c, b]);
  });

  it("cycles and moves among the tabs of the active tab's group only", () => {
    const { workspace } = setup();
    const api: Placement = { host: null, project: "api", kind: "terminal" };
    workspace.newTab(HOME_TERMINAL);
    workspace.newTab(api);
    workspace.newTab(HOME_TERMINAL);
    workspace.newTab(api);
    const [h1, a1, h2, a2] = tabIds(workspace);
    workspace.cycleTab(1);
    expect(workspace.getSnapshot().activeTabId).toBe(a1);
    workspace.cycleTab(1);
    expect(workspace.getSnapshot().activeTabId).toBe(a2);
    workspace.moveActiveTab(-1);
    expect(tabIds(workspace)).toEqual([h1, a2, a1, h2]);
    expect(workspace.groupOf(workspace.activeTab!).map((t) => t.id)).toEqual([a2, a1]);
    // Already first in its group: it stays, and Home's tabs are not passed.
    workspace.moveActiveTab(-1);
    expect(tabIds(workspace)).toEqual([h1, a2, a1, h2]);
    workspace.moveActiveTab(1);
    expect(tabIds(workspace)).toEqual([h1, a1, a2, h2]);
  });

  it("moves a tab onto another of its group, and never into another group", () => {
    const { workspace } = setup();
    const api: Placement = { host: null, project: "api", kind: "terminal" };
    workspace.newTab(HOME_TERMINAL);
    workspace.newTab(HOME_TERMINAL);
    workspace.newTab(api);
    workspace.newTab(HOME_TERMINAL);
    const [a, b, x, c] = tabIds(workspace);
    workspace.moveTabTo(c!, a!);
    expect(tabIds(workspace)).toEqual([c, a, b, x]);
    workspace.moveTabTo(c!, b!);
    expect(tabIds(workspace)).toEqual([a, b, c, x]);
    const before = workspace.getSnapshot();
    workspace.moveTabTo(a!, x!);
    workspace.moveTabTo(a!, a!);
    workspace.moveTabTo("missing", a!);
    expect(workspace.getSnapshot()).toBe(before);
  });

  it("renames a tab, trims and bounds the name, and a blank name clears it", () => {
    const { workspace } = setup();
    workspace.newTab(HOME_TERMINAL);
    const id = workspace.activeTab!.id;
    workspace.renameTab(id, "  build  ");
    expect(workspace.tab(id)?.name).toBe("build");
    const before = workspace.getSnapshot();
    workspace.renameTab(id, "build");
    expect(workspace.getSnapshot()).toBe(before);
    // "é" is 2 bytes; a family emoji is one character of 25 and is never split.
    workspace.renameTab(id, "é".repeat(MAX_TAB_NAME_BYTES));
    expect(workspace.tab(id)?.name).toBe("é".repeat(MAX_TAB_NAME_BYTES / 2));
    const family = "\u{1F468}\u200D\u{1F469}\u200D\u{1F467}\u200D\u{1F466}";
    workspace.renameTab(id, family.repeat(50));
    expect(workspace.tab(id)?.name).toBe(family.repeat(40));
    workspace.renameTab(id, "   ");
    expect(workspace.tab(id)).not.toHaveProperty("name");
    workspace.newTab(HOME_TERMINAL, undefined, { name: " kept " });
    expect(workspace.activeTab?.name).toBe("kept");
  });

  it("shows no tab after deactivate, and keeps every tab", () => {
    const { workspace } = setup();
    workspace.newTab(HOME_TERMINAL);
    workspace.deactivate();
    expect(workspace.getSnapshot().activeTabId).toBeUndefined();
    expect(workspace.getSnapshot().tabs).toHaveLength(1);
    const before = workspace.getSnapshot();
    workspace.deactivate();
    expect(workspace.getSnapshot()).toBe(before);
  });

  it("publishes a new snapshot only when something changes", () => {
    const { workspace } = setup();
    workspace.newTab(HOME_TERMINAL);
    const before = workspace.getSnapshot();
    workspace.moveTab("missing", 0);
    workspace.activateTab("missing");
    expect(workspace.getSnapshot()).toBe(before);
  });
});

describe("Workspace specs", () => {
  it("opens each pane with its spec and splits with the focused pane's", () => {
    const opened: [string, string | undefined][] = [];
    const workspace = new Workspace<FakeTerminal, string>((paneId, spec) => {
      opened.push([paneId, spec]);
      return new FakeTerminal();
    });
    workspace.newTab(HOME_TERMINAL);
    workspace.newTab(HOME_TERMINAL, "ssh:db");
    workspace.split("row");
    workspace.split("column", "ssh:web");
    expect(opened.map(([, spec]) => spec)).toEqual([undefined, "ssh:db", "ssh:db", "ssh:web"]);
    expect(workspace.focusedSpec()).toBe("ssh:web");
  });
});

describe("Workspace placement", () => {
  it("every tab has a host, a project and a kind, and is found by id", () => {
    const { workspace } = setup();
    const api: Placement = { host: "web", project: "api", kind: "agent" };
    workspace.newTab(HOME_TERMINAL);
    const home = workspace.activeTab!;
    workspace.openTemplate({ kind: "pane", spec: undefined }, api);
    const remote = workspace.activeTab!;
    expect(home).toMatchObject({ host: null, project: "home", kind: "terminal" });
    expect(remote).toMatchObject(api);
    expect(workspace.tab(home.id)).toBe(home);
    expect(workspace.tab(remote.id)).toBe(remote);
    workspace.closeTab(home.id);
    expect(workspace.tab(home.id)).toBeUndefined();
    // A split keeps the tab where it was placed.
    workspace.split("row");
    expect(workspace.tab(remote.id)).toMatchObject(api);
  });
});

describe("Workspace panes", () => {
  it("splits the focused pane and focuses the new one", () => {
    const { workspace } = setup();
    workspace.newTab(HOME_TERMINAL);
    const first = workspace.activeTab!.focused;
    expect(workspace.split("row")).toEqual({ ok: true });
    const tab = workspace.activeTab!;
    expect(paneIds(tab.root)).toHaveLength(2);
    expect(tab.focused).not.toBe(first);
  });

  it("evens every split of every tab, keeping each tab, pane and terminal", () => {
    const { workspace, terminals } = setup();
    workspace.newTab(HOME_TERMINAL);
    workspace.split("row");
    workspace.split("column");
    const first = workspace.activeTab!;
    if (first.root.kind !== "split") throw new Error("no split");
    workspace.resize(first.id, first.root.id, [70, 30]);
    workspace.newTab(HOME_TERMINAL);
    workspace.split("row");
    const second = workspace.activeTab!;
    if (second.root.kind !== "split") throw new Error("no split");
    workspace.resize(second.id, second.root.id, [20, 80]);
    workspace.newTab(HOME_TERMINAL);
    const single = workspace.activeTab!;
    const panesBefore = workspace.getSnapshot().tabs.map((tab) => paneIds(tab.root));

    void workspace.balanceAll();

    const { tabs } = workspace.getSnapshot();
    expect(tabs.map((tab) => tab.id)).toEqual([first.id, second.id, single.id]);
    expect(tabs.map((tab) => paneIds(tab.root))).toEqual(panesBefore);
    expect(tabs[2]).toBe(single);
    const sizes = (node: (typeof tabs)[number]["root"]): number[][] =>
      node.kind === "pane" ? [] : [[...node.sizes], ...node.children.flatMap(sizes)];
    expect(sizes(tabs[0]!.root)).toEqual([
      [50, 50],
      [50, 50],
    ]);
    expect(sizes(tabs[1]!.root)).toEqual([[50, 50]]);
    for (const tab of tabs) assertValid(tab.root);
    // Three panes, two and one: the six terminals all stay.
    expect(terminals.size).toBe(6);
    expect([...terminals.values()].every((t) => t.disposed === 0)).toBe(true);
  });

  it("the pane cap stays 16 per tab: the 17th split is refused with a reason", () => {
    expect(MAX_PANES_PER_TAB).toBe(16);
    const { workspace } = setup();
    workspace.newTab(HOME_TERMINAL);
    for (let i = 1; i < MAX_PANES_PER_TAB; i += 1) {
      expect(workspace.split(i % 2 ? "row" : "column")).toEqual({ ok: true });
    }
    expect(workspace.split("row")).toEqual({
      ok: false,
      reason: "A tab holds at most 16 panes",
    });
    expect(paneIds(workspace.activeTab!.root)).toHaveLength(MAX_PANES_PER_TAB);
  });

  it("the cap stays 64 sessions: the 65th open returns a reason", () => {
    expect(MAX_PANES).toBe(64);
    const { workspace, terminals } = setup();
    for (let i = 0; i < MAX_PANES; i += 1) {
      expect(workspace.newTab(HOME_TERMINAL)).toEqual({ ok: true });
    }
    const refused = { ok: false, reason: "At most 64 terminals can be open at once" };
    expect(workspace.newTab(HOME_TERMINAL)).toEqual(refused);
    expect(workspace.split("row")).toEqual(refused);
    expect(terminals.size).toBe(64);
  });

  it("replaces a pane one for one at the limit, the new one opening after the old one closed", () => {
    const { workspace, terminals } = setup();
    for (let i = 0; i < MAX_PANES; i += 1) workspace.newTab(HOME_TERMINAL);
    const [first] = paneIds(workspace.getSnapshot().tabs[0]!.root);
    const old = terminals.get(first!)!;
    const closing = Promise.resolve();
    old.closed = closing;
    const fresh = workspace.replacePane(first!, undefined);
    expect(fresh).toBeDefined();
    expect(workspace.paneCount).toBe(MAX_PANES);
    expect(old.disposed).toBe(1);
    expect(terminals.get(fresh!)!.heldUntil).toBe(closing);
    if (fresh === undefined) throw new Error("no pane");
    // Below the limit the old pane stays until the new one is up.
    workspace.closePane(fresh);
    const next = workspace.replacePane(
      paneIds(workspace.getSnapshot().tabs[1]!.root)[0]!,
      undefined,
    );
    expect(next).toBeDefined();
    expect(terminals.get(next!)!.heldUntil).toBeUndefined();
  });

  it("opens the replacement at the limit only after the old session's close settled", async () => {
    const { workspace, terminals } = setup();
    for (let i = 0; i < MAX_PANES; i += 1) workspace.newTab(HOME_TERMINAL);
    const [first] = paneIds(workspace.getSnapshot().tabs[0]!.root);
    // The backend answers the close late: its permit is back only then.
    const late = deferred();
    terminals.get(first!)!.closed = late.promise;
    const fresh = workspace.replacePane(first!, undefined);
    if (fresh === undefined) throw new Error("no pane");
    const replacement = terminals.get(fresh)!;
    await Promise.resolve();
    expect(replacement.opened).toBe(false);
    late.resolve();
    await vi.waitFor(() => expect(replacement.opened).toBe(true));
  });

  it("closing the last pane closes its tab", () => {
    const { workspace } = setup();
    workspace.newTab(HOME_TERMINAL);
    workspace.closePane();
    expect(workspace.getSnapshot().tabs).toHaveLength(0);
  });

  it("closing the focused pane moves focus to its neighbour", () => {
    const { workspace, terminals } = setup();
    workspace.newTab(HOME_TERMINAL);
    const left = workspace.activeTab!.focused;
    workspace.split("row");
    const right = workspace.activeTab!.focused;
    workspace.closePane();
    expect(workspace.activeTab!.focused).toBe(left);
    expect(terminals.get(right)?.disposed).toBe(1);
    expect(terminals.get(left)?.disposed).toBe(0);
  });

  it("gives focus to the pane that grows when the focused pane closes", () => {
    // row[A, column[B, C]]: closing B grows C, so C gets focus, not A.
    const { workspace } = setup();
    workspace.newTab(HOME_TERMINAL);
    workspace.split("row");
    const b = workspace.activeTab!.focused;
    workspace.split("column");
    const c = workspace.activeTab!.focused;
    workspace.focusPane(b);
    workspace.closePane();
    expect(workspace.activeTab!.focused).toBe(c);
  });

  it("moves focus spatially and focuses the terminal", () => {
    const { workspace, terminals } = setup();
    workspace.newTab(HOME_TERMINAL);
    const left = workspace.activeTab!.focused;
    workspace.split("row");
    const right = workspace.activeTab!.focused;
    workspace.focusNeighbor("left");
    expect(workspace.activeTab!.focused).toBe(left);
    expect(terminals.get(left)?.focused).toBe(1);
    workspace.focusNeighbor("left");
    expect(workspace.activeTab!.focused).toBe(left);
    workspace.focusNeighbor("right");
    expect(workspace.activeTab!.focused).toBe(right);
  });

  it("focusing a pane in another tab activates that tab", () => {
    const { workspace } = setup();
    workspace.newTab(HOME_TERMINAL);
    const firstPane = workspace.activeTab!.focused;
    const firstTab = workspace.activeTab!.id;
    workspace.newTab(HOME_TERMINAL);
    workspace.focusPane(firstPane);
    expect(workspace.getSnapshot().activeTabId).toBe(firstTab);
  });

  it("closes a pane whose shell exits with code 0", async () => {
    const { workspace, terminals } = setup();
    workspace.newTab(HOME_TERMINAL);
    workspace.split("row");
    const pane = workspace.activeTab!.focused;
    terminals.get(pane)?.exit(0);
    await Promise.resolve();
    expect(paneIds(workspace.activeTab!.root)).not.toContain(pane);
    expect(terminals.get(pane)?.disposed).toBe(1);
  });

  it.each([1, null])(
    "keeps a pane whose shell exits with %s, so the message stays readable",
    async (code) => {
      const { workspace, terminals } = setup();
      workspace.newTab(HOME_TERMINAL);
      const pane = workspace.activeTab!.focused;
      terminals.get(pane)?.exit(code);
      await Promise.resolve();
      expect(paneIds(workspace.activeTab!.root)).toContain(pane);
    },
  );

  it("dispose releases every terminal once and ignores later calls", () => {
    const { workspace, terminals } = setup();
    workspace.newTab(HOME_TERMINAL);
    workspace.split("column");
    workspace.newTab(HOME_TERMINAL);
    workspace.dispose();
    for (const terminal of terminals.values()) {
      expect(terminal.disposed).toBe(1);
    }
    expect(workspace.newTab(HOME_TERMINAL)).toEqual({
      ok: false,
      reason: "The workspace is closed",
    });
  });
});

const leaf = (spec: string) => ({ kind: "pane" as const, spec });

describe("Workspace templates", () => {
  it("opens a saved layout again with its specs and shares", () => {
    const opened: (string | undefined)[] = [];
    const workspace = new Workspace<FakeTerminal, string>((_id, spec) => {
      opened.push(spec);
      return new FakeTerminal();
    });
    workspace.newTab(HOME_TERMINAL, "a");
    workspace.split("row", "b");
    workspace.split("column", "c");
    const [template] = workspace.templates();
    expect(workspace.openTemplate(template!, HOME_TERMINAL)).toEqual({ ok: true });
    expect(opened).toEqual(["a", "b", "c", "a", "b", "c"]);
    const tab = workspace.activeTab!;
    assertValid(tab.root);
    expect(workspace.templates()[1]).toEqual(template);
  });

  it("repairs a template read from storage, and refuses one past the limits", () => {
    const workspace = new Workspace<FakeTerminal, string>(() => new FakeTerminal());
    // One child, bad sizes, and a child split in its parent's direction.
    expect(
      workspace.openTemplate(
        {
          kind: "split",
          direction: "row",
          sizes: [-1, Number.NaN],
          children: [
            {
              kind: "split",
              direction: "row",
              sizes: [50, 50],
              children: [leaf("a"), leaf("b")],
            },
            { kind: "split", direction: "column", sizes: [100], children: [leaf("c")] },
          ],
        },
        HOME_TERMINAL,
      ),
    ).toEqual({ ok: true });
    const root = workspace.activeTab!.root;
    assertValid(root);
    expect(paneIds(root)).toHaveLength(3);
    const many = {
      kind: "split" as const,
      direction: "row" as const,
      sizes: [],
      children: Array.from({ length: MAX_PANES_PER_TAB + 1 }, () => leaf("x")),
    };
    expect(workspace.openTemplate(many, HOME_TERMINAL)).toEqual({
      ok: false,
      reason: "A tab holds at most 16 panes",
    });
    expect(workspace.openTemplate({ ...many, children: [] }, HOME_TERMINAL)).toEqual({
      ok: false,
      reason: "The layout holds no pane",
    });
    // Shares far apart are shared equally; the layout stays valid.
    for (const sizes of [
      [1e308, 1e308],
      [5e-324, 1],
      [1e-300, 1],
    ]) {
      expect(
        workspace.openTemplate(
          {
            kind: "split",
            direction: "column",
            sizes,
            children: [leaf("a"), leaf("b")],
          },
          HOME_TERMINAL,
        ),
      ).toEqual({ ok: true });
      assertValid(workspace.activeTab!.root);
      expect(workspace.activeTab!.root).toMatchObject({ sizes: [50, 50] });
    }
  });
});

it("returns and reuses retained panes at the cap without opening a new terminal", () => {
  const { workspace, terminals } = setup();
  for (let i = 0; i < MAX_PANES; i++) workspace.newTab(HOME_TERMINAL);
  workspace.leaveLayout(() => true);
  const all = workspace.getRetainedTerminals();
  expect(all).toHaveLength(MAX_PANES);
  expect(workspace.getRetainedTerminals()).toBe(all);
  expect(workspace.newTab(HOME_TERMINAL).ok).toBe(false);
  const first = all[0]!;
  const next = all[1]!;
  expect(
    workspace.openTemplate({ kind: "pane", spec: undefined }, HOME_TERMINAL, {}, () => first.paneId)
      .ok,
  ).toBe(true);
  workspace.returnRetained(next.paneId);
  expect(workspace.terminal(next.paneId)).toBe(next.terminal);
  expect(workspace.paneCount).toBe(MAX_PANES);
  expect(terminals.size).toBe(MAX_PANES);
  all[2]!.terminal.exit(null);
  expect(workspace.getRetainedTerminals()).toHaveLength(MAX_PANES - 3);
  expect(workspace.paneCount).toBe(MAX_PANES - 1);
});

it("preserves a returned terminal's tab folder after a rename and workspace switch", () => {
  const { workspace } = setup();
  workspace.newTab(HOME_TERMINAL, undefined, { folder: "/work/analysis" });
  const pane = workspace.activeTab!.focused;
  workspace.renameTab(workspace.activeTab!.id, "Analysis");
  workspace.leaveLayout(() => true);
  expect(workspace.getRetainedTerminals()[0]?.tab.folder).toBe("/work/analysis");
  workspace.returnRetained(pane);
  expect(workspace.activeTab).toMatchObject({
    name: "Analysis",
    folder: "/work/analysis",
    focused: pane,
  });
});
