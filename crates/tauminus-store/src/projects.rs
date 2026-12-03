// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The `projects.json` format, version 1 (ADR 0042). As with hosts, an older
//! build refuses a newer file instead of dropping what it does not know.
//!
//! A path carries its OS family in its first character, so the file holds no
//! separate field for it: `/` is POSIX, a drive letter or `\\` is Windows.
//!
//! The file has two sections. `projects` holds the projects of saved hosts:
//! the document sync reads and merges. `local` holds the projects of This
//! computer, whose paths mean nothing on another device. Sync reads
//! [`ProjectList::synced`] and writes back through
//! [`ProjectList::replace_synced`], so it never sees or drops `local`.
//!
//! `order` is read as any JSON number and clamped into 0 to `u32::MAX`; the
//! list then renumbers it from 0 per host, so one odd value (negative, a
//! fraction, huge) repairs like a tie or a gap instead of making the file
//! unreadable.

use serde::{Deserialize, Serialize};
use tauminus_domain::{
    HOME_ID, HostId, HostPath, HostRef, Label, Project, ProjectId, ProjectList, ProjectOrigin,
};

pub(crate) const VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    version: u32,
    #[serde(default)]
    projects: Vec<ProjectRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    local: Vec<LocalRecord>,
}

/// Only the version, read before the rest so a newer file that also adds a
/// field is reported by its version.
#[derive(Deserialize)]
struct Version {
    version: u32,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ProjectRecord {
    id: String,
    /// A saved host's id.
    host: String,
    path: String,
    name: String,
    origin: OriginRecord,
    order: f64,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LocalRecord {
    id: String,
    path: String,
    name: String,
    origin: OriginRecord,
    order: f64,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
enum OriginRecord {
    Manual,
    Herdr { space: String },
    AssignSession,
}

fn origin_record(origin: &ProjectOrigin) -> OriginRecord {
    match origin {
        ProjectOrigin::Manual => OriginRecord::Manual,
        ProjectOrigin::Herdr { space } => OriginRecord::Herdr {
            space: space.clone(),
        },
        ProjectOrigin::AssignSession => OriginRecord::AssignSession,
    }
}

/// O(n + total path length).
pub(crate) fn to_json(list: &ProjectList) -> Result<Vec<u8>, serde_json::Error> {
    encode(list, true)
}

pub(crate) fn synced_to_json(list: &ProjectList) -> Result<Vec<u8>, serde_json::Error> {
    encode(list, false)
}

fn encode(list: &ProjectList, include_local: bool) -> Result<Vec<u8>, serde_json::Error> {
    let file = File {
        version: VERSION,
        projects: list
            .synced()
            .filter_map(|p| match &p.host {
                HostRef::Saved(host) => Some(ProjectRecord {
                    id: p.id.to_string(),
                    host: host.to_string(),
                    path: p.path.as_str().to_owned(),
                    name: p.name.as_str().to_owned(),
                    origin: origin_record(&p.origin),
                    order: f64::from(p.order),
                }),
                HostRef::Local => None,
            })
            .collect(),
        local: list
            .local()
            .filter(|_| include_local)
            .map(|p| LocalRecord {
                id: p.id.to_string(),
                path: p.path.as_str().to_owned(),
                name: p.name.as_str().to_owned(),
                origin: origin_record(&p.origin),
                order: f64::from(p.order),
            })
            .collect(),
    };
    let mut bytes = serde_json::to_vec_pretty(&file)?;
    bytes.push(b'\n');
    Ok(bytes)
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "clamped into 0..=u32::MAX first; a NaN cannot come from JSON"
)]
fn order_of(order: f64) -> u32 {
    order.clamp(0.0, f64::from(u32::MAX)) as u32
}

/// Checks every project as the domain does: ids, paths, names, limits.
/// O(n log n + total path length).
pub(crate) fn from_json(bytes: &[u8]) -> Result<ProjectList, String> {
    decode(bytes, true)
}

pub(crate) fn synced_from_json(bytes: &[u8]) -> Result<ProjectList, String> {
    decode(bytes, false)
}

fn decode(bytes: &[u8], include_local: bool) -> Result<ProjectList, String> {
    let found: Version = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    if found.version != VERSION {
        return Err(format!(
            "it is version {}, and this build reads version {VERSION}; update Tauminus",
            found.version
        ));
    }
    let file: File = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    if !include_local && !file.local.is_empty() {
        return Err("This computer's projects cannot be synced".into());
    }
    let err = |what: &str, e: &dyn std::fmt::Display| format!("{what}: {e}");
    let read = |id: String,
                host: HostRef,
                path: String,
                name: String,
                origin: OriginRecord,
                order: f64| {
        let id = ProjectId::parse(&id).map_err(|e| err("project id", &e))?;
        if id.as_str() == HOME_ID {
            return Err(err("project id", &"home is reserved"));
        }
        Ok(Project {
            id,
            host,
            path: HostPath::parse_stored(&path).map_err(|e| err("project path", &e))?,
            name: Label::parse(&name).map_err(|e| err("project name", &e))?,
            origin: match origin {
                OriginRecord::Manual => ProjectOrigin::Manual,
                OriginRecord::Herdr { space } => {
                    ProjectOrigin::herdr(&space).map_err(|e| err("project origin", &e))?
                }
                OriginRecord::AssignSession => ProjectOrigin::AssignSession,
            },
            order: order_of(order),
        })
    };
    let mut projects = Vec::with_capacity(file.projects.len() + file.local.len());
    for r in file.projects {
        let host = HostId::parse(&r.host).map_err(|e| err("project host", &e))?;
        projects.push(read(
            r.id,
            HostRef::Saved(host),
            r.path,
            r.name,
            r.origin,
            r.order,
        )?);
    }
    for r in file.local {
        projects.push(read(
            r.id,
            HostRef::Local,
            r.path,
            r.name,
            r.origin,
            r.order,
        )?);
    }
    ProjectList::new(projects).map_err(|e| e.to_string())
}
