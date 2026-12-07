// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Settings over IPC (spec 22.2, ADR 0042): read every setting for the App
//! scope or one host, write a value, override it for a host, clear an
//! override, reset a group, and import the webview's old keys.
//!
//! Each change returns the whole list for the scope it changed, so the view
//! never holds a stale copy. The registry has a handful of entries, so the
//! list costs O(d) for d definitions.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use specta::Type;
use specta::datatype::DataType;
use tauminus_app::Files;
use tauminus_app::settings::{LegacyEntry, SettingEntry, SettingsBook, SettingsBookError};
use tauminus_app::state::{QuarantineNotice, StateStore};
use tauminus_domain::HostId;
use tauminus_domain::settings::{
    ApplyMode, Definition, Kind, Scope, SettingsError, Value, ValueSource,
};
use tauri::State;

use crate::ipc::{CommandError, ErrorCode};

/// The settings book, or why it could not be opened. A file at a newer
/// version or one that does not parse is kept as it is and reported; the
/// rest of the app works with the defaults.
pub(crate) enum Settings {
    Ready(Arc<SettingsBook>),
    Unavailable(String),
}

/// `state.db`, opened once for every consumer: the store when it opened, or
/// why it did not, and the quarantine notice that a finished quarantine
/// leaves for the window to show (ADR 0042). Settings use the store; the
/// notice waits for the code that shows it.
#[allow(
    dead_code,
    reason = "read by the workspace restore that shares the store and shows the notice"
)]
pub(crate) struct StateDb {
    pub(crate) store: Result<Arc<dyn StateStore>, String>,
    pub(crate) notice: Option<QuarantineNotice>,
}

impl Settings {
    pub(crate) fn book(&self) -> Result<&SettingsBook, CommandError> {
        match self {
            Self::Ready(book) => Ok(book),
            Self::Unavailable(reason) => {
                Err(CommandError::new(ErrorCode::StoreFailed, reason.clone()))
            }
        }
    }
}

impl From<SettingsBookError> for CommandError {
    fn from(error: SettingsBookError) -> Self {
        let code = match &error {
            SettingsBookError::Settings(
                SettingsError::Unknown(_) | SettingsError::UnknownGroup(_),
            ) => ErrorCode::NotFound,
            SettingsBookError::Settings(SettingsError::Limit(_)) => ErrorCode::LimitReached,
            SettingsBookError::Settings(_) => ErrorCode::InvalidArgument,
            SettingsBookError::Store(_) | SettingsBookError::State(_) => ErrorCode::StoreFailed,
            SettingsBookError::DeviceUnavailable(_) => ErrorCode::Unavailable,
            // The change may still apply; the view retries when it ends.
            SettingsBookError::TimedOut(_) => ErrorCode::Busy,
            SettingsBookError::Changed(_) => ErrorCode::Stale,
        };
        Self::new(code, error.to_string())
    }
}

/// A whole number on the wire: up to 2^53, so a JavaScript number holds it
/// exactly. It is an `f64` in Rust, which specta would type `number | null`
/// (NaN and infinity have no JSON form); the checks in `from_spec` rule them
/// out, so the generated type is a plain `number`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct Whole(f64);

impl Type for Whole {
    fn definition(_: &mut specta::Types) -> DataType {
        DataType::Reference(specta_typescript::define("number"))
    }
}

/// A value on the wire. Whole numbers travel as JavaScript numbers, so they
/// stay within 2^53.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) enum SettingValueSpec {
    Bool(bool),
    Int(Whole),
    Text(String),
}

/// What a setting accepts.
#[derive(Debug, Clone, Serialize, Type)]
#[serde(tag = "type", rename_all = "camelCase")]
pub(crate) enum SettingKindSpec {
    Bool,
    Int { min: Whole, max: Whole },
    Choice { options: Vec<String> },
    Text { max: Whole },
}

#[derive(Debug, Clone, Copy, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ApplyModeSpec {
    Now,
    Apply,
    NewSessions,
    Reconnect,
    Restart,
}

