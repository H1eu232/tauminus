// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Local shell sessions over the platform pseudo-terminal: openpty on Unix,
//! `ConPTY` on Windows.
//!
//! PTY reads and writes block, so each session runs three OS threads:
//! - the reader moves output into a bounded channel and blocks when the
//!   session pump stops reading, which is how backpressure reaches the shell;
//! - the writer applies input and resizes in arrival order;
//! - the waiter blocks until the shell exits and reports the exit code.
//!
//! The session ends when the shell exits, as in a terminal emulator, not when
//! the PTY reaches EOF: a background job started with `nohup` can keep the PTY
//! open long after the shell is gone. The reader then lingers until that job
//! writes or closes the terminal, which is the same lifetime a terminal window
//! would give it.
//!
//! Termination bypasses the input queue. [`PtyTerminator`] signals the process
//! groups directly, so a writer stuck on a full PTY input buffer cannot delay
//! it. See [`process`] for why those signals can never hit a reused pid.

mod local_fs;
mod local_host;
mod process;
mod shells;

use std::io::{self, Read, Write};
use std::sync::{Arc, Mutex, PoisonError, mpsc as std_mpsc};
use std::task::Poll;
use std::thread;
use std::time::Duration;

use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};
use tauminus_app::ports::{
    InputDelivery, LaunchError, PtyLauncher, TerminalEvent, TerminalInput, TerminalStream,
    Terminator,
};
use tauminus_domain::{LocalShell, TerminalSize};
use tokio::sync::mpsc;
use tracing::{debug, warn};

/// Read buffer per session. Matches the default output batch so one read can
/// fill one IPC message.
const READ_BUFFER_BYTES: usize = 64 * 1024;
/// Queued output chunks per session: at most 4 x 64 KiB = 256 KiB buffered
/// before the reader blocks. A small queue keeps Ctrl-C responsive during a
/// flood, because less old output stands in front of the prompt.
const EVENT_QUEUE: usize = 4;
/// Queued input messages per session before writers wait.
const INPUT_QUEUE: usize = 64;
/// After the shell exits, how long the waiter lets the reader drain output
/// still in the PTY before reporting the exit.
const EXIT_DRAIN: Duration = Duration::from_millis(200);

pub use local_fs::LocalProjectFs;
pub use local_host::LocalHost;
pub use shells::NativeShellFinder;

/// Launches local shells with the operating system's PTY.
#[derive(Debug, Default, Clone, Copy)]
pub struct NativePtyLauncher;

impl PtyLauncher for NativePtyLauncher {
    fn launch(
        &self,
        shell: &LocalShell,
        size: TerminalSize,
    ) -> Result<TerminalStream, LaunchError> {
        let command = command_for(shell);
        #[cfg(windows)]
        check_cmd_working_directory(&command)?;
        let program = command.get_argv().first().map_or_else(
            || "default shell".to_owned(),
            |p| p.to_string_lossy().into_owned(),
        );
        let launch_error = |source: io::Error| LaunchError::Spawn {
            program: program.clone(),
            source,
        };

        let pair = native_pty_system()
            .openpty(pty_size(size))
            .map_err(|e| launch_error(io::Error::other(e)))?;
        let child = pair.slave.spawn_command(command).map_err(|error| {
            // The OS rejects a vanished cwd at spawn. Distinguish it from
            // an unavailable executable so the pane can offer a new folder.
            if let Some(path) = &shell.cwd
                && let Err(source) = std::fs::read_dir(path)
            {
                return LaunchError::FolderUnavailable {
                    path: path.clone(),
                    source,
                };
            }
            launch_error(io::Error::other(error))
        })?;
        // The child holds its own copy of the slave side. Closing ours lets the
        // reader see EOF when the child exits.
        drop(pair.slave);

        let reader = pair.master.try_clone_reader().map_err(io::Error::other)?;
        let readiness = PtyReadiness::new(&*pair.master);
        let writer = pair.master.take_writer().map_err(io::Error::other)?;
        let read_ready = readiness.clone();
        let master = Arc::new(Mutex::new(pair.master));
        let guard = Arc::new(process::ProcessGuard::default());
        let terminator = PtyTerminator {
            guard: Arc::clone(&guard),
            killer: Mutex::new(child.clone_killer()),
            #[cfg(unix)]
            shell_pid: child.process_id().and_then(|pid| i32::try_from(pid).ok()),
            #[cfg(unix)]
            master: Arc::clone(&master),
        };

        let (events_tx, events_rx) = mpsc::channel(EVENT_QUEUE);
        let (input_tx, input_rx) = mpsc::channel(INPUT_QUEUE);
        // Closed by the reader when it stops, so the waiter knows the PTY is
        // drained.
        let (reader_done_tx, reader_done_rx) = std_mpsc::channel::<()>();

        let reader_events = events_tx.clone();
        thread::Builder::new()
            .name("pty-reader".into())
            .spawn(move || read_loop(reader, &reader_events, reader_done_tx, &read_ready))?;
        thread::Builder::new()
            .name("pty-writer".into())
            .spawn(move || write_loop(&master, writer, input_rx, &readiness))?;
        thread::Builder::new()
            .name("pty-waiter".into())
            .spawn(move || {
                let code = process::wait_for_exit(child, &guard);
                let _ = reader_done_rx.recv_timeout(EXIT_DRAIN);
                let _ = events_tx.blocking_send(TerminalEvent::Exited { code });
            })?;

        Ok(TerminalStream {
            input: input_tx,
            events: events_rx,
            terminator: Box::new(terminator),
        })
    }
}

