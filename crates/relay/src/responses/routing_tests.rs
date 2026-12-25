use super::*;
use crate::operations::{ApiKeyCreate, DEFAULT_GROUP, Operations};
use uuid::Uuid;

#[test]
fn default_model_changes_preserve_live_and_persisted_response_bindings() {
    for persistent in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let ops = Operations::open(root.path()).unwrap();
        let revision = || ops.snapshot()["revision"].as_u64().unwrap();
        let account = Uuid::new_v4();
        ops.register_accounts(&[(account, "route identity".into())])
            .unwrap();
        let mut provider: Provider = serde_json::from_value(json!({
            "id":"fixture", "model":"native-default", "baseUrl":"http://127.0.0.1:9/v1",
            "auth":"none", "forwardHeaders":[], "requiredHeaders":[], "mcpServers":[]
        }))
        .unwrap();
        ops.set_inference_route(account, revision(), Some(provider.clone()))
            .unwrap();
        let key = ops
            .create_api_key(ApiKeyCreate {
                denied_models: vec![],
                name: "owner".into(),
                group_ids: vec![DEFAULT_GROUP],
                models: vec![],
                expires_in_days: None,
                max_concurrency: 1,
                fast_mode: false,
            })
            .unwrap();
        let access = ops.authenticate_api_key(&key.secret).unwrap();
        let store = if persistent {
            Store::with_persistent_bindings(ops.clone()).unwrap()
        } else {
            Store::default()
        };
        let response = json!({"id":"first", "model":"requested-model", "output":[{
            "type":"reasoning", "id":"rs_first", "summary":[], "encrypted_content":"opaque"
        }]});
        remember_upstream_output(
            &store,
            &access,
            account,
            "requested-model",
            &provider,
            Default::default(),
            &response,
        )
        .unwrap();
        if !persistent {
            store
                .save_bound(
                    &access,
                    vec![],
                    &response,
                    Some(storage::Binding {
                        account,
                        model: "requested-model".into(),
                        provider: reuse::provider_digest(&provider).unwrap(),
                    }),
                    None,
                )
                .unwrap();
        }
        let history = json!({"model":"requested-model", "input":response["output"]});
        let keys = Store::routing_keys(history["input"].as_array().unwrap());
        provider.model = "new-native-default".into();
        ops.set_inference_route(account, revision(), Some(provider.clone()))
            .unwrap();
        assert_eq!(
            route_account(&store, &ops, &access, &history, keys.clone())
                .unwrap()
                .0,
            Some(account)
        );
        let previous =
            json!({"model":"requested-model", "previous_response_id":"first", "input":[]});
        if !persistent {
            assert_eq!(
                route_account(&store, &ops, &access, &previous, vec![])
                    .unwrap()
                    .0,
                Some(account)
            );
        }
        assert!(
            store
                .binding_for_history(
                    &access,
                    "other-model",
                    response["output"].as_array().unwrap()
                )
                .unwrap()
                .is_none(),
            "the explicit model remains part of the response binding"
        );
        provider.auth = "other-identity".into();
        ops.set_inference_route(account, revision(), Some(provider))
            .unwrap();
        assert_eq!(
            route_account(&store, &ops, &access, &history, keys)
                .unwrap_err()
                .code,
            "RESPONSE_CHAIN_MISMATCH"
        );
        if !persistent {
            assert_eq!(
                route_account(&store, &ops, &access, &previous, vec![])
                    .unwrap_err()
                    .code,
                "RESPONSE_CHAIN_MISMATCH"
            );
        }
    }
}

#[test]
fn native_context_overflow_is_terminal_for_responses_clients() {
    let error =
        crate::execution::native_failure(&json!({"codexErrorInfo":"contextWindowExceeded"}));
    assert_eq!(error.code, "UPSTREAM_CONTEXT_LENGTH_EXCEEDED");
    let event = failure_event(
        Some(json!({"response":{"output":[]}})),
        &error,
        Uuid::new_v4(),
        0,
    );
    assert_eq!(
        event["response"]["error"]["code"],
        "context_length_exceeded"
    );
    let ws = websocket::error_event(error.clone());
    assert_eq!(ws["status"], 400);
    assert_eq!(ws["code"], "context_length_exceeded");
    let id = Uuid::new_v4();
    let mut early = failure_event(None, &error, id, 7);
    assert_eq!(early["code"], "UPSTREAM_CONTEXT_LENGTH_EXCEEDED");
    websocket::normalize_error_event(&mut early);
    assert_eq!(early["status"], 400);
    assert_eq!(early["code"], "context_length_exceeded");
    assert_eq!(early["error"]["code"], early["code"]);
    assert_eq!(early["request_id"], id.to_string());
    assert_eq!(early["sequence_number"], 7);
    let (status, body) = crate::client_api::client_error_payload(&error);
    assert_eq!(status, 400);
    assert_eq!(body["error"]["code"], "context_length_exceeded");
}

