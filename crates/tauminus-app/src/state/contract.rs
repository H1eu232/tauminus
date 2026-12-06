// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The contract every [`StateStore`] passes. It is written once here and
//! run against the in-memory fake and the SQLite adapter by
//! [`state_store_contract_tests!`](crate::state_store_contract_tests).
//!
//! Each scenario takes a fresh, empty store.

#![allow(
    clippy::assert_is_empty,
    reason = "assert_eq! on a list needs a typed empty array; is_empty reads better"
)]

use std::sync::Arc;

use super::{
    DeviceClass, InstallRunRecord, InventoryCacheRecord, MAX_INSTALL_RUNS, MAX_LAYOUT_BYTES,
    MAX_PANE_TREE_BYTES, MAX_RECENT_KINDS, MAX_RECENTS_PER_KIND, MAX_TABS, MAX_WORKSPACES,
    ProjectSelectionRecord, RecentRecord, SessionRecord, StateError, StateStore, TabRecord,
    WorkspaceRecord, WorkspaceSet,
};

/// A store and whatever must outlive it (a temporary folder).
pub type Fixture = (Arc<dyn StateStore>, Box<dyn std::any::Any + Send>);

/// Writes one test per scenario. `$make` is an expression of type
/// `fn() -> Fixture`.
#[macro_export]
macro_rules! state_store_contract_tests {
    ($make:expr) => {
        $crate::state_store_contract_tests!(@list $make;
            workspaces_round_trip,
            tabs_round_trip,
            replace_workspace_is_one_all_or_nothing_step,
            replace_workspace_respects_the_workspace_bound,
            project_selections_round_trip,
            a_selection_follows_its_tab,
            import_workspaces_is_one_all_or_nothing_step,
            pane_trees_round_trip,
            layouts_round_trip,
            settings_round_trip,
            swap_setting_writes_only_over_the_value_it_expects,
            make_durable_returns_after_earlier_writes,
            sessions_round_trip,
            seen_marks_never_decrease,
            mappings_round_trip,
            inventory_round_trip,
            session_rows_have_their_own_size_limit,
            install_runs_round_trip_and_keep_open_rows,
            recents_move_to_front_and_keep_the_newest,
            a_fresh_store_has_no_notice,
            writes_over_a_bound_are_refused,
            the_other_tables_refuse_rows_over_their_bounds,
            empty_keys_are_refused,
            oversized_lookup_keys_are_refused,
            writes_apply_in_the_order_they_were_made,
            concurrent_tasks_lose_no_update
        );
    };
    (@list $make:expr; $($name:ident),* $(,)?) => {
        $(
            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn $name() {
                let (store, _guard) = ($make)();
                $crate::state::contract::$name(store).await;
            }
        )*
    };
}

fn workspace(id: &str, position: u32) -> WorkspaceRecord {
    WorkspaceRecord {
        id: id.into(),
        name: format!("Workspace {id}"),
        position,
        active_tab: None,
    }
}

fn tab(id: &str, workspace_id: &str, position: u32) -> TabRecord {
    TabRecord {
        id: id.into(),
        workspace_id: workspace_id.into(),
        position,
        host_id: Some("host-1".into()),
        project_id: Some("project-1".into()),
        kind: Some("terminal".into()),
        folder: Some("/srv/app".into()),
        title: format!("Tab {id}"),
        session_id: None,
    }
}

fn in_project(id: &str, workspace_id: &str, project: &str) -> TabRecord {
    TabRecord {
        project_id: Some(project.into()),
        ..tab(id, workspace_id, 0)
    }
}

fn select(project: &str, tab: &str) -> ProjectSelectionRecord {
    ProjectSelectionRecord {
        project_id: project.into(),
        tab_id: tab.into(),
    }
}

fn set(
    workspace_id: &str,
    tabs: Vec<TabRecord>,
    selections: Vec<ProjectSelectionRecord>,
) -> WorkspaceSet {
    let pane_trees = tabs
        .iter()
        .map(|t| (t.id.clone(), format!("{{\"tab\":\"{}\"}}", t.id)))
        .collect();
    WorkspaceSet {
        workspace: workspace(workspace_id, 0),
        tabs,
        pane_trees,
        selections,
    }
}

fn session(id: &str) -> SessionRecord {
    SessionRecord {
        id: id.into(),
        host_id: "host-1".into(),
        kind: "agent".into(),
        status: Some("running".into()),
        created_ms: 1_000,
        updated_ms: 2_000,
    }
}

/// # Panics
/// When the store breaks the contract.
pub async fn workspaces_round_trip(store: Arc<dyn StateStore>) {
    assert!(store.workspaces().await.unwrap().is_empty());
    store.put_workspace(workspace("b", 1)).await.unwrap();
    store.put_workspace(workspace("a", 2)).await.unwrap();
    let mut with_active = workspace("c", 0);
    with_active.active_tab = Some("t1".into());
    store.put_workspace(with_active.clone()).await.unwrap();
    let ids: Vec<String> = store
        .workspaces()
        .await
        .unwrap()
        .into_iter()
        .map(|w| w.id)
        .collect();
    assert_eq!(ids, ["c", "b", "a"], "position order");
    assert_eq!(store.workspaces().await.unwrap()[0], with_active);

    let mut renamed = workspace("b", 1);
    renamed.name = "Renamed".into();
    store.put_workspace(renamed.clone()).await.unwrap();
    assert_eq!(store.workspaces().await.unwrap()[1], renamed);
    assert_eq!(store.workspaces().await.unwrap().len(), 3);

    assert!(store.delete_workspace("b".into()).await.unwrap());
    assert!(!store.delete_workspace("b".into()).await.unwrap());
    assert_eq!(store.workspaces().await.unwrap().len(), 2);
}

