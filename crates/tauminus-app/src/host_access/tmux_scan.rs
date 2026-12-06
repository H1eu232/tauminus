// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::HashSet;
use std::time::Duration;

use tauminus_domain::{
    Acted, CreateError, HostRef, Probe, ProbeError, RuntimeId, RuntimeInstance, SessionKey,
    SessionName, SessionVerdict, TmuxVersion, judge, read_action, read_by_token, read_created,
    read_probe,
};

use crate::host_links::{TmuxSessionIdentity, TmuxSessionScan};
use crate::tmux::{Change, TmuxError};

use super::{
    Arc, AtomicBool, ExecError, ExecOutput, ExecRequest, HostId, OpenClass, OsFamily,
    SshConnection, SshHosts, family_of_login_dir, open_sftp, remote_command, run_command,
    run_command_noting,
};

const SCAN_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_OUTPUT: usize = 8 * 1024 * 1024;
const MAX_SESSIONS: usize = 20_000;
const IDENTITY_FORMAT: &str = "#{pid} #{start_time} #{session_id} #{session_created}";
/// A probe reads a handful of lines: 1 000 windows at 32 bytes is the bound.
const PROBE_OUTPUT: usize = 64 * 1024;
const FORMAT_PROBE_SERVER: &str = "P #{pid} #{start_time} #{session_id} #{session_created}";
const FORMAT_PROBE_VERSION: &str = "V #{version}";
const FORMAT_PROBE_WINDOWS: &str = "W #{window_id} #{window_panes}";
const FORMAT_CREATED: &str = "P #{pid} #{start_time} #{session_id} #{session_created}";
const FORMAT_LISTED: &str =
    "S #{pid} #{start_time} #{session_id} #{session_created} #{TAUMINUS_SESSION}";

