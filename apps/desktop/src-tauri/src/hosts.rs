// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Saved hosts over IPC. Each change returns the whole list, so the view
//! never holds a stale copy; a list is at most 10 000 hosts.

use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use specta::Type;
use tauminus_app::{Forwards, HostBook, HostBookError, ImportReport};
use tauminus_domain::{
    Decision, Encoding, EnvError, EnvVar, Group, GroupId, GuardSettings, Hop, Host, HostId,
    HostName, HostsError, IdentityAgent, IdentityId, Inventory, Label, MAX_ENV, MAX_HOSTS,
    MAX_PATTERNS, Pattern, Protocol, Route, Settings, SnippetId, Tag, TriggerSetId, UserName,
    VerdictClass, env_list, pane_decision,
};
use tauminus_ssh::OpenSshConfig;
use tauri::State;

use crate::forwards::{ForwardSpec, parse_rule, removed_rules};
use crate::ipc::{CommandError, ErrorCode};
use crate::ssh::{AuthMethodSpec, RouteSpec, SshTargetSpec, local_user};

/// The host book, or why it could not be opened. A damaged file is kept
/// as it is and reported; the rest of the app works without saved hosts.
pub(crate) enum Hosts {
    Ready(Arc<HostBook>),
    Unavailable(String),
}

impl Hosts {
    pub(crate) fn book(&self) -> Result<&HostBook, CommandError> {
        match self {
            Self::Ready(book) => Ok(book),
            Self::Unavailable(reason) => {
                Err(CommandError::new(ErrorCode::StoreFailed, reason.clone()))
            }
        }
    }
}

/// The user's OpenSSH config, or `None` when there is no home directory.
pub(crate) struct SshConfig(pub(crate) Option<OpenSshConfig>);

/// Settings as the view edits them. Every field is optional; a missing one
/// inherits from the group.
#[derive(Debug, Clone, Default, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SettingsSpec {
    #[serde(default)]
    pub(crate) user: Option<String>,
    #[serde(default)]
    pub(crate) port: Option<u16>,
    /// `ssh -J` form, one hop each. An empty list means no jump hosts.
    #[serde(default)]
    pub(crate) jumps: Option<Vec<String>>,
    #[serde(default)]
    pub(crate) route: Option<RouteSpec>,
    #[serde(default)]
    pub(crate) methods: Option<Vec<AuthMethodSpec>>,
    #[serde(default)]
    pub(crate) identity_files: Option<Vec<String>>,
    #[serde(default)]
    pub(crate) identities_only: Option<bool>,
    /// `IdentityAgent`: `none`, `SSH_AUTH_SOCK` or a socket path; `null`
    /// or empty inherits.
    #[serde(default)]
    pub(crate) identity_agent: Option<String>,
    #[serde(default)]
    pub(crate) guard: Option<GuardSpec>,
    /// `ssh -A`; `null` inherits.
    #[serde(default)]
    pub(crate) forward_agent: Option<bool>,
    /// Record commands in the history; `null` inherits (on at the root).
    #[serde(default)]
    pub(crate) history: Option<bool>,
    /// Variables sent before the shell starts. A host's value for a name
    /// wins over its groups'.
    #[serde(default)]
    pub(crate) env: Option<Vec<EnvSpec>>,
    /// The vault identity to log in with; `null` inherits.
    #[serde(default)]
    pub(crate) identity: Option<String>,
    /// The shell's character set; `null` inherits (UTF-8 at the root).
    #[serde(default)]
    pub(crate) encoding: Option<EncodingSpec>,
    /// Highlight set ids, in precedence order; they add up with the
    /// groups', this level's first.
    #[serde(default)]
    pub(crate) triggers: Option<Vec<String>>,
}

/// A character set a host's shell may speak, by its WHATWG name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
pub(crate) enum EncodingSpec {
    #[serde(rename = "UTF-8")]
    Utf8,
    #[serde(rename = "windows-1252")]
    Windows1252,
    #[serde(rename = "windows-1251")]
    Windows1251,
    #[serde(rename = "KOI8-R")]
    Koi8R,
    #[serde(rename = "ISO-8859-2")]
    Iso8859_2,
    #[serde(rename = "Shift_JIS")]
    ShiftJis,
    #[serde(rename = "EUC-JP")]
    EucJp,
    #[serde(rename = "gb18030")]
    Gb18030,
    #[serde(rename = "Big5")]
    Big5,
    #[serde(rename = "EUC-KR")]
    EucKr,
}

impl From<EncodingSpec> for Encoding {
    fn from(spec: EncodingSpec) -> Self {
        match spec {
            EncodingSpec::Utf8 => Self::Utf8,
            EncodingSpec::Windows1252 => Self::Windows1252,
            EncodingSpec::Windows1251 => Self::Windows1251,
            EncodingSpec::Koi8R => Self::Koi8R,
            EncodingSpec::Iso8859_2 => Self::Iso8859_2,
            EncodingSpec::ShiftJis => Self::ShiftJis,
            EncodingSpec::EucJp => Self::EucJp,
            EncodingSpec::Gb18030 => Self::Gb18030,
            EncodingSpec::Big5 => Self::Big5,
            EncodingSpec::EucKr => Self::EucKr,
        }
    }
}

impl From<Encoding> for EncodingSpec {
    fn from(encoding: Encoding) -> Self {
        match encoding {
            Encoding::Utf8 => Self::Utf8,
            Encoding::Windows1252 => Self::Windows1252,
            Encoding::Windows1251 => Self::Windows1251,
            Encoding::Koi8R => Self::Koi8R,
            Encoding::Iso8859_2 => Self::Iso8859_2,
            Encoding::ShiftJis => Self::ShiftJis,
            Encoding::EucJp => Self::EucJp,
            Encoding::Gb18030 => Self::Gb18030,
            Encoding::Big5 => Self::Big5,
            Encoding::EucKr => Self::EucKr,
        }
    }
}

/// One environment variable, as OpenSSH `SetEnv NAME=value`.
#[derive(Debug, Clone, Serialize, Deserialize, Type)]
pub(crate) struct EnvSpec {
    pub(crate) name: String,
    pub(crate) value: String,
}