#[derive(Debug, Clone, Copy, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) enum SettingSourceSpec {
    Default,
    App,
    Host,
    Device,
}

/// One setting as Settings shows it: its definition, its value in the
/// scope asked for, and where that value comes from.
#[derive(Debug, Clone, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SettingView {
    pub(crate) id: String,
    pub(crate) group: String,
    pub(crate) kind: SettingKindSpec,
    pub(crate) apply: ApplyModeSpec,
    /// A host may override it.
    pub(crate) host: bool,
    /// Kept on this device and never synced.
    pub(crate) device: bool,
    pub(crate) default: SettingValueSpec,
    pub(crate) value: SettingValueSpec,
    pub(crate) source: SettingSourceSpec,
}

/// One override a host holds.
#[derive(Debug, Clone, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OverrideView {
    pub(crate) id: String,
    pub(crate) value: SettingValueSpec,
}

/// The overrides one host holds, for the readers that resolve a value per host.
#[derive(Debug, Clone, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HostOverridesView {
    pub(crate) host: String,
    pub(crate) values: Vec<OverrideView>,
}

/// The answer to waiting for a change that was still being saved.
#[derive(Debug, Clone, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SettledView {
    /// A change is still being saved: ask again.
    pub(crate) pending: bool,
    /// The settings for the App scope as they are now.
    pub(crate) settings: Vec<SettingView>,
}

/// A legacy webview key and the text it held.
#[derive(Debug, Clone, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LegacyEntryInput {
    pub(crate) key: String,
    pub(crate) value: String,
}

#[derive(Debug, Clone, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LegacyKeptView {
    pub(crate) key: String,
    pub(crate) why: String,
}

/// What an import did: the keys the webview may delete, and the keys it
/// must keep, with why.
#[derive(Debug, Clone, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LegacyReportView {
    pub(crate) delete: Vec<String>,
    pub(crate) kept: Vec<LegacyKeptView>,
}

/// How long one `settings_settled` call waits for a change in flight.
const SETTLE_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

const MAX_SAFE: f64 = 9_007_199_254_740_991.0;

fn invalid(error: impl std::fmt::Display) -> CommandError {
    CommandError::new(ErrorCode::InvalidArgument, error.to_string())
}

#[allow(
    clippy::cast_precision_loss,
    reason = "bounded to 2^53 by the registry"
)]
fn number(n: i64) -> Whole {
    Whole(n as f64)
}

fn to_spec(value: &Value) -> SettingValueSpec {
    match value {
        Value::Bool(b) => SettingValueSpec::Bool(*b),
        Value::Int(i) => SettingValueSpec::Int(number(*i)),
        // The registry never holds an opaque value for a known id.
        Value::Text(t) | Value::Opaque(t) => SettingValueSpec::Text(t.clone()),
    }
}

#[allow(
    clippy::cast_possible_truncation,
    reason = "whole and within 2^53, checked"
)]
fn from_spec(spec: SettingValueSpec) -> Result<Value, CommandError> {
    Ok(match spec {
        SettingValueSpec::Bool(b) => Value::Bool(b),
        SettingValueSpec::Text(t) => Value::Text(t),
        SettingValueSpec::Int(Whole(n)) => {
            if !n.is_finite() || n.fract().abs() > 0.0 || n.abs() > MAX_SAFE {
                return Err(invalid("a whole number is expected"));
            }
            Value::Int(n as i64)
        }
    })
}

fn kind(kind: &Kind) -> SettingKindSpec {
    match kind {
        Kind::Bool => SettingKindSpec::Bool,
        Kind::Int { min, max } => SettingKindSpec::Int {
            min: number(*min),
            max: number(*max),
        },
        Kind::Choice(options) => SettingKindSpec::Choice {
            options: options.iter().map(|o| (*o).to_owned()).collect(),
        },
        Kind::Text { max, .. } => SettingKindSpec::Text {
            max: number(i64::try_from(*max).unwrap_or(i64::MAX)),
        },
    }
}

