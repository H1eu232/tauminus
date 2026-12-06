// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! These tests start real processes on a real PTY.

use std::time::Duration;

use super::*;

const TIMEOUT: Duration = Duration::from_secs(10);

fn shell(program: &str, args: &[&str]) -> LocalShell {
    LocalShell {
        program: Some(program.into()),
        args: args.iter().map(ToString::to_string).collect(),
        cwd: None,
        env: Vec::new(),
    }
}

/// Reads events until the transport reports an exit.
#[cfg(unix)]
async fn collect_until_exit(events: &mut mpsc::Receiver<TerminalEvent>) -> (Vec<u8>, Option<u32>) {
    let mut output = Vec::new();
    let result = tokio::time::timeout(TIMEOUT, async {
        loop {
            match events.recv().await {
                Some(TerminalEvent::Output(chunk)) => output.extend(chunk),
                Some(TerminalEvent::Exited { code }) => return code,
                Some(TerminalEvent::Closed) => return None,
                Some(TerminalEvent::Lost) => panic!("a local shell has no connection to lose"),
                Some(TerminalEvent::Drawn) => panic!("a local shell marks no first screen"),
                None => panic!("event channel closed before exit"),
            }
        }
    })
    .await;
    let code = result.expect("process exits before timeout");
    (output, code)
}

/// Reads events until `needle` appears in the output.
#[cfg(unix)]
async fn read_until(events: &mut mpsc::Receiver<TerminalEvent>, needle: &str) -> String {
    let mut output = Vec::new();
    tokio::time::timeout(TIMEOUT, async {
        while !String::from_utf8_lossy(&output).contains(needle) {
            match events.recv().await {
                Some(TerminalEvent::Output(chunk)) => output.extend(chunk),
                other => panic!("expected {needle:?}, got {other:?} after {output:?}"),
            }
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "timed out waiting for {needle:?}; got {:?}",
            String::from_utf8_lossy(&output)
        )
    });
    String::from_utf8_lossy(&output).into_owned()
}

#[test]
fn a_directory_removed_after_selection_refuses_the_native_launch() {
    let selected = std::env::temp_dir().join(format!("tauminus-pty-gone-{}", std::process::id()));
    std::fs::create_dir(&selected).unwrap();
    let spec = LocalShell {
        cwd: Some(selected.clone()),
        ..LocalShell::default()
    };
    std::fs::remove_dir(&selected).unwrap();
    let result = NativePtyLauncher.launch(&spec, TerminalSize::default());
    assert!(
        matches!(result, Err(LaunchError::FolderUnavailable { ref path, .. }) if path == &selected),
        "expected the missing folder, got {result:?}"
    );
}

#[test]
fn missing_program_fails_to_launch() {
    let result = NativePtyLauncher.launch(
        &shell("/nonexistent/tauminus-no-such-shell", &[]),
        TerminalSize::default(),
    );
    assert!(
        matches!(result, Err(LaunchError::Spawn { .. })),
        "{result:?}"
    );
}

#[test]
fn appimage_launcher_variables_do_not_reach_the_shell() {
    let mut command = CommandBuilder::new("sh");
    command.env("APPIMAGE", "/tmp/Tauminus.AppImage");
    command.env("LD_LIBRARY_PATH", "/tmp/.mount/usr/lib");
    command.env("HOME_MARKER", "kept");
    remove_launcher_environment(&mut command);
    assert_eq!(command.get_env("APPIMAGE"), None);
    assert_eq!(command.get_env("LD_LIBRARY_PATH"), None);
    assert!(command.get_env("HOME_MARKER").is_some());
}

#[test]
fn user_library_path_is_kept_outside_appimage() {
    let mut command = CommandBuilder::new("sh");
    command.env_remove("APPIMAGE");
    command.env("LD_LIBRARY_PATH", "/opt/lib");
    remove_launcher_environment(&mut command);
    assert!(command.get_env("LD_LIBRARY_PATH").is_some());
}

#[cfg(unix)]
mod unix {
    use super::*;

