// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;
use crate::ipc_tests::{app_with_builder, call};
use serde_json::json;
use std::sync::atomic::AtomicUsize;
use tauminus_app::ports::{
    BoxFuture, ConnectError, Credentials, ForwardHandle, HostStore, ProjectFs, Prompter,
    ScriptOutcome, SftpPort, SshConnection, SshConnector, TerminalStream, TunnelError,
};
use tauminus_domain::{
    Forward, Host, HostId, HostName, Inventory, Label, SessionOptions, SshTarget, TerminalSize,
};

#[derive(Default)]
struct OneSlot {
    logins: AtomicUsize,
    opens: Arc<AtomicUsize>,
}

impl SshConnector for OneSlot {
    fn connection<'a>(
        &'a self,
        _: &'a SshTarget,
        _: Arc<dyn Prompter>,
        _: Arc<Credentials>,
        _: bool,
    ) -> BoxFuture<'a, Result<Arc<dyn SshConnection>, ConnectError>> {
        self.logins.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {
            Ok(Arc::new(SingleSubsystem(self.opens.clone())) as Arc<dyn SshConnection>)
        })
    }
    fn run_script<'a>(
        &'a self,
        _: &'a SshTarget,
        _: Arc<dyn Prompter>,
        _: Arc<Credentials>,
        _: &'a str,
    ) -> BoxFuture<'a, Result<ScriptOutcome, ConnectError>> {
        panic!("unexpected script")
    }
}

struct SingleSubsystem(Arc<AtomicUsize>);

impl SshConnection for SingleSubsystem {
    fn open_project_fs(&self) -> BoxFuture<'_, Result<Arc<dyn ProjectFs>, ConnectError>> {
        let attempt = self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            if attempt != 0 {
                return Err(ConnectError::Protocol(
                    "server limits sessions to one".into(),
                ));
            }
            Ok(Arc::new(LocalProjectFs::new()) as Arc<dyn ProjectFs>)
        })
    }
    fn open_shell<'a>(
        &'a self,
        _: TerminalSize,
        _: &'a SessionOptions,
    ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>> {
        panic!("unexpected shell")
    }
    fn open_control<'a>(
        &'a self,
        _: &'a str,
    ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>> {
        panic!("unexpected control channel")
    }
    fn start_forward<'a>(
        &'a self,
        _: &'a Forward,
    ) -> BoxFuture<'a, Result<ForwardHandle, TunnelError>> {
        panic!("unexpected forward")
    }
    fn open_sftp(&self) -> BoxFuture<'_, Result<Arc<dyn SftpPort>, ConnectError>> {
        panic!("unexpected transfer")
    }
    fn is_open(&self) -> bool {
        true
    }
    fn closed(&self) -> BoxFuture<'_, ()> {
        Box::pin(std::future::pending())
    }
}

