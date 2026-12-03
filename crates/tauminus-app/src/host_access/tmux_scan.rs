// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::HashSet;
use std::time::Duration;

use tauminus_domain::{HostRef, RuntimeId, RuntimeInstance, SessionKey, TmuxSession};

use crate::host_links::{TmuxSessionIdentity, TmuxSessionScan};

use super::{
    Arc, ExecError, ExecOutput, ExecRequest, HostId, OpenClass, OsFamily, SshConnection, SshHosts,
    family_of_login_dir, open_sftp, remote_command, run_command,
};

const SCAN_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_OUTPUT: usize = 8 * 1024 * 1024;
const MAX_SESSIONS: usize = 20_000;
const IDENTITY_FORMAT: &str = "#{pid} #{start_time} #{session_id} #{session_created}";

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
        let slots = self.slots(host, connection);
        let sftp = open_sftp(&slots, OpenClass::Regular, connection)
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
        let command = default_tmux_command(["list-sessions", "-F", IDENTITY_FORMAT]);
        let output = run_command(
            &slots,
            OpenClass::Regular,
            connection,
            &command,
            MAX_OUTPUT,
            SCAN_TIMEOUT,
        )
        .await?;
        parse(host, &output)
    }

    /// Gives an explicit selection of the configured name a current key on
    /// the same private lease that will attach. The name itself is no witness.
    pub(crate) async fn verify_named_tmux(
        &self,
        host: &HostId,
        connection: &Arc<dyn SshConnection>,
        name: &TmuxSession,
    ) -> Result<TmuxSessionIdentity, ExecError> {
        let slots = self.slots(host, connection);
        let name = name.as_str().replace('.', "_");
        let filter = format!("#{{==:#{{session_name}},{name}}}");
        let command = default_tmux_command(["list-sessions", "-f", &filter, "-F", IDENTITY_FORMAT]);
        let output = tokio::time::timeout(
            SCAN_TIMEOUT,
            run_command(
                &slots,
                OpenClass::Regular,
                connection,
                &command,
                4096,
                SCAN_TIMEOUT,
            ),
        )
        .await
        .unwrap_or(Err(ExecError::TimedOut))?;
        match parse(host, &output)? {
            TmuxSessionScan::Sessions(mut sessions) if sessions.len() == 1 => {
                Ok(sessions.swap_remove(0))
            }
            TmuxSessionScan::NotInstalled => Err(ExecError::Spawn(
                "Tmux is not installed or is unavailable on PATH.".into(),
            )),
            _ => Err(ExecError::Spawn(
                "No existing tmux session has the configured name.".into(),
            )),
        }
    }
}

fn default_tmux_command<'a>(args: impl IntoIterator<Item = &'a str>) -> String {
    let mut request = ExecRequest::new(
        [
            "sh",
            "-c",
            // -L creates the default socket directory even for a listing.
            r#"uid=$(id -u) || exit 125; exec tmux -S "${TMUX_TMPDIR:-/tmp}/tmux-$uid/default" "$@" 2>&1"#,
            "sh",
        ]
        .into_iter()
        .chain(args)
        .map(str::to_owned)
        .collect(),
    );
    request.env = vec![("LC_ALL".into(), "C".into())];
    request.env_remove = [
        "TMUX",
        "TMUX_PANE",
        "HC_SESSION",
        "HC_SOCKET",
        "HC_TERMINAL_ID",
    ]
    .map(str::to_owned)
    .to_vec();
    remote_command(&request)
}

pub(crate) fn verified_tmux_attach(identity: &TmuxSessionIdentity) -> Option<String> {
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
    // Check and attach in one server queue, including if a restarted server
    // reused the old ID between the listing and this channel's open.
    let server = format!("#{{&&:#{{==:#{{pid}},{pid}}},#{{==:#{{start_time}},{start}}}}}");
    let session =
        format!("#{{&&:#{{==:#{{session_id}},{id}}},#{{==:#{{session_created}},{created}}}}}");
    let guard = format!("#{{&&:{server},{session}}}");
    Some(default_tmux_command([
        "-u",
        "-C",
        "if-shell",
        "-F",
        "-t",
        &format!("{id}:"),
        &guard,
        &format!("attach-session -t '{id}'"),
        "display-message -p MISMATCH",
    ]))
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
    value.strip_prefix('$').is_some_and(|id| {
        !id.is_empty()
            && (id == "0" || !id.starts_with('0'))
            && id.bytes().all(|digit| digit.is_ascii_digit())
    })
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
            code,
            stdout: text.as_bytes().to_vec(),
            truncated: false,
        }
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
