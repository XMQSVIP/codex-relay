use super::*;
use serde_json::json;
use tokio::{
    sync::oneshot,
    time::{advance, timeout},
};

fn value(text: &str) -> Config {
    Config::parse(json!({"is_enabled":true,"prompt":text,"private_field":"must-not-be-saved"}))
        .unwrap()
}
fn setup() -> (tempfile::TempDir, Uuid, Arc<Slot>) {
    let dir = tempfile::tempdir().unwrap();
    let id = Uuid::new_v4();
    std::fs::create_dir(dir.path().join(id.to_string())).unwrap();
    let slot = Cache::default()
        .slot(dir.path(), id, "route".into())
        .unwrap();
    (dir, id, slot)
}
fn seed(slot: &Slot, age: u64) -> Snapshot {
    let saved = Snapshot {
        scope: slot.scope.clone(),
        fetched_at_ms: crate::now_ms() - age,
        config: value("old"),
    };
    saved.save(&slot.path).unwrap();
    saved
}
async fn unexpected() -> Result<Config> {
    panic!("unexpected upstream refresh")
}

#[test]
fn exact_boundaries_and_clock_rollback() {
    let (_dir, _, slot) = setup();
    let saved = seed(&slot, 0);
    let at = saved.fetched_at_ms;
    assert_eq!(saved.age(at - 1), None);
    assert!(saved.age(at + DAY_MS - 1).unwrap() < DAY_MS);
    assert_eq!(saved.age(at + DAY_MS), Some(DAY_MS));
    assert_eq!(saved.age(at + MAX_AGE_MS - 1), Some(MAX_AGE_MS - 1));
    assert_eq!(saved.age(at + MAX_AGE_MS), None);
}

#[tokio::test]
async fn restart_reuses_only_the_same_account_and_generation() {
    let (dir, id, slot) = setup();
    let tasks = TaskTracker::new();
    slot.clone()
        .get(&tasks, async { Ok(value("persisted")) })
        .await
        .unwrap();
    let bytes = std::fs::read_to_string(&slot.path).unwrap();
    assert!(!bytes.contains("must-not-be-saved"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&slot.path).unwrap().permissions().mode() & 0o077,
            0
        );
    }
    let cache = Cache::default();
    let restored = cache.slot(dir.path(), id, "route".into()).unwrap();
    assert_eq!(
        restored.get(&tasks, unexpected()).await.unwrap().prompt,
        "persisted"
    );
    let new = cache.slot(dir.path(), id, "new-binding".into()).unwrap();
    assert!(new.get(&tasks, async { Err(unavailable()) }).await.is_err());
    let other = cache
        .slot(dir.path(), Uuid::new_v4(), "other-account".into())
        .unwrap();
    assert!(
        other
            .get(&tasks, async { Err(unavailable()) })
            .await
            .is_err()
    );
}

#[tokio::test]
async fn stale_readers_return_immediately_and_share_one_background_refresh() {
    let (_dir, _, slot) = setup();
    seed(&slot, DAY_MS);
    let tasks = TaskTracker::new();
    let (started, ready) = oneshot::channel();
    let (release, wait) = oneshot::channel();
    let first = slot.clone().get(&tasks, async move {
        started.send(()).unwrap();
        wait.await.unwrap();
        Ok(value("updated"))
    });
    let limit = Duration::from_secs(2);
    let simultaneous = slot.clone().get(&tasks, unexpected());
    let (a, b) = timeout(limit, async { tokio::join!(biased; first, simultaneous) })
        .await
        .unwrap();
    assert_eq!(a.unwrap().prompt, "old");
    assert_eq!(b.unwrap().prompt, "old");
    timeout(limit, ready).await.unwrap().unwrap();
    for _ in 0..4 {
        let next = slot.clone().get(&tasks, unexpected());
        assert_eq!(timeout(limit, next).await.unwrap().unwrap().prompt, "old");
    }
    assert_eq!(tasks.len(), 1);
    release.send(()).unwrap();
    tasks.close();
    timeout(limit, tasks.wait()).await.unwrap();
    assert_eq!(
        slot.clone().get(&tasks, unexpected()).await.unwrap().prompt,
        "updated"
    );
    assert_eq!(
        Snapshot::read(&slot.path, &slot.scope)
            .unwrap()
            .config
            .prompt,
        "updated"
    );
}

#[tokio::test]
async fn late_refresh_cannot_overwrite_a_new_login() {
    let (dir, id, _) = setup();
    let cache = Cache::default();
    let first = cache.slot(dir.path(), id, "first".into()).unwrap();
    seed(&first, DAY_MS);
    let tasks = TaskTracker::new();
    let (release, wait) = oneshot::channel();
    let stale = first
        .get(&tasks, async move {
            wait.await.unwrap();
            Ok(value("late"))
        })
        .await
        .unwrap();
    assert_eq!(stale.prompt, "old");
    let second = cache.slot(dir.path(), id, "second".into()).unwrap();
    second
        .get(&tasks, async { Ok(value("current")) })
        .await
        .unwrap();
    release.send(()).unwrap();
    tasks.close();
    tasks.wait().await;
    let restored = Cache::default()
        .slot(dir.path(), id, "second".into())
        .unwrap();
    assert_eq!(
        restored.get(&tasks, unexpected()).await.unwrap().prompt,
        "current"
    );
}

