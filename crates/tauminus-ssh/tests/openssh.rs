// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The russh adapter against a real OpenSSH server. Each test starts its own
//! sshd as the current user; tests skip when sshd is not installed, except
//! in CI.

#![cfg(unix)]

#[path = "openssh/demo_m4.rs"]
mod demo_m4;
mod support;

use std::sync::Arc;
use std::time::Duration;

use support::*;
use tauminus_app::ports::{
    Answer, ConnectError, KeyReplacement, Prompt, Prompter, SshConnector, TerminalEvent,
    TerminalInput,
};
use tauminus_domain::{AuthMethod, AuthOptions, HostPath, IdentityAgent, Route, TerminalSize};
use tauminus_ssh::{AgentSource, HostKeyStore, RusshConnector};

struct Client {
    scratch: Scratch,
    connector: RusshConnector,
}

impl Client {
    /// A connector that reads no system `known_hosts` and remembers to scratch.
    fn new(known_hosts: &str) -> Self {
        let scratch = Scratch::new("client");
        std::fs::write(scratch.path("known_hosts"), known_hosts).unwrap();
        let store = HostKeyStore::new(
            vec![scratch.path("known_hosts")],
            scratch.path("tauminus_known_hosts"),
        );
        let connector = RusshConnector::new(store, Some(scratch.0.clone()), AgentSource::None);
        Self { scratch, connector }
    }

    fn with_agent(mut self, socket: std::path::PathBuf) -> Self {
        let store = HostKeyStore::new(
            vec![self.scratch.path("known_hosts")],
            self.scratch.path("tauminus_known_hosts"),
        );
        self.connector = RusshConnector::new(
            store,
            Some(self.scratch.0.clone()),
            AgentSource::Path(socket),
        );
        self
    }

    /// Writes a user key; returns its path.
    fn user_key(&self, name: &str, passphrase: &str) -> std::path::PathBuf {
        keygen(
            &self.scratch.0,
            &["-q", "-t", "ed25519", "-N", passphrase, "-f", name],
        );
        self.scratch.path(name)
    }
}

fn prompter(p: &Arc<ScriptedPrompter>) -> Arc<dyn Prompter> {
    Arc::clone(p) as Arc<dyn Prompter>
}

const SIZE: fn() -> TerminalSize = || TerminalSize::new(100, 30).unwrap();

#[tokio::test]
async fn project_shell_starts_in_its_saved_folder() {
    let Some(sshd_bin) = sshd_binary() else {
        return;
    };
    let client = Client::new("");
    let key = client.user_key("id", "");
    let sshd = Sshd::start(
        &sshd_bin,
        &[&client.scratch.path("id.pub")],
        None,
        SshdOptions::default(),
    );
    let mut target = target(sshd.endpoint(), vec![], Route::Direct, key_auth(&[key]));
    let folder = client.scratch.path(r"team's \ $ review project");
    std::fs::create_dir(&folder).unwrap();
    let folder = folder.canonicalize().unwrap();
    let folder = folder.to_str().unwrap();
    target.session.folder = Some(HostPath::parse_stored(folder).unwrap());

    let mut stream = client
        .connector
        .connect(&target, SIZE(), prompter(&ScriptedPrompter::trust()))
        .await
        .unwrap();
    let (output, code) = run_shell(&mut stream, "printf '\\n'; pwd -P; exit 0\n").await;
    assert_eq!(code, Some(0), "{output}");
    assert!(output.lines().any(|line| line == folder), "{output}");

    let missing = client.scratch.path("missing project");
    target.session.folder = Some(HostPath::parse_stored(missing.to_str().unwrap()).unwrap());
    let mut stream = client
        .connector
        .connect(&target, SIZE(), prompter(&ScriptedPrompter::new(vec![])))
        .await
        .unwrap();
    let (output, code) = collect(&mut stream).await;
    assert_eq!(code, Some(1), "{output}");
    assert!(
        output.contains("Could not open the project folder"),
        "{output}"
    );
}

#[tokio::test]
async fn key_login_asks_about_the_host_once_then_remembers_it() {
    let Some(sshd_bin) = sshd_binary() else {
        return;
    };
    let client = Client::new("");
    let key = client.user_key("id", "");
    let sshd = Sshd::start(
        &sshd_bin,
        &[&client.scratch.path("id.pub")],
        None,
        SshdOptions::default(),
    );
    let target = target(sshd.endpoint(), vec![], Route::Direct, key_auth(&[key]));

    let first = ScriptedPrompter::trust();
    let mut stream = client
        .connector
        .connect(&target, SIZE(), prompter(&first))
        .await
        .unwrap();
    let (output, code) = run_shell(&mut stream, "echo sum=$((40+2)); exit 3\n").await;
    assert!(output.contains("sum=42"), "{output}");
    assert_eq!(code, Some(3));
    assert!(
        matches!(&first.asked()[..], [Prompt::UnknownHostKey { port, .. }] if *port == sshd.port)
    );

    let second = ScriptedPrompter::new(vec![]);
    let mut stream = client
        .connector
        .connect(&target, SIZE(), prompter(&second))
        .await
        .unwrap();
    let (_, code) = run_shell(&mut stream, "exit 0\n").await;
    assert_eq!(code, Some(0));
    assert_eq!(second.asked(), Vec::<Prompt>::new(), "remembered host key");
}

#[tokio::test]
async fn changed_host_key_stops_the_connection() {
    let Some(sshd_bin) = sshd_binary() else {
        return;
    };
    let other = Scratch::new("other-host");
    keygen(&other.0, &["-q", "-t", "ed25519", "-N", "", "-f", "fake"]);
    let fake = std::fs::read_to_string(other.path("fake.pub")).unwrap();
    let probe = Client::new("");
    let key = probe.user_key("id", "");
    let sshd = Sshd::start(
        &sshd_bin,
        &[&probe.scratch.path("id.pub")],
        None,
        SshdOptions::default(),
    );
    let client = Client::new(&format!("[127.0.0.1]:{} {fake}", sshd.port));
    std::fs::copy(&key, client.scratch.path("id")).unwrap();

    let asked = ScriptedPrompter::trust();
    let target = target(
        sshd.endpoint(),
        vec![],
        Route::Direct,
        key_auth(&[client.scratch.path("id")]),
    );
    let error = client
        .connector
        .connect(&target, SIZE(), prompter(&asked))
        .await
        .err()
        .unwrap();
    assert!(
        matches!(error, ConnectError::HostKeyChanged { .. }),
        "{error:?}"
    );
    assert_eq!(asked.asked(), Vec::<Prompt>::new());
}

#[tokio::test]
async fn a_probe_replaces_a_changed_key_only_once_the_user_chose_that_key() {
    let Some(sshd_bin) = sshd_binary() else {
        return;
    };
    let other = Scratch::new("old-host-key");
    keygen(&other.0, &["-q", "-t", "ed25519", "-N", "", "-f", "old"]);
    let old = std::fs::read_to_string(other.path("old.pub")).unwrap();
    let client = Client::new("");
    let key = client.user_key("id", "");
    let sshd = Sshd::start(
        &sshd_bin,
        &[&client.scratch.path("id.pub")],
        None,
        SshdOptions::default(),
    );
    // Saved by Tauminus itself, for this host alone.
    let own = client.scratch.path("tauminus_known_hosts");
    std::fs::write(&own, format!("[127.0.0.1]:{} {old}", sshd.port)).unwrap();
    let target = target(sshd.endpoint(), vec![], Route::Direct, key_auth(&[key]));

    let silent = ScriptedPrompter::new(vec![]);
    let error = client
        .connector
        .probe(&target, prompter(&silent), Arc::default(), None)
        .await
        .unwrap_err();
    let ConnectError::HostKeyChanged {
        host,
        port,
        fingerprint,
        detail,
        ..
    } = error
    else {
        panic!("expected a changed key, got {error:?}");
    };
    assert!(detail.replaceable, "only Tauminus's own file holds it");

    let approved = KeyReplacement {
        host,
        port,
        fingerprint,
    };
    client
        .connector
        .probe(&target, prompter(&silent), Arc::default(), Some(&approved))
        .await
        .unwrap();
    assert_eq!(silent.asked(), Vec::<Prompt>::new());
    assert!(!std::fs::read_to_string(&own).unwrap().contains(old.trim()));

    let next = ScriptedPrompter::new(vec![]);
    let mut stream = client
        .connector
        .connect(&target, SIZE(), prompter(&next))
        .await
        .unwrap();
    let (_, code) = run_shell(&mut stream, "exit 0\n").await;
    assert_eq!(code, Some(0));
    assert_eq!(
        next.asked(),
        Vec::<Prompt>::new(),
        "the new key is the saved one"
    );
}

#[tokio::test]
async fn host_certificate_from_a_known_authority_needs_no_prompt() {
    let Some(sshd_bin) = sshd_binary() else {
        return;
    };
    let ca = Scratch::new("host-ca");
    keygen(&ca.0, &["-q", "-t", "ed25519", "-N", "", "-f", "ca"]);
    let ca_pub = std::fs::read_to_string(ca.path("ca.pub")).unwrap();
    let client = Client::new(&format!("@cert-authority [127.0.0.1]:* {ca_pub}"));
    let key = client.user_key("id", "");
    let sshd = Sshd::start(
        &sshd_bin,
        &[&client.scratch.path("id.pub")],
        None,
        SshdOptions {
            host_ca: Some(ca.path("ca")),
            ..SshdOptions::default()
        },
    );
    let silent = ScriptedPrompter::new(vec![]);
    let target = target(sshd.endpoint(), vec![], Route::Direct, key_auth(&[key]));
    let mut stream = client
        .connector
        .connect(&target, SIZE(), prompter(&silent))
        .await
        .unwrap();
    let (_, code) = run_shell(&mut stream, "exit 0\n").await;
    assert_eq!(code, Some(0));
    assert_eq!(silent.asked(), Vec::<Prompt>::new());
}

#[tokio::test]
async fn user_certificate_logs_in_without_an_authorized_key() {
    let Some(sshd_bin) = sshd_binary() else {
        return;
    };
    let client = Client::new("");
    let key = client.user_key("id", "");
    keygen(
        &client.scratch.0,
        &["-q", "-t", "ed25519", "-N", "", "-f", "user_ca"],
    );
    keygen(
        &client.scratch.0,
        &[
            "-q",
            "-s",
            "user_ca",
            "-I",
            "it-user",
            "-n",
            &current_user(),
            "id.pub",
        ],
    );
    let sshd = Sshd::start(
        &sshd_bin,
        &[],
        Some(&client.scratch.path("user_ca.pub")),
        SshdOptions::default(),
    );
    let target = target(sshd.endpoint(), vec![], Route::Direct, key_auth(&[key]));
    let mut stream = client
        .connector
        .connect(&target, SIZE(), prompter(&ScriptedPrompter::trust()))
        .await
        .unwrap();
    let (_, code) = run_shell(&mut stream, "exit 0\n").await;
    assert_eq!(code, Some(0));
}

#[tokio::test]
async fn encrypted_key_asks_for_its_passphrase() {
    let Some(sshd_bin) = sshd_binary() else {
        return;
    };
    let client = Client::new("");
    let key = client.user_key("id", "correct horse");
    let sshd = Sshd::start(
        &sshd_bin,
        &[&client.scratch.path("id.pub")],
        None,
        SshdOptions::default(),
    );
    let target = target(
        sshd.endpoint(),
        vec![],
        Route::Direct,
        key_auth(std::slice::from_ref(&key)),
    );

    let answers = ScriptedPrompter::new(vec![
        Answer::TrustHostKey { remember: true },
        Answer::Secret("wrong".to_owned().into()),
        Answer::Secret("correct horse".to_owned().into()),
    ]);
    let mut stream = client
        .connector
        .connect(&target, SIZE(), prompter(&answers))
        .await
        .unwrap();
    let (_, code) = run_shell(&mut stream, "exit 0\n").await;
    assert_eq!(code, Some(0));
    let passphrase_prompts = answers
        .asked()
        .iter()
        .filter(|p| matches!(p, Prompt::Passphrase { .. }))
        .count();
    assert_eq!(
        passphrase_prompts, 2,
        "asked again after a wrong passphrase"
    );

    let give_up = ScriptedPrompter::new(vec![Answer::Cancel]);
    let error = client
        .connector
        .connect(&target, SIZE(), prompter(&give_up))
        .await
        .err()
        .unwrap();
    assert!(
        matches!(&error, ConnectError::AuthFailed { tried, .. } if tried == &["public key"]),
        "{error:?}"
    );
}

