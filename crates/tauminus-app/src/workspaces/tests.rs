// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::HashMap;
use std::sync::Mutex as StdMutex;

use tauminus_domain::{Host, HostName, Inventory, Label};

use crate::ports::{BoxFuture, HostStore, StoreError};
use crate::state::MemoryStateStore;

use super::*;

/// Keeps each encoded tree in a table and hands out its key.
#[derive(Default)]
struct TableCodec(StdMutex<HashMap<String, PaneTree>>);

impl PaneTreeCodec for TableCodec {
    fn encode(&self, tree: &PaneTree) -> String {
        let mut table = self.0.lock().unwrap();
        let key = format!("tree-{}", table.len());
        table.insert(key.clone(), tree.clone());
        key
    }

    fn decode(&self, text: &str) -> Result<PaneTree, String> {
        self.0
            .lock()
            .unwrap()
            .get(text)
            .cloned()
            .ok_or_else(|| format!("no tree called {text}"))
    }
}

#[derive(Default)]
struct MemoryHosts(StdMutex<Option<Inventory>>);

impl HostStore for MemoryHosts {
    fn load(&self) -> BoxFuture<'_, Result<(Inventory, crate::ports::StoreVersion), StoreError>> {
        let inventory = self.0.lock().unwrap().clone().unwrap_or_default();
        Box::pin(async move { Ok((inventory, crate::ports::StoreVersion(None))) })
    }

    fn save<'a>(
        &'a self,
        inventory: &'a Inventory,
        _read: crate::ports::StoreVersion,
    ) -> BoxFuture<'a, Result<crate::ports::StoreVersion, StoreError>> {
        Box::pin(async move {
            *self.0.lock().unwrap() = Some(inventory.clone());
            Ok(crate::ports::StoreVersion(None))
        })
    }

    fn new_id(&self) -> String {
        "x".to_owned()
    }
}

struct Rig {
    state: Arc<MemoryStateStore>,
    workspaces: Workspaces,
}

async fn rig() -> Rig {
    let state = Arc::new(MemoryStateStore::new());
    let hosts = Arc::new(
        HostBook::open(Arc::new(MemoryHosts::default()))
            .await
            .unwrap(),
    );
    let web = Host::new(
        HostId::parse("web").unwrap(),
        Label::parse("web").unwrap(),
        HostName::parse("web.example.com").unwrap(),
    );
    hosts.edit(|i| i.put_host(web)).await.unwrap();
    let workspaces = Workspaces::new(
        Arc::clone(&state) as Arc<dyn StateStore>,
        Arc::new(TableCodec::default()),
        Some(hosts),
    );
    Rig { state, workspaces }
}

fn local() -> PaneTree {
    PaneTree::Pane(PaneLaunch::Local { folder: None })
}

fn host(id: &str) -> PaneTree {
    PaneTree::Pane(PaneLaunch::Host {
        folder: None,
        host: id.into(),
        transport: Transport::Ssh,
    })
}

fn tab(id: &str, project: &str, tree: PaneTree) -> SavedTab {
    SavedTab {
        id: id.into(),
        title: format!("Tab {id}"),
        host: HostRef::Local,
        project: ProjectId::parse(project).unwrap(),
        kind: TabKind::Terminal,
        folder: None,
        tree,
    }
}

/// A tab of a project on the saved host `web`.
fn on_web(id: &str, project: &str, kind: TabKind) -> SavedTab {
    SavedTab {
        host: HostRef::Saved(HostId::parse("web").unwrap()),
        kind,
        ..tab(id, project, host("web"))
    }
}

fn select(project: &str, tab: &str) -> ProjectSelection {
    ProjectSelection {
        project: project.into(),
        tab: tab.into(),
    }
}

fn split(children: Vec<PaneTree>) -> PaneTree {
    PaneTree::Split {
        direction: Direction::Row,
        sizes: vec![1.0; children.len()],
        children,
    }
}

#[tokio::test]
async fn a_saved_workspace_loads_back_as_it_was() {
    let rig = rig().await;
    assert_eq!(
        rig.workspaces.load().await.unwrap(),
        LoadedWorkspace::default()
    );
    let doc = WorkspaceDoc {
        tabs: vec![
            tab("t1", "home", split(vec![local(), host("web")])),
            tab("t2", "alpha", local()),
            on_web("t3", "api", TabKind::Agent),
        ],
        active_tab: Some("t1".into()),
        selections: vec![select("alpha", "t2")],
    };
    rig.workspaces.save(doc.clone()).unwrap();
    rig.workspaces.flush().await.unwrap();
    let loaded = rig.workspaces.load().await.unwrap();
    assert_eq!(loaded.doc, doc);
    assert_eq!(loaded.missing_hosts.len(), 0);
    assert_eq!(loaded.unreadable_tabs.len(), 0);
}

