use super::*;

fn line(thread: Uuid, turn: Uuid, event: &str) -> Value {
    json!({"timestamp":"1970-01-01T00:00:01.234567Z", "target":"codex_api::sse::responses", "level":"TRACE",
        "span":{"name":"responses_websocket.stream_request", "transport":"responses_websocket"},
        "spans":[{"name":"codex.turn_input", "conversation.id":thread, "turn.id":turn}],
        "fields":{"message":format!("unhandled responses event: response.function_call_arguments.{event}"),
        "ignored":"PRIVATE_ARGUMENT"}})
}

#[test]
fn response_scope_requires_both_ids_and_excludes_prior_samples_after_resuming_a_callback() {
    let monitor = Monitor::default();
    let (thread, turn, other, request) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    let watch = |ms| monitor.watch(&thread.to_string(), &turn.to_string(), ms, request);
    let active = watch(1200).unwrap();
    assert!(watch(1200).is_none());
    let send = |v: Value| monitor.observe(v.to_string().as_bytes());
    send(line(other, turn, "delta"));
    send(line(thread, other, "delta"));
    let delta = line(thread, turn, "delta");
    let mut bad = delta.clone();
    bad["span"]["transport"] = json!("sse");
    send(bad);
    let mut ambiguous = delta.clone();
    ambiguous["spans"]
        .as_array_mut()
        .unwrap()
        .push(delta["spans"][0].clone());
    send(ambiguous);
    send(line(thread, turn, "delta PRIVATE_ARGUMENT"));
    send(delta.clone());
    let mut done = line(thread, turn, "done");
    done["timestamp"] = json!("1970-01-01T00:00:01.300Z");
    send(done);
    let counts = monitor.0.lock().unwrap()[&(thread, turn)];
    assert_eq!(
        counts.record(request, 1500),
        json!({
            "event":"native_ws_tool_progress","requestId":request,"wsRequestSeen":false,"deltaCount":1,
            "firstDeltaAgoMs":266,"lastDeltaAgoMs":266,"argumentsDoneCount":1,"lastArgumentsDoneAgoMs":200
        })
    );
    drop(active);
    assert!(monitor.0.lock().unwrap().is_empty());
    let _resumed = watch(1500).unwrap();
    send(delta);
    let counts = monitor.0.lock().unwrap()[&(thread, turn)];
    assert_eq!(counts.deltas + counts.done, 0);
    assert!(counts.record(request, 2000)["deltaCount"].is_null());
    let mut request_trace = line(thread, turn, "ignored");
    request_trace["timestamp"] = json!("1970-01-01T00:00:01.501Z");
    request_trace["target"] = json!("codex_otel.trace_safe");
    request_trace["fields"] = json!({"event.name":"codex.websocket_request"});
    send(request_trace);
    let counts = monitor.0.lock().unwrap()[&(thread, turn)];
    assert_eq!(counts.record(request, 2000)["deltaCount"], 0);
}

#[tokio::test]
async fn drains_oversized_and_invalid_lines_before_next_valid_trace() {
    let monitor = Monitor::default();
    let (thread, turn) = (Uuid::new_v4(), Uuid::new_v4());
    let _active = monitor
        .watch(&thread.to_string(), &turn.to_string(), 0, Uuid::new_v4())
        .unwrap();
    let delta = line(thread, turn, "delta").to_string();
    let input = format!(
        "{}{}\nnot-json\n{}\n{}",
        "x".repeat(MAX_LINE as usize * 3),
        delta,
        delta,
        delta
    );
    monitor.clone().drain(input.as_bytes()).await;
    let counts = monitor.0.lock().unwrap()[&(thread, turn)];
    assert_eq!(counts.deltas, 1);
}
