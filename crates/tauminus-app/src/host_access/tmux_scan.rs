// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::HashSet;
use std::time::Duration;

use tauminus_domain::agent_launch::{AgentCli, LaunchToken};
use tauminus_domain::{
    Acted, CreateError, HostRef, LaunchPane, PaneId, Probe, ProbeError, RuntimeId, RuntimeInstance,
    SessionKey, SessionName, SessionVerdict, TmuxVersion, judge, read_action, read_by_token,
    read_created, read_created_with_pane, read_probe, tmux_session_id,
};

use crate::connections::LiveKey;
use crate::host_links::{TmuxSessionIdentity, TmuxSessionScan, TmuxVersionRead};
use crate::ports::{
    AdmissionFence, AgentRuntimeError, AgentTmux, AgentTmuxCreated, AgentTmuxStart, BoxFuture,
    CancelKey, ProcessCheck, ProcessTarget, ProcessVerdict,
};
use crate::tmux::{Change, TmuxError, interruptible};

use super::{
    Arc, AtomicBool, ExecError, ExecOutput, ExecRequest, Future, HostId, OpenClass, OsFamily,
    SshConnection, SshHosts, family_of_login_dir, open_sftp, remote_command, run_command,
    run_command_noting, watch,
};

const SCAN_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_OUTPUT: usize = 8 * 1024 * 1024;
const MAX_SESSIONS: usize = 20_000;
const IDENTITY_FORMAT: &str = "#{pid} #{start_time} #{session_id} #{session_created}";
/// A probe reads a handful of lines: 1 000 windows at 32 bytes is the bound.
const PROBE_OUTPUT: usize = 64 * 1024;
const FORMAT_PROBE_SERVER: &str = "P #{pid} #{start_time} #{session_id} #{session_created}";
const FORMAT_PROBE_VERSION: &str = "V #{version}";
const FORMAT_PROBE_WINDOWS: &str = "W #{window_id} #{window_panes}";
const FORMAT_CREATED: &str = "P #{pid} #{start_time} #{session_id} #{session_created}";
/// The reply of an agent's create also names the pane its program runs in and
/// the pid of the process in it, so the pane's identity needs no second look.
const FORMAT_CREATED_AGENT: &str =
    "P #{pid} #{start_time} #{session_id} #{session_created} #{pane_id} #{pane_pid}";
const FORMAT_LISTED: &str =
    "S #{pid} #{start_time} #{session_id} #{session_created} #{TAUMINUS_SESSION}";

/// Whether `token` is the 128-bit `TAUMINUS_SESSION` value: 32 lowercase hex
/// digits.
fn token_ok(token: &str) -> bool {
    token.len() == 32
        && token
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// What a create must hold before anything is sent: a 128-bit token and a
/// folder tmux reads as plain text. The folder goes to `-c`, which tmux
/// expands as a format: `#(...)` in a directory name would run a command as
/// this user, so `#` is doubled when it is sent, which tmux reads as a plain
/// `#`. A `;` ends a tmux command when it closes an argument, so a folder
/// with one is refused.
pub(crate) fn check_create_request(token: &str, folder: Option<&str>) -> Result<(), TmuxError> {
    if !token_ok(token) {
        return Err(TmuxError::Refused(
            "the session token is not 128 bits".into(),
        ));
    }
    if folder
        .is_some_and(|f| !f.starts_with('/') || f.contains(';') || f.chars().any(char::is_control))
    {
        return Err(TmuxError::Refused(
            "the folder is not an absolute path without ';' or control characters".into(),
        ));
    }
    Ok(())
}

/// Words in an agent's command line, and bytes in all of them.
const MAX_LAUNCH_WORDS: usize = 130;
const MAX_LAUNCH_BYTES: usize = 32 * 1024;

/// What a create runs in place of the login shell: the agent's launch key,
/// its argv and the tmux the wrapper tags the pane with.
pub(crate) struct Launch<'a> {
    /// `TAUMINUS_AGENT`.
    pub(crate) agent: &'a str,
    /// `TAUMINUS_AGENT_CLI`: the agent's closed id. `None` sets no variable.
    pub(crate) cli: Option<AgentCli>,
    /// The executable first, then its arguments.
    pub(crate) argv: &'a [String],
    /// The absolute path of the host's `tmux`, which the wrapper runs. It is
    /// a word like the others: nothing is looked up on a `PATH`.
    pub(crate) tmux: &'a str,
}

/// Whether `word` is a path tmux and any shell read as one word: absolute,
/// and only characters that no shell, `default-shell` included, treats
/// specially.
fn plain_path(word: &str) -> bool {
    tauminus_domain::agent_launch::is_plain_path(word)
}

/// What an agent launch must hold before anything is sent. The argv goes to
/// `new-session` as words after the launch wrapper's own, so there are always
/// several and tmux runs them without a shell. The executable is a plain
/// absolute path all the same, which the host's check and the wrapper's
/// `exec` read the same way. tmux
/// reads a `;` at the end of an argument as the end of a command, and a `\;`
/// as an escaped one that it rewrites (`a\\;b` arrives as `a\;b`), so a word
/// that ends in `;` or holds `\;` is refused rather than started or changed.
/// So is a control character, which the command line to the host's login
/// shell cannot carry. Every other word reaches the agent as it is, `#`,
/// `%`, quotes and non-ASCII text included: tmux does not expand an argument
/// of the command. The `TAUMINUS_AGENT` value is a launch token.
fn check_launch_words(agent: &str, argv: &[String]) -> Result<(), TmuxError> {
    let refuse = |why: &str| Err(TmuxError::Refused(why.into()));
    if !token_ok(agent) {
        return refuse("the agent key is not 128 bits");
    }
    let Some(executable) = argv.first() else {
        return refuse("the agent has no command to run");
    };
    if !plain_path(executable) {
        return refuse(
            "the agent's executable is not an absolute path of letters, digits and / . _ + @ : , -",
        );
    }
    if argv.len() > MAX_LAUNCH_WORDS
        || argv.iter().map(String::len).sum::<usize>() > MAX_LAUNCH_BYTES
    {
        return refuse("the agent's command line is too long");
    }
    if argv.iter().any(|word| word.chars().any(char::is_control)) {
        return refuse("an argument holds a control character, which a login shell may misread");
    }
    if argv.iter().any(|word| word.ends_with(';')) {
        return refuse("an argument ends in ';', which tmux reads as the end of a command");
    }
    if argv.iter().any(|word| word.contains("\\;")) {
        return refuse("an argument holds a backslash and a ';', which tmux rewrites");
    }
    Ok(())
}

/// [`check_launch_words`] and the host's tmux, which the wrapper runs.
fn check_launch(launch: &Launch<'_>) -> Result<(), TmuxError> {
    check_launch_words(launch.agent, launch.argv)?;
    if !plain_path(launch.tmux) {
        return Err(TmuxError::Refused(
            "the host's tmux is not an absolute path of letters, digits and / . _ + @ : , -".into(),
        ));
    }
    Ok(())
}

/// The session variable that holds the id of the agent CLI a start launched in
/// it. Read back by [`agent_marker_command`] as a closed id and nothing else.
const AGENT_CLI_VARIABLE: &str = "TAUMINUS_AGENT_CLI";

/// The variables through which a program reaches an SSH agent: the agent's
/// socket and its process. An agent session gets both empty (27-R8).
const AGENT_FORWARDING_VARIABLES: [&str; 5] = [
    "SSH_AUTH_SOCK",
    "SSH_AGENT_PID",
    "GPG_AGENT_INFO",
    "KRB5CCNAME",
    "SSH_ASKPASS",
];

/// What the pane runs before it is the agent. The words after the script are
/// positional parameters, never text of the script: `$1` the absolute path of
/// `tmux`, `$2` the folder (empty for none), `$3` the launch key, then the
/// agent's argv.
///
/// 1. It enters the exact folder, or exits 97: a folder moved or unmounted
///    after the host was asked leaves no agent in the home folder, which is
///    where `new-session -c` falls back to.
/// 2. It writes `<launch key>:<its own pid>` as the pane's `@tauminus_launch`
///    on the server it runs in and on its own pane (`$TMUX_PANE`), or exits 98.
///    It writes with `-o`, which refuses to replace an option that is set. The
///    wrapper is what tmux replays when a pane is respawned without a command
///    (`respawn-pane`, with `-k` or after the process ended): the replay finds
///    the tag of the original launch, keeps it, and exits 98 instead of
///    running the agent again. A second process under the same launch key and
///    tag would write journal lines for the first one's row, and its pid would
///    be taken for the original's. So the tag always names the process the
///    launch made, a respawned pane fails closed, and recovery and cancel
///    refuse it: its current pid is not the one in the tag.
///    `$TMUX` is `<socket>,<server pid>,<session index>`: the socket is what is
///    left when the last two fields are cut, so a comma in the socket's folder
///    (`TMUX_TMPDIR=/run/u,1`) does no harm.
/// 3. It `exec`s the agent. The pid does not change, so the pid in the tag is
///    the agent's `#{pane_pid}` for as long as the pane runs that process. The
///    identity is thus made by the launch itself: no later write can be lost,
///    and a pane that is respawned has a pid the tag does not name.
///
/// The tag is no defence against the agent itself or any code of the same
/// user: they can run `tmux set-option -p` too. It binds a cancel to the pane
/// and process the launch made, against a pane that was replaced or reused.
pub(crate) const LAUNCH_WRAPPER: &str = r#"t=$1; d=$2; k=$3; shift 3; [ -n "$TMUX" ] && [ -n "$TMUX_PANE" ] || exit 98; s=${TMUX%,*}; s=${s%,*}; [ -z "$d" ] || cd -- "$d" || exit 97; "$t" -S "$s" set-option -p -o -t "$TMUX_PANE" @tauminus_launch "$k:$$" || exit 98; exec "$@""#;

/// The exit status of the wrapper when it cannot enter the folder, and when it
/// cannot write the tag. The pane ends with the wrapper, and so does its session
/// when the pane is its only one, unless the user keeps dead panes
/// (`remain-on-exit on` or `failed`): then a dead pane and its
/// `tauminus-agent-*` session stay with no row, and nothing here ends them.
const EXIT_FOLDER: u32 = 97;
const EXIT_TAG: u32 = 98;

/// The arguments of the `new-session` a create sends. `folder` is the folder
/// as it is, and goes to `-c` with its `#` doubled, and to the wrapper as it
/// is.
fn new_session_args(
    name: &SessionName,
    token: &str,
    folder: Option<&str>,
    launch: Option<&Launch<'_>>,
) -> Vec<String> {
    let mut args: Vec<String> = [
        "new-session",
        "-d",
        "-P",
        "-F",
        if launch.is_some() {
            FORMAT_CREATED_AGENT
        } else {
            FORMAT_CREATED
        },
        "-s",
        name.as_str(),
        "-e",
    ]
    .map(str::to_owned)
    .to_vec();
    args.push(format!("TAUMINUS_SESSION={token}"));
    if let Some(launch) = launch {
        args.extend(["-e".to_owned(), format!("TAUMINUS_AGENT={}", launch.agent)]);
        // Which CLI it is, by id from the closed list, so a restart can tell.
        if let Some(cli) = launch.cli {
            args.extend([
                "-e".to_owned(),
                format!("{AGENT_CLI_VARIABLE}={}", cli.id()),
            ]);
        }
        // The agent reaches no forwarded agent, whatever the tmux server holds:
        // a server started from a login with a live `SSH_AUTH_SOCK` keeps it in
        // its global environment, and a new session inherits it unless the
        // server's `update-environment` list clears it. An empty value in the
        // session's own environment wins over the global one (tmux 3.4).
        for name in AGENT_FORWARDING_VARIABLES {
            args.extend(["-e".to_owned(), format!("{name}=")]);
        }
    }
    // `-c` is for display and the plain create: tmux starts in the home folder
    // when it cannot enter it, so an agent never relies on it (the wrapper's
    // `cd` is the authority).
    if let Some(folder) = folder {
        args.extend(["-c".to_owned(), folder.replace('#', "##")]);
    }
    if let Some(launch) = launch {
        // After `--`, every word is the command, whatever it starts with.
        args.push("--".to_owned());
        args.extend(
            [
                "/bin/sh",
                "-c",
                LAUNCH_WRAPPER,
                "tauminus-launch",
                launch.tmux,
                folder.unwrap_or(""),
                launch.agent,
            ]
            .map(str::to_owned),
        );
        args.extend(launch.argv.iter().cloned());
    }
    args
}

/// The pane option the launch wrapper writes, `<launch key>:<pid>`, for the
/// pane it runs in (tmux 3.0 and later keep user options per pane). The
/// wrapper writes it to its own pane, by `$TMUX_PANE`, so a server hook that
/// splits the window cannot move it, and no write of ours can be lost.
const LAUNCH_PANE_OPTION: &str = "@tauminus_launch";

/// The one tmux invocation of a probe: the server, its version and the
/// session's windows.
fn probe_command(id: &str) -> Result<String, ExecError> {
    default_tmux_command([
        "display-message",
        "-p",
        "-t",
        id,
        FORMAT_PROBE_SERVER,
        ";",
        "display-message",
        "-p",
        FORMAT_PROBE_VERSION,
        ";",
        "list-windows",
        "-t",
        id,
        "-F",
        FORMAT_PROBE_WINDOWS,
    ])
}

/// The check of an agent's program and folder, as the command line the host's
/// login shell gets: `sh` with the two words as arguments.
fn launch_precheck_command(executable: &str, folder: Option<&str>) -> Result<String, ExecError> {
    let words = [
        "sh",
        "-c",
        LAUNCH_PRECHECK,
        "sh",
        executable,
        folder.unwrap_or(""),
    ]
    .map(str::to_owned)
    .to_vec();
    remote_command(&ExecRequest::new(words))
}

impl SshHosts {
    /// Reads identities from the default tmux server on the authorized lease.
    /// No login is attempted, and the only remote command is list-sessions.
    pub async fn scan_tmux(
        &self,
        host: &HostId,
        connection: &Arc<dyn SshConnection>,
    ) -> Result<TmuxSessionScan, ExecError> {
        tokio::time::timeout(SCAN_TIMEOUT, self.scan_tmux_inner(host, connection))
            .await
            .unwrap_or(Err(ExecError::TimedOut))
    }

    async fn scan_tmux_inner(
        &self,
        host: &HostId,
        connection: &Arc<dyn SshConnection>,
    ) -> Result<TmuxSessionScan, ExecError> {
        let channels = self.exec_channels(host, connection);
        let sftp = open_sftp(&channels.opens, OpenClass::Regular, connection)
            .await
            .map_err(ExecError::Unreachable)?;
        let home = sftp
            .canonicalize(".")
            .await
            .map_err(|error| ExecError::Unreachable(error.to_string()))?;
        if family_of_login_dir(&home) == OsFamily::Windows {
            return Err(ExecError::Spawn(
                "tmux scanning is unavailable on Windows hosts".into(),
            ));
        }
        let command = default_tmux_command(["list-sessions", "-F", IDENTITY_FORMAT])?;
        let output = run_command(
            &channels,
            OpenClass::Regular,
            connection,
            &command,
            MAX_OUTPUT,
            SCAN_TIMEOUT,
        )
        .await?;
        parse(host, &output)
    }

    /// Asks the default tmux server about one session on the lease that will
    /// attach, and judges the answer against the stored key and witness
    /// (10-R2). One exec call, one invocation of tmux: the server, the session
    /// and its windows are read at one instant. Nothing here changes a
    /// session, and a reply that is not in the documented shape is a failed
    /// check, never "gone".
    pub(crate) async fn probe_tmux_session(
        &self,
        host: &HostId,
        connection: &Arc<dyn SshConnection>,
        key: &SessionKey,
        witness: Option<u64>,
    ) -> Result<Probe, TmuxError> {
        let id = key.runtime_id.as_str();
        if !tmux_id(id) {
            return Err(TmuxError::CheckFailed(
                "The session id is not a tmux id.".into(),
            ));
        }
        let command = probe_command(id).map_err(|e| exec_failure(&e))?;
        let output = self.exec_tmux(host, connection, &command).await?;
        let text = std::str::from_utf8(&output.stdout).map_err(|_| unreadable())?;
        if output.truncated {
            return Err(unreadable());
        }
        match read_probe(&key.runtime_id, output.code, text) {
            Ok(probe) => match judge(&key.instance, witness, &probe) {
                SessionVerdict::Match => Ok(probe),
                SessionVerdict::InstanceChanged => Err(TmuxError::Changed(Change::InstanceChanged)),
                SessionVerdict::WitnessChanged => Err(TmuxError::Changed(Change::WitnessChanged)),
            },
            Err(ProbeError::Gone(Some(answering))) if answering != key.instance => {
                Err(TmuxError::Changed(Change::InstanceChanged))
            }
            Err(ProbeError::Gone(_)) => Err(TmuxError::Changed(Change::Gone)),
            Err(ProbeError::NotRunning) => Err(TmuxError::Changed(Change::NotRunning)),
            Err(ProbeError::NotInstalled) => Err(TmuxError::NotInstalled),
            Err(ProbeError::Unreadable) => Err(unreadable()),
        }
    }

    /// The host's tmux sessions, and what the version check a create runs
    /// says, for the host's state. Listing can work where the check fails (a
    /// wrapper that lists sessions and answers `-V` with no version); the
    /// failure is kept, since a create fails on it. No check where tmux is
    /// missing. Two execs of the client; neither starts a server.
    ///
    /// # Errors
    /// What [`Self::scan_tmux`] fails with.
    pub async fn scan_tmux_state(
        &self,
        host: &HostId,
        connection: &Arc<dyn SshConnection>,
    ) -> Result<(TmuxSessionScan, TmuxVersionRead), ExecError> {
        let scan = self.scan_tmux(host, connection).await?;
        let version = if matches!(scan, TmuxSessionScan::NotInstalled) {
            TmuxVersionRead::NotAsked
        } else {
            match self.tmux_client_version(host, connection).await {
                Ok(version) => TmuxVersionRead::Read(version),
                Err(error) => TmuxVersionRead::Failed(error.to_string()),
            }
        };
        Ok((scan, version))
    }

    /// The version of the host's tmux, as `tmux -V` names it (`3.1c`): the
    /// one a create checks against [`TmuxVersion::MIN`], so the host's status
    /// can say why a create would be refused before the person tries. One
    /// exec of the client; it starts no server.
    ///
    /// # Errors
    /// [`TmuxError::NotInstalled`] when the login shell finds no tmux, and a
    /// failed check when the reply is not a version.
    pub async fn tmux_client_version(
        &self,
        host: &HostId,
        connection: &Arc<dyn SshConnection>,
    ) -> Result<String, TmuxError> {
        let output = self
            .exec_tmux(
                host,
                connection,
                &default_tmux_command(["-V"]).map_err(|e| exec_failure(&e))?,
            )
            .await?;
        read_client_version(&output)
    }

    /// Makes a detached session with `new-session -d`, never `-A`: an
    /// existing name fails with "duplicate session" and attaches to nothing.
    /// It is the one command here that starts a server, and only an explicit
    /// create sends it. tmux before 3.2 refuses (`-e` needs it). `token` is
    /// the 128-bit `TAUMINUS_SESSION` value, 32 lowercase hex digits. With
    /// `launch` the session runs that command instead of the login shell and
    /// carries `TAUMINUS_AGENT`.
    #[expect(clippy::too_many_arguments, reason = "one create, one connection")]
    pub(crate) async fn create_tmux_session(
        &self,
        host: &HostId,
        connection: &Arc<dyn SshConnection>,
        name: &SessionName,
        folder: Option<&str>,
        token: &str,
        launch: Option<&Launch<'_>>,
        shell: Option<&(String, Vec<String>)>,
        sent: &Arc<AtomicBool>,
        admission: Option<&AdmissionFence>,
    ) -> Result<(TmuxSessionIdentity, Option<LaunchPane>), TmuxError> {
        check_create_request(token, folder)?;
        if let Some(launch) = launch {
            check_launch(launch)?;
        }
        let version = self.tmux_client_version(host, connection).await?;
        let v = TmuxVersion::parse(&version).ok_or_else(unreadable)?;
        if v < TmuxVersion::MIN {
            return Err(TmuxError::TooOld(format!("{}.{}", v.major, v.minor)));
        }
        let mut args = new_session_args(name, token, folder, launch);
        let pane_command = shell.map(|(path, args)| {
            std::iter::once(path)
                .chain(args)
                .fold(String::from("exec"), |mut command, word| {
                    command.push(' ');
                    command.push_str(&super::sh_quote(word));
                    command
                })
        });
        if let Some(command) = &pane_command {
            // Multiple arguments make tmux exec directly. The fixed POSIX shell
            // reads the quoted command regardless of the server's default shell.
            args.extend([
                "--".to_owned(),
                "/bin/sh".to_owned(),
                "-c".to_owned(),
                command.to_owned(),
            ]);
        }
        let command =
            created_tmux_command(args.iter().map(String::as_str)).map_err(|e| exec_failure(&e))?;
        let output = self
            .exec_tmux_acting(host, connection, &command, sent, admission)
            .await?;
        let text = std::str::from_utf8(&output.stdout).map_err(|_| unreadable())?;
        if output.truncated {
            return Err(unreadable());
        }
        let made = if launch.is_some() {
            read_created_with_pane(name, output.code, text)
                .map(|(instance, id, created, pane)| (instance, id, created, Some(pane)))
        } else {
            read_created(name, output.code, text)
                .map(|(instance, id, created)| (instance, id, created, None))
        };
        match made {
            Ok((instance, runtime_id, created_seconds, pane)) => Ok((
                TmuxSessionIdentity {
                    key: SessionKey::new(HostRef::Saved(host.clone()), instance, runtime_id),
                    created_seconds,
                },
                pane,
            )),
            Err(CreateError::Duplicate) => Err(TmuxError::NameTaken(name.as_str().to_owned())),
            Err(CreateError::Refused) => {
                Err(TmuxError::Refused("tmux did not create the session".into()))
            }
        }
    }

    /// Looks for the session a create with `token` made, by the
    /// `TAUMINUS_SESSION` it carries and not by its name, which anyone may
    /// have changed since: one read of every session of the server with its
    /// token. `Some` is a session of ours, `None` is a server that answered
    /// and none carries the token, or none runs: the only verdict that lets a
    /// create go ahead. Anything the host says that does not read, or a host
    /// that cannot be asked, is an error and never "absent". Nothing is
    /// changed. O(n) in the sessions.
    pub(crate) async fn find_created_tmux_session(
        &self,
        host: &HostId,
        connection: &Arc<dyn SshConnection>,
        token: &str,
    ) -> Result<Option<TmuxSessionIdentity>, TmuxError> {
        if !token_ok(token) {
            return Err(TmuxError::Refused(
                "the session token is not 128 bits".into(),
            ));
        }
        let command = default_tmux_command(["list-sessions", "-F", FORMAT_LISTED])
            .map_err(|e| exec_failure(&e))?;
        let output = self.exec_tmux(host, connection, &command).await?;
        let text = std::str::from_utf8(&output.stdout).map_err(|_| unreadable())?;
        if output.truncated {
            return Err(unreadable());
        }
        match read_by_token(token, output.code, text) {
            Ok(Some((instance, id, created_seconds))) => Ok(Some(TmuxSessionIdentity {
                key: SessionKey::new(HostRef::Saved(host.clone()), instance, id),
                created_seconds,
            })),
            Ok(None) => Ok(None),
            Err(ProbeError::NotInstalled) => Err(TmuxError::NotInstalled),
            Err(_) => Err(unreadable()),
        }
    }

    /// What marks the session as an agent's, read in one tmux invocation that
    /// runs only where the identity holds: the session's `TAUMINUS_AGENT`
    /// (started as an agent's, by this app or by an earlier run of it) and, for
    /// each pane of the session, whether it carries `@tauminus_launch` (a pane
    /// the launch wrapper tagged, which stays tagged wherever tmux moves it:
    /// `move-pane`, `join-pane` and `break-pane` carry the pane's options with
    /// it). So an agent's pane that was moved into an ordinary session marks
    /// that session by its tag, and the session-level marker alone would miss
    /// it. Only lengths are read, as numbers: a value that is `0`, holds
    /// format text, `#(command)` or line feeds counts as present, and nothing in
    /// it reaches the reply or runs. An absent or empty variable or option is
    /// not a mark. Nothing here can turn a mark off.
    pub(crate) async fn agent_marks(
        &self,
        host: &HostId,
        connection: &Arc<dyn SshConnection>,
        identity: &TmuxSessionIdentity,
    ) -> Result<AgentMarks, TmuxError> {
        let command = agent_marker_command(identity)?;
        let output = self.exec_tmux(host, connection, &command).await?;
        if output.truncated {
            return Err(unreadable());
        }
        read_agent_marks(
            output.code,
            std::str::from_utf8(&output.stdout).unwrap_or("\u{fffd}"),
        )
    }

    /// Runs `action` on the session in one tmux invocation that carries the
    /// server's and the session's identity, so the server that executes it
    /// evaluates them: a restart between the check and this call leaves a
    /// different `#{pid}` and nothing runs (ADR 0044, End is bound to the
    /// verified server). The reply is read as [`Acted`].
    pub(crate) async fn run_guarded_tmux(
        &self,
        host: &HostId,
        connection: &Arc<dyn SshConnection>,
        identity: &TmuxSessionIdentity,
        action: &Guarded,
        sent: &Arc<AtomicBool>,
    ) -> Result<Acted, TmuxError> {
        let command = guarded_command(identity, action)?;
        let output = self
            .exec_tmux_acting(host, connection, &command, sent, None)
            .await?;
        let text = std::str::from_utf8(&output.stdout).unwrap_or("\u{fffd}");
        Ok(if output.truncated {
            Acted::Unclear
        } else {
            read_action(output.code, text)
        })
    }

    /// Which of the title options session `identity` sets itself, read in
    /// one invocation that carries the server's and the session's identity.
    ///
    /// # Errors
    /// [`TmuxError::Changed`] when the server or the session is not the one
    /// named, and a failed check for any reply but the documented shape.
    pub(crate) async fn title_options(
        &self,
        host: &HostId,
        connection: &Arc<dyn SshConnection>,
        identity: &TmuxSessionIdentity,
    ) -> Result<TitleOptions, TmuxError> {
        let command = guarded_command(identity, &Guarded::TitleOptions)?;
        let output = self.exec_tmux(host, connection, &command).await?;
        if output.truncated {
            return Err(unreadable());
        }
        read_title_options(
            output.code,
            std::str::from_utf8(&output.stdout).unwrap_or("\u{fffd}"),
        )
    }

    /// As [`exec_tmux`](Self::exec_tmux) for a command that changes something
    /// (create, rename, end). Once the request was sent the command may have
    /// run, so a lost link, a closed channel or a timeout after that is
    /// [`TmuxError::Unconfirmed`] and never a failed check: the caller does not
    /// repeat it, and a rescan decides. Only a failure before the send is
    /// `CheckFailed`. ADR 0044, "Interrupted End".
    async fn exec_tmux_acting(
        &self,
        host: &HostId,
        connection: &Arc<dyn SshConnection>,
        command: &str,
        sent: &Arc<AtomicBool>,
        admission: Option<&AdmissionFence>,
    ) -> Result<ExecOutput, TmuxError> {
        let channels = self.exec_channels(host, connection);
        let outcome = tokio::time::timeout(
            SCAN_TIMEOUT,
            run_command_noting(
                &channels,
                OpenClass::Regular,
                connection,
                command,
                PROBE_OUTPUT,
                SCAN_TIMEOUT,
                sent,
                admission,
            ),
        )
        .await
        .unwrap_or(Err(ExecError::TimedOut));
        outcome.map_err(|error| {
            if sent.load(std::sync::atomic::Ordering::SeqCst) {
                TmuxError::Unconfirmed
            } else if let (ExecError::ScopeChanged(why), Some(_)) = (&error, admission) {
                // The fence withheld the command: what it says, as it says it.
                TmuxError::CheckFailed(why.clone())
            } else {
                exec_failure(&error)
            }
        })
    }

    async fn exec_tmux(
        &self,
        host: &HostId,
        connection: &Arc<dyn SshConnection>,
        command: &str,
    ) -> Result<ExecOutput, TmuxError> {
        self.exec_tmux_capped(host, connection, command, PROBE_OUTPUT)
            .await
    }

    /// As [`exec_tmux`](Self::exec_tmux), reading up to `cap` bytes of output.
    async fn exec_tmux_capped(
        &self,
        host: &HostId,
        connection: &Arc<dyn SshConnection>,
        command: &str,
        cap: usize,
    ) -> Result<ExecOutput, TmuxError> {
        let channels = self.exec_channels(host, connection);
        tokio::time::timeout(
            SCAN_TIMEOUT,
            run_command(
                &channels,
                OpenClass::Regular,
                connection,
                command,
                cap,
                SCAN_TIMEOUT,
            ),
        )
        .await
        .unwrap_or(Err(ExecError::TimedOut))
        .map_err(|e| exec_failure(&e))
    }
}

/// How long an agent gets to fail before the start is judged: a program that
/// cannot be run, or that refuses its arguments, ends at once and takes its
/// session with it, and tmux has already printed the session by then.
const AGENT_SETTLE: Duration = if cfg!(test) {
    Duration::ZERO
} else {
    Duration::from_millis(250)
};

/// Reads of the session's panes a start makes while it waits for the launch
/// wrapper's tag, and the gap between them.
const LAUNCH_POLLS: usize = 20;
const LAUNCH_POLL: Duration = if cfg!(test) {
    Duration::ZERO
} else {
    Duration::from_millis(100)
};

/// Launch data a host reads from a private file, written before its
/// agent's PTY opens: for a host whose command shell caps the exec request
/// (cmd.exe on Windows, 8,191 characters).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlainStaging {
    /// Saves its stdin to the file and exits 0. Its size does not depend on
    /// the data. Stdin is `data` and then the byte `1`, which only complete
    /// data ends with: the command saves nothing without it.
    pub write: String,
    /// What the file holds, sent on stdin.
    pub data: Vec<u8>,
    /// Removes the file, for an agent that never opened to read it. It runs
    /// over the same connection, so a file left by a connection that dropped
    /// is the host's to expire: `write` and `remove` also clear launch files
    /// past their lifetime.
    pub remove: String,
}

