// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { afterEach, expect, it, vi } from "vitest";
import { render } from "vitest-browser-react";
import { Root } from "./Root.tsx";
import { AppShell } from "./shell.ts";
import type { HostLinkClient, LinkView, ProjectView, SessionInventoryView } from "@/ipc/index.ts";
import { fakeSessions } from "@/ipc/fake.ts";
import { connectionOf } from "@/features/hosts/host-status.ts";
import { connectingLink } from "@/features/hosts/test-support.ts";
import { fakeHostLinks } from "@/ipc/fake-host-links.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import { fakeProjects } from "@/ipc/fake-projects.ts";
import { fakeRecents } from "@/ipc/fake-recents.ts";
import { fakeVault } from "@/ipc/fake-vault.ts";
import { fakeWorkspace } from "@/ipc/fake-workspace.ts";
import { fakeRuntimeClient, fakeRuntimeControls } from "@/ipc/fake-runtime.ts";

let app: AppShell;
afterEach(() => app?.dispose());

function expectNoHerdrStart() {
  expect(fakeRuntimeControls.commands().filter((command) => command.startsWith("herdr"))).toEqual(
    [],
  );
}

async function restored(
  desktopListsSpace: boolean | null = false,
  links: HostLinkClient | null = fakeHostLinks,
) {
  fakeRuntimeControls.reset();
  const hosts = fakeHosts();
  const { id: host } = (await hosts.saveHost({ label: "Work", address: "work.test" })).hosts[0]!;
  const project: ProjectView = {
    id: "saved",
    host,
    hostKnown: true,
    name: "Reports",
    path: "/work",
    order: 0,
    home: false,
    origin: { kind: "herdr", space: "s1" },
  };
  const projects = fakeProjects();
  const other = { ...project, id: "other", name: "Other project" };
  vi.spyOn(projects, "list").mockResolvedValue([project, other]);
  const recents = fakeRecents({ projects: [project.id] });
  const instance = fakeRuntimeControls.instance(host);
  const session: SessionInventoryView["sessions"][number] = {
    runtime: "tmux",
    instance,
    id: "$0",
    witness: 123,
    name: "build",
    attached: 0,
    windows: [],
    paneDirectories: [],
    metadataUnavailable: false,
    space: null,
    placement: { kind: "project", projectId: project.id, confirmed: true },
  };
  let view: SessionInventoryView = {
    scanning: false,
    scannedMs: 10,
    runtimes: [
      { kind: "herdr", state: "running", version: null, reason: null },
      { kind: "tmux", state: "running", version: null, reason: null },
    ],
    sessions: [session],
    spaces: [],
    failure: null,
    skipped: 0,
    unassigned: 0,
    new: 0,
  };
  const scan = async (next: Partial<SessionInventoryView>) => {
    view = { ...view, scannedMs: (view.scannedMs ?? 0) + 1, ...next };
    await app.inventory!.scan(host);
  };
  const readHost = vi.fn<(host: string) => Promise<SessionInventoryView>>(async () => view);
  const herdrSpaceIds = vi.fn<(host: string) => Promise<string[] | null>>(async () =>
    desktopListsSpace === null ? null : desktopListsSpace ? ["s1"] : [],
  );
  app = new AppShell({
    ...(links ? { hostLinks: links } : {}),
    hosts,
    projects,
    recents,
    runtime: fakeRuntimeClient,
    sessions: fakeSessions,
    vault: fakeVault(),
    inventory: { get: async () => view, scan: readHost, herdrSpaceIds },
    storage: localStorage,
    root: document.documentElement,
    userAgent: "test",
    clipboard: undefined,
  });
  await app.projects.load();
  const store = fakeWorkspace();
  await store.save({
    activeTab: "kept",
    tabs: [
      {
        id: "kept",
        title: "Build",
        kind: "terminal",
        hostId: host,
        projectId: project.id,
        tree: {
          kind: "pane",
          launch: {
            kind: "session",
            hostId: host,
            instance,
            runtimeId: session.id,
            witness: session.witness,
            detached: true,
          },
        },
      },
    ],
  });
  await app.restoreWorkspace(store);
  await app.hosts.load();
  await app.inventory!.read(host);
  const screen = await render(<Root shell={app} />);
  return { project, other, recents, screen, session, scan, readHost, herdrSpaceIds };
}

it("checks only the restored project on a cold idle link and leaves an unreadable desktop unconfirmed", async () => {
  const { project, herdrSpaceIds, screen } = await restored(null);
  await vi.waitFor(() => expect(herdrSpaceIds).toHaveBeenCalledWith(project.host));
  expect(connectionOf(app.getState().hostLinks.get(project.host!))?.kind).toBe("connecting");
  expect(app.missingSpaceSessions(project)).toBeUndefined();
  await expect
    .element(screen.getByRole("region", { name: "Restore Reports" }))
    .not.toBeInTheDocument();
  expectNoHerdrStart();
});

