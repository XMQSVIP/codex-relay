use super::super::{CacheHistory, Control};
use super::*;
use crate::responses::{RequestMemory, request::normalize_input};
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

fn events(id: Uuid) -> [(&'static str, Value); 3] {
    let user = json!({"turnId":"t","item":{"type":"userMessage","clientId":id,
        "content":[{"type":"text","text":"added","text_elements":[]}]}});
    let raw = json!({"turnId":"t","item":{"type":"message","role":"user","id":"msg_native",
        "content":[{"type":"input_text","text":"added"}],
        "internal_chat_message_metadata_passthrough":{"turn_id":"t"}}});
    [
        ("rawResponseItem/completed", raw),
        ("item/started", user.clone()),
        ("item/completed", user),
    ]
}

#[test]
fn only_one_correlated_unmodified_text_before_output_qualifies() {
    let id = Uuid::new_v4();
    let items = normalize_input(json!("added")).unwrap();
    let observe = |sequence: &[(&str, Value)]| {
        let mut observed = Steering::default();
        for (method, p) in sequence {
            observed.observe(method, p, "t");
        }
        observed
    };
    let good = events(id);
    let confirmed = observe(&good);
    assert!(confirmed.matches(id, &items));
    assert!(!confirmed.matches(Uuid::new_v4(), &items));
    for input in [
        json!("edited"),
        json!([{"role":"user","id":"msg_client","content":"added"}]),
        json!([{"role":"user","content":"added"},{"role":"user","content":"added"}]),
        json!([{"role":"user","content":[{"type":"input_text","text":"added"},{"type":"input_text","text":"!"}]}]),
    ] {
        assert!(!confirmed.matches(id, &normalize_input(input).unwrap()));
    }
    for i in 0..3 {
        let mut changed = good.clone();
        changed[i].1["item"]["content"][0]["text"] = json!("other");
        assert!(!observe(&changed).matches(id, &items));
        let mut foreign = good.clone();
        foreign[i].1["turnId"] = json!("other");
        assert!(!observe(&foreign).matches(id, &items));
        let mut missing = good.to_vec();
        missing.remove(i);
        assert!(!observe(&missing).matches(id, &items));
    }
    let mut unknown = good.clone();
    unknown[0].1["item"]["encrypted_content"] = json!("opaque");
    assert!(!observe(&unknown).matches(id, &items));
    for method in [
        "item/agentMessage/delta",
        "item/reasoning/summaryTextDelta",
        "rawResponse/completed",
    ] {
        let mut sequence = good.to_vec();
        sequence.insert(0, (method, json!({"turnId":"t"})));
        assert!(!observe(&sequence).matches(id, &items));
    }
    for (method, params) in [
        good[0].clone(),
        ("item/tool/call", json!({})),
        ("thread/compacted", json!({})),
        ("item/started", json!({"item":{"type":"contextCompaction"}})),
    ] {
        let mut state = observe(&good);
        state.observe(method, &params, "t");
        assert!(!state.matches(id, &items));
    }
}

#[tokio::test]
async fn pending_failed_or_mismatched_ack_cannot_preserve_a_steered_thread() {
    for reply in [
        json!({"result":{"turnId":"t"}}),
        json!({"result":{"turnId":"other"}}),
        json!({"error":{"code":-1,"message":"rejected"}}),
    ] {
        let (client, server) = tokio::io::duplex(4096);
        let (reader, writer) = tokio::io::split(client);
        let rpc = crate::rpc::Rpc::from_io(reader, writer);
        let control = Control::default();
        control.activate(&rpc, "thread", "t");
        let mut observed = Steering::default();
        assert!(matches!(
            control.cache_history(&observed),
            CacheHistory::Original
        ));
        let peer = async {
            let (reader, mut writer) = tokio::io::split(server);
            let line = BufReader::new(reader)
                .lines()
                .next_line()
                .await
                .unwrap()
                .unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["method"], "turn/steer");
            assert_eq!(request["params"]["expectedTurnId"], "t");
            let id = request["params"]["clientUserMessageId"].as_str();
            assert_eq!(id.is_some(), crate::native_cache::enabled());
            if let Some(id) = id {
                for (method, p) in events(id.parse().unwrap()) {
                    observed.observe(method, &p, "t");
                }
            }
            assert!(matches!(
                control.cache_history(&observed),
                CacheHistory::Uncertain
            ));
            let mut response = reply.clone();
            response["id"] = request["id"].clone();
            writer
                .write_all(format!("{response}\n").as_bytes())
                .await
                .unwrap();
        };
        let steer = control.steer(json!("added"), RequestMemory::default().begin(128));
        let (result, ()) = tokio::join!(steer, peer);
        assert_eq!(result.is_ok(), reply["error"].is_null());
        control.finish();
        assert!(matches!(
            control.cache_history(&Steering::default()),
            CacheHistory::Uncertain
        ));
        let eligible = crate::native_cache::enabled() && reply["result"]["turnId"] == "t";
        assert_eq!(
            matches!(control.cache_history(&observed), CacheHistory::Appended(_)),
            eligible
        );
        let (added, limits) = control.take_additions();
        assert_eq!(added.len(), usize::from(result.is_ok()));
        assert_eq!(limits.len(), added.len());
        rpc.close();
    }
}
