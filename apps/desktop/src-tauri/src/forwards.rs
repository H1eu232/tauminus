// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Port forwarding over IPC: the rules a host saves, and starting,
//! applying, stopping, checking and watching them.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use specta::Type;
use tauminus_app::ports::{BoxFuture, Prompter};
use tauminus_app::{
    CheckError, Failure, Forwards, HostBook, HostMark, Login, Phase, RuleSource, RuleState,
    StartError,
};
use tauminus_domain::{
    Bind, BindAddress, Destination, Exposure, Forward, ForwardId, ForwardRule, HostId, HostName,
    Label, PortOwner, ProjectId, ServiceState,
};
use tauri::State;
use tauri::ipc::Channel;

use crate::ipc::{CommandError, ErrorCode};
use crate::ssh::{PromptBroker, PromptRequest};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ForwardKindSpec {
    Local,
    Remote,
    Dynamic,
}

/// One rule as the host editor shows and saves it. `bind` is `loopback`,
/// `any`, or an IP address; anything but loopback opens the tunnel to the
/// network.
#[derive(Debug, Clone, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ForwardSpec {
    /// Absent for a new rule.
    #[serde(default)]
    pub(crate) id: Option<String>,
    pub(crate) label: String,
    pub(crate) kind: ForwardKindSpec,
    pub(crate) bind: String,
    pub(crate) port: u16,
    /// Required for local and remote rules, absent for dynamic ones.
    #[serde(default)]
    pub(crate) to_host: Option<String>,
    #[serde(default)]
    pub(crate) to_port: Option<u16>,
    #[serde(default)]
    pub(crate) auto_start: bool,
    /// The project the rule belongs to, if any.
    #[serde(default)]
    pub(crate) project: Option<String>,
}

fn invalid(error: impl std::fmt::Display) -> CommandError {
    CommandError::new(ErrorCode::InvalidArgument, error.to_string())
}

/// A rule's kind, bind and destination as the view reads them.
#[derive(Debug, Clone, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ForwardShape {
    pub(crate) kind: ForwardKindSpec,
    /// `loopback`, `any`, or an IP address.
    pub(crate) bind: String,
    pub(crate) port: u16,
    pub(crate) to_host: Option<String>,
    pub(crate) to_port: Option<u16>,
}

impl From<&Forward> for ForwardShape {
    fn from(forward: &Forward) -> Self {
        let (kind, bind, to) = match forward {
            Forward::Local { bind, to } => (ForwardKindSpec::Local, bind, Some(to)),
            Forward::Remote { bind, to } => (ForwardKindSpec::Remote, bind, Some(to)),
            Forward::Dynamic { bind } => (ForwardKindSpec::Dynamic, bind, None),
        };
        Self {
            kind,
            bind: match bind.address {
                BindAddress::Loopback => "loopback".to_owned(),
                BindAddress::Any => "any".to_owned(),
                BindAddress::Ip(ip) => ip.to_string(),
            },
            port: bind.port,
            to_host: to.map(|d| d.host.to_string()),
            to_port: to.map(Destination::port),
        }
    }
}

impl From<&ForwardRule> for ForwardSpec {
    fn from(rule: &ForwardRule) -> Self {
        let shape = ForwardShape::from(&rule.forward);
        Self {
            id: Some(rule.id.to_string()),
            label: rule.label.as_str().to_owned(),
            kind: shape.kind,
            bind: shape.bind,
            port: shape.port,
            to_host: shape.to_host,
            to_port: shape.to_port,
            auto_start: rule.auto_start,
            project: rule.project.as_ref().map(ToString::to_string),
        }
    }
}

