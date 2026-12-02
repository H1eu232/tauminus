// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde::Deserialize;
use specta::Type;
use tauminus_domain::HostId;
use tauri::{Manager as _, State};
use tokio::sync::oneshot;
use tokio::time::Instant;

use crate::hosts::Hosts;
use crate::ipc::{CommandError, ErrorCode};

const MAX_PENDING: usize = 128;
const MAX_PENDING_PER_HOST: usize = 64;
const CLAIM_WITHIN: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) enum HostOpenKind {
    Shell,
    Tmux,
}

struct Ticket {
    host: HostId,
    kind: HostOpenKind,
    deadline: Instant,
    sender: oneshot::Sender<()>,
    receiver: Option<oneshot::Receiver<()>>,
}

#[derive(Default)]
struct Table {
    last: u32,
    tickets: HashMap<u32, Ticket>,
}

#[derive(Default)]
pub(crate) struct PendingOpens(Mutex<Table>);

impl PendingOpens {
    fn lock(&self) -> MutexGuard<'_, Table> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn begin(&self, host: HostId, kind: HostOpenKind) -> Result<u32, CommandError> {
        let mut state = self.lock();
        let now = Instant::now();
        state
            .tickets
            .retain(|_, ticket| ticket.receiver.is_none() || ticket.deadline > now);
        let for_host = state
            .tickets
            .values()
            .filter(|ticket| ticket.host == host)
            .count();
        if state.tickets.len() >= MAX_PENDING || for_host >= MAX_PENDING_PER_HOST {
            return Err(CommandError::new(
                ErrorCode::LimitReached,
                "Too many SSH opens are pending",
            ));
        }
        let id = state.last.checked_add(1).ok_or_else(|| {
            CommandError::new(ErrorCode::LimitReached, "SSH open ticket IDs exhausted")
        })?;
        state.last = id;
        let (sender, receiver) = oneshot::channel();
        state.tickets.insert(
            id,
            Ticket {
                host,
                kind,
                deadline: now + CLAIM_WITHIN,
                sender,
                receiver: Some(receiver),
            },
        );
        Ok(id)
    }

    pub(crate) fn claim(
        &self,
        id: u32,
        host: &HostId,
        kind: HostOpenKind,
    ) -> Result<Opening<'_>, CommandError> {
        let mut state = self.lock();
        let ticket = state.tickets.get_mut(&id).ok_or_else(cancelled)?;
        if &ticket.host != host || ticket.kind != kind || ticket.receiver.is_none() {
            return Err(cancelled());
        }
        if ticket.deadline <= Instant::now() {
            state.tickets.remove(&id);
            return Err(cancelled());
        }
        Ok(Opening {
            tickets: self,
            id,
            cancelled: ticket.receiver.take().ok_or_else(cancelled)?,
        })
    }

    fn cancel(&self, id: u32) -> bool {
        let ticket = self.lock().tickets.remove(&id);
        ticket.is_some_and(|ticket| {
            let _ = ticket.sender.send(());
            true
        })
    }

    #[cfg(test)]
    pub(crate) fn is_claimed(&self, id: u32) -> bool {
        self.lock()
            .tickets
            .get(&id)
            .is_some_and(|ticket| ticket.receiver.is_none())
    }

    pub(crate) fn cancel_all(&self) {
        self.lock().tickets.clear();
    }
}

pub(crate) fn page_reloaded<R: tauri::Runtime>(webview: &tauri::Webview<R>) {
    webview.state::<PendingOpens>().cancel_all();
    webview
        .state::<Arc<crate::ssh::PromptBroker>>()
        .cancel_all();
    webview
        .state::<Arc<tauminus_app::TmuxSessions>>()
        .retire_all();
    let closed = webview
        .state::<Arc<tauminus_app::SessionManager>>()
        .close_all();
    if closed > 0 {
        tracing::info!(closed, "page reloaded; closed orphaned sessions");
    }
}

pub(crate) struct Opening<'a> {
    tickets: &'a PendingOpens,
    id: u32,
    cancelled: oneshot::Receiver<()>,
}