    #[tokio::test]
    async fn reports_output_and_exit_code() {
        let mut handle = NativePtyLauncher
            .launch(
                &shell("/bin/sh", &["-c", "printf hello; exit 7"]),
                TerminalSize::default(),
            )
            .unwrap();
        let (output, code) = collect_until_exit(&mut handle.events).await;
        assert_eq!(String::from_utf8_lossy(&output), "hello");
        assert_eq!(code, Some(7));
    }

    #[tokio::test]
    async fn input_reaches_the_shell() {
        let mut handle = NativePtyLauncher
            .launch(
                &shell("/bin/sh", &["-c", "read line; echo got:$line"]),
                TerminalSize::default(),
            )
            .unwrap();
        handle
            .input
            .send(TerminalInput::Data(b"ping\n".to_vec()))
            .await
            .unwrap();
        read_until(&mut handle.events, "got:ping").await;
    }

    #[tokio::test]
    async fn initial_size_and_resize_are_visible_to_the_shell() {
        let size = TerminalSize::new(100, 30).unwrap();
        let mut handle = NativePtyLauncher
            .launch(
                &shell("/bin/sh", &["-c", "stty size; read x; stty size"]),
                size,
            )
            .unwrap();
        read_until(&mut handle.events, "30 100").await;

        let resized = TerminalSize::new(132, 40).unwrap();
        handle
            .input
            .send(TerminalInput::Resize(resized))
            .await
            .unwrap();
        handle
            .input
            .send(TerminalInput::Data(b"\n".to_vec()))
            .await
            .unwrap();
        read_until(&mut handle.events, "40 132").await;
    }

    #[tokio::test]
    async fn terminate_kills_a_running_shell() {
        let mut handle = NativePtyLauncher
            .launch(
                &shell("/bin/sh", &["-c", "echo ready; sleep 60"]),
                TerminalSize::default(),
            )
            .unwrap();
        read_until(&mut handle.events, "ready").await;
        handle.terminator.terminate();
        let (_, code) = collect_until_exit(&mut handle.events).await;
        assert_ne!(code, Some(0), "killed shell does not report success");
    }

    #[tokio::test]
    async fn dropping_the_terminator_kills_the_shell() {
        let TerminalStream {
            input,
            mut events,
            terminator,
        } = NativePtyLauncher
            .launch(
                &shell("/bin/sh", &["-c", "echo ready; sleep 60"]),
                TerminalSize::default(),
            )
            .unwrap();
        read_until(&mut events, "ready").await;
        drop(terminator);
        collect_until_exit(&mut events).await;
        drop(input);
    }

    #[tokio::test]
    async fn terminate_works_while_the_writer_is_blocked() {
        // `sleep` never reads stdin, so 4 MiB of input fills the PTY buffer and
        // blocks the writer thread. Termination must not wait behind it.
        let mut handle = NativePtyLauncher
            .launch(
                &shell("/bin/sh", &["-c", "echo ready; sleep 60"]),
                TerminalSize::default(),
            )
            .unwrap();
        read_until(&mut handle.events, "ready").await;
        for _ in 0..64 {
            if handle
                .input
                .try_send(TerminalInput::Data(vec![b'a'; 64 * 1024]))
                .is_err()
            {
                break;
            }
        }
        handle.terminator.terminate();
        collect_until_exit(&mut handle.events).await;
    }

    #[tokio::test]
    async fn kill_ends_a_shell_that_ignores_hangup() {
        let mut handle = NativePtyLauncher
            .launch(
                &shell(
                    "/bin/sh",
                    &["-c", "trap '' HUP; echo ready; while :; do sleep 1; done"],
                ),
                TerminalSize::default(),
            )
            .unwrap();
        read_until(&mut handle.events, "ready").await;
        handle.terminator.terminate();
        let hung_up = tokio::time::timeout(
            Duration::from_millis(500),
            collect_until_exit(&mut handle.events),
        )
        .await;
        assert!(
            hung_up.is_err(),
            "SIGHUP is ignored, so the shell keeps running"
        );

        handle.terminator.kill();
        let (_, code) = collect_until_exit(&mut handle.events).await;
        assert_eq!(code, None, "killed by a signal");
    }

