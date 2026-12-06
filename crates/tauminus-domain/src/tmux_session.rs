// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Attaching to a tmux session by key (spec 6.4, 10-R2, ADR 0044), as pure
//! functions over text the host sent.
//!
//! The host's words are hostile until read: a probe reply is accepted only in
//! the exact shape the probe command prints, and any other shape is a failed
//! check, never "the session is gone". [`judge`] compares the reply with the
//! stored key and witness. [`choose_path`] picks control mode or tmux's own
//! client. Both are total: every input has one answer, and the tests compare
//! them with an independent model over the whole small input space.

use thiserror::Error;

use crate::runtime::{RuntimeId, RuntimeInstance};
use crate::tmux_control::{LaunchPane, PaneId, TmuxVersion};

/// Longest session name Tauminus writes.
pub const MAX_SESSION_NAME: usize = 64;
/// Most windows a probe reads. A reply with more is hostile or broken.
pub const MAX_PROBE_WINDOWS: usize = 1_000;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error(
    "a session name is 1 to {MAX_SESSION_NAME} letters, digits, '_', '.' or '-', not starting with '-'"
)]
pub struct SessionNameError;

/// A session name Tauminus writes (create, rename): `[A-Za-z0-9_.-]{1,64}`,
/// never starting with `-`. `#` is out because tmux reads it as a format
/// that can run a command, and `:` because tmux rewrites it to `_`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SessionName(String);

