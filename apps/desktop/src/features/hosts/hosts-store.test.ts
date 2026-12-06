// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from "vitest";

import { fakeHosts } from "@/ipc/fake-hosts.ts";
import type { HostsClient } from "@/ipc/index.ts";

import { HostsStore } from "./hosts-store.ts";

describe("HostsStore", () => {
  it("loads the list and the import offer", async () => {
    const store = new HostsStore(fakeHosts());
    expect(store.getSnapshot().status).toBe("loading");
    await store.load();
    expect(store.getSnapshot()).toMatchObject({ status: "ready", configAliases: 4 });
  });

  it("shows only what the backend returned after a change", async () => {
    const store = new HostsStore(fakeHosts());
    await store.load();
    await store.saveGroup({ name: "prod" });
    const group = store.getSnapshot().view.groups[0]!;
    await store.saveHost({ label: "db", address: "db.internal", group: group.id });
    const host = store.getSnapshot().view.hosts[0]!;
    expect(store.groupName(host)).toBe("prod");
    await store.deleteGroup(group.id);
    expect(store.groupName(store.getSnapshot().view.hosts[0]!)).toBe("");
  });

  it.each(["save", "delete"])(
    "keeps a later %s when a finalizing import settles",
    async (mutation) => {
      const client = fakeHosts();
      const existing = (await client.saveHost({ label: "existing", address: "existing.test" }))
        .hosts[0]!;
      let committed!: () => void;
      const written = new Promise<void>((done) => {
        committed = done;
      });
      let release!: () => void;
      const held = new Promise<void>((done) => {
        release = done;
      });
      const store = new HostsStore({
        ...client,
        async importSshConfig(token, chosen, finalizing) {
          finalizing?.();
          const stale = await client.importSshConfig(token, chosen);
          committed();
          await held;
          return stale;
        },
      });
      await store.load();
      const preview = await store.sshConfigPreview();
      const selected = preview.hosts.findIndex((h) => h.state.kind === "new");
      const saving = store.importSshConfig(preview.token, [selected]);
      await written;
      if (mutation === "save") await store.saveHost({ label: "later", address: "later.test" });
      else await store.deleteHost(existing.id);
      release();
      await saving;
      expect(store.getSnapshot().view).toEqual(await client.list());
      expect(store.getSnapshot().sshImport?.kind).toBe("complete");
      expect(store.getSnapshot().notice).toContain("Imported 1 host");
    },
  );

  it.each([
    ["file", "save"],
    ["file", "delete"],
    ["cloud", "save"],
    ["cloud", "delete"],
  ] as const)("keeps a later %s import's %s whose reply comes first", async (source, mutation) => {
    const client = fakeHosts();
    const existing = (await client.saveHost({ label: "existing", address: "existing.test" }))
      .hosts[0]!;
    let committed!: () => void;
    const written = new Promise<void>((done) => {
      committed = done;
    });
    let release!: () => void;
    const held = new Promise<void>((done) => {
      release = done;
    });
    // The import's snapshot is taken when it saves; its reply is held.
    const store = new HostsStore({
      ...client,
      async importFrom(kind) {
        const stale = await client.importFrom(kind);
        committed();
        await held;
        return stale;
      },
      async cloudImport(token) {
        const stale = await client.cloudImport(token);
        committed();
        await held;
        return stale;
      },
    });
    await store.load();
    const importing =
      source === "file"
        ? store.importFrom("mobaXterm", true)
        : store
            .cloudPreview({ provider: "digitalOcean", scope: null, address: "public" })
            .then((preview) => store.cloudImport(preview.token, "DigitalOcean", true));
    await written;
    if (mutation === "save") await store.saveHost({ label: "later", address: "later.test" });
    else await store.deleteHost(existing.id);
    release();
    await importing;
    await expect.poll(async () => store.getSnapshot().view).toEqual(await client.list());
    const labels = store.getSnapshot().view.hosts.map((h) => h.label);
    // The mutation's change is kept: the host saved, or the host deleted gone.
    expect(mutation === "save" ? labels.includes("later") : !labels.includes("existing")).toBe(
      true,
    );
    expect(labels).toContain(source === "file" ? "moba-web" : "web-1");
    expect(store.getSnapshot().backgroundImport?.kind).toBe("report");
    expect(store.getSnapshot().notice).toContain("Imported");
  });

  it.each([
    ["file", "save"],
    ["file", "delete"],
    ["cloud", "save"],
    ["cloud", "delete"],
  ] as const)(
    "keeps a later %s import whose reply comes before an earlier %s's",
    async (source, mutation) => {
      const client = fakeHosts();
      const existing = (await client.saveHost({ label: "existing", address: "existing.test" }))
        .hosts[0]!;
      let committed!: () => void;
      const written = new Promise<void>((done) => {
        committed = done;
      });
      let release!: () => void;
      const held = new Promise<void>((done) => {
        release = done;
      });
      // The mutation is saved first; its reply is held past the import's.
      const store = new HostsStore({
        ...client,
        async saveHost(host) {
          const stale = await client.saveHost(host);
          committed();
          await held;
          return stale;
        },
        async deleteHost(id) {
          const stale = await client.deleteHost(id);
          committed();
          await held;
          return stale;
        },
      });
      await store.load();
      const changing =
        mutation === "save"
          ? store.saveHost({ label: "earlier", address: "earlier.test" })
          : store.deleteHost(existing.id);
      await written;
      if (source === "file") await store.importFrom("mobaXterm", true);
      else {
        const preview = await store.cloudPreview({
          provider: "digitalOcean",
          scope: null,
          address: "public",
        });
        await store.cloudImport(preview.token, "DigitalOcean", true);
      }
      const imported = store.getSnapshot().view;
      release();
      await changing;
      expect(store.getSnapshot().view).toEqual(imported);
      expect(store.getSnapshot().view).toEqual(await client.list());
      const labels = store.getSnapshot().view.hosts.map((h) => h.label);
      // The mutation's change is kept: the host saved, or the host deleted gone.
      expect(mutation === "save" ? labels.includes("earlier") : !labels.includes("existing")).toBe(
        true,
      );
      expect(labels).toContain(source === "file" ? "moba-web" : "web-1");
      expect(store.getSnapshot().backgroundImport?.kind).toBe("report");
    },
  );

  it("publishes a settled import while an alias count from an earlier load is still pending", async () => {
    const client = fakeHosts();
    let release!: (count: number) => void;
    const aliases = new Promise<number>((resolve) => {
      release = resolve;
    });
    let probes = 0;
    const store = new HostsStore({
      ...client,
      configAliases: () => {
        probes += 1;
        return aliases;
      },
      async importSshConfig(token, chosen, finalizing) {
        finalizing?.();
        return client.importSshConfig(token, chosen);
      },
    });
    const loading = store.load();
    const preview = await store.sshConfigPreview();
    await store.importSshConfig(preview.token, [
      preview.hosts.findIndex((h) => h.state.kind === "new"),
    ]);
    expect(probes).toBe(1);
    expect(store.getSnapshot()).toMatchObject({
      status: "ready",
      sshImport: { kind: "complete" },
      view: await client.list(),
    });
    release(7);
    await loading;
    expect(store.getSnapshot().configAliases).toBe(7);
  });

  it("ignores a stale alias probe that finishes after a newer load", async () => {
    const client = fakeHosts();
    let release!: (count: number) => void;
    const first = new Promise<number>((resolve) => {
      release = resolve;
    });
    let probes = 0;
    const store = new HostsStore({
      ...client,
      configAliases: () => (++probes === 1 ? first : Promise.resolve(8)),
    });
    const loading = store.load();
    await store.load();
    release(3);
    await loading;
    expect(store.getSnapshot().configAliases).toBe(8);
  });

  it("preserves a host saved while a refresh is waiting to reply", async () => {
    const client = fakeHosts();
    let captured!: () => void;
    const reading = new Promise<void>((resolve) => {
      captured = resolve;
    });
    let release!: () => void;
    const held = new Promise<void>((resolve) => {
      release = resolve;
    });
    let hold = false;
    const store = new HostsStore({
      ...client,
      async list() {
        const snapshot = await client.list();
        if (hold) {
          captured();
          await held;
        }
        return snapshot;
      },
      async importSshConfig(token, chosen, finalizing) {
        finalizing?.();
        return client.importSshConfig(token, chosen);
      },
    });
    await store.load();
    const preview = await store.sshConfigPreview();
    await store.importSshConfig(preview.token, [
      preview.hosts.findIndex((h) => h.state.kind === "new"),
    ]);
    expect(store.getSnapshot().sshImport?.kind).toBe("complete");
    expect(store.getSnapshot().view).toEqual(await client.list());
    hold = true;
    const refreshing = store.load();
    await reading;
    await store.saveHost({ label: "concurrent", address: "concurrent.test" });
    const current = await client.list();
    release();
    await refreshing;
    expect(store.getSnapshot()).toMatchObject({
      view: current,
      status: "ready",
      sshImport: { kind: "complete" },
    });
  });

  it("keeps the old list when a save fails", async () => {
    const client: HostsClient = {
      ...fakeHosts(),
      saveHost: async () => {
        throw new Error("disk full");
      },
    };
    const store = new HostsStore(client);
    await store.load();
    const before = store.getSnapshot();
    await expect(store.saveHost({ label: "x", address: "x" })).rejects.toThrow("disk full");
    expect(store.getSnapshot()).toBe(before);
  });

  it("reports a list that cannot load", async () => {
    const client: HostsClient = {
      ...fakeHosts(),
      list: async () => {
        throw new Error("hosts.json is unreadable");
      },
    };
    const store = new HostsStore(client);
    await store.load();
    expect(store.getSnapshot()).toMatchObject({
      status: "failed",
      error: "hosts.json is unreadable",
    });
  });

  it("imports the aliases chosen from a reading of ~/.ssh/config, and shows them saved", async () => {
    const store = new HostsStore(fakeHosts());
    await store.load();
    const preview = await store.sshConfigPreview();
    expect(preview.hosts.map((h) => [h.alias, h.state.kind])).toEqual([
      ["prompt", "new"],
      ["kbd", "new"],
      ["changed", "new"],
      ["legacy", "problem"],
    ]);
    const done = await store.importSshConfig(preview.token, [1, 0]);
    expect(done.result).toMatchObject({ added: 2, skippedCount: 0 });
    expect(
      store
        .getSnapshot()
        .view.hosts.map((h) => h.label)
        .toSorted(),
    ).toEqual(["kbd", "prompt"]);
    expect(done.preview.hosts.slice(0, 2).map((h) => h.state)).toEqual([
      { kind: "added", label: "prompt" },
      { kind: "added", label: "kbd" },
    ]);
    const again = await store.importSshConfig(preview.token, [0, 3]);
    expect(again.result).toMatchObject({
      added: 0,
      skippedCount: 2,
      skipped: [
        { alias: "prompt", reason: "already saved" },
        { alias: "legacy", reason: "Bad configuration option: compresion" },
      ],
    });
    // Add host reports it: the sidebar notice is for imports run elsewhere.
    expect(store.getSnapshot().notice).toBeUndefined();
  });

  it("names another client in its import, and does nothing when nothing was picked", async () => {
    const client = fakeHosts();
    const store = new HostsStore(client);
    await store.load();
    expect(await store.importFrom("mobaXterm")).toMatchObject({ added: 1, skippedCount: 1 });
    const state = store.getSnapshot();
    expect(state.notice).toBe(
      "Imported 1 host from MobaXterm; skipped 1: desk (a RDP session, not SSH)",
    );
    const group = state.view.groups.find((g) => g.name === "MobaXterm");
    expect(state.view.hosts.find((h) => h.label === "moba-web")?.group).toBe(group?.id);

    store.dismissNotice();
    const picked: HostsClient = { ...client, importFrom: async () => null };
    const cancelled = new HostsStore(picked);
    await cancelled.load();
    expect(await cancelled.importFrom("csv")).toBeNull();
    expect(cancelled.getSnapshot().notice).toBeUndefined();
  });

  it("counts every skipped host, though only the first are listed", async () => {
    const client = fakeHosts();
    const listed = Array.from({ length: 50 }, (_, i) => ({ alias: `h${i}`, reason: "x" }));
    const store = new HostsStore({
      ...client,
      importFrom: async () => ({
        added: 0,
        skipped: listed,
        skippedCount: 60,
        view: await client.list(),
        durabilityWarning: null,
      }),
    });
    await store.load();
    await store.importFrom("csv");
    const notice = store.getSnapshot().notice ?? "";
    expect(notice).toMatch(/^Imported 0 hosts from a CSV file; skipped 60: h0 \(x\)/);
    expect(notice).toMatch(/h49 \(x\), and 10 more$/);
  });

  it("places a newly saved host first, keeps order on edit, and reorders by target", async () => {
    const store = new HostsStore(fakeHosts());
    await store.load();
    await store.saveHost({ label: "alpha", address: "alpha.test" });
    await store.saveHost({ label: "beta", address: "beta.test" });
    await store.saveHost({ label: "gamma", address: "gamma.test" });
    expect(store.orderedHosts().map((h) => h.label)).toEqual(["gamma", "beta", "alpha"]);

    // Editing an existing host keeps its place.
    const beta = store.orderedHosts().find((h) => h.label === "beta")!;
    await store.saveHost({ id: beta.id, label: "beta-2", address: "beta.test" });
    expect(store.orderedHosts().map((h) => h.label)).toEqual(["gamma", "beta-2", "alpha"]);

    // Move alpha right after This computer.
    const alpha = store.orderedHosts().find((h) => h.label === "alpha")!;
    expect(await store.moveHost(alpha.id, { kind: "afterLocal" })).toEqual({
      index: 0,
      total: 3,
    });
    expect(store.orderedHosts().map((h) => h.label)).toEqual(["alpha", "gamma", "beta-2"]);

    // Moving alpha right after This computer again is a no-op.
    expect(await store.moveHost(alpha.id, { kind: "afterLocal" })).toBeUndefined();
  });

  it("serializes rapid stepHost moves against the latest snapshot and recovers after failure", async () => {
    const client = fakeHosts();
    let failOnce = true;
    const store = new HostsStore({
      ...client,
      moveHost: async (id, target) => {
        if (failOnce) {
          failOnce = false;
          throw new Error("disk full");
        }
        return client.moveHost(id, target);
      },
    });
    await store.load();
    await store.saveHost({ label: "a", address: "a.test" });
    await store.saveHost({ label: "b", address: "b.test" });
    await store.saveHost({ label: "c", address: "c.test" });
    // Order: [c, b, a]
    const c = store.orderedHosts()[0]!;

    await expect(store.stepHost(c.id, 1)).rejects.toThrow("disk full");
    expect(store.orderedHosts().map((h) => h.label)).toEqual(["c", "b", "a"]);

    // Two back-to-back steps move c down twice without losing the second step.
    const [first, second] = await Promise.all([store.stepHost(c.id, 1), store.stepHost(c.id, 1)]);
    expect(first).toEqual({ index: 1, total: 3 });
    expect(second).toEqual({ index: 2, total: 3 });
    expect(store.orderedHosts().map((h) => h.label)).toEqual(["b", "a", "c"]);
    // At the bottom boundary, stepping down is a no-op.
    expect(await store.stepHost(c.id, 1)).toBeUndefined();
  });

  it("does not overwrite a newer host move when an earlier load finishes after a slow alias probe", async () => {
    const client = fakeHosts();
    await client.saveHost({ label: "alpha", address: "alpha.test" });
    await client.saveHost({ label: "beta", address: "beta.test" });

    let releaseAliases: ((n: number) => void) | undefined;
    const store = new HostsStore({
      ...client,
      configAliases: () =>
        new Promise((resolve) => {
          releaseAliases = resolve;
        }),
    });

    const initialLoad = store.load();
    // Wait for list() to settle while configAliases() is still pending.
    await Promise.resolve();
    const alpha = (await client.list()).hosts.find((h) => h.label === "alpha")!;
    await store.moveHost(alpha.id, { kind: "afterLocal" });
    expect(store.orderedHosts().map((h) => h.label)).toEqual(["alpha", "beta"]);

    releaseAliases?.(5);
    await initialLoad;
    expect(store.orderedHosts().map((h) => h.label)).toEqual(["alpha", "beta"]);
    expect(store.getSnapshot().configAliases).toBe(5);
  });

  it("passes the displayed locale order as fallback when stepping an accented host with no saved order", async () => {
    const client = fakeHosts();
    const seenFallbacks: (readonly string[] | undefined)[] = [];
    const store = new HostsStore({
      ...client,
      list: async () => ({
        ...(await client.list()),
        // Simulate an unordered inventory from disk (e.g. imported hosts).
        order: [],
      }),
      moveHost: async (id, target, fallback) => {
        seenFallbacks.push(fallback);
        return client.moveHost(id, target, fallback);
      },
    });
    await client.saveHost({ label: "zeta", address: "zeta.test" });
    await client.saveHost({ label: "Ánh", address: "anh.test" });
    await client.saveHost({ label: "alpha", address: "alpha.test" });
    await store.load();

    // Displayed order uses Intl.Collator: alpha, Ánh, zeta.
    expect(store.orderedHosts().map((h) => h.label)).toEqual(["alpha", "Ánh", "zeta"]);
    const anh = store.orderedHosts().find((h) => h.label === "Ánh");
    if (!anh) throw new Error("missing Ánh host");

    const outcome = await store.stepHost(anh.id, 1);
    expect(outcome).toEqual({ index: 2, total: 3 });
    expect(store.orderedHosts().map((h) => h.label)).toEqual(["alpha", "zeta", "Ánh"]);
    expect(seenFallbacks[0]).toHaveLength(3);
  });

  it("sends stepUp direction through IPC and returns undefined when a peer already moved the host to first or deleted an anchor", async () => {
    const client = fakeHosts();
    await client.saveHost({ label: "D", address: "d.test" });
    await client.saveHost({ label: "C", address: "c.test" });
    await client.saveHost({ label: "B", address: "b.test" });
    await client.saveHost({ label: "A", address: "a.test" });

    const targets: unknown[] = [];
    const store = new HostsStore({
      ...client,
      moveHost: async (id, target, fallback) => {
        targets.push(target);
        return client.moveHost(id, target, fallback);
      },
    });
    await store.load();
    const [a, b, c, d] = store.orderedHosts();
    if (!a || !b || !c || !d) throw new Error("expected 4 hosts");
    expect([a.label, b.label, c.label, d.label]).toEqual(["A", "B", "C", "D"]);

    // Peer moves A to the end -> [B, C, D, A] behind stale sidebar [A, B, C, D].
    await client.moveHost(a.id, { kind: "after", id: d.id });
    const stepOutcome = await store.stepHost(b.id, -1);
    expect(targets).toEqual([{ kind: "stepUp" }]);
    expect(stepOutcome).toBeUndefined();
    expect(store.orderedHosts().map((h) => h.label)).toEqual(["B", "C", "D", "A"]);

    // Peer deletes C behind the sidebar snapshot; dragging A after C skips the move with undefined.
    await client.deleteHost(c.id);
    const dropOutcome = await store.moveHost(a.id, { kind: "after", id: c.id });
    expect(dropOutcome).toBeUndefined();
    expect(store.orderedHosts().map((h) => h.label)).toEqual(["B", "D", "A"]);
  });
});