#[tokio::test]
async fn unauthorized_key_reports_what_was_tried() {
    let Some(sshd_bin) = sshd_binary() else {
        return;
    };
    let client = Client::new("");
    let key = client.user_key("id", "");
    let sshd = Sshd::start(&sshd_bin, &[], None, SshdOptions::default());
    let options = AuthOptions {
        methods: vec![AuthMethod::PublicKey, AuthMethod::Password],
        identity_files: vec![key],
        identities_only: true,
        vault_key_only: false,
        identity_agent: None,
    };
    let target = target(sshd.endpoint(), vec![], Route::Direct, options);
    let error = client
        .connector
        .connect(&target, SIZE(), prompter(&ScriptedPrompter::trust()))
        .await
        .err()
        .unwrap();
    // The server does not accept passwords, so the user is never asked for one.
    assert!(
        matches!(&error, ConnectError::AuthFailed { tried, .. } if tried == &["public key"]),
        "{error:?}"
    );
}

#[tokio::test]
async fn agent_keys_log_in() {
    agent_key_logs_in(&["-t", "ed25519"], false).await;
}

/// The key types an agent holding hardware keys serves: Secretive's
/// Secure Enclave keys are `ecdsa-sha2-nistp256`.
#[tokio::test]
async fn agent_ecdsa_and_rsa_keys_log_in() {
    agent_key_logs_in(&["-t", "ecdsa", "-b", "256"], false).await;
    agent_key_logs_in(&["-t", "ecdsa", "-b", "384"], false).await;
    agent_key_logs_in(&["-t", "rsa", "-b", "3072"], false).await;
}

/// Secretive's setup: `IdentityFile` names the public key, the private
/// half is only in the agent, and `IdentitiesOnly` picks that one key.
#[tokio::test]
async fn an_identity_file_that_is_a_public_key_picks_the_agent_key() {
    agent_key_logs_in(&["-t", "ecdsa", "-b", "256"], true).await;
}

/// Logs in with a key of `kind` that only an agent holds. `public_only`:
/// with `IdentitiesOnly` and the key's `.pub` file as the identity file,
/// after a decoy key in the agent the server does not take.
async fn agent_key_logs_in(kind: &[&str], public_only: bool) {
    let Some(sshd_bin) = sshd_binary() else {
        return;
    };
    let client = Client::new("");
    let mut args = vec!["-q", "-N", "", "-f", "id"];
    args.extend_from_slice(kind);
    keygen(&client.scratch.0, &args);
    let key = client.scratch.path("id");
    keygen(
        &client.scratch.0,
        &["-q", "-t", "ed25519", "-N", "", "-f", "decoy"],
    );
    let socket = client.scratch.path("agent.sock");
    let mut agent = std::process::Command::new("ssh-agent")
        .args(["-D", "-a"])
        .arg(&socket)
        .stdout(std::process::Stdio::null())
        .spawn()
        .expect("ssh-agent starts");
    for _ in 0..200 {
        if socket.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // The decoy goes first: under `IdentitiesOnly` it must be passed over.
    for added in [client.scratch.path("decoy"), key.clone()] {
        let status = std::process::Command::new("ssh-add")
            .arg(&added)
            .env("SSH_AUTH_SOCK", &socket)
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success());
        std::fs::remove_file(&added).unwrap(); // only the agent has it now
    }

    let sshd = Sshd::start(
        &sshd_bin,
        &[&client.scratch.path("id.pub")],
        None,
        // One try: the decoy offered first would end the sign-in.
        SshdOptions {
            extra: if public_only {
                vec!["MaxAuthTries 1".into()]
            } else {
                vec![]
            },
            ..SshdOptions::default()
        },
    );
    let public = client.scratch.path("id.pub");
    // Secretive's agent is the host's `IdentityAgent`; the app has none.
    let (client, options) = if public_only {
        let options = AuthOptions {
            methods: vec![AuthMethod::Agent, AuthMethod::PublicKey],
            identity_files: vec![public],
            identities_only: true,
            vault_key_only: false,
            identity_agent: Some(IdentityAgent::Path(socket)),
        };
        (client, options)
    } else {
        let options = AuthOptions {
            methods: vec![AuthMethod::Agent],
            identity_files: vec![],
            identities_only: false,
            vault_key_only: false,
            identity_agent: None,
        };
        (client.with_agent(socket), options)
    };
    let target = target(sshd.endpoint(), vec![], Route::Direct, options);
    let mut stream = client
        .connector
        .connect(&target, SIZE(), prompter(&ScriptedPrompter::trust()))
        .await
        .unwrap_or_else(|e| panic!("{kind:?}: {e}"));
    let (_, code) = run_shell(&mut stream, "exit 0\n").await;
    assert_eq!(code, Some(0));
    let _ = agent.kill();
    let _ = agent.wait();
}

#[tokio::test]
async fn proxy_jump_reaches_a_host_through_a_bastion() {
    let Some(sshd_bin) = sshd_binary() else {
        return;
    };
    let client = Client::new("");
    let key = client.user_key("id", "");
    let pub_key = client.scratch.path("id.pub");
    let bastion = Sshd::start(&sshd_bin, &[&pub_key], None, SshdOptions::default());
    let inner = Sshd::start(&sshd_bin, &[&pub_key], None, SshdOptions::default());
    let answers = ScriptedPrompter::new(vec![
        Answer::TrustHostKey { remember: true },
        Answer::TrustHostKey { remember: true },
    ]);
    let target = target(
        inner.endpoint(),
        vec![bastion.endpoint()],
        Route::Direct,
        key_auth(&[key]),
    );
    let mut stream = client
        .connector
        .connect(&target, SIZE(), prompter(&answers))
        .await
        .unwrap();
    let (output, code) = run_shell(&mut stream, "echo jumped; exit 0\n").await;
    assert!(output.contains("jumped"));
    assert_eq!(code, Some(0));
    let hosts: Vec<u16> = answers
        .asked()
        .iter()
        .filter_map(|p| match p {
            Prompt::UnknownHostKey { port, .. } => Some(*port),
            _ => None,
        })
        .collect();
    assert_eq!(
        hosts,
        [bastion.port, inner.port],
        "each hop verifies its own host key"
    );
}

#[tokio::test]
async fn proxy_command_carries_the_connection() {
    let Some(sshd_bin) = sshd_binary() else {
        return;
    };
    let client = Client::new("");
    let key = client.user_key("id", "");
    let sshd = Sshd::start(
        &sshd_bin,
        &[&client.scratch.path("id.pub")],
        None,
        SshdOptions::default(),
    );
    // bash's /dev/tcp stands in for `nc %h %p`.
    let route =
        Route::ProxyCommand("exec bash -c 'exec 3<>/dev/tcp/%h/%p; cat <&3 & exec cat >&3'".into());
    let target = target(sshd.endpoint(), vec![], route, key_auth(&[key]));
    let mut stream = client
        .connector
        .connect(&target, SIZE(), prompter(&ScriptedPrompter::trust()))
        .await
        .unwrap();
    let (output, code) = run_shell(&mut stream, "echo via-proxy-command; exit 0\n").await;
    assert!(output.contains("via-proxy-command"));
    assert_eq!(code, Some(0));
}

#[tokio::test]
async fn pty_size_resize_and_large_output() {
    let Some(sshd_bin) = sshd_binary() else {
        return;
    };
    let client = Client::new("");
    let key = client.user_key("id", "");
    let sshd = Sshd::start(
        &sshd_bin,
        &[&client.scratch.path("id.pub")],
        None,
        SshdOptions::default(),
    );
    let target = target(sshd.endpoint(), vec![], Route::Direct, key_auth(&[key]));
    let mut stream = client
        .connector
        .connect(&target, SIZE(), prompter(&ScriptedPrompter::trust()))
        .await
        .unwrap();
    stream
        .input
        .send(TerminalInput::Resize(TerminalSize::new(132, 40).unwrap()))
        .await
        .unwrap();
    let (output, code) = run_shell(
        &mut stream,
        "stty size; head -c 10485760 /dev/zero | tr '\\0' x | wc -c; exit 0\n",
    )
    .await;
    assert!(
        output.contains("40 132"),
        "resize reached the remote pty: {output}"
    );
    assert!(output.contains("10485760"), "{output}");
    assert_eq!(code, Some(0));

    // 10 MiB straight to the terminal arrives complete.
    let mut stream = client
        .connector
        .connect(&target, SIZE(), prompter(&ScriptedPrompter::new(vec![])))
        .await
        .unwrap();
    let (output, _) = run_shell(
        &mut stream,
        "head -c 10485760 /dev/zero | tr '\\0' x; exit 0\n",
    )
    .await;
    assert!(output.matches('x').count() >= 10_485_760);
}

#[tokio::test]
async fn terminate_ends_a_running_session() {
    let Some(sshd_bin) = sshd_binary() else {
        return;
    };
    let client = Client::new("");
    let key = client.user_key("id", "");
    let sshd = Sshd::start(
        &sshd_bin,
        &[&client.scratch.path("id.pub")],
        None,
        SshdOptions::default(),
    );
    let target = target(sshd.endpoint(), vec![], Route::Direct, key_auth(&[key]));
    let mut stream = client
        .connector
        .connect(&target, SIZE(), prompter(&ScriptedPrompter::trust()))
        .await
        .unwrap();
    stream
        .input
        .send(TerminalInput::Data(b"sleep 60\n".to_vec()))
        .await
        .unwrap();
    stream.terminator.terminate();
    let (_, code) = collect(&mut stream).await;
    assert_eq!(code, None);
}

/// A close made on this side is not an exit report from the server: the program may still run
/// there, so the stream says it was closed and never that it exited.
#[tokio::test]
async fn a_local_close_with_no_remote_exit_reports_closed_never_exited() {
    let Some(sshd_bin) = sshd_binary() else {
        return;
    };
    let client = Client::new("");
    let key = client.user_key("id", "");
    let sshd = Sshd::start(
        &sshd_bin,
        &[&client.scratch.path("id.pub")],
        None,
        SshdOptions::default(),
    );
    let target = target(sshd.endpoint(), vec![], Route::Direct, key_auth(&[key]));
    let mut stream = client
        .connector
        .connect(&target, SIZE(), prompter(&ScriptedPrompter::trust()))
        .await
        .unwrap();
    stream
        .input
        .send(TerminalInput::Data(b"sleep 60\n".to_vec()))
        .await
        .unwrap();
    stream.terminator.terminate();
    let ended = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match stream.events.recv().await {
                Some(TerminalEvent::Output(_)) => {}
                other => return other,
            }
        }
    })
    .await
    .expect("the close ends the stream");
    assert_eq!(ended, Some(TerminalEvent::Closed));
}

/// A program that ends on its own is a remote exit with its status.
#[tokio::test]
async fn a_remote_exit_reports_its_status() {
    let Some(sshd_bin) = sshd_binary() else {
        return;
    };
    let (_client, _sshd, mut stream) = session(&sshd_bin).await;
    let (_, code) = run_shell(&mut stream, "exit 7\n").await;
    assert_eq!(code, Some(7));
}

/// A connected shell with the client's key authorized, for tests that need
/// a session and nothing special.
async fn session(
    sshd_bin: &std::path::Path,
) -> (Client, Sshd, tauminus_app::ports::TerminalStream) {
    let client = Client::new("");
    let key = client.user_key("id", "");
    let sshd = Sshd::start(
        sshd_bin,
        &[&client.scratch.path("id.pub")],
        None,
        SshdOptions::default(),
    );
    let target = target(sshd.endpoint(), vec![], Route::Direct, key_auth(&[key]));
    let stream = client
        .connector
        .connect(&target, SIZE(), prompter(&ScriptedPrompter::trust()))
        .await
        .unwrap();
    (client, sshd, stream)
}

/// Twice the 2 MiB window OpenSSH opens for a session channel.
const PASTE: usize = 4 * 1024 * 1024;