/// Whether `token` is the 128-bit `TAUMINUS_SESSION` value: 32 lowercase hex
/// digits.
fn token_ok(token: &str) -> bool {
    token.len() == 32
        && token
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// What a create must hold before anything is sent: a 128-bit token and a
/// folder tmux reads as plain text. The folder goes to `-c`, which tmux
/// expands as a format: `#(...)` in a directory name would run a command as
/// this user, so `#` is doubled when it is sent, which tmux reads as a plain
/// `#`. A `;` ends a tmux command when it closes an argument, so a folder
/// with one is refused.
pub(crate) fn check_create_request(token: &str, folder: Option<&str>) -> Result<(), TmuxError> {
    if !token_ok(token) {
        return Err(TmuxError::Refused(
            "the session token is not 128 bits".into(),
        ));
    }
    if folder
        .is_some_and(|f| !f.starts_with('/') || f.contains(';') || f.chars().any(char::is_control))
    {
        return Err(TmuxError::Refused(
            "the folder is not an absolute path without ';' or control characters".into(),
        ));
    }
    Ok(())
}

impl SshHosts {
    /// Reads identities from the default tmux server on the authorized lease.
    /// No login is attempted, and the only remote command is list-sessions.
    pub async fn scan_tmux(
        &self,
        host: &HostId,
        connection: &Arc<dyn SshConnection>,
    ) -> Result<TmuxSessionScan, ExecError> {
        tokio::time::timeout(SCAN_TIMEOUT, self.scan_tmux_inner(host, connection))
            .await
            .unwrap_or(Err(ExecError::TimedOut))
    }

    async fn scan_tmux_inner(
        &self,
        host: &HostId,
        connection: &Arc<dyn SshConnection>,
    ) -> Result<TmuxSessionScan, ExecError> {
        let channels = self.exec_channels(host, connection);
        let sftp = open_sftp(&channels.opens, OpenClass::Regular, connection)
            .await
            .map_err(ExecError::Unreachable)?;
        let home = sftp
            .canonicalize(".")
            .await
            .map_err(|error| ExecError::Unreachable(error.to_string()))?;
        if family_of_login_dir(&home) == OsFamily::Windows {
            return Err(ExecError::Spawn(
                "tmux scanning is unavailable on Windows hosts".into(),
            ));
        }
        let command = default_tmux_command(["list-sessions", "-F", IDENTITY_FORMAT])?;
        let output = run_command(
            &channels,
            OpenClass::Regular,
            connection,
            &command,
            MAX_OUTPUT,
            SCAN_TIMEOUT,
        )
        .await?;
        parse(host, &output)
    }

    /// Asks the default tmux server about one session on the lease that will
    /// attach, and judges the answer against the stored key and witness
    /// (10-R2). One exec call, one invocation of tmux: the server, the session
    /// and its windows are read at one instant. Nothing here changes a
    /// session, and a reply that is not in the documented shape is a failed
    /// check, never "gone".
    pub(crate) async fn probe_tmux_session(
        &self,
        host: &HostId,
        connection: &Arc<dyn SshConnection>,
        key: &SessionKey,
        witness: Option<u64>,
    ) -> Result<Probe, TmuxError> {
        let id = key.runtime_id.as_str();
        if !tmux_id(id) {
            return Err(TmuxError::CheckFailed(
                "The session id is not a tmux id.".into(),
            ));
        }
        let command = default_tmux_command([
            "display-message",
            "-p",
            "-t",
            id,
            FORMAT_PROBE_SERVER,
            ";",
            "display-message",
            "-p",
            FORMAT_PROBE_VERSION,
            ";",
            "list-windows",
            "-t",
            id,
            "-F",
            FORMAT_PROBE_WINDOWS,
        ])
        .map_err(|e| exec_failure(&e))?;
        let output = self.exec_tmux(host, connection, &command).await?;
        let text = std::str::from_utf8(&output.stdout).map_err(|_| unreadable())?;
        if output.truncated {
            return Err(unreadable());
        }
        match read_probe(&key.runtime_id, output.code, text) {
            Ok(probe) => match judge(&key.instance, witness, &probe) {
                SessionVerdict::Match => Ok(probe),
                SessionVerdict::InstanceChanged => Err(TmuxError::Changed(Change::InstanceChanged)),
                SessionVerdict::WitnessChanged => Err(TmuxError::Changed(Change::WitnessChanged)),
            },
            Err(ProbeError::Gone(Some(answering))) if answering != key.instance => {
                Err(TmuxError::Changed(Change::InstanceChanged))
            }
            Err(ProbeError::Gone(_)) => Err(TmuxError::Changed(Change::Gone)),
            Err(ProbeError::NotRunning) => Err(TmuxError::Changed(Change::NotRunning)),
            Err(ProbeError::NotInstalled) => Err(TmuxError::NotInstalled),
            Err(ProbeError::Unreadable) => Err(unreadable()),
        }
    }

    /// Makes a detached session with `new-session -d`, never `-A`: an
    /// existing name fails with "duplicate session" and attaches to nothing.
    /// It is the one command here that starts a server, and only an explicit
    /// create sends it. tmux before 3.2 refuses (`-e` needs it). `token` is
    /// the 128-bit `TAUMINUS_SESSION` value, 32 lowercase hex digits.
    pub(crate) async fn create_tmux_session(
        &self,
        host: &HostId,
        connection: &Arc<dyn SshConnection>,
        name: &SessionName,
        folder: Option<&str>,
        token: &str,
        sent: &Arc<AtomicBool>,
    ) -> Result<TmuxSessionIdentity, TmuxError> {
        check_create_request(token, folder)?;
        let folder = folder.map(|f| f.replace('#', "##"));
        let version = self
            .exec_tmux(
                host,
                connection,
                &default_tmux_command(["-V"]).map_err(|e| exec_failure(&e))?,
            )
            .await?;
        let text = std::str::from_utf8(&version.stdout).map_err(|_| unreadable())?;
        let found = (version.code == Some(0))
            .then(|| text.strip_suffix('\n')?.strip_prefix("tmux "))
            .flatten()
            .and_then(TmuxVersion::parse);
        match found {
            Some(v) if v >= TmuxVersion::MIN => {}
            Some(v) => {
                return Err(TmuxError::TooOld(format!("{}.{}", v.major, v.minor)));
            }
            None if version.code == Some(127) => return Err(TmuxError::NotInstalled),
            None => return Err(unreadable()),
        }
        let environment = format!("TAUMINUS_SESSION={token}");
        let mut args = vec![
            "new-session",
            "-d",
            "-P",
            "-F",
            FORMAT_CREATED,
            "-s",
            name.as_str(),
            "-e",
            &environment,
        ];
        if let Some(folder) = &folder {
            args.extend(["-c", folder.as_str()]);
        }
        let command = created_tmux_command(args).map_err(|e| exec_failure(&e))?;
        let output = self
            .exec_tmux_acting(host, connection, &command, sent)
            .await?;
        let text = std::str::from_utf8(&output.stdout).map_err(|_| unreadable())?;
        if output.truncated {
            return Err(unreadable());
        }
        match read_created(name, output.code, text) {
            Ok((instance, runtime_id, created_seconds)) => Ok(TmuxSessionIdentity {
                key: SessionKey::new(HostRef::Saved(host.clone()), instance, runtime_id),
                created_seconds,
            }),
            Err(CreateError::Duplicate) => Err(TmuxError::NameTaken(name.as_str().to_owned())),
            Err(CreateError::Refused) => {
                Err(TmuxError::Refused("tmux did not create the session".into()))
            }
        }
    }

    /// Looks for the session a create with `token` made, by the
    /// `TAUMINUS_SESSION` it carries and not by its name, which anyone may
    /// have changed since: one read of every session of the server with its
    /// token. `Some` is a session of ours, `None` is a server that answered
    /// and none carries the token, or none runs: the only verdict that lets a
    /// create go ahead. Anything the host says that does not read, or a host
    /// that cannot be asked, is an error and never "absent". Nothing is
    /// changed. O(n) in the sessions.
    pub(crate) async fn find_created_tmux_session(
        &self,
        host: &HostId,
        connection: &Arc<dyn SshConnection>,
        token: &str,
    ) -> Result<Option<TmuxSessionIdentity>, TmuxError> {
        if !token_ok(token) {
            return Err(TmuxError::Refused(
                "the session token is not 128 bits".into(),
            ));
        }
        let command = default_tmux_command(["list-sessions", "-F", FORMAT_LISTED])
            .map_err(|e| exec_failure(&e))?;
        let output = self.exec_tmux(host, connection, &command).await?;
        let text = std::str::from_utf8(&output.stdout).map_err(|_| unreadable())?;
        if output.truncated {
            return Err(unreadable());
        }
        match read_by_token(token, output.code, text) {
            Ok(Some((instance, id, created_seconds))) => Ok(Some(TmuxSessionIdentity {
                key: SessionKey::new(HostRef::Saved(host.clone()), instance, id),
                created_seconds,
            })),
            Ok(None) => Ok(None),
            Err(ProbeError::NotInstalled) => Err(TmuxError::NotInstalled),
            Err(_) => Err(unreadable()),
        }
    }

    /// Runs `action` on the session in one tmux invocation that carries the
    /// server's and the session's identity, so the server that executes it
    /// evaluates them: a restart between the check and this call leaves a
    /// different `#{pid}` and nothing runs (ADR 0044, End is bound to the
    /// verified server). The reply is read as [`Acted`].
    pub(crate) async fn run_guarded_tmux(
        &self,
        host: &HostId,
        connection: &Arc<dyn SshConnection>,
        identity: &TmuxSessionIdentity,
        action: &Guarded,
        sent: &Arc<AtomicBool>,
    ) -> Result<Acted, TmuxError> {
        let (id, guard) = identity_guard(identity).ok_or_else(|| {
            TmuxError::CheckFailed("The session identity is not a tmux one.".into())
        })?;
        let then = match action {
            Guarded::Rename(name) => format!("rename-session -t '{id}' '{}'", name.as_str()),
            Guarded::End => format!("kill-session -t '{id}'"),
        };
        let command = default_tmux_command([
            "if-shell",
            "-F",
            "-t",
            &format!("{id}:"),
            &guard,
            &then,
            "display-message -p MISMATCH",
        ])
        .map_err(|e| exec_failure(&e))?;
        let output = self
            .exec_tmux_acting(host, connection, &command, sent)
            .await?;
        let text = std::str::from_utf8(&output.stdout).unwrap_or("\u{fffd}");
        Ok(if output.truncated {
            Acted::Unclear
        } else {
            read_action(output.code, text)
        })
    }

    /// As [`exec_tmux`](Self::exec_tmux) for a command that changes something
    /// (create, rename, end). Once the request was sent the command may have
    /// run, so a lost link, a closed channel or a timeout after that is
    /// [`TmuxError::Unconfirmed`] and never a failed check: the caller does not
    /// repeat it, and a rescan decides. Only a failure before the send is
    /// `CheckFailed`. ADR 0044, "Interrupted End".
    async fn exec_tmux_acting(
        &self,
        host: &HostId,
        connection: &Arc<dyn SshConnection>,
        command: &str,
        sent: &Arc<AtomicBool>,
    ) -> Result<ExecOutput, TmuxError> {
        let channels = self.exec_channels(host, connection);
        let outcome = tokio::time::timeout(
            SCAN_TIMEOUT,
            run_command_noting(
                &channels,
                OpenClass::Regular,
                connection,
                command,
                PROBE_OUTPUT,
                SCAN_TIMEOUT,
                sent,
            ),
        )
        .await
        .unwrap_or(Err(ExecError::TimedOut));
        outcome.map_err(|error| {
            if sent.load(std::sync::atomic::Ordering::SeqCst) {
                TmuxError::Unconfirmed
            } else {
                exec_failure(&error)
            }
        })
    }

    async fn exec_tmux(
        &self,
        host: &HostId,
        connection: &Arc<dyn SshConnection>,
        command: &str,
    ) -> Result<ExecOutput, TmuxError> {
        let channels = self.exec_channels(host, connection);
        tokio::time::timeout(
            SCAN_TIMEOUT,
            run_command(
                &channels,
                OpenClass::Regular,
                connection,
                command,
                PROBE_OUTPUT,
                SCAN_TIMEOUT,
            ),
        )
        .await
        .unwrap_or(Err(ExecError::TimedOut))
        .map_err(|e| exec_failure(&e))
    }
}

/// An action that runs only on the verified server and session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Guarded {
    Rename(SessionName),
    End,
}

