use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use codex_relay::{
    admin::{AdminState, router},
    operations::{ApiKeyCreate, ClientAccess, DEFAULT_GROUP},
    responses::{self, Store},
};
use serde_json::{Value, json};
use tower::ServiceExt;
async fn call(
    app: &Router,
    method: &str,
    path: &str,
    key: &str,
    body: Value,
) -> (StatusCode, Value) {
    let result = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header("host", "127.0.0.1:4317")
                .header("authorization", format!("Bearer {key}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    (
        result.status(),
        serde_json::from_slice(&to_bytes(result.into_body(), 1024 * 1024).await.unwrap()).unwrap(),
    )
}
#[tokio::test]
async fn responses_auth_validation_and_storage_are_scoped_before_native_dispatch() {
    let dir = tempfile::tempdir().unwrap();
    let admin = "a".repeat(64);
    let state = AdminState::new(4317, dir.path().join("accounts"), admin.clone())
        .await
        .unwrap();
    let key = state
        .operations
        .create_api_key(ApiKeyCreate {
            denied_models: vec![],
            fast_mode: false,
            name: "caller".into(),
            group_ids: vec![DEFAULT_GROUP],
            models: vec!["allowed".into()],
            expires_in_days: None,
            max_concurrency: 1,
        })
        .unwrap()
        .secret;
    let app = router(state.clone(), dir.path().join("web"));
    let basic = json!({"model":"allowed","input":"hello"});
    for (parameter, payload) in [
        (
            "prompt_cache_options",
            json!({"model":"allowed","input":"hello","prompt_cache_options":{"mode":"explicit"}}),
        ),
        (
            "prompt_cache_breakpoint",
            json!({"model":"allowed","input":[{"role":"developer","content":[
                {"type":"input_text","text":"stable fixture","prompt_cache_breakpoint":{"mode":"explicit"}}
            ]}]}),
        ),
    ] {
        let (status, body) = call(&app, "POST", "/v1/responses", &key, payload).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"]["code"], "INVALID_INPUT");
        let message = body["error"]["message"].as_str().unwrap();
        assert!(message.contains(parameter) && message.contains("API Key"));
    }
    assert_eq!(state.operations.snapshot()["active"], 0);
    assert_eq!(
        call(&app, "POST", "/v1/responses", &admin, basic.clone())
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(
            &app,
            "POST",
            "/v1/responses",
            &key,
            json!({"model":"forbidden","input":"hello"})
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    for field in [
        json!({"temperature":0.7}),
        json!({"top_p":0.9}),
        json!({"tool_choice":"required","tools":[{"type":"function","name":"example"}]}),
        json!({"parallel_tool_calls":false}),
        json!({"background":true}),
        json!({"truncation":"auto"}),
        json!({"include":["message.output_text.logprobs"]}),
        json!({"stream_options":{"future_option":true}}),
        json!({"future_parameter":{"enabled":true}}),
    ] {
        let mut req = basic.clone();
        req.as_object_mut()
            .unwrap()
            .extend(field.as_object().unwrap().clone());
        let (status, error) = call(&app, "POST", "/v1/responses", &key, req).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(error["error"]["code"], "INFERENCE_DISABLED");
    }
    // An ignored limit must not reject either response mode before routing.
    // This fixture has no route, so successful parsing reaches INFERENCE_DISABLED.
    for stream in [false, true] {
        let (status, error) = call(
            &app,
            "POST",
            "/v1/responses",
            &key,
            json!({
                "model":"allowed","stream":stream,"input":[
                    {"type":"compaction","encrypted_content":"imported-opaque-history"},
                    {"role":"user","content":"continue"}
                ]
            }),
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(error["error"]["code"], "INFERENCE_DISABLED");
        let (status,error) = call(&app,"POST","/v1/responses",&key,json!({"model":"allowed","stream":stream,"input":[
            {"type":"additional_tools","role":"developer","tools":[{"type":"custom","name":"exec"}]},
            {"role":"user","content":"hello"}
        ]})).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(error["error"]["code"], "INFERENCE_DISABLED");
        for limit in [Value::Null, json!(1), json!(4096)] {
            let (status, error) = call(
                &app,
                "POST",
                "/v1/responses",
                &key,
                json!({"model":"allowed","input":"hello","stream":stream,"max_output_tokens":limit}),
            )
            .await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(error["error"]["code"], "INFERENCE_DISABLED");
        }
    }
    let (status, _) = call(
        &app,
        "POST",
        "/v1/responses",
        &key,
        json!({"model":"allowed","previous_response_id":"resp_missing","input":"hello"}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status,_)=call(&app,"POST","/v1/responses",&key,json!({"model":"allowed","input":[{"type":"function_call_output","call_id":"unknown","output":"x"}]})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let access = state.operations.authenticate_api_key(&key).unwrap();
    assert!(
        state
            .responses
            .save(
                &access,
                vec![json!({"role":"user","content":"private"})],
                &json!({"id":"resp_test","model":"allowed","output":[]})
            )
            .is_err()
    );
    for method in ["GET", "DELETE"] {
        assert_eq!(
            call(&app, method, "/v1/responses/resp_test", &key, Value::Null)
                .await
                .0,
            StatusCode::NOT_FOUND
        );
    }
    // All valid store values reach routing, including true (ignored).
    for options in [
        json!({}),
        json!({"store":null}),
        json!({"store":false}),
        json!({"store":true}),
    ] {
        let mut request = basic.clone();
        request
            .as_object_mut()
            .unwrap()
            .extend(options.as_object().unwrap().clone());
        let (status, error) = call(&app, "POST", "/v1/responses", &key, request).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(error["error"]["code"], "INFERENCE_DISABLED");
    }
    assert_eq!(state.operations.snapshot()["active"], 0);
    let oversized = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("host", "127.0.0.1:4317")
                .header("authorization", format!("Bearer {key}"))
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"model":"allowed","input":"x".repeat(codex_relay::media::BODY_LIMIT)})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(oversized.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body: Value =
        serde_json::from_slice(&to_bytes(oversized.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(body["error"]["code"], "INFERENCE_DISABLED");
    let revision = state.operations.snapshot()["revision"].clone();
    let (status, saved) = call(
        &app,
        "POST",
        "/api/settings/request-body-limit",
        &admin,
        json!({"revision":revision,"requestBodyLimitMiB":1}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(saved["requestBodyLimitMiB"], 1);
    let mut wire = basic.to_string().into_bytes();
    wire.resize(1024 * 1024, b' ');
    let send = |path: &'static str, body: Body, encoding: &'static str| {
        app.clone().oneshot(
            Request::builder()
                .method("POST")
                .uri(path)
                .header("host", "127.0.0.1:4317")
                .header("authorization", format!("Bearer {key}"))
                .header("content-type", "application/json")
                .header("content-encoding", encoding)
                .body(body)
                .unwrap(),
        )
    };
    let plain = "/v1/responses";
    assert_eq!(
        send(plain, Body::from(wire.clone()), "identity")
            .await
            .unwrap()
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    wire.push(b' ');
    let chunks = wire
        .chunks(16000)
        .map(|chunk| Ok::<_, std::io::Error>(chunk.to_vec()))
        .collect::<Vec<_>>();
    let chunked = Body::from_stream(futures_util::stream::iter(chunks));
    use std::io::Write;
    let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gzip.write_all(&wire).unwrap();
    for (path, input, encoding) in [
        (plain, chunked, "identity"),
        (plain, Body::from(gzip.finish().unwrap()), "gzip"),
        (
            "/v1/responses/compact",
            Body::from(zstd::stream::encode_all(&wire[..], 1).unwrap()),
            "zstd",
        ),
    ] {
        let response = send(path, input, encoding).await.unwrap();
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let error: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(error["error"]["code"], "PAYLOAD_TOO_LARGE");
        assert!(
            error["error"]["message"]
                .as_str()
                .unwrap()
                .contains("1 MiB")
        );
    }
    // Content-Length alone must be enough to reject, even with a stalled client.
    let stalled = Body::from_stream(futures_util::stream::pending::<
        std::io::Result<axum::body::Bytes>,
    >());
    let request = Request::builder()
        .method("POST")
        .uri(plain)
        .header("host", "127.0.0.1:4317")
        .header("authorization", format!("Bearer {key}"))
        .header("content-type", "application/json")
        .header("content-length", "1048577")
        .body(stalled)
        .unwrap();
    let early = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        app.clone().oneshot(request),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(early.status(), StatusCode::PAYLOAD_TOO_LARGE);
    state
        .operations
        .set_request_body_limit(saved["revision"].as_u64().unwrap(), 2)
        .unwrap();
    assert_eq!(
        send(plain, Body::from(wire), "identity")
            .await
            .unwrap()
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(state.operations.snapshot()["active"], 0);
    assert!(state.profiles.list().await.is_empty());
}
#[test]
fn long_history_is_normalized_without_a_relay_item_cutoff() {
    let count = codex_relay::media::HISTORY_COUNT + 1;
    let mut body = json!({"model":"m"});
    body["input"] = Value::Array(vec![json!({"role":"user","content":"hello"}); count]);
    let request = codex_relay::responses::Request::parse(body).unwrap();
    assert_eq!(request.input.len(), count);
    assert_eq!(request.input[count - 1]["content"][0]["text"], "hello");
}

#[test]
fn store_options_never_enable_body_storage() {
    for options in [
        json!({}),
        json!({"store":null}),
        json!({"store":false}),
        json!({"store":true}),
    ] {
        let mut request = json!({"model":"m","input":"private"});
        request
            .as_object_mut()
            .unwrap()
            .extend(options.as_object().unwrap().clone());
        let parsed = responses::Request::parse(request).unwrap();
        assert!(!parsed.store);
        assert_eq!(
            parsed
                .parameter_handling
                .iter()
                .any(|n| n["path"] == "store" && n["action"] == "ignored"),
            options["store"] == true
        );
    }
    assert!(
        responses::Request::parse(json!({"model":"m","input":"private","store":"yes"})).is_err()
    );
}

#[test]
fn response_streaming_requires_explicit_true() {
    for (options, expected) in [
        (json!({}), false),
        (json!({"stream": null}), false),
        (json!({"stream": false}), false),
        (json!({"stream": true}), true),
    ] {
        let mut request = json!({"model":"m","input":"hello"});
        request
            .as_object_mut()
            .unwrap()
            .extend(options.as_object().unwrap().clone());
        let parsed = responses::Request::parse(request).unwrap();
        assert_eq!(parsed.stream, expected, "options: {options}");
    }
}

#[test]
fn response_history_is_isolated_and_does_not_inherit_instructions() {
    let store = Store::default();
    let a = ClientAccess {
        alternatives: vec![],
        group_models: vec![],
        denied_models: vec![],
        fast_mode: false,
        key_id: uuid::Uuid::new_v4(),
        group_id: DEFAULT_GROUP,
        models: vec![],
    };
    let mut b = a.clone();
    b.key_id = uuid::Uuid::new_v4();
    let output = json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"answer"}]});
    store
        .save(
            &a,
            vec![json!({"role":"user","content":"question"})],
            &json!({"id":"resp_a","model":"m","instructions":"do not carry","output":[output]}),
        )
        .unwrap();
    assert!(store.get(&b, "resp_a").is_err());
    assert!(store.history(&b, "resp_a").is_err());
    assert!(store.delete(&b, "resp_a").is_err());
    let history = store.history(&a, "resp_a").unwrap();
    assert_eq!(history.len(), 2);
    assert!(
        !serde_json::to_string(&history)
            .unwrap()
            .contains("do not carry")
    );
    b = a.clone();
    b.group_id = uuid::Uuid::new_v4();
    assert!(store.get(&b, "resp_a").is_ok());
    assert_eq!(store.history(&b, "resp_a").unwrap(), history);
    b = a.clone();
    b.models = vec!["different".into()];
    assert!(store.get(&b, "resp_a").is_err());
}
#[test]
fn desktop_audio_uses_the_container_name_and_rejects_unusable_recordings() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let parse = |mime: &str, bytes: &[u8]| {
        let audio = json!({"type":"input_audio","audio_url":format!("data:{mime};base64,{}",STANDARD.encode(bytes))});
        responses::Request::parse(json!({"model":"m","input":[
            {"role":"user","content":[audio]},
            {"type":"custom_tool_call_output","call_id":"v","output":[audio]}
        ]}))
    };
    let ogg = b"OggS1234567890";
    let request = parse("audio/opus", ogg).unwrap();
    for (index, key) in [(0, "content"), (1, "output")] {
        assert_eq!(
            request.input[index][key][0]["audio_url"],
            format!("data:audio/ogg;base64,{}", STANDARD.encode(ogg))
        );
    }
    assert!(parse("audio/opus", b"not an ogg stream").is_err());
    for (mime, bytes) in [
        ("audio/flac", b"fLaC1234567890".as_slice()),
        ("audio/x-flac", b"fLaC1234567890"),
        ("audio/aac", b"ID31234567890"),
    ] {
        let error = parse(mime, bytes).err().unwrap();
        assert_eq!(error.code, "INVALID_INPUT");
        assert!(error.message.contains("FLAC"));
    }
}
#[test]
fn inline_audio_and_video_tool_parts_keep_order_and_require_both_modalities() {
    use codex_relay::operations::Feature;
    let audio = json!({"type":"input_audio","audio_url":"data:audio/wav;base64,UklGRiYAAABXQVZFZm10IBAAAAABAAEAgD4AAAB9AAACABAAZGF0YQIAAAAAAA=="});
    let frame = json!({"type":"input_image","image_url":"data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAABAAAAAQCAIAAACQkWg2AAAAFUlEQVR4nGNgYPhPIhrVMKph2GoAAJLb/wFh5Z4RAAAAAElFTkSuQmCC"});
    let parts = json!([{"type":"input_text","text":"0.0s"},frame,audio,frame]);
    for item in [
        json!({"role":"user","content":parts}),
        json!({"type":"function_call_output","call_id":"v","output":parts}),
        json!({"type":"custom_tool_call_output","call_id":"v","output":parts}),
    ] {
        let req =
            responses::Request::parse(json!({"model":"gpt-6.3-astra","input":[item]})).unwrap();
        let key = if item["role"] == "user" {
            "content"
        } else {
            "output"
        };
        assert_eq!(req.input[0][key], parts);
        assert_eq!(
            req.required_features(&req.input).unwrap(),
            vec![Feature::ImageInput, Feature::AudioInput]
        );
    }
    for role in ["system", "developer", "assistant"] {
        assert!(
            responses::Request::parse(
                json!({"model":"m","input":[{"role":role,"content":[audio]}]})
            )
            .is_err()
        );
    }
    for bad in [
        json!({"type":"input_audio","audio_url":"file:///tmp/recording.wav"}),
        json!({"type":"input_audio","audio_url":"https://example.invalid/a.wav"}),
        json!({"type":"input_audio","file_id":"file-a"}),
        json!({"type":"input_audio","audio_url":audio["audio_url"],"file_id":"file-a"}),
        json!({"type":"input_audio","audio_url":"data:audio/wav;base64,"}),
        json!({"type":"input_audio","audio_url":format!("{}!",audio["audio_url"].as_str().unwrap())}),
        json!({"type":"input_audio","audio_url":audio["audio_url"].as_str().unwrap().replace("audio/wav","audio/ogg")}),
        json!({"type":"input_video","video_url":"file:///tmp/private.mp4"}),
    ] {
        for item in [
            json!({"role":"user","content":[bad]}),
            json!({"type":"function_call_output","call_id":"x","output":[bad]}),
        ] {
            assert!(
                responses::Request::parse(json!({"model":"m","input":[item]})).is_err(),
                "{bad}"
            );
        }
    }
}
#[test]
fn standard_request_preserves_roles_and_validates_unsupported_features() {
    let r=responses::Request::parse(json!({"model":"m","input":[{"role":"developer","content":"instructions"},{"role":"assistant","content":"answer"},{"role":"user","content":[{"type":"input_text","text":"next"}]}],"text":{"format":{"type":"json_schema","name":"answer","schema":{"type":"object","properties":{"ok":{"type":"boolean"}}}}},"reasoning":{"effort":"high","summary":"auto"}})).unwrap();
    assert_eq!(r.input[1]["content"][0]["type"], "output_text");
    let mut turn = json!({});
    r.apply_turn(&mut turn);
    assert_eq!(turn["effort"], "high");
    assert_eq!(turn["outputSchema"]["type"], "object");
    assert!(responses::Request::parse(json!({"model":"m","input":[{"role":"user","content":[{"type":"input_image","image_url":"http://internal"}]}]})).is_err());
    let r = responses::Request::parse(
        json!({"model":"m","input":"test","tools":[{"type":"function","name":"f","strict":true}]}),
    )
    .unwrap();
    assert_eq!(r.tools[0]["strict"], true);
}

#[test]
fn unsupported_options_are_removed_without_changing_input_or_schemas() {
    let schema = json!({"type":"object","properties":{"temperature":{"type":"number"}},"additionalProperties":false});
    let r = responses::Request::parse(json!({
        "model":"m","input":"KEEP_INPUT","instructions":"KEEP_INSTRUCTIONS",
        "temperature":0.5,"top_p":0.8,"max_output_tokens":1,"background":true,
        "parallel_tool_calls":false,"truncation":"auto","prompt":{"id":"ignored"},
        "tool_choice":{"type":"function","name":"echo"},"future_option":123,
        "reasoning":{"effort":"high","future_option":true},
        "text":{"verbosity":"low","future_option":true,"format":{
            "type":"json_schema","name":"answer","schema":schema,"future_option":true
        }},
        "tools":[{"type":"namespace","name":"client","description":"test","future_option":true,
            "tools":[{"type":"function","name":"echo","parameters":schema,"strict":true,"future_option":true}]}]
    })).unwrap();
    assert_eq!(r.tool_choice, json!({"type":"function","name":"echo"}));
    assert_eq!(r.parallel_tool_calls, Some(false));
    assert_eq!(r.input[0]["content"][0]["text"], "KEEP_INPUT");
    assert_eq!(r.instructions.as_deref(), Some("KEEP_INSTRUCTIONS"));
    assert_eq!(r.reasoning, json!({"effort":"high"}));
    assert!(r.text.get("future_option").is_none());
    assert!(r.text["format"].get("future_option").is_none());
    assert_eq!(r.text["format"]["schema"], schema);
    assert_eq!(r.tools[0]["tools"][0]["parameters"], schema);
    assert_eq!(r.tools[0]["tools"][0]["strict"], true);
    let mut turn = json!({});
    r.apply_turn(&mut turn);
    assert_eq!(turn, json!({"effort":"high","outputSchema":schema}));
    let r = responses::Request::parse(json!({"model":"m","input":"test","tool_choice":"none",
        "tools":[{"type":"function","name":"echo","strict":true}]}))
    .unwrap();
    assert!(r.dynamic_tools().is_empty());
}

#[test]
fn compatibility_does_not_skip_required_fields_or_supported_value_validation() {
    for request in [
        json!({"input":"test","temperature":0.5}),
        json!({"model":"m","background":true}),
        json!({"model":"m","input":"test","stream":"yes"}),
        json!({"model":"m","input":"test","text":{"verbosity":"invalid"}}),
        json!({"model":"m","input":"test","reasoning":{"effort":"bad value"}}),
        json!({"model":"m","input":"test","reasoning":{"effort":"a".repeat(65)}}),
        json!({"model":"m","input":"test","reasoning":{"effort":"bad\nvalue"}}),
        json!({"model":"m","input":"test","tools":[{"type":"function","parameters":{}}]}),
        json!({"model":"m","input":"test","tools":[{"type":"custom","name":"x","format":{"type":"unknown"}}]}),
        json!({"model":"m","input":[{"role":"user","content":[{"type":"input_file","file_id":"file_x"}]}]}),
    ] {
        assert!(responses::Request::parse(request).is_err());
    }
}

#[test]
fn persistent_is_preserved_on_an_explicit_turn() {
    for effort in ["persistent", "disabled", "deep-v2"] {
        let request = responses::Request::parse(json!({"model":"gpt-6.3-astra","input":"hi",
        "reasoning":{"effort":effort}}))
        .unwrap();
        let mut turn = json!({});
        request.apply_turn(&mut turn);
        assert_eq!(turn["effort"], effort);
    }
}

#[test]
fn response_verbosity_and_service_tier_reach_native_parameters() {
    for verbosity in ["low", "medium", "high"] {
        for tier in ["auto", "default", "flex", "fast", "priority", "ultrafast"] {
            let r = responses::Request::parse(json!({
                "model":"m", "input":"hello", "text":{"verbosity":verbosity},
                "service_tier":tier
            }))
            .unwrap();
            assert_eq!(r.text["format"], json!({"type":"text"}));
            let mut thread = json!({"config":{"existing":"preserved"}});
            r.apply_thread(&mut thread);
            assert_eq!(thread["config"]["model_verbosity"], verbosity);
            assert_eq!(thread["config"]["existing"], "preserved");
            let mut turn = json!({});
            r.apply_turn(&mut turn);
            if tier == "auto" {
                assert!(turn.get("serviceTier").is_none());
                assert!(turn.get("serviceTierForTurn").is_none());
            } else {
                let field = if std::env::var("BRIDGE_NATIVE_CACHE_REUSE").as_deref() == Ok("0") {
                    "serviceTier"
                } else {
                    "serviceTierForTurn"
                };
                assert_eq!(turn[field], if tier == "fast" { "priority" } else { tier });
            }
        }
    }
    for field in [
        json!({"text":{"verbosity":"invalid"}}),
        json!({"text":{"verbosity":1}}),
        json!({"service_tier":"invalid"}),
        json!({"service_tier":true}),
        json!({"text":{"format":"text"}}),
    ] {
        let mut request = json!({"model":"m","input":"hello"});
        request
            .as_object_mut()
            .unwrap()
            .extend(field.as_object().unwrap().clone());
        assert!(responses::Request::parse(request).is_err());
    }
}

#[test]
fn json_mode_preserves_instructions_and_tool_outputs_support_content_arrays() {
    let r = responses::Request::parse(json!({"model":"m","input":"hello",
        "instructions":"caller instructions", "text":{"format":{"type":"json_object"}}
    }))
    .unwrap();
    let mut params = json!({"developerInstructions":"caller instructions","config":{}});
    r.apply_thread(&mut params);
    assert_eq!(params["baseInstructions"], "");
    let developer = params["developerInstructions"].as_str().unwrap();
    assert!(developer.starts_with("caller instructions\n\nOutput format:"));
    assert_eq!(developer.matches("caller instructions").count(), 1);
    assert!(developer.contains("valid JSON object"));
    assert_eq!(r.instructions.as_deref(), Some("caller instructions"));
    let mut turn = json!({});
    r.apply_turn(&mut turn);
    assert!(
        turn.get("outputSchema").is_none(),
        "JSON mode must not pretend an open schema is supported as strict JSON Schema"
    );
    for output in [
        json!("text"),
        json!([]),
        json!([{"type":"input_text","text":"result"}]),
    ] {
        assert!(
            responses::Request::parse(json!({"model":"m","input":[
                {"type":"function_call_output","call_id":"call","output":output}
            ]}))
            .is_ok()
        );
    }
    for output in [
        json!(42),
        json!({}),
        json!([{"type":"input_text","text":false}]),
        json!([{"type":"input_image","image_url":"http://localhost/private"}]),
        json!([{"type":"input_file","file_id":"file_123"}]),
    ] {
        assert!(
            responses::Request::parse(json!({"model":"m","input":[
                {"type":"function_call_output","call_id":"call","output":output}
            ]}))
            .is_err()
        );
    }
}
