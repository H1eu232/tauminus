// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;

/// A vault in memory with one password. Shared with the history's tests.
#[derive(Default)]
pub(crate) struct Memory {
    password: StdMutex<Option<String>>,
    identities: Arc<StdMutex<Vec<Identity>>>,
    keychain: StdMutex<bool>,
    /// The keychain slot asks for the presence check, as its kind does in
    /// the file: asked for the other kind, it opens nothing.
    presence: StdMutex<bool>,
    next: AtomicUsize,
    /// Saves fail with this, as on a full disk or another window's write.
    failing: StdMutex<Option<VaultError>>,
    history: Arc<StdMutex<Option<HistoryKeys>>>,
    recordings: Arc<StdMutex<Option<[u8; 32]>>>,
    sync: Arc<StdMutex<Option<SyncSetup>>>,
    review: Arc<StdMutex<Option<[u8; 32]>>>,
}

struct MemoryOpen {
    owner: Arc<Memory>,
    identities: Vec<Identity>,
}

impl VaultBackend for Arc<Memory> {
    fn exists(&self) -> bool {
        self.password.lock().unwrap().is_some()
    }

    fn create(&self, password: &Secret) -> Result<Box<dyn OpenVault>, VaultError> {
        let mut slot = self.password.lock().unwrap();
        if slot.is_some() {
            return Err(VaultError::Exists);
        }
        *slot = Some(password.as_str().to_owned());
        Ok(Box::new(MemoryOpen {
            owner: Arc::clone(self),
            identities: Vec::new(),
        }))
    }

    fn unlock(&self, password: &Secret) -> Result<Box<dyn OpenVault>, VaultError> {
        match self.password.lock().unwrap().as_deref() {
            None => Err(VaultError::Missing),
            Some(p) if p == password.as_str() => Ok(Box::new(MemoryOpen {
                owner: Arc::clone(self),
                identities: self.identities.lock().unwrap().clone(),
            })),
            Some(_) => Err(VaultError::WrongKey),
        }
    }

    fn unlock_with_keychain(&self, presence: bool) -> Result<Box<dyn OpenVault>, VaultError> {
        if !*self.keychain.lock().unwrap() {
            return Err(VaultError::KeychainUnavailable("off".into()));
        }
        if *self.presence.lock().unwrap() != presence {
            return Err(VaultError::WrongKey);
        }
        Ok(Box::new(MemoryOpen {
            owner: Arc::clone(self),
            identities: self.identities.lock().unwrap().clone(),
        }))
    }

    fn keychain(&self) -> KeychainState {
        if *self.keychain.lock().unwrap() {
            KeychainState::On {
                presence: *self.presence.lock().unwrap(),
            }
        } else {
            KeychainState::Off
        }
    }

    fn history_public(&self) -> Option<[u8; 32]> {
        self.history.lock().unwrap().as_ref().map(|k| k.public)
    }

    fn recordings_public(&self) -> Option<[u8; 32]> {
        *self.recordings.lock().unwrap()
    }

    fn new_id(&self) -> String {
        format!("id{}", self.next.fetch_add(1, Ordering::Relaxed))
    }
}

impl OpenVault for MemoryOpen {
    fn identities(&self) -> Result<Vec<Identity>, VaultError> {
        Ok(self.identities.clone())
    }

    fn identity(&self, id: &str) -> Result<Option<Identity>, VaultError> {
        Ok(self.identities.iter().find(|i| i.id == id).cloned())
    }

    fn identity_count(&self) -> usize {
        self.identities.len()
    }

    fn put_identity(&mut self, identity: &Identity) -> Result<(), VaultError> {
        self.identities.retain(|i| i.id != identity.id);
        self.identities.push(identity.clone());
        Ok(())
    }

    fn remove_identity(&mut self, id: &str) -> bool {
        let before = self.identities.len();
        self.identities.retain(|i| i.id != id);
        self.identities.len() < before
    }

    fn change_password(&mut self, password: &Secret) -> Result<(), VaultError> {
        *self.owner.password.lock().unwrap() = Some(password.as_str().to_owned());
        Ok(())
    }

    fn set_keychain(&mut self, on: bool) -> Result<(), VaultError> {
        *self.owner.keychain.lock().unwrap() = on;
        *self.owner.presence.lock().unwrap() = false;
        Ok(())
    }

    fn set_presence(&mut self, on: bool) -> Result<(), VaultError> {
        if !*self.owner.keychain.lock().unwrap() {
            return Err(VaultError::Invalid("keychain off".into()));
        }
        *self.owner.presence.lock().unwrap() = on;
        Ok(())
    }

    fn history_keys(&mut self) -> Result<(HistoryKeys, bool), VaultError> {
        let mut slot = self.owner.history.lock().unwrap();
        if let Some(keys) = slot.as_ref() {
            return Ok((keys.clone(), false));
        }
        let keys = HistoryKeys {
            database: Zeroizing::new([1; 32]),
            sealing: Zeroizing::new([2; 32]),
            public: [3; 32],
            previous: Vec::new(),
        };
        *slot = Some(keys.clone());
        Ok((keys, true))
    }

