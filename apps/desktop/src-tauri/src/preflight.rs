// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! One inventory for all host consumers; no raw execution command is exposed to IPC.
use crate::ipc::{CommandError, ErrorCode};
use serde::Serialize;
use specta::Type;
use std::sync::Arc;
use std::time::Duration;
use tauminus_app::{
    ports::HostFolders,
    preflight::{Preflight, Reason},
};
use tauminus_domain::{
    HostId, HostRef,
    preflight::{CheckStatus, Discovery, HostInventory, SignIn},
};
use tauri::State;

pub(crate) struct PreflightState(
    pub(crate) Option<(Arc<Preflight>, Arc<dyn HostFolders>)>,
    pub(crate) Option<Arc<tauminus_app::SshHosts>>,
);
/// The outstanding filesystem checks at one time, across all requests.
const MAX_OUTSTANDING_CHECKS: usize = 4;

/// Filesystem checks of cached shells, bounded across requests. A check on a mount that stopped
/// answering holds its blocking thread until the mount answers; a request that gave up does not
/// free it. So a path with a check still outstanding is never submitted again (single flight),
/// and no more than a few checks are outstanding in total. Requests wait asynchronously for
/// paths and capacity, replenishing checks within their whole-list deadline. A path that still
/// has no answer at that deadline is unknown and is not offered in that request.
pub(crate) struct ShellChecks {
    in_flight: std::sync::Mutex<std::collections::HashSet<String>>,
    permits: Arc<tokio::sync::Semaphore>,
    changed: tokio::sync::Notify,
}

/// One outstanding check: its permit, and its path in the in-flight set until it ends.
struct Outstanding {
    checks: Arc<ShellChecks>,
    path: String,
    permit: Option<tokio::sync::OwnedSemaphorePermit>,
}

impl Drop for Outstanding {
    fn drop(&mut self) {
        self.checks
            .in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.path);
        drop(self.permit.take());
        self.checks.changed.notify_waiters();
    }
}

impl ShellChecks {
    pub(crate) fn new(cap: usize) -> Self {
        Self {
            in_flight: std::sync::Mutex::default(),
            permits: Arc::new(tokio::sync::Semaphore::new(cap)),
            changed: tokio::sync::Notify::new(),
        }
    }

    /// The checks that have not ended.
    #[cfg(test)]
    pub(crate) fn outstanding(&self) -> usize {
        self.in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    fn start(self: &Arc<Self>, path: &str) -> Option<Outstanding> {
        let mut in_flight = self
            .in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if in_flight.contains(path) {
            return None;
        }
        let permit = Arc::clone(&self.permits).try_acquire_owned().ok()?;
        in_flight.insert(path.to_owned());
        Some(Outstanding {
            checks: Arc::clone(self),
            path: path.to_owned(),
            permit: Some(permit),
        })
    }

    /// Whether each path is runnable: `false` for a path that is not, did not answer by
    /// `deadline`, or was not submitted. Each submitted check ends and frees its slot by itself.
    async fn run(
        self: &Arc<Self>,
        paths: Vec<String>,
        check: &Arc<dyn Fn(&str) -> bool + Send + Sync>,
        deadline: tokio::time::Instant,
    ) -> Vec<bool> {
        let mut pending = tokio::task::JoinSet::new();
        let mut runnable = vec![false; paths.len()];
        let mut remaining: std::collections::VecDeque<_> = paths.into_iter().enumerate().collect();
        loop {
            // Register before checking capacity, including slots held by another request.
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            let count = remaining.len();
            for _ in 0..count {
                let (index, path) = remaining.pop_front().expect("queued path");
                let Some(slot) = self.start(&path) else {
                    remaining.push_back((index, path));
                    continue;
                };
                let check = Arc::clone(check);
                pending.spawn_blocking(move || {
                    let answer = check(&slot.path);
                    drop(slot);
                    (index, answer)
                });
            }
            if remaining.is_empty() && pending.is_empty() {
                break;
            }
            tokio::select! {
                done = pending.join_next(), if !pending.is_empty() => {
                    if let Some(Ok((index, true))) = done {
                        runnable[index] = true;
                    }
                }
                () = &mut changed => {}
                () = tokio::time::sleep_until(deadline) => break,
            }
        }
        // What did not answer in time is not offered; its thread ends when its check does.
        pending.detach_all();
        runnable
    }
}

/// The whole list of cached shells is checked within this budget at launch.
const LAUNCH_CHECK_BUDGET: Duration = Duration::from_millis(500);

/// Whether `path` is an existing, executable file on this computer.
fn runnable_here(path: &str) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| {
        #[cfg(unix)]
        let executable = {
            use std::os::unix::fs::PermissionsExt;
            meta.permissions().mode() & 0o111 != 0
        };
        #[cfg(not(unix))]
        let executable = true;
        meta.is_file() && executable
    })
}

