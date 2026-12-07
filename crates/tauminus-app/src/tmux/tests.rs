// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Against a fake tmux that answers control mode commands as tmux does.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use tauminus_domain::{PANE_LAUNCH_FORMAT, PANE_TAG_FORMAT, SshTarget};

use super::*;
use crate::fakes::{login, prompter};
use crate::ports::{
    BoxFuture, Credentials, ForwardHandle, ScriptOutcome, SftpPort, SshConnection, SshConnector,
    TunnelError,
};
use crate::{Connections, SessionConfig};

/// The window the host has `pane` in: a split window holds all its panes.
fn window_of_pane(state: &State, pane: u32) -> String {
    if let Some((window, _)) = state.split.iter().find(|(_, panes)| panes.contains(&pane)) {
        return format!("@{window}");
    }
    state
        .windows
        .iter()
        .find(|w| w.split(' ').nth(1) == Some(&format!("%{pane}")))
        .map_or_else(String::new, |w| w.split(' ').next().unwrap().to_owned())
}

/// Notes a capture or a key as run, with the window the host has its pane in.
fn note_executed(state: &mut State, command: &str, intended: &str) {
    let kind = if command.starts_with("capture-pane") {
        "capture"
    } else if command.starts_with("send-keys") {
        "keys"
    } else {
        return;
    };
    let target = command
        .split(" -t %")
        .nth(1)
        .and_then(|r| r.split(' ').next())
        .and_then(|n| n.parse().ok())
        .unwrap_or(0);
    let window = window_of_pane(state, target);
    state
        .executed
        .push((kind, target, window, intended.to_owned()));
}

/// The reply to `list-windows`, as the host prints it: all the windows, or the
/// one a `-f` names. Another client may split a window right after the listing.
fn list_windows(state: &mut State, line: &str) -> Vec<String> {
    // `-f '#{==:#{window_id},@N}'` lists that window only.
    let only = line
        .split("#{window_id},@")
        .nth(1)
        .and_then(|r| r.split('}').next())
        .map(|n| format!("@{n} "));
    // As the host prints it: the length of the pane's launch tag after
    // the pane count, `T0` for none.
    let listed = state
        .windows
        .iter()
        .filter(|w| only.as_ref().is_none_or(|prefix| w.starts_with(prefix)))
        .map(|w| {
            let mut parts = w.splitn(4, ' ');
            let (window, pane, panes) = (
                parts.next().unwrap_or(""),
                parts.next().unwrap_or(""),
                parts.next().unwrap_or(""),
            );
            let tag = pane
                .trim_start_matches('%')
                .parse::<u32>()
                .is_ok_and(|n| state.tagged.contains(&n));
            let length = if tag { 41 } else { 0 };
            format!(
                "{window} {pane} {panes} T{length} {}",
                parts.next().unwrap_or("")
            )
        })
        .collect();
    // Another client splits this window right after the listing.
    if only.is_none()
        && let Some(window) = state.split_after_listing.take()
    {
        let prefix = format!("@{window} ");
        if let Some(line) = state.windows.iter_mut().find(|w| w.starts_with(&prefix)) {
            let mut parts: Vec<String> = line.split(' ').map(str::to_owned).collect();
            parts[2] = "2".to_owned();
            *line = parts.join(" ");
        }
    }
    listed
}

/// The reply of a guarded line's check, which has none of its own to log.
const GUARD_HEAD: &str = "\u{0}guard";

/// What the fake tmux holds, and what it was sent.
#[derive(Default)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "each flag is one switch of the fake"
)]
pub(super) struct State {
    pub(super) version: String,
    /// `@W %P PANES NAME`.
    pub(super) windows: Vec<String>,
    pub(super) screens: HashMap<u32, Vec<String>>,
    pub(super) keys: HashMap<u32, Vec<u8>>,
    /// Hold a managed write at the transport, after all control queues.
    hold_write: Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>,
    pub(super) commands: Vec<String>,
    /// Printed just before a capture's reply: output the capture holds.
    pub(super) before_capture: Vec<u8>,
    /// What the login shell prints before tmux starts, with no line break.
    pub(super) greeting: Vec<u8>,
    /// No tmux on the host: the command ends at once.
    pub(super) absent: bool,
    /// tmux announces the session's window before the app lists them.
    pub(super) early_window: bool,
    /// The client came from a guarded attach: a second reply follows the
    /// command line's, empty when the guard held and `MISMATCH` when not.
    pub(super) guarded: Option<bool>,
    pub(super) to_app: Option<mpsc::Sender<TerminalEvent>>,
    pub(super) next_window: u32,
    /// The next capture is answered as it was asked, and its reply, and every
    /// reply after it, wait for `release`: tmux answers in order.
    pub(super) hold_capture: bool,
    /// The reply to the next `list-panes` waits for `release` too.
    pub(super) hold_list_panes: bool,
    pub(super) release: Arc<Notify>,
    /// Each capture and each key tmux executed: the command, the pane, and the
    /// window the host had the pane in at that moment.
    /// The window another client splits just after the next listing of windows.
    pub(super) split_after_listing: Option<u32>,
    /// The panes of a window that holds several, by window number.
    pub(super) split: HashMap<u32, Vec<u32>>,
    /// The panes that carry a launch tag, as the pane tag read answers.
    pub(super) tagged: HashSet<u32>,
    /// The pane tag read answers in a shape that cannot be read.
    pub(super) tag_unreadable: bool,
    /// What the launch read answers for a pane: the line tmux prints.
    pub(super) launch_replies: HashMap<u32, String>,
    /// The window a guard named, empty for a command that had none.
    pub(super) executed: Vec<(&'static str, u32, String, String)>,
}

#[derive(Clone, Default)]
pub(super) struct FakeTmux(Arc<StdMutex<State>>);

impl FakeTmux {
    pub(super) fn new(version: &str, windows: &[&str]) -> Self {
        let tmux = Self::default();
        {
            let mut state = lock(&tmux.0);
            state.version = version.to_owned();
            state.windows = windows.iter().map(|w| (*w).to_owned()).collect();
            state.next_window = 10;
        }
        tmux
    }

    pub(super) fn state(&self) -> std::sync::MutexGuard<'_, State> {
        lock(&self.0)
    }

    fn commands(&self) -> Vec<String> {
        self.state().commands.clone()
    }

    async fn emit(&self, text: &[u8]) {
        let to_app = self.state().to_app.clone();
        if let Some(to_app) = to_app {
            let _ = to_app.send(TerminalEvent::Output(text.to_vec())).await;
        }
    }

    async fn serve(self, mut inputs: mpsc::Receiver<TerminalInput>) {
        if self.state().absent {
            self.state().to_app = None;
            return;
        }
        // The reply to the command line's `new-session`.
        let mut first = self.state().greeting.clone();
        first.extend_from_slice(b"%begin 1 0 1\n%end 1 0 1\n");
        let guarded = self.state().guarded;
        match guarded {
            Some(true) => first.extend_from_slice(b"%begin 1 1 1\n%end 1 1 1\n"),
            Some(false) => first.extend_from_slice(b"%begin 1 1 1\nMISMATCH\n%end 1 1 1\n%exit\n"),
            None => {}
        }
        if self.state().early_window {
            first.extend_from_slice(b"%window-add @1\n");
        }
        self.emit(&first).await;
        if guarded == Some(false) {
            self.state().to_app = None;
            return;
        }
        let mut number = 1;
        while let Some(input) = inputs.recv().await {
            if matches!(input, TerminalInput::Pending(..)) {
                let held = self.state().hold_write.take();
                if let Some((ready, release)) = held {
                    let _ = ready.send(());
                    let _ = release.await;
                }
            }
            let Some((input, _delivery)) = input.at_writer() else {
                continue;
            };
            let text = match input {
                TerminalInput::Data(bytes) => String::from_utf8(bytes).unwrap(),
                TerminalInput::SecretBytes(bytes) => String::from_utf8(bytes.to_vec()).unwrap(),
                TerminalInput::Secret(secret) | TerminalInput::ControlLine(secret) => {
                    secret.as_str().to_owned()
                }
                _ => continue,
            };
            // `a ; b` is two commands, each with its reply.
            for line in text.lines().flat_map(|l| self.expand(l)) {
                let line = line.as_str();
                number += 1;
                let (lines, ok, after) = self.answer(line);
                let held = (line.starts_with("capture-pane")
                    && std::mem::take(&mut self.state().hold_capture))
                    || (line.starts_with("list-panes")
                        && std::mem::take(&mut self.state().hold_list_panes));
                if held {
                    let release = Arc::clone(&self.state().release);
                    release.notified().await;
                }
                let mut out = Vec::new();
                if line.starts_with("capture-pane") {
                    out.extend(self.state().before_capture.clone());
                }
                out.extend(format!("%begin 1 {number} 1\n").into_bytes());
                for l in &lines {
                    out.extend(format!("{l}\n").into_bytes());
                }
                let guard = if ok { "%end" } else { "%error" };
                out.extend(format!("{guard} 1 {number} 1\n").into_bytes());
                out.extend(after.into_bytes());
                self.emit(&out).await;
                if line == "detach-client" {
                    self.emit(b"%exit\n").await;
                    self.state().to_app = None;
                    return;
                }
            }
        }
    }

    /// The commands of a line, as tmux runs them: `a ; b` is two, each with its
    /// reply. A guarded line (`if-shell -F -t %P '#{==:#{window_id},@W}' "a" "b"`)
    /// is the check, which has a reply of its own, then the commands of the
    /// branch taken, decided now, by where the host has the pane: the pane in
    /// no window is a check that fails.
    fn expand(&self, line: &str) -> Vec<String> {
        // The check and the branch are one step: what runs is decided, and
        // noted as run, with the state locked, as tmux runs them in a row.
        let mut state = self.state();
        let Some(rest) = line.strip_prefix("if-shell -F -t %") else {
            let commands: Vec<String> = line.split(" ; ").map(str::to_owned).collect();
            for command in &commands {
                note_executed(&mut state, command, "");
            }
            return commands;
        };
        let pane: u32 = rest.split(' ').next().unwrap().parse().unwrap();
        let window = rest
            .split("{window_id},@")
            .nth(1)
            .and_then(|r| r.split('}').next())
            .unwrap()
            .to_owned();
        let quoted: Vec<&str> = line.split('"').collect();
        let (then, otherwise) = (quoted[1], quoted[3]);
        let holds = window_of_pane(&state, pane) == format!("@{window}");
        let mut out = vec![GUARD_HEAD.to_owned()];
        out.extend(
            if holds { then } else { otherwise }
                .split(" ; ")
                .map(str::to_owned),
        );
        for command in &out {
            note_executed(&mut state, command, &format!("@{window}"));
        }
        out
    }

    /// The reply's lines, whether it is `%end`, and what tmux prints after.
    fn answer(&self, line: &str) -> (Vec<String>, bool, String) {
        if line == GUARD_HEAD {
            return (vec![], true, String::new());
        }
        let mut state = self.state();
        state.commands.push(line.to_owned());
        if let Some(text) = line
            .strip_prefix("display-message -p 'tauminus-guard-refused ")
            .and_then(|r| r.strip_suffix('\''))
        {
            return (
                vec![format!("tauminus-guard-refused {text}")],
                true,
                String::new(),
            );
        }
        let pane = |line: &str| -> u32 {
            line.split(" -t %")
                .nth(1)
                .and_then(|r| r.split(' ').next())
                .and_then(|n| n.parse().ok())
                .unwrap_or(0)
        };
        if line == "display-message -p '#{version}'" {
            return (vec![state.version.clone()], true, String::new());
        }
        if line.starts_with("list-windows") {
            return (list_windows(&mut state, line), true, String::new());
        }
        if let Some(window) = line
            .strip_prefix("list-panes -t @")
            .and_then(|r| r.split(' ').next())
            .and_then(|n| n.parse::<u32>().ok())
        {
            let panes = state.split.get(&window).cloned().unwrap_or_else(|| {
                state
                    .windows
                    .iter()
                    .filter(|w| w.starts_with(&format!("@{window} ")))
                    .filter_map(|w| w.split(' ').nth(1)?.trim_start_matches('%').parse().ok())
                    .collect()
            });
            let listed: Vec<String> = panes.iter().map(|p| format!("%{p}")).collect();
            return (listed, true, String::new());
        }
        if line.starts_with("capture-pane") {
            let screen = state.screens.get(&pane(line)).cloned().unwrap_or_default();
            return (screen, true, String::new());
        }
        if line.starts_with("display-message -p -t %") && line.contains(PANE_LAUNCH_FORMAT) {
            let reply = state
                .launch_replies
                .get(&pane(line))
                .cloned()
                .unwrap_or_else(|| " 4242".to_owned());
            return (vec![reply], true, String::new());
        }
        if line.starts_with("display-message -p -t %") && line.contains(PANE_TAG_FORMAT) {
            let reply = if state.tag_unreadable {
                "what".to_owned()
            } else if state.tagged.contains(&pane(line)) {
                "41".to_owned()
            } else {
                "0".to_owned()
            };
            return (vec![reply], true, String::new());
        }
        if line.starts_with("display-message -p -t %") {
            return (vec!["3 1 0".into()], true, String::new());
        }
        if line.starts_with("send-keys -H -t %") {
            let target = pane(line);
            let bytes: Vec<u8> = line
                .split(' ')
                .skip(4)
                .map(|h| u8::from_str_radix(h, 16).unwrap())
                .collect();
            state.keys.entry(target).or_default().extend(bytes);
            return (vec![], true, String::new());
        }
        if line == "new-window" {
            let window = state.next_window;
            state.next_window += 1;
            state.windows.push(format!("@{window} %{window} 1 new"));
            return (vec![], true, format!("%window-add @{window}\n"));
        }
        if line.starts_with("refresh-client") || line == "detach-client" {
            return (vec![], true, String::new());
        }
        (vec!["unknown command".into()], false, String::new())
    }
}

pub(super) struct Ends(pub(super) FakeTmux);

impl Terminator for Ends {
    fn terminate(&self) {
        self.0.state().to_app = None;
    }
}

/// A control client's channel, served by `tmux`.
pub(super) fn control_stream(tmux: &FakeTmux) -> TerminalStream {
    let (to_app, events) = mpsc::channel(64);
    let (input, inputs) = mpsc::channel(64);
    tmux.state().to_app = Some(to_app);
    tokio::spawn(tmux.clone().serve(inputs));
    TerminalStream {
        input,
        events,
        terminator: Box::new(Ends(tmux.clone())),
    }
}

#[derive(Clone, Default)]
pub(super) struct Topology(Arc<StdMutex<Vec<TopologyEvent>>>);

impl TopologySink for Topology {
    fn send(&self, event: TopologyEvent) -> Result<(), SinkClosed> {
        lock(&self.0).push(event);
        Ok(())
    }
}

impl Topology {
    pub(super) fn events(&self) -> Vec<TopologyEvent> {
        lock(&self.0).clone()
    }
}

#[derive(Clone, Default)]
pub(super) struct Sink {
    output: Arc<StdMutex<Vec<u8>>>,
    exits: Arc<StdMutex<Vec<Option<u32>>>>,
    /// The output's length at each mark that the first screen was complete.
    drawn: Arc<StdMutex<Vec<usize>>>,
}

impl OutputSink for Sink {
    fn send_output(&self, batch: Vec<u8>) -> Result<(), SinkClosed> {
        lock(&self.output).extend(batch);
        Ok(())
    }

    fn send_exit(&self, code: Option<u32>) {
        lock(&self.exits).push(code);
    }

    fn send_drawn(&self) {
        let at = lock(&self.output).len();
        lock(&self.drawn).push(at);
    }
}

impl Sink {
    /// The output's length at each mark that the first screen was complete.
    pub(super) fn drawn(&self) -> Vec<usize> {
        lock(&self.drawn).clone()
    }

    pub(super) fn bytes(&self) -> Vec<u8> {
        lock(&self.output).clone()
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&lock(&self.output)).into_owned()
    }
}

struct World {
    tmux: FakeTmux,
    tmuxes: TmuxSessions,
    sessions: Arc<SessionManager>,
    topology: Topology,
}

fn world(version: &str, windows: &[&str]) -> World {
    world_of(version, windows, SessionConfig::default())
}

fn world_of(version: &str, windows: &[&str], config: SessionConfig) -> World {
    let tmux = FakeTmux::new(version, windows);
    let sessions = Arc::new(SessionManager::new(config));
    World {
        tmuxes: TmuxSessions::new(Arc::clone(&sessions)),
        tmux,
        sessions,
        topology: Topology::default(),
    }
}

fn work_login() -> Login {
    login("db", "db.example")
}

#[tokio::test]
async fn cancelling_before_the_attach_reply_terminates_the_control_stream() {
    let world = world("3.4", &["work"]);
    let (to_app, events) = mpsc::channel(1);
    let (input, _commands) = mpsc::channel(1);
    world.tmux.state().to_app = Some(to_app);
    let login = work_login();
    let mut opening = Box::pin(world.tmuxes.open_client(
        &login,
        TerminalSize::new(100, 30).unwrap(),
        world.topology.clone(),
        TerminalStream {
            input,
            events,
            terminator: Box::new(Ends(world.tmux.clone())),
        },
        true,
        false,
    ));
    tokio::select! {
        biased;
        result = &mut opening => panic!("attach passed before the reply: {result:?}"),
        () = tokio::task::yield_now() => {}
    }
    drop(opening);
    assert!(world.tmux.state().to_app.is_none());
    assert!(lock(&world.tmuxes.controls).is_empty());
}

impl World {
    /// A control client on the fake server, as an attach by key gives one
    /// once the host confirmed the key: the stream starts, and its windows
    /// are listed.
    async fn open(&self) -> Result<Opened, TmuxError> {
        let login = work_login();
        let stream = control_stream(&self.tmux);
        self.tmuxes
            .open_client(
                &login,
                TerminalSize::new(100, 30).unwrap(),
                self.topology.clone(),
                stream,
                false,
                false,
            )
            .await
    }

    /// As [`World::open`], for a session that is an agent's.
    async fn open_agent(&self) -> Result<Opened, TmuxError> {
        let stream = control_stream(&self.tmux);
        self.tmuxes
            .open_client(
                &work_login(),
                TerminalSize::new(100, 30).unwrap(),
                self.topology.clone(),
                stream,
                false,
                true,
            )
            .await
    }
}

pub(super) async fn until(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..400 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("never: {what}");
}

#[tokio::test]
async fn opens_with_the_session_s_windows_and_its_size() {
    let world = world("3.4", &["@1 %1 1 shell", "@2 %5 1 vim notes.md"]);
    let opened = world.open().await.unwrap();
    assert_eq!(
        opened.windows,
        vec![
            TabWindow {
                window: WindowId(1),
                pane: PaneId(1),
                name: "shell".into()
            },
            TabWindow {
                window: WindowId(2),
                pane: PaneId(5),
                name: "vim notes.md".into()
            },
        ]
    );
    until("the size", || {
        world
            .tmux
            .commands()
            .contains(&"refresh-client -C 100x30".to_owned())
    })
    .await;
    // No tab shows them yet: their output does not cross the link.
    until("the pauses", || {
        let commands = world.tmux.commands();
        ["%1", "%5"]
            .iter()
            .all(|p| commands.contains(&format!("refresh-client -A '{p}:pause'")))
    })
    .await;
}

#[tokio::test]
async fn refuses_old_tmux_and_split_windows_and_detaches() {
    for (version, windows, refused) in [
        ("3.1c", vec!["@1 %1 1 a"], "Version"),
        ("2.7", vec!["@1 %1 1 a"], "Version"),
        ("master", vec!["@1 %1 1 a"], "Version"),
        ("3.3a", vec!["@1 %1 1 a", "@2 %2 3 split"], "Split"),
    ] {
        let world = world(version, &windows);
        let error = world.open().await.unwrap_err();
        assert!(
            format!("{error:?}").starts_with(refused),
            "{version}: {error:?}"
        );
        until("the detach", || {
            world.tmux.commands().contains(&"detach-client".to_owned())
        })
        .await;
    }
}

#[tokio::test]
async fn a_shown_pane_draws_its_screen_then_streams_and_takes_keys() {
    let world = world("3.2a", &["@1 %1 1 shell"]);
    world
        .tmux
        .state()
        .screens
        .insert(1, vec!["$ ls".into(), "a b".into(), "$ ".into()]);
    // Printed before the capture's reply: already on the captured screen.
    world.tmux.state().before_capture = b"%output %1 OLD\n".to_vec();
    let opened = world.open().await.unwrap();
    let sink = Sink::default();
    let id = world
        .tmuxes
        .attach_pane(
            opened.control,
            PaneId(1),
            TerminalSize::new(100, 30).unwrap(),
            sink.clone(),
        )
        .await
        .unwrap();
    until("the screen", || sink.text().contains("a b")).await;
    assert!(sink.text().contains("$ ls\x1b[0m\r\na b\x1b[0m\r\n$ "));
    // The modes as tmux has them: none set by the program here.
    assert!(sink.text().contains("\x1b[?1049l\x1b[r"));
    assert!(!sink.text().contains("\x1b[?1049h"));
    assert!(
        sink.text().ends_with("\x1b[2;4H"),
        "cursor at 3,1: {:?}",
        sink.text()
    );
    assert!(!sink.text().contains("OLD"));
    // The view is told the first screen is complete right after it.
    until("the mark", || !lock(&sink.drawn).is_empty()).await;
    let screen = sink.bytes().len();
    assert_eq!(*lock(&sink.drawn), [screen]);
    world.tmux.emit(b"%output %1 hi\\015\\012\n").await;
    until("the output", || sink.text().ends_with("hi\r\n")).await;
    // Output after it marks nothing more.
    assert_eq!(*lock(&sink.drawn), [screen]);
    world.sessions.write(id, "pwd\r".into()).await.unwrap();
    until("the keys", || {
        world
            .tmux
            .state()
            .keys
            .get(&1)
            .is_some_and(|k| k == b"pwd\r")
    })
    .await;
    // The meta is the saved host's, so the guard applies as on SSH.
    assert_eq!(world.sessions.meta(id).unwrap().kind, SessionKind::Ssh);
    assert!(world.sessions.meta(id).unwrap().host.is_some());
}

