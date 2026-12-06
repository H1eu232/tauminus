// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Reads the output of the scan script into [`ScanFacts`].
//!
//! Rules, each tested:
//!
//! 1. Output over 8 MiB or 20 000 lines, or marked truncated, is
//!    [`Reason::Overflow`] before any line is read and whatever the exit
//!    status. (The use case checks first; this is the same rule again.)
//! 2. The exit status and the `#end` trailer must agree, and the trailer must
//!    be the last line. Exit 0 with kind `ok` is a listing, with `absent` it
//!    is tmux not installed. Exit 1 with kind `noserver` is "no server
//!    running" and holds no record. Every other status is
//!    [`Reason::RuntimeFailed`]; a contradiction is [`Reason::BadOutput`].
//! 3. A line that has no valid shape is skipped and counted. A valid line
//!    that contradicts another (two sessions with one id, two server
//!    instances) is [`Reason::BadOutput`]: a scan never guesses which is true.
//! 4. A name is shown through `tauminus_cli::shown` (no control, bidi or
//!    zero-width character), cut to 128 characters, and falls back to the
//!    session id when nothing is left. Only ids, numbers and these two kinds
//!    of text are kept; no reason holds any of it.
//!
//! Cost: O(L) for L lines, with one hash map per record kind.

use std::collections::{HashMap, HashSet};

use tauminus_app::inventory::{
    MAX_LINES, MAX_NAME_CHARS, MAX_OUTPUT, MAX_PANES_PER_WINDOW, PaneRecord, Reason, RuntimeFact,
    RuntimeState, ScanFacts, SessionRecord,
};
use tauminus_app::ports::ExecOutput;
use tauminus_domain::{
    DiscoveredSession, HostRef, MAX_PATH, OsFamily, RuntimeId, RuntimeInstance, RuntimeKind,
    SessionKey, TmuxVersion, Window,
};

const MARK_WINDOWS: &str = "=W=";
const MARK_PANES: &str = "=P=";

/// What the trailer says about how tmux ended.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Ok,
    Absent,
    NoServer,
    Error,
}

struct Trailer {
    status: i32,
    kind: Kind,
}

/// A line sorted into the section it was found in.
struct Record<'a> {
    tag: u8,
    text: &'a str,
}

struct Scan<'a> {
    version: Option<&'a str>,
    trailer: Option<Trailer>,
    records: Vec<Record<'a>>,
    skipped: u32,
    session_rows_well_formed: bool,
}

pub(super) fn parse(
    host: &HostRef,
    family: OsFamily,
    output: &ExecOutput,
) -> Result<ScanFacts, Reason> {
    if output.truncated
        || output.stdout.len() > MAX_OUTPUT
        || output.stdout.split(|b| *b == b'\n').count() > MAX_LINES + 1
    {
        return Err(Reason::Overflow);
    }
    let scan = sort_lines(&output.stdout)?;
    let version = scan.version.and_then(version_token);
    let runtime = |state, session_list_complete| RuntimeFact {
        kind: RuntimeKind::Tmux,
        state,
        version: version.clone(),
        observed_ms: None,
        session_list_complete: Some(session_list_complete),
    };
    let status = output.code.ok_or(Reason::RuntimeFailed)?;
    match (status, scan.trailer.as_ref()) {
        (0 | 1, Some(trailer)) if trailer.status != status => Err(Reason::BadOutput),
        (0, Some(Trailer { kind: Kind::Ok, .. })) => listing(host, family, &scan, &runtime),
        (
            0,
            Some(Trailer {
                kind: Kind::Absent, ..
            }),
        ) if scan.records.is_empty() => Ok(ScanFacts {
            runtimes: vec![RuntimeFact {
                kind: RuntimeKind::Tmux,
                state: RuntimeState::Absent,
                version: None,
                observed_ms: None,
                session_list_complete: Some(scan.session_rows_well_formed),
            }],
            sessions: Vec::new(),
            skipped: scan.skipped,
        }),
        (
            1,
            Some(Trailer {
                kind: Kind::NoServer,
                ..
            }),
        ) if scan.records.is_empty() => Ok(ScanFacts {
            runtimes: vec![runtime(RuntimeState::NotRunning, scan.session_rows_well_formed)],
            sessions: Vec::new(),
            skipped: scan.skipped,
        }),
        (
            _,
            Some(Trailer {
                kind: Kind::Error, ..
            })
            | None,
        ) if status != 0 => Err(Reason::RuntimeFailed),
        (0 | 1, _) => Err(Reason::BadOutput),
        _ => Err(Reason::RuntimeFailed),
    }
}