/// # Panics
/// When the store breaks the contract.
pub async fn tabs_round_trip(store: Arc<dyn StateStore>) {
    assert_eq!(
        store.put_tab(tab("t1", "nope", 0)).await,
        Err(StateError::Missing("workspace"))
    );
    store.put_workspace(workspace("w1", 0)).await.unwrap();
    store.put_workspace(workspace("w2", 1)).await.unwrap();
    store.put_tab(tab("t2", "w1", 1)).await.unwrap();
    store.put_tab(tab("t1", "w1", 0)).await.unwrap();
    let mut bare = tab("t3", "w2", 0);
    bare.host_id = None;
    bare.project_id = None;
    bare.folder = None;
    bare.session_id = Some("s1".into());
    store.put_tab(bare.clone()).await.unwrap();

    let first: Vec<String> = store
        .tabs("w1".into())
        .await
        .unwrap()
        .into_iter()
        .map(|t| t.id)
        .collect();
    assert_eq!(first, ["t1", "t2"]);
    assert_eq!(store.tabs("w2".into()).await.unwrap(), [bare]);
    let all: Vec<String> = store
        .all_tabs()
        .await
        .unwrap()
        .into_iter()
        .map(|t| t.id)
        .collect();
    assert_eq!(all, ["t1", "t2", "t3"]);

    let mut moved = tab("t1", "w1", 5);
    moved.title = "Moved".into();
    store.put_tab(moved.clone()).await.unwrap();
    assert_eq!(store.tabs("w1".into()).await.unwrap()[1], moved);

    store.put_pane_tree("t1".into(), "{}".into()).await.unwrap();
    assert!(store.delete_tab("t1".into()).await.unwrap());
    assert!(!store.delete_tab("t1".into()).await.unwrap());
    assert_eq!(store.pane_tree("t1".into()).await.unwrap(), None);

    store.put_pane_tree("t2".into(), "{}".into()).await.unwrap();
    assert!(store.delete_workspace("w1".into()).await.unwrap());
    assert!(store.tabs("w1".into()).await.unwrap().is_empty());
    assert_eq!(store.pane_tree("t2".into()).await.unwrap(), None);
    assert_eq!(store.all_tabs().await.unwrap().len(), 1);
}

/// # Panics
/// When the store breaks the contract.
pub async fn replace_workspace_is_one_all_or_nothing_step(store: Arc<dyn StateStore>) {
    let tabs = vec![tab("t1", "w1", 0), tab("t2", "w1", 1)];
    let trees = vec![("t2".to_string(), "{\"a\":1}".to_string())];
    store
        .replace_workspace(workspace("w1", 3), tabs.clone(), trees)
        .await
        .unwrap();
    assert_eq!(store.workspaces().await.unwrap(), [workspace("w1", 3)]);
    assert_eq!(store.tabs("w1".into()).await.unwrap(), tabs);
    assert_eq!(
        store.pane_tree("t2".into()).await.unwrap().as_deref(),
        Some("{\"a\":1}")
    );

    // A second replacement drops the old tabs and their trees.
    store.put_workspace(workspace("w2", 0)).await.unwrap();
    store.put_tab(tab("other", "w2", 0)).await.unwrap();
    store
        .replace_workspace(workspace("w1", 4), vec![tab("t3", "w1", 0)], vec![])
        .await
        .unwrap();
    let ids: Vec<String> = store
        .tabs("w1".into())
        .await
        .unwrap()
        .into_iter()
        .map(|t| t.id)
        .collect();
    assert_eq!(ids, ["t3"]);
    assert_eq!(store.pane_tree("t2".into()).await.unwrap(), None);
    assert_eq!(
        store.tabs("w2".into()).await.unwrap().len(),
        1,
        "other workspaces stay"
    );

    // Each refusal leaves everything as it was.
    let before = (
        store.workspaces().await.unwrap(),
        store.all_tabs().await.unwrap(),
    );
    let refused = [
        store
            .replace_workspace(workspace("w1", 9), vec![tab("x", "w2", 0)], vec![])
            .await,
        store
            .replace_workspace(workspace("w1", 9), vec![tab("other", "w1", 0)], vec![])
            .await,
        store
            .replace_workspace(
                workspace("w1", 9),
                vec![tab("d", "w1", 0), tab("d", "w1", 1)],
                vec![],
            )
            .await,
        store
            .replace_workspace(
                workspace("w1", 9),
                vec![tab("d", "w1", 0)],
                vec![("nope".into(), "{}".into())],
            )
            .await,
        store
            .replace_workspace(
                workspace("w1", 9),
                vec![tab("d", "w1", 0)],
                vec![("d".into(), "x".repeat(MAX_PANE_TREE_BYTES + 1))],
            )
            .await,
        store
            .replace_workspace(workspace(" ", 9), vec![], vec![])
            .await,
    ];
    for result in refused {
        assert!(result.is_err(), "{result:?}");
    }
    let too_many: Vec<TabRecord> = (0..=MAX_TABS)
        .map(|i| tab(&format!("m{i}"), "w1", 0))
        .collect();
    assert!(matches!(
        store
            .replace_workspace(workspace("w1", 9), too_many, vec![])
            .await,
        Err(StateError::Limit { max: MAX_TABS, .. })
    ));
    assert_eq!(
        (
            store.workspaces().await.unwrap(),
            store.all_tabs().await.unwrap()
        ),
        before
    );
}

/// # Panics
/// When the store breaks the contract.
pub async fn replace_workspace_respects_the_workspace_bound(store: Arc<dyn StateStore>) {
    store.put_workspace(workspace("w1", 0)).await.unwrap();
    for i in 0..MAX_WORKSPACES {
        let _ = store.put_workspace(workspace(&format!("f{i:02}"), 0)).await;
    }
    assert!(matches!(
        store
            .replace_workspace(workspace("brand-new", 0), vec![], vec![])
            .await,
        Err(StateError::Limit { .. })
    ));
    store
        .replace_workspace(workspace("w1", 1), vec![tab("t", "w1", 0)], vec![])
        .await
        .unwrap();
    assert_eq!(store.tabs("w1".into()).await.unwrap().len(), 1);
}