impl PreflightState {
    pub(crate) fn ready(&self) -> Result<&(Arc<Preflight>, Arc<dyn HostFolders>), CommandError> {
        self.0.as_ref().ok_or_else(|| {
            CommandError::new(ErrorCode::StoreFailed, "host inventory is unavailable")
        })
    }
}
/// What a terminal launch takes from the inventory. Inventory problems never reach
/// the launch: only the inventory commands report them, and a launch the inventory
/// cannot answer for uses the discovery it had before the inventory existed.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LocalChoice<'a> {
    /// No usable shell facts: use the native discovery and the requested path as given.
    Native,
    Shell(&'a Discovery),
    /// The inventory lists shells and none matches the request.
    Refused,
}

/// Shells a launch may use: facts from a check that succeeded, or the last known
/// facts of a check that failed. Empty facts are never a usable answer.
pub(crate) fn usable_shells(inventory: &HostInventory) -> Vec<&Discovery> {
    inventory.launch_shells()
}

pub(crate) fn local_choice<'a>(
    inventory: &'a HostInventory,
    requested: Option<&str>,
) -> LocalChoice<'a> {
    let shells = usable_shells(inventory);
    if shells.is_empty() {
        return LocalChoice::Native;
    }
    if let Some(path) = requested {
        return shells
            .iter()
            .copied()
            .find(|s| s.path == path)
            .map_or(LocalChoice::Refused, LocalChoice::Shell);
    }
    inventory
        .default_launch()
        .map_or(LocalChoice::Native, LocalChoice::Shell)
}

impl PreflightState {
    /// The inventory of This computer for a launch, or `None` when it is unavailable
    /// or unreadable (corrupt, or written by a newer version).
    pub(crate) async fn local_for_launch(&self) -> Option<HostInventory> {
        static CHECKS: std::sync::LazyLock<Arc<ShellChecks>> =
            std::sync::LazyLock::new(|| Arc::new(ShellChecks::new(MAX_OUTSTANDING_CHECKS)));
        self.local_for_launch_with(&CHECKS, Arc::new(runnable_here), LAUNCH_CHECK_BUDGET)
            .await
    }

    /// As [`Self::local_for_launch`], with the check pool, the filesystem check and the time
    /// budget given. A cached shell is offered only while it is still an executable file here,
    /// and only when its check answers within the one budget of the whole list.
    pub(crate) async fn local_for_launch_with(
        &self,
        checks: &Arc<ShellChecks>,
        check: Arc<dyn Fn(&str) -> bool + Send + Sync>,
        budget: Duration,
    ) -> Option<HostInventory> {
        let mut inventory = self
            .0
            .as_ref()?
            .0
            .inventory_get(&HostRef::Local)
            .await
            .ok()?;
        let deadline = tokio::time::Instant::now() + budget;
        for probe in inventory.probes.iter_mut().filter(|p| p.group == "shells") {
            let paths: Vec<String> = probe.data.iter().map(|s| s.path.clone()).collect();
            let mut runnable = checks.run(paths, &check, deadline).await.into_iter();
            probe.data.retain(|_| runnable.next().unwrap_or(false));
        }
        Some(inventory)
    }

