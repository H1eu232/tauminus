// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Attach, create, rename and end by key, against a model of the host's tmux
//! server that answers the exact commands the app sends and evaluates the
//! guard formats in them.
//!
//! The model is the oracle: each expectation below is computed from the
//! server's state before the call, never from what the code under test
//! returned. A second table of interleavings (a restart between the probe and
//! the attach, two attaches at once) checks the invariants: nothing but an
//! explicit create runs `new-session`, a key has at most one client, and a
//! stale key never attaches, renames or ends anything.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::sync::Mutex as StdMutex;

use tauminus_domain::{
    Encoding, HostRef, RuntimeId, RuntimeInstance, SessionKey, SessionName, SessionOptions,
};

use super::tests::{FakeTmux, Sink, Topology, control_stream};
use super::*;
use crate::fakes::{login, prompter};
use crate::host_access::{LoginSource, SshHosts};
use crate::ports::{
    BoxFuture, ControlChannel, Credentials, ForwardHandle, ScriptOutcome, SftpPort, SshConnection,
    SshConnector, TunnelError,
};
use crate::{Connections, LiveKey, SessionConfig};

/// A session of the model.
#[derive(Debug, Clone)]
struct Sess {
    id: u32,
    created: u64,
    name: String,
    /// Panes of each window.
    windows: Vec<u32>,
    /// The `TAUMINUS_SESSION` the session was made with.
    token: Option<String>,
}

/// The host's tmux server, as far as the app can see it.
#[derive(Debug, Clone)]
struct Server {
    running: bool,
    pid: u32,
    start: u64,
    next_id: u32,
    version: String,
    sessions: Vec<Sess>,
    now: u64,
    /// Every name `new-session` made.
    created: Vec<String>,
}

const NO_SERVER: &str = "no server running on /tmp/tmux-1000/default\n";

impl Server {
    fn new(version: &str) -> Self {
        Self {
            running: true,
            pid: 4000,
            start: 1_700_000_000,
            next_id: 0,
            version: version.to_owned(),
            sessions: Vec::new(),
            now: 1_700_000_100,
            created: Vec::new(),
        }
    }

    fn instance(&self) -> RuntimeInstance {
        RuntimeInstance::tmux(self.pid, self.start)
    }

    fn add(&mut self, name: &str, windows: &[u32]) -> Sess {
        self.now += 1;
        let session = Sess {
            id: self.next_id,
            created: self.now,
            name: name.to_owned(),
            windows: windows.to_vec(),
            token: None,
        };
        self.next_id += 1;
        self.sessions.push(session.clone());
        self.created.push(name.to_owned());
        session
    }

    fn key(&self, session: &Sess) -> (SessionKey, u64) {
        (
            SessionKey::new(
                HostRef::Saved(login("db", "db.example").host),
                self.instance(),
                RuntimeId::parse(&format!("${}", session.id)).unwrap(),
            ),
            session.created,
        )
    }

    /// A restart: another pid and start second, no sessions, ids from `$0`.
    fn restart(&mut self) {
        self.pid += 1;
        self.start += 7;
        self.next_id = 0;
        self.sessions.clear();
        self.running = true;
    }

    fn find(&self, target: &str) -> Option<&Sess> {
        let id = target.trim_end_matches(':').strip_prefix('$')?;
        let id: u32 = id.parse().ok()?;
        self.sessions.iter().find(|s| s.id == id)
    }

    /// `#{name}` replaced from the server and, when there is one, a session.
    fn expand(&self, format: &str, session: Option<&Sess>) -> String {
        let mut out = String::new();
        let mut rest = format;
        while let Some(at) = rest.find("#{") {
            out.push_str(&rest[..at]);
            let end = matching(&rest[at + 2..]);
            let name = &rest[at + 2..at + 2 + end];
            out.push_str(&self.variable(name, session));
            rest = &rest[at + 2 + end + 1..];
        }
        out.push_str(rest);
        out
    }

    fn variable(&self, name: &str, session: Option<&Sess>) -> String {
        match name {
            "pid" => self.pid.to_string(),
            "start_time" => self.start.to_string(),
            "version" => self.version.clone(),
            "session_id" => session.map_or_else(String::new, |s| format!("${}", s.id)),
            "session_created" => session.map_or_else(String::new, |s| s.created.to_string()),
            "session_name" => session.map_or_else(String::new, |s| s.name.clone()),
            "window_id" | "window_panes" => String::new(),
            other => panic!("the model does not know #{{{other}}}"),
        }
    }

    /// The truth of a guard: `#{&&:A,B}` and `#{==:A,B}` over the variables.
    fn truth(&self, guard: &str, session: &Sess) -> bool {
        let text = self.eval(guard, session);
        !text.is_empty() && text != "0"
    }

    fn eval(&self, text: &str, session: &Sess) -> String {
        let Some(inner) = text.strip_prefix("#{").and_then(|t| t.strip_suffix('}')) else {
            return text.to_owned();
        };
        if let Some(args) = inner.strip_prefix("&&:") {
            let (a, b) = split_args(args);
            let both = [a, b].iter().all(|x| {
                let v = self.eval(x, session);
                !v.is_empty() && v != "0"
            });
            return if both { "1" } else { "0" }.to_owned();
        }
        if let Some(args) = inner.strip_prefix("==:") {
            let (a, b) = split_args(args);
            let same = self.eval(a, session) == self.eval(b, session);
            return if same { "1" } else { "0" }.to_owned();
        }
        self.variable(inner, Some(session))
    }

    /// Runs the arguments after `tmux`. `Attach` for a command line that
    /// attaches a client.
    fn run(&mut self, args: &[String]) -> Outcome {
        // The client's flags: -u, -C, and -T with its features.
        let mut words = args.iter().map(String::as_str);
        let mut args: Vec<&str> = Vec::new();
        while let Some(word) = words.next() {
            match word {
                "-u" | "-C" => {}
                "-T" => {
                    words.next();
                }
                _ => args.push(word),
            }
        }
        match args.as_slice() {
            ["-V"] => Outcome::exit(0, format!("tmux {}\n", self.version)),
            ["display-message", ..] => self.probe(&args),
            ["new-session", ..] => self.new_session(&args),
            ["list-sessions", "-F", _] => self.list(),
            ["if-shell", "-F", "-t", target, guard, then, otherwise] => {
                self.guarded(target, guard, then, otherwise)
            }
            other => panic!("the model does not know {other:?}"),
        }
    }

    fn probe(&self, args: &[&str]) -> Outcome {
        if !self.running {
            return Outcome::exit(1, NO_SERVER.to_owned());
        }
        // display-message -p -t ID P-FORMAT ; display-message -p V-FORMAT ;
        // list-windows -t ID -F W-FORMAT
        let id = args[3];
        let session = self.find(id);
        let mut out = format!("{}\n", self.expand(args[4], session));
        writeln!(out, "{}", self.expand("V #{version}", None)).unwrap();
        match session {
            None => {
                writeln!(out, "can't find session: {id}").unwrap();
                Outcome::exit(1, out)
            }
            Some(s) => {
                for (n, panes) in s.windows.iter().enumerate() {
                    writeln!(out, "W @{n} {panes}").unwrap();
                }
                Outcome::exit(0, out)
            }
        }
    }

    fn list(&self) -> Outcome {
        // A server with no session exits, so none answers.
        if !self.running || self.sessions.is_empty() {
            return Outcome::exit(1, NO_SERVER.to_owned());
        }
        let mut out = String::new();
        for s in &self.sessions {
            writeln!(
                out,
                "S {} {} ${} {} {}",
                self.pid,
                self.start,
                s.id,
                s.created,
                s.token.as_deref().unwrap_or("")
            )
            .unwrap();
        }
        Outcome::exit(0, out)
    }

    fn new_session(&mut self, args: &[&str]) -> Outcome {
        let arg = |flag: &str| {
            args.iter()
                .position(|a| *a == flag)
                .and_then(|i| args.get(i + 1))
                .copied()
        };
        let name = arg("-s").unwrap_or("0");
        let format = arg("-F").unwrap_or("");
        if !self.running {
            self.restart();
        }
        if self.sessions.iter().any(|s| s.name == name) {
            return Outcome::exit(1, format!("duplicate session: {name}\n"));
        }
        let mut session = self.add(name, &[1]);
        let token = arg("-e")
            .and_then(|e| e.strip_prefix("TAUMINUS_SESSION="))
            .map(str::to_owned);
        if let Some(made) = self.sessions.iter_mut().find(|s| s.id == session.id) {
            made.token.clone_from(&token);
        }
        session.token = token;
        Outcome::exit(0, format!("{}\n", self.expand(format, Some(&session))))
    }

    fn guarded(&mut self, target: &str, guard: &str, then: &str, otherwise: &str) -> Outcome {
        if !self.running {
            return Outcome::exit(1, NO_SERVER.to_owned());
        }
        // tmux evaluates a guard on a session that does not exist as false:
        // the else branch prints, and the target error is not raised.
        let Some(session) = self.find(target).cloned() else {
            assert!(otherwise.contains("MISMATCH"), "{otherwise}");
            return Outcome::Mismatch;
        };
        if !self.truth(guard, &session) {
            assert!(otherwise.contains("MISMATCH"), "{otherwise}");
            return Outcome::Mismatch;
        }
        if then.contains("attach-session") {
            return Outcome::Attach(session);
        }
        if let Some(rest) = then.strip_prefix("rename-session -t ") {
            let name = rest.split('\'').nth(3).expect("the new name, quoted");
            self.sessions
                .iter_mut()
                .find(|s| s.id == session.id)
                .unwrap()
                .name = name.to_owned();
        } else if then.starts_with("kill-session") {
            self.sessions.retain(|s| s.id != session.id);
            if self.sessions.is_empty() {
                self.running = false;
            }
        } else {
            panic!("the model does not know {then:?}");
        }
        Outcome::exit(0, String::new())
    }
}

/// Index of the `}` that closes a `#{` whose text starts at `text`.
fn matching(text: &str) -> usize {
    let mut depth = 1;
    for (i, c) in text.char_indices() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return i;
                }
            }
            _ => {}
        }
    }
    panic!("unbalanced format {text:?}");
}

/// The two arguments of `&&:` or `==:`, split at the comma outside `#{}`.
fn split_args(text: &str) -> (&str, &str) {
    let mut depth = 0;
    for (i, c) in text.char_indices() {
        match c {
            '{' => depth += 1,
            '}' => depth -= 1,
            ',' if depth == 0 => return (&text[..i], &text[i + 1..]),
            _ => {}
        }
    }
    panic!("no comma in {text:?}");
}

#[derive(Debug)]
enum Outcome {
    Exit(i32, String),
    Attach(Sess),
    Mismatch,
}

impl Outcome {
    fn exit(code: i32, text: String) -> Self {
        Self::Exit(code, text)
    }
}

/// What the app asked of the host, as the tmux arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Seen {
    Exec(Vec<String>),
    Control(Vec<String>),
    Pty(Vec<String>),
}

impl Seen {
    fn args(&self) -> &[String] {
        match self {
            Self::Exec(a) | Self::Control(a) | Self::Pty(a) => a,
        }
    }
}

type Hook = Box<dyn FnOnce(&mut Server) + Send>;

