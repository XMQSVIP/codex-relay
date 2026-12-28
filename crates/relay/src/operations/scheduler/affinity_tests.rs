use super::tests::{request, selected, setup};
use super::*;

fn routed(digest: u8) -> RoutingRequest {
    RoutingRequest {
        soft_affinity: Some(SoftAffinity::Conversation([digest; 32])),
        ..request()
    }
}

#[test]
fn model_switch_shares_explicit_affinity_and_keeps_weak_hints_separate() {
    if !crate::native_cache::enabled() {
        return;
    }
    let (_temp, ops, access) = setup();
    let a = Uuid::from_u128(10);
    let b = Uuid::from_u128(20);
    let mut inner = ops.inner.lock().unwrap();
    let now = Instant::now();
    let weak = RoutingRequest {
        soft_affinity: Some(SoftAffinity::Model([1; 32])),
        ..request()
    };
    commit_affinity(&mut inner, &access, &routed(1), a, now);
    commit_affinity(&mut inner, &access, &weak, b, now);
    assert_eq!(selected(&inner, &access, &weak).0, b);
    let switched = RoutingRequest {
        model: "other".into(),
        ..routed(1)
    };
    let (id, decision) = selected(&inner, &access, &switched);
    assert_eq!((id, decision.affinity), (a, "hit"));
    let other_weak = RoutingRequest {
        model: switched.model.clone(),
        ..weak
    };
    assert_eq!(
        selected(&inner, &access, &other_weak).1.affinity,
        "notFound"
    );
    let child = RoutingRequest {
        model: switched.model.clone(),
        parent_affinity: Some([1; 32]),
        ..routed(2)
    };
    assert_eq!(selected(&inner, &access, &child).1.affinity, "notFound");
    commit_affinity(&mut inner, &access, &switched, a, now);
    assert_eq!(selected(&inner, &access, &child).1.affinity, "hit");
    assert_eq!(selected(&inner, &access, &routed(1)).0, a);
    assert_eq!(inner.runtime.scheduling.affinities.len(), 2);
}

#[tokio::test(start_paused = true)]
async fn target_model_capability_precedes_cross_model_affinity_and_wait() {
    use crate::operations::{Feature, NativeCapabilities};
    if !crate::native_cache::enabled() {
        return;
    }
    let (_temp, ops, access) = setup();
    let first = ops.acquire_inference(&access, routed(1)).await.unwrap();
    let home = first.account_id.unwrap();
    let other = [Uuid::from_u128(10), Uuid::from_u128(20)]
        .into_iter()
        .find(|id| *id != home)
        .unwrap();
    let provider = ops.configured_provider(other).unwrap();
    ops.inner.lock().unwrap().runtime.catalogs.insert(
        other,
        NativeCapabilities {
            provider: runtime::fingerprint(&provider),
            checked_at: crate::now_ms(),
            models: vec![serde_json::json!({"id":"other", "inputModalities":["text", "image"]})],
            ..Default::default()
        },
    );
    let switched = || RoutingRequest {
        model: "other".into(),
        features: vec![Feature::ImageInput],
        ..routed(1)
    };
    let start = tokio::time::Instant::now();
    let spill = ops.acquire_inference(&access, switched()).await.unwrap();
    assert_eq!(spill.account_id, Some(other));
    assert_eq!(start.elapsed(), Duration::ZERO);
    drop((first, spill));
    let inner = ops.inner.lock().unwrap();
    let (id, decision) = selected(&inner, &access, &switched());
    assert_eq!((id, decision.affinity), (other, "unavailable"));
    assert_eq!(selected(&inner, &access, &routed(1)).0, home);
}

