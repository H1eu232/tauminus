// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex, OnceLock, PoisonError};

use tauminus_domain::{
    EnvVar, ForwardError, ForwardId, ForwardRule, Group, GroupId, Hop, Host, HostId,
    HostMoveTarget, HostName, HostsError, IdentityAgent, IdentityId, Inventory, Label,
    MAX_GROUP_DEPTH, MAX_GROUPS, MAX_HOSTS, Policy, PolicyRevision, Route, Settings, SnippetId,
    SshTarget, TelnetTarget, TriggerSetId, UserName, env_list,
};
use thiserror::Error;
use tokio::sync::{Mutex, watch};

use crate::ports::{ConfigHost, HostStore, SshConfigSource, StoreError, StoreVersion};

#[derive(Debug, Error)]
pub enum HostBookError {
    #[error(transparent)]
    Hosts(#[from] HostsError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("could not read {what}: {error}")]
    Config { what: String, error: std::io::Error },
}

/// A rule copied, and the inventory before and after the save.
#[derive(Debug, Clone)]
pub struct Duplicated {
    pub rule: ForwardRule,
    pub before: Inventory,
    pub after: Inventory,
}

/// What an import added and what it left out, with the reason.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportReport {
    pub added: Vec<HostId>,
    pub skipped: Vec<(String, String)>,
}

/// Name of the group that hosts imported from `~/.ssh/config` go into.
pub const IMPORT_GROUP: &str = "SSH config";

/// A book's contents, read under its lock, never written through.
pub struct Reading<'a, T>(tokio::sync::MutexGuard<'a, T>);

impl<'a, T> Reading<'a, T> {
    pub(crate) fn new(guard: tokio::sync::MutexGuard<'a, T>) -> Self {
        Self(guard)
    }
}

impl<T> std::fmt::Debug for Reading<'_, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reading").finish_non_exhaustive()
    }
}

impl<T> std::ops::Deref for Reading<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

#[derive(Default)]
struct LoginRevision {
    transport: watch::Sender<u64>,
    session: watch::Sender<u64>,
}

type LoginRevisions = HashMap<(HostId, UserName), LoginRevision>;

type PublicationObserver = Box<dyn Fn(&Inventory, &Inventory) + Send + Sync>;

/// The saved hosts. Every change is saved before it becomes visible, so a
/// failed write leaves the list as it was. Changes are serialized; each
/// costs O(H + G) to copy and save, H ≤ 10 000.
///
/// The book holds the list with the store version it was loaded from or
/// saved as, and every save checks against that version. Both change
/// together, under the list's lock, and only once a save or a reload
/// has finished: the version the book saves against never moves past
/// the list it holds, so a save that would replace a file the book has
/// not taken in conflicts.
pub struct HostBook {
    store: Arc<dyn HostStore>,
    inventory: Mutex<Inventory>,
    /// The version `inventory` came from. Read and written only while
    /// `inventory`'s lock is held.
    version: StdMutex<StoreVersion>,
    revision: watch::Sender<u64>,
    login_revisions: StdMutex<LoginRevisions>,
    observer: OnceLock<PublicationObserver>,
}

impl std::fmt::Debug for HostBook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostBook").finish_non_exhaustive()
    }
}

impl HostBook {
    pub async fn open(store: Arc<dyn HostStore>) -> Result<Self, StoreError> {
        let (inventory, version) = store.load().await?;
        Ok(Self {
            store,
            inventory: Mutex::new(inventory),
            version: StdMutex::new(version),
            revision: watch::Sender::new(0),
            login_revisions: StdMutex::default(),
            observer: OnceLock::new(),
        })
    }

