// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The file format, versions 1 to 18. Domain types stay free of serde; these types
//! translate at the boundary and validate everything they read.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use tauminus_domain::{
    AuthMethod, Bind, BindAddress, Destination, Encoding, EnvVar, Forward, ForwardId, ForwardRule,
    Group, GroupId, GuardSettings, Hop, Host, HostId, HostName, IdentityAgent, IdentityId,
    Inventory, Label, MAX_HOSTS, Origin, Pattern, PolicyRevision, ProjectId, Protocol, Route,
    Settings, SnippetId, Tag, TriggerSetId, UserName,
};

/// Bump when a change would make an older build misread the file. An older
/// build refuses a newer file instead of dropping fields it does not know.
/// Version 2 adds forwarding rules, version 3 startup snippets, version 4
/// encodings, version 5 Telnet hosts, version 6 tmux sessions, version 7
/// Mosh hosts, version 8 highlight sets, version 9 the AI assistant's leave
/// to read output, version 10 tmux windows as tabs, version 11 the agent
/// a host signs with, and version 12 the cloud instance a host came from.
/// Version 13 drops the AI assistant's leave: a file of version 9 to 12
/// is read without it. Version 14 gives a forwarding rule an optional
/// project (ADR 0010). A file of any older version reads with no project
/// on its rules. Version 15 gives a host its policy revision, which only
/// the file on this device holds; the sync wire never carries it. A file
/// of an older version reads with every revision at the first. Version 15
/// also holds the highest revision the device has handed out,
/// `policyHighWater`, so a host removed and added again starts above it.
/// Version 16 adds the optional top-level `hostOrder` list for the saved
/// sidebar host order. Version 17 drops the per-host `tmux` and tmux-tabs
/// settings (ADR 0044): a file of any older version reads them, reports what
/// they held once ([`TmuxLeftover`]) and never writes them. Every save writes
/// version 18, which adds optional host notes and favourite flags.
pub(crate) const VERSION: u32 = 18;
/// The oldest version this build reads.
const VERSION_OLDEST: u32 = 1;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    version: u32,
    #[serde(default)]
    groups: Vec<GroupRecord>,
    #[serde(default)]
    hosts: Vec<HostRecord>,
    /// Saved sidebar host order (version 16).
    #[serde(rename = "hostOrder", default, skip_serializing_if = "Vec::is_empty")]
    host_order: Vec<String>,
    /// The highest policy revision this device has handed out (version
    /// 15). Absent in an older file, which reads it as the highest
    /// revision a host holds.
    #[serde(
        default,
        rename = "policyHighWater",
        skip_serializing_if = "Option::is_none"
    )]
    policy_high_water: Option<u64>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct GroupRecord {
    id: String,
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent: Option<String>,
    #[serde(default, skip_serializing_if = "SettingsRecord::is_empty")]
    settings: SettingsRecord,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct HostRecord {
    id: String,
    label: String,
    address: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    notes: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    favourite: bool,
    /// What it came from: a cloud instance (version 12).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    group: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    tags: Vec<String>,
    #[serde(default, skip_serializing_if = "SettingsRecord::is_empty")]
    settings: SettingsRecord,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    forwards: Vec<ForwardRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    startup: Vec<String>,
    /// `telnet`; absent is SSH.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    protocol: Option<ProtocolRecord>,
    /// The guard policy's revision, absent at the first (version 15).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    policy_revision: Option<u64>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum ProtocolRecord {
    Telnet,
    Mosh,
}

/// One forwarding rule. `bind` is `loopback`, `any`, or an IP address.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ForwardRecord {
    id: String,
    label: String,
    kind: ForwardKindRecord,
    bind: String,
    port: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    to_host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    to_port: Option<u16>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    auto_start: bool,
    /// The project the rule belongs to (version 14).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    project: Option<String>,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum ForwardKindRecord {
    Local,
    Remote,
    Dynamic,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SettingsRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    port: Option<u16>,
    /// `ssh -J` form, one hop per entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    jumps: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    route: Option<RouteRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    methods: Option<Vec<MethodRecord>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    identity_files: Option<Vec<PathBuf>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    identities_only: Option<bool>,
    /// As `IdentityAgent` writes it: `none`, `SSH_AUTH_SOCK` or a path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    identity_agent: Option<String>,
    #[serde(default, skip_serializing_if = "GuardRecord::is_empty")]
    guard: GuardRecord,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    forward_agent: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    env: Vec<EnvRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    identity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    history: Option<bool>,
    /// Written by versions 9 to 12 for a feature that no longer exists:
    /// read and dropped, never written.
    #[serde(default, rename = "aiOutput", skip_serializing)]
    _retired: Option<serde::de::IgnoredAny>,
    /// Written by versions 10 to 16, read for the migration notice, never
    /// written.
    #[serde(default, rename = "tmuxTabs", skip_serializing)]
    retired_tabs: Option<bool>,
    /// A WHATWG label from the list the app offers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    encoding: Option<String>,
    /// Written by versions 6 to 16 (a session name, or "" for none), read for
    /// the migration notice, never written.
    #[serde(default, rename = "tmux", skip_serializing)]
    retired_tmux: Option<String>,
    /// Highlight and trigger set ids, nearest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    triggers: Vec<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct EnvRecord {
    name: String,
    value: String,
}

