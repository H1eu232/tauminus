// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The explicit Herdr actions, run with the `hc` command installed on the
//! host (ADR 0044, "The Herdr adapter"): Rescan, Start core, the check after
//! an attach, and the attach itself in a PTY.
//!
//! Unlike the background snapshot ([`super::herdr_scan`]), every command here
//! can start a stopped core on Unix: only a person's click sends one. The
//! one exception is the screen read of an attach over a cached screen, which
//! the app sends by itself: like the attach's gate it refuses, starting no
//! core, unless a socket that is not a symlink is at the pinned path.
//!
//! One exec call runs [`SCRIPT`], a fixed script with no host-derived text.
//! It finds the binary as the ADR says: `herdr-core` first, which the
//! installer always installs, and `hc` only when `hc --version` names it
//! (`hc <version>`). It then runs `"$c" --json <args>` once or twice and
//! frames each answer so no output can pass for another:
//!
//! ```text
//! #client herdr-core
//! #out <exit status> <bytes>
//! <that many bytes of the command's stdout and stderr>
//! ```
//!
//! A host with neither binary prints `#absent` and nothing else.
//!
//! The JSON read here follows herdr-core's v0.1.22 `OpenRPC` schema
//! (`StatusResult`, `Terminal`) and `cli.rs` ("JSON when piped or
//! `--json`"). `hc ls` prints short rows without `created_ms`
//! (`cli/output.rs`), so a Rescan reads its one terminal with `hc get`, which
//! prints the whole `terminal.get` result. It was not recorded from a running
//! core (ADR 0044, unverified item 3), so the reader asks only for the fields
//! the schema marks required and that the check needs.

use std::collections::BTreeMap;
use std::sync::Mutex;

use serde::Deserialize;
use tauminus_domain::{RuntimeId, RuntimeInstance, shown_text};

use crate::host_links::HERDR_SPACE_LABEL;
use crate::tmux::herdr::HerdrError;

use super::herdr_scan::{HostFiles, SftpFiles, pinned_socket};
use super::{
    Arc, ExecChannels, ExecError, ExecOutput, ExecRequest, HostId, OpenClass, SshConnection,
    SshHosts, login_env, open_sftp, remote_command, run_command, sftp_env,
};
use crate::ports::{BoxFuture, EntryKind, RemoteMetadata};

/// The fixed script. `$1` is the action: `rescan` (status, then `get` of the
/// terminal `$2`, in one call, so the core id and the terminal come from the
/// same core), `status`, `start`, or `read` (status, then `read` of the
/// terminal `$2`). A read is sent by the app, not by a click, so like the
/// attach's gate it refuses at once, starting no core, unless a socket that
/// is not a symlink is at the pinned `HC_SOCKET`. The locale is C, so `${#o}`
/// counts bytes.
pub(crate) const SCRIPT: &str = concat!(
    r#"c=; if command -v herdr-core >/dev/null 2>&1; then c=herdr-core; "#,
    r#"elif command -v hc >/dev/null 2>&1; then case $(hc --version 2>/dev/null) in "hc "[0-9]*.[0-9]*.[0-9]*) c=hc;; esac; fi; "#,
    r#"if [ -z "$c" ]; then printf '#absent\n'; exit 0; fi; "#,
    r#"printf '#client %s\n' "$c"; "#,
    r#"run() { o=$("$c" --json "$@" 2>&1); s=$?; printf '#out %s %s\n%s\n' "$s" "${#o}" "$o"; return $s; }; "#,
    r#"case $1 in rescan) run server status && run get "$2";; status) run server status;; start) run server start;; "#,
    r#"read) k=${HC_SOCKET-}; { [ -n "$k" ] && [ -S "$k" ] && [ ! -L "$k" ]; } || exit 3; run server status && run read "$2";; "#,
    r#"*) exit 2;; esac; "#,
    r#"exit 0"#,
);

