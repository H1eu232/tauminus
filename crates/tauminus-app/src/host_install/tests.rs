// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The install flow against a scripted host: facts, steps and probe groups answer from tables,
//! and every request is recorded.

use super::*;
use crate::ports::{ExecRequest, ExecSink, HostExec};
use crate::preflight::{HostBindings, InventoryStore};
use crate::state::StateError;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use tauminus_domain::HostId;
use tokio::sync::Notify;

mod alpine;
mod dependencies_test;
mod flow;
mod homebrew;
mod matrix;
mod model;
mod orders;
mod records;
mod runs;
mod stopping;

const FACTS_APT_USER: &str = "uid\t1000\t\nuser\tdeploy\t\nos\tLinux\t\nmanager\tapt-get\t/usr/bin/apt-get\ntool\tsudo\t/usr/bin/sudo\ntool\tenv\t/usr/bin/env\ntool\tsh\t/usr/bin/bash\ntool\tps\t/usr/bin/ps\ntool\tawk\t/usr/bin/mawk\ntool\tid\t/usr/bin/id\ntool\tmkfifo\t/usr/bin/mkfifo\ntool\trm\t/usr/bin/rm\npathdirs\t/usr/bin:/bin:/usr/sbin:/sbin\t\ntool\ttrue\t/usr/bin/true\nsudo\tyes\t\n";
const TMUX_34: &str = "found\ttmux\t/usr/bin/tmux\ttmux 3.4\u{1f}0\u{1f}\tunknown\tno\n";