pub(crate) fn view_of(entry: &SettingEntry) -> SettingView {
    let Definition {
        id,
        group,
        kind: k,
        default,
        apply,
        host,
        device,
    } = entry.def;
    SettingView {
        id: id.to_owned(),
        group: group.to_owned(),
        kind: kind(&k),
        apply: match apply {
            ApplyMode::Now => ApplyModeSpec::Now,
            ApplyMode::Apply => ApplyModeSpec::Apply,
            ApplyMode::NewSessions => ApplyModeSpec::NewSessions,
            ApplyMode::Reconnect => ApplyModeSpec::Reconnect,
            ApplyMode::Restart => ApplyModeSpec::Restart,
        },
        host,
        device,
        default: to_spec(&default.value()),
        value: to_spec(&entry.value),
        source: match entry.source {
            ValueSource::Default => SettingSourceSpec::Default,
            ValueSource::App => SettingSourceSpec::App,
            ValueSource::Host => SettingSourceSpec::Host,
            ValueSource::Device => SettingSourceSpec::Device,
        },
    }
}

fn host_id(host: &str) -> Result<HostId, CommandError> {
    HostId::parse(host).map_err(invalid)
}

fn list_for(book: &SettingsBook, host: Option<&HostId>) -> Vec<SettingView> {
    book.entries(host).iter().map(view_of).collect()
}

/// Every setting with its value for the App scope, or for the host `host`
/// names (its override, else the App value, else the default).
#[tauri::command]
#[specta::specta]
pub(crate) async fn settings_list(
    settings: State<'_, Settings>,
    host: Option<String>,
) -> Result<Vec<SettingView>, CommandError> {
    let book = settings.book()?;
    let host = host.as_deref().map(host_id).transpose()?;
    Ok(list_for(book, host.as_ref()))
}

/// Every override that hosts hold, in one call: what a terminal needs to
/// resolve a setting for its own host (spec 22.2-R1). A host with no override
/// is absent, and a value that no longer fits its setting is left out.
#[tauri::command]
#[specta::specta]
pub(crate) async fn settings_overrides(
    settings: State<'_, Settings>,
) -> Result<Vec<HostOverridesView>, CommandError> {
    Ok(settings
        .book()?
        .overrides()
        .into_iter()
        .map(|held| HostOverridesView {
            host: held.host.as_str().to_owned(),
            values: held
                .values
                .iter()
                .map(|(id, value)| OverrideView {
                    id: (*id).to_owned(),
                    value: to_spec(value),
                })
                .collect(),
        })
        .collect())
}

/// Waits up to 30 s for the change that was still being saved when its
/// command answered Busy, then returns whether one is still pending and the
/// settings now. The view asks again while `pending` is true.
#[tauri::command]
#[specta::specta]
pub(crate) async fn settings_settled(
    settings: State<'_, Settings>,
    files: State<'_, Arc<Files>>,
) -> Result<SettledView, CommandError> {
    let book = settings.book()?;
    let settled = book.settled(SETTLE_WAIT).await;
    crate::files::apply_settings(book, &files);
    Ok(SettledView {
        pending: !settled,
        settings: list_for(book, None),
    })
}

/// Sets a value in the App scope. A device setting is kept on this device.
#[tauri::command]
#[specta::specta]
pub(crate) async fn settings_set(
    settings: State<'_, Settings>,
    files: State<'_, Arc<Files>>,
    id: String,
    value: SettingValueSpec,
) -> Result<Vec<SettingView>, CommandError> {
    let book = settings.book()?;
    book.write(&Scope::App, &id, from_spec(value)?).await?;
    crate::files::apply_settings(book, &files);
    Ok(list_for(book, None))
}

