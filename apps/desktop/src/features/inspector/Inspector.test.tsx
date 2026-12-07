// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import "@/app/styles.css";
import { Root } from "@/app/Root.tsx";
import { Frame } from "@/app/Frame.tsx";
import { SessionCommandError } from "@/ipc/sessions.ts";
import { afterEach, expect, it, vi } from "vitest";
import { render } from "vitest-browser-react";
import { userEvent } from "vitest/browser";
import { AppShell } from "@/app/shell.ts";
import { fakeSessions } from "@/ipc/fake.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import { fakeVault } from "@/ipc/fake-vault.ts";
import { fakeForwards } from "@/ipc/fake-forwards.ts";
import { FakeGitClient } from "@/ipc/fake-git.ts";
import { FakeProjectFilesClient } from "@/ipc/fake-project-files.ts";
import type { ProjectView } from "@/ipc/projects.ts";
import type { InspectorClient, BranchSnapshot } from "@/ipc/inspector.ts";
import { EditorPane } from "@/features/editor/EditorPane.tsx";
import { EditorStore } from "@/features/editor/editor-store.ts";
import { InspectorStore } from "./inspector-store.ts";
import { GitDiffTab } from "./GitDiffTab.tsx";
import { Inspector } from "./Inspector.tsx";
import { PaneTree } from "@/features/workspace/PaneTree.tsx";

const branches = (paths: readonly string[] = []): BranchSnapshot => ({
  paths: [...paths],
  maxCount: 512,
  maxPathBytes: 4096,
  maxPathsBytes: 16000,
});

const project: ProjectView = {
  id: "p",
  host: null,
  hostKnown: true,
  path: "/work",
  name: "Work",
  origin: { kind: "manual" },
  order: 0,
  home: false,
};
const shells: AppShell[] = [];
afterEach(() => {
  for (const shell of shells.splice(0)) shell.dispose();
});
async function fixture() {
  const files = new FakeProjectFilesClient();
  await files.create("p", "src", "dir");
  await files.create("p", "src/a.txt", "file");
  await files.write("p", "src/a.txt", "hello read-only preview\n");
  await files.create("p", ".hidden", "file");
  await files.create("p", "README", "file");
  const client: InspectorClient = {
    context: async () => "test",
    list: vi.fn<InspectorClient["list"]>((p, path) => files.list(p, path)),
    read: vi.fn<InspectorClient["read"]>((p, path) => files.read(p, path)),
    mutate: (p, scope, action) => files.mutate(p, scope, action),
    readRange: (p, path, offset, length) => files.readRange(p, path, offset, length),
    write: vi.fn<InspectorClient["write"]>((p, _scope, path, text, options) =>
      files.save(p, path, text, options.expected),
    ),
    status: vi.fn<InspectorClient["status"]>(async () => ({
      branch: "main",
      skipped: 0,
      changes: [
        { path: "src/a.txt", status: " M" },
        { path: "src/b", status: "??" },
        { path: "src/c", status: "??" },
      ],
    })),
    diff: vi.fn<InspectorClient["diff"]>(async () => new TextEncoder().encode("-before\n+after\n")),
    branches: vi.fn<InspectorClient["branches"]>(async () => branches()),
    saveBranches: vi.fn<InspectorClient["saveBranches"]>(async () => {}),
    linkTarget: async (_project, path) => ({ path, directory: false }),
    reveal: vi.fn<InspectorClient["reveal"]>(async () => {}),
  };
  const shell = new AppShell({
    sessions: fakeSessions,
    hosts: fakeHosts(),
    vault: fakeVault(),
    forwards: fakeForwards((_host, rule) => rule),
    userAgent: "test",
    storage: localStorage,
    root: document.documentElement,
    clipboard: undefined,
  });
  shells.push(shell);
  const git = new FakeGitClient();
  const rawStatus = vi.mocked(client.status).getMockImplementation()!;
  const gitStatus = vi.spyOn(git, "status").mockImplementation(async () => {
    const raw = await rawStatus("p");
    return {
      repoRoot: "/work",
      branch: { name: raw.branch, oid: null, upstream: null, ahead: 0, behind: 0, detached: false },
      stale: false,
      truncated: false,
      entries: raw.changes.map((c) => ({
        path: c.path,
        origPath: null,
        staged: false,
        exactPath: true,
        state: c.status === "??" ? "untracked" : "modified",
      })),
    };
  });
  const store = new InspectorStore(client, git);
  return { files, client, git, gitStatus, shell, store };
}
const listed = (rawName: string, kind: "dir" | "file") => ({
  rawName,
  name: rawName,
  kind,
  size: 0,
  modified: null,
  mode: null,
  uid: null,
  gid: null,
  owner: null,
  group: null,
  sizeClass: null,
});
const row = (path: string) =>
  document.querySelector<HTMLElement>(`[data-file-path="${CSS.escape(path)}"]`)!;

it("does not list after a delayed branch response arrives while hidden", async () => {
  const f = await fixture();
  let resolve!: (snapshot: BranchSnapshot) => void;
  vi.mocked(f.client.branches).mockReturnValue(
    new Promise((r) => {
      resolve = r;
    }),
  );
  const view = await render(<Inspector {...f} project={project} visible />);
  await view.rerender(<Inspector {...f} project={project} visible={false} />);
  resolve(branches(["src"]));
  await new Promise((r) => setTimeout(r, 20));
  expect(f.client.list).not.toHaveBeenCalled();
});

it("keeps branches for unrelated metadata edits and invalidates a changed inherited account", async () => {
  const f = await fixture();
  await f.shell.hosts.load();
  await f.shell.hosts.saveGroup({ id: "A", name: "A", settings: { identity: "identity-a" } });
  await f.shell.hosts.saveGroup({ id: "B", name: "B", settings: { identity: "identity-b" } });
  await f.shell.hosts.saveHost({ id: "saved", label: "saved", address: "same.test", group: "A" });
  const account = () => f.shell.hosts.getSnapshot().view.hosts.find((h) => h.id === "saved")?.group;
  Object.assign(f.client, { context: async () => account() });
  const remote = { ...project, host: "saved" };
  const view = await render(
    <div style={{ height: 500, width: 340 }}>
      <Inspector {...f} project={remote} visible />
    </div>,
  );
  await vi.waitFor(() => expect(row("src")).not.toBeNull());
  await userEvent.click(row("src"));
  await vi.waitFor(() => expect(row("src").getAttribute("aria-expanded")).toBe("true"));
  await f.shell.hosts.saveGroup({
    id: "unrelated",
    name: "Unrelated",
    settings: { identity: "unrelated-id" },
  });
  await vi.waitFor(() => expect(row("src").getAttribute("aria-expanded")).toBe("true"));
  const before = vi.mocked(f.client.list).mock.calls.length;
  await f.shell.hosts.saveHost({ id: "saved", label: "saved", address: "same.test", group: "B" });
  await vi.waitFor(() =>
    expect(vi.mocked(f.client.list).mock.calls.length).toBeGreaterThan(before),
  );
  expect(row("src").getAttribute("aria-expanded")).toBe("false");
  await view.unmount();
});

it("keeps keyboard re-entry after filtering the last row out of a scrolled virtual tree", async () => {
  const f = await fixture();
  await Promise.all(
    Array.from({ length: 620 }, (_, i) =>
      f.files.create("p", `f${String(i).padStart(4, "0")}`, "file"),
    ),
  );
  const view = await render(
    <div style={{ height: 400, width: 340 }}>
      <Inspector {...f} project={project} visible />
    </div>,
  );
  await vi.waitFor(() => expect(row("src")).not.toBeNull());
  row("src").focus();
  await userEvent.keyboard("{End}");
  await vi.waitFor(() => expect(document.activeElement).toBe(row("README")));
  await view.getByRole("textbox", { name: "Filter listed files" }).fill("f");
  expect(document.querySelectorAll('[role="treeitem"][tabindex="0"]').length).toBe(1);
  await userEvent.keyboard("{Tab}{Tab}{Tab}");
  expect(document.querySelector('[role="tree"]')?.contains(document.activeElement)).toBe(true);
  const before = document.activeElement?.getAttribute("data-file-path");
  await userEvent.keyboard("{ArrowDown}");
  expect(document.activeElement?.getAttribute("role")).toBe("treeitem");
  expect(document.activeElement?.getAttribute("data-file-path")).not.toBe(before);
});

it("does no hidden Inspector I/O and uses keyboard, filter Escape, menus and real read-only preview", async () => {
  const f = await fixture();
  const view = await render(
    <div style={{ height: 600, width: 340 }}>
      <Inspector {...f} project={project} visible={false} />
    </div>,
  );
  expect(f.client.list).not.toHaveBeenCalled();
  expect(f.client.status).not.toHaveBeenCalled();
  await view.rerender(
    <div style={{ height: 600, width: 340 }}>
      <Inspector {...f} project={project} visible />
    </div>,
  );
  await vi.waitFor(() => expect(row("src")).not.toBeNull());
  expect(row(".hidden")).toBeNull();
  await expect.element(view.getByRole("tab", { name: "Changes" })).toBeEnabled();
  row("src").focus();
  await userEvent.keyboard("{ArrowRight}");
  await vi.waitFor(() => expect(row("src").getAttribute("aria-expanded")).toBe("true"));
  await userEvent.keyboard("{ArrowRight}");
  expect(document.activeElement).toBe(row("src/a.txt"));
  await userEvent.keyboard("{ArrowUp}{ArrowDown}");
  expect(document.activeElement).toBe(row("src/a.txt"));
  await userEvent.keyboard("{Enter}");
  await vi.waitFor(() =>
    expect(
      document.querySelector<HTMLTextAreaElement>('textarea[aria-label="Read-only file contents"]')
        ?.value,
    ).toContain("hello read-only preview"),
  );
  await view.getByRole("button", { name: "Close preview" }).click();
  row("src/a.txt").focus();
  await userEvent.keyboard("{ArrowLeft}");
  expect(document.activeElement).toBe(row("src"));
  await userEvent.keyboard("{ArrowLeft}");
  expect(row("src").getAttribute("aria-expanded")).toBe("false");
  const filter = view.getByRole("textbox", { name: "Filter listed files" });
  await filter.fill("a.txt");
  await expect.element(view.getByRole("treeitem", { name: /a.txt/ })).toBeVisible();
  expect(f.client.list).toHaveBeenCalledTimes(2);
  await userEvent.keyboard("{Escape}");
  await expect.element(filter).toHaveValue("");
  row("src").focus();
  await userEvent.keyboard("{ArrowRight}");
  await vi.waitFor(() => expect(row("src/a.txt")).not.toBeNull());
  row("src/a.txt").focus();
  await userEvent.keyboard("{Shift>}{F10}{/Shift}");
  await expect.element(view.getByRole("menu", { name: "Actions for a.txt" })).toBeVisible();
  expect(document.querySelector('[role="menu"]')?.textContent).not.toContain("Delete");
  await view.getByRole("menuitem", { name: "Open", exact: true }).click();
  await vi.waitFor(() =>
    expect(
      document.querySelector<HTMLTextAreaElement>('textarea[aria-label="Read-only file contents"]')
        ?.value,
    ).toContain("hello read-only preview"),
  );
  expect(f.client.read).toHaveBeenCalledWith("p", "src/a.txt", {
    host: null,
    root: "/work",
    context: "test",
  });
  expect(f.client.status).not.toHaveBeenCalled();
  await view.getByRole("button", { name: "Close preview" }).click();
  row("README").focus();
  await userEvent.keyboard("{Shift>}{F10}{/Shift}");
  await view.getByRole("menuitem", { name: "Reveal in file manager", exact: true }).click();
  await vi.waitFor(() => expect(f.client.reveal).toHaveBeenCalledWith("p", "README"));
  await view.getByRole("button", { name: "Refresh", exact: true }).click();
  await vi.waitFor(() => expect(row("src").textContent).toContain("src"));
  await view.getByRole("button", { name: "Collapse all" }).click();
  await expect.element(view.getByLabelText("3 changed files inside")).toBeVisible();
});

