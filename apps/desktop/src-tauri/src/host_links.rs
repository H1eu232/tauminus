// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

use serde::Serialize;
use specta::Type;
use tauminus_app::host_links::{
    HostLinks, IncompleteState, LinkFailure, LinkSource, LinkStatus, TmuxSessionScan,
};
use tauminus_app::ports::{BoxFuture, SshConnection};
use tauminus_app::vault::{Vault, VaultError};
use tauminus_app::{Connections, HostBook, Login, LoginError, SshHosts};
use tauminus_domain::reconnect::Failure;
use tauminus_domain::{HostId, Inventory, Protocol, UserName};
use tauri::{Manager, State, ipc::Channel};

use crate::hosts::Hosts;
use crate::ipc::{CommandError, ErrorCode};
use crate::{ssh, sync};

#[derive(Default)]
pub(crate) struct SavedLinks {
    links: Option<HostLinks>,
    streams: Mutex<StatusStreams>,
    away_since: Mutex<Option<std::time::Instant>>,
}

const MAX_STATUS_STREAMS_PER_HOST: usize = 16;

#[derive(Default)]
struct StatusStreams {
    generation: u64,
    next_id: u32,
    tasks: HashMap<HostId, HashMap<u32, StatusStream>>,
}

struct StatusStream {
    task: tauri::async_runtime::JoinHandle<()>,
    channel: Channel<LinkView>,
}

impl SavedLinks {
    fn links(&self) -> Result<&HostLinks, CommandError> {
        self.links
            .as_ref()
            .ok_or_else(|| CommandError::new(ErrorCode::NotAllowed, "Saved hosts are unavailable"))
    }

    pub(crate) fn wake(&self) {
        if let Some(links) = &self.links {
            links.wake();
        }
    }

    pub(crate) fn focus(&self, focused: bool) {
        let mut away = self
            .away_since
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !focused {
            *away = Some(std::time::Instant::now());
        } else if away
            .take()
            .is_some_and(|when| when.elapsed().as_secs() >= 15)
        {
            self.wake();
        }
    }
    pub(crate) fn clear_streams(&self) {
        let mut streams = self.streams.lock().unwrap_or_else(PoisonError::into_inner);
        streams.generation = streams.generation.wrapping_add(1);
        for (_, tasks) in streams.tasks.drain() {
            for (_, stream) in tasks {
                stream.task.abort();
            }
        }
    }

    fn retire_removed(&self, before: &Inventory, current: &Inventory) {
        for host in before
            .hosts()
            .filter(|host| current.host(&host.id).is_none())
        {
            if let Some(links) = &self.links {
                links.remove(&host.id);
            }
            let removed = self
                .streams
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .tasks
                .remove(&host.id);
            if let Some(tasks) = removed {
                for (_, stream) in tasks {
                    stream.task.abort();
                    let _ = stream.channel.send(LinkView::Removed);
                }
            }
        }
    }
}

struct SavedSource {
    hosts: Arc<HostBook>,
    vault: Arc<Vault>,
    gate: sync::Gate,
    user: Option<UserName>,
    access: Option<Arc<SshHosts>>,
}

impl SavedSource {
    async fn checked_login(&self, host: &HostId) -> Result<Login, LinkFailure> {
        {
            let inventory = self.hosts.reading().await;
            check_ssh(&inventory, host).map_err(|error| LinkFailure {
                kind: Failure::UnsupportedPlatform,
                reason: error.message,
            })?;
        }
        let user = self.user.as_ref().ok_or_else(|| LinkFailure {
            kind: Failure::MissingPermission,
            reason: "The local SSH user name is unavailable".into(),
        })?;
        let login = Login::resolve_transport(&self.hosts, &self.vault, host, user)
            .await
            .map_err(|error| match error {
                LoginError::Vault(VaultError::Locked) => LinkFailure {
                    kind: Failure::SignInRequired,
                    reason: "Sign-in needs you".into(),
                },
                error => LinkFailure {
                    kind: Failure::MissingPermission,
                    reason: error.to_string(),
                },
            })?;
        let revisions = self.gate.sign_in_changes(host, login.identity.as_ref());
        let login = login.with_sign_in_sources(revisions);
        self.gate
            .check(&Hosts::Ready(Arc::clone(&self.hosts)), host)
            .await
            .map_err(|error| LinkFailure {
                kind: Failure::MissingPermission,
                reason: error.message,
            })?;
        Ok(login)
    }
}

impl LinkSource for SavedSource {
    fn revisions(&self, host: &HostId) -> tokio::sync::watch::Receiver<u64> {
        self.user.as_ref().map_or_else(
            || self.hosts.changes(),
            |user| self.hosts.transport_changes(host, user),
        )
    }

    fn login<'a>(&'a self, host: &'a HostId) -> BoxFuture<'a, Result<Login, LinkFailure>> {
        Box::pin(self.checked_login(host))
    }