    #[tokio::test]
    async fn session_ends_when_the_shell_exits_even_if_a_job_holds_the_pty() {
        // The background job keeps the PTY open for 30 s after the shell exits.
        let mut handle = NativePtyLauncher
            .launch(
                &shell(
                    "/bin/sh",
                    &["-c", "nohup sleep 30 >/dev/null 2>&1 & echo bye; exit 4"],
                ),
                TerminalSize::default(),
            )
            .unwrap();
        let started = std::time::Instant::now();
        let (output, code) = collect_until_exit(&mut handle.events).await;
        assert_eq!(code, Some(4));
        assert!(String::from_utf8_lossy(&output).contains("bye"));
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "exit is not held back by EOF"
        );
        handle.terminator.kill();
    }

    #[tokio::test]
    async fn terminator_does_nothing_after_the_shell_is_reaped() {
        let mut handle = NativePtyLauncher
            .launch(
                &shell("/bin/sh", &["-c", "exit 0"]),
                TerminalSize::default(),
            )
            .unwrap();
        collect_until_exit(&mut handle.events).await;
        // The pid is released now; these must not signal anything.
        handle.terminator.terminate();
        handle.terminator.kill();
    }

    #[tokio::test]
    async fn sets_term_for_full_color_programs() {
        let mut handle = NativePtyLauncher
            .launch(
                &shell(
                    "/bin/sh",
                    &["-c", "printf '%s %s' \"$TERM\" \"$COLORTERM\""],
                ),
                TerminalSize::default(),
            )
            .unwrap();
        let (output, _) = collect_until_exit(&mut handle.events).await;
        assert_eq!(String::from_utf8_lossy(&output), "xterm-256color truecolor");
    }

    #[tokio::test]
    async fn runs_in_requested_working_directory() {
        let dir = std::env::temp_dir().canonicalize().unwrap();
        let mut spec = shell("/bin/sh", &["-c", "pwd -P"]);
        spec.cwd = Some(dir.clone());
        let mut handle = NativePtyLauncher
            .launch(&spec, TerminalSize::default())
            .unwrap();
        let (output, _) = collect_until_exit(&mut handle.events).await;
        assert_eq!(
            String::from_utf8_lossy(&output).trim(),
            dir.to_string_lossy()
        );
    }

    #[tokio::test]
    async fn large_output_arrives_complete() {
        // 4 MiB through a 1 MiB queue: the reader must block and resume.
        let mut handle = NativePtyLauncher
            .launch(
                &shell("/bin/sh", &["-c", "head -c 4194304 /dev/zero | tr '\\0' x"]),
                TerminalSize::default(),
            )
            .unwrap();
        let (output, code) = collect_until_exit(&mut handle.events).await;
        assert_eq!(code, Some(0));
        assert_eq!(output.len(), 4 * 1024 * 1024);
        assert!(output.iter().all(|&b| b == b'x'));
    }
}

#[cfg(windows)]
mod windows {
    use super::*;

    #[test]
    fn cmd_refuses_a_unc_working_directory_for_explicit_and_default_shells() {
        for folder in [r"\\server\share\project", r"\\?\UNC\server\share\project"] {
            let mut explicit = CommandBuilder::new(r"C:\Windows\System32\CMD.EXE");
            explicit.cwd(folder);
            assert!(matches!(
                check_cmd_working_directory(&explicit),
                Err(LaunchError::FolderUnavailable { .. })
            ));
            let mut default = CommandBuilder::new_default_prog();
            default.cwd(folder);
            default.env("ComSpec", "cmd.exe");
            assert!(matches!(
                check_cmd_working_directory(&default),
                Err(LaunchError::FolderUnavailable { .. })
            ));
            default.env("ComSpec", "pwsh.exe");
            assert!(check_cmd_working_directory(&default).is_ok());
            explicit.cwd(r"C:\local");
            assert!(check_cmd_working_directory(&explicit).is_ok());
        }
    }

