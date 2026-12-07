// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useEffect, useRef, useState, useSyncExternalStore } from "react";

import { PRESS_FOCUS_ATTR } from "@/design/focus.ts";
import { PromptDialog } from "@/features/ssh/PromptDialog.tsx";

import { PaneFailure } from "./PaneFailure.tsx";
import { connectionDetail, connectionOf, runtimeIssue } from "@/features/hosts/host-status.ts";
import type {
  CompletionState,
  LiveSessionStep,
  TerminalController,
  TerminalStatus,
} from "./controller.ts";
import { GuardQuestion } from "./GuardQuestion.tsx";
import { HerdrWaiting } from "./HerdrWaiting.tsx";
import { PasteConfirmDialog } from "./PasteConfirmDialog.tsx";
import { type ZmodemState, SETTLE, formatBytes } from "./zmodem.ts";

interface TerminalViewProps {
  controller: TerminalController;
  className?: string;
  onUnlockVault?: (retry: () => void) => void;
  /** Shows the review of the pane's saved host, then retries. */
  onReview?: (retry: () => void, host: string | undefined) => void;
  /** Opens where the host's runtime is updated, for a core too old to use. */
  onFixRuntime?: (host: string | undefined) => void;
  /** The folder of the pane's own project, for the prod guard and paste questions. */
  project?: string | undefined;
  /** The tab's shown name, for paste target confirmation. */
  tab?: string | undefined;
}

/** The host's padding above and beside the cells; the completion layer copies it. */
const HOST_PAD = "px-3 pt-2";

