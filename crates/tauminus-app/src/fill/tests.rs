// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::sync::Mutex as StdMutex;
use std::time::Duration;

use tauminus_domain::{
    Endpoint, Host, HostId, HostName, IdentityId, Inventory, Label, SessionKind, SessionMeta,
    UserName,
};
use tokio::sync::mpsc;

use super::*;
use crate::SessionConfig;
use crate::ports::{
    BoxFuture, HostStore, OutputSink, SinkClosed, StoreError, TerminalEvent, TerminalInput,
    TerminalStream, Terminator,
};
use crate::vault::IdentityInput;
use crate::vault::tests::{secret, vault};

#[derive(Default)]
struct MemoryHosts(StdMutex<Option<Inventory>>);

impl HostStore for MemoryHosts {
    fn load(&self) -> BoxFuture<'_, Result<(Inventory, crate::ports::StoreVersion), StoreError>> {
        let inventory = self.0.lock().unwrap().clone().unwrap_or_default();
        Box::pin(async move { Ok((inventory, crate::ports::StoreVersion(None))) })
    }

    fn save<'a>(
        &'a self,
        inventory: &'a Inventory,
        _read: crate::ports::StoreVersion,
    ) -> BoxFuture<'a, Result<crate::ports::StoreVersion, StoreError>> {
        *self.0.lock().unwrap() = Some(inventory.clone());
        Box::pin(async { Ok(crate::ports::StoreVersion(None)) })
    }

    fn new_id(&self) -> String {
        "h".into()
    }
}

struct Quiet;

impl OutputSink for Quiet {
    fn send_output(&self, _batch: Vec<u8>) -> Result<(), SinkClosed> {
        Ok(())
    }

    fn send_exit(&self, _code: Option<u32>) {}
}

struct Nothing;

impl Terminator for Nothing {
    fn terminate(&self) {}
}

/// What a session was sent, in order: secrets as their text.
type Typed = Arc<StdMutex<Vec<String>>>;

fn session(
    sessions: &SessionManager,
    meta: SessionMeta,
) -> (SessionId, mpsc::Sender<TerminalEvent>, Typed) {
    let meta_is_agent = meta.agent;
    let (events_tx, events) = mpsc::channel(64);
    let (input, mut input_rx) = mpsc::channel::<TerminalInput>(64);
    let typed: Typed = Arc::default();
    let seen = Arc::clone(&typed);
    tokio::spawn(async move {
        while let Some(message) = input_rx.recv().await {
            if let Some((TerminalInput::Secret(secret), _delivery)) = message.at_writer() {
                seen.lock().unwrap().push(secret.to_string());
            }
        }
    });
    let id = sessions.attach(
        sessions.reserve().unwrap(),
        TerminalStream {
            input,
            events,
            terminator: Box::new(Nothing),
        },
        Quiet,
        meta,
    );
    // An agent's session holds its output until its screen model's tap is in
    // (or `AGENT_TAP_WAIT` passes), as production does: the tap is put on the
    // session the way the agent enrolment does, so the output arrives at once and
    // the hold itself is left as it is.
    if meta_is_agent {
        sessions
            .set_tap(id, crate::TapKind::Agent, Some(Arc::new(NoTap)))
            .unwrap();
    }
    (id, events_tx, typed)
}

/// A screen model's tap that keeps nothing: the session only needs one in.
struct NoTap;

impl crate::ports::OutputTap for NoTap {
    fn output(&self, _bytes: &[u8]) {}
    fn resize(&self, _size: tauminus_domain::TerminalSize) {}
    fn end(&self) {}
}

struct World {
    fill: Fill,
    sessions: Arc<SessionManager>,
    vault: Arc<Vault>,
    hosts: Arc<HostBook>,
    host: HostId,
    identity: IdentityId,
}