/// # Panics
/// When the store breaks the contract.
pub async fn project_selections_round_trip(store: Arc<dyn StateStore>) {
    let tabs = vec![
        in_project("a1", "w1", "alpha"),
        in_project("a2", "w1", "alpha"),
        in_project("b1", "w1", "beta"),
    ];
    store
        .save_workspace(set(
            "w1",
            tabs.clone(),
            vec![select("beta", "b1"), select("alpha", "a2")],
        ))
        .await
        .unwrap();
    assert_eq!(
        store.project_selections("w1".into()).await.unwrap(),
        [select("alpha", "a2"), select("beta", "b1")],
        "in project id order"
    );
    assert_eq!(
        store.pane_tree("a1".into()).await.unwrap().as_deref(),
        Some("{\"tab\":\"a1\"}")
    );

    // A save replaces the selections with the tabs.
    store
        .save_workspace(set("w1", tabs.clone(), vec![select("alpha", "a1")]))
        .await
        .unwrap();
    assert_eq!(
        store.project_selections("w1".into()).await.unwrap(),
        [select("alpha", "a1")]
    );
    // replace_workspace keeps no selection.
    store
        .replace_workspace(workspace("w1", 0), tabs.clone(), vec![])
        .await
        .unwrap();
    assert!(
        store
            .project_selections("w1".into())
            .await
            .unwrap()
            .is_empty()
    );

    // A selection names a tab of its project in the same set; a refusal
    // writes nothing.
    store
        .save_workspace(set("w1", tabs.clone(), vec![select("alpha", "a1")]))
        .await
        .unwrap();
    let refused = [
        set("w1", tabs.clone(), vec![select("alpha", "b1")]),
        set("w1", tabs.clone(), vec![select("alpha", "gone")]),
        set(
            "w1",
            tabs.clone(),
            vec![select("alpha", "a1"), select("alpha", "a2")],
        ),
        set(
            "w1",
            vec![tab("loose", "w1", 0)],
            vec![select("project-1", "x")],
        ),
        set("w1", tabs.clone(), vec![select(" ", "a1")]),
    ];
    for refusal in refused {
        let result = store.save_workspace(refusal).await;
        assert!(result.is_err(), "{result:?}");
    }
    assert_eq!(
        store.project_selections("w1".into()).await.unwrap(),
        [select("alpha", "a1")]
    );
    assert_eq!(store.tabs("w1".into()).await.unwrap().len(), 3);
    assert!(
        store
            .project_selections("none".into())
            .await
            .unwrap()
            .is_empty()
    );
}

/// # Panics
/// When the store breaks the contract.
pub async fn a_selection_follows_its_tab(store: Arc<dyn StateStore>) {
    let tabs = vec![
        in_project("a1", "w1", "alpha"),
        in_project("b1", "w1", "beta"),
        in_project("c1", "w1", "gamma"),
    ];
    let all = vec![
        select("alpha", "a1"),
        select("beta", "b1"),
        select("gamma", "c1"),
    ];
    store
        .save_workspace(set("w1", tabs.clone(), all))
        .await
        .unwrap();
    // A tab that keeps its project stays selected.
    store
        .put_tab(in_project("a1", "w1", "alpha"))
        .await
        .unwrap();
    // A tab that moves to another project is no longer selected in its old one.
    store
        .put_tab(in_project("b1", "w1", "alpha"))
        .await
        .unwrap();
    // A tab that goes takes its selection along.
    assert!(store.delete_tab("c1".into()).await.unwrap());
    assert_eq!(
        store.project_selections("w1".into()).await.unwrap(),
        [select("alpha", "a1")]
    );
    // A tab that moves to another workspace, in the same project, is no
    // longer selected in the one it left.
    store
        .save_workspace(set("w2", vec![], vec![]))
        .await
        .unwrap();
    store
        .put_tab(in_project("a1", "w2", "alpha"))
        .await
        .unwrap();
    assert_eq!(
        store.project_selections("w1".into()).await.unwrap().len(),
        0
    );
    store
        .save_workspace(set(
            "w1",
            vec![in_project("a2", "w1", "alpha")],
            vec![select("alpha", "a2")],
        ))
        .await
        .unwrap();
    // So does its workspace.
    assert!(store.delete_workspace("w1".into()).await.unwrap());
    assert!(
        store
            .project_selections("w1".into())
            .await
            .unwrap()
            .is_empty()
    );
}