fn unreadable() -> TmuxError {
    TmuxError::CheckFailed("The reply of tmux could not be read.".into())
}

fn exec_failure(error: &ExecError) -> TmuxError {
    TmuxError::CheckFailed(match error {
        ExecError::Unreachable(_) => "The host could not be reached.".to_owned(),
        ExecError::TimedOut => "The host did not answer within 15 s.".to_owned(),
        ExecError::Spawn(_) => "The command could not start on the host.".to_owned(),
        ExecError::ScopeChanged(_) => "The host changed during the check.".to_owned(),
        ExecError::Cancelled => "The check was cancelled.".to_owned(),
        ExecError::Unresolved(_) => "The check did not receive a final result.".to_owned(),
    })
}

/// How a command finds the server and prints.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Wire {
    /// `-S` on the default socket: never creates a socket directory. The
    /// locale is C, so tmux's own messages read as documented.
    Listing,
    /// One server version, including when an older server retains the client's stdout.
    Version,
    /// `-L default`: creates the socket directory, for the one command that
    /// may start a server.
    Starting,
    /// A client that draws on the channel's PTY: the user's locale stays.
    Client,
}

/// The folder tmux keeps its default socket in is checked before `-S` names a
/// socket in it. `-S` skips the check tmux makes of its own folder, so on a
/// shared host another account could create `tmux-<uid>` first and run a
/// server there. The folder, when it exists, must be a real directory (not a
/// link), ours, and closed to others and not writable by the group, as tmux
/// itself requires of the folder it makes. A missing folder is a missing
/// server, as before. It exits with [`UNSAFE_SOCKET_FOLDER`] otherwise.
const GUARD: &str = r#"d="${TMUX_TMPDIR:-/tmp}/tmux-$uid"; if [ -e "$d" ] || [ -L "$d" ]; then [ -d "$d" ] && [ ! -L "$d" ] && [ -O "$d" ] || exit 126; case $(ls -ldn "$d") in d??????---*) ;; *) exit 126;; esac; case $(ls -ldn "$d") in d????w*) exit 126;; esac; fi;"#;

