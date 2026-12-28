use super::*;
use crate::operations::{AccountInput, ApiKeyCreate, DEFAULT_GROUP, Operations, RoutingRequest};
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
            route_account(&store, &ops, &access, &history, keys.clone(), false)
                .unwrap()
                .0,
            Some(account)
        );
        let previous =
            json!({"model":"requested-model", "previous_response_id":"first", "input":[]});
        if !persistent {
            assert_eq!(
                route_account(&store, &ops, &access, &previous, vec![], false)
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
            route_account(&store, &ops, &access, &history, keys, false)
                .unwrap_err()
                .code,
            "RESPONSE_CHAIN_MISMATCH"
        );
        if !persistent {
            assert_eq!(
                route_account(&store, &ops, &access, &previous, vec![], false)
                    .unwrap_err()
                    .code,
                "RESPONSE_CHAIN_MISMATCH"
            );
        }
    }
}

#[test]
fn native_output_schema_error_requires_a_structured_400_and_redacts_the_raw_frame() {
    let frame = json!({"type":"error","status":400,"error":{"type":"invalid_request_error",
        "code":"invalid_json_schema","param":"text.format.schema","message":"PRIVATE_VALUE"}});
    let failure = |value: &Value| {
        crate::execution::native_failure(&json!({
            "codexErrorInfo":"other","message":value.to_string()
        }))
    };
    let error = failure(&frame);
    assert_eq!(error.code, "UPSTREAM_INVALID_JSON_SCHEMA");
    assert!(!error.message.contains("PRIVATE_VALUE"));
    let (status, body) = crate::client_api::client_error_payload(&error);
    assert_eq!(status, 400);
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert_eq!(body["error"]["param"], "text.format.schema");
    assert_eq!(body["error"]["code"], "invalid_json_schema");
    let mut early = failure_event(None, &error, Uuid::new_v4(), 0);
    websocket::normalize_error_event(&mut early);
    assert_eq!(early["status"], 400);
    assert_eq!(
        early["error"],
        json!({"type":"invalid_request_error","code":"invalid_json_schema",
        "param":"text.format.schema","message":early["message"]})
    );
    let event = failure_event(Some(json!({"response":{}})), &error, Uuid::new_v4(), 1);
    assert_eq!(event["response"]["error"]["code"], "invalid_json_schema");
    for path in [
        "/status",
        "/type",
        "/error/type",
        "/error/code",
        "/error/param",
    ] {
        let mut other = frame.clone();
        *other.pointer_mut(path).unwrap() = Value::Null;
        assert_eq!(failure(&other).code, "UPSTREAM_REQUEST_FAILED");
    }
    assert_eq!(
        failure(&json!("invalid_json_schema")).code,
        "UPSTREAM_REQUEST_FAILED"
    );
    let rate = crate::execution::native_failure(
        &json!({"codexErrorInfo":"rateLimitExceeded","message":frame.to_string()}),
    );
    assert_eq!(rate.code, "UPSTREAM_RATE_LIMITED");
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
    assert_eq!(early["code"], "UPSTREAM_QUOTA_EXHAUSTED");
    assert_eq!(response["error"]["code"], "insufficient_quota");
    for body in [&response["error"], &early] {
        let message = body["message"].as_str().unwrap();
        assert!(message.contains("账户额度已用尽"));
        assert!(message.contains(&id.to_string()));
        assert!(!message.contains("PRIVATE_TOKEN"));
    }
}