#[tokio::test]
async fn a_paste_larger_than_the_window_into_an_echoing_program_completes() {
    let Some(sshd_bin) = sshd_binary() else {
        return;
    };
    let (_client, _sshd, mut stream) = session(&sshd_bin).await;
    // `head` exits after the paste; raw mode keeps the pty from rewriting it.
    stream
        .input
        .send(TerminalInput::Data(
            format!("stty raw -echo; head -c {PASTE}; exit 0\n").into_bytes(),
        ))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    stream
        .input
        .send(TerminalInput::Data(vec![b'x'; PASTE]))
        .await
        .unwrap();
    let (output, code) = tokio::time::timeout(Duration::from_secs(30), collect(&mut stream))
        .await
        .expect("no deadlock between the paste and its echo");
    assert!(output.matches('x').count() >= PASTE, "the echo came back");
    assert_eq!(code, Some(0));
}

#[tokio::test]
async fn terminate_works_while_a_write_waits_for_the_window() {
    let Some(sshd_bin) = sshd_binary() else {
        return;
    };
    let (_client, _sshd, mut stream) = session(&sshd_bin).await;
    // Nothing reads stdin, so the paste fills the window and the write waits.
    stream
        .input
        .send(TerminalInput::Data(b"stty raw; sleep 60\n".to_vec()))
        .await
        .unwrap();
    stream
        .input
        .send(TerminalInput::Data(vec![b'x'; 8 * 1024 * 1024]))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    stream.terminator.terminate();
    let (_, code) = tokio::time::timeout(Duration::from_secs(5), collect(&mut stream))
        .await
        .expect("terminate ends the session");
    assert_eq!(code, None);
}

#[tokio::test]
async fn no_passphrase_is_asked_for_a_key_the_server_would_refuse() {
    let Some(sshd_bin) = sshd_binary() else {
        return;
    };
    let client = Client::new("");
    let refused = client.user_key("refused", "never asked");
    let accepted = client.user_key("accepted", "");
    let sshd = Sshd::start(
        &sshd_bin,
        &[&client.scratch.path("accepted.pub")],
        None,
        SshdOptions::default(),
    );
    let target = target(
        sshd.endpoint(),
        vec![],
        Route::Direct,
        key_auth(&[refused, accepted]),
    );
    let answers = ScriptedPrompter::new(vec![Answer::TrustHostKey { remember: true }]);
    let mut stream = client
        .connector
        .connect(&target, SIZE(), prompter(&answers))
        .await
        .unwrap();
    let (_, code) = run_shell(&mut stream, "exit 0\n").await;
    assert_eq!(code, Some(0));
    assert!(
        !answers
            .asked()
            .iter()
            .any(|p| matches!(p, Prompt::Passphrase { .. })),
        "{:?}",
        answers.asked()
    );
}

#[tokio::test]
async fn a_partial_success_restarts_with_what_the_server_still_wants() {
    let Some(sshd_bin) = sshd_binary() else {
        return;
    };
    let client = Client::new("");
    let first = client.user_key("first", "");
    let second = client.user_key("second", "");
    let sshd = Sshd::start(
        &sshd_bin,
        &[
            &client.scratch.path("first.pub"),
            &client.scratch.path("second.pub"),
        ],
        None,
        SshdOptions {
            // Two different keys, one after the other.
            extra: vec!["AuthenticationMethods publickey,publickey".into()],
            ..SshdOptions::default()
        },
    );
    let target = target(
        sshd.endpoint(),
        vec![],
        Route::Direct,
        key_auth(&[first, second]),
    );
    let mut stream = client
        .connector
        .connect(&target, SIZE(), prompter(&ScriptedPrompter::trust()))
        .await
        .unwrap();
    let (_, code) = run_shell(&mut stream, "exit 0\n").await;
    assert_eq!(code, Some(0));
}

/// Answers the host key prompt after `delay`.
struct SlowTrust(Duration);

impl Prompter for SlowTrust {
    fn ask(&self, _prompt: Prompt) -> tauminus_app::ports::BoxFuture<'_, Answer> {
        let delay = self.0;
        Box::pin(async move {
            tokio::time::sleep(delay).await;
            Answer::TrustHostKey { remember: true }
        })
    }
}

#[tokio::test]
async fn time_spent_reading_the_fingerprint_does_not_count_against_the_server() {
    let Some(sshd_bin) = sshd_binary() else {
        return;
    };
    let mut client = Client::new("");
    let key = client.user_key("id", "");
    client.connector = client
        .connector
        .with_connect_timeout(Duration::from_secs(1));
    let sshd = Sshd::start(
        &sshd_bin,
        &[&client.scratch.path("id.pub")],
        None,
        SshdOptions::default(),
    );
    let target = target(sshd.endpoint(), vec![], Route::Direct, key_auth(&[key]));
    let slow: Arc<dyn Prompter> = Arc::new(SlowTrust(Duration::from_secs(2)));
    let mut stream = client
        .connector
        .connect(&target, SIZE(), slow)
        .await
        .unwrap();
    let (_, code) = run_shell(&mut stream, "exit 0\n").await;
    assert_eq!(code, Some(0));
}

#[tokio::test]
async fn an_abandoned_connect_never_records_the_key_it_was_asking_about() {
    let Some(sshd_bin) = sshd_binary() else {
        return;
    };
    let client = Client::new("");
    let key = client.user_key("id", "");
    let sshd = Sshd::start(
        &sshd_bin,
        &[&client.scratch.path("id.pub")],
        None,
        SshdOptions::default(),
    );
    let target = target(sshd.endpoint(), vec![], Route::Direct, key_auth(&[key]));
    let slow: Arc<dyn Prompter> = Arc::new(SlowTrust(Duration::from_secs(1)));
    let abandoned = tokio::time::timeout(
        Duration::from_millis(300),
        client.connector.connect(&target, SIZE(), slow),
    )
    .await;
    assert!(
        abandoned.is_err(),
        "the connect was still waiting on the prompt"
    );
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(
        !client.scratch.path("tauminus_known_hosts").exists(),
        "a late answer must not trust a key for a connection nobody uses"
    );
}

/// `IdentityAgent none` turns off the app's agent for that host.
#[tokio::test]
async fn identity_agent_none_turns_the_agent_off() {
    let Some(sshd_bin) = sshd_binary() else {
        return;
    };
    let client = Client::new("");
    let key = client.user_key("id", "");
    let (mut agent, socket) = start_agent(&client.scratch.0, &key).await;
    let sshd = Sshd::start(
        &sshd_bin,
        &[&client.scratch.path("id.pub")],
        None,
        SshdOptions::default(),
    );
    let client = client.with_agent(socket);
    for (named, signs) in [(None, true), (Some(IdentityAgent::None), false)] {
        let options = AuthOptions {
            methods: vec![AuthMethod::Agent],
            identity_files: vec![],
            identities_only: false,
            vault_key_only: false,
            identity_agent: named.clone(),
        };
        let target = target(sshd.endpoint(), vec![], Route::Direct, options);
        let result = client
            .connector
            .connect(&target, SIZE(), prompter(&ScriptedPrompter::trust()))
            .await;
        assert_eq!(result.is_ok(), signs, "{named:?}");
    }
    let _ = agent.kill();
    let _ = agent.wait();
}

/// `IdentityAgent none` forwards nothing, though the app has an agent and
/// forwarding is on; a key file signs the login.
#[tokio::test]
async fn identity_agent_none_forwards_nothing() {
    let Some(sshd_bin) = sshd_binary() else {
        return;
    };
    let client = Client::new("");
    let key = client.user_key("id", "");
    let login = client.user_key("login", "");
    let (mut agent, socket) = start_agent(&client.scratch.0, &key).await;
    let sshd = Sshd::start(
        &sshd_bin,
        &[
            &client.scratch.path("id.pub"),
            &client.scratch.path("login.pub"),
        ],
        None,
        SshdOptions::default(),
    );
    let client = client.with_agent(socket);
    let options = AuthOptions {
        methods: vec![AuthMethod::Agent, AuthMethod::PublicKey],
        identity_files: vec![login],
        identities_only: true,
        vault_key_only: false,
        identity_agent: Some(IdentityAgent::None),
    };
    let mut target = target(sshd.endpoint(), vec![], Route::Direct, options);
    target.session.forward_agent = true;
    let mut stream = client
        .connector
        .connect(&target, SIZE(), prompter(&ScriptedPrompter::trust()))
        .await
        .unwrap();
    // `ssh-add -l` exits 2 with no agent to ask.
    let (output, code) = run_shell(&mut stream, "ssh-add -l; exit $?\n").await;
    assert_eq!(code, Some(2), "{output}");
    let _ = agent.kill();
    let _ = agent.wait();
}

/// A jump host signs with the host's agent too, as `ssh -J` does.
#[tokio::test]
async fn a_jump_host_signs_with_the_host_s_agent() {
    let Some(sshd_bin) = sshd_binary() else {
        return;
    };
    let client = Client::new("");
    let key = client.user_key("id", "");
    let (mut agent, socket) = start_agent(&client.scratch.0, &key).await;
    let public = client.scratch.path("id.pub");
    let bastion = Sshd::start(&sshd_bin, &[&public], None, SshdOptions::default());
    let inner = Sshd::start(&sshd_bin, &[&public], None, SshdOptions::default());
    // The app has no agent; the host names one.
    let options = AuthOptions {
        methods: vec![AuthMethod::Agent],
        identity_files: vec![],
        identities_only: false,
        vault_key_only: false,
        identity_agent: Some(IdentityAgent::Path(socket)),
    };
    let target = target(
        inner.endpoint(),
        vec![bastion.endpoint()],
        Route::Direct,
        options,
    );
    let answers = ScriptedPrompter::new(vec![
        Answer::TrustHostKey { remember: true },
        Answer::TrustHostKey { remember: true },
    ]);
    let mut stream = client
        .connector
        .connect(&target, SIZE(), prompter(&answers))
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    let (_, code) = run_shell(&mut stream, "exit 0\n").await;
    assert_eq!(code, Some(0));
    let _ = agent.kill();
    let _ = agent.wait();
}

/// Through the forwarded agent the server lists keys and gets a
/// signature, as `git` and `ssh` there need; adding a key is refused.
#[tokio::test]
async fn a_forwarded_agent_lists_and_signs_but_takes_no_keys() {
    let Some(sshd_bin) = sshd_binary() else {
        return;
    };
    let client = Client::new("");
    let key = client.user_key("id", "");
    let (mut agent, socket) = start_agent(&client.scratch.0, &key).await;
    let extra = client.user_key("extra", "");
    let sshd = Sshd::start(
        &sshd_bin,
        &[&client.scratch.path("id.pub")],
        None,
        SshdOptions::default(),
    );
    let public = client.scratch.path("id.pub");
    let client = client.with_agent(socket);
    let options = AuthOptions {
        methods: vec![AuthMethod::Agent],
        identity_files: vec![],
        identities_only: false,
        vault_key_only: false,
        identity_agent: None,
    };
    let mut target = target(sshd.endpoint(), vec![], Route::Direct, options);
    target.session.forward_agent = true;
    let mut stream = client
        .connector
        .connect(&target, SIZE(), prompter(&ScriptedPrompter::trust()))
        .await
        .unwrap();
    let script = format!(
        "ssh-add -l | wc -l; echo data | ssh-keygen -Y sign -n file -f {} 2>/dev/null | head -1; \
         ssh-add {} 2>/dev/null; echo added=$?; exit 0\n",
        public.display(),
        extra.display()
    );
    let (output, code) = run_shell(&mut stream, &script).await;
    assert_eq!(code, Some(0), "{output}");
    assert!(output.contains("-----BEGIN SSH SIGNATURE-----"), "{output}");
    assert!(!output.contains("added=0"), "{output}");
    let _ = agent.kill();
    let _ = agent.wait();
}

/// With no agent, a public key as the identity file has nothing to sign
/// with: it is not offered, and no passphrase is asked for it.
#[tokio::test]
async fn a_public_key_identity_file_with_no_agent_is_passed_over() {
    let Some(sshd_bin) = sshd_binary() else {
        return;
    };
    let client = Client::new("");
    let key = client.user_key("id", "");
    std::fs::remove_file(&key).unwrap();
    let sshd = Sshd::start(
        &sshd_bin,
        &[&client.scratch.path("id.pub")],
        None,
        SshdOptions::default(),
    );
    let options = AuthOptions {
        methods: vec![AuthMethod::PublicKey],
        identity_files: vec![client.scratch.path("id.pub")],
        identities_only: true,
        vault_key_only: false,
        identity_agent: None,
    };
    let target = target(sshd.endpoint(), vec![], Route::Direct, options);
    let asked = ScriptedPrompter::trust();
    let error = client
        .connector
        .connect(&target, SIZE(), prompter(&asked))
        .await
        .err()
        .unwrap();
    assert!(
        matches!(&error, ConnectError::AuthFailed { tried, .. } if tried.is_empty()),
        "{error:?}"
    );
    assert!(
        error.to_string().contains("with nothing to offer"),
        "{error}"
    );
    assert!(
        !asked
            .asked()
            .iter()
            .any(|p| matches!(p, Prompt::Passphrase { .. }))
    );
}