#[tokio::test]
async fn switching_projects_keeps_each_projects_tabs_and_selection() {
    let rig = rig().await;
    let tabs = vec![
        tab("a1", "alpha", local()),
        tab("a2", "alpha", host("web")),
        tab("b1", "beta", local()),
        tab("b2", "beta", local()),
        tab("h1", "home", local()),
    ];
    // In alpha, a2 is selected; the view switches to beta and selects b2.
    let in_alpha = WorkspaceDoc {
        tabs: tabs.clone(),
        active_tab: Some("a2".into()),
        selections: vec![select("alpha", "a2")],
    };
    rig.workspaces.save(in_alpha).unwrap();
    let in_beta = WorkspaceDoc {
        tabs: tabs.clone(),
        active_tab: Some("b2".into()),
        selections: vec![select("alpha", "a2"), select("beta", "b2")],
    };
    rig.workspaces.save(in_beta.clone()).unwrap();
    let loaded = rig.workspaces.load().await.unwrap().doc;
    assert_eq!(loaded, in_beta);
    let of = |project: &str| -> Vec<&str> {
        loaded
            .tabs
            .iter()
            .filter(|t| t.project.as_str() == project)
            .map(|t| t.id.as_str())
            .collect()
    };
    assert_eq!(of("alpha"), ["a1", "a2"]);
    assert_eq!(of("beta"), ["b1", "b2"]);
    assert_eq!(
        loaded.selections,
        [select("alpha", "a2"), select("beta", "b2")]
    );

    // A selection that names another project's tab is refused, and the
    // stored workspace stays.
    let wrong = WorkspaceDoc {
        selections: vec![select("alpha", "b1")],
        ..in_beta.clone()
    };
    assert!(rig.workspaces.save(wrong).is_err());
    rig.workspaces.flush().await.unwrap();
    assert_eq!(rig.workspaces.load().await.unwrap().doc, in_beta);
}

#[tokio::test]
async fn a_stored_tab_without_a_host_project_or_kind_fails_to_load_with_an_error_entry() {
    let rig = rig().await;
    let doc = WorkspaceDoc {
        tabs: vec![tab("good", "alpha", local())],
        active_tab: Some("good".into()),
        selections: vec![select("alpha", "good")],
    };
    rig.workspaces.save(doc.clone()).unwrap();
    rig.workspaces.flush().await.unwrap();
    let good = rig.state.tabs(CURRENT_WORKSPACE.into()).await.unwrap()[0].clone();
    let tree = rig.state.pane_tree("good".into()).await.unwrap().unwrap();
    let broken = [
        ("no-project", None, Some("terminal"), None),
        ("no-kind", Some("alpha"), None, None),
        ("odd-kind", Some("alpha"), Some("settings"), None),
        ("bad-project", Some("a b"), Some("terminal"), None),
        (
            "bad-host",
            Some("alpha"),
            Some("terminal"),
            Some("not a host"),
        ),
        ("home-remote", Some("home"), Some("terminal"), Some("web")),
    ];
    let mut tabs = vec![good.clone()];
    let mut trees = vec![("good".to_owned(), tree.clone())];
    for (position, (id, project, kind, host)) in broken.iter().enumerate() {
        tabs.push(TabRecord {
            id: (*id).into(),
            position: u32::try_from(position + 1).unwrap(),
            host_id: host.map(Into::into),
            project_id: project.map(Into::into),
            kind: kind.map(Into::into),
            ..good.clone()
        });
        trees.push(((*id).into(), tree.clone()));
    }
    rig.state
        .save_workspace(WorkspaceSet {
            workspace: WorkspaceRecord {
                id: CURRENT_WORKSPACE.into(),
                name: "Current".into(),
                position: 0,
                active_tab: Some("good".into()),
            },
            tabs,
            pane_trees: trees,
            selections: vec![ProjectSelectionRecord {
                project_id: "alpha".into(),
                tab_id: "no-kind".into(),
            }],
        })
        .await
        .unwrap();

    let loaded = rig.workspaces.load().await.unwrap();
    assert_eq!(loaded.doc.tabs, doc.tabs, "the good tab loads");
    assert!(
        loaded.doc.selections.is_empty(),
        "a failed tab's selection goes with it"
    );
    let failed: Vec<(&str, &str)> = loaded
        .failed_tabs
        .iter()
        .map(|f| (f.id.as_str(), f.why.as_str()))
        .collect();
    assert_eq!(failed.len(), broken.len());
    assert_eq!(failed[0], ("no-project", "it has no project"));
    assert_eq!(failed[1], ("no-kind", "it has no kind"));
    assert_eq!(
        failed[2],
        ("odd-kind", "its kind \"settings\" is not known")
    );
    assert_eq!(failed[3].0, "bad-project");
    assert_eq!(failed[4].0, "bad-host");
    assert_eq!(failed[5].0, "home-remote");
    assert!(failed.iter().all(|(_, why)| !why.is_empty()));
    assert!(
        loaded.failed_tabs.iter().all(|f| f.kept),
        "the store takes every row back"
    );
}

