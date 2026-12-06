// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Explicit, read-only checks. Launcher, Settings and Host tools all read this inventory.

use crate::ports::{BoxFuture, EXEC_OUTPUT, EXEC_TIMEOUT, ExecRequest, HostExec};
use crate::state::StateError;
use std::fmt::Write as _;
use std::sync::Arc;
use tauminus_domain::preflight::{CheckStatus, Discovery, HostInventory, ProbeResult, SignIn};
use tauminus_domain::{HostRef, OsFamily};

mod outcome;
mod scripts;

pub use outcome::Reason;
use outcome::{Parsed, merge_probe};
pub(crate) use scripts::{payload, wire_argv};

/// The groups and argv of the probe, for the tests of the layers between the script generator
/// and the wire.
#[cfg(test)]
pub(crate) fn probe_groups() -> [&'static str; 8] {
    scripts::GROUPS
}
#[cfg(test)]
pub(crate) fn probe_argv(family: OsFamily, group: &str, cached: Option<&str>) -> Vec<String> {
    scripts::argv_for(family, group, cached)
}

/// Facts one probe group may hold. The shells group lists every candidate name and every
/// absolute /etc/shells entry by path, so 22 names can each appear under two paths.
pub use outcome::MAX_RECORDS;

/// The account database had no entry: the login shell is only the unverified `$SHELL`.
pub const ACCOUNT_MISSING: &str = Reason::AccountMissing.message();

#[cfg(test)]
const TOOL_CAP: &str = Reason::ToolOverflow.message();

pub trait InventoryStore: Send + Sync + 'static {
    fn get<'a>(&'a self, host: &'a HostRef) -> BoxFuture<'a, Result<HostInventory, StateError>>;
    fn put<'a>(
        &'a self,
        host: &'a HostRef,
        inventory: &'a HostInventory,
        checked_ms: i64,
    ) -> BoxFuture<'a, Result<(), StateError>>;
}

/// Names the login a saved host would use right now. Facts are valid only for the
/// binding they were observed under, so every read and write compares against it.
pub trait HostBindings: Send + Sync + 'static {
    /// `Ok(None)` for This computer. `Err` when the saved host cannot be resolved.
    fn current<'a>(&'a self, host: &'a HostRef) -> BoxFuture<'a, Result<Option<String>, String>>;
}

/// Told when a check of a host stored an inventory.
pub trait CheckObserver: Send + Sync + 'static {
    /// `started` is the sequence number the check took when it began to sample the host. A
    /// later `Preflight::sampled` read is never smaller, so "sampled after this moment" is
    /// `started` greater than a `sampled` read taken at that moment.
    fn checked<'a>(
        &'a self,
        host: &'a HostRef,
        inventory: &'a HostInventory,
        started: u64,
    ) -> BoxFuture<'a, ()>;
}

pub struct Preflight {
    /// Counts the checks that began to sample a host, in the order they began.
    sampling: std::sync::atomic::AtomicU64,
    observer: std::sync::Mutex<Option<std::sync::Weak<dyn CheckObserver>>>,
    exec: Arc<dyn HostExec>,
    store: Arc<dyn InventoryStore>,
    bindings: Arc<dyn HostBindings>,
    /// Serializes refresh and preference changes, so an old refresh cannot undo a choice.
    writer: tokio::sync::Mutex<()>,
}

impl Preflight {
    pub fn new(
        exec: Arc<dyn HostExec>,
        store: Arc<dyn InventoryStore>,
        bindings: Arc<dyn HostBindings>,
    ) -> Self {
        Self {
            sampling: std::sync::atomic::AtomicU64::new(0),
            observer: std::sync::Mutex::new(None),
            exec,
            store,
            bindings,
            writer: tokio::sync::Mutex::new(()),
        }
    }

