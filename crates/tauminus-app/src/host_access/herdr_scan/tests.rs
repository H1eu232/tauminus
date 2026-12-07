// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::sync::Mutex;

use tauminus_domain::{Forward, SessionOptions, TerminalSize};
use tokio::sync::{mpsc, watch};

use crate::ports::{
    BoxFuture, ConnectError, Download, HostCopy, RemoteEntry, RemoteWrite, SftpError, Terminator,
    TransferJob, TransferProgress, TunnelError, Upload,
};

use super::*;

#[test]
fn reads_the_configured_socket_and_rejects_a_config_herdr_would_ignore() {
    assert_eq!(
        parse_config("socket = '/home/me/run/custom.sock'\nnotes_quiet = 3.5\n")
            .unwrap()
            .0,
        Some("/home/me/run/custom.sock".into())
    );
    assert_eq!(parse_config("notes = false\n").unwrap().0, None);
    assert!(parse_config("socket = '/home/me/run/custom.sock'\nnotes = 'off'").is_err());
    assert!(parse_config("socket = 12").is_err());
    assert!(parse_config("notes_quiet = inf").is_err());
    // Read as TOML, as herdr-core reads it: quoted and escaped keys, escapes
    // in the value and a comment after it name the same setting.
    for text in [
        "\"socket\" = \"/tmp/herdr-a.sock\"",
        "'socket' = '/tmp/herdr-a.sock'",
        r#""so\u0063ket" = '/tmp/herdr-a.sock'"#,
        r#"socket = "/tmp/herdr-\u0061.sock" # mine"#,
    ] {
        assert_eq!(
            parse_config(text).unwrap().0,
            Some("/tmp/herdr-a.sock".into()),
            "{text}"
        );
    }
    // A key of a table is not the top-level socket.
    assert_eq!(
        parse_config("[machine]\nsocket = '/tmp/herdr-a.sock'")
            .unwrap()
            .0,
        None
    );
}

#[test]
fn verifies_the_socket_type_and_ownership_from_raw_attributes() {
    let socket = RemoteMetadata {
        kind: EntryKind::Other,
        mode: Some(0o140_600),
        owner: Some(1000),
        len: None,
        mtime: None,
    };
    assert!(owned_socket(&socket, 1000));
    assert!(!owned_socket(&socket, 1001));
    assert!(!owned_socket(
        &RemoteMetadata {
            mode: Some(0o100_600),
            ..socket
        },
        1000
    ));
    assert!(!owned_socket(
        &RemoteMetadata {
            mode: None,
            ..socket
        },
        1000
    ));
}

#[test]
fn only_trusted_owners_and_sticky_shared_parents_can_protect_a_socket() {
    let dir = RemoteMetadata {
        kind: EntryKind::Dir,
        mode: Some(0o40_755),
        owner: Some(0),
        len: None,
        mtime: None,
    };
    assert!(trusted_directory(&dir, 1000));
    for (mode, owner, allowed) in [
        (0o40_700, 1000, true),
        (0o41_777, 0, true),
        (0o40_777, 1000, false),
        (0o40_775, 0, false),
        (0o41_777, 1001, false),
    ] {
        assert_eq!(
            trusted_directory(
                &RemoteMetadata {
                    mode: Some(mode),
                    owner: Some(owner),
                    ..dir
                },
                1000,
            ),
            allowed,
        );
    }
}

fn hello(reply: serde_json::Value) -> Hello {
    serde_json::from_value(reply).unwrap()
}

#[test]
fn accepts_only_plain_generation_one_from_a_supported_core() {
    let plain = serde_json::json!({
        "generation": 1,
        "version": "0.1.22",
        "framed": false,
        "core": {"id": "fixture_core"}
    });
    assert_eq!(
        hello(plain.clone()).instance().unwrap().as_str(),
        "herdr:fixture_core"
    );
    for unsupported in ["0.1.21", "0.01.22", "hc 0.1.22", "0.1.22.3"] {
        assert!(!supported_version(unsupported));
    }
    for supported in ["0.1.22", "0.2.0", "1.0.0"] {
        assert!(supported_version(supported));
    }
    for (field, value) in [
        ("generation", serde_json::json!(2)),
        ("framed", serde_json::json!(true)),
        ("core", serde_json::json!("fixture_core")),
    ] {
        let mut reply = plain.clone();
        reply[field] = value;
        assert!(hello(reply).instance().is_err(), "{field}");
    }
}

