// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::fmt::Write as _;

use tauminus_domain::sidebar::{Sidebar, SidebarForm};
use tauminus_domain::tree::TreeNode;
use tauminus_domain::{HostId, HostRef, ProjectId};

use super::*;
use crate::state::MemoryStateStore;

/// One line per part; the tree is the line `tree <hosts> <projects> <ids>`.
struct Lines;

impl LayoutCodec for Lines {
    fn open_branches(&self, layout: &str) -> Result<OpenBranches, String> {
        let line = layout
            .lines()
            .find_map(|l| l.strip_prefix("tree "))
            .ok_or("no tree")?;
        let mut words = line.split(' ');
        let flag = |w: Option<&str>| w == Some("1");
        let hosts = flag(words.next());
        let projects = flag(words.next());
        let flipped = words
            .filter(|w| !w.is_empty())
            .map(|w| match w.split_once(':') {
                Some(("h", "")) => Ok(TreeNode::Host(HostRef::Local)),
                Some(("h", id)) => Ok(TreeNode::Host(HostRef::Saved(
                    HostId::parse(id).map_err(|e| e.to_string())?,
                ))),
                Some(("p", id)) => Ok(TreeNode::Project(
                    ProjectId::parse(id).map_err(|e| e.to_string())?,
                )),
                _ => Err("bad node".to_owned()),
            })
            .collect::<Result<_, _>>()?;
        OpenBranches::new(hosts, projects, flipped).map_err(|e| e.to_string())
    }

    fn with_open_branches(
        &self,
        layout: Option<&str>,
        branches: &OpenBranches,
    ) -> Result<String, String> {
        let mut out: Vec<String> = layout
            .unwrap_or("")
            .lines()
            .filter(|l| !l.starts_with("tree "))
            .map(str::to_owned)
            .collect();
        let mut tree = format!(
            "tree {} {}",
            u8::from(branches.hosts_open()),
            u8::from(branches.projects_open())
        );
        for node in branches.flipped() {
            match node {
                TreeNode::Host(HostRef::Local) => tree.push_str(" h:"),
                TreeNode::Host(HostRef::Saved(id)) => {
                    let _ = write!(tree, " h:{id}");
                }
                TreeNode::Project(id) => {
                    let _ = write!(tree, " p:{id}");
                }
            }
        }
        out.push(tree);
        Ok(out.join("\n"))
    }

    fn sidebar(&self, layout: &str) -> Result<Option<Sidebar>, String> {
        let Some(line) = layout.lines().find_map(|l| l.strip_prefix("sidebar ")) else {
            return Ok(None);
        };
        let (form, width) = line.split_once(' ').ok_or("no width")?;
        let form = match form {
            "tree" => SidebarForm::Tree,
            "rail" => SidebarForm::Rail,
            _ => return Err("bad form".to_owned()),
        };
        let width: f64 = width.parse().map_err(|_| "bad width")?;
        Ok(Some(Sidebar::new(form, width)))
    }

    fn with_sidebar(&self, layout: Option<&str>, sidebar: &Sidebar) -> Result<String, String> {
        let mut out: Vec<String> = layout
            .unwrap_or("")
            .lines()
            .filter(|l| !l.starts_with("sidebar "))
            .map(str::to_owned)
            .collect();
        let form = match sidebar.form() {
            SidebarForm::Tree => "tree",
            SidebarForm::Rail => "rail",
        };
        out.push(format!("sidebar {form} {}", sidebar.width()));
        Ok(out.join("\n"))
    }
}

/// Refuses every write.
struct Full;

impl LayoutCodec for Full {
    fn open_branches(&self, _: &str) -> Result<OpenBranches, String> {
        Err("never".to_owned())
    }
    fn with_open_branches(&self, _: Option<&str>, _: &OpenBranches) -> Result<String, String> {
        Err("too large".to_owned())
    }
    fn sidebar(&self, _: &str) -> Result<Option<Sidebar>, String> {
        Err("never".to_owned())
    }
    fn with_sidebar(&self, _: Option<&str>, _: &Sidebar) -> Result<String, String> {
        Err("too large".to_owned())
    }
}

fn layouts(codec: Arc<dyn LayoutCodec>) -> (Arc<MemoryStateStore>, DeviceLayouts) {
    let store = Arc::new(MemoryStateStore::new());
    let state: Arc<dyn StateStore> = store.clone();
    (store, DeviceLayouts::new(state, codec))
}

fn sample() -> OpenBranches {
    OpenBranches::new(
        false,
        true,
        vec![
            TreeNode::Host(HostRef::Local),
            TreeNode::Host(HostRef::Saved(HostId::parse("web").unwrap())),
            TreeNode::Project(ProjectId::parse("api").unwrap()),
        ],
    )
    .unwrap()
}

#[tokio::test]
async fn a_device_without_a_layout_gets_hosts_open_and_tabs_closed() {
    let (_, layouts) = layouts(Arc::new(Lines));
    let tree = layouts.open_branches(DeviceClass::Desktop).await.unwrap();
    assert_eq!(tree, OpenBranches::default());
}

#[tokio::test]
async fn saved_branches_load_back_per_device_class() {
    let (_, layouts) = layouts(Arc::new(Lines));
    layouts
        .save_open_branches(DeviceClass::Desktop, &sample())
        .await
        .unwrap();
    assert_eq!(
        layouts.open_branches(DeviceClass::Desktop).await.unwrap(),
        sample()
    );
    assert_eq!(
        layouts.open_branches(DeviceClass::Phone).await.unwrap(),
        OpenBranches::default()
    );
}