#[tokio::test]
async fn a_save_after_a_load_keeps_the_tabs_that_did_not_load() {
    let rig = rig().await;
    rig.workspaces
        .save(WorkspaceDoc {
            tabs: vec![tab("t1", "alpha", local()), tab("t2", "alpha", local())],
            ..WorkspaceDoc::default()
        })
        .unwrap();
    rig.workspaces.flush().await.unwrap();
    let mut stored = rig.state.tabs(CURRENT_WORKSPACE.into()).await.unwrap();
    stored[1].kind = None;
    let broken = stored[1].clone();
    let trees = vec![
        (
            "t1".to_owned(),
            rig.state.pane_tree("t1".into()).await.unwrap().unwrap(),
        ),
        (
            "t2".to_owned(),
            rig.state.pane_tree("t2".into()).await.unwrap().unwrap(),
        ),
    ];
    rig.state
        .save_workspace(WorkspaceSet {
            workspace: WorkspaceRecord {
                id: CURRENT_WORKSPACE.into(),
                name: "Current".into(),
                position: 0,
                active_tab: None,
            },
            tabs: stored,
            pane_trees: trees.clone(),
            selections: Vec::new(),
        })
        .await
        .unwrap();

    // The second launch: t2 does not load, and the view's new tab takes
    // the id t2 had.
    let loaded = rig.workspaces.load().await.unwrap();
    assert_eq!(loaded.failed_tabs.len(), 1);
    let doc = WorkspaceDoc {
        tabs: vec![
            loaded.doc.tabs[0].clone(),
            tab("t2", "beta", local()),
            tab("t3", "beta", local()),
        ],
        ..WorkspaceDoc::default()
    };
    rig.workspaces.save(doc.clone()).unwrap();
    rig.workspaces.flush().await.unwrap();

    let rows = rig.state.tabs(CURRENT_WORKSPACE.into()).await.unwrap();
    let ids: Vec<&str> = rows.iter().map(|t| t.id.as_str()).collect();
    assert_eq!(ids, ["t1", "t2", "t3", "kept-1"], "new tabs save");
    assert_eq!(
        rows[3],
        TabRecord {
            id: "kept-1".into(),
            position: 3,
            ..broken
        },
        "the tab that did not load keeps its row"
    );
    assert_eq!(
        rig.state.pane_tree("kept-1".into()).await.unwrap(),
        Some(trees[1].1.clone()),
        "and its pane tree"
    );

    // A third launch reports it again and loads what was saved.
    let again = rig.workspaces.load().await.unwrap();
    assert_eq!(again.doc.tabs, doc.tabs);
    assert_eq!(again.failed_tabs.len(), 1);
    assert_eq!(again.failed_tabs[0].id, "kept-1");
}

/// Stores the current workspace as `good` (loads) beside `extra` rows,
/// unchecked, each with the good tab's tree; then loads it.
async fn load_with(rig: &Rig, extra: Vec<TabRecord>) -> LoadedWorkspace {
    rig.workspaces
        .save(WorkspaceDoc {
            tabs: vec![tab("good", "alpha", local())],
            ..WorkspaceDoc::default()
        })
        .unwrap();
    rig.workspaces.flush().await.unwrap();
    let tree = rig.state.pane_tree("good".into()).await.unwrap().unwrap();
    for (position, row) in extra.into_iter().enumerate() {
        let id = row.id.clone();
        rig.state.put_tab_unchecked(TabRecord {
            position: u32::try_from(position + 1).unwrap(),
            ..row
        });
        rig.state.put_pane_tree(id, tree.clone()).await.unwrap();
    }
    rig.workspaces.load().await.unwrap()
}

/// A row of the current workspace without a kind: it does not load.
fn no_kind(id: &str) -> TabRecord {
    TabRecord {
        id: id.into(),
        workspace_id: CURRENT_WORKSPACE.into(),
        position: 0,
        host_id: None,
        project_id: Some("alpha".into()),
        kind: None,
        folder: None,
        title: format!("Tab {id}"),
        session_id: None,
    }
}

#[tokio::test]
async fn a_legacy_import_after_a_load_that_kept_a_tab_leaves_it_in_the_current_workspace() {
    for count in [1, 3] {
        let rig = rig().await;
        let loaded = load_with(&rig, vec![no_kind("broken")]).await;
        assert_eq!(loaded.failed_tabs.len(), 1);
        let mut payload = three_workspaces();
        payload.workspaces.truncate(count);
        let report = rig
            .workspaces
            .import_legacy("raw-1", Ok(payload))
            .await
            .unwrap();
        assert!(report.delete_key, "{count}: {report:?}");
        assert_eq!(report.imported.len(), count);
        let imported: Vec<WorkspaceRecord> = rig
            .state
            .workspaces()
            .await
            .unwrap()
            .into_iter()
            .filter(|w| w.id != CURRENT_WORKSPACE)
            .collect();
        assert_eq!(imported.len(), count);
        for (workspace, legacy) in imported.iter().zip(&three_workspaces().workspaces) {
            let tabs = rig.state.tabs(workspace.id.clone()).await.unwrap();
            assert_eq!(tabs.len(), legacy.tabs.len(), "{}", workspace.name);
            assert!(
                tabs.iter().all(|t| t.kind.as_deref() == Some("terminal")),
                "no kept row inside {}",
                workspace.name
            );
        }
        // The current workspace still keeps it.
        rig.workspaces
            .save(WorkspaceDoc {
                tabs: vec![tab("good", "alpha", local())],
                ..WorkspaceDoc::default()
            })
            .unwrap();
        rig.workspaces.flush().await.unwrap();
        let ids: Vec<String> = rig
            .state
            .tabs(CURRENT_WORKSPACE.into())
            .await
            .unwrap()
            .into_iter()
            .map(|t| t.id)
            .collect();
        assert_eq!(ids, ["good", "broken"]);
    }
}