/// What a scripted step does.
#[derive(Clone)]
enum Reply {
    Exit(i32, &'static str),
    /// This many bytes of output in chunks, then this exit code.
    Big(usize, i32),
    Lost,
    /// The link drops after the command was sent and before its pid marker arrived.
    LostUnmarked,
    /// The channel closed with no exit report from the server: what the adapter returns for it.
    ClosedWithoutExit,
    Hang,
    /// Prints this text, then runs until it is stopped.
    SayThenHang(&'static str),
    /// Waits for the gate, then exits 0.
    Gate(Arc<Notify>),
    SpawnFails,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Seen {
    Facts,
    Idle,
    /// The no-op check a plan makes to prove its recovery can run.
    Dry,
    Probe(String),
    Step(Vec<String>),
}

type StepTable = Arc<dyn Fn(&[String]) -> Reply + Send + Sync>;

struct Host {
    server: Mutex<String>,
    facts: Mutex<String>,
    runtimes: Mutex<Result<String, ExecError>>,
    steps: Mutex<StepTable>,
    seen: Mutex<Vec<Seen>>,
    requests: Mutex<Vec<ExecRequest>>,
    /// What the check for a running package manager answers, in order; `idle` when empty.
    idle: Mutex<VecDeque<&'static str>>,
    /// Runs while the facts probe is answered, as an edit that lands during the read.
    on_facts: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// The fake spawns the command before it looks at a stop request, as the local adapter does.
    spawn_first: AtomicBool,
    /// The fake reports a stop as confirmed, as an adapter that saw the exit does.
    confirm_stops: AtomicBool,
    /// While set, the runtimes probe of a check waits for this gate once it has started, and
    /// `probing` is told: a check that is in the middle of sampling the host.
    probe_gate: Mutex<Option<Arc<Notify>>>,
    probing: Notify,
    /// While set, the facts read waits for this gate once it has started, and `reading_facts` is
    /// told: a confirmation in the middle of reading the host again.
    facts_gate: Mutex<Option<Arc<Notify>>>,
    reading_facts: Notify,
    /// Runs while the check for a running package manager is answered.
    on_idle: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// Runs while the runtimes group of a check is answered.
    on_runtimes: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// While set, a stoppable call waits for this gate before its dispatch check, as an SSH
    /// adapter waits for a channel to open. `opening` is told when a call starts to wait.
    open_gate: Mutex<Option<Arc<Notify>>>,
    opening: Notify,
    /// Each step prints its pid marker first, as the step script does. Off, a step says nothing of
    /// its pid: a link that dropped, or a banner, before the marker.
    marker: AtomicBool,
    next_pid: std::sync::atomic::AtomicU32,
    /// The exit code of a step that waits on a gate, once it is released.
    gate_exit: std::sync::atomic::AtomicI32,
    /// A step that waits on a gate loses its link when it is released.
    gate_lost: AtomicBool,
    /// Stoppable calls that the dispatch check refused: the channel was closed, nothing sent.
    refused: AtomicUsize,
    /// The tokens of the steps the host was asked to run, in order.
    tokens: Mutex<Vec<String>>,
    /// The steps whose process is still on the host: its shell, with the token in its command
    /// line. A step that exits is taken out; one whose link dropped or that was stopped stays,
    /// when `survive` is set.
    live: Mutex<std::collections::HashSet<String>>,
    /// A step the client lost keeps running on the host, as a real one does.
    survive: AtomicBool,
    /// The check cannot see the process list: the answer is `unknown`.
    blind: AtomicBool,
    /// Before each step the connection prints a marker-shaped line that carries no step token.
    forge: AtomicBool,
    /// The command line each step's shell has on the host, by token, as `ps` shows it.
    lines: Mutex<HashMap<String, String>>,
    /// A `ps` that cuts every command line at 2048 bytes, as a `BusyBox` one does.
    truncates: AtomicBool,
    /// `sudo -n` asks for a password: a check that goes through it gets no answer.
    sudo_ok: AtomicBool,
    /// The dry check of a plan's recovery does not come back with its frame: a program of the
    /// check does not run.
    dry_fails: AtomicBool,
    /// An installer that runs as root outlives the shell above it. Only a check that goes through
    /// `sudo` sees it: the host hides root's processes from the account.
    root_child: AtomicBool,
}

/// The script a request carries: a step's in its environment, a stop check's as the word after
/// `tauminus-probe`.
fn carried_script(request: &ExecRequest) -> Option<String> {
    request
        .env
        .iter()
        .find(|(name, _)| name == commands::SCRIPT_VAR)
        .map(|(_, value)| value.clone())
        .or_else(|| {
            let at = request.argv.iter().position(|w| w == "tauminus-probe")?;
            request.argv.get(at + 1).cloned()
        })
}

/// The words of a step request after its `$0` (`tauminus-step-<token>`): the plan's own words.
pub(super) fn step_words(request: &ExecRequest) -> &[String] {
    request
        .argv
        .iter()
        .position(|w| w.starts_with(commands::STEP_NAME))
        .map_or(&[][..], |at| &request.argv[at + 1..])
}

/// Whether a request is a check for a running installer.
fn is_idle_request(request: &ExecRequest) -> bool {
    Host::classify_quiet(request) == Some(Seen::Idle)
}

/// A reply cut at `cap` bytes and flagged truncated, as the adapters cut one. A streamed call keeps
/// no output.
fn cut(code: i32, text: &str, cap: usize, streamed: bool) -> ExecOutput {
    let bytes = text.as_bytes();
    ExecOutput {
        code: Some(code),
        post_pin_error: None,
        stderr: Vec::new(),
        stopped_at_cap: !streamed && bytes.len() > cap,
        stdout: if streamed {
            Vec::new()
        } else {
            bytes[..bytes.len().min(cap)].to_vec()
        },
        truncated: !streamed && bytes.len() > cap,
    }
}

impl Host {
    fn new(facts: &str) -> Arc<Self> {
        Arc::new(Self {
            server: Mutex::new("3.3a\n".into()),
            facts: Mutex::new(facts.to_owned()),
            runtimes: Mutex::new(Ok(String::new())),
            steps: Mutex::new(Arc::new(|_| Reply::Exit(0, "ok\n"))),
            seen: Mutex::new(Vec::new()),
            requests: Mutex::new(Vec::new()),
            idle: Mutex::default(),
            on_facts: Mutex::new(None),
            on_runtimes: Mutex::new(None),
            on_idle: Mutex::new(None),
            probe_gate: Mutex::new(None),
            probing: Notify::new(),
            facts_gate: Mutex::new(None),
            reading_facts: Notify::new(),
            spawn_first: AtomicBool::new(false),
            confirm_stops: AtomicBool::new(false),
            open_gate: Mutex::new(None),
            opening: Notify::new(),
            marker: AtomicBool::new(true),
            next_pid: std::sync::atomic::AtomicU32::new(1000),
            gate_exit: std::sync::atomic::AtomicI32::new(0),
            gate_lost: AtomicBool::new(false),
            refused: AtomicUsize::new(0),
            tokens: Mutex::default(),
            live: Mutex::default(),
            survive: AtomicBool::new(false),
            blind: AtomicBool::new(false),
            forge: AtomicBool::new(false),
            lines: Mutex::default(),
            truncates: AtomicBool::new(false),
            sudo_ok: AtomicBool::new(true),
            root_child: AtomicBool::new(false),
            dry_fails: AtomicBool::new(false),
        })
    }

    fn set_facts(&self, facts: &str) {
        *locked(&self.facts) = facts.to_owned();
    }

    fn set_runtimes(&self, reply: Result<&str, ExecError>) {
        *locked(&self.runtimes) = reply.map(str::to_owned);
    }

    fn during_facts(&self, hook: impl Fn() + Send + Sync + 'static) {
        *locked(&self.on_facts) = Some(Arc::new(hook));
    }

    fn during_idle(&self, hook: impl Fn() + Send + Sync + 'static) {
        *locked(&self.on_idle) = Some(Arc::new(hook));
    }

    fn during_runtimes(&self, hook: impl Fn() + Send + Sync + 'static) {
        *locked(&self.on_runtimes) = Some(Arc::new(hook));
    }

    /// The processes of every step the host was asked to run have ended.
    fn end_steps(&self) {
        locked(&self.live).clear();
    }

    /// Whether a `ps` of the host shows the step's token to a check: its shell is there, and the
    /// token is whole within the reach of the check on the line `ps` prints (cut at 2048 bytes when
    /// the `ps` does that).
    fn token_visible(&self, token: &str) -> bool {
        if !locked(&self.live).contains(token) {
            return false;
        }
        let lines = locked(&self.lines);
        let Some(line) = lines.get(token) else {
            return false;
        };
        let shown = if self.truncates.load(Ordering::SeqCst) {
            &line[..line.len().min(2048)]
        } else {
            line.as_str()
        };
        let needle = format!("{}{token}", commands::STEP_NAME);
        shown
            .find(&needle)
            .is_some_and(|at| at + needle.len() <= facts::TOKEN_REACH)
    }

    fn step_tokens(&self) -> Vec<String> {
        locked(&self.tokens).clone()
    }

    fn answer_idle(&self, replies: &[&'static str]) {
        *locked(&self.idle) = replies.iter().copied().collect();
    }

    fn on_step(&self, table: impl Fn(&[String]) -> Reply + Send + Sync + 'static) {
        *locked(&self.steps) = Arc::new(table);
    }

    fn steps_run(&self) -> Vec<Vec<String>> {
        locked(&self.seen)
            .iter()
            .filter_map(|s| match s {
                Seen::Step(words) => Some(words.clone()),
                _ => None,
            })
            .collect()
    }

    fn idle_checks(&self) -> usize {
        locked(&self.seen)
            .iter()
            .filter(|s| matches!(s, Seen::Idle))
            .count()
    }

    fn probes_run(&self) -> usize {
        locked(&self.seen)
            .iter()
            .filter(|s| matches!(s, Seen::Probe(_)))
            .count()
    }

    fn group_output(&self, group: &str) -> Result<String, ExecError> {
        match group {
            "os" => Ok("found\tLinux\tx86_64\t6.12\tunknown\tno\n".to_owned()),
            "access" => Ok("found\tdeploy\t1000\t\tunknown\tno\n".to_owned()),
            "runtimes" => {
                let hook = locked(&self.on_runtimes).clone();
                if let Some(hook) = hook {
                    hook();
                }
                locked(&self.runtimes).clone()
            }
            _ => Ok(String::new()),
        }
    }

    fn classify_quiet(request: &ExecRequest) -> Option<Seen> {
        let carried = carried_script(request)?;
        let is_check = carried == crate::preflight::payload(&facts::idle_script(true))
            || carried == crate::preflight::payload(&facts::idle_script(false));
        let at = request.argv.iter().position(|w| w == "tauminus-probe")?;
        let dry = request.argv.get(at + 9).map(String::as_str) == Some("dry");
        is_check.then_some(if dry { Seen::Dry } else { Seen::Idle })
    }

    fn classify(request: &ExecRequest) -> Seen {
        if request.argv == crate::host_access::server_version_request().argv {
            return Seen::Probe("server-version".into());
        }
        let script = request.argv.get(2).map_or("", String::as_str);
        if request.argv.iter().any(|w| *w == facts::script()) {
            return Seen::Facts;
        }
        if let Some(carried) = carried_script(request) {
            if carried == crate::preflight::payload(&facts::idle_script(true))
                || carried == crate::preflight::payload(&facts::idle_script(false))
            {
                return Self::classify_quiet(request).unwrap_or(Seen::Idle);
            }
            if carried == crate::preflight::payload(commands::STEP_SCRIPT)
                || carried == crate::preflight::payload(&commands::step_script(StepRole::Install))
            {
                return Seen::Step(step_words(request).to_vec());
            }
        }
        for group in crate::preflight::probe_groups() {
            if crate::preflight::probe_argv(OsFamily::Posix, group, None).get(2)
                == Some(&script.to_owned())
            {
                return Seen::Probe(group.to_owned());
            }
        }
        panic!("a request no test expects: {:?}", request.argv);
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one fake host answers every kind of request, in one match"
    )]
    async fn answer(
        &self,
        request: ExecRequest,
        sink: Option<ExecSink<'_>>,
    ) -> Result<ExecOutput, ExecError> {
        let seen = Self::classify(&request);
        // The words of a check start at `tauminus-probe`: the script, the paths of `ps`,
        // `awk` and `id`, the token, the programs, the two halves of the step token and the mode.
        // A check through `sudo` has the same words behind the sudo ones.
        let at = request.argv.iter().position(|w| w == "tauminus-probe");
        let word = |n: usize| at.and_then(|at| request.argv.get(at + n)).cloned();
        let token = match Self::classify_quiet(&request) {
            Some(Seen::Idle | Seen::Dry) => word(5).unwrap_or_default(),
            Some(_) => step_words(&request).first().cloned().unwrap_or_default(),
            None => request.argv.last().cloned().unwrap_or_default(),
        };
        // The step token of an idle check, joined from its two halves as the script does.
        let step_looked_for = format!(
            "{}{}",
            word(7).unwrap_or_default(),
            word(8).unwrap_or_default()
        );
        let elevated = request
            .argv
            .first()
            .is_some_and(|w| w.rsplit('/').next() == Some("sudo"));
        // The token of a step is the `$0` of its shell.
        let step_token = request
            .argv
            .iter()
            .find_map(|name| name.strip_prefix(commands::STEP_NAME))
            .unwrap_or_default()
            .to_owned();
        locked(&self.seen).push(seen.clone());
        let cap = request.max_output;
        let request_line = request.argv.join(" ");
        locked(&self.requests).push(request);
        // The limit is enforced as the adapters enforce it: what is past it is dropped and the
        // output is flagged truncated.
        let done = |code: i32, text: &str| cut(code, text, cap, sink.is_some());
        let emit = |text: &[u8]| {
            if let Some(sink) = sink {
                sink(text);
            }
        };
        match seen {
            Seen::Facts => {
                let gate = locked(&self.facts_gate).clone();
                if let Some(gate) = gate {
                    self.reading_facts.notify_one();
                    gate.notified().await;
                }
                let hook = locked(&self.on_facts).clone();
                if let Some(hook) = hook {
                    hook();
                }
                // A login banner before and after, outside the frame the script prints.
                let facts = locked(&self.facts).clone();
                // A host with no `/usr/bin/env` or `/bin/sh`: the launcher itself fails.
                if let Some(code) = facts.strip_prefix("exit:") {
                    return Ok(done(code.parse().unwrap(), ""));
                }
                let framed = format!("tauminus-begin {token}\n{facts}tauminus-end {token}\n");
                let body = format!("Last login: Mon Dec  4 09:30 from 10.0.0.2\n{framed}logout\n");
                Ok(done(0, &body))
            }
            Seen::Dry => {
                // A `sudo -n` that asks for a password runs nothing: no frame at all.
                if elevated && !self.sudo_ok.load(Ordering::SeqCst) {
                    return Ok(done(1, "sudo: a password is required\n"));
                }
                let reply = if self.dry_fails.load(Ordering::SeqCst) {
                    "unknown"
                } else {
                    "ready"
                };
                Ok(done(
                    0,
                    &format!("tauminus-begin {token}\n{reply}\ntauminus-end {token}\n"),
                ))
            }
            Seen::Idle => {
                let hook = locked(&self.on_idle).clone();
                if let Some(hook) = hook {
                    hook();
                }
                // A `sudo -n` that asks for a password runs nothing: no frame at all.
                if elevated && !self.sudo_ok.load(Ordering::SeqCst) {
                    return Ok(done(1, "sudo: a password is required\n"));
                }
                let mut reply = locked(&self.idle).pop_front().unwrap_or("idle");
                // As the script answers: a view that cannot see is unknown, a root installer that
                // only a check through `sudo` can see is unknown to one that does not go through it,
                // a process that carries the step's token is busy, and nothing of it with a good
                // view is idle.
                if !step_looked_for.is_empty() {
                    if self.blind.load(Ordering::SeqCst) {
                        reply = "unknown";
                    } else if self.root_child.load(Ordering::SeqCst) {
                        reply = if elevated { "busy" } else { "unknown" };
                    } else if self.token_visible(&step_looked_for) {
                        reply = "busy";
                    }
                }
                Ok(done(
                    0,
                    &format!(
                        "Last login: Mon Dec  4 09:30 from 10.0.0.2\ntauminus-begin {token}\n{reply}\ntauminus-end {token}\n"
                    ),
                ))
            }
            Seen::Probe(group) => {
                if group == "server-version" {
                    return Ok(done(0, &locked(&self.server)));
                }
                if group == "runtimes" {
                    let gate = locked(&self.probe_gate).clone();
                    if let Some(gate) = gate {
                        self.probing.notify_one();
                        gate.notified().await;
                    }
                }
                self.group_output(&group).map(|text| done(0, &text))
            }
            Seen::Step(words) => {
                let table = Arc::clone(&locked(&self.steps));
                let reply = table(&words);
                locked(&self.tokens).push(step_token.clone());
                locked(&self.lines).insert(step_token.clone(), request_line);
                if self.survive.load(Ordering::SeqCst) {
                    locked(&self.live).insert(step_token.clone());
                }
                // What the connection printed before the step could know its token.
                if self.forge.load(Ordering::SeqCst) {
                    emit(format!("tauminus-marker {} 4242\n", "f".repeat(32)).as_bytes());
                }
                // Every step prints its marker first, unless the link drops before it can.
                if self.marker.load(Ordering::SeqCst) && !matches!(reply, Reply::LostUnmarked) {
                    let pid = self.next_pid.fetch_add(1, Ordering::SeqCst);
                    emit(format!("tauminus-marker {step_token} {pid}\n").as_bytes());
                }
                // A step that ends on its own is gone from the host with its shell.
                let exits = matches!(reply, Reply::Exit(..) | Reply::Big(..) | Reply::SpawnFails);
                if exits {
                    locked(&self.live).remove(&step_token);
                }
                match reply {
                    Reply::Exit(code, text) => {
                        emit(text.as_bytes());
                        Ok(done(code, text))
                    }
                    Reply::Big(total, code) => {
                        emit(b"sudo: a password is required\n");
                        let chunk = vec![b'z'; 8191];
                        let mut sent = 0;
                        while sent < total {
                            emit(&chunk);
                            emit(b"\n");
                            sent += chunk.len() + 1;
                        }
                        Ok(done(code, ""))
                    }
                    Reply::Lost | Reply::LostUnmarked => Err(ExecError::Unreachable("gone".into())),
                    Reply::ClosedWithoutExit => Err(ExecError::Unreachable(
                        "the channel closed without an exit report".into(),
                    )),
                    Reply::Hang => std::future::pending().await,
                    Reply::SayThenHang(text) => {
                        emit(text.as_bytes());
                        std::future::pending().await
                    }
                    Reply::Gate(gate) => {
                        gate.notified().await;
                        if self.gate_lost.load(Ordering::SeqCst) {
                            return Err(ExecError::Unreachable("the link dropped".into()));
                        }
                        locked(&self.live).remove(&step_token);
                        Ok(done(self.gate_exit.load(Ordering::SeqCst), "done\n"))
                    }
                    Reply::SpawnFails => Err(ExecError::Spawn("no such program".into())),
                }
            }
        }
    }
}

impl HostExec for Host {
    fn run<'a>(
        &'a self,
        _: &'a HostRef,
        request: ExecRequest,
    ) -> BoxFuture<'a, Result<ExecOutput, ExecError>> {
        Box::pin(self.answer(request, None))
    }

    fn run_streaming<'a>(
        &'a self,
        _: &'a HostRef,
        request: ExecRequest,
        sink: ExecSink<'a>,
    ) -> BoxFuture<'a, Result<ExecOutput, ExecError>> {
        Box::pin(self.answer(request, Some(sink)))
    }

    fn run_stoppable<'a>(
        &'a self,
        _: &'a HostRef,
        request: ExecRequest,
        sink: ExecSink<'a>,
        stop: crate::ports::StopSignal,
        _escalate: bool,
        dispatch: crate::ports::Dispatch,
    ) -> BoxFuture<'a, Result<crate::ports::Run, ExecError>> {
        Box::pin(async move {
            let gate = locked(&self.open_gate).clone();
            if let Some(gate) = gate {
                self.opening.notify_one();
                gate.notified().await;
            }
            // The dispatch check right before the send, as every adapter makes it.
            if !dispatch().await {
                self.refused.fetch_add(1, Ordering::SeqCst);
                return Ok(crate::ports::Run::NotSent);
            }
            if self.spawn_first.load(Ordering::SeqCst) {
                // The command starts before the stop request is looked at.
                return self
                    .answer(request, Some(sink))
                    .await
                    .map(crate::ports::Run::Finished);
            }
            let mut stop = stop;
            let stopped = async {
                if stop.wait_for(|asked| *asked).await.is_err() {
                    std::future::pending::<()>().await;
                }
            };
            tokio::select! {
                biased;
                () = stopped => Ok(crate::ports::Run::Stopped {
                    confirmed: self.confirm_stops.load(Ordering::SeqCst),
                }),
                done = self.answer(request, Some(sink)) => done.map(crate::ports::Run::Finished),
            }
        })
    }
}