#[tokio::test]
async fn cancelled_cold_fetch_releases_the_next_reader() {
    let (_dir, _, slot) = setup();
    let tasks = TaskTracker::new();
    let (started, ready) = oneshot::channel();
    let first = slot.clone().get(&tasks, async move {
        started.send(()).unwrap();
        std::future::pending().await
    });
    tokio::select! {
        _ = first => panic!("pending fetch completed"),
        result = ready => result.unwrap(),
    }
    let next = slot.get(&tasks, async { Ok(value("retry")) });
    let result = timeout(Duration::from_secs(2), next)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.prompt, "retry");
}

#[tokio::test]
async fn failed_persistence_keeps_memory_and_never_recreates_an_account() {
    let (_dir, _, slot) = setup();
    let tasks = TaskTracker::new();
    let directory = slot.path.parent().unwrap();
    std::fs::remove_dir(directory).unwrap();
    slot.clone()
        .get(&tasks, async { Ok(value("memory")) })
        .await
        .unwrap();
    assert!(!directory.exists());
    assert_eq!(
        slot.get(&tasks, unexpected()).await.unwrap().prompt,
        "memory"
    );
}

#[tokio::test(start_paused = true)]
async fn failed_refresh_preserves_age_and_retries_after_backoff() {
    let (_dir, _, slot) = setup();
    let old = seed(&slot, DAY_MS * 6);
    let tasks = TaskTracker::new();
    let stale = slot
        .clone()
        .get(&tasks, async { Err(unavailable()) })
        .await
        .unwrap();
    assert_eq!(stale.prompt, "old");
    tasks.close();
    tasks.wait().await;
    assert_eq!(slot.current().unwrap().0.fetched_at_ms, old.fetched_at_ms);
    assert_eq!(
        Snapshot::read(&slot.path, &slot.scope)
            .unwrap()
            .fetched_at_ms,
        old.fetched_at_ms
    );
    advance(Duration::from_secs(899)).await;
    assert_eq!(
        slot.clone().get(&tasks, unexpected()).await.unwrap().prompt,
        "old"
    );
    assert!(tasks.is_empty());
    advance(Duration::from_secs(1)).await;
    let tasks = TaskTracker::new();
    assert_eq!(
        slot.clone()
            .get(&tasks, async { Ok(value("new")) })
            .await
            .unwrap()
            .prompt,
        "old"
    );
    tasks.close();
    tasks.wait().await;
    assert_eq!(slot.current().unwrap().0.config.prompt, "new");
}

#[tokio::test(start_paused = true)]
async fn expired_or_invalid_disk_cache_cannot_rescue_a_failed_cold_fetch() {
    let (dir, id, slot) = setup();
    let tasks = TaskTracker::new();
    seed(&slot, MAX_AGE_MS);
    assert!(
        slot.clone()
            .get(&tasks, async { Err(unavailable()) })
            .await
            .is_err()
    );
    assert!(slot.clone().get(&tasks, unexpected()).await.is_err());
    advance(Duration::from_secs(15)).await;
    assert_eq!(
        slot.clone()
            .get(&tasks, async { Ok(value("fresh")) })
            .await
            .unwrap()
            .prompt,
        "fresh"
    );
    for bad in [b"not json".to_vec(), vec![b' '; MAX_FILE as usize + 1]] {
        std::fs::write(&slot.path, bad).unwrap();
        let empty = Cache::default()
            .slot(dir.path(), id, "route".into())
            .unwrap();
        assert!(
            empty
                .get(&tasks, async { Err(unavailable()) })
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn sample_requires_fresh_policy_and_reuses_one_refresh() {
    let (_dir, _, slot) = setup();
    seed(&slot, DAY_MS + 1);
    assert!(
        slot.clone()
            .policy(async { Err(unavailable()) })
            .await
            .is_err()
    );
    assert!(slot.clone().policy(unexpected()).await.is_err());
    assert_eq!(
        slot.clone()
            .get(&TaskTracker::new(), unexpected())
            .await
            .unwrap()
            .prompt,
        "old"
    );
    let (_dir, _, slot) = setup();
    let (a, b) = tokio::join!(
        slot.clone().policy(async { Ok(value("new")) }),
        slot.clone().policy(async { Ok(value("newer")) })
    );
    assert_eq!(a.unwrap().prompt, b.unwrap().prompt);
}
