// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from "vitest";

import type { ProjectView, SessionInventoryView, SessionSpec } from "@/ipc/index.ts";

import {
  type RuntimeSessionState,
  buildSessionInfo,
  projectOriginLabel,
  statusText,
  survivalRows,
} from "./session-info.ts";

const DIRECT = { kind: "direct" } as const;

const homeProject: ProjectView = {
  id: "home",
  host: null,
  hostKnown: true,
  path: "/home/me",
  name: "Home",
  origin: { kind: "manual" },
  order: 0,
  home: true,
};

const herdrProject: ProjectView = {
  id: "p-herdr",
  host: "h1",
  hostKnown: true,
  path: "/srv/app",
  name: "app",
  origin: { kind: "herdr", space: "work" },
  order: 0,
  home: false,
};

const assignedProject: ProjectView = {
  id: "p-assigned",
  host: "h1",
  hostKnown: true,
  path: "/srv/jobs",
  name: "jobs",
  origin: { kind: "assignSession" },
  order: 1,
  home: false,
};

describe("survivalRows", () => {
  it("matches the spec 10 survival table for plain local terminals", () => {
    expect(survivalRows("plain-local")).toEqual([
      { event: "Network lost", outcome: "Unaffected" },
      { event: "Quit the app", outcome: "Process lost" },
      { event: "Runtime restart", outcome: "Not applicable" },
      { event: "Host reboot", outcome: "Process lost" },
    ]);
  });

  it("matches the spec 10 survival table for plain SSH sessions", () => {
    expect(survivalRows("plain-ssh")).toEqual([
      { event: "Network lost", outcome: "Connection lost; remote process unverified" },
      { event: "Quit the app", outcome: "Connection closed; remote process unverified" },
      { event: "Runtime restart", outcome: "Not applicable" },
      { event: "Host reboot", outcome: "Process lost" },
    ]);
  });

  it("matches the spec 10 survival table for tmux sessions", () => {
    expect(survivalRows("tmux")).toEqual([
      { event: "Network lost", outcome: "Keeps running" },
      { event: "Quit the app", outcome: "Keeps running" },
      { event: "Runtime restart", outcome: "Lost" },
      { event: "Host reboot", outcome: "Lost" },
    ]);
  });

  it("matches the spec 10 survival table for Herdr sessions", () => {
    expect(survivalRows("herdr")).toEqual([
      { event: "Network lost", outcome: "Keeps running" },
      { event: "Quit the app", outcome: "Keeps running" },
      { event: "Runtime restart", outcome: "Depends on the runtime, announced first" },
      { event: "Host reboot", outcome: "Lost; a new shell can open in the old folder" },
    ]);
  });
});

describe("projectOriginLabel", () => {
  it("formats every project origin from spec 5", () => {
    expect(projectOriginLabel({ kind: "manual" })).toBe("Added manually");
    expect(projectOriginLabel({ kind: "herdr", space: "s1" })).toBe("Discovered via Herdr");
    expect(projectOriginLabel({ kind: "assignSession" })).toBe("Created from Assign session");
  });
});

describe("statusText", () => {
  it("formats every terminal status cleanly", () => {
    expect(statusText({ kind: "starting" })).toBe("Starting");
    expect(statusText({ kind: "running" })).toBe("Running");
    expect(statusText({ kind: "exited", code: null })).toBe("Ended");
    expect(statusText({ kind: "exited", code: 2 })).toBe("Ended with code 2");
    expect(statusText({ kind: "cached", since: 1, link: undefined, error: undefined })).toBe(
      "Cached",
    );
    expect(statusText({ kind: "failed", message: "refused", code: undefined })).toBe(
      "Failed: refused",
    );
  });
});

const plainAgentInfo = (hostId: string | null) =>
  buildSessionInfo({
    tabName: "Codex",
    hostId,
    hostLabel: hostId ?? "This computer",
    project: homeProject,
    projectId: "home",
    panes: [
      {
        id: "p1",
        label: "Codex",
        spec: { kind: "plain-agent", label: "Codex", hostId, hostLabel: hostId ?? "This computer" },
        status: { kind: "running" },
      },
    ],
  });