/// # Panics
/// When the store breaks the contract.
pub async fn import_workspaces_is_one_all_or_nothing_step(store: Arc<dyn StateStore>) {
    store
        .save_workspace(set("current", vec![tab("c1", "current", 0)], vec![]))
        .await
        .unwrap();
    let marker = || ("_import.test".to_string(), "digest-1".to_string());
    let imported = vec![
        set(
            "n1",
            vec![in_project("n1-a", "n1", "alpha")],
            vec![select("alpha", "n1-a")],
        ),
        set(
            "n2",
            vec![tab("n2-a", "n2", 0), tab("n2-b", "n2", 1)],
            vec![],
        ),
    ];
    store
        .import_workspaces(imported.clone(), marker())
        .await
        .unwrap();
    let ids: Vec<String> = store
        .workspaces()
        .await
        .unwrap()
        .into_iter()
        .map(|w| w.id)
        .collect();
    assert_eq!(ids, ["current", "n1", "n2"]);
    assert_eq!(store.tabs("n2".into()).await.unwrap().len(), 2);
    assert_eq!(
        store.project_selections("n1".into()).await.unwrap(),
        [select("alpha", "n1-a")]
    );
    assert_eq!(
        store
            .setting("_import.test".into())
            .await
            .unwrap()
            .as_deref(),
        Some("digest-1")
    );

    // Every refusal leaves the store and the marker as they were.
    let before = (
        store.workspaces().await.unwrap(),
        store.all_tabs().await.unwrap(),
        store.setting("_import.test".into()).await.unwrap(),
    );
    let other_marker = || ("_import.other".to_string(), "digest-2".to_string());
    // The marker is checked in the import's own transaction: a second import
    // with it is refused even when its workspaces would fit.
    let result = store
        .import_workspaces(
            vec![set("n9", vec![tab("n9-a", "n9", 0)], vec![])],
            ("_import.test".to_string(), "digest-2".to_string()),
        )
        .await;
    assert!(result.is_err(), "{result:?}");
    let refused = [
        // A workspace that exists already.
        vec![
            set("n9", vec![tab("n9-a", "n9", 0)], vec![]),
            imported[0].clone(),
        ],
        // A tab id another workspace holds.
        vec![set("n9", vec![tab("c1", "n9", 0)], vec![])],
        // The same id twice in one import.
        vec![
            set("n9", vec![tab("n9-a", "n9", 0)], vec![]),
            set("n9", vec![tab("n9-b", "n9", 0)], vec![]),
        ],
        // More tabs than the store holds.
        vec![set(
            "n9",
            (0..MAX_TABS)
                .map(|i| tab(&format!("m{i}"), "n9", 0))
                .collect(),
            vec![],
        )],
        // Two named workspaces already exist alongside the current layout.
        (0..=MAX_WORKSPACES - 2)
            .map(|i| set(&format!("x{i:02}"), vec![], vec![]))
            .collect(),
    ];
    for sets in refused {
        let result = store.import_workspaces(sets, other_marker()).await;
        assert!(result.is_err(), "{result:?}");
    }
    assert_eq!(store.setting("_import.other".into()).await.unwrap(), None);
    assert_eq!(
        (
            store.workspaces().await.unwrap(),
            store.all_tabs().await.unwrap(),
            store.setting("_import.test".into()).await.unwrap(),
        ),
        before
    );
}

/// # Panics
/// When the store breaks the contract.
pub async fn pane_trees_round_trip(store: Arc<dyn StateStore>) {
    assert_eq!(
        store.put_pane_tree("t1".into(), "{}".into()).await,
        Err(StateError::Missing("tab"))
    );
    store.put_workspace(workspace("w1", 0)).await.unwrap();
    store.put_tab(tab("t1", "w1", 0)).await.unwrap();
    assert_eq!(store.pane_tree("t1".into()).await.unwrap(), None);
    let tree = r#"{"split":"row","children":["ä","đ"]}"#.to_string();
    store
        .put_pane_tree("t1".into(), tree.clone())
        .await
        .unwrap();
    assert_eq!(store.pane_tree("t1".into()).await.unwrap(), Some(tree));
    store
        .put_pane_tree("t1".into(), "{\"v\":2}".into())
        .await
        .unwrap();
    assert_eq!(
        store.pane_tree("t1".into()).await.unwrap().as_deref(),
        Some("{\"v\":2}")
    );
}

/// # Panics
/// When the store breaks the contract.
pub async fn layouts_round_trip(store: Arc<dyn StateStore>) {
    assert_eq!(store.layout(DeviceClass::Desktop).await.unwrap(), None);
    store
        .put_layout(DeviceClass::Desktop, "{\"sidebar\":280}".into())
        .await
        .unwrap();
    assert_eq!(store.layout(DeviceClass::Phone).await.unwrap(), None);
    store
        .put_layout(DeviceClass::Phone, "{\"sheet\":1}".into())
        .await
        .unwrap();
    store
        .put_layout(DeviceClass::Desktop, "{\"sidebar\":300}".into())
        .await
        .unwrap();
    assert_eq!(
        store.layout(DeviceClass::Desktop).await.unwrap().as_deref(),
        Some("{\"sidebar\":300}")
    );
    assert_eq!(
        store.layout(DeviceClass::Phone).await.unwrap().as_deref(),
        Some("{\"sheet\":1}")
    );
}

/// # Panics
/// When the store breaks the contract.
pub async fn swap_setting_writes_only_over_the_value_it_expects(store: Arc<dyn StateStore>) {
    let id = |s: &str| s.to_owned();
    // Absent: only an expectation of absence writes.
    assert!(
        !store
            .swap_setting(id("k"), Some(id("a")), id("b"))
            .await
            .unwrap()
    );
    assert_eq!(store.setting(id("k")).await.unwrap(), None);
    assert!(store.swap_setting(id("k"), None, id("a")).await.unwrap());
    assert!(!store.swap_setting(id("k"), None, id("x")).await.unwrap());
    // Present: the exact text it holds.
    assert!(
        !store
            .swap_setting(id("k"), Some(id("other")), id("x"))
            .await
            .unwrap()
    );
    assert_eq!(store.setting(id("k")).await.unwrap().as_deref(), Some("a"));
    assert!(
        store
            .swap_setting(id("k"), Some(id("a")), id("b"))
            .await
            .unwrap()
    );
    assert_eq!(store.setting(id("k")).await.unwrap().as_deref(), Some("b"));
    // Racing writers of the same expectation: exactly one wins.
    let racers: Vec<_> = (0..8)
        .map(|n| {
            let store = Arc::clone(&store);
            tokio::spawn(async move {
                store
                    .swap_setting("k".to_owned(), Some("b".to_owned()), format!("w{n}"))
                    .await
                    .unwrap()
            })
        })
        .collect();
    let mut wins = 0;
    for racer in racers {
        wins += usize::from(racer.await.unwrap());
    }
    assert_eq!(wins, 1);
}

