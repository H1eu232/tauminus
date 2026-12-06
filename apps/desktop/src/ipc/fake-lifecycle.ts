// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import type { LifecycleClient, LifecycleEvent, LifecycleStatus } from "./lifecycle.ts";

export type FakeWindowState = "open" | "minimized" | "tray" | "quit";

declare global {
  /** Lets the browser fixture exercise native tray events between window actions. */
  var tauminusFakeLifecycle: Pick<FakeLifecycle, "windowState" | "triggerTrayQuit"> | undefined;
}

export interface FakeLifecycleOptions {
  trayAvailable?: boolean;
  linuxTrayFallback?: boolean;
  maximized?: boolean;
  /** Reads the active `workspace.closeButton` choice ("tray" | "quit"). */
  closeSetting?: () => "tray" | "quit";
  /** Reads the active `workspace.minimizeButton` choice ("taskbar" | "tray"). */
  minimizeSetting?: () => "taskbar" | "tray";
}

/**
 * In-memory window lifecycle and system tray fake for Vitest and the `e2e`
 * browser build. Mirrors `apps/desktop/src-tauri/src/lifecycle.rs`.
 */
export class FakeLifecycle implements LifecycleClient {
  trayAvailable: boolean;
  linuxTrayFallback: boolean;
  maximized: boolean;
  windowState: FakeWindowState = "open";
  trayIconVisible: boolean;
  readonly trayMenu: readonly ("Show" | "Quit")[] = ["Show", "Quit"];
  quitConfirmedCount = 0;
  quitRequestedCount = 0;

  readonly #closeSetting: () => "tray" | "quit";
  readonly #minimizeSetting: () => "taskbar" | "tray";
  readonly #listeners = new Set<(event: LifecycleEvent) => void>();
  #hideProbeGeneration = 0;
  #pendingHideProbe: number | undefined;

  constructor(options: FakeLifecycleOptions = {}) {
    this.trayAvailable = options.trayAvailable ?? true;
    this.linuxTrayFallback = options.linuxTrayFallback ?? false;
    this.maximized = options.maximized ?? false;
    this.trayIconVisible = this.trayAvailable;
    this.#closeSetting = options.closeSetting ?? (() => "tray");
    this.#minimizeSetting = options.minimizeSetting ?? (() => "taskbar");
  }

  async status(): Promise<LifecycleStatus> {
    return {
      trayAvailable: this.trayAvailable,
      linuxTrayFallback: this.linuxTrayFallback,
      maximized: this.maximized,
    };
  }

  watch(onEvent: (event: LifecycleEvent) => void): () => void {
    this.#listeners.add(onEvent);
    return () => {
      this.#listeners.delete(onEvent);
    };
  }

  async minimize(): Promise<void> {
    if (this.#minimizeSetting() === "tray" && this.trayAvailable) {
      this.#hideToTray();
      return;
    }
    this.windowState = "minimized";
  }

  async toggleMaximize(): Promise<boolean> {
    this.maximized = !this.maximized;
    this.#emit({ kind: "maximizedChanged", maximized: this.maximized });
    return this.maximized;
  }

  async requestClose(): Promise<void> {
    if (this.#closeSetting() === "quit") {
      this.#emit({ kind: "quitRequested" });
      return;
    }
    if (this.trayAvailable) {
      this.#hideToTray();
    } else {
      this.windowState = "minimized";
    }
  }

  async restore(): Promise<void> {
    this.#hideProbeGeneration += 1;
    this.#pendingHideProbe = undefined;
    const wasInTray = this.windowState === "tray";
    this.windowState = "open";
    if (wasInTray) this.#emit({ kind: "restoredFromTray" });
  }

  async requestQuit(): Promise<void> {
    this.quitRequestedCount += 1;
    await this.restore();
    this.#emit({ kind: "quitRequested" });
  }

  async confirmQuit(): Promise<void> {
    this.#hideProbeGeneration += 1;
    this.#pendingHideProbe = undefined;
    this.quitConfirmedCount += 1;
    this.windowState = "quit";
    this.trayIconVisible = false;
  }

  /** Starts a deferred native Close tray probe (mirrors Linux async hide probe). */
  beginDeferredClose(): number {
    this.#hideProbeGeneration += 1;
    this.#pendingHideProbe = this.#hideProbeGeneration;
    return this.#hideProbeGeneration;
  }

  /** Completes a deferred Close probe unless invalidated by Show or Quit. */
  resolveDeferredClose(token: number, trayOk: boolean): boolean {
    if (this.#pendingHideProbe !== token || this.#hideProbeGeneration !== token) {
      return false;
    }
    this.#pendingHideProbe = undefined;
    if (trayOk) {
      this.#hideToTray();
    } else {
      this.windowState = "minimized";
    }
    return true;
  }

  /** Simulates clicking `Show` in the tray menu (or clicking the tray icon). */
  triggerTrayShow(): void {
    void this.restore();
  }

  /** Simulates clicking `Quit` in the tray menu: restores and opens the Quit dialog. */
  triggerTrayQuit(): void {
    void this.requestQuit();
  }

  /** Simulates a Linux tray host appearing or disappearing while the window is running. */
  setTrayAvailable(available: boolean, linuxTrayFallback = !available): void {
    this.trayAvailable = available;
    this.linuxTrayFallback = linuxTrayFallback;
    if (!available) this.trayIconVisible = false;
    this.#emit({
      kind: "trayAvailabilityChanged",
      trayAvailable: available,
      linuxTrayFallback,
    });
  }

  #hideToTray(): void {
    this.windowState = "tray";
    this.trayIconVisible = true;
    this.#emit({ kind: "hiddenToTray" });
  }

  #emit(event: LifecycleEvent): void {
    for (const listener of this.#listeners) listener(event);
  }
}