    /// The version the list came from. Call with the list's lock held.
    fn version(&self) -> StoreVersion {
        *self.version.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes `inventory` as the list at `version`, and returns the list
    /// it replaces. Call with the list's lock held, with the list it
    /// guards.
    fn hold(
        &self,
        current: &mut Inventory,
        inventory: Inventory,
        version: StoreVersion,
    ) -> Inventory {
        let before = std::mem::replace(current, inventory);
        *self.version.lock().unwrap_or_else(PoisonError::into_inner) = version;
        self.publish(&before, current);
        before
    }

    /// Takes the other window's list after a save lost to it, so the next
    /// try builds on it. A revision the file holds above this window's
    /// stays, and one this window must add goes on from the ones it handed
    /// out; it is saved before it is published, so the other window
    /// cannot hand it out for another policy.
    ///
    /// The list and its version change only at the end, together. A load,
    /// reconciliation or save that fails leaves both as they were, so the
    /// next save conflicts again and runs this again: no edit saves until
    /// a reload has been reconciled and saved. O(H + G) plus the
    /// reconciliation's cost.
    async fn reload(&self, current: &mut Inventory) -> Result<(), HostBookError> {
        let (mut loaded, mut version) = self.store.load().await?;
        let as_read = loaded.clone();
        loaded.adopt_policy_revisions(current)?;
        if loaded != as_read {
            version = self.store.save(&loaded, version).await?;
        }
        self.hold(current, loaded, version);
        Ok(())
    }

    pub async fn snapshot(&self) -> Inventory {
        self.inventory.lock().await.clone()
    }

    /// The list as it is now, without a copy, read-only. Holds the list's
    /// lock until dropped: take the snippets' after it, never before.
    pub async fn reading(&self) -> Reading<'_, Inventory> {
        Reading::new(self.inventory.lock().await)
    }

    /// Bumped on every change to the list, a sync's included.
    pub fn changes(&self) -> watch::Receiver<u64> {
        self.revision.subscribe()
    }

    /// Follows transport and channel settings for a saved shell or tmux open.
    pub fn login_changes(&self, id: &HostId, user: &UserName) -> watch::Receiver<u64> {
        self.subscribe_login(id, user, |revision| &revision.session)
    }

    /// Follows the effective route, authentication, identity, and protocol.
    pub fn transport_changes(&self, id: &HostId, user: &UserName) -> watch::Receiver<u64> {
        self.subscribe_login(id, user, |revision| &revision.transport)
    }

    fn subscribe_login(
        &self,
        id: &HostId,
        user: &UserName,
        sender: impl FnOnce(&LoginRevision) -> &watch::Sender<u64>,
    ) -> watch::Receiver<u64> {
        let mut revisions = self
            .login_revisions
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        sender(revisions.entry((id.clone(), user.clone())).or_default()).subscribe()
    }

    /// Observes each published inventory under the book lock. The observer
    /// must be synchronous and must not re-enter this book. Only one can be
    /// installed, before callers start using the book.
    pub fn observe_publications(
        &self,
        observer: impl Fn(&Inventory, &Inventory) + Send + Sync + 'static,
    ) -> bool {
        self.observer.set(Box::new(observer)).is_ok()
    }

