// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// The host tree and saved hosts against the in-memory stores in
// `src/ipc/fake-hosts.ts` and `src/ipc/fake-projects.ts`. The fake
// ~/.ssh/config names prompt.test, kbd.test and changed.test, the fake SSH
// hosts in `src/ipc/fake.ts`.

import { type Locator, type Page, expect, test } from "@playwright/test";
import { GROUPS, HOSTS, TEN_HOSTS } from "./fixtures/index.ts";
import { dialogs, frame, palette as palettePage } from "./pages/index.ts";

const sidebar = (page: Page) => frame(page).sidebar;
const focusedScreen = (page: Page) => frame(page).focusedScreen;

async function importConfig(page: Page) {
  await frame(page).importSshConfig();
  await expect(page.getByText("Imported 3 hosts. Connect to run preflight.")).toBeVisible();
}

/**
 * Saves a host through Add host, then sets its group and tags in Edit host.
 * A host in a group with no user of its own inherits the group's.
 */
async function newHost(
  page: Page,
  fields: { name: string; address: string; user?: string; group?: string; tags?: string },
) {
  const { name, address, user } = fields;
  await frame(page).addHost({ name, address, ...(user && { user }) });
  if (!fields.group && !fields.tags) return;
  const dialog = await frame(page).editHost(name);
  if (fields.group) {
    await dialog.getByRole("combobox", { name: "Group" }).selectOption({ label: fields.group });
    if (!user) await dialog.getByLabel("User (blank inherits)").fill("");
  }
  if (fields.tags) await dialog.getByLabel("Tags (comma-separated)").fill(fields.tags);
  await dialog.getByRole("button", { name: "Save" }).click();
  await frame(page).closeHostTools();
}

/** Answers the host key and password prompts of a fake SSH host. */
async function signIn(page: Page, login: string) {
  await dialogs(page).trustOnce.click();
  const password = dialogs(page).named(`Password for ${login}`);
  await password.getByLabel("Password", { exact: true }).fill("secret");
  await password.getByLabel("Password", { exact: true }).press("Enter");
}

/** The port the host's edit form shows for a saved host. */
async function portOf(page: Page, name: string): Promise<Locator> {
  return (await frame(page).editHost(name)).getByLabel("Port", { exact: true });
}

async function connectProd(page: Page) {
  await newHost(page, { name: "db", address: "prompt.test", user: "ops", tags: "prod" });
  await expect(frame(page).host("db").getByText("prod", { exact: true })).toBeVisible();
  await frame(page).connectHost("db");
  await signIn(page, "ops@prompt.test");
  await expect(focusedScreen(page)).toContainText("Welcome to prompt.test");
}