#[test]
fn builds_local_session_keys_and_leaves_relayed_sessions_with_their_machine() {
    let host = HostId::parse("work").unwrap();
    let instance = RuntimeInstance::herdr("fixture").unwrap();
    let parse = |addresses: [&str; 2]| {
        let terminals = addresses.map(|address| {
            serde_json::json!({
                "address": address,
                "created_ms": 1234,
                "name": "editor",
                "cwd": "/home/me/work",
                "labels": {"project": "work"},
                "state": "live"
            })
        });
        serde_json::from_value::<Listing>(serde_json::json!({"terminals": terminals}))
            .unwrap()
            .sessions(&host, &instance)
    };
    let sessions = parse(["t7", "lab/t7"]).unwrap();
    let [session] = sessions.as_slice() else {
        panic!("expected one host-local session");
    };
    assert_eq!(session.key.host, HostRef::Saved(host.clone()));
    assert_eq!(session.key.instance, instance);
    assert_eq!(session.key.runtime_id.as_str(), "t7");
    assert_eq!(session.created_ms, Some(1234));
    assert!(parse(["t7", "t7"]).is_err());
    assert!(parse(["t7", "invalid"]).is_err());
    // From the 20th terminal on, an address carries consonants.
    let sessions = parse(["t1b", "t65jk"]).unwrap();
    let ids: Vec<&str> = sessions.iter().map(|s| s.key.runtime_id.as_str()).collect();
    assert_eq!(ids, ["t1b", "t65jk"]);
    assert!(parse(["t7", "t1a"]).is_err());
}

#[test]
fn a_terminal_whose_metadata_cannot_be_read_is_listed_with_its_address() {
    let host = HostId::parse("work").unwrap();
    let instance = RuntimeInstance::herdr("fixture").unwrap();
    let listing = serde_json::json!({"terminals": [
        {"address": "t1", "created_ms": 5, "name": "api", "cwd": "/srv/api",
         "labels": {"herdr.space": "s1"}, "state": "live"},
        {"address": "t2", "created_ms": "yesterday", "cwd": 7},
        {"address": "t3"},
    ]});
    let sessions = serde_json::from_value::<Listing>(listing)
        .unwrap()
        .sessions(&host, &instance)
        .unwrap();
    let [readable, wrong, bare] = sessions.as_slice() else {
        panic!("every addressed terminal is listed");
    };
    assert!(!readable.metadata_unavailable);
    assert_eq!(readable.space(), Some("s1"));
    assert_eq!(readable.cwd.as_deref(), Some("/srv/api"));
    for unreadable in [wrong, bare] {
        assert!(unreadable.metadata_unavailable);
        assert_eq!(unreadable.created_ms, None);
        assert_eq!(unreadable.cwd, None);
        assert_eq!(unreadable.space(), None);
    }
    assert_eq!(wrong.key.runtime_id.as_str(), "t2");
    assert_eq!(bare.key.runtime_id.as_str(), "t3");

    // The address is the identity: without a usable one nothing is listed.
    for broken in [
        serde_json::json!({"terminals": [{"created_ms": 5}]}),
        serde_json::json!({"terminals": [{"address": 3}]}),
    ] {
        assert!(serde_json::from_value::<Listing>(broken).is_err());
    }
    let ended = serde_json::json!({"terminals": [
        {"address": "t1", "created_ms": 5, "name": null, "cwd": "/", "labels": {}, "state": "exited"},
    ]});
    assert!(
        serde_json::from_value::<Listing>(ended)
            .unwrap()
            .sessions(&host, &instance)
            .is_err()
    );
}

#[test]
fn a_core_outside_the_supported_range_needs_an_update_and_says_its_version() {
    let hello = |generation: u32, version: &str| {
        hello(serde_json::json!({
            "generation": generation,
            "version": version,
            "framed": false,
            "core": {"id": "fixture_core"}
        }))
    };
    assert!(hello(1, "0.1.22").supported());
    assert!(!hello(1, "0.1.21").supported());
    assert!(!hello(2, "0.2.0").supported());
    assert_eq!(hello(1, "0.1.21").shown_version(), "0.1.21");
    assert_eq!(hello(1, "0.1\u{1b}[2J.21").shown_version(), "0.1[2J.21");
    assert_eq!(hello(1, "\u{202e}").shown_version(), "unknown");
    assert_eq!(hello(1, &"9".repeat(80)).shown_version().len(), 32);
}