/// The status the guard exits with for a socket folder that is not safe.
const UNSAFE_SOCKET_FOLDER: i32 = 126;

pub(super) fn tmux_command<'a>(
    wire: Wire,
    args: impl IntoIterator<Item = &'a str>,
) -> Result<String, ExecError> {
    remote_command(&tmux_request(wire, args))
}

/// Lists the running default server's version, in the same private socket directory as a
/// session scan. Query the server directly, including when it has no sessions.
pub(crate) fn server_version_request() -> ExecRequest {
    // On 3.1c, list-commands can expand a global format without a pane, but
    // invoking it directly starts a temporary server. if-shell requires a live one.
    let mut request = tmux_request(
        Wire::Version,
        [
            "if-shell",
            "-F",
            "1",
            "list-commands -F '#{?#{==:#{command_list_name},list-sessions},#{version},}'",
        ],
    );
    request.live_only = true;
    request
}

pub(crate) enum ServerVersion {
    Stopped,
    Running(String),
}

impl ServerVersion {
    pub(crate) fn running(&self) -> Option<&str> {
        match self {
            Self::Running(version) => Some(version),
            Self::Stopped => None,
        }
    }
}

pub(crate) fn read_server_version(output: &ExecOutput) -> Option<ServerVersion> {
    if output.truncated || output.stopped_at_cap || output.post_pin_error.is_some() {
        return None;
    }
    let text = std::str::from_utf8(&output.stdout).ok()?;
    if output.code == Some(1) && no_server(text) {
        return Some(ServerVersion::Stopped);
    }
    let mut lines = text.lines();
    let version = lines.next()?.trim_end_matches('\r');
    if output.code != Some(0)
        || version.len() > 32
        || !version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+' | b'_'))
        || TmuxVersion::parse(version).is_none()
        || lines.next().is_some()
    {
        return None;
    }
    Some(ServerVersion::Running(version.to_owned()))
}

