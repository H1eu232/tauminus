// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useSyncExternalStore } from "react";

import type { HostDependenciesClient } from "@/ipc/index.ts";
import type { QuitImpact } from "@/features/lifecycle/quit-impact.ts";
import type { UpdatesStore } from "@/features/updates/updates-store.ts";
import type { InstallClient, PreflightClient, SettingsClient, SettingView } from "@/ipc/index.ts";

import type { GroupId } from "./catalog.ts";
import { type HostChoice, SettingsDialog } from "./SettingsDialog.tsx";
import type { ShortcutsSetup } from "./ShortcutsPage.tsx";

export interface SettingsRequest {
  group?: GroupId;
  /** A host id opens Host scope, as Host settings in the launcher does. */
  host?: string;
}

/**
 * Holds whether Settings is open. Every entry point (app menu, palette,
 * shortcut, sidebar footer, Host settings) calls `open`, so one dialog
 * exists: a second call while it is open updates where it points.
 */
export class SettingsController {
  #request: SettingsRequest | undefined;
  readonly #listeners = new Set<() => void>();

  open(request: SettingsRequest = {}): void {
    // A new object each time so the dialog reacts to a repeated request.
    this.#request = { ...request };
    this.#emit();
  }

  close(): void {
    this.#request = undefined;
    this.#emit();
  }

  get request(): SettingsRequest | undefined {
    return this.#request;
  }

  subscribe = (listener: () => void): (() => void) => {
    this.#listeners.add(listener);
    return () => this.#listeners.delete(listener);
  };

  #emit(): void {
    for (const l of this.#listeners) l();
  }
}

export interface SettingsMountProps {
  controller: SettingsController;
  client: SettingsClient;
  hosts: readonly HostChoice[];
  onChange?: (views: readonly SettingView[], host: string | undefined) => void;
  /** What the Keyboard shortcuts group needs. */
  shortcuts?: ShortcutsSetup;
  /** The inventory client for the Terminal group. */
  preflight?: PreflightClient | undefined;
  /** Inventory and explicit checks for the selected host. */
  dependencies?: HostDependenciesClient | undefined;
  installs?: InstallClient | undefined;
  /** Open in Host tools in Host scope. */
  onOpenHostTools?: ((host: string) => void) | undefined;
  /** Shows a toast. */
  notify?: ((text: string) => void) | undefined;
  /** Whether the OS provides a system tray. */
  trayAvailable?: boolean;
  /** Two-step application updater for the Updates & dependencies group. */
  updates?: UpdatesStore | undefined;
  /** Live restart impact reused from the Quit impact query. */
  restartImpact?: QuitImpact | undefined;
  /** Starts refreshing live forwards and transfers while Restart impact is shown. */
  onWatchRestartImpact?: (() => () => void) | undefined;
}

/** The one place the dialog is mounted. Renders nothing while Settings is closed. */
export function SettingsMount({
  controller,
  client,
  hosts,
  onChange,
  shortcuts,
  preflight,
  installs,
  dependencies,
  onOpenHostTools,
  notify,
  trayAvailable = true,
  updates,
  restartImpact,
  onWatchRestartImpact,
}: SettingsMountProps) {
  const request = useSyncExternalStore(controller.subscribe, () => controller.request);
  if (!request) return null;
  return (
    <SettingsDialog
      client={client}
      hosts={hosts}
      group={request.group}
      host={request.host}
      onClose={() => controller.close()}
      shortcuts={shortcuts}
      preflight={preflight}
      dependencies={dependencies}
      installs={installs}
      onOpenHostTools={onOpenHostTools}
      notify={notify}
      trayAvailable={trayAvailable}
      updates={updates}
      restartImpact={restartImpact}
      onWatchRestartImpact={onWatchRestartImpact}
      {...(onChange ? { onChange } : {})}
    />
  );
}
