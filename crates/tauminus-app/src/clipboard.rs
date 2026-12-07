// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Clipboard policy gate for OSC 52 reads and writes (spec 8-R5).
//!
//! Decisions are made here in the backend, never in the view:
//! - Default policy is deny for both read and write.
//! - Per-host allow decisions are stored in [`SettingsBook`] (`terminal.clipboard`).
//! - Per-session allow decisions live in memory only for the lifetime of that session.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tauminus_domain::clipboard::{
    CLIPBOARD_SETTING_ID, ClipboardAccess, ClipboardPolicy, MAX_OSC52_PAYLOAD, Osc52Error,
    decode_osc52_payload, encode_osc52_payload,
};
use tauminus_domain::settings::{Scope, Value};
use tauminus_domain::{HostId, SessionId};
use thiserror::Error;

use crate::session::{SessionError, SessionManager};
use crate::settings::{SettingEntry, SettingsBook, SettingsBookError};

/// Outcome of an OSC 52 write policy check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteDecision {
    /// Allowed; contains the decoded UTF-8 text to place on the system clipboard.
    Allowed(String),
    /// Refused by policy; the system clipboard must remain untouched.
    Denied { host_id: Option<HostId> },
}

/// Outcome of an OSC 52 read policy check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadDecision {
    Allowed,
    Denied { host_id: Option<HostId> },
}

#[derive(Debug, Error)]
pub enum ClipboardGateError {
    #[error(transparent)]
    Session(#[from] SessionError),
    #[error(transparent)]
    Osc52(#[from] Osc52Error),
    #[error(transparent)]
    Settings(#[from] SettingsBookError),
    #[error("settings are unavailable")]
    SettingsUnavailable,
    #[error("this session has no saved host to store a policy for")]
    NoSavedHost,
}

/// Enforces per-host (persisted) and per-session (in-memory) OSC 52 clipboard policy.
pub struct ClipboardGate {
    sessions: Arc<SessionManager>,
    settings: Option<Arc<SettingsBook>>,
    /// Per-session grants kept in memory only, keyed by process-unique `SessionId`.
    grants: Mutex<HashMap<SessionId, ClipboardPolicy>>,
}

impl std::fmt::Debug for ClipboardGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = self
            .grants
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len();
        f.debug_struct("ClipboardGate")
            .field("has_settings", &self.settings.is_some())
            .field("session_grants", &count)
            .finish_non_exhaustive()
    }
}

impl ClipboardGate {
    #[must_use]
    pub fn new(sessions: Arc<SessionManager>, settings: Option<Arc<SettingsBook>>) -> Self {
        Self {
            sessions,
            settings,
            grants: Mutex::new(HashMap::new()),
        }
    }

    /// Evaluates the effective policy for `session_id` by merging the persisted
    /// host setting with any in-memory grant for this session.
    fn effective_policy(
        &self,
        session_id: SessionId,
    ) -> Result<(ClipboardPolicy, Option<HostId>), ClipboardGateError> {
        let meta = self.sessions.meta(session_id)?;
        let host_id = meta.host.map(|h| h.id);
        let host_policy = self.host_policy(host_id.as_ref());
        let session_policy = self
            .grants
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&session_id)
            .copied()
            .unwrap_or(ClipboardPolicy::Deny);
        Ok((ClipboardPolicy::merge(host_policy, session_policy), host_id))
    }

    fn host_policy(&self, host_id: Option<&HostId>) -> ClipboardPolicy {
        let Some(book) = &self.settings else {
            return ClipboardPolicy::Deny;
        };
        match book.get(CLIPBOARD_SETTING_ID, host_id) {
            Ok((Value::Text(text), _)) => ClipboardPolicy::parse(&text),
            _ => ClipboardPolicy::Deny,
        }
    }

    /// Checks whether `session_id` may write `payload` (base64, capped at 1 MiB
    /// before decode) to the system clipboard.
    ///
    /// # Errors
    /// [`ClipboardGateError::Osc52`] when `payload` exceeds 1 MiB or is invalid
    /// base64/UTF-8; [`ClipboardGateError::Session`] when `session_id` is unknown.
    pub fn check_write(
        &self,
        session_id: SessionId,
        payload: &str,
    ) -> Result<WriteDecision, ClipboardGateError> {
        if payload.len() > MAX_OSC52_PAYLOAD {
            return Err(ClipboardGateError::Osc52(Osc52Error::PayloadTooLarge));
        }
        let (policy, host_id) = self.effective_policy(session_id)?;
        if !policy.allows_write() {
            return Ok(WriteDecision::Denied { host_id });
        }
        let decoded = decode_osc52_payload(payload)?;
        Ok(WriteDecision::Allowed(decoded))
    }

