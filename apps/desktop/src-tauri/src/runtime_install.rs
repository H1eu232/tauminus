// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The IPC of installing tmux on a host (ADR 0043). Five commands, all started by a click: the
//! plan (reads the host, changes nothing), the run (one claim of the plan, a log stream),
//! the status of a host's slot, cancel and dismiss. No other command and no background task
//! reaches [`HostInstalls`], and the webview names the host and the plan by id only: the
//! commands, the account and the name to type come from the backend.

use std::sync::Arc;

use serde::Serialize;
use specta::Type;
use tauminus_app::host_install::{
    GuardRead, HostInstalls, InstallEvents, InstallGuard, InstallLease, InstallLeases, PhaseName,
    PlanView, Refused, StatusView,
};
use tauminus_app::ports::{BoxFuture, HostExec};
use tauminus_app::{HostBook, SshHosts};
use tauminus_domain::host_install::{InstallRuntime, Outcome, Refusal};
use tauminus_domain::{HostId, HostRef, OsFamily};
use tauri::{State, ipc::Channel};

use crate::ipc::{CommandError, ErrorCode};

/// The use case, when the inventory and the saved hosts could be opened.
pub(crate) struct InstallState(pub(crate) Option<Arc<HostInstalls>>);

impl InstallState {
    fn ready(&self) -> Result<&Arc<HostInstalls>, CommandError> {
        self.0.as_ref().ok_or_else(|| {
            CommandError::new(ErrorCode::StoreFailed, "host inventory is unavailable")
        })
    }
}

/// Live links for the use case: This computer through its own adapter, a saved host through a
/// connection that is already open. Nothing here logs in or prompts.
pub(crate) struct Leases {
    pub(crate) saved: Arc<SshHosts>,
    pub(crate) local: Arc<dyn HostExec>,
}

impl InstallLeases for Leases {
    fn lease<'a>(&'a self, host: &'a HostRef) -> BoxFuture<'a, Result<InstallLease, Refusal>> {
        Box::pin(async move {
            match host {
                HostRef::Local => Ok(InstallLease {
                    exec: Arc::clone(&self.local),
                    family: if cfg!(windows) {
                        OsFamily::Windows
                    } else {
                        OsFamily::Posix
                    },
                    binding: None,
                    endpoint: String::new(),
                }),
                HostRef::Saved(_) => {
                    let lease = self
                        .saved
                        .install_lease(host)
                        .await
                        .map_err(|_| Refusal::NoLiveLink)?;
                    Ok(InstallLease {
                        family: lease.family,
                        binding: Some(lease.binding.clone()),
                        endpoint: lease.endpoint.clone(),
                        exec: Arc::new(lease),
                    })
                }
            }
        })
    }
}

/// The prod guard of a saved host, read from the host book as it is now.
pub(crate) struct Guard {
    pub(crate) book: Arc<HostBook>,
}

impl InstallGuard for Guard {
    fn read<'a>(&'a self, host: &'a HostRef) -> BoxFuture<'a, Result<GuardRead, ()>> {
        Box::pin(async move {
            let HostRef::Saved(id) = host else {
                return Ok(GuardRead {
                    label: "This computer".to_owned(),
                    confirm_name: None,
                    revision: 0,
                });
            };
            let policy = self.book.guard_policy(id).await.map_err(|_| ())?;
            let inventory = self.book.snapshot().await;
            let name = inventory.host(id).ok_or(())?.label.as_str().to_owned();
            // The guard on, or the `prod` tag: the typed host name.
            let asks = policy.active || policy.prod;
            Ok(GuardRead {
                confirm_name: asks.then(|| name.clone()),
                label: name,
                revision: policy.revision.get(),
            })
        })
    }
}

#[derive(Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InstallPlanView {
    operation: DependencyActionView,
    sessions: Vec<String>,
    sessions_at_risk: bool,
    id: String,
    host_label: String,
    runtime: String,
    account: String,
    permission: String,
    changes: String,
    commands: Vec<String>,
    confirm_name: Option<String>,
    expires_ms: f64,
}

