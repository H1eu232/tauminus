// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! What an SSH connection targets, validated before any network or process
//! work starts.
//!
//! Host and user names end up in a `ProxyCommand` that a shell runs, so they
//! are restricted to characters with no meaning to a shell. A name that
//! passes validation cannot inject a command.

use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use thiserror::Error;

use crate::HostPath;

/// A DNS name, an IPv4 address, or an IPv6 literal.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HostName(String);

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum NameError {
    #[error("host name is empty")]
    EmptyHost,
    #[error("host name is longer than 253 characters")]
    HostTooLong,
    #[error(
        "host name label {label:?} is empty, longer than 63 characters, or starts or ends with '-'"
    )]
    BadLabel { label: String },
    #[error("host name contains {found:?}, which is not allowed")]
    HostCharacter { found: char },
    #[error("IPv6 address {0:?} is not valid")]
    BadIpv6(String),
    #[error("user name is empty or longer than 64 characters")]
    UserLength,
    #[error("user name contains {found:?}, which is not allowed")]
    UserCharacter { found: char },
    #[error("port must be between 1 and 65535")]
    Port,
}

impl HostName {
    /// O(n) in the length of the name.
    pub fn parse(text: &str) -> Result<Self, NameError> {
        if text.is_empty() {
            return Err(NameError::EmptyHost);
        }
        if text.len() > 253 {
            return Err(NameError::HostTooLong);
        }
        if text.contains(':') {
            return parse_ipv6(text).map(|()| Self(text.to_owned()));
        }
        if let Some(found) = text
            .chars()
            .find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')))
        {
            return Err(NameError::HostCharacter { found });
        }
        for label in text.trim_end_matches('.').split('.') {
            if label.is_empty()
                || label.len() > 63
                || label.starts_with('-')
                || label.ends_with('-')
            {
                return Err(NameError::BadLabel {
                    label: label.to_owned(),
                });
            }
        }
        Ok(Self(text.to_owned()))
    }