    /// Checks whether `session_id` may read the system clipboard over OSC 52.
    ///
    /// # Errors
    /// [`ClipboardGateError::Session`] when `session_id` is unknown.
    pub fn check_read(&self, session_id: SessionId) -> Result<ReadDecision, ClipboardGateError> {
        let (policy, host_id) = self.effective_policy(session_id)?;
        if policy.allows_read() {
            Ok(ReadDecision::Allowed)
        } else {
            Ok(ReadDecision::Denied { host_id })
        }
    }

    /// Encodes clipboard text for an allowed OSC 52 read, enforcing the 1 MiB cap.
    ///
    /// # Errors
    /// [`ClipboardGateError::Osc52`] when the encoded reply would exceed 1 MiB.
    pub fn encode_read(text: &str) -> Result<String, ClipboardGateError> {
        encode_osc52_payload(text).map_err(ClipboardGateError::Osc52)
    }

    /// Grants `access` for `session_id` in memory only. Other sessions on the
    /// same host remain unaffected.
    ///
    /// # Errors
    /// [`ClipboardGateError::Session`] when `session_id` is not an open session.
    pub fn allow_session(
        &self,
        session_id: SessionId,
        access: ClipboardAccess,
    ) -> Result<(), ClipboardGateError> {
        let _ = self.sessions.meta(session_id)?;
        let mut grants = self
            .grants
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = grants.entry(session_id).or_insert(ClipboardPolicy::Deny);
        *entry = entry.grant(access);
        if grants.len() > 256 {
            grants.retain(|id, _| self.sessions.meta(*id).is_ok());
        }
        Ok(())
    }

    /// Persists `access` for `session_id`'s saved host in settings and returns
    /// that host's id along with its updated settings entries.
    ///
    /// # Errors
    /// [`ClipboardGateError::Session`] for an unknown session,
    /// [`ClipboardGateError::NoSavedHost`] for a session without a saved host,
    /// [`ClipboardGateError::SettingsUnavailable`] when settings could not be opened,
    /// or [`ClipboardGateError::Settings`] when saving fails.
    pub async fn allow_host(
        &self,
        session_id: SessionId,
        access: ClipboardAccess,
    ) -> Result<(HostId, Vec<SettingEntry>), ClipboardGateError> {
        let meta = self.sessions.meta(session_id)?;
        let host_id = meta
            .host
            .map(|h| h.id)
            .ok_or(ClipboardGateError::NoSavedHost)?;
        let book = self
            .settings
            .as_deref()
            .ok_or(ClipboardGateError::SettingsUnavailable)?;
        let current = self.host_policy(Some(&host_id));
        let next = current.grant(access);
        book.write(
            &Scope::Host(host_id.clone()),
            CLIPBOARD_SETTING_ID,
            Value::Text(next.as_str().to_owned()),
        )
        .await?;
        let entries = book.entries(Some(&host_id));
        Ok((host_id, entries))
    }

    /// Drops any in-memory grant for a closed session.
    pub fn forget_session(&self, session_id: SessionId) {
        self.grants
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&session_id);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tauminus_domain::clipboard::{ClipboardAccess, MAX_OSC52_PAYLOAD, encode_osc52_payload};
    use tauminus_domain::settings::{Registry, Value, ValueSource};
    use tauminus_domain::{
        Endpoint, HostId, HostName, SavedHost, SessionKind, SessionMeta, UserName,
    };
    use tokio::sync::mpsc;

    use super::*;
    use crate::ports::{OutputSink, SinkClosed, TerminalEvent, TerminalStream, Terminator};
    use crate::session::SessionConfig;
    use crate::settings::MemorySettingsStore;
    use crate::state::MemoryStateStore;

    struct Quiet;

    impl OutputSink for Quiet {
        fn send_output(&self, _batch: Vec<u8>) -> Result<(), SinkClosed> {
            Ok(())
        }

        fn send_exit(&self, _code: Option<u32>) {}
    }

    struct Nothing;

    impl Terminator for Nothing {
        fn terminate(&self) {}
    }

    async fn make_gate() -> (Arc<SessionManager>, Arc<SettingsBook>, ClipboardGate) {
        let sessions = Arc::new(SessionManager::new(SessionConfig::default()));
        let settings = Arc::new(
            SettingsBook::open(
                Registry::builtin(),
                Arc::new(MemorySettingsStore::default()),
                Arc::new(MemoryStateStore::default()),
            )
            .await
            .unwrap(),
        );
        let gate = ClipboardGate::new(Arc::clone(&sessions), Some(Arc::clone(&settings)));
        (sessions, settings, gate)
    }