    /// `ConPTY` asks for the cursor position (`ESC[6n`) at startup and holds the
    /// client until the terminal answers. xterm.js answers in the app; here the
    /// test plays the terminal.
    async fn collect_answering_cursor_queries(
        handle: &mut TerminalStream,
    ) -> (Vec<u8>, Option<u32>) {
        let mut output = Vec::new();
        let code = tokio::time::timeout(TIMEOUT, async {
            loop {
                match handle.events.recv().await {
                    Some(TerminalEvent::Output(chunk)) => {
                        if chunk.windows(4).any(|w| w == b"\x1b[6n") {
                            handle
                                .input
                                .send(TerminalInput::Data(b"\x1b[1;1R".to_vec()))
                                .await
                                .expect("pty accepts input");
                        }
                        output.extend(chunk);
                    }
                    Some(TerminalEvent::Exited { code }) => return code,
                    Some(TerminalEvent::Closed) => return None,
                    Some(TerminalEvent::Lost) => panic!("a local shell has no connection to lose"),
                    Some(TerminalEvent::Drawn) => panic!("a local shell marks no first screen"),
                    None => panic!("event channel closed before exit"),
                }
            }
        })
        .await
        .expect("process exits before timeout");
        (output, code)
    }

    #[tokio::test]
    async fn reports_output_and_exit_code() {
        let mut handle = NativePtyLauncher
            .launch(
                &shell("cmd.exe", &["/C", "echo hello && exit 7"]),
                TerminalSize::default(),
            )
            .unwrap();
        let (output, code) = collect_answering_cursor_queries(&mut handle).await;
        assert!(String::from_utf8_lossy(&output).contains("hello"));
        assert_eq!(code, Some(7));
    }

    #[tokio::test]
    async fn runs_in_requested_working_directory() {
        let directory = std::env::temp_dir().join(format!("tauminus cwd {}", std::process::id()));
        std::fs::create_dir(&directory).unwrap();
        let mut spec = shell("cmd.exe", &["/D", "/C", "cd"]);
        spec.cwd = Some(directory.clone());
        let mut handle = NativePtyLauncher
            .launch(&spec, TerminalSize::default())
            .unwrap();
        let (output, code) = collect_answering_cursor_queries(&mut handle).await;
        std::fs::remove_dir(&directory).unwrap();
        assert_eq!(code, Some(0));
        assert!(String::from_utf8_lossy(&output).contains(directory.to_str().unwrap()));
    }

    /// An interactive cmd.exe prints its prompt only once the cursor query is
    /// answered; the app's input path must not drop that answer.
    #[tokio::test]
    async fn an_interactive_shell_prompts_after_the_cursor_query_is_answered() {
        let mut handle = NativePtyLauncher
            .launch(&shell("cmd.exe", &[]), TerminalSize::default())
            .unwrap();
        let mut output = Vec::new();
        let prompted = tokio::time::timeout(TIMEOUT, async {
            while let Some(TerminalEvent::Output(chunk)) = handle.events.recv().await {
                if chunk.windows(4).any(|w| w == b"\x1b[6n") {
                    handle
                        .input
                        .send(TerminalInput::Data(b"\x1b[1;1R".to_vec()))
                        .await
                        .expect("pty accepts input");
                }
                output.extend(chunk);
                if output.contains(&b'>') {
                    return true;
                }
            }
            false
        })
        .await;
        assert_eq!(prompted, Ok(true), "{}", String::from_utf8_lossy(&output));
        handle.terminator.terminate();
    }

    #[tokio::test]
    async fn terminate_ends_a_running_shell() {
        let mut handle = NativePtyLauncher
            .launch(
                &shell("cmd.exe", &["/C", "ping -n 60 127.0.0.1 >NUL"]),
                TerminalSize::default(),
            )
            .unwrap();
        handle.terminator.terminate();
        collect_answering_cursor_queries(&mut handle).await;
    }
}