impl SessionName {
    /// O(n).
    ///
    /// # Errors
    /// [`SessionNameError`] for an empty, long or odd name.
    pub fn parse(text: &str) -> Result<Self, SessionNameError> {
        let valid = !text.is_empty()
            && text.len() <= MAX_SESSION_NAME
            && !text.starts_with('-')
            && text
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
        if valid {
            Ok(Self(text.to_owned()))
        } else {
            Err(SessionNameError)
        }
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The server and session facts the probe command prints for one session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Probe {
    pub instance: RuntimeInstance,
    pub id: RuntimeId,
    /// `#{session_created}`, the witness kept beside the key.
    pub created: u64,
    pub version: Option<TmuxVersion>,
    /// Panes of each window, in the order tmux listed them.
    pub window_panes: Vec<u32>,
}

/// Why the probe reply is not a session's description.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ProbeError {
    /// tmux said the session does not exist, and nothing else. The server
    /// that said so, when it printed which one.
    #[error("the session no longer exists")]
    Gone(Option<RuntimeInstance>),
    /// tmux said no server runs on the default socket, and nothing else.
    #[error("no tmux server is running")]
    NotRunning,
    /// tmux is not installed or not on the path.
    #[error("tmux is not installed")]
    NotInstalled,
    /// Anything else: the reply cannot be trusted either way.
    #[error("the session could not be checked")]
    Unreadable,
}

/// A decimal with no sign and no leading zero.
fn number<T: std::str::FromStr>(text: &str) -> Option<T> {
    let ok = !text.is_empty()
        && text.bytes().all(|b| b.is_ascii_digit())
        && (text == "0" || !text.starts_with('0'));
    if ok { text.parse().ok() } else { None }
}

/// A tmux session id: `$` and a decimal with no sign and no leading zero.
/// O(n).
#[must_use]
pub fn tmux_session_id(text: &str) -> Option<RuntimeId> {
    let digits = text.strip_prefix('$')?;
    number::<u64>(digits)?;
    RuntimeId::parse(text).ok()
}

fn window_id(text: &str) -> Option<&str> {
    let digits = text.strip_prefix('@')?;
    number::<u64>(digits)?;
    Some(text)
}

fn no_server(line: &str) -> bool {
    line.strip_prefix("no server running on ")
        .or_else(|| {
            line.strip_prefix("error connecting to ")?
                .strip_suffix(" (No such file or directory)")
        })
        .is_some_and(|socket| socket.starts_with('/') && socket.ends_with("/default"))
}

/// The server `P` line: `P <pid> <start> <id> <created>`. With `full` false
/// the id and created fields may be empty, as tmux prints them for a missing
/// session.
fn server_line(
    line: &str,
    full: bool,
) -> Option<(RuntimeInstance, Option<RuntimeId>, Option<u64>)> {
    let rest = line.strip_prefix("P ")?;
    let mut fields = rest.split(' ');
    let pid: u32 = number(fields.next()?)?;
    let start: u64 = number(fields.next()?)?;
    let id = fields.next()?;
    let created = fields.next()?;
    if fields.next().is_some() {
        return None;
    }
    if !full && id.is_empty() && created.is_empty() {
        return Some((RuntimeInstance::tmux(pid, start), None, None));
    }
    Some((
        RuntimeInstance::tmux(pid, start),
        Some(tmux_session_id(id)?),
        Some(number(created)?),
    ))
}

/// Reads the reply of the probe command for session `wanted`.
///
/// The command prints, in order, `P <pid> <start> <id> <created>`,
/// `V <version>` and one `W <window id> <panes>` per window, and exits 0. For a
/// session that does not exist tmux prints a `P` line with an empty id and
/// exits 1 after `can't find session: <id>`. O(n) in the lines, at most
/// [`MAX_PROBE_WINDOWS`] + 3.
///
/// # Errors
/// [`ProbeError`]: the two documented absences are [`ProbeError::Gone`] and
/// [`ProbeError::NotRunning`]. Every other shape is [`ProbeError::Unreadable`].
pub fn read_probe(wanted: &RuntimeId, code: Option<i32>, text: &str) -> Result<Probe, ProbeError> {
    // Every line ends with a line feed, the last too: output cut short
    // mid-line is never read.
    let body = text.strip_suffix('\n').ok_or(ProbeError::Unreadable)?;
    let lines: Vec<&str> = body.split('\n').collect();
    match code {
        Some(0) => read_success(wanted, &lines),
        Some(1) => read_absence(wanted, &lines),
        Some(127) => Err(ProbeError::NotInstalled),
        _ => Err(ProbeError::Unreadable),
    }
}

fn read_success(wanted: &RuntimeId, lines: &[&str]) -> Result<Probe, ProbeError> {
    if lines.len() < 3 || lines.len() > MAX_PROBE_WINDOWS + 2 {
        return Err(ProbeError::Unreadable);
    }
    let (instance, id, created) = server_line(lines[0], true).ok_or(ProbeError::Unreadable)?;
    let (Some(id), Some(created)) = (id, created) else {
        return Err(ProbeError::Unreadable);
    };
    if &id != wanted {
        return Err(ProbeError::Unreadable);
    }
    let version = lines[1]
        .strip_prefix("V ")
        .filter(|v| !v.is_empty() && v.len() <= 32 && !v.chars().any(char::is_control))
        .ok_or(ProbeError::Unreadable)?;
    let mut seen = std::collections::HashSet::new();
    let mut window_panes = Vec::new();
    for line in &lines[2..] {
        let rest = line.strip_prefix("W ").ok_or(ProbeError::Unreadable)?;
        let (window, panes) = rest.split_once(' ').ok_or(ProbeError::Unreadable)?;
        let window = window_id(window).ok_or(ProbeError::Unreadable)?;
        let panes: u32 = number(panes).ok_or(ProbeError::Unreadable)?;
        if panes == 0 || !seen.insert(window) {
            return Err(ProbeError::Unreadable);
        }
        window_panes.push(panes);
    }
    Ok(Probe {
        instance,
        id,
        created,
        version: TmuxVersion::parse(version),
        window_panes,
    })
}

fn read_absence(wanted: &RuntimeId, lines: &[&str]) -> Result<Probe, ProbeError> {
    let missing = format!("can't find session: {wanted}");
    match lines {
        [one] if no_server(one) => Err(ProbeError::NotRunning),
        [one] if *one == missing => Err(ProbeError::Gone(None)),
        // The version line is printed before the error, so a server that
        // runs but lacks the session prints three lines.
        [server, version, last] if *last == missing && version.starts_with("V ") => {
            match server_line(server, false) {
                Some((instance, None, None)) => Err(ProbeError::Gone(Some(instance))),
                _ => Err(ProbeError::Unreadable),
            }
        }
        _ => Err(ProbeError::Unreadable),
    }
}

/// What the host answered to a command guarded by the session's identity
/// (rename, end): ADR 0044, "End is bound to the verified server".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Acted {
    /// No output and exit 0: the server ran the command.
    Done,
    /// `MISMATCH` and exit 0: the guard failed and nothing ran.
    Mismatch,
    /// Exit 1 with the documented "no server running" line: nothing ran and
    /// no session exists.
    NoServer,
    /// Any other output or status. Whether the command ran is not known, so
    /// it is never repeated.
    Unclear,
}

