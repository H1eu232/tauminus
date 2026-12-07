// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Use cases for Tauminus and the ports that adapters implement.
//!
//! Adapters (PTY, SSH, storage) implement the traits in [`ports`]. The desktop
//! shell builds the use cases with concrete adapters and calls them from IPC
//! commands. Nothing in this crate knows about Tauri or a specific transport
//! library.

pub mod agents;
pub mod avatars;
pub mod clipboard;
pub mod cloud;
mod connections;
pub mod copy;
#[cfg(test)]
mod fakes;
mod files;
mod fill;
mod forwards;
mod git_changes;
#[cfg(any(test, feature = "testing"))]
pub mod helper_host;
pub mod history;
mod host_access;
pub mod host_install;
pub mod host_links;
mod hosts;
pub mod inventory;
pub mod layout;
pub mod link_settings;
mod local;
mod mosh;
pub mod ports;
pub mod preflight;
mod preview;
pub mod project_files;
pub mod project_git;
mod projects;
pub mod recents;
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

pub use connections::{
    AuthorizedTarget, Connections, DialPermit, Draft, LiveKey, Login, LoginError, LoginGate,
};
pub use files::{
    Direction, Files, FilesError, MAX_QUEUED, MAX_SESSIONS, TransferEffect, TransferState,
    TransferStatus,
};
pub use fill::{Fill, FillError, Offer};
pub use forwards::{
    CheckError, Failure, Forwards, HostMark, Phase, PreviewSource, PreviewSourceError, RuleSource,
    RuleState, StartError, Ticket,
};
pub use git_changes::{
    CachedGitStatus, CommitResult, GitChanges, GitError, ProjectScopeFence, ScopeFenceGuard,
};
pub use host_access::{BookLogins, HostLoginError, LoginSource, PlainStaging, Routed, SshHosts};
pub use hosts::{
    ConfigState, Duplicated, ForwardEdit, HostBook, HostBookError, IMPORT_GROUP, ImportReport,
    PolicyMarks, Reading, config_states_in,
};
pub use local::{LocalShells, UnknownShell};
pub use mosh::{MoshOpenError, MoshSessions};
pub use preview::{
    Bounds, MAX_PREVIEWS, OpenPreview, PreviewError, PreviewEvent, PreviewEvents, PreviewHost,
    PreviewHostError, PreviewId, PreviewListener, PreviewOpened, PreviewStarter, PreviewStatus,
    Previews,
};
pub use project_files::{
    Baseline, CreateKind, Expected, FsEntry, MetadataReason, ProjectFiles, ProjectFilesError,
    ProjectListing, ProjectScope, RangeOutcome, ReadOutcome, SaveGate, WriteOptions, WriteOutcome,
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
pub use tmux::herdr::{HerdrChange, HerdrError, HerdrScreen};
pub use tmux::{
    AttachRequest, Attached, AttachedHow, COMMAND_DEADLINE, Change, ControlId, CreateProgress,
    EndOutcome, HerdrOrigin, MAX_PAGE, Opened, PaneLaunch, ScreenProof, TabWindow, TmuxError,
    TmuxSessions, TopologyEvent, TopologySink, WindowPage,
};
pub use triggers::{Prepared, TriggerBook, TriggerBookError};
