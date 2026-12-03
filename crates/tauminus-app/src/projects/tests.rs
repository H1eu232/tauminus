// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::BTreeMap;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use tauminus_domain::{Host, HostName, Inventory, OsFamily};

use crate::ports::{BoxFuture, ExecError, ExecOutput, HostStore, SubFolder};

use super::*;

#[derive(Default)]
struct MemoryProjects {
    saved: StdMutex<Option<ProjectList>>,
    saves: AtomicUsize,
    fail: AtomicBool,
    /// The next save reports that another window changed the file.
    conflict: AtomicBool,
    /// What another window left behind, loaded after a conflict.
    other: StdMutex<Option<ProjectList>>,
    next: AtomicUsize,
    /// A save waits for `release` once `block` is set; `entered` says it did.
    block: AtomicBool,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

impl ProjectStore for MemoryProjects {
    fn load(&self) -> BoxFuture<'_, Result<ProjectList, StoreError>> {
        let list = self
            .other
            .lock()
            .unwrap()
            .take()
            .or_else(|| self.saved.lock().unwrap().clone())
            .unwrap_or_default();
        Box::pin(async move { Ok(list) })
    }

    fn save<'a>(&'a self, projects: &'a ProjectList) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            // A real save waits on two fsyncs; others run meanwhile.
            tokio::task::yield_now().await;
            if self.block.load(Ordering::Relaxed) {
                self.entered.notify_one();
                self.release.notified().await;
            }
            if self.fail.load(Ordering::Relaxed) {
                return Err(StoreError::Io(std::io::Error::other("disk full")));
            }
            if self.conflict.swap(false, Ordering::Relaxed) {
                return Err(StoreError::Conflict);
            }
            self.saves.fetch_add(1, Ordering::Relaxed);
            *self.saved.lock().unwrap() = Some(projects.clone());
            Ok(())
        })
    }

    fn new_id(&self) -> String {
        format!("p{}", self.next.fetch_add(1, Ordering::Relaxed))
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

/// Folders per host, as a map from the normalised path text. A path not in
/// the map is missing. The family is per host too.
#[derive(Default)]
struct FakeFolders {
    folders: StdMutex<BTreeMap<(HostRef, String), Result<(), FolderProblem>>>,
    windows: StdMutex<Vec<HostRef>>,
    scans: StdMutex<BTreeMap<(HostRef, String), Result<FolderScan, FolderProblem>>>,
    probes: AtomicUsize,
}

impl FakeFolders {
    fn set(&self, host: &HostRef, path: &str, state: Result<(), FolderProblem>) {
        self.folders
            .lock()
            .unwrap()
            .insert((host.clone(), path.to_owned()), state);
    }

    fn remove(&self, host: &HostRef, path: &str) {
        self.folders
            .lock()
            .unwrap()
            .remove(&(host.clone(), path.to_owned()));
    }
}

impl HostFolders for FakeFolders {
    fn family<'a>(&'a self, host: &'a HostRef) -> BoxFuture<'a, Result<OsFamily, FolderProblem>> {
        let family = if self.windows.lock().unwrap().contains(host) {
            OsFamily::Windows
        } else {
            OsFamily::Posix
        };
        Box::pin(async move { Ok(family) })
    }

    fn probe<'a>(
        &'a self,
        host: &'a HostRef,
        path: &'a HostPath,
    ) -> BoxFuture<'a, Result<(), FolderProblem>> {
        self.probes.fetch_add(1, Ordering::Relaxed);
        let found = self
            .folders
            .lock()
            .unwrap()
            .get(&(host.clone(), path.as_str().to_owned()))
            .cloned()
            .unwrap_or(Err(FolderProblem::Missing));
        Box::pin(async move { found })
    }

    fn home<'a>(&'a self, host: &'a HostRef) -> BoxFuture<'a, Result<HostPath, FolderProblem>> {
        let windows = self.windows.lock().unwrap().contains(host);
        Box::pin(async move {
            Ok(if windows {
                HostPath::parse(OsFamily::Windows, r"C:\Users\me").unwrap()
            } else {
                HostPath::parse(OsFamily::Posix, "/home/me").unwrap()
            })
        })
    }

    fn list<'a>(
        &'a self,
        host: &'a HostRef,
        path: &'a HostPath,
    ) -> BoxFuture<'a, Result<FolderScan, FolderProblem>> {
        let found = self
            .scans
            .lock()
            .unwrap()
            .get(&(host.clone(), path.as_str().to_owned()))
            .cloned()
            .unwrap_or(Err(FolderProblem::Missing));
        Box::pin(async move { found })
    }
}

/// Answers by argv suffix and records every call.
#[derive(Default)]
struct FakeExec {
    calls: StdMutex<Vec<(HostRef, ExecRequest)>>,
    /// Keyed by the git subcommand (the argument after `-C <path>`).
    answers: StdMutex<BTreeMap<String, Result<ExecOutput, ExecError>>>,
    /// Every call waits forever, as a stalled adapter would.
    hang: AtomicBool,
    /// Calls with one of these git subcommands wait forever.
    hang_on: StdMutex<Vec<String>>,
    active: AtomicUsize,
    /// Most calls in flight at once.
    max_overlap: AtomicUsize,
}

impl FakeExec {
    fn answer(&self, subcommand: &str, answer: Result<ExecOutput, ExecError>) {
        self.answers
            .lock()
            .unwrap()
            .insert(subcommand.to_owned(), answer);
    }

    fn repo(&self, root: &str, branch: Option<&str>) {
        self.answer("rev-parse", Ok(ok(0, &format!("{root}\n"))));
        match branch {
            Some(b) => self.answer("symbolic-ref", Ok(ok(0, &format!("{b}\n")))),
            None => self.answer("symbolic-ref", Ok(ok(1, ""))),
        }
    }

    fn count(&self) -> usize {
        self.calls.lock().unwrap().len()
    }
}

fn ok(code: i32, out: &str) -> ExecOutput {
    ExecOutput {
        code: Some(code),
        stdout: out.as_bytes().to_vec(),
        truncated: false,
    }
}

impl HostExec for FakeExec {
    fn run<'a>(
        &'a self,
        host: &'a HostRef,
        request: ExecRequest,
    ) -> BoxFuture<'a, Result<ExecOutput, ExecError>> {
        let sub = request
            .argv
            .iter()
            .find(|a| *a == "rev-parse" || *a == "symbolic-ref" || *a == "get-url")
            .cloned()
            .unwrap_or_default();
        self.calls.lock().unwrap().push((host.clone(), request));
        let answer = self
            .answers
            .lock()
            .unwrap()
            .get(&sub)
            .cloned()
            .unwrap_or_else(|| Err(ExecError::Spawn("git: not found".into())));
        Box::pin(async move {
            if self.hang.load(Ordering::SeqCst) || self.hang_on.lock().unwrap().contains(&sub) {
                std::future::pending::<()>().await;
            }
            let now = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_overlap.fetch_max(now, Ordering::SeqCst);
            tokio::task::yield_now().await;
            self.active.fetch_sub(1, Ordering::SeqCst);
            answer
        })
    }
}