test.describe("saved hosts", () => {
  test.beforeEach(async ({ page }) => {
    await page.goto("/");
    await expect(focusedScreen(page)).toContainText("$");
  });

  test("the first-launch hint imports ~/.ssh/config", async ({ page }) => {
    const hint = page.getByRole("region", { name: "Getting started" });
    await hint.getByRole("button", { name: "Import from ~/.ssh/config" }).click();
    // Add host opens on the list of ~/.ssh/config, where the hosts are chosen.
    await expect(
      frame(page).addHostDialog.getByRole("tab", { name: "Import from SSH config" }),
    ).toHaveAttribute("aria-selected", "true");
    await frame(page).importListedSshConfig();
    await expect(page.getByText("Imported 3 hosts. Connect to run preflight.")).toBeVisible();
    await Promise.all(
      ["prompt", "kbd", "changed"].map((name) => expect(frame(page).host(name)).toBeVisible()),
    );
    const prompt = frame(page).host("prompt");
    await prompt.focus();
    await expect(prompt).toBeFocused();
    await expect(prompt).toHaveAccessibleDescription("Connecting");
  });

  test("imports another client's sessions in Add host and from the palette", async ({ page }) => {
    await frame(page).addHostButton.click();
    const dialog = frame(page).addHostDialog;
    await dialog.getByRole("tab", { name: "File or cloud" }).click();
    await dialog.getByRole("button", { name: "MobaXterm (.ini, .mxtsessions)…" }).click();
    const report = "Imported 1 host from MobaXterm; skipped 1: desk (a RDP session, not SSH)";
    await expect(dialog.getByRole("alert")).toHaveText(report);
    await expect(sidebar(page).getByRole("status")).toHaveText(report);
    await dialog.getByRole("button", { name: "Done", exact: true }).click();
    await expect(dialog).toHaveCount(0);
    await expect(frame(page).host("moba-web")).toBeVisible();

    // Again from the palette: the host is already saved.
    await page.keyboard.press("Control+Shift+P");
    const input = palettePage(page).input;
    await input.fill("Import hosts from SecureCRT");
    await input.press("Enter");
    await expect(sidebar(page).getByRole("status")).toHaveText(
      /skipped 2: .*moba-web \(already saved\)/,
    );
  });

  test("imports a cloud account after showing what would change", async ({ page }) => {
    await frame(page).addHostButton.click();
    const dialog = frame(page).addHostDialog;
    await dialog.getByRole("tab", { name: "File or cloud" }).click();
    await dialog.getByRole("button", { name: "Provider" }).click();
    await page.getByRole("option", { name: "DigitalOcean (doctl)" }).click();
    await dialog.getByRole("button", { name: "List" }).click();
    await expect(dialog.getByText("web-1 203.0.113.7 (nyc3)")).toBeVisible();
    // Listing saves nothing.
    await expect(frame(page).host("web-1")).toHaveCount(0);
    await dialog.getByRole("button", { name: "Import", exact: true }).click();
    await expect(dialog).toHaveCount(0);
    await expect(sidebar(page).getByRole("status")).toHaveText(
      /^Imported 2 hosts from DigitalOcean; skipped 1: meta/,
    );
    await expect(frame(page).host("web-1")).toBeVisible();
  });

  test("connects to a saved host through its prompts", async ({ page }) => {
    await importConfig(page);
    await frame(page).connectHost("prompt");
    await signIn(page, "alice@prompt.test");
    await expect(focusedScreen(page)).toContainText("Welcome to prompt.test");
    await expect(frame(page).tab({ name: /^prompt/ })).toHaveAttribute("aria-selected", "true");
  });

  test("searches by any field and connects to the best match with Enter", async ({ page }) => {
    await importConfig(page);
    const search = sidebar(page).getByRole("searchbox", { name: "Search hosts" });
    await search.fill("bob");
    // The tree narrows to the one host whose user matches; This computer does not match.
    await expect(frame(page).hostTree.locator('[aria-level="1"]')).toHaveCount(1);
    await expect(frame(page).host("kbd")).toBeVisible();
    await search.press("Enter");
    await expect(dialogs(page).named("New host: kbd.test")).toBeVisible();
    await page.getByRole("button", { name: "Cancel" }).click();

    await search.fill("nothing-like-this");
    await expect(sidebar(page)).toContainText("No host matches.");
    await search.press("Escape");
    await expect(frame(page).hostTree.locator('[aria-level="1"]')).toHaveCount(4);
  });

  test("adds and edits a host", async ({ page }) => {
    await newHost(page, { name: "web", address: "web.internal", user: "deploy" });
    await expect(frame(page).host("web")).toBeVisible();

    const port = await portOf(page, "web");
    await port.fill("2222");
    await dialogs(page).hostTools.getByRole("button", { name: "Save" }).click();
    await frame(page).closeHostTools();
    await expect(await portOf(page, "web")).toHaveValue("2222");
  });

  test("a host inherits its group's user until it sets its own", async ({ page }) => {
    await frame(page).sidebarAction("New group");
    const groupForm = dialogs(page).hostTools;
    await expect(groupForm.getByRole("heading", { name: "New group" })).toBeVisible();
    await groupForm.getByLabel("Name", { exact: true }).fill("prod");
    await groupForm.getByLabel("User", { exact: true }).fill("ops");
    await groupForm.getByRole("button", { name: "Save" }).click();
    await frame(page).closeHostTools();

    await newHost(page, { name: "db", address: "prompt.test", group: "prod" });
    await frame(page).connectHost("db");
    await signIn(page, "ops@prompt.test");
    await expect(focusedScreen(page)).toContainText("Welcome to prompt.test");

    // Removing the group keeps the host, and its menu no longer offers the group.
    await frame(page).hostAction("db", "Edit group");
    const edit = dialogs(page).hostTools;
    await expect(edit.getByRole("heading", { name: "Edit group prod" })).toBeVisible();
    await edit.getByRole("button", { name: "Delete", exact: true }).click();
    await edit.getByRole("button", { name: "Confirm delete" }).click();
    await frame(page).closeHostTools();
    await expect(frame(page).host("db")).toBeVisible();
    const menu = await frame(page).openHostMenu("db");
    await expect(menu.getByRole("menuitem", { name: "Edit group" })).toHaveCount(0);
    await page.keyboard.press("Escape");
  });

  test("deleting a host takes a second click", async ({ page }) => {
    await newHost(page, { name: "temp", address: "temp.internal" });
    const dialog = await frame(page).editHost("temp");
    await dialog.getByRole("button", { name: "Delete", exact: true }).click();
    await expect(dialog.getByRole("button", { name: "Confirm delete" })).toBeVisible();
    await dialog.getByRole("button", { name: "Confirm delete" }).click();
    await expect(frame(page).host("temp")).toHaveCount(0);
  });

  test("the sidebar toggles and remembers its state", async ({ page }) => {
    await frame(page).focusedPane.click();
    await page.keyboard.press("Control+Shift+H");
    await expect(sidebar(page)).toHaveCount(0);
    await page.reload();
    await expect(focusedScreen(page)).toContainText("$");
    await expect(sidebar(page)).toHaveCount(0);
    await page.keyboard.press("Control+Shift+H");
    await expect(sidebar(page)).toBeVisible();
  });

  test("marks a prod host's pane and tab, and asks before a dangerous command", async ({
    page,
  }) => {
    await connectProd(page);
    await expect(frame(page).focusedPane).toHaveAttribute("data-guarded", "true");
    const strip = frame(page).tab({ name: "db", exact: true });
    await expect(strip).toBeVisible();
    // The strip's tab says prod too, by text and by name.
    await expect(strip).toHaveAccessibleDescription(
      "Production host, commands are checked before they run",
    );
    await expect(strip.getByText("prod", { exact: true })).toBeVisible();
    // The work area's 2 px line marks production; no pane gets a frame.
    const line = page.getByTestId("prod-line");
    await expect(line).toBeVisible();
    expect((await line.boundingBox())?.height).toBe(2);
    await expect(page.getByTestId("prod-status")).toHaveCount(0);
    expect(await frame(page).focusedPane.evaluate((pane) => getComputedStyle(pane).boxShadow)).toBe(
      "none",
    );
    // The connection sits under its saved host, prod tag in sight, and not under Home.
    const tree = frame(page).hostTree;
    const rows = await levels(page);
    const at = rows.indexOf("1:db");
    expect(rows.slice(at, at + 4)).toEqual([
      "1:db",
      "2:Add project",
      "2:No project",
      expect.stringMatching(/^3:/u),
    ]);
    // Connect from the host's menu leaves the host open.
    await expect(frame(page).host("db")).toHaveAttribute("aria-expanded", "true");
    const tab = tree
      .getByRole("treeitem", { name: "db", exact: true })
      .and(page.locator('[aria-level="3"]'));
    await expect(tab).toHaveAttribute("aria-current", "page");
    await expect(frame(page).host("db").getByText("prod", { exact: true })).toBeVisible();

    await page.keyboard.type("rm -rf /srv");
    await expect(focusedScreen(page)).toContainText("$ rm -rf /srv");
    await page.keyboard.press("Enter");
    const dialog = dialogs(page).named("Confirm production command");
    await expect(dialog).toBeVisible();
    await expect(dialog.getByTestId("guard-text")).toHaveText("rm -rf /srv");
    await expect(dialog.getByTestId("guard-findings")).toContainText("Deletes files recursively");
    // The pane's session is in no project of its Home tab, so no folder is named.
    await expect(dialog).toContainText("It will run on db. This can stop");
    const run = dialog.getByRole("button", { name: "Run on db" });
    await expect(run).toHaveAttribute("aria-disabled", "true");

    // A reflexive Enter runs nothing, and neither does a name in the wrong case.
    await page.keyboard.press("Enter");
    await page.keyboard.type("DB");
    await expect(run).toHaveAttribute("aria-disabled", "true");
    await run.click({ force: true });
    await expect(dialog).toBeVisible();
    await expect(focusedScreen(page)).not.toContainText("command not found");

    // Escape asks before it drops the typed name; the line stays.
    await page.keyboard.press("Escape");
    await dialog.getByRole("button", { name: "Discard" }).click();
    await expect(dialog).toHaveCount(0);
    await expect(focusedScreen(page)).toContainText("$ rm -rf /srv");
    await expect(focusedScreen(page)).not.toContainText("command not found");

    await page.keyboard.press("Enter");
    await expect(dialog).toBeVisible();
    await page.keyboard.type("db");
    await run.click();
    await expect(focusedScreen(page)).toContainText("rm: command not found");

    // A harmless line runs without a question.
    await page.keyboard.type("echo fine");
    await page.keyboard.press("Enter");
    await expect(focusedScreen(page)).toContainText(/^.*fine\s*\$/m);
    await expect(dialogs(page).named(/^Run |^Confirm production/)).toHaveCount(0);
  });

  test("asks before a multi-line paste into a prod host", async ({ page, context }) => {
    await context.grantPermissions(["clipboard-read", "clipboard-write"]);
    await connectProd(page);
    await page.evaluate(() => navigator.clipboard.writeText("echo one\necho two\n"));
    await page.keyboard.press("Control+Shift+V");
    const dialog = dialogs(page).named("Paste 2 lines into db?");
    await expect(dialog).toBeVisible();
    await expect(dialog.getByTestId("guard-text")).toHaveText("echo one\necho two");
    await dialog.getByRole("button", { name: "Cancel" }).click();
    await expect(focusedScreen(page)).not.toContainText("one");

    await page.keyboard.press("Control+Shift+V");
    await dialog.getByRole("button", { name: "Paste" }).click();
    await expect(focusedScreen(page)).toContainText("two");
  });

  test("turning the guard off in the editor stops the checks", async ({ page }) => {
    await connectProd(page);
    const editor = await frame(page).editHost("db");
    await editor.getByText("Prod guard").click();
    await editor
      .getByRole("combobox", { name: "Check commands before they run" })
      .selectOption("off");
    await editor.getByRole("button", { name: "Save" }).click();
    await frame(page).closeHostTools();
    await expect(frame(page).focusedPane).toHaveAttribute("data-guarded", "false");
    // The prod tag still marks the work area.
    await expect(page.getByTestId("prod-line")).toBeVisible();
    await frame(page).focusedPane.click();
    await page.keyboard.type("rm -rf /srv");
    await page.keyboard.press("Enter");
    await expect(focusedScreen(page)).toContainText("rm: command not found");
  });

  test("sets agent forwarding and environment variables, with a warning", async ({ page }) => {
    await newHost(page, { name: "app", address: "app.internal" });
    let editor = await frame(page).editHost("app");
    await editor.getByText("Session").click();
    await editor
      .getByRole("combobox", { name: "Forward the SSH agent (ssh -A)" })
      .selectOption("on");
    await expect(editor).toContainText("Anyone with root on the server can use your agent");
    await editor.getByLabel(/Environment variables/).fill("LANG=C.UTF-8\nNOT A PAIR");
    await editor.getByRole("button", { name: "Save" }).click();
    await expect(editor.getByRole("alert")).toHaveText('"NOT A PAIR" is not NAME=value');
    await editor.getByLabel(/Environment variables/).fill("LANG=C.UTF-8\nTEAM=ops");
    await editor.getByRole("button", { name: "Save" }).click();
    await frame(page).closeHostTools();

    editor = await frame(page).editHost("app");
    await editor.getByText("Session").click();
    await expect(
      editor.getByRole("combobox", { name: "Forward the SSH agent (ssh -A)" }),
    ).toHaveValue("on");
    await expect(editor.getByLabel(/Environment variables/)).toHaveValue("LANG=C.UTF-8\nTEAM=ops");
  });

  test("keeps the editor's buttons in reach in a short window", async ({ page }) => {
    await page.setViewportSize({ width: 1200, height: 560 });
    await frame(page).addHostButton.click();
    const editor = frame(page).addHostDialog;
    const save = editor.getByRole("button", { name: "Save host" });
    await expect(save).toBeInViewport();
    await editor.getByRole("textbox", { name: "Host name or IP", exact: true }).fill("web.test");
    await editor.getByRole("textbox", { name: "User name", exact: true }).fill("me");
    await editor.getByRole("textbox", { name: "Name", exact: true }).fill("web");
    await save.click();
    await expect(editor).toHaveCount(0);
    await expect(frame(page).host("web")).toBeVisible();
  });
});

