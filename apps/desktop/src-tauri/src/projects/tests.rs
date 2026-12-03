// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use tauminus_domain::{HostPath, Label, OsFamily, Project};

use super::*;

fn entry(host: HostRef, known: bool, origin: ProjectOrigin) -> ProjectEntry {
    ProjectEntry {
        project: Project {
            id: ProjectId::parse("p1").unwrap(),
            host,
            path: HostPath::parse(OsFamily::Posix, "/srv/api").unwrap(),
            name: Label::parse("api").unwrap(),
            origin,
            order: 3,
        },
        host_known: known,
    }
}

#[test]
fn a_view_shows_the_host_by_id_and_flags_a_missing_one() {
    let local = view(&entry(HostRef::Local, true, ProjectOrigin::Manual));
    assert_eq!(local.host, None);
    assert!(local.host_known && !local.home);
    let saved = view(&entry(
        HostRef::Saved(HostId::parse("web").unwrap()),
        false,
        ProjectOrigin::herdr("team").unwrap(),
    ));
    assert_eq!(saved.host.as_deref(), Some("web"));
    assert!(!saved.host_known);
    assert_eq!(
        saved.origin,
        ProjectOriginView::Herdr {
            space: "team".into()
        }
    );
    assert_eq!(saved.order, 3);
}

#[test]
fn errors_map_to_codes_and_field_errors_name_their_field() {
    let missing: CommandError = ProjectsError::Folder(FolderProblem::Missing).into();
    assert_eq!(missing.code, ErrorCode::InvalidArgument);
    assert!(missing.message.starts_with("path: "), "{}", missing.message);
    let twice: CommandError =
        ProjectsError::Project(ProjectError::Duplicate { name: "api".into() }).into();
    assert_eq!(twice.code, ErrorCode::InvalidArgument);
    assert!(twice.message.starts_with("path: "), "{}", twice.message);
    assert!(twice.message.contains("api"));
    let full: CommandError = ProjectsError::Project(ProjectError::TooManyOnHost).into();
    assert_eq!(full.code, ErrorCode::LimitReached);
    let home: CommandError = ProjectsError::Project(ProjectError::Home).into();
    assert_eq!(home.code, ErrorCode::NotAllowed);
    let gone: CommandError =
        ProjectsError::Project(ProjectError::NoSuch(ProjectId::parse("x").unwrap())).into();
    assert_eq!(gone.code, ErrorCode::NotFound);
    let down: CommandError =
        ProjectsError::Folder(FolderProblem::Unreachable("offline".into())).into();
    assert_eq!(down.code, ErrorCode::Unavailable);
    // A slow host is its own case: the form offers Try again, not Reconnect.
    let slow: CommandError = ProjectsError::Folder(FolderProblem::TimedOut).into();
    assert_eq!(slow.code, ErrorCode::TimedOut);
    assert_eq!(
        problem_view(&FolderProblem::TimedOut).kind,
        ProblemKind::TimedOut
    );
}

#[test]
fn a_problem_keeps_its_cause_in_the_message() {
    let view = problem_view(&FolderProblem::Unreadable("permission denied".into()));
    assert_eq!(view.kind, ProblemKind::Unreadable);
    assert!(view.message.contains("permission denied"));
}

#[test]
fn a_deleted_host_is_unavailable_and_carries_no_field() {
    let gone: CommandError = ProjectsError::HostGone(HostId::parse("web").unwrap()).into();
    assert_eq!(gone.code, ErrorCode::Unavailable);
    assert!(gone.message.contains("web"));
    assert!(!gone.message.starts_with("path: "));
}

#[test]
fn a_browse_view_names_each_crumb_and_counts_what_is_not_shown() {
    let at = |t: &str| HostPath::parse(OsFamily::Windows, t).unwrap();
    let path = at(r"C:\Work");
    let mark = ProjectMark {
        id: ProjectId::parse("p1").unwrap(),
        name: "App".into(),
    };
    let view = browse_view(&Browse {
        parent: path.parent(),
        crumbs: path.ancestors(),
        project: None,
        folders: vec![
            BrowsedFolder {
                name: "App".into(),
                path: Some(at(r"C:\Work\App")),
                link: true,
                denied: None,
                project: Some(mark),
            },
            BrowsedFolder {
                name: "bad\u{fffd}".into(),
                path: None,
                link: false,
                denied: Some("not text".into()),
                project: None,
            },
        ],
        more: 12,
        complete: false,
        links_skipped: 3,
        path,
    });
    assert_eq!(view.family, FamilyView::Windows);
    assert_eq!(view.parent.as_deref(), Some(r"C:\"));
    assert_eq!(
        view.crumbs,
        [
            CrumbView {
                name: r"C:\".into(),
                path: r"C:\".into()
            },
            CrumbView {
                name: "Work".into(),
                path: r"C:\Work".into()
            },
        ]
    );
    assert_eq!(view.folders[0].project.as_ref().unwrap().id, "p1");
    assert!(view.folders[0].link);
    assert_eq!(view.folders[1].path, None);
    assert_eq!(view.more, 12);
    assert!(!view.complete);
    assert_eq!(view.links_skipped, 3);
}

#[test]
fn a_path_check_is_a_verdict_for_the_field_and_an_error_for_the_rest() {
    let path = HostPath::parse(OsFamily::Posix, "/srv/api").unwrap();
    assert_eq!(
        check_view(Ok(path)).unwrap(),
        PathCheckView::Ok {
            path: "/srv/api".into()
        }
    );
    let reason = |e: PathError| match check_view(Err(e.into())).unwrap() {
        PathCheckView::Invalid { reason, .. } => reason,
        other => panic!("{other:?}"),
    };
    assert_eq!(reason(PathError::Empty), PathReason::Empty);
    assert_eq!(reason(PathError::NotAbsolute), PathReason::NotAbsolute);
    assert_eq!(reason(PathError::Parent), PathReason::Other);
    let taken = check_view(Err(PathRefusal::Taken(ProjectMark {
        id: ProjectId::parse("p1").unwrap(),
        name: "api".into(),
    })))
    .unwrap();
    assert!(matches!(taken, PathCheckView::Taken { project } if project.name == "api"));
    let down = check_view(Err(PathRefusal::Folder(FolderProblem::Unreachable(
        "offline".into(),
    ))))
    .unwrap();
    assert!(matches!(
        down,
        PathCheckView::Problem { problem } if problem.kind == ProblemKind::Unreachable
    ));
    let gone = check_view(Err(PathRefusal::Projects(Box::new(
        ProjectsError::NoSuchHost(HostId::parse("web").unwrap()),
    ))))
    .unwrap_err();
    assert_eq!(gone.code, ErrorCode::NotFound);
}
