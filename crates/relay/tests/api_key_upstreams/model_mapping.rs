use super::*;

#[tokio::test]
async fn mappings_rewrite_only_the_model_once_before_dispatch_and_chain_lookup() {
    for transport in ["http-sse", "ws-first"] {
        let f = Fixture::new(transport).await;
        let rules = json!([{"source":"A","target":"test-model"},{"source":"test-model","target":"error-429"}]);
        let (status, body) = f
            .admin(
                "/api/settings/model-mappings",
                json!({"revision":f.revision(),"modelMappings":rules}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, first) = f
            .json(
                "/v1/responses",
                json!({"model":"A","input":"A","metadata":{"model":"A"}}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{first}");
        assert_eq!(first["model"], "test-model");
        let sent: Value =
            serde_json::from_slice(&f.upstream.calls.lock().unwrap().last().unwrap().2).unwrap();
        assert_eq!(sent["model"], "test-model");
        assert_eq!(sent["metadata"]["model"], "A");
        assert_eq!(sent["input"], "A");
        let stats = f.state.operations.statistics(Default::default()).unwrap();
        assert_eq!(stats["records"][0]["model"], "test-model");
        assert_eq!(stats["records"][0]["originalModel"], "A");
        assert_eq!(stats["records"][0]["responseModel"], "test-model");
        assert_eq!(stats["modelUsage"][0]["id"], "test-model");
        let follow = json!({"model":"A","input":"next","previous_response_id":first["id"]});
        let (status, body) = f.json("/v1/responses", follow.clone()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, _) = f.admin("/api/settings/model-mappings", json!({"revision":f.revision(),"modelMappings":[{"source":"A","target":"another-model"}]})).await;
        assert_eq!(status, StatusCode::OK);
        let before = f.upstream.calls.lock().unwrap().len();
        let (status, body) = f.json("/v1/responses", follow).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"]["code"], "RESPONSE_CHAIN_MISMATCH");
        assert_eq!(f.upstream.calls.lock().unwrap().len(), before);
        assert_eq!(
            f.json("/v1/responses", json!({"model":"a","input":"hi"}))
                .await
                .0,
            StatusCode::OK
        );
        let sent: Value =
            serde_json::from_slice(&f.upstream.calls.lock().unwrap().last().unwrap().2).unwrap();
        assert_eq!(sent["model"], "a");
        let page = f
            .state
            .operations
            .statistics(StatsQuery {
                records_only: Some(true),
                kind: Some("inference".into()),
                ..Default::default()
            })
            .unwrap();
        let rows = page["records"].as_array().unwrap();
        assert_eq!(
            rows.iter()
                .filter(|r| r["model"] == "test-model" && r["originalModel"] == "A")
                .count(),
            2
        );
        assert!(
            rows.iter()
                .any(|r| r["model"] == "a" && r["originalModel"].is_null())
        );
    }
}

#[tokio::test]
async fn model_mapping_cannot_expand_key_permissions_or_advertise_a_blocked_alias() {
    let f = Fixture::new("http-sse").await;
    f.state
        .operations
        .set_model_mappings(
            f.revision(),
            serde_json::from_value(json!([{"source":"alias","target":"test-model"}])).unwrap(),
        )
        .unwrap();
    let id = f
        .state
        .operations
        .authenticate_api_key(&f.key)
        .unwrap()
        .key_id;
    let mut revision = 1;
    for (models, allowed) in [
        (json!(["alias"]), false),
        (json!(["test-model"]), false),
        (json!(["alias", "test-model"]), true),
        (json!([]), true),
    ] {
        let (status, edited) = f
            .admin(
                &format!("/api/api-keys/{id}"),
                json!({"revision":revision,"models":models}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{edited}");
        revision += 1;
        assert_eq!(edited["revision"], revision);
        assert_eq!(edited["models"], models);
        assert!(edited.get("secret").is_none());
        let listed = f
            .request("GET", "/v1/models", Body::empty(), "application/json")
            .await;
        let list: Value =
            serde_json::from_slice(&to_bytes(listed.into_body(), 65536).await.unwrap()).unwrap();
        assert_eq!(
            list["data"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["id"] == "alias"),
            allowed
        );
        let before = f.upstream.calls.lock().unwrap().len();
        let (status, body) = f
            .json("/v1/responses", json!({"model":"alias","input":"hello"}))
            .await;
        if allowed {
            assert_eq!(status, StatusCode::OK, "{body}");
        } else {
            assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
            assert_eq!(body["error"]["code"], "MODEL_NOT_ALLOWED");
            assert_eq!(f.upstream.calls.lock().unwrap().len(), before);
        }
    }
}

#[tokio::test]
async fn compact_search_and_images_send_the_mapped_model_and_preserve_payloads() {
    let f = Fixture::new("http-sse").await;
    f.state
        .operations
        .set_model_mappings(
            f.revision(),
            serde_json::from_value(json!([{"source":"alias","target":"test-model"}])).unwrap(),
        )
        .unwrap();
    for (path, body) in [
        ("/v1/responses/compact", json!({"model":"alias","input":[]})),
        (
            "/v1/alpha/search",
            json!({"id":"search","model":"alias","commands":{}}),
        ),
        (
            "/v1/images/generations",
            json!({"model":"alias","prompt":"alias"}),
        ),
        (
            "/v1/images/edits",
            json!({"model":"alias","prompt":"alias","image":"alias"}),
        ),
    ] {
        let (status, response) = f.json(path, body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        let mut expected = body;
        expected["model"] = json!("test-model");
        let sent: Value =
            serde_json::from_slice(&f.upstream.calls.lock().unwrap().last().unwrap().2).unwrap();
        assert_eq!(sent, expected);
    }
    let multipart = "--part\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\nalias\r\n--part\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nalias\r\n--part\r\nContent-Disposition: form-data; name=\"image\"; filename=\"x.png\"\r\nContent-Type: image/png\r\n\r\nFAKE_alias_IMAGE\r\n--part--\r\n";
    let response = f
        .request(
            "POST",
            "/v1/images/edits",
            multipart,
            "multipart/form-data; boundary=part",
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let _ = to_bytes(response.into_body(), 4096).await.unwrap();
    let calls = f.upstream.calls.lock().unwrap();
    let text = std::str::from_utf8(&calls.last().unwrap().2).unwrap();
    assert!(text.contains("name=\"model\"\r\n\r\ntest-model\r\n"));
    assert!(text.contains("name=\"prompt\"\r\n\r\nalias\r\n"));
    assert!(text.contains("FAKE_alias_IMAGE"));
    drop(calls);
    let stats = f
        .state
        .operations
        .statistics(StatsQuery {
            kind: Some("inference".into()),
            ..Default::default()
        })
        .unwrap();
    let records = stats["records"].as_array().unwrap();
    assert_eq!(records.len(), 5);
    for record in records {
        assert_eq!(record["originalModel"], "alias", "{record}");
        assert_eq!(record["model"], "test-model");
    }
}

#[tokio::test]
async fn group_and_key_lists_apply_to_aliases_catalog_and_direct_requests() {
    let f = Fixture::new("http-sse").await;
    let access = f.state.operations.authenticate_api_key(&f.key).unwrap();
    f.state
        .operations
        .set_model_mappings(
            f.revision(),
            serde_json::from_value(json!([{"source":"alias","target":"test-model"}])).unwrap(),
        )
        .unwrap();
    let (status, _) = f.admin(&format!("/api/groups/{}",access.group_id),json!({
        "revision":f.revision(),"name":"test","enabled":true,"models":["alias","test-model","shared","blocked"],"deniedModels":["test-model"]
    })).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = f.admin(&format!("/api/api-keys/{}",access.key_id),json!({
        "revision":1,"models":["alias","test-model","shared","blocked","outside"],"deniedModels":["blocked"]
    })).await;
    assert_eq!(status, StatusCode::OK);
    let list = f
        .request("GET", "/v1/models", Body::empty(), "application/json")
        .await;
    let list: Value =
        serde_json::from_slice(&to_bytes(list.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(list["data"].as_array().unwrap().len(), 1);
    assert_eq!(list["data"][0]["id"], "shared");
    let before = f.upstream.calls.lock().unwrap().len();
    for model in ["alias", "test-model", "outside", "blocked"] {
        let (status, body) = f
            .json("/v1/responses", json!({"model":model,"input":"hello"}))
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"]["code"], "MODEL_NOT_ALLOWED");
    }
    assert_eq!(f.upstream.calls.lock().unwrap().len(), before);
    let (status, _) = f.admin(&format!("/api/groups/{}",access.group_id),json!({
        "revision":f.revision(),"name":"test","enabled":true,"models":["different"],"deniedModels":[]
    })).await;
    assert_eq!(status, StatusCode::OK);
    let now = f.state.operations.authenticate_api_key(&f.key).unwrap();
    assert!(f.state.operations.inference_models(Some(&now)).is_empty());
    assert!(!now.allows("different") && !now.allows("shared"));
}
