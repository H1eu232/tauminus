// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { expect, test, type Page } from "@playwright/test";
import { frame, palette } from "./pages/index.ts";

async function tunnels(page: Page) {
  await palette(page).run("Port forwarding");
  return page.getByRole("dialog", { name: "Host tools" });
}

test.beforeEach(async ({ page }) => {
  await page.goto("/");
  await expect(frame(page).focusedScreen).toContainText("$");
  await frame(page).addHost({ name: "dev-box", address: "dev.internal" });
});

test("creates and edits tunnel cards in Host tools, and reports a stopped service separately", async ({
  page,
}) => {
  const tools = await tunnels(page);
  const newRule = tools.getByRole("button", { name: "New", exact: true });
  await expect(newRule).toBeDisabled();
  await expect(tools.getByText("Pick an SSH host as target")).toBeVisible();
  await tools.getByLabel("Target host").selectOption({ label: "dev-box" });
  await newRule.click();
  const form = tools.getByRole("form", { name: "New tunnel" });
  await form.getByRole("button", { name: "Save", exact: true }).click();
  await Promise.all(
    ["Name the tunnel", "Port must be 1 to 65535", "Use host:port"].map((message) =>
      expect(form.getByText(message, { exact: true })).toBeVisible(),
    ),
  );
  await form.getByLabel(/^Name/).fill("down");
  await form.getByLabel(/^Listen port/).fill("4310");
  await form.getByLabel(/^Target/).fill("localhost:3000");
  await form.getByRole("button", { name: "Save", exact: true }).click();
  const card = tools.getByRole("listitem", { name: "down", exact: true });
  await expect(card).toContainText("localhost:4310 → dev-box:3000");
  await card.getByRole("button", { name: "Start", exact: true }).click();
  await expect(card).toContainText("Running");
  await expect(card).toContainText("No reply from the service");
  await card.getByText("More", { exact: true }).click();
  await card.getByRole("button", { name: "Edit", exact: true }).click();
  await expect(page.getByRole("dialog")).toHaveCount(1);
  const edit = tools.getByRole("form", { name: "Edit tunnel" });
  await edit.getByLabel("Type").selectOption("remote");
  await edit.getByRole("button", { name: "Save" }).click();
  await expect(card.getByText(/Saved changes are waiting/)).toBeVisible();
  await card.getByRole("button", { name: "Apply" }).click();
  await expect(card).toContainText("dev-box:4310 → localhost:3000");
  const copyUrl = card.getByRole("button", { name: "Copy URL" });
  await expect(copyUrl).toBeDisabled();
  await expect(copyUrl).toHaveAttribute("title", /SSH host/);
  await card.getByText("More", { exact: true }).click();
  await card.getByRole("button", { name: "Edit", exact: true }).click();
  await edit.getByLabel("Bind address").fill("any");
  await edit.getByRole("button", { name: "Save" }).click();
  await card.getByRole("button", { name: "Apply" }).click();
  await expect(card).toContainText("Open to the network");
  await card.getByRole("button", { name: "Stop", exact: true }).click();
  await expect(card).toContainText("No preview tabs");
  await tools.getByLabel("Target host").selectOption({ label: "This computer" });
  await expect(card).toContainText("dev-box");
  await expect(newRule).toBeDisabled();
});

test("a busy SOCKS listener can use the suggested port, then duplicate and remove its copy", async ({
  page,
}) => {
  const tools = await tunnels(page);
  await tools.getByLabel("Target host").selectOption({ label: "dev-box" });
  await tools.getByRole("button", { name: "New", exact: true }).click();
  const form = tools.getByRole("form", { name: "New tunnel" });
  await form.getByLabel("Name").fill("busy");
  await form.getByLabel("Type").selectOption("dynamic");
  await form.getByLabel("Listen port").fill("1080");
  await form.getByRole("button", { name: "Save" }).click();
  const card = tools.getByRole("listitem", { name: "busy", exact: true });
  await expect(card).toContainText("SOCKS localhost:1080 via dev-box");
  await card.getByRole("button", { name: "Start", exact: true }).click();
  await expect(card).toContainText("Port in use");
  await card.getByRole("button", { name: "Use 1081" }).click();
  await expect(card).toContainText("SOCKS localhost:1081 via dev-box");
  await expect(card).toContainText("Running");
  await card.getByText("More", { exact: true }).click();
  await card.getByRole("button", { name: "Duplicate" }).click();
  const copy = tools.getByRole("listitem", { name: "busy copy", exact: true });
  await expect(copy).toContainText("Stopped");
  await copy.getByText("More", { exact: true }).click();
  await copy.getByRole("button", { name: "Delete", exact: true }).click();
  await copy.getByRole("button", { name: "Confirm delete" }).click();
  await expect(copy).toHaveCount(0);
  await tools.getByRole("button", { name: "Close", exact: true }).click();
  await palette(page).run("Stop forward: busy");
  await expect(tools.getByRole("listitem", { name: "busy", exact: true })).toContainText("Stopped");
});
test("compact Back keeps or discards the tunnel draft only after an explicit choice", async ({
  page,
}) => {
  await page.setViewportSize({ width: 560, height: 780 });
  const tools = await tunnels(page);
  await tools.getByLabel("Target host").selectOption({ label: "dev-box" });
  await tools.getByRole("button", { name: "New", exact: true }).click();
  const name = tools.getByRole("form", { name: "New tunnel" }).getByLabel("Name");
  await name.fill("unfinished");
  const back = tools.getByRole("button", { name: "Back to sections" });
  await back.click();
  await tools.getByRole("button", { name: "Keep editing" }).click();
  await expect(name).toHaveValue("unfinished");
  await back.click();
  await tools.getByRole("button", { name: "Discard", exact: true }).click();
  await tools.getByRole("button", { name: "Tunnels", exact: true }).click();
  await expect(tools.getByRole("form", { name: "New tunnel" })).toHaveCount(0);
  await expect(tools.getByRole("button", { name: "New", exact: true })).toBeEnabled();
});
