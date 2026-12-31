use super::super::{Events, Request};
use super::*;
use tokio::time::advance;

const FUNCTION: &str = "response.function_call_arguments.delta";
const CUSTOM: &str = "response.custom_tool_call_input.delta";

#[tokio::test(start_paused = true)]
async fn both_formats_warn_once_without_changing_delivery_timing_or_usage() {
    let request = Request::parse(json!({"model":"m","input":"hi"})).unwrap();
    for kind in [FUNCTION, CUSTOM] {
        let mut events = Events::new(&request);
        events.submitted();
        let mut summary = None;
        let delta = json!({"type":kind,"item_id":"tool","output_index":0,"delta":"x"});
        for n in 1..=1500 {
            advance(Duration::from_secs(1)).await;
            let mut event = delta.clone();
            assert!(events.observe(&mut event, &mut summary).unwrap());
            assert_eq!(event, delta);
            assert!(summary.is_none());
            assert_eq!(
                events.progress.deadline - Instant::now(),
                Duration::from_secs(600)
            );
            assert_eq!(events.repetition.warnings, usize::from(n >= 1024));
        }
        let mut end = json!({"type":"response.completed","response":{
            "id":"r","status":"completed","output":[],
            "usage":{"input_tokens":100,"output_tokens":200,"total_tokens":300}
        }});
        assert!(events.observe(&mut end, &mut summary).unwrap());
        assert_eq!(summary.unwrap().usage.unwrap().output_tokens, 200);
        assert!(events.repetition.calls.is_empty());
        events.submitted();
        assert_eq!(events.repetition.warnings, 0);
    }
}

#[tokio::test(start_paused = true)]
async fn thresholds_and_diagnostic_fields_are_independent_of_private_data() {
    let mut monitor = Monitor::default();
    let private = json!({"item_id":"PRIVATE_ITEM","call_id":"PRIVATE_CALL","name":"PRIVATE_TOOL","delta":"PRIVATE_SECRET__"});
    for _ in 0..64 {
        assert!(monitor.observe(CUSTOM, &private).is_none());
    }
    advance(MIN_DURATION).await;
    let id = Uuid::new_v4();
    let record = monitor.observe(CUSTOM, &private).unwrap().record(id);
    assert_eq!(
        record,
        json!({"event":"official_tool_input_repetition","requestId":id,
        "kind":"custom_tool_call","durationMs":60000,"deltaCount":65,"inputBytes":1040,
        "sampleBytes":1040,"repeatedPercent":98})
    );
    assert!(!record.to_string().contains("PRIVATE"));
    let mut few = Monitor::default();
    let large = json!({"output_index":1,"delta":"x".repeat(8192)});
    assert!(few.observe(FUNCTION, &large).is_none());
    advance(MIN_DURATION).await;
    for _ in 2..64 {
        assert!(few.observe(FUNCTION, &large).is_none());
    }
    assert!(few.observe(FUNCTION, &large).is_some());
}

#[tokio::test(start_paused = true)]
async fn ordinary_code_whitespace_unrelated_events_and_missing_identity_stay_quiet() {
    let mut monitor = Monitor::default();
    for n in 0..500 {
        advance(Duration::from_secs(1)).await;
        let code = format!("const value{n:04} = make_value({n:04});");
        assert!(
            monitor
                .observe(CUSTOM, &json!({"output_index":0,"delta":code}))
                .is_none()
        );
        assert!(
            monitor
                .observe(
                    FUNCTION,
                    &json!({"item_id":"spaces","delta":" ".repeat(32)})
                )
                .is_none()
        );
        for delta in [json!(null), json!(""), json!({})] {
            assert!(
                monitor
                    .observe(CUSTOM, &json!({"item_id":"empty","delta":delta}))
                    .is_none()
            );
        }
        assert!(
            monitor
                .observe(FUNCTION, &json!({"delta":"no identity"}))
                .is_none()
        );
        assert!(
            monitor
                .observe(
                    "response.output_text.delta",
                    &json!({"item_id":"text","delta":"repeat"})
                )
                .is_none()
        );
    }
    assert_eq!(monitor.calls.len(), 2);
    assert!(monitor.calls.iter().all(|c| c.blocks.len() == WINDOW));
    assert_eq!(monitor.warnings, 0);
}