it("virtualizes more than 500 rows and End mounts and focuses the true last entry", async () => {
  const f = await fixture();
  await Promise.all(
    Array.from({ length: 620 }, (_, i) =>
      f.files.create("p", `f${String(i).padStart(4, "0")}`, "file"),
    ),
  );
  const view = await render(
    <div style={{ height: 400, width: 340 }}>
      <Inspector {...f} project={project} visible />
    </div>,
  );
  await vi.waitFor(() => expect(row("src")).not.toBeNull());
  expect(document.querySelectorAll('[role="treeitem"]').length).toBeLessThan(100);
  row("src").focus();
  await userEvent.keyboard("{End}");
  await vi.waitFor(() => expect(document.activeElement).toBe(row("README")));
  expect(document.querySelectorAll('[role="treeitem"]').length).toBeLessThan(100);
  await userEvent.keyboard("{Home}");
  await vi.waitFor(() => expect(document.activeElement).toBe(row("src")));
  await view.unmount();
});

it("disables remote OS Reveal and starts a new project with Files, not previous Changes", async () => {
  const f = await fixture();
  const remote = { ...project, host: "saved" };
  const view = await render(
    <div style={{ height: 600, width: 340 }}>
      <Inspector {...f} project={remote} visible />
    </div>,
  );
  await vi.waitFor(() => expect(row("README")).not.toBeNull());
  row("README").focus();
  await userEvent.keyboard("{Shift>}{F10}{/Shift}");
  await expect
    .element(view.getByRole("menuitem", { name: /Reveal in file manager/ }))
    .toHaveAttribute("aria-disabled", "true");
  expect(document.querySelector('[role="menu"]')?.textContent).toContain(
    "Reveal works on This computer only",
  );
  await userEvent.keyboard("{Escape}");
  await view.getByRole("button", { name: "Refresh", exact: true }).click();
  await vi.waitFor(() => expect(f.client.status).toHaveBeenCalledOnce());
  await view.getByRole("tab", { name: "Changes" }).click();
  await view.rerender(
    <div style={{ height: 600, width: 340 }}>
      <Inspector {...f} project={{ ...project, id: "other" }} visible />
    </div>,
  );
  await expect
    .element(view.getByRole("tab", { name: "Files", exact: true }))
    .toHaveAttribute("aria-selected", "true");
});

it("shows denied Retry closed and reconnects an offline listing only on explicit action", async () => {
  const f = await fixture();
  const remote = { ...project, host: "saved" };
  vi.mocked(f.client.list).mockRejectedValueOnce(
    new SessionCommandError({
      code: "connect_failed",
      message: "File listing needs a connection.",
    }),
  );
  const connect = vi.spyOn(f.shell.projects, "connect").mockResolvedValue(undefined);
  const view = await render(
    <div style={{ height: 600, width: 340 }}>
      <Inspector {...f} project={remote} visible />
    </div>,
  );
  await expect.element(view.getByRole("button", { name: "Reconnect" })).toBeVisible();
  expect(connect).not.toHaveBeenCalled();
  await view.getByRole("button", { name: "Reconnect" }).click();
  await vi.waitFor(() => expect(row("src")).not.toBeNull());
  expect(connect).toHaveBeenCalledWith("saved", expect.any(Function));
  vi.mocked(f.client.list).mockRejectedValueOnce(
    new SessionCommandError({ code: "not_allowed", message: "saved: permission denied" }),
  );
  await userEvent.click(row("src"));
  await expect.element(view.getByRole("button", { name: "Retry" })).toBeVisible();
  expect(row("src").getAttribute("aria-expanded")).toBe("false");
  await view.getByRole("button", { name: "Retry" }).click();
  await vi.waitFor(() => expect(row("src").getAttribute("aria-expanded")).toBe("true"));
  expect(f.client.status).not.toHaveBeenCalled();
});

function Framed({
  f,
  height = 600,
  selectedProject = project,
}: {
  f: Awaited<ReturnType<typeof fixture>>;
  height?: number;
  selectedProject?: ProjectView;
}) {
  return (
    <div style={{ width: 800, height }}>
      <Frame
        sidebar={<div>Hosts</div>}
        rail={<div>Hosts</div>}
        inspector={<Inspector {...f} project={selectedProject} visible />}
        status={{ kind: "local" }}
        sidebarLayout={{ form: "tree", width: 256 }}
        onSidebarLayoutChange={() => {}}
        menu={[]}
        onSearch={() => {}}
        navSheet={false}
        onNavSheetChange={() => {}}
      >
        Terminal remains mounted
      </Frame>
    </div>
  );
}

it("keeps medium Inspector sheet open for filter Escape and closes it only once filter is empty", async () => {
  const f = await fixture();
  const view = await render(<Framed f={f} />);
  await vi.waitFor(() =>
    expect(document.querySelector("[data-frame-mode]")?.getAttribute("data-frame-mode")).toBe(
      "medium",
    ),
  );
  expect(f.client.list).not.toHaveBeenCalled();
  await view.getByRole("button", { name: "Show Inspector" }).click();
  const filter = view.getByRole("textbox", { name: "Filter listed files" });
  await filter.fill("README");
  await userEvent.keyboard("{Escape}");
  await expect.element(filter).toHaveValue("");
  await expect.element(view.getByRole("dialog", { name: "Inspector", exact: true })).toBeVisible();
  await userEvent.keyboard("{Escape}");
  await expect
    .element(view.getByRole("dialog", { name: "Inspector", exact: true }))
    .not.toBeInTheDocument();
});

it("opens verified directory-link targets without alias recursion and shows inaccessible entries", async () => {
  const f = await fixture();
  const original = vi.mocked(f.client.list).getMockImplementation();
  if (!original) throw new Error("missing fixture listing");
  vi.mocked(f.client.list).mockImplementation(async (p, path) => {
    const listing = await original(p, path);
    return path
      ? listing
      : {
          ...listing,
          entries: [
            ...listing.entries,
            { ...listing.entries[0]!, rawName: "alias", name: "alias", kind: "link" },
            { ...listing.entries[0]!, rawName: "denied", name: "denied", kind: "noAccess" },
          ],
        };
  });
  f.client.linkTarget = async () => ({ path: "src", directory: true });
  const view = await render(
    <div style={{ width: 340, height: 600 }}>
      <Inspector {...f} project={project} visible />
    </div>,
  );
  await vi.waitFor(() => expect(row("alias")).not.toBeNull());
  expect(row("alias").hasAttribute("aria-expanded")).toBe(false);
  await userEvent.click(row("alias"));
  await vi.waitFor(() => expect(row("src").getAttribute("aria-expanded")).toBe("true"));
  expect(row("src/a.txt")).not.toBeNull();
  expect(row("denied").querySelector('[aria-label="Permission denied"]')).not.toBeNull();
  expect(vi.mocked(f.client.list).mock.calls.filter(([, p]) => p === "alias")).toHaveLength(0);
  await view.unmount();
});

it("shows the saved editor file in Changes after its contents change on disk", async () => {
  const f = await fixture();
  const editor = new EditorStore();
  const path = "src/a.txt";
  const baseline = await f.git.status(project.id, "manual");
  const entry = baseline.entries.find((file) => file.path === path)!;
  f.gitStatus.mockImplementation(async () => {
    const file = await f.files.read(project.id, path);
    const changed =
      file.kind === "text" && new TextDecoder().decode(file.bytes).includes("saved edit");
    return { ...baseline, entries: changed ? [entry] : [] };
  });
  const view = await render(
    <>
      <div style={{ position: "relative", width: 640, height: 300 }}>
        <EditorPane store={editor} projectId={project.id} shell={f.shell} />
      </div>
      <Inspector {...f} project={project} visible editor={editor} />
    </>,
  );
  editor.open({
    projectId: project.id,
    projectName: project.name,
    host: "This computer",
    hostId: null,
    scope: { host: null, root: project.path, context: "test" },
    files: f.client,
    path,
  });
  const content = view.getByRole("textbox", { name: "Edit " + path });
  await expect.element(content).toBeVisible();
  await view.getByRole("tab", { name: "Changes", exact: true }).click();
  await expect.element(view.getByText("Working tree clean")).toBeVisible();
  await content.click();
  await userEvent.keyboard("saved edit");
  await vi.waitFor(() => expect(editor.getSnapshot().docs.get(project.id)?.dirty).toBe(true));
  expect(await editor.save(project.id)).toBe(true);
  await expect.element(view.getByTitle(path, { exact: true })).toBeVisible();
});

it("refreshes only the owning project's Changes list when a pane command ends", async () => {
  const f = await fixture();
  f.gitStatus.mockRestore();
  const { workspace } = f.shell;
  const openPane = (id: string) => {
    workspace.newTab({ host: null, project: id, kind: "terminal" }, { kind: "local", project: id });
    return workspace.activeTab!;
  };
  const first = openPane(project.id);
  const second = openPane("other");
  const owner = workspace.terminal(first.focused)!;
  const other = workspace.terminal(second.focused)!;
  const view = await render(
    <>
      {[first, second].map((tab) => (
        <section key={tab.id} aria-label={tab.project}>
          <PaneTree workspace={workspace} tab={tab} broadcast={f.shell.broadcast} />
          <Inspector {...f} project={{ ...project, id: tab.project }} visible />
        </section>
      ))}
    </>,
  );
  await vi.waitFor(() => {
    expect(owner.getStatus().kind).toBe("running");
    expect(other.getStatus().kind).toBe("running");
  });
  const left = view.getByRole("region", { name: project.id, exact: true });
  const right = view.getByRole("region", { name: "other", exact: true });
  const staged = { name: "Unstage new notes.txt", exact: true };
  const unstaged = { name: "Stage new notes.txt", exact: true };
  await left.getByRole("tab", { name: "Changes", exact: true }).click();
  await right.getByRole("tab", { name: "Changes", exact: true }).click();
  await expect.element(left.getByRole("checkbox", unstaged)).toBeVisible();
  await expect.element(right.getByRole("checkbox", unstaged)).toBeVisible();
  await f.git.stage(project.id, ["new notes.txt"]);
  await f.git.stage("other", ["new notes.txt"]);
  // FakeShell's fail command emits the shell integration completion marker.
  other.type("fail other\r");
  await expect.element(right.getByRole("checkbox", staged)).toBeChecked();
  await expect.element(left.getByRole("checkbox", unstaged)).not.toBeChecked();
  owner.type("fail owner\r");
  await expect.element(left.getByRole("checkbox", staged)).toBeChecked();
});