    fn forget_previous_history_keys(&mut self, _known: &[PreviousHistoryKeys]) -> bool {
        false
    }

    fn recording_keys(&mut self) -> Result<(RecordingKeys, bool), VaultError> {
        let mut slot = self.owner.recordings.lock().unwrap();
        let made = slot.is_none();
        let public = *slot.get_or_insert([4; 32]);
        Ok((
            RecordingKeys {
                secret: Zeroizing::new([6; 32]),
                public,
            },
            made,
        ))
    }

    fn review_key(&mut self) -> Result<(Zeroizing<[u8; 32]>, bool), VaultError> {
        let mut slot = self.owner.review.lock().unwrap();
        let made = slot.is_none();
        Ok((Zeroizing::new(*slot.get_or_insert([9; 32])), made))
    }

    fn sync_setup(&self) -> Result<Option<SyncSetup>, VaultError> {
        Ok(self.owner.sync.lock().unwrap().clone())
    }

    fn set_sync_setup(&mut self, setup: Option<&SyncSetup>) -> Result<(), VaultError> {
        self.owner.sync.lock().unwrap().clone_from(&setup.cloned());
        Ok(())
    }

    fn save(&mut self) -> Result<(), VaultError> {
        if let Some(error) = self.owner.failing.lock().unwrap().clone() {
            return Err(error);
        }
        self.owner
            .identities
            .lock()
            .unwrap()
            .clone_from(&self.identities);
        Ok(())
    }
}

pub(crate) fn secret(text: &str) -> Secret {
    Secret::new(text.to_owned())
}

/// Makes the open vault look unused for an hour, as after a suspend, with
/// the idle tick not run yet.
pub(crate) async fn age(vault: &Vault) {
    if let Some(open) = vault.state.lock().await.open.as_mut() {
        open.used = Used {
            monotonic: Instant::now(),
            wall: std::time::SystemTime::now() - Duration::from_hours(1),
        };
    }
}

pub(crate) fn vault() -> (Arc<Memory>, Arc<Vault>) {
    let memory = Arc::new(Memory::default());
    let vault = Vault::new(Arc::new(Arc::clone(&memory)), DEFAULT_IDLE);
    (memory, vault)
}

fn input(name: &str) -> IdentityInput {
    IdentityInput {
        name: name.into(),
        ..IdentityInput::default()
    }
}

#[tokio::test]
async fn a_locked_vault_gives_nothing_out() {
    let (_, vault) = vault();
    assert_eq!(vault.identities().await, Err(VaultError::Locked));
    assert_eq!(
        vault.unlock(secret("whatever1")).await,
        Err(VaultError::Missing)
    );
    vault.create(secret("correct horse")).await.unwrap();
    let id = vault.save_identity(input("prod")).await.unwrap();
    vault.lock().await;
    assert!(!vault.status().await.unlocked);
    assert_eq!(
        vault.credentials(&id).await.unwrap_err(),
        VaultError::Locked
    );
    assert_eq!(
        vault.unlock(secret("correct horse!")).await,
        Err(VaultError::WrongKey)
    );
    vault.unlock(secret("correct horse")).await.unwrap();
    assert_eq!(vault.identities().await.unwrap().len(), 1);
}

#[tokio::test]
async fn short_master_passwords_are_refused() {
    let (_, vault) = vault();
    assert!(matches!(
        vault.create(secret("short")).await,
        Err(VaultError::Invalid(_))
    ));
    assert!(!vault.status().await.exists);
}

#[tokio::test]
async fn secrets_are_write_only_and_kept_unless_replaced() {
    let (_, vault) = vault();
    vault.create(secret("correct horse")).await.unwrap();
    let id = vault
        .save_identity(IdentityInput {
            user: Some("deploy".into()),
            password: Some(secret("hunter2")),
            private_key: Some(secret("-----BEGIN OPENSSH PRIVATE KEY-----")),
            public_key: Some("ssh-ed25519 AAAA deploy".into()),
            ..input("Deploy")
        })
        .await
        .unwrap();
    let summary = &vault.identities().await.unwrap()[0];
    assert_eq!(
        summary,
        &IdentitySummary {
            id: id.clone(),
            name: "Deploy".into(),
            user: Some("deploy".into()),
            has_password: true,
            has_key: true,
            public_key: Some("ssh-ed25519 AAAA deploy".into()),
            sync: false,
            references: SecretRefs::default(),
        }
    );
    // An edit that leaves secrets out keeps them.
    vault
        .save_identity(IdentityInput {
            id: Some(id.clone()),
            user: Some("ops".into()),
            ..input("Ops")
        })
        .await
        .unwrap();
    let credentials = vault.credentials(&id).await.unwrap();
    assert_eq!(credentials.user.as_deref(), Some("ops"));
    assert_eq!(
        credentials.password.as_deref().map(String::as_str),
        Some("hunter2")
    );
    assert!(credentials.private_key.is_some());
    // An empty secret removes it.
    vault
        .save_identity(IdentityInput {
            id: Some(id.clone()),
            password: Some(secret("")),
            ..input("Ops")
        })
        .await
        .unwrap();
    assert!(vault.credentials(&id).await.unwrap().password.is_none());
    // Debug output shows no secret.
    assert!(!format!("{credentials:?}").contains("hunter2"));
}