    /// Reads a saved name. An IPv6 literal may also have a shape that builds
    /// before the standard library's check saved, such as `1:2:3`, so a list
    /// that holds one still loads and the entry can be corrected; new input
    /// goes through [`parse`](Self::parse). Such a literal still holds only
    /// hex digits, `:` and `.`, nothing a shell reads. O(n) in the length of
    /// the name.
    ///
    /// # Errors
    /// See [`parse`](Self::parse).
    pub fn parse_stored(text: &str) -> Result<Self, NameError> {
        match Self::parse(text) {
            Err(NameError::BadIpv6(_)) if earlier_ipv6(text) => Ok(Self(text.to_owned())),
            read => read,
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for HostName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// IPv6 literal, as the standard library reads one: eight groups of hex,
/// or fewer with a single `::`, optionally ending in an embedded IPv4
/// address. Zone ids (`%eth0`) are rejected because `%` starts a
/// `ProxyCommand` token. O(n) in the length of `text`.
fn parse_ipv6(text: &str) -> Result<(), NameError> {
    text.parse::<std::net::Ipv6Addr>()
        .map(|_| ())
        .map_err(|_| NameError::BadIpv6(text.to_owned()))
}

/// The IPv6 check of earlier builds, kept so what they saved still reads:
/// hex groups and colons, at most one `::`, three to nine groups, and an
/// optional embedded IPv4 tail. It let through literals with too few or too
/// many groups, such as `1:2:3`. O(n) in the length of `text`.
fn earlier_ipv6(text: &str) -> bool {
    if !text
        .chars()
        .all(|c| c.is_ascii_hexdigit() || c == ':' || c == '.')
    {
        return false;
    }
    let compressions = text.matches("::").count();
    if compressions > 1 || text.contains(":::") {
        return false;
    }
    let groups: Vec<&str> = text.split(':').collect();
    if groups.len() < 3 && compressions == 0 || groups.len() > 9 {
        return false;
    }
    groups.iter().enumerate().all(|(index, group)| {
        if index == groups.len() - 1 && group.contains('.') {
            group.split('.').count() == 4
                && group.split('.').all(|octet| octet.parse::<u8>().is_ok())
        } else {
            group.len() <= 4 && group.chars().all(|c| c.is_ascii_hexdigit())
        }
    })
}

/// A login name. Allows the characters real directories use (letters,
/// digits, `.`, `_`, `-`, `@` for `user@domain`), nothing a shell treats
/// specially.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct UserName(String);

impl UserName {
    pub fn parse(text: &str) -> Result<Self, NameError> {
        if text.is_empty() || text.chars().count() > 64 {
            return Err(NameError::UserLength);
        }
        if let Some(found) = text
            .chars()
            .find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '@')))
        {
            return Err(NameError::UserCharacter { found });
        }
        if text.starts_with('-') {
            // A leading dash reads as an option to `ssh` and friends.
            return Err(NameError::UserCharacter { found: '-' });
        }
        Ok(Self(text.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for UserName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Where to log in: user, host, and port.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Endpoint {
    pub user: UserName,
    pub host: HostName,
    pub port: u16,
}

impl Endpoint {
    pub fn new(user: UserName, host: HostName, port: u16) -> Result<Self, NameError> {
        if port == 0 {
            return Err(NameError::Port);
        }
        Ok(Self { user, host, port })
    }
}

impl fmt::Display for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.port == 22 {
            write!(f, "{}@{}", self.user, self.host)
        } else {
            write!(f, "{}@{}:{}", self.user, self.host, self.port)
        }
    }
}

/// How the first hop's TCP connection is made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    Direct,
    /// A command whose stdin and stdout carry the connection, as in OpenSSH.
    /// The template may use `%h`, `%p`, `%r`, `%n`, and `%%`.
    ProxyCommand(String),
    Socks5 {
        host: HostName,
        port: u16,
    },
    HttpConnect {
        host: HostName,
        port: u16,
    },
}

/// An authentication method, as in OpenSSH `PreferredAuthentications`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AuthMethod {
    /// Keys held by ssh-agent or Pageant.
    Agent,
    /// Key files on disk.
    PublicKey,
    KeyboardInteractive,
    Password,
}

/// How to authenticate. `methods` are tried in order, each only if the
/// server still accepts it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthOptions {
    pub methods: Vec<AuthMethod>,
    /// Explicit key files. Empty means the default `~/.ssh/id_*` names.
    pub identity_files: Vec<PathBuf>,
    /// Offer only the key files, never other keys the agent holds, like
    /// OpenSSH `IdentitiesOnly`. With none listed, the default names, unless
    /// [`AuthOptions::vault_key_only`].
    pub identities_only: bool,
    /// The host itself chose its vault identity, under `IdentitiesOnly`
    /// with a file list it set empty, as Add host saves it: a key that
    /// identity holds is the only key, and no default file stands in for
    /// it. Otherwise, as for an imported host whose identity comes from a
    /// group or the Connections settings, or whose file list is unset, the
    /// default files are still tried after the vault key, as before.
    pub vault_key_only: bool,
    /// The agent to sign with and to forward, like OpenSSH `IdentityAgent`;
    /// `None` is the app's default (`SSH_AUTH_SOCK`, or the Windows agents).
    pub identity_agent: Option<IdentityAgent>,
}

/// Which agent signs, as OpenSSH's `IdentityAgent` names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdentityAgent {
    /// `none`: no agent at all.
    None,
    /// `SSH_AUTH_SOCK`: the agent the environment names.
    Environment,
    /// A socket, or a named pipe on Windows, such as Secretive's: absolute,
    /// or under `~`.
    Path(PathBuf),
    /// `$NAME` or `${NAME}`: the path that variable holds when connecting,
    /// as ssh reads it then; unset or empty, no agent.
    Variable(String),
}

/// Longest agent path taken, in bytes.
const MAX_AGENT_PATH: usize = 4096;

