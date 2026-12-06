// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Launch plans (spec 9.1-R1, 9.1-R2, 27-R7, ADR 0037): the argv and the
//! environment that start one agent CLI in supervised mode.
//!
//! A plan is an argv, never a shell line: the runtime that starts it quotes
//! each word for the host's OS, so no user text is read by a shell. The
//! executable comes from the host's inventory (4.5-R3), or from the user
//! for a custom command.
//!
//! # What Tauminus passes
//!
//! At every start, before the user's arguments (27-R7):
//!
//! | Agent | Approval flags | Per-run hooks |
//! |---|---|---|
//! | Claude Code | `--permission-mode default`, and `--session-id <uuid>` for a new conversation | `--settings` with inline JSON, on a POSIX host |
//! | Codex | `--ask-for-approval untrusted --sandbox workspace-write` | none: they need the user's yes (ADR 0037) |
//! | Gemini CLI | `--approval-mode default` | none known |
//! | `OpenCode` | none on the command line | none known |
//! | Custom | none | none |
//!
//! A user argument that would set one of these again, or turn approvals
//! off, refuses the launch instead of guessing which value the CLI keeps.
//! Flags that approve tools ahead of time (`--allowedTools`) count as turning
//! approvals off. The check is conservative: a word that looks like one of
//! these flags is refused even where it is the value of another flag.
//! Checking stops at `--`, after which every word is an operand.
//!
//! # Environment
//!
//! `TAUMINUS_AGENT` with the launch's key, and `TAUMINUS_SESSION` with the
//! runtime session's token when the launch has one. Nothing else: no vault
//! secret, no forwarded agent (spec 27).
//!
//! # Limits
//!
//! At most [`MAX_ARGS`] user arguments and [`MAX_ARG_BYTES`] bytes in all.
//! A hook command is at most [`MAX_HOOK_BYTES`] bytes.

use std::sync::Arc;

use tauminus_app::ports::{AgentInventory, FoundAgent, InventoryError};
use tauminus_domain::agent_launch::{AgentCli, LaunchToken, is_plain_path};
use tauminus_domain::agent_status::Source;
use tauminus_domain::{HostRef, OsFamily};
use thiserror::Error;

use crate::capability::capabilities;

/// User arguments in one launch.
pub const MAX_ARGS: usize = 64;
/// Bytes in all user arguments together.
pub const MAX_ARG_BYTES: usize = 8 * 1024;
/// Bytes in a hook command, program and arguments together.
pub const MAX_HOOK_BYTES: usize = 1024;

/// The hook events a Claude Code launch reports to the journal (ADR 0037,
/// spike `M5-01`).
pub const CLAUDE_HOOK_EVENTS: [&str; 9] = [
    "SessionStart",
    "UserPromptSubmit",
    "PreToolUse",
    "PostToolUse",
    "PermissionRequest",
    "Notification",
    "Stop",
    "SubagentStop",
    "SessionEnd",
];

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum LaunchError {
    #[error("Not installed on {host}")]
    NotInstalled { cli: AgentCli, host: String },
    #[error("the executable is empty or holds a control character")]
    BadExecutable,
    #[error("at most {MAX_ARGS} arguments")]
    TooManyArgs,
    #[error("the arguments are at most {MAX_ARG_BYTES} bytes in all")]
    ArgsTooLong,
    #[error("an argument cannot hold a NUL character")]
    Nul,
    #[error("{flag} is set by Tauminus for {cli} and cannot be passed")]
    Reserved { cli: AgentCli, flag: String },
    #[error("the hook command is not an absolute plain path, or is too long or holds a NUL")]
    BadHook,
    #[error("the conversation id is not one this agent takes at launch")]
    BadConversation,
    #[error(transparent)]
    Inventory(#[from] InventoryError),
}

/// The command a hook runs: the status hook of the journal (ADR 0037).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookCommand {
    program: String,
    args: Vec<String>,
}

