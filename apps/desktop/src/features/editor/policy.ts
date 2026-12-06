// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// What the editor store reads from the app when it decides whether a save
// runs by itself: the `files.autoSave` setting and each host's policy.

import { isProd } from "@/features/hosts/hosts-store.ts";
import type { HostView } from "@/ipc/index.ts";

import type { EditorStoreOptions } from "./editor-store.ts";

/** The parts of the app the policy reads; `AppShell` has them. */
export interface PolicySource {
  readonly settings: {
    readonly autoSave: boolean;
    onAppChange(changed: () => void): () => void;
  };
  readonly hosts: {
    getSnapshot(): { readonly view: { readonly hosts: readonly HostView[] } };
    subscribe(changed: () => void): () => void;
  };
}

/**
 * The store's options over `app`. It watches the setting and the host list
 * both, so a document with unsaved text that may save by itself again, such
 * as when auto save is turned on or a host's guard is removed, starts its
 * wait without another edit.
 */
export function editorPolicy(app: PolicySource): EditorStoreOptions {
  return {
    autoSave: () => app.settings.autoSave,
    hostManual: (hostId) => {
      if (hostId === null) return undefined;
      const host = app.hosts.getSnapshot().view.hosts.find((h) => h.id === hostId);
      if (!host) return "The host's policy is not known here, so this file saves by hand.";
      if (isProd(host)) return `${host.label} is a production host, so it never auto saves.`;
      if (host.guarded) return `${host.label} is guarded, so it saves by hand.`;
      return undefined;
    },
    watch: (changed) => {
      const hosts = app.hosts.subscribe(changed);
      const settings = app.settings.onAppChange(changed);
      return () => {
        hosts();
        settings();
      };
    },
  };
}
