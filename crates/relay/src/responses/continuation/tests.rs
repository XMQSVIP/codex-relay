use super::*;
use crate::{
    operations::ClientAccess,
    provider::{Execution, Provider},
    responses::{reuse::Reuse, run_profiled},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    sync::mpsc,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

fn access() -> ClientAccess {
    ClientAccess {
        alternatives: vec![],
        group_models: vec![],
        denied_models: vec![],
        fast_mode: false,
        key_id: Uuid::new_v4(),
        group_id: Uuid::new_v4(),
        models: vec![],
    }
}
fn provider() -> Provider {
    Provider {
        execution: Execution::Native,
        id: "p".into(),
        model: "m".into(),
        base_url: "http://127.0.0.1/v1".into(),
        auth: "api-key".into(),
        forward_headers: vec![],
        required_headers: vec![],
        mcp_servers: vec![],
    }
}

#[tokio::test]
async fn terminal_confirmation_wins_over_a_rejected_or_missing_interrupt_reply() {
    for reply in ["before", "after", "missing"] {
        let (client, peer) = tokio::io::duplex(4096);
        let (read, write) = tokio::io::split(client);
        let rpc = Rpc::from_io(read, write);
        let mut events = rpc.subscribe_thread("thread");
        let server = tokio::spawn(async move {
            let (read, mut write) = tokio::io::split(peer);
            let line = BufReader::new(read)
                .lines()
                .next_line()
                .await
                .unwrap()
                .unwrap();
            let frame: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(frame["method"], "turn/interrupt");
            let rejected = json!({"id":frame["id"],"error":{"code":-32600,"message":"Turn already completed"}});
            let completed = json!({"method":"turn/completed","params":{"threadId":"thread","turn":{"id":"turn","status":"completed"}}});
            for event in match reply {
                "before" => vec![rejected, completed],
                "after" => vec![completed, rejected],
                _ => vec![completed],
            } {
                write
                    .write_all(format!("{event}\n").as_bytes())
                    .await
                    .unwrap();
            }
            std::future::pending::<()>().await;
        });
        assert!(interrupt(&rpc, "thread", "turn", &mut events).await);
        server.abort();
        rpc.close();
    }
}

#[tokio::test]
async fn queued_terminal_cleanup_requires_the_exact_thread_and_turn() {
    for matching in [false, true] {
        let (client, peer) = tokio::io::duplex(4096);
        let (read, write) = tokio::io::split(client);
        let rpc = Rpc::from_io(read, write);
        let (tx, mut events) = notifications::channel(8);
        for (thread, turn) in [("other", "turn"), ("thread", "old")] {
            tx.send(json!({"method":"turn/completed","params":{"threadId":thread,"turn":{"id":turn,"status":"completed"}}})).unwrap();
        }
        if matching {
            tx.send(json!({"method":"turn/completed","params":{"threadId":"thread","turn":{"id":"turn","status":"completed"}}})).unwrap();
        }
        drop(tx);
        assert_eq!(
            interrupt(&rpc, "thread", "turn", &mut events).await,
            matching
        );
        rpc.close();
        drop(peer);
    }
}

#[tokio::test]
async fn lagged_notifications_do_not_skip_interrupt_or_terminal_confirmation() {
    let (client, peer) = tokio::io::duplex(4096);
    let (read, write) = tokio::io::split(client);
    let rpc = Rpc::from_io(read, write);
    let (tx, mut events) = notifications::channel(2);
    for _ in 0..4 {
        tx.send(json!({"method":"item/agentMessage/delta","params":{"threadId":"thread","turnId":"turn","delta":"late"}})).unwrap();
    }
    let server = tokio::spawn(async move {
        let (read, mut write) = tokio::io::split(peer);
        let line = BufReader::new(read)
            .lines()
            .next_line()
            .await
            .unwrap()
            .unwrap();
        let frame: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(frame["method"], "turn/interrupt");
        write
            .write_all(format!("{}\n", json!({"id":frame["id"],"result":{}})).as_bytes())
            .await
            .unwrap();
        tx.send(json!({"method":"turn/completed","params":{"threadId":"thread","turn":{"id":"turn","status":"interrupted"}}})).unwrap();
        std::future::pending::<()>().await;
    });
    assert!(interrupt(&rpc, "thread", "turn", &mut events).await);
    server.abort();
    rpc.close();
}

#[tokio::test]
async fn waiting_cleanup_preserves_consumed_and_queued_completion_evidence() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    for case in [
        "consumed",
        "queued",
        "invalid_then_terminal",
        "other_thread",
        "other_turn",
    ] {
        let (client, peer) = tokio::io::duplex(4096);
        let (read, write) = tokio::io::split(client);
        let rpc = Rpc::from_io(read, write);
        let (tx, events) = notifications::channel(8);
        let terminal = |thread: &str, turn: &str| json!({"method":"turn/completed","params":{"threadId":thread,"turn":{"id":turn,"status":"completed"}}});
        if case == "invalid_then_terminal" {
            tx.send(json!({"method":"rawResponse/completed","params":{"threadId":"thread","turnId":"turn"}})).unwrap();
        }
        tx.send(terminal(
            if case == "other_thread" {
                "other"
            } else {
                "thread"
            },
            if case == "other_turn" {
                "other"
            } else {
                "turn"
            },
        ))
        .unwrap();
        let mut waiting = Waiting::new(TurnGuard::new(
            rpc.clone(),
            "thread".into(),
            "turn".into(),
            events,
            None,
        ));
        if case != "queued" {
            assert!(!waiting.unchanged());
            if case == "consumed" {
                assert!(!waiting.unchanged());
            }
        }
        let interrupts = Arc::new(AtomicUsize::new(0));
        let seen = interrupts.clone();
        let server = tokio::spawn(async move {
            let (read, mut write) = tokio::io::split(peer);
            let line = BufReader::new(read)
                .lines()
                .next_line()
                .await
                .unwrap()
                .unwrap();
            let frame: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(frame["method"], "turn/interrupt");
            seen.fetch_add(1, Ordering::SeqCst);
            write
                .write_all(format!("{}\n", json!({"id":frame["id"],"result":{}})).as_bytes())
                .await
                .unwrap();
            tx.send(terminal("thread", "turn")).unwrap();
            std::future::pending::<()>().await;
        });
        assert!(waiting.guard.cleanup().await, "{case}");
        assert_eq!(
            interrupts.load(Ordering::SeqCst),
            usize::from(case.starts_with("other_")),
            "{case}"
        );
        server.abort();
        rpc.close();
    }
}

