// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useCallback, useEffect, useRef, useState } from "react";
import { Button, Select } from "@/design/index.ts";
import { isBusy } from "@/features/settings-dialog/write.ts";
import { InstallDialog } from "@/features/settings-dialog/InstallDialog.tsx";
import type { HostChoice } from "@/features/settings-dialog/SettingsDialog.tsx";
import type {
  HostDependenciesClient,
  HostDependencyView,
  InstallClient,
  InstallRuntime,
} from "@/ipc/index.ts";

const labels: Record<string, string> = {
  tmux: "tmux",
  herdr: "Herdr Core",
  claude: "Claude Code",
  codex: "Codex",
  opencode: "OpenCode",
  gemini: "Gemini CLI",
};
const states: Record<HostDependencyView["status"], string> = {
  unknown: "Unknown",
  notInstalled: "Not installed",
  upToDate: "Up to date",
  updateAvailable: "Update available",
  unsupported: "Unsupported",
  checkFailed: "Check failed",
};

export function canUpdate(
  row: HostDependencyView,
  online: boolean,
  checking: boolean,
): string | null {
  if (!online) return "Host is offline";
  if (checking) return "A dependency check is running";
  if (row.status === "checkFailed") return row.reason ?? "Check the host again";
  if (row.reason) return row.reason;
  if (row.action === "install" && row.status === "notInstalled") return null;
  if (row.action === "update" && row.status === "updateAvailable") return null;
  return states[row.status];
}

type Checked = ReturnType<HostDependenciesClient["check"]>;
const pendingChecks = new WeakMap<HostDependenciesClient, Map<string, Checked>>();

type Operation = { runtime: InstallRuntime; operation: "install" | "update"; recover?: boolean };
interface Props {
  client: HostDependenciesClient;
  installs?: InstallClient | undefined;
  hosts: readonly HostChoice[];
  scope?: string | undefined;
}

const local = { id: null, name: "This computer", online: true, ssh: true, endpoint: "" } as const;

export function HostDependenciesSection({ client, installs, hosts, scope }: Props) {
  const [choice, setChoice] = useState<string>();
  const selected = scope === undefined ? choice : "host:" + scope;
  const host = selected === "local" ? local : hosts.find((h) => "host:" + h.id === selected);
  if (choice !== undefined && !host && scope === undefined) setChoice(undefined);
  return (
    <section className="tm-set-upd-section" aria-label="Host dependencies">
      <div className="tm-set-subhead">
        <h3 className="tm-set-gh">Host dependencies</h3>
        {scope === undefined ? (
          <Select
            aria-label="Dependency host"
            placeholder="Choose a host"
            value={host ? selected : undefined}
            onChange={setChoice}
            options={[
              { value: "local", label: local.name },
              ...hosts.map((h) => ({ value: "host:" + h.id, label: h.name })),
            ]}
          />
        ) : (
          <span>{host?.name}</span>
        )}
      </div>
      {host &&
        (host.ssh === false ? (
          <p className="tm-set-note">Dependency checks require an SSH host or This computer.</p>
        ) : (
          <HostInventory
            key={JSON.stringify([host.id, host.endpoint])}
            client={client}
            installs={installs}
            host={host.id}
            endpoint={host.endpoint ?? ""}
            name={host.name}
            online={host.online === true}
          />
        ))}
    </section>
  );
}