/// The PTY command of an attach: the same binary lookup, then the gate,
/// then `attach tN` in place of the shell. A host with neither binary says
/// so and exits 127.
///
/// The gate binds the attach to the core the Rescan read. The app pins
/// the socket in `HC_SOCKET`, which herdr-core reads before its config: the
/// one it resolved and verified for the Rescan, so the gate, the
/// client and the check after it all reach one endpoint. With echo and
/// newline translation off, the gate refuses at once, starting no core,
/// unless a socket that is not a symlink is there. It prints `server
/// status` framed as `#gate <exit status> <bytes>` on a fresh line, after
/// whatever the login printed, then waits for one line: only `attach` runs
/// the client, which the app sends once that answer names the Rescan's core
/// and process. Anything else, or the PTY closing, attaches nothing.
const ATTACH_SCRIPT: &str = concat!(
    r#"c=; if command -v herdr-core >/dev/null 2>&1; then c=herdr-core; "#,
    r#"elif command -v hc >/dev/null 2>&1; then case $(hc --version 2>/dev/null) in "hc "[0-9]*.[0-9]*.[0-9]*) c=hc;; esac; fi; "#,
    r#"if [ -z "$c" ]; then printf 'error: Herdr is not installed on this host.\r\n'; exit 127; fi; "#,
    r#"t=$(stty -g 2>/dev/null); stty -echo -onlcr 2>/dev/null; "#,
    r#"no() { m="error: $1"; printf '\n#gate 1 %s\n%s\n' "$(( $(printf %s "$m" | LC_ALL=C wc -c) ))" "$m"; exit 3; }; "#,
    r#"k=${HC_SOCKET-}; { [ -n "$k" ] && [ -S "$k" ] && [ ! -L "$k" ]; } || no "no Herdr core listens at its socket"; "#,
    r#"o=$(LC_ALL=C "$c" --json server status 2>&1); s=$?; n=$(printf %s "$o" | LC_ALL=C wc -c); "#,
    r#"printf '\n#gate %s %s\n%s\n' "$s" "$((n))" "$o"; "#,
    r#"IFS= read -r go; if [ -n "$t" ]; then stty "$t" 2>/dev/null; fi; "#,
    r#"[ "$go" = attach ] || exit 3; "#,
    r#"exec "$c" attach "$1" 2>&1"#,
);

/// The line that lets the gate run the client.
pub(crate) const GATE_GO: &[u8] = b"attach\n";

/// Environment a command inherits from a terminal inside Herdr or tmux, which
/// would point it at another core or server than the account's default.
const ENV_REMOVE: [&str; 5] = [
    "TMUX",
    "TMUX_PANE",
    "HC_SESSION",
    "HC_SOCKET",
    "HC_TERMINAL_ID",
];

/// How long one action may take. A start waits for the core to come up.
const ACTION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
/// One terminal record, with the screen `hc get` includes, fits well within this.
const MAX_OUTPUT: usize = 8 * 1024 * 1024;
/// Most characters of a message from `hc` that are shown.
const MAX_MESSAGE: usize = 200;
/// Most characters of a terminal's name or space that are shown.
const MAX_LABEL: usize = 64;

/// An explicit Herdr action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HerdrAction {
    /// `server status`, then `get` of this terminal: what a Rescan reads.
    Rescan(RuntimeId),
    /// `server status`: the check after an attach.
    Status,
    /// `server start`: Start core.
    Start,
    /// `server status`, then `read` of this terminal's screen, through the
    /// socket gate: what an attach over a cached screen compares its own
    /// screen with.
    Read(RuntimeId),
}

impl HerdrAction {
    /// The script's arguments: the action, and a Rescan's terminal.
    fn words(&self) -> Vec<String> {
        match self {
            Self::Rescan(id) => vec!["rescan".into(), id.as_str().to_owned()],
            Self::Status => vec!["status".into()],
            Self::Start => vec!["start".into()],
            Self::Read(id) => vec!["read".into(), id.as_str().to_owned()],
        }
    }
}