/// # Panics
/// When the store breaks the contract.
pub async fn settings_round_trip(store: Arc<dyn StateStore>) {
    assert_eq!(store.setting("font".into()).await.unwrap(), None);
    store
        .put_setting("zoom".into(), "110".into())
        .await
        .unwrap();
    store
        .put_setting("font".into(), "mono".into())
        .await
        .unwrap();
    store
        .put_setting("font".into(), "serif".into())
        .await
        .unwrap();
    assert_eq!(
        store.setting("font".into()).await.unwrap().as_deref(),
        Some("serif")
    );
    assert_eq!(
        store.settings().await.unwrap(),
        [
            ("font".into(), "serif".into()),
            ("zoom".into(), "110".into())
        ]
    );
    assert!(store.delete_setting("font".into()).await.unwrap());
    assert!(!store.delete_setting("font".into()).await.unwrap());
    assert_eq!(store.settings().await.unwrap().len(), 1);
}

/// # Panics
/// When the store breaks the contract.
pub async fn sessions_round_trip(store: Arc<dyn StateStore>) {
    assert_eq!(store.session("s1".into()).await.unwrap(), None);
    store.put_session(session("s2")).await.unwrap();
    let mut s1 = session("s1");
    s1.status = None;
    store.put_session(s1.clone()).await.unwrap();
    assert_eq!(store.session("s1".into()).await.unwrap(), Some(s1));
    let mut updated = session("s2");
    updated.status = Some("waiting".into());
    updated.updated_ms = 9_000;
    store.put_session(updated.clone()).await.unwrap();
    let all = store.sessions().await.unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(all[1], updated, "id order");
    assert!(store.delete_session("s2".into()).await.unwrap());
    assert!(!store.delete_session("s2".into()).await.unwrap());
    assert_eq!(store.sessions().await.unwrap().len(), 1);
}

/// # Panics
/// When the store breaks the contract.
pub async fn seen_marks_never_decrease(store: Arc<dyn StateStore>) {
    assert_eq!(store.seen("s1".into()).await.unwrap(), None);
    assert_eq!(store.note_seen("s1".into(), 5).await.unwrap(), 5);
    assert_eq!(store.note_seen("s1".into(), 3).await.unwrap(), 5);
    assert_eq!(store.note_seen("s1".into(), 9).await.unwrap(), 9);
    assert_eq!(store.seen("s1".into()).await.unwrap(), Some(9));
    assert_eq!(store.note_seen("s1".into(), 0).await.unwrap(), 9);
    assert_eq!(store.note_seen("s2".into(), 0).await.unwrap(), 0);
    assert!(matches!(
        store.note_seen("s1".into(), u64::MAX).await,
        Err(StateError::Invalid { .. })
    ));
    assert!(store.forget_seen("s1".into()).await.unwrap());
    assert!(!store.forget_seen("s1".into()).await.unwrap());
    assert_eq!(store.seen("s1".into()).await.unwrap(), None);
}

/// # Panics
/// When the store breaks the contract.
pub async fn mappings_round_trip(store: Arc<dyn StateStore>) {
    assert_eq!(store.mapping("s1".into()).await.unwrap(), None);
    store.put_mapping("s2".into(), "p2".into()).await.unwrap();
    store.put_mapping("s1".into(), "p1".into()).await.unwrap();
    store.put_mapping("s1".into(), "p3".into()).await.unwrap();
    assert_eq!(
        store.mapping("s1".into()).await.unwrap().as_deref(),
        Some("p3")
    );
    assert_eq!(
        store.mappings().await.unwrap(),
        [("s1".into(), "p3".into()), ("s2".into(), "p2".into())]
    );
    assert!(store.delete_mapping("s1".into()).await.unwrap());
    assert!(!store.delete_mapping("s1".into()).await.unwrap());
}

/// # Panics
/// When the store breaks the contract.
pub async fn inventory_round_trip(store: Arc<dyn StateStore>) {
    assert_eq!(store.inventory("h1".into()).await.unwrap(), None);
    let first = InventoryCacheRecord {
        payload: "{\"sessions\":[]}".into(),
        fetched_ms: 10,
    };
    store.put_inventory("h1".into(), first).await.unwrap();
    let second = InventoryCacheRecord {
        payload: "{\"sessions\":[1]}".into(),
        fetched_ms: 20,
    };
    store
        .put_inventory("h1".into(), second.clone())
        .await
        .unwrap();
    assert_eq!(store.inventory("h1".into()).await.unwrap(), Some(second));
    assert!(store.delete_inventory("h1".into()).await.unwrap());
    assert!(!store.delete_inventory("h1".into()).await.unwrap());
    assert_eq!(store.inventory("h1".into()).await.unwrap(), None);
}

/// # Panics
/// When the store breaks the contract.
pub async fn session_rows_have_their_own_size_limit(store: Arc<dyn StateStore>) {
    use super::{MAX_INVENTORY_BYTES, MAX_SESSION_ROW_BYTES, SESSION_ROWS};
    let row = |bytes: usize| InventoryCacheRecord {
        payload: "x".repeat(bytes),
        fetched_ms: 1,
    };
    let is_limit = |r: Result<(), StateError>| matches!(r, Err(StateError::Limit { .. }));
    let sessions = format!("{SESSION_ROWS}ssh:web");
    // A preflight row stops at 32 KiB, a session row at 256 KiB.
    assert!(is_limit(
        store
            .put_inventory("ssh:web".into(), row(MAX_INVENTORY_BYTES + 1))
            .await
    ));
    store
        .put_inventory(sessions.clone(), row(MAX_SESSION_ROW_BYTES))
        .await
        .unwrap();
    assert!(is_limit(
        store
            .put_inventory(sessions.clone(), row(MAX_SESSION_ROW_BYTES + 1))
            .await
    ));
    // A refused write leaves the stored row.
    assert_eq!(
        store
            .inventory(sessions)
            .await
            .unwrap()
            .map(|r| r.payload.len()),
        Some(MAX_SESSION_ROW_BYTES)
    );
}

fn recent(kind: &str, item: &str, used_ms: i64) -> RecentRecord {
    RecentRecord {
        kind: kind.into(),
        item: item.into(),
        used_ms,
    }
}