/// Reads the reply of a guarded command. O(n) in the text.
#[must_use]
pub fn read_action(code: Option<i32>, text: &str) -> Acted {
    match (code, text) {
        (Some(0), "") => Acted::Done,
        (Some(0), "MISMATCH\n") => Acted::Mismatch,
        (Some(1), text) => match text.strip_suffix('\n') {
            Some(line) if !line.contains('\n') && no_server(line) => Acted::NoServer,
            _ => Acted::Unclear,
        },
        _ => Acted::Unclear,
    }
}

/// Why a create did not give a session.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CreateError {
    /// tmux said `duplicate session: <name>`, and nothing else.
    #[error("a session with that name exists")]
    Duplicate,
    #[error("tmux did not create the session")]
    Refused,
}

/// Reads the reply of `new-session -d -P -F 'P #{pid} #{start_time}
/// #{session_id} #{session_created}'`: the key and the witness of the session
/// just made. One line, exit 0, nothing else. O(n) in the text.
///
/// # Errors
/// [`CreateError::Duplicate`] for the one documented refusal, else
/// [`CreateError::Refused`].
pub fn read_created(
    name: &SessionName,
    code: Option<i32>,
    text: &str,
) -> Result<(RuntimeInstance, RuntimeId, u64), CreateError> {
    let line = text
        .strip_suffix('\n')
        .filter(|line| !line.contains('\n'))
        .ok_or(CreateError::Refused)?;
    match code {
        Some(0) => match server_line(line, true) {
            Some((instance, Some(id), Some(created))) => Ok((instance, id, created)),
            _ => Err(CreateError::Refused),
        },
        Some(1) if line == format!("duplicate session: {}", name.as_str()) => {
            Err(CreateError::Duplicate)
        }
        _ => Err(CreateError::Refused),
    }
}

/// As [`read_created`], for `new-session -d -P -F 'P #{pid} #{start_time}
/// #{session_id} #{session_created} #{pane_id} #{pane_pid}'`: the same line
/// with the pane the new session's one program runs in, `%N`, and the pid of
/// its process, as the last two fields, so the pane's identity comes in the
/// reply that made the session and needs no second look. O(n) in the text.
///
/// # Errors
/// As [`read_created`]; a pane that is not `%` and a canonical decimal, or a
/// pid that is not a canonical positive decimal, is [`CreateError::Refused`].
pub fn read_created_with_pane(
    name: &SessionName,
    code: Option<i32>,
    text: &str,
) -> Result<(RuntimeInstance, RuntimeId, u64, LaunchPane), CreateError> {
    if code != Some(0) {
        return Err(read_created(name, code, text)
            .err()
            .unwrap_or(CreateError::Refused));
    }
    let line = text
        .strip_suffix('\n')
        .filter(|line| !line.contains('\n'))
        .ok_or(CreateError::Refused)?;
    let (rest, pid) = line.rsplit_once(' ').ok_or(CreateError::Refused)?;
    let pid: u32 = number(pid)
        .filter(|pid| *pid > 0)
        .ok_or(CreateError::Refused)?;
    let (head, pane) = rest.rsplit_once(" %").ok_or(CreateError::Refused)?;
    let pane: u32 = number(pane).ok_or(CreateError::Refused)?;
    let (instance, id, created) = read_created(name, code, &format!("{head}\n"))?;
    Ok((
        instance,
        id,
        created,
        LaunchPane {
            id: PaneId(pane),
            pid,
        },
    ))
}

/// The most sessions a reconcile reads. A reply with more is hostile or
/// broken.
pub const MAX_LISTED_SESSIONS: usize = 20_000;