const tree = (page: Page) => frame(page).hostTree;
const levels = (page: Page) =>
  tree(page)
    .getByRole("treeitem")
    .evaluateAll((rows) =>
      rows.map((row) => `${row.getAttribute("aria-level")}:${row.getAttribute("aria-label")}`),
    );
const hostNames = (page: Page) =>
  tree(page)
    .locator('[aria-level="1"]')
    .evaluateAll((rows) => rows.map((row) => row.getAttribute("aria-label")));
const expanded = (page: Page) =>
  tree(page)
    .locator('[role="treeitem"][aria-expanded="true"]')
    .evaluateAll((rows) => rows.map((row) => row.getAttribute("aria-label")));
const hostMenu = (page: Page) => page.getByRole("menu", { name: "Host actions" });
async function hostActions(page: Page, action: string) {
  await frame(page).sidebar.getByRole("button", { name: "More host actions" }).click();
  await hostMenu(page).getByRole("menuitem", { name: action }).click();
}

test.describe("host tree", () => {
  test.beforeEach(async ({ page }) => {
    await page.addInitScript((seed) => {
      window.tauminusSeed = seed;
    }, TEN_HOSTS);
    await page.goto("/");
    await frame(page).ready();
  });

  test("lists This computer first, then the saved hosts, with projects one level in", async ({
    page,
  }) => {
    const saved = HOSTS.map((h) => h.label).toSorted();
    expect(await hostNames(page)).toEqual(["This computer", ...saved]);
    const rows = await levels(page);
    // This computer's projects sit between it and the first saved host.
    const local = rows.slice(1, rows.indexOf(`1:${saved[0]}`));
    expect(local).toEqual(expect.arrayContaining(["2:Home", "2:tauminus", "2:dotfiles"]));
    expect(local.every((row) => row.startsWith("2:"))).toBe(true);
    // Every project starts with its tab list closed; every host starts open.
    expect(await expanded(page)).toEqual(["This computer", ...saved]);
    await expect(frame(page).host("prod-web").getByText("prod", { exact: true })).toBeVisible();
    await expect(frame(page).host("staging").getByText("prod", { exact: true })).toHaveCount(0);
    // Groups organise the editor; the tree shows no group heading.
    await Promise.all(
      GROUPS.map((group) => expect(frame(page).hostTree).not.toContainText(group.name)),
    );
  });

  test("selects a project on a click and opens its tabs only from its chevron", async ({
    page,
  }) => {
    const project = frame(page).project("tauminus");
    await project.click();
    await expect(project).toHaveAttribute("aria-selected", "true");
    await expect(project).toHaveAttribute("aria-expanded", "false");
    await tree(page).getByRole("button", { name: "Show tabs in tauminus" }).click();
    await expect(project).toHaveAttribute("aria-expanded", "true");

    // The empty project offers New terminal, which opens a tab in it.
    const tabs = await frame(page).tabs.count();
    await tree(page).getByRole("treeitem", { name: "New terminal", exact: true }).click();
    await expect(frame(page).tabs).toHaveCount(tabs + 1);
    await frame(page).ready();
    const tab = tree(page).locator('[aria-level="3"][aria-current="page"]');
    await expect(tab).toHaveCount(1);
    await expect(tree(page).getByRole("treeitem", { name: "New terminal" })).toHaveCount(0);
  });

  test("collapses, expands and reveals without closing a tab, and keeps it after a reload", async ({
    page,
  }) => {
    const tabs = await frame(page).tabs.count();
    await frame(page).host("dev-box").click();
    await expect(frame(page).project("cloudops-copilot")).toHaveCount(0);

    await frame(page)
      .sidebar.getByRole("button", { name: "Collapse all hosts and projects" })
      .click();
    expect(await expanded(page)).toEqual([]);
    expect(await levels(page)).toHaveLength(HOSTS.length + 1);
    await expect(frame(page).tabs).toHaveCount(tabs);

    await hostActions(page, "Reveal active tab");
    // Exactly This computer and Home open, with the active tab in view.
    expect(await expanded(page)).toEqual(["This computer", "Home"]);
    const active = tree(page).locator('[aria-level="3"][aria-current="page"]');
    await expect(active).toBeInViewport();

    await page.reload();
    await frame(page).ready();
    expect(await expanded(page)).toEqual(["This computer", "Home"]);

    await hostActions(page, "Expand all");
    await expect(frame(page).project("cloudops-copilot")).toBeVisible();
    await expect(frame(page).project("cloudops-copilot")).toHaveAttribute("aria-expanded", "true");
    await expect(frame(page).tabs).toHaveCount(tabs);
  });

  test("moves through the rows with the keyboard", async ({ page }) => {
    await frame(page).host("This computer").focus();
    await page.keyboard.press("ArrowDown");
    await expect(frame(page).project("Home")).toBeFocused();
    await page.keyboard.press("ArrowLeft");
    await expect(frame(page).host("This computer")).toBeFocused();
    await page.keyboard.press("ArrowLeft");
    await expect(frame(page).host("This computer")).toHaveAttribute("aria-expanded", "false");
    await page.keyboard.press("End");
    await expect(frame(page).project("api")).toBeFocused();
    await page.keyboard.press("Home");
    await expect(frame(page).host("This computer")).toBeFocused();
    await page.keyboard.press("ArrowRight");
    await expect(frame(page).host("This computer")).toHaveAttribute("aria-expanded", "true");
  });

  test("draws every mark without a request off the app's origin", async ({ page }) => {
    const origin = new URL(page.url()).origin;
    const away: string[] = [];
    page.on("request", (request) => {
      const url = request.url();
      if (!url.startsWith(origin) && !/^(data|blob):/u.test(url)) away.push(url);
    });
    await hostActions(page, "Expand all");
    await expect(frame(page).project("api")).toBeVisible();
    await page.reload();
    await frame(page).ready();
    await expect(frame(page).host("build-mac")).toBeVisible();
    expect(away).toEqual([]);
  });

  test("reorders hosts by pointer drag and Alt+Down, keeps This computer fixed, and survives reload", async ({
    page,
  }) => {
    await frame(page)
      .sidebar.getByRole("button", { name: "Collapse all hosts and projects" })
      .click();

    const hostLabels = async () =>
      tree(page)
        .locator('[role="treeitem"][aria-level="1"]')
        .evaluateAll((els) => els.map((el) => el.getAttribute("aria-label") ?? ""));

    const before = await hostLabels();
    expect(before[0]).toBe("This computer");
    expect(before.indexOf("dev-box")).toBeLessThan(before.indexOf("gpu-lab"));

    // Pointer drag dev-box below gpu-lab (lower half shows drop-after line).
    const devBox = await frame(page).host("dev-box").boundingBox();
    const gpuBox = await frame(page).host("gpu-lab").boundingBox();
    if (!devBox || !gpuBox) throw new Error("missing host boxes");
    await page.mouse.move(devBox.x + devBox.width / 2, devBox.y + devBox.height / 2);
    await page.mouse.down();
    await page.mouse.move(gpuBox.x + gpuBox.width / 2, gpuBox.y + gpuBox.height * 0.8, {
      steps: 6,
    });
    await expect(frame(page).host("gpu-lab")).toHaveAttribute("data-drop", "after");
    await page.mouse.up();

    await expect
      .poll(async () => {
        const list = await hostLabels();
        return list.indexOf("dev-box") - list.indexOf("gpu-lab");
      })
      .toBe(1);
    await expect(tree(page).locator("..").locator('[aria-live="polite"]')).toContainText(
      "Moved dev-box to position",
    );

    // Alt+Down on This computer does not move it.
    await frame(page).host("This computer").focus();
    await page.keyboard.press("Alt+ArrowDown");
    expect((await hostLabels())[0]).toBe("This computer");

    // Alt+Down moves build-mac down and keeps focus on it.
    await frame(page).host("build-mac").focus();
    const buildBefore = (await hostLabels()).indexOf("build-mac");
    await page.keyboard.press("Alt+ArrowDown");
    await expect.poll(async () => (await hostLabels()).indexOf("build-mac")).toBe(buildBefore + 1);
    await expect(frame(page).host("build-mac")).toBeFocused();

    // Order survives reload.
    const expected = await hostLabels();
    await page.reload();
    await frame(page).ready();
    expect(await hostLabels()).toEqual(expected);
  });

  test("reorders projects within a host, rejects cross-host drop, and survives reload", async ({
    page,
  }) => {
    const projectLabelsUnder = async (hostName: string) =>
      tree(page)
        .locator('[role="treeitem"]')
        .evaluateAll((els, targetHost) => {
          const out: string[] = [];
          let inside = false;
          for (const el of els) {
            const level = el.getAttribute("aria-level");
            const label = el.getAttribute("aria-label") ?? "";
            if (level === "1") {
              if (inside) break;
              inside = label === targetHost;
            } else if (inside && level === "2") {
              out.push(label);
            }
          }
          return out;
        }, hostName);

    expect(await projectLabelsUnder("dev-box")).toEqual(["Synapse", "cloudops-copilot"]);

    // Cross-host drop: drag cloudops-copilot (dev-box) over NLP (gpu-lab) -> rejected.
    await frame(page).project("cloudops-copilot").scrollIntoViewIfNeeded();
    const copilotBox = await frame(page).project("cloudops-copilot").boundingBox();
    const nlpBox = await frame(page).project("NLP").boundingBox();
    if (!copilotBox || !nlpBox) throw new Error("missing project boxes");
    await page.mouse.move(
      copilotBox.x + copilotBox.width / 2,
      copilotBox.y + copilotBox.height / 2,
    );
    await page.mouse.down();
    await page.mouse.move(nlpBox.x + nlpBox.width / 2, nlpBox.y + nlpBox.height * 0.25, {
      steps: 6,
    });
    await expect(frame(page).project("NLP")).not.toHaveAttribute("data-drop");
    await page.mouse.up();
    expect(await projectLabelsUnder("dev-box")).toEqual(["Synapse", "cloudops-copilot"]);

    // Same-host drop: drag cloudops-copilot before dev-box's Synapse.
    const devSynapse = tree(page).locator('[role="treeitem"][aria-label="Synapse"]').nth(1);
    await devSynapse.scrollIntoViewIfNeeded();
    const copilotBox2 = await frame(page).project("cloudops-copilot").boundingBox();
    const synapseBox = await devSynapse.boundingBox();
    if (!copilotBox2 || !synapseBox) throw new Error("missing Synapse box");
    await page.mouse.move(
      copilotBox2.x + copilotBox2.width / 2,
      copilotBox2.y + copilotBox2.height / 2,
    );
    await page.mouse.down();
    await page.mouse.move(
      synapseBox.x + synapseBox.width / 2,
      synapseBox.y + synapseBox.height * 0.2,
      { steps: 6 },
    );
    await expect(devSynapse).toHaveAttribute("data-drop", "before");
    await page.mouse.up();

    await expect.poll(() => projectLabelsUnder("dev-box")).toEqual(["cloudops-copilot", "Synapse"]);

    await page.reload();
    await frame(page).ready();
    expect(await projectLabelsUnder("dev-box")).toEqual(["cloudops-copilot", "Synapse"]);
  });
});