#[tokio::test]
async fn identities_only_with_no_files_uses_the_default_key_names() {
    let Some(sshd_bin) = sshd_binary() else {
        return;
    };
    let client = Client::new("");
    let dot_ssh = client.scratch.path(".ssh");
    std::fs::create_dir_all(&dot_ssh).unwrap();
    keygen(
        &dot_ssh,
        &["-q", "-t", "ed25519", "-N", "", "-f", "id_ed25519"],
    );
    let sshd = Sshd::start(
        &sshd_bin,
        &[&dot_ssh.join("id_ed25519.pub")],
        None,
        SshdOptions::default(),
    );
    let options = AuthOptions {
        methods: vec![AuthMethod::PublicKey],
        identity_files: vec![],
        identities_only: true,
        vault_key_only: false,
        identity_agent: None,
    };
    let target = target(sshd.endpoint(), vec![], Route::Direct, options);
    let mut stream = client
        .connector
        .connect(&target, SIZE(), prompter(&ScriptedPrompter::trust()))
        .await
        .unwrap();
    let (_, code) = run_shell(&mut stream, "exit 0\n").await;
    assert_eq!(code, Some(0));
}

/// The login Add host saves for a vault key: the key and keyboard-interactive
/// for a second factor, under `IdentitiesOnly`, with no file listed.
fn vault_key_only() -> AuthOptions {
    AuthOptions {
        methods: vec![AuthMethod::PublicKey, AuthMethod::KeyboardInteractive],
        identity_files: vec![],
        identities_only: true,
        vault_key_only: true,
        identity_agent: None,
    }
}

#[tokio::test]
async fn a_vault_key_signs_in_with_the_login_add_host_saves() {
    let Some(sshd_bin) = sshd_binary() else {
        return;
    };
    let client = Client::new("");
    let key = client.user_key("vault", "");
    let pem = std::fs::read_to_string(&key).unwrap();
    std::fs::remove_file(&key).unwrap();
    let sshd = Sshd::start(
        &sshd_bin,
        &[&client.scratch.path("vault.pub")],
        None,
        SshdOptions::default(),
    );
    let target = target(sshd.endpoint(), vec![], Route::Direct, vault_key_only());
    let mut stream = client
        .connector
        .connect_with(
            &target,
            SIZE(),
            prompter(&ScriptedPrompter::trust()),
            identity_credentials(pem),
        )
        .await
        .unwrap();
    let (_, code) = run_shell(&mut stream, "exit 0\n").await;
    assert_eq!(code, Some(0));
}

#[tokio::test]
async fn a_vault_key_under_identities_only_never_falls_back_to_a_default_key() {
    let Some(sshd_bin) = sshd_binary() else {
        return;
    };
    let client = Client::new("");
    // The server takes the default key in ~/.ssh, never the vault's.
    let dot_ssh = client.scratch.path(".ssh");
    std::fs::create_dir_all(&dot_ssh).unwrap();
    keygen(
        &dot_ssh,
        &["-q", "-t", "ed25519", "-N", "", "-f", "id_ed25519"],
    );
    let pem = std::fs::read_to_string(client.user_key("vault", "")).unwrap();
    let sshd = Sshd::start(
        &sshd_bin,
        &[&dot_ssh.join("id_ed25519.pub")],
        None,
        SshdOptions::default(),
    );
    let target = target(sshd.endpoint(), vec![], Route::Direct, vault_key_only());
    let result = client
        .connector
        .connect_with(
            &target,
            SIZE(),
            prompter(&ScriptedPrompter::trust()),
            identity_credentials(pem),
        )
        .await
        .map(|_| ());
    assert!(
        matches!(result, Err(ConnectError::AuthFailed { .. })),
        "{result:?}"
    );
}

#[tokio::test]
async fn an_inherited_vault_key_under_identities_only_still_leaves_the_default_key() {
    let Some(sshd_bin) = sshd_binary() else {
        return;
    };
    let client = Client::new("");
    // A host imported with IdentitiesOnly and the default IdentityFile, which
    // import drops, inheriting a vault key the server refuses: the default
    // key in ~/.ssh, which the server takes, still signs in after it.
    let dot_ssh = client.scratch.path(".ssh");
    std::fs::create_dir_all(&dot_ssh).unwrap();
    keygen(
        &dot_ssh,
        &["-q", "-t", "ed25519", "-N", "", "-f", "id_ed25519"],
    );
    let pem = std::fs::read_to_string(client.user_key("vault", "")).unwrap();
    let sshd = Sshd::start(
        &sshd_bin,
        &[&dot_ssh.join("id_ed25519.pub")],
        None,
        SshdOptions::default(),
    );
    let imported = AuthOptions {
        vault_key_only: false,
        ..vault_key_only()
    };
    let target = target(sshd.endpoint(), vec![], Route::Direct, imported);
    let mut stream = client
        .connector
        .connect_with(
            &target,
            SIZE(),
            prompter(&ScriptedPrompter::trust()),
            identity_credentials(pem),
        )
        .await
        .unwrap();
    let (_, code) = run_shell(&mut stream, "exit 0\n").await;
    assert_eq!(code, Some(0));
}