#[tokio::test]
async fn a_save_keeps_the_other_parts_of_the_layout() {
    let (store, layouts) = layouts(Arc::new(Lines));
    store
        .put_layout(DeviceClass::Desktop, "inspector 320".to_owned())
        .await
        .unwrap();
    layouts
        .save_open_branches(DeviceClass::Desktop, &sample())
        .await
        .unwrap();
    layouts
        .save_open_branches(DeviceClass::Desktop, &OpenBranches::default())
        .await
        .unwrap();
    let text = store.layout(DeviceClass::Desktop).await.unwrap().unwrap();
    assert_eq!(text, "inspector 320\ntree 1 0");
}

#[tokio::test]
async fn an_unreadable_layout_loads_the_default_tree() {
    let (store, layouts) = layouts(Arc::new(Lines));
    store
        .put_layout(DeviceClass::Desktop, "tree 1 0 x:what".to_owned())
        .await
        .unwrap();
    assert_eq!(
        layouts.open_branches(DeviceClass::Desktop).await.unwrap(),
        OpenBranches::default()
    );
}

#[tokio::test]
async fn a_layout_that_cannot_be_written_is_an_error_and_nothing_is_stored() {
    let (store, layouts) = layouts(Arc::new(Full));
    let err = layouts
        .save_open_branches(DeviceClass::Desktop, &sample())
        .await
        .unwrap_err();
    assert_eq!(err, LayoutError::Encode("too large".to_owned()));
    assert_eq!(store.layout(DeviceClass::Desktop).await.unwrap(), None);
}

/// Writes a layout over the size `state.db` takes.
struct Huge;

impl LayoutCodec for Huge {
    fn open_branches(&self, _: &str) -> Result<OpenBranches, String> {
        Ok(OpenBranches::default())
    }
    fn with_open_branches(&self, _: Option<&str>, _: &OpenBranches) -> Result<String, String> {
        Ok("x".repeat(crate::state::MAX_LAYOUT_BYTES + 1))
    }
    fn sidebar(&self, _: &str) -> Result<Option<Sidebar>, String> {
        Ok(None)
    }
    fn with_sidebar(&self, _: Option<&str>, _: &Sidebar) -> Result<String, String> {
        Ok("x".repeat(crate::state::MAX_LAYOUT_BYTES + 1))
    }
}

#[tokio::test]
async fn a_layout_the_store_refuses_is_a_state_error() {
    let (store, layouts) = layouts(Arc::new(Huge));
    let err = layouts
        .save_open_branches(DeviceClass::Desktop, &sample())
        .await
        .unwrap_err();
    assert!(matches!(err, LayoutError::State(_)), "{err:?}");
    assert_eq!(store.layout(DeviceClass::Desktop).await.unwrap(), None);
}

fn rail() -> Sidebar {
    Sidebar::new(SidebarForm::Rail, 300.0)
}

#[tokio::test]
async fn a_device_without_a_layout_has_no_saved_sidebar() {
    let (_, layouts) = layouts(Arc::new(Lines));
    assert_eq!(layouts.sidebar(DeviceClass::Desktop).await.unwrap(), None);
}

#[tokio::test]
async fn a_saved_sidebar_loads_back_per_device_class() {
    let (_, layouts) = layouts(Arc::new(Lines));
    layouts
        .save_sidebar(DeviceClass::Desktop, &rail())
        .await
        .unwrap();
    assert_eq!(
        layouts.sidebar(DeviceClass::Desktop).await.unwrap(),
        Some(rail())
    );
    assert_eq!(layouts.sidebar(DeviceClass::Phone).await.unwrap(), None);
}

#[tokio::test]
async fn the_sidebar_and_the_tree_keep_each_other() {
    let (store, layouts) = layouts(Arc::new(Lines));
    layouts
        .save_open_branches(DeviceClass::Desktop, &sample())
        .await
        .unwrap();
    layouts
        .save_sidebar(DeviceClass::Desktop, &rail())
        .await
        .unwrap();
    layouts
        .save_open_branches(DeviceClass::Desktop, &OpenBranches::default())
        .await
        .unwrap();
    assert_eq!(
        layouts.sidebar(DeviceClass::Desktop).await.unwrap(),
        Some(rail())
    );
    let text = store.layout(DeviceClass::Desktop).await.unwrap().unwrap();
    assert_eq!(text, "sidebar rail 300\ntree 1 0");
}

#[tokio::test]
async fn a_saved_width_out_of_range_loads_clamped() {
    let (store, layouts) = layouts(Arc::new(Lines));
    store
        .put_layout(DeviceClass::Desktop, "sidebar tree 9000".to_owned())
        .await
        .unwrap();
    let sidebar = layouts
        .sidebar(DeviceClass::Desktop)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(sidebar.width(), tauminus_domain::sidebar::MAX_WIDTH);
}

#[tokio::test]
async fn an_unreadable_sidebar_loads_as_none_saved() {
    let (store, layouts) = layouts(Arc::new(Lines));
    store
        .put_layout(DeviceClass::Desktop, "sidebar hidden 200".to_owned())
        .await
        .unwrap();
    assert_eq!(layouts.sidebar(DeviceClass::Desktop).await.unwrap(), None);
}

#[tokio::test]
async fn a_sidebar_that_cannot_be_written_is_an_error_and_nothing_is_stored() {
    let (store, layouts) = layouts(Arc::new(Full));
    let err = layouts
        .save_sidebar(DeviceClass::Desktop, &rail())
        .await
        .unwrap_err();
    assert_eq!(err, LayoutError::Encode("too large".to_owned()));
    assert_eq!(store.layout(DeviceClass::Desktop).await.unwrap(), None);
}