/// What `server status` says of the core that answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HerdrStatus {
    pub instance: RuntimeInstance,
    pub version: String,
    /// The core's process: a core started again has another one.
    pub pid: u32,
    /// How long the core had run when it answered, on the host's clock.
    pub uptime_ms: u64,
}

/// The terminal a Rescan read, as the check and the tab need it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HerdrTerminal {
    pub id: RuntimeId,
    /// `state` is `live`: the program still runs.
    pub live: bool,
    pub created_ms: u64,
    /// Its name, or its address when it has none, shown safely.
    pub name: String,
    /// The Herdr space its label names, shown safely.
    pub space: Option<String>,
}

/// What a Rescan read: the core, and the terminal at that moment, or none
/// when the core has no terminal at that address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HerdrRescan {
    pub status: HerdrStatus,
    pub terminal: Option<HerdrTerminal>,
}

#[derive(Deserialize)]
struct StatusJson {
    core: CoreJson,
    version: String,
    pid: u32,
    uptime_ms: u64,
}

#[derive(Deserialize)]
struct CoreJson {
    id: String,
}

/// The fields of `terminal.get`'s `Terminal` that the check and the tab
/// read. The schema requires the first three; a terminal may have no name
/// and no labels.
#[derive(Deserialize)]
struct TerminalJson {
    address: String,
    state: String,
    created_ms: u64,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    labels: BTreeMap<String, String>,
}

/// The field of `terminal.read`'s `ReadResult` the comparison reads.
#[derive(Deserialize)]
struct ReadJson {
    text: String,
}

#[derive(Deserialize)]
struct ErrorJson {
    error: ErrorBody,
}

#[derive(Deserialize)]
struct ErrorBody {
    #[serde(default)]
    kind: String,
    message: String,
}

impl SshHosts {
    /// Runs `action` with the host's Herdr command. Every action can start a
    /// stopped core: only a person's click calls this.
    ///
    /// # Errors
    /// [`HerdrError::NotInstalled`], [`HerdrError::NeedsUpdate`] for a core
    /// outside the supported range, [`HerdrError::Refused`] with what `hc`
    /// said, and [`HerdrError::CheckFailed`] when the host could not be asked
    /// or the answer cannot be read.
    pub(crate) async fn run_herdr(
        &self,
        host: &HostId,
        connection: &Arc<dyn SshConnection>,
        action: &HerdrAction,
        socket: Option<&str>,
    ) -> Result<HerdrReply, HerdrError> {
        let command = herdr_command(action, socket).map_err(|e| exec_failure(&e))?;
        let channels = self.exec_channels(host, connection);
        let output = tokio::time::timeout(
            ACTION_TIMEOUT,
            run_command(
                &channels,
                OpenClass::Regular,
                connection,
                &command,
                MAX_OUTPUT,
                ACTION_TIMEOUT,
            ),
        )
        .await
        .unwrap_or(Err(ExecError::TimedOut))
        .map_err(|e| exec_failure(&e))?;
        parse(action, &output)
    }

    /// The socket an attach is pinned to, and whether a socket listens
    /// there: where herdr-core would listen for this login, read over SFTP
    /// as the background snapshot reads it, or over exec ([`ExecFiles`]) on
    /// a host without SFTP. Its parents must be ones only this account or
    /// root can change, and the leaf a socket of this account, never a
    /// symlink, or nothing yet: no other core can be put behind the path
    /// between the steps.
    ///
    /// # Errors
    /// [`HerdrError::CheckFailed`] when it cannot be read or verified.
    pub(crate) async fn herdr_socket(
        &self,
        host: &HostId,
        connection: &Arc<dyn SshConnection>,
    ) -> Result<(String, bool), HerdrError> {
        let read = async {
            let channels = self.exec_channels(host, connection);
            if let Ok(sftp) = open_sftp(&channels.opens, OpenClass::Regular, connection).await {
                let (sftp, env) = sftp_env(&channels, connection, sftp).await?;
                pinned_socket(&SftpFiles(sftp.as_ref()), &env).await
            } else {
                // No SFTP subsystem: the same checks over exec.
                let env = login_env(&channels, connection).await?;
                pinned_socket(&ExecFiles::new(&channels, connection), &env).await
            }
        };
        tokio::time::timeout(ACTION_TIMEOUT, read)
            .await
            .unwrap_or(Err(ExecError::TimedOut))
            .map_err(|e| match e {
                ExecError::Unreachable(_) | ExecError::Spawn(_) => HerdrError::CheckFailed(
                    "The Herdr socket could not be verified as this account's own.".into(),
                ),
                other => exec_failure(&other),
            })
    }
}

