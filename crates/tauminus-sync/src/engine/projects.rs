// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The saved-host project document has its own version and sealed files, so
//! a legacy device can keep syncing without replacing any project records.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tauminus_domain::ProjectList;

use super::{
    Clash, Clock, Doc, Flat, Inner, JoinInput, Read, State, SyncData, SyncError, interchange,
    join_docs, json_flat, short,
};
use crate::flat::{PROJECT_KINDS, unflatten};

const FIELDS: [&str; 5] = ["host", "path", "name", "origin", "order"];

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Metadata {
    /// Legacy builds forget this flag when rewriting the state, so our next
    /// sync rereads projects and republishes any projects they left locally.
    pub(super) enabled: bool,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub(super) newer: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub(super) retry: BTreeSet<String>,
}

#[derive(Default)]
pub(super) struct Files {
    pub(super) base: Option<Doc>,
    staged: Option<Doc>,
}

pub(super) fn is_record(key: &str) -> bool {
    key.starts_with("project:")
}

#[derive(Serialize)]
pub(super) struct DocumentsOut<'a> {
    projects: ProjectDocument<'a>,
}

#[derive(Serialize)]
struct ProjectDocument<'a> {
    version: u32,
    doc: &'a Doc,
}

impl<'a> DocumentsOut<'a> {
    pub(super) fn of(doc: &'a Doc) -> Option<Self> {
        (!doc.records.is_empty()).then_some(Self {
            projects: ProjectDocument {
                version: interchange::PROJECTS_VERSION,
                doc,
            },
        })
    }
}

#[derive(Default, Deserialize)]
pub(super) struct DocumentsIn {
    // The version must be checked before interpreting a possibly newer doc.
    projects: Option<Value>,
}

impl Read {
    pub(super) fn merge_projects(&mut self, device: &str, documents: DocumentsIn) {
        let Some(Value::Object(mut projects)) = documents.projects else {
            return;
        };
        if projects.get("version").and_then(Value::as_u64)
            > Some(u64::from(interchange::PROJECTS_VERSION))
        {
            if self.newer_projects.insert(device.to_owned()) {
                self.notices.push(format!(
                    "device {} uses a newer project format; update Tauminus to sync its projects",
                    short(device)
                ));
            }
            return;
        }
        match projects
            .remove("doc")
            .and_then(|doc| serde_json::from_value::<Doc>(doc).ok())
        {
            Some(mut doc)
                if projects
                    .get("version")
                    .and_then(Value::as_u64)
                    .is_some_and(|v| v > 0) =>
            {
                doc.records.retain(|key, _| is_record(key));
                self.projects.merge(&doc);
                self.project_sources.insert(device.to_owned());
            }
            _ => self.notices.push(format!(
                "device {} sent an unreadable project document",
                short(device)
            )),
        }
    }
}

impl Inner {
    pub(super) fn projects_path(&self, kind: &str) -> PathBuf {
        self.state_path.with_extension(format!("projects.{kind}"))
    }

    pub(super) fn load_project_docs(
        &self,
        on_disk: bool,
        available: bool,
    ) -> Result<Files, SyncError> {
        if !on_disk {
            return Ok(Files::default());
        }
        Ok(Files {
            base: self.load_doc(&self.projects_path("doc"), "projects.doc")?,
            staged: if available {
                self.load_doc(&self.projects_path("staged"), "projects.staged")?
            } else {
                None
            },
        })
    }