/// Splits the output into control lines and records, and counts what has no
/// shape. Errors on a repeated or misplaced control line.
fn sort_lines(stdout: &[u8]) -> Result<Scan<'_>, Reason> {
    let mut scan = Scan {
        version: None,
        trailer: None,
        records: Vec::new(),
        skipped: 0,
        session_rows_well_formed: true,
    };
    // 0: sessions, 1: windows, 2: panes.
    let mut section = 0_u8;
    for raw in stdout.split(|b| *b == b'\n') {
        if raw.is_empty() {
            continue;
        }
        if scan.trailer.is_some() {
            // Anything after the trailer: the output is not what the script wrote.
            return Err(Reason::BadOutput);
        }
        let Ok(line) = std::str::from_utf8(raw) else {
            if section == 0 && !raw.starts_with(b"D ") {
                scan.session_rows_well_formed = false;
            }
            scan.skipped = scan.skipped.saturating_add(1);
            continue;
        };
        if let Some(control) = line.strip_prefix('#') {
            control_line(&mut scan, control)?;
        } else if line == MARK_WINDOWS || line == MARK_PANES {
            let wanted = if line == MARK_WINDOWS { 1 } else { 2 };
            if section + 1 != wanted {
                return Err(Reason::BadOutput);
            }
            section = wanted;
        } else {
            let tag = line.as_bytes()[0];
            let fits = match section {
                0 => matches!(tag, b'S' | b'D' | b'E'),
                1 => tag == b'W',
                _ => matches!(tag, b'P' | b'Q'),
            };
            if fits && line.as_bytes().get(1) == Some(&b' ') {
                scan.records.push(Record {
                    tag,
                    text: &line[2..],
                });
            } else {
                if section == 0 {
                    scan.session_rows_well_formed = false;
                }
                scan.skipped = scan.skipped.saturating_add(1);
            }
        }
    }
    // A nonempty successful inventory always reached both list separators.
    // Even a complete session row is only a prefix without them.
    if section != 2
        && matches!(scan.trailer, Some(Trailer { kind: Kind::Ok, .. }))
        && scan.records.iter().any(|r| r.tag == b'S')
    {
        return Err(Reason::BadOutput);
    }
    Ok(scan)
}

fn control_line<'a>(scan: &mut Scan<'a>, control: &'a str) -> Result<(), Reason> {
    if let Some(text) = control.strip_prefix("version\t") {
        if scan.version.replace(text).is_some() {
            return Err(Reason::BadOutput);
        }
    } else if let Some(rest) = control.strip_prefix("end\t") {
        let (status, kind) = rest.split_once('\t').ok_or(Reason::BadOutput)?;
        let status = number::<u64>(status)
            .and_then(|n| i32::try_from(n).ok())
            .ok_or(Reason::BadOutput)?;
        let kind = match kind {
            "ok" => Kind::Ok,
            "absent" => Kind::Absent,
            "noserver" => Kind::NoServer,
            "error" => Kind::Error,
            _ => return Err(Reason::BadOutput),
        };
        scan.trailer = Some(Trailer { status, kind });
    } else {
        scan.skipped = scan.skipped.saturating_add(1);
    }
    Ok(())
}

/// `tmux 3.4`, `tmux next-3.5`, `tmux 3.2a` as the token after the name.
fn version_token(text: &str) -> Option<String> {
    let token = text.strip_prefix("tmux ")?.trim();
    let shaped = !token.is_empty()
        && token.len() <= 32
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+' | b'_'));
    (shaped && TmuxVersion::parse(token).is_some()).then(|| token.to_owned())
}

/// A canonical unsigned number: digits only, no sign, no leading zero.
fn number<T: std::str::FromStr>(text: &str) -> Option<T> {
    let digits = !text.is_empty()
        && text.len() <= 20
        && text.bytes().all(|b| b.is_ascii_digit())
        && (text.len() == 1 || !text.starts_with('0'));
    if digits { text.parse().ok() } else { None }
}

/// `$3`, `@2` or `%7`: the prefix and a canonical number.
fn id_of(prefix: char, text: &str) -> Option<&str> {
    let digits = text.strip_prefix(prefix)?;
    number::<u64>(digits).map(|_| text)
}

/// A name as it is shown: no control, bidi or zero-width character, at most
/// 128 characters.
fn shown_name(text: &str) -> String {
    tauminus_cli::shown(text, MAX_NAME_CHARS)
}

/// A directory the host wrote: kept only when it is shown as it is, so no
/// control or hidden character can ride in it, and fits the path limit.
fn directory(text: &str) -> Option<String> {
    let usable =
        !text.is_empty() && text.len() <= MAX_PATH && tauminus_cli::shown(text, usize::MAX) == text;
    usable.then(|| text.to_owned())
}