impl IdentityAgent {
    /// Reads `IdentityAgent`'s value: `none`, `SSH_AUTH_SOCK`, `$NAME` or
    /// `${NAME}`, or a path, kept as written (`~` included).
    ///
    /// # Errors
    /// An empty value, a control character, a path over 4096 bytes, a
    /// variable whose name is not one, or a path that is relative: it would
    /// name a socket wherever the app happens to run.
    pub fn parse(text: &str) -> Result<Self, String> {
        let text = text.trim();
        if text.is_empty() {
            return Err("the agent is empty".into());
        }
        if text.len() > MAX_AGENT_PATH || text.chars().any(char::is_control) {
            return Err("the agent path is not one".into());
        }
        if let Some(name) = text.strip_prefix('$') {
            let name = name
                .strip_prefix('{')
                .and_then(|n| n.strip_suffix('}'))
                .unwrap_or(name);
            let valid = name
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
            return if valid {
                Ok(Self::Variable(name.to_owned()))
            } else {
                Err(format!("{text} is not a variable name"))
            };
        }
        Ok(match text {
            // ssh reads `none` in any case.
            none if none.eq_ignore_ascii_case("none") => Self::None,
            "SSH_AUTH_SOCK" => Self::Environment,
            path if is_absolute(path) => Self::Path(PathBuf::from(path)),
            path => return Err(format!("{path} is not an absolute path")),
        })
    }

    /// As `IdentityAgent` writes it; `parse` reads it back.
    #[must_use]
    pub fn to_config(&self) -> String {
        match self {
            Self::None => "none".into(),
            Self::Environment => "SSH_AUTH_SOCK".into(),
            Self::Path(path) => path.display().to_string(),
            Self::Variable(name) => format!("${name}"),
        }
    }
}

/// Absolute on any OS the hosts file may come from: `/…`, `~` or `~/…`, a
/// Windows pipe or UNC path (`\\…`), or a drive (`C:\…`).
fn is_absolute(path: &str) -> bool {
    let drive = path.as_bytes();
    path.starts_with('/')
        || path == "~"
        || path.starts_with("~/")
        || path.starts_with("\\\\")
        || (drive.len() > 2
            && drive[0].is_ascii_alphabetic()
            && drive[1] == b':'
            && matches!(drive[2], b'\\' | b'/'))
}

impl Default for AuthOptions {
    fn default() -> Self {
        Self {
            methods: vec![
                AuthMethod::Agent,
                AuthMethod::PublicKey,
                AuthMethod::KeyboardInteractive,
                AuthMethod::Password,
            ],
            identity_files: Vec::new(),
            identities_only: false,
            vault_key_only: false,
            identity_agent: None,
        }
    }
}

/// Most environment variables one host or group may set.
pub const MAX_ENV: usize = 32;
const MAX_ENV_NAME: usize = 64;
const MAX_ENV_VALUE: usize = 1024;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum EnvError {
    #[error(
        "variable name {0:?} must be 1 to 64 letters, digits, or '_', not starting with a digit"
    )]
    Name(String),
    #[error("the value of {0} must be at most 1024 characters with no control characters but tab")]
    Value(String),
    #[error("at most {MAX_ENV} environment variables")]
    TooMany,
}

/// An environment variable sent before the shell starts, as OpenSSH
/// `SetEnv` does. The server keeps only names its `AcceptEnv` allows.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EnvVar {
    name: String,
    value: String,
}

