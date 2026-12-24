use super::*;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

#[test]
fn native_audio_and_video_results_require_declared_features_and_inline_data() {
    let url =
        "data:audio/wav;base64,UklGRiYAAABXQVZFZm10IBAAAAABAAEAgD4AAAB9AAACABAAZGF0YQIAAAAAAA==";
    let audio = json!([{"type":"audio","url":url}]);
    let result = json!([
        {"type":"inputText","text":"0s"},
        {"type":"inputImage","imageUrl":"data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAABAAAAAQCAIAAACQkWg2AAAAFUlEQVR4nGNgYPhPIhrVMKph2GoAAJLb/wFh5Z4RAAAAAElFTkSuQmCC"},
        {"type":"inputAudio","audioUrl":url}
    ]);
    let features = required_features(&json!({"method":"thread/start","id":1,
        "params":{"model":"gpt-6.3-astra","capabilities":["audioInput","imageInput"]}}))
    .unwrap();
    validate_parts(&audio, &features, false).unwrap();
    validate_parts(&result, &features, true).unwrap();
    assert!(validate_parts(&audio, &[Feature::ImageInput], false).is_err());
    assert!(validate_parts(&result, &[Feature::ImageInput], true).is_err());
    assert!(validate_parts(&result, &[Feature::AudioInput], true).is_err());
    for part in [
        json!({"type":"audio","url":"https://example.invalid/sample.wav"}),
        json!({"type":"localAudio","path":"/tmp/recording.wav"}),
        json!({"type":"audio","url":url,"fileId":"file-a"}),
    ] {
        assert!(validate_parts(&json!([part]), &features, false).is_err());
    }
    assert!(
        validate_parts(
            &json!([{"type":"inputAudio","audioUrl":"file:///tmp/sample.wav"}]),
            &features,
            true
        )
        .is_err()
    );
}

#[tokio::test]
async fn rate_limit_settles_both_native_auth_modes_without_waiting_for_client_close() {
    for auth in ["chatgpt", "native-api-key"] {
        check_failed_turn(auth, "rateLimitExceeded", "UPSTREAM_RATE_LIMITED", false).await;
    }
}

#[tokio::test]
async fn account_quota_settles_immediately_but_session_budget_does_not_block_the_account() {
    check_failed_turn(
        "chatgpt",
        "usageLimitExceeded",
        "UPSTREAM_QUOTA_EXHAUSTED",
        false,
    )
    .await;
    check_failed_turn(
        "chatgpt",
        "sessionBudgetExceeded",
        "UPSTREAM_SESSION_BUDGET_EXHAUSTED",
        true,
    )
    .await;
}

#[tokio::test]
async fn rejected_turn_keeps_native_session_open_for_explicit_client_close() {
    for auth in ["chatgpt", "native-api-key"] {
        check_failed_turn(auth, "badRequest", "UPSTREAM_REQUEST_REJECTED", true).await;
    }
}

async fn check_failed_turn(auth: &str, info: &'static str, code: &str, client_close: bool) {
    let (client, server) = tokio::io::duplex(65536);
    let (reader, writer) = tokio::io::split(client);
    let rpc = Rpc::from_io(reader, writer);
    let server = tokio::spawn(async move {
        let (reader, mut writer) = tokio::io::split(server);
        let mut lines = BufReader::new(reader).lines();
        while let Some(line) = lines.next_line().await.unwrap() {
            let request: Value = serde_json::from_str(&line).unwrap();
            let result = match request["method"].as_str().unwrap() {
                "thread/start" => {
                    json!({"thread":{"id":"thread"},"model":"fixture","modelProvider":"openai","sandbox":{"type":"readOnly"},"approvalPolicy":"untrusted"})
                }
                "turn/start" => json!({"turn":{"id":"turn"}}),
                method => panic!("unexpected RPC: {method}"),
            };
            writer
                .write_all(format!("{}\n", json!({"id":request["id"],"result":result})).as_bytes())
                .await
                .unwrap();
            if request["method"] == "turn/start" {
                writer.write_all(format!("{}\n", json!({"method":"turn/completed","params":{"threadId":"thread","turn":{"id":"turn","status":"failed","error":{"codexErrorInfo":info}}}})).as_bytes()).await.unwrap();
            }
        }
    });
    let provider = Provider {
        execution: crate::provider::Execution::Native,
        id: "openai".into(),
        model: "fixture".into(),
        base_url: "https://example.invalid/v1".into(),
        auth: auth.into(),
        forward_headers: vec![],
        required_headers: vec![],
        mcp_servers: vec![],
    };
    let (input, mut incoming) = mpsc::channel(4);
    let (outgoing, mut output) = mpsc::channel(8);
    let session_rpc = rpc.clone();
    let session = tokio::spawn(async move {
        run(
            &session_rpc,
            &provider,
            Path::new("."),
            json!({"id":1,"method":"thread/start","params":{"model":"fixture"}}),
            &mut incoming,
            outgoing,
            CancellationToken::new(),
        )
        .await
    });
    input.send(json!({"id":2,"method":"turn/start","params":{"input":[{"type":"text","text":"fixture"}]}})).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(event) = output.recv().await {
            if event["method"] == "turn/completed" {
                assert_eq!(event["params"]["turn"]["error"]["codexErrorInfo"], info);
                return;
            }
        }
        panic!("native completion was not forwarded");
    })
    .await
    .unwrap();
    if client_close {
        input
            .send(json!({"id":3,"method":"session/close"}))
            .await
            .unwrap();
        let reply = tokio::time::timeout(Duration::from_secs(2), output.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reply, json!({"id":3,"result":{}}));
    }
    let result = tokio::time::timeout(Duration::from_secs(2), session)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(result.error_code.as_deref(), Some(code));
    assert_eq!(
        result.error_message,
        Some(crate::execution::native_failure(&json!({"codexErrorInfo":info})).message)
    );
    assert_eq!(result.outcome, "failed");
    rpc.close();
    server.abort();
}

