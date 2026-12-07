// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Logins to saved hosts that SFTP and forwards share, so they need no
//! second password or one-time code.
//!
//! SFTP and forwards acquire connections here; shells never do. A
//! connection is reused only while it is open and the host still resolves
//! to the target and identity it was opened for, and none of them
//! forwards the agent.
//!
//! Shells stay on connections of their own because russh returns a
//! channel's window when data arrives, not when it is read: a shell whose
//! view reads slowly would pace every forward and transfer on its
//! connection (ADR 0010).

use std::collections::HashMap;
use std::future::{Future, poll_fn};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::task::Poll;

use tauminus_domain::{
    Endpoint, HostId, HostsError, IdentityId, Inventory, NameError, SavedHost, SecretRef,
    SecretSlot, SshTarget, UserName,
};
use thiserror::Error;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};

use crate::hosts::HostBook;
use crate::ports::{
    Answer, BoxFuture, ConnectError, Credentials, Prompt, Prompter, Secret, SshConnection,
    SshConnector,
};
use crate::vault::{SecretError, SecretSource, Vault, VaultError};

const CONNECTS_PER_HOST: usize = 6;

/// A saved host, resolved for one login.
#[derive(Debug, Clone)]
pub struct Login {
    pub host: HostId,
    pub target: SshTarget,
    pub identity: Option<IdentityId>,
    pub credentials: Arc<Credentials>,
    sign_in_sources: Vec<SignInSource>,
}

#[derive(Debug, Clone)]
pub(crate) struct SignInSource {
    changes: watch::Receiver<u64>,
    stable: bool,
}

impl SignInSource {
    pub(crate) fn approval(changes: watch::Receiver<u64>) -> Self {
        let stable = changes.borrow().is_multiple_of(2);
        Self { changes, stable }
    }
}

pub(crate) fn sign_in_guards(
    sources: &[SignInSource],
) -> Result<Vec<watch::Ref<'_, u64>>, ConnectError> {
    sources
        .iter()
        .map(|source| {
            let guard = source.changes.borrow();
            (source.stable && matches!(source.changes.has_changed(), Ok(false))).then_some(guard)
        })
        .collect::<Option<Vec<_>>>()
        .ok_or(ConnectError::LoginChanged)
}

impl Login {
    pub fn new(
        host: HostId,
        target: SshTarget,
        identity: Option<IdentityId>,
        credentials: Arc<Credentials>,
    ) -> Self {
        Self {
            host,
            target,
            identity,
            credentials,
            sign_in_sources: Vec::new(),
        }
    }

    /// Remembers the revisions checked by the caller, so a delayed dial
    /// cannot use a login that was changed while waiting for admission.
    #[must_use]
    pub fn with_sign_in_sources(
        mut self,
        sources: impl IntoIterator<Item = watch::Receiver<u64>>,
    ) -> Self {
        self.sign_in_sources
            .extend(sources.into_iter().map(SignInSource::approval));
        self
    }

    pub(crate) fn sign_in_guards(&self) -> Result<Vec<watch::Ref<'_, u64>>, ConnectError> {
        sign_in_guards(&self.sign_in_sources)
    }

    pub(crate) async fn sign_in_changed(&self) {
        sources_changed(&self.sign_in_sources).await;
    }

    /// What a session opened with this login records of it.
    pub fn saved(&self) -> SavedHost {
        SavedHost {
            id: self.host.clone(),
            identity: self.identity.clone(),
            login: self.target.destination.clone(),
        }
    }
}

/// Asked before a login reads the credentials of a saved host, with the
/// identity the login resolved and will read: the answer is `Err(why)` when
/// the host or that identity waits for a review (ADR 0030). The gate never
/// resolves the identity again. A refusal reads no credential.
pub trait LoginGate: Send + Sync {
    fn allow<'a>(
        &'a self,
        book: &'a HostBook,
        host: &'a HostId,
        identity: Option<&'a IdentityId>,
    ) -> BoxFuture<'a, Result<(), String>>;
}