    fn refresh<'a>(
        &'a self,
        host: &'a HostId,
        connection: &'a Arc<dyn SshConnection>,
    ) -> BoxFuture<'a, Result<(), IncompleteState>> {
        Box::pin(async move {
            let Some(access) = &self.access else {
                return Err("Remote session scanning is unavailable".to_owned().into());
            };
            let identity = self
                .hosts
                .identity(host)
                .await
                .map_err(|error| error.to_string())?;
            let revisions = self.gate.sign_in_changes(host, identity.as_ref());
            let current = || {
                revisions.iter().all(|revision| {
                    let value = revision.borrow();
                    value.is_multiple_of(2) && matches!(revision.has_changed(), Ok(false))
                })
            };
            self.gate
                .check_in(&self.hosts, host)
                .await
                .map_err(|error| error.message)?;
            if !current() {
                return Err("Saved host authorization changed during refresh"
                    .to_owned()
                    .into());
            }
            let tmux = access
                .scan_tmux(host, connection)
                .await
                .map_err(|error| format!("Could not read tmux session state: {error}"))?;
            self.gate
                .check_in(&self.hosts, host)
                .await
                .map_err(|error| error.message)?;
            if !current() {
                return Err("Saved host authorization changed during refresh"
                    .to_owned()
                    .into());
            }
            let tmux_status = match &tmux {
                TmuxSessionScan::NotInstalled => {
                    "Tmux is not installed or is unavailable on PATH".to_owned()
                }
                TmuxSessionScan::NotRunning => "No default tmux server is running".to_owned(),
                TmuxSessionScan::Sessions(sessions) => format!(
                    "Read the default tmux server's session identities ({})",
                    sessions.len()
                ),
            };
            Err(IncompleteState {
                reason: format!(
                    "{tmux_status}. Herdr sessions and the agent journal position are unavailable."
                ),
                tmux: Some(Arc::new(tmux)),
            })
        })
    }
}

pub(crate) fn manage<R: tauri::Runtime>(
    app: &tauri::App<R>,
    connections: Arc<Connections>,
    vault: Arc<Vault>,
    access: Option<Arc<SshHosts>>,
) {
    app.manage(Arc::clone(&connections));
    let hosts = app.state::<Hosts>();
    let links = match &*hosts {
        Hosts::Ready(hosts) => {
            let source = SavedSource {
                hosts: Arc::clone(hosts),
                vault,
                access,
                gate: app.state::<sync::Gate>().inner().clone(),
                user: ssh::local_user()
                    .ok()
                    .and_then(|user| UserName::parse(&user).ok()),
            };
            Some(HostLinks::new(connections, Arc::new(source)))
        }
        Hosts::Unavailable(_) => None,
    };
    let saved = Arc::new(SavedLinks {
        links,
        ..SavedLinks::default()
    });
    if let Hosts::Ready(book) = &*hosts {
        let weak = Arc::downgrade(&saved);
        assert!(
            book.observe_publications(move |before, inventory| {
                if let Some(saved) = weak.upgrade() {
                    saved.retire_removed(before, inventory);
                }
            }),
            "host link observer already installed"
        );
    }
    app.manage(saved);
}

fn check_ssh(inventory: &Inventory, id: &HostId) -> Result<(), CommandError> {
    let host = inventory
        .host(id)
        .ok_or_else(|| CommandError::new(ErrorCode::NotFound, "No saved host has that ID"))?;
    if host.protocol == Protocol::Ssh {
        Ok(())
    } else {
        Err(CommandError::new(
            ErrorCode::NotAllowed,
            "This host uses a different connection protocol",
        ))
    }
}

async fn with_ssh_host<T>(
    hosts: &Hosts,
    value: &str,
    register: impl FnOnce(HostId) -> Result<T, CommandError>,
) -> Result<T, CommandError> {
    let id = HostId::parse(value)
        .map_err(|error| CommandError::new(ErrorCode::InvalidArgument, error.to_string()))?;
    let inventory = hosts.book()?.reading().await;
    check_ssh(&inventory, &id)?;
    register(id)
}

pub(crate) async fn start_after_open(
    hosts: &Hosts,
    links: &SavedLinks,
    id: &HostId,
) -> Option<impl Future<Output = bool> + use<>> {
    with_ssh_host(hosts, id.as_str(), |id| Ok(links.links()?.start(&id)))
        .await
        .ok()
}

async fn control_link<F: Future<Output = bool>>(
    hosts: &Hosts,
    links: &SavedLinks,
    id: &str,
    control: impl FnOnce(&HostLinks, &HostId) -> F,
) -> Result<(), CommandError> {
    let command = with_ssh_host(hosts, id, |id| Ok(control(links.links()?, &id))).await?;
    if command.await {
        Ok(())
    } else {
        Err(CommandError::new(
            ErrorCode::Cancelled,
            "The saved host link retired",
        ))
    }
}

#[derive(Debug, Clone, Serialize, Type)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum LinkView {
    Idle,
    Connecting,
    Syncing,
    Connected,
    StateUnavailable {
        reason: String,
    },
    Reconnecting {
        attempt: u32,
        retry_at_ms: f64,
    },
    NeedsAttention {
        reason: String,
        retry_at_ms: Option<f64>,
    },
    Unreachable {
        since_ms: f64,
        reason: String,
    },
    Disabled,
    Removed,
}

