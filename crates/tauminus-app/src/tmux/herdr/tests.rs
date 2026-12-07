// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Attach and Start core against a model of the host's Herdr core that
//! answers the exact commands the app sends and counts every core it starts
//! (ADR 0044, "Start safety", the tests it names).

use std::sync::Mutex as StdMutex;

use tauminus_domain::{EnvVar, RuntimeId, RuntimeInstance, SessionOptions};

use super::super::tests::Sink;
use super::*;
use crate::fakes::{login, prompter};
use crate::host_access::{LoginSource, SshHosts};
use crate::ports::{
    BoxFuture, ControlChannel, Credentials, Download, EntryKind, ForwardHandle, HostCopy,
    RemoteEntry, RemoteMetadata, RemoteRead, RemoteWrite, ScriptOutcome, SftpError, SftpPort,
    SshConnector, TransferJob, TransferProgress, TunnelError, Upload,
};
use crate::{Connections, LiveKey, SessionConfig};

/// The host's Herdr core, as far as `hc` shows it.
#[derive(Debug, Clone)]
struct Core {
    running: bool,
    id: String,
    version: String,
    /// When the running core started, on the model's clock.
    started_ms: u64,
    /// Address and creation time of each terminal, and whether it is live.
    terminals: Vec<(u32, u64, bool)>,
    /// Cores the Herdr commands started.
    starts: u32,
    /// The running core's process: each start takes the next.
    pid: u32,
}

impl Core {
    fn now() -> u64 {
        u64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )
        .unwrap()
    }

    fn live() -> Self {
        Self {
            running: true,
            id: "core-1".into(),
            version: "0.1.22".into(),
            // Up for a minute already.
            started_ms: Self::now() - 60_000,
            terminals: vec![(1, 1_700_000_000_123, true), (2, 1_700_000_000_456, false)],
            starts: 0,
            pid: 7,
        }
    }

    /// Every `hc` command but `server stop` starts a stopped core, which
    /// resumes kept terminals as fresh shells: new creation times.
    fn ensure(&mut self) {
        if !self.running {
            self.running = true;
            self.started_ms = Self::now();
            self.starts += 1;
            self.pid += 1;
            for terminal in &mut self.terminals {
                terminal.1 += 1;
            }
        }
    }

    fn status(&self) -> String {
        format!(
            r#"{{"core":{{"id":"{}","name":"db"}},"version":"{}","pid":{},"uptime_ms":{},"holders":[],"live":1,"finished":0}}"#,
            self.id,
            self.version,
            self.pid,
            Self::now() - self.started_ms
        )
    }

    /// What `hc get tN` prints: the whole record, or a `not_found` error.
    fn get(&self, address: &str) -> (u8, String) {
        let n: u32 = address[1..].parse().unwrap();
        match self.terminals.iter().find(|t| t.0 == n) {
            Some((_, created, live)) => (
                0,
                format!(
                    r#"{{"address":"t{n}","name":"term{n}","labels":{{"herdr.space":"s1"}},"argv":["bash"],"cwd":"/srv","state":"{}","created_ms":{created},"screen":"$ ","cols":80,"rows":24}}"#,
                    if *live { "live" } else { "finished" }
                ),
            ),
            None => (
                1,
                format!(
                    r#"{{"error":{{"kind":"not_found","message":"no terminal {address}","hint":""}}}}"#
                ),
            ),
        }
    }
}

type Hook = Box<dyn FnOnce(&mut Core) + Send>;

/// Where herdr-core listens for the login: `XDG_RUNTIME_DIR` is set.
const SOCKET: &str = "/run/user/1000/herdr-core/default.sock";
/// The command's word that pins it there.
const PINNED: &str = "HC_SOCKET=/run/user/1000/herdr-core/default.sock";

/// What SFTP finds at [`SOCKET`].
#[derive(Debug, Clone, Copy)]
enum Leaf {
    /// The core's socket while it runs, and nothing while it is stopped.
    Core,
    /// A symlink, which could be retargeted after it was checked.
    Link,
    /// Another account's socket.
    Foreign,
}

struct HostState {
    core: Core,
    /// Runs once, right after the Rescan answered.
    after_rescan: Option<Hook>,
    /// Runs once, right after the gate read the core.
    after_gate: Option<Hook>,
    /// Commands the app sent: the action word or `attach tN`.
    seen: Vec<String>,
    /// Every command the app sent, whole: exec and PTY.
    commands: Vec<String>,
    leaf: Leaf,
    /// What is at the socket once the Rescan answered, when it changes.
    leaf_after_rescan: Option<Leaf>,
    /// The names of the saved variables each attach's PTY was given.
    pty_env: Vec<Vec<String>>,
    installed: bool,
    /// Whether the SSH server runs its SFTP subsystem.
    sftp: bool,
    /// What a new observer of a terminal is painted, by the core.
    paint: Vec<u8>,
}

#[derive(Clone)]
struct Host(Arc<StdMutex<HostState>>);

impl Host {
    fn state(&self) -> std::sync::MutexGuard<'_, HostState> {
        lock(&self.0)
    }

    /// The framed answer of the fixed script for `words`: the action, and a
    /// Rescan's terminal.
    fn answer(&self, words: &[String]) -> String {
        let mut state = self.state();
        let action = words[0].as_str();
        state.seen.push(action.to_owned());
        if !state.installed {
            return "#absent\n".into();
        }
        let block = |status: u8, body: &str| format!("#out {status} {}\n{body}\n", body.len());
        let mut out = "#client herdr-core\n".to_owned();
        state.core.ensure();
        out.push_str(&block(0, &state.core.status()));
        if action == "rescan" {
            let (status, body) = state.core.get(&words[1]);
            out.push_str(&block(status, &body));
            if let Some(hook) = state.after_rescan.take() {
                hook(&mut state.core);
            }
            if let Some(leaf) = state.leaf_after_rescan.take() {
                state.leaf = leaf;
            }
        }
        out
    }
}

impl Host {
    /// What `hc connect` prints for the screen script's request: the hello
    /// reply, then the observer attach's reply and the paint, framed. Reads
    /// the request back from the command's octal format, as `printf` would.
    fn screen(&self, command: &str) -> Vec<u8> {
        let words = shell_words(command);
        let at = words
            .iter()
            .position(|w| {
                w.starts_with('\\')
                    && w.split('\\')
                        .skip(1)
                        .all(|e| e.len() == 3 && e.bytes().all(|b| (b'0'..=b'7').contains(&b)))
            })
            .unwrap_or_else(|| panic!("the request: {command}"));
        let request: Vec<u8> = words[at]
            .split('\\')
            .skip(1)
            .map(|octal| u8::from_str_radix(octal, 8).unwrap())
            .collect();
        let wait = &words[at + 1];
        self.state().seen.push(format!("screen {wait}"));
        let mut out = b"#client herdr-core\n".to_vec();
        out.extend(self.viewer_reply(&request, true));
        out
    }