impl EnvVar {
    /// O(n) in the name and value.
    pub fn parse(name: &str, value: &str) -> Result<Self, EnvError> {
        let mut chars = name.chars();
        let name_ok = name.len() <= MAX_ENV_NAME
            && chars
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !name_ok {
            return Err(EnvError::Name(name.to_owned()));
        }
        let value_ok = value.chars().count() <= MAX_ENV_VALUE
            && !value.chars().any(|c| c.is_control() && c != '\t');
        if !value_ok {
            return Err(EnvError::Value(name.to_owned()));
        }
        Ok(Self {
            name: name.to_owned(),
            value: value.to_owned(),
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn value(&self) -> &str {
        &self.value
    }
}

/// Sorts by name and keeps the first of each name. Fails past [`MAX_ENV`].
/// O(v log v).
pub fn env_list(mut vars: Vec<EnvVar>) -> Result<Vec<EnvVar>, EnvError> {
    vars.sort_by(|a, b| a.name.cmp(&b.name));
    vars.dedup_by(|later, earlier| later.name == earlier.name);
    if vars.len() > MAX_ENV {
        return Err(EnvError::TooMany);
    }
    Ok(vars)
}

/// The character set a host's terminal speaks. Each one keeps ASCII as it
/// is, so escape sequences and control keys pass through untouched; only
/// text outside ASCII is converted to and from UTF-8.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Encoding {
    #[default]
    Utf8,
    /// Western European: Windows-1252, which ISO-8859-1 hosts also read.
    Windows1252,
    /// Cyrillic.
    Windows1251,
    /// Cyrillic, as older Unix hosts use it.
    Koi8R,
    /// Central European.
    Iso8859_2,
    /// Japanese.
    ShiftJis,
    /// Japanese, as Unix hosts use it.
    EucJp,
    /// Simplified Chinese: GB18030, which covers GBK and GB2312.
    Gb18030,
    /// Traditional Chinese.
    Big5,
    /// Korean.
    EucKr,
}

impl Encoding {
    pub const ALL: [Self; 10] = [
        Self::Utf8,
        Self::Windows1252,
        Self::Windows1251,
        Self::Koi8R,
        Self::Iso8859_2,
        Self::ShiftJis,
        Self::EucJp,
        Self::Gb18030,
        Self::Big5,
        Self::EucKr,
    ];

    /// The WHATWG name, as stored and shown.
    pub fn label(self) -> &'static str {
        match self {
            Self::Utf8 => "UTF-8",
            Self::Windows1252 => "windows-1252",
            Self::Windows1251 => "windows-1251",
            Self::Koi8R => "KOI8-R",
            Self::Iso8859_2 => "ISO-8859-2",
            Self::ShiftJis => "Shift_JIS",
            Self::EucJp => "EUC-JP",
            Self::Gb18030 => "gb18030",
            Self::Big5 => "Big5",
            Self::EucKr => "EUC-KR",
        }
    }

    /// One of [`Self::label`], ignoring case. O(1).
    pub fn parse(label: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|e| e.label().eq_ignore_ascii_case(label.trim()))
    }
}

/// What the session asks of the server once connected.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionOptions {
    /// Lets the server use the local ssh-agent, as `ssh -A`. Anyone with
    /// root on the server can use the agent's keys while connected.
    pub forward_agent: bool,
    /// Sorted by name, one per name.
    pub env: Vec<EnvVar>,
    /// What the shell's bytes are in; the app converts to UTF-8 and back.
    pub encoding: Encoding,
    /// A complete command line the server runs on the PTY in place of the
    /// login shell. The app writes it from values it checked (an attach to a
    /// verified tmux session); nothing the host sent goes into it unchecked.
    pub command: Option<String>,
    /// The saved POSIX project folder for a plain login shell.
    pub folder: Option<HostPath>,
    /// Explicit executable and argv selected from the host inventory for a new terminal.
    pub shell: Option<(String, Vec<String>)>,
}

/// How long a connect may take and how often a quiet link is probed. A
/// connect reads them once, when it starts (settings group Connections).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinkTuning {
    /// Limit on each TCP connect, proxy handshake and SSH handshake up to
    /// the host key check.
    pub connect_timeout: Duration,
    /// Interval of SSH keepalives on a quiet link; `None` sends none.
    pub keepalive: Option<Duration>,
}