    /// The sequence number the latest check to begin sampling took. A check that begins after
    /// this call returns takes a larger one; a check that began before has taken a number no
    /// larger. A monotonic order, not a clock.
    pub fn sampled(&self) -> u64 {
        self.sampling.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Sets the one observer of stored checks. A later call replaces it; it is held weakly.
    pub fn observe(&self, observer: std::sync::Weak<dyn CheckObserver>) {
        *self
            .observer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(observer);
    }

    /// Facts recorded for another endpoint or account are never returned.
    pub async fn inventory_get(&self, host: &HostRef) -> Result<HostInventory, StateError> {
        let stored = self.store.get(host).await?;
        Ok(match self.bindings.current(host).await {
            Ok(current) => Self::bound(stored, current),
            Err(_) => HostInventory::default(),
        })
    }

    /// The stored row, or an empty inventory when the row is explicitly repairable (corrupt
    /// or written by a newer version). Any other read failure is returned: a transient error
    /// must never let a later write replace the last successful facts.
    fn repairable(read: Result<HostInventory, StateError>) -> Result<HostInventory, StateError> {
        match read {
            Err(StateError::Corrupt(_) | StateError::NewerVersion { .. }) => {
                Ok(HostInventory::default())
            }
            other => other,
        }
    }

    fn bound(stored: HostInventory, current: Option<String>) -> HostInventory {
        if stored.host_binding == current {
            stored
        } else {
            HostInventory {
                host_binding: current,
                ..HostInventory::default()
            }
        }
    }

    async fn still_current(&self, host: &HostRef, binding: Option<&str>) -> Result<(), StateError> {
        match self.bindings.current(host).await {
            Ok(current) if current.as_deref() == binding => Ok(()),
            _ => Err(StateError::Invalid {
                what: "host check",
                why: "the saved host changed while the check ran",
            }),
        }
    }

    /// The binding the host resolves to now. `None` when it cannot be resolved.
    pub async fn current_binding(&self, host: &HostRef) -> Option<Option<String>> {
        self.bindings.current(host).await.ok()
    }

    /// Whether the host still resolves to `binding`. An unresolvable host is not current.
    pub async fn binding_is_current(&self, host: &HostRef, binding: Option<&str>) -> bool {
        self.still_current(host, binding).await.is_ok()
    }

    /// Caller supplies the transport's known family, never a shell name guessed from PATH.
    pub async fn preflight_run(
        &self,
        host: &HostRef,
        family: OsFamily,
        checked_ms: i64,
    ) -> Result<HostInventory, StateError> {
        self.run_bound(host, family, checked_ms, None).await
    }

    pub async fn run_bound(
        &self,
        host: &HostRef,
        family: OsFamily,
        checked_ms: i64,
        binding: Option<String>,
    ) -> Result<HostInventory, StateError> {
        self.run_with(host, family, checked_ms, binding, &*self.exec)
            .await
    }

    pub async fn run_with(
        &self,
        host: &HostRef,
        family: OsFamily,
        checked_ms: i64,
        binding: Option<String>,
        exec: &dyn HostExec,
    ) -> Result<HostInventory, StateError> {
        self.run_gated(host, family, checked_ms, binding, exec, &|_| true)
            .await
            .map(|(inventory, _)| inventory)
    }

    /// As [`Self::run_with`], but the inventory is stored only when `publish` says so. The
    /// decision runs under the writer lock after the probe and before the write, so nothing
    /// else writes in between, and the same function that decides is the one that stores. The
    /// probed inventory is returned either way, with whether it was stored.
    pub async fn run_gated(
        &self,
        host: &HostRef,
        family: OsFamily,
        checked_ms: i64,
        binding: Option<String>,
        exec: &dyn HostExec,
        publish: &(dyn Fn(&mut HostInventory) -> bool + Sync),
    ) -> Result<(HostInventory, bool), StateError> {
        let _guard = self.writer.lock().await;
        // The check begins to sample the host here: nothing it reads came before this number.
        let started = self
            .sampling
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        // A lease taken for an endpoint that was edited since never writes.
        self.still_current(host, binding.as_deref()).await?;
        // A row that is corrupt or from a newer version counts as no previous inventory and
        // is replaced. A read that failed for another reason stops here and writes nothing.
        let mut inventory = Self::repairable(self.store.get(host).await)?;
        if inventory.host_binding != binding {
            inventory = HostInventory::default();
        }
        inventory.host_binding = binding;
        for group in scripts::GROUPS {
            // The verified login shell of the last check goes to the probe as an argument, so the
            // probe can say whether it still exists.
            let cached = (group == "shells")
                .then(|| {
                    inventory
                        .probe("shells")
                        .and_then(|p| p.data.iter().find(|d| d.login))
                        .and_then(|d| outcome::tool_path(&d.path))
                })
                .flatten();
            let mut request = ExecRequest::new(scripts::argv_for(family, group, cached.as_deref()));
            // Checks use an already-authorized SSH lease and never prompt or log in.
            request.live_only = true;
            let checked = if family == OsFamily::Windows && matches!(host, HostRef::Saved(_)) {
                let result = ProbeResult {
                    group: group.to_owned(),
                    status: CheckStatus::Unsupported,
                    reason: Some(Reason::WindowsSsh.message().to_owned()),
                    checked_ms,
                    observed_ms: inventory.probe(group).and_then(|p| p.observed_ms),
                    data: inventory
                        .probe(group)
                        .map(|p| p.data.clone())
                        .unwrap_or_default(),
                };
                if let Some(i) = inventory.probes.iter().position(|p| p.group == group) {
                    inventory.probes[i] = result;
                } else {
                    inventory.probes.push(result);
                }
                continue;
            } else {
                tokio::time::timeout(EXEC_TIMEOUT, exec.run(host, request)).await
            };
            let parsed = match checked {
                Err(_) => Err(Reason::Timeout),
                Ok(Err(e)) => Err(match e {
                    crate::ports::ExecError::TimedOut | crate::ports::ExecError::Unresolved(_) => {
                        Reason::Timeout
                    }
                    crate::ports::ExecError::Unreachable(_) => Reason::Unreachable,
                    crate::ports::ExecError::Spawn(_)
                    | crate::ports::ExecError::ScopeChanged(_)
                    | crate::ports::ExecError::Cancelled => Reason::NotStarted,
                }),
                Ok(Ok(output)) if output.truncated || output.stdout.len() > EXEC_OUTPUT => {
                    Err(Reason::Overflow)
                }
                Ok(Ok(output)) if output.code != Some(0) => Err(Reason::ProbeExited),
                Ok(Ok(output)) => parse_reason(group, &output.stdout),
            };
            let previous = inventory.probes.iter().position(|p| p.group == group);
            let mut result = merge_probe(
                group,
                previous.map(|i| &inventory.probes[i]),
                parsed,
                checked_ms,
            );
            if group == "runtimes"
                && family == OsFamily::Posix
                && matches!(host, HostRef::Saved(_))
                && result.status == CheckStatus::Found
                && result.data.iter().any(|d| d.name == "tmux")
            {
                let request = crate::host_access::server_version_request();
                let server = tokio::time::timeout(request.timeout, exec.run(host, request))
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .and_then(|out| crate::host_access::read_server_version(&out));
                if let Some(server) = server {
                    let running = server.running();
                    if let Some(package) = &mut inventory.tmux_package {
                        package.server_version = running.map(str::to_owned);
                    }
                    if running
                        .and_then(tauminus_domain::TmuxVersion::parse)
                        .is_some_and(|v| v < tauminus_domain::TmuxVersion::MIN)
                    {
                        result.reason =
                            Some(tauminus_domain::preflight::TMUX_SERVER_TOO_OLD.into());
                    }
                } else {
                    result.reason = Some(tauminus_domain::preflight::TMUX_SERVER_UNVERIFIED.into());
                }
            }
            if let Some(i) = previous {
                inventory.probes[i] = result;
            } else {
                inventory.probes.push(result);
            }
        }
        // A failed shell check keeps the preference and last known data. A successful
        // check that proves it absent clears the preference for the next terminal.
        if let Some(shells) = inventory.probe("shells")
            && matches!(shells.status, CheckStatus::Found | CheckStatus::NotFound)
            && inventory
                .default_shell
                .as_ref()
                .is_some_and(|path| !shells.data.iter().any(|s| &s.path == path))
        {
            inventory.default_shell = None;
        }
        self.still_current(host, inventory.host_binding.as_deref())
            .await?;
        if !publish(&mut inventory) {
            return Ok((inventory, false));
        }
        self.store.put(host, &inventory, checked_ms).await?;
        let observer = self
            .observer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .and_then(std::sync::Weak::upgrade);
        if let Some(observer) = observer {
            observer.checked(host, &inventory, started).await;
        }
        Ok((inventory, true))
    }

    /// Records transport/family-discovery failure through the same inventory path.
    /// `attempted` is the binding of the login the check resolved, taken from the same
    /// lookup that built its lease, never from a second one. A failure for a binding the
    /// host no longer has is discarded, so it never lands on another endpoint's facts.
    /// An unresolved binding is reported in the result and never stored.
    pub async fn failed(
        &self,
        host: &HostRef,
        reason: Reason,
        checked_ms: i64,
        attempted: Result<Option<String>, String>,
    ) -> Result<HostInventory, StateError> {
        let _guard = self.writer.lock().await;
        let stored = Self::repairable(self.store.get(host).await)?;
        let resolved = attempted.is_ok();
        let mut inventory = match attempted {
            Ok(attempted) => {
                self.still_current(host, attempted.as_deref()).await?;
                Self::bound(stored, attempted)
            }
            Err(_) => HostInventory::default(),
        };
        for group in scripts::GROUPS {
            if let Some(probe) = inventory.probes.iter_mut().find(|p| p.group == group) {
                probe.status = CheckStatus::Failed;
                probe.reason = Some(reason.message().to_owned());
                probe.checked_ms = checked_ms;
            } else {
                inventory.probes.push(ProbeResult {
                    group: group.to_owned(),
                    status: CheckStatus::Failed,
                    reason: Some(reason.message().to_owned()),
                    checked_ms,
                    observed_ms: None,
                    data: Vec::new(),
                });
            }
        }
        // An unresolvable host has no binding to file the result under.
        if resolved {
            self.store.put(host, &inventory, checked_ms).await?;
        }
        Ok(inventory)
    }

    pub async fn set_default_shell(
        &self,
        host: &HostRef,
        path: &str,
        checked_ms: i64,
    ) -> Result<HostInventory, StateError> {
        if !tauminus_domain::preflight::can_host_terminal(path) {
            return Err(StateError::Invalid {
                what: "default shell",
                why: "this program exits at once and cannot host a terminal",
            });
        }
        let _guard = self.writer.lock().await;
        let mut inventory = Self::repairable(self.store.get(host).await)?;
        self.still_current(host, inventory.host_binding.as_deref())
            .await?;
        if inventory
            .probe("shells")
            .is_none_or(|p| p.status != CheckStatus::Found)
            || inventory.shell(path).is_none()
        {
            return Err(StateError::Invalid {
                what: "default shell",
                why: "not a valid discovered shell",
            });
        }
        inventory.default_shell = Some(path.to_owned());
        self.store.put(host, &inventory, checked_ms).await?;
        Ok(inventory)
    }
}

/// What the account lookup outcome of the shells probe means: `Ok(true)` when there is no
/// entry (the login shell is unverified), `Ok(false)` for a verified entry, and an error when
/// the lookup failed or overflowed, which fails the group.
fn account_outcome(outcome: &str) -> Result<bool, Reason> {
    match outcome {
        "found" => Ok(false),
        "missing" => Ok(true),
        "overflow" => Err(Reason::AccountOverflow),
        _ => Err(Reason::AccountFailed),
    }
}

/// The status a trailer `text\u{1f}status\u{1f}` carries, when the text has one.
fn trailer_status(text: &str) -> Option<&str> {
    text.strip_suffix('\u{1f}')?
        .rsplit_once('\u{1f}')
        .map(|(_, status)| status)
}

/// Why a tool did not run to an answer: output over the cap, the deadline, a file type
/// or path the launcher refuses, a policy refusal, or a process that did not start. An exit
/// code is not one.
fn launch_failure(status: &str) -> Option<Reason> {
    match status {
        scripts::OVER_CAP => Some(Reason::ToolOverflow),
        "timed-out" => Some(Reason::ToolTimeout),
        "not-runnable" => Some(Reason::NotRunnable),
        "spawn-failed" => Some(Reason::NotStarted),
        "blocked-by-policy" => Some(Reason::PolicyRefused),
        _ => None,
    }
}

/// The version text of a record's fourth field. A trailer `\u{1f}status\u{1f}` carries the
/// exit status of the version command.
fn version_of(field: Option<&str>) -> Result<&str, Reason> {
    let Some((version, status)) = field.and_then(|field| field.rsplit_once('\u{1f}')) else {
        return Ok(field.unwrap_or(""));
    };
    if !status.is_empty() {
        return Err(Reason::BadRecord);
    }
    let (version, status) = version.rsplit_once('\u{1f}').ok_or(Reason::BadRecord)?;
    if let Some(why) = launch_failure(status) {
        return Err(why);
    }
    if let Some(code) = status.strip_prefix("soft-") {
        // A shell that may reject the flag: a nonzero exit means it has no version
        // command, which is not a failure. Overflow was judged above.
        return Ok(if code == "0" { version.trim() } else { "" });
    }
    if status != "0" {
        return Err(Reason::VersionFailed);
    }
    Ok(version.trim())
}

/// Reads one probe group's output into facts. Every string that survives went through the
/// filters of the `outcome` module; nothing else of the output is kept.
fn parse_reason(group: &str, bytes: &[u8]) -> Result<Parsed, Reason> {
    let text = std::str::from_utf8(bytes).map_err(|_| Reason::NotUtf8)?;
    let mut records = Vec::new();
    let mut unsupported = false;
    let mut account_missing = false;
    let mut cached = None;
    for line in text.lines() {
        if line.starts_with("unsupported\t") {
            unsupported = true;
            continue;
        }
        let fields: Vec<_> = line.split('\t').collect();
        if fields.len() == 3 && fields[0] == "account" {
            // The account lookup outcome. Not a fact, but it decides the group.
            account_missing |= account_outcome(fields[1])?;
            continue;
        }
        if fields.len() == 2 && fields[0] == "cached" {
            // The probe's test of the cached login shell: still an executable file, or gone.
            cached = Some(fields[1] == "yes");
            continue;
        }
        if fields.len() == 3 && fields[0] == "auth" {
            let fact = records
                .iter_mut()
                .find(|d: &&mut Discovery| d.name == fields[1])
                .ok_or(Reason::BadRecord)?;
            let auth = fields[2];
            if let Some(status) = trailer_status(auth)
                && let Some(why) = launch_failure(status)
            {
                return Err(why);
            }
            fact.signed_in = sign_in_of(auth);
            continue;
        }
        let version = version_of(fields.get(3).copied())?;
        if fields.len() != 6
            || fields[0] != "found"
            || fields[1].is_empty()
            || fields[2].is_empty()
            || fields.iter().any(|f| f.len() > 4096)
            || records.len() >= MAX_RECORDS
        {
            return Err(Reason::BadRecord);
        }
        if group == "shells" && !tauminus_domain::preflight::can_host_terminal(fields[2]) {
            // Listed by the host, but not a shell a terminal can run.
            continue;
        }
        records.push(record_of(group, &fields, version)?);
    }
    if unsupported {
        return Ok(Parsed {
            status: CheckStatus::Unsupported,
            note: None,
            data: records,
            cached,
        });
    }
    if records.is_empty() && matches!(group, "os" | "access") {
        return Err(Reason::FactsMissing);
    }
    if records.is_empty() && account_missing && group == "shells" {
        // An empty scan with an inconclusive account lookup proves nothing: not NotFound.
        return Err(Reason::NoShellsUnverified);
    }
    Ok(if records.is_empty() {
        Parsed {
            status: CheckStatus::NotFound,
            note: Some(Reason::NotInstalled),
            data: records,
            cached,
        }
    } else {
        Parsed {
            status: CheckStatus::Found,
            note: account_missing.then_some(Reason::AccountMissing),
            data: records,
            cached,
        }
    })
}

fn sign_in_of(auth: &str) -> SignIn {
    if auth.contains("Not logged in")
        || auth.contains("\"loggedIn\":false")
        || auth.contains("\"loggedIn\": false")
    {
        SignIn::SignedOut
    } else if auth.contains("Logged in")
        || auth.contains("\"loggedIn\":true")
        || auth.contains("\"loggedIn\": true")
    {
        SignIn::SignedIn
    } else {
        SignIn::Unknown
    }
}

/// One `found` record as a fact: a label for the name, a path or label for the path field,
/// a version token for the version.
fn record_of(group: &str, fields: &[&str], version: &str) -> Result<Discovery, Reason> {
    let signed_in = match fields[4] {
        "yes" => SignIn::SignedIn,
        "no" => SignIn::SignedOut,
        "unknown" => SignIn::Unknown,
        _ => return Err(Reason::BadState),
    };
    let login = match fields[5] {
        "yes" => true,
        "no" => false,
        _ => return Err(Reason::BadState),
    };
    let name = outcome::label(fields[1]).ok_or(Reason::BadRecord)?;
    // The os and access groups keep an architecture, a user id or a root flag in the path
    // field; every other group keeps the path of a program.
    let path = if matches!(group, "os" | "access") {
        outcome::label(fields[2])
    } else {
        outcome::tool_path(fields[2])
    }
    .ok_or(Reason::BadRecord)?;
    // A version is read only from a recognized banner line of the tool that printed it; the
    // os and access groups hold values of fixed scripts and keep them by their own shape.
    let version = match group {
        "access" => outcome::numbers(version),
        "os" => outcome::release(version),
        _ => outcome::version(&name, version),
    };
    let args = if group == "shells"
        && !path.to_ascii_lowercase().ends_with(".exe")
        && !scripts::NO_LOGIN_FLAG.contains(&name.as_str())
    {
        vec!["-l".to_owned()]
    } else {
        Vec::new()
    };
    Ok(Discovery {
        name,
        path,
        version,
        signed_in,
        login,
        args,
        observed_ms: None,
    })
}

/// Fixed scripts emit tab-separated records; arbitrary CLI output is reduced to a version
/// token. Unexpected output fails closed. The reason is the message of a closed code.
#[cfg(test)]
fn parse(
    group: &str,
    bytes: &[u8],
) -> Result<(CheckStatus, Option<String>, Vec<Discovery>), String> {
    parse_reason(group, bytes)
        .map(|p| (p.status, p.note.map(|r| r.message().to_owned()), p.data))
        .map_err(|r| r.message().to_owned())
}

#[cfg(test)]
mod tests;

impl std::fmt::Debug for Preflight {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Preflight").finish_non_exhaustive()
    }
}

/// No credentials enter the inventory. Bind launch options to the resolved
/// endpoint/account and identity, including route/auth configuration.
pub fn login_binding(login: &crate::Login) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(format!("{:?}{:?}", login.target, login.identity).as_bytes());
    digest
        .iter()
        .fold(String::with_capacity(64), |mut text, byte| {
            write!(text, "{byte:02x}").expect("formatting a String cannot fail");
            text
        })
}