/// Starts ssh-agent on a socket in `dir`, holding the key at `key`, which is
/// then removed so only the agent has it.
async fn start_agent(
    dir: &std::path::Path,
    key: &std::path::Path,
) -> (std::process::Child, std::path::PathBuf) {
    let socket = dir.join("agent.sock");
    let agent = std::process::Command::new("ssh-agent")
        .args(["-D", "-a"])
        .arg(&socket)
        .stdout(std::process::Stdio::null())
        .spawn()
        .expect("ssh-agent starts");
    for _ in 0..200 {
        if socket.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let added = std::process::Command::new("ssh-add")
        .arg(key)
        .env("SSH_AUTH_SOCK", &socket)
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(added.success());
    std::fs::remove_file(key).unwrap();
    (agent, socket)
}

#[tokio::test]
async fn the_agent_reaches_the_server_only_when_forwarding_is_on() {
    let Some(sshd_bin) = sshd_binary() else {
        return;
    };
    let client = Client::new("");
    let key = client.user_key("id", "");
    let (mut agent, socket) = start_agent(&client.scratch.0, &key).await;
    let sshd = Sshd::start(
        &sshd_bin,
        &[&client.scratch.path("id.pub")],
        None,
        SshdOptions::default(),
    );
    let client = client.with_agent(socket);
    let options = AuthOptions {
        methods: vec![AuthMethod::Agent],
        identity_files: vec![],
        identities_only: false,
        vault_key_only: false,
        identity_agent: None,
    };
    for forward in [true, false] {
        let mut target = target(sshd.endpoint(), vec![], Route::Direct, options.clone());
        target.session.forward_agent = forward;
        let mut stream = client
            .connector
            .connect(&target, SIZE(), prompter(&ScriptedPrompter::trust()))
            .await
            .unwrap();
        // `ssh-add -l` exits 0 listing keys, and 2 with no agent to ask.
        let (output, code) = run_shell(&mut stream, "ssh-add -l; exit $?\n").await;
        if forward {
            assert_eq!(code, Some(0), "{output}");
            assert!(output.contains("ED25519"), "{output}");
        } else {
            assert_eq!(code, Some(2), "{output}");
        }
    }
    let _ = agent.kill();
    let _ = agent.wait();
}

#[tokio::test]
async fn environment_variables_reach_the_shell_the_server_accepts() {
    let Some(sshd_bin) = sshd_binary() else {
        return;
    };
    let client = Client::new("");
    let key = client.user_key("id", "");
    let sshd = Sshd::start(
        &sshd_bin,
        &[&client.scratch.path("id.pub")],
        None,
        SshdOptions {
            extra: vec!["AcceptEnv TAUMINUS_*".into()],
            ..SshdOptions::default()
        },
    );
    let mut target = target(sshd.endpoint(), vec![], Route::Direct, key_auth(&[key]));
    target.session.env = tauminus_domain::env_list(vec![
        tauminus_domain::EnvVar::parse("TAUMINUS_GREETING", "xin chào").unwrap(),
        tauminus_domain::EnvVar::parse("REFUSED_BY_SERVER", "x").unwrap(),
    ])
    .unwrap();
    let mut stream = client
        .connector
        .connect(&target, SIZE(), prompter(&ScriptedPrompter::trust()))
        .await
        .unwrap();
    let (output, code) = run_shell(
        &mut stream,
        "echo \"[$TAUMINUS_GREETING][$REFUSED_BY_SERVER]\"; exit 0\n",
    )
    .await;
    assert_eq!(code, Some(0));
    assert!(output.contains("[xin chào][]"), "{output}");
}

#[tokio::test]
async fn a_host_in_another_charset_reads_and_types_in_it() {
    let Some(sshd_bin) = sshd_binary() else {
        return;
    };
    let client = Client::new("");
    let key = client.user_key("id", "");
    let sshd = Sshd::start(
        &sshd_bin,
        &[&client.scratch.path("id.pub")],
        None,
        SshdOptions::default(),
    );
    let mut target = target(sshd.endpoint(), vec![], Route::Direct, key_auth(&[key]));
    target.session.encoding = tauminus_domain::Encoding::Windows1252;
    let mut stream = client
        .connector
        .connect(&target, SIZE(), prompter(&ScriptedPrompter::trust()))
        .await
        .unwrap();
    // The shell prints byte E9, é in Windows-1252, and receives what was
    // typed as é the same way.
    stream
        .input
        .send(TerminalInput::Text(
            "printf '[ol\\351]'; printf 'é' | od -An -tx1; exit 0\n".into(),
        ))
        .await
        .unwrap();
    let (output, code) = collect(&mut stream).await;
    assert_eq!(code, Some(0), "{output}");
    assert!(output.contains("[olé]"), "{output}");
    assert!(output.contains(" e9"), "{output}");
    assert!(!output.contains(" c3 a9"), "{output}");
}

#[tokio::test]
async fn a_character_cut_off_by_the_end_shows_and_raw_bytes_pass_as_they_are() {
    let Some(sshd_bin) = sshd_binary() else {
        return;
    };
    let client = Client::new("");
    let key = client.user_key("id", "");
    let sshd = Sshd::start(
        &sshd_bin,
        &[&client.scratch.path("id.pub")],
        None,
        SshdOptions::default(),
    );
    let mut target = target(sshd.endpoint(), vec![], Route::Direct, key_auth(&[key]));
    target.session.encoding = tauminus_domain::Encoding::Big5;
    let mut stream = client
        .connector
        .connect(&target, SIZE(), prompter(&ScriptedPrompter::trust()))
        .await
        .unwrap();
    // Bytes sent as they are reach the shell untouched: the terminal
    // echoes C3 A9, which Big5 reads as 矇. Converted as text they would
    // have been é, which Big5 lacks, and shown as `_`. Ctrl+U then clears
    // the line, so the shell never runs them.
    stream
        .input
        .send(TerminalInput::Data(vec![0xc3, 0xa9]))
        .await
        .unwrap();
    stream
        .input
        // `exec`: nothing, not even "logout", comes after the lone byte.
        .send(TerminalInput::Text("\u{15}exec printf '[\\244'\n".into()))
        .await
        .unwrap();
    let (output, code) = collect(&mut stream).await;
    assert_eq!(code, Some(0), "{output}");
    assert!(output.contains('矇'), "{output}");
    // A Big5 lead byte with nothing after it: shown, not lost.
    assert!(output.contains("[\u{fffd}"), "{output}");
}

#[tokio::test]
async fn a_forwarded_agent_request_with_no_local_agent_fails_fast() {
    let Some(sshd_bin) = sshd_binary() else {
        return;
    };
    let client = Client::new("");
    let key = client.user_key("id", "");
    let sshd = Sshd::start(
        &sshd_bin,
        &[&client.scratch.path("id.pub")],
        None,
        SshdOptions::default(),
    );
    // Forwarding is on, but the agent socket does not exist.
    let client = client.with_agent(client_missing_agent());
    let mut target = target(sshd.endpoint(), vec![], Route::Direct, key_auth(&[key]));
    target.session.forward_agent = true;
    let mut stream = client
        .connector
        .connect(&target, SIZE(), prompter(&ScriptedPrompter::trust()))
        .await
        .unwrap();
    // The channel is closed rather than left open, so ssh-add returns.
    let (output, code) = run_shell(&mut stream, "ssh-add -l; exit $?\n").await;
    assert_ne!(code, Some(0), "{output}");
}

fn client_missing_agent() -> std::path::PathBuf {
    std::env::temp_dir().join(format!("tauminus-no-agent-{}.sock", std::process::id()))
}

#[tokio::test]
async fn an_identity_key_logs_in_from_memory_without_prompts() {
    let Some(sshd_bin) = sshd_binary() else {
        return;
    };
    for passphrase in ["", "vault keeps this"] {
        let client = Client::new("");
        let key = client.user_key("id", passphrase);
        let pem = std::fs::read_to_string(&key).unwrap();
        // Only the identity holds the key now.
        std::fs::remove_file(&key).unwrap();
        let sshd = Sshd::start(
            &sshd_bin,
            &[&client.scratch.path("id.pub")],
            None,
            SshdOptions::default(),
        );
        let credentials = Arc::new(tauminus_app::ports::Credentials {
            private_key: Some(zeroize::Zeroizing::new(pem)),
            passphrase: (!passphrase.is_empty())
                .then(|| zeroize::Zeroizing::new(passphrase.to_owned())),
            ..tauminus_app::ports::Credentials::default()
        });
        let options = AuthOptions {
            methods: vec![AuthMethod::PublicKey],
            identity_files: vec![client.scratch.path("absent")],
            identities_only: true,
            vault_key_only: false,
            identity_agent: None,
        };
        let target = target(sshd.endpoint(), vec![], Route::Direct, options);
        let asked = ScriptedPrompter::trust();
        let mut stream = client
            .connector
            .connect_with(&target, SIZE(), prompter(&asked), credentials)
            .await
            .unwrap();
        let (_, code) = run_shell(&mut stream, "exit 0\n").await;
        assert_eq!(code, Some(0));
        // Only the host key question was asked: no passphrase prompt.
        assert_eq!(asked.asked().len(), 1, "{passphrase:?}");
    }
}

fn identity_credentials(pem: String) -> Arc<tauminus_app::ports::Credentials> {
    Arc::new(tauminus_app::ports::Credentials {
        private_key: Some(zeroize::Zeroizing::new(pem)),
        ..tauminus_app::ports::Credentials::default()
    })
}

#[tokio::test]
async fn the_identity_key_goes_before_an_agent_full_of_other_keys() {
    let Some(sshd_bin) = sshd_binary() else {
        return;
    };
    let client = Client::new("");
    // sshd stops after MaxAuthTries (6) refused keys; the agent holds 7.
    let first = client.user_key("other0", "");
    let (mut agent, socket) = start_agent(&client.scratch.0, &first).await;
    for n in 1..7 {
        let key = client.user_key(&format!("other{n}"), "");
        let added = std::process::Command::new("ssh-add")
            .arg(&key)
            .env("SSH_AUTH_SOCK", &socket)
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(added.success());
    }
    let key = client.user_key("id", "");
    let pem = std::fs::read_to_string(&key).unwrap();
    std::fs::remove_file(&key).unwrap();
    let sshd = Sshd::start(
        &sshd_bin,
        &[&client.scratch.path("id.pub")],
        None,
        SshdOptions::default(),
    );
    let client = client.with_agent(socket);
    let options = AuthOptions {
        methods: vec![AuthMethod::Agent, AuthMethod::PublicKey],
        identity_files: vec![],
        identities_only: false,
        vault_key_only: false,
        identity_agent: None,
    };
    let target = target(sshd.endpoint(), vec![], Route::Direct, options);
    let mut stream = client
        .connector
        .connect_with(
            &target,
            SIZE(),
            prompter(&ScriptedPrompter::trust()),
            identity_credentials(pem),
        )
        .await
        .unwrap();
    let (_, code) = run_shell(&mut stream, "exit 0\n").await;
    assert_eq!(code, Some(0));
    let _ = agent.kill();
    let _ = agent.wait();
}

#[tokio::test]
async fn a_jump_host_never_gets_the_identity() {
    let Some(sshd_bin) = sshd_binary() else {
        return;
    };
    let client = Client::new("");
    let key = client.user_key("id", "");
    let pem = std::fs::read_to_string(&key).unwrap();
    std::fs::remove_file(&key).unwrap();
    let pub_key = client.scratch.path("id.pub");
    // Both hops accept only the identity's key, so the bastion lets the
    // client in only if the identity reached it.
    let bastion = Sshd::start(&sshd_bin, &[&pub_key], None, SshdOptions::default());
    let inner = Sshd::start(&sshd_bin, &[&pub_key], None, SshdOptions::default());
    let options = AuthOptions {
        methods: vec![AuthMethod::PublicKey],
        identity_files: vec![client.scratch.path("absent")],
        identities_only: true,
        vault_key_only: false,
        identity_agent: None,
    };
    let target = target(
        inner.endpoint(),
        vec![bastion.endpoint()],
        Route::Direct,
        options,
    );
    let Err(error) = client
        .connector
        .connect_with(
            &target,
            SIZE(),
            prompter(&ScriptedPrompter::trust()),
            identity_credentials(pem),
        )
        .await
    else {
        panic!("the bastion refuses a client without its own key");
    };
    assert!(
        matches!(&error, ConnectError::AuthFailed { endpoint, .. } if endpoint.contains(&bastion.port.to_string())),
        "{error:?}"
    );
}

#[tokio::test]
async fn a_generated_key_installed_by_script_then_logs_in() {
    use tauminus_domain::{KeyKind, PublicKeyLine, install_script};
    let Some(sshd_bin) = sshd_binary() else {
        return;
    };
    let client = Client::new("");
    let key = client.user_key("id", "");
    let pub_key = client.scratch.path("id.pub");
    // The server's authorized_keys starts with only `id`.
    let sshd = Sshd::start(&sshd_bin, &[&pub_key], None, SshdOptions::default());
    // The script edits $HOME/.ssh/authorized_keys of the user it runs as,
    // which here is the person running the tests. Point HOME at the
    // scratch server, whose authorized_keys is that path through a link.
    let home = sshd.dir.path("home");
    std::fs::create_dir_all(home.join(".ssh")).unwrap();
    std::os::unix::fs::symlink(
        sshd.dir.path("authorized_keys"),
        home.join(".ssh/authorized_keys"),
    )
    .unwrap();
    let scratch_home = format!("HOME='{}'\nexport HOME\n", home.display());
    // RSA 4096 is left out: it signs in as RSA 3072 does, and generating it
    // in a debug build takes seconds.
    for kind in [
        KeyKind::Ed25519,
        KeyKind::EcdsaP256,
        KeyKind::EcdsaP384,
        KeyKind::EcdsaP521,
        KeyKind::Rsa3072,
    ] {
        let generated = tauminus_ssh::generate_key(kind, "tauminus-test").unwrap();
        let line = PublicKeyLine::parse(&generated.public_key).unwrap();
        let installer = target(
            sshd.endpoint(),
            vec![],
            Route::Direct,
            key_auth(std::slice::from_ref(&key)),
        );
        let outcome = client
            .connector
            .run_script(
                &installer,
                prompter(&ScriptedPrompter::trust()),
                Arc::default(),
                &format!("{scratch_home}{}", install_script(&line)),
            )
            .await
            .unwrap();
        assert_eq!(outcome.status, Some(0), "{kind:?}: {}", outcome.output);
        let options = AuthOptions {
            methods: vec![AuthMethod::PublicKey],
            identity_files: vec![client.scratch.path("absent")],
            identities_only: true,
            vault_key_only: false,
            identity_agent: None,
        };
        let only_new = target(sshd.endpoint(), vec![], Route::Direct, options);
        let mut stream = client
            .connector
            .connect_with(
                &only_new,
                SIZE(),
                prompter(&ScriptedPrompter::trust()),
                identity_credentials(generated.private_key.to_string()),
            )
            .await
            .unwrap();
        let (_, code) = run_shell(&mut stream, "exit 0\n").await;
        assert_eq!(code, Some(0), "{kind:?}");
    }
}

#[tokio::test]
async fn a_failing_script_reports_its_status_and_output() {
    let Some(sshd_bin) = sshd_binary() else {
        return;
    };
    let client = Client::new("");
    let key = client.user_key("id", "");
    let sshd = Sshd::start(
        &sshd_bin,
        &[&client.scratch.path("id.pub")],
        None,
        SshdOptions::default(),
    );
    let target = target(sshd.endpoint(), vec![], Route::Direct, key_auth(&[key]));
    let outcome = client
        .connector
        .run_script(
            &target,
            prompter(&ScriptedPrompter::trust()),
            Arc::default(),
            "echo refused >&2\nexit 7\n",
        )
        .await
        .unwrap();
    assert_eq!(outcome.status, Some(7));
    assert!(outcome.output.contains("refused"), "{}", outcome.output);
}

#[tokio::test]
async fn a_script_that_floods_output_is_cut_at_the_cap() {
    let Some(sshd_bin) = sshd_binary() else {
        return;
    };
    let client = Client::new("");
    let key = client.user_key("id", "");
    let sshd = Sshd::start(
        &sshd_bin,
        &[&client.scratch.path("id.pub")],
        None,
        SshdOptions::default(),
    );
    let target = target(sshd.endpoint(), vec![], Route::Direct, key_auth(&[key]));
    let outcome = tokio::time::timeout(
        Duration::from_secs(30),
        client.connector.run_script(
            &target,
            prompter(&ScriptedPrompter::trust()),
            Arc::default(),
            "yes flood | head -c 4000000\n",
        ),
    )
    .await
    .expect("returns once the script ends")
    .unwrap();
    assert_eq!(outcome.output.len(), 64 * 1024);
    // The rest is dropped, and the exit status still arrives.
    assert_eq!(outcome.status, Some(0));
}

/// Forwards TCP to `to`, and can black-hole it: while cut, nothing moves
/// either way and nothing is reset, as when a laptop sleeps or a network
/// drops; new connections are held the same way.
struct CuttableProxy {
    port: u16,
    cut: Arc<std::sync::atomic::AtomicBool>,
    task: tokio::task::JoinHandle<()>,
}

impl CuttableProxy {
    async fn start(to: u16) -> Self {
        use std::sync::atomic::Ordering;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let cut = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = Arc::clone(&cut);
        let task = tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let flag = Arc::clone(&flag);
                tokio::spawn(async move {
                    let Ok(server) = tokio::net::TcpStream::connect(("127.0.0.1", to)).await else {
                        return;
                    };
                    let (cr, cw) = client.into_split();
                    let (sr, sw) = server.into_split();
                    let pump =
                        |flag: Arc<std::sync::atomic::AtomicBool>| {
                            move |mut from: tokio::net::tcp::OwnedReadHalf,
                              mut to: tokio::net::tcp::OwnedWriteHalf| async move {
                            use tokio::io::{AsyncReadExt, AsyncWriteExt};
                            let mut buffer = vec![0_u8; 16 * 1024];
                            loop {
                                while flag.load(Ordering::Acquire) {
                                    tokio::time::sleep(Duration::from_millis(50)).await;
                                }
                                let Ok(n) = from.read(&mut buffer).await else { return };
                                if n == 0 {
                                    return;
                                }
                                // Read during a cut: held, as a dead link holds it.
                                while flag.load(Ordering::Acquire) {
                                    tokio::time::sleep(Duration::from_millis(50)).await;
                                }
                                if to.write_all(&buffer[..n]).await.is_err() {
                                    return;
                                }
                            }
                        }
                        };
                    let up = tokio::spawn(pump(Arc::clone(&flag))(cr, sw));
                    let down = tokio::spawn(pump(flag)(sr, cw));
                    let _ = tokio::join!(up, down);
                });
            }
        });
        Self { port, cut, task }
    }

    fn set_cut(&self, cut: bool) {
        self.cut.store(cut, std::sync::atomic::Ordering::Release);
    }
}