struct Noop;

impl Terminator for Noop {
    fn terminate(&self) {}
}

async fn response(chunks: &[&[u8]], limit: usize) -> Result<u32, ExecError> {
    let (input, mut requests) = mpsc::channel(1);
    let (outputs, events) = mpsc::channel(chunks.len().max(1));
    for chunk in chunks {
        outputs
            .try_send(TerminalEvent::Output(chunk.to_vec()))
            .unwrap();
    }
    drop(outputs);
    let mut stream = TerminalStream {
        input,
        events,
        terminator: Box::new(Noop),
    };
    let reply = rpc(&mut stream, 1, HELLO, limit).await;
    assert_eq!(
        requests.try_recv().unwrap(),
        TerminalInput::Data(HELLO.as_bytes().to_vec())
    );
    reply
}

#[tokio::test]
async fn accepts_one_fragmented_rpc_line_and_rejects_unmatched_or_incomplete_replies() {
    let head: &[u8] = br#"{"jsonrpc":"2.0","id":1,"result":"#;
    assert_eq!(response(&[head, b"42}\n"], 64).await.unwrap(), 42);
    assert!(response(&[head, b"42}"], 64).await.is_err());
    assert!(response(&[head, b"42}\n"], 20).await.is_err());
    assert!(response(&[head, b"42}\n{}\n"], 64).await.is_err());
    assert!(
        response(&[b"{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":42}\n"], 64)
            .await
            .is_err()
    );
}

const SOCKET: &str = "/run/user/1000/herdr-core/default.sock";
const CONFIG: &str = "/home/me/.config/herdr-core/config.toml";
const CONFIG_TEXT: &str = "socket = '/custom/herdr.sock'\n";
const HELLO_REPLY: &[u8] = br#"{"jsonrpc":"2.0","id":1,"result":{"generation":1,"version":"0.1.22","framed":false,"core":{"id":"fixture_core"}}}
"#;
const LIST_REPLY: &[u8] = br#"{"jsonrpc":"2.0","id":2,"result":{"terminals":[{"address":"t7","created_ms":1234,"name":"editor","cwd":"/home/me","foreground":{"cwd":"/srv/active"},"labels":{},"state":"live"},{"address":"lab/t7","created_ms":1,"name":null,"cwd":"/","labels":{},"state":"live"}]}}
"#;

#[derive(Clone, Copy)]
enum Metadata {
    Present(RemoteMetadata),
    /// The server refuses to describe the path.
    Denied,
}

fn dir(owner: u32, mode: u32) -> Metadata {
    Metadata::Present(RemoteMetadata {
        kind: EntryKind::Dir,
        mode: Some(mode),
        owner: Some(owner),
        len: None,
        mtime: None,
    })
}

fn socket(owner: u32) -> Metadata {
    Metadata::Present(RemoteMetadata {
        kind: EntryKind::Other,
        mode: Some(0o140_600),
        owner: Some(owner),
        len: None,
        mtime: None,
    })
}

/// Every directory above `SOCKET` is private to the user or root.
fn tree() -> BTreeMap<String, Metadata> {
    BTreeMap::from([
        ("/".into(), dir(0, 0o40_755)),
        ("/run".into(), dir(0, 0o40_755)),
        ("/run/user".into(), dir(0, 0o40_755)),
        ("/run/user/1000".into(), dir(1000, 0o40_700)),
        ("/run/user/1000/herdr-core".into(), dir(1000, 0o40_700)),
    ])
}

struct Tree(BTreeMap<String, Metadata>);

/// The text of a Herdr config file, readable through its path.
struct Config(&'static str, RemoteMetadata);

impl RemoteRead for Config {
    fn entry(&self) -> &RemoteEntry {
        unreachable!()
    }
    fn chunk(&self) -> u32 {
        512
    }
    fn read(&self, offset: u64, len: u32) -> BoxFuture<'_, Result<Vec<u8>, SftpError>> {
        let start = usize::try_from(offset).unwrap();
        let end = start + usize::try_from(len).unwrap();
        Box::pin(async move { Ok(self.0.as_bytes()[start..end].to_vec()) })
    }
    fn fstat(&self) -> BoxFuture<'_, Result<RemoteEntry, SftpError>> {
        unreachable!()
    }
    fn snapshot_metadata(&self) -> BoxFuture<'_, Result<RemoteMetadata, SftpError>> {
        Box::pin(async { Ok(self.1) })
    }
    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