/// Output kept from a staging command, which prints nothing when it works.
const STAGE_OUTPUT: usize = 4 * 1024;
/// A staging command that has not finished by then is given up.
const STAGE_TIMEOUT: Duration = Duration::from_secs(30);

/// Runs the write of `staging` under the agent's admission `fence`. Errors
/// name the failure and its exit status, never the data.
async fn stage_plain(
    channels: &super::ExecChannels,
    connection: &Arc<dyn SshConnection>,
    staging: &PlainStaging,
    fence: &AdmissionFence,
) -> Result<(), AgentRuntimeError> {
    let permits = channels
        .admit(OpenClass::Regular)
        .map_err(|error| AgentRuntimeError::Unavailable(error.to_string()))?;
    let mut request = ExecRequest::new(Vec::new()).limited(STAGE_OUTPUT, STAGE_TIMEOUT);
    request.stdin = Some(staging.data.clone());
    request.atomic_stdin = true;
    let output = super::run_admitted_exec(
        &channels.opens,
        permits,
        connection,
        &staging.write,
        &request,
        None,
        super::ExecReceipt {
            admission: Some(fence),
            ..super::ExecReceipt::default()
        },
    )
    .await
    .map_err(|error| {
        AgentRuntimeError::Failed(format!(
            "the agent's launch data could not be sent to the host: {error}"
        ))
    })?;
    match output.code {
        Some(0) => Ok(()),
        code => Err(AgentRuntimeError::Failed(format!(
            "the host could not save the agent's launch data (exit status {})",
            code.map_or_else(|| "unknown".to_owned(), |code| code.to_string())
        ))),
    }
}

/// A link to a saved host that is open and authorized already, with what an
/// action on it is raced against: the host being disabled or its sign-in
/// changing.
pub(crate) struct AgentLink {
    pub(crate) host: HostId,
    pub(crate) connection: Arc<dyn SshConnection>,
    /// The host's admission epoch.
    pub(crate) mode: watch::Receiver<u64>,
    pub(crate) sign_in: Option<LiveKey>,
}

impl AgentLink {
    pub(super) fn revoked(&self) -> impl Future<Output = ()> + use<> {
        let mut mode = self.mode.clone();
        async move {
            let _ = mode.changed().await;
        }
    }

    async fn sign_in_changed(&self) {
        match &self.sign_in {
            Some(key) => key.sign_in_changed().await,
            None => std::future::pending().await,
        }
    }
}

/// Resolves when `fence` goes stale while `sent` is still unset, and never
/// after. The operation it is raced against sets `sent` in its own poll,
/// right before it hands the request to the channel, and a `select!` polls
/// one branch at a time: a poll of this future that sees `sent` unset
/// means the request has not left, so dropping the operation then sends
/// nothing.
async fn stale_before_send(fence: AdmissionFence, sent: &AtomicBool) {
    fence.stale().await;
    if sent.load(std::sync::atomic::Ordering::SeqCst) {
        std::future::pending::<()>().await;
    }
}

/// The program must exist and be executable, the folder must be one the
/// session can enter, and `tmux` must resolve to an absolute path, which is
/// printed as `T <path>`: the launch wrapper runs that path and looks nothing
/// up. This is an early, friendly refusal. The wrapper's own `cd` and `exec`
/// are the authority, since the host can change after this runs. Only the two
/// validated words reach `sh`, as arguments.
const LAUNCH_PRECHECK: &str = r#"[ -f "$1" ] && [ -x "$1" ] || exit 3; [ -z "$2" ] || cd -- "$2" 2>/dev/null || exit 4; t=$(command -v tmux) || exit 5; case $t in /*) [ -x "$t" ] || exit 5;; *) exit 5;; esac; printf 'T %s\n' "$t""#;

impl SshHosts {
    /// Checks the agent's executable and folder on the host, before anything
    /// is made. A folder that is missing would not stop tmux: it starts the
    /// session in the home folder, and the agent would get a wider write
    /// scope than the project. Refusing before the create, rather than
    /// checking `#{pane_current_path}` after it, means no session ever runs
    /// in the wrong place and none has to be ended.
    async fn check_launch_on_host(
        &self,
        host: &HostId,
        connection: &Arc<dyn SshConnection>,
        executable: &str,
        folder: Option<&str>,
    ) -> Result<String, TmuxError> {
        let command = launch_precheck_command(executable, folder).map_err(|e| exec_failure(&e))?;
        let output = self.exec_tmux(host, connection, &command).await?;
        match output.code {
            Some(0) if !output.truncated => {
                let text = std::str::from_utf8(&output.stdout).map_err(|_| unreadable())?;
                let path = text
                    .strip_suffix('\n')
                    .and_then(|line| line.strip_prefix("T "))
                    .ok_or_else(unreadable)?;
                if path.is_empty() {
                    // An answer with no path is no tmux.
                    Err(TmuxError::NotInstalled)
                } else if plain_path(path) {
                    Ok(path.to_owned())
                } else {
                    Err(TmuxError::Refused(
                        "tmux is at a path the launch cannot pass safely: use letters, digits and / . _ + @ : , - only"
                            .into(),
                    ))
                }
            }
            // No `tmux` to run, or none with an absolute path.
            Some(5) => Err(TmuxError::NotInstalled),
            Some(3) => Err(TmuxError::Refused(format!(
                "{executable} does not exist or cannot be run on the host"
            ))),
            Some(4) => Err(TmuxError::Refused(
                "the folder does not exist or cannot be entered on the host".into(),
            )),
            _ => Err(TmuxError::CheckFailed(
                "The host could not check the agent's program and folder.".into(),
            )),
        }
    }

    /// Makes a detached session that runs an agent, on `connection`, and
    /// returns its identity. Never attaches.
    ///
    /// The request is checked, then the program and folder on the host, then
    /// the session is made, then it is probed once: a program that ended at
    /// once is [`TmuxError::Refused`] and leaves nothing. A reply that is
    /// lost or unreadable is settled by the session's own token: a session
    /// that carries it is the answer. Where none can be found or asked for the
    /// result is [`TmuxError::Unconfirmed`]: the session may exist, and is
    /// never ended here, since the user may have attached it. The create is
    /// queued under `fence`: only if the saved hosts have not changed since
    /// the decision it marks.
    pub(crate) async fn start_agent_session(
        &self,
        host: &HostId,
        connection: &Arc<dyn SshConnection>,
        start: &AgentTmuxStart,
        sent: &Arc<AtomicBool>,
        fence: &AdmissionFence,
    ) -> Result<(TmuxSessionIdentity, Option<LaunchPane>), TmuxError> {
        check_create_request(start.session.as_str(), start.folder.as_deref())?;
        // The words are checked before the host is asked anything. The tmux
        // path then comes from the host, and is checked with them again
        // before the create.
        check_launch_words(start.agent.as_str(), &start.argv)?;
        let first = &start.argv[0];
        let tmux = self
            .check_launch_on_host(host, connection, first, start.folder.as_deref())
            .await?;
        let launch = Launch {
            cli: Some(start.cli),
            agent: start.agent.as_str(),
            argv: &start.argv,
            tmux: &tmux,
        };
        check_launch(&launch)?;
        let created = self
            .create_tmux_session(
                host,
                connection,
                &start.name,
                start.folder.as_deref(),
                start.session.as_str(),
                Some(&launch),
                None,
                sent,
                Some(fence),
            )
            .await;
        // `named`: the pane and process the reply that made the session gave.
        // A session found by its token has none, and its pane is read.
        let (identity, named) = match created {
            Ok(made) => made,
            // Nothing was sent before the request reached the channel, so
            // there is nothing to look for: a refusal or a failed version
            // check stands.
            Err(
                error
                @ (TmuxError::CheckFailed(_) | TmuxError::Refused(_) | TmuxError::Unconfirmed),
            ) if sent.load(std::sync::atomic::Ordering::SeqCst) => (
                self.settle_start(host, connection, start, error).await?,
                None,
            ),
            Err(other) => return Err(other),
        };
        // The pane tags itself as the launch makes it the agent, so the tag
        // is read, never written from here: nothing can be lost between the
        // create and the tag. The pane is the launch pane when the tag names
        // its own current pid.
        let pane = self
            .await_launch_pane(host, connection, &identity, launch.agent, named)
            .await?;
        tokio::time::sleep(AGENT_SETTLE).await;
        // No record is made of a launch whose pane is gone or dead, though its
        // session is still there.
        self.confirm_launch_pane(host, connection, &identity, launch.agent, pane)
            .await?;
        Ok((identity, pane))
    }

    /// Reads the session's panes once, in one invocation that runs only where
    /// the server and the session are the ones `identity` names.
    async fn list_launch_panes(
        &self,
        host: &HostId,
        connection: &Arc<dyn SshConnection>,
        identity: &TmuxSessionIdentity,
        launch: &str,
    ) -> PaneList {
        let Ok(command) = agent_pane_command(identity, launch) else {
            return PaneList::Unreadable;
        };
        let Ok(output) = self.exec_tmux(host, connection, &command).await else {
            return PaneList::Unreadable;
        };
        match std::str::from_utf8(&output.stdout) {
            Ok(text) if !output.truncated => read_pane_list(output.code, text),
            _ => PaneList::Unreadable,
        }
    }

    /// The pane the agent runs in: the one live pane of the session whose tag
    /// names the launch key and its own current pid, with that pid. `None`
    /// when the host cannot say or no pane does, and then a cancel is refused.
    /// One read, as a cancel makes it.
    async fn agent_pane(
        &self,
        host: &HostId,
        connection: &Arc<dyn SshConnection>,
        identity: &TmuxSessionIdentity,
        launch: &str,
    ) -> Option<LaunchPane> {
        match self
            .list_launch_panes(host, connection, identity, launch)
            .await
        {
            PaneList::Panes(lines) => launch_pane(&lines),
            PaneList::Gone | PaneList::Unreadable => None,
        }
    }

    /// Waits for the launch wrapper's tag after a create, up to
    /// [`LAUNCH_POLLS`] reads [`LAUNCH_POLL`] apart: at most that many exec
    /// calls for one start. The wrapper writes the tag before it becomes the
    /// agent, so it is there at once on a healthy host.
    ///
    /// `named` is the pane and process the create's reply gave: the tag must
    /// name that same pane and pid. Without a reply (a session found by its
    /// token after the reply was lost) the one tagged pane is the launch pane.
    /// What the reads say:
    ///
    /// - The launch pane is gone, or dead, or the session is: the launch failed
    ///   (the wrapper exits 97 when it cannot enter the folder and 98 when it
    ///   cannot write the tag or finds one). The session ends with its only
    ///   pane, unless the user keeps dead panes (`remain-on-exit on` or
    ///   `failed`): then the dead pane stays in its `tauminus-agent-*` session
    ///   with no row. Nothing here ends a session or touches the pane, since
    ///   only the user may, so the refusal says a dead pane was kept and that
    ///   the user can clear it.
    /// - After a lost reply, a tagged pane that is dead, or a session of which
    ///   every pane is dead, is a confirmed end as well: no live agent row is
    ///   made of it.
    /// - A host that cannot be asked, or a tag that does not come in time, says
    ///   nothing about the launch. With the reply's pane the start goes on with
    ///   that pane: its id and pid are the create's own, the cancel's guard
    ///   still needs the tag, and the process check judges the pane. Without a
    ///   reply the start is [`TmuxError::Unconfirmed`], the session may exist,
    ///   and a retry settles it; no row is made without a pane.
    async fn await_launch_pane(
        &self,
        host: &HostId,
        connection: &Arc<dyn SshConnection>,
        identity: &TmuxSessionIdentity,
        launch: &str,
        named: Option<LaunchPane>,
    ) -> Result<Option<LaunchPane>, TmuxError> {
        let unknown = || named.map(Some).ok_or(TmuxError::Unconfirmed);
        for attempt in 0..LAUNCH_POLLS {
            if attempt > 0 {
                tokio::time::sleep(LAUNCH_POLL).await;
            }
            match self
                .list_launch_panes(host, connection, identity, launch)
                .await
            {
                PaneList::Gone => return Err(launch_failed(None, false)),
                PaneList::Unreadable => return unknown(),
                PaneList::Panes(lines) => {
                    if let Some(found) = launch_pane(&lines) {
                        // The tag names a running pane. Another pid than the
                        // reply's is a pane replaced since: not verified.
                        return Ok(Some(found)
                            .filter(|found| named.is_none_or(|n| n == *found))
                            .or(named));
                    }
                    if let Some(named) = named {
                        match lines.iter().find(|line| line.id == named.id) {
                            None => return Err(launch_failed(None, false)),
                            // The pane the create named, dead and kept.
                            Some(PaneLine {
                                state: PaneState::Dead(status),
                                ..
                            }) => return Err(launch_failed(*status, true)),
                            Some(_) => {}
                        }
                    } else if let Some(Dead(status)) = confirmed_dead(&lines) {
                        return Err(launch_failed(status, true));
                    }
                }
            }
        }
        unknown()
    }

    /// After the settle delay, the launch pane is read again: the session may
    /// be there with its pane dead (`remain-on-exit`), and a probe of the
    /// session alone would call that a start. A pane that is gone, dead or
    /// another process (its pid is not the launch's) is a launch that failed,
    /// with no row, and the retained pane is left as it is. A host that cannot
    /// be asked says nothing. Without a known pane the session is probed.
    async fn confirm_launch_pane(
        &self,
        host: &HostId,
        connection: &Arc<dyn SshConnection>,
        identity: &TmuxSessionIdentity,
        launch: &str,
        pane: Option<LaunchPane>,
    ) -> Result<(), TmuxError> {
        let Some(pane) = pane else {
            let probed = self
                .probe_tmux_session(
                    host,
                    connection,
                    &identity.key,
                    Some(identity.created_seconds),
                )
                .await;
            // Gone, or another server now: the agent ended and its session with
            // it. Alive, or a host that cannot say now: the key is the host's
            // own, and the next scan decides.
            return if matches!(probed, Err(TmuxError::Changed(_))) {
                Err(launch_failed(None, false))
            } else {
                Ok(())
            };
        };
        match self
            .list_launch_panes(host, connection, identity, launch)
            .await
        {
            PaneList::Gone => Err(launch_failed(None, false)),
            PaneList::Unreadable => Ok(()),
            PaneList::Panes(lines) => match lines.iter().find(|line| line.id == pane.id) {
                None => Err(launch_failed(None, false)),
                Some(PaneLine {
                    state: PaneState::Dead(status),
                    ..
                }) => Err(launch_failed(*status, true)),
                Some(line) if line.pid != pane.pid => Err(launch_failed(None, false)),
                Some(_) => Ok(()),
            },
        }
    }

    /// A create was sent and its reply is unusable. Finds the session by its
    /// token, else says it may exist. A session that cannot be found is never
    /// ended: the host may hold it, and the user may have found it through the
    /// host's sessions and attached it, so nothing here proves it unused. It is
    /// surfaced as unconfirmed, and the retry or a reconcile of the runtime
    /// finds it by the token and lists it.
    async fn settle_start(
        &self,
        host: &HostId,
        connection: &Arc<dyn SshConnection>,
        start: &AgentTmuxStart,
        error: TmuxError,
    ) -> Result<TmuxSessionIdentity, TmuxError> {
        let token = start.session.as_str();
        match self
            .find_created_tmux_session(host, connection, token)
            .await
        {
            Ok(Some(identity)) => Ok(identity),
            // The host answered and no session carries the token.
            Ok(None) => Err(match error {
                TmuxError::Refused(_) => error,
                _ => TmuxError::Refused("no session was made for this start".into()),
            }),
            // The host could not be asked. An unusable reply looks like a
            // refusal and may be a lost reply, so every such case is a session
            // that may exist: the retry settles it by its token.
            Err(_) => Err(TmuxError::Unconfirmed),
        }
    }

    /// Runs `action` on the session `key` names after two checks of the key:
    /// a probe judges the instance and the id, and the action runs in one
    /// tmux invocation whose guard holds the server's pid and start time and
    /// the session's id and creation second, so a server that restarted
    /// between the two does nothing.
    async fn act_on_agent_session(
        &self,
        host: &HostId,
        connection: &Arc<dyn SshConnection>,
        key: &SessionKey,
        action: &Guarded,
        sent: &Arc<AtomicBool>,
    ) -> Result<(), TmuxError> {
        let probe = self.probe_tmux_session(host, connection, key, None).await?;
        let identity = TmuxSessionIdentity {
            key: key.clone(),
            created_seconds: probe.created,
        };
        match self
            .run_guarded_tmux(host, connection, &identity, action, sent)
            .await?
        {
            Acted::Done => Ok(()),
            Acted::Mismatch => Err(TmuxError::Changed(Change::Mismatch)),
            Acted::NoServer => Err(TmuxError::Changed(Change::NotRunning)),
            Acted::Unclear => Err(TmuxError::Unconfirmed),
        }
    }

    /// The link an agent action uses: one that is open and authorized
    /// already. It never logs in and never prompts, so starting an agent
    /// cannot open a connection of its own.
    pub(super) async fn agent_link(&self, host: &HostRef) -> Result<AgentLink, AgentRuntimeError> {
        let unavailable = |reason: String| AgentRuntimeError::Unavailable(reason);
        let HostRef::Saved(id) = host else {
            return Err(unavailable(
                "agent sessions run in tmux on a saved host: This computer has no tmux runtime yet"
                    .into(),
            ));
        };
        let mode = self.connections.gate(id).mode.subscribe();
        let admitted = *mode.borrow();
        let key = self.logins.live_key(id).await.map_err(unavailable)?;
        let connection = self
            .connections
            .authorized_live_by(&key, admitted)
            .map_err(|e| unavailable(e.to_string()))?
            .ok_or_else(|| unavailable("the host is not connected: connect to it first".into()))?;
        Ok(AgentLink {
            host: id.clone(),
            connection,
            mode,
            sign_in: Some(key),
        })
    }

    /// Resolve the lease first, then verify the lifetime captured under the host
    /// book lock. Any lease obtained after replacement fails this check. After
    /// it succeeds, all I/O uses this particular connection.
    pub(super) async fn launch_lease(
        &self,
        host: &HostRef,
        expected: Option<&crate::ports::AgentLink>,
    ) -> Result<AgentLink, AgentRuntimeError> {
        let lease = self.agent_link(host).await?;
        if expected.is_some_and(crate::ports::AgentLink::retired) {
            return Err(AgentRuntimeError::Unavailable(
                "the saved host link was removed".into(),
            ));
        }
        Ok(lease)
    }

    /// Opens one agent on the already-authorized saved login. The transport
    /// checks the fence at exec, after the PTY request, and owns no mux client.
    /// With `staging`, the launch data reaches the host first, on the stdin
    /// of a channel with no PTY, so `command` stays the same size whatever
    /// the agent's arguments. When the agent does not open, the staged file is
    /// removed in the background.
    pub async fn open_plain_agent(
        &self,
        host: &HostRef,
        expected: Option<&crate::ports::AgentLink>,
        size: tauminus_domain::TerminalSize,
        command: &str,
        staging: Option<&PlainStaging>,
    ) -> Result<crate::ports::TerminalStream, AgentRuntimeError> {
        let link = self.launch_lease(host, expected).await?;
        let admission = self
            .agent_admission
            .get()
            .ok_or_else(|| AgentRuntimeError::Unavailable("host policy unavailable".into()))?;
        let fence = admission.admit(&link.host).await?;
        let channels = self.exec_channels(&link.host, &link.connection);
        let start = async {
            if let Some(staging) = staging {
                stage_plain(&channels, &link.connection, staging, &fence).await?;
            }
            link.connection
                .open_agent_pty(size, command, &fence)
                .await
                .map_err(|error| AgentRuntimeError::Failed(error.to_string()))
        };
        let opened = tokio::select! {
            biased;
            () = link.revoked() => Err(AgentRuntimeError::Unavailable("host disconnected".into())),
            () = link.sign_in_changed() => Err(AgentRuntimeError::Unavailable("saved host login changed".into())),
            opened = start => opened,
        };
        if opened.is_err()
            && let Some(staging) = staging
        {
            let connection = Arc::clone(&link.connection);
            let remove = staging.remove.clone();
            tokio::spawn(async move {
                let _ = run_command(
                    &channels,
                    OpenClass::Regular,
                    &connection,
                    &remove,
                    STAGE_OUTPUT,
                    STAGE_TIMEOUT,
                )
                .await;
            });
        }
        opened
    }

    /// Starts an agent over `link`, raced against the host being disabled
    /// and its sign-in changing, as End and rename are: once the request was
    /// sent the result is [`TmuxError::Unconfirmed`], before it the cause.
    pub(crate) async fn start_on(
        &self,
        link: &AgentLink,
        start: &AgentTmuxStart,
    ) -> Result<(TmuxSessionIdentity, Option<LaunchPane>), TmuxError> {
        // The decision whether the host takes an agent is made here, for this
        // start, before the host is touched. The fence it returns is what
        // queues the create: the check that the saved hosts have not changed
        // and the queueing of the command are one step (see
        // [`AdmissionFence`]), so a guard turned on is either before it, and
        // nothing is sent, or after it, and the start was admitted. Nothing
        // decided earlier (the early refusal of the guard wrapper) is what a
        // send relies on.
        let Some(admission) = self.agent_admission.get() else {
            return Err(TmuxError::CheckFailed(
                "nothing decides whether an agent may start on this host".into(),
            ));
        };
        let fence = admission.admit(&link.host).await.map_err(|error| {
            TmuxError::CheckFailed(match error {
                AgentRuntimeError::Unavailable(reason)
                | AgentRuntimeError::Failed(reason)
                | AgentRuntimeError::MayExist(reason)
                | AgentRuntimeError::Full(reason) => reason,
                AgentRuntimeError::NotFound => "the host is not known".into(),
            })
        })?;
        let sent = Arc::new(AtomicBool::new(false));
        // The queueing is checked against the decision at the moment of the
        // send (above). This only ends a start early, before it opens a
        // channel, when the hosts changed during the waits that come first.
        // After the send the host holds a session, and the start goes on to
        // read it and give the record: an edit of the saved hosts then is no
        // reason to forget it (a guard turned on after the send leaves a
        // listed row that can be cancelled, which a guarded host allows). A
        // revocation of the host or its login is a different cause and still
        // ends the wait, as `Unconfirmed`.
        let start_unless_stale = async {
            tokio::select! {
                biased;
                () = stale_before_send(fence.clone(), &sent) => Err(TmuxError::CheckFailed(
                    "the saved hosts were edited before the agent was started: \
                     nothing was started, start again"
                        .into(),
                )),
                started = self.start_agent_session(&link.host, &link.connection, start, &sent, &fence) => {
                    started
                }
            }
        };
        interruptible(
            &sent,
            link.revoked(),
            link.sign_in_changed(),
            start_unless_stale,
        )
        .await
    }

    /// Sends `cancel` to the session `key` names over `link`, under the same
    /// race.
    pub(crate) async fn send_on(
        &self,
        link: &AgentLink,
        key: &SessionKey,
        pane: LaunchPane,
        cancel: CancelKey,
        launch: &str,
    ) -> Result<(), TmuxError> {
        let sent = Arc::new(AtomicBool::new(false));
        interruptible(
            &sent,
            link.revoked(),
            link.sign_in_changed(),
            self.act_on_agent_session(
                &link.host,
                &link.connection,
                key,
                &Guarded::SendKey {
                    key: cancel,
                    pane,
                    launch: launch.to_owned(),
                },
                &sent,
            ),
        )
        .await
    }

    /// Looks for the session made with `token` over `link`, under the same
    /// race, and reads its launch pane (the one tagged `launch`). `None` when
    /// the host listed its sessions and none carries the token.
    pub(crate) async fn find_on(
        &self,
        link: &AgentLink,
        token: &str,
        launch: &str,
    ) -> Result<Option<(TmuxSessionIdentity, Option<LaunchPane>)>, TmuxError> {
        let sent = Arc::new(AtomicBool::new(false));
        interruptible(&sent, link.revoked(), link.sign_in_changed(), async {
            let Some(identity) = self
                .find_created_tmux_session(&link.host, &link.connection, token)
                .await?
            else {
                return Ok(None);
            };
            // A session found by its token is adopted as a live agent only
            // with its launch pane read from the tag. A launch pane that is
            // confirmed dead is no live agent: nothing is adopted and the
            // session is left alone. A read that says nothing (the host did not
            // answer, or the tag is not there yet) is in doubt: the start
            // stays unconfirmed and a later look settles it.
            match self
                .list_launch_panes(&link.host, &link.connection, &identity, launch)
                .await
            {
                PaneList::Panes(lines) => {
                    if let Some(pane) = launch_pane(&lines) {
                        Ok(Some((identity, Some(pane))))
                    } else if confirmed_dead(&lines).is_some() {
                        Ok(None)
                    } else {
                        Err(TmuxError::Unconfirmed)
                    }
                }
                PaneList::Gone => Ok(None),
                PaneList::Unreadable => Err(TmuxError::Unconfirmed),
            }
        })
        .await
    }

    /// The launch pane of the session `key` names over `link`, under the same
    /// race, after the key is verified: the one tagged `launch`. `None` when no
    /// pane is, or the host cannot list.
    pub(crate) async fn pane_of_on(
        &self,
        link: &AgentLink,
        key: &SessionKey,
        launch: &str,
    ) -> Result<Option<LaunchPane>, TmuxError> {
        let sent = Arc::new(AtomicBool::new(false));
        interruptible(&sent, link.revoked(), link.sign_in_changed(), async {
            let probe = self
                .probe_tmux_session(&link.host, &link.connection, key, None)
                .await?;
            let identity = TmuxSessionIdentity {
                key: key.clone(),
                created_seconds: probe.created,
            };
            Ok(self
                .agent_pane(&link.host, &link.connection, &identity, launch)
                .await)
        })
        .await
    }
}

/// What a failed tmux action means to the agent runtime. A session another
/// server holds under that id, or one that ended, is a session the runtime
/// does not hold. A request that was sent and whose result is not known is a
/// session that may exist, never "unavailable".
pub(crate) fn agent_error(error: TmuxError) -> AgentRuntimeError {
    match error {
        TmuxError::Changed(_) => AgentRuntimeError::NotFound,
        TmuxError::CheckFailed(reason) => AgentRuntimeError::Unavailable(reason),
        TmuxError::NotInstalled | TmuxError::NotStarted => AgentRuntimeError::Unavailable(
            "tmux is not installed on this host, or not on its login shell's PATH".into(),
        ),
        TmuxError::TooOld(version) => AgentRuntimeError::Unavailable(format!(
            "tmux {version} is too old to start agent sessions: 3.2 or later is needed"
        )),
        TmuxError::Connect(error) => AgentRuntimeError::Unavailable(error.to_string()),
        TmuxError::Unconfirmed => AgentRuntimeError::MayExist(
            "the start may have made a session: start the same agent again to find it".into(),
        ),
        TmuxError::Refused(reason) => AgentRuntimeError::Failed(reason),
        other => AgentRuntimeError::Failed(other.to_string()),
    }
}

/// The panes of every session on the server, one line each: the server and
/// session the pane is in, the pane's id and pid, and `-` for a pane that runs
/// or `x<status>:<signal>` for a dead one the user keeps (either number is
/// empty when tmux has none). One command for all of a host's agents.
pub(crate) const FORMAT_PROCESS: &str = "Q #{pid} #{start_time} #{session_id} #{pane_id} #{pane_pid} #{?pane_dead,x#{pane_dead_status}:#{pane_dead_signal},-}";

/// The most bytes of the pane list: about 15 000 panes.
const PROCESS_OUTPUT: usize = 1024 * 1024;

/// One pane line of [`FORMAT_PROCESS`].
struct ProcessLine {
    instance: String,
    pane: LaunchPane,
    ended: Option<(Option<i32>, Option<i32>)>,
}

/// Reads the reply of the pane list. Every line must read, or the reply is no
/// evidence. `None` for a server that is not there: no pane runs. O(n).
fn read_process_lines(code: Option<i32>, text: &str) -> Result<Option<Vec<ProcessLine>>, ()> {
    if code == Some(1) && no_server(text.trim_end_matches('\n')) {
        return Ok(None);
    }
    if code != Some(0) {
        return Err(());
    }
    let number = |text: &str| {
        let plain = !text.is_empty()
            && text.len() <= 9
            && text.bytes().all(|b| b.is_ascii_digit())
            && (text == "0" || !text.starts_with('0'));
        plain.then(|| text.parse::<u32>().ok()).flatten()
    };
    let body = text.strip_suffix('\n').ok_or(())?;
    let mut lines = Vec::new();
    for line in body.split('\n') {
        let rest = line.strip_prefix("Q ").ok_or(())?;
        let mut fields = rest.split(' ');
        let (Some(pid), Some(start), Some(session), Some(pane), Some(pane_pid), Some(state), None) = (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        ) else {
            return Err(());
        };
        let (pid, start) = (
            number(pid).ok_or(())?,
            start.parse::<u64>().map_err(|_| ())?,
        );
        tmux_session_id(session).ok_or(())?;
        let pane = number(pane.strip_prefix('%').ok_or(())?).ok_or(())?;
        // A pane with no process (`split-window -I` makes one) reports pid 0: an
        // ordinary pane. No target is bound to a pid of 0, so it ends nobody.
        let pane_pid = number(pane_pid).ok_or(())?;
        let ended = match state {
            "-" => None,
            dead => {
                let (status, signal) = dead
                    .strip_prefix('x')
                    .and_then(|d| d.split_once(':'))
                    .ok_or(())?;
                let part = |text: &str| {
                    if text.is_empty() {
                        Ok(None)
                    } else {
                        number(text)
                            .and_then(|n| i32::try_from(n).ok())
                            .map(Some)
                            .ok_or(())
                    }
                };
                Some((part(status)?, part(signal)?))
            }
        };
        lines.push(ProcessLine {
            instance: format!("tmux:{pid}:{start}"),
            pane: LaunchPane {
                id: PaneId(pane),
                pid: pane_pid,
            },
            ended,
        });
    }
    Ok(Some(lines))
}

