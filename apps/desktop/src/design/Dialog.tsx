// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { type ReactNode, type RefObject, useEffect, useId, useRef, useState } from "react";
import { createPortal } from "react-dom";

import { IconButton, Button } from "./Button.tsx";
import { cx } from "./cx.ts";
import { initialFocusTarget, LAYER_ATTR, useModalFocus } from "./focus.ts";
import { Close } from "./icons.tsx";

/** Widths in px: sm 440, md 540, lg 900, palette 600. The sizes live in primitives.css. */
export type DialogSize = "sm" | "md" | "lg" | "palette";

export interface DialogProps {
  title?: ReactNode;
  description?: ReactNode;
  size?: DialogSize;
  onClose: () => void;
  footer?: ReactNode;
  children?: ReactNode;
  /** Accessible name. Defaults to the title when it is a string. */
  label?: string;
  /** Unsaved input: Escape, the scrim and Close ask Keep editing or Discard, in place. */
  dirty?: boolean;
  /** A dispatched save must finish before the user can dismiss its result. */
  dismissBlocked?: string | undefined;
  /**
   * Filled with `leave(then)`, the one way out of a dirty dialog: it runs `then`
   * at once when nothing is unsaved, and otherwise asks Keep editing or Discard
   * first and runs `then` only on Discard. Escape, the scrim and Close go
   * through it with `onClose`; an action that leaves for somewhere else (to
   * another surface) uses it with its own `then`.
   */
  leaveRef?: RefObject<((then: () => void) => void) | null>;
  /** No header, for content that draws its own (the palette). */
  bare?: boolean;
  className?: string;
  /**
   * The action confirms something that cannot be undone: focus lands on Cancel
   * and Enter is ignored for 300 ms after the dialog opens.
   */
  destructive?: boolean;
  /** "top" pins the top edge so the box does not jump as its content grows (the palette). */
  anchor?: "center" | "top";
}

/**
 * The one modal. Focus goes to [data-autofocus], else the first field, else
 * the primary button; Tab wraps; closing returns focus to the opener. A dirty
 * dialog swaps its content for a Keep editing / Discard question instead of
 * stacking a second modal, and keeps the form mounted so nothing typed is lost.
 */
export function Dialog({
  title,
  description,
  size = "md",
  onClose,
  footer,
  children,
  label,
  dirty = false,
  dismissBlocked,
  leaveRef,
  bare = false,
  destructive = false,
  className,
  anchor = "center",
}: DialogProps) {
  const ref = useRef<HTMLDivElement>(null);
  const confirmRef = useRef<HTMLDivElement>(null);
  const resume = useRef<HTMLElement | null>(null);
  const [asking, setAsking] = useState(false);
  /** What Discard does instead of closing, when the question was asked for another exit. */
  const [after, setAfter] = useState<(() => void) | undefined>();
  const titleId = useId();
  const descId = useId();
  // A bare dialog renders no heading, so it cannot be named by one.
  const named = label === undefined && Boolean(title) && !bare;
  const name = label ?? (typeof title === "string" ? title : "this dialog");

  const ask = () => {
    resume.current =
      document.activeElement instanceof HTMLElement && ref.current?.contains(document.activeElement)
        ? document.activeElement
        : null;
    setAsking(true);
  };
  const leave = (then: () => void) => {
    if (!dirty) {
      then();
      return;
    }
    // A question already open waits for its answer, and Discard leaves this
    // way instead: an exit never skips the question.
    setAfter(() => then);
    if (!asking) ask();
  };
  // The newest `leave` for whoever holds the ref; set after the render, not in it.
  useEffect(() => {
    if (!leaveRef) return undefined;
    leaveRef.current = leave;
    return () => {
      leaveRef.current = null;
    };
  });
  const tryClose = () => {
    if (dirty || !dismissBlocked) leave(onClose);
  };
  const keepEditing = () => {
    setAfter(undefined);
    setAsking(false);
  };
  const discard = () => {
    const then = after ?? onClose;
    setAfter(undefined);
    if (after) setAsking(false);
    then();
  };
  useModalFocus(ref, {
    onEscape: () => (asking ? keepEditing() : tryClose()),
    destructive,
  });

  const first = useRef(true);
  useEffect(() => {
    if (first.current) {
      first.current = false;
      return;
    }
    if (asking) {
      confirmRef.current?.querySelector<HTMLElement>("[data-autofocus]")?.focus();
    } else {
      const back = resume.current;
      const root = ref.current;
      (back?.isConnected ? back : root ? initialFocusTarget(root, destructive) : null)?.focus();
    }
  }, [asking, destructive]);

  return createPortal(
    <div
      className={cx("tm-scrim", anchor === "top" && "tm-anchor-top")}
      role="presentation"
      {...{ [LAYER_ATTR]: "" }}
      // A press on the scrim must not move focus to the page behind.
      onMouseDown={(e) => {
        if (e.target === e.currentTarget) e.preventDefault();
      }}
      onPointerDown={(e) => {
        // While the confirmation shows, outside presses leave it open: the
        // typed text is lost only by Discard.
        if (e.target === e.currentTarget && !asking) tryClose();
      }}
    >
      <div
        ref={ref}
        className={cx("tm-dialog", `tm-size-${size}`, className)}
        role="dialog"
        aria-modal="true"
        aria-label={named ? undefined : (label ?? (typeof title === "string" ? title : "Dialog"))}
        aria-labelledby={named ? titleId : undefined}
        aria-describedby={description && !bare ? descId : undefined}
        tabIndex={-1}
      >
        <div ref={confirmRef} className="tm-dialog-confirm" hidden={!asking}>
          {asking ? (
            <>
              <div className="tm-dialog-head">
                <div className="tm-dialog-titles">
                  <h2>Discard unsaved input?</h2>
                </div>
              </div>
              <div className="tm-dialog-body">
                <p>What you typed in “{name}” will be lost.</p>
              </div>
              <div className="tm-dialog-foot">
                <Button data-autofocus onClick={keepEditing}>
                  Keep editing
                </Button>
                <Button
                  variant="danger"
                  disabled={Boolean(dismissBlocked)}
                  {...(dismissBlocked && { reason: dismissBlocked })}
                  onClick={discard}
                >
                  Discard
                </Button>
              </div>
            </>
          ) : null}
        </div>
        <div className="tm-dialog-main" hidden={asking}>
          {bare ? null : (
            <div className="tm-dialog-head">
              <div className="tm-dialog-titles">
                <h2 id={titleId}>{title}</h2>
                {description ? <p id={descId}>{description}</p> : null}
              </div>
              <IconButton
                label="Close"
                icon={<Close />}
                disabled={!dirty && Boolean(dismissBlocked)}
                {...(dismissBlocked && { reason: dismissBlocked })}
                onClick={tryClose}
              />
            </div>
          )}
          <div className="tm-dialog-body">{children}</div>
          {footer ? <div className="tm-dialog-foot">{footer}</div> : null}
        </div>
      </div>
    </div>,
    document.body,
  );
}