/// # Panics
/// When the store breaks the contract.
pub async fn recents_move_to_front_and_keep_the_newest(store: Arc<dyn StateStore>) {
    assert!(store.recents("host".into()).await.unwrap().is_empty());
    store.push_recent(recent("host", "a", 1)).await.unwrap();
    store.push_recent(recent("host", "b", 2)).await.unwrap();
    store.push_recent(recent("folder", "x", 3)).await.unwrap();
    store.push_recent(recent("host", "a", 3)).await.unwrap();
    let items: Vec<String> = store
        .recents("host".into())
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.item)
        .collect();
    assert_eq!(items, ["a", "b"], "a again moves to the front");
    assert_eq!(store.recents("host".into()).await.unwrap()[0].used_ms, 3);
    assert_eq!(store.recents("folder".into()).await.unwrap().len(), 1);

    for i in 0..(MAX_RECENTS_PER_KIND + 10) {
        let time = 100 + i64::try_from(i).unwrap();
        store
            .push_recent(recent("cmd", &format!("c{i}"), time))
            .await
            .unwrap();
    }
    let list = store.recents("cmd".into()).await.unwrap();
    assert_eq!(list.len(), MAX_RECENTS_PER_KIND);
    assert_eq!(list[0].item, format!("c{}", MAX_RECENTS_PER_KIND + 9));
    assert_eq!(list.last().unwrap().item, "c10", "the oldest ten dropped");
}

/// # Panics
/// When the store breaks the contract.
pub async fn a_fresh_store_has_no_notice(store: Arc<dyn StateStore>) {
    assert_eq!(store.pending_notice().await.unwrap(), None);
    store.dismiss_notice().await.unwrap();
    assert_eq!(store.pending_notice().await.unwrap(), None);
}

/// # Panics
/// When the store breaks the contract.
pub async fn writes_over_a_bound_are_refused(store: Arc<dyn StateStore>) {
    for i in 0..MAX_WORKSPACES {
        store
            .put_workspace(workspace(&format!("w{i:02}"), 0))
            .await
            .unwrap();
    }
    assert!(matches!(
        store.put_workspace(workspace("extra", 0)).await,
        Err(StateError::Limit {
            max: MAX_WORKSPACES,
            ..
        })
    ));
    store.put_workspace(workspace("w00", 7)).await.unwrap();
    assert_eq!(store.workspaces().await.unwrap().len(), MAX_WORKSPACES);

    for i in 0..MAX_TABS {
        let ws = format!("w{:02}", i % MAX_WORKSPACES);
        store.put_tab(tab(&format!("t{i}"), &ws, 0)).await.unwrap();
    }
    assert!(matches!(
        store.put_tab(tab("extra", "w00", 0)).await,
        Err(StateError::Limit { max: MAX_TABS, .. })
    ));
    let mut replaced = tab("t0", "w00", 0);
    replaced.title = "still allowed".into();
    store.put_tab(replaced).await.unwrap();
    assert_eq!(store.all_tabs().await.unwrap().len(), MAX_TABS);

    let fits = "x".repeat(MAX_PANE_TREE_BYTES);
    store.put_pane_tree("t0".into(), fits).await.unwrap();
    let over = "x".repeat(MAX_PANE_TREE_BYTES + 1);
    assert!(matches!(
        store.put_pane_tree("t0".into(), over).await,
        Err(StateError::Limit {
            max: MAX_PANE_TREE_BYTES,
            ..
        })
    ));
    assert_eq!(
        store.pane_tree("t0".into()).await.unwrap().map(|t| t.len()),
        Some(MAX_PANE_TREE_BYTES),
        "a refused write leaves the old tree"
    );
    let over_layout = "x".repeat(MAX_LAYOUT_BYTES + 1);
    assert!(matches!(
        store.put_layout(DeviceClass::Phone, over_layout).await,
        Err(StateError::Limit { .. })
    ));
    for i in 0..MAX_RECENT_KINDS {
        store
            .push_recent(recent(&format!("k{i}"), "item", 1))
            .await
            .unwrap();
    }
    assert!(matches!(
        store.push_recent(recent("one-more", "item", 1)).await,
        Err(StateError::Limit { .. })
    ));
}

/// Settings, session records, seen marks, mappings and cached inventories
/// each stop at their bound: a new key is `Limit`, a known key still works.
///
/// # Panics
/// When the store breaks the contract.
pub async fn the_other_tables_refuse_rows_over_their_bounds(store: Arc<dyn StateStore>) {
    use super::{MAX_INVENTORY_HOSTS, MAX_MAPPINGS, MAX_SEEN_MARKS, MAX_SESSIONS, MAX_SETTINGS};
    let is_limit = |r: Result<(), StateError>| matches!(r, Err(StateError::Limit { .. }));

    for i in 0..MAX_SETTINGS {
        store
            .put_setting(format!("k{i:05}"), "v".into())
            .await
            .unwrap();
    }
    assert!(is_limit(
        store.put_setting("extra".into(), "v".into()).await
    ));
    store
        .put_setting("k00000".into(), "again".into())
        .await
        .unwrap();
    assert_eq!(store.settings().await.unwrap().len(), MAX_SETTINGS);

    for i in 0..MAX_SESSIONS {
        store
            .put_session(session(&format!("s{i:05}")))
            .await
            .unwrap();
    }
    assert!(is_limit(store.put_session(session("extra")).await));
    store.put_session(session("s00000")).await.unwrap();
    assert!(store.delete_session("s00001".into()).await.unwrap());
    store.put_session(session("extra")).await.unwrap();

    for i in 0..MAX_SEEN_MARKS {
        store.note_seen(format!("s{i:05}"), 1).await.unwrap();
    }
    assert!(is_limit(store.note_seen("extra".into(), 1).await.map(drop)));
    assert_eq!(store.note_seen("s00000".into(), 7).await.unwrap(), 7);

    for i in 0..MAX_MAPPINGS {
        store
            .put_mapping(format!("s{i:05}"), "p".into())
            .await
            .unwrap();
    }
    assert!(is_limit(
        store.put_mapping("extra".into(), "p".into()).await
    ));
    store
        .put_mapping("s00000".into(), "q".into())
        .await
        .unwrap();

    let entry = InventoryCacheRecord {
        payload: "{}".into(),
        fetched_ms: 1,
    };
    for i in 0..MAX_INVENTORY_HOSTS {
        store
            .put_inventory(format!("h{i:05}"), entry.clone())
            .await
            .unwrap();
    }
    assert!(is_limit(
        store.put_inventory("extra".into(), entry.clone()).await
    ));
    store.put_inventory("h00000".into(), entry).await.unwrap();
}