struct Rig {
    store: Arc<MemoryProjects>,
    folders: Arc<FakeFolders>,
    exec: Arc<FakeExec>,
    hosts: Arc<HostBook>,
    projects: Projects,
    web: HostRef,
}

async fn rig() -> Rig {
    let store = Arc::new(MemoryProjects::default());
    let folders = Arc::new(FakeFolders::default());
    let exec = Arc::new(FakeExec::default());
    let hosts = Arc::new(
        HostBook::open(Arc::new(MemoryHosts::default()))
            .await
            .unwrap(),
    );
    let id = HostId::parse("web").unwrap();
    let host = Host::new(
        id.clone(),
        Label::parse("web").unwrap(),
        HostName::parse("web.example.com").unwrap(),
    );
    hosts.edit(|i| i.put_host(host)).await.unwrap();
    let home = HostPath::parse(OsFamily::Posix, "/home/me").unwrap();
    let projects = Projects::open(
        Arc::clone(&store) as Arc<dyn ProjectStore>,
        Arc::clone(&folders) as Arc<dyn HostFolders>,
        Arc::clone(&exec) as Arc<dyn HostExec>,
        Arc::clone(&hosts),
        Some(home),
    )
    .await
    .unwrap();
    let web = HostRef::Saved(id);
    folders.set(&web, "/srv/api", Ok(()));
    folders.set(&web, "/srv/web", Ok(()));
    folders.set(&HostRef::Local, "/srv/api", Ok(()));
    folders.set(&HostRef::Local, "/home/me", Ok(()));
    Rig {
        store,
        folders,
        exec,
        hosts,
        projects,
        web,
    }
}

async fn add(rig: &Rig, host: &HostRef, path: &str) -> Result<AddedProject, ProjectsError> {
    rig.projects
        .add(host.clone(), path, None, ProjectOrigin::Manual)
        .await
}

#[tokio::test]
async fn sync_replacement_preserves_local_edits_and_skips_stale_or_unchanged_saves() {
    let r = rig().await;
    let synced = add(&r, &r.web, "/srv/api").await.unwrap().project;
    let local = add(&r, &HostRef::Local, "/srv/api").await.unwrap().project;
    let expected = [synced.clone()];
    let mut merged = synced;
    merged.name = Label::parse("Synced name").unwrap();
    r.projects.rename(&local.id, "Local edit").await.unwrap();

    let local_before = r.projects.snapshot();
    let revision = r.projects.changes();
    assert!(
        r.projects
            .replace_synced_if(&expected, vec![merged.clone()])
            .await
            .unwrap()
    );
    assert!(r.projects.snapshot().local().eq(local_before.local()));
    assert!(revision.has_changed().unwrap());
    let writes = r.store.saves.load(Ordering::Relaxed);
    assert!(
        !r.projects
            .replace_synced_if(&expected, Vec::new())
            .await
            .unwrap()
    );
    assert!(
        r.projects
            .replace_synced_if(std::slice::from_ref(&merged), vec![merged.clone()])
            .await
            .unwrap()
    );
    assert_eq!(r.store.saves.load(Ordering::Relaxed), writes);
}

#[tokio::test]
async fn an_added_project_is_saved_named_after_its_folder_and_listed_after_home() {
    let r = rig().await;
    let added = add(&r, &r.web, "/srv//api/").await.unwrap();
    assert_eq!(added.project.name.as_str(), "api");
    assert_eq!(added.project.path.as_str(), "/srv/api");
    assert_eq!(added.project.order, 0);
    assert_eq!(r.store.saves.load(Ordering::Relaxed), 1);
    let second = r
        .projects
        .add(
            r.web.clone(),
            "/srv/web",
            Some("  Site "),
            ProjectOrigin::herdr("work").unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(second.project.name.as_str(), "Site");
    assert_eq!(second.project.order, 1);
    let list = r.projects.list().await;
    let listed: Vec<_> = list.iter().map(|e| e.project.name.as_str()).collect();
    assert_eq!(listed, ["Home", "api", "Site"]);
    assert!(list.iter().all(|e| e.host_known));
    assert_eq!(
        r.store.saved.lock().unwrap().as_ref().unwrap().len(),
        2,
        "Home is not stored"
    );
}

#[tokio::test]
async fn adding_the_same_folder_twice_names_the_existing_project() {
    let r = rig().await;
    add(&r, &r.web, "/srv/api").await.unwrap();
    let probes = r.folders.probes.load(Ordering::Relaxed);
    let err = add(&r, &r.web, "/srv/./api/").await.unwrap_err();
    assert!(
        matches!(&err, ProjectsError::Project(ProjectError::Duplicate { name }) if name == "api"),
        "{err}"
    );
    assert_eq!(err.field(), Some("path"));
    assert!(err.to_string().contains("\"api\""));
    assert_eq!(
        r.folders.probes.load(Ordering::Relaxed),
        probes,
        "refused before the host is asked"
    );
    assert_eq!(r.projects.list().await.len(), 2);
}

#[tokio::test]
async fn the_same_repository_path_on_two_hosts_gives_two_projects() {
    let r = rig().await;
    add(&r, &r.web, "/srv/api").await.unwrap();
    add(&r, &HostRef::Local, "/srv/api").await.unwrap();
    let list = r.projects.list().await;
    // Home, the local project, then the saved host's.
    assert_eq!(list.len(), 3);
    assert_eq!(list[1].project.host, HostRef::Local);
    assert_eq!(list[2].project.host, r.web);
}

#[tokio::test]
async fn a_missing_or_unreadable_folder_is_a_field_error_and_nothing_is_saved() {
    let r = rig().await;
    let err = add(&r, &r.web, "/srv/gone").await.unwrap_err();
    assert!(matches!(err, ProjectsError::Folder(FolderProblem::Missing)));
    assert_eq!(err.field(), Some("path"));
    r.folders.set(
        &r.web,
        "/srv/secret",
        Err(FolderProblem::Unreadable("permission denied".into())),
    );
    let err = add(&r, &r.web, "/srv/secret").await.unwrap_err();
    assert_eq!(err.field(), Some("path"));
    assert!(err.to_string().contains("permission denied"), "{err}");
    r.folders
        .set(&r.web, "/srv/file", Err(FolderProblem::NotADirectory));
    assert!(matches!(
        add(&r, &r.web, "/srv/file").await,
        Err(ProjectsError::Folder(FolderProblem::NotADirectory))
    ));
    assert_eq!(r.store.saves.load(Ordering::Relaxed), 0);
    assert_eq!(
        r.exec.count(),
        0,
        "no git for a folder that failed the check"
    );
}

#[tokio::test]
async fn a_bad_path_or_name_is_a_field_error() {
    let r = rig().await;
    for bad in ["", "relative", "/a\0b"] {
        let err = add(&r, &r.web, bad).await.unwrap_err();
        assert_eq!(err.field(), Some("path"), "{bad:?}");
    }
    let err = r
        .projects
        .add(
            r.web.clone(),
            "/srv/api",
            Some("a\nb"),
            ProjectOrigin::Manual,
        )
        .await
        .unwrap_err();
    assert_eq!(err.field(), Some("name"));
    assert_eq!(r.folders.probes.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn windows_hosts_read_paths_by_their_family() {
    let r = rig().await;
    r.folders.windows.lock().unwrap().push(r.web.clone());
    r.folders.set(&r.web, r"C:\Work", Ok(()));
    let added = add(&r, &r.web, "c:/Work/").await.unwrap();
    assert_eq!(added.project.path.as_str(), r"C:\Work");
    assert_eq!(added.project.name.as_str(), "Work");
    let err = add(&r, &r.web, r"C:\WORK").await.unwrap_err();
    assert!(matches!(
        err,
        ProjectsError::Project(ProjectError::Duplicate { .. })
    ));
}

#[tokio::test]
async fn a_saved_host_that_does_not_exist_cannot_get_a_project() {
    let r = rig().await;
    let ghost = HostRef::Saved(HostId::parse("ghost").unwrap());
    r.folders.set(&ghost, "/srv/api", Ok(()));
    assert!(matches!(
        add(&r, &ghost, "/srv/api").await,
        Err(ProjectsError::NoSuchHost(_))
    ));
}

#[tokio::test]
async fn git_root_and_branch_are_read_through_the_host() {
    let r = rig().await;
    r.exec.repo("/srv/api", Some("main"));
    let added = add(&r, &r.web, "/srv/api").await.unwrap();
    let git = added.git.unwrap();
    assert_eq!(git.root.as_str(), "/srv/api");
    assert_eq!(git.branch.as_deref(), Some("main"));
    let calls = r.exec.calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].0, r.web);
    assert_eq!(
        calls[0].1.argv,
        [
            "git",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
            "--no-optional-locks",
            "-C",
            "/srv/api",
            "rev-parse",
            "--show-toplevel"
        ]
    );
    for (_, request) in calls.iter() {
        assert!(
            request
                .env
                .contains(&("GIT_TERMINAL_PROMPT".into(), "0".into()))
        );
        assert!(
            request
                .env
                .contains(&("GIT_OPTIONAL_LOCKS".into(), "0".into()))
        );
        for name in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_COMMON_DIR",
            "GIT_CONFIG*",
            "GIT_SSH_COMMAND",
            "GIT_EXTERNAL_DIFF",
        ] {
            assert!(request.env_remove.contains(&name.to_owned()), "{name}");
        }
    }
    assert!(git.confirmed);
    assert!(calls[0].1.max_output <= 16 * 1024);
    assert!(calls[0].1.timeout <= Duration::from_secs(15));
}