fn replay_fixture(
    persistent: bool,
) -> (
    tempfile::TempDir,
    Arc<Operations>,
    ClientAccess,
    Store,
    [storage::Binding; 3],
) {
    let root = tempfile::tempdir().unwrap();
    let ops = Operations::open(root.path()).unwrap();
    let revision = || ops.snapshot()["revision"].as_u64().unwrap();
    let provider: Provider = serde_json::from_value(json!({
        "id":"fixture", "model":"m", "baseUrl":"http://127.0.0.1:9/v1",
        "auth":"chatgpt", "forwardHeaders":[], "requiredHeaders":[], "mcpServers":[]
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
            serde_json::from_value(json!({"name":"owner","groupIds":[DEFAULT_GROUP]})).unwrap(),
        )
        .unwrap();
    let access = ops.authenticate_api_key(&key.secret).unwrap();
    let store = if persistent {
        Store::with_persistent_bindings(ops.clone()).unwrap()
    } else {
        Store::default()
    };
    (root, ops, access, store, [original, next, late])
}

fn turn() -> RoutingRequest {
    RoutingRequest {
        id: Uuid::new_v4(),
        model: "m".into(),
        ..Default::default()
    }
}

#[tokio::test]
async fn quota_exhaustion_releases_only_complete_history_and_only_after_the_failed_turn() {
    let (_root, ops, access, store, [original, ..]) = replay_fixture(true);
    let account = original.account;
    ops.set_account(
        account,
        AccountInput {
            revision: ops.snapshot()["revision"].as_u64().unwrap(),
            group_id: DEFAULT_GROUP,
            max_concurrency: 1,
            enabled: true,
        },
    )
    .unwrap();
    let item = json!({"type":"reasoning","summary":[],"encrypted_content":"opaque"});
    store
        .remember_binding(&access, &json!({"output":[item]}), &original)
        .unwrap();
    let body = json!({"model":"m","input":[item,{"role":"user","content":"continue"}]});
    let route = |body: &Value| {
        route_account(
            &store,
            &ops,
            &access,
            body,
            Store::routing_keys(body["input"].as_array().unwrap()),
            false,
        )
        .unwrap()
    };
    let active = ops
        .acquire_inference_on(&access, turn(), Some(account))
        .await
        .unwrap();
    assert_eq!(
        route(&body).0,
        Some(account),
        "ordinary concurrency pressure"
    );
    active
        .complete::<()>(Err(Error::new(
            "UPSTREAM_SESSION_BUDGET_EXHAUSTED",
            "fixture",
        )))
        .unwrap_err();
    assert_eq!(route(&body).0, Some(account), "only this session ran out");
    let lease = ops
        .acquire_inference_on(&access, turn(), Some(account))
        .await
        .unwrap();
    lease
        .complete::<()>(Err(Error::new("UPSTREAM_QUOTA_EXHAUSTED", "fixture")))
        .unwrap_err();
    assert_eq!(ops.quota(account).unwrap()["blocked"], true);
    for extra in [
        json!({"type":"item_reference","id":"old"}),
        json!({"type":"function_call","name":"clock","call_id":"c","arguments":"{}"}),
    ] {
        let input = json!({"model":"m","input":[item,extra]});
        assert_eq!(route(&input).0, Some(account));
    }
    for (field, value) in [
        ("conversation", json!({"id":"remote"})),
        ("prompt", json!({"id":"remote"})),
        ("background", json!(true)),
        ("generate", json!(false)),
    ] {
        let mut hosted = body.clone();
        hosted[field] = value;
        assert_eq!(route(&hosted).0, Some(account));
    }
    let (pinned, input) = route(&body);
    assert_eq!(pinned, None);
    assert!(input.is_replay());
    let lease = ops
        .acquire_inference_on(&access, turn(), pinned)
        .await
        .unwrap();
    assert_ne!(lease.account_id, Some(account));
    input.check_sources(&ops).unwrap();
    ops.set_inference_route(account, ops.snapshot()["revision"].as_u64().unwrap(), None)
        .unwrap();
    assert_eq!(
        input.check_sources(&ops).unwrap_err().code,
        "RESPONSE_CHAIN_MISMATCH"
    );
    drop(lease);
    assert_eq!(
        store.binding_for_history(&access, "m", &[item]).unwrap(),
        Some(original)
    );
    assert_eq!(ops.snapshot()["active"], 0);
    assert_eq!(ops.snapshot()["queued"], 0);
}

#[tokio::test(start_paused = true)]
async fn recovery_does_not_reverse_an_admitted_switch_or_displace_its_own_probe() {
    let (_root, ops, access, store, [original, ..]) = replay_fixture(true);
    let item = json!({"type":"compaction","encrypted_content":"opaque"});
    store
        .remember_binding(&access, &json!({"output":[item]}), &original)
        .unwrap();
    let history = [item];
    let keys = Store::routing_keys(&history);
    let plan = |context: &crate::execution::RequestContext| {
        replay::Routing {
            store: &store,
            ops: &ops,
            access: &access,
            model: "m",
            history: &history,
            keys: &keys,
        }
        .resolve(replay::Mode::Turn, None, context.admission.as_deref())
        .unwrap()
        .1
    };
    let mut lease = ops
        .acquire_inference_on(&access, turn(), Some(original.account))
        .await
        .unwrap();
    lease.retry_after =
        codex_http_client::RetryAfter::from_delay(std::time::Duration::from_secs(10));
    lease
        .complete::<()>(Err(Error::new("UPSTREAM_RATE_LIMITED", "fixture")))
        .unwrap_err();
    let mut context = crate::execution::RequestContext::default();
    let replay = plan(&context).unwrap();
    let replacement = ops.acquire_inference(&access, turn()).await.unwrap();
    assert_ne!(replacement.account_id, Some(original.account));
    let input = HistoryInput::new(keys.clone(), Some(replay));
    context.admit(replacement, input.into_replay_origin());
    tokio::time::advance(Duration::from_secs(11)).await;
    assert!(plan(&context).is_some());
    context.take_admission().unwrap().complete(Ok(())).unwrap();
    let mut probe = crate::execution::RequestContext::default();
    assert!(plan(&probe).is_none(), "recovered source can probe");
    let lease = ops
        .acquire_inference_on(&access, turn(), Some(original.account))
        .await
        .unwrap();
    probe.admit(lease, None);
    assert!(plan(&probe).is_none(), "own probe is already admitted");
    assert!(
        plan(&Default::default()).is_some(),
        "no second simultaneous probe"
    );
    probe.take_admission().unwrap().complete(Ok(())).unwrap();
    assert!(plan(&Default::default()).is_none());
    assert_eq!(ops.snapshot()["active"], 0);
}

#[tokio::test]
async fn model_isolation_releases_only_the_affected_model() {
    let (_root, ops, access, _store, [original, ..]) = replay_fixture(false);
    let lease = ops
        .acquire_inference_on(&access, turn(), Some(original.account))
        .await
        .unwrap();
    lease
        .complete::<()>(Err(Error::new("UPSTREAM_MODEL_DENIED", "fixture")))
        .unwrap_err();
    assert!(
        ops.response_replay_provider(original.account, &access, "m", true)
            .is_some()
    );
    assert!(
        ops.response_replay_provider(original.account, &access, "other", true)
            .is_none()
    );
}

#[test]
fn mixed_native_compaction_preserves_sources_and_rejects_output_collisions() {
    for persistent in [false, true] {
        let (_root, ops, access, store, [a, b, destination]) = replay_fixture(persistent);
        let old = json!({"type":"compaction","id":"old","encrypted_content":"a"});
        let reasoning = json!({"type":"reasoning","summary":[],"encrypted_content":"b"});
        let tool = json!({"type":"function_call","id":"owned","call_id":"c","name":"read","arguments":"{}"});
        store
            .remember_binding(&access, &json!({"output":[old,tool]}), &a)
            .unwrap();
        store
            .remember_binding(&access, &json!({"output":[reasoning]}), &b)
            .unwrap();
        let request = Request::parse(json!({"model":"m","input":[old,reasoning,tool,
            {"type":"function_call_output","call_id":"c","output":"ok"},
            {"type":"compaction_trigger"}]}))
        .unwrap();
        let keys = Store::routing_keys(&request.input);
        let plan = || {
            let (pinned, replay) = replay::Routing {
                store: &store,
                ops: &ops,
                access: &access,
                model: "m",
                history: &request.input,
                keys: &keys,
            }
            .resolve(replay::Mode::Compact, None, None)
            .unwrap();
            assert!(pinned.is_none());
            assert!(replay.as_ref().unwrap().checkpoint_only());
            HistoryInput::new(keys.clone(), replay)
        };
        let owner = |item: &Value| {
            store
                .binding_for_history(&access, "m", std::slice::from_ref(item))
                .unwrap()
        };
        let fresh = json!({"type":"compaction","id":"fresh","encrypted_content":"new"});
        let collision = json!({"type":"compaction","id":"owned","encrypted_content":"other"});
        let error = store
            .remember_output(
                &access,
                plan(),
                &json!({"output":[fresh,collision]}),
                &destination,
            )
            .unwrap_err();
        assert_eq!(error.code, "RESPONSE_CHAIN_MISMATCH");
        assert_eq!(owner(&fresh), None);
        store
            .remember_output(
                &access,
                plan(),
                &json!({"status":"incomplete","output":[fresh]}),
                &destination,
            )
            .unwrap();
        assert_eq!(owner(&fresh), None);
        store
            .remember_output(
                &access,
                plan(),
                &json!({"output":[old,tool,reasoning,fresh]}),
                &destination,
            )
            .unwrap();
        assert_eq!(owner(&fresh), Some(destination));
        assert_eq!(owner(&old), Some(a.clone()));
        assert_eq!(owner(&reasoning), Some(b));
        assert_eq!(
            owner(&json!({"type":"item_reference","id":"owned"})),
            Some(a.clone())
        );
        let queued = plan();
        let mut route = ops.configured_provider(a.account).unwrap();
        route.auth = "changed".into();
        ops.set_inference_route(
            a.account,
            ops.snapshot()["revision"].as_u64().unwrap(),
            Some(route),
        )
        .unwrap();
        assert_eq!(
            queued.check_sources(&ops).unwrap_err().code,
            "RESPONSE_CHAIN_MISMATCH"
        );
    }
}

#[test]
fn paused_native_cache_needs_a_complete_transcript_and_one_publication_wins() {
    for persistent in [false, true] {
        let (_root, ops, access, store, [original, next, late]) = replay_fixture(persistent);
        let revision = || ops.snapshot()["revision"].as_u64().unwrap();
        let cache = Store::default();
        let response = json!({"id":"local", "model":"m", "output":[
            {"type":"reasoning", "summary":[], "encrypted_content":"opaque"},
            {"type":"compaction","encrypted_content":"checkpoint"},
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
            replay::Routing {
                store: &store,
                ops: &ops,
                access: &access,
                model: "m",
                history: items,
                keys: &Store::routing_keys(items),
            }
            .resolve(replay::Mode::Turn, prior.binding.clone(), None)
            .unwrap()
            .1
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
            store
                .binding_for_history(&access, "m", &history[2..])
                .unwrap(),
            Some(next)
        );
        assert_eq!(
            store
                .binding_for_history(&access, "m", &history[1..2])
                .unwrap(),
            Some(original.clone())
        );
        let refs = [json!({"type":"item_reference","id":"tool"})];
        assert_eq!(
            store.binding_for_history(&access, "m", &refs).unwrap(),
            Some(original.clone())
        );
        assert_eq!(cache.binding(&access, "local").unwrap(), Some(original));
    }
}

#[test]
fn native_projection_keeps_the_full_transcript_for_matching_and_respects_hard_bindings() {
    for persistent in [false, true] {
        let (_root, ops, access, store, [a, b, c]) = replay_fixture(persistent);
        let checkpoint = json!({"type":"compaction","id":"checkpoint","encrypted_content":"hard"});
        let own = json!({"type":"reasoning","summary":[],"encrypted_content":"a"});
        let foreign = json!({"type":"reasoning","summary":[],"encrypted_content":"b","id":"rs_b"});
        let user = json!({"role":"user","content":"continue"});
        store
            .remember_binding(&access, &json!({"output":[checkpoint,own]}), &a)
            .unwrap();
        store
            .remember_binding(&access, &json!({"output":[foreign]}), &b)
            .unwrap();
        let mut request =
            Request::parse(json!({"model":"m","input":[checkpoint,own,foreign,user]})).unwrap();
        let history = &request.input;
        let keys = Store::routing_keys(history);
        let route = replay::Routing {
            store: &store,
            ops: &ops,
            access: &access,
            model: "m",
            history,
            keys: &keys,
        };
        let (pin, plan) = route.resolve(replay::Mode::Turn, None, None).unwrap();
        assert_eq!(
            pin,
            Some(a.clone()),
            "checkpoint wins over latest reasoning"
        );
        assert!(
            route
                .resolve(replay::Mode::Turn, Some(b.clone()), None)
                .is_err()
        );
        assert!(route.resolve(replay::Mode::Locked, None, None).is_err());
        request.omitted = plan.as_ref().unwrap().omissions(a.account);
        let collision =
            json!({"output":[{"type":"message","id":"rs_b","role":"assistant","content":"oops"}]});
        let error = store
            .remember_output(
                &access,
                HistoryInput::new(keys.clone(), plan),
                &collision,
                &a,
            )
            .unwrap_err();
        assert_eq!(error.code, "RESPONSE_CHAIN_MISMATCH");
        let projected = request.native_input(history, None);
        assert_eq!(projected.len(), 3);
        assert_eq!(projected[0]["encrypted_content"], "hard");
        assert_eq!(projected[1]["encrypted_content"], "a");
        assert_eq!(projected[2]["content"], history[3]["content"]);
        assert_eq!(history.len(), 4);
        assert_eq!(request.native_input(history, Some(2)).len(), 1);
        ops.set_account_activation(
            a.account,
            ops.snapshot()["revision"].as_u64().unwrap(),
            false,
            None,
        )
        .unwrap();
        let (pin, plan) = route.resolve(replay::Mode::Turn, None, None).unwrap();
        assert!(pin.is_none());
        let input = HistoryInput::new(keys.clone(), plan);
        assert!(!input.omissions(c.account).keep(&own));
        assert!(!input.omissions(c.account).keep(&foreign));
        store
            .remember_output(
                &access,
                input,
                &json!({"status":"completed","output":[]}),
                &c,
            )
            .unwrap();
        for (item, owner) in [(own, a), (foreign, b), (checkpoint, c)] {
            assert_eq!(
                store.binding_for_history(&access, "m", &[item]).unwrap(),
                Some(owner)
            );
        }
    }
}

#[test]
fn local_summary_needs_text_even_when_compaction_metadata_is_present() {
    for trigger in ["manual", "auto"] {
        let marker = |implementation: &str| {
            json!({"request_kind":"compaction",
            "compaction":{"trigger":trigger,"implementation":implementation}})
            .to_string()
        };
        let local = marker("responses");
        let remote = marker("responses_compaction_v2");
        for (header, body, compact) in [
            (Some(&local), None, false),
            (None, Some(&local), false),
            (Some(&local), Some(&local), false),
            (Some(&remote), Some(&local), false),
            (Some(&local), Some(&remote), false),
            (Some(&remote), Some(&remote), true),
            (None, Some(&remote), true),
        ] {
            let mut headers = axum::http::HeaderMap::new();
            if let Some(raw) = header {
                headers.insert("x-codex-turn-metadata", raw.parse().unwrap());
            }
            let headers = affinity::identity::Headers::parse(&headers);
            let mut value = json!({"model":"m", "input":[{"role":"user","content":"summarize"}]});
            if let Some(raw) = body {
                value["client_metadata"] = json!({"x-codex-turn-metadata":raw});
            }
            let request = Request::parse_with_headers(value.clone(), headers).unwrap();
            assert_eq!(request.compact, compact);
            assert_eq!(request.compaction_body.is_some(), compact);
            value["input"]
                .as_array_mut()
                .unwrap()
                .push(json!({"type":"compaction_trigger"}));
            assert!(Request::parse_with_headers(value, headers).unwrap().compact);
        }
    }
}

#[test]
fn native_compaction_requires_a_canonical_turn_marker_or_explicit_trigger() {
    let marker = json!({"request_kind":"compaction"}).to_string();
    let mut headers = axum::http::HeaderMap::new();
    headers.insert("x-codex-turn-metadata", marker.parse().unwrap());
    let parse = |value: Value, headers: &axum::http::HeaderMap| {
        Request::parse_with_headers(value, affinity::identity::Headers::parse(headers)).unwrap()
    };
    let mut body = json!({"model":"m","input":[{"role":"user","content":"continue"}],"context_management":[{"type":"compaction"}]});
    assert!(!parse(body.clone(), &Default::default()).compact);
    let request = parse(body.clone(), &headers);
    assert!(request.compact && !request.compact_endpoint && request.compaction_body.is_some());
    headers.insert("upgrade", "websocket".parse().unwrap());
    assert!(!parse(body.clone(), &headers).compact);
    headers.remove("upgrade");
    body["client_metadata"] = json!({"x-codex-turn-metadata":marker});
    assert!(parse(body.clone(), &Default::default()).compact);
    body["client_metadata"]["x-codex-turn-metadata"] = json!(r#"{"request_kind":"turn"}"#);
    assert!(!parse(body.clone(), &headers).compact);
    body["client_metadata"]["x-codex-turn-metadata"] = json!(" ".repeat(16 * 1024) + &marker);
    assert!(!parse(body, &Default::default()).compact);
}
