// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Explicit host dependency checks and update reviews (spec 22.3).

use super::*;
use crate::inventory::{MAX_OUTPUT, RuntimeState};
use crate::ports::ExecRequest;
use crate::state::StateError;
use tauminus_domain::preflight::TmuxPackage;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Update {
    pub(super) installed: String,
    pub(super) candidate: String,
    pub(super) sessions: Vec<String>,
    // A newly created session with the same name still requires another review.
    identities: Vec<(String, String, u64)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DependencyStatus {
    NotInstalled,
    UpToDate,
    UpdateAvailable,
    Unsupported,
    Unknown,
    CheckFailed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DependencyAction {
    Install,
    Update,
}

#[derive(Debug, PartialEq, Eq)]
pub struct HostDependency {
    pub id: &'static str,
    pub status: DependencyStatus,
    pub version: Option<String>,
    pub available_version: Option<String>,
    pub source: Option<String>,
    pub permission: Option<String>,
    pub compatibility: Option<String>,
    pub reason: Option<String>,
    pub instructions: Option<String>,
    pub checked_ms: Option<i64>,
    pub action: Option<DependencyAction>,
}

pub fn dependencies(inventory: &HostInventory) -> Vec<HostDependency> {
    ["tmux", "herdr", "claude", "codex", "opencode", "gemini"]
        .map(|id| dependency(inventory, id))
        .into()
}

fn dependency(inventory: &HostInventory, id: &'static str) -> HostDependency {
    use DependencyStatus as S;
    let runtime = matches!(id, "tmux" | "herdr");
    let name = if id == "herdr" { "herdr-core" } else { id };
    let probe = inventory.probe(if runtime { "runtimes" } else { id });
    let binary = probe.and_then(|p| p.data.iter().find(|d| d.name == name));
    let version = binary.and_then(|d| d.version.clone());
    let status = match probe.map(|p| p.status) {
        Some(CheckStatus::Failed) => S::CheckFailed,
        Some(CheckStatus::Unsupported) => S::Unsupported,
        Some(CheckStatus::NotFound | CheckStatus::Found) if binary.is_none() => S::NotInstalled,
        _ => S::Unknown,
    };
    let mut row = HostDependency {
        id, status, version, available_version: None, permission: None,
        source: binary.map(|d| d.path.clone()), reason: probe.and_then(|p| p.reason.clone()),
        checked_ms: probe.map(|p| p.checked_ms), compatibility: None, action: None,
        instructions: Some(match id {
            "tmux" => MANUAL_GENERIC, "herdr" => MANUAL_HERDR,
            "claude" => "Check the Claude Code installation method on this host. Follow the matching update instructions at https://code.claude.com/docs/en/setup.",
            "codex" => "Check how Codex CLI was installed on this host. Follow the matching instructions at https://developers.openai.com/codex/cli/.",
            "opencode" => "Check the OpenCode installation method on this host, then follow its instructions at https://opencode.ai/docs/.",
            _ => "Use the Gemini CLI instructions for the installation method on this host at https://geminicli.com/docs/get-started/installation/.",
        }.to_owned()),
    };
    if id != "tmux" {
        if id == "herdr" {
            row.compatibility =
                Some("Requires Herdr core protocol generation 1, version 0.1.22 or later.".into());
            if binary.is_some() && !matches!(status, S::CheckFailed) {
                row.status = S::Unsupported;
                row.reason = Some(Refusal::HerdrUnsupported.message().into());
            }
        } else if let Some((_, manager)) = inventory
            .agent_sources
            .get(id)
            .filter(|(path, _)| binary.is_some_and(|d| d.path == *path))
        {
            row.source = Some(manager.clone());
            row.instructions = Some(format!(
                "Use the {} that provides {} on this host. {}",
                manager,
                name,
                row.instructions.as_deref().unwrap_or("")
            ));
        } else if status == S::Unknown && binary.is_some() {
            row.source = row.source.map(|path| format!("Unknown source ({path})"));
            row.reason =
                Some("The executable was found. Its update method has not been verified.".into());
        }
        return row;
    }
    tmux_dependency(inventory, row)
}

fn tmux_dependency(inventory: &HostInventory, mut row: HostDependency) -> HostDependency {
    use DependencyStatus as S;
    let mut status = row.status;
    let probe = inventory.probe("runtimes");
    let installed = probe.is_some_and(|p| p.data.iter().any(|d| d.name == "tmux"));
    row.compatibility = match verdict(inventory) {
        Verified::Current(_) => Some("Meets tmux 3.2 minimum.".into()),
        Verified::TooOld(_) => Some("Control mode requires tmux 3.2 or later.".into()),
        _ => Some("Control mode requires tmux 3.2 or later; compatibility unverified.".into()),
    };
    let Some(package) = &inventory.tmux_package else {
        return row;
    };
    row.source = package.source.clone().or(row.source);
    row.permission.clone_from(&package.permission);
    row.available_version.clone_from(&package.candidate);
    row.instructions = package.instructions.clone().or(row.instructions);
    row.checked_ms = row.checked_ms.max(Some(package.checked_ms));
    let package_current = probe.is_some_and(|p| p.checked_ms == package.checked_ms);
    if !package_current && !package.failed && status != S::CheckFailed {
        // An ordinary preflight observed the binary again without querying the manager.
        // Its newer timestamp cannot make the old manager, authority or candidate current.
        row.checked_ms = Some(package.checked_ms);
        row.reason = Some(
            "Check dependencies again to verify the package source and available version.".into(),
        );
    }
    if package.failed || status == S::CheckFailed {
        if row.version.is_none() {
            row.version.clone_from(&package.last_version);
        }
        status = S::CheckFailed;
        row.reason = row.reason.or_else(|| package.reason.clone());
    } else if package_current {
        row.reason.clone_from(&package.reason);
        if installed {
            status = match package.newer {
                Some(true) => S::UpdateAvailable,
                Some(false) if matches!(verdict(inventory), Verified::TooOld(_)) => S::Unsupported,
                Some(false) if matches!(verdict(inventory), Verified::Current(_)) => S::UpToDate,
                _ if package.reason.is_some() => S::Unsupported,
                _ => S::Unknown,
            };
        }
        if package.reason.is_none() {
            row.action = match status {
                S::NotInstalled => Some(DependencyAction::Install),
                S::UpdateAvailable => Some(DependencyAction::Update),
                _ => None,
            };
        }
    }
    row.status = status;
    if let Some(server) = &package.server_version {
        show_server(&mut row, server);
    }
    row
}

fn show_server(row: &mut HostDependency, server: &str) {
    let binary = row.version.as_deref().unwrap_or("unknown");
    row.compatibility = Some(format!(
        "Installed tmux {binary}. Running server {server}. Control mode requires tmux 3.2 or later."
    ));
    if TmuxVersion::parse(server).is_some_and(|v| v < TmuxVersion::MIN)
        && row.status == DependencyStatus::UpToDate
    {
        row.status = DependencyStatus::Unsupported;
        row.reason = Some("The package is current. The running server predates tmux 3.2; its sessions are still active.".into());
    }
}

fn checks_candidate(manager: PackageManager) -> bool {
    matches!(
        manager,
        PackageManager::Apt | PackageManager::Dnf | PackageManager::Yum | PackageManager::Zypper
    )
}

pub(super) fn update_instructions(facts: &HostFacts) -> &'static str {
    if facts.bad_path || facts.tmux.iter().any(|copy| !copy.owned) {
        return "Use the installer or package source that supplied this tmux binary.";
    }
    match facts::pick_manager(facts).map(|(manager, _)| manager) {
        Ok(PackageManager::Apt) => {
            "With the host administrator's permission, run apt-get update followed by apt-get install --only-upgrade tmux."
        }
        Ok(PackageManager::Dnf) => "Run dnf upgrade tmux with the host administrator's permission.",
        Ok(PackageManager::Yum) => "Run yum upgrade tmux with the host administrator's permission.",
        Ok(PackageManager::Zypper) => {
            "Run zypper update tmux with the host administrator's permission."
        }
        Ok(PackageManager::Pacman) => {
            "Update tmux as part of the host's normal full Arch Linux upgrade."
        }
        _ => "Update tmux through its original install source on this host.",
    }
}

fn package_facts(facts: &HostFacts, at: i64) -> TmuxPackage {
    let chosen = facts::pick_manager(facts).ok().map(|(m, _)| m);
    let manual = facts.tmux.iter().any(|t| !t.owned) || facts.bad_path;
    let packaged = chosen.is_some_and(checks_candidate)
        && !manual
        && facts.tmux.len() == 1
        && matches!(facts.tmux[0].path.as_str(), "/bin/tmux" | "/usr/bin/tmux")
        && facts.installed.is_some();
    let refusal = decide(facts, InstallRuntime::Tmux, false).err();
    let reason = refusal.map(|r| r.message().to_owned()).or_else(|| {
        (!facts.tmux.is_empty() && (!packaged || facts.newer.is_none())).then(||
            "No verified package update method and candidate are available for this installation.".into())
    });
    TmuxPackage {
        last_version: None,
        server_version: None,
        source: if manual {
            Some("Manual installation".into())
        } else if packaged || facts.tmux.is_empty() {
            chosen.map(|m| m.program().to_owned())
        } else {
            None
        },
        permission: chosen.map(|_| "Root or passwordless sudo".into()),
        candidate: (packaged || facts.tmux.is_empty())
            .then(|| facts.candidate.clone())
            .flatten(),
        installed: packaged.then(|| facts.installed.clone()).flatten(),
        newer: packaged.then_some(facts.newer).flatten(),
        instructions: Some(
            if !facts.tmux.is_empty() || manual {
                update_instructions(facts)
            } else {
                facts::manual_for(facts).unwrap_or(MANUAL_GENERIC)
            }
            .to_owned(),
        ),
        reason,
        failed: false,
        checked_ms: at,
    }
}

pub(super) fn record_package(
    inventory: &mut HostInventory,
    result: &Result<HostFacts, Refusal>,
    at: i64,
) {
    match result {
        Ok(facts) => {
            for id in ["claude", "codex", "opencode", "gemini"] {
                if inventory
                    .probe(id)
                    .is_some_and(|p| matches!(p.status, CheckStatus::Found | CheckStatus::NotFound))
                {
                    if let Some(source) = facts.agent_sources.get(id) {
                        inventory
                            .agent_sources
                            .insert(id.to_owned(), source.clone());
                    } else {
                        inventory.agent_sources.remove(id);
                    }
                }
            }
            if inventory
                .probe("runtimes")
                .is_some_and(|p| p.status == CheckStatus::Failed)
            {
                let package = inventory
                    .tmux_package
                    .get_or_insert_with(TmuxPackage::default);
                package.failed = true;
                package.checked_ms = at;
            } else {
                let mut package = package_facts(facts, at);
                // A known package installation with a broken/unreadable policy cache is a
                // failed check. Keep the last package facts along with the executable facts.
                if facts::pick_manager(facts).is_ok_and(|(m, _)| checks_candidate(m))
                    && facts.tmux.len() == 1
                    && facts.tmux[0].owned
                    && facts.candidate.is_none()
                {
                    package = inventory.tmux_package.clone().unwrap_or(package);
                    package.reason = Some("The package candidate could not be read from the host's cached repositories.".into());
                    package.failed = true;
                    package.checked_ms = at;
                }
                if !package.failed {
                    package.last_version = inventory
                        .probe("runtimes")
                        .and_then(|p| p.data.iter().find(|d| d.name == "tmux"))
                        .and_then(|d| d.version.clone());
                }
                inventory.tmux_package = Some(package);
            }
        }
        Err(Refusal::NoMethod) => {
            inventory.tmux_package = Some(TmuxPackage {
                reason: Some(Refusal::NoMethod.message().into()),
                checked_ms: at,
                ..Default::default()
            });
        }
        Err(reason) => {
            let package = inventory
                .tmux_package
                .get_or_insert_with(TmuxPackage::default);
            package.failed = true;
            package.checked_ms = at;
            package.reason = Some(reason.message().into());
        }
    }
}

struct Check<'a>(&'a HostInstalls, &'a HostRef);
impl Drop for Check<'_> {
    fn drop(&mut self) {
        if let Some(slot) = locked(&self.0.slots).get_mut(self.1) {
            slot.checking = false;
        }
    }
}