#[tokio::test]
async fn a_refused_write_at_the_tmux_transport_preserves_the_next_reply() {
    let world = world("3.4", &["@1 %1 1 shell"]);
    let opened = world.open().await.unwrap();
    let sink = Sink::default();
    let id = world
        .tmuxes
        .attach_pane(
            opened.control,
            PaneId(1),
            TerminalSize::new(100, 30).unwrap(),
            sink.clone(),
        )
        .await
        .unwrap();
    until("pane confirmed", || !sink.text().is_empty()).await;
    let (ready, held) = oneshot::channel();
    let (release, gate) = oneshot::channel();
    world.tmux.state().hold_write = Some((ready, gate));
    let current = Arc::new(AtomicBool::new(true));
    let prompt = Arc::clone(&current);
    let permit = world.sessions.try_reserve_input(id).unwrap().unwrap();
    let (refused, verdict) = oneshot::channel();
    let mut refused = Some(refused);
    assert!(
        world
            .sessions
            .admit_text(
                id,
                permit,
                "old answer".repeat(200),
                false,
                (
                    Box::new(move |start| {
                        let allowed = prompt.load(Ordering::Acquire)
                            && start() == std::task::Poll::Ready(true);
                        refused.take().unwrap().send(!allowed).unwrap();
                        allowed
                    }),
                    Box::new(|_| {})
                )
            )
            .unwrap()
    );
    held.await.unwrap();
    current.store(false, Ordering::Release);
    world
        .sessions
        .write_text(id, "manual".into())
        .await
        .unwrap();
    release.send(()).unwrap();
    assert!(verdict.await.unwrap());
    until("manual keys", || {
        world
            .tmux
            .state()
            .keys
            .get(&1)
            .is_some_and(|v| v == b"manual")
    })
    .await;
    let control = world.tmuxes.control(opened.control).unwrap();
    assert_eq!(control.ask(TmuxCommand::Version).await.unwrap(), ["3.4"]);
    assert_eq!(world.tmux.state().keys[&1], b"manual");
}

#[tokio::test]
async fn a_pane_of_an_agent_client_is_registered_as_an_agent_s_and_a_plain_one_is_not() {
    for (agent, expected) in [(true, true), (false, false)] {
        let world = world("3.4", &["@1 %1 1 shell"]);
        let opened = if agent {
            world.open_agent().await.unwrap()
        } else {
            world.open().await.unwrap()
        };
        let id = world
            .tmuxes
            .attach_pane(
                opened.control,
                PaneId(1),
                TerminalSize::new(100, 30).unwrap(),
                Sink::default(),
            )
            .await
            .unwrap();
        assert_eq!(world.sessions.meta(id).unwrap().agent, expected);
    }
}

#[tokio::test]
async fn names_and_reasons_the_host_wrote_are_cleaned_and_capped() {
    let long = "n".repeat(5000);
    let hostile = "@1 %1 1 evil\u{202e}name\u{7}".to_owned();
    let world = world("3.4", &[&hostile, &format!("@2 %2 1 {long}")]);
    let opened = world.open().await.unwrap();
    assert_eq!(opened.windows[0].name, "evilname");
    assert_eq!(opened.windows[1].name.chars().count(), MAX_NAME_CHARS);
    world
        .tmux
        .emit("%window-renamed @1 re\u{202e}named\u{1b}[2J\n".as_bytes())
        .await;
    until("the rename", || {
        world
            .topology
            .events()
            .iter()
            .any(|e| matches!(e, TopologyEvent::Renamed { name, .. } if name == "renamed[2J"))
    })
    .await;
    let reason = format!("%exit \u{202e}{}\n", "r".repeat(5000));
    world.tmux.emit(reason.as_bytes()).await;
    until("the end", || {
        world.topology.events().iter().any(|e| {
            matches!(e, TopologyEvent::Ended { reason: Some(r), .. }
                if r.chars().count() == MAX_NAME_CHARS && !r.contains('\u{202e}'))
        })
    })
    .await;
}

#[tokio::test]
async fn a_flood_of_windows_is_counted_not_stored_and_costs_few_listings() {
    let many: Vec<String> = (1..=1000).map(|n| format!("@{n} %{n} 1 w{n}")).collect();
    let refs: Vec<&str> = many.iter().map(String::as_str).collect();
    let world = world("3.4", &refs);
    let opened = world.open().await.unwrap();
    assert_eq!(opened.windows.len(), MAX_WINDOWS);
    assert_eq!(
        world.tmuxes.omitted_windows(opened.control).unwrap(),
        1000 - MAX_WINDOWS
    );
    // 100 000 announcements in one read.
    let mut flood = String::new();
    for n in 2000..102_000 {
        let _ = writeln!(flood, "%window-add @{n}");
    }
    world.tmux.emit(flood.as_bytes()).await;
    // The client answers and is still there.
    world.tmuxes.new_window(opened.control).unwrap();
    until("a listing after the flood", || {
        world
            .tmux
            .commands()
            .iter()
            .filter(|c| c.starts_with("list-windows"))
            .count()
            >= 3
    })
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let listings = world
        .tmux
        .commands()
        .iter()
        .filter(|c| c.starts_with("list-windows"))
        .count();
    assert!(listings <= 6, "{listings} listings for one flood");
    assert!(world.tmuxes.omitted_windows(opened.control).is_ok());
    let tracked = lock(&lock(&world.tmuxes.controls)[&opened.control].windows).len();
    assert!(tracked <= MAX_WINDOWS, "{tracked}");
    assert!(
        !world
            .topology
            .events()
            .iter()
            .any(|e| matches!(e, TopologyEvent::Ended { .. }))
    );
}

fn many_windows(count: usize) -> Vec<String> {
    (1..=count).map(|n| format!("@{n} %{n} 1 w{n}")).collect()
}