/// The prod guard's settings on a host or group.
#[derive(Debug, Clone, Default, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GuardSpec {
    /// `null` inherits; with no level setting it, hosts tagged `prod` are
    /// guarded.
    #[serde(default)]
    pub(crate) enabled: Option<bool>,
    /// Command globs the built-in rules never ask about.
    #[serde(default)]
    pub(crate) allow: Vec<String>,
    /// Command globs that always ask.
    #[serde(default)]
    pub(crate) deny: Vec<String>,
}

/// Why a command line needs confirmation, empty when it may run.
#[derive(Debug, Clone, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GuardVerdict {
    pub(crate) findings: Vec<GuardFinding>,
    /// The shell waits for another line before running this one.
    pub(crate) incomplete: bool,
    /// Which question the pane asks, as the domain decides it for this
    /// host (`pane_decision`).
    pub(crate) class: GuardClass,
}

/// What a verdict asks of the user, from least to most. On a host tagged
/// `prod`, `highImpact` and `unread` ask for the typed host name; the
/// others ask with the confirm dialog, or not at all for `clean`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) enum GuardClass {
    Clean,
    Ask,
    Unread,
    HighImpact,
}

impl From<VerdictClass> for GuardClass {
    fn from(class: VerdictClass) -> Self {
        match class {
            VerdictClass::Clean => Self::Clean,
            VerdictClass::Ask => Self::Ask,
            VerdictClass::Unread => Self::Unread,
            VerdictClass::HighImpact => Self::HighImpact,
        }
    }
}

#[derive(Debug, Clone, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GuardFinding {
    /// A stable rule name such as `recursive-delete`.
    pub(crate) rule: String,
    pub(crate) reason: String,
    /// The command as the shell would run it, at most 200 characters.
    pub(crate) command: String,
}

#[derive(Debug, Clone, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GroupView {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) parent: Option<String>,
    pub(crate) settings: SettingsSpec,
}

#[derive(Debug, Clone, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HostView {
    pub(crate) notes: String,
    pub(crate) favourite: bool,
    pub(crate) id: String,
    pub(crate) label: String,
    pub(crate) address: String,
    pub(crate) group: Option<String>,
    pub(crate) tags: Vec<String>,
    pub(crate) settings: SettingsSpec,
    /// What a connect would use, with the group settings applied, or `null`
    /// when the settings cannot connect; `problem` then says why.
    pub(crate) target: Option<SshTargetSpec>,
    pub(crate) problem: Option<String>,
    /// Commands typed into this host are checked by the prod guard.
    pub(crate) guarded: bool,
    /// The agent is forwarded, by the host's setting or a group's.
    pub(crate) forwards_agent: bool,
    pub(crate) forwards: Vec<ForwardSpec>,
    /// Ids of the snippets typed into each new shell, in order.
    pub(crate) startup: Vec<String>,
    pub(crate) protocol: ProtocolSpec,
}

/// How a saved host is reached.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ProtocolSpec {
    #[default]
    Ssh,
    /// Clear text, for devices and old systems.
    Telnet,
    /// Signs in over SSH; the terminal runs over Mosh.
    Mosh,
}

impl From<ProtocolSpec> for Protocol {
    fn from(spec: ProtocolSpec) -> Self {
        match spec {
            ProtocolSpec::Ssh => Self::Ssh,
            ProtocolSpec::Telnet => Self::Telnet,
            ProtocolSpec::Mosh => Self::Mosh,
        }
    }
}

impl From<Protocol> for ProtocolSpec {
    fn from(protocol: Protocol) -> Self {
        match protocol {
            Protocol::Ssh => Self::Ssh,
            Protocol::Telnet => Self::Telnet,
            Protocol::Mosh => Self::Mosh,
        }
    }
}

#[derive(Debug, Clone, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HostsView {
    pub(crate) groups: Vec<GroupView>,
    pub(crate) hosts: Vec<HostView>,
    pub(crate) order: Vec<String>,
    /// The revision of the list shown: a later list has a higher one, so a
    /// reply that arrives late never replaces a newer view. Saturates.
    pub(crate) revision: u32,
}

#[derive(Debug, Clone, Deserialize, Type)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub(crate) enum HostMoveTarget {
    AfterLocal,
    Before { id: String },
    After { id: String },
    StepUp,
    StepDown,
}

#[derive(Debug, Clone, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HostMoveResult {
    pub(crate) moved: bool,
    pub(crate) view: HostsView,
}

#[derive(Debug, Clone, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HostInput {
    /// Omitted keeps the saved notes. An empty string clears them.
    #[serde(default)]
    pub(crate) notes: Option<String>,
    /// Omitted keeps the saved flag.
    #[serde(default)]
    pub(crate) favourite: Option<bool>,
    /// Absent for a new host.
    #[serde(default)]
    pub(crate) id: Option<String>,
    pub(crate) label: String,
    pub(crate) address: String,
    #[serde(default)]
    pub(crate) group: Option<String>,
    #[serde(default)]
    pub(crate) tags: Vec<String>,
    #[serde(default)]
    pub(crate) settings: SettingsSpec,
    /// Absent keeps the rules saved now.
    #[serde(default)]
    pub(crate) forwards: Option<Vec<ForwardSpec>>,
    /// Absent keeps the startup snippets saved now.
    #[serde(default)]
    pub(crate) startup: Option<Vec<String>>,
    /// Absent is SSH.
    #[serde(default)]
    pub(crate) protocol: ProtocolSpec,
}

#[derive(Debug, Clone, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GroupInput {
    #[serde(default)]
    pub(crate) id: Option<String>,
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) parent: Option<String>,
    #[serde(default)]
    pub(crate) settings: SettingsSpec,
}

#[derive(Debug, Clone, Serialize, Type)]
pub(crate) struct SkippedHost {
    pub(crate) alias: String,
    pub(crate) reason: String,
}

#[derive(Debug, Clone, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ImportResult {
    pub(crate) added: u32,
    /// How many were skipped; `skipped` lists the first 50 for another
    /// client's file or a cloud, and every one for `~/.ssh/config`, whose
    /// import takes at most 10 000 chosen aliases.
    pub(crate) skipped_count: u32,
    pub(crate) skipped: Vec<SkippedHost>,
    pub(crate) view: HostsView,
    /// Set when a timed import's write could not be confirmed durable, as
    /// a file import's can: the hosts are saved and shown, and may be lost
    /// after a crash. `~/.ssh/config` carries it beside the result instead.
    pub(crate) durability_warning: Option<String>,
}