#[tokio::test]
async fn cancelled_cleanup_attempt_keeps_its_original_notification_receiver() {
    let (client, peer) = tokio::io::duplex(4096);
    let (read, write) = tokio::io::split(client);
    let rpc = Rpc::from_io(read, write);
    let (tx, events) = notifications::channel(8);
    let mut guard = TurnGuard::new(rpc.clone(), "thread".into(), "turn".into(), events, None);
    let (seen, interrupted) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (read, mut write) = tokio::io::split(peer);
        let mut lines = BufReader::new(read).lines();
        let frame: Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(frame["method"], "turn/interrupt");
        write
            .write_all(format!("{}\n", json!({"id":frame["id"],"result":{}})).as_bytes())
            .await
            .unwrap();
        seen.send(()).unwrap();
        assert!(
            lines.next_line().await.unwrap().is_none(),
            "no duplicate interrupt after a queued completion"
        );
    });
    {
        let cleanup = guard.cleanup();
        tokio::pin!(cleanup);
        tokio::select! {
            _ = &mut cleanup => panic!("cleanup cannot finish before confirmation"),
            _ = interrupted => {},
        }
    }
    tx.send(json!({"method":"turn/completed","params":{"threadId":"thread","turn":{"id":"turn","status":"completed"}}})).expect("cancelling cleanup must not drop the receiver");
    assert!(guard.cleanup().await);
    rpc.close();
    server.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn dropping_receipt_wait_preserves_the_already_consumed_terminal() {
    let (client, peer) = tokio::io::duplex(4096);
    let (read, write) = tokio::io::split(client);
    let rpc = Rpc::from_io(read, write);
    let (tx, events) = notifications::channel(8);
    let mut guard = TurnGuard::new(rpc.clone(), "thread".into(), "turn".into(), events, None);
    let mut lines = BufReader::new(peer).lines();
    let server = async {
        let frame: Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(frame["method"], "turn/interrupt");
        tx.send(json!({"method":"turn/completed","params":{"threadId":"thread","turn":{"id":"turn","status":"interrupted"}}})).unwrap();
    };
    let (_, result) = tokio::join!(
        server,
        tokio::time::timeout(
            std::time::Duration::from_millis(100),
            guard.cleanup_observed(None, |_, _, _| true)
        )
    );
    assert!(
        result.is_err(),
        "still waiting for the missing acknowledgement"
    );
    assert!(guard.completed);
    assert!(guard.cleanup().await);
    rpc.close();
    assert!(lines.next_line().await.unwrap().is_none());
}