it("opens Changes without a Files refresh and supports explicit refresh and Reveal in tree", async () => {
  const f = await fixture();
  const view = await render(
    <div style={{ height: 600, width: 340 }}>
      <Inspector {...f} project={project} visible />
    </div>,
  );
  await vi.waitFor(() => expect(row("src")).not.toBeNull());
  await view.getByRole("tab", { name: "Changes" }).click();
  await view.getByRole("button", { name: "Refresh" }).click();
  await vi.waitFor(() => expect(f.gitStatus).toHaveBeenCalledTimes(3));
  await view.getByRole("button", { name: "Reveal in tree" }).first().click();
  await vi.waitFor(() => expect(f.client.list).toHaveBeenCalledWith("p", "src"));
  await expect
    .element(view.getByRole("tab", { name: "Files", exact: true }))
    .toHaveAttribute("aria-selected", "true");
  await vi.waitFor(() => expect(row("src/a.txt")).not.toBeNull());
});

it("keeps Files selected and Changes disabled with its reason for a plain folder", async () => {
  const f = await fixture();
  const reason = "No Git repository could be verified for this folder. Files are still available.";
  vi.mocked(f.client.status).mockRejectedValue(new Error(reason));
  f.gitStatus.mockRejectedValue(new Error(reason));
  const view = await render(
    <div style={{ height: 600, width: 340 }}>
      <Inspector {...f} project={project} visible />
    </div>,
  );
  await vi.waitFor(() => expect(row("src")).not.toBeNull());
  await expect
    .element(view.getByRole("tab", { name: "Files", exact: true }))
    .toHaveAttribute("aria-selected", "true");
  await expect
    .element(view.getByRole("tab", { name: "Changes" }))
    .toHaveAttribute("aria-disabled", "true");
  await expect.element(view.getByText(reason)).toBeVisible();
});

it("rechecks repository availability on reactivation and ignores a late failure", async () => {
  const f = await fixture();
  let fail!: (e: Error) => void;
  f.gitStatus.mockReturnValueOnce(
    new Promise((_, reject) => {
      fail = reject;
    }),
  );
  const view = await render(<Inspector {...f} project={project} visible />);
  await vi.waitFor(() => expect(f.gitStatus).toHaveBeenCalledOnce());
  await view.rerender(<Inspector {...f} project={project} visible={false} />);
  await view.rerender(<Inspector {...f} project={project} visible />);
  const changes = view.getByRole("tab", { name: "Changes" });
  await expect.element(changes).toBeEnabled();
  fail(new Error("Old connection failed"));
  await changes.click();
  await expect.element(view.getByRole("region", { name: "Git changes" })).toBeVisible();
  expect(f.gitStatus).toHaveBeenCalledTimes(3);
});

it("retries a temporary repository check failure from Files", async () => {
  const f = await fixture();
  f.gitStatus.mockRejectedValueOnce(new Error("Temporarily offline"));
  const view = await render(<Inspector {...f} project={project} visible />);
  const changes = view.getByRole("tab", { name: "Changes" });
  await expect.element(changes).toHaveAttribute("title", "Temporarily offline");
  await expect.element(changes).toBeDisabled();
  await view.getByRole("button", { name: "Refresh", exact: true }).click();
  await expect.element(changes).toBeEnabled();
  view.getByRole("tab", { name: "Files" }).element().focus();
  await userEvent.keyboard("{ArrowRight}");
  await expect.element(changes).toHaveAttribute("aria-selected", "true");
});

it("tells the user when a filter only checked the first listed names", async () => {
  const f = await fixture();
  const dirs = ["big0", "big1", "big2", "big3", "needle-big4"];
  vi.mocked(f.client.branches).mockResolvedValue(branches(dirs));
  vi.mocked(f.client.list).mockImplementation(async (_p, path) => ({
    path,
    entries:
      path === ""
        ? dirs.map((name) => listed(name, "dir"))
        : Array.from({ length: 5000 }, (_, i) => listed(`needle-${path}-${i}.txt`, "file")),
  }));
  const view = await render(
    <div style={{ height: 600, width: 340 }}>
      <Inspector {...f} project={project} visible />
    </div>,
  );
  await vi.waitFor(() => expect(f.client.list).toHaveBeenCalledTimes(6));
  await vi.waitFor(() => expect(view.getByRole("tree").elements()).toHaveLength(1));
  const filter = view.getByRole("textbox", { name: "Filter listed files" });
  await filter.fill("needle-big");
  await expect
    .element(view.getByRole("status").filter({ hasText: "Filter checked the first 20,000" }))
    .toBeVisible();
  row("big0").focus();
  await userEvent.keyboard("{End}");
  await vi.waitFor(() => expect(row("needle-big4")?.getAttribute("aria-expanded")).toBe("true"));
  expect(row("needle-big4")?.textContent).not.toContain("No listed children match");
  await filter.fill("needle-needle-big4-1234");
  await vi.waitFor(() => expect(row("needle-big4/needle-needle-big4-1234.txt")).not.toBeNull());
  expect(document.body.textContent).not.toContain("Filter checked the first");
});

it("Reveal in tree keeps dotfiles hidden unless the target is hidden", async () => {
  const f = await fixture();
  const view = await render(
    <div style={{ height: 600, width: 340 }}>
      <Inspector {...f} project={project} visible />
    </div>,
  );
  await vi.waitFor(() => expect(row("src")).not.toBeNull());
  expect(row(".hidden")).toBeNull();
  await view.getByRole("button", { name: "Refresh", exact: true }).click();
  await vi.waitFor(() => expect(f.client.status).toHaveBeenCalledOnce());
  await view.getByRole("tab", { name: "Changes" }).click();
  await view.getByRole("button", { name: "Reveal in tree" }).first().click();
  await vi.waitFor(() => expect(row("src/a.txt")).not.toBeNull());
  expect(row(".hidden")).toBeNull();
  await vi.waitFor(() => expect(document.activeElement).toBe(row("src/a.txt")));
  await view.unmount();
});

it("Collapse all cancels a directory link while target resolution is pending", async () => {
  const f = await fixture();
  const original = vi.mocked(f.client.list).getMockImplementation()!;
  vi.mocked(f.client.list).mockImplementation(async (p, path) => {
    const listing = await original(p, path);
    return path
      ? listing
      : {
          ...listing,
          entries: [...listing.entries, { ...listed("alias", "file"), kind: "link" as const }],
        };
  });
  let resolve!: (target: { path: string; directory: boolean }) => void;
  f.client.linkTarget = vi.fn<InspectorClient["linkTarget"]>(
    () =>
      new Promise<{ path: string; directory: boolean }>((r) => {
        resolve = r;
      }),
  );
  const view = await render(
    <div style={{ width: 340, height: 400 }}>
      <Inspector {...f} project={project} visible />
    </div>,
  );
  await vi.waitFor(() => expect(row("alias")).not.toBeNull());
  await userEvent.click(row("alias"));
  await vi.waitFor(() => expect(f.client.linkTarget).toHaveBeenCalledOnce());
  await view.getByRole("button", { name: "Collapse all" }).click();
  resolve({ path: "src", directory: true });
  await new Promise((r) => setTimeout(r, 30));
  expect(row("src").getAttribute("aria-expanded")).toBe("false");
  expect(vi.mocked(f.client.list).mock.calls.map(([, path]) => path)).not.toContain("src");
  expect(vi.mocked(f.client.saveBranches).mock.calls.every(([, paths]) => paths.length === 0)).toBe(
    true,
  );
  await view.unmount();
});

it("scrolls Changes and Ports to their last rows in a short Inspector sheet", async () => {
  const f = await fixture();
  vi.mocked(f.client.status).mockResolvedValue({
    branch: "main",
    skipped: 0,
    changes: Array.from({ length: 40 }, (_, i) => ({ path: `change-${i}.txt`, status: " M" })),
  });
  const raw = await f.git.status("p", "manual");
  f.gitStatus.mockResolvedValue({
    ...raw,
    entries: Array.from({ length: 40 }, (_, i) => ({
      path: "change-" + i + ".txt",
      origPath: null,
      exactPath: true,
      staged: false,
      state: "modified",
    })),
  });
  const forwards = f.shell.forwards!;
  const snapshot = forwards.getSnapshot();
  vi.spyOn(forwards, "getSnapshot").mockReturnValue({
    ...snapshot,
    running: new Map(
      Array.from({ length: 40 }, (_, i) => [
        String(i),
        {
          host: "saved",
          rule: String(i),
          port: 41000 + i,
          starting: false,
          open: 0,
          total: 0,
          resets: 0,
          ended: null,
          transportConnected: true,
          phase: "active" as const,
          spaces: [],
          failure: null,
          service: { state: "notChecked" as const, at: null, cause: null },
          running: null,
          exposed: false,
          applying: false,
        },
      ]),
    ),
  });
  const view = await render(
    <Framed f={f} height={360} selectedProject={{ ...project, host: "saved" }} />,
  );
  await view.getByRole("button", { name: "Show Inspector" }).click();
  await vi.waitFor(() => expect(row("src")).not.toBeNull());
  await view.getByRole("button", { name: "Refresh", exact: true }).click();
  await view.getByRole("tab", { name: "Changes", exact: true }).click();

  const change = view.getByTitle("change-39.txt", { exact: true });
  await expect.element(change).toBeInTheDocument();
  await change.click();
  expect(f.shell.workspace.getSnapshot().tabs.at(-1)?.diff?.path).toBe("change-39.txt");
  await view.getByRole("tab", { name: "Ports", exact: true }).click();
  expect(scrollToLast().querySelector("li:last-child")?.textContent).toContain("41039");
  await view.unmount();
});

function scrollToLast() {
  const body = document.querySelector<HTMLElement>(".inspector-scroll")!;
  expect(getComputedStyle(body).overflowY).toBe("auto");
  expect(body.scrollHeight).toBeGreaterThan(body.clientHeight);
  body.scrollTop = body.scrollHeight;
  const last = body.querySelector("li:last-child")!.getBoundingClientRect();
  const bounds = body.getBoundingClientRect();
  expect(last.top).toBeGreaterThanOrEqual(bounds.top);
  expect(last.bottom).toBeLessThanOrEqual(bounds.bottom + 1);
  return body;
}

it("keeps an enabled tab reachable by keyboard after Changes refresh fails offline", async () => {
  const f = await fixture();
  const view = await render(
    <div style={{ height: 500, width: 340 }}>
      <Inspector {...f} project={project} visible />
    </div>,
  );
  await vi.waitFor(() => expect(row("src")).not.toBeNull());
  await view.getByRole("button", { name: "Refresh", exact: true }).click();
  await view.getByRole("tab", { name: "Changes", exact: true }).click();
  f.gitStatus.mockRejectedValueOnce(new Error("Git needs an available connection."));
  await view.getByRole("button", { name: "Refresh", exact: true }).click();
  await expect.element(view.getByRole("tab", { name: "Changes", exact: true })).toBeDisabled();
  await expect
    .element(view.getByRole("tab", { name: "Files", exact: true }))
    .toHaveAttribute("tabindex", "0");
  expect(document.querySelectorAll('[role="tab"][tabindex="0"]:not(:disabled)')).toHaveLength(1);
  await userEvent.keyboard("{Shift>}{Tab}{/Shift}");
  expect(document.activeElement?.textContent).toBe("Files");
  await userEvent.keyboard("{ArrowRight}");
  await expect
    .element(view.getByRole("tab", { name: "Ports", exact: true }))
    .toHaveAttribute("aria-selected", "true");
  expect(document.activeElement?.textContent).toBe("Ports");
  await userEvent.keyboard("{ArrowLeft}");
  await expect
    .element(view.getByRole("tab", { name: "Files", exact: true }))
    .toHaveAttribute("aria-selected", "true");
  expect(document.activeElement?.textContent).toBe("Files");
  await view.unmount();
});