/// # Panics
/// When the store breaks the contract.
pub async fn empty_keys_are_refused(store: Arc<dyn StateStore>) {
    assert!(matches!(
        store.put_workspace(workspace("", 0)).await,
        Err(StateError::Invalid { .. })
    ));
    for blank in [" ", "\t\n", "a\0b"] {
        assert!(
            matches!(
                store.put_workspace(workspace(blank, 0)).await,
                Err(StateError::Invalid { .. })
            ),
            "{blank:?}"
        );
        assert!(matches!(
            store.put_setting(blank.into(), "v".into()).await,
            Err(StateError::Invalid { .. })
        ));
    }
    assert!(matches!(
        store.put_setting(String::new(), "v".into()).await,
        Err(StateError::Invalid { .. })
    ));
    assert!(matches!(
        store.put_mapping("s".into(), String::new()).await,
        Err(StateError::Invalid { .. })
    ));
    let long = "x".repeat(super::MAX_ID_BYTES + 1);
    assert!(matches!(
        store.put_session(session(&long)).await,
        Err(StateError::Limit { .. })
    ));
    assert!(store.workspaces().await.unwrap().is_empty());
}

/// A key given to a read or a delete is length-checked, so no call carries an
/// unbounded string. A key nothing was stored under is `None`, not an error.
///
/// # Panics
/// When the store breaks the contract.
pub async fn oversized_lookup_keys_are_refused(store: Arc<dyn StateStore>) {
    let long = || "k".repeat(super::MAX_ID_BYTES + 1);
    let limit =
        |r: Result<(), StateError>| assert!(matches!(r, Err(StateError::Limit { .. })), "{r:?}");
    limit(store.tabs(long()).await.map(drop));
    limit(store.delete_workspace(long()).await.map(drop));
    limit(store.delete_tab(long()).await.map(drop));
    limit(store.pane_tree(long()).await.map(drop));
    limit(store.setting(long()).await.map(drop));
    limit(store.delete_setting(long()).await.map(drop));
    limit(store.session(long()).await.map(drop));
    limit(store.delete_session(long()).await.map(drop));
    limit(store.seen(long()).await.map(drop));
    limit(store.forget_seen(long()).await.map(drop));
    limit(store.mapping(long()).await.map(drop));
    limit(store.delete_mapping(long()).await.map(drop));
    limit(store.inventory(long()).await.map(drop));
    limit(store.delete_inventory(long()).await.map(drop));
    limit(store.recents(long()).await.map(drop));
    let longest = "k".repeat(super::MAX_ID_BYTES);
    assert_eq!(store.setting(longest.clone()).await.unwrap(), None);
    assert!(!store.delete_setting(longest).await.unwrap());
}

/// Futures made in an order apply in that order, whichever is awaited first.
///
/// # Panics
/// When the store breaks the contract.
pub async fn writes_apply_in_the_order_they_were_made(store: Arc<dyn StateStore>) {
    let first = store.put_setting("k".into(), "1".into());
    let second = store.put_setting("k".into(), "2".into());
    let third = store.put_setting("k".into(), "3".into());
    let (third, second, first) = tokio::join!(third, second, first);
    third.unwrap();
    second.unwrap();
    first.unwrap();
    assert_eq!(
        store.setting("k".into()).await.unwrap().as_deref(),
        Some("3")
    );

    let read_before = store.setting("k".into());
    let write = store.put_setting("k".into(), "4".into());
    let (w, r) = tokio::join!(write, read_before);
    w.unwrap();
    assert_eq!(
        r.unwrap().as_deref(),
        Some("3"),
        "a read made first sees the old value"
    );
}

