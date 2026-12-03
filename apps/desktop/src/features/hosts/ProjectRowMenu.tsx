// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useEffect, useState, useSyncExternalStore } from "react";

import type { AppShell } from "@/app/shell.ts";
import { Button } from "@/design/Button.tsx";
import { Dialog } from "@/design/Dialog.tsx";
import {
  Copy,
  Folder,
  Layers,
  Pencil,
  Plus,
  Refresh,
  TerminalMark,
  Trash,
} from "@/design/icons.tsx";
import { Menu } from "@/design/Menu.tsx";
import type { ProjectView } from "@/ipc/index.ts";

import type { MenuPresentation } from "./HostTree.tsx";
import { messageOf } from "./hosts-store.ts";

export const NEEDS_HOST_LINK = "Available after hosts are connected through the new link";
const HOME_STAYS = "Home holds This computer's shells";

export function ProjectRowMenu({
  shell,
  project,
  menu,
  onOpenTerminal,
  onRename,
  onChangePath,
  onRemove,
}: {
  shell: AppShell;
  project: ProjectView;
  menu: MenuPresentation;
  onOpenTerminal: () => void;
  onRename: () => void;
  onChangePath: () => void;
  onRemove: () => void;
}) {
  const local = project.host === null;
  const [changesReason, setChangesReason] = useState("Checking Git status");
  useEffect(() => {
    if (!local || !project.path) return undefined;
    let current = true;
    void shell.projects.checkLocal(project).then(
      (result) => {
        if (!current) return;
        const reason =
          result?.problem?.message ??
          (result?.git
            ? "Available with the Changes view"
            : result
              ? "Not a Git repository"
              : "Git status is unavailable");
        setChangesReason(reason);
      },
      (error: unknown) => {
        if (current) setChangesReason(`Could not check Git: ${messageOf(error)}`);
      },
    );
    return () => {
      current = false;
    };
  }, [local, project, shell]);

  return (
    <Menu
      {...menu}
      items={[
        {
          label: "New terminal",
          icon: <TerminalMark />,
          ...(local ? { run: onOpenTerminal } : { reason: NEEDS_HOST_LINK }),
        },
        {
          label: "New tab…",
          icon: <Plus />,
          run: () => shell.openTabLauncher(menu.opener, project, menu.id),
        },
        "sep",
        { label: "Files", icon: <Folder />, reason: "Available with the Files view" },
        {
          label: "Changes",
          icon: <Layers />,
          reason: !local
            ? NEEDS_HOST_LINK
            : project.path
              ? changesReason
              : "Git status is unavailable",
        },
        {
          label: "Copy path",
          icon: <Copy />,
          ...(project.path
            ? { run: () => shell.copyText(project.path) }
            : { reason: "The project path is unavailable" }),
        },
        "sep",
        {
          label: "Rename…",
          icon: <Pencil />,
          ...(project.home ? { reason: HOME_STAYS } : { run: onRename }),
        },
        {
          label: "Change path…",
          icon: <Refresh />,
          ...(project.home ? { reason: HOME_STAYS } : { run: onChangePath }),
        },
        {
          label: "Remove from workspace…",
          icon: <Trash />,
          danger: true,
          ...(project.home ? { reason: HOME_STAYS } : { run: onRemove }),
        },
      ]}
    />
  );
}

export function RemoveProjectDialog({
  shell,
  project,
  host,
  onClose,
  onRemoved,
}: {
  shell: AppShell;
  project: ProjectView;
  host: string;
  onClose: () => void;
  onRemoved: () => void;
}) {
  const { tabs } = useSyncExternalStore(shell.workspace.subscribe, shell.workspace.getSnapshot);
  const names = useSyncExternalStore(shell.tabNames.subscribe, shell.tabNames.getSnapshot);
  const closing = tabs.filter((tab) => {
    const place = shell.tabPlace(tab);
    return place.host === project.host && place.project === project.id;
  });
  const effects = new Set(closing.flatMap((tab) => shell.tabCloseImpact(tab).lines));
  const [pending, setPending] = useState(false);
  const [error, setError] = useState<string>();
  const cancel = () => {
    if (!pending) onClose();
  };
  const remove = async () => {
    setPending(true);
    setError(undefined);
    try {
      await shell.removeProject(
        project,
        closing.map((tab) => tab.id),
      );
      onRemoved();
    } catch (failure) {
      setError(messageOf(failure));
      setPending(false);
    }
  };
  return (
    <Dialog
      size="sm"
      destructive
      title={`Remove ${project.name} from the workspace?`}
      description={`${project.path} on ${host} is not deleted.`}
      onClose={cancel}
      footer={
        <>
          <Button disabled={pending} onClick={cancel}>
            Cancel
          </Button>
          <Button disabled={pending} variant="danger" onClick={() => void remove()}>
            {pending ? "Removing…" : "Remove project"}
          </Button>
        </>
      }
    >
      {closing.length > 0 ? (
        <>
          <p>These tabs will close:</p>
          <ul className="list-disc pl-5">
            {closing.map((tab) => (
              <li key={tab.id}>{names.get(tab.id) || "Terminal"}</li>
            ))}
          </ul>
          {[...effects].map((line) => (
            <p key={line}>{line}</p>
          ))}
        </>
      ) : (
        <p>No tabs are open in this project.</p>
      )}
      {error && (
        <p role="alert" className="text-error">
          {error}
        </p>
      )}
    </Dialog>
  );
}