/// Lists the attributes of each path, one line each: the first line of `ls
/// -ldn`, which never follows a symlink operand (so a link's target, which
/// may hold a newline, never starts a line), `-` when nothing is there, or
/// `?` when it cannot be listed.
const LIST_SCRIPT: &str = r#"for p; do if [ -e "$p" ] || [ -h "$p" ]; then l=$(ls -ldn -- "$p" 2>/dev/null | head -n 1); [ -n "$l" ] || l='?'; else l=-; fi; printf '%s\n' "$l"; done"#;

/// Prints the attributes of the file `$1`, its bytes, then its attributes
/// again.
const READ_SCRIPT: &str =
    r#"ls -ldn -- "$1" | head -n 1 && cat -- "$1" && ls -ldn -- "$1" | head -n 1"#;

/// Most bytes a listing or a config read prints: the config is at most 64 KiB.
const MAX_FILES_OUTPUT: usize = 128 * 1024;

/// [`HostFiles`] over exec, for a host whose SFTP subsystem is off: the
/// same checks as over SFTP, read with POSIX `ls -ldn` and `cat`. Each
/// path's parents are listed in one call ([`HostFiles::prefetch`]).
pub(crate) struct ExecFiles<'a> {
    channels: &'a ExecChannels,
    connection: &'a Arc<dyn SshConnection>,
    listed: Mutex<BTreeMap<String, Option<RemoteMetadata>>>,
}

impl<'a> ExecFiles<'a> {
    fn new(channels: &'a ExecChannels, connection: &'a Arc<dyn SshConnection>) -> Self {
        Self {
            channels,
            connection,
            listed: Mutex::default(),
        }
    }

    async fn run(&self, script: &str, paths: &[String]) -> Result<Vec<u8>, ExecError> {
        let mut argv: Vec<String> = ["sh", "-c", script, "sh"].map(str::to_owned).to_vec();
        argv.extend(paths.iter().cloned());
        let mut request = ExecRequest::new(argv);
        request.env = vec![("LC_ALL".into(), "C".into())];
        let output = run_command(
            self.channels,
            OpenClass::Regular,
            self.connection,
            &remote_command(&request)?,
            MAX_FILES_OUTPUT,
            ACTION_TIMEOUT,
        )
        .await?;
        if output.code != Some(0) || output.truncated {
            return Err(unlisted());
        }
        Ok(output.stdout)
    }

    fn known(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Option<RemoteMetadata>>> {
        self.listed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl HostFiles for ExecFiles<'_> {
    fn prefetch<'a>(&'a self, paths: &'a [String]) -> BoxFuture<'a, Result<(), ExecError>> {
        Box::pin(async move {
            let missing: Vec<String> = {
                let known = self.known();
                paths
                    .iter()
                    .filter(|p| !known.contains_key(*p))
                    .cloned()
                    .collect()
            };
            if missing.is_empty() {
                return Ok(());
            }
            let out = self.run(LIST_SCRIPT, &missing).await?;
            let text = std::str::from_utf8(&out).map_err(|_| unlisted())?;
            let lines: Vec<&str> = text
                .strip_suffix('\n')
                .unwrap_or(text)
                .split('\n')
                .collect();
            if lines.len() != missing.len() {
                return Err(unlisted());
            }
            let mut found = Vec::new();
            for (path, line) in missing.into_iter().zip(lines) {
                let entry = match line {
                    "-" => None,
                    _ => Some(ls_entry(line).ok_or_else(unlisted)?),
                };
                found.push((path, entry));
            }
            self.known().extend(found);
            Ok(())
        })
    }

    fn metadata<'a>(
        &'a self,
        path: &'a str,
    ) -> BoxFuture<'a, Result<Option<RemoteMetadata>, ExecError>> {
        Box::pin(async move {
            if let Some(entry) = self.known().get(path) {
                return Ok(*entry);
            }
            self.prefetch(&[path.to_owned()]).await?;
            self.known().get(path).copied().ok_or_else(unlisted)
        })
    }

