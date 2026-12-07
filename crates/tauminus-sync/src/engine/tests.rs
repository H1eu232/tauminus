// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Two devices sharing a folder, each with its own saved files: v0.5's
//! exit criteria, end to end through the real stores and sealing.

use std::path::PathBuf;
use std::sync::Arc;

use tauminus_app::ports::SyncPart;
use tauminus_app::trust::{Trust, TrustError};
use tauminus_app::{HostBook, SnippetBook, Syncer};
use tauminus_domain::{Host, HostId, HostName, Label};
use tauminus_store::{JsonHostStore, JsonSnippetStore, JsonTrustStore};

use super::*;
use crate::seal::Kdf;
use crate::target::Folder;

struct Device {
    hosts: HostBook,
    snippets: SnippetBook,
    trust: Trust,
    remote: Remote,
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("tauminus-sync-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

async fn device(dir: &Path, target: &Arc<Folder>, key: SyncKey) -> Device {
    std::fs::create_dir_all(dir).unwrap();
    Device {
        hosts: HostBook::open(Arc::new(JsonHostStore::new(dir.join("hosts.json"))))
            .await
            .unwrap(),
        snippets: SnippetBook::open(Arc::new(JsonSnippetStore::new(dir.join("snippets.json"))))
            .await
            .unwrap(),
        trust: Trust::open(Arc::new(JsonTrustStore::new(dir.join("sync-review.json"))))
            .await
            .unwrap(),
        remote: Remote::new(
            Arc::clone(target) as Arc<dyn Target>,
            key,
            dir.join("sync-state.json"),
        ),
    }
}

impl Device {
    async fn sync(&self) -> Merged {
        Syncer::default()
            .run(
                &self.hosts,
                &self.snippets,
                None,
                None,
                &self.trust,
                &self.remote,
            )
            .await
            .unwrap()
    }

    async fn host(&self, id: &str) -> Option<Host> {
        self.hosts
            .snapshot()
            .await
            .host(&HostId::parse(id).unwrap())
            .cloned()
    }
}

/// Two devices on one folder, the second joined with the passphrase.
async fn pair(name: &str) -> (Device, Device, PathBuf) {
    let root = scratch(name);
    let target = Arc::new(Folder::new(root.join("target")));
    let key = create(target.as_ref(), "correct horse", Kdf::LEAST).unwrap();
    let joined = join(target.as_ref(), "correct horse").unwrap();
    assert_eq!(joined.bytes(), key.bytes());
    let a = device(&root.join("a"), &target, key).await;
    let b = device(&root.join("b"), &target, joined).await;
    (a, b, root)
}

fn new_host(id: &str, label: &str, address: &str) -> Host {
    Host::new(
        HostId::parse(id).unwrap(),
        Label::parse(label).unwrap(),
        HostName::parse(address).unwrap(),
    )
}

fn project_data(local_id: &str) -> SyncData {
    use tauminus_domain::{HostPath, HostRef, Project, ProjectId, ProjectList, ProjectOrigin};

    let host = HostRef::Saved(HostId::parse("h1").unwrap());
    let mut data = SyncData::default();
    data.hosts
        .put_host(new_host("h1", "db", "db.internal"))
        .unwrap();
    let projects = ["alpha", "beta", "gamma", local_id]
        .into_iter()
        .zip(0..)
        .map(|(id, order)| Project {
            id: ProjectId::parse(id).unwrap(),
            host: if id == local_id {
                HostRef::Local
            } else {
                host.clone()
            },
            path: HostPath::parse_stored(&format!("/work/{id}")).unwrap(),
            name: Label::parse(id).unwrap(),
            origin: ProjectOrigin::Manual,
            order,
        })
        .collect();
    data.projects = ProjectList::new(projects).unwrap();
    data
}

async fn sync_projects(remote: &Remote, data: SyncData) -> Merged {
    let merged = remote.merge(data).await.unwrap();
    for part in [
        SyncPart::Identities,
        SyncPart::Hosts,
        SyncPart::Projects,
        SyncPart::Snippets,
    ] {
        remote.adopt(part).await.unwrap();
    }
    remote.publish().await.unwrap();
    merged
}

fn project_names(data: &SyncData) -> Vec<&str> {
    data.projects.synced().map(|p| p.name.as_str()).collect()
}

fn move_gamma(data: &mut SyncData) {
    data.projects
        .move_to(&tauminus_domain::ProjectId::parse("gamma").unwrap(), 0)
        .unwrap();
}

#[tokio::test]
async fn projects_sync_in_order_without_sharing_this_computer() {
    let (a, b, _root) = pair("project-order").await;
    let mut a_data = sync_projects(&a.remote, project_data("a-local")).await.data;
    let b_data = sync_projects(&b.remote, project_data("b-local")).await.data;
    assert_eq!(project_names(&b_data), ["alpha", "beta", "gamma"]);
    move_gamma(&mut a_data);
    sync_projects(&a.remote, a_data).await;
    let local = b_data.projects.local().cloned().collect::<Vec<_>>();
    let b_data = sync_projects(&b.remote, b_data).await.data;
    assert_eq!(project_names(&b_data), ["gamma", "alpha", "beta"]);
    assert!(b_data.projects.local().eq(&local));

    let (state, _) = a.remote.inner.load().unwrap();
    let name = object_name(&state.device, state.seq);
    let wire = a.remote.inner.target.get(&name, MAX_OBJECT).unwrap();
    let plain = unpack(&a.remote.inner.key.open(&name, &wire).unwrap(), MAX_PLAIN).unwrap();
    let json: Value = serde_json::from_slice(&plain).unwrap();
    assert!(!String::from_utf8_lossy(&plain).contains("a-local"));
    assert!(json["doc"]["records"].get("project:gamma").is_none());
    assert_eq!(json["documents"]["projects"]["version"], 1);
    assert!(
        json["documents"]["projects"]["doc"]["records"]
            .get("project:gamma")
            .is_some()
    );
}

#[tokio::test]
async fn an_offline_project_rename_and_reorder_both_survive() {
    let (a, b, root) = pair("project-offline").await;
    let mut a_data = sync_projects(&a.remote, project_data("a-local")).await.data;
    let mut b_data = sync_projects(&b.remote, project_data("b-local")).await.data;
    move_gamma(&mut a_data);
    b_data
        .projects
        .rename(
            &tauminus_domain::ProjectId::parse("beta").unwrap(),
            Label::parse("renamed beta").unwrap(),
        )
        .unwrap();
    let a_data = sync_projects(&a.remote, a_data).await.data;
    let b_data = sync_projects(&b.remote, b_data).await.data;
    let a_data = sync_projects(&a.remote, a_data).await.data;
    assert_eq!(project_names(&a_data), ["gamma", "alpha", "renamed beta"]);
    assert_eq!(project_names(&a_data), project_names(&b_data));
    let target = Folder::new(root.join("target"));
    let before = target.list().unwrap();
    sync_projects(&a.remote, a_data).await;
    sync_projects(&b.remote, b_data).await;
    assert_eq!(target.list().unwrap(), before);
}

#[tokio::test]
async fn project_documents_from_old_or_newer_peers_do_not_disrupt_host_sync() {
    let (a, b, root) = pair("project-versions").await;
    let mut a_data = sync_projects(&a.remote, project_data("a-local")).await.data;
    let b_data = sync_projects(&b.remote, project_data("b-local")).await.data;
    let target = Folder::new(root.join("target"));
    let key = &a.remote.inner.key;
    let mut b_data = b_data;
    for (label, future) in [
        ("old peer", false),
        ("newer peer", true),
        ("newer again", true),
    ] {
        a_data
            .hosts
            .put_host(new_host("h1", label, "db.internal"))
            .unwrap();
        move_gamma(&mut a_data);
        a_data = sync_projects(&a.remote, a_data).await.data;
        let (state, _) = a.remote.inner.load().unwrap();
        let name = object_name(&state.device, state.seq);
        let (_, mut payload) = objects(&target, key)
            .into_iter()
            .find(|(n, _)| *n == name)
            .unwrap();
        if future {
            // A reader must be able to skip a version whose doc cannot parse as a Doc.
            payload["documents"]["projects"] = serde_json::json!({"version": interchange::PROJECTS_VERSION + 1, "doc": ["future"]});
        } else {
            payload.as_object_mut().unwrap().remove("documents");
        }
        target.remove(&name).unwrap();
        let plain = serde_json::to_vec(&payload).unwrap();
        target
            .put_new(&name, &key.seal(&name, &pack(&plain).unwrap()).unwrap())
            .unwrap();
        let result = sync_projects(&b.remote, b_data).await;
        b_data = result.data;
        assert_eq!(
            b_data
                .hosts
                .host(&HostId::parse("h1").unwrap())
                .unwrap()
                .label
                .as_str(),
            label
        );
        assert_eq!(project_names(&b_data), ["alpha", "beta", "gamma"]);
        assert_eq!(
            result
                .notices
                .iter()
                .filter(|n| n.contains("newer project format"))
                .count(),
            usize::from(label == "newer peer")
        );
    }
}

#[tokio::test]
async fn projects_are_republished_after_an_older_build_rewrites_its_own_state() {
    let (a, b, root) = pair("project-downgrade").await;
    let mut a_data = sync_projects(&a.remote, project_data("a-local")).await.data;
    let b_data = sync_projects(&b.remote, project_data("b-local")).await.data;
    move_gamma(&mut a_data);
    let a_data = sync_projects(&a.remote, a_data).await.data;
    let target = Folder::new(root.join("target"));
    let key = &a.remote.inner.key;
    let base_path = a.remote.inner.projects_path("doc");
    let base = std::fs::read(&base_path).unwrap();

    // The older build writes its next object and rewrites only the legacy header.
    let (mut state, _) = a.remote.inner.load().unwrap();
    let old_name = object_name(&state.device, state.seq);
    let (_, mut payload) = objects(&target, key)
        .into_iter()
        .find(|(name, _)| *name == old_name)
        .unwrap();
    target.remove(&old_name).unwrap();
    state.seq += 1;
    let name = object_name(&state.device, state.seq);
    payload["seq"] = Value::from(state.seq);
    payload.as_object_mut().unwrap().remove("documents");
    let plain = serde_json::to_vec(&payload).unwrap();
    target
        .put_new(&name, &key.seal(&name, &pack(&plain).unwrap()).unwrap())
        .unwrap();
    let mut header = serde_json::to_value(state).unwrap();
    header.as_object_mut().unwrap().remove("projectSync");
    a.remote
        .inner
        .save_local(&a.remote.inner.state_path, "state", &header)
        .unwrap();
    let b_data = sync_projects(&b.remote, b_data).await.data;
    assert_eq!(project_names(&b_data), ["alpha", "beta", "gamma"]);

    sync_projects(&a.remote, a_data).await;
    assert_eq!(std::fs::read(base_path).unwrap(), base);
    let b_data = sync_projects(&b.remote, b_data).await.data;
    assert_eq!(project_names(&b_data), ["gamma", "alpha", "beta"]);
}

#[tokio::test]
async fn a_restart_after_saving_projects_keeps_the_staged_order_stamps() {
    let (a, b, root) = pair("project-stage").await;
    let mut a_data = sync_projects(&a.remote, project_data("a-local")).await.data;
    let b_data = sync_projects(&b.remote, project_data("b-local")).await.data;
    move_gamma(&mut a_data);
    sync_projects(&a.remote, a_data).await;

    let target = Folder::new(root.join("target"));
    let before = target.list().unwrap();
    let merged = b.remote.merge(b_data).await.unwrap();
    b.remote.adopt(SyncPart::Identities).await.unwrap();
    b.remote.adopt(SyncPart::Hosts).await.unwrap();
    // The project file was saved with the merged order, but adopt did not run.
    let b = restarted(b, &root, "b");
    let merged = sync_projects(&b.remote, merged.data).await;
    assert_eq!(project_names(&merged.data), ["gamma", "alpha", "beta"]);
    assert_eq!(target.list().unwrap(), before);
    let base = b
        .remote
        .inner
        .load_doc(&b.remote.inner.projects_path("doc"), "projects.doc")
        .unwrap()
        .unwrap();
    let (a_state, _) = a.remote.inner.load().unwrap();
    assert_eq!(
        base.records["project:gamma"].fields["order"].at.device,
        a_state.device
    );
}

fn append_projects(data: &mut SyncData, prefix: &str, count: u32) {
    use tauminus_domain::{HostPath, ProjectId};

    let mut projects: Vec<_> = data.projects.synced().cloned().collect();
    let template = projects.last().unwrap().clone();
    for offset in 1..=count {
        let id = format!("{prefix}-{offset}");
        let mut project = template.clone();
        project.id = ProjectId::parse(&id).unwrap();
        project.path = HostPath::parse_stored(&format!("/work/{id}")).unwrap();
        project.name = Label::parse(&id).unwrap();
        project.order += offset;
        projects.push(project);
    }
    data.projects.replace_synced(projects).unwrap();
}

#[tokio::test]
async fn concurrent_appends_normalize_ties_without_publishing_new_order_stamps() {
    let (a, b, root) = pair("project-ties").await;
    let mut a_data = sync_projects(&a.remote, project_data("a-local")).await.data;
    let mut b_data = sync_projects(&b.remote, project_data("b-local")).await.data;
    append_projects(&mut a_data, "append-a", 1);
    append_projects(&mut b_data, "append-b", 1);
    let a_data = sync_projects(&a.remote, a_data).await.data;
    let b_data = sync_projects(&b.remote, b_data).await.data;
    let target = Folder::new(root.join("target"));
    let before = target.list().unwrap();
    let a_data = sync_projects(&a.remote, a_data).await.data;
    assert_eq!(project_names(&a_data), project_names(&b_data));
    assert_eq!(
        project_names(&a_data),
        ["alpha", "beta", "gamma", "append-a-1", "append-b-1"]
    );
    assert!(b_data.projects.synced().map(|p| p.order).eq(0..5));
    sync_projects(&a.remote, a_data).await;
    sync_projects(&b.remote, b_data).await;
    assert_eq!(target.list().unwrap(), before);
    for device in [&a, &b] {
        let base = device
            .remote
            .inner
            .load_doc(&device.remote.inner.projects_path("doc"), "projects.doc")
            .unwrap()
            .unwrap();
        for id in ["project:append-a-1", "project:append-b-1"] {
            assert_eq!(base.records[id].fields["order"].value.as_f64(), Some(3.0));
        }
    }
}

#[tokio::test]
async fn appending_after_a_rank_tie_does_not_undo_a_peers_reorder() {
    use tauminus_domain::ProjectId;

    let (a, b, _root) = pair("project-add-reorder").await;
    let mut a_data = project_data("a-local");
    let mut b_data = project_data("b-local");
    let alpha = a_data.projects.synced().next().unwrap().clone();
    let beta = b_data.projects.synced().nth(1).unwrap().clone();
    a_data.projects.replace_synced(vec![]).unwrap();
    b_data.projects.replace_synced(vec![]).unwrap();
    let mut a_data = sync_projects(&a.remote, a_data).await.data;
    let mut b_data = sync_projects(&b.remote, b_data).await.data;
    a_data.projects.replace_synced(vec![alpha]).unwrap();
    b_data.projects.replace_synced(vec![beta]).unwrap();
    let a_data = sync_projects(&a.remote, a_data).await.data;
    let mut b_data = sync_projects(&b.remote, b_data).await.data;
    let mut a_data = sync_projects(&a.remote, a_data).await.data;
    assert_eq!(project_names(&a_data), ["alpha", "beta"]);
    assert_eq!(project_names(&a_data), project_names(&b_data));

    // A appends while offline. B publishes its reorder before A reconnects.
    append_projects(&mut a_data, "added", 1);
    b_data
        .projects
        .move_to(&ProjectId::parse("beta").unwrap(), 0)
        .unwrap();
    let b_data = sync_projects(&b.remote, b_data).await.data;
    let a_data = sync_projects(&a.remote, a_data).await.data;
    let b_data = sync_projects(&b.remote, b_data).await.data;
    assert_eq!(project_names(&a_data), ["beta", "alpha", "added-1"]);
    assert_eq!(project_names(&a_data), project_names(&b_data));
}

#[tokio::test]
async fn a_project_merge_over_the_limit_keeps_the_previous_base_and_is_retried() {
    use tauminus_domain::{MAX_PROJECTS_PER_HOST, ProjectId};

    let (a, b, _root) = pair("project-limit").await;
    let mut a_data = sync_projects(&a.remote, project_data("a-local")).await.data;
    let mut b_data = sync_projects(&b.remote, project_data("b-local")).await.data;
    let base_path = b.remote.inner.projects_path("doc");
    let before = std::fs::read(&base_path).unwrap();
    append_projects(
        &mut a_data,
        "append-a",
        u32::try_from(MAX_PROJECTS_PER_HOST - 3).unwrap(),
    );
    append_projects(&mut b_data, "append-b", 1);
    a_data
        .hosts
        .put_host(new_host("h1", "renamed host", "db.internal"))
        .unwrap();
    sync_projects(&a.remote, a_data).await;

    let result = sync_projects(&b.remote, b_data.clone()).await;
    assert_eq!(result.data.projects, b_data.projects);
    assert_eq!(std::fs::read(&base_path).unwrap(), before);
    assert_eq!(
        result
            .data
            .hosts
            .host(&HostId::parse("h1").unwrap())
            .unwrap()
            .label
            .as_str(),
        "renamed host"
    );
    assert!(
        result
            .notices
            .iter()
            .any(|n| n.contains("projects on one host"))
    );

    b_data = result.data;
    b_data
        .projects
        .remove(&ProjectId::parse("append-b-1").unwrap())
        .unwrap();
    let result = sync_projects(&b.remote, b_data).await;
    assert_eq!(result.notices, Vec::<String>::new());
    assert_eq!(result.data.projects.synced().count(), MAX_PROJECTS_PER_HOST);
}

#[tokio::test]
async fn two_devices_edit_one_host_offline_and_sync_without_losing_either() {
    let (a, b, root) = pair("offline").await;
    a.hosts
        .edit(|i| i.put_host(new_host("h1", "db", "db.internal")))
        .await
        .unwrap();
    a.sync().await;
    b.sync().await;
    assert_eq!(b.host("h1").await.unwrap().label.as_str(), "db");

    // Offline: A renames the host, B sets its port and a tag.
    a.hosts
        .edit(|i| {
            let mut host = i.host(&HostId::parse("h1").unwrap()).unwrap().clone();
            host.label = Label::parse("db-primary").unwrap();
            i.put_host(host)
        })
        .await
        .unwrap();
    b.hosts
        .edit(|i| {
            let mut host = i.host(&HostId::parse("h1").unwrap()).unwrap().clone();
            host.settings.port = Some(2222);
            host.set_tags(vec![tauminus_domain::Tag::parse("prod").unwrap()])?;
            i.put_host(host)
        })
        .await
        .unwrap();
    a.sync().await;
    let on_b = b.sync().await;
    assert!(on_b.clashes.is_empty(), "{:?}", on_b.clashes);
    a.sync().await;
    for device in [&a, &b] {
        let host = device.host("h1").await.unwrap();
        assert_eq!(host.label.as_str(), "db-primary");
        assert_eq!(host.settings.port, Some(2222));
        assert_eq!(host.tags().len(), 1);
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn the_target_holds_only_ciphertext() {
    let (a, b, root) = pair("cipher").await;
    let canary = "canary-7f3a.internal";
    a.hosts
        .edit(|i| i.put_host(new_host("h1", "canary-label-91c", canary)))
        .await
        .unwrap();
    a.snippets
        .edit(|l| {
            l.put(tauminus_domain::Snippet::new(
                tauminus_domain::SnippetId::parse("s1").unwrap(),
                Label::parse("deploy").unwrap(),
                None,
                "echo canary-body-55e".into(),
            )?)
        })
        .await
        .unwrap();
    a.sync().await;
    b.sync().await;
    assert!(b.host("h1").await.is_some());
    let mut files = 0;
    let mut stack = vec![root.join("target")];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            files += 1;
            let bytes = std::fs::read(&path).unwrap();
            assert!(
                bytes.starts_with(b"TMS1") || bytes.starts_with(b"TMK1"),
                "{path:?} is not sealed"
            );
            // Long enough that random ciphertext holds none by chance: a
            // two-byte id would turn up in one object in a few dozen.
            for secret in [canary, "canary-label-91c", "canary-body-55e"] {
                assert!(
                    !bytes.windows(secret.len()).any(|w| w == secret.as_bytes()),
                    "{secret} in {path:?}"
                );
            }
            for secret in [canary, "canary-label-91c", "deploy", "h1"] {
                assert!(
                    !path.to_string_lossy().contains(secret),
                    "{secret} in a name"
                );
            }
        }
    }
    // The key file, and one object per device: older ones are gone.
    assert_eq!(files, 3);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn the_same_field_changed_on_both_devices_keeps_the_later_and_names_the_other() {
    let (a, b, root) = pair("clash").await;
    a.hosts
        .edit(|i| i.put_host(new_host("h1", "db", "db.internal")))
        .await
        .unwrap();
    a.sync().await;
    b.sync().await;
    for (device, label) in [(&a, "from-a"), (&b, "from-b")] {
        device
            .hosts
            .edit(|i| {
                let mut host = i.host(&HostId::parse("h1").unwrap()).unwrap().clone();
                host.label = Label::parse(label).unwrap();
                i.put_host(host)
            })
            .await
            .unwrap();
    }
    a.sync().await;
    let on_b = b.sync().await;
    assert_eq!(on_b.clashes.len(), 1, "{:?}", on_b.clashes);
    let clash = &on_b.clashes[0];
    assert_eq!(clash.field, "label");
    assert_eq!(
        [clash.kept.as_str(), clash.lost.as_str()]
            .iter()
            .copied()
            .collect::<BTreeSet<_>>(),
        BTreeSet::from(["from-a", "from-b"])
    );
    a.sync().await;
    assert_eq!(
        a.host("h1").await.unwrap().label,
        b.host("h1").await.unwrap().label,
        "both devices settle on one"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn a_delete_wins_over_a_later_edit_on_another_device() {
    let (a, b, root) = pair("delete").await;
    a.hosts
        .edit(|i| i.put_host(new_host("h1", "db", "db.internal")))
        .await
        .unwrap();
    a.sync().await;
    b.sync().await;
    a.hosts
        .edit(|i| i.remove_host(&HostId::parse("h1").unwrap()).map(|_| ()))
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    b.hosts
        .edit(|i| {
            let mut host = i.host(&HostId::parse("h1").unwrap()).unwrap().clone();
            host.settings.port = Some(2200);
            i.put_host(host)
        })
        .await
        .unwrap();
    a.sync().await;
    let on_b = b.sync().await;
    assert_eq!(on_b.clashes.len(), 1, "{:?}", on_b.clashes);
    a.sync().await;
    assert!(a.host("h1").await.is_none());
    assert!(b.host("h1").await.is_none());
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn a_snapshot_is_written_at_the_hosts_version_older_peers_read() {
    // The newest hosts version a peer from before version 13 accepts.
    const OLDEST_PEER_READS: u32 = 12;
    let (a, _b, root) = pair("wire").await;
    a.hosts
        .edit(|i| i.put_host(new_host("h1", "db", "db.internal")))
        .await
        .unwrap();
    a.sync().await;
    let target = Folder::new(root.join("target"));
    let key = join(&target, "correct horse").unwrap();
    let mut seen = 0;
    for name in target.list().unwrap() {
        let Ok(object) = target.get(&name, MAX_PLAIN) else {
            continue;
        };
        let Ok(packed) = key.open(&name, &object) else {
            continue;
        };
        let Ok(plain) = unpack(&packed, MAX_PLAIN) else {
            continue;
        };
        let Ok(header) = serde_json::from_slice::<Header>(&plain) else {
            continue;
        };
        // The check an older reader runs before it parses the doc.
        assert!(header.hosts_version <= OLDEST_PEER_READS, "{name}");
        assert_eq!(header.hosts_version, interchange::HOSTS_WIRE_VERSION);
        seen += 1;
    }
    assert!(seen > 0, "no object was read back");
    let _ = std::fs::remove_dir_all(&root);
}

/// Every object on the target that opens, with its name and payload JSON.
fn objects(target: &Folder, key: &SyncKey) -> Vec<(String, Value)> {
    target
        .list()
        .unwrap()
        .into_iter()
        .filter_map(|name| {
            let object = target.get(&name, MAX_PLAIN).ok()?;
            let packed = key.open(&name, &object).ok()?;
            let plain = unpack(&packed, MAX_PLAIN).ok()?;
            Some((name, serde_json::from_slice(&plain).ok()?))
        })
        .collect()
}

#[tokio::test]
async fn a_peer_s_retired_ai_output_survives_a_merge_and_a_republish_unchanged() {
    let (a, b, root) = pair("legacy").await;
    let target = Folder::new(root.join("target"));
    let key = join(&target, "correct horse").unwrap();
    a.hosts
        .edit(|i| i.put_host(new_host("h1", "db", "db.internal")))
        .await
        .unwrap();
    a.sync().await;
    // Model an older build's object: its host record holds an explicit
    // `aiOutput: false`, which the review list's approval covers.
    // A record on the wire is `[deleted, {field: [ms, n, device, value]}]`.
    let (name, mut payload) = objects(&target, &key)
        .into_iter()
        .find(|(_, p)| p["doc"]["records"]["host:h1"].is_array())
        .expect("a's object");
    let mut cell = payload["doc"]["records"]["host:h1"][1]["label"].clone();
    cell[3] = serde_json::json!(false);
    payload["doc"]["records"]["host:h1"][1]["settings.aiOutput"] = cell.clone();
    target.remove(&name).unwrap();
    target
        .put_new(
            &name,
            &key.seal(&name, &pack(payload.to_string().as_bytes()).unwrap())
                .unwrap(),
        )
        .unwrap();
    // The new build merges, saves its local files, and republishes.
    b.sync().await;
    b.sync().await;
    assert!(b.host("h1").await.is_some());
    let local = std::fs::read_to_string(root.join("b").join("hosts.json")).unwrap();
    assert!(!local.contains("aiOutput"), "{local}");
    // What b published still holds the field, same value and same stamp, and
    // none of its objects tombstones it, so an old reader rebuilds the same
    // record and its approval still covers it.
    let mut b_objects = 0;
    for (n, p) in objects(&target, &key) {
        if p["device"] == payload["device"] {
            continue;
        }
        assert_eq!(
            p["doc"]["records"]["host:h1"][1]["settings.aiOutput"], cell,
            "{n}"
        );
        b_objects += 1;
    }
    assert!(b_objects > 0, "b published nothing");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn a_wrong_passphrase_and_a_newer_device_stop_the_sync() {
    let (a, b, root) = pair("refuse").await;
    let target = Folder::new(root.join("target"));
    assert!(matches!(join(&target, "wrong"), Err(SyncError::Sealed(_))));
    a.sync().await;
    // A device on a newer format writes its object.
    let key = join(&target, "correct horse").unwrap();
    let device = "ffffffffffffffffffffffffffffffff";
    let name = object_name(device, 1);
    let payload = serde_json::json!({
        "schema": SCHEMA + 1, "hostsVersion": 99, "snippetsVersion": 1,
        "device": device, "seq": 1, "doc": {"devices": [], "records": {}}
    });
    target
        .put_new(
            &name,
            &key.seal(&name, &pack(payload.to_string().as_bytes()).unwrap())
                .unwrap(),
        )
        .unwrap();
    let result = Syncer::default()
        .run(&b.hosts, &b.snippets, None, None, &b.trust, &b.remote)
        .await;
    assert!(
        matches!(
            result,
            Err(tauminus_app::SyncRunError::Sync(SyncError::Newer(_)))
        ),
        "{result:?}"
    );
    // A forged object, sealed with another key, is not read, and the sync
    // goes on with what the other devices wrote.
    target.remove(&name).unwrap();
    let forged = SyncKey::random().unwrap().seal(&name, b"{}").unwrap();
    target.put_new(&name, &forged).unwrap();
    let merged = b.sync().await;
    assert_eq!(merged.notices.len(), 1, "{:?}", merged.notices);
    assert!(
        merged.notices[0].contains("were not read"),
        "{:?}",
        merged.notices
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn an_older_object_offered_again_is_not_read() {
    let (a, b, root) = pair("replay").await;
    let target = Folder::new(root.join("target"));
    a.hosts
        .edit(|i| i.put_host(new_host("h1", "db", "db.internal")))
        .await
        .unwrap();
    a.sync().await;
    let old_name = target
        .list()
        .unwrap()
        .into_iter()
        .find(|n| n != KEY)
        .unwrap();
    let old = target.get(&old_name, MAX_OBJECT).unwrap();
    a.hosts
        .edit(|i| i.remove_host(&HostId::parse("h1").unwrap()).map(|_| ()))
        .await
        .unwrap();
    a.sync().await;
    b.sync().await;
    assert!(b.host("h1").await.is_none());
    // The newer object withheld, the old one put back: B keeps what it has.
    for name in target.list().unwrap().into_iter().filter(|n| n != KEY) {
        target.remove(&name).unwrap();
    }
    target.put_new(&old_name, &old).unwrap();
    b.sync().await;
    assert!(
        b.host("h1").await.is_none(),
        "the replay brought nothing back"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn a_sync_that_changed_nothing_writes_nothing() {
    let (a, b, root) = pair("idle").await;
    a.hosts
        .edit(|i| i.put_host(new_host("h1", "db", "db.internal")))
        .await
        .unwrap();
    a.sync().await;
    b.sync().await;
    let target = Folder::new(root.join("target"));
    let before = target.list().unwrap();
    a.sync().await;
    b.sync().await;
    assert_eq!(target.list().unwrap(), before, "no new objects");
    // An edit is published again.
    a.hosts
        .edit(|i| i.put_host(new_host("h2", "web", "web.internal")))
        .await
        .unwrap();
    a.sync().await;
    assert_ne!(target.list().unwrap(), before);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn a_damaged_newest_object_falls_back_to_the_one_before() {
    let (a, b, root) = pair("fallback").await;
    let target = Folder::new(root.join("target"));
    a.hosts
        .edit(|i| i.put_host(new_host("h1", "db", "db.internal")))
        .await
        .unwrap();
    a.sync().await;
    let good = target
        .list()
        .unwrap()
        .into_iter()
        .find(|n| n != KEY)
        .unwrap();
    let (device, seq) = parse_object(&good).unwrap();
    // A newer object for A, damaged: B reads A's good one instead.
    target
        .put_new(&object_name(device, seq + 1), b"TMS1 not sealed")
        .unwrap();
    let merged = b.sync().await;
    assert!(b.host("h1").await.is_some());
    assert_eq!(merged.notices.len(), 1, "{:?}", merged.notices);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn a_short_passphrase_is_refused() {
    let root = scratch("short");
    let target = Folder::new(root.join("target"));
    assert!(matches!(
        create(&target, "short", Kdf::LEAST),
        Err(SyncError::Sealed(_))
    ));
    let _ = std::fs::remove_dir_all(&root);
}

async fn rename(device: &Device, id: &str, label: &str) {
    device
        .hosts
        .edit(|i| {
            let mut host = i.host(&HostId::parse(id).unwrap()).unwrap().clone();
            host.label = Label::parse(label).unwrap();
            i.put_host(host)
        })
        .await
        .unwrap();
}

async fn label(device: &Device, id: &str) -> Option<String> {
    device.host(id).await.map(|h| h.label.as_str().to_owned())
}

/// Two devices that both hold host `h1`, labelled `db`.
async fn shared(name: &str) -> (Device, Device, PathBuf) {
    let (a, b, root) = pair(name).await;
    a.hosts
        .edit(|i| i.put_host(new_host("h1", "db", "db.internal")))
        .await
        .unwrap();
    a.sync().await;
    b.sync().await;
    (a, b, root)
}

#[tokio::test]
async fn a_sync_cut_short_after_writing_is_redone_whole() {
    let (a, b, root) = shared("redo").await;
    let state = root.join("a").join("sync-state.json");
    let saved = std::fs::read(&state).unwrap();
    rename(&a, "h1", "db-2").await;
    a.sync().await;
    // As if it stopped before saving its state: the object is out, the
    // state is the one before.
    std::fs::write(&state, &saved).unwrap();
    rename(&a, "h1", "db-3").await;
    a.sync().await;
    b.sync().await;
    assert_eq!(label(&b, "h1").await.as_deref(), Some("db-3"));
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn a_sync_whose_publish_failed_does_not_take_others_values_for_its_own() {
    let (a, b, root) = shared("down").await;
    rename(&b, "h1", "v1").await;
    b.sync().await;
    // A has an edit of its own to publish, takes v1 and saves both, but the
    // target is gone before it publishes.
    a.hosts
        .edit(|i| i.put_host(new_host("h2", "web", "web.internal")))
        .await
        .unwrap();
    let target = root.join("target");
    let aside = root.join("target-away");
    let local = SyncData {
        hosts: a.hosts.snapshot().await,
        snippets: a.snippets.snapshot().await,
        identities: Vec::new(),
        ..SyncData::default()
    };
    let merged = a.remote.merge(local.clone()).await.unwrap();
    assert!(
        a.hosts
            .replace_if(&local.hosts, merged.data.hosts.clone())
            .await
            .unwrap()
    );
    a.remote.adopt(SyncPart::Hosts).await.unwrap();
    a.remote.adopt(SyncPart::Projects).await.unwrap();
    a.remote.adopt(SyncPart::Snippets).await.unwrap();
    a.remote.adopt(SyncPart::Identities).await.unwrap();
    // A file where the folder was: nothing can be written there.
    std::fs::rename(&target, &aside).unwrap();
    std::fs::write(&target, b"").unwrap();
    assert!(a.remote.publish().await.is_err());
    std::fs::remove_file(&target).unwrap();
    std::fs::rename(&aside, &target).unwrap();
    // B renames again; A's next sync must not undo it.
    rename(&b, "h1", "v2").await;
    b.sync().await;
    a.sync().await;
    assert_eq!(label(&a, "h1").await.as_deref(), Some("v2"));
    b.sync().await;
    assert_eq!(label(&b, "h1").await.as_deref(), Some("v2"));
    assert!(b.host("h2").await.is_some(), "A's edit got out after all");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn the_device_whose_value_lost_is_told_on_its_next_sync() {
    let (a, b, root) = shared("told").await;
    rename(&b, "h1", "from-b").await;
    rename(&a, "h1", "from-a").await;
    a.sync().await;
    let on_b = b.sync().await;
    assert_eq!(on_b.clashes.len(), 1, "{:?}", on_b.clashes);
    // The device that synced last wins; A learns its value lost.
    assert_eq!(label(&b, "h1").await.as_deref(), Some("from-b"));
    let on_a = a.sync().await;
    assert_eq!(on_a.clashes.len(), 1, "{:?}", on_a.clashes);
    assert_eq!(on_a.clashes[0].lost, "from-a");
    assert_eq!(on_a.clashes[0].kept, "from-b");
    // Told once.
    assert_eq!(a.sync().await.clashes.len(), 0);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn a_delete_against_an_edit_is_a_clash_either_way() {
    let (a, b, root) = shared("delete-edit").await;
    rename(&b, "h1", "edited").await;
    b.sync().await;
    a.hosts
        .edit(|i| i.remove_host(&HostId::parse("h1").unwrap()).map(|_| ()))
        .await
        .unwrap();
    let on_a = a.sync().await;
    assert_eq!(on_a.clashes.len(), 1, "{:?}", on_a.clashes);
    assert_eq!(on_a.clashes[0].field, crate::doc::DELETED);
    let on_b = b.sync().await;
    assert!(
        on_b.clashes.iter().any(|c| c.field == crate::doc::DELETED),
        "B is told its edit lost: {:?}",
        on_b.clashes
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn a_device_that_lost_its_state_does_not_undo_newer_edits() {
    let (a, b, root) = shared("reset").await;
    b.hosts
        .edit(|i| i.put_host(new_host("h2", "web", "web.internal")))
        .await
        .unwrap();
    b.sync().await;
    a.sync().await;
    rename(&b, "h1", "renamed").await;
    b.hosts
        .edit(|i| i.remove_host(&HostId::parse("h2").unwrap()).map(|_| ()))
        .await
        .unwrap();
    b.sync().await;
    // A loses its sync state, as on a reinstall, with its old hosts.json.
    std::fs::remove_file(root.join("a").join("sync-state.json")).unwrap();
    let on_a = Syncer::default()
        .run(&a.hosts, &a.snippets, None, None, &a.trust, &a.remote)
        .await
        .unwrap();
    assert!(!on_a.clashes.is_empty(), "A is told its old values lost");
    b.sync().await;
    for device in [&a, &b] {
        assert_eq!(label(device, "h1").await.as_deref(), Some("renamed"));
    }
    assert!(b.host("h2").await.is_none(), "the delete stands");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn tags_two_devices_add_past_the_limit_are_cut_alike_and_said() {
    let (a, b, root) = shared("tags").await;
    for (device, prefix) in [(&a, "a"), (&b, "b")] {
        device
            .hosts
            .edit(|i| {
                let mut host = i.host(&HostId::parse("h1").unwrap()).unwrap().clone();
                let tags = (0..20)
                    .map(|n| tauminus_domain::Tag::parse(&format!("{prefix}{n:02}")).unwrap())
                    .collect();
                host.set_tags(tags)?;
                i.put_host(host)
            })
            .await
            .unwrap();
    }
    a.sync().await;
    let on_b = b.sync().await;
    assert_eq!(on_b.notices.len(), 1, "{:?}", on_b.notices);
    a.sync().await;
    let tags = |h: Host| h.tags().to_vec();
    assert_eq!(tags(a.host("h1").await.unwrap()).len(), 32);
    assert_eq!(
        tags(a.host("h1").await.unwrap()),
        tags(b.host("h1").await.unwrap())
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn the_same_value_on_both_devices_is_no_clash() {
    let (a, b, root) = shared("same").await;
    rename(&a, "h1", "same").await;
    rename(&b, "h1", "same").await;
    a.sync().await;
    assert_eq!(b.sync().await.clashes, []);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn an_object_naming_another_is_not_read() {
    let (a, b, root) = shared("misnamed").await;
    let target = Folder::new(root.join("target"));
    let key = join(&target, "correct horse").unwrap();
    // Sealed under its own name, but saying it is device ffff…'s seq 9.
    let device = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
    let name = object_name(device, 1);
    let payload = serde_json::json!({
        "schema": SCHEMA, "hostsVersion": 1, "snippetsVersion": 1,
        "device": "ffffffffffffffffffffffffffffffff", "seq": 9, "doc": {"devices": [], "records": {}}
    });
    target
        .put_new(
            &name,
            &key.seal(&name, &pack(payload.to_string().as_bytes()).unwrap())
                .unwrap(),
        )
        .unwrap();
    let merged = b.sync().await;
    assert!(merged.notices.iter().any(|n| n.contains("were not read")));
    assert!(a.host("h1").await.is_some());
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn a_device_keeps_one_object_on_the_target() {
    let (a, _b, root) = shared("one").await;
    rename(&a, "h1", "one").await;
    a.sync().await;
    rename(&a, "h1", "two").await;
    a.sync().await;
    let target = Folder::new(root.join("target"));
    let device = std::fs::read_dir(root.join("target").join("devices"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    for d in device {
        let own = target
            .list()
            .unwrap()
            .into_iter()
            .filter(|n| n.contains(&d))
            .count();
        assert_eq!(own, 1, "{d}");
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// A folder that counts the objects read from it.
struct Counting {
    folder: Folder,
    gets: std::sync::atomic::AtomicUsize,
}

impl Target for Counting {
    fn refresh(&self) -> std::io::Result<()> {
        self.folder.refresh()
    }
    fn list(&self) -> std::io::Result<Vec<String>> {
        self.folder.list()
    }
    fn get(&self, name: &str, limit: u64) -> std::io::Result<Vec<u8>> {
        self.gets.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.folder.get(name, limit)
    }
    fn put_new(&self, name: &str, bytes: &[u8]) -> std::io::Result<()> {
        self.folder.put_new(name, bytes)
    }
    fn remove(&self, name: &str) -> std::io::Result<()> {
        self.folder.remove(name)
    }
    fn flush(&self) -> std::io::Result<()> {
        self.folder.flush()
    }
}

#[tokio::test]
async fn a_sync_with_nothing_new_anywhere_reads_no_object() {
    let (a, _b, root) = shared("nothing-new").await;
    let counting = Arc::new(Counting {
        folder: Folder::new(root.join("target")),
        gets: std::sync::atomic::AtomicUsize::new(0),
    });
    let c = device(
        &root.join("c"),
        &Arc::new(Folder::new(root.join("target"))),
        join(&counting.folder, "correct horse").unwrap(),
    )
    .await;
    let c = Device {
        remote: Remote::new(
            Arc::clone(&counting) as Arc<dyn Target>,
            join(&counting.folder, "correct horse").unwrap(),
            root.join("c").join("sync-state.json"),
        ),
        ..c
    };
    c.sync().await;
    assert!(c.host("h1").await.is_some());
    let first = counting.gets.load(std::sync::atomic::Ordering::SeqCst);
    assert!(first > 0);
    c.sync().await;
    c.sync().await;
    assert_eq!(
        counting.gets.load(std::sync::atomic::Ordering::SeqCst),
        first,
        "nothing new: nothing read"
    );
    // A new object from A is read, once.
    rename(&a, "h1", "again").await;
    a.sync().await;
    c.sync().await;
    assert_eq!(label(&c, "h1").await.as_deref(), Some("again"));
    assert_eq!(
        counting.gets.load(std::sync::atomic::Ordering::SeqCst),
        first + 1
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// Every object on the target, opened, as text.
fn opened(root: &Path) -> Vec<String> {
    let target = Folder::new(root.join("target"));
    let key = join(&target, "correct horse").unwrap();
    target
        .list()
        .unwrap()
        .into_iter()
        .filter(|n| n != KEY)
        .map(|n| {
            let sealed = target.get(&n, MAX_OBJECT).unwrap();
            let packed = key.open(&n, &sealed).unwrap();
            String::from_utf8(unpack(&packed, MAX_PLAIN).unwrap().to_vec()).unwrap()
        })
        .collect()
}

/// `device` again, as after a restart: what was in memory is gone.
fn restarted(device: Device, root: &Path, dir: &str) -> Device {
    let target = Arc::new(Folder::new(root.join("target")));
    let key = join(target.as_ref(), "correct horse").unwrap();
    Device {
        remote: Remote::new(target, key, root.join(dir).join("sync-state.json")),
        ..device
    }
}

fn snippet(id: &str, body: &str) -> tauminus_domain::Snippet {
    tauminus_domain::Snippet::new(
        tauminus_domain::SnippetId::parse(id).unwrap(),
        Label::parse("deploy").unwrap(),
        None,
        body.into(),
    )
    .unwrap()
}

async fn body(device: &Device, id: &str) -> String {
    device
        .snippets
        .snapshot()
        .await
        .get(&tauminus_domain::SnippetId::parse(id).unwrap())
        .unwrap()
        .body()
        .to_owned()
}

#[tokio::test]
async fn what_one_device_deletes_leaves_every_object() {
    let (a, b, root) = pair("leaves").await;
    a.hosts
        .edit(|i| i.put_host(new_host("h1", "db", "canary-deleted.internal")))
        .await
        .unwrap();
    a.sync().await;
    b.sync().await;
    b.hosts
        .edit(|i| i.remove_host(&HostId::parse("h1").unwrap()).map(|_| ()))
        .await
        .unwrap();
    b.sync().await;
    a.sync().await;
    // A wrote nothing of its own: it writes the base the others changed a
    // little later, in one object for however many edits came meanwhile.
    let target = Arc::new(Folder::new(root.join("target")));
    let a = Device {
        remote: Remote::with_clock(
            target.clone(),
            join(target.as_ref(), "correct horse").unwrap(),
            root.join("a").join("sync-state.json"),
            sixty_one_minutes_on,
        ),
        ..a
    };
    a.sync().await;
    let objects = opened(&root);
    assert_eq!(objects.len(), 2);
    for text in objects {
        assert!(!text.contains("canary-deleted"), "{text}");
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn a_restart_between_saving_the_lists_and_the_base_keeps_the_others_values_theirs() {
    let (a, b, root) = shared("restart").await;
    rename(&b, "h1", "v1").await;
    b.sync().await;
    // A saves v1 to its lists, then stops before its base is saved.
    let local = SyncData {
        hosts: a.hosts.snapshot().await,
        snippets: a.snippets.snapshot().await,
        identities: Vec::new(),
        ..SyncData::default()
    };
    let merged = a.remote.merge(local.clone()).await.unwrap();
    assert!(
        a.hosts
            .replace_if(&local.hosts, merged.data.hosts)
            .await
            .unwrap()
    );
    let a = restarted(a, &root, "a");
    rename(&b, "h1", "v2").await;
    b.sync().await;
    a.sync().await;
    b.sync().await;
    assert_eq!(label(&a, "h1").await.as_deref(), Some("v2"));
    assert_eq!(label(&b, "h1").await.as_deref(), Some("v2"));
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn a_first_sync_cut_short_is_still_a_first_sync_after() {
    let (a, b, root) = shared("first-cut").await;
    a.snippets
        .edit(|l| l.put(snippet("s1", "echo old")))
        .await
        .unwrap();
    a.sync().await;
    b.sync().await;
    b.snippets
        .edit(|l| l.put(snippet("s1", "echo new")))
        .await
        .unwrap();
    b.sync().await;
    // A loses its state, keeps its old lists, and its first sync stops
    // once the hosts are saved.
    std::fs::remove_file(root.join("a").join("sync-state.json")).unwrap();
    let a = restarted(a, &root, "a");
    let local = SyncData {
        hosts: a.hosts.snapshot().await,
        snippets: a.snippets.snapshot().await,
        identities: Vec::new(),
        ..SyncData::default()
    };
    let merged = a.remote.merge(local.clone()).await.unwrap();
    assert!(
        a.hosts
            .replace_if(&local.hosts, merged.data.hosts)
            .await
            .unwrap()
    );
    a.remote.adopt(SyncPart::Hosts).await.unwrap();
    let a = restarted(a, &root, "a");
    a.sync().await;
    b.sync().await;
    assert_eq!(body(&a, "s1").await, "echo new");
    assert_eq!(body(&b, "s1").await, "echo new");
    let _ = std::fs::remove_dir_all(&root);
}

/// Makes the target folder unwritable until `restore` is called.
fn break_target(root: &Path) {
    let target = root.join("target");
    std::fs::rename(&target, root.join("target-away")).unwrap();
    std::fs::write(&target, b"").unwrap();
}

fn restore(root: &Path) {
    let target = root.join("target");
    std::fs::remove_file(&target).unwrap();
    std::fs::rename(root.join("target-away"), &target).unwrap();
}

#[tokio::test]
async fn a_clash_whose_publish_failed_is_told_on_the_next() {
    let (a, b, root) = shared("untold").await;
    rename(&b, "h1", "from-b").await;
    b.sync().await;
    rename(&a, "h1", "from-a").await;
    let local = SyncData {
        hosts: a.hosts.snapshot().await,
        snippets: a.snippets.snapshot().await,
        identities: Vec::new(),
        ..SyncData::default()
    };
    let merged = a.remote.merge(local.clone()).await.unwrap();
    assert_eq!(merged.clashes.len(), 1);
    assert!(
        a.hosts
            .replace_if(&local.hosts, merged.data.hosts)
            .await
            .unwrap()
    );
    a.remote.adopt(SyncPart::Hosts).await.unwrap();
    a.remote.adopt(SyncPart::Projects).await.unwrap();
    a.remote.adopt(SyncPart::Snippets).await.unwrap();
    a.remote.adopt(SyncPart::Identities).await.unwrap();
    break_target(&root);
    assert!(a.remote.publish().await.is_err());
    restore(&root);
    // Nothing new: the retry still publishes, and still lists the clash.
    assert_eq!(a.sync().await.clashes.len(), 1);
    let on_b = b.sync().await;
    assert_eq!(on_b.clashes.len(), 1, "B is told its value lost");
    assert_eq!(label(&b, "h1").await.as_deref(), Some("from-a"));
    // Told once.
    assert_eq!(a.sync().await.clashes, []);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn an_edit_whose_publish_failed_gets_out_on_a_sync_with_nothing_new() {
    let (a, b, root) = shared("retry").await;
    rename(&a, "h1", "out").await;
    let local = SyncData {
        hosts: a.hosts.snapshot().await,
        snippets: a.snippets.snapshot().await,
        identities: Vec::new(),
        ..SyncData::default()
    };
    let merged = a.remote.merge(local.clone()).await.unwrap();
    assert!(
        a.hosts
            .replace_if(&local.hosts, merged.data.hosts)
            .await
            .unwrap()
    );
    a.remote.adopt(SyncPart::Hosts).await.unwrap();
    a.remote.adopt(SyncPart::Projects).await.unwrap();
    a.remote.adopt(SyncPart::Snippets).await.unwrap();
    a.remote.adopt(SyncPart::Identities).await.unwrap();
    break_target(&root);
    assert!(a.remote.publish().await.is_err());
    restore(&root);
    a.sync().await;
    b.sync().await;
    assert_eq!(label(&b, "h1").await.as_deref(), Some("out"));
    let _ = std::fs::remove_dir_all(&root);
}

/// This device's object names on the target.
fn own_objects(root: &Path, other_than: &[&str]) -> Vec<String> {
    Folder::new(root.join("target"))
        .list()
        .unwrap()
        .into_iter()
        .filter(|n| n != KEY && !other_than.iter().any(|o| n.contains(o)))
        .collect()
}

#[tokio::test]
async fn a_device_whose_object_went_writes_it_again() {
    let (a, b, root) = shared("gone-own").await;
    let names = own_objects(&root, &[]);
    assert_eq!(names.len(), 2);
    let target = Folder::new(root.join("target"));
    for name in &names {
        target.remove(name).unwrap();
    }
    a.sync().await;
    assert_eq!(own_objects(&root, &[]).len(), 1);
    let c = restarted(
        device(
            &root.join("c"),
            &Arc::new(target),
            join(&Folder::new(root.join("target")), "correct horse").unwrap(),
        )
        .await,
        &root,
        "c",
    );
    c.sync().await;
    assert!(c.host("h1").await.is_some());
    drop(b);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn an_object_number_the_target_planted_past_this_devices_is_removed() {
    let (a, b, root) = shared("planted").await;
    let target = Folder::new(root.join("target"));
    let before = own_objects(&root, &[]);
    rename(&a, "h1", "mark").await;
    a.sync().await;
    let a_object = own_objects(&root, &[])
        .into_iter()
        .find(|n| !before.contains(n))
        .unwrap();
    let (device, _) = parse_object(&a_object).unwrap();
    let planted = object_name(device, u64::MAX);
    target.put_new(&planted, b"TMS1 planted").unwrap();
    for n in 0..2 {
        a.hosts
            .edit(|i| i.put_host(new_host(&format!("p{n}"), "web", "web.internal")))
            .await
            .unwrap();
        a.sync().await;
    }
    b.sync().await;
    assert!(b.host("p1").await.is_some());
    assert!(!target.list().unwrap().contains(&planted));
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn forged_objects_are_tried_a_few_times_once_and_said_once() {
    let (_a, b, root) = shared("flood").await;
    let target = Folder::new(root.join("target"));
    let device = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
    for seq in 1..=20 {
        target
            .put_new(&object_name(device, seq), b"TMS1 forged")
            .unwrap();
    }
    let first = b.sync().await;
    assert_eq!(first.notices.len(), 1, "{:?}", first.notices);
    assert!(
        first.notices[0].starts_with("3 object(s)"),
        "{:?}",
        first.notices
    );
    // Three more each sync, one line each, until each was tried once.
    for _ in 0..6 {
        assert_eq!(b.sync().await.notices.len(), 1);
    }
    assert_eq!(b.sync().await.notices, Vec::<String>::new());
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn a_device_whose_objects_vanished_is_told_once() {
    let (a, b, root) = shared("vanished").await;
    let before = own_objects(&root, &[]);
    rename(&b, "h1", "b-mark").await;
    b.sync().await;
    let b_object = own_objects(&root, &[])
        .into_iter()
        .find(|n| !before.contains(n))
        .unwrap();
    a.sync().await;
    Folder::new(root.join("target")).remove(&b_object).unwrap();
    assert_eq!(a.sync().await.notices.len(), 1);
    assert_eq!(a.sync().await.notices, Vec::<String>::new());
    let _ = std::fs::remove_dir_all(&root);
}

fn ninety_one_days_on() -> u64 {
    now_ms() + 91 * 24 * 60 * 60 * 1000
}

#[tokio::test]
async fn an_object_not_written_for_ninety_days_is_not_read() {
    let (a, _b, root) = shared("stale").await;
    let target = Arc::new(Folder::new(root.join("target")));
    let key = join(target.as_ref(), "correct horse").unwrap();
    let later = Device {
        remote: Remote::with_clock(
            target.clone(),
            key,
            root.join("c").join("sync-state.json"),
            ninety_one_days_on,
        ),
        ..device(
            &root.join("c"),
            &target,
            join(target.as_ref(), "correct horse").unwrap(),
        )
        .await
    };
    let merged = later.sync().await;
    assert!(later.host("h1").await.is_none());
    assert!(
        merged.notices.iter().all(|n| n.contains("90 days")),
        "{:?}",
        merged.notices
    );
    assert_eq!(merged.notices.len(), 2);
    drop(a);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn variables_two_devices_add_past_the_limit_are_cut_alike() {
    let (a, b, root) = shared("env").await;
    for (device, prefix) in [(&a, "A"), (&b, "B")] {
        device
            .hosts
            .edit(|i| {
                let mut host = i.host(&HostId::parse("h1").unwrap()).unwrap().clone();
                host.settings.env = (0..20)
                    .map(|n| {
                        tauminus_domain::EnvVar::parse(&format!("{prefix}{n:02}"), "x").unwrap()
                    })
                    .collect();
                i.put_host(host)
            })
            .await
            .unwrap();
    }
    a.sync().await;
    let on_b = b.sync().await;
    assert_eq!(on_b.notices.len(), 1, "{:?}", on_b.notices);
    a.sync().await;
    let env = |h: Host| h.settings.env.len();
    assert_eq!(env(a.host("h1").await.unwrap()), 32);
    assert_eq!(
        a.host("h1").await.unwrap().settings.env,
        b.host("h1").await.unwrap().settings.env
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// A folder whose reads fail while `down` is set.
struct Flaky {
    folder: Folder,
    down: std::sync::atomic::AtomicBool,
}

impl Target for Flaky {
    fn refresh(&self) -> std::io::Result<()> {
        self.folder.refresh()
    }
    fn list(&self) -> std::io::Result<Vec<String>> {
        self.folder.list()
    }
    fn get(&self, name: &str, limit: u64) -> std::io::Result<Vec<u8>> {
        if name != KEY && self.down.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(std::io::Error::other("connection reset"));
        }
        self.folder.get(name, limit)
    }
    fn put_new(&self, name: &str, bytes: &[u8]) -> std::io::Result<()> {
        self.folder.put_new(name, bytes)
    }
    fn remove(&self, name: &str) -> std::io::Result<()> {
        self.folder.remove(name)
    }
    fn flush(&self) -> std::io::Result<()> {
        self.folder.flush()
    }
}

#[tokio::test]
async fn an_object_the_target_failed_to_send_is_read_on_the_next_sync() {
    let (a, b, root) = shared("flaky").await;
    let flaky = Arc::new(Flaky {
        folder: Folder::new(root.join("target")),
        down: std::sync::atomic::AtomicBool::new(false),
    });
    let a = Device {
        remote: Remote::new(
            Arc::clone(&flaky) as Arc<dyn Target>,
            join(&flaky.folder, "correct horse").unwrap(),
            root.join("a").join("sync-state.json"),
        ),
        ..a
    };
    rename(&b, "h1", "from-b").await;
    b.sync().await;
    flaky.down.store(true, std::sync::atomic::Ordering::SeqCst);
    let merged = a.sync().await;
    assert_eq!(merged.notices.len(), 1, "{:?}", merged.notices);
    flaky.down.store(false, std::sync::atomic::Ordering::SeqCst);
    a.sync().await;
    assert_eq!(label(&a, "h1").await.as_deref(), Some("from-b"));
    let _ = std::fs::remove_dir_all(&root);
}

/// A's device id, from its object on the target.
async fn device_of(a: &Device, root: &Path) -> String {
    static MARKS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let before = own_objects(root, &[]);
    let mark = MARKS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    rename(a, "h1", &format!("mark-{mark}")).await;
    a.sync().await;
    let name = own_objects(root, &[])
        .into_iter()
        .find(|n| !before.contains(n))
        .unwrap();
    parse_object(&name).unwrap().0.to_owned()
}

/// A's object number on the target.
fn seq_of(root: &Path, device: &str) -> u64 {
    own_objects(root, &[])
        .iter()
        .filter_map(|n| parse_object(n))
        .filter(|(d, _)| *d == device)
        .map(|(_, s)| s)
        .max()
        .unwrap()
}

#[tokio::test]
async fn names_the_target_planted_right_after_this_devices_do_not_stop_it() {
    let (a, b, root) = shared("planted-next").await;
    let device = device_of(&a, &root).await;
    let seq = seq_of(&root, &device);
    let target = Folder::new(root.join("target"));
    for n in 1..=4 {
        target
            .put_new(&object_name(&device, seq + n), b"TMS1 planted")
            .unwrap();
    }
    // And a folder where the one after goes: no listing shows it.
    std::fs::create_dir_all(
        root.join("target")
            .join(object_name(&device, seq + 1).replace('/', std::path::MAIN_SEPARATOR_STR)),
    )
    .ok();
    rename(&a, "h1", "through").await;
    a.sync().await;
    b.sync().await;
    assert_eq!(label(&b, "h1").await.as_deref(), Some("through"));
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn a_name_planted_far_ahead_hides_no_later_object() {
    let (a, b, root) = shared("far-ahead").await;
    let device = device_of(&a, &root).await;
    b.sync().await;
    Folder::new(root.join("target"))
        .put_new(&object_name(&device, u64::MAX), b"TMS1 planted")
        .unwrap();
    b.sync().await;
    rename(&a, "h1", "after").await;
    a.sync().await;
    b.sync().await;
    assert_eq!(label(&b, "h1").await.as_deref(), Some("after"));
    let _ = std::fs::remove_dir_all(&root);
}

/// Copies `dir`'s sync state files aside, or back.
fn copy_state(root: &Path, dir: &str, aside: &str, back: bool) {
    for ext in ["json", "doc"] {
        let from = root.join(dir).join(format!("sync-state.{ext}"));
        let to = root.join(format!("{aside}.{ext}"));
        let (from, to) = if back { (to, from) } else { (from, to) };
        std::fs::copy(from, to).unwrap();
    }
}

#[tokio::test]
async fn a_state_restored_from_a_backup_still_gets_its_edits_out() {
    let (a, b, root) = shared("backup").await;
    copy_state(&root, "a", "backup", false);
    for n in 0..3 {
        rename(&a, "h1", &format!("on-{n}")).await;
        a.sync().await;
    }
    b.sync().await;
    copy_state(&root, "a", "backup", true);
    let a = restarted(a, &root, "a");
    a.hosts
        .edit(|i| i.put_host(new_host("h2", "after", "after.internal")))
        .await
        .unwrap();
    a.sync().await;
    b.sync().await;
    assert!(b.host("h2").await.is_some());
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn an_edit_whose_saved_state_lost_its_last_write_still_gets_out() {
    let (a, b, root) = shared("lost-header").await;
    rename(&a, "h1", "mine").await;
    let local = SyncData {
        hosts: a.hosts.snapshot().await,
        snippets: a.snippets.snapshot().await,
        identities: Vec::new(),
        ..SyncData::default()
    };
    let merged = a.remote.merge(local.clone()).await.unwrap();
    assert!(
        a.hosts
            .replace_if(&local.hosts, merged.data.hosts)
            .await
            .unwrap()
    );
    let header = root.join("a").join("sync-state.json");
    let before = std::fs::read(&header).unwrap();
    a.remote.adopt(SyncPart::Hosts).await.unwrap();
    // The header written with the base is lost; the base is not.
    std::fs::write(&header, &before).unwrap();
    let a = restarted(a, &root, "a");
    a.sync().await;
    b.sync().await;
    assert_eq!(label(&b, "h1").await.as_deref(), Some("mine"));
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn a_base_gone_from_beside_its_state_joins_again() {
    let (a, b, root) = shared("lost-doc").await;
    rename(&b, "h1", "b-new").await;
    b.sync().await;
    // A, offline, still shows "db"; its base file is lost.
    std::fs::remove_file(root.join("a").join("sync-state.doc")).unwrap();
    let a = restarted(a, &root, "a");
    let merged = a.sync().await;
    assert!(
        merged.notices.iter().any(|n| n.contains("incomplete")),
        "{:?}",
        merged.notices
    );
    b.sync().await;
    assert_eq!(label(&a, "h1").await.as_deref(), Some("b-new"));
    assert_eq!(label(&b, "h1").await.as_deref(), Some("b-new"));
    let _ = std::fs::remove_dir_all(&root);
}

fn thirty_one_days_on() -> u64 {
    now_ms() + 31 * 24 * 60 * 60 * 1000
}

#[tokio::test]
async fn a_device_with_nothing_new_writes_its_object_again_within_thirty_days() {
    let (a, _b, root) = shared("keepalive").await;
    let device = device_of(&a, &root).await;
    let seq = seq_of(&root, &device);
    a.sync().await;
    assert_eq!(seq_of(&root, &device), seq, "nothing new: nothing written");
    let target = Arc::new(Folder::new(root.join("target")));
    let later = Device {
        remote: Remote::with_clock(
            target.clone(),
            join(target.as_ref(), "correct horse").unwrap(),
            root.join("a").join("sync-state.json"),
            thirty_one_days_on,
        ),
        ..a
    };
    later.sync().await;
    assert_eq!(seq_of(&root, &device), seq + 1, "written again");
    later.sync().await;
    assert_eq!(seq_of(&root, &device), seq + 1, "and not again");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn a_burst_of_edits_elsewhere_costs_one_object_here() {
    let (a, b, root) = shared("burst").await;
    let device = device_of(&a, &root).await;
    b.sync().await;
    let seq = seq_of(&root, &device);
    for n in 0..3 {
        rename(&b, "h1", &format!("burst-{n}")).await;
        b.sync().await;
        a.sync().await;
    }
    assert_eq!(label(&a, "h1").await.as_deref(), Some("burst-2"));
    assert_eq!(seq_of(&root, &device), seq, "nothing of A's own yet");
    let target = Arc::new(Folder::new(root.join("target")));
    let later = Device {
        remote: Remote::with_clock(
            target.clone(),
            join(target.as_ref(), "correct horse").unwrap(),
            root.join("a").join("sync-state.json"),
            sixty_one_minutes_on,
        ),
        ..a
    };
    later.sync().await;
    later.sync().await;
    assert_eq!(seq_of(&root, &device), seq + 1);
    let _ = std::fs::remove_dir_all(&root);
}

/// A file past [`MAX_OBJECT`] at `name`, sparse, so it costs no disk.
fn plant_oversized(root: &Path, name: &str) {
    let path = root.join("target").join(name);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::File::create(&path)
        .unwrap()
        .set_len(MAX_OBJECT + 1)
        .unwrap();
}

#[tokio::test]
async fn an_oversized_file_planted_in_either_folder_stops_nothing() {
    let (a, b, root) = shared("oversized").await;
    let a_device = device_of(&a, &root).await;
    b.sync().await;
    let b_device = device_of(&b, &root).await;
    a.sync().await;
    let a_seq = seq_of(&root, &a_device);
    plant_oversized(&root, &object_name(&a_device, a_seq + 1));
    plant_oversized(&root, &object_name(&b_device, u64::MAX));
    rename(&a, "h1", "from-a").await;
    a.sync().await;
    rename(&b, "h1", "from-b").await;
    b.sync().await;
    a.sync().await;
    assert_eq!(label(&a, "h1").await.as_deref(), Some("from-b"));
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn a_number_found_failed_is_not_the_one_its_owner_writes_next() {
    let (a, b, root) = shared("reused").await;
    let b_device = device_of(&b, &root).await;
    a.sync().await;
    let b_seq = seq_of(&root, &b_device);
    Folder::new(root.join("target"))
        .put_new(&object_name(&b_device, b_seq + 1), b"TMS1 forged")
        .unwrap();
    a.sync().await;
    rename(&b, "h1", "after-forged").await;
    b.sync().await;
    a.sync().await;
    assert_eq!(label(&a, "h1").await.as_deref(), Some("after-forged"));
    let _ = std::fs::remove_dir_all(&root);
}

fn sixty_one_minutes_on() -> u64 {
    now_ms() + 61 * 60 * 1000
}

#[tokio::test]
async fn an_object_read_half_copied_is_read_whole_later() {
    let (a, b, root) = shared("half").await;
    let b_device = device_of(&b, &root).await;
    let name = object_name(&b_device, seq_of(&root, &b_device));
    let path = root.join("target").join(&name);
    let whole = std::fs::read(&path).unwrap();
    // A reads it while a sync tool is still copying it.
    std::fs::write(&path, &whole[..whole.len() / 2]).unwrap();
    a.sync().await;
    assert_ne!(label(&a, "h1").await, label(&b, "h1").await);
    std::fs::write(&path, &whole).unwrap();
    let target = Arc::new(Folder::new(root.join("target")));
    let later = Device {
        remote: Remote::with_clock(
            target.clone(),
            join(target.as_ref(), "correct horse").unwrap(),
            root.join("a").join("sync-state.json"),
            sixty_one_minutes_on,
        ),
        ..a
    };
    later.sync().await;
    assert_eq!(label(&later, "h1").await, label(&b, "h1").await);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn folders_planted_at_this_devices_next_names_are_removed() {
    let (a, b, root) = shared("planted-dirs").await;
    let device = device_of(&a, &root).await;
    let seq = seq_of(&root, &device);
    for n in 1..=5 {
        std::fs::create_dir_all(root.join("target").join(object_name(&device, seq + n))).unwrap();
    }
    rename(&a, "h1", "past-folders").await;
    a.sync().await;
    b.sync().await;
    assert_eq!(label(&b, "h1").await.as_deref(), Some("past-folders"));
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn devices_a_target_invents_crowd_out_none_read_before() {
    let (a, b, root) = shared("crowd").await;
    device_of(&a, &root).await;
    b.sync().await;
    let target = Folder::new(root.join("target"));
    for d in 1..=6 {
        let device = format!("{d:032x}");
        for seq in 1..=3 {
            target
                .put_new(&object_name(&device, seq), b"TMS1 forged")
                .unwrap();
        }
    }
    rename(&a, "h1", "not-crowded").await;
    a.sync().await;
    b.sync().await;
    assert_eq!(label(&b, "h1").await.as_deref(), Some("not-crowded"));
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[tokio::test]
async fn links_planted_in_either_folder_stop_nothing() {
    let (a, b, root) = shared("links-planted").await;
    let a_device = device_of(&a, &root).await;
    b.sync().await;
    let b_device = device_of(&b, &root).await;
    a.sync().await;
    let a_seq = seq_of(&root, &a_device);
    let at = |name: String| root.join("target").join(name);
    std::os::unix::fs::symlink("/etc/hostname", at(object_name(&a_device, a_seq + 1))).unwrap();
    std::os::unix::fs::symlink("/nonexistent", at(object_name(&b_device, u64::MAX))).unwrap();
    rename(&a, "h1", "from-a").await;
    a.sync().await;
    rename(&b, "h1", "from-b").await;
    b.sync().await;
    a.sync().await;
    assert_eq!(label(&a, "h1").await.as_deref(), Some("from-b"));
    let _ = std::fs::remove_dir_all(&root);
}

fn a_year_on() -> u64 {
    now_ms() + 365 * 24 * 60 * 60 * 1000
}

#[tokio::test]
async fn a_failure_noted_while_the_clock_ran_fast_is_tried_again() {
    let (a, b, root) = shared("fast-failure").await;
    let b_device = device_of(&b, &root).await;
    let name = object_name(&b_device, seq_of(&root, &b_device));
    let path = root.join("target").join(&name);
    let whole = std::fs::read(&path).unwrap();
    std::fs::write(&path, &whole[..whole.len() / 2]).unwrap();
    let target = Arc::new(Folder::new(root.join("target")));
    let fast = Device {
        remote: Remote::with_clock(
            target.clone(),
            join(target.as_ref(), "correct horse").unwrap(),
            root.join("a").join("sync-state.json"),
            a_year_on,
        ),
        ..a
    };
    fast.sync().await;
    std::fs::write(&path, &whole).unwrap();
    // The clock set right: the failure is in its future, so long ago.
    let a = restarted(fast, &root, "a");
    a.sync().await;
    assert_eq!(label(&a, "h1").await, label(&b, "h1").await);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn names_planted_above_a_restored_devices_own_never_number_it_back() {
    let (a, b, root) = shared("restore-flood").await;
    copy_state(&root, "a", "backup", false);
    let device = device_of(&a, &root).await;
    for n in 0..3 {
        rename(&a, "h1", &format!("mid-{n}")).await;
        a.sync().await;
    }
    b.sync().await;
    let real = seq_of(&root, &device);
    let target = Folder::new(root.join("target"));
    for n in 1..=20 {
        target
            .put_new(&object_name(&device, real + n), b"TMS1 planted")
            .unwrap();
    }
    copy_state(&root, "a", "backup", true);
    let a = restarted(a, &root, "a");
    rename(&a, "h1", "after-restore").await;
    a.sync().await;
    assert!(seq_of(&root, &device) > real);
    b.sync().await;
    assert_eq!(label(&b, "h1").await.as_deref(), Some("after-restore"));
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[tokio::test]
async fn a_planted_folder_that_will_not_go_stops_no_sync() {
    use std::os::unix::fs::PermissionsExt as _;
    let (a, b, root) = shared("stuck-folder").await;
    let device = device_of(&a, &root).await;
    let seq = seq_of(&root, &device);
    let inner = root
        .join("target")
        .join(object_name(&device, seq + 50))
        .join("inner");
    std::fs::create_dir_all(&inner).unwrap();
    std::fs::write(inner.join("f"), b"x").unwrap();
    std::fs::set_permissions(&inner, std::fs::Permissions::from_mode(0o500)).unwrap();
    rename(&a, "h1", "past-stuck").await;
    a.sync().await;
    // Once more, to number past the folder that stays.
    a.sync().await;
    let written = own_objects(&root, &[]);
    // Nothing new: nothing written, though the folder stays.
    a.sync().await;
    a.sync().await;
    assert_eq!(own_objects(&root, &[]), written);
    b.sync().await;
    assert_eq!(label(&b, "h1").await.as_deref(), Some("past-stuck"));
    std::fs::set_permissions(&inner, std::fs::Permissions::from_mode(0o700)).unwrap();
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[tokio::test]
async fn folders_that_will_not_go_never_fill_what_is_remembered_of_them() {
    use std::os::unix::fs::PermissionsExt as _;
    let (a, _b, root) = shared("stuck-many").await;
    let device = device_of(&a, &root).await;
    let seq = seq_of(&root, &device);
    let plant = |at: u64| {
        let inner = root
            .join("target")
            .join(object_name(&device, at))
            .join("inner");
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::write(inner.join("f"), b"x").unwrap();
        std::fs::set_permissions(&inner, std::fs::Permissions::from_mode(0o500)).unwrap();
        inner
    };
    let mut planted: Vec<_> = (0..16).map(|n| plant(seq + 1000 + n)).collect();
    rename(&a, "h1", "first").await;
    a.sync().await;
    a.sync().await;
    planted.push(plant(seq + 2000));
    a.sync().await;
    a.sync().await;
    let written = own_objects(&root, &[]);
    a.sync().await;
    a.sync().await;
    assert_eq!(
        own_objects(&root, &[]),
        written,
        "nothing new: nothing written"
    );
    for inner in planted {
        std::fs::set_permissions(&inner, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn a_proxy_command_from_another_device_waits_for_the_user_here() {
    let (a, b, root) = pair("trust").await;
    a.hosts
        .edit(|i| i.put_host(new_host("h1", "db", "db.internal")))
        .await
        .unwrap();
    a.sync().await;
    b.sync().await;
    let id = HostId::parse("h1").unwrap();
    let Err(TrustError::NeedsReview(review)) = b
        .trust
        .check(
            &b.hosts,
            Some(&b.snippets),
            async |_| tauminus_app::trust::Prints::new(),
            &id,
        )
        .await
    else {
        panic!("a host from A is used on B unseen");
    };
    assert!(review.new);
    b.trust
        .accept(
            &b.hosts,
            Some(&b.snippets),
            &tauminus_app::trust::Prints::new(),
            &[(
                tauminus_app::trust::Subject::Host(id.clone()),
                review.fingerprint,
            )],
        )
        .await
        .unwrap();
    b.trust
        .check(
            &b.hosts,
            Some(&b.snippets),
            async |_| tauminus_app::trust::Prints::new(),
            &id,
        )
        .await
        .unwrap();
    // A's own edits are its own.
    a.trust
        .check(
            &a.hosts,
            Some(&a.snippets),
            async |_| tauminus_app::trust::Prints::new(),
            &id,
        )
        .await
        .unwrap();

    a.hosts
        .edit(|i| {
            let mut host = i.host(&id).unwrap().clone();
            host.settings.route = Some(tauminus_domain::Route::ProxyCommand("nc %h %p".into()));
            i.put_host(host)
        })
        .await
        .unwrap();
    a.sync().await;
    b.sync().await;
    // Read back from disk, as after a restart.
    let reopened = Trust::open(Arc::new(JsonTrustStore::new(
        root.join("b").join("sync-review.json"),
    )))
    .await
    .unwrap();
    let Err(TrustError::NeedsReview(review)) = reopened
        .check(
            &b.hosts,
            Some(&b.snippets),
            async |_| tauminus_app::trust::Prints::new(),
            &id,
        )
        .await
    else {
        panic!("a synced ProxyCommand is used unseen");
    };
    assert!(!review.new);
    assert!(review.lines.iter().any(|l| l.value.contains("nc %h %p")));
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn a_first_sync_with_nothing_in_it_leaves_a_whole_state() {
    let (a, _b, root) = pair("empty-first").await;
    let first = a.sync().await;
    assert!(first.notices.is_empty(), "{:?}", first.notices);
    a.hosts
        .edit(|i| i.put_host(new_host("h1", "db", "db.internal")))
        .await
        .unwrap();
    let second = a.sync().await;
    assert!(second.notices.is_empty(), "{:?}", second.notices);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn this_device_s_sync_state_holds_only_ciphertext() {
    let (a, b, root) = pair("local-cipher").await;
    let canary = "canary-5e1d.internal";
    a.hosts
        .edit(|i| i.put_host(new_host("h1", "canary-label-77b", canary)))
        .await
        .unwrap();
    a.sync().await;
    b.sync().await;
    for device in ["a", "b"] {
        let dir = root.join(device);
        let mut files = 0;
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if !name.starts_with("sync-state") {
                continue;
            }
            files += 1;
            let bytes = std::fs::read(&path).unwrap();
            for needle in [canary.as_bytes(), b"canary-label-77b", b"h1\""] {
                assert!(
                    !bytes.windows(needle.len()).any(|w| w == needle),
                    "{name} holds plaintext"
                );
            }
        }
        assert!(files >= 2, "{device}: state and doc");
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn a_host_s_origin_reaches_the_other_device() {
    let (a, b, root) = pair("origin").await;
    let mut host = new_host("h1", "web", "203.0.113.7");
    host.origin = Some(tauminus_domain::Origin::parse("do:123456").unwrap());
    a.hosts.edit(|i| i.put_host(host)).await.unwrap();
    a.sync().await;
    b.sync().await;
    assert_eq!(
        b.host("h1").await.unwrap().origin.map(|o| o.to_string()),
        Some("do:123456".to_owned())
    );
    let _ = std::fs::remove_dir_all(&root);
}

fn rule(project: Option<&str>) -> tauminus_domain::ForwardRule {
    use tauminus_domain::{Bind, BindAddress, Destination, Forward, ForwardId, ForwardRule};
    ForwardRule {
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
        project: project.map(|p| tauminus_domain::ProjectId::parse(p).unwrap()),
    }
}

/// The hosts version in the newest object of the device that wrote the
/// object named first on the target.
fn newest_hosts_version(target: &Folder, key: &SyncKey, device: &str) -> u64 {
    objects(target, key)
        .into_iter()
        .filter(|(_, p)| p["device"] == device)
        .max_by_key(|(_, p)| p["seq"].as_u64())
        .map(|(_, p)| p["hostsVersion"].as_u64().unwrap())
        .expect("an object of that device")
}

fn host_order(inventory: &tauminus_domain::Inventory) -> Vec<&str> {
    inventory.host_order().iter().map(HostId::as_str).collect()
}

#[tokio::test]
async fn host_order_syncs_then_clears_and_can_be_used_again() {
    let (a, b, root) = pair("wire-host-order").await;
    let target = Folder::new(root.join("target"));
    let key = join(&target, "correct horse").unwrap();
    a.hosts
        .edit(|i| i.put_host(new_host("a", "Alpha", "a.test")))
        .await
        .unwrap();
    a.sync().await;
    let owner = objects(&target, &key)[0].1["device"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(newest_hosts_version(&target, &key, &owner), 12);
    a.hosts
        .edit(|i| i.put_host_first(new_host("b", "Beta", "b.test")))
        .await
        .unwrap();
    a.sync().await;
    assert_eq!(newest_hosts_version(&target, &key, &owner), 16);
    assert_eq!(host_order(&b.sync().await.data.hosts), ["b"]);

    a.hosts
        .edit(|i| i.remove_host(&HostId::parse("b").unwrap()).map(drop))
        .await
        .unwrap();
    a.sync().await;
    assert_eq!(newest_hosts_version(&target, &key, &owner), 16);
    assert_eq!(host_order(&b.sync().await.data.hosts), Vec::<&str>::new());

    a.hosts
        .edit(|i| i.put_host_first(new_host("c", "Charlie", "c.test")))
        .await
        .unwrap();
    a.sync().await;
    assert_eq!(host_order(&b.sync().await.data.hosts), ["c"]);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn concurrent_host_reorders_converge_and_show_compact_clashes() {
    use tauminus_domain::HostMoveTarget;

    let (a, b, root) = pair("order-clash").await;
    a.hosts
        .edit(|i| {
            for id in ["a", "b", "c"] {
                i.put_host(new_host(id, id, "host.test"))?;
            }
            Ok(())
        })
        .await
        .unwrap();
    a.sync().await;
    b.sync().await;
    for (device, id) in [(&a, "b"), (&b, "c")] {
        device
            .hosts
            .edit(|i| {
                assert!(i.move_host(&HostId::parse(id).unwrap(), &HostMoveTarget::AfterLocal));
                Ok(())
            })
            .await
            .unwrap();
    }
    a.sync().await;
    let merged = b.sync().await;
    let a_after = a.sync().await;
    let kept = host_order(&merged.data.hosts);
    assert!(kept == ["b", "a", "c"] || kept == ["c", "a", "b"]);
    assert_eq!(host_order(&a_after.data.hosts), kept);
    let clash = &merged.clashes[0];
    assert_eq!(clash.record, "Host order");
    assert_eq!(clash.kept, "3 hosts");
    assert_eq!(clash.lost, "3 hosts");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn host_order_adopted_before_other_parts_keeps_the_remote_stamp_after_restart() {
    let (a, b, root) = pair("order-adopt").await;
    a.hosts
        .edit(|i| i.put_host(new_host("a", "Alpha", "a.test")))
        .await
        .unwrap();
    a.sync().await;
    b.sync().await;
    a.hosts
        .edit(|i| i.put_host_first(new_host("b", "Beta", "b.test")))
        .await
        .unwrap();
    a.sync().await;

    let local = SyncData {
        hosts: b.hosts.snapshot().await,
        snippets: b.snippets.snapshot().await,
        identities: vec![],
        ..SyncData::default()
    };
    let merged = b.remote.merge(local.clone()).await.unwrap();
    assert!(
        b.hosts
            .replace_if(&local.hosts, merged.data.hosts)
            .await
            .unwrap()
    );
    b.remote.adopt(SyncPart::Hosts).await.unwrap();
    let a_base = a
        .remote
        .inner
        .load_doc(&a.remote.inner.doc_path(), "doc")
        .unwrap()
        .unwrap();
    let b_base = b
        .remote
        .inner
        .load_doc(&b.remote.inner.doc_path(), "doc")
        .unwrap()
        .unwrap();
    let record = a_base.records.get("order:hosts").unwrap();
    assert_eq!(b_base.records.get("order:hosts"), Some(record));

    let b = restarted(b, &root, "b");
    assert_eq!(host_order(&b.sync().await.data.hosts), ["b"]);
    let b_base = b
        .remote
        .inner
        .load_doc(&b.remote.inner.doc_path(), "doc")
        .unwrap()
        .unwrap();
    assert_eq!(b_base.records.get("order:hosts"), Some(record));
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn a_staged_host_order_not_yet_saved_is_not_treated_as_a_local_clear() {
    let (a, b, root) = pair("order-staged").await;
    a.hosts
        .edit(|i| i.put_host(new_host("a", "Alpha", "a.test")))
        .await
        .unwrap();
    a.sync().await;
    b.sync().await;
    a.hosts
        .edit(|i| i.put_host_first(new_host("b", "Beta", "b.test")))
        .await
        .unwrap();
    a.sync().await;
    let local = SyncData {
        hosts: b.hosts.snapshot().await,
        snippets: b.snippets.snapshot().await,
        identities: vec![],
        ..SyncData::default()
    };
    assert_eq!(
        host_order(&b.remote.merge(local).await.unwrap().data.hosts),
        ["b"]
    );
    let b = restarted(b, &root, "b");
    assert_eq!(host_order(&b.sync().await.data.hosts), ["b"]);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn the_hosts_wire_rises_with_the_first_rule_that_has_a_project_and_falls_back() {
    let (a, b, root) = pair("wire-project").await;
    let target = Folder::new(root.join("target"));
    let key = join(&target, "correct horse").unwrap();
    let put = |project: Option<&'static str>| {
        a.hosts.edit(move |i| {
            let mut host = new_host("h1", "db", "db.internal");
            host.forwards = vec![rule(project)];
            i.put_host(host)
        })
    };
    // No project anywhere: older devices keep syncing.
    put(None).await.unwrap();
    a.sync().await;
    let device = objects(&target, &key)[0].1["device"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(newest_hosts_version(&target, &key, &device), 12);
    // The first rule with a project raises the wire to the version that
    // holds it.
    put(Some("web-app")).await.unwrap();
    a.sync().await;
    assert_eq!(newest_hosts_version(&target, &key, &device), 14);
    // This build reads it back, project and all.
    b.sync().await;
    let on_b = b.host("h1").await.unwrap();
    assert_eq!(
        on_b.forwards[0].project.as_ref().map(ToString::to_string),
        Some("web-app".to_owned())
    );
    // Without a project the next object is back at 12.
    put(None).await.unwrap();
    a.sync().await;
    assert_eq!(newest_hosts_version(&target, &key, &device), 12);
    // Deleting the rule that has a project lowers the wire the same way.
    put(Some("web-app")).await.unwrap();
    a.sync().await;
    assert_eq!(newest_hosts_version(&target, &key, &device), 14);
    a.hosts
        .edit(|i| {
            let mut host = new_host("h1", "db", "db.internal");
            host.forwards = vec![];
            i.put_host(host)
        })
        .await
        .unwrap();
    a.sync().await;
    assert_eq!(newest_hosts_version(&target, &key, &device), 12);
    // So does deleting the host.
    put(Some("web-app")).await.unwrap();
    a.sync().await;
    assert_eq!(newest_hosts_version(&target, &key, &device), 14);
    a.hosts
        .edit(|i| i.remove_host(&HostId::parse("h1").unwrap()).map(drop))
        .await
        .unwrap();
    a.sync().await;
    assert_eq!(newest_hosts_version(&target, &key, &device), 12);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn host_metadata_merges_independent_edits_and_propagates_clears() {
    let (a, b, root) = pair("host-metadata").await;
    a.hosts
        .edit(|i| i.put_host(new_host("h1", "Build", "build.test")))
        .await
        .unwrap();
    a.sync().await;
    b.sync().await;
    let id = HostId::parse("h1").unwrap();
    a.hosts
        .edit(|i| {
            let mut h = i.host(&id).unwrap().clone();
            h.notes = "first\nsecond".into();
            i.put_host(h)
        })
        .await
        .unwrap();
    b.hosts.edit(|i| i.set_favourite(&id, true)).await.unwrap();
    a.sync().await;
    b.sync().await;
    a.sync().await;
    for peer in [&a, &b] {
        let h = peer.host("h1").await.unwrap();
        assert_eq!(h.notes, "first\nsecond");
        assert!(h.favourite);
    }
    a.hosts
        .edit(|i| {
            let mut h = i.host(&id).unwrap().clone();
            h.notes.clear();
            h.favourite = false;
            i.put_host(h)
        })
        .await
        .unwrap();
    a.sync().await;
    b.sync().await;
    let h = b.host("h1").await.unwrap();
    assert_eq!(h.notes, "");
    assert!(!h.favourite);
    let base = b
        .remote
        .inner
        .load_doc(&b.remote.inner.doc_path(), "doc")
        .unwrap()
        .unwrap();
    assert_eq!(
        hosts_wire_version(&base),
        interchange::HOSTS_WIRE_VERSION_METADATA
    );
    let _ = std::fs::remove_dir_all(&root);
}