#[derive(Debug, Error)]
pub enum LoginError {
    /// The gate refused: nothing of the identity was read.
    #[error("{0}")]
    Refused(String),
    #[error(transparent)]
    Hosts(#[from] HostsError),
    #[error(transparent)]
    Vault(#[from] VaultError),
    #[error(transparent)]
    Name(#[from] NameError),
}

impl Login {
    /// Resolves `host` with its groups' settings applied. A host with an
    /// identity needs the vault open, and the identity's user replaces the
    /// host's.
    pub async fn resolve(
        book: &HostBook,
        vault: &Vault,
        host: &HostId,
        local_user: &UserName,
    ) -> Result<Self, LoginError> {
        Self::resolve_gated(book, vault, host, local_user, None).await
    }

    /// [`resolve`](Self::resolve) with `gate` asked before the identity's
    /// credentials are read.
    pub async fn resolve_gated(
        book: &HostBook,
        vault: &Vault,
        host: &HostId,
        local_user: &UserName,
        gate: Option<&dyn LoginGate>,
    ) -> Result<Self, LoginError> {
        Self::resolve_with(book, vault, host, gate, |book, inventory| {
            let mut target = inventory.resolve(host, local_user)?;
            book.tune(inventory, &mut target, host, local_user)?;
            Ok((target, book.login_changes(host, local_user)))
        })
        .await
    }

    /// Resolves just the SSH transport for the shared host link.
    pub async fn resolve_transport(
        book: &HostBook,
        vault: &Vault,
        host: &HostId,
        local_user: &UserName,
    ) -> Result<Self, LoginError> {
        Self::resolve_transport_gated(book, vault, host, local_user, None).await
    }

    /// [`resolve_transport`](Self::resolve_transport) with `gate` asked
    /// before the identity's credentials are read.
    pub async fn resolve_transport_gated(
        book: &HostBook,
        vault: &Vault,
        host: &HostId,
        local_user: &UserName,
        gate: Option<&dyn LoginGate>,
    ) -> Result<Self, LoginError> {
        Self::resolve_with(book, vault, host, gate, |book, inventory| {
            let mut target = inventory.resolve_route(host, local_user)?;
            book.tune(inventory, &mut target, host, local_user)?;
            Ok((target, book.transport_changes(host, local_user)))
        })
        .await
    }

    /// Resolves a host that is not saved, as Add host tries one (spec
    /// 4.1-R5): `put` places it in a copy of the saved list, so its groups'
    /// settings and the Connections defaults apply as they would once it is
    /// saved. Nothing is saved and no vault secret is read; see
    /// [`for_draft`](Self::for_draft). O(H) for the copy.
    ///
    /// # Errors
    /// What `put` refuses, or [`HostsError`] when the host does not resolve.
    pub async fn draft(
        book: &HostBook,
        local_user: &UserName,
        put: impl FnOnce(&mut Inventory) -> Result<HostId, HostsError>,
    ) -> Result<Draft, HostsError> {
        let mut inventory = book.reading().await.clone();
        let host = put(&mut inventory)?;
        let mut target = inventory.resolve(&host, local_user)?;
        book.tune(&inventory, &mut target, &host, local_user)?;
        let identity = book.identity_in(&inventory, &host)?;
        Ok(Draft {
            host,
            target,
            identity,
        })
    }

    /// The login for `draft`, with its identity's credentials read from
    /// `vault`. The caller asks whether that identity may be used first.
    ///
    /// # Errors
    /// [`LoginError::Vault`] when the identity cannot be read, and
    /// [`LoginError::Name`] for a user name in it that is not valid.
    pub async fn for_draft(draft: Draft, vault: &Vault) -> Result<Self, LoginError> {
        let Draft {
            host,
            mut target,
            identity,
        } = draft;
        let vault_revision = identity.is_some().then(|| vault.sign_in_changes());
        let credentials = match &identity {
            Some(identity) => vault.credentials(identity.as_str()).await?,
            None => Credentials::default(),
        };
        if let Some(user) = credentials.user.as_deref() {
            let destination = &target.destination;
            target.destination = Endpoint::new(
                UserName::parse(user)?,
                destination.host.clone(),
                destination.port,
            )?;
        }
        Ok(Self::new(host, target, identity, Arc::new(credentials))
            .with_sign_in_sources(vault_revision))
    }

    async fn resolve_with(
        book: &HostBook,
        vault: &Vault,
        host: &HostId,
        gate: Option<&dyn LoginGate>,
        resolve: impl FnOnce(
            &HostBook,
            &Inventory,
        ) -> Result<(SshTarget, watch::Receiver<u64>), HostsError>,
    ) -> Result<Self, LoginError> {
        let (target, identity, hosts) = {
            let inventory = book.reading().await;
            let (target, changes) = resolve(book, &inventory)?;
            (target, book.identity_in(&inventory, host)?, changes)
        };
        // Before the credentials are read, never after: a host that waits for
        // a review, or an identity that does, reads nothing of the vault.
        if let Some(gate) = gate {
            gate.allow(book, host, identity.as_ref())
                .await
                .map_err(LoginError::Refused)?;
        }
        let mut login = Self::for_draft(
            Draft {
                host: host.clone(),
                target,
                identity,
            },
            vault,
        )
        .await?;
        login.sign_in_sources.push(SignInSource {
            changes: hosts,
            stable: true,
        });
        Ok(login)
    }
}

/// A host that is not saved, resolved for one try ([`Login::draft`]).
#[derive(Debug, Clone)]
pub struct Draft {
    pub host: HostId,
    /// Its target, which the caller may still tune, as with the limits
    /// typed in Add host.
    pub target: SshTarget,
    /// The vault identity it would sign in with.
    pub identity: Option<IdentityId>,
}

/// Finds an open shared connection without resolving vault credentials.
#[derive(Debug, Clone)]
pub struct LiveKey {
    pub host: HostId,
    pub target: SshTarget,
    pub identity: Option<IdentityId>,
    sign_in_sources: Vec<SignInSource>,
}

/// Resolves once any of `sources` has a new revision.
async fn sources_changed(sources: &[SignInSource]) {
    let mut changes = sources
        .iter()
        .map(|source| {
            let mut revision = source.changes.clone();
            Box::pin(async move {
                let _ = revision.changed().await;
            })
        })
        .collect::<Vec<_>>();
    poll_fn(|cx| {
        if changes
            .iter_mut()
            .any(|change| change.as_mut().poll(cx).is_ready())
        {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await;
}

impl LiveKey {
    /// A status-only copy of the original key. Only the sync review channels
    /// verified by the caller can advance. Host and vault revisions stay pinned.
    pub(crate) fn for_status(&self, reviewed: &[watch::Receiver<u64>]) -> Self {
        let mut key = self.clone();
        for source in &mut key.sign_in_sources {
            if let Some(current) = reviewed.iter().find(|r| r.same_channel(&source.changes)) {
                *source = SignInSource::approval(current.clone());
            }
        }
        key
    }

    /// Resolves when the sign-in this key was resolved under changes.
    pub(crate) async fn sign_in_changed(&self) {
        sources_changed(&self.sign_in_sources).await;
    }

    /// The key a resolved login would be found under.
    pub fn of(login: &Login) -> Self {
        Self {
            host: login.host.clone(),
            target: login.target.clone(),
            identity: login.identity.clone(),
            sign_in_sources: login.sign_in_sources.clone(),
        }
    }

    /// Reads the host book only: a lookup that must not count as use of
    /// the vault (a tree row asking for its forge mark) or must work while
    /// it is locked.
    pub async fn resolve(
        book: &HostBook,
        host: &HostId,
        local_user: &UserName,
    ) -> Result<Self, HostsError> {
        let inventory = book.reading().await;
        let mut target = inventory.resolve_route(host, local_user)?;
        book.tune(&inventory, &mut target, host, local_user)?;
        Ok(Self {
            host: host.clone(),
            target,
            identity: book.identity_in(&inventory, host)?,
            sign_in_sources: vec![SignInSource {
                changes: book.transport_changes(host, local_user),
                stable: true,
            }],
        })
    }

    /// Remembers the review revisions checked by the caller.
    #[must_use]
    pub fn with_sign_in_sources(
        mut self,
        sources: impl IntoIterator<Item = watch::Receiver<u64>>,
    ) -> Self {
        self.sign_in_sources
            .extend(sources.into_iter().map(SignInSource::approval));
        self
    }
}

struct Live {
    target: SshTarget,
    identity: Option<IdentityId>,
    user_from_identity: bool,
    connection: Weak<dyn SshConnection>,
}

impl Live {
    fn serves(
        &self,
        target: &SshTarget,
        identity: Option<&IdentityId>,
        use_identity_user: bool,
    ) -> Option<Arc<dyn SshConnection>> {
        let current = &self.target.destination;
        let wanted = &target.destination;
        if current.host != wanted.host
            || current.port != wanted.port
            || (!use_identity_user && current.user != wanted.user)
            || self.target.jumps != target.jumps
            || self.target.route != target.route
            || self.target.auth != target.auth
            || self.identity.as_ref() != identity
        {
            return None;
        }
        self.connection.upgrade().filter(|c| c.is_open())
    }
}

#[derive(Debug, Error)]
pub(crate) enum BackgroundLoginError {
    #[error("Sign-in needs you")]
    PromptRequired,
    #[error(transparent)]
    Connect(#[from] ConnectError),
}

struct BackgroundAuth(watch::Sender<bool>);

impl Prompter for BackgroundAuth {
    fn ask(&self, _prompt: Prompt) -> BoxFuture<'_, Answer> {
        self.0.send_replace(true);
        Box::pin(async { Answer::Cancel })
    }

    fn allows_interaction(&self) -> bool {
        false
    }
}

impl SecretSource for BackgroundAuth {
    fn fetch<'a>(
        &'a self,
        reference: &'a SecretRef,
        _slot: SecretSlot,
    ) -> BoxFuture<'a, Result<Secret, SecretError>> {
        self.0.send_replace(true);
        Box::pin(async move {
            Err(SecretError {
                manager: reference.manager(),
                message: "background sign-in cannot open a password manager".into(),
                sign_in: reference.sign_in(),
            })
        })
    }
}

/// The registry. Holds weak references only: a connection lives as long
/// as a shell, SFTP session, or forward holds it.
pub struct Connections {
    connector: Arc<dyn SshConnector>,
    live: Mutex<HashMap<HostId, Live>>,
    /// One per host, so two acquires at once share one login. At most one
    /// entry per saved host, which the inventory bounds.
    gates: Mutex<HashMap<HostId, Arc<HostGate>>>,
}

pub(crate) struct HostGate {
    slots: Arc<Semaphore>,
    pub(crate) dialing: tokio::sync::Mutex<()>,
    /// Odd epochs are disabled. Enable advances the epoch too, so an
    /// earlier pending acquisition cannot publish after re-enabling.
    pub(crate) mode: watch::Sender<u64>,
}

impl Default for HostGate {
    fn default() -> Self {
        Self {
            slots: Arc::new(Semaphore::new(CONNECTS_PER_HOST)),
            dialing: tokio::sync::Mutex::default(),
            mode: watch::Sender::default(),
        }
    }
}

/// Admission to one saved host's SSH authentication. Released before
/// opening session channels, or as soon as the authentication is dropped.
pub struct DialPermit<'a> {
    connector: &'a dyn SshConnector,
    host: &'a HostId,
    mode: watch::Receiver<u64>,
    admitted: u64,
    _slot: OwnedSemaphorePermit,
}

impl std::fmt::Debug for DialPermit<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DialPermit").finish_non_exhaustive()
    }
}

impl DialPermit<'_> {
    pub(crate) fn revoked(&self) -> impl Future<Output = ()> + use<> {
        let mut mode = self.mode.clone();
        async move {
            let _ = mode.changed().await;
        }
    }

