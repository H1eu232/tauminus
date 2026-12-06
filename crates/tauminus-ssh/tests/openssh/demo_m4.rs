// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The M4 demo over an SSH connection to an independently started tmux.
use super::*;
use tauminus_app::inventory::{Reason, ScanFacts, SessionScanner};
use tauminus_app::ports::{BoxFuture, ExecRequest, HostExec};
use tauminus_app::workspaces::Workspaces;
use tauminus_app::{AttachedHow, Change, LiveKey, Login, LoginSource, TmuxError};
use tauminus_domain::workspace::{PaneLaunch, PaneTree, SavedTab, TabKind, WorkspaceDoc};
use tauminus_domain::{
    HostId, HostRef, Label, OsFamily, Placement, ProjectId, ProjectList, ProjectOrigin,
};
use tauminus_domain::{RuntimeId, RuntimeInstance, SessionKey};
use tauminus_runtime::TmuxScanner;
use tauminus_store::{JsonPaneTrees, state::SqliteStateStore};

fn workspace(path: &std::path::Path) -> Workspaces {
    let opened = SqliteStateStore::open(path).unwrap();
    assert!(opened.notice.is_none());
    // Quit must flush the pending save before the debounce expires.
    Workspaces::with_delay(
        Arc::new(opened.store),
        Arc::new(JsonPaneTrees),
        None,
        Duration::from_secs(60),
    )
}

async fn save_and_quit(
    path: std::path::PathBuf,
    attached: tauminus_app::Attached,
    project: ProjectId,
) {
    let key = attached.key;
    let witness = attached.witness;
    let HostRef::Saved(host) = &key.host else {
        panic!("expected remote host")
    };
    let tab = SavedTab {
        id: "build-tab".into(),
        title: "build".into(),
        host: key.host.clone(),
        project,
        kind: TabKind::Terminal,
        folder: None,
        tree: PaneTree::Pane(PaneLaunch::Session {
            host: host.to_string(),
            instance: key.instance.to_string(),
            runtime_id: key.runtime_id.to_string(),
            witness,
            detached: false,
        }),
    };
    // Destroy the writer runtime too: its sleeping autosave task holds the SQLite handle.
    tokio::task::spawn_blocking(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let workspaces = workspace(&path);
                workspaces
                    .save(WorkspaceDoc {
                        active_tab: Some(tab.id.clone()),
                        tabs: vec![tab],
                        selections: vec![],
                    })
                    .unwrap();
                workspaces.flush().await.unwrap();
            });
    })
    .await
    .unwrap();
}

async fn load_session(path: &std::path::Path) -> (SessionKey, u64) {
    let saved = workspace(path).load().await.unwrap();
    let [tab] = saved.doc.tabs.as_slice() else {
        panic!("expected one saved tab: {:?}", saved.doc)
    };
    assert_eq!(Some(tab.id.as_str()), saved.doc.active_tab.as_deref());
    let PaneTree::Pane(PaneLaunch::Session {
        host,
        instance,
        runtime_id,
        witness,
        detached: false,
    }) = &tab.tree
    else {
        panic!("expected attached session: {:?}", tab.tree)
    };
    let host = HostRef::Saved(HostId::parse(host).unwrap());
    assert_eq!(tab.host, host);
    (
        SessionKey::new(
            host,
            RuntimeInstance::parse(instance).unwrap(),
            RuntimeId::parse(runtime_id).unwrap(),
        ),
        *witness,
    )
}

async fn attach_and_detach(rig: &AttachRig, key: &SessionKey, witness: u64) {
    let attached = rig.attach(key, witness, Collect::default()).await.unwrap();
    let AttachedHow::Control(client) = attached.how else {
        panic!("expected a control client")
    };
    assert!(matches!(
        rig.attach(key, witness, Collect::default()).await,
        Err(TmuxError::AlreadyOpen)
    ));
    rig.tmux.detach(client.control).unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while rig.tmux.is_open(key) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(rig.names().await, "build");
}

struct DemoLogin(Login);

impl LoginSource for DemoLogin {
    fn login<'a>(&'a self, _: &'a HostId) -> BoxFuture<'a, Result<Login, String>> {
        Box::pin(async { Ok(self.0.clone()) })
    }
    fn live_key<'a>(&'a self, _: &'a HostId) -> BoxFuture<'a, Result<LiveKey, String>> {
        Box::pin(async { Ok(LiveKey::of(&self.0)) })
    }
}

async fn scan(rig: &AttachRig) -> Result<ScanFacts, Reason> {
    let host = HostRef::Saved(rig.host.clone());
    let mut request = ExecRequest::new(TmuxScanner.argv(OsFamily::Posix).unwrap());
    request.live_only = true;
    let lease = rig.access.install_lease(&host).await.unwrap();
    let output = lease.run(&host, request).await.unwrap();
    TmuxScanner.parse(&host, OsFamily::Posix, &output)
}

