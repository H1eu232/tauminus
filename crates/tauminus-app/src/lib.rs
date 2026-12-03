// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Use cases for Tauminus and the ports that adapters implement.
//!
//! Adapters (PTY, SSH, storage) implement the traits in [`ports`]. The desktop
//! shell builds the use cases with concrete adapters and calls them from IPC
//! commands. Nothing in this crate knows about Tauri or a specific transport
//! library.

pub mod avatars;
pub mod cloud;
mod connections;
pub mod copy;
#[cfg(test)]
mod fakes;
mod files;
mod fill;
mod forwards;
pub mod history;
mod host_access;
mod hosts;
pub mod layout;
mod local;
mod mosh;
pub mod ports;
mod preview;
mod projects;
pub mod recording;
mod serial;
mod session;
pub mod settings;
mod snippets;
mod ssh;
pub mod state;
pub mod sync;
mod telnet;
mod tmux;
mod triggers;
pub mod trust;
pub mod vault;
pub mod workspaces;

pub use connections::{Connections, LiveKey, Login, LoginError};
pub use files::{
    Direction, Files, FilesError, MAX_QUEUED, MAX_SESSIONS, TransferEffect, TransferState,
    TransferStatus,
};
pub use fill::{Fill, FillError, Offer};
pub use forwards::{
    CheckError, Failure, Forwards, HostMark, Phase, PreviewSource, PreviewSourceError, RuleSource,
    RuleState, StartError, Ticket,
};
pub use host_access::{BookLogins, HostLoginError, LoginSource, Routed, SshHosts};
pub use hosts::{Duplicated, HostBook, HostBookError, IMPORT_GROUP, ImportReport, Reading};
pub use local::{LocalShells, UnknownShell};
pub use mosh::{MoshOpenError, MoshSessions};
pub use preview::{
    Bounds, MAX_PREVIEWS, OpenPreview, PreviewError, PreviewEvent, PreviewEvents, PreviewHost,
    PreviewHostError, PreviewId, PreviewListener, PreviewOpened, PreviewStarter, PreviewStatus,
    Previews,
};
pub use projects::{
    AddedProject, BROWSE_LIMIT, Browse, BrowsedFolder, ForgeLookup, GitInfo, PathRefusal,
    ProjectEntry, ProjectMark, Projects, ProjectsError,
};
pub use serial::SerialSessions;
pub use session::{
    RECENT_OUTPUT, SessionConfig, SessionError, SessionManager, SessionSlot, TapKind,
};
pub use snippets::{Skipped, SnippetBook, SnippetBookError, startup_text};
pub use ssh::{SshOpenError, SshSessions};
pub use sync::{SyncRunError, SyncService, SyncServiceError, Syncer};
pub use telnet::TelnetSessions;
pub use tmux::{
    ControlId, Opened, TabWindow, TmuxError, TmuxSessions, TopologyEvent, TopologySink,
};
pub use triggers::{Prepared, TriggerBook, TriggerBookError};
