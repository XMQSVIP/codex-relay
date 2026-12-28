use super::*;
use crate::native_cache::Limits;

static PERMIT_TEST: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn fixture() -> (ClientAccess, Provider, Value) {
    let access = ClientAccess {
        key_id: Uuid::new_v4(),
        group_id: Uuid::new_v4(),
        models: vec![],
        alternatives: vec![],
        group_models: vec![],
        denied_models: vec![],
        fast_mode: false,
    };
    let provider = Provider {
        execution: Default::default(),
        id: "openai".into(),
        model: "m".into(),
        auth: "native-chatgpt:fixture".into(),
        base_url: "https://example.test".into(),
        forward_headers: vec![],
        required_headers: vec![],
        mcp_servers: vec![],
    };
    let params = json!({"isolatedDynamicTools":true,"ephemeral":true,"model":"m","developerInstructions":"a","dynamicTools":[{"name":"echo"}]});
    (access, provider, params)
}
#[test]
fn template_is_scoped_to_the_exact_native_configuration() {
    let (mut access, mut provider, params) = fixture();
    let sig = Template::new(&access, &provider, &params)
        .unwrap()
        .signature;
    for (key, value) in [
        ("model", json!("other")),
        ("config", json!({"model_verbosity":"high"})),
        ("developerInstructions", json!("b")),
        ("dynamicTools", json!([{"name":"read"}])),
    ] {
        let mut changed = params.clone();
        changed[key] = value;
        assert_ne!(
            sig,
            Template::new(&access, &provider, &changed)
                .unwrap()
                .signature
        );
    }
    for (key, value) in [
        ("ephemeral", json!(false)),
        ("isolatedDynamicTools", json!(false)),
        ("input", json!([])),
        ("developerInstructions", json!("x".repeat(MAX_TEMPLATE))),
    ] {
        let mut changed = params.clone();
        changed[key] = value;
        assert!(Template::new(&access, &provider, &changed).is_none());
    }
    let old = access.group_id;
    access.group_id = Uuid::new_v4();
    assert_ne!(
        sig,
        Template::new(&access, &provider, &params)
            .unwrap()
            .signature
    );
    access.group_id = old;
    provider.auth = "native-chatgpt:other".into();
    assert_ne!(
        sig,
        Template::new(&access, &provider, &params)
            .unwrap()
            .signature
    );
    provider.auth = "native-api-key".into();
    assert!(Template::new(&access, &provider, &params).is_none());
}

#[tokio::test(start_paused = true)]
async fn hundred_keys_do_not_fan_out_and_only_the_owner_can_claim_once() {
    let _guard = PERMIT_TEST.lock().await;
    let (mut access, provider, params) = fixture();
    let account = Uuid::new_v4();
    let mut ledger = Ledger::new(Limits::default());
    for _ in 0..100 {
        access.key_id = Uuid::new_v4();
        let t = Template::new(&access, &provider, &params).unwrap();
        assert!(ledger.stage(account, &t).is_none());
    }
    assert!(ledger.entries.is_empty());
    let owner = Template::new(&access, &provider, &params).unwrap();
    tokio::time::advance(REPEAT_WINDOW).await;
    assert!(ledger.stage(account, &owner).is_none());
    let token = ledger.stage(account, &owner).unwrap();
    assert!(ledger.stage(account, &owner).is_none());
    assert!(Permit::try_new(account).is_none());
    let req = ledger.reserve(None, 100, Some([5; 32])).unwrap();
    assert!(ledger.claim(req, owner.signature).is_none());
    ledger.bind(token, "blank").unwrap();
    ledger.finish(token, false, false, true);
    ledger.spare.as_mut().unwrap().ready =
        Some(("unique".into(), json!({"thread":{"id":"blank"}})));
    access.key_id = Uuid::new_v4();
    let other = Template::new(&access, &provider, &params).unwrap();
    assert!(ledger.claim(req, other.signature).is_none());
    assert_eq!(
        ledger.claim(req, owner.signature).unwrap().1["thread"]["id"],
        "blank"
    );
    ledger.bind(req, "blank").unwrap();
    assert_eq!(ledger.bytes(), 100);
    assert_eq!(ledger.entries.len(), 1);
    assert!(ledger.claim(req, owner.signature).is_none());
    tokio::time::advance(TTL).await;
    assert!(ledger.expire(token).is_none());
    assert!(!ledger.release(token));
    assert_eq!(ledger.entry_mut(req).unwrap().state, State::Running);
    assert!(ledger.stage(account, &owner).is_none());
    ledger.finish(req, true, true, true);
    assert!(ledger.stage(account, &owner).is_none());
    ledger.finish(req, true, false, true);
    let t = ledger.stage(account, &owner).unwrap();
    ledger.bind(t, "idle").unwrap();
    ledger.finish(t, false, false, true);
    ledger.spare.as_mut().unwrap().ready = Some(("unused".into(), Value::Null));
    assert_eq!(ledger.candidates(None), vec!["idle", "blank"]);
    assert!(ledger.expire(t).is_none());
    tokio::time::advance(TTL).await;
    let next = ledger.reserve(None, 20, None).unwrap();
    assert!(ledger.claim(next, owner.signature).is_none());
    assert_eq!(ledger.expire(t).as_deref(), Some("idle"));
    assert!(ledger.expire(t).is_none());
    assert_eq!(ledger.closing("idle"), Some(t));
    assert!(ledger.release(t));
    assert!(ledger.spare.is_none());
    assert_eq!(ledger.bytes(), 120);
    assert_eq!(ledger.directories, 1);
    assert!(Permit::try_new(account).is_some());
    let mut retry = Ledger::new(Limits::default());
    assert!(retry.stage(account, &owner).is_none());
    let pending = retry.stage(account, &owner).unwrap();
    retry.discard_unstarted(pending);
    assert!(retry.entries.is_empty());
    assert_eq!(retry.bytes(), 0);
    assert!(retry.stage(account, &owner).is_some());
    retry.discard_unstarted(pending);
    assert_eq!(retry.entries.len(), 1);
}

