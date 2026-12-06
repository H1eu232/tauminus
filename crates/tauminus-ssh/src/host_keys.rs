// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Deciding whether to trust a server's host key or host certificate.
//!
//! Tauminus reads the user's and the system's `known_hosts` files and writes
//! only to its own file, so it never edits `~/.ssh`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use rand::TryRng;
use russh::keys::ssh_key::certificate::CertType;
use russh::keys::ssh_key::{Certificate, HashAlg, PublicKey};
use tauminus_app::ports::{Answer, ChangedKey, ConnectError, KeyReplacement, Prompt, Prompter};
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;
use tracing::{debug, warn};

use crate::known_hosts::{self, KnownHosts, Verdict};

/// Where host keys are read from and remembered to.
#[derive(Debug, Clone)]
pub struct HostKeyStore {
    read_from: Vec<PathBuf>,
    remember_in: PathBuf,
    /// Held for each write to `remember_in`, so a key appended while
    /// another is being replaced is not lost.
    writing: Arc<Mutex<()>>,
}

impl HostKeyStore {
    /// Reads `read_from` in order (missing files are fine) and appends newly
    /// trusted keys to `remember_in`, which is also read.
    pub fn new(read_from: Vec<PathBuf>, remember_in: PathBuf) -> Self {
        Self {
            read_from,
            remember_in,
            writing: Arc::default(),
        }
    }

    /// The OpenSSH locations: `~/.ssh/known_hosts`, `~/.ssh/known_hosts2`,
    /// and the system-wide files.
    pub fn openssh_files(home: Option<&Path>) -> Vec<PathBuf> {
        let mut files = Vec::new();
        if let Some(home) = home {
            files.push(home.join(".ssh/known_hosts"));
            files.push(home.join(".ssh/known_hosts2"));
        }
        if cfg!(unix) {
            files.push("/etc/ssh/ssh_known_hosts".into());
            files.push("/etc/ssh/ssh_known_hosts2".into());
        }
        files
    }

    /// Reads every file and parses them off the async workers: a large file
    /// costs tens of milliseconds to parse. Called once per hop, so a key
    /// remembered on one hop is seen by the next. O(total size).
    ///
    /// A file that exists but cannot be read fails the connect: skipping it
    /// would turn a changed key into a new one.
    pub(crate) async fn load(&self) -> Result<Arc<KnownHosts>, ConnectError> {
        let mut contents = Vec::new();
        for file in self
            .read_from
            .iter()
            .chain(std::iter::once(&self.remember_in))
        {
            match tokio::fs::read(file).await {
                Ok(bytes) => contents.push((file.clone(), bytes)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(ConnectError::Io(std::io::Error::new(
                        e.kind(),
                        format!("cannot read {}: {e}", file.display()),
                    )));
                }
            }
        }
        let parse = move || {
            let mut known = KnownHosts::default();
            for (file, bytes) in &contents {
                for skipped in known.extend(bytes, file) {
                    warn!(at = %skipped.location, reason = skipped.reason, "skipping known_hosts line");
                }
            }
            known
        };
        tokio::task::spawn_blocking(parse)
            .await
            .map(Arc::new)
            .map_err(|e| ConnectError::Io(std::io::Error::other(e)))
    }

    /// Appends a hashed line for `key`. The file is created private to the
    /// user (0600 on Unix).
    async fn remember(&self, host: &str, port: u16, key: &PublicKey) -> std::io::Result<()> {
        let _writing = self.writing.lock().await;
        if let Some(parent) = self.remember_in.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let line = known_hosts::hashed_line(host, port, key)?;
        let mut options = tokio::fs::OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(&self.remember_in).await?;
        file.write_all(format!("{line}\n").as_bytes()).await?;
        file.flush().await
    }