impl From<HostBookError> for CommandError {
    fn from(error: HostBookError) -> Self {
        let code = match &error {
            HostBookError::Hosts(_) => ErrorCode::InvalidArgument,
            HostBookError::Store(_) | HostBookError::Config { .. } => ErrorCode::StoreFailed,
            HostBookError::TimedOut => ErrorCode::TimedOut,
        };
        Self::new(code, error.to_string())
    }
}

fn invalid(error: impl std::fmt::Display) -> CommandError {
    CommandError::new(ErrorCode::InvalidArgument, error.to_string())
}

/// The list in force now, at its revision, as every reply that carries the
/// host list shows it: no older than the change the reply is for. Reads
/// without waiting for the list's lock.
pub(crate) fn listed(book: &HostBook) -> HostsView {
    let shown = book.revised();
    view(&shown.inventory, shown.revision)
}

fn view(inventory: &Inventory, revision: u64) -> HostsView {
    let me = local_user().ok().and_then(|u| UserName::parse(&u).ok());
    HostsView {
        revision: u32::try_from(revision).unwrap_or(u32::MAX),
        order: inventory
            .host_order()
            .iter()
            .map(ToString::to_string)
            .collect(),
        groups: inventory
            .groups()
            .map(|g| GroupView {
                id: g.id.to_string(),
                name: g.name.as_str().to_owned(),
                parent: g.parent.as_ref().map(ToString::to_string),
                settings: settings_spec(&g.settings),
            })
            .collect(),
        hosts: inventory
            .fallback_hosts()
            .into_iter()
            .map(|h| {
                let resolved = me
                    .as_ref()
                    .ok_or_else(|| "the local user name is unknown".to_owned())
                    .and_then(|me| {
                        inventory
                            .resolve_route(&h.id, me)
                            .map_err(|e| e.to_string())
                    });
                let forwards_agent = inventory.forwards_agent(&h.id).unwrap_or(false);
                let (target, problem) = if h.protocol == Protocol::Telnet {
                    let problem = inventory.telnet_target(&h.id).err();
                    (None, problem.map(|e| e.to_string()))
                } else {
                    match resolved {
                        // Files and forwards could still go that way, but
                        // the terminal could not: UDP goes straight to it.
                        Ok(target)
                            if h.protocol == Protocol::Mosh
                                && (!target.jumps.is_empty() || target.route != Route::Direct) =>
                        {
                            (
                                Some(SshTargetSpec::from(&target)),
                                Some(tauminus_app::MoshOpenError::Routed.to_string()),
                            )
                        }
                        Ok(target) => (Some(SshTargetSpec::from(&target)), None),
                        Err(problem) => (None, Some(problem)),
                    }
                };
                HostView {
                    notes: h.notes.clone(),
                    favourite: h.favourite,
                    id: h.id.to_string(),
                    label: h.label.as_str().to_owned(),
                    address: h.address.to_string(),
                    group: h.group.as_ref().map(ToString::to_string),
                    tags: h.tags().iter().map(|t| t.as_str().to_owned()).collect(),
                    settings: settings_spec(&h.settings),
                    target,
                    problem,
                    guarded: inventory.guarded(&h.id).unwrap_or(false),
                    forwards_agent,
                    forwards: h.forwards.iter().map(ForwardSpec::from).collect(),
                    startup: h.startup.iter().map(ToString::to_string).collect(),
                    protocol: h.protocol.into(),
                }
            })
            .collect(),
    }
}

fn settings_spec(s: &Settings) -> SettingsSpec {
    SettingsSpec {
        user: s.user.as_ref().map(ToString::to_string),
        port: s.port,
        jumps: s
            .jumps
            .as_ref()
            .map(|hops| hops.iter().map(ToString::to_string).collect()),
        route: s.route.as_ref().map(RouteSpec::from),
        methods: s
            .methods
            .as_ref()
            .map(|m| m.iter().copied().map(AuthMethodSpec::from).collect()),
        identity_files: s.identity_files.as_ref().map(|files| {
            files
                .iter()
                .map(|f| f.to_string_lossy().into_owned())
                .collect()
        }),
        identities_only: s.identities_only,
        identity_agent: s.identity_agent.as_ref().map(IdentityAgent::to_config),
        forward_agent: s.forward_agent,
        history: s.history,
        encoding: s.encoding.map(EncodingSpec::from),
        identity: s.identity.as_ref().map(ToString::to_string),
        triggers: (!s.triggers.is_empty())
            .then(|| s.triggers.iter().map(ToString::to_string).collect()),
        env: (!s.env.is_empty()).then(|| {
            s.env
                .iter()
                .map(|v| EnvSpec {
                    name: v.name().to_owned(),
                    value: v.value().to_owned(),
                })
                .collect()
        }),
        guard: (!s.guard.is_empty()).then(|| GuardSpec {
            enabled: s.guard.enabled,
            allow: s.guard.allow().iter().map(ToString::to_string).collect(),
            deny: s.guard.deny().iter().map(ToString::to_string).collect(),
        }),
    }
}

fn env_vars(spec: Option<Vec<EnvSpec>>) -> Result<Vec<EnvVar>, CommandError> {
    let vars = spec.unwrap_or_default();
    if vars.len() > MAX_ENV {
        return Err(invalid(EnvError::TooMany));
    }
    let parsed = vars
        .iter()
        .map(|v| EnvVar::parse(&v.name, &v.value).map_err(invalid))
        .collect::<Result<Vec<_>, _>>()?;
    let sorted = env_list(parsed).map_err(invalid)?;
    if sorted.len() < vars.len() {
        return Err(invalid("an environment variable is listed twice"));
    }
    Ok(sorted)
}

fn guard_settings(spec: Option<GuardSpec>) -> Result<GuardSettings, CommandError> {
    let Some(spec) = spec else {
        return Ok(GuardSettings::default());
    };
    let patterns = |list: Vec<String>| {
        if list.len() > MAX_PATTERNS {
            return Err(invalid(format!("at most {MAX_PATTERNS} patterns")));
        }
        list.iter()
            .map(|p| Pattern::parse(p).map_err(invalid))
            .collect::<Result<Vec<_>, _>>()
    };
    GuardSettings::new(spec.enabled, patterns(spec.allow)?, patterns(spec.deny)?).map_err(invalid)
}

