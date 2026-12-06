// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Herdr in the inventory (spec 5-R5, 6.4-R5, ADR 0044).
//!
//! [`read`] turns the socket snapshot of a host's Herdr core into the Herdr
//! part of the host's inventory. [`place_spaces`] then places the terminals of
//! each Herdr space together, by the folder they share:
//!
//! 1. A mapping the user confirmed wins, as for any session.
//! 2. A terminal whose metadata could not be read is Unassigned with
//!    "Metadata unavailable". It stays listed, so it can be attached by hand.
//! 3. The live terminals of one space (one core, one `herdr.space` label) that
//!    share a folder go where that folder goes: to the project that holds it,
//!    or, when no project does, to the space itself, which the tree shows as a
//!    project of the host with origin Herdr. Nothing is stored for it: it
//!    lasts while the space is live, until the user acts on it (5-R4).
//! 4. The terminals of a space with no shared folder are Unassigned with that
//!    reason. A terminal with no space is placed by its folder like any
//!    session, and is Unassigned with that reason when no project holds it.
//!
//! Cost: [`read`] is O(S) for S terminals. [`place_spaces`] is O(S log G) for
//! G spaces, after the O(S x P) placement of each session.

use std::collections::BTreeMap;

use tauminus_domain::{
    DiscoveredSession, HostPath, MAX_PATH, OsFamily, Placement, RuntimeInstance, RuntimeKind,
    UnassignedReason, Window, shown_text,
};

use super::model::{MAX_NAME_CHARS, RuntimeFact, RuntimeState, SessionRecord};
use crate::host_links::{HerdrScan, HerdrSession};

/// What one Herdr read leaves in the inventory: the runtime's fact, and its
/// sessions when the core was asked for them. A core that needs an update is
/// not, so the sessions found before are kept (`None`).
#[must_use]
pub fn read(scan: HerdrScan) -> (RuntimeFact, Option<Vec<SessionRecord>>) {
    let fact = |state, version| RuntimeFact {
        kind: RuntimeKind::Herdr,
        state,
        version,
        observed_ms: None,
        session_list_complete: None,
    };
    match scan {
        HerdrScan::Absent => (fact(RuntimeState::Absent, None), Some(Vec::new())),
        HerdrScan::NeedsUpdate { version } => {
            (fact(RuntimeState::NeedsUpdate, Some(version)), None)
        }
        HerdrScan::Running { version, sessions } => (
            fact(RuntimeState::Running, Some(version)),
            Some(sessions.into_iter().map(record).collect()),
        ),
    }
}

/// One live terminal as a session with one window: the folder it runs in.
/// Text the core wrote is kept only as it may be shown; a name that shows as
/// nothing gives way to the terminal's address.
fn record(terminal: HerdrSession) -> SessionRecord {
    let address = terminal.key.runtime_id.as_str().to_owned();
    let name = terminal
        .name
        .as_deref()
        .map(|name| shown_text(name, MAX_NAME_CHARS).trim().to_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or(address);
    let space = terminal
        .space()
        .filter(|space| space.chars().count() <= MAX_NAME_CHARS && plain(space))
        .map(str::to_owned);
    let windows = if terminal.metadata_unavailable {
        Vec::new()
    } else {
        vec![Window {
            index: 0,
            // A Herdr terminal has no runtime window id.
            id: None,
            name: name.clone(),
            start_dir: terminal.cwd.as_deref().and_then(directory),
            current_dir: terminal.current_dir.as_deref().and_then(directory),
        }]
    };
    SessionRecord {
        session: DiscoveredSession {
            key: terminal.key,
            name,
            // The adapter reads Herdr on POSIX hosts only (ADR 0044).
            os: OsFamily::Posix,
            home: None,
            windows,
        },
        witness: terminal.created_ms.unwrap_or(0),
        attached: 0,
        panes: Vec::new(),
        space,
        metadata_unavailable: terminal.metadata_unavailable,
    }
}

/// Text with nothing a host could hide or reorder in it.
fn plain(text: &str) -> bool {
    shown_text(text, usize::MAX) == text
}

/// A folder the core wrote, kept only when it is shown as it is and fits the
/// path limit.
fn directory(text: &str) -> Option<String> {
    (!text.is_empty() && text.len() <= MAX_PATH && plain(text)).then(|| text.to_owned())
}

fn confirmed(placement: &Placement) -> bool {
    matches!(
        placement,
        Placement::Project {
            confirmed: true,
            ..
        }
    )
}

/// The one folder every member of a space starts in, normalised, or `None`
/// when they do not share one. Folders compare as paths.
fn shared_folder(sessions: &[SessionRecord], members: &[usize]) -> Option<String> {
    let mut shared: Option<HostPath> = None;
    for &at in members {
        let text = sessions[at]
            .session
            .windows
            .first()
            .and_then(|window| window.start_dir.as_deref())?;
        let path = HostPath::parse(OsFamily::Posix, text).ok()?;
        match &shared {
            None => shared = Some(path),
            Some(first) if *first == path => {}
            Some(_) => return None,
        }
    }
    shared.map(|path| path.as_str().to_owned())
}

/// Places the Herdr terminals of `sessions` by their space, over the
/// placement each one got on its own (`placements`, in the same order). See
/// the module's rules.
pub fn place_spaces(sessions: &[SessionRecord], placements: &mut [Placement]) {
    let mut spaces: BTreeMap<(&RuntimeInstance, &str), Vec<usize>> = BTreeMap::new();
    for (at, record) in sessions.iter().enumerate() {
        if record.session.key.kind() != RuntimeKind::Herdr {
            continue;
        }
        if record.metadata_unavailable && !confirmed(&placements[at]) {
            placements[at] = Placement::Unassigned {
                reason: UnassignedReason::MetadataUnavailable,
            };
            continue;
        }
        match &record.space {
            Some(space) => spaces
                .entry((&record.session.key.instance, space.as_str()))
                .or_default()
                .push(at),
            None => {
                if matches!(
                    placements[at],
                    Placement::Unassigned {
                        reason: UnassignedReason::Outside { .. }
                    }
                ) {
                    placements[at] = Placement::Unassigned {
                        reason: UnassignedReason::NoSpace,
                    };
                }
            }
        }
    }
    for ((_, space), members) in spaces {
        let Some(folder) = shared_folder(sessions, &members) else {
            for at in members {
                if confirmed(&placements[at]) {
                    continue;
                }
                placements[at] = Placement::Unassigned {
                    reason: UnassignedReason::SpaceSplit,
                };
            }
            continue;
        };
        // One folder places every member alike: to the project that holds
        // it, or nowhere. Nowhere makes the space a project of its own.
        for at in members {
            if matches!(
                placements[at],
                Placement::Unassigned {
                    reason: UnassignedReason::Outside { .. }
                }
            ) {
                placements[at] = Placement::Space {
                    space: space.to_owned(),
                    folder: folder.clone(),
                };
            }
        }
    }
}

#[cfg(test)]
mod tests;
