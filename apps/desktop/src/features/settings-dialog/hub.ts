// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import type { SettingView, SettingsClient } from "@/ipc/index.ts";

import { applyAppearance, osPrefersReducedMotion, readAppearance } from "./appearance.ts";
import { SettingsController } from "./controller.tsx";
import {
  readAgentsRegion,
  readCloseBehavior,
  readHintShown,
  readKeymap,
  readLaunchMode,
  readMinimizeBehavior,
  readRailLabels,
  readShowAvatars,
} from "./readers.ts";

/**
 * What the shell holds of the settings: the client, the dialog's controller
 * and the App-scope list as last read. It applies the appearance to the root
 * element at start and whenever the dialog changes it, and the readers of the
 * workspace settings answer from the same list. The saved key bindings go to
 * `keymapChanged` whenever their text changes.
 */
export class SettingsHub {
  readonly controller = new SettingsController();
  readonly client: SettingsClient | undefined;
  #views: readonly SettingView[] = [];
  /** Whether the App scope was read; the backend fetches no avatar without it. */
  #read = false;
  readonly #root: HTMLElement;
  readonly #appearanceChanged: () => void;
  readonly #keymapChanged: (text: string | undefined) => void;
  #keymapText: string | undefined;

  constructor(
    client: SettingsClient | undefined,
    root: HTMLElement,
    appearanceChanged: () => void,
    keymapChanged: (text: string | undefined) => void = () => {},
  ) {
    this.client = client;
    this.#root = root;
    this.#appearanceChanged = appearanceChanged;
    this.#keymapChanged = keymapChanged;
  }

  get available(): boolean {
    return this.client !== undefined;
  }

  /** The App scope was read, so a value here is the stored one, not a default. */
  get read(): boolean {
    return this.#read;
  }

  get views(): readonly SettingView[] {
    return this.#views;
  }

  open(request?: Parameters<SettingsController["open"]>[0]): void {
    if (this.client) this.controller.open(request);
  }

  /** Reads the App scope and applies the appearance. A failed read keeps the defaults. */
  async load(): Promise<void> {
    if (!this.client) return;
    try {
      this.take(await this.client.list());
    } catch (error) {
      console.warn("settings could not be read; using the defaults", error);
      // The readers answer the defaults; what waits on a read hears it.
      this.#appearanceChanged();
    }
  }

  /** The dialog changed a scope. Only the App scope feeds the appearance and the readers. */
  take(views: readonly SettingView[], host?: string): void {
    if (host !== undefined) return;
    this.#views = views;
    this.#read = true;
    applyAppearance(this.#root, readAppearance(views), osPrefersReducedMotion());
    // Terminals re-read their colors from the root element's theme.
    this.#appearanceChanged();
    const keymap = readKeymap(views);
    if (keymap !== this.#keymapText) {
      this.#keymapText = keymap;
      this.#keymapChanged(keymap);
    }
  }

  /** The theme the person chose, for the code that follows the OS under System. */
  get theme(): ReturnType<typeof readAppearance>["theme"] {
    return readAppearance(this.#views).theme;
  }

  get launchMode() {
    return readLaunchMode(this.#views);
  }
  get hintShown() {
    return readHintShown(this.#views);
  }
  get railLabels() {
    return readRailLabels(this.#views);
  }
  /** Off when the settings could not be read, as the backend then fetches none. */
  get showAvatars() {
    return this.#read && readShowAvatars(this.#views);
  }
  get agentsRegion() {
    return readAgentsRegion(this.#views);
  }
  get closeBehavior() {
    return readCloseBehavior(this.#views);
  }
  get minimizeBehavior() {
    return readMinimizeBehavior(this.#views);
  }
}