/** Shows a terminal. Mounting attaches it; unmounting detaches it and keeps the session. */
export function TerminalView({
  controller,
  className,
  onUnlockVault,
  onReview,
  onFixRuntime,
  project,
  tab,
}: TerminalViewProps) {
  const hostRef = useRef<HTMLDivElement>(null);
  const status = useSyncExternalStore(controller.subscribe, controller.getStatus);
  const liveSession = useSyncExternalStore(controller.subscribe, controller.getLiveSession);
  const prompt = useSyncExternalStore(controller.subscribe, controller.getPrompt);
  const guardRequest = useSyncExternalStore(controller.subscribe, controller.getGuardRequest);
  const pasteRequest = useSyncExternalStore(controller.subscribe, controller.getPasteRequest);
  const recording = useSyncExternalStore(controller.subscribe, controller.getRecording);
  const fill = useSyncExternalStore(controller.subscribe, controller.getFill);
  const completion = useSyncExternalStore(controller.subscribe, controller.getCompletion);
  const receive = useSyncExternalStore(controller.subscribe, controller.getZmodem);
  const remote =
    controller.spec.kind !== "local" &&
    !(controller.spec.kind === "plain-agent" && controller.spec.hostId === null);
  const runtime = controller.spec.kind === "runtime" || controller.spec.kind === "runtime-new";

  useEffect(() => {
    const host = hostRef.current;
    if (!host) {
      return undefined;
    }
    controller.attach(host);
    return () => controller.detach();
  }, [controller]);

  return (
    <div className={`relative flex flex-col ${className ?? ""}`} style={{ minWidth: 0 }}>
      {/*
        Sized by the layout alone: with size containment the terminal's own
        width cannot widen the pane, which fit would answer with more columns
        and a wider terminal, a loop that ran 30 times a second on macOS.
        Inline, so no stylesheet can lose it. During folder repair the failed
        terminal is inert so focusing its pane cannot steal the repair field's input.
      */}
      <div
        ref={hostRef}
        inert={status.kind === "failed" && status.projectFolder === true}
        className={`terminal-host min-h-0 flex-1 ${HOST_PAD} pb-1`}
        style={{ minWidth: 0, contain: "strict" }}
        data-testid="terminal-host"
        {...{ [PRESS_FOCUS_ATTR]: "" }}
      />
      {status.kind === "starting" && remote && !prompt && (
        <output className="absolute top-2 right-3 flex items-center gap-2 rounded-full border border-line bg-surface-3 px-3 py-1 text-xs text-muted shadow-lg">
          <span aria-hidden className="size-1.5 rounded-full bg-accent" />
          Connecting to {controller.defaultTitle}…
        </output>
      )}
      {status.kind === "cached" && (
        <CachedPane status={status} liveSession={liveSession} controller={controller} />
      )}
      {controller.restoredLocal && status.kind === "running" && (
        <output className="border-t border-line px-3 py-1 text-xs text-muted">
          The previous local shell ended. A new shell is running.
        </output>
      )}
      {status.kind === "exited" && (
        <output className="block border-t border-line bg-surface-1 px-3 py-1.5 text-xs text-muted">
          {remote ? "Connection closed" : "Process exited"}
          {status.code === null ? "" : ` with code ${status.code}`}
        </output>
      )}
      {status.kind === "failed" &&
        (status.waiting === true ? (
          <HerdrWaiting
            host={controller.defaultTitle}
            onRescan={() => controller.rescanHerdr()}
            onStartCore={controller.startHerdr}
          />
        ) : status.projectFolder ? (
          <div
            role="alert"
            className="flex flex-wrap items-center gap-2 border-t border-line p-2 text-sm"
          >
            <span>{status.message}</span>
            {controller.changeSavedFolder && (
              <form
                className="flex items-center gap-2"
                onSubmit={(event) => {
                  event.preventDefault();
                  const input = event.currentTarget.elements.namedItem("folder");
                  if (!(input instanceof HTMLInputElement) || !input.value) return;
                  const error = controller.changeSavedFolder?.(input.value);
                  if (error) {
                    input.setCustomValidity(error);
                    input.reportValidity();
                  }
                }}
              >
                <label>
                  New folder{" "}
                  <input
                    name="folder"
                    required
                    defaultValue={controller.repairFolder}
                    onInput={(event) => event.currentTarget.setCustomValidity("")}
                  />
                </label>
                <button type="submit" className="btn">
                  Open in this folder
                </button>
              </form>
            )}
            {controller.chooseFolder && (
              <button type="button" className="btn" onClick={controller.chooseFolder}>
                Choose another folder
              </button>
            )}
            <button type="button" className="btn" onClick={() => controller.retry()}>
              Retry
            </button>
          </div>
        ) : status.agentLost === true ? (
          <div
            role="alert"
            className="flex flex-wrap items-center gap-2 border-t border-line bg-surface-1 px-3 py-1 text-xs"
          >
            <span className="min-w-0 flex-1">{status.message}</span>
            <button
              type="button"
              className="btn btn-ghost btn-xs"
              onClick={() => controller.startNewAgent()}
            >
              Start new agent
            </button>
          </div>
        ) : controller.spec.kind === "unavailable" && controller.openFresh ? (
          <div className="flex items-center gap-2 border-t border-line bg-surface-1 px-3 py-1 text-xs">
            <output className="min-w-0 flex-1">{status.message}</output>
            <button type="button" className="btn btn-ghost btn-xs" onClick={controller.openFresh}>
              New terminal
            </button>
          </div>
        ) : remote ? (
          <PaneFailure
            target={controller.defaultTitle}
            code={status.code}
            errorClass={status.errorClass}
            message={status.message}
            docked={runtime || status.afterLoss === true}
            sessionOnHost={controller.spec.kind === "runtime"}
            {...(runtime && controller.newSession ? { onNewSession: controller.newSession } : {})}
            {...(controller.spec.kind === "runtime" &&
            controller.spec.key.instance.startsWith("herdr:")
              ? { herdr: true }
              : {})}
            onRetry={() => controller.retry()}
            {...(controller.rescan ? { onRescan: controller.rescan } : {})}
            {...(onUnlockVault ? { onUnlockVault } : {})}
            {...(onFixRuntime
              ? {
                  onFixRuntime: () =>
                    onFixRuntime(
                      "hostId" in controller.spec
                        ? (controller.spec.hostId ?? undefined)
                        : undefined,
                    ),
                }
              : {})}
            {...(onReview
              ? {
                  onReview: (retry: () => void) =>
                    onReview(
                      retry,
                      "hostId" in controller.spec
                        ? (controller.spec.hostId ?? undefined)
                        : undefined,
                    ),
                }
              : {})}
          />
        ) : (
          <output className="block border-t border-line bg-surface-1 px-3 py-1.5 text-xs text-error">
            Could not start the shell: {status.message}
            {controller.restoredLocal && (
              <button type="button" className="btn ml-2" onClick={() => controller.retry()}>
                Retry
              </button>
            )}
          </output>
        ))}
      {(fill?.kind === "echoed" || fill?.kind === "failed") && (
        <p
          role="alert"
          data-testid={fill.kind === "echoed" ? "password-echoed" : "password-failed"}
          className="absolute right-3 bottom-2 max-w-[70%] rounded-md bg-warn px-2 py-1 text-xs font-medium text-black shadow"
        >
          {fill.kind === "echoed"
            ? "The host showed what was typed: it may not have asked for a password. Ctrl+U clears the line before Enter."
            : `No password typed: ${fill.message}`}
        </p>
      )}
      {completion && <CompletionList controller={controller} completion={completion} />}
      {fill?.kind === "offer" && (
        <button
          type="button"
          tabIndex={-1}
          data-testid="password-fill"
          title={`Types the vault password for ${fill.login}, without Enter`}
          className="btn btn-sm absolute right-3 bottom-2 bg-background text-xs shadow"
          onClick={() => {
            void controller.fillPassword().then((outcome) => {
              if (outcome === "locked") {
                onUnlockVault?.(() => void controller.fillPassword());
              }
            });
            controller.focus();
          }}
        >
          {fill.identity === null
            ? `Type the vault password for ${fill.login}`
            : `Type the password of ${fill.identity} (${fill.login})`}
        </button>
      )}
      {recording && (
        <output
          data-testid="recording-status"
          // Below the Broadcast badge when the pane has one, so both show.
          className="chip chip-prod absolute top-2 right-3 in-data-[broadcast=true]:top-9"
          title="This pane is being recorded"
        >
          ● REC
        </output>
      )}
      {receive && <Receive controller={controller} state={receive} />}
      {prompt && <PromptDialog prompt={prompt} onAnswer={(answer) => controller.answer(answer)} />}
      {guardRequest && (
        <GuardQuestion
          request={guardRequest}
          project={project}
          tab={tab}
          onAnswer={(run) => controller.answerGuard(run)}
        />
      )}
      {!guardRequest && pasteRequest && (
        <PasteConfirmDialog
          request={pasteRequest}
          host={controller.spec.kind === "local" ? "This computer" : controller.defaultTitle}
          project={project}
          tab={tab}
          onAnswer={(paste) => controller.answerPaste(paste)}
        />
      )}
    </div>
  );
}

