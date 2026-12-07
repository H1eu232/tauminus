// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, de::DeserializeOwned};
use tauminus_domain::{HostId, HostRef, RuntimeId, RuntimeInstance, SessionKey};

use crate::host_links::{HerdrScan, HerdrSession};
use crate::ports::{
    BoxFuture, EntryKind, ExecError, RemoteMetadata, RemoteRead, SftpPort, SshConnection,
    TerminalEvent, TerminalInput, TerminalStream,
};

use super::{ExecStream, OpenClass, OpenSlots, SnapshotEnv, open_owned};

const SCAN_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_CONFIG: u64 = 64 * 1024;
const MAX_HELLO: usize = 64 * 1024;
const MAX_LISTING: usize = 8 * 1024 * 1024;
const MAX_SESSIONS: usize = 20_000;
const MAX_PATH_DEPTH: usize = 32;
const CLOSED: &str = "the Herdr socket closed before replying";
const STALE: &str = "the existing Herdr socket could not be opened. Start core in the Herdr tab, or remove the stale socket";
// No generation is asked for: a core of another generation then answers with
// its own generation and version instead of an error, so it reads Needs update
// with what it runs (ADR 0044).
const HELLO: &str =
    "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"hello\",\"params\":{\"framed\":false}}\n";
const LIST: &str =
    "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"terminal.list\",\"params\":{\"all\":false}}\n";

// The desktop writes its machine-owned spaces (including mod-only ones) to this Core document.
const LAYOUT: &str =
    "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"doc.get\",\"params\":{\"name\":\"herdr-app\"}}\n";

#[derive(Deserialize)]
struct LayoutReply {
    version: u64,
    value: Layout,
}
#[derive(Deserialize)]
struct Layout {
    spaces: Vec<LayoutSpace>,
}
#[derive(Deserialize)]
struct LayoutSpace {
    id: String,
}

pub(super) async fn space_ids(
    connection: &Arc<dyn SshConnection>,
    slots: &OpenSlots,
    sftp: &dyn SftpPort,
    env: &SnapshotEnv,
) -> Result<Vec<String>, ExecError> {
    let (mut stream, hello) = open_core(connection, slots, sftp, env)
        .await?
        .ok_or_else(|| unavailable(STALE))?;
    if !hello.supported() {
        return Err(unavailable("unsupported Herdr core"));
    }
    hello.instance()?;
    // A missing, unwritten, malformed or unsupported document cannot prove deletion.
    let layout: LayoutReply = rpc(&mut stream.stream, 2, LAYOUT, MAX_LISTING).await?;
    if layout.version == 0 || layout.value.spaces.iter().any(|s| s.id.trim().is_empty()) {
        return Err(unavailable("unrecognized Herdr layout document"));
    }
    Ok(layout.value.spaces.into_iter().map(|s| s.id).collect())
}

pub(super) async fn scan_herdr(
    host: &HostId,
    connection: &Arc<dyn SshConnection>,
    slots: &OpenSlots,
    sftp: &dyn SftpPort,
    env: &SnapshotEnv,
) -> Result<HerdrScan, ExecError> {
    tokio::time::timeout(SCAN_TIMEOUT, scan(host, connection, slots, sftp, env))
        .await
        .unwrap_or(Err(ExecError::TimedOut))
}

async fn scan(
    host: &HostId,
    connection: &Arc<dyn SshConnection>,
    slots: &OpenSlots,
    sftp: &dyn SftpPort,
    env: &SnapshotEnv,
) -> Result<HerdrScan, ExecError> {
    let Some((mut stream, hello)) = open_core(connection, slots, sftp, env).await? else {
        return Ok(HerdrScan::Absent);
    };
    if !hello.supported() {
        return Ok(HerdrScan::NeedsUpdate {
            version: hello.shown_version(),
        });
    }
    let instance = hello.instance()?;
    let listing: Listing = rpc(&mut stream.stream, 2, LIST, MAX_LISTING).await?;
    let sessions = listing.sessions(host, &instance)?;
    Ok(HerdrScan::Running {
        version: hello.version,
        sessions,
    })
}

