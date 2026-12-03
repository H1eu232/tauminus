// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useId, useState } from "react";

import { Button } from "@/design/Button.tsx";
import { Dialog } from "@/design/Dialog.tsx";
import { TextInput } from "@/design/Field.tsx";
import { Pill } from "@/design/Pill.tsx";

import type { GuardRequest } from "./command-guard.ts";
import { visibleText } from "./visible-text.ts";

interface GuardQuestionProps {
  request: GuardRequest;
  /** The folder of the pane's project, when it has one. */
  project?: string | undefined;
  onAnswer: (run: boolean) => void;
}

/**
 * The prod guard's question about one command or paste: on a high-impact
 * verdict the user types the host's name, otherwise the confirm dialog
 * with Cancel focused (ADR 0006). Each question mounts anew: the
 * controller clears one before it asks the next.
 */
export function GuardQuestion({ request, project, onAnswer }: GuardQuestionProps) {
  return request.typed ? (
    <ProductionDialog request={request} project={project} onAnswer={onAnswer} />
  ) : (
    <ConfirmDialog request={request} onAnswer={onAnswer} />
  );
}

/** Asks before a command runs, or a paste lands, on a guarded host. Cancel has focus. */
function ConfirmDialog({ request, onAnswer }: GuardQuestionProps) {
  const host = visibleText(request.host);
  const lines = request.text.split("\n").filter((line) => line.trim() !== "").length;
  const title =
    request.kind === "paste"
      ? `Paste ${lines === 1 ? "1 line" : `${lines} lines`} into ${host}?`
      : `Run this on ${host}?`;
  return (
    <Dialog
      size="sm"
      title={title}
      destructive
      onClose={() => onAnswer(false)}
      footer={
        <>
          <Button onClick={() => onAnswer(false)}>Cancel</Button>
          <Button variant="danger" onClick={() => onAnswer(true)}>
            {request.kind === "paste" ? "Paste" : "Run"}
          </Button>
        </>
      }
    >
      <div data-testid="guard-dialog">
        <Shown request={request} />
        {request.findings.length === 0 && <p className="mt-3">Each line runs as it arrives.</p>}
      </div>
    </Dialog>
  );
}

/**
 * Run on production: the exact command, the host and the project, and a
 * field that must hold the host's name, every character and case, before
 * the run button works. Typing makes the dialog dirty, so Escape asks
 * before it throws the text away.
 */
function ProductionDialog({ request, project, onAnswer }: GuardQuestionProps) {
  const [typed, setTyped] = useState("");
  const fieldId = useId();
  const host = request.host;
  // An empty name would match an empty field: such a host cannot confirm.
  const matches = host !== "" && typed === host;
  const shownHost = visibleText(host);
  const action = request.kind === "paste" ? `Paste into ${shownHost}` : `Run on ${shownHost}`;
  return (
    <Dialog
      size="sm"
      title={<span className="text-prod">Run on production?</span>}
      label="Confirm production command"
      dirty={typed !== ""}
      onClose={() => onAnswer(false)}
      footer={
        <>
          <Button onClick={() => onAnswer(false)}>Cancel</Button>
          <Button
            variant="danger"
            disabled={!matches}
            reason={`Type ${shownHost} to confirm`}
            onClick={() => {
              if (matches) onAnswer(true);
            }}
          >
            {action}
          </Button>
        </>
      }
    >
      <div data-testid="guard-dialog" data-typed>
        <p className="mb-2">
          <Pill tone="prod">Production</Pill>
        </p>
        <Shown request={request} />
        <p className="mt-3">
          {request.kind === "paste" ? "It will be pasted into " : "It will run on "}
          <strong>{shownHost}</strong>
          {project ? ` (${visibleText(project)})` : ""}. This can stop or remove live data.
        </p>
        <div className="tm-field mt-3">
          <label htmlFor={fieldId} className="tm-field-label">
            Type <strong>{shownHost}</strong> to confirm
          </label>
          <TextInput
            id={fieldId}
            aria-label="Type the host name to confirm"
            autoComplete="off"
            autoCapitalize="off"
            autoCorrect="off"
            spellCheck={false}
            value={typed}
            onChange={(event) => setTyped(event.target.value)}
          />
        </div>
      </div>
    </Dialog>
  );
}

/** The text as it would run, controls and invisible characters shown, and the findings. */
function Shown({ request }: { request: GuardRequest }) {
  return (
    <>
      <pre
        data-testid="guard-text"
        className="max-h-48 overflow-auto rounded-lg border border-line bg-terminal p-2.5 font-mono text-xs break-all whitespace-pre-wrap"
      >
        {visibleText(request.text, Number.POSITIVE_INFINITY)}
      </pre>
      {request.findings.length > 0 && (
        <ul className="mt-3 list-disc space-y-1 pl-5" data-testid="guard-findings">
          {request.findings.map((finding) => (
            <li key={`${finding.rule}:${finding.command}`}>
              <span className="font-medium">{capitalize(finding.reason)}</span>
              {finding.command && (
                <>
                  : <code className="break-all">{visibleText(finding.command)}</code>
                </>
              )}
            </li>
          ))}
        </ul>
      )}
    </>
  );
}

function capitalize(text: string): string {
  return text.charAt(0).toUpperCase() + text.slice(1);
}
