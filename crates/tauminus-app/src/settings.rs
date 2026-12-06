// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The settings book: App and Host scopes over the registry (spec 22.2,
//! ADR 0042).
//!
//! A value resolves in this order: the host's override, the App value, the
//! default. A device setting resolves to this device's value or the default;
//! it has no override. Shared values live in `settings.json` behind the
//! [`SettingsStore`] port; device values live in `state.db` behind
//! [`StateStore`] and never leave the device.
//!
//! One book owns both stores' settings. A change takes the writer lock,
//! writes to the store first, then publishes to the in-memory copy, so a
//! failed write leaves what readers see as it was. A write refused with
//! [`StoreError::Conflict`] reloads the file, as [`HostBook`](crate::HostBook)
//! does.
//!
//! Ids that this build does not define stay in the document as read and are
//! written back on every rewrite, so an older device never erases a value a
//! newer one saved.
//!
//! Complexity: a resolution costs one registry lookup (O(1), hash map) and
//! one value lookup (O(log v), v at most 512 per record, ADR 0030). A change
//! to a shared value copies the document and rewrites the file: O(v log v) in
//! the values it holds, at most 1 MiB. A device change is one `state.db` row,
//! O(log n). A group reset is O(d) in the definitions plus one file write.
//!
//! Shared state: the document and the device cache sit behind a
//! `std::sync::RwLock` that is held only to copy or publish, never across a
//! store call, so a read never waits for a write. Writers take a separate
//! `tokio::sync::Mutex` for the whole change (copy, store call, publish), so
//! changes serialize. Every store call has a timeout ([`STORE_TIMEOUT`]).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::future::Future;
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::Duration;

use sha2::{Digest, Sha256};
use tauminus_domain::HostId;
use tauminus_domain::settings::{
    Definition, LEGACY_KEYS, MAX_VALUE_BYTES, Registry, Scope, SettingsDoc, SettingsError, Value,
    ValueSource, legacy_setting, parse_legacy,
};
use thiserror::Error;
use tokio::sync::Mutex;
use tokio::time::timeout;

use crate::ports::{BoxFuture, StoreError};
use crate::state::{StateError, StateStore};

#[cfg(any(test, feature = "testing"))]
mod memory;
#[cfg(any(test, feature = "testing"))]
pub use memory::MemorySettingsStore;

/// The `state.db` row that records which legacy webview keys were imported.
/// It is not a setting; the book skips it when it loads the device values.
const LEGACY_MARKER: &str = "_import.legacy";

/// Keeps `settings.json`, replacing everything at once as
/// [`HostStore`](crate::ports::HostStore) does.
pub trait SettingsStore: Send + Sync + 'static {
    /// An empty document when nothing was saved yet. A file at a newer
    /// version, or one that does not parse, is an error and stays as it is.
    fn load(&self) -> BoxFuture<'_, Result<SettingsDoc, StoreError>>;
    /// Writes the whole document atomically, refusing with
    /// [`StoreError::Conflict`] when the file changed since the last load or
    /// save.
    fn save<'a>(&'a self, doc: &'a SettingsDoc) -> BoxFuture<'a, Result<(), StoreError>>;
}

#[derive(Debug, Error)]
pub enum SettingsBookError {
    #[error(transparent)]
    Settings(#[from] SettingsError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    State(#[from] StateError),
    /// `state.db` could not be opened, so device settings cannot be saved.
    /// Shared settings still work and device settings read their defaults.
    #[error("this device's settings are unavailable: {0}")]
    DeviceUnavailable(String),
    /// The change did not finish in time. It may still be applied; later
    /// changes wait for it, and the settings shown stay as they were until
    /// it settles.
    #[error("{0}; the change may still apply")]
    TimedOut(&'static str),
    /// A conditional write found a value other than the one the caller
    /// read, so it changed nothing. The caller reads again and retries.
    #[error("{0} changed since it was read; nothing was saved")]
    Changed(String),
}

/// How long one call to a store may take before the book gives up on it. A
/// call that times out may still finish later; the book then holds the
/// state from before it, and the next change builds on that.
pub const STORE_TIMEOUT: Duration = Duration::from_secs(5);

/// One setting as Settings shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingEntry {
    pub def: Definition,
    pub value: Value,
    pub source: ValueSource,
}

/// The overrides one host holds, by setting id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostOverrides {
    pub host: HostId,
    pub values: Vec<(&'static str, Value)>,
}

/// A legacy webview key and the text it held.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyEntry {
    pub key: String,
    pub value: String,
}

/// A legacy key that stays in the webview, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyKept {
    pub key: String,
    pub why: String,
}