/// Open and identify the existing Core through the same owned socket for every read.
async fn open_core(
    connection: &Arc<dyn SshConnection>,
    slots: &OpenSlots,
    sftp: &dyn SftpPort,
    env: &SnapshotEnv,
) -> Result<Option<(ExecStream, Hello)>, ExecError> {
    let files = SftpFiles(sftp);
    let (socket, _) = socket_path(&files, env).await?;
    match endpoint_metadata(&files, &socket, env.uid).await? {
        None => return Ok(None),
        Some(entry) if owned_socket(&entry, env.uid) => {}
        Some(_) => {
            return Err(unavailable(
                "the Herdr endpoint is not a socket owned by this user",
            ));
        }
    }

    let mut stream = open_owned(
        slots,
        OpenClass::Regular,
        Arc::clone(connection),
        move |conn, _| Box::pin(async move { conn.open_streamlocal(&socket).await }),
        |stream| ExecStream {
            stream,
            complete: false,
        },
        |late| async move { drop(late) },
    )
    .await
    .map_err(|_| unavailable(STALE))?;
    // A socket file with no core behind it accepts the forward and closes it.
    let hello: Hello = match rpc(&mut stream.stream, 1, HELLO, MAX_HELLO).await {
        Err(ExecError::Unreachable(reason)) if reason == CLOSED => {
            return Err(unavailable(STALE));
        }
        reply => reply?,
    };
    Ok(Some((stream, hello)))
}

/// The socket an explicit Herdr action is pinned to with `HC_SOCKET`,
/// resolved as herdr-core resolves it (the config read with TOML
/// semantics), and whether a socket listens there. Each parent must be one
/// only this user or root can change, so nothing can be swapped in behind
/// the path, and the leaf (by lstat, so never a symlink) a socket owned by
/// this user, or nothing yet.
pub(super) async fn pinned_socket(
    files: &dyn HostFiles,
    env: &SnapshotEnv,
) -> Result<(String, bool, u8), ExecError> {
    let (socket, chord) = socket_path(files, env).await?;
    let chord = chord.as_deref().unwrap_or("ctrl+\\");
    let key = chord
        .strip_prefix("ctrl+")
        .filter(|value| value.len() == 1)
        .map(|value| value.as_bytes()[0].to_ascii_lowercase())
        .filter(|key| key.is_ascii_lowercase() || b"@[\\]^_".contains(key))
        .ok_or_else(|| unavailable("the Herdr detach key must be a Ctrl chord"))?;
    match endpoint_metadata(files, &socket, env.uid).await? {
        None => Ok((socket, false, key)),
        Some(entry) if owned_socket(&entry, env.uid) => Ok((socket, true, key)),
        Some(_) => Err(unavailable(
            "the Herdr endpoint is not a socket owned by this user",
        )),
    }
}

/// What the socket checks read on the host: a path's own attributes, never
/// those of a symlink's target, and a small file whose attributes were read.
pub(super) trait HostFiles: Send + Sync {
    /// Reads `paths` ahead, which the checks then ask for one by one.
    fn prefetch<'a>(&'a self, _paths: &'a [String]) -> BoxFuture<'a, Result<(), ExecError>> {
        Box::pin(async { Ok(()) })
    }

    /// The attributes of `path`, or `None` when nothing is there.
    fn metadata<'a>(
        &'a self,
        path: &'a str,
    ) -> BoxFuture<'a, Result<Option<RemoteMetadata>, ExecError>>;

    /// The `len` bytes of the file at `path`, whose attributes are still
    /// `expected` before and after they are read.
    fn read_file<'a>(
        &'a self,
        path: &'a str,
        expected: RemoteMetadata,
        len: u64,
    ) -> BoxFuture<'a, Result<Vec<u8>, ExecError>>;
}

/// [`HostFiles`] over SFTP: `lstat` and an open file.
pub(super) struct SftpFiles<'a>(pub(super) &'a dyn SftpPort);

impl HostFiles for SftpFiles<'_> {
    fn metadata<'a>(
        &'a self,
        path: &'a str,
    ) -> BoxFuture<'a, Result<Option<RemoteMetadata>, ExecError>> {
        Box::pin(async move {
            self.0
                .snapshot_metadata(path)
                .await
                .map_err(|e| unavailable(&e.to_string()))
        })
    }

    fn read_file<'a>(
        &'a self,
        path: &'a str,
        expected: RemoteMetadata,
        len: u64,
    ) -> BoxFuture<'a, Result<Vec<u8>, ExecError>> {
        Box::pin(async move {
            let file = self
                .0
                .open_read(path)
                .await
                .map_err(|_| unavailable("the Herdr socket configuration could not be read"))?;
            let bytes = config_bytes(file.as_ref(), expected, len).await;
            file.close().await;
            bytes
        })
    }
}