    fn hello(state: &HostState) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend(
            format!(
                r#"{{"jsonrpc":"2.0","id":0,"result":{{"generation":1,"version":"{}","core":{{"id":"{}","name":"db"}},"framed":true,"methods":[],"features":[]}}}}"#,
                state.core.version, state.core.id
            )
            .bytes(),
        );
        out.push(b'\n');
        out
    }

    fn viewer_reply(&self, request: &[u8], observe: bool) -> Vec<u8> {
        let state = self.state();
        let line = request.iter().position(|&b| b == b'\n').unwrap();
        let hello: serde_json::Value = serde_json::from_slice(&request[..line]).unwrap();
        assert_eq!(hello["params"]["framed"], true);
        let attach: serde_json::Value = serde_json::from_slice(&request[line + 1 + 9..]).unwrap();
        assert_eq!(
            attach["params"]["observe"], observe,
            "the requested viewer type"
        );
        let mut out = Vec::new();
        out.extend(Self::hello(&state));
        let address = attach["params"]["terminal"].as_str().unwrap();
        let (status, record) = state.core.get(address);
        let reply = if status == 0 {
            format!(
                r#"{{"jsonrpc":"2.0","id":1,"result":{{"channel":3,"resize_notifications":false,"automatic_input":true,"terminal":{record}}}}}"#
            )
        } else {
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"not_found","data":{"kind":"not_found"}}}"#.to_owned()
        };
        let frame = |channel: u32, payload: &[u8]| {
            let mut f = channel.to_le_bytes().to_vec();
            f.push(0);
            f.extend(u32::try_from(payload.len()).unwrap().to_le_bytes());
            f.extend(payload);
            f
        };
        out.extend(frame(0, reply.as_bytes()));
        out.extend(frame(3, &state.paint));
        out
    }
}

/// The words of a command the app built, as `sh` reads them: single quotes,
/// double quotes and backslashes outside them.
fn shell_words(command: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut chars = command.chars();
    let mut started = false;
    while let Some(c) = chars.next() {
        match c {
            ' ' => {
                if started {
                    words.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            '\'' => {
                started = true;
                word.extend(chars.by_ref().take_while(|&c| c != '\''));
            }
            '"' => {
                started = true;
                word.extend(chars.by_ref().take_while(|&c| c != '"'));
            }
            '\\' => {
                started = true;
                word.extend(chars.next());
            }
            c => {
                started = true;
                word.push(c);
            }
        }
    }
    if started {
        words.push(word);
    }
    words
}

/// The last word of a command the app built, unquoted: the terminal address
/// of an attach.
fn last_word(command: &str) -> String {
    command
        .rsplit(' ')
        .next()
        .unwrap()
        .trim_matches('\'')
        .to_owned()
}

/// The script's arguments in a command the app built, unquoted: the action
/// word and what follows it.
fn script_words(command: &str) -> Vec<String> {
    let words: Vec<String> = command
        .split(' ')
        .map(|w| w.trim_matches('\'').to_owned())
        .collect();
    let at = words
        .iter()
        .rposition(|w| ["rescan", "status", "start"].contains(&w.as_str()))
        .expect("an action word");
    words[at..].to_vec()
}

struct ExecChannel(Host, StdMutex<Option<String>>);

impl ControlChannel for ExecChannel {
    fn exec(&self, command: String) -> BoxFuture<'_, Result<(), ConnectError>> {
        *lock(&self.1) = Some(command);
        // The command takes a moment, so a core it starts is younger than it.
        Box::pin(async {
            tokio::time::sleep(Duration::from_millis(5)).await;
            Ok(())
        })
    }

    fn stream(self: Box<Self>) -> TerminalStream {
        let command = lock(&self.1).take().unwrap_or_default();
        self.0.state().commands.push(command.clone());
        // The login's paths, which the socket is resolved from; else the
        // fixed Herdr script.
        let text = if command.contains("id -ru") {
            "/home/u\0/run/user/1000\0\0\x001000\n".to_owned()
        } else if command.contains(" connect ") {
            // The screen script: bytes, framed.
            let bytes = self.0.screen(&command);
            return exec_stream(bytes);
        } else if command.contains("ls -ldn") {
            // What `ls -ldn` shows of each path the listing names.
            listed_paths(&command)
                .iter()
                .map(|path| ls_line(self.0.entry(path), path) + "\n")
                .collect()
        } else {
            self.0.answer(&script_words(&command))
        };
        exec_stream(text.into_bytes())
    }

    fn close(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async {})
    }
}

/// An exec channel that prints `bytes` and exits 0.
fn exec_stream(bytes: Vec<u8>) -> TerminalStream {
    let (to_app, events) = mpsc::channel(8);
    let (input, _inputs) = mpsc::channel(1);
    to_app.try_send(TerminalEvent::Output(bytes)).unwrap();
    to_app
        .try_send(TerminalEvent::Exited { code: Some(0) })
        .unwrap();
    TerminalStream {
        input,
        events,
        terminator: Box::new(attach::NoTerminator),
    }
}

pub(super) struct Utf8;

impl crate::ports::TerminalCodec for Utf8 {
    fn decode(&mut self, bytes: &[u8], _last: bool) -> Vec<u8> {
        bytes.to_vec()
    }
    fn encode(&self, text: &str) -> Vec<u8> {
        text.as_bytes().to_vec()
    }
}

impl SshConnection for Host {
    fn terminal_codec(
        &self,
        encoding: Encoding,
    ) -> Result<Box<dyn crate::ports::TerminalCodec>, ConnectError> {
        assert_eq!(encoding, Encoding::Utf8);
        Ok(Box::new(Utf8))
    }

