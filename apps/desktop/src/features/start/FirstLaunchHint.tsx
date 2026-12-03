// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useSyncExternalStore } from "react";

import type { AppShell } from "@/app/shell.ts";
import { Button, IconButton } from "@/design/Button.tsx";
import { Close } from "@/design/icons.tsx";

/**
 * The first-launch hint over a local terminal (spec 3, 3-R9): connect an
 * SSH host, import hosts from ~/.ssh/config, or open a project. It shows
 * on the launch that found nothing saved and no host, while the shown tab
 * is a local shell, until it is dismissed. That launch marks it shown on
 * the device, so no later launch shows it, whether or not it was
 * dismissed. Each button only opens something; none connects by itself.
 */
export function FirstLaunchHint({ shell }: { shell: AppShell }) {
  const { firstLaunch, hintHidden } = useSyncExternalStore(
    shell.start.subscribe,
    shell.start.getSnapshot,
  );
  // The focused pane is a shell on This computer, as the status bar says "Local shell".
  const local = useSyncExternalStore(
    shell.workspace.subscribe,
    () => shell.workspace.focusedSpec()?.kind === "local",
  );
  const { configAliases } = useSyncExternalStore(shell.hosts.subscribe, shell.hosts.getSnapshot);
  if (!firstLaunch || hintHidden || !local) return null;
  const run = (id: string) => {
    void shell.commands.run(id);
  };
  return (
    <section
      aria-label="Getting started"
      className="mx-2 mt-2 flex flex-wrap items-center gap-2.5 rounded-md border border-line bg-surface-1 px-2.5 py-1.5 text-xs text-muted"
    >
      <span>Local shell ready. Optional:</span>
      <Button size="sm" onClick={() => run("hosts.add")}>
        Connect SSH host
      </Button>
      {/* Only when the config names hosts: an import that finds none would offer nothing. */}
      {configAliases > 0 && (
        <Button
          size="sm"
          title="Each host is read with ssh -G, as ssh itself would: Match exec lines in your config run too."
          onClick={() => run("hosts.import")}
        >
          Import from ~/.ssh/config
        </Button>
      )}
      <Button size="sm" onClick={() => run("palette.projects")}>
        Open a project
      </Button>
      <IconButton
        size="sm"
        className="ml-auto"
        label="Dismiss hint"
        icon={<Close />}
        onClick={() => {
          void shell.dismissHint();
          shell.focusActivePane();
        }}
      />
    </section>
  );
}