#[test]
fn failed_responses_and_early_errors_include_the_safe_reason_and_relay_request_id() {
    let id = Uuid::new_v4();
    let error = crate::execution::native_failure(
        &json!({"codexErrorInfo":"usageLimitExceeded","message":"PRIVATE_TOKEN"}),
    );
    let terminal = json!({"type":"response.failed", "sequence_number":7,"response":{"output":[],"usage":{"total_tokens":12}}});
    let event = failure_event(Some(terminal), &error, id, 8);
    assert_eq!(event["type"], "response.failed");
    assert_eq!(event["sequence_number"], 7);
    let response = &event["response"];
    assert_eq!(response["status"], "failed");
    assert_eq!(response["usage"]["total_tokens"], 12);
    let early = failure_event(None, &error, id, 0);
    assert_eq!(early["type"], "error");
    assert_eq!(early["request_id"], id.to_string());
    for body in [&response["error"], &early] {
        assert_eq!(body["code"], "UPSTREAM_QUOTA_EXHAUSTED");
        let message = body["message"].as_str().unwrap();
        assert!(message.contains("账户额度已用尽"));
        assert!(message.contains(&id.to_string()));
        assert!(!message.contains("PRIVATE_TOKEN"));
    }
}

#[test]
fn paused_native_cache_needs_a_complete_transcript_and_one_publication_wins() {
    for persistent in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let ops = Operations::open(root.path()).unwrap();
        let revision = || ops.snapshot()["revision"].as_u64().unwrap();
        let provider: Provider = serde_json::from_value(json!({
            "id":"fixture", "model":"m", "baseUrl":"http://127.0.0.1:9/v1",
            "auth":"none", "forwardHeaders":[], "requiredHeaders":[], "mcpServers":[]
        }))
        .unwrap();
        let original = storage::Binding {
            account: Uuid::new_v4(),
            model: "m".into(),
            provider: reuse::provider_digest(&provider).unwrap(),
        };
        let next = storage::Binding {
            account: Uuid::new_v4(),
            ..original.clone()
        };
        let late = storage::Binding {
            account: Uuid::new_v4(),
            ..original.clone()
        };
        for route in [&original, &next, &late] {
            ops.register_accounts(&[(route.account, route.account.to_string())])
                .unwrap();
            ops.set_inference_route(route.account, revision(), Some(provider.clone()))
                .unwrap();
        }
        let key = ops
            .create_api_key(
                serde_json::from_value(json!({"name":"owner","groupId":DEFAULT_GROUP})).unwrap(),
            )
            .unwrap();
        let access = ops.authenticate_api_key(&key.secret).unwrap();
        let store = if persistent {
            Store::with_persistent_bindings(ops.clone()).unwrap()
        } else {
            Store::default()
        };
        let cache = Store::default();
        let response = json!({"id":"local", "model":"m", "output":[
            {"type":"reasoning", "summary":[], "encrypted_content":"opaque"},
            {"type":"custom_tool_call","id":"tool","name":"exec","call_id":"c","input":"fixture"}
        ]});
        store
            .remember_binding(&access, &response, &original)
            .unwrap();
        cache
            .save_bound(
                &access,
                vec![json!({"role":"user","content":"start"})],
                &response,
                Some(original.clone()),
                None,
            )
            .unwrap();
        let prior = cache.continuation(&access, "local").unwrap();
        let mut history = prior.history;
        let plan = |items: &[Value]| {
            replay::paused_replay(
                &ops,
                &access,
                prior.binding.as_ref(),
                items,
                &Store::routing_keys(items),
            )
            .unwrap()
        };
        ops.set_account_activation(original.account, revision(), false, None)
            .unwrap();
        assert!(plan(&history).is_none(), "outstanding callback");
        history.push(json!({"type":"custom_tool_call_output","call_id":"c","output":"done"}));
        let a = plan(&history).unwrap();
        let b = plan(&history).unwrap();
        let publish = |destination, replay| {
            store.remember_output(
                &access,
                HistoryInput::new(Store::encrypted_history_keys(&history), Some(replay)),
                &json!({"output":[]}),
                destination,
            )
        };
        publish(&next, a).unwrap();
        assert_eq!(
            publish(&late, b).unwrap_err().code,
            "RESPONSE_CHAIN_MISMATCH"
        );
        assert_eq!(
            store.binding_for_history(&access, "m", &history).unwrap(),
            Some(next)
        );
        let refs = [json!({"type":"item_reference","id":"tool"})];
        assert_eq!(
            store.binding_for_history(&access, "m", &refs).unwrap(),
            Some(original.clone())
        );
        assert_eq!(cache.binding(&access, "local").unwrap(), Some(original));
    }
}
