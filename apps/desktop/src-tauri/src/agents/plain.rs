// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::fmt::Write as _;
use std::sync::Arc;

use serde::Serialize;
use specta::Type;
use tauminus_agents::{LaunchPlan, LaunchRequest, Launcher};
use tauminus_app::agents::{AgentError, StartRequest};
use tauminus_app::{LocalShells, PlainStaging, SessionManager};
use tauminus_domain::{HostRef, LocalShell, OsFamily, SessionKind, SessionMeta, TerminalSize};
use tauri::State;
use tauri::ipc::Channel;

use super::{
    AgentKeyView, AgentStartView, AgentsState, HostGuards, PreflightInventory, guarded_start,
};
use crate::ipc::{
    ChannelSink, CommandError, ErrorCode, GridSize, OutputChunk, SessionExit, SessionHandle,
};

mod windows;

#[derive(Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PlainAgentOpened {
    session: SessionHandle,
    key: AgentKeyView,
}

/// What starts the agent: a local process with the pipe its script takes a
/// stop on, if any, or the exec request of a saved host with the launch data
/// it reads, when that goes first.
enum Start {
    Local(LocalShell, Option<String>),
    Remote(String, Option<PlainStaging>),
}

fn launch_error(error: impl std::fmt::Display) -> CommandError {
    CommandError::new(ErrorCode::LaunchFailed, error.to_string())
}

fn posix_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// The exec request of a POSIX host, which carries the whole launch.
fn posix_command(plan: &LaunchPlan, folder: Option<&str>) -> String {
    let mut script = String::new();
    if let Some(folder) = folder {
        writeln!(script, "cd -- {} || exit 1", posix_literal(folder)).expect("String");
    }
    script.push_str("exec env --");
    for (name, value) in &plan.env {
        write!(script, " {}", posix_literal(&format!("{name}={value}"))).expect("String");
    }
    for arg in &plan.argv {
        write!(script, " {}", posix_literal(arg)).expect("String");
    }
    let mut bytes = String::new();
    for byte in script.bytes() {
        write!(bytes, "\\0{byte:03o}").expect("String");
    }
    format!("sh -c 'eval \"$(printf %b \"$1\")\"' sh '{bytes}'")
}

/// What starts `plan` on `host`, with every size limit checked. O(n) in the
/// plan.
fn start_of(
    plan: LaunchPlan,
    host: &HostRef,
    family: OsFamily,
    folder: Option<&str>,
) -> Result<Start, CommandError> {
    let HostRef::Local = host else {
        return Ok(if family == OsFamily::Windows {
            let (command, staging) =
                windows::remote_launch(&plan, folder, &windows::launch_pipe())?;
            Start::Remote(command, Some(staging))
        } else {
            Start::Remote(posix_command(&plan, folder), None)
        });
    };
    let mut env: Vec<_> = plan
        .env
        .iter()
        .map(|(name, value)| ((*name).to_owned(), value.clone()))
        .collect();
    env.push(("SSH_AUTH_SOCK".into(), String::new()));
    env.push(("SSH_AGENT_PID".into(), String::new()));
    let mut stop = None;
    let mut argv = if family == OsFamily::Windows {
        // The words travel in the environment, so the command line holds
        // only the fixed script whatever their size.
        env.extend(windows::local_env(&plan, folder)?);
        let (pipe, variable) = windows::local_stop();
        env.push(variable);
        stop = Some(pipe);
        vec![
            "powershell.exe".into(),
            "-NoLogo".into(),
            "-NoProfile".into(),
            "-EncodedCommand".into(),
            windows::local_command(),
        ]
        .into_iter()
    } else {
        plan.argv.into_iter()
    };
    Ok(Start::Local(
        LocalShell {
            program: argv.next(),
            args: argv.collect(),
            cwd: folder.map(Into::into),
            env,
        },
        stop,
    ))
}

