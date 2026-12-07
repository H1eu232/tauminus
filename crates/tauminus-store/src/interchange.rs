// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The saved lists in the files' own JSON, for sync to stamp and merge
//! field by field: one form, so a merged list is read back by the same
//! checks a saved one is.

use tauminus_domain::{Inventory, Library, ProjectList, Repair};

/// `inventory` as the sync wire holds it, at the lowest version that holds
/// its content (ADR 0030): version 12 by default, 14 with a rule project,
/// 16 with explicit host order, and 18 with notes or favourites. O(H + G + r).
///
/// # Errors
/// Serialization failing, which it does not for a valid inventory.
pub fn hosts_to_json(inventory: &Inventory) -> Result<Vec<u8>, String> {
    let version = if inventory
        .hosts()
        .any(|h| !h.notes.is_empty() || h.favourite)
    {
        HOSTS_WIRE_VERSION_METADATA
    } else if !inventory.host_order().is_empty() {
        HOSTS_WIRE_VERSION_ORDER
    } else if inventory
        .hosts()
        .any(|h| h.forwards.iter().any(|r| r.project.is_some()))
    {
        HOSTS_WIRE_VERSION_PROJECTS
    } else {
        HOSTS_WIRE_VERSION
    };
    crate::format::to_json_at(inventory, version).map_err(|e| e.to_string())
}

/// The inventory `hosts.json`'s JSON holds, repaired where a merge broke
/// it (see [`Inventory::repaired`]). O(G·d + H).
///
/// # Errors
/// A record that is not valid on its own, or more hosts or groups than
/// the limits.
pub fn hosts_from_json(bytes: &[u8]) -> Result<(Inventory, Vec<Repair>), String> {
    // A wire object holds no policy revision; each device numbers its own.
    let crate::format::Parts {
        groups,
        hosts,
        order,
        ..
    } = crate::format::parts(bytes)?;
    Inventory::repaired_with_order(groups, hosts, order).map_err(|e| e.to_string())
}

/// `library` as `snippets.json` holds it. O(total body size).
///
/// # Errors
/// Serialization failing, which it does not for a valid library.
pub fn snippets_to_json(library: &Library) -> Result<Vec<u8>, String> {
    crate::snippets::to_json(library).map_err(|e| e.to_string())
}

/// The library `snippets.json`'s JSON holds. O(total body size).
///
/// # Errors
/// A snippet that is not valid, or more than the limit.
pub fn snippets_from_json(bytes: &[u8]) -> Result<Library, String> {
    crate::snippets::from_json(bytes)
}

/// The saved-host section of `projects.json`.
///
/// # Errors
/// Serialization failing.
pub fn projects_to_json(list: &ProjectList) -> Result<Vec<u8>, String> {
    crate::projects::synced_to_json(list).map_err(|e| e.to_string())
}

/// Reads saved-host projects and normalizes their order per host.
///
/// # Errors
/// An invalid project, a local project, an unsupported version, or a list
/// exceeding the domain limits.
pub fn projects_from_json(bytes: &[u8]) -> Result<ProjectList, String> {
    crate::projects::synced_from_json(bytes)
}

/// The newest `hosts.json` version this build reads and writes on disk.
pub const HOSTS_VERSION: u32 = crate::format::VERSION;
/// The hosts version written to other devices: the last one a build from
/// before the AI assistant's removal reads. Version 13 changed no record
/// but dropped an optional field, so the wire stays at 12.
pub const HOSTS_WIRE_VERSION: u32 = 12;
/// The hosts version of a wire object that holds a rule with a project, the
/// first record field a version 12 reader cannot read (version 14 of the
/// file). A device on an older build stops syncing hosts and says why.
pub const HOSTS_WIRE_VERSION_PROJECTS: u32 = 14;
/// The hosts version of a wire object that carries explicit host order.
pub const HOSTS_WIRE_VERSION_ORDER: u32 = 16;
/// Host notes and favourites, stamped independently.
pub const HOSTS_WIRE_VERSION_METADATA: u32 = 18;
/// The newest `snippets.json` version this build reads and writes.
pub const SNIPPETS_VERSION: u32 = crate::snippets::VERSION;
/// The newest project document version this build reads and writes.
pub const PROJECTS_VERSION: u32 = crate::projects::VERSION;

/// The file version a reader of [`hosts_to_json`] must know.
#[must_use]
pub fn hosts_version(bytes: &[u8]) -> Option<u64> {
    serde_json::from_slice::<serde_json::Value>(bytes)
        .ok()?
        .get("version")?
        .as_u64()
}

#[cfg(test)]
mod tests {
    use tauminus_domain::{Group, GroupId, Host, HostId, HostName, Label, Snippet, SnippetId};

    use super::*;