#[tokio::test(start_paused = true)]
async fn first_admission_binds_before_completion_and_spillover_preserves_home() {
    if !crate::native_cache::enabled() {
        return;
    }
    let (_temp, ops, access) = setup();
    let r = routed(1);
    let key = AffinityKey::conversation(&access, [1; 32]);
    let first = ops.acquire_inference(&access, r).await.unwrap();
    let home = first.account_id.unwrap();
    let (revision, expiry) = {
        let inner = ops.inner.lock().unwrap();
        let e = &inner.runtime.scheduling.affinities[&key];
        (e.revision, e.expires)
    };
    let started = tokio::time::Instant::now();
    let switched = RoutingRequest {
        model: "other".into(),
        ..routed(1)
    };
    let spill = ops.acquire_inference(&access, switched).await.unwrap();
    assert_eq!(started.elapsed(), Duration::from_secs(5));
    assert_ne!(spill.account_id, Some(home));
    {
        let inner = ops.inner.lock().unwrap();
        let e = &inner.runtime.scheduling.affinities[&key];
        assert_eq!((e.account, e.revision), (home, revision));
        assert_eq!(e.parent_model.as_deref(), Some("m"));
        assert_eq!(inner.runtime.scheduling.affinities.len(), 1);
        assert!(e.expires > expiry);
    }
    spill.complete(Ok(())).unwrap();
    drop(first);
    let returned = ops.acquire_inference(&access, routed(1)).await.unwrap();
    assert_eq!(returned.account_id, Some(home));
    drop(returned);
}

#[tokio::test(start_paused = true)]
async fn children_inherit_once_and_never_create_or_renew_parent_bindings() {
    if !crate::native_cache::enabled() {
        return;
    }
    let (_temp, ops, access) = setup();
    let parent = ops.acquire_inference(&access, routed(1)).await.unwrap();
    let home = parent.account_id;
    let parent_key = AffinityKey::conversation(&access, [1; 32]);
    let parent_expiry =
        ops.inner.lock().unwrap().runtime.scheduling.affinities[&parent_key].expires;
    let child = RoutingRequest {
        parent_affinity: Some([1; 32]),
        ..routed(2)
    };
    // A full parent gets one wait budget. The fallback becomes the child's home.
    let start = tokio::time::Instant::now();
    let lease = ops.acquire_inference(&access, child.clone()).await.unwrap();
    assert_eq!(start.elapsed(), Duration::from_secs(5));
    let child_home = lease.account_id;
    assert_ne!(home, child_home);
    drop((parent, lease));
    for model in ["m", "other"] {
        let next = RoutingRequest {
            id: Uuid::new_v4(),
            model: model.into(),
            ..child.clone()
        };
        let lease = ops.acquire_inference(&access, next).await.unwrap();
        assert_eq!(lease.account_id, child_home);
    }
    // A different, unbound child inherits an available parent regardless of cursor.
    ops.inner
        .lock()
        .unwrap()
        .cursor
        .insert(access.group_id, home.unwrap());
    let inherited = ops
        .acquire_inference(
            &access,
            RoutingRequest {
                parent_affinity: Some([1; 32]),
                ..routed(3)
            },
        )
        .await
        .unwrap();
    assert_eq!(inherited.account_id, home);
    drop(inherited);
    let unknown = ops
        .acquire_inference(
            &access,
            RoutingRequest {
                parent_affinity: Some([9; 32]),
                ..routed(4)
            },
        )
        .await
        .unwrap();
    drop(unknown);
    let inner = ops.inner.lock().unwrap();
    assert_eq!(
        inner.runtime.scheduling.affinities[&parent_key].expires,
        parent_expiry
    );
    assert!(
        !inner
            .runtime
            .scheduling
            .affinities
            .contains_key(&AffinityKey::conversation(&access, [9; 32]))
    );
}

#[tokio::test(start_paused = true)]
async fn new_child_waits_without_claiming_capacity_and_takes_released_parent_slot() {
    if !crate::native_cache::enabled() {
        return;
    }
    let (_temp, ops, access) = setup();
    let parent = ops.acquire_inference(&access, routed(1)).await.unwrap();
    let home = parent.account_id;
    let child = RoutingRequest {
        parent_affinity: Some([1; 32]),
        reasoning_effort: Some("disabled".into()),
        ..routed(2)
    };
    let start = tokio::time::Instant::now();
    let mut waiting = Box::pin(ops.acquire_inference(&access, child));
    assert!(futures_util::poll!(&mut waiting).is_pending());
    assert_eq!(ops.snapshot()["queued"], 1);
    assert_eq!(ops.snapshot()["active"], 1);
    assert_eq!(
        ops.inner
            .lock()
            .unwrap()
            .runtime
            .scheduling
            .affinities
            .len(),
        1
    );
    tokio::time::advance(Duration::from_secs(1)).await;
    drop(parent);
    let admitted = waiting.await.unwrap();
    assert_eq!(admitted.account_id, home);
    assert_eq!(start.elapsed(), Duration::from_secs(1));
    assert_eq!(ops.snapshot()["queued"], 0);
    drop(admitted);
    assert_eq!(ops.snapshot()["active"], 0);
}