impl Drop for CuttableProxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn output_until(stream: &mut tauminus_app::ports::TerminalStream, needle: &str) -> String {
    let mut seen = Vec::new();
    tokio::time::timeout(Duration::from_secs(20), async {
        while !String::from_utf8_lossy(&seen).contains(needle) {
            match stream.events.recv().await {
                Some(TerminalEvent::Output(chunk)) => seen.extend(chunk),
                other => panic!(
                    "{other:?} before {needle:?}: {}",
                    String::from_utf8_lossy(&seen)
                ),
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no {needle:?} in {}", String::from_utf8_lossy(&seen)));
    String::from_utf8_lossy(&seen).into_owned()
}

/// The v0.3 exit criterion: the network goes away for 30 s, the session
/// notices, connects again, and its tmux session is there as it was left.
#[tokio::test]
async fn a_thirty_second_outage_is_survived_by_reconnecting_to_tmux() {
    let Some(sshd_bin) = sshd_binary() else {
        return;
    };
    let Some(_) = which("tmux") else {
        assert!(
            std::env::var_os("CI").is_none() || !cfg!(target_os = "linux"),
            "CI needs tmux"
        );
        return;
    };
    let client = Client::new("");
    let key = client.user_key("id", "");
    let sshd = Sshd::start(
        &sshd_bin,
        &[&client.scratch.path("id.pub")],
        None,
        SshdOptions {
            extra: vec!["AcceptEnv TMUX_TMPDIR".into()],
            ..SshdOptions::default()
        },
    );
    let proxy = CuttableProxy::start(sshd.port).await;
    let mut target = target(
        endpoint("127.0.0.1", proxy.port),
        vec![],
        Route::Direct,
        key_auth(&[key]),
    );
    // A tmux server of the test's own, never the user's.
    let sockets = client.scratch.path("tmux");
    std::fs::create_dir_all(&sockets).unwrap();
    target.session.env = tauminus_domain::env_list(vec![
        tauminus_domain::EnvVar::parse("TMUX_TMPDIR", &sockets.display().to_string()).unwrap(),
    ])
    .unwrap();
    // The test's own session on its own server: the shell channel runs tmux, so
    // the session outlives the link, and the second connect finds it as left.
    target.session.command =
        Some("exec \"$SHELL\" -lc 'exec tmux -u new-session -A -s work'".to_owned());

    let connection = client
        .connector
        .connection(
            &target,
            prompter(&ScriptedPrompter::trust()),
            Arc::default(),
            false,
        )
        .await
        .unwrap();
    let link = connection.link().unwrap();
    let mut first = connection
        .open_shell(SIZE(), &target.session)
        .await
        .unwrap();
    // Typed only once tmux has drawn its screen: tmux 3.2 drops what
    // arrived before it started.
    output_until(&mut first, "\u{1b}[?1049h").await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    first
        .input
        .send(TerminalInput::Text("echo MARK-$((40+2))\r".into()))
        .await
        .unwrap();
    output_until(&mut first, "MARK-42").await;
    let live = tokio::time::timeout(Duration::from_secs(5), link.ping()).await;
    assert_eq!(live, Ok(true));
    proxy.set_cut(true);
    let cut_at = std::time::Instant::now();
    // The link-level probe remains pending across the cut. The host supervisor
    // gives the probe a deadline before retiring that transport.
    assert!(
        tokio::time::timeout(Duration::from_secs(5), link.ping())
            .await
            .is_err()
    );
    link.disconnect();
    let lost = tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            match first.events.recv().await {
                Some(TerminalEvent::Lost) => return true,
                Some(TerminalEvent::Exited { .. } | TerminalEvent::Closed) | None => return false,
                Some(TerminalEvent::Output(_) | TerminalEvent::Drawn) => {}
            }
        }
    })
    .await;
    assert_eq!(
        lost,
        Ok(true),
        "the session reports the link lost, not ended"
    );
    // The rest of the 30 s outage.
    tokio::time::sleep(Duration::from_secs(30).saturating_sub(cut_at.elapsed())).await;
    proxy.set_cut(false);

    let mut second = client
        .connector
        .connect(&target, SIZE(), prompter(&ScriptedPrompter::trust()))
        .await
        .unwrap();
    // tmux draws the window as it was left: the line from before is there.
    output_until(&mut second, "MARK-42").await;
    // End the test's tmux session, and with it its server: the shell exits,
    // the session ends, and this connection closes with it.
    second
        .input
        .send(TerminalInput::Text("exit\r".into()))
        .await
        .unwrap();
    let (_, code) = collect(&mut second).await;
    assert_eq!(code, Some(0), "tmux ends with its last session");
}

fn which(program: &str) -> Option<std::path::PathBuf> {
    std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|dir| dir.join(program))
            .find(|candidate| candidate.is_file())
    })
}

/// A server that takes the connection and drops it before its banner, as
/// sshd does past `MaxStartups`: a failure to reach it, tried again later,
/// not a protocol error that stops a reconnect.
#[tokio::test]
async fn a_server_that_drops_before_its_banner_is_unreachable_not_broken() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            drop(socket);
        }
    });
    let client = Client::new("");
    let target = target(
        endpoint("127.0.0.1", port),
        vec![],
        Route::Direct,
        key_auth(&[]),
    );
    let Err(error) = client
        .connector
        .connect(&target, SIZE(), prompter(&ScriptedPrompter::trust()))
        .await
    else {
        panic!("nothing to connect to");
    };
    server.abort();
    assert!(matches!(error, ConnectError::Io(_)), "{error:?}");
}

/// A slow pane can resume and shut down the shell after output backs up.
#[tokio::test]
async fn unread_output_does_not_lose_a_live_shell() {
    let Some(sshd_bin) = sshd_binary() else {
        return;
    };
    let client = Client::new("");
    let key = client.user_key("id", "");
    let sshd = Sshd::start(
        &sshd_bin,
        &[&client.scratch.path("id.pub")],
        None,
        SshdOptions::default(),
    );
    let target = target(sshd.endpoint(), vec![], Route::Direct, key_auth(&[key]));
    let mut stream = client
        .connector
        .connect(&target, SIZE(), prompter(&ScriptedPrompter::trust()))
        .await
        .unwrap();
    stream
        .input
        .send(TerminalInput::Text("yes flood\r".into()))
        .await
        .unwrap();
    output_until(&mut stream, "flood\r\nflood").await;
    // The pane stops reading long enough for the shell's output to back up.
    tokio::time::sleep(Duration::from_secs(6)).await;
    let read = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match stream.events.recv().await {
                Some(TerminalEvent::Output(_)) => {}
                other => return other,
            }
        }
    })
    .await;
    assert!(read.is_err(), "the link was live: {read:?}");
    stream
        .input
        .send(TerminalInput::Text("\u{3}".into()))
        .await
        .unwrap();
    stream
        .input
        .send(TerminalInput::Text("exit\r".into()))
        .await
        .unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            match stream.events.recv().await {
                Some(TerminalEvent::Output(_)) => {}
                other => return other,
            }
        }
    })
    .await
    .unwrap();
    assert!(
        matches!(ended, Some(TerminalEvent::Exited { .. })),
        "{ended:?}"
    );
}

struct PrivateTmux {
    program: std::path::PathBuf,
    sockets: std::path::PathBuf,
    /// Where a command run by a hostile folder name would write. It lives in
    /// the fixture directory of this run, never in the real home.
    marker: std::path::PathBuf,
}
impl PrivateTmux {
    fn command(&self) -> std::process::Command {
        let mut command = std::process::Command::new(&self.program);
        command
            .args(["-f", "/dev/null", "-L", "default"])
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .env("TMUX_TMPDIR", &self.sockets)
            .env("TAUMINUS_MARKER", &self.marker);
        command
    }

    /// A tmux client on a terminal of its own, which `script` provides, kept
    /// open until the child is killed. `None` without `script`.
    fn terminal_client(&self, args: &[&str]) -> Option<std::process::Child> {
        let mut inner = format!("{} -f /dev/null -L default", self.program.display());
        for arg in args {
            inner.push(' ');
            inner.push_str(arg);
        }
        std::process::Command::new("script")
            .args(["-qec", &inner, "/dev/null"])
            .env_remove("TMUX")
            .env("TMUX_TMPDIR", &self.sockets)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .ok()
    }

    /// Ends this test's own server; the client may report that it exited.
    async fn kill(&self) {
        let _ = tokio::process::Command::from(self.command())
            .arg("kill-server")
            .output()
            .await;
        // The server leaves after the command returns: wait until a listing
        // finds none, or the next command meets the dying one.
        for _ in 0..100 {
            let listing = tokio::process::Command::from(self.command())
                .arg("list-sessions")
                .output()
                .await
                .unwrap();
            if !listing.status.success() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn run(&self, args: &[&str]) {
        let output = tokio::process::Command::from(self.command())
            .args(args)
            .output()
            .await
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
}
impl Drop for PrivateTmux {
    fn drop(&mut self) {
        let _ = self
            .command()
            .arg("kill-server")
            .stderr(std::process::Stdio::null())
            .status();
    }
}

/// Collects what a PTY session streams.
#[derive(Clone, Default)]
struct Collect(Arc<std::sync::Mutex<Vec<u8>>>);

impl tauminus_app::ports::OutputSink for Collect {
    fn send_output(&self, batch: Vec<u8>) -> Result<(), tauminus_app::ports::SinkClosed> {
        self.0.lock().unwrap().extend(batch);
        Ok(())
    }

    fn send_exit(&self, _code: Option<u32>) {}
}

impl Collect {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

struct NoBackground;

impl tauminus_app::LoginSource for NoBackground {
    fn login<'a>(
        &'a self,
        _: &'a tauminus_domain::HostId,
    ) -> tauminus_app::ports::BoxFuture<'a, Result<tauminus_app::Login, String>> {
        Box::pin(async { Err("the verification must use the private lease".into()) })
    }

    fn live_key<'a>(
        &'a self,
        _: &'a tauminus_domain::HostId,
    ) -> tauminus_app::ports::BoxFuture<'a, Result<tauminus_app::LiveKey, String>> {
        Box::pin(async { Err("the verification must use the private lease".into()) })
    }
}

/// The topology events a control client reported, for the test to read.
#[derive(Clone, Default)]
struct Events(Arc<std::sync::Mutex<Vec<tauminus_app::TopologyEvent>>>);

impl Events {
    fn seen(&self) -> Vec<tauminus_app::TopologyEvent> {
        self.0.lock().unwrap().clone()
    }
}

impl tauminus_app::TopologySink for Events {
    fn send(
        &self,
        event: tauminus_app::TopologyEvent,
    ) -> Result<(), tauminus_app::ports::SinkClosed> {
        self.0.lock().unwrap().push(event);
        Ok(())
    }
}

struct NoTopology;

impl tauminus_app::TopologySink for NoTopology {
    fn send(&self, _: tauminus_app::TopologyEvent) -> Result<(), tauminus_app::ports::SinkClosed> {
        Ok(())
    }
}

/// A real sshd, a real tmux on a socket of its own, and the app's session
/// use cases over them.
struct AttachRig {
    isolated: PrivateTmux,
    host: tauminus_domain::HostId,
    login: tauminus_app::Login,
    connections: Arc<tauminus_app::Connections>,
    access: tauminus_app::SshHosts,
    sessions: Arc<tauminus_app::SessionManager>,
    tmux: tauminus_app::TmuxSessions,
    scratch: std::path::PathBuf,
    _sshd: Sshd,
    client: Client,
}

impl AttachRig {
    fn new(sshd_bin: &std::path::Path, program: &std::path::Path) -> Self {
        Self::with_sshd_config(sshd_bin, program, Vec::new())
    }

    fn with_sshd_config(
        sshd_bin: &std::path::Path,
        program: &std::path::Path,
        mut extra: Vec<String>,
    ) -> Self {
        let client = Client::new("");
        let scratch = client.scratch.path("hostile-folders");
        std::fs::create_dir(&scratch).unwrap();
        let sockets = client.scratch.path("tmux-attach");
        std::fs::create_dir(&sockets).unwrap();
        let isolated = PrivateTmux {
            program: program.to_path_buf(),
            sockets,
            marker: scratch.join("escape-marker"),
        };
        let key_file = client.user_key("id", "");
        extra.push(format!(
            "SetEnv PATH={}:/usr/bin:/bin TMUX_TMPDIR={} TAUMINUS_MARKER={}",
            program.parent().unwrap().display(),
            isolated.sockets.display(),
            isolated.marker.display()
        ));
        let sshd = Sshd::start(
            sshd_bin,
            &[&client.scratch.path("id.pub")],
            None,
            SshdOptions {
                extra,
                ..SshdOptions::default()
            },
        );
        let target = target(
            sshd.endpoint(),
            vec![],
            Route::Direct,
            key_auth(&[key_file]),
        );
        let host = tauminus_domain::HostId::parse("attach-host").unwrap();
        let login = tauminus_app::Login::new(host.clone(), target, None, Arc::default());
        let connector = client.connector.clone();
        let connections = Arc::new(tauminus_app::Connections::new(Arc::new(connector)));
        let sessions = Arc::new(tauminus_app::SessionManager::new(
            tauminus_app::SessionConfig::default(),
        ));
        Self {
            access: tauminus_app::SshHosts::new(Arc::new(NoBackground), Arc::clone(&connections)),
            tmux: tauminus_app::TmuxSessions::new(Arc::clone(&sessions)),
            isolated,
            host,
            login,
            connections,
            sessions,
            scratch,
            _sshd: sshd,
            client,
        }
    }