    fn open_shell<'a>(
        &'a self,
        _size: TerminalSize,
        options: &'a SessionOptions,
    ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>> {
        let address = last_word(options.command.as_deref().expect("an attach command"));
        Box::pin(async move {
            // Step 2 takes a moment, so the check comes measurably after the Rescan.
            tokio::time::sleep(Duration::from_millis(10)).await;
            let (to_app, events) = mpsc::channel(64);
            let (input, mut inputs) = mpsc::channel(8);
            // The gate: `server status` in the PTY's environment, which may
            // select another core, and which starts a stopped one.
            let gate = {
                let mut state = self.state();
                state
                    .commands
                    .push(options.command.clone().unwrap_or_default());
                state
                    .pty_env
                    .push(options.env.iter().map(|v| v.name().to_owned()).collect());
                let state = &mut *state;
                let core = &mut state.core;
                core.ensure();
                let body = core.status();
                if let Some(hook) = state.after_gate.take() {
                    hook(&mut state.core);
                }
                format!("\n#gate 0 {}\n{body}\n", body.len())
            };
            // What a login prints comes first, here with no newline.
            to_app
                .try_send(TerminalEvent::Output(b"Last login: today".to_vec()))
                .unwrap();
            to_app
                .try_send(TerminalEvent::Output(gate.into_bytes()))
                .unwrap();
            let host = self.clone();
            tokio::spawn(async move {
                // Only the one line runs the client; anything else ends it.
                let go = inputs.recv().await;
                if !matches!(&go, Some(TerminalInput::Data(line)) if line == GATE_GO) {
                    let _ = to_app.send(TerminalEvent::Exited { code: Some(3) }).await;
                    return;
                }
                {
                    let mut state = host.state();
                    state.seen.push(format!("attach {address}"));
                    state.core.ensure();
                }
                let Some(TerminalInput::Data(mut request)) = inputs.recv().await else {
                    return;
                };
                let hello = Host::hello(&host.state());
                if to_app
                    .send(TerminalEvent::Output(hello.clone()))
                    .await
                    .is_err()
                {
                    return;
                }
                let Some(TerminalInput::Data(attach)) = inputs.recv().await else {
                    return;
                };
                request.extend(attach);
                let reply = host.viewer_reply(&request, false);
                let reply = &reply[hello.len()..];
                let split = reply.len() / 2;
                for bytes in [&reply[..split], &reply[split..]] {
                    if to_app
                        .send(TerminalEvent::Output(bytes.to_vec()))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
                while inputs.recv().await.is_some() {}
            });
            Ok(TerminalStream {
                input,
                events,
                terminator: Box::new(attach::NoTerminator),
            })
        })
    }

    fn open_control<'a>(
        &'a self,
        _command: &'a str,
    ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>> {
        Box::pin(async { Err(ConnectError::Cancelled) })
    }

    fn open_session(&self) -> BoxFuture<'_, Result<Box<dyn ControlChannel>, ConnectError>> {
        let host = self.clone();
        Box::pin(async move {
            Ok(Box::new(ExecChannel(host, StdMutex::new(None))) as Box<dyn ControlChannel>)
        })
    }

    fn start_forward<'a>(
        &'a self,
        _forward: &'a tauminus_domain::Forward,
    ) -> BoxFuture<'a, Result<ForwardHandle, TunnelError>> {
        Box::pin(async { Err(TunnelError::Closed) })
    }

    fn open_sftp(&self) -> BoxFuture<'_, Result<Arc<dyn SftpPort>, ConnectError>> {
        let files = Files(self.clone());
        let sftp = self.state().sftp;
        Box::pin(async move {
            if !sftp {
                return Err(ConnectError::Protocol("subsystem request failed".into()));
            }
            Ok(Arc::new(files) as Arc<dyn SftpPort>)
        })
    }

    fn is_open(&self) -> bool {
        true
    }

    fn closed(&self) -> BoxFuture<'_, ()> {
        Box::pin(std::future::pending())
    }
}

impl Host {
    /// What SFTP's `lstat` finds at `path`: the runtime folders, private to
    /// the user or root, and the socket.
    fn entry(&self, path: &str) -> Option<RemoteMetadata> {
        let entry = |kind, mode, owner| RemoteMetadata {
            kind,
            mode: Some(mode),
            owner: Some(owner),
            len: None,
            mtime: None,
        };
        match path {
            "/" | "/run" | "/run/user" => Some(entry(EntryKind::Dir, 0o40_755, 0)),
            "/run/user/1000" | "/run/user/1000/herdr-core" => {
                Some(entry(EntryKind::Dir, 0o40_700, 1000))
            }
            SOCKET => {
                let state = self.state();
                match state.leaf {
                    Leaf::Core => state
                        .core
                        .running
                        .then(|| entry(EntryKind::Other, 0o140_600, 1000)),
                    Leaf::Link => Some(entry(EntryKind::Link, 0o120_777, 1000)),
                    Leaf::Foreign => Some(entry(EntryKind::Other, 0o140_600, 1001)),
                }
            }
            _ => None,
        }
    }
}

/// The paths a listing over exec names: its last words.
fn listed_paths(command: &str) -> Vec<String> {
    let mut paths: Vec<String> = command
        .rsplit(' ')
        .map(|w| w.trim_matches('\'').to_owned())
        .take_while(|w| w.starts_with('/'))
        .collect();
    paths.reverse();
    paths
}

/// The first line `ls -ldn` prints for `entry`, or `-` for nothing there.
fn ls_line(entry: Option<RemoteMetadata>, path: &str) -> String {
    let Some(entry) = entry else {
        return "-".into();
    };
    let mode = match (entry.kind, entry.mode) {
        (EntryKind::Dir, Some(0o40_755)) => "drwxr-xr-x",
        (EntryKind::Dir, Some(0o40_700)) => "drwx------",
        (EntryKind::Other, Some(0o140_600)) => "srw-------",
        (EntryKind::Link, _) => "lrwxrwxrwx",
        other => panic!("no listing for {other:?}"),
    };
    let owner = entry.owner.unwrap();
    let target = if entry.kind == EntryKind::Link {
        " -> /tmp/elsewhere.sock"
    } else {
        ""
    };
    format!("{mode} 2 {owner} {owner} 0 Dec  6 04:57 {path}{target}")
}

/// The host's files as SFTP shows them: the runtime folders, private to
/// the user or root, and the socket.
struct Files(Host);

