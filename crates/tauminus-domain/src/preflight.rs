// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Last known host facts, kept separately from the outcome of the latest check.

/// Programs that /etc/shells or a shell database may list but that exit at once or never
/// read a command: they refuse a login (`nologin`, `false`, `git-shell`, `scponly`,
/// `rssh`) or run one action (`true`, `sync`, `halt`, `poweroff`, `reboot`, `shutdown`).
pub const NON_INTERACTIVE_SHELLS: [&str; 12] = [
    "false",
    "true",
    "nologin",
    "git-shell",
    "scponly",
    "rssh",
    "sync",
    "halt",
    "poweroff",
    "reboot",
    "shutdown",
    "smrsh",
];

/// Whether the program at `path` can host an interactive terminal. The one predicate: the
/// probe drops what fails it, the launch choices and the default-shell setter refuse it,
/// and a saved default that fails it is ignored at launch. It judges the file name only,
/// without case and without a `.exe` suffix.
pub fn can_host_terminal(path: &str) -> bool {
    let name = path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(path)
        .to_ascii_lowercase();
    let name = name.strip_suffix(".exe").unwrap_or(&name);
    !name.is_empty() && !NON_INTERACTIVE_SHELLS.contains(&name)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckStatus {
    Found,
    NotFound,
    Unsupported,
    Failed,
}

pub const TMUX_SERVER_TOO_OLD: &str = "the running tmux server requires version 3.2 or later";
pub const TMUX_SERVER_UNVERIFIED: &str =
    "Could not verify the running tmux server. Retry preflight or continue without persistence.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignIn {
    Unknown,
    SignedIn,
    SignedOut,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Discovery {
    pub name: String,
    pub path: String,
    pub version: Option<String>,
    pub signed_in: SignIn,
    pub login: bool,
    pub args: Vec<String>,
    /// When this fact was last read, in Unix milliseconds. A fact kept from an earlier
    /// check keeps its own time, so a stale fact is never shown as current.
    pub observed_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeResult {
    pub group: String,
    pub status: CheckStatus,
    pub reason: Option<String>,
    pub checked_ms: i64,
    pub observed_ms: Option<i64>,
    /// Last successful facts, retained when the latest check fails.
    pub data: Vec<Discovery>,
}

/// Last read of the tmux package database and the user's installation authority.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TmuxPackage {
    /// Version reported by the running default server at the dependency check.
    pub server_version: Option<String>,
    pub last_version: Option<String>,
    pub source: Option<String>,
    pub permission: Option<String>,
    pub candidate: Option<String>,
    pub installed: Option<String>,
    pub newer: Option<bool>,
    pub reason: Option<String>,
    pub instructions: Option<String>,
    pub failed: bool,
    pub checked_ms: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostInventory {
    /// The discovered executable path and its package layout, keyed by CLI name.
    pub agent_sources: std::collections::BTreeMap<String, (String, String)>,
    pub tmux_package: Option<TmuxPackage>,
    pub probes: Vec<ProbeResult>,
    /// An executable selected from a successful shell discovery.
    pub default_shell: Option<String>,
    pub host_binding: Option<String>,
}

impl HostInventory {
    pub fn probe(&self, group: &str) -> Option<&ProbeResult> {
        self.probes.iter().find(|p| p.group == group)
    }

    /// The shells a terminal may start: facts of a successful check or the last known
    /// facts of a failed one, without the programs that cannot host a terminal. This is
    /// the only list the launcher, Settings and the default-shell setter draw from.
    pub fn launch_shells(&self) -> Vec<&Discovery> {
        self.probe("shells")
            .filter(|p| matches!(p.status, CheckStatus::Found | CheckStatus::Failed))
            .map_or_else(Vec::new, |p| {
                p.data
                    .iter()
                    .filter(|shell| can_host_terminal(&shell.path))
                    .collect()
            })
    }

    /// The shell a terminal starts when none is asked for: the chosen default when it is
    /// still a launch shell, else the login shell, else the first one listed.
    pub fn default_launch(&self) -> Option<&Discovery> {
        let shells = self.launch_shells();
        self.default_shell
            .as_deref()
            .and_then(|path| shells.iter().copied().find(|s| s.path == path))
            .or_else(|| shells.iter().copied().find(|s| s.login))
            .or_else(|| shells.first().copied())
    }

    pub fn shell(&self, path: &str) -> Option<&Discovery> {
        self.launch_shells()
            .into_iter()
            .find(|shell| shell.path == path)
    }

    /// A version can prove the required minimum is missing, but cannot prove the
    /// control protocol works. The explicit runtime handshake owns positive evidence.
    pub fn tmux_control(&self) -> Capability {
        let Some(probe) = self.probe("runtimes") else {
            return Self::capability(false, false, "runtime has not been checked");
        };
        if probe.status != CheckStatus::Found {
            return Self::capability(
                false,
                false,
                probe.reason.as_deref().unwrap_or("runtime check failed"),
            );
        }
        let Some(tmux) = probe.data.iter().find(|d| d.name == "tmux") else {
            return Self::capability(false, false, "tmux is not installed");
        };
        // The inventory keeps the bare version token ("3.4"); an inventory written before
        // that kept the whole "tmux 3.4" output, and still reads.
        let version = tmux.version.as_deref().unwrap_or("").trim();
        let version = version.strip_prefix("tmux ").unwrap_or(version);
        let Some(version) = crate::TmuxVersion::parse(version) else {
            return Self::capability(false, false, "tmux version check is unavailable");
        };
        if version < crate::TmuxVersion::MIN {
            return Self::capability(true, false, "tmux control mode requires tmux 3.2 or later");
        }
        if probe.reason.as_deref() == Some(TMUX_SERVER_UNVERIFIED) {
            return Self::capability(false, false, TMUX_SERVER_UNVERIFIED);
        }
        if probe.reason.as_deref() == Some(TMUX_SERVER_TOO_OLD)
            || self
                .tmux_package
                .as_ref()
                .and_then(|p| p.server_version.as_deref())
                .and_then(crate::TmuxVersion::parse)
                .is_some_and(|v| v < crate::TmuxVersion::MIN)
        {
            return Self::capability(true, false, TMUX_SERVER_TOO_OLD);
        }
        Self::capability(
            false,
            false,
            "tmux control protocol requires an explicit runtime handshake",
        )
    }

    /// Herdr has no safe background session-list probe (ADR 0044). Installed
    /// binaries can be reported without pretending the optional scan is available.
    pub fn herdr_background_sessions(&self) -> Capability {
        Self::capability(
            false,
            false,
            "Herdr session discovery requires an explicit rescan",
        )
    }

    /// Compatibility is decided per capability. Optional gaps never block a runtime.
    pub fn capability(required: bool, available: bool, reason: &str) -> Capability {
        Capability {
            enabled: available,
            needs_update: required && !available,
            reason: (!available).then(|| reason.to_owned()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capability {
    pub enabled: bool,
    pub needs_update: bool,
    pub reason: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn programs_that_exit_at_once_cannot_host_a_terminal() {
        for path in [
            "/bin/false",
            "/usr/sbin/nologin",
            "/usr/bin/git-shell",
            "/sbin/HALT",
            "C:\\tools\\true.exe",
            "/sbin/shutdown",
        ] {
            assert!(!can_host_terminal(path), "{path}");
        }
        for path in [
            "/bin/bash",
            "/usr/bin/fish",
            "C:\\Windows\\System32\\cmd.exe",
            "/usr/bin/nu",
        ] {
            assert!(can_host_terminal(path), "{path}");
        }
        assert!(!can_host_terminal(""));
    }

    #[test]
    fn a_capability_gap_only_requires_update_when_required() {
        let optional = HostInventory::capability(false, false, "no structured events");
        assert!(!optional.enabled && !optional.needs_update);
        assert_eq!(optional.reason.as_deref(), Some("no structured events"));
        assert!(HostInventory::capability(true, false, "no control mode").needs_update);
    }
}

#[cfg(test)]
mod runtime_tests {
    use super::*;
    #[test]
    fn old_tmux_needs_update_but_optional_herdr_scan_only_disables_itself() {
        let mut inventory = HostInventory::default();
        inventory.probes.push(ProbeResult {
            group: "runtimes".into(),
            status: CheckStatus::Found,
            reason: None,
            checked_ms: 0,
            observed_ms: Some(0),
            data: vec![Discovery {
                name: "tmux".into(),
                path: "/bin/tmux".into(),
                version: Some("tmux 3.1".into()),
                signed_in: SignIn::Unknown,
                login: false,
                args: vec![],
                observed_ms: None,
            }],
        });
        assert!(inventory.tmux_control().needs_update);
        inventory.probes[0].data[0].version = Some("tmux 3.6a".into());
        let unverified = inventory.tmux_control();
        assert!(!unverified.enabled && !unverified.needs_update);
        assert!(unverified.reason.unwrap().contains("handshake"));
        let optional = inventory.herdr_background_sessions();
        assert!(!optional.enabled && !optional.needs_update && optional.reason.is_some());
    }
}