    fn publish(&self, before: &Inventory, inventory: &Inventory) {
        let same_groups = before.groups().eq(inventory.groups());
        self.login_revisions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|(id, user), revision| {
                let transport_watched = revision.transport.receiver_count() != 0;
                let session_watched = revision.session.receiver_count() != 0;
                if !transport_watched && !session_watched {
                    return false;
                }
                let old = before.host(id);
                let new = inventory.host(id);
                if old == new && same_groups {
                    return true;
                }
                let transport_changed = old.map(|host| host.protocol)
                    != new.map(|host| host.protocol)
                    || before.resolve_route(id, user).ok()
                        != inventory.resolve_route(id, user).ok()
                    || before.identity(id).ok() != inventory.identity(id).ok();
                if transport_watched && transport_changed {
                    revision
                        .transport
                        .send_modify(|value| *value = value.wrapping_add(1));
                }
                if session_watched
                    && (transport_changed
                        || before.session(id).ok() != inventory.session(id).ok()
                        || before.shows_tmux_tabs(id).ok() != inventory.shows_tmux_tabs(id).ok())
                {
                    revision
                        .session
                        .send_modify(|value| *value = value.wrapping_add(1));
                }
                true
            });
        self.revision.send_modify(|revision| *revision += 1);
        if let Some(observer) = self.observer.get() {
            observer(before, inventory);
        }
    }

    pub fn new_host_id(&self) -> Result<HostId, HostsError> {
        HostId::parse(&self.store.new_id())
    }

    pub fn new_group_id(&self) -> Result<GroupId, HostsError> {
        GroupId::parse(&self.store.new_id())
    }

    pub fn new_forward_id(&self) -> Result<ForwardId, HostsError> {
        ForwardId::parse(&self.store.new_id())
    }

    /// A host's forwarding rules, as saved now. O(log H + r).
    pub async fn forward_rules(&self, id: &HostId) -> Result<Vec<ForwardRule>, HostsError> {
        let inventory = self.inventory.lock().await;
        let host = inventory
            .host(id)
            .ok_or_else(|| HostsError::NoSuchHost(id.clone()))?;
        Ok(host.forwards.clone())
    }

    /// Saves a copy of one of a host's rules, under a new id and a free name
    /// (`<name> copy`), that does not start with the host. Returns the copy
    /// with the inventory before and after, so a caller can move the sync
    /// review along with the edit as any host edit does. O(log H + r²) for
    /// r ≤ 64 rules.
    pub async fn duplicate_forward(
        &self,
        host: &HostId,
        rule: &ForwardId,
    ) -> Result<Duplicated, HostBookError> {
        let id = self.new_forward_id()?;
        let mut copy = None;
        let (before, after) = self
            .edit_both(|inventory| {
                let mut edited = inventory
                    .host(host)
                    .ok_or_else(|| HostsError::NoSuchHost(host.clone()))?
                    .clone();
                let original = edited
                    .forwards
                    .iter()
                    .find(|r| r.id == *rule)
                    .ok_or_else(|| ForwardError::NoSuchRule(rule.to_string()))?;
                let duplicate = original.duplicate(id, &edited.forwards);
                edited.forwards.push(duplicate.clone());
                copy = Some(duplicate);
                inventory.put_host(edited)
            })
            .await?;
        let rule =
            copy.ok_or_else(|| HostsError::from(ForwardError::NoSuchRule(rule.to_string())))?;
        Ok(Duplicated {
            rule,
            before,
            after,
        })
    }

    /// A host's startup snippets, as saved now. O(log H + k).
    pub async fn startup(&self, id: &HostId) -> Result<Vec<SnippetId>, HostsError> {
        let inventory = self.inventory.lock().await;
        let host = inventory
            .host(id)
            .ok_or_else(|| HostsError::NoSuchHost(id.clone()))?;
        Ok(host.startup.clone())
    }

    /// The highlight and trigger sets a host names, its own then its
    /// groups'. O(log H + d·k).
    pub async fn triggers(&self, id: &HostId) -> Result<Vec<TriggerSetId>, HostsError> {
        self.inventory.lock().await.triggers(id)
    }

    /// Applies `change` to a copy, saves it, then publishes it. Returns the
    /// new inventory. Every host whose effective guard policy the change
    /// alters takes its next policy revision in the same save.
    pub async fn edit(
        &self,
        change: impl FnOnce(&mut Inventory) -> Result<(), HostsError>,
    ) -> Result<Inventory, HostBookError> {
        Ok(self.edit_both(change).await?.1)
    }

    /// As [`HostBook::edit`], and the inventory just before the change:
    /// what this edit, and nothing else, changed.
    pub async fn edit_both(
        &self,
        change: impl FnOnce(&mut Inventory) -> Result<(), HostsError>,
    ) -> Result<(Inventory, Inventory), HostBookError> {
        self.edit_when(|inventory| change(inventory).map(|()| true))
            .await
    }

    /// Moves a host relative to an anchor in the current inventory. An
    /// unchanged order leaves the saved file and revision alone.
    pub async fn move_host(
        &self,
        id: &HostId,
        target: &HostMoveTarget,
    ) -> Result<Inventory, HostBookError> {
        Ok(self
            .move_host_with_fallback(id, target.clone(), &[])
            .await?
            .0)
    }

    /// Moves a host using the display's fallback order under the inventory lock,
    /// returning the resulting inventory and whether the order actually changed.
    pub async fn move_host_with_fallback(
        &self,
        id: &HostId,
        target: HostMoveTarget,
        fallback: &[HostId],
    ) -> Result<(Inventory, bool), HostBookError> {
        let mut moved = false;
        let (_, after) = self
            .edit_when(|inventory| {
                moved = inventory.move_host_with_fallback(id, target, fallback);
                Ok(moved)
            })
            .await?;
        Ok((after, moved))
    }

    async fn edit_when(
        &self,
        change: impl FnOnce(&mut Inventory) -> Result<bool, HostsError>,
    ) -> Result<(Inventory, Inventory), HostBookError> {
        let mut current = self.inventory.lock().await;
        let mut next = current.clone();
        if !change(&mut next)? {
            return Ok((current.clone(), next));
        }
        next.carry_policy_revisions(&current)?;
        let version = match self.store.save(&next, self.version()).await {
            Ok(version) => version,
            Err(StoreError::Conflict) => {
                self.reload(&mut current).await?;
                return Err(StoreError::Conflict.into());
            }
            Err(e) => return Err(e.into()),
        };
        let before = self.hold(&mut current, next.clone(), version);
        Ok((before, next))
    }

    /// Replaces the inventory with `next` if it is still `expected`, and
    /// saves it: a sync's merge, which must not overwrite an edit made
    /// while it ran. `false` when the inventory changed meanwhile. `next`
    /// needs no policy revisions: they carry on from the current list, and
    /// a host whose policy the merge changed takes its next one.
    pub async fn replace_if(
        &self,
        expected: &Inventory,
        mut next: Inventory,
    ) -> Result<bool, HostBookError> {
        let mut current = self.inventory.lock().await;
        if *current != *expected {
            return Ok(false);
        }
        next.carry_policy_revisions(&current)?;
        if *current != next {
            let version = self.store.save(&next, self.version()).await?;
            self.hold(&mut current, next, version);
        }
        Ok(true)
    }

    pub async fn resolve(
        &self,
        id: &HostId,
        local_user: &UserName,
    ) -> Result<SshTarget, HostsError> {
        self.inventory.lock().await.resolve(id, local_user)
    }

    /// Where a saved Telnet host connects. O(d).
    pub async fn telnet_target(&self, id: &HostId) -> Result<TelnetTarget, HostsError> {
        self.inventory.lock().await.telnet_target(id)
    }

    /// Whether a host's commands go into the history. O(d).
    pub async fn records_history(&self, id: &HostId) -> Result<bool, HostsError> {
        self.inventory.lock().await.records_history(id)
    }

    /// Whether a host's tmux windows show as tabs. O(d).
    pub async fn shows_tmux_tabs(&self, id: &HostId) -> Result<bool, HostsError> {
        self.inventory.lock().await.shows_tmux_tabs(id)
    }

    /// The address a host is saved with now. O(log H).
    pub async fn address(&self, id: &HostId) -> Option<HostName> {
        self.inventory
            .lock()
            .await
            .host(id)
            .map(|host| host.address.clone())
    }

    /// The vault identity a host logs in with, if any. O(d).
    pub async fn identity(&self, id: &HostId) -> Result<Option<IdentityId>, HostsError> {
        self.inventory.lock().await.identity(id)
    }

    /// The prod guard for a host, read from the list as it is now, so a
    /// rule saved a moment ago applies to the next command. A snapshot: it
    /// carries the policy revision it was read at, as do its verdicts.
    /// O(d·p).
    pub async fn guard_policy(&self, id: &HostId) -> Result<Policy, HostsError> {
        self.inventory.lock().await.guard_policy(id)
    }

    /// The current revision of a host's guard policy, for a verdict made
    /// with an older snapshot to be told apart (`agent_decision`).
    /// O(log H).
    pub async fn policy_revision(&self, id: &HostId) -> Result<PolicyRevision, HostsError> {
        self.inventory.lock().await.policy_revision(id)
    }

    /// Adds the hosts `source` defines to its group (`source.group()`), in
    /// one save, each in groups for the folder it was kept in. A host whose
    /// alias is already a saved name is skipped, so importing twice adds
    /// nothing. Aliases sharing an address stay apart: they often differ in
    /// user or jump host. O(H + G + n·d) for n entries d folders deep.
    pub async fn import(
        &self,
        source: &dyn SshConfigSource,
    ) -> Result<(ImportReport, Inventory), HostBookError> {
        let entries = source
            .hosts()
            .await
            .map_err(|error| HostBookError::Config {
                what: source.what().to_owned(),
                error,
            })?;
        let mut ids = Vec::with_capacity(entries.len() + 1);
        for _ in 0..=entries.len() {
            ids.push(self.new_host_id()?);
        }
        // One id for the import's group and each folder it might make, no
        // more than the group list has room for.
        let free_groups = MAX_GROUPS.saturating_sub(self.inventory.lock().await.groups().count());
        let folders: usize = entries
            .iter()
            .map(|e| e.folder.len().min(MAX_FOLDERS))
            .sum::<usize>()
            .min(free_groups);
        let mut group_ids = Vec::with_capacity(folders + 1);
        for _ in 0..=folders {
            group_ids.push(self.new_group_id()?);
        }
        let name = source.group().to_owned();
        let mut report = ImportReport::default();
        let inventory = self
            .edit(|inventory| {
                let mut fresh = group_ids.into_iter();
                let name = Label::parse(&name)?;
                // The import's own group is a top-level one: a folder of the
                // same name, inside another import's group, is not it.
                let mut root: Option<GroupId> = inventory
                    .groups()
                    .find(|g| g.parent.is_none() && g.name == name)
                    .map(|g| g.id.clone());
                let mut made: HashMap<Vec<String>, GroupId> = HashMap::new();
                let mut labels: std::collections::HashSet<String> = inventory
                    .hosts()
                    .map(|h| h.label.as_str().to_owned())
                    .collect();
                for (mut entry, id) in entries.into_iter().zip(ids) {
                    let alias = entry.alias.clone();
                    if let Some(problem) = entry.problem {
                        report.skipped.push((alias, problem));
                        continue;
                    }
                    let folder = std::mem::take(&mut entry.folder);
                    let mut host = match host_from_config(id, entry) {
                        Ok(host) => host,
                        Err(reason) => {
                            report.skipped.push((alias, reason.to_string()));
                            continue;
                        }
                    };
                    if !labels.insert(host.label.as_str().to_owned()) {
                        report.skipped.push((alias, "already saved".into()));
                        continue;
                    }
                    // Groups are made for a host that is saved, not before.
                    if inventory.hosts().count() >= MAX_HOSTS {
                        report.skipped.push((alias, "the host list is full".into()));
                        continue;
                    }
                    let top = match &root {
                        Some(found) => found.clone(),
                        None => match child_group(inventory, None, &name, &mut fresh) {
                            Ok(id) => root.insert(id).clone(),
                            Err(HostsError::TooMany) => {
                                report
                                    .skipped
                                    .push((alias, "the group list is full".into()));
                                continue;
                            }
                            Err(e) => return Err(e),
                        },
                    };
                    host.group = Some(folder_group(
                        inventory, &top, &folder, &mut made, &mut fresh,
                    )?);
                    let id = host.id.clone();
                    match inventory.put_host(host) {
                        Ok(()) => report.added.push(id),
                        // A full list keeps what fit and reports the rest.
                        Err(HostsError::TooMany) => {
                            report.skipped.push((alias, "the host list is full".into()));
                        }
                        Err(e) => return Err(e),
                    }
                }
                Ok(())
            })
            .await?;
        Ok((report, inventory))
    }
}