impl SftpPort for Files {
    fn snapshot_metadata<'a>(
        &'a self,
        path: &'a str,
    ) -> BoxFuture<'a, Result<Option<RemoteMetadata>, SftpError>> {
        let found = self.0.entry(path);
        Box::pin(async move { Ok(found) })
    }

    fn canonicalize<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<String, SftpError>> {
        assert_eq!(path, ".");
        Box::pin(async { Ok("/home/u".to_owned()) })
    }

    fn list<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<Vec<RemoteEntry>, SftpError>> {
        unreachable!()
    }
    fn stat<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<RemoteEntry, SftpError>> {
        unreachable!()
    }
    fn mkdir<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<(), SftpError>> {
        unreachable!()
    }
    fn remove_file<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<(), SftpError>> {
        unreachable!()
    }
    fn remove_dir<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<(), SftpError>> {
        unreachable!()
    }
    fn rename<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFuture<'a, Result<(), SftpError>> {
        unreachable!()
    }
    fn chmod<'a>(&'a self, _: &'a str, _: u32) -> BoxFuture<'a, Result<(), SftpError>> {
        unreachable!()
    }
    fn download<'a>(
        &'a self,
        _: &'a Download,
        _: tokio::sync::watch::Sender<TransferProgress>,
        _: tokio::sync::watch::Receiver<()>,
    ) -> BoxFuture<'a, Result<u64, SftpError>> {
        unreachable!()
    }
    fn upload<'a>(
        &'a self,
        _: &'a Upload,
        _: tokio::sync::watch::Sender<TransferProgress>,
        _: tokio::sync::watch::Receiver<()>,
    ) -> BoxFuture<'a, Result<u64, SftpError>> {
        unreachable!()
    }
    fn resume_plan<'a>(
        &'a self,
        _: &'a TransferJob,
    ) -> BoxFuture<'a, Result<tauminus_domain::Start, SftpError>> {
        unreachable!()
    }
    fn open_read<'a>(
        &'a self,
        _: &'a str,
    ) -> BoxFuture<'a, Result<Arc<dyn RemoteRead>, SftpError>> {
        unreachable!()
    }
    fn open_write<'a>(
        &'a self,
        _: &'a HostCopy,
        _: &'a RemoteEntry,
    ) -> BoxFuture<'a, Result<Arc<dyn RemoteWrite>, SftpError>> {
        unreachable!()
    }
    fn discard<'a>(&'a self, _: &'a TransferJob) -> BoxFuture<'a, Result<(), SftpError>> {
        unreachable!()
    }
}

struct Connector(Host);

impl SshConnector for Connector {
    fn connection<'a>(
        &'a self,
        _target: &'a tauminus_domain::SshTarget,
        _prompter: Arc<dyn Prompter>,
        _credentials: Arc<Credentials>,
        _forward_agent: bool,
    ) -> BoxFuture<'a, Result<Arc<dyn SshConnection>, ConnectError>> {
        let host = self.0.clone();
        Box::pin(async move { Ok(Arc::new(host) as Arc<dyn SshConnection>) })
    }

    fn connect_with<'a>(
        &'a self,
        _target: &'a tauminus_domain::SshTarget,
        _size: TerminalSize,
        _prompter: Arc<dyn Prompter>,
        _credentials: Arc<Credentials>,
    ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>> {
        Box::pin(async { Err(ConnectError::Cancelled) })
    }

    fn run_script<'a>(
        &'a self,
        _target: &'a tauminus_domain::SshTarget,
        _prompter: Arc<dyn Prompter>,
        _credentials: Arc<Credentials>,
        _script: &'a str,
    ) -> BoxFuture<'a, Result<ScriptOutcome, ConnectError>> {
        Box::pin(async { Err(ConnectError::Cancelled) })
    }
}

struct NoLogins;

impl LoginSource for NoLogins {
    fn login<'a>(&'a self, _: &'a tauminus_domain::HostId) -> BoxFuture<'a, Result<Login, String>> {
        Box::pin(async { Err("no background login".into()) })
    }

    fn live_key<'a>(
        &'a self,
        _: &'a tauminus_domain::HostId,
    ) -> BoxFuture<'a, Result<LiveKey, String>> {
        Box::pin(async { Err("no background login".into()) })
    }
}

struct Rig {
    host: Host,
    sessions: Arc<SessionManager>,
    tmuxes: TmuxSessions,
    connections: Arc<Connections>,
    access: SshHosts,
    login: Login,
}

fn rig(core: Core) -> Rig {
    let host = Host(Arc::new(StdMutex::new(HostState {
        core,
        after_rescan: None,
        after_gate: None,
        sftp: true,
        seen: Vec::new(),
        commands: Vec::new(),
        leaf: Leaf::Core,
        leaf_after_rescan: None,
        pty_env: Vec::new(),
        installed: true,
        paint: b"\x18\x1b[H\x1b[2J$ screen\x1b[?9001l".to_vec(),
    })));
    // The host has a saved variable that would point Herdr at another core.
    let mut login = login("db", "db.example");
    login.target.session.env = vec![EnvVar::parse("XDG_CONFIG_HOME", "/srv/other").unwrap()];
    let sessions = Arc::new(SessionManager::new(SessionConfig::default()));
    let connections = Arc::new(Connections::new(Arc::new(Connector(host.clone()))));
    Rig {
        access: SshHosts::new(Arc::new(NoLogins), Arc::clone(&connections)),
        tmuxes: TmuxSessions::new(Arc::clone(&sessions)),
        sessions,
        connections,
        login,
        host,
    }
}

impl Rig {
    fn key(&self, core: &str, address: &str) -> SessionKey {
        SessionKey::new(
            HostRef::Saved(self.login.host.clone()),
            RuntimeInstance::herdr(core).unwrap(),
            RuntimeId::parse(address).unwrap(),
        )
    }

    async fn attach(&self, key: &SessionKey, witness: Option<u64>) -> Result<Attached, HerdrError> {
        self.attach_into(key, witness, Sink::default()).await
    }

    async fn attach_into(
        &self,
        key: &SessionKey,
        witness: Option<u64>,
        sink: Sink,
    ) -> Result<Attached, HerdrError> {
        let dial = self
            .connections
            .reserve_dial(&self.login.host)
            .await
            .unwrap();
        self.tmuxes
            .attach_herdr(
                dial,
                &self.login,
                AttachRequest {
                    key: key.clone(),
                    witness,
                    size: TerminalSize::new(100, 30).unwrap(),
                    agent: false,
                },
                prompter(),
                sink,
                &self.access,
            )
            .await
    }

    async fn start(&self) -> Result<(), HerdrError> {
        let dial = self
            .connections
            .reserve_dial(&self.login.host)
            .await
            .unwrap();
        self.tmuxes
            .start_herdr(dial, &self.login, prompter(), &self.access)
            .await
    }

    fn seen(&self) -> Vec<String> {
        self.host.state().seen.clone()
    }

    fn starts(&self) -> u32 {
        self.host.state().core.starts
    }
}