async fn socket_path(
    files: &dyn HostFiles,
    env: &SnapshotEnv,
) -> Result<(String, Option<String>), ExecError> {
    let config_path = format!(
        "{}/herdr-core/config.toml",
        env.config_home.trim_end_matches('/')
    );
    let (socket, chord) = config_socket(files, &config_path, env.uid).await?;
    let socket = if let Some(socket) = socket {
        socket
    } else if let Some(runtime) = &env.runtime_dir {
        format!("{}/herdr-core/default.sock", runtime.trim_end_matches('/'))
    } else {
        let runtime = format!("/run/user/{}", env.uid);
        match endpoint_metadata(files, &runtime, env.uid).await? {
            Some(entry) if entry.kind == EntryKind::Dir => {
                format!("{runtime}/herdr-core/default.sock")
            }
            None
            | Some(RemoteMetadata {
                kind: EntryKind::File,
                ..
            }) => {
                format!(
                    "{}/herdr-core/default/default.sock",
                    env.state_home.trim_end_matches('/')
                )
            }
            _ => {
                return Err(unavailable(
                    "the default Herdr runtime directory could not be verified",
                ));
            }
        }
    };
    if !socket.starts_with('/') || socket.len() > 107 || socket.chars().any(char::is_control) {
        return Err(unavailable(
            "the Herdr socket path is not a usable absolute path",
        ));
    }
    Ok((socket, chord))
}

/// Validate each parent before looking at its child. `StreamLocal` opens the
/// socket by pathname, so a parent writable by another account could let
/// that account substitute a socket after the ownership check.
async fn endpoint_metadata(
    files: &dyn HostFiles,
    path: &str,
    uid: u32,
) -> Result<Option<RemoteMetadata>, ExecError> {
    let untrusted = || unavailable("the Herdr path could not be verified");
    let parts = path
        .strip_prefix('/')
        .ok_or_else(untrusted)?
        .split('/')
        .collect::<Vec<_>>();
    if parts.len() > MAX_PATH_DEPTH || parts.iter().any(|part| matches!(*part, "" | "." | "..")) {
        return Err(untrusted());
    }
    let (leaf, parents) = parts.split_last().ok_or_else(untrusted)?;
    let mut walk = vec!["/".to_owned()];
    for part in &parts {
        let parent = walk.last().map_or("", |p| p.trim_end_matches('/'));
        walk.push(format!("{parent}/{part}"));
    }
    files.prefetch(&walk).await.map_err(|_| untrusted())?;
    if !files
        .metadata("/")
        .await
        .map_err(|_| untrusted())?
        .is_some_and(|entry| trusted_directory(&entry, uid))
    {
        return Err(untrusted());
    }
    let mut current = String::new();
    for part in parents {
        current.push('/');
        current.push_str(part);
        match files.metadata(&current).await.map_err(|_| untrusted())? {
            None => return Ok(None),
            Some(entry) if trusted_directory(&entry, uid) => {}
            Some(_) => return Err(untrusted()),
        }
    }
    current.push('/');
    current.push_str(leaf);
    files.metadata(&current).await.map_err(|_| untrusted())
}

fn trusted_directory(entry: &RemoteMetadata, uid: u32) -> bool {
    entry.kind == EntryKind::Dir
        && trusted_owner(entry, uid)
        && entry
            .mode
            .is_some_and(|mode| mode & 0o022 == 0 || mode & 0o1000 != 0)
}

fn trusted_owner(entry: &RemoteMetadata, uid: u32) -> bool {
    entry.owner.is_some_and(|owner| owner == 0 || owner == uid)
}

async fn config_socket(
    files: &dyn HostFiles,
    path: &str,
    uid: u32,
) -> Result<(Option<String>, Option<String>), ExecError> {
    let invalid = || unavailable("the Herdr socket configuration could not be read");
    let Some(entry) = endpoint_metadata(files, path, uid).await? else {
        return Ok((None, None));
    };
    if !trusted_owner(&entry, uid) || entry.mode.is_none_or(|mode| mode & 0o022 != 0) {
        return Err(invalid());
    }
    let len = entry
        .len
        .filter(|len| *len <= MAX_CONFIG && entry.kind == EntryKind::File)
        .ok_or_else(invalid)?;
    let bytes = files.read_file(path, entry, len).await?;
    let text = std::str::from_utf8(&bytes).map_err(|_| invalid())?;
    parse_config(text)
}