it("waits for the initial status and then checks an idle restored host once", async () => {
  const listeners = new Set<(link: LinkView) => void>();
  const links: HostLinkClient = {
    ...fakeHostLinks,
    subscribe(_id, status) {
      listeners.add(status);
      return () => {
        listeners.delete(status);
      };
    },
  };
  const { project, screen, readHost, herdrSpaceIds } = await restored(false, links);
  expect(app.getState().hostLinks.has(project.host!)).toBe(false);
  expect(readHost).not.toHaveBeenCalled();
  expect(herdrSpaceIds).not.toHaveBeenCalled();
  for (const status of listeners) status(connectingLink());
  await expect.element(screen.getByRole("region", { name: "Restore Reports" })).toBeVisible();
  expect(readHost).toHaveBeenCalledTimes(1);
  expect(herdrSpaceIds).toHaveBeenCalledTimes(1);
});

it("checks a cold restored project when no link client was supplied", async () => {
  const { screen, readHost, herdrSpaceIds } = await restored(false, null);
  await expect.element(screen.getByRole("region", { name: "Restore Reports" })).toBeVisible();
  expect(readHost).toHaveBeenCalledTimes(1);
  expect(herdrSpaceIds).toHaveBeenCalledTimes(1);
});

it("keeps a mod-only space when it exists in the desktop but has no labelled terminals", async () => {
  const { project, herdrSpaceIds, screen } = await restored(true);
  await vi.waitFor(() => expect(herdrSpaceIds).toHaveBeenCalledWith(project.host));
  expect(app.missingSpaceSessions(project)).toBeUndefined();
  await expect
    .element(screen.getByRole("region", { name: "Restore Reports" }))
    .not.toBeInTheDocument();
});

it("keeps recovery out of another project's work area and restores it on return", async () => {
  const { project, other, screen } = await restored();
  const banner = screen.getByRole("region", { name: "Restore Reports" });
  await expect.element(banner).toBeVisible();
  app.selectProject(other);
  await expect.element(banner).not.toBeInTheDocument();
  app.selectProject(project);
  await expect.element(banner).toBeVisible();
});

it("offers only saved tmux sessions whose host, instance, id and witness still match", async () => {
  const { project, session, scan, screen } = await restored();
  const open = vi.spyOn(app, "attachRuntimeSession");
  const button = screen.getByRole("button", { name: "Reopen tmux tabs (1)" });
  await expect.element(button).toBeEnabled();
  await scan({
    sessions: [
      { ...session, witness: 124 },
      { ...session, instance: "tmux:99:99" },
      { ...session, id: "$7" },
    ],
  });
  await vi.waitFor(() => expect(app.missingSpaceSessions(project)).toEqual([]));
  await expect.element(button).not.toBeInTheDocument();
  await scan({ sessions: [session] });
  await button.click();
  expectNoHerdrStart();
  expect(open).toHaveBeenCalledExactlyOnceWith(
    project.host,
    { instance: session.instance, runtimeId: session.id },
    123,
    { host: project.host, project: project.id, kind: "terminal" },
  );
});

it("does not announce a missing space from a partial listing or when its sessions belong to a saved project", async () => {
  const { project, session, scan, screen } = await restored();
  const banner = screen.getByRole("region", { name: "Restore Reports" });
  await expect.element(banner).toBeVisible();
  await scan({ sessions: [{ ...session, runtime: "herdr", space: "s1" }] });
  await expect.element(banner).not.toBeInTheDocument();
  await scan({ sessions: [], skipped: 1 });
  expect(app.missingSpaceSessions(project)).toBeUndefined();
  await scan({
    skipped: 0,
    failure: { message: "unavailable", atMs: 12 },
  });
  expect(app.missingSpaceSessions(project)).toBeUndefined();
});

it("can remove the project from recent without removing its saved tabs or project", async () => {
  const { project, recents, screen } = await restored();
  const tabs = app.workspace.getSnapshot().tabs;
  await screen.getByRole("button", { name: "Remove from recent" }).click();
  expectNoHerdrStart();
  await vi.waitFor(async () => expect(await recents.projects()).not.toContain(project.id));
  expect(app.workspace.getSnapshot().tabs).toEqual(tabs);
  expect(app.projects.getSnapshot().projects).toContainEqual(project);
  await expect
    .element(screen.getByRole("region", { name: "Restore Reports" }))
    .not.toBeInTheDocument();
});

it.each(["Dismiss", "Open with fresh terminals"])(
  "%s affects only recovery for the selected project",
  async (action) => {
    const { project, screen, recents } = await restored();
    const before = app.workspace.getSnapshot().tabs.length;
    await screen.getByRole("button", { name: action }).click();
    expectNoHerdrStart();
    expect(app.workspace.getSnapshot().tabs).toHaveLength(before + (action === "Dismiss" ? 0 : 1));
    expect(app.workspace.activeTab?.project).toBe(project.id);
    expect(await recents.projects()).toContain(project.id);
    await expect
      .element(screen.getByRole("region", { name: "Restore Reports" }))
      .not.toBeInTheDocument();
  },
);
