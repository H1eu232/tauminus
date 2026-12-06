// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useEffect, useId, useRef, useState, useSyncExternalStore } from "react";
import type { AppShell, WorkspaceAction } from "@/app/shell.ts";
import { Button } from "@/design/Button.tsx";
import { Dialog } from "@/design/Dialog.tsx";
import { Field, TextInput } from "@/design/Field.tsx";
import { Select } from "@/design/Select.tsx";
import { messageOf } from "@/features/hosts/hosts-store.ts";

export function NamedWorkspaceDialog({
  action,
  shell,
}: {
  action: WorkspaceAction;
  shell: AppShell;
}) {
  if (action === "retained") return <RetainedTerminals shell={shell} />;
  return <SavedWorkspaceDialog action={action} shell={shell} />;
}

function RetainedTerminals({ shell }: { shell: AppShell }) {
  const terminals = useSyncExternalStore(
    shell.workspace.subscribe,
    shell.workspace.getRetainedTerminals,
  );
  const close = () => shell.setWorkspaceAction(undefined);
  return (
    <Dialog size="sm" title="Return to running terminal" onClose={close}>
      {terminals.length === 0 && <p>No terminals from previous workspaces are running.</p>}
      {terminals.map(({ paneId, tab, terminal }) => (
        <Button
          key={paneId}
          onClick={() => {
            shell.workspace.returnRetained(paneId);
            close();
            shell.closeStart();
            shell.focusActivePane();
          }}
        >
          {tab.name || terminal.title || "Terminal"} ·{" "}
          {terminal.spec.kind === "serial" ? terminal.spec.port.path : (tab.folder ?? tab.project)}{" "}
          · {paneId}
        </Button>
      ))}
    </Dialog>
  );
}

function SavedWorkspaceDialog({
  action,
  shell,
}: {
  action: Exclude<WorkspaceAction, "retained">;
  shell: AppShell;
}) {
  const client = shell.namedWorkspaces;
  const [names, setNames] = useState<{ id: string; name: string }[]>();
  const [selected, setSelected] = useState<string>();
  const [name, setName] = useState("");
  const [problem, setProblem] = useState<string>();
  const [busy, setBusy] = useState(false);
  const submitting = useRef(false);
  const formId = useId();
  useEffect(() => {
    if (!client || action === "save") return undefined;
    let live = true;
    client
      .listNamed()
      .then((list) => {
        if (live) {
          setNames(list);
          setSelected(list[0]?.id);
        }
      })
      .catch((error: unknown) => {
        if (live) setProblem(messageOf(error));
      });
    return () => {
      live = false;
    };
  }, [action, client]);
  const close = () => shell.setWorkspaceAction(undefined);
  const submit = async () => {
    if (!client || submitting.current) return;
    if (action === "save" && (!name.trim() || Array.from(name).length > 64)) {
      setProblem("Enter a workspace name of 1 to 64 characters.");
      return;
    }
    if (action !== "save" && !selected) return;
    submitting.current = true;
    setBusy(true);
    try {
      if (action === "save") await shell.saveNamedWorkspace(name);
      else if (action === "open") await shell.openNamedWorkspace(selected!);
      else await client.deleteNamed(selected!);
      close();
    } catch (error) {
      setProblem(messageOf(error));
    } finally {
      submitting.current = false;
      setBusy(false);
    }
  };
  const verb = action === "save" ? "Save" : action === "open" ? "Open" : "Delete";
  return (
    <Dialog
      size="sm"
      title={action === "save" ? "Save workspace as" : verb + " workspace"}
      onClose={() => {
        if (!submitting.current) close();
      }}
      destructive={action === "delete"}
      footer={
        <>
          <Button onClick={close} disabled={busy}>
            Cancel
          </Button>
          <Button
            type="submit"
            form={formId}
            variant={action === "delete" ? "danger" : "primary"}
            disabled={busy || (action !== "save" && !selected)}
          >
            {verb}
          </Button>
        </>
      }
    >
      <form
        id={formId}
        onSubmit={(event) => {
          event.preventDefault();
          void submit();
        }}
      >
        {action === "save" ? (
          <Field label="Workspace name" error={problem}>
            {(props) => (
              <TextInput
                {...props}
                value={name}
                onChange={(e) => {
                  setName(e.target.value);
                  setProblem(undefined);
                }}
              />
            )}
          </Field>
        ) : (
          <Field label="Workspace" error={problem}>
            {(props) => (
              <Select
                {...props}
                value={selected}
                options={(names ?? []).map((w) => ({ value: w.id, label: w.name }))}
                placeholder={names ? "No saved workspaces" : "Loading workspaces..."}
                onChange={(id) => {
                  setSelected(id);
                  setProblem(undefined);
                }}
              />
            )}
          </Field>
        )}
      </form>
    </Dialog>
  );
}