impl HookCommand {
    /// O(n).
    ///
    /// # Errors
    /// [`LaunchError::BadHook`] for a program that is not an absolute plain
    /// path (a relative name or `~/x` would be found through the `PATH` or the
    /// project's folder; see [`is_plain_path`]), a NUL, or a command over
    /// [`MAX_HOOK_BYTES`] as the hook runs it, quotes included.
    pub fn new(program: &str, args: &[&str]) -> Result<Self, LaunchError> {
        if !is_plain_path(program)
            || std::iter::once(program)
                .chain(args.iter().copied())
                .any(|w| w.contains('\0'))
        {
            return Err(LaunchError::BadHook);
        }
        let hook = Self {
            program: program.to_owned(),
            args: args.iter().map(|&a| a.to_owned()).collect(),
        };
        // Bound what the CLI receives: each word adds quotes and a space.
        if hook.posix_line().len() > MAX_HOOK_BYTES {
            return Err(LaunchError::BadHook);
        }
        Ok(hook)
    }

    /// The command as a POSIX shell line, each word in single quotes: the
    /// CLI runs a hook through `sh`.
    fn posix_line(&self) -> String {
        std::iter::once(&self.program)
            .chain(&self.args)
            .map(|word| format!("'{}'", word.replace('\'', r"'\''")))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// What to launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchRequest {
    pub cli: AgentCli,
    /// The user's arguments, as words.
    pub args: Vec<String>,
    /// The launch's own key, for `TAUMINUS_AGENT`.
    pub agent: LaunchToken,
    /// The runtime session's token, for `TAUMINUS_SESSION`.
    pub session: Option<LaunchToken>,
    /// The journal hook, where the CLI takes one per run.
    pub hook: Option<HookCommand>,
    /// How the host runs commands.
    pub family: OsFamily,
    /// The executable of a custom command; ignored for the others.
    pub executable: Option<String>,
    /// The conversation id the launch gives the agent's new conversation, for
    /// the CLIs that take one (Claude Code, `--session-id`). It must be a UUID
    /// in lower-case hex, or the plan is refused: nothing else reaches the
    /// command line as an id.
    pub conversation: Option<String>,
}

/// Whether `text` is a UUID in lower-case hex, `8-4-4-4-12`: the shape of a
/// Claude Code conversation id, and the only shape the launch passes to it.
#[must_use]
pub fn is_conversation_uuid(text: &str) -> bool {
    text.len() == 36
        && text.bytes().enumerate().all(|(at, b)| match at {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_digit() || (b'a'..=b'f').contains(&b),
        })
}

/// The argv and environment of one launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchPlan {
    pub cli: AgentCli,
    /// The executable first.
    pub argv: Vec<String>,
    pub env: Vec<(&'static str, String)>,
    /// The strongest status source this launch has.
    pub status: Source,
}

/// Builds the plan for an agent found at `executable`. Pure; O(n) in the
/// arguments.
///
/// # Errors
/// [`LaunchError`] for arguments over the limits, with a NUL, or setting a
/// flag Tauminus passes, and for an empty executable or one with a control
/// character.
pub fn plan(executable: &str, request: &LaunchRequest) -> Result<LaunchPlan, LaunchError> {
    check_args(request.cli, &request.args)?;
    if let Some(id) = &request.conversation
        && (request.cli != AgentCli::ClaudeCode || !is_conversation_uuid(id))
    {
        return Err(LaunchError::BadConversation);
    }
    if executable.is_empty() || executable.chars().any(char::is_control) {
        return Err(LaunchError::BadExecutable);
    }
    let mut argv = vec![executable.to_owned()];
    let mut status = capabilities(request.cli, Some(request.family)).status;
    match request.cli {
        AgentCli::ClaudeCode => {
            argv.extend(["--permission-mode".into(), "default".into()]);
            if let Some(id) = &request.conversation {
                argv.extend(["--session-id".into(), id.clone()]);
            }
            match (&request.hook, request.family) {
                (Some(hook), OsFamily::Posix) => {
                    argv.extend(["--settings".into(), claude_settings(hook)]);
                }
                // Hooks on a Windows host are not measured: OSC 7501 and
                // the screen rules remain.
                _ => status = Source::Osc7501,
            }
        }
        AgentCli::Codex => argv.extend([
            "--ask-for-approval".into(),
            "untrusted".into(),
            "--sandbox".into(),
            "workspace-write".into(),
        ]),
        AgentCli::GeminiCli => argv.extend(["--approval-mode".into(), "default".into()]),
        AgentCli::OpenCode | AgentCli::Custom => {}
    }
    argv.extend(request.args.iter().cloned());
    let mut env = vec![("TAUMINUS_AGENT", request.agent.to_string())];
    if let Some(session) = &request.session {
        env.push(("TAUMINUS_SESSION", session.to_string()));
    }
    Ok(LaunchPlan {
        cli: request.cli,
        argv,
        env,
        status,
    })
}

/// Inline settings with one command hook per event. The hooks add to the
/// user's own (ADR 0037); no user file is written.
fn claude_settings(hook: &HookCommand) -> String {
    let command = hook.posix_line();
    let entry = serde_json::json!([{ "hooks": [{ "type": "command", "command": command }] }]);
    let hooks: serde_json::Map<String, serde_json::Value> = CLAUDE_HOOK_EVENTS
        .iter()
        .map(|&event| (event.to_owned(), entry.clone()))
        .collect();
    serde_json::json!({ "hooks": hooks }).to_string()
}

fn check_args(cli: AgentCli, args: &[String]) -> Result<(), LaunchError> {
    if args.len() > MAX_ARGS {
        return Err(LaunchError::TooManyArgs);
    }
    if args.iter().map(String::len).sum::<usize>() > MAX_ARG_BYTES {
        return Err(LaunchError::ArgsTooLong);
    }
    if args.iter().any(|arg| arg.contains('\0')) {
        return Err(LaunchError::Nul);
    }
    match reserved(cli, args) {
        Some(flag) => Err(LaunchError::Reserved { cli, flag }),
        None => Ok(()),
    }
}

/// The flags of one CLI that Tauminus sets or that turn approvals off.
struct Flags {
    long: &'static [&'static str],
    /// Short flags that are reserved.
    short: &'static [char],
    /// Short flags that take a value: the rest of a cluster after one is its
    /// value, not more flags.
    takes_value: &'static [char],
    /// For `-c key=value` and `--config key=value`: reserved key prefixes.
    config: &'static [&'static str],
}