    /// The key and witness of the session named `name`, as the host lists it.
    async fn identity(&self, name: &str) -> Option<(tauminus_domain::SessionKey, u64)> {
        use tauminus_domain::{HostRef, RuntimeId, RuntimeInstance, SessionKey};
        let output = tokio::process::Command::from(self.isolated.command())
            .args([
                "list-sessions",
                "-F",
                "#{pid} #{start_time} #{session_id} #{session_created} #{session_name}",
            ])
            .output()
            .await
            .unwrap();
        let text = String::from_utf8(output.stdout).unwrap();
        let line = text.lines().find(|l| l.ends_with(&format!(" {name}")))?;
        let mut f = line.split(' ');
        let (pid, start) = (f.next()?, f.next()?);
        let (id, created) = (f.next()?, f.next()?);
        Some((
            SessionKey::new(
                HostRef::Saved(self.host.clone()),
                RuntimeInstance::tmux(pid.parse().ok()?, start.parse().ok()?),
                RuntimeId::parse(id).ok()?,
            ),
            created.parse().ok()?,
        ))
    }

    /// The names of the sessions the host holds, in one line.
    async fn names(&self) -> String {
        let output = tokio::process::Command::from(self.isolated.command())
            .args(["list-sessions", "-F", "#{session_name}"])
            .output()
            .await
            .unwrap();
        String::from_utf8(output.stdout)
            .unwrap()
            .replace('\n', " ")
            .trim()
            .to_owned()
    }

    async fn attach_events(
        &self,
        key: &tauminus_domain::SessionKey,
        witness: u64,
        events: Events,
    ) -> Result<tauminus_app::Attached, tauminus_app::TmuxError> {
        self.tmux
            .attach(
                self.connections.reserve_dial(&self.host).await.unwrap(),
                &self.login,
                tauminus_app::AttachRequest {
                    key: key.clone(),
                    witness: Some(witness),
                    size: SIZE(),
                    agent: false,
                },
                prompter(&ScriptedPrompter::trust()),
                events,
                Collect::default(),
                &self.access,
            )
            .await
    }

    async fn attach(
        &self,
        key: &tauminus_domain::SessionKey,
        witness: u64,
        sink: Collect,
    ) -> Result<tauminus_app::Attached, tauminus_app::TmuxError> {
        self.tmux
            .attach(
                self.connections.reserve_dial(&self.host).await.unwrap(),
                &self.login,
                tauminus_app::AttachRequest {
                    key: key.clone(),
                    witness: Some(witness),
                    size: SIZE(),
                    agent: false,
                },
                prompter(&ScriptedPrompter::trust()),
                NoTopology,
                sink,
                &self.access,
            )
            .await
    }

    async fn rename(
        &self,
        key: &tauminus_domain::SessionKey,
        witness: u64,
        name: &str,
    ) -> Result<(), tauminus_app::TmuxError> {
        self.tmux
            .rename(
                self.connections.reserve_dial(&self.host).await.unwrap(),
                &self.login,
                key,
                witness,
                tauminus_domain::SessionName::parse(name).unwrap(),
                prompter(&ScriptedPrompter::trust()),
                &self.access,
            )
            .await
    }

    async fn end(
        &self,
        key: &tauminus_domain::SessionKey,
        witness: u64,
    ) -> Result<tauminus_app::EndOutcome, tauminus_app::TmuxError> {
        self.tmux
            .end(
                self.connections.reserve_dial(&self.host).await.unwrap(),
                &self.login,
                key,
                witness,
                prompter(&ScriptedPrompter::trust()),
                &self.access,
            )
            .await
    }

    async fn create(
        &self,
        name: &str,
        folder: &str,
    ) -> Result<tauminus_app::Attached, tauminus_app::TmuxError> {
        // One token per create: the same name is the same create.
        let token = format!(
            "{:032x}",
            name.bytes()
                .fold(0xcbf2_9ce4_8422_2325_u128, |h, b| (h ^ u128::from(b))
                    .wrapping_mul(0x0100_0000_01b3))
        );
        self.create_with(name, folder, &token).await
    }

    async fn create_with(
        &self,
        name: &str,
        folder: &str,
        token: &str,
    ) -> Result<tauminus_app::Attached, tauminus_app::TmuxError> {
        self.tmux
            .create(
                self.connections.reserve_dial(&self.host).await.unwrap(),
                &self.login,
                &tauminus_domain::SessionName::parse(name).unwrap(),
                Some(folder),
                token,
                SIZE(),
                prompter(&ScriptedPrompter::trust()),
                NoTopology,
                Collect::default(),
                &self.access,
                &tauminus_app::CreateProgress::default(),
            )
            .await
    }

    /// Starts a detached session on the private server.
    async fn start(&self, name: &str) {
        self.isolated
            .run(&[
                "new-session",
                "-d",
                "-s",
                name,
                "-n",
                "editor",
                "-x",
                "100",
                "-y",
                "30",
            ])
            .await;
    }
}

/// With no server, a saved key cannot attach and nothing is created.
async fn phase_no_server(rig: &AttachRig) {
    use tauminus_app::{Change, TmuxError};
    rig.start("probe").await;
    let (ghost, _) = rig.identity("probe").await.unwrap();
    rig.isolated.kill().await;
    let refused = rig.attach(&ghost, 1, Collect::default()).await;
    assert!(
        matches!(refused, Err(TmuxError::Changed(Change::NotRunning))),
        "{refused:?}"
    );
    assert_eq!(rig.names().await, "");
}

/// Control mode for one-pane windows, an open key held, tmux's own client
/// for a split window.
async fn phase_paths(rig: &AttachRig) -> (tauminus_domain::SessionKey, u64) {
    use tauminus_app::{AttachedHow, TmuxError};
    rig.start("work").await;
    rig.isolated
        .run(&["new-window", "-t", "work:", "-n", "logs"])
        .await;
    let (key, witness) = rig.identity("work").await.unwrap();
    let opened = rig.attach(&key, witness, Collect::default()).await.unwrap();
    let AttachedHow::Control(control) = &opened.how else {
        panic!("{opened:?}");
    };
    let window_names: Vec<_> = control.windows.iter().map(|w| w.name.as_str()).collect();
    assert_eq!(window_names, ["editor", "logs"]);
    // The key is held: a second attach opens no second client.
    let again = rig.attach(&key, witness, Collect::default()).await;
    assert!(matches!(again, Err(TmuxError::AlreadyOpen)), "{again:?}");
    rig.tmux.detach(control.control).unwrap();

    // A split window attaches with tmux's own client, which keeps its layout.
    rig.isolated.run(&["split-window", "-t", "work:logs"]).await;
    let sink = Collect::default();
    let mut pty = None;
    for _ in 0..50 {
        match rig.attach(&key, witness, sink.clone()).await {
            Ok(attached) => {
                pty = Some(attached);
                break;
            }
            // The control client is still detaching.
            Err(TmuxError::AlreadyOpen) => tokio::time::sleep(Duration::from_millis(100)).await,
            Err(other) => panic!("{other:?}"),
        }
    }
    let pty = pty.expect("the split session attaches");
    let AttachedHow::Pty(session) = pty.how else {
        panic!("a split window must use tmux's own client: {pty:?}");
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        while !sink.text().contains("[work]") {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("tmux drew its own status line");
    rig.sessions.close(session).unwrap();
    (key, witness)
}

/// A restart that gave `$0` to a stranger: the old key attaches, renames and
/// ends nothing, and the stranger's own key does act.
async fn phase_restart(rig: &AttachRig, key: &tauminus_domain::SessionKey, witness: u64) {
    use tauminus_app::{Change, EndOutcome, TmuxError};
    rig.rename(key, witness, "renamed").await.unwrap();
    assert_eq!(rig.names().await, "renamed");
    rig.isolated.kill().await;
    rig.start("stranger").await;
    let stale = rig.attach(key, witness, Collect::default()).await;
    assert!(
        matches!(stale, Err(TmuxError::Changed(Change::InstanceChanged))),
        "{stale:?}"
    );
    let renamed = rig.rename(key, witness, "hijacked").await;
    assert!(
        matches!(renamed, Err(TmuxError::Changed(Change::Mismatch))),
        "{renamed:?}"
    );
    let ended = rig.end(key, witness).await;
    assert!(
        matches!(ended, Err(TmuxError::Changed(Change::Mismatch))),
        "{ended:?}"
    );
    assert_eq!(rig.names().await, "stranger");
    // The last session takes the server with it.
    let (own, own_witness) = rig.identity("stranger").await.unwrap();
    assert_eq!(
        rig.end(&own, own_witness).await.unwrap(),
        EndOutcome::Requested
    );
    assert_eq!(rig.names().await, "");
}

/// Create makes a detached session, never joins one, and attaches it.
async fn phase_create(rig: &AttachRig) {
    use tauminus_app::{AttachedHow, TmuxError};
    let created = rig.create("made", "/tmp").await.unwrap();
    assert!(
        matches!(created.how, AttachedHow::Control(_)),
        "{created:?}"
    );
    assert_eq!(rig.names().await, "made");
    // Another create under the same name is refused: the session is not its own.
    let other = rig
        .create_with("made", "/tmp", "fedcba9876543210fedcba9876543210")
        .await;
    assert!(matches!(other, Err(TmuxError::NameTaken(_))), "{other:?}");
    assert_eq!(rig.names().await, "made");
    // The same create tried again, as after a lost reply, finds the session by
    // its token and attaches it: no second session is made. The first client
    // still holds the key, so that attach is the only thing refused.
    let again = rig.create("made", "/tmp").await;
    assert!(
        matches!(&again, Err(TmuxError::Created { cause, .. }) if matches!(**cause, TmuxError::AlreadyOpen)),
        "{again:?}"
    );
    assert_eq!(rig.names().await, "made");
    // Once that client ends, the retry attaches the session it made.
    if let AttachedHow::Control(opened) = &created.how {
        rig.tmux.detach(opened.control).unwrap();
    }
    let mut attached = None;
    for _ in 0..50 {
        match rig.create("made", "/tmp").await {
            Ok(found) => {
                attached = Some(found);
                break;
            }
            Err(TmuxError::Created { cause, .. }) if matches!(*cause, TmuxError::AlreadyOpen) => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(other) => panic!("{other:?}"),
        }
    }
    let attached = attached.expect("the retry attaches the session");
    assert_eq!(attached.key, created.key);
    assert_eq!(rig.names().await, "made", "no second session was made");
    if let AttachedHow::Control(opened) = &attached.how {
        rig.tmux.detach(opened.control).unwrap();
    }
    // The live session is renamed before the next try: the token finds it
    // across all sessions, not the name it had, and the original key comes
    // back with still one session.
    rig.isolated
        .run(&["rename-session", "-t", "made", "renamed"])
        .await;
    let mut renamed = None;
    for _ in 0..50 {
        match rig.create("made", "/tmp").await {
            Ok(found) => {
                renamed = Some(found);
                break;
            }
            Err(TmuxError::Created { cause, .. }) if matches!(*cause, TmuxError::AlreadyOpen) => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(other) => panic!("{other:?}"),
        }
    }
    let renamed = renamed.expect("the retry finds the renamed session");
    assert_eq!(renamed.key, created.key);
    assert_eq!(renamed.witness, created.witness);
    assert_eq!(rig.names().await, "renamed");
    if let AttachedHow::Control(opened) = &renamed.how {
        rig.tmux.detach(opened.control).unwrap();
    }
}

/// A directory named like a tmux format that runs a command: the session
/// starts in that directory, and the command never runs.
async fn phase_hostile_folder(rig: &AttachRig) {
    use tauminus_app::TmuxError;
    // A directory name cannot hold a slash, so the command names its target
    // by a variable the server holds: a file in this run's fixture directory.
    let marker = &rig.isolated.marker;
    assert!(!marker.exists());
    let hostile = rig.scratch.join("dir#(touch $TAUMINUS_MARKER)");
    std::fs::create_dir(&hostile).unwrap();
    rig.create("shared", hostile.to_str().unwrap())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        !marker.exists(),
        "tmux ran a command found in a folder name"
    );
    // The server is the test's own: its socket is under the fixture directory.
    assert!(
        std::fs::read_dir(&rig.isolated.sockets)
            .unwrap()
            .any(|entry| entry.unwrap().path().join("default").exists()),
        "the sessions did not live on the isolated server"
    );
    let output = tokio::process::Command::from(rig.isolated.command())
        .args(["list-sessions", "-F", "#{session_name} #{session_path}"])
        .output()
        .await
        .unwrap();
    let listing = String::from_utf8(output.stdout).unwrap();
    assert!(
        // tmux writes a `$` of the path as `\$` when it lists it.
        listing.contains(&format!(
            "shared {}",
            hostile.display().to_string().replace('$', "\\$")
        )),
        "{listing}"
    );
    let with_semicolon = rig.create("semi", "/tmp/a;").await;
    assert!(
        matches!(with_semicolon, Err(TmuxError::Refused(_))),
        "{with_semicolon:?}"
    );
}

#[tokio::test]
async fn sessions_attach_by_verified_key_over_a_real_host_with_a_real_tmux() {
    let Some(sshd_bin) = sshd_binary() else {
        return;
    };
    let Some(program) = which("tmux") else {
        assert!(
            std::env::var_os("CI").is_none() || !cfg!(target_os = "linux"),
            "CI needs tmux"
        );
        return;
    };
    let rig = AttachRig::new(&sshd_bin, &program);
    phase_no_server(&rig).await;
    let (key, witness) = phase_paths(&rig).await;
    phase_restart(&rig, &key, witness).await;
    phase_create(&rig).await;
    phase_hostile_folder(&rig).await;
    phase_attach_beside_an_existing_client(&rig).await;
    phase_active_window_close(&rig).await;
}

/// A split session that another client already shows: tmux's own client
/// attaches beside it. The acknowledgement goes to this attempt's terminal
/// and not to the client tmux would call current, so the attach is confirmed
/// and registers; the other client is the one that stays untouched.
async fn phase_attach_beside_an_existing_client(rig: &AttachRig) {
    use tauminus_app::AttachedHow;
    rig.isolated.kill().await;
    rig.start("dual").await;
    rig.isolated.run(&["split-window", "-t", "dual:"]).await;
    let (key, witness) = rig.identity("dual").await.unwrap();
    // The other client, on a terminal of its own: `script` gives it one.
    let mut other = rig
        .isolated
        .terminal_client(&["attach-session", "-t", "dual"])
        .expect("script is installed");
    let mut waited = 0;
    loop {
        let listing = tokio::process::Command::from(rig.isolated.command())
            .args(["list-clients", "-F", "#{client_tty}"])
            .output()
            .await
            .unwrap();
        if !String::from_utf8_lossy(&listing.stdout).trim().is_empty() {
            break;
        }
        waited += 1;
        assert!(waited < 100, "the other client never attached");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let sink = Collect::default();
    let attached = rig
        .attach(&key, witness, sink.clone())
        .await
        .expect("the attach beside an existing client is confirmed");
    let AttachedHow::Pty(session) = attached.how else {
        panic!("a split session uses tmux's own client: {attached:?}");
    };
    // The acknowledgement was taken out of what the view shows.
    assert!(
        !String::from_utf8_lossy(&sink.0.lock().unwrap()).contains("tauminus-ack"),
        "the acknowledgement reached the view"
    );
    let clients = tokio::process::Command::from(rig.isolated.command())
        .args(["list-clients", "-F", "#{client_tty}"])
        .output()
        .await
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&clients.stdout).lines().count(), 2);
    rig.sessions.close(session).unwrap();
    let _ = other.kill();
    let _ = other.wait();
}