#[tokio::test]
async fn a_failed_tab_whose_row_the_store_would_refuse_is_reported_and_left_out() {
    let rig = rig().await;
    let empty_kind = TabRecord {
        kind: Some(String::new()),
        ..no_kind("empty-kind")
    };
    let blank_project = TabRecord {
        project_id: Some(" ".into()),
        kind: Some("terminal".into()),
        ..no_kind("blank-project")
    };
    assert!(empty_kind.check().is_err() && blank_project.check().is_err());
    let loaded = load_with(&rig, vec![empty_kind, blank_project, no_kind("broken")]).await;
    let failed: Vec<(&str, bool)> = loaded
        .failed_tabs
        .iter()
        .map(|f| (f.id.as_str(), f.kept))
        .collect();
    assert_eq!(
        failed,
        [
            ("empty-kind", false),
            ("blank-project", false),
            ("broken", true)
        ],
        "each entry says whether a save keeps the tab"
    );

    rig.workspaces.save(loaded.doc.clone()).unwrap();
    rig.workspaces.flush().await.unwrap();
    let ids: Vec<String> = rig
        .state
        .tabs(CURRENT_WORKSPACE.into())
        .await
        .unwrap()
        .into_iter()
        .map(|t| t.id)
        .collect();
    assert_eq!(ids, ["good", "broken"]);
    let again = rig.workspaces.load().await.unwrap();
    assert_eq!(again.failed_tabs.len(), 1);
    assert_eq!(again.failed_tabs[0].id, "broken");
    assert!(again.failed_tabs[0].kept);
}

#[tokio::test]
async fn a_failed_tab_with_an_unreadable_tree_is_not_counted_as_unreadable() {
    let rig = rig().await;
    rig.workspaces
        .save(WorkspaceDoc {
            tabs: vec![tab("good", "alpha", local())],
            ..WorkspaceDoc::default()
        })
        .unwrap();
    rig.workspaces.flush().await.unwrap();
    // A Home tab on a saved host, whose tree does not read either.
    let home_on_web = TabRecord {
        position: 1,
        host_id: Some("web".into()),
        project_id: Some("home".into()),
        kind: Some("terminal".into()),
        ..no_kind("home-on-web")
    };
    rig.state.put_tab_unchecked(home_on_web.clone());
    rig.state
        .put_pane_tree("home-on-web".into(), "not a tree".into())
        .await
        .unwrap();

    let loaded = rig.workspaces.load().await.unwrap();
    assert_eq!(
        loaded.unreadable_tabs,
        Vec::<String>::new(),
        "no placeholder entered the workspace"
    );
    let failed: Vec<(&str, bool)> = loaded
        .failed_tabs
        .iter()
        .map(|f| (f.id.as_str(), f.kept))
        .collect();
    assert_eq!(failed, [("home-on-web", true)]);

    // The view saves a change to the healthy tab; it lands, and the failed
    // tab keeps its row and its raw tree.
    let mut doc = loaded.doc.clone();
    doc.tabs[0].title = "Renamed".into();
    rig.workspaces.save(doc.clone()).unwrap();
    rig.workspaces.flush().await.unwrap();
    let rows = rig.state.tabs(CURRENT_WORKSPACE.into()).await.unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].title, "Renamed");
    assert_eq!(rows[1], home_on_web);
    assert_eq!(
        rig.state.pane_tree("home-on-web".into()).await.unwrap(),
        Some("not a tree".to_owned())
    );
    let again = rig.workspaces.load().await.unwrap();
    assert_eq!(again.doc.tabs, doc.tabs);
    assert_eq!(again.unreadable_tabs, Vec::<String>::new());
    assert_eq!(again.failed_tabs.len(), 1);
}

#[tokio::test]
async fn a_pane_whose_host_is_gone_stays_that_host_and_is_reported() {
    let rig = rig().await;
    let doc = WorkspaceDoc {
        tabs: vec![tab(
            "t1",
            "home",
            split(vec![host("web"), host("gone"), host("gone")]),
        )],
        ..WorkspaceDoc::default()
    };
    rig.workspaces.save(doc.clone()).unwrap();
    let loaded = rig.workspaces.load().await.unwrap();
    assert_eq!(loaded.missing_hosts, ["gone"]);
    // Never a local shell in its place.
    assert_eq!(loaded.doc, doc);
}