    fn read_file<'a>(
        &'a self,
        path: &'a str,
        expected: RemoteMetadata,
        len: u64,
    ) -> BoxFuture<'a, Result<Vec<u8>, ExecError>> {
        Box::pin(async move {
            let out = self.run(READ_SCRIPT, &[path.to_owned()]).await?;
            let len = usize::try_from(len).map_err(|_| unlisted())?;
            read_between(&out, expected, len).ok_or_else(unlisted)
        })
    }
}

fn unlisted() -> ExecError {
    ExecError::Unreachable("the Herdr socket's path could not be listed".into())
}

/// The bytes [`READ_SCRIPT`] printed between two listings of the file, when
/// both are `expected` and exactly `len` bytes lie between them.
fn read_between(out: &[u8], expected: RemoteMetadata, len: usize) -> Option<Vec<u8>> {
    let first = out.iter().position(|&b| b == b'\n')?;
    let body = out.get(first + 1..first + 1 + len)?;
    let last = out.get(first + 1 + len..)?.strip_suffix(b"\n")?;
    let listed = |line: &[u8]| {
        std::str::from_utf8(line)
            .ok()
            .and_then(ls_entry)
            .is_some_and(|entry| entry == expected)
    };
    (!last.contains(&b'\n') && listed(&out[..first]) && listed(last)).then(|| body.to_vec())
}

/// The attributes in the first line of `ls -ldn`: type and mode, the
/// owner's id, and a file's size. O(line).
fn ls_entry(line: &str) -> Option<RemoteMetadata> {
    let mut words = line.split_ascii_whitespace();
    let (mode, _links, owner, _group, size) = (
        words.next()?,
        words.next()?,
        words.next()?,
        words.next()?,
        words.next()?,
    );
    let mode = mode.as_bytes().get(..10)?;
    let (kind, kind_bits) = match mode[0] {
        b'd' => (EntryKind::Dir, 0o040_000),
        b'-' => (EntryKind::File, 0o100_000),
        b'l' => (EntryKind::Link, 0o120_000),
        b's' => (EntryKind::Other, 0o140_000),
        b'p' => (EntryKind::Other, 0o010_000),
        b'c' => (EntryKind::Other, 0o020_000),
        b'b' => (EntryKind::Other, 0o060_000),
        _ => return None,
    };
    // Each class: read, write, then execute with its special bit.
    let class = |at: usize, special: u32, letter: u8| -> Option<u32> {
        let read = match mode[at] {
            b'r' => 4,
            b'-' => 0,
            _ => return None,
        };
        let write = match mode[at + 1] {
            b'w' => 2,
            b'-' => 0,
            _ => return None,
        };
        let (exec, extra) = match mode[at + 2] {
            b'-' => (0, 0),
            b'x' => (1, 0),
            c if c == letter => (1, special),
            c if c == letter.to_ascii_uppercase() => (0, special),
            _ => return None,
        };
        Some(((read | write | exec) << (3 * (2 - (at - 1) / 3))) | extra)
    };
    let bits =
        kind_bits | class(1, 0o4000, b's')? | class(4, 0o2000, b's')? | class(7, 0o1000, b't')?;
    Some(RemoteMetadata {
        kind,
        mode: Some(bits),
        owner: Some(owner.parse().ok()?),
        len: if kind == EntryKind::File {
            Some(size.parse().ok()?)
        } else {
            None
        },
        mtime: None,
    })
}

