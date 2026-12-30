//! Drive an actual callback batch through the native RPC reader and writer.
use super::*;
use tokio::time::{Instant, sleep};

async fn send_frame(write: &mut (impl tokio::io::AsyncWrite + Unpin), event: Value) {
    write
        .write_all(format!("{event}\n").as_bytes())
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn stalled_tool_replies_and_missing_terminals_fail_once_without_replaying() {
    if !crate::native_cache::enabled() {
        return;
    }
    let override_secs = std::env::var("BRIDGE_NATIVE_OUTPUT_IDLE_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|v| (30..=1800).contains(v));
    for case in [
        "missing_ack",
        "partial_ack",
        "silent_after_ack",
        "reasoning",
        "stalled_after_reasoning",
        "more_reasoning",
        "raw_only",
        "fatal",
        "fatal_terminal",
        "idle",
        "still_active",
        "wrong_thread",
        "unsupported",
        "race",
        "cancel",
    ] {
        let (provider, owner) = interrupt_fixture();
        let dir = tempfile::tempdir().unwrap();
        let tools = json!([{"type":"function","name":"echo"}]);
        let first = Request::parse(json!({"model":"m","input":"first","tools":tools})).unwrap();
        let (client, peer) = tokio::io::duplex(65536);
        let (read, write) = tokio::io::split(client);
        let rpc = Rpc::from_io(read, write);
        rpc.enable_client_tools();
        let mut events = rpc.subscribe_thread("thread");
        let (read, mut write) = tokio::io::split(peer);
        let mut lines = BufReader::new(read).lines();
        let mut calls = Vec::new();
        let mut output = Vec::new();
        let mut results = Vec::new();
        for id in ["a", "b"] {
            send_frame(
                &mut write,
                json!({"id":id,"method":"item/tool/call","params":{
                "threadId":"thread","turnId":"turn","callId":id,"tool":"echo","arguments":{}}}),
            )
            .await;
            calls.push(continuation::callback(&first, &events.recv().await.unwrap()).unwrap());
            output.push(
                json!({"type":"function_call","id":format!("fc_{id}"),"call_id":id,
                "name":"echo","arguments":"{}","status":"completed"}),
            );
            results.push(
                json!({"type":"function_call_output","call_id":id,"output":"PRIVATE_RESULT"}),
            );
        }
        let mut saved = reuse::Session::new(
            "thread".into(),
            dir.path().into(),
            &owner,
            &first,
            &first.input,
            &output,
        )
        .unwrap();
        saved.calls = calls;
        let mut session = Some(saved);
        let mut continuation = continuation::Continuation {
            incoming: Some(continuation::Waiting::new(continuation::TurnGuard::new(
                rpc.clone(),
                "thread".into(),
                "turn".into(),
                events,
                None,
            ))),
            ..Default::default()
        };
        // Client execution and the time between requests consume no reply budget.
        tokio::time::advance(Duration::from_secs(3600)).await;
        let mut history = first.input.clone();
        history.extend(output);
        history.extend(results.clone());
        let request = Request::parse(json!({"model":"m","input":history,"tools":tools})).unwrap();
        let (tx, mut rx) = mpsc::channel(32);
        let cancel = CancellationToken::new();
        let work = run_profiled(
            &rpc,
            &provider,
            dir.path(),
            &request,
            &request.input,
            tx,
            cancel.clone(),
            None,
            Some(reuse::Reuse {
                access: &owner,
                session: &mut session,
                continuation: Some(&mut continuation),
                defaults: Default::default(),
            }),
        );
        let success = matches!(
            case,
            "reasoning"
                | "more_reasoning"
                | "raw_only"
                | "still_active"
                | "wrong_thread"
                | "unsupported"
                | "race"
        );
        let native = async {
            for id in ["a", "b"] {
                let reply: Value =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                assert_eq!(reply["id"], id);
                assert_eq!(reply["result"]["success"], true);
            }
            let start = Instant::now();
            for (index, item) in results.iter().enumerate() {
                if case == "missing_ack"
                    || (case == "partial_ack" && index == 1)
                    || case == "reasoning"
                {
                    continue;
                }
                let (method, echo) = if case == "raw_only" {
                    ("rawResponseItem/completed", item.clone())
                } else {
                    (
                        "item/completed",
                        json!({"type":"dynamicToolCall","id":item["call_id"],"status":"completed","success":true}),
                    )
                };
                send_frame(&mut write,json!({"method":method,"params":{"threadId":"thread","turnId":"turn","item":echo}})).await;
            }
            let fatal = json!({"method":"error","params":{"threadId":"thread","turnId":"turn","willRetry":false,
                "error":{"codexErrorInfo":"usageLimitExceeded","message":"PRIVATE_REASON"}}});
            let mut other = fatal.clone();
            other["params"]["turnId"] = json!("other");
            send_frame(&mut write, other).await;
            let mut retry = fatal.clone();
            retry["params"]["willRetry"] = json!(true);
            send_frame(&mut write, retry).await;
            match case {
                "fatal" | "fatal_terminal" => {
                    send_frame(&mut write, fatal.clone()).await;
                    sleep(Duration::from_secs(2)).await;
                    send_frame(&mut write, fatal).await;
                    send_frame(&mut write,json!({"method":"rawResponse/completed","params":{"threadId":"thread","turnId":"turn",
                        "usage":{"inputTokens":7,"outputTokens":3,"totalTokens":10}}})).await;
                    if case == "fatal_terminal" {
                        send_frame(&mut write,json!({"method":"turn/completed","params":{"threadId":"thread","turn":{"id":"turn","status":"failed"}}})).await;
                        return;
                    }
                }
                "idle" | "still_active" | "wrong_thread" | "unsupported" | "race" | "cancel" => {
                    send_frame(&mut write,json!({"method":"thread/status/changed","params":{"threadId":"thread","status":{"type":"idle"}}})).await;
                    let probe: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                    assert_eq!(probe["method"],"thread/read");
                    assert_eq!(probe["params"],json!({"threadId":"thread","includeTurns":false}));
                    assert_eq!(start.elapsed().as_secs(),5);
                    let id = if case=="wrong_thread" {"sibling"} else {"thread"};
                    let status = if case=="still_active" {"active"} else {"idle"};
                    match case {
                        "cancel" => cancel.cancel(),
                        "race" => {} // Real completion must not wait behind the read.
                        "unsupported" => send_frame(&mut write,json!({"id":probe["id"],"error":{"code":-32601,"message":"unsupported"}})).await,
                        _ => send_frame(&mut write,json!({"id":probe["id"],"result":{"thread":{"id":id,"status":{"type":status}}}})).await,
                    }
                }
                "reasoning" => send_frame(&mut write,json!({"method":"item/started","params":{"threadId":"thread","turnId":"turn","item":{"type":"reasoning","id":"rs"}}})).await,
                "stalled_after_reasoning" | "more_reasoning" => {
                    // app-server emits both completions, then nothing while the next
                    // function's arguments are being generated. No dynamicToolCall yet.
                    let item = json!({"type":"reasoning","id":"rs","summary":[]});
                    let params = json!({"threadId":"thread","turnId":"turn","item":item});
                    send_frame(&mut write, json!({"method":"item/started","params":params})).await;
                    sleep(Duration::from_secs(10)).await;
                    for method in ["item/completed", "rawResponseItem/completed"] {
                        send_frame(&mut write, json!({"method":method,"params":params})).await;
                    }
                    sleep(Duration::from_secs(5)).await;
                    send_frame(&mut write, json!({"method":"thread/tokenUsage/updated","params":{"threadId":"thread","turnId":"turn"}})).await;
                    send_frame(&mut write, json!({"method":"item/started","params":{
                        "threadId":"thread","turnId":if case == "more_reasoning" {"turn"} else {"other"},
                        "item":{"type":"reasoning","id":"rs_next"}}})).await;
                }
                _ => {
                    send_frame(&mut write,json!({"method":"thread/tokenUsage/updated","params":{"threadId":"thread","turnId":"turn"}})).await;
                    send_frame(&mut write,json!({"method":"item/completed","params":{"threadId":"thread","turnId":"other",
                        "item":{"type":"dynamicToolCall","id":"b","success":true,"status":"completed"}}})).await;
                }
            }
            if success {
                if case != "race" {
                    let delay = if matches!(case, "reasoning" | "more_reasoning") {
                        1100
                    } else {
                        100
                    };
                    sleep(Duration::from_secs(
                        override_secs.map_or(delay, |limit| (limit / 3).min(delay)),
                    ))
                    .await;
                }
                send_frame(&mut write,json!({"method":"rawResponseItem/completed","params":{"threadId":"thread","turnId":"turn",
                    "item":{"type":"message","id":"msg","role":"assistant","content":[{"type":"output_text","text":"answer"}]}}})).await;
                send_frame(&mut write,json!({"method":"thread/status/changed","params":{"threadId":"thread","status":{"type":"idle"}}})).await;
                send_frame(&mut write,json!({"method":"turn/completed","params":{"threadId":"thread","turn":{"id":"turn","status":"completed"}}})).await;
            } else {
                let interrupt: Value =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                assert_eq!(interrupt["method"], "turn/interrupt", "{case}");
                assert_eq!(
                    interrupt["params"],
                    json!({"threadId":"thread","turnId":"turn"})
                );
                let expected = match case {
                    "missing_ack" | "partial_ack" => override_secs.unwrap_or(60),
                    "silent_after_ack" => override_secs.unwrap_or(300),
                    "stalled_after_reasoning" => override_secs.unwrap_or(10 + 120),
                    _ => 5,
                };
                assert_eq!(start.elapsed().as_secs(), expected, "{case}");
                send_frame(&mut write, json!({"id":interrupt["id"],"result":{}})).await;
                send_frame(&mut write,json!({"method":"turn/completed","params":{"threadId":"thread","turn":{"id":"turn","status":"interrupted"}}})).await;
            }
        };
        let (summary, ()) = tokio::time::timeout(Duration::from_secs(1900), async {
            tokio::join!(work, native)
        })
        .await
        .unwrap();
        let summary = summary.unwrap();
        assert!(summary.cleanup_confirmed, "{case}");
        assert!(continuation.incoming.is_none() && continuation.waiting.is_none());
        let mut terminals = vec![];
        while let Some(event) = rx.recv().await {
            if crate::upstream::dispatch::response_terminal(event["type"].as_str().unwrap()) {
                terminals.push(event);
            }
        }
        if case == "cancel" {
            assert_eq!(summary.outcome, "cancelled");
        } else {
            assert_eq!(terminals.len(), 1, "{case}");
            assert_eq!(
                terminals[0]["type"],
                if success {
                    "response.completed"
                } else {
                    "response.failed"
                },
                "{case}"
            );
        }
        if !success {
            assert!(session.is_none(), "{case}");
            let expected = match case {
                "idle" => "UPSTREAM_INVALID_RESPONSE",
                "fatal" | "fatal_terminal" => {
                    assert_eq!(summary.usage.as_ref().unwrap().total_tokens, 10);
                    "UPSTREAM_QUOTA_EXHAUSTED"
                }
                "cancel" => "REQUEST_CANCELLED",
                _ => "UPSTREAM_TIMEOUT",
            };
            assert_eq!(summary.error_code.as_deref(), Some(expected), "{case}");
            if case == "stalled_after_reasoning" {
                assert!(
                    summary
                        .error_message
                        .as_deref()
                        .unwrap()
                        .contains("推理项已结束")
                );
                assert!(summary.first_delta_at.is_none());
                assert!(summary.model_first_response_ms().is_some());
            }
            assert!(!summary.error_message.unwrap().contains("PRIVATE"));
        }
        rpc.close();
        assert!(
            lines.next_line().await.unwrap().is_none(),
            "unexpected replay or interrupt: {case}"
        );
    }
}
