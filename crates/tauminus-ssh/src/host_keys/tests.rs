// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::path::PathBuf;
use std::sync::Mutex;

use tauminus_app::ports::{Answer, BoxFuture, ChangedKey, Prompt, Prompter};

use super::*;

const ED1: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIFXDxFWctSi4sWGAKtsbNMmPPk7f4g0PC2U9KxVt/PCl";
const ED2: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOqN/RGiIYlFZ+d7wuTD9F9viNKB6AY8w5porFrBDf5f";
const EC1: &str = "ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBMDnrWYlMcR8tUU3pU+QhCJgREyuT18iV60JrMP0q4biF+VG0WTBuiy1EDVc0yL5cNbDkb+pQ+yYtUhyL+ZjZnc=";

fn key(text: &str) -> PublicKey {
    PublicKey::from_openssh(text).unwrap()
}

#[derive(Default)]
struct ScriptedPrompter {
    answers: Mutex<Vec<Answer>>,
    asked: Mutex<Vec<Prompt>>,
}

impl ScriptedPrompter {
    fn answering(answers: Vec<Answer>) -> Arc<Self> {
        Arc::new(Self {
            answers: Mutex::new(answers),
            asked: Mutex::default(),
        })
    }

    fn asked(&self) -> Vec<Prompt> {
        self.asked.lock().unwrap().clone()
    }
}

impl Prompter for ScriptedPrompter {
    fn ask(&self, prompt: Prompt) -> BoxFuture<'_, Answer> {
        self.asked.lock().unwrap().push(prompt);
        let answer = self.answers.lock().unwrap().pop().unwrap_or(Answer::Cancel);
        Box::pin(async move { answer })
    }
}

/// A scratch directory with a store that reads `system` and remembers to `own`.
struct Fixture {
    dir: PathBuf,
    store: HostKeyStore,
}

/// Gives every fixture its own directory, even for tests sharing a name.
static NEXT_FIXTURE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