impl HostInstalls {
    pub async fn dependency_inventory(&self, host: &HostRef) -> Result<HostInventory, StateError> {
        self.preflight.inventory_get(host).await
    }

    pub async fn check_dependencies(&self, host: &HostRef) -> Result<HostInventory, Refusal> {
        // Resolve the endpoint outside the slot lock. A newly offered plan which won
        // that race belongs to another review and must not be withdrawn.
        let before = locked(&self.slots).get(host).and_then(|s| s.plan.clone());
        let attempted = self
            .preflight
            .current_binding(host)
            .await
            .ok_or(Refusal::HostChanged)?;
        {
            let mut slots = locked(&self.slots);
            let slot = slots.entry(host.clone()).or_insert_with(Slot::new);
            if slot.checking || slot.phase.holds_slot() {
                return Err(Refusal::InProgress);
            }
            if let Phase::Offered { binding, .. } = &slot.phase {
                if !before
                    .as_ref()
                    .zip(slot.plan.as_ref())
                    .is_some_and(|(old, new)| Arc::ptr_eq(old, new))
                    || binding == &attempted
                        && slot.plan.as_ref().is_some_and(|p| {
                            self.clock.unix_ms().saturating_sub(p.built_ms) <= PLAN_TTL_MS
                        })
                {
                    return Err(Refusal::InProgress);
                }
                slot.phase.apply(Event::Cancel)?;
                slot.plan = None;
            }
            slot.checking = true;
        }
        let _check = Check(self, host);
        let at = i64::try_from(self.clock.unix_ms()).unwrap_or(i64::MAX);
        let Ok(lease) = self.leases.lease(host).await else {
            return self
                .preflight
                .failed(
                    host,
                    crate::preflight::Reason::NotConnected,
                    at,
                    Ok(attempted),
                )
                .await
                .map_err(|_| Refusal::ProbeFailed);
        };
        if lease.binding != attempted {
            return Err(Refusal::HostChanged);
        }
        let result = if lease.family == OsFamily::Posix {
            self.read_facts(host, &lease).await
        } else {
            Err(Refusal::NoMethod)
        };
        let probe_server = result.as_ref().is_ok_and(|facts| !facts.tmux.is_empty());
        let server = if probe_server {
            run::checked_server(host, &lease).await
        } else {
            None
        };
        self.preflight
            .run_gated(
                host,
                lease.family,
                at,
                lease.binding,
                &*lease.exec,
                &|inventory| {
                    let prior_server = inventory
                        .tmux_package
                        .as_ref()
                        .and_then(|p| p.server_version.clone());
                    record_package(inventory, &result, at);
                    if let Some(package) = inventory.tmux_package.as_mut() {
                        if let Some(server) = &server {
                            package.server_version = server.running().map(str::to_owned);
                        } else if probe_server {
                            package.server_version = prior_server;
                            package.failed = true;
                            package.reason =
                                Some("Could not verify the running tmux server.".into());
                        }
                    }
                    true
                },
            )
            .await
            .map(|(inventory, _)| inventory)
            .map_err(|_| Refusal::ProbeFailed)
    }