#[tokio::test]
async fn model_deltas_while_waiting_invalidate_continuation_without_losing_cleanup() {
    for method in [
        "item/agentMessage/delta",
        "item/reasoning/summaryTextDelta",
        "item/reasoning/textDelta",
    ] {
        let (client, _peer) = tokio::io::duplex(4096);
        let (read, write) = tokio::io::split(client);
        let rpc = Rpc::from_io(read, write);
        let (tx, events) = notifications::channel(8);
        let mut waiting = Waiting::new(TurnGuard::new(
            rpc.clone(),
            "thread".into(),
            "turn".into(),
            events,
            None,
        ));
        for notification in ["thread/tokenUsage/updated", "thread/status/changed"] {
            tx.send(json!({"method":notification,"params":{"threadId":"thread","turnId":"turn"}}))
                .unwrap();
        }
        assert!(
            waiting.unchanged(),
            "status notifications do not change the waiting context"
        );
        tx.send(json!({"method":method,"params":{"threadId":"thread","turnId":"turn","itemId":"message","delta":"new model output"}})).unwrap();
        assert!(
            !waiting.unchanged(),
            "{method} changes model context before any tool reply was submitted"
        );
        tx.send(json!({"method":"turn/completed","params":{"threadId":"thread","turn":{"id":"turn","status":"completed"}}})).unwrap();
        assert!(waiting.guard.cleanup().await);
        rpc.close();
    }
}

#[tokio::test]
async fn only_a_definitive_error_on_the_waiting_turn_blocks_the_next_reply() {
    for mid_batch in [false, true] {
        let (rpc, _frames) = Rpc::new();
        let (tx, events) = notifications::channel(8);
        let mut waiting = Waiting::new(TurnGuard::new(
            rpc,
            "thread".into(),
            "turn".into(),
            events,
            None,
        ));
        if mid_batch {
            assert!(waiting.submission_valid());
        }
        for (thread, turn, retry) in [
            ("thread", "turn", json!(true)),
            ("thread", "turn", Value::Null),
            ("thread", "other", json!(false)),
            ("other", "turn", json!(false)),
            ("thread", "turn", json!(false)),
        ] {
            tx.send(
                json!({"method":"error","params":{"threadId":thread,"turnId":turn,
                "willRetry":retry,"error":{"codexErrorInfo":"other"}}}),
            )
            .unwrap();
            let failed = thread == "thread" && turn == "turn" && retry == false;
            let valid = if mid_batch {
                waiting.submission_valid()
            } else {
                waiting.unchanged()
            };
            assert_eq!(valid, !failed);
        }
        assert!(!waiting.guard.completed);
        assert!(!waiting.submission_valid());
        tx.send(json!({"method":"turn/completed","params":{"threadId":"thread","turn":{"id":"turn","status":"failed"}}})).unwrap();
        assert!(waiting.cleanup().await);
    }
}