struct Leases {
    host: Arc<Host>,
    binding: Mutex<Binding>,
    live: AtomicBool,
    family: Mutex<OsFamily>,
    taken: AtomicUsize,
}

impl InstallLeases for Leases {
    fn lease<'a>(&'a self, _: &'a HostRef) -> BoxFuture<'a, Result<InstallLease, Refusal>> {
        Box::pin(async {
            self.taken.fetch_add(1, Ordering::SeqCst);
            if !self.live.load(Ordering::SeqCst) {
                return Err(Refusal::NoLiveLink);
            }
            let binding = locked(&self.binding).clone();
            Ok(InstallLease {
                exec: Arc::clone(&self.host) as Arc<dyn HostExec>,
                family: *locked(&self.family),
                endpoint: binding
                    .as_ref()
                    .map_or_else(String::new, |b| format!("ops@{b}.example:22")),
                binding,
            })
        })
    }
}

struct Guard {
    read: Mutex<Result<GuardRead, ()>>,
    hang: AtomicBool,
}

impl InstallGuard for Guard {
    fn read<'a>(&'a self, _: &'a HostRef) -> BoxFuture<'a, Result<GuardRead, ()>> {
        Box::pin(async {
            if self.hang.load(Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
            locked(&self.read).clone()
        })
    }
}

struct TestClock(AtomicU64);

impl Clock for TestClock {
    fn unix_ms(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

#[derive(Default)]
struct Memory {
    inventory: Mutex<HostInventory>,
    on_put: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl Memory {
    fn during_put(&self, hook: impl Fn() + Send + Sync + 'static) {
        *locked(&self.on_put) = Some(Arc::new(hook));
    }
}

impl InventoryStore for Memory {
    fn get<'a>(&'a self, _: &'a HostRef) -> BoxFuture<'a, Result<HostInventory, StateError>> {
        Box::pin(async { Ok(locked(&self.inventory).clone()) })
    }
    fn put<'a>(
        &'a self,
        _: &'a HostRef,
        inventory: &'a HostInventory,
        _: i64,
    ) -> BoxFuture<'a, Result<(), StateError>> {
        Box::pin(async move {
            let hook = locked(&self.on_put).clone();
            if let Some(hook) = hook {
                hook();
            }
            *locked(&self.inventory) = inventory.clone();
            Ok(())
        })
    }
}

struct Bind(
    Mutex<Option<String>>,
    /// Runs while the binding of a host is looked up, as an edit that lands during the await.
    Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
);

impl Bind {
    fn during_lookup(&self, hook: impl Fn() + Send + Sync + 'static) {
        *locked(&self.1) = Some(Arc::new(hook));
    }
}

impl HostBindings for Bind {
    fn current<'a>(&'a self, _: &'a HostRef) -> BoxFuture<'a, Result<Option<String>, String>> {
        Box::pin(async {
            let hook = locked(&self.1).clone();
            if let Some(hook) = hook {
                hook();
            }
            Ok(locked(&self.0).clone())
        })
    }
}

#[derive(Default)]
struct Recorder {
    steps: Mutex<Vec<String>>,
    lines: Mutex<Vec<String>>,
}

impl InstallEvents for Recorder {
    fn step(&self, index: usize, total: usize, command: &str) {
        locked(&self.steps).push(format!("{index}/{total} {command}"));
    }
    fn log(&self, line: &str) {
        locked(&self.lines).push(line.to_owned());
    }
}

/// A write the store refused.
#[derive(Clone)]
pub(super) struct Failure {
    /// It would have created a row that did not exist.
    creates: bool,
    /// It closed an interruption: an ended row for an older run, or a row that stops carrying one.
    closes: bool,
    ids: Vec<String>,
}

/// The durable runs, in memory. `fail_puts` makes every write fail, `fail_open` the read.
#[derive(Default)]
pub(super) struct Runs {
    rows: Mutex<Vec<StoredRun>>,
    fail_puts: AtomicBool,
    fail_open: AtomicBool,
    /// While set, a write of a run awaiting a check waits for `release` before it lands.
    hold_awaiting: AtomicBool,
    /// `open` answers newest first: recovery must not depend on the order of the rows.
    reverse_open: AtomicBool,
    release: Notify,
    /// While set, a write that closes an interruption waits for `release_close`.
    hold_closes: AtomicBool,
    release_close: Notify,
    /// While set, an atomic write of several rows waits for `release_batch` before it is judged.
    hold_batches: AtomicBool,
    release_batch: Notify,
    /// Writes taken so far, one per `put` or `put_all`.
    calls: AtomicUsize,
    /// The write (counted from 1) that fails, once.
    fail_at: Mutex<Option<usize>>,
    /// While set, the write that records a new step waits for `release_step`.
    hold_steps: AtomicBool,
    release_step: Notify,
    /// Step records written so far, and the one (counted from 1) that is refused, once.
    step_writes: AtomicUsize,
    /// Step records refused so far.
    step_refusals: AtomicUsize,
    fail_step: Mutex<Option<usize>>,
    /// Each write that failed: whether it created a row that did not exist, and the ids in it.
    failed: Mutex<Vec<Failure>>,
    /// The next writes that close an interruption are refused, this many of them.
    fail_closes: AtomicUsize,
    /// Called with each run as it is written.
    seen: Mutex<Vec<StoredRun>>,
    /// The runs of each `put_all`, in order: one entry per atomic write.
    batches: Mutex<Vec<Vec<(String, RunPhase)>>>,
}

impl Runs {
    fn rows(&self) -> Vec<StoredRun> {
        locked(&self.rows).clone()
    }
}

impl Runs {
    /// Counts one write and says whether the injected failure is this one.
    fn fails(&self, runs: &[StoredRun]) -> bool {
        let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        let stored = locked(&self.rows).clone();
        let creates = runs
            .iter()
            .any(|run| !stored.iter().any(|r| r.record.id == run.record.id));
        let closes = !creates
            && runs.iter().any(|run| {
                let ends = run.phase == RunPhase::Ended
                    && run.outcome == Some(StoredOutcome::Interrupted)
                    && run.why.is_none();
                let drops = run.record.inherits_since_ms.is_none()
                    && matches!(run.phase, RunPhase::Running | RunPhase::Held)
                    && stored.iter().any(|r| {
                        r.record.id == run.record.id && r.record.inherits_since_ms.is_some()
                    });
                ends || drops
            });
        let injected = {
            let mut at = locked(&self.fail_at);
            if *at == Some(call) {
                *at = None;
                true
            } else {
                false
            }
        };
        let close_injected = closes
            && self
                .fail_closes
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok();
        if injected || close_injected || self.fail_puts.load(Ordering::SeqCst) {
            locked(&self.failed).push(Failure {
                creates,
                closes,
                ids: runs.iter().map(|r| r.record.id.clone()).collect(),
            });
            return true;
        }
        false
    }