impl LinkTuning {
    /// Phases of one hop, each of which the connector bounds by
    /// `connect_timeout`. DNS and fallback TCP attempts now share one phase.
    /// Keep the existing conservative automatic-dial ceiling for the remaining phases.
    pub const PHASES_PER_HOP: u32 = 8;
    /// No dial is waited on longer than this, whatever the hops and the timeout.
    pub const MAX_DIAL: Duration = Duration::from_mins(30);

    /// How long an automatic dial through `hops` hops may take before the
    /// worker gives up. Capped at [`MAX_DIAL`](Self::MAX_DIAL). O(1).
    #[must_use]
    pub fn dial_budget(&self, hops: usize) -> Duration {
        let hops = u32::try_from(hops).unwrap_or(u32::MAX);
        self.connect_timeout
            .saturating_mul(Self::PHASES_PER_HOP)
            .saturating_mul(hops)
            .min(Self::MAX_DIAL)
    }
}

impl Default for LinkTuning {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(15),
            keepalive: Some(Duration::from_secs(15)),
        }
    }
}

/// A complete connection: jump hosts in order, then the target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshTarget {
    pub destination: Endpoint,
    pub jumps: Vec<Endpoint>,
    pub route: Route,
    pub auth: AuthOptions,
    /// Applies to the last hop only; jump hosts get neither.
    pub session: SessionOptions,
    pub tuning: LinkTuning,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum TargetError {
    #[error("at most {max} jump hosts are supported, got {got}")]
    TooManyJumps { max: usize, got: usize },
    #[error("ProxyCommand and jump hosts cannot be combined")]
    ProxyWithJumps,
}

impl SshTarget {
    /// OpenSSH has no limit, but a chain longer than this is almost certainly
    /// a loop in someone's config.
    pub const MAX_JUMPS: usize = 8;

    pub fn new(
        destination: Endpoint,
        jumps: Vec<Endpoint>,
        route: Route,
        auth: AuthOptions,
    ) -> Result<Self, TargetError> {
        if jumps.len() > Self::MAX_JUMPS {
            return Err(TargetError::TooManyJumps {
                max: Self::MAX_JUMPS,
                got: jumps.len(),
            });
        }
        if !jumps.is_empty() && matches!(route, Route::ProxyCommand(_)) {
            return Err(TargetError::ProxyWithJumps);
        }
        Ok(Self {
            destination,
            jumps,
            route,
            auth,
            session: SessionOptions::default(),
            tuning: LinkTuning::default(),
        })
    }