impl HostBook {
    /// What importing `listing` would do, as saved now (ADR 0032).
    pub async fn cloud_plan(
        &self,
        listing: &crate::cloud::Listing,
        choice: crate::cloud::Address,
    ) -> crate::cloud::Plan {
        crate::cloud::plan(&*self.inventory.lock().await, listing, choice)
    }

    /// Imports `listing`, planned again against the hosts as saved now.
    ///
    /// # Errors
    /// No ids, or the save failing.
    pub async fn import_cloud(
        &self,
        listing: &crate::cloud::Listing,
        choice: crate::cloud::Address,
    ) -> Result<(crate::cloud::CloudReport, Inventory), HostBookError> {
        let room = MAX_HOSTS.min(listing.instances.len());
        let mut host_ids = Vec::with_capacity(room);
        for _ in 0..room {
            host_ids.push(self.new_host_id()?);
        }
        let regions: std::collections::HashSet<&str> = listing
            .instances
            .iter()
            .map(|i| i.region.as_str())
            .collect();
        let mut group_ids = Vec::with_capacity(regions.len() + 2);
        for _ in 0..regions.len() + 2 {
            group_ids.push(self.new_group_id()?);
        }
        let mut report = None;
        let inventory = self
            .edit(|inventory| {
                let plan = crate::cloud::plan(inventory, listing, choice);
                report = Some(crate::cloud::apply(
                    inventory,
                    listing,
                    plan,
                    host_ids.into_iter(),
                    group_ids.into_iter(),
                )?);
                Ok(())
            })
            .await?;
        Ok((report.unwrap_or_default(), inventory))
    }
}