async fn relaunch(rig: &mut AttachRig) {
    rig.connections = Arc::new(tauminus_app::Connections::new(Arc::new(
        rig.client.connector.clone(),
    )));
    rig.sessions = Arc::new(tauminus_app::SessionManager::new(
        tauminus_app::SessionConfig::default(),
    ));
    rig.tmux = tauminus_app::TmuxSessions::new(Arc::clone(&rig.sessions));
    rig.access = tauminus_app::SshHosts::new(
        Arc::new(DemoLogin(rig.login.clone())),
        Arc::clone(&rig.connections),
    );
    rig.access
        .connect(
            &HostRef::Saved(rig.host.clone()),
            prompter(&ScriptedPrompter::trust()),
        )
        .await
        .unwrap();
}

async fn unreadable_then_retry(rig: &AttachRig, key: &SessionKey) {
    // ENOTDIR prevents reading tmux even when the test runs as root.
    let sockets = &rig.isolated.sockets;
    let held = sockets.with_extension("live");
    std::fs::rename(sockets, &held).unwrap();
    std::fs::write(sockets, b"not a socket directory").unwrap();
    let failed = scan(rig).await;
    std::fs::remove_file(sockets).unwrap();
    std::fs::rename(&held, sockets).unwrap();
    assert_eq!(failed, Err(Reason::RuntimeFailed));
    assert_eq!(scan(rig).await.unwrap().sessions[0].session.key, *key);
}

#[tokio::test]
async fn demo_m4_manually_started_session_survives_detach_and_relaunch() {
    let Some(sshd) = sshd_binary() else { return };
    let Some(program) = which("tmux") else {
        assert!(
            std::env::var_os("CI").is_none() || !cfg!(target_os = "linux"),
            "CI needs tmux"
        );
        return;
    };
    let mut rig =
        AttachRig::with_sshd_config(&sshd, &program, vec!["Subsystem sftp internal-sftp".into()]);
    let directory = rig.scratch.join("demo project");
    std::fs::create_dir(&directory).unwrap();
    let id = ProjectId::parse("demo").unwrap();
    let mut projects = ProjectList::default();
    projects
        .add(
            id.clone(),
            HostRef::Saved(rig.host.clone()),
            HostPath::parse(OsFamily::Posix, directory.to_str().unwrap()).unwrap(),
            Label::parse("demo").unwrap(),
            ProjectOrigin::Manual,
        )
        .unwrap();
    rig.isolated
        .run(&[
            "new-session",
            "-d",
            "-s",
            "build",
            "-c",
            directory.to_str().unwrap(),
        ])
        .await;
    relaunch(&mut rig).await;
    let facts = scan(&rig).await.unwrap();
    let [record] = facts.sessions.as_slice() else {
        panic!("expected one session: {facts:?}")
    };
    assert_eq!(record.session.name, "build");
    assert_eq!(
        tauminus_domain::place(
            &record.session,
            &projects,
            &std::collections::BTreeMap::new()
        ),
        Placement::Project {
            id: id.clone(),
            confirmed: false
        }
    );
    let key = &record.session.key;
    let witness = record.witness;
    assert_eq!(rig.identity("build").await, Some((key.clone(), witness)));
    attach_and_detach(&rig, key, witness).await;
    let store_path = rig.scratch.join("state");
    std::fs::create_dir(&store_path).unwrap();
    let reopened = rig.attach(key, witness, Collect::default()).await.unwrap();
    let AttachedHow::Control(client) = &reopened.how else {
        panic!("expected a control client")
    };
    let control = client.control;
    save_and_quit(store_path.clone(), reopened, id).await;
    rig.tmux.detach(control).unwrap();
    relaunch(&mut rig).await;
    let (loaded_key, loaded_witness) = load_session(&store_path).await;
    attach_and_detach(&rig, &loaded_key, loaded_witness).await;
    unreadable_then_retry(&rig, &loaded_key).await;
    rig.isolated.kill().await;
    // tmux reports creation in whole seconds on this loopback host.
    tokio::time::timeout(Duration::from_secs(3), async {
        while std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            <= loaded_witness
        {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    rig.start("build").await;
    let (replacement, replacement_witness) = rig.identity("build").await.unwrap();
    assert_eq!(replacement.runtime_id, loaded_key.runtime_id);
    assert_ne!(replacement.instance, loaded_key.instance);
    assert!(replacement_witness > loaded_witness);
    assert!(matches!(
        rig.attach(&loaded_key, loaded_witness, Collect::default())
            .await,
        Err(TmuxError::Changed(Change::InstanceChanged))
    ));
    assert_eq!(rig.names().await, "build");
    assert_eq!(scan(&rig).await.unwrap().sessions[0].attached, 0);
    attach_and_detach(&rig, &replacement, replacement_witness).await;
    assert_eq!(
        load_session(&store_path).await,
        (loaded_key, loaded_witness)
    );
}
