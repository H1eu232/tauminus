// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! A host's discovered sessions in the inventory table of `state.db`, under
//! the key `sessions:<host>` (ADR 0042, ADR 0044), beside the preflight row.
//!
//! The reader refuses what the writer would never write, and the writer runs
//! the reader on its own output before it stores it ([`SessionStore::put`]):
//! a row this build cannot read back is never written. Every list and string
//! has a limit that the scan's own parser keeps, so a limit hit here means
//! the caller broke its contract, not that a host sent a long name.

use std::collections::HashSet;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tauminus_app::inventory::{
    Failure, HostSessions, MAX_LINES, MAX_NAME_CHARS, PaneRecord, Reason, RuntimeFact,
    RuntimeState, SessionRecord, SessionStore,
};
use tauminus_app::ports::BoxFuture;
use tauminus_app::state::{InventoryCacheRecord, SESSION_ROWS, StateError, StateStore};
use tauminus_domain::{
    DiscoveredSession, HostPath, HostRef, MAX_PATH, OsFamily, RuntimeId, RuntimeInstance,
    RuntimeKind, SessionKey, Window,
};

const VERSION: u32 = 1;
const MAX_RUNTIMES: usize = 8;
const MAX_VERSION: usize = 32;
const MAX_BINDING: usize = 128;
const MAX_PANE_ID: usize = 32;

pub struct StateSessions {
    state: Arc<dyn StateStore>,
}

impl StateSessions {
    pub fn new(state: Arc<dyn StateStore>) -> Self {
        Self { state }
    }
}

fn key(host: &HostRef) -> String {
    match host {
        HostRef::Local => format!("{SESSION_ROWS}local"),
        HostRef::Saved(id) => format!("{SESSION_ROWS}ssh:{}", id.as_str()),
    }
}

#[derive(Serialize, Deserialize)]
struct Document {
    version: u32,
    binding: Option<String>,
    scanned_ms: Option<i64>,
    runtimes: Vec<Runtime>,
    sessions: Vec<Session>,
    skipped: u32,
    failure: Option<Fail>,
}

#[derive(Serialize, Deserialize)]
struct Runtime {
    kind: String,
    state: String,
    version: Option<String>,
    /// When this runtime was last read. Absent in rows written before it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    observed_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session_list_complete: Option<bool>,
}

#[derive(Serialize, Deserialize)]
struct Session {
    instance: String,
    id: String,
    name: String,
    os: String,
    witness: u64,
    attached: u32,
    windows: Vec<Win>,
    panes: Vec<Pane>,
    /// The Herdr space of a Herdr terminal. Absent in rows written before it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    space: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    metadata_unavailable: bool,
}

#[derive(Serialize, Deserialize)]
struct Win {
    index: u32,
    #[serde(default)]
    id: Option<u32>,
    name: String,
    start_dir: Option<String>,
    current_dir: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Pane {
    window: u32,
    id: String,
    pid: u32,
    dead: bool,
    start_dir: Option<String>,
    current_dir: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Fail {
    code: String,
    at_ms: i64,
}

fn invalid(why: &'static str) -> StateError {
    StateError::Invalid {
        what: "session inventory",
        why,
    }
}

fn corrupt() -> StateError {
    StateError::Corrupt("invalid or newer session inventory".to_owned())
}

fn kind_code(kind: RuntimeKind) -> &'static str {
    match kind {
        RuntimeKind::Tmux => "tmux",
        RuntimeKind::Herdr => "herdr",
        RuntimeKind::Plain => "plain",
    }
}

fn os_code(os: OsFamily) -> &'static str {
    match os {
        OsFamily::Posix => "posix",
        OsFamily::Windows => "windows",
    }
}

fn encode(sessions: &HostSessions) -> Result<String, StateError> {
    let document = Document {
        version: VERSION,
        binding: sessions.binding.clone(),
        scanned_ms: sessions.scanned_ms,
        runtimes: sessions
            .runtimes
            .iter()
            .map(|r| Runtime {
                kind: kind_code(r.kind).to_owned(),
                state: r.state.code().to_owned(),
                version: r.version.clone(),
                observed_ms: r.observed_ms,
                session_list_complete: r.session_list_complete,
            })
            .collect(),
        sessions: sessions.sessions.iter().map(session).collect(),
        skipped: sessions.skipped,
        failure: sessions.failure.map(|f| Fail {
            code: f.reason.code().to_owned(),
            at_ms: f.at_ms,
        }),
    };
    serde_json::to_string(&document).map_err(|_| invalid("it cannot be written"))
}

fn session(record: &SessionRecord) -> Session {
    Session {
        instance: record.session.key.instance.as_str().to_owned(),
        id: record.session.key.runtime_id.as_str().to_owned(),
        name: record.session.name.clone(),
        os: os_code(record.session.os).to_owned(),
        witness: record.witness,
        attached: record.attached,
        windows: record
            .session
            .windows
            .iter()
            .map(|w| Win {
                index: w.index,
                id: w.id,
                name: w.name.clone(),
                start_dir: w.start_dir.clone(),
                current_dir: w.current_dir.clone(),
            })
            .collect(),
        panes: record
            .panes
            .iter()
            .map(|p| Pane {
                window: p.window,
                id: p.id.clone(),
                pid: p.pid,
                dead: p.dead,
                start_dir: p.start_dir.clone(),
                current_dir: p.current_dir.clone(),
            })
            .collect(),
        space: record.space.clone(),
        metadata_unavailable: record.metadata_unavailable,
    }
}