/// Folders nest at most this deep inside the import's group, which takes
/// one level of [`MAX_GROUP_DEPTH`]; deeper ones are cut there.
const MAX_FOLDERS: usize = MAX_GROUP_DEPTH - 1;

/// The group named `name` under `parent`, made from `fresh` if missing.
/// O(G).
fn child_group(
    inventory: &mut Inventory,
    parent: Option<&GroupId>,
    name: &Label,
    fresh: &mut impl Iterator<Item = GroupId>,
) -> Result<GroupId, HostsError> {
    if let Some(found) = inventory
        .groups()
        .find(|g| g.parent.as_ref() == parent && g.name == *name)
    {
        return Ok(found.id.clone());
    }
    let id = fresh.next().ok_or(HostsError::TooMany)?;
    inventory.put_group(Group {
        id: id.clone(),
        name: name.clone(),
        parent: parent.cloned(),
        settings: Settings::default(),
    })?;
    Ok(id)
}

/// The group for `folder` inside the top-level `root`, each level found or
/// made once per import, at most [`MAX_FOLDERS`] deep. A name that is not
/// a valid label, or a full group list, stops the path there: the host
/// goes into the deepest folder that is. O(d·G) for a new path.
fn folder_group(
    inventory: &mut Inventory,
    root: &GroupId,
    folder: &[String],
    made: &mut HashMap<Vec<String>, GroupId>,
    fresh: &mut impl Iterator<Item = GroupId>,
) -> Result<GroupId, HostsError> {
    let mut group = root.clone();
    for depth in 1..=folder.len().min(MAX_FOLDERS) {
        let path = &folder[..depth];
        if let Some(id) = made.get(path) {
            group = id.clone();
            continue;
        }
        let Ok(name) = Label::parse(&path[depth - 1]) else {
            break;
        };
        group = match child_group(inventory, Some(&group), &name, fresh) {
            Ok(id) => id,
            Err(HostsError::TooMany | HostsError::TooDeep) => break,
            Err(e) => return Err(e),
        };
        made.insert(path.to_vec(), group.clone());
    }
    Ok(group)
}