    pub(super) fn prepare_projects(
        &self,
        state: &mut State,
        read: &mut Read,
        encoded: &[u8],
        files: Files,
        local: &mut SyncData,
        now: u64,
    ) -> Result<Prepared, SyncError> {
        let first = files.base.is_none();
        state.projects = files.base.unwrap_or_default();
        let mut prepared = Prepared {
            doc: None,
            edited: !local.projects_unavailable
                && !state.project_sync.enabled
                && !state.projects.records.is_empty(),
            clashes: Vec::new(),
            notices: Vec::new(),
            metadata: Metadata {
                enabled: !local.projects_unavailable,
                newer: std::mem::take(&mut read.newer_projects),
                retry: BTreeSet::new(),
            },
        };
        if local.projects_unavailable {
            return Ok(prepared);
        }
        prepared.metadata.retry.extend(
            state
                .project_sync
                .retry
                .iter()
                .filter(|device| read.seen.contains_key(*device) && !read.from.contains(*device))
                .cloned(),
        );
        match merge(
            state,
            &read.projects,
            encoded,
            files.staged.as_ref(),
            first,
            &mut local.projects,
            now,
        ) {
            Ok(merged) => {
                prepared.edited |= merged.edited;
                let path = self.projects_path("staged");
                if merged.doc != state.projects || path.is_file() {
                    self.save_local(&path, "projects.staged", &merged.doc)?;
                }
                state.clock = merged.clock;
                prepared.doc = Some(merged.doc);
                prepared.notices = merged.notices;
                prepared.clashes = merged.clashes;
            }
            Err(reason) => {
                prepared
                    .notices
                    .push(format!("projects could not be synced: {reason}"));
                prepared.metadata.retry.append(&mut read.project_sources);
            }
        }
        Ok(prepared)
    }
}

pub(super) struct Prepared {
    pub(super) doc: Option<Doc>,
    pub(super) edited: bool,
    pub(super) clashes: Vec<Clash>,
    pub(super) notices: Vec<String>,
    pub(super) metadata: Metadata,
}

fn list(doc: &Doc) -> Result<ProjectList, String> {
    let flat = doc
        .records
        .iter()
        .filter(|(_, record)| record.alive())
        .map(|(key, record)| {
            let values = FIELDS
                .iter()
                .filter_map(|&name| Some((name.to_owned(), record.fields.get(name)?.value.clone())))
                .collect();
            (key.clone(), values)
        })
        .collect();
    let mut file = unflatten(&flat, &PROJECT_KINDS);
    file.insert("version".into(), json!(interchange::PROJECTS_VERSION));
    let bytes = serde_json::to_vec(&file).map_err(|e| e.to_string())?;
    interchange::projects_from_json(&bytes)
}

fn project_flat(bytes: &[u8]) -> Result<Flat, String> {
    if bytes.is_empty() {
        Ok(Flat::new())
    } else {
        json_flat(bytes, &PROJECT_KINDS).map_err(|e| e.to_string())
    }
}

fn projection(doc: &Doc) -> Result<Flat, String> {
    project_flat(&interchange::projects_to_json(&list(doc)?)?)
}

type HostOrder<'a> = Vec<(&'a str, f64)>;

fn orders(flat: &Flat) -> BTreeMap<&str, HostOrder<'_>> {
    let mut hosts = BTreeMap::<_, Vec<_>>::new();
    for (key, fields) in flat {
        if let (Some(host), Some(order)) = (
            fields.get("host").and_then(Value::as_str),
            fields.get("order").and_then(Value::as_f64),
        ) {
            hosts.entry(host).or_default().push((key.as_str(), order));
        }
    }
    for order in hosts.values_mut() {
        order.sort_unstable_by(|a, b| a.1.total_cmp(&b.1).then(a.0.cmp(b.0)));
    }
    hosts
}

fn retained_prefix(current: &[(&str, f64)], previous: &[(&str, f64)]) -> Option<usize> {
    let positions: BTreeMap<_, _> = previous
        .iter()
        .enumerate()
        .map(|(i, &(id, _))| (id, i))
        .collect();
    let mut last = None;
    let mut retained = 0;
    for (index, &(id, _)) in current.iter().enumerate() {
        if let Some(position) = positions.get(id).copied() {
            // A new project interleaved among existing ones was explicitly moved.
            if index != retained || last.is_some_and(|last| position <= last) {
                return None;
            }
            last = Some(position);
            retained += 1;
        }
    }
    Some(retained)
}