#[tokio::test]
async fn a_verified_terminal_attaches_after_the_three_steps_and_shows_its_screen() {
    let rig = rig(Core::live());
    let key = rig.key("core-1", "t1");
    let sink = Sink::default();
    let attached = rig
        .attach_into(&key, Some(1_700_000_000_123), sink.clone())
        .await
        .unwrap();
    assert_eq!(attached.key, key);
    assert_eq!(attached.witness, 1_700_000_000_123);
    assert!(matches!(attached.how, AttachedHow::Pty(_)));
    // The tab's names come from the record the check verified.
    assert_eq!(
        attached.origin,
        Some(HerdrOrigin {
            session: "term1".into(),
            space: Some("s1".into()),
        })
    );
    assert_eq!(rig.seen(), ["rescan", "attach t1", "status"]);
    // The PTY selects its core as the checks did: no saved variables.
    assert_eq!(rig.host.state().pty_env, [Vec::<String>::new()]);
    // The socket was resolved before the Rescan and verified again after
    // it, and every Herdr command is pinned to it.
    let commands = rig.host.state().commands.clone();
    let (probes, herdr): (Vec<_>, Vec<_>) = commands.iter().partition(|c| c.contains("id -ru"));
    assert_eq!(probes.len(), 2, "{commands:?}");
    assert_eq!(herdr.len(), 3, "{commands:?}");
    assert!(herdr.iter().all(|c| c.contains(PINNED)), "{commands:?}");
    // What the client drew from its proof on reaches the view; its
    // questions to the display before it do not.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(sink.bytes(), b"\x18\x1b[H\x1b[2J$ screen");
    assert_eq!(sink.drawn(), vec![sink.bytes().len()]);
    assert!(rig.tmuxes.is_open(&key));
    // A second attach of the open key is refused before anything runs.
    assert!(matches!(
        rig.attach(&key, Some(1_700_000_000_123)).await,
        Err(HerdrError::AlreadyOpen)
    ));
    assert_eq!(rig.seen().len(), 3);
    assert_eq!(rig.starts(), 0);
}

/// The screen a view compares its own with: a new observer's paint, read
/// on the pinned socket, bound to the attach's core and terminal, waiting
/// longer on each read. A partial paint is no screen.
#[tokio::test]
async fn an_attached_terminal_s_screen_is_read_as_its_core_paints_a_new_observer() {
    let rig = rig(Core::live());
    let key = rig.key("core-1", "t1");
    let attached = rig.attach(&key, Some(1_700_000_000_123)).await.unwrap();
    assert!(attached.first_screen_mark);
    assert_eq!(attached.proof, ScreenProof::None);
    let AttachedHow::Pty(session) = attached.how else {
        panic!("a PTY");
    };
    let connection: Arc<dyn SshConnection> = Arc::new(rig.host.clone());
    let read = || {
        rig.tmuxes
            .read_herdr_screen(&connection, &rig.login, session, &rig.access)
    };
    let screen = read().await.unwrap();
    assert_eq!((screen.cols, screen.rows), (80, 24));
    assert_eq!(screen.paint, b"\x18\x1b[H\x1b[2J$ screen\x1b[?9001l");
    let last = rig.host.state().commands.last().cloned().unwrap();
    assert!(last.contains(PINNED), "{last}");
    // A paint cut before its end is no screen, and the next read waits longer.
    rig.host.state().paint = b"\x18\x1b[H\x1b[2J$ scr".to_vec();
    assert!(matches!(read().await, Err(HerdrError::CheckFailed(_))));
    for _ in 0..2 {
        let _ = read().await;
    }
    let waits: Vec<String> = rig
        .seen()
        .into_iter()
        .filter(|s| s.starts_with("screen"))
        .collect();
    assert_eq!(waits, ["screen 1", "screen 2", "screen 4", "screen 4"]);
    // A reset core, or a terminal made again at the address, is a change.
    rig.host.state().paint = b"\x18$\x1b[?9001h".to_vec();
    rig.host.state().core.terminals[0].1 += 1;
    assert!(matches!(
        read().await,
        Err(HerdrError::Changed(HerdrChange::WitnessChanged))
    ));
    rig.host.state().core.id = "core-2".into();
    assert!(matches!(
        read().await,
        Err(HerdrError::Changed(HerdrChange::Reset))
    ));
    // Another host's login reads nothing, and neither does a closed session.
    let other = login("web", "web.example");
    assert!(matches!(
        rig.tmuxes
            .read_herdr_screen(&connection, &other, session, &rig.access)
            .await,
        Err(HerdrError::WrongHost)
    ));
    rig.sessions.close(session).unwrap();
    let before = rig.seen().len();
    assert!(matches!(read().await, Err(HerdrError::Refused(_))));
    assert_eq!(rig.seen().len(), before);
}

#[tokio::test]
async fn a_socket_that_is_a_symlink_or_another_accounts_runs_no_herdr_command() {
    for leaf in [Leaf::Link, Leaf::Foreign] {
        let rig = rig(Core::live());
        rig.host.state().leaf = leaf;
        let key = rig.key("core-1", "t1");
        let error = rig.attach(&key, Some(1_700_000_000_123)).await.unwrap_err();
        assert!(
            matches!(&error, HerdrError::CheckFailed(m) if m.contains("socket")),
            "{leaf:?}: {error}"
        );
        assert!(rig.seen().is_empty(), "{leaf:?}: {:?}", rig.seen());
        assert_eq!(rig.starts(), 0);
    }
}

#[tokio::test]
async fn a_host_without_sftp_verifies_the_socket_over_exec_and_attaches() {
    let rig = rig(Core::live());
    rig.host.state().sftp = false;
    let key = rig.key("core-1", "t1");
    rig.attach(&key, Some(1_700_000_000_123)).await.unwrap();
    assert_eq!(rig.seen(), ["rescan", "attach t1", "status"]);
    let commands = rig.host.state().commands.clone();
    assert!(
        commands.iter().any(|c| c.contains("ls -ldn")),
        "{commands:?}"
    );
    let herdr: Vec<_> = commands
        .iter()
        .filter(|c| !c.contains("id -ru") && !c.contains("ls -ldn"))
        .collect();
    assert_eq!(herdr.len(), 3, "{commands:?}");
    assert!(herdr.iter().all(|c| c.contains(PINNED)), "{commands:?}");
}

#[tokio::test]
async fn a_host_without_sftp_refuses_a_symlink_or_another_accounts_socket() {
    for leaf in [Leaf::Link, Leaf::Foreign] {
        let rig = rig(Core::live());
        rig.host.state().sftp = false;
        rig.host.state().leaf = leaf;
        let key = rig.key("core-1", "t1");
        let error = rig.attach(&key, Some(1_700_000_000_123)).await.unwrap_err();
        assert!(
            matches!(&error, HerdrError::CheckFailed(m) if m.contains("socket")),
            "{leaf:?}: {error}"
        );
        assert!(rig.seen().is_empty(), "{leaf:?}: {:?}", rig.seen());
    }
}

#[tokio::test]
async fn a_socket_swapped_for_a_symlink_after_the_rescan_opens_no_client() {
    let rig = rig(Core::live());
    rig.host.state().leaf_after_rescan = Some(Leaf::Link);
    let key = rig.key("core-1", "t1");
    let error = rig.attach(&key, Some(1_700_000_000_123)).await.unwrap_err();
    assert!(
        matches!(&error, HerdrError::CheckFailed(m) if m.contains("socket")),
        "{error}"
    );
    assert_eq!(rig.seen(), ["rescan"], "no client was opened");
    assert_eq!(rig.host.state().pty_env, Vec::<Vec<String>>::new());
}