    fn keep(&self, run: StoredRun) {
        locked(&self.seen).push(run.clone());
        let mut rows = locked(&self.rows);
        match rows.iter_mut().find(|r| r.record.id == run.record.id) {
            Some(old) => *old = run,
            None => rows.push(run),
        }
    }
}

impl InstallRuns for Runs {
    fn put(&self, run: StoredRun) -> BoxFuture<'_, Result<(), ()>> {
        Box::pin(async move {
            // The write that records a new step: the row is running and carries a token the
            // stored row does not.
            let recorded = locked(&self.rows)
                .iter()
                .find(|r| r.record.id == run.record.id)
                .map(|r| r.record.step_token.clone());
            if run.phase == RunPhase::Running
                && !run.record.step_token.is_empty()
                && recorded.as_ref() != Some(&run.record.step_token)
            {
                let n = self.step_writes.fetch_add(1, Ordering::SeqCst) + 1;
                if self.hold_steps.load(Ordering::SeqCst) {
                    self.release_step.notified().await;
                }
                let mut at = locked(&self.fail_step);
                if *at == Some(n) {
                    *at = None;
                    self.step_refusals.fetch_add(1, Ordering::SeqCst);
                    return Err(());
                }
                // A step record is counted by `fail_step` and not by `fail_at`: the writes that
                // `fail_at` numbers are the same as before steps were recorded first.
                if self.fail_puts.load(Ordering::SeqCst) {
                    return Err(());
                }
                drop(at);
                self.keep(run);
                return Ok(());
            }
            if self.fails(std::slice::from_ref(&run)) {
                return Err(());
            }
            if run.phase == RunPhase::AwaitingCheck && self.hold_awaiting.load(Ordering::SeqCst) {
                self.release.notified().await;
            }
            if run.phase == RunPhase::Ended
                && run.why.is_none()
                && self.hold_closes.load(Ordering::SeqCst)
            {
                self.release_close.notified().await;
            }
            self.keep(run);
            Ok(())
        })
    }