/// Most entries in one list field, against oversized input.
const MAX_LIST: usize = 32;
/// Longest identity file path accepted, in bytes; `PATH_MAX` on Linux.
const MAX_PATH: usize = 4096;

#[expect(
    clippy::too_many_lines,
    reason = "one check per setting the view may send, in the order Settings has them"
)]
fn settings(spec: SettingsSpec) -> Result<Settings, CommandError> {
    let too_long = |what: &str| invalid(format!("at most {MAX_LIST} {what}"));
    if spec.jumps.as_ref().is_some_and(|j| j.len() > MAX_LIST) {
        return Err(too_long("jump hosts"));
    }
    if spec
        .identity_files
        .as_ref()
        .is_some_and(|f| f.len() > MAX_LIST)
    {
        return Err(too_long("identity files"));
    }
    if spec
        .identity_files
        .iter()
        .flatten()
        .any(|f| f.is_empty() || f.len() > MAX_PATH)
    {
        return Err(invalid(
            "an identity file path is empty or longer than 4096 bytes",
        ));
    }
    if spec
        .methods
        .as_ref()
        .is_some_and(|m| m.is_empty() || m.len() > MAX_LIST)
    {
        return Err(invalid(
            "list between 1 and 32 auth methods, or none to inherit",
        ));
    }
    let host = |h: &str| HostName::parse(h).map_err(invalid);
    Ok(Settings {
        user: spec
            .user
            .filter(|u| !u.is_empty())
            .map(|u| UserName::parse(&u))
            .transpose()
            .map_err(invalid)?,
        port: match spec.port {
            Some(0) => return Err(invalid("port must be between 1 and 65535")),
            port => port,
        },
        jumps: spec
            .jumps
            .map(|hops| {
                hops.iter()
                    .map(|h| Hop::parse(h))
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()
            .map_err(invalid)?,
        route: spec
            .route
            .map(|route| {
                Ok::<_, CommandError>(match route {
                    RouteSpec::Direct => Route::Direct,
                    RouteSpec::ProxyCommand { command } => {
                        if command.trim().is_empty() || command.len() > 4096 {
                            return Err(invalid("ProxyCommand is empty or too long"));
                        }
                        Route::ProxyCommand(command)
                    }
                    RouteSpec::Socks5 { host: h, port } => Route::Socks5 {
                        host: host(&h)?,
                        port,
                    },
                    RouteSpec::HttpConnect { host: h, port } => Route::HttpConnect {
                        host: host(&h)?,
                        port,
                    },
                })
            })
            .transpose()?,
        methods: spec
            .methods
            .map(|m| m.into_iter().map(Into::into).collect()),
        identity_files: spec
            .identity_files
            .map(|files| files.into_iter().map(PathBuf::from).collect()),
        identities_only: spec.identities_only,
        identity_agent: spec
            .identity_agent
            .filter(|a| !a.trim().is_empty())
            .map(|a| IdentityAgent::parse(&a))
            .transpose()
            .map_err(invalid)?,
        guard: guard_settings(spec.guard)?,
        forward_agent: spec.forward_agent,
        history: spec.history,
        encoding: spec.encoding.map(Encoding::from),
        triggers: spec
            .triggers
            .unwrap_or_default()
            .iter()
            .map(|id| TriggerSetId::parse(id))
            .collect::<Result<_, _>>()
            .map_err(invalid)?,
        env: env_vars(spec.env)?,
        identity: spec
            .identity
            .filter(|i| !i.is_empty())
            .map(|i| IdentityId::parse(&i))
            .transpose()
            .map_err(invalid)?,
    })
}

/// A `ProxyCommand` reaches a shell, so the webview may keep one it was
/// given, unchanged, but never add or change one. They come from importing
/// `~/.ssh/config`, which the user wrote.
fn keep_proxy_command(requested: &Settings, stored: Option<&Settings>) -> Result<(), HostsError> {
    let is_command = matches!(requested.route, Some(Route::ProxyCommand(_)));
    if is_command && stored.and_then(|s| s.route.as_ref()) != requested.route.as_ref() {
        return Err(HostsError::Target(
            "a ProxyCommand can only come from importing ~/.ssh/config".into(),
        ));
    }
    Ok(())
}

fn parse_host(book: &HostBook, input: HostInput) -> Result<Host, CommandError> {
    let id = match input.id {
        Some(id) => HostId::parse(&id),
        None => book.new_host_id(),
    }
    .map_err(invalid)?;
    let mut host = Host::new(
        id,
        Label::parse(&input.label).map_err(invalid)?,
        HostName::parse(input.address.trim()).map_err(invalid)?,
    );
    host.group = input
        .group
        .map(|g| GroupId::parse(&g))
        .transpose()
        .map_err(invalid)?;
    if input.tags.len() > tauminus_domain::MAX_TAGS {
        return Err(invalid(HostsError::TooManyTags));
    }
    let tags = input
        .tags
        .iter()
        .map(|t| Tag::parse(t))
        .collect::<Result<Vec<_>, _>>()
        .map_err(invalid)?;
    host.set_tags(tags).map_err(invalid)?;
    host.settings = settings(input.settings)?;
    if let Some(forwards) = input.forwards {
        if forwards.len() > tauminus_domain::MAX_FORWARDS {
            return Err(invalid(tauminus_domain::ForwardError::TooMany));
        }
        host.forwards = forwards
            .into_iter()
            .map(|spec| parse_rule(spec, || book.new_forward_id().map_err(invalid)))
            .collect::<Result<_, _>>()?;
    }
    host.protocol = input.protocol.into();
    if let Some(startup) = input.startup {
        if startup.len() > tauminus_domain::MAX_STARTUP {
            return Err(invalid(HostsError::Startup));
        }
        host.startup = startup
            .iter()
            .map(|id| SnippetId::parse(id))
            .collect::<Result<_, _>>()
            .map_err(invalid)?;
    }
    Ok(host)
}

/// What a save leaves as stored because the view did not send it.
#[derive(Debug, Default, Clone, Copy)]
struct Keep<'a> {
    notes: Option<&'a str>,
    favourite: Option<bool>,
    forwards: bool,
    startup: bool,
}

/// Saves `host`, keeping its stored `ProxyCommand` and, when the view sent
/// none, its stored forwarding rules and startup snippets.
fn put_host(inventory: &mut Inventory, mut host: Host, keep: Keep<'_>) -> Result<(), HostsError> {
    let stored = inventory.host(&host.id);
    keep_proxy_command(&host.settings, stored.map(|h| &h.settings))?;
    if let Some(stored) = stored {
        // The view never sends where a host came from: an edit keeps it.
        host.origin.clone_from(&stored.origin);
        if keep.forwards {
            host.forwards.clone_from(&stored.forwards);
        }
        if keep.startup {
            host.startup.clone_from(&stored.startup);
        }
    }
    keep.notes
        .or_else(|| stored.map(|h| h.notes.as_str()))
        .unwrap_or_default()
        .clone_into(&mut host.notes);
    host.favourite = keep
        .favourite
        .or_else(|| stored.map(|h| h.favourite))
        .unwrap_or_default();
    inventory.put_host_first(host)
}

fn parse_group(book: &HostBook, input: GroupInput) -> Result<Group, CommandError> {
    Ok(Group {
        id: match input.id {
            Some(id) => GroupId::parse(&id),
            None => book.new_group_id(),
        }
        .map_err(invalid)?,
        name: Label::parse(&input.name).map_err(invalid)?,
        parent: input
            .parent
            .map(|p| GroupId::parse(&p))
            .transpose()
            .map_err(invalid)?,
        settings: settings(input.settings)?,
    })
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn hosts_list(hosts: State<'_, Hosts>) -> Result<HostsView, CommandError> {
    Ok(listed(hosts.book()?))
}

/// Moves a saved host relative to another row or by one step in the sidebar.
#[tauri::command]
#[specta::specta]
pub(crate) async fn host_move(
    hosts: State<'_, Hosts>,
    id: String,
    target: HostMoveTarget,
    fallback: Option<Vec<String>>,
) -> Result<HostMoveResult, CommandError> {
    use tauminus_domain::HostMoveTarget as Target;

    let id = HostId::parse(&id).map_err(invalid)?;
    let target = match target {
        HostMoveTarget::AfterLocal => Target::AfterLocal,
        HostMoveTarget::Before { id } => Target::Before(HostId::parse(&id).map_err(invalid)?),
        HostMoveTarget::After { id } => Target::After(HostId::parse(&id).map_err(invalid)?),
        HostMoveTarget::StepUp => Target::StepUp,
        HostMoveTarget::StepDown => Target::StepDown,
    };
    let fallback = fallback.unwrap_or_default();
    if fallback.len() > MAX_HOSTS {
        return Err(invalid(format!(
            "at most {MAX_HOSTS} host ids in the fallback order"
        )));
    }
    let fallback = fallback
        .iter()
        .map(|id| HostId::parse(id))
        .collect::<Result<Vec<_>, _>>()
        .map_err(invalid)?;
    let book = hosts.book()?;
    let (_, moved) = book.move_host_with_fallback(&id, target, &fallback).await?;
    Ok(HostMoveResult {
        moved,
        view: listed(book),
    })
}

/// Adds a host, or replaces the one with the same id.
#[tauri::command]
#[specta::specta]
pub(crate) async fn host_save(
    hosts: State<'_, Hosts>,
    forwards: State<'_, Arc<Forwards>>,
    gate: State<'_, crate::sync::Gate>,
    mut host: HostInput,
) -> Result<HostsView, CommandError> {
    let notes = host.notes.take();
    let book = hosts.book()?;
    let keep = Keep {
        notes: notes.as_deref(),
        favourite: host.favourite,
        forwards: host.forwards.is_none(),
        startup: host.startup.is_none(),
    };
    let host = parse_host(book, host)?;
    let id = host.id.clone();
    let library = gate.library_before().await;
    let mut before = Inventory::default();
    let inventory = book
        .edit(|inventory| {
            before = inventory.clone();
            put_host(inventory, host, keep)
        })
        .await?;
    gate.hosts_edited(library, &before, &inventory).await;
    reconcile_rules(&forwards, &id, &before, &inventory);
    stop_moved(&forwards, &before, &inventory);
    Ok(listed(book))
}

fn reconcile_rules(forwards: &Forwards, id: &HostId, before: &Inventory, inventory: &Inventory) {
    // A running rule that was removed stops, so nothing keeps listening
    // where the list no longer says. One that was only edited keeps running
    // as it started until the user applies the change; a new name takes
    // effect at once.
    let rules = |inventory: &Inventory| {
        inventory
            .host(id)
            .map(|h| h.forwards.clone())
            .unwrap_or_default()
    };
    let saved = rules(inventory);
    for rule in removed_rules(&rules(before), &saved) {
        forwards.stop(id, &rule);
    }
    forwards.renamed(id, &saved);
}

#[derive(Deserialize, Type)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub(crate) enum ForwardEditSpec {
    Save { rule: ForwardSpec },
    Port { id: String, port: u16 },
    Delete { id: String },
}

/// Applies a tunnel card's change to the latest host under the inventory lock.
#[tauri::command]
#[specta::specta]
pub(crate) async fn host_edit_forward(
    hosts: State<'_, Hosts>,
    forwards: State<'_, Arc<Forwards>>,
    gate: State<'_, crate::sync::Gate>,
    id: String,
    edit: ForwardEditSpec,
) -> Result<HostsView, CommandError> {
    use tauminus_app::ForwardEdit;
    use tauminus_domain::ForwardId;
    let book = hosts.book()?;
    let id = HostId::parse(&id).map_err(invalid)?;
    let change = match edit {
        ForwardEditSpec::Save { rule } => {
            let new = rule.id.is_none();
            let rule = parse_rule(rule, || book.new_forward_id().map_err(invalid))?;
            if new {
                ForwardEdit::Add(rule)
            } else {
                ForwardEdit::Replace(rule)
            }
        }
        ForwardEditSpec::Port { id, port } => {
            ForwardEdit::Port(ForwardId::parse(&id).map_err(invalid)?, port)
        }
        ForwardEditSpec::Delete { id } => {
            ForwardEdit::Delete(ForwardId::parse(&id).map_err(invalid)?)
        }
    };
    let library = gate.library_before().await;
    let (before, inventory) = book.edit_forward(&id, change).await?;
    gate.hosts_edited(library, &before, &inventory).await;
    reconcile_rules(&forwards, &id, &before, &inventory);
    Ok(listed(book))
}

/// Changes the picker flag without resubmitting connection settings or notes.
#[tauri::command]
#[specta::specta]
pub(crate) async fn host_set_favourite(
    hosts: State<'_, Hosts>,
    gate: State<'_, crate::sync::Gate>,
    id: String,
    favourite: bool,
) -> Result<HostsView, CommandError> {
    let id = HostId::parse(&id).map_err(invalid)?;
    let library = gate.library_before().await;
    let book = hosts.book()?;
    let (before, after) = book
        .edit_both(|inventory| inventory.set_favourite(&id, favourite))
        .await?;
    gate.hosts_edited(library, &before, &after).await;
    Ok(listed(book))
}

/// Limits typed in Add host's Advanced, for one try. An absent one is the
/// Connections setting's.
#[derive(Debug, Clone, Copy, Default, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LinkLimitsSpec {
    /// Seconds a connect may take, 5 to 120.
    #[serde(default)]
    pub(crate) timeout: Option<u32>,
    /// Seconds between keepalives, 0 to 300; 0 turns them off.
    #[serde(default)]
    pub(crate) keepalive: Option<u32>,
}