#[tokio::test]
async fn identities_are_validated_and_deleted() {
    let (_, vault) = vault();
    vault.create(secret("correct horse")).await.unwrap();
    for bad in [
        input(""),
        input(&"x".repeat(129)),
        input("a\u{1b}b"),
        IdentityInput {
            id: Some("../x".into()),
            ..input("x")
        },
        IdentityInput {
            password: Some(secret(&"p".repeat(MAX_SECRET + 1))),
            ..input("x")
        },
    ] {
        assert!(matches!(
            vault.save_identity(bad).await,
            Err(VaultError::Invalid(_))
        ));
    }
    assert_eq!(
        vault.delete_identity("nope".into()).await,
        Err(VaultError::NoSuchIdentity("nope".into()))
    );
    let id = vault.save_identity(input("a")).await.unwrap();
    vault.delete_identity(id).await.unwrap();
    assert_eq!(vault.identities().await.unwrap(), []);
}

#[tokio::test(start_paused = true)]
async fn it_locks_itself_after_going_unused() {
    let (_, vault) = vault();
    vault.create(secret("correct horse")).await.unwrap();
    vault.set_idle(MIN_IDLE).await.unwrap();
    tokio::time::sleep(MIN_IDLE / 2).await;
    vault.touch().await;
    // Use resets the clock.
    tokio::time::sleep(MIN_IDLE / 2 + Duration::from_secs(5)).await;
    assert!(vault.status().await.unlocked);
    tokio::time::sleep(MIN_IDLE).await;
    assert!(!vault.status().await.unlocked);
    assert!(vault.set_idle(Duration::from_secs(1)).await.is_err());
}

#[tokio::test]
async fn changing_the_password_needs_the_current_one() {
    let (memory, vault) = vault();
    vault.create(secret("correct horse")).await.unwrap();
    assert_eq!(
        vault
            .change_password(secret("not it at all"), secret("battery staple"))
            .await,
        Err(VaultError::WrongKey)
    );
    vault
        .change_password(secret("correct horse"), secret("battery staple"))
        .await
        .unwrap();
    assert_eq!(
        memory.password.lock().unwrap().as_deref(),
        Some("battery staple")
    );
}

#[tokio::test]
async fn the_keychain_unlocks_once_turned_on() {
    let (_, vault) = vault();
    vault.create(secret("correct horse")).await.unwrap();
    assert_eq!(vault.status().await.keychain, KeychainState::Off);
    assert!(matches!(
        vault.set_keychain(true, None).await,
        Err(VaultError::Invalid(_))
    ));
    assert_eq!(
        vault.set_keychain(true, Some(secret("wrong one"))).await,
        Err(VaultError::WrongKey)
    );
    vault
        .set_keychain(true, Some(secret("correct horse")))
        .await
        .unwrap();
    vault.lock().await;
    vault.unlock_with_keychain().await.unwrap();
    assert_eq!(
        vault.status().await.keychain,
        KeychainState::On { presence: false }
    );
}

#[tokio::test]
async fn a_failed_save_locks_so_memory_never_holds_what_the_file_does_not() {
    for error in [VaultError::Conflict, VaultError::Io("disk full".into())] {
        let (memory, vault) = vault();
        vault.create(secret("correct horse")).await.unwrap();
        vault.save_identity(input("kept")).await.unwrap();
        *memory.failing.lock().unwrap() = Some(error.clone());
        assert_eq!(vault.save_identity(input("lost")).await, Err(error));
        assert!(!vault.status().await.unlocked);
        *memory.failing.lock().unwrap() = None;
        vault.unlock(secret("correct horse")).await.unwrap();
        let names: Vec<_> = vault
            .identities()
            .await
            .unwrap()
            .into_iter()
            .map(|i| i.name)
            .collect();
        assert_eq!(names, ["kept"]);
    }
}

#[tokio::test]
async fn a_refused_edit_keeps_the_vault_open() {
    let (_, vault) = vault();
    vault.create(secret("correct horse")).await.unwrap();
    let edit = IdentityInput {
        id: Some("missing".into()),
        ..input("x")
    };
    assert!(matches!(
        vault.save_identity(edit).await,
        Err(VaultError::NoSuchIdentity(_))
    ));
    assert!(vault.status().await.unlocked);
}

