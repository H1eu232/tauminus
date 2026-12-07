// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The settings registry: which settings exist, what type each has, its
//! default, when a change takes effect, and where it may be stored
//! (spec 22.2, ADR 0042).
//!
//! A setting is shared (kept in `settings.json`, App scope, with an optional
//! per-host override when its host flag is set) or device-only (kept in
//! `state.db`, never synced). The two flags exclude each other: a device value
//! has no host override.
//!
//! A setting ships with a reader (EPIC decision D9). [`Registry::new`] takes
//! the ids that have a reader and fails for a definition without one.
//!
//! Complexity: building a registry is O(d) for d definitions. A lookup by id
//! is O(1) through a hash map.

use std::collections::{BTreeMap, HashMap};

use thiserror::Error;

use crate::hosts::{Hop, HostId, IdentityId};
use crate::ssh::SshTarget;

/// Longest setting id, in bytes (ADR 0030 amendment).
pub const MAX_ID_BYTES: usize = 128;
/// Most values one record (the App record or one host's overrides) holds.
pub const MAX_VALUES_PER_RECORD: usize = 512;
/// Longest value, in bytes: text length, or the JSON text of an opaque value.
pub const MAX_VALUE_BYTES: usize = 16 * 1024;
/// Largest `settings.json`, in bytes.
pub const MAX_FILE_BYTES: usize = 1024 * 1024;

/// A setting's value. `Opaque` holds the JSON text of a value this build has
/// no type for (a newer build's setting): it is carried and written back
/// untouched, never interpreted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Bool(bool),
    Int(i64),
    Text(String),
    Opaque(String),
}

impl Value {
    /// Bytes counted against [`MAX_VALUE_BYTES`].
    #[must_use]
    pub fn size(&self) -> usize {
        match self {
            Self::Bool(_) => 5,
            Self::Int(_) => 20,
            Self::Text(t) | Self::Opaque(t) => t.len(),
        }
    }

    /// The text `state.db` keeps for a device value: `true` or `false`,
    /// decimal digits, or the text itself. The registry's type decodes it.
    #[must_use]
    pub fn to_plain(&self) -> String {
        match self {
            Self::Bool(b) => b.to_string(),
            Self::Int(i) => i.to_string(),
            Self::Text(t) | Self::Opaque(t) => t.clone(),
        }
    }
}

/// What values a setting accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Bool,
    Int {
        min: i64,
        max: i64,
    },
    /// One of these texts.
    Choice(&'static [&'static str]),
    /// Text of at most `max` bytes that also passes `check`.
    Text {
        max: usize,
        check: TextCheck,
    },
}

/// What else a text setting must satisfy. The same check runs when a value
/// is written and when it is read back, so a stored value that fails it
/// reads as the default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextCheck {
    /// Any text within the byte limit.
    Any,
    /// Empty, or a `ProxyJump` list of at most [`SshTarget::MAX_JUMPS`] hops.
    ProxyJump,
    /// Empty, or the id of a vault identity.
    IdentityRef,
}

impl TextCheck {
    /// The refusal for `text`, as a fixed phrase that never repeats the
    /// text (it may hold control characters or a secret). O(n).
    fn run(self, text: &str) -> Result<(), &'static str> {
        match self {
            Self::Any => Ok(()),
            Self::ProxyJump | Self::IdentityRef if text.is_empty() => Ok(()),
            Self::ProxyJump => match Hop::parse_list(text) {
                Ok(hops) if (1..=SshTarget::MAX_JUMPS).contains(&hops.len()) => Ok(()),
                Ok(hops) if hops.is_empty() => {
                    Err("is not a jump host list such as user@bastion:2222")
                }
                Ok(_) => Err("lists too many jump hosts"),
                Err(_) => Err("is not a jump host list such as user@bastion:2222"),
            },
            Self::IdentityRef => IdentityId::parse(text)
                .map(|_| ())
                .map_err(|_| "is not a vault identity id"),
        }
    }
}

impl Kind {
    /// Checks `value` against this type. O(len) for text, O(c) for a choice.
    ///
    /// # Errors
    /// [`SettingsError::Invalid`] naming `id` when it does not fit.
    pub fn check(&self, id: &str, value: &Value) -> Result<(), SettingsError> {
        let bad = |why: String| SettingsError::Invalid {
            id: id.to_owned(),
            why,
        };
        match (self, value) {
            (Self::Bool, Value::Bool(_)) => Ok(()),
            (Self::Int { min, max }, Value::Int(i)) if (*min..=*max).contains(i) => Ok(()),
            (Self::Int { min, max }, Value::Int(_)) => {
                Err(bad(format!("must be from {min} to {max}")))
            }
            (Self::Choice(options), Value::Text(t)) if options.contains(&t.as_str()) => Ok(()),
            (Self::Choice(options), Value::Text(_)) => {
                Err(bad(format!("must be one of {}", options.join(", "))))
            }
            (Self::Text { max, .. }, Value::Text(t)) if t.len() > (*max).min(MAX_VALUE_BYTES) => {
                Err(bad(format!(
                    "must be at most {} bytes",
                    (*max).min(MAX_VALUE_BYTES)
                )))
            }
            (Self::Text { check, .. }, Value::Text(t)) => {
                check.run(t).map_err(|why| bad(why.to_owned()))
            }
            _ => Err(bad("has the wrong type".to_owned())),
        }
    }