/// The changed host key the user chose to replace, as `host_test` named it.
#[derive(Debug, Clone, Deserialize, Type)]
pub(crate) struct KeyReplacementSpec {
    pub(crate) host: String,
    pub(crate) port: u16,
    /// `SHA256:…`, the presented key the user saw.
    pub(crate) fingerprint: String,
}

/// How a try of a host went, when it reached the host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum HostTestView {
    /// Signed in, and closed again.
    Connected,
    /// The host presented another key than the one saved for it, so the try
    /// stopped before signing in. `replaceable` is false when a saved line
    /// is in `~/.ssh` or names other hosts too: Tauminus never edits those.
    HostKeyChanged {
        host: String,
        port: u16,
        algorithm: String,
        fingerprint: String,
        saved_algorithm: String,
        saved_fingerprint: String,
        /// The saved line, as `file:line`.
        recorded: String,
        replaceable: bool,
        /// A line for the host in that file also names other hosts, or is a
        /// pattern, so removing the host's lines there would unpin them.
        shared: bool,
    },
}

/// The Connections settings' ranges, which a try's limits keep to.
const TIMEOUT_SECONDS: std::ops::RangeInclusive<u32> = 5..=120;
const KEEPALIVE_SECONDS: std::ops::RangeInclusive<u32> = 0..=300;