impl Opening<'_> {
    pub(crate) async fn run<T>(
        mut self,
        work: impl Future<Output = Result<T, CommandError>>,
        close: impl FnOnce(&T),
    ) -> Result<T, CommandError> {
        let result = tokio::select! {
            biased;
            _ = &mut self.cancelled => return Err(cancelled()),
            result = work => result,
        };
        // A cancellation that removed the ticket during the last poll still
        // wins, even when that poll opened a shell or tmux control.
        if self.tickets.lock().tickets.remove(&self.id).is_none() {
            if let Ok(opened) = result.as_ref() {
                close(opened);
            }
            return Err(cancelled());
        }
        result
    }
}

impl Drop for Opening<'_> {
    fn drop(&mut self) {
        self.tickets.lock().tickets.remove(&self.id);
    }
}

fn cancelled() -> CommandError {
    CommandError::new(ErrorCode::Cancelled, "SSH open cancelled")
}

pub(crate) fn parse_host(id: &str) -> Result<HostId, CommandError> {
    HostId::parse(id)
        .map_err(|error| CommandError::new(ErrorCode::InvalidArgument, error.to_string()))
}

pub(crate) async fn check_saved_host(hosts: &Hosts, host: &HostId) -> Result<(), CommandError> {
    if hosts.book()?.reading().await.host(host).is_none() {
        return Err(CommandError::new(
            ErrorCode::InvalidArgument,
            "No saved host has that ID",
        ));
    }
    Ok(())
}

#[tauri::command]
#[specta::specta]
#[expect(clippy::needless_pass_by_value, reason = "Tauri injects command state")]
pub(crate) fn host_open_begin(
    opens: State<'_, PendingOpens>,
    host_id: String,
    kind: HostOpenKind,
) -> Result<u32, CommandError> {
    opens.begin(parse_host(&host_id)?, kind)
}

#[tauri::command]
#[specta::specta]
#[expect(clippy::needless_pass_by_value, reason = "Tauri injects command state")]
pub(crate) fn host_open_cancel(opens: State<'_, PendingOpens>, attempt: u32) -> bool {
    opens.cancel(attempt)
}

#[cfg(test)]
mod tests {
    use std::future::pending;

    use super::*;

    #[test]
    fn one_host_cannot_exhaust_the_ticket_store() {
        let opens = PendingOpens::default();
        let busy = parse_host("db").unwrap();
        for _ in 0..MAX_PENDING_PER_HOST {
            opens.begin(busy.clone(), HostOpenKind::Shell).unwrap();
        }
        assert!(matches!(
            opens.begin(busy, HostOpenKind::Tmux).unwrap_err().code,
            ErrorCode::LimitReached
        ));
        assert!(
            opens
                .begin(parse_host("web").unwrap(), HostOpenKind::Shell)
                .is_ok()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn only_unclaimed_tickets_expire_and_reload_cancels_the_rest() {
        let opens = PendingOpens::default();
        let host = parse_host("db").unwrap();
        let unclaimed = opens.begin(host.clone(), HostOpenKind::Shell).unwrap();
        let active = opens.begin(host.clone(), HostOpenKind::Shell).unwrap();
        let opening = opens.claim(active, &host, HostOpenKind::Shell).unwrap();
        assert!(opens.claim(active, &host, HostOpenKind::Shell).is_err());
        tokio::time::advance(CLAIM_WITHIN).await;
        assert!(opens.claim(unclaimed, &host, HostOpenKind::Shell).is_err());
        assert!(opens.lock().tickets.contains_key(&active));
        opens.cancel_all();
        let result = opening.run(pending::<Result<(), _>>(), |()| {}).await;
        assert!(matches!(result.unwrap_err().code, ErrorCode::Cancelled));
    }

    #[tokio::test]
    async fn cancelling_during_the_final_poll_closes_its_late_result() {
        let opens = PendingOpens::default();
        let host = parse_host("db").unwrap();
        let id = opens.begin(host.clone(), HostOpenKind::Shell).unwrap();
        let opening = opens.claim(id, &host, HostOpenKind::Shell).unwrap();
        let mut closed = None;
        let result = opening
            .run(
                async {
                    assert!(opens.cancel(id));
                    Ok(42)
                },
                |id| closed = Some(*id),
            )
            .await;
        assert!(matches!(result.unwrap_err().code, ErrorCode::Cancelled));
        assert_eq!(closed, Some(42));
    }
}