/// Validates a rule from the view. `new_id` names a rule that has none.
pub(crate) fn parse_rule(
    spec: ForwardSpec,
    new_id: impl FnOnce() -> Result<ForwardId, CommandError>,
) -> Result<ForwardRule, CommandError> {
    // Nothing stated is loopback. A wider bind is only what the rule names:
    // `any` or an IP literal, never a host name, so no resolver decides what
    // the listener exposes.
    let address = BindAddress::parse(&spec.bind).map_err(invalid)?;
    let bind = Bind {
        address,
        port: spec.port,
    };
    let to = || -> Result<Destination, CommandError> {
        let host = spec
            .to_host
            .as_deref()
            .map(str::trim)
            .filter(|h| !h.is_empty())
            .ok_or_else(|| invalid("this rule needs a destination host"))?;
        let port = spec
            .to_port
            .ok_or_else(|| invalid("this rule needs a destination port"))?;
        Destination::new(HostName::parse(host).map_err(invalid)?, port).map_err(invalid)
    };
    let forward = match spec.kind {
        ForwardKindSpec::Local => Forward::Local { bind, to: to()? },
        ForwardKindSpec::Remote => Forward::Remote { bind, to: to()? },
        ForwardKindSpec::Dynamic => Forward::Dynamic { bind },
    };
    Ok(ForwardRule {
        id: match spec.id {
            Some(id) => ForwardId::parse(&id).map_err(invalid)?,
            None => new_id()?,
        },
        label: Label::parse(&spec.label).map_err(invalid)?,
        forward,
        auto_start: spec.auto_start,
        project: spec
            .project
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(ProjectId::parse)
            .transpose()
            .map_err(invalid)?,
    })
}

/// Rules in `before` that `after` no longer has. A rule that was only
/// changed keeps running as it started until Apply (ADR 0010). O(b·a),
/// both at most 64.
pub(crate) fn removed_rules(before: &[ForwardRule], after: &[ForwardRule]) -> Vec<ForwardId> {
    before
        .iter()
        .filter(|old| !after.iter().any(|new| new.id == old.id))
        .map(|old| old.id.clone())
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ForwardPhase {
    Starting,
    Active,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ForwardFailureKind {
    PortInUse,
    BindPermission,
    ServerRefused,
    Other,
}

/// Why a rule is not running, or why its last Apply did not take.
#[derive(Debug, Clone, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ForwardFailure {
    pub(crate) kind: ForwardFailureKind,
    pub(crate) message: String,
    /// The busy port, for `portInUse`.
    pub(crate) port: Option<u16>,
    /// Who holds it: a process name, or another rule of the app. Absent
    /// when the OS did not say, which the view shows as unknown.
    pub(crate) owner: Option<String>,
    /// A free port among the next 50.
    pub(crate) suggestion: Option<u16>,
}

impl From<&Failure> for ForwardFailure {
    fn from(failure: &Failure) -> Self {
        let mut view = Self {
            kind: ForwardFailureKind::Other,
            message: failure.to_string(),
            port: None,
            owner: None,
            suggestion: None,
        };
        match failure {
            Failure::PortInUse(conflict) => {
                view.kind = ForwardFailureKind::PortInUse;
                view.port = Some(conflict.port);
                view.suggestion = conflict.suggestion;
                view.owner = match &conflict.owner {
                    PortOwner::Unknown => None,
                    PortOwner::Process(name) => Some(name.as_str().to_owned()),
                    PortOwner::Rule { host, label } => {
                        Some(format!("rule {} on host {host}", label.as_str()))
                    }
                };
            }
            Failure::BindPermission(_) => view.kind = ForwardFailureKind::BindPermission,
            Failure::ServerRefused(_) => view.kind = ForwardFailureKind::ServerRefused,
            Failure::Other(_) => {}
        }
        view
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ServiceKind {
    NotChecked,
    NotApplicable,
    Answering,
    NotResponding,
}

/// Whether the destination answered when last asked. A fact apart from the
/// tunnel: the tunnel can run while the service does not answer.
#[derive(Debug, Clone, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ServiceSpec {
    pub(crate) state: ServiceKind,
    /// Milliseconds since the epoch, when it was asked.
    pub(crate) at: Option<f64>,
    /// Why it did not answer.
    pub(crate) cause: Option<String>,
}

#[expect(
    clippy::cast_precision_loss,
    reason = "times above 2^53 milliseconds do not occur"
)]
fn millis(at: u64) -> f64 {
    at as f64
}

