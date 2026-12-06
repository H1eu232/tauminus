// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Hosts from the user's OpenSSH config, for import.
//!
//! The aliases come from the `Host` lines of `~/.ssh/config` and the files
//! it includes. Each alias is then resolved with `ssh -G`, which is
//! OpenSSH's own answer, system config and `Match` blocks included. Without
//! an `ssh` binary, a resolver for the keywords Tauminus imports does the
//! work instead; it agrees with `ssh -G` on the test corpus but skips
//! `Match` blocks.
//!
//! `ssh -G` evaluates `Match exec` lines, which run commands from the
//! user's config, as every `ssh` invocation does.

mod parse;

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use tauminus_app::ports::{BoxFuture, ConfigHost, ConfigListing, Resolved, SshConfigSource};
use tokio::process::Command;
use tokio::sync::Semaphore;

/// `ssh -G` runs at once. Each takes a few milliseconds.
const PARALLEL: usize = 8;
/// One `ssh -G` should take milliseconds; a `Match exec` that hangs is cut off.
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(5);
/// The whole reading, files and `ssh -G` runs together, when the caller sets
/// no deadline of its own: past it, aliases not resolved yet are reported.
/// 10 000 aliases at 8 in parallel could otherwise take hours.
const IMPORT_DEADLINE: Duration = Duration::from_secs(30);
/// An alias not resolved by the deadline: `ssh -G` did not answer for it,
/// or the built-in resolver did not reach it.
const UNRESOLVED: &str = "ssh -G did not answer in the time the import allows";
/// `IdentityFile` values OpenSSH uses, and `ssh -G` prints, when none is
/// configured.
pub(crate) const DEFAULT_IDENTITIES: &[&str] = &[
    "id_rsa",
    "id_ecdsa",
    "id_ecdsa_sk",
    "id_ed25519",
    "id_ed25519_sk",
    "id_mldsa44_ed25519",
    "id_xmss",
    "id_dsa",
];

/// The user's OpenSSH client configuration.
#[derive(Debug, Clone)]
pub struct OpenSshConfig {
    file: PathBuf,
    home: PathBuf,
    local_user: String,
    ssh: Option<PathBuf>,
    /// Pass `-F file` to `ssh -G`. Off for the real config, so the system
    /// config applies as it does for the user's own `ssh`.
    explicit: bool,
}

impl OpenSshConfig {
    /// `~/.ssh/config`, resolved with the `ssh` found on `PATH`, if any.
    pub fn user(home: PathBuf, local_user: String) -> Self {
        Self {
            file: home.join(".ssh").join("config"),
            ssh: find_ssh(),
            home,
            local_user,
            explicit: false,
        }
    }

    /// `file` alone, resolved with `ssh` if given. For tests and tools.
    pub fn file(file: PathBuf, home: PathBuf, local_user: String, ssh: Option<PathBuf>) -> Self {
        Self {
            file,
            home,
            local_user,
            ssh,
            explicit: true,
        }
    }

    /// How many hosts the config names, reading files only.
    pub async fn alias_count(&self) -> usize {
        let (file, home) = (self.file.clone(), self.home.clone());
        tokio::task::spawn_blocking(move || parse::named(&parse::read(&file, &home)).1)
            .await
            .unwrap_or(0)
    }

    async fn read(&self) -> std::io::Result<Vec<ConfigHost>> {
        Ok(self
            .read_by(std::time::Instant::now() + IMPORT_DEADLINE)
            .await?
            .hosts)
    }