/// The prod guard's settings. Patterns are command globs.
#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct GuardRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    allow: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    deny: Vec<String>,
}

impl GuardRecord {
    fn is_empty(&self) -> bool {
        self.enabled.is_none() && self.allow.is_empty() && self.deny.is_empty()
    }
}

impl SettingsRecord {
    fn is_empty(&self) -> bool {
        self.guard.is_empty()
            && self.forward_agent.is_none()
            && self.identity.is_none()
            && self.history.is_none()
            && self.encoding.is_none()
            && self.triggers.is_empty()
            && self.env.is_empty()
            && self.user.is_none()
            && self.port.is_none()
            && self.jumps.is_none()
            && self.route.is_none()
            && self.methods.is_none()
            && self.identity_files.is_none()
            && self.identities_only.is_none()
            && self.identity_agent.is_none()
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
enum RouteRecord {
    Direct,
    ProxyCommand { command: String },
    Socks5 { host: String, port: u16 },
    HttpConnect { host: String, port: u16 },
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum MethodRecord {
    Agent,
    PublicKey,
    KeyboardInteractive,
    Password,
}

/// `inventory` as this device saves it, policy revisions included.
pub(crate) fn to_json(inventory: &Inventory) -> Result<Vec<u8>, serde_json::Error> {
    write(inventory, VERSION, true)
}

/// As [`to_json`], with `version` in the file. The records are the same:
/// version 13 only dropped an optional field, so a reader of version 12
/// reads them. A version below 16 cannot carry host order, and a version
/// below 14 cannot carry a rule with a project (see
/// `interchange::hosts_to_json`). It holds no policy revision: each device
/// numbers its own.
pub(crate) fn to_json_at(
    inventory: &Inventory,
    version: u32,
) -> Result<Vec<u8>, serde_json::Error> {
    write(inventory, version, false)
}

fn write(
    inventory: &Inventory,
    version: u32,
    revisions: bool,
) -> Result<Vec<u8>, serde_json::Error> {
    let revision = |id: &HostId| {
        revisions
            .then(|| inventory.policy_revision(id).ok())
            .flatten()
            .filter(|r| *r != PolicyRevision::FIRST)
            .map(PolicyRevision::get)
    };
    let file = File {
        version,
        host_order: inventory
            .host_order()
            .iter()
            .map(ToString::to_string)
            .collect(),
        groups: inventory
            .groups()
            .map(|g| GroupRecord {
                id: g.id.to_string(),
                name: g.name.as_str().to_owned(),
                parent: g.parent.as_ref().map(ToString::to_string),
                settings: settings_record(&g.settings),
            })
            .collect(),
        hosts: inventory
            .hosts()
            .map(|h| HostRecord {
                id: h.id.to_string(),
                label: h.label.as_str().to_owned(),
                address: h.address.to_string(),
                notes: h.notes.clone(),
                favourite: h.favourite,
                origin: h.origin.as_ref().map(ToString::to_string),
                group: h.group.as_ref().map(ToString::to_string),
                tags: h.tags().iter().map(|t| t.as_str().to_owned()).collect(),
                settings: settings_record(&h.settings),
                forwards: h.forwards.iter().map(forward_record).collect(),
                startup: h.startup.iter().map(ToString::to_string).collect(),
                protocol: match h.protocol {
                    Protocol::Ssh => None,
                    Protocol::Telnet => Some(ProtocolRecord::Telnet),
                    Protocol::Mosh => Some(ProtocolRecord::Mosh),
                },
                policy_revision: revision(&h.id),
            })
            .collect(),
        policy_high_water: revisions
            .then(|| inventory.stored_high_water())
            .flatten()
            .map(PolicyRevision::get),
    };
    let mut bytes = serde_json::to_vec_pretty(&file)?;
    bytes.push(b'\n');
    Ok(bytes)
}

/// As [`from_json`], with the tmux settings the file held and the inventory
/// drops.
pub(crate) fn from_json_reporting(bytes: &[u8]) -> Result<(Inventory, Vec<TmuxLeftover>), String> {
    let Parts {
        groups,
        hosts,
        order,
        revisions,
        high_water,
        dropped,
    } = parts(bytes)?;
    let mut inventory =
        Inventory::new_with_order(groups, hosts, order).map_err(|e| e.to_string())?;
    for (id, revision) in revisions {
        inventory
            .set_policy_revision(&id, revision)
            .map_err(|e| e.to_string())?;
    }
    if let Some(high_water) = high_water {
        inventory.raise_high_water(high_water);
    }
    Ok((inventory, dropped))
}

/// A stored revision: 1 to [`PolicyRevision::MAX`], the bound no change
/// goes past, so every file a change saves loads again.
fn stored_revision(what: &str, value: u64) -> Result<PolicyRevision, String> {
    PolicyRevision::new(value).ok_or_else(|| {
        format!(
            "{what}: {value} is not 1 to {}; set it to a lower value, \
             such as the highest other revision in the file, or remove it",
            PolicyRevision::MAX
        )
    })
}

/// What a file holds: groups, hosts, explicit host order, the policy
/// revisions past the first, and the highest revision handed out.
pub(crate) struct Parts {
    pub(crate) groups: Vec<Group>,
    pub(crate) hosts: Vec<Host>,
    pub(crate) order: Vec<HostId>,
    pub(crate) revisions: Vec<(HostId, PolicyRevision)>,
    pub(crate) high_water: Option<PolicyRevision>,
    /// The tmux settings the file held and this build drops.
    pub(crate) dropped: Vec<TmuxLeftover>,
}

/// Whose setting a [`TmuxLeftover`] was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeftoverOwner {
    Group,
    Host,
}

/// The `tmux` and tmux-tabs values of one host or group in a file written
/// before version 17. The session name keeps only characters a session name
/// may hold (anything else reads `invalid`), so a hand-edited file cannot
/// carry text into a notice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TmuxLeftover {
    pub owner: LeftoverOwner,
    pub id: String,
    /// The session name; empty when the setting said `off`.
    pub session: Option<String>,
    pub tabs: Option<bool>,
}

fn leftover(owner: LeftoverOwner, id: &str, record: &SettingsRecord) -> Option<TmuxLeftover> {
    if record.retired_tmux.is_none() && record.retired_tabs.is_none() {
        return None;
    }
    let clean = |name: &String| {
        let valid = name.len() <= 64
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
        if valid {
            name.clone()
        } else {
            "invalid".to_owned()
        }
    };
    Some(TmuxLeftover {
        owner,
        id: id.to_owned(),
        session: record.retired_tmux.as_ref().map(clean),
        tabs: record.retired_tabs,
    })
}

/// The groups, hosts, and order a file holds, each checked on its own, before
/// the checks across them. Host names read as saved names
/// ([`HostName::parse_stored`]), so an address an earlier build accepted
/// still loads and can be corrected. O(n).
pub(crate) fn parts(bytes: &[u8]) -> Result<Parts, String> {
    let file: File = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    if !(VERSION_OLDEST..=VERSION).contains(&file.version) {
        return Err(format!(
            "it is version {}, and this build reads version {VERSION}; update Tauminus",
            file.version
        ));
    }
    let err = |what: &str, e: &dyn std::fmt::Display| format!("{what}: {e}");
    if file.host_order.len() > MAX_HOSTS {
        return Err(format!("host order holds at most {MAX_HOSTS} ids"));
    }
    let order = file
        .host_order
        .iter()
        .map(|id| HostId::parse(id))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| err("host order id", &e))?;
    let mut dropped = Vec::new();
    let groups = file
        .groups
        .into_iter()
        .map(|g| {
            dropped.extend(leftover(LeftoverOwner::Group, &g.id, &g.settings));
            Ok(Group {
                id: GroupId::parse(&g.id).map_err(|e| err("group id", &e))?,
                name: Label::parse(&g.name).map_err(|e| err("group name", &e))?,
                parent: g
                    .parent
                    .map(|p| GroupId::parse(&p))
                    .transpose()
                    .map_err(|e| err("group parent", &e))?,
                settings: settings(g.settings)?,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    let mut revisions = Vec::new();
    let hosts = file
        .hosts
        .into_iter()
        .map(|h| {
            dropped.extend(leftover(LeftoverOwner::Host, &h.id, &h.settings));
            let mut host = Host::new(
                HostId::parse(&h.id).map_err(|e| err("host id", &e))?,
                Label::parse(&h.label).map_err(|e| err("host label", &e))?,
                HostName::parse_stored(&h.address).map_err(|e| err("host address", &e))?,
            );
            host.notes = h.notes;
            host.favourite = h.favourite;
            host.origin = h
                .origin
                .map(|o| Origin::parse(&o))
                .transpose()
                .map_err(|e| err("host origin", &e))?;
            host.group = h
                .group
                .map(|g| GroupId::parse(&g))
                .transpose()
                .map_err(|e| err("host group", &e))?;
            let tags = h
                .tags
                .iter()
                .map(|t| Tag::parse(t))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| err("tag", &e))?;
            host.set_tags(tags).map_err(|e| err("tags", &e))?;
            host.settings = settings(h.settings)?;
            host.forwards = h.forwards.iter().map(forward).collect::<Result<_, _>>()?;
            host.protocol = match h.protocol {
                None => Protocol::Ssh,
                Some(ProtocolRecord::Telnet) => Protocol::Telnet,
                Some(ProtocolRecord::Mosh) => Protocol::Mosh,
            };
            host.startup = h
                .startup
                .iter()
                .map(|s| SnippetId::parse(s))
                .collect::<Result<_, _>>()
                .map_err(|e| err("startup snippet", &e))?;
            if let Some(value) = h.policy_revision {
                let revision = stored_revision("host policy revision", value)?;
                revisions.push((host.id.clone(), revision));
            }
            Ok(host)
        })
        .collect::<Result<Vec<_>, String>>()?;
    let high_water = file
        .policy_high_water
        .map(|value| stored_revision("policy high water", value))
        .transpose()?;
    Ok(Parts {
        groups,
        hosts,
        order,
        revisions,
        high_water,
        dropped,
    })
}

fn settings_record(s: &Settings) -> SettingsRecord {
    SettingsRecord {
        user: s.user.as_ref().map(ToString::to_string),
        port: s.port,
        jumps: s
            .jumps
            .as_ref()
            .map(|hops| hops.iter().map(ToString::to_string).collect()),
        route: s.route.as_ref().map(|r| match r {
            Route::Direct => RouteRecord::Direct,
            Route::ProxyCommand(command) => RouteRecord::ProxyCommand {
                command: command.clone(),
            },
            Route::Socks5 { host, port } => RouteRecord::Socks5 {
                host: host.to_string(),
                port: *port,
            },
            Route::HttpConnect { host, port } => RouteRecord::HttpConnect {
                host: host.to_string(),
                port: *port,
            },
        }),
        methods: s.methods.as_ref().map(|methods| {
            methods
                .iter()
                .map(|m| match m {
                    AuthMethod::Agent => MethodRecord::Agent,
                    AuthMethod::PublicKey => MethodRecord::PublicKey,
                    AuthMethod::KeyboardInteractive => MethodRecord::KeyboardInteractive,
                    AuthMethod::Password => MethodRecord::Password,
                })
                .collect()
        }),
        identity_files: s.identity_files.clone(),
        identities_only: s.identities_only,
        identity_agent: s.identity_agent.as_ref().map(IdentityAgent::to_config),
        guard: GuardRecord {
            enabled: s.guard.enabled,
            allow: s
                .guard
                .allow()
                .iter()
                .map(|p| p.as_str().to_owned())
                .collect(),
            deny: s
                .guard
                .deny()
                .iter()
                .map(|p| p.as_str().to_owned())
                .collect(),
        },
        forward_agent: s.forward_agent,
        identity: s.identity.as_ref().map(ToString::to_string),
        history: s.history,
        _retired: None,
        retired_tabs: None,
        encoding: s.encoding.map(|e| e.label().to_owned()),
        retired_tmux: None,
        triggers: s.triggers.iter().map(ToString::to_string).collect(),
        env: s
            .env
            .iter()
            .map(|v| EnvRecord {
                name: v.name().to_owned(),
                value: v.value().to_owned(),
            })
            .collect(),
    }
}

/// The variables as saved: valid, and no name twice.
fn env(records: &[EnvRecord]) -> Result<Vec<EnvVar>, String> {
    let vars = records
        .iter()
        .map(|v| EnvVar::parse(&v.name, &v.value))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("environment: {e}"))?;
    let sorted = tauminus_domain::env_list(vars).map_err(|e| format!("environment: {e}"))?;
    if sorted.len() < records.len() {
        return Err("environment: a variable is listed twice".into());
    }
    Ok(sorted)
}

fn guard(r: GuardRecord) -> Result<GuardSettings, String> {
    let patterns = |list: Vec<String>| {
        list.iter()
            .map(|p| Pattern::parse(p))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("guard pattern: {e}"))
    };
    GuardSettings::new(r.enabled, patterns(r.allow)?, patterns(r.deny)?)
        .map_err(|e| format!("guard: {e}"))
}

fn settings(r: SettingsRecord) -> Result<Settings, String> {
    let err = |what: &str, e: &dyn std::fmt::Display| format!("{what}: {e}");
    let host = |h: &str| HostName::parse_stored(h).map_err(|e| err("proxy host", &e));
    Ok(Settings {
        user: r
            .user
            .map(|u| UserName::parse(&u))
            .transpose()
            .map_err(|e| err("user", &e))?,
        port: match r.port {
            Some(0) => return Err("port 0".into()),
            port => port,
        },
        jumps: r
            .jumps
            .map(|hops| {
                hops.iter()
                    .map(|h| Hop::parse_stored(h))
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()
            .map_err(|e| err("jump", &e))?,
        route: r
            .route
            .map(|route| {
                Ok::<_, String>(match route {
                    RouteRecord::Direct => Route::Direct,
                    RouteRecord::ProxyCommand { command } => Route::ProxyCommand(command),
                    RouteRecord::Socks5 { host: h, port } => Route::Socks5 {
                        host: host(&h)?,
                        port,
                    },
                    RouteRecord::HttpConnect { host: h, port } => Route::HttpConnect {
                        host: host(&h)?,
                        port,
                    },
                })
            })
            .transpose()?,
        methods: r.methods.map(|methods| {
            methods
                .into_iter()
                .map(|m| match m {
                    MethodRecord::Agent => AuthMethod::Agent,
                    MethodRecord::PublicKey => AuthMethod::PublicKey,
                    MethodRecord::KeyboardInteractive => AuthMethod::KeyboardInteractive,
                    MethodRecord::Password => AuthMethod::Password,
                })
                .collect()
        }),
        identity_files: r.identity_files,
        identities_only: r.identities_only,
        identity_agent: r
            .identity_agent
            .as_deref()
            .map(IdentityAgent::parse)
            .transpose()
            .map_err(|e| err("identity agent", &e))?,
        guard: guard(r.guard)?,
        forward_agent: r.forward_agent,
        history: r.history,
        encoding: r
            .encoding
            .map(|label| {
                Encoding::parse(&label).ok_or_else(|| format!("unknown encoding {label:?}"))
            })
            .transpose()?,
        identity: r
            .identity
            .map(|i| IdentityId::parse(&i))
            .transpose()
            .map_err(|e| format!("identity: {e}"))?,
        env: env(&r.env)?,
        triggers: r
            .triggers
            .iter()
            .map(|id| TriggerSetId::parse(id))
            .collect::<Result<_, _>>()
            .map_err(|e| format!("highlight set: {e}"))?,
    })
}

fn forward_record(rule: &ForwardRule) -> ForwardRecord {
    let (kind, bind, to) = match &rule.forward {
        Forward::Local { bind, to } => (ForwardKindRecord::Local, bind, Some(to)),
        Forward::Remote { bind, to } => (ForwardKindRecord::Remote, bind, Some(to)),
        Forward::Dynamic { bind } => (ForwardKindRecord::Dynamic, bind, None),
    };
    ForwardRecord {
        id: rule.id.to_string(),
        label: rule.label.as_str().to_owned(),
        kind,
        bind: match bind.address {
            BindAddress::Loopback => "loopback".to_owned(),
            BindAddress::Any => "any".to_owned(),
            BindAddress::Ip(ip) => ip.to_string(),
        },
        port: bind.port,
        to_host: to.map(|d| d.host.to_string()),
        to_port: to.map(Destination::port),
        auto_start: rule.auto_start,
        project: rule.project.as_ref().map(ToString::to_string),
    }
}

fn forward(r: &ForwardRecord) -> Result<ForwardRule, String> {
    let err = |what: &str, e: &dyn std::fmt::Display| format!("forwarding rule {what}: {e}");
    let address = match r.bind.as_str() {
        "loopback" => BindAddress::Loopback,
        "any" => BindAddress::Any,
        ip => BindAddress::Ip(ip.parse().map_err(|e| err("bind address", &e))?),
    };
    let bind = Bind {
        address,
        port: r.port,
    };
    let to = || -> Result<Destination, String> {
        let (Some(host), Some(port)) = (&r.to_host, r.to_port) else {
            return Err("a local or remote forwarding rule needs a destination".into());
        };
        let host = HostName::parse_stored(host).map_err(|e| err("destination", &e))?;
        Destination::new(host, port).map_err(|e| err("destination", &e))
    };
    let forward = match r.kind {
        ForwardKindRecord::Local => Forward::Local { bind, to: to()? },
        ForwardKindRecord::Remote => Forward::Remote { bind, to: to()? },
        ForwardKindRecord::Dynamic => {
            if r.to_host.is_some() || r.to_port.is_some() {
                return Err("a dynamic forwarding rule has no destination".into());
            }
            Forward::Dynamic { bind }
        }
    };
    Ok(ForwardRule {
        id: ForwardId::parse(&r.id).map_err(|e| err("id", &e))?,
        label: Label::parse(&r.label).map_err(|e| err("label", &e))?,
        forward,
        auto_start: r.auto_start,
        project: r
            .project
            .as_deref()
            .map(ProjectId::parse)
            .transpose()
            .map_err(|e| err("project", &e))?,
    })
}