#[tokio::test]
async fn a_key_that_no_longer_holds_attaches_nothing() {
    let rig = rig(Core::live());
    let cases = [
        (
            rig.key("core-2", "t1"),
            1_700_000_000_123,
            HerdrChange::Reset,
        ),
        (
            rig.key("core-1", "t9"),
            1_700_000_000_123,
            HerdrChange::Gone,
        ),
        // Another core, which lacks the address too: the reset is named.
        (
            rig.key("core-2", "t9"),
            1_700_000_000_123,
            HerdrChange::Reset,
        ),
        (
            rig.key("core-1", "t1"),
            1_700_000_000_999,
            HerdrChange::WitnessChanged,
        ),
        (
            rig.key("core-1", "t2"),
            1_700_000_000_456,
            HerdrChange::Finished,
        ),
    ];
    for (key, witness, change) in cases {
        let error = rig.attach(&key, Some(witness)).await.unwrap_err();
        assert!(
            matches!(error, HerdrError::Changed(c) if c == change),
            "{error}"
        );
        assert!(!rig.tmuxes.is_open(&key));
    }
    // Only the Rescan ran: no client was opened for any of them.
    assert!(rig.seen().iter().all(|s| s == "rescan"), "{:?}", rig.seen());
}

#[tokio::test]
async fn a_core_that_exits_after_the_rescan_is_caught_before_any_client() {
    let rig = rig(Core::live());
    // The core exits after the Rescan answered: its socket is gone when it
    // is verified again, before any PTY.
    rig.host.state().after_rescan = Some(Box::new(|core: &mut Core| {
        core.running = false;
    }));
    let key = rig.key("core-1", "t1");
    let sink = Sink::default();
    let error = rig
        .attach_into(&key, Some(1_700_000_000_123), sink.clone())
        .await
        .unwrap_err();
    assert!(matches!(error, HerdrError::Restarted), "{error}");
    assert_eq!(rig.seen(), ["rescan"], "no client ran");
    assert_eq!(rig.host.state().pty_env, Vec::<Vec<String>>::new());
    assert_eq!(rig.starts(), 0, "nothing started another core");
    assert!(!rig.tmuxes.is_open(&key));
    assert!(sink.bytes().is_empty(), "nothing reaches the view");
}

#[tokio::test]
async fn a_core_that_exits_after_the_gate_fails_at_step_2_and_counts_one_start() {
    let rig = rig(Core::live());
    // The core exits once the gate read it; the attach starts a new one,
    // whose fresh shells have new creation times... and the address is gone
    // from the new core.
    rig.host.state().after_gate = Some(Box::new(|core: &mut Core| {
        core.running = false;
        core.terminals.retain(|t| t.0 != 1);
    }));
    let key = rig.key("core-1", "t1");
    let error = rig.attach(&key, Some(1_700_000_000_123)).await.unwrap_err();
    assert!(
        matches!(&error, HerdrError::Changed(HerdrChange::Gone)),
        "{error}"
    );
    assert_eq!(rig.starts(), 1, "exactly one start, from the attach");
    assert!(!rig.tmuxes.is_open(&key));
}

#[tokio::test]
async fn a_core_that_restarted_after_the_gate_fails_at_step_3() {
    let rig = rig(Core::live());
    // The core exits after the gate; the attach starts another, which
    // resumes t1 under the same address.
    rig.host.state().after_gate = Some(Box::new(|core: &mut Core| {
        core.running = false;
    }));
    let key = rig.key("core-1", "t1");
    let sink = Sink::default();
    let error = rig
        .attach_into(&key, Some(1_700_000_000_123), sink.clone())
        .await
        .unwrap_err();
    assert!(matches!(error, HerdrError::Restarted), "{error}");
    assert_eq!(rig.starts(), 1);
    assert!(!rig.tmuxes.is_open(&key));
    assert!(sink.bytes().is_empty(), "nothing reaches the view");
}

#[tokio::test]
async fn a_core_reset_before_the_gate_is_a_reset_and_runs_no_client() {
    let rig = rig(Core::live());
    rig.host.state().after_rescan = Some(Box::new(|core: &mut Core| core.id = "core-2".into()));
    let key = rig.key("core-1", "t1");
    let error = rig.attach(&key, Some(1_700_000_000_123)).await.unwrap_err();
    // Another core id on the pinned socket: the reset path, not a retry.
    assert!(matches!(error, HerdrError::Reset), "{error}");
    assert_eq!(rig.seen(), ["rescan"], "no client ran");
    assert!(!rig.tmuxes.is_open(&key));
}

#[tokio::test]
async fn a_core_reset_while_attaching_is_named_and_attaches_nothing() {
    let rig = rig(Core::live());
    rig.host.state().after_gate = Some(Box::new(|core: &mut Core| core.id = "core-2".into()));
    let key = rig.key("core-1", "t1");
    let sink = Sink::default();
    let error = rig
        .attach_into(&key, Some(1_700_000_000_123), sink.clone())
        .await
        .unwrap_err();
    assert!(matches!(error, HerdrError::Reset), "{error}");
    assert!(!rig.tmuxes.is_open(&key));
    assert!(sink.bytes().is_empty(), "nothing reaches the view");
}

#[tokio::test]
async fn a_host_without_herdr_says_not_installed() {
    let rig = rig(Core::live());
    rig.host.state().installed = false;
    let key = rig.key("core-1", "t1");
    assert!(matches!(
        rig.attach(&key, Some(1_700_000_000_123)).await,
        Err(HerdrError::NotInstalled)
    ));
    assert!(matches!(rig.start().await, Err(HerdrError::NotInstalled)));
}

#[tokio::test]
async fn start_core_starts_a_stopped_core_once_and_leaves_a_running_one() {
    let mut core = Core::live();
    core.running = false;
    let rig = rig(core);
    rig.start().await.unwrap();
    assert_eq!(rig.starts(), 1);
    rig.start().await.unwrap();
    assert_eq!(rig.starts(), 1);
    assert_eq!(rig.seen(), ["start", "start"]);
}

#[tokio::test]
async fn an_attach_needs_a_creation_time_and_a_herdr_key() {
    let rig = rig(Core::live());
    let key = rig.key("core-1", "t1");
    assert!(matches!(
        rig.attach(&key, None).await,
        Err(HerdrError::CheckFailed(_))
    ));
    let tmux = SessionKey::new(
        HostRef::Saved(rig.login.host.clone()),
        RuntimeInstance::tmux(1, 2),
        RuntimeId::parse("$1").unwrap(),
    );
    assert!(matches!(
        rig.attach(&tmux, Some(1)).await,
        Err(HerdrError::CheckFailed(_))
    ));
    assert!(rig.seen().is_empty(), "nothing ran on the host");
}