#[tokio::test]
async fn spare_count_follows_distinct_active_accounts_and_releases_capacity() {
    let _guard = PERMIT_TEST.lock().await;
    for active in [1, 5, 10, 20, 32, 33, 50, 100] {
        let mut permits = Vec::new();
        for _ in 0..active {
            let id = Uuid::new_v4();
            if let Some(permit) = Permit::try_new(id) {
                permits.push(permit);
            }
            assert!(Permit::try_new(id).is_none());
        }
        assert_eq!(permits.len(), active.min(32));
        drop(permits.pop());
        assert!(Permit::try_new(Uuid::new_v4()).is_some());
    }
}

#[test]
fn small_or_busy_ledgers_never_evict_to_preconnect() {
    let (access, provider, params) = fixture();
    let template = Template::new(&access, &provider, &params).unwrap();
    let account = Uuid::new_v4();
    for limits in [
        Limits {
            threads: 1,
            bytes: 8192,
        },
        Limits {
            threads: 10,
            bytes: template.bytes,
        },
    ] {
        let mut l = Ledger::new(limits);
        assert!(l.stage(account, &template).is_none());
        assert!(l.stage(account, &template).is_none());
        assert!(l.entries.is_empty());
    }
}

#[cfg(any(unix, windows))]
#[tokio::test]
async fn unclaimed_threads_expire_without_a_turn_and_stop_cancels_pending_start() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let _guard = PERMIT_TEST.lock().await;
    let root = tempfile::tempdir().unwrap();
    let profiles = Profiles::open(root.path().join("accounts")).await.unwrap();
    let account = profiles.create("preconnect").await.unwrap().id;
    let slot = profiles.slot(account).await.unwrap();
    let mut backend = Backend::test_backend();
    let (client, peer) = tokio::io::duplex(16384);
    let (r, w) = tokio::io::split(client);
    backend.rpc = crate::rpc::Rpc::from_io(r, w);
    let (r, mut w) = tokio::io::split(peer);
    let mut frames = BufReader::new(r).lines();
    let backend = Arc::new(backend);
    *slot.lock().await = Some(backend.clone());
    let mut worker = warm::Worker::new([1; 32], tempfile::tempdir_in(root.path()).unwrap());
    worker.standby = true;
    worker.managed_contexts = true;
    worker.resources = Ledger::new(Limits::default());
    *backend.response_worker.lock().unwrap() = Some(worker);
    let (access, provider, params) = fixture();
    let start = |available: fn() -> Option<u64>| {
        profiles.preconnect_with_memory(
            account,
            &slot,
            &backend,
            Template::new(&access, &provider, &params).unwrap(),
            available,
        )
    };
    tokio::time::pause();
    start(|| panic!("first request should not sample memory"));
    let unavailable: [fn() -> Option<u64>; 2] = [|| None, || Some(MIN_AVAILABLE_BYTES - 1)];
    for sample in unavailable {
        start(sample);
        assert!(Permit::try_new(account).is_none());
        let _idle = tokio::time::timeout(Duration::from_secs(1), backend.response_activity.write())
            .await
            .unwrap();
        let state = backend.response_worker.lock().unwrap();
        let worker = state.as_ref().unwrap();
        assert!(worker.resources.entries.is_empty());
        assert!(worker.resources.spare.is_none());
        assert_eq!(worker.resources.bytes(), 0);
        assert_eq!(
            std::fs::read_dir(worker.directory.path()).unwrap().count(),
            0
        );
        assert!(Permit::try_new(account).is_some());
    }
    start(|| Some(MIN_AVAILABLE_BYTES));
    let frame: Value = serde_json::from_str(&frames.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(frame["method"], "thread/start");
    assert!(frame["params"].get("input").is_none());
    let path = PathBuf::from(frame["params"]["cwd"].as_str().unwrap());
    assert!(path.exists());
    let answer = json!({"id":frame["id"],"result":{"thread":{"id":"idle"},"approvalPolicy":"untrusted","model":"m","modelProvider":"openai","sandbox":{"type":"readOnly"}}});
    w.write_all(format!("{answer}\n").as_bytes()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(1), async {
        while backend.response_activity.try_write().is_err() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    tokio::time::advance(TTL).await;
    let close: Value = serde_json::from_str(&frames.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(close["method"], "thread/unsubscribe");
    assert_eq!(close["params"]["threadId"], "idle");
    let done = json!({"id":close["id"],"result":{}});
    let closed = json!({"method":"thread/closed","params":{"threadId":"idle"}});
    w.write_all(format!("{done}\n{closed}\n").as_bytes())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(1), async {
        while backend.response_activity.try_write().is_err() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(
        backend
            .response_worker
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .resources
            .entries
            .is_empty()
    );
    assert!(path.exists());
    start(|| Some(MIN_AVAILABLE_BYTES));
    let pending: Value = serde_json::from_str(&frames.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(pending["method"], "thread/start");
    assert_ne!(pending["params"]["cwd"], frame["params"]["cwd"]);
    tokio::time::resume();
    tokio::time::timeout(Duration::from_secs(10), profiles.stop(account))
        .await
        .unwrap()
        .unwrap();
    assert!(!path.exists());
    assert!(slot.lock().await.is_none());
    assert!(Permit::try_new(account).is_some());
}
