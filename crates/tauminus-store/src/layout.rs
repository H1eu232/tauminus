// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The device layout as one JSON object. The sidebar tree sits under
//! `"tree"` and the sidebar's form and width under `"sidebar"`; other keys
//! belong to other parts of the layout and a save of one part writes the
//! others back unchanged.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tauminus_app::layout::LayoutCodec;
use tauminus_app::state::MAX_LAYOUT_BYTES;
use tauminus_domain::sidebar::{Sidebar, SidebarForm};
use tauminus_domain::tree::{OpenBranches, TreeNode};
use tauminus_domain::{HostId, HostRef, ProjectId};

const TREE: &str = "tree";
const SIDEBAR: &str = "sidebar";

/// Device layouts as JSON.
#[derive(Debug, Default, Clone, Copy)]
pub struct JsonLayouts;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TreeFile {
    hosts_open: bool,
    projects_open: bool,
    flipped: Vec<NodeFile>,
}

/// `{"form": "rail", "width": 256}`. The width is read as any number and
/// clamped, so an edited or older layout still shows a sidebar.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SidebarFile {
    form: FormFile,
    width: f64,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum FormFile {
    Tree,
    Rail,
}

/// Replaces `key` in `layout`, keeping its other keys, and checks the size.
fn with_part(layout: Option<&str>, key: &str, part: Value) -> Result<String, String> {
    // A layout that is not a JSON object cannot be kept; the part replaces it.
    let mut object: Map<String, Value> = layout
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or_default();
    object.insert(key.to_owned(), part);
    let text = serde_json::to_string(&object).map_err(|e| e.to_string())?;
    if text.len() > MAX_LAYOUT_BYTES {
        return Err(format!(
            "the layout would take {} bytes, more than {MAX_LAYOUT_BYTES}",
            text.len()
        ));
    }
    Ok(text)
}

/// `{"host": null}` is This computer.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
enum NodeFile {
    Host(Option<String>),
    Project(String),
}

impl LayoutCodec for JsonLayouts {
    fn open_branches(&self, layout: &str) -> Result<OpenBranches, String> {
        let mut object: Map<String, Value> =
            serde_json::from_str(layout).map_err(|e| e.to_string())?;
        let tree = object.remove(TREE).ok_or("the layout holds no tree")?;
        let tree: TreeFile = serde_json::from_value(tree).map_err(|e| e.to_string())?;
        let flipped = tree
            .flipped
            .into_iter()
            .map(|node| match node {
                NodeFile::Host(None) => Ok(TreeNode::Host(HostRef::Local)),
                NodeFile::Host(Some(id)) => HostId::parse(&id)
                    .map(|id| TreeNode::Host(HostRef::Saved(id)))
                    .map_err(|e| e.to_string()),
                NodeFile::Project(id) => ProjectId::parse(&id)
                    .map(TreeNode::Project)
                    .map_err(|e| e.to_string()),
            })
            .collect::<Result<Vec<_>, _>>()?;
        OpenBranches::new(tree.hosts_open, tree.projects_open, flipped).map_err(|e| e.to_string())
    }

    fn with_open_branches(
        &self,
        layout: Option<&str>,
        branches: &OpenBranches,
    ) -> Result<String, String> {
        let tree = TreeFile {
            hosts_open: branches.hosts_open(),
            projects_open: branches.projects_open(),
            flipped: branches
                .flipped()
                .iter()
                .map(|node| match node {
                    TreeNode::Host(HostRef::Local) => NodeFile::Host(None),
                    TreeNode::Host(HostRef::Saved(id)) => NodeFile::Host(Some(id.to_string())),
                    TreeNode::Project(id) => NodeFile::Project(id.to_string()),
                })
                .collect(),
        };
        with_part(
            layout,
            TREE,
            serde_json::to_value(tree).map_err(|e| e.to_string())?,
        )
    }

    fn sidebar(&self, layout: &str) -> Result<Option<Sidebar>, String> {
        let mut object: Map<String, Value> =
            serde_json::from_str(layout).map_err(|e| e.to_string())?;
        let Some(sidebar) = object.remove(SIDEBAR) else {
            return Ok(None);
        };
        let sidebar: SidebarFile = serde_json::from_value(sidebar).map_err(|e| e.to_string())?;
        let form = match sidebar.form {
            FormFile::Tree => SidebarForm::Tree,
            FormFile::Rail => SidebarForm::Rail,
        };
        Ok(Some(Sidebar::new(form, sidebar.width)))
    }

    fn with_sidebar(&self, layout: Option<&str>, sidebar: &Sidebar) -> Result<String, String> {
        let form = match sidebar.form() {
            SidebarForm::Tree => FormFile::Tree,
            SidebarForm::Rail => FormFile::Rail,
        };
        with_part(
            layout,
            SIDEBAR,
            serde_json::json!({ "form": form, "width": sidebar.width() }),
        )
    }
}

#[cfg(test)]
mod tests {
    use tauminus_domain::tree::MAX_FLIPPED;

    use super::*;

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

