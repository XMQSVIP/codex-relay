use super::*;
use std::time::Duration;

async fn finished(f: &Fixture) -> Value {
    tokio::time::timeout(Duration::from_secs(50), async {
        loop {
            let snapshot = f.state.operations.snapshot();
            let trace = &snapshot["accounts"][0]["modelTrace"];
            if trace["running"].is_null() {
                assert_eq!(snapshot["active"], 0);
                return trace["report"].clone();
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn model_trace_pins_three_independent_requests_and_scores_locally() {
    let f = Fixture::new("http-sse").await;
    let path = format!("/api/accounts/{}/model-trace", f.account);
    assert_eq!(
        f.admin(&path, json!({"model":"unknown"})).await.0,
        StatusCode::BAD_REQUEST
    );
    let reference: Value =
        serde_json::from_str(include_str!("../../modeltrace/reference.json")).unwrap();
    let response = json!({"id":"resp_test","model":"gpt-6.3-astra","object":"response","status":"completed",
        "output":[{"id":"msg","type":"message","role":"assistant","content":[{"type":"output_text","text":reference[0]["text"]}]}],
        "usage":{"input_tokens":4,"output_tokens":220,"total_tokens":224}});
    *f.upstream.response_override.lock().unwrap() = Some(response.to_string());
    let (saved, _) = f.admin("/api/settings/connection", json!({
        "revision": f.revision(), "autoUpdate":false,
        "schedule":{"enabled":false,"model":"gpt-5.4","intervalHours":24,"reasoningEffort":"xhigh"}
    })).await;
    assert_eq!(saved, StatusCode::OK);
    let body = json!({"model":"gpt-6.3-astra"});
    let (status, res) = f.admin(&path, body.clone()).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    assert_eq!(f.admin(&path, body.clone()).await.0, StatusCode::CONFLICT);
    let report = finished(&f).await;
    assert_eq!(
        report["warnings"][0]["score"]["accepted"], "gpt-5.4",
        "{report}"
    );
    assert_eq!(report["latest"]["score"]["valid"], 3);
    assert_eq!(report["latest"]["reasoningEffort"], "xhigh");
    assert!(!report.to_string().contains("expected_count"));
    let requests: Vec<Value> = f
        .upstream
        .calls
        .lock()
        .unwrap()
        .iter()
        .filter(|(p, _, _)| p.ends_with("/responses"))
        .map(|(_, _, b)| serde_json::from_slice(b).unwrap())
        .collect();
    assert_eq!(requests.len(), 3);
    for r in &requests {
        assert_eq!(r["model"], body["model"]);
        assert_eq!(r["reasoning"], json!({"effort":"xhigh"}));
        assert_eq!(r["store"], false);
        assert_eq!(r["input"].as_array().unwrap().len(), 1);
        assert_eq!(r["tools"], json!([]));
        assert!(r["input"][0]["content"].as_str().unwrap().contains("355"));
    }
    assert_ne!(requests[0]["input"], requests[1]["input"]);
    let stats = f.state.operations.statistics(Default::default()).unwrap();
    let records: Vec<_> = stats["records"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["action"] == "model_trace")
        .collect();
    assert_eq!(records.len(), 3);
    assert!(records.iter().all(|r| r["accountId"] == f.account
        && r["model"] == body["model"]
        && r["reasoningEffort"] == "xhigh"
        && r["outputTokens"] == 220));
    *f.upstream.response_override.lock().unwrap() = None;
    assert_eq!(f.admin(&path, body).await.0, StatusCode::ACCEPTED);
    let second = finished(&f).await;
    assert_eq!(second["warnings"], report["warnings"]);
    assert_eq!(second["latest"]["score"]["valid"], 0, "{second}");
}

#[tokio::test]
async fn model_trace_cancel_stops_next_probe_and_releases_account() {
    let f = Fixture::new("http-sse").await;
    let path = format!("/api/accounts/{}/model-trace", f.account);
    let body = json!({"model":"gpt-5.4"});
    assert_eq!(f.admin(&path, body).await.0, StatusCode::ACCEPTED);
    assert_eq!(
        f.admin(&format!("{path}/cancel"), json!({})).await.0,
        StatusCode::OK
    );
    assert!(finished(&f).await.is_null());
    assert!(
        f.upstream
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(p, _, _)| p.ends_with("/responses"))
            .count()
            <= 1
    );
}

#[tokio::test]
async fn model_trace_settings_updates_are_revisioned_and_never_probe_accounts() {
    let f = Fixture::new("http-sse").await;
    let revision = f.revision();
    let path = "/api/settings/model-trace/update";
    let before = f.upstream.calls.lock().unwrap().len();
    let body = json!({"action":"restore","revision":revision});
    assert_eq!(f.admin(path, body.clone()).await.0, StatusCode::OK);
    let settings = f.state.operations.snapshot();
    assert_eq!(settings["modelTrace"]["autoUpdate"], false);
    assert_eq!(settings["modelTrace"]["schedule"]["enabled"], true);
    assert_eq!(f.admin(path, body).await.0, StatusCode::CONFLICT);
    let (status, _) = f
        .admin(
            path,
            json!({"action":"update","revision":f.revision(),"url":"http://invalid"}),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(f.upstream.calls.lock().unwrap().len(), before);
}