/// Tasks on other threads write at once; every write lands and a
/// read-modify-write step loses nothing.
///
/// # Panics
/// When the store breaks the contract.
pub async fn concurrent_tasks_lose_no_update(store: Arc<dyn StateStore>) {
    store.put_workspace(workspace("w1", 0)).await.unwrap();
    let mut tasks = Vec::new();
    for i in 0..32_u64 {
        let store = Arc::clone(&store);
        tasks.push(tokio::spawn(async move {
            store.put_tab(tab(&format!("t{i}"), "w1", 0)).await.unwrap();
            store.note_seen("s".into(), i * 3 % 32).await.unwrap();
            store
                .push_recent(recent("host", &format!("h{i}"), i64::try_from(i).unwrap()))
                .await
                .unwrap();
            store
                .put_setting(format!("k{i}"), format!("v{i}"))
                .await
                .unwrap();
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    assert_eq!(store.tabs("w1".into()).await.unwrap().len(), 32);
    assert_eq!(store.seen("s".into()).await.unwrap(), Some(31));
    assert_eq!(store.recents("host".into()).await.unwrap().len(), 32);
    let settings = store.settings().await.unwrap();
    assert_eq!(settings.len(), 32);
    assert!(settings.iter().all(|(k, v)| k[1..] == v[1..]));
}

/// # Panics
/// When the store breaks the contract.
pub async fn make_durable_returns_after_earlier_writes(store: Arc<dyn StateStore>) {
    // Calls queued in order; the barrier comes after the writes it covers.
    let put = store.put_setting("zoom".into(), "110".into());
    let barrier = store.make_durable();
    put.await.unwrap();
    barrier.await.unwrap();
    assert_eq!(
        store.setting("zoom".into()).await.unwrap().as_deref(),
        Some("110")
    );
    // A second barrier with nothing new to cover is fine.
    store.make_durable().await.unwrap();
}

fn install_run(id: &str, host: &str, phase: &str, started_ms: i64) -> InstallRunRecord {
    let ended = phase == "ended";
    InstallRunRecord {
        id: id.into(),
        host_id: host.into(),
        runtime: "tmux".into(),
        account: "deploy (uid 1000)".into(),
        argv: "[\"sudo\",\"-n\",\"true\"]".into(),
        argv_digest: "d".repeat(64),
        binding: Some("b1".into()),
        root: true,
        started_ms,
        ended_ms: ended.then_some(started_ms + 5),
        phase: phase.into(),
        outcome: ended.then(|| "interrupted".to_owned()),
        why: None,
        inherits_since_ms: None,
        endpoint: "ops@web.example:22".into(),
        programs: "apt|apt-get|dpkg|/usr/bin/apt-get".into(),
        recovery: "sudo=/usr/bin/sudo|sh=/usr/bin/dash|ps=/usr/bin/ps|awk=/usr/bin/mawk|id=/usr/bin/id|sleep=/usr/bin/sleep".into(),
        step_token: String::new(),
        step_sent_ms: None,
        dispatched_ms: None,
    }
}

/// # Panics
/// When the store breaks the contract.
async fn install_run_rewrite_keeps_place(store: &Arc<dyn StateStore>) {
    // A rewrite of a row keeps its place.
    store
        .put_install_run(install_run("b", "h1", "held", 20))
        .await
        .unwrap();
    let open = store.open_install_runs().await.unwrap();
    assert_eq!(
        open.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
        ["b", "a"]
    );
    store
        .put_install_run(install_run("b", "h1", "running", 20))
        .await
        .unwrap();
}

/// # Panics
/// When the store breaks the contract.
pub async fn install_runs_round_trip_and_keep_open_rows(store: Arc<dyn StateStore>) {
    // Only runs that are not ended are read back, with every field, in the order they were first
    // written: never the order of their clocks, which can move backward between runs.
    store
        .put_install_run(install_run("b", "h1", "running", 20))
        .await
        .unwrap();
    store
        .put_install_run(install_run("a", "h2", "held", 10))
        .await
        .unwrap();
    store
        .put_install_run(install_run("c", "h1", "ended", 5))
        .await
        .unwrap();
    let open = store.open_install_runs().await.unwrap();
    assert_eq!(
        open,
        vec![
            install_run("b", "h1", "running", 20),
            install_run("a", "h2", "held", 10)
        ]
    );
    install_run_rewrite_keeps_place(&store).await;
    // A run moves from running to ended by the same id, and then is no longer open.
    store
        .put_install_run(install_run("b", "h1", "ended", 20))
        .await
        .unwrap();
    assert_eq!(store.open_install_runs().await.unwrap().len(), 1);
    // A row that breaks the rules is refused and changes nothing.
    let mut bad = install_run("z", "h1", "running", 30);
    bad.outcome = Some("failed".into());
    assert!(store.put_install_run(bad).await.is_err());
    let mut bad = install_run("z", "h1", "weird", 30);
    bad.phase = "weird".into();
    assert!(store.put_install_run(bad).await.is_err());
    assert_eq!(store.open_install_runs().await.unwrap().len(), 1);
    // A held run whose installer is gone carries its outcome and reason and stays open; the
    // outcome without the reason, or the reason without the outcome, is refused.
    let mut waiting = install_run("w", "h2", "held", 15);
    waiting.outcome = Some("interrupted".into());
    waiting.ended_ms = Some(16);
    waiting.why = Some("cancelled".into());
    store.put_install_run(waiting.clone()).await.unwrap();
    assert!(store.open_install_runs().await.unwrap().contains(&waiting));
    let mut no_reason = waiting.clone();
    no_reason.id = "w2".into();
    no_reason.why = None;
    assert!(store.put_install_run(no_reason).await.is_err());
    let mut reason_only = install_run("w3", "h2", "held", 15);
    reason_only.why = Some("cancelled".into());
    assert!(store.put_install_run(reason_only).await.is_err());
    store
        .put_install_run(install_run("w", "h2", "ended", 15))
        .await
        .unwrap();
    // Several runs are written together or not at all.
    let both = vec![
        install_run("p1", "h9", "running", 40),
        install_run("p2", "h9", "ended", 30),
    ];
    store.put_install_runs(both).await.unwrap();
    assert!(
        store
            .open_install_runs()
            .await
            .unwrap()
            .iter()
            .any(|r| r.id == "p1")
    );
    let mut bad = install_run("p4", "h9", "running", 50);
    bad.phase = "weird".into();
    let refused = vec![install_run("p3", "h9", "running", 45), bad];
    assert!(store.put_install_runs(refused).await.is_err());
    assert!(
        !store
            .open_install_runs()
            .await
            .unwrap()
            .iter()
            .any(|r| r.id == "p3")
    );
    store.delete_install_runs("h9".into()).await.unwrap();
    // Deleting a host removes its rows, and only its rows.
    assert_eq!(store.delete_install_runs("h1".into()).await.unwrap(), 2);
    assert_eq!(store.open_install_runs().await.unwrap().len(), 1);
    // Over the cap the oldest ended rows go, and an open row stays.
    for n in 0..=MAX_INSTALL_RUNS {
        let id = format!("e{n:04}");
        store
            .put_install_run(install_run(
                &id,
                "h3",
                "ended",
                100 + i64::try_from(n).unwrap(),
            ))
            .await
            .unwrap();
    }
    assert_eq!(store.open_install_runs().await.unwrap().len(), 1);
    assert_eq!(
        store.delete_install_runs("h3".into()).await.unwrap(),
        MAX_INSTALL_RUNS - 1
    );
}