/**
 * Files the host sends with `sz`: asked first, then their progress, then
 * where they went. Nothing goes back to the host before Receive.
 */
function Receive({ controller, state }: { controller: TerminalController; state: ZmodemState }) {
  // An offer's buttons wait a moment: a click meant for what was there
  // before must not answer it.
  const shownAt = state.kind === "offered" ? state.shownAt : 0;
  const [settledFor, setSettledFor] = useState(0);
  useEffect(() => {
    if (shownAt === 0) return undefined;
    const timer = setTimeout(() => setSettledFor(shownAt), shownAt + SETTLE - performance.now());
    return () => clearTimeout(timer);
  }, [shownAt]);
  const settled = settledFor === shownAt;
  return (
    <output
      data-testid="receive"
      className="flex items-center gap-2 border-t border-line bg-surface-1 px-3 py-1 text-xs"
    >
      {state.kind === "offered" && (
        <>
          <span className="min-w-0 flex-1">
            {state.wants === "receive"
              ? `${controller.defaultTitle} wants to send files (${state.protocol === "trzsz" ? "tsz" : "Zmodem"}). They go to Downloads/Tauminus; Ctrl+C declines.`
              : `${controller.defaultTitle} waits for files (${state.protocol === "trzsz" ? "trz" : "rz"}). Ctrl+C declines.`}
          </span>
          <button
            type="button"
            className="btn btn-primary btn-xs"
            disabled={state.answered || !settled}
            onClick={() => controller.answerZmodem(true)}
          >
            {state.wants === "receive" ? "Receive" : "Choose files…"}
          </button>
          <button
            type="button"
            className="btn btn-ghost btn-xs"
            disabled={state.answered || !settled}
            onClick={() => controller.answerZmodem(false)}
          >
            Decline
          </button>
        </>
      )}
      {state.kind === "moving" && (
        <>
          <span className="min-w-0 flex-1 truncate">
            {state.folder === null ? "Sending" : "Receiving"} {state.name ?? "files"}
            {state.size === null
              ? ` · ${formatBytes(state.bytes)}`
              : ` · ${formatBytes(state.bytes)} of ${formatBytes(state.size)}`}
            <span className="text-faint"> · Ctrl+C stops</span>
          </span>
          {state.size !== null && state.size > 0 && (
            <progress
              className="h-1 w-24"
              max={state.size}
              value={Math.min(state.bytes, state.size)}
              aria-label="Received"
            />
          )}
          <button
            type="button"
            className="btn btn-ghost btn-xs"
            onClick={() => controller.cancelZmodem()}
          >
            Stop
          </button>
        </>
      )}
      {state.kind === "finished" && (
        <>
          <span className="min-w-0 flex-1 truncate">
            {state.files.length === 0
              ? `No file was ${state.folder === null ? "sent" : "received"}`
              : `${state.folder === null ? "Sent" : "Received"} ${names(state.files, state.moreFiles)}`}
            {state.skipped.length > 0 && (
              <span className="text-error">
                {" "}
                {state.folder === null
                  ? " · the host skipped: "
                  : " · skipped, names that cannot be saved: "}
                {names(state.skipped, state.moreSkipped)}
              </span>
            )}
          </span>
          {state.folder !== null && (
            <button
              type="button"
              className="btn btn-ghost btn-xs"
              onClick={() => controller.revealReceived()}
            >
              Show folder
            </button>
          )}
          <button
            type="button"
            className="btn btn-ghost btn-xs"
            onClick={() => controller.dismissZmodem()}
          >
            Close
          </button>
        </>
      )}
      {state.kind === "failed" && (
        <>
          <span className="min-w-0 flex-1 text-error">
            Transfer stopped: {state.reason}. Ctrl+C clears the line and brings the prompt back.
          </span>
          <button
            type="button"
            className="btn btn-ghost btn-xs"
            onClick={() => controller.dismissZmodem()}
          >
            Close
          </button>
        </>
      )}
    </output>
  );
}