struct Pane<'a> {
    id: &'a str,
    /// `#{pane_index}`: the order of the panes in their window.
    index: u32,
    pid: u32,
    dead: bool,
    current: Option<String>,
    start: Option<String>,
}

/// One membership of a window in a session: a window can be linked into
/// several sessions and at several indices of one, and each is a record.
struct Win<'a> {
    id: &'a str,
    index: u32,
    /// `#{window_panes}`: how many panes tmux says the window has.
    declared: u32,
    name: String,
    panes: Vec<Pane<'a>>,
}

struct Sess<'a> {
    id: &'a str,
    /// `#{session_windows}`: how many windows tmux says the session has.
    declared: u32,
    name: String,
    witness: u64,
    attached: u32,
    path: Option<String>,
    windows: Vec<Win<'a>>,
}

/// Broken lines (no shape, no place, contradicting another) that a scan
/// tolerates, counted in `skipped`. Past it the output is not a listing.
const MAX_SKIPPED: u32 = 1000;

fn listing(
    host: &HostRef,
    family: OsFamily,
    scan: &Scan<'_>,
    runtime: &dyn Fn(RuntimeState, bool) -> RuntimeFact,
) -> Result<ScanFacts, Reason> {
    let mut skipped = scan.skipped;
    // The server itself printed its session count and pid. An empty listing without this
    // witness, or a witness mixed with listing records, cannot establish an empty server.
    if let Some(empty) = scan.records.iter().find(|r| r.tag == b'E') {
        if scan.records.len() != 1
            || skipped != 0
            || empty
                .text
                .strip_prefix("0 ")
                .and_then(number::<u32>)
                .is_none_or(|pid| pid == 0)
        {
            return Err(Reason::BadOutput);
        }
        return Ok(ScanFacts {
            runtimes: vec![runtime(RuntimeState::Running, true)],
            sessions: Vec::new(),
            skipped,
        });
    }
    let (instance, mut sessions) = read_sessions(scan, &mut skipped);
    let Some(instance) = instance else {
        // No `S` line at all under exit 0: not an empty list.
        return Err(Reason::BadOutput);
    };
    let session_list_complete = scan.session_rows_well_formed && skipped == scan.skipped;
    attach(scan, &mut sessions, &mut skipped);
    if skipped > MAX_SKIPPED {
        return Err(Reason::BadOutput);
    }
    // Sessions by id, so the result does not depend on the order of lines.
    sessions.sort_by_key(|s| number::<u64>(&s.id[1..]).unwrap_or(u64::MAX));
    let records = sessions
        .into_iter()
        .map(|s| {
            let key = SessionKey::new(
                host.clone(),
                instance.clone(),
                RuntimeId::parse(s.id).map_err(|_| Reason::BadOutput)?,
            );
            Ok(record(key, family, s))
        })
        .collect::<Result<Vec<_>, Reason>>()?;
    Ok(ScanFacts {
        runtimes: vec![runtime(RuntimeState::Running, session_list_complete)],
        sessions: records,
        skipped,
    })
}

/// The `S` lines: one record each, all from the server instance of the first
/// valid one. A line of another instance or a repeated id is skipped.
fn read_sessions<'a>(
    scan: &Scan<'a>,
    skipped: &mut u32,
) -> (Option<RuntimeInstance>, Vec<Sess<'a>>) {
    let mut instance: Option<RuntimeInstance> = None;
    let mut sessions: Vec<Sess<'a>> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for record in scan.records.iter().filter(|r| r.tag == b'S') {
        let parts: Vec<&str> = record.text.splitn(7, ' ').collect();
        let parsed = (|| {
            let [pid, start, id, created, windows, attached, name] = parts[..] else {
                return None;
            };
            let pid = number::<u32>(pid).filter(|n| *n > 0)?;
            let start = number::<u64>(start).filter(|n| *n > 0)?;
            let created = number::<u64>(created).filter(|n| *n > 0)?;
            let attached = number::<u32>(attached)?;
            let windows = number::<u32>(windows)?;
            Some((
                RuntimeInstance::tmux(pid, start),
                id_of('$', id)?,
                (created, attached, windows),
                name,
            ))
        })();
        let Some((this, id, (witness, attached, declared), name)) = parsed else {
            *skipped = skipped.saturating_add(1);
            continue;
        };
        if instance.as_ref().is_some_and(|known| *known != this) || !seen.insert(id) {
            *skipped = skipped.saturating_add(1);
            continue;
        }
        instance = Some(this);
        let name = shown_name(name);
        sessions.push(Sess {
            id,
            declared,
            name: if name.is_empty() { id.to_owned() } else { name },
            witness,
            attached,
            path: None,
            windows: Vec::new(),
        });
    }
    (instance, sessions)
}

