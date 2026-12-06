// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Versioned device-only inventory in the existing state.db inventory table.
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tauminus_app::ports::BoxFuture;
use tauminus_app::preflight::InventoryStore;
use tauminus_app::state::{InventoryCacheRecord, StateError, StateStore};
use tauminus_domain::{
    HostRef,
    preflight::{CheckStatus, Discovery, HostInventory, ProbeResult, SignIn, TmuxPackage},
};

pub struct StateInventory {
    state: Arc<dyn StateStore>,
}
impl StateInventory {
    pub fn new(state: Arc<dyn StateStore>) -> Self {
        Self { state }
    }
}
fn key(host: &HostRef) -> String {
    match host {
        HostRef::Local => "local".to_owned(),
        HostRef::Saved(id) => format!("ssh:{}", id.as_str()),
    }
}
#[derive(Serialize, Deserialize)]
struct Document {
    version: u32,
    default_shell: Option<String>,
    #[serde(default)]
    host_binding: Option<String>,
    #[serde(default)]
    tmux_package: Option<StoredPackage>,
    #[serde(default)]
    agent_sources: std::collections::BTreeMap<String, (String, String)>,
    probes: Vec<Probe>,
}
#[derive(Serialize, Deserialize)]
#[serde(remote = "TmuxPackage")]
struct Package {
    #[serde(default)]
    server_version: Option<String>,
    #[serde(default)]
    last_version: Option<String>,
    source: Option<String>,
    permission: Option<String>,
    candidate: Option<String>,
    installed: Option<String>,
    newer: Option<bool>,
    reason: Option<String>,
    instructions: Option<String>,
    failed: bool,
    checked_ms: i64,
}

#[derive(Serialize, Deserialize)]
struct StoredPackage(#[serde(with = "Package")] TmuxPackage);

#[derive(Serialize, Deserialize)]
struct Probe {
    group: String,
    status: String,
    reason: Option<String>,
    checked_ms: i64,
    #[serde(default)]
    observed_ms: Option<i64>,
    data: Vec<Fact>,
}
#[derive(Serialize, Deserialize)]
struct Fact {
    name: String,
    path: String,
    version: Option<String>,
    signed_in: String,
    login: bool,
    args: Vec<String>,
    #[serde(default)]
    observed_ms: Option<i64>,
}

fn invalid() -> StateError {
    StateError::Corrupt("invalid or newer preflight inventory".to_owned())
}
fn encode(inventory: &HostInventory) -> Result<String, StateError> {
    let document = Document {
        version: 1,
        tmux_package: inventory.tmux_package.clone().map(StoredPackage),
        agent_sources: inventory.agent_sources.clone(),
        default_shell: inventory.default_shell.clone(),
        host_binding: inventory.host_binding.clone(),
        probes: inventory
            .probes
            .iter()
            .map(|p| Probe {
                group: p.group.clone(),
                status: match p.status {
                    CheckStatus::Found => "found",
                    CheckStatus::NotFound => "notFound",
                    CheckStatus::Unsupported => "unsupported",
                    CheckStatus::Failed => "failed",
                }
                .to_owned(),
                reason: p.reason.clone(),
                checked_ms: p.checked_ms,
                observed_ms: p.observed_ms,
                data: p
                    .data
                    .iter()
                    .map(|d| Fact {
                        name: d.name.clone(),
                        path: d.path.clone(),
                        version: d.version.clone(),
                        signed_in: match d.signed_in {
                            SignIn::Unknown => "unknown",
                            SignIn::SignedIn => "yes",
                            SignIn::SignedOut => "no",
                        }
                        .to_owned(),
                        login: d.login,
                        args: d.args.clone(),
                        observed_ms: d.observed_ms,
                    })
                    .collect(),
            })
            .collect(),
    };
    serde_json::to_string(&document).map_err(|_| invalid())
}
fn decode(payload: &str) -> Result<HostInventory, StateError> {
    let document: Document = serde_json::from_str(payload).map_err(|_| invalid())?;
    if document.version != 1 || document.probes.len() > 8 {
        return Err(invalid());
    }
    let mut probes = Vec::new();
    for p in document.probes {
        if p.data.len() > tauminus_app::preflight::MAX_RECORDS
            || probes.iter().any(|old: &ProbeResult| old.group == p.group)
        {
            return Err(invalid());
        }
        let status = match p.status.as_str() {
            "found" => CheckStatus::Found,
            "notFound" => CheckStatus::NotFound,
            "unsupported" => CheckStatus::Unsupported,
            "failed" => CheckStatus::Failed,
            _ => return Err(invalid()),
        };
        let mut data = Vec::new();
        for d in p.data {
            let signed_in = match d.signed_in.as_str() {
                "unknown" => SignIn::Unknown,
                "yes" => SignIn::SignedIn,
                "no" => SignIn::SignedOut,
                _ => return Err(invalid()),
            };
            data.push(Discovery {
                name: d.name,
                path: d.path,
                version: d.version,
                signed_in,
                login: d.login,
                args: d.args,
                observed_ms: d.observed_ms,
            });
        }
        probes.push(ProbeResult {
            group: p.group,
            status,
            reason: p.reason,
            checked_ms: p.checked_ms,
            observed_ms: p.observed_ms,
            data,
        });
    }
    Ok(HostInventory {
        probes,
        default_shell: document.default_shell,
        host_binding: document.host_binding,
        tmux_package: document.tmux_package.map(|p| p.0),
        agent_sources: document.agent_sources,
    })
}
impl InventoryStore for StateInventory {
    fn get<'a>(&'a self, host: &'a HostRef) -> BoxFuture<'a, Result<HostInventory, StateError>> {
        Box::pin(async move {
            match self.state.inventory(key(host)).await? {
                Some(row) => decode(&row.payload),
                None => Ok(HostInventory::default()),
            }
        })
    }
    fn put<'a>(
        &'a self,
        host: &'a HostRef,
        inventory: &'a HostInventory,
        checked_ms: i64,
    ) -> BoxFuture<'a, Result<(), StateError>> {
        Box::pin(async move {
            let payload = encode(inventory)?;
            // The app never writes a row its own decoder cannot read.
            decode(&payload)?;
            self.state
                .put_inventory(
                    key(host),
                    InventoryCacheRecord {
                        payload,
                        fetched_ms: checked_ms,
                    },
                )
                .await
        })
    }
}