/// What an action answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HerdrReply {
    Status(HerdrStatus),
    Rescan(HerdrRescan),
    /// The core that answered, and the text `read` gave: the terminal's
    /// history and screen, its blank rows at the end left out, at most as
    /// many lines as the screen is high.
    Screen {
        status: HerdrStatus,
        text: String,
    },
}

/// The exec command of `action`. A Rescan's terminal is `t` and digits,
/// checked here, so it needs no quoting.
pub(crate) fn herdr_command(
    action: &HerdrAction,
    socket: Option<&str>,
) -> Result<String, ExecError> {
    if let HerdrAction::Rescan(id) | HerdrAction::Read(id) = action
        && !terminal_id(id.as_str())
    {
        return Err(ExecError::Spawn("not a Herdr terminal address".into()));
    }
    let mut argv: Vec<String> = ["sh", "-c", SCRIPT, "sh"].map(str::to_owned).to_vec();
    argv.extend(action.words());
    let mut request = ExecRequest::new(argv);
    request.env = vec![("LC_ALL".into(), "C".into())];
    request.env_remove = env_remove(socket.is_some());
    if let Some(socket) = socket {
        request.env.push(("HC_SOCKET".into(), socket.to_owned()));
    }
    remote_command(&request)
}

/// [`ENV_REMOVE`], but for `HC_SOCKET` when the command sets it itself.
fn env_remove(pinned: bool) -> Vec<String> {
    ENV_REMOVE
        .iter()
        .filter(|name| !(pinned && **name == "HC_SOCKET"))
        .map(|name| (*name).to_owned())
        .collect()
}

/// The PTY command that attaches terminal `id`. The id is `t`, digits and
/// lowercase consonants, checked here again, so it needs no quoting; the
/// user's locale stays, for the screen the client draws. `socket` is the
/// one [`SshHosts::herdr_socket`] verified.
pub(crate) fn herdr_attach_command(id: &RuntimeId, socket: &str) -> Result<String, HerdrError> {
    if !terminal_id(id.as_str()) {
        return Err(HerdrError::CheckFailed(
            "The session id is not a Herdr terminal address.".into(),
        ));
    }
    let mut request = ExecRequest::new(
        ["sh", "-c", ATTACH_SCRIPT, "sh", id.as_str()]
            .map(str::to_owned)
            .to_vec(),
    );
    request.env = vec![("HC_SOCKET".into(), socket.to_owned())];
    request.env_remove = env_remove(true);
    remote_command(&request).map_err(|e| exec_failure(&e))
}

/// Reads the gate's answer from what the attach's PTY wrote so far: `None`
/// until it is whole, else the core that answered in the PTY's environment
/// and where the output after it starts. Text a login prints before the
/// gate is skipped. O(output).
pub(crate) fn read_gate(held: &[u8]) -> Option<Result<(HerdrStatus, usize), HerdrError>> {
    let start = if held.starts_with(b"#gate ") {
        0
    } else {
        held.windows(7).position(|w| w == b"\n#gate ")? + 1
    };
    let framed = &held[start..];
    let header_end = framed.iter().position(|&b| b == b'\n')?;
    let gate = || -> Result<Option<(HerdrStatus, usize)>, HerdrError> {
        let header = &framed[..header_end];
        let header = header.strip_suffix(b"\r").unwrap_or(header);
        let header = std::str::from_utf8(header).map_err(|_| unreadable())?;
        let mut words = header.split(' ');
        let (Some("#gate"), Some(status), Some(len), None) =
            (words.next(), words.next(), words.next(), words.next())
        else {
            return Err(unreadable());
        };
        let status: u8 = number(status).ok_or_else(unreadable)?;
        let len: usize = number(len).ok_or_else(unreadable)?;
        let rest = &framed[header_end + 1..];
        // Whole once the body and its newline arrived. A length the host
        // made up waits within the held limit, then times out.
        let Some(&end) = rest.get(len) else {
            return Ok(None);
        };
        // A terminal that kept newline translation ends it with CR LF.
        let tail = match (end, rest.get(len + 1)) {
            (b'\n', _) => 1,
            (b'\r', Some(b'\n')) => 2,
            (b'\r', None) => return Ok(None),
            _ => return Err(unreadable()),
        };
        let body = &rest[..len];
        if status != 0 {
            return Err(HerdrError::Refused(failure(body).1));
        }
        let json: StatusJson = serde_json::from_slice(body).map_err(|_| unreadable())?;
        Ok(Some((
            read_status(&json)?,
            start + header_end + 1 + len + tail,
        )))
    };
    gate().transpose()
}