fn totals(world: &World) -> Vec<usize> {
    world
        .topology
        .events()
        .iter()
        .filter_map(|e| match e {
            TopologyEvent::Total { total } => Some(*total),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn windows_past_the_limit_are_counted_listed_by_page_and_can_be_shown() {
    for count in [257, 1000] {
        let lines = many_windows(count);
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let world = world("3.4", &refs);
        let opened = world.open().await.unwrap();
        // The bar gets the first 256 and the count of all.
        assert_eq!(opened.windows.len(), MAX_WINDOWS, "{count}");
        assert_eq!(opened.total, count);
        assert_eq!(
            world.tmuxes.omitted_windows(opened.control).unwrap(),
            count - MAX_WINDOWS
        );
        // A search finds a window past the limit, by name or by number.
        for query in ["w257", "257"] {
            let page = world
                .tmuxes
                .windows_page(opened.control, query, 0, 10)
                .await
                .unwrap();
            assert_eq!(page.total, count);
            assert!(
                page.items.iter().any(|w| w.window == WindowId(257)),
                "{query}"
            );
        }
        // Showing it works: the pane attaches and its screen is read.
        let page = world
            .tmuxes
            .windows_page(opened.control, "w257", 0, 10)
            .await
            .unwrap();
        let target = page
            .items
            .iter()
            .find(|w| w.window == WindowId(257))
            .unwrap();
        let shown = world
            .tmuxes
            .attach_pane(
                opened.control,
                target.pane,
                TerminalSize::default(),
                Sink::default(),
            )
            .await;
        assert!(shown.is_ok(), "{count}: {shown:?}");
        until("its screen was read", || {
            world
                .tmux
                .commands()
                .iter()
                .any(|c| c.starts_with("capture-pane") && c.contains("%257"))
        })
        .await;
        // The count is exact on a page, and a page is bounded.
        let all = world
            .tmuxes
            .windows_page(opened.control, "", 0, 100_000)
            .await
            .unwrap();
        assert_eq!(
            (all.total, all.matched, all.items.len()),
            (count, count, MAX_PAGE)
        );
    }
}

#[tokio::test]
async fn a_window_added_at_the_limit_and_one_closed_or_renamed_past_it_are_followed() {
    let lines = many_windows(MAX_WINDOWS);
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    let world = world("3.4", &refs);
    let opened = world.open().await.unwrap();
    assert_eq!(
        (opened.windows.len(), opened.total),
        (MAX_WINDOWS, MAX_WINDOWS)
    );
    // New window at 256: not in the bar's list, counted, and found by a page.
    world.tmuxes.new_window(opened.control).unwrap();
    until("the count", || totals(&world).contains(&(MAX_WINDOWS + 1))).await;
    let page = world
        .tmuxes
        .windows_page(opened.control, "new", 0, 10)
        .await
        .unwrap();
    assert_eq!(page.items.len(), 1);
    assert!(
        world
            .tmuxes
            .attach_pane(
                opened.control,
                page.items[0].pane,
                TerminalSize::default(),
                Sink::default()
            )
            .await
            .is_ok()
    );
    // A window past the limit renamed on the host reaches the bar as an event,
    // and one closed there lowers the count.
    world
        .tmux
        .emit(format!("%window-renamed @{} renamed\n", page.items[0].window.0).as_bytes())
        .await;
    until("the rename", || {
        world
            .topology
            .events()
            .iter()
            .any(|e| matches!(e, TopologyEvent::Renamed { name, .. } if name == "renamed"))
    })
    .await;
    world
        .tmux
        .emit(format!("%window-close @{}\n", page.items[0].window.0).as_bytes())
        .await;
    until("the lower count", || {
        totals(&world).last() == Some(&MAX_WINDOWS)
    })
    .await;
}

#[tokio::test]
async fn a_window_the_list_offered_is_found_and_tracked_again_whatever_came_after() {
    for count in [400, 1000] {
        let lines = many_windows(count);
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let world = world("3.4", &refs);
        let opened = world.open().await.unwrap();
        let bound = MAX_WINDOWS + EXTRA_TRACKED;
        // Page through everything, keeping what each page offered, as the
        // list the view accumulates does.
        let mut offered: Vec<TabWindow> = Vec::new();
        let mut offset = 0;
        while offset < count {
            let page = world
                .tmuxes
                .windows_page(opened.control, "", offset, MAX_PAGE)
                .await
                .unwrap();
            offered.extend(page.items);
            offset += MAX_PAGE;
        }
        assert_eq!(offered.len(), count);
        // Select earlier results after later pages evicted them: the first
        // page, the 257th, the 300th, and the 257th again. Each opens.
        for number in [5, 257, 300, 257, 399] {
            let target = offered
                .iter()
                .find(|w| w.window == WindowId(number))
                .unwrap()
                .clone();
            let resolved = world
                .tmuxes
                .resolve_window(opened.control, target.window)
                .await;
            assert_eq!(
                resolved.expect("resolves").pane,
                target.pane,
                "{count} {number}"
            );
            let session = world
                .tmuxes
                .attach_pane(
                    opened.control,
                    target.pane,
                    TerminalSize::default(),
                    Sink::default(),
                )
                .await;
            assert!(session.is_ok(), "{count} window {number}: {session:?}");
            world.sessions.close(session.unwrap()).unwrap();
            let controls = lock(&world.tmuxes.controls);
            let control = &controls[&opened.control];
            assert!(lock(&control.windows).len() <= bound);
            assert!(lock(&control.panes).len() <= bound);
            assert!(lock(&control.extras).len() <= EXTRA_TRACKED);
        }
        // The pane id alone also finds its window again: the backstop when a
        // pane was dropped and the view shows it without asking first.
        let late = offered
            .iter()
            .find(|w| w.window == WindowId(260))
            .unwrap()
            .clone();
        for w in 261..=(261 + u32::try_from(EXTRA_TRACKED).unwrap() + 4) {
            let more = offered.iter().find(|x| x.window == WindowId(w)).unwrap();
            world
                .tmuxes
                .resolve_window(opened.control, more.window)
                .await
                .unwrap();
        }
        let session = world
            .tmuxes
            .attach_pane(
                opened.control,
                late.pane,
                TerminalSize::default(),
                Sink::default(),
            )
            .await;
        assert!(session.is_ok(), "{count}: {session:?}");
    }
}

#[tokio::test]
async fn a_window_closed_between_the_list_and_the_selection_is_gone() {
    let lines = many_windows(400);
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    let world = world("3.4", &refs);
    let opened = world.open().await.unwrap();
    let page = world
        .tmuxes
        .windows_page(opened.control, "w300", 0, 10)
        .await
        .unwrap();
    let target = page
        .items
        .iter()
        .find(|w| w.window == WindowId(300))
        .unwrap()
        .clone();
    // It closes on the host after the page was read.
    world
        .tmux
        .state()
        .windows
        .retain(|w| !w.starts_with("@300 "));
    world.tmux.emit(b"%window-close @300\n").await;
    let resolved = world
        .tmuxes
        .resolve_window(opened.control, target.window)
        .await;
    assert!(
        matches!(resolved, Err(TmuxError::WindowGone)),
        "{resolved:?}"
    );
    let shown = world
        .tmuxes
        .attach_pane(
            opened.control,
            target.pane,
            TerminalSize::default(),
            Sink::default(),
        )
        .await;
    assert!(matches!(shown, Err(TmuxError::WindowGone)), "{shown:?}");
}

/// A session of 400 windows whose extras are full, with window 300 the oldest
/// of them, so the next page that offers a new window drops it if it can.
async fn full_with_the_oldest_extra(world: &World) -> Opened {
    world
        .tmux
        .state()
        .screens
        .insert(300, vec!["the screen".to_owned()]);
    let opened = world.open().await.unwrap();
    world
        .tmuxes
        .windows_page(opened.control, "w300", 0, 5)
        .await
        .unwrap();
    // 127 others after it: the table is at its bound.
    let mut seen = 1;
    let mut offset = 256;
    while seen < EXTRA_TRACKED {
        let page = world
            .tmuxes
            .windows_page(opened.control, "", offset, 50)
            .await
            .unwrap();
        offset += 50;
        seen = lock(&lock(&world.tmuxes.controls)[&opened.control].extras).len();
        assert_ne!(page.items.len(), 0);
    }
    opened
}

/// Reads pages that offer windows other than 300, enough to drop every extra
/// that may be dropped.
async fn page_load(world: &World, control: ControlId) {
    for offset in [256, 306, 356, 0] {
        let _ = world.tmuxes.windows_page(control, "", offset, 50).await;
    }
    for query in ["w3", "w2", "w39"] {
        let _ = world.tmuxes.windows_page(control, query, 0, 100).await;
    }
}

async fn sees_screen_and_output(world: &World, sink: &Sink, token: &str) {
    until("the redraw", || sink.text().contains("the screen")).await;
    world
        .tmux
        .emit(format!("%output %300 {token}\n").as_bytes())
        .await;
    until("later output", || sink.text().contains(token)).await;
}

fn install_hook(
    world: &World,
    hook: impl Fn(HandoffStep) -> BoxFuture<'static, ()> + Send + Sync + 'static,
) {
    *lock(&world.tmuxes.handoff_hook) = Some(Arc::new(hook));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_page_read_at_any_point_of_an_attach_never_leaves_the_new_pane_blank() {
    for step in [
        HandoffStep::BeforeLookup,
        HandoffStep::Pinned,
        HandoffStep::Capturing,
        HandoffStep::Attached,
    ] {
        let lines = many_windows(400);
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let world = Arc::new(world("3.4", &refs));
        let opened = full_with_the_oldest_extra(&world).await;
        let target = world
            .tmuxes
            .windows_page(opened.control, "w300", 0, 5)
            .await
            .unwrap()
            .items
            .into_iter()
            .find(|w| w.window == WindowId(300))
            .unwrap();
        // Make it the oldest again: the page just read made it the newest.
        page_load(&world, opened.control).await;
        let again = world
            .tmuxes
            .resolve_window(opened.control, WindowId(300))
            .await
            .unwrap();
        assert_eq!(again.pane, target.pane);
        // The page load arrives at `step`, as the attach reaches it.
        let (control, runner) = (opened.control, Arc::clone(&world));
        install_hook(&world, move |at| {
            let (runner, fire) = (Arc::clone(&runner), at == step);
            Box::pin(async move {
                if fire {
                    page_load(&runner, control).await;
                }
            })
        });
        let sink = Sink::default();
        let session = world
            .tmuxes
            .attach_pane(
                opened.control,
                target.pane,
                TerminalSize::default(),
                sink.clone(),
            )
            .await;
        assert!(session.is_ok(), "{step:?}: {session:?}");
        sees_screen_and_output(&world, &sink, &format!("after-{step:?}")).await;
    }
}

#[derive(Clone, Copy, Debug)]
enum Order {
    Resolve,
    EvictByPage,
    /// The attach goes on to its next point; the first one starts it.
    AttachStep,
    Output,
}

const ORDERS: [Order; 4] = [
    Order::Resolve,
    Order::EvictByPage,
    Order::AttachStep,
    Order::Output,
];

/// One ordering of the page loads, the lookup and the output with the attach,
/// whose four points and end are moves of their own. The rule: once the attach
/// has gone through, its sink gets the redraw and what the pane prints next.
async fn run_order(moves: &[Order], start_evicted: bool) {
    let lines = many_windows(400);
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    let world = Arc::new(world("3.4", &refs));
    let opened = full_with_the_oldest_extra(&world).await;
    let control = opened.control;
    let pane = PaneId(300);
    if start_evicted {
        // The window the list offered is no longer tracked: the attach has to
        // look it up and track it again.
        page_load(&world, control).await;
        assert!(!lock(&lock(&world.tmuxes.controls)[&control].panes).contains_key(&pane));
    }
    let reached = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    {
        let (reached, gate) = (Arc::clone(&reached), Arc::clone(&gate));
        install_hook(&world, move |_| {
            let (reached, gate) = (Arc::clone(&reached), Arc::clone(&gate));
            Box::pin(async move {
                reached.fetch_add(1, Ordering::SeqCst);
                gate.acquire().await.unwrap().forget();
            })
        });
    }
    let sink = Sink::default();
    let mut attach: Option<tokio::task::JoinHandle<Result<SessionId, TmuxError>>> = None;
    let mut expected = 0;
    let label = format!("{moves:?} (evicted at start: {start_evicted})");
    for mv in moves {
        match mv {
            Order::Resolve => {
                let _ = world.tmuxes.resolve_window(control, WindowId(300)).await;
            }
            Order::EvictByPage => page_load(&world, control).await,
            Order::Output => {
                world.tmux.emit(b"%output %300 noise\n").await;
            }
            Order::AttachStep => match &attach {
                None => {
                    let (runner, sink) = (Arc::clone(&world), sink.clone());
                    attach = Some(tokio::spawn(async move {
                        runner
                            .tmuxes
                            .attach_pane(control, pane, TerminalSize::default(), sink)
                            .await
                    }));
                    expected = 1;
                    until(&format!("{label}: the first point"), || {
                        reached.load(Ordering::SeqCst) >= expected
                    })
                    .await;
                }
                Some(task) if !task.is_finished() => {
                    gate.add_permits(1);
                    expected += 1;
                    let task = attach.as_ref().unwrap();
                    for _ in 0..400 {
                        if reached.load(Ordering::SeqCst) >= expected || task.is_finished() {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(2)).await;
                    }
                }
                Some(_) => {}
            },
        }
    }
    // The rest of the attach goes through.
    gate.add_permits(16);
    let result = if let Some(task) = attach {
        Some(task.await.unwrap())
    } else {
        let _ = world
            .tmuxes
            .attach_pane(control, pane, TerminalSize::default(), sink.clone())
            .await
            .map(|_| ());
        // Without a task the hook is not used here: it never blocks.
        None
    };
    let attached = result.as_ref().is_none_or(Result::is_ok);
    assert!(attached, "{label}: {result:?}");
    sees_screen_and_output(&world, &sink, "final-token").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_ordering_of_a_page_load_the_lookup_the_attach_and_output_keeps_the_sink_fed() {
    let mut frontier: Vec<Vec<Order>> = vec![vec![]];
    let mut checked = 0;
    for _length in 1..=5 {
        let mut next = Vec::new();
        for prefix in &frontier {
            for mv in ORDERS {
                let mut sequence = prefix.clone();
                sequence.push(mv);
                run_order(&sequence, false).await;
                checked += 1;
                next.push(sequence);
            }
        }
        frontier = next;
    }
    assert_eq!(checked, 4 + 16 + 64 + 256 + 1024);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_ordering_with_the_pane_dropped_at_the_start_still_opens_a_live_window() {
    let mut frontier: Vec<Vec<Order>> = vec![vec![]];
    let mut checked = 0;
    for _length in 1..=5 {
        let mut next = Vec::new();
        for prefix in &frontier {
            for mv in ORDERS {
                let mut sequence = prefix.clone();
                sequence.push(mv);
                // The attach goes through the look-up and the track again, and
                // a window that is live never fails to open.
                run_order(&sequence, true).await;
                checked += 1;
                next.push(sequence);
            }
        }
        frontier = next;
    }
    assert_eq!(checked, 4 + 16 + 64 + 256 + 1024);
}

/// [`until`] for a run that loads the machine on purpose: ten seconds.
async fn patiently(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..2000 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("never: {what}");
}

fn life_of(control: &Control, pane: u32) -> Option<Life> {
    lock(&control.panes)
        .get(&PaneId(pane))
        .map(|p| lock(&p.state).life.life)
}

fn window_info(window: u32, pane: u32) -> WindowInfo {
    WindowInfo {
        window: WindowId(window),
        pane: PaneId(pane),
        panes: 1,
        tagged: None,
        name: format!("w{window}"),
    }
}

/// What the reader writes of the commands on panes, in order, dropping those
/// whose generation is no longer the pane's, and whether each pane is paused.
fn replay(
    control: &Control,
    requests: &mut mpsc::Receiver<Outgoing>,
    paused: &mut HashMap<PaneId, bool>,
) {
    while let Ok(request) = requests.try_recv() {
        if let Outgoing::Pane {
            pane,
            generation,
            what,
        } = request
        {
            let current = lock(&control.panes)
                .get(&pane)
                .map(|p| lock(&p.state).life.generation);
            if current != Some(generation) {
                continue;
            }
            match what {
                PaneCommand::Pause => {
                    paused.insert(pane, true);
                }
                PaneCommand::Continue => {
                    paused.insert(pane, false);
                }
                PaneCommand::Capture { .. } => {}
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Op {
    AttachClaim,
    AttachContinueCapture,
    ReaderAdd,
    ReaderPause,
    TopologySame,
    TopologyReplaced,
    Evict,
    /// The attach held the pane and the session table was full: it ends
    /// without having begun.
    ReservationFails,
}

const OPS: [Op; 8] = [
    Op::AttachClaim,
    Op::AttachContinueCapture,
    Op::ReaderAdd,
    Op::ReaderPause,
    Op::TopologySame,
    Op::TopologyReplaced,
    Op::Evict,
    Op::ReservationFails,
];

/// One window whose pane an attach, the reader and tmux act on in `ops` order,
/// checked after every step against the rule of `pane_life`. `eager` writes
/// the queued commands after each step, else all at the end.
#[expect(
    clippy::too_many_lines,
    reason = "one table of operations and the rule after each"
)]
fn run_ops(ops: &[Op], eager: bool) {
    let (control, mut requests) = Control::for_test();
    let mut paused: HashMap<PaneId, bool> = HashMap::new();
    let (window, mut current, mut next) = (1_u32, 1_u32, 2_u32);
    control.add(
        &TabWindow {
            window: WindowId(window),
            pane: PaneId(current),
            name: "w1".into(),
        },
        false,
    );
    let mut held: Option<PanePin> = None;
    let mut replaced_events = 0;
    let label = format!("{ops:?} eager={eager}");
    for op in ops {
        let before = life_of(&control, current);
        let in_use = matches!(before, Some(Life::Pinned | Life::Attaching | Life::Live));
        match op {
            Op::AttachClaim => {
                if held.is_none() && matches!(before, None | Some(Life::Hidden)) {
                    held = control
                        .track(
                            &TabWindow {
                                window: WindowId(window),
                                pane: PaneId(current),
                                name: "w1".into(),
                            },
                            true,
                        )
                        .ok()
                        .flatten();
                }
            }
            Op::AttachContinueCapture => {
                if let Some(pin) = held.take() {
                    // A pane replaced since the claim cannot begin: the attach
                    // fails and releases its pin, queuing nothing.
                    if let Ok((_, generation)) = TmuxSessions::begin(&pin.0) {
                        transition(&mut lock(&pin.0.state), Event::Installed);
                        control.queue(PaneId(current), generation, PaneCommand::Continue);
                        control.queue(
                            PaneId(current),
                            generation,
                            PaneCommand::Capture {
                                history: 0,
                                window: WindowId(window),
                            },
                        );
                    }
                }
            }
            Op::ReaderAdd => {
                let shown = control.follow_window(&window_info(window, current));
                // A window already tracked is not announced again.
                assert!(shown.is_none() || before.is_none(), "{label}: {op:?}");
            }
            Op::ReaderPause => {
                control.add(
                    &TabWindow {
                        window: WindowId(window),
                        pane: PaneId(current),
                        name: "w1".into(),
                    },
                    false,
                );
            }
            Op::TopologySame => {
                let shown = control.follow_window(&window_info(window, current));
                // The pane an attach holds or a session shows is never attached again.
                assert!(
                    !(in_use && shown.is_some()),
                    "{label}: {op:?} reattached a pane in use"
                );
            }
            Op::TopologyReplaced => {
                let shown = control.follow_window(&window_info(window, next));
                // One tell for the new pane, none for a window that was not tracked.
                if let Some(shown) = &shown {
                    assert_eq!(shown.pane, PaneId(next), "{label}");
                    replaced_events += 1;
                }
                current = next;
                next += 1;
            }
            Op::ReservationFails => {
                // The pin is released with no attach begun.
                drop(held.take());
            }
            Op::Evict => {
                let gone = control.try_evict(WindowId(window));
                // A pane that is claimed, attaching or shown stays.
                assert!(
                    !(in_use && gone),
                    "{label}: {op:?} dropped a pane in use ({before:?})"
                );
            }
        }
        let attaching = lock(&control.panes)
            .values()
            .filter(|p| matches!(lock(&p.state).life.life, Life::Pinned | Life::Attaching))
            .count();
        assert!(
            attaching <= 1,
            "{label}: {attaching} attaches in flight after {op:?}"
        );
        if eager {
            replay(&control, &mut requests, &mut paused);
            let life = life_of(&control, current);
            if matches!(life, Some(Life::Attaching | Life::Live)) {
                assert_ne!(
                    paused.get(&PaneId(current)),
                    Some(&true),
                    "{label}: paused after {op:?}"
                );
            }
            // A hidden pane is paused, whatever happened to its attach.
            if life == Some(Life::Hidden) {
                assert_eq!(
                    paused.get(&PaneId(current)),
                    Some(&true),
                    "{label}: a hidden pane is not paused after {op:?}"
                );
            }
        }
    }
    replay(&control, &mut requests, &mut paused);
    // A window that ends shown keeps its output flowing, whatever the order.
    if matches!(
        life_of(&control, current),
        Some(Life::Attaching | Life::Live)
    ) {
        assert_ne!(
            paused.get(&PaneId(current)),
            Some(&true),
            "{label}: ends paused"
        );
    }
    if life_of(&control, current) == Some(Life::Hidden) {
        assert_eq!(
            paused.get(&PaneId(current)),
            Some(&true),
            "{label}: ends hidden and not paused"
        );
    }
    let _ = replaced_events;
}

#[test]
fn every_ordering_of_the_attach_the_reader_and_topology_keeps_a_shown_pane_flowing() {
    let mut frontier: Vec<Vec<Op>> = vec![vec![]];
    let mut checked = 0_usize;
    for _length in 1..=6 {
        let mut next = Vec::new();
        for prefix in &frontier {
            for op in OPS {
                let mut sequence = prefix.clone();
                sequence.push(op);
                run_ops(&sequence, true);
                run_ops(&sequence, false);
                checked += 1;
                next.push(sequence);
            }
        }
        frontier = next;
    }
    assert_eq!(checked, (1..=6).map(|n| 8_usize.pow(n)).sum::<usize>());
}

/// The queue of redraw and output a pane holds for its session, as text.
fn queued_text(control: &Control, pane: u32) -> String {
    let shared = lock(&control.panes).get(&PaneId(pane)).cloned().unwrap();
    let state = lock(&shared.state);
    state
        .queue
        .iter()
        .map(|chunk| String::from_utf8_lossy(chunk).into_owned())
        .collect()
}

/// tmux gives window `window` another pane: its list changes, and it says its
/// layout holds a pane the view does not show.
async fn another_pane(world: &World, window: u32, pane: u32) {
    {
        let mut state = world.tmux.state();
        let line = state
            .windows
            .iter_mut()
            .find(|w| w.starts_with(&format!("@{window} ")))
            .unwrap();
        *line = format!("@{window} %{pane} 1 w{window}");
    }
    world
        .tmux
        .emit(
            format!("%layout-change @{window} b25f,100x30,0,0,{pane} b25f,100x30,0,0,{pane} *\n")
                .as_bytes(),
        )
        .await;
}

fn pane_commands(world: &World, pane: u32) -> Vec<String> {
    world
        .tmux
        .commands()
        .into_iter()
        .filter(|c| c.contains(&format!("%{pane}:")))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_attach_that_queued_continue_before_the_reader_added_the_pane_is_never_paused_after() {
    let lines = many_windows(400);
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    let world = world("3.4", &refs);
    world
        .tmux
        .state()
        .screens
        .insert(910, vec!["screen of 910".to_owned()]);
    let opened = world.open().await.unwrap();
    let control = Arc::clone(&lock(&world.tmuxes.controls)[&opened.control]);
    // The reader has read the pane window 10 had, and tmux has given it %910.
    // At that point the attach for %910 claims it and queues Continue and
    // Capture, on another thread.
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let done_rx = StdMutex::new(done_rx);
    let attach_ran_inside = Arc::new(AtomicBool::new(false));
    // The attach keeps its pin until the test has looked.
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = Arc::new(StdMutex::new(Some(release_rx)));
    {
        let (inner, flag) = (Arc::clone(&control), Arc::clone(&attach_ran_inside));
        *lock(&control.follow_hook) = Some(Arc::new(move |_: &Control, at: WindowId| {
            if at != WindowId(10) {
                return;
            }
            let (control, done_tx) = (Arc::clone(&inner), done_tx.clone());
            let release = lock(&release_rx).take();
            std::thread::spawn(move || {
                let window = TabWindow {
                    window: WindowId(10),
                    pane: PaneId(910),
                    name: "w10".into(),
                };
                let pin = control.track(&window, true).ok().flatten().unwrap();
                let (_, generation) = TmuxSessions::begin(&pin.0).unwrap();
                transition(&mut lock(&pin.0.state), Event::Installed);
                control.queue(PaneId(910), generation, PaneCommand::Continue);
                control.queue(
                    PaneId(910),
                    generation,
                    PaneCommand::Capture {
                        history: HISTORY,
                        window: WindowId(10),
                    },
                );
                let _ = done_tx.send(());
                // Held until the test has looked: the attach is registered.
                if let Some(release) = release {
                    let _ = release.recv_timeout(Duration::from_secs(10));
                }
                drop(pin);
            });
            // The attach is whole inside the reader's step only when nothing
            // holds it back.
            if lock(&done_rx)
                .recv_timeout(Duration::from_millis(300))
                .is_ok()
            {
                flag.store(true, Ordering::SeqCst);
            }
        }));
    }
    another_pane(&world, 10, 910).await;
    until("the new pane is shown by the attach", || {
        life_of(&control, 910).is_some_and(|l| matches!(l, Life::Attaching | Life::Live))
    })
    .await;
    *lock(&control.follow_hook) = None;
    // Its screen was read and its output flows: the reader never paused it
    // after the Continue.
    until("the screen of the new pane", || {
        queued_text(&control, 910).contains("screen of 910")
    })
    .await;
    world.tmux.emit(b"%output %910 later\n").await;
    until("later output", || {
        queued_text(&control, 910).contains("later")
    })
    .await;
    let log = pane_commands(&world, 910);
    let last_continue = log.iter().rposition(|c| c.ends_with("continue'"));
    let last_pause = log.iter().rposition(|c| c.ends_with("pause'"));
    assert!(last_continue.is_some(), "{log:?}");
    assert!(
        last_pause.is_none() || last_pause < last_continue,
        "paused after continue: {log:?}"
    );
    assert!(
        !attach_ran_inside.load(Ordering::SeqCst),
        "the reader's step was whole"
    );
    let _ = release_tx.send(());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_topology_refresh_while_a_pane_is_shown_does_not_attach_it_again() {
    let lines = many_windows(20);
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    let world = world("3.4", &refs);
    let opened = world.open().await.unwrap();
    let sink = Sink::default();
    let session = world
        .tmuxes
        .attach_pane(
            opened.control,
            PaneId(10),
            TerminalSize::default(),
            sink.clone(),
        )
        .await
        .unwrap();
    let windows_before = world
        .topology
        .events()
        .iter()
        .filter(|e| matches!(e, TopologyEvent::Window(_)))
        .count();
    // tmux announces windows again and again while the pane is shown.
    for _ in 0..5 {
        world.tmux.emit(b"%window-add @10\n").await;
    }
    until("the listings", || {
        world
            .tmux
            .commands()
            .iter()
            .filter(|c| c.starts_with("list-windows"))
            .count()
            >= 2
    })
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let windows_after = world
        .topology
        .events()
        .iter()
        .filter(|e| matches!(e, TopologyEvent::Window(_)))
        .count();
    assert_eq!(windows_after, windows_before, "no window announced again");
    // The pane is as it was: shown, not paused again, and its output flows.
    let log = pane_commands(&world, 10);
    let last_continue = log.iter().rposition(|c| c.ends_with("continue'")).unwrap();
    assert!(
        log.iter().rposition(|c| c.ends_with("pause'")) < Some(last_continue),
        "{log:?}"
    );
    world.tmux.emit(b"%output %10 still-flowing\n").await;
    until("output", || sink.text().contains("still-flowing")).await;
    world.sessions.close(session).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pane_another_client_replaced_is_attached_once_for_its_new_id_without_timeout() {
    let lines = many_windows(20);
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    let world = world("3.4", &refs);
    world
        .tmux
        .state()
        .screens
        .insert(910, vec!["screen of 910".to_owned()]);
    let opened = world.open().await.unwrap();
    let old = Sink::default();
    world
        .tmuxes
        .attach_pane(
            opened.control,
            PaneId(10),
            TerminalSize::default(),
            old.clone(),
        )
        .await
        .unwrap();
    another_pane(&world, 10, 910).await;
    // One announcement of window 10 with its new pane, and no more.
    until("the new pane announced", || {
        world.topology.events().iter().any(
            |e| matches!(e, TopologyEvent::Window(w) if w.window == WindowId(10) && w.pane == PaneId(910)),
        )
    })
    .await;
    // The refresh that follows the change changes nothing more.
    world.tmux.emit(b"%window-add @10\n").await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    let announced = world
        .topology
        .events()
        .iter()
        .filter(|e| matches!(e, TopologyEvent::Window(w) if w.window == WindowId(10) && w.pane == PaneId(910)))
        .count();
    assert_eq!(announced, 1);
    // The view shows the new pane id: it opens at once, with its screen.
    let started = std::time::Instant::now();
    let sink = Sink::default();
    let session = world
        .tmuxes
        .attach_pane(
            opened.control,
            PaneId(910),
            TerminalSize::default(),
            sink.clone(),
        )
        .await;
    assert!(session.is_ok(), "{session:?}");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    until("the new pane's screen", || {
        sink.text().contains("screen of 910")
    })
    .await;
    world.tmux.emit(b"%output %910 on-the-new-pane\n").await;
    until("its output", || sink.text().contains("on-the-new-pane")).await;
}

fn dropped_replies(control: &Control) -> Vec<String> {
    lock(&control.dropped).iter().cloned().collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_capture_reply_delayed_across_a_switch_away_and_back_does_not_take_the_new_screen() {
    let world = world("3.4", &["@1 %1 1 a", "@2 %2 1 b"]);
    world
        .tmux
        .state()
        .screens
        .insert(1, vec!["old screen".to_owned()]);
    world
        .tmux
        .state()
        .screens
        .insert(2, vec!["b screen".to_owned()]);
    let opened = world.open().await.unwrap();
    let control = Arc::clone(&lock(&world.tmuxes.controls)[&opened.control]);
    // A's first capture is answered as it was asked, with the old screen, and
    // the reply is held: tmux answers in order, so every reply after waits too.
    world.tmux.state().hold_capture = true;
    let first = world
        .tmuxes
        .attach_pane(
            opened.control,
            PaneId(1),
            TerminalSize::default(),
            Sink::default(),
        )
        .await
        .unwrap();
    until("the capture reached tmux", || {
        world
            .tmux
            .commands()
            .iter()
            .any(|c| c.starts_with("capture-pane") && c.contains("%1"))
    })
    .await;
    // Switch to B and back to A, while that reply is out.
    world.sessions.close(first).unwrap();
    let to_b = world
        .tmuxes
        .attach_pane(
            opened.control,
            PaneId(2),
            TerminalSize::default(),
            Sink::default(),
        )
        .await
        .unwrap();
    world.sessions.close(to_b).unwrap();
    // Output written to A while it was paused is in its screen now.
    world
        .tmux
        .state()
        .screens
        .insert(1, vec!["new screen written while paused".to_owned()]);
    let sink = Sink::default();
    world
        .tmuxes
        .attach_pane(
            opened.control,
            PaneId(1),
            TerminalSize::default(),
            sink.clone(),
        )
        .await
        .unwrap();
    // The late reply comes first, then the new attach's own.
    let release = Arc::clone(&world.tmux.state().release);
    release.notify_one();
    until("the new screen", || {
        sink.text().contains("new screen written while paused")
    })
    .await;
    assert!(!sink.text().contains("old screen"), "{}", sink.text());
    // The old reply, cursor and screen, was dropped, and said so.
    let dropped = dropped_replies(&control);
    assert!(
        dropped.iter().any(|d| d.starts_with("screen for %1")),
        "{dropped:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_capture_reply_of_an_entry_that_was_evicted_and_tracked_again_is_not_the_new_ones() {
    let lines = many_windows(400);
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    let world = world("3.4", &refs);
    world
        .tmux
        .state()
        .screens
        .insert(300, vec!["old screen".to_owned()]);
    // Window 300 is the oldest of the extras: the next results that offer
    // windows drop it once it is hidden.
    let opened = full_with_the_oldest_extra(&world).await;
    let control = Arc::clone(&lock(&world.tmuxes.controls)[&opened.control]);
    let target = target_window();
    // The first attach: its capture is out and its reply is late.
    world.tmux.state().hold_capture = true;
    let first = world
        .tmuxes
        .attach_pane(
            opened.control,
            target.pane,
            TerminalSize::default(),
            Sink::default(),
        )
        .await
        .unwrap();
    until("the capture reached tmux", || {
        world
            .tmux
            .commands()
            .iter()
            .any(|c| c.starts_with("capture-pane") && c.contains("%300"))
    })
    .await;
    let first_generation = {
        let shared = lock(&control.panes).get(&target.pane).cloned().unwrap();
        shared.generation()
    };
    // Switch away. The results of a page that was in flight arrive: they offer
    // other windows, drop the hidden pane, and then offer it again.
    world.sessions.close(first).unwrap();
    for n in (260..400).filter(|n| *n != 300) {
        let _ = control.track_extra(&TabWindow {
            window: WindowId(n),
            pane: PaneId(n),
            name: format!("w{n}"),
        });
    }
    assert!(!lock(&control.panes).contains_key(&target.pane), "dropped");
    assert!(control.track_extra(&target).is_ok());
    // Another attachment, with another identity, though the pane id is the
    // same and the entry is new.
    let second_generation = {
        let shared = lock(&control.panes).get(&target.pane).cloned().unwrap();
        shared.generation()
    };
    assert_ne!(first_generation, second_generation);
    // Switch back before the old reply arrives; output was written meanwhile.
    world
        .tmux
        .state()
        .screens
        .insert(300, vec!["screen written between the captures".to_owned()]);
    let sink = Sink::default();
    world
        .tmuxes
        .attach_pane(
            opened.control,
            target.pane,
            TerminalSize::default(),
            sink.clone(),
        )
        .await
        .unwrap();
    let release = Arc::clone(&world.tmux.state().release);
    release.notify_one();
    until("the current capture", || {
        sink.text().contains("screen written between the captures")
    })
    .await;
    assert!(!sink.text().contains("old screen"), "{}", sink.text());
    assert!(
        dropped_replies(&control)
            .iter()
            .any(|d| d.starts_with("screen for %300")),
        "{:?}",
        dropped_replies(&control)
    );
}

/// The screen of a capture belongs to the attach that asked, so the model's
/// snapshots carry the model's own count of attaches, which is the same however
/// the system numbers them.
fn tag(attach: u64, written: &[String]) -> String {
    format!("[attach{attach}] {}", written.join(" "))
}

#[derive(Clone, Copy, Debug)]
enum Move {
    AttachA,
    SwitchToB,
    SwitchBack,
    ReplyNext,
    ReplyAll,
    Output,
    /// A page's results evict the hidden pane and track it again.
    EvictRetrack,
}

const MOVES: [Move; 7] = [
    Move::AttachA,
    Move::SwitchToB,
    Move::SwitchBack,
    Move::ReplyNext,
    Move::ReplyAll,
    Move::Output,
    Move::EvictRetrack,
];

/// A pane that is attached, switched away from and back to while its capture
/// replies come late and in tmux's order. The rule: the screen installed is
/// the current generation's, and nothing written is missing from what shows.
#[expect(
    clippy::too_many_lines,
    reason = "one table of moves and the rule after them"
)]
fn run_replies(ops: &[Move]) {
    let (control, _requests) = Control::for_test();
    let a = PaneId(1);
    control.add(
        &TabWindow {
            window: WindowId(1),
            pane: a,
            name: "a".into(),
        },
        false,
    );
    // The entry of the pane as it is now: it is made again after an eviction.
    let current_pane = || lock(&control.panes).get(&a).cloned().unwrap();
    let mut written: Vec<String> = Vec::new();
    // Captures asked and not answered, in the order tmux answers them.
    let mut pending: VecDeque<(u64, String)> = VecDeque::new();
    let label = format!("{ops:?}");
    // The attaches made so far, counted by the model and not by the system.
    let attaches = std::cell::Cell::new(0_u64);
    let attach = |pending: &mut VecDeque<(u64, String)>, written: &[String]| {
        if lock(&current_pane().state).life.life != Life::Hidden {
            return;
        }
        let pin = control
            .track(
                &TabWindow {
                    window: WindowId(1),
                    pane: a,
                    name: "a".into(),
                },
                true,
            )
            .ok()
            .flatten()
            .unwrap();
        let (_, generation) = TmuxSessions::begin(&pin.0).unwrap();
        transition(&mut lock(&pin.0.state), Event::Installed);
        // tmux executes the capture as it receives it.
        attaches.set(attaches.get() + 1);
        pending.push_back((generation, tag(attaches.get(), written)));
    };
    let reply = |pending: &mut VecDeque<(u64, String)>| {
        if let Some((generation, screen)) = pending.pop_front() {
            control.apply_cursor(a, generation, &[]);
            control.apply_screen(a, generation, true, &[screen]);
        }
    };
    for op in ops {
        match op {
            Move::AttachA | Move::SwitchBack => attach(&mut pending, &written),
            Move::SwitchToB => {
                let shared = current_pane();
                if matches!(lock(&shared.state).life.life, Life::Attaching | Life::Live) {
                    PaneTerminator {
                        id: a,
                        pane: shared,
                        control: Arc::downgrade(&control),
                    }
                    .terminate();
                }
            }
            Move::EvictRetrack => {
                // Page results drop the hidden pane and then offer it again: its
                // entry starts over, as a new one.
                if control.try_evict(WindowId(1)) {
                    control.add(
                        &TabWindow {
                            window: WindowId(1),
                            pane: a,
                            name: "a".into(),
                        },
                        false,
                    );
                }
            }
            Move::ReplyNext => reply(&mut pending),
            Move::ReplyAll => {
                while !pending.is_empty() {
                    reply(&mut pending);
                }
            }
            Move::Output => {
                // The stream is ordered: what tmux sent before this output,
                // replies included, was delivered before it.
                while !pending.is_empty() {
                    reply(&mut pending);
                }
                let token = format!("out{}", written.len());
                written.push(token.clone());
                let shared = current_pane();
                let mut state = lock(&shared.state);
                if state.phase == Phase::Live && state.ended.is_none() && !state.behind {
                    state.queue.push_back(token.into_bytes());
                }
            }
        }
    }
    while !pending.is_empty() {
        reply(&mut pending);
    }
    let shared = current_pane();
    let state = lock(&shared.state);
    if matches!(state.life.life, Life::Attaching | Life::Live) {
        let visible: String = state
            .queue
            .iter()
            .map(|chunk| String::from_utf8_lossy(chunk).into_owned())
            .collect::<Vec<_>>()
            .join(" ");
        // The screen is installed, and is the current generation's alone.
        assert!(state.phase == Phase::Live, "{label}: no screen installed");
        let current = format!("[attach{}]", attaches.get());
        let current = current.as_str();
        assert!(
            visible.contains(current),
            "{label}: screen of the current generation missing in {visible:?}"
        );
        let screens = visible.matches("[attach").count();
        assert_eq!(screens, 1, "{label}: {screens} screens in {visible:?}");
        // Nothing written is lost: it is in the screen or came after it.
        for token in &written {
            assert!(
                visible.contains(token.as_str()),
                "{label}: {token} lost from {visible:?}"
            );
        }
    }
}

#[test]
fn every_ordering_of_late_capture_replies_installs_only_the_current_screen_and_loses_no_output() {
    let mut frontier: Vec<Vec<Move>> = vec![vec![]];
    let mut checked = 0_usize;
    for _length in 1..=6 {
        let mut next = Vec::new();
        for prefix in &frontier {
            for op in MOVES {
                let mut sequence = prefix.clone();
                sequence.push(op);
                run_replies(&sequence);
                checked += 1;
                next.push(sequence);
            }
        }
        frontier = next;
    }
    assert_eq!(checked, (1..=6).map(|n| 7_usize.pow(n)).sum::<usize>());
}

fn table_full_world() -> World {
    world_of(
        "3.4",
        &["@1 %1 1 a", "@2 %2 1 b", "@3 %3 1 c"],
        SessionConfig {
            max_sessions: 1,
            ..SessionConfig::default()
        },
    )
}

fn pauses_of(world: &World, pane: u32) -> usize {
    pane_commands(world, pane)
        .iter()
        .filter(|c| c.ends_with("pause'"))
        .count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pane_whose_attach_found_the_session_table_full_stays_paused() {
    let world = table_full_world();
    let opened = world.open().await.unwrap();
    let control = Arc::clone(&lock(&world.tmuxes.controls)[&opened.control]);
    // Another pane keeps the client open and holds the only session.
    let shown = world
        .tmuxes
        .attach_pane(
            opened.control,
            PaneId(1),
            TerminalSize::default(),
            Sink::default(),
        )
        .await
        .unwrap();
    until("pane 2 was paused when it was tracked", || {
        pauses_of(&world, 2) >= 1
    })
    .await;
    let before = pauses_of(&world, 2);
    let failed = world
        .tmuxes
        .attach_pane(
            opened.control,
            PaneId(2),
            TerminalSize::default(),
            Sink::default(),
        )
        .await;
    assert!(failed.is_err(), "{failed:?}");
    // It is hidden again, and a pause for the generation it ends in was
    // written after the failure.
    assert_eq!(life_of(&control, 2), Some(Life::Hidden));
    until("a pause after the failure", || {
        pauses_of(&world, 2) > before
    })
    .await;
    let log = pane_commands(&world, 2);
    assert!(!log.last().unwrap().ends_with("continue'"), "{log:?}");
    world.sessions.close(shown).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pane_whose_attach_failed_or_was_cancelled_stays_paused() {
    let world = Arc::new(table_full_world());
    let opened = world.open().await.unwrap();
    let control = Arc::clone(&lock(&world.tmuxes.controls)[&opened.control]);
    // An attach error: the pane ended before it could be shown.
    until("pane 3 tracked and paused", || pauses_of(&world, 3) >= 1).await;
    let before = pauses_of(&world, 3);
    lock(&control.panes)
        .get(&PaneId(3))
        .unwrap()
        .end(TerminalEvent::Exited { code: None });
    let failed = world
        .tmuxes
        .attach_pane(
            opened.control,
            PaneId(3),
            TerminalSize::default(),
            Sink::default(),
        )
        .await;
    assert!(failed.is_err(), "{failed:?}");
    assert_eq!(life_of(&control, 3), Some(Life::Hidden));
    until("a pause after the error", || pauses_of(&world, 3) > before).await;
    // A cancellation, at each point the attach can be stopped at.
    for step in [HandoffStep::Pinned, HandoffStep::Capturing] {
        let before = pauses_of(&world, 2);
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let reached = Arc::new(AtomicUsize::new(0));
        {
            let (gate, reached) = (Arc::clone(&gate), Arc::clone(&reached));
            install_hook(&world, move |at| {
                let (gate, reached) = (Arc::clone(&gate), Arc::clone(&reached));
                Box::pin(async move {
                    if at == step {
                        reached.fetch_add(1, Ordering::SeqCst);
                        gate.acquire().await.unwrap().forget();
                    }
                })
            });
        }
        let task = {
            let world = Arc::clone(&world);
            let control_id = opened.control;
            tokio::spawn(async move {
                world
                    .tmuxes
                    .attach_pane(
                        control_id,
                        PaneId(2),
                        TerminalSize::default(),
                        Sink::default(),
                    )
                    .await
            })
        };
        until(&format!("{step:?} reached"), || {
            reached.load(Ordering::SeqCst) == 1
        })
        .await;
        task.abort();
        let _ = task.await;
        assert_eq!(life_of(&control, 2), Some(Life::Hidden), "{step:?}");
        until(&format!("a pause after a cancel at {step:?}"), || {
            pauses_of(&world, 2) > before
        })
        .await;
        // It can be attached afterwards: nothing was left half done.
        *lock(&world.tmuxes.handoff_hook) = None;
        let session = world
            .tmuxes
            .attach_pane(
                opened.control,
                PaneId(2),
                TerminalSize::default(),
                Sink::default(),
            )
            .await
            .unwrap_or_else(|e| panic!("{step:?}: {e:?}"));
        // Closed and waited for, so its slot of the one the table has is back:
        // the next attach would otherwise find the table full, and return
        // before the point it is stopped at.
        world.sessions.close_and_wait(session).await.unwrap();
        until("hidden again", || {
            life_of(&control, 2) == Some(Life::Hidden)
        })
        .await;
    }
}

#[tokio::test]
async fn a_window_tracked_again_with_a_new_pane_drops_the_retired_one() {
    let lines = many_windows(400);
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    let world = world("3.4", &refs);
    let opened = full_with_the_oldest_extra(&world).await;
    let control = Arc::clone(&lock(&world.tmuxes.controls)[&opened.control]);
    drop(control.track(&target_window(), true).ok().flatten());
    assert!(lock(&control.panes).contains_key(&PaneId(300)));
    // Another client replaced the pane and kept the window.
    let replaced = TabWindow {
        window: WindowId(300),
        pane: PaneId(900),
        name: "w300".into(),
    };
    let pin = control.track(&replaced, true).ok().flatten();
    assert!(pin.is_some());
    assert!(
        !lock(&control.panes).contains_key(&PaneId(300)),
        "retired pane kept"
    );
    assert_eq!(
        lock(&control.windows).get(&WindowId(300)),
        Some(&PaneId(900))
    );
}

fn target_window() -> TabWindow {
    TabWindow {
        window: WindowId(300),
        pane: PaneId(300),
        name: "w300".to_owned(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_check_and_the_pin_of_a_tracked_window_are_one_step_against_eviction() {
    let lines = many_windows(400);
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    let world = world("3.4", &refs);
    let opened = full_with_the_oldest_extra(&world).await;
    let control = Arc::clone(&lock(&world.tmuxes.controls)[&opened.control]);
    // Window 300 is tracked, as a window a list offered is.
    drop(control.track(&target_window(), true).ok().flatten());
    assert!(lock(&control.windows).contains_key(&WindowId(300)));
    // Between the check that window 300 is tracked and the pin of its pane,
    // another task reads pages that drop every extra that may be dropped.
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let done_rx = StdMutex::new(done_rx);
    let evicted_meanwhile = Arc::new(AtomicBool::new(false));
    let hook_ran = Arc::new(AtomicBool::new(false));
    {
        let (inner, flag) = (Arc::clone(&control), Arc::clone(&evicted_meanwhile));
        let ran = Arc::clone(&hook_ran);
        *lock(&control.track_hook) = Some(Arc::new(move |_: &Control| {
            ran.store(true, Ordering::SeqCst);
            let control = Arc::clone(&inner);
            let (control, done_tx) = (Arc::clone(&control), done_tx.clone());
            std::thread::spawn(move || {
                for n in (260..400).filter(|n| *n != 300) {
                    let _ = control.track_extra(&TabWindow {
                        window: WindowId(n),
                        pane: PaneId(n),
                        name: format!("w{n}"),
                    });
                }
                let _ = done_tx.send(());
            });
            // The eviction ran inside the check and the pin only when the
            // lock does not hold it back.
            if lock(&done_rx)
                .recv_timeout(Duration::from_millis(300))
                .is_ok()
            {
                flag.store(true, Ordering::SeqCst);
            }
        }));
    }
    let pinned = control.track(&target_window(), true);
    assert!(hook_ran.load(Ordering::SeqCst), "the check ran");
    let pin = pinned.ok().flatten();
    assert!(
        pin.is_some(),
        "a tracked live window is pinned (evicted in between: {})",
        evicted_meanwhile.load(Ordering::SeqCst)
    );
    // The eviction finished after the pin, and left the pinned pane alone.
    *lock(&control.track_hook) = None;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(lock(&control.panes).contains_key(&PaneId(300)));
    drop(pin);
}

#[tokio::test]
async fn a_tracked_window_whose_pane_left_the_map_is_tracked_again_in_the_same_step() {
    let lines = many_windows(400);
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    let world = world("3.4", &refs);
    let opened = full_with_the_oldest_extra(&world).await;
    let control = Arc::clone(&lock(&world.tmuxes.controls)[&opened.control]);
    // The window is tracked, and then another task drops the pane and leaves
    // the window's entry: the check passes and the pin finds nothing.
    drop(control.track(&target_window(), true).ok().flatten());
    lock(&control.panes).remove(&PaneId(300));
    assert!(lock(&control.windows).contains_key(&WindowId(300)));
    let pin = control.track(&target_window(), true).ok().flatten();
    assert!(pin.is_some());
    assert!(lock(&control.panes).contains_key(&PaneId(300)));
    // The window is in the extras once, not once per look-up.
    drop(pin);
    let again = control.track(&target_window(), true).ok().flatten();
    assert!(again.is_some());
    let count = lock(&control.extras)
        .iter()
        .filter(|w| **w == WindowId(300))
        .count();
    assert_eq!(count, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn older_results_chosen_while_pages_load_concurrently_each_draw_and_follow() {
    let lines = many_windows(400);
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    let world = Arc::new(world("3.4", &refs));
    for n in [257, 300, 399] {
        world
            .tmux
            .state()
            .screens
            .insert(n, vec![format!("screen of {n}")]);
    }
    let opened = world.open().await.unwrap();
    // A pane stays shown throughout, as a tab does: with none shown the client
    // detaches itself after its grace, which a slow machine can reach between
    // two choices.
    let keep = world
        .tmuxes
        .attach_pane(
            opened.control,
            PaneId(1),
            TerminalSize::default(),
            Sink::default(),
        )
        .await
        .unwrap();
    // Pages are read without pause, over every window.
    let pager = {
        let world = Arc::clone(&world);
        tokio::spawn(async move {
            loop {
                for offset in (0..400).step_by(50) {
                    if world
                        .tmuxes
                        .windows_page(opened.control, "", offset, 50)
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            }
        })
    };
    for round in 0..50 {
        for n in [257_u32, 300, 399, 257] {
            let sink = Sink::default();
            let shown = world
                .tmuxes
                .resolve_window(opened.control, WindowId(n))
                .await
                .unwrap();
            let session = world
                .tmuxes
                .attach_pane(
                    opened.control,
                    shown.pane,
                    TerminalSize::default(),
                    sink.clone(),
                )
                .await
                .unwrap_or_else(|e| panic!("round {round} window {n}: {e:?}"));
            patiently(&format!("window {n} drawn in round {round}"), || {
                sink.text().contains(&format!("screen of {n}"))
            })
            .await;
            let token = format!("later-{round}-{n}");
            world
                .tmux
                .emit(format!("%output %{n} {token}\n").as_bytes())
                .await;
            patiently("its output", || sink.text().contains(&token)).await;
            world.sessions.close(session).unwrap();
        }
    }
    pager.abort();
    world.sessions.close(keep).unwrap();
    let controls = lock(&world.tmuxes.controls);
    let control = &controls[&opened.control];
    assert!(lock(&control.panes).len() <= MAX_WINDOWS + EXTRA_TRACKED);
}

#[tokio::test]
async fn what_a_client_tracks_stays_bounded_however_many_windows_are_paged() {
    let lines = many_windows(1000);
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    let world = world("3.4", &refs);
    let opened = world.open().await.unwrap();
    let bound = MAX_WINDOWS + EXTRA_TRACKED;
    // Page through every window, ten times over.
    for _ in 0..10 {
        let mut offset = 0;
        while offset < 1000 {
            let page = world
                .tmuxes
                .windows_page(opened.control, "", offset, MAX_PAGE)
                .await
                .unwrap();
            offset += MAX_PAGE;
            let controls = lock(&world.tmuxes.controls);
            let control = &controls[&opened.control];
            assert!(lock(&control.windows).len() <= bound);
            assert!(lock(&control.panes).len() <= bound);
            assert!(lock(&control.extras).len() <= EXTRA_TRACKED);
            // Each window of the page just offered can be shown.
            assert!(
                page.items
                    .iter()
                    .all(|w| lock(&control.windows).contains_key(&w.window))
            );
        }
    }
}

#[tokio::test]
async fn windows_added_closed_renamed_and_replaced_reach_the_view() {
    let world = world("3.4", &["@1 %1 1 shell"]);
    let opened = world.open().await.unwrap();
    let sink = Sink::default();
    world
        .tmuxes
        .attach_pane(
            opened.control,
            PaneId(1),
            TerminalSize::default(),
            sink.clone(),
        )
        .await
        .unwrap();
    world.tmuxes.new_window(opened.control).unwrap();
    until("the new window", || {
        world
            .topology
            .events()
            .contains(&TopologyEvent::Window(TabWindow {
                window: WindowId(10),
                pane: PaneId(10),
                name: "new".into(),
            }))
    })
    .await;
    world.tmux.emit(b"%window-renamed @10 logs\n").await;
    // Pane %1 went from window @1's layout; the window shows %3 now.
    world.tmux.state().windows[0] = "@1 %3 1 shell".into();
    world
        .tmux
        .emit(b"%layout-change @1 b25f,100x30,0,0,3 b25f,100x30,0,0,3 *\n")
        .await;
    until("the replaced pane", || {
        world
            .topology
            .events()
            .contains(&TopologyEvent::Window(TabWindow {
                window: WindowId(1),
                pane: PaneId(3),
                name: "shell".into(),
            }))
    })
    .await;
    until("the old pane's end", || !lock(&sink.exits).is_empty()).await;
    world.tmux.emit(b"%window-close @10\n").await;
    until("the close", || {
        world.topology.events().contains(&TopologyEvent::Closed {
            window: WindowId(10),
        })
    })
    .await;
    assert!(world.topology.events().contains(&TopologyEvent::Renamed {
        window: WindowId(10),
        name: "logs".into()
    }));
}

#[tokio::test]
async fn a_pane_the_view_falls_behind_on_skips_to_its_screen_and_holds_no_other_up() {
    let world = world("3.4", &["@1 %1 1 flood", "@2 %2 1 quiet"]);
    let opened = world.open().await.unwrap();
    let flood = Sink::default();
    let quiet = Sink::default();
    let id = world
        .tmuxes
        .attach_pane(
            opened.control,
            PaneId(1),
            TerminalSize::default(),
            flood.clone(),
        )
        .await
        .unwrap();
    world
        .tmuxes
        .attach_pane(
            opened.control,
            PaneId(2),
            TerminalSize::default(),
            quiet.clone(),
        )
        .await
        .unwrap();
    // Not acknowledged yet: the flooded session stops taking output, and
    // the pane's queue stops at its cap.
    let line = format!("%output %1 {}\n", "x".repeat(16 * 1024));
    for _ in 0..400 {
        world.tmux.emit(line.as_bytes()).await;
    }
    world.tmux.emit(b"%output %2 still here\n").await;
    until("the other pane", || quiet.text().contains("still here")).await;
    // Paused, never turned off: `off` crashed tmux 3.4.
    until("the pause", || {
        world
            .tmux
            .commands()
            .contains(&"refresh-client -A '%1:pause'".to_owned())
    })
    .await;
    assert!(!world.tmux.commands().iter().any(|c| c.contains(":off")));
    // The view catches up: the pane's screen is read again, no history.
    world.tmux.state().screens.insert(1, vec!["$ after".into()]);
    for _ in 0..200 {
        world.sessions.acknowledge(id, 1 << 20).unwrap();
        if world
            .tmux
            .commands()
            .iter()
            .any(|c| c.contains("capture-pane -p -e -t %1 -S -0"))
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    for _ in 0..400 {
        if flood.text().ends_with("$ after\x1b[0m\x1b[2;4H") {
            assert!(
                world
                    .tmux
                    .commands()
                    .iter()
                    .filter(|c| *c == "refresh-client -A '%1:continue'")
                    .count()
                    >= 2,
                "continued when shown, and again once caught up"
            );
            return;
        }
        world.sessions.acknowledge(id, 1 << 20).unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let text = flood.text();
    panic!(
        "never: the screen again; tail {:?}",
        &text[text.len().saturating_sub(80)..]
    );
}

#[tokio::test]
async fn a_window_announced_before_the_start_lists_them_opens_once() {
    let world = world("3.4", &["@1 %1 1 shell"]);
    world.tmux.state().early_window = true;
    let opened = world.open().await.unwrap();
    assert_eq!(opened.windows.len(), 1);
    // The announcement's own listing comes and goes without an event.
    until("its listing", || {
        world
            .tmux
            .commands()
            .iter()
            .filter(|c| c.starts_with("list-windows"))
            .count()
            >= 2
    })
    .await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(
        !world
            .topology
            .events()
            .iter()
            .any(|e| matches!(e, TopologyEvent::Window(_)))
    );
}

#[tokio::test]
async fn a_pane_still_shown_is_attached_once_its_session_closes() {
    // A tab that switches from window A to B and back swaps panes one at a
    // time: the old A closes once B is up, and A's new attach is already here.
    let world = Arc::new(world("3.4", &["@1 %1 1 a", "@2 %2 1 b"]));
    let opened = world.open().await.unwrap();
    let first = world
        .tmuxes
        .attach_pane(
            opened.control,
            PaneId(1),
            TerminalSize::default(),
            Sink::default(),
        )
        .await
        .unwrap();
    let again = {
        let world = Arc::clone(&world);
        tokio::spawn(async move {
            world
                .tmuxes
                .attach_pane(
                    opened.control,
                    PaneId(1),
                    TerminalSize::default(),
                    Sink::default(),
                )
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(!again.is_finished(), "it waits for the old session");
    world.sessions.close(first).unwrap();
    let second = again.await.unwrap();
    assert!(second.is_ok(), "{second:?}");
    // A pane that is never released is refused when the wait ends, holding
    // no session slot meanwhile.
    let held = world
        .tmuxes
        .attach_pane(
            opened.control,
            PaneId(1),
            TerminalSize::default(),
            Sink::default(),
        )
        .await;
    assert!(matches!(held, Err(TmuxError::NoSuchPane)), "{held:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pane_shown_again_right_after_it_closed_gets_its_redraw() {
    let world = world("3.4", &["@1 %1 1 a"]);
    world
        .tmux
        .state()
        .screens
        .insert(1, vec!["the screen".to_owned()]);
    let opened = world.open().await.unwrap();
    let mut session = world
        .tmuxes
        .attach_pane(
            opened.control,
            PaneId(1),
            TerminalSize::default(),
            Sink::default(),
        )
        .await
        .unwrap();
    for round in 0..300 {
        world.sessions.close(session).unwrap();
        // At once: the old forwarding task may not have looked yet.
        let sink = Sink::default();
        session = world
            .tmuxes
            .attach_pane(
                opened.control,
                PaneId(1),
                TerminalSize::default(),
                sink.clone(),
            )
            .await
            .unwrap();
        until(&format!("the redraw of round {round}"), || {
            sink.text().contains("the screen")
        })
        .await;
    }
}

#[tokio::test]
async fn closing_one_of_two_tabs_pauses_its_pane_and_keeps_the_client() {
    let world = world("3.4", &["@1 %1 1 a", "@2 %2 1 b"]);
    let opened = world.open().await.unwrap();
    let one = world
        .tmuxes
        .attach_pane(
            opened.control,
            PaneId(1),
            TerminalSize::default(),
            Sink::default(),
        )
        .await
        .unwrap();
    world
        .tmuxes
        .attach_pane(
            opened.control,
            PaneId(2),
            TerminalSize::default(),
            Sink::default(),
        )
        .await
        .unwrap();
    let pauses = || {
        world
            .tmux
            .commands()
            .iter()
            .filter(|c| *c == "refresh-client -A '%1:pause'")
            .count()
    };
    let before = pauses();
    world.sessions.close(one).unwrap();
    until("the pause", || pauses() > before).await;
    assert!(!world.tmux.commands().contains(&"detach-client".to_owned()));
}

#[tokio::test]
async fn the_login_shell_s_greeting_before_tmux_is_skipped() {
    let world = world("3.4", &["@1 %1 1 shell"]);
    world.tmux.state().greeting = b"Welcome to db".to_vec();
    let opened = world.open().await.unwrap();
    assert_eq!(opened.windows.len(), 1);
}

#[test]
fn the_key_path_keeps_the_pause_and_resume_bounds_of_adr_0024() {
    assert_eq!(HIGH, 1 << 20, "a pane's queue pauses at 1 MiB");
    assert_eq!(LOW, 256 << 10, "and resumes below 256 KiB");
    assert_eq!(MAX_PENDING, 65_536, "unanswered commands end the client");
}

#[tokio::test]
async fn a_host_without_tmux_is_refused_so_it_joins_the_plain_way() {
    let world = world("3.4", &["@1 %1 1 shell"]);
    world.tmux.state().absent = true;
    assert!(matches!(world.open().await, Err(TmuxError::NotStarted)));
}

#[tokio::test]
async fn an_attach_the_session_table_refuses_leaves_the_pane_to_show_later() {
    let tmux = FakeTmux::new("3.4", &["@1 %1 1 a", "@2 %2 1 b"]);
    let sessions = Arc::new(SessionManager::new(SessionConfig {
        max_sessions: 1,
        ..SessionConfig::default()
    }));
    let world = World {
        tmuxes: TmuxSessions::new(Arc::clone(&sessions)),
        tmux,
        sessions,
        topology: Topology::default(),
    };
    let opened = world.open().await.unwrap();
    let first = world
        .tmuxes
        .attach_pane(
            opened.control,
            PaneId(1),
            TerminalSize::default(),
            Sink::default(),
        )
        .await
        .unwrap();
    assert!(matches!(
        world
            .tmuxes
            .attach_pane(
                opened.control,
                PaneId(2),
                TerminalSize::default(),
                Sink::default()
            )
            .await,
        Err(TmuxError::Session(_))
    ));
    world.sessions.close(first).unwrap();
    // No pane is left half shown: with no tab open, the client detaches.
    until("the detach", || {
        world.tmux.commands().contains(&"detach-client".to_owned())
    })
    .await;
}

fn detaches(world: &World) -> usize {
    world
        .tmux
        .commands()
        .iter()
        .filter(|c| *c == "detach-client")
        .count()
}

#[tokio::test]
async fn closing_the_shown_window_keeps_the_client_for_a_replacement() {
    let world = world("3.4", &["@1 %1 1 shown", "@2 %2 1 hidden"]);
    let opened = world.open().await.unwrap();
    world
        .tmuxes
        .attach_pane(
            opened.control,
            PaneId(1),
            TerminalSize::default(),
            Sink::default(),
        )
        .await
        .unwrap();
    // The window on screen closes on the host while another one remains.
    world.tmux.emit(b"%window-close @1\n").await;
    until("the close", || {
        world.topology.events().contains(&TopologyEvent::Closed {
            window: WindowId(1),
        })
    })
    .await;
    assert_eq!(detaches(&world), 0, "the client stays for the replacement");
    // The tab shows the other window in time: the client goes on.
    world
        .tmuxes
        .attach_pane(
            opened.control,
            PaneId(2),
            TerminalSize::default(),
            Sink::default(),
        )
        .await
        .unwrap();
    tokio::time::sleep(UNSEEN_GRACE + Duration::from_millis(250)).await;
    assert_eq!(detaches(&world), 0, "a shown pane keeps the client");
}

#[tokio::test]
async fn a_client_nobody_replaces_detaches_after_the_grace_and_not_before() {
    let world = world("3.4", &["@1 %1 1 shown", "@2 %2 1 hidden"]);
    let opened = world.open().await.unwrap();
    world
        .tmuxes
        .attach_pane(
            opened.control,
            PaneId(1),
            TerminalSize::default(),
            Sink::default(),
        )
        .await
        .unwrap();
    world.tmux.emit(b"%window-close @1\n").await;
    tokio::time::sleep(UNSEEN_GRACE / 4).await;
    assert_eq!(detaches(&world), 0);
    until("the detach after the grace", || detaches(&world) == 1).await;
}

#[tokio::test]
async fn the_client_detaches_at_once_when_no_window_is_left() {
    let world = world("3.4", &["@1 %1 1 only"]);
    let opened = world.open().await.unwrap();
    world
        .tmuxes
        .attach_pane(
            opened.control,
            PaneId(1),
            TerminalSize::default(),
            Sink::default(),
        )
        .await
        .unwrap();
    world.tmux.emit(b"%window-close @1\n").await;
    until("the detach", || detaches(&world) == 1).await;
}

#[tokio::test]
async fn closing_the_shown_pane_session_keeps_the_client_for_the_next_one() {
    // A switch that closes the old pane before the new one is attached.
    let world = world("3.4", &["@1 %1 1 one", "@2 %2 1 two"]);
    let opened = world.open().await.unwrap();
    let first = world
        .tmuxes
        .attach_pane(
            opened.control,
            PaneId(1),
            TerminalSize::default(),
            Sink::default(),
        )
        .await
        .unwrap();
    world.sessions.close(first).unwrap();
    tokio::time::sleep(UNSEEN_GRACE / 4).await;
    assert_eq!(detaches(&world), 0);
    world
        .tmuxes
        .attach_pane(
            opened.control,
            PaneId(2),
            TerminalSize::default(),
            Sink::default(),
        )
        .await
        .unwrap();
    tokio::time::sleep(UNSEEN_GRACE + Duration::from_millis(250)).await;
    assert_eq!(detaches(&world), 0);
}

#[tokio::test]
async fn closing_the_last_shown_tab_detaches_and_the_end_reaches_all() {
    let world = world("3.4", &["@1 %1 1 shell"]);
    let opened = world.open().await.unwrap();
    let sink = Sink::default();
    let id = world
        .tmuxes
        .attach_pane(
            opened.control,
            PaneId(1),
            TerminalSize::default(),
            sink.clone(),
        )
        .await
        .unwrap();
    world.sessions.close(id).unwrap();
    until("the detach", || {
        world.tmux.commands().contains(&"detach-client".to_owned())
    })
    .await;
    until("the end", || {
        world.topology.events().contains(&TopologyEvent::Ended {
            reason: None,
            lost: false,
        })
    })
    .await;
    assert!(matches!(
        world.tmuxes.new_window(opened.control),
        Err(TmuxError::Ended)
    ));
}

#[tokio::test]
async fn a_lost_link_ends_every_pane_as_lost() {
    let world = world("3.4", &["@1 %1 1 shell"]);
    let opened = world.open().await.unwrap();
    let sink = Sink::default();
    world
        .tmuxes
        .attach_pane(
            opened.control,
            PaneId(1),
            TerminalSize::default(),
            sink.clone(),
        )
        .await
        .unwrap();
    let to_app = world.tmux.state().to_app.clone().unwrap();
    to_app.send(TerminalEvent::Lost).await.unwrap();
    until("the end", || {
        world.topology.events().contains(&TopologyEvent::Ended {
            reason: None,
            lost: true,
        })
    })
    .await;
}

/// A real tmux in a temporary directory of its own, never the user's server:
/// `cargo test -p tauminus-app -- --ignored real_tmux`. The connection runs
/// the exact command strings the app sends, through `sh -c`, with
/// `TMUX_TMPDIR` set, so what runs is what a host would run.
#[cfg(unix)]
mod real {
    use std::process::Stdio;

    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::process::{Child, Command};

    use super::*;
    use crate::host_access::SshHosts;
    use crate::host_links::TmuxSessionIdentity;
    use crate::ports::ControlChannel;
    use crate::{AttachRequest, Attached, AttachedHow, LiveKey, LoginSource};
    use tauminus_domain::{HostId, HostRef, RuntimeId, RuntimeInstance, SessionKey};

    struct Local {
        tmp: std::path::PathBuf,
    }

    struct Kill(StdMutex<Option<Child>>);

    impl Terminator for Kill {
        fn terminate(&self) {
            if let Some(child) = lock(&self.0).as_mut() {
                let _ = child.start_kill();
            }
        }
    }

    impl Local {
        /// Runs `command` as the host's shell would, with no PTY.
        fn spawn(&self, command: &str) -> TerminalStream {
            let mut child = Command::new("sh")
                .args(["-c", command])
                .env_remove("TMUX")
                .env("TMUX_TMPDIR", &self.tmp)
                .env("SHELL", "/bin/sh")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let mut stdin = child.stdin.take().unwrap();
            let mut stdout = child.stdout.take().unwrap();
            let (to_app, events) = mpsc::channel(64);
            let (input, mut inputs) = mpsc::channel::<TerminalInput>(64);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 16 * 1024];
                loop {
                    match stdout.read(&mut buf).await {
                        Ok(0) | Err(_) => {
                            let _ = to_app.send(TerminalEvent::Exited { code: None }).await;
                            return;
                        }
                        Ok(n) => {
                            if to_app
                                .send(TerminalEvent::Output(buf[..n].to_vec()))
                                .await
                                .is_err()
                            {
                                return;
                            }
                        }
                    }
                }
            });
            tokio::spawn(async move {
                while let Some(input) = inputs.recv().await {
                    let Some((input, _delivery)) = input.at_writer() else {
                        continue;
                    };
                    let bytes = match input {
                        TerminalInput::Data(bytes) => bytes,
                        TerminalInput::SecretBytes(bytes) => bytes.to_vec(),
                        TerminalInput::Secret(secret) | TerminalInput::ControlLine(secret) => {
                            secret.as_bytes().to_vec()
                        }
                        _ => continue,
                    };
                    if stdin.write_all(&bytes).await.is_err() {
                        return;
                    }
                }
            });
            TerminalStream {
                input,
                events,
                terminator: Box::new(Kill(StdMutex::new(Some(child)))),
            }
        }
    }

    struct Exec {
        tmp: std::path::PathBuf,
        command: StdMutex<Option<String>>,
    }

    impl ControlChannel for Exec {
        fn exec(&self, command: String) -> BoxFuture<'_, Result<(), ConnectError>> {
            *lock(&self.command) = Some(command);
            Box::pin(async { Ok(()) })
        }

        fn stream(self: Box<Self>) -> TerminalStream {
            let command = lock(&self.command).take().unwrap_or_default();
            let (to_app, events) = mpsc::channel(64);
            let (input, _unused) = mpsc::channel(1);
            let tmp = self.tmp.clone();
            tokio::spawn(async move {
                let output = Command::new("sh")
                    .args(["-c", &command])
                    .env_remove("TMUX")
                    .env("TMUX_TMPDIR", &tmp)
                    .stdin(Stdio::null())
                    .stderr(Stdio::null())
                    .output()
                    .await
                    .unwrap();
                let _ = to_app.send(TerminalEvent::Output(output.stdout)).await;
                let _ = to_app
                    .send(TerminalEvent::Exited {
                        code: output.status.code().and_then(|c| u32::try_from(c).ok()),
                    })
                    .await;
            });
            TerminalStream {
                input,
                events,
                terminator: Box::new(Ends(FakeTmux::default())),
            }
        }

        fn close(self: Box<Self>) -> BoxFuture<'static, ()> {
            Box::pin(async {})
        }
    }

    impl SshConnection for Local {
        fn open_shell<'a>(
            &'a self,
            _size: TerminalSize,
            _options: &'a tauminus_domain::SessionOptions,
        ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>> {
            Box::pin(async { Err(ConnectError::Cancelled) })
        }

        fn open_control<'a>(
            &'a self,
            command: &'a str,
        ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>> {
            Box::pin(async move { Ok(self.spawn(command)) })
        }

        fn open_session(&self) -> BoxFuture<'_, Result<Box<dyn ControlChannel>, ConnectError>> {
            Box::pin(async {
                Ok(Box::new(Exec {
                    tmp: self.tmp.clone(),
                    command: StdMutex::new(None),
                }) as Box<dyn ControlChannel>)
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

    struct LocalConnector(std::path::PathBuf);

    impl SshConnector for LocalConnector {
        fn connection<'a>(
            &'a self,
            _target: &'a SshTarget,
            _prompter: Arc<dyn Prompter>,
            _credentials: Arc<Credentials>,
            _forward_agent: bool,
        ) -> BoxFuture<'a, Result<Arc<dyn SshConnection>, ConnectError>> {
            let tmp = self.0.clone();
            Box::pin(async move { Ok(Arc::new(Local { tmp }) as Arc<dyn SshConnection>) })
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

    struct NoLogins;

    impl LoginSource for NoLogins {
        fn login<'a>(&'a self, _: &'a HostId) -> BoxFuture<'a, Result<Login, String>> {
            Box::pin(async { Err("no background login".into()) })
        }

        fn live_key<'a>(&'a self, _: &'a HostId) -> BoxFuture<'a, Result<LiveKey, String>> {
            Box::pin(async { Err("no background login".into()) })
        }
    }

    /// The folder that holds this test's tmux socket, and the tmux server
    /// in it: ended on drop through its own socket path, and removed.
    struct Server(std::path::PathBuf);

    impl Server {
        fn new(name: &str) -> Self {
            // Unique per run: nothing that exists is ever removed here.
            let unique = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let dir = std::env::temp_dir().join(format!("{name}-{}-{unique}", std::process::id()));
            std::fs::create_dir(&dir).unwrap();
            Self(dir)
        }

        /// The socket the app's commands use under this `TMUX_TMPDIR`.
        fn socket(&self) -> std::path::PathBuf {
            use std::os::unix::fs::MetadataExt as _;
            // tmux names its folder after the account's uid: the owner of a
            // file this process just made.
            let probe = self.0.join("owner");
            std::fs::write(&probe, b"").unwrap();
            let uid = std::fs::metadata(&probe).unwrap().uid();
            self.0.join(format!("tmux-{uid}")).join("default")
        }

        async fn tmux(&self, args: &[&str]) -> String {
            let folder = self.socket().parent().unwrap().to_owned();
            std::fs::create_dir_all(&folder).unwrap();
            // As tmux makes its own folder: closed to everyone but the owner,
            // which is what the app's socket check requires.
            std::fs::set_permissions(&folder, std::os::unix::fs::PermissionsExt::from_mode(0o700))
                .unwrap();
            let output = Command::new("tmux")
                .arg("-S")
                .arg(self.socket())
                .args(["-f", "/dev/null"])
                .args(args)
                .env_remove("TMUX")
                .output()
                .await
                .unwrap();
            String::from_utf8(output.stdout).unwrap()
        }

        /// The key and witness of the session named `name`.
        async fn identity(&self, name: &str) -> TmuxSessionIdentity {
            let text = self
                .tmux(&[
                    "list-sessions",
                    "-F",
                    "#{pid} #{start_time} #{session_id} #{session_created} #{session_name}",
                ])
                .await;
            let line = text
                .lines()
                .find(|l| l.ends_with(&format!(" {name}")))
                .unwrap_or_else(|| panic!("no session {name}: {text}"));
            let mut f = line.split(' ');
            let (pid, start) = (f.next().unwrap(), f.next().unwrap());
            let (id, created) = (f.next().unwrap(), f.next().unwrap());
            TmuxSessionIdentity {
                key: SessionKey::new(
                    HostRef::Saved(work_login().host),
                    RuntimeInstance::tmux(pid.parse().unwrap(), start.parse().unwrap()),
                    RuntimeId::parse(id).unwrap(),
                ),
                created_seconds: created.parse().unwrap(),
            }
        }
    }

    impl Drop for Server {
        fn drop(&mut self) {
            // Only the server on this test's own socket path.
            let _ = std::process::Command::new("tmux")
                .arg("-S")
                .arg(self.socket())
                .arg("kill-server")
                .env_remove("TMUX")
                .stderr(Stdio::null())
                .status();
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct Rig {
        server: Server,
        sessions: Arc<SessionManager>,
        tmuxes: TmuxSessions,
        connections: Arc<Connections>,
        access: SshHosts,
        login: Login,
    }

    fn rig(name: &str) -> Rig {
        let server = Server::new(name);
        let sessions = Arc::new(SessionManager::new(SessionConfig::default()));
        let connections = Arc::new(Connections::new(Arc::new(LocalConnector(server.0.clone()))));
        Rig {
            access: SshHosts::new(Arc::new(NoLogins), Arc::clone(&connections)),
            connections,
            tmuxes: TmuxSessions::new(Arc::clone(&sessions)),
            sessions,
            server,
            login: work_login(),
        }
    }

    impl Rig {
        async fn attach(
            &self,
            identity: &TmuxSessionIdentity,
            topology: &Topology,
            sink: &Sink,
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
                        key: identity.key.clone(),
                        witness: Some(identity.created_seconds),
                        size: TerminalSize::new(100, 30).unwrap(),
                        agent: false,
                    },
                    prompter(),
                    topology.clone(),
                    sink.clone(),
                    &self.access,
                )
                .await
        }
    }

    fn control(attached: Attached) -> Opened {
        match attached.how {
            AttachedHow::Control(opened) => opened,
            other @ AttachedHow::Pty(_) => panic!("expected control mode: {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "runs tmux, in a folder of its own"]
    async fn real_tmux_survives_a_flood_the_view_falls_behind_on() {
        let rig = rig("tauminus-flood");
        rig.server
            .tmux(&["new-session", "-d", "-s", "work", "-x", "100", "-y", "30"])
            .await;
        let identity = rig.server.identity("work").await;
        let topology = Topology::default();
        let opened = control(
            rig.attach(&identity, &topology, &Sink::default())
                .await
                .unwrap(),
        );
        let (sessions, tmuxes) = (&rig.sessions, &rig.tmuxes);
        let size = TerminalSize::new(100, 30).unwrap();
        let flood = Sink::default();
        let id = tmuxes
            .attach_pane(opened.control, opened.windows[0].pane, size, flood.clone())
            .await
            .unwrap();
        // Never acknowledged while it floods: the pane falls behind.
        sessions
            .write(
                id,
                "yes tauminus | head -c 8000000; echo flood-done\r".into(),
            )
            .await
            .unwrap();
        let first = opened.windows[0].window;
        tmuxes.new_window(opened.control).unwrap();
        until("the second window", || {
            topology
                .events()
                .iter()
                .any(|e| matches!(e, TopologyEvent::Window(w) if w.window != first))
        })
        .await;
        let second = topology
            .events()
            .into_iter()
            .find_map(|e| match e {
                TopologyEvent::Window(w) if w.window != first => Some(w),
                _ => None,
            })
            .unwrap();
        let other = Sink::default();
        let two = tmuxes
            .attach_pane(opened.control, second.pane, size, other.clone())
            .await
            .unwrap();
        sessions
            .write(two, "echo still-$((40+2))\r".into())
            .await
            .unwrap();
        until("the other window answering", || {
            other.text().contains("still-42")
        })
        .await;
        // The view catches up, and the flooded pane comes back to its screen.
        for _ in 0..2000 {
            if flood.text().contains("\nflood-done") {
                break;
            }
            sessions.acknowledge(id, 1 << 20).unwrap();
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            flood.text().contains("flood-done"),
            "the flooded pane resumed"
        );
        assert!(
            !topology
                .events()
                .iter()
                .any(|e| matches!(e, TopologyEvent::Ended { .. })),
            "tmux kept running"
        );
        tmuxes.detach(opened.control).unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "runs tmux, in a folder of its own"]
    async fn real_tmux_reaches_and_shows_a_window_past_the_limit() {
        let rig = rig("tauminus-many");
        rig.server
            .tmux(&[
                "new-session",
                "-d",
                "-s",
                "work",
                "-x",
                "100",
                "-y",
                "30",
                "-n",
                "w1",
            ])
            .await;
        // 300 windows, the last of which the bar cannot list.
        for n in 2..=300 {
            rig.server
                .tmux(&["new-window", "-d", "-t", "work:", "-n", &format!("w{n}")])
                .await;
        }
        let identity = rig.server.identity("work").await;
        let topology = Topology::default();
        let opened = control(
            rig.attach(&identity, &topology, &Sink::default())
                .await
                .unwrap(),
        );
        let (sessions, tmuxes) = (&rig.sessions, &rig.tmuxes);
        assert_eq!((opened.windows.len(), opened.total), (MAX_WINDOWS, 300));
        let page = tmuxes
            .windows_page(opened.control, "w300", 0, 10)
            .await
            .unwrap();
        assert_eq!(page.total, 300);
        let last = page
            .items
            .iter()
            .find(|w| w.name == "w300")
            .expect("window 300 is listed")
            .clone();
        let sink = Sink::default();
        let id = tmuxes
            .attach_pane(
                opened.control,
                last.pane,
                TerminalSize::new(100, 30).unwrap(),
                sink.clone(),
            )
            .await
            .unwrap();
        sessions
            .write(id, "echo past-the-limit-$((6*7))\r".into())
            .await
            .unwrap();
        until("the echo of window 300", || {
            sink.text().contains("past-the-limit-42")
        })
        .await;
        tmuxes.detach(opened.control).unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "runs tmux, in a folder of its own"]
    async fn real_tmux_shows_windows_as_sessions_and_types_into_them() {
        let rig = rig("tauminus-windows");
        rig.server
            .tmux(&["new-session", "-d", "-s", "work", "-x", "100", "-y", "30"])
            .await;
        let identity = rig.server.identity("work").await;
        let topology = Topology::default();
        let opened = control(
            rig.attach(&identity, &topology, &Sink::default())
                .await
                .unwrap(),
        );
        let (sessions, tmuxes) = (&rig.sessions, &rig.tmuxes);
        assert_eq!(opened.windows.len(), 1);
        let first = opened.windows[0].clone();
        let sink = Sink::default();
        let id = tmuxes
            .attach_pane(
                opened.control,
                first.pane,
                TerminalSize::new(100, 30).unwrap(),
                sink.clone(),
            )
            .await
            .unwrap();
        sessions
            .write(id, "echo tauminus-$((6*7))\r".into())
            .await
            .unwrap();
        until("the echo", || sink.text().contains("tauminus-42")).await;
        tmuxes.new_window(opened.control).unwrap();
        until("the second window", || {
            topology
                .events()
                .iter()
                .any(|e| matches!(e, TopologyEvent::Window(w) if w.window != first.window))
        })
        .await;
        let second = topology
            .events()
            .into_iter()
            .find_map(|e| match e {
                TopologyEvent::Window(w) if w.window != first.window => Some(w),
                _ => None,
            })
            .unwrap();
        let other = Sink::default();
        let two = tmuxes
            .attach_pane(
                opened.control,
                second.pane,
                TerminalSize::new(100, 30).unwrap(),
                other.clone(),
            )
            .await
            .unwrap();
        sessions.write(two, "exit\r".into()).await.unwrap();
        until("the window's close", || {
            topology.events().contains(&TopologyEvent::Closed {
                window: second.window,
            })
        })
        .await;
        until("its session's end", || !lock(&other.exits).is_empty()).await;
        tmuxes.detach(opened.control).unwrap();
        until("the detach", || {
            topology
                .events()
                .iter()
                .any(|e| matches!(e, TopologyEvent::Ended { lost: false, .. }))
        })
        .await;
    }
}

/// Another tmux client swaps the panes of two windows on the host. tmux has not
/// told the app yet: the layout notifications come with [`announce_layout`].
fn swap_host_panes(world: &World, a: u32, b: u32) {
    let mut state = world.tmux.state();
    let at = |state: &State, window: u32| {
        state
            .windows
            .iter()
            .position(|w| w.starts_with(&format!("@{window} ")))
            .unwrap()
    };
    let (ia, ib) = (at(&state, a), at(&state, b));
    let split = |line: &str| -> (String, String) {
        let mut parts = line.splitn(4, ' ');
        let _ = parts.next();
        let pane = parts.next().unwrap().to_owned();
        let rest = format!("{} {}", parts.next().unwrap(), parts.next().unwrap());
        (pane, rest)
    };
    let ((pa, ra), (pb, rb)) = (split(&state.windows[ia]), split(&state.windows[ib]));
    state.windows[ia] = format!("@{a} {pb} {ra}");
    state.windows[ib] = format!("@{b} {pa} {rb}");
}

/// tmux tells the app the layout of each window, which names the pane the
/// host has in it now.
async fn announce_layout(world: &World, windows: &[u32]) {
    for window in windows {
        let pane = host_pane_of(world, *window).0;
        world
            .tmux
            .emit(
                format!(
                    "%layout-change @{window} b25f,100x30,0,0,{pane} b25f,100x30,0,0,{pane} *\n"
                )
                .as_bytes(),
            )
            .await;
    }
}

/// Another tmux client swaps the panes of two windows on the host and tmux
/// sends the layout of both windows.
async fn swap_on_host(world: &World, control: ControlId, a: u32, b: u32) {
    swap_host_panes(world, a, b);
    announce_layout(world, &[a, b]).await;
    let host_pane = host_pane_of(world, a);
    until("the swap is noticed", || {
        lock(&lock(&world.tmuxes.controls)[&control].windows)
            .get(&WindowId(a))
            .is_none_or(|bound| *bound == host_pane)
    })
    .await;
}

fn host_pane_of(world: &World, window: u32) -> PaneId {
    let state = world.tmux.state();
    let line = state
        .windows
        .iter()
        .find(|w| w.starts_with(&format!("@{window} ")))
        .unwrap();
    let pane = line.split(' ').nth(1).unwrap();
    PaneId(pane.trim_start_matches('%').parse().unwrap())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_attach_by_a_pane_the_window_gave_up_is_refused_and_a_new_lookup_attaches_the_windows_pane()
 {
    let lines = many_windows(400);
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    let world = world("3.4", &refs);
    let opened = full_with_the_oldest_extra(&world).await;
    let control = opened.control;
    // The page loads drop window 300: the attach has to ask the host.
    page_load(&world, control).await;
    assert!(!lock(&lock(&world.tmuxes.controls)[&control].windows).contains_key(&WindowId(300)));
    // The bar resolved window 300 to pane 300. Another client then swaps its
    // pane with window 299's, before the attach reaches the backend.
    swap_on_host(&world, control, 300, 299).await;
    let sink = Sink::default();
    let refused = world
        .tmuxes
        .attach_window(
            control,
            WindowId(300),
            PaneId(300),
            TerminalSize::default(),
            sink.clone(),
        )
        .await;
    assert!(
        matches!(refused, Err(TmuxError::WindowChanged)),
        "{refused:?}"
    );
    // Window 299 never got a session of the pane it just lost to it.
    assert_eq!(sink.text(), "");
    // The window is resolved again by its id and its own pane is attached.
    let again = world
        .tmuxes
        .resolve_window(control, WindowId(300))
        .await
        .unwrap();
    assert_eq!(again.pane, PaneId(299));
    let id = world
        .tmuxes
        .attach_window(
            control,
            WindowId(300),
            again.pane,
            TerminalSize::default(),
            sink,
        )
        .await
        .unwrap();
    world.sessions.close(id).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_window_that_closed_after_the_swap_is_gone_not_changed() {
    let lines = many_windows(400);
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    let world = world("3.4", &refs);
    let opened = full_with_the_oldest_extra(&world).await;
    page_load(&world, opened.control).await;
    world
        .tmux
        .state()
        .windows
        .retain(|w| !w.starts_with("@300 "));
    let refused = world
        .tmuxes
        .attach_window(
            opened.control,
            WindowId(300),
            PaneId(300),
            TerminalSize::default(),
            Sink::default(),
        )
        .await;
    assert!(matches!(refused, Err(TmuxError::WindowGone)), "{refused:?}");
}

#[derive(Clone, Copy, Debug)]
enum Swap {
    Resolve,
    Evict,
    Other,
    Attach,
    Reresolve,
}

const SWAPS: [Swap; 5] = [
    Swap::Resolve,
    Swap::Evict,
    Swap::Other,
    Swap::Attach,
    Swap::Reresolve,
];

/// One ordering of the bar's lookup, the eviction of the window's entry, a
/// swap of its pane by another client, the attach and the lookup again. The
/// rule: the pane an attach opens is the one the host gives window 300 at that
/// moment, and an attach by any other pane is refused as changed.
async fn run_swaps(moves: &[Swap]) {
    let lines = many_windows(400);
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    let world = world("3.4", &refs);
    let opened = full_with_the_oldest_extra(&world).await;
    let control = opened.control;
    // What the bar holds for window 300: the pane its list offered.
    let mut hint = PaneId(300);
    let mut refused = false;
    for mv in moves {
        match mv {
            Swap::Resolve => {
                hint = world
                    .tmuxes
                    .resolve_window(control, WindowId(300))
                    .await
                    .unwrap()
                    .pane;
            }
            Swap::Evict => page_load(&world, control).await,
            Swap::Other => swap_on_host(&world, control, 300, 299).await,
            Swap::Reresolve => {
                if refused {
                    hint = world
                        .tmuxes
                        .resolve_window(control, WindowId(300))
                        .await
                        .unwrap()
                        .pane;
                    refused = false;
                }
            }
            Swap::Attach => {
                let host = host_pane_of(&world, 300);
                let result = world
                    .tmuxes
                    .attach_window(
                        control,
                        WindowId(300),
                        hint,
                        TerminalSize::default(),
                        Sink::default(),
                    )
                    .await;
                let label = format!("{moves:?}: hint {hint:?}, host {host:?}: {result:?}");
                match result {
                    Ok(id) => {
                        assert_eq!(hint, host, "{label}");
                        world.sessions.close(id).unwrap();
                    }
                    Err(TmuxError::WindowChanged) => {
                        assert_ne!(hint, host, "{label}");
                        refused = true;
                    }
                    Err(other) => panic!("{label}: {other:?}"),
                }
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_ordering_of_a_lookup_an_eviction_a_swap_and_an_attach_opens_the_windows_own_pane() {
    let mut frontier: Vec<Vec<Swap>> = vec![vec![]];
    let mut checked = 0;
    for _length in 1..=5 {
        let mut next = Vec::new();
        for prefix in &frontier {
            for mv in SWAPS {
                let mut sequence = prefix.clone();
                sequence.push(mv);
                run_swaps(&sequence).await;
                checked += 1;
                next.push(sequence);
            }
        }
        frontier = next;
    }
    assert_eq!(checked, 5 + 25 + 125 + 625 + 3125);
}

fn two_windows() -> World {
    let world = world("3.4", &["@1 %1 1 a", "@2 %2 1 b"]);
    let mut state = world.tmux.state();
    state.screens.insert(1, vec!["screen of 1".to_owned()]);
    state.screens.insert(2, vec!["screen of 2".to_owned()]);
    drop(state);
    world
}

fn executed(world: &World, kind: &str) -> Vec<(u32, String)> {
    world
        .tmux
        .state()
        .executed
        .iter()
        .filter(|(k, _, _, _)| *k == kind)
        .map(|(_, pane, window, _)| (*pane, window.clone()))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_swap_before_the_layout_update_refuses_the_capture_and_the_keys_and_the_window_is_attached_again()
 {
    let world = two_windows();
    let opened = world.open().await.unwrap();
    let control = opened.control;
    // Window 1 holds pane 1 as the app tracks it. Another client swaps panes 1
    // and 2, and the layout notification is held: the app still maps window 1
    // to pane 1, and the check of the attach passes on that map.
    swap_host_panes(&world, 1, 2);
    let sink = Sink::default();
    let id = world
        .tmuxes
        .attach_window(
            control,
            WindowId(1),
            PaneId(1),
            TerminalSize::default(),
            sink.clone(),
        )
        .await
        .unwrap();
    // Typed at once, before anything was answered: keys queue behind the capture.
    world.sessions.write(id, "typed\r".into()).await.unwrap();
    until("the refusal ends the session", || {
        !lock(&sink.exits).is_empty()
    })
    .await;
    // The capture and the keys were refused where tmux runs them: neither
    // reached pane 1, which window 2 holds now.
    assert_eq!(executed(&world, "capture"), vec![]);
    assert_eq!(executed(&world, "keys"), vec![]);
    assert!(world.tmux.state().keys.is_empty());
    // It never drew, so nothing of the other window was shown as window 1's.
    assert_eq!(sink.text(), "");
    // The reader looked the window up again and told the view its pane.
    until("the window is listed again", || {
        world.topology.events().iter().any(|e| {
            matches!(e, TopologyEvent::Window(w) if w.window == WindowId(1) && w.pane == PaneId(2))
        })
    })
    .await;
    // The window's own pane is attached, and its keys reach it.
    let second = Sink::default();
    let again = world
        .tmuxes
        .attach_window(
            control,
            WindowId(1),
            PaneId(2),
            TerminalSize::default(),
            second.clone(),
        )
        .await
        .unwrap();
    until("the screen of pane 2", || {
        second.text().contains("screen of 2")
    })
    .await;
    world.sessions.write(again, "ok\r".into()).await.unwrap();
    until("the keys of the right pane", || {
        world.tmux.state().keys.contains_key(&2)
    })
    .await;
    assert!(!world.tmux.state().keys.contains_key(&1));
    assert!(executed(&world, "keys").iter().all(|(_, w)| w == "@1"));
    assert!(executed(&world, "capture").iter().all(|(_, w)| w == "@1"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn keys_typed_after_a_swap_and_before_the_layout_update_are_refused() {
    let world = two_windows();
    let opened = world.open().await.unwrap();
    let sink = Sink::default();
    let id = world
        .tmuxes
        .attach_window(
            opened.control,
            WindowId(1),
            PaneId(1),
            TerminalSize::default(),
            sink.clone(),
        )
        .await
        .unwrap();
    until("the screen", || sink.text().contains("screen of 1")).await;
    // Confirmed and live. Then the swap, with its layout notification held.
    swap_host_panes(&world, 1, 2);
    world.sessions.write(id, "secret\r".into()).await.unwrap();
    until("the refusal ends the session", || {
        !lock(&sink.exits).is_empty()
    })
    .await;
    assert_eq!(executed(&world, "keys"), vec![]);
    assert!(world.tmux.state().keys.is_empty());
}

#[derive(Clone, Copy, Debug)]
enum Guard {
    /// The bar looks window 1 up: it holds the pane tmux answers with.
    Resolve,
    /// Another client swaps the panes of windows 1 and 2.
    Swap,
    /// The layout notification of both windows arrives, with what the host has.
    Layout,
    /// A capture decided for the pane the app maps to window 1 is queued.
    Capture,
    /// A key is typed in the session of window 1.
    Key,
    /// tmux announces a window, so the app lists them again.
    Relist,
    /// The bar attaches window 1 by the pane it holds.
    Attach,
}

const GUARDS: [Guard; 7] = [
    Guard::Resolve,
    Guard::Swap,
    Guard::Layout,
    Guard::Capture,
    Guard::Key,
    Guard::Relist,
    Guard::Attach,
];

/// One ordering of the lookup, the swap by another client, its delayed layout
/// notification, a queued capture, a typed key, a listing and an attach.
/// The rule: no capture or key tmux executes is for a pane that is not in
/// window 1, the window every session here is for.
async fn run_guards(moves: &[Guard]) {
    let world = two_windows();
    let opened = world.open().await.unwrap();
    let control = opened.control;
    let client = Arc::clone(&lock(&world.tmuxes.controls)[&control]);
    let mut hint = PaneId(1);
    let mut session: Option<SessionId> = None;
    for mv in moves {
        match mv {
            Guard::Resolve => {
                hint = world
                    .tmuxes
                    .resolve_window(control, WindowId(1))
                    .await
                    .unwrap()
                    .pane;
            }
            Guard::Swap => swap_host_panes(&world, 1, 2),
            Guard::Layout => announce_layout(&world, &[1, 2]).await,
            Guard::Capture => {
                let shared = lock(&client.panes).get(&hint).cloned();
                if let Some(shared) = shared {
                    client.queue(
                        hint,
                        shared.generation(),
                        PaneCommand::Capture {
                            history: 0,
                            window: WindowId(1),
                        },
                    );
                }
            }
            Guard::Key => {
                if let Some(id) = session {
                    let _ = world.sessions.write(id, "k".into()).await;
                }
            }
            Guard::Relist => world.tmux.emit(b"%window-add @1\n").await,
            Guard::Attach => {
                // The session before it closes, as the view does when it shows
                // the window again.
                if let Some(old) = session.take() {
                    let _ = world.sessions.close(old);
                }
                if let Ok(id) = world
                    .tmuxes
                    .attach_window(
                        control,
                        WindowId(1),
                        hint,
                        TerminalSize::default(),
                        Sink::default(),
                    )
                    .await
                {
                    session = Some(id);
                }
            }
        }
    }
    // What was queued reaches tmux, and its replies are read: tmux answers in
    // order, so a lookup that comes back is behind everything sent before it.
    tokio::time::sleep(Duration::from_millis(3)).await;
    let _ = world.tmuxes.resolve_window(control, WindowId(2)).await;
    let state = world.tmux.state();
    for (kind, pane, window, _) in &state.executed {
        assert_eq!(
            window, "@1",
            "{moves:?}: a {kind} ran on pane {pane}, which the host had in {window}"
        );
    }
}

fn guard_orderings(longest: u32) -> Vec<Vec<Guard>> {
    let mut all = Vec::new();
    let mut frontier: Vec<Vec<Guard>> = vec![vec![]];
    for _ in 0..longest {
        let mut next = Vec::new();
        for prefix in &frontier {
            for mv in GUARDS {
                let mut sequence = prefix.clone();
                sequence.push(mv);
                next.push(sequence);
            }
        }
        all.extend(next.iter().cloned());
        frontier = next;
    }
    all
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_ordering_of_a_swap_its_delayed_layout_and_what_is_queued_runs_nothing_on_a_foreign_pane()
 {
    let orderings = guard_orderings(GUARD_LENGTH);
    assert_eq!(
        orderings.len(),
        (1..=GUARD_LENGTH)
            .map(|n| GUARDS.len().pow(n))
            .sum::<usize>()
    );
    for moves in &orderings {
        run_guards(moves).await;
    }
}

const GUARD_LENGTH: u32 = 6;

/// Tasks of the runtime that have not finished.
fn alive_tasks() -> usize {
    tokio::runtime::Handle::current()
        .metrics()
        .num_alive_tasks()
}

#[derive(Clone, Copy, Debug)]
enum EndsBefore {
    /// The SSH link goes.
    Disconnect,
    /// Another client swapped the panes, and the first capture is refused.
    Refusal,
}

/// A showing with input queued whose first capture is never answered, ended
/// by `how`: every task it started finishes, and the client's strong count is
/// what it was. The runtime of a test is its own, so its tasks are counted.
async fn input_waits_then_the_showing_ends(how: EndsBefore) {
    let before = alive_tasks();
    let world = two_windows();
    let opened = world.open().await.unwrap();
    let client = Arc::clone(&lock(&world.tmuxes.controls)[&opened.control]);
    let strong = Arc::strong_count(&client);
    let waiting = alive_tasks();
    // The first capture is read by tmux and its reply is held.
    world.tmux.state().hold_capture = true;
    if matches!(how, EndsBefore::Refusal) {
        swap_host_panes(&world, 1, 2);
    }
    let sink = Sink::default();
    let id = world
        .tmuxes
        .attach_window(
            opened.control,
            WindowId(1),
            PaneId(1),
            TerminalSize::default(),
            sink.clone(),
        )
        .await
        .unwrap();
    world.sessions.write(id, "typed\r".into()).await.unwrap();
    if matches!(how, EndsBefore::Disconnect) {
        // The input waits for a confirmation that has not come.
        tokio::time::sleep(Duration::from_millis(5)).await;
        assert!(alive_tasks() > waiting);
        world.tmux.state().to_app = None;
    }
    until(&format!("{how:?}: the showing ends"), || {
        !lock(&sink.exits).is_empty()
    })
    .await;
    // The held reply is let go, so the fake's own task ends too.
    world.tmux.state().release.notify_one();
    until(&format!("{how:?}: the tasks finish"), || {
        Arc::strong_count(&client) <= strong && alive_tasks() <= waiting
    })
    .await;
    // Nothing typed reached any pane.
    assert!(world.tmux.state().keys.is_empty());
    assert_eq!(executed(&world, "keys"), vec![]);
    drop(client);
    drop(world);
    until(&format!("{how:?}: nothing is left"), || {
        alive_tasks() <= before
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn input_queued_before_the_first_capture_is_dropped_when_the_link_goes() {
    input_waits_then_the_showing_ends(EndsBefore::Disconnect).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn input_queued_before_the_first_capture_is_dropped_when_the_guard_refuses() {
    input_waits_then_the_showing_ends(EndsBefore::Refusal).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fifty_reconnects_with_input_waiting_leave_no_task_behind() {
    for _ in 0..50 {
        input_waits_then_the_showing_ends(EndsBefore::Disconnect).await;
    }
}

/// A world of windows `@1 %1` to `@n %n`, each pane with a screen of its own.
fn windows_world(count: u32) -> World {
    let lines: Vec<String> = (1..=count).map(|n| format!("@{n} %{n} 1 w{n}")).collect();
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    let world = world("3.4", &refs);
    {
        let mut state = world.tmux.state();
        for n in 1..=count {
            state.screens.insert(n, vec![format!("screen of {n}")]);
        }
    }
    world
}

/// Another client gives each window the pane named, as a swap or a rotation
/// does. The app is not told: see [`announce_layout`].
fn assign_host_panes(world: &World, assignment: &[(u32, u32)]) {
    let mut state = world.tmux.state();
    for (window, pane) in assignment {
        let at = state
            .windows
            .iter()
            .position(|w| w.starts_with(&format!("@{window} ")))
            .unwrap();
        let mut parts: Vec<String> = state.windows[at].split(' ').map(str::to_owned).collect();
        parts[1] = format!("%{pane}");
        state.windows[at] = parts.join(" ");
    }
}

/// The pane the view was last told window `window` has: from the replacement
/// events, else the one it started with.
fn told_pane(world: &World, window: u32) -> PaneId {
    world
        .topology
        .events()
        .iter()
        .rev()
        .find_map(|e| match e {
            TopologyEvent::Window(w) if w.window == WindowId(window) => Some(w.pane),
            _ => None,
        })
        .unwrap_or(PaneId(window))
}

async fn attach_told(
    world: &World,
    control: ControlId,
    window: u32,
    pane: PaneId,
) -> Result<(SessionId, Sink), TmuxError> {
    let sink = Sink::default();
    let id = world
        .tmuxes
        .attach_window(
            control,
            WindowId(window),
            pane,
            TerminalSize::default(),
            sink.clone(),
        )
        .await?;
    Ok((id, sink))
}

/// Every window is attached by the pane the host has in it now, and typed
/// into: the screen is that pane's, its output flows, and the keys reach that
/// pane and no other.
async fn every_window_shows_its_own_pane(world: &World, control: ControlId, count: u32) {
    let mut shown = Vec::new();
    for window in 1..=count {
        let pane = host_pane_of(world, window);
        // The view attaches the pane its event named.
        assert_eq!(told_pane(world, window), pane, "window {window}");
        let (id, sink) = attach_told(world, control, window, pane).await.unwrap();
        until(&format!("window {window}: its screen"), || {
            sink.text().contains(&format!("screen of {}", pane.0))
        })
        .await;
        world
            .tmux
            .emit(format!("%output %{} out{window}\n", pane.0).as_bytes())
            .await;
        until(&format!("window {window}: output"), || {
            sink.text().contains(&format!("out{window}"))
        })
        .await;
        world
            .sessions
            .write(id, format!("in{window}").into())
            .await
            .unwrap();
        shown.push((window, pane, sink));
    }
    for (window, pane, sink) in &shown {
        until(&format!("window {window}: its keys"), || {
            world
                .tmux
                .state()
                .keys
                .get(&pane.0)
                .is_some_and(|k| k.ends_with(format!("in{window}").as_bytes()))
        })
        .await;
        assert!(lock(&sink.exits).is_empty(), "window {window} ended");
    }
    // No pane took the keys of another window.
    let state = world.tmux.state();
    for (window, pane, _) in &shown {
        for (other, keys) in &state.keys {
            if other != &pane.0 {
                assert!(
                    !String::from_utf8_lossy(keys).contains(&format!("in{window}")),
                    "the keys of window {window} reached pane {other}"
                );
            }
        }
    }
}

/// `count` windows shown, each by its own pane.
async fn visible(world: &World, control: ControlId, count: u32) -> Vec<(SessionId, Sink)> {
    let mut all = Vec::new();
    for window in 1..=count {
        let shown = attach_told(world, control, window, PaneId(window))
            .await
            .unwrap();
        until(&format!("window {window} is live"), || {
            shown.1.text().contains(&format!("screen of {window}"))
        })
        .await;
        all.push(shown);
    }
    all
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_visible_windows_whose_panes_are_swapped_both_attach_their_new_panes() {
    let world = windows_world(2);
    let control = world.open().await.unwrap().control;
    let before = visible(&world, control, 2).await;
    assign_host_panes(&world, &[(1, 2), (2, 1)]);
    announce_layout(&world, &[1, 2]).await;
    // One listing changed both windows: both old sessions ended, and both
    // windows are told, though each new pane was shown by the other window.
    until("both end", || {
        before.iter().all(|(_, sink)| !lock(&sink.exits).is_empty())
    })
    .await;
    until("both are told", || {
        told_pane(&world, 1) == PaneId(2) && told_pane(&world, 2) == PaneId(1)
    })
    .await;
    every_window_shows_its_own_pane(&world, control, 2).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_swap_with_the_layout_held_refuses_the_keys_then_both_windows_recover() {
    let world = windows_world(2);
    let control = world.open().await.unwrap().control;
    let before = visible(&world, control, 2).await;
    assign_host_panes(&world, &[(1, 2), (2, 1)]);
    // Typed in both windows before any layout notification: tmux refuses both.
    world
        .sessions
        .write(before[0].0, "lost1".into())
        .await
        .unwrap();
    world
        .sessions
        .write(before[1].0, "lost2".into())
        .await
        .unwrap();
    until("both end by refusal", || {
        before.iter().all(|(_, sink)| !lock(&sink.exits).is_empty())
    })
    .await;
    assert!(world.tmux.state().keys.is_empty());
    // The refusal listed the windows: both are told, whenever the layouts come.
    until("both are told", || {
        told_pane(&world, 1) == PaneId(2) && told_pane(&world, 2) == PaneId(1)
    })
    .await;
    announce_layout(&world, &[1, 2]).await;
    every_window_shows_its_own_pane(&world, control, 2).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_first_capture_refused_in_both_windows_still_ends_with_both_attached_right() {
    let world = windows_world(2);
    let control = world.open().await.unwrap().control;
    // The swap came before either attach, and no layout notification yet: the
    // app attaches by the panes it tracks, and both first captures are refused.
    assign_host_panes(&world, &[(1, 2), (2, 1)]);
    let first = attach_told(&world, control, 1, PaneId(1)).await.unwrap();
    let second = attach_told(&world, control, 2, PaneId(2)).await.unwrap();
    until("both end by refusal", || {
        [&first, &second]
            .iter()
            .all(|(_, sink)| !lock(&sink.exits).is_empty())
    })
    .await;
    until("both are told", || {
        told_pane(&world, 1) == PaneId(2) && told_pane(&world, 2) == PaneId(1)
    })
    .await;
    assert_eq!(executed(&world, "capture"), vec![]);
    every_window_shows_its_own_pane(&world, control, 2).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn three_visible_windows_whose_panes_rotate_all_attach_their_new_panes() {
    let world = windows_world(3);
    let control = world.open().await.unwrap().control;
    let before = visible(&world, control, 3).await;
    // Window 1 gets pane 2, window 2 pane 3, window 3 pane 1.
    assign_host_panes(&world, &[(1, 2), (2, 3), (3, 1)]);
    announce_layout(&world, &[1, 2, 3]).await;
    until("all end", || {
        before.iter().all(|(_, sink)| !lock(&sink.exits).is_empty())
    })
    .await;
    until("all are told", || {
        told_pane(&world, 1) == PaneId(2)
            && told_pane(&world, 2) == PaneId(3)
            && told_pane(&world, 3) == PaneId(1)
    })
    .await;
    every_window_shows_its_own_pane(&world, control, 3).await;
}

#[derive(Clone, Copy, Debug)]
enum Vis {
    /// Another client swaps the panes of windows 1 and 2.
    Swap,
    /// Another client rotates the panes: 1 gets 2's, 2 gets 3's, 3 gets 1's.
    Rotate,
    /// The layout notification of every window arrives.
    Layout,
    /// The view attaches window `n` by the pane it was last told.
    Attach(u32),
    /// A key is typed in every session.
    Key,
    /// tmux announces a window, so the app lists them again.
    Relist,
}

const VISIBLE: [Vis; 8] = [
    Vis::Swap,
    Vis::Rotate,
    Vis::Layout,
    Vis::Attach(1),
    Vis::Attach(2),
    Vis::Attach(3),
    Vis::Key,
    Vis::Relist,
];

/// One ordering of swaps and rotations of the visible windows' panes, their
/// delayed layout notifications, attaches, keys and listings. The rules: no key
/// or capture runs on a pane outside the window it was for, and once the
/// listings settle, every window shows the pane the host has in it, with
/// output and input reaching it, and none stays ended.
async fn run_visible(moves: &[Vis]) {
    let world = windows_world(3);
    let control = world.open().await.unwrap().control;
    let mut sessions: Vec<Option<(SessionId, Sink, PaneId)>> = vec![None, None, None];
    for mv in moves {
        match *mv {
            Vis::Swap => {
                let now: Vec<u32> = (1..=3).map(|w| host_pane_of(&world, w).0).collect();
                assign_host_panes(&world, &[(1, now[1]), (2, now[0])]);
            }
            Vis::Rotate => {
                let now: Vec<u32> = (1..=3).map(|w| host_pane_of(&world, w).0).collect();
                assign_host_panes(&world, &[(1, now[1]), (2, now[2]), (3, now[0])]);
            }
            Vis::Layout => announce_layout(&world, &[1, 2, 3]).await,
            Vis::Attach(window) => {
                let at = window as usize - 1;
                if let Some((old, _, _)) = sessions[at].take() {
                    let _ = world.sessions.close(old);
                }
                let pane = told_pane(&world, window);
                if let Ok((id, sink)) = attach_told(&world, control, window, pane).await {
                    sessions[at] = Some((id, sink, pane));
                }
            }
            Vis::Key => {
                for shown in sessions.iter().flatten() {
                    let _ = world.sessions.write(shown.0, "k".into()).await;
                }
            }
            Vis::Relist => world.tmux.emit(b"%window-add @1\n").await,
        }
    }
    settle_visible(&world, control, moves, &mut sessions).await;
}

type Shown = Vec<Option<(SessionId, Sink, PaneId)>>;

/// The end of [`run_visible`]: the listings settle, windows whose session
/// ended are attached again, and each window is checked on its own pane.
async fn settle_visible(world: &World, control: ControlId, moves: &[Vis], sessions: &mut Shown) {
    // The truth reaches the app, and the listings settle.
    announce_layout(world, &[1, 2, 3]).await;
    until("the map follows the host", || {
        let client = Arc::clone(&lock(&world.tmuxes.controls)[&control]);
        let windows = lock(&client.windows);
        (1..=3).all(|w| windows.get(&WindowId(w)) == Some(&host_pane_of(world, w)))
    })
    .await;
    let _ = world.tmuxes.resolve_window(control, WindowId(3)).await;
    // Windows whose session is ended or gone are attached again, as the view
    // does on the event; the others still show their own pane.
    for window in 1..=3u32 {
        let at = window as usize - 1;
        let host = host_pane_of(world, window);
        let label = format!("{moves:?}: window {window}");
        let live = sessions[at]
            .as_ref()
            .is_some_and(|(_, sink, pane)| lock(&sink.exits).is_empty() && *pane == host);
        let stale_live = sessions[at]
            .as_ref()
            .is_some_and(|(_, sink, pane)| lock(&sink.exits).is_empty() && *pane != host);
        assert!(!stale_live, "{label}: still live on a pane the host moved");
        if !live {
            if let Some((old, _, _)) = sessions[at].take() {
                let _ = world.sessions.close(old);
            }
            // The reader tells the view once it has followed the listing.
            until(&format!("{label}: told"), || {
                told_pane(world, window) == host
            })
            .await;
            let (id, sink) = attach_told(world, control, window, host)
                .await
                .unwrap_or_else(|e| panic!("{label}: stays unattachable: {e:?}"));
            sessions[at] = Some((id, sink, host));
        }
    }
    for window in 1..=3u32 {
        let (id, sink, pane) = sessions[window as usize - 1].as_ref().unwrap();
        let label = format!("{moves:?}: window {window}");
        until(&format!("{label}: its screen"), || {
            sink.text().contains(&format!("screen of {}", pane.0))
        })
        .await;
        world
            .tmux
            .emit(format!("%output %{} out{window}\n", pane.0).as_bytes())
            .await;
        until(&format!("{label}: output"), || {
            sink.text().contains(&format!("out{window}"))
        })
        .await;
        world
            .sessions
            .write(*id, format!("in{window}").into())
            .await
            .unwrap();
        until(&format!("{label}: its keys"), || {
            world
                .tmux
                .state()
                .keys
                .get(&pane.0)
                .is_some_and(|k| k.ends_with(format!("in{window}").as_bytes()))
        })
        .await;
        assert!(lock(&sink.exits).is_empty(), "{label}: ended");
    }
    let state = world.tmux.state();
    for (kind, pane, host, intended) in &state.executed {
        assert_eq!(
            host, intended,
            "{moves:?}: a {kind} for {intended} ran on pane {pane}, which the host had in {host}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_ordering_of_swaps_and_rotations_of_visible_windows_ends_with_each_on_its_own_pane() {
    let mut frontier: Vec<Vec<Vis>> = vec![vec![]];
    let mut checked = 0usize;
    for _ in 0..VISIBLE_LENGTH {
        let mut next = Vec::new();
        for prefix in &frontier {
            for mv in VISIBLE {
                let mut sequence = prefix.clone();
                sequence.push(mv);
                run_visible(&sequence).await;
                checked += 1;
                next.push(sequence);
            }
        }
        frontier = next;
    }
    assert_eq!(
        checked,
        (1..=VISIBLE_LENGTH)
            .map(|n| VISIBLE.len().pow(n))
            .sum::<usize>()
    );
}

const VISIBLE_LENGTH: u32 = 4;

/// The person detaches while the command queue is full and a pane has input
/// waiting for its first capture. The runtime has one thread, so the reader
/// cannot drain the queue while this fills it. No reference to the client is
/// kept here: retirement drops the last one, as in the app.
#[tokio::test]
async fn a_detach_with_a_full_queue_ends_the_panes_and_returns_their_slots() {
    let before = alive_tasks();
    let world = two_windows();
    let opened = world.open().await.unwrap();
    world.tmux.state().hold_capture = true;
    let sink = Sink::default();
    let id = world
        .tmuxes
        .attach_window(
            opened.control,
            WindowId(1),
            PaneId(1),
            TerminalSize::default(),
            sink.clone(),
        )
        .await
        .unwrap();
    world.sessions.write(id, "typed\r".into()).await.unwrap();
    // The keys task has the input and waits for the first capture.
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert_eq!(world.sessions.open_count(), 1);
    // Fill the queue: nothing drains it while this does not await.
    {
        let outgoing = lock(&world.tmuxes.controls)[&opened.control]
            .outgoing
            .clone();
        while outgoing
            .try_send(Outgoing::Command(
                TmuxCommand::Size { cols: 80, rows: 24 },
                None,
            ))
            .is_ok()
        {}
        assert!(
            outgoing
                .try_send(Outgoing::Command(TmuxCommand::Detach, None))
                .is_err()
        );
    }
    // The detach cannot queue its command, so the client is retired.
    world.tmuxes.detach(opened.control).unwrap();
    assert!(!lock(&world.tmuxes.controls).contains_key(&opened.control));
    until("the pane session ends and its slot is back", || {
        world.sessions.open_count() == 0 && !lock(&sink.exits).is_empty()
    })
    .await;
    // Nothing typed reached tmux, and no task of the client is left.
    world.tmux.state().release.notify_one();
    assert!(world.tmux.state().keys.is_empty());
    drop(world);
    until("no task is left", || alive_tasks() <= before).await;
}

/// How many times the view was told window `window` has pane `pane`.
fn told_times(world: &World, window: u32, pane: u32) -> usize {
    world
        .topology
        .events()
        .iter()
        .filter(|e| {
            matches!(e, TopologyEvent::Window(w)
                if w.window == WindowId(window) && w.pane == PaneId(pane))
        })
        .count()
}

/// Windows 1 and 2 are shown. Window 3 is created, window 1's pane is swapped
/// into it and window 1 is closed: the host has `@2 %2` and `@3 %1`.
async fn a_created_window_takes_the_pane_of_a_closed_one()
-> (World, ControlId, Vec<(SessionId, Sink)>) {
    let world = windows_world(2);
    let control = world.open().await.unwrap().control;
    let shown = visible(&world, control, 2).await;
    {
        let mut state = world.tmux.state();
        state.windows.push("@3 %3 1 w3".to_owned());
        state.screens.insert(3, vec!["screen of 3".to_owned()]);
        state.windows.retain(|w| !w.starts_with("@1 "));
        let at = state
            .windows
            .iter()
            .position(|w| w.starts_with("@3 "))
            .unwrap();
        state.windows[at] = "@3 %1 1 w3".to_owned();
    }
    (world, control, shown)
}

async fn the_new_window_is_published_and_attachable(
    world: &World,
    control: ControlId,
    first: &(SessionId, Sink),
) {
    until("window 3 is told its pane", || told_times(world, 3, 1) >= 1).await;
    assert_eq!(told_times(world, 3, 1), 1);
    // The closed window's session ended with its entry.
    until("window 1's session ends", || {
        !lock(&first.1.exits).is_empty()
    })
    .await;
    // The late or early close of window 1 leaves window 3's pane alone.
    let (id, sink) = attach_told(world, control, 3, PaneId(1)).await.unwrap();
    until("window 3 shows pane 1", || {
        sink.text().contains("screen of 1")
    })
    .await;
    world.sessions.write(id, "in3".into()).await.unwrap();
    until("its keys reach pane 1", || {
        world
            .tmux
            .state()
            .keys
            .get(&1)
            .is_some_and(|k| k.ends_with(b"in3"))
    })
    .await;
    assert!(lock(&sink.exits).is_empty());
    assert_eq!(told_times(world, 3, 1), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_window_holding_the_pane_of_a_window_not_listed_is_published_before_the_close() {
    let (world, control, shown) = a_created_window_takes_the_pane_of_a_closed_one().await;
    // The listing of windows 2 and 3 comes first, and window 1's close later.
    world.tmux.emit(b"%window-add @3\n").await;
    until("window 3 is tracked", || {
        lock(&lock(&world.tmuxes.controls)[&control].windows).contains_key(&WindowId(3))
    })
    .await;
    world.tmux.emit(b"%window-close @1\n").await;
    until("the close is read", || {
        world
            .topology
            .events()
            .iter()
            .any(|e| matches!(e, TopologyEvent::Closed { window } if *window == WindowId(1)))
    })
    .await;
    the_new_window_is_published_and_attachable(&world, control, &shown[0]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_window_holding_the_pane_of_a_closed_window_is_published_after_the_close() {
    let (world, control, shown) = a_created_window_takes_the_pane_of_a_closed_one().await;
    // The close comes first, and the listing after it.
    world.tmux.emit(b"%window-close @1\n").await;
    until("the close is read", || {
        world
            .topology
            .events()
            .iter()
            .any(|e| matches!(e, TopologyEvent::Closed { window } if *window == WindowId(1)))
    })
    .await;
    world.tmux.emit(b"%window-add @3\n").await;
    the_new_window_is_published_and_attachable(&world, control, &shown[0]).await;
}

#[derive(Clone, Copy, Debug)]
enum Life3 {
    /// The host creates window 3 (pane 3), announced by nothing yet.
    Create,
    /// The host swaps the panes of windows 1 and 3.
    Swap,
    /// The host closes window 1, announced by nothing yet.
    CloseOne,
    /// tmux announces window 3, so the app lists the windows.
    Relist,
    /// tmux announces the close of window 1.
    LateClose,
    /// The host splits window 1 into panes 5 and 6 and moves its pane to
    /// window 3, which it creates if need be.
    SplitMove,
}

const LIFE3: [Life3; 6] = [
    Life3::Create,
    Life3::Swap,
    Life3::CloseOne,
    Life3::Relist,
    Life3::LateClose,
    Life3::SplitMove,
];

fn host_has(world: &World, window: u32) -> bool {
    world
        .tmux
        .state()
        .windows
        .iter()
        .any(|w| w.starts_with(&format!("@{window} ")))
}

/// The host splits window 1 into panes 5 and 6 and gives its old pane to window
/// 3, which it creates if need be.
fn split_and_move(world: &World) {
    if !host_has(world, 1) || world.tmux.state().split.contains_key(&1) {
        return;
    }
    let old = host_pane_of(world, 1).0;
    {
        let mut state = world.tmux.state();
        for pane in [3, 5, 6] {
            state
                .screens
                .insert(pane, vec![format!("screen of {pane}")]);
        }
    }
    if host_has(world, 3) {
        assign_host_panes(world, &[(3, old)]);
    } else {
        world.tmux.state().windows.push(format!("@3 %{old} 1 w3"));
    }
    set_host_panes(world, 1, &[5, 6], 5);
}

/// One ordering of creating window 3, swapping its pane with window 1's,
/// closing window 1, listings and the late announcement of the close, over
/// windows 1 and 2 shown. The rule: once every announcement has come and the
/// listings settled, each window the host has is tracked with the pane the host
/// gives it, and no window was told the same pane twice in a row.
async fn run_life3(moves: &[Life3]) {
    let world = windows_world(2);
    let control = world.open().await.unwrap().control;
    let shown = visible(&world, control, 2).await;
    let mut closed_announced = false;
    for mv in moves {
        match mv {
            Life3::Create => {
                if !host_has(&world, 3) {
                    let mut state = world.tmux.state();
                    state.windows.push("@3 %3 1 w3".to_owned());
                    state.screens.insert(3, vec!["screen of 3".to_owned()]);
                }
            }
            Life3::Swap => {
                let split = world.tmux.state().split.contains_key(&1);
                if host_has(&world, 3) && host_has(&world, 1) && !split {
                    let (a, c) = (host_pane_of(&world, 1).0, host_pane_of(&world, 3).0);
                    assign_host_panes(&world, &[(1, c), (3, a)]);
                }
            }
            Life3::CloseOne => {
                let mut state = world.tmux.state();
                state.windows.retain(|w| !w.starts_with("@1 "));
                state.split.remove(&1);
            }
            Life3::SplitMove => split_and_move(&world),
            Life3::Relist => world.tmux.emit(b"%window-add @2\n").await,
            Life3::LateClose => {
                if !host_has(&world, 1) && !closed_announced {
                    closed_announced = true;
                    world.tmux.emit(b"%window-close @1\n").await;
                }
            }
        }
    }
    // Every announcement comes.
    if !host_has(&world, 1) && !closed_announced {
        world.tmux.emit(b"%window-close @1\n").await;
    }
    world.tmux.emit(b"%window-add @2\n").await;
    announce_layout(&world, &[2]).await;
    let existing: Vec<u32> = (1..=3).filter(|w| host_has(&world, *w)).collect();
    patiently(&format!("{moves:?}: every window is tracked"), || {
        let client = Arc::clone(&lock(&world.tmuxes.controls)[&control]);
        let windows = lock(&client.windows);
        (1..=3).all(|w| {
            if host_has(&world, w) {
                windows.get(&WindowId(w)) == Some(&host_pane_of(&world, w))
            } else {
                !windows.contains_key(&WindowId(w))
            }
        })
    })
    .await;
    for window in &existing {
        patiently(&format!("{moves:?}: window {window} told"), || {
            *window == 2 || told_pane(&world, *window) == host_pane_of(&world, *window)
        })
        .await;
    }
    // No window shows a pane another window owns: a session whose pane the
    // host has in another window has ended.
    for (window, (_, sink)) in [1u32, 2].into_iter().zip(&shown) {
        // A session ends when its pane's end reaches it through tasks the
        // model does not wait on: patient, as the machine may be loaded.
        patiently(
            &format!("{moves:?}: window {window} shows only its own pane"),
            || {
                !lock(&sink.exits).is_empty()
                    || window_of_pane(&world.tmux.state(), window) == format!("@{window}")
            },
        )
        .await;
    }
    // Told once for each pane it had in a row, never twice.
    let events = world.topology.events();
    for window in 1..=3u32 {
        let panes: Vec<PaneId> = events
            .iter()
            .filter_map(|e| match e {
                TopologyEvent::Window(w) if w.window == WindowId(window) => Some(w.pane),
                _ => None,
            })
            .collect();
        assert!(
            panes.windows(2).all(|pair| pair[0] != pair[1]),
            "{moves:?}: window {window} told twice in a row: {panes:?}"
        );
    }
    if existing.contains(&3) {
        assert!(
            events
                .iter()
                .any(|e| matches!(e, TopologyEvent::Window(w) if w.window == WindowId(3))),
            "{moves:?}: window 3 never published"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_ordering_of_create_swap_close_and_listings_tracks_and_publishes_each_window_once() {
    let mut frontier: Vec<Vec<Life3>> = vec![vec![]];
    for _ in 0..4 {
        let mut next = Vec::new();
        for prefix in &frontier {
            for mv in LIFE3 {
                let mut sequence = prefix.clone();
                sequence.push(mv);
                run_life3(&sequence).await;
                next.push(sequence);
            }
        }
        frontier = next;
    }
}

/// Another client gives window `window` these panes, `active` the pane the
/// host lists for it. A single pane is a window that is not split.
fn set_host_panes(world: &World, window: u32, panes: &[u32], active: u32) {
    let mut state = world.tmux.state();
    let at = state
        .windows
        .iter()
        .position(|w| w.starts_with(&format!("@{window} ")))
        .unwrap();
    let mut parts: Vec<String> = state.windows[at].split(' ').map(str::to_owned).collect();
    parts[1] = format!("%{active}");
    parts[2] = panes.len().to_string();
    state.windows[at] = parts.join(" ");
    if panes.len() > 1 {
        state.split.insert(window, panes.to_vec());
    } else {
        state.split.remove(&window);
    }
}

fn splits_told(world: &World, window: u32) -> Vec<(Vec<PaneId>, PaneId)> {
    world
        .topology
        .events()
        .iter()
        .filter_map(|e| match e {
            TopologyEvent::WindowSplit {
                window: w,
                panes,
                shown,
            } if *w == WindowId(window) => Some((panes.clone(), *shown)),
            _ => None,
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_split_window_keeps_its_pane_and_is_told_once_whatever_relists_it() {
    let world = windows_world(2);
    let control = world.open().await.unwrap().control;
    let shown = visible(&world, control, 2).await;
    // Another client splits window 1: pane 5 is new and active, pane 1 stays.
    set_host_panes(&world, 1, &[1, 5], 5);
    world.tmux.emit(b"%window-add @2\n").await;
    until("the split is told", || !splits_told(&world, 1).is_empty()).await;
    // A second listing, and a layout notification that still holds pane 1.
    world.tmux.emit(b"%window-add @2\n").await;
    world
        .tmux
        .emit(b"%layout-change @1 b25f,100x30,0,0{50x30,0,0,1,49x30,51,0,5} b25f,100x30,0,0,1 *\n")
        .await;
    let _ = world.tmuxes.resolve_window(control, WindowId(2)).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(
        splits_told(&world, 1),
        vec![(vec![PaneId(1), PaneId(5)], PaneId(1))]
    );
    // The pane the view had stays attached and gets the keys; nothing was
    // replaced.
    assert!(lock(&shown[0].1.exits).is_empty());
    assert_eq!(told_times(&world, 1, 5), 0);
    world
        .sessions
        .write(shown[0].0, "still1".into())
        .await
        .unwrap();
    until("the keys reach pane 1", || {
        world
            .tmux
            .state()
            .keys
            .get(&1)
            .is_some_and(|k| k.ends_with(b"still1"))
    })
    .await;
    assert!(!world.tmux.state().keys.contains_key(&5));
    // The window holds one pane again, and a later split is told again.
    set_host_panes(&world, 1, &[1], 1);
    world.tmux.emit(b"%window-add @2\n").await;
    let _ = world.tmuxes.resolve_window(control, WindowId(2)).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    set_host_panes(&world, 1, &[1, 6], 6);
    world.tmux.emit(b"%window-add @2\n").await;
    until("the second split is told", || {
        splits_told(&world, 1).len() == 2
    })
    .await;
    assert!(lock(&shown[0].1.exits).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_window_whose_pane_is_gone_from_a_split_is_replaced_as_before() {
    let world = windows_world(2);
    let control = world.open().await.unwrap().control;
    let shown = visible(&world, control, 2).await;
    // Pane 1 is gone from window 1, which holds panes 6 and 7 now.
    set_host_panes(&world, 1, &[6, 7], 6);
    world.tmux.emit(b"%window-add @2\n").await;
    until("window 1 is told pane 6", || told_times(&world, 1, 6) == 1).await;
    until("the old session ends", || {
        !lock(&shown[0].1.exits).is_empty()
    })
    .await;
    assert_eq!(splits_told(&world, 1), vec![]);
}

/// An attach of a window the tracking dropped waits for tmux's answer about
/// the window, and the client is retired before it resumes: it registers no
/// pane, takes no slot, and fails as the client's end.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_attach_resuming_after_the_client_was_retired_registers_nothing() {
    let before = alive_tasks();
    let lines = many_windows(400);
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    let world = Arc::new(world("3.4", &refs));
    let opened = full_with_the_oldest_extra(&world).await;
    let control = opened.control;
    page_load(&world, control).await;
    let client = Arc::clone(&lock(&world.tmuxes.controls)[&control]);
    assert!(!lock(&client.windows).contains_key(&WindowId(300)));
    let slots = world.sessions.open_count();
    let weak = Arc::downgrade(&world);
    install_hook(&world, move |step| {
        let weak = weak.clone();
        Box::pin(async move {
            // The lookup answered; the user detaches before the attach goes on.
            if step == HandoffStep::AfterList
                && let Some(world) = weak.upgrade()
            {
                world.tmuxes.retire(control);
            }
        })
    });
    let result = world
        .tmuxes
        .attach_pane(
            control,
            PaneId(300),
            TerminalSize::default(),
            Sink::default(),
        )
        .await;
    assert!(matches!(result, Err(TmuxError::Ended)), "{result:?}");
    assert!(!lock(&client.panes).contains_key(&PaneId(300)));
    assert!(!lock(&client.windows).contains_key(&WindowId(300)));
    assert_eq!(world.sessions.open_count(), slots);
    *lock(&world.tmuxes.handoff_hook) = None;
    drop(client);
    drop(world);
    until("no task is left", || alive_tasks() <= before).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_split_window_whose_old_pane_moved_to_a_new_window_ends_that_showing_first() {
    let world = windows_world(2);
    let control = world.open().await.unwrap().control;
    let shown = visible(&world, control, 2).await;
    {
        let mut state = world.tmux.state();
        state.screens.insert(5, vec!["screen of 5".to_owned()]);
        state.screens.insert(6, vec!["screen of 6".to_owned()]);
    }
    // Window 1 is split into panes 5 and 6, and its old pane 1 moved to the new
    // window 3, before any listing is answered.
    set_host_panes(&world, 1, &[5, 6], 5);
    world.tmux.state().windows.push("@3 %1 1 w3".to_owned());
    world.tmux.emit(b"%window-add @3\n").await;
    until("window 3 is told pane 1", || told_times(&world, 3, 1) == 1).await;
    // Window 1's showing of pane 1 ended, and it was told the pane it has.
    until("window 1's old showing ends", || {
        !lock(&shown[0].1.exits).is_empty()
    })
    .await;
    until("window 1 is told pane 5", || told_times(&world, 1, 5) == 1).await;
    // Nothing of pane 1 is shown under window 1: its output goes to window 3.
    world.tmux.emit(b"%output %1 owned-by-3\n").await;
    let (id, sink) = attach_told(&world, control, 3, PaneId(1)).await.unwrap();
    until("window 3 shows pane 1", || {
        sink.text().contains("screen of 1")
    })
    .await;
    world.tmux.emit(b"%output %1 more-for-3\n").await;
    until("its output flows", || sink.text().contains("more-for-3")).await;
    assert!(!shown[0].1.text().contains("more-for-3"));
    world.sessions.write(id, "in3".into()).await.unwrap();
    until("its keys reach pane 1", || {
        world
            .tmux
            .state()
            .keys
            .get(&1)
            .is_some_and(|k| k.ends_with(b"in3"))
    })
    .await;
    // Window 1 shows its own pane now, and its guarded keys pass.
    let (first, again) = attach_told(&world, control, 1, PaneId(5)).await.unwrap();
    until("window 1 shows pane 5", || {
        again.text().contains("screen of 5")
    })
    .await;
    world.sessions.write(first, "in1".into()).await.unwrap();
    until("its keys reach pane 5", || {
        world
            .tmux
            .state()
            .keys
            .get(&5)
            .is_some_and(|k| k.ends_with(b"in1"))
    })
    .await;
    assert!(lock(&sink.exits).is_empty());
    assert!(
        executed(&world, "keys")
            .iter()
            .all(|(_, w)| w == "@3" || w == "@1")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_split_is_told_from_its_layout_change_alone() {
    let world = windows_world(2);
    let control = world.open().await.unwrap().control;
    let shown = visible(&world, control, 2).await;
    set_host_panes(&world, 1, &[1, 5], 5);
    // Only the layout notification comes: no window is added, nothing relists.
    let layout = b"%layout-change @1 b25f,100x30,0,0{50x30,0,0,1,49x30,51,0,5} b25f,100x30,0,0{50x30,0,0,1,49x30,51,0,5} *\n";
    world.tmux.emit(layout).await;
    until("the split is told", || !splits_told(&world, 1).is_empty()).await;
    // The same layout again (a resize) tells nothing more.
    world.tmux.emit(layout).await;
    let _ = world.tmuxes.resolve_window(control, WindowId(2)).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(
        splits_told(&world, 1),
        vec![(vec![PaneId(1), PaneId(5)], PaneId(1))]
    );
    assert!(lock(&shown[0].1.exits).is_empty());
    assert_eq!(told_times(&world, 1, 5), 0);
    // A window whose layout holds one pane tells nothing.
    world
        .tmux
        .emit(b"%layout-change @2 b25f,100x30,0,0,2 b25f,100x30,0,0,2 *\n")
        .await;
    let _ = world.tmuxes.resolve_window(control, WindowId(2)).await;
    assert_eq!(splits_told(&world, 2), vec![]);
}

fn unsplits_told(world: &World, window: u32) -> usize {
    world
        .topology
        .events()
        .iter()
        .filter(
            |e| matches!(e, TopologyEvent::WindowUnsplit { window: w } if *w == WindowId(window)),
        )
        .count()
}

/// The layout notice of window 1 with two panes (`1` and `5`) or with one.
fn layout_of_one(panes: u32) -> Vec<u8> {
    if panes > 1 {
        b"%layout-change @1 b25f,100x30,0,0{50x30,0,0,1,49x30,51,0,5} b25f,100x30,0,0{50x30,0,0,1,49x30,51,0,5} *\n".to_vec()
    } else {
        b"%layout-change @1 b25f,100x30,0,0,1 b25f,100x30,0,0,1 *\n".to_vec()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_second_split_is_told_after_the_window_held_one_pane_again_by_layouts_alone() {
    for count in [1u32, 3] {
        let world = windows_world(count);
        let control = world.open().await.unwrap().control;
        let _shown = visible(&world, control, count).await;
        for round in 1..=3usize {
            // Split, then collapse, with the layout notices alone.
            set_host_panes(&world, 1, &[1, 5], 1);
            world.tmux.emit(&layout_of_one(2)).await;
            until(&format!("{count} windows: split {round} told"), || {
                splits_told(&world, 1).len() == round
            })
            .await;
            set_host_panes(&world, 1, &[1], 1);
            world.tmux.emit(&layout_of_one(1)).await;
            until(&format!("{count} windows: collapse {round} told"), || {
                unsplits_told(&world, 1) == round
            })
            .await;
        }
        // A collapse of a window never told split tells nothing.
        world.tmux.emit(&layout_of_one(1)).await;
        let _ = world.tmuxes.resolve_window(control, WindowId(1)).await;
        assert_eq!(unsplits_told(&world, 1), 3);
        assert_eq!(told_times(&world, 1, 5), 0);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pane_listing_that_raced_a_collapse_does_not_tell_a_split() {
    let world = windows_world(1);
    let control = world.open().await.unwrap().control;
    let _shown = visible(&world, control, 1).await;
    // The split's listing of panes waits, and the window collapses meanwhile.
    set_host_panes(&world, 1, &[1, 5], 1);
    world.tmux.state().hold_list_panes = true;
    world.tmux.emit(&layout_of_one(2)).await;
    until("the listing is asked for", || {
        world
            .tmux
            .state()
            .commands
            .iter()
            .any(|c| c.starts_with("list-panes"))
    })
    .await;
    world.tmux.emit(&layout_of_one(1)).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    // Its late answer still names two panes: out of date, so nothing is told.
    world.tmux.state().release.notify_one();
    let _ = world.tmuxes.resolve_window(control, WindowId(1)).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(splits_told(&world, 1), vec![]);
    // A real split after it is told, once, and a collapse clears it.
    set_host_panes(&world, 1, &[1, 5], 1);
    world.tmux.emit(&layout_of_one(2)).await;
    until("the second split is told", || {
        splits_told(&world, 1).len() == 1
    })
    .await;
    set_host_panes(&world, 1, &[1], 1);
    world.tmux.emit(&layout_of_one(1)).await;
    until("and cleared", || unsplits_told(&world, 1) == 1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_split_that_comes_while_the_windows_are_tracked_is_not_lost_at_start() {
    let world = windows_world(2);
    world.tmux.state().split_after_listing = Some(1);
    // The layout notice of that split would find no tracked window: the client
    // looks once more before it starts, and does not start on a split session.
    let opened = world.open().await;
    assert!(matches!(opened, Err(TmuxError::Split)), "{opened:?}");
}

/// A pane the launch wrapper tagged keeps its tag wherever tmux moves it, and
/// the session it lands in has no marker of its own. Every pane a control
/// client registers is read for its tag, so the pane is an agent's, and the
/// fill refuses it, both when it offers and when the command types: a pane
/// that is in the session when the client attaches, and one that joins an
/// attached session later. A plain pane stays plain.
#[tokio::test]
async fn a_pane_with_a_launch_tag_is_an_agent_s_wherever_it_sits_and_a_plain_one_is_not() {
    use crate::FillError;
    let world = world("3.4", &["@1 %1 1 shell", "@2 %2 1 moved"]);
    world.tmux.state().tagged.insert(2);
    let opened = world.open().await.unwrap();
    let control = opened.control;
    let fill = crate::fill::tests::fill_over(Arc::clone(&world.sessions)).await;
    let attach = |window: u32, pane: u32| {
        world.tmuxes.attach_window(
            control,
            WindowId(window),
            PaneId(pane),
            TerminalSize::default(),
            Sink::default(),
        )
    };

    let plain = attach(1, 1).await.unwrap();
    assert!(!world.sessions.meta(plain).unwrap().agent);
    // Not an agent's: whatever else the fill says, it is not that.
    assert!(!matches!(
        fill.offer(plain).await,
        Err(FillError::AgentPane)
    ));
    assert!(!matches!(
        fill.type_password(plain, 0).await,
        Err(FillError::AgentPane)
    ));

    let moved = attach(2, 2).await.unwrap();
    assert!(world.sessions.meta(moved).unwrap().agent);
    assert!(matches!(fill.offer(moved).await, Err(FillError::AgentPane)));
    assert!(matches!(
        fill.type_password(moved, 0).await,
        Err(FillError::AgentPane)
    ));

    // A tagged pane joins the attached session after the attach: a window the
    // client lists now. It is read at its own registration.
    {
        let mut state = world.tmux.state();
        state.windows.push("@3 %3 1 joined".to_owned());
        state.windows.push("@4 %4 1 plain".to_owned());
        state.tagged.insert(3);
    }
    for (window, pane, agent) in [(3, 3, true), (4, 4, false)] {
        let found = world
            .tmuxes
            .resolve_window(control, WindowId(window))
            .await
            .unwrap();
        assert_eq!(found.pane, PaneId(pane));
        let id = attach(window, pane).await.unwrap();
        assert_eq!(world.sessions.meta(id).unwrap().agent, agent, "%{pane}");
        assert_eq!(
            matches!(fill.offer(id).await, Err(FillError::AgentPane)),
            agent
        );
        assert_eq!(
            matches!(fill.type_password(id, 0).await, Err(FillError::AgentPane)),
            agent
        );
        world.sessions.close(id).unwrap();
    }

    // A pane no listing said anything of is asked: a tag in the reply is a tag,
    // and a reply that cannot be read does not show the pane to be plain.
    let known = Arc::clone(&lock(&world.tmuxes.controls)[&control]);
    world.sessions.close(plain).unwrap();
    lock(&known.tags).clear();
    let asked = attach(1, 1).await.unwrap();
    assert!(!world.sessions.meta(asked).unwrap().agent);
    world.sessions.close(asked).unwrap();
    lock(&known.tags).clear();
    world.tmux.state().tagged.insert(1);
    // The cache is empty, so the pane is asked, and the fake says tagged.
    let asked = attach(1, 1).await.unwrap();
    assert!(world.sessions.meta(asked).unwrap().agent);
    world.sessions.close(asked).unwrap();
    lock(&known.tags).clear();
    world.tmux.state().tag_unreadable = true;
    let unknown = attach(1, 1).await.unwrap();
    assert!(world.sessions.meta(unknown).unwrap().agent);
    world.sessions.close(unknown).unwrap();
    world.sessions.close(moved).unwrap();
}

/// A control client says what a pane's tag names only when the tag is a key and
/// the pid of the pane's own process, and the client knows its session.
#[tokio::test]
async fn a_pane_s_launch_tag_is_read_as_a_key_and_the_pane_s_own_pid_or_not_at_all() {
    use tauminus_domain::agent_launch::LaunchToken;
    use tauminus_domain::{HostId, LaunchPane, RuntimeId, RuntimeInstance};
    let world = world("3.4", &["@1 %1 1 shell", "@2 %2 1 moved"]);
    let opened = world.open().await.unwrap();
    let control = opened.control;
    let key = SessionKey::new(
        HostRef::Saved(HostId::parse("db").unwrap()),
        RuntimeInstance::tmux(4242, 1_700_000_000),
        RuntimeId::parse("$1").unwrap(),
    );
    let launch = "fedcba9876543210fedcba9876543210";
    let reply = |text: &str| {
        world.tmux.state().launch_replies.insert(2, text.to_owned());
    };

    // The client does not know its session yet: nothing is named.
    reply(&format!("{launch}4242 4242"));
    assert_eq!(world.tmuxes.pane_launch(control, PaneId(2)).await, None);
    world.tmuxes.set_server(control, key.clone());

    let named = world.tmuxes.pane_launch(control, PaneId(2)).await.unwrap();
    assert_eq!(named.server, key);
    assert_eq!(named.agent, LaunchToken::parse(launch).unwrap());
    assert_eq!(
        named.pane,
        LaunchPane {
            id: PaneId(2),
            pid: 4242
        }
    );
    // Not named: a pid that is not the pane's process, no tag, a tag that is not
    // a key and a pid, a reply that is not one line of the shape.
    for bad in [
        format!("{launch}77 4242"),
        " 4242".to_owned(),
        "zz 4242".to_owned(),
        format!("{launch} 4242"),
        "what".to_owned(),
    ] {
        reply(&bad);
        assert_eq!(
            world.tmuxes.pane_launch(control, PaneId(2)).await,
            None,
            "{bad:?}"
        );
    }
}

/// Admits an interrupt to `id` the way the agent gate does and says whether
/// its first write started or it was skipped as busy.
fn admit_interrupt(world: &World, id: SessionId) -> oneshot::Receiver<&'static str> {
    let permit = world.sessions.try_reserve_input(id).unwrap().unwrap();
    let (tell, verdict) = oneshot::channel();
    let mut tell = Some(tell);
    assert!(
        world
            .sessions
            .admit_text(
                id,
                permit,
                "\u{3}".into(),
                true,
                (
                    Box::new(move |start| {
                        let started = start() == std::task::Poll::Ready(true);
                        tell.take()
                            .unwrap()
                            .send(if started { "sent" } else { "busy" })
                            .unwrap();
                        started
                    }),
                    Box::new(|_| {})
                )
            )
            .unwrap()
    );
    verdict
}

fn interrupted(world: &World, pane: u32) -> bool {
    world
        .tmux
        .state()
        .keys
        .get(&pane)
        .is_some_and(|keys| keys.contains(&3))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_interrupt_behind_an_unanswered_line_of_the_client_is_skipped_as_busy() {
    let world = world("3.4", &["@1 %1 1 a", "@2 %2 1 b"]);
    let opened = world.open().await.unwrap();
    let sink = Sink::default();
    let id = world
        .tmuxes
        .attach_pane(
            opened.control,
            PaneId(1),
            TerminalSize::new(100, 30).unwrap(),
            sink.clone(),
        )
        .await
        .unwrap();
    until("pane confirmed", || !sink.text().is_empty()).await;
    // Another pane's capture is out with its reply held: the client's shared
    // writer has a line in front of anything written now.
    world.tmux.state().hold_capture = true;
    let _other = world
        .tmuxes
        .attach_pane(
            opened.control,
            PaneId(2),
            TerminalSize::default(),
            Sink::default(),
        )
        .await
        .unwrap();
    until("the capture reached tmux", || {
        world
            .tmux
            .commands()
            .iter()
            .any(|c| c.starts_with("capture-pane") && c.contains("%2"))
    })
    .await;
    assert_eq!(admit_interrupt(&world, id).await.unwrap(), "busy");
    let release = Arc::clone(&world.tmux.state().release);
    release.notify_one();
    let control = world.tmuxes.control(opened.control).unwrap();
    assert_eq!(control.ask(TmuxCommand::Version).await.unwrap(), ["3.4"]);
    assert!(!interrupted(&world, 1));
    // With nothing in front of it, the interrupt goes out.
    assert_eq!(admit_interrupt(&world, id).await.unwrap(), "sent");
    until("the interrupt", || interrupted(&world, 1)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_interrupt_to_a_pane_not_yet_confirmed_is_skipped_as_busy() {
    let world = world("3.4", &["@1 %1 1 a"]);
    let opened = world.open().await.unwrap();
    world.tmux.state().hold_capture = true;
    let id = world
        .tmuxes
        .attach_pane(
            opened.control,
            PaneId(1),
            TerminalSize::default(),
            Sink::default(),
        )
        .await
        .unwrap();
    assert_eq!(admit_interrupt(&world, id).await.unwrap(), "busy");
    let release = Arc::clone(&world.tmux.state().release);
    release.notify_one();
    let control = world.tmuxes.control(opened.control).unwrap();
    assert_eq!(control.ask(TmuxCommand::Version).await.unwrap(), ["3.4"]);
    assert!(!interrupted(&world, 1));
}