it("Retry restores saved nested descendants after a denied startup listing while filtered rows stay closed", async () => {
  const f = await fixture();
  await f.files.create("p", "src/inner", "dir");
  await f.files.create("p", "src/inner/leaf.txt", "file");
  vi.mocked(f.client.branches).mockResolvedValue(branches(["src", "src/inner"]));
  const original = vi.mocked(f.client.list).getMockImplementation()!;
  let denied = true;
  vi.mocked(f.client.list).mockImplementation(async (id, path) => {
    if (path === "src" && denied) throw new Error("Temporarily denied");
    return original(id, path);
  });
  const view = await render(
    <div style={{ height: 500, width: 340 }}>
      <Inspector {...f} project={project} visible />
    </div>,
  );
  await expect.element(view.getByRole("button", { name: "Retry", exact: true })).toBeVisible();
  expect(row("src").getAttribute("aria-expanded")).toBe("false");
  const filter = view.getByRole("textbox", { name: "Filter listed files" });
  await filter.fill("src");
  expect(row("src").getAttribute("aria-expanded")).toBe("false");
  expect(row("src/inner")).toBeNull();
  await filter.fill("");
  denied = false;
  await view.getByRole("button", { name: "Retry", exact: true }).click();
  await vi.waitFor(() => expect(row("src/inner")?.getAttribute("aria-expanded")).toBe("true"));
  expect(row("src/inner/leaf.txt")).not.toBeNull();
  await view.getByRole("button", { name: "Collapse all", exact: true }).click();
  await vi.waitFor(() => expect(vi.mocked(f.client.saveBranches).mock.lastCall?.[1]).toEqual([]));
  expect(row("src").getAttribute("aria-expanded")).toBe("false");
  await view.unmount();
});

it.each(["count", "bytes"])(
  "shows the authoritative %s expansion limit and restores the complete saved boundary",
  async (kind) => {
    const f = await fixture();
    await f.files.create("p", "lib", "dir");
    let saved: readonly string[] = [];
    vi.mocked(f.client.branches).mockImplementation(async () => ({
      ...branches(saved),
      maxCount: kind === "count" ? 1 : 512,
      maxPathsBytes:
        kind === "bytes" ? new TextEncoder().encode(JSON.stringify(["src"])).length : 16000,
    }));
    vi.mocked(f.client.saveBranches).mockImplementation(async (_id, paths) => {
      saved = [...paths];
    });
    const view = await render(
      <div style={{ height: 500, width: 340 }}>
        <Inspector {...f} project={project} visible />
      </div>,
    );
    await vi.waitFor(() => expect(row("src")).not.toBeNull());
    await userEvent.click(row("src"));
    await vi.waitFor(() => expect(saved).toEqual(["src"]));
    await userEvent.click(row("lib"));
    await expect.element(view.getByText(/Open-folder limit reached/)).toBeVisible();
    expect(row("src").getAttribute("aria-expanded")).toBe("true");
    expect(row("lib").getAttribute("aria-expanded")).toBe("false");
    expect(saved).toEqual(["src"]);
    await view.unmount();
    const restarted = await render(
      <div style={{ height: 500, width: 340 }}>
        <Inspector {...f} store={new InspectorStore(f.client)} project={project} visible />
      </div>,
    );
    await vi.waitFor(() => expect(row("src")?.getAttribute("aria-expanded")).toBe("true"));
    expect(row("lib").getAttribute("aria-expanded")).toBe("false");
    await userEvent.click(row("src"));
    await userEvent.click(row("lib"));
    await vi.waitFor(() => expect(saved).toEqual(["lib"]));
    await restarted.unmount();
  },
);

it("a directory link exposes its denied nested target closed with an actionable Retry", async () => {
  const f = await fixture();
  await f.files.create("p", "src/inner", "dir");
  await f.files.create("p", "src/inner/leaf.txt", "file");
  const original = vi.mocked(f.client.list).getMockImplementation()!;
  let denied = true;
  vi.mocked(f.client.list).mockImplementation(async (id, path) => {
    if (path === "src/inner" && denied) throw new Error("Target permission denied");
    const listing = await original(id, path);
    return path
      ? listing
      : {
          ...listing,
          entries: [...listing.entries, { ...listed("alias", "file"), kind: "link" as const }],
        };
  });
  f.client.linkTarget = async () => ({ path: "src/inner", directory: true });
  const view = await render(
    <div style={{ height: 500, width: 340 }}>
      <Inspector {...f} project={project} visible />
    </div>,
  );
  await vi.waitFor(() => expect(row("alias")).not.toBeNull());
  await userEvent.click(row("alias"));
  await expect.element(view.getByRole("button", { name: "Retry", exact: true })).toBeVisible();
  expect(row("src").getAttribute("aria-expanded")).toBe("true");
  expect(row("src/inner").getAttribute("aria-expanded")).toBe("false");
  await expect.element(view.getByText("Target permission denied")).toBeVisible();
  denied = false;
  await view.getByRole("button", { name: "Retry", exact: true }).click();
  await vi.waitFor(() => expect(row("src/inner/leaf.txt")).not.toBeNull());
  expect(row("src/inner").getAttribute("aria-expanded")).toBe("true");
  await view.unmount();
});

it.each(["visible", "hidden", "ports", "project"])(
  "dispatches queued root Refresh after Collapse all only while %s remains current",
  async (kind) => {
    const f = await fixture();
    vi.mocked(f.client.branches).mockResolvedValue(branches(["src"]));
    let obsolete!: () => void;
    let fresh!: () => void;
    vi.mocked(f.client.list).mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          obsolete = () => resolve({ path: "", entries: [listed("obsolete", "file")] });
        }),
    );
    const remote = { ...project, host: "saved" };
    const pane = (visible: boolean, selected = remote) => (
      <div style={{ height: 500, width: 340 }}>
        <Inspector {...f} project={selected} visible={visible} />
      </div>
    );
    const view = await render(pane(true));
    await vi.waitFor(() => expect(f.client.list).toHaveBeenCalledTimes(1));
    await view.getByRole("button", { name: "Refresh", exact: true }).click();
    await view.getByRole("button", { name: "Collapse all", exact: true }).click();
    if (kind === "visible")
      vi.mocked(f.client.list).mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            fresh = () =>
              resolve({ path: "", entries: [listed("fresh-root", "file"), listed("src", "dir")] });
          }),
      );
    if (kind === "hidden") await view.rerender(pane(false));
    if (kind === "ports") await view.getByRole("tab", { name: "Ports", exact: true }).click();
    if (kind === "project")
      await view.rerender(pane(true, { ...remote, id: "q", path: "/replacement" }));
    obsolete();
    await vi.waitFor(() =>
      expect(vi.mocked(f.client.list).mock.calls.filter(([id]) => id === "p")).toHaveLength(
        kind === "visible" ? 2 : 1,
      ),
    );
    if (kind === "visible") {
      fresh();
      await vi.waitUntil(() => row("fresh-root") !== null);
    }
    await new Promise((resolve) => setTimeout(resolve, 20));
    expect(
      vi
        .mocked(f.client.list)
        .mock.calls.filter(([id]) => id === "p")
        .map(([, path]) => path),
    ).toEqual(kind === "visible" ? ["", ""] : [""]);
    expect(row("obsolete")).toBeNull();
    expect(row("src/a.txt")).toBeNull();
    expect(f.client.status).not.toHaveBeenCalled();
    await view.unmount();
  },
);

it.each(["unchanged", "root", "close", "switch", "hide", "unmount"])(
  "dispatches a range preview only for the unchanged captured scope: %s",
  async (kind) => {
    const f = await fixture();
    let initial!: () => void;
    vi.mocked(f.client.read).mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          initial = () =>
            resolve({
              kind: "readOnlyRange",
              encoding: "utf-8",
              encodingProvisional: true,
              bom: "none",
              entry: listed("a.txt", "file"),
              rangeSize: 1024 * 1024,
            });
        }),
    );
    f.client.readRange = vi.fn<InspectorClient["readRange"]>(async () => ({
      entry: listed("a.txt", "file"),
      offset: 0,
      length: 5,
      bom: "none",
      eof: true,
      bytes: new TextEncoder().encode("scope"),
    }));
    const pane = (visible: boolean, selected = project) => (
      <div style={{ height: 500, width: 340 }}>
        <Inspector {...f} project={selected} visible={visible} />
      </div>
    );
    const view = await render(pane(true));
    await vi.waitFor(() => expect(row("src")).not.toBeNull());
    await userEvent.click(row("src"));
    await vi.waitFor(() => expect(row("src/a.txt")).not.toBeNull());
    row("src/a.txt").focus();
    await userEvent.keyboard("{Enter}");
    await vi.waitFor(() => expect(f.client.read).toHaveBeenCalledTimes(1));
    if (kind === "root") await view.rerender(pane(true, { ...project, path: "/replacement" }));
    if (kind === "close") await view.getByRole("button", { name: "Close preview" }).click();
    if (kind === "switch") {
      row("README").focus();
      await userEvent.keyboard("{Enter}");
    }
    if (kind === "hide") await view.rerender(pane(false));
    if (kind === "unmount") await view.unmount();
    initial();
    if (kind === "unchanged")
      await vi.waitUntil(() => vi.mocked(f.client.readRange).mock.calls.length === 1);
    await new Promise((resolve) => setTimeout(resolve, 20));
    expect(f.client.readRange).toHaveBeenCalledTimes(kind === "unchanged" ? 1 : 0);
    expect(vi.mocked(f.client.read).mock.calls[0]?.[2]).toEqual({
      host: null,
      root: "/work",
      context: "test",
    });
    expect(vi.mocked(f.client.readRange).mock.calls[0]?.[4]).toEqual(
      kind === "unchanged" ? { host: null, root: "/work", context: "test" } : undefined,
    );
    if (kind !== "unmount") await view.unmount();
  },
);

it("keeps partial Refresh proofs through a child disconnect and fully revalidates Reconnect", async () => {
  const f = await fixture();
  await f.files.create("p", "src/inner", "dir");
  await f.files.create("p", "src/inner/old-nested.txt", "file");
  const remote = { ...project, host: "saved" };
  const view = await render(
    <div style={{ height: 500, width: 340 }}>
      <Inspector {...f} project={remote} visible />
    </div>,
  );
  await vi.waitFor(() => expect(row("src")).not.toBeNull());
  await userEvent.click(row("src"));
  await vi.waitFor(() => expect(row("src/inner")).not.toBeNull());
  await userEvent.click(row("src/inner"));
  await vi.waitFor(() => expect(row("src/inner/old-nested.txt")).not.toBeNull());
  await vi.waitFor(() =>
    expect(vi.mocked(f.client.saveBranches).mock.lastCall?.[1]).toEqual(["src", "src/inner"]),
  );
  const saves = vi.mocked(f.client.saveBranches).mock.calls.length;
  await f.files.create("p", "new-root.txt", "file");
  const original = vi.mocked(f.client.list).getMockImplementation()!;
  vi.mocked(f.client.list)
    .mockImplementationOnce(original)
    .mockRejectedValueOnce(
      new SessionCommandError({ code: "connect_failed", message: "Disconnected" }),
    );
  vi.mocked(f.client.list).mockClear();
  await view.getByRole("button", { name: "Refresh", exact: true }).click();
  await expect.element(view.getByRole("button", { name: "Reconnect", exact: true })).toBeVisible();
  for (const path of ["new-root.txt", "src", "src/inner", "src/inner/old-nested.txt"])
    expect(
      row(path)?.querySelector('[aria-label="Cached offline listing"]') ?? null,
    ).not.toBeNull();
  expect(vi.mocked(f.client.list).mock.calls.map(([, path]) => path)).toEqual(["", "src"]);
  expect(f.client.status).not.toHaveBeenCalled();
  expect(f.client.saveBranches).toHaveBeenCalledTimes(saves);
  expect([...f.store.tree(remote, "test").getSnapshot().open]).toEqual(["src", "src/inner"]);
  await f.files.rename("p", "src/inner/old-nested.txt", "src/inner/renamed-nested.txt", false);
  vi.spyOn(f.shell.projects, "connect").mockResolvedValue(undefined);
  vi.mocked(f.client.list).mockClear();
  await view.getByRole("button", { name: "Reconnect", exact: true }).click();
  await vi.waitFor(() => expect(row("src/inner/renamed-nested.txt")).not.toBeNull());
  expect(row("src/inner/old-nested.txt")).toBeNull();
  expect(document.querySelector('[aria-label="Cached offline listing"]')).toBeNull();
  expect(vi.mocked(f.client.list).mock.calls.map(([, path]) => path)).toEqual([
    "",
    "src",
    "src/inner",
  ]);
  expect(f.client.saveBranches).toHaveBeenCalledTimes(saves);
  await view.unmount();
});