#[tokio::test(start_paused = true)]
async fn child_skips_parent_wait_for_another_model_or_zero_wait_setting() {
    if !crate::native_cache::enabled() {
        return;
    }
    let (_temp, ops, access) = setup();
    let parent = ops.acquire_inference(&access, routed(1)).await.unwrap();
    for (digest, model, seconds) in [(2, "other", 5), (3, "m", 0)] {
        ops.set_native_affinity(ops.snapshot()["revision"].as_u64().unwrap(), 24, seconds)
            .unwrap();
        let child = RoutingRequest {
            model: model.into(),
            parent_affinity: Some([1; 32]),
            ..routed(digest)
        };
        let start = tokio::time::Instant::now();
        let lease = ops.acquire_inference(&access, child).await.unwrap();
        assert_ne!(lease.account_id, parent.account_id);
        assert_eq!(start.elapsed(), Duration::ZERO);
    }
}

#[test]
fn expiration_aba_and_late_completion_are_version_fenced() {
    if !crate::native_cache::enabled() {
        return;
    }
    let (_temp, ops, access) = setup();
    let a = Uuid::from_u128(10);
    let b = Uuid::from_u128(20);
    let r = routed(1);
    let key = AffinityKey::conversation(&access, [1; 32]);
    let start = Instant::now();
    let provider = ops.configured_provider(a).unwrap();
    let mut inner = ops.inner.lock().unwrap();
    commit_affinity(&mut inner, &access, &r, a, start);
    assert_eq!(
        inner.runtime.scheduling.affinities[&key].expires,
        start + Duration::from_secs(24 * 60 * 60)
    );
    let old = inner.runtime.scheduling.affinities[&key].revision;
    commit_affinity(&mut inner, &access, &r, b, start + NATIVE_AFFINITY_TTL);
    let middle = inner.runtime.scheduling.affinities[&key].revision;
    assert_ne!(old, middle);
    commit_affinity(&mut inner, &access, &r, a, start + NATIVE_AFFINITY_TTL * 2);
    let newest = inner.runtime.scheduling.affinities[&key].revision;
    assert_ne!(old, newest);
    inner
        .runtime
        .scheduling
        .remove_affinity(&key, old, &runtime::fingerprint(&provider));
    assert_eq!(inner.runtime.scheduling.affinities[&key].revision, newest);
    drop(inner);
    ops.remember_soft_affinity(&access, "m", [1; 32], b, &provider);
    let mut inner = ops.inner.lock().unwrap();
    assert_eq!(inner.runtime.scheduling.affinities[&key].revision, newest);
    inner.runtime.scheduling.affinities.remove(&key);
    drop(inner);
    ops.remember_soft_affinity(&access, "m", [1; 32], a, &provider);
    assert!(
        ops.inner
            .lock()
            .unwrap()
            .runtime
            .scheduling
            .affinities
            .is_empty()
    );
}