#[derive(Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RefusalView {
    id: String,
    message: String,
    manual: Option<String>,
}

#[derive(Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StepView {
    index: u32,
    total: u32,
}

#[derive(Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OutcomeView {
    /// A fixed code: `succeeded`, `tooOld`, `checkFailed`, `failed`, `interrupted`, `rejected`.
    kind: String,
    message: String,
    retry: bool,
    exit: Option<i32>,
    version: Option<String>,
}

#[derive(Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InstallStatusView {
    /// `idle`, `offered`, `running`, `stopping`, `held` or `ended`. `stopping` and `held` keep the
    /// host locked for installs.
    phase: String,
    plan: Option<InstallPlanView>,
    step: Option<StepView>,
    outcome: Option<OutcomeView>,
    ready: bool,
    /// Sanitized and bounded: the tail of the log.
    log: String,
    log_cut: bool,
    /// A fixed sentence while the slot is held: the installer is not yet known to be gone.
    note: Option<String>,
    /// When the run of this slot started, in unix milliseconds: the time an interrupted run is
    /// shown with, also after a restart. Set while the host is unknown (the run is held, or its
    /// installer is gone and no check has read the host since), and unset once a check has.
    since_ms: Option<f64>,
    /// While what is installed on the host is unknown (a run was interrupted and no check has
    /// read the host since): when that run started. It does not depend on the result being shown
    /// or dismissed, so the host keeps its warning until a check ends it.
    unknown_since_ms: Option<f64>,
    /// Every interruption no check has resolved, each with its endpoint and whether the host
    /// points at that endpoint now. One on another endpoint does not make this host's state
    /// unknown.
    interrupted: Vec<InterruptedView>,
}

#[derive(Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InterruptedView {
    /// `user@host:port` of the endpoint the run was on. No secret is in it.
    endpoint: String,
    since_ms: f64,
    /// The host points at this endpoint now.
    current: bool,
}

#[derive(Serialize, Type)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub(crate) enum PlanReply {
    Offered { plan: InstallPlanView },
    Refused { refusal: RefusalView },
}

#[derive(Serialize, Type)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub(crate) enum RunReply {
    Ended { status: Box<InstallStatusView> },
    Refused { refusal: RefusalView },
}

#[derive(Serialize, Type)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub(crate) enum InstallEvent {
    Step {
        index: u32,
        total: u32,
        command: String,
    },
    Log {
        line: String,
    },
}

#[expect(
    clippy::cast_precision_loss,
    reason = "Unix milliseconds fit JavaScript Date's numeric representation"
)]
fn millis(value: u64) -> f64 {
    value as f64
}