fn parse_config(text: &str) -> Result<(Option<String>, Option<String>), ExecError> {
    let invalid = || unavailable("the Herdr socket configuration is invalid");
    let mut config: toml::Table = toml::from_str(text).map_err(|_| invalid())?;
    // Herdr falls back to its default socket if any known setting cannot be deserialized.
    for (key, value) in &config {
        let valid = match key.as_str() {
            "shell" => value
                .as_array()
                .is_some_and(|args| args.iter().all(toml::Value::is_str)),
            "socket" | "detach_key" | "headless" => value.is_str(),
            "notes" | "restore_screen" => value.is_bool(),
            "wait_timeout" | "history_mb" | "machine_timeout" => {
                value.clone().try_into::<f64>().is_ok()
            }
            "notes_quiet" | "draft_wait" => value.clone().try_into::<f64>().is_ok_and(|seconds| {
                seconds.is_finite() && Duration::try_from_secs_f64(seconds.max(0.0)).is_ok()
            }),
            _ => true,
        };
        if !valid {
            return Err(invalid());
        }
    }
    let mut setting = |name| match config.remove(name) {
        Some(toml::Value::String(s)) => Some(s),
        _ => None,
    };
    Ok((setting("socket"), setting("detach_key")))
}

async fn config_bytes(
    file: &dyn RemoteRead,
    expected: RemoteMetadata,
    len: u64,
) -> Result<Vec<u8>, ExecError> {
    let invalid = || unavailable("the Herdr socket configuration changed while being read");
    let actual = file.snapshot_metadata().await.map_err(|_| invalid())?;
    if actual != expected || file.chunk() == 0 {
        return Err(invalid());
    }
    let mut bytes = Vec::new();
    while (bytes.len() as u64) < len {
        let offset = bytes.len() as u64;
        let count = u32::try_from(len - offset)
            .unwrap_or(u32::MAX)
            .min(file.chunk());
        let part = file.read(offset, count).await.map_err(|_| invalid())?;
        if part.len() != count as usize {
            return Err(invalid());
        }
        bytes.extend_from_slice(&part);
    }
    if file.snapshot_metadata().await.map_err(|_| invalid())? != actual {
        return Err(invalid());
    }
    Ok(bytes)
}