fn tmux_request<'a>(wire: Wire, args: impl IntoIterator<Item = &'a str>) -> ExecRequest {
    let script = match wire {
        Wire::Listing => {
            format!(r#"uid=$(id -u) || exit 125; {GUARD} exec tmux -S "$d/default" "$@" 2>&1"#)
        }
        Wire::Version => {
            // A pre-3.2 server can retain the stdout fd sent by a newer client.
            // Finish on the client's status even when its pipe stays open at the peer.
            format!(
                r#"uid=$(id -u) || exit 125; {GUARD}
{{ tmux -S "$d/default" "$@" 2>&1; printf '\n#status %s\n' "$?"; }} |
awk '/^#status [0-9]+$/ {{ done=1; status=$2; exit }} NF {{ print }} END {{ exit done ? status : 125 }}'"#
            )
        }
        // The client's own terminal is read once, and written in place of
        // @TTY@ in the arguments that name it, so what the server writes goes
        // to this attempt and to no other client.
        Wire::Client => format!(
            r#"uid=$(id -u) || exit 125; {GUARD} T=$(tty) || exit 125; n=$#; while [ $n -gt 0 ]; do a=$1; shift; case $a in *@TTY@*) a=${{a%%@TTY@*}}$T${{a#*@TTY@}};; esac; set -- "$@" "$a"; n=$((n-1)); done; exec tmux -S "$d/default" "$@" 2>&1"#
        ),
        Wire::Starting => r#"exec tmux -L default "$@" 2>&1"#.to_owned(),
    };
    let mut words = vec!["sh".to_owned(), "-c".to_owned(), script, "sh".to_owned()];
    words.extend(args.into_iter().map(str::to_owned));
    let mut request = ExecRequest::new(words);
    if wire != Wire::Client {
        request.env = vec![("LC_ALL".into(), "C".into())];
    }
    request.env_remove = [
        "TMUX",
        "TMUX_PANE",
        "HC_SESSION",
        "HC_SOCKET",
        "HC_TERMINAL_ID",
    ]
    .map(str::to_owned)
    .to_vec();
    request
}

fn default_tmux_command<'a>(args: impl IntoIterator<Item = &'a str>) -> Result<String, ExecError> {
    tmux_command(Wire::Listing, args)
}

fn created_tmux_command<'a>(args: impl IntoIterator<Item = &'a str>) -> Result<String, ExecError> {
    tmux_command(Wire::Starting, args)
}

/// The session id and the format that is true only on the server and session
/// the identity names: pid and start time of the server, id and creation
/// second of the session. `None` when the identity is not a tmux one.
fn identity_guard(identity: &TmuxSessionIdentity) -> Option<(String, String)> {
    let (pid, start) = identity
        .key
        .instance
        .as_str()
        .strip_prefix("tmux:")?
        .split_once(':')?;
    let id = identity.key.runtime_id.as_str();
    if !tmux_id(id) {
        return None;
    }
    let created = identity.created_seconds;
    let server = format!("#{{&&:#{{==:#{{pid}},{pid}}},#{{==:#{{start_time}},{start}}}}}");
    let session =
        format!("#{{&&:#{{==:#{{session_id}},{id}}},#{{==:#{{session_created}},{created}}}}}");
    Some((id.to_owned(), format!("#{{&&:{server},{session}}}")))
}

/// How an attach reaches tmux.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Attach<'a> {
    /// `-C`, for a channel with no PTY.
    Control,
    /// tmux's own client on a PTY; `-u` when the host's character set is
    /// UTF-8. The guard prints `TAUMINUS-ATTACH <nonce>` once it passed,
    /// immediately before the attach, and the reader takes nothing else as
    /// the acknowledgement: a greeting the login shell prints cannot know it.
    /// `sync` (tmux 3.2 and later) gives the client the `sync` feature, so
    /// tmux brackets its redraw with synchronized-output marks and the reader
    /// knows where the first screen ends.
    Pty {
        utf8: bool,
        nonce: &'a str,
        sync: bool,
    },
}

/// The acknowledgement of this attempt: an operating system command that the
/// guarded command's own shell writes to this attempt's terminal once the
/// attach succeeded (`attach-session` ran, and the commands after it run only
/// then). Private, invisible in a terminal, and made of the attempt's nonce.
pub(crate) fn attach_acknowledgement(nonce: &str) -> Vec<u8> {
    format!("\u{1b}]777;tauminus-ack;{nonce}\u{7}").into_bytes()
}

/// Where tmux's own client begins on this attempt's terminal: the outer
/// shell writes it right before it runs tmux, so what comes before is the
/// login's (a banner, a shell's startup output) and what follows is tmux's.
/// Made of the attempt's nonce, as the acknowledgement.
pub(crate) fn attach_start(nonce: &str) -> Vec<u8> {
    format!("\u{1b}]777;tauminus-start;{nonce}\u{7}").into_bytes()
}

/// What this attempt prints when the guard failed and nothing attached.
pub(crate) fn attach_refusal(nonce: &str) -> Vec<u8> {
    format!("MISMATCH {nonce}").into_bytes()
}