#[tokio::test]
async fn a_core_the_rescan_itself_started_has_other_terminals_and_attaches_nothing() {
    let mut core = Core::live();
    core.running = false;
    let rig = rig(core);
    let key = rig.key("core-1", "t1");
    // The Rescan started the stopped core, which resumed t1 as a new shell.
    let error = rig.attach(&key, Some(1_700_000_000_123)).await.unwrap_err();
    assert!(
        matches!(error, HerdrError::Changed(HerdrChange::WitnessChanged)),
        "{error}"
    );
    assert_eq!(rig.seen(), ["rescan"], "no client was opened");
    assert_eq!(rig.starts(), 1);
    assert!(!rig.tmuxes.is_open(&key));
}

#[tokio::test]
async fn a_core_the_rescan_started_attaches_its_terminal_under_the_same_process() {
    let mut core = Core::live();
    core.running = false;
    let rig = rig(core);
    let key = rig.key("core-1", "t1");
    // A key read after that start: the same process answers step 3.
    let attached = rig.attach(&key, Some(1_700_000_000_124)).await.unwrap();
    assert_eq!(attached.key, key);
    assert_eq!(rig.seen(), ["rescan", "attach t1", "status"]);
    assert_eq!(rig.starts(), 1);
}

/// The gate's framed answer for `status`.
fn gate_frame(status: &HerdrStatus) -> Vec<u8> {
    let body = format!(
        r#"{{"core":{{"id":"{}"}},"version":"{}","pid":{},"uptime_ms":{}}}"#,
        status.instance.as_str().strip_prefix("herdr:").unwrap(),
        status.version,
        status.pid,
        status.uptime_ms
    );
    format!("#gate 0 {}\n{body}\n", body.len()).into_bytes()
}

/// The ends of a PTY stream the test holds: what it feeds the app, and
/// what the app sent.
struct Hand {
    to_app: mpsc::Sender<TerminalEvent>,
    inputs: mpsc::Receiver<TerminalInput>,
}

/// A PTY stream the test feeds by hand, which first answers the gate with
/// `gate`.
fn hand_stream(gate: &HerdrStatus) -> (TerminalStream, Hand) {
    let (to_app, events) = mpsc::channel(16);
    let (input, inputs) = mpsc::channel(4);
    to_app
        .try_send(TerminalEvent::Output(gate_frame(gate)))
        .unwrap();
    (
        TerminalStream {
            input,
            events,
            terminator: Box::new(attach::NoTerminator),
        },
        Hand { to_app, inputs },
    )
}

/// Whether the app sent the line that runs the client.
fn let_through(hand: &mut Hand) -> bool {
    matches!(hand.inputs.try_recv(), Ok(TerminalInput::Data(line)) if line == GATE_GO)
}

fn status(pid: u32, uptime_ms: u64) -> HerdrStatus {
    HerdrStatus {
        instance: RuntimeInstance::herdr("core-1").unwrap(),
        version: "0.1.22".into(),
        pid,
        uptime_ms,
    }
}

/// A check's answer, with when it was asked.
type Checked =
    std::pin::Pin<Box<dyn Future<Output = (Instant, Result<HerdrReply, HerdrError>)> + Send>>;

/// A check asked now, whose answer the host read at once and which arrives
/// `delay` later.
fn sampled_then_delayed(pid: u32, uptime_ms: u64, delay: Duration) -> impl FnOnce() -> Checked {
    move || {
        Box::pin(async move {
            let asked = Instant::now();
            tokio::time::sleep(delay).await;
            (asked, Ok(HerdrReply::Status(status(pid, uptime_ms))))
        })
    }
}

async fn confirm_herdr<F>(
    stream: TerminalStream,
    opened: Instant,
    check: impl FnOnce() -> F,
    answered: Instant,
    rescanned: &HerdrStatus,
) -> Result<TerminalStream, HerdrError>
where
    F: Future<Output = (Instant, Result<HerdrReply, HerdrError>)>,
{
    confirm_viewer(
        stream,
        opened,
        check,
        answered,
        rescanned,
        ViewerTarget {
            terminal: &RuntimeId::parse("t1").unwrap(),
            witness: 1_700_000_000_123,
            size: TerminalSize::new(80, 24).unwrap(),
            chord: b'\\',
            input_codec: Box::new(Utf8),
            output_codec: Box::new(Utf8),
        },
    )
    .await
}

fn accepted() -> Vec<u8> {
    let rig = rig(Core::live());
    rig.host.viewer_reply(
        &crate::host_access::herdr_cli::screen::viewer_request(
            &RuntimeId::parse("t1").unwrap(),
            80,
            24,
            false,
        ),
        false,
    )
}

fn attached_stream(gate: &HerdrStatus) -> (TerminalStream, Hand) {
    let (stream, hand) = hand_stream(gate);
    hand.to_app
        .try_send(TerminalEvent::Output(accepted()))
        .unwrap();
    (stream, hand)
}

