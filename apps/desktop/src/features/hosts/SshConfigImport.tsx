// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Add host's Import from SSH config mode (spec 4.4-R2): the aliases of
// `~/.ssh/config`, read with `ssh -G` once the user asks, each with what
// importing it would do. The user chooses some; the import saves them
// without connecting (spec 20-R5), from the reading the user saw.

import { type ReactNode, useEffect, useId, useRef, useState, useSyncExternalStore } from "react";

import type { AppShell } from "@/app/shell.ts";
import { Button } from "@/design/Button.tsx";
import { Checkbox } from "@/design/Controls.tsx";
import { Warning } from "@/design/icons.tsx";
import type { SshConfigImported, SshConfigPreview } from "@/ipc/index.ts";

import {
  configBlocked,
  configIdentity,
  configTarget,
  hostCount,
  importedMessage,
  partialImport,
} from "./add-host.ts";
import { messageOf } from "./hosts-store.ts";

/** Skips a report shows at once; the rest it lists behind a disclosure. */
const LISTED_SKIPS = 10;

/** What the mode shows: its body and its footer's buttons. */
export interface ModeView {
  body: ReactNode;
  footer: ReactNode;
  /** An import is saving: the dialog stays open, on this mode, until it ends. */
  saving: boolean;
  /**
   * An import this dialog started runs detached: the dialog can close, but
   * while it stays open it stays on this mode until the import ends.
   */
  holdsMode?: boolean;
}

/** Absent until the user asks for the config to be read. */
type Reading =
  | { kind: "reading" }
  | { kind: "read"; preview: SshConfigPreview }
  | { kind: "failed"; message: string };

/**
 * The mode's state and view. It reads the config only when the user asks,
 * after the warning about `Match exec` shows, and keeps the reading and the
 * choice while another mode shows.
 */
export function useSshConfigImport({
  shell,
  onClose,
  onImported,
}: {
  shell: AppShell;
  /** Cancel. */
  onClose: () => void;
  /** Leaves the dialog after an import that saved every chosen host. */
  onImported: () => void;
}): ModeView {
  const [reading, setReading] = useState<Reading>();
  const [chosen, setChosen] = useState<ReadonlySet<number>>(new Set());
  const [importing, setImporting] = useState(false);
  const { sshImport } = useSyncExternalStore(shell.hosts.subscribe, shell.hosts.getSnapshot);
  const finalizing = sshImport?.kind === "finalizing";
  const [report, setReport] = useState<{ done: SshConfigImported; count: number }>();
  const completed = sshImport?.kind === "complete" ? sshImport : !sshImport ? report : undefined;
  const rowId = useId();
  const warningId = useId();
  // The reading asked last: an answer to an earlier one changes nothing.
  const asked = useRef(0);
  // Whether the dialog is still open: an answer that comes after it closed
  // changes nothing. Set on mount, not only at first, as a remount sets it
  // again (React's Strict Mode mounts twice).
  const alive = useRef(false);
  useEffect(() => {
    alive.current = true;
    return () => {
      alive.current = false;
    };
  }, []);

  // `ssh -G` runs the config's Match exec lines: it runs only from here,
  // which the Read button calls, never as the mode shows.
  const read = () => {
    if (importing || finalizing) return;
    shell.hosts.clearSshImportReport();
    const mine = ++asked.current;
    setReading({ kind: "reading" });
    setChosen(new Set());
    setReport(undefined);
    shell.hosts.sshConfigPreview().then(
      (preview) => mine === asked.current && setReading({ kind: "read", preview }),
      (error: unknown) =>
        mine === asked.current && setReading({ kind: "failed", message: messageOf(error) }),
    );
  };

  const preview =
    sshImport?.kind === "complete"
      ? sshImport.done.preview
      : reading?.kind === "read"
        ? reading.preview
        : undefined;
  const picked = preview
    ? [...chosen].filter((at) => preview.hosts[at] && !configBlocked(preview.hosts[at]))
    : [];

  const importChosen = async () => {
    if (!preview || picked.length === 0 || importing || finalizing) return;
    shell.hosts.clearSshImportReport();
    let background = false;
    const mine = asked.current;
    setImporting(true);
    try {
      const done = await shell.hosts.importSshConfig(preview.token, picked, () => {
        background = true;
      });
      if (background) {
        if (done.result.skippedCount === 0 && !done.durabilityWarning)
          shell.toast(importedMessage(done.result.added));
        return;
      }
      if (!alive.current || mine !== asked.current) return;
      // The list as it is now, which a dialog kept open for a draft shows.
      setReading({ kind: "read", preview: done.preview });
      setChosen(new Set());
      if (done.result.skippedCount === 0 && !done.durabilityWarning) {
        shell.toast(importedMessage(done.result.added));
        onImported();
        return;
      }
      setReport({ done, count: picked.length });
    } catch (error) {
      if (!background && alive.current && mine === asked.current)
        setReading({ kind: "failed", message: messageOf(error) });
    } finally {
      if (alive.current && mine === asked.current) setImporting(false);
    }
  };

  const toggle = (at: number, on: boolean) =>
    setChosen((all) => {
      const next = new Set(all);
      if (on) next.add(at);
      else next.delete(at);
      return next;
    });

  const body = (
    <div>
      <p id={warningId} className="m-0 text-xs text-muted">
        Each alias is read with <code>ssh -G</code>, as ssh reads it: Match exec lines in your
        config run too. Nothing connects, and an import only saves.
      </p>
      {finalizing && (
        <output>
          The saved host list is still finalizing. You can close this dialog. The import result will
          appear in Hosts.
        </output>
      )}
      {sshImport?.kind === "failed" && (
        <p role="alert">SSH config import failed: {sshImport.message}</p>
      )}
      {completed && <Report done={completed.done} chosen={completed.count} />}
      {reading === undefined && !finalizing && (
        <Button
          size="sm"
          disabled={importing}
          className="mt-3"
          aria-describedby={warningId}
          onClick={read}
        >
          Read ~/.ssh/config
        </Button>
      )}
      {reading?.kind === "reading" && (
        <output className="mt-3 block text-sm text-muted">Reading ~/.ssh/config…</output>
      )}
      {reading?.kind === "failed" && (
        <div
          role="alert"
          className="mt-3 flex gap-2 rounded-md border border-danger-line bg-danger-bg px-3 py-2 text-sm"
        >
          <Warning className="mt-0.5 size-4 shrink-0 text-danger" aria-hidden />
          <div className="min-w-0">
            <strong>Could not read ~/.ssh/config</strong>
            <p className="mt-1 mb-0 break-words">{reading.message}</p>
            <Button size="sm" disabled={importing || finalizing} className="mt-2" onClick={read}>
              Read again
            </Button>
          </div>
        </div>
      )}
      {preview && (
        <>
          <p className="mt-3 mb-1 text-xs text-muted">
            {hostCount(preview.total)} in ~/.ssh/config on This computer
            {preview.total > preview.hosts.length &&
              `; the first ${preview.hosts.length.toLocaleString("en")} are listed`}
          </p>
          {preview.hosts.length === 0 ? (
            <p className="m-0 text-sm">~/.ssh/config names no hosts.</p>
          ) : (
            <ul aria-label="Hosts in ~/.ssh/config" className="m-0 list-none p-0">
              {preview.hosts.map((host, at) => {
                const blocked = configBlocked(host);
                const identity = configIdentity(host);
                return (
                  <li
                    // oxlint-disable-next-line react/no-array-index-key -- aliases may repeat; a reading never reorders
                    key={at}
                    className="flex items-center gap-2 border-b border-line py-1.5"
                  >
                    <Checkbox
                      className="min-w-0 flex-1"
                      checked={!blocked && chosen.has(at)}
                      disabled={blocked !== undefined || importing || finalizing}
                      // Why it cannot be chosen is the text beside it.
                      aria-describedby={blocked === undefined ? undefined : `${rowId}-${at}`}
                      onChange={(event) => toggle(at, event.target.checked)}
                      label={
                        <span className="flex min-w-0 flex-col">
                          <span className="font-mono text-sm break-all">{configTarget(host)}</span>
                          {identity && (
                            <small className="font-mono text-[11px] break-all text-muted">
                              {identity}
                            </small>
                          )}
                        </span>
                      }
                    />
                    {blocked !== undefined && (
                      <small
                        id={`${rowId}-${at}`}
                        className={
                          host.state.kind === "problem"
                            ? "max-w-[45%] text-right text-xs break-words text-danger"
                            : "shrink-0 text-xs text-muted"
                        }
                      >
                        {blocked}
                      </small>
                    )}
                  </li>
                );
              })}
            </ul>
          )}
        </>
      )}
    </div>
  );

  const footer = (
    <>
      <Button disabled={importing && !finalizing} onClick={onClose}>
        {finalizing ? "Close" : "Cancel"}
      </Button>
      <Button
        variant="primary"
        disabled={picked.length === 0 || finalizing}
        reason="Select at least one host that is not added yet"
        busy={importing && !finalizing}
        onClick={() => void importChosen()}
      >
        {`Import selected${picked.length > 0 ? ` (${picked.length})` : ""}`}
      </Button>
    </>
  );
  return { body, footer, saving: importing && !finalizing };
}

