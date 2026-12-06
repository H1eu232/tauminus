// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! A saved host for tests that may have a guard helper on it: the production
//! [`SshHosts`] over a connection that answers what the helper probe and the
//! journal stream ask, with no network. It models the host side only: the
//! home folder, the helper file's attributes, the line `version` prints, and the
//! bytes of the journal. Nothing here runs a program.
//!
//! The probe and the stream are the production code: the fake only records
//! what was run, so a test can say that no helper was ever executed from a path
//! the host did not verify.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};

use tauminus_domain::agent_journal::{HELPER_FILE, HELPER_FOLDER, HELPER_PROTOCOL, HELPER_VERSION};
use tauminus_domain::{
    AuthOptions, Endpoint, Forward, HostId, HostName, Route, SessionOptions, SshTarget,
    TerminalSize, UserName,
};
use tokio::sync::{Notify, mpsc, watch};

use crate::connections::{Connections, LiveKey, Login};
use crate::ports::{
    Answer, BoxFuture, ConnectError, ControlChannel, Credentials, EntryKind, ForwardHandle, Prompt,
    Prompter, RemoteEntry, RemoteMetadata, ScriptOutcome, SftpError, SftpPort, SshConnection,
    SshConnector, TerminalEvent, TerminalInput, TerminalStream, Terminator, TunnelError,
};
use crate::{LoginSource, SshHosts};

/// What the host holds and what was run on it.
#[derive(Debug)]
pub struct HelperState {
    /// The account's home folder and uid.
    pub home: String,
    pub uid: u32,
    /// The attributes of each path SFTP is asked about.
    pub files: HashMap<String, RemoteMetadata>,
    /// What `<path> version` prints, and its exit status.
    pub version_says: String,
    pub version_code: u32,
    /// Every command line run through an exec channel, and every command given to
    /// a stdout-only channel (the journal stream).
    pub execs: Vec<String>,
    pub journals: Vec<String>,
    /// The journal streams the host will give, one per open, in order.
    feeds: VecDeque<mpsc::Receiver<TerminalEvent>>,
    /// How many journal streams were asked to end.
    pub terminated: usize,
    /// How many times the host was asked for its state paths: once for each
    /// probe of the helper.
    pub env_reads: usize,
    /// The connection is open.
    pub open: bool,
}

/// The connection to a host, and the controls of the test.
#[derive(Debug)]
pub struct HelperHost {
    me: std::sync::Weak<HelperHost>,
    state: Mutex<HelperState>,
    closed: Notify,
}

impl HelperHost {
    fn me(&self) -> Arc<HelperHost> {
        self.me
            .upgrade()
            .expect("the host is alive while it is used")
    }

    fn state(&self) -> std::sync::MutexGuard<'_, HelperState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The path the production code looks for the helper at.
    #[must_use]
    pub fn helper_path(&self) -> String {
        format!(
            "{}/{HELPER_FOLDER}/{HELPER_VERSION}/{HELPER_FILE}",
            self.state().home
        )
    }

    /// Puts a helper at its place: the folders down to it, real directories of the
    /// account closed to others, and a regular file of the account, mode 0755,
    /// that prints the version and protocol of this app.
    pub fn install_helper(&self) {
        let path = self.helper_path();
        let mut state = self.state();
        let uid = state.uid;
        let home = state.home.trim_end_matches('/').to_owned();
        let local = format!("{home}/.local");
        let share = format!("{local}/share");
        let tauminus = format!("{share}/tauminus");
        let guard = format!("{tauminus}/guard");
        let version = format!("{guard}/{HELPER_VERSION}");
        for folder in [home, local, share, tauminus, guard, version] {
            state.files.insert(
                folder,
                RemoteMetadata {
                    kind: EntryKind::Dir,
                    mode: Some(0o040_755),
                    owner: Some(uid),
                    len: Some(4096),
                    mtime: Some(1_700_000_000),
                },
            );
        }
        state.files.insert(
            path,
            RemoteMetadata {
                kind: EntryKind::File,
                mode: Some(0o100_755),
                owner: Some(uid),
                len: Some(4096),
                mtime: Some(1_700_000_000),
            },
        );
        state.version_says =
            format!("tauminus-guard {HELPER_VERSION} protocol {HELPER_PROTOCOL}\n");
        state.version_code = 0;
    }