impl Fixture {
    fn new(name: &str, system: &str) -> Self {
        let n = NEXT_FIXTURE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("tauminus-hk-{name}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("system_known_hosts"), system).unwrap();
        let store = HostKeyStore::new(
            vec![dir.join("system_known_hosts")],
            dir.join("own/known_hosts"),
        );
        Self { dir, store }
    }

    fn own(&self) -> PathBuf {
        self.dir.join("own/known_hosts")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn check_with(
    store: &HostKeyStore,
    host: &str,
    port: u16,
    presented: &Presented<'_>,
    prompter: &Arc<dyn Prompter>,
) -> Result<(), ConnectError> {
    let known = store.load().await?;
    store
        .check(&known, host, port, presented, prompter, None)
        .await
}

/// [`check_with`] for a user who chose to replace the key `fingerprint`
/// of `host`, with no one to answer a prompt.
async fn replacing(
    store: &HostKeyStore,
    host: &str,
    port: u16,
    presented: &PublicKey,
    approved: (&str, u16, &str),
) -> Result<(), ConnectError> {
    let known = store.load().await?;
    let (host_ok, port_ok, fingerprint) = approved;
    let replace = KeyReplacement {
        host: host_ok.to_owned(),
        port: port_ok,
        fingerprint: fingerprint.to_owned(),
    };
    let prompter: Arc<dyn Prompter> = ScriptedPrompter::answering(vec![]);
    store
        .check(
            &known,
            host,
            port,
            &Presented::Key(presented),
            &prompter,
            Some(&replace),
        )
        .await
}

fn fingerprint(text: &str) -> String {
    key(text).fingerprint(HashAlg::Sha256).to_string()
}

/// A hashed line for `host`, as Tauminus writes one.
fn own_line(host: &str, port: u16, text: &str) -> String {
    known_hosts::hashed_line(host, port, &key(text)).unwrap()
}

fn as_dyn(prompter: &Arc<ScriptedPrompter>) -> Arc<dyn Prompter> {
    Arc::clone(prompter) as Arc<dyn Prompter>
}

#[tokio::test]
async fn unknown_key_asks_and_remembers_when_told_to() {
    let fixture = Fixture::new("remember", "");
    let prompter = ScriptedPrompter::answering(vec![Answer::TrustHostKey { remember: true }]);
    let k = key(ED1);
    check_with(
        &fixture.store,
        "db.example.com",
        22,
        &Presented::Key(&k),
        &as_dyn(&prompter),
    )
    .await
    .unwrap();

    let asked = prompter.asked();
    assert!(matches!(
        &asked[..],
        [Prompt::UnknownHostKey { host, port: 22, algorithm, fingerprint, certificate_expected: false }]
            if host == "db.example.com" && algorithm == "ssh-ed25519" && fingerprint.starts_with("SHA256:")
    ));
    let written = std::fs::read_to_string(fixture.own()).unwrap();
    assert!(written.starts_with("|1|"), "remembered hashed: {written}");
    assert!(!written.contains("db.example.com"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(fixture.own())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    // Second connect: known, no prompt.
    let silent = ScriptedPrompter::answering(vec![]);
    check_with(
        &fixture.store,
        "db.example.com",
        22,
        &Presented::Key(&k),
        &as_dyn(&silent),
    )
    .await
    .unwrap();
    assert_eq!(silent.asked(), Vec::<Prompt>::new());
}

#[tokio::test]
async fn trusting_once_does_not_write_anything() {
    let fixture = Fixture::new("once", "");
    let prompter = ScriptedPrompter::answering(vec![Answer::TrustHostKey { remember: false }]);
    let k = key(ED1);
    check_with(
        &fixture.store,
        "db",
        22,
        &Presented::Key(&k),
        &as_dyn(&prompter),
    )
    .await
    .unwrap();
    assert!(!fixture.own().exists());
}

#[tokio::test]
async fn declining_rejects_the_connection() {
    let fixture = Fixture::new("decline", "");
    let prompter = ScriptedPrompter::answering(vec![Answer::Cancel]);
    let k = key(ED1);
    let result = check_with(
        &fixture.store,
        "db",
        22,
        &Presented::Key(&k),
        &as_dyn(&prompter),
    )
    .await;
    assert!(matches!(result, Err(ConnectError::HostKeyRejected { .. })));
}

#[tokio::test]
async fn changed_key_is_refused_without_asking() {
    let fixture = Fixture::new("changed", &format!("db {ED1}\n"));
    let prompter = ScriptedPrompter::answering(vec![Answer::TrustHostKey { remember: true }]);
    let k = key(ED2);
    let result = check_with(
        &fixture.store,
        "db",
        22,
        &Presented::Key(&k),
        &as_dyn(&prompter),
    )
    .await;
    match result {
        Err(ConnectError::HostKeyChanged {
            recorded,
            fingerprint,
            ..
        }) => {
            assert!(recorded.ends_with("system_known_hosts:1"), "{recorded}");
            assert!(fingerprint.starts_with("SHA256:"));
        }
        other => panic!("expected HostKeyChanged, got {other:?}"),
    }
    assert!(
        prompter.asked().is_empty(),
        "a changed key is never offered for trust"
    );
}

#[tokio::test]
async fn a_changed_key_names_the_saved_key_too() {
    let fixture = Fixture::new("both", &format!("db {ED1}\n"));
    let prompter = ScriptedPrompter::answering(vec![]);
    let k = key(ED2);
    let result = check_with(
        &fixture.store,
        "db",
        22,
        &Presented::Key(&k),
        &as_dyn(&prompter),
    )
    .await;
    match result {
        Err(ConnectError::HostKeyChanged {
            fingerprint: offered,
            detail,
            ..
        }) => {
            assert_eq!(offered, fingerprint(ED2));
            assert_eq!(
                *detail,
                ChangedKey {
                    algorithm: "ssh-ed25519".into(),
                    saved_algorithm: "ssh-ed25519".into(),
                    saved_fingerprint: fingerprint(ED1),
                    replaceable: false,
                    shared: false,
                },
                "the saved line is in a file Tauminus never writes"
            );
        }
        other => panic!("expected HostKeyChanged, got {other:?}"),
    }
}

#[tokio::test]
async fn replacing_rewrites_only_the_hosts_own_lines() {
    let fixture = Fixture::new("replace", "");
    std::fs::create_dir_all(fixture.own().parent().unwrap()).unwrap();
    let web = own_line("web", 22, ED1);
    std::fs::write(
        fixture.own(),
        format!(
            "# kept\n{}\n{web}\n{}\n",
            own_line("db", 22, ED1),
            own_line("db", 22, EC1)
        ),
    )
    .unwrap();
    let new = key(ED2);

    replacing(
        &fixture.store,
        "db",
        22,
        &new,
        ("db", 22, &fingerprint(ED2)),
    )
    .await
    .unwrap();

    let written = std::fs::read_to_string(fixture.own()).unwrap();
    let lines: Vec<&str> = written.lines().collect();
    assert_eq!(&lines[..2], ["# kept", web.as_str()], "{written}");
    assert_eq!(
        lines.len(),
        3,
        "both old keys of db gave way to one: {written}"
    );
    let known = fixture.store.load().await.unwrap();
    assert!(matches!(known.verify("db", 22, &new), Verdict::Known(_)));
    assert!(
        matches!(known.verify("db", 22, &key(ED1)), Verdict::Changed { .. }),
        "the replaced key is no longer trusted"
    );
    assert!(matches!(
        known.verify("web", 22, &key(ED1)),
        Verdict::Known(_)
    ));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(fixture.own())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }
}

#[tokio::test]
async fn a_replacement_holds_only_for_the_key_and_host_the_user_saw() {
    let fixture = Fixture::new("pinned", "");
    std::fs::create_dir_all(fixture.own().parent().unwrap()).unwrap();
    let before = format!("{}\n", own_line("db", 2222, ED1));
    std::fs::write(fixture.own(), &before).unwrap();
    let presented = key(ED2);
    let approvals = [
        ("db", 2222, fingerprint(EC1)),
        ("other", 2222, fingerprint(ED2)),
        ("db", 22, fingerprint(ED2)),
    ];
    for (host, port, approved) in &approvals {
        let result = replacing(
            &fixture.store,
            "db",
            2222,
            &presented,
            (host, *port, approved),
        )
        .await;
        assert!(
            matches!(&result, Err(ConnectError::HostKeyChanged { detail, .. }) if detail.replaceable),
            "{host}:{port} {approved}: {result:?}"
        );
    }
    assert_eq!(std::fs::read_to_string(fixture.own()).unwrap(), before);
}

#[tokio::test]
async fn a_key_saved_outside_tauminus_is_never_replaced() {
    let fixture = Fixture::new("theirs", &format!("db {ED1}\n"));
    let result = replacing(
        &fixture.store,
        "db",
        22,
        &key(ED2),
        ("db", 22, &fingerprint(ED2)),
    )
    .await;
    assert!(
        matches!(&result, Err(ConnectError::HostKeyChanged { detail, .. }) if !detail.replaceable),
        "{result:?}"
    );
    assert!(!fixture.own().exists());
    assert_eq!(
        std::fs::read_to_string(fixture.dir.join("system_known_hosts")).unwrap(),
        format!("db {ED1}\n")
    );
}

#[tokio::test]
async fn a_shared_line_after_the_host_s_own_still_counts_as_shared() {
    // The first line that disagrees is the host's own; the next one pins
    // web too, and `ssh-keygen -R db` would drop both.
    let fixture = Fixture::new("own-then-shared", &format!("db {ED1}\ndb,web {ED1}\n"));
    let result = replacing(
        &fixture.store,
        "db",
        22,
        &key(ED2),
        ("db", 22, &fingerprint(ED2)),
    )
    .await;
    match &result {
        Err(ConnectError::HostKeyChanged {
            recorded, detail, ..
        }) => {
            assert!(recorded.ends_with("system_known_hosts:1"), "{recorded}");
            assert!(detail.shared && !detail.replaceable, "{detail:?}");
        }
        other => panic!("{other:?}"),
    }
    // The host's own line alone is not shared.
    let fixture = Fixture::new("own-alone", &format!("db {ED1}\nweb {ED1}\n"));
    let result = replacing(
        &fixture.store,
        "db",
        22,
        &key(ED2),
        ("db", 22, &fingerprint(ED2)),
    )
    .await;
    assert!(
        matches!(&result, Err(ConnectError::HostKeyChanged { detail, .. }) if !detail.shared),
        "{result:?}"
    );
}

#[tokio::test]
async fn a_shared_line_tauminus_cannot_read_still_counts_as_shared() {
    // The shared line's comment is not UTF-8, so the reader skips it, but
    // `ssh-keygen -R db` reads only its host field and drops it, and web's
    // pin with it.
    let fixture = Fixture::new("own-then-unreadable-shared", "");
    let system = fixture.dir.join("system_known_hosts");
    let contents = [
        format!(
            "db {ED1}
"
        )
        .as_bytes(),
        format!("db,web {ED1} ").as_bytes(),
        b"\xff\xfe old comment\n",
    ]
    .concat();
    std::fs::write(&system, &contents).unwrap();
    let result = replacing(
        &fixture.store,
        "db",
        22,
        &key(ED2),
        ("db", 22, &fingerprint(ED2)),
    )
    .await;
    match &result {
        Err(ConnectError::HostKeyChanged {
            recorded, detail, ..
        }) => {
            assert!(recorded.ends_with("system_known_hosts:1"), "{recorded}");
            assert!(detail.shared && !detail.replaceable, "{detail:?}");
        }
        other => panic!("{other:?}"),
    }

    // The same line in Tauminus's own file: replacing db's line would leave
    // it, so the key is not replaced there either.
    let fixture = Fixture::new("own-file-unreadable-shared", "");
    std::fs::create_dir_all(fixture.own().parent().unwrap()).unwrap();
    std::fs::write(fixture.own(), &contents).unwrap();
    let result = replacing(
        &fixture.store,
        "db",
        22,
        &key(ED2),
        ("db", 22, &fingerprint(ED2)),
    )
    .await;
    assert!(
        matches!(&result, Err(ConnectError::HostKeyChanged { detail, .. })
            if detail.shared && !detail.replaceable),
        "{result:?}"
    );
    assert_eq!(std::fs::read(fixture.own()).unwrap(), contents);
}

#[tokio::test]
async fn a_file_that_cannot_be_read_again_counts_as_shared() {
    let fixture = Fixture::new("gone-before-check", "");
    std::fs::create_dir_all(fixture.own().parent().unwrap()).unwrap();
    std::fs::write(fixture.own(), format!("{}\n", own_line("db", 22, ED1))).unwrap();
    let known = fixture.store.load().await.unwrap();
    // Gone between the read and the check: what its lines pin is not known.
    std::fs::remove_file(fixture.own()).unwrap();
    let replace = KeyReplacement {
        host: "db".to_owned(),
        port: 22,
        fingerprint: fingerprint(ED2),
    };
    let prompter: Arc<dyn Prompter> = ScriptedPrompter::answering(vec![]);
    let result = fixture
        .store
        .check(
            &known,
            "db",
            22,
            &Presented::Key(&key(ED2)),
            &prompter,
            Some(&replace),
        )
        .await;
    assert!(
        matches!(&result, Err(ConnectError::HostKeyChanged { detail, .. })
            if detail.shared && !detail.replaceable),
        "{result:?}"
    );
    assert!(!fixture.own().exists());
}

#[tokio::test]
async fn a_line_shared_with_other_hosts_is_never_replaced() {
    let fixture = Fixture::new("shared", "");
    std::fs::create_dir_all(fixture.own().parent().unwrap()).unwrap();
    for shared in [format!("db,web {ED1}\n"), format!("d* {ED1}\n")] {
        std::fs::write(fixture.own(), &shared).unwrap();
        let result = replacing(
            &fixture.store,
            "db",
            22,
            &key(ED2),
            ("db", 22, &fingerprint(ED2)),
        )
        .await;
        assert!(
            matches!(&result, Err(ConnectError::HostKeyChanged { detail, .. })
                if !detail.replaceable && detail.shared),
            "{shared}: {result:?}"
        );
        assert_eq!(std::fs::read_to_string(fixture.own()).unwrap(), shared);
    }
}

#[tokio::test]
async fn revoked_key_is_refused_without_asking() {
    let fixture = Fixture::new("revoked", &format!("@revoked * {ED1}\n"));
    let prompter = ScriptedPrompter::answering(vec![Answer::TrustHostKey { remember: true }]);
    let k = key(ED1);
    let result = check_with(
        &fixture.store,
        "db",
        22,
        &Presented::Key(&k),
        &as_dyn(&prompter),
    )
    .await;
    assert!(matches!(result, Err(ConnectError::HostKeyRevoked { .. })));
    assert_eq!(prompter.asked(), Vec::<Prompt>::new());
}

#[tokio::test]
async fn a_key_of_another_type_is_refused_as_changed() {
    // OpenSSH treats it as HOST_CHANGED; a prompt here would let an
    // interceptor in just by offering a type that is not on record.
    let fixture = Fixture::new("other", &format!("db {EC1}\n"));
    let prompter = ScriptedPrompter::answering(vec![Answer::TrustHostKey { remember: true }]);
    let k = key(ED1);
    let result = check_with(
        &fixture.store,
        "db",
        22,
        &Presented::Key(&k),
        &as_dyn(&prompter),
    )
    .await;
    assert!(
        matches!(result, Err(ConnectError::HostKeyChanged { .. })),
        "{result:?}"
    );
    assert_eq!(prompter.asked(), Vec::<Prompt>::new());
}

#[tokio::test]
async fn a_plain_key_where_a_certificate_was_expected_is_flagged() {
    let fixture = Fixture::new("expected", &format!("@cert-authority db {EC1}\n"));
    let prompter = ScriptedPrompter::answering(vec![Answer::Cancel]);
    let k = key(ED1);
    let _ = check_with(
        &fixture.store,
        "db",
        22,
        &Presented::Key(&k),
        &as_dyn(&prompter),
    )
    .await;
    assert!(matches!(
        &prompter.asked()[..],
        [Prompt::UnknownHostKey {
            certificate_expected: true,
            ..
        }]
    ));
}

#[tokio::test]
async fn an_unreadable_file_fails_closed() {
    let fixture = Fixture::new("unreadable", "");
    // A directory where a file should be: reading it fails, and skipping it
    // would turn a changed key into a new one.
    std::fs::remove_file(fixture.dir.join("system_known_hosts")).unwrap();
    std::fs::create_dir(fixture.dir.join("system_known_hosts")).unwrap();
    let prompter = ScriptedPrompter::answering(vec![Answer::TrustHostKey { remember: true }]);
    let k = key(ED1);
    let result = check_with(
        &fixture.store,
        "db",
        22,
        &Presented::Key(&k),
        &as_dyn(&prompter),
    )
    .await;
    assert!(
        matches!(&result, Err(ConnectError::Io(e)) if e.to_string().contains("system_known_hosts")),
        "{result:?}"
    );
    assert_eq!(prompter.asked(), Vec::<Prompt>::new());
}

#[tokio::test]
async fn a_line_that_is_not_utf8_hides_only_itself() {
    let fixture = Fixture::new("latin1", "");
    let mut contents = b"# r\xe9seau\n".to_vec();
    contents.extend_from_slice(format!("db {ED1}\n").as_bytes());
    std::fs::write(fixture.dir.join("system_known_hosts"), contents).unwrap();
    let prompter = ScriptedPrompter::answering(vec![]);
    let k = key(ED2);
    let result = check_with(
        &fixture.store,
        "db",
        22,
        &Presented::Key(&k),
        &as_dyn(&prompter),
    )
    .await;
    assert!(
        matches!(result, Err(ConnectError::HostKeyChanged { .. })),
        "{result:?}"
    );
}

/// Host certificates signed with `ssh-keygen -s`. Skipped when ssh-keygen is
/// missing, except in CI.
mod certificates {
    use super::*;

    struct Certs {
        dir: PathBuf,
        ca_pub: String,
    }

    impl Certs {
        fn make(name: &str) -> Option<Self> {
            let dir =
                std::env::temp_dir().join(format!("tauminus-cert-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            for file in ["ca", "host"] {
                if !run(&dir, &["-q", "-t", "ed25519", "-N", "", "-f", file]) {
                    assert!(
                        std::env::var_os("CI").is_none(),
                        "ssh-keygen must be installed in CI"
                    );
                    return None;
                }
            }
            let ca_pub = std::fs::read_to_string(dir.join("ca.pub")).unwrap();
            Some(Self { dir, ca_pub })
        }

        /// Signs the host key; `extra` adds ssh-keygen flags.
        fn sign(&self, principals: &str, extra: &[&str]) -> Certificate {
            let _ = std::fs::remove_file(self.dir.join("host-cert.pub"));
            let mut args = vec!["-q", "-s", "ca", "-I", "test", "-n", principals];
            args.extend_from_slice(extra);
            args.push("host.pub");
            assert!(run(&self.dir, &args));
            Certificate::from_openssh(
                &std::fs::read_to_string(self.dir.join("host-cert.pub")).unwrap(),
            )
            .unwrap()
        }

        fn host_key(&self) -> PublicKey {
            PublicKey::from_openssh(&std::fs::read_to_string(self.dir.join("host.pub")).unwrap())
                .unwrap()
        }
    }

    impl Drop for Certs {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn run(dir: &Path, args: &[&str]) -> bool {
        std::process::Command::new("ssh-keygen")
            .args(args)
            .current_dir(dir)
            .stderr(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    async fn check(
        known: &str,
        host: &str,
        cert: &Certificate,
    ) -> (Result<(), ConnectError>, Vec<Prompt>) {
        let fixture = Fixture::new(&format!("cert-{host}"), known);
        let prompter = ScriptedPrompter::answering(vec![Answer::Cancel]);
        let result = check_with(
            &fixture.store,
            host,
            22,
            &Presented::Certificate(cert),
            &as_dyn(&prompter),
        )
        .await;
        (result, prompter.asked())
    }

    #[tokio::test]
    async fn valid_host_certificate_is_trusted_without_asking() {
        let Some(certs) = Certs::make("valid") else {
            return;
        };
        let cert = certs.sign("db.example.com", &["-h"]);
        let (result, asked) = check(
            &format!("@cert-authority *.example.com {}", certs.ca_pub),
            "db.example.com",
            &cert,
        )
        .await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(asked, Vec::<Prompt>::new());
    }

    #[tokio::test]
    async fn certificates_that_fail_a_check_fall_back_to_the_plain_key() {
        let Some(certs) = Certs::make("fallback") else {
            return;
        };
        let authority = format!("@cert-authority *.example.com {}", certs.ca_pub);
        let cases = [
            (
                "wrong principal",
                certs.sign("other.example.com", &["-h"]),
                authority.clone(),
            ),
            (
                "user certificate",
                certs.sign("db.example.com", &[]),
                authority.clone(),
            ),
            (
                "expired",
                certs.sign("db.example.com", &["-h", "-V", "20200101:20200102"]),
                authority.clone(),
            ),
            (
                "no authority for host",
                certs.sign("db.example.com", &["-h"]),
                format!("@cert-authority *.other.net {}", certs.ca_pub),
            ),
        ];
        for (label, cert, known) in cases {
            let (result, asked) = check(&known, "db.example.com", &cert).await;
            assert!(
                matches!(result, Err(ConnectError::HostKeyRejected { .. })),
                "{label}: {result:?}"
            );
            assert_eq!(
                asked.len(),
                1,
                "{label}: falls back to asking about the plain key"
            );
        }
    }

    #[tokio::test]
    async fn a_revoked_authority_or_certified_key_refuses_without_asking() {
        let Some(certs) = Certs::make("revoked") else {
            return;
        };
        let authority = format!("@cert-authority *.example.com {}", certs.ca_pub);
        let host_key = certs.host_key().to_openssh().unwrap();
        let cert = certs.sign("db.example.com", &["-h"]);
        for (label, known) in [
            (
                "authority",
                format!("{authority}\n@revoked * {}", certs.ca_pub),
            ),
            (
                "certified key",
                format!("{authority}\n@revoked * {host_key}"),
            ),
        ] {
            let (result, asked) = check(&known, "db.example.com", &cert).await;
            assert!(
                matches!(result, Err(ConnectError::HostKeyRevoked { .. })),
                "{label}: {result:?}"
            );
            assert_eq!(asked, Vec::<Prompt>::new(), "{label}");
        }
    }

    #[tokio::test]
    async fn fallback_uses_the_certified_key_on_record() {
        let Some(certs) = Certs::make("recorded") else {
            return;
        };
        let cert = certs.sign("other.example.com", &["-h"]);
        let recorded = certs.host_key().to_openssh().unwrap();
        let (result, asked) = check(
            &format!("db.example.com {recorded}"),
            "db.example.com",
            &cert,
        )
        .await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(asked, Vec::<Prompt>::new());
    }
}

#[tokio::test]
async fn replacing_leaves_an_unrelated_line_that_is_not_utf8_as_it_was_and_ignored() {
    let fixture = Fixture::new("replace-bytes", "");
    std::fs::create_dir_all(fixture.own().parent().unwrap()).unwrap();
    // A key for web whose comment is not UTF-8: the reader skips the line,
    // so web's key is not trusted. Mending the bytes would trust it.
    let mut broken = format!("web {ED1} ").into_bytes();
    broken.extend_from_slice(b"\xc3\x28\n");
    let contents = [
        broken.as_slice(),
        format!("{}\n", own_line("db", 22, ED1)).as_bytes(),
    ]
    .concat();
    std::fs::write(fixture.own(), &contents).unwrap();
    let before = fixture.store.load().await.unwrap();
    assert!(!matches!(
        before.verify("web", 22, &key(ED1)),
        Verdict::Known(_)
    ));

    replacing(
        &fixture.store,
        "db",
        22,
        &key(ED2),
        ("db", 22, &fingerprint(ED2)),
    )
    .await
    .unwrap();

    let written = std::fs::read(fixture.own()).unwrap();
    assert!(written.starts_with(&broken), "{written:?}");
    let after = fixture.store.load().await.unwrap();
    assert!(
        !matches!(after.verify("web", 22, &key(ED1)), Verdict::Known(_)),
        "the skipped line is still skipped"
    );
    assert!(matches!(
        after.verify("db", 22, &key(ED2)),
        Verdict::Known(_)
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn a_new_known_hosts_never_follows_a_link_laid_at_its_name() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new("replace-link", "");
    let path = fixture.own();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "old\n").unwrap();
    let elsewhere = fixture.dir.join("elsewhere");
    std::fs::write(&elsewhere, "not yours\n").unwrap();
    let laid = path.with_file_name(".known_hosts.laid.tmp");
    std::os::unix::fs::symlink(&elsewhere, &laid).unwrap();
    // A file left at a name, open to everyone, is not reused either.
    let left = path.with_file_name(".known_hosts.left.tmp");
    std::fs::write(&left, "left\n").unwrap();
    std::fs::set_permissions(&left, std::fs::Permissions::from_mode(0o666)).unwrap();
    let fresh = path.with_file_name(".known_hosts.fresh.tmp");

    replace_file(
        &path,
        b"new\n",
        [laid.clone(), left.clone(), fresh.clone()].into_iter(),
    )
    .await
    .unwrap();

    assert_eq!(std::fs::read_to_string(&path).unwrap(), "new\n");
    assert_eq!(std::fs::read_to_string(&elsewhere).unwrap(), "not yours\n");
    assert!(
        std::fs::symlink_metadata(&laid)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(std::fs::read_to_string(&left).unwrap(), "left\n");
    assert!(!fresh.exists(), "the new file became known_hosts");
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
}

#[tokio::test]
async fn staging_names_are_hidden_siblings_that_differ() {
    let path = Path::new("/home/me/.local/share/tauminus/known_hosts");
    let names: Vec<_> = staging_names(path).collect();
    assert_eq!(names.len(), 16);
    assert!(names.iter().all(|n| n.parent() == path.parent()));
    assert!(names.iter().all(|n| {
        let name = n.file_name().unwrap().to_string_lossy();
        name.starts_with(".known_hosts.") && name.ends_with(".tmp")
    }));
    assert_ne!(names[0], names[1]);
}