fn apply_limits(
    limits: LinkLimitsSpec,
    tuning: &mut tauminus_domain::LinkTuning,
) -> Result<(), CommandError> {
    use std::time::Duration;
    if let Some(seconds) = limits.timeout {
        if !TIMEOUT_SECONDS.contains(&seconds) {
            return Err(invalid("the connect timeout must be 5 to 120 seconds"));
        }
        tuning.connect_timeout = Duration::from_secs(seconds.into());
    }
    if let Some(seconds) = limits.keepalive {
        if !KEEPALIVE_SECONDS.contains(&seconds) {
            return Err(invalid("the keepalive must be 0 to 300 seconds"));
        }
        tuning.keepalive = (seconds > 0).then(|| Duration::from_secs(seconds.into()));
    }
    Ok(())
}

/// Tries `host` before it is saved (spec 4.1-R5): signs in once, as the
/// host would once saved with its group's settings, and closes the
/// connection. Nothing is saved. Questions for the user arrive on
/// `on_prompt`, as for `host_connect`.
///
/// A `ProxyCommand` is refused, as `host_save` refuses one, unless it is
/// the saved host's own (ADR 0005). With `replace`, a changed host key that
/// is the one named there replaces the saved key, when only Tauminus's own
/// file holds it (ADR 0004).
#[tauri::command]
#[specta::specta]
#[expect(
    clippy::too_many_arguments,
    reason = "Tauri passes each IPC argument separately"
)]
pub(crate) async fn host_test(
    hosts: State<'_, Hosts>,
    vault: State<'_, Arc<tauminus_app::vault::Vault>>,
    gate: State<'_, crate::sync::Gate>,
    ssh: State<'_, tauminus_app::SshSessions>,
    broker: State<'_, Arc<crate::ssh::PromptBroker>>,
    host: HostInput,
    limits: Option<LinkLimitsSpec>,
    replace: Option<KeyReplacementSpec>,
    on_prompt: tauri::ipc::Channel<crate::ssh::PromptRequest>,
) -> Result<HostTestView, CommandError> {
    let book = hosts.book()?;
    let host = parse_host(book, host)?;
    if host.protocol == Protocol::Telnet {
        return Err(invalid("a Telnet host has no SSH sign-in to try"));
    }
    let mut draft = draft_of(book, host).await?;
    apply_limits(limits.unwrap_or_default(), &mut draft.target.tuning)?;
    // Before the credentials are read or anything is dialled, as every login
    // does: a saved host that waits for a review, or an identity that does,
    // reads nothing of the vault and reaches nothing. A host not saved yet
    // has nothing noted.
    gate.check_with(book, &draft.host, draft.identity.as_ref())
        .await?;
    let login = tauminus_app::Login::for_draft(draft, &vault)
        .await
        .map_err(|error| match error {
            tauminus_app::LoginError::Vault(error) => error.into(),
            other => invalid(other),
        })?;
    let revisions = gate.sign_in_changes(&login.host, login.identity.as_ref());
    let login = login.with_sign_in_sources(revisions);
    gate.check_with(book, &login.host, login.identity.as_ref())
        .await?;
    let replace = replace.map(|r| tauminus_app::ports::KeyReplacement {
        host: r.host,
        port: r.port,
        fingerprint: r.fingerprint,
    });
    let prompter = crate::ssh::prompter(&broker, on_prompt);
    match ssh.probe(&login, prompter, replace.as_ref()).await {
        Ok(()) => Ok(HostTestView::Connected),
        Err(tauminus_app::ports::ConnectError::HostKeyChanged {
            host,
            port,
            fingerprint,
            recorded,
            detail,
        }) => Ok(HostTestView::HostKeyChanged {
            host,
            port,
            algorithm: detail.algorithm,
            fingerprint,
            saved_algorithm: detail.saved_algorithm,
            saved_fingerprint: detail.saved_fingerprint,
            recorded,
            replaceable: detail.replaceable,
            shared: detail.shared,
        }),
        Err(error) => Err(crate::ssh::connect_failed(&error)),
    }
}

