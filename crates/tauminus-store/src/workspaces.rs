// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The text a pane tree is kept as in `state.db`, and the reader for the
//! workspaces the webview kept in its own storage (ADR 0042).
//!
//! A tree is `{"version":1,"tree":…}`. A node is `{"pane":…}` or
//! `{"split":{"direction","sizes","children"}}`; a pane is tagged by
//! `kind`. A typed-in connection has no kind here: it was never written, so
//! nothing read back can open one. A pane this build does not know, or a
//! newer version, fails to decode and the use case shows a placeholder.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tauminus_app::workspaces::{
    LegacyPane, LegacyPayload, LegacySkip, LegacyTree, LegacyWorkspace, PaneTreeCodec,
};
use tauminus_domain::workspace::{Direction, PaneLaunch, PaneTree, Transport, UnavailableReason};
use tauminus_domain::{Encoding, Parity, SerialFlow, SerialSettings, StopBits};

const VERSION: u32 = 1;
/// Most splits a legacy tab may nest, as the webview held it.
const MAX_LEGACY_DEPTH: usize = 16;
/// Most jump hosts a legacy connection may name, as the webview held it.
const MAX_LEGACY_JUMPS: usize = 8;

/// Pane trees as JSON.
#[derive(Debug, Default, Clone, Copy)]
pub struct JsonPaneTrees;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TreeFile {
    version: u32,
    tree: Node,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
enum Node {
    Pane(Launch),
    Split {
        direction: DirectionRecord,
        sizes: Vec<f64>,
        children: Vec<Node>,
    },
}

#[derive(Serialize, Deserialize, Clone, Copy)]
#[serde(rename_all = "camelCase")]
enum DirectionRecord {
    Row,
    Column,
}

#[derive(Serialize, Deserialize, Clone, Copy)]
#[serde(rename_all = "camelCase")]
enum TransportRecord {
    Ssh,
    PlainSsh,
    Telnet,
    Mosh,
    /// Written by builds before the runtime tabs. Read only: it becomes an
    /// unavailable pane, never an attach, and is never written again.
    Tmux,
}

#[derive(Serialize, Deserialize, Clone, Copy)]
#[serde(rename_all = "camelCase")]
enum ReasonRecord {
    ConnectionNotSaved,
    NotRestorable,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
enum Launch {
    #[serde(rename_all = "camelCase")]
    Diff {
        path: String,
        root: String,
        #[serde(default)]
        scope: Option<String>,
        #[serde(default)]
        opener: Option<String>,
        #[serde(default)]
        editor_path: Option<String>,
    },
    Local {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        folder: Option<String>,
    },
    Host {
        host: String,
        transport: TransportRecord,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        folder: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    Session {
        host: String,
        instance: String,
        runtime_id: String,
        witness: u64,
        /// Only written when set, so a file from before reads as attached.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        detached: bool,
    },
    #[serde(rename_all = "camelCase")]
    Serial {
        path: String,
        baud: u32,
        data_bits: u8,
        parity: String,
        stop_bits: u8,
        flow: String,
        encoding: String,
    },
    Unavailable {
        label: String,
        reason: ReasonRecord,
    },
}

impl PaneTreeCodec for JsonPaneTrees {
    fn encode(&self, tree: &PaneTree) -> String {
        let file = TreeFile {
            version: VERSION,
            tree: node_of(tree),
        };
        // Only strings, numbers, and finite floats: this cannot fail.
        serde_json::to_string(&file).unwrap_or_default()
    }