/// A shell snippet for the server's `run-shell` that writes `text` to this
/// attempt's own terminal, `@TTY@`, which the outer shell fills in. The nonce
/// is built from two parts at run time, so the whole marker is in no echo or
/// error message. Both parts are in the command line, which any account on
/// the host can read with `ps`, so the marker can be forged by one. It stops
/// a greeting, a prompt or stray output from being taken for the
/// acknowledgement. It is not authentication. What keeps the attach on the
/// verified session is tmux itself, which runs the guard in its own queue.
fn write_to_own_tty(nonce: &str, text: &str) -> String {
    let (first, second) = nonce.split_at(nonce.len() / 2);
    format!("run-shell 'A={first}; B={second}; printf \"{text}\" > @TTY@'")
}

/// The command that attaches to the identified session, and only to it. The
/// check and the attach run in one server queue, so a server that restarted
/// and reused the id between the probe and this channel's open prints
/// `MISMATCH` and attaches nothing. `-d` is never passed: another client
/// keeps its view.
pub(crate) fn verified_tmux_attach(
    identity: &TmuxSessionIdentity,
    how: Attach<'_>,
) -> Option<String> {
    let (id, guard) = identity_guard(identity)?;
    let (wire, flags): (Wire, Vec<&str>) = match how {
        Attach::Control => (Wire::Listing, vec!["-u", "-C"]),
        Attach::Pty { utf8, sync, .. } => {
            let mut flags = Vec::new();
            if utf8 {
                flags.push("-u");
            }
            if sync {
                flags.extend(["-T", "sync"]);
            }
            (Wire::Client, flags)
        }
    };
    let (attach, otherwise) = match how {
        Attach::Pty { nonce, .. } => {
            // A nonce is hex: nothing in it needs a quote.
            if !nonce.bytes().all(|b| b.is_ascii_hexdigit()) || nonce.len() < 32 {
                return None;
            }
            // The acknowledgement comes after attach-session, in the same
            // queue: a failed attach stops the queue before it, and it is
            // written to our own terminal, whichever client tmux would call
            // the current one. A failed guard writes its own refusal.
            (
                format!(
                    "attach-session -t '{id}' ; {}",
                    write_to_own_tty(nonce, "\\033]777;tauminus-ack;$A$B\\007")
                ),
                write_to_own_tty(nonce, "MISMATCH $A$B\\n"),
            )
        }
        Attach::Control => (
            format!("attach-session -t '{id}'"),
            "display-message -p MISMATCH".to_owned(),
        ),
    };
    let target = format!("{id}:");
    let args = flags
        .iter()
        .copied()
        .chain(["if-shell", "-F", "-t", &target, &guard, &attach, &otherwise]);
    let mut request = tmux_request(wire, args);
    if let Attach::Pty { nonce, .. } = how {
        // The start of tmux's output on this terminal, written by the outer
        // shell right before it runs tmux. The nonce is in two parts, so the
        // whole marker is in no echo of the command.
        let (first, second) = nonce.split_at(nonce.len() / 2);
        let script = request.argv.get_mut(2)?;
        if script.matches("exec tmux").count() != 1 {
            return None;
        }
        *script = script.replacen(
            "exec tmux",
            &format!("printf '\\033]777;tauminus-start;%s%s\\007' {first} {second}; exec tmux"),
            1,
        );
    }
    remote_command(&request).ok()
}

fn parse(host: &HostId, output: &ExecOutput) -> Result<TmuxSessionScan, ExecError> {
    if output.truncated {
        return Err(ExecError::Spawn(
            "the tmux session list exceeded its output limit".into(),
        ));
    }
    let text = std::str::from_utf8(&output.stdout).map_err(|_| invalid_listing())?;
    match output.code {
        Some(1) if no_server(text) => return Ok(TmuxSessionScan::NotRunning),
        Some(127) => return Ok(TmuxSessionScan::NotInstalled),
        Some(UNSAFE_SOCKET_FOLDER) => {
            return Err(ExecError::Spawn(
                "The default tmux socket folder is not private to this account, so it was not used."
                    .into(),
            ));
        }
        Some(0) => {}
        _ => {
            return Err(ExecError::Spawn(
                "The default tmux server could not be checked.".into(),
            ));
        }
    }

    let mut seen = HashSet::new();
    let mut sessions: Vec<TmuxSessionIdentity> = Vec::new();
    for line in text.lines() {
        if sessions.len() == MAX_SESSIONS {
            return Err(ExecError::Spawn(
                "the tmux session list contained too many sessions".into(),
            ));
        }
        let mut fields = line.split_ascii_whitespace();
        let pid: u32 = positive(fields.next()).ok_or_else(invalid_listing)?;
        let start: u64 = positive(fields.next()).ok_or_else(invalid_listing)?;
        let id = fields
            .next()
            .filter(|id| tmux_id(id))
            .ok_or_else(invalid_listing)?;
        let created_seconds: u64 = positive(fields.next()).ok_or_else(invalid_listing)?;
        if fields.next().is_some() || !seen.insert(id) {
            return Err(invalid_listing());
        }
        let instance = RuntimeInstance::tmux(pid, start);
        if sessions
            .first()
            .is_some_and(|session| session.key.instance != instance)
        {
            return Err(invalid_listing());
        }
        let runtime_id = RuntimeId::parse(id).map_err(|_| invalid_listing())?;
        sessions.push(TmuxSessionIdentity {
            key: SessionKey::new(HostRef::Saved(host.clone()), instance, runtime_id),
            created_seconds,
        });
    }
    Ok(TmuxSessionScan::Sessions(sessions))
}