#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag is one independent fault of the fake host"
)]
struct HostState {
    server: Server,
    seen: Vec<Seen>,
    /// Runs once, when a client opens and before the server judges its
    /// guard: the moment between the probe and the attach.
    before_attach: Option<Hook>,
    /// Makes the next exec answer with this, whatever was asked.
    garble: Option<(Option<u32>, String)>,
    /// The chunks the next PTY client prints first, whatever the server
    /// judged. The stream then stays open, as a client that runs does.
    pty_says: Option<Vec<Vec<u8>>>,
    /// What a login shell prints on the PTY before the guarded command runs.
    pty_greeting: Option<Vec<u8>>,
    /// How the attach's output reaches the reader: what a full redraw sends
    /// before the acknowledgement, the acknowledgement cut in two, a flood
    /// with none, or silence after one byte.
    pty_stream: PtyStream,
    /// The login shell echoes the command line it was given before it runs.
    pty_echoes_command: bool,
    /// The guard passed and the client drew, then tmux printed this and
    /// ended: attach-session failed after the guard.
    pty_fails_after_guard: Option<String>,
    /// Becomes the next exec's answer once a `new-session` ran: the probe
    /// that follows a create.
    garble_after_create: Option<(Option<u32>, String)>,
    /// The next `new-session` runs and its reply is lost.
    lose_create_reply: bool,
    /// The next exec runs on the server and its reply is lost to a link that
    /// dropped: the channel reports the connection lost.
    lose_next_reply_to_a_dropped_link: bool,
    /// The next changing command runs on the server and its reply never
    /// comes, the channel staying open.
    hold_action_reply: bool,
    /// Opening an exec channel never completes: a request that was not sent.
    stall_open_session: bool,
    /// The lost reply of that create also takes the link down.
    drop_link_with_reply: bool,
    /// The create answers, and every exec channel opened after it stalls: the
    /// probe or the attach that follows is what a revocation interrupts.
    stall_after_create: bool,
    /// Every exec fails as a dropped link does, until cleared.
    fail_execs: bool,
    /// Every client open fails as a dropped link does.
    drop_clients: bool,
    /// The exec after the first client opened answers nonsense.
    garble_next_probe_after_client: bool,
}

#[derive(Clone)]
struct Host(Arc<StdMutex<HostState>>);

impl Host {
    fn new(server: Server) -> Self {
        Self(Arc::new(StdMutex::new(HostState {
            server,
            seen: Vec::new(),
            before_attach: None,
            garble: None,
            pty_says: None,
            pty_greeting: None,
            pty_fails_after_guard: None,
            pty_stream: PtyStream::Plain,
            pty_echoes_command: false,
            garble_after_create: None,
            lose_create_reply: false,
            hold_action_reply: false,
            stall_open_session: false,
            lose_next_reply_to_a_dropped_link: false,
            drop_link_with_reply: false,
            stall_after_create: false,
            fail_execs: false,
            drop_clients: false,
            garble_next_probe_after_client: false,
        })))
    }

    fn state(&self) -> std::sync::MutexGuard<'_, HostState> {
        lock(&self.0)
    }

    fn seen(&self) -> Vec<Seen> {
        self.state().seen.clone()
    }

    /// Whether any command the app ever sent starts a session.
    fn created_any(&self) -> bool {
        self.state()
            .seen
            .iter()
            .any(|s| s.args().iter().any(|a| a == "new-session"))
    }

    fn clients(&self) -> usize {
        self.state()
            .seen
            .iter()
            .filter(|s| matches!(s, Seen::Control(_) | Seen::Pty(_)))
            .count()
    }
}

/// Undoes `sh_quote`: single-quoted runs, `"c"` for a quote character, and a
/// backslash before one character.
fn words(command: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut word = String::new();
    let mut started = false;
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            ' ' => {
                if started {
                    out.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            '\'' => {
                started = true;
                for c in chars.by_ref() {
                    if c == '\'' {
                        break;
                    }
                    word.push(c);
                }
            }
            '"' => {
                started = true;
                for c in chars.by_ref() {
                    if c == '"' {
                        break;
                    }
                    word.push(c);
                }
            }
            '\\' => {
                started = true;
                word.push(chars.next().expect("a character after the backslash"));
            }
            c => {
                started = true;
                word.push(c);
            }
        }
    }
    if started {
        out.push(word);
    }
    out
}

/// What reaches the reader of a PTY attach in the shape the test chose.
/// The outer shell writes where tmux's output begins, right before it runs
/// tmux, when the command asks.
fn write_start(to_app: &mpsc::Sender<TerminalEvent>, options: &SessionOptions, args: &[String]) {
    if options
        .command
        .as_deref()
        .is_some_and(|c| c.contains("tauminus-start"))
    {
        let nonce = nonce_of(args).expect("a pty attach carries its nonce");
        to_app
            .try_send(TerminalEvent::Output(
                format!("\x1b]777;tauminus-start;{nonce}\x07").into_bytes(),
            ))
            .unwrap();
    }
}

/// The client's redraw, between synchronized-output marks with `sync`.
fn draw(to_app: &mpsc::Sender<TerminalEvent>, stream: PtyStream, sync: bool) {
    let mut first = Vec::new();
    if sync {
        first.extend_from_slice(b"[?2026h");
    }
    first.extend_from_slice(b"[?1049h[H");
    to_app.try_send(TerminalEvent::Output(first)).unwrap();
    if let PtyStream::Redraw(total) | PtyStream::Flood(total) | PtyStream::RedrawAfterAck(total) =
        stream
    {
        let mut left = total;
        while left > 0 {
            let chunk = left.min(512 * 1024);
            to_app
                .try_send(TerminalEvent::Output(vec![b'x'; chunk]))
                .unwrap();
            left -= chunk;
        }
    }
    if sync {
        to_app
            .try_send(TerminalEvent::Output(b"[?2026l".to_vec()))
            .unwrap();
    }
}

fn send_acknowledgement(stream: PtyStream, ack: Vec<u8>, to_app: &mpsc::Sender<TerminalEvent>) {
    match stream {
        PtyStream::Flood(_) | PtyStream::Silent => {}
        PtyStream::SplitAck => {
            let (a, b) = ack.split_at(ack.len() / 2);
            to_app.try_send(TerminalEvent::Output(a.to_vec())).unwrap();
            to_app.try_send(TerminalEvent::Output(b.to_vec())).unwrap();
        }
        PtyStream::Slow(ms) => {
            let late = to_app.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(ms)).await;
                let _ = late.send(TerminalEvent::Output(ack)).await;
            });
        }
        PtyStream::Lost => to_app.try_send(TerminalEvent::Lost).unwrap(),
        PtyStream::Plain | PtyStream::Redraw(_) | PtyStream::RedrawAfterAck(_) => {
            to_app.try_send(TerminalEvent::Output(ack)).unwrap();
        }
    }
}

/// The nonce a guarded pty command carries, joined from its two parts as the
/// server's shell joins them.
fn nonce_of(args: &[String]) -> Option<String> {
    args.iter().find_map(|a| {
        let part = |name: &str| {
            let start = a.find(&format!("{name}="))? + name.len() + 1;
            let hex: String = a[start..]
                .chars()
                .take_while(char::is_ascii_hexdigit)
                .collect();
            (!hex.is_empty()).then_some(hex)
        };
        Some(format!("{}{}", part("A")?, part("B")?))
    })
}

/// The shape of the bytes of a PTY attach, ahead of the acknowledgement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PtyStream {
    Plain,
    /// This many bytes of redraw come first, in chunks.
    Redraw(usize),
    /// The acknowledgement first, then the redraw of this many bytes: tmux
    /// deferred it while what it queued before went out.
    RedrawAfterAck(usize),
    /// The acknowledgement arrives in two chunks.
    SplitAck,
    /// This many bytes and no acknowledgement ever, the channel staying open.
    Flood(usize),
    /// One byte, then nothing.
    Silent,
    /// The acknowledgement after this long.
    Slow(u64),
    /// The link drops before the acknowledgement.
    Lost,
}

/// The tmux arguments in a command the app built: the words after the script.
fn tmux_args(command: &str) -> Vec<String> {
    let words = words(command);
    let script = words
        .iter()
        .position(|w| w.starts_with("uid=$(id -u)") || w.starts_with("exec tmux -L default"))
        .unwrap_or_else(|| panic!("no tmux script in {command}"));
    words[script + 2..].to_vec()
}

struct ExecChannel(Host, StdMutex<Option<String>>);