#[tokio::test]
async fn tool_results_resume_the_same_turn_and_usage_is_per_response() {
    tool_roundtrip(false, None, false).await;
}

#[tokio::test]
async fn tool_results_resume_across_native_compactions_with_long_history() {
    tool_roundtrip(true, None, false).await;
}

#[tokio::test]
async fn live_settings_change_before_tool_results_and_do_not_restart_the_turn() {
    tool_roundtrip(false, Some("applied"), false).await;
}

#[tokio::test]
async fn rejected_or_unavailable_settings_never_answer_tools_or_replay() {
    for status in ["rejected", "targetUnavailable", "unknown"] {
        tool_roundtrip(false, Some(status), false).await;
        tool_roundtrip(false, Some(status), true).await;
    }
}

#[tokio::test]
async fn history_settings_update_resumes_the_waiting_turn() {
    tool_roundtrip(false, Some("applied"), true).await;
    tool_roundtrip(true, Some("applied"), true).await;
}

async fn tool_roundtrip(compact: bool, update: Option<&'static str>, history_update: bool) {
    if !crate::native_cache::enabled() {
        return;
    }
    let (client, peer) = tokio::io::duplex(65536);
    let (read, write) = tokio::io::split(client);
    let rpc = Rpc::from_io(read, write);
    let (done, finished) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (read, mut write) = tokio::io::split(peer);
        let mut lines = BufReader::new(read).lines();
        let mut starts = 0;
        let mut answers = 0;
        let mut injected = 0;
        let mut updated = false;
        while let Some(line) = lines.next_line().await.unwrap() {
            let frame: Value = serde_json::from_str(&line).unwrap();
            let mut out = Vec::new();
            match frame["method"].as_str() {
                Some("thread/start")=>out.push(json!({"id":frame["id"],"result":{"thread":{"id":"thread"},"model":"m","modelProvider":"p","sandbox":{"type":"readOnly"},"approvalPolicy":"untrusted"}})),
                Some("thread/inject_items")=>{
                    assert!(compact);
                    assert_eq!(frame["params"]["items"].as_array().unwrap().len(), 1024);
                    injected+=1;
                    out.push(json!({"id":frame["id"],"result":{}}));
                },
                Some("turn/start")=>{
                    starts+=1;
                    assert_eq!(frame["params"]["input"],json!([{"type":"text","text":"first","text_elements":[]}]));
                    out.push(json!({"id":frame["id"],"result":{"turn":{"id":"turn"}}}));
                    if compact { compaction_events(&mut out, "before-tools"); }
                    out.push(json!({"method":"rawResponseItem/completed","params":{"threadId":"thread","turnId":"turn","item":{"type":"reasoning","id":"rs_fixture","summary":[],"encrypted_content":"synthetic-reasoning"}}}));
                    out.push(json!({"method":"rawResponseItem/completed","params":{"threadId":"thread","turnId":"turn","item":{"type":"function_call","id":"fc","call_id":"call","name":"echo","arguments":"{}"}}}));
                    out.push(json!({"method":"rawResponse/completed","params":{"threadId":"thread","turnId":"turn","usage":{"inputTokens":100,"outputTokens":10,"totalTokens":110,"cachedInputTokens":50}}}));
                    // Exercise callbacks arriving after the model response boundary.
                    out.push(json!({"id":"callback","method":"item/tool/call","params":{"threadId":"thread","turnId":"turn","callId":"call","tool":"echo","arguments":{}}}));
                },
                None=>{
                    assert_eq!(updated, update.is_some(), "live settings must be ready before any tool reply");
                    answers+=1;
                    assert_eq!(frame["id"],"callback");
                    assert_eq!(frame["result"],json!({"success":true,"contentItems":[{"type":"inputText","text":"actual tool result"}]}));
                    out.push(json!({"method":"rawResponseItem/completed","params":{"threadId":"thread","turnId":"turn","item":{"type":"function_call_output","call_id":"call","output":"actual tool result"}}}));
                    if compact { compaction_events(&mut out, "after-tools"); }
                    out.push(json!({"method":"rawResponseItem/completed","params":{"threadId":"thread","turnId":"turn","item":{"type":"message","id":"msg","role":"assistant","content":[{"type":"output_text","text":"answer"}]}}}));
                    out.push(json!({"method":"rawResponse/completed","params":{"threadId":"thread","turnId":"turn","usage":{"inputTokens":120,"outputTokens":5,"totalTokens":125,"cachedInputTokens":100}}}));
                    out.push(json!({"method":"turn/completed","params":{"threadId":"thread","turn":{"id":"turn","status":"completed"}}}));
                },
                Some("turn/settings/update")=>{
                    assert!(update.is_some() && !updated && answers == 0);
                    assert_eq!(frame["params"], json!({"threadId":"thread","turnId":"turn","effort":"high","summary":"detailed","serviceTier":"priority"}));
                    updated = true;
                    out.push(if update == Some("rejected") {
                        json!({"id":frame["id"],"error":{"code":-32600,"message":"Synthetic update rejection"}})
                    } else {
                        json!({"id":frame["id"],"result":{"status":update.unwrap()}})
                    });
                },
                method=>panic!("unexpected native operation {method:?}"),
            }
            for value in out {
                write
                    .write_all(format!("{value}\n").as_bytes())
                    .await
                    .unwrap();
            }
            if answers == 1 || (updated && update != Some("applied")) {
                let _ = finished.await;
                break;
            }
        }
        (starts, answers, injected)
    });
    let tools =
        json!([{"type":"function","name":"echo","parameters":{"type":"object","properties":{}}}]);
    let input = if compact {
        // The client still sends more than 1024 items after native compaction.
        Value::Array(vec![json!({"role":"user","content":"first"}); 1025])
    } else {
        json!("first")
    };
    let request = Request::parse(json!({"model":"m","input":input,"tools":tools})).unwrap();
    let owner = access();
    let directory = tempfile::tempdir().unwrap();
    let mut session = None;
    let mut continuation = Continuation::default();
    let (tx, mut rx) = mpsc::channel(128);
    let summary = run_profiled(
        &rpc,
        &provider(),
        directory.path(),
        &request,
        &request.input,
        tx,
        CancellationToken::new(),
        None,
        Some(Reuse {
            defaults: Default::default(),
            access: &owner,
            session: &mut session,
            continuation: Some(&mut continuation),
        }),
    )
    .await
    .unwrap();
    assert!(!summary.cleanup_confirmed);
    assert_eq!(summary.native_status.as_deref(), Some("waiting_for_tool"));
    assert_eq!(summary.usage.unwrap().cached_input_tokens, Some(50));
    let before = session.as_ref().unwrap().native_checkpoint;
    assert_eq!(before.is_some(), compact);
    let mut first = None;
    while let Some(event) = rx.recv().await {
        if event["type"] == "response.completed" {
            first = Some(event["response"].clone());
        }
    }
    let first = first.unwrap();
    let mut history = request.input.clone();
    history.extend(first["output"].as_array().unwrap().clone());
    // The official client serializes absent reasoning content as null on replay.
    history
        .iter_mut()
        .find(|item| item["type"] == "reasoning")
        .unwrap()["content"] = Value::Null;
    history.push(
        json!({"type":"function_call_output","call_id":"call","output":"actual tool result"}),
    );
    let mut next_body = json!({"model":"m","input":history,"tools":tools});
    if update.is_some() {
        next_body["reasoning"] = json!({"effort":"high","summary":"detailed"});
        next_body["service_tier"] = json!("priority");
        if history_update {
            next_body["reasoning"]["effort"] = json!("low");
            next_body["reasoning"]["context"] = json!("all_turns");
            next_body["input"]
                .as_array_mut()
                .unwrap()
                .push(json!({"type":"configuration_update","reasoning":{"effort":"high"}}));
        }
    }
    let next = Request::parse(next_body).unwrap();
    if compact {
        let mut edited = next.input.clone();
        edited[0]["content"][0]["text"] = json!("edited before compaction");
        assert!(
            session
                .as_ref()
                .unwrap()
                .continuation(&owner, &next, &edited)
                .unwrap()
                .is_none()
        );
    }
    continuation.incoming = continuation.waiting.take();
    let (tx, mut rx) = mpsc::channel(128);
    let resume_started = crate::now_ms();
    let result = run_profiled(
        &rpc,
        &provider(),
        directory.path(),
        &next,
        &next.input,
        tx,
        CancellationToken::new(),
        None,
        Some(Reuse {
            defaults: Default::default(),
            access: &owner,
            session: &mut session,
            continuation: Some(&mut continuation),
        }),
    )
    .await;
    if update.is_some_and(|status| status != "applied") {
        let error = result.unwrap_err();
        assert_eq!(
            error.code,
            if update == Some("rejected") {
                "RPC_REMOTE"
            } else {
                "NATIVE_TURN_UNAVAILABLE"
            }
        );
        assert!(session.is_none());
        assert!(continuation.incoming.is_none() && continuation.waiting.is_none());
        done.send(()).unwrap();
        assert_eq!(server.await.unwrap(), (1, 0, usize::from(compact)));
        rpc.close();
        return;
    }
    let summary = result.unwrap();
    assert!(summary.model_started_at.unwrap() >= resume_started);
    assert!(summary.model_first_response_ms().is_some());
    assert!(summary.cleanup_confirmed);
    let usage = summary.usage.unwrap();
    assert_eq!(
        (usage.input_tokens, usage.cached_input_tokens),
        (120, Some(100))
    );
    let mut second = None;
    while let Some(event) = rx.recv().await {
        if event["type"] == "response.completed" {
            second = Some(event["response"].clone());
        }
    }
    assert_ne!(first["id"], second.unwrap()["id"]);
    let session = session.unwrap();
    assert!(session.calls.is_empty());
    assert_eq!(session.native_checkpoint != before, compact);
    done.send(()).unwrap();
    assert_eq!(server.await.unwrap(), (1, 1, usize::from(compact)));
    rpc.close();
}