/// Opens a foreground agent on its own PTY. Its process belongs to this
/// stream; no detached terminal or persistent runtime identity is created.
#[tauri::command]
#[specta::specta]
#[expect(
    clippy::too_many_arguments,
    reason = "Tauri injects separate services and terminal channels"
)]
pub(crate) async fn agent_open_plain(
    agents: State<'_, AgentsState>,
    sessions: State<'_, Arc<SessionManager>>,
    shells: State<'_, LocalShells>,
    preflight: State<'_, crate::preflight::PreflightState>,
    hosts: State<'_, crate::hosts::Hosts>,
    links: State<'_, Arc<crate::host_links::SavedLinks>>,
    request: AgentStartView,
    size: GridSize,
    on_output: Channel<OutputChunk>,
    on_exit: Channel<SessionExit>,
) -> Result<PlainAgentOpened, CommandError> {
    let request: StartRequest = request.try_into()?;
    let size = TerminalSize::try_from(size)?;
    let host = request.host.clone();
    if let HostRef::Saved(id) = &host
        && hosts.book()?.guarded(id).await.unwrap_or(true)
    {
        return Err(AgentError::Runtime(guarded_start()).into());
    }
    let link = super::launch_link(&hosts, &links, &host).await?;
    let (preflight_book, folders) = preflight
        .0
        .as_ref()
        .ok_or_else(|| launch_error("host inventory is unavailable"))?;
    let family = folders.family_live(&host).await.map_err(launch_error)?;
    if let Some(folder) = &request.folder {
        tauminus_domain::HostPath::parse(family, folder).map_err(launch_error)?;
    }
    let (token, key, agent_slot) = agents.sessions.reserve_plain(&host)?;
    let plan = Launcher::new(Arc::new(PreflightInventory(Arc::clone(preflight_book))))
        .plan(
            &host,
            match &host {
                HostRef::Saved(id) => id.as_str(),
                HostRef::Local => "This computer",
            },
            &LaunchRequest {
                cli: request.cli,
                args: request.args.clone(),
                agent: token.clone(),
                session: None,
                hook: None,
                family,
                executable: request.executable.clone(),
                conversation: None,
            },
        )
        .await
        .map_err(launch_error)?;
    // Every size limit is checked before a session slot is taken.
    let launch = start_of(plan, &host, family, request.folder.as_deref())?;
    let session_slot = sessions.reserve()?;
    if link
        .as_ref()
        .is_some_and(tauminus_app::ports::AgentLink::retired)
    {
        return Err(launch_error("the saved host link was removed"));
    }
    let (stream, mut meta) = match launch {
        Start::Local(process, stop) => {
            let local = shells.inner().clone();
            let mut stream =
                tauri::async_runtime::spawn_blocking(move || local.launch_agent(&process, size))
                    .await
                    .map_err(launch_error)??;
            if let Some(pipe) = stop {
                stream.terminator = Box::new(windows::StopFirst::new(pipe, stream.terminator));
            }
            (stream, SessionMeta::local())
        }
        Start::Remote(command, staging) => {
            let access = preflight
                .1
                .as_ref()
                .ok_or_else(|| launch_error("saved host access is unavailable"))?;
            let stream = access
                .open_plain_agent(&host, link.as_ref(), size, &command, staging.as_ref())
                .await
                .map_err(AgentError::Runtime)?;
            (stream, SessionMeta::of(SessionKind::Ssh))
        }
    };
    meta.agent = true;
    let (sink, handle) = agents.sessions.sink(ChannelSink {
        output: on_output,
        exit: on_exit,
    });
    let session = sessions.attach(session_slot, stream, sink, meta);
    handle.set(session).expect("new stream handle");
    if let Err(error) = agents.sessions.record_plain(request, key.clone(), token) {
        let _ = sessions.close(session);
        return Err(error.into());
    }
    if let Err(error) = agents.sessions.stream_started_replaying(
        agent_slot,
        session,
        &handle,
        &*agents.screens,
        size,
        None,
    ) {
        let _ = sessions.close(session);
        let _ = agents.sessions.remove(&key);
        return Err(error.into());
    }
    Ok(PlainAgentOpened {
        session: SessionHandle::try_from(session)?,
        key: (&key).into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tauminus_domain::agent_launch::AgentCli;
    use tauminus_domain::agent_status::Source;

    #[cfg(unix)]
    #[tokio::test]
    async fn plain_remote_argv_and_folder_survive_shell_metacharacters() {
        let arg = "two words ' \" $(echo wrong) ; $x";
        let plan = LaunchPlan {
            cli: AgentCli::Custom,
            argv: vec!["/usr/bin/printf".into(), "%s".into(), arg.into()],
            env: vec![],
            status: Source::Screen,
        };
        let result = tokio::process::Command::new("sh")
            .args(["-c", &posix_command(&plan, Some("/tmp"))])
            .output()
            .await
            .unwrap();
        assert!(result.status.success());
        assert_eq!(result.stdout, arg.as_bytes());
    }
}