#[test]
fn time_asleep_counts_toward_the_idle_time() {
    // After a suspend the wall clock is ahead of the monotonic one.
    let slept = Used {
        monotonic: Instant::now(),
        wall: std::time::SystemTime::now() - Duration::from_hours(8),
    };
    assert!(slept.elapsed() >= Duration::from_hours(8));
    // A wall clock set back does not shorten the idle time.
    let set_back = Used {
        monotonic: Instant::now(),
        wall: std::time::SystemTime::now() + Duration::from_hours(1),
    };
    assert!(set_back.elapsed() < Duration::from_secs(1));
}

#[tokio::test]
async fn an_identity_user_must_be_one_ssh_accepts() {
    let (_, vault) = vault();
    vault.create(secret("correct horse")).await.unwrap();
    for user in ["a b", "x".repeat(300).as_str()] {
        let bad = IdentityInput {
            user: Some(user.into()),
            ..input("bad")
        };
        assert!(matches!(
            vault.save_identity(bad).await,
            Err(VaultError::Invalid(_))
        ));
    }
    let padded = IdentityInput {
        user: Some(" deploy ".into()),
        ..input("ok")
    };
    let id = vault.save_identity(padded).await.unwrap();
    assert_eq!(
        vault.credentials(&id).await.unwrap().user.as_deref(),
        Some("deploy")
    );
}

#[tokio::test]
async fn using_a_vault_past_its_idle_time_locks_it_instead_of_renewing() {
    let (_, vault) = vault();
    vault.create(secret("correct horse")).await.unwrap();
    // As after a suspend: the wall clock says an hour, the tick has not run.
    let asleep = || Used {
        monotonic: Instant::now(),
        wall: std::time::SystemTime::now() - Duration::from_hours(1),
    };
    vault.state.lock().await.open.as_mut().unwrap().used = asleep();
    vault.touch().await;
    assert!(!vault.status().await.unlocked);
    vault.unlock(secret("correct horse")).await.unwrap();
    vault.state.lock().await.open.as_mut().unwrap().used = asleep();
    assert_eq!(vault.identities().await, Err(VaultError::Locked));
}

#[tokio::test]
async fn a_save_refused_as_too_big_keeps_the_vault_open_and_unchanged() {
    let (memory, vault) = vault();
    vault.create(secret("correct horse")).await.unwrap();
    let id = vault.save_identity(input("kept")).await.unwrap();
    *memory.failing.lock().unwrap() =
        Some(VaultError::Invalid("the vault would be over 16 MiB".into()));
    assert!(matches!(
        vault.save_identity(input("new")).await,
        Err(VaultError::Invalid(_))
    ));
    let renamed = IdentityInput {
        id: Some(id.clone()),
        ..input("renamed")
    };
    assert!(vault.save_identity(renamed).await.is_err());
    assert!(vault.status().await.unlocked);
    let names: Vec<_> = vault
        .identities()
        .await
        .unwrap()
        .into_iter()
        .map(|i| i.name)
        .collect();
    assert_eq!(names, ["kept"]);
}

#[tokio::test]
async fn every_change_locks_when_its_save_fails() {
    for op in 0..3 {
        let (memory, vault) = vault();
        vault.create(secret("correct horse")).await.unwrap();
        let id = vault.save_identity(input("kept")).await.unwrap();
        *memory.failing.lock().unwrap() = Some(VaultError::Io("disk full".into()));
        let result = match op {
            0 => vault.delete_identity(id).await,
            1 => vault
                .change_password(secret("correct horse"), secret("battery staple"))
                .await
                .map(drop),
            _ => vault.set_keychain(false, None).await,
        };
        assert!(result.is_err(), "op {op}");
        assert!(!vault.status().await.unlocked, "op {op}");
    }
}

#[tokio::test]
async fn a_keychain_that_refuses_its_key_leaves_the_vault_open() {
    let (memory, vault) = vault();
    vault.create(secret("correct horse")).await.unwrap();
    *memory.failing.lock().unwrap() = Some(VaultError::KeychainUnavailable("locked".into()));
    assert!(matches!(
        vault
            .set_keychain(true, Some(secret("correct horse")))
            .await,
        Err(VaultError::KeychainUnavailable(_))
    ));
    assert!(vault.status().await.unlocked);
}

#[tokio::test]
async fn locking_during_an_unlock_wins() {
    let (_, vault) = vault();
    vault.create(secret("correct horse")).await.unwrap();
    vault.lock().await;
    // An unlock that read the lock count before this lock.
    let locks = vault.state.lock().await.locks;
    let opened = Arc::clone(&vault.backend)
        .unlock(&secret("correct horse"))
        .unwrap();
    vault.lock().await;
    vault.keep(opened, locks).await;
    assert!(!vault.status().await.unlocked);
}

#[tokio::test]
async fn a_password_change_the_keychain_refuses_still_changes_the_password() {
    let (memory, vault) = vault();
    vault.create(secret("correct horse")).await.unwrap();
    *memory.failing.lock().unwrap() = Some(VaultError::KeychainUnavailable("locked".into()));
    assert_eq!(
        vault
            .change_password(secret("correct horse"), secret("battery staple"))
            .await,
        Ok(Some("locked".into()))
    );
    assert!(vault.status().await.unlocked);
}