/// Ends the shell the way closing a terminal window does.
///
/// `terminate` sends SIGHUP to the terminal's foreground process group and to
/// the shell's group, so a running `sleep` or `vim` ends with the shell.
/// `kill` sends SIGKILL to the same groups, for shells that ignore SIGHUP. On
/// Windows both terminate the shell process, and closing the pseudo console
/// ends its clients. Both do nothing once the shell has been reaped.
///
/// Dropping the terminator terminates the shell: once the session's owner is
/// gone, nothing can read its output.
struct PtyTerminator {
    guard: Arc<process::ProcessGuard>,
    killer: Mutex<Box<dyn ChildKiller + Send + Sync>>,
    #[cfg(unix)]
    shell_pid: Option<i32>,
    /// Read for the terminal's foreground process group, which only Unix has.
    #[cfg(unix)]
    master: Arc<Mutex<Box<dyn MasterPty + Send>>>,
}

impl PtyTerminator {
    fn end(&self, ending: process::Ending) {
        // Lock order: guard, then master. The writer takes only the master and
        // the waiter only the guard, so this cannot deadlock.
        self.guard.while_alive(|| {
            #[cfg(unix)]
            {
                let foreground = self
                    .master
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .process_group_leader();
                process::signal_groups(foreground, self.shell_pid, ending);
            }
            if cfg!(windows) || ending == process::Ending::HangUp {
                process::kill_with(&self.killer);
            }
        });
    }
}

impl Terminator for PtyTerminator {
    fn terminate(&self) {
        self.end(process::Ending::HangUp);
    }

    fn kill(&self) {
        self.end(process::Ending::Kill);
    }
}

impl Drop for PtyTerminator {
    fn drop(&mut self) {
        self.terminate();
    }
}

/// Variables that the `AppImage` launcher sets for the app itself. A shell that
/// inherits them loads the app's bundled libraries instead of the system's.
const APPIMAGE_VARIABLES: &[&str] = &[
    "APPDIR",
    "APPIMAGE",
    "ARGV0",
    "OWD",
    "LD_LIBRARY_PATH",
    "GDK_PIXBUF_MODULE_FILE",
    "GIO_MODULE_DIR",
    "GSETTINGS_SCHEMA_DIR",
    "GST_PLUGIN_SYSTEM_PATH",
    "GST_PLUGIN_SYSTEM_PATH_1_0",
    "GTK_PATH",
    "GTK_IM_MODULE_FILE",
    "PYTHONHOME",
    "PYTHONPATH",
];

fn command_for(shell: &LocalShell) -> CommandBuilder {
    let mut command = match &shell.program {
        Some(program) => {
            let mut command = CommandBuilder::new(program);
            command.args(&shell.args);
            command
        }
        None => CommandBuilder::new_default_prog(),
    };
    if let Some(cwd) = &shell.cwd {
        command.cwd(cwd);
    }
    remove_launcher_environment(&mut command);
    command.env("TERM", "xterm-256color");
    command.env("COLORTERM", "truecolor");
    for (name, value) in &shell.env {
        command.env(name, value);
    }
    command
}