/// Where a pane sits: session, window and pane position in their vectors.
type Place = (usize, usize, usize);

/// The sessions, windows and panes found so far, and the lines that found no
/// place or contradicted a line before them (skipped and counted).
///
/// What tmux lets one id relate, which this follows:
///
/// | Identity | Legal multiplicity |
/// |---|---|
/// | session id | once per server |
/// | window id | in many sessions, at many indices of one session |
/// | (session, window index) | once: the membership, the key of a window |
/// | pane id | in one window, listed once per membership of it |
/// | (membership, pane index) | once |
/// | names and paths | anything, and equal across memberships |
struct Tree<'a, 'b> {
    sessions: &'b mut [Sess<'a>],
    session_at: HashMap<&'a str, usize>,
    /// A membership by session id and window index.
    window_at: HashMap<(&'a str, u32), (usize, usize)>,
    /// What a window id is called, the same in every membership.
    window_names: HashMap<&'a str, String>,
    /// A pane's process and state, the same in every membership.
    pane_facts: HashMap<&'a str, (u32, bool)>,
    /// Every membership a pane is listed under.
    pane_at: HashMap<&'a str, Vec<Place>>,
    /// A pane's start directory, the same in every membership.
    starts: HashMap<&'a str, Option<String>>,
    skipped: &'b mut u32,
}

impl<'a> Tree<'a, '_> {
    fn skip(&mut self) {
        *self.skipped = self.skipped.saturating_add(1);
    }

    /// `D <session id> <path>`. A second path for a session is skipped.
    fn path(&mut self, text: &'a str) {
        let Some((s, path)) = text
            .split_once(' ')
            .and_then(|(id, path)| Some((*self.session_at.get(id)?, path)))
        else {
            self.skip();
            return;
        };
        if self.sessions[s].path.is_some() {
            self.skip();
            return;
        }
        self.sessions[s].path = directory(path);
    }

    /// `W <session id> <window id> <index> <panes> <name>`.
    fn window(&mut self, text: &'a str) {
        let parts: Vec<&str> = text.splitn(5, ' ').collect();
        let [sid, wid, index, panes, name] = parts[..] else {
            self.skip();
            return;
        };
        let (Some(&s), Some(wid), Some(index), Some(declared)) = (
            self.session_at.get(sid),
            id_of('@', wid),
            number::<u32>(index),
            number::<u32>(panes),
        ) else {
            self.skip();
            return;
        };
        let name = shown_name(name);
        // One membership per (session, index), and one name per window id.
        if self.window_at.contains_key(&(sid, index))
            || self
                .window_names
                .get(wid)
                .is_some_and(|known| *known != name)
        {
            self.skip();
            return;
        }
        self.window_names.insert(wid, name.clone());
        self.window_at
            .insert((sid, index), (s, self.sessions[s].windows.len()));
        self.sessions[s].windows.push(Win {
            id: wid,
            index,
            declared,
            name,
            panes: Vec::new(),
        });
    }

    /// `P <session id> <window id> <window index> <pane index> <pane id>
    /// <pid> <dead> <path>`: one line per pane per membership.
    fn pane(&mut self, text: &'a str) {
        let parts: Vec<&str> = text.splitn(8, ' ').collect();
        let [sid, wid, widx, pidx, pane, pid, dead, path] = parts[..] else {
            self.skip();
            return;
        };
        let dead = match dead {
            "0" => Some(false),
            "1" => Some(true),
            _ => None,
        };
        let (Some(widx), Some(index), Some(pane), Some(pid), Some(dead)) = (
            number::<u32>(widx),
            number::<u32>(pidx),
            id_of('%', pane),
            number::<u32>(pid),
            dead,
        ) else {
            self.skip();
            return;
        };
        let Some(&(s, w)) = self.window_at.get(&(sid, widx)) else {
            self.skip();
            return;
        };
        let window = &self.sessions[s].windows[w];
        // The line must name the window the membership holds, a pane is once
        // in a membership, and a pane id keeps one process and one state.
        if window.id != wid
            || window.panes.len() >= MAX_PANES_PER_WINDOW
            || window
                .panes
                .iter()
                .any(|p| p.id == pane || p.index == index)
            || self
                .pane_facts
                .get(pane)
                .is_some_and(|known| *known != (pid, dead))
        {
            self.skip();
            return;
        }
        self.pane_facts.insert(pane, (pid, dead));
        let panes = &mut self.sessions[s].windows[w].panes;
        self.pane_at
            .entry(pane)
            .or_default()
            .push((s, w, panes.len()));
        panes.push(Pane {
            id: pane,
            index,
            pid,
            dead,
            current: directory(path),
            start: None,
        });
    }

    /// `Q <pane id> <path>`: repeated once per membership of the pane, and
    /// the repeats agree. A pane no `P` line named, or a second, different
    /// path, is skipped.
    fn start(&mut self, text: &'a str) {
        let Some((pane, path)) = text.split_once(' ') else {
            self.skip();
            return;
        };
        let path = directory(path);
        if !self.pane_at.contains_key(pane) || self.starts.get(pane).is_some_and(|k| *k != path) {
            self.skip();
            return;
        }
        self.starts.insert(pane, path);
    }

    /// Gives each pane's start directory to every membership it is in.
    fn apply_starts(&mut self) {
        for (pane, start) in &self.starts {
            for &(s, w, p) in self.pane_at.get(pane).map_or(&[][..], Vec::as_slice) {
                self.sessions[s].windows[w].panes[p].start.clone_from(start);
            }
        }
    }
}