    /// The shell a saved host's next terminal starts, when its inventory names one
    /// that is valid for the login in use. Any inventory problem answers `None`.
    pub(crate) async fn saved_shell(
        &self,
        login: &tauminus_app::Login,
    ) -> Option<(String, Vec<String>)> {
        let inventory = self
            .0
            .as_ref()?
            .0
            .inventory_get(&HostRef::Saved(login.host.clone()))
            .await
            .ok()?;
        if inventory.host_binding.as_deref() != Some(&tauminus_app::preflight::login_binding(login))
        {
            return None;
        }
        let shell = inventory.shell(inventory.default_shell.as_deref()?)?;
        Some((shell.path.clone(), shell.args.clone()))
    }
}

#[derive(Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InventoryView {
    probes: Vec<ProbeView>,
    default_shell: Option<String>,
    tmux_control: CapabilityView,
    herdr_background_sessions: CapabilityView,
}
#[derive(Serialize, Type)]
#[serde(rename_all = "camelCase")]
struct ProbeView {
    group: String,
    status: String,
    reason: Option<String>,
    checked_ms: f64,
    observed_ms: Option<f64>,
    data: Vec<DiscoveryView>,
}
#[derive(Serialize, Type)]
#[serde(rename_all = "camelCase")]
struct DiscoveryView {
    name: String,
    path: String,
    version: Option<String>,
    signed_in: String,
    login: bool,
    args: Vec<String>,
    observed_ms: Option<f64>,
}
#[derive(Serialize, Type)]
#[serde(rename_all = "camelCase")]
struct CapabilityView {
    enabled: bool,
    needs_update: bool,
    reason: Option<String>,
}
impl From<tauminus_domain::preflight::Capability> for CapabilityView {
    fn from(capability: tauminus_domain::preflight::Capability) -> Self {
        Self {
            enabled: capability.enabled,
            needs_update: capability.needs_update,
            reason: capability.reason,
        }
    }
}
impl From<HostInventory> for InventoryView {
    fn from(inventory: HostInventory) -> Self {
        Self {
            tmux_control: inventory.tmux_control().into(),
            herdr_background_sessions: inventory.herdr_background_sessions().into(),
            default_shell: inventory
                .default_shell
                .filter(|path| tauminus_domain::preflight::can_host_terminal(path)),
            probes: inventory
                .probes
                .into_iter()
                .map(|p| {
                    let p_group = p.group.clone();
                    (p, p_group)
                })
                .map(|(p, p_group)| ProbeView {
                    group: p.group,
                    status: match p.status {
                        CheckStatus::Found => "found",
                        CheckStatus::NotFound => "notFound",
                        CheckStatus::Unsupported => "unsupported",
                        CheckStatus::Failed => "failed",
                    }
                    .into(),
                    reason: p.reason,
                    checked_ms: timestamp(p.checked_ms),
                    observed_ms: p.observed_ms.map(timestamp),
                    data: p
                        .data
                        .into_iter()
                        // Settings lists the shells a terminal can run, never a program
                        // that exits at once.
                        .filter(|d| {
                            p_group != "shells"
                                || tauminus_domain::preflight::can_host_terminal(&d.path)
                        })
                        .map(|d| DiscoveryView {
                            name: d.name,
                            path: d.path,
                            version: d.version,
                            signed_in: match d.signed_in {
                                SignIn::Unknown => "unknown",
                                SignIn::SignedIn => "signedIn",
                                SignIn::SignedOut => "signedOut",
                            }
                            .into(),
                            login: d.login,
                            args: d.args,
                            observed_ms: d.observed_ms.map(timestamp),
                        })
                        .collect(),
                })
                .collect(),
        }
    }
}
#[expect(
    clippy::cast_precision_loss,
    reason = "Unix milliseconds fit JavaScript Date's numeric representation"
)]
fn timestamp(value: i64) -> f64 {
    value as f64
}