/// A host from an entry, in no group yet.
fn host_from_config(id: HostId, entry: ConfigHost) -> Result<Host, HostsError> {
    let address = HostName::parse(&entry.hostname)
        .map_err(|e| HostsError::Target(format!("HostName {:?}: {e}", entry.hostname)))?;
    let mut host = Host::new(id, Label::parse(&entry.alias)?, address);
    let settings = &mut host.settings;
    settings.user = entry
        .user
        .as_deref()
        .map(UserName::parse)
        .transpose()
        .map_err(|e| HostsError::Target(format!("User: {e}")))?;
    settings.port = entry.port.filter(|&p| p != 22);
    settings.jumps = entry
        .proxy_jump
        .as_deref()
        .map(Hop::parse_list)
        .transpose()?;
    settings.route = entry.proxy_command.map(Route::ProxyCommand);
    if !entry.identity_files.is_empty() {
        settings.identity_files = Some(entry.identity_files);
    }
    if entry.identities_only {
        settings.identities_only = Some(true);
    }
    settings.forward_agent = entry.forward_agent;
    settings.identity_agent = entry
        .identity_agent
        .as_deref()
        .map(IdentityAgent::parse)
        .transpose()
        .map_err(|e| HostsError::Target(format!("IdentityAgent: {e}")))?;
    let vars = entry
        .set_env
        .iter()
        .map(|(name, value)| EnvVar::parse(name, value))
        .collect::<Result<Vec<_>, _>>()?;
    settings.env = env_list(vars)?;
    Ok(host)
}

#[cfg(test)]
mod tests;