    pub(crate) async fn connect(
        self,
        login: &Login,
        prompter: Arc<dyn Prompter>,
        credentials: Arc<Credentials>,
        forward_agent: bool,
    ) -> Result<Arc<dyn SshConnection>, ConnectError> {
        if self.host != &login.host {
            return Err(ConnectError::Cancelled);
        }
        let connect = async {
            self.connector
                .connection(&login.target, prompter, credentials, forward_agent)
                .await
        };
        let mut connect = std::pin::pin!(connect);
        let mut revoked = self.mode.clone();
        tokio::select! {
            biased;
            _ = revoked.changed() => Err(ConnectError::HostDisabled),
            () = login.sign_in_changed() => Err(ConnectError::LoginChanged),
            result = poll_fn(|cx| {
                let _authorized = login.sign_in_guards()?;
                let mode = self.mode.borrow();
                if *mode != self.admitted { return Poll::Ready(Err(ConnectError::HostDisabled)); }
                connect.as_mut().poll(cx)
            }) => result,
        }
    }
}

impl std::fmt::Debug for Connections {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connections").finish_non_exhaustive()
    }
}

/// A live connection and its effective target, captured under one authorization guard.
pub struct AuthorizedTarget {
    pub connection: Arc<dyn SshConnection>,
    pub target: SshTarget,
}