impl std::fmt::Debug for StateInventory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StateInventory").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn persists_per_host_and_refuses_newer_data() {
        let state = Arc::new(tauminus_app::state::MemoryStateStore::default());
        let store = StateInventory::new(state.clone());
        let inventory = HostInventory {
            tmux_package: Some(TmuxPackage {
                server_version: Some("3.1".into()),
                last_version: Some("3.4".into()),
                source: Some("apt-get".into()),
                installed: Some("3.4-1".into()),
                candidate: Some("3.4-2".into()),
                newer: Some(true),
                checked_ms: 42,
                ..TmuxPackage::default()
            }),
            agent_sources: [(
                "codex".into(),
                ("/usr/bin/codex".into(), "Node package".into()),
            )]
            .into(),
            probes: vec![ProbeResult {
                group: "shells".into(),
                status: CheckStatus::Found,
                reason: None,
                checked_ms: 42,
                observed_ms: Some(42),
                data: vec![Discovery {
                    name: "fish".into(),
                    path: "/bin/fish".into(),
                    version: Some("fish 4".into()),
                    signed_in: SignIn::Unknown,
                    login: true,
                    args: vec!["-l".into()],
                    observed_ms: None,
                }],
            }],
            default_shell: Some("/bin/fish".into()),
            host_binding: None,
        };
        store.put(&HostRef::Local, &inventory, 42).await.unwrap();
        assert_eq!(store.get(&HostRef::Local).await.unwrap(), inventory);
        let other = HostRef::Saved(tauminus_domain::HostId::parse("another").unwrap());
        assert_eq!(store.get(&other).await.unwrap(), HostInventory::default());
        state
            .put_inventory(
                key(&other),
                InventoryCacheRecord {
                    payload: "{\"version\":2,\"default_shell\":null,\"probes\":[]}".into(),
                    fetched_ms: 43,
                },
            )
            .await
            .unwrap();
        assert!(store.get(&other).await.is_err());
    }

    fn fact(path: String, name: String, version: Option<String>) -> Discovery {
        Discovery {
            name,
            path,
            version,
            signed_in: SignIn::Unknown,
            login: false,
            args: vec!["-l".into()],
            observed_ms: Some(1),
        }
    }

    fn probe(group: &str, facts: usize, long: bool) -> ProbeResult {
        ProbeResult {
            group: group.into(),
            status: CheckStatus::Found,
            reason: Some("x".repeat(if long { 90 } else { 3 })),
            checked_ms: 5,
            observed_ms: Some(5),
            data: (0..facts)
                .map(|i| {
                    if long {
                        fact(
                            format!("/{}{i}", "p".repeat(500)),
                            "n".repeat(64),
                            Some("9".repeat(64)),
                        )
                    } else {
                        fact(format!("/bin/s{i}"), "s".into(), None)
                    }
                })
                .collect(),
        }
    }

    /// The app never writes a row its own decoder cannot read: at every limit, a write either
    /// reads back exactly or is refused at write time, and a refused write leaves the old row.
    #[tokio::test]
    async fn every_limit_round_trips_or_is_refused_at_write_time() {
        let groups = [
            "os", "shells", "access", "claude", "codex", "opencode", "gemini", "runtimes",
        ];
        let mut cases: Vec<(String, HostInventory)> = Vec::new();
        for n in [0, 1, 63, 64, 65] {
            cases.push((
                format!("{n} facts"),
                HostInventory {
                    probes: vec![probe("shells", n, false)],
                    ..HostInventory::default()
                },
            ));
        }
        cases.push((
            "longest strings".into(),
            HostInventory {
                probes: vec![probe("shells", 64, true)],
                ..HostInventory::default()
            },
        ));
        cases.push((
            "eight groups".into(),
            HostInventory {
                probes: groups.iter().map(|g| probe(g, 4, false)).collect(),
                ..HostInventory::default()
            },
        ));
        cases.push((
            "eight groups of 64".into(),
            HostInventory {
                probes: groups.iter().map(|g| probe(g, 64, false)).collect(),
                ..HostInventory::default()
            },
        ));
        cases.push((
            "nine groups".into(),
            HostInventory {
                probes: (0..9).map(|i| probe(&format!("g{i}"), 1, false)).collect(),
                ..HostInventory::default()
            },
        ));
        for (label, inventory) in cases {
            let state = Arc::new(tauminus_app::state::MemoryStateStore::default());
            let store = StateInventory::new(state);
            let old = HostInventory {
                default_shell: Some("/bin/old".into()),
                ..HostInventory::default()
            };
            store.put(&HostRef::Local, &old, 1).await.unwrap();
            match store.put(&HostRef::Local, &inventory, 2).await {
                Ok(()) => assert_eq!(
                    store.get(&HostRef::Local).await.unwrap(),
                    inventory,
                    "{label}"
                ),
                Err(_) => assert_eq!(
                    store.get(&HostRef::Local).await.unwrap(),
                    old,
                    "{label}: a refused write leaves the old row readable"
                ),
            }
        }
    }

    #[tokio::test]
    async fn a_row_the_decoder_refuses_is_never_written() {
        let state = Arc::new(tauminus_app::state::MemoryStateStore::default());
        let store = StateInventory::new(state.clone());
        let too_many = HostInventory {
            probes: vec![probe("shells", 65, false)],
            ..HostInventory::default()
        };
        assert!(store.put(&HostRef::Local, &too_many, 1).await.is_err());
        assert!(
            state
                .inventory(key(&HostRef::Local))
                .await
                .unwrap()
                .is_none()
        );
        // Exactly the maximum, as a merge with a kept login shell produces, reads back.
        let mut full = HostInventory {
            probes: vec![probe("shells", 64, false)],
            ..HostInventory::default()
        };
        full.probes[0].data[63].login = true;
        store.put(&HostRef::Local, &full, 2).await.unwrap();
        assert_eq!(store.get(&HostRef::Local).await.unwrap(), full);
    }
}