#[expect(
    clippy::cast_precision_loss,
    reason = "absolute dates in milliseconds fit a JavaScript number"
)]
fn milliseconds(value: u64) -> f64 {
    value as f64
}

impl From<LinkStatus> for LinkView {
    fn from(status: LinkStatus) -> Self {
        match status {
            LinkStatus::Idle => Self::Idle,
            LinkStatus::Connecting => Self::Connecting,
            LinkStatus::Syncing => Self::Syncing,
            LinkStatus::Connected => Self::Connected,
            LinkStatus::StateUnavailable(state) => Self::StateUnavailable {
                reason: state.reason,
            },
            LinkStatus::Reconnecting {
                attempt,
                retry_at_ms,
            } => Self::Reconnecting {
                attempt,
                retry_at_ms: milliseconds(retry_at_ms),
            },
            LinkStatus::NeedsAttention {
                reason,
                retry_at_ms,
            } => Self::NeedsAttention {
                reason,
                retry_at_ms: retry_at_ms.map(milliseconds),
            },
            LinkStatus::Unreachable { since_ms, reason } => Self::Unreachable {
                since_ms: milliseconds(since_ms),
                reason,
            },
            LinkStatus::Disabled => Self::Disabled,
        }
    }
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn link_status(
    hosts: State<'_, Hosts>,
    links: State<'_, Arc<SavedLinks>>,
    id: String,
    on_status: Channel<LinkView>,
) -> Result<u32, CommandError> {
    let generation = links
        .streams
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .generation;
    with_ssh_host(&hosts, &id, |id| {
        let mut streams = links.streams.lock().unwrap_or_else(PoisonError::into_inner);
        if streams.generation != generation {
            return Err(CommandError::new(ErrorCode::Cancelled, "The view reloaded"));
        }
        if let Some(tasks) = streams.tasks.get_mut(&id) {
            tasks.retain(|_, stream| !stream.task.inner().is_finished());
            if tasks.len() >= MAX_STATUS_STREAMS_PER_HOST {
                return Err(CommandError::new(
                    ErrorCode::NotAllowed,
                    "Too many link status subscriptions",
                ));
            }
        }
        let subscription = streams.next_id;
        streams.next_id = subscription.checked_add(1).ok_or_else(|| {
            CommandError::new(ErrorCode::Internal, "Link status id space exhausted")
        })?;
        let mut status = links.links()?.status(&id);
        let channel = on_status.clone();
        let task = tauri::async_runtime::spawn(async move {
            loop {
                let current = status.borrow_and_update().clone();
                if on_status.send(current.into()).is_err() || status.changed().await.is_err() {
                    break;
                }
            }
        });
        streams
            .tasks
            .entry(id)
            .or_default()
            .insert(subscription, StatusStream { task, channel });
        Ok(subscription)
    })
    .await
}

#[tauri::command]
#[specta::specta]
#[expect(clippy::needless_pass_by_value, reason = "Tauri injects command state")]
pub(crate) fn link_status_release(
    links: State<'_, Arc<SavedLinks>>,
    id: String,
    subscription: u32,
) -> Result<(), CommandError> {
    let id = HostId::parse(&id)
        .map_err(|error| CommandError::new(ErrorCode::InvalidArgument, error.to_string()))?;
    let mut streams = links.streams.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(tasks) = streams.tasks.get_mut(&id) {
        if let Some(stream) = tasks.remove(&subscription) {
            stream.task.abort();
        }
        if tasks.is_empty() {
            streams.tasks.remove(&id);
        }
    }
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn link_reconnect(
    hosts: State<'_, Hosts>,
    links: State<'_, Arc<SavedLinks>>,
    broker: State<'_, Arc<ssh::PromptBroker>>,
    id: String,
    on_prompt: Channel<ssh::PromptRequest>,
) -> Result<(), CommandError> {
    control_link(&hosts, &links, &id, |links, id| {
        links.reconnect(id, ssh::prompter(&broker, on_prompt))
    })
    .await
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn link_cancel(
    hosts: State<'_, Hosts>,
    links: State<'_, Arc<SavedLinks>>,
    id: String,
) -> Result<(), CommandError> {
    control_link(&hosts, &links, &id, HostLinks::cancel).await
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn link_disable(
    hosts: State<'_, Hosts>,
    links: State<'_, Arc<SavedLinks>>,
    id: String,
    disabled: bool,
) -> Result<(), CommandError> {
    control_link(&hosts, &links, &id, |links, id| links.disable(id, disabled)).await
}

#[tauri::command]
#[specta::specta]
#[expect(clippy::needless_pass_by_value, reason = "Tauri injects command state")]
pub(crate) fn link_wake(links: State<'_, Arc<SavedLinks>>) {
    links.wake();
}

#[cfg(test)]
mod tests;