it("preserves verified filtered descendants across hiding a pending root revalidation", async () => {
  const f = await fixture();
  await f.files.create("p", "src/inner", "dir");
  await f.files.create("p", "src/inner/needle.txt", "file");
  const remote = { ...project, host: "saved" };
  const pane = (visible: boolean) => (
    <div style={{ height: 500, width: 340 }}>
      <Inspector {...f} project={remote} visible={visible} />
    </div>
  );
  const view = await render(pane(true));
  await vi.waitFor(() => expect(row("src")).not.toBeNull());
  await userEvent.click(row("src"));
  await vi.waitFor(() => expect(row("src/inner")).not.toBeNull());
  await userEvent.click(row("src/inner"));
  await vi.waitFor(() => expect(row("src/inner/needle.txt")).not.toBeNull());
  await view.getByRole("button", { name: "Collapse all", exact: true }).click();
  const filter = view.getByRole("textbox", { name: "Filter listed files" });
  await filter.fill("needle");
  await vi.waitFor(() => expect(row("src/inner/needle.txt")).not.toBeNull());
  await vi.waitFor(() => expect(vi.mocked(f.client.saveBranches).mock.lastCall?.[1]).toEqual([]));
  const saved = vi.mocked(f.client.saveBranches).mock.calls.length;
  let obsolete!: () => void;
  vi.mocked(f.client.list).mockImplementationOnce(
    () =>
      new Promise((resolve) => {
        obsolete = () => resolve({ path: "", entries: [listed("obsolete", "file")] });
      }),
  );
  await view.getByRole("button", { name: "Refresh", exact: true }).click();
  await vi.waitFor(() => expect(obsolete).toBeTypeOf("function"));
  const revalidation = f.store.tree(remote, "test").refresh();
  await view.rerender(pane(false));
  const hiddenCalls = vi.mocked(f.client.list).mock.calls.length;
  await new Promise((resolve) => setTimeout(resolve, 30));
  expect(f.client.list).toHaveBeenCalledTimes(hiddenCalls);
  vi.mocked(f.client.list).mockRejectedValueOnce(
    new SessionCommandError({ code: "connect_failed", message: "Disconnected" }),
  );
  await view.rerender(pane(true));
  await expect.element(view.getByRole("button", { name: "Reconnect", exact: true })).toBeVisible();
  obsolete();
  await revalidation;
  await vi.waitFor(() =>
    expect(f.store.tree(remote, "test").getSnapshot().folders.get("")?.offline).toBe(true),
  );
  await expect
    .element(view.getByRole("textbox", { name: "Filter listed files" }))
    .toHaveValue("needle");
  for (const path of ["src", "src/inner", "src/inner/needle.txt"])
    expect(
      row(path)?.querySelector('[aria-label="Cached offline listing"]') ?? null,
    ).not.toBeNull();
  expect(row("obsolete")).toBeNull();
  expect(f.client.list).toHaveBeenCalledTimes(hiddenCalls + 1);
  expect(f.client.saveBranches).toHaveBeenCalledTimes(saved);
  expect([...f.store.tree(remote, "test").getSnapshot().open]).toEqual([]);
  await view.unmount();
});

it.each([" M", "M "])("opens a read-only mode-only diff tab for %s changes", async (status) => {
  const f = await fixture();
  vi.mocked(f.client.status).mockResolvedValue({
    branch: "main",
    skipped: 0,
    changes: [{ path: "src/a.txt", status }],
  });
  const writes = [
    vi.spyOn(f.git, "stage"),
    vi.spyOn(f.git, "unstage"),
    vi.spyOn(f.git, "commit"),
    vi.mocked(f.client.write),
  ];
  const modes = ["old mode 100644", "new mode 100755"];
  const read = vi.spyOn(f.git, "diff").mockResolvedValue({
    path: "src/a.txt",
    origPath: null,
    metadata: modes,
    content: { kind: "patch", hunks: [], stats: { binary: false, additions: 0, deletions: 0 } },
  });
  const view = await render(
    <div style={{ height: 500, width: 340 }}>
      <Inspector {...f} project={project} visible />
    </div>,
  );
  await vi.waitFor(() => expect(row("src")).not.toBeNull());
  await userEvent.click(row("src"));
  await vi.waitFor(() => expect(row("src/a.txt")).not.toBeNull());
  await view.getByRole("button", { name: "Refresh", exact: true }).click();
  await vi.waitFor(() => expect(f.client.status).toHaveBeenCalled());
  row("src/a.txt").focus();
  await userEvent.keyboard("{Shift>}{F10}{/Shift}");
  await view.getByRole("menuitem", { name: "Open diff", exact: true }).click();
  const tab = f.shell.workspace.activeTab!;
  expect(tab.diff).toMatchObject({ path: "src/a.txt", scope: "head", editorPath: "src/a.txt" });
  expect(f.shell.workspace.getSnapshot().tabs.filter((t) => t.diff)).toHaveLength(1);
  const document = await render(
    <GitDiffTab git={f.git} project={tab.project} path={tab.diff!.path} scope={tab.diff!.scope} />,
  );
  await expect.element(document.getByLabelText("File changes")).toHaveTextContent(modes.join(" "));
  expect(
    document.getByRole("region", { name: "Diff for src/a.txt" }).getByRole("textbox").elements(),
  ).toHaveLength(0);
  expect(read).toHaveBeenCalledWith("p", "src/a.txt", "tabHead");
  for (const write of writes) expect(write).not.toHaveBeenCalled();
  await view.unmount();
});

it("keeps visible filter results and cached markers after an offline Refresh", async () => {
  const f = await fixture();
  await f.files.create("p", "src/inner", "dir");
  await f.files.create("p", "src/inner/needle.txt", "file");
  const view = await render(
    <div style={{ height: 500, width: 340 }}>
      <Inspector {...f} project={{ ...project, host: "saved" }} visible />
    </div>,
  );
  await vi.waitFor(() => expect(row("src")).not.toBeNull());
  await userEvent.click(row("src"));
  await vi.waitFor(() => expect(row("src/inner")).not.toBeNull());
  await userEvent.click(row("src/inner"));
  await vi.waitFor(() => expect(row("src/inner/needle.txt")).not.toBeNull());
  await userEvent.click(row("src"));
  const filter = view.getByRole("textbox", { name: "Filter listed files" });
  await filter.fill("needle");
  await vi.waitFor(() => expect(row("src/inner/needle.txt")).not.toBeNull());
  vi.mocked(f.client.list).mockRejectedValueOnce(
    new SessionCommandError({ code: "connect_failed", message: "Disconnected" }),
  );
  await view.getByRole("button", { name: "Refresh", exact: true }).click();
  await expect.element(view.getByRole("button", { name: "Reconnect", exact: true })).toBeVisible();
  await expect.element(filter).toHaveValue("needle");
  for (const path of ["src", "src/inner", "src/inner/needle.txt"])
    expect(
      row(path)?.querySelector('[aria-label="Cached offline listing"]') ?? null,
    ).not.toBeNull();
  expect(row("src").getAttribute("aria-expanded")).toBe("true");
  expect(row("src/inner").getAttribute("aria-expanded")).toBe("true");
  await view.unmount();
});

it("preserves a cached filter projection across Ports, offline Files activation, and failed root Reconnect", async () => {
  const f = await fixture();
  await f.files.create("p", "src/inner", "dir");
  await f.files.create("p", "src/inner/needle.txt", "file");
  const view = await render(
    <div style={{ height: 500, width: 340 }}>
      <Inspector {...f} project={{ ...project, host: "saved" }} visible />
    </div>,
  );
  await vi.waitFor(() => expect(row("src")).not.toBeNull());
  await userEvent.click(row("src"));
  await vi.waitFor(() => expect(row("src/inner")).not.toBeNull());
  await userEvent.click(row("src/inner"));
  await vi.waitFor(() => expect(row("src/inner/needle.txt")).not.toBeNull());
  await userEvent.click(row("src"));
  const filter = view.getByRole("textbox", { name: "Filter listed files" });
  await filter.fill("needle");
  await vi.waitFor(() => expect(row("src/inner/needle.txt")).not.toBeNull());
  await view.getByRole("tab", { name: "Ports", exact: true }).click();
  const disconnected = new SessionCommandError({ code: "connect_failed", message: "Disconnected" });
  vi.mocked(f.client.list).mockRejectedValueOnce(disconnected);
  await view.getByRole("tab", { name: "Files", exact: true }).click();
  await expect.element(view.getByRole("button", { name: "Reconnect", exact: true })).toBeVisible();
  await expect.element(filter).toHaveValue("needle");
  for (const path of ["src", "src/inner", "src/inner/needle.txt"])
    expect(
      row(path)?.querySelector('[aria-label="Cached offline listing"]') ?? null,
    ).not.toBeNull();
  vi.spyOn(f.shell.projects, "connect").mockResolvedValue(undefined);
  vi.mocked(f.client.list).mockRejectedValueOnce(disconnected);
  await view.getByRole("button", { name: "Reconnect", exact: true }).click();
  await expect.element(filter).toHaveValue("needle");
  await vi.waitFor(() => expect(row("src/inner/needle.txt")).not.toBeNull());
  expect(vi.mocked(f.client.saveBranches).mock.lastCall?.[1]).toEqual([]);
  await view.unmount();
});