#[tokio::test(start_paused = true)]
async fn interleaved_ids_done_and_new_submissions_do_not_mix() {
    let req = Request::parse(json!({"model":"m","input":"hi"})).unwrap();
    let mut events = Events::new(&req);
    let mut summary = None;
    // Exercise item-only, call-only and output-index-only event streams.
    let a = json!({"type":FUNCTION,"item_id":"one","delta":"a".repeat(16)});
    let b = json!({"type":CUSTOM,"call_id":"two","delta":"b".repeat(16)});
    let c = json!({"type":CUSTOM,"output_index":2,"delta":"c".repeat(16)});
    for _ in 0..63 {
        advance(Duration::from_secs(1)).await;
        for value in [&a, &b, &c] {
            assert!(events.observe(&mut value.clone(), &mut summary).unwrap());
        }
    }
    assert_eq!(events.repetition.warnings, 0);
    assert_eq!(events.repetition.calls.len(), 3);
    for mut done in [
        json!({"type":"response.output_item.done","item":{"type":"function_call","id":"one"}}),
        json!({"type":"response.custom_tool_call_input.done","call_id":"two"}),
    ] {
        assert!(events.observe(&mut done, &mut summary).unwrap());
    }
    assert_eq!(events.repetition.calls.len(), 1);
    for value in [&a, &b, &c] {
        assert!(events.observe(&mut value.clone(), &mut summary).unwrap());
    }
    assert_eq!(events.repetition.warnings, 1);
    assert_eq!(events.repetition.calls[0].index, Some(2));
    assert!(events.repetition.calls[0].warned);
    events.submitted();
    assert!(events.repetition.calls.is_empty());
}

#[test]
fn bounded_windows_match_across_fragmentation_and_large_utf8_chunks() {
    let mut monitor = Monitor::default();
    let source = "工具🧪fragment".repeat(800);
    for delta in ["start", source.as_str(), "end of the input"] {
        monitor.observe(CUSTOM, &json!({"output_index":0,"delta":delta}));
        for c in delta.chars() {
            monitor.observe(CUSTOM, &json!({"output_index":1,"delta":c}));
        }
    }
    assert_eq!(monitor.calls[0].blocks, monitor.calls[1].blocks);
    assert_eq!(monitor.calls[0].bytes, monitor.calls[1].bytes);
    for i in 0..100 {
        monitor.observe(CUSTOM, &json!({"output_index":i,"delta":"x"}));
    }
    assert_eq!(monitor.calls.len(), MAX_CALLS);
    monitor.observe(
        "response.function_call_arguments.done",
        &json!({"output_index":0}),
    );
    assert_eq!(monitor.calls.len(), MAX_CALLS);
    monitor.observe(
        "response.custom_tool_call_input.done",
        &json!({"output_index":0}),
    );
    assert_eq!(monitor.calls.len(), MAX_CALLS - 1);
}

#[tokio::test(start_paused = true)]
async fn repetition_after_a_normal_prefix_has_a_bounded_warning_count() {
    let mut monitor = Monitor::default();
    for n in 0..100 {
        advance(Duration::from_secs(1)).await;
        for index in 0..MAX_CALLS {
            let event = json!({"output_index":index,"delta":format!("{:016}",n)});
            assert!(monitor.observe(FUNCTION, &event).is_none());
        }
    }
    advance(CHECK_INTERVAL).await;
    for index in 0..MAX_CALLS {
        let delta = json!({"output_index":index,"delta":"loop".repeat(1024)});
        assert_eq!(
            monitor.observe(FUNCTION, &delta).is_some(),
            index < MAX_WARNINGS
        );
    }
    assert_eq!(monitor.warnings, MAX_WARNINGS);
}