    /// The first host the TCP connection reaches.
    pub fn first_hop(&self) -> &Endpoint {
        self.jumps.first().unwrap_or(&self.destination)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ProxyCommandError {
    #[error("unknown token %{0} in ProxyCommand")]
    UnknownToken(char),
    #[error("ProxyCommand ends with a lone %")]
    TrailingPercent,
}

/// Expands `%h` host, `%p` port, `%r` user, `%n` host as given, `%%` percent.
/// Host and user are validated names, so substituting them into a shell
/// command cannot inject syntax. O(n) in the template length.
pub fn expand_proxy_command(
    template: &str,
    endpoint: &Endpoint,
) -> Result<String, ProxyCommandError> {
    let mut out = String::with_capacity(template.len() + 32);
    let mut chars = template.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('h' | 'n') => out.push_str(endpoint.host.as_str()),
            Some('p') => out.push_str(&endpoint.port.to_string()),
            Some('r') => out.push_str(endpoint.user.as_str()),
            Some('%') => out.push('%'),
            Some(other) => return Err(ProxyCommandError::UnknownToken(other)),
            None => return Err(ProxyCommandError::TrailingPercent),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint(user: &str, host: &str, port: u16) -> Endpoint {
        Endpoint::new(
            UserName::parse(user).unwrap(),
            HostName::parse(host).unwrap(),
            port,
        )
        .unwrap()
    }

    #[test]
    fn accepts_dns_names_ipv4_and_ipv6() {
        for host in [
            "example.com",
            "prod-db-2.internal",
            "a",
            "my_host",
            "10.0.0.1",
            "example.com.",
            "::1",
            "fe80::1",
            "2001:db8::8a2e:370:7334",
            "::ffff:192.0.2.1",
            "1:2:3:4:5:6:7:8",
            "FE80::1",
            "::",
        ] {
            assert!(HostName::parse(host).is_ok(), "{host}");
        }
    }

    #[test]
    fn rejects_shell_syntax_and_malformed_hosts() {
        for host in [
            "",
            "host;rm -rf ~",
            "$(id)",
            "a b",
            "`x`",
            "host|nc",
            "-oProxyCommand=x",
            "a..b",
            "-a.com",
            "a-.com",
            "fe80::1%eth0",
            "1:::2",
            "1::2::3",
            "12345::",
            "::ffff:300.0.0.1",
            // Too few groups without `::`, or an empty group.
            "1:2:3",
            "1:2:",
            ":1:2",
            "1:2:3:4:5:6:7",
            // Too many groups.
            "1:2:3:4:5:6:7:8:9",
            "1:2:3:4:5:6:7:8:1.2.3.4",
        ] {
            assert!(
                HostName::parse(host).is_err(),
                "{host:?} should be rejected"
            );
        }
    }

    /// Literals earlier builds saved, which [`HostName::parse`] now refuses.
    const EARLIER_IPV6: [&str; 7] = [
        "1:2:3",
        "1:2:",
        ":1:2",
        "1:2:3:4:5:6:7",
        "1:2:3:4:5:6:7:8:9",
        "1:2:3:4:5:6:7:8:1.2.3.4",
        "::ffff:192.0.2.01",
    ];

    #[test]
    fn a_saved_ipv6_literal_of_an_earlier_shape_still_reads() {
        for host in EARLIER_IPV6 {
            assert!(HostName::parse(host).is_err(), "{host:?} is new input");
            assert_eq!(
                HostName::parse_stored(host).map(|h| h.as_str().to_owned()),
                Ok(host.to_owned()),
                "{host:?} was saved"
            );
        }
        // What either check accepts reads the same.
        for host in ["db.example.com", "10.0.0.1", "fe80::1", "::ffff:192.0.2.1"] {
            assert_eq!(
                HostName::parse_stored(host),
                HostName::parse(host),
                "{host}"
            );
        }
    }

    #[test]
    fn a_saved_name_is_still_refused_what_earlier_builds_refused() {
        for host in [
            "",
            "host;rm -rf ~",
            "$(id)",
            "-oProxyCommand=x",
            "a..b",
            "fe80::1%eth0",
            "1:::2",
            "1::2::3",
            "12345::",
            "::ffff:300.0.0.1",
            "1:2",
            "1:2:3:4:5:6:7:8:9:a",
            "g::1",
            "[::1]",
        ] {
            assert_eq!(
                HostName::parse_stored(host),
                HostName::parse(host),
                "{host:?} should be refused the same way"
            );
            assert!(HostName::parse_stored(host).is_err(), "{host:?}");
        }
        assert_eq!(
            HostName::parse_stored(&format!("{}:1", "1:".repeat(130))),
            Err(NameError::HostTooLong)
        );
    }

    #[test]
    fn rejects_overlong_hosts_and_labels() {
        assert_eq!(
            HostName::parse(&"a".repeat(254)),
            Err(NameError::HostTooLong)
        );
        assert!(matches!(
            HostName::parse(&format!("{}.com", "a".repeat(64))),
            Err(NameError::BadLabel { .. })
        ));
        assert!(HostName::parse(&format!("{}.com", "a".repeat(63))).is_ok());
    }

    #[test]
    fn user_names_allow_directory_forms_and_reject_shell_syntax() {
        for user in [
            "root",
            "deploy",
            "first.last",
            "svc_backup",
            "alice@corp.example",
        ] {
            assert!(UserName::parse(user).is_ok(), "{user}");
        }
        for user in ["", "a b", "x;y", "$USER", "-oX", "a'b", &"u".repeat(65)] {
            assert!(UserName::parse(user).is_err(), "{user:?}");
        }
    }

    #[test]
    fn port_zero_is_rejected() {
        let result = Endpoint::new(
            UserName::parse("u").unwrap(),
            HostName::parse("h").unwrap(),
            0,
        );
        assert_eq!(result, Err(NameError::Port));
    }

    #[test]
    fn endpoint_display_hides_the_default_port() {
        assert_eq!(endpoint("root", "db", 22).to_string(), "root@db");
        assert_eq!(endpoint("root", "db", 2222).to_string(), "root@db:2222");
    }

    #[test]
    fn expands_proxy_command_tokens() {
        let target = endpoint("deploy", "db.internal", 2222);
        assert_eq!(
            expand_proxy_command("nc -X 5 -x proxy:1080 %h %p # %r %n 100%%", &target),
            Ok("nc -X 5 -x proxy:1080 db.internal 2222 # deploy db.internal 100%".into())
        );
    }

    #[test]
    fn proxy_command_rejects_unknown_tokens() {
        let target = endpoint("u", "h", 22);
        assert_eq!(
            expand_proxy_command("ssh -W %h:%p %C", &target),
            Err(ProxyCommandError::UnknownToken('C'))
        );
        assert_eq!(
            expand_proxy_command("nc %h %", &target),
            Err(ProxyCommandError::TrailingPercent)
        );
    }

    #[test]
    fn target_limits_jumps_and_forbids_proxy_command_with_jumps() {
        let hop = endpoint("u", "bastion", 22);
        let jumps = vec![hop.clone(); SshTarget::MAX_JUMPS + 1];
        assert!(matches!(
            SshTarget::new(hop.clone(), jumps, Route::Direct, AuthOptions::default()),
            Err(TargetError::TooManyJumps { .. })
        ));
        assert_eq!(
            SshTarget::new(
                hop.clone(),
                vec![hop.clone()],
                Route::ProxyCommand("nc %h %p".into()),
                AuthOptions::default()
            ),
            Err(TargetError::ProxyWithJumps)
        );
    }

    #[test]
    fn default_auth_tries_keys_before_interactive_methods() {
        assert_eq!(
            AuthOptions::default().methods,
            [
                AuthMethod::Agent,
                AuthMethod::PublicKey,
                AuthMethod::KeyboardInteractive,
                AuthMethod::Password
            ]
        );
    }

    #[test]
    fn first_hop_is_the_first_jump_or_the_destination() {
        let bastion = endpoint("u", "bastion", 22);
        let db = endpoint("u", "db", 22);
        let direct =
            SshTarget::new(db.clone(), vec![], Route::Direct, AuthOptions::default()).unwrap();
        assert_eq!(direct.first_hop(), &db);
        let jumped = SshTarget::new(
            db,
            vec![bastion.clone()],
            Route::Direct,
            AuthOptions::default(),
        )
        .unwrap();
        assert_eq!(jumped.first_hop(), &bastion);
    }

    #[test]
    fn the_dial_budget_is_every_phase_of_every_hop_up_to_half_an_hour() {
        let tuning = |secs| LinkTuning {
            connect_timeout: Duration::from_secs(secs),
            keepalive: None,
        };
        let phases = u64::from(LinkTuning::PHASES_PER_HOP);
        assert_eq!(phases, 8);
        for (secs, hops, budget) in [
            (5_u64, 1_usize, 40_u64),
            (15, 1, 120),
            (15, 2, 240),
            (120, 1, 960),
            (120, 2, 1_800),
            (120, 9, 1_800),
        ] {
            let got = tuning(secs).dial_budget(hops);
            assert_eq!(got, Duration::from_secs(budget), "{secs} s, {hops} hops");
        }
        assert_eq!(tuning(120).dial_budget(usize::MAX), LinkTuning::MAX_DIAL);
    }
}
