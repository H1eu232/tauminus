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
    Encoding, HostRef, LaunchPane, RuntimeId, RuntimeInstance, SessionKey, SessionName,
    SessionOptions,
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
    /// The `TAUMINUS_AGENT` it was made with, for an agent's session.
    agent: Option<String>,
    /// The `TAUMINUS_AGENT_CLI` it was made with.
    cli: Option<String>,
    /// The command it runs in place of the login shell, one word each.
    command: Vec<String>,
    /// Every pane of the session, in window order: `%N`.
    pane_ids: Vec<u32>,
    /// The pane tagged `@tauminus_launch` and the value it holds.
    launch_tag: Option<(u32, String)>,
    /// A pane that ended and was kept (`remain-on-exit`), with its status.
    dead: Option<(u32, u32)>,
}

/// The host's tmux server, as far as the app can see it.
#[derive(Debug, Clone)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag is one independent behaviour of the fake server"
)]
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
    /// Every key `send-keys` sent: the session's id and the key's name.
    keys: Vec<(u32, String)>,
    /// The same keys by the pane they went to.
    pane_keys: Vec<(u32, String)>,
    next_pane: u32,
    /// The pane a guard is being judged for: `#{pane_id}`.
    eval_pane: u32,
    /// Programs that end the moment they start: tmux prints the session, and
    /// the session is gone before anyone can ask.
    dying: Vec<String>,
    /// `new-session` answers an error and makes nothing.
    refuse_create: bool,
    /// The pid of the process in a pane, where it is not the default one:
    /// what `respawn-pane -k` changes while the pane keeps its id and tag.
    pane_pids: Vec<(u32, u32)>,
    /// The user keeps dead panes (`remain-on-exit on`): a pane that ends stays,
    /// dead, in its session.
    keep_dead: bool,
    /// The launch pane dies once this many pane lists were answered (with
    /// `keep_dead`): a program that ends during the settle delay.
    die_after_lists: Option<u32>,
    /// Pane lists answered so far.
    lists: u32,
    /// Folders that were there when the host was asked and are gone when the
    /// launch wrapper runs: it exits 97 and the session ends with its pane.
    missing_folders: Vec<String>,
    /// A server hook (`after-new-session`) that splits the new window: a
    /// second pane, which is the active one, and the one the create names
    /// is still the first.
    hook_split: bool,
}

const NO_SERVER: &str = "no server running on /tmp/tmux-1000/default\n";

