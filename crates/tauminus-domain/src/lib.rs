// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Domain model for Tauminus.
//!
//! This crate holds the rules that stay true whatever transport or UI carries a
//! session. It depends on no runtime, driver, or framework, so every rule here is
//! testable without I/O.

pub mod agent_status;
mod flow;
pub mod forge;
mod forward;
mod guard;
mod history;
mod hosts;
mod keys;
mod mosh;
pub mod osc_status;
mod output;
mod password_prompt;
mod placement;
mod preview;
mod project;
pub mod reconnect;
mod recording;
mod runtime;
mod secret_ref;
mod serial;
mod session;
pub mod settings;
mod sftp;
pub mod sidebar;
mod snippet;
mod ssh;
mod telnet;
mod terminal;
mod tmux_control;
mod transfer;
pub mod tree;
mod trigger;
pub mod trzsz;
pub mod workspace;
mod zmodem;

pub use flow::{FlowControl, FlowSignal, Watermarks};
pub use forward::{
    Bind, BindAddress, Destination, Exposure, Forward, ForwardError, ForwardKind, ForwardRule,
    MAX_FORWARDS, MAX_PROCESS_NAME, PortConflict, PortOwner, ProcessName, SUGGESTED_PORTS,
    ServiceState, clean_text, suggest_port, suggestion_window,
};
pub use guard::{
    CheckFailure, Decision, DenyReason, Finding, GuardSettings, MAX_LINE, MAX_PATTERNS,
    MAX_POLICY_PATTERNS, Pattern, PatternError, Policy, PolicyRevision, Rule, Verdict,
    VerdictClass, agent_decision, pane_decision,
};
pub use history::{
    EXCERPT_FROM, ExitFilter, HistoryEntry, HistoryHit, HistoryQuery, HistoryQueryError,
    MAX_COMMAND, MAX_OUTPUT, MAX_RESULTS, Retention, invisible,
};
pub use hosts::{
    Exposed, ForwardId, Group, GroupId, Hop, Host, HostId, HostMoveTarget, HostsError, IdentityId,
    Inventory, Label, MAX_GROUP_DEPTH, MAX_GROUPS, MAX_HOSTS, MAX_LABEL, MAX_ORIGIN, MAX_STARTUP,
    MAX_TAGS, Origin, PROD_TAG, Protocol, Repair, Settings, SnippetId, Tag, TriggerSetId,
};
pub use keys::{KeyKind, PublicKeyLine, PublicKeyLineError, install_script, names_another_machine};
pub use mosh::{MOSH_SERVER_SCRIPT, MoshConnect, MoshError, MoshKey};
pub use output::{OutputBatcher, ReadyBatches};
pub use password_prompt::{PROMPT_TAIL, PasswordPrompt, last_line, password_prompt};
pub use placement::{DiscoveredSession, Placement, UnassignedReason, Window, place};
pub use preview::{
    Body, Feed, HeadGate, HeadInfo, HeadPolicy, HeadVerdict, MAX_CHUNK_LINE, MAX_HEAD,
    MAX_PATH as MAX_PREVIEW_PATH, NavigationError, Piece, PreviewFailure, REMOTE_UNKNOWN_TEXT,
    Refusal, RefusalClass, Reply, Stop, address_path, allow_navigation, check_path, judge_head,
    preview_origin, reply_for, report_url,
};
pub use project::{
    HOME_ID, HostPath, HostRef, MAX_PATH, MAX_PROJECTS, MAX_PROJECTS_PER_HOST, OsFamily, PathError,
    Project, ProjectError, ProjectId, ProjectList, ProjectMoveTarget, ProjectOrigin, default_name,
};
pub use recording::{
    Bookmark, MAX_BOOKMARK_TEXT, MAX_BOOKMARKS, RecordingMeta, Utf8Carry, cast_header, cast_output,
    cast_resize,
};
pub use runtime::{
    AgentRef, MAX_AGENT_REF, RuntimeError, RuntimeId, RuntimeInstance, RuntimeKind, SessionKey,
};
pub use secret_ref::{SecretCommand, SecretRef, SecretRefError, SecretSlot};
pub use serial::{
    BAUD_RATES, Parity, SerialError, SerialFlow, SerialPortInfo, SerialSettings, StopBits,
};
pub use session::{LocalShell, SavedHost, SessionId, SessionKind, SessionMeta};
pub use sftp::{
    LocalOs, MAX_NAME, NameError as SftpNameError, Source, Start, TAIL_CHECK, copy_mode,
    local_name, plan, remote_join, remote_parent, tail_start,
};
pub use snippet::{
    Library, MAX_BODY, MAX_FILLED, MAX_LIBRARY, MAX_SNIPPETS, MAX_VALUE, MAX_VARIABLES, Snippet,
    SnippetError, Variable, fill, variables,
};
pub use ssh::{
    AuthMethod, AuthOptions, Encoding, Endpoint, EnvError, EnvVar, HostName, IdentityAgent,
    MAX_ENV, NameError, ProxyCommandError, Route, SessionOptions, SshTarget, TargetError, Tmux,
    TmuxSession, UserName, env_list, expand_proxy_command,
};
pub use telnet::{TELNET_PORT, TelnetTarget};
pub use terminal::{TerminalSize, TerminalSizeError};
pub use tmux_control::{
    Command as TmuxCommand, ControlError, ControlEvent, ControlParser, MAX_CONTROL_LINE,
    MAX_REPLY_LINES, PaneCursor, PaneId, TmuxVersion, WindowId, WindowInfo, layout_panes,
};
pub use transfer::{
    DEFAULT_CONCURRENT, DEFAULT_HISTORY, Effect as TransferEffect, Limits as TransferLimits,
    MAX_LIVE as MAX_LIVE_TRANSFERS, Machine as TransferMachine, Meter as TransferMeter,
    Outcome as TransferOutcome, SAMPLE_GAP_MS, SPEED_AFTER_MS, SPEED_WINDOW_MS,
    Snapshot as TransferSnapshot, StopKind as TransferStop, TransferStatus,
    TransitionError as TransferTransitionError,
};
pub use trigger::{
    Action, Colour, Fired, Highlight, Hit, MAX_APPLIED_RULES, MAX_APPLIED_SETS, MAX_FIRED,
    MAX_FIRED_TEXT, MAX_HITS, MAX_LEVEL_SETS, MAX_RULE_PATTERN, MAX_SCAN_BYTES, MAX_SCAN_LINE,
    MAX_SCAN_LINES, MAX_SEND, MAX_SET_RULES, MAX_SETS, Matcher, RulePattern, SendText,
    TriggerError, TriggerLibrary, TriggerMatcher, TriggerRule, TriggerSet,
};
pub use zmodem::{
    MAX_SEND_NAME, Need, OFFER_KEEP, Offer, Output as ZmodemOutput, Receive, Received, Refused,
    Sent, TransferProtocol, Transmit, TransmitError, TransmitOutput, Wants, find_offer,
    incoming_name,
};
