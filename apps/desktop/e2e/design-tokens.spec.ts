// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// The appearance attributes on the root element, read from computed styles in
// a real engine, so a selector that matches nothing cannot pass.

import { type Page, expect, test } from "@playwright/test";
import { dialogs, frame } from "./pages/index.ts";

const sidebar = (page: Page) => frame(page).sidebar;

async function openDialog(page: Page) {
  await sidebar(page).getByRole("button", { name: "Add host", exact: true }).click();
  const dialog = dialogs(page).named("New host");
  await expect(dialog).toBeVisible();
  return dialog;
}

test("reduced motion shortens the dialog animation and the field transition", async ({ page }) => {
  await page.goto("/");
  // The settings apply the appearance as the app starts; set the attributes after that.
  await expect(frame(page).tabs.first()).toBeVisible();
  await page.evaluate(() => document.documentElement.setAttribute("data-motion", "reduced"));
  const dialog = await openDialog(page);
  const durations = await dialog.evaluate((panel) => {
    const field = panel.querySelector(".field");
    if (!field) throw new Error("the dialog has no field");
    return {
      panel: getComputedStyle(panel).animationDuration,
      field: getComputedStyle(field).transitionDuration.split(", "),
    };
  });
  expect(durations.panel).toBe("0.001s");
  expect(durations.field).toEqual(["0.001s", "0.001s"]);
});

test("motion keeps its default duration without the attribute", async ({ page }) => {
  await page.goto("/");
  // The settings apply the appearance as the app starts; set the attributes after that.
  await expect(frame(page).tabs.first()).toBeVisible();
  const dialog = await openDialog(page);
  const panel = await dialog.evaluate((el) => getComputedStyle(el).animationDuration);
  expect(panel).toBe("0.18s");
});

test("density and size change the rendered control", async ({ page }) => {
  await page.goto("/");
  // The settings apply the appearance as the app starts; set the attributes after that.
  await expect(frame(page).tabs.first()).toBeVisible();
  const dialog = await openDialog(page);
  const save = dialog.getByRole("button", { name: "Save" });
  const height = () => save.evaluate((el) => el.getBoundingClientRect().height);
  const base = await height();
  await page.evaluate(() => document.documentElement.setAttribute("data-density", "comfortable"));
  expect(await height()).toBeGreaterThan(base);
  await page.evaluate(() => document.documentElement.setAttribute("data-density", "compact"));
  expect(await height()).toBeLessThan(base);
  const root = () => page.evaluate(() => getComputedStyle(document.documentElement).fontSize);
  expect(await root()).toBe("16px");
  await page.evaluate(() => document.documentElement.setAttribute("data-ui-size", "large"));
  expect(await root()).toBe("17px");
});

test("Tailwind transition utilities follow the motion setting", async ({ page }) => {
  await page.goto("/");
  // The settings apply the appearance as the app starts; set the attributes after that.
  await expect(frame(page).tabs.first()).toBeVisible();
  const duration = () =>
    page.evaluate(() => {
      const probe = document.createElement("div");
      probe.className = "transition-transform";
      document.body.append(probe);
      const value = getComputedStyle(probe).transitionDuration;
      probe.remove();
      return value;
    });
  expect(await duration()).toBe("0.12s");
  await page.evaluate(() => document.documentElement.setAttribute("data-motion", "reduced"));
  expect(await duration()).toBe("0.001s");
});

test("a coarse pointer keeps 16 px field text and 40 px targets at the small UI size", async ({
  browser,
}) => {
  const context = await browser.newContext({
    hasTouch: true,
    viewport: { width: 1100, height: 800 },
  });
  const page = await context.newPage();
  await page.goto("/");
  // The settings apply the appearance as the app starts; set the attributes after that.
  await expect(frame(page).tabs.first()).toBeVisible();
  expect(await page.evaluate(() => matchMedia("(pointer: coarse)").matches)).toBe(true);
  await page.evaluate(() => document.documentElement.setAttribute("data-ui-size", "small"));
  expect(await page.evaluate(() => getComputedStyle(document.documentElement).fontSize)).toBe(
    "15px",
  );
  const sizes = await page.evaluate(() => {
    const field = document.createElement("input");
    field.className = "field";
    const button = document.createElement("button");
    button.className = "btn";
    document.body.append(field, button);
    const out = {
      fieldText: getComputedStyle(field).fontSize,
      fieldHeight: field.getBoundingClientRect().height,
      buttonHeight: button.getBoundingClientRect().height,
    };
    field.remove();
    button.remove();
    return out;
  });
  expect(sizes.fieldText).toBe("16px");
  expect(sizes.fieldHeight).toBeGreaterThanOrEqual(40);
  expect(sizes.buttonHeight).toBeGreaterThanOrEqual(40);
  await context.close();
});