/// Even when CreateProcessW accepts a UNC cwd, cmd.exe silently changes to
/// the Windows directory. Other shells, including PowerShell, can retain it.
#[cfg(windows)]
fn check_cmd_working_directory(command: &CommandBuilder) -> Result<(), LaunchError> {
    use std::ffi::OsStr;
    use std::path::{Component, Path, Prefix};
    let Some(path) = command.get_cwd().map(Path::new) else {
        return Ok(());
    };
    if let Some(Component::Prefix(prefix)) = path.components().next()
        && matches!(prefix.kind(), Prefix::UNC(..) | Prefix::VerbatimUNC(..))
    {
        let program = command
            .get_argv()
            .first()
            .map(AsRef::as_ref)
            .or_else(|| command.get_env("ComSpec"))
            .unwrap_or(OsStr::new("cmd.exe"));
        if Path::new(program).file_name().is_some_and(|name| {
            name.eq_ignore_ascii_case("cmd.exe") || name.eq_ignore_ascii_case("cmd")
        }) {
            return Err(LaunchError::FolderUnavailable {
                path: path.to_owned(),
                source: io::Error::new(
                    io::ErrorKind::Unsupported,
                    "cmd.exe cannot start in a UNC folder",
                ),
            });
        }
    }
    Ok(())
}

fn remove_launcher_environment(command: &mut CommandBuilder) {
    if command.get_env("APPIMAGE").is_some() {
        for name in APPIMAGE_VARIABLES {
            command.env_remove(name);
        }
    }
}

fn pty_size(size: TerminalSize) -> PtySize {
    PtySize {
        rows: size.rows(),
        cols: size.cols(),
        pixel_width: 0,
        pixel_height: 0,
    }
}

/// Moves PTY output into the event queue until EOF. `_drained` is dropped
/// when the loop returns, which tells the waiter the PTY is drained.
fn read_loop(
    mut reader: Box<dyn Read + Send>,
    events: &mpsc::Sender<TerminalEvent>,
    _drained: std_mpsc::Sender<()>,
    readiness: &PtyReadiness,
) {
    let mut buffer = vec![0u8; READ_BUFFER_BYTES];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => return,
            Ok(n) => {
                if events
                    .blocking_send(TerminalEvent::Output(buffer[..n].to_vec()))
                    .is_err()
                {
                    // The session is gone; its terminator has ended the shell.
                    return;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock && readiness.wait(false).is_ok() => {}
            // Linux reports EIO on the master once the slave side closes.
            Err(e) => {
                debug!(error = %e, "pty read ended");
                return;
            }
        }
    }
}

fn write_loop(
    master: &Mutex<Box<dyn MasterPty + Send>>,
    mut writer: Box<dyn Write + Send>,
    mut input: mpsc::Receiver<TerminalInput>,
    readiness: &PtyReadiness,
) {
    while let Some(message) = input.blocking_recv() {
        let (message, delivery) = message.split_delivery();
        let written = match message {
            TerminalInput::Pending(..) => unreachable!("delivery unwrapped at writer"),
            TerminalInput::SecretBytes(bytes) => {
                write_input(&mut writer, &bytes, delivery.as_ref(), readiness)
            }
            TerminalInput::Data(bytes) => {
                write_input(&mut writer, &bytes, delivery.as_ref(), readiness)
            }
            // A local shell speaks the system's UTF-8.
            TerminalInput::Text(text) => {
                write_input(&mut writer, text.as_bytes(), delivery.as_ref(), readiness)
            }
            // Wiped when it drops, after the write.
            TerminalInput::Secret(secret) | TerminalInput::ControlLine(secret) => {
                write_input(&mut writer, secret.as_bytes(), delivery.as_ref(), readiness)
            }
            TerminalInput::Resize(size) => {
                if delivery.as_ref().is_some_and(InputDelivery::is_conditional) {
                    continue;
                }
                let resized = master
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .resize(pty_size(size));
                if let Err(e) = resized {
                    warn!(error = %e, "pty resize failed");
                }
                continue;
            }
        };
        if let Err(e) = written {
            // The agent that sent it hears that the terminal did not take it.
            if let Some(delivery) = &delivery {
                delivery.failed();
            }
            debug!(error = %e, "pty write failed; shell has exited");
            return;
        }
    }
}