impl std::fmt::Debug for AuthorizedTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthorizedTarget")
            .field("target", &self.target)
            .finish_non_exhaustive()
    }
}

impl Connections {
    pub fn new(connector: Arc<dyn SshConnector>) -> Self {
        Self {
            connector,
            live: Mutex::default(),
            gates: Mutex::default(),
        }
    }

    /// A live connection for `login`, or a new one without agent
    /// forwarding. O(1) besides the login itself.
    pub async fn acquire(
        &self,
        login: &Login,
        prompter: Arc<dyn Prompter>,
    ) -> Result<Arc<dyn SshConnection>, ConnectError> {
        self.acquire_with(login, None, |admitted| {
            self.connect(login, prompter, Arc::clone(&login.credentials), admitted)
        })
        .await
    }

    /// Acquires a connection only within the host epoch the caller admitted.
    pub async fn acquire_in_epoch(
        &self,
        login: &Login,
        prompter: Arc<dyn Prompter>,
        admitted: u64,
    ) -> Result<Arc<dyn SshConnection>, ConnectError> {
        self.acquire_with(login, Some(admitted), |admitted| {
            self.connect(login, prompter, Arc::clone(&login.credentials), admitted)
        })
        .await
    }

    /// Acquires the same shared connection as an interactive login, but
    /// abandons its own login as soon as it needs the user. A caller's
    /// deadline also bounds waiting on any shared login already underway.
    pub(crate) async fn acquire_background(
        &self,
        login: &Login,
    ) -> Result<Arc<dyn SshConnection>, BackgroundLoginError> {
        self.acquire_with(login, None, |admitted| {
            self.connect_background(login, admitted)
        })
        .await
    }