#[tokio::test]
async fn a_public_key_is_read_from_one_identity() {
    let (_, vault) = vault();
    vault.create(secret("correct horse")).await.unwrap();
    // The public key goes with a private key, as the desktop sends them.
    let with_key = IdentityInput {
        private_key: Some(secret("-----BEGIN OPENSSH PRIVATE KEY-----")),
        public_key: Some("ssh-ed25519 AAAA k".into()),
        ..input("k")
    };
    let id = vault.save_identity(with_key).await.unwrap();
    assert_eq!(
        vault.public_key(&id).await.unwrap().as_deref(),
        Some("ssh-ed25519 AAAA k")
    );
    assert!(matches!(
        vault.public_key("nope").await,
        Err(VaultError::NoSuchIdentity(_))
    ));
}

#[tokio::test]
async fn history_keys_are_made_once_and_saved() {
    let (memory, vault) = vault();
    assert_eq!(vault.history_keys().await.unwrap_err(), VaultError::Locked);
    vault.create(secret("correct horse")).await.unwrap();
    assert_eq!(vault.history_public().await, None);
    let first = vault.history_keys().await.unwrap();
    let again = vault.history_keys().await.unwrap();
    assert_eq!(*first.database, *again.database);
    assert_eq!(vault.history_public().await, Some(first.public));
    assert!(memory.history.lock().unwrap().is_some());
}

#[tokio::test]
async fn followers_see_every_lock_and_unlock() {
    let (_, vault) = vault();
    let mut open = vault.watch().await;
    assert!(!*open.borrow());
    vault.create(secret("correct horse")).await.unwrap();
    open.changed().await.unwrap();
    assert!(*open.borrow_and_update());
    vault.lock().await;
    open.changed().await.unwrap();
    assert!(!*open.borrow_and_update());
    // A use past the idle time locks, and says so.
    vault.unlock(secret("correct horse")).await.unwrap();
    open.changed().await.unwrap();
    assert!(*open.borrow_and_update());
    vault.state.lock().await.open.as_mut().unwrap().used = Used {
        monotonic: Instant::now(),
        wall: std::time::SystemTime::now() - Duration::from_hours(1),
    };
    vault.touch().await;
    open.changed().await.unwrap();
    assert!(!*open.borrow_and_update());
}

#[tokio::test]
async fn each_unlock_is_a_new_session() {
    let (_, vault) = vault();
    assert_eq!(vault.session().await, None);
    vault.create(secret("correct horse")).await.unwrap();
    let first = vault.session().await.unwrap();
    vault.lock().await;
    assert_eq!(vault.session().await, None);
    vault.unlock(secret("correct horse")).await.unwrap();
    assert_ne!(vault.session().await.unwrap(), first);
}

/// The OS's answer to every presence prompt, and how many were shown.
struct Answer {
    answer: StdMutex<Result<(), PresenceError>>,
    asked: AtomicUsize,
}

impl Answer {
    fn new(answer: Result<(), PresenceError>) -> Arc<Self> {
        Arc::new(Self {
            answer: StdMutex::new(answer),
            asked: AtomicUsize::new(0),
        })
    }

    fn set(&self, answer: Result<(), PresenceError>) {
        *self.answer.lock().unwrap() = answer;
    }

    fn asked(&self) -> usize {
        self.asked.load(Ordering::Relaxed)
    }
}

impl Presence for Arc<Answer> {
    fn name(&self) -> String {
        "Touch ID".into()
    }

    fn available(&self) -> Result<(), String> {
        match &*self.answer.lock().unwrap() {
            Err(PresenceError::Unavailable(reason)) => Err(reason.clone()),
            _ => Ok(()),
        }
    }

    fn confirm(&self, _purpose: Purpose) -> Result<(), PresenceError> {
        self.asked.fetch_add(1, Ordering::Relaxed);
        self.answer.lock().unwrap().clone()
    }
}

async fn presence_vault(answer: &Arc<Answer>) -> (Arc<Memory>, Arc<Vault>) {
    let memory = Arc::new(Memory::default());
    let vault = Vault::with_presence(
        Arc::new(Arc::clone(&memory)),
        DEFAULT_IDLE,
        Arc::new(Arc::clone(answer)),
    );
    vault.create(secret("correct horse")).await.unwrap();
    vault
        .set_keychain(true, Some(secret("correct horse")))
        .await
        .unwrap();
    (memory, vault)
}