/// Text with no control character and at most `max` characters.
fn plain(text: &str, max: usize) -> bool {
    text.chars().count() <= max && !text.chars().any(char::is_control)
}

fn dir(value: Option<&str>) -> bool {
    value.is_none_or(|d| !d.is_empty() && d.len() <= MAX_PATH && plain(d, MAX_PATH))
}

fn decode(host: &HostRef, payload: &str) -> Result<HostSessions, StateError> {
    let document: Document = serde_json::from_str(payload).map_err(|_| corrupt())?;
    if document.version != VERSION
        || document.runtimes.len() > MAX_RUNTIMES
        || document.sessions.len() > MAX_LINES
        || document
            .binding
            .as_deref()
            .is_some_and(|b| !plain(b, MAX_BINDING))
    {
        return Err(corrupt());
    }
    let mut runtimes = Vec::new();
    for r in document.runtimes {
        let kind = match r.kind.as_str() {
            "tmux" => RuntimeKind::Tmux,
            "herdr" => RuntimeKind::Herdr,
            _ => return Err(corrupt()),
        };
        let state = RuntimeState::from_code(&r.state).ok_or_else(corrupt)?;
        if r.version
            .as_deref()
            .is_some_and(|v| v.is_empty() || !plain(v, MAX_VERSION))
        {
            return Err(corrupt());
        }
        runtimes.push(RuntimeFact {
            kind,
            state,
            version: r.version,
            observed_ms: r.observed_ms,
            session_list_complete: r.session_list_complete,
        });
    }
    let mut seen = HashSet::new();
    let mut sessions = Vec::new();
    for s in document.sessions {
        let record = record(host, s)?;
        if !seen.insert(record.session.key.clone()) {
            return Err(corrupt());
        }
        sessions.push(record);
    }
    let failure = match document.failure {
        Some(f) => Some(Failure {
            reason: Reason::from_code(&f.code).ok_or_else(corrupt)?,
            at_ms: f.at_ms,
        }),
        None => None,
    };
    Ok(HostSessions {
        binding: document.binding,
        scanned_ms: document.scanned_ms,
        runtimes,
        sessions,
        skipped: document.skipped,
        failure,
    })
}

fn record(host: &HostRef, s: Session) -> Result<SessionRecord, StateError> {
    let os = match s.os.as_str() {
        "posix" => OsFamily::Posix,
        "windows" => OsFamily::Windows,
        _ => return Err(corrupt()),
    };
    let instance = RuntimeInstance::parse(&s.instance).map_err(|_| corrupt())?;
    let runtime_id = RuntimeId::parse(&s.id).map_err(|_| corrupt())?;
    if !plain(&s.name, MAX_NAME_CHARS)
        || s.space
            .as_deref()
            .is_some_and(|space| space.is_empty() || !plain(space, MAX_NAME_CHARS))
        || s.windows.len() > MAX_LINES
        || s.panes.len() > MAX_LINES
        || s.windows.iter().any(|w| {
            !plain(&w.name, MAX_NAME_CHARS)
                || !dir(w.start_dir.as_deref())
                || !dir(w.current_dir.as_deref())
        })
        || s.panes.iter().any(|p| {
            p.id.is_empty()
                || p.id.chars().any(char::is_whitespace)
                || !plain(&p.id, MAX_PANE_ID)
                || !dir(p.start_dir.as_deref())
                || !dir(p.current_dir.as_deref())
        })
    {
        return Err(corrupt());
    }
    Ok(SessionRecord {
        session: DiscoveredSession {
            key: SessionKey::new(host.clone(), instance, runtime_id),
            name: s.name,
            os,
            home: None::<HostPath>,
            windows: s
                .windows
                .into_iter()
                .map(|w| Window {
                    index: w.index,
                    id: w.id,
                    name: w.name,
                    start_dir: w.start_dir,
                    current_dir: w.current_dir,
                })
                .collect(),
        },
        witness: s.witness,
        attached: s.attached,
        panes: s
            .panes
            .into_iter()
            .map(|p| PaneRecord {
                window: p.window,
                id: p.id,
                pid: p.pid,
                dead: p.dead,
                start_dir: p.start_dir,
                current_dir: p.current_dir,
            })
            .collect(),
        space: s.space,
        metadata_unavailable: s.metadata_unavailable,
    })
}

impl SessionStore for StateSessions {
    fn get<'a>(&'a self, host: &'a HostRef) -> BoxFuture<'a, Result<HostSessions, StateError>> {
        Box::pin(async move {
            match self.state.inventory(key(host)).await? {
                Some(row) => decode(host, &row.payload),
                None => Ok(HostSessions::default()),
            }
        })
    }

    fn put<'a>(
        &'a self,
        host: &'a HostRef,
        sessions: &'a HostSessions,
        at_ms: i64,
    ) -> BoxFuture<'a, Result<(), StateError>> {
        Box::pin(async move {
            let payload = encode(sessions)?;
            // The app never writes a row its own reader cannot read back, nor
            // one that reads back as something else.
            if decode(host, &payload).map_err(|_| invalid("it would not read back"))? != *sessions {
                return Err(invalid("it would not read back as written"));
            }
            self.state
                .put_inventory(
                    key(host),
                    InventoryCacheRecord {
                        payload,
                        fetched_ms: at_ms,
                    },
                )
                .await
        })
    }
}

impl std::fmt::Debug for StateSessions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StateSessions").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests;