    fn group(id: &str, parent: Option<&str>) -> Group {
        Group {
            id: GroupId::parse(id).unwrap(),
            name: Label::parse(id).unwrap(),
            parent: parent.map(|p| GroupId::parse(p).unwrap()),
            settings: tauminus_domain::Settings::default(),
        }
    }

    #[test]
    fn the_lists_read_back_as_written() {
        let mut inventory = Inventory::default();
        inventory.put_group(group("g1", None)).unwrap();
        let mut host = Host::new(
            HostId::parse("h1").unwrap(),
            Label::parse("db").unwrap(),
            HostName::parse("db.internal").unwrap(),
        );
        host.group = Some(GroupId::parse("g1").unwrap());
        inventory.put_host(host).unwrap();
        let bytes = hosts_to_json(&inventory).unwrap();
        assert_eq!(hosts_version(&bytes), Some(u64::from(HOSTS_WIRE_VERSION)));
        assert_eq!(hosts_from_json(&bytes).unwrap(), (inventory, vec![]));

        let mut library = Library::default();
        library
            .put(
                Snippet::new(
                    SnippetId::parse("s1").unwrap(),
                    Label::parse("deploy").unwrap(),
                    None,
                    "echo hi".into(),
                )
                .unwrap(),
            )
            .unwrap();
        let bytes = snippets_to_json(&library).unwrap();
        assert_eq!(snippets_from_json(&bytes).unwrap(), library);
    }

    /// Each device numbers its own policies: the wire carries no revision,
    /// and a list read from it has every host at the first.
    #[test]
    fn the_wire_carries_no_policy_revision() {
        let mut inventory = host_with_rule(None);
        let id = HostId::parse("h1").unwrap();
        let revision = tauminus_domain::PolicyRevision::new(9).unwrap();
        inventory.set_policy_revision(&id, revision).unwrap();
        let bytes = hosts_to_json(&inventory).unwrap();
        assert!(
            !String::from_utf8(bytes.clone())
                .unwrap()
                .contains("policyRevision")
        );
        let (read, _) = hosts_from_json(&bytes).unwrap();
        assert_eq!(
            read.policy_revision(&id).unwrap(),
            tauminus_domain::PolicyRevision::FIRST
        );
    }

    fn host_with_rule(project: Option<&str>) -> Inventory {
        use tauminus_domain::{
            Bind, BindAddress, Destination, Forward, ForwardId, ForwardRule, ProjectId,
        };
        let mut inventory = Inventory::default();
        let mut host = Host::new(
            HostId::parse("h1").unwrap(),
            Label::parse("db").unwrap(),
            HostName::parse("db.internal").unwrap(),
        );
        host.forwards = vec![ForwardRule {
            id: ForwardId::parse("pg").unwrap(),
            label: Label::parse("pg").unwrap(),
            forward: Forward::Local {
                bind: Bind {
                    address: BindAddress::Loopback,
                    port: 5432,
                },
                to: Destination::new(HostName::parse("db.internal").unwrap(), 5432).unwrap(),
            },
            auto_start: false,
            project: project.map(|p| ProjectId::parse(p).unwrap()),
        }];
        inventory.put_host(host).unwrap();
        inventory
    }

    #[test]
    fn the_wire_stays_at_12_until_a_rule_has_a_project_and_returns_when_none_does() {
        let without = host_with_rule(None);
        let bytes = hosts_to_json(&without).unwrap();
        assert_eq!(hosts_version(&bytes), Some(12));
        assert!(!String::from_utf8(bytes).unwrap().contains("project"));

        let with = host_with_rule(Some("web-app"));
        let bytes = hosts_to_json(&with).unwrap();
        assert_eq!(hosts_version(&bytes), Some(14));
        const { assert!(HOSTS_WIRE_VERSION_PROJECTS <= HOSTS_VERSION) };
        assert_eq!(hosts_from_json(&bytes).unwrap(), (with, vec![]));

        // Removing every project lowers the wire again; the local file
        // keeps the build's version.
        let bytes = hosts_to_json(&host_with_rule(None)).unwrap();
        assert_eq!(hosts_version(&bytes), Some(12));
        assert_eq!(HOSTS_VERSION, 18);
    }

    #[test]
    fn explicit_host_order_raises_the_wire_and_survives_round_trip() {
        let mut inventory = host_with_rule(Some("web-app"));
        inventory
            .put_host_first(Host::new(
                HostId::parse("z").unwrap(),
                Label::parse("Zebra").unwrap(),
                HostName::parse("z.test").unwrap(),
            ))
            .unwrap();
        let bytes = hosts_to_json(&inventory).unwrap();
        assert_eq!(hosts_version(&bytes), Some(16));
        assert_eq!(hosts_from_json(&bytes).unwrap(), (inventory, vec![]));
    }