impl From<&ServiceState> for ServiceSpec {
    fn from(state: &ServiceState) -> Self {
        match state {
            ServiceState::NotChecked => Self {
                state: ServiceKind::NotChecked,
                at: None,
                cause: None,
            },
            ServiceState::NotApplicable => Self {
                state: ServiceKind::NotApplicable,
                at: None,
                cause: None,
            },
            ServiceState::Answering { at } => Self {
                state: ServiceKind::Answering,
                at: Some(millis(*at)),
                cause: None,
            },
            ServiceState::NotResponding { cause, at } => Self {
                state: ServiceKind::NotResponding,
                at: Some(millis(*at)),
                cause: Some(cause.clone()),
            },
        }
    }
}

/// A rule that ran or failed since the app started.
#[derive(Debug, Clone, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ForwardState {
    pub(crate) host: String,
    pub(crate) rule: String,
    /// The port listening, while it runs.
    pub(crate) port: Option<u16>,
    /// The running listener has an authorized, open SSH transport.
    pub(crate) transport_connected: bool,
    /// Logging in or binding now.
    pub(crate) starting: bool,
    pub(crate) open: u32,
    pub(crate) total: u32,
    /// Connections reset because their client fell too far behind.
    pub(crate) resets: u32,
    /// Why it stopped or could not start.
    pub(crate) ended: Option<String>,
    pub(crate) phase: ForwardPhase,
    /// A busy port, a missing permission, the server's refusal, or another
    /// cause; also why the last Apply left the old tunnel running.
    pub(crate) failure: Option<ForwardFailure>,
    pub(crate) service: ServiceSpec,
    /// The rule as it runs. The saved rule differs from it while an edit
    /// waits for Apply.
    pub(crate) running: Option<ForwardShape>,
    /// The listener takes connections from other machines.
    pub(crate) exposed: bool,
    /// An Apply is under way.
    pub(crate) applying: bool,
}

impl From<RuleState> for ForwardState {
    fn from(state: RuleState) -> Self {
        Self {
            host: state.host.to_string(),
            rule: state.rule.to_string(),
            port: state.port,
            transport_connected: state.transport_connected,
            starting: state.starting,
            open: u32::try_from(state.status.open).unwrap_or(u32::MAX),
            total: u32::try_from(state.status.total).unwrap_or(u32::MAX),
            resets: u32::try_from(state.status.resets).unwrap_or(u32::MAX),
            ended: state.status.ended,
            phase: match state.phase {
                Phase::Starting => ForwardPhase::Starting,
                Phase::Active => ForwardPhase::Active,
                Phase::Failed => ForwardPhase::Failed,
            },
            failure: state.failure.as_ref().map(ForwardFailure::from),
            service: ServiceSpec::from(&state.service),
            exposed: state
                .running
                .as_ref()
                .is_some_and(|forward| forward.exposure() == Exposure::Network),
            running: state.running.as_ref().map(ForwardShape::from),
            applying: state.applying,
        }
    }
}

impl From<StartError> for CommandError {
    fn from(error: StartError) -> Self {
        let message = error.to_string();
        match error {
            StartError::Connect(error) => tauminus_app::SshOpenError::Connect(error).into(),
            StartError::Tunnel(_) => Self::new(ErrorCode::ConnectFailed, message),
            StartError::PortInUse(_) => Self::new(ErrorCode::PortInUse, message),
            StartError::BindPermission(_) => Self::new(ErrorCode::BindDenied, message),
            StartError::ServerRefused(_) => Self::new(ErrorCode::ServerRefused, message),
            StartError::Busy => Self::new(ErrorCode::LimitReached, message),
            // The user stopped it; nothing to report.
            StartError::Stopped => Self::new(ErrorCode::Cancelled, message),
        }
    }
}

async fn rule(
    hosts: &crate::hosts::Hosts,
    host: &HostId,
    id: &ForwardId,
) -> Result<ForwardRule, CommandError> {
    hosts
        .book()?
        .forward_rules(host)
        .await
        .map_err(invalid)?
        .into_iter()
        .find(|r| r.id == *id)
        .ok_or_else(|| CommandError::new(ErrorCode::NotFound, format!("no forwarding rule {id}")))
}

/// What a command does with the saved rule.
#[derive(Clone, Copy)]
enum Mode {
    Start,
    Apply,
}