fn compaction_events(out: &mut Vec<Value>, id: &str) {
    for method in ["item/started", "item/completed"] {
        out.push(
            json!({"method":method,"params":{"threadId":"thread","turnId":"turn",
            "item":{"type":"contextCompaction","id":id}}}),
        );
    }
}

fn mixed_tool_batch() -> (ClientAccess, Request, Session, Value, Value) {
    let owner = access();
    let request = Request::parse(json!({"model":"m","input":"hello"})).unwrap();
    let mut session = Session::new(
        "t".into(),
        "unused".into(),
        &owner,
        &request,
        &request.input,
        &[],
    )
    .unwrap();
    session.calls = vec![
        Call {
            id: "a".into(),
            rpc_id: "1".into(),
            name: "f".into(),
            namespace: None,
            custom: false,
            arguments: [0; 32],
        },
        Call {
            id: "b".into(),
            rpc_id: "2".into(),
            name: "g".into(),
            namespace: Some("ns".into()),
            custom: true,
            arguments: [0; 32],
        },
    ];
    let a = json!({"type":"function_call_output","call_id":"a","output":"Error: user tool failed"});
    let b = json!({"type":"custom_tool_call_output","call_id":"b","output":[{"type":"input_text","text":"ok"},{"type":"input_image","image_url":"data:image/png;base64,AA=="}]});
    (owner, request, session, a, b)
}