impl SftpPort for Tree {
    fn snapshot_metadata<'a>(
        &'a self,
        path: &'a str,
    ) -> BoxFuture<'a, Result<Option<RemoteMetadata>, SftpError>> {
        Box::pin(async move {
            match self.0.get(path) {
                None => Ok(None),
                Some(Metadata::Present(found)) => Ok(Some(*found)),
                Some(Metadata::Denied) => Err(SftpError::Server("permission denied".into())),
            }
        })
    }

    fn list<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<Vec<RemoteEntry>, SftpError>> {
        unreachable!()
    }
    fn stat<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<RemoteEntry, SftpError>> {
        unreachable!()
    }
    fn canonicalize<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<String, SftpError>> {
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
        _: watch::Sender<TransferProgress>,
        _: watch::Receiver<()>,
    ) -> BoxFuture<'a, Result<u64, SftpError>> {
        unreachable!()
    }
    fn upload<'a>(
        &'a self,
        _: &'a Upload,
        _: watch::Sender<TransferProgress>,
        _: watch::Receiver<()>,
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
        path: &'a str,
    ) -> BoxFuture<'a, Result<Arc<dyn RemoteRead>, SftpError>> {
        Box::pin(async move {
            assert_eq!(path, CONFIG);
            let Some(Metadata::Present(meta)) = self.0.get(path) else {
                panic!("the config was never described");
            };
            Ok(Arc::new(Config(CONFIG_TEXT, *meta)) as Arc<dyn RemoteRead>)
        })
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

/// What the Herdr socket does after it is opened.
enum Socket {
    /// The kernel refuses the connection or the forward fails.
    Refused,
    /// Answers each request with the next reply, then waits.
    Replies(Vec<&'static [u8]>),
    /// Accepts and closes at once, as a stale socket file forwarded over SSH does.
    Eof,
}

struct Conn {
    socket: Socket,
    opened: Mutex<Vec<String>>,
    requests: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl Conn {
    fn new(socket: Socket) -> Arc<Self> {
        Arc::new(Self {
            socket,
            opened: Mutex::default(),
            requests: Arc::default(),
        })
    }
}

impl SshConnection for Conn {
    fn open_streamlocal<'a>(
        &'a self,
        path: &'a str,
    ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>> {
        self.opened.lock().unwrap().push(path.to_owned());
        let result = match &self.socket {
            Socket::Refused => Err(ConnectError::Protocol("connection refused".into())),
            Socket::Eof => {
                let (input, _requests) = mpsc::channel(1);
                let (_outputs, events) = mpsc::channel(1);
                Ok(TerminalStream {
                    input,
                    events,
                    terminator: Box::new(Noop),
                })
            }
            Socket::Replies(replies) => {
                let (input, mut requests) = mpsc::channel(4);
                let (outputs, events) = mpsc::channel(4);
                let seen = Arc::clone(&self.requests);
                let replies = replies.clone();
                tokio::spawn(async move {
                    for reply in replies {
                        let Some(TerminalInput::Data(request)) = requests.recv().await else {
                            return;
                        };
                        seen.lock().unwrap().push(request);
                        if outputs
                            .send(TerminalEvent::Output(reply.to_vec()))
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                    std::future::pending::<()>().await;
                });
                Ok(TerminalStream {
                    input,
                    events,
                    terminator: Box::new(Noop),
                })
            }
        };
        Box::pin(async move { result })
    }

    fn open_shell<'a>(
        &'a self,
        _: TerminalSize,
        _: &'a SessionOptions,
    ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>> {
        unreachable!()
    }
    fn start_forward<'a>(
        &'a self,
        _: &'a Forward,
    ) -> BoxFuture<'a, Result<crate::ports::ForwardHandle, TunnelError>> {
        unreachable!()
    }
    fn open_control<'a>(
        &'a self,
        _: &'a str,
    ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>> {
        unreachable!()
    }
    fn open_sftp(&self) -> BoxFuture<'_, Result<Arc<dyn SftpPort>, ConnectError>> {
        unreachable!()
    }
    fn is_open(&self) -> bool {
        true
    }
    fn closed(&self) -> BoxFuture<'_, ()> {
        Box::pin(std::future::pending())
    }
}