/// Configure the input transport before the writer is taken. Unix shares
/// the open file description with the reader. ConPTY changes only the
/// input pipe's write end. Ordinary writes wait outside the gate.
#[derive(Clone, Default)]
struct PtyReadiness {
    #[cfg(unix)]
    descriptor: Option<Arc<std::os::fd::OwnedFd>>,
    #[cfg(windows)]
    immediate: bool,
}

impl PtyReadiness {
    #[cfg(unix)]
    fn new(master: &dyn MasterPty) -> Self {
        use nix::fcntl::{FcntlArg, OFlag, fcntl};
        use std::os::fd::AsRawFd as _;
        let descriptor = master.as_fd().and_then(|borrowed| {
            let file = borrowed.try_clone_to_owned().ok()?;
            let fd = file.as_raw_fd();
            let flags = OFlag::from_bits_retain(fcntl(fd, FcntlArg::F_GETFL).ok()?);
            fcntl(fd, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK)).ok()?;
            Some(Arc::new(file))
        });
        Self { descriptor }
    }

    #[cfg(windows)]
    fn new(master: &dyn MasterPty) -> Self {
        Self {
            immediate: master.set_input_nonblocking().is_ok(),
        }
    }

    #[cfg(not(any(unix, windows)))]
    fn new(_: &dyn MasterPty) -> Self {
        Self {}
    }

    fn nonblocking(&self) -> bool {
        #[cfg(unix)]
        {
            self.descriptor.is_some()
        }
        #[cfg(windows)]
        {
            self.immediate
        }
        #[cfg(not(any(unix, windows)))]
        {
            false
        }
    }

    #[cfg(unix)]
    fn wait(&self, writing: bool) -> io::Result<()> {
        use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
        use std::os::fd::AsFd as _;
        let file = self.descriptor.as_ref().ok_or(io::ErrorKind::WouldBlock)?;
        let mut fds = [PollFd::new(
            file.as_fd(),
            if writing {
                PollFlags::POLLOUT
            } else {
                PollFlags::POLLIN
            },
        )];
        loop {
            match poll(&mut fds, PollTimeout::NONE) {
                Err(nix::errno::Errno::EINTR) => {}
                result => return result.map(|_| ()).map_err(io::Error::from),
            }
        }
    }

    #[cfg(windows)]
    fn wait(&self, writing: bool) -> io::Result<()> {
        if writing && self.immediate {
            // A synchronous PIPE_NOWAIT write returns zero when its buffer is full.
            // Only a manual write or an already admitted tail may wait for room.
            thread::sleep(Duration::from_millis(4));
            return Ok(());
        }
        Err(io::ErrorKind::WouldBlock.into())
    }

    #[cfg(not(any(unix, windows)))]
    fn wait(&self, _writing: bool) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

fn write_input(
    writer: &mut dyn Write,
    mut bytes: &[u8],
    delivery: Option<&InputDelivery>,
    readiness: &PtyReadiness,
) -> io::Result<()> {
    if let Some(guard) = delivery.filter(|d| d.is_conditional()) {
        if !readiness.nonblocking() {
            guard.skip_busy();
            return Ok(());
        }
        // Only the first syscall occurs under the prompt/target fence.
        // EAGAIN sends nothing and never registers a write for later.
        match guard.poll_start(
            || match writer.write(bytes) {
                #[cfg(windows)]
                Ok(0) if !bytes.is_empty() => Poll::Pending,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) =>
                {
                    Poll::Pending
                }
                sent => Poll::Ready(sent),
            },
            |result| matches!(result, Ok(n) if *n > 0),
        ) {
            Poll::Ready(Some(Ok(n))) => bytes = &bytes[n..],
            Poll::Ready(Some(Err(e))) => return Err(e),
            Poll::Ready(None) => return Ok(()),
            // A pending first handoff is refused above. Pending here means
            // an earlier chunk already started this delivery.
            Poll::Pending => {}
        }
    }
    while !bytes.is_empty() {
        match writer.write(bytes) {
            #[cfg(windows)]
            Ok(0) if readiness.nonblocking() => readiness.wait(true)?,
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => bytes = &bytes[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => readiness.wait(true)?,
            Err(e) => return Err(e),
        }
    }
    writer.flush()
}

#[cfg(test)]
mod tests;