#[tokio::test]
async fn a_tab_that_cannot_be_read_becomes_one_placeholder() {
    let rig = rig().await;
    let doc = WorkspaceDoc {
        tabs: vec![tab("t1", "home", local()), tab("t2", "home", host("web"))],
        ..WorkspaceDoc::default()
    };
    rig.workspaces.save(doc).unwrap();
    rig.workspaces.flush().await.unwrap();
    rig.state
        .put_pane_tree("t2".into(), "not a tree".into())
        .await
        .unwrap();
    let loaded = rig.workspaces.load().await.unwrap();
    assert_eq!(loaded.unreadable_tabs, ["t2"]);
    assert_eq!(loaded.doc.tabs[0].tree, local());
    assert_eq!(
        loaded.doc.tabs[1].tree,
        PaneTree::Pane(PaneLaunch::Unavailable {
            label: UNREADABLE_TAB.into(),
            reason: UnavailableReason::NotRestorable,
        })
    );
}

#[tokio::test(start_paused = true)]
async fn a_burst_of_changes_writes_at_most_twice_a_second() {
    let rig = rig().await;
    let started = tokio::time::Instant::now();
    for i in 0..100 {
        let doc = WorkspaceDoc {
            tabs: vec![tab("t1", "home", local())],
            active_tab: Some("t1".into()),
            selections: vec![],
        };
        let doc = WorkspaceDoc {
            tabs: vec![SavedTab {
                title: format!("change {i}"),
                ..doc.tabs[0].clone()
            }],
            ..doc
        };
        rig.workspaces.save(doc).unwrap();
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // Let the writer finish what is pending.
    tokio::time::sleep(SAVE_DELAY * 2).await;
    let elapsed = started.elapsed();
    let writes = rig.state.workspace_saves();
    let seconds = elapsed.as_secs_f64();
    assert!(writes >= 1);
    assert!(
        f64::from(u32::try_from(writes).unwrap()) <= 2.0 * seconds.ceil(),
        "{writes} writes in {seconds} s"
    );
    // The writer stored the last change by itself: read the store, since
    // load() would write what is pending first.
    let stored = rig.state.tabs(CURRENT_WORKSPACE.into()).await.unwrap();
    assert_eq!(stored[0].title, "change 99");
}

#[tokio::test(start_paused = true)]
async fn flush_writes_what_is_pending_at_once() {
    let rig = rig().await;
    rig.workspaces
        .save(WorkspaceDoc {
            tabs: vec![tab("t1", "home", local())],
            ..WorkspaceDoc::default()
        })
        .unwrap();
    assert_eq!(rig.state.workspace_saves(), 0);
    rig.workspaces.flush().await.unwrap();
    assert_eq!(rig.state.workspace_saves(), 1);
    // Nothing is left for the writer.
    tokio::time::sleep(SAVE_DELAY * 2).await;
    assert_eq!(rig.state.workspace_saves(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_change_the_store_refused_is_written_by_the_next_flush() {
    let rig = rig().await;
    rig.state.fail_workspace_saves(true);
    rig.workspaces
        .save(WorkspaceDoc {
            tabs: vec![tab("t1", "home", local())],
            ..WorkspaceDoc::default()
        })
        .unwrap();
    // The writer tries, the store refuses, and nothing else changes.
    tokio::time::sleep(SAVE_DELAY * 4).await;
    assert_eq!(rig.state.workspace_saves(), 0);
    // The store works again when the window closes and flushes.
    rig.state.fail_workspace_saves(false);
    rig.workspaces.flush().await.unwrap();
    assert_eq!(rig.state.workspace_saves(), 1);
    let stored = rig.state.tabs(CURRENT_WORKSPACE.into()).await.unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].id, "t1");
}

#[tokio::test(start_paused = true)]
async fn a_save_after_a_refused_write_starts_the_writer_again() {
    let rig = rig().await;
    rig.state.fail_workspace_saves(true);
    let titled = |title: &str| WorkspaceDoc {
        tabs: vec![SavedTab {
            title: title.to_owned(),
            ..tab("t1", "home", local())
        }],
        ..WorkspaceDoc::default()
    };
    rig.workspaces.save(titled("refused")).unwrap();
    tokio::time::sleep(SAVE_DELAY * 4).await;
    rig.state.fail_workspace_saves(false);
    rig.workspaces.save(titled("newer")).unwrap();
    tokio::time::sleep(SAVE_DELAY * 2).await;
    // The writer stored the newer copy by itself, once.
    assert_eq!(rig.state.workspace_saves(), 1);
    let stored = rig.state.tabs(CURRENT_WORKSPACE.into()).await.unwrap();
    assert_eq!(stored[0].title, "newer");
}

#[tokio::test]
async fn a_workspace_over_a_bound_is_refused_at_once() {
    let rig = rig().await;
    let tabs = (0..5)
        .map(|i| {
            tab(
                &format!("t{i}"),
                "home",
                split((0..MAX_PANES / 4).map(|_| local()).collect()),
            )
        })
        .collect();
    let result = rig.workspaces.save(WorkspaceDoc {
        tabs,
        ..WorkspaceDoc::default()
    });
    assert!(matches!(
        result,
        Err(WorkspacesError::Workspace(WorkspaceError::Limit { .. }))
    ));
    rig.workspaces.flush().await.unwrap();
    assert_eq!(rig.state.workspace_saves(), 0);
}

fn legacy(name: &str, tabs: Vec<LegacyTree>) -> LegacyWorkspace {
    LegacyWorkspace {
        name: name.into(),
        tabs,
    }
}

fn ssh(endpoint: &str) -> LegacyTree {
    LegacyTree::Pane(LegacyPane::Ssh {
        endpoint: endpoint.into(),
    })
}

fn legacy_split(children: Vec<LegacyTree>) -> LegacyTree {
    LegacyTree::Split {
        direction: Direction::Column,
        sizes: vec![50.0; children.len()],
        children,
    }
}

fn three_workspaces() -> LegacyPayload {
    LegacyPayload {
        workspaces: vec![
            legacy(
                "Dev",
                vec![
                    LegacyTree::Pane(LegacyPane::Local),
                    legacy_split(vec![
                        LegacyTree::Pane(LegacyPane::Host("web".into())),
                        LegacyTree::Pane(LegacyPane::Local),
                    ]),
                ],
            ),
            legacy(
                "Ops",
                vec![LegacyTree::Pane(LegacyPane::Serial(
                    SerialSettings::new("/dev/ttyUSB0", 115_200, 8).unwrap(),
                ))],
            ),
            legacy(
                "Typed in",
                vec![
                    ssh("root@10.0.0.1:22"),
                    legacy_split(vec![ssh("me@db:2222 via bastion"), ssh("me@cache:22")]),
                ],
            ),
        ],
        skipped: vec![],
    }
}

async fn named(rig: &Rig) -> Vec<String> {
    rig.state
        .workspaces()
        .await
        .unwrap()
        .into_iter()
        .map(|w| w.name)
        .collect()
}

#[tokio::test]
async fn three_legacy_workspaces_import_once_and_the_key_may_go() {
    let rig = rig().await;
    let report = rig
        .workspaces
        .import_legacy("raw-1", Ok(three_workspaces()))
        .await
        .unwrap();
    assert!(report.delete_key, "{report:?}");
    assert_eq!(report.imported, ["Dev", "Ops", "Typed in"]);
    assert_eq!(report.skipped.len(), 0);
    assert_eq!(named(&rig).await, ["Dev", "Ops", "Typed in"]);
    let marker = rig
        .state
        .setting(LEGACY_MARKER.into())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(marker_digest(&marker), Some(digest("raw-1").as_str()));

    // The current workspace is not touched by an import.
    assert_eq!(
        rig.workspaces.load().await.unwrap(),
        LoadedWorkspace::default()
    );
    let dev = &rig.state.workspaces().await.unwrap()[0];
    let tabs = rig.state.tabs(dev.id.clone()).await.unwrap();
    assert_eq!(tabs.len(), 2);
    // No tab was renamed before: each is named by what runs in it.
    assert!(tabs.iter().all(|tab| tab.title.is_empty()), "{tabs:?}");
    // A saved host's tab was opened outside a project: Home on This
    // computer, its pane still the host's.
    assert_eq!(tabs[1].host_id, None);
    assert_eq!(tabs[1].project_id.as_deref(), Some("home"));
    let tree = rig.state.pane_tree(tabs[1].id.clone()).await.unwrap();
    assert!(tree.is_some());
}

#[tokio::test]
async fn an_all_ssh_legacy_workspace_keeps_its_shape_with_placeholders() {
    let rig = rig().await;
    let codec = Arc::new(TableCodec::default());
    let workspaces = Workspaces::new(
        Arc::clone(&rig.state) as Arc<dyn StateStore>,
        Arc::clone(&codec) as Arc<dyn PaneTreeCodec>,
        None,
    );
    let report = workspaces
        .import_legacy("raw-1", Ok(three_workspaces()))
        .await
        .unwrap();
    assert!(report.delete_key);
    assert!(report.imported.contains(&"Typed in".to_owned()));
    let endpoints: Vec<&str> = report
        .converted
        .iter()
        .map(|c| c.endpoint.as_str())
        .collect();
    assert_eq!(
        endpoints,
        ["root@10.0.0.1:22", "me@db:2222 via bastion", "me@cache:22"]
    );
    assert!(report.converted.iter().all(|c| c.workspace == "Typed in"));

    let typed = rig
        .state
        .workspaces()
        .await
        .unwrap()
        .into_iter()
        .find(|w| w.name == "Typed in")
        .unwrap();
    let tabs = rig.state.tabs(typed.id).await.unwrap();
    assert_eq!(tabs.len(), 2, "every tab stays");
    let placeholder = || {
        PaneTree::Pane(PaneLaunch::Unavailable {
            label: CONNECTION_NOT_SAVED.into(),
            reason: UnavailableReason::ConnectionNotSaved,
        })
    };
    let mut trees = Vec::new();
    for tab in &tabs {
        // Opened outside a project: Home on This computer, as a terminal.
        assert_eq!(tab.host_id, None);
        assert_eq!(tab.project_id.as_deref(), Some("home"));
        assert_eq!(tab.kind.as_deref(), Some("terminal"));
        let text = rig.state.pane_tree(tab.id.clone()).await.unwrap().unwrap();
        trees.push(codec.decode(&text).unwrap());
    }
    assert_eq!(trees[0], placeholder());
    let PaneTree::Split { children, .. } = &trees[1] else {
        panic!("the split stays a split");
    };
    assert_eq!(children, &[placeholder(), placeholder()]);

    // Nothing of the endpoints is stored anywhere.
    for text in codec.0.lock().unwrap().values() {
        let shown = format!("{text:?}");
        assert!(!shown.contains("10.0.0.1") && !shown.contains("bastion"));
    }
    for tab in rig.state.all_tabs().await.unwrap() {
        assert!(!tab.title.contains("10.0.0.1") && !tab.title.contains("db"));
    }
}

#[tokio::test]
async fn an_import_interrupted_before_the_key_went_is_safe_to_run_again() {
    let rig = rig().await;
    // The import commits, but the window closes before it reaches the key:
    // here, the barrier after the commit fails.
    rig.state.fail_make_durable(true);
    let first = rig
        .workspaces
        .import_legacy("raw-1", Ok(three_workspaces()))
        .await
        .unwrap();
    assert!(!first.delete_key);
    assert!(first.kept.is_some());
    assert_eq!(named(&rig).await.len(), 3);

    // A second start with the barrier still failing keeps the key too: the
    // committed import may not be on disk yet.
    let still = rig
        .workspaces
        .import_legacy("raw-1", Ok(three_workspaces()))
        .await
        .unwrap();
    assert!(!still.delete_key);
    assert!(still.kept.as_deref().unwrap().contains("durable"));
    assert_eq!(named(&rig).await.len(), 3);

    // The next start reads the same key again: nothing is added and the key
    // may go now.
    rig.state.fail_make_durable(false);
    let again = rig
        .workspaces
        .import_legacy("raw-1", Ok(three_workspaces()))
        .await
        .unwrap();
    assert!(again.delete_key);
    assert_eq!(again.imported.len(), 0);
    assert_eq!(named(&rig).await.len(), 3);

    // A key that changed after the import stays, reported.
    let changed = rig
        .workspaces
        .import_legacy("raw-2", Ok(three_workspaces()))
        .await
        .unwrap();
    assert!(!changed.delete_key);
    assert!(changed.kept.is_some());
    assert_eq!(named(&rig).await.len(), 3);
}

#[tokio::test]
async fn a_legacy_payload_over_the_bounds_imports_nothing() {
    let rig = rig().await;
    let many = LegacyPayload {
        workspaces: (0..=MAX_WORKSPACES)
            .map(|i| legacy(&format!("W{i}"), vec![LegacyTree::Pane(LegacyPane::Local)]))
            .collect(),
        skipped: vec![],
    };
    let report = rig
        .workspaces
        .import_legacy("raw-many", Ok(many))
        .await
        .unwrap();
    assert!(!report.delete_key);
    let kept = report.kept.as_deref().unwrap();
    assert!(kept.contains("do not fit"));
    assert!(!kept.contains("  "), "{kept}");
    assert_eq!(report.imported.len(), 0);
    assert_eq!(rig.state.workspaces().await.unwrap().len(), 0);
    assert_eq!(rig.state.setting(LEGACY_MARKER.into()).await.unwrap(), None);
}

#[tokio::test]
async fn an_import_leaves_room_for_the_open_tabs() {
    let one = || vec![LegacyTree::Pane(LegacyPane::Local)];
    let payload = |n: usize| LegacyPayload {
        workspaces: (0..n).map(|i| legacy(&format!("W{i}"), one())).collect(),
        skipped: vec![],
    };
    // Fifty-one named workspaces exceed the limit regardless of the current layout.
    let full = rig().await;
    let report = full
        .workspaces
        .import_legacy("raw-51", Ok(payload(MAX_WORKSPACES + 1)))
        .await
        .unwrap();
    assert!(!report.delete_key);
    assert!(report.kept.as_deref().unwrap().contains("do not fit"));

    // Fifty fit, whether the open tabs were written first or after.
    for current_first in [true, false] {
        let rig = rig().await;
        let current = WorkspaceDoc {
            tabs: (0..MAX_PANES)
                .map(|i| tab(&format!("t{i}"), "home", local()))
                .collect(),
            ..WorkspaceDoc::default()
        };
        if current_first {
            rig.workspaces.save(current.clone()).unwrap();
            rig.workspaces.flush().await.unwrap();
        }
        let report = rig
            .workspaces
            .import_legacy("raw-50", Ok(payload(MAX_WORKSPACES)))
            .await
            .unwrap();
        assert!(report.delete_key, "{report:?}");
        rig.workspaces.save(current).unwrap();
        rig.workspaces.flush().await.unwrap();
        assert_eq!(
            rig.state.workspaces().await.unwrap().len(),
            MAX_WORKSPACES + 1
        );
    }
}

#[tokio::test]
async fn a_legacy_workspace_that_does_not_convert_is_skipped_and_reported() {
    let rig = rig().await;
    let mut deep = LegacyTree::Pane(LegacyPane::Local);
    for _ in 0..=MAX_SPLIT_DEPTH {
        deep = legacy_split(vec![deep]);
    }
    let payload = LegacyPayload {
        workspaces: vec![
            legacy("Empty", vec![]),
            legacy("Deep", vec![deep]),
            legacy("Fine", vec![LegacyTree::Pane(LegacyPane::Local)]),
        ],
        skipped: vec![LegacySkip {
            workspace: "Broken".into(),
            why: "it is not an object".into(),
        }],
    };
    let report = rig
        .workspaces
        .import_legacy("raw-3", Ok(payload))
        .await
        .unwrap();
    assert!(report.delete_key);
    assert_eq!(report.imported, ["Fine"]);
    let skipped: Vec<&str> = report
        .skipped
        .iter()
        .map(|s| s.workspace.as_str())
        .collect();
    assert_eq!(skipped, ["Broken", "Empty", "Deep"]);
}

#[tokio::test]
async fn an_unreadable_legacy_key_stays() {
    let rig = rig().await;
    let report = rig
        .workspaces
        .import_legacy("{", Err("expected a list".into()))
        .await
        .unwrap();
    assert!(!report.delete_key);
    assert!(report.kept.as_deref().unwrap().contains("expected a list"));
    assert_eq!(rig.state.setting(LEGACY_MARKER.into()).await.unwrap(), None);
}

#[tokio::test]
async fn named_workspaces_remap_diff_openers_and_unreadable_tab_reports_on_every_open() {
    let rig = rig().await;
    let diff = PaneTree::Pane(PaneLaunch::Diff {
        path: "a".into(),
        root: "/repo".into(),
        scope: None,
        opener: Some("source".into()),
        editor_path: None,
    });
    let doc = WorkspaceDoc {
        tabs: vec![
            tab("source", "alpha", local()),
            tab("diff", "alpha", split(vec![diff, local()])),
        ],
        active_tab: Some("diff".into()),
        selections: vec![select("alpha", "source")],
    };
    rig.workspaces.save_named("Layout", doc).await.unwrap();
    let id = rig.workspaces.list_named().await.unwrap().pop().unwrap().id;
    let rows = rig.state.tabs(id.clone()).await.unwrap();
    rig.state
        .put_pane_tree(rows[0].id.clone(), "unreadable".into())
        .await
        .unwrap();
    let first = rig.workspaces.load_named(&id).await.unwrap();
    let loaded = rig.workspaces.load_named(&id).await.unwrap();
    let source = &loaded.doc.tabs[0].id;
    assert_ne!(source, &first.doc.tabs[0].id);
    assert_eq!(
        loaded.unreadable_tabs.as_slice(),
        std::slice::from_ref(source)
    );
    assert_eq!(loaded.doc.selections, [select("alpha", source)]);
    assert_eq!(loaded.doc.active_tab.as_ref(), Some(&loaded.doc.tabs[1].id));
    let PaneTree::Split { children, .. } = &loaded.doc.tabs[1].tree else {
        panic!("expected split")
    };
    assert!(
        matches!(&children[0], PaneTree::Pane(PaneLaunch::Diff { opener: Some(id), .. }) if id == source)
    );
}

#[tokio::test]
async fn named_workspaces_open_and_delete_imported_layouts() {
    let rig = rig().await;
    let report = rig
        .workspaces
        .import_legacy("raw", Ok(three_workspaces()))
        .await
        .unwrap();
    let records = rig.workspaces.list_named().await.unwrap();
    assert_eq!(records.len(), report.imported.len());
    for record in records {
        let layout = rig.workspaces.load_named(&record.id).await.unwrap();
        assert_ne!(layout.doc.tabs.len(), 0);
        rig.workspaces.save(layout.doc.clone()).unwrap();
        assert_eq!(rig.workspaces.load().await.unwrap().doc, layout.doc);
        rig.workspaces.delete_named(&record.id).await.unwrap();
    }
    assert_eq!(rig.workspaces.list_named().await.unwrap(), []);
}