function HostInventory({
  client,
  installs,
  host,
  endpoint,
  name,
  online,
}: Pick<Props, "client" | "installs"> & {
  host: string | null;
  endpoint: string;
  name: string;
  online: boolean;
}) {
  const [rows, setRows] = useState<HostDependencyView[]>([]);
  const [checking, setChecking] = useState(false);
  const [error, setError] = useState<string>();
  const [checkFailed, setCheckFailed] = useState(false);
  const [dialog, setDialog] = useState<Operation>();
  const [slot, setSlot] = useState<Operation>();
  const current = useRef<object>(undefined);
  const alive = useRef(false);
  const slotRead = useRef<object>(undefined);
  const readSlot = useCallback(() => {
    const mine = {};
    slotRead.current = mine;
    installs?.status(host).then(
      (status) => {
        if (!alive.current || mine !== slotRead.current) return;
        setSlot(
          status.phase === "idle"
            ? undefined
            : { runtime: "tmux", operation: status.plan?.operation ?? "install", recover: true },
        );
      },
      () => undefined,
    );
  }, [host, installs]);
  const read = useCallback(
    (check: boolean) => {
      if (!alive.current) return;
      const mine = {};
      current.current = mine;
      const key = JSON.stringify([host, endpoint]);
      const group = pendingChecks.get(client) ?? new Map<string, Checked>();
      let checkingHost = group.get(key);
      if (check && !checkingHost) {
        checkingHost = client.check(host);
        group.set(key, checkingHost);
        pendingChecks.set(client, group);
        const release = () => group.delete(key);
        void checkingHost.then(release, release);
      }
      setChecking(checkingHost !== undefined);
      setError(undefined);
      // Reopening a host waits for its existing check. Keep its saved rows visible meanwhile.
      if (!check && checkingHost) {
        void client.get(host).then(
          (view) => {
            if (current.current === mine && group.has(key)) setRows(view.rows);
          },
          () => undefined,
        );
      }
      const job = checkingHost ?? client.get(host);
      void job
        .then(
          (view) => {
            if (current.current !== mine) return;
            setRows(view.rows);
            setCheckFailed(false);
          },
          (cause: unknown) => {
            if (current.current !== mine) return;
            const busy = checkingHost !== undefined && isBusy(cause);
            setError(cause instanceof Error ? cause.message : String(cause));
            setCheckFailed(checkingHost !== undefined && !busy);
            if (busy) readSlot();
            if (checkingHost) {
              // The failed check may have overtaken the initial read of the saved inventory.
              void client.get(host).then(
                (saved) => {
                  if (current.current === mine) setRows(saved.rows);
                },
                () => undefined,
              );
            }
          },
        )
        .finally(() => {
          if (current.current === mine) setChecking(false);
        });
    },
    [client, host, endpoint, readSlot],
  );

  useEffect(() => {
    alive.current = true;
    read(false);
    readSlot();
    return () => {
      alive.current = false;
      current.current = undefined;
      slotRead.current = undefined;
    };
  }, [read, readSlot]);

  const busy = checking || Boolean(slot);
  const blocked = !online
    ? "Host is offline"
    : checking
      ? "A dependency check is running"
      : slot
        ? "Review the current operation first"
        : undefined;
  return (
    <>
      <div className="tm-set-subhead">
        <Button
          size="sm"
          disabled={busy || !online}
          {...(blocked ? { reason: blocked } : {})}
          onClick={() => read(true)}
        >
          {checking ? "Checking…" : "Check dependencies"}
        </Button>
        {slot && installs ? (
          <Button size="sm" onClick={() => setDialog(slot)}>
            View operation
          </Button>
        ) : null}
      </div>
      {!online ? <p className="tm-set-note">Host is offline</p> : null}
      {error ? (
        <p role="alert">
          {checkFailed ? "Check failed. " : ""}
          {error}
        </p>
      ) : null}
      {rows.map((row) => {
        const runtime = row.id === "tmux" ? "tmux" : row.id === "herdr" ? "herdr-core" : undefined;
        const reason =
          blocked ?? (checkFailed ? "Check the host again" : canUpdate(row, online, checking));
        const action = row.action ?? (row.status === "notInstalled" ? "install" : "update");
        return (
          <section key={row.id} aria-label={labels[row.id] ?? row.id} className="tm-set-upd">
            <div className="tm-set-subhead">
              <h4>{labels[row.id] ?? row.id}</h4>
              <output>{checkFailed ? "Check failed" : states[row.status]}</output>
            </div>
            <dl className="tm-set-kv">
              <dt>Installed version</dt>
              <dd>{row.version ?? "Unknown"}</dd>
              {runtime ? (
                <>
                  <dt>Available version</dt>
                  <dd>{row.availableVersion ?? "Unknown"}</dd>
                </>
              ) : null}
              <dt>{runtime ? "Install source" : "Managed by"}</dt>
              <dd>{row.source ?? "Unknown"}</dd>
              {runtime ? (
                <>
                  <dt>Required permission</dt>
                  <dd>{row.permission ?? "Unknown"}</dd>
                  <dt>Compatibility</dt>
                  <dd>{row.compatibility ?? "Unknown"}</dd>
                </>
              ) : null}
              <dt>Last checked</dt>
              <dd>{row.checkedMs === null ? "Never" : new Date(row.checkedMs).toLocaleString()}</dd>
            </dl>
            {row.reason ? <p className="tm-set-note">{row.reason}</p> : null}
            <div>
              {runtime && installs ? (
                <Button
                  size="sm"
                  disabled={Boolean(reason)}
                  {...(reason ? { reason } : {})}
                  onClick={() => setDialog({ runtime, operation: action })}
                >
                  {action === "install" ? "Install" : "Update"}
                </Button>
              ) : null}
              {row.instructions ? (
                <details>
                  <summary>Open instructions</summary>
                  <p className="whitespace-pre-wrap">{row.instructions}</p>
                </details>
              ) : null}
            </div>
          </section>
        );
      })}
      {dialog && installs ? (
        <InstallDialog
          client={installs}
          host={host}
          label={name}
          runtime={dialog.runtime}
          operation={dialog.operation}
          recover={dialog.recover}
          blocked={!online ? "Host is offline" : undefined}
          onReleased={readSlot}
          onEnded={() => {
            read(false);
            readSlot();
          }}
          onClose={() => {
            setDialog(undefined);
            readSlot();
          }}
        />
      ) : null}
    </>
  );
}