    fn put_all(&self, runs: Vec<StoredRun>) -> BoxFuture<'_, Result<(), ()>> {
        Box::pin(async move {
            if self.hold_batches.load(Ordering::SeqCst) {
                self.release_batch.notified().await;
            }
            // A batch that closes an interruption of a row that exists waits when asked to.
            let closes = runs.iter().any(|r| {
                r.phase == RunPhase::Ended
                    && r.why.is_none()
                    && r.outcome == Some(StoredOutcome::Interrupted)
            }) && runs.iter().all(|r| {
                locked(&self.rows)
                    .iter()
                    .any(|k| k.record.id == r.record.id)
            });
            if closes && self.hold_closes.load(Ordering::SeqCst) {
                self.release_close.notified().await;
            }
            if self.fails(&runs) {
                return Err(());
            }
            locked(&self.batches).push(
                runs.iter()
                    .map(|r| (r.record.id.clone(), r.phase))
                    .collect(),
            );
            for run in runs {
                self.keep(run);
            }
            Ok(())
        })
    }

    fn delete_host(&self, host: &HostRef) -> BoxFuture<'_, Result<(), ()>> {
        let host = host.clone();
        Box::pin(async move {
            locked(&self.rows).retain(|r| r.record.host != host);
            Ok(())
        })
    }

    fn open(&self) -> BoxFuture<'_, Result<Vec<StoredRun>, ()>> {
        Box::pin(async move {
            if self.fail_open.load(Ordering::SeqCst) {
                return Err(());
            }
            let mut open: Vec<StoredRun> = locked(&self.rows)
                .iter()
                .filter(|r| r.phase != RunPhase::Ended)
                .cloned()
                .collect();
            if self.reverse_open.load(Ordering::SeqCst) {
                open.reverse();
            }
            Ok(open)
        })
    }
}