describe("buildSessionInfo", () => {
  it("builds local terminal info with process lifecycle and unknown cwd", () => {
    const info = buildSessionInfo({
      tabName: "Terminal",
      hostId: null,
      hostLabel: "This computer",
      project: homeProject,
      projectId: "home",
      panes: [
        {
          id: "p1",
          label: "Terminal",
          spec: { kind: "local", project: "home" },
          status: { kind: "running" },
        },
      ],
    });
    expect(info.host).toBe("This computer");
    expect(info.project).toBe("Home (/home/me)");
    expect(info.projectOrigin).toBe("Added manually");
    expect(info.runtime).toBe("Plain local terminal");
    expect(info.runtimeVersion).toBeUndefined();
    expect(info.lifecycle).toBe("Ends with its process");
    expect(info.panes).toEqual([
      {
        id: "p1",
        number: 1,
        label: "Terminal",
        status: "Running",
        windowId: undefined,
        windowName: undefined,
        cwd: "Not reported",
      },
    ]);
    expect(info.survival).toEqual(survivalRows("plain-local"));
  });

  it("uses controller cwd for local panes when provided", () => {
    const info = buildSessionInfo({
      tabName: "Shell",
      hostId: null,
      hostLabel: "This computer",
      project: homeProject,
      projectId: "home",
      panes: [
        {
          id: "p1",
          label: "bash",
          spec: { kind: "local", project: "home" },
          status: { kind: "running" },
          cwd: "/home/me/work",
        },
      ],
    });
    expect(info.panes[0]?.cwd).toBe("/home/me/work");
  });

  it("builds plain SSH info with connection lifecycle and saved-host origin", () => {
    const sshSpec: SessionSpec = {
      kind: "host",
      hostId: "box",
      label: "me@box.test",
      target: { destination: { user: "me", host: "box.test", port: 22 }, route: DIRECT },
    };
    const info = buildSessionInfo({
      tabName: "me@box.test",
      hostId: null,
      hostLabel: "This computer",
      project: homeProject,
      projectId: "home",
      panes: [{ id: "p1", label: "me@box.test", spec: sshSpec, status: { kind: "running" } }],
    });
    expect(info.tabOrigin).toBe("SSH to me@box.test");
    expect(info.runtime).toBe("Plain SSH");
    expect(info.lifecycle).toBe("Ends with its connection");
    expect(info.survival).toEqual(survivalRows("plain-ssh"));
  });

  it("describes a plain agent as a plain PTY that keeps nothing on the host", () => {
    expect(plainAgentInfo(null)).toMatchObject({
      runtime: "Plain PTY",
      lifecycle: "Ends with its process",
      survival: survivalRows("plain-local"),
    });
    expect(plainAgentInfo("box")).toMatchObject({
      runtime: "Plain PTY over SSH",
      lifecycle: "Ends with its connection",
      survival: survivalRows("plain-ssh"),
    });
  });

  it("builds tmux info with version, key, windows, attach state and pane cwd", () => {
    const key = { instance: "tmux:4242:1700000000", runtimeId: "$0" };
    const runtime: RuntimeSessionState = {
      hostId: "h1",
      label: "web",
      key,
      witness: 100,
      path: "control",
      control: 1,
      windows: [
        { window: 1, pane: 10, name: "editor" },
        { window: 8, pane: 20, name: "shell" },
      ],
      total: 2,
      active: 1,
      shownWindows: [
        { window: 1, pane: "p1" },
        { window: 8, pane: "p2" },
      ],
      attachState: "Attached",
    };
    const inventory: SessionInventoryView = {
      scanning: false,
      scannedMs: 1_700_000_000_000,
      runtimes: [{ kind: "tmux", state: "running", version: "3.4", reason: null }],
      sessions: [
        {
          runtime: "tmux",
          instance: key.instance,
          id: "$0",
          witness: 100,
          name: "build",
          attached: 1,
          placement: { kind: "unassigned", reason: "Window 0 is outside every project" },
          space: null,
          metadataUnavailable: false,
          paneDirectories: [
            { id: "%10", startDir: "/srv/jobs", currentDir: "/srv/jobs/src" },
            { id: "%20", startDir: "/srv/jobs", currentDir: null },
          ],
          windows: [
            {
              index: 0,
              id: 0,
              name: "editor",
              panes: 1,
              startDir: "/srv/jobs",
              currentDir: "/srv/jobs/src",
            },
            { index: 1, id: 1, name: "shell", panes: 1, startDir: "/srv/jobs", currentDir: null },
          ],
        },
      ],
      skipped: 0,
      unassigned: 0,
      new: 0,
      failure: null,
      spaces: [],
    };
    const info = buildSessionInfo({
      tabName: "build",
      hostId: "h1",
      hostLabel: "web",
      project: assignedProject,
      projectId: assignedProject.id,
      focusedPaneId: "p2",
      runtime,
      inventory,
      panes: [
        {
          id: "p1",
          label: "web",
          spec: { kind: "runtime", hostId: "h1", label: "web", key, witness: 100 },
          status: { kind: "running" },
        },
        {
          id: "p2",
          label: "web",
          spec: {
            kind: "runtime",
            hostId: "h1",
            label: "web",
            key,
            witness: 100,
            control: 1,
            window: 8,
            pane: 20,
          },
          status: { kind: "running" },
        },
      ],
    });
    expect(info.host).toBe("web");
    expect(info.project).toBe("jobs (/srv/jobs)");
    expect(info.projectOrigin).toBe("Created from Assign session");
    expect(info.runtime).toBe("tmux");
    expect(info.runtimeVersion).toBe("3.4");
    expect(info.sessionId).toBe("$0");
    expect(info.sessionName).toBe("build");
    expect(info.runtimeInstance).toBe("tmux:4242:1700000000");
    expect(info.attachState).toBe("Attached");
    expect(info.windows).toEqual([
      { id: 1, name: "editor", active: false, cwd: "/srv/jobs/src" },
      { id: 8, name: "shell", active: true, cwd: undefined },
    ]);
    expect(info.panes[0]?.cwd).toBe("/srv/jobs/src");
    expect(info.panes[1]).toMatchObject({ cwd: "Not reported", startDir: "/srv/jobs" });
    expect(info.survival).toEqual(survivalRows("tmux"));
  });

  it("reports Unknown runtime version and Not reported cwd when absent", () => {
    const key = { instance: "herdr:core-9", runtimeId: "t7" };
    const inventory: SessionInventoryView = {
      scanning: false,
      scannedMs: 1_700_000_000_000,
      runtimes: [{ kind: "herdr", state: "running", version: null, reason: null }],
      sessions: [
        {
          runtime: "herdr",
          instance: key.instance,
          id: "t7",
          witness: 500,
          name: "agent",
          attached: 0,
          windows: [{ index: 0, id: 0, name: "main", panes: 1, startDir: null, currentDir: null }],
          placement: { kind: "unassigned", reason: "Window 0 is outside every project" },
          space: null,
          metadataUnavailable: false,
          paneDirectories: [],
        },
      ],
      skipped: 0,
      unassigned: 0,
      new: 0,
      failure: null,
      spaces: [],
    };
    const info = buildSessionInfo({
      tabName: "agent",
      hostId: "h1",
      hostLabel: "dev",
      project: herdrProject,
      projectId: herdrProject.id,
      inventory,
      runtime: {
        hostId: "h1",
        label: "dev",
        key,
        witness: 500,
        path: "pty",
        control: undefined,
        windows: [],
        total: 0,
        active: undefined,
        shownWindows: [],
        attachState: "Reattaching",
      },
      panes: [
        {
          id: "p1",
          label: "dev",
          spec: { kind: "runtime", hostId: "h1", label: "dev", key, witness: 500 },
          status: { kind: "starting" },
        },
      ],
    });
    expect(info.projectOrigin).toBe("Discovered via Herdr");
    expect(info.runtime).toBe("Herdr");
    expect(info.runtimeVersion).toBe("Unknown");
    expect(info.attachState).toBe("Reattaching");
    expect(info.windows).toEqual([{ id: 0, name: "main", active: false, cwd: undefined }]);
    expect(info.panes[0]?.cwd).toBe("Not reported");
    expect(info.survival).toEqual(survivalRows("herdr"));
  });

  it("uses the inventory window id, never its index, for a PTY-attached tmux session", () => {
    const key = { instance: "tmux:4242:1700000000", runtimeId: "$0" };
    const inventory: SessionInventoryView = {
      scanning: false,
      scannedMs: 1_700_000_000_000,
      runtimes: [{ kind: "tmux", state: "running", version: "3.4", reason: null }],
      sessions: [
        {
          runtime: "tmux",
          instance: key.instance,
          id: "$0",
          witness: 100,
          name: "build",
          attached: 1,
          windows: [
            {
              index: 0,
              id: 7,
              name: "editor",
              panes: 1,
              startDir: "/srv/jobs",
              currentDir: "/srv/jobs/src",
            },
            {
              index: 1,
              id: null,
              name: "ghost",
              panes: 1,
              startDir: "/srv/jobs",
              currentDir: null,
            },
          ],
          placement: { kind: "unassigned", reason: "Window 0 is outside every project" },
          space: null,
          metadataUnavailable: false,
          paneDirectories: [],
        },
      ],
      skipped: 0,
      unassigned: 0,
      new: 0,
      failure: null,
      spaces: [],
    };
    const info = buildSessionInfo({
      tabName: "build",
      hostId: "h1",
      hostLabel: "web",
      project: assignedProject,
      projectId: assignedProject.id,
      inventory,
      runtime: {
        hostId: "h1",
        label: "web",
        key,
        witness: 100,
        path: "pty",
        control: undefined,
        windows: [],
        total: 0,
        active: undefined,
        shownWindows: [],
        attachState: "Attached",
      },
      panes: [
        {
          id: "p1",
          label: "web",
          spec: {
            kind: "runtime",
            hostId: "h1",
            label: "web",
            key,
            witness: 100,
            window: 7,
          },
          status: { kind: "running" },
        },
      ],
    });
    expect(info.windows).toEqual([{ id: 7, name: "editor", active: false, cwd: "/srv/jobs/src" }]);
    expect(info.totalWindows).toBe(2);
    expect(info.panes[0]?.windowId).toBe(7);
    expect(info.panes[0]?.windowName).toBe("editor");
  });
});
