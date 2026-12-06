// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { expect, test, type Page } from "@playwright/test";

import type { Seed } from "../src/ipc/fake-seed.ts";
import { frame, palette, settings } from "./pages/index.ts";

/** Home and one more project on This computer. */
const TWO_PROJECTS: Seed = {
  groups: [],
  hosts: [],
  projects: [{ host: null, path: "/home/me/site", name: "site" }],
};

const inspector = (page: Page) => page.getByRole("region", { name: "Project Inspector" });
const row = (page: Page, path: string) => inspector(page).locator(`[data-file-path="${path}"]`);
const editor = (page: Page, path: string) => page.getByRole("region", { name: `Editor: ${path}` });
const text = (page: Page, path: string) => page.getByRole("textbox", { name: `Edit ${path}` });

async function newFile(page: Page, name: string) {
  await inspector(page).getByRole("button", { name: "Project folder actions" }).click();
  await page.getByRole("menuitem", { name: "New file", exact: true }).click();
  const input = inspector(page).getByRole("textbox", { name: "New file", exact: true });
  await input.fill(name);
  await input.press("Enter");
  await expect(input).toHaveCount(0);
}

test("opens a file over the work area and leaves the tab strip as it was", async ({ page }) => {
  await page.goto("/");
  const workArea = frame(page);
  await expect(workArea.terminalInput).toBeFocused();
  await newFile(page, "notes.txt");
  const tabs = await workArea.tabs.allTextContents();
  const selected = await workArea.tab({ selected: true }).textContent();

  await row(page, "notes.txt").click();
  await expect(text(page, "notes.txt")).toBeFocused();
  expect(await workArea.tabs.allTextContents()).toEqual(tabs);
  await expect(workArea.tab({ selected: true })).toHaveText(selected ?? "");
  // It covers the work area exactly, under the strip.
  const box = await editor(page, "notes.txt").boundingBox();
  expect(box).toEqual(await page.locator("[data-work-area]").boundingBox());
  const strip = await workArea.tabList.boundingBox();
  expect(box!.y).toBeGreaterThanOrEqual(strip!.y + strip!.height);
  await expect(editor(page, "notes.txt").getByLabel("Editor status")).toContainText("Plain text");

  // Auto save is on by default: no Save button, and the text saves after a pause.
  await expect(editor(page, "notes.txt").getByRole("button", { name: /^Save/u })).toHaveCount(0);
  await text(page, "notes.txt").pressSequentially("first line");
  await expect(editor(page, "notes.txt").getByText("Unsaved", { exact: true })).toBeVisible();
  await expect(editor(page, "notes.txt").getByText(/^Saved \d\d:\d\d$/u)).toBeVisible();

  // Back returns to the session the user was in.
  await editor(page, "notes.txt").getByRole("button", { name: "Back to terminal" }).click();
  await expect(editor(page, "notes.txt")).toHaveCount(0);
  await expect(workArea.terminalInput).toBeFocused();
  await row(page, "notes.txt").click();
  await expect(text(page, "notes.txt")).toHaveText("first line");
});

test("unsaved text survives Host tools and a switch to another project", async ({ page }) => {
  await page.addInitScript((seed) => {
    window.tauminusSeed = seed;
  }, TWO_PROJECTS);
  await page.goto("/");
  const workArea = frame(page);
  // With auto save off, the text stays unsaved until the user saves it.
  await settings(page).openFromAppMenu();
  await expect(settings(page).dialog).toBeVisible();
  await settings(page).group("Files & transfers");
  const auto = settings(page).dialog.getByRole("switch", { name: "Auto save" });
  await auto.click();
  await expect(auto).toHaveAttribute("aria-checked", "false");
  await page.keyboard.press("Escape");
  await expect(settings(page).dialog).toHaveCount(0);
  await newFile(page, "draft.txt");
  await row(page, "draft.txt").click();
  await text(page, "draft.txt").pressSequentially("kept");
  await expect(editor(page, "draft.txt").getByText("Unsaved", { exact: true })).toBeVisible();

  // A Host tools dialog over everything; closing it comes back to the text.
  await palette(page).runFromHeader("Add host");
  const connect = page.getByRole("dialog");
  await expect(connect).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(connect).toHaveCount(0);
  await expect(text(page, "draft.txt")).toBeFocused();
  await expect(text(page, "draft.txt")).toHaveText("kept");

  // Another project's work area shows its own terminal; this one keeps the text.
  await workArea.project("site").click();
  await expect(editor(page, "draft.txt")).toHaveCount(0);
  await workArea.project("Home").click();
  await expect(text(page, "draft.txt")).toHaveText("kept");
  await expect(editor(page, "draft.txt").getByText("Unsaved", { exact: true })).toBeVisible();
  await expect(editor(page, "draft.txt").getByRole("button", { name: /^Save/u })).toBeEnabled();

  // Closing it now asks first.
  await editor(page, "draft.txt").getByRole("button", { name: "Close", exact: true }).click();
  const ask = page.getByRole("dialog", { name: "Unsaved changes in draft.txt" });
  await expect(ask.getByRole("button", { name: "Keep editing" })).toBeFocused();
  await ask.getByRole("button", { name: "Discard" }).click();
  await expect(editor(page, "draft.txt")).toHaveCount(0);
});

test("renders edited Markdown beside its source without loading remote images or raw HTML", async ({
  page,
}) => {
  const imageURL = "https://preview.example.invalid/readme.png";
  let imageRequests = 0;
  await page.route(imageURL, async (route) => {
    imageRequests++;
    await route.abort();
  });
  await page.goto("/");
  await newFile(page, "README.md");
  await row(page, "README.md").click();
  const source = text(page, "README.md");
  await expect(source).toBeFocused();
  const markdown = [
    "# Release notes",
    "",
    "Review **the draft**.",
    "",
    '<script type="text/plain">unused markup</script>',
    "",
    `![external diagram](${imageURL})`,
  ].join("\n");
  await page.keyboard.insertText(markdown);
  const preview = editor(page, "README.md").getByLabel("Markdown preview");
  await expect(preview.getByRole("heading", { name: "Release notes" })).toBeVisible();
  await expect(preview.locator("strong")).toHaveText("the draft");
  await expect(source).toContainText(imageURL);
  await expect(preview.locator("script, img")).toHaveCount(0);
  await expect(preview).not.toContainText("unused markup");
  expect(imageRequests).toBe(0);
});

test("opens a PNG from project bytes without requesting an image over HTTP", async ({ page }) => {
  const name = "pixel.png";
  const bytes = Array.from(
    Buffer.from(
      "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+/S64AAAAASUVORK5CYII=",
      "base64",
    ),
  );
  await page.addInitScript(
    (seed: Seed) => {
      window.tauminusSeed = seed;
    },
    { groups: [], hosts: [], projects: [], files: [{ project: "home", name, bytes }] },
  );
  await page.goto("/");
  const file = row(page, name);
  await expect(file).toBeVisible();
  const imageRequests: string[] = [];
  page.on("request", (request) => {
    if (request.resourceType() === "image" && /^https?:/u.test(request.url())) {
      imageRequests.push(request.url());
    }
  });
  await file.click();
  const image = editor(page, name).getByRole("img", { name });
  await expect(image).toHaveAttribute("src", /^blob:/u);
  expect(
    await image.evaluate(async (element: HTMLImageElement) => {
      await element.decode();
      return [element.naturalWidth, element.naturalHeight];
    }),
  ).toEqual([1, 1]);
  expect(imageRequests).toEqual([]);
});