    /// Rewrites Tauminus's own file without the lines that record a key
    /// for `host` alone, and with a hashed line for `key`. The new file
    /// replaces the old in one rename, private to the user (0600 on Unix).
    /// O(file size).
    async fn replace(&self, host: &str, port: u16, key: &PublicKey) -> std::io::Result<()> {
        let _writing = self.writing.lock().await;
        let contents = match tokio::fs::read(&self.remember_in).await {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e),
        };
        let mut kept = known_hosts::without_host(&contents, host, port);
        if !kept.is_empty() && !kept.ends_with(b"\n") {
            kept.push(b'\n');
        }
        kept.extend_from_slice(known_hosts::hashed_line(host, port, key)?.as_bytes());
        kept.push(b'\n');
        replace_file(&self.remember_in, &kept, staging_names(&self.remember_in)).await
    }

    /// Decides whether to continue with `presented`, given `known` from
    /// [`Self::load`], asking the user only when nothing about the key is on
    /// record. A changed key goes on only when `replace` approves this very
    /// key for this host and every saved line for it is Tauminus's own.
    pub(crate) async fn check(
        &self,
        known: &KnownHosts,
        host: &str,
        port: u16,
        presented: &Presented<'_>,
        prompter: &Arc<dyn Prompter>,
        replace: Option<&KeyReplacement>,
    ) -> Result<(), ConnectError> {
        let revoked = |recorded: &known_hosts::Location| ConnectError::HostKeyRevoked {
            host: host.to_owned(),
            port,
            recorded: recorded.to_string(),
        };
        let key = match presented {
            Presented::Certificate(cert) => {
                match trusted_certificate(known, host, port, cert, unix_now()) {
                    Ok(()) => return Ok(()),
                    Err(CertRejection::Revoked(recorded)) => return Err(revoked(recorded)),
                    Err(CertRejection::Untrusted(reason)) => {
                        // OpenSSH falls back to the plain key when a
                        // certificate is not trusted; so do we.
                        debug!(
                            host,
                            port, reason, "host certificate not trusted; checking its key"
                        );
                        PublicKey::from(cert.public_key().clone())
                    }
                }
            }
            Presented::Key(key) => (*key).clone(),
        };
        let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();
        match known.verify(host, port, &key) {
            Verdict::Known(_) => return Ok(()),
            Verdict::Changed { recorded } => {
                let saved = known.saved_keys(host, port);
                // Any line for the host in that file, not only the first and
                // not only the ones read here: `ssh-keygen -R` drops every one
                // by its host field, and with it other pins. A file that
                // cannot be read again counts as shared, so the advice names
                // its lines instead of a command.
                let shared = saved
                    .iter()
                    .any(|s| s.location.file == recorded.file && !s.only_this_host)
                    || tokio::fs::read(&recorded.file).await.map_or(true, |bytes| {
                        known_hosts::removal_unpins_others(&bytes, host, port)
                    });
                // Every line Tauminus may rewrite: its own, naming this host
                // alone. One in `~/.ssh`, or shared, is the user's to remove.
                let replaceable = !shared
                    && !saved.is_empty()
                    && saved
                        .iter()
                        .all(|s| s.only_this_host && s.location.file == self.remember_in);
                let approved = replace.is_some_and(|r| {
                    r.host == host && r.port == port && r.fingerprint == fingerprint
                });
                if approved && replaceable {
                    return self
                        .replace(host, port, &key)
                        .await
                        .map_err(ConnectError::Io);
                }
                let shown = saved
                    .iter()
                    .find(|s| *s.location == recorded)
                    .map(|s| s.key);
                return Err(ConnectError::HostKeyChanged {
                    host: host.to_owned(),
                    port,
                    fingerprint,
                    recorded: recorded.to_string(),
                    detail: Box::new(ChangedKey {
                        algorithm: key.algorithm().to_string(),
                        saved_algorithm: shown
                            .map(|k| k.algorithm().to_string())
                            .unwrap_or_default(),
                        saved_fingerprint: shown
                            .map(|k| k.fingerprint(HashAlg::Sha256).to_string())
                            .unwrap_or_default(),
                        replaceable,
                        shared,
                    }),
                });
            }
            Verdict::Revoked(recorded) => return Err(revoked(&recorded)),
            Verdict::Unknown => {}
        }
        let answer = prompter
            .ask(Prompt::UnknownHostKey {
                host: host.to_owned(),
                port,
                algorithm: key.algorithm().to_string(),
                fingerprint,
                // An authority covers this host, yet it sent no certificate
                // that checks out: what an interceptor without the CA's key
                // would do.
                certificate_expected: !known.authorities_for(host, port).is_empty(),
            })
            .await;
        match answer {
            Answer::TrustHostKey { remember } => {
                if remember && let Err(e) = self.remember(host, port, &key).await {
                    warn!(error = %e, "could not remember the host key; continuing");
                }
                Ok(())
            }
            _ => Err(ConnectError::HostKeyRejected {
                host: host.to_owned(),
                port,
            }),
        }
    }
}

