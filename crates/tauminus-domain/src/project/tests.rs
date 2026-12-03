// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;

fn posix(text: &str) -> Result<HostPath, PathError> {
    HostPath::parse(OsFamily::Posix, text)
}

fn win(text: &str) -> Result<HostPath, PathError> {
    HostPath::parse(OsFamily::Windows, text)
}

fn text(result: Result<HostPath, PathError>) -> String {
    result.unwrap().as_str().to_owned()
}

#[test]
fn windows_ignores_case_and_separator_style() {
    assert_eq!(win("C:/Work").unwrap(), win(r"c:\work").unwrap());
    assert_eq!(win(r"C:\Work\").unwrap(), win("c:/WORK").unwrap());
    // The spelling the user wrote is kept, apart from the drive letter.
    assert_eq!(text(win("c:/Work/App")), r"C:\Work\App");
}

#[test]
fn linux_is_case_sensitive() {
    assert_ne!(posix("/srv/App").unwrap(), posix("/srv/app").unwrap());
    assert_eq!(posix("/srv/App").unwrap(), posix("/srv//App/").unwrap());
}

#[test]
fn posix_paths_resolve_dots_lexically() {
    assert_eq!(text(posix("/")), "/");
    assert_eq!(text(posix("///")), "/");
    assert_eq!(text(posix("/a/./b/./c/")), "/a/b/c");
    assert_eq!(text(posix("/./.")), "/");
    assert_eq!(text(posix("/a/.../b")), "/a/.../b");
    assert_eq!(text(posix(r"/a\b")), r"/a\b");
    assert_eq!(text(posix("/ spaced name /x")), "/ spaced name /x");
}

#[test]
fn windows_paths_resolve_dots_and_roots() {
    assert_eq!(text(win("C:/")), r"C:\");
    assert_eq!(text(win(r"c:\")), r"C:\");
    assert_eq!(text(win(r"C:\a\.\b\\c")), r"C:\a\b\c");
    assert_eq!(text(win(r"\\srv\share")), r"\\srv\share");
    assert_eq!(text(win("//srv/share/x/./y/")), r"\\srv\share\x\y");
    assert_eq!(
        win(r"\\SRV\Share\a").unwrap(),
        win(r"\\srv\share\A").unwrap()
    );
}

#[test]
fn a_path_is_absolute() {
    for bad in ["src", "./src", "~", "~/work", " /a"] {
        assert_eq!(posix(bad), Err(PathError::NotAbsolute), "{bad}");
    }
    for bad in [
        "work", r"C:work", "C:", r"\work", r"\\srv", r"\\srv\", "~", "1:\\x",
    ] {
        assert_eq!(win(bad), Err(PathError::NotAbsolute), "{bad}");
    }
}

#[test]
fn windows_refuses_reserved_characters_and_device_paths() {
    for bad in [
        r"C:\a<b",
        r"C:\a|b",
        r"C:\a?",
        r"C:\a*",
        "C:\\a\"b",
        r"C:\file.txt:stream",
        r"\\?\C:\x",
        r"\\.\pipe\x",
    ] {
        assert!(matches!(win(bad), Err(PathError::Name(_))), "{bad}");
    }
    // These are fine on a POSIX host.
    assert!(posix("/a<b|c?d*e:f").is_ok());
}

#[test]
fn empty_control_and_long_paths_are_refused() {
    assert_eq!(posix(""), Err(PathError::Empty));
    for bad in ["/a\0b", "/a\nb", "/a\tb", "/a\u{7f}", "/a\u{85}"] {
        assert_eq!(posix(bad), Err(PathError::Control), "{bad:?}");
        assert_eq!(win(&format!("C:{bad}")), Err(PathError::Control), "{bad:?}");
    }
    let name = "a".repeat(MAX_PATH - 1);
    assert!(posix(&format!("/{name}")).is_ok());
    assert_eq!(posix(&format!("/{name}b")), Err(PathError::TooLong));
    // The limit counts bytes, not characters.
    let wide = "é".repeat(MAX_PATH / 2);
    assert_eq!(posix(&format!("/{wide}")), Err(PathError::TooLong));
    // A long input whose normal form is short is still refused: the
    // limit protects the parser too.
    let dots = "/.".repeat(MAX_PATH);
    assert_eq!(posix(&dots), Err(PathError::TooLong));
}

#[test]
fn within_compares_directory_boundaries() {
    let root = posix("/srv/app").unwrap();
    assert!(posix("/srv/app").unwrap().within(&root));
    assert!(posix("/srv/app/src/x").unwrap().within(&root));
    assert!(!posix("/srv/app2").unwrap().within(&root));
    assert!(!posix("/srv").unwrap().within(&root));
    assert!(!posix("/srv/App/x").unwrap().within(&root));
    assert!(posix("/srv/app").unwrap().within(&posix("/").unwrap()));
    let root = win(r"C:\Work").unwrap();
    assert!(win("c:/work/App").unwrap().within(&root));
    assert!(!win(r"C:\Work2").unwrap().within(&root));
    assert!(win(r"C:\Work").unwrap().within(&win(r"C:\").unwrap()));
    assert!(!win(r"D:\Work").unwrap().within(&win(r"C:\").unwrap()));
    // Families never nest in each other.
    assert!(!posix("/a").unwrap().within(&win(r"C:\").unwrap()));
}

#[test]
fn a_path_has_a_last_name_unless_it_is_a_root() {
    assert_eq!(posix("/srv/app/").unwrap().file_name(), Some("app"));
    assert_eq!(posix("/").unwrap().file_name(), None);
    assert_eq!(win(r"C:\Work\App").unwrap().file_name(), Some("App"));
    assert_eq!(win(r"C:\").unwrap().file_name(), None);
    assert_eq!(win(r"\\srv\share").unwrap().file_name(), None);
    assert_eq!(win(r"\\srv\share\x").unwrap().file_name(), Some("x"));
    assert_eq!(default_name(&posix("/").unwrap()), "/");
    assert_eq!(default_name(&win(r"C:\").unwrap()), r"C:\");
    assert_eq!(default_name(&posix("/srv/app").unwrap()), "app");
    let long = format!("/{}", "n".repeat(300));
    assert_eq!(default_name(&posix(&long).unwrap()).chars().count(), 128);
}

fn pid(id: &str) -> ProjectId {
    ProjectId::parse(id).unwrap()
}

fn saved(id: &str) -> HostRef {
    HostRef::Saved(HostId::parse(id).unwrap())
}

fn add(list: &mut ProjectList, id: &str, host: &HostRef, path: &str) -> Result<(), ProjectError> {
    list.add(
        pid(id),
        host.clone(),
        posix(path).unwrap(),
        Label::parse(id).unwrap(),
        ProjectOrigin::Manual,
    )
}

fn order(list: &ProjectList, host: &HostRef) -> Vec<(String, u32)> {
    list.on_host(host)
        .map(|p| (p.id.to_string(), p.order))
        .collect()
}

#[test]
fn the_same_folder_twice_on_a_host_is_refused_with_the_existing_name() {
    let mut list = ProjectList::default();
    let host = saved("web");
    add(&mut list, "api", &host, "/srv/api").unwrap();
    let again = add(&mut list, "api2", &host, "/srv//api/");
    assert_eq!(
        again,
        Err(ProjectError::Duplicate {
            name: "api".to_owned()
        })
    );
    assert_eq!(again.unwrap_err().field(), Some("path"));
    assert_eq!(list.len(), 1);
}

#[test]
fn the_same_folder_on_two_hosts_is_two_projects() {
    let mut list = ProjectList::default();
    add(&mut list, "a", &saved("one"), "/srv/api").unwrap();
    add(&mut list, "b", &saved("two"), "/srv/api").unwrap();
    add(&mut list, "c", &HostRef::Local, "/srv/api").unwrap();
    assert_eq!(list.len(), 3);
}

#[test]
fn the_list_keeps_hosts_together_and_order_dense() {
    let mut list = ProjectList::default();
    let (one, two) = (saved("one"), saved("two"));
    add(&mut list, "a", &one, "/a").unwrap();
    add(&mut list, "x", &two, "/x").unwrap();
    add(&mut list, "b", &one, "/b").unwrap();
    add(&mut list, "l", &HostRef::Local, "/l").unwrap();
    add(&mut list, "c", &one, "/c").unwrap();
    assert_eq!(
        order(&list, &one),
        [("a".into(), 0), ("b".into(), 1), ("c".into(), 2)]
    );
    assert_eq!(order(&list, &two), [("x".into(), 0)]);
    // Local sorts before saved hosts, and each host is one block.
    let ids: Vec<_> = list.iter().map(|p| p.id.to_string()).collect();
    assert_eq!(ids, ["l", "a", "b", "c", "x"]);
    list.remove(&pid("b")).unwrap();
    assert_eq!(order(&list, &one), [("a".into(), 0), ("c".into(), 1)]);
}

#[test]
fn reorder_moves_within_one_host_only() {
    let mut list = ProjectList::default();
    let (one, two) = (saved("one"), saved("two"));
    for (id, host) in [("a", &one), ("b", &one), ("c", &one), ("d", &one)] {
        add(&mut list, id, host, &format!("/{id}")).unwrap();
    }
    add(&mut list, "x", &two, "/x").unwrap();
    add(&mut list, "y", &two, "/y").unwrap();
    list.move_to(&pid("a"), 2).unwrap();
    assert_eq!(
        order(&list, &one),
        [
            ("b".into(), 0),
            ("c".into(), 1),
            ("a".into(), 2),
            ("d".into(), 3)
        ]
    );
    list.move_to(&pid("d"), 0).unwrap();
    assert_eq!(
        order(&list, &one),
        [
            ("d".into(), 0),
            ("b".into(), 1),
            ("c".into(), 2),
            ("a".into(), 3)
        ]
    );
    list.move_to(&pid("c"), 2).unwrap();
    assert_eq!(order(&list, &two), [("x".into(), 0), ("y".into(), 1)]);
    // Past the host's last place is refused, not clamped into another host.
    assert_eq!(
        list.move_to(&pid("x"), 2),
        Err(ProjectError::Position {
            position: 2,
            len: 2
        })
    );
    assert!(matches!(
        list.move_to(&pid("nope"), 0),
        Err(ProjectError::NoSuch(_))
    ));
}

#[test]
fn move_relative_uses_sibling_anchors_and_ignores_cross_host_or_missing_targets() {
    let mut list = ProjectList::default();
    let one = saved("one");
    let two = saved("two");
    for (id, path) in [("a", "/a"), ("b", "/b"), ("c", "/c"), ("d", "/d")] {
        add(&mut list, id, &one, path).unwrap();
    }
    add(&mut list, "other", &two, "/other").unwrap();
    add(&mut list, "l1", &HostRef::Local, "/l1").unwrap();
    add(&mut list, "l2", &HostRef::Local, "/l2").unwrap();

    // Move A after C -> B, C, A, D.
    assert!(
        list.move_relative(&pid("a"), &ProjectMoveTarget::After(pid("c")))
            .unwrap()
    );
    let ids = |list: &ProjectList, host: &HostRef| -> Vec<String> {
        list.on_host(host).map(|p| p.id.to_string()).collect()
    };
    assert_eq!(ids(&list, &one), ["b", "c", "a", "d"]);

    // Same placement again is a no-op.
    assert!(
        !list
            .move_relative(&pid("a"), &ProjectMoveTarget::After(pid("c")))
            .unwrap()
    );
    // Cross-host and missing anchors are no-ops.
    assert!(
        !list
            .move_relative(&pid("a"), &ProjectMoveTarget::Before(pid("other")))
            .unwrap()
    );
    assert!(
        !list
            .move_relative(&pid("a"), &ProjectMoveTarget::Before(pid("missing")))
            .unwrap()
    );
    // AfterHome moves a local project to position 0, and is a no-op on a saved host.
    assert!(
        !list
            .move_relative(&pid("a"), &ProjectMoveTarget::AfterHome)
            .unwrap()
    );
    assert!(
        list.move_relative(&pid("l2"), &ProjectMoveTarget::AfterHome)
            .unwrap()
    );
    assert_eq!(ids(&list, &HostRef::Local), ["l2", "l1"]);
    // Home itself cannot move.
    assert_eq!(
        list.move_relative(&ProjectId::home(), &ProjectMoveTarget::AfterHome)
            .unwrap_err(),
        ProjectError::Home
    );
}

#[test]
fn the_home_project_is_never_stored_or_changed() {
    let mut list = ProjectList::default();
    assert_eq!(
        add(&mut list, HOME_ID, &HostRef::Local, "/home/me"),
        Err(ProjectError::ReservedId("home".into()))
    );
    let home = ProjectId::home();
    assert!(home.is_home());
    assert_eq!(list.remove(&home).unwrap_err(), ProjectError::HomeRemove);
    assert_eq!(list.move_to(&home, 0).unwrap_err(), ProjectError::Home);
    assert_eq!(
        list.rename(&home, Label::parse("x").unwrap()).unwrap_err(),
        ProjectError::Home
    );
    assert_eq!(
        list.set_path(&home, posix("/x").unwrap()).unwrap_err(),
        ProjectError::Home
    );
}

#[test]
fn removing_home_is_refused_because_it_holds_this_computers_shells() {
    let mut list = ProjectList::default();
    let err = list.remove(&ProjectId::home()).unwrap_err();
    assert_eq!(err.to_string(), "Home holds This computer's shells");
}

#[test]
fn changing_a_path_checks_the_others_on_the_host() {
    let mut list = ProjectList::default();
    let one = saved("one");
    add(&mut list, "a", &one, "/a").unwrap();
    add(&mut list, "b", &one, "/b").unwrap();
    add(&mut list, "c", &saved("two"), "/c").unwrap();
    assert_eq!(
        list.set_path(&pid("a"), posix("/b/").unwrap()),
        Err(ProjectError::Duplicate { name: "b".into() })
    );
    // Its own folder again, and a folder another host uses, are fine.
    list.set_path(&pid("a"), posix("/a").unwrap()).unwrap();
    list.set_path(&pid("a"), posix("/c").unwrap()).unwrap();
    assert_eq!(list.get(&pid("a")).unwrap().path.as_str(), "/c");
}

#[test]
fn limits_are_2000_in_all_and_512_per_host() {
    let mut list = ProjectList::default();
    let host = saved("big");
    for i in 0..MAX_PROJECTS_PER_HOST {
        add(&mut list, &format!("p{i}"), &host, &format!("/p{i}")).unwrap();
    }
    assert_eq!(
        add(&mut list, "extra", &host, "/extra"),
        Err(ProjectError::TooManyOnHost)
    );
    for h in 0..3 {
        let host = saved(&format!("h{h}"));
        for i in 0..MAX_PROJECTS_PER_HOST {
            if list.len() == MAX_PROJECTS - 1 {
                break;
            }
            add(&mut list, &format!("h{h}p{i}"), &host, &format!("/p{i}")).unwrap();
        }
    }
    let host = saved("last");
    add(&mut list, "last1", &host, "/x").unwrap();
    assert_eq!(list.len(), MAX_PROJECTS);
    assert_eq!(
        add(&mut list, "last2", &host, "/y"),
        Err(ProjectError::TooMany)
    );
}

fn project(id: &str, host: &HostRef, path: &str, order: u32) -> Project {
    Project {
        id: pid(id),
        host: host.clone(),
        path: posix(path).unwrap(),
        name: Label::parse(id).unwrap(),
        origin: ProjectOrigin::Manual,
        order,
    }
}

#[test]
fn new_repairs_order_and_checks_ids_and_limits() {
    let one = saved("one");
    let list = ProjectList::new(vec![
        project("c", &one, "/c", 9),
        project("a", &one, "/a", 3),
        project("b", &one, "/b", 3),
    ])
    .unwrap();
    assert_eq!(
        order(&list, &one),
        [("a".into(), 0), ("b".into(), 1), ("c".into(), 2)]
    );
    assert_eq!(
        ProjectList::new(vec![
            project("a", &one, "/a", 0),
            project("a", &one, "/b", 1)
        ]),
        Err(ProjectError::DuplicateId(pid("a")))
    );
    assert!(matches!(
        ProjectList::new(vec![project("home", &HostRef::Local, "/h", 0)]),
        Err(ProjectError::ReservedId(_))
    ));
    // The same folder twice on a host loads: two devices may have added it.
    assert_eq!(
        ProjectList::new(vec![
            project("a", &one, "/a", 0),
            project("b", &one, "/a", 1)
        ])
        .unwrap()
        .len(),
        2
    );
    let many: Vec<_> = (0..=MAX_PROJECTS_PER_HOST)
        .map(|i| project(&format!("p{i}"), &one, &format!("/p{i}"), 0))
        .collect();
    assert_eq!(ProjectList::new(many), Err(ProjectError::TooManyOnHost));
    let all: Vec<_> = (0..=MAX_PROJECTS)
        .map(|i| project(&format!("p{i}"), &saved(&format!("h{}", i / 100)), "/p", 0))
        .collect();
    assert_eq!(ProjectList::new(all), Err(ProjectError::TooMany));
}

#[test]
fn ids_and_spaces_are_checked() {
    assert!(ProjectId::parse("a-b_C9").is_ok());
    for bad in ["", "a b", "a/b", &"x".repeat(65)] {
        assert!(matches!(ProjectId::parse(bad), Err(ProjectError::Id(_))));
    }
    assert!(ProjectOrigin::herdr("work").is_ok());
    assert_eq!(ProjectOrigin::herdr(""), Err(ProjectError::Space));
    assert_eq!(ProjectOrigin::herdr("a\nb"), Err(ProjectError::Space));
}

#[test]
fn windows_refuses_device_names_and_trailing_dots_or_spaces() {
    for bad in [
        r"C:\CON",
        r"C:\a\NUL",
        r"C:\a\com1.txt",
        r"C:\a\Lpt9",
        r"C:\a\COM¹",
        r"C:\LPT².txt",
        r"C:\a\com³ .log",
        r"C:\prn.",
        r"C:\aux .x",
        r"C:\foo.",
        r"C:\foo ",
        r"C:\a\foo. \b",
        r"\\srv\share ",
        r"\\srv\nul",
        r"\\srv\share\CONOUT$",
    ] {
        assert!(matches!(win(bad), Err(PathError::Name(_))), "{bad}");
    }
    // Names that only look like devices are fine, and POSIX has none of it.
    for good in [
        r"C:\com0",
        r"C:\com10",
        r"C:\com⁴",
        r"C:\console",
        r"C:\a.b",
        r"C:\.git",
    ] {
        assert!(win(good).is_ok(), "{good}");
    }
    assert!(posix("/CON/foo./bar ").is_ok());
}

#[test]
fn the_folder_with_a_trailing_dot_cannot_become_a_second_project() {
    // `C:\foo.` is refused, so it never sits beside `C:\foo`.
    assert!(win(r"C:\foo.").is_err());
    assert_eq!(win(r"C:\foo\.").unwrap(), win(r"C:\foo").unwrap());
}

#[test]
fn windows_folds_case_by_simple_pairs_and_not_into_ascii() {
    assert_eq!(win(r"C:\Éa").unwrap(), win(r"c:\éA").unwrap());
    // The Kelvin sign is a different name from `k` on NTFS.
    assert_ne!(win("C:\\\u{212a}").unwrap(), win(r"C:\k").unwrap());
    assert_eq!(win(r"C:\K").unwrap(), win(r"C:\k").unwrap());
}

#[test]
fn text_direction_and_line_separator_characters_are_refused() {
    for c in [
        '\u{2028}', '\u{2029}', '\u{202e}', '\u{202a}', '\u{2066}', '\u{200f}', '\u{061c}',
    ] {
        assert_eq!(posix(&format!("/a{c}b")), Err(PathError::Control), "{c:?}");
        assert_eq!(win(&format!("C:\\a{c}b")), Err(PathError::Control), "{c:?}");
    }
}

#[test]
fn a_network_share_is_told_apart() {
    assert!(win(r"\\srv\share\x").unwrap().is_network());
    assert!(!win(r"C:\x").unwrap().is_network());
    assert!(!posix("/x").unwrap().is_network());
}

#[test]
fn a_twin_can_set_its_own_path_again() {
    let one = saved("one");
    let list = ProjectList::new(vec![
        project("a", &one, "/x", 0),
        project("b", &one, "/x", 1),
    ]);
    let mut list = list.unwrap();
    // `b` shares `/x` with `a`; setting it again is no clash with itself.
    list.set_path(&pid("b"), posix("/x/").unwrap()).unwrap();
    list.set_path(&pid("a"), posix("/x").unwrap()).unwrap();
    assert_eq!(
        list.set_path(&pid("b"), posix("/y").unwrap()),
        Ok(()),
        "moving away is fine"
    );
    assert_eq!(
        list.set_path(&pid("b"), posix("/x").unwrap()),
        Err(ProjectError::Duplicate { name: "a".into() }),
        "moving onto another project's folder is not"
    );
}

#[test]
fn sync_reads_saved_hosts_only_and_writing_back_keeps_local_projects() {
    let web = saved("web");
    let list = ProjectList::new(vec![
        project("l1", &HostRef::Local, "/home/me/work", 0),
        project("w1", &web, "/srv/a", 0),
        project("w2", &web, "/srv/b", 1),
    ])
    .unwrap();
    let synced: Vec<_> = list.synced().map(|p| p.id.to_string()).collect();
    assert_eq!(synced, ["w1", "w2"]);
    assert_eq!(list.local().count(), 1);
    // A merge changes the synced part: one renamed, one gone, one new.
    let mut merged: Vec<Project> = list.synced().cloned().collect();
    merged.retain(|p| p.id != pid("w2"));
    merged[0].name = Label::parse("renamed").unwrap();
    merged.push(project("w3", &saved("db"), "/srv/c", 0));
    let mut next = list.clone();
    next.replace_synced(merged).unwrap();
    let ids: Vec<_> = next.iter().map(|p| p.id.to_string()).collect();
    assert_eq!(ids, ["l1", "w3", "w1"]);
    assert_eq!(next.get(&pid("w1")).unwrap().name.as_str(), "renamed");
    assert_eq!(next.get(&pid("l1")).unwrap().path.as_str(), "/home/me/work");
    // An empty merge never drops This computer's projects.
    next.replace_synced(vec![]).unwrap();
    assert_eq!(next.len(), 1);
    // A Local project in the synced input is a bug, and is refused.
    assert!(matches!(
        next.replace_synced(vec![project("x", &HostRef::Local, "/x", 0)]),
        Err(ProjectError::LocalNotSynced(_))
    ));
    assert_eq!(next.len(), 1);
}

#[test]
fn a_parent_segment_is_refused_because_a_link_changes_what_it_means() {
    for bad in ["/a/..", "/a/../b", "/..", "/a/link/../y", "/a/b/../../c"] {
        assert_eq!(posix(bad), Err(PathError::Parent), "{bad}");
    }
    for bad in [
        r"C:\a\..",
        "C:/a/../b",
        r"C:\..\x",
        r"\\srv\share\..\x",
        r"C:\a/../b",
    ] {
        assert_eq!(win(bad), Err(PathError::Parent), "{bad}");
    }
    // Names that only contain dots are names. A backslash is a name
    // character on POSIX, so `a\..` is one name there.
    assert_eq!(text(posix("/a/.../b")), "/a/.../b");
    assert_eq!(text(posix("/a/..b/c..")), "/a/..b/c..");
    assert_eq!(text(posix(r"/a\..")), r"/a\..");
}

#[test]
fn depth_counts_names_below_the_root() {
    assert_eq!(posix("/").unwrap().depth(), 0);
    assert_eq!(posix("/a").unwrap().depth(), 1);
    assert_eq!(posix("/a/b//c/").unwrap().depth(), 3);
    assert_eq!(win(r"C:\").unwrap().depth(), 0);
    assert_eq!(win("c:/a/b").unwrap().depth(), 2);
    assert_eq!(win(r"\\srv\share").unwrap().depth(), 0);
    assert_eq!(win(r"\\srv\share\x\y").unwrap().depth(), 2);
}

#[test]
fn move_relative_steps_up_and_down_against_current_host_order() {
    let web = saved("web");
    let mut list = ProjectList::default();
    add(&mut list, "a", &web, "/a").unwrap();
    add(&mut list, "b", &web, "/b").unwrap();
    add(&mut list, "c", &web, "/c").unwrap();

    assert_eq!(
        list.move_relative(&pid("a"), &ProjectMoveTarget::StepUp),
        Ok(false)
    );
    assert_eq!(
        list.move_relative(&pid("c"), &ProjectMoveTarget::StepDown),
        Ok(false)
    );
    assert_eq!(
        list.move_relative(&pid("b"), &ProjectMoveTarget::StepUp),
        Ok(true)
    );
    assert_eq!(
        order(&list, &web),
        [("b".into(), 0), ("a".into(), 1), ("c".into(), 2)]
    );
    assert_eq!(
        list.move_relative(&pid("b"), &ProjectMoveTarget::StepDown),
        Ok(true)
    );
    assert_eq!(
        order(&list, &web),
        [("a".into(), 0), ("b".into(), 1), ("c".into(), 2)]
    );
}

#[test]
fn a_parent_is_lexical_and_a_root_has_none() {
    let up = |r: Result<HostPath, PathError>| r.unwrap().parent().map(|p| p.to_string());
    assert_eq!(up(posix("/srv/app")), Some("/srv".into()));
    assert_eq!(up(posix("/srv")), Some("/".into()));
    assert_eq!(up(posix("/")), None);
    assert_eq!(up(posix("/srv/a\\b")), Some("/srv".into()));
    assert_eq!(up(win(r"C:\Work\App")), Some(r"C:\Work".into()));
    assert_eq!(up(win(r"C:\Work")), Some(r"C:\".into()));
    assert_eq!(up(win(r"C:\")), None);
    assert_eq!(up(win(r"\\srv\share\a")), Some(r"\\srv\share".into()));
    assert_eq!(up(win(r"\\srv\share")), None);
}

#[test]
fn join_takes_one_name_and_keeps_every_path_check() {
    let root = posix("/").unwrap();
    assert_eq!(root.join("srv").unwrap().as_str(), "/srv");
    let srv = posix("/srv").unwrap();
    for name in [
        "with space",
        "it's",
        "back\\slash",
        "caf\u{e9}",
        ".hidden",
        "-rf",
    ] {
        let joined = srv.join(name).unwrap();
        assert_eq!(joined.file_name(), Some(name));
        assert_eq!(joined.parent(), Some(srv.clone()));
    }
    for name in ["", ".", "..", "a/b"] {
        assert_eq!(srv.join(name), Err(PathError::NotAName(name.into())));
    }
    assert_eq!(srv.join("line\nbreak"), Err(PathError::Control));
    assert_eq!(srv.join("rtl\u{202e}"), Err(PathError::Control));
    let drive = win(r"C:\").unwrap();
    assert_eq!(drive.join("Work").unwrap().as_str(), r"C:\Work");
    assert!(matches!(drive.join(r"a\b"), Err(PathError::NotAName(_))));
    assert!(matches!(drive.join("a/b"), Err(PathError::NotAName(_))));
    assert!(matches!(drive.join("CON"), Err(PathError::Name(_))));
    assert!(matches!(drive.join("x:y"), Err(PathError::Name(_))));
    let share = win(r"\\srv\share").unwrap();
    assert_eq!(share.join("a").unwrap().as_str(), r"\\srv\share\a");
    let long = posix(&format!("/{}", "a".repeat(MAX_PATH - 2))).unwrap();
    assert_eq!(long.join("bb"), Err(PathError::TooLong));
}

#[test]
fn ancestors_run_from_the_root_down() {
    let names = |r: Result<HostPath, PathError>| -> Vec<String> {
        r.unwrap()
            .ancestors()
            .iter()
            .map(ToString::to_string)
            .collect()
    };
    assert_eq!(names(posix("/srv/app")), ["/", "/srv", "/srv/app"]);
    assert_eq!(names(posix("/")), ["/"]);
    assert_eq!(
        names(win(r"C:\Work\App")),
        [r"C:\", r"C:\Work", r"C:\Work\App"]
    );
    assert_eq!(
        names(win(r"\\srv\share\a")),
        [r"\\srv\share", r"\\srv\share\a"]
    );
}