/// `host` resolved as `host_save` would store it, in a copy of the saved
/// list, so its groups and the Connections settings apply. Nothing is saved.
async fn draft_of(book: &HostBook, host: Host) -> Result<tauminus_app::Draft, CommandError> {
    let me = UserName::parse(&local_user()?).map_err(invalid)?;
    tauminus_app::Login::draft(book, &me, |inventory| {
        let id = host.id.clone();
        let keep = Keep {
            forwards: true,
            startup: true,
            ..Keep::default()
        };
        put_host(inventory, host, keep)?;
        Ok(id)
    })
    .await
    .map_err(invalid)
}

/// Who a host signs in as, before it is tried or saved.
#[derive(Debug, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HostLoginView {
    /// The user from the host, its groups or the Connections settings. A
    /// vault identity that names a user signs in as that one instead
    /// (ADR 0007).
    user: String,
    /// The port, the host's own or the one it inherits.
    port: u16,
    /// The methods a try offers, in order: the host's own, or those it
    /// inherits. A vault key is offered only when one of them takes keys.
    methods: Vec<AuthMethodSpec>,
    /// The vault identity the host signs in with, if any.
    identity: Option<LoginIdentityView>,
}

/// The vault identity a host signs in with, as far as it can be read now.
#[derive(Debug, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LoginIdentityView {
    id: String,
    /// From a group or the Connections settings, not the host's own.
    inherited: bool,
    /// Its name and user. Absent while the vault is locked, or when no
    /// identity has the id.
    name: Option<String>,
    user: Option<String>,
    /// The vault is locked, so what the identity holds is not known yet.
    locked: bool,
}

/// Resolves `host` as `host_test` would try it, without connecting, and
/// says who it signs in as: the user and port, and the vault identity that
/// applies, read without counting as use of the vault. Nothing is saved.
#[tauri::command]
#[specta::specta]
pub(crate) async fn host_login(
    hosts: State<'_, Hosts>,
    vault: State<'_, Arc<tauminus_app::vault::Vault>>,
    host: HostInput,
) -> Result<HostLoginView, CommandError> {
    let book = hosts.book()?;
    let host = parse_host(book, host)?;
    let own = host.settings.identity.is_some();
    let draft = draft_of(book, host).await?;
    let destination = &draft.target.destination;
    let identity = match draft.identity {
        None => None,
        Some(id) => {
            let (summary, locked) = match vault.peek(id.as_str()).await {
                Ok(summary) => (summary, false),
                Err(tauminus_app::vault::VaultError::Locked) => (None, true),
                // No vault, or one that cannot be read: nothing to show.
                Err(_) => (None, false),
            };
            Some(LoginIdentityView {
                id: id.as_str().to_owned(),
                inherited: !own,
                name: summary.as_ref().map(|s| s.name.clone()),
                user: summary.and_then(|s| s.user),
                locked,
            })
        }
    };
    Ok(HostLoginView {
        user: destination.user.as_str().to_owned(),
        port: destination.port,
        methods: draft
            .target
            .auth
            .methods
            .iter()
            .copied()
            .map(AuthMethodSpec::from)
            .collect(),
        identity,
    })
}