    pub(crate) async fn connect_background(
        &self,
        login: &Login,
        admitted: u64,
    ) -> Result<Arc<dyn SshConnection>, BackgroundLoginError> {
        let (requested, mut asked) = watch::channel(false);
        let auth = Arc::new(BackgroundAuth(requested));
        let mut credentials = Arc::clone(&login.credentials);
        if !credentials.references.is_empty() {
            Arc::make_mut(&mut credentials).source =
                Some(Arc::clone(&auth) as Arc<dyn SecretSource>);
        }
        let result = tokio::select! {
            biased;
            _ = asked.wait_for(|requested| *requested) => {
                return Err(BackgroundLoginError::PromptRequired);
            }
            result = self.connect(login, Arc::clone(&auth) as Arc<dyn Prompter>, credentials, admitted) => result,
        };
        if *asked.borrow() {
            return Err(BackgroundLoginError::PromptRequired);
        }
        Ok(result?)
    }

    async fn acquire_with<E, F>(
        &self,
        login: &Login,
        expected_epoch: Option<u64>,
        connect: impl FnOnce(u64) -> F,
    ) -> Result<Arc<dyn SshConnection>, E>
    where
        E: From<ConnectError>,
        F: Future<Output = Result<Arc<dyn SshConnection>, E>>,
    {
        let gate = self.gate(&login.host);
        let mut mode = gate.mode.subscribe();
        let admitted = *mode.borrow_and_update();
        if !admitted.is_multiple_of(2) || expected_epoch.is_some_and(|epoch| admitted != epoch) {
            return Err(ConnectError::HostDisabled.into());
        }
        let _one_login = tokio::select! {
            biased;
            _ = mode.changed() => return Err(ConnectError::HostDisabled.into()),
            guard = gate.dialing.lock() => guard,
        };
        if *mode.borrow() != admitted {
            return Err(ConnectError::HostDisabled.into());
        }
        if let Some(connection) = self.authorized_live(login, admitted)? {
            return Ok(connection);
        }
        let connection = tokio::select! {
            biased;
            _ = mode.changed() => return Err(ConnectError::HostDisabled.into()),
            result = connect(admitted) => result?,
        };
        self.offer(login, &connection, admitted)?;
        Ok(connection)
    }