/// The window on screen closes on the host while others remain: the control
/// client stays, so the tab can show another window, and the host still sees
/// it attached.
async fn phase_active_window_close(rig: &AttachRig) {
    use tauminus_app::{AttachedHow, TopologyEvent};
    rig.isolated.kill().await;
    rig.start("winclose").await;
    for name in ["logs", "build"] {
        rig.isolated
            .run(&["new-window", "-t", "winclose:", "-n", name])
            .await;
    }
    let (key, witness) = rig.identity("winclose").await.unwrap();
    let events = Events::default();
    let opened = rig
        .attach_events(&key, witness, events.clone())
        .await
        .unwrap();
    let AttachedHow::Control(control) = &opened.how else {
        panic!("{opened:?}");
    };
    assert_eq!(control.windows.len(), 3);
    let shown = control.windows[0].clone();
    rig.tmux
        .attach_window(
            control.control,
            shown.window,
            shown.pane,
            SIZE(),
            Collect::default(),
        )
        .await
        .unwrap();
    rig.isolated
        .run(&["kill-window", "-t", "winclose:editor"])
        .await;
    tokio::time::timeout(Duration::from_secs(10), async {
        while !events.seen().contains(&TopologyEvent::Closed {
            window: shown.window,
        }) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the close reaches the tab");
    // Well inside the grace: the client has not detached, and tmux agrees.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(
        !events
            .seen()
            .iter()
            .any(|e| matches!(e, TopologyEvent::Ended { .. })),
        "{:?}",
        events.seen()
    );
    let clients = tokio::process::Command::from(rig.isolated.command())
        .args(["list-clients", "-F", "#{client_control_mode}"])
        .output()
        .await
        .unwrap();
    assert!(
        String::from_utf8_lossy(&clients.stdout).contains('1'),
        "the control client was detached: {clients:?}"
    );
    // The replacement attaches on the same client.
    let next = control.windows[1].clone();
    rig.tmux
        .attach_window(
            control.control,
            next.window,
            next.pane,
            SIZE(),
            Collect::default(),
        )
        .await
        .expect("another window shows on the client that stayed");
    rig.tmux.detach(control.control).unwrap();
}

/// A login to a scratch sshd that forwards Unix sockets and serves SFTP.
async fn forwarding_login(
    client: &Client,
    sshd_bin: &std::path::Path,
) -> (Sshd, Arc<dyn tauminus_app::ports::SshConnection>) {
    let key = client.user_key("id", "");
    let sshd = Sshd::start(
        sshd_bin,
        &[&client.scratch.path("id.pub")],
        None,
        SshdOptions {
            extra: vec![
                "AllowStreamLocalForwarding yes".into(),
                "Subsystem sftp internal-sftp".into(),
            ],
            ..SshdOptions::default()
        },
    );
    let target = target(sshd.endpoint(), vec![], Route::Direct, key_auth(&[key]));
    let connection = client
        .connector
        .connection(
            &target,
            prompter(&ScriptedPrompter::trust()),
            Arc::default(),
            false,
        )
        .await
        .unwrap();
    (sshd, connection)
}

/// Replies `pong` to the first line it reads on each connection.
fn ponging_socket(path: &std::path::Path) -> std::thread::JoinHandle<()> {
    use std::io::{BufRead, Write};
    let listener = std::os::unix::net::UnixListener::bind(path).unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming().take(1) {
            let mut stream = stream.unwrap();
            let mut line = String::new();
            std::io::BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            stream.write_all(format!("pong {line}").as_bytes()).unwrap();
        }
    })
}

#[tokio::test]
async fn a_direct_streamlocal_channel_reaches_an_existing_unix_socket() {
    let Some(sshd_bin) = sshd_binary() else {
        return;
    };
    let client = Client::new("");
    let (_sshd, connection) = forwarding_login(&client, &sshd_bin).await;
    let socket = client.scratch.path("herdr.sock");
    let server = ponging_socket(&socket);

    let mut stream = connection
        .open_streamlocal(socket.to_str().unwrap())
        .await
        .unwrap();
    stream
        .input
        .send(TerminalInput::Data(b"ping\n".to_vec()))
        .await
        .unwrap();
    let reply = tokio::time::timeout(Duration::from_secs(10), async {
        let mut reply = Vec::new();
        while let Some(TerminalEvent::Output(chunk)) = stream.events.recv().await {
            reply.extend(chunk);
            if reply.ends_with(b"\n") {
                break;
            }
        }
        reply
    })
    .await
    .expect("the socket answers in time");
    assert_eq!(String::from_utf8_lossy(&reply), "pong ping\n");
    server.join().unwrap();
}

#[tokio::test]
async fn a_stale_or_missing_unix_socket_never_delivers_bytes() {
    let Some(sshd_bin) = sshd_binary() else {
        return;
    };
    let client = Client::new("");
    let (_sshd, connection) = forwarding_login(&client, &sshd_bin).await;
    let stale = client.scratch.path("stale.sock");
    drop(std::os::unix::net::UnixListener::bind(&stale).unwrap());
    let missing = client.scratch.path("missing.sock");
    for path in [stale, missing] {
        // The server may refuse the open or accept it and close at once.
        let Ok(mut stream) = connection.open_streamlocal(path.to_str().unwrap()).await else {
            continue;
        };
        let _ = stream
            .input
            .send(TerminalInput::Data(b"ping\n".to_vec()))
            .await;
        let ended = tokio::time::timeout(Duration::from_secs(10), async {
            match stream.events.recv().await {
                Some(TerminalEvent::Output(chunk)) => panic!("a dead socket sent {chunk:?}"),
                Some(
                    TerminalEvent::Exited { .. }
                    | TerminalEvent::Closed
                    | TerminalEvent::Lost
                    | TerminalEvent::Drawn,
                )
                | None => {}
            }
        })
        .await;
        assert!(ended.is_ok(), "the stream for {path:?} never ended");
    }
}

#[tokio::test]
async fn sftp_snapshot_metadata_tells_missing_from_present_without_following_links() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
    use tauminus_app::ports::EntryKind;

    let Some(sshd_bin) = sshd_binary() else {
        return;
    };
    let client = Client::new("");
    let (_sshd, connection) = forwarding_login(&client, &sshd_bin).await;
    let sftp = connection.open_sftp().await.unwrap();
    let uid = std::fs::metadata(client.scratch.path("id")).unwrap().uid();
    let remote = |name: &str| client.scratch.path(name).to_str().unwrap().to_owned();

    let file = client.scratch.path("journal");
    std::fs::write(&file, b"12345").unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let found = sftp
        .snapshot_metadata(&remote("journal"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found.kind, EntryKind::File);
    assert_eq!(found.owner, Some(uid));
    assert_eq!(found.len, Some(5));
    assert_eq!(found.mode.map(|mode| mode & 0o7777), Some(0o600));

    let dir = sftp.snapshot_metadata(&remote("")).await.unwrap().unwrap();
    assert_eq!(dir.kind, EntryKind::Dir);

    let _listener =
        std::os::unix::net::UnixListener::bind(client.scratch.path("herdr.sock")).unwrap();
    let socket = sftp
        .snapshot_metadata(&remote("herdr.sock"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(socket.kind, EntryKind::Other);
    assert_eq!(socket.mode.map(|mode| mode & 0o170_000), Some(0o140_000));

    symlink(&file, client.scratch.path("link")).unwrap();
    let link = sftp
        .snapshot_metadata(&remote("link"))
        .await
        .unwrap()
        .unwrap();
    assert_ne!(link.kind, EntryKind::File, "a link is not followed");

    assert_eq!(
        sftp.snapshot_metadata(&remote("absent")).await.unwrap(),
        None
    );
    assert_eq!(
        sftp.snapshot_metadata(&remote("absent/child"))
            .await
            .unwrap(),
        None
    );
    // Only an explicit missing-file status is absence: a refusal is an error.
    if uid != 0 {
        let sealed = client.scratch.path("sealed");
        std::fs::create_dir(&sealed).unwrap();
        std::fs::write(sealed.join("inner"), b"").unwrap();
        std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o000)).unwrap();
        let denied = sftp.snapshot_metadata(&remote("sealed/inner")).await;
        std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(denied.is_err(), "{denied:?}");
    }
}
