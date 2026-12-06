// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import {
  type HostOverrides,
  type SettingValue,
  type SettingView,
  type SettingsClient,
  settingFromSpec,
  settingToSpec,
} from "@/ipc/index.ts";
import {
  type ConfigFeed,
  type TerminalConfig,
  readTerminalConfig,
} from "@/features/terminal/config.ts";

import { applyAppearance, osPrefersReducedMotion, readAppearance } from "./appearance.ts";
import { SettingsController } from "./controller.tsx";
import {
  readAgentsRegion,
  readAutoSave,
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
/** One terminal's subscription: what it was last told, so an unchanged value says nothing. */
interface Watch {
  host: string | null;
  last: TerminalConfig;
  listener: () => void;
}

/** Every field of a config is a string, a number or a flag, so its JSON tells two apart. */
const sameConfig = (a: TerminalConfig, b: TerminalConfig): boolean =>
  JSON.stringify(a) === JSON.stringify(b);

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
  /**
   * The overrides each host holds, by host then setting id. A host's value
   * for a setting that is not here is the App value, so a change in the App
   * scope reaches every host that did not override it.
   */
  #overrides = new Map<string, Map<string, SettingValue>>();
  /** Whether the overrides were read; a failed read is tried again. */
  #overridesRead = false;
  #reading: Promise<void> | undefined;
  /** Counts changes of a host scope, and the count each host last changed at. */
  #tick = 0;
  readonly #changedAt = new Map<string, number>();
  readonly #watches = new Set<Watch>();
  /** Told after every change of the App scope, its first read included. */
  readonly #appChanged = new Set<() => void>();
  readonly #connectionWatches = new Set<{
    host: string | null;
    last: string;
    listener: () => void;
  }>();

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

  /**
   * Reads the App scope and the host overrides, and applies the appearance.
   * A failed read keeps what is held (the defaults at start) and never
   * replaces it with an empty list.
   */
  async load(): Promise<void> {
    if (!this.client) return;
    const [app] = await Promise.all([this.#loadApp(this.client), this.#loadOverrides(this.client)]);
    if (!app) {
      // The readers answer the defaults; what waits on a read hears it.
      this.#appearanceChanged();
    }
  }

  async #loadApp(client: SettingsClient): Promise<boolean> {
    try {
      this.take(await client.list());
      return true;
    } catch (error) {
      console.warn("settings could not be read; using the defaults", error);
      return false;
    }
  }

  /** One read at a time: a pane made while one runs waits for it instead of starting another. */
  #loadOverrides(client: SettingsClient): Promise<void> {
    this.#reading ??= (async () => {
      const startedAt = this.#tick;
      try {
        this.#takeOverrides(await client.overrides(), startedAt);
      } catch (error) {
        console.warn("host overrides could not be read; hosts use the App values", error);
      } finally {
        this.#reading = undefined;
      }
    })();
    return this.#reading;
  }

  /**
   * Replaces every host's overrides with `held`, the answer of a read that
   * began at `startedAt`. A host whose scope the dialog changed after that
   * keeps what the dialog reported: the read may be older than that change.
   */
  #takeOverrides(held: readonly HostOverrides[], startedAt: number): void {
    const fresh = (host: string) => (this.#changedAt.get(host) ?? 0) <= startedAt;
    const next = new Map(
      held
        .filter((h) => fresh(h.host))
        .map((h) => [h.host, new Map(h.values.map((v) => [v.id, v.value]))] as const),
    );
    for (const [host, values] of this.#overrides) {
      if (!fresh(host)) next.set(host, values);
    }
    this.#overrides = next;
    this.#overridesRead = true;
    this.#tellTerminals(undefined);
  }

  /**
   * The Terminal settings for a pane on `host` (`null` for This computer):
   * the host's override, else the App value, else the default. A feed made
   * before the overrides were read tries to read them again.
   */
  terminalFeed(host: string | null): ConfigFeed {
    if (this.client && !this.#overridesRead) void this.#loadOverrides(this.client);
    return {
      current: () => readTerminalConfig(this.#resolved(host)),
      subscribe: (listener) => {
        const watch: Watch = { host, last: readTerminalConfig(this.#resolved(host)), listener };
        this.#watches.add(watch);
        return () => this.#watches.delete(watch);
      },
    };
  }

  /** The App list with `host`'s overrides laid over the settings a host may override. */
  #resolved(host: string | null): readonly SettingView[] {
    const own = host === null ? undefined : this.#overrides.get(host);
    if (!own) return this.#views;
    return this.#views.map((view) => {
      const value = view.host ? own.get(view.id) : undefined;
      return value === undefined
        ? view
        : { ...view, value: settingToSpec(value), source: "host" as const };
    });
  }

  /** Metadata-only invalidation for consumers of the effective next connection. */
  connectionScope(host: string | null) {
    const current = () =>
      JSON.stringify(
        this.#resolved(host)
          .filter((v) => v.id === "connections.identity" || v.id === "connections.jump")
          .map((v) => [v.id, v.value]),
      );
    return {
      current,
      subscribe: (listener: () => void) => {
        const watch = { host, last: current(), listener };
        this.#connectionWatches.add(watch);
        return () => this.#connectionWatches.delete(watch);
      },
    };
  }

  /** Tells the terminals whose settings now differ from what they were last told. */
  #tellTerminals(host: string | undefined): void {
    for (const watch of this.#connectionWatches) {
      if (host !== undefined && watch.host !== host) continue;
      const next = this.connectionScope(watch.host).current();
      if (next !== watch.last) {
        watch.last = next;
        watch.listener();
      }
    }
    for (const watch of this.#watches) {
      if (host !== undefined && watch.host !== host) continue;
      const next = readTerminalConfig(this.#resolved(watch.host));
      if (sameConfig(watch.last, next)) continue;
      watch.last = next;
      watch.listener();
    }
  }

  /**
   * The dialog changed a scope. The App scope feeds the appearance and the
   * readers; a host scope feeds that host's overrides.
   */
  take(views: readonly SettingView[], host?: string): void {
    if (host !== undefined) {
      this.#changedAt.set(host, ++this.#tick);
      this.#overrides.set(
        host,
        new Map(
          views
            .filter((v) => v.source === "host")
            .map((v) => [v.id, settingFromSpec(v.value)] as const),
        ),
      );
      this.#tellTerminals(host);
      return;
    }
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
    this.#tellTerminals(undefined);
    for (const changed of this.#appChanged) changed();
  }

  /**
   * Calls `changed` after each change of the App scope, its first read
   * included, such as `files.autoSave`, which the editor reads as it decides.
   */
  onAppChange(changed: () => void): () => void {
    this.#appChanged.add(changed);
    return () => this.#appChanged.delete(changed);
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
  /** The editor reads it when an automatic save would start. */
  get autoSave() {
    return readAutoSave(this.#views);
  }
  get closeBehavior() {
    return readCloseBehavior(this.#views);
  }
  get minimizeBehavior() {
    return readMinimizeBehavior(this.#views);
  }
}