    #[test]
    fn the_tree_round_trips_as_json() {
        let text = JsonLayouts.with_open_branches(None, &sample()).unwrap();
        assert_eq!(
            text,
            r#"{"tree":{"flipped":[{"host":null},{"host":"web"},{"project":"api"}],"hostsOpen":false,"projectsOpen":true}}"#
        );
        assert_eq!(JsonLayouts.open_branches(&text).unwrap(), sample());
    }

    #[test]
    fn other_keys_of_the_layout_are_kept() {
        let before =
            r#"{"inspector":320,"tree":{"hostsOpen":true,"projectsOpen":false,"flipped":[]}}"#;
        let text = JsonLayouts
            .with_open_branches(Some(before), &sample())
            .unwrap();
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["inspector"], 320);
        assert_eq!(JsonLayouts.open_branches(&text).unwrap(), sample());
    }

    #[test]
    fn text_that_is_not_a_tree_is_refused() {
        for text in [
            "",
            "[]",
            "{}",
            r#"{"tree":{"hostsOpen":true,"projectsOpen":false}}"#,
            r#"{"tree":{"hostsOpen":true,"projectsOpen":false,"flipped":[{"host":"bad id"}]}}"#,
            r#"{"tree":{"hostsOpen":true,"projectsOpen":false,"flipped":[{"project":"a"},{"project":"a"}]}}"#,
            r#"{"tree":{"hostsOpen":true,"projectsOpen":false,"flipped":[],"extra":1}}"#,
        ] {
            assert!(JsonLayouts.open_branches(text).is_err(), "{text}");
        }
    }

    #[test]
    fn a_full_tree_of_the_longest_ids_fits_in_a_layout() {
        let flipped = (0..MAX_FLIPPED)
            .map(|i| {
                let id = format!("{i:0>64}");
                if i % 2 == 0 {
                    TreeNode::Host(HostRef::Saved(HostId::parse(&id).unwrap()))
                } else {
                    TreeNode::Project(ProjectId::parse(&id).unwrap())
                }
            })
            .collect();
        let tree = OpenBranches::new(true, false, flipped).unwrap();
        let text = JsonLayouts.with_open_branches(None, &tree).unwrap();
        assert!(text.len() <= MAX_LAYOUT_BYTES, "{}", text.len());
        assert_eq!(JsonLayouts.open_branches(&text).unwrap(), tree);
    }

    #[test]
    fn the_sidebar_round_trips_and_keeps_the_tree() {
        let tree = JsonLayouts.with_open_branches(None, &sample()).unwrap();
        let rail = Sidebar::new(SidebarForm::Rail, 300.0);
        let text = JsonLayouts.with_sidebar(Some(&tree), &rail).unwrap();
        assert_eq!(
            text,
            r#"{"sidebar":{"form":"rail","width":300},"tree":{"flipped":[{"host":null},{"host":"web"},{"project":"api"}],"hostsOpen":false,"projectsOpen":true}}"#
        );
        assert_eq!(JsonLayouts.sidebar(&text).unwrap(), Some(rail));
        assert_eq!(JsonLayouts.open_branches(&text).unwrap(), sample());
        // A save of the tree keeps the sidebar.
        let again = JsonLayouts
            .with_open_branches(Some(&text), &OpenBranches::default())
            .unwrap();
        assert_eq!(JsonLayouts.sidebar(&again).unwrap(), Some(rail));
    }

    #[test]
    fn a_layout_without_a_sidebar_has_none() {
        let tree = JsonLayouts.with_open_branches(None, &sample()).unwrap();
        assert_eq!(JsonLayouts.sidebar(&tree).unwrap(), None);
    }

    #[test]
    fn a_saved_width_out_of_range_is_clamped() {
        for (width, want) in [("1", 184), ("-40", 184), ("9000", 420), ("250.6", 251)] {
            let text = format!(r#"{{"sidebar":{{"form":"tree","width":{width}}}}}"#);
            let sidebar = JsonLayouts.sidebar(&text).unwrap().unwrap();
            assert_eq!(sidebar.width(), want, "{text}");
        }
    }

    #[test]
    fn text_that_is_not_a_sidebar_is_refused() {
        for text in [
            "",
            "[]",
            r#"{"sidebar":{"form":"hidden","width":200}}"#,
            r#"{"sidebar":{"form":"tree"}}"#,
            r#"{"sidebar":{"form":"tree","width":"wide"}}"#,
            r#"{"sidebar":{"form":"tree","width":200,"extra":1}}"#,
            r#"{"sidebar":true}"#,
        ] {
            assert!(JsonLayouts.sidebar(text).is_err(), "{text}");
        }
    }

    #[test]
    fn a_layout_over_the_cap_is_refused() {
        let before = format!(r#"{{"other":"{}"}}"#, "x".repeat(MAX_LAYOUT_BYTES));
        assert!(
            JsonLayouts
                .with_open_branches(Some(&before), &sample())
                .is_err()
        );
        assert!(
            JsonLayouts
                .with_sidebar(Some(&before), &Sidebar::default())
                .is_err()
        );
    }
}