#[tokio::test]
async fn a_presence_slot_unlocks_only_after_the_os_confirms() {
    let answer = Answer::new(Ok(()));
    let (_, vault) = presence_vault(&answer).await;
    vault.set_presence(true).await.unwrap();
    assert_eq!(answer.asked(), 1, "turning it on asks once");
    assert_eq!(
        vault.status().await.keychain,
        KeychainState::On { presence: true }
    );
    vault.lock().await;

    answer.set(Err(PresenceError::Denied));
    assert_eq!(
        vault.unlock_with_keychain().await,
        Err(VaultError::Presence(PresenceError::Denied))
    );
    assert!(!vault.status().await.unlocked);
    answer.set(Err(PresenceError::Cancelled));
    assert!(vault.unlock_with_keychain().await.is_err());
    assert!(!vault.status().await.unlocked);

    answer.set(Ok(()));
    vault.unlock_with_keychain().await.unwrap();
    assert!(vault.status().await.unlocked);
    vault.lock().await;
    vault.unlock_with_keychain().await.unwrap();
    assert_eq!(answer.asked(), 5, "every unlock asks afresh");
    // The password needs no check.
    vault.lock().await;
    answer.set(Err(PresenceError::Unavailable("no sensor".into())));
    vault.unlock(secret("correct horse")).await.unwrap();
    assert_eq!(answer.asked(), 5);
}

#[tokio::test]
async fn a_plain_slot_asks_nothing() {
    let answer = Answer::new(Ok(()));
    let (_, vault) = presence_vault(&answer).await;
    vault.lock().await;
    vault.unlock_with_keychain().await.unwrap();
    assert_eq!(answer.asked(), 0);
}

#[tokio::test]
async fn turning_presence_on_or_off_takes_the_check() {
    let answer = Answer::new(Err(PresenceError::Unavailable("no agent".into())));
    let (memory, vault) = presence_vault(&answer).await;
    assert!(matches!(
        vault.set_presence(true).await,
        Err(VaultError::Presence(PresenceError::Unavailable(_)))
    ));
    assert!(!*memory.presence.lock().unwrap(), "nothing changed");
    answer.set(Ok(()));
    vault.set_presence(true).await.unwrap();
    answer.set(Err(PresenceError::Denied));
    assert!(vault.set_presence(false).await.is_err());
    assert!(*memory.presence.lock().unwrap(), "still on");
    vault.lock().await;
    assert_eq!(vault.set_presence(false).await, Err(VaultError::Locked));
}

#[tokio::test]
async fn the_status_names_the_check_and_whether_it_works() {
    let answer = Answer::new(Err(PresenceError::Unavailable("no sensor".into())));
    let (_, vault) = presence_vault(&answer).await;
    let status = vault.status().await;
    assert_eq!(status.presence.name, "Touch ID");
    assert_eq!(status.presence.available, Err("no sensor".into()));
}

#[tokio::test]
async fn without_the_check_the_keychain_can_still_be_turned_off() {
    let answer = Answer::new(Ok(()));
    let (memory, vault) = presence_vault(&answer).await;
    vault.set_presence(true).await.unwrap();
    // The check stops working: a removed sensor, a missing polkit action.
    answer.set(Err(PresenceError::Unavailable("no sensor".into())));
    vault.lock().await;
    assert!(vault.unlock_with_keychain().await.is_err());
    vault.unlock(secret("correct horse")).await.unwrap();
    assert!(vault.set_presence(false).await.is_err());
    // The way out needs no check.
    vault.set_keychain(false, None).await.unwrap();
    assert_eq!(vault.status().await.keychain, KeychainState::Off);
    assert!(!*memory.presence.lock().unwrap());
}

#[tokio::test]
async fn turning_presence_on_without_the_keychain_asks_nothing() {
    let answer = Answer::new(Ok(()));
    let memory = Arc::new(Memory::default());
    let vault = Vault::with_presence(
        Arc::new(Arc::clone(&memory)),
        DEFAULT_IDLE,
        Arc::new(Arc::clone(&answer)),
    );
    vault.create(secret("correct horse")).await.unwrap();
    assert!(matches!(
        vault.set_presence(true).await,
        Err(VaultError::Invalid(_))
    ));
    assert_eq!(answer.asked(), 0);
}

#[tokio::test(start_paused = true)]
async fn the_sync_setup_is_kept_and_reading_it_is_no_use() {
    let (_, vault) = vault();
    assert_eq!(vault.sync_setup().await.unwrap_err(), VaultError::Locked);
    vault.create(secret("correct horse")).await.unwrap();
    assert!(vault.sync_setup().await.unwrap().is_none());
    vault
        .save_sync_setup(Some(SyncSetup {
            target: SyncTarget::Git(secret("https://u:token@example.com/s.git")),
            key: Zeroizing::new([3; 32]),
        }))
        .await
        .unwrap();
    let setup = vault.sync_setup().await.unwrap().unwrap();
    assert_eq!(*setup.key, [3; 32]);
    assert!(!format!("{setup:?}").contains("token"));
    tokio::time::advance(DEFAULT_IDLE / 2 + Duration::from_secs(1)).await;
    vault.sync_setup().await.unwrap();
    tokio::time::advance(DEFAULT_IDLE / 2).await;
    // Idle as long as it was: a background sync keeps nothing open.
    assert_eq!(vault.identities().await, Err(VaultError::Locked));
}

/// Plays a password manager: hands back `secret`, and counts the asks.
struct Manager {
    asked: StdMutex<Vec<(SecretRef, SecretSlot)>>,
    gives: Result<&'static str, &'static str>,
}