    #[test]
    fn a_snapshot_is_version_12_and_carries_no_ai_output() {
        let mut inventory = Inventory::default();
        inventory.put_group(group("g1", None)).unwrap();
        let bytes = hosts_to_json(&inventory).unwrap();
        // A reader that only knows format 12 refuses anything newer.
        assert_eq!(hosts_version(&bytes), Some(12));
        assert!(!String::from_utf8(bytes).unwrap().contains("aiOutput"));
    }

    #[test]
    fn a_format_12_document_with_ai_output_reads_without_it() {
        let document = br#"{"version": 12, "groups": [{"id": "g1", "name": "g1", "settings": {"aiOutput": true}}], "hosts": [{"id": "h1", "label": "db", "address": "db.internal", "group": "g1", "settings": {"aiOutput": true, "user": "root"}}]}"#;
        let (inventory, repairs) = hosts_from_json(document).unwrap();
        assert_eq!(repairs, vec![]);
        assert_eq!(inventory.hosts().count(), 1);
        let again = String::from_utf8(hosts_to_json(&inventory).unwrap()).unwrap();
        assert!(!again.contains("aiOutput"));
        assert!(again.contains("root"));
    }

    #[test]
    fn an_older_device_s_hosts_document_with_the_retired_leave_reads_without_it() {
        let document = br#"{"version": 9, "groups": [{"id": "g1", "name": "g1", "settings": {"aiOutput": true}}], "hosts": [{"id": "h1", "label": "db", "address": "db.internal", "group": "g1", "settings": {"aiOutput": false}}]}"#;
        assert_eq!(hosts_version(document), Some(9));
        let (inventory, repairs) = hosts_from_json(document).unwrap();
        assert_eq!(repairs, vec![]);
        assert_eq!(inventory.hosts().count(), 1);
        assert_eq!(inventory.groups().count(), 1);
        let again = hosts_to_json(&inventory).unwrap();
        assert!(!String::from_utf8(again).unwrap().contains("aiOutput"));
    }

    #[test]
    fn an_older_device_s_host_with_an_ipv6_address_its_build_accepted_reads() {
        // `1:2:3` passed the IPv6 check of builds before the standard
        // library's; one such host must not stop the whole list syncing.
        let wire = br#"{"version": 12, "hosts": [
            {"id": "old", "label": "old", "address": "1:2:3"},
            {"id": "db", "label": "db", "address": "db.internal"}
        ]}"#;
        let (inventory, repairs) = hosts_from_json(wire).unwrap();
        assert_eq!(repairs, []);
        let mut addresses: Vec<_> = inventory.hosts().map(|h| h.address.to_string()).collect();
        addresses.sort();
        assert_eq!(addresses, ["1:2:3", "db.internal"]);
    }

    #[test]
    fn a_cycle_two_merged_lists_made_is_repaired_and_said() {
        let mut inventory = Inventory::default();
        inventory.put_group(group("g1", None)).unwrap();
        inventory.put_group(group("g2", Some("g1"))).unwrap();
        let mut file: serde_json::Value =
            serde_json::from_slice(&hosts_to_json(&inventory).unwrap()).unwrap();
        // As if another device had moved g1 under g2 meanwhile.
        for g in file["groups"].as_array_mut().unwrap() {
            if g["id"] == "g1" {
                g["parent"] = serde_json::json!("g2");
            }
        }
        let (repaired, repairs) = hosts_from_json(&serde_json::to_vec(&file).unwrap()).unwrap();
        assert_eq!(
            repairs,
            [Repair::GroupToRoot(GroupId::parse("g1").unwrap())]
        );
        assert_eq!(repaired, inventory);
    }
}
#[test]
fn project_interchange_filters_local_entries_and_repairs_order() {
    let local = br#"{"version":1,"local":[{"id":"local","path":"/local","name":"Local","origin":{"kind":"manual"},"order":0}],"projects":[{"id":"beta","host":"saved","path":"/beta","name":"Beta","origin":{"kind":"manual"},"order":12},{"id":"alpha","host":"saved","path":"/alpha","name":"Alpha","origin":{"kind":"manual"},"order":3}]}"#;
    assert!(projects_from_json(local).is_err());
    let list = crate::projects::from_json(local).unwrap();
    let encoded = projects_to_json(&list).unwrap();
    let json: serde_json::Value = serde_json::from_slice(&encoded).unwrap();
    assert!(json.get("local").is_none());
    let decoded = projects_from_json(&encoded).unwrap();
    assert!(decoded.local().next().is_none());
    assert!(
        decoded
            .synced()
            .map(|p| (p.id.as_str(), p.order))
            .eq([("alpha", 0), ("beta", 1)])
    );
}