fn host(id: Option<String>) -> Result<HostRef, CommandError> {
    id.map_or(Ok(HostRef::Local), |id| {
        HostId::parse(&id)
            .map(HostRef::Saved)
            .map_err(|e| CommandError::new(ErrorCode::InvalidArgument, e.to_string()))
    })
}
fn error(e: impl std::fmt::Display) -> CommandError {
    CommandError::new(ErrorCode::StoreFailed, e.to_string())
}
fn now() -> i64 {
    use tauminus_app::ports::Clock;
    i64::try_from(tauminus_app::ports::SystemClock.unix_ms()).unwrap_or(i64::MAX)
}
#[tauri::command]
#[specta::specta]
pub(crate) async fn inventory_get(
    state: State<'_, PreflightState>,
    host_id: Option<String>,
) -> Result<InventoryView, CommandError> {
    state
        .ready()?
        .0
        .inventory_get(&host(host_id)?)
        .await
        .map(Into::into)
        .map_err(error)
}
#[tauri::command]
#[specta::specta]
pub(crate) async fn preflight_run(
    state: State<'_, PreflightState>,
    host_id: Option<String>,
) -> Result<InventoryView, CommandError> {
    let (preflight, folders) = state.ready()?;
    let host = host(host_id)?;
    // Only this explicit command may acquire a no-prompt foreground lease.
    let lease = if matches!(host, HostRef::Saved(_)) {
        let access = state
            .1
            .as_ref()
            .ok_or_else(|| error("SSH access unavailable"))?;
        match access.preflight_lease(&host).await {
            Ok(lease) => Some(lease),
            Err(failure) => {
                // The binding of the login this very attempt resolved; none when it did not.
                let attempted = failure
                    .binding
                    .ok_or_else(|| failure.reason.message().to_owned());
                return preflight
                    .failed(&host, failure.reason, now(), attempted.map(Some))
                    .await
                    .map(Into::into)
                    .map_err(error);
            }
        }
    } else {
        None
    };
    let result = if let Some(lease) = lease {
        preflight
            .run_with(
                &host,
                lease.family,
                now(),
                Some(lease.binding.clone()),
                &lease,
            )
            .await
    } else {
        match folders.family_live(&host).await {
            Ok(family) => preflight.run_bound(&host, family, now(), None).await,
            Err(_) => {
                preflight
                    .failed(&host, Reason::Unreachable, now(), Ok(None))
                    .await
            }
        }
    };
    result.map(Into::into).map_err(error)
}
#[tauri::command]
#[specta::specta]
pub(crate) async fn host_default_shell_set(
    state: State<'_, PreflightState>,
    host_id: Option<String>,
    path: String,
) -> Result<InventoryView, CommandError> {
    state
        .ready()?
        .0
        .set_default_shell(&host(host_id)?, &path, now())
        .await
        .map(Into::into)
        .map_err(error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tauminus_app::ports::{BoxFuture, ExecError, ExecOutput, ExecRequest, HostExec};
    use tauminus_app::preflight::HostBindings;
    use tauminus_app::preflight::InventoryStore;
    use tauminus_app::state::{InventoryCacheRecord, MemoryStateStore, StateStore};
    use tauminus_domain::preflight::ProbeResult;

    struct NoExec;
    impl HostExec for NoExec {
        fn run<'a>(
            &'a self,
            _: &'a HostRef,
            _: ExecRequest,
        ) -> BoxFuture<'a, Result<ExecOutput, ExecError>> {
            Box::pin(async { Err(ExecError::Spawn("no exec in this test".into())) })
        }
    }
    struct NoFolders;
    impl HostFolders for NoFolders {
        fn family<'a>(
            &'a self,
            _: &'a HostRef,
        ) -> BoxFuture<'a, Result<tauminus_domain::OsFamily, tauminus_app::ports::FolderProblem>>
        {
            Box::pin(async { Ok(tauminus_domain::OsFamily::Posix) })
        }
        fn probe<'a>(
            &'a self,
            _: &'a HostRef,
            _: &'a tauminus_domain::HostPath,
        ) -> BoxFuture<'a, Result<(), tauminus_app::ports::FolderProblem>> {
            Box::pin(async { Ok(()) })
        }
        fn home<'a>(
            &'a self,
            _: &'a HostRef,
        ) -> BoxFuture<'a, Result<tauminus_domain::HostPath, tauminus_app::ports::FolderProblem>>
        {
            Box::pin(async {
                Err(tauminus_app::ports::FolderProblem::Unreadable(
                    "no folders in this test".into(),
                ))
            })
        }
        fn list<'a>(
            &'a self,
            _: &'a HostRef,
            _: &'a tauminus_domain::HostPath,
        ) -> BoxFuture<
            'a,
            Result<tauminus_app::ports::FolderScan, tauminus_app::ports::FolderProblem>,
        > {
            Box::pin(async {
                Err(tauminus_app::ports::FolderProblem::Unreadable(
                    "no folders in this test".into(),
                ))
            })
        }
    }
    struct Bound(Option<String>);
    impl HostBindings for Bound {
        fn current<'a>(&'a self, _: &'a HostRef) -> BoxFuture<'a, Result<Option<String>, String>> {
            Box::pin(async { Ok(self.0.clone()) })
        }
    }
    fn login() -> tauminus_app::Login {
        use tauminus_domain::{AuthOptions, Endpoint, HostName, Route, SshTarget, UserName};
        tauminus_app::Login::new(
            HostId::parse("web").unwrap(),
            SshTarget::new(
                Endpoint::new(
                    UserName::parse("ops").unwrap(),
                    HostName::parse("host.test").unwrap(),
                    22,
                )
                .unwrap(),
                vec![],
                Route::Direct,
                AuthOptions::default(),
            )
            .unwrap(),
            None,
            Arc::default(),
        )
    }
    fn state_over(state: &Arc<MemoryStateStore>, binding: Option<String>) -> PreflightState {
        let preflight = Preflight::new(
            Arc::new(NoExec),
            Arc::new(tauminus_store::preflight::StateInventory::new(
                Arc::clone(state) as Arc<dyn StateStore>,
            )),
            Arc::new(Bound(binding)),
        );
        PreflightState(
            Some((
                Arc::new(preflight),
                Arc::new(NoFolders) as Arc<dyn HostFolders>,
            )),
            None,
        )
    }
    async fn write(state: &MemoryStateStore, key: &str, payload: &str) {
        state
            .put_inventory(
                key.into(),
                InventoryCacheRecord {
                    payload: payload.into(),
                    fetched_ms: 1,
                },
            )
            .await
            .unwrap();
    }
    const CORRUPT: &str = "{not json";
    const NEWER: &str = r#"{"version":2,"default_shell":"/bin/zsh","probes":[]}"#;

    fn shell(path: &str, login: bool) -> Discovery {
        Discovery {
            name: path.rsplit('/').next().unwrap().into(),
            path: path.into(),
            version: None,
            signed_in: SignIn::Unknown,
            login,
            args: vec!["-l".into()],
            observed_ms: None,
        }
    }
    fn inventory(
        status: CheckStatus,
        data: Vec<Discovery>,
        default: Option<&str>,
    ) -> HostInventory {
        HostInventory {
            tmux_package: None,
            agent_sources: std::collections::BTreeMap::new(),
            probes: vec![ProbeResult {
                group: "shells".into(),
                status,
                reason: None,
                checked_ms: 1,
                observed_ms: Some(1),
                data,
            }],
            default_shell: default.map(Into::into),
            host_binding: None,
        }
    }

    #[tokio::test]
    async fn an_unreadable_local_inventory_leaves_the_launch_to_native_discovery() {
        for payload in [CORRUPT, NEWER] {
            let memory = Arc::new(MemoryStateStore::default());
            write(&memory, "local", payload).await;
            let state = state_over(&memory, None);
            assert!(state.local_for_launch().await.is_none(), "{payload}");
            // The inventory commands still say what is wrong.
            assert!(
                state
                    .ready()
                    .unwrap()
                    .0
                    .inventory_get(&HostRef::Local)
                    .await
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn an_unreadable_saved_host_inventory_leaves_the_launch_unchanged() {
        let login = login();
        let binding = tauminus_app::preflight::login_binding(&login);
        for payload in [CORRUPT, NEWER] {
            let memory = Arc::new(MemoryStateStore::default());
            write(&memory, "ssh:web", payload).await;
            let state = state_over(&memory, Some(binding.clone()));
            assert_eq!(state.saved_shell(&login).await, None, "{payload}");
        }
    }

    #[tokio::test]
    async fn a_saved_host_launches_its_default_shell_only_under_the_same_login() {
        let login = login();
        let binding = tauminus_app::preflight::login_binding(&login);
        let memory = Arc::new(MemoryStateStore::default());
        let mut stored = inventory(
            CheckStatus::Found,
            vec![shell("/bin/zsh", true)],
            Some("/bin/zsh"),
        );
        stored.host_binding = Some(binding.clone());
        tauminus_store::preflight::StateInventory::new(Arc::clone(&memory) as Arc<dyn StateStore>)
            .put(&HostRef::Saved(login.host.clone()), &stored, 1)
            .await
            .unwrap();
        let state = state_over(&memory, Some(binding));
        assert_eq!(
            state.saved_shell(&login).await,
            Some(("/bin/zsh".into(), vec!["-l".into()]))
        );
        let repointed = state_over(&memory, Some("another-endpoint".into()));
        assert_eq!(repointed.saved_shell(&login).await, None);
    }

    #[test]
    fn a_failed_first_check_keeps_the_native_launcher_choices() {
        let failed = inventory(CheckStatus::Failed, vec![], None);
        assert_eq!(local_choice(&failed, None), LocalChoice::Native);
        assert_eq!(local_choice(&failed, Some("/bin/sh")), LocalChoice::Native);
        assert!(crate::commands::inventory_shell_views(&failed).is_empty());
        let missing = inventory(CheckStatus::NotFound, vec![], None);
        assert_eq!(local_choice(&missing, None), LocalChoice::Native);
        assert!(crate::commands::inventory_shell_views(&missing).is_empty());
        assert_eq!(
            local_choice(&HostInventory::default(), None),
            LocalChoice::Native
        );
    }

    #[test]
    fn the_inventory_picks_the_requested_then_default_then_login_shell() {
        let shells = vec![shell("/bin/bash", true), shell("/bin/zsh", false)];
        let found = inventory(CheckStatus::Found, shells.clone(), Some("/bin/zsh"));
        let path = |choice: LocalChoice| match choice {
            LocalChoice::Shell(s) => s.path.clone(),
            other => format!("{other:?}"),
        };
        assert_eq!(path(local_choice(&found, None)), "/bin/zsh");
        assert_eq!(path(local_choice(&found, Some("/bin/bash"))), "/bin/bash");
        assert_eq!(local_choice(&found, Some("/tmp/x")), LocalChoice::Refused);
        let stale = inventory(CheckStatus::Found, shells.clone(), Some("/bin/gone"));
        assert_eq!(path(local_choice(&stale, None)), "/bin/bash");
        let views = crate::commands::inventory_shell_views(&found);
        assert_eq!(views[0].path, "/bin/zsh");
        assert!(views[0].default && !views[1].default);
        let last_known = inventory(CheckStatus::Failed, shells, Some("/bin/zsh"));
        assert_eq!(path(local_choice(&last_known, None)), "/bin/zsh");
    }

    #[test]
    fn a_non_interactive_entry_is_never_a_launch_choice_and_a_saved_one_is_ignored() {
        let shells = vec![
            shell("/usr/sbin/nologin", true),
            shell("/bin/false", false),
            shell("/bin/bash", false),
        ];
        // Saved earlier as the default, and also the login shell.
        let stored = inventory(CheckStatus::Found, shells, Some("/bin/false"));
        let path = |choice: LocalChoice| match choice {
            LocalChoice::Shell(s) => s.path.clone(),
            other => format!("{other:?}"),
        };
        assert_eq!(path(local_choice(&stored, None)), "/bin/bash");
        assert_eq!(
            local_choice(&stored, Some("/bin/false")),
            LocalChoice::Refused
        );
        let views = crate::commands::inventory_shell_views(&stored);
        assert_eq!(
            views.iter().map(|v| v.path.as_str()).collect::<Vec<_>>(),
            ["/bin/bash"]
        );
        assert!(views[0].default);
        let shown = InventoryView::from(stored);
        assert!(shown.default_shell.is_none());
        let listed = &shown
            .probes
            .iter()
            .find(|p| p.group == "shells")
            .unwrap()
            .data;
        assert_eq!(listed.len(), 1);
    }

    #[tokio::test]
    async fn a_saved_non_interactive_default_leaves_a_saved_host_launch_unchanged() {
        let login = login();
        let binding = tauminus_app::preflight::login_binding(&login);
        let memory = Arc::new(MemoryStateStore::default());
        let mut stored = inventory(
            CheckStatus::Found,
            vec![shell("/usr/sbin/nologin", true)],
            Some("/usr/sbin/nologin"),
        );
        stored.host_binding = Some(binding.clone());
        tauminus_store::preflight::StateInventory::new(Arc::clone(&memory) as Arc<dyn StateStore>)
            .put(&HostRef::Saved(login.host.clone()), &stored, 1)
            .await
            .unwrap();
        let state = state_over(&memory, Some(binding));
        assert_eq!(state.saved_shell(&login).await, None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_cached_shell_that_is_gone_is_not_offered_at_launch() {
        let memory = Arc::new(MemoryStateStore::default());
        let mut stored = inventory(
            CheckStatus::Found,
            vec![shell("/opt/removed/zsh", true), shell("/bin/sh", false)],
            Some("/opt/removed/zsh"),
        );
        stored.host_binding = None;
        tauminus_store::preflight::StateInventory::new(Arc::clone(&memory) as Arc<dyn StateStore>)
            .put(&HostRef::Local, &stored, 1)
            .await
            .unwrap();
        let state = state_over(&memory, None);
        let launch = state.local_for_launch().await.unwrap();
        assert_eq!(
            launch.default_launch().map(|s| s.path.as_str()),
            Some("/bin/sh"),
            "the removed login shell and the default that named it are skipped"
        );
        let views = crate::commands::inventory_shell_views(&launch);
        assert_eq!(views.len(), 1);
        // The stored inventory itself is not rewritten by a launch.
        let kept = state
            .ready()
            .unwrap()
            .0
            .inventory_get(&HostRef::Local)
            .await
            .unwrap();
        assert!(kept.shell("/opt/removed/zsh").is_some());
    }

    /// A path on an unavailable mount blocks its check. The launcher still answers within the
    /// budget, with the healthy shells only.
    #[tokio::test]
    async fn a_blocked_filesystem_check_does_not_stall_the_launcher() {
        let memory = Arc::new(MemoryStateStore::default());
        let mut stored = inventory(
            CheckStatus::Found,
            vec![shell("/mnt/dead/zsh", true), shell("/bin/sh", false)],
            Some("/mnt/dead/zsh"),
        );
        stored.host_binding = None;
        tauminus_store::preflight::StateInventory::new(Arc::clone(&memory) as Arc<dyn StateStore>)
            .put(&HostRef::Local, &stored, 1)
            .await
            .unwrap();
        let state = state_over(&memory, None);
        let checks = Arc::new(ShellChecks::new(4));
        // A check on an unavailable mount blocks until it is released or five seconds pass.
        let (release, blocked) = std::sync::mpsc::channel::<()>();
        let blocked = std::sync::Mutex::new(blocked);
        let submitted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&submitted);
        let check: Arc<dyn Fn(&str) -> bool + Send + Sync> = Arc::new(move |path: &str| {
            if path.starts_with("/mnt/dead") {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let _ = blocked
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .recv_timeout(Duration::from_secs(5));
            }
            true
        });
        // Twenty-five launches while the one path stays blocked: it is submitted once, and
        // every launch answers within the bound with /bin/sh.
        for launch_number in 0..25 {
            let started = std::time::Instant::now();
            let launch = state
                .local_for_launch_with(&checks, Arc::clone(&check), Duration::from_millis(100))
                .await
                .unwrap();
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "launch {launch_number} waited: {:?}",
                started.elapsed()
            );
            assert_eq!(
                launch.default_launch().map(|s| s.path.as_str()),
                Some("/bin/sh")
            );
            assert_eq!(crate::commands::inventory_shell_views(&launch).len(), 1);
        }
        assert_eq!(submitted.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(checks.outstanding(), 1);
        // When the blocked check finishes, the path is checked again on the next request.
        drop(release);
        let freed = tokio::time::timeout(Duration::from_secs(3), async {
            while checks.outstanding() > 0 {
                tokio::task::yield_now().await;
            }
        })
        .await;
        assert!(freed.is_ok(), "the blocked check never freed its slot");
        let launch = state
            .local_for_launch_with(&checks, Arc::clone(&check), Duration::from_millis(500))
            .await
            .unwrap();
        assert_eq!(submitted.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert!(
            launch.shell("/mnt/dead/zsh").is_some(),
            "checked again, and answering now"
        );
    }

    #[tokio::test]
    async fn healthy_shells_beyond_the_pool_cap_keep_the_saved_default() {
        let memory = Arc::new(MemoryStateStore::default());
        let paths: Vec<_> = (0..12).map(|i| format!("/bin/shell{i}")).collect();
        let stored = inventory(
            CheckStatus::Found,
            paths.iter().map(|path| shell(path, false)).collect(),
            Some(&paths[11]),
        );
        tauminus_store::preflight::StateInventory::new(Arc::clone(&memory) as Arc<dyn StateStore>)
            .put(&HostRef::Local, &stored, 1)
            .await
            .unwrap();
        let state = state_over(&memory, None);
        let checks = Arc::new(ShellChecks::new(4));
        let check: Arc<dyn Fn(&str) -> bool + Send + Sync> = Arc::new(|_| true);
        let launch = state
            .local_for_launch_with(&checks, check, Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(launch.launch_shells().len(), paths.len());
        assert_eq!(
            launch.default_launch().map(|s| s.path.as_str()),
            Some(paths[11].as_str())
        );
        assert_eq!(checks.outstanding(), 0);
    }

    #[tokio::test]
    async fn simultaneous_requests_keep_their_shared_healthy_shell() {
        let checks = Arc::new(ShellChecks::new(4));
        let active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&active);
        let (started, entered) = tokio::sync::oneshot::channel();
        let started = std::sync::Mutex::new(Some(started));
        let (release, blocked) = std::sync::mpsc::channel();
        let blocked = std::sync::Mutex::new(blocked);
        let check: Arc<dyn Fn(&str) -> bool + Send + Sync> = Arc::new(move |_| {
            assert_eq!(counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst), 0);
            if let Some(started) = started.lock().unwrap().take() {
                started.send(()).unwrap();
                blocked
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(2))
                    .unwrap();
            }
            counter.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            true
        });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let (first, second, ()) = tokio::join!(
            checks.run(vec!["/bin/shared".into()], &check, deadline),
            checks.run(vec!["/bin/shared".into()], &check, deadline),
            async {
                entered.await.unwrap();
                // Both requests have polled while the first check owns this path.
                tokio::task::yield_now().await;
                release.send(()).unwrap();
            },
        );
        assert_eq!(first, vec![true]);
        assert_eq!(second, vec![true]);
        assert_eq!(active.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// Several blocked paths cannot take more than the cap of the shared pool.
    #[tokio::test]
    async fn blocked_checks_are_capped_across_paths() {
        let checks = Arc::new(ShellChecks::new(3));
        let (release, blocked) = std::sync::mpsc::channel::<()>();
        let blocked = std::sync::Mutex::new(blocked);
        let submitted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&submitted);
        let check: Arc<dyn Fn(&str) -> bool + Send + Sync> = Arc::new(move |_: &str| {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let _ = blocked
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .recv_timeout(Duration::from_secs(5));
            true
        });
        let paths: Vec<String> = (0..8).map(|i| format!("/mnt/dead/s{i}")).collect();
        let deadline = tokio::time::Instant::now() + Duration::from_millis(100);
        let answers = checks.run(paths, &check, deadline).await;
        assert!(answers.iter().all(|a| !a));
        assert_eq!(checks.outstanding(), 3);
        drop(release);
    }
}