#[tokio::test]
async fn queue_reads_current_binding_and_only_running_transition_renews_it() {
    if !crate::native_cache::enabled() {
        return;
    }
    let (_temp, ops, access) = setup();
    let a = Uuid::from_u128(10);
    let b = Uuid::from_u128(20);
    let first = ops.acquire_client(a, &access).await.unwrap();
    let second = ops.acquire_client(b, &access).await.unwrap();
    let r = routed(1);
    let key = AffinityKey::conversation(&access, [1; 32]);
    let (owner, client) = (ops.clone(), access.clone());
    let pending = tokio::spawn(async move { owner.acquire_inference(&client, r).await });
    tokio::time::timeout(Duration::from_secs(2), async {
        while ops.inner.lock().unwrap().pending.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    {
        let mut inner = ops.inner.lock().unwrap();
        assert!(inner.runtime.scheduling.affinities.is_empty());
        // A different admitted request establishes a home while this request queues.
        commit_affinity(
            &mut inner,
            &access,
            &routed(1),
            b,
            Instant::now() - Duration::from_secs(60),
        );
    }
    let expiry = ops.inner.lock().unwrap().runtime.scheduling.affinities[&key].expires;
    for _ in 0..10 {
        let inner = ops.inner.lock().unwrap();
        Operations::first_eligible(&inner);
    }
    assert_eq!(
        ops.inner.lock().unwrap().runtime.scheduling.affinities[&key].expires,
        expiry
    );
    drop(second);
    let lease = tokio::time::timeout(Duration::from_secs(2), pending)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(lease.account_id, Some(b));
    assert!(ops.inner.lock().unwrap().runtime.scheduling.affinities[&key].expires > expiry);
    drop((lease, first));
}

#[tokio::test]
async fn hard_binding_wins_and_direct_admissions_do_not_touch_native_affinity() {
    if !crate::native_cache::enabled() {
        return;
    }
    let (_temp, ops, access) = setup();
    let a = Uuid::from_u128(10);
    let b = Uuid::from_u128(20);
    let first = ops
        .acquire_inference_on(&access, routed(1), Some(a))
        .await
        .unwrap();
    drop(first);
    let bound = ops
        .acquire_inference_on(&access, routed(1), Some(b))
        .await
        .unwrap();
    assert_eq!(bound.account_id, Some(b));
    drop(bound);
    let key = AffinityKey::conversation(&access, [1; 32]);
    let mut inner = ops.inner.lock().unwrap();
    assert_eq!(inner.runtime.scheduling.affinities[&key].account, a);
    let expiry = inner.runtime.scheduling.affinities[&key].expires;
    inner
        .settings
        .accounts
        .iter_mut()
        .find(|p| p.id == b)
        .unwrap()
        .route
        .as_mut()
        .unwrap()
        .execution = crate::provider::Execution::ApiKey;
    commit_affinity(&mut inner, &access, &routed(1), b, Instant::now());
    commit_affinity(&mut inner, &access, &routed(2), b, Instant::now());
    assert_eq!(inner.runtime.scheduling.affinities[&key].expires, expiry);
    assert_eq!(inner.runtime.scheduling.affinities.len(), 1);
}

#[tokio::test]
async fn admission_storage_failure_never_creates_affinity_or_capacity() {
    if !crate::native_cache::enabled() {
        return;
    }
    let (_temp, ops, access) = setup();
    ops.inner.lock().unwrap().db.execute_batch("CREATE TEMP TRIGGER deny_admission BEFORE INSERT ON requests BEGIN SELECT RAISE(FAIL, 'fixture'); END;").unwrap();
    assert!(ops.acquire_inference(&access, routed(1)).await.is_err());
    let inner = ops.inner.lock().unwrap();
    assert!(inner.runtime.scheduling.affinities.is_empty());
    assert!(inner.active.is_empty());
}

#[tokio::test]
async fn cancelled_waiter_does_not_renew_binding() {
    if !crate::native_cache::enabled() {
        return;
    }
    let (_temp, ops, access) = setup();
    let a = Uuid::from_u128(10);
    let b = Uuid::from_u128(20);
    let key = AffinityKey::conversation(&access, [1; 32]);
    commit_affinity(
        &mut ops.inner.lock().unwrap(),
        &access,
        &routed(1),
        a,
        Instant::now() - Duration::from_secs(60),
    );
    let expiry = ops.inner.lock().unwrap().runtime.scheduling.affinities[&key].expires;
    let first = ops.acquire_client(a, &access).await.unwrap();
    let second = ops.acquire_client(b, &access).await.unwrap();
    let (owner, client) = (ops.clone(), access.clone());
    let pending = tokio::spawn(async move { owner.acquire_inference(&client, routed(1)).await });
    tokio::time::timeout(Duration::from_secs(2), async {
        while ops.inner.lock().unwrap().pending.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    pending.abort();
    assert!(pending.await.is_err());
    assert_eq!(
        ops.inner.lock().unwrap().runtime.scheduling.affinities[&key].expires,
        expiry
    );
    assert!(ops.inner.lock().unwrap().pending.is_empty());
    drop((first, second));
}

#[test]
fn inheritance_is_scoped_and_invalidated_by_route_generation() {
    if !crate::native_cache::enabled() {
        return;
    }
    let (_temp, ops, access) = setup();
    let a = Uuid::from_u128(10);
    let mut inner = ops.inner.lock().unwrap();
    commit_affinity(&mut inner, &access, &routed(1), a, Instant::now());
    let child = RoutingRequest {
        parent_affinity: Some([1; 32]),
        ..routed(2)
    };
    assert_eq!(selected(&inner, &access, &child).0, a);
    let mut other = access.clone();
    other.key_id = Uuid::new_v4();
    let candidates: Vec<_> = inner.settings.accounts.iter().collect();
    assert_eq!(
        choose(&inner, &candidates, &other, &child)
            .unwrap()
            .1
            .affinity,
        "notFound"
    );
    other = access.clone();
    other.group_id = Uuid::new_v4();
    assert_eq!(
        choose(&inner, &candidates, &other, &child)
            .unwrap()
            .1
            .affinity,
        "notFound"
    );
    let another = RoutingRequest {
        model: "other".into(),
        ..child.clone()
    };
    assert_eq!(
        choose(&inner, &candidates, &access, &another)
            .unwrap()
            .1
            .affinity,
        "notFound"
    );
    inner
        .settings
        .accounts
        .iter_mut()
        .find(|p| p.id == a)
        .unwrap()
        .route
        .as_mut()
        .unwrap()
        .auth = "changed".into();
    assert_eq!(selected(&inner, &access, &child).1.affinity, "notFound");
}

#[tokio::test]
async fn changing_key_or_account_groups_keeps_eligible_affinity_and_rechecks_access() {
    if !crate::native_cache::enabled() {
        return;
    }
    use crate::operations::{AccountInput, ApiKeyGroup, ApiKeyUpdate, GroupInput};
    let (_temp, ops, access) = setup();
    let a = Uuid::from_u128(10);
    let b = Uuid::from_u128(20);
    let key = AffinityKey::conversation(&access, [1; 32]);
    commit_affinity(
        &mut ops.inner.lock().unwrap(),
        &access,
        &routed(1),
        a,
        Instant::now(),
    );
    let revision = ops.inner.lock().unwrap().runtime.scheduling.affinities[&key].revision;
    let group = ops
        .save_group(
            None,
            GroupInput {
                models: None,
                denied_models: None,
                revision: ops.snapshot()["revision"].as_u64().unwrap(),
                name: "second".into(),
                enabled: true,
            },
        )
        .unwrap();
    for account in [a, b] {
        ops.set_account_groups(
            account,
            AccountInput {
                revision: ops.snapshot()["revision"].as_u64().unwrap(),
                group_id: access.group_id,
                enabled: true,
                max_concurrency: 1,
            },
            vec![access.group_id, group],
        )
        .unwrap();
    }
    let moved = ops
        .set_api_key_group(
            access.key_id,
            ApiKeyGroup {
                revision: 1,
                group_id: group,
            },
        )
        .unwrap();
    let moved_access = ClientAccess {
        group_id: group,
        ..access.clone()
    };
    assert!(key == AffinityKey::conversation(&moved_access, [1; 32]));
    let lease = ops
        .acquire_inference(&moved_access, routed(1))
        .await
        .unwrap();
    assert_eq!(lease.account_id, Some(a));
    drop(lease);
    assert_eq!(
        ops.inner.lock().unwrap().runtime.scheduling.affinities[&key].revision,
        revision
    );
    ops.update_api_key(
        access.key_id,
        ApiKeyUpdate {
            revision: moved.revision,
            group_ids: Some(vec![access.group_id]),
            ..Default::default()
        },
    )
    .unwrap();
    ops.set_account_groups(
        a,
        AccountInput {
            revision: ops.snapshot()["revision"].as_u64().unwrap(),
            group_id: group,
            enabled: true,
            max_concurrency: 1,
        },
        vec![group],
    )
    .unwrap();
    assert_eq!(
        ops.inner.lock().unwrap().runtime.scheduling.affinities[&key].revision,
        revision
    );
    let lease = ops.acquire_inference(&access, routed(1)).await.unwrap();
    assert_eq!(lease.account_id, Some(b));
    drop(lease);
    assert_ne!(
        ops.inner.lock().unwrap().runtime.scheduling.affinities[&key].revision,
        revision
    );
}

#[test]
fn configured_ttl_applies_on_next_successful_admission_without_retroactive_extension() {
    if !crate::native_cache::enabled() {
        return;
    }
    let (_temp, ops, access) = setup();
    let now = Instant::now();
    let a = Uuid::from_u128(10);
    let key = AffinityKey::conversation(&access, [1; 32]);
    commit_affinity(&mut ops.inner.lock().unwrap(), &access, &routed(1), a, now);
    ops.set_native_affinity(ops.snapshot()["revision"].as_u64().unwrap(), 2, 5)
        .unwrap();
    let mut inner = ops.inner.lock().unwrap();
    assert_eq!(
        inner.runtime.scheduling.affinities[&key].expires,
        now + Duration::from_secs(24 * 60 * 60)
    );
    commit_affinity(
        &mut inner,
        &access,
        &routed(1),
        a,
        now + Duration::from_secs(60),
    );
    assert_eq!(
        inner.runtime.scheduling.affinities[&key].expires,
        now + Duration::from_secs(121 * 60)
    );
}

#[tokio::test(start_paused = true)]
async fn waiting_for_home_allows_other_traffic_and_claims_the_released_slot() {
    if !crate::native_cache::enabled() {
        return;
    }
    let (_temp, ops, access) = setup();
    let first = ops.acquire_inference(&access, routed(1)).await.unwrap();
    let home = first.account_id;
    let (owner, client) = (ops.clone(), access.clone());
    let waiting = tokio::spawn(async move { owner.acquire_inference(&client, routed(1)).await });
    tokio::task::yield_now().await;
    assert_eq!(ops.snapshot()["active"], 1);
    assert_eq!(ops.snapshot()["queued"], 1);
    let before = tokio::time::Instant::now();
    let other = ops.acquire_inference(&access, routed(2)).await.unwrap();
    assert_ne!(other.account_id, home);
    assert_eq!(before.elapsed(), Duration::ZERO);
    tokio::time::advance(Duration::from_secs(1)).await;
    drop(first);
    let resumed = waiting.await.unwrap().unwrap();
    assert_eq!(resumed.account_id, home);
    assert_eq!(before.elapsed(), Duration::from_secs(1));
    assert_eq!(ops.snapshot()["queued"], 0);
    drop((other, resumed));
    assert_eq!(ops.snapshot()["active"], 0);
}

#[tokio::test(start_paused = true)]
async fn affinity_deadline_includes_saturation_and_is_not_reset_by_settings_changes() {
    if !crate::native_cache::enabled() {
        return;
    }
    let (_temp, ops, access) = setup();
    ops.set_native_affinity(ops.snapshot()["revision"].as_u64().unwrap(), 24, 3)
        .unwrap();
    let first = ops.acquire_inference(&access, routed(1)).await.unwrap();
    let second = ops.acquire_inference(&access, routed(2)).await.unwrap();
    let (owner, client) = (ops.clone(), access.clone());
    let before = tokio::time::Instant::now();
    let waiting = tokio::spawn(async move { owner.acquire_inference(&client, routed(1)).await });
    tokio::task::yield_now().await;
    assert_eq!(ops.snapshot()["queued"], 1);
    tokio::time::advance(Duration::from_secs(1)).await;
    ops.set_native_affinity(ops.snapshot()["revision"].as_u64().unwrap(), 24, 10)
        .unwrap();
    drop(second);
    let spill = waiting.await.unwrap().unwrap();
    assert_eq!(before.elapsed(), Duration::from_secs(3));
    assert_ne!(spill.account_id, first.account_id);
}

#[tokio::test(start_paused = true)]
async fn short_queue_timeout_and_full_queue_still_allow_spillover() {
    if !crate::native_cache::enabled() {
        return;
    }
    let (_temp, ops, access) = setup();
    ops.set_queue(ops.snapshot()["revision"].as_u64().unwrap(), 1, 1)
        .unwrap();
    let first = ops.acquire_inference(&access, routed(1)).await.unwrap();
    let before = tokio::time::Instant::now();
    let spill = ops.acquire_inference(&access, routed(1)).await.unwrap();
    assert_ne!(spill.account_id, first.account_id);
    assert!(before.elapsed() < Duration::from_secs(1));
    drop(spill);
    let (owner, client) = (ops.clone(), access.clone());
    let home = first.account_id.unwrap();
    let pinned = tokio::spawn(async move { owner.acquire_client(home, &client).await });
    tokio::task::yield_now().await;
    assert_eq!(ops.snapshot()["queued"], 1);
    let before = tokio::time::Instant::now();
    let spill = ops.acquire_inference(&access, routed(1)).await.unwrap();
    assert_ne!(spill.account_id, Some(home));
    assert_eq!(before.elapsed(), Duration::ZERO);
    drop(first);
    assert_eq!(pinned.await.unwrap().unwrap().account_id, Some(home));
}

#[tokio::test(start_paused = true)]
async fn blocked_quota_disables_wait_even_if_the_home_is_full() {
    if !crate::native_cache::enabled() {
        return;
    }
    let (_temp, ops, access) = setup();
    let first = ops.acquire_inference(&access, routed(1)).await.unwrap();
    let home = first.account_id.unwrap();
    let generation = runtime::fingerprint(&ops.configured_provider(home).unwrap());
    ops.inner.lock().unwrap().runtime.quotas.insert(
        home,
        quota::QuotaSnapshot {
            generation,
            blocked: true,
            ..Default::default()
        },
    );
    let before = tokio::time::Instant::now();
    let spill = ops.acquire_inference(&access, routed(1)).await.unwrap();
    assert_ne!(spill.account_id, Some(home));
    assert_eq!(before.elapsed(), Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn cancelling_an_affinity_wait_releases_the_queue_without_dispatch() {
    if !crate::native_cache::enabled() {
        return;
    }
    let (_temp, ops, access) = setup();
    let first = ops.acquire_inference(&access, routed(1)).await.unwrap();
    let (owner, client) = (ops.clone(), access.clone());
    let next = routed(1);
    let id = next.id;
    let waiting = tokio::spawn(async move { owner.acquire_inference(&client, next).await });
    tokio::task::yield_now().await;
    ops.cancel_queued(id).unwrap();
    assert_eq!(
        waiting.await.unwrap().err().unwrap().code,
        "REQUEST_CANCELLED"
    );
    assert_eq!(ops.snapshot()["queued"], 0);
    assert_eq!(ops.snapshot()["active"], 1);
    drop(first);
    assert_eq!(ops.snapshot()["active"], 0);
}

#[tokio::test(start_paused = true)]
async fn spillover_timer_is_armed_even_when_all_accounts_are_initially_full() {
    if !crate::native_cache::enabled() {
        return;
    }
    let (_temp, ops, access) = setup();
    ops.set_queue(ops.snapshot()["revision"].as_u64().unwrap(), 2, 1)
        .unwrap();
    let first = ops.acquire_inference(&access, routed(1)).await.unwrap();
    let second = ops.acquire_inference(&access, routed(2)).await.unwrap();
    let (owner, client) = (ops.clone(), access.clone());
    let before = tokio::time::Instant::now();
    let pending = tokio::spawn(async move { owner.acquire_inference(&client, routed(1)).await });
    tokio::task::yield_now().await;
    assert_eq!(ops.snapshot()["queued"], 1);
    tokio::time::advance(Duration::from_millis(400)).await;
    drop(second);
    let spill = pending.await.unwrap().unwrap();
    assert_ne!(spill.account_id, first.account_id);
    assert!(before.elapsed() < Duration::from_secs(1));
}

#[tokio::test(start_paused = true)]
async fn native_switch_skips_affinity_wait_for_queued_and_new_direct_spillover() {
    use crate::operations::NativeChange;
    use std::collections::HashSet;

    if !crate::native_cache::enabled() {
        return;
    }
    let (_temp, ops, access) = setup();
    let direct = Uuid::from_u128(20);
    let mut provider = ops.configured_provider(direct).unwrap();
    provider.execution = crate::provider::Execution::ApiKey;
    ops.set_inference_route(direct, ops.settings_revision(), Some(provider))
        .unwrap();
    let first = ops.acquire_inference(&access, routed(1)).await.unwrap();
    assert_ne!(first.account_id, Some(direct));
    let (owner, client) = (ops.clone(), access.clone());
    let waiting = tokio::spawn(async move { owner.acquire_inference(&client, routed(1)).await });
    tokio::task::yield_now().await;
    assert_eq!(ops.snapshot()["queued"], 1);

    let before = tokio::time::Instant::now();
    let _switch = ops
        .pause_native(NativeChange::Force, HashSet::from([direct]).into())
        .unwrap();
    let spill = waiting.await.unwrap().unwrap();
    assert_eq!(spill.account_id, Some(direct));
    drop(spill);
    let next = ops.acquire_inference(&access, routed(1)).await.unwrap();
    assert_eq!(next.account_id, Some(direct));
    assert_eq!(before.elapsed(), Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn pausing_the_busy_home_ends_the_preference_immediately() {
    if !crate::native_cache::enabled() {
        return;
    }
    let (_temp, ops, access) = setup();
    let first = ops.acquire_inference(&access, routed(1)).await.unwrap();
    let (owner, client) = (ops.clone(), access.clone());
    let pending = tokio::spawn(async move { owner.acquire_inference(&client, routed(1)).await });
    tokio::task::yield_now().await;
    assert_eq!(ops.snapshot()["queued"], 1);
    let before = tokio::time::Instant::now();
    ops.set_account(
        first.account_id.unwrap(),
        crate::operations::AccountInput {
            revision: ops.snapshot()["revision"].as_u64().unwrap(),
            group_id: access.group_id,
            enabled: false,
            max_concurrency: 1,
        },
    )
    .unwrap();
    let spill = pending.await.unwrap().unwrap();
    assert_ne!(spill.account_id, first.account_id);
    assert_eq!(before.elapsed(), Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn explicit_home_moves_after_successful_quota_or_disabled_failover_only() {
    if !crate::native_cache::enabled() {
        return;
    }
    for quota_block in [true, false] {
        let (_temp, ops, access) = setup();
        let first = ops.acquire_inference(&access, routed(1)).await.unwrap();
        let home = first.account_id.unwrap();
        first.complete(Ok(())).unwrap();
        let key = AffinityKey::conversation(&access, [1; 32]);
        let current = || ops.inner.lock().unwrap().runtime.scheduling.affinities[&key].account;
        let enable = |enabled| {
            ops.set_account_activation(
                home,
                ops.snapshot()["revision"].as_u64().unwrap(),
                enabled,
                None,
            )
            .unwrap()
        };
        if quota_block {
            let generation = runtime::fingerprint(&ops.configured_provider(home).unwrap());
            ops.inner.lock().unwrap().runtime.quotas.insert(
                home,
                quota::QuotaSnapshot {
                    generation,
                    blocked: true,
                    ..Default::default()
                },
            );
        } else {
            enable(false);
        }
        let failed = ops.acquire_inference(&access, routed(1)).await.unwrap();
        assert_ne!(failed.account_id, Some(home));
        failed
            .complete::<()>(Err(crate::error::Error::new(
                "REQUEST_CANCELLED",
                "fixture",
            )))
            .unwrap_err();
        assert_eq!(current(), home);
        let replacement = ops.acquire_inference(&access, routed(1)).await.unwrap();
        let next = replacement.account_id.unwrap();
        assert_eq!(current(), home);
        replacement.complete(Ok(())).unwrap();
        assert_eq!(current(), next);
        if quota_block {
            ops.inner.lock().unwrap().runtime.quotas.remove(&home);
        } else {
            enable(true);
        }
        assert_eq!(ops.session_binding_count(), 1);
        assert_eq!(
            ops.acquire_inference(&access, routed(1))
                .await
                .unwrap()
                .account_id,
            Some(next)
        );
    }
}

#[tokio::test(start_paused = true)]
async fn late_quota_failover_cannot_overwrite_a_newer_admission() {
    if !crate::native_cache::enabled() {
        return;
    }
    let (_temp, ops, access) = setup();
    let home = ops
        .acquire_inference(&access, routed(1))
        .await
        .unwrap()
        .account_id
        .unwrap();
    let generation = runtime::fingerprint(&ops.configured_provider(home).unwrap());
    ops.inner.lock().unwrap().runtime.quotas.insert(
        home,
        quota::QuotaSnapshot {
            generation,
            blocked: true,
            ..Default::default()
        },
    );
    let late = ops.acquire_inference(&access, routed(1)).await.unwrap();
    assert_ne!(late.account_id, Some(home));
    ops.inner.lock().unwrap().runtime.quotas.remove(&home);
    let newer = ops.acquire_inference(&access, routed(1)).await.unwrap();
    assert_eq!(newer.account_id, Some(home));
    late.complete(Ok(())).unwrap();
    newer.complete(Ok(())).unwrap();
    assert_eq!(
        selected(&ops.inner.lock().unwrap(), &access, &routed(1)).0,
        home
    );
}