fn owned_socket(entry: &RemoteMetadata, uid: u32) -> bool {
    entry.kind == EntryKind::Other
        && entry.owner == Some(uid)
        && entry.mode.is_some_and(|mode| mode & 0o170_000 == 0o140_000)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply<T> {
    jsonrpc: String,
    id: u32,
    result: T,
}

async fn rpc<T: DeserializeOwned>(
    stream: &mut TerminalStream,
    id: u32,
    request: &str,
    limit: usize,
) -> Result<T, ExecError> {
    let closed = || unavailable(CLOSED);
    stream
        .input
        .send(TerminalInput::Data(request.as_bytes().to_vec()))
        .await
        .map_err(|_| closed())?;
    let mut reply = Vec::new();
    while let Some(TerminalEvent::Output(chunk)) = stream.events.recv().await {
        if chunk.len() > limit - reply.len() {
            return Err(unavailable("the Herdr reply exceeded its output limit"));
        }
        if let Some(end) = chunk.iter().position(|byte| *byte == b'\n') {
            if end + 1 != chunk.len() {
                return Err(unavailable(
                    "the Herdr socket sent an unexpected extra message",
                ));
            }
            reply.extend_from_slice(&chunk[..end]);
            let invalid = || unavailable("the Herdr socket sent an invalid reply");
            let reply: Reply<T> = serde_json::from_slice(&reply).map_err(|_| invalid())?;
            return if reply.jsonrpc == "2.0" && reply.id == id {
                Ok(reply.result)
            } else {
                Err(invalid())
            };
        }
        reply.extend(chunk);
    }
    Err(closed())
}

/// What `hello` answers. Only the generation and the version are decoded
/// from every core; the rest is kept undecoded and read as generation 1 only
/// once both are in range, so a core of another generation, whose other
/// fields may be shaped otherwise, still says what it runs (ADR 0044).
#[derive(Deserialize)]
struct Hello {
    generation: u32,
    version: String,
    #[serde(flatten)]
    rest: serde_json::Map<String, serde_json::Value>,
}

/// The generation 1 fields of `hello`, read only from a supported core.
#[derive(Deserialize)]
struct Generation1 {
    #[serde(default)]
    framed: bool,
    core: Option<Core>,
}

#[derive(Deserialize)]
struct Core {
    id: String,
}

/// Characters of a core's version that are kept, as the inventory stores it.
const MAX_VERSION_CHARS: usize = 32;

impl Hello {
    /// Protocol generation 1 and version 0.1.22 or later (ADR 0044). A core
    /// outside it reads Needs update with its version.
    fn supported(&self) -> bool {
        self.generation == 1 && supported_version(&self.version)
    }

    /// The version as it may be shown and kept: no control or hidden
    /// character, at most 32 characters.
    fn shown_version(&self) -> String {
        let shown = tauminus_domain::shown_text(&self.version, MAX_VERSION_CHARS);
        let shown = shown.trim();
        if shown.is_empty() {
            "unknown".to_owned()
        } else {
            shown.to_owned()
        }
    }

    fn instance(&self) -> Result<RuntimeInstance, ExecError> {
        let unsupported = || unavailable("the Herdr core needs a supported protocol and version");
        if !self.supported() {
            return Err(unsupported());
        }
        let fields: Generation1 =
            serde_json::from_value(serde_json::Value::Object(self.rest.clone()))
                .map_err(|_| unavailable("the Herdr socket sent an invalid reply"))?;
        if fields.framed {
            return Err(unsupported());
        }
        let core = fields
            .core
            .ok_or_else(|| unavailable("the Herdr core identity could not be verified"))?;
        RuntimeInstance::herdr(&core.id)
            .map_err(|_| unavailable("the Herdr core identity could not be verified"))
    }
}

pub(super) fn supported_version(version: &str) -> bool {
    let mut parts = version.split('.');
    let number = |part: &str| {
        if part.len() > 1 && part.starts_with('0')
            || !part.bytes().all(|byte| byte.is_ascii_digit())
        {
            None
        } else {
            part.parse::<u32>().ok()
        }
    };
    matches!(
        (parts.next().and_then(number), parts.next().and_then(number), parts.next().and_then(number), parts.next()),
        (Some(major), Some(minor), Some(patch), None) if (major, minor, patch) >= (0, 1, 22)
    )
}

#[derive(Deserialize)]
struct Listing {
    terminals: Vec<Terminal>,
}

/// One entry of `terminal.list`. The address is the session's identity and
/// must be valid; the rest is metadata, read apart so an entry whose
/// metadata cannot be read is still listed (spec 6.4-R5).
#[derive(Deserialize)]
struct Terminal {
    address: String,
    #[serde(flatten)]
    metadata: serde_json::Map<String, serde_json::Value>,
}

#[derive(Deserialize)]
struct TerminalMetadata {
    created_ms: u64,
    name: Option<String>,
    cwd: String,
    foreground: Option<serde_json::Value>,
    labels: BTreeMap<String, String>,
    state: String,
}

impl Terminal {
    /// The entry's metadata, or `None` when it does not have the shape of
    /// one. O(size of the entry).
    fn metadata(self) -> Option<TerminalMetadata> {
        serde_json::from_value(serde_json::Value::Object(self.metadata)).ok()
    }
}

impl Listing {
    fn sessions(
        self,
        host: &HostId,
        instance: &RuntimeInstance,
    ) -> Result<Vec<HerdrSession>, ExecError> {
        if self.terminals.len() > MAX_SESSIONS {
            return Err(unavailable("the Herdr listing contained too many sessions"));
        }
        let invalid = || unavailable("the Herdr session identities could not be verified");
        let mut seen = HashSet::new();
        let mut sessions = Vec::new();
        for terminal in self.terminals {
            // A core can relay other machines' terminals. Their IDs belong to their own cores.
            if let Some((machine, address)) = terminal.address.split_once('/') {
                if machine.is_empty() || !terminal_id(address) {
                    return Err(invalid());
                }
                continue;
            }
            if !terminal_id(&terminal.address) {
                return Err(invalid());
            }
            let id = RuntimeId::parse(&terminal.address).map_err(|_| invalid())?;
            if !seen.insert(id.clone()) {
                return Err(invalid());
            }
            let key = SessionKey::new(HostRef::Saved(host.clone()), instance.clone(), id);
            sessions.push(match terminal.metadata() {
                // `all: false` lists live terminals only: another state is not
                // a listing this adapter knows how to read.
                Some(metadata) if metadata.state != "live" => return Err(invalid()),
                Some(metadata) => HerdrSession {
                    key,
                    created_ms: Some(metadata.created_ms),
                    name: metadata.name,
                    cwd: Some(metadata.cwd),
                    current_dir: metadata
                        .foreground
                        .as_ref()
                        .and_then(|f| f.get("cwd"))
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned),
                    labels: metadata.labels,
                    metadata_unavailable: false,
                },
                None => HerdrSession {
                    key,
                    created_ms: None,
                    name: None,
                    cwd: None,
                    current_dir: None,
                    labels: BTreeMap::new(),
                    metadata_unavailable: true,
                },
            });
        }
        Ok(sessions)
    }
}

fn terminal_id(address: &str) -> bool {
    super::herdr_cli::terminal_id(address)
}

fn unavailable(reason: &str) -> ExecError {
    ExecError::Unreachable(reason.into())
}

#[cfg(test)]
mod tests;