#[tokio::test]
async fn an_answer_slow_to_arrive_is_not_taken_for_a_restart() {
    // A core 2 s old, read again at once, whose answer takes 500 ms to
    // arrive: the same core, though more time passed than it aged.
    let (stream, _hand) = attached_stream(&status(7, 2_000));
    let slow = sampled_then_delayed(7, 2_005, Duration::from_millis(500));
    let now = Instant::now();
    assert!(
        confirm_herdr(stream, now, slow, now, &status(7, 2_000))
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn another_core_process_or_too_little_ageing_is_a_restart() {
    // Another process, however long it has run.
    let (stream, _hand) = attached_stream(&status(7, 60_000));
    let check = sampled_then_delayed(8, 90_000, Duration::ZERO);
    let now = Instant::now();
    let error = confirm_herdr(stream, now, check, now, &status(7, 60_000))
        .await
        .err()
        .unwrap();
    assert!(matches!(error, HerdrError::Restarted), "{error}");
    // The same process number, aged 10 ms over 500 ms that surely passed
    // between the two readings: a new core that reuses the number.
    let (stream, _hand) = attached_stream(&status(7, 60_000));
    let check = sampled_then_delayed(7, 60_010, Duration::ZERO);
    let rescan_answered = Instant::now() - Duration::from_millis(500);
    let error = confirm_herdr(
        stream,
        rescan_answered,
        check,
        rescan_answered,
        &status(7, 60_000),
    )
    .await
    .err()
    .unwrap();
    assert!(matches!(error, HerdrError::Restarted), "{error}");
}

#[tokio::test]
async fn a_client_that_exits_while_the_status_runs_fails_the_attach() {
    let (stream, hand) = attached_stream(&status(7, 60_000));
    // The client's end is queued by the time the answer is read.
    let exits = hand.to_app.clone();
    let check = move || async move {
        exits
            .send(TerminalEvent::Exited { code: Some(0) })
            .await
            .unwrap();
        (Instant::now(), Ok(HerdrReply::Status(status(7, 60_000))))
    };
    let now = Instant::now();
    let error = confirm_herdr(stream, now, check, now, &status(7, 60_000))
        .await
        .err()
        .unwrap();
    assert!(
        matches!(&error, HerdrError::AttachFailed { step: 3, .. }),
        "{error}"
    );
}

#[tokio::test]
async fn a_client_that_never_proves_the_attach_fails_at_step_2() {
    let (stream, mut hand) = hand_stream(&status(7, 60_000));
    hand.to_app
        .try_send(TerminalEvent::Output(b"]11;?[c".to_vec()))
        .unwrap();
    let check = || async { panic!("no check before the proof") };
    let now = Instant::now();
    let error = confirm_herdr(stream, now, check, now, &status(7, 60_000))
        .await
        .err()
        .unwrap();
    assert!(
        matches!(&error, HerdrError::AttachFailed { step: 2, cause } if cause == "Herdr did not confirm the attach."),
        "{error}"
    );
    assert!(let_through(&mut hand), "the gate let the client run");
}

#[tokio::test]
async fn a_client_that_exits_without_an_error_line_is_not_given_a_cause() {
    let (stream, hand) = hand_stream(&status(7, 60_000));
    hand.to_app
        .try_send(TerminalEvent::Output(
            b"[2J$ something
"
            .to_vec(),
        ))
        .unwrap();
    hand.to_app
        .try_send(TerminalEvent::Exited { code: Some(1) })
        .unwrap();
    let check = || async { panic!("no check before the proof") };
    let now = Instant::now();
    let error = confirm_herdr(stream, now, check, now, &status(7, 60_000))
        .await
        .err()
        .unwrap();
    assert!(
        matches!(&error, HerdrError::AttachFailed { step: 2, cause } if cause == "The Herdr client exited before it attached."),
        "{error}"
    );
}

#[tokio::test]
async fn the_gate_lets_the_client_run_only_for_the_rescans_core_and_process() {
    let rescanned = status(7, 60_000);
    let no_check = || async { panic!("no check without a client") };
    // Another core id, then another process: nothing is let through.
    let other = HerdrStatus {
        instance: RuntimeInstance::herdr("core-2").unwrap(),
        ..status(7, 60_000)
    };
    let (stream, mut hand) = hand_stream(&other);
    let now = Instant::now();
    let error = confirm_herdr(stream, now, no_check, now, &rescanned)
        .await
        .err()
        .unwrap();
    assert!(matches!(error, HerdrError::Reset), "{error}");
    assert!(!let_through(&mut hand));
    let (stream, mut hand) = hand_stream(&status(8, 90_000));
    let error = confirm_herdr(stream, now, no_check, now, &rescanned)
        .await
        .err()
        .unwrap();
    assert!(matches!(error, HerdrError::Restarted), "{error}");
    assert!(!let_through(&mut hand));
    // The same core: let through, though the login wrote first and the
    // answer came in pieces.
    let (to_app, events) = mpsc::channel(16);
    let (input, mut inputs) = mpsc::channel(4);
    let frame = gate_frame(&status(7, 60_005));
    let (head, tail) = frame.split_at(9);
    for bytes in [b"motd\r\n".as_slice(), head, tail, &accepted()] {
        to_app
            .try_send(TerminalEvent::Output(bytes.to_vec()))
            .unwrap();
    }
    let stream = TerminalStream {
        input,
        events,
        terminator: Box::new(attach::NoTerminator),
    };
    let check = || async { (Instant::now(), Ok(HerdrReply::Status(status(7, 60_010)))) };
    let mut stream = confirm_herdr(stream, now, check, now, &rescanned)
        .await
        .unwrap();
    assert!(matches!(inputs.try_recv(), Ok(TerminalInput::Data(line)) if line == GATE_GO));
    // Nothing of the login or the gate reaches the view.
    assert!(matches!(
        stream.events.recv().await,
        Some(TerminalEvent::Output(bytes)) if bytes.starts_with(&[0x18])
    ));
    drop(to_app);
}

#[tokio::test]
async fn a_gate_that_failed_or_never_answered_fails_at_step_2() {
    let rescanned = status(7, 60_000);
    let no_check = || async { panic!("no check without a client") };
    let now = Instant::now();
    // What Herdr said in the PTY is the cause.
    let (to_app, events) = mpsc::channel(16);
    let (input, mut inputs) = mpsc::channel(4);
    let body = r#"{"error":{"message":"socket refused"}}"#;
    to_app
        .try_send(TerminalEvent::Output(
            format!("#gate 4 {}\n{body}\n", body.len()).into_bytes(),
        ))
        .unwrap();
    let stream = TerminalStream {
        input,
        events,
        terminator: Box::new(attach::NoTerminator),
    };
    let error = confirm_herdr(stream, now, no_check, now, &rescanned)
        .await
        .err()
        .unwrap();
    assert!(
        matches!(&error, HerdrError::AttachFailed { step: 2, cause } if cause == "Herdr said: socket refused"),
        "{error}"
    );
    assert!(inputs.try_recv().is_err());
    // A host without Herdr: the script's own line, before any gate.
    let (to_app, events) = mpsc::channel(16);
    let (input, _inputs) = mpsc::channel(4);
    to_app
        .try_send(TerminalEvent::Output(
            b"error: Herdr is not installed on this host.\r\n".to_vec(),
        ))
        .unwrap();
    to_app
        .try_send(TerminalEvent::Exited { code: Some(127) })
        .unwrap();
    let stream = TerminalStream {
        input,
        events,
        terminator: Box::new(attach::NoTerminator),
    };
    let error = confirm_herdr(stream, now, no_check, now, &rescanned)
        .await
        .err()
        .unwrap();
    assert!(
        matches!(&error, HerdrError::AttachFailed { step: 2, cause } if cause == "Herdr is not installed on this host."),
        "{error}"
    );
    // No answer in time.
    let (to_app, events) = mpsc::channel(16);
    let (input, _inputs) = mpsc::channel(4);
    let stream = TerminalStream {
        input,
        events,
        terminator: Box::new(attach::NoTerminator),
    };
    let error = confirm_herdr(stream, now, no_check, now, &rescanned)
        .await
        .err()
        .unwrap();
    assert!(
        matches!(&error, HerdrError::AttachFailed { step: 2, cause } if cause == "Herdr did not answer before it attached."),
        "{error}"
    );
    drop(to_app);
}

#[test]
fn escape_sequences_are_dropped_from_a_client_message() {
    assert_eq!(
        strip_escapes(b"\x1b[31merror: x\x1b[0m\x1b]0;title\x07 y"),
        b"error: x y"
    );
}