    /// The folders from the home down to the helper's, outermost first.
    #[must_use]
    pub fn helper_folders(&self) -> Vec<String> {
        let home = self.state().home.trim_end_matches('/').to_owned();
        let mut folders = vec![home.clone()];
        let mut path = home;
        for part in [".local", "share", "tauminus", "guard", HELPER_VERSION] {
            path = format!("{path}/{part}");
            folders.push(path.clone());
        }
        folders
    }

    /// Removes a path from what the host has.
    pub fn remove_path(&self, path: &str) {
        self.state().files.remove(path);
    }

    /// Changes what the host says of one path, as another party would.
    pub fn change_path(&self, path: &str, change: impl FnOnce(&mut RemoteMetadata)) {
        if let Some(meta) = self.state().files.get_mut(path) {
            change(meta);
        }
    }

    /// Changes what the host's file looks like, as another party would.
    pub fn change_file(&self, change: impl FnOnce(&mut RemoteMetadata)) {
        let path = self.helper_path();
        if let Some(meta) = self.state().files.get_mut(&path) {
            change(meta);
        }
    }

    /// The account's home folder, as SFTP says it.
    pub fn set_home(&self, home: &str) {
        home.clone_into(&mut self.state().home);
    }

    /// Makes `version` exit with this status.
    pub fn set_version_status(&self, code: u32) {
        self.state().version_code = code;
    }

    /// Makes the helper print this on `version`.
    pub fn say_version(&self, line: &str) {
        line.clone_into(&mut self.state().version_says);
    }

    /// The next journal stream the host gives: what to send it.
    #[must_use]
    pub fn next_journal(&self) -> mpsc::Sender<TerminalEvent> {
        let (to, from) = mpsc::channel(64);
        self.state().feeds.push_back(from);
        to
    }

    /// Reads the host's record of what was run.
    pub fn record<T>(&self, read: impl FnOnce(&HelperState) -> T) -> T {
        read(&self.state())
    }

    /// The connection drops.
    pub fn drop_link(&self) {
        self.state().open = false;
        self.closed.notify_waiters();
    }
}

/// A saved host and the controls of its fake connection.
pub struct HelperHosts {
    pub hosts: Arc<SshHosts>,
    pub host: Arc<HelperHost>,
    pub id: HostId,
}

struct NoPrompts;

impl Prompter for NoPrompts {
    fn ask(&self, _prompt: Prompt) -> BoxFuture<'_, Answer> {
        Box::pin(async { Answer::Cancel })
    }
}

struct Connector(Arc<HelperHost>);

impl SshConnector for Connector {
    fn connection<'a>(
        &'a self,
        _target: &'a SshTarget,
        _prompter: Arc<dyn Prompter>,
        _credentials: Arc<Credentials>,
        _forward_agent: bool,
    ) -> BoxFuture<'a, Result<Arc<dyn SshConnection>, ConnectError>> {
        let host = Arc::clone(&self.0);
        Box::pin(async move { Ok(host as Arc<dyn SshConnection>) })
    }

    fn connect_with<'a>(
        &'a self,
        _target: &'a SshTarget,
        _size: TerminalSize,
        _prompter: Arc<dyn Prompter>,
        _credentials: Arc<Credentials>,
    ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>> {
        Box::pin(async { Err(ConnectError::Cancelled) })
    }

    fn run_script<'a>(
        &'a self,
        _target: &'a SshTarget,
        _prompter: Arc<dyn Prompter>,
        _credentials: Arc<Credentials>,
        _script: &'a str,
    ) -> BoxFuture<'a, Result<ScriptOutcome, ConnectError>> {
        Box::pin(async { Err(ConnectError::Cancelled) })
    }
}

struct Logins(Login);

impl LoginSource for Logins {
    fn login<'a>(&'a self, _: &'a HostId) -> BoxFuture<'a, Result<Login, String>> {
        let login = self.0.clone();
        Box::pin(async move { Ok(login) })
    }

    fn live_key<'a>(&'a self, _: &'a HostId) -> BoxFuture<'a, Result<LiveKey, String>> {
        let key = LiveKey::of(&self.0);
        Box::pin(async move { Ok(key) })
    }
}