fn raw_orders(
    current: &[(&str, f64)],
    retained: usize,
    source: &Doc,
) -> Option<Vec<(String, Value)>> {
    let (existing, appended) = current.split_at(retained);
    let mut updates = Vec::with_capacity(current.len());
    let mut next = 0.0_f64;
    for &(id, _) in existing {
        let order = &source.records.get(id)?.fields.get("order")?.value;
        next = next.max(order.as_f64()?.floor() + 1.0);
        updates.push((id.to_owned(), order.clone()));
    }
    for &(id, disk_order) in appended {
        let order = next.max(disk_order);
        if order > f64::from(u32::MAX) {
            // The stored ranks have run out of room, so use the compact disk order.
            return None;
        }
        updates.push((id.to_owned(), Value::from(order)));
        next = order + 1.0;
    }
    Some(updates)
}

/// Compare the disk to the normalized view of each doc. Keep raw ranks
/// whenever that host's order agrees, and keep opaque fields across saves.
fn carry_cells(flat: &mut Flat, base: &Doc, staged: Option<&Doc>) -> Result<(), String> {
    let base_view = projection(base)?;
    let staged_view = staged.map(projection).transpose()?.unwrap_or_default();
    let current = orders(flat);
    let base_orders = orders(&base_view);
    let staged_orders = orders(&staged_view);
    let mut order_updates: BTreeMap<_, _> = current
        .into_iter()
        .filter_map(|(host, order)| {
            let base = base_orders
                .get(host)
                .and_then(|previous| retained_prefix(&order, previous))
                .map(|count| (count, base));
            let stage = staged
                .zip(staged_orders.get(host))
                .and_then(|(doc, previous)| {
                    retained_prefix(&order, previous).map(|count| (count, doc))
                });
            // Prefer the staged merge when it can account for more of what was saved.
            let (count, source) = match (base, stage) {
                (Some(base), Some(stage)) if base.0 < stage.0 => stage,
                (Some(base), _) => base,
                (None, stage) => stage?,
            };
            raw_orders(&order, count, source)
        })
        .flatten()
        .collect();

    for (key, fields) in flat {
        let base_record = base.records.get(key).filter(|r| r.alive());
        let staged_record = staged
            .and_then(|doc| doc.records.get(key))
            .filter(|r| r.alive());
        if let Some(order) = order_updates.remove(key) {
            fields.insert("order".into(), order);
        }
        for field in ["host", "path", "name", "origin"] {
            for (view, record) in [(&base_view, base_record), (&staged_view, staged_record)] {
                let canonical = view.get(key).and_then(|r| r.get(field));
                if canonical.is_some()
                    && fields.get(field) == canonical
                    && let Some(cell) = record.and_then(|r| r.fields.get(field))
                {
                    fields.insert(field.into(), cell.value.clone());
                    break;
                }
            }
        }
        for record in [base_record, staged_record].into_iter().flatten() {
            for (field, cell) in &record.fields {
                if !FIELDS.contains(&field.as_str()) {
                    fields
                        .entry(field.clone())
                        .or_insert_with(|| cell.value.clone());
                }
            }
        }
    }
    Ok(())
}

struct MergedProjects {
    doc: Doc,
    clashes: Vec<Clash>,
    edited: bool,
    clock: Clock,
    notices: Vec<String>,
}

fn merge(
    state: &State,
    theirs: &Doc,
    encoded: &[u8],
    staged: Option<&Doc>,
    first: bool,
    local: &mut ProjectList,
    now: u64,
) -> Result<MergedProjects, String> {
    let mut clock = state.clock.clone();
    let mut notices = Vec::new();
    let mut flat = project_flat(encoded)?;
    let stamp_base = if first { theirs } else { &state.projects };
    carry_cells(&mut flat, stamp_base, staged)?;
    let (doc, clashes, edited) = join_docs(
        JoinInput {
            base: &state.projects,
            theirs,
            flat: &flat,
            staged,
            first,
        },
        &state.device,
        &mut clock,
        now,
        &mut notices,
    );
    local
        .replace_synced(list(&doc)?.synced().cloned().collect())
        .map_err(|e| e.to_string())?;
    Ok(MergedProjects {
        doc,
        clashes,
        edited,
        clock,
        notices,
    })
}
