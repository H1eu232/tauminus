// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use tauminus_domain::forge::{AVATAR_LIFETIME_MS, FAILED_LIFETIME_MS, MAX_AVATAR_BYTES};
use tauminus_domain::settings::{Registry, Scope, Value};

use super::*;
use crate::settings::MemorySettingsStore;
use crate::state::MemoryStateStore;

/// A 1 by 1 grey PNG that decodes.
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR\0\0\0\x01\0\0\0\x01\x08\0\0\0\0:~\x9bU\0\0\0\x0aIDATx\xdach\0\0\0\x82\0\x81\xdaE\x08;\0\0\0\0IEND\xaeB`\x82";
/// A 2 by 2 lossless WebP that decodes.
const WEBP: &[u8] =
    b"RIFF\x1e\0\0\0WEBPVP8L\x11\0\0\0/\x01@\0\0\x07P\x9e\"\xd7\xa3\xff\x81\x88\xe8\x7f\0\0";
/// The PNG signature and nothing after it: sniffed as a PNG, but a webview
/// cannot draw it.
const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
/// Permits of an open gate.
const OPEN: usize = 1 << 20;
/// The clock at the start of a test: 2026-12-01.
const T0: u64 = 1_796_083_200_000;

/// Answers every fetch with `answer` after `gate` opens, and counts them.
struct FakeSource {
    answer: StdMutex<Result<Vec<u8>, AvatarFetchError>>,
    calls: AtomicUsize,
    owners: StdMutex<Vec<String>>,
    gate: tokio::sync::Semaphore,
}

impl FakeSource {
    fn new(answer: Result<Vec<u8>, AvatarFetchError>) -> Self {
        Self {
            answer: StdMutex::new(answer),
            calls: AtomicUsize::new(0),
            owners: StdMutex::default(),
            gate: tokio::sync::Semaphore::new(OPEN),
        }
    }

    fn answer(&self, answer: Result<Vec<u8>, AvatarFetchError>) {
        *self.answer.lock().unwrap() = answer;
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl AvatarSource for FakeSource {
    fn fetch<'a>(
        &'a self,
        owner: &'a GithubOwner,
    ) -> BoxFuture<'a, Result<Vec<u8>, AvatarFetchError>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.owners.lock().unwrap().push(owner.as_str().to_owned());
            let _open = self.gate.acquire().await.unwrap();
            self.answer.lock().unwrap().clone()
        })
    }
}

#[derive(Default)]
struct MemoryCache {
    entries: StdMutex<HashMap<GithubOwner, CachedAvatar>>,
    loads: AtomicUsize,
}

impl AvatarCache for MemoryCache {
    fn load<'a>(&'a self, owner: &'a GithubOwner) -> BoxFuture<'a, Option<CachedAvatar>> {
        self.loads.fetch_add(1, Ordering::SeqCst);
        let found = self.entries.lock().unwrap().get(owner).cloned();
        Box::pin(async move { found })
    }

    fn save<'a>(&'a self, owner: &'a GithubOwner, entry: &'a CachedAvatar) -> BoxFuture<'a, ()> {
        self.entries
            .lock()
            .unwrap()
            .insert(owner.clone(), entry.clone());
        Box::pin(async {})
    }
}

#[derive(Default)]
struct ManualClock(AtomicU64);

impl ManualClock {
    fn advance(&self, ms: u64) {
        self.0.fetch_add(ms, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn unix_ms(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

struct Switch(AtomicBool);

impl AvatarSwitch for Switch {
    fn enabled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

struct Rig {
    source: Arc<FakeSource>,
    cache: Arc<MemoryCache>,
    clock: Arc<ManualClock>,
    switch: Arc<Switch>,
    avatars: Arc<Avatars>,
}

fn rig(answer: Result<Vec<u8>, AvatarFetchError>) -> Rig {
    let source = Arc::new(FakeSource::new(answer));
    let cache = Arc::new(MemoryCache::default());
    let clock = Arc::new(ManualClock(AtomicU64::new(T0)));
    let switch = Arc::new(Switch(AtomicBool::new(true)));
    let avatars = Arc::new(Avatars::new(
        source.clone(),
        cache.clone(),
        clock.clone(),
        switch.clone(),
    ));
    // The owners these tests ask for, as project lookups would note them.
    for name in ["octo", "a", "b"] {
        avatars.note(&owner(name));
    }
    Rig {
        source,
        cache,
        clock,
        switch,
        avatars,
    }
}

fn owner(name: &str) -> GithubOwner {
    GithubOwner::parse(name).unwrap()
}

#[tokio::test]
async fn an_avatar_is_fetched_once_and_then_served_from_memory() {
    let r = rig(Ok(PNG.to_vec()));
    let first = r.avatars.avatar(&owner("octo")).await.unwrap();
    assert_eq!(first.bytes(), PNG);
    assert!(r.avatars.avatar(&owner("Octo")).await.is_some());
    assert_eq!(r.source.calls(), 1);
    assert_eq!(*r.source.owners.lock().unwrap(), ["octo"]);
    // Written to disk with the time it was fetched.
    let saved = r.cache.entries.lock().unwrap()[&owner("octo")].clone();
    assert_eq!(saved.fetched_ms, T0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_projects_of_one_owner_cause_one_request() {
    let r = rig(Ok(PNG.to_vec()));
    // Hold every fetch until all callers are waiting.
    assert_eq!(r.source.gate.forget_permits(OPEN), OPEN);
    let calls: Vec<_> = (0..8)
        .map(|_| {
            let avatars = Arc::clone(&r.avatars);
            tokio::spawn(async move { avatars.avatar(&owner("octo")).await })
        })
        .collect();
    while r.source.calls() == 0 {
        tokio::task::yield_now().await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    r.source.gate.add_permits(OPEN);
    for call in calls {
        assert!(call.await.unwrap().is_some());
    }
    assert_eq!(r.source.calls(), 1);
    assert_eq!(r.cache.loads.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn different_owners_are_fetched_separately() {
    let r = rig(Ok(PNG.to_vec()));
    r.avatars.avatar(&owner("a")).await;
    r.avatars.avatar(&owner("b")).await;
    assert_eq!(r.source.calls(), 2);
}

#[tokio::test]
async fn with_the_switch_off_no_request_leaves_and_nothing_is_read() {
    let r = rig(Ok(PNG.to_vec()));
    r.switch.0.store(false, Ordering::SeqCst);
    assert!(r.avatars.avatar(&owner("octo")).await.is_none());
    assert_eq!(r.source.calls(), 0);
    assert_eq!(r.cache.loads.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn with_the_setting_off_no_request_leaves_the_backend() {
    let book = Arc::new(
        SettingsBook::open(
            Registry::builtin(),
            Arc::new(MemorySettingsStore::new()),
            Arc::new(MemoryStateStore::new()),
        )
        .await
        .unwrap(),
    );
    let source = Arc::new(FakeSource::new(Ok(PNG.to_vec())));
    let avatars = Avatars::new(
        source.clone(),
        Arc::new(MemoryCache::default()),
        Arc::new(ManualClock::default()),
        book.clone(),
    );
    avatars.note(&owner("a"));
    avatars.note(&owner("b"));
    // On by default.
    assert!(avatars.avatar(&owner("a")).await.is_some());
    assert_eq!(source.calls(), 1);
    book.write(&Scope::App, AVATARS_SETTING, Value::Bool(false))
        .await
        .unwrap();
    assert!(avatars.avatar(&owner("a")).await.is_none());
    assert!(avatars.avatar(&owner("b")).await.is_none());
    assert_eq!(source.calls(), 1);
}

#[tokio::test]
async fn a_failed_fetch_is_cached_as_failed_for_one_hour() {
    let r = rig(Err(AvatarFetchError::Failed("could not connect".into())));
    assert!(r.avatars.avatar(&owner("octo")).await.is_none());
    let saved = r.cache.entries.lock().unwrap()[&owner("octo")].clone();
    assert_eq!(saved.image, None);
    r.source.answer(Ok(PNG.to_vec()));
    r.clock.advance(FAILED_LIFETIME_MS - 1);
    assert!(r.avatars.avatar(&owner("octo")).await.is_none());
    assert_eq!(r.source.calls(), 1);
    r.clock.advance(1);
    assert!(r.avatars.avatar(&owner("octo")).await.is_some());
    assert_eq!(r.source.calls(), 2);
}

#[tokio::test]
async fn a_complete_response_that_does_not_decode_is_cached_as_failed_for_one_hour() {
    // An HTTP 200 whose body is the PNG signature alone.
    let r = rig(Ok(PNG_SIGNATURE.to_vec()));
    assert!(r.avatars.avatar(&owner("octo")).await.is_none());
    let saved = r.cache.entries.lock().unwrap()[&owner("octo")].clone();
    assert_eq!(
        saved,
        CachedAvatar {
            fetched_ms: T0,
            image: None
        }
    );
    // Just before the hour it is still the failure, and no request leaves.
    r.source.answer(Ok(PNG.to_vec()));
    r.clock.advance(FAILED_LIFETIME_MS - 1);
    assert!(r.avatars.avatar(&owner("octo")).await.is_none());
    assert_eq!(r.source.calls(), 1);
    // At the hour it is asked again.
    r.clock.advance(1);
    assert_eq!(r.avatars.avatar(&owner("octo")).await.unwrap().bytes(), PNG);
    assert_eq!(r.source.calls(), 2);
}

#[tokio::test]
async fn the_cache_entry_expires_after_seven_days_and_is_refetched_on_next_use() {
    let r = rig(Ok(PNG.to_vec()));
    r.avatars.avatar(&owner("octo")).await;
    r.clock.advance(AVATAR_LIFETIME_MS - 1);
    r.avatars.avatar(&owner("octo")).await;
    assert_eq!(r.source.calls(), 1);
    r.clock.advance(1);
    assert!(r.avatars.avatar(&owner("octo")).await.is_some());
    assert_eq!(r.source.calls(), 2);
    assert_eq!(
        r.cache.entries.lock().unwrap()[&owner("octo")].fetched_ms,
        T0 + AVATAR_LIFETIME_MS
    );
}

#[tokio::test]
async fn a_fresh_entry_on_disk_is_used_without_a_request_after_restart() {
    let r = rig(Ok(PNG.to_vec()));
    let image = Arc::new(AvatarImage::check(PNG.to_vec()).unwrap());
    r.cache.entries.lock().unwrap().insert(
        owner("octo"),
        CachedAvatar {
            fetched_ms: T0 - AVATAR_LIFETIME_MS + 10,
            image: Some(image),
        },
    );
    assert!(r.avatars.avatar(&owner("octo")).await.is_some());
    assert_eq!(r.source.calls(), 0);
    r.clock.advance(10);
    assert!(r.avatars.avatar(&owner("octo")).await.is_some());
    assert_eq!(r.source.calls(), 1);
}

#[tokio::test]
async fn only_png_jpeg_or_webp_under_512_kib_is_accepted_and_anything_else_counts_as_failed() {
    // Exactly 512 KiB is too large; one byte less is kept.
    let mut too_big = PNG.to_vec();
    too_big.resize(512 * 1024, 0);
    let mut largest = PNG.to_vec();
    largest.resize(MAX_AVATAR_BYTES, 0);
    assert_eq!(largest.len(), 512 * 1024 - 1);
    for bad in [
        Ok(b"GIF89a".to_vec()),
        Ok(b"<svg/>".to_vec()),
        Ok(too_big),
        Ok(PNG_SIGNATURE.to_vec()),
        Ok(vec![0xff, 0xd8, 0xff, 0xdb]),
        Ok(b"RIFF\0\0\0\0WEBPVP8 ".to_vec()),
        Ok(PNG[..PNG.len() - 13].to_vec()),
        Err(AvatarFetchError::TooLarge),
        Err(AvatarFetchError::NotAnImage),
    ] {
        let r = rig(bad);
        assert!(r.avatars.avatar(&owner("octo")).await.is_none());
        // Cached as failed: the next call within the hour makes no request.
        assert!(r.avatars.avatar(&owner("octo")).await.is_none());
        assert_eq!(r.source.calls(), 1);
        assert_eq!(r.cache.entries.lock().unwrap()[&owner("octo")].image, None);
    }
    // JPEG and the other WebP forms are decoded in the domain's tests.
    for good in [largest, PNG.to_vec(), WEBP.to_vec()] {
        let r = rig(Ok(good));
        assert!(r.avatars.avatar(&owner("octo")).await.is_some());
    }
}

#[tokio::test]
async fn an_owner_no_project_named_gets_nothing_and_causes_no_request() {
    let r = rig(Ok(PNG.to_vec()));
    assert!(r.avatars.avatar(&owner("someone-else")).await.is_none());
    assert_eq!(r.source.calls(), 0);
    assert_eq!(r.cache.loads.load(Ordering::SeqCst), 0);
    r.avatars.note(&owner("someone-else"));
    assert!(r.avatars.avatar(&owner("someone-else")).await.is_some());
    assert_eq!(r.source.calls(), 1);
}

#[tokio::test]
async fn at_most_max_owners_are_kept_and_the_first_noted_goes_first() {
    let r = rig(Ok(PNG.to_vec()));
    // The rig noted octo, a and b; fill up to the cap.
    for i in 3..MAX_OWNERS {
        r.avatars.note(&owner(&format!("o{i}")));
    }
    assert!(r.avatars.avatar(&owner("octo")).await.is_some());
    // Noting octo again does not move it or add a slot.
    r.avatars.note(&owner("octo"));
    r.avatars.note(&owner("newcomer"));
    {
        let noted = r.avatars.noted.lock().unwrap();
        assert_eq!(noted.slots.len(), MAX_OWNERS);
        assert_eq!(noted.order.len(), MAX_OWNERS);
    }
    // octo was noted first, so it went, with its image.
    let calls = r.source.calls();
    assert!(r.avatars.avatar(&owner("octo")).await.is_none());
    assert_eq!(r.source.calls(), calls);
    assert!(r.avatars.avatar(&owner("newcomer")).await.is_some());
}