const NONE: Flags = Flags {
    long: &[],
    short: &[],
    takes_value: &[],
    config: &[],
};

fn flags(cli: AgentCli) -> Flags {
    match cli {
        AgentCli::ClaudeCode => Flags {
            long: &[
                "--permission-mode",
                "--session-id",
                "--settings",
                "--dangerously-skip-permissions",
                "--allow-dangerously-skip-permissions",
                "--allowedTools",
                "--allowed-tools",
            ],
            ..NONE
        },
        AgentCli::Codex => Flags {
            long: &[
                "--ask-for-approval",
                "--sandbox",
                "--full-auto",
                "--dangerously-bypass-approvals-and-sandbox",
                "--dangerously-bypass-hook-trust",
                "--yolo",
                "--profile",
            ],
            short: &['a', 's', 'p'],
            takes_value: &['a', 's', 'p', 'c', 'm', 'i', 'C'],
            config: &["approval_policy", "sandbox", "hooks", "profile"],
        },
        AgentCli::GeminiCli => Flags {
            long: &[
                "--approval-mode",
                "--approvalMode",
                "--yolo",
                "--allowed-tools",
                "--allowedTools",
            ],
            short: &['y'],
            takes_value: &['m', 'p', 'i', 'e'],
            ..NONE
        },
        AgentCli::OpenCode | AgentCli::Custom => NONE,
    }
}

/// The first reserved flag among the arguments, as the user wrote it.
fn reserved(cli: AgentCli, args: &[String]) -> Option<String> {
    let flags = flags(cli);
    let mut words = args.iter();
    while let Some(word) = words.next() {
        if word == "--" {
            return None;
        }
        if let Some(long) = word.strip_prefix("--") {
            let (name, value) = match long.split_once('=') {
                Some((name, value)) => (name, Some(value)),
                None => (long, None),
            };
            let name = format!("--{name}");
            if flags.long.contains(&name.as_str()) {
                return Some(name);
            }
            if name == "--config" && !flags.config.is_empty() {
                let value = value.or_else(|| words.clone().next().map(String::as_str));
                if config_reserved(&flags, value) {
                    // The name only: the value can hold a secret.
                    return Some(name);
                }
            }
        } else if let Some(cluster) = word.strip_prefix('-') {
            for (at, letter) in cluster.char_indices() {
                if flags.short.contains(&letter) {
                    return Some(format!("-{letter}"));
                }
                if letter == 'c' && !flags.config.is_empty() {
                    let rest = &cluster[at + 1..];
                    let value = if rest.is_empty() {
                        words.clone().next().map(String::as_str)
                    } else {
                        Some(rest.strip_prefix('=').unwrap_or(rest))
                    };
                    if config_reserved(&flags, value) {
                        return Some("-c".to_owned());
                    }
                }
                if flags.takes_value.contains(&letter) {
                    break;
                }
            }
        }
    }
    None
}