impl ControlChannel for ExecChannel {
    fn exec(&self, command: String) -> BoxFuture<'_, Result<(), ConnectError>> {
        *lock(&self.1) = Some(command);
        Box::pin(async { Ok(()) })
    }

    fn stream(self: Box<Self>) -> TerminalStream {
        let command = lock(&self.1).take().unwrap_or_default();
        let args = tmux_args(&command);
        let (code, text) = {
            let mut state = self.0.state();
            state.seen.push(Seen::Exec(args.clone()));
            if let Some(garbled) = state.garble.take() {
                (garbled.0, garbled.1)
            } else {
                let answer = match state.server.run(&args) {
                    Outcome::Exit(code, text) => (Some(u32::try_from(code).unwrap()), text),
                    Outcome::Mismatch => (Some(0), "MISMATCH\n".to_owned()),
                    other @ Outcome::Attach(_) => panic!("an exec channel got {other:?}"),
                };
                if args.first().is_some_and(|a| a == "new-session") {
                    state.garble = state.garble_after_create.take();
                    if std::mem::take(&mut state.stall_after_create) {
                        state.stall_open_session = true;
                    }
                }
                if args.first().is_some_and(|a| a == "new-session")
                    && std::mem::take(&mut state.lose_create_reply)
                {
                    if std::mem::take(&mut state.drop_link_with_reply) {
                        state.fail_execs = true;
                    }
                    (Some(255), String::new())
                } else {
                    answer
                }
            }
        };
        // Only a command that changes something loses its reply.
        let lost = args
            .first()
            .is_some_and(|a| a == "new-session" || a == "if-shell")
            && std::mem::take(&mut self.0.state().lose_next_reply_to_a_dropped_link);
        let (to_app, events) = mpsc::channel(8);
        let (input, _inputs) = mpsc::channel(1);
        let held = args
            .first()
            .is_some_and(|a| a == "new-session" || a == "if-shell")
            && std::mem::take(&mut self.0.state().hold_action_reply);
        if held {
            // The command ran above. The reply never comes, and the channel
            // stays open: only a revocation ends the wait.
            let (input, _inputs) = mpsc::channel(1);
            let (keep, events) = mpsc::channel(1);
            tokio::spawn(async move {
                let _keep = keep;
                std::future::pending::<()>().await;
            });
            return TerminalStream {
                input,
                events,
                terminator: Box::new(Ended),
            };
        }
        if lost {
            // The command ran above. The link drops before any reply.
            to_app.try_send(TerminalEvent::Lost).unwrap();
            return TerminalStream {
                input,
                events,
                terminator: Box::new(Ended),
            };
        }
        to_app
            .try_send(TerminalEvent::Output(text.into_bytes()))
            .unwrap();
        to_app.try_send(TerminalEvent::Exited { code }).unwrap();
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

/// A PTY client the fake can end.
struct PtyEnd(Arc<AtomicBool>);

impl Terminator for PtyEnd {
    fn terminate(&self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

impl SshConnection for Host {
    fn open_shell<'a>(
        &'a self,
        _size: TerminalSize,
        options: &'a SessionOptions,
    ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>> {
        let args = tmux_args(options.command.as_deref().expect("an attach command"));
        Box::pin(async move {
            if self.state().drop_clients {
                return Err(ConnectError::Cancelled);
            }
            let outcome = self.client(Seen::Pty(args.clone()), &args);
            let forced = self.state().pty_says.take();
            let mut greeting = self.state().pty_greeting.take();
            if std::mem::take(&mut self.state().pty_echoes_command) {
                greeting
                    .get_or_insert_with(Vec::new)
                    .extend_from_slice(args.join(" ").as_bytes());
            }
            let (to_app, events) = mpsc::channel(64);
            if let Some(greeting) = greeting {
                to_app.try_send(TerminalEvent::Output(greeting)).unwrap();
            }
            let (input, mut inputs) = mpsc::channel(8);
            tokio::spawn(async move { while inputs.recv().await.is_some() {} });
            let held = match outcome {
                _ if forced.is_some() => {
                    for chunk in forced.unwrap_or_default() {
                        to_app.try_send(TerminalEvent::Output(chunk)).unwrap();
                    }
                    // What it printed is all there is: the client ends.
                    to_app
                        .try_send(TerminalEvent::Exited { code: Some(0) })
                        .unwrap();
                    Some(())
                }
                Outcome::Attach(_) => {
                    let stream = self.state().pty_stream;
                    write_start(&to_app, options, &args);
                    // A client with the sync feature gets its redraw between
                    // synchronized-output marks, as tmux 3.2 and later write.
                    let sync = args
                        .windows(2)
                        .any(|w| w[0] == "-T" && w[1].split([',', ':']).any(|f| f == "sync"));
                    // The client draws, and the queue goes on to write the
                    // acknowledgement of this attempt; a redraw tmux deferred
                    // comes after it.
                    let after_ack = matches!(stream, PtyStream::RedrawAfterAck(_));
                    if !after_ack {
                        draw(&to_app, stream, sync);
                    }
                    if let Some(text) = self.state().pty_fails_after_guard.take() {
                        // tmux says why and ends: no acknowledgement follows.
                        to_app
                            .try_send(TerminalEvent::Output(text.into_bytes()))
                            .unwrap();
                        to_app
                            .try_send(TerminalEvent::Exited { code: Some(1) })
                            .unwrap();
                        Some(())
                    } else {
                        let nonce = nonce_of(&args).expect("a pty attach carries its nonce");
                        let ack = format!("\x1b]777;tauminus-ack;{nonce}\x07").into_bytes();
                        send_acknowledgement(stream, ack, &to_app);
                        if after_ack {
                            draw(&to_app, stream, sync);
                        }
                        // The client stays attached: keep the sender alive.
                        tokio::spawn(async move {
                            let _keep = to_app;
                            std::future::pending::<()>().await;
                        });
                        None
                    }
                }
                Outcome::Mismatch => {
                    let nonce = nonce_of(&args).expect("a pty attach carries its nonce");
                    to_app
                        .try_send(TerminalEvent::Output(
                            format!("MISMATCH {nonce}\r\n").into_bytes(),
                        ))
                        .unwrap();
                    to_app
                        .try_send(TerminalEvent::Exited { code: Some(0) })
                        .unwrap();
                    Some(())
                }
                Outcome::Exit(code, text) => {
                    to_app
                        .try_send(TerminalEvent::Output(text.into_bytes()))
                        .unwrap();
                    to_app
                        .try_send(TerminalEvent::Exited {
                            code: u32::try_from(code).ok(),
                        })
                        .unwrap();
                    Some(())
                }
            };
            let _ = held;
            Ok(TerminalStream {
                input,
                events,
                terminator: Box::new(PtyEnd(Arc::default())),
            })
        })
    }

    fn open_control<'a>(
        &'a self,
        command: &'a str,
    ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>> {
        let args = tmux_args(command);
        Box::pin(async move {
            if self.state().drop_clients {
                return Err(ConnectError::Cancelled);
            }
            let outcome = self.client(Seen::Control(args.clone()), &args);
            let (version, windows) = {
                let state = self.state();
                let windows: Vec<String> = match &outcome {
                    Outcome::Attach(s) => s
                        .windows
                        .iter()
                        .enumerate()
                        .map(|(n, panes)| format!("@{n} %{n} {panes} w{n}"))
                        .collect(),
                    _ => Vec::new(),
                };
                (state.server.version.clone(), windows)
            };
            let windows: Vec<&str> = windows.iter().map(String::as_str).collect();
            let tmux = FakeTmux::new(&version, &windows);
            match outcome {
                Outcome::Attach(_) => tmux.state().guarded = Some(true),
                Outcome::Mismatch => tmux.state().guarded = Some(false),
                Outcome::Exit(..) => tmux.state().absent = true,
            }
            Ok(control_stream(&tmux))
        })
    }

    fn open_session(&self) -> BoxFuture<'_, Result<Box<dyn ControlChannel>, ConnectError>> {
        let host = self.clone();
        Box::pin(async move {
            if host.state().fail_execs {
                return Err(ConnectError::Cancelled);
            }
            if host.state().stall_open_session {
                std::future::pending::<()>().await;
            }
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
        Box::pin(async { Err(ConnectError::Cancelled) })
    }

    fn is_open(&self) -> bool {
        true
    }

    fn closed(&self) -> BoxFuture<'_, ()> {
        Box::pin(std::future::pending())
    }
}

impl Host {
    /// A client opens: the hook runs, then the server judges the guard.
    fn client(&self, seen: Seen, args: &[String]) -> Outcome {
        let mut state = self.state();
        state.seen.push(seen);
        if let Some(hook) = state.before_attach.take() {
            hook(&mut state.server);
        }
        if std::mem::take(&mut state.garble_next_probe_after_client) {
            state.garble = Some((Some(0), "nonsense\n".to_owned()));
        }
        state.server.run(args)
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
    topology: Topology,
}

fn rig(server: Server) -> Rig {
    let host = Host::new(server);
    let sessions = Arc::new(SessionManager::new(SessionConfig::default()));
    let connections = Arc::new(Connections::new(Arc::new(Connector(host.clone()))));
    Rig {
        access: SshHosts::new(Arc::new(NoLogins), Arc::clone(&connections)),
        tmuxes: TmuxSessions::new(Arc::clone(&sessions)),
        connections,
        sessions,
        login: login("db", "db.example"),
        topology: Topology::default(),
        host,
    }
}

impl Rig {
    fn server(&self) -> Server {
        self.host.state().server.clone()
    }

    async fn attach(&self, key: &SessionKey, witness: Option<u64>) -> Result<Attached, TmuxError> {
        self.attach_as(&self.login, key, witness).await
    }

    async fn attach_as(
        &self,
        login: &Login,
        key: &SessionKey,
        witness: Option<u64>,
    ) -> Result<Attached, TmuxError> {
        self.attach_into(login, key, witness, Sink::default()).await
    }

    async fn attach_into(
        &self,
        login: &Login,
        key: &SessionKey,
        witness: Option<u64>,
        sink: Sink,
    ) -> Result<Attached, TmuxError> {
        let dial = self.connections.reserve_dial(&login.host).await.unwrap();
        self.tmuxes
            .attach(
                dial,
                login,
                AttachRequest {
                    key: key.clone(),
                    witness,
                    size: TerminalSize::new(100, 30).unwrap(),
                },
                prompter(),
                self.topology.clone(),
                sink,
                &self.access,
            )
            .await
    }

    async fn create(&self, name: &str, folder: Option<&str>) -> Result<Attached, TmuxError> {
        self.create_with(name, folder, "0123456789abcdef0123456789abcdef")
            .await
    }

    async fn create_with(
        &self,
        name: &str,
        folder: Option<&str>,
        token: &str,
    ) -> Result<Attached, TmuxError> {
        let dial = self
            .connections
            .reserve_dial(&self.login.host)
            .await
            .unwrap();
        self.tmuxes
            .create(
                dial,
                &self.login,
                &SessionName::parse(name).unwrap(),
                folder,
                token,
                TerminalSize::new(100, 30).unwrap(),
                prompter(),
                self.topology.clone(),
                Sink::default(),
                &self.access,
                &CreateProgress::default(),
            )
            .await
    }

    async fn rename(&self, key: &SessionKey, witness: u64, name: &str) -> Result<(), TmuxError> {
        let dial = self
            .connections
            .reserve_dial(&self.login.host)
            .await
            .unwrap();
        self.tmuxes
            .rename(
                dial,
                &self.login,
                key,
                witness,
                SessionName::parse(name).unwrap(),
                prompter(),
                &self.access,
            )
            .await
    }

    async fn end(&self, key: &SessionKey, witness: u64) -> Result<EndOutcome, TmuxError> {
        let dial = self
            .connections
            .reserve_dial(&self.login.host)
            .await
            .unwrap();
        self.tmuxes
            .end(dial, &self.login, key, witness, prompter(), &self.access)
            .await
    }

    /// Ends the client an attach opened.
    fn close(&self, attached: &Attached) {
        match &attached.how {
            AttachedHow::Control(opened) => self.tmuxes.retire(opened.control),
            AttachedHow::Pty(session) => self.sessions.close(*session).unwrap(),
        }
    }
}

fn is_control(attached: &Attached) -> bool {
    matches!(attached.how, AttachedHow::Control(_))
}

fn changed(result: &Result<Attached, TmuxError>) -> Option<Change> {
    match result {
        Err(TmuxError::Changed(change)) => Some(*change),
        _ => None,
    }
}

#[tokio::test]
async fn a_session_whose_windows_hold_one_pane_attaches_through_control_mode() {
    let mut server = Server::new("3.4");
    let session = server.add("work", &[1, 1, 1]);
    let (key, witness) = server.key(&session);
    let rig = rig(server);
    let attached = rig.attach(&key, Some(witness)).await.unwrap();
    let AttachedHow::Control(opened) = &attached.how else {
        panic!("{attached:?}");
    };
    assert_eq!(opened.windows.len(), 3);
    assert_eq!(
        (attached.key.clone(), attached.witness),
        (key.clone(), witness)
    );
    assert!(rig.tmuxes.is_open(&key));
    // One probe, then one control client whose command carries the guard.
    let seen = rig.host.seen();
    assert!(matches!(&seen[0], Seen::Exec(a) if a[0] == "display-message"));
    let Seen::Control(args) = &seen[1] else {
        panic!("{seen:?}");
    };
    assert_eq!(&args[..2], ["-u", "-C"]);
    assert_eq!(&args[2..5], ["if-shell", "-F", "-t"]);
    assert_eq!(args[5], "$0:");
    assert_eq!(args[7], "attach-session -t '$0'");
    assert!(!rig.host.created_any());
}

#[tokio::test]
async fn a_session_with_a_split_window_an_old_tmux_or_another_character_set_uses_the_pty() {
    let cases: [(&str, &[u32], Encoding); 5] = [
        ("3.4", &[1, 2], Encoding::Utf8),
        ("3.4", &[2], Encoding::Utf8),
        ("3.1c", &[1], Encoding::Utf8),
        ("3.4", &[1, 1], Encoding::parse("euc-kr").unwrap()),
        ("3.2", &[3, 1, 1], Encoding::Utf8),
    ];
    for (version, windows, encoding) in cases {
        let mut server = Server::new(version);
        let session = server.add("work", windows);
        let (key, witness) = server.key(&session);
        let rig = rig(server);
        let mut login = rig.login.clone();
        login.target.session.encoding = encoding;
        let attached = rig.attach_as(&login, &key, Some(witness)).await.unwrap();
        assert!(!is_control(&attached), "{version} {windows:?}");
        let seen = rig.host.seen();
        let Seen::Pty(args) = seen.last().unwrap() else {
            panic!("{seen:?}");
        };
        // tmux's own client: no -C, -u only on a UTF-8 host, never -d.
        assert!(!args.contains(&"-C".to_owned()));
        assert_eq!(args.contains(&"-u".to_owned()), encoding == Encoding::Utf8);
        assert!(!args.contains(&"-d".to_owned()));
        // The sync feature, which marks where the redraw ends, from 3.2 on.
        let sync = args.windows(2).any(|w| w[0] == "-T" && w[1] == "sync");
        assert_eq!(sync, version != "3.1c", "{version}");
        assert!(!rig.host.created_any());
    }
}

/// Acknowledges what the view got, as xterm does, until the first screen is
/// marked or two seconds passed.
async fn until_drawn(rig: &Rig, attached: &Attached, sink: &Sink) {
    let AttachedHow::Pty(id) = attached.how else {
        unreachable!("not a control client");
    };
    let mut acknowledged = 0;
    for _ in 0..400 {
        if !sink.drawn().is_empty() {
            return;
        }
        let shown = sink.bytes().len();
        if shown > acknowledged {
            let _ = rig.sessions.acknowledge(id, shown - acknowledged);
            acknowledged = shown;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn tmuxs_own_client_marks_its_first_screen_where_the_redraw_ends_after_the_acknowledgement() {
    // tmux deferred the redraw: it comes after the acknowledgement, large.
    for total in [20 * 1024, 300 * 1024] {
        let (rig, key, witness) = pty_rig();
        rig.host.state().pty_stream = PtyStream::RedrawAfterAck(total);
        let sink = Sink::default();
        let attached = rig
            .attach_into(&rig.login, &key, Some(witness), sink.clone())
            .await
            .unwrap();
        until_drawn(&rig, &attached, &sink).await;
        let drawn = sink.drawn();
        assert_eq!(drawn.len(), 1, "{total}: {drawn:?}");
        // The mark is right after the redraw's end, with all of it before.
        let screen = &sink.bytes()[..drawn[0]];
        assert!(screen.ends_with(b"\x1b[?2026l"), "{total}");
        let redrawn: usize = screen.iter().map(|b| usize::from(*b == b'x')).sum();
        assert_eq!(redrawn, total);
    }
}

#[tokio::test]
async fn a_synchronized_pair_in_the_logins_banner_is_not_the_redraws_end() {
    // The login's shell prints a banner with a synchronized pair of its own
    // before tmux runs; tmux's redraw comes after the acknowledgement.
    let total = 20 * 1024;
    let (rig, key, witness) = pty_rig();
    rig.host.state().pty_greeting = Some(b"\x1b[?2026hWelcome\x1b[?2026l\r\n".to_vec());
    rig.host.state().pty_stream = PtyStream::RedrawAfterAck(total);
    let sink = Sink::default();
    let attached = rig
        .attach_into(&rig.login, &key, Some(witness), sink.clone())
        .await
        .unwrap();
    assert!(attached.first_screen_mark);
    until_drawn(&rig, &attached, &sink).await;
    let drawn = sink.drawn();
    assert_eq!(drawn.len(), 1, "{drawn:?}");
    let bytes = sink.bytes();
    // The mark follows tmux's whole redraw, not the banner's pair.
    let screen = &bytes[..drawn[0]];
    assert!(screen.starts_with(b"\x1b[?2026hWelcome"));
    let redrawn: usize = screen.iter().map(|b| usize::from(*b == b'x')).sum();
    assert_eq!(redrawn, total);
    // Neither marker is shown.
    let text = String::from_utf8_lossy(&bytes);
    assert!(!text.contains("tauminus-start") && !text.contains("tauminus-ack"));
}

#[tokio::test]
async fn an_old_tmux_client_marks_no_first_screen() {
    let mut server = Server::new("3.1c");
    let session = server.add("work", &[1]);
    let (key, witness) = server.key(&session);
    let rig = rig(server);
    let sink = Sink::default();
    let attached = rig
        .attach_into(&rig.login, &key, Some(witness), sink.clone())
        .await
        .unwrap();
    assert!(!is_control(&attached));
    // The view is told: a pane waiting for a fresh screen asks the person.
    assert!(!attached.first_screen_mark);
    until_drawn(&rig, &attached, &sink).await;
    // tmux before 3.2 says nowhere where its redraw ends: nothing is taken
    // for its end.
    assert_ne!(sink.bytes().len(), 0);
    assert_eq!(sink.drawn(), Vec::<usize>::new());
}

/// A session with a split window, so the attach takes tmux's own client.
fn pty_rig() -> (Rig, SessionKey, u64) {
    let mut server = Server::new("3.4");
    let session = server.add("work", &[1, 2]);
    let (key, witness) = server.key(&session);
    (rig(server), key, witness)
}

#[tokio::test]
async fn a_failed_attach_is_classified_by_what_the_host_says_after_it() {
    use Change::{Gone, InstanceChanged, NotRunning};
    type Break = Box<dyn Fn(&Rig)>;
    // Each case breaks something between the probe and the client, on the pty
    // path (a split window) and on the control path.
    let cases: Vec<(&str, Break, Option<Change>)> = vec![
        (
            "the server is gone",
            Box::new(|r| r.host.state().before_attach = Some(Box::new(|s| s.running = false))),
            Some(NotRunning),
        ),
        (
            "the session ended",
            Box::new(|r| r.host.state().before_attach = Some(Box::new(|s| s.sessions.clear()))),
            Some(Gone),
        ),
        (
            "another server answers",
            Box::new(|r| r.host.state().before_attach = Some(Box::new(Server::restart))),
            Some(InstanceChanged),
        ),
        (
            "the client prints a diagnostic and the session is still there",
            Box::new(|r| {
                r.host.state().pty_says = Some(vec![b"server exited unexpectedly\n".to_vec()]);
            }),
            None,
        ),
        (
            "the client fails and the check after it cannot be read",
            Box::new(|r| {
                r.host.state().before_attach = Some(Box::new(|s| s.running = false));
                r.host.state().garble_next_probe_after_client = true;
            }),
            None,
        ),
    ];
    for (point, break_it, expected) in cases {
        for panes in [&[1_u32, 2][..], &[1][..]] {
            // A one-pane window attaches in control mode, where only a
            // vanished server shows (the model gives no diagnostic text).
            if panes.len() == 1 && !matches!(expected, Some(NotRunning | Gone | InstanceChanged)) {
                continue;
            }
            let mut server = Server::new("3.4");
            let session = server.add("work", panes);
            let (key, witness) = server.key(&session);
            let rig = rig(server);
            break_it(&rig);
            let result = rig.attach(&key, Some(witness)).await;
            match (&expected, &result) {
                (Some(want), Err(TmuxError::Changed(got))) => {
                    assert_eq!(
                        std::mem::discriminant(want),
                        std::mem::discriminant(got),
                        "{point} {panes:?} {result:?}"
                    );
                }
                (None, Err(TmuxError::AttachUnavailable(_))) => {}
                _ => panic!("{point} {panes:?}: {result:?}"),
            }
            assert!(
                !rig.tmuxes.is_open(&key),
                "{point}: the key is free for a retry"
            );
        }
    }
}

/// What a login shell may print before the guarded command runs, including
/// what imitates the old escape-sequence confirmation.
const GREETINGS: [&[u8]; 5] = [
    b"Welcome to db.example\r\n",
    b"\x1b[1;32mWelcome\x1b[0m to db.example\r\n",
    b"\x1b[?1049h\x1b[H",
    b"\x1b]0;db\x07\x1b[2J",
    b"TAUMINUS-ATTACH 0000000000000000\r\n",
];

#[tokio::test]
async fn a_greeting_is_never_the_acknowledgement_so_a_vanished_server_is_still_rechecked() {
    for greeting in GREETINGS {
        let (rig, key, witness) = pty_rig();
        // The server is gone after the probe, behind the greeting.
        rig.host.state().pty_greeting = Some(greeting.to_vec());
        rig.host.state().before_attach = Some(Box::new(|s| s.running = false));
        let result = rig.attach(&key, Some(witness)).await;
        // The failure recheck ran: the cause is named, and New session is offered.
        assert!(
            matches!(result, Err(TmuxError::Changed(Change::NotRunning))),
            "{greeting:?}: {result:?}"
        );
        assert!(!rig.tmuxes.is_open(&key), "{greeting:?}");
    }
}

#[tokio::test]
async fn a_real_attach_behind_a_greeting_still_attaches_and_shows_the_greeting() {
    for greeting in GREETINGS {
        let (rig, key, witness) = pty_rig();
        rig.host.state().pty_greeting = Some(greeting.to_vec());
        let attached = rig.attach(&key, Some(witness)).await.unwrap();
        assert!(!is_control(&attached), "{greeting:?}");
        assert!(rig.tmuxes.is_open(&key));
    }
}

#[tokio::test]
async fn a_greeting_that_says_mismatch_or_echoes_the_command_changes_nothing() {
    for greeting in [
        &b"MISMATCH\r\n"[..],
        b"MISMATCH 00000000000000000000000000000000\r\n",
        b"MISMATCH is not a word of ours\r\n",
    ] {
        // A real attach behind it still attaches.
        let (rig, key, witness) = pty_rig();
        rig.host.state().pty_greeting = Some(greeting.to_vec());
        let attached = rig.attach(&key, Some(witness)).await.unwrap();
        assert!(!is_control(&attached), "{greeting:?}");
        // A vanished server behind it is named for what it is.
        let (rig, key, witness) = pty_rig();
        rig.host.state().pty_greeting = Some(greeting.to_vec());
        rig.host.state().before_attach = Some(Box::new(|s| s.running = false));
        let result = rig.attach(&key, Some(witness)).await;
        assert!(
            matches!(result, Err(TmuxError::Changed(Change::NotRunning))),
            "{greeting:?}: {result:?}"
        );
    }
}

#[tokio::test]
async fn the_echo_of_the_command_line_is_not_the_acknowledgement() {
    // A shell that echoes what it was given shows the parts of the nonce, not
    // the text a reader waits for: the command line holds no such text.
    let (rig, key, witness) = pty_rig();
    rig.host.state().pty_echoes_command = true;
    rig.host.state().before_attach = Some(Box::new(|s| s.running = false));
    let result = rig.attach(&key, Some(witness)).await;
    assert!(
        matches!(result, Err(TmuxError::Changed(Change::NotRunning))),
        "{result:?}"
    );
    let command = rig
        .host
        .seen()
        .iter()
        .find_map(|s| match s {
            Seen::Pty(args) => Some(args.join(" ")),
            _ => None,
        })
        .unwrap();
    assert!(!command.contains("tauminus-ack;0") && !command.contains("MISMATCH 0"));
    // And with the server there, the echo is shown and the attach registers.
    let (rig, key, witness) = pty_rig();
    rig.host.state().pty_echoes_command = true;
    assert!(rig.attach(&key, Some(witness)).await.is_ok());
}

#[tokio::test]
async fn an_attach_that_fails_after_the_guard_passed_is_never_acknowledged() {
    let (rig, key, witness) = pty_rig();
    rig.host.state().pty_fails_after_guard = Some("no sessions\r\n".to_owned());
    let result = rig.attach(&key, Some(witness)).await;
    // The queue stopped before the acknowledgement. The host still has the
    // session, so nothing is proved: the plain failure, Try again only.
    assert!(
        matches!(result, Err(TmuxError::AttachUnavailable(_))),
        "{result:?}"
    );
    assert!(!rig.tmuxes.is_open(&key));
}

#[tokio::test]
async fn a_full_redraw_before_the_acknowledgement_is_no_sign_of_failure() {
    // A filled split session: much more than 16 KiB, and more than 1 MiB,
    // comes before the process that writes the acknowledgement.
    for before in [20 * 1024, 300 * 1024, 1_500_000] {
        let (rig, key, witness) = pty_rig();
        rig.host.state().pty_stream = PtyStream::Redraw(before);
        let sink = Sink::default();
        let attached = rig
            .attach_into(&rig.login, &key, Some(witness), sink.clone())
            .await
            .unwrap_or_else(|e| panic!("{before} bytes first: {e:?}"));
        assert!(!is_control(&attached));
        // Everything that came first reaches the terminal, and the marker does not.
        until_len(&sink, before).await;
        let shown = sink.bytes();
        assert!(shown.len() >= before, "{before}: {}", shown.len());
        assert!(!String::from_utf8_lossy(&shown).contains("tauminus-ack"));
        assert_eq!(
            shown
                .iter()
                .copied()
                .map(usize::from)
                .filter(|b| *b == usize::from(b'x'))
                .count(),
            before
        );
        // The first screen is marked once, where tmux ended the redraw.
        until_drawn(&rig, &attached, &sink).await;
        let drawn = sink.drawn();
        assert_eq!(drawn.len(), 1, "{before}: {drawn:?}");
        assert!(drawn[0] >= before, "{before}: {drawn:?}");
        assert!(sink.bytes()[..drawn[0]].ends_with(b"\x1b[?2026l"));
    }
}

#[test]
fn the_redraws_end_is_found_however_the_stream_is_cut() {
    for (start, end) in [
        (&b"\x1b[?2026h"[..], &b"\x1b[?2026l"[..]),
        (b"\x1bP=1s\x1b\\", b"\x1bP=2s\x1b\\"),
    ] {
        // An end before any start is not the redraw's.
        let mut stream = b"greeting".to_vec();
        stream.extend_from_slice(end);
        stream.extend_from_slice(start);
        stream.extend_from_slice(b"screen");
        stream.extend_from_slice(end);
        let at = stream.len();
        stream.extend_from_slice(b"after");
        stream.extend_from_slice(end);
        for cut in 1..stream.len() {
            let mut finder = attach::RedrawEnd::default();
            let (a, b) = stream.split_at(cut);
            let found = finder
                .feed(a)
                .or_else(|| finder.feed(b).map(|end| cut + end));
            assert_eq!(found, Some(at), "cut at {cut}");
        }
    }
}

/// Waits until the sink has at least `bytes` of output.
async fn until_len(sink: &Sink, bytes: usize) {
    for _ in 0..400 {
        if sink.bytes().len() >= bytes {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("the view never got {bytes} bytes");
}

#[tokio::test]
async fn an_acknowledgement_cut_across_two_chunks_is_found() {
    let (rig, key, witness) = pty_rig();
    rig.host.state().pty_stream = PtyStream::SplitAck;
    let sink = Sink::default();
    let attached = rig
        .attach_into(&rig.login, &key, Some(witness), sink.clone())
        .await
        .unwrap();
    assert!(!is_control(&attached));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!String::from_utf8_lossy(&sink.bytes()).contains("tauminus-ack"));
    // Every other cut of the marker, byte by byte, is found too.
    for cut in 1..60 {
        let nonce = "0123456789abcdef0123456789abcdef";
        let marker = format!("\x1b]777;tauminus-ack;{nonce}\x07").into_bytes();
        let cut = cut.min(marker.len() - 1);
        let (events_tx, events) = mpsc::channel(8);
        let (input, _input_rx) = mpsc::channel(1);
        let held = [&b"greeting\r\n"[..], &marker[..cut]].concat();
        events_tx.send(TerminalEvent::Output(held)).await.unwrap();
        events_tx
            .send(TerminalEvent::Output(marker[cut..].to_vec()))
            .await
            .unwrap();
        events_tx
            .send(TerminalEvent::Output(b"drawn".to_vec()))
            .await
            .unwrap();
        let stream = TerminalStream {
            input,
            events,
            terminator: Box::new(Ended),
        };
        let (mut confirmed, scoped) = attach::confirm_client(stream, &marker, b"MISMATCH x", None)
            .await
            .unwrap();
        assert!(!scoped);
        let mut all = Vec::new();
        while let Ok(Some(TerminalEvent::Output(bytes))) =
            tokio::time::timeout(Duration::from_millis(50), confirmed.events.recv()).await
        {
            all.extend(bytes);
        }
        assert_eq!(all, b"greeting\r\ndrawn", "cut at {cut}");
    }
}

#[tokio::test]
async fn a_flood_without_the_marker_hits_the_byte_budget_and_shows_nothing() {
    let (rig, key, witness) = pty_rig();
    rig.host.state().pty_stream = PtyStream::Flood(5 * 1024 * 1024);
    let sink = Sink::default();
    let result = rig
        .attach_into(&rig.login, &key, Some(witness), sink.clone())
        .await;
    assert!(
        matches!(result, Err(TmuxError::AttachUnavailable(_))),
        "{result:?}"
    );
    assert!(
        sink.bytes().is_empty(),
        "nothing is shown of a failed attach"
    );
    assert!(!rig.tmuxes.is_open(&key));
}

#[tokio::test]
async fn a_link_lost_before_the_acknowledgement_is_a_lost_link_not_a_cancel() {
    let (rig, key, witness) = pty_rig();
    rig.host.state().pty_stream = PtyStream::Lost;
    let result = rig.attach(&key, Some(witness)).await;
    let Err(TmuxError::CheckFailed(text)) = &result else {
        panic!("{result:?}");
    };
    assert!(text.contains("connection to the host was lost"), "{text}");
    assert!(!rig.tmuxes.is_open(&key));
}

#[tokio::test]
async fn the_acknowledgement_has_a_time_budget_from_the_first_byte() {
    // One byte and then silence: it fails when the budget is spent.
    let (rig, key, witness) = pty_rig();
    rig.host.state().pty_stream = PtyStream::Silent;
    let started = std::time::Instant::now();
    let result = rig.attach(&key, Some(witness)).await;
    assert!(
        matches!(result, Err(TmuxError::AttachUnavailable(_))),
        "{result:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
    // A slow acknowledgement inside the budget still attaches.
    let (rig, key, witness) = pty_rig();
    rig.host.state().pty_stream = PtyStream::Slow(100);
    assert!(rig.attach(&key, Some(witness)).await.is_ok());
    // And one after it does not.
    let (rig, key, witness) = pty_rig();
    rig.host.state().pty_stream = PtyStream::Slow(2_000);
    assert!(rig.attach(&key, Some(witness)).await.is_err());
}

#[tokio::test]
async fn only_this_attach_s_nonce_acknowledges_it() {
    let hostile: [&[&[u8]]; 7] = [
        &[b"server exited unexpectedly\r\n"],
        &[b"ATTACHED\n"],
        &[b"\x1b[?1049h\x1b[H"],
        &[b"TAUMINUS-ATTACH 00000000000000000000000000000000\r\n"],
        &[b"\x1b]777;tauminus-ack;00000000000000000000000000000000\x07"],
        &[b"TAUMINUS-ATTACH"],
        &[b"MISM", b"ATCH"],
    ];
    for chunks in hostile {
        let (rig, key, witness) = pty_rig();
        rig.host.state().pty_says = Some(chunks.iter().map(|c| c.to_vec()).collect());
        let result = rig.attach(&key, Some(witness)).await;
        assert!(result.is_err(), "{chunks:?} attached");
        assert!(!rig.tmuxes.is_open(&key), "{chunks:?}");
    }
}

/// How many sessions the host holds, and how many `new-session` ran.
fn made(rig: &Rig) -> (usize, usize) {
    let creates = rig
        .host
        .seen()
        .iter()
        .filter(|s| s.args().first().is_some_and(|a| a == "new-session"))
        .count();
    (rig.host.state().server.sessions.len(), creates)
}

#[tokio::test]
async fn a_failure_after_the_create_carries_the_identity_and_a_retry_only_attaches() {
    type Break = Box<dyn Fn(&Rig)>;
    let points: Vec<(&str, Break)> = vec![
        (
            "the probe fails",
            Box::new(|r| {
                r.host.state().garble_after_create = Some((Some(0), "nonsense\n".into()));
            }),
        ),
        (
            "the control attach finds the server gone",
            Box::new(|r| {
                r.host.state().before_attach = Some(Box::new(|s| s.running = false));
            }),
        ),
        (
            "the link drops before the client opens",
            Box::new(|r| r.host.state().drop_clients = true),
        ),
        (
            "the pty attach says something else",
            Box::new(|r| {
                // A pane appears: the attach takes the pty path, which then
                // prints a diagnostic.
                r.host.state().before_attach =
                    Some(Box::new(|s| s.sessions[0].windows = vec![1, 2]));
                r.host.state().pty_says = Some(vec![b"server exited unexpectedly\n".to_vec()]);
            }),
        ),
    ];
    for (point, break_it) in points {
        let rig = rig(Server::new("3.4"));
        break_it(&rig);
        let failed = rig.create("work", None).await;
        let Err(TmuxError::Created {
            key,
            witness,
            cause,
        }) = failed
        else {
            panic!("{point}: {failed:?}");
        };
        assert!(!matches!(*cause, TmuxError::Created { .. }), "{point}");
        assert_eq!(made(&rig), (1, 1), "{point}: the session was made once");
        assert!(!rig.tmuxes.is_open(&key), "{point}");
        // Retry is an attach of what the failure carried, with the link back.
        {
            let mut state = rig.host.state();
            state.drop_clients = false;
            state.server.running = true;
            state.garble = None;
            state.before_attach = None;
            state.pty_says = None;
        }
        let attached = rig.attach(&key, Some(witness)).await.unwrap();
        assert_eq!(attached.key, key, "{point}");
        assert_eq!(attached.witness, witness, "{point}");
        assert_eq!(made(&rig), (1, 1), "{point}: the retry created nothing");
        assert!(rig.tmuxes.is_open(&key), "{point}");
    }
}

#[tokio::test]
async fn a_create_whose_reply_was_lost_is_reconciled_and_never_made_twice() {
    // The reply is lost but the link lives: the second look finds the session
    // the first command made, and the create goes on to attach it.
    let rig = rig(Server::new("3.4"));
    rig.host.state().lose_create_reply = true;
    let attached = rig.create("work", None).await.unwrap();
    assert_eq!(made(&rig), (1, 1));
    assert!(rig.tmuxes.is_open(&attached.key));
}

#[tokio::test]
async fn a_lost_reply_with_the_link_down_retries_by_finding_the_session_not_by_creating() {
    let rig = rig(Server::new("3.4"));
    {
        let mut state = rig.host.state();
        state.lose_create_reply = true;
        state.drop_link_with_reply = true;
    }
    // The session was made, the reply is gone, and nothing can be asked.
    let first = rig.create("work", None).await;
    assert!(matches!(first, Err(TmuxError::Refused(_))), "{first:?}");
    assert_eq!(made(&rig), (1, 1));
    // The link is still down: the retry cannot establish that the session
    // is absent, so it creates nothing.
    let second = rig.create("work", None).await;
    assert!(
        matches!(second, Err(TmuxError::CheckFailed(_))),
        "{second:?}"
    );
    assert_eq!(made(&rig), (1, 1));
    // The link returns: the same token finds the session and attaches it.
    rig.host.state().fail_execs = false;
    let attached = rig.create("work", None).await.unwrap();
    assert_eq!(made(&rig), (1, 1), "the retry never sent a second create");
    assert!(rig.tmuxes.is_open(&attached.key));
}

#[tokio::test]
async fn a_create_is_found_by_its_token_after_the_session_was_renamed() {
    let rig = rig(Server::new("3.4"));
    rig.host.state().lose_create_reply = true;
    rig.host.state().drop_link_with_reply = true;
    let first = rig.create("work", None).await;
    assert!(matches!(first, Err(TmuxError::Refused(_))), "{first:?}");
    assert_eq!(made(&rig), (1, 1));
    let original = {
        let state = rig.host.state();
        state.server.key(&state.server.sessions[0])
    };
    // Someone renames the live session before the retry.
    rig.host.state().server.sessions[0].name = "renamed".to_owned();
    rig.host.state().fail_execs = false;
    // The retry finds it by the token, not by the name it no longer has, and
    // returns the key the session always had.
    let attached = rig.create("work", None).await.unwrap();
    assert_eq!((attached.key.clone(), attached.witness), original);
    assert_eq!(made(&rig), (1, 1), "one session in all");
    assert_eq!(rig.host.state().server.sessions[0].name, "renamed");
}

#[tokio::test]
async fn a_session_of_the_same_name_under_another_token_is_never_adopted() {
    let mut server = Server::new("3.4");
    server.add("work", &[1]);
    server.sessions[0].token = Some("fedcba9876543210fedcba9876543210".to_owned());
    let rig = rig(server);
    let refused = rig.create("work", None).await;
    assert!(
        matches!(refused, Err(TmuxError::NameTaken(_))),
        "{refused:?}"
    );
    assert_eq!(made(&rig).0, 1);
    // And a session with no token at all is not ours either.
    let mut server = Server::new("3.4");
    server.add("work", &[1]);
    let rig2 = self::rig(server);
    let refused = rig2.create("work", None).await;
    assert!(
        matches!(refused, Err(TmuxError::NameTaken(_))),
        "{refused:?}"
    );
}

#[tokio::test]
async fn an_action_whose_reply_is_lost_after_the_send_is_unconfirmed_not_a_failed_check() {
    // End: the server kills the session, then the link drops before the reply.
    let mut server = Server::new("3.4");
    let session = server.add("work", &[1]);
    server.add("other", &[1]);
    let (key, witness) = server.key(&session);
    let rig = rig(server);
    rig.host.state().lose_next_reply_to_a_dropped_link = true;
    let ended = rig.end(&key, witness).await;
    assert!(matches!(ended, Err(TmuxError::Unconfirmed)), "{ended:?}");
    // It took effect on the host, which the app could not know.
    assert_eq!(rig.host.state().server.sessions.len(), 1);

    // Rename: the same.
    let mut server = Server::new("3.4");
    let session = server.add("work", &[1]);
    let (key, witness) = server.key(&session);
    let rig = self::rig(server);
    rig.host.state().lose_next_reply_to_a_dropped_link = true;
    let renamed = rig.rename(&key, witness, "renamed").await;
    assert!(
        matches!(renamed, Err(TmuxError::Unconfirmed)),
        "{renamed:?}"
    );
    assert_eq!(rig.host.state().server.sessions[0].name, "renamed");

    // Create: unconfirmed inside, then reconciled: the session it made is
    // found and attached, so the person sees neither a failure nor a repeat.
    let rig = self::rig(Server::new("3.4"));
    rig.host.state().lose_next_reply_to_a_dropped_link = true;
    let attached = rig.create("work", None).await;
    assert_eq!(made(&rig), (1, 1));
    assert!(attached.is_ok(), "{attached:?}");
}

/// How an interruption comes: the host is disabled, or its login changes.
#[derive(Clone, Copy, Debug)]
enum Revoke {
    HostDisabled,
    LoginChanged,
}

/// The actions that change something on the host.
#[derive(Clone, Copy, Debug)]
enum Act {
    End,
    Rename,
    Create,
}

/// Runs `act` against a host that holds its reply (after the command ran) or
/// never opens a channel (before anything was sent), revokes, and returns what
/// the call said and the server as it is.
async fn interrupted(act: Act, cause: Revoke, after_send: bool) -> (Result<(), TmuxError>, Server) {
    let mut server = Server::new("3.4");
    let session = server.add("work", &[1]);
    server.add("other", &[1]);
    let (key, witness) = server.key(&session);
    let rig = Arc::new(rig(server));
    let (changes, source) = tokio::sync::watch::channel(0_u64);
    let login = rig.login.clone().with_sign_in_sources([source]);
    if after_send {
        rig.host.state().hold_action_reply = true;
    } else {
        rig.host.state().stall_open_session = true;
    }
    let call = {
        let rig = Arc::clone(&rig);
        let login = login.clone();
        tokio::spawn(async move {
            let dial = rig.connections.reserve_dial(&login.host).await.unwrap();
            match act {
                Act::End => rig
                    .tmuxes
                    .end(dial, &login, &key, witness, prompter(), &rig.access)
                    .await
                    .map(drop),
                Act::Rename => {
                    rig.tmuxes
                        .rename(
                            dial,
                            &login,
                            &key,
                            witness,
                            SessionName::parse("renamed").unwrap(),
                            prompter(),
                            &rig.access,
                        )
                        .await
                }
                Act::Create => rig
                    .tmuxes
                    .create(
                        dial,
                        &login,
                        &SessionName::parse("fresh").unwrap(),
                        None,
                        "0123456789abcdef0123456789abcdef",
                        TerminalSize::new(100, 30).unwrap(),
                        prompter(),
                        rig.topology.clone(),
                        Sink::default(),
                        &rig.access,
                        &CreateProgress::default(),
                    )
                    .await
                    .map(drop),
            }
        })
    };
    // After the send: wait until the command reached the server. Before it:
    // wait until the call is stuck opening its channel.
    for _ in 0..400 {
        let reached = rig.host.seen().iter().any(|s| match act {
            Act::End | Act::Rename => s.args().first().is_some_and(|a| a == "if-shell"),
            Act::Create => s.args().first().is_some_and(|a| a == "new-session"),
        });
        if reached == after_send && (after_send || rig.host.state().stall_open_session) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    tokio::time::sleep(Duration::from_millis(30)).await;
    match cause {
        Revoke::HostDisabled => rig.connections.set_disabled(&login.host, true),
        Revoke::LoginChanged => changes.send(1).unwrap(),
    }
    let result = tokio::time::timeout(Duration::from_secs(5), call)
        .await
        .expect("the call ends on the revocation")
        .unwrap();
    let server = rig.server();
    (result, server)
}

#[tokio::test]
async fn a_revocation_after_the_send_is_unconfirmed_and_before_it_says_what_it_is() {
    // Every action, every cause, each moment: the table is the whole space.
    for act in [Act::End, Act::Rename, Act::Create] {
        for cause in [Revoke::HostDisabled, Revoke::LoginChanged] {
            // After the dispatch: the command ran, the reply was cut off.
            let (after, server) = interrupted(act, cause, true).await;
            assert!(
                matches!(after, Err(TmuxError::Unconfirmed)),
                "{act:?} {cause:?} after the send: {after:?}"
            );
            match act {
                Act::End => assert_eq!(server.sessions.len(), 1, "the kill took effect"),
                Act::Rename => assert!(server.sessions.iter().any(|s| s.name == "renamed")),
                Act::Create => assert!(server.sessions.iter().any(|s| s.name == "fresh")),
            }
            // Before it: nothing was sent, and the cause is named.
            let (before, server) = interrupted(act, cause, false).await;
            let named = match cause {
                Revoke::HostDisabled => {
                    matches!(before, Err(TmuxError::Connect(ConnectError::HostDisabled)))
                }
                Revoke::LoginChanged => {
                    matches!(before, Err(TmuxError::Connect(ConnectError::LoginChanged)))
                }
            };
            assert!(named, "{act:?} {cause:?} before the send: {before:?}");
            assert_eq!(server.sessions.len(), 2, "{act:?}: nothing ran");
            assert!(
                server
                    .sessions
                    .iter()
                    .all(|s| s.name != "renamed" && s.name != "fresh")
            );
        }
    }
}

#[tokio::test]
async fn a_revocation_after_the_create_is_confirmed_is_an_attach_failure_with_the_key() {
    for cause in [Revoke::HostDisabled, Revoke::LoginChanged] {
        let rig = Arc::new(rig(Server::new("3.4")));
        let (changes, source) = tokio::sync::watch::channel(0_u64);
        let login = rig.login.clone().with_sign_in_sources([source]);
        rig.host.state().stall_after_create = true;
        let call = {
            let rig = Arc::clone(&rig);
            let login = login.clone();
            tokio::spawn(async move {
                let dial = rig.connections.reserve_dial(&login.host).await.unwrap();
                rig.tmuxes
                    .create(
                        dial,
                        &login,
                        &SessionName::parse("fresh").unwrap(),
                        None,
                        "0123456789abcdef0123456789abcdef",
                        TerminalSize::new(100, 30).unwrap(),
                        prompter(),
                        rig.topology.clone(),
                        Sink::default(),
                        &rig.access,
                        &CreateProgress::default(),
                    )
                    .await
                    .map(drop)
            })
        };
        for _ in 0..400 {
            if rig.host.state().stall_open_session {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
        match cause {
            Revoke::HostDisabled => rig.connections.set_disabled(&login.host, true),
            Revoke::LoginChanged => changes.send(1).unwrap(),
        }
        let result = tokio::time::timeout(Duration::from_secs(5), call)
            .await
            .expect("the call ends on the revocation")
            .unwrap();
        let Err(TmuxError::Created { cause: named, .. }) = result else {
            panic!("{cause:?}: the session exists, so the error carries it: {result:?}");
        };
        let named_ok = match cause {
            Revoke::HostDisabled => {
                matches!(*named, TmuxError::Connect(ConnectError::HostDisabled))
            }
            Revoke::LoginChanged => {
                matches!(*named, TmuxError::Connect(ConnectError::LoginChanged))
            }
        };
        assert!(named_ok, "{cause:?}: {named:?}");
        assert_eq!(made(&rig), (1, 1), "created once");
    }
}

/// Starts a create whose future is dropped once `at` holds, and returns what
/// the caller's progress cell then says.
async fn dropped_create(
    setup: impl FnOnce(&Rig),
    at: impl Fn(&Rig) -> bool,
) -> Arc<CreateProgress> {
    let rig = Arc::new(rig(Server::new("3.4")));
    setup(&rig);
    let progress = Arc::new(CreateProgress::default());
    let call = {
        let (rig, progress) = (Arc::clone(&rig), Arc::clone(&progress));
        tokio::spawn(async move {
            let dial = rig.connections.reserve_dial(&rig.login.host).await.unwrap();
            let _ = rig
                .tmuxes
                .create(
                    dial,
                    &rig.login,
                    &SessionName::parse("fresh").unwrap(),
                    None,
                    "0123456789abcdef0123456789abcdef",
                    TerminalSize::new(100, 30).unwrap(),
                    prompter(),
                    rig.topology.clone(),
                    Sink::default(),
                    &rig.access,
                    &progress,
                )
                .await;
        })
    };
    for _ in 0..400 {
        if at(&rig) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    tokio::time::sleep(Duration::from_millis(30)).await;
    call.abort();
    let _ = call.await;
    progress
}

#[tokio::test]
async fn a_create_dropped_after_the_send_is_unconfirmed_and_after_the_reply_is_made() {
    // Sent, the reply never comes: the session may exist.
    let progress = dropped_create(
        |rig| rig.host.state().hold_action_reply = true,
        |rig| {
            rig.host
                .seen()
                .iter()
                .any(|s| s.args().first().is_some_and(|a| a == "new-session"))
        },
    )
    .await;
    assert!(progress.unconfirmed());
    assert_eq!(progress.made(), None);
    // Nothing sent yet: a plain cancel.
    let progress = dropped_create(
        |rig| rig.host.state().stall_open_session = true,
        |rig| rig.host.state().stall_open_session,
    )
    .await;
    assert!(!progress.unconfirmed());
    assert_eq!(progress.made(), None);
    // Confirmed, and then dropped in the attach: the key is known.
    let progress = dropped_create(
        |rig| rig.host.state().stall_after_create = true,
        |rig| rig.host.state().stall_open_session,
    )
    .await;
    assert!(!progress.unconfirmed());
    assert!(progress.made().is_some());
}

#[tokio::test]
async fn only_a_failure_before_the_send_is_a_failed_check() {
    let mut server = Server::new("3.4");
    let session = server.add("work", &[1]);
    let (key, witness) = server.key(&session);
    let rig = rig(server);
    // The link is down before anything was sent.
    rig.host.state().fail_execs = true;
    let ended = rig.end(&key, witness).await;
    assert!(matches!(ended, Err(TmuxError::CheckFailed(_))), "{ended:?}");
    let renamed = rig.rename(&key, witness, "renamed").await;
    assert!(
        matches!(renamed, Err(TmuxError::CheckFailed(_))),
        "{renamed:?}"
    );
    // Nothing ran.
    assert_eq!(rig.host.state().server.sessions.len(), 1);
    assert_eq!(rig.host.state().server.sessions[0].name, "work");
}

#[tokio::test]
async fn a_create_goes_ahead_only_once_the_session_is_verified_absent() {
    // A host that cannot be asked gets no create at all.
    let rig = rig(Server::new("3.4"));
    rig.host.state().fail_execs = true;
    let blocked = rig.create("work", None).await;
    assert!(
        matches!(blocked, Err(TmuxError::CheckFailed(_))),
        "{blocked:?}"
    );
    assert_eq!(made(&rig), (0, 0));
    // A server that answers with no such session: created, once.
    rig.host.state().fail_execs = false;
    rig.create("work", None).await.unwrap();
    assert_eq!(made(&rig), (1, 1));
    // The same name under another token is someone else's session: refused,
    // and the host still holds one session.
    let other = rig
        .create_with("work", None, "fedcba9876543210fedcba9876543210")
        .await;
    assert!(matches!(other, Err(TmuxError::NameTaken(_))), "{other:?}");
    // The server refused the duplicate: it still holds the one session.
    assert_eq!(made(&rig).0, 1);
}

#[tokio::test]
async fn a_failed_create_before_the_session_exists_carries_no_identity() {
    let rig = rig(Server::new("3.4"));
    rig.create("work", None).await.unwrap();
    // The name is taken by a session that is not this create's: nothing was
    // made, and the error is the plain one.
    let again = rig
        .create_with("work", None, "fedcba9876543210fedcba9876543210")
        .await;
    assert!(matches!(again, Err(TmuxError::NameTaken(_))), "{again:?}");
}

#[tokio::test]
async fn an_attach_reads_its_path_again_each_time_and_a_split_added_later_switches_it() {
    let mut server = Server::new("3.4");
    let session = server.add("work", &[1]);
    let (key, witness) = server.key(&session);
    let rig = rig(server);
    let first = rig.attach(&key, Some(witness)).await.unwrap();
    assert!(is_control(&first));
    rig.close(&first);
    // A split appears while nobody is attached: nothing in the tab changes,
    // and the next attach takes the other path.
    rig.host.state().server.sessions[0].windows = vec![1, 2];
    let second = rig.attach(&key, Some(witness)).await.unwrap();
    assert!(!is_control(&second));
}

#[tokio::test]
async fn a_split_added_between_the_probe_and_the_attach_falls_back_to_the_pty_once_verified() {
    let mut server = Server::new("3.4");
    let session = server.add("work", &[1]);
    let (key, witness) = server.key(&session);
    let rig = rig(server);
    // The probe saw one pane in one window. A pane appears before the
    // control client lists the windows.
    rig.host.state().before_attach = Some(Box::new(|s| s.sessions[0].windows = vec![2]));
    let attached = rig.attach(&key, Some(witness)).await.unwrap();
    assert!(!is_control(&attached));
    let seen = rig.host.seen();
    assert!(matches!(seen[0], Seen::Exec(_)));
    // Each client the app opened carried the guard: the fallback was verified
    // again, not trusted on the first probe.
    let clients: Vec<_> = seen
        .iter()
        .filter(|s| matches!(s, Seen::Control(_) | Seen::Pty(_)))
        .collect();
    assert_eq!(clients.len(), 2);
    for client in clients {
        assert!(client.args().iter().any(|a| a == "if-shell"), "{client:?}");
    }
    assert!(!rig.host.created_any());
    assert!(rig.tmuxes.is_open(&key));
}

#[tokio::test]
async fn a_stale_key_attaches_nothing_and_says_why() {
    // Each row changes the server after the key was saved. The expectation
    // follows from the model's truth, in the order the ADR lists.
    type Change_ = fn(&mut Server, &Sess);
    let table: [(&str, Change_, Change); 6] = [
        ("restart", |s, _| s.restart(), Change::InstanceChanged),
        (
            "restart, a session of the same id again",
            |s, _| {
                s.restart();
                s.add("other", &[1]);
            },
            Change::InstanceChanged,
        ),
        (
            "the session ended",
            |s, old| s.sessions.retain(|x| x.id != old.id),
            Change::Gone,
        ),
        (
            "the last session ended and the server stopped",
            |s, _| {
                s.sessions.clear();
                s.running = false;
            },
            Change::NotRunning,
        ),
        (
            "another session under the same id",
            |s, old| {
                s.sessions.retain(|x| x.id != old.id);
                s.sessions.push(Sess {
                    id: old.id,
                    created: old.created + 5,
                    name: "other".into(),
                    windows: vec![1],
                    token: None,
                });
            },
            Change::WitnessChanged,
        ),
        (
            "the server stopped, another started with a session of the id",
            |s, _| {
                s.running = false;
                s.restart();
                s.add("x", &[1]);
            },
            Change::InstanceChanged,
        ),
    ];
    for (what, mutate, expected) in table {
        let mut server = Server::new("3.4");
        let session = server.add("work", &[1]);
        let (key, witness) = server.key(&session);
        mutate(&mut server, &session);
        let rig = rig(server);
        let result = rig.attach(&key, Some(witness)).await;
        assert_eq!(changed(&result), Some(expected), "{what}: {result:?}");
        // No client opened, no claim held, nothing created.
        assert_eq!(rig.host.clients(), 0, "{what}");
        assert!(!rig.tmuxes.is_open(&key), "{what}");
        assert!(!rig.host.created_any(), "{what}");
    }
}

#[tokio::test]
async fn hostile_probe_output_is_a_failed_check_and_never_gone() {
    let mut server = Server::new("3.4");
    let session = server.add("work", &[1]);
    let (key, witness) = server.key(&session);
    let rig = rig(server);
    let garbled: [(Option<u32>, &str); 6] = [
        (Some(0), ""),
        (Some(0), "P 1 2 $0 3\nV 3.4\nW @0 1\nrm -rf /\n"),
        (Some(1), "no server running on /tmp/tmux-1000/other\n"),
        (Some(1), "can't find session: $0\nand something else\n"),
        (Some(255), "can't find session: $0\n"),
        (None, "can't find session: $0\n"),
    ];
    for (code, text) in garbled {
        rig.host.state().garble = Some((code, text.to_owned()));
        let result = rig.attach(&key, Some(witness)).await;
        assert!(
            matches!(result, Err(TmuxError::CheckFailed(_))),
            "{code:?} {text:?}: {result:?}"
        );
        assert_eq!(rig.host.clients(), 0);
        assert!(!rig.tmuxes.is_open(&key));
    }
    // And the same session attaches once the host answers properly.
    assert!(rig.attach(&key, Some(witness)).await.is_ok());
}

#[tokio::test]
async fn a_restart_between_the_probe_and_the_attach_attaches_nothing() {
    for windows in [&[1_u32][..], &[1, 2][..]] {
        let mut server = Server::new("3.4");
        let session = server.add("work", windows);
        let (key, witness) = server.key(&session);
        let rig = rig(server);
        // The server restarts and a stranger takes `$0`, after the probe
        // read the old one and before the guard is judged.
        rig.host.state().before_attach = Some(Box::new(|s| {
            s.restart();
            s.add("stranger", &[1]);
        }));
        let result = rig.attach(&key, Some(witness)).await;
        // The guard failed, and the check after it names the cause: another
        // server answers now.
        assert_eq!(
            changed(&result),
            Some(Change::InstanceChanged),
            "{windows:?}: {result:?}"
        );
        assert!(!rig.tmuxes.is_open(&key));
        assert!(!rig.host.created_any());
        // The stranger is untouched.
        assert_eq!(rig.server().sessions[0].name, "stranger");
    }
}

#[tokio::test]
async fn an_open_key_is_never_opened_twice_and_is_free_once_its_client_ends() {
    for windows in [&[1_u32][..], &[2][..]] {
        let mut server = Server::new("3.4");
        let session = server.add("work", windows);
        let (key, witness) = server.key(&session);
        let rig = rig(server);
        let first = rig.attach(&key, Some(witness)).await.unwrap();
        let before = rig.host.seen().len();
        let second = rig.attach(&key, Some(witness)).await;
        assert!(matches!(second, Err(TmuxError::AlreadyOpen)), "{second:?}");
        // The refusal sent nothing to the host: no probe, no second client.
        assert_eq!(rig.host.seen().len(), before);
        rig.close(&first);
        assert!(!rig.tmuxes.is_open(&key));
        let third = rig.attach(&key, Some(witness)).await.unwrap();
        assert_eq!(rig.host.clients(), 2);
        rig.close(&third);
    }
}

#[tokio::test]
async fn two_attaches_at_once_open_one_client() {
    let mut server = Server::new("3.4");
    let session = server.add("work", &[1]);
    let (key, witness) = server.key(&session);
    let rig = rig(server);
    let (a, b) = tokio::join!(
        rig.attach(&key, Some(witness)),
        rig.attach(&key, Some(witness))
    );
    let results = [a, b];
    let opened = results.iter().filter(|r| r.is_ok()).count();
    let refused = results
        .iter()
        .filter(|r| matches!(r, Err(TmuxError::AlreadyOpen)))
        .count();
    assert_eq!((opened, refused), (1, 1), "{results:?}");
    assert_eq!(rig.host.clients(), 1);
}

#[tokio::test]
async fn a_failed_attach_frees_the_key_for_the_next_one() {
    let mut server = Server::new("3.4");
    let session = server.add("work", &[1]);
    let (key, witness) = server.key(&session);
    let rig = rig(server);
    rig.host.state().garble = Some((Some(0), "nonsense\n".into()));
    assert!(rig.attach(&key, Some(witness)).await.is_err());
    assert!(!rig.tmuxes.is_open(&key));
    assert!(rig.attach(&key, Some(witness)).await.is_ok());
}

#[tokio::test]
async fn a_detach_frees_the_key_before_the_client_ends() {
    let mut server = Server::new("3.4");
    let session = server.add("work", &[1]);
    let (key, witness) = server.key(&session);
    let rig = rig(server);
    let first = rig.attach(&key, Some(witness)).await.unwrap();
    let AttachedHow::Control(opened) = first.how else {
        panic!("a plain session attaches in control mode");
    };
    assert!(rig.tmuxes.is_open(&key));
    rig.tmuxes.detach(opened.control).unwrap();
    // No round trip has happened: the key is free at once.
    assert!(!rig.tmuxes.is_open(&key));
    let again = rig.attach(&key, Some(witness)).await;
    assert!(again.is_ok(), "{again:?}");
}

#[tokio::test]
async fn a_key_of_another_host_is_refused_before_any_command() {
    let mut server = Server::new("3.4");
    let session = server.add("work", &[1]);
    let (mut key, witness) = server.key(&session);
    key.host = HostRef::Saved(login("web", "web.example").host);
    let rig = rig(server);
    let result = rig.attach(&key, Some(witness)).await;
    assert!(matches!(result, Err(TmuxError::WrongHost)), "{result:?}");
    assert_eq!(rig.host.seen(), []);
}

#[tokio::test]
async fn a_reconnect_runs_attach_session_and_never_new_session() {
    // A tab is saved and the link drops. The app attaches again while the
    // key holds, and keeps the tab with the cause when it does not.
    let mut server = Server::new("3.4");
    let session = server.add("work", &[1]);
    let (key, witness) = server.key(&session);
    let rig = rig(server);
    for _ in 0..2 {
        let attached = rig.attach(&key, Some(witness)).await.unwrap();
        rig.close(&attached);
    }
    // The server restarts while the app is away.
    rig.host.state().server.restart();
    for _ in 0..2 {
        let result = rig.attach(&key, Some(witness)).await;
        assert_eq!(changed(&result), Some(Change::InstanceChanged));
    }
    // Every session ends and the server stops.
    {
        let mut state = rig.host.state();
        state.server.sessions.clear();
        state.server.running = false;
    }
    let result = rig.attach(&key, Some(witness)).await;
    assert_eq!(changed(&result), Some(Change::NotRunning));
    assert!(!rig.host.created_any(), "no command started a session");
    let attaches = rig
        .host
        .seen()
        .iter()
        .filter(|s| matches!(s, Seen::Control(_) | Seen::Pty(_)))
        .filter(|s| s.args().iter().any(|a| a == "attach-session -t '$0'"))
        .count();
    assert_eq!(attaches, 2, "attach-session ran only while the key held");
}

#[tokio::test]
async fn create_makes_a_detached_session_and_attaches_it_without_dash_a() {
    let rig = rig(Server::new("3.4"));
    let attached = rig.create("work", Some("/srv/app")).await.unwrap();
    assert!(is_control(&attached));
    let server = rig.server();
    assert_eq!(server.sessions.len(), 1);
    assert_eq!(server.sessions[0].name, "work");
    assert_eq!(attached.key.runtime_id.as_str(), "$0");
    assert_eq!(attached.witness, server.sessions[0].created);
    let seen = rig.host.seen();
    let Seen::Exec(args) = seen
        .iter()
        .find(|s| s.args().first().is_some_and(|a| a == "new-session"))
        .unwrap()
    else {
        panic!("{seen:?}");
    };
    // Detached, with the folder and the token, and no -A.
    assert!(args.contains(&"-d".to_owned()));
    assert!(!args.contains(&"-A".to_owned()));
    assert!(args.windows(2).any(|w| w == ["-c", "/srv/app"]));
    assert!(
        args.windows(2)
            .any(|w| w == ["-e", "TAUMINUS_SESSION=0123456789abcdef0123456789abcdef"])
    );
    assert!(args.windows(2).any(|w| w == ["-s", "work"]));
    // It attached by the key it was just given.
    assert!(rig.tmuxes.is_open(&attached.key));
    let creates = seen
        .iter()
        .filter(|s| s.args().iter().any(|a| a == "new-session"))
        .count();
    assert_eq!(creates, 1);
}

#[tokio::test]
async fn a_folder_is_escaped_so_tmux_never_runs_a_command_found_in_its_name() {
    // tmux expands `-c` as a format, and `#(...)` runs a command. A directory
    // name on a shared host is the host's to choose, so each `#` is doubled.
    let rig = rig(Server::new("3.4"));
    rig.create("work", Some("/shared/#(touch pwned)/a#b"))
        .await
        .unwrap();
    let seen = rig.host.seen();
    let Seen::Exec(args) = seen
        .iter()
        .find(|s| s.args().first().is_some_and(|a| a == "new-session"))
        .unwrap()
    else {
        panic!("{seen:?}");
    };
    let at = args.iter().position(|a| a == "-c").unwrap();
    assert_eq!(args[at + 1], "/shared/##(touch pwned)/a##b");
    // Every `#` of the folder is half of a pair, which tmux reads as one `#`.
    assert!(!args[at + 1].replace("##", "").contains('#'));
    // A `;` could end the command early; those folders never reach the host.
    let other = self::rig(Server::new("3.4"));
    for folder in ["/srv/a;", "/srv/a; kill-server", "/srv/a\n", "rel", ""] {
        let refused = other.create("work", Some(folder)).await;
        assert!(
            matches!(refused, Err(TmuxError::Refused(_))),
            "{folder:?}: {refused:?}"
        );
    }
    assert_eq!(other.host.seen(), Vec::<Seen>::new());
}

#[tokio::test]
async fn create_refuses_a_name_that_exists_an_old_tmux_and_a_bad_request() {
    let mut server = Server::new("3.4");
    server.add("work", &[1]);
    let rig = rig(server);
    let taken = rig.create("work", None).await;
    assert!(
        matches!(taken, Err(TmuxError::NameTaken(ref n)) if n == "work"),
        "{taken:?}"
    );
    assert_eq!(
        rig.server().sessions.len(),
        1,
        "the existing session was not joined"
    );
    assert_eq!(rig.host.clients(), 0);

    let old = self::rig(Server::new("3.1c"));
    let refused = old.create("work", None).await;
    assert!(
        matches!(refused, Err(TmuxError::TooOld(ref v)) if v == "3.1"),
        "{refused:?}"
    );
    assert!(
        !old.host.created_any(),
        "an old tmux was never asked to create"
    );
    assert_eq!(old.server().created, Vec::<String>::new());

    // A relative folder never reaches the host.
    let bad = self::rig(Server::new("3.4"));
    let relative = bad.create("work", Some("relative/dir")).await;
    assert!(
        matches!(relative, Err(TmuxError::Refused(_))),
        "{relative:?}"
    );
    assert_eq!(bad.host.seen(), Vec::<Seen>::new());
}

#[tokio::test]
async fn rename_and_end_are_bound_to_the_verified_server_and_session() {
    // A stranger holds the saved id after a restart: both calls reach the
    // host, its server judges the guard, and nothing of the stranger changes.
    let mut server = Server::new("3.4");
    let session = server.add("work", &[1]);
    let (key, witness) = server.key(&session);
    server.restart();
    let stranger = server.add("stranger", &[1]);
    assert_eq!(stranger.id, session.id);
    let rig = rig(server);
    let renamed = rig.rename(&key, witness, "hijacked").await;
    assert!(
        matches!(renamed, Err(TmuxError::Changed(Change::Mismatch))),
        "{renamed:?}"
    );
    let ended = rig.end(&key, witness).await;
    assert!(
        matches!(ended, Err(TmuxError::Changed(Change::Mismatch))),
        "{ended:?}"
    );
    let after = rig.server();
    assert_eq!(after.sessions.len(), 1);
    assert_eq!(after.sessions[0].name, "stranger");
    // The same call with the stranger's key and witness does act.
    let (own, own_witness) = after.key(&after.sessions[0]);
    rig.rename(&own, own_witness, "renamed").await.unwrap();
    assert_eq!(rig.server().sessions[0].name, "renamed");
    assert_eq!(
        rig.end(&own, own_witness).await.unwrap(),
        EndOutcome::Requested
    );
    assert!(rig.server().sessions.is_empty());
    // The server stopped with its last session: the next end finds none.
    assert_eq!(
        rig.end(&own, own_witness).await.unwrap(),
        EndOutcome::AlreadyGone
    );
    // One guarded command each, and never a probe-then-kill pair.
    let kills = rig
        .host
        .seen()
        .iter()
        .filter(|s| s.args().iter().any(|a| a.starts_with("kill-session")))
        .count();
    assert_eq!(kills, 3);
    assert!(
        rig.host
            .seen()
            .iter()
            .all(|s| !s.args().iter().any(|a| a == "kill-session"))
    );
}

#[tokio::test]
async fn an_end_whose_answer_is_unclear_is_not_repeated_and_says_so() {
    let mut server = Server::new("3.4");
    let session = server.add("work", &[1]);
    let (key, witness) = server.key(&session);
    let rig = rig(server);
    for (code, text) in [
        (Some(0_u32), "something\n"),
        (Some(2), ""),
        (None, ""),
        (Some(1), "can't find session: $0\n"),
    ] {
        rig.host.state().garble = Some((code, text.to_owned()));
        let before = rig.host.seen().len();
        let result = rig.end(&key, witness).await;
        assert!(
            matches!(result, Err(TmuxError::Unconfirmed)),
            "{code:?} {text:?}: {result:?}"
        );
        assert_eq!(rig.host.seen().len(), before + 1, "one call, no retry");
    }
    let renamed = {
        rig.host.state().garble = Some((Some(0), "huh\n".into()));
        rig.rename(&key, witness, "x").await
    };
    assert!(
        matches!(renamed, Err(TmuxError::Unconfirmed)),
        "{renamed:?}"
    );
}

/// A small deterministic generator: the table of operations is the same on
/// every run.
struct Dice(u64);

impl Dice {
    fn next(&mut self, below: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 % u64::try_from(below).unwrap()).unwrap()
    }
}

/// The model's verdict on a saved key: the session it names, or why not.
fn verdict(truth: &Server, key: &SessionKey, witness: u64) -> Result<Sess, Change> {
    if !truth.running {
        return Err(Change::NotRunning);
    }
    if truth.instance() != key.instance {
        return Err(Change::InstanceChanged);
    }
    let id: u32 = key.runtime_id.as_str()[1..].parse().unwrap();
    match truth.sessions.iter().find(|s| s.id == id) {
        None => Err(Change::Gone),
        Some(s) if s.created != witness => Err(Change::WitnessChanged),
        Some(s) => Ok(s.clone()),
    }
}

/// One run of random operations over one rig.
struct Walk {
    rig: Rig,
    dice: Dice,
    saved: Vec<(SessionKey, u64)>,
    open: Vec<(SessionKey, Attached)>,
    explicit_creates: usize,
}

impl Walk {
    fn new(seed: u64) -> Self {
        let mut dice = Dice(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let mut server = Server::new(if seed.is_multiple_of(4) {
            "3.1c"
        } else {
            "3.4"
        });
        let mut saved = Vec::new();
        for n in 0..3 {
            let s = server.add(
                &format!("s{n}"),
                &[1 + u32::try_from(dice.next(2)).unwrap()],
            );
            saved.push(server.key(&s));
        }
        Self {
            rig: rig(server),
            dice,
            saved,
            open: Vec::new(),
            explicit_creates: 0,
        }
    }

    fn held(&self, key: &SessionKey) -> bool {
        self.open
            .iter()
            .any(|(k, a)| k == key && self.rig.tmuxes.is_open(&a.key))
    }

    async fn attach(&mut self, context: &str, key: &SessionKey, witness: u64) {
        let truth = self.rig.server();
        let held = self.held(key);
        let before = self.rig.host.clients();
        let result = self.rig.attach(key, Some(witness)).await;
        match (held, verdict(&truth, key, witness)) {
            (true, _) => assert!(
                matches!(result, Err(TmuxError::AlreadyOpen)),
                "{context}: {result:?}"
            ),
            (false, Ok(s)) => {
                let attached = result.unwrap_or_else(|e| panic!("{context}: {e:?}"));
                let modern = truth.version == "3.4";
                let single = s.windows.iter().all(|&p| p == 1);
                assert_eq!(is_control(&attached), modern && single, "{context}");
                self.open.push((key.clone(), attached));
            }
            (false, Err(why)) => {
                assert_eq!(changed(&result), Some(why), "{context}: {result:?}");
                assert_eq!(self.rig.host.clients(), before, "{context}");
                assert_eq!(self.rig.server().sessions.len(), truth.sessions.len());
            }
        }
    }

    async fn rename(&self, context: &str, key: &SessionKey, witness: u64, name: &str) {
        let truth = self.rig.server();
        let result = self.rig.rename(key, witness, name).await;
        match verdict(&truth, key, witness) {
            Ok(_) => result.unwrap_or_else(|e| panic!("{context}: {e:?}")),
            Err(why) => {
                // A server that is not running says so; any other server
                // judges the guard false, a missing id included.
                let expected = if why == Change::NotRunning {
                    Change::NotRunning
                } else {
                    Change::Mismatch
                };
                let ok = matches!(result, Err(TmuxError::Changed(c)) if c == expected);
                assert!(ok, "{context}: {why:?} {result:?}");
                let names = |s: &Server| {
                    s.sessions
                        .iter()
                        .map(|x| x.name.clone())
                        .collect::<Vec<_>>()
                };
                assert_eq!(
                    names(&self.rig.server()),
                    names(&truth),
                    "{context}: a stale rename changed a name"
                );
            }
        }
    }

    async fn create_or_hand(&mut self, context: &str, step: usize) {
        let truth = self.rig.server();
        if self.dice.next(2) == 0 && truth.running && truth.version == "3.4" {
            // Each explicit create is its own: a token of its own.
            let token = format!("{step:032x}");
            let attached = self
                .rig
                .create_with(&format!("made{step}"), None, &token)
                .await
                .unwrap_or_else(|e| panic!("{context}: {e:?}"));
            self.explicit_creates += 1;
            self.open.push((attached.key.clone(), attached));
        } else {
            // A user starts a session by hand.
            self.rig
                .host
                .state()
                .server
                .add(&format!("hand{step}"), &[1]);
        }
    }

    fn lose_a_session(&self) {
        let mut state = self.rig.host.state();
        if !state.server.sessions.is_empty() {
            let at = Dice(state.server.now).next(state.server.sessions.len());
            state.server.sessions.remove(at);
            if state.server.sessions.is_empty() {
                state.server.running = false;
            }
        }
    }

    async fn step(&mut self, step: usize, seed: u64) {
        let (key, witness) = self.saved[self.dice.next(self.saved.len())].clone();
        let context = format!("seed {seed} step {step}");
        match self.dice.next(8) {
            0..=2 => self.attach(&context, &key, witness).await,
            3 => {
                // The client ends: the key is free again.
                if !self.open.is_empty() {
                    let (k, attached) = self.open.remove(self.dice.next(self.open.len()));
                    self.rig.close(&attached);
                    assert!(!self.rig.tmuxes.is_open(&k), "{context}");
                }
            }
            4 => self.rig.host.state().server.restart(),
            5 => self.lose_a_session(),
            6 => {
                self.rename(&context, &key, witness, &format!("n{step}"))
                    .await;
            }
            _ => self.create_or_hand(&context, step).await,
        }
        // The rule that holds for the whole run: only an explicit create
        // starts a session.
        let creates = self
            .rig
            .host
            .seen()
            .iter()
            .filter(|s| s.args().iter().any(|a| a == "new-session"))
            .count();
        assert_eq!(creates, self.explicit_creates, "{context}");
    }
}

/// Every attach, rename and end against a server that restarts, loses
/// sessions and gets strangers at random. For each call the expectation is
/// computed from the server's state just before it. Invariants held at every
/// step: only an explicit create starts a session, a call that is not
/// expected to succeed changes nothing on the server, and a key has at most
/// one live client.
#[tokio::test]
async fn random_interleavings_hold_the_invariants() {
    for seed in 1..=12_u64 {
        let mut walk = Walk::new(seed);
        for step in 0..60 {
            walk.step(step, seed).await;
        }
        // A key has at most one live client.
        let live: Vec<_> = walk
            .open
            .iter()
            .filter(|(_, a)| walk.rig.tmuxes.is_open(&a.key))
            .map(|(k, _)| k.clone())
            .collect();
        let unique: HashSet<_> = live.iter().collect();
        assert_eq!(
            unique.len(),
            live.len(),
            "seed {seed}: two live clients on one key"
        );
    }
}
