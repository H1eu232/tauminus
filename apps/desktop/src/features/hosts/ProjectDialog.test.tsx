// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import "@/app/styles.css";

import { afterEach, describe, expect, it } from "vitest";
import { page, userEvent } from "vitest/browser";
import { render } from "vitest-browser-react";

import { AppShell } from "@/app/shell.ts";
import { fakeSessionsOver } from "@/ipc/fake.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import { fakeLayout } from "@/ipc/fake-layout.ts";
import { type FakeFolder, type FakeProjects, fakeProjects } from "@/ipc/fake-projects.ts";
import { fakeVault } from "@/ipc/fake-vault.ts";
import { paneIds } from "@/features/workspace/layout.ts";
import { fakeWorkspace } from "@/ipc/fake-workspace.ts";
import { type ProjectView, type ProjectsClient, SessionCommandError } from "@/ipc/index.ts";

import { HostsPanel } from "./HostsPanel.tsx";
import { ProjectDialog, type ProjectDialogMode, TELNET_NO_FOLDERS } from "./ProjectDialog.tsx";
import { hostKey } from "./tree-state.ts";

const shells: AppShell[] = [];
afterEach(() => {
  for (const made of shells.splice(0)) made.dispose();
  localStorage.removeItem("tauminus.e2e.workspace");
});

interface Options {
  /** More folders, on This computer (`null`) or on web (`"web"`). */
  folders?: (web: string) => FakeFolder[];
  /** web writes Windows paths. */
  windows?: boolean;
  /** web cannot be reached. */
  down?: boolean;
  /** web's login asks for a password. */
  password?: boolean;
  /** Collects the folder each local shell starts in. */
  started?: (string | null)[];
  /** Wraps the projects client, such as to hold its answers. */
  wrap?: (client: ProjectsClient) => ProjectsClient;
  /** Counts each session close. */
  closes?: { count: number };
}

interface Setup {
  app: AppShell;
  projects: FakeProjects;
  web: string;
  telnet: string;
  api: ProjectView;
}

/** This computer at /home/me, host web with project api at /srv/api, and a Telnet host. */
async function setup(options: Options = {}): Promise<Setup> {
  const hosts = fakeHosts();
  await hosts.saveHost({ label: "web", address: "web.test", tags: [] });
  await hosts.saveHost({ label: "switch", address: "switch.test", tags: [], protocol: "telnet" });
  const listed = (await hosts.list()).hosts;
  const web = listed.find((h) => h.label === "web")?.id ?? "";
  const telnet = listed.find((h) => h.label === "switch")?.id ?? "";
  const root = options.windows ? "C:\\Srv" : "/srv";
  const projects = fakeProjects({
    home: "/home/me",
    folders: [
      { host: null, path: "/home/me" },
      { host: null, path: "/home/me/code/app" },
      { host: null, path: "/home/me/code/web" },
      { host: web, path: options.windows ? "C:\\Srv\\api" : "/srv/api" },
      { host: web, path: options.windows ? "C:\\Srv\\App" : "/srv/app" },
      ...(options.folders?.(web) ?? []),
    ],
    hosts: () => [web, telnet],
    homes: { [web]: root },
    ...(options.windows && { windowsHosts: [web] }),
  });
  const started = options.started;
  const { added: api } = await projects.add({
    host: web,
    path: options.windows ? "C:\\Srv\\api" : "/srv/api",
    name: "api",
  });
  if (options.down) projects.setReachable(web, false);
  if (options.password) projects.requirePassword(web);
  const over = fakeSessionsOver(projects);
  const sessions: typeof over = started
    ? {
        ...over,
        async open(spec, size, events) {
          if (spec.kind === "local") started.push(projects.shellFolder(spec.project));
          return over.open(spec, size, events);
        },
      }
    : over;
  const closes = options.closes;
  const app = new AppShell({
    sessions: closes
      ? {
          ...sessions,
          async open(spec, size, events) {
            const session = await sessions.open(spec, size, events);
            const close = session.close.bind(session);
            session.close = async () => {
              closes.count += 1;
              await close();
            };
            return session;
          },
        }
      : sessions,
    projects: options.wrap ? options.wrap(projects) : projects,
    hosts,
    layout: fakeLayout(),
    vault: fakeVault(),
    userAgent: "test",
    storage: localStorage,
    root: document.documentElement,
    clipboard: undefined,
  });
  shells.push(app);
  await app.hosts.load();
  await app.restoreWorkspace(fakeWorkspace());
  await Promise.all([app.projects.load(), app.tree.load()]);
  return { app, projects, web, telnet, api };
}