/// A saved host `id` with an open, authorized connection and no helper on it.
///
/// # Panics
/// On an id or a name this module made up that is not valid.
pub async fn helper_hosts(id: &str) -> HelperHosts {
    let host = Arc::new_cyclic(|me| HelperHost {
        me: me.clone(),
        state: Mutex::new(HelperState {
            home: "/home/dev".to_owned(),
            uid: 1000,
            files: HashMap::new(),
            version_says: String::new(),
            version_code: 127,
            execs: Vec::new(),
            journals: Vec::new(),
            feeds: VecDeque::new(),
            terminated: 0,
            env_reads: 0,
            open: true,
        }),
        closed: Notify::new(),
    });
    let destination = Endpoint::new(
        UserName::parse("dev").unwrap(),
        HostName::parse("helper.example").unwrap(),
        22,
    )
    .unwrap();
    let host_id = HostId::parse(id).unwrap();
    let login = Login::new(
        host_id.clone(),
        SshTarget::new(destination, vec![], Route::Direct, AuthOptions::default()).unwrap(),
        None,
        Arc::default(),
    );
    let connections = Arc::new(Connections::new(Arc::new(Connector(Arc::clone(&host)))));
    // The link the agents use: open and authorized, made once, as a connect of
    // the host would.
    connections
        .acquire(&login, Arc::new(NoPrompts))
        .await
        .unwrap();
    let hosts = Arc::new(SshHosts::new(Arc::new(Logins(login)), connections));
    HelperHosts {
        hosts,
        host,
        id: host_id,
    }
}

struct Channel {
    host: Arc<HelperHost>,
    sent: Mutex<Option<String>>,
}

impl ControlChannel for Channel {
    fn exec(&self, command: String) -> BoxFuture<'_, Result<(), ConnectError>> {
        Box::pin(async move {
            self.host.state().execs.push(command.clone());
            *self.sent.lock().unwrap_or_else(PoisonError::into_inner) = Some(command);
            Ok(())
        })
    }

    fn stream(self: Box<Self>) -> TerminalStream {
        let command = self
            .sent
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .unwrap_or_default();
        let (to_app, events) = mpsc::channel(8);
        let (input, _inputs) = mpsc::channel(1);
        let mut state = self.host.state();
        if command.contains("XDG_STATE_HOME") {
            state.env_reads += 1;
        }
        let (out, code) = if command.contains("XDG_STATE_HOME") {
            // The state paths of the login: home, no runtime or config or state
            // folder of its own, then the uid.
            (format!("{}\0\0\0\0{}\n", state.home, state.uid), 0)
        } else if command.contains("version") && command.contains(HELPER_FILE) {
            (state.version_says.clone(), state.version_code)
        } else {
            (String::new(), 127)
        };
        drop(state);
        if !out.is_empty() {
            to_app
                .try_send(TerminalEvent::Output(out.into_bytes()))
                .unwrap();
        }
        to_app
            .try_send(TerminalEvent::Exited { code: Some(code) })
            .unwrap();
        TerminalStream {
            input,
            events,
            terminator: Box::new(Ended),
        }
    }

    fn close(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async {})
    }
}

struct Ended;

impl Terminator for Ended {
    fn terminate(&self) {}
}

struct JournalEnds(Arc<HelperHost>);

impl Terminator for JournalEnds {
    fn terminate(&self) {
        self.0.state().terminated += 1;
    }
}

struct Files {
    host: Arc<HelperHost>,
}

fn nothing<T>() -> BoxFuture<'static, Result<T, SftpError>> {
    Box::pin(async { Err(SftpError::Server("not on this fake".into())) })
}