struct Rig {
    installs: Arc<HostInstalls>,
    runs: Arc<Runs>,
    host: Arc<Host>,
    leases: Arc<Leases>,
    guard: Arc<Guard>,
    clock: Arc<TestClock>,
    preflight: Arc<Preflight>,
    store: Arc<Memory>,
    bind: Arc<Bind>,
    events: Arc<Recorder>,
    web: HostRef,
}

fn guard_off() -> GuardRead {
    GuardRead {
        label: "web".into(),
        confirm_name: None,
        revision: 1,
    }
}

fn rig(facts: &str) -> Rig {
    let host = Host::new(facts);
    let leases = Arc::new(Leases {
        host: Arc::clone(&host),
        binding: Mutex::new(Some("b1".into())),
        live: AtomicBool::new(true),
        family: Mutex::new(OsFamily::Posix),
        taken: AtomicUsize::new(0),
    });
    let guard = Arc::new(Guard {
        read: Mutex::new(Ok(guard_off())),
        hang: AtomicBool::new(false),
    });
    let clock = Arc::new(TestClock(AtomicU64::new(1_000_000)));
    let store = Arc::new(Memory::default());
    let bind = Arc::new(Bind(Mutex::new(Some("b1".into())), Mutex::new(None)));
    let preflight = Arc::new(Preflight::new(
        Arc::clone(&host) as Arc<dyn HostExec>,
        Arc::clone(&store) as Arc<dyn InventoryStore>,
        Arc::clone(&bind) as Arc<dyn HostBindings>,
    ));
    let runs = Arc::new(Runs::default());
    let installs = Arc::new(
        HostInstalls::new(
            Arc::clone(&leases) as Arc<dyn InstallLeases>,
            Arc::clone(&guard) as Arc<dyn InstallGuard>,
            Arc::clone(&preflight),
            Arc::clone(&clock) as Arc<dyn Clock>,
            Arc::clone(&runs) as Arc<dyn InstallRuns>,
        )
        .with_session_scanner(Arc::new(dependencies_test::Scanner)),
    );
    installs.observe_checks();
    Rig {
        installs,
        runs,
        host,
        leases,
        guard,
        clock,
        preflight,
        store,
        bind,
        events: Arc::default(),
        web: HostRef::Saved(HostId::parse("web").unwrap()),
    }
}