#[test]
fn queued_text_must_follow_complete_results_to_resume() {
    let (owner, request, session, a, b) = mixed_tool_batch();
    let state = json!({"type":"message","role":"developer","content":[{"type":"input_text","text":"<command_sessions>running 1000</command_sessions>"}]});
    let note = json!({"type":"message","role":"user","status":"completed","id":"msg_followup",
        "content":[{"type":"input_text","text":"next"}],
        "internal_chat_message_metadata_passthrough":{"turn_id":"turn","create_time":1234.5,
            "content_item_kinds":["text"],"content_item_metadata":[{}]}});
    for invalid in [
        vec![note.clone(), a.clone(), b.clone()],
        vec![a.clone(), note.clone(), b.clone()],
        vec![b.clone(), note.clone()],
        vec![state.clone(), a.clone(), b.clone()],
        vec![a.clone(), state.clone(), b.clone()],
        vec![a.clone(), state.clone()],
        vec![a.clone(), a.clone(), state.clone()],
        vec![a.clone(), b.clone(), state.clone(), a.clone()],
    ] {
        assert!(replies(&request, &session, &invalid, 0).is_none());
    }
    for (key, value) in [
        ("role", json!("assistant")),
        ("status", json!("in_progress")),
        ("content", json!([{"type":"output_text","text":"bad"}])),
        (
            "content",
            json!([{"type":"input_image","image_url":"data:image/png;base64,AA=="}]),
        ),
        (
            "internal_chat_message_metadata_passthrough",
            json!({"executed_tool_calls":[]}),
        ),
        ("encrypted_content", json!("opaque")),
    ] {
        let mut bad = note.clone();
        bad[key] = value;
        assert!(replies(&request, &session, &[a.clone(), b.clone(), bad], 0).is_none());
    }
    let mut history = request.input.clone();
    let offset = history.len();
    history.extend([b, a, state.clone(), note.clone()]);
    let batch = replies(&request, &session, &history, offset);
    if !crate::native_cache::enabled() {
        assert!(batch.is_none());
        return;
    }
    let batch = batch.unwrap();
    assert_eq!(batch.answers.len(), 2);
    assert_eq!(
        batch.trailing,
        [Cow::Borrowed(&state), Cow::Borrowed(&note)]
    );
    let reserved = |items: &[Value]| {
        crate::responses::ReservationPlan::new(&owner, &request, items).bytes(None, Some(&session))
    };
    assert_eq!(
        reserved(&history).unwrap() - reserved(&history[..offset + 2]).unwrap(),
        crate::media::json_size(&state).unwrap() + crate::media::json_size(&note).unwrap()
    );
    history[0]["content"][0]["text"] = json!("changed");
    assert!(reserved(&history).is_err());
}