impl SftpPort for Files {
    fn snapshot_metadata<'a>(
        &'a self,
        path: &'a str,
    ) -> BoxFuture<'a, Result<Option<RemoteMetadata>, SftpError>> {
        Box::pin(async move { Ok(self.host.state().files.get(path).copied()) })
    }

    fn canonicalize<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<String, SftpError>> {
        Box::pin(async move {
            if path == "." {
                Ok(self.host.state().home.clone())
            } else {
                Err(SftpError::Server("not on this fake".into()))
            }
        })
    }

    fn list<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<Vec<RemoteEntry>, SftpError>> {
        nothing()
    }
    fn stat<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<RemoteEntry, SftpError>> {
        nothing()
    }
    fn mkdir<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<(), SftpError>> {
        nothing()
    }
    fn remove_file<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<(), SftpError>> {
        nothing()
    }
    fn remove_dir<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<(), SftpError>> {
        nothing()
    }
    fn rename<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFuture<'a, Result<(), SftpError>> {
        nothing()
    }
    fn chmod<'a>(&'a self, _: &'a str, _: u32) -> BoxFuture<'a, Result<(), SftpError>> {
        nothing()
    }
    fn download<'a>(
        &'a self,
        _: &'a crate::ports::Download,
        _: watch::Sender<crate::ports::TransferProgress>,
        _: watch::Receiver<()>,
    ) -> BoxFuture<'a, Result<u64, SftpError>> {
        nothing()
    }
    fn upload<'a>(
        &'a self,
        _: &'a crate::ports::Upload,
        _: watch::Sender<crate::ports::TransferProgress>,
        _: watch::Receiver<()>,
    ) -> BoxFuture<'a, Result<u64, SftpError>> {
        nothing()
    }
    fn resume_plan<'a>(
        &'a self,
        _: &'a crate::ports::TransferJob,
    ) -> BoxFuture<'a, Result<tauminus_domain::Start, SftpError>> {
        nothing()
    }
    fn open_write<'a>(
        &'a self,
        _: &'a crate::ports::HostCopy,
        _: &'a RemoteEntry,
    ) -> BoxFuture<'a, Result<Arc<dyn crate::ports::RemoteWrite>, SftpError>> {
        nothing()
    }
    fn open_read<'a>(
        &'a self,
        _: &'a str,
    ) -> BoxFuture<'a, Result<Arc<dyn crate::ports::RemoteRead>, SftpError>> {
        nothing()
    }
    fn discard<'a>(
        &'a self,
        _: &'a crate::ports::TransferJob,
    ) -> BoxFuture<'a, Result<(), SftpError>> {
        nothing()
    }
}

impl SshConnection for HelperHost {
    fn open_shell<'a>(
        &'a self,
        _size: TerminalSize,
        _options: &'a SessionOptions,
    ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>> {
        Box::pin(async { Err(ConnectError::Cancelled) })
    }

    fn start_forward<'a>(
        &'a self,
        _forward: &'a Forward,
    ) -> BoxFuture<'a, Result<ForwardHandle, TunnelError>> {
        Box::pin(async { Err(TunnelError::Closed) })
    }

    fn open_control<'a>(
        &'a self,
        _command: &'a str,
    ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>> {
        Box::pin(async { Err(ConnectError::Cancelled) })
    }

    fn open_stdout_control<'a>(
        &'a self,
        command: &'a str,
    ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>> {
        Box::pin(async move {
            let mut state = self.state();
            state.journals.push(command.to_owned());
            let events = state
                .feeds
                .pop_front()
                .ok_or_else(|| ConnectError::Protocol("no journal stream to give".into()))?;
            drop(state);
            let (input, _inputs) = mpsc::channel::<TerminalInput>(1);
            Ok(TerminalStream {
                input,
                events,
                terminator: Box::new(JournalEnds(self.me())),
            })
        })
    }

    fn open_session(&self) -> BoxFuture<'_, Result<Box<dyn ControlChannel>, ConnectError>> {
        Box::pin(async move {
            Ok(Box::new(Channel {
                host: self.me(),
                sent: Mutex::new(None),
            }) as Box<dyn ControlChannel>)
        })
    }

    fn open_sftp(&self) -> BoxFuture<'_, Result<Arc<dyn SftpPort>, ConnectError>> {
        Box::pin(async move { Ok(Arc::new(Files { host: self.me() }) as Arc<dyn SftpPort>) })
    }

    fn is_open(&self) -> bool {
        self.state().open
    }

    fn closed(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            loop {
                let waiting = self.closed.notified();
                if !self.state().open {
                    return;
                }
                waiting.await;
            }
        })
    }
}

impl std::fmt::Debug for HelperHosts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HelperHosts")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}