    pub(super) async fn review_update(
        &self,
        host: &HostRef,
        lease: &InstallLease,
        facts: &HostFacts,
        inventory: &HostInventory,
        manager: PackageManager,
    ) -> Result<Update, Refused> {
        let cached = inventory.tmux_package.as_ref().ok_or(Refusal::NeedsCheck)?;
        let mut now = package_facts(facts, cached.checked_ms);
        now.last_version.clone_from(&cached.last_version);
        now.server_version.clone_from(&cached.server_version);
        if !checks_candidate(manager) || now.reason.is_some() {
            return Err(Refused {
                refusal: Refusal::NoMethod,
                manual: now.instructions,
            });
        }
        if &now != cached || dependency(inventory, "tmux").action != Some(DependencyAction::Update)
        {
            return Err(Refusal::NeedsCheck.into());
        }
        let scanner = self.scanner.as_ref().ok_or(Refusal::ProbeFailed)?;
        let mut request = ExecRequest::new(scanner.argv(lease.family).ok_or(Refusal::NoMethod)?);
        request.max_output = MAX_OUTPUT;
        request.live_only = true;
        let output = tokio::time::timeout(
            crate::inventory::SCAN_TIMEOUT,
            lease.exec.run(host, request),
        )
        .await
        .map_err(|_| Refusal::ProbeFailed)?
        .map_err(|_| Refusal::ProbeFailed)?;
        if output.truncated
            || output.stopped_at_cap
            || output.post_pin_error.is_some()
            || output.stdout.len() > MAX_OUTPUT
        {
            return Err(Refusal::ProbeFailed.into());
        }
        let scan = scanner
            .parse(host, lease.family, &output)
            .map_err(|_| Refusal::ProbeFailed)?;
        if scan.skipped > 0
            || !scan.runtimes.iter().any(|r| {
                r.kind == tauminus_domain::RuntimeKind::Tmux
                    && matches!(r.state, RuntimeState::Running | RuntimeState::NotRunning)
            })
        {
            return Err(Refusal::ProbeFailed.into());
        }
        let mut sessions = Vec::new();
        let mut identities = Vec::new();
        for record in scan.sessions {
            sessions.push(record.session.name);
            let key = record.session.key;
            if &key.host != host || key.kind() != tauminus_domain::RuntimeKind::Tmux {
                return Err(Refusal::ProbeFailed.into());
            }
            identities.push((
                key.instance.as_str().to_owned(),
                key.runtime_id.as_str().to_owned(),
                record.witness,
            ));
        }
        sessions.sort();
        identities.sort();
        Ok(Update {
            installed: now.installed.ok_or(Refusal::NeedsCheck)?,
            candidate: now.candidate.ok_or(Refusal::NeedsCheck)?,
            sessions,
            identities,
        })
    }
}