#[test]
fn command_state_preserves_desktop_provenance_and_rejects_execution_state() {
    let (owner, request, session, a, mut b) = mixed_tool_batch();
    b["output"] = json!("second result");
    let mut state = json!({"type":"message","id":"msg_state","role":"developer",
    "content":[{"type":"input_text","text":"<command_sessions>running 42</command_sessions>"}],
    "internal_chat_message_metadata_passthrough":{
        "turn_id":"turn", "create_time":1234.5,
        "content_item_kinds":["exec.command_sessions"],
        "content_item_metadata":[{"provenance":{"type":"harness","hook":false}}]
    }});
    let mut history = request.input.clone();
    let offset = history.len();
    history.extend([a, b, state.clone()]);
    let batch = replies(&request, &session, &history, offset);
    if !crate::native_cache::enabled() {
        assert!(batch.is_none());
        return;
    }
    assert_eq!(batch.unwrap().trailing, [Cow::Borrowed(&state)]);
    assert_eq!(
        session.continuation(&owner, &request, &history).unwrap(),
        Some(offset)
    );
    let continued =
        Session::new("t".into(), "unused".into(), &owner, &request, &history, &[]).unwrap();
    history.push(request.input[0].clone());
    assert_eq!(
        continued.continuation(&owner, &request, &history).unwrap(),
        Some(offset + 3)
    );
    history[offset + 2]["content"][0]["text"] = json!("changed");
    assert_eq!(
        continued.continuation(&owner, &request, &history).unwrap(),
        None
    );
    for bad in [
        json!({"executed_tool_calls":[]}),
        json!({"turn_id":42}),
        json!({"cell_id":"cell"}),
        json!("metadata"),
    ] {
        state["internal_chat_message_metadata_passthrough"] = bad;
        assert!(!queued_message(&state));
    }
}

