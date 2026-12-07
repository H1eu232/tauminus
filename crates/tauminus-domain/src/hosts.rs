// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Saved hosts, the groups that hold them, and the settings a host inherits
//! from its groups.
//!
//! A host sets what it needs and leaves the rest to its group, whose parent
//! groups fill in what it leaves open. The nearest value wins, as in an
//! `ssh_config` where the more specific block comes first.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::path::PathBuf;

use thiserror::Error;

use crate::forward::{ForwardError, ForwardRule, check_rules};
use crate::guard::{GuardSettings, PatternError, Policy, PolicyRevision};
use crate::ssh::{
    AuthMethod, AuthOptions, Encoding, Endpoint, HostName, IdentityAgent, NameError, Route,
    SshTarget, UserName,
};
use crate::ssh::{EnvError, EnvVar, MAX_ENV, SessionOptions, env_list};
use crate::telnet::{TELNET_PORT, TelnetTarget};
use crate::trigger::MAX_LEVEL_SETS;

mod exposure;
mod policy;
pub use exposure::Exposed;

/// Deepest group nesting. Deeper trees are hard to read in a sidebar and
/// bound the cost of resolving a host.
pub const MAX_GROUP_DEPTH: usize = 16;
/// Most hosts in one inventory. Large fleets belong in an inventory source,
/// not a hand-kept list.
pub const MAX_HOSTS: usize = 10_000;
pub const MAX_GROUPS: usize = 1_000;
pub const MAX_TAGS: usize = 32;
/// The tag that marks a production host: a red frame, and the guard on
/// unless a setting turns it off.
pub const PROD_TAG: &str = "prod";
const MAX_ID: usize = 64;
pub const MAX_LABEL: usize = 128;
const MAX_TAG: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum HostsError {
    #[error("id {0:?} must be 1 to 64 letters, digits, '-' or '_'")]
    Id(String),
    #[error("name must be 1 to 128 characters with no control characters")]
    Label,
    #[error("tag {0:?} must be 1 to 32 lowercase letters, digits, '-', '_' or '.'")]
    Tag(String),
    #[error("an origin must be 1 to {MAX_ORIGIN} ASCII letters, digits or `._:/@+=,()-`")]
    Origin,
    #[error("at most {MAX_TAGS} tags per host")]
    TooManyTags,
    #[error("no group {0}")]
    NoSuchGroup(GroupId),
    #[error("no host {0}")]
    NoSuchHost(HostId),
    #[error("{0} is listed twice")]
    Duplicate(String),
    #[error("group {0} would contain itself")]
    Cycle(GroupId),
    #[error("groups nest at most {MAX_GROUP_DEPTH} deep")]
    TooDeep,
    #[error("at most {MAX_HOSTS} hosts and {MAX_GROUPS} groups")]
    TooMany,
    #[error("invalid connection settings: {0}")]
    Target(String),
    #[error("prod guard: {0}")]
    Guard(#[from] PatternError),
    #[error("environment: {0}")]
    Env(#[from] EnvError),
    #[error("port forwarding: {0}")]
    Forward(#[from] ForwardError),
    #[error("at most {MAX_STARTUP} startup snippets per host, each once")]
    Startup,
    #[error("at most {MAX_LEVEL_SETS} highlight sets per host or group, each once")]
    Triggers,
    #[error("the guard policy of host {0} has used every revision")]
    PolicyRevisions(HostId),
}

/// Most startup snippets one host runs.
pub const MAX_STARTUP: usize = 8;

/// O(k²), k ≤ [`MAX_STARTUP`].
fn check_startup(startup: &[SnippetId]) -> Result<(), HostsError> {
    let repeated = startup
        .iter()
        .enumerate()
        .any(|(i, id)| startup[..i].contains(id));
    if startup.len() > MAX_STARTUP || repeated {
        return Err(HostsError::Startup);
    }
    Ok(())
}

macro_rules! id_type {
    ($name:ident, $what:literal) => {
        #[doc = concat!("Identifies one ", $what, ".")]
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(String);

        impl $name {
            /// O(n) in the length of the id.
            pub fn parse(text: &str) -> Result<Self, HostsError> {
                let valid = !text.is_empty()
                    && text.len() <= MAX_ID
                    && text
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
                if valid {
                    Ok(Self(text.to_owned()))
                } else {
                    Err(HostsError::Id(text.to_owned()))
                }
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

id_type!(HostId, "saved host");

/// Longest [`Origin`], in bytes.
pub const MAX_ORIGIN: usize = 512;

/// Where a host came from: `aws-ec2:<account>:<region>:<instance>`,
/// `do:<droplet>`, and the like (ADR 0032). ASCII, no space.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Origin(String);

impl Origin {
    /// O(n) in the length.
    ///
    /// # Errors
    /// Empty, too long, or a character outside `[A-Za-z0-9._:/@+=,()-]`:
    /// an Azure resource group may hold parentheses.
    pub fn parse(text: &str) -> Result<Self, HostsError> {
        let valid = !text.is_empty()
            && text.len() <= MAX_ORIGIN
            && text
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._:/@+=,()-".contains(&b));
        if valid {
            Ok(Self(text.to_owned()))
        } else {
            Err(HostsError::Origin)
        }
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
id_type!(GroupId, "group of hosts");
id_type!(ForwardId, "port forwarding rule");
id_type!(SnippetId, "saved command");
id_type!(TriggerSetId, "set of highlight and trigger rules");
id_type!(
    IdentityId,
    "vault identity: a reusable user, password, and key"
);

/// A name shown to the user: 1 to 128 characters, no control characters.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Label(String);

impl Label {
    pub fn parse(text: &str) -> Result<Self, HostsError> {
        let text = text.trim();
        if text.is_empty() || text.chars().count() > MAX_LABEL || text.chars().any(char::is_control)
        {
            return Err(HostsError::Label);
        }
        Ok(Self(text.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A tag such as `prod` or `eu-west`. Lowercase, so `Prod` and `prod` are one tag.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Tag(String);

impl Tag {
    pub fn parse(text: &str) -> Result<Self, HostsError> {
        let tag = text.trim().to_ascii_lowercase();
        let valid = !tag.is_empty()
            && tag.len() <= MAX_TAG
            && tag.chars().all(|c| {
                c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.')
            });
        if valid {
            Ok(Self(tag))
        } else {
            Err(HostsError::Tag(text.to_owned()))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A jump host as a host or group lists it. An omitted user or port is the
/// local user or 22, as for `ssh -J host`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hop {
    pub user: Option<UserName>,
    pub host: HostName,
    pub port: Option<u16>,
}

impl fmt::Display for Hop {
    /// The form [`Hop::parse`] reads back: `user@host:port`, with an IPv6
    /// address in brackets when a port follows.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(user) = &self.user {
            write!(f, "{user}@")?;
        }
        match (self.port, self.host.as_str().contains(':')) {
            (Some(port), true) => write!(f, "[{}]:{port}", self.host),
            (Some(port), false) => write!(f, "{}:{port}", self.host),
            (None, _) => write!(f, "{}", self.host),
        }
    }
}

impl Hop {
    /// Parses one hop as `ssh -J` and `ProxyJump` write it: `host`,
    /// `user@host`, `host:port`, `user@[2001:db8::1]:port`. O(n).
    pub fn parse(text: &str) -> Result<Self, HostsError> {
        Self::read(text, HostName::parse)
    }

    /// Reads a saved hop, whose host is read as
    /// [`HostName::parse_stored`] reads one. O(n).
    ///
    /// # Errors
    /// See [`parse`](Self::parse).
    pub fn parse_stored(text: &str) -> Result<Self, HostsError> {
        Self::read(text, HostName::parse_stored)
    }

    fn read(
        text: &str,
        host_name: fn(&str) -> Result<HostName, NameError>,
    ) -> Result<Self, HostsError> {
        let invalid = |e: &dyn fmt::Display| HostsError::Target(format!("jump host {text:?}: {e}"));
        let text = text.strip_prefix("ssh://").unwrap_or(text);
        let (user, rest) = match text.rsplit_once('@') {
            Some((user, rest)) => (Some(UserName::parse(user).map_err(|e| invalid(&e))?), rest),
            None => (None, text),
        };
        let (host, port) = if let Some(bracketed) = rest.strip_prefix('[') {
            let (host, after) = bracketed
                .split_once(']')
                .ok_or_else(|| invalid(&"missing ]"))?;
            let port = match after {
                "" => None,
                _ => Some(
                    after
                        .strip_prefix(':')
                        .ok_or_else(|| invalid(&"expected :port"))?,
                ),
            };
            (host, port)
        } else if rest.matches(':').count() == 1 {
            let (host, port) = rest.split_once(':').unwrap_or((rest, ""));
            (host, Some(port))
        } else {
            (rest, None)
        };
        let port = port
            .map(|p| {
                p.parse::<u16>()
                    .ok()
                    .filter(|&p| p > 0)
                    .ok_or_else(|| invalid(&"bad port"))
            })
            .transpose()?;
        Ok(Self {
            user,
            host: host_name(host).map_err(|e| invalid(&e))?,
            port,
        })
    }

    /// Parses a comma-separated `ProxyJump` value. `none` means no jumps.
    pub fn parse_list(text: &str) -> Result<Vec<Self>, HostsError> {
        if text.trim().eq_ignore_ascii_case("none") {
            return Ok(Vec::new());
        }
        text.split(',')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(Self::parse)
            .collect()
    }
}

/// Connection settings a host or group may set. `None` inherits.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    pub user: Option<UserName>,
    pub port: Option<u16>,
    /// `Some(vec![])` means no jump hosts, overriding a group's.
    pub jumps: Option<Vec<Hop>>,
    pub route: Option<Route>,
    pub methods: Option<Vec<AuthMethod>>,
    /// `None` inherits; `Some(vec![])` is the default `~/.ssh/id_*` names.
    /// On a host with its own vault identity under `IdentitiesOnly`, an
    /// explicit empty list is the choice Add host saves: that key alone
    /// ([`AuthOptions::vault_key_only`]).
    pub identity_files: Option<Vec<PathBuf>>,
    pub identities_only: Option<bool>,
    /// `IdentityAgent`; `None` inherits, and the root default is the app's.
    pub identity_agent: Option<IdentityAgent>,
    /// Patterns add up from the host through every group; `enabled` is
    /// the nearest one set.
    pub guard: GuardSettings,
    /// `ssh -A` for this host; `None` inherits.
    pub forward_agent: Option<bool>,
    /// Variables sent before the shell starts, sorted by name, one per name.
    /// A host's value for a name wins over its groups'.
    pub env: Vec<EnvVar>,
    /// The vault identity to log in with; `None` inherits.
    pub identity: Option<IdentityId>,
    /// Whether commands run here go into the history; `None` inherits, and
    /// the root default is on.
    pub history: Option<bool>,
    /// The terminal's character set; `None` inherits, and the root default
    /// is UTF-8.
    pub encoding: Option<Encoding>,
    /// Highlight and trigger sets, nearest first; they add up from the
    /// host through every group, the host's taking precedence.
    pub triggers: Vec<TriggerSetId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group {
    pub id: GroupId,
    pub name: Label,
    pub parent: Option<GroupId>,
    pub settings: Settings,
}

/// How a saved host is reached.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Protocol {
    #[default]
    Ssh,
    /// Clear text; for devices and old systems that speak nothing else.
    Telnet,
    /// Signs in over SSH, then the terminal runs over Mosh (UDP), which
    /// survives a changing network and shows typing at once. Files,
    /// forwards, and key installs still go over SSH.
    Mosh,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Host {
    pub id: HostId,
    pub label: Label,
    pub address: HostName,
    /// What outside this app the host stands for, so a later import finds
    /// it again: a cloud instance (ADR 0032). The view never sets it.
    pub origin: Option<Origin>,
    pub notes: String,
    pub favourite: bool,
    pub group: Option<GroupId>,
    /// Sorted and without repeats; see [`Host::set_tags`].
    tags: Vec<Tag>,
    pub settings: Settings,
    /// Port forwarding rules. Each host keeps its own; groups have none.
    pub forwards: Vec<ForwardRule>,
    /// Snippets typed into each new shell on this host, in order. A
    /// snippet deleted since is skipped.
    pub startup: Vec<SnippetId>,
    pub protocol: Protocol,
}

impl Host {
    pub fn new(id: HostId, label: Label, address: HostName) -> Self {
        Self {
            id,
            label,
            address,
            origin: None,
            notes: String::new(),
            favourite: false,
            group: None,
            tags: Vec::new(),
            settings: Settings::default(),
            forwards: Vec::new(),
            startup: Vec::new(),
            protocol: Protocol::Ssh,
        }
    }

    pub fn tags(&self) -> &[Tag] {
        &self.tags
    }

    /// Sorts and removes repeats. O(t log t), t ≤ `MAX_TAGS`.
    pub fn set_tags(&mut self, mut tags: Vec<Tag>) -> Result<(), HostsError> {
        tags.sort();
        tags.dedup();
        if tags.len() > MAX_TAGS {
            return Err(HostsError::TooManyTags);
        }
        self.tags = tags;
        Ok(())
    }
}

/// What [`Inventory::repaired`] changed to make merged lists valid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Repair {
    /// The group lost its parent: gone, closing a cycle, or too deep.
    GroupToRoot(GroupId),
    /// The host's group was gone.
    HostToRoot(HostId),
}

/// Where to move a saved host in the sidebar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostMoveTarget {
    AfterLocal,
    Before(HostId),
    After(HostId),
    StepUp,
    StepDown,
}

/// Every saved host and group. Ids are
/// unique, every referenced group exists, groups form a forest no deeper
/// than [`MAX_GROUP_DEPTH`], and the counts stay under their limits. Each
/// explicitly ordered id names a saved host and occurs once.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Inventory {
    groups: BTreeMap<GroupId, Group>,
    hosts: BTreeMap<HostId, Host>,
    host_order: Vec<HostId>,
    /// Each host's policy revision past the first; see `policy.rs`.
    revisions: BTreeMap<HostId, PolicyRevision>,
    /// The highest revision handed out to a host that may no longer be
    /// here: a carry raises it for each host the change dropped. With the
    /// revisions of the hosts here it makes the high water, above which a
    /// new host starts. See `policy.rs`.
    high_water: Option<PolicyRevision>,
}

fn sort_hosts(hosts: &mut [&Host]) {
    hosts.sort_by_cached_key(|host| {
        (
            host.label.as_str().to_lowercase(),
            host.label.as_str(),
            &host.id,
        )
    });
}

impl Inventory {
    /// Groups and hosts that two valid lists merged into, made valid: a
    /// group whose parent is gone, that closes a cycle, or that nests too
    /// deep moves to the root; a host whose group is gone moves to the
    /// root. Deterministic, so every device that merges the same lists
    /// repairs them alike: a cycle loses the parent of its lowest group
    /// id. More groups or hosts than the limits is an error, never a cut.
    /// O(G·d + H) for depth d ≤ 16.
    ///
    /// # Errors
    /// Too many groups or hosts, or what [`Inventory::new`] refuses.
    pub fn repaired(
        groups: Vec<Group>,
        hosts: Vec<Host>,
    ) -> Result<(Self, Vec<Repair>), HostsError> {
        Self::repaired_with_order(groups, hosts, Vec::new())
    }

    /// Repairs the inventory and keeps the first occurrence of each live id in `order`.
    pub fn repaired_with_order(
        mut groups: Vec<Group>,
        mut hosts: Vec<Host>,
        order: Vec<HostId>,
    ) -> Result<(Self, Vec<Repair>), HostsError> {
        if groups.len() > MAX_GROUPS || hosts.len() > MAX_HOSTS || order.len() > MAX_HOSTS {
            return Err(HostsError::TooMany);
        }
        groups.sort_by(|a, b| a.id.cmp(&b.id));
        let mut repairs = Vec::new();
        let at: BTreeMap<GroupId, usize> = groups
            .iter()
            .enumerate()
            .map(|(i, g)| (g.id.clone(), i))
            .collect();
        for group in &mut groups {
            if let Some(parent) = &group.parent
                && !at.contains_key(parent)
            {
                group.parent = None;
                repairs.push(Repair::GroupToRoot(group.id.clone()));
            }
        }
        // Each group's walk to the root: a revisit is a cycle, which loses
        // its lowest member's parent; a walk past the depth limit loses
        // the group's own. Each fix removes one parent, so at most G fixes.
        for i in 0..groups.len() {
            loop {
                let mut walk = vec![i];
                let mut current = i;
                let fix = loop {
                    let Some(parent) = &groups[current].parent else {
                        break None;
                    };
                    let next = at[parent];
                    if let Some(start) = walk.iter().position(|&w| w == next) {
                        let lowest = walk[start..]
                            .iter()
                            .copied()
                            .min_by(|&a, &b| groups[a].id.cmp(&groups[b].id))
                            .unwrap_or(next);
                        break Some(lowest);
                    }
                    walk.push(next);
                    if walk.len() > MAX_GROUP_DEPTH {
                        break Some(i);
                    }
                    current = next;
                };
                let Some(fix) = fix else { break };
                groups[fix].parent = None;
                repairs.push(Repair::GroupToRoot(groups[fix].id.clone()));
            }
        }
        for host in &mut hosts {
            if let Some(group) = &host.group
                && !at.contains_key(group)
            {
                host.group = None;
                repairs.push(Repair::HostToRoot(host.id.clone()));
            }
        }
        Ok((Self::new_with_order(groups, hosts, order)?, repairs))
    }

    /// Builds an inventory, checking every invariant. O((H + G) log(H + G) + G·d).
    pub fn new(groups: Vec<Group>, hosts: Vec<Host>) -> Result<Self, HostsError> {
        Self::new_with_order(groups, hosts, Vec::new())
    }

    /// Builds an inventory, ignoring duplicate order entries and ids without a host.
    pub fn new_with_order(
        groups: Vec<Group>,
        hosts: Vec<Host>,
        mut order: Vec<HostId>,
    ) -> Result<Self, HostsError> {
        if groups.len() > MAX_GROUPS || hosts.len() > MAX_HOSTS || order.len() > MAX_HOSTS {
            return Err(HostsError::TooMany);
        }
        let mut inventory = Self::default();
        for group in groups {
            let id = group.id.clone();
            if inventory.groups.insert(id.clone(), group).is_some() {
                return Err(HostsError::Duplicate(format!("group {id}")));
            }
        }
        for group in inventory.groups.values() {
            check_settings(&group.settings)?;
            inventory.check_ancestry(&group.id)?;
        }
        for host in hosts {
            check_settings(&host.settings)?;
            check_rules(&host.forwards)?;
            check_startup(&host.startup)?;
            inventory.check_group(host.group.as_ref())?;
            let id = host.id.clone();
            if inventory.hosts.insert(id.clone(), host).is_some() {
                return Err(HostsError::Duplicate(format!("host {id}")));
            }
        }
        if !order.is_empty() {
            let known: HashSet<_> = inventory.hosts.keys().collect();
            let mut seen = HashSet::new();
            order.retain(|id| known.get(id).is_some_and(|key| seen.insert(*key)));
            inventory.host_order = order;
        }
        Ok(inventory)
    }

    pub fn hosts(&self) -> impl Iterator<Item = &Host> {
        self.hosts.values()
    }

    /// Saved hosts sorted by lowercase label, exact label, then id.
    #[must_use]
    pub fn fallback_hosts(&self) -> Vec<&Host> {
        let mut hosts: Vec<_> = self.hosts().collect();
        sort_hosts(&mut hosts);
        hosts
    }

    /// Saved host ids that have an explicit sidebar position.
    #[must_use]
    pub fn host_order(&self) -> &[HostId] {
        &self.host_order
    }

    /// Applies the saved order in O(H), plus sorting the unordered tail.
    #[must_use]
    pub fn ordered_hosts(&self) -> Vec<&Host> {
        self.ordered_hosts_with_fallback(&[])
    }

    fn ordered_hosts_with_fallback(&self, fallback: &[HostId]) -> Vec<&Host> {
        if self.host_order.is_empty() && fallback.is_empty() {
            return self.fallback_hosts();
        }
        let mut remaining: HashMap<_, _> = self.hosts().map(|host| (&host.id, host)).collect();
        let mut ordered = Vec::with_capacity(remaining.len());
        ordered.extend(
            self.host_order
                .iter()
                .chain(fallback)
                .filter_map(|id| remaining.remove(id)),
        );
        let mut tail: Vec<_> = remaining.into_values().collect();
        sort_hosts(&mut tail);
        ordered.extend(tail);
        ordered
    }

    pub fn groups(&self) -> impl Iterator<Item = &Group> {
        self.groups.values()
    }

    pub fn host(&self, id: &HostId) -> Option<&Host> {
        self.hosts.get(id)
    }

    pub fn group(&self, id: &GroupId) -> Option<&Group> {
        self.groups.get(id)
    }

    /// Adds or replaces a host. O(log H).
    pub fn put_host(&mut self, host: Host) -> Result<(), HostsError> {
        check_settings(&host.settings)?;
        check_rules(&host.forwards)?;
        check_startup(&host.startup)?;
        self.check_group(host.group.as_ref())?;
        if !self.hosts.contains_key(&host.id) && self.hosts.len() >= MAX_HOSTS {
            return Err(HostsError::TooMany);
        }
        self.hosts.insert(host.id.clone(), host);
        Ok(())
    }

    /// Changes only this host's favourite flag. An unknown host stays absent.
    pub fn set_favourite(&mut self, id: &HostId, favourite: bool) -> Result<(), HostsError> {
        self.hosts
            .get_mut(id)
            .ok_or_else(|| HostsError::NoSuchHost(id.clone()))?
            .favourite = favourite;
        Ok(())
    }

    /// Copies saved configuration under a new id without copying an import identity.
    pub fn duplicate_host(&mut self, source: &HostId, id: HostId) -> Result<(), HostsError> {
        let mut copy = self
            .host(source)
            .ok_or_else(|| HostsError::NoSuchHost(source.clone()))?
            .clone();
        let labels: HashSet<_> = self
            .hosts
            .values()
            .map(|host| host.label.as_str())
            .collect();
        for number in 2.. {
            let suffix = format!(" ({number})");
            let base: String = copy
                .label
                .as_str()
                .chars()
                .take(MAX_LABEL - suffix.len())
                .collect();
            let name = format!("{base}{suffix}");
            if !labels.contains(name.as_str()) {
                copy.label = Label::parse(&name)?;
                break;
            }
        }
        copy.id = id;
        copy.origin = None;
        // Startup snippets can change on another device and need review under the original id.
        copy.startup.clear();
        // A duplicated rule would otherwise try to bind the original's port at sign-in.
        for forward in &mut copy.forwards {
            forward.auto_start = false;
            forward.project = None;
        }
        self.put_host(copy)
    }

    /// Saves a manual addition at the front, keeping an existing host's position.
    pub fn put_host_first(&mut self, host: Host) -> Result<(), HostsError> {
        let fresh = !self.hosts.contains_key(&host.id);
        let id = host.id.clone();
        self.put_host(host)?;
        if fresh && self.hosts.len() > 1 {
            self.host_order.insert(0, id);
        }
        Ok(())
    }

    pub fn remove_host(&mut self, id: &HostId) -> Result<Host, HostsError> {
        self.revisions.remove(id);
        let host = self
            .hosts
            .remove(id)
            .ok_or_else(|| HostsError::NoSuchHost(id.clone()))?;
        self.host_order.retain(|ordered| ordered != id);
        Ok(host)
    }

    /// Moves a host in the sidebar, returning whether the displayed order changed.
    pub fn move_host(&mut self, id: &HostId, target: &HostMoveTarget) -> bool {
        self.move_host_with_fallback(id, target.clone(), &[])
    }

    /// Moves a host using the display's order for hosts without a saved position.
    pub fn move_host_with_fallback(
        &mut self,
        id: &HostId,
        target: HostMoveTarget,
        fallback: &[HostId],
    ) -> bool {
        let mut hosts = self.ordered_hosts_with_fallback(fallback);
        let Some(from) = hosts.iter().position(|host| host.id == *id) else {
            return false;
        };
        let before = matches!(target, HostMoveTarget::Before(_));
        let to = match target {
            HostMoveTarget::AfterLocal => 0,
            HostMoveTarget::Before(anchor) | HostMoveTarget::After(anchor) => {
                let Some(at) = hosts.iter().position(|host| host.id == anchor) else {
                    return false;
                };
                if from == at {
                    return false;
                }
                at - usize::from(from < at) + usize::from(!before)
            }
            HostMoveTarget::StepUp => {
                if from == 0 {
                    return false;
                }
                from - 1
            }
            HostMoveTarget::StepDown => {
                if from + 1 >= hosts.len() {
                    return false;
                }
                from + 1
            }
        };
        match from.cmp(&to) {
            std::cmp::Ordering::Less => hosts[from..=to].rotate_left(1),
            std::cmp::Ordering::Greater => hosts[to..=from].rotate_right(1),
            std::cmp::Ordering::Equal => return false,
        }
        self.host_order = hosts.into_iter().map(|host| host.id.clone()).collect();
        true
    }

    /// Adds or replaces a group. Moving a group under one of its own
    /// descendants is refused. O(d) for the cycle and depth checks, plus
    /// O(G·d) when an existing group moves, since its subtree's depth
    /// changes.
    pub fn put_group(&mut self, group: Group) -> Result<(), HostsError> {
        check_settings(&group.settings)?;
        let id = group.id.clone();
        let existing = self.groups.get(&id).cloned();
        if existing.is_none() && self.groups.len() >= MAX_GROUPS {
            return Err(HostsError::TooMany);
        }
        let moved = existing
            .as_ref()
            .is_none_or(|old| old.parent != group.parent);
        self.groups.insert(id.clone(), group);
        // A new group has nothing below it: its own ancestry is all to
        // check, O(d) instead of O(G·d).
        let check = if existing.is_none() {
            self.check_ancestry(&id).map(|_| ())
        } else if moved {
            self.check_subtree(&id)
        } else {
            Ok(())
        };
        if let Err(error) = check {
            match existing {
                Some(old) => self.groups.insert(id, old),
                None => self.groups.remove(&id),
            };
            return Err(error);
        }
        Ok(())
    }

    /// Removes a group. Its hosts and child groups move to its parent and
    /// take over the settings they inherited from it, so removing a group
    /// never removes a host or changes how one connects. O(H + G).
    pub fn remove_group(&mut self, id: &GroupId) -> Result<Group, HostsError> {
        let group = self
            .groups
            .get(id)
            .ok_or_else(|| HostsError::NoSuchGroup(id.clone()))?;
        // Merged patterns and variables must fit before anything changes.
        let fits = |settings: &Settings| inherit(&mut settings.clone(), &group.settings);
        for child in self
            .groups
            .values()
            .filter(|g| g.parent.as_ref() == Some(id))
        {
            fits(&child.settings)?;
        }
        for host in self.hosts.values().filter(|h| h.group.as_ref() == Some(id)) {
            fits(&host.settings)?;
        }
        let group = self
            .groups
            .remove(id)
            .ok_or_else(|| HostsError::NoSuchGroup(id.clone()))?;
        for child in self.groups.values_mut() {
            if child.parent.as_ref() == Some(id) {
                child.parent.clone_from(&group.parent);
                inherit(&mut child.settings, &group.settings)?;
            }
        }
        for host in self.hosts.values_mut() {
            if host.group.as_ref() == Some(id) {
                host.group.clone_from(&group.parent);
                inherit(&mut host.settings, &group.settings)?;
            }
        }
        Ok(group)
    }

    /// The connection a host's settings and its groups' describe. Values
    /// come from the host first, then each group up the tree; an unset user
    /// is `local_user` and an unset port 22. Jump hosts and the route are
    /// one choice, how to reach the server, so both come from the nearest
    /// level that sets either. O(d) for d ≤ `MAX_GROUP_DEPTH`.
    /// Where a Telnet host connects: its address, the nearest port set or
    /// 23, and the nearest character set. O(d).
    pub fn telnet_target(&self, id: &HostId) -> Result<TelnetTarget, HostsError> {
        let host = self
            .hosts
            .get(id)
            .ok_or_else(|| HostsError::NoSuchHost(id.clone()))?;
        if host.protocol != Protocol::Telnet {
            return Err(HostsError::Target(format!(
                "{} is not a Telnet host",
                host.label.as_str()
            )));
        }
        let chain = self.chain(id)?;
        // Telnet goes straight to the address. A group that reaches its
        // network through a jump host or a proxy would be bypassed without
        // a word, so that refuses instead.
        let routed = chain.iter().any(|s| {
            s.jumps.as_ref().is_some_and(|j| !j.is_empty())
                || s.route.as_ref().is_some_and(|r| *r != Route::Direct)
        });
        if routed {
            return Err(HostsError::Target(format!(
                "{} is reached through a jump host or a proxy, which Telnet cannot use",
                host.label.as_str()
            )));
        }
        Ok(TelnetTarget {
            host: host.address.clone(),
            // The host's own port only: a group's is an SSH port.
            port: host.settings.port.unwrap_or(TELNET_PORT),
            encoding: chain.iter().find_map(|s| s.encoding).unwrap_or_default(),
        })
    }

    pub fn resolve(&self, id: &HostId, local_user: &UserName) -> Result<SshTarget, HostsError> {
        let mut target = self.resolve_route(id, local_user)?;
        target.session = self.session(id)?;
        Ok(target)
    }

    /// [`Inventory::resolve`] without the session options: what the host
    /// list shows. O(d).
    pub fn resolve_route(
        &self,
        id: &HostId,
        local_user: &UserName,
    ) -> Result<SshTarget, HostsError> {
        let host = self
            .hosts
            .get(id)
            .ok_or_else(|| HostsError::NoSuchHost(id.clone()))?;
        // SSH, and with it files, forwards, and key installs, never
        // reaches a Telnet host, whatever asks.
        if host.protocol == Protocol::Telnet {
            return Err(HostsError::Target(format!(
                "{} is a Telnet host",
                host.label.as_str()
            )));
        }
        let chain: Vec<&Settings> = std::iter::once(&host.settings)
            .chain(self.ancestry(host.group.as_ref()).map(|g| &g.settings))
            .collect();
        // The nearest setting that is set, for each field.
        macro_rules! nearest {
            ($field:ident) => {
                chain.iter().find_map(|s| s.$field.as_ref())
            };
        }
        let invalid = |e: &dyn fmt::Display| HostsError::Target(e.to_string());
        let user = nearest!(user).unwrap_or(local_user).clone();
        let port = nearest!(port).copied().unwrap_or(22);
        let destination =
            Endpoint::new(user, host.address.clone(), port).map_err(|e| invalid(&e))?;
        let path = chain
            .iter()
            .find(|s| s.jumps.is_some() || s.route.is_some());
        let jumps = path
            .and_then(|s| s.jumps.as_deref())
            .unwrap_or_default()
            .iter()
            .map(|hop| {
                let user = hop.user.clone().unwrap_or_else(|| local_user.clone());
                Endpoint::new(user, hop.host.clone(), hop.port.unwrap_or(22))
                    .map_err(|e| invalid(&e))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let route = path.and_then(|s| s.route.clone()).unwrap_or(Route::Direct);
        let defaults = AuthOptions::default();
        let identity_files = nearest!(identity_files)
            .cloned()
            .unwrap_or(defaults.identity_files);
        // Only the host's own explicit choice keeps the default files out:
        // its vault identity, IdentitiesOnly and an empty file list it sets
        // itself, as Add host saves them. An identity it inherits, or a file
        // list it leaves unset, as an imported host does, leaves the default
        // files to be tried after the vault key.
        let own = &host.settings;
        let vault_key_only = own.identity.is_some()
            && own.identities_only == Some(true)
            && own.identity_files.as_ref().is_some_and(Vec::is_empty);
        let auth = AuthOptions {
            methods: nearest!(methods).cloned().unwrap_or(defaults.methods),
            identity_files,
            identities_only: nearest!(identities_only)
                .copied()
                .unwrap_or(defaults.identities_only),
            vault_key_only,
            identity_agent: nearest!(identity_agent).cloned(),
        };
        SshTarget::new(destination, jumps, route, auth).map_err(|e| invalid(&e))
    }

    /// Agent forwarding and the environment for a host. Forwarding is the
    /// nearest level's; variables add up from the root group down, a
    /// nearer level's value for a name winning. More than [`MAX_ENV`] in
    /// all is an error, as for one level. O(d·v) for v ≤ 32 per level.
    pub fn session(&self, id: &HostId) -> Result<SessionOptions, HostsError> {
        let chain = self.chain(id)?;
        let mut env: BTreeMap<&str, &EnvVar> = BTreeMap::new();
        for settings in chain.iter().rev() {
            for var in &settings.env {
                env.insert(var.name(), var);
            }
        }
        if env.len() > MAX_ENV {
            return Err(EnvError::TooMany.into());
        }
        Ok(SessionOptions {
            forward_agent: chain.iter().find_map(|s| s.forward_agent).unwrap_or(false),
            env: env.into_values().cloned().collect(),
            encoding: chain.iter().find_map(|s| s.encoding).unwrap_or_default(),
            command: None,
            folder: None,
            shell: None,
        })
    }

    /// Whether the host or a group above it says how to reach the server,
    /// by jump hosts or a route. When none does, the Connections default
    /// jump host applies. O(d).
    pub fn sets_path(&self, id: &HostId) -> Result<bool, HostsError> {
        Ok(self
            .chain(id)?
            .iter()
            .any(|s| s.jumps.is_some() || s.route.is_some()))
    }

    /// The vault identity a host logs in with: its own, or the nearest
    /// group's. O(d).
    pub fn identity(&self, id: &HostId) -> Result<Option<IdentityId>, HostsError> {
        Ok(self.chain(id)?.iter().find_map(|s| s.identity.clone()))
    }

    /// The identity a connect to `id` logs in with, in the one order every
    /// reader uses: the host's own, then the nearest group's, then
    /// `fallback`, the Connections default. The login and the trust gate
    /// both ask this, so they never disagree about which identity a host
    /// uses. O(d).
    ///
    /// # Errors
    /// [`HostsError::NoSuchHost`] for an unknown host.
    pub fn effective_identity(
        &self,
        id: &HostId,
        fallback: Option<&IdentityId>,
    ) -> Result<Option<IdentityId>, HostsError> {
        Ok(self.identity(id)?.or_else(|| fallback.cloned()))
    }

    /// Whether a host forwards the agent, by its own setting or the nearest
    /// group's. O(d).
    pub fn forwards_agent(&self, id: &HostId) -> Result<bool, HostsError> {
        Ok(self
            .chain(id)?
            .iter()
            .find_map(|s| s.forward_agent)
            .unwrap_or(false))
    }

    /// Whether a host's commands are recorded: the nearest level's choice,
    /// on when none chooses. O(d).
    pub fn records_history(&self, id: &HostId) -> Result<bool, HostsError> {
        Ok(self
            .chain(id)?
            .iter()
            .find_map(|s| s.history)
            .unwrap_or(true))
    }

    /// The highlight and trigger sets a host names, its own first, then
    /// each group's from the nearest up, each once. O(d·k).
    pub fn triggers(&self, id: &HostId) -> Result<Vec<TriggerSetId>, HostsError> {
        let mut out: Vec<TriggerSetId> = Vec::new();
        for settings in self.chain(id)? {
            for set in &settings.triggers {
                if !out.contains(set) {
                    out.push(set.clone());
                }
            }
        }
        Ok(out)
    }

    /// A host's settings, then each group's up to the root.
    fn chain(&self, id: &HostId) -> Result<Vec<&Settings>, HostsError> {
        let host = self
            .hosts
            .get(id)
            .ok_or_else(|| HostsError::NoSuchHost(id.clone()))?;
        Ok(std::iter::once(&host.settings)
            .chain(self.ancestry(host.group.as_ref()).map(|g| &g.settings))
            .collect())
    }

    /// The prod guard for a host. It is on when the nearest level that
    /// says so turns it on, or, when none does, when the host is tagged
    /// `prod`. Patterns from every level apply. The policy carries the
    /// host's revision. O(d·p) for p patterns.
    pub fn guard_policy(&self, id: &HostId) -> Result<Policy, HostsError> {
        let host = self
            .hosts
            .get(id)
            .ok_or_else(|| HostsError::NoSuchHost(id.clone()))?;
        let levels: Vec<&GuardSettings> = std::iter::once(&host.settings.guard)
            .chain(
                self.ancestry(host.group.as_ref())
                    .map(|g| &g.settings.guard),
            )
            .collect();
        let mut allow: Vec<_> = levels.iter().flat_map(|g| g.allow()).cloned().collect();
        let mut deny: Vec<_> = levels.iter().flat_map(|g| g.deny()).cloned().collect();
        for list in [&mut allow, &mut deny] {
            list.sort();
            list.dedup();
        }
        Ok(Policy {
            active: self.guarded(id)?,
            allow,
            deny,
            prod: host.tags.iter().any(|t| t.as_str() == PROD_TAG),
            revision: self.revision_of(id),
        })
    }

    /// Whether the prod guard is on for a host, without collecting its
    /// patterns. O(d).
    pub fn guarded(&self, id: &HostId) -> Result<bool, HostsError> {
        let host = self
            .hosts
            .get(id)
            .ok_or_else(|| HostsError::NoSuchHost(id.clone()))?;
        let enabled = std::iter::once(&host.settings.guard)
            .chain(
                self.ancestry(host.group.as_ref())
                    .map(|g| &g.settings.guard),
            )
            .find_map(|g| g.enabled);
        Ok(enabled.unwrap_or_else(|| host.tags.iter().any(|t| t.as_str() == PROD_TAG)))
    }

    /// Groups from `start` up to the root. Bounded by the depth invariant.
    fn ancestry<'a>(&'a self, start: Option<&'a GroupId>) -> impl Iterator<Item = &'a Group> + 'a {
        std::iter::successors(start.and_then(|id| self.groups.get(id)), |group| {
            group.parent.as_ref().and_then(|id| self.groups.get(id))
        })
        .take(MAX_GROUP_DEPTH)
    }

    fn check_group(&self, group: Option<&GroupId>) -> Result<(), HostsError> {
        match group {
            Some(id) if !self.groups.contains_key(id) => Err(HostsError::NoSuchGroup(id.clone())),
            _ => Ok(()),
        }
    }

    /// Walks from `id` to the root: the parent must exist, the walk must not
    /// revisit a group, and it must end within the depth limit. O(d²) for
    /// d ≤ 16, from the visited list.
    fn check_ancestry(&self, id: &GroupId) -> Result<usize, HostsError> {
        let mut depth = 1;
        let mut visited = vec![id];
        let mut current = self.groups.get(id).and_then(|g| g.parent.as_ref());
        while let Some(parent) = current {
            if visited.contains(&parent) {
                return Err(HostsError::Cycle(parent.clone()));
            }
            visited.push(parent);
            let group = self
                .groups
                .get(parent)
                .ok_or_else(|| HostsError::NoSuchGroup(parent.clone()))?;
            depth += 1;
            if depth > MAX_GROUP_DEPTH {
                return Err(HostsError::TooDeep);
            }
            current = group.parent.as_ref();
        }
        Ok(depth)
    }

    /// Checks `id` and every group below it, whose depth moved with it.
    fn check_subtree(&self, id: &GroupId) -> Result<(), HostsError> {
        self.check_ancestry(id)?;
        for group in self.groups.values() {
            if self.ancestry(group.parent.as_ref()).any(|g| &g.id == id) {
                self.check_ancestry(&group.id)?;
            }
        }
        Ok(())
    }
}

/// Settings no level may hold: port 0, `ProxyCommand` together with jump
/// hosts, more jumps than a connect allows, or an environment list that is
/// unsorted, repeats a name, or is too long.
fn check_settings(settings: &Settings) -> Result<(), HostsError> {
    check_triggers(&settings.triggers)?;
    if settings.env.len() > MAX_ENV {
        return Err(EnvError::TooMany.into());
    }
    // Sorted by name, one per name, as `env_list` leaves them. O(v).
    if !settings.env.windows(2).all(|w| w[0].name() < w[1].name()) {
        return Err(HostsError::Target(
            "environment variables must be sorted and unique".into(),
        ));
    }
    let invalid = |message: &str| Err(HostsError::Target(message.to_owned()));
    if settings.port == Some(0) {
        return invalid("port must be between 1 and 65535");
    }
    let jumps = settings.jumps.as_ref().map_or(0, Vec::len);
    if jumps > SshTarget::MAX_JUMPS {
        return invalid("too many jump hosts");
    }
    if jumps > 0 && matches!(settings.route, Some(Route::ProxyCommand(_))) {
        return invalid("ProxyCommand and jump hosts cannot be combined");
    }
    Ok(())
}

/// O(k²), k ≤ [`MAX_LEVEL_SETS`].
fn check_triggers(triggers: &[TriggerSetId]) -> Result<(), HostsError> {
    let repeated = triggers
        .iter()
        .enumerate()
        .any(|(i, id)| triggers[..i].contains(id));
    if triggers.len() > MAX_LEVEL_SETS || repeated {
        return Err(HostsError::Triggers);
    }
    Ok(())
}

/// Fills what `child` leaves unset from `parent`; jumps and route move as
/// one, and guard patterns add up.
fn inherit(child: &mut Settings, parent: &Settings) -> Result<(), HostsError> {
    macro_rules! fill {
        ($($field:ident),*) => {
            $(if child.$field.is_none() {
                child.$field.clone_from(&parent.$field);
            })*
        };
    }
    fill!(
        user,
        port,
        methods,
        identity_files,
        identities_only,
        identity_agent,
        forward_agent,
        identity,
        history,
        encoding
    );
    let mut env = child.env.clone();
    env.extend(parent.env.iter().cloned());
    // `env_list` keeps the child's value for a name both set.
    child.env = env_list(env)?;
    if child.jumps.is_none() && child.route.is_none() {
        child.jumps.clone_from(&parent.jumps);
        child.route.clone_from(&parent.route);
    }
    child.guard.inherit(&parent.guard)?;
    // The child's sets first, then the parent's it does not already name.
    for id in &parent.triggers {
        if !child.triggers.contains(id) {
            child.triggers.push(id.clone());
        }
    }
    check_triggers(&child.triggers)?;
    Ok(())
}

#[cfg(test)]
mod tests;