    fn decode(&self, text: &str) -> Result<PaneTree, String> {
        let file: TreeFile = serde_json::from_str(text).map_err(|e| e.to_string())?;
        if file.version != VERSION {
            return Err(format!("version {} is not known", file.version));
        }
        tree_of(file.tree)
    }
}

fn node_of(tree: &PaneTree) -> Node {
    match tree {
        PaneTree::Pane(launch) => Node::Pane(launch_of(launch)),
        PaneTree::Split {
            direction,
            sizes,
            children,
        } => Node::Split {
            direction: match direction {
                Direction::Row => DirectionRecord::Row,
                Direction::Column => DirectionRecord::Column,
            },
            // A size that is not finite is written as an equal share; the
            // tree's check repairs the rest.
            sizes: sizes
                .iter()
                .map(|s| if s.is_finite() { *s } else { 1.0 })
                .collect(),
            children: children.iter().map(node_of).collect(),
        },
    }
}

fn launch_of(launch: &PaneLaunch) -> Launch {
    match launch {
        PaneLaunch::Diff {
            path,
            root,
            scope,
            opener,
            editor_path,
        } => Launch::Diff {
            path: path.clone(),
            root: root.clone(),
            scope: scope.clone(),
            opener: opener.clone(),
            editor_path: editor_path.clone(),
        },
        PaneLaunch::Local { folder } => Launch::Local {
            folder: folder.clone(),
        },
        PaneLaunch::Host {
            host,
            transport,
            folder,
        } => Launch::Host {
            folder: folder.clone(),
            host: host.clone(),
            transport: match transport {
                Transport::Ssh => TransportRecord::Ssh,
                Transport::PlainSsh => TransportRecord::PlainSsh,
                Transport::Telnet => TransportRecord::Telnet,
                Transport::Mosh => TransportRecord::Mosh,
            },
        },
        PaneLaunch::Session {
            host,
            instance,
            runtime_id,
            witness,
            detached,
        } => Launch::Session {
            host: host.clone(),
            instance: instance.clone(),
            runtime_id: runtime_id.clone(),
            witness: *witness,
            detached: *detached,
        },
        PaneLaunch::Serial(port) => Launch::Serial {
            path: port.path().to_owned(),
            baud: port.baud(),
            data_bits: port.data_bits(),
            parity: parity_label(port.parity).to_owned(),
            stop_bits: match port.stop_bits {
                StopBits::One => 1,
                StopBits::Two => 2,
            },
            flow: flow_label(port.flow).to_owned(),
            encoding: port.encoding.label().to_owned(),
        },
        PaneLaunch::Unavailable { label, reason } => Launch::Unavailable {
            label: label.clone(),
            reason: match reason {
                UnavailableReason::ConnectionNotSaved => ReasonRecord::ConnectionNotSaved,
                UnavailableReason::NotRestorable => ReasonRecord::NotRestorable,
            },
        },
    }
}

fn tree_of(node: Node) -> Result<PaneTree, String> {
    Ok(match node {
        Node::Pane(launch) => PaneTree::Pane(launch_from(launch)?),
        Node::Split {
            direction,
            sizes,
            children,
        } => PaneTree::Split {
            direction: match direction {
                DirectionRecord::Row => Direction::Row,
                DirectionRecord::Column => Direction::Column,
            },
            sizes,
            children: children
                .into_iter()
                .map(tree_of)
                .collect::<Result<_, _>>()?,
        },
    })
}

fn launch_from(launch: Launch) -> Result<PaneLaunch, String> {
    Ok(match launch {
        Launch::Diff {
            path,
            root,
            scope,
            opener,
            editor_path,
        } => PaneLaunch::Diff {
            path,
            root,
            scope,
            opener,
            editor_path,
        },
        Launch::Local { folder } => PaneLaunch::Local { folder },
        Launch::Host {
            host,
            transport,
            folder,
        } => PaneLaunch::Host {
            folder,
            host,
            transport: match transport {
                TransportRecord::Ssh => Transport::Ssh,
                TransportRecord::PlainSsh => Transport::PlainSsh,
                TransportRecord::Telnet => Transport::Telnet,
                TransportRecord::Mosh => Transport::Mosh,
                // A pane that joined a tmux session by name. The name is not
                // trusted and nothing attaches: the person attaches the
                // session again by key.
                TransportRecord::Tmux => {
                    return Ok(PaneLaunch::Unavailable {
                        label: tauminus_app::workspaces::TMUX_FROM_EARLIER.to_owned(),
                        reason: UnavailableReason::NotRestorable,
                    });
                }
            },
        },
        Launch::Session {
            host,
            instance,
            runtime_id,
            witness,
            detached,
        } => PaneLaunch::Session {
            host,
            instance,
            runtime_id,
            witness,
            detached,
        },
        Launch::Serial {
            path,
            baud,
            data_bits,
            parity,
            stop_bits,
            flow,
            encoding,
        } => PaneLaunch::Serial(serial(
            &path, baud, data_bits, &parity, stop_bits, &flow, &encoding,
        )?),
        Launch::Unavailable { label, reason } => PaneLaunch::Unavailable {
            label,
            reason: match reason {
                ReasonRecord::ConnectionNotSaved => UnavailableReason::ConnectionNotSaved,
                ReasonRecord::NotRestorable => UnavailableReason::NotRestorable,
            },
        },
    })
}

fn parity_label(parity: Parity) -> &'static str {
    match parity {
        Parity::None => "none",
        Parity::Odd => "odd",
        Parity::Even => "even",
    }
}

fn flow_label(flow: SerialFlow) -> &'static str {
    match flow {
        SerialFlow::None => "none",
        SerialFlow::Software => "software",
        SerialFlow::Hardware => "hardware",
    }
}

/// A serial port from its fields, checked as the backend checks a port it
/// opens. An encoding this build does not know reads as UTF-8.
fn serial(
    path: &str,
    baud: u32,
    data_bits: u8,
    parity: &str,
    stop_bits: u8,
    flow: &str,
    encoding: &str,
) -> Result<SerialSettings, String> {
    let mut port = SerialSettings::new(path, baud, data_bits).map_err(|e| e.to_string())?;
    port.parity = match parity {
        "none" => Parity::None,
        "odd" => Parity::Odd,
        "even" => Parity::Even,
        _ => return Err(format!("parity {parity:?} is not known")),
    };
    port.stop_bits = match stop_bits {
        1 => StopBits::One,
        2 => StopBits::Two,
        _ => return Err(format!("{stop_bits} stop bits is not a choice")),
    };
    port.flow = match flow {
        "none" => SerialFlow::None,
        "software" => SerialFlow::Software,
        "hardware" => SerialFlow::Hardware,
        _ => return Err(format!("flow control {flow:?} is not known")),
    };
    port.encoding = Encoding::parse(encoding).unwrap_or_default();
    Ok(port)
}

/// Reads the text the webview kept its saved workspaces in: a list of
/// `{id, name, tabs}`, each tab a template of `{kind: "pane", spec}` and
/// `{kind: "split", direction, sizes, children}`.
///
/// A workspace that does not read is skipped with the reason; the others
/// still read. A typed-in connection is read as its endpoint description
/// only, `user@host:port via jump, …`, to report: its proxy command, if
/// any, is never read.
///
/// Cost: O(n) in the text.
///
/// # Errors
/// Text that is not a JSON list.
pub fn parse_legacy_workspaces(raw: &str) -> Result<LegacyPayload, String> {
    let items: Vec<Value> = serde_json::from_str(raw).map_err(|e| e.to_string())?;
    let mut payload = LegacyPayload::default();
    for (index, item) in items.into_iter().enumerate() {
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map_or_else(|| format!("Workspace {}", index + 1), str::to_owned);
        match legacy_workspace(&item, &name) {
            Ok(tabs) => payload.workspaces.push(LegacyWorkspace { name, tabs }),
            Err(why) => payload.skipped.push(LegacySkip {
                workspace: name,
                why,
            }),
        }
    }
    Ok(payload)
}

fn legacy_workspace(item: &Value, name: &str) -> Result<Vec<LegacyTree>, String> {
    if !item.is_object() {
        return Err("it is not an object".to_owned());
    }
    if name.chars().count() > 128 {
        return Err("its name is longer than 128 characters".to_owned());
    }
    let tabs = item
        .get("tabs")
        .and_then(Value::as_array)
        .ok_or("it has no list of tabs")?;
    tabs.iter().map(|t| legacy_tree(t, 0)).collect()
}

fn legacy_tree(value: &Value, depth: usize) -> Result<LegacyTree, String> {
    if depth > MAX_LEGACY_DEPTH {
        return Err(format!("it nests more than {MAX_LEGACY_DEPTH} splits"));
    }
    match value.get("kind").and_then(Value::as_str) {
        Some("pane") => Ok(LegacyTree::Pane(legacy_pane(
            value.get("spec").unwrap_or(&Value::Null),
        )?)),
        Some("split") => {
            let direction = match value.get("direction").and_then(Value::as_str) {
                Some("row") => Direction::Row,
                Some("column") => Direction::Column,
                _ => return Err("a split has no direction".to_owned()),
            };
            let sizes = value
                .get("sizes")
                .and_then(Value::as_array)
                .ok_or("a split has no sizes")?
                .iter()
                .map(|s| s.as_f64().ok_or("a split size is not a number"))
                .collect::<Result<_, _>>()?;
            let children = value
                .get("children")
                .and_then(Value::as_array)
                .ok_or("a split has no panes")?
                .iter()
                .map(|c| legacy_tree(c, depth + 1))
                .collect::<Result<_, _>>()?;
            Ok(LegacyTree::Split {
                direction,
                sizes,
                children,
            })
        }
        _ => Err("a tab holds something that is not a pane or a split".to_owned()),
    }
}

fn legacy_pane(spec: &Value) -> Result<LegacyPane, String> {
    let text = |field: &str| spec.get(field).and_then(Value::as_str);
    match text("kind") {
        Some("local") => Ok(LegacyPane::Local),
        Some("host") => text("hostId")
            .filter(|h| !h.is_empty() && h.len() <= 128)
            .map(|h| LegacyPane::Host(h.to_owned()))
            .ok_or_else(|| "a saved host pane has no host id".to_owned()),
        Some("ssh") => {
            let destination = endpoint(spec.get("destination").unwrap_or(&Value::Null))?;
            let jumps = spec
                .get("jumps")
                .and_then(Value::as_array)
                .ok_or("a connection has no list of jump hosts")?;
            if jumps.len() > MAX_LEGACY_JUMPS {
                return Err(format!(
                    "a connection names more than {MAX_LEGACY_JUMPS} jump hosts"
                ));
            }
            let via = jumps.iter().map(endpoint).collect::<Result<Vec<_>, _>>()?;
            let endpoint = if via.is_empty() {
                destination
            } else {
                format!("{destination} via {}", via.join(", "))
            };
            Ok(LegacyPane::Ssh { endpoint })
        }
        Some("tmux") => Ok(LegacyPane::Tmux),
        Some("serial") => legacy_serial(spec.get("port").unwrap_or(&Value::Null)),
        _ => Err("a pane opens something this build does not know".to_owned()),
    }
}

fn legacy_serial(port: &Value) -> Result<LegacyPane, String> {
    let text = |field: &str| port.get(field).and_then(Value::as_str).unwrap_or_default();
    let number = |field: &str| port.get(field).and_then(Value::as_u64).unwrap_or_default();
    serial(
        text("path"),
        u32::try_from(number("baud")).unwrap_or_default(),
        u8::try_from(number("dataBits")).unwrap_or_default(),
        text("parity"),
        u8::try_from(number("stopBits")).unwrap_or_default(),
        text("flow"),
        text("encoding"),
    )
    .map(LegacyPane::Serial)
    .map_err(|why| format!("a serial port does not read: {why}"))
}

/// `user@host:port`, as the old dialog showed it.
fn endpoint(value: &Value) -> Result<String, String> {
    let user = value
        .get("user")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let host = value
        .get("host")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let port = value
        .get("port")
        .and_then(Value::as_u64)
        .and_then(|p| u16::try_from(p).ok())
        .filter(|p| *p > 0);
    match port {
        Some(port) if !host.is_empty() && host.len() <= 253 && user.len() <= 64 => {
            Ok(if user.is_empty() {
                format!("{host}:{port}")
            } else {
                format!("{user}@{host}:{port}")
            })
        }
        _ => Err("a connection has no valid address".to_owned()),
    }
}

#[cfg(test)]
mod tests;