/// What the pane list says of each target. A target is running only while a
/// pane with its id, in its session on its server, still has the pid it had at
/// launch. A session that is not listed, a pane that is not in it, a pane
/// with another pid (respawned) and a server that is another one are all an
/// end, with no status; a dead pane the user keeps gives its status and
/// signal. O(targets * panes).
fn process_verdicts(
    lines: Option<&[ProcessLine]>,
    targets: &[ProcessTarget],
) -> Vec<(SessionKey, ProcessVerdict)> {
    let ended = |code, signal| ProcessVerdict::Ended { code, signal };
    targets
        .iter()
        .map(|target| {
            let verdict = lines
                .and_then(|lines| {
                    // The verified server and the pane's id: whichever session
                    // the pane is in now, since a pane moved to another session
                    // (`join-pane`, `move-pane`) keeps its id and its process.
                    lines.iter().find(|line| {
                        line.instance == target.key.instance.as_str()
                            && line.pane.id == target.pane.id
                    })
                })
                .map_or(ended(None, None), |line| {
                    if line.pane.pid != target.pane.pid {
                        ended(None, None)
                    } else if let Some((code, signal)) = line.ended {
                        ended(code, signal)
                    } else {
                        ProcessVerdict::Running
                    }
                });
            (target.key.clone(), verdict)
        })
        .collect()
}

impl SshHosts {
    /// One read of the host's panes over `link`, under the same race as the
    /// other agent actions, and a verdict for each of `targets`. Nothing is
    /// changed on the host.
    pub(crate) async fn check_processes_on(
        &self,
        link: &AgentLink,
        targets: &[ProcessTarget],
    ) -> Result<Vec<(SessionKey, ProcessVerdict)>, AgentRuntimeError> {
        let command = default_tmux_command(["list-panes", "-a", "-F", FORMAT_PROCESS])
            .map_err(|e| agent_error(exec_failure(&e)))?;
        let sent = Arc::new(AtomicBool::new(false));
        let output = interruptible(&sent, link.revoked(), link.sign_in_changed(), async {
            self.exec_tmux_capped(&link.host, &link.connection, &command, PROCESS_OUTPUT)
                .await
        })
        .await
        .map_err(agent_error)?;
        let text = std::str::from_utf8(&output.stdout)
            .ok()
            .filter(|_| !output.truncated)
            .ok_or_else(|| agent_error(unreadable()))?;
        let lines =
            read_process_lines(output.code, text).map_err(|()| agent_error(unreadable()))?;
        Ok(process_verdicts(lines.as_deref(), targets))
    }
}

impl ProcessCheck for SshHosts {
    fn check<'a>(
        &'a self,
        host: &'a HostRef,
        targets: &'a [ProcessTarget],
    ) -> BoxFuture<'a, Result<Vec<(SessionKey, ProcessVerdict)>, AgentRuntimeError>> {
        Box::pin(async move {
            let link = self.agent_link(host).await?;
            self.check_processes_on(&link, targets).await
        })
    }
}

impl AgentTmux for SshHosts {
    fn start<'a>(
        &'a self,
        host: &'a HostRef,
        expected: Option<&'a crate::ports::AgentLink>,
        start: &'a AgentTmuxStart,
    ) -> BoxFuture<'a, Result<AgentTmuxCreated, AgentRuntimeError>> {
        Box::pin(async move {
            let link = self.launch_lease(host, expected).await?;
            let (made, pane) = self.start_on(&link, start).await.map_err(agent_error)?;
            Ok(AgentTmuxCreated {
                key: made.key,
                witness: made.created_seconds,
                pane,
            })
        })
    }

    fn send_key<'a>(
        &'a self,
        session: &'a SessionKey,
        pane: Option<LaunchPane>,
        key: CancelKey,
        launch: &'a LaunchToken,
    ) -> BoxFuture<'a, Result<(), AgentRuntimeError>> {
        Box::pin(async move {
            // The session's active pane may be another window's: a key goes to
            // the agent's own pane or nowhere.
            let pane = pane.ok_or_else(|| {
                AgentRuntimeError::Unavailable(
                    "the pane of this agent is not known, so no key is sent".into(),
                )
            })?;
            let link = self.agent_link(&session.host).await?;
            self.send_on(&link, session, pane, key, launch.as_str())
                .await
                .map_err(|error| match error {
                    // The session exists: only the key's arrival is unknown.
                    TmuxError::Unconfirmed => AgentRuntimeError::Failed(
                        "the cancel key was sent and its result is not known".into(),
                    ),
                    // The host's guard failed: the pane is not the one the agent
                    // was launched in, as it was launched. It ended, its process
                    // was replaced, or it was moved to another session.
                    TmuxError::Changed(Change::Mismatch) => AgentRuntimeError::Failed(
                        "the agent's pane is no longer in this session with the process it was launched with (it ended, was replaced or was moved): no key was sent"
                            .into(),
                    ),
                    other => agent_error(other),
                })
        })
    }

    fn pane_of<'a>(
        &'a self,
        session: &'a SessionKey,
        launch: &'a LaunchToken,
    ) -> BoxFuture<'a, Result<Option<LaunchPane>, AgentRuntimeError>> {
        Box::pin(async move {
            let link = self.agent_link(&session.host).await?;
            self.pane_of_on(&link, session, launch.as_str())
                .await
                .map_err(agent_error)
        })
    }

    fn find<'a>(
        &'a self,
        host: &'a HostRef,
        expected: Option<&'a crate::ports::AgentLink>,
        session: &'a LaunchToken,
        agent: &'a LaunchToken,
    ) -> BoxFuture<'a, Result<Option<AgentTmuxCreated>, AgentRuntimeError>> {
        Box::pin(async move {
            let link = self.launch_lease(host, expected).await?;
            let found = self
                .find_on(&link, session.as_str(), agent.as_str())
                .await
                .map_err(agent_error)?;
            Ok(found.map(|(identity, pane)| AgentTmuxCreated {
                key: identity.key,
                witness: identity.created_seconds,
                pane,
            }))
        })
    }
}

/// The one tmux invocation of an action on a session: the action runs only
/// where the guard holds in the server's own queue. For a key to a pane the
/// guard also holds the pane's id, the pid of the process in it and the launch
/// key the pane was tagged with, and the target is the pane. A pane that is
/// gone, that another session now has, that is not the one the agent was
/// launched in (a shell that is left when the agent's pane ended) or that runs
/// another process now (`respawn-pane -k` keeps the id and the tag) answers
/// `MISMATCH` and gets nothing. The binding is the server's identity, the
/// pane's id and the pane's pid, and the launch wrapper wrote the tag
/// (`<launch key>:<pid>`) as the pane became the agent. The tag guards against
/// a pane that was replaced or reused, not against the agent itself or other
/// code that runs as this user: they can run `tmux set-option -p` as well.
pub(crate) fn guarded_command(
    identity: &TmuxSessionIdentity,
    action: &Guarded,
) -> Result<String, TmuxError> {
    let (id, guard) = identity_guard(identity)
        .ok_or_else(|| TmuxError::CheckFailed("The session identity is not a tmux one.".into()))?;
    let (target, guard, then) = match action {
        Guarded::Rename(name) => (
            format!("{id}:"),
            guard,
            format!("rename-session -t '{id}' '{}'", name.as_str()),
        ),
        Guarded::End => (format!("{id}:"), guard, format!("kill-session -t '{id}'")),
        Guarded::TitleOptions => (
            format!("{id}:"),
            guard,
            format!(
                "show-options -t '{id}' set-titles ; show-options -t '{id}' set-titles-string ; display-message -p T"
            ),
        ),
        Guarded::TitleSignal { tty, nonce, save } => {
            if !client_tty_ok(tty)
                || nonce.len() != 32
                || !nonce.bytes().all(|b| b.is_ascii_hexdigit())
            {
                return Err(TmuxError::Refused(
                    "the screen check names no client".into(),
                ));
            }
            (
                format!("{id}:"),
                guard,
                title_signal_text(&id, tty, nonce, *save),
            )
        }
        Guarded::TitleRestore => (format!("{id}:"), guard, title_restore_text(&id)),
        Guarded::SendKey { key, pane, launch } => {
            if !token_ok(launch) {
                return Err(TmuxError::Refused("the agent key is not 128 bits".into()));
            }
            let pid = pane.pid;
            let pane = pane.id.to_string();
            (
                pane.clone(),
                format!(
                    "#{{&&:{guard},#{{&&:#{{==:#{{pane_id}},{pane}}},#{{&&:#{{==:#{{pane_pid}},{pid}}},#{{==:#{{{LAUNCH_PANE_OPTION}}},{launch}:{pid}}}}}}}}}"
                ),
                format!("send-keys -t '{pane}' {}", key.tmux_name()),
            )
        }
    };
    default_tmux_command([
        "if-shell",
        "-F",
        "-t",
        &target,
        &guard,
        &then,
        "display-message -p MISMATCH",
    ])
    .map_err(|e| exec_failure(&e))
}

/// The tmux command that lists the panes of a session, one line each:
/// `K %N <pid> <state> <0|1>`. The state is `-` for a pane that runs and
/// `x<status>` for a dead one (the status is empty when a signal ended it).
/// The `1` says the pane's `@tauminus_launch` equals `<launch>:<the pane's own
/// current pid>`: the tag the wrapper wrote names this very process. Only that
/// comparison is printed: the option's own text, which a program in the pane
/// can set, never reaches the reply, and the pid printed is tmux's own number.
fn list_panes_text(id: &str, launch: &str) -> String {
    format!(
        "list-panes -s -t '{id}' -F 'K #{{pane_id}} #{{pane_pid}} #{{?pane_dead,x#{{pane_dead_status}},-}} #{{==:#{{{LAUNCH_PANE_OPTION}}},{launch}:#{{pane_pid}}}}'"
    )
}

/// The command that lists the panes of the session as [`list_panes_text`]
/// says, when the identity holds in the server's own queue.
fn agent_pane_command(identity: &TmuxSessionIdentity, launch: &str) -> Result<String, TmuxError> {
    let (id, guard) = identity_guard(identity)
        .ok_or_else(|| TmuxError::CheckFailed("The session identity is not a tmux one.".into()))?;
    if !token_ok(launch) {
        return Err(TmuxError::Refused("the agent key is not 128 bits".into()));
    }
    default_tmux_command([
        "if-shell",
        "-F",
        "-t",
        &format!("{id}:"),
        &guard,
        &list_panes_text(&id, launch),
        "display-message -p MISMATCH",
    ])
    .map_err(|e| exec_failure(&e))
}

/// Whether a pane runs, or ended and was kept (`remain-on-exit`, the user's
/// own setting, which is never changed here) with the status it ended by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PaneState {
    Running,
    Dead(Option<u32>),
}

/// One line of the pane list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PaneLine {
    id: PaneId,
    pid: u32,
    state: PaneState,
    /// The tag names the launch key and this pane's own current pid.
    tagged: bool,
}

/// What a read of a session's panes said.
#[derive(Debug, PartialEq, Eq)]
enum PaneList {
    Panes(Vec<PaneLine>),
    /// The guard failed (another server, another session) or no server runs:
    /// the session is not there.
    Gone,
    /// The host could not answer, or the reply is not in the documented shape.
    Unreadable,
}

/// Reads the reply of [`agent_pane_command`]. Every line must read: a reply
/// with one line out of shape is unreadable, never a partial list. O(n).
fn read_pane_list(code: Option<i32>, text: &str) -> PaneList {
    match (code, text) {
        (Some(0), "MISMATCH\n") => return PaneList::Gone,
        (Some(1), text) if no_server(text.trim_end_matches('\n')) => return PaneList::Gone,
        (Some(0), _) => {}
        _ => return PaneList::Unreadable,
    }
    let Some(body) = text.strip_suffix('\n') else {
        return PaneList::Unreadable;
    };
    let number = |text: &str| {
        let plain = !text.is_empty()
            && text.len() <= 9
            && text.bytes().all(|b| b.is_ascii_digit())
            && (text == "0" || !text.starts_with('0'));
        plain.then(|| text.parse::<u32>().ok()).flatten()
    };
    let mut lines = Vec::new();
    for line in body.split('\n') {
        let Some(rest) = line.strip_prefix("K %") else {
            return PaneList::Unreadable;
        };
        let mut fields = rest.split(' ');
        let (Some(id), Some(pid), Some(state), Some(flag), None) = (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        ) else {
            return PaneList::Unreadable;
        };
        let state = match state {
            "-" => Some(PaneState::Running),
            "x" => Some(PaneState::Dead(None)),
            dead => dead
                .strip_prefix('x')
                .and_then(number)
                .map(|status| PaneState::Dead(Some(status))),
        };
        let tagged = match flag {
            "0" => Some(false),
            "1" => Some(true),
            _ => None,
        };
        let (Some(id), Some(pid), Some(state), Some(tagged)) = (
            number(id),
            // A pane with no process (`split-window -I`) reports pid 0: ordinary.
            number(pid),
            state,
            tagged,
        ) else {
            return PaneList::Unreadable;
        };
        lines.push(PaneLine {
            id: PaneId(id),
            pid,
            state,
            tagged,
        });
    }
    PaneList::Panes(lines)
}

/// The launch pane of a session: the one pane that runs and whose tag names
/// the launch key and its own current pid, with that pid. Nothing is a pane
/// when no pane is (the agent's pane ended and a shell is what is left, the
/// pane was respawned and its pid is not the tag's, or the tag is not written
/// yet) or when several are.
fn launch_pane(lines: &[PaneLine]) -> Option<LaunchPane> {
    let mut found = None;
    for line in lines
        .iter()
        .filter(|line| line.tagged && line.state == PaneState::Running && line.pid > 0)
    {
        if found.is_some() {
            return None;
        }
        found = Some(LaunchPane {
            id: line.id,
            pid: line.pid,
        });
    }
    found
}

/// A launch pane that ended, with the status the host kept of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Dead(Option<u32>);

/// Whether the panes of a session show that the launch ended: a pane that was
/// tagged for the launch is dead, or every pane of the session is. The status
/// is the dead pane's when there is exactly one dead pane. Used where the reply
/// of the create is not there to name the pane. O(n).
fn confirmed_dead(lines: &[PaneLine]) -> Option<Dead> {
    let dead = |line: &&PaneLine| matches!(line.state, PaneState::Dead(_));
    let status = |line: &PaneLine| match line.state {
        PaneState::Dead(status) => status,
        PaneState::Running => None,
    };
    if let Some(line) = lines.iter().find(|line| line.tagged && dead(line)) {
        return Some(Dead(status(line)));
    }
    if !lines.is_empty() && lines.iter().all(|line| dead(&line)) {
        return Some(Dead(if lines.len() == 1 {
            status(&lines[0])
        } else {
            None
        }));
    }
    None
}

/// The launch pane as [`launch_pane`] reads it from a reply. O(n).
#[cfg(test)]
fn read_agent_pane(code: Option<i32>, text: &str) -> Option<LaunchPane> {
    match read_pane_list(code, text) {
        PaneList::Panes(lines) => launch_pane(&lines),
        PaneList::Gone | PaneList::Unreadable => None,
    }
}

/// Why a launch that ended at once ended, as far as the host says. The
/// wrapper's own exit statuses are known only when the user keeps dead panes
/// (`remain-on-exit`), which is never changed here: otherwise the session ends
/// with its pane and the words are the general ones.
fn launch_failed(status: Option<u32>, kept: bool) -> TmuxError {
    let why = match status {
        Some(EXIT_FOLDER) => "the agent exited at once: it could not enter its folder on the host",
        Some(EXIT_TAG) => "the agent exited at once: its launch could not tag its pane",
        _ => "the agent exited at once",
    };
    TmuxError::Refused(if kept {
        // Fixed words, never the pane's text. Nothing ends the session: it is
        // the user's to clear.
        format!(
            "{why}. Your tmux settings (remain-on-exit) kept its dead pane in a tauminus-agent session: close that pane or session in tmux to clear it"
        )
    } else {
        why.to_owned()
    })
}

/// What the session says of being an agent's: its own marker, and the panes
/// that carry a launch tag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AgentMarks {
    /// The session carries `TAUMINUS_AGENT`.
    pub(crate) session: bool,
    /// The session's own marker read as a launch key: its value is exactly 32 hex
    /// digits. The start sets it to the launch key of the agent it made. `None`
    /// for a marker that holds anything else (a marker is still a marker, and the
    /// session still an agent's, but it names no launch).
    pub(crate) session_key: Option<String>,
    /// The agent CLI the session's `TAUMINUS_AGENT_CLI` names, as a start sets it
    /// (the closed id of the CLI it launched). `None` when the variable is absent
    /// (a session an earlier version started) or holds anything that is not
    /// exactly one id of the closed list: the text is cut to `[a-z0-9-]` by the
    /// host's tmux, and its length must equal the length of the original.
    pub(crate) session_cli: Option<AgentCli>,
    /// Each pane of the session and whether it carries `@tauminus_launch`.
    pub(crate) panes: Vec<(PaneId, bool)>,
    /// The panes whose tag is `<32 hex>:<pid>` with the pane's own current pid:
    /// the launch key and the pane, as the launch wrapper wrote them. A pane
    /// that is the agent's is here; one whose tag was copied from another pane,
    /// or whose process changed, is not.
    pub(crate) launches: Vec<(String, LaunchPane)>,
}

impl AgentMarks {
    /// The session is an agent's when its marker is there or any pane's tag
    /// is. A pane that carries a tag is refused a password wherever it sits,
    /// and one terminal (tmux's own client) shows every pane of the session, so
    /// the whole attach is an agent's then. A plain pane (no tag, in a session
    /// with no marker) is not: an agent a user started by hand in a pane of
    /// their own, which no launch wrapper tagged, cannot be told from a shell and
    /// is not an agent's pane here.
    pub(crate) fn agent(&self) -> bool {
        self.session || self.panes.iter().any(|(_, tagged)| *tagged)
    }
}

/// The command that prints the length of the session's `TAUMINUS_AGENT` and its
/// hex digits as `A <digits> <hex>`, the length of its `TAUMINUS_AGENT_CLI` and
/// the characters of it that are `a-z`, `0-9` or `-` as `C <digits> <text>`, and,
/// one line each, for every pane `P %<pane> <length of the
/// tag> <the tag's hex digits> <the pane's pid>`, when the identity holds in the
/// server's own queue. The tag is printed with every character but `0-9a-f`
/// removed by tmux, so what runs in the pane cannot put anything else in the
/// reply (see `Command::PaneLaunch`).
fn agent_marker_command(identity: &TmuxSessionIdentity) -> Result<String, TmuxError> {
    let (id, guard) = identity_guard(identity)
        .ok_or_else(|| TmuxError::CheckFailed("The session identity is not a tmux one.".into()))?;
    // The command names the session itself: `if-shell` runs it for the
    // client's current session otherwise, which may be another one. Both reads
    // are in the one branch, so the identity holds for both.
    let then = format!(
        "display-message -p -t '{id}' 'A #{{n:#{{TAUMINUS_AGENT}}}} #{{s/[^0-9a-f]//:TAUMINUS_AGENT}}' ; display-message -p -t '{id}' 'C #{{n:#{{TAUMINUS_AGENT_CLI}}}} #{{s/[^a-z0-9-]//:TAUMINUS_AGENT_CLI}}' ; list-panes -s -t '{id}' -F 'P #{{pane_id}} #{{n:#{{{LAUNCH_PANE_OPTION}}}}} #{{s/[^0-9a-f]//:{LAUNCH_PANE_OPTION}}} #{{pane_pid}}'"
    );
    default_tmux_command([
        "if-shell",
        "-F",
        "-t",
        &format!("{id}:"),
        &guard,
        &then,
        "display-message -p MISMATCH",
    ])
    .map_err(|e| exec_failure(&e))
}

/// A length as the host prints it: 1 to 9 digits.
fn length_of(n: &str) -> Option<u64> {
    Some(n)
        .filter(|n| !n.is_empty() && n.len() <= 9 && n.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|n| n.parse::<u64>().ok())
}

/// Reads the reply of [`agent_marker_command`]: the session's marker is there
/// when its length is above zero, then one line per pane, which is tagged when
/// the tag's length is above zero. Anything but the documented shapes is a
/// failed check, never "not an agent's". O(panes).
fn read_agent_marks(code: Option<i32>, text: &str) -> Result<AgentMarks, TmuxError> {
    match (code, text) {
        (Some(0), "MISMATCH\n") => return Err(TmuxError::Changed(Change::Mismatch)),
        (Some(0), _) => {}
        (Some(1), text) if no_server(text.trim_end_matches('\n')) => {
            return Err(TmuxError::Changed(Change::NotRunning));
        }
        _ => return Err(unreadable()),
    }
    let length = length_of;
    let body = text.strip_suffix('\n').ok_or_else(unreadable)?;
    let mut lines = body.split('\n');
    let first = lines
        .next()
        .and_then(|line| line.strip_prefix("A "))
        .ok_or_else(unreadable)?;
    let (marker, marker_hex) = first.split_once(' ').ok_or_else(unreadable)?;
    let marker = length(marker).ok_or_else(unreadable)?;
    if !marker_hex
        .bytes()
        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(unreadable());
    }
    // The line of the CLI, after the marker's: the one reading of what the start
    // set. A reply without it (the replies of the tests that predate it) names none.
    let rest: Vec<&str> = lines.collect();
    let (cli_line, pane_lines) = match rest.first() {
        Some(line) if line.starts_with("C ") => (Some(&line[2..]), &rest[1..]),
        _ => (None, &rest[..]),
    };
    let session_cli = match cli_line {
        Some(line) => {
            let (length, text) = line.split_once(' ').ok_or_else(unreadable)?;
            let length = length_of(length).ok_or_else(unreadable)?;
            if !text
                .bytes()
                .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
            {
                return Err(unreadable());
            }
            // Equal lengths: nothing but the cut text was in the variable.
            (usize::try_from(length).is_ok_and(|length| length == text.len()))
                .then(|| AgentCli::from_id(text))
                .flatten()
        }
        None => None,
    };
    let session = marker > 0;
    // The marker is a key only when nothing but its 32 hex digits is in it: the
    // length counts every character, the hex digits are what is left of them.
    let session_key = (marker == 32 && marker_hex.len() == 32).then(|| marker_hex.to_owned());
    let mut panes = Vec::new();
    let mut launches = Vec::new();
    for line in pane_lines {
        let rest = line.strip_prefix("P %").ok_or_else(unreadable)?;
        let fields: Vec<&str> = rest.split(' ').collect();
        let [id, tag, hex, pid] = fields[..] else {
            return Err(unreadable());
        };
        let id = Some(id)
            .filter(|id| !id.is_empty() && id.len() <= 9 && id.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|id| id.parse::<u32>().ok())
            .ok_or_else(unreadable)?;
        let tagged = length(tag).ok_or_else(unreadable)? > 0;
        // The pane's own pid, a canonical decimal: 0 for a pane with no process
        // (`split-window -I`), which is an ordinary pane and no launch pane.
        let pid = Some(pid)
            .filter(|pid| *pid == "0" || !pid.starts_with('0'))
            .and_then(length)
            .and_then(|pid| u32::try_from(pid).ok())
            .ok_or_else(unreadable)?;
        if !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err(unreadable());
        }
        panes.push((PaneId(id), tagged));
        // `<32 hex key><decimal pid>`: the pid the tag names is the pane's own.
        if pid > 0 && hex.len() > 32 && hex.is_char_boundary(32) {
            let (key, tag_pid) = hex.split_at(32);
            if tag_pid == pid.to_string() {
                launches.push((
                    key.to_owned(),
                    LaunchPane {
                        id: PaneId(id),
                        pid,
                    },
                ));
            }
        }
    }
    Ok(AgentMarks {
        session,
        session_key,
        session_cli,
        panes,
        launches,
    })
}

/// An action that runs only on the verified server and session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Guarded {
    Rename(SessionName),
    End,
    /// One key to one pane of the session, which the server checks is the
    /// pane and is in the session.
    SendKey {
        key: CancelKey,
        /// The pane and the pid of the process in it, both of which must still
        /// hold.
        pane: LaunchPane,
        /// The launch key the pane's `@tauminus_launch` must name together with
        /// the pid: `<launch key>:<pid>`, as the launch wrapper wrote it.
        launch: String,
    },
    /// Prints which of `set-titles` and `set-titles-string` the session
    /// sets itself, one `show-options` line each, then `T`. A screen check
    /// reads it first, to put back what it changes as it was.
    TitleOptions,
    /// Sets the title of this app's own tmux client, the one on terminal
    /// `tty`, to `nonce`: the session's `set-titles` on, and its
    /// `set-titles-string` a format that is `nonce` for that client and the
    /// session's own title for every other one. With `save`, it first keeps
    /// both options' values and whether the session set each one itself
    /// (unless a check that never ended kept them already), and asks for the
    /// client's whole screen again. tmux writes a client's title just
    /// before a full redraw, in a pass that starts only once the client's
    /// output buffer is empty, so the second nonce's title comes after every
    /// byte of the redraw that followed the first's.
    TitleSignal {
        tty: String,
        nonce: String,
        save: Option<TitleOptions>,
    },
    /// Puts back the two options a [`Guarded::TitleSignal`] kept, as they
    /// were: the session's own value, or none when it had none. Nothing when
    /// none were kept.
    TitleRestore,
}

/// Which of the title options a session sets itself, rather than taking
/// the global value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TitleOptions {
    pub(crate) set_titles: bool,
    pub(crate) string: bool,
}

/// The session's user options a screen check keeps the title options in
/// while it runs: the two values, and `l` (the session's own) or `i`
/// (inherited) for each.
const SAVED_TITLES: &str = "@tauminus-check-titles";
const SAVED_SET_TITLES: &str = "@tauminus-check-set-titles";
const SAVED_FROM: &str = "@tauminus-check-saved";

/// Reads the reply of [`Guarded::TitleOptions`]: at most one `set-titles`
/// line and one `set-titles-string` line, in that order, then `T`, and
/// nothing else. O(n) in the text.
fn read_title_options(code: Option<i32>, text: &str) -> Result<TitleOptions, TmuxError> {
    match (code, text) {
        (Some(0), "MISMATCH\n") => Err(TmuxError::Changed(Change::Mismatch)),
        (Some(0), text) => {
            let body = if text == "T\n" {
                ""
            } else {
                text.strip_suffix("\nT\n").ok_or_else(unreadable)?
            };
            let lines: Vec<&str> = body.lines().collect();
            let set_titles = lines.first().is_some_and(|l| l.starts_with("set-titles "));
            let rest = &lines[usize::from(set_titles)..];
            let string = rest
                .first()
                .is_some_and(|l| l.starts_with("set-titles-string "));
            if rest.len() != usize::from(string) {
                return Err(unreadable());
            }
            Ok(TitleOptions { set_titles, string })
        }
        (Some(1), text) if no_server(text.trim_end_matches('\n')) => {
            Err(TmuxError::Changed(Change::NotRunning))
        }
        _ => Err(unreadable()),
    }
}

/// The `set-titles-string` that is `nonce` for the client on `tty` and the
/// kept string, expanded as the session's own, for any other client.
fn title_format(tty: &str, nonce: &str) -> String {
    format!("#{{?#{{==:#{{client_tty}},{tty}}},{nonce},#{{E:{SAVED_TITLES}}}}}")
}

/// What [`Guarded::TitleSignal`] runs on session `id`.
fn title_signal_text(id: &str, tty: &str, nonce: &str, save: Option<TitleOptions>) -> String {
    let set = format!(
        "set -t '{id}' set-titles on ; set -t '{id}' set-titles-string '{}'",
        title_format(tty, nonce)
    );
    let Some(save) = save else {
        return set;
    };
    let from = |own: bool| if own { 'l' } else { 'i' };
    format!(
        "if -F '#{{==:#{{{SAVED_FROM}}},}}' {{ set -F -t '{id}' {SAVED_TITLES} '#{{set-titles-string}}' ; set -F -t '{id}' {SAVED_SET_TITLES} '#{{set-titles}}' ; set -t '{id}' {SAVED_FROM} '{}{}' }} ; {set} ; refresh-client -t '{tty}'",
        from(save.set_titles),
        from(save.string),
    )
}

/// What [`Guarded::TitleRestore`] runs on session `id`.
fn title_restore_text(id: &str) -> String {
    format!(
        "if -F '#{{{SAVED_FROM}}}' {{ if -F '#{{m:l?,#{{{SAVED_FROM}}}}}' {{ set -F -t '{id}' set-titles '#{{{SAVED_SET_TITLES}}}' }} {{ set -u -t '{id}' set-titles }} ; if -F '#{{m:?l,#{{{SAVED_FROM}}}}}' {{ set -F -t '{id}' set-titles-string '#{{{SAVED_TITLES}}}' }} {{ set -u -t '{id}' set-titles-string }} ; set -u -t '{id}' {SAVED_TITLES} ; set -u -t '{id}' {SAVED_SET_TITLES} ; set -u -t '{id}' {SAVED_FROM} }}"
    )
}

/// A client terminal's path as `tty` prints it: `/dev/` and at most 64 bytes
/// of a path's plain characters, so it goes into a tmux command between
/// single quotes as is.
pub(crate) fn client_tty_ok(tty: &str) -> bool {
    tty.len() <= 64
        && tty.strip_prefix("/dev/").is_some_and(|rest| {
            !rest.is_empty()
                && !rest.contains("..")
                && rest
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'.' | b'-'))
        })
}

fn unreadable() -> TmuxError {
    TmuxError::CheckFailed("The reply of tmux could not be read.".into())
}