    /// Reads the config and the files it includes, then resolves its first
    /// [`parse::MAX_ALIASES`] aliases, all by `deadline`. Files still being
    /// read then fail the reading; an alias `ssh -G` has not answered for by
    /// then is reported with that problem.
    async fn read_by(&self, deadline: std::time::Instant) -> std::io::Result<ConfigListing> {
        let deadline = tokio::time::Instant::from_std(deadline);
        let (file, home) = (self.file.clone(), self.home.clone());
        // A file on a slow mount can hold the blocking read: past the
        // deadline it is left to finish, bounded by the read's budget, and
        // its answer is dropped.
        let reading = tokio::task::spawn_blocking(move || parse::read(&file, &home));
        let lines = tokio::time::timeout_at(deadline, reading)
            .await
            .map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "the config and the files it includes took longer to read than the import allows",
                )
            })?
            .map_err(std::io::Error::other)?;
        let (aliases, total) = parse::named(&lines);
        let Some(ssh) = &self.ssh else {
            // Each alias is resolved over every line: off the runtime, and
            // only until the deadline, as `ssh -G` is.
            let this = self.clone();
            let until = deadline.into_std();
            let resolving = tokio::task::spawn_blocking(move || {
                aliases
                    .into_iter()
                    .map(|alias| {
                        if std::time::Instant::now() >= until {
                            return ConfigHost {
                                alias,
                                problem: Some(UNRESOLVED.to_owned()),
                                ..ConfigHost::default()
                            };
                        }
                        this.tidy(parse::resolve(&lines, &alias))
                    })
                    .collect()
            });
            let hosts = resolving.await.map_err(std::io::Error::other)?;
            return Ok(ConfigListing { hosts, total });
        };
        let permits = Arc::new(Semaphore::new(PARALLEL));
        let mut tasks = tokio::task::JoinSet::new();
        for (index, alias) in aliases.iter().enumerate() {
            let permits = Arc::clone(&permits);
            let mut command = Command::new(ssh);
            command.arg("-G");
            if self.explicit {
                command.arg("-F").arg(&self.file);
            }
            command
                .arg("--")
                .arg(alias)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            let alias = alias.clone();
            tasks.spawn(async move {
                let _permit = permits.acquire_owned().await;
                let host = match run_ssh_g(command).await {
                    Ok(output) => parse_ssh_g(&alias, &output),
                    Err(problem) => ConfigHost {
                        alias,
                        problem: Some(problem),
                        ..ConfigHost::default()
                    },
                };
                (index, host)
            });
        }
        let mut hosts: Vec<Option<ConfigHost>> = vec![None; aliases.len()];
        let collect = async {
            while let Some(joined) = tasks.join_next().await {
                if let Ok((index, host)) = joined {
                    hosts[index] = Some(host);
                }
            }
        };
        if tokio::time::timeout_at(deadline, collect).await.is_err() {
            tracing::warn!("ssh -G took longer than the import allows");
        }
        // Ends what still runs, process groups included, before the
        // reading returns.
        tasks.shutdown().await;
        // OpenSSH's answer is the reference: an alias it could not resolve
        // is reported, never guessed by the built-in resolver.
        let hosts = hosts.into_iter().zip(&aliases).map(|(host, alias)| {
            host.unwrap_or_else(|| ConfigHost {
                alias: alias.clone(),
                problem: Some(UNRESOLVED.to_owned()),
                ..ConfigHost::default()
            })
        });
        Ok(ConfigListing {
            hosts: hosts.map(|h| self.tidy(h)).collect(),
            total,
        })
    }

    /// Drops what equals the default, so the saved host inherits it: the
    /// local user, port 22, and the default key list `ssh -G` prints when no
    /// `IdentityFile` is set. [`ConfigHost::resolved`] keeps the user and
    /// keys as resolved, for showing: the local user when the config names
    /// none, and OpenSSH's default keys when it names none.
    fn tidy(&self, mut host: ConfigHost) -> ConfigHost {
        if host.problem.is_none() {
            host.resolved = Resolved {
                user: Some(host.user.clone().unwrap_or_else(|| self.local_user.clone())),
                identity_files: if host.identity_files.is_empty() {
                    DEFAULT_IDENTITIES
                        .iter()
                        .map(|name| PathBuf::from(format!("~/.ssh/{name}")))
                        .collect()
                } else {
                    host.identity_files.clone()
                },
            };
        }
        if host.user.as_deref() == Some(self.local_user.as_str()) {
            host.user = None;
        }
        if host.port == Some(22) {
            host.port = None;
        }
        // The defaults depend on the OpenSSH version, and Tauminus uses its
        // own when none are listed, with or without IdentitiesOnly.
        if host.identity_files.iter().all(|f| is_default_identity(f)) {
            host.identity_files.clear();
        }
        host
    }
}

impl SshConfigSource for OpenSshConfig {
    fn hosts(&self) -> BoxFuture<'_, Result<Vec<ConfigHost>, std::io::Error>> {
        Box::pin(self.read())
    }

    fn listing(
        &self,
        deadline: std::time::Instant,
    ) -> BoxFuture<'_, Result<ConfigListing, std::io::Error>> {
        Box::pin(self.read_by(deadline))
    }
}

fn is_default_identity(path: &Path) -> bool {
    let in_ssh_dir = path
        .parent()
        .is_some_and(|dir| dir.ends_with(".ssh") || dir == Path::new("~/.ssh"));
    in_ssh_dir
        && path
            .file_name()
            .is_some_and(|name| DEFAULT_IDENTITIES.iter().any(|d| name == *d))
}