    /// Reads the text [`Value::to_plain`] wrote.
    ///
    /// # Errors
    /// [`SettingsError::Invalid`] when the text is not a value of this type.
    pub fn from_plain(&self, id: &str, text: &str) -> Result<Value, SettingsError> {
        let value = match self {
            Self::Bool => match text {
                "true" => Value::Bool(true),
                "false" => Value::Bool(false),
                _ => {
                    return Err(SettingsError::Invalid {
                        id: id.to_owned(),
                        why: "is not true or false".to_owned(),
                    });
                }
            },
            Self::Int { .. } => Value::Int(text.parse().map_err(|_| SettingsError::Invalid {
                id: id.to_owned(),
                why: "is not a whole number".to_owned(),
            })?),
            Self::Choice(_) | Self::Text { .. } => Value::Text(text.to_owned()),
        };
        self.check(id, &value)?;
        Ok(value)
    }
}

/// A default that a `const` can hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefaultValue {
    Bool(bool),
    Int(i64),
    Text(&'static str),
}

impl DefaultValue {
    #[must_use]
    pub fn value(self) -> Value {
        match self {
            Self::Bool(b) => Value::Bool(b),
            Self::Int(i) => Value::Int(i),
            Self::Text(t) => Value::Text(t.to_owned()),
        }
    }
}

/// When a change takes effect (spec 22.2-R5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyMode {
    /// At once.
    Now,
    /// After the user confirms Apply.
    Apply,
    /// In sessions opened afterwards.
    NewSessions,
    /// After a session reconnects.
    Reconnect,
    /// After the app restarts.
    Restart,
}

/// One setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Definition {
    pub id: &'static str,
    pub group: &'static str,
    pub kind: Kind,
    pub default: DefaultValue,
    pub apply: ApplyMode,
    /// A host may override the App value.
    pub host: bool,
    /// The value belongs to this device: kept in `state.db`, never synced.
    pub device: bool,
}

/// Where a value applies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    App,
    Host(HostId),
}