it("keeps a short Inspector sheet tree usable and the last overlapping disconnect Reconnect reachable", async () => {
  const f = await fixture();
  const names = Array.from({ length: 8 }, (_, i) => `err${i}`);
  await Promise.all(
    names.map(async (name) => {
      await f.files.create("p", name, "dir");
      await f.files.create("p", `${name}/leaf.txt`, "file");
    }),
  );
  const original = vi.mocked(f.client.list).getMockImplementation()!;
  let connected = false;
  const releases = new Map<string, () => void>();
  vi.mocked(f.client.list).mockImplementation(async (id, path) => {
    if (path && !connected)
      return new Promise((_resolve, reject) => {
        releases.set(path, () =>
          reject(new SessionCommandError({ code: "connect_failed", message: "Disconnected" })),
        );
      });
    return original(id, path);
  });
  const connect = vi.spyOn(f.shell.projects, "connect").mockImplementation(async () => {
    connected = true;
  });
  const view = await render(
    <Framed f={f} height={360} selectedProject={{ ...project, host: "saved" }} />,
  );
  await view.getByRole("button", { name: "Show Inspector" }).click();
  await vi.waitFor(() => expect(row(names[0]!)).not.toBeNull());
  // oxlint-disable-next-line no-await-in-loop -- Pointer gestures are sequential while their listing requests overlap.
  for (const name of names) await userEvent.click(row(name));
  expect(releases.size).toBe(names.length);
  for (const release of releases.values()) release();
  await vi.waitFor(() =>
    expect(view.getByRole("button", { name: "Reconnect", exact: true }).elements()).toHaveLength(
      names.length,
    ),
  );
  const errors = document.querySelector<HTMLElement>(".inspector-errors")!;
  const tree = document.querySelector<HTMLElement>(".inspector-tree")!;
  expect(errors.scrollHeight).toBeGreaterThan(errors.clientHeight);
  expect(errors.clientHeight).toBeGreaterThan(0);
  expect(tree.clientHeight).toBeGreaterThanOrEqual(56);
  errors.scrollTop = errors.scrollHeight;
  const last = [...errors.querySelectorAll<HTMLButtonElement>("button")].at(-1)!;
  const bounds = errors.getBoundingClientRect();
  expect(last.getBoundingClientRect().top).toBeGreaterThanOrEqual(bounds.top);
  expect(last.getBoundingClientRect().bottom).toBeLessThanOrEqual(bounds.bottom + 1);
  await userEvent.click(last);
  await vi.waitFor(() => expect(row("err7").getAttribute("aria-expanded")).toBe("true"));
  expect(row("err7/leaf.txt")).not.toBeNull();
  expect(connect).toHaveBeenCalledOnce();
  expect(document.querySelectorAll(".inspector-row").length).toBeGreaterThan(names.length);
  await view.unmount();
});

it("preserves all eligible offline cache while filters change during delayed connect and root listing", async () => {
  const f = await fixture();
  await f.files.create("p", "src/inner", "dir");
  await f.files.create("p", "src/inner/needle-a.txt", "file");
  await f.files.create("p", "lib", "dir");
  await f.files.create("p", "lib/inner", "dir");
  await f.files.create("p", "lib/inner/needle-b.txt", "file");
  const view = await render(
    <div style={{ height: 500, width: 340 }}>
      <Inspector {...f} project={{ ...project, host: "saved" }} visible />
    </div>,
  );
  await vi.waitFor(() => expect(row("src")).not.toBeNull());
  await userEvent.click(row("src"));
  await vi.waitFor(() => expect(row("src/inner")).not.toBeNull());
  await userEvent.click(row("src/inner"));
  await vi.waitFor(() => expect(row("src/inner/needle-a.txt")).not.toBeNull());
  await userEvent.click(row("lib"));
  await vi.waitFor(() => expect(row("lib/inner")).not.toBeNull());
  await userEvent.click(row("lib/inner"));
  await vi.waitFor(() => expect(row("lib/inner/needle-b.txt")).not.toBeNull());
  await view.getByRole("button", { name: "Collapse all", exact: true }).click();
  const filter = view.getByRole("textbox", { name: "Filter listed files" });
  await filter.fill("needle");
  const disconnected = new SessionCommandError({ code: "connect_failed", message: "Disconnected" });
  vi.mocked(f.client.list).mockRejectedValueOnce(disconnected);
  await view.getByRole("button", { name: "Refresh", exact: true }).click();
  await expect.element(view.getByRole("button", { name: "Reconnect", exact: true })).toBeVisible();
  await filter.fill("needle-a");
  expect(row("lib/inner/needle-b.txt")).toBeNull();
  let finishConnect!: () => void;
  const connect = vi.spyOn(f.shell.projects, "connect").mockImplementationOnce(
    () =>
      new Promise<void>((resolve) => {
        finishConnect = resolve;
      }),
  );
  let finishListing!: () => void;
  const listing = new Promise<void>((resolve) => {
    finishListing = resolve;
  });
  vi.mocked(f.client.list).mockImplementationOnce(async () => {
    await listing;
    throw disconnected;
  });
  const before = vi.mocked(f.client.list).mock.calls.length;
  await view.getByRole("button", { name: "Reconnect", exact: true }).click();
  await vi.waitFor(() => expect(connect).toHaveBeenCalledOnce());
  await filter.fill("needle");
  expect(row("lib/inner/needle-b.txt")).not.toBeNull();
  finishConnect();
  await vi.waitFor(() =>
    expect(vi.mocked(f.client.list).mock.calls.length).toBeGreaterThan(before),
  );
  await filter.fill("needle-b");
  await filter.fill("needle");
  finishListing();
  await vi.waitFor(() =>
    expect(
      row("lib/inner/needle-b.txt")?.querySelector('[aria-label="Cached offline listing"]') ?? null,
    ).not.toBeNull(),
  );
  expect(
    row("src/inner/needle-a.txt")?.querySelector('[aria-label="Cached offline listing"]') ?? null,
  ).not.toBeNull();
  await expect.element(filter).toHaveValue("needle");
  expect(vi.mocked(f.client.saveBranches).mock.lastCall?.[1]).toEqual([]);
  await view.unmount();
});

it("navigates filter-expanded ancestors without saving or relisting them", async () => {
  const f = await fixture();
  await f.files.create("p", "src/inner", "dir");
  await f.files.create("p", "src/inner/needle", "file");
  let saved: readonly string[] = ["src", "src/inner"];
  vi.mocked(f.client.branches).mockImplementation(async () => branches(saved));
  vi.mocked(f.client.saveBranches).mockImplementation(async (_id, paths) => {
    saved = [...paths];
  });
  const pane = (store: InspectorStore) => (
    <div style={{ height: 500, width: 340 }}>
      <Inspector {...f} store={store} project={project} visible />
    </div>
  );
  const view = await render(pane(f.store));
  await vi.waitFor(() => expect(row("src/inner/needle")).not.toBeNull());
  const filter = view.getByRole("textbox", { name: "Filter listed files" });
  await filter.fill("needle");
  row("src/inner").focus();
  await userEvent.keyboard("{ArrowLeft}");
  await vi.waitFor(() => expect(saved).toEqual(["src"]));
  expect(row("src/inner").getAttribute("aria-expanded")).toBe("true");
  await userEvent.keyboard("{ArrowLeft}");
  expect(document.activeElement).toBe(row("src"));
  await filter.fill("");
  await userEvent.click(row("src"));
  await vi.waitFor(() => expect(saved).toEqual([]));
  expect(row("src").getAttribute("aria-expanded")).toBe("false");
  await filter.fill("needle");
  await vi.waitFor(() => expect(row("src/inner/needle")).not.toBeNull());
  vi.mocked(f.client.list).mockClear();
  vi.mocked(f.client.saveBranches).mockClear();
  row("src").focus();
  await userEvent.keyboard("{ArrowLeft}");
  expect(document.activeElement).toBe(row("src"));
  await userEvent.keyboard("{ArrowRight}");
  expect(document.activeElement).toBe(row("src/inner"));
  await userEvent.click(row("src/inner"));
  await userEvent.keyboard("{Enter}");
  await userEvent.keyboard("{Shift>}{F10}{/Shift}");
  await view.getByRole("menuitem", { name: "Open", exact: true }).click();
  await vi.waitFor(() => expect(document.activeElement).toBe(row("src/inner")));
  await userEvent.keyboard("{ArrowRight}");
  expect(document.activeElement).toBe(row("src/inner/needle"));
  expect(row("src/inner").getAttribute("aria-expanded")).toBe("true");
  await filter.fill("");
  expect(row("src").getAttribute("aria-expanded")).toBe("false");
  expect(row("src/inner")).toBeNull();
  expect(f.client.list).not.toHaveBeenCalled();
  expect(f.client.saveBranches).not.toHaveBeenCalled();
  await view.unmount();
  const restarted = await render(pane(new InspectorStore(f.client)));
  await vi.waitFor(() => expect(row("src")?.getAttribute("aria-expanded")).toBe("false"));
  expect(row("src/inner")).toBeNull();
  expect(vi.mocked(f.client.list).mock.calls).toEqual([["p", ""]]);
  await restarted.unmount();
});

it("expands and collapses a filtered ready empty folder after real row clicks", async () => {
  const f = await fixture();
  await f.files.create("p", "empty", "dir");
  const view = await render(
    <div style={{ height: 500, width: 340 }}>
      <Inspector {...f} project={project} visible />
    </div>,
  );
  const filter = view.getByRole("textbox", { name: "Filter listed files" });
  await filter.fill("empty");
  await vi.waitFor(() => expect(row("empty")).not.toBeNull());
  expect(row("empty").getAttribute("aria-expanded")).toBe("false");
  let finish!: () => void;
  const listing = new Promise<void>((resolve) => {
    finish = resolve;
  });
  const original = vi.mocked(f.client.list).getMockImplementation()!;
  vi.mocked(f.client.list).mockImplementationOnce(async (id, path) => {
    await listing;
    return original(id, path);
  });
  await userEvent.click(row("empty"));
  await vi.waitFor(() => expect(row("empty").textContent).toContain("Loading"));
  expect(row("empty").getAttribute("aria-expanded")).toBe("false");
  expect(row("empty").textContent).not.toContain("Empty folder");
  finish();
  await vi.waitFor(() => expect(row("empty").getAttribute("aria-expanded")).toBe("true"));
  expect(row("empty").textContent).toContain("Empty folder");
  await userEvent.click(row("empty"));
  await vi.waitFor(() => expect(row("empty").getAttribute("aria-expanded")).toBe("false"));
  expect(row("empty").textContent).not.toContain("Empty folder");

  // Opening the matching folder keeps unrelated children out of the projection.
  await filter.fill("src");
  await userEvent.click(row("src"));
  await vi.waitFor(() =>
    expect(f.client.saveBranches).toHaveBeenCalledWith("p", ["src"], project.path, "test"),
  );
  expect(row("src").getAttribute("aria-expanded")).toBe("true");
  expect(row("src").textContent).toContain("No listed children match");
  expect(row("src").textContent).not.toContain("Empty folder");
  vi.mocked(f.client.saveBranches).mockClear();
  row("src").focus();
  await userEvent.keyboard("{ArrowRight}");
  expect(document.activeElement).toBe(row("src"));
  expect(f.client.saveBranches).not.toHaveBeenCalled();
  await filter.fill("a.txt");
  await vi.waitFor(() => expect(row("src/a.txt")).not.toBeNull());
  expect(row("src").getAttribute("aria-expanded")).toBe("true");

  await filter.fill("empty");
  await userEvent.click(row("empty"));
  await vi.waitFor(() => expect(row("empty").getAttribute("aria-expanded")).toBe("true"));
  vi.mocked(f.client.list).mockRejectedValueOnce(
    new SessionCommandError({ code: "connect_failed", message: "Disconnected" }),
  );
  await view.getByRole("button", { name: "Refresh", exact: true }).click();
  await vi.waitFor(() => expect(row("empty").getAttribute("aria-expanded")).toBe("false"));
  expect(row("empty").textContent).not.toContain("Empty folder");
  await view.unmount();
});