/** The visible changes, their durability, and why each skipped host was left out. */
function Report({ done, chosen }: { done: SshConfigImported; chosen: number }) {
  const { result, durabilityWarning } = done;
  if (!durabilityWarning && result.skippedCount === 0)
    return <output>{importedMessage(result.added)}</output>;
  const shown = result.skipped.slice(0, LISTED_SKIPS);
  // The backend lists every skip of an SSH config import, at most the
  // 10,000 aliases one may choose.
  const folded = result.skipped.slice(LISTED_SKIPS);
  return (
    <div
      role="alert"
      className="mt-3 flex gap-2 rounded-md border border-warn-line bg-warn-bg px-3 py-2 text-sm"
    >
      <Warning className="mt-0.5 size-4 shrink-0 text-warn" aria-hidden />
      <div className="min-w-0">
        {durabilityWarning ? (
          <>
            <strong>{durabilityWarning}</strong>
            <p>{`${result.added} of ${hostCount(chosen)} added; ${result.skippedCount} skipped.`}</p>
          </>
        ) : (
          <strong>{partialImport(result, chosen)}</strong>
        )}
        {shown.length > 0 && (
          <ul aria-label="Skipped hosts" className="mt-1 mb-0 pl-4">
            {shown.map((skip, at) => (
              // oxlint-disable-next-line react/no-array-index-key -- aliases may repeat
              <Skip key={at} alias={skip.alias} reason={skip.reason} />
            ))}
          </ul>
        )}
        {folded.length > 0 && (
          <details className="mt-1">
            <summary>{`${folded.length.toLocaleString("en")} more skipped`}</summary>
            <ul aria-label="More skipped hosts" className="mt-1 mb-0 pl-4">
              {folded.map((skip, at) => (
                // oxlint-disable-next-line react/no-array-index-key -- aliases may repeat
                <Skip key={at} alias={skip.alias} reason={skip.reason} />
              ))}
            </ul>
          </details>
        )}
      </div>
    </div>
  );
}

function Skip({ alias, reason }: { alias: string; reason: string }) {
  return (
    <li className="break-words">
      <span className="font-mono">{alias}</span>: {reason}
    </li>
  );
}