/// Reads the saved rule after taking its ticket, then starts it or applies
/// it, logging in if the host has no live connection.
#[expect(
    clippy::too_many_arguments,
    reason = "the pieces a Tauri command receives separately"
)]
async fn run(
    mode: Mode,
    hosts: &crate::hosts::Hosts,
    vault: &Arc<tauminus_app::vault::Vault>,
    gate: &crate::sync::Gate,
    broker: &Arc<PromptBroker>,
    forwards: &Forwards,
    host: &str,
    rule_id: &str,
    on_prompt: Channel<PromptRequest>,
) -> Result<u16, CommandError> {
    let host_id = HostId::parse(host).map_err(invalid)?;
    let rule_id = ForwardId::parse(rule_id).map_err(invalid)?;
    // Before reading anything, so an edit that lands meanwhile wins.
    let ticket = forwards.ticket(&host_id, &rule_id);
    let login = crate::ssh::login(hosts, vault, gate, host).await?;
    let rule = rule(hosts, &login.host, &rule_id).await?;
    gate.check_with(hosts.book()?, &login.host, login.identity.as_ref())
        .await?;
    let prompter = crate::ssh::prompter(broker, on_prompt);
    Ok(match mode {
        Mode::Start => forwards.start(&login, &rule, ticket, prompter).await?,
        Mode::Apply => forwards.apply(&login, &rule, ticket, prompter).await?,
    })
}

/// Starts a saved rule, reusing a live connection to its host or logging
/// in, with any question on `on_prompt`. Returns the port listening. A
/// rule already running keeps running as it started, whatever was saved
/// since: that takes `forward_apply`.
#[tauri::command]
#[specta::specta]
#[expect(
    clippy::too_many_arguments,
    reason = "Tauri passes each IPC argument separately"
)]
pub(crate) async fn forward_start(
    hosts: State<'_, crate::hosts::Hosts>,
    vault: State<'_, Arc<tauminus_app::vault::Vault>>,
    gate: State<'_, crate::sync::Gate>,
    broker: State<'_, Arc<PromptBroker>>,
    forwards: State<'_, Arc<Forwards>>,
    host: String,
    rule_id: String,
    on_prompt: Channel<PromptRequest>,
) -> Result<u16, CommandError> {
    run(
        Mode::Start,
        &hosts,
        &vault,
        &gate,
        &broker,
        &forwards,
        &host,
        &rule_id,
        on_prompt,
    )
    .await
}

/// Applies the saved rule to a running tunnel, or restarts one with nothing
/// pending. With a new bind address or port the new listener starts first
/// and the old one stops after it is up; if it cannot start, the old one
/// keeps running. Refused while the rule is starting.
#[tauri::command]
#[specta::specta]
#[expect(
    clippy::too_many_arguments,
    reason = "Tauri passes each IPC argument separately"
)]
pub(crate) async fn forward_apply(
    hosts: State<'_, crate::hosts::Hosts>,
    vault: State<'_, Arc<tauminus_app::vault::Vault>>,
    gate: State<'_, crate::sync::Gate>,
    broker: State<'_, Arc<PromptBroker>>,
    forwards: State<'_, Arc<Forwards>>,
    host: String,
    rule_id: String,
    on_prompt: Channel<PromptRequest>,
) -> Result<u16, CommandError> {
    run(
        Mode::Apply,
        &hosts,
        &vault,
        &gate,
        &broker,
        &forwards,
        &host,
        &rule_id,
        on_prompt,
    )
    .await
}

/// Asks whether the rule's destination answers now (the Check button): one
/// probe, at most once per 2 s per rule. Inside that, the answer held comes
/// back. Fails when the tunnel is not running.
#[tauri::command]
#[specta::specta]
pub(crate) async fn forward_check(
    forwards: State<'_, Arc<Forwards>>,
    host: String,
    rule_id: String,
) -> Result<ServiceSpec, CommandError> {
    let host = HostId::parse(&host).map_err(invalid)?;
    let rule = ForwardId::parse(&rule_id).map_err(invalid)?;
    match forwards.check(&host, &rule).await {
        Ok(state) => Ok(ServiceSpec::from(&state)),
        Err(error @ CheckError::NotRunning) => {
            Err(CommandError::new(ErrorCode::NotAllowed, error.to_string()))
        }
    }
}