    pub(crate) fn gate(&self, host: &HostId) -> Arc<HostGate> {
        Arc::clone(
            self.gates
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .entry(host.clone())
                .or_default(),
        )
    }

    /// Waits for admission in arrival order. The caller can drop the wait.
    pub async fn reserve_dial<'a>(
        &'a self,
        host: &'a HostId,
    ) -> Result<DialPermit<'a>, ConnectError> {
        self.reserve(host, None).await
    }

    async fn reserve<'a>(
        &'a self,
        host: &'a HostId,
        expected: Option<u64>,
    ) -> Result<DialPermit<'a>, ConnectError> {
        let gate = self.gate(host);
        let mut mode = gate.mode.subscribe();
        let admitted = *mode.borrow_and_update();
        if !admitted.is_multiple_of(2) || expected.is_some_and(|expected| admitted != expected) {
            return Err(ConnectError::HostDisabled);
        }
        let slot = tokio::select! {
            biased;
            _ = mode.changed() => return Err(ConnectError::HostDisabled),
            slot = Arc::clone(&gate.slots).acquire_owned() => slot.expect("dial slots are never closed"),
        };
        Ok(DialPermit {
            connector: self.connector.as_ref(),
            host,
            mode,
            admitted,
            _slot: slot,
        })
    }

    pub(crate) async fn connect(
        &self,
        login: &Login,
        prompter: Arc<dyn Prompter>,
        credentials: Arc<Credentials>,
        admitted: u64,
    ) -> Result<Arc<dyn SshConnection>, ConnectError> {
        self.reserve(&login.host, Some(admitted))
            .await?
            .connect(login, prompter, credentials, false)
            .await
    }

    /// The live connection for `login`, if there is one. It never logs in
    /// and never asks the user anything.
    pub fn live(&self, login: &Login) -> Option<Arc<dyn SshConnection>> {
        self.find(&login.host, |live| {
            live.serves(&login.target, login.identity.as_ref(), false)
        })
    }

    /// Current admission epoch for `host`, for fencing an async key lookup
    /// against host disable or retirement.
    pub fn host_epoch(&self, host: &HostId) -> u64 {
        *self.gate(host).mode.borrow()
    }

    /// Revalidates a previously admitted host operation after awaiting I/O.
    ///
    /// # Errors
    /// Returns an error if sign-in approval changed or the host epoch is no
    /// longer enabled and current.
    pub fn check_authorized(&self, key: &LiveKey, admitted: u64) -> Result<(), ConnectError> {
        let _authorized = sign_in_guards(&key.sign_in_sources)?;
        if *self.gate(&key.host).mode.borrow() != admitted || !admitted.is_multiple_of(2) {
            return Err(ConnectError::HostDisabled);
        }
        Ok(())
    }

    /// Effective target metadata of a compatible, currently authorized live lease.
    pub fn authorized_target_by(
        &self,
        key: &LiveKey,
        admitted: u64,
    ) -> Result<Option<SshTarget>, ConnectError> {
        Ok(self
            .authorized_live_target_by(key, admitted)?
            .map(|live| live.target))
    }

    /// Captures a live lease and its effective target under the same authorization guard.
    pub fn authorized_live_target_by(
        &self,
        key: &LiveKey,
        admitted: u64,
    ) -> Result<Option<AuthorizedTarget>, ConnectError> {
        let _authorized = sign_in_guards(&key.sign_in_sources)?;
        let gate = self.gate(&key.host);
        let mode = gate.mode.borrow();
        if *mode != admitted || !admitted.is_multiple_of(2) {
            return Err(ConnectError::HostDisabled);
        }
        Ok(self.lock().get(&key.host).and_then(|live| {
            live.serves(&key.target, key.identity.as_ref(), live.user_from_identity)
                .map(|connection| AuthorizedTarget {
                    connection,
                    target: live.target.clone(),
                })
        }))
    }

    /// Takes a lease only from the current enabled host epoch and review.
    pub fn authorized_live_by(
        &self,
        key: &LiveKey,
        admitted: u64,
    ) -> Result<Option<Arc<dyn SshConnection>>, ConnectError> {
        let _authorized = sign_in_guards(&key.sign_in_sources)?;
        let gate = self.gate(&key.host);
        let mode = gate.mode.borrow();
        if *mode != admitted || !admitted.is_multiple_of(2) {
            return Err(ConnectError::HostDisabled);
        }
        Ok(self.find(&key.host, |live| {
            live.serves(&key.target, key.identity.as_ref(), live.user_from_identity)
        }))
    }

    pub(crate) fn authorized_live(
        &self,
        login: &Login,
        admitted: u64,
    ) -> Result<Option<Arc<dyn SshConnection>>, ConnectError> {
        let _authorized = login.sign_in_guards()?;
        let gate = self.gate(&login.host);
        let mode = gate.mode.borrow();
        if *mode != admitted || !admitted.is_multiple_of(2) {
            return Err(ConnectError::HostDisabled);
        }
        Ok(self.live(login))
    }

    /// Keeps `connection` for reuse; the newest one for a host wins.
    pub(crate) fn offer(
        &self,
        login: &Login,
        connection: &Arc<dyn SshConnection>,
        admitted: u64,
    ) -> Result<(), ConnectError> {
        let offered = (|| {
            let _authorized = login.sign_in_guards()?;
            let gate = self.gate(&login.host);
            let mode = gate.mode.borrow();
            if *mode != admitted || !admitted.is_multiple_of(2) {
                return Err(ConnectError::HostDisabled);
            }
            self.lock().insert(
                login.host.clone(),
                Live {
                    target: login.target.clone(),
                    identity: login.identity.clone(),
                    user_from_identity: login.identity.is_some()
                        && login.credentials.user.is_some(),
                    connection: Arc::downgrade(connection),
                },
            );
            Ok(())
        })();
        if offered.is_err()
            && let Some(link) = connection.link()
        {
            link.disconnect();
        }
        offered
    }

    pub(crate) fn set_disabled(&self, host: &HostId, disabled: bool) {
        let enabled = !disabled;
        self.gate(host).mode.send_if_modified(|mode| {
            if mode.is_multiple_of(2) == enabled {
                return false;
            }
            *mode = mode.wrapping_add(1);
            true
        });
        if enabled {
            return;
        }
        let mut live = self.lock();
        if let Some(connection) = live
            .remove(host)
            .and_then(|entry| entry.connection.upgrade())
            && let Some(link) = connection.link()
        {
            link.disconnect();
        }
    }

    pub(crate) fn retire_host(&self, host: &HostId) {
        let gate = self
            .gates
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(host)
            .cloned();
        if let Some(gate) = gate {
            gate.mode
                .send_modify(|mode| *mode = (*mode & !1).wrapping_add(2));
        }
        // The next saved host using this ID gets a fresh lease. Existing
        // consumers still own their connection independently of the registry.
        self.lock().remove(host);
    }

    fn find(
        &self,
        host: &HostId,
        lookup: impl FnOnce(&Live) -> Option<Arc<dyn SshConnection>>,
    ) -> Option<Arc<dyn SshConnection>> {
        let mut live = self.lock();
        let found = live.get(host).and_then(lookup);
        if found.is_none() {
            // Gone, closed, or for an older version of the host.
            if live
                .get(host)
                .is_some_and(|l| l.connection.strong_count() == 0)
            {
                live.remove(host);
            }
        }
        found
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<HostId, Live>> {
        self.live.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests;