fn exec_failure(error: &ExecError) -> TmuxError {
    TmuxError::CheckFailed(match error {
        ExecError::Unreachable(_) => "The host could not be reached.".to_owned(),
        ExecError::TimedOut => "The host did not answer within 15 s.".to_owned(),
        ExecError::Spawn(_) => "The command could not start on the host.".to_owned(),
        ExecError::ScopeChanged(_) => "The host changed during the check.".to_owned(),
        ExecError::Cancelled => "The check was cancelled.".to_owned(),
        ExecError::Unresolved(_) => "The check did not receive a final result.".to_owned(),
    })
}

/// How a command finds the server and prints.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Wire {
    /// `-S` on the default socket: never creates a socket directory. The
    /// locale is C, so tmux's own messages read as documented.
    Listing,
    /// One server version, including when an older server retains the client's stdout.
    Version,
    /// `-L default`: creates the socket directory, for the one command that
    /// may start a server.
    Starting,
    /// A client that draws on the channel's PTY: the user's locale stays.
    Client,
}

/// The folder tmux keeps its default socket in is checked before `-S` names a
/// socket in it. `-S` skips the check tmux makes of its own folder, so on a
/// shared host another account could create `tmux-<uid>` first and run a
/// server there. The folder, when it exists, must be a real directory (not a
/// link), ours, and closed to others and not writable by the group, as tmux
/// itself requires of the folder it makes. A missing folder is a missing
/// server, as before. It exits with [`UNSAFE_SOCKET_FOLDER`] otherwise.
const GUARD: &str = r#"d="${TMUX_TMPDIR:-/tmp}/tmux-$uid"; if [ -e "$d" ] || [ -L "$d" ]; then [ -d "$d" ] && [ ! -L "$d" ] && [ -O "$d" ] || exit 126; case $(ls -ldn "$d") in d??????---*) ;; *) exit 126;; esac; case $(ls -ldn "$d") in d????w*) exit 126;; esac; fi;"#;

/// The status the guard exits with for a socket folder that is not safe.
const UNSAFE_SOCKET_FOLDER: i32 = 126;

pub(super) fn tmux_command<'a>(
    wire: Wire,
    args: impl IntoIterator<Item = &'a str>,
) -> Result<String, ExecError> {
    remote_command(&tmux_request(wire, args))
}

/// Lists the running default server's version, in the same private socket directory as a
/// session scan. Query the server directly, including when it has no sessions.
pub(crate) fn server_version_request() -> ExecRequest {
    // On 3.1c, list-commands can expand a global format without a pane, but
    // invoking it directly starts a temporary server. if-shell requires a live one.
    let mut request = tmux_request(
        Wire::Version,
        [
            "if-shell",
            "-F",
            "1",
            "list-commands -F '#{?#{==:#{command_list_name},list-sessions},#{version},}'",
        ],
    );
    request.live_only = true;
    request
}

pub(crate) enum ServerVersion {
    Stopped,
    Running(String),
}

impl ServerVersion {
    pub(crate) fn running(&self) -> Option<&str> {
        match self {
            Self::Running(version) => Some(version),
            Self::Stopped => None,
        }
    }
}

pub(crate) fn read_server_version(output: &ExecOutput) -> Option<ServerVersion> {
    if output.truncated || output.stopped_at_cap || output.post_pin_error.is_some() {
        return None;
    }
    let text = std::str::from_utf8(&output.stdout).ok()?;
    if output.code == Some(1) && no_server(text) {
        return Some(ServerVersion::Stopped);
    }
    let mut lines = text.lines();
    let version = lines.next()?.trim_end_matches('\r');
    if output.code != Some(0)
        || version.len() > 32
        || !version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+' | b'_'))
        || TmuxVersion::parse(version).is_none()
        || lines.next().is_some()
    {
        return None;
    }
    Some(ServerVersion::Running(version.to_owned()))
}

/// The version in `tmux -V`'s reply (`tmux 3.1c`), at most 32 characters of
/// a version's alphabet, so the status can show it as is.
fn read_client_version(output: &ExecOutput) -> Result<String, TmuxError> {
    let text = std::str::from_utf8(&output.stdout).map_err(|_| unreadable())?;
    let found = (output.code == Some(0))
        .then(|| text.strip_suffix('\n')?.strip_prefix("tmux "))
        .flatten()
        .filter(|version| {
            version.len() <= 32
                && version
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+' | b'_'))
                && TmuxVersion::parse(version).is_some()
        });
    match found {
        Some(version) => Ok(version.to_owned()),
        None if output.code == Some(127) => Err(TmuxError::NotInstalled),
        None => Err(unreadable()),
    }
}

fn tmux_request<'a>(wire: Wire, args: impl IntoIterator<Item = &'a str>) -> ExecRequest {
    let script = match wire {
        Wire::Listing => {
            format!(r#"uid=$(id -u) || exit 125; {GUARD} exec tmux -S "$d/default" "$@" 2>&1"#)
        }
        Wire::Version => {
            // A pre-3.2 server can retain the stdout fd sent by a newer client.
            // Finish on the client's status even when its pipe stays open at the peer.
            format!(
                r#"uid=$(id -u) || exit 125; {GUARD}
{{ tmux -S "$d/default" "$@" 2>&1; printf '\n#status %s\n' "$?"; }} |
awk '/^#status [0-9]+$/ {{ done=1; status=$2; exit }} NF {{ print }} END {{ exit done ? status : 125 }}'"#
            )
        }
        // The client's own terminal is read once, and written in place of
        // @TTY@ in the arguments that name it, so what the server writes goes
        // to this attempt and to no other client.
        Wire::Client => format!(
            r#"uid=$(id -u) || exit 125; {GUARD} T=$(tty) || exit 125; n=$#; while [ $n -gt 0 ]; do a=$1; shift; case $a in *@TTY@*) a=${{a%%@TTY@*}}$T${{a#*@TTY@}};; esac; set -- "$@" "$a"; n=$((n-1)); done; exec tmux -S "$d/default" "$@" 2>&1"#
        ),
        Wire::Starting => r#"exec tmux -L default "$@" 2>&1"#.to_owned(),
    };
    let mut words = vec!["sh".to_owned(), "-c".to_owned(), script, "sh".to_owned()];
    words.extend(args.into_iter().map(str::to_owned));
    let mut request = ExecRequest::new(words);
    // A command that may start the server leaves its locale alone: the server
    // keeps the environment it starts with, and every window made later,
    // the user's own included, would inherit `LC_ALL=C`. The reply of the
    // create is ASCII whatever the locale. The listing commands never start
    // a server.
    if wire == Wire::Listing {
        request.env = vec![("LC_ALL".into(), "C".into())];
    }
    request.env_remove = [
        "TMUX",
        "TMUX_PANE",
        "HC_SESSION",
        "HC_SOCKET",
        "HC_TERMINAL_ID",
    ]
    .map(str::to_owned)
    .to_vec();
    request
}

fn default_tmux_command<'a>(args: impl IntoIterator<Item = &'a str>) -> Result<String, ExecError> {
    tmux_command(Wire::Listing, args)
}

fn created_tmux_command<'a>(args: impl IntoIterator<Item = &'a str>) -> Result<String, ExecError> {
    tmux_command(Wire::Starting, args)
}

/// The session id and the format that is true only on the server and session
/// the identity names: pid and start time of the server, id and creation
/// second of the session. `None` when the identity is not a tmux one.
fn identity_guard(identity: &TmuxSessionIdentity) -> Option<(String, String)> {
    let (pid, start) = identity
        .key
        .instance
        .as_str()
        .strip_prefix("tmux:")?
        .split_once(':')?;
    let id = identity.key.runtime_id.as_str();
    if !tmux_id(id) {
        return None;
    }
    let created = identity.created_seconds;
    let server = format!("#{{&&:#{{==:#{{pid}},{pid}}},#{{==:#{{start_time}},{start}}}}}");
    let session =
        format!("#{{&&:#{{==:#{{session_id}},{id}}},#{{==:#{{session_created}},{created}}}}}");
    Some((id.to_owned(), format!("#{{&&:{server},{session}}}")))
}

/// How an attach reaches tmux.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Attach<'a> {
    /// `-C`, for a channel with no PTY. `agent`: the session is an agent's.
    Control { agent: bool },
    /// tmux's own client on a PTY; `-u` when the host's character set is
    /// UTF-8. The guard prints `TAUMINUS-ATTACH <nonce>` once it passed,
    /// immediately before the attach, and the reader takes nothing else as
    /// the acknowledgement: a greeting the login shell prints cannot know it.
    /// `sync` (tmux 3.2 and later) gives the client the `sync` feature, so
    /// tmux brackets its redraw with synchronized-output marks and the reader
    /// knows where the first screen ends. `agent`: the session is an agent's.
    Pty {
        utf8: bool,
        nonce: &'a str,
        sync: bool,
        agent: bool,
    },
}

/// The acknowledgement of this attempt: an operating system command that the
/// guarded command's own shell writes to this attempt's terminal once the
/// attach succeeded (`attach-session` ran, and the commands after it run only
/// then). Private, invisible in a terminal, and made of the attempt's nonce.
pub(crate) fn attach_acknowledgement(nonce: &str) -> Vec<u8> {
    format!("\u{1b}]777;tauminus-ack;{nonce}\u{7}").into_bytes()
}

/// Where tmux's own client begins on this attempt's terminal: the outer
/// shell writes it right before it runs tmux, so what comes before is the
/// login's (a banner, a shell's startup output) and what follows is tmux's.
/// Made of the attempt's nonce, as the acknowledgement. This is the marker's
/// start: the shell ends it with `;`, the client's terminal as `tty` prints
/// it, and BEL, so a screen check can name this client to tmux.
pub(crate) fn attach_start(nonce: &str) -> Vec<u8> {
    format!("\u{1b}]777;tauminus-start;{nonce}").into_bytes()
}

/// What this attempt prints when the guard failed and nothing attached.
pub(crate) fn attach_refusal(nonce: &str) -> Vec<u8> {
    format!("MISMATCH {nonce}").into_bytes()
}

/// A shell snippet for the server's `run-shell` that writes `text` to this
/// attempt's own terminal, `@TTY@`, which the outer shell fills in. The nonce
/// is built from two parts at run time, so the whole marker is in no echo or
/// error message. Both parts are in the command line, which any account on
/// the host can read with `ps`, so the marker can be forged by one. It stops
/// a greeting, a prompt or stray output from being taken for the
/// acknowledgement. It is not authentication. What keeps the attach on the
/// verified session is tmux itself, which runs the guard in its own queue.
fn write_to_own_tty(nonce: &str, text: &str) -> String {
    let (first, second) = nonce.split_at(nonce.len() / 2);
    format!("run-shell 'A={first}; B={second}; printf \"{text}\" > @TTY@'")
}

/// The command that attaches to the identified session, and only to it. The
/// check and the attach run in one server queue, so a server that restarted
/// and reused the id between the probe and this channel's open prints
/// `MISMATCH` and attaches nothing. `-d` is never passed: another client
/// keeps its view.
pub(crate) fn verified_tmux_attach(
    identity: &TmuxSessionIdentity,
    how: Attach<'_>,
) -> Option<String> {
    let (id, guard) = identity_guard(identity)?;
    let (wire, flags): (Wire, Vec<&str>) = match how {
        Attach::Control { .. } => (Wire::Listing, vec!["-u", "-C"]),
        Attach::Pty { utf8, sync, .. } => {
            let mut flags = Vec::new();
            if utf8 {
                flags.push("-u");
            }
            if sync {
                flags.extend(["-T", "sync"]);
            }
            (Wire::Client, flags)
        }
    };
    // An agent session is attached with `-E`: tmux then does not apply its
    // `update-environment` list to the session, which would overwrite the
    // empty SSH_AUTH_SOCK and the rest the create gave it with this client's
    // own, and a window or pane made in the session later would carry them.
    let (Attach::Control { agent } | Attach::Pty { agent, .. }) = how;
    let attach_session = if agent {
        format!("attach-session -E -t '{id}'")
    } else {
        format!("attach-session -t '{id}'")
    };
    let (attach, otherwise) = match how {
        Attach::Pty { nonce, .. } => {
            // A nonce is hex: nothing in it needs a quote.
            if !nonce.bytes().all(|b| b.is_ascii_hexdigit()) || nonce.len() < 32 {
                return None;
            }
            // The acknowledgement comes after attach-session, in the same
            // queue: a failed attach stops the queue before it, and it is
            // written to our own terminal, whichever client tmux would call
            // the current one. A failed guard writes its own refusal.
            (
                format!(
                    "{attach_session} ; {}",
                    write_to_own_tty(nonce, "\\033]777;tauminus-ack;$A$B\\007")
                ),
                write_to_own_tty(nonce, "MISMATCH $A$B\\n"),
            )
        }
        Attach::Control { .. } => (attach_session, "display-message -p MISMATCH".to_owned()),
    };
    let target = format!("{id}:");
    let args = flags
        .iter()
        .copied()
        .chain(["if-shell", "-F", "-t", &target, &guard, &attach, &otherwise]);
    let mut request = tmux_request(wire, args);
    if let Attach::Pty { nonce, .. } = how {
        // The start of tmux's output on this terminal, written by the outer
        // shell right before it runs tmux. The nonce is in two parts, so the
        // whole marker is in no echo of the command.
        let (first, second) = nonce.split_at(nonce.len() / 2);
        let script = request.argv.get_mut(2)?;
        if script.matches("exec tmux").count() != 1 {
            return None;
        }
        *script = script.replacen(
            "exec tmux",
            &format!(
                "printf '\\033]777;tauminus-start;%s%s;%s\\007' {first} {second} \"$T\"; exec tmux"
            ),
            1,
        );
    }
    remote_command(&request).ok()
}

fn parse(host: &HostId, output: &ExecOutput) -> Result<TmuxSessionScan, ExecError> {
    if output.truncated {
        return Err(ExecError::Spawn(
            "the tmux session list exceeded its output limit".into(),
        ));
    }
    let text = std::str::from_utf8(&output.stdout).map_err(|_| invalid_listing())?;
    match output.code {
        Some(1) if no_server(text) => return Ok(TmuxSessionScan::NotRunning),
        Some(127) => return Ok(TmuxSessionScan::NotInstalled),
        Some(UNSAFE_SOCKET_FOLDER) => {
            return Err(ExecError::Spawn(
                "The default tmux socket folder is not private to this account, so it was not used."
                    .into(),
            ));
        }
        Some(0) => {}
        _ => {
            return Err(ExecError::Spawn(
                "The default tmux server could not be checked.".into(),
            ));
        }
    }

    let mut seen = HashSet::new();
    let mut sessions: Vec<TmuxSessionIdentity> = Vec::new();
    for line in text.lines() {
        if sessions.len() == MAX_SESSIONS {
            return Err(ExecError::Spawn(
                "the tmux session list contained too many sessions".into(),
            ));
        }
        let mut fields = line.split_ascii_whitespace();
        let pid: u32 = positive(fields.next()).ok_or_else(invalid_listing)?;
        let start: u64 = positive(fields.next()).ok_or_else(invalid_listing)?;
        let id = fields
            .next()
            .filter(|id| tmux_id(id))
            .ok_or_else(invalid_listing)?;
        let created_seconds: u64 = positive(fields.next()).ok_or_else(invalid_listing)?;
        if fields.next().is_some() || !seen.insert(id) {
            return Err(invalid_listing());
        }
        let instance = RuntimeInstance::tmux(pid, start);
        if sessions
            .first()
            .is_some_and(|session| session.key.instance != instance)
        {
            return Err(invalid_listing());
        }
        let runtime_id = RuntimeId::parse(id).map_err(|_| invalid_listing())?;
        sessions.push(TmuxSessionIdentity {
            key: SessionKey::new(HostRef::Saved(host.clone()), instance, runtime_id),
            created_seconds,
        });
    }
    Ok(TmuxSessionScan::Sessions(sessions))
}