fn count(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

fn plan_view(plan: PlanView) -> InstallPlanView {
    InstallPlanView {
        operation: if plan.update {
            DependencyActionView::Update
        } else {
            DependencyActionView::Install
        },
        sessions: plan.sessions,
        sessions_at_risk: false,
        id: plan.id,
        host_label: plan.host_label,
        runtime: plan.runtime.id().to_owned(),
        account: plan.account,
        permission: plan.permission,
        changes: plan.changes,
        commands: plan.commands,
        confirm_name: plan.confirm_name,
        expires_ms: millis(plan.expires_ms),
    }
}

fn refusal_view(refused: Refused) -> RefusalView {
    RefusalView {
        id: refused.refusal.id().to_owned(),
        message: refused.refusal.message().to_owned(),
        manual: refused.manual,
    }
}

fn outcome_view(view: tauminus_app::host_install::OutcomeView) -> OutcomeView {
    let (kind, exit, version) = match &view.outcome {
        Outcome::Succeeded { version } => ("succeeded", None, Some(version.clone())),
        Outcome::ServerTooOld { version, .. } => ("serverTooOld", None, Some(version.clone())),
        Outcome::TooOld { version } => ("tooOld", None, Some(version.clone())),
        Outcome::CheckFailed => ("checkFailed", None, None),
        Outcome::Failed { exit, .. } => ("failed", *exit, None),
        Outcome::Interrupted(_) => ("interrupted", None, None),
        Outcome::Rejected(_) => ("rejected", None, None),
    };
    OutcomeView {
        kind: kind.to_owned(),
        message: view.message,
        retry: view.retry,
        exit,
        version,
    }
}

fn status_view(status: StatusView) -> InstallStatusView {
    InstallStatusView {
        phase: match status.phase {
            PhaseName::Idle => "idle",
            PhaseName::Offered => "offered",
            PhaseName::Running => "running",
            PhaseName::Stopping => "stopping",
            PhaseName::Held => "held",
            PhaseName::Ended => "ended",
        }
        .to_owned(),
        plan: status.plan.map(plan_view),
        step: status.step.map(|(index, total)| StepView {
            index: count(index),
            total: count(total),
        }),
        outcome: status.outcome.map(outcome_view),
        ready: status.ready,
        log: status.log,
        log_cut: status.log_cut,
        note: status.note.map(str::to_owned),
        since_ms: status.since_ms.map(millis),
        unknown_since_ms: status.unknown_since_ms.map(millis),
        interrupted: status
            .interrupted
            .into_iter()
            .map(|i| InterruptedView {
                endpoint: i.endpoint,
                since_ms: millis(i.since_ms),
                current: i.current,
            })
            .collect(),
    }
}

fn host(id: Option<String>) -> Result<HostRef, CommandError> {
    id.map_or(Ok(HostRef::Local), |id| {
        HostId::parse(&id)
            .map(HostRef::Saved)
            .map_err(|e| CommandError::new(ErrorCode::InvalidArgument, e.to_string()))
    })
}

fn refused_error(refusal: Refusal) -> CommandError {
    let code = match refusal {
        Refusal::InProgress => ErrorCode::Busy,
        Refusal::NoLiveLink => ErrorCode::ConnectFailed,
        _ => ErrorCode::NotAllowed,
    };
    CommandError::new(code, refusal.message())
}

/// The channel of one run. Log lines travel in batches, one text with a line to a row, and a
/// timer sends a batch that nobody follows.
struct ChannelEvents {
    channel: Channel<InstallEvent>,
    log: Arc<tauminus_app::host_install::LogFlusher>,
}

impl ChannelEvents {
    fn new(channel: Channel<InstallEvent>) -> Self {
        let sender = channel.clone();
        Self {
            channel,
            log: tauminus_app::host_install::LogFlusher::new(move |line| {
                let _ = sender.send(InstallEvent::Log { line });
            }),
        }
    }
}

impl InstallEvents for ChannelEvents {
    fn step(&self, index: usize, total: usize, command: &str) {
        self.flush();
        let _ = self.channel.send(InstallEvent::Step {
            index: count(index),
            total: count(total),
            command: command.to_owned(),
        });
    }

    fn log(&self, line: &str) {
        self.log.line(line);
    }

    fn flush(&self) {
        self.log.flush();
    }
}

/// Reads the host and offers one plan. Nothing on the host changes.
#[tauri::command]
#[specta::specta]
pub(crate) async fn runtime_install_plan(
    state: State<'_, InstallState>,
    host_id: Option<String>,
    runtime: String,
) -> Result<PlanReply, CommandError> {
    let installs = state.ready()?;
    let runtime = InstallRuntime::parse(&runtime)
        .ok_or_else(|| CommandError::new(ErrorCode::InvalidArgument, "unknown runtime"))?;
    Ok(match installs.plan(&host(host_id)?, runtime).await {
        Ok(plan) => PlanReply::Offered {
            plan: plan_view(plan),
        },
        Err(refused) => PlanReply::Refused {
            refusal: refusal_view(refused),
        },
    })
}

#[derive(Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) enum DependencyActionView {
    Install,
    Update,
}

#[derive(Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) enum DependencyStatusView {
    NotInstalled,
    UpToDate,
    UpdateAvailable,
    Unsupported,
    Unknown,
    CheckFailed,
}