/// Sets a value in the App scope, or removes it when `value` is absent, only
/// when the App value is `expected` now: a compare-and-set, so a view that
/// builds the new value from the one it read never overwrites a change saved
/// in between. Answers `Stale` and saves nothing when the value differs.
#[tauri::command]
#[specta::specta]
pub(crate) async fn settings_set_if(
    settings: State<'_, Settings>,
    files: State<'_, Arc<Files>>,
    id: String,
    expected: SettingValueSpec,
    value: Option<SettingValueSpec>,
) -> Result<Vec<SettingView>, CommandError> {
    let book = settings.book()?;
    let next = value.map(from_spec).transpose()?;
    book.write_if(&id, from_spec(expected)?, next).await?;
    crate::files::apply_settings(book, &files);
    Ok(list_for(book, None))
}

/// Removes the App value of one setting, so it reads its default again.
/// Host overrides stay.
#[tauri::command]
#[specta::specta]
pub(crate) async fn settings_reset(
    settings: State<'_, Settings>,
    files: State<'_, Arc<Files>>,
    id: String,
) -> Result<Vec<SettingView>, CommandError> {
    let book = settings.book()?;
    book.reset(&id).await?;
    crate::files::apply_settings(book, &files);
    Ok(list_for(book, None))
}

/// Overrides a setting for one host. Refused for a setting that is not
/// overridable per host. The App value does not change.
#[tauri::command]
#[specta::specta]
pub(crate) async fn settings_override(
    settings: State<'_, Settings>,
    hosts: State<'_, crate::hosts::Hosts>,
    host: String,
    id: String,
    value: SettingValueSpec,
) -> Result<Vec<SettingView>, CommandError> {
    let book = settings.book()?;
    let host = host_id(&host)?;
    // An override is for a saved host; the book does not know the host list.
    if hosts.book()?.address(&host).await.is_none() {
        return Err(CommandError::new(
            ErrorCode::NotFound,
            format!("no saved host {host}"),
        ));
    }
    book.write(&Scope::Host(host.clone()), &id, from_spec(value)?)
        .await?;
    Ok(list_for(book, Some(&host)))
}

/// Removes a host's override, so the host inherits the App value again.
#[tauri::command]
#[specta::specta]
pub(crate) async fn settings_clear_override(
    settings: State<'_, Settings>,
    host: String,
    id: String,
) -> Result<Vec<SettingView>, CommandError> {
    let book = settings.book()?;
    let host = host_id(&host)?;
    book.clear_override(&host, &id).await?;
    Ok(list_for(book, Some(&host)))
}

/// Resets one group in one scope: the App scope when `host` is absent, else
/// that host's overrides. Other groups and the other scopes stay.
#[tauri::command]
#[specta::specta]
pub(crate) async fn settings_reset_group(
    settings: State<'_, Settings>,
    files: State<'_, Arc<Files>>,
    host: Option<String>,
    group: String,
) -> Result<Vec<SettingView>, CommandError> {
    let book = settings.book()?;
    let host = host.as_deref().map(host_id).transpose()?;
    let scope = host.clone().map_or(Scope::App, Scope::Host);
    book.reset_group(&scope, &group).await?;
    crate::files::apply_settings(book, &files);
    Ok(list_for(book, host.as_ref()))
}