/// Reads the keywords Tauminus imports from `ssh -G` output, one
/// `keyword value` per line.
fn parse_ssh_g(alias: &str, output: &str) -> ConfigHost {
    let mut host = ConfigHost {
        alias: alias.to_owned(),
        hostname: alias.to_owned(),
        ..ConfigHost::default()
    };
    for line in output.lines() {
        let Some((keyword, value)) = line.split_once(' ') else {
            continue;
        };
        let value = value.trim();
        match keyword {
            "hostname" => value.clone_into(&mut host.hostname),
            "user" => host.user = Some(value.to_owned()),
            "port" => host.port = value.parse().ok(),
            "proxyjump" if !value.eq_ignore_ascii_case("none") => {
                host.proxy_jump = Some(value.to_owned());
            }
            "proxycommand" if !value.eq_ignore_ascii_case("none") => {
                host.proxy_command = Some(value.to_owned());
            }
            "identityfile" => host.identity_files.push(PathBuf::from(value)),
            "identitiesonly" => host.identities_only = value.eq_ignore_ascii_case("yes"),
            "identityagent" => host.identity_agent = Some(value.to_owned()),
            // Only `yes`: a socket path names a restricted agent, and
            // forwarding the default one instead would expose every key.
            // `no` is also what `ssh -G` prints when nothing sets it.
            "forwardagent" if value.eq_ignore_ascii_case("yes") => host.forward_agent = Some(true),
            // OpenSSH before 9.x prints a repeated name again; the first
            // value is the one ssh sends.
            "setenv" => {
                if let Some((name, value)) = value.split_once('=')
                    && !host.set_env.iter().any(|(n, _)| n == name)
                {
                    host.set_env.push((name.to_owned(), value.to_owned()));
                }
            }
            _ => {}
        }
    }
    host
}

/// Runs one `ssh -G` in its own process group, so a timeout also ends what
/// a `Match exec` line started, and so does the reading's deadline, which
/// drops this run. The error is OpenSSH's first line of complaint,
/// shortened.
async fn run_ssh_g(mut command: Command) -> Result<String, String> {
    #[cfg(unix)]
    command.process_group(0);
    #[cfg(windows)]
    command.creation_flags(windows_sys::Win32::System::Threading::CREATE_SUSPENDED);
    let child = command
        .spawn()
        .map_err(|e| format!("could not run ssh -G: {e}"))?;
    #[cfg(windows)]
    let group =
        windows_job::contain(&child).map_err(|e| format!("could not contain ssh -G: {e}"))?;
    #[cfg(not(windows))]
    let group = Group(child.id());
    match tokio::time::timeout(RESOLVE_TIMEOUT, child.wait_with_output()).await {
        Ok(Ok(output)) => {
            #[cfg(not(windows))]
            group.exited();
            #[cfg(windows)]
            drop(group);
            if output.status.success() {
                return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
            }
            let stderr = String::from_utf8_lossy(&output.stderr);
            let first = stderr
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty() && !line.starts_with("Pseudo-terminal"))
                .unwrap_or("ssh -G failed");
            Err(first.chars().take(200).collect())
        }
        Ok(Err(e)) => Err(format!("could not run ssh -G: {e}")),
        Err(_) => Err(format!(
            "ssh -G did not answer within {} s",
            RESOLVE_TIMEOUT.as_secs()
        )),
    }
}

/// The process group of one `ssh -G`, ended when this is dropped while
/// `ssh` may still run: after its own timeout, or when the reading's
/// deadline drops the run. `kill_on_drop` ends `ssh` alone, not what a
/// `Match exec` line started in its group.
#[cfg(not(windows))]
struct Group(Option<u32>);

#[cfg(not(windows))]
impl Group {
    /// `ssh` ended by itself: its group is left alone.
    fn exited(mut self) {
        self.0 = None;
    }
}

#[cfg(not(windows))]
impl Drop for Group {
    fn drop(&mut self) {
        kill_group(self.0.take());
    }
}

#[cfg(unix)]
fn kill_group(pid: Option<u32>) {
    use nix::sys::signal::{Signal, killpg};
    use nix::unistd::Pid;
    if let Some(pid) = pid.and_then(|p| i32::try_from(p).ok()) {
        let _ = killpg(Pid::from_raw(pid), Signal::SIGKILL);
    }
}

#[cfg(not(any(unix, windows)))]
fn kill_group(_pid: Option<u32>) {}

#[cfg(windows)]
mod windows_job;

/// The `ssh` binary on `PATH`. Relative entries are skipped: they resolve
/// against the working directory, where anyone could plant an `ssh`.
fn find_ssh() -> Option<PathBuf> {
    let name = if cfg!(windows) { "ssh.exe" } else { "ssh" };
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join(name))
            .find(|candidate| candidate.is_file())
    })
}

#[cfg(test)]
mod tests;