/// Reads the framed output of [`SCRIPT`]. O(output).
pub(crate) fn parse(action: &HerdrAction, output: &ExecOutput) -> Result<HerdrReply, HerdrError> {
    if output.truncated || output.code != Some(0) {
        return Err(unreadable());
    }
    let mut rest = output.stdout.as_slice();
    let first = take_line(&mut rest).ok_or_else(unreadable)?;
    if first == b"#absent" && rest.is_empty() {
        return Err(HerdrError::NotInstalled);
    }
    if first != b"#client herdr-core" && first != b"#client hc" {
        return Err(unreadable());
    }
    let status = match block(&mut rest)? {
        Block::Answer(body) => body,
        Block::Failed { message, .. } => return Err(HerdrError::Refused(message)),
    };
    let status: StatusJson = serde_json::from_slice(status).map_err(|_| unreadable())?;
    let status = read_status(&status)?;
    match action {
        HerdrAction::Status | HerdrAction::Start => {
            if !rest.is_empty() {
                return Err(unreadable());
            }
            Ok(HerdrReply::Status(status))
        }
        HerdrAction::Rescan(id) => {
            // The core has no terminal at this address: kept as such, so the
            // check judges the core's identity first.
            let terminal = match block(&mut rest)? {
                Block::Answer(body) => Some(body),
                Block::Failed { kind, .. } if kind == "not_found" => None,
                Block::Failed { message, .. } => return Err(HerdrError::Refused(message)),
            };
            if !rest.is_empty() {
                return Err(unreadable());
            }
            let terminal = match terminal {
                Some(body) => {
                    let json: TerminalJson =
                        serde_json::from_slice(body).map_err(|_| unreadable())?;
                    Some(read_terminal(id, &json)?)
                }
                None => None,
            };
            Ok(HerdrReply::Rescan(HerdrRescan { status, terminal }))
        }
        HerdrAction::Read(_) => {
            let body = match block(&mut rest)? {
                Block::Answer(body) => body,
                Block::Failed { message, .. } => return Err(HerdrError::Refused(message)),
            };
            if !rest.is_empty() {
                return Err(unreadable());
            }
            let json: ReadJson = serde_json::from_slice(body).map_err(|_| unreadable())?;
            Ok(HerdrReply::Screen {
                status,
                text: json.text,
            })
        }
    }
}

fn read_status(status: &StatusJson) -> Result<HerdrStatus, HerdrError> {
    let version = shown_text(&status.version, 32).trim().to_owned();
    if !super::herdr_scan::supported_version(&status.version) {
        return Err(HerdrError::NeedsUpdate(if version.is_empty() {
            "unknown".into()
        } else {
            version
        }));
    }
    let instance = RuntimeInstance::herdr(&status.core.id).map_err(|_| {
        HerdrError::CheckFailed("The Herdr core identity could not be verified.".into())
    })?;
    Ok(HerdrStatus {
        instance,
        version,
        pid: status.pid,
        uptime_ms: status.uptime_ms,
    })
}

/// The terminal `get` answered for `id`: it must be that very address.
fn read_terminal(id: &RuntimeId, terminal: &TerminalJson) -> Result<HerdrTerminal, HerdrError> {
    if terminal.address != id.as_str() {
        return Err(unreadable());
    }
    let shown =
        |text: &str| Some(shown_text(text, MAX_LABEL).trim().to_owned()).filter(|t| !t.is_empty());
    Ok(HerdrTerminal {
        id: id.clone(),
        live: terminal.state == "live",
        created_ms: terminal.created_ms,
        name: terminal
            .name
            .as_deref()
            .and_then(shown)
            .unwrap_or_else(|| id.as_str().to_owned()),
        space: terminal
            .labels
            .get(HERDR_SPACE_LABEL)
            .and_then(|space| shown(space)),
    })
}