/// Where a resolved value came from (spec 22.2-R3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueSource {
    Default,
    App,
    Host,
    /// This device's own value.
    Device,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum RegistryError {
    #[error("setting {0} has no reader")]
    NoReader(&'static str),
    #[error("a reader names {0}, which is not a setting")]
    UnknownReader(String),
    #[error("setting {0} is defined twice")]
    Duplicate(&'static str),
    #[error("setting id {0:?} is not valid")]
    BadId(&'static str),
    #[error("the default of {0} does not fit its type")]
    BadDefault(&'static str),
    #[error("{0} cannot be both a device setting and overridable per host")]
    DeviceHost(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SettingsError {
    #[error("no setting {0}")]
    Unknown(String),
    #[error("no group {0}")]
    UnknownGroup(String),
    #[error("{0} is not overridable per host")]
    NotPerHost(String),
    #[error("{id} {why}")]
    Invalid { id: String, why: String },
    #[error("{0} is over its limit")]
    Limit(&'static str),
}

/// Whether `id` may name a setting in `settings.json`: 1 to 128 bytes, no
/// control character.
#[must_use]
pub fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= MAX_ID_BYTES && !id.chars().any(char::is_control)
}

/// The settings this build knows, each with a reader.
#[derive(Debug, Clone)]
pub struct Registry {
    defs: Vec<Definition>,
    index: HashMap<&'static str, usize>,
}

impl Registry {
    /// Builds a registry from `defs`; `readers` lists the ids that have a
    /// reader. O(d).
    ///
    /// # Errors
    /// [`RegistryError`] for a definition without a reader, a reader for no
    /// definition, a repeated or invalid id, a default that does not fit, or
    /// a setting flagged both device and host.
    pub fn new(defs: &[Definition], readers: &[&str]) -> Result<Self, RegistryError> {
        let mut index = HashMap::with_capacity(defs.len());
        for (i, def) in defs.iter().enumerate() {
            if !valid_id(def.id) || def.group.is_empty() {
                return Err(RegistryError::BadId(def.id));
            }
            if index.insert(def.id, i).is_some() {
                return Err(RegistryError::Duplicate(def.id));
            }
            if def.device && def.host {
                return Err(RegistryError::DeviceHost(def.id));
            }
            if def.kind.check(def.id, &def.default.value()).is_err() {
                return Err(RegistryError::BadDefault(def.id));
            }
            if !readers.contains(&def.id) {
                return Err(RegistryError::NoReader(def.id));
            }
        }
        if let Some(extra) = readers.iter().find(|r| !index.contains_key(**r)) {
            return Err(RegistryError::UnknownReader((*extra).to_owned()));
        }
        Ok(Self {
            defs: defs.to_vec(),
            index,
        })
    }

    /// The settings of this build, with [`READERS`].
    ///
    /// # Panics
    /// Never for the built-in tables; a test builds it.
    #[must_use]
    pub fn builtin() -> Self {
        Self::new(BUILTIN, READERS).expect("the built-in settings are consistent")
    }

    /// O(1).
    #[must_use]
    pub fn get(&self, id: &str) -> Option<&Definition> {
        self.index.get(id).map(|i| &self.defs[*i])
    }

    /// In definition order.
    pub fn definitions(&self) -> impl Iterator<Item = &Definition> {
        self.defs.iter()
    }

    #[must_use]
    pub fn has_group(&self, group: &str) -> bool {
        self.defs.iter().any(|d| d.group == group)
    }
}

/// The App record, and each host's overrides, as `settings.json` holds them.
/// Ids this build does not define stay in the maps with their value as read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SettingsDoc {
    pub app: BTreeMap<String, Value>,
    pub hosts: BTreeMap<HostId, BTreeMap<String, Value>>,
}

impl SettingsDoc {
    /// Checks the caps of ADR 0030: ids, values per record, value size.
    /// O(v) for v values.
    ///
    /// # Errors
    /// [`SettingsError::Limit`] for the first cap exceeded.
    pub fn check_limits(&self) -> Result<(), SettingsError> {
        let record = |r: &BTreeMap<String, Value>| {
            if r.len() > MAX_VALUES_PER_RECORD {
                return Err(SettingsError::Limit("values in one record"));
            }
            for (id, value) in r {
                if !valid_id(id) {
                    return Err(SettingsError::Limit("setting id length"));
                }
                if value.size() > MAX_VALUE_BYTES {
                    return Err(SettingsError::Limit("value size"));
                }
            }
            Ok(())
        };
        record(&self.app)?;
        self.hosts.values().try_for_each(record)
    }
}

/// Ids that have a reader in the app.
pub const READERS: &[&str] = &[
    "agents.defaultRuntime",
    "agents.claudeArgs",
    "agents.codexArgs",
    "agents.opencodeArgs",
    "agents.geminiArgs",
    "appearance.theme",
    "appearance.uiFont",
    "appearance.uiSize",
    "appearance.density",
    "appearance.motion",
    "appearance.avatars",
    "workspace.onLaunch",
    "workspace.railLabels",
    "workspace.agentsRegion",
    "workspace.closeButton",
    "workspace.minimizeButton",
    "input.keymap",
    "files.concurrent",
    "files.historyKeep",
    "files.autoSave",
    "layout.sidebarOpen",
    "start.hintShown",
    "updates.auto",
    "updates.lastCheck",
    "vault.idleMinutes",
    "terminal.font",
    "terminal.size",
    "terminal.lineHeight",
    "terminal.ligatures",
    "terminal.scheme",
    "terminal.cursor",
    "terminal.cursorBlink",
    "terminal.scrollback",
    "terminal.copyOnSelect",
    "terminal.paste",
    "terminal.clipboard",
    "terminal.bell",
    "terminal.historySuggestions",
    "terminal.shellIntegration",
    "connections.autoReconnect",
    "connections.timeout",
    "connections.keepalive",
    "connections.jump",
    "connections.identity",
];

/// Largest whole number a JavaScript number holds exactly.
const MAX_SAFE_INT: i64 = 9_007_199_254_740_991;

const fn agent_args(id: &'static str) -> Definition {
    Definition {
        id,
        group: "agents",
        kind: Kind::Text {
            max: MAX_VALUE_BYTES,
            check: TextCheck::Any,
        },
        default: DefaultValue::Text(""),
        apply: ApplyMode::NewSessions,
        host: true,
        device: false,
    }
}

/// The first settings (M1-10). Later issues add definitions with their
/// readers.
pub const BUILTIN: &[Definition] = &[
    Definition {
        id: "agents.defaultRuntime",
        group: "agents",
        kind: Kind::Choice(&["plain", "tmux"]),
        default: DefaultValue::Text("plain"),
        apply: ApplyMode::NewSessions,
        host: true,
        device: false,
    },
    agent_args("agents.claudeArgs"),
    agent_args("agents.codexArgs"),
    agent_args("agents.opencodeArgs"),
    agent_args("agents.geminiArgs"),
    Definition {
        id: "appearance.theme",
        group: "appearance",
        kind: Kind::Choice(&["system", "light", "dark"]),
        default: DefaultValue::Text("system"),
        apply: ApplyMode::Now,
        host: false,
        device: false,
    },
    Definition {
        id: "appearance.uiFont",
        group: "appearance",
        kind: Kind::Choice(&[
            "Geist",
            "IBM Plex Sans",
            "Segoe UI",
            "system-ui",
            "Atkinson Hyperlegible",
        ]),
        default: DefaultValue::Text("Geist"),
        apply: ApplyMode::Now,
        host: false,
        device: true,
    },
    Definition {
        id: "appearance.uiSize",
        group: "appearance",
        kind: Kind::Choice(&["small", "default", "large"]),
        default: DefaultValue::Text("default"),
        apply: ApplyMode::Now,
        host: false,
        device: false,
    },
    Definition {
        id: "appearance.density",
        group: "appearance",
        kind: Kind::Choice(&["compact", "default", "comfortable"]),
        default: DefaultValue::Text("default"),
        apply: ApplyMode::Now,
        host: false,
        device: false,
    },
    Definition {
        id: "appearance.motion",
        group: "appearance",
        kind: Kind::Choice(&["system", "reduce", "full"]),
        default: DefaultValue::Text("system"),
        apply: ApplyMode::Now,
        host: false,
        device: false,
    },
    // Shown in the Appearance group; App scope, so every device follows it.
    Definition {
        id: "appearance.avatars",
        group: "appearance",
        kind: Kind::Bool,
        default: DefaultValue::Bool(true),
        apply: ApplyMode::Now,
        host: false,
        device: false,
    },
    Definition {
        id: "workspace.onLaunch",
        group: "workspace",
        kind: Kind::Choice(&["restore", "terminal"]),
        default: DefaultValue::Text("restore"),
        apply: ApplyMode::Restart,
        host: false,
        device: true,
    },
    Definition {
        id: "workspace.railLabels",
        group: "workspace",
        kind: Kind::Bool,
        default: DefaultValue::Bool(true),
        apply: ApplyMode::Now,
        host: false,
        device: false,
    },
    Definition {
        id: "workspace.agentsRegion",
        group: "workspace",
        kind: Kind::Bool,
        default: DefaultValue::Bool(true),
        apply: ApplyMode::Now,
        host: false,
        device: false,
    },
    Definition {
        id: "workspace.closeButton",
        group: "workspace",
        kind: Kind::Choice(&["quit", "tray"]),
        default: DefaultValue::Text("tray"),
        apply: ApplyMode::Now,
        host: false,
        device: true,
    },
    Definition {
        id: "workspace.minimizeButton",
        group: "workspace",
        kind: Kind::Choice(&["taskbar", "tray"]),
        default: DefaultValue::Text("taskbar"),
        apply: ApplyMode::Now,
        host: false,
        device: true,
    },
    Definition {
        id: "input.keymap",
        group: "input",
        kind: Kind::Text {
            max: MAX_VALUE_BYTES,
            check: TextCheck::Any,
        },
        default: DefaultValue::Text("{}"),
        apply: ApplyMode::Now,
        host: false,
        device: true,
    },
    Definition {
        id: "layout.sidebarOpen",
        group: "layout",
        kind: Kind::Bool,
        default: DefaultValue::Bool(true),
        apply: ApplyMode::Now,
        host: false,
        device: true,
    },
    // The first-launch hint has shown on this device (spec 3, 3-R9), so no
    // later launch shows it. No control in the dialog: the launch that
    // shows the hint sets it.
    Definition {
        id: "start.hintShown",
        group: "start",
        kind: Kind::Bool,
        default: DefaultValue::Bool(false),
        apply: ApplyMode::Now,
        host: false,
        device: true,
    },
    Definition {
        id: "updates.auto",
        group: "updates",
        kind: Kind::Bool,
        default: DefaultValue::Bool(true),
        apply: ApplyMode::Restart,
        host: false,
        device: true,
    },
    Definition {
        id: "updates.lastCheck",
        group: "updates",
        kind: Kind::Int {
            min: 0,
            max: MAX_SAFE_INT,
        },
        default: DefaultValue::Int(0),
        apply: ApplyMode::Now,
        host: false,
        device: true,
    },
    Definition {
        id: "files.concurrent",
        group: "files",
        kind: Kind::Int { min: 1, max: 8 },
        default: DefaultValue::Int(3),
        apply: ApplyMode::Now,
        host: false,
        device: true,
    },
    Definition {
        id: "files.historyKeep",
        group: "files",
        kind: Kind::Int { min: 0, max: 200 },
        default: DefaultValue::Int(200),
        apply: ApplyMode::Now,
        host: false,
        device: true,
    },
    Definition {
        id: "files.autoSave",
        group: "files",
        kind: Kind::Bool,
        default: DefaultValue::Bool(true),
        apply: ApplyMode::Now,
        host: false,
        device: false,
    },
    Definition {
        id: "vault.idleMinutes",
        group: "vault",
        kind: Kind::Int { min: 1, max: 1440 },
        default: DefaultValue::Int(15),
        apply: ApplyMode::Now,
        host: false,
        device: true,
    },
    // Terminal group (M3-11). Each has a reader in `TerminalConfig` on the
    // webview side; a host override only for the three that differ per host.
    Definition {
        id: "terminal.font",
        group: "terminal",
        kind: Kind::Choice(&["JetBrains Mono", "Cascadia Code", "Fira Code", "Consolas"]),
        default: DefaultValue::Text("JetBrains Mono"),
        apply: ApplyMode::Now,
        host: false,
        device: true,
    },
    Definition {
        id: "terminal.size",
        group: "terminal",
        kind: Kind::Int { min: 10, max: 20 },
        default: DefaultValue::Int(13),
        apply: ApplyMode::Now,
        host: false,
        device: false,
    },
    Definition {
        id: "terminal.lineHeight",
        group: "terminal",
        kind: Kind::Choice(&["1.0", "1.2", "1.4", "1.6", "1.75", "2.0"]),
        default: DefaultValue::Text("1.0"),
        apply: ApplyMode::Now,
        host: false,
        device: false,
    },
    Definition {
        id: "terminal.ligatures",
        group: "terminal",
        kind: Kind::Bool,
        default: DefaultValue::Bool(false),
        apply: ApplyMode::Now,
        host: false,
        device: false,
    },
    Definition {
        id: "terminal.scheme",
        group: "terminal",
        kind: Kind::Choice(&["follow", "contrast"]),
        default: DefaultValue::Text("follow"),
        apply: ApplyMode::Now,
        host: false,
        device: false,
    },
    Definition {
        id: "terminal.cursor",
        group: "terminal",
        kind: Kind::Choice(&["block", "bar", "underline"]),
        default: DefaultValue::Text("block"),
        apply: ApplyMode::Now,
        host: false,
        device: false,
    },
    Definition {
        id: "terminal.cursorBlink",
        group: "terminal",
        kind: Kind::Bool,
        default: DefaultValue::Bool(true),
        apply: ApplyMode::Now,
        host: false,
        device: false,
    },
    Definition {
        id: "terminal.scrollback",
        group: "terminal",
        kind: Kind::Int {
            min: 1_000,
            max: 100_000,
        },
        default: DefaultValue::Int(10_000),
        apply: ApplyMode::Apply,
        host: true,
        device: false,
    },
    Definition {
        id: "terminal.copyOnSelect",
        group: "terminal",
        kind: Kind::Bool,
        default: DefaultValue::Bool(false),
        apply: ApplyMode::Now,
        host: false,
        device: false,
    },
    Definition {
        id: "terminal.paste",
        group: "terminal",
        kind: Kind::Choice(&["ask", "always"]),
        default: DefaultValue::Text("ask"),
        apply: ApplyMode::Now,
        host: false,
        device: false,
    },
    Definition {
        id: "terminal.clipboard",
        group: "terminal",
        kind: Kind::Choice(&["deny", "write", "both"]),
        default: DefaultValue::Text("deny"),
        apply: ApplyMode::Now,
        host: true,
        device: false,
    },
    Definition {
        id: "terminal.bell",
        group: "terminal",
        kind: Kind::Choice(&["visual", "sound", "off"]),
        default: DefaultValue::Text("visual"),
        apply: ApplyMode::Now,
        host: true,
        device: false,
    },
    Definition {
        id: "terminal.historySuggestions",
        group: "terminal",
        kind: Kind::Bool,
        default: DefaultValue::Bool(true),
        apply: ApplyMode::Now,
        host: true,
        device: false,
    },
    Definition {
        id: "terminal.shellIntegration",
        group: "terminal",
        kind: Kind::Bool,
        default: DefaultValue::Bool(true),
        apply: ApplyMode::NewSessions,
        host: true,
        device: false,
    },
    // Connections group (M3-11): read by the next link connect of a host.
    Definition {
        id: "connections.autoReconnect",
        group: "connections",
        kind: Kind::Bool,
        default: DefaultValue::Bool(true),
        apply: ApplyMode::Reconnect,
        host: true,
        device: false,
    },
    Definition {
        id: "connections.timeout",
        group: "connections",
        kind: Kind::Int { min: 5, max: 120 },
        default: DefaultValue::Int(15),
        apply: ApplyMode::Reconnect,
        host: true,
        device: false,
    },
    Definition {
        id: "connections.keepalive",
        group: "connections",
        kind: Kind::Int { min: 0, max: 300 },
        default: DefaultValue::Int(15),
        apply: ApplyMode::Reconnect,
        host: true,
        device: false,
    },
    Definition {
        id: "connections.jump",
        group: "connections",
        kind: Kind::Text {
            max: 1024,
            check: TextCheck::ProxyJump,
        },
        default: DefaultValue::Text(""),
        apply: ApplyMode::Reconnect,
        host: true,
        device: false,
    },
    Definition {
        id: "connections.identity",
        group: "connections",
        kind: Kind::Text {
            max: 128,
            check: TextCheck::IdentityRef,
        },
        default: DefaultValue::Text(""),
        apply: ApplyMode::Reconnect,
        host: true,
        device: false,
    },
];

/// The webview keys of the first settings and the setting each becomes
/// (ADR 0042: the webview keeps nothing under `tauminus.*`).
pub const LEGACY_KEYS: &[(&str, &str)] = &[
    ("tauminus.theme", "appearance.theme"),
    ("tauminus.keymap", "input.keymap"),
    ("tauminus.sidebar", "layout.sidebarOpen"),
    ("tauminus.updates.auto", "updates.auto"),
    ("tauminus.updates.last", "updates.lastCheck"),
    ("tauminus.vault.idleMinutes", "vault.idleMinutes"),
];

/// The setting a webview key became.
#[must_use]
pub fn legacy_setting(key: &str) -> Option<&'static str> {
    LEGACY_KEYS
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, id)| *id)
}

/// Reads a webview key's text as the old code did: the sidebar and the
/// update check were `1` or `0`, the rest as is.
///
/// # Errors
/// [`SettingsError`] when the key is not a legacy key or the text does not
/// fit the setting.
pub fn parse_legacy(
    registry: &Registry,
    key: &str,
    raw: &str,
) -> Result<(String, Value), SettingsError> {
    let id = legacy_setting(key).ok_or_else(|| SettingsError::Unknown(key.to_owned()))?;
    let def = registry
        .get(id)
        .ok_or_else(|| SettingsError::Unknown(id.to_owned()))?;
    let value = match def.kind {
        Kind::Bool => match raw {
            "1" => Value::Bool(true),
            "0" => Value::Bool(false),
            _ => {
                return Err(SettingsError::Invalid {
                    id: id.to_owned(),
                    why: "is not 1 or 0".to_owned(),
                });
            }
        },
        Kind::Int { .. } => Value::Int(raw.trim().parse().map_err(|_| SettingsError::Invalid {
            id: id.to_owned(),
            why: "is not a whole number".to_owned(),
        })?),
        Kind::Choice(_) | Kind::Text { .. } => Value::Text(raw.to_owned()),
    };
    def.kind.check(id, &value)?;
    Ok((id.to_owned(), value))
}

#[cfg(test)]
mod tests {
    use super::*;

    const OK: Definition = Definition {
        id: "a.b",
        group: "a",
        kind: Kind::Bool,
        default: DefaultValue::Bool(false),
        apply: ApplyMode::Now,
        host: true,
        device: false,
    };

    #[test]
    fn builtin_is_consistent() {
        let r = Registry::builtin();
        assert_eq!(r.definitions().count(), BUILTIN.len());
        for (_, id) in LEGACY_KEYS {
            assert!(r.get(id).is_some(), "{id}");
        }
    }

    #[test]
    fn repository_avatars_are_an_app_setting_that_defaults_on() {
        let r = Registry::builtin();
        let def = r.get("appearance.avatars").unwrap();
        assert_eq!(def.kind, Kind::Bool);
        assert_eq!(def.default.value(), Value::Bool(true));
        assert!(!def.host && !def.device);
        assert!(READERS.contains(&def.id));
    }

    #[test]
    fn appearance_and_workspace_settings_have_readers_and_safe_defaults() {
        let r = Registry::builtin();
        for id in [
            "appearance.uiFont",
            "appearance.uiSize",
            "appearance.density",
            "appearance.motion",
            "workspace.onLaunch",
            "workspace.railLabels",
            "workspace.agentsRegion",
            "workspace.closeButton",
            "workspace.minimizeButton",
        ] {
            let def = r.get(id).unwrap_or_else(|| panic!("{id}"));
            assert!(READERS.contains(&id), "{id}");
            assert!(!(def.host && def.device), "{id}");
            assert!(def.kind.check(id, &def.default.value()).is_ok(), "{id}");
        }
        // Close goes to the tray by default; Minimize goes to the taskbar (spec 10-R11).
        let close = r.get("workspace.closeButton").unwrap();
        assert_eq!(close.default.value(), Value::Text("tray".into()));
        let minimize = r.get("workspace.minimizeButton").unwrap();
        assert_eq!(minimize.default.value(), Value::Text("taskbar".into()));
    }

    #[test]
    fn the_keymap_applies_now_on_this_device() {
        // The shortcut editor rebuilds the keymap as soon as a change is
        // saved, so the setting must not claim to wait for a restart.
        let r = Registry::builtin();
        let keymap = r.get("input.keymap").unwrap();
        assert_eq!(keymap.apply, ApplyMode::Now);
        assert!(keymap.device && !keymap.host);
        assert!(READERS.contains(&keymap.id));
    }

    #[test]
    fn the_startup_choice_has_two_options_and_restores_by_default() {
        let registry = Registry::builtin();
        let def = registry.get("workspace.onLaunch").unwrap();
        assert_eq!(def.kind, Kind::Choice(&["restore", "terminal"]));
        assert_eq!(def.default.value(), Value::Text("restore".into()));
        assert!(def.device && !def.host);
    }

    #[test]
    fn the_hint_mark_is_an_off_by_default_device_value_with_a_reader() {
        let registry = Registry::builtin();
        let def = registry.get("start.hintShown").unwrap();
        assert_eq!(def.kind, Kind::Bool);
        assert_eq!(def.default.value(), Value::Bool(false));
        assert_eq!(def.apply, ApplyMode::Now);
        assert!(def.device && !def.host);
        assert!(READERS.contains(&"start.hintShown"));
    }

    #[test]
    fn the_transfer_queue_settings_are_device_values_with_readers() {
        let r = Registry::builtin();
        let concurrent = r.get("files.concurrent").unwrap();
        assert_eq!(concurrent.kind, Kind::Int { min: 1, max: 8 });
        assert_eq!(concurrent.default.value(), Value::Int(3));
        let keep = r.get("files.historyKeep").unwrap();
        assert_eq!(keep.default.value(), Value::Int(200));
        for def in [concurrent, keep] {
            assert!(def.device && !def.host, "{}", def.id);
            assert_eq!(def.group, "files");
            assert!(READERS.contains(&def.id), "{}", def.id);
        }
        assert!(
            concurrent
                .kind
                .check(concurrent.id, &Value::Int(0))
                .is_err()
        );
        assert!(
            concurrent
                .kind
                .check(concurrent.id, &Value::Int(9))
                .is_err()
        );
    }

    #[test]
    fn a_definition_without_a_reader_fails() {
        assert_eq!(
            Registry::new(&[OK], &[]).unwrap_err(),
            RegistryError::NoReader("a.b")
        );
        assert_eq!(
            Registry::new(&[OK], &["a.b", "x"]).unwrap_err(),
            RegistryError::UnknownReader("x".to_owned())
        );
        assert!(Registry::new(&[OK], &["a.b"]).is_ok());
    }

    #[test]
    fn bad_tables_fail() {
        let dup = Registry::new(&[OK, OK], &["a.b"]).unwrap_err();
        assert_eq!(dup, RegistryError::Duplicate("a.b"));
        let both = Definition { device: true, ..OK };
        assert_eq!(
            Registry::new(&[both], &["a.b"]).unwrap_err(),
            RegistryError::DeviceHost("a.b")
        );
        let bad = Definition {
            default: DefaultValue::Int(3),
            ..OK
        };
        assert_eq!(
            Registry::new(&[bad], &["a.b"]).unwrap_err(),
            RegistryError::BadDefault("a.b")
        );
        let id = Definition { id: "", ..OK };
        assert!(matches!(
            Registry::new(&[id], &[""]),
            Err(RegistryError::BadId(_))
        ));
    }

    #[test]
    fn kinds_check_values() {
        let int = Kind::Int { min: 1, max: 3 };
        assert!(int.check("x", &Value::Int(3)).is_ok());
        assert!(int.check("x", &Value::Int(4)).is_err());
        assert!(int.check("x", &Value::Bool(true)).is_err());
        let choice = Kind::Choice(&["a", "b"]);
        assert!(choice.check("x", &Value::Text("b".into())).is_ok());
        assert!(choice.check("x", &Value::Text("c".into())).is_err());
        assert!(
            Kind::Text {
                max: 2,
                check: TextCheck::Any
            }
            .check("x", &Value::Text("abc".into()))
            .is_err()
        );
        assert!(Kind::Bool.check("x", &Value::Opaque("1".into())).is_err());
    }

    #[test]
    fn plain_text_round_trips() {
        for (kind, v) in [
            (Kind::Bool, Value::Bool(false)),
            (Kind::Int { min: 0, max: 9 }, Value::Int(7)),
            (
                Kind::Text {
                    max: 9,
                    check: TextCheck::Any,
                },
                Value::Text("a b".into()),
            ),
        ] {
            assert_eq!(kind.from_plain("x", &v.to_plain()).unwrap(), v);
        }
        assert!(Kind::Bool.from_plain("x", "1").is_err());
        assert!(Kind::Int { min: 0, max: 9 }.from_plain("x", "10").is_err());
    }

    #[test]
    fn legacy_values_parse_as_the_old_code_read_them() {
        let r = Registry::builtin();
        let p = |k, v| parse_legacy(&r, k, v);
        assert_eq!(
            p("tauminus.theme", "dark").unwrap().1,
            Value::Text("dark".into())
        );
        assert!(p("tauminus.theme", "purple").is_err());
        assert_eq!(p("tauminus.sidebar", "0").unwrap().1, Value::Bool(false));
        assert!(p("tauminus.sidebar", "yes").is_err());
        assert_eq!(
            p("tauminus.updates.last", "1700000000000").unwrap().1,
            Value::Int(1_700_000_000_000)
        );
        assert!(p("tauminus.vault.idleMinutes", "0").is_err());
        assert!(p("tauminus.nothing", "x").is_err());
    }

    /// The same table is in `apps/desktop/src/app/settings-storage.test.ts`:
    /// the webview's reading of a legacy key must agree with this one.
    #[test]
    fn legacy_reading_rules_are_pinned() {
        let r = Registry::builtin();
        let int = |raw: &str| parse_legacy(&r, "tauminus.updates.last", raw).is_ok();
        for ok in ["0", "12", "+5", " 7 ", "9007199254740991"] {
            assert!(int(ok), "{ok:?} is accepted");
        }
        for bad in [
            "",
            "1e3",
            "0x10",
            "5.0",
            "1_000",
            "-1",
            "9007199254740992",
            "\u{ff19}",
        ] {
            assert!(!int(bad), "{bad:?} is refused");
        }
        let flag = |raw: &str| parse_legacy(&r, "tauminus.sidebar", raw).is_ok();
        assert!(flag("1") && flag("0"));
        for bad in ["", "true", "2", " 1"] {
            assert!(!flag(bad), "{bad:?} is refused");
        }
        let theme = |raw: &str| parse_legacy(&r, "tauminus.theme", raw).is_ok();
        assert!(theme("dark") && !theme("Dark") && !theme(""));
        let keymap = |raw: &str| parse_legacy(&r, "tauminus.keymap", raw).is_ok();
        assert!(keymap("{}") && keymap(&"x".repeat(MAX_VALUE_BYTES)));
        assert!(!keymap(&"x".repeat(MAX_VALUE_BYTES + 1)));
        let idle = |raw: &str| parse_legacy(&r, "tauminus.vault.idleMinutes", raw).is_ok();
        assert!(idle("1") && idle("1440") && !idle("0") && !idle("1441"));
    }

    type Row = (&'static str, Kind, Value, ApplyMode, bool, bool);

    /// Id, kind, default, apply mode, per-host flag, device flag: the table
    /// the Terminal and Connections groups promise (M3-11).
    fn terminal_table() -> Vec<Row> {
        vec![
            (
                "terminal.size",
                Kind::Int { min: 10, max: 20 },
                Value::Int(13),
                ApplyMode::Now,
                false,
                false,
            ),
            (
                "terminal.scrollback",
                Kind::Int {
                    min: 1_000,
                    max: 100_000,
                },
                Value::Int(10_000),
                ApplyMode::Apply,
                true,
                false,
            ),
            (
                "terminal.ligatures",
                Kind::Bool,
                Value::Bool(false),
                ApplyMode::Now,
                false,
                false,
            ),
            (
                "terminal.cursorBlink",
                Kind::Bool,
                Value::Bool(true),
                ApplyMode::Now,
                false,
                false,
            ),
            (
                "terminal.copyOnSelect",
                Kind::Bool,
                Value::Bool(false),
                ApplyMode::Now,
                false,
                false,
            ),
            (
                "terminal.historySuggestions",
                Kind::Bool,
                Value::Bool(true),
                ApplyMode::Now,
                true,
                false,
            ),
            (
                "terminal.shellIntegration",
                Kind::Bool,
                Value::Bool(true),
                ApplyMode::NewSessions,
                true,
                false,
            ),
            (
                "connections.autoReconnect",
                Kind::Bool,
                Value::Bool(true),
                ApplyMode::Reconnect,
                true,
                false,
            ),
            (
                "connections.timeout",
                Kind::Int { min: 5, max: 120 },
                Value::Int(15),
                ApplyMode::Reconnect,
                true,
                false,
            ),
            (
                "connections.keepalive",
                Kind::Int { min: 0, max: 300 },
                Value::Int(15),
                ApplyMode::Reconnect,
                true,
                false,
            ),
        ]
    }

    #[test]
    fn the_terminal_and_connection_settings_follow_the_table() {
        let r = Registry::builtin();
        for (id, kind, default, apply, host, device) in terminal_table() {
            let def = r.get(id).unwrap_or_else(|| panic!("{id}"));
            assert_eq!(def.kind, kind, "{id}");
            assert_eq!(def.default.value(), default, "{id}");
            assert_eq!(def.apply, apply, "{id}");
            assert_eq!((def.host, def.device), (host, device), "{id}");
            assert!(READERS.contains(&id), "{id}");
        }
        let bell = r.get("terminal.bell").unwrap();
        assert!(bell.host && !bell.device);
        assert_eq!(bell.default.value(), Value::Text("visual".into()));
        let clipboard = r.get("terminal.clipboard").unwrap();
        assert!(clipboard.host && !clipboard.device);
        assert_eq!(clipboard.default.value(), Value::Text("deny".into()));
        assert_eq!(clipboard.apply, ApplyMode::Now);
        let font = r.get("terminal.font").unwrap();
        assert!(font.device && !font.host);
        let groups = |g: &str| r.definitions().filter(|d| d.group == g).count();
        assert_eq!((groups("terminal"), groups("connections")), (14, 5));
    }

    #[test]
    fn every_whole_number_limit_is_enforced_on_both_edges() {
        let r = Registry::builtin();
        for (id, kind, ..) in terminal_table() {
            let Kind::Int { min, max } = kind else {
                continue;
            };
            let def = r.get(id).unwrap();
            for (n, fits) in [
                (min - 1, false),
                (min, true),
                (min + 1, true),
                (max - 1, true),
                (max, true),
                (max + 1, false),
                (i64::MIN, false),
                (i64::MAX, false),
            ] {
                assert_eq!(def.kind.check(id, &Value::Int(n)).is_ok(), fits, "{id} {n}");
                let plain = n.to_string();
                assert_eq!(
                    def.kind.from_plain(id, &plain).is_ok(),
                    fits,
                    "{id} read {n}"
                );
            }
            assert!(
                def.kind.check(id, &Value::Text("5".into())).is_err(),
                "{id}"
            );
        }
    }

    #[test]
    fn every_choice_of_the_terminal_group_takes_only_its_options() {
        let r = Registry::builtin();
        let table: &[(&str, &[&str])] = &[
            (
                "terminal.font",
                &["JetBrains Mono", "Cascadia Code", "Fira Code", "Consolas"],
            ),
            (
                "terminal.lineHeight",
                &["1.0", "1.2", "1.4", "1.6", "1.75", "2.0"],
            ),
            ("terminal.scheme", &["follow", "contrast"]),
            ("terminal.cursor", &["block", "bar", "underline"]),
            ("terminal.paste", &["ask", "always"]),
            ("terminal.clipboard", &["deny", "write", "both"]),
            ("terminal.bell", &["visual", "sound", "off"]),
        ];
        for (id, options) in table {
            let def = r.get(id).unwrap();
            for option in *options {
                assert!(
                    def.kind.check(id, &Value::Text((*option).into())).is_ok(),
                    "{id} {option}"
                );
            }
            for bad in ["", " ", "other", "Block", "\u{1b}[31m", "bar\n"] {
                let value = Value::Text(bad.into());
                assert!(def.kind.check(id, &value).is_err(), "{id} {bad:?}");
            }
        }
    }

    #[test]
    fn the_jump_and_identity_texts_are_checked_and_refused_with_a_fixed_message() {
        let r = Registry::builtin();
        let jump = r.get("connections.jump").unwrap();
        let identity = r.get("connections.identity").unwrap();
        let nine = ["h"; SshTarget::MAX_JUMPS + 1].join(",");
        let eight = ["h"; SshTarget::MAX_JUMPS].join(",");
        let ok_jump = [
            "",
            "bastion.internal",
            "ops@bastion:2222",
            "a,b.example,c@d:22",
            "[2001:db8::1]:22",
            eight.as_str(),
        ];
        for text in ok_jump {
            assert!(
                jump.kind.check(jump.id, &Value::Text(text.into())).is_ok(),
                "{text:?}"
            );
        }
        let long = "h".repeat(1025);
        let bad_jump = [
            "ba stion",
            "host:0",
            "host:70000",
            "user@",
            "@host",
            ",,",
            "\u{1b}[31mhost",
            "host\u{0}",
            "ho\u{202e}st",
            "user:secret@host",
            "host;rm -rf /",
            nine.as_str(),
            long.as_str(),
        ];
        for text in bad_jump {
            let err = jump
                .kind
                .check(jump.id, &Value::Text(text.into()))
                .expect_err(&format!("accepted {text:?}"))
                .to_string();
            assert!(err.starts_with("connections.jump "), "{err}");
            // A marker in front shows whether a refusal repeats the text.
            let marked = Value::Text(format!("ZQX{text}"));
            if let Err(err) = jump.kind.check(jump.id, &marked) {
                assert!(!err.to_string().contains("ZQX"), "echoed in {err}");
            }
        }
        let err = jump
            .kind
            .check(jump.id, &Value::Text("ZQX bad host".into()))
            .unwrap_err();
        assert!(!err.to_string().contains("ZQX"), "echoed in {err}");
        for text in ["", "work", "id_1-A"] {
            assert!(
                identity
                    .kind
                    .check(identity.id, &Value::Text(text.into()))
                    .is_ok(),
                "{text:?}"
            );
        }
        let long_id = "a".repeat(129);
        for text in [
            "a b",
            "a/b",
            "x\u{1b}",
            "key\n",
            "pass:word",
            long_id.as_str(),
        ] {
            assert!(
                identity
                    .kind
                    .check(identity.id, &Value::Text(text.into()))
                    .is_err(),
                "{text:?}"
            );
        }
    }

    #[test]
    fn a_stored_jump_list_is_read_back_by_the_check_that_wrote_it() {
        let r = Registry::builtin();
        let jump = r.get("connections.jump").unwrap();
        assert!(jump.kind.from_plain(jump.id, "ops@bastion:22").is_ok());
        assert!(jump.kind.from_plain(jump.id, "ops@bast ion").is_err());
    }

    #[test]
    fn limits_are_checked() {
        let mut doc = SettingsDoc::default();
        assert!(doc.check_limits().is_ok());
        doc.app.insert("x".repeat(129), Value::Bool(true));
        assert!(doc.check_limits().is_err());
        doc.app.clear();
        doc.app
            .insert("a".into(), Value::Text("x".repeat(MAX_VALUE_BYTES + 1)));
        assert!(doc.check_limits().is_err());
        doc.app.clear();
        for i in 0..=MAX_VALUES_PER_RECORD {
            doc.app.insert(format!("k{i}"), Value::Bool(true));
        }
        assert!(doc.check_limits().is_err());
    }
}