/// A host `db.example.com` whose login identity `deploy` holds `password`
/// (or none).
async fn world(password: Option<&str>) -> World {
    let (_, vault) = vault();
    vault.create(secret("correct horse")).await.unwrap();
    let identity = vault
        .save_identity(IdentityInput {
            name: "deploy".into(),
            user: Some("deploy".into()),
            password: password.map(secret),
            ..IdentityInput::default()
        })
        .await
        .unwrap();
    let identity = IdentityId::parse(&identity).unwrap();
    let hosts = Arc::new(
        HostBook::open(Arc::new(MemoryHosts::default()) as Arc<dyn HostStore>)
            .await
            .unwrap(),
    );
    let host = HostId::parse("db").unwrap();
    let mut saved = Host::new(
        host.clone(),
        Label::parse("db").unwrap(),
        HostName::parse("db.example.com").unwrap(),
    );
    saved.settings.identity = Some(identity.clone());
    hosts.edit(|i| i.put_host(saved)).await.unwrap();
    let sessions = Arc::new(SessionManager::new(SessionConfig::default()));
    World {
        fill: Fill::new(
            Arc::clone(&sessions),
            Arc::clone(&hosts),
            Arc::clone(&vault),
        ),
        sessions,
        vault,
        hosts,
        host,
        identity,
    }
}

/// A fill for the sessions of `sessions`, over a host `db` whose login
/// identity holds a password: what a real attach would be offered to type.
pub(crate) async fn fill_over(sessions: Arc<SessionManager>) -> Fill {
    let (_, vault) = vault();
    vault.create(secret("correct horse")).await.unwrap();
    let identity = vault
        .save_identity(IdentityInput {
            name: "deploy".into(),
            user: Some("deploy".into()),
            password: Some(secret("s3cret")),
            ..IdentityInput::default()
        })
        .await
        .unwrap();
    let hosts = Arc::new(
        HostBook::open(Arc::new(MemoryHosts::default()) as Arc<dyn HostStore>)
            .await
            .unwrap(),
    );
    let mut saved = Host::new(
        HostId::parse("db").unwrap(),
        Label::parse("db").unwrap(),
        HostName::parse("db.example").unwrap(),
    );
    saved.settings.identity = Some(IdentityId::parse(&identity).unwrap());
    hosts.edit(|i| i.put_host(saved)).await.unwrap();
    Fill::new(sessions, hosts, vault)
}

impl World {
    /// The session meta a saved host's session gets: as it logged in.
    fn saved(&self, kind: SessionKind) -> SessionMeta {
        SessionMeta {
            kind,
            host: Some(SavedHost {
                id: self.host.clone(),
                identity: Some(self.identity.clone()),
                login: Endpoint::new(
                    UserName::parse("deploy").unwrap(),
                    HostName::parse("db.example.com").unwrap(),
                    22,
                )
                .unwrap(),
            }),
            transfers: false,
            agent: false,
            tmux_client: false,
            software_flow: false,
        }
    }
}

/// Sends `text` as output and waits for the session to have it.
async fn show(
    world: &World,
    id: SessionId,
    events: &mpsc::Sender<TerminalEvent>,
    text: &str,
) -> u64 {
    let before = world.sessions.received(id).unwrap();
    events
        .send(TerminalEvent::Output(text.as_bytes().to_vec()))
        .await
        .unwrap();
    let want = before + text.len() as u64;
    for _ in 0..200 {
        if world.sessions.received(id).unwrap() == want {
            return want;
        }
        settle().await;
    }
    panic!("output never arrived");
}

async fn settle() {
    tokio::time::sleep(Duration::from_millis(10)).await;
}