/// The reply of the agent marker read: the length of the session's marker, then
/// for each pane its tag's length, the tag's hex digits and the pane's pid, as
/// the real listing prints them.
fn marker_reply(server: &Server, session: &Sess) -> String {
    let marker = session.agent.as_deref().unwrap_or("");
    let hex: String = marker
        .chars()
        .filter(|c| matches!(c, '0'..='9' | 'a'..='f'))
        .collect();
    let mut out = format!("A {} {hex}\n", marker.len());
    // The CLI line: the length of the variable and what is left of it after tmux
    // cuts it to `a-z`, `0-9` and `-`.
    let cli = session.cli.as_deref().unwrap_or("");
    let cut: String = cli
        .chars()
        .filter(|c| matches!(c, 'a'..='z' | '0'..='9' | '-'))
        .collect();
    writeln!(out, "C {} {cut}", cli.len()).unwrap();
    for n in &session.pane_ids {
        let tag = session
            .launch_tag
            .as_ref()
            .filter(|(pane, _)| pane == n)
            .map_or("", |(_, tag)| tag.as_str());
        let hex: String = tag
            .chars()
            .filter(|c| matches!(c, '0'..='9' | 'a'..='f'))
            .collect();
        writeln!(out, "P %{n} {} {hex} {}", tag.len(), server.pane_pid(*n)).unwrap();
    }
    out
}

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
            keys: Vec::new(),
            pane_keys: Vec::new(),
            next_pane: 0,
            eval_pane: 0,
            dying: Vec::new(),
            refuse_create: false,
            pane_pids: Vec::new(),
            missing_folders: Vec::new(),
            keep_dead: false,
            die_after_lists: None,
            lists: 0,
            hook_split: false,
        }
    }

    /// The pid of the process in `pane`.
    fn pane_pid(&self, pane: u32) -> u32 {
        self.pane_pids
            .iter()
            .rev()
            .find_map(|(n, pid)| (*n == pane).then_some(*pid))
            .unwrap_or(7000 + pane)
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
            agent: None,
            cli: None,
            command: Vec::new(),
            pane_ids: (0..windows.iter().sum::<u32>())
                .map(|n| self.next_pane + n)
                .collect(),
            launch_tag: None,
            dead: None,
        };
        self.next_pane += windows.iter().sum::<u32>();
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
            "pane_id" => format!("%{}", self.eval_pane),
            "pane_pid" => self.pane_pid(self.eval_pane).to_string(),
            "TAUMINUS_SESSION" => session.and_then(|s| s.token.clone()).unwrap_or_default(),
            // A pane option: the tag, on the one pane that has it.
            "@tauminus_launch" => session
                .and_then(|s| s.launch_tag.as_ref())
                .filter(|(pane, _)| *pane == self.eval_pane)
                .map(|(_, tag)| tag.clone())
                .unwrap_or_default(),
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
            ["list-panes", "-a", "-F", _] => self.list_all_panes(),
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

    /// `list-panes -a`: every pane of every session, in the process format.
    fn list_all_panes(&self) -> Outcome {
        if !self.running || self.sessions.is_empty() {
            return Outcome::exit(1, NO_SERVER.to_owned());
        }
        let mut out = String::new();
        for s in &self.sessions {
            for pane in &s.pane_ids {
                writeln!(
                    out,
                    "Q {} {} ${} %{pane} {} -",
                    self.pid,
                    self.start,
                    s.id,
                    self.pane_pid(*pane)
                )
                .unwrap();
            }
        }
        Outcome::exit(0, out)
    }

    fn new_session(&mut self, args: &[&str]) -> Outcome {
        let (mut name, mut format) = ("0", "");
        let mut environment: Vec<&str> = Vec::new();
        let mut command: Vec<String> = Vec::new();
        let mut at = 1;
        while at < args.len() {
            match args[at] {
                "-d" | "-P" => at += 1,
                "-s" => (name, at) = (args[at + 1], at + 2),
                "-F" => (format, at) = (args[at + 1], at + 2),
                "-e" => {
                    environment.push(args[at + 1]);
                    at += 2;
                }
                "-c" => at += 2,
                // After `--`, every word is the command, and nothing is chained
                // to the create: the tag is a second invocation.
                "--" => {
                    command = args[at + 1..].iter().map(|&w| w.to_owned()).collect();
                    break;
                }
                other => panic!("the model does not know {other:?}"),
            }
        }
        if !self.running {
            self.restart();
        }
        if self.sessions.iter().any(|s| s.name == name) {
            return Outcome::exit(1, format!("duplicate session: {name}\n"));
        }
        if self.refuse_create {
            return Outcome::exit(1, "create session failed: no\n".to_owned());
        }
        let mut session = self.add(name, &[1]);
        let variable = |wanted: &str| {
            environment
                .iter()
                .find_map(|e| e.strip_prefix(wanted)?.strip_prefix('='))
                .map(str::to_owned)
        };
        session.token = variable("TAUMINUS_SESSION");
        session.agent = variable("TAUMINUS_AGENT");
        session.cli = variable("TAUMINUS_AGENT_CLI");
        // The launch wrapper: `/bin/sh -c SCRIPT tauminus-launch TMUX FOLDER KEY
        // PROGRAM...`. It enters the folder (exit 97 when it cannot), tags its
        // own pane `KEY:PID` and becomes the program.
        let mut wrapper_exit = None;
        let mut tag = None;
        let command = if command.first().map(String::as_str) == Some("/bin/sh")
            && command.get(1).map(String::as_str) == Some("-c")
            && command.get(3).map(String::as_str) == Some("tauminus-launch")
        {
            assert_eq!(command[2], crate::host_access::LAUNCH_WRAPPER);
            assert_eq!(command[4], "/usr/bin/tmux", "the host's absolute tmux");
            let folder = &command[5];
            if !folder.is_empty() && self.missing_folders.contains(folder) {
                wrapper_exit = Some(97);
            } else {
                tag = Some(command[6].clone());
            }
            command[7..].to_vec()
        } else {
            command
        };
        session.command = command;
        if self.hook_split {
            // `set-hook -g after-new-session 'split-window'`: a shell pane
            // beside the program's, active, before the reply is printed.
            session.windows = vec![2];
            session.pane_ids.push(self.next_pane);
            self.next_pane += 1;
        }
        if let Some(key) = tag {
            let pane = session.pane_ids[0];
            session.launch_tag = Some((pane, format!("{key}:{}", self.pane_pid(pane))));
        }
        if let Some(made) = self.sessions.iter_mut().find(|s| s.id == session.id) {
            *made = session.clone();
        }
        self.eval_pane = session.pane_ids.first().copied().unwrap_or(0);
        let reply = format!("{}\n", self.expand(format, Some(&session)));
        if wrapper_exit.is_some()
            || session
                .command
                .first()
                .is_some_and(|program| self.dying.contains(program))
        {
            if self.keep_dead {
                // The line was printed, then the program ended, and the user's
                // setting keeps the pane: dead, with the wrapper's status or
                // the program's.
                let status = wrapper_exit.unwrap_or(1);
                if let Some(made) = self.sessions.iter_mut().find(|s| s.id == session.id) {
                    made.dead = Some((session.pane_ids[0], status));
                }
            } else {
                // The line was printed, then the program ended and took the
                // session, and the server with its last session.
                self.sessions.retain(|s| s.id != session.id);
                if self.sessions.is_empty() {
                    self.running = false;
                }
            }
        }
        Outcome::exit(0, reply)
    }

    fn guarded(&mut self, target: &str, guard: &str, then: &str, otherwise: &str) -> Outcome {
        if !self.running {
            return Outcome::exit(1, NO_SERVER.to_owned());
        }
        // tmux evaluates a guard on a session that does not exist as false:
        // the else branch prints, and the target error is not raised.
        let by_name = target
            .strip_prefix('=')
            .and_then(|t| t.strip_suffix(':'))
            .and_then(|name| self.sessions.iter().find(|s| s.name == name));
        let by_pane = target
            .strip_prefix('%')
            .and_then(|n| n.parse::<u32>().ok())
            .and_then(|n| {
                self.sessions
                    .iter()
                    .find(|s| s.pane_ids.contains(&n))
                    .map(|s| (s, n))
            });
        self.eval_pane = by_pane.map_or(0, |(_, n)| n);
        let found = by_pane.map(|(s, _)| s).or(by_name);
        let Some(mut session) = found.or_else(|| self.find(target)).cloned() else {
            assert!(otherwise.contains("MISMATCH"), "{otherwise}");
            return Outcome::Mismatch;
        };
        if by_pane.is_none() && !target.starts_with('%') {
            self.eval_pane = session.pane_ids.first().copied().unwrap_or(0);
        }
        if !self.truth(guard, &session) {
            assert!(otherwise.contains("MISMATCH"), "{otherwise}");
            return Outcome::Mismatch;
        }
        if then.contains("attach-session") {
            return Outcome::Attach(session);
        }
        // The agent marker read: only the length of the value is printed.
        if let Some(rest) = then.strip_prefix("display-message -p -t ") {
            assert!(
                rest.starts_with(&format!("'${}' ", session.id)),
                "the read names the session itself: {then}"
            );
            return Outcome::exit(0, marker_reply(self, &session));
        }
        // The panes of a session: one `K %N <pid> <state> <0|1>` line each.
        if then.starts_with("list-panes -s -t ") {
            // A program that ends while the start settles: its pane is dead
            // from this list on, and kept.
            self.lists += 1;
            if self.keep_dead
                && self.die_after_lists.is_some_and(|n| self.lists > n)
                && let Some(made) = self.sessions.iter_mut().find(|s| s.id == session.id)
                && made.dead.is_none()
            {
                made.dead = Some((made.pane_ids[0], 1));
                session = made.clone();
            }
            // `<0|1>`: whether the pane's tag equals the key the format
            // compares it with, then the pane's own current pid. The tag's
            // own text is never printed.
            let wanted = then
                .split_once("#{==:#{@tauminus_launch},")
                .and_then(|(_, rest)| rest.split_once(":#{pane_pid}}"))
                .map(|(token, _)| token.to_owned())
                .expect("the format compares the launch tag with a key and the pid");
            let mut lines = String::new();
            for n in &session.pane_ids {
                let pid = self.pane_pid(*n);
                let tagged = session
                    .launch_tag
                    .as_ref()
                    .is_some_and(|(pane, tag)| pane == n && *tag == format!("{wanted}:{pid}"));
                let state = match session.dead {
                    Some((pane, status)) if pane == *n => format!("x{status}"),
                    _ => "-".to_owned(),
                };
                writeln!(lines, "K %{n} {pid} {state} {}", u8::from(tagged)).unwrap();
            }
            return Outcome::exit(0, lines);
        }
        if let Some(rest) = then.strip_prefix("rename-session -t ") {
            let name = rest.split('\'').nth(3).expect("the new name, quoted");
            self.sessions
                .iter_mut()
                .find(|s| s.id == session.id)
                .unwrap()
                .name = name.to_owned();
        } else if let Some(rest) = then.strip_prefix("send-keys -t ") {
            let key = rest.rsplit(' ').next().expect("the key");
            self.keys.push((session.id, key.to_owned()));
            // A key to a pane goes to that pane. A key to a session goes to
            // the session's active pane, which is the last one made: the
            // window the user opened last, as in tmux.
            let target = rest
                .split(' ')
                .next()
                .expect("the target")
                .trim_matches('\'');
            let pane = match target.strip_prefix('%').map(str::parse::<u32>) {
                Some(Ok(pane)) => pane,
                _ => session.pane_ids.last().copied().unwrap_or(0),
            };
            self.pane_keys.push((pane, key.to_owned()));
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

/// A change made from outside the start, at a chosen moment.
type Edit = Box<dyn FnOnce() + Send>;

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
    /// Runs once, before the server judges the guard of a changing command
    /// (`if-shell`): the moment between a probe and the action it allows.
    before_action: Option<Hook>,
    /// Runs once, right after a `new-session` ran on the server and before
    /// its reply is read: an edit that comes after the request was sent.
    after_create: Option<Box<dyn FnOnce() + Send>>,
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
    /// Whether each shell channel opened asked for agent forwarding.
    shell_forwards: Vec<bool>,
    /// The fake tmux behind each control stream opened, to script its panes.
    controls: Vec<FakeTmux>,
    /// Programs and folders the host does not have.
    absent_paths: Vec<String>,
    /// Becomes the next exec's answer once a probe (`display-message`) ran.
    garble_after_probe: Option<(Option<u32>, String)>,
    /// The check of the program finds no `tmux` with an absolute path.
    no_tmux_path: bool,
    /// The check of the program prints `T ` with no path and exits 0.
    empty_tmux_answer: bool,
    /// The next this many reads of a session's panes answer nonsense.
    garble_pane_lists: u32,
    /// The next `new-session` runs and its reply is lost.
    lose_create_reply: bool,
    /// The next `new-session` runs and the host answers this instead.
    create_says: Option<(Option<u32>, String)>,
    /// The next exec runs on the server and its reply is lost to a link that
    /// dropped: the channel reports the connection lost.
    lose_next_reply_to_a_dropped_link: bool,
    /// The next changing command runs on the server and its reply never
    /// comes, the channel staying open.
    hold_action_reply: bool,
    /// Opening an exec channel never completes: a request that was not sent.
    stall_open_session: bool,
    /// Channels opened so far, and a change to run when the n-th is opened:
    /// what an edit on another task does between two steps of a start.
    opened: usize,
    edit_on_open: Option<(usize, Edit)>,
    /// Runs when the create command is polled to queue, inside the queueing.
    during_enqueue: Option<Edit>,
    /// Runs as the create command is handed to the channel, after the last
    /// look at the fence and before the start checks it to queue: the last
    /// instant at which another task's change can come first.
    before_enqueue: Option<Edit>,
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
            before_action: None,
            after_create: None,
            garble: None,
            pty_says: None,
            pty_greeting: None,
            pty_fails_after_guard: None,
            pty_stream: PtyStream::Plain,
            pty_echoes_command: false,
            garble_after_create: None,
            garble_after_probe: None,
            shell_forwards: Vec::new(),
            controls: Vec::new(),
            absent_paths: Vec::new(),
            garble_pane_lists: 0,
            lose_create_reply: false,
            no_tmux_path: false,
            empty_tmux_answer: false,
            create_says: None,
            hold_action_reply: false,
            stall_open_session: false,
            opened: 0,
            edit_on_open: None,
            during_enqueue: None,
            before_enqueue: None,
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
                format!("\x1b]777;tauminus-start;{nonce};/dev/pts/7\x07").into_bytes(),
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
        let creating = command.contains("new-session");
        *lock(&self.1) = Some(command);
        let before = creating
            .then(|| self.0.state().before_enqueue.take())
            .flatten();
        if let Some(before) = before {
            before();
        }
        let during = creating
            .then(|| self.0.state().during_enqueue.take())
            .flatten();
        // What runs when the command is polled to queue, which is under the
        // fence's lock when the start queues it.
        Box::pin(async move {
            if let Some(during) = during {
                during();
            }
            Ok(())
        })
    }

    fn stream(self: Box<Self>) -> TerminalStream {
        let command = lock(&self.1).take().unwrap_or_default();
        // The check of an agent's program and folder is `sh`, not tmux.
        let said = words(&command);
        if let Some(at) = said.iter().position(|w| w.starts_with("[ -f \"$1\"")) {
            return self.0.precheck(&said[at + 2], &said[at + 3]);
        }
        let args = tmux_args(&command);
        let (code, text) = {
            let mut state = self.0.state();
            state.seen.push(Seen::Exec(args.clone()));
            if args.first().is_some_and(|a| a == "if-shell")
                && let Some(hook) = state.before_action.take()
            {
                hook(&mut state.server);
            }
            let panes_read = args.first().is_some_and(|a| a == "if-shell")
                && args.iter().any(|a| a.starts_with("list-panes -s"));
            if panes_read && state.garble_pane_lists > 0 {
                state.garble_pane_lists -= 1;
                (Some(0), "nonsense\n".to_owned())
            } else if let Some(garbled) = state.garble.take() {
                (garbled.0, garbled.1)
            } else {
                let answer = match state.server.run(&args) {
                    Outcome::Exit(code, text) => (Some(u32::try_from(code).unwrap()), text),
                    Outcome::Mismatch => (Some(0), "MISMATCH\n".to_owned()),
                    other @ Outcome::Attach(_) => panic!("an exec channel got {other:?}"),
                };
                let answer = match state.create_says.take() {
                    Some(said) if args.first().is_some_and(|a| a == "new-session") => said,
                    said => {
                        state.create_says = said;
                        answer
                    }
                };
                if args.first().is_some_and(|a| a == "display-message") {
                    state.garble = state.garble_after_probe.take();
                }
                if args.first().is_some_and(|a| a == "new-session") {
                    if let Some(hook) = state.after_create.take() {
                        hook();
                    }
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
        self.state().shell_forwards.push(options.forward_agent);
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
            self.state().controls.push(tmux.clone());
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
            let edit = {
                let mut state = host.state();
                state.opened += 1;
                let opened = state.opened;
                match state.edit_on_open.take() {
                    Some((nth, edit)) if nth == opened => Some(edit),
                    other => {
                        state.edit_on_open = other;
                        None
                    }
                }
            };
            if let Some(edit) = edit {
                edit();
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
    /// The host answers the check of an agent's program and folder: 3 for a
    /// program it lacks, 4 for a folder it lacks, else 0.
    fn precheck(&self, program: &str, folder: &str) -> TerminalStream {
        let mut state = self.state();
        state.seen.push(Seen::Exec(vec![
            "precheck".to_owned(),
            program.to_owned(),
            folder.to_owned(),
        ]));
        let code = if state.absent_paths.iter().any(|p| p == program) {
            3
        } else if !folder.is_empty() && state.absent_paths.iter().any(|p| p == folder) {
            4
        } else if state.no_tmux_path {
            5
        } else {
            0
        };
        let empty_answer = state.empty_tmux_answer;
        drop(state);
        let (to_app, events) = mpsc::channel(8);
        let (input, _inputs) = mpsc::channel(1);
        // The check prints the absolute path of the host's tmux.
        if code == 0 {
            let said: &[u8] = if empty_answer {
                b"T \n"
            } else {
                b"T /usr/bin/tmux\n"
            };
            to_app
                .try_send(TerminalEvent::Output(said.to_vec()))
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
    /// The pane the last agent start answered with.
    pane: StdMutex<Option<LaunchPane>>,
    /// What admits an agent start: open until a test turns the guard on.
    admission: Arc<Admission>,
}

/// The saved hosts' decision whether an agent may start: the guard is off
/// until [`Admission::guard`] turns it on, which also bumps the revision the
/// decision's fence watches, as an edit of the host list does.
struct Admission {
    guarded: StdMutex<bool>,
    revision: tokio::sync::watch::Sender<u64>,
    /// The lock the list publishes a change under, which the fence holds from
    /// its check to the end of the queueing.
    order: Arc<StdMutex<()>>,
    /// What happened, in order, for the tests of the boundary.
    log: StdMutex<Vec<&'static str>>,
}

impl Admission {
    fn guard(&self) {
        let _order = lock(&self.order);
        *lock(&self.guarded) = true;
        self.revision.send_modify(|revision| *revision += 1);
        lock(&self.log).push("edit published");
    }

    /// An edit that changes nothing that matters to an agent.
    fn unrelated_edit(&self) {
        let _order = lock(&self.order);
        self.revision.send_modify(|revision| *revision += 1);
        lock(&self.log).push("edit published");
    }
}

impl crate::ports::AgentAdmission for Admission {
    fn admit<'a>(
        &'a self,
        _host: &'a tauminus_domain::HostId,
    ) -> BoxFuture<'a, Result<crate::ports::AdmissionFence, crate::ports::AgentRuntimeError>> {
        Box::pin(async move {
            if *lock(&self.guarded) {
                return Err(crate::ports::AgentRuntimeError::Unavailable(
                    "agents wait for the guard on guarded hosts".into(),
                ));
            }
            Ok(crate::ports::AdmissionFence::new(
                self.revision.subscribe(),
                Arc::clone(&self.order),
            ))
        })
    }
}

fn rig(server: Server) -> Rig {
    let host = Host::new(server);
    let sessions = Arc::new(SessionManager::new(SessionConfig::default()));
    let connections = Arc::new(Connections::new(Arc::new(Connector(host.clone()))));
    let admission = Arc::new(Admission {
        guarded: StdMutex::new(false),
        revision: tokio::sync::watch::channel(0).0,
        order: Arc::default(),
        log: StdMutex::default(),
    });
    let access = SshHosts::new(Arc::new(NoLogins), Arc::clone(&connections));
    access.set_agent_admission(Arc::clone(&admission) as Arc<dyn crate::ports::AgentAdmission>);
    Rig {
        access,
        admission,
        tmuxes: TmuxSessions::new(Arc::clone(&sessions)),
        connections,
        sessions,
        login: login("db", "db.example"),
        topology: Topology::default(),
        pane: StdMutex::new(None),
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
                    agent: false,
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
    // One probe, one read of the agent marker, then one control client
    // whose command carries the guard.
    let seen = rig.host.seen();
    assert!(matches!(&seen[0], Seen::Exec(a) if a[0] == "display-message"));
    assert!(matches!(&seen[1], Seen::Exec(a) if a[0] == "if-shell"));
    let Seen::Control(args) = &seen[2] else {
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
    // The mark follows tmux's whole redraw, not the banner's pair, and the
    // banner is not the session: it is not shown.
    let screen = &bytes[..drawn[0]];
    assert!(!String::from_utf8_lossy(&bytes).contains("Welcome"));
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
    // The view is told: a pane waiting for a fresh screen has no mark to
    // wait for.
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
async fn a_real_attach_behind_a_greeting_still_attaches_and_shows_only_tmux() {
    for greeting in GREETINGS {
        let (rig, key, witness) = pty_rig();
        rig.host.state().pty_greeting = Some(greeting.to_vec());
        let sink = Sink::default();
        let attached = rig
            .attach_into(&rig.login, &key, Some(witness), sink.clone())
            .await
            .unwrap();
        assert!(!is_control(&attached), "{greeting:?}");
        assert!(rig.tmuxes.is_open(&key));
        // What the login printed before tmux ran is not the session.
        until_drawn(&rig, &attached, &sink).await;
        let bytes = sink.bytes();
        // What the view gets starts with tmux's own redraw.
        assert!(bytes.starts_with(b"\x1b[?2026h"), "{greeting:?}: {bytes:?}");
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
        let attach::Confirmed {
            stream: mut confirmed,
            marked: scoped,
            client,
        } = attach::confirm_client(stream, &marker, b"MISMATCH x", None, false)
            .await
            .unwrap();
        assert!(!scoped);
        assert!(client.is_none());
        let mut all = Vec::new();
        while let Ok(Some(TerminalEvent::Output(bytes))) =
            tokio::time::timeout(Duration::from_millis(50), confirmed.events.recv()).await
        {
            all.extend(bytes);
        }
        assert_eq!(all, b"greeting\r\ndrawn", "cut at {cut}");
    }
}

/// A PTY client whose start marker named its terminal: a screen check's
/// token, found after the redraw, becomes the mark that the screen is drawn
/// and never reaches the view. Output before the check, a token-like string
/// in it, and a partial redraw mark nothing.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one client's stream, chunk by chunk, and what the view gets of each"
)]
async fn a_screen_check_s_token_after_the_redraw_marks_it_drawn_and_is_never_shown() {
    let nonce = "0123456789abcdef0123456789abcdef";
    let ack = format!("\x1b]777;tauminus-ack;{nonce}\x07").into_bytes();
    let start = attach_start(nonce);
    let (events_tx, events) = mpsc::channel(16);
    let (input, _input_rx) = mpsc::channel(1);
    let first = [
        &b"Last login: today\r\n"[..],
        &start,
        b";/dev/pts/7\x07\x1b[?1049h",
        &ack,
    ]
    .concat();
    events_tx.send(TerminalEvent::Output(first)).await.unwrap();
    let stream = TerminalStream {
        input,
        events,
        terminator: Box::new(Ended),
    };
    let attach::Confirmed {
        stream: mut confirmed,
        marked,
        client,
    } = attach::confirm_client(stream, &ack, b"MISMATCH x", Some(&start), false)
        .await
        .unwrap();
    assert!(!marked, "tmux before 3.2 marks no first screen");
    let (tty, sentinel) = client.expect("the start marker named the terminal");
    assert_eq!(tty, "/dev/pts/7");
    let check = screen_check::ScreenCheck::new(
        TmuxSessionIdentity {
            key: SessionKey::new(
                HostRef::Saved(tauminus_domain::HostId::parse("web").unwrap()),
                RuntimeInstance::tmux(4000, 1_700_000_000),
                RuntimeId::parse("$3").unwrap(),
            ),
            created_seconds: 1_700_000_101,
        },
        tty,
        false,
        Arc::clone(&sentinel),
    );
    let mut next = async || {
        tokio::time::timeout(Duration::from_millis(200), confirmed.events.recv())
            .await
            .ok()
            .flatten()
    };
    let output = |event: Option<TerminalEvent>| match event {
        Some(TerminalEvent::Output(bytes)) => bytes,
        other => panic!("not output: {other:?}"),
    };
    assert_eq!(output(next().await), b"\x1b[?1049h");

    // What the pane printed before the check, a token from an earlier
    // check among it: shown as it is, and nothing is marked. The client is
    // 4 columns wide, so the token goes in chunks of 3 characters.
    let earlier = check.arm(80).chunks.concat();
    let mut armed = check.arm(4);
    // One chance in about 60^3 a chunk of 3 is in an earlier token.
    while earlier.contains(&armed.chunks[0]) {
        armed = check.arm(4);
    }
    assert_eq!(armed.display_ms, None, "tmux before 3.2 has no -d");
    let token = armed.chunks.concat();
    assert_ne!(earlier, token);
    assert_eq!(
        armed.chunks.iter().map(String::len).collect::<Vec<_>>(),
        [3, 3, 3, 2]
    );
    let pane = format!("$ echo {earlier}\r\n");
    events_tx
        .send(TerminalEvent::Output(pane.clone().into_bytes()))
        .await
        .unwrap();
    let mut echoed = Vec::new();
    while let Some(event) = next().await {
        echoed.extend(output(Some(event)));
    }
    assert_eq!(echoed, pane.as_bytes());

    // The redraw tmux was asked for, cut before its last row: no mark.
    events_tx
        .send(TerminalEvent::Output(b"\x1b[H$ vim\x1b[K\r\n".to_vec()))
        .await
        .unwrap();
    assert_eq!(output(next().await), b"\x1b[H$ vim\x1b[K\r\n");
    assert!(next().await.is_none(), "a partial redraw marks nothing");

    // Its last row, then the message with the first chunk, cut in two;
    // then each later chunk in a message of its own, the last one marking
    // the screen drawn.
    let (head, tail) = armed.chunks[0].as_bytes().split_at(1);
    events_tx
        .send(TerminalEvent::Output(
            [&b"\x1b[K\x1b[30m\x1b[43m\r\n"[..], head].concat(),
        ))
        .await
        .unwrap();
    events_tx
        .send(TerminalEvent::Output([tail, &b"\x1b[m"[..]].concat()))
        .await
        .unwrap();
    let mut shown = Vec::new();
    for chunk in &armed.chunks[1..] {
        while let Some(event) = next().await {
            match event {
                TerminalEvent::Output(bytes) => shown.extend(bytes),
                other => panic!("marked before the last chunk: {other:?}"),
            }
        }
        events_tx
            .send(TerminalEvent::Output(
                [&b"\x1b[30m\x1b[43m\r"[..], chunk.as_bytes(), b"\x1b[m"].concat(),
            ))
            .await
            .unwrap();
    }
    loop {
        match next().await {
            Some(TerminalEvent::Output(bytes)) => shown.extend(bytes),
            Some(TerminalEvent::Drawn) => break,
            other => panic!("no mark: {other:?} after {shown:?}"),
        }
    }
    let mut expected = [&b"\x1b[K\x1b[30m\x1b[43m\r\n"[..], b"   \x1b[m"].concat();
    for chunk in &armed.chunks[1..armed.chunks.len() - 1] {
        expected.extend_from_slice(b"\x1b[30m\x1b[43m\r");
        expected.extend(std::iter::repeat_n(b' ', chunk.len()));
        expected.extend_from_slice(b"\x1b[m");
    }
    expected.extend_from_slice(b"\x1b[30m\x1b[43m\r  ");
    assert_eq!(shown, expected);
    assert_eq!(output(next().await), b"\x1b[m");
    // Found once: the same token again is output.
    events_tx
        .send(TerminalEvent::Output(token.clone().into_bytes()))
        .await
        .unwrap();
    let mut again = Vec::new();
    while let Some(event) = next().await {
        again.extend(output(Some(event)));
    }
    assert_eq!(again, token.as_bytes());
    drop(events_tx);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(check.ended(), "the stream ended, and the check with it");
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
    Start,
    Cancel,
}

/// Runs `act` against a host that holds its reply (after the command ran) or
/// never opens a channel (before anything was sent), revokes, and returns what
/// the call said and the server as it is.
#[expect(clippy::too_many_lines, reason = "one table of acts, each one call")]
async fn interrupted(act: Act, cause: Revoke, after_send: bool) -> (Result<(), TmuxError>, Server) {
    let mut server = Server::new("3.4");
    let session = server.add("work", &[1]);
    server.add("other", &[1]);
    let (key, witness) = server.key(&session);
    let pane = LaunchPane {
        id: PaneId(session.pane_ids[0]),
        pid: server.pane_pid(session.pane_ids[0]),
    };
    // The agent's pane carries the launch tag its start gave it.
    server
        .sessions
        .iter_mut()
        .find(|s| s.id == session.id)
        .unwrap()
        .launch_tag = Some((
        session.pane_ids[0],
        format!(
            "{}:{}",
            agent::start_of(&["/usr/bin/claude"]).agent,
            pane.pid
        ),
    ));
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
                Act::Start | Act::Cancel => {
                    drop(dial);
                    let link = crate::host_access::AgentLink {
                        host: login.host.clone(),
                        connection: rig.link().await,
                        mode: rig.connections.gate(&login.host).mode.subscribe(),
                        sign_in: Some(LiveKey::of(&login)),
                    };
                    if matches!(act, Act::Start) {
                        rig.access
                            .start_on(&link, &agent::start_of(&["/usr/bin/claude"]))
                            .await
                            .map(drop)
                    } else {
                        rig.access
                            .send_on(
                                &link,
                                &key,
                                pane,
                                crate::ports::CancelKey::Escape,
                                agent::start_of(&["/usr/bin/claude"]).agent.as_str(),
                            )
                            .await
                    }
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
            Act::End | Act::Rename | Act::Cancel => {
                s.args().first().is_some_and(|a| a == "if-shell")
            }
            Act::Create | Act::Start => s.args().first().is_some_and(|a| a == "new-session"),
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
    for act in [Act::End, Act::Rename, Act::Create, Act::Start, Act::Cancel] {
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
                Act::Start => assert!(
                    server
                        .sessions
                        .iter()
                        .any(|s| s.name == "tauminus-agent-01234567"),
                    "the session was made"
                ),
                Act::Cancel => assert_eq!(server.keys.len(), 1, "the key was sent"),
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
                    agent: None,
                    cli: None,
                    command: Vec::new(),
                    pane_ids: vec![900],
                    launch_tag: None,
                    dead: None,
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
async fn create_launches_the_selected_shell_with_its_arguments() {
    let mut rig = rig(Server::new("3.4"));
    rig.login.target.session.shell = Some(("/bin/zsh".into(), vec!["-l".into()]));
    rig.create("work", None).await.unwrap();
    let seen = rig.host.seen();
    let command = seen
        .iter()
        .map(Seen::args)
        .find(|args| args.first().is_some_and(|a| a == "new-session"))
        .unwrap();
    assert!(
        command.ends_with(&[
            "/bin/sh".to_owned(),
            "-c".to_owned(),
            "exec '/bin/zsh' '-l'".to_owned()
        ]),
        "{command:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_real_tmux_pane_executes_the_chosen_program_and_arguments() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let shell = dir.path().join("chosen shell's path");
    let output = dir.path().join("observed");
    std::fs::write(&shell, "#!/bin/sh\nprintf '%s\\n' \"$0\" \"$2\" > \"$1\"\n").unwrap();
    std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o700)).unwrap();
    let argument = "one literal argument ; $HOME";
    let mut rig = rig(Server::new("3.4"));
    rig.login.target.session.shell = Some((
        shell.to_str().unwrap().into(),
        vec![output.to_str().unwrap().into(), argument.into()],
    ));
    rig.create("work", None).await.unwrap();
    let seen = rig.host.seen();
    let command = seen
        .iter()
        .map(Seen::args)
        .find(|args| args.first().is_some_and(|a| a == "new-session"))
        .unwrap();
    let result = tokio::process::Command::new("tmux")
        .args(["-f", "/dev/null", "-S"])
        .arg(dir.path().join("socket"))
        .args(command)
        .env_remove("TMUX")
        .env("SHELL", "/bin/sh")
        .output()
        .await;
    let launched = match result {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        other => other.unwrap(),
    };
    assert!(
        launched.status.success(),
        "{}",
        String::from_utf8_lossy(&launched.stderr)
    );
    let expected = format!("{}\n{argument}\n", shell.display());
    tokio::time::timeout(Duration::from_secs(3), async {
        while std::fs::read_to_string(&output).as_deref().ok() != Some(&expected) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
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

mod agent {
    //! Agent sessions: a start that runs one agent, and a key sent by the
    //! verified key. Nothing here attaches.

    use tauminus_domain::agent_launch::LaunchToken;

    use super::*;
    use crate::host_access::agent_error;
    use crate::host_links::TmuxSessionIdentity;
    use crate::ports::{AgentRuntimeError, AgentTmux, AgentTmuxStart, CancelKey};

    const SESSION: &str = "0123456789abcdef0123456789abcdef";
    const AGENT: &str = "fedcba9876543210fedcba9876543210";

    pub(super) fn start_of(argv: &[&str]) -> AgentTmuxStart {
        AgentTmuxStart {
            name: SessionName::parse("tauminus-agent-01234567").unwrap(),
            folder: Some("/srv/web".into()),
            session: LaunchToken::parse(SESSION).unwrap(),
            agent: LaunchToken::parse(AGENT).unwrap(),
            cli: tauminus_domain::agent_launch::AgentCli::ClaudeCode,
            argv: argv.iter().map(|&w| w.to_owned()).collect(),
        }
    }

    impl Rig {
        pub(super) async fn link(&self) -> Arc<dyn SshConnection> {
            let dial = self
                .connections
                .reserve_dial(&self.login.host)
                .await
                .unwrap();
            dial.connect(
                &self.login,
                prompter(),
                Arc::clone(&self.login.credentials),
                false,
            )
            .await
            .unwrap()
        }

        /// A link as the app takes one: open, with the host's epoch and the
        /// sign-in to race an action against.
        pub(super) async fn agent_link(&self) -> crate::host_access::AgentLink {
            crate::host_access::AgentLink {
                host: self.login.host.clone(),
                connection: self.link().await,
                mode: self.connections.gate(&self.login.host).mode.subscribe(),
                sign_in: Some(LiveKey::of(&self.login)),
            }
        }

        async fn start_agent(
            &self,
            start: &AgentTmuxStart,
        ) -> Result<TmuxSessionIdentity, TmuxError> {
            let (identity, pane) = self
                .access
                .start_on(&self.agent_link().await, start)
                .await?;
            *lock(&self.pane) = pane;
            Ok(identity)
        }

        async fn send(&self, key: &SessionKey, cancel: CancelKey) -> Result<(), TmuxError> {
            let pane = lock(&self.pane).expect("the start answered with a pane");
            self.access
                .send_on(
                    &self.agent_link().await,
                    key,
                    pane,
                    cancel,
                    start_of(&["/usr/bin/claude"]).agent.as_str(),
                )
                .await
        }
    }

    /// Words a shell, tmux or a format would read as more than one thing.
    const AWKWARD: [&str; 15] = [
        "/home/dev/.local/bin/claude",
        "--permission-mode",
        "default",
        "opus 4; rm -rf /",
        "$(touch x)",
        "it's",
        "*",
        "",
        "a;b",
        r"a\b",
        "#(x)",
        "#{pid}",
        "%Y",
        "h\u{e9}llo \u{1f916}",
        "--",
    ];

    #[tokio::test]
    async fn a_start_makes_one_detached_session_that_runs_the_argv_as_words() {
        let rig = rig(Server::new("3.4"));
        let made = rig.start_agent(&start_of(&AWKWARD)).await.unwrap();

        let server = rig.server();
        let [session] = server.sessions.as_slice() else {
            panic!("one session expected, got {:?}", server.sessions);
        };
        assert_eq!(session.command, AWKWARD);
        assert_eq!(session.agent.as_deref(), Some(AGENT));
        assert_eq!(session.token.as_deref(), Some(SESSION));
        // The key is what the server says: its instance and the session id.
        assert_eq!(
            (made.key.clone(), made.created_seconds),
            server.key(session)
        );
        // The exact arguments tmux got: the environment, the folder, then the
        // command after `--`, each word as it was.
        let created: Vec<_> = rig
            .host
            .seen()
            .into_iter()
            .filter(|s| s.args().first().is_some_and(|a| a == "new-session"))
            .collect();
        let [Seen::Exec(args)] = created.as_slice() else {
            panic!("one new-session expected, got {created:?}");
        };
        let mut expected: Vec<String> = [
            "new-session",
            "-d",
            "-P",
            "-F",
            "P #{pid} #{start_time} #{session_id} #{session_created} #{pane_id} #{pane_pid}",
            "-s",
            "tauminus-agent-01234567",
            "-e",
            &format!("TAUMINUS_SESSION={SESSION}"),
            "-e",
            &format!("TAUMINUS_AGENT={AGENT}"),
            // Which CLI it is, by closed id, for a later run that finds it.
            "-e",
            "TAUMINUS_AGENT_CLI=claude-code",
            // No forwarded agent reaches the program, whatever the server has.
            "-e",
            "SSH_AUTH_SOCK=",
            "-e",
            "SSH_AGENT_PID=",
            "-e",
            "GPG_AGENT_INFO=",
            "-e",
            "KRB5CCNAME=",
            "-e",
            "SSH_ASKPASS=",
            "-c",
            "/srv/web",
            "--",
        ]
        .map(str::to_owned)
        .to_vec();
        // The pane runs the launch wrapper: a constant script, and every
        // other word of the launch, the folder and the agent's words included,
        // a positional parameter after it.
        expected.extend(
            [
                "/bin/sh",
                "-c",
                crate::host_access::LAUNCH_WRAPPER,
                "tauminus-launch",
                "/usr/bin/tmux",
                "/srv/web",
                AGENT,
            ]
            .map(str::to_owned),
        );
        expected.extend(AWKWARD.map(str::to_owned));
        // Nothing is chained to the create: a `;` in this invocation would be
        // a second tmux command. The pane tags itself, so no command of ours
        // writes the tag: the only commands after the create read the panes.
        assert_eq!(args, &expected);
        let seen = rig.host.seen();
        assert!(
            seen.iter().all(|s| s
                .args()
                .iter()
                .all(|a| !a.contains("set-option") || a == crate::host_access::LAUNCH_WRAPPER)),
            "{seen:?}"
        );
        // Nothing attached, and no `-A` joined an existing session.
        assert_eq!(rig.host.clients(), 0);
        assert!(!args.iter().any(|a| a == "-A" || a == "attach-session"));
    }

    impl Rig {
        async fn attach_agent(
            &self,
            key: &SessionKey,
            witness: u64,
        ) -> Result<Attached, TmuxError> {
            let dial = self
                .connections
                .reserve_dial(&self.login.host)
                .await
                .unwrap();
            self.tmuxes
                .attach(
                    dial,
                    &self.login,
                    AttachRequest {
                        key: key.clone(),
                        witness: Some(witness),
                        size: TerminalSize::new(100, 30).unwrap(),
                        agent: true,
                    },
                    prompter(),
                    self.topology.clone(),
                    Sink::default(),
                    &self.access,
                )
                .await
        }
    }

    /// An agent runtime that starts nothing: only the records and the streams of
    /// the use case are under test.
    struct NoRuntime;

    impl crate::ports::AgentRuntime for NoRuntime {
        fn start<'a>(
            &'a self,
            _: &'a crate::ports::AgentStart,
        ) -> BoxFuture<'a, Result<crate::ports::AgentStarted, AgentRuntimeError>> {
            Box::pin(async { Err(AgentRuntimeError::Unavailable("no runtime".into())) })
        }
        fn cancel<'a>(
            &'a self,
            _: &'a SessionKey,
            _: Option<tauminus_domain::agent_launch::AgentCli>,
            _: Option<LaunchPane>,
            _: Option<&'a LaunchToken>,
        ) -> BoxFuture<'a, Result<(), AgentRuntimeError>> {
            Box::pin(async { Err(AgentRuntimeError::Unavailable("no runtime".into())) })
        }
        fn reconcile_one<'a>(
            &'a self,
            _: &'a HostRef,
        ) -> BoxFuture<'a, Result<Option<crate::ports::Reconciled>, AgentRuntimeError>> {
            Box::pin(async { Ok(None) })
        }
        fn host_removed(&self, _: &HostRef) {}
        fn locate_pane<'a>(
            &'a self,
            _: &'a SessionKey,
            _: Option<&'a LaunchToken>,
        ) -> BoxFuture<'a, Result<Option<LaunchPane>, AgentRuntimeError>> {
            Box::pin(async { Ok(None) })
        }
    }

    /// A screen model that reads two screens: "Thinking" is Working, and a
    /// "Do you want to proceed" prompt needs input. It stands for the real model,
    /// which the desktop tests run, so that the path under test here is the attach.
    struct Reads;

    struct ReadsTap(mpsc::Sender<crate::ports::PaneSignal>);

    impl crate::ports::OutputTap for ReadsTap {
        fn output(&self, bytes: &[u8]) {
            use tauminus_domain::agent_status::{
                Evidence, HostTime, InputKind, ScreenReport, Stamp,
            };
            let text = String::from_utf8_lossy(bytes);
            let report = if text.contains("Do you want to proceed") {
                ScreenReport::NeedsInput(Some(InputKind::Permission))
            } else if text.contains("Thinking") {
                ScreenReport::Working
            } else {
                return;
            };
            let _ = self.0.try_send(crate::ports::PaneSignal::Evidence {
                evidence: Evidence::Screen(
                    Stamp {
                        seq: 1,
                        at: HostTime(1),
                    },
                    report,
                ),
                rule: None,
            });
        }
        fn resize(&self, _: TerminalSize) {}
        fn end(&self) {}
    }

    impl crate::ports::ScreenModel for Reads {
        fn watch(
            &self,
            _: &HostRef,
            _: &str,
            _: TerminalSize,
            signals: mpsc::Sender<crate::ports::PaneSignal>,
        ) -> Arc<dyn crate::ports::OutputTap> {
            Arc::new(ReadsTap(signals))
        }
    }

    /// The production path of an agent started by the app and shown with no journal
    /// helper on the host: the attach takes control mode (agent flag, `-E`, no
    /// forwarding), the control client registers each pane by its own launch tag,
    /// and `show_pane` (what the pane command calls) holds the first screen, reads
    /// the tag, joins the agent's pane to its record and replays the screen. The
    /// permission prompt shows as the record's status and no fill goes into the
    /// pane. A shell window of the same session has no tag: it joins nothing, and
    /// the screen it shows is not the status.
    #[tokio::test]
    async fn an_agent_prompt_shows_in_the_list_through_the_control_attach_with_no_helper() {
        use tauminus_domain::agent_status::Activity;
        let rig = rig(Server::new("3.4"));
        let made = rig
            .start_agent(&start_of(&["/usr/bin/claude"]))
            .await
            .unwrap();
        let agents = Arc::new(crate::agents::AgentSessions::new(
            Arc::new(NoRuntime),
            Arc::clone(&rig.sessions),
            || tauminus_domain::agent_status::HostTime(1),
        ));
        agents
            .discovered(
                made.key.clone(),
                Some(LaunchToken::parse(AGENT).unwrap()),
                Some(tauminus_domain::agent_launch::AgentCli::ClaudeCode),
                None,
            )
            .unwrap();
        // Window 1 holds the agent, window 2 a shell.
        rig.host.state().server.sessions[0].windows = vec![1, 1];
        let attached = rig
            .attach_agent(&made.key, made.created_seconds)
            .await
            .unwrap();
        let AttachedHow::Control(opened) = &attached.how else {
            panic!("an agent session of single panes takes control mode: {attached:?}");
        };
        // What the control client sees of each pane: the agent's carries the tag.
        let tmux = rig.host.state().controls.last().unwrap().clone();
        {
            let mut state = tmux.state();
            state.tagged.insert(0);
            state.launch_replies.insert(0, format!("{AGENT}4242 4242"));
            state
                .screens
                .insert(0, vec!["Do you want to proceed?".to_owned()]);
            state.screens.insert(1, vec!["Thinking".to_owned()]);
        }
        let size = TerminalSize::default();
        let mut shown = Vec::new();
        for window in &opened.windows {
            let session = agents
                .show_pane(
                    &rig.tmuxes,
                    &Reads,
                    opened.control,
                    window.window,
                    window.pane,
                    size,
                    Sink::default(),
                )
                .await
                .unwrap();
            shown.push(session);
        }
        for _ in 0..200 {
            if agents.rows()[0].state.activity() == Activity::NeedsInput {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        let rows = agents.rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].state.activity(),
            Activity::NeedsInput,
            "the prompt of the agent's pane, not the shell's screen, is the status"
        );
        assert_eq!(rows[0].attached, Some(shown[0]), "the agent's pane stream");
        // Both streams are agent streams (the session is): no fill goes into either.
        let fill = crate::fill::tests::fill_over(Arc::clone(&rig.sessions)).await;
        for session in &shown {
            assert!(rig.sessions.meta(*session).unwrap().agent);
            assert!(matches!(
                fill.offer(*session).await,
                Err(crate::FillError::AgentPane)
            ));
            assert!(matches!(
                fill.type_password(*session, 0).await,
                Err(crate::FillError::AgentPane)
            ));
        }
        rig.close(&attached);
    }

    #[tokio::test]
    async fn an_agent_session_attaches_in_control_mode_and_on_a_flagged_pty_where_it_cannot() {
        let mut rig = rig(Server::new("3.4"));
        // The host setting is on: a plain session forwards the agent.
        rig.login.target.session.forward_agent = true;
        let made = rig
            .start_agent(&start_of(&["/usr/bin/claude"]))
            .await
            .unwrap();
        // Starting opened no shell channel, so asked for no forwarding.
        assert_eq!(rig.host.state().shell_forwards, Vec::<bool>::new());

        // The backend's own record says so: the request carries the flag. A
        // session of one window and one pane takes control mode, so the agent's
        // pane is a stream of its own, with the attach not applying tmux's
        // update-environment list (`-E`) and no shell channel opened at all, so
        // nothing forwards the agent.
        let agent = rig
            .attach_agent(&made.key, made.created_seconds)
            .await
            .unwrap();
        assert!(is_control(&agent), "{agent:?}");
        let control = rig
            .host
            .seen()
            .into_iter()
            .find_map(|seen| match seen {
                Seen::Control(args) => Some(args),
                _ => None,
            })
            .unwrap();
        assert!(
            control
                .iter()
                .any(|word| word.starts_with("attach-session -E -t ")),
            "{control:?}"
        );
        assert_eq!(rig.host.state().shell_forwards, Vec::<bool>::new());
        rig.close(&agent);

        // Where control mode is not possible (a split window) tmux's own client on
        // a PTY carries it, flagged, with forwarding off.
        rig.host.state().server.sessions[0].windows = vec![1, 2];
        let agent = rig
            .attach_agent(&made.key, made.created_seconds)
            .await
            .unwrap();
        let AttachedHow::Pty(session) = agent.how else {
            panic!("an agent in a split window attaches on a PTY: {agent:?}");
        };
        assert!(rig.sessions.meta(session).unwrap().agent);
        // The attach does not let tmux apply its update-environment list to
        // the agent's session.
        let command = rig
            .host
            .seen()
            .into_iter()
            .find_map(|seen| match seen {
                Seen::Pty(args) => Some(args),
                _ => None,
            })
            .unwrap();
        assert!(
            command
                .iter()
                .any(|word| word.starts_with("attach-session -E -t ")),
            "{command:?}"
        );
        // Only the agent's shell channel was opened, with forwarding off
        // although the host's setting is on.
        assert_eq!(rig.host.state().shell_forwards, [false]);
        assert!(rig.login.target.session.forward_agent);
        rig.sessions.close(session).unwrap();

        // A plain session of the same host, one pane in one window, takes
        // control mode, and a split one a PTY that still forwards.
        let mut plain_server = Server::new("3.4");
        let plain_session = plain_server.add("plain", &[1]);
        let (plain_key, witness) = plain_server.key(&plain_session);
        rig.host.state().server = plain_server;
        let plain = rig.attach(&plain_key, Some(witness)).await.unwrap();
        assert!(is_control(&plain));
        rig.close(&plain);
        rig.host.state().server.sessions[0].windows = vec![1, 2];
        let plain = rig.attach(&plain_key, Some(witness)).await.unwrap();
        assert_eq!(rig.host.state().shell_forwards, [false, true]);
        let AttachedHow::Pty(session) = plain.how else {
            panic!("{plain:?}");
        };
        assert!(!rig.sessions.meta(session).unwrap().agent);
    }

    /// After a restart the app has no record of the agent sessions that
    /// kept running on the host: the session's own marker says what it is.
    #[tokio::test]
    async fn a_session_that_carries_the_agent_marker_is_an_agent_s_without_any_record() {
        use tauminus_domain::agent_launch::AgentCli;
        let mut rig = rig(Server::new("3.4"));
        rig.login.target.session.forward_agent = true;
        let made = rig
            .start_agent(&start_of(&["/usr/bin/claude"]))
            .await
            .unwrap();
        // A fresh run: the request is the plain one the view makes. The marker
        // reaches the attach, which takes control mode for a session of one pane.
        let attached = rig
            .attach(&made.key, Some(made.created_seconds))
            .await
            .unwrap();
        assert!(is_control(&attached), "{attached:?}");
        assert!(attached.session_marked);
        // The marker is read as the launch key the start gave the session.
        assert_eq!(
            attached.session_key,
            Some(LaunchToken::parse(AGENT).unwrap())
        );
        // And the CLI the start launched, which the start recorded in the
        // session's environment.
        assert_eq!(
            rig.host.state().server.sessions[0].cli.as_deref(),
            Some("claude-code")
        );
        assert_eq!(attached.session_cli, Some(AgentCli::ClaudeCode));
        rig.close(&attached);
        // A session an earlier version started has no variable: no CLI. Anything
        // else than exactly one id of the closed list is no CLI either.
        let cli_of = async |rig: &mut Rig, value: Option<&str>| {
            rig.host.state().server.sessions[0].cli = value.map(str::to_owned);
            let attached = rig
                .attach(&made.key, Some(made.created_seconds))
                .await
                .unwrap();
            rig.close(&attached);
            attached.session_cli
        };
        assert_eq!(cli_of(&mut rig, None).await, None);
        for cli in AgentCli::ALL {
            assert_eq!(cli_of(&mut rig, Some(cli.id())).await, Some(cli));
        }
        for hostile in [
            "",
            "Claude-Code",
            "claude-code\n",
            "claude-code ",
            "claude_code",
            "claude-code,codex",
            "#(touch x)",
            "#{pid}",
            "claude-code#{pid}",
            "unknown",
            "agent\u{1f916}",
            "x,y}",
            "0",
        ] {
            assert_eq!(cli_of(&mut rig, Some(hostile)).await, None, "{hostile:?}");
        }
        rig.host.state().server.sessions[0].cli = Some("claude-code".to_owned());
        // In a split window it takes a PTY.
        rig.host.state().server.sessions[0].windows = vec![1, 2];
        let attached = rig
            .attach(&made.key, Some(made.created_seconds))
            .await
            .unwrap();
        let AttachedHow::Pty(session) = attached.how else {
            panic!("a marked split session attaches on a PTY: {attached:?}");
        };
        assert!(rig.sessions.meta(session).unwrap().agent);
        // The session itself carries the marker: a start made it.
        assert!(attached.session_marked);
        assert_eq!(rig.host.state().shell_forwards, [false]);
        // The fill's own rule: no password is offered to a session so
        // flagged, and none is typed when the command is called directly.
        let fill = crate::fill::tests::fill_over(Arc::clone(&rig.sessions)).await;
        assert!(matches!(
            fill.offer(session).await,
            Err(crate::FillError::AgentPane)
        ));
        assert!(matches!(
            fill.type_password(session, 0).await,
            Err(crate::FillError::AgentPane)
        ));
        rig.sessions.close(session).unwrap();

        // A value that looks like "off", like a format, or like a command is
        // still the marker: only its being there counts.
        for value in ["0", "", "#(touch x)", "#{pid}", "two\nlines", "x,y}"] {
            rig.host.state().server.sessions[0].agent = Some(value.to_owned());
            // The marker alone is under test: the launch's own pane tag would
            // mark the session by itself.
            rig.host.state().server.sessions[0].launch_tag = None;
            let attached = rig
                .attach(&made.key, Some(made.created_seconds))
                .await
                .unwrap();
            let marked = !value.is_empty();
            assert_eq!(attached.session_marked, marked, "{value:?}");
            // None of these values is a key, whatever they hold.
            assert_eq!(attached.session_key, None, "{value:?}");
            rig.close(&attached);
        }
    }

    /// A pane the launch wrapper tagged keeps its tag when tmux moves it into
    /// another session (`move-pane`, `join-pane`, `break-pane`), and the session
    /// has no `TAUMINUS_AGENT`. The pane's tag marks the attach as an agent's:
    /// tmux's own client on a PTY, forwarding off, and the fill refuses it, for
    /// the offer and for the typing. A plain pane of the same session is not told
    /// apart by tmux's one client, so the whole attach is the agent's; an agent a
    /// user started by hand in a plain pane has no tag and keeps the plain rules.
    #[tokio::test]
    async fn a_tagged_pane_in_an_unmarked_session_makes_the_attach_an_agent_s() {
        const LAUNCH: &str = "fedcba9876543210fedcba9876543210";
        let mut rig = rig(Server::new("3.4"));
        rig.login.target.session.forward_agent = true;
        let mut server = rig.server();
        let session = server.add("ordinary", &[1]);
        let (key, witness) = server.key(&session);
        rig.host.state().server = server;
        // One plain pane: a normal attach.
        let plain = rig.attach(&key, Some(witness)).await.unwrap();
        assert!(is_control(&plain));
        rig.close(&plain);

        // An agent's pane is moved in: the session has no marker, the pane's tag
        // is there.
        let pane = {
            let mut state = rig.host.state();
            let pane = state.server.sessions[0].pane_ids[0];
            let pid = state.server.pane_pid(pane);
            state.server.sessions[0].launch_tag = Some((pane, format!("{LAUNCH}:{pid}")));
            assert!(state.server.sessions[0].agent.is_none());
            pane
        };
        let attached = rig.attach(&key, Some(witness)).await.unwrap();
        let pid = rig.host.state().server.pane_pid(pane);
        // The tag names the pane's own process: a launch pane of the session, the
        // one a record's ownership of this PTY is checked against.
        assert_eq!(
            attached.launches,
            [PaneLaunch {
                server: attached.key.clone(),
                agent: LaunchToken::parse(LAUNCH).unwrap(),
                pane: LaunchPane {
                    id: PaneId(pane),
                    pid,
                },
            }]
        );
        // Protected by the pane's tag only: the session carries no marker.
        assert!(!attached.session_marked);
        // Control mode carries it, and the tagged pane is told by its tag.
        assert!(is_control(&attached), "{attached:?}");
        rig.close(&attached);
        // Where control mode cannot, a PTY does, flagged.
        rig.host.state().server.sessions[0].windows = vec![1, 2];
        let attached = rig.attach(&key, Some(witness)).await.unwrap();
        let AttachedHow::Pty(session) = attached.how else {
            panic!("a split session with a tagged pane attaches on a PTY: {attached:?}");
        };
        assert!(rig.sessions.meta(session).unwrap().agent);
        assert_eq!(rig.host.state().shell_forwards.last(), Some(&false));
        let fill = crate::fill::tests::fill_over(Arc::clone(&rig.sessions)).await;
        assert!(matches!(
            fill.offer(session).await,
            Err(crate::FillError::AgentPane)
        ));
        assert!(matches!(
            fill.type_password(session, 0).await,
            Err(crate::FillError::AgentPane)
        ));
        rig.sessions.close(session).unwrap();

        // A tag that names another pid (copied, or left by an older process) is
        // still a tag, and protects the stream, but is no launch pane.
        rig.host.state().server.sessions[0].launch_tag =
            Some((pane, format!("{LAUNCH}:{}", pid + 1)));
        let copied = rig.attach(&key, Some(witness)).await.unwrap();
        assert_eq!(copied.launches.len(), 0);
        let AttachedHow::Pty(stream) = copied.how else {
            panic!("{copied:?}");
        };
        assert!(rig.sessions.meta(stream).unwrap().agent);
        rig.sessions.close(stream).unwrap();
    }

    /// A split session attaches on tmux's own client (a PTY): it shows whichever
    /// pane is active, and its writes go to that pane when they arrive. What the
    /// attach found is a snapshot: an agent's pane moved in afterwards and
    /// selected leaves the stream's `agent` flag false. The stream is a tmux
    /// client in itself, so no password fill goes to it, before or after the
    /// move, for the offer and for the typing.
    #[tokio::test]
    async fn a_tmux_client_gets_no_fill_before_or_after_an_agent_pane_moves_into_it() {
        let rig = rig(Server::new("3.4"));
        let mut server = rig.server();
        let session = server.add("split", &[1, 2]);
        let (key, witness) = server.key(&session);
        rig.host.state().server = server;
        let attached = rig.attach(&key, Some(witness)).await.unwrap();
        let AttachedHow::Pty(stream) = attached.how else {
            panic!("a split session attaches on a PTY: {attached:?}");
        };
        let meta = rig.sessions.meta(stream).unwrap();
        assert!(meta.tmux_client && !meta.agent);
        let fill = crate::fill::tests::fill_over(Arc::clone(&rig.sessions)).await;
        let denied = async |when: &str| {
            assert!(
                matches!(fill.offer(stream).await, Err(crate::FillError::TmuxClient)),
                "offer {when}"
            );
            assert!(
                matches!(
                    fill.type_password(stream, 0).await,
                    Err(crate::FillError::TmuxClient)
                ),
                "type {when}"
            );
        };
        denied("before the move").await;

        // An agent's pane is moved into the session and selected: the stream
        // keeps the flag it was made with, and the fill still refuses.
        {
            let mut state = rig.host.state();
            let pane = *state.server.sessions[0].pane_ids.last().unwrap();
            state.server.sessions[0].launch_tag =
                Some((pane, "fedcba9876543210fedcba9876543210:77".to_owned()));
        }
        assert!(!rig.sessions.meta(stream).unwrap().agent);
        denied("after the move").await;
        rig.sessions.close(stream).unwrap();
    }

    #[tokio::test]
    async fn a_session_without_the_marker_stays_a_normal_attach() {
        let rig = rig(Server::new("3.4"));
        let mut server = rig.server();
        let session = server.add("plain", &[1]);
        let (key, witness) = server.key(&session);
        rig.host.state().server = server;
        let attached = rig.attach(&key, Some(witness)).await.unwrap();
        assert!(is_control(&attached));
        rig.close(&attached);
    }

    #[tokio::test]
    async fn a_marker_read_that_the_host_cannot_settle_attaches_nothing() {
        let rig = rig(Server::new("3.4"));
        let mut server = rig.server();
        let session = server.add("plain", &[1]);
        let (key, witness) = server.key(&session);
        rig.host.state().server = server;
        // The probe answers, and the marker read after it is nonsense.
        {
            let mut state = rig.host.state();
            state.garble_after_probe = Some((Some(0), "A banana\n".to_owned()));
        }
        let failed = rig.attach(&key, Some(witness)).await;
        assert!(
            matches!(failed, Err(TmuxError::CheckFailed(_))),
            "{failed:?}"
        );
        assert_eq!(rig.host.clients(), 0);
    }

    #[tokio::test]
    async fn a_launch_the_host_side_cannot_run_exactly_sends_nothing() {
        let rig = rig(Server::new("3.4"));
        let many: Vec<String> = (0..131).map(|n| format!("--{n}")).collect();
        let mut cases: Vec<AgentTmuxStart> = [
            // Not absolute: found through whatever PATH tmux's server has.
            vec!["claude"],
            vec!["./claude"],
            // A path a single-word `default-shell -c` would split or expand.
            vec!["/opt/my tools/claude"],
            vec!["/opt/$HOME/claude"],
            vec!["/opt/a;b"],
            vec!["/opt/a'b"],
            // `env` would read `/opt/a=b/claude` as an assignment.
            vec!["/opt/a=b/claude"],
            vec![],
            // A word that ends in `;` would start another tmux command.
            vec!["/usr/bin/claude", "--model", "x;"],
            vec!["/usr/bin/claude", ";"],
            vec!["/usr/bin/claude", "nul\0inside"],
            // tmux rewrites `\;` inside a word: one backslash is lost.
            vec!["/usr/bin/claude", r"a\;b"],
            vec!["/usr/bin/claude", r"a\\;b"],
            vec!["/usr/bin/claude", r"x\;"],
            vec!["/usr/bin/claude", "two\nlines"],
            // The executable, the conversation id and the resume words are
            // words of the argv like any other.
            vec!["/usr/bin/claude;"],
            vec![
                "/usr/bin/codex",
                "resume",
                "0f0e0d0c-0b0a-4908-8706-050403020100;",
            ],
            vec!["/usr/bin/claude", "--resume", r"0f0e0d0c\;x"],
            vec!["/usr/bin/claude", "--session-id", "a;", "--model", "opus"],
        ]
        .iter()
        .map(|argv| start_of(argv))
        .collect();
        let mut long = start_of(&["/usr/bin/claude"]);
        long.argv.extend(many);
        cases.push(long);
        let mut heavy = start_of(&["/usr/bin/claude"]);
        heavy.argv.push("x".repeat(33 * 1024));
        cases.push(heavy);
        for bad in ["relative/dir", "/srv/a;", "/srv/a;b", r"/srv/a\;b"] {
            let mut folder = start_of(&["/usr/bin/claude"]);
            folder.folder = Some(bad.into());
            cases.push(folder);
        }

        for case in cases {
            let refused = rig.start_agent(&case).await;
            assert!(
                matches!(refused, Err(TmuxError::Refused(_))),
                "{:?}: {refused:?}",
                case.argv.first()
            );
        }
        // Not one command reached the host, not even a version check.
        assert_eq!(rig.host.seen(), []);
        assert!(rig.server().sessions.is_empty());
    }

    #[tokio::test]
    async fn a_start_with_a_lost_reply_finds_its_session_by_token_and_never_makes_two() {
        let rig = rig(Server::new("3.4"));
        rig.host.state().lose_create_reply = true;
        let made = rig
            .start_agent(&start_of(&["/usr/bin/codex"]))
            .await
            .unwrap();
        assert_eq!(made.key, rig.server().key(&rig.server().sessions[0]).0);
        assert_eq!(super::made(&rig), (1, 1));
    }

    #[tokio::test]
    async fn an_answer_with_no_session_id_is_not_a_started_session() {
        let rig = rig(Server::new("3.4"));
        {
            let mut state = rig.host.state();
            // The host answers a line with no session id, and what it says
            // when asked again cannot be read either.
            state.create_says = Some((Some(0), "P 4000 1700000000\n".to_owned()));
            state.garble_after_create = Some((Some(0), "nonsense\n".to_owned()));
        }
        let failed = rig.start_agent(&start_of(&["/usr/bin/codex"])).await;
        // The session may exist and cannot be looked for: it is not ended.
        assert!(matches!(failed, Err(TmuxError::Unconfirmed)), "{failed:?}");

        // Asked again, the session that carries the token is the answer: the
        // key comes from the host's own listing, never from a guess.
        let rig = super::rig(Server::new("3.4"));
        rig.host.state().create_says = Some((Some(0), "P 4000 1700000000\n".to_owned()));
        let made = rig
            .start_agent(&start_of(&["/usr/bin/codex"]))
            .await
            .unwrap();
        assert_eq!(made.key, rig.server().key(&rig.server().sessions[0]).0);
    }

    #[tokio::test]
    async fn a_host_with_no_tmux_or_an_old_one_starts_nothing() {
        let rig = rig(Server::new("3.1"));
        let old = rig.start_agent(&start_of(&["/usr/bin/codex"])).await;
        assert!(matches!(old, Err(TmuxError::TooOld(_))), "{old:?}");
        assert!(rig.server().sessions.is_empty());
        let runtime = AgentTmux::start(
            &rig.access,
            &HostRef::Local,
            None,
            &start_of(&["/usr/bin/codex"]),
        )
        .await;
        assert!(
            matches!(runtime, Err(AgentRuntimeError::Unavailable(_))),
            "{runtime:?}"
        );
    }

    #[tokio::test]
    async fn a_host_that_is_not_connected_is_unavailable_and_nothing_is_sent() {
        let rig = rig(Server::new("3.4"));
        let host = HostRef::Saved(rig.login.host.clone());
        let started =
            AgentTmux::start(&rig.access, &host, None, &start_of(&["/usr/bin/codex"])).await;
        assert!(
            matches!(started, Err(AgentRuntimeError::Unavailable(_))),
            "{started:?}"
        );
        let mut server = Server::new("3.4");
        let session = server.add("seed", &[1]);
        let (key, _) = server.key(&session);
        let sent = AgentTmux::send_key(
            &rig.access,
            &key,
            Some(LaunchPane {
                id: PaneId(0),
                pid: 7000,
            }),
            CancelKey::Escape,
            &start_of(&["/usr/bin/claude"]).agent,
        )
        .await;
        assert!(
            matches!(sent, Err(AgentRuntimeError::Unavailable(_))),
            "{sent:?}"
        );
        assert_eq!(rig.host.seen(), []);
    }

    #[tokio::test]
    async fn a_key_goes_to_the_session_the_key_names_after_two_checks() {
        let rig = rig(Server::new("3.4"));
        let made = rig
            .start_agent(&start_of(&["/usr/bin/claude"]))
            .await
            .unwrap();
        rig.send(&made.key, CancelKey::Escape).await.unwrap();
        let server = rig.server();
        assert_eq!(server.keys, [(server.sessions[0].id, "Escape".to_owned())]);
        // One probe by the key, then one guarded send in the server's queue.
        let seen = rig.host.seen();
        let [.., probe, send] = seen.as_slice() else {
            panic!("{seen:?}");
        };
        assert_eq!(probe.args()[0], "display-message");
        assert_eq!(send.args()[0], "if-shell");
        assert!(
            send.args().iter().any(|a| a == "send-keys -t '%0' Escape"),
            "{send:?}"
        );
    }

    #[tokio::test]
    async fn a_key_to_a_session_that_is_gone_or_another_server_s_sends_nothing() {
        let rig = rig(Server::new("3.4"));
        let made = rig
            .start_agent(&start_of(&["/usr/bin/claude"]))
            .await
            .unwrap();
        // The session ended.
        rig.host.state().server.sessions.clear();
        let gone = rig.send(&made.key, CancelKey::Escape).await;
        assert!(
            matches!(gone, Err(TmuxError::Changed(Change::Gone))),
            "{gone:?}"
        );
        // The server restarted and another session took the id.
        {
            let mut state = rig.host.state();
            state.server.restart();
            state.server.add("other", &[1]);
        }
        let other = rig.send(&made.key, CancelKey::Escape).await;
        assert!(
            matches!(other, Err(TmuxError::Changed(Change::InstanceChanged))),
            "{other:?}"
        );
        // No server runs.
        rig.host.state().server.running = false;
        let none = rig.send(&made.key, CancelKey::Escape).await;
        assert!(
            matches!(none, Err(TmuxError::Changed(Change::NotRunning))),
            "{none:?}"
        );
        assert_eq!(rig.server().keys, []);
    }

    #[tokio::test]
    async fn a_restart_between_the_probe_and_the_send_sends_nothing() {
        let rig = rig(Server::new("3.4"));
        let made = rig
            .start_agent(&start_of(&["/usr/bin/claude"]))
            .await
            .unwrap();
        // The probe passes, then the server restarts and a new session takes
        // the same id: only the guard in the server's own queue can tell.
        rig.host.state().before_action = Some(Box::new(|server: &mut Server| {
            server.restart();
            server.add("stranger", &[1]);
        }));
        let sent = rig.send(&made.key, CancelKey::Escape).await;
        assert!(
            matches!(sent, Err(TmuxError::Changed(Change::Mismatch))),
            "{sent:?}"
        );
        assert_eq!(rig.server().keys, []);
    }

    #[tokio::test]
    async fn a_program_that_ends_at_once_is_no_started_session_and_leaves_nothing() {
        let rig = rig(Server::new("3.4"));
        rig.host.state().server.dying = vec!["/usr/bin/stale".to_owned()];
        // tmux printed the session and the exit status was 0, but the
        // program is gone and so is its session.
        let failed = rig.start_agent(&start_of(&["/usr/bin/stale"])).await;
        assert!(
            matches!(&failed, Err(TmuxError::Refused(why)) if why == "the agent exited at once"),
            "{failed:?}"
        );
        assert!(rig.server().sessions.is_empty());
        // The use case's view of it: a start that failed, with no record.
        assert!(matches!(
            agent_error(failed.unwrap_err()),
            AgentRuntimeError::Failed(why) if why == "the agent exited at once"
        ));
        // A program that stays is a session.
        assert!(
            rig.start_agent(&start_of(&["/usr/bin/claude"]))
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn a_program_or_folder_the_host_lacks_is_refused_before_anything_is_made() {
        let rig = rig(Server::new("3.4"));
        rig.host.state().absent_paths = vec!["/usr/bin/gone".to_owned(), "/srv/missing".to_owned()];
        let program = rig.start_agent(&start_of(&["/usr/bin/gone"])).await;
        assert!(
            matches!(&program, Err(TmuxError::Refused(why)) if why.contains("/usr/bin/gone")),
            "{program:?}"
        );
        let mut elsewhere = start_of(&["/usr/bin/claude"]);
        elsewhere.folder = Some("/srv/missing".into());
        let folder = rig.start_agent(&elsewhere).await;
        assert!(
            matches!(&folder, Err(TmuxError::Refused(why)) if why.contains("folder")),
            "{folder:?}"
        );
        // Only the two checks ran: no version check, no create.
        assert!(!rig.host.created_any());
        assert!(rig.host.seen().iter().all(|s| s.args()[0] == "precheck"));
        assert!(rig.server().sessions.is_empty());
        // The words the host got are the validated ones, as arguments.
        assert_eq!(
            rig.host.seen()[0].args(),
            ["precheck", "/usr/bin/gone", "/srv/web"]
        );
    }

    /// A create whose reply is lost and whose listing cannot be read is a
    /// session that may exist, and it may be one the user has attached by
    /// now: nothing here proves it unused, so it is surfaced and never ended.
    /// A session of the same name under another token is left alone as well.
    #[tokio::test]
    async fn a_start_whose_listing_cannot_be_read_surfaces_its_session_and_ends_nothing() {
        let rig = rig(Server::new("3.4"));
        {
            let mut state = rig.host.state();
            state.lose_create_reply = true;
            state.garble_after_create = Some((Some(0), "nonsense\n".to_owned()));
        }
        let failed = rig.start_agent(&start_of(&["/usr/bin/claude"])).await;
        assert!(matches!(failed, Err(TmuxError::Unconfirmed)), "{failed:?}");
        // The session exists, and no command ended anything.
        assert_eq!(made(&rig), (1, 1), "the session does exist");
        assert_eq!(rig.server().sessions.len(), 1);
        let seen = rig.host.seen();
        assert!(
            !seen
                .iter()
                .any(|call| format!("{call:?}").contains("kill-session")),
            "{seen:?}"
        );
        // The listing readable again: the same token finds it.
        let link = rig.agent_link().await;
        let token = start_of(&["/usr/bin/claude"]).session;
        let found = rig
            .access
            .find_on(
                &link,
                token.as_str(),
                start_of(&["/usr/bin/claude"]).agent.as_str(),
            )
            .await
            .unwrap();
        assert!(found.is_some());
    }

    #[tokio::test]
    async fn a_start_nothing_can_settle_is_a_session_that_may_exist() {
        let rig = rig(Server::new("3.4"));
        {
            let mut state = rig.host.state();
            // The session was made, the reply is lost, and the link goes
            // down with it: nothing can be asked and nothing ended.
            state.lose_create_reply = true;
            state.drop_link_with_reply = true;
        }
        let failed = rig.start_agent(&start_of(&["/usr/bin/claude"])).await;
        assert!(matches!(failed, Err(TmuxError::Unconfirmed)), "{failed:?}");
        assert_eq!(made(&rig), (1, 1), "the session does exist");
        // The link is still down: a look for it settles nothing.
        let link = crate::host_access::AgentLink {
            host: rig.login.host.clone(),
            connection: Arc::new(rig.host.clone()),
            mode: rig.connections.gate(&rig.login.host).mode.subscribe(),
            sign_in: None,
        };
        let token = start_of(&["/usr/bin/claude"]).session;
        assert!(
            rig.access
                .find_on(
                    &link,
                    token.as_str(),
                    start_of(&["/usr/bin/claude"]).agent.as_str()
                )
                .await
                .is_err()
        );
        // Reconnected: the same token finds the session the first start made.
        rig.host.state().fail_execs = false;
        let (found, pane) = rig
            .access
            .find_on(
                &link,
                token.as_str(),
                start_of(&["/usr/bin/claude"]).agent.as_str(),
            )
            .await
            .unwrap()
            .expect("the session carries the token");
        assert_eq!(found.key, rig.server().key(&rig.server().sessions[0]).0);
        // The reply that named the launch pane was lost, but the launch tagged
        // its own pane, so the pane and its pid are read from the tag alone.
        assert_eq!(
            pane,
            Some(LaunchPane {
                id: PaneId(0),
                pid: 7000
            })
        );
        // A token no session carries is a settled "none".
        let other = "ffffffffffffffffffffffffffffffff";
        assert!(
            rig.access
                .find_on(&link, other, start_of(&["/usr/bin/claude"]).agent.as_str())
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(made(&rig), (1, 1), "nothing was made by looking");
        assert!(matches!(
            agent_error(TmuxError::Unconfirmed),
            AgentRuntimeError::MayExist(_)
        ));
    }

    #[tokio::test]
    async fn a_create_the_server_refused_and_that_no_session_carries_is_a_plain_failure() {
        let rig = rig(Server::new("3.4"));
        rig.host.state().server.refuse_create = true;
        let failed = rig.start_agent(&start_of(&["/usr/bin/claude"])).await;
        assert!(matches!(failed, Err(TmuxError::Refused(_))), "{failed:?}");
        assert!(rig.server().sessions.is_empty());
    }

    /// One command lists every pane of the host, however many agents there are,
    /// and each agent's pane is judged by the pane's id and pid and the
    /// session and server it is in: running, then replaced, then gone.
    #[tokio::test]
    async fn the_process_check_reads_one_listing_for_all_of_a_hosts_agents() {
        use crate::ports::{ProcessTarget, ProcessVerdict};
        let rig = rig(Server::new("3.4"));
        let first = rig
            .start_agent(&start_of(&["/usr/bin/claude"]))
            .await
            .unwrap();
        let pane = lock(&rig.pane).unwrap();
        let mut second = start_of(&["/usr/bin/codex"]);
        second.name = SessionName::parse("tauminus-agent-76543210").unwrap();
        second.session = LaunchToken::parse("76543210765432107654321076543210").unwrap();
        second.agent = LaunchToken::parse("abababababababababababababababab").unwrap();
        let other = rig.start_agent(&second).await.unwrap();
        let other_pane = lock(&rig.pane).unwrap();
        let targets = [
            ProcessTarget {
                key: first.key.clone(),
                pane,
            },
            ProcessTarget {
                key: other.key.clone(),
                pane: other_pane,
            },
        ];
        let link = rig.agent_link().await;
        let before = rig.host.seen().len();
        let verdicts = rig
            .access
            .check_processes_on(&link, &targets)
            .await
            .unwrap();
        assert_eq!(
            verdicts.iter().map(|(_, v)| *v).collect::<Vec<_>>(),
            [ProcessVerdict::Running, ProcessVerdict::Running]
        );
        let seen = rig.host.seen();
        assert_eq!(seen.len(), before + 1, "one command for both agents");
        assert_eq!(
            seen.last().unwrap().args(),
            ["list-panes", "-a", "-F", crate::host_access::FORMAT_PROCESS]
        );
        // The first agent's pane is replaced, the second's session is gone.
        rig.host.state().server.pane_pids.push((pane.id.0, 4242));
        rig.host.state().server.sessions.retain(|session| {
            session.id != other_pane_session(&rig, other.key.runtime_id.as_str())
        });
        let ended = ProcessVerdict::Ended {
            code: None,
            signal: None,
        };
        let verdicts = rig
            .access
            .check_processes_on(&link, &targets)
            .await
            .unwrap();
        assert_eq!(
            verdicts.iter().map(|(_, v)| *v).collect::<Vec<_>>(),
            [ended, ended]
        );
        // A host that cannot answer is no evidence.
        rig.host.state().fail_execs = true;
        assert!(
            rig.access
                .check_processes_on(&link, &targets)
                .await
                .is_err()
        );
    }

    fn other_pane_session(_rig: &Rig, runtime_id: &str) -> u32 {
        runtime_id.trim_start_matches('$').parse().unwrap()
    }

    #[tokio::test]
    async fn a_cancel_goes_to_the_agent_s_pane_and_to_no_other() {
        let rig = rig(Server::new("3.4"));
        let made = rig
            .start_agent(&start_of(&["/usr/bin/claude"]))
            .await
            .unwrap();
        let agent_pane = lock(&rig.pane).expect("the start answered with the agent's pane");
        // The user opens a second window and its pane is the active one: the
        // session now has two panes, and the key still goes to the agent's.
        {
            let mut state = rig.host.state();
            let extra = state.server.next_pane;
            state.server.next_pane += 1;
            state.server.sessions[0].pane_ids.push(extra);
        }
        rig.send(&made.key, CancelKey::Escape).await.unwrap();
        assert_eq!(
            rig.server().pane_keys,
            [(agent_pane.id.0, "Escape".to_owned())]
        );
        assert_eq!(rig.server().sessions[0].pane_ids.len(), 2);
    }

    #[tokio::test]
    async fn a_cancel_to_a_pane_that_is_gone_answers_not_found_and_sends_nothing() {
        let rig = rig(Server::new("3.4"));
        let made = rig
            .start_agent(&start_of(&["/usr/bin/claude"]))
            .await
            .unwrap();
        // The agent's pane closed; the session lives on in another one.
        {
            let mut state = rig.host.state();
            state.server.sessions[0].pane_ids = vec![state.server.next_pane];
            state.server.next_pane += 1;
        }
        let gone = rig.send(&made.key, CancelKey::Escape).await;
        assert!(
            matches!(gone, Err(TmuxError::Changed(Change::Mismatch))),
            "{gone:?}"
        );
        assert!(matches!(
            agent_error(gone.unwrap_err()),
            AgentRuntimeError::NotFound
        ));
        assert_eq!(rig.server().pane_keys, []);
        assert_eq!(rig.server().keys, []);
    }

    #[tokio::test]
    async fn a_cancel_with_no_known_pane_is_refused_before_any_command() {
        let rig = rig(Server::new("3.4"));
        let mut server = Server::new("3.4");
        let session = server.add("seed", &[1]);
        let (key, _) = server.key(&session);
        let refused = AgentTmux::send_key(
            &rig.access,
            &key,
            None,
            CancelKey::Escape,
            &start_of(&["/usr/bin/claude"]).agent,
        )
        .await;
        assert!(
            matches!(&refused, Err(AgentRuntimeError::Unavailable(why)) if why.contains("pane")),
            "{refused:?}"
        );
        assert_eq!(rig.host.seen(), []);
    }

    /// The invariant: an agent is sent to a host only if, after every wait
    /// that came before, the host was still one that takes agents. The
    /// decision is a fence on the whole start, not a check made first.
    #[tokio::test]
    async fn a_guard_turned_on_while_the_preflight_is_paused_sends_nothing() {
        for edit in [
            Admission::guard as fn(&Admission),
            Admission::unrelated_edit,
        ] {
            let rig = Arc::new(rig(Server::new("3.4")));
            // The check of the program and folder never answers: paused.
            rig.host.state().stall_open_session = true;
            let call = {
                let rig = Arc::clone(&rig);
                tokio::spawn(async move { rig.start_agent(&start_of(&["/usr/bin/claude"])).await })
            };
            tokio::time::sleep(Duration::from_millis(50)).await;
            tokio::time::sleep(Duration::from_millis(30)).await;
            edit(&rig.admission);
            let result = tokio::time::timeout(Duration::from_secs(5), call)
                .await
                .expect("the start ends on the edit")
                .unwrap();
            // Nothing was sent, and no session was made.
            assert!(
                matches!(&result, Err(TmuxError::CheckFailed(why))
                    if why.contains("edited") && why.contains("nothing was started")),
                "{result:?}"
            );
            assert!(!rig.host.created_any());
            assert!(rig.server().sessions.is_empty());
        }
        // Once the guard is on, a start is refused at the decision, before the
        // host is asked anything.
        let rig = rig(Server::new("3.4"));
        rig.admission.guard();
        let refused = rig.start_agent(&start_of(&["/usr/bin/claude"])).await;
        assert!(
            matches!(&refused, Err(TmuxError::CheckFailed(why)) if why.contains("guard")),
            "{refused:?}"
        );
        assert_eq!(rig.host.seen(), []);
    }

    /// After the send the host holds a session. An edit of the saved hosts
    /// then, related to agents or not, does not abort the start: it finishes
    /// and gives the row, so the session is listed and not lost.
    #[tokio::test]
    async fn an_edit_after_the_send_leaves_the_start_to_finish_with_a_row() {
        for edit in [
            Admission::guard as fn(&Admission),
            Admission::unrelated_edit,
        ] {
            let rig = rig(Server::new("3.4"));
            let admission = Arc::clone(&rig.admission);
            rig.host.state().after_create = Some(Box::new(move || edit(&admission)));
            let made = rig
                .start_agent(&start_of(&["/usr/bin/claude"]))
                .await
                .expect("the start finishes after the send");
            assert_eq!(rig.server().sessions.len(), 1);
            assert!(lock(&rig.pane).is_some(), "the pane is read after the send");
            // A guarded host still lets the user stop the agent.
            rig.send(&made.key, CancelKey::Escape)
                .await
                .expect("a cancel is allowed on a guarded host");
            assert_eq!(rig.server().pane_keys.len(), 1);
        }
    }

    /// The words of an unconfirmed start tell what to do: it may have made a
    /// session, and the same start again finds it.
    #[test]
    fn an_unconfirmed_start_says_it_may_have_made_a_session_and_to_start_again() {
        let error = agent_error(TmuxError::Unconfirmed);
        assert!(
            matches!(&error, AgentRuntimeError::MayExist(why)
                if why.contains("may have made a session") && why.contains("start the same agent again")),
            "{error:?}"
        );
    }

    /// The exact boundary: the fence has been polled and is pending, and a
    /// change of the saved hosts is published before the same poll queues the
    /// create. The create is not queued, whatever the change was: nothing is
    /// sent and no session is made. The channel of the create is the third
    /// the start opens (the check of the program, the version, the create),
    /// so the edit is run as that one opens, and also as each earlier one
    /// does, since every point before the queueing is the same boundary.
    #[tokio::test]
    async fn a_change_published_between_the_fence_poll_and_the_queueing_sends_nothing() {
        for edit in [
            Admission::guard as fn(&Admission),
            Admission::unrelated_edit,
        ] {
            for nth in [1, 2, 3] {
                let rig = rig(Server::new("3.4"));
                let admission = Arc::clone(&rig.admission);
                rig.host.state().edit_on_open = Some((nth, Box::new(move || edit(&admission))));
                let result = rig.start_agent(&start_of(&["/usr/bin/claude"])).await;
                assert!(
                    matches!(&result, Err(TmuxError::CheckFailed(why))
                        if why.contains("edited") && why.contains("nothing was started")),
                    "nth {nth}: {result:?}"
                );
                assert!(!rig.host.created_any(), "nth {nth}: nothing was sent");
                assert!(rig.server().sessions.is_empty(), "nth {nth}");
            }
        }
    }

    /// The last instant before the queueing: the create is handed to the
    /// channel, the fence has been polled for the last time, and a change is
    /// published before the start checks the fence to queue. Nothing is sent.
    #[tokio::test]
    async fn a_change_published_as_the_create_is_handed_to_the_channel_sends_nothing() {
        for edit in [
            Admission::guard as fn(&Admission),
            Admission::unrelated_edit,
        ] {
            let rig = rig(Server::new("3.4"));
            let admission = Arc::clone(&rig.admission);
            rig.host.state().before_enqueue = Some(Box::new(move || edit(&admission)));
            let result = rig.start_agent(&start_of(&["/usr/bin/claude"])).await;
            assert!(
                matches!(&result, Err(TmuxError::CheckFailed(why))
                    if why.contains("edited") && why.contains("nothing was started")),
                "{result:?}"
            );
            assert!(!rig.host.created_any());
            assert!(rig.server().sessions.is_empty());
            assert_eq!(*lock(&rig.admission.log), ["edit published"]);
        }
    }

    /// The other order: a change that comes while the create is being queued
    /// does not interleave with it. It is published on another thread, which
    /// waits for the queueing to end, so the start was admitted before it, and
    /// the create is the host's and gets its row. The queueing here takes long
    /// enough that a change that did not wait would be published inside it.
    #[tokio::test]
    async fn a_change_that_comes_while_the_create_is_queued_waits_for_it_and_follows_it() {
        for edit in [
            Admission::guard as fn(&Admission),
            Admission::unrelated_edit,
        ] {
            let rig = rig(Server::new("3.4"));
            let admission = Arc::clone(&rig.admission);
            let log = Arc::clone(&rig.admission);
            let threads = Arc::new(StdMutex::new(Vec::new()));
            let spawned = Arc::clone(&threads);
            rig.host.state().during_enqueue = Some(Box::new(move || {
                let editor = Arc::clone(&admission);
                let thread = std::thread::spawn(move || edit(&editor));
                // Long enough for the change to be published if nothing held
                // it back.
                std::thread::park_timeout(Duration::from_millis(200));
                lock(&log.log).push("create queued");
                lock(&spawned).push(thread);
            }));
            let made = rig
                .start_agent(&start_of(&["/usr/bin/claude"]))
                .await
                .expect("the start was admitted before the change");
            for thread in std::mem::take(&mut *lock(&threads)) {
                thread.join().unwrap();
            }
            assert_eq!(
                *lock(&rig.admission.log),
                ["create queued", "edit published"],
                "the change followed the queueing"
            );
            assert_eq!(rig.server().sessions.len(), 1);
            assert!(made.key.runtime_id.as_str().starts_with('$'));
        }
    }

    /// A change after the queueing, and none at all, are admitted starts.
    #[tokio::test]
    async fn a_change_after_the_create_was_queued_leaves_the_start_admitted() {
        let rig = rig(Server::new("3.4"));
        let admission = Arc::clone(&rig.admission);
        // The change comes as the fourth channel opens: the probe after the
        // create, long after the command was queued.
        rig.host.state().edit_on_open = Some((4, Box::new(move || admission.guard())));
        let made = rig.start_agent(&start_of(&["/usr/bin/claude"])).await;
        assert!(made.is_ok(), "{made:?}");
        assert_eq!(rig.server().sessions.len(), 1);
    }

    #[tokio::test]
    async fn without_an_admission_no_agent_starts() {
        let rig = rig(Server::new("3.4"));
        let bare = SshHosts::new(Arc::new(NoLogins), Arc::clone(&rig.connections));
        let link = crate::host_access::AgentLink {
            host: rig.login.host.clone(),
            connection: rig.link().await,
            mode: rig.connections.gate(&rig.login.host).mode.subscribe(),
            sign_in: None,
        };
        let refused = bare.start_on(&link, &start_of(&["/usr/bin/claude"])).await;
        assert!(
            matches!(refused, Err(TmuxError::CheckFailed(_))),
            "{refused:?}"
        );
        assert_eq!(rig.host.seen(), []);
    }

    /// The pane of a session is the one the launch tagged, and only that one:
    /// a pane the session gets later is never taken for it, and when the
    /// agent's own pane has ended and a shell is what is left, no pane is.
    #[tokio::test]
    async fn the_pane_of_a_session_is_the_one_its_launch_tagged_and_no_other() {
        let rig = rig(Server::new("3.4"));
        let made = rig
            .start_agent(&start_of(&["/usr/bin/claude"]))
            .await
            .unwrap();
        let agent_pane = lock(&rig.pane).unwrap();
        let link = rig.agent_link().await;
        let launch = start_of(&["/usr/bin/claude"]).agent;
        let ask = || rig.access.pane_of_on(&link, &made.key, launch.as_str());
        assert_eq!(ask().await.unwrap(), Some(agent_pane));
        // The user opens a second pane: the tagged one is still the agent's.
        {
            let mut state = rig.host.state();
            let extra = state.server.next_pane;
            state.server.next_pane += 1;
            state.server.sessions[0].pane_ids.push(extra);
        }
        assert_eq!(ask().await.unwrap(), Some(agent_pane));
        // Another launch's key names no pane of this session.
        let other = "ffffffffffffffffffffffffffffffff";
        assert_eq!(
            rig.access
                .pane_of_on(&link, &made.key, other)
                .await
                .unwrap(),
            None
        );
        // The agent's pane ended and a shell of the user's is all that is left:
        // nothing carries the tag, so nothing is the agent's.
        {
            let mut state = rig.host.state();
            let shell = state.server.next_pane;
            state.server.next_pane += 1;
            state.server.sessions[0].pane_ids = vec![shell];
        }
        assert_eq!(ask().await.unwrap(), None);
        // A session that is gone is not asked for a pane.
        rig.host.state().server.sessions.clear();
        let gone = ask().await;
        assert!(matches!(gone, Err(TmuxError::Changed(_))), "{gone:?}");
    }

    /// The key goes only to a pane that carries the launch tag, checked by
    /// the server in the same invocation as the send: after the agent's pane
    /// ended, a pane id that now belongs to a shell gets nothing.
    #[tokio::test]
    async fn a_cancel_to_an_untagged_pane_sends_nothing() {
        let rig = rig(Server::new("3.4"));
        let made = rig
            .start_agent(&start_of(&["/usr/bin/claude"]))
            .await
            .unwrap();
        let link = rig.agent_link().await;
        // The agent's pane is gone and its id is the shell's now: the id the
        // cancel holds is in the session, but the tag is not on it.
        {
            let mut state = rig.host.state();
            state.server.sessions[0].launch_tag = None;
        }
        let pane = lock(&rig.pane).unwrap();
        let sent = rig
            .access
            .send_on(
                &link,
                &made.key,
                pane,
                CancelKey::Escape,
                start_of(&["/usr/bin/claude"]).agent.as_str(),
            )
            .await;
        assert!(
            matches!(sent, Err(TmuxError::Changed(Change::Mismatch))),
            "{sent:?}"
        );
        assert_eq!(rig.server().pane_keys, []);
        // A key that is not one this start made is refused before any send.
        let wrong = rig
            .access
            .send_on(&link, &made.key, pane, CancelKey::Escape, "not a key")
            .await;
        assert!(matches!(wrong, Err(TmuxError::Refused(_))), "{wrong:?}");
    }

    /// A start whose verification of the tag was lost goes on with the pane the
    /// create named: its id and pid are the create's own. The tag was written,
    /// so a cancel after the reconnect finds the pane by it, with its pid, and
    /// sends to it and to no other pane.
    #[tokio::test]
    async fn a_pane_whose_tag_could_not_be_verified_is_found_by_the_cancel_after_a_reconnect() {
        let rig = rig(Server::new("3.4"));
        {
            let mut state = rig.host.state();
            // The create answered with the pane. The first read of the panes
            // that follows is garbled, so the tag cannot be verified here.
            state.garble_after_create = Some((Some(0), "nonsense\n".to_owned()));
        }
        let made = rig
            .start_agent(&start_of(&["/usr/bin/claude"]))
            .await
            .unwrap();
        let agent_pane = LaunchPane {
            id: PaneId(rig.server().sessions[0].pane_ids[0]),
            pid: rig.server().pane_pid(rig.server().sessions[0].pane_ids[0]),
        };
        assert_eq!(
            *lock(&rig.pane),
            Some(agent_pane),
            "the reply's pane, tag unverified"
        );
        assert_eq!(
            rig.server().sessions[0].launch_tag.as_ref().map(|t| t.0),
            Some(agent_pane.id.0),
            "the tag was written on the launch pane"
        );

        // Reconnected: the pane is asked of the host, then a second window's
        // pane appears, and the key still goes to the agent's own.
        let link = rig.agent_link().await;
        let found = rig
            .access
            .pane_of_on(
                &link,
                &made.key,
                start_of(&["/usr/bin/claude"]).agent.as_str(),
            )
            .await
            .unwrap()
            .expect("the session's tagged pane");
        assert_eq!(found, agent_pane);
        {
            let mut state = rig.host.state();
            let extra = state.server.next_pane;
            state.server.next_pane += 1;
            state.server.sessions[0].pane_ids.push(extra);
        }
        rig.access
            .send_on(
                &link,
                &made.key,
                found,
                CancelKey::Escape,
                start_of(&["/usr/bin/claude"]).agent.as_str(),
            )
            .await
            .unwrap();
        assert_eq!(
            rig.server().pane_keys,
            [(agent_pane.id.0, "Escape".to_owned())]
        );
    }

    /// A start whose create reply was lost still has its launch pane: the
    /// pane tagged itself as the launch made it the agent, so the session found
    /// by its token gives the pane and the pid, whatever panes the session has,
    /// and a cancel from them reaches the agent.
    #[tokio::test]
    async fn a_start_whose_create_reply_was_lost_recovers_its_launch_pane_from_the_tag() {
        let rig = rig(Server::new("3.4"));
        rig.host.state().lose_create_reply = true;
        let made = rig
            .start_agent(&start_of(&["/usr/bin/claude"]))
            .await
            .unwrap();
        let first = rig.server().sessions[0].pane_ids[0];
        let pane = lock(&rig.pane).expect("the tag names the pane and the pid");
        assert_eq!(pane.id.0, first);
        assert_eq!(pane.pid, rig.server().pane_pid(first));
        rig.send(&made.key, CancelKey::Escape).await.unwrap();
        assert_eq!(rig.server().pane_keys, [(first, "Escape".to_owned())]);
    }

    /// The pane was respawned before the recovery read: its id and tag are
    /// there and its process is another one, so the tag does not name it, no
    /// pane is read, and a cancel built from the pane the reply gave is refused.
    #[tokio::test]
    async fn a_pane_respawned_before_the_recovery_is_no_launch_pane_and_gets_no_key() {
        let rig = rig(Server::new("3.4"));
        rig.host.state().lose_create_reply = true;
        let made = rig
            .start_agent(&start_of(&["/usr/bin/claude"]))
            .await
            .unwrap();
        let first = rig.server().sessions[0].pane_ids[0];
        let original = lock(&rig.pane).expect("recovered once");
        // `respawn-pane -k`: the id and the tag stay, the process is new.
        rig.host.state().server.pane_pids.push((first, 9999));
        let link = rig.agent_link().await;
        let agent = start_of(&["/usr/bin/claude"]).agent;
        let found = rig
            .access
            .pane_of_on(&link, &made.key, agent.as_str())
            .await
            .unwrap();
        assert_eq!(found, None, "the tag names the old pid");
        for pid in [original.pid, 9999] {
            let sent = rig
                .access
                .send_on(
                    &link,
                    &made.key,
                    LaunchPane {
                        id: original.id,
                        pid,
                    },
                    CancelKey::Escape,
                    agent.as_str(),
                )
                .await;
            assert!(
                matches!(sent, Err(TmuxError::Changed(Change::Mismatch))),
                "{pid}: {sent:?}"
            );
        }
        assert_eq!(rig.server().pane_keys, []);
    }

    /// The folder was there when the host was asked and is gone when the
    /// wrapper runs: it exits 97 before the agent, the session ends with its
    /// pane, and the start is refused with no session and no record.
    #[tokio::test]
    async fn a_folder_gone_after_the_check_starts_no_agent_and_leaves_no_session() {
        let rig = rig(Server::new("3.4"));
        let folder = "/srv/web".to_owned();
        {
            let host = rig.host.clone();
            // The folder goes between the check and the create.
            rig.host.state().before_enqueue = Some(Box::new(move || {
                host.state()
                    .server
                    .missing_folders
                    .push("/srv/web".to_owned());
            }));
        }
        let failed = rig.start_agent(&start_of(&["/usr/bin/claude"])).await;
        assert!(
            matches!(&failed, Err(TmuxError::Refused(why)) if why.contains("exited at once")),
            "{failed:?}"
        );
        assert!(rig.server().sessions.is_empty(), "nothing is left");
        assert_eq!(rig.server().keys, []);
        assert!(rig.host.created_any());
        assert!(rig.server().missing_folders.contains(&folder));
        // The same start once the folder is back goes through.
        rig.host.state().server.missing_folders.clear();
        assert!(
            rig.start_agent(&start_of(&["/usr/bin/claude"]))
                .await
                .is_ok()
        );
    }

    /// The user keeps dead panes (`remain-on-exit`): a wrapper that exits 97 or a
    /// program that exits at once leaves a dead pane in its session with no row.
    /// The start is refused, the reason is the wrapper's, the message says a dead
    /// pane was kept and how to clear it, and nothing ends the session.
    #[tokio::test]
    async fn a_dead_pane_the_user_keeps_is_said_in_the_refusal_and_never_ended() {
        for (setup, reason) in [("folder", "folder"), ("program", "exited at once")] {
            let rig = rig(Server::new("3.4"));
            rig.host.state().server.keep_dead = true;
            let mut start = start_of(&["/usr/bin/claude"]);
            if setup == "folder" {
                let host = rig.host.clone();
                rig.host.state().before_enqueue = Some(Box::new(move || {
                    host.state()
                        .server
                        .missing_folders
                        .push("/srv/web".to_owned());
                }));
            } else {
                rig.host.state().server.dying = vec!["/usr/bin/stale".to_owned()];
                start = start_of(&["/usr/bin/stale"]);
            }
            let failed = rig.start_agent(&start).await;
            let Err(TmuxError::Refused(why)) = &failed else {
                panic!("{setup}: {failed:?}");
            };
            assert!(why.contains(reason), "{why}");
            assert!(
                why.contains("kept") && why.contains("remain-on-exit") && why.contains("close"),
                "{why}"
            );
            // Fixed words: nothing the pane or the host printed is in it.
            assert!(!why.contains("/srv") && !why.contains('%'), "{why}");
            // The session is the user's to clear: it is still there, and no
            // command of ours ended it.
            assert_eq!(rig.server().sessions.len(), 1, "{setup}");
            assert!(
                rig.host
                    .seen()
                    .iter()
                    .all(|s| s.args().iter().all(|a| !a.contains("kill-"))),
                "{setup}"
            );
        }
    }

    /// With `remain-on-exit`, a pane that dies during the settle delay leaves its
    /// session in place, and a probe of the session alone would call the start
    /// a success. The launch pane is read again after the delay: a dead one is a
    /// launch that failed, with no row, and the retained pane and its session are
    /// left as they are.
    #[tokio::test]
    async fn a_pane_that_dies_during_the_settle_delay_is_no_start_though_its_session_stays() {
        let rig = rig(Server::new("3.4"));
        {
            let mut state = rig.host.state();
            state.server.keep_dead = true;
            // The first read finds it alive, the one after the delay dead.
            state.server.die_after_lists = Some(1);
        }
        let failed = rig.start_agent(&start_of(&["/usr/bin/claude"])).await;
        let Err(TmuxError::Refused(why)) = &failed else {
            panic!("{failed:?}");
        };
        assert!(
            why.contains("exited at once") && why.contains("kept"),
            "{why}"
        );
        assert_eq!(rig.server().sessions.len(), 1, "the session is the user's");
        assert!(
            rig.host.seen().iter().all(|s| s
                .args()
                .iter()
                .all(|a| !a.contains("kill-") && !a.contains("respawn"))),
            "nothing touched the retained pane or ended the session"
        );
        // The same start with a pane that lives is a start.
        let live = self::rig(Server::new("3.4"));
        assert!(
            live.start_agent(&start_of(&["/usr/bin/claude"]))
                .await
                .is_ok()
        );
    }

    /// The create's reply was lost and the session was found by its token. The
    /// launch pane is read: one that is confirmed dead (kept by the user's
    /// setting) is no live agent and no row, one that cannot be read leaves the
    /// start in doubt, and a retry that finds the session adopts nothing for a
    /// dead pane and stays unconfirmed for an unreadable one.
    #[tokio::test]
    async fn after_a_lost_reply_a_dead_launch_pane_is_not_adopted_and_an_unreadable_one_stays_in_doubt()
     {
        // Confirmed dead: no row, whatever the session still holds.
        let rig = rig(Server::new("3.4"));
        {
            let mut state = rig.host.state();
            state.server.keep_dead = true;
            state.server.dying = vec!["/usr/bin/stale".to_owned()];
            state.lose_create_reply = true;
        }
        let dead = rig.start_agent(&start_of(&["/usr/bin/stale"])).await;
        assert!(
            matches!(&dead, Err(TmuxError::Refused(why)) if why.contains("kept")),
            "{dead:?}"
        );
        assert_eq!(rig.server().sessions.len(), 1);
        // A later look for the session by its token adopts nothing.
        let link = rig.agent_link().await;
        let token = start_of(&["/usr/bin/stale"]).session;
        let agent = start_of(&["/usr/bin/stale"]).agent;
        let found = rig
            .access
            .find_on(&link, token.as_str(), agent.as_str())
            .await
            .unwrap();
        assert!(found.is_none(), "a dead launch pane is no live agent");

        // Unreadable: the start and the later look both stay in doubt.
        let rig = self::rig(Server::new("3.4"));
        {
            let mut state = rig.host.state();
            state.lose_create_reply = true;
            state.garble_pane_lists = 1000;
        }
        let doubt = rig.start_agent(&start_of(&["/usr/bin/claude"])).await;
        assert!(matches!(doubt, Err(TmuxError::Unconfirmed)), "{doubt:?}");
        let link = rig.agent_link().await;
        let token = start_of(&["/usr/bin/claude"]).session;
        let agent = start_of(&["/usr/bin/claude"]).agent;
        let looked = rig
            .access
            .find_on(&link, token.as_str(), agent.as_str())
            .await;
        assert!(matches!(looked, Err(TmuxError::Unconfirmed)), "{looked:?}");
        // The host answers again: the session is adopted with its pane, which is
        // read from the tag.
        rig.host.state().garble_pane_lists = 0;
        let (_, pane) = rig
            .access
            .find_on(&link, token.as_str(), agent.as_str())
            .await
            .unwrap()
            .expect("alive and tagged");
        assert!(pane.is_some());
    }

    /// With no tmux on the host the answer is that it is not installed, and
    /// not a complaint about its path; nothing is created.
    #[tokio::test]
    async fn a_host_check_that_finds_no_tmux_says_it_is_not_installed() {
        for empty in [false, true] {
            let rig = rig(Server::new("3.4"));
            {
                let mut state = rig.host.state();
                state.no_tmux_path = !empty;
                state.empty_tmux_answer = empty;
            }
            let failed = rig.start_agent(&start_of(&["/usr/bin/claude"])).await;
            assert!(matches!(failed, Err(TmuxError::NotInstalled)), "{failed:?}");
            assert!(!rig.host.created_any());
        }
    }

    /// Nothing chooses the wrapper but the constant: a launch with every
    /// awkward word still puts them all after it, as parameters, and the
    /// script text holds none of them.
    #[tokio::test]
    async fn the_launch_wrapper_text_is_the_constant_whatever_the_words_are() {
        let rig = rig(Server::new("3.4"));
        let mut start = start_of(&AWKWARD);
        start.folder = Some("/srv/it's a $(touch x) folder".to_owned());
        rig.start_agent(&start).await.unwrap();
        let seen = rig.host.seen();
        let created = seen
            .iter()
            .find(|s| s.args().first().is_some_and(|a| a == "new-session"))
            .unwrap();
        let args = created.args();
        let at = args.iter().position(|a| a == "--").unwrap();
        assert_eq!(
            args[at + 1..at + 4],
            ["/bin/sh", "-c", crate::host_access::LAUNCH_WRAPPER]
        );
        assert_eq!(args[at + 4], "tauminus-launch");
        assert_eq!(
            args[at + 6],
            "/srv/it's a $(touch x) folder",
            "the folder, raw"
        );
        for word in AWKWARD.iter().filter(|w| w.len() > 3) {
            assert!(!crate::host_access::LAUNCH_WRAPPER.contains(word));
        }
    }

    /// A server hook (`set-hook -g after-new-session split-window`) puts a
    /// shell pane beside the program's before the create's reply is read, and
    /// it is the active one. The tag goes to the pane the reply names, by its
    /// id, and not to the active pane of the session.
    #[tokio::test]
    async fn a_hook_that_splits_the_new_window_cannot_move_the_tag_off_the_launch_pane() {
        let rig = rig(Server::new("3.4"));
        rig.host.state().server.hook_split = true;
        let made = rig
            .start_agent(&start_of(&["/usr/bin/claude"]))
            .await
            .unwrap();
        let server = rig.server();
        let [first, hook_shell] = server.sessions[0].pane_ids[..] else {
            panic!(
                "the hook made a second pane: {:?}",
                server.sessions[0].pane_ids
            );
        };
        let pane = lock(&rig.pane).expect("the tag was verified");
        assert_eq!(pane.id.0, first, "the reply names the program's pane");
        assert_eq!(
            server.sessions[0].launch_tag,
            Some((first, format!("{AGENT}:{}", server.pane_pid(first)))),
            "not the hook's shell ({hook_shell})"
        );
        drop(server);
        rig.send(&made.key, CancelKey::Escape).await.unwrap();
        assert_eq!(rig.server().pane_keys, [(first, "Escape".to_owned())]);
    }

    /// A pane that runs another process now is not the pane the agent was
    /// launched in, though it keeps its id and its tag: nothing is sent.
    #[tokio::test]
    async fn a_cancel_to_a_pane_that_runs_another_process_now_sends_nothing() {
        let rig = rig(Server::new("3.4"));
        let made = rig
            .start_agent(&start_of(&["/usr/bin/claude"]))
            .await
            .unwrap();
        let pane = lock(&rig.pane).unwrap();
        // `respawn-pane -k`: the id and the tag stay, the process is new.
        rig.host.state().server.pane_pids.push((pane.id.0, 9999));
        let sent = rig.send(&made.key, CancelKey::Escape).await;
        assert!(
            matches!(sent, Err(TmuxError::Changed(Change::Mismatch))),
            "{sent:?}"
        );
        assert_eq!(rig.server().pane_keys, []);
    }
}