/// What an import did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LegacyReport {
    /// Keys whose value is committed and read back: the webview may delete
    /// them.
    pub delete: Vec<String>,
    /// Keys left in place and reported.
    pub kept: Vec<LegacyKept>,
}

/// What an import will do: its report so far, the document to save, and the
/// (key, setting id, value) triples to commit.
type Plan = (LegacyReport, SettingsDoc, Vec<(String, String, Value)>);

struct Inner {
    doc: SettingsDoc,
    device: HashMap<String, Value>,
}

/// The book's state and its store calls. Mutations run on a spawned task that
/// owns the writer guard, so the guard is released only when the I/O is done.
struct Core {
    registry: Registry,
    shared: Arc<dyn SettingsStore>,
    /// `state.db`, or why it is not available.
    device: Result<Arc<dyn StateStore>, String>,
    inner: RwLock<Inner>,
    writer: Arc<Mutex<()>>,
    timeout: Duration,
}

impl std::fmt::Debug for Core {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SettingsBook").finish_non_exhaustive()
    }
}

/// Checks the setting's storage representation at the application boundary.
fn check_value(def: &Definition, value: &Value) -> Result<(), SettingsError> {
    def.kind.check(def.id, value)?;
    if !matches!(
        def.id,
        "agents.claudeArgs" | "agents.codexArgs" | "agents.opencodeArgs" | "agents.geminiArgs"
    ) {
        return Ok(());
    }
    let invalid = |why: String| SettingsError::Invalid {
        id: def.id.into(),
        why,
    };
    if let Value::Text(raw) = value
        && !raw.is_empty()
    {
        let args: Vec<String> = serde_json::from_str(raw)
            .map_err(|_| invalid("must be a JSON array of string arguments".into()))?;
        tauminus_domain::agent_launch::validate_arg_list(&args)
            .map_err(|why| invalid(why.to_string()))?;
    }
    Ok(())
}

fn resolve(inner: &Inner, def: &Definition, host: Option<&HostId>) -> (Value, ValueSource) {
    let fits = |v: &&Value| check_value(def, v).is_ok();
    if def.device {
        return match inner.device.get(def.id).filter(fits) {
            Some(v) => (v.clone(), ValueSource::Device),
            None => (def.default.value(), ValueSource::Default),
        };
    }
    if def.host
        && let Some(v) = host
            .and_then(|h| inner.doc.hosts.get(h))
            .and_then(|r| r.get(def.id))
            .filter(fits)
    {
        return (v.clone(), ValueSource::Host);
    }
    match inner.doc.app.get(def.id).filter(fits) {
        Some(v) => (v.clone(), ValueSource::App),
        None => (def.default.value(), ValueSource::Default),
    }
}