fn positive<T: std::str::FromStr>(value: Option<&str>) -> Option<T> {
    let value = value?;
    if value.starts_with('0') || !value.bytes().all(|digit| digit.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

fn tmux_id(value: &str) -> bool {
    tmux_session_id(value).is_some()
}

fn no_server(text: &str) -> bool {
    let line = text.trim_end_matches(['\r', '\n']);
    if line.contains(['\r', '\n']) {
        return false;
    }
    line.strip_prefix("no server running on ")
        .or_else(|| {
            line.strip_prefix("error connecting to ")?
                .strip_suffix(" (No such file or directory)")
        })
        .is_some_and(|socket| socket.starts_with('/') && socket.ends_with("/default"))
}

fn invalid_listing() -> ExecError {
    ExecError::Spawn("the tmux session identities could not be verified".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(text: &str, code: Option<i32>) -> ExecOutput {
        ExecOutput {
            post_pin_error: None,
            code,
            stdout: text.as_bytes().to_vec(),
            stderr: Vec::new(),
            stopped_at_cap: false,
            truncated: false,
        }
    }

    /// A tmux server of its own for a test: its sockets live under a
    /// temporary `TMUX_TMPDIR`, no other server is reached, and the sessions
    /// it holds are killed one by one when the value drops, which ends it
    /// (a server with no session exits). `None` where tmux 3.2 or later is
    /// not installed.
    #[cfg(unix)]
    /// The `tmux` the tests run, as an absolute path: what the host's check
    /// gives the launch wrapper.
    fn tmux_path() -> String {
        std::env::var_os("PATH")
            .and_then(|path| {
                std::env::split_paths(&path)
                    .map(|dir| dir.join("tmux"))
                    .find(|file| file.is_file())
            })
            .map_or_else(
                || "/usr/bin/tmux".to_owned(),
                |file| file.to_string_lossy().into_owned(),
            )
    }

    struct RealTmux {
        dir: std::path::PathBuf,
    }

    #[cfg(unix)]
    impl RealTmux {
        async fn new(tag: &str) -> Option<Self> {
            let version = tokio::process::Command::new("tmux")
                .arg("-V")
                .output()
                .await
                .ok()?;
            let text = String::from_utf8_lossy(&version.stdout).into_owned();
            let usable = text
                .strip_prefix("tmux ")
                .and_then(|v| TmuxVersion::parse(v.trim_end()))
                .is_some_and(|v| v >= TmuxVersion::MIN);
            if !usable {
                return None;
            }
            let dir =
                std::env::temp_dir().join(format!("tauminus-rt-{}-{tag}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Some(Self { dir })
        }

        /// Runs a command line the app built, through `sh`, here.
        async fn sh(
            &self,
            command: &str,
            env: &[(&str, &std::ffi::OsStr)],
        ) -> (Option<i32>, String) {
            let mut run = tokio::process::Command::new("sh");
            run.args(["-c", command])
                .env("TMUX_TMPDIR", &self.dir)
                .env_remove("TMUX")
                .current_dir(&self.dir);
            for (name, value) in env {
                run.env(name, value);
            }
            let out = run.output().await.unwrap();
            (
                out.status.code(),
                String::from_utf8_lossy(&out.stdout).into_owned(),
            )
        }

        /// The identity of the session a create printed.
        #[expect(
            clippy::unused_self,
            clippy::needless_pass_by_value,
            reason = "reads as a step of the server it asked, and takes the reply it got"
        )]
        fn identity(
            &self,
            name: &SessionName,
            reply: (Option<i32>, String),
        ) -> TmuxSessionIdentity {
            let (instance, id, created_seconds) = read_created_with_pane(name, reply.0, &reply.1)
                .map(|(instance, id, created, _)| (instance, id, created))
                .or_else(|_| read_created(name, reply.0, &reply.1))
                .unwrap_or_else(|e| panic!("{e}: {:?}", reply.1));
            TmuxSessionIdentity {
                key: SessionKey::new(HostRef::Saved(HostId::parse("web").unwrap()), instance, id),
                created_seconds,
            }
        }

        /// A program that writes the bytes it is sent, as they come, to the
        /// file it is given.
        fn catcher(&self) -> String {
            use std::os::unix::fs::PermissionsExt;
            let path = self.dir.join("catch.sh");
            std::fs::write(&path, "#!/bin/sh\nstty raw -echo\nexec cat > \"$1\"\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path.to_string_lossy().into_owned()
        }

        /// The panes of a session, each with its pid and whether its tag
        /// names `launch` and its own current pid, read straight from the
        /// server.
        fn panes(&self, session: &str, launch: &str) -> Vec<(String, u32, bool)> {
            let format = format!(
                "#{{pane_id}} #{{pane_pid}} #{{==:#{{{LAUNCH_PANE_OPTION}}},{launch}:#{{pane_pid}}}}"
            );
            self.tmux(&["list-panes", "-s", "-t", session, "-F", &format])
                .1
                .lines()
                .map(|line| {
                    let mut fields = line.split(' ');
                    (
                        fields.next().unwrap().to_owned(),
                        fields.next().unwrap().parse().unwrap(),
                        fields.next() == Some("1"),
                    )
                })
                .collect()
        }

        /// A launch as the app makes it: the create, then the reads of the
        /// panes until the wrapper's tag shows. Returns the session, the pane
        /// the reply named and the pane the tag verified, if one did.
        async fn launch(
            &self,
            name: &SessionName,
            launch: &Launch<'_>,
            token: &str,
        ) -> (TmuxSessionIdentity, LaunchPane, Option<LaunchPane>) {
            let (identity, named) = self.launch_unread(name, launch, token).await;
            let mut read = None;
            for _ in 0..60 {
                let reply = self
                    .sh(&agent_pane_command(&identity, launch.agent).unwrap(), &[])
                    .await;
                read = read_agent_pane(reply.0, &reply.1);
                if read.is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            (identity, named, read)
        }

        /// The create alone, as when its reply is lost after the session was
        /// made: the session and the pane the reply named.
        async fn launch_unread(
            &self,
            name: &SessionName,
            launch: &Launch<'_>,
            token: &str,
        ) -> (TmuxSessionIdentity, LaunchPane) {
            let args = new_session_args(name, token, None, Some(launch));
            let command = created_tmux_command(args.iter().map(String::as_str)).unwrap();
            let created = self.sh(&command, &[]).await;
            assert_eq!(created.0, Some(0), "the create ran clean: {created:?}");
            let identity = self.identity(name, created.clone());
            let (.., named) = read_created_with_pane(name, created.0, &created.1).unwrap();
            (identity, named)
        }

        /// A plain tmux command on this server, outside the app's builders. It
        /// runs from `drop` too, which cannot wait on a task.
        #[expect(
            clippy::disallowed_methods,
            reason = "a blocking call is what a test's drop needs"
        )]
        fn tmux(&self, args: &[&str]) -> (Option<i32>, String) {
            let out = std::process::Command::new("tmux")
                .args(["-L", "default"])
                .args(args)
                .env("TMUX_TMPDIR", &self.dir)
                .env_remove("TMUX")
                .output()
                .unwrap();
            (
                out.status.code(),
                String::from_utf8_lossy(&out.stdout).into_owned(),
            )
        }
    }

    #[cfg(unix)]
    impl Drop for RealTmux {
        fn drop(&mut self) {
            for id in self
                .tmux(&["list-sessions", "-F", "#{session_id}"])
                .1
                .lines()
            {
                self.tmux(&["kill-session", "-t", id]);
            }
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// The agent marker on the real tmux: only its being there counts, a
    /// value that looks like "off", a format or a command is still the
    /// marker, and nothing in it runs or reaches the reply.
    #[tokio::test]
    #[cfg(unix)]
    async fn the_agent_marker_is_read_on_a_real_tmux_whatever_the_value() {
        let Some(real) = RealTmux::new("marker").await else {
            return;
        };
        let cases: [(&str, Option<&str>, bool); 8] = [
            ("absent", None, false),
            ("empty", Some(""), false),
            ("token", Some("fedcba9876543210fedcba9876543210"), true),
            ("zero", Some("0"), true),
            ("command", Some("#(touch HACKED)"), true),
            ("format", Some("#{pid}#{session_id}"), true),
            ("comma", Some("x,y}"), true),
            ("unicode", Some("agent\u{1f916}"), true),
        ];
        for (name, value, expected) in cases {
            let session = SessionName::parse(name).unwrap();
            let environment = value.map(|v| format!("TAUMINUS_AGENT={v}"));
            let mut args = vec!["new-session", "-d", "-P", "-F", FORMAT_CREATED, "-s", name];
            if let Some(environment) = &environment {
                args.extend(["-e", environment]);
            }
            args.extend(["--", "/bin/sleep", "30"]);
            let command = created_tmux_command(args).unwrap();
            let identity = real.identity(&session, real.sh(&command, &[]).await);
            let reply = real
                .sh(&agent_marker_command(&identity).unwrap(), &[])
                .await;
            let marks = read_agent_marks(reply.0, &reply.1).unwrap();
            assert_eq!(marks.session, expected, "{name}: {reply:?}");
            // The pane carries no tag: the session's marker is the whole of it.
            assert_eq!(marks.agent(), expected, "{name}: {reply:?}");
            assert!(marks.panes.iter().all(|(_, tagged)| !tagged), "{name}");
            // The reply holds numbers and nothing of the value.
            assert!(
                reply.1.starts_with("A ") && only_numbers_and_hex(&reply.1),
                "{reply:?}"
            );
        }
        assert!(!real.dir.join("HACKED").exists());

        // A guard that fails prints MISMATCH and reads nothing: the id of
        // another creation second.
        let session = SessionName::parse("stale").unwrap();
        let command = created_tmux_command([
            "new-session",
            "-d",
            "-P",
            "-F",
            FORMAT_CREATED,
            "-s",
            "stale",
            "--",
            "/bin/sleep",
            "30",
        ])
        .unwrap();
        let mut identity = real.identity(&session, real.sh(&command, &[]).await);
        identity.created_seconds += 1;
        let reply = real
            .sh(&agent_marker_command(&identity).unwrap(), &[])
            .await;
        assert!(matches!(
            read_agent_marks(reply.0, &reply.1),
            Err(TmuxError::Changed(Change::Mismatch))
        ));
    }

    #[test]
    fn the_agent_marker_reply_is_read_in_its_documented_shapes_only() {
        const KEY: &str = "fedcba9876543210fedcba9876543210";
        let marks = |text: &str| read_agent_marks(Some(0), text);
        let one = marks(&format!("A 32 {KEY}\nP %1 0  4242\n")).unwrap();
        assert!(one.session && one.agent() && one.panes == [(PaneId(1), false)]);
        assert_eq!(one.session_key.as_deref(), Some(KEY));
        assert_eq!(one.launches.len(), 0);
        // A marker that holds more than its key, or less, is a marker and no key.
        for text in [
            format!("A 33 {KEY}\n"),
            "A 24 c1\n".to_owned(),
            "A 5 abcde\n".to_owned(),
        ] {
            let odd = marks(&text).unwrap();
            assert!(odd.session && odd.session_key.is_none(), "{text:?}");
        }
        let none = marks("A 0 \nP %1 0  10\nP %7 0  11\n").unwrap();
        assert!(!none.agent() && none.session_key.is_none());
        let tagged = marks(&format!("A 0 \nP %1 0  10\nP %7 41 {KEY}4242 4242\n")).unwrap();
        assert!(!tagged.session && tagged.agent());
        assert_eq!(tagged.panes, [(PaneId(1), false), (PaneId(7), true)]);
        // The launch pane: the tag names the key and the pane's own pid.
        assert_eq!(
            tagged.launches,
            [(
                KEY.to_owned(),
                LaunchPane {
                    id: PaneId(7),
                    pid: 4242
                }
            )]
        );
        // A tag with another pid, a short one and a bare key name no launch pane.
        for hex in [format!("{KEY}77"), KEY[..31].to_owned(), KEY.to_owned()] {
            let other = marks(&format!("A 0 \nP %7 41 {hex} 4242\n")).unwrap();
            assert!(other.agent() && other.launches.is_empty(), "{hex}");
        }
        // A pane with no process reports pid 0: an ordinary pane when it has no
        // tag, and a tagged pane (protected) that is no launch pane when it has one.
        let empty = marks("A 0 \nP %1 0  0\n").unwrap();
        assert!(!empty.agent() && empty.launches.is_empty());
        let tagged_empty = marks(&format!("A 0 \nP %1 41 {KEY}0 0\n")).unwrap();
        assert!(tagged_empty.agent() && tagged_empty.launches.is_empty());
        assert_eq!(marks("A 0 \n").unwrap().panes.len(), 0);
        assert!(matches!(
            marks("MISMATCH\n"),
            Err(TmuxError::Changed(Change::Mismatch))
        ));
        assert!(matches!(
            read_agent_marks(Some(1), "no server running on /tmp/tmux-1000/default\n"),
            Err(TmuxError::Changed(Change::NotRunning))
        ));
        for text in [
            "",
            "A \n",
            "A x \n",
            "A 3",
            "A 3 abc\nA 4 abcd\n",
            "A -1 \n",
            "B 3 abc\n",
            "A 3\n",
            "A 3 zz\n",
            "A 3 abc \n",
            "A 3 abc\nP %1\n",
            "A 3 abc\nP %1 0\n",
            "A 3 abc\nP %1 0 4242\n",
            "A 3 abc\nP %x 1  4242\n",
            "A 3 abc\nP 1 1  4242\n",
            "A 3 abc\nP %1 -1  4242\n",
            "A 3 abc\nP %1 1  4242 1\n",
            "A 3 abc\nP %1 1 zz 4242\n",
            "A 3 abc\nP %1 1  007\n",
            "A 3 abc\nP %1 1  x\n",
            "A 3 abc\nP %1 0  4242",
            "A 3 abc\nQ %1 0  4242\n",
        ] {
            assert!(
                matches!(marks(text), Err(TmuxError::CheckFailed(_))),
                "{text:?}"
            );
        }
        assert!(read_agent_marks(Some(127), "A 3 abc\n").is_err());
    }

    /// The CLI line of the marker reply names a CLI only when its length is the
    /// length of the text left after tmux cut it to `a-z`, `0-9` and `-`, and
    /// that text is exactly one id of the closed list. A reply without the line
    /// names none, and a line that tmux could not have printed is a failed read.
    #[test]
    fn the_cli_line_of_the_marker_reply_names_a_cli_only_by_a_closed_id() {
        let marks = |text: &str| read_agent_marks(Some(0), text);
        for cli in AgentCli::ALL {
            let id = cli.id();
            let reply = marks(&format!("A 0 \nC {} {id}\nP %1 0  4242\n", id.len())).unwrap();
            assert_eq!(reply.session_cli, Some(cli), "{id}");
            assert_eq!(reply.panes.len(), 1);
        }
        assert_eq!(marks("A 0 \nC 0 \n").unwrap().session_cli, None);
        assert_eq!(marks("A 0 \n").unwrap().session_cli, None);
        // The length is the original's: anything cut away makes it no id.
        for text in [
            "A 0 \nC 12 claude-code\n",
            "A 0 \nC 11 claude-codes\n",
            "A 0 \nC 6 claude\n",
            "A 0 \nC 4 test\n",
            "A 0 \nC 6 codex\n",
        ] {
            assert_eq!(marks(text).unwrap().session_cli, None, "{text:?}");
        }
        for text in [
            "A 0 \nC \n",
            "A 0 \nC x codex\n",
            "A 0 \nC 5 Codex\n",
            "A 0 \nC 5 co dex\n",
            "A 0 \nC 5\n",
        ] {
            assert!(
                matches!(marks(text), Err(TmuxError::CheckFailed(_))),
                "{text:?}"
            );
        }
    }

    /// A start puts the CLI's id in the session's environment, next to the
    /// launch key, and nothing of the user's text.
    #[test]
    fn a_launch_create_sets_the_cli_id_next_to_the_launch_key() {
        let name = SessionName::parse("agent").unwrap();
        let words = ["/usr/bin/codex".to_owned()];
        for (cli, expected) in [
            (Some(AgentCli::Codex), Some("TAUMINUS_AGENT_CLI=codex")),
            (
                Some(AgentCli::ClaudeCode),
                Some("TAUMINUS_AGENT_CLI=claude-code"),
            ),
            (None, None),
        ] {
            let launch = Launch {
                cli,
                agent: "fedcba9876543210fedcba9876543210",
                argv: &words,
                tmux: "/usr/bin/tmux",
            };
            let args = new_session_args(
                &name,
                "00000000000000000000000000000001",
                None,
                Some(&launch),
            );
            let variables: Vec<&str> = args
                .windows(2)
                .filter(|pair| pair[0] == "-e")
                .map(|pair| pair[1].as_str())
                .filter(|variable| variable.starts_with("TAUMINUS_AGENT"))
                .collect();
            let mut want = vec!["TAUMINUS_AGENT=fedcba9876543210fedcba9876543210"];
            want.extend(expected);
            assert_eq!(variables, want);
        }
    }

    /// The CLI variable on the real tmux: only one id of the closed list is a
    /// CLI, and nothing else in the variable runs, reaches the reply or is read
    /// as one.
    #[tokio::test]
    #[cfg(unix)]
    async fn the_cli_variable_is_read_on_a_real_tmux_as_a_closed_id_only() {
        let Some(real) = RealTmux::new("cli-variable").await else {
            return;
        };
        let cases: [(&str, Option<&str>, Option<AgentCli>); 12] = [
            ("absent", None, None),
            ("empty", Some(""), None),
            ("claude", Some("claude-code"), Some(AgentCli::ClaudeCode)),
            ("codex", Some("codex"), Some(AgentCli::Codex)),
            ("custom", Some("custom"), Some(AgentCli::Custom)),
            ("upper", Some("Claude-Code"), None),
            ("unknown", Some("unknown-cli"), None),
            ("command", Some("#(touch HACKED)"), None),
            ("format", Some("codex#{pid}"), None),
            ("comma", Some("codex,}"), None),
            ("unicode", Some("codex\u{1f916}"), None),
            ("spaced", Some("codex "), None),
        ];
        for (name, value, expected) in cases {
            let session = SessionName::parse(name).unwrap();
            let environment = value.map(|v| format!("{AGENT_CLI_VARIABLE}={v}"));
            let mut args = vec!["new-session", "-d", "-P", "-F", FORMAT_CREATED, "-s", name];
            if let Some(environment) = &environment {
                args.extend(["-e", environment]);
            }
            args.extend(["--", "/bin/sleep", "30"]);
            let command = created_tmux_command(args).unwrap();
            let identity = real.identity(&session, real.sh(&command, &[]).await);
            let reply = real
                .sh(&agent_marker_command(&identity).unwrap(), &[])
                .await;
            let marks = read_agent_marks(reply.0, &reply.1).unwrap();
            assert_eq!(marks.session_cli, expected, "{name}: {reply:?}");
            assert!(!marks.session, "{name}: the CLI alone is no marker");
        }
        assert!(!real.dir.join("HACKED").exists());
    }

    /// The launch read prints only hex digits of the tag and tmux's own pane pid,
    /// whatever the pane's program wrote there: a tag with line feeds, a reply
    /// boundary or a command is one line that cannot name a launch.
    #[cfg(unix)]
    fn check_launch_read(real: &RealTmux, attached_pane: &str) {
        let key = "fedcba9876543210fedcba9876543210";
        let pane_pid = real
            .tmux(&["display-message", "-p", "-t", attached_pane, "#{pane_pid}"])
            .1
            .trim()
            .to_owned();
        let launch_of = |pane: &str| {
            let reply = real.tmux(&[
                "display-message",
                "-p",
                "-t",
                pane,
                tauminus_domain::PANE_LAUNCH_FORMAT,
            ]);
            let lines: Vec<String> = reply.1.lines().map(str::to_owned).collect();
            assert!(lines.len() <= 1, "{lines:?}");
            tauminus_domain::pane_launch(&lines)
        };
        real.tmux(&[
            "set-option",
            "-p",
            "-t",
            attached_pane,
            LAUNCH_PANE_OPTION,
            &format!("{key}:{pane_pid}"),
        ]);
        let named = launch_of(attached_pane).unwrap();
        assert_eq!(named.key, key);
        assert_eq!(named.tag_pid.to_string(), pane_pid);
        assert_eq!(named.pane_pid.to_string(), pane_pid);
        for hostile in [
            format!("{key}:{pane_pid}\n%end 1 2 1\nabc:9"),
            "#(touch HACKED2)\n%error 1 2 1".to_owned(),
            format!("{key}:1"),
        ] {
            real.tmux(&[
                "set-option",
                "-p",
                "-t",
                attached_pane,
                LAUNCH_PANE_OPTION,
                &hostile,
            ]);
            let named = launch_of(attached_pane);
            assert!(
                named.as_ref().is_none_or(|tag| tag.tag_pid != tag.pane_pid),
                "{hostile:?} -> {named:?}"
            );
        }
        assert!(!real.dir.join("HACKED2").exists());
    }

    /// `split-window -I` makes a pane with no process, which reports pid 0 and
    /// is dead. The listings of the marker read, the launch pane and the process
    /// check all read it as an ordinary pane: it fails no attach and no read, and
    /// it is no launch pane, with a tag or without one.
    #[tokio::test]
    #[cfg(unix)]
    async fn a_pane_with_no_process_is_an_ordinary_pane_in_every_listing_on_a_real_tmux() {
        const KEY: &str = "fedcba9876543210fedcba9876543210";
        let Some(real) = RealTmux::new("empty-pane").await else {
            return;
        };
        let empty_pane = |session: &str| {
            use std::io::Write as _;
            let mut child = std::process::Command::new("tmux")
                .args([
                    "-L",
                    "default",
                    "split-window",
                    "-dI",
                    "-t",
                    session,
                    "-P",
                    "-F",
                ])
                .arg("#{pane_id}")
                .env("TMUX_TMPDIR", &real.dir)
                .env_remove("TMUX")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            child.stdin.take().unwrap().write_all(b"output").unwrap();
            let out = child.wait_with_output().unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        for tagged in [false, true] {
            let name = format!("empty-{tagged}");
            let (identity, agent_pane) = session_of_two(&real, &name).await;
            let empty = empty_pane(&name);
            assert!(empty.starts_with('%'), "{empty:?}");
            let pid = real
                .tmux(&["display-message", "-p", "-t", &empty, "#{pane_pid}"])
                .1
                .trim()
                .to_owned();
            assert_eq!(pid, "0", "the pane has no process");
            let agent_pid = real
                .tmux(&["display-message", "-p", "-t", &agent_pane, "#{pane_pid}"])
                .1
                .trim()
                .to_owned();
            if tagged {
                let set = real.tmux(&[
                    "set-option",
                    "-p",
                    "-t",
                    &agent_pane,
                    LAUNCH_PANE_OPTION,
                    &format!("{KEY}:{agent_pid}"),
                ]);
                assert_eq!(set.0, Some(0), "{set:?}");
            }

            // The marker read: the attach works.
            let reply = real
                .sh(&agent_marker_command(&identity).unwrap(), &[])
                .await;
            let marks =
                read_agent_marks(reply.0, &reply.1).unwrap_or_else(|e| panic!("{e:?}: {reply:?}"));
            assert_eq!(marks.agent(), tagged, "{reply:?}");
            let flags: Vec<(String, bool)> = marks
                .panes
                .iter()
                .map(|(id, tagged)| (format!("%{}", id.0), *tagged))
                .collect();
            assert!(flags.contains(&(empty.clone(), false)), "{flags:?}");
            assert!(flags.contains(&(agent_pane.clone(), tagged)), "{flags:?}");
            // Only the agent's pane is a launch pane, and only when it is tagged.
            assert_eq!(marks.launches.len(), usize::from(tagged), "{marks:?}");
            if tagged {
                assert_eq!(format!("%{}", marks.launches[0].1.id.0), agent_pane);
            }

            // The launch pane read and the recovery listing read it too.
            let reply = real
                .sh(&agent_pane_command(&identity, KEY).unwrap(), &[])
                .await;
            let PaneList::Panes(lines) = read_pane_list(reply.0, &reply.1) else {
                panic!("{reply:?}");
            };
            assert_eq!(lines.len(), 3);
            assert_eq!(
                launch_pane(&lines).is_some(),
                tagged,
                "a pane with no process is never the launch pane"
            );
            // The process check lists every pane of the server.
            let all = real.tmux(&["list-panes", "-a", "-F", FORMAT_PROCESS]);
            assert!(read_process_lines(all.0, &all.1).is_ok(), "{all:?}");
        }
    }

    /// The marker read prints lengths, hex digits and pids, whatever a pane or
    /// the session holds: only digits `a-f`, spaces, `A`, `C`, `P`, `%` and line feeds.
    #[cfg(unix)]
    fn only_numbers_and_hex(reply: &str) -> bool {
        reply
            .chars()
            .all(|c| c.is_ascii_hexdigit() || matches!(c, ' ' | 'A' | 'C' | 'P' | '%' | '\n'))
    }

    /// Makes a detached session of two panes on the real server, as `name`,
    /// and returns its identity and the id of its second pane.
    #[cfg(unix)]
    async fn session_of_two(real: &RealTmux, name: &str) -> (TmuxSessionIdentity, String) {
        let session = SessionName::parse(name).unwrap();
        let command = created_tmux_command([
            "new-session",
            "-d",
            "-P",
            "-F",
            FORMAT_CREATED,
            "-s",
            name,
            "--",
            "/bin/sleep",
            "60",
        ])
        .unwrap();
        let identity = real.identity(&session, real.sh(&command, &[]).await);
        let made = real.tmux(&[
            "split-window",
            "-d",
            "-P",
            "-F",
            "#{pane_id}",
            "-t",
            name,
            "/bin/sleep",
            "60",
        ]);
        assert_eq!(made.0, Some(0), "{made:?}");
        (identity, made.1.trim().to_owned())
    }

    /// The launch wrapper's tag stays on a pane when tmux moves it, and the
    /// session it lands in carries no `TAUMINUS_AGENT`: `move-pane`,
    /// `join-pane` and `break-pane` each leave the ordinary session marked by
    /// the pane's tag alone. A plain pane marks nothing, and nothing of the tag's
    /// text reaches the reply.
    #[tokio::test]
    #[cfg(unix)]
    async fn a_tagged_pane_moved_into_an_ordinary_session_marks_it_on_a_real_tmux() {
        let Some(real) = RealTmux::new("moved-in").await else {
            return;
        };
        for method in ["move-pane", "join-pane", "break-pane"] {
            let (_, agent_pane) = session_of_two(&real, &format!("agent-{method}")).await;
            let (plain, plain_pane) = session_of_two(&real, &format!("plain-{method}")).await;
            // As the launch wrapper writes it: the key and the pane's own pid.
            let pane_pid = real
                .tmux(&["display-message", "-p", "-t", &agent_pane, "#{pane_pid}"])
                .1
                .trim()
                .to_owned();
            let tag = format!("fedcba9876543210fedcba9876543210:{pane_pid}");
            let set = real.tmux(&[
                "set-option",
                "-p",
                "-t",
                &agent_pane,
                LAUNCH_PANE_OPTION,
                &tag,
            ]);
            assert_eq!(set.0, Some(0), "{set:?}");
            let marks_of = async || {
                let reply = real.sh(&agent_marker_command(&plain).unwrap(), &[]).await;
                assert!(only_numbers_and_hex(&reply.1), "{reply:?}");
                read_agent_marks(reply.0, &reply.1).unwrap()
            };

            // Before the move: an ordinary session of plain panes.
            let before = marks_of().await;
            assert!(!before.agent(), "{method}: {before:?}");
            assert_eq!(before.panes.len(), 2);

            // The agent's pane goes into the ordinary session.
            let target = format!("plain-{method}:");
            let moved = real.tmux(&[method, "-d", "-s", &agent_pane, "-t", &target]);
            assert_eq!(moved.0, Some(0), "{method}: {moved:?}");
            let after = marks_of().await;
            assert!(!after.session, "{method}: the session has no marker");
            assert!(after.agent(), "{method}: {after:?}");
            let tagged: Vec<String> = after
                .panes
                .iter()
                .filter(|(_, tagged)| *tagged)
                .map(|(id, _)| format!("%{}", id.0))
                .collect();
            assert_eq!(tagged.len(), 1, "{method}");
            assert_eq!(tagged[0], agent_pane, "{method}");
            // And it is a launch pane of the session now: its tag names its own
            // process, so a record owns a PTY of this session through it.
            assert_eq!(after.launches.len(), 1, "{method}: {after:?}");
            assert_eq!(after.launches[0].0, "fedcba9876543210fedcba9876543210");
            assert_eq!(format!("%{}", after.launches[0].1.id.0), agent_pane);
            assert_eq!(after.launches[0].1.pid.to_string(), pane_pid);
            assert!(before.launches.is_empty(), "{method}");
            // Selected, the moved pane is the one a client of the session shows
            // and types into: what the attach read before the move went stale.
            // (break-pane made a window of its own: it is selected first.)
            let window = real.tmux(&["select-window", "-t", &agent_pane]);
            assert_eq!(window.0, Some(0), "{method}: {window:?}");
            let selected = real.tmux(&["select-pane", "-t", &agent_pane]);
            assert_eq!(selected.0, Some(0), "{method}: {selected:?}");
            let active = real.tmux(&[
                "display-message",
                "-p",
                "-t",
                &target,
                tauminus_domain::PANE_TAG_FORMAT,
            ]);
            assert_eq!(
                tauminus_domain::pane_tag_length(&[active.1.trim_end().to_owned()]),
                Some(true),
                "{method}: the active pane of the session is the tagged one"
            );
            // The plain pane stayed plain, and the pane count grew by one.
            assert_eq!(after.panes.len(), 3);
            assert!(
                after
                    .panes
                    .iter()
                    .any(|(id, tagged)| format!("%{}", id.0) == plain_pane && !tagged)
            );
        }
    }

    /// The control client reads the tag of each pane it registers, by pane id:
    /// a pane another client moved into the attached session reads as tagged,
    /// a plain one as not, and an agent a user started by hand in a plain pane
    /// (no tag) reads as plain.
    #[tokio::test]
    #[cfg(unix)]
    async fn the_pane_tag_read_follows_a_pane_moved_into_an_attached_session_on_a_real_tmux() {
        let Some(real) = RealTmux::new("tag-read").await else {
            return;
        };
        let (_, agent_pane) = session_of_two(&real, "origin").await;
        let (_, attached_pane) = session_of_two(&real, "attached").await;
        let tag = "fedcba9876543210fedcba9876543210:4242";
        real.tmux(&[
            "set-option",
            "-p",
            "-t",
            &agent_pane,
            LAUNCH_PANE_OPTION,
            tag,
        ]);
        let tag_of = |pane: &str| {
            let reply = real.tmux(&[
                "display-message",
                "-p",
                "-t",
                pane,
                tauminus_domain::PANE_TAG_FORMAT,
            ]);
            tauminus_domain::pane_tag_length(&[reply.1.trim_end().to_owned()])
        };
        assert_eq!(tag_of(&agent_pane), Some(true));
        assert_eq!(tag_of(&attached_pane), Some(false));
        // The pane goes into the attached session, in a window of its own.
        let moved = real.tmux(&["break-pane", "-d", "-s", &agent_pane, "-t", "attached:"]);
        assert_eq!(moved.0, Some(0), "{moved:?}");
        assert_eq!(tag_of(&agent_pane), Some(true), "the id and the tag moved");
        assert_eq!(tag_of(&attached_pane), Some(false));
        // A tag with format text or a command is a length and nothing runs.
        for value in ["#(touch HACKED)", "#{pid}", "0", "x,y}"] {
            real.tmux(&[
                "set-option",
                "-p",
                "-t",
                &attached_pane,
                LAUNCH_PANE_OPTION,
                value,
            ]);
            assert_eq!(tag_of(&attached_pane), Some(true), "{value:?}");
        }
        assert!(!real.dir.join("HACKED").exists());

        check_launch_read(&real, &attached_pane);

        // The listing the control client tracks windows from prints the same
        // length per window, for the window's own pane, and reads back as
        // `tagged`: the moved pane's window is tagged, the others are not.
        real.tmux(&[
            "set-option",
            "-p",
            "-t",
            &attached_pane,
            LAUNCH_PANE_OPTION,
            "",
        ]);
        let line = tauminus_domain::TmuxCommand::ListWindows.encode().remove(0);
        let format = line
            .strip_prefix("list-windows -F '")
            .and_then(|rest| rest.strip_suffix("'\n"))
            .unwrap();
        let listed = real.tmux(&["list-windows", "-t", "attached", "-F", format]);
        assert_eq!(listed.0, Some(0), "{listed:?}");
        let infos: Vec<_> = listed
            .1
            .lines()
            .map(|l| tauminus_domain::WindowInfo::parse(l).unwrap())
            .collect();
        for info in &infos {
            let expected = format!("%{}", info.pane.0) == agent_pane;
            assert_eq!(info.tagged, Some(expected), "{info:?} in {listed:?}");
        }
        assert!(infos.iter().any(|info| info.tagged == Some(true)));
    }

    /// The program and folder check, run by a real shell: the executable
    /// must be a file the account may run, the folder one it may enter.
    #[tokio::test]
    #[cfg(unix)]
    async fn the_launch_precheck_judges_programs_and_folders_in_a_real_shell() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("tauminus-precheck-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("folder")).unwrap();
        let program = dir.join("agent.sh");
        std::fs::write(&program, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let plain = dir.join("plain.txt");
        std::fs::write(&plain, "x").unwrap();
        let locked = dir.join("locked");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let run = |program: String, folder: Option<String>| async move {
            let command = launch_precheck_command(&program, folder.as_deref()).unwrap();
            tokio::process::Command::new("sh")
                .args(["-c", &command])
                .output()
                .await
                .unwrap()
                .status
                .code()
        };
        let path = |p: &std::path::Path| p.to_string_lossy().into_owned();
        let folder = Some(path(&dir.join("folder")));
        assert_eq!(run(path(&program), folder.clone()).await, Some(0));
        assert_eq!(run(path(&program), None).await, Some(0));
        // A program that is not there, is not executable or is a folder.
        for bad in [dir.join("gone"), plain.clone(), dir.join("folder")] {
            assert_eq!(run(path(&bad), folder.clone()).await, Some(3), "{bad:?}");
        }
        // A folder that is not there, is a file, or cannot be entered.
        let enterable = std::fs::read_dir(&locked).is_ok();
        for bad in [dir.join("nothing"), plain.clone(), locked.clone()] {
            if bad == locked && enterable {
                continue; // running as an account that ignores permissions
            }
            assert_eq!(
                run(path(&program), Some(path(&bad))).await,
                Some(4),
                "{bad:?}"
            );
        }
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// tmux 3.4 prints a session for a program that cannot start and exits 0,
    /// and the session is gone at once: only a probe after it tells.
    #[tokio::test]
    #[cfg(unix)]
    async fn a_real_tmux_loses_the_session_of_a_program_that_cannot_start() {
        let Some(real) = RealTmux::new("dead").await else {
            return;
        };
        let name = SessionName::parse("dead").unwrap();
        let launch = Launch {
            cli: None,
            agent: "fedcba9876543210fedcba9876543210",
            argv: &["/nonexistent/agent".to_owned()],
            tmux: &tmux_path(),
        };
        let args = new_session_args(
            &name,
            "00000000000000000000000000000001",
            None,
            Some(&launch),
        );
        let command = created_tmux_command(args.iter().map(String::as_str)).unwrap();
        let dead = real.identity(&name, real.sh(&command, &[]).await);
        let reply = real
            .sh(&probe_command(dead.key.runtime_id.as_str()).unwrap(), &[])
            .await;
        let probe = read_probe(&dead.key.runtime_id, reply.0, &reply.1);
        assert!(
            matches!(probe, Err(ProbeError::Gone(_) | ProbeError::NotRunning)),
            "the program ended and took its session: {reply:?}"
        );
    }

    /// A folder that does not exist does not stop tmux: it starts the session
    /// in the home folder, which is why the host is asked first.
    #[tokio::test]
    #[cfg(unix)]
    async fn a_real_tmux_starts_in_the_home_folder_when_the_folder_is_missing() {
        let Some(real) = RealTmux::new("folder").await else {
            return;
        };
        let missing = "/no/such/folder";
        let command = created_tmux_command([
            "new-session",
            "-d",
            "-P",
            "-F",
            "#{session_id} #{pane_current_path}",
            "-s",
            "lost",
            "-c",
            missing,
            "--",
            "/bin/sleep",
            "30",
        ])
        .unwrap();
        let reply = real.sh(&command, &[]).await;
        assert_eq!(reply.0, Some(0), "{reply:?}");
        assert!(
            !reply.1.contains(missing),
            "tmux does not refuse: {reply:?}"
        );
    }

    /// A cancel on a real tmux: the session's second window is the active
    /// one, and the key still reaches the agent's pane and no other. A pane
    /// that is gone, or an id that is not the pane's, gets nothing.
    #[tokio::test]
    #[cfg(unix)]
    async fn a_real_tmux_sends_the_cancel_key_to_the_agent_s_pane_only() {
        use std::os::unix::fs::PermissionsExt;
        let Some(real) = RealTmux::new("pane").await else {
            return;
        };
        // A program that writes the bytes it is sent, as they come.
        let catcher = real.dir.join("catch.sh");
        std::fs::write(&catcher, "#!/bin/sh\nstty raw -echo\nexec cat > \"$1\"\n").unwrap();
        std::fs::set_permissions(&catcher, std::fs::Permissions::from_mode(0o755)).unwrap();
        let program = catcher.to_string_lossy().into_owned();
        let agent_out = real.dir.join("agent.out");
        let other_out = real.dir.join("other.out");
        let name = SessionName::parse("agent").unwrap();
        let launch = Launch {
            cli: None,
            agent: "fedcba9876543210fedcba9876543210",
            argv: &[program.clone(), agent_out.to_string_lossy().into_owned()],
            tmux: &tmux_path(),
        };
        check_launch(&launch).unwrap();
        let (identity, named, tagged) = real
            .launch(&name, &launch, "0123456789abcdef0123456789abcdef")
            .await;
        let id = identity.key.runtime_id.as_str().to_owned();

        // The reply that made the session names the agent's pane and its
        // process, the tag lands on that pane, and a later read of the
        // session's panes finds the same one: a lost second look can be made
        // again.
        let pane = tagged.unwrap_or_else(|| panic!("the tag was not verified for {named:?}"));
        assert_eq!(named, pane);
        let reply = real
            .sh(&agent_pane_command(&identity, launch.agent).unwrap(), &[])
            .await;
        assert_eq!(read_agent_pane(reply.0, &reply.1), Some(pane), "{reply:?}");

        // A second window whose pane is the active one.
        real.tmux(&[
            "new-window",
            "-t",
            &id,
            "--",
            &program,
            &other_out.to_string_lossy(),
        ]);
        real.tmux(&["select-window", "-t", &format!("{id}:1")]);
        tokio::time::sleep(Duration::from_millis(300)).await;
        let active = real
            .tmux(&["display-message", "-p", "-t", &id, "#{pane_id}"])
            .1;
        assert_ne!(
            active.trim(),
            format!("%{}", pane.id.0),
            "the other window is active"
        );

        let action = Guarded::SendKey {
            key: CancelKey::Escape,
            pane,
            launch: launch.agent.to_owned(),
        };
        let command = guarded_command(&identity, &action).unwrap();
        let reply = real.sh(&command, &[]).await;
        assert_eq!(read_action(reply.0, &reply.1), Acted::Done, "{reply:?}");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(std::fs::read(&agent_out).unwrap_or_default(), [0x1b]);
        assert_eq!(
            std::fs::read(&other_out).unwrap_or_default(),
            Vec::<u8>::new()
        );

        // An id that is not the agent's pane (the other window's) is refused
        // by the guard, and so is a pane that is gone.
        let other = PaneId(active.trim().trim_start_matches('%').parse().unwrap());
        let wrong = Guarded::SendKey {
            key: CancelKey::Escape,
            pane: LaunchPane {
                id: PaneId(other.0 + 100),
                pid: pane.pid,
            },
            launch: launch.agent.to_owned(),
        };
        let reply = real
            .sh(&guarded_command(&identity, &wrong).unwrap(), &[])
            .await;
        assert_eq!(read_action(reply.0, &reply.1), Acted::Mismatch, "{reply:?}");
        real.tmux(&["kill-pane", "-t", &format!("%{}", pane.id.0)]);
        let reply = real.sh(&command, &[]).await;
        assert_eq!(read_action(reply.0, &reply.1), Acted::Mismatch, "{reply:?}");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            std::fs::read(&other_out).unwrap_or_default(),
            Vec::<u8>::new()
        );
    }

    /// The launch pane is tagged by its id after the create, on a real tmux:
    /// the tag lands on the new pane only, survives a second pane and window,
    /// and the recovery read and the cancel's guard both stop at it. When the agent's
    /// pane has ended and a user's shell is all that is left, the read names
    /// no pane, and a key aimed at the shell (its own id, the agent's launch
    /// key) reaches nothing.
    #[tokio::test]
    #[cfg(unix)]
    async fn a_real_tmux_names_the_launch_pane_by_its_tag_and_sends_nothing_to_a_shell_left() {
        use std::os::unix::fs::PermissionsExt;
        const AGENT_KEY: &str = "fedcba9876543210fedcba9876543210";
        let Some(real) = RealTmux::new("tag").await else {
            return;
        };
        let catcher = real.dir.join("catch.sh");
        std::fs::write(&catcher, "#!/bin/sh\nstty raw -echo\nexec cat > \"$1\"\n").unwrap();
        std::fs::set_permissions(&catcher, std::fs::Permissions::from_mode(0o755)).unwrap();
        let program = catcher.to_string_lossy().into_owned();
        let agent_out = real.dir.join("agent.out");
        let shell_out = real.dir.join("shell.out");
        let name = SessionName::parse("agent").unwrap();
        let program_args = [program.clone(), agent_out.to_string_lossy().into_owned()];
        let launch = Launch {
            cli: None,
            agent: AGENT_KEY,
            argv: &program_args,
            tmux: &tmux_path(),
        };
        let (identity, named, tagged) = real
            .launch(&name, &launch, "0123456789abcdef0123456789abcdef")
            .await;
        let id = identity.key.runtime_id.as_str().to_owned();
        let agent_pane = tagged.unwrap_or_else(|| panic!("the tag was not verified for {named:?}"));
        assert_eq!(agent_pane, named);
        let find = |key: &'static str| {
            let identity = identity.clone();
            let real = &real;
            async move {
                let reply = real
                    .sh(&agent_pane_command(&identity, key).unwrap(), &[])
                    .await;
                read_agent_pane(reply.0, &reply.1)
            }
        };
        assert_eq!(find(AGENT_KEY).await, Some(agent_pane));
        // A key that is not the agent's names nothing.
        assert_eq!(find("00000000000000000000000000000000").await, None);

        // The user splits the pane and opens another window: the tag stays on
        // the agent's pane alone.
        real.tmux(&["split-window", "-d", "-t", &id, "--", "/bin/cat"]);
        real.tmux(&["new-window", "-d", "-t", &id, "--", "/bin/cat"]);
        assert_eq!(find(AGENT_KEY).await, Some(agent_pane));

        // The agent's pane ends. A shell of the user's remains.
        real.tmux(&["kill-pane", "-t", &format!("%{}", agent_pane.id.0)]);
        real.tmux(&[
            "split-window",
            "-d",
            "-t",
            &id,
            "--",
            &program,
            &shell_out.to_string_lossy(),
        ]);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(find(AGENT_KEY).await, None, "no pane carries the tag");
        let panes = real
            .tmux(&["list-panes", "-s", "-t", &id, "-F", "#{pane_id}"])
            .1;
        assert!(!panes.trim().is_empty(), "the session lives on: {panes}");
        // A key aimed at each remaining pane, with the agent's launch key, is
        // refused by the server, and the shell gets nothing.
        for pane in panes.lines() {
            let pane = LaunchPane {
                id: PaneId(pane.trim_start_matches('%').parse().unwrap()),
                pid: agent_pane.pid,
            };
            let action = Guarded::SendKey {
                key: CancelKey::Escape,
                pane,
                launch: launch.agent.to_owned(),
            };
            let reply = real
                .sh(&guarded_command(&identity, &action).unwrap(), &[])
                .await;
            assert_eq!(read_action(reply.0, &reply.1), Acted::Mismatch, "{reply:?}");
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            std::fs::read(&shell_out).unwrap_or_default(),
            Vec::<u8>::new()
        );
    }

    /// A server hook that splits the new window (`after-new-session`) makes
    /// another pane the active one before the create's reply is printed. The
    /// reply names the program's pane, the tag goes to that pane by its id, and
    /// a tag written by a target that names the session would have gone to the
    /// hook's shell. A session whose create reply was lost was never tagged:
    /// the recovery names no pane, and in particular not the hook's shell.
    #[tokio::test]
    #[cfg(unix)]
    #[expect(clippy::too_many_lines, reason = "one scenario on one server")]
    async fn a_real_tmux_with_an_after_new_session_hook_tags_the_launch_pane_and_no_other() {
        const AGENT_KEY: &str = "fedcba9876543210fedcba9876543210";
        let Some(real) = RealTmux::new("hook").await else {
            return;
        };
        let program = real.catcher();
        let agent_out = real.dir.join("agent.out");
        let shell_out = real.dir.join("shell.out");
        // The server has to run before a hook can be set on it.
        let keeper = created_tmux_command([
            "new-session",
            "-d",
            "-P",
            "-F",
            FORMAT_CREATED,
            "-s",
            "keeper",
            "--",
            "/bin/sleep",
            "60",
        ])
        .unwrap();
        real.identity(
            &SessionName::parse("keeper").unwrap(),
            real.sh(&keeper, &[]).await,
        );
        let hook = format!("split-window -- {program} {}", shell_out.display());
        assert_eq!(
            real.tmux(&["set-hook", "-g", "after-new-session", &hook]).0,
            Some(0)
        );

        let name = SessionName::parse("agent").unwrap();
        let words = [program.clone(), agent_out.to_string_lossy().into_owned()];
        let launch = Launch {
            cli: None,
            agent: AGENT_KEY,
            argv: &words,
            tmux: &tmux_path(),
        };
        let (identity, named, tagged) = real
            .launch(&name, &launch, "0123456789abcdef0123456789abcdef")
            .await;
        let id = identity.key.runtime_id.as_str().to_owned();
        assert_eq!(
            tagged,
            Some(named),
            "the tag is on the pane the reply named"
        );

        // The scenario is real: a second pane is the active one, and it is not
        // the launch pane.
        let active = real
            .tmux(&["display-message", "-p", "-t", &id, "#{pane_id}"])
            .1;
        assert_ne!(
            active.trim(),
            named.id.to_string(),
            "the hook's pane is active"
        );
        let panes = real.panes(&id, AGENT_KEY);
        assert_eq!(panes.len(), 2, "{panes:?}");
        assert_eq!(
            panes
                .iter()
                .filter(|(_, _, tagged)| *tagged)
                .map(|(pane, pid, _)| (pane.clone(), *pid))
                .collect::<Vec<_>>(),
            [(named.id.to_string(), named.pid)],
            "only the launch pane carries the tag"
        );
        let reply = real
            .sh(&agent_pane_command(&identity, AGENT_KEY).unwrap(), &[])
            .await;
        assert_eq!(read_agent_pane(reply.0, &reply.1), Some(named));
        // The tag is the wrapper's own write by `$TMUX_PANE`: a target that
        // names the session would have landed on the active pane, the hook's
        // shell, which is what a write from outside by name does.
        real.tmux(&[
            "set-option",
            "-p",
            "-t",
            &format!("={}:", name.as_str()),
            LAUNCH_PANE_OPTION,
            "outside",
        ]);
        let raw = real
            .tmux(&[
                "list-panes",
                "-s",
                "-t",
                &id,
                "-F",
                "#{pane_id} #{@tauminus_launch}",
            ])
            .1;
        assert!(
            raw.lines()
                .any(|line| line == format!("{} outside", active.trim())),
            "a session target is the active pane: {raw}"
        );
        assert_eq!(
            real.panes(&id, AGENT_KEY)
                .iter()
                .filter(|(_, _, tagged)| *tagged)
                .count(),
            1,
            "the launch pane keeps its own tag"
        );

        // The cancel reaches the launch pane and the hook's shell gets nothing.
        let action = Guarded::SendKey {
            key: CancelKey::Escape,
            pane: named,
            launch: AGENT_KEY.to_owned(),
        };
        let reply = real
            .sh(&guarded_command(&identity, &action).unwrap(), &[])
            .await;
        assert_eq!(read_action(reply.0, &reply.1), Acted::Done, "{reply:?}");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(std::fs::read(&agent_out).unwrap_or_default(), [0x1b]);
        assert_eq!(
            std::fs::read(&shell_out).unwrap_or_default(),
            Vec::<u8>::new()
        );

        // A create whose reply was lost: the launch tagged its own pane, so the
        // recovery finds that pane and its pid from the tag alone, the hook's
        // shell is not taken for it, and a cancel reaches the agent.
        let lost = SessionName::parse("lost").unwrap();
        let lost_out = real.dir.join("lost.out");
        let lost_words = [program.clone(), lost_out.to_string_lossy().into_owned()];
        let lost_key = "0123456789abcdef0123456789abcdef";
        let lost_launch = Launch {
            cli: None,
            agent: lost_key,
            argv: &lost_words,
            tmux: &tmux_path(),
        };
        let (lost_identity, lost_named, found) = real
            .launch(&lost, &lost_launch, "11111111111111111111111111111111")
            .await;
        let lost_id = lost_identity.key.runtime_id.as_str().to_owned();
        assert_eq!(real.panes(&lost_id, lost_key).len(), 2, "the hook ran");
        assert_eq!(found, Some(lost_named), "not the hook's shell");
    }

    /// The binding of a cancel is the server, the session, the pane's id and
    /// the pid of its process, and the tag. A pane respawned in place keeps
    /// its id and its tag and has a new process: a key goes to it no more. The
    /// launch key is in the session's environment, so a shell in another pane
    /// can tag itself: that makes the recovery read ambiguous and moves no
    /// cancel, which goes to the pane the record names or nowhere.
    #[tokio::test]
    #[cfg(unix)]
    #[expect(clippy::too_many_lines, reason = "one scenario on one server")]
    async fn a_real_tmux_binds_a_cancel_to_the_pane_s_process_and_a_forged_tag_moves_nothing() {
        const AGENT_KEY: &str = "fedcba9876543210fedcba9876543210";
        let Some(real) = RealTmux::new("bind").await else {
            return;
        };
        let program = real.catcher();
        let agent_out = real.dir.join("agent.out");
        let shell_out = real.dir.join("shell.out");
        let respawn_out = real.dir.join("respawn.out");
        let name = SessionName::parse("agent").unwrap();
        let words = [program.clone(), agent_out.to_string_lossy().into_owned()];
        let launch = Launch {
            cli: None,
            agent: AGENT_KEY,
            argv: &words,
            tmux: &tmux_path(),
        };
        let (identity, named, tagged) = real
            .launch(&name, &launch, "0123456789abcdef0123456789abcdef")
            .await;
        let id = identity.key.runtime_id.as_str().to_owned();
        let pane = tagged.expect("the tag was verified");
        assert_eq!(pane, named);

        // A shell of the user's in the same session. The launch key is in the
        // session's environment, where any program in any pane can read it,
        // and it tags its own pane with it.
        real.tmux(&[
            "split-window",
            "-d",
            "-t",
            &id,
            "--",
            &program,
            &shell_out.to_string_lossy(),
        ]);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            real.tmux(&["show-environment", "-t", &id, "TAUMINUS_AGENT"])
                .1,
            format!("TAUMINUS_AGENT={AGENT_KEY}\n")
        );
        let shell = real
            .panes(&id, AGENT_KEY)
            .into_iter()
            .find(|(p, ..)| *p != pane.id.to_string())
            .expect("the shell's pane");
        let forged = format!("{AGENT_KEY}:{}", shell.1);
        real.tmux(&[
            "set-option",
            "-p",
            "-t",
            &shell.0,
            LAUNCH_PANE_OPTION,
            &forged,
        ]);

        // The recovery read is ambiguous now: two panes carry a tag that names
        // the key and their own pid, and none is named.
        let reply = real
            .sh(&agent_pane_command(&identity, AGENT_KEY).unwrap(), &[])
            .await;
        assert_eq!(read_agent_pane(reply.0, &reply.1), None, "{reply:?}");

        // The cancel the record names goes to its pane, not to the shell that
        // carries the same tag.
        let action = Guarded::SendKey {
            key: CancelKey::Escape,
            pane,
            launch: AGENT_KEY.to_owned(),
        };
        let command = guarded_command(&identity, &action).unwrap();
        let reply = real.sh(&command, &[]).await;
        assert_eq!(read_action(reply.0, &reply.1), Acted::Done, "{reply:?}");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(std::fs::read(&agent_out).unwrap_or_default(), [0x1b]);
        assert_eq!(
            std::fs::read(&shell_out).unwrap_or_default(),
            Vec::<u8>::new()
        );

        // The pane is respawned in place: the id and the tag stay, the process
        // does not.
        real.tmux(&[
            "respawn-pane",
            "-k",
            "-t",
            &pane.id.to_string(),
            &program,
            &respawn_out.to_string_lossy(),
        ]);
        tokio::time::sleep(Duration::from_millis(300)).await;
        let now = real
            .panes(&id, AGENT_KEY)
            .into_iter()
            .find(|(p, ..)| *p == pane.id.to_string())
            .expect("the pane keeps its id");
        let kept = real
            .tmux(&[
                "show-options",
                "-p",
                "-v",
                "-t",
                &pane.id.to_string(),
                LAUNCH_PANE_OPTION,
            ])
            .1;
        assert_eq!(
            kept.trim(),
            format!("{AGENT_KEY}:{}", pane.pid),
            "the tag stays"
        );
        assert_ne!(now.1, pane.pid, "the process is another one");
        assert!(!now.2, "the tag does not name the new process");
        let reply = real.sh(&command, &[]).await;
        assert_eq!(read_action(reply.0, &reply.1), Acted::Mismatch, "{reply:?}");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            std::fs::read(&respawn_out).unwrap_or_default(),
            Vec::<u8>::new()
        );

        // The agent's pane is gone: the shell with the forged tag is not
        // taken for it by a cancel that names the pane.
        real.tmux(&["kill-pane", "-t", &pane.id.to_string()]);
        let reply = real.sh(&command, &[]).await;
        assert_eq!(read_action(reply.0, &reply.1), Acted::Mismatch, "{reply:?}");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            std::fs::read(&shell_out).unwrap_or_default(),
            Vec::<u8>::new()
        );
    }

    fn instance_key(session: &str) -> SessionKey {
        SessionKey::new(
            HostRef::Saved(HostId::parse("web").unwrap()),
            RuntimeInstance::tmux(4000, 1_700_000_000),
            RuntimeId::parse(session).unwrap(),
        )
    }

    fn target(session: &str, pane: u32, pid: u32) -> ProcessTarget {
        ProcessTarget {
            key: instance_key(session),
            pane: LaunchPane {
                id: PaneId(pane),
                pid,
            },
        }
    }

    /// The pane list says what each agent's process is: running only while a
    /// pane of that id in that session on that server has the pid it launched
    /// with, and an end otherwise, with a status only where the host kept one.
    #[test]
    fn the_pane_list_gives_each_target_a_verdict_and_makes_up_no_status() {
        let ended = |code, signal| ProcessVerdict::Ended { code, signal };
        let text = "Q 4000 1700000000 $1 %3 900 -\n\
                    Q 4000 1700000000 $1 %4 901 -\n\
                    Q 4000 1700000000 $2 %5 902 x3:\n\
                    Q 4000 1700000000 $3 %6 903 x:9\n\
                    Q 4000 1700000000 $4 %7 904 x:\n";
        let lines = read_process_lines(Some(0), text).unwrap();
        let targets = [
            target("$1", 3, 900),
            // Respawned: the id stays and the pid is another.
            target("$1", 4, 7777),
            // Dead panes the user keeps: the status and the signal.
            target("$2", 5, 902),
            target("$3", 6, 903),
            // Dead with neither.
            target("$4", 7, 904),
            // A pane that is not listed.
            target("$1", 99, 1),
            // The pane `%3` is listed in session `$1`: another session's name
            // for it does not matter, it is the same pane and process. It was
            // moved, and it runs.
            target("$9", 3, 900),
        ];
        let got: Vec<ProcessVerdict> = process_verdicts(lines.as_deref(), &targets)
            .into_iter()
            .map(|(_, verdict)| verdict)
            .collect();
        assert_eq!(
            got,
            [
                ProcessVerdict::Running,
                ended(None, None),
                ended(Some(3), None),
                ended(None, Some(9)),
                ended(None, None),
                ended(None, None),
                ProcessVerdict::Running,
            ]
        );
        // Another server (restarted: another start time) is an end for all.
        let other = "Q 4000 1700000999 $1 %3 900 -\n";
        let lines = read_process_lines(Some(0), other).unwrap();
        assert_eq!(
            process_verdicts(lines.as_deref(), &targets[..1])[0].1,
            ended(None, None)
        );
        // No server runs: nothing runs.
        let none =
            read_process_lines(Some(1), "no server running on /tmp/tmux-1000/default\n").unwrap();
        assert!(none.is_none());
        assert_eq!(
            process_verdicts(none.as_deref(), &targets[..1])[0].1,
            ended(None, None)
        );
    }

    #[test]
    fn a_pane_list_out_of_shape_is_no_evidence() {
        for (code, text) in [
            (Some(0), ""),
            (Some(0), "Q 4000 1700000000 $1 %3 900 -"),
            (Some(0), "Q 4000 1700000000 $1 %3 900\n"),
            (Some(0), "Q 4000 1700000000 $1 %3 900 - -\n"),
            (Some(0), "Q 4000 1700000000 1 %3 900 -\n"),
            (Some(0), "Q 4000 1700000000 $1 3 900 -\n"),
            (Some(0), "Q 4000 1700000000 $1 %3 007 -\n"),
            (Some(0), "Q 4000 1700000000 $1 %3 900 x3\n"),
            (Some(0), "Q 4000 1700000000 $1 %3 900 xa:b\n"),
            (Some(0), "Q 4000 1700000000 $1 %3 900 -\nnonsense\n"),
            (Some(0), "MISMATCH\n"),
            (Some(1), "something else failed\n"),
            (Some(127), "tmux: not found\n"),
            (None, "Q 4000 1700000000 $1 %3 900 -\n"),
        ] {
            assert!(read_process_lines(code, text).is_err(), "{code:?} {text:?}");
        }
        // A pane with no process reports pid 0: a pane like any other.
        let lines = read_process_lines(Some(0), "Q 4000 1700000000 $1 %3 0 x0:\n")
            .unwrap()
            .unwrap();
        assert_eq!(lines[0].pane.pid, 0);
    }

    /// On a real tmux the one listing tells a running agent from one whose
    /// process was replaced or ended, and gives the status of a dead pane only
    /// where the user keeps it.
    #[tokio::test]
    #[cfg(unix)]
    async fn a_real_tmux_pane_list_tells_a_running_agent_from_a_replaced_or_ended_one() {
        const KEY: &str = "fedcba9876543210fedcba9876543210";
        let Some(real) = RealTmux::new("process").await else {
            return;
        };
        let words = ["/bin/sleep".to_owned(), "60".to_owned()];
        let launch = Launch {
            cli: None,
            agent: KEY,
            argv: &words,
            tmux: &tmux_path(),
        };
        let name = SessionName::parse("agent").unwrap();
        let (identity, named, tagged) = real
            .launch(&name, &launch, "0123456789abcdef0123456789abcdef")
            .await;
        assert_eq!(tagged, Some(named));
        let targets = [ProcessTarget {
            key: identity.key.clone(),
            pane: named,
        }];
        let verdict = |real: &RealTmux| {
            let reply = real.tmux(&["list-panes", "-a", "-F", FORMAT_PROCESS]);
            let lines = read_process_lines(reply.0, &reply.1).unwrap();
            process_verdicts(lines.as_deref(), &targets)[0].1
        };
        // The same text the app's command prints, read from this server.
        assert_eq!(verdict(&real), ProcessVerdict::Running);
        // Replaced in place: the id stays, the process is another.
        real.tmux(&[
            "respawn-pane",
            "-k",
            "-t",
            &named.id.to_string(),
            "/bin/sleep",
            "50",
        ]);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            verdict(&real),
            ProcessVerdict::Ended {
                code: None,
                signal: None
            }
        );
        // Ended and kept by the user's setting: the status is there.
        let second = SessionName::parse("second").unwrap();
        let words = ["/bin/sh".to_owned(), "-c".to_owned(), "exit 3".to_owned()];
        let launch = Launch {
            cli: None,
            agent: KEY,
            argv: &words,
            tmux: &tmux_path(),
        };
        real.tmux(&["set-option", "-g", "remain-on-exit", "on"]);
        let (identity, named) = real
            .launch_unread(&second, &launch, "11111111111111111111111111111111")
            .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let targets = [ProcessTarget {
            key: identity.key,
            pane: named,
        }];
        let reply = real.tmux(&["list-panes", "-a", "-F", FORMAT_PROCESS]);
        let lines = read_process_lines(reply.0, &reply.1).unwrap();
        assert_eq!(
            process_verdicts(lines.as_deref(), &targets)[0].1,
            ProcessVerdict::Ended {
                code: Some(3),
                signal: None
            }
        );
        // Without that setting the session is gone with its pane: an end with no
        // status, which is all the host knows.
        real.tmux(&["set-option", "-g", "remain-on-exit", "off"]);
        real.tmux(&["kill-session", "-t", targets[0].key.runtime_id.as_str()]);
        let reply = real.tmux(&["list-panes", "-a", "-F", FORMAT_PROCESS]);
        let lines = read_process_lines(reply.0, &reply.1).unwrap();
        assert_eq!(
            process_verdicts(lines.as_deref(), &targets)[0].1,
            ProcessVerdict::Ended {
                code: None,
                signal: None
            }
        );
    }

    /// A guarded Escape to `pane`, as the cancel sends it.
    #[cfg(unix)]
    async fn escape(
        real: &RealTmux,
        identity: &TmuxSessionIdentity,
        pane: LaunchPane,
        launch: &str,
    ) -> Acted {
        let action = Guarded::SendKey {
            key: CancelKey::Escape,
            pane,
            launch: launch.to_owned(),
        };
        let reply = real
            .sh(&guarded_command(identity, &action).unwrap(), &[])
            .await;
        read_action(reply.0, &reply.1)
    }

    /// The launch makes its own identity, so a lost create reply leaves
    /// nothing unknown: the recovery reads the pane and the pid from the tag
    /// alone, and the cancel built from them reaches the agent's process.
    #[tokio::test]
    #[cfg(unix)]
    async fn a_real_tmux_launch_whose_reply_was_lost_is_recovered_from_its_own_tag() {
        const KEY: &str = "fedcba9876543210fedcba9876543210";
        let Some(real) = RealTmux::new("lostreply").await else {
            return;
        };
        let program = real.catcher();
        let out = real.dir.join("agent.out");
        let words = [program, out.to_string_lossy().into_owned()];
        let launch = Launch {
            cli: None,
            agent: KEY,
            argv: &words,
            tmux: &tmux_path(),
        };
        let name = SessionName::parse("agent").unwrap();
        // The reply is dropped: only the session's own token is kept, and the
        // pane and pid are read back with nothing the create said.
        let (identity, named) = real
            .launch_unread(&name, &launch, "0123456789abcdef0123456789abcdef")
            .await;
        let mut recovered = None;
        for _ in 0..60 {
            let reply = real
                .sh(&agent_pane_command(&identity, KEY).unwrap(), &[])
                .await;
            recovered = read_agent_pane(reply.0, &reply.1);
            if recovered.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let pane = recovered.expect("the tag names the pane and the pid");
        assert_eq!(pane, named, "the pid in the tag is the agent's pane pid");
        assert_eq!(escape(&real, &identity, pane, KEY).await, Acted::Done);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(std::fs::read(&out).unwrap_or_default(), [0x1b]);
    }

    /// A pane respawned in place keeps its id and its tag, and its process is
    /// another one: the recovery reads no pane, whether the reply was kept or
    /// lost, and a cancel built from the pane the reply named reaches nothing.
    #[tokio::test]
    #[cfg(unix)]
    async fn a_real_tmux_pane_respawned_before_the_recovery_is_refused() {
        const KEY: &str = "fedcba9876543210fedcba9876543210";
        let Some(real) = RealTmux::new("respawnlost").await else {
            return;
        };
        let program = real.catcher();
        let agent_out = real.dir.join("agent.out");
        let shell_out = real.dir.join("shell.out");
        let words = [program.clone(), agent_out.to_string_lossy().into_owned()];
        let launch = Launch {
            cli: None,
            agent: KEY,
            argv: &words,
            tmux: &tmux_path(),
        };
        let name = SessionName::parse("agent").unwrap();
        let (identity, named) = real
            .launch_unread(&name, &launch, "0123456789abcdef0123456789abcdef")
            .await;
        // Wait for the tag, then replace the agent by another process, as
        // `respawn-pane -k` does, before anything reads.
        let mut tagged = false;
        for _ in 0..60 {
            let reply = real
                .sh(&agent_pane_command(&identity, KEY).unwrap(), &[])
                .await;
            tagged = read_agent_pane(reply.0, &reply.1).is_some();
            if tagged {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(tagged);
        real.tmux(&[
            "respawn-pane",
            "-k",
            "-t",
            &named.id.to_string(),
            &program,
            &shell_out.to_string_lossy(),
        ]);
        tokio::time::sleep(Duration::from_millis(300)).await;
        let reply = real
            .sh(&agent_pane_command(&identity, KEY).unwrap(), &[])
            .await;
        assert_eq!(read_agent_pane(reply.0, &reply.1), None, "{reply:?}");
        // The pane's pid is read now and tagged by nobody: it is the pid of the
        // replacement, which a recovery that took pid and tag apart would take.
        let now = real
            .panes(identity.key.runtime_id.as_str(), KEY)
            .into_iter()
            .find(|(p, ..)| *p == named.id.to_string())
            .unwrap();
        assert_ne!(now.1, named.pid);
        let replaced = LaunchPane {
            id: named.id,
            pid: now.1,
        };
        assert_eq!(
            escape(&real, &identity, replaced, KEY).await,
            Acted::Mismatch
        );
        assert_eq!(escape(&real, &identity, named, KEY).await, Acted::Mismatch);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            std::fs::read(&shell_out).unwrap_or_default(),
            Vec::<u8>::new()
        );
        assert_eq!(
            std::fs::read(&agent_out).unwrap_or_default(),
            Vec::<u8>::new()
        );
    }

    /// The folder is checked on the host and then the create is sent. A folder
    /// that is gone by the time the child runs does not send the agent to the
    /// home folder, where tmux falls back: the wrapper's own `cd` fails, the
    /// child exits 97 and the agent never runs. The status shows when the user
    /// keeps dead panes, and the words say it.
    #[tokio::test]
    #[cfg(unix)]
    #[expect(clippy::too_many_lines, reason = "one scenario on one server")]
    async fn a_real_tmux_agent_never_runs_when_its_folder_is_gone_after_the_check() {
        use std::os::unix::fs::PermissionsExt;
        const KEY: &str = "fedcba9876543210fedcba9876543210";
        let Some(real) = RealTmux::new("folder-gone").await else {
            return;
        };
        let home = real.dir.join("home");
        let project = real.dir.join("project");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        let ran = real.dir.join("ran.out");
        let stand_in = real.dir.join("agent.sh");
        std::fs::write(&stand_in, "#!/bin/sh\npwd > \"$1\"\nsleep 30\n").unwrap();
        std::fs::set_permissions(&stand_in, std::fs::Permissions::from_mode(0o755)).unwrap();
        let words = [
            stand_in.to_string_lossy().into_owned(),
            ran.to_string_lossy().into_owned(),
        ];
        let launch = Launch {
            cli: None,
            agent: KEY,
            argv: &words,
            tmux: &tmux_path(),
        };
        let folder = project.to_string_lossy().into_owned();
        // The check on the host passes: the folder is there.
        let check = real
            .sh(
                &launch_precheck_command(&words[0], Some(&folder)).unwrap(),
                &[],
            )
            .await;
        assert_eq!(check.0, Some(0), "{check:?}");
        assert!(check.1.starts_with("T /"), "{check:?}");
        // Then it is moved away, and the create goes on.
        std::fs::remove_dir(&project).unwrap();
        // The server keeps the user's dead panes, so the status can be read.
        let keeper = created_tmux_command([
            "new-session",
            "-d",
            "-P",
            "-F",
            FORMAT_CREATED,
            "-s",
            "keeper",
            "--",
            "/bin/sleep",
            "60",
        ])
        .unwrap();
        let home_env = [("HOME", home.as_os_str())];
        real.identity(
            &SessionName::parse("keeper").unwrap(),
            real.sh(&keeper, &home_env).await,
        );
        real.tmux(&["set-option", "-g", "remain-on-exit", "on"]);
        let name = SessionName::parse("agent").unwrap();
        let args = new_session_args(
            &name,
            "0123456789abcdef0123456789abcdef",
            Some(&folder),
            Some(&launch),
        );
        let command = created_tmux_command(args.iter().map(String::as_str)).unwrap();
        let created = real.sh(&command, &home_env).await;
        let identity = real.identity(&name, created);
        let mut dead = None;
        for _ in 0..60 {
            let reply = real
                .sh(&agent_pane_command(&identity, KEY).unwrap(), &[])
                .await;
            if let PaneList::Panes(lines) = read_pane_list(reply.0, &reply.1)
                && let Some(PaneLine {
                    state: PaneState::Dead(status),
                    ..
                }) = lines.first().copied()
            {
                dead = Some(status);
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(
            dead,
            Some(Some(EXIT_FOLDER)),
            "the child exits with the cd status"
        );
        assert!(
            matches!(launch_failed(Some(EXIT_FOLDER), false), TmuxError::Refused(why) if why.contains("folder"))
        );
        // The agent did not run, in the home folder or anywhere.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!ran.exists(), "the stand-in never ran");
        assert_eq!(
            std::fs::read_dir(&home).unwrap().count(),
            0,
            "HOME is untouched"
        );
        // Without remain-on-exit the session ends with its only pane, and the
        // reads say it is gone.
        real.tmux(&["set-option", "-g", "remain-on-exit", "off"]);
        let again = SessionName::parse("again").unwrap();
        let args = new_session_args(
            &again,
            "11111111111111111111111111111111",
            Some(&folder),
            Some(&launch),
        );
        let command = created_tmux_command(args.iter().map(String::as_str)).unwrap();
        let created = real.sh(&command, &home_env).await;
        let identity = real.identity(&again, created);
        let mut gone = false;
        for _ in 0..60 {
            let reply = real
                .sh(&agent_pane_command(&identity, KEY).unwrap(), &[])
                .await;
            if read_pane_list(reply.0, &reply.1) == PaneList::Gone {
                gone = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(gone, "the session ended with its pane");
        assert!(!ran.exists());
    }

    /// `$TMUX` is `<socket>,<server pid>,<session index>`. A socket in a folder
    /// whose name holds a comma (`TMUX_TMPDIR=/run/u,1`) must still be reached:
    /// the wrapper cuts the last two fields and not the text at the first
    /// comma. The launch succeeds, the tag is written, the recovery names the
    /// pane and a cancel reaches the agent.
    #[tokio::test]
    #[cfg(unix)]
    async fn a_real_tmux_socket_folder_with_a_comma_still_gets_its_launch_tag() {
        const KEY: &str = "fedcba9876543210fedcba9876543210";
        let Some(real) = RealTmux::new("comma,dir").await else {
            return;
        };
        assert!(real.dir.to_string_lossy().contains(','));
        let program = real.catcher();
        let out = real.dir.join("agent.out");
        let words = [program, out.to_string_lossy().into_owned()];
        let launch = Launch {
            cli: None,
            agent: KEY,
            argv: &words,
            tmux: &tmux_path(),
        };
        let name = SessionName::parse("agent").unwrap();
        let (identity, named, tagged) = real
            .launch(&name, &launch, "0123456789abcdef0123456789abcdef")
            .await;
        assert_eq!(tagged, Some(named), "the wrapper wrote the tag");
        assert_eq!(escape(&real, &identity, named, KEY).await, Acted::Done);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(std::fs::read(&out).unwrap_or_default(), [0x1b]);
    }

    /// With no `tmux` to find, the host check exits 5 and prints no path (it used
    /// to print `T ` and exit 0), which the start reads as "not installed".
    #[tokio::test]
    #[cfg(unix)]
    async fn a_real_host_check_with_no_tmux_exits_5_and_prints_no_path() {
        let Some(real) = RealTmux::new("no-tmux").await else {
            return;
        };
        // A PATH with the shell and `env` the command line needs, and no tmux.
        let bin = real.dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        for tool in ["env", "sh"] {
            let found = std::env::var_os("PATH")
                .and_then(|path| {
                    std::env::split_paths(&path)
                        .map(|dir| dir.join(tool))
                        .find(|file| file.is_file())
                })
                .unwrap();
            std::os::unix::fs::symlink(found, bin.join(tool)).unwrap();
        }
        let command = launch_precheck_command("/bin/sh", None).unwrap();
        let said = real.sh(&command, &[("PATH", bin.as_os_str())]).await;
        assert_eq!(said, (Some(5), String::new()));
        // And with it, the same command prints the path.
        let said = real.sh(&command, &[]).await;
        assert_eq!(said.0, Some(0));
        assert!(said.1.starts_with("T /"), "{said:?}");
    }

    /// A real server that stays up, as the user's: one session of its own, and
    /// the user's `remain-on-exit` setting.
    #[cfg(unix)]
    async fn server_that_keeps_dead_panes(real: &RealTmux) {
        let keeper = created_tmux_command([
            "new-session",
            "-d",
            "-P",
            "-F",
            FORMAT_CREATED,
            "-s",
            "keeper",
            "--",
            "/bin/sleep",
            "600",
        ])
        .unwrap();
        real.identity(
            &SessionName::parse("keeper").unwrap(),
            real.sh(&keeper, &[]).await,
        );
        real.tmux(&["set-option", "-g", "remain-on-exit", "on"]);
    }

    /// The tag `@tauminus_launch` of a pane, as the server holds it.
    #[cfg(unix)]
    fn raw_tag(real: &RealTmux, pane: LaunchPane) -> String {
        real.tmux(&[
            "show-options",
            "-p",
            "-v",
            "-t",
            &pane.id.to_string(),
            LAUNCH_PANE_OPTION,
        ])
        .1
        .trim()
        .to_owned()
    }

    /// The launch is replayed when a pane is respawned without a command: tmux
    /// runs the wrapper again, with `-k` over a live process or without it after
    /// the process ended, and also when the create's reply was lost. The wrapper
    /// never replaces a tag that is there: it keeps the original `<key>:<pid>`
    /// and exits 98 without running the agent again. Recovery then finds a
    /// tag whose pid is not the pane's, and neither it nor a cancel accepts the
    /// replacement.
    #[tokio::test]
    #[cfg(unix)]
    async fn a_real_tmux_respawn_without_a_command_never_replaces_the_original_tag() {
        const KEY: &str = "fedcba9876543210fedcba9876543210";
        let Some(real) = RealTmux::new("replay").await else {
            return;
        };
        server_that_keeps_dead_panes(&real).await;
        let program = real.catcher();
        let recovered = |identity: &TmuxSessionIdentity| {
            let identity = identity.clone();
            let real = &real;
            async move {
                let reply = real
                    .sh(&agent_pane_command(&identity, KEY).unwrap(), &[])
                    .await;
                read_agent_pane(reply.0, &reply.1)
            }
        };
        for (n, scenario) in ["kill", "ended", "lost-reply"].into_iter().enumerate() {
            let out = real.dir.join(format!("{scenario}.out"));
            let words = if scenario == "ended" {
                // The original ends by itself, and tmux keeps its pane.
                vec!["/bin/sh".to_owned(), "-c".to_owned(), "exit 0".to_owned()]
            } else {
                vec![program.clone(), out.to_string_lossy().into_owned()]
            };
            let launch = Launch {
                cli: None,
                agent: KEY,
                argv: &words,
                tmux: &tmux_path(),
            };
            let name = SessionName::parse(&format!("agent-{n}")).unwrap();
            let token = format!("{n:032x}");
            // `lost-reply`: only the session's token is kept, the reply is dropped.
            let (identity, named) = real.launch_unread(&name, &launch, &token).await;
            // The original has tagged its pane before anything replays it.
            for _ in 0..60 {
                if raw_tag(&real, named).starts_with(KEY) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let original = format!("{KEY}:{}", named.pid);
            assert_eq!(raw_tag(&real, named), original, "{scenario}");
            if scenario != "ended" {
                assert_eq!(recovered(&identity).await, Some(named), "{scenario}: alive");
            }
            tokio::time::sleep(Duration::from_millis(300)).await;

            // `respawn-pane` with no command: over a live process with `-k`, and
            // plainly once the process has ended.
            let pane = named.id.to_string();
            let args: &[&str] = if scenario == "ended" {
                &["respawn-pane", "-t", &pane]
            } else {
                &["respawn-pane", "-k", "-t", &pane]
            };
            assert_eq!(
                real.tmux(args).0,
                Some(0),
                "{scenario}: the pane was replayed"
            );
            tokio::time::sleep(Duration::from_millis(500)).await;

            // The original tag is intact, the replay ran no agent, and nothing
            // takes the replacement for the original.
            assert_eq!(raw_tag(&real, named), original, "{scenario}: tag kept");
            assert_eq!(
                recovered(&identity).await,
                None,
                "{scenario}: recovery refuses"
            );
            let now = real
                .panes(identity.key.runtime_id.as_str(), KEY)
                .into_iter()
                .find(|(p, ..)| *p == pane)
                .unwrap();
            assert!(!now.2, "{scenario}: the tag does not name the replacement");
            assert_eq!(escape(&real, &identity, named, KEY).await, Acted::Mismatch);
            let replaced = LaunchPane {
                id: named.id,
                pid: now.1,
            };
            assert_eq!(
                escape(&real, &identity, replaced, KEY).await,
                Acted::Mismatch
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert_eq!(std::fs::read(&out).unwrap_or_default(), Vec::<u8>::new());
        }
    }

    /// A live agent pane that moves to another session keeps its id and its
    /// process. The process check judges it by the server, the pane and the pid,
    /// across sessions: it is running, not ended, and ends only when the pane
    /// does. A cancel keeps the strict guard, session included, and refuses.
    #[tokio::test]
    #[cfg(unix)]
    async fn a_real_tmux_pane_moved_to_another_session_is_still_running_and_gets_no_key() {
        const KEY: &str = "fedcba9876543210fedcba9876543210";
        let Some(real) = RealTmux::new("moved").await else {
            return;
        };
        server_that_keeps_dead_panes(&real).await;
        let program = real.catcher();
        let out = real.dir.join("agent.out");
        let words = [program, out.to_string_lossy().into_owned()];
        let launch = Launch {
            cli: None,
            agent: KEY,
            argv: &words,
            tmux: &tmux_path(),
        };
        let name = SessionName::parse("agent").unwrap();
        let (identity, named, tagged) = real
            .launch(&name, &launch, "0123456789abcdef0123456789abcdef")
            .await;
        assert_eq!(tagged, Some(named));
        let id = identity.key.runtime_id.as_str().to_owned();
        // The session keeps a window of its own when the pane leaves.
        real.tmux(&["new-window", "-d", "-t", &id, "--", "/bin/cat"]);
        let targets = [ProcessTarget {
            key: identity.key.clone(),
            pane: named,
        }];
        let verdict = |real: &RealTmux| {
            let reply = real.tmux(&["list-panes", "-a", "-F", FORMAT_PROCESS]);
            let lines = read_process_lines(reply.0, &reply.1).unwrap();
            process_verdicts(lines.as_deref(), &targets)[0].1
        };
        assert_eq!(verdict(&real), ProcessVerdict::Running);

        // Moved to a window of its own in the same session: still the same
        // session, so the cancel is allowed and reaches the agent.
        let pane = named.id.to_string();
        real.tmux(&["break-pane", "-d", "-s", &pane]);
        assert_eq!(verdict(&real), ProcessVerdict::Running);
        assert_eq!(escape(&real, &identity, named, KEY).await, Acted::Done);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(std::fs::read(&out).unwrap_or_default(), [0x1b]);

        // Moved into another session: the pane runs on, and the process check
        // says so. It does not report an exit.
        let other = created_tmux_command([
            "new-session",
            "-d",
            "-P",
            "-F",
            FORMAT_CREATED,
            "-s",
            "other",
            "--",
            "/bin/sleep",
            "600",
        ])
        .unwrap();
        let other = real.identity(
            &SessionName::parse("other").unwrap(),
            real.sh(&other, &[]).await,
        );
        let moved = real.tmux(&[
            "join-pane",
            "-d",
            "-s",
            &pane,
            "-t",
            &format!("{}:", other.key.runtime_id.as_str()),
        ]);
        assert_eq!(moved.0, Some(0), "{moved:?}");
        let reply = real.tmux(&["list-panes", "-a", "-F", "#{pane_id} #{session_id}"]);
        assert!(
            reply
                .1
                .lines()
                .any(|l| l == format!("{pane} {}", other.key.runtime_id.as_str())),
            "the pane is in the other session now: {reply:?}"
        );
        assert_eq!(verdict(&real), ProcessVerdict::Running, "moved, not ended");
        // The strict guard refuses: the pane is not in the session it was
        // launched in. No second key reaches the agent.
        assert_eq!(escape(&real, &identity, named, KEY).await, Acted::Mismatch);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(std::fs::read(&out).unwrap_or_default(), [0x1b]);

        // The pane really ends: now it is reported ended (a dead pane the user
        // keeps, which has no status because it was killed).
        real.tmux(&["kill-pane", "-t", &pane]);
        assert_eq!(
            verdict(&real),
            ProcessVerdict::Ended {
                code: None,
                signal: None
            }
        );
    }

    /// The create must not leave `LC_ALL=C` in the server's environment: the
    /// server keeps the environment it starts with, and every window made
    /// later, the user's own included, inherits it.
    #[tokio::test]
    #[cfg(unix)]
    async fn a_real_tmux_started_by_a_create_keeps_the_locale_it_was_started_in() {
        let Some(real) = RealTmux::new("locale").await else {
            return;
        };
        let name = SessionName::parse("agent").unwrap();
        let launch = Launch {
            cli: None,
            agent: "fedcba9876543210fedcba9876543210",
            argv: &["/bin/sleep".to_owned(), "30".to_owned()],
            tmux: &tmux_path(),
        };
        let args = new_session_args(
            &name,
            "0123456789abcdef0123456789abcdef",
            None,
            Some(&launch),
        );
        let command = created_tmux_command(args.iter().map(String::as_str)).unwrap();
        let reply = real
            .sh(&command, &[("LC_ALL", std::ffi::OsStr::new("en_US.UTF-8"))])
            .await;
        real.identity(&name, reply);
        // A window the user opens later, from this server.
        let seen = real.dir.join("locale.out");
        real.tmux(&[
            "new-window",
            "-d",
            "-t",
            "agent:",
            "--",
            "/bin/sh",
            "-c",
            &format!("printf %s \"$LC_ALL\" > {}", seen.display()),
        ]);
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(std::fs::read_to_string(&seen).unwrap(), "en_US.UTF-8");
    }

    /// The host-side check refuses a word tmux would cut at its end (`x;`) or
    /// rewrite (`a\;b`) wherever it stands in the argv: the executable, a
    /// flag, a conversation id (`--session-id`, `--resume`, `resume`), a
    /// user argument and the last word. It is the check `start_agent_session`
    /// runs before any command is sent. A word with a `;` inside is no
    /// problem, and the arguments `new_session_args` builds from an accepted
    /// launch hold no `;` of their own: nothing is chained to the create.
    #[test]
    fn a_word_tmux_would_cut_or_rewrite_is_refused_at_every_place_of_the_argv() {
        const ID: &str = "0f0e0d0c-0b0a-4908-8706-050403020100";
        let shapes: [Vec<&str>; 3] = [
            vec!["/usr/bin/claude", "--session-id", ID, "--model", "opus"],
            vec!["/usr/bin/claude", "--resume", ID, "--model", "opus"],
            vec!["/usr/bin/codex", "resume", ID, "--search"],
        ];
        let refused = |argv: &[String]| {
            matches!(
                check_launch(&Launch {
                    cli: None,
                    agent: "fedcba9876543210fedcba9876543210",
                    argv,
                    tmux: "/usr/bin/tmux",
                }),
                Err(TmuxError::Refused(_))
            )
        };
        for shape in &shapes {
            let plain: Vec<String> = shape.iter().map(|&w| w.to_owned()).collect();
            assert!(!refused(&plain), "{plain:?}");
            for bad in ["x;", ";", r"a\;b", r"\;", r"x\;", r"x\\;"] {
                for at in 0..shape.len() {
                    let mut argv = plain.clone();
                    argv[at] = if at == 0 {
                        format!("{}{bad}", shape[0])
                    } else {
                        bad.to_owned()
                    };
                    assert!(refused(&argv), "{bad:?} at {at} of {shape:?}");
                    // The same word as an extra last word.
                    let mut last = plain.clone();
                    last.push(bad.to_owned());
                    assert!(refused(&last), "{bad:?} last of {shape:?}");
                }
            }
            // The id is a word like another: it ends in `;` or holds `\;`.
            for id in [format!("{ID};"), format!("{ID}\\;x")] {
                let argv: Vec<String> = shape
                    .iter()
                    .map(|&w| if w == ID { id.clone() } else { w.to_owned() })
                    .collect();
                assert!(refused(&argv), "{id:?} in {shape:?}");
            }
        }
        // A `;` inside a word is not at its end and is not escaped.
        let inside: Vec<String> = ["/usr/bin/claude", "a;b", "opus 4; rm -rf /", ";x"]
            .map(str::to_owned)
            .to_vec();
        assert!(!refused(&inside));
        let name = SessionName::parse("agent").unwrap();
        let launch = Launch {
            cli: None,
            agent: "fedcba9876543210fedcba9876543210",
            argv: &inside,
            tmux: "/usr/bin/tmux",
        };
        let args = new_session_args(
            &name,
            "0123456789abcdef0123456789abcdef",
            Some("/srv/a;b"),
            Some(&launch),
        );
        let own: Vec<_> = args
            .iter()
            .filter(|word| !inside.contains(word) && (word.ends_with(';') || word.contains("\\;")))
            .collect();
        assert!(
            own.is_empty(),
            "words of the create that tmux would cut: {own:?}"
        );
        // The folder is checked on the same path, anywhere it holds a `;`.
        for folder in ["/srv/a;", "/srv/a;b", r"/srv/a\;b", ";"] {
            let checked = check_create_request("0123456789abcdef0123456789abcdef", Some(folder));
            assert!(matches!(checked, Err(TmuxError::Refused(_))), "{folder:?}");
        }
    }

    #[test]
    fn the_launch_pane_is_read_only_when_exactly_one_live_pane_carries_the_tag() {
        let pane = |id, pid| {
            Some(LaunchPane {
                id: PaneId(id),
                pid,
            })
        };
        // One tagged pane among others is the launch pane, with its pid.
        assert_eq!(read_agent_pane(Some(0), "K %12 3301 - 1\n"), pane(12, 3301));
        assert_eq!(
            read_agent_pane(Some(0), "K %3 90 - 0\nK %12 3301 - 1\nK %13 91 - 0\n"),
            pane(12, 3301)
        );
        // A pane that ended and was kept is not a pane to send a key to.
        assert_eq!(read_agent_pane(Some(0), "K %12 3301 x97 1\n"), None);
        assert_eq!(read_agent_pane(Some(0), "K %12 3301 x 1\n"), None);
        for (code, text) in [
            // No pane carries the tag: the agent's pane is gone, or it was
            // respawned and its pid is not the tag's.
            (Some(0), "K %3 90 - 0\n"),
            // Two do: which one is the agent's is not known.
            (Some(0), "K %1 5 - 1\nK %2 6 - 1\n"),
            (Some(0), "MISMATCH\n"),
            (Some(0), ""),
            (Some(0), "K %\n"),
            (Some(0), "K %3\n"),
            (Some(0), "K %12 1\n"),
            (Some(0), "K %3 90\n"),
            (Some(0), "K %3 90 1\n"),
            (Some(0), "K 3 90 - 1\n"),
            (Some(0), "K %3 90 - 1"),
            (Some(0), "K %-3 90 - 1\n"),
            (Some(0), "K %3 90 - 2\n"),
            (Some(0), "K %3 90 - yes\n"),
            (Some(0), "K %3 90 - 1 \n"),
            (Some(0), "K %3 90 - 1 -\n"),
            (Some(0), "K %3 0 - 1\n"),
            (Some(0), "K %3 090 - 1\n"),
            (Some(0), "K %3 -4 - 1\n"),
            (Some(0), "K %3 x - 1\n"),
            (Some(0), "K %3 90 y - 1\n"),
            (Some(0), "K %3 90 x9y 1\n"),
            (Some(0), "K %3 90 -1 1\n"),
            // One line out of shape spoils the whole reply.
            (Some(0), "K %3 90 - 1\nnonsense\n"),
            (Some(1), "K %3 90 - 1\n"),
        ] {
            assert_eq!(read_agent_pane(code, text), None, "{text:?}");
        }
        assert_eq!(read_pane_list(Some(0), "MISMATCH\n"), PaneList::Gone);
        assert_eq!(
            read_pane_list(Some(1), "no server running on /tmp/tmux-1000/default\n"),
            PaneList::Gone
        );
        assert_eq!(
            read_pane_list(Some(0), "K %3 90 - 1\nbad\n"),
            PaneList::Unreadable
        );
        assert_eq!(
            read_pane_list(Some(0), "K %3 90 x97 0\n"),
            PaneList::Panes(vec![PaneLine {
                id: PaneId(3),
                pid: 90,
                state: PaneState::Dead(Some(97)),
                tagged: false,
            }])
        );
        // The wrapper's own statuses are named, the others are general.
        let why = |status, kept| match launch_failed(status, kept) {
            TmuxError::Refused(why) => why,
            other => panic!("{other:?}"),
        };
        assert!(why(Some(97), false).contains("folder"));
        assert!(why(Some(98), false).contains("tag"));
        assert_eq!(why(Some(1), false), "the agent exited at once");
        assert_eq!(why(None, false), "the agent exited at once");
        // A dead pane that was kept is said, from fixed words, with the reason.
        let kept = why(Some(97), true);
        assert!(kept.contains("folder") && kept.contains("kept"), "{kept}");
        assert!(why(None, true).contains("remain-on-exit"));
    }

    /// A tmux server that holds a live forwarded agent in its own environment,
    /// with an `update-environment` that keeps it: a session made the plain
    /// way inherits the socket, and an agent session made by the app does not.
    #[tokio::test]
    #[cfg(unix)]
    async fn a_real_tmux_server_with_a_forwarded_socket_gives_an_agent_none() {
        use std::os::unix::fs::PermissionsExt;
        let Some(real) = RealTmux::new("forward").await else {
            return;
        };
        let dump = real.dir.join("dump.sh");
        std::fs::write(
            &dump,
            "#!/bin/sh\nprintf 'AUTH=[%s] PID=[%s]' \"$SSH_AUTH_SOCK\" \"$SSH_AGENT_PID\" > \"$1\"\nsleep 30\n",
        )
        .unwrap();
        std::fs::set_permissions(&dump, std::fs::Permissions::from_mode(0o755)).unwrap();
        let program = dump.to_string_lossy().into_owned();
        let forwarded = [
            ("SSH_AUTH_SOCK", std::ffi::OsStr::new("/tmp/forwarded.sock")),
            ("SSH_AGENT_PID", std::ffi::OsStr::new("4242")),
        ];
        // The server starts from a login whose agent is forwarded.
        let keeper = created_tmux_command([
            "new-session",
            "-d",
            "-P",
            "-F",
            FORMAT_CREATED,
            "-s",
            "keeper",
            "--",
            "/bin/sleep",
            "60",
        ])
        .unwrap();
        real.identity(
            &SessionName::parse("keeper").unwrap(),
            real.sh(&keeper, &forwarded).await,
        );
        // The user's configuration keeps the variables.
        real.tmux(&["set-option", "-g", "update-environment", "DISPLAY"]);

        // The scenario is real: a session made the plain way gets the socket.
        let plain_out = real.dir.join("plain.out");
        let plain = created_tmux_command([
            "new-session",
            "-d",
            "-P",
            "-F",
            FORMAT_CREATED,
            "-s",
            "plain",
            "--",
            &program,
            &plain_out.to_string_lossy(),
        ])
        .unwrap();
        real.identity(
            &SessionName::parse("plain").unwrap(),
            real.sh(&plain, &[]).await,
        );
        // The agent session made by the app does not.
        let agent_out = real.dir.join("agent.out");
        let name = SessionName::parse("agent").unwrap();
        let words = [program.clone(), agent_out.to_string_lossy().into_owned()];
        let launch = Launch {
            cli: None,
            agent: "fedcba9876543210fedcba9876543210",
            argv: &words,
            tmux: &tmux_path(),
        };
        check_launch(&launch).unwrap();
        let args = new_session_args(
            &name,
            "0123456789abcdef0123456789abcdef",
            None,
            Some(&launch),
        );
        let command = created_tmux_command(args.iter().map(String::as_str)).unwrap();
        real.identity(&name, real.sh(&command, &[]).await);
        for _ in 0..60 {
            if plain_out.exists() && agent_out.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(
            std::fs::read_to_string(&plain_out).unwrap(),
            "AUTH=[/tmp/forwarded.sock] PID=[4242]"
        );
        assert_eq!(
            std::fs::read_to_string(&agent_out).unwrap(),
            "AUTH=[] PID=[]"
        );
    }

    #[test]
    fn a_screen_check_names_only_a_terminal_device_and_a_128_bit_hex_nonce() {
        for tty in ["/dev/pts/7", "/dev/ttys004", "/dev/tty1"] {
            assert!(client_tty_ok(tty), "{tty}");
        }
        for tty in [
            "",
            "pts/7",
            "/dev/",
            "/dev/pts/7'; kill-server; '",
            "/dev/pts/7 ",
            "/dev/../etc/passwd",
            "/dev/pts/$T",
            &format!("/dev/{}", "p".repeat(64)),
        ] {
            assert!(!client_tty_ok(tty), "{tty:?}");
        }
        let identity = TmuxSessionIdentity {
            key: SessionKey::new(
                HostRef::Saved(HostId::parse("web").unwrap()),
                RuntimeInstance::tmux(4000, 1_700_000_000),
                RuntimeId::parse("$3").unwrap(),
            ),
            created_seconds: 1_700_000_101,
        };
        let signal = |tty: &str, nonce: &str, save| {
            guarded_command(
                &identity,
                &Guarded::TitleSignal {
                    tty: tty.to_owned(),
                    nonce: nonce.to_owned(),
                    save,
                },
            )
        };
        // The command line quotes each word for `sh`: a quote inside one
        // reads as `'"'"'`.
        let quoted = |then: &str| then.replace('\'', r#"'"'"'"#);
        let nonce = "0f1e2d3c4b5a69788796a5b4c3d2e1f0";
        let format = format!(
            "set-titles-string '#{{?#{{==:#{{client_tty}},/dev/pts/7}},{nonce},#{{E:@tauminus-check-titles}}}}"
        );
        let first = signal(
            "/dev/pts/7",
            nonce,
            Some(TitleOptions {
                set_titles: true,
                string: false,
            }),
        )
        .unwrap();
        for part in [
            "if -F '#{==:#{@tauminus-check-saved},}' { set -F -t '$3' @tauminus-check-titles '#{set-titles-string}' ; set -F -t '$3' @tauminus-check-set-titles '#{set-titles}' ; set -t '$3' @tauminus-check-saved 'li' } ;",
            "set -t '$3' set-titles on ;",
            &format,
            // The last word's closing quote is the command line's.
            "; refresh-client -t '/dev/pts/7",
        ] {
            assert!(first.contains(&quoted(part)), "{part} in {first}");
        }
        // The second nonce: the title only, nothing kept again, no redraw
        // asked for (setting the option redraws every client).
        let second = signal("/dev/pts/7", nonce, None).unwrap();
        assert!(second.contains(&quoted(&format)), "{second}");
        assert!(!second.contains("refresh-client"), "{second}");
        assert!(!second.contains("@tauminus-check-saved"), "{second}");
        let restore = guarded_command(&identity, &Guarded::TitleRestore).unwrap();
        assert!(
            restore.contains(
                &quoted(
                    "if -F '#{@tauminus-check-saved}' { if -F '#{m:l?,#{@tauminus-check-saved}}' { set -F -t '$3' set-titles '#{@tauminus-check-set-titles}' } { set -u -t '$3' set-titles } ; if -F '#{m:?l,#{@tauminus-check-saved}}' { set -F -t '$3' set-titles-string '#{@tauminus-check-titles}' } { set -u -t '$3' set-titles-string } ; set -u -t '$3' @tauminus-check-titles ; set -u -t '$3' @tauminus-check-set-titles ; set -u -t '$3' @tauminus-check-saved }"
                )
            ),
            "{restore}"
        );
        let read = guarded_command(&identity, &Guarded::TitleOptions).unwrap();
        assert!(
            read.contains(
                &quoted(
                    "show-options -t '$3' set-titles ; show-options -t '$3' set-titles-string ; display-message -p T"
                )
            ),
            "{read}"
        );
        for (tty, nonce) in [
            ("/dev/pts/7'", nonce),
            ("/dev/pts/7'; kill-server", nonce),
            ("/dev/pts/7", ""),
            ("/dev/pts/7", "0f1e2d3c4b5a69788796a5b4c3d2e1f"),
            ("/dev/pts/7", "0f1e2d3c4b5a69788796a5b4c3d2e1f0a"),
            ("/dev/pts/7", "0f1e2d3c4b5a69788796a5b4c3d2e1f'"),
            ("/dev/pts/7", "#{pane_id}0f1e2d3c4b5a69788796a5b"),
            ("/dev/pts/7", "0f1e2d3c4b5a6978 796a5b4c3d2e1f0"),
        ] {
            assert!(
                matches!(signal(tty, nonce, None), Err(TmuxError::Refused(_))),
                "{tty:?} {nonce:?}"
            );
        }
    }

    #[test]
    fn title_options_are_read_only_from_their_documented_reply() {
        let read = |text: &str| read_title_options(Some(0), text).unwrap();
        let options = |set_titles, string| TitleOptions { set_titles, string };
        assert_eq!(read("T\n"), options(false, false));
        assert_eq!(read("set-titles on\nT\n"), options(true, false));
        assert_eq!(
            read("set-titles-string \"#S:#I \\\"#T\\\"\"\nT\n"),
            options(false, true)
        );
        assert_eq!(
            read("set-titles off\nset-titles-string x\nT\n"),
            options(true, true)
        );
        assert!(matches!(
            read_title_options(Some(0), "MISMATCH\n"),
            Err(TmuxError::Changed(Change::Mismatch))
        ));
        assert!(matches!(
            read_title_options(Some(1), "no server running on /tmp/tmux-1000/default\n"),
            Err(TmuxError::Changed(Change::NotRunning))
        ));
        for (code, text) in [
            (Some(0), ""),
            (Some(0), "T"),
            (Some(0), "set-titles on\n"),
            (Some(0), "set-titles-string x\nset-titles on\nT\n"),
            (Some(0), "set-titles on\nset-titles on\nT\n"),
            (Some(0), "status off\nT\n"),
            (Some(0), "T\nT\n"),
            (Some(0), "set-titles onT\n"),
            (Some(1), "invalid option: set-titles\n"),
            (None, "T\n"),
        ] {
            assert!(
                matches!(
                    read_title_options(code, text),
                    Err(TmuxError::CheckFailed(_))
                ),
                "{code:?} {text:?}"
            );
        }
    }

    /// The screen check on a real tmux, against the client the app's own
    /// attach command starts on a PTY, at 80 columns and at narrow ones down
    /// to 1: the start marker names the client's terminal; what a pane
    /// prints (the nonces as text, the alphabet over and over, its own
    /// titles with the nonces in them) never becomes a title tmux writes;
    /// the first nonce's title comes before a whole redraw and the second's
    /// after all of it; and the title options are as they were afterwards,
    /// whether the session set them itself or not.
    #[tokio::test]
    #[cfg(unix)]
    async fn a_real_tmux_shows_a_screen_check_s_token_after_the_redraw_it_asked_for() {
        if tokio::process::Command::new("script")
            .arg("--version")
            .output()
            .await
            .is_err()
        {
            return;
        }
        let Some(real) = RealTmux::new("screencheck").await else {
            return;
        };
        let name = SessionName::parse("check").unwrap();
        let args = new_session_args(&name, "0123456789abcdef0123456789abcdef", None, None);
        let command = created_tmux_command(args.iter().map(String::as_str)).unwrap();
        let identity = real.identity(&name, real.sh(&command, &[]).await);
        // A split window, as the review's case: two panes and a border.
        real.tmux(&["split-window", "-h", "-t", "check:"]);
        // Each width with one way the session may hold the title options.
        let id = identity.key.runtime_id.as_str().to_owned();
        for (width, local) in [
            (80, None),
            (23, Some(("off", "#S %Y a,b} \"q\" 'x' ##"))),
            (10, Some(("on", "#T"))),
            (2, None),
            (1, Some(("off", "x"))),
        ] {
            real.tmux(&["set", "-u", "-t", &id, "set-titles"]);
            real.tmux(&["set", "-u", "-t", &id, "set-titles-string"]);
            if let Some((on, string)) = local {
                real.tmux(&["set", "-t", &id, "set-titles", on]);
                real.tmux(&["set", "-t", &id, "set-titles-string", string]);
            }
            screen_check_at(&real, &identity, width, local.is_some()).await;
        }
    }

    /// One client `width` columns wide and 24 rows high, one check with
    /// fixed nonces on it, and what the client was sent, in order. `local`:
    /// the session sets both title options itself.
    #[cfg(unix)]
    #[expect(
        clippy::too_many_lines,
        reason = "one attach, one check, what the client was sent, in order, and the options after"
    )]
    async fn screen_check_at(
        real: &RealTmux,
        identity: &TmuxSessionIdentity,
        width: u16,
        local: bool,
    ) {
        use std::sync::{Arc, Mutex};
        use tokio::io::AsyncReadExt as _;
        let nonce = "fedcba9876543210fedcba9876543210";
        let attach = verified_tmux_attach(
            identity,
            Attach::Pty {
                utf8: true,
                nonce,
                sync: false,
                agent: false,
            },
        )
        .unwrap();
        std::fs::write(real.dir.join("attach.sh"), attach).unwrap();
        let mut client = tokio::process::Command::new("script")
            .args([
                "-qfec",
                &format!("stty rows 24 cols {width}; exec sh ./attach.sh"),
                "/dev/null",
            ])
            .current_dir(&real.dir)
            .env("TMUX_TMPDIR", &real.dir)
            .env("TERM", "xterm-256color")
            .env_remove("TMUX")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let seen = Arc::new(Mutex::new(Vec::<u8>::new()));
        let mut stdout = client.stdout.take().unwrap();
        let reader = tokio::spawn({
            let seen = Arc::clone(&seen);
            async move {
                let mut chunk = [0u8; 4096];
                while let Ok(n) = stdout.read(&mut chunk).await {
                    if n == 0 {
                        break;
                    }
                    seen.lock().unwrap().extend_from_slice(&chunk[..n]);
                }
            }
        });
        let bytes = || seen.lock().unwrap().clone();
        let find = |hay: &[u8], needle: &[u8]| hay.windows(needle.len()).position(|w| w == needle);
        let ack = format!("\u{1b}]777;tauminus-ack;{nonce}\u{7}").into_bytes();
        for _ in 0..100 {
            if find(&bytes(), &ack).is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let first = bytes();
        assert!(
            find(&first, &ack).is_some(),
            "{width}: no acknowledgement: {first:?}"
        );
        // The marker the outer shell printed names the client's terminal.
        let start = attach_start(nonce);
        let at =
            find(&first, &start).unwrap_or_else(|| panic!("no start: {first:?}")) + start.len();
        let end = at + first[at..].iter().position(|&b| b == 7).unwrap();
        let tty = std::str::from_utf8(&first[at..end])
            .unwrap()
            .strip_prefix(';')
            .unwrap()
            .to_owned();
        assert!(client_tty_ok(&tty), "{tty:?}");
        let listed = real.tmux(&["list-clients", "-F", "#{client_tty}"]).1;
        assert!(listed.lines().any(|line| line == tty), "{listed:?} {tty}");
        // Quiet first: the attach's own redraw is over.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let id = identity.key.runtime_id.as_str();
        let options = || real.tmux(&["show-options", "-t", id]).1;
        let n1 = "0f1e2d3c4b5a69788796a5b4c3d2e1f0";
        let n2 = "a1b2c3d4e5f60718293a4b5c6d7e8f90";
        let title_at = |hay: &[u8], from: usize, nonce: &str| {
            [&b"\x1b]0;"[..], b"\x1b]2;"]
                .iter()
                .flat_map(|start| {
                    [&b"\x07"[..], b"\x1b\\"].map(|end| [*start, nonce.as_bytes(), end].concat())
                })
                .filter_map(|title| {
                    find(&hay[from..], &title).map(|at| (from + at, from + at + title.len()))
                })
                .min()
        };
        let pane = format!("{id}:.0");
        // What a pane prints: the alphabet over and over, both nonces as
        // text, and its own titles that are the nonces.
        let print = |nonce: &str| {
            real.tmux(&[
                "send-keys",
                "-t",
                &pane,
                &format!(
                    "for i in 1 2 3 4 5 6 7 8; do printf 0123456789abcdef; done; printf '\\033]0;{nonce}\\007\\033]2;{nonce}\\033\\\\{n1}{n2}'"
                ),
                "Enter",
            ]);
        };
        print(n1);
        print(n2);
        tokio::time::sleep(Duration::from_millis(500)).await;

        // What a plain redraw of this client sends, to compare with the
        // check's: the screen is idle, so both draw the same panes.
        let before = bytes().len();
        real.tmux(&["refresh-client", "-t", &tty]);
        tokio::time::sleep(Duration::from_millis(500)).await;
        // One redraw: tmux hides the cursor while it draws. Its panes are
        // what comes before its last move to the status row, row 24: a line
        // feed, or a cursor move.
        let sent = bytes()[before..].to_vec();
        let hidden = find(&sent, b"\x1b[?25l")
            .unwrap_or_else(|| panic!("{width}: {:?}", String::from_utf8_lossy(&sent)));
        let shown_again = hidden
            + find(&sent[hidden..], b"\x1b[?25h")
                .unwrap_or_else(|| panic!("{width}: {:?}", String::from_utf8_lossy(&sent)));
        let reference = sent[hidden..shown_again].to_vec();
        let status_row = [&b"\r\n"[..], b"\x1b[24;1H"]
            .iter()
            .filter_map(|mark| reference.windows(mark.len()).rposition(|w| w == *mark))
            .max()
            .unwrap_or_else(|| panic!("{width}: {:?}", String::from_utf8_lossy(&reference)));
        let panes = printed_text(&reference[..status_row]);
        assert!(!panes.is_empty(), "{width}");
        assert_eq!(
            title_at(&bytes(), 0, n1).or(title_at(&bytes(), 0, n2)),
            None,
            "{width}: a pane's output made a title"
        );

        // The options as the session holds them, and as the check reads them.
        let held = options();
        let reply = real
            .sh(
                &guarded_command(identity, &Guarded::TitleOptions).unwrap(),
                &[],
            )
            .await;
        let parsed = read_title_options(reply.0, &reply.1).unwrap();
        assert_eq!(
            parsed,
            TitleOptions {
                set_titles: local,
                string: local
            },
            "{width}: {reply:?}"
        );

        let asked = bytes().len();
        let signal = |nonce: &str, save| {
            guarded_command(
                identity,
                &Guarded::TitleSignal {
                    tty: tty.clone(),
                    nonce: nonce.to_owned(),
                    save,
                },
            )
            .unwrap()
        };
        let reply = real.sh(&signal(n1, Some(parsed)), &[]).await;
        assert_eq!(read_action(reply.0, &reply.1), Acted::Done, "{reply:?}");
        let mut first = None;
        for _ in 0..100 {
            first = title_at(&bytes(), asked, n1);
            if first.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let (_, first_end) = first.unwrap_or_else(|| {
            panic!(
                "{width}: no first title: {:?}",
                String::from_utf8_lossy(&bytes()[asked..])
            )
        });
        // The pane prints both nonces and sets its title to the second:
        // still no title of tmux's.
        print(n2);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(
            title_at(&bytes(), first_end, n2),
            None,
            "{width}: {:?}",
            String::from_utf8_lossy(&bytes()[first_end..])
        );

        let reply = real.sh(&signal(n2, None), &[]).await;
        assert_eq!(read_action(reply.0, &reply.1), Acted::Done, "{reply:?}");
        let mut second = None;
        for _ in 0..100 {
            second = title_at(&bytes(), first_end, n2);
            if second.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let (second_at, _) = second.unwrap_or_else(|| {
            panic!(
                "{width}: no second title: {:?}",
                String::from_utf8_lossy(&bytes()[first_end..])
            )
        });
        // Right after the first title, a whole redraw: all a plain redraw
        // draws of the panes, and its end (the cursor shown again), all
        // before the second title.
        let between = bytes()[first_end..second_at].to_vec();
        assert!(
            between.starts_with(b"\x1b[?25l"),
            "{width}: {:?}",
            String::from_utf8_lossy(&between)
        );
        assert!(
            find(&between, b"\x1b[?25h").is_some(),
            "{width}: {:?}",
            String::from_utf8_lossy(&between)
        );
        let redraw = printed_text(&between);
        assert!(
            redraw.starts_with(&panes),
            "{width}: {:?} is not {:?}",
            String::from_utf8_lossy(&redraw),
            String::from_utf8_lossy(&panes)
        );

        let reply = real
            .sh(
                &guarded_command(identity, &Guarded::TitleRestore).unwrap(),
                &[],
            )
            .await;
        assert_eq!(read_action(reply.0, &reply.1), Acted::Done, "{reply:?}");
        assert_eq!(options(), held, "{width}: the options are as they were");
        let _ = client.kill().await;
        reader.abort();
    }

    /// The bytes a stream prints, escape sequences left out: CSI, `ESC`
    /// with intermediates, and the strings (OSC, DCS, APC, PM, SOS) up to
    /// BEL or ST. For tests that read a real client.
    #[cfg(unix)]
    fn printed_text(bytes: &[u8]) -> Vec<u8> {
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum Vt {
            Ground,
            Escape,
            Intermediate,
            Csi,
            Str,
            StrEscape,
        }
        let mut vt = Vt::Ground;
        let mut out = Vec::new();
        for &byte in bytes {
            if vt == Vt::Ground && byte != 0x1b {
                out.push(byte);
            }
            vt = match (vt, byte) {
                (Vt::Str, 0x07) | (Vt::StrEscape, b'\\') => Vt::Ground,
                (Vt::Str | Vt::StrEscape, 0x1b) => Vt::StrEscape,
                (Vt::Str | Vt::StrEscape, _) | (Vt::Escape, b']' | b'P' | b'_' | b'^' | b'X') => {
                    Vt::Str
                }
                (_, 0x1b) => Vt::Escape,
                (Vt::Escape, b'[') => Vt::Csi,
                (Vt::Escape | Vt::Intermediate, 0x20..=0x2f) => Vt::Intermediate,
                (Vt::Csi, 0x40..=0x7e) | (Vt::Escape | Vt::Intermediate | Vt::Ground, _) => {
                    Vt::Ground
                }
                (Vt::Csi, _) => Vt::Csi,
            };
        }
        out
    }

    #[test]
    fn an_agent_attach_never_applies_the_update_environment_list_and_a_plain_one_does() {
        let identity = TmuxSessionIdentity {
            key: SessionKey::new(
                HostRef::Saved(HostId::parse("web").unwrap()),
                RuntimeInstance::tmux(4000, 1_700_000_000),
                RuntimeId::parse("$3").unwrap(),
            ),
            created_seconds: 1_700_000_101,
        };
        let nonce = "0123456789abcdef0123456789abcdef";
        for (agent, flag) in [(true, " -E"), (false, "")] {
            let pty = verified_tmux_attach(
                &identity,
                Attach::Pty {
                    utf8: true,
                    nonce,
                    sync: true,
                    agent,
                },
            )
            .unwrap();
            let control = verified_tmux_attach(&identity, Attach::Control { agent }).unwrap();
            for command in [pty, control] {
                assert!(
                    command.contains(&format!("attach-session{flag} -t")),
                    "{agent}: {command}"
                );
                assert_eq!(command.contains("attach-session -E"), agent, "{command}");
            }
        }
    }

    /// The first scenario of a real attach, on a server with tmux's default
    /// configuration: a client that carries a forwarded agent attaches to an
    /// agent session, and a window made in that session afterwards must not
    /// see it. Attached the plain way, it does (which is why `-E` is there).
    #[tokio::test]
    #[cfg(unix)]
    async fn a_real_tmux_client_attaching_to_an_agent_session_leaves_its_environment_empty() {
        use std::os::unix::fs::PermissionsExt;
        use tokio::io::AsyncWriteExt as _;
        let Some(real) = RealTmux::new("attachenv").await else {
            return;
        };
        let keeper = created_tmux_command([
            "new-session",
            "-d",
            "-P",
            "-F",
            FORMAT_CREATED,
            "-s",
            "keeper",
            "--",
            "/bin/sleep",
            "60",
        ])
        .unwrap();
        // The default configuration: tmux's own update-environment list.
        real.identity(
            &SessionName::parse("keeper").unwrap(),
            real.sh(&keeper, &[]).await,
        );

        let name = SessionName::parse("agent").unwrap();
        let words = ["/bin/sleep".to_owned(), "60".to_owned()];
        let launch = Launch {
            cli: None,
            agent: "fedcba9876543210fedcba9876543210",
            argv: &words,
            tmux: &tmux_path(),
        };
        check_launch(&launch).unwrap();
        let args = new_session_args(
            &name,
            "0123456789abcdef0123456789abcdef",
            None,
            Some(&launch),
        );
        let command = created_tmux_command(args.iter().map(String::as_str)).unwrap();
        let identity = real.identity(&name, real.sh(&command, &[]).await);
        let id = identity.key.runtime_id.as_str().to_owned();

        let dump = real.dir.join("dump.sh");
        std::fs::write(
            &dump,
            "#!/bin/sh\nprintf 'AUTH=[%s] PID=[%s] GPG=[%s]' \"$SSH_AUTH_SOCK\" \"$SSH_AGENT_PID\" \"$GPG_AGENT_INFO\" > \"$1\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&dump, std::fs::Permissions::from_mode(0o755)).unwrap();
        let window_sees = |tag: &str| {
            let out = real.dir.join(format!("{tag}.out"));
            real.tmux(&[
                "new-window",
                "-d",
                "-t",
                &format!("{id}:"),
                "--",
                &dump.to_string_lossy(),
                &out.to_string_lossy(),
            ]);
            out
        };
        let text_of = |out: &std::path::Path| {
            for _ in 0..60 {
                if let Ok(text) = std::fs::read_to_string(out) {
                    return text;
                }
                std::thread::park_timeout(Duration::from_millis(50));
            }
            panic!("no output at {}", out.display());
        };
        // Before any attach: empty.
        assert_eq!(text_of(&window_sees("before")), "AUTH=[] PID=[] GPG=[]");

        // A client with a forwarded agent attaches, as the app does, in the
        // way it does for an agent session; then a new window.
        let client_env = [
            ("SSH_AUTH_SOCK", std::ffi::OsStr::new("/tmp/client.sock")),
            ("SSH_AGENT_PID", std::ffi::OsStr::new("999")),
        ];
        for (agent, expected) in [
            (true, "AUTH=[] PID=[] GPG=[]"),
            (false, "AUTH=[/tmp/client.sock] PID=[999] GPG=[]"),
        ] {
            let attach = verified_tmux_attach(&identity, Attach::Control { agent }).unwrap();
            let mut run = tokio::process::Command::new("sh");
            run.args(["-c", &attach])
                .env("TMUX_TMPDIR", &real.dir)
                .env_remove("TMUX")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            for (name, value) in client_env {
                run.env(name, value);
            }
            let mut client = run.spawn().unwrap();
            tokio::time::sleep(Duration::from_millis(500)).await;
            let seen = text_of(&window_sees(if agent { "agent" } else { "plain" }));
            assert_eq!(seen, expected, "agent attach: {agent}");
            // End the control client: an empty line detaches it.
            let mut stdin = client.stdin.take().unwrap();
            stdin.write_all(b"\n").await.unwrap();
            drop(stdin);
            let _ = client.wait().await;
            // The plain attach changed the session's environment: put it back
            // for the next round.
            real.tmux(&["set-environment", "-t", &id, "SSH_AUTH_SOCK", ""]);
            real.tmux(&["set-environment", "-t", &id, "SSH_AGENT_PID", ""]);
        }
    }

    #[test]
    fn a_failed_tmux_action_means_what_the_agent_runtime_needs_to_know() {
        let unavailable =
            |e: TmuxError| matches!(agent_error(e), AgentRuntimeError::Unavailable(_));
        assert_eq!(
            agent_error(TmuxError::Changed(Change::Gone)),
            AgentRuntimeError::NotFound
        );
        assert_eq!(
            agent_error(TmuxError::Changed(Change::InstanceChanged)),
            AgentRuntimeError::NotFound
        );
        assert!(unavailable(TmuxError::CheckFailed(
            "The host could not be reached.".into()
        )));
        assert!(unavailable(TmuxError::NotInstalled));
        assert!(unavailable(TmuxError::TooOld("3.1".into())));
        // A request that was sent is a session that may exist, not one that
        // is unavailable.
        assert!(matches!(
            agent_error(TmuxError::Unconfirmed),
            AgentRuntimeError::MayExist(_)
        ));
        assert!(matches!(
            agent_error(TmuxError::Refused("no".into())),
            AgentRuntimeError::Failed(_)
        ));
    }

    fn launch_words() -> Vec<String> {
        [
            "/home/dev/.local/bin/claude",
            "--permission-mode",
            "default",
            "opus 4; rm -rf /",
            "$(touch pwned)",
            "`touch pwned`",
            "it's \"quoted\"",
            "*",
            "",
            r"back\slash\x",
            "a;b",
            "#(touch pwned)",
            "#{pid}",
            "%Y",
            "h\u{e9}llo \u{1f916}",
            "~",
            "--",
        ]
        .map(str::to_owned)
        .to_vec()
    }

    /// The argv of a launch reaches tmux word for word through each login
    /// shell found on this machine, and no word runs anything on the way.
    #[tokio::test]
    #[cfg(unix)]
    async fn the_launch_argv_survives_real_outer_shells() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("tauminus-launch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // A tmux that writes its arguments, NUL after each.
        let tmux = dir.join("tmux");
        std::fs::write(
            &tmux,
            "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\0' \"$a\"; done > \"$TAUMINUS_TEST_OUT\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&tmux, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Words that end in `;` are refused before they are sent, so the
        // list holds none at its end.
        let words = launch_words();
        let launch = Launch {
            cli: None,
            agent: "fedcba9876543210fedcba9876543210",
            argv: &words,
            tmux: &tmux_path(),
        };
        let name = SessionName::parse("tauminus-agent-01234567").unwrap();
        let args = new_session_args(
            &name,
            "0123456789abcdef0123456789abcdef",
            Some("/srv/web"),
            Some(&launch),
        );
        let command = created_tmux_command(args.iter().map(String::as_str)).unwrap();
        let mut expected = vec!["-L".to_owned(), "default".to_owned()];
        expected.extend(args);

        let mut ran = 0;
        for shell in ["sh", "dash", "bash", "zsh", "ksh", "fish"] {
            let out = dir.join(format!("out-{shell}"));
            let path = format!(
                "{}:{}",
                dir.display(),
                std::env::var("PATH").unwrap_or_default()
            );
            let Ok(run) = tokio::process::Command::new(shell)
                .args(["-c", &command])
                .env("PATH", path)
                .env("TAUMINUS_TEST_OUT", &out)
                .current_dir(&dir)
                .output()
                .await
            else {
                continue;
            };
            assert!(
                run.status.success(),
                "{shell}: {}",
                String::from_utf8_lossy(&run.stderr)
            );
            let written = std::fs::read(&out).unwrap();
            let got: Vec<String> = written
                .strip_suffix(&[0])
                .unwrap()
                .split(|&b| b == 0)
                .map(|w| String::from_utf8(w.to_vec()).unwrap())
                .collect();
            assert_eq!(got, expected, "{shell}");
            ran += 1;
        }
        assert!(ran > 0, "no shell ran");
        // None of the words ran: no file was made.
        assert!(!dir.join("pwned").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The real tmux of this machine, on a socket folder of its own under a
    /// temporary `TMUX_TMPDIR`, runs the argv as words with both tokens in
    /// its environment, and answers with the session's identity. The server
    /// ends with its only session, and no other tmux server is touched.
    /// Skipped where tmux 3.2 or later is not installed.
    #[tokio::test]
    #[cfg(unix)]
    async fn a_real_tmux_runs_the_launch_argv_as_words_with_both_tokens() {
        use std::os::unix::fs::PermissionsExt;
        let version = tokio::process::Command::new("tmux")
            .arg("-V")
            .output()
            .await;
        let Ok(version) = version else { return };
        let text = String::from_utf8_lossy(&version.stdout).into_owned();
        let usable = text
            .strip_prefix("tmux ")
            .and_then(|v| TmuxVersion::parse(v.trim_end()))
            .is_some_and(|v| v >= TmuxVersion::MIN);
        if !usable {
            return;
        }
        let dir = std::env::temp_dir().join(format!("tauminus-real-tmux-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let agent = dir.join("agent.sh");
        std::fs::write(
            &agent,
            "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\0' \"$a\"; done > \"$TAUMINUS_TEST_OUT\"\nprintf '%s %s' \"$TAUMINUS_AGENT\" \"$TAUMINUS_SESSION\" > \"$TAUMINUS_TEST_OUT.env\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();
        let exe = agent.to_string_lossy().into_owned();

        // What `check_launch` lets through reaches the agent as it is: tmux
        // expands none of it, and only a trailing or escaped `;` is its own.
        let awkward: Vec<String> = [
            "--permission-mode",
            "opus 4; rm -rf /",
            "$(touch pwned)",
            "it's",
            "*",
            "",
            "--",
            "-x",
            "a;b",
            r"a\b",
            r"a\\b",
            "#(touch pwned2)",
            "#{pid}",
            "#{session_name}x",
            "%Y",
            "##",
            "h\u{e9}llo \u{1f916}",
        ]
        .map(str::to_owned)
        .to_vec();
        // Several words, and a lone executable that tmux hands to a shell.
        for (n, extra) in [awkward, Vec::new()].into_iter().enumerate() {
            let mut command_words = vec![exe.clone()];
            command_words.extend(extra);
            let launch = Launch {
                cli: None,
                agent: "fedcba9876543210fedcba9876543210",
                argv: &command_words,
                tmux: &tmux_path(),
            };
            check_launch(&launch).unwrap();
            let name = SessionName::parse(&format!("tauminus-agent-{n}")).unwrap();
            let args = new_session_args(
                &name,
                "0123456789abcdef0123456789abcdef",
                Some(&dir.to_string_lossy()),
                Some(&launch),
            );
            let command = created_tmux_command(args.iter().map(String::as_str)).unwrap();
            let out = dir.join(format!("out{n}"));
            let run = tokio::process::Command::new("sh")
                .args(["-c", &command])
                .env("TMUX_TMPDIR", &dir)
                .env("TAUMINUS_TEST_OUT", &out)
                .env_remove("TMUX")
                .output()
                .await
                .unwrap();
            let reply = String::from_utf8_lossy(&run.stdout).into_owned();
            // The reply that made the session also names its pane.
            let (_, id, _, pane) = read_created_with_pane(&name, run.status.code(), &reply)
                .unwrap_or_else(|e| panic!("{e}: {reply:?}"));
            assert!(id.as_str().starts_with('$'));
            assert_eq!(pane.id.0, 0, "the first pane of a new server");
            let env = std::path::PathBuf::from(format!("{}.env", out.display()));
            for _ in 0..100 {
                if env.exists() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let written = std::fs::read(&out).unwrap_or_default();
            let got: Vec<String> = written
                .split(|&b| b == 0)
                .map(|w| String::from_utf8(w.to_vec()).unwrap())
                .collect();
            let got: Vec<String> = got[..got.len() - 1].to_vec();
            assert_eq!(got, command_words[1..], "case {n}");
            assert_eq!(
                std::fs::read_to_string(&env).unwrap(),
                "fedcba9876543210fedcba9876543210 0123456789abcdef0123456789abcdef"
            );
        }
        assert!(!dir.join("pwned").exists() && !std::path::Path::new("pwned").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn client_version_names_the_version_tmux_reports() {
        assert_eq!(
            read_client_version(&reply("tmux 3.1c\n", Some(0))).unwrap(),
            "3.1c"
        );
        assert_eq!(
            read_client_version(&reply("tmux next-3.6\n", Some(0))).unwrap(),
            "next-3.6"
        );
        assert!(matches!(
            read_client_version(&reply("sh: tmux: not found\n", Some(127))),
            Err(TmuxError::NotInstalled)
        ));
        let long = format!("tmux 3.{}\n", "1".repeat(40));
        for (text, code) in [
            ("tmux 3.1c", Some(0)),
            ("tmux 3.1c\n", Some(1)),
            ("tmux \u{1b}[31m3.1\n", Some(0)),
            ("tmux unknown\n", Some(0)),
            (long.as_str(), Some(0)),
        ] {
            assert!(
                matches!(
                    read_client_version(&reply(text, code)),
                    Err(TmuxError::CheckFailed(_))
                ),
                "{text:?}"
            );
        }
    }

    #[test]
    fn server_version_requires_one_valid_server_reply() {
        assert!(
            matches!(read_server_version(&reply("3.3a\n", Some(0))), Some(ServerVersion::Running(v)) if v == "3.3a")
        );
        assert!(matches!(
            read_server_version(&reply(
                "no server running on /tmp/tmux-1000/default\n",
                Some(1)
            )),
            Some(ServerVersion::Stopped)
        ));
        for text in ["", "3.3a\n3.4\n", "version unknown"] {
            assert!(read_server_version(&reply(text, Some(0))).is_none());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn version_query_reads_a_live_empty_server_and_leaves_an_absent_socket_alone() {
        use std::io::ErrorKind;
        use std::process::Stdio;
        use std::time::Duration;
        use tokio::process::Command;
        use tokio::time::timeout;

        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        let binary = match Command::new("tmux").arg("-V").output().await {
            Err(error) if error.kind() == ErrorKind::NotFound => return,
            result => result.unwrap(),
        };
        assert!(binary.status.success());
        let binary = String::from_utf8(binary.stdout).unwrap();
        let version = binary.trim().strip_prefix("tmux ").unwrap();
        let query = async || {
            let request = server_version_request();
            let mut cmd = Command::new(&request.argv[0]);
            cmd.args(&request.argv[1..]).envs(request.env);
            for name in request.env_remove {
                cmd.env_remove(name);
            }
            // A freshly upgraded client may be querying an older, still-running server.
            if let Some(path) = std::env::var_os("TAUMINUS_TEST_TMUX_CLIENT_PATH") {
                cmd.env("PATH", path);
            }
            let out = timeout(
                Duration::from_secs(3),
                cmd.env("TMUX_TMPDIR", dir).kill_on_drop(true).output(),
            )
            .await;
            out.map(|out| {
                let out = out.unwrap();
                read_server_version(&reply(
                    std::str::from_utf8(&out.stdout).unwrap(),
                    out.status.code(),
                ))
            })
        };
        assert!(matches!(query().await, Ok(Some(ServerVersion::Stopped))));
        assert_eq!(dir.read_dir().unwrap().count(), 0);
        let run = async |args: &[&str]| {
            let ok = Command::new("tmux")
                .args(args)
                .env_remove("TMUX")
                .env("TMUX_TMPDIR", dir)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .status()
                .await
                .unwrap();
            assert!(ok.success(), "{args:?}");
        };
        run(&["-f", "/dev/null", "new-session", "-d", "-s", "last"]).await;
        let active = query().await;
        run(&["set-option", "-s", "exit-empty", "off"]).await;
        run(&["kill-session", "-t", "last"]).await;
        let empty = query().await;
        run(&["kill-server"]).await;
        for state in [active, empty] {
            assert!(
                matches!(state, Ok(Some(ServerVersion::Running(s))) if s == version),
                "the client must return the live server's version {version} without waiting for pipe EOF"
            );
        }
        assert!(matches!(query().await, Ok(Some(ServerVersion::Stopped))));
    }

    #[test]
    fn reads_a_host_bound_session_key_and_witness_for_each_session() {
        let host = HostId::parse("web").unwrap();
        let TmuxSessionScan::Sessions(sessions) = parse(
            &host,
            &reply(
                "123 1700000000 $0 1700000003\n123 1700000000 $3 1700000005\n",
                Some(0),
            ),
        )
        .unwrap() else {
            panic!("expected session identities");
        };
        assert_eq!(sessions.len(), 2);
        assert_eq!(
            sessions[1].key,
            SessionKey::new(
                HostRef::Saved(host),
                RuntimeInstance::tmux(123, 1_700_000_000),
                RuntimeId::parse("$3").unwrap(),
            )
        );
        assert_eq!(sessions[1].created_seconds, 1_700_000_005);
    }

    #[test]
    fn only_the_default_socket_absence_diagnostics_confirm_no_server() {
        let host = HostId::parse("web").unwrap();
        for text in [
            "no server running on /tmp/tmux-1000/default\n",
            "error connecting to /tmp/tmux-1000/default (No such file or directory)\n",
        ] {
            assert_eq!(
                parse(&host, &reply(text, Some(1))).unwrap(),
                TmuxSessionScan::NotRunning
            );
        }
        for text in [
            "",
            "error connecting to /tmp/tmux-1000/default (Permission denied)\n",
            "no server running on /tmp/tmux-1000/other\n",
            "no server running on /tmp/tmux-1000/default\nanother error\n",
        ] {
            assert!(parse(&host, &reply(text, Some(1))).is_err(), "{text}");
        }
        assert_eq!(
            parse(&host, &reply("sh: tmux: not found\n", Some(127))).unwrap(),
            TmuxSessionScan::NotInstalled
        );
        assert!(parse(&host, &reply("sh: id: not found\n", Some(125))).is_err());
        let refused = parse(&host, &reply("", Some(UNSAFE_SOCKET_FOLDER))).unwrap_err();
        assert!(refused.to_string().contains("not private"), "{refused}");
    }

    /// Runs the real wire script with tmux's own socket folder under `tmp`.
    async fn run_listing(tmp: &std::path::Path) -> (Option<i32>, String) {
        run_wire(Wire::Listing, tmp).await
    }

    async fn run_wire(wire: Wire, tmp: &std::path::Path) -> (Option<i32>, String) {
        let command = tmux_command(wire, ["list-sessions"]).unwrap();
        let out = tokio::process::Command::new("sh")
            .args(["-c", &command])
            .env("TMUX_TMPDIR", tmp)
            .output()
            .await
            .unwrap();
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        )
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn a_socket_folder_another_account_could_have_made_is_refused() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
        let root = std::env::temp_dir().join(format!("tauminus-guard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let uid = std::fs::metadata(&root).unwrap().uid();
        let folder = root.join(format!("tmux-{uid}"));
        // Missing folder: a missing server, as before.
        assert_ne!(run_listing(&root).await.0, Some(UNSAFE_SOCKET_FOLDER));
        std::fs::create_dir(&folder).unwrap();
        for (mode, safe) in [
            (0o700, true),
            (0o777, false),
            (0o770, false),
            (0o755, false),
            (0o750, true),
        ] {
            std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(mode)).unwrap();
            let (code, text) = run_listing(&root).await;
            assert_eq!(code != Some(UNSAFE_SOCKET_FOLDER), safe, "{mode:o} {text}");
        }
        // A link to a folder is refused even when the target is safe.
        std::fs::remove_dir(&folder).unwrap();
        let target = root.join("elsewhere");
        std::fs::create_dir(&target).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700)).unwrap();
        symlink(&target, &folder).unwrap();
        assert_eq!(run_listing(&root).await.0, Some(UNSAFE_SOCKET_FOLDER));
        assert_eq!(
            run_wire(Wire::Client, &root).await.0,
            Some(UNSAFE_SOCKET_FOLDER)
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn malformed_ambiguous_and_truncated_output_does_not_describe_sessions() {
        let host = HostId::parse("web").unwrap();
        for text in [
            "0 123 $0 456\n",
            "0012 123 $0 456\n",
            "12 123 $00 456\n",
            "12 123 bad 456\n",
            "12 123 $0 456 extra\n",
            "12 123 $0 456\n12 123 $0 456\n",
            "12 123 $0 456\n13 124 $1 460\n",
        ] {
            assert!(parse(&host, &reply(text, Some(0))).is_err(), "{text}");
        }
        let mut cut = reply("12 123 $0 456\n", Some(0));
        cut.truncated = true;
        assert!(parse(&host, &cut).is_err());
    }
}
