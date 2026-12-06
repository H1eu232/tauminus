// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { Button } from "@/design/Button.tsx";
import { Dialog } from "@/design/Dialog.tsx";

import { HERDR_ATTACH_NOTICE, type SessionRef, sessionDetail } from "./session-rows.ts";

/**
 * Asks before a Herdr terminal attaches from the tree (ADR 0044). Discovery
 * read the core's socket and ran nothing; the attach runs the Herdr command
 * on the host, and that command starts a stopped core. Nothing runs until the
 * person chooses Attach.
 */
export function HerdrAttachDialog({
  session,
  host,
  onAttach,
  onClose,
}: {
  session: SessionRef;
  /** The host's label, as the tree names it. */
  host: string;
  onAttach: () => void;
  onClose: () => void;
}) {
  return (
    <Dialog
      size="sm"
      title={`Attach Herdr terminal ${session.name}?`}
      description={`${session.id} on ${host}, ${sessionDetail(session)}.`}
      onClose={onClose}
      footer={
        <>
          <Button onClick={onClose}>Cancel</Button>
          <Button variant="primary" onClick={onAttach}>
            Attach
          </Button>
        </>
      }
    >
      <p>{HERDR_ATTACH_NOTICE}</p>
    </Dialog>
  );
}