impl HostInstalls {
    /// Whether the use case holds a slot for the host at all.
    fn slots_of(&self, host: &HostRef) -> Option<()> {
        locked(&self.slots).get(host).map(|_| ())
    }
}

impl Rig {
    /// The inventory a person has after Check environment, with no tmux.
    async fn checked(self) -> Self {
        self.rescan().await;
        self
    }

    async fn rescan(&self) {
        let now = i64::try_from(self.clock.unix_ms()).unwrap();
        self.preflight
            .run_with(
                &self.web,
                OsFamily::Posix,
                now,
                Some("b1".into()),
                &*self.host,
            )
            .await
            .unwrap();
    }

    async fn plan(&self) -> Result<PlanView, Refused> {
        self.installs.plan(&self.web, InstallRuntime::Tmux).await
    }

    async fn run(&self, id: &str) -> Result<StatusView, Refused> {
        self.installs.run(&self.web, id, None, &*self.events).await
    }

    /// Plans and runs to the end.
    async fn install(&self) -> StatusView {
        let plan = self.plan().await.unwrap();
        self.run(&plan.id).await.unwrap()
    }

    fn tmux_in_inventory(&self) -> Option<String> {
        locked(&self.store.inventory)
            .probe("runtimes")
            .and_then(|p| p.data.iter().find(|d| d.name == "tmux"))
            .and_then(|d| d.version.clone())
    }
}