/// Reads the reply of `list-sessions -F 'S #{pid} #{start_time}
/// #{session_id} #{session_created} #{TAUMINUS_SESSION}'` and finds the
/// session made with `token`, whatever its name is now: its identity, or
/// `None` when the server answered and no session carries the token, or none
/// runs. The token is the last field, as free text: a value with spaces
/// cannot move another field. Every line must read, and two sessions with
/// the token are not told apart, so neither is taken. O(n) in the text.
///
/// # Errors
/// [`ProbeError::NotInstalled`] for status 127, [`ProbeError::Unreadable`]
/// for any other shape.
pub fn read_by_token(
    token: &str,
    code: Option<i32>,
    text: &str,
) -> Result<Option<(RuntimeInstance, RuntimeId, u64)>, ProbeError> {
    let body = text.strip_suffix('\n').ok_or(ProbeError::Unreadable)?;
    match code {
        Some(0) => {}
        Some(1) if !body.contains('\n') && no_server(body) => return Ok(None),
        Some(127) => return Err(ProbeError::NotInstalled),
        _ => return Err(ProbeError::Unreadable),
    }
    let mut found = None;
    for (n, line) in body.split('\n').enumerate() {
        if n >= MAX_LISTED_SESSIONS {
            return Err(ProbeError::Unreadable);
        }
        let rest = line.strip_prefix("S ").ok_or(ProbeError::Unreadable)?;
        let mut fields = rest.splitn(5, ' ');
        let mut next = || fields.next().ok_or(ProbeError::Unreadable);
        let pid: u32 = number(next()?).ok_or(ProbeError::Unreadable)?;
        let start: u64 = number(next()?).ok_or(ProbeError::Unreadable)?;
        let id = tmux_session_id(next()?).ok_or(ProbeError::Unreadable)?;
        let created: u64 = number(next()?).ok_or(ProbeError::Unreadable)?;
        let carried = next()?;
        if carried == token {
            if found.is_some() {
                return Err(ProbeError::Unreadable);
            }
            found = Some((RuntimeInstance::tmux(pid, start), id, created));
        }
    }
    Ok(found)
}

/// What the probe says about a stored key and witness.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionVerdict {
    /// The same server, the same session, the same creation second.
    Match,
    /// Another server answers: restarted, or the pid and start time differ.
    InstanceChanged,
    /// The same server, the id answers, but another session was created
    /// under it.
    WitnessChanged,
}

/// Compares a probe with the stored key. `witness` is `None` only for a
/// session created in this run, whose creation second the server just told.
/// O(1).
#[must_use]
pub fn judge(instance: &RuntimeInstance, witness: Option<u64>, probe: &Probe) -> SessionVerdict {
    if &probe.instance != instance {
        SessionVerdict::InstanceChanged
    } else if witness.is_some_and(|w| w != probe.created) {
        SessionVerdict::WitnessChanged
    } else {
        SessionVerdict::Match
    }
}

/// How a session attaches (ADR 0044, "Two tmux attach paths").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachPath {
    /// A control client on a channel with no PTY: each pane's bytes arrive.
    Control,
    /// tmux's own client in a PTY: tmux draws its layout.
    Pty,
}

/// Control mode needs tmux 3.2 or later, a UTF-8 host and one pane in every
/// window. The first fact that is missing or unknown picks the PTY: an
/// unreadable version never reaches control mode. O(w).
#[must_use]
pub fn choose_path(version: Option<TmuxVersion>, utf8: bool, window_panes: &[u32]) -> AttachPath {
    let new_enough = version.is_some_and(|v| v >= TmuxVersion::MIN);
    if new_enough && utf8 && !window_panes.is_empty() && window_panes.iter().all(|&p| p == 1) {
        AttachPath::Control
    } else {
        AttachPath::Pty
    }
}

/// How the tab lays a session's windows out (ADR 0044, tab layout of path A).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowLayout {
    /// One window is one pane.
    Single,
    /// Two to four windows are panes of the tab.
    Panes,
    /// More windows show one at a time under a window bar.
    Bar,
}

/// The layout for `windows` windows. O(1).
#[must_use]
pub fn window_layout(windows: usize) -> WindowLayout {
    match windows {
        0 | 1 => WindowLayout::Single,
        2..=4 => WindowLayout::Panes,
        _ => WindowLayout::Bar,
    }
}

#[cfg(test)]
mod tests;