/// Imports the old webview keys once. The webview deletes exactly the keys
/// in `delete`, after this returns.
#[tauri::command]
#[specta::specta]
pub(crate) async fn settings_import_legacy(
    settings: State<'_, Settings>,
    files: State<'_, Arc<Files>>,
    entries: Vec<LegacyEntryInput>,
) -> Result<LegacyReportView, CommandError> {
    let book = settings.book()?;
    let entries: Vec<LegacyEntry> = entries
        .into_iter()
        .map(|e| LegacyEntry {
            key: e.key,
            value: e.value,
        })
        .collect();
    let report = book.import_legacy(&entries).await?;
    crate::files::apply_settings(book, &files);
    Ok(LegacyReportView {
        delete: report.delete,
        kept: report
            .kept
            .into_iter()
            .map(|k| LegacyKeptView {
                key: k.key,
                why: k.why,
            })
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use tauminus_app::ports::StoreError;
    use tauminus_app::state::StateError;
    use tauminus_domain::settings::SettingsError;

    use super::*;

    fn code(error: SettingsBookError) -> ErrorCode {
        CommandError::from(error).code
    }

    /// Every variant of the book's error maps to a code, and a change that
    /// timed out says it may still apply.
    #[test]
    fn book_errors_map_to_codes() {
        let timed_out = CommandError::from(SettingsBookError::TimedOut(
            "the settings store did not answer in time",
        ));
        assert_eq!(timed_out.code, ErrorCode::Busy);
        assert!(
            timed_out.message.contains("may still apply"),
            "{}",
            timed_out.message
        );

        let unknown = SettingsError::Unknown("x".into());
        assert_eq!(
            code(SettingsBookError::Settings(unknown)),
            ErrorCode::NotFound
        );
        let group = SettingsError::UnknownGroup("x".into());
        assert_eq!(
            code(SettingsBookError::Settings(group)),
            ErrorCode::NotFound
        );
        let limit = SettingsError::Limit("x");
        assert_eq!(
            code(SettingsBookError::Settings(limit)),
            ErrorCode::LimitReached
        );
        let host = SettingsError::NotPerHost("x".into());
        assert_eq!(
            code(SettingsBookError::Settings(host)),
            ErrorCode::InvalidArgument
        );
        assert_eq!(
            code(SettingsBookError::Store(StoreError::Conflict)),
            ErrorCode::StoreFailed
        );
        assert_eq!(
            code(SettingsBookError::State(StateError::Closed)),
            ErrorCode::StoreFailed
        );
        assert_eq!(
            code(SettingsBookError::DeviceUnavailable("x".into())),
            ErrorCode::Unavailable
        );
        assert_eq!(
            code(SettingsBookError::Changed("x".into())),
            ErrorCode::Stale
        );
    }

    /// The webview's fake settings (`fake-settings.ts`) must hold the same
    /// definition as the registry for every Terminal and Connections setting,
    /// so a test that passes against the fake means what it says.
    #[test]
    fn the_fake_registry_matches_the_terminal_and_connection_definitions() {
        use tauminus_domain::settings::{DefaultValue, Registry};
        let fake: String = include_str!("../../src/ipc/fake-settings.ts")
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        let quoted = |t: &str| format!("\"{t}\"");
        let registry = Registry::builtin();
        let mut checked = 0;
        for def in registry
            .definitions()
            .filter(|d| d.group == "terminal" || d.group == "connections")
        {
            let kind = match def.kind {
                Kind::Bool => "{type:\"bool\"}".to_owned(),
                Kind::Int { min, max } => format!("{{type:\"int\",min:{min},max:{max}}}"),
                Kind::Choice(options) => format!(
                    "{{type:\"choice\",options:[{}]}}",
                    options
                        .iter()
                        .map(|o| quoted(o))
                        .collect::<Vec<_>>()
                        .join(",")
                ),
                Kind::Text { max, .. } => format!("{{type:\"text\",max:{max}}}"),
            };
            let default = match def.default {
                DefaultValue::Bool(b) => b.to_string(),
                DefaultValue::Int(i) => i.to_string(),
                DefaultValue::Text(t) => quoted(t),
            };
            let apply = match def.apply {
                ApplyMode::Now => "now",
                ApplyMode::Apply => "apply",
                ApplyMode::NewSessions => "newSessions",
                ApplyMode::Reconnect => "reconnect",
                ApplyMode::Restart => "restart",
            };
            let expected = format!(
                "id:{id},group:{group},kind:{kind},default:{default},apply:{apply},host:{host},device:{device},",
                id = quoted(def.id),
                group = quoted(def.group),
                apply = quoted(apply),
                host = def.host,
                device = def.device,
            );
            let expected: String = expected.chars().filter(|c| !c.is_whitespace()).collect();
            assert!(
                fake.contains(&expected),
                "fake-settings.ts differs for {}: {expected}",
                def.id
            );
            checked += 1;
        }
        assert_eq!(checked, 19);
    }
}
