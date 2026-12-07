// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { type Locator, type Page } from "@playwright/test";

/** Dialogs, found by the name they carry. */
export class DialogsPage {
  readonly page: Page;

  constructor(page: Page) {
    this.page = page;
  }

  /** Any dialog, or the one with this accessible name. */
  named(name?: string | RegExp): Locator {
    return name === undefined
      ? this.page.getByRole("dialog")
      : this.page.getByRole("dialog", { name });
  }
  /** Open dialogs of every kind, native and ARIA. */
  get anyOpen(): Locator {
    return this.page.locator("dialog[open], [role=dialog]");
  }

  /** Host tools, which holds the host and group forms. */
  get hostTools(): Locator {
    return this.named("Host tools");
  }
  get vault(): Locator {
    return this.named("Vault");
  }
  get recordings(): Locator {
    return this.named("Recordings");
  }
  get snippets(): Locator {
    return this.named("Snippets");
  }
  get highlightSets(): Locator {
    return this.named("Highlight sets");
  }
  get sync(): Locator {
    return this.named("Sync");
  }
  get history(): Locator {
    return this.named("Command history");
  }
  /** The host key prompt's buttons. */
  get trustOnce(): Locator {
    return this.page.getByRole("button", { name: "Trust once" });
  }
  get fingerprint(): Locator {
    return this.page.getByTestId("host-key-fingerprint");
  }
  passwordFor(user: string, host = "prompt.test"): Locator {
    return this.named(`Password for ${user}@${host}`);
  }
}