impl SecretSource for Manager {
    fn fetch<'a>(
        &'a self,
        reference: &'a SecretRef,
        slot: SecretSlot,
    ) -> BoxFuture<'a, Result<Secret, SecretError>> {
        self.asked.lock().unwrap().push((reference.clone(), slot));
        let given = self.gives.map(secret).map_err(|message| SecretError {
            manager: reference.manager(),
            message: message.into(),
            sign_in: reference.sign_in(),
        });
        Box::pin(async move { given })
    }
}

fn op(reference: &str) -> SecretRef {
    SecretRef::OnePassword {
        reference: reference.into(),
    }
}

#[tokio::test]
async fn cancelling_a_waiter_keeps_the_open_vault() {
    let (_, vault) = vault();
    vault.create(secret("correct horse")).await.unwrap();
    let (started, reading) = tokio::sync::oneshot::channel();
    let (finish, finished) = std::sync::mpsc::channel();
    let caller = tokio::spawn({
        let vault = Arc::clone(&vault);
        async move {
            vault
                .with_open(move |_| {
                    started.send(()).unwrap();
                    finished.recv().unwrap();
                    Ok(())
                })
                .await
        }
    });
    reading.await.unwrap();
    caller.abort();
    assert!(caller.await.unwrap_err().is_cancelled());
    finish.send(()).unwrap();
    assert!(vault.is_open().await);
}

#[tokio::test]
async fn a_reference_takes_its_slot_from_the_vault_and_back() {
    let (_, vault) = vault();
    vault.create(secret("correct horse")).await.unwrap();
    let id = vault
        .save_identity(IdentityInput {
            password: Some(secret("hunter2")),
            passphrase: Some(secret("open sesame")),
            ..input("Deploy")
        })
        .await
        .unwrap();
    // A reference set for the password leaves no stored password beside it.
    let refs = SecretRefs {
        password: Some(op("op://Ops/db/password")),
        ..SecretRefs::default()
    };
    vault
        .save_identity(IdentityInput {
            id: Some(id.clone()),
            references: Some(refs.clone()),
            ..input("Deploy")
        })
        .await
        .unwrap();
    let summary = vault.peek(&id).await.unwrap().unwrap();
    assert!(summary.has_password);
    assert_eq!(summary.references, refs);
    let held = vault.credentials(&id).await.unwrap();
    assert!(held.password.is_none());
    assert_eq!(
        held.passphrase.as_deref().map(String::as_str),
        Some("open sesame")
    );

    // A password typed in later takes the slot back; the edit keeps the
    // other references as they were.
    vault
        .save_identity(IdentityInput {
            id: Some(id.clone()),
            password: Some(secret("new password")),
            ..input("Deploy")
        })
        .await
        .unwrap();
    let held = vault.credentials(&id).await.unwrap();
    assert_eq!(
        held.password.as_deref().map(String::as_str),
        Some("new password")
    );
    assert_eq!(held.references, SecretRefs::default());
}

#[tokio::test]
async fn a_reference_is_checked_and_never_shared() {
    let (_, vault) = vault();
    vault.create(secret("correct horse")).await.unwrap();
    let refused = |input: IdentityInput| {
        let vault = Arc::clone(&vault);
        async move {
            match vault.save_identity(input).await {
                Err(VaultError::Invalid(message)) => message,
                other => panic!("{other:?}"),
            }
        }
    };
    let both = refused(IdentityInput {
        password: Some(secret("hunter2")),
        references: Some(SecretRefs {
            password: Some(op("op://Ops/db/password")),
            ..SecretRefs::default()
        }),
        ..input("Deploy")
    })
    .await;
    assert_eq!(
        both,
        "a secret is kept in the vault or in a password manager, not both"
    );
    let odd = refused(IdentityInput {
        references: Some(SecretRefs {
            password: Some(op("op://Ops/db/password?attribute=otp")),
            ..SecretRefs::default()
        }),
        ..input("Deploy")
    })
    .await;
    assert!(odd.starts_with("a 1Password reference reads"), "{odd}");
    let key = refused(IdentityInput {
        references: Some(SecretRefs {
            private_key: Some(SecretRef::Bitwarden {
                item: "3f2504e0-4f89-11d3-9a0c-0305e82c3301".into(),
            }),
            ..SecretRefs::default()
        }),
        ..input("Deploy")
    })
    .await;
    assert!(key.starts_with("Bitwarden gives a password"), "{key}");
    let shared = refused(IdentityInput {
        sync: Some(true),
        references: Some(SecretRefs {
            password: Some(op("op://Ops/db/password")),
            ..SecretRefs::default()
        }),
        ..input("Deploy")
    })
    .await;
    assert_eq!(
        shared,
        "an identity that reads a password manager is not shared through sync"
    );
    assert_eq!(vault.identities().await.unwrap(), []);
}