#[test]
fn pending_mail_is_queued_once_after_every_callback_result() {
    let (owner, request, session, a, b) = mixed_tool_batch();
    let mail = json!({"type":"agent_message","id":"agent_1","author":"/root/worker","recipient":"/root",
        "content":[{"type":"encrypted_content","encrypted_content":"opaque"}]});
    let mut history = request.input.clone();
    let offset = history.len();
    history.extend([a, b, mail.clone()]);
    let matches = |items: &[Value]| session.continuation(&owner, &request, items).unwrap();
    assert_eq!(
        matches(&history),
        crate::native_cache::enabled().then_some(offset)
    );
    if crate::native_cache::enabled() {
        let batch = replies(&request, &session, &history, offset).unwrap();
        assert_eq!(batch.answers.len(), 2);
        assert_eq!(batch.trailing, [Cow::Borrowed(&mail)]);
    }
    history.swap(offset + 1, offset + 2);
    assert_eq!(matches(&history), None);
    history.swap(offset + 1, offset + 2);
    history.push(mail);
    assert_eq!(matches(&history), None);
}

#[test]
fn reply_batches_validate_all_calls_and_preserve_error_text() {
    let (_, request, session, a, b) = mixed_tool_batch();
    let mut named = a.clone();
    named["namespace"] = json!("functions");
    assert!(replies(&request, &session, &[b.clone(), named.clone()], 0).is_some());
    named["namespace"] = json!("unrelated");
    assert!(replies(&request, &session, &[b.clone(), named], 0).is_none());
    let mut wrong = b.clone();
    wrong["namespace"] = json!("functions");
    assert!(replies(&request, &session, &[wrong, a.clone()], 0).is_none());
    let changed = json!({"type":"additional_tools","role":"developer","tools":[{"type":"function","name":"new"}]});
    assert!(replies(&request, &session, &[b.clone(), changed, a.clone()], 0).is_none());
    let values = replies(&request, &session, &[b.clone(), a.clone()], 0)
        .unwrap()
        .answers;
    assert_eq!(
        values[0].1["contentItems"][0]["text"],
        "Error: user tool failed"
    );
    assert_eq!(values[1].1["contentItems"][1]["type"], "inputImage");
    for invalid in [
        vec![a.clone()],
        vec![a.clone(), a.clone()],
        vec![
            a.clone(),
            b.clone(),
            json!({"type":"message","role":"user"}),
        ],
    ] {
        assert!(replies(&request, &session, &invalid, 0).is_none());
    }
    let control = json!({"type":"configuration_update","reasoning":{"effort":"high"}});
    for mixed in [
        vec![control.clone(), a.clone(), b.clone()],
        vec![a.clone(), control.clone(), b.clone()],
        vec![a.clone(), b.clone(), control.clone()],
    ] {
        assert_eq!(
            replies(&request, &session, &mixed, 0).is_some(),
            crate::native_cache::enabled()
        );
    }
    for bad in [
        json!({"type":"configuration_update","reasoning":{"effort":"bad value"}}),
        json!({"type":"configuration_update","reasoning":{"effort":"high"},"call_id":"a"}),
    ] {
        assert!(replies(&request, &session, &[a.clone(), b.clone(), bad], 0).is_none());
    }
    assert!(replies(&request, &session, &[a.clone(), a.clone(), control], 0).is_none());
    let mut detailed = b;
    for detail in ["auto", "high", "low", "original"] {
        detailed["output"][1]["detail"] = json!(detail);
        assert!(replies(&request, &session, &[a.clone(), detailed.clone()], 0).is_some());
    }
    detailed["output"][1]["detail"] = json!("invalid");
    assert!(replies(&request, &session, &[a, detailed], 0).is_none());
}