#[tokio::test]
async fn membership_change_allows_completion_but_not_another_turn_on_the_session() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let (client, peer) = tokio::io::duplex(65536);
    let (reader, writer) = tokio::io::split(client);
    let rpc = Rpc::from_io(reader, writer);
    let provider: Provider = serde_json::from_value(json!({
        "id":"openai","model":"fixture","baseUrl":"https://example.invalid/v1",
        "auth":"chatgpt","requiredHeaders":[],"forwardHeaders":[],"mcpServers":[]
    }))
    .unwrap();
    let (input, mut incoming) = mpsc::channel(4);
    let (outgoing, mut output) = mpsc::channel(8);
    let member = AtomicBool::new(true);
    let session = run_with_turn_check(
        &rpc,
        &provider,
        Path::new("."),
        json!({"id":1,"method":"thread/start","params":{"model":"fixture","requestUserInput":true}}),
        &mut incoming,
        outgoing,
        CancellationToken::new(),
        |_| {
            if member.load(Ordering::SeqCst) {
                Ok(())
            } else {
                Err(Error::new("ROUTE_CHANGED", "账户已移出分组。"))
            }
        },
    );
    let (read, mut write) = tokio::io::split(peer);
    let mut lines = BufReader::new(read).lines();
    let exchange = async {
        let turn = |id| json!({"id":id,"method":"turn/start","params":{"input":[{"type":"text","text":"x"}]}});
        input.send(turn(2)).await.unwrap();
        for (method, result) in [
            (
                "thread/start",
                json!({"thread":{"id":"thread"},"model":"fixture","modelProvider":"openai","sandbox":{"type":"readOnly"},"approvalPolicy":"untrusted"}),
            ),
            ("turn/start", json!({"turn":{"id":"first"}})),
        ] {
            let req: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(req["method"], method);
            let reply = json!({"id":req["id"],"result":result});
            write
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();
            output.recv().await.unwrap();
        }
        let question = json!({"id":"q1","method":"item/tool/requestUserInput","params":{"threadId":"thread","turnId":"first","itemId":"qa","questions":[{"id":"choice","question":"Choice","header":"Choose"}],"isBlocking":true}});
        write
            .write_all(format!("{question}\n").as_bytes())
            .await
            .unwrap();
        assert_eq!(output.recv().await.unwrap(), question);
        let answer = json!({"id":"q1","result":{"answers":{"choice":{"answers":["A"]}}}});
        input.send(answer.clone()).await.unwrap();
        let forwarded: Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(forwarded, answer);
        member.store(false, Ordering::SeqCst);
        let done = json!({"method":"turn/completed","params":{"threadId":"thread","turn":{"id":"first","status":"completed"}}});
        write
            .write_all(format!("{done}\n").as_bytes())
            .await
            .unwrap();
        assert_eq!(output.recv().await.unwrap(), done);
        input.send(turn(3)).await.unwrap();
        assert!(output.recv().await.is_none());
    };
    let (summary, ()) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(session, exchange)
    })
    .await
    .unwrap();
    let summary = summary.unwrap();
    assert_eq!(summary.turn_id, "first");
    assert_eq!(summary.error_code.as_deref(), Some("ROUTE_CHANGED"));
    rpc.close();
}

#[test]
fn native_callbacks_are_typed_and_cannot_authorize_host_operations() {
    let question = callback::Callback::questions(&json!({"questions":[{"id":"a"}]})).unwrap();
    assert!(
        question
            .validate(&json!({"answers":{"b":{"answers":["x"]}}}), &[])
            .is_err()
    );
    assert!(
        question
            .validate(&json!({"decision":"accept"}), &[])
            .is_err()
    );
    validate_reply(
        &json!({"success":true,"structuredContent":{"data":[1,2]}}),
        &[],
    )
    .unwrap();
    validate_reply(&json!({"success":false,"errorMessage":"offline"}), &[]).unwrap();
    for value in [
        json!({"success":true,"errorMessage":"x"}),
        json!({"success":false,"structuredContent":false}),
        json!({"success":true,"structuredContent":{},"contentItems":[]}),
    ] {
        assert!(validate_reply(&value, &[]).is_err());
    }
    assert!(options::fields(&json!({"input":[],"cwd":"/"}), &["input"]).is_err());
    assert!(options::fields(&json!({"input":[],"approvalPolicy":"never"}), &["input"]).is_err());
    let spec = json!({"type":"namespace","name":"client","description":"example","tools":[{"type":"function","name":"clock","description":"time","inputSchema":{"type":"object"},"outputSchema":{"type":"string"}}]});
    let tools = crate::protocol_tools::from_native(std::slice::from_ref(&spec)).unwrap();
    assert_eq!(
        crate::protocol_tools::native(&tools)[0]["tools"][0]["outputSchema"],
        spec["tools"][0]["outputSchema"]
    );
}