#[tokio::test]
async fn types_the_host_s_own_login_password_at_its_prompt_without_enter() {
    let world = world(Some("s3cret")).await;
    let (id, events, typed) = session(&world.sessions, world.saved(SessionKind::Ssh));
    // No prompt yet: nothing offered, nothing typed.
    assert!(matches!(
        world.fill.offer(id).await,
        Err(FillError::NoPrompt)
    ));
    let seen = show(
        &world,
        id,
        &events,
        "$ sudo ls\r\n[sudo] password for deploy: ",
    )
    .await;
    assert_eq!(
        world.fill.offer(id).await.unwrap(),
        Offer {
            identity: Some("deploy".into()),
            login: "deploy@db.example.com".into(),
        }
    );
    world.fill.type_password(id, seen).await.unwrap();
    // Once per prompt.
    assert!(matches!(
        world.fill.type_password(id, seen).await,
        Err(FillError::Stale)
    ));
    settle().await;
    assert_eq!(typed.lock().unwrap().as_slice(), ["s3cret"]);
}

#[tokio::test]
async fn a_prompt_that_names_another_user_or_machine_gets_nothing() {
    let world = world(Some("s3cret")).await;
    let (id, events, typed) = session(&world.sessions, world.saved(SessionKind::Ssh));
    for prompt in [
        "[sudo] password for root: ",
        "\r\ndeploy@other.example's password: ",
        "\r\n(deploy@other.example) Password: ",
        "\r\nPassword: ",
        "\r\nEnter passphrase for key 'id_ed25519': ",
    ] {
        let seen = show(&world, id, &events, prompt).await;
        assert!(
            matches!(world.fill.offer(id).await, Err(FillError::NoPrompt)),
            "{prompt:?}"
        );
        assert!(matches!(
            world.fill.type_password(id, seen).await,
            Err(FillError::NoPrompt)
        ));
    }
    settle().await;
    assert!(typed.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_agent_pane_is_offered_nothing_even_at_its_host_s_own_prompt() {
    let world = world(Some("s3cret")).await;
    let meta = SessionMeta {
        agent: true,
        ..world.saved(SessionKind::Ssh)
    };
    let (id, events, typed) = session(&world.sessions, meta);
    let seen = show(&world, id, &events, "[sudo] password for deploy: ").await;
    assert!(matches!(
        world.fill.offer(id).await,
        Err(FillError::AgentPane)
    ));
    assert!(matches!(
        world.fill.type_password(id, seen).await,
        Err(FillError::AgentPane)
    ));
    settle().await;
    assert!(typed.lock().unwrap().is_empty());
}

/// tmux's own client on a PTY shows whichever pane is active, and the bytes
/// written go to that pane when they arrive: a pane an agent runs in may have
/// been moved in after the attach, so the attach's classification cannot be
/// trusted and no write can be bound to a pane. Nothing is offered or typed,
/// at the host's own prompt, whatever the session's flags say.
#[tokio::test]
async fn a_tmux_client_is_offered_nothing_even_at_its_host_s_own_prompt() {
    let world = world(Some("s3cret")).await;
    let meta = SessionMeta {
        tmux_client: true,
        ..world.saved(SessionKind::Ssh)
    };
    let (id, events, typed) = session(&world.sessions, meta);
    let seen = show(&world, id, &events, "[sudo] password for deploy: ").await;
    assert!(matches!(
        world.fill.offer(id).await,
        Err(FillError::TmuxClient)
    ));
    assert!(matches!(
        world.fill.type_password(id, seen).await,
        Err(FillError::TmuxClient)
    ));
    settle().await;
    assert!(typed.lock().unwrap().is_empty());
}

#[tokio::test]
async fn nothing_goes_to_a_session_that_is_not_a_saved_host_s_or_runs_telnet() {
    let world = world(Some("s3cret")).await;
    let (local, events, typed) = session(&world.sessions, SessionMeta::local());
    let seen = show(&world, local, &events, "[sudo] password for deploy: ").await;
    assert!(matches!(
        world.fill.offer(local).await,
        Err(FillError::NoHost)
    ));
    assert!(matches!(
        world.fill.type_password(local, seen).await,
        Err(FillError::NoHost)
    ));
    let (telnet, events, _) = session(&world.sessions, world.saved(SessionKind::Telnet));
    let seen = show(&world, telnet, &events, "[sudo] password for deploy: ").await;
    assert!(matches!(
        world.fill.type_password(telnet, seen).await,
        Err(FillError::Telnet)
    ));
    settle().await;
    assert!(typed.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_edited_host_does_not_send_its_password_to_a_session_opened_before() {
    let world = world(Some("s3cret")).await;
    let (id, events, typed) = session(&world.sessions, world.saved(SessionKind::Ssh));
    let seen = show(&world, id, &events, "[sudo] password for deploy: ").await;
    // The host now points somewhere else; this session is still on the old server.
    world
        .hosts
        .edit(|i| {
            let mut host = i.host(&world.host).unwrap().clone();
            host.address = HostName::parse("new.example.com").unwrap();
            i.put_host(host)
        })
        .await
        .unwrap();
    assert!(matches!(
        world.fill.offer(id).await,
        Err(FillError::Changed)
    ));
    assert!(matches!(
        world.fill.type_password(id, seen).await,
        Err(FillError::Changed)
    ));
    settle().await;
    assert!(typed.lock().unwrap().is_empty());
}

#[tokio::test]
async fn output_the_view_has_not_seen_stops_it() {
    let world = world(Some("s3cret")).await;
    let (id, events, typed) = session(&world.sessions, world.saved(SessionKind::Ssh));
    let seen = show(&world, id, &events, "[sudo] password for deploy: ").await;
    assert!(matches!(
        world.fill.type_password(id, seen - 4).await,
        Err(FillError::Stale)
    ));
    world.fill.type_password(id, seen).await.unwrap();
    settle().await;
    assert_eq!(typed.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_locked_vault_offers_without_a_name_types_nothing_and_stays_idle() {
    let world = world(Some("s3cret")).await;
    let (id, events, typed) = session(&world.sessions, world.saved(SessionKind::Ssh));
    let seen = show(&world, id, &events, "[sudo] password for deploy: ").await;
    world.vault.lock().await;
    assert_eq!(world.fill.offer(id).await.unwrap().identity, None);
    assert!(matches!(
        world.fill.type_password(id, seen).await,
        Err(FillError::Vault(VaultError::Locked))
    ));
    settle().await;
    assert!(typed.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_offer_does_not_count_as_use_of_the_vault() {
    let world = world(Some("s3cret")).await;
    let (id, events, _) = session(&world.sessions, world.saved(SessionKind::Ssh));
    show(&world, id, &events, "[sudo] password for deploy: ").await;
    crate::vault::tests::age(&world.vault).await;
    world.fill.offer(id).await.unwrap();
    // Idle as long as it was: the next look finds it locked.
    assert_eq!(world.vault.identities().await, Err(VaultError::Locked));
}

#[tokio::test]
async fn an_identity_without_a_password_is_not_offered() {
    let world = world(None).await;
    let (id, events, _typed) = session(&world.sessions, world.saved(SessionKind::Mosh));
    let seen = show(&world, id, &events, "[sudo] password for deploy: ").await;
    assert!(matches!(
        world.fill.offer(id).await,
        Err(FillError::NoPassword)
    ));
    assert!(matches!(
        world.fill.type_password(id, seen).await,
        Err(FillError::NoPassword)
    ));
}

#[tokio::test]
async fn a_host_another_device_changed_gets_no_password_until_reviewed() {
    let world = world(Some("s3cret")).await;
    let notes = Arc::new(crate::fakes::FakeTrustStore::default());
    let mut held = crate::trust::Approvals::new();
    held.insert(crate::trust::Subject::Host(world.host.clone()), None);
    let (_, read) = crate::ports::TrustStore::load(&*notes).await.unwrap();
    crate::ports::TrustStore::save(&*notes, &held, read)
        .await
        .unwrap();
    let trust = Arc::new(crate::trust::Trust::open(notes).await.unwrap());
    let fill = Fill::new(
        Arc::clone(&world.sessions),
        Arc::clone(&world.hosts),
        Arc::clone(&world.vault),
    )
    .with_trust(trust, None);
    let (id, events, typed) = session(&world.sessions, world.saved(SessionKind::Ssh));
    let seen = show(&world, id, &events, "[sudo] password for deploy: ").await;
    assert!(matches!(
        fill.type_password(id, seen).await,
        Err(FillError::Trust(crate::trust::TrustError::NeedsReview(_)))
    ));
    settle().await;
    assert!(typed.lock().unwrap().is_empty());
}

/// A password manager that counts its asks.
struct Manager(std::sync::Mutex<usize>);

impl crate::vault::SecretSource for Manager {
    fn fetch<'a>(
        &'a self,
        _reference: &'a tauminus_domain::SecretRef,
        _slot: SecretSlot,
    ) -> BoxFuture<'a, Result<crate::ports::Secret, SecretError>> {
        *self.0.lock().unwrap() += 1;
        Box::pin(async { Ok(secret("from-the-manager")) })
    }
}

/// `world`, with the identity's password in a password manager.
async fn referenced_world() -> (World, Arc<Manager>) {
    let world = world(None).await;
    let manager = Arc::new(Manager(std::sync::Mutex::new(0)));
    world
        .vault
        .set_secret_source(Arc::clone(&manager) as Arc<dyn crate::vault::SecretSource>);
    world
        .vault
        .save_identity(IdentityInput {
            id: Some(world.identity.as_str().to_owned()),
            name: "deploy".into(),
            user: Some("deploy".into()),
            references: Some(crate::vault::SecretRefs {
                password: Some(tauminus_domain::SecretRef::OnePassword {
                    reference: "op://Ops/db/password".into(),
                }),
                ..crate::vault::SecretRefs::default()
            }),
            ..IdentityInput::default()
        })
        .await
        .unwrap();
    (world, manager)
}

#[tokio::test]
async fn a_password_manager_is_asked_only_once_a_fill_is_allowed() {
    let (world, manager) = referenced_world().await;
    let (id, events, typed) = session(&world.sessions, world.saved(SessionKind::Ssh));
    let seen = show(&world, id, &events, "[sudo] password for deploy: ").await;
    // Offered by name; offering asks nothing of the manager.
    assert_eq!(
        world.fill.offer(id).await.unwrap().identity.as_deref(),
        Some("deploy")
    );
    assert_eq!(*manager.0.lock().unwrap(), 0);
    world.fill.type_password(id, seen).await.unwrap();
    settle().await;
    assert_eq!(typed.lock().unwrap().as_slice(), ["from-the-manager"]);
    assert_eq!(*manager.0.lock().unwrap(), 1);
}

#[tokio::test]
async fn a_host_held_for_review_never_asks_the_password_manager() {
    let (world, manager) = referenced_world().await;
    let notes = Arc::new(crate::fakes::FakeTrustStore::default());
    let mut held = crate::trust::Approvals::new();
    held.insert(crate::trust::Subject::Host(world.host.clone()), None);
    let (_, read) = crate::ports::TrustStore::load(&*notes).await.unwrap();
    crate::ports::TrustStore::save(&*notes, &held, read)
        .await
        .unwrap();
    let trust = Arc::new(crate::trust::Trust::open(notes).await.unwrap());
    let fill = Fill::new(
        Arc::clone(&world.sessions),
        Arc::clone(&world.hosts),
        Arc::clone(&world.vault),
    )
    .with_trust(trust, None);
    let (id, events, typed) = session(&world.sessions, world.saved(SessionKind::Ssh));
    let seen = show(&world, id, &events, "[sudo] password for deploy: ").await;
    assert!(matches!(
        fill.type_password(id, seen).await,
        Err(FillError::Trust(crate::trust::TrustError::NeedsReview(_)))
    ));
    assert_eq!(*manager.0.lock().unwrap(), 0);
    settle().await;
    assert!(typed.lock().unwrap().is_empty());
}