fn env() -> SnapshotEnv {
    SnapshotEnv {
        home: "/home/me".into(),
        uid: 1000,
        runtime_dir: Some("/run/user/1000".into()),
        config_home: "/home/me/.config".into(),
        state_home: "/home/me/.local/state".into(),
    }
}

async fn scan_with(
    tree: BTreeMap<String, Metadata>,
    conn: &Arc<Conn>,
    env: &SnapshotEnv,
) -> Result<HerdrScan, ExecError> {
    let host = HostId::parse("work").unwrap();
    let connection = Arc::clone(conn) as Arc<dyn SshConnection>;
    scan(
        &host,
        &connection,
        &super::super::ExecChannels::new(watch::channel(0).1).opens,
        &Tree(tree),
        env,
    )
    .await
}

fn reason(result: Result<HerdrScan, ExecError>) -> String {
    match result {
        Err(ExecError::Unreachable(reason)) => reason,
        other => panic!("expected an unavailable Herdr state, got {other:?}"),
    }
}

#[tokio::test]
async fn a_missing_socket_is_absent_and_nothing_is_opened() {
    let conn = Conn::new(Socket::Refused);
    assert_eq!(
        scan_with(tree(), &conn, &env()).await.unwrap(),
        HerdrScan::Absent
    );
    let mut without_core = tree();
    without_core.remove("/run/user/1000/herdr-core");
    assert_eq!(
        scan_with(without_core, &conn, &env()).await.unwrap(),
        HerdrScan::Absent
    );
    assert!(conn.opened.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_running_core_lists_its_own_sessions_after_hello_and_list() {
    let conn = Conn::new(Socket::Replies(vec![HELLO_REPLY, LIST_REPLY]));
    let mut files = tree();
    files.insert(SOCKET.into(), socket(1000));
    let HerdrScan::Running { version, sessions } = scan_with(files, &conn, &env()).await.unwrap()
    else {
        panic!("expected a running core");
    };
    assert_eq!(version, "0.1.22");
    let [session] = sessions.as_slice() else {
        panic!("the relayed terminal belongs to its own core");
    };
    assert_eq!(session.key.runtime_id.as_str(), "t7");
    assert_eq!(session.key.instance.as_str(), "herdr:fixture_core");
    assert_eq!(session.created_ms, Some(1234));
    let (_, records) = crate::inventory::herdr::read(HerdrScan::Running { version, sessions });
    let records = records.unwrap();
    let window = &records[0].session.windows[0];
    assert_eq!(window.start_dir.as_deref(), Some("/home/me"));
    assert_eq!(window.current_dir.as_deref(), Some("/srv/active"));
    assert_eq!(*conn.opened.lock().unwrap(), [SOCKET]);
    assert_eq!(
        *conn.requests.lock().unwrap(),
        [HELLO.as_bytes().to_vec(), LIST.as_bytes().to_vec()]
    );
}

#[tokio::test]
async fn an_old_core_reads_needs_update_and_its_terminals_are_not_asked_for() {
    let old: &[u8] = br#"{"jsonrpc":"2.0","id":1,"result":{"generation":1,"version":"0.1.20","framed":false,"core":{"id":"fixture_core"}}}
"#;
    let conn = Conn::new(Socket::Replies(vec![old]));
    let mut files = tree();
    files.insert(SOCKET.into(), socket(1000));
    assert_eq!(
        scan_with(files, &conn, &env()).await.unwrap(),
        HerdrScan::NeedsUpdate {
            version: "0.1.20".into()
        }
    );
    assert_eq!(*conn.requests.lock().unwrap(), [HELLO.as_bytes().to_vec()]);
}

#[tokio::test]
async fn a_core_of_another_generation_says_its_version_and_reads_needs_update() {
    // The request asks for no generation, so such a core answers with its
    // own, in a reply that need not carry the generation 1 fields or may
    // shape them otherwise.
    assert!(!HELLO.contains("generation"));
    let bare: &[u8] = br#"{"jsonrpc":"2.0","id":1,"result":{"generation":2,"version":"0.3.0"}}
"#;
    let reshaped: &[u8] = br#"{"jsonrpc":"2.0","id":1,"result":{"generation":2,"version":"0.3.0","framed":"websocket","core":"core-0","capabilities":["spaces"]}}
"#;
    for other in [bare, reshaped] {
        let conn = Conn::new(Socket::Replies(vec![other]));
        let mut files = tree();
        files.insert(SOCKET.into(), socket(1000));
        assert_eq!(
            scan_with(files, &conn, &env()).await.unwrap(),
            HerdrScan::NeedsUpdate {
                version: "0.3.0".into()
            }
        );
        assert_eq!(*conn.requests.lock().unwrap(), [HELLO.as_bytes().to_vec()]);
    }
}

#[tokio::test]
async fn a_supported_core_that_does_not_name_itself_is_unavailable() {
    let nameless: &[u8] =
        br#"{"jsonrpc":"2.0","id":1,"result":{"generation":1,"version":"0.1.22","framed":false}}
"#;
    let conn = Conn::new(Socket::Replies(vec![nameless]));
    let mut files = tree();
    files.insert(SOCKET.into(), socket(1000));
    assert_eq!(
        reason(scan_with(files, &conn, &env()).await),
        "the Herdr core identity could not be verified"
    );
}

#[tokio::test]
async fn a_stale_socket_is_unavailable_and_says_what_to_do() {
    let mut files = tree();
    files.insert(SOCKET.into(), socket(1000));
    for stale in [Socket::Refused, Socket::Eof] {
        let conn = Conn::new(stale);
        let reason = reason(scan_with(files.clone(), &conn, &env()).await);
        assert!(
            reason.contains("Start core in the Herdr tab, or remove the stale socket"),
            "{reason}"
        );
        assert_eq!(*conn.opened.lock().unwrap(), [SOCKET]);
    }
}

#[tokio::test]
async fn an_unverifiable_socket_or_parent_is_unavailable_and_never_opened() {
    let conn = Conn::new(Socket::Replies(vec![HELLO_REPLY, LIST_REPLY]));
    let mut foreign = tree();
    foreign.insert(SOCKET.into(), socket(1001));
    reason(scan_with(foreign, &conn, &env()).await);
    let mut shared_parent = tree();
    shared_parent.insert(SOCKET.into(), socket(1000));
    shared_parent.insert("/run/user/1000/herdr-core".into(), dir(1000, 0o40_777));
    reason(scan_with(shared_parent, &conn, &env()).await);
    let mut denied = tree();
    denied.insert("/run/user/1000/herdr-core".into(), Metadata::Denied);
    reason(scan_with(denied, &conn, &env()).await);
    assert!(conn.opened.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_explicit_action_is_pinned_only_to_this_accounts_own_socket() {
    // Nothing there yet: a Rescan may start the core there.
    assert_eq!(
        pinned_socket(&SftpFiles(&Tree(tree())), &env())
            .await
            .unwrap(),
        (SOCKET.to_owned(), false, b'\\')
    );
    let mut owned = tree();
    owned.insert(SOCKET.into(), socket(1000));
    assert_eq!(
        pinned_socket(&SftpFiles(&Tree(owned.clone())), &env())
            .await
            .unwrap(),
        (SOCKET.to_owned(), true, b'\\')
    );
    // A symlink could be retargeted after the check, another account's
    // socket is not this core, and a shared parent lets another account
    // swap the socket.
    let mut link = tree();
    link.insert(
        SOCKET.into(),
        Metadata::Present(RemoteMetadata {
            kind: EntryKind::Link,
            mode: Some(0o120_777),
            owner: Some(1000),
            len: None,
            mtime: None,
        }),
    );
    let mut foreign = tree();
    foreign.insert(SOCKET.into(), socket(1001));
    let mut shared = owned.clone();
    shared.insert("/run/user/1000/herdr-core".into(), dir(1000, 0o40_777));
    for files in [link, foreign, shared] {
        assert!(
            pinned_socket(&SftpFiles(&Tree(files)), &env())
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn the_socket_is_found_from_the_runtime_dir_then_run_user_then_the_state_dir() {
    let none = || Conn::new(Socket::Refused);
    // XDG_RUNTIME_DIR wins over everything but the config.
    let mut files = tree();
    files.insert("/custom".into(), dir(1000, 0o40_700));
    files.insert("/custom/herdr-core".into(), dir(1000, 0o40_700));
    files.insert("/custom/herdr-core/default.sock".into(), socket(1000));
    let custom = SnapshotEnv {
        runtime_dir: Some("/custom".into()),
        ..env()
    };
    let conn = none();
    reason(scan_with(files, &conn, &custom).await);
    assert_eq!(
        *conn.opened.lock().unwrap(),
        ["/custom/herdr-core/default.sock"]
    );

    // Without it, /run/user/<uid> is used when that directory exists.
    let bare = SnapshotEnv {
        runtime_dir: None,
        ..env()
    };
    let mut files = tree();
    files.insert(SOCKET.into(), socket(1000));
    let conn = none();
    reason(scan_with(files, &conn, &bare).await);
    assert_eq!(*conn.opened.lock().unwrap(), [SOCKET]);

    // Without that directory, the state dir holds the socket.
    let state = "/home/me/.local/state/herdr-core/default/default.sock";
    let mut files = BTreeMap::from([("/".into(), dir(0, 0o40_755))]);
    for path in [
        "/home",
        "/home/me",
        "/home/me/.local",
        "/home/me/.local/state",
        "/home/me/.local/state/herdr-core",
        "/home/me/.local/state/herdr-core/default",
    ] {
        files.insert(path.into(), dir(1000, 0o40_700));
    }
    files.insert(state.into(), socket(1000));
    let conn = none();
    reason(scan_with(files, &conn, &bare).await);
    assert_eq!(*conn.opened.lock().unwrap(), [state]);
}

#[tokio::test]
async fn a_configured_socket_wins_over_the_runtime_dir() {
    let mut files = tree();
    for path in [
        "/home",
        "/home/me",
        "/home/me/.config",
        "/home/me/.config/herdr-core",
    ] {
        files.insert(path.into(), dir(1000, 0o40_700));
    }
    files.insert(
        CONFIG.into(),
        Metadata::Present(RemoteMetadata {
            kind: EntryKind::File,
            mode: Some(0o100_600),
            owner: Some(1000),
            len: Some(CONFIG_TEXT.len() as u64),
            mtime: None,
        }),
    );
    files.insert("/custom".into(), dir(1000, 0o40_700));
    files.insert("/custom/herdr.sock".into(), socket(1000));
    files.insert(SOCKET.into(), socket(1000));
    let conn = Conn::new(Socket::Refused);
    reason(scan_with(files, &conn, &env()).await);
    assert_eq!(*conn.opened.lock().unwrap(), ["/custom/herdr.sock"]);
}

#[tokio::test]
async fn reads_the_verified_remote_core_layout_without_a_desktop_process() {
    for (reply, expected) in [
        (concat!(r#"{"jsonrpc":"2.0","id":2,"result":{"version":3,"value":{"spaces":[{"id":"mod-only","tabs":[]}]}}}"#, "\n").as_bytes(), Some(vec!["mod-only".into()])),
        (concat!(r#"{"jsonrpc":"2.0","id":2,"result":{"version":4,"value":{"spaces":[]}}}"#, "\n").as_bytes(), Some(vec![])),
        (concat!(r#"{"jsonrpc":"2.0","id":2,"result":{"version":0,"value":null}}"#, "\n").as_bytes(), None),
        (concat!(r#"{"jsonrpc":"2.0","id":2,"result":{"version":5,"value":{"other":[]}}}"#, "\n").as_bytes(), None),
        (concat!(r#"{"jsonrpc":"2.0","id":2,"result":{"version":5,"value":{"spaces":[{}]}}}"#, "\n").as_bytes(), None),
    ] {
        let conn = Conn::new(Socket::Replies(vec![HELLO_REPLY, reply]));
        let mut files = tree();
        files.insert(SOCKET.into(), socket(1000));
        let connection = Arc::clone(&conn) as Arc<dyn SshConnection>;
        let ids = space_ids(&connection, &super::super::ExecChannels::new(watch::channel(0).1).opens, &Tree(files), &env()).await;
        assert_eq!(ids.ok(), expected);
        assert_eq!(*conn.requests.lock().unwrap(), [HELLO.as_bytes().to_vec(), LAYOUT.as_bytes().to_vec()]);
    }
}
