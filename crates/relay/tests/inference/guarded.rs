use super::*;
use codex_relay::{
    inference::{self, TextRequest},
    operations::ApiKeyUpdate,
};
use std::{sync::Arc, time::Duration};

#[tokio::test]
async fn desktop_shared_route_is_not_dispatched_for_api_requests() {
    let temp = tempfile::tempdir().unwrap();
    let state = AdminState::new(4317, temp.path().join("accounts"), "a".repeat(64))
        .await
        .unwrap();
    state
        .operations
        .sync_desktop_route(Some(provider()))
        .unwrap();
    let key = state
        .operations
        .create_api_key(ApiKeyCreate {
            denied_models: vec![],
            fast_mode: false,
            name: "shared".into(),
            group_ids: vec![DEFAULT_GROUP],
            models: vec![],
            expires_in_days: None,
            max_concurrency: 1,
        })
        .unwrap();
    let access = state.operations.authenticate_api_key(&key.secret).unwrap();
    let error = match inference::start(state.clone(), access, &request()).await {
        Ok(_) => panic!("API requests must use a dedicated native account"),
        Err(error) => error,
    };
    assert_eq!(error.code, "INFERENCE_DISABLED");
    assert_eq!(state.operations.snapshot()["active"], 0);
    assert!(state.profiles.list().await.is_empty());
}

fn request() -> TextRequest {
    serde_json::from_value(
        json!({"model":"model-a","input":"local test","stream":true,"store":false}),
    )
    .unwrap()
}
async fn setup() -> (tempfile::TempDir, Arc<AdminState>, Uuid, String) {
    let temp = tempfile::tempdir().unwrap();
    let state = AdminState::new(4317, temp.path().join("accounts"), "a".repeat(64))
        .await
        .unwrap();
    let account = state.profiles.create("isolated test").await.unwrap();
    state
        .operations
        .register_accounts(&[(account.id, account.name)])
        .unwrap();
    state
        .operations
        .set_inference_route(account.id, revision(&state.operations), Some(provider()))
        .unwrap();
    let key = state
        .operations
        .create_api_key(ApiKeyCreate {
            denied_models: vec![],
            fast_mode: false,
            name: "test".into(),
            group_ids: vec![DEFAULT_GROUP],
            models: vec!["model-a".into()],
            expires_in_days: Some(1),
            max_concurrency: 0,
        })
        .unwrap();
    (temp, state, account.id, key.secret)
}
#[test]
fn only_supported_single_turn_text_inputs_are_accepted() {
    assert_eq!(request().prompt().unwrap(), "local test");
    for input in [
        json!(""),
        json!([]),
        json!({"role":"user"}),
        json!("界".repeat(6000)),
    ] {
        let value = serde_json::from_value::<TextRequest>(json!({"model":"model-a","input":input}))
            .unwrap();
        assert!(value.prompt().is_err());
    }
    assert!(
        serde_json::from_value::<TextRequest>(json!({"model":"a","input":"x","tools":[]}))
            .unwrap()
            .client_payload()
            .unwrap()
            .is_some()
    );
    let value =
        serde_json::from_value::<TextRequest>(json!({"model":"a","input":"x","store":true}))
            .unwrap();
    assert!(value.prompt().is_err());
}
#[tokio::test]
async fn revoke_or_disable_while_queued_prevents_dispatch_and_releases_capacity() {
    for revoke in [true, false] {
        let (_temp, state, account, key) = setup().await;
        let access = state.operations.authenticate_api_key(&key).unwrap();
        let key_id = access.key_id;
        let block = state
            .operations
            .acquire(Some(account), None, "native_check", "block")
            .await
            .unwrap();
        let queued_state = state.clone();
        let pending =
            tokio::spawn(async move { inference::start(queued_state, access, &request()).await });
        tokio::time::timeout(Duration::from_secs(2), async {
            while state.operations.snapshot()["queued"] != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        if revoke {
            state
                .operations
                .update_api_key(
                    key_id,
                    ApiKeyUpdate {
                        revision: 1,
                        state: Some("revoked".into()),
                        ..Default::default()
                    },
                )
                .unwrap();
        } else {
            state
                .operations
                .set_inference_route(account, revision(&state.operations), None)
                .unwrap();
        }
        block.complete(Ok(())).unwrap();
        let error = match pending.await.unwrap() {
            Ok(_) => panic!("request should not dispatch"),
            Err(e) => e,
        };
        assert_eq!(
            error.code,
            if revoke {
                "INVALID_API_KEY"
            } else {
                "INFERENCE_DISABLED"
            }
        );
        assert_eq!(state.operations.snapshot()["active"], 0);
        assert_eq!(state.operations.snapshot()["queued"], 0);
        assert!(state.profiles.list().await.iter().all(|a| a.pid.is_none()));
    }
}
#[tokio::test]
async fn queued_http_task_drop_cancels_admission_without_starting_a_backend() {
    let (_temp, state, account, key) = setup().await;
    let access = state.operations.authenticate_api_key(&key).unwrap();
    let block = state
        .operations
        .acquire(Some(account), None, "native_check", "block")
        .await
        .unwrap();
    let queued_state = state.clone();
    let pending =
        tokio::spawn(async move { inference::start(queued_state, access, &request()).await });
    tokio::time::timeout(Duration::from_secs(2), async {
        while state.operations.snapshot()["queued"] != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    pending.abort();
    let _ = pending.await;
    assert_eq!(state.operations.snapshot()["queued"], 0);
    block.complete(Ok(())).unwrap();
    assert_eq!(state.operations.snapshot()["active"], 0);
}
#[tokio::test]
async fn unsupported_credential_source_emits_error_and_releases_owned_lease() {
    let (_temp, state, _account, key) = setup().await;
    let access = state.operations.authenticate_api_key(&key).unwrap();
    let (mut rx, _guard, _) = inference::start(state.clone(), access, &request())
        .await
        .unwrap();
    let event = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event["type"], "error");
    assert_eq!(event["code"], "INVALID_INPUT");
    assert!(rx.recv().await.is_none());
    assert_eq!(state.operations.snapshot()["active"], 0);
    assert!(state.profiles.list().await.iter().all(|a| a.pid.is_none()));
}

#[tokio::test(flavor = "current_thread")]
async fn stopping_before_spawned_task_runs_cancels_without_starting_a_backend() {
    let (_temp, state, account, key) = setup().await;
    let access = state.operations.authenticate_api_key(&key).unwrap();
    let (mut rx, _guard, _) = inference::start(state.clone(), access, &request())
        .await
        .unwrap();
    state.profiles.stop(account).await.unwrap();
    let event = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event["code"], "STREAM_CANCELLED");
    assert_eq!(state.operations.snapshot()["active"], 0);
    assert!(
        state
            .profiles
            .list()
            .await
            .iter()
            .all(|a| a.state == "stopped" && a.pid.is_none())
    );
}
