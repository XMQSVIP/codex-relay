//! Only the verified native copy can retain native item IDs and provenance.
use super::Payload;
use crate::profiles::responses_wire::{Body, WireItem};
use serde::{Serialize, Serializer};
use serde_json::Value;
use std::borrow::Cow;

pub(super) struct Native<'a>(pub(super) &'a Payload<'a>);
impl Serialize for Native<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        Body::http(&self.0.options, Items(&self.0.input)).serialize(serializer)
    }
}

struct Items<'a>(&'a [Cow<'a, Value>]);
impl Serialize for Items<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.iter().map(|v| WireItem(v)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codex_api::{
        Reasoning, ReasoningContext, ResponsesApiRequest, create_text_param_for_request,
    };
    use codex_protocol::models::ResponseItem;
    use serde::Deserialize;
    use serde_json::json;
    use std::borrow::Cow;

    #[test]
    fn matches_the_sdk_http_request_including_routing_and_reasoning_order() {
        use codex_protocol::{
            config_types::{ReasoningSummary, Verbosity},
            openai_models::ReasoningEffort,
        };
        let items = [
            json!({"type":"message","role":"user","id":"msg_1","content":[{"type":"input_text","text":"hello"}]}),
            json!({"type":"reasoning","id":"rs_1","summary":[],"content":null,"encrypted_content":"sealed"}),
            json!({"type":"message","role":"assistant","id":"msg_2","phase":"commentary","status":"completed",
                "content":[{"type":"output_text","text":"你好","annotations":[],"logprobs":[]}]}),
            json!({"type":"function_call","name":"exec","arguments":"{}","id":"fc_1","call_id":"c"}),
            json!({"type":"function_call_output","call_id":"c","output":"ok","id":"fco_1"}),
            json!({"type":"compaction_trigger"}),
        ];
        let official = ResponsesApiRequest {
            model: "m".into(),
            stream: true,
            service_tier: Some("priority".into()),
            input: items
                .iter()
                .map(|v| ResponseItem::deserialize(v).unwrap())
                .collect(),
            tools: None,
            tool_choice: "auto".into(),
            parallel_tool_calls: false,
            reasoning: Some(Reasoning {
                effort: Some(ReasoningEffort::High),
                summary: Some(ReasoningSummary::Auto),
                context: Some(ReasoningContext::AllTurns),
            }),
            store: false,
            stream_options: None,
            include: vec!["reasoning.encrypted_content".into()],
            prompt_cache_key: Some("native-session".into()),
            prompt_cache_options: None,
            text: create_text_param_for_request(Some(Verbosity::Low), &None, false),
            client_metadata: None,
            access_programs: None,
            request_country: Default::default(),
        };
        let mut options = serde_json::to_value(&official).unwrap();
        let input = options.as_object_mut().unwrap().remove("input").unwrap();
        let body = Payload {
            options,
            input: input
                .as_array()
                .unwrap()
                .iter()
                .map(Cow::Borrowed)
                .collect(),
        };
        assert_eq!(
            serde_json::to_string(&Native(&body)).unwrap(),
            serde_json::to_string(&official).unwrap()
        );
        // Never take the frame type, delta or cursor from request options.
        let mut options = body.options.clone();
        options["input"] = json!(["unverified"]);
        options["type"] = json!("caller");
        options["previous_response_id"] = json!("caller");
        assert_eq!(
            serde_json::to_vec(&Body::http(&options, Items(&body.input))).unwrap(),
            serde_json::to_vec(&official).unwrap()
        );
        for previous in [None, Some("verified")] {
            let mut ws = codex_api::ResponseCreateWsRequest::from(&official);
            ws.previous_response_id = previous.map(str::to_owned);
            assert_eq!(
                serde_json::to_vec(&Body::websocket(&options, Items(&body.input), previous))
                    .unwrap(),
                serde_json::to_vec(&codex_api::ResponsesWsRequest::ResponseCreate(ws)).unwrap(),
            );
        }
    }

    #[test]
    fn extensions_do_not_disappear_or_receive_defaults_from_the_sdk() {
        let options = json!({"model":"test","stream":true,"store":false,"max_output_tokens":42,
            "tool_choice":{"type":"function","name":"exec"},
            "text":{"format":{"type":"text"}},"reasoning":{"effort":"042","future_field":"opaque"},
            "client_metadata":{"turn_id":"local-turn"},"access_programs":{"example":"allowed"}});
        let input = [
            json!({"type":"message","role":"assistant","id":"msg_1","phase":null,
                "content":[{"type":"output_text","text":"keep","annotations":null,"opaque":true}]}),
            json!({"type":"reasoning","id":"rs_1","summary":[],"encrypted_content":"secret"}),
            json!({"type":"function_call_output","call_id":"c1","output":"ok",
                "internal_chat_message_metadata_passthrough":{"turn_id":"t","cell_id":"id",
                    "executed_tool_calls":[{"opaque":true}],"tool_calls_complete":true}}),
            json!({"type":"compaction_trigger"}),
        ];
        let body = Payload {
            options,
            input: input.iter().map(Cow::Borrowed).collect(),
        };
        let wire = serde_json::to_vec(&Native(&body)).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&wire).unwrap(),
            serde_json::to_value(&body).unwrap()
        );
        assert!(body.input.iter().all(|v| matches!(v, Cow::Borrowed(_))));
    }

    #[test]
    fn keeps_unknown_values_and_orders_only_protocol_fields() {
        let body = Payload {
            options: json!({"tools":[{"name":"f","type":"function","description":"x","strict":false,
                "parameters":{"type":"object","properties":{"type":{"description":"d","type":"integer"},"items":{"type":"string"}},"additionalProperties":false}}]}),
            input: vec![Cow::Owned(
                json!({"type":"message","role":"assistant","status":"completed","id":"msg_test",
                "content":[{"type":"output_text","text":"abc","annotations":[]}],"opaque":{"unused":null}}),
            )],
        };
        let text = serde_json::to_string(&Native(&body)).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&text).unwrap(),
            serde_json::to_value(&body).unwrap()
        );
        assert!(text.contains(r#"{"type":"message","status":"completed","id":"msg_test","role":"assistant","content":[{"type":"output_text","text":"abc","annotations":[]}]"#));
        assert!(text.contains(r#""properties":{"items":{"type":"string"},"type":{"type":"integer","description":"d"}}"#));
    }
}