/// Hangs the `D`, `W`, `P` and `Q` lines on their session, window and pane,
/// one kind at a time, so the order of lines changes nothing.
fn attach<'a>(scan: &Scan<'a>, sessions: &mut [Sess<'a>], skipped: &mut u32) {
    let session_at = sessions
        .iter()
        .enumerate()
        .map(|(i, s)| (s.id, i))
        .collect();
    let mut tree = Tree {
        sessions,
        session_at,
        window_at: HashMap::new(),
        window_names: HashMap::new(),
        pane_facts: HashMap::new(),
        pane_at: HashMap::new(),
        starts: HashMap::new(),
        skipped,
    };
    for tag in *b"DWPQ" {
        for record in scan.records.iter().filter(|r| r.tag == tag) {
            match tag {
                b'D' => tree.path(record.text),
                b'W' => tree.window(record.text),
                b'P' => tree.pane(record.text),
                _ => tree.start(record.text),
            }
        }
    }
    tree.apply_starts();
    // In order, so what is kept does not depend on the order of lines. More
    // windows or panes than tmux counted for a session or a window are lines
    // the script did not write: the extra ones are dropped and counted.
    for s in tree.sessions.iter_mut() {
        s.windows.sort_by_key(|w| w.index);
        let keep = usize::try_from(s.declared).unwrap_or(usize::MAX);
        drop_excess(&mut s.windows, keep, tree.skipped);
        for w in &mut s.windows {
            w.panes.sort_by_key(|p| p.index);
            let keep = usize::try_from(w.declared).unwrap_or(usize::MAX);
            drop_excess(&mut w.panes, keep, tree.skipped);
        }
    }
}

fn drop_excess<T>(list: &mut Vec<T>, keep: usize, skipped: &mut u32) {
    if list.len() > keep {
        let extra = list.len() - keep;
        list.truncate(keep);
        *skipped = skipped.saturating_add(u32::try_from(extra).unwrap_or(u32::MAX));
    }
}

fn record(key: SessionKey, family: OsFamily, s: Sess<'_>) -> SessionRecord {
    let mut panes = Vec::new();
    let windows = s
        .windows
        .iter()
        .map(|w| {
            // A window has no start directory of its own in tmux: the first
            // pane's, or the one the session started in.
            let start_dir = w
                .panes
                .iter()
                .find_map(|p| p.start.clone())
                .or_else(|| s.path.clone());
            let current_dir = w.panes.first().and_then(|p| p.current.clone());
            panes.extend(w.panes.iter().map(|p| PaneRecord {
                window: w.index,
                id: p.id.to_owned(),
                pid: p.pid,
                dead: p.dead,
                start_dir: p.start.clone().or_else(|| s.path.clone()),
                current_dir: p.current.clone(),
            }));
            Window {
                index: w.index,
                id: w.id.strip_prefix('@').and_then(|id| id.parse().ok()),
                name: if w.name.is_empty() {
                    w.index.to_string()
                } else {
                    w.name.clone()
                },
                start_dir,
                current_dir,
            }
        })
        .collect();
    SessionRecord {
        session: DiscoveredSession {
            key,
            name: s.name,
            os: family,
            home: None,
            windows,
        },
        witness: s.witness,
        attached: s.attached,
        panes,
        space: None,
        metadata_unavailable: false,
    }
}
