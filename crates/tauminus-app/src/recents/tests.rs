// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;
use crate::state::MemoryStateStore;

fn id(text: &str) -> ProjectId {
    ProjectId::parse(text).unwrap()
}

fn ids(list: &[ProjectId]) -> Vec<&str> {
    list.iter().map(ProjectId::as_str).collect()
}

const fn frozen() -> i64 {
    1_000
}

#[tokio::test]
async fn the_last_noted_project_comes_first_and_a_repeat_moves_it() {
    let recents = Recents::new(Arc::new(MemoryStateStore::new()));
    assert_eq!(ids(&recents.projects().await.unwrap()), [] as [&str; 0]);
    for p in ["api", "web", "docs", "api"] {
        recents.note_project(&id(p)).await.unwrap();
    }
    assert_eq!(
        ids(&recents.projects().await.unwrap()),
        ["api", "docs", "web"]
    );
}

#[tokio::test]
async fn notes_in_one_millisecond_keep_their_order() {
    // A stopped clock: each note still lands after the one before it.
    let recents = Recents::with_clock(Arc::new(MemoryStateStore::new()), frozen);
    for p in ["b", "a", "c"] {
        recents.note_project(&id(p)).await.unwrap();
    }
    assert_eq!(ids(&recents.projects().await.unwrap()), ["c", "a", "b"]);
}

#[tokio::test]
async fn a_clock_set_back_after_a_restart_still_puts_the_new_note_first() {
    let state = Arc::new(MemoryStateStore::new());
    state
        .push_recent(RecentRecord {
            kind: PROJECT_KIND.to_owned(),
            item: "old".to_owned(),
            used_ms: 5_000,
        })
        .await
        .unwrap();
    let recents = Recents::with_clock(state, frozen);
    recents.note_project(&id("new")).await.unwrap();
    assert_eq!(ids(&recents.projects().await.unwrap()), ["new", "old"]);
}

#[tokio::test]
async fn a_kept_time_far_past_the_clock_does_not_pin_every_later_note_to_the_end_of_time() {
    let state = Arc::new(MemoryStateStore::new());
    state
        .push_recent(RecentRecord {
            kind: PROJECT_KIND.to_owned(),
            item: "broken".to_owned(),
            used_ms: i64::MAX,
        })
        .await
        .unwrap();
    let recents = Recents::with_clock(Arc::clone(&state) as Arc<dyn StateStore>, frozen);
    for p in ["b", "a"] {
        recents.note_project(&id(p)).await.unwrap();
    }
    // The later notes keep their order below the broken row.
    assert_eq!(
        ids(&recents.projects().await.unwrap()),
        ["broken", "a", "b"]
    );
    let rows = state.recents(PROJECT_KIND.to_owned()).await.unwrap();
    assert_eq!(rows[2].used_ms, frozen() + MAX_CLOCK_AHEAD_MS + 1);
    assert_eq!(rows[1].used_ms, frozen() + MAX_CLOCK_AHEAD_MS + 2);
}

#[tokio::test]
async fn home_is_never_kept() {
    let recents = Recents::new(Arc::new(MemoryStateStore::new()));
    recents.note_project(&ProjectId::home()).await.unwrap();
    assert_eq!(ids(&recents.projects().await.unwrap()), [] as [&str; 0]);
}

#[tokio::test]
async fn rows_that_are_not_project_ids_are_skipped() {
    let state = Arc::new(MemoryStateStore::new());
    for (item, used_ms) in [("not an id", 3), ("home", 2), ("api", 1)] {
        state
            .push_recent(RecentRecord {
                kind: PROJECT_KIND.to_owned(),
                item: item.to_owned(),
                used_ms,
            })
            .await
            .unwrap();
    }
    let recents = Recents::new(state);
    assert_eq!(ids(&recents.projects().await.unwrap()), ["api"]);
}

#[tokio::test]
async fn other_kinds_are_left_alone() {
    let state = Arc::new(MemoryStateStore::new());
    state
        .push_recent(RecentRecord {
            kind: "host".to_owned(),
            item: "web".to_owned(),
            used_ms: 1,
        })
        .await
        .unwrap();
    let recents = Recents::new(Arc::clone(&state) as Arc<dyn StateStore>);
    recents.note_project(&id("api")).await.unwrap();
    assert_eq!(ids(&recents.projects().await.unwrap()), ["api"]);
    assert_eq!(state.recents("host".to_owned()).await.unwrap().len(), 1);
}