fn digest(key: &str, value: &str) -> String {
    let mut h = Sha256::new();
    h.update(key.as_bytes());
    h.update([0]);
    h.update(value.as_bytes());
    h.finalize().iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

fn read_marker(text: Option<&str>) -> BTreeMap<String, String> {
    text.unwrap_or_default()
        .lines()
        .filter_map(|l| l.split_once('\t'))
        .map(|(k, d)| (k.to_owned(), d.to_owned()))
        .collect()
}

fn write_marker(map: &BTreeMap<String, String>) -> String {
    map.iter().fold(String::new(), |mut out, (k, d)| {
        out.push_str(k);
        out.push('\t');
        out.push_str(d);
        out.push('\n');
        out
    })
}

impl Core {
    /// [`open`](Self::open) with the store timeout given.
    ///
    /// # Errors
    /// As [`open`](Self::open).
    async fn load(
        registry: Registry,
        shared: Arc<dyn SettingsStore>,
        state: Result<Arc<dyn StateStore>, String>,
        timeout: Duration,
    ) -> Result<Self, SettingsBookError> {
        let mut book = Self {
            registry,
            shared,
            device: state,
            inner: RwLock::new(Inner {
                doc: SettingsDoc::default(),
                device: HashMap::new(),
            }),
            writer: Arc::new(Mutex::new(())),
            timeout,
        };
        let doc = book.shared_io(book.shared.load()).await?;
        let mut device_values = HashMap::new();
        if let Ok(state) = &book.device {
            match book.state_io(state.settings()).await {
                Ok(rows) => device_values = Self::decode_device(&book.registry, rows),
                Err(e) => book.device = Err(e.to_string()),
            }
        }
        *book.write_inner() = Inner {
            doc,
            device: device_values,
        };
        Ok(book)
    }

    fn decode_device(registry: &Registry, rows: Vec<(String, String)>) -> HashMap<String, Value> {
        let mut out = HashMap::new();
        for (id, text) in rows {
            // A row this build cannot read keeps its place on disk and the
            // default applies.
            let Some(def) = registry.get(&id).filter(|d| d.device) else {
                continue;
            };
            if let Ok(v) = def.kind.from_plain(def.id, &text) {
                out.insert(id, v);
            }
        }
        out
    }

    fn read_inner(&self) -> RwLockReadGuard<'_, Inner> {
        self.inner.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write_inner(&self) -> RwLockWriteGuard<'_, Inner> {
        self.inner.write().unwrap_or_else(PoisonError::into_inner)
    }

    async fn shared_io<T>(
        &self,
        call: impl Future<Output = Result<T, StoreError>>,
    ) -> Result<T, StoreError> {
        timeout(self.timeout, call).await.unwrap_or_else(|_| {
            Err(StoreError::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "the settings file did not answer in time",
            )))
        })
    }

    async fn state_io<T>(
        &self,
        call: impl Future<Output = Result<T, StateError>>,
    ) -> Result<T, StateError> {
        timeout(self.timeout, call).await.unwrap_or_else(|_| {
            Err(StateError::Unavailable(
                "the workspace file did not answer in time".to_owned(),
            ))
        })
    }

    fn state(&self) -> Result<&Arc<dyn StateStore>, SettingsBookError> {
        self.device
            .as_ref()
            .map_err(|why| SettingsBookError::DeviceUnavailable(why.clone()))
    }

    fn def(&self, id: &str) -> Result<&Definition, SettingsError> {
        self.registry
            .get(id)
            .ok_or_else(|| SettingsError::Unknown(id.to_owned()))
    }

    /// The value of `id` for `host` (or the App scope), and where it came
    /// from. O(1) plus one value lookup; never waits for a write.
    ///
    /// # Errors
    /// [`SettingsError::Unknown`] for an id this build does not define.
    fn get(&self, id: &str, host: Option<&HostId>) -> Result<(Value, ValueSource), SettingsError> {
        let def = self.def(id)?;
        Ok(resolve(&self.read_inner(), def, host))
    }

    /// Every setting with its value, in definition order. O(d); never waits
    /// for a write.
    fn entries(&self, host: Option<&HostId>) -> Vec<SettingEntry> {
        let inner = self.read_inner();
        self.registry
            .definitions()
            .map(|def| {
                let (value, source) = resolve(&inner, def, host);
                SettingEntry {
                    def: *def,
                    value,
                    source,
                }
            })
            .collect()
    }

    /// Every host override that reads back, by host. A value that no longer
    /// fits its setting is left out, as `get` leaves it out. O(v) for v
    /// stored values; never waits for a write.
    fn overrides(&self) -> Vec<HostOverrides> {
        let inner = self.read_inner();
        inner
            .doc
            .hosts
            .iter()
            .filter_map(|(host, record)| {
                let values: Vec<(&'static str, Value)> = record
                    .iter()
                    .filter_map(|(id, value)| {
                        let def = self.registry.get(id)?;
                        (def.host && check_value(def, value).is_ok())
                            .then(|| (def.id, value.clone()))
                    })
                    .collect();
                (!values.is_empty()).then(|| HostOverrides {
                    host: host.clone(),
                    values,
                })
            })
            .collect()
    }

    /// Saves `next` as the shared document, then publishes it. A conflict
    /// reloads the file and fails. Callers hold the writer lock.
    async fn save_doc(&self, next: SettingsDoc) -> Result<(), SettingsBookError> {
        next.check_limits()?;
        if next == self.read_inner().doc {
            return Ok(());
        }
        match self.shared.save(&next).await {
            Ok(()) => {
                self.write_inner().doc = next;
                Ok(())
            }
            Err(StoreError::Conflict) => {
                let doc = self.shared.load().await?;
                self.write_inner().doc = doc;
                Err(StoreError::Conflict.into())
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Writes `value` in `scope`: the App value, or a host's override.
    /// A write in Host scope never touches the App value.
    ///
    /// # Errors
    /// [`SettingsError`] for an unknown id, a value of the wrong type or
    /// range, or Host scope on a setting without the host flag; the store's
    /// error when the write fails.
    async fn write(&self, scope: &Scope, id: &str, value: Value) -> Result<(), SettingsBookError> {
        let def = *self.def(id)?;
        check_value(&def, &value)?;
        match scope {
            Scope::App if def.device => {
                let state = self.state()?;
                state.put_setting(id.to_owned(), value.to_plain()).await?;
                self.write_inner().device.insert(id.to_owned(), value);
            }
            Scope::App => {
                let mut next = self.read_inner().doc.clone();
                next.app.insert(id.to_owned(), value);
                self.save_doc(next).await?;
            }
            Scope::Host(host) => {
                if !def.host {
                    return Err(SettingsError::NotPerHost(id.to_owned()).into());
                }
                let mut next = self.read_inner().doc.clone();
                next.hosts
                    .entry(host.clone())
                    .or_default()
                    .insert(id.to_owned(), value);
                self.save_doc(next).await?;
            }
        }
        Ok(())
    }

    /// Sets the App value of `id` to `next`, or removes it when `next` is
    /// `None`, only when the App value is `expected` now. Callers hold the
    /// writer lock, so no other change of the book lands between the
    /// comparison and the write.
    ///
    /// # Errors
    /// [`SettingsBookError::Changed`] when the value differs from
    /// `expected`; else as [`write`](Self::write) and [`reset`](Self::reset).
    async fn write_if(
        &self,
        id: &str,
        expected: &Value,
        next: Option<Value>,
    ) -> Result<(), SettingsBookError> {
        let def = *self.def(id)?;
        let (now, _) = resolve(&self.read_inner(), &def, None);
        if now != *expected {
            return Err(SettingsBookError::Changed(id.to_owned()));
        }
        match next {
            Some(value) => self.write(&Scope::App, id, value).await,
            None => self.reset(id).await,
        }
    }

    /// Removes a host's override, so the host inherits the App value again.
    ///
    /// # Errors
    /// [`SettingsError`] for an unknown id or one without the host flag.
    async fn clear_override(&self, host: &HostId, id: &str) -> Result<(), SettingsBookError> {
        let def = *self.def(id)?;
        if !def.host {
            return Err(SettingsError::NotPerHost(id.to_owned()).into());
        }
        let mut next = self.read_inner().doc.clone();
        if let Some(record) = next.hosts.get_mut(host) {
            record.remove(id);
            if record.is_empty() {
                next.hosts.remove(host);
            }
        }
        self.save_doc(next).await
    }

    /// Removes the App value of one setting (this device's value for a
    /// device setting), so it reads its default again. Overrides stay.
    ///
    /// # Errors
    /// [`SettingsError::Unknown`], or the store's error.
    async fn reset(&self, id: &str) -> Result<(), SettingsBookError> {
        let def = *self.def(id)?;
        if def.device {
            if self.read_inner().device.contains_key(id) {
                let state = self.state()?;
                state.delete_setting(id.to_owned()).await?;
                self.write_inner().device.remove(id);
            }
            return Ok(());
        }
        let mut next = self.read_inner().doc.clone();
        next.app.remove(id);
        self.save_doc(next).await
    }

    /// Drops every override of the hosts for which `keep` is false: the
    /// book does not know the host list, so the caller says which hosts
    /// exist. One file write, and none when nothing is dropped.
    ///
    /// # Errors
    /// The store's error.
    async fn retain_hosts(&self, keep: impl Fn(&HostId) -> bool) -> Result<(), SettingsBookError> {
        let mut next = self.read_inner().doc.clone();
        next.hosts.retain(|h, _| keep(h));
        self.save_doc(next).await
    }

    /// Resets the values of `group` in one scope and leaves other groups and
    /// the other scopes as they are. In App scope that covers the shared App
    /// values and this device's values of the group; in Host scope, that
    /// host's overrides. The shared file is written first, then the device
    /// rows; a failure between them leaves the device rows of the group set
    /// and is reported.
    ///
    /// # Errors
    /// [`SettingsError::UnknownGroup`], or the store's error.
    async fn reset_group(&self, scope: &Scope, group: &str) -> Result<(), SettingsBookError> {
        if !self.registry.has_group(group) {
            return Err(SettingsError::UnknownGroup(group.to_owned()).into());
        }
        let ids: Vec<&Definition> = self
            .registry
            .definitions()
            .filter(|d| d.group == group)
            .collect();
        let mut next = self.read_inner().doc.clone();
        match scope {
            Scope::App => {
                for def in ids.iter().filter(|d| !d.device) {
                    next.app.remove(def.id);
                }
            }
            Scope::Host(host) => {
                if let Some(record) = next.hosts.get_mut(host) {
                    for def in ids.iter().filter(|d| d.host) {
                        record.remove(def.id);
                    }
                    if record.is_empty() {
                        next.hosts.remove(host);
                    }
                }
            }
        }
        self.save_doc(next).await?;
        if matches!(scope, Scope::App) {
            for def in ids.iter().filter(|d| d.device) {
                if self.read_inner().device.contains_key(def.id) {
                    let state = self.state()?;
                    state.delete_setting(def.id.to_owned()).await?;
                    self.write_inner().device.remove(def.id);
                }
            }
        }
        Ok(())
    }

    /// Sorts the legacy entries into those to commit, those to delete and
    /// those to keep, without writing. O(k).
    fn classify_legacy(
        &self,
        marker: &BTreeMap<String, String>,
        entries: &[LegacyEntry],
    ) -> Result<Plan, SettingsError> {
        let inner = self.read_inner();
        let mut report = LegacyReport::default();
        let mut next = inner.doc.clone();
        // Committed this run: (key, setting id, value).
        let mut commit: Vec<(String, String, Value)> = Vec::new();
        for e in entries {
            // Only the keys of the first settings count; anything else is
            // not hashed, stored or reported.
            if legacy_setting(&e.key).is_none() {
                continue;
            }
            if e.value.len() > MAX_VALUE_BYTES {
                report.kept.push(LegacyKept {
                    key: e.key.clone(),
                    why: "is over the size limit of a setting".to_owned(),
                });
                continue;
            }
            let d = digest(&e.key, &e.value);
            if let Some(old) = marker.get(&e.key) {
                if *old == d {
                    report.delete.push(e.key.clone());
                } else {
                    report.kept.push(LegacyKept {
                        key: e.key.clone(),
                        why: "changed after it was imported; the saved value was left as it is"
                            .to_owned(),
                    });
                }
                continue;
            }
            let (id, value) = match parse_legacy(&self.registry, &e.key, &e.value) {
                Ok(p) => p,
                Err(err) => {
                    report.kept.push(LegacyKept {
                        key: e.key.clone(),
                        why: err.to_string(),
                    });
                    continue;
                }
            };
            let def = *self.def(&id)?;
            let held = if def.device {
                inner.device.get(&id)
            } else {
                inner.doc.app.get(&id)
            };
            match held {
                Some(v) if *v != value => {
                    report.kept.push(LegacyKept {
                        key: e.key.clone(),
                        why: format!("{id} already holds a different value"),
                    });
                    continue;
                }
                None if !def.device => {
                    next.app.insert(id.clone(), value.clone());
                }
                Some(_) | None => {}
            }
            commit.push((e.key.clone(), id, value));
        }
        Ok((report, next, commit))
    }

    /// Imports the webview's legacy keys (ADR 0042).
    ///
    /// At most one entry per legacy key is accepted (a repeated key is
    /// refused, so the digest recorded identifies the value imported), a key
    /// that is not a legacy key is ignored before it is hashed, and a value
    /// over [`MAX_VALUE_BYTES`] is kept and reported.
    ///
    /// The marker row in `state.db` holds a digest of each imported key's
    /// text, written only for a value that read back from its store. A key is
    /// imported once: a value that the stores already hold is
    /// never overwritten, so a value the user set in the new Settings
    /// survives a repeated import. Commit order is the shared file, the
    /// device rows, a read-back of both, then the marker, so a stop before it repeats the
    /// whole import harmlessly. A device value and the marker are then made
    /// durable (`StateStore::make_durable`); when that fails no device key is
    /// listed. `delete` lists a key only after the
    /// stores were read back and hold its value, or when the marker already
    /// holds the digest of exactly this text. A key whose text differs from
    /// the marker's digest was changed after the import: it is kept and
    /// reported, never overwritten and never deleted. That is also what an
    /// older build that rewrites a `tauminus.*` key after a downgrade
    /// leaves: the key stays and is reported on every start until it is
    /// removed by hand, because adopting a stale local value silently would
    /// overwrite the newer one.
    ///
    /// Cost: O(k) for k entries, one file write and at most k row writes.
    ///
    /// # Errors
    /// The store's error, or [`SettingsBookError::DeviceUnavailable`] when
    /// `state.db` is not available (the marker lives there); nothing is
    /// deleted then.
    async fn import_legacy(
        &self,
        entries: &[LegacyEntry],
    ) -> Result<LegacyReport, SettingsBookError> {
        if entries.len() > LEGACY_KEYS.len() {
            return Err(SettingsError::Limit("legacy entries").into());
        }
        let state = self.state()?;
        let mut marker = read_marker(state.setting(LEGACY_MARKER.to_owned()).await?.as_deref());
        let (mut report, next, commit) = self.classify_legacy(&marker, entries)?;
        self.save_doc(next).await?;
        for (_, id, value) in &commit {
            let def = self.def(id)?;
            if def.device && !self.read_inner().device.contains_key(id) {
                state.put_setting(id.clone(), value.to_plain()).await?;
                self.write_inner().device.insert(id.clone(), value.clone());
            }
        }
        // Read back from the stores, not from the copies in memory. Only a
        // value that reads back gets a digest in the marker: a retry then
        // checks it again instead of trusting an earlier attempt.
        let stored = self.shared.load().await?;
        let mut confirmed = Vec::new();
        for (key, id, value) in commit {
            let def = *self.def(&id)?;
            let back = if def.device {
                match state.setting(id.clone()).await? {
                    Some(t) => def.kind.from_plain(&id, &t).ok(),
                    None => None,
                }
            } else {
                stored.app.get(&id).cloned()
            };
            if back.as_ref() == Some(&value) {
                confirmed.push(key);
            } else {
                report.kept.push(LegacyKept {
                    key,
                    why: "the stored value did not read back".to_owned(),
                });
            }
        }
        if !confirmed.is_empty() {
            for e in entries.iter().filter(|e| confirmed.contains(&e.key)) {
                marker.insert(e.key.clone(), digest(&e.key, &e.value));
            }
            state
                .put_setting(LEGACY_MARKER.to_owned(), write_marker(&marker))
                .await?;
            let stored_marker =
                read_marker(state.setting(LEGACY_MARKER.to_owned()).await?.as_deref());
            for e in entries.iter().filter(|e| confirmed.contains(&e.key)) {
                if stored_marker.get(&e.key) == Some(&digest(&e.key, &e.value)) {
                    report.delete.push(e.key.clone());
                } else {
                    report.kept.push(LegacyKept {
                        key: e.key.clone(),
                        why: "the import record did not read back".to_owned(),
                    });
                }
            }
        }
        // The device rows and the marker must survive a power loss before the
        // webview deletes its copy; the shared file is synced on every write.
        // Keys replayed from the marker need the barrier too: an earlier run
        // may have written the marker and then failed here.
        let device_keys: Vec<String> = report
            .delete
            .iter()
            .filter(|k| {
                legacy_setting(k)
                    .and_then(|id| self.registry.get(id))
                    .is_some_and(|d| d.device)
            })
            .cloned()
            .collect();
        if !device_keys.is_empty()
            && let Err(error) = state.make_durable().await
        {
            report.delete.retain(|k| !device_keys.contains(k));
            for key in device_keys {
                report.kept.push(LegacyKept {
                    key,
                    why: format!("could not be made durable on this device: {error}"),
                });
            }
        }
        self.write_inner().doc = stored;
        report.delete.sort();
        Ok(report)
    }
}

/// The settings book. See the module documentation.
pub struct SettingsBook {
    core: Arc<Core>,
}

impl std::fmt::Debug for SettingsBook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SettingsBook").finish_non_exhaustive()
    }
}

impl SettingsBook {
    /// Loads `settings.json` and this device's values. When `state.db` cannot
    /// be read the book still opens: device settings read their defaults and
    /// writing one fails with [`SettingsBookError::DeviceUnavailable`].
    ///
    /// # Errors
    /// The store's error when the file is unreadable, newer than this build,
    /// or does not answer within [`STORE_TIMEOUT`]; the file is left as it is.
    pub async fn open(
        registry: Registry,
        shared: Arc<dyn SettingsStore>,
        state: Arc<dyn StateStore>,
    ) -> Result<Self, SettingsBookError> {
        Self::open_with_timeout(registry, shared, Ok(state), STORE_TIMEOUT).await
    }

    /// As [`open`](Self::open) when `state.db` could not be opened, for the
    /// reason given.
    ///
    /// # Errors
    /// As [`open`](Self::open).
    pub async fn open_without_device(
        registry: Registry,
        shared: Arc<dyn SettingsStore>,
        reason: String,
    ) -> Result<Self, SettingsBookError> {
        Self::open_with_timeout(registry, shared, Err(reason), STORE_TIMEOUT).await
    }

    /// [`open`](Self::open) with the store timeout given.
    ///
    /// # Errors
    /// As [`open`](Self::open).
    pub async fn open_with_timeout(
        registry: Registry,
        shared: Arc<dyn SettingsStore>,
        state: Result<Arc<dyn StateStore>, String>,
        timeout: Duration,
    ) -> Result<Self, SettingsBookError> {
        let core = Core::load(registry, shared, state, timeout).await?;
        Ok(Self {
            core: Arc::new(core),
        })
    }

    #[must_use]
    pub fn registry(&self) -> &Registry {
        &self.core.registry
    }

    /// Whether device settings can be saved.
    #[must_use]
    pub fn device_available(&self) -> bool {
        self.core.device.is_ok()
    }

    /// The value of `id` for `host` (or the App scope), and where it came
    /// from. O(1) plus one value lookup; never waits for a write.
    ///
    /// # Errors
    /// [`SettingsError::Unknown`] for an id this build does not define.
    pub fn get(
        &self,
        id: &str,
        host: Option<&HostId>,
    ) -> Result<(Value, ValueSource), SettingsError> {
        self.core.get(id, host)
    }

    /// Every setting with its value, in definition order. O(d); never waits
    /// for a write.
    pub fn entries(&self, host: Option<&HostId>) -> Vec<SettingEntry> {
        self.core.entries(host)
    }

    /// Every host override that reads back, so a window can read them all in
    /// one call. O(v) for v stored values (at most 512 per host); never waits
    /// for a write.
    pub fn overrides(&self) -> Vec<HostOverrides> {
        self.core.overrides()
    }

    /// Runs one mutation. Its store calls run on a spawned task that owns the
    /// writer guard and releases it only when they have finished, so the
    /// timeout abandons the wait and nothing else: the next change waits for
    /// this one to settle, and the task publishes its outcome (the new
    /// snapshot on success, nothing on failure) even when the caller has given
    /// up. Reads never take the guard.
    async fn run<T, F>(
        &self,
        job: impl FnOnce(Arc<Core>) -> F + Send + 'static,
    ) -> Result<T, SettingsBookError>
    where
        T: Send + 'static,
        F: Future<Output = Result<T, SettingsBookError>> + Send + 'static,
    {
        let wait = self.core.timeout;
        let guard = timeout(wait, Arc::clone(&self.core.writer).lock_owned())
            .await
            .map_err(|_| SettingsBookError::TimedOut("an earlier change is still being saved"))?;
        let core = Arc::clone(&self.core);
        let task = tokio::spawn(async move {
            let _guard = guard;
            job(core).await
        });
        match timeout(wait, task).await {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(joined)) => Err(SettingsBookError::Store(StoreError::Io(
                std::io::Error::other(joined.to_string()),
            ))),
            Err(_) => Err(SettingsBookError::TimedOut(
                "the settings store did not answer in time",
            )),
        }
    }

    /// Waits up to `wait` for the change in flight, if any, to settle. `true`
    /// when nothing is pending now, so the settings read afterwards are what
    /// the stores hold (a change that failed left them as they were);
    /// `false` when a change is still being saved. This is the completion
    /// signal for a caller that was told a change timed out: it asks again
    /// while the answer is `false`. Never waits for readers.
    pub async fn settled(&self, wait: Duration) -> bool {
        timeout(wait, Arc::clone(&self.core.writer).lock_owned())
            .await
            .is_ok()
    }

    /// Writes `value` in `scope`: the App value, or a host's override.
    /// A write in Host scope never touches the App value.
    ///
    /// # Errors
    /// [`SettingsError`] for an unknown id, a value of the wrong type or
    /// range, or Host scope on a setting without the host flag; the store's
    /// error when the write fails; [`SettingsBookError::TimedOut`] when it
    /// did not finish in time.
    pub async fn write(
        &self,
        scope: &Scope,
        id: &str,
        value: Value,
    ) -> Result<(), SettingsBookError> {
        // Refused before it takes the guard or any I/O.
        let def = *self.core.def(id)?;
        check_value(&def, &value)?;
        let (scope, id) = (scope.clone(), id.to_owned());
        self.run(move |c| async move { c.write(&scope, &id, value).await })
            .await
    }

    /// Compare-and-set in the App scope: sets `id` to `next` (removes its
    /// App value when `next` is `None`) only when its App value, as
    /// [`get`](Self::get) resolves it, is `expected`. A caller that read the
    /// value, built a new one from it and writes it back this way never
    /// overwrites a change saved in between. The comparison and the write run
    /// under the writer lock, so they are one step for every other change of
    /// the book; a change to `settings.json` from outside the book is caught
    /// by the store's own [`StoreError::Conflict`]. O(1) for the comparison,
    /// then the cost of the write.
    ///
    /// # Errors
    /// [`SettingsBookError::Changed`] when the value is not `expected`, and
    /// nothing is written; otherwise as [`write`](Self::write) and
    /// [`reset`](Self::reset).
    pub async fn write_if(
        &self,
        id: &str,
        expected: Value,
        next: Option<Value>,
    ) -> Result<(), SettingsBookError> {
        // Refused before it takes the guard or any I/O.
        let def = *self.core.def(id)?;
        if let Some(value) = &next {
            check_value(&def, value)?;
        }
        let id = id.to_owned();
        self.run(move |c| async move { c.write_if(&id, &expected, next).await })
            .await
    }

    /// Removes a host's override, so the host inherits the App value again.
    ///
    /// # Errors
    /// [`SettingsError`] for an unknown id or one without the host flag.
    pub async fn clear_override(&self, host: &HostId, id: &str) -> Result<(), SettingsBookError> {
        let (host, id) = (host.clone(), id.to_owned());
        self.run(move |c| async move { c.clear_override(&host, &id).await })
            .await
    }

    /// Removes the App value of one setting (this device's value for a
    /// device setting), so it reads its default again. Overrides stay.
    ///
    /// # Errors
    /// [`SettingsError::Unknown`], or the store's error.
    pub async fn reset(&self, id: &str) -> Result<(), SettingsBookError> {
        let id = id.to_owned();
        self.run(move |c| async move { c.reset(&id).await }).await
    }

    /// Drops every override of the hosts for which `keep` is false: the
    /// book does not know the host list, so the caller says which hosts
    /// exist. One file write, and none when nothing is dropped.
    ///
    /// # Errors
    /// The store's error.
    pub async fn retain_hosts(
        &self,
        keep: impl Fn(&HostId) -> bool + Send + 'static,
    ) -> Result<(), SettingsBookError> {
        self.run(move |c| async move { c.retain_hosts(keep).await })
            .await
    }

    /// Drops one host's overrides, for a host that was deleted.
    ///
    /// # Errors
    /// The store's error.
    pub async fn prune_host(&self, host: &HostId) -> Result<(), SettingsBookError> {
        let host = host.clone();
        self.retain_hosts(move |h| *h != host).await
    }

    /// Resets the values of `group` in one scope and leaves other groups and
    /// the other scopes as they are. In App scope that covers the shared App
    /// values and this device's values of the group; in Host scope, that
    /// host's overrides. The shared file is written first, then the device
    /// rows; a failure between them leaves the device rows of the group set
    /// and is reported.
    ///
    /// # Errors
    /// [`SettingsError::UnknownGroup`], or the store's error.
    pub async fn reset_group(&self, scope: &Scope, group: &str) -> Result<(), SettingsBookError> {
        let (scope, group) = (scope.clone(), group.to_owned());
        self.run(move |c| async move { c.reset_group(&scope, &group).await })
            .await
    }

    /// Imports the webview's legacy keys (ADR 0042).
    ///
    /// At most one entry per legacy key is accepted (a repeated key is
    /// refused, so the digest recorded identifies the value imported), a key
    /// that is not a legacy key is ignored before it is hashed, and a value
    /// over [`MAX_VALUE_BYTES`] is kept and reported.
    ///
    /// The marker row in `state.db` holds a digest of each imported key's
    /// text, written only for a value that read back from its store. A key is
    /// imported once: a value that the stores already hold is
    /// never overwritten, so a value the user set in the new Settings
    /// survives a repeated import. Commit order is the shared file, the
    /// device rows, a read-back of both, then the marker, so a stop before it repeats the
    /// whole import harmlessly. A device value and the marker are then made
    /// durable (`StateStore::make_durable`); when that fails no device key is
    /// listed. `delete` lists a key only after the
    /// stores were read back and hold its value, or when the marker already
    /// holds the digest of exactly this text. A key whose text differs from
    /// the marker's digest was changed after the import: it is kept and
    /// reported, never overwritten and never deleted. That is also what an
    /// older build that rewrites a `tauminus.*` key after a downgrade
    /// leaves: the key stays and is reported on every start until it is
    /// removed by hand, because adopting a stale local value silently would
    /// overwrite the newer one.
    ///
    /// Cost: O(k) for k entries, one file write and at most k row writes.
    ///
    /// # Errors
    /// The store's error, or [`SettingsBookError::DeviceUnavailable`] when
    /// `state.db` is not available (the marker lives there); nothing is
    /// deleted then.
    pub async fn import_legacy(
        &self,
        entries: &[LegacyEntry],
    ) -> Result<LegacyReport, SettingsBookError> {
        if entries.len() > LEGACY_KEYS.len() {
            return Err(SettingsError::Limit("legacy entries").into());
        }
        let mut seen = BTreeSet::new();
        for e in entries {
            if legacy_setting(&e.key).is_some() && !seen.insert(e.key.as_str()) {
                return Err(SettingsError::Invalid {
                    id: e.key.clone(),
                    why: "is listed twice".to_owned(),
                }
                .into());
            }
        }
        let entries = entries.to_vec();
        self.run(move |c| async move { c.import_legacy(&entries).await })
            .await
    }
}

#[cfg(test)]
mod tests;
