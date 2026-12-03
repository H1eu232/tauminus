// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;
use crate::HostId;

fn host(id: &str) -> TreeNode {
    TreeNode::Host(HostRef::Saved(HostId::parse(id).unwrap()))
}

fn project(id: &str) -> TreeNode {
    TreeNode::Project(ProjectId::parse(id).unwrap())
}

#[test]
fn hosts_start_open_and_projects_closed() {
    let tree = OpenBranches::default();
    assert!(tree.is_open(&host("web")));
    assert!(tree.is_open(&TreeNode::Host(HostRef::Local)));
    assert!(!tree.is_open(&project("api")));
    assert_eq!(tree.flipped(), &[] as &[TreeNode]);
}

#[test]
fn a_flipped_node_takes_the_opposite_of_its_default() {
    let tree = OpenBranches::new(true, false, vec![host("web"), project("api")]).unwrap();
    assert!(!tree.is_open(&host("web")));
    assert!(tree.is_open(&project("api")));
    assert!(tree.is_open(&host("db")));
    assert!(!tree.is_open(&project("ui")));

    // Collapsed all, then one host opened again.
    let tree = OpenBranches::new(false, false, vec![host("web")]).unwrap();
    assert!(tree.is_open(&host("web")));
    assert!(!tree.is_open(&host("db")));
}

#[test]
fn this_computer_and_a_saved_host_are_different_nodes() {
    let tree = OpenBranches::new(true, false, vec![TreeNode::Host(HostRef::Local)]).unwrap();
    assert!(!tree.is_open(&TreeNode::Host(HostRef::Local)));
    assert!(tree.is_open(&host("local")));
}

#[test]
fn refuses_more_than_the_cap_and_duplicates() {
    let many = |n: usize| {
        (0..n)
            .map(|i| project(&format!("p{i}")))
            .collect::<Vec<_>>()
    };
    assert!(OpenBranches::new(true, false, many(MAX_FLIPPED)).is_ok());
    assert_eq!(
        OpenBranches::new(true, false, many(MAX_FLIPPED + 1)),
        Err(TreeError::TooMany)
    );
    assert_eq!(
        OpenBranches::new(true, false, vec![host("web"), project("a"), host("web")]),
        Err(TreeError::Duplicate)
    );
}