async function open(app: AppShell, mode: ProjectDialogMode, closed: string[] = []) {
  return render(<ProjectDialog shell={app} mode={mode} onClose={() => closed.push("closed")} />);
}

const pathField = () => page.getByRole("textbox", { name: "Folder" });
const nameField = () => page.getByRole("textbox", { name: "Name" });
const folders = (path: string) => page.getByRole("listbox", { name: `Folders in ${path}` });
const option = (name: string) => page.getByRole("option", { name, exact: true });
const add = () => page.getByRole("button", { name: "Add project", exact: true });

describe("ProjectDialog", () => {
  it("names a project after the folder it picks, and keeps a name the user typed", async () => {
    const { app } = await setup();
    await open(app, { kind: "add", host: null });
    await expect.element(folders("/home/me")).toBeVisible();
    await option("code").dblClick();
    await option("app").click();
    await expect.element(pathField()).toHaveValue("/home/me/code/app");
    await expect.element(nameField()).toHaveValue("app");
    await nameField().fill("Shop");
    await option("web").click();
    await expect.element(pathField()).toHaveValue("/home/me/code/web");
    await expect.element(nameField()).toHaveValue("Shop");
  });

  it("names a project on a Windows host after its last folder", async () => {
    const { app, web } = await setup({ windows: true });
    await open(app, { kind: "add", host: web });
    await expect.element(folders("C:\\Srv")).toBeVisible();
    await option("App").click();
    await expect.element(pathField()).toHaveValue("C:\\Srv\\App");
    await expect.element(nameField()).toHaveValue("App");
    await expect
      .element(pathField())
      .toHaveAccessibleDescription("Folder found on web and readable");
  });

  it("shows each path error at the path field, with Open it for a folder in use", async () => {
    const { app, web, api } = await setup();
    const closed: string[] = [];
    await open(app, { kind: "add", host: web }, closed);
    await expect.element(folders("/srv")).toBeVisible();
    await pathField().fill("/srv/nope");
    await expect.element(pathField()).toHaveAccessibleDescription("the folder does not exist");
    await pathField().fill("srv/app");
    await expect
      .element(pathField())
      .toHaveAccessibleDescription("Use a full path such as /srv/app");
    await pathField().fill("");
    await expect.element(pathField()).toHaveAccessibleDescription("Enter a folder path");
    await expect.element(add()).toHaveAttribute("aria-disabled", "true");
    await pathField().fill("/srv/api/");
    await expect
      .element(pathField())
      .toHaveAccessibleDescription("api already uses this folder on web. Open it");
    await expect.element(add()).toHaveAttribute("aria-disabled", "true");
    await page.getByRole("button", { name: "Open it" }).click();
    expect(closed).toEqual(["closed"]);
    expect(app.getState().pickedProject).toBe(api.id);
    expect(app.tree.getSnapshot().isOpen(hostKey(web))).toBe(true);
  });

  it("says a host that is not connected cannot be checked or browsed, and reconnects", async () => {
    const { app, web, projects } = await setup({ down: true });
    await open(app, { kind: "add", host: web });
    const reconnect = page.getByRole("button", { name: "Reconnect" });
    await expect.element(reconnect).toBeVisible();
    await expect
      .element(page.getByText(/^Cannot browse folders on web: /u))
      .toHaveAttribute("role", "alert");
    await pathField().fill("/srv/app");
    await expect
      .element(pathField())
      .toHaveAccessibleDescription(/^Cannot check the folder: web is not connected \(/u);
    projects.setReachable(web, true);
    await reconnect.click();
    await expect.element(folders("/srv")).toBeVisible();
    await expect.element(option("app")).toBeVisible();
  });

  it("reconnects a host whose login asks for a password, then lists and checks again", async () => {
    const { app, web, projects } = await setup({ password: true });
    await open(app, { kind: "add", host: web });
    await expect
      .element(page.getByText(/^Cannot browse folders on web: /u))
      .toHaveAttribute("role", "alert");
    await pathField().fill("/srv/app");
    await expect
      .element(pathField())
      .toHaveAccessibleDescription(/^Cannot check the folder: web is not connected/u);
    // Browsing and checking never asked: only Reconnect does.
    expect(projects.prompts()).toHaveLength(0);

    await page.getByRole("button", { name: "Reconnect" }).click();
    const password = page.getByLabelText("Password", { exact: true });
    await expect.element(password).toBeVisible();
    await userEvent.keyboard("{Escape}");
    await expect
      .element(page.getByText("Cannot browse folders on web: the login was cancelled"))
      .toBeVisible();
    await expect.element(page.getByRole("dialog", { name: "Add project" })).toBeVisible();

    await page.getByRole("button", { name: "Reconnect" }).click();
    await password.fill("secret");
    await userEvent.keyboard("{Enter}");
    await expect.element(folders("/srv")).toBeVisible();
    await expect.element(option("app")).toBeVisible();
    expect(projects.prompts()).toEqual([
      { kind: "password", endpoint: `ops@${web}` },
      { kind: "password", endpoint: `ops@${web}` },
    ]);
    await expect
      .element(pathField())
      .toHaveAccessibleDescription("Folder found on web and readable");
  });

  it("calls a slow host slow, offers Try again, and never Reconnect", async () => {
    const { app, web, projects } = await setup();
    projects.setSlow(web, true);
    await open(app, { kind: "add", host: web });
    await expect
      .element(page.getByText("Cannot list folders on web: the host did not answer in time"))
      .toHaveAttribute("role", "alert");
    await expect.element(page.getByRole("button", { name: "Reconnect" })).not.toBeInTheDocument();
    await pathField().fill("/srv/app");
    await expect
      .element(pathField())
      .toHaveAccessibleDescription(
        "Cannot check the folder: web did not answer in time. Edit the path to try again",
      );
    projects.setSlow(web, false);
    await page.getByRole("button", { name: "Try again" }).click();
    await expect.element(folders("/srv")).toBeVisible();
  });

  it("offers Try again, not Reconnect, when This computer cannot be listed", async () => {
    const { app } = await setup({
      wrap: (client) => ({
        ...client,
        browse: async () => {
          throw new SessionCommandError({ code: "unavailable", message: "no file system" });
        },
      }),
    });
    await open(app, { kind: "add", host: null });
    await expect
      .element(page.getByText("Cannot list folders on This computer: no file system"))
      .toBeVisible();
    await expect.element(page.getByRole("button", { name: "Try again" })).toBeVisible();
    await expect.element(page.getByRole("button", { name: "Reconnect" })).not.toBeInTheDocument();
  });

  it("keeps a path typed while a folder was still opening", async () => {
    const held = new Map<string, () => void>();
    const { app } = await setup({
      wrap: (client) => ({
        ...client,
        browse: async (host, path) => {
          const view = await client.browse(host, path);
          if (path === null) return view;
          return new Promise<typeof view>((resolve) => held.set(path, () => resolve(view)));
        },
      }),
    });
    await open(app, { kind: "add", host: null });
    await option("code").dblClick();
    await expect.poll(() => held.size).toBe(1);
    await pathField().fill("/home/me/code/web");
    held.get("/home/me/code")?.();
    await expect.element(folders("/home/me/code")).toBeVisible();
    await expect.element(pathField()).toHaveValue("/home/me/code/web");
    // Focus stays where the user typed, past the frame a row would take it.
    await new Promise((resolve) => requestAnimationFrame(() => setTimeout(resolve, 50)));
    await expect.element(pathField()).toHaveFocus();
    // Opening from the keyboard with focus still in the list keeps it there.
    option("app").element().focus();
    await userEvent.keyboard("{Enter}");
    await expect.poll(() => held.has("/home/me/code/app")).toBe(true);
    held.get("/home/me/code/app")?.();
    await expect.element(folders("/home/me/code/app")).toBeVisible();
    await expect.element(option("This folder")).toHaveFocus();
    await expect.element(pathField()).toHaveValue("/home/me/code/app");
  });

  it("names the project that uses the opened folder on its This folder row", async () => {
    const { app, web } = await setup();
    await open(app, { kind: "add", host: web });
    await option("api").dblClick();
    await expect.element(folders("/srv/api")).toBeVisible();
    await expect
      .element(option("This folder"))
      .toHaveAccessibleDescription("/srv/api (Project api)");
    await page.getByRole("button", { name: "Up one folder" }).click();
    await expect.element(folders("/srv")).toBeVisible();
    await expect.element(option("This folder")).toHaveAccessibleDescription("/srv");
  });

  it("shows hidden characters in a folder name as text", async () => {
    const { app } = await setup({
      folders: () => [{ host: null, path: "/home/me/invoice\u202Etxt.exe" }],
    });
    await open(app, { kind: "add", host: null });
    const row = option("invoice\\u{202E}txt.exe");
    await expect.element(row).toBeVisible();
    expect(row.element().textContent).not.toContain("\u202E");
  });

  it("counts the links a listing did not follow", async () => {
    const { app, projects } = await setup();
    projects.setLinksSkipped(null, "/home/me", 3);
    await open(app, { kind: "add", host: null });
    await expect
      .element(page.getByText("3 links were not followed. Type the path to use one."))
      .toBeVisible();
  });

  it("picks on click or Space, opens on double click or Enter, and goes up on Backspace", async () => {
    const { app, projects } = await setup();
    await open(app, { kind: "add", host: null });
    await expect.element(folders("/home/me")).toBeVisible();
    await expect.element(pathField()).toHaveFocus();
    await option("code").click();
    await expect.element(pathField()).toHaveValue("/home/me/code");
    await expect.element(option("code")).toHaveAttribute("aria-selected", "true");
    await option("code").dblClick();
    await expect.element(folders("/home/me/code")).toBeVisible();
    await expect.element(pathField()).toHaveValue("/home/me/code");
    await expect.element(option("This folder")).toHaveFocus();
    await userEvent.keyboard("{ArrowDown}");
    await expect.element(option("app")).toHaveFocus();
    await userEvent.keyboard(" ");
    await expect.element(pathField()).toHaveValue("/home/me/code/app");
    await userEvent.keyboard("{Enter}");
    await expect.element(folders("/home/me/code/app")).toBeVisible();
    await expect
      .element(page.getByText("No folders inside. Choose This folder, or go up."))
      .toBeVisible();
    await userEvent.keyboard("{Backspace}");
    await expect.element(folders("/home/me/code")).toBeVisible();
    await userEvent.keyboard("{Backspace}");
    await expect.element(folders("/home/me")).toBeVisible();
    await page.getByRole("button", { name: "Up one folder" }).click();
    await expect.element(folders("/home")).toBeVisible();
    expect(projects.browsed()).toEqual([
      ":/home/me",
      ":/home/me/code",
      ":/home/me/code/app",
      ":/home/me/code",
      ":/home/me",
      ":/home",
    ]);
  });

  it("will not pick or open a denied folder, and says why", async () => {
    const { app, projects } = await setup({
      folders: () => [{ host: null, path: "/home/me/locked", problem: "unreadable" }],
    });
    await open(app, { kind: "add", host: null });
    const locked = option("locked");
    await expect.element(locked).toHaveAttribute("aria-disabled", "true");
    await expect.element(locked).toHaveAccessibleDescription("permission denied");
    // Forced: the pointer still reaches a row marked disabled.
    await locked.click({ force: true });
    await locked.dblClick({ force: true });
    await expect.element(pathField()).toHaveValue("");
    locked.element().focus();
    await userEvent.keyboard("{Enter}");
    await userEvent.keyboard(" ");
    await expect.element(pathField()).toHaveValue("");
    expect(projects.browsed()).toEqual([":/home/me"]);
  });

  it("marks a folder the host refused to open as denied, with the host's reason", async () => {
    const { app } = await setup({
      wrap: (client) => ({
        ...client,
        browse: async (host, path) => {
          if (path === "/home/me/code") throw new Error("path: permission denied");
          return client.browse(host, path);
        },
      }),
    });
    await open(app, { kind: "add", host: null });
    await option("code").dblClick();
    await expect
      .element(page.getByRole("alert"))
      .toHaveTextContent("Cannot open /home/me/code: permission denied");
    await expect.element(folders("/home/me")).toBeVisible();
    await expect.element(option("code")).toHaveAttribute("aria-disabled", "true");
  });

  it("shows the first 5 000 folders of a huge folder and counts the rest", async () => {
    const many = Array.from({ length: 5003 }, (_, i) => ({
      host: null,
      path: `/home/me/big/d${String(i).padStart(4, "0")}`,
    }));
    const { app } = await setup({ folders: () => many });
    await open(app, { kind: "add", host: null });
    await option("big").dblClick();
    await expect.element(folders("/home/me/big")).toBeVisible();
    await expect
      .element(page.getByText("3 more folders are not shown. Type the path to use one."))
      .toBeVisible();
    expect(folders("/home/me/big").element().querySelectorAll('[role="option"]')).toHaveLength(
      5001,
    );
  });

  it("lands only the last listing asked for", async () => {
    const held = new Map<string, () => void>();
    const { app } = await setup({
      wrap: (client) => ({
        ...client,
        browse: async (host, path) => {
          const view = await client.browse(host, path);
          if (path === null) return view;
          return new Promise<typeof view>((resolve) => held.set(path, () => resolve(view)));
        },
      }),
    });
    await open(app, { kind: "add", host: null });
    await option("code").dblClick();
    await page.getByRole("button", { name: "Up one folder" }).click();
    await expect.poll(() => held.size).toBe(2);
    held.get("/home")?.();
    await expect.element(folders("/home")).toBeVisible();
    held.get("/home/me/code")?.();
    await new Promise((resolve) => setTimeout(resolve, 50));
    await expect.element(folders("/home")).toBeVisible();
    await expect.element(pathField()).toHaveValue("/home");
  });

  it("picks the host with the shared Select and disables Telnet hosts with a reason", async () => {
    const { app, projects, web } = await setup();
    await open(app, { kind: "add", host: null });
    const picker = page.getByRole("button", { name: "Host" });
    await expect.element(picker).toHaveAttribute("aria-haspopup", "listbox");
    await expect.element(picker).toHaveTextContent("This computer");
    await picker.click();
    const telnet = page.getByRole("option", { name: /^switch/u });
    await expect.element(telnet).toHaveAttribute("aria-disabled", "true");
    expect(telnet.element().textContent).toBe(`switch${TELNET_NO_FOLDERS}`);
    await page.getByRole("option", { name: "web" }).click();
    await expect.element(folders("/srv")).toBeVisible();
    expect(projects.browsed()).toEqual([":/home/me", `${web}:/srv`]);
  });

  it("does not list or check folders of a Telnet host", async () => {
    const { app, projects, telnet } = await setup();
    const before = projects.commandsRun();
    await open(app, { kind: "add", host: telnet });
    await expect.element(pathField()).toHaveAccessibleDescription(TELNET_NO_FOLDERS);
    await pathField().fill("/srv/app");
    await expect.element(add()).toHaveAttribute("aria-disabled", "true");
    await new Promise((resolve) => setTimeout(resolve, 400));
    expect(projects.browsed()).toEqual([]);
    expect(projects.commandsRun()).toBe(before);
  });

  it("asks before Escape drops a typed path, and closes at once when nothing was typed", async () => {
    const { app } = await setup();
    const closed: string[] = [];
    const screen = await open(app, { kind: "add", host: null }, closed);
    await expect.element(pathField()).toHaveFocus();
    await userEvent.keyboard("{Escape}");
    expect(closed).toEqual(["closed"]);
    await screen.unmount();
    await open(app, { kind: "add", host: null }, closed);
    await pathField().fill("/home/me/code");
    await userEvent.keyboard("{Escape}");
    await expect
      .element(page.getByRole("heading", { name: "Discard unsaved input?" }))
      .toBeVisible();
    expect(closed).toEqual(["closed"]);
    await page.getByRole("button", { name: "Keep editing" }).click();
    await expect.element(pathField()).toHaveValue("/home/me/code");
  });

  it("keeps the Add button off while the folder is being checked", async () => {
    const { app } = await setup();
    await open(app, { kind: "add", host: null });
    await pathField().fill("/home/me/code");
    await expect.element(pathField()).toHaveAccessibleDescription("Checking…");
    await expect.element(add()).toHaveAttribute("aria-disabled", "true");
    await expect
      .element(pathField())
      .toHaveAccessibleDescription("Folder found on This computer and readable");
    await expect.element(add()).not.toHaveAttribute("aria-disabled");
  });

  it("changes a project's path and leaves its open tabs running", async () => {
    const closes = { count: 0 };
    const { app, api } = await setup({ closes });
    expect(app.newTerminalIn(api).ok).toBe(true);
    const tabs = app.workspace.getSnapshot().tabs.map((t) => t.id);
    const closed: string[] = [];
    await open(app, { kind: "path", project: api }, closed);
    await expect
      .element(page.getByRole("dialog", { name: "Change path of api" }))
      .toHaveAccessibleDescription("Open tabs keep running in their current folder.");
    await expect.element(folders("/srv")).toBeVisible();
    await expect.element(pathField()).toHaveValue("/srv/api");
    const save = page.getByRole("button", { name: "Save" });
    await expect.element(save).toHaveAccessibleDescription("Choose another folder");
    await option("app").click();
    await expect.element(save).not.toHaveAttribute("aria-disabled");
    await save.click();
    expect(closed).toEqual(["closed"]);
    const moved = app.projects.getSnapshot().projects.find((p) => p.id === api.id);
    expect(moved?.path).toBe("/srv/app");
    expect(app.workspace.getSnapshot().tabs.map((t) => t.id)).toEqual(tabs);
    expect(closes.count).toBe(0);
  });

  it("changes the path of a project with a shell open, which stays in its folder", async () => {
    const started: (string | null)[] = [];
    const closes = { count: 0 };
    const { app } = await setup({ started, closes });
    const { added: local } = await app.projects.add({
      host: null,
      path: "/home/me/code/app",
      name: "app",
    });
    const project = app.projects.getSnapshot().projects.find((p) => p.id === local.id);
    if (!project) throw new Error("no project");
    expect(app.newTerminalIn(project).ok).toBe(true);
    const tab = app.workspace.getSnapshot().tabs.find((t) => t.project === local.id);
    if (!tab) throw new Error("no tab");
    const terminal = app.workspace.terminal(paneIds(tab.root)[0] ?? "");
    if (!terminal) throw new Error("no terminal");
    const host = document.createElement("div");
    document.body.append(host);
    terminal.attach(host);
    await expect.poll(() => terminal.getStatus().kind).toBe("running");
    expect(started).toEqual(["/home/me/code/app"]);
    await open(app, { kind: "path", project });
    await option("web").click();
    await page.getByRole("button", { name: "Save" }).click();
    expect(app.projects.getSnapshot().projects.find((p) => p.id === local.id)?.path).toBe(
      "/home/me/code/web",
    );
    // The shell was not started again in the new folder: it runs where it began.
    await new Promise((resolve) => setTimeout(resolve, 50));
    expect(started).toEqual(["/home/me/code/app"]);
    expect(closes.count).toBe(0);
    expect(terminal.getStatus().kind).toBe("running");
    expect(app.workspace.getSnapshot().tabs.find((t) => t.project === local.id)?.id).toBe(tab.id);
    host.remove();
  });

  it("renames a project", async () => {
    const { app, api } = await setup();
    const closed: string[] = [];
    await open(app, { kind: "rename", project: api }, closed);
    const save = page.getByRole("button", { name: "Save" });
    await expect.element(save).toHaveAccessibleDescription("The name is unchanged");
    await nameField().fill("billing");
    await save.click();
    expect(closed).toEqual(["closed"]);
    expect(app.projects.getSnapshot().projects.find((p) => p.id === api.id)?.name).toBe("billing");
  });
});

describe("Add project from the host tree", () => {
  it("selects the new project with no tabs and opens its host", async () => {
    const { app, web } = await setup();
    app.tree.setOpen(hostKey(web), false);
    await render(
      <div style={{ width: 280, height: 700, display: "flex", flexDirection: "column" }}>
        <HostsPanel shell={app} onConnect={() => {}} />
      </div>,
    );
    const opener = page.getByRole("button", { name: "More actions for web" });
    await opener.click();
    await page.getByRole("menuitem", { name: "Add project…" }).click();
    const dialog = page.getByRole("dialog", { name: "Add project" });
    await expect.element(dialog.getByRole("button", { name: "Host" })).toHaveTextContent("web");
    await option("app").click();
    await expect.element(add()).not.toHaveAttribute("aria-disabled");
    await add().click();
    await expect.element(dialog).not.toBeInTheDocument();
    const added = app.projects.getSnapshot().projects.find((p) => p.path === "/srv/app");
    expect(added?.name).toBe("app");
    expect(app.getState().pickedProject).toBe(added?.id);
    expect(app.tree.getSnapshot().isOpen(hostKey(web))).toBe(true);
    const row = page.getByRole("treeitem", { name: "app", exact: true });
    await expect.element(row).toHaveAttribute("aria-selected", "true");
    expect(
      app.workspace.getSnapshot().tabs.filter((t) => app.tabPlace(t).project === added?.id),
    ).toEqual([]);
    // The menu that opened the dialog is gone: the tree takes focus back.
    await expect
      .poll(() =>
        page
          .getByRole("complementary", { name: "Hosts" })
          .element()
          .contains(document.activeElement),
      )
      .toBe(true);
  });

  it("returns focus to the + button when the dialog closes", async () => {
    const { app } = await setup();
    await render(
      <div style={{ width: 280, height: 700, display: "flex", flexDirection: "column" }}>
        <HostsPanel shell={app} onConnect={() => {}} />
      </div>,
    );
    const plus = page.getByRole("button", { name: "Add project on web" });
    await plus.click();
    await expect.element(pathField()).toHaveFocus();
    await userEvent.keyboard("{Tab}{Tab}{Tab}{Tab}{Tab}{Tab}{Tab}{Tab}{Tab}{Tab}");
    expect(page.getByRole("dialog").element().contains(document.activeElement)).toBe(true);
    await page.getByRole("button", { name: "Cancel" }).click();
    await expect.element(plus).toHaveFocus();
  });
});