/** `a, b and 3 more`. */
function names(list: string[], more: number): string {
  return more > 0 ? `${list.join(", ")} and ${more} more` : list.join(", ");
}

/**
 * A cached screen and its supervised host state (spec 4.6-R6, 4.6-R7): the
 * time it was last known, and input locked until the host reconnects and
 * sends a fresh screen.
 */
function CachedPane({
  status,
  liveSession,
  controller,
}: {
  status: Extract<TerminalStatus, { kind: "cached" }>;
  liveSession: LiveSessionStep | undefined;
  controller: TerminalController;
}) {
  const removed = status.link?.kind === "removed";
  const connection = connectionOf(status.link);
  const notice = status.error ?? cachedConnectionText(status.link);
  const canOpen = !removed && connection?.kind !== "disabled";
  const retrying =
    connection?.kind === "connecting" ||
    connection?.kind === "reconnecting" ||
    (connection?.kind === "needsAttention" && connection.retryAtMs !== null);
  // The time this pane's own screen was last live, not the host's.
  const at = status.since;
  if (liveSession === "comparable") {
    return (
      <div
        data-testid="cached-terminal"
        className="flex flex-wrap items-center gap-2 border-t border-line bg-surface-1 px-3 py-1 text-xs"
      >
        <output className="min-w-0 flex-1">
          Attached again. This session&apos;s client never says when its screen is complete, so the
          cached screen stays and input is locked. Show the live session to discard the cached
          screen and its scrollback. Input opens once the live screen matches the screen Herdr
          paints for it.
        </output>
        <button
          type="button"
          className="btn btn-primary btn-xs"
          onClick={() => controller.showLiveSession()}
        >
          Show live session
        </button>
        {controller.openFresh && (
          <button type="button" className="btn btn-ghost btn-xs" onClick={controller.openFresh}>
            New terminal
          </button>
        )}
      </div>
    );
  }
  if (liveSession === "comparing") {
    return (
      <div
        data-testid="cached-terminal"
        className="flex flex-wrap items-center gap-2 border-t border-line bg-surface-1 px-3 py-1 text-xs"
      >
        <output className="min-w-0 flex-1">
          The screen above is the session&apos;s live output, read only. Its client does not say
          when its screen is complete, so this pane compares it with the screen Herdr paints now,
          and input opens here once they match.
        </output>
        {controller.openFresh && (
          <button type="button" className="btn btn-ghost btn-xs" onClick={controller.openFresh}>
            New terminal
          </button>
        )}
      </div>
    );
  }
  if (liveSession === "offered") {
    return (
      <div
        data-testid="cached-terminal"
        className="flex flex-wrap items-center gap-2 border-t border-line bg-surface-1 px-3 py-1 text-xs"
      >
        <output className="min-w-0 flex-1">
          Attached again. This session&apos;s client never says when its screen is complete and
          cannot be asked to confirm a redraw, so the cached screen stays and input is locked. Show
          the live session to discard the cached screen and its scrollback and watch the session,
          read only.
        </output>
        <button
          type="button"
          className="btn btn-primary btn-xs"
          onClick={() => controller.showLiveSession()}
        >
          Show live session
        </button>
        {controller.openFresh && (
          <button type="button" className="btn btn-ghost btn-xs" onClick={controller.openFresh}>
            New terminal
          </button>
        )}
      </div>
    );
  }
  if (liveSession === "unmarked") {
    return (
      <div
        data-testid="cached-terminal"
        className="flex flex-wrap items-center gap-2 border-t border-line bg-surface-1 px-3 py-1 text-xs"
      >
        <output className="min-w-0 flex-1">
          The screen above is the session&apos;s live output, read only. Its client does not say
          when its screen is complete and cannot be asked to confirm a redraw, so this pane cannot
          verify a fresh screen and input stays locked.
          {controller.openFresh && " Open a new terminal to type."}
        </output>
        {controller.openFresh && (
          <button type="button" className="btn btn-ghost btn-xs" onClick={controller.openFresh}>
            New terminal
          </button>
        )}
      </div>
    );
  }
  if (liveSession === "checking") {
    return (
      <div
        data-testid="cached-terminal"
        className="flex flex-wrap items-center gap-2 border-t border-line bg-surface-1 px-3 py-1 text-xs"
      >
        <output className="min-w-0 flex-1">
          Attached again. tmux was asked to draw the whole screen again, and input opens here once
          it confirms the redraw is complete.
        </output>
        {controller.openFresh && (
          <button type="button" className="btn btn-ghost btn-xs" onClick={controller.openFresh}>
            New terminal
          </button>
        )}
      </div>
    );
  }
  if (liveSession === "marking") {
    return (
      <div
        data-testid="cached-terminal"
        className="flex flex-wrap items-center gap-2 border-t border-line bg-surface-1 px-3 py-1 text-xs"
      >
        <output className="min-w-0 flex-1">
          Attached again. The cached screen is in the scrollback, and the screen above is the
          session&apos;s own, read only until the session says it is complete.
        </output>
        {controller.openFresh && (
          <button type="button" className="btn btn-ghost btn-xs" onClick={controller.openFresh}>
            New terminal
          </button>
        )}
      </div>
    );
  }
  if (controller.canShowLive) {
    return (
      <div
        data-testid="cached-terminal"
        className="flex flex-wrap items-center gap-2 border-t border-line bg-surface-1 px-3 py-1 text-xs"
      >
        <output className="min-w-0 flex-1">
          Attached again. Input opens once the session says its screen is complete. If that does not
          come, show the live screen: the cached one moves to the scrollback.
        </output>
        <button
          type="button"
          className="btn btn-primary btn-xs"
          onClick={() => controller.showLive()}
        >
          Show live screen
        </button>
        {controller.openFresh && (
          <button type="button" className="btn btn-ghost btn-xs" onClick={controller.openFresh}>
            New terminal
          </button>
        )}
      </div>
    );
  }
  return (
    <div
      data-testid="cached-terminal"
      className="flex flex-wrap items-center gap-2 border-t border-line bg-surface-1 px-3 py-1 text-xs"
    >
      <output className="min-w-0 flex-1">
        Cached at {new Date(at).toLocaleTimeString()}. Input is locked until the host reconnects and
        sends a fresh screen. {notice}
      </output>
      {connection && canOpen && connection.kind !== "connecting" && (
        <button
          type="button"
          className="btn btn-ghost btn-xs"
          onClick={() => controller.reconnectNow()}
        >
          Reconnect host
        </button>
      )}
      {retrying && (
        <button
          type="button"
          className="btn btn-ghost btn-xs"
          onClick={() => controller.stopReconnecting()}
        >
          Cancel reconnect
        </button>
      )}
      {controller.openFresh && canOpen && (
        <button type="button" className="btn btn-ghost btn-xs" onClick={controller.openFresh}>
          New terminal
        </button>
      )}
    </div>
  );
}