it("restores a matching folder expanded without displaying unrelated or hidden children", async () => {
  const f = await fixture();
  await f.files.create("p", "docs", "dir");
  await f.files.create("p", "docs/.private", "file");
  let saved: readonly string[] = [];
  vi.mocked(f.client.branches).mockImplementation(async () => branches(saved));
  vi.mocked(f.client.saveBranches).mockImplementation(async (_id, paths) => {
    saved = [...paths];
  });
  const pane = (store: InspectorStore) => (
    <div style={{ height: 500, width: 340 }}>
      <Inspector {...f} store={store} project={project} visible />
    </div>
  );
  const view = await render(pane(f.store));
  const filter = view.getByRole("textbox", { name: "Filter listed files" });
  await filter.fill("docs");
  await vi.waitFor(() => expect(row("docs")?.getAttribute("aria-expanded")).toBe("false"));
  vi.mocked(f.client.list).mockClear();
  vi.mocked(f.client.saveBranches).mockClear();
  await userEvent.click(row("docs"));
  await vi.waitFor(() => expect(saved).toEqual(["docs"]));
  const expanded = () => {
    expect(row("docs").getAttribute("aria-expanded")).toBe("true");
    expect(row("docs").textContent).toContain("No listed children match");
    expect(row("docs").textContent).not.toContain("Empty folder");
    expect(row("docs/.private")).toBeNull();
  };
  expanded();
  await userEvent.keyboard("{ArrowRight}");
  expect(document.activeElement).toBe(row("docs"));
  expect(f.client.saveBranches).toHaveBeenCalledTimes(1);
  await userEvent.keyboard("{ArrowLeft}");
  await vi.waitFor(() => expect(saved).toEqual([]));
  expect(row("docs").getAttribute("aria-expanded")).toBe("false");
  expect(row("docs").textContent).not.toContain("No listed children match");
  await userEvent.keyboard("{Enter}");
  await vi.waitFor(() => expect(saved).toEqual(["docs"]));
  expanded();
  await userEvent.keyboard("{Shift>}{F10}{/Shift}");
  await view.getByRole("menuitem", { name: "Open", exact: true }).click();
  await vi.waitFor(() => expect(saved).toEqual([]));
  row("docs").focus();
  await userEvent.keyboard("{ArrowRight}");
  await vi.waitFor(() => expect(saved).toEqual(["docs"]));
  expanded();
  expect(vi.mocked(f.client.list).mock.calls).toEqual([["p", "docs"]]);
  expect(f.client.saveBranches).toHaveBeenCalledTimes(5);
  await view.unmount();
  const restarted = await render(pane(new InspectorStore(f.client)));
  await vi.waitFor(() => expect(row("docs")?.getAttribute("aria-expanded")).toBe("true"));
  await restarted.getByRole("textbox", { name: "Filter listed files" }).fill("docs");
  expanded();
  await restarted.unmount();
});

it.each(["denied", "offline"])(
  "keeps recovery reachable in a short sheet with many open empty folders after %s failure",
  async (kind) => {
    const f = await fixture();
    const empties = Array.from({ length: 20 }, (_, i) => `empty${String(i).padStart(2, "0")}`);
    await Promise.all(empties.map((name) => f.files.create("p", name, "dir")));
    await f.files.create("p", "z-recovery", "dir");
    await f.files.create("p", "z-recovery/leaf.txt", "file");
    vi.mocked(f.client.branches).mockResolvedValue(branches(empties));
    const original = vi.mocked(f.client.list).getMockImplementation()!;
    let failing = true;
    vi.mocked(f.client.list).mockImplementation(async (id, path) => {
      if (path === "z-recovery" && failing)
        throw new SessionCommandError({
          code: kind === "offline" ? "connect_failed" : "not_allowed",
          message: "Recovery required",
        });
      return original(id, path);
    });
    vi.spyOn(f.shell.projects, "connect").mockImplementation(async () => {
      failing = false;
    });
    const view = await render(
      <Framed f={f} height={360} selectedProject={{ ...project, host: "saved" }} />,
    );
    await view.getByRole("button", { name: "Show Inspector" }).click();
    await vi.waitFor(() =>
      expect(
        [...document.querySelectorAll(".inspector-row")].filter((element) =>
          element.textContent?.includes("Empty folder"),
        ),
      ).toHaveLength(empties.length),
    );
    expect(row(empties[0]!).getBoundingClientRect().height).toBe(28);
    await userEvent.click(row("z-recovery"));
    const recovery = view.getByRole("button", {
      name: kind === "offline" ? "Reconnect" : "Retry",
      exact: true,
    });
    await expect.element(recovery).toBeVisible();
    const errors = document.querySelector<HTMLElement>(".inspector-errors")!;
    const tree = document.querySelector<HTMLElement>(".inspector-tree")!;
    expect(errors.clientHeight).toBeGreaterThan(0);
    expect(tree.clientHeight).toBeGreaterThanOrEqual(56);
    errors.scrollTop = errors.scrollHeight;
    const button = errors.querySelector<HTMLButtonElement>("button")!;
    const bounds = errors.getBoundingClientRect();
    expect(button.getBoundingClientRect().top).toBeGreaterThanOrEqual(bounds.top);
    expect(button.getBoundingClientRect().bottom).toBeLessThanOrEqual(bounds.bottom + 1);
    if (kind === "denied") failing = false;
    await recovery.click();
    await vi.waitFor(() => expect(row("z-recovery/leaf.txt")).not.toBeNull());
    await view.unmount();
  },
);

it("renames with F2 and validates names next to the inline input", async () => {
  const f = await fixture();
  const view = await render(<Inspector {...f} project={project} visible />);
  await vi.waitFor(() => expect(row("README")).not.toBeNull());
  row("README").focus();
  await userEvent.keyboard("{ContextMenu}");
  await expect.element(view.getByRole("menu", { name: "Actions for README" })).toBeVisible();
  await userEvent.keyboard("{Escape}");

  await userEvent.keyboard("{F2}");
  const input = view.getByRole("textbox", { name: "Rename" });
  const invalid = async (value: string, reason: string) => {
    await input.fill(value);
    await userEvent.keyboard("{Enter}");
    await expect.element(view.getByRole("alert")).toHaveTextContent(reason);
  };
  await invalid("", "A name is required.");
  await invalid("one/two", "The name contains forbidden characters.");
  await invalid("src", "That name already exists.");
  await input.fill("renamed.txt");
  await userEvent.keyboard("{Enter}");
  await vi.waitFor(() => expect(row("renamed.txt")).not.toBeNull());
  expect(row("README")).toBeNull();
  row("renamed.txt").focus();
  await userEvent.keyboard("{F2}{Escape}");
  await expect.element(input).not.toBeInTheDocument();
  await view.getByRole("button", { name: "Project folder actions" }).click();
  await view.getByRole("menuitem", { name: "New file", exact: true }).click();
  await view.getByRole("textbox", { name: "Filter listed files" }).click();
  await expect.element(view.getByRole("textbox", { name: "New file" })).not.toBeInTheDocument();
});

it.each([
  ["Copy", "README", "README (2)", "README (3)"],
  ["Move", "report.tar.gz", "report.tar (2).gz", "report.tar (3).gz"],
  ["Copy", ".env", ".env (2)", ".env (3)"],
] as const)(
  "confirms the displayed %s destination for %s after every collision",
  async (operation, raw, first, second) => {
    const f = await fixture();
    if (raw !== "README") await f.files.create("p", raw, "file");
    await f.files.create("p", "src/" + raw, "file");
    await f.files.create("p", "src/" + first.replace("(2)", "(1)"), "file");
    const mutate = vi.spyOn(f.client, "mutate");
    const view = await render(<Inspector {...f} project={project} visible />);
    await vi.waitFor(() => expect(row("src")).not.toBeNull());
    await userEvent.click(row("src"));
    await view.getByRole("button", { name: "Show hidden" }).click();
    await vi.waitFor(() => expect(row("src/" + raw)).not.toBeNull());
    await userEvent.click(row(raw).querySelector("button")!);
    await view.getByRole("menuitem", { name: operation, exact: true }).click();
    const paste = async () => {
      await view.getByRole("button", { name: "Actions for src", exact: true }).click();
      await view
        .getByRole("menuitem", { name: operation === "Move" ? "Move here" : "Paste", exact: true })
        .click();
      await view.getByRole("button", { name: "Keep both" }).click();
    };
    await paste();
    await expect.element(view.getByText("To /work/src/" + first, { exact: true })).toBeVisible();
    await view.getByRole("button", { name: "Cancel", exact: true }).click();
    expect(mutate).not.toHaveBeenCalled();
    await paste();
    await f.files.create("p", "src/" + first, "file");
    const displayed = () =>
      view
        .getByRole("region", { name: "Confirm file transfer" })
        .element()
        .querySelectorAll("p")[1]!
        .textContent.replace("To /work/", "");
    const tried = displayed();
    await view.getByRole("button", { name: "Confirm", exact: true }).click();
    await expect.element(view.getByText("To /work/src/" + second, { exact: true })).toBeVisible();
    const kind = operation === "Move" ? "rename" : "copy";
    expect(mutate.mock.calls.map((call) => call[2])).toEqual([
      { kind, from: raw, to: tried, replace: false },
    ]);
    const confirmed = displayed();
    await view.getByRole("button", { name: "Confirm", exact: true }).click();
    await vi.waitFor(() => expect(row("src/" + second)).not.toBeNull());
    expect(mutate.mock.calls[1]?.[2]).toEqual({ kind, from: raw, to: confirmed, replace: false });
  },
);

it("reconciles folders after a host failure and displays its reason", async () => {
  const f = await fixture();
  const view = await render(<Inspector {...f} project={project} visible />);
  await vi.waitFor(() => expect(row("README")).not.toBeNull());
  vi.spyOn(f.client, "mutate").mockImplementationOnce(async () => {
    await f.files.create("p", "external", "file");
    throw new SessionCommandError({ code: "not_allowed", message: "Host denied permission." });
  });
  row("README").focus();
  await userEvent.keyboard("{F2}");
  await view.getByRole("textbox", { name: "Rename" }).fill("renamed");
  await userEvent.keyboard("{Enter}");
  await expect.element(view.getByRole("alert")).toHaveTextContent("Host denied permission.");
  await vi.waitFor(() => expect(row("external")).not.toBeNull());
  expect(row("README")).not.toBeNull();
  expect(row("renamed")).toBeNull();
});

it("rejects external or cross-tree drag tokens before opening a confirmation", async () => {
  const f = await fixture();
  const view = await render(<Inspector {...f} project={project} visible />);
  await vi.waitFor(() => expect(row("README")).not.toBeNull());
  const transfer = new DataTransfer();
  transfer.setData("application/x-tauminus-inspector", "foreign");
  row("src").dispatchEvent(
    new DragEvent("drop", { bubbles: true, cancelable: true, dataTransfer: transfer }),
  );
  expect(view.getByRole("region", { name: "Confirm file transfer" }).query()).toBeNull();
  const local = new DataTransfer();
  row("README").dispatchEvent(
    new DragEvent("dragstart", { bubbles: true, cancelable: true, dataTransfer: local }),
  );
  local.items.add(new File(["outside"], "other.txt"));
  row("src").dispatchEvent(
    new DragEvent("drop", { bubbles: true, cancelable: true, dataTransfer: local }),
  );
  expect(view.getByRole("region", { name: "Confirm file transfer" }).query()).toBeNull();
});

const entry = (tree: string, path: string) =>
  document.querySelector<HTMLElement>(`#${tree}-tree [data-file-path="${path}"]`)!;