/// Copies an existing saved record without trusting settings from the view.
#[tauri::command]
#[specta::specta]
pub(crate) async fn host_duplicate(
    hosts: State<'_, Hosts>,
    gate: State<'_, crate::sync::Gate>,
    id: String,
) -> Result<HostsView, CommandError> {
    let book = hosts.book()?;
    let source = HostId::parse(&id).map_err(invalid)?;
    let copy_id = book.new_host_id().map_err(invalid)?;
    let before = book.snapshot().await;
    let mut after = before.clone();
    after.duplicate_host(&source, copy_id).map_err(invalid)?;
    // A new id has no sync review note. Only copy configuration that has cleared review.
    gate.check(&hosts, &source).await?;
    if !book.replace_if(&before, after.clone()).await? {
        return Err(CommandError::new(
            ErrorCode::StoreFailed,
            "Saved hosts changed while duplicating. Try again.",
        ));
    }
    Ok(listed(book))
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn host_delete(
    hosts: State<'_, Hosts>,
    forwards: State<'_, Arc<Forwards>>,
    settings: State<'_, crate::settings::Settings>,
    installs: State<'_, crate::runtime_install::InstallState>,
    id: String,
) -> Result<HostsView, CommandError> {
    let id = HostId::parse(&id).map_err(invalid)?;
    let book = hosts.book()?;
    book.edit(|inventory| inventory.remove_host(&id).map(drop))
        .await?;
    forwards.stop_host(&id);
    // The host's install rows and slot go with it (ADR 0042).
    if let Some(installs) = &installs.0 {
        installs
            .forget(&tauminus_domain::HostRef::Saved(id.clone()))
            .await;
    }
    // The host is gone; its setting overrides go with it. A failure leaves
    // them for the next start's cleanup, so it does not fail the delete.
    if let Ok(book) = settings.book()
        && let Err(error) = book.prune_host(&id).await
    {
        tracing::warn!(%error, "could not drop a deleted host's setting overrides");
    }
    Ok(listed(book))
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn group_save(
    hosts: State<'_, Hosts>,
    forwards: State<'_, Arc<Forwards>>,
    gate: State<'_, crate::sync::Gate>,
    group: GroupInput,
) -> Result<HostsView, CommandError> {
    let book = hosts.book()?;
    let group = parse_group(book, group)?;
    let library = gate.library_before().await;
    let mut before = Inventory::default();
    let inventory = book
        .edit(|inventory| {
            before = inventory.clone();
            keep_proxy_command(
                &group.settings,
                inventory.group(&group.id).map(|g| &g.settings),
            )?;
            inventory.put_group(group)
        })
        .await?;
    gate.hosts_edited(library, &before, &inventory).await;
    stop_moved(&forwards, &before, &inventory);
    Ok(listed(book))
}

/// Stops the running rules of every host an edit pointed elsewhere: a
/// new address, user, port, jump host, route, identity, or session option,
/// from the host or a group. A rule keeps forwarding only to where its host
/// still points. O(H·d) for H hosts at depth d.
fn stop_moved(forwards: &Forwards, before: &Inventory, after: &Inventory) {
    for host in moved_hosts(before, after) {
        forwards.stop_host(&host);
    }
}

fn moved_hosts(before: &Inventory, after: &Inventory) -> Vec<HostId> {
    // The name a host without a user logs in as, as a connect resolves it.
    let Some(me) = local_user().ok().and_then(|u| UserName::parse(&u).ok()) else {
        return Vec::new();
    };
    after
        .hosts()
        .filter(|host| before.host(&host.id).is_some())
        .filter(|host| {
            before.resolve(&host.id, &me) != after.resolve(&host.id, &me)
                || before.identity(&host.id) != after.identity(&host.id)
        })
        .map(|host| host.id.clone())
        .collect()
}

/// Removes a group. Its hosts and subgroups move to its parent.
#[tauri::command]
#[specta::specta]
pub(crate) async fn group_delete(
    hosts: State<'_, Hosts>,
    forwards: State<'_, Arc<Forwards>>,
    gate: State<'_, crate::sync::Gate>,
    id: String,
) -> Result<HostsView, CommandError> {
    let id = GroupId::parse(&id).map_err(invalid)?;
    let library = gate.library_before().await;
    let mut before = Inventory::default();
    let book = hosts.book()?;
    let inventory = book
        .edit(|inventory| {
            before = inventory.clone();
            inventory.remove_group(&id).map(drop)
        })
        .await?;
    gate.hosts_edited(library, &before, &inventory).await;
    // Its hosts move to the parent group and may inherit other settings.
    stop_moved(&forwards, &before, &inventory);
    Ok(listed(book))
}

/// Checks the readings of a command line about to run on a saved host
/// against its prod guard. Lines are never logged: they may hold a secret
/// typed on the command line.
#[tauri::command]
#[specta::specta]
pub(crate) async fn guard_check(
    hosts: State<'_, Hosts>,
    gate: State<'_, crate::sync::Gate>,
    id: String,
    lines: Vec<String>,
) -> Result<GuardVerdict, CommandError> {
    check_lines(hosts.book()?, &id, lines, async |host: &HostId| {
        !gate.passes(&hosts, host).await
    })
    .await
}

/// Most readings of one Enter checked together; the view sends at most 8.
const MAX_CANDIDATES: usize = 8;

/// Checks the readings of one submitted line: the line as typed, the whole
/// screen line, the rows below, the keys typed. Findings from all of them
/// count; `incomplete` comes from the first.
/// `held`, asked after the policy is read: another device changed the
/// host and the user has not seen it, so its guard is on, without the
/// allow patterns it may have brought.
async fn check_lines(
    book: &HostBook,
    id: &str,
    lines: Vec<String>,
    held: impl AsyncFnOnce(&HostId) -> bool,
) -> Result<GuardVerdict, CommandError> {
    let id = HostId::parse(id).map_err(invalid)?;
    if lines.len() > MAX_CANDIDATES {
        return Err(invalid(format!("at most {MAX_CANDIDATES} lines per check")));
    }
    let mut policy = book.guard_policy(&id).await.map_err(invalid)?;
    if held(&id).await {
        policy.active = true;
        policy.allow.clear();
    }
    // Lines over `MAX_LINE` bytes come back flagged unread, without a parse.
    // The readings share one budget (8·MAX_LINE characters lexed, 64 Mi
    // characters matched) but may take milliseconds, so they run off the
    // async workers.
    let prod = policy.prod;
    let verdict = tauri::async_runtime::spawn_blocking(move || {
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        policy.check_all(&lines)
    })
    .await
    .map_err(|e| CommandError::new(ErrorCode::Internal, e.to_string()))?;
    let class = match pane_decision(Ok(&verdict), prod) {
        Decision::Allow => GuardClass::Clean,
        Decision::Ask(class) => class.into(),
        // The pane path never denies; were it to, the line is asked about
        // as one the guard could not read.
        Decision::Deny(_) => GuardClass::Unread,
    };
    Ok(GuardVerdict {
        class,
        findings: verdict
            .findings
            .into_iter()
            .map(|f| GuardFinding {
                rule: f.rule.id().to_owned(),
                reason: f.rule.reason().to_owned(),
                command: f.command,
            })
            .collect(),
        incomplete: verdict.incomplete,
    })
}

/// How many hosts `~/.ssh/config` names, for the first-run offer. Reads the
/// files only; nothing runs.
#[tauri::command]
#[specta::specta]
pub(crate) async fn ssh_config_aliases(config: State<'_, SshConfig>) -> Result<u32, CommandError> {
    let Some(config) = &config.0 else {
        tracing::debug!("no home directory; no ssh config to offer");
        return Ok(0);
    };
    let count = config.alias_count().await;
    tracing::debug!(count, "hosts named in ssh config");
    Ok(u32::try_from(count).unwrap_or(u32::MAX))
}

/// Skipped hosts listed to the view, and the longest name or reason shown:
/// a file may skip thousands, each with text it chose.
const MAX_SKIPPED: usize = 50;
const MAX_SKIPPED_TEXT: usize = 128;

/// What an import did, for the view. Past 50 skipped hosts, the rest are
/// counted, not listed.
pub(crate) fn import_result(report: ImportReport, view: HostsView) -> ImportResult {
    import_result_listing(report, view, MAX_SKIPPED)
}

/// As [`import_result`], listing up to `listed` skipped hosts.
pub(crate) fn import_result_listing(
    report: ImportReport,
    view: HostsView,
    listed: usize,
) -> ImportResult {
    let cut = |text: String| -> String {
        let shown: String = text
            .chars()
            .filter(|c| !c.is_control() && !is_bidi_control(*c))
            .take(MAX_SKIPPED_TEXT)
            .collect();
        if text.chars().count() > MAX_SKIPPED_TEXT {
            format!("{shown}…")
        } else {
            shown
        }
    };
    let skipped_count = u32::try_from(report.skipped.len()).unwrap_or(u32::MAX);
    let durability_warning = report.durability_warning;
    let skipped: Vec<SkippedHost> = report
        .skipped
        .into_iter()
        .take(listed)
        .map(|(alias, reason)| SkippedHost {
            alias: cut(alias),
            reason: cut(reason),
        })
        .collect();
    ImportResult {
        added: u32::try_from(report.added.len()).unwrap_or(u32::MAX),
        skipped_count,
        skipped,
        view,
        durability_warning,
    }
}

/// Characters that reorder the text around them, so a name could show
/// as another.
pub(crate) fn is_bidi_control(c: char) -> bool {
    matches!(c, '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

#[cfg(test)]
mod tests;