#[derive(Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HostDependencyView {
    id: String,
    status: DependencyStatusView,
    version: Option<String>,
    available_version: Option<String>,
    source: Option<String>,
    permission: Option<String>,
    compatibility: Option<String>,
    reason: Option<String>,
    instructions: Option<String>,
    checked_ms: Option<f64>,
    action: Option<DependencyActionView>,
}
#[derive(Serialize, Type)]
pub(crate) struct HostDependenciesView {
    rows: Vec<HostDependencyView>,
}

fn dependency_view(inventory: &tauminus_domain::preflight::HostInventory) -> HostDependenciesView {
    use tauminus_app::host_install::dependencies::{
        DependencyAction as A, DependencyStatus as S, dependencies,
    };
    HostDependenciesView {
        rows: dependencies(inventory)
            .into_iter()
            .map(|row| HostDependencyView {
                id: row.id.to_owned(),
                status: match row.status {
                    S::NotInstalled => DependencyStatusView::NotInstalled,
                    S::UpToDate => DependencyStatusView::UpToDate,
                    S::UpdateAvailable => DependencyStatusView::UpdateAvailable,
                    S::Unsupported => DependencyStatusView::Unsupported,
                    S::Unknown => DependencyStatusView::Unknown,
                    S::CheckFailed => DependencyStatusView::CheckFailed,
                },
                version: row.version,
                available_version: row.available_version,
                source: row.source,
                permission: row.permission,
                compatibility: row.compatibility,
                reason: row.reason,
                instructions: row.instructions,
                checked_ms: row
                    .checked_ms
                    .and_then(|t| u64::try_from(t).ok())
                    .map(millis),
                action: row.action.map(|a| match a {
                    A::Install => DependencyActionView::Install,
                    A::Update => DependencyActionView::Update,
                }),
            })
            .collect(),
    }
}