    fn open_session(
        sessions: &SessionManager,
        host: Option<HostId>,
    ) -> (SessionId, mpsc::Sender<TerminalEvent>) {
        let (events_tx, events) = mpsc::channel(4);
        let (input, _input_rx) = mpsc::channel(4);
        let meta = SessionMeta {
            kind: if host.is_some() {
                SessionKind::Ssh
            } else {
                SessionKind::Local
            },
            host: host.map(|id| SavedHost {
                id,
                identity: None,
                login: Endpoint::new(
                    UserName::parse("alice").unwrap(),
                    HostName::parse("example.com").unwrap(),
                    22,
                )
                .unwrap(),
            }),
            transfers: false,
            agent: false,
            tmux_client: false,
            software_flow: false,
        };
        let id = sessions.attach(
            sessions.reserve().unwrap(),
            TerminalStream {
                input,
                events,
                terminator: Box::new(Nothing),
            },
            Quiet,
            meta,
        );
        (id, events_tx)
    }

    #[tokio::test]
    async fn default_policy_denies_write_and_read() {
        let (sessions, _settings, gate) = make_gate().await;
        let host = HostId::parse("host-a").unwrap();
        let (session, _tx) = open_session(&sessions, Some(host.clone()));
        let payload = encode_osc52_payload("secret").unwrap();

        assert_eq!(
            gate.check_write(session, &payload).unwrap(),
            WriteDecision::Denied {
                host_id: Some(host.clone()),
            }
        );
        assert_eq!(
            gate.check_read(session).unwrap(),
            ReadDecision::Denied {
                host_id: Some(host),
            }
        );
    }

    #[tokio::test]
    async fn allowing_one_session_does_not_allow_another_on_same_host_and_is_memory_only() {
        let (sessions, settings, gate) = make_gate().await;
        let host = HostId::parse("host-a").unwrap();
        let (s1, _tx1) = open_session(&sessions, Some(host.clone()));
        let (s2, _tx2) = open_session(&sessions, Some(host.clone()));
        let payload = encode_osc52_payload("hello").unwrap();

        gate.allow_session(s1, ClipboardAccess::Write).unwrap();

        assert_eq!(
            gate.check_write(s1, &payload).unwrap(),
            WriteDecision::Allowed("hello".to_owned())
        );
        // Read is still denied for s1.
        assert_eq!(
            gate.check_read(s1).unwrap(),
            ReadDecision::Denied {
                host_id: Some(host.clone()),
            }
        );
        // Another session on the same host is still denied.
        assert_eq!(
            gate.check_write(s2, &payload).unwrap(),
            WriteDecision::Denied {
                host_id: Some(host.clone()),
            }
        );
        // Settings store still holds default deny (in-memory only).
        assert_eq!(
            settings.get(CLIPBOARD_SETTING_ID, Some(&host)).unwrap(),
            (Value::Text("deny".into()), ValueSource::Default)
        );
        // Forgetting the session removes its in-memory grant.
        gate.forget_session(s1);
        assert_eq!(
            gate.check_write(s1, &payload).unwrap(),
            WriteDecision::Denied {
                host_id: Some(host),
            }
        );
    }

    #[tokio::test]
    async fn allowing_host_persists_in_settings_for_that_host_only() {
        let (sessions, settings, gate) = make_gate().await;
        let host_a = HostId::parse("host-a").unwrap();
        let host_b = HostId::parse("host-b").unwrap();
        let (s_a1, _tx1) = open_session(&sessions, Some(host_a.clone()));
        let (s_a2, _tx2) = open_session(&sessions, Some(host_a.clone()));
        let (s_b, _tx3) = open_session(&sessions, Some(host_b.clone()));
        let payload = encode_osc52_payload("copied").unwrap();

        let (saved_host, _entries) = gate.allow_host(s_a1, ClipboardAccess::Write).await.unwrap();
        assert_eq!(saved_host, host_a);

        // Persisted in settings under Host scope.
        assert_eq!(
            settings.get(CLIPBOARD_SETTING_ID, Some(&host_a)).unwrap(),
            (Value::Text("write".into()), ValueSource::Host)
        );
        // Another session on the same host is now allowed to write, still denied read.
        assert_eq!(
            gate.check_write(s_a2, &payload).unwrap(),
            WriteDecision::Allowed("copied".to_owned())
        );
        assert_eq!(
            gate.check_read(s_a2).unwrap(),
            ReadDecision::Denied {
                host_id: Some(host_a),
            }
        );
        // A different host remains denied.
        assert_eq!(
            gate.check_write(s_b, &payload).unwrap(),
            WriteDecision::Denied {
                host_id: Some(host_b),
            }
        );
    }

    #[tokio::test]
    async fn payload_over_one_mib_is_rejected_before_decode() {
        let (sessions, _settings, gate) = make_gate().await;
        let (session, _tx) = open_session(&sessions, None);
        let huge = "A".repeat(MAX_OSC52_PAYLOAD + 1);
        assert!(matches!(
            gate.check_write(session, &huge),
            Err(ClipboardGateError::Osc52(Osc52Error::PayloadTooLarge))
        ));
    }
}