/// What the server presented during key exchange.
#[derive(Debug)]
pub(crate) enum Presented<'a> {
    Key(&'a PublicKey),
    Certificate(&'a Certificate),
}

/// Fresh names beside `path` for a file that replaces it: hidden, and
/// random, so no one can lay a link or a file there first.
fn staging_names(path: &Path) -> impl Iterator<Item = PathBuf> + use<'_> {
    let name = path.file_name().map_or_else(
        || "known_hosts".into(),
        |n| n.to_string_lossy().into_owned(),
    );
    std::iter::repeat_with(move || {
        let mut random = [0u8; 8];
        // A failed random source still gives a name; `create_new` refuses
        // one that is taken.
        let _ = rand::rngs::SysRng.try_fill_bytes(&mut random);
        let tag = u64::from_be_bytes(random);
        path.with_file_name(format!(".{name}.{tag:016x}.tmp"))
    })
    .take(16)
}

/// Writes `bytes` to a new private file (0600 on Unix) under the first of
/// `names` that does not exist yet, then renames it over `path`.
/// `create_new` never follows a link already at a name, nor reuses a file
/// there with other permissions. The new file is removed if anything fails.
async fn replace_file(
    path: &Path,
    bytes: &[u8],
    names: impl Iterator<Item = PathBuf>,
) -> std::io::Result<()> {
    for fresh in names {
        let mut options = tokio::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = match options.open(&fresh).await {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        };
        let written = async {
            file.write_all(bytes).await?;
            file.sync_all().await?;
            drop(file);
            tokio::fs::rename(&fresh, path).await
        }
        .await;
        if written.is_err() {
            let _ = tokio::fs::remove_file(&fresh).await;
        }
        return written;
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "no free name for the new known_hosts file",
    ))
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Why a host certificate was not accepted.
#[derive(Debug)]
enum CertRejection<'a> {
    /// Its key or its authority is `@revoked`. The connection must stop;
    /// falling back to the plain key would turn a revocation into a prompt.
    Revoked(&'a known_hosts::Location),
    /// Anything else. The plain key inside is checked instead, as OpenSSH does.
    Untrusted(&'static str),
}

/// A host certificate is trusted when neither its key nor its authority is
/// revoked, a `@cert-authority` for this host signed it, it is in its
/// validity window, it is a host certificate, it names this host, and it
/// carries no critical options. Empty principals are rejected, stricter than
/// OpenSSH.
fn trusted_certificate<'a>(
    known: &'a KnownHosts,
    host: &str,
    port: u16,
    cert: &Certificate,
    now: u64,
) -> Result<(), CertRejection<'a>> {
    let certified = PublicKey::from(cert.public_key().clone());
    if let Some(recorded) = known.revocation(host, port, &certified) {
        return Err(CertRejection::Revoked(recorded));
    }
    let authorities = known.authorities_for(host, port);
    if authorities.is_empty() {
        return Err(CertRejection::Untrusted("no @cert-authority for this host"));
    }
    let fingerprints: Vec<_> = authorities
        .iter()
        .map(|ca| ca.fingerprint(HashAlg::Sha256))
        .collect();
    cert.validate_at(now, &fingerprints).map_err(|_| {
        CertRejection::Untrusted("signature, validity window, or authority does not check out")
    })?;
    let ca = PublicKey::from(cert.signature_key().clone());
    if let Some(recorded) = known.revocation(host, port, &ca) {
        return Err(CertRejection::Revoked(recorded));
    }
    if cert.cert_type() != CertType::Host {
        return Err(CertRejection::Untrusted("not a host certificate"));
    }
    if !cert.critical_options().is_empty() {
        return Err(CertRejection::Untrusted(
            "host certificates must not carry critical options",
        ));
    }
    let host = host.to_ascii_lowercase();
    if !cert
        .valid_principals()
        .iter()
        .any(|principal| principal.to_ascii_lowercase() == host)
    {
        return Err(CertRejection::Untrusted(
            "certificate does not name this host",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