/// Whether a `key=value` override sets a reserved key. A missing value
/// is left to the CLI, which refuses it.
fn config_reserved(flags: &Flags, value: Option<&str>) -> bool {
    value.is_some_and(|value| {
        let key = value.split_once('=').map_or(value, |(key, _)| key);
        // TOML lets a key be quoted or spaced around its dots.
        let key: String = key
            .chars()
            .filter(|c| !matches!(c, '"' | '\'') && !c.is_whitespace())
            .collect();
        flags.config.iter().any(|prefix| key.starts_with(*prefix))
    })
}

/// What checking an agent again found, after a launch failed with not found
/// (9.1-R2). The executable and the arguments are both checked again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Recheck {
    /// Found again, and the request plans with it: ready to retry, at the
    /// same place or `moved` to a new executable.
    Ready {
        agent: FoundAgent,
        plan: LaunchPlan,
        moved: bool,
    },
    /// Found again, but the plan is refused: a malformed executable, or
    /// arguments the planner refuses.
    Refused {
        agent: FoundAgent,
        error: LaunchError,
    },
    /// Checked, and the agent is gone from the host.
    NotInstalled(LaunchError),
    /// The check itself failed; the last known facts stay.
    Failed(InventoryError),
    /// A custom command is not in preflight: the user checks its path.
    NotChecked,
}

/// Plans launches from the host's inventory.
#[derive(Clone)]
pub struct Launcher {
    inventory: Arc<dyn AgentInventory>,
}

impl std::fmt::Debug for Launcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Launcher").finish_non_exhaustive()
    }
}

impl Launcher {
    #[must_use]
    pub fn new(inventory: Arc<dyn AgentInventory>) -> Self {
        Self { inventory }
    }

    /// The plan on `host`, which the user knows as `host_name`. Reads the
    /// stored inventory only; no host round trip.
    ///
    /// # Errors
    /// [`LaunchError::NotInstalled`] when the agent is absent from the
    /// host's inventory, [`LaunchError::Inventory`] when it cannot be read,
    /// and the errors of [`plan`].
    pub async fn plan(
        &self,
        host: &HostRef,
        host_name: &str,
        request: &LaunchRequest,
    ) -> Result<LaunchPlan, LaunchError> {
        if request.cli == AgentCli::Custom {
            let executable = request.executable.as_deref().unwrap_or_default();
            return plan(executable, request);
        }
        match self.inventory.find(host, request.cli).await? {
            Some(found) => plan(&found.executable, request),
            None => Err(not_installed(request.cli, host_name)),
        }
    }

    /// After a launch of `request` failed with not found: checks that one
    /// agent on the host again, once, then plans the request again with what
    /// it found. `tried` is the executable that was not found.
    pub async fn recheck(
        &self,
        host: &HostRef,
        host_name: &str,
        request: &LaunchRequest,
        tried: &str,
    ) -> Recheck {
        let cli = request.cli;
        if cli == AgentCli::Custom {
            return Recheck::NotChecked;
        }
        match self.inventory.refresh(host, cli).await {
            Ok(Some(agent)) => match plan(&agent.executable, request) {
                Ok(plan) => Recheck::Ready {
                    moved: agent.executable != tried,
                    agent,
                    plan,
                },
                Err(error) => Recheck::Refused { agent, error },
            },
            Ok(None) => Recheck::NotInstalled(not_installed(cli, host_name)),
            Err(error) => Recheck::Failed(error),
        }
    }
}

fn not_installed(cli: AgentCli, host: &str) -> LaunchError {
    LaunchError::NotInstalled {
        cli,
        host: host.to_owned(),
    }
}

#[cfg(test)]
mod tests;