/// One framed answer of the script.
enum Block<'a> {
    /// The command succeeded: its output.
    Answer(&'a [u8]),
    /// The command failed: its error's kind, when it gave one, and message.
    Failed { kind: String, message: String },
}

/// One `#out <status> <bytes>` block. O(bytes).
fn block<'a>(rest: &mut &'a [u8]) -> Result<Block<'a>, HerdrError> {
    let header = take_line(rest).ok_or_else(unreadable)?;
    let header = std::str::from_utf8(header).map_err(|_| unreadable())?;
    let mut words = header.split(' ');
    let (Some("#out"), Some(status), Some(len), None) =
        (words.next(), words.next(), words.next(), words.next())
    else {
        return Err(unreadable());
    };
    let status: u8 = number(status).ok_or_else(unreadable)?;
    let len: usize = number(len).ok_or_else(unreadable)?;
    // A length the host made up must not reach past the output.
    if rest.get(len) != Some(&b'\n') {
        return Err(unreadable());
    }
    let (body, after) = rest.split_at(len);
    *rest = after.get(1..).ok_or_else(unreadable)?;
    if status != 0 {
        let (kind, message) = failure(body);
        return Ok(Block::Failed { kind, message });
    }
    Ok(Block::Answer(body))
}

/// The kind and message of what `hc` said when it failed: the JSON error's,
/// or the first line of text, shown safely. A text error has no kind.
fn failure(body: &[u8]) -> (String, String) {
    let (kind, text) = serde_json::from_slice::<ErrorJson>(body).map_or_else(
        |_| {
            let text = String::from_utf8_lossy(body);
            let line = text
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .map(|line| line.strip_prefix("error: ").unwrap_or(line).to_owned())
                .unwrap_or_default();
            (String::new(), line)
        },
        |e| (e.error.kind, e.error.message),
    );
    let shown = shown_text(&text, MAX_MESSAGE).trim().to_owned();
    let message = if shown.is_empty() {
        "the Herdr command failed with no message".into()
    } else {
        shown
    };
    (kind, message)
}

fn take_line<'a>(rest: &mut &'a [u8]) -> Option<&'a [u8]> {
    let at = rest.iter().position(|&b| b == b'\n')?;
    let line = &rest[..at];
    *rest = &rest[at + 1..];
    Some(line)
}

/// A decimal with no sign and no leading zero.
fn number<T: std::str::FromStr>(text: &str) -> Option<T> {
    let plain = !text.is_empty()
        && text.bytes().all(|b| b.is_ascii_digit())
        && (text == "0" || !text.starts_with('0'));
    if plain { text.parse().ok() } else { None }
}

/// A Herdr terminal address, as herdr-core makes them: `t7`, `t1b`.
pub(crate) fn terminal_id(address: &str) -> bool {
    tauminus_domain::herdr_terminal_number(address).is_some()
}

fn unreadable() -> HerdrError {
    HerdrError::CheckFailed("The reply of the Herdr command could not be read.".into())
}

fn exec_failure(error: &ExecError) -> HerdrError {
    HerdrError::CheckFailed(match error {
        ExecError::Unreachable(_) => "The host could not be reached.".to_owned(),
        ExecError::TimedOut => "The host did not answer within 15 s.".to_owned(),
        ExecError::Spawn(_) => "The command could not start on the host.".to_owned(),
        ExecError::ScopeChanged(_) => "The host changed during the check.".to_owned(),
        ExecError::Cancelled => "The check was cancelled.".to_owned(),
        ExecError::Unresolved(_) => "The check did not receive a final result.".to_owned(),
    })
}

#[cfg(test)]
mod tests;