function cachedConnectionText(link: Extract<TerminalStatus, { kind: "cached" }>["link"]): string {
  if (link?.kind === "removed") return "The saved host was removed.";
  if (link?.kind !== "status") return "The previous connection was lost.";
  if (link.connection.kind === "connected") {
    const issue = runtimeIssue(link.runtime);
    return issue ? sentence(issue) : "The previous session has not been verified.";
  }
  if (link.connection.kind === "disabled") return "This host is disabled.";
  return sentence(connectionDetail(link.connection));
}

function sentence(text: string): string {
  return text.endsWith(".") ? text : `${text}.`;
}

/**
 * The completion list, under the cursor's cell. The keys stay in the
 * terminal, which moves the selection; a click takes an entry.
 */
function CompletionList({
  controller,
  completion,
}: {
  controller: TerminalController;
  completion: CompletionState;
}) {
  const cell = controller.cellSize();
  const start = Math.max(0, (completion.column - completion.current.length) * cell.width);
  return (
    // A layer padded like the host starts where the cells do.
    <div className={`pointer-events-none absolute inset-x-0 top-0 z-10 ${HOST_PAD}`}>
      <div className="relative">
        <ul
          aria-label="Completions"
          data-testid="completion"
          className="pointer-events-auto absolute max-h-64 min-w-48 overflow-auto rounded-lg border border-line-strong bg-surface-2 p-1 font-mono text-xs shadow-lg"
          style={{
            // Under the word, but never past the right edge: near it, the list
            // shifts left to keep its 12rem, and it is never wider than the view.
            left: `min(${start}px, max(0px, 100% - 12rem))`,
            maxWidth: `calc(100% - min(${start}px, max(0px, 100% - 12rem)))`,
            top: (completion.row + 1) * cell.height,
          }}
        >
          {completion.items.map((item, index) => (
            <li key={`${item.kind}:${item.name}`}>
              <button
                type="button"
                tabIndex={-1}
                data-selected={index === completion.selected}
                className={`flex w-full gap-3 rounded px-2 py-0.5 text-left ${
                  index === completion.selected
                    ? "bg-accent-soft text-foreground"
                    : "hover:bg-surface-3"
                }`}
                onMouseDown={(event) => {
                  event.preventDefault();
                  controller.acceptCompletion(index);
                  controller.focus();
                }}
              >
                <span className="shrink-0">{item.name}</span>
                {item.description && (
                  <span className="min-w-0 truncate text-faint">{item.description}</span>
                )}
              </button>
            </li>
          ))}
        </ul>
      </div>
    </div>
  );
}
