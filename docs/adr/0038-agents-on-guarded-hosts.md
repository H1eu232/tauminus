# ADR 0038: Agents on guarded hosts

- Status: accepted
- Date: 2026-11-30

## Context

The prod guard (ADR 0006) holds a command line back when the user presses
Enter in a Tauminus pane on a guarded host. `CommandGuard` in the frontend
calls `Policy::check` from `tauminus-domain` and asks for confirmation.

A coding agent runs its own tool calls on the host. Those commands never pass
through the pane's input, so the guard, the rule that an AI answer runs nothing
by itself (ADR 0022), and the recording of typed input all miss them. Shipping
agents on production hosts without changing this would make the guard's claim
false.

## Decision

### The guard checks agent tool calls

A small helper runs on the host, built from the same `tauminus-domain` lexer
and `Policy` as the pane guard, with the host's rules and allow and deny lists.
It checks shell commands: each agent's approval step calls it before a tool
call runs a command. Tools that run no shell command (file edits, MCP calls)
go through the CLI's own supervised approval. The callers: Claude Code
`PreToolUse` hooks, the Codex approval policy, approval requests from agents
that speak ACP or an app server. A command the policy flags waits for the
user's confirmation in the desktop or on the phone.

The helper fails closed. If it is missing, crashes, or does not answer within
its deadline, the command is denied.

The Tauminus backend that owns the host's policy is authoritative for its
current revision. The helper verifies that revision when it checks a call,
including after an approval wait. A policy change invalidates a held approval;
the call needs a fresh check. If the helper cannot verify current rules, for
example while disconnected from the policy owner, the call is denied.

In a desktop-managed session, the backend that opened the session owns the
policy. A tmux or Herdr process can stay alive while desktop is offline, but
the guarded call is refused with a policy-unavailable reason and does not
replay on reconnect. A host-side backend can keep serving policy checks
while desktop is offline if it owns the current policy. A phone approval
still needs a live policy check.

### Modes

- On a guarded host an agent runs only in its supervised mode
  (Claude Code `--permission-mode`, the Codex approval policy). Full access is
  refused there.
- On other hosts, full access needs the user's yes in a native dialog that
  names the host. The webview cannot grant it.
- The mode is stored per device and never synced, like the identity share flag
  in ADR 0030.
- Tauminus passes approval flags on the command line at every spawn. Settings
  precedence differs per CLI, so a test per CLI checks that an edit to the
  agent's own settings file cannot turn approvals off; a CLI where it can is
  treated as having no pre-tool hook.
- An agent CLI with no pre-tool hook cannot run on a guarded host.
- Check each supported CLI's ability to intercept shell calls and hold other
  tools, such as file edits and MCP calls, for supervised approval. A missing
  capability makes that tool unavailable on guarded hosts. If the CLI cannot
  disable it, that CLI is unavailable on guarded hosts.

### What never syncs

The agent mode, agent CLI tokens, automation settings and cloud settings stay
on the device that set them. Copying an agent token to a host needs a
confirmation for that host, which warns when the host has other users.

### What agents never get

- No ssh-agent or FIDO forwarding in agent sessions, so a compromised agent
  cannot reach other hosts.
- No password fill (ADR 0021) in agent panes.
- No vault secret in the agent's environment.

### No input without the user's say

A session that waits for input (activity Needs input, ADR 0037) gets no
input Tauminus did not take from the user for that session: no snippet, no
broadcast, no prompt sent from another device, no startup command on
reconnect. Those senders skip it and report the sessions they skipped. The user
can confirm one session explicitly. An unattended keystroke must never answer a
permission request.

Check the target session and its current status again immediately before
sending. Skip a session when its status is Unknown or cached, and report why.
Screen inference helps explain status but carries no authority to send input.

### Record

Every agent tool call, approval and denial is a structured event, sealed to
the recordings key (ADR 0019), written even while the vault is locked.

## Consequences

- The claim is testable: the 389 dangerous lines in the guard corpus go
  through each supported agent's hook, in supervised mode and in full access
  where allowed, and none runs without a confirmation. The same harness can run
  against other agent workspaces for comparison.
- Agents without hooks are limited to unguarded hosts until they gain one.
- Check that a pending approval cannot run after the policy changes, an agent
  already running uses the current revision, and a helper that loses contact
  with the policy owner refuses the call.
- The helper is code on the user's host and updates with the agent integration.