#[tokio::test]
async fn a_subfolder_reports_the_repository_root_and_a_detached_head_no_branch() {
    let r = rig().await;
    r.folders.set(&r.web, "/srv/api/src", Ok(()));
    r.exec.repo("/srv/api", None);
    let git = add(&r, &r.web, "/srv/api/src").await.unwrap().git.unwrap();
    assert_eq!(git.root.as_str(), "/srv/api");
    assert_eq!(git.branch, None);
}

#[tokio::test]
async fn a_folder_without_git_still_adds_and_works() {
    let r = rig().await;
    // Every way git can fail: not installed (the default answer), not a
    // repository, a timeout, truncated or garbage output, an unreachable
    // host.
    let cases: Vec<Result<ExecOutput, ExecError>> = vec![
        Err(ExecError::Spawn("git: not found".into())),
        Ok(ok(128, "fatal: not a git repository\n")),
        Err(ExecError::TimedOut),
        Err(ExecError::Unreachable("link down".into())),
        Ok(ExecOutput {
            code: Some(0),
            stdout: b"/srv/api\n".to_vec(),
            truncated: true,
        }),
        Ok(ok(0, "")),
        Ok(ok(0, "relative/root\n")),
        Ok(ok(0, "/srv/\u{1b}[31mx\n")),
    ];
    for (i, case) in cases.into_iter().enumerate() {
        let r2 = rig().await;
        r2.exec.answer("rev-parse", case);
        let added = add(&r2, &r2.web, "/srv/api").await.unwrap();
        assert_eq!(added.git, None, "case {i}");
        assert_eq!(r2.projects.list().await.len(), 2, "case {i}");
    }
    let added = add(&r, &r.web, "/srv/api").await.unwrap();
    assert_eq!(added.git, None);
    assert_eq!(r.projects.git_of(&added.project.id).await.unwrap(), None);
    assert!(
        r.projects
            .problem(&added.project.id)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn remove_runs_nothing_on_the_host_and_deletes_only_the_entry() {
    let r = rig().await;
    r.exec.repo("/srv/api", Some("main"));
    let a = add(&r, &r.web, "/srv/api").await.unwrap().project;
    let b = add(&r, &r.web, "/srv/web").await.unwrap().project;
    let calls = r.exec.count();
    let probes = r.folders.probes.load(Ordering::Relaxed);
    r.projects.remove(&a.id).await.unwrap();
    assert_eq!(r.exec.count(), calls, "no command ran on the host");
    assert_eq!(r.folders.probes.load(Ordering::Relaxed), probes);
    let list = r.projects.list().await;
    assert_eq!(list.len(), 2);
    assert_eq!(list[1].project.id, b.id);
    assert_eq!(list[1].project.order, 0, "order closes up");
    assert!(matches!(
        r.projects.remove(&a.id).await,
        Err(ProjectsError::Project(ProjectError::NoSuch(_)))
    ));
}

#[tokio::test]
async fn project_remove_on_home_is_refused_because_it_holds_this_computers_shells() {
    let r = rig().await;
    let refused = r.projects.remove(&ProjectId::home()).await.unwrap_err();
    assert_eq!(refused.to_string(), "Home holds This computer's shells");
    assert_eq!(r.store.saves.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn a_local_shell_starts_in_its_projects_folder_on_this_computer_only() {
    let r = rig().await;
    let home = r.projects.shell_folder(&ProjectId::home()).await.unwrap();
    assert_eq!(home.as_str(), "/home/me");
    let local = add(&r, &HostRef::Local, "/srv/api").await.unwrap().project;
    let folder = r.projects.shell_folder(&local.id).await.unwrap();
    assert_eq!(folder.as_str(), "/srv/api");
    let remote = add(&r, &r.web, "/srv/web").await.unwrap().project;
    assert!(matches!(
        r.projects.shell_folder(&remote.id).await,
        Err(ProjectsError::NotLocal(id)) if id == remote.id
    ));
    // A folder that is gone refuses the shell; it never opens elsewhere.
    r.folders.remove(&HostRef::Local, "/srv/api");
    assert!(matches!(
        r.projects.shell_folder(&local.id).await,
        Err(ProjectsError::Folder(FolderProblem::Missing))
    ));
    assert!(matches!(
        r.projects
            .shell_folder(&ProjectId::parse("gone").unwrap())
            .await,
        Err(ProjectsError::Project(ProjectError::NoSuch(_)))
    ));
}

#[tokio::test]
async fn home_cannot_be_removed_renamed_moved_or_repointed() {
    let r = rig().await;
    let home = ProjectId::home();
    let removed = r.projects.remove(&home).await;
    assert!(matches!(
        removed,
        Err(ProjectsError::Project(ProjectError::HomeRemove))
    ));
    for result in [
        r.projects.rename(&home, "x").await,
        r.projects.move_to(&home, 0).await,
        r.projects.set_path(&home, "/tmp").await.map(drop),
    ] {
        assert!(matches!(
            result,
            Err(ProjectsError::Project(ProjectError::Home))
        ));
    }
    assert_eq!(r.store.saves.load(Ordering::Relaxed), 0);
    // Home still reports on its folder.
    assert_eq!(r.projects.problem(&home).await.unwrap(), None);
    r.folders.remove(&HostRef::Local, "/home/me");
    assert_eq!(
        r.projects.problem(&home).await.unwrap(),
        Some(FolderProblem::Missing)
    );
}

#[tokio::test]
async fn home_stays_first_while_other_local_projects_reorder() {
    let r = rig().await;
    r.folders.set(&HostRef::Local, "/w/a", Ok(()));
    r.folders.set(&HostRef::Local, "/w/b", Ok(()));
    add(&r, &HostRef::Local, "/w/a").await.unwrap();
    let b = add(&r, &HostRef::Local, "/w/b").await.unwrap().project;
    r.projects.move_to(&b.id, 0).await.unwrap();
    let names: Vec<_> = r
        .projects
        .list()
        .await
        .iter()
        .map(|e| e.project.name.as_str().to_owned())
        .collect();
    assert_eq!(names, ["Home", "b", "a"]);
}

#[tokio::test]
async fn reorder_touches_only_the_projects_of_that_host() {
    let r = rig().await;
    let a = add(&r, &r.web, "/srv/api").await.unwrap().project;
    let b = add(&r, &r.web, "/srv/web").await.unwrap().project;
    let other = add(&r, &HostRef::Local, "/srv/api").await.unwrap().project;
    r.projects.move_to(&b.id, 0).await.unwrap();
    let list = r.projects.list().await;
    let on_web: Vec<_> = list
        .iter()
        .filter(|e| e.project.host == r.web)
        .map(|e| (e.project.id.clone(), e.project.order))
        .collect();
    assert_eq!(on_web, [(b.id.clone(), 0), (a.id.clone(), 1)]);
    let local = list.iter().find(|e| e.project.id == other.id).unwrap();
    assert_eq!(local.project.order, 0);
    assert!(matches!(
        r.projects.move_to(&a.id, 2).await,
        Err(ProjectsError::Project(ProjectError::Position { .. }))
    ));
}

#[tokio::test]
async fn rename_validates_and_saves() {
    let r = rig().await;
    let a = add(&r, &r.web, "/srv/api").await.unwrap().project;
    r.projects.rename(&a.id, "  Backend ").await.unwrap();
    assert_eq!(r.projects.list().await[1].project.name.as_str(), "Backend");
    let err = r.projects.rename(&a.id, "  ").await.unwrap_err();
    assert_eq!(err.field(), Some("name"));
    assert_eq!(
        r.store
            .saved
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .iter()
            .next()
            .unwrap()
            .name
            .as_str(),
        "Backend"
    );
}

#[tokio::test]
async fn a_project_whose_folder_is_gone_reports_the_cause_and_accepts_a_new_path() {
    let r = rig().await;
    let p = add(&r, &r.web, "/srv/api").await.unwrap().project;
    assert_eq!(r.projects.problem(&p.id).await.unwrap(), None);
    r.folders.remove(&r.web, "/srv/api");
    assert_eq!(
        r.projects.problem(&p.id).await.unwrap(),
        Some(FolderProblem::Missing)
    );
    r.folders.set(
        &r.web,
        "/srv/api",
        Err(FolderProblem::Unreadable("permission denied".into())),
    );
    assert!(matches!(
        r.projects.problem(&p.id).await.unwrap(),
        Some(FolderProblem::Unreadable(_))
    ));
    // The old path is still the project's until a new one passes the check.
    let err = r
        .projects
        .set_path(&p.id, "/srv/nowhere")
        .await
        .unwrap_err();
    assert!(matches!(err, ProjectsError::Folder(FolderProblem::Missing)));
    assert_eq!(r.projects.list().await[1].project.path.as_str(), "/srv/api");
    let moved = r.projects.set_path(&p.id, "/srv//web/").await.unwrap();
    assert_eq!(moved.path.as_str(), "/srv/web");
    assert_eq!(moved.id, p.id);
    assert_eq!(r.projects.problem(&p.id).await.unwrap(), None);
}

#[tokio::test]
async fn a_new_path_that_another_project_has_is_refused_by_name() {
    let r = rig().await;
    let a = add(&r, &r.web, "/srv/api").await.unwrap().project;
    add(&r, &r.web, "/srv/web").await.unwrap();
    let err = r.projects.set_path(&a.id, "/srv/web").await.unwrap_err();
    assert!(
        matches!(&err, ProjectsError::Project(ProjectError::Duplicate { name }) if name == "web")
    );
    // Its own path again passes without asking the host.
    let probes = r.folders.probes.load(Ordering::Relaxed);
    r.projects.set_path(&a.id, "/srv/api/").await.unwrap();
    assert_eq!(r.folders.probes.load(Ordering::Relaxed), probes);
}

#[tokio::test]
async fn a_project_whose_host_is_gone_stays_and_is_not_changed() {
    let r = rig().await;
    let p = add(&r, &r.web, "/srv/api").await.unwrap().project;
    let HostRef::Saved(id) = r.web.clone() else {
        unreachable!()
    };
    r.hosts
        .edit(|i| i.remove_host(&id).map(drop))
        .await
        .unwrap();
    let saves = r.store.saves.load(Ordering::Relaxed);
    let list = r.projects.list().await;
    assert_eq!(list.len(), 2);
    assert!(!list[1].host_known);
    assert_eq!(list[1].project, p);
    assert_eq!(
        r.store.saves.load(Ordering::Relaxed),
        saves,
        "nothing rewritten"
    );
    // It can still be renamed and removed by the user.
    r.projects.rename(&p.id, "kept").await.unwrap();
    assert_eq!(r.projects.list().await[1].project.name.as_str(), "kept");
}

#[tokio::test]
async fn a_failed_save_leaves_the_list_as_it_was() {
    let r = rig().await;
    add(&r, &r.web, "/srv/api").await.unwrap();
    r.store.fail.store(true, Ordering::Relaxed);
    let err = add(&r, &r.web, "/srv/web").await.unwrap_err();
    assert!(matches!(err, ProjectsError::Store(StoreError::Io(_))));
    assert_eq!(r.projects.list().await.len(), 2);
}

#[tokio::test]
async fn a_conflict_reloads_the_other_windows_list() {
    let r = rig().await;
    add(&r, &r.web, "/srv/api").await.unwrap();
    let mut theirs = r.store.saved.lock().unwrap().clone().unwrap();
    theirs
        .add(
            ProjectId::parse("theirs").unwrap(),
            r.web.clone(),
            HostPath::parse(OsFamily::Posix, "/srv/other").unwrap(),
            Label::parse("theirs").unwrap(),
            ProjectOrigin::Manual,
        )
        .unwrap();
    *r.store.other.lock().unwrap() = Some(theirs);
    r.store.conflict.store(true, Ordering::Relaxed);
    let changes = r.projects.changes();
    let err = add(&r, &r.web, "/srv/web").await.unwrap_err();
    assert!(matches!(err, ProjectsError::Store(StoreError::Conflict)));
    assert!(changes.has_changed().unwrap());
    let names: Vec<_> = r
        .projects
        .list()
        .await
        .iter()
        .map(|e| e.project.name.as_str().to_owned())
        .collect();
    assert_eq!(names, ["Home", "api", "theirs"]);
    // The next try builds on it.
    add(&r, &r.web, "/srv/web").await.unwrap();
    assert_eq!(r.projects.list().await.len(), 4);
}

#[tokio::test]
async fn concurrent_adds_of_one_folder_save_once() {
    let r = Arc::new(rig().await);
    let tasks: Vec<_> = (0..8)
        .map(|_| {
            let r = Arc::clone(&r);
            tokio::spawn(async move { add(&r, &r.web, "/srv/api").await.is_ok() })
        })
        .collect();
    let mut won = 0;
    for t in tasks {
        won += usize::from(t.await.unwrap());
    }
    assert_eq!(won, 1);
    assert_eq!(r.projects.list().await.len(), 2);
}

#[tokio::test]
async fn limits_come_back_as_typed_errors() {
    let r = rig().await;
    for i in 0..tauminus_domain::MAX_PROJECTS_PER_HOST {
        r.folders.set(&r.web, &format!("/p/{i}"), Ok(()));
        add(&r, &r.web, &format!("/p/{i}")).await.unwrap();
    }
    r.folders.set(&r.web, "/p/extra", Ok(()));
    assert!(matches!(
        add(&r, &r.web, "/p/extra").await,
        Err(ProjectsError::Project(ProjectError::TooManyOnHost))
    ));
    let long = format!("/{}", "a".repeat(tauminus_domain::MAX_PATH));
    assert_eq!(
        add(&r, &r.web, &long).await.unwrap_err().field(),
        Some("path")
    );
}

#[tokio::test]
async fn concurrent_changes_on_different_folders_all_survive() {
    let r = Arc::new(rig().await);
    for f in ["/w/a", "/w/b", "/w/c", "/w/d", "/w/e"] {
        r.folders.set(&r.web, f, Ok(()));
    }
    let a = add(&r, &r.web, "/w/a").await.unwrap().project;
    let b = add(&r, &r.web, "/w/b").await.unwrap().project;
    let c = add(&r, &r.web, "/w/c").await.unwrap().project;
    let (r1, r2, r3, r4) = (r.clone(), r.clone(), r.clone(), r.clone());
    let (a_id, c_id) = (a.id.clone(), c.id.clone());
    let (t1, t2, t3, t4) = tokio::join!(
        async move { add(&r1, &r1.web, "/w/d").await.map(drop) },
        async move { r2.projects.rename(&a_id, "renamed").await },
        async move { r3.projects.move_to(&c_id, 0).await },
        async move { add(&r4, &r4.web, "/w/e").await.map(drop) },
    );
    for t in [t1, t4] {
        t.unwrap();
    }
    t2.unwrap();
    t3.unwrap();
    let saved = r.store.saved.lock().unwrap().clone().unwrap();
    let list = r.projects.list().await;
    // Every change is in the list and in the file: none overwrote another.
    assert_eq!(list.len(), 1 + 5);
    assert_eq!(saved.len(), 5);
    assert_eq!(saved.get(&a.id).unwrap().name.as_str(), "renamed");
    assert_eq!(saved.get(&c.id).unwrap().order, 0);
    assert_eq!(saved.get(&b.id).unwrap().order, 2);
    assert!(
        saved
            .with_path(&r.web, &HostPath::parse(OsFamily::Posix, "/w/d").unwrap())
            .is_some()
    );
    assert!(
        saved
            .with_path(&r.web, &HostPath::parse(OsFamily::Posix, "/w/e").unwrap())
            .is_some()
    );
}

#[tokio::test]
async fn a_reader_does_not_wait_for_a_save_in_flight() {
    let r = Arc::new(rig().await);
    r.store.block.store(true, Ordering::Relaxed);
    let writer = {
        let r = r.clone();
        tokio::spawn(async move { add(&r, &r.web, "/srv/api").await.map(drop) })
    };
    r.store.entered.notified().await;
    // The save is stuck: the list answers with what was last saved.
    let during = tokio::time::timeout(Duration::from_secs(5), r.projects.list())
        .await
        .unwrap();
    assert_eq!(during.len(), 1, "only Home until the save finishes");
    r.store.block.store(false, Ordering::Relaxed);
    r.store.release.notify_one();
    writer.await.unwrap().unwrap();
    assert_eq!(r.projects.list().await.len(), 2);
}

#[tokio::test]
async fn a_twin_keeps_its_folder_and_cannot_take_anothers() {
    let r = rig().await;
    let a = add(&r, &r.web, "/srv/api").await.unwrap().project;
    // Two devices added the folder: the twin arrives through the store.
    let mut theirs = r.store.saved.lock().unwrap().clone().unwrap();
    let mut twin = a.clone();
    twin.id = ProjectId::parse("twin").unwrap();
    twin.name = Label::parse("twin").unwrap();
    let mut all: Vec<Project> = theirs.iter().cloned().collect();
    all.push(twin);
    theirs = ProjectList::new(all).unwrap();
    *r.store.other.lock().unwrap() = Some(theirs);
    r.store.conflict.store(true, Ordering::Relaxed);
    assert!(add(&r, &r.web, "/srv/web").await.is_err());
    let id = ProjectId::parse("twin").unwrap();
    let same = r.projects.set_path(&id, "/srv//api/").await.unwrap();
    assert_eq!(same.path.as_str(), "/srv/api");
    r.projects.set_path(&a.id, "/srv/api").await.unwrap();
    let err = r.projects.set_path(&id, "/srv/web").await;
    assert!(err.is_ok(), "a free folder is fine");
    let err = r.projects.set_path(&a.id, "/srv/web").await.unwrap_err();
    assert!(
        matches!(&err, ProjectsError::Project(ProjectError::Duplicate { name }) if name == "twin"),
        "{err}"
    );
}

#[tokio::test]
async fn the_home_folder_cannot_also_be_a_project() {
    let r = rig().await;
    let err = add(&r, &HostRef::Local, "/home/me/").await.unwrap_err();
    assert!(
        matches!(&err, ProjectsError::Project(ProjectError::Duplicate { name }) if name == "Home"),
        "{err}"
    );
    r.folders.set(&HostRef::Local, "/w/a", Ok(()));
    let p = add(&r, &HostRef::Local, "/w/a").await.unwrap().project;
    let err = r.projects.set_path(&p.id, "/home/me").await.unwrap_err();
    assert_eq!(err.field(), Some("path"));
    // The same path on a saved host is another folder.
    r.folders.set(&r.web, "/home/me", Ok(()));
    add(&r, &r.web, "/home/me").await.unwrap();
}

#[tokio::test]
async fn a_network_share_is_refused_on_this_computer_before_the_host_is_asked() {
    let r = rig().await;
    r.folders.windows.lock().unwrap().push(HostRef::Local);
    let probes = r.folders.probes.load(Ordering::Relaxed);
    let err = add(&r, &HostRef::Local, r"\\srv\share\x")
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            ProjectsError::Project(ProjectError::Path(PathError::Network))
        ),
        "{err}"
    );
    assert_eq!(err.field(), Some("path"));
    assert_eq!(r.folders.probes.load(Ordering::Relaxed), probes);
    // A saved Windows host is probed remotely, so a share there is fine.
    r.folders.windows.lock().unwrap().push(r.web.clone());
    r.folders.set(&r.web, r"\\srv\share\x", Ok(()));
    add(&r, &r.web, r"\\srv\share\x").await.unwrap();
}

#[tokio::test]
async fn a_deleted_host_is_named_and_an_unreachable_one_is_no_path_error() {
    let r = rig().await;
    let p = add(&r, &r.web, "/srv/api").await.unwrap().project;
    let HostRef::Saved(id) = r.web.clone() else {
        unreachable!()
    };
    r.hosts
        .edit(|i| i.remove_host(&id).map(drop))
        .await
        .unwrap();
    let err = r.projects.set_path(&p.id, "/srv/web").await.unwrap_err();
    assert!(matches!(&err, ProjectsError::HostGone(h) if *h == id));
    assert!(err.to_string().contains("web"), "{err}");
    assert_eq!(err.field(), None);
    let problem = r.projects.problem(&p.id).await.unwrap();
    assert!(matches!(&problem, Some(FolderProblem::Unreachable(m)) if m.contains("web")));
    assert_eq!(
        ProjectsError::Folder(FolderProblem::Unreachable("x".into())).field(),
        None
    );
    assert_eq!(
        ProjectsError::Folder(FolderProblem::Missing).field(),
        Some("path")
    );
}

#[tokio::test]
async fn git_reports_what_it_cannot_trust_and_what_it_can_still_show() {
    let r = rig().await;
    // A root elsewhere (a symlinked folder, or a hostile core.worktree).
    r.exec.repo("/etc", Some("main"));
    let git = add(&r, &r.web, "/srv/api").await.unwrap().git.unwrap();
    assert_eq!(git.root.as_str(), "/etc");
    assert!(!git.confirmed);
    // A branch name over 256 characters leaves the root and no branch.
    let long = "b".repeat(257);
    r.exec.repo("/srv/web", Some(&long));
    let git = add(&r, &r.web, "/srv/web").await.unwrap().git.unwrap();
    assert_eq!(git.root.as_str(), "/srv/web");
    assert_eq!(git.branch, None);
    assert!(git.confirmed);
}

#[tokio::test]
async fn a_windows_root_in_msys_form_is_mapped() {
    let r = rig().await;
    r.folders.windows.lock().unwrap().push(r.web.clone());
    r.folders.set(&r.web, r"C:\Work\x", Ok(()));
    r.exec.repo("/c/Work/x", Some("main"));
    let git = add(&r, &r.web, r"C:\Work\x").await.unwrap().git.unwrap();
    assert_eq!(git.root.as_str(), r"C:\Work\x");
    assert!(git.confirmed);
    assert_eq!(
        parse_root(OsFamily::Windows, "/d").unwrap().as_str(),
        r"D:\"
    );
    assert_eq!(
        parse_root(OsFamily::Windows, "C:/Work").unwrap().as_str(),
        r"C:\Work"
    );
    assert_eq!(
        parse_root(OsFamily::Posix, "/c/Work").unwrap().as_str(),
        "/c/Work"
    );
}

#[tokio::test]
async fn the_two_git_calls_run_together() {
    let r = rig().await;
    r.exec.repo("/srv/api", Some("main"));
    add(&r, &r.web, "/srv/api").await.unwrap();
    assert_eq!(r.exec.count(), 2);
    assert!(
        r.exec.max_overlap.load(Ordering::Relaxed) >= 2,
        "one waits for the other"
    );
}

#[tokio::test(start_paused = true)]
async fn git_that_never_answers_ends_the_add_saved_with_no_git() {
    let r = rig().await;
    r.exec.hang.store(true, Ordering::SeqCst);
    let started = tokio::time::Instant::now();
    let added = add(&r, &r.web, "/srv/api").await.unwrap();
    assert_eq!(added.git, None);
    assert_eq!(started.elapsed(), GIT_TIMEOUT);
    assert_eq!(r.projects.list().await.len(), 2);
    assert_eq!(
        r.store.saves.load(Ordering::Relaxed),
        1,
        "saved before git was asked"
    );
}

#[tokio::test(start_paused = true)]
async fn a_branch_that_never_comes_keeps_the_confirmed_root() {
    let r = rig().await;
    r.exec.repo("/srv/api", Some("main"));
    r.exec
        .hang_on
        .lock()
        .unwrap()
        .push("symbolic-ref".to_owned());
    let started = tokio::time::Instant::now();
    let git = add(&r, &r.web, "/srv/api").await.unwrap().git.unwrap();
    assert_eq!(git.root.as_str(), "/srv/api");
    assert_eq!(git.branch, None);
    assert!(git.confirmed);
    assert_eq!(started.elapsed(), GIT_TIMEOUT, "one shared deadline");
}

#[tokio::test(start_paused = true)]
async fn a_root_that_never_comes_leaves_no_git_info() {
    let r = rig().await;
    r.exec.repo("/srv/api", Some("main"));
    r.exec.hang_on.lock().unwrap().push("rev-parse".to_owned());
    let added = add(&r, &r.web, "/srv/api").await.unwrap();
    assert_eq!(added.git, None);
    assert_eq!(r.projects.list().await.len(), 2, "the project is saved");
}

#[tokio::test]
async fn the_forge_comes_from_the_url_git_fetches_origin_from() {
    let r = rig().await;
    let local = add(&r, &HostRef::Local, "/srv/api").await.unwrap();
    r.exec.answer(
        "get-url",
        Ok(ok(0, "git@github.com:KKloudTarus/tauminus.git\n")),
    );
    let ForgeLookup::Found(forge) = r.projects.forge_of(&local.project.id).await.unwrap() else {
        panic!("This computer answers");
    };
    assert_eq!(
        forge.and_then(|f| f.github_owner().map(|o| o.as_str().to_owned())),
        Some("kkloudtarus".to_owned())
    );
    let (host, request) = r.exec.calls.lock().unwrap().last().cloned().unwrap();
    assert_eq!(host, HostRef::Local);
    // The URL fetch uses: the first `remote.origin.url`, insteadOf applied.
    assert!(request.argv.ends_with(&[
        "remote".to_owned(),
        "get-url".to_owned(),
        "origin".to_owned()
    ]));
    assert!(!request.live_only);
    r.exec
        .answer("get-url", Ok(ok(0, "https://gitlab.com/team/app.git\n")));
    assert_eq!(
        r.projects.forge_of(&local.project.id).await.unwrap(),
        ForgeLookup::Found(Some(Forge::GitLab))
    );
    // No remote: git exits 2.
    r.exec.answer("get-url", Ok(ok(2, "")));
    assert_eq!(
        r.projects.forge_of(&local.project.id).await.unwrap(),
        ForgeLookup::Found(None)
    );
}

#[tokio::test]
async fn a_saved_host_is_asked_for_its_remote_only_over_an_open_connection() {
    let r = rig().await;
    let remote = add(&r, &r.web, "/srv/api").await.unwrap();
    r.exec
        .answer("get-url", Ok(ok(0, "git@github.com:octo/app.git\n")));
    assert!(matches!(
        r.projects.forge_of(&remote.project.id).await.unwrap(),
        ForgeLookup::Found(Some(_))
    ));
    let (host, request) = r.exec.calls.lock().unwrap().last().cloned().unwrap();
    assert_eq!(host, r.web);
    assert!(request.live_only);
}

#[tokio::test]
async fn a_host_that_does_not_answer_leaves_the_forge_unknown() {
    let r = rig().await;
    let remote = add(&r, &r.web, "/srv/api").await.unwrap();
    r.exec.answer(
        "get-url",
        Err(ExecError::Unreachable("not connected".into())),
    );
    assert_eq!(
        r.projects.forge_of(&remote.project.id).await.unwrap(),
        ForgeLookup::Unreachable
    );
    // Connected, the remote left GitHub for another host: known, none.
    r.exec
        .answer("get-url", Ok(ok(0, "https://git.example.com/a/b.git\n")));
    assert_eq!(
        r.projects.forge_of(&remote.project.id).await.unwrap(),
        ForgeLookup::Found(None)
    );
}

fn scan(names: &[&str]) -> FolderScan {
    FolderScan {
        folders: names.iter().map(|n| SubFolder::named(*n)).collect(),
        complete: true,
        links_skipped: 0,
    }
}

impl FakeFolders {
    fn holds(&self, host: &HostRef, path: &str, found: Result<FolderScan, FolderProblem>) {
        self.scans
            .lock()
            .unwrap()
            .insert((host.clone(), path.to_owned()), found);
    }
}

#[tokio::test]
async fn browsing_starts_at_home_and_marks_folders_that_are_projects() {
    let r = rig().await;
    add(&r, &r.web, "/srv/api").await.unwrap();
    r.folders
        .holds(&r.web, "/home/me", Ok(scan(&["b", "A", "c"])));
    let home = r.projects.browse(&r.web, None).await.unwrap();
    assert_eq!(home.path.as_str(), "/home/me");
    assert_eq!(
        home.folders
            .iter()
            .map(|f| f.name.as_str())
            .collect::<Vec<_>>(),
        ["A", "b", "c"],
        "sorted ignoring case"
    );
    assert_eq!(home.parent.unwrap().as_str(), "/home");
    let crumbs: Vec<_> = home.crumbs.iter().map(HostPath::as_str).collect();
    assert_eq!(crumbs, ["/", "/home", "/home/me"]);
    r.folders.holds(&r.web, "/srv", Ok(scan(&["api", "web"])));
    let srv = r.projects.browse(&r.web, Some("/srv/")).await.unwrap();
    assert_eq!(srv.path.as_str(), "/srv");
    assert_eq!(srv.folders[0].project.as_ref().unwrap().name, "api");
    assert_eq!(srv.folders[0].path.as_ref().unwrap().as_str(), "/srv/api");
    assert_eq!(srv.folders[1].project, None);
    // Home is a project of This computer only.
    r.folders.holds(&HostRef::Local, "/home", Ok(scan(&["me"])));
    let local = r
        .projects
        .browse(&HostRef::Local, Some("/home"))
        .await
        .unwrap();
    assert_eq!(local.folders[0].project.as_ref().unwrap().name, "Home");
    let mine = r.projects.browse(&r.web, Some("/srv/api")).await;
    assert!(matches!(
        mine,
        Err(ProjectsError::Folder(FolderProblem::Missing))
    ));
}

#[tokio::test]
async fn a_hostile_or_undecodable_name_is_shown_denied_and_never_joined() {
    let r = rig().await;
    let mut found = scan(&["..", "a/b", "ok", "ctl\u{7}", "rtl\u{202e}"]);
    found.folders.push(SubFolder {
        exact_name: false,
        ..SubFolder::named("bad\u{fffd}")
    });
    found.folders.push(SubFolder {
        denied: Some("permission denied".into()),
        ..SubFolder::named("root")
    });
    r.folders.holds(&r.web, "/srv", Ok(found));
    let b = r.projects.browse(&r.web, Some("/srv")).await.unwrap();
    let row = |name: &str| b.folders.iter().find(|f| f.name == name).unwrap();
    assert_eq!(row("ok").path.as_ref().unwrap().as_str(), "/srv/ok");
    assert_eq!(row("ok").denied, None);
    for name in ["..", "a/b", "ctl\u{7}", "rtl\u{202e}", "bad\u{fffd}"] {
        assert_eq!(row(name).path, None, "{name:?}");
        assert!(row(name).denied.is_some(), "{name:?}");
    }
    assert_eq!(row("root").denied.as_deref(), Some("permission denied"));
    assert!(
        row("root").path.is_some(),
        "a known reason still names the folder"
    );
}

#[tokio::test]
async fn a_huge_folder_returns_its_first_five_thousand_and_counts_the_rest() {
    let r = rig().await;
    let names: Vec<String> = (0..BROWSE_LIMIT + 7).map(|i| format!("d{i:05}")).collect();
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let mut found = scan(&refs);
    found.complete = false;
    r.folders.holds(&r.web, "/data", Ok(found));
    let b = r.projects.browse(&r.web, Some("/data")).await.unwrap();
    assert_eq!(b.folders.len(), BROWSE_LIMIT);
    assert_eq!(b.more, 7);
    assert!(!b.complete);
    assert_eq!(b.folders[0].name, "d00000");
}

#[tokio::test]
async fn long_names_stop_a_browse_at_its_byte_budget_and_are_counted() {
    let r = rig().await;
    // 250-byte names: 5 000 of them, twice each with the path, pass 2 MiB.
    let names: Vec<String> = (0..BROWSE_LIMIT)
        .map(|i| format!("{i:05}{}", "x".repeat(245)))
        .collect();
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    r.folders.holds(&r.web, "/data", Ok(scan(&refs)));
    let b = r.projects.browse(&r.web, Some("/data")).await.unwrap();
    let bytes: usize = b
        .folders
        .iter()
        .map(|f| f.name.len() + f.path.as_ref().map_or(0, |p| p.as_str().len()))
        .sum();
    assert!(bytes <= BROWSE_BYTES, "{bytes}");
    assert!(b.folders.len() < BROWSE_LIMIT);
    assert_eq!(
        b.folders.len() + b.more,
        BROWSE_LIMIT,
        "the rest are counted"
    );
    assert!(b.complete);
}

#[tokio::test]
async fn a_browse_counts_the_links_it_did_not_follow() {
    let r = rig().await;
    let mut found = scan(&["app"]);
    found.links_skipped = 4;
    r.folders.holds(&r.web, "/srv", Ok(found));
    let b = r.projects.browse(&r.web, Some("/srv")).await.unwrap();
    assert_eq!(b.links_skipped, 4);
    assert!(b.complete);
}

#[tokio::test]
async fn a_host_that_does_not_answer_in_time_is_not_a_fault_of_the_path() {
    let r = rig().await;
    r.folders
        .holds(&r.web, "/srv", Err(FolderProblem::TimedOut));
    let err = r.projects.browse(&r.web, Some("/srv")).await.unwrap_err();
    assert!(matches!(
        err,
        ProjectsError::Folder(FolderProblem::TimedOut)
    ));
    assert_eq!(err.field(), None);
}

#[tokio::test]
async fn browsing_reports_why_a_folder_or_host_cannot_be_read() {
    let r = rig().await;
    r.folders.holds(
        &r.web,
        "/srv",
        Err(FolderProblem::Unreachable("not connected".into())),
    );
    assert!(matches!(
        r.projects.browse(&r.web, Some("/srv")).await,
        Err(ProjectsError::Folder(FolderProblem::Unreachable(_)))
    ));
    assert!(matches!(
        r.projects.browse(&r.web, Some("srv")).await,
        Err(ProjectsError::Project(ProjectError::Path(
            PathError::NotAbsolute
        )))
    ));
    assert!(matches!(
        r.projects
            .browse(&HostRef::Local, Some(r"\\evil\share"))
            .await,
        Err(ProjectsError::Project(ProjectError::Path(_)))
    ));
    let gone = HostRef::Saved(HostId::parse("gone").unwrap());
    assert!(matches!(
        r.projects.browse(&gone, None).await,
        Err(ProjectsError::NoSuchHost(_))
    ));
}

#[tokio::test]
async fn windows_folders_browse_from_the_drive_and_compare_ignoring_case() {
    let r = rig().await;
    r.folders.windows.lock().unwrap().push(r.web.clone());
    r.folders.set(&r.web, r"C:\Work\App", Ok(()));
    add(&r, &r.web, r"C:\Work\App").await.unwrap();
    r.folders
        .holds(&r.web, r"C:\Work", Ok(scan(&["APP", "Docs"])));
    let b = r.projects.browse(&r.web, Some("C:/Work")).await.unwrap();
    assert_eq!(b.folders[0].project.as_ref().unwrap().name, "App");
    assert_eq!(b.parent.unwrap().as_str(), r"C:\");
    let home = r.projects.browse(&r.web, None).await;
    assert!(matches!(
        home,
        Err(ProjectsError::Folder(FolderProblem::Missing))
    ));
}

#[tokio::test]
async fn a_typed_path_is_checked_with_each_cause_apart() {
    let r = rig().await;
    let api = add(&r, &r.web, "/srv/api").await.unwrap().project;
    assert!(matches!(
        r.projects.check_path(&r.web, "").await,
        Err(PathRefusal::Invalid(PathError::Empty))
    ));
    assert!(matches!(
        r.projects.check_path(&r.web, "srv/web").await,
        Err(PathRefusal::Invalid(PathError::NotAbsolute))
    ));
    let probes = r.folders.probes.load(Ordering::Relaxed);
    match r.projects.check_path(&r.web, "/srv/api/").await {
        Err(PathRefusal::Taken(mark)) => assert_eq!(mark.id, api.id),
        other => panic!("{other:?}"),
    }
    match r.projects.check_path(&HostRef::Local, "/home/me").await {
        Err(PathRefusal::Taken(mark)) => assert_eq!(mark.name, "Home"),
        other => panic!("{other:?}"),
    }
    assert_eq!(
        r.folders.probes.load(Ordering::Relaxed),
        probes,
        "refused before asking the host"
    );
    assert!(matches!(
        r.projects.check_path(&r.web, "/srv/nope").await,
        Err(PathRefusal::Folder(FolderProblem::Missing))
    ));
    r.folders.set(
        &r.web,
        "/srv/down",
        Err(FolderProblem::Unreachable("not connected".into())),
    );
    assert!(matches!(
        r.projects.check_path(&r.web, "/srv/down").await,
        Err(PathRefusal::Folder(FolderProblem::Unreachable(_)))
    ));
    assert_eq!(
        r.projects
            .check_path(&r.web, "/srv/web")
            .await
            .unwrap()
            .as_str(),
        "/srv/web"
    );
    let gone = HostRef::Saved(HostId::parse("gone").unwrap());
    assert!(matches!(
        r.projects.check_path(&gone, "/srv/web").await,
        Err(PathRefusal::Projects(e)) if matches!(*e, ProjectsError::NoSuchHost(_))
    ));
    assert_eq!(
        r.store.saves.load(Ordering::Relaxed),
        1,
        "a check saves nothing"
    );
}

#[tokio::test]
async fn a_new_path_may_keep_the_project_s_own_folder_but_not_take_another() {
    let r = rig().await;
    let api = add(&r, &r.web, "/srv/api").await.unwrap().project;
    let web = add(&r, &r.web, "/srv/web").await.unwrap().project;
    assert_eq!(
        r.projects
            .check_new_path(&api.id, "/srv/api")
            .await
            .unwrap()
            .as_str(),
        "/srv/api"
    );
    match r.projects.check_new_path(&api.id, "/srv/web").await {
        Err(PathRefusal::Taken(mark)) => assert_eq!(mark.id, web.id),
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        r.projects.check_new_path(&ProjectId::home(), "/tmp").await,
        Err(PathRefusal::Projects(_))
    ));
    let HostRef::Saved(id) = r.web.clone() else {
        unreachable!()
    };
    r.hosts
        .edit(|i| i.remove_host(&id).map(drop))
        .await
        .unwrap();
    assert!(matches!(
        r.projects.check_new_path(&api.id, "/srv/x").await,
        Err(PathRefusal::Projects(e)) if matches!(*e, ProjectsError::HostGone(_))
    ));
}
