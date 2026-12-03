// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The sidebar's form and width on one device (spec 7.4, 7.5, ADR 0042).
//!
//! The sidebar is the full tree or the icon rail and never disappears. The
//! width is the tree's; the rail is always [`RAIL_WIDTH`] wide, so a switch
//! to the rail keeps the tree's width for the way back. A width out of
//! range, from an old or edited layout, is clamped instead of refused:
//! losing a width closes nothing, and the sidebar must still show.

/// Width of the icon rail in CSS px.
pub const RAIL_WIDTH: u16 = 60;
/// Narrowest tree in CSS px.
pub const MIN_WIDTH: u16 = 184;
/// Widest tree in CSS px.
pub const MAX_WIDTH: u16 = 420;
/// The tree's width on a device that saved none.
pub const DEFAULT_WIDTH: u16 = 256;

/// Which form the sidebar takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SidebarForm {
    #[default]
    Tree,
    Rail,
}

/// The sidebar of one device: its form and the tree's width.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sidebar {
    form: SidebarForm,
    width: u16,
}

impl Default for Sidebar {
    /// The tree, [`DEFAULT_WIDTH`] wide.
    fn default() -> Self {
        Self {
            form: SidebarForm::Tree,
            width: DEFAULT_WIDTH,
        }
    }
}

impl Sidebar {
    /// `width` rounded and clamped to [`MIN_WIDTH`, `MAX_WIDTH`]; a width
    /// that is not a number takes [`DEFAULT_WIDTH`]. O(1).
    #[must_use]
    pub fn new(form: SidebarForm, width: f64) -> Self {
        let width = if width.is_finite() {
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "in range after the clamp, so the cast loses nothing"
            )]
            let px = width
                .round()
                .clamp(f64::from(MIN_WIDTH), f64::from(MAX_WIDTH)) as u16;
            px
        } else {
            DEFAULT_WIDTH
        };
        Self { form, width }
    }

    #[must_use]
    pub fn form(&self) -> SidebarForm {
        self.form
    }

    /// The tree's width in CSS px, also while the rail shows.
    #[must_use]
    pub fn width(&self) -> u16 {
        self.width
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_is_the_tree_at_its_default_width() {
        let sidebar = Sidebar::default();
        assert_eq!(sidebar.form(), SidebarForm::Tree);
        assert_eq!(sidebar.width(), DEFAULT_WIDTH);
    }

    #[test]
    fn a_width_in_range_is_kept_rounded() {
        assert_eq!(Sidebar::new(SidebarForm::Rail, 300.4).width(), 300);
        assert_eq!(Sidebar::new(SidebarForm::Rail, 300.6).width(), 301);
        assert_eq!(Sidebar::new(SidebarForm::Tree, 184.0).width(), MIN_WIDTH);
        assert_eq!(Sidebar::new(SidebarForm::Tree, 420.0).width(), MAX_WIDTH);
    }

    #[test]
    fn a_width_out_of_range_is_clamped() {
        assert_eq!(Sidebar::new(SidebarForm::Tree, 0.0).width(), MIN_WIDTH);
        assert_eq!(Sidebar::new(SidebarForm::Tree, -5.0).width(), MIN_WIDTH);
        assert_eq!(Sidebar::new(SidebarForm::Tree, 99_999.0).width(), MAX_WIDTH);
        assert_eq!(Sidebar::new(SidebarForm::Tree, 1e300).width(), MAX_WIDTH);
    }

    #[test]
    fn a_width_that_is_not_a_number_takes_the_default() {
        for width in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(
                Sidebar::new(SidebarForm::Rail, width).width(),
                DEFAULT_WIDTH
            );
        }
    }

    #[test]
    fn the_form_is_kept() {
        assert_eq!(
            Sidebar::new(SidebarForm::Rail, 200.0).form(),
            SidebarForm::Rail
        );
    }
}