#[tokio::test]
async fn a_referenced_secret_is_read_only_when_fetched_and_each_time() {
    let (_, vault) = vault();
    vault.create(secret("correct horse")).await.unwrap();
    let manager = Arc::new(Manager {
        asked: StdMutex::new(Vec::new()),
        gives: Ok("from-the-manager"),
    });
    vault.set_secret_source(Arc::clone(&manager) as Arc<dyn SecretSource>);
    let id = vault
        .save_identity(IdentityInput {
            passphrase: Some(secret("stored")),
            references: Some(SecretRefs {
                password: Some(op("op://Ops/db/password")),
                ..SecretRefs::default()
            }),
            ..input("Deploy")
        })
        .await
        .unwrap();
    let held = vault.credentials(&id).await.unwrap();
    assert!(manager.asked.lock().unwrap().is_empty(), "nothing read yet");
    assert!(held.holds(SecretSlot::Password));
    assert!(!held.holds(SecretSlot::PrivateKey));
    // The vault's own secret never asks the manager.
    let stored = held.fetch(SecretSlot::Passphrase).await.unwrap().unwrap();
    assert_eq!(stored.as_str(), "stored");
    assert_eq!(held.fetch(SecretSlot::PrivateKey).await.unwrap(), None);
    assert!(manager.asked.lock().unwrap().is_empty());
    for _ in 0..2 {
        let read = held.fetch(SecretSlot::Password).await.unwrap().unwrap();
        assert_eq!(read.as_str(), "from-the-manager");
    }
    assert_eq!(
        *manager.asked.lock().unwrap(),
        [
            (op("op://Ops/db/password"), SecretSlot::Password),
            (op("op://Ops/db/password"), SecretSlot::Password)
        ]
    );
    // Debug never prints a secret.
    assert!(!format!("{held:?}").contains("stored"));
}

#[tokio::test]
async fn a_locked_manager_or_none_says_why() {
    let (_, vault) = vault();
    vault.create(secret("correct horse")).await.unwrap();
    let id = vault
        .save_identity(IdentityInput {
            references: Some(SecretRefs {
                password: Some(op("op://Ops/db/password")),
                ..SecretRefs::default()
            }),
            ..input("Deploy")
        })
        .await
        .unwrap();
    let held = vault.credentials(&id).await.unwrap();
    let error = held.fetch(SecretSlot::Password).await.unwrap_err();
    assert_eq!(error.message, "no password manager is set up in this build");
    vault.set_secret_source(Arc::new(Manager {
        asked: StdMutex::new(Vec::new()),
        gives: Err("account is not signed in"),
    }));
    let held = vault.credentials(&id).await.unwrap();
    let error = held.fetch(SecretSlot::Password).await.unwrap_err();
    assert_eq!(error.manager, "1Password");
    assert_eq!(error.message, "account is not signed in");
}

#[tokio::test]
async fn a_save_holds_to_the_references_the_user_was_asked_against() {
    let (_, vault) = vault();
    vault.create(secret("correct horse")).await.unwrap();
    let kept = SecretRefs {
        password: Some(op("op://Ops/db/password")),
        ..SecretRefs::default()
    };
    let id = vault
        .save_identity(IdentityInput {
            references: Some(kept.clone()),
            ..input("Deploy")
        })
        .await
        .unwrap();
    // Asked while it held `kept`; removed meanwhile; the save is refused
    // rather than bring the reference back unasked.
    vault
        .save_identity(IdentityInput {
            id: Some(id.clone()),
            references: Some(SecretRefs::default()),
            ..input("Deploy")
        })
        .await
        .unwrap();
    let late = vault
        .save_identity(IdentityInput {
            id: Some(id.clone()),
            references: Some(kept.clone()),
            references_seen: Some(kept),
            ..input("Deploy")
        })
        .await;
    assert!(
        matches!(&late, Err(VaultError::Invalid(m)) if m.starts_with("the identity changed")),
        "{late:?}"
    );
    assert_eq!(
        vault.peek(&id).await.unwrap().unwrap().references,
        SecretRefs::default()
    );
}

#[tokio::test]
async fn a_key_moved_to_a_password_manager_drops_the_old_public_half() {
    let (_, vault) = vault();
    vault.create(secret("correct horse")).await.unwrap();
    let id = vault
        .save_identity(IdentityInput {
            private_key: Some(secret("-----BEGIN OPENSSH PRIVATE KEY-----")),
            public_key: Some("ssh-ed25519 AAAA old".into()),
            ..input("Deploy")
        })
        .await
        .unwrap();
    vault
        .save_identity(IdentityInput {
            id: Some(id.clone()),
            references: Some(SecretRefs {
                private_key: Some(op("op://Ops/web/private key")),
                ..SecretRefs::default()
            }),
            ..input("Deploy")
        })
        .await
        .unwrap();
    let summary = vault.peek(&id).await.unwrap().unwrap();
    assert!(summary.has_key);
    assert_eq!(
        summary.public_key, None,
        "the old key's public half is gone"
    );
}