it("accepts a real drag in its source tree and refuses it on another host", async () => {
  const a = await fixture();
  const b = await fixture();
  const mutateA = vi.spyOn(a.client, "mutate");
  const mutateB = vi.spyOn(b.client, "mutate");
  const view = await render(
    <>
      <div id="source-tree">
        <Inspector {...a} project={project} visible />
      </div>
      <div id="other-tree">
        <Inspector {...b} project={{ ...project, host: "another-host" }} visible />
      </div>
    </>,
  );
  await vi.waitFor(() => expect(entry("other", "src")).not.toBeNull());
  const transfer = new DataTransfer();
  const send = (target: HTMLElement, type: string) =>
    target.dispatchEvent(
      new DragEvent(type, { bubbles: true, cancelable: true, dataTransfer: transfer }),
    );
  send(entry("source", "README"), "dragstart");
  expect(transfer.types).toContain("application/x-tauminus-inspector");
  send(entry("other", "src"), "drop");
  expect(view.getByRole("region", { name: "Confirm file transfer" }).query()).toBeNull();
  send(entry("source", "src"), "drop");
  await expect.element(view.getByRole("region", { name: "Confirm file transfer" })).toBeVisible();
  expect(mutateA).not.toHaveBeenCalled();
  expect(mutateB).not.toHaveBeenCalled();
});

it.each(["copy", "rename"] as const)(
  "keeps delayed %s errors with the operation after filtering",
  async (kind) => {
    const f = await fixture();
    const view = await render(<Inspector {...f} project={project} visible />);
    await vi.waitFor(() => expect(row("README")).not.toBeNull());
    let reject!: (error: Error) => void;
    const mutate = vi.spyOn(f.client, "mutate").mockImplementationOnce(
      () =>
        new Promise((_, fail) => {
          reject = fail;
        }),
    );
    if (kind === "copy") {
      await view.getByRole("button", { name: "Actions for README" }).click();
      await view.getByRole("menuitem", { name: "Copy", exact: true }).click();
      await view.getByRole("button", { name: "Actions for src" }).click();
      await view.getByRole("menuitem", { name: "Paste", exact: true }).click();
      await view.getByRole("button", { name: "Confirm", exact: true }).click();
    } else {
      row("README").focus();
      await userEvent.keyboard("{F2}");
      await view.getByRole("textbox", { name: "Rename" }).fill("target");
      await userEvent.keyboard("{Enter}");
    }
    await vi.waitFor(() => expect(mutate).toHaveBeenCalledTimes(1));
    await view.getByRole("button", { name: "Project folder actions" }).click();
    await expect
      .element(view.getByRole("menuitem", { name: /New folder/ }))
      .toHaveAttribute("aria-disabled", "true");
    await userEvent.keyboard("{Escape}");
    await view.getByRole("textbox", { name: "Filter listed files" }).fill("only-unrelated-paths");
    reject(new Error("Host refused operation."));
    await expect.element(view.getByRole("alert")).toHaveTextContent("Host refused operation.");
    expect(document.querySelector('[aria-label="New folder"]')).toBeNull();
    const owner = view
      .getByRole("alert")
      .element()
      .closest('form, section[aria-label="Confirm file transfer"]');
    expect(owner?.textContent).toContain("/work/README");
    await view.rerender(<Inspector {...f} project={{ ...project, id: "other" }} visible />);
    await expect.element(view.getByRole("alert")).not.toBeInTheDocument();
  },
);

it("drops a numbered destination when the project host changes before confirmation", async () => {
  const f = await fixture();
  await f.files.create("p", "src/README", "file");
  const mutate = vi.spyOn(f.client, "mutate");
  const view = await render(<Inspector {...f} project={project} visible />);
  await vi.waitFor(() => expect(row("src")).not.toBeNull());
  await userEvent.click(row("src"));
  await vi.waitFor(() => expect(row("src/README")).not.toBeNull());
  await userEvent.click(row("README").querySelector("button")!);
  await view.getByRole("menuitem", { name: "Copy", exact: true }).click();
  await view.getByRole("button", { name: "Actions for src", exact: true }).click();
  await view.getByRole("menuitem", { name: "Paste", exact: true }).click();
  await view.getByRole("button", { name: "Keep both" }).click();
  await expect.element(view.getByText("To /work/src/README (1)", { exact: true })).toBeVisible();
  await view.rerender(
    <Inspector {...f} project={{ ...project, host: "different-host" }} visible />,
  );
  await expect
    .element(view.getByRole("button", { name: "Confirm", exact: true }))
    .not.toBeInTheDocument();
  expect(mutate).not.toHaveBeenCalled();
});

it("opens a file in the editor, and answers the editor's Reveal in tree and View diff", async () => {
  const f = await fixture();
  const editor = new EditorStore();
  const inspector = (visible: boolean) => (
    <div style={{ height: 600, width: 340 }}>
      <Inspector {...f} project={project} visible={visible} editor={editor} />
    </div>
  );
  const view = await render(inspector(true));
  await vi.waitFor(() => expect(row("src")).not.toBeNull());
  row("src").focus();
  await userEvent.keyboard("{ArrowRight}");
  await vi.waitFor(() => expect(row("src/a.txt")).not.toBeNull());
  row("src/a.txt").focus();
  await userEvent.keyboard("{Enter}");
  await vi.waitFor(() => expect(editor.getSnapshot().docs.get("p")?.body.kind).toBe("text"));
  expect(editor.getSnapshot().docs.get("p")).toMatchObject({
    path: "src/a.txt",
    projectName: "Work",
    host: "This computer",
  });
  expect(f.client.read).toHaveBeenCalledWith("p", "src/a.txt", {
    host: null,
    root: "/work",
    context: "test",
  });
  expect(document.querySelector('textarea[aria-label="Read-only file contents"]')).toBeNull();

  // View diff offers only tracked changes, once Git status is read.
  const navigator = () => editor.getSnapshot().navigators.get("p");
  expect(navigator()?.changed.size).toBe(0);
  await view.getByRole("button", { name: "Refresh", exact: true }).click();
  await vi.waitFor(() => expect([...(navigator()?.changed ?? [])]).toEqual(["src/a.txt"]));
  navigator()?.diff("src/a.txt");
  await vi.waitFor(() =>
    expect(f.shell.workspace.activeTab?.diff).toMatchObject({
      path: "src/a.txt",
      scope: "head",
      editorPath: "src/a.txt",
    }),
  );

  row("src").focus();
  await userEvent.keyboard("{ArrowLeft}");
  await vi.waitFor(() => expect(row("src/a.txt")).toBeNull());
  navigator()?.reveal("src/a.txt");
  await vi.waitFor(() => expect(document.activeElement).toBe(row("src/a.txt")));

  // A hidden Inspector reveals nothing: the editor says so on its button.
  await view.rerender(inspector(false));
  expect(navigator()).toBeUndefined();
  await view.unmount();
});

it("keeps the dirty editor and its selection when inspecting a conflicted POSIX path", async () => {
  const f = await fixture();
  const editor = new EditorStore();
  const local = { ...project, path: "/repo/team\\dev" };
  vi.spyOn(f.shell.projects, "getSnapshot").mockReturnValue({ status: "ready", projects: [local] });
  const status = await f.git.status("p", "manual");
  const file = "src/a.txt";
  const literal = "team\\dev/" + file;
  const sibling = "team/dev/" + file;
  f.gitStatus.mockResolvedValue({
    ...status,
    repoRoot: "/repo",
    entries: [
      { path: literal, origPath: null, exactPath: true, staged: false, state: "modified" },
      { path: sibling, origPath: null, exactPath: true, staged: false, state: "modified" },
    ],
  });
  const diff = vi.spyOn(f.git, "diff").mockImplementation(async (_project, path, scope) => ({
    path,
    origPath: null,
    content: {
      kind:
        path === literal && (scope === "tabHead" || scope === "unstaged") ? "conflicted" : "empty",
    },
  }));
  const place = { host: null, project: local.id, kind: "terminal" } as const;
  f.shell.workspace.newTab(place);
  const opener = f.shell.workspace.activeTab!.id;
  const view = await render(
    <div style={{ width: 1500, height: 800 }}>
      <Root shell={f.shell} inspector={f.store} editor={editor} />
    </div>,
  );
  editor.open({
    projectId: "p",
    projectName: local.name,
    host: "This computer",
    hostId: null,
    scope: { host: null, root: local.path, context: "test" },
    files: f.client,
    path: file,
  });
  const textbox = view.getByRole("textbox", { name: "Edit " + file });
  await expect.element(textbox).toBeVisible();
  await textbox.click();
  await userEvent.keyboard("dirty text{ArrowLeft}");
  const node = textbox.element();
  if (!(node instanceof HTMLElement)) throw new Error("Missing editor element");
  const { EditorView } = await import("@codemirror/view");
  const mounted = EditorView.findFromDOM(node)!;
  const selection = mounted.state.selection.main.head;
  const doc = editor.getSnapshot().docs.get("p");
  expect(doc?.dirty).toBe(true);
  // Open through the editor, then the Files menu, then Changes.
  await view.getByRole("button", { name: "Refresh", exact: true }).click();
  await vi.waitFor(() =>
    expect(editor.getSnapshot().navigators.get("p")?.changed.has(file)).toBe(true),
  );
  editor.getSnapshot().navigators.get("p")!.diff(file);
  const conflict = view.getByText("Conflict: edit the file to remove the markers, then stage.");
  await expect.element(conflict).toBeVisible();
  expect(node.closest("[hidden]")).toBeTruthy();
  const closeDiff = () => f.shell.workspace.closeTab(f.shell.workspace.activeTab!.id);
  closeDiff();
  await expect.element(textbox).toBeVisible();
  expect(textbox.element()).toBe(node);
  expect(mounted.state.selection.main.head).toBe(selection);
  expect(mounted.state.doc.toString()).toContain("dirty text");
  await userEvent.click(row("src"));
  await vi.waitFor(() => expect(row(file)).not.toBeNull());
  row(file).focus();
  await userEvent.keyboard("{Shift>}{F10}{/Shift}");
  await view.getByRole("menuitem", { name: "Open diff", exact: true }).click();
  await expect.element(conflict).toBeVisible();
  await view.getByRole("button", { name: "Open file", exact: true }).click();
  await expect.element(textbox).toBeVisible();
  expect(textbox.element()).toBe(node);
  expect(EditorView.findFromDOM(node)).toBe(mounted);
  closeDiff();
  await view.getByRole("tab", { name: "Changes", exact: true }).click();
  await view.getByTitle(literal, { exact: true }).click();
  await expect.element(conflict).toBeVisible();
  expect(f.shell.workspace.activeTab?.diff?.editorPath).toBe(file);
  await view.getByTitle(sibling, { exact: true }).click();
  expect(f.shell.workspace.activeTab?.diff?.editorPath).toBeUndefined();
  await expect
    .element(view.getByText("No working tree changes. It matches the index."))
    .toBeVisible();
  f.shell.workspace.activateTab(opener);
  await expect.element(textbox).toBeVisible();
  expect(mounted.state.selection.main.head).toBe(selection);
  const { undo } = await import("@codemirror/commands");
  expect(undo(mounted)).toBe(true);
  expect(mounted.state.doc.toString()).not.toContain("dirty text");
  expect(editor.getSnapshot().docs.get("p")?.generation).toBe(doc?.generation);
  expect(editor.getSnapshot().asking).toBeUndefined();
  expect(
    diff.mock.calls
      .filter(([, path]) => path === literal)
      .map(([, , scope]) => scope)
      .includes("tabHead"),
  ).toBe(true);
});