#[test]
fn saved_preview_commands_share_files_single_subsystem() {
    let connector = Arc::new(OneSlot::default());
    let (app, _scratch) = app_with_builder(
        "single-subsystem-preview",
        |config| {
            let root = config.join("work");
            std::fs::create_dir_all(&root).unwrap();
            std::fs::write(root.join("small"), b"hello").unwrap();
            std::fs::write(root.join("large"), vec![b'z'; 11 * 1024 * 1024]).unwrap();
            let mut hosts = Inventory::default();
            hosts
                .put_host(Host::new(
                    HostId::parse("saved").unwrap(),
                    Label::parse("Saved").unwrap(),
                    HostName::parse("test.invalid").unwrap(),
                ))
                .unwrap();
            let store = tauminus_store::JsonHostStore::new(config.join("hosts.json"));
            tauri::async_runtime::block_on(async {
                let (_, version) = store.load().await.unwrap();
                store.save(&hosts, version).await.unwrap();
            });
            std::fs::write(
                config.join("projects.json"),
                serde_json::to_vec(&json!({
            "version": 1, "projects": [{"id":"work", "name":"work", "path":root, "host":"saved",
            "origin":{"kind":"manual"}, "order":0}]}))
                .unwrap(),
            )
            .unwrap();
        },
        tauri::test::mock_builder().manage(connector.clone() as Arc<dyn SshConnector>),
    );
    let listing = call(&app, "fs_list", json!({"projectId":"work", "path":""})).unwrap();
    assert_eq!(listing["entries"].as_array().unwrap().len(), 2);
    let context = call(&app, "inspector_context", json!({"projectId":"work"})).unwrap();
    let scope = InspectorReadScope {
        host: Some("saved".into()),
        root: fs::resolve_scope(&app.state::<ProjectsState>(), "work")
            .unwrap()
            .root
            .as_str()
            .into(),
        context: context.as_str().unwrap().into(),
    };
    let scope_json = serde_json::to_value(&scope).unwrap();
    // The saved host's files are this machine's, through the one subsystem.
    let root = PathBuf::from(&scope.root);
    tauri::async_runtime::block_on(async {
        reject_stale_mutations(app.handle(), &scope).await;
        let (channel, bytes) = preview_bytes();
        let read = inspector_read(
            "work".into(),
            scope.clone(),
            "small".into(),
            channel,
            app.handle().clone(),
        )
        .await
        .unwrap();
        assert!(matches!(read, fs::FsReadView::Text { .. }));
        assert_eq!(*bytes.lock().unwrap(), b"hello");
        let (channel, bytes) = preview_bytes();
        let read = inspector_read(
            "work".into(),
            scope.clone(),
            "large".into(),
            channel,
            app.handle().clone(),
        )
        .await
        .unwrap();
        assert!(matches!(read, fs::FsReadView::ReadOnlyRange { .. }));
        assert!(bytes.lock().unwrap().is_empty());
        let (channel, bytes) = preview_bytes();
        inspector_read_range(
            "work".into(),
            scope,
            "large".into(),
            InspectorRange {
                offset: 1.0,
                length: 3.0,
            },
            channel,
            app.handle().clone(),
        )
        .await
        .unwrap();
        assert_eq!(*bytes.lock().unwrap(), b"zzz");
    });
    // A save from the editor goes over the same file subsystem the reads used.
    save_small(&app, &scope_json, &root);
    assert_eq!(connector.opens.load(Ordering::SeqCst), 1);
    assert_eq!(connector.logins.load(Ordering::SeqCst), 1);
}

/// Saves `small`, which held `hello`, as `edited`.
fn save_small(
    app: &tauri::App<tauri::test::MockRuntime>,
    scope_json: &serde_json::Value,
    root: &std::path::Path,
) {
    let saved = crate::ipc_tests::call_raw_write(
        app,
        "inspector_write",
        &json!({
            "projectId": "work",
            "scope": scope_json,
            "path": "small",
            "expected": {
                "kind": "baseline",
                "size": 5,
                "modified": null,
                "sha256": "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
            }
        }),
        tauri::ipc::InvokeBody::Raw(b"edited".to_vec()),
    )
    .unwrap();
    assert_eq!(saved["kind"], "saved", "{saved}");
    assert_eq!(saved["bytesWritten"], json!(6.0));
    assert_eq!(std::fs::read(root.join("small")).unwrap(), b"edited");
}

async fn reject_stale_mutations<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    scope: &InspectorReadScope,
) {
    for stale in [
        InspectorReadScope {
            root: "/changed".into(),
            ..scope.clone()
        },
        InspectorReadScope {
            host: None,
            ..scope.clone()
        },
        InspectorReadScope {
            context: "obsolete".into(),
            ..scope.clone()
        },
    ] {
        let error = inspector_mutate(
            "work".into(),
            stale,
            InspectorAction::Create {
                path: "unintended".into(),
                entry: fs::CreateKindSpec::File,
            },
            app.clone(),
        )
        .await
        .unwrap_err();
        assert!(error.message.contains("scope changed"));
    }
}