fn positive<T: std::str::FromStr>(value: Option<&str>) -> Option<T> {
    let value = value?;
    if value.starts_with('0') || !value.bytes().all(|digit| digit.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

fn tmux_id(value: &str) -> bool {
    tauminus_domain::tmux_session_id(value).is_some()
}

fn no_server(text: &str) -> bool {
    let line = text.trim_end_matches(['\r', '\n']);
    if line.contains(['\r', '\n']) {
        return false;
    }
    line.strip_prefix("no server running on ")
        .or_else(|| {
            line.strip_prefix("error connecting to ")?
                .strip_suffix(" (No such file or directory)")
        })
        .is_some_and(|socket| socket.starts_with('/') && socket.ends_with("/default"))
}

fn invalid_listing() -> ExecError {
    ExecError::Spawn("the tmux session identities could not be verified".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(text: &str, code: Option<i32>) -> ExecOutput {
        ExecOutput {
            post_pin_error: None,
            code,
            stdout: text.as_bytes().to_vec(),
            stderr: Vec::new(),
            stopped_at_cap: false,
            truncated: false,
        }
    }

    #[test]
    fn server_version_requires_one_valid_server_reply() {
        assert!(
            matches!(read_server_version(&reply("3.3a\n", Some(0))), Some(ServerVersion::Running(v)) if v == "3.3a")
        );
        assert!(matches!(
            read_server_version(&reply(
                "no server running on /tmp/tmux-1000/default\n",
                Some(1)
            )),
            Some(ServerVersion::Stopped)
        ));
        for text in ["", "3.3a\n3.4\n", "version unknown"] {
            assert!(read_server_version(&reply(text, Some(0))).is_none());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn version_query_reads_a_live_empty_server_and_leaves_an_absent_socket_alone() {
        use std::io::ErrorKind;
        use std::process::Stdio;
        use std::time::Duration;
        use tokio::process::Command;
        use tokio::time::timeout;

        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        let binary = match Command::new("tmux").arg("-V").output().await {
            Err(error) if error.kind() == ErrorKind::NotFound => return,
            result => result.unwrap(),
        };
        assert!(binary.status.success());
        let binary = String::from_utf8(binary.stdout).unwrap();
        let version = binary.trim().strip_prefix("tmux ").unwrap();
        let query = async || {
            let request = server_version_request();
            let mut cmd = Command::new(&request.argv[0]);
            cmd.args(&request.argv[1..]).envs(request.env);
            for name in request.env_remove {
                cmd.env_remove(name);
            }
            // A freshly upgraded client may be querying an older, still-running server.
            if let Some(path) = std::env::var_os("TAUMINUS_TEST_TMUX_CLIENT_PATH") {
                cmd.env("PATH", path);
            }
            let out = timeout(
                Duration::from_secs(3),
                cmd.env("TMUX_TMPDIR", dir).kill_on_drop(true).output(),
            )
            .await;
            out.map(|out| {
                let out = out.unwrap();
                read_server_version(&reply(
                    std::str::from_utf8(&out.stdout).unwrap(),
                    out.status.code(),
                ))
            })
        };
        assert!(matches!(query().await, Ok(Some(ServerVersion::Stopped))));
        assert_eq!(dir.read_dir().unwrap().count(), 0);
        let run = async |args: &[&str]| {
            let ok = Command::new("tmux")
                .args(args)
                .env_remove("TMUX")
                .env("TMUX_TMPDIR", dir)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .status()
                .await
                .unwrap();
            assert!(ok.success(), "{args:?}");
        };
        run(&["-f", "/dev/null", "new-session", "-d", "-s", "last"]).await;
        let active = query().await;
        run(&["set-option", "-s", "exit-empty", "off"]).await;
        run(&["kill-session", "-t", "last"]).await;
        let empty = query().await;
        run(&["kill-server"]).await;
        for state in [active, empty] {
            assert!(
                matches!(state, Ok(Some(ServerVersion::Running(s))) if s == version),
                "the client must return the live server's version {version} without waiting for pipe EOF"
            );
        }
        assert!(matches!(query().await, Ok(Some(ServerVersion::Stopped))));
    }

    #[test]
    fn reads_a_host_bound_session_key_and_witness_for_each_session() {
        let host = HostId::parse("web").unwrap();
        let TmuxSessionScan::Sessions(sessions) = parse(
            &host,
            &reply(
                "123 1700000000 $0 1700000003\n123 1700000000 $3 1700000005\n",
                Some(0),
            ),
        )
        .unwrap() else {
            panic!("expected session identities");
        };
        assert_eq!(sessions.len(), 2);
        assert_eq!(
            sessions[1].key,
            SessionKey::new(
                HostRef::Saved(host),
                RuntimeInstance::tmux(123, 1_700_000_000),
                RuntimeId::parse("$3").unwrap(),
            )
        );
        assert_eq!(sessions[1].created_seconds, 1_700_000_005);
    }

    #[test]
    fn only_the_default_socket_absence_diagnostics_confirm_no_server() {
        let host = HostId::parse("web").unwrap();
        for text in [
            "no server running on /tmp/tmux-1000/default\n",
            "error connecting to /tmp/tmux-1000/default (No such file or directory)\n",
        ] {
            assert_eq!(
                parse(&host, &reply(text, Some(1))).unwrap(),
                TmuxSessionScan::NotRunning
            );
        }
        for text in [
            "",
            "error connecting to /tmp/tmux-1000/default (Permission denied)\n",
            "no server running on /tmp/tmux-1000/other\n",
            "no server running on /tmp/tmux-1000/default\nanother error\n",
        ] {
            assert!(parse(&host, &reply(text, Some(1))).is_err(), "{text}");
        }
        assert_eq!(
            parse(&host, &reply("sh: tmux: not found\n", Some(127))).unwrap(),
            TmuxSessionScan::NotInstalled
        );
        assert!(parse(&host, &reply("sh: id: not found\n", Some(125))).is_err());
        let refused = parse(&host, &reply("", Some(UNSAFE_SOCKET_FOLDER))).unwrap_err();
        assert!(refused.to_string().contains("not private"), "{refused}");
    }

    /// Runs the real wire script with tmux's own socket folder under `tmp`.
    async fn run_listing(tmp: &std::path::Path) -> (Option<i32>, String) {
        run_wire(Wire::Listing, tmp).await
    }

    async fn run_wire(wire: Wire, tmp: &std::path::Path) -> (Option<i32>, String) {
        let command = tmux_command(wire, ["list-sessions"]).unwrap();
        let out = tokio::process::Command::new("sh")
            .args(["-c", &command])
            .env("TMUX_TMPDIR", tmp)
            .output()
            .await
            .unwrap();
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        )
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn a_socket_folder_another_account_could_have_made_is_refused() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
        let root = std::env::temp_dir().join(format!("tauminus-guard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let uid = std::fs::metadata(&root).unwrap().uid();
        let folder = root.join(format!("tmux-{uid}"));
        // Missing folder: a missing server, as before.
        assert_ne!(run_listing(&root).await.0, Some(UNSAFE_SOCKET_FOLDER));
        std::fs::create_dir(&folder).unwrap();
        for (mode, safe) in [
            (0o700, true),
            (0o777, false),
            (0o770, false),
            (0o755, false),
            (0o750, true),
        ] {
            std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(mode)).unwrap();
            let (code, text) = run_listing(&root).await;
            assert_eq!(code != Some(UNSAFE_SOCKET_FOLDER), safe, "{mode:o} {text}");
        }
        // A link to a folder is refused even when the target is safe.
        std::fs::remove_dir(&folder).unwrap();
        let target = root.join("elsewhere");
        std::fs::create_dir(&target).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700)).unwrap();
        symlink(&target, &folder).unwrap();
        assert_eq!(run_listing(&root).await.0, Some(UNSAFE_SOCKET_FOLDER));
        assert_eq!(
            run_wire(Wire::Client, &root).await.0,
            Some(UNSAFE_SOCKET_FOLDER)
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn malformed_ambiguous_and_truncated_output_does_not_describe_sessions() {
        let host = HostId::parse("web").unwrap();
        for text in [
            "0 123 $0 456\n",
            "0012 123 $0 456\n",
            "12 123 $00 456\n",
            "12 123 bad 456\n",
            "12 123 $0 456 extra\n",
            "12 123 $0 456\n12 123 $0 456\n",
            "12 123 $0 456\n13 124 $1 460\n",
        ] {
            assert!(parse(&host, &reply(text, Some(0))).is_err(), "{text}");
        }
        let mut cut = reply("12 123 $0 456\n", Some(0));
        cut.truncated = true;
        assert!(parse(&host, &cut).is_err());
    }
}