async fn dependency_result(
    installs: &HostInstalls,
    host: &HostRef,
    inventory: &tauminus_domain::preflight::HostInventory,
) -> HostDependenciesView {
    let mut view = dependency_view(inventory);
    let status = installs.status_now(host).await;
    if status.unknown_since_ms.is_some()
        && let Some(row) = view.rows.iter_mut().find(|row| row.id == "tmux")
    {
        row.status = DependencyStatusView::Unknown;
        row.action = None;
        row.reason = Some("An interrupted install left this host's tmux version unconfirmed. Check the host again.".into());
    }
    view
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn host_dependencies_get(
    state: State<'_, InstallState>,
    host_id: Option<String>,
) -> Result<HostDependenciesView, CommandError> {
    let host = host(host_id)?;
    let installs = state.ready()?;
    let inventory = installs
        .dependency_inventory(&host)
        .await
        .map_err(|err| CommandError::new(ErrorCode::StoreFailed, err.to_string()))?;
    Ok(dependency_result(installs, &host, &inventory).await)
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn host_dependencies_check(
    state: State<'_, InstallState>,
    host_id: Option<String>,
) -> Result<HostDependenciesView, CommandError> {
    let host = host(host_id)?;
    let installs = state.ready()?;
    let inventory = installs
        .check_dependencies(&host)
        .await
        .map_err(refused_error)?;
    Ok(dependency_result(installs, &host, &inventory).await)
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn runtime_update_plan(
    state: State<'_, InstallState>,
    host_id: Option<String>,
    runtime: String,
) -> Result<PlanReply, CommandError> {
    let runtime = InstallRuntime::parse(&runtime)
        .ok_or_else(|| CommandError::new(ErrorCode::InvalidArgument, "unknown runtime"))?;
    Ok(
        match state.ready()?.update_plan(&host(host_id)?, runtime).await {
            Ok(plan) => PlanReply::Offered {
                plan: plan_view(plan),
            },
            Err(refused) => PlanReply::Refused {
                refusal: refusal_view(refused),
            },
        },
    )
}

/// Runs the plan the user confirmed. `typed_name` is what the person typed on a guarded host;
/// the backend compares it with the host's own name. The log streams on `on_event`.
#[tauri::command]
#[specta::specta]
pub(crate) async fn runtime_install(
    state: State<'_, InstallState>,
    host_id: Option<String>,
    plan_id: String,
    typed_name: Option<String>,
    on_event: Channel<InstallEvent>,
) -> Result<RunReply, CommandError> {
    let installs = state.ready()?;
    let events = ChannelEvents::new(on_event);
    Ok(
        match installs
            .run(&host(host_id)?, &plan_id, typed_name.as_deref(), &events)
            .await
        {
            Ok(status) => RunReply::Ended {
                status: Box::new(status_view(status)),
            },
            Err(refusal) => RunReply::Refused {
                refusal: refusal_view(refusal),
            },
        },
    )
}

/// The slot of a host: what is on offer, what runs, how the last install ended.
#[tauri::command]
#[specta::specta]
pub(crate) async fn runtime_install_status(
    state: State<'_, InstallState>,
    host_id: Option<String>,
) -> Result<InstallStatusView, CommandError> {
    Ok(status_view(
        state.ready()?.status_now(&host(host_id)?).await,
    ))
}

/// Postpones the reviewed operation only while the same offer is still open.
#[tauri::command]
#[specta::specta]
pub(crate) async fn runtime_install_postpone(
    state: State<'_, InstallState>,
    host_id: Option<String>,
    plan_id: String,
) -> Result<(), CommandError> {
    state
        .ready()?
        .postpone(&host(host_id)?, &plan_id)
        .map_err(refused_error)
}

/// Withdraws an offer or stops a running install. A stopped install is never reported as
/// installed or as undone.
#[tauri::command]
#[specta::specta]
pub(crate) async fn runtime_install_cancel(
    state: State<'_, InstallState>,
    host_id: Option<String>,
) -> Result<(), CommandError> {
    state
        .ready()?
        .cancel(&host(host_id)?)
        .map_err(refused_error)
}

/// Looks again, now, at a held install: the check the watcher makes every few seconds. A host
/// whose installer is gone is released by it. The reply is the slot as it stands afterwards.
#[tauri::command]
#[specta::specta]
pub(crate) async fn runtime_install_recheck(
    state: State<'_, InstallState>,
    host_id: Option<String>,
) -> Result<InstallStatusView, CommandError> {
    state
        .ready()?
        .recheck(&host(host_id)?)
        .await
        .map(status_view)
        .map_err(refused_error)
}

/// Closes the result of an ended install.
#[tauri::command]
#[specta::specta]
pub(crate) async fn runtime_install_dismiss(
    state: State<'_, InstallState>,
    host_id: Option<String>,
) -> Result<(), CommandError> {
    state
        .ready()?
        .dismiss(&host(host_id)?)
        .map_err(refused_error)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tauminus_app::ports::{BoxFuture, HostStore, StoreError, StoreVersion};
    use tauminus_domain::host_install::{Difference, FailCause, Interruption};
    use tauminus_domain::{Host, HostName, Inventory, Label, Tag};

    use super::*;

    #[derive(Default)]
    struct MemoryStore {
        saved: Mutex<Inventory>,
        next: AtomicUsize,
    }

    impl HostStore for MemoryStore {
        fn load(&self) -> BoxFuture<'_, Result<(Inventory, StoreVersion), StoreError>> {
            let inventory = self.saved.lock().unwrap().clone();
            Box::pin(async move { Ok((inventory, StoreVersion(None))) })
        }

        fn save<'a>(
            &'a self,
            inventory: &'a Inventory,
            _read: StoreVersion,
        ) -> BoxFuture<'a, Result<StoreVersion, StoreError>> {
            *self.saved.lock().unwrap() = inventory.clone();
            Box::pin(async { Ok(StoreVersion(None)) })
        }

        fn new_id(&self) -> String {
            format!("id{}", self.next.fetch_add(1, Ordering::Relaxed))
        }
    }

    async fn book_with(label: &str, tags: &[&str]) -> (Arc<HostBook>, HostId) {
        let book = Arc::new(
            HostBook::open(Arc::new(MemoryStore::default()))
                .await
                .unwrap(),
        );
        let mut host = Host::new(
            book.new_host_id().unwrap(),
            Label::parse(label).unwrap(),
            HostName::parse("db.example.com").unwrap(),
        );
        host.set_tags(tags.iter().map(|t| Tag::parse(t).unwrap()).collect())
            .unwrap();
        let id = host.id.clone();
        book.edit(|inventory| inventory.put_host(host))
            .await
            .unwrap();
        (book, id)
    }

    #[tokio::test]
    async fn a_prod_host_asks_for_its_own_label_and_an_untagged_one_does_not() {
        let (book, prod) = book_with("prod-db", &["prod"]).await;
        let guard = Guard {
            book: Arc::clone(&book),
        };
        let read = guard.read(&HostRef::Saved(prod)).await.unwrap();
        assert_eq!(read.confirm_name.as_deref(), Some("prod-db"));
        assert_eq!(read.label, "prod-db");
        let (book, plain) = book_with("scratch", &[]).await;
        let guard = Guard { book };
        let read = guard.read(&HostRef::Saved(plain)).await.unwrap();
        assert_eq!(read.confirm_name, None);
    }

    #[tokio::test]
    async fn an_unknown_host_and_a_missing_policy_deny() {
        let (book, _) = book_with("prod-db", &["prod"]).await;
        let guard = Guard { book };
        let unknown = HostRef::Saved(HostId::parse("nobody").unwrap());
        assert_eq!(guard.read(&unknown).await, Err(()));
    }

    #[tokio::test]
    async fn this_computer_has_no_guard_and_no_name_to_type() {
        let (book, _) = book_with("x", &[]).await;
        let read = Guard { book }.read(&HostRef::Local).await.unwrap();
        assert_eq!(read.confirm_name, None);
        assert_eq!(read.label, "This computer");
    }

    #[test]
    fn the_outcome_codes_are_fixed_and_carry_the_exit_code_and_the_version() {
        let view = |outcome: Outcome, message: &str| {
            outcome_view(tauminus_app::host_install::OutcomeView {
                retry: !outcome.is_success(),
                outcome,
                message: message.to_owned(),
            })
        };
        let ok = view(
            Outcome::Succeeded {
                version: "3.4".into(),
            },
            "done",
        );
        assert_eq!(
            (ok.kind.as_str(), ok.version.as_deref(), ok.retry),
            ("succeeded", Some("3.4"), false)
        );
        let failed = view(
            Outcome::Failed {
                cause: FailCause::CommandFailed,
                exit: Some(100),
            },
            "failed",
        );
        assert_eq!(
            (failed.kind.as_str(), failed.exit, failed.retry),
            ("failed", Some(100), true)
        );
        let kinds = [
            (
                Outcome::TooOld {
                    version: "3.0".into(),
                },
                "tooOld",
            ),
            (Outcome::CheckFailed, "checkFailed"),
            (Outcome::Interrupted(Interruption::Cancelled), "interrupted"),
            (Outcome::Rejected(Difference::Account), "rejected"),
        ];
        for (outcome, kind) in kinds {
            assert_eq!(view(outcome, "m").kind, kind);
        }
    }

    #[test]
    fn a_refusal_reaches_the_view_with_its_code_and_fixed_message() {
        let view = refusal_view(Refused {
            refusal: Refusal::ManagedOutside,
            manual: Some("sudo apt-get install tmux".into()),
        });
        assert_eq!(view.id, "managed-outside");
        assert_eq!(view.message, Refusal::ManagedOutside.message());
        assert_eq!(view.manual.as_deref(), Some("sudo apt-get install tmux"));
        assert_eq!(host(None).unwrap(), HostRef::Local);
        assert!(host(Some(String::new())).is_err());
    }
}