/// Saves a copy of a rule under a new id and the name `<name> copy`. It
/// does not start with the host. Returns the copy.
#[tauri::command]
#[specta::specta]
pub(crate) async fn forward_duplicate(
    hosts: State<'_, crate::hosts::Hosts>,
    gate: State<'_, crate::sync::Gate>,
    host: String,
    rule_id: String,
) -> Result<ForwardSpec, CommandError> {
    let host = HostId::parse(&host).map_err(invalid)?;
    let rule = ForwardId::parse(&rule_id).map_err(invalid)?;
    // As any host edit: the sync review is moved along with the save, so a
    // host the user accepted stays accepted.
    let library = gate.library_before().await;
    let done = hosts
        .book()?
        .duplicate_forward(&host, &rule)
        .await
        .map_err(CommandError::from)?;
    gate.hosts_edited(library, &done.before, &done.after).await;
    Ok(ForwardSpec::from(&done.rule))
}

/// Stops a rule. False when it was not running.
#[tauri::command]
#[specta::specta]
#[expect(
    clippy::needless_pass_by_value,
    reason = "Tauri injects State by value into command handlers"
)]
pub(crate) fn forward_stop(
    forwards: State<'_, Arc<Forwards>>,
    host: String,
    rule_id: String,
) -> Result<bool, CommandError> {
    let host = HostId::parse(&host).map_err(invalid)?;
    let rule = ForwardId::parse(&rule_id).map_err(invalid)?;
    Ok(forwards.stop(&host, &rule))
}

/// Every rule that ran or failed since the app started.
#[tauri::command]
#[specta::specta]
pub(crate) async fn forwards_status<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
) -> Vec<ForwardState> {
    use tauri::Manager;
    let hosts = app.state::<crate::hosts::Hosts>();
    let gate = app.state::<crate::sync::Gate>();
    let forwards = app.state::<Arc<Forwards>>();
    let book = hosts.book().ok();
    let mut reviews = std::collections::HashMap::new();
    if let Some(book) = book {
        for host in forwards.running_hosts() {
            if let Ok(review) = gate.save_review(book, &host).await {
                reviews.insert(host, review);
            }
        }
    }
    forwards
        .list_reviewed(|id, identity| reviews.get(id)?.transport_review(book?, id, identity))
        .into_iter()
        .map(ForwardState::from)
        .collect()
}

/// The host's rules as saved now, for [`Forwards::restore`]. Each read
/// checks that a sync did not change what a connect to the host acts on
/// since the login's check; one that did stops the rest.
struct SavedRules {
    hosts: crate::hosts::Hosts,
    book: Arc<HostBook>,
    gate: crate::sync::Gate,
    host: HostId,
}

impl RuleSource for SavedRules {
    fn rules(&self) -> BoxFuture<'_, Option<Vec<ForwardRule>>> {
        Box::pin(async move {
            let rules = self.book.forward_rules(&self.host).await.ok()?;
            if let Err(error) = self.gate.check(&self.hosts, &self.host).await {
                tracing::warn!(host = %self.host, error = %error.message, "rules did not start with their host");
                return None;
            }
            Some(rules)
        })
    }
}

/// Starts the host's rules marked to start with it, on the connection
/// forwards share for that host, after its shell is open. The same call
/// brings them back when the host connects again after its link was lost;
/// a rule without auto start never starts here. Runs in the background; a
/// rule that fails shows its reason in the status list.
pub(crate) fn start_with_host(
    hosts: &crate::hosts::Hosts,
    gate: &crate::sync::Gate,
    forwards: &Arc<Forwards>,
    login: Login,
    mark: HostMark,
    prompter: Arc<dyn Prompter>,
) {
    let crate::hosts::Hosts::Ready(book) = hosts else {
        return;
    };
    let source = SavedRules {
        hosts: crate::hosts::Hosts::Ready(Arc::clone(book)),
        book: Arc::clone(book),
        gate: gate.clone(),
        host: login.host.clone(),
    };
    let forwards = Arc::clone(forwards);
    tauri::async_runtime::spawn(async move {
        for (rule, result) in forwards.restore(&login, mark, prompter, &source).await {
            if let Err(error) = result {
                tracing::warn!(%rule, %error, "a rule did not start with its host");
            }
        }
    });
}

#[cfg(test)]
mod tests;
