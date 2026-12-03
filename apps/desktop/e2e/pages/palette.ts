// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { type Locator, type Page, expect } from "@playwright/test";

/** The command palette. */
export class PalettePage {
  readonly page: Page;

  constructor(page: Page) {
    this.page = page;
  }

  get input(): Locator {
    return this.page.getByRole("combobox", { name: /^(Search commands|Find a project or tab)$/u });
  }

  /** Every command the palette lists, one option each. */
  get options(): Locator {
    return this.page.getByRole("option");
  }

  /** Opens the palette with its shortcut. */
  async open(): Promise<void> {
    await this.page.keyboard.press("Control+Shift+P");
    await expect(this.input).toBeVisible();
  }

  /**
   * Runs a command by its title. With `focused`, waits first for the terminal
   * to hold focus, because the shortcut goes to the pane.
   */
  async run(command: string, options: { focused?: boolean } = {}): Promise<void> {
    if (options.focused) {
      await expect(
        this.page
          .locator('section[data-pane-id][data-focused="true"]')
          .getByRole("textbox", { name: "Terminal input" }),
      ).toBeFocused();
    }
    await this.page.keyboard.press("Control+Shift+P");
    await this.input.fill(command);
    await this.input.press("Enter");
  }

  /** Runs a command from the header's search button, for a window with no shortcut at hand. */
  async runFromHeader(command: string): Promise<void> {
    await this.page
      .getByRole("banner")
      .getByRole("button", { name: "Search commands", exact: true })
      .click();
    await this.input.fill(command);
    await this.input.press("Enter");
  }

  /**
   * Runs a command, retrying the open: a shortcut sent as a dialog closes can
   * be lost under load, so the screens run uses this.
   */
  async runPersistently(command: string): Promise<void> {
    await expect(this.page.locator("dialog[open], [role=dialog]")).toHaveCount(0);
    await expect(async () => {
      if (!(await this.input.isVisible())) await this.page.locator("body").press("Control+Shift+P");
      await expect(this.input).toBeVisible({ timeout: 1000 });
    }).toPass();
    await this.input.fill(command);
    await this.page.keyboard.press("Enter");
  }
}
