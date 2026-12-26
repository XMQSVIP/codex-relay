//! Adapt app-server's image_gen.imagegen lifecycle to a hosted Responses tool.
use super::protocol;
use crate::error::{Error, Result};
use serde_json::{Value, json};

pub(super) fn apply_result(native: &Value, item: &mut Value) -> Result<usize> {
    if native["status"] != "completed" {
        return Err(Error::new(
            "UPSTREAM_TOOL_FAILED",
            "原生生图工具未完成，未重发请求。",
        ));
    }
    let result = native["result"].as_str().ok_or_else(protocol)?;
    crate::media::generated_image(result)?;
    item["result"] = json!(result);
    let mut bytes = result.len();
    if !native["revisedPrompt"].is_null() {
        let prompt = native["revisedPrompt"].as_str().ok_or_else(protocol)?;
        item["revised_prompt"] = json!(prompt);
        bytes += prompt.len();
    }
    // savedPath is neither read nor exposed; the inline result is authoritative.
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::super::Output;
    use crate::responses::Request;
    use serde_json::{Value, json};

    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAABAAAAAQCAIAAACQkWg2AAAAFUlEQVR4nGNgYPhPIhrVMKph2GoAAJLb/wFh5Z4RAAAAAElFTkSuQmCC";
    fn request() -> Request {
        Request::parse(json!({"model":"m","input":"draw","tools":[{"type":"image_generation"}]}))
            .unwrap()
    }
    fn call() -> Value {
        json!({"method":"rawResponseItem/completed","params":{"item":{"type":"function_call","id":"fc_image","call_id":"image","namespace":"image_gen","name":"imagegen","arguments":"{\"prompt\":\"draw\"}"}}})
    }
    fn completed() -> Value {
        json!({"method":"item/completed","params":{"item":{"type":"imageGeneration","id":"image","status":"completed","result":PNG,"revisedPrompt":"draw","savedPath":"/outside/workspace/generated.png"}}})
    }
    fn result() -> Value {
        json!({"method":"rawResponseItem/completed","params":{"item":{"type":"function_call_output","id":"fco_image","call_id":"image","output":[{"type":"input_image","image_url":format!("data:image/png;base64,{PNG}")},{"type":"input_text","text":"Saved to /outside/workspace/generated.png"}]}}})
    }

    #[test]
    fn native_image_waits_for_both_events_and_emits_only_validated_inline_data() {
        for reversed in [false, true] {
            let r = request();
            let mut output = Output::new(&r);
            let added = output.consume(&call(), &r).unwrap();
            assert_eq!(added[0]["item"]["type"], "image_generation_call");
            assert!(output.has_pending_native_tools());
            assert!(!output.has_calls());
            let events = if reversed {
                [result(), completed()]
            } else {
                [completed(), result()]
            };
            assert!(output.consume(&events[0], &r).unwrap().is_empty());
            assert_eq!(output.completed().unwrap_err().code, "UPSTREAM_TOOL_FAILED");
            assert_eq!(output.consume(&events[1], &r).unwrap().len(), 1);
            let done = output.completed().unwrap();
            assert_eq!(done["type"], "response.completed");
            let item = &done["response"]["output"][0];
            assert_eq!(item["result"], PNG);
            assert_eq!(item["revised_prompt"], "draw");
            assert!(item["id"].as_str().unwrap().starts_with("ig_"));
            assert!(!done.to_string().contains("/outside/"));
            assert!(!output.has_pending_native_tools());
            Request::parse(
                json!({"model":"m","input":[item,{"role":"user","content":"continue"}]}),
            )
            .unwrap();
        }
    }

    #[test]
    fn interleaved_search_and_image_events_only_finish_their_own_calls() {
        let r = Request::parse(json!({"model":"m","input":"test","tools":[
            {"type":"web_search"}, {"type":"image_generation"}
        ]}))
        .unwrap();
        let mut output = Output::new(&r);
        let search = json!({"method":"rawResponseItem/completed","params":{"item":{
            "type":"function_call","id":"fc_web","call_id":"web","namespace":"web","name":"run","arguments":"{}"
        }}});
        output.consume(&call(), &r).unwrap();
        output.consume(&search, &r).unwrap();
        assert!(output.consume(&result(), &r).unwrap().is_empty());
        let mut done = json!({"method":"item/completed","params":{"item":{
            "type":"webSearch","id":"image","action":{"type":"search"}
        }}});
        // A UI event with a matching ID but the wrong tool must not finish the image.
        assert!(output.consume(&done, &r).unwrap().is_empty());
        done["params"]["item"]["id"] = json!("web");
        assert!(output.consume(&done, &r).unwrap().is_empty());
        let web_result = json!({"method":"rawResponseItem/completed","params":{"item":{
            "type":"function_call_output","id":"fco_web","call_id":"web","output":"private result"
        }}});
        let web = output.consume(&web_result, &r).unwrap();
        assert_eq!(web[0]["output_index"], 1);
        assert!(output.has_pending_native_tools());
        let image = output.consume(&completed(), &r).unwrap();
        assert_eq!(image[0]["output_index"], 0);
        let response = output.completed().unwrap();
        let items = &response["response"]["output"];
        assert_eq!(items[0]["result"], PNG);
        assert!(items[0].get("action").is_none());
        assert_eq!(items[1]["action"]["type"], "search");
        assert!(!response.to_string().contains("private result"));
    }

    #[test]
    fn image_failures_missing_output_and_invalid_images_are_not_successful() {
        let r = request();
        for (field, value) in [
            ("status", json!("failed")),
            ("result", json!("not an image")),
        ] {
            let mut output = Output::new(&r);
            output.consume(&call(), &r).unwrap();
            let mut event = completed();
            event["params"]["item"][field] = value;
            assert!(output.consume(&event, &r).is_err());
            assert!(output.completed().is_err());
        }
        let mut output = Output::new(&r);
        output.consume(&call(), &r).unwrap();
        output.consume(&completed(), &r).unwrap();
        assert_eq!(output.completed().unwrap_err().code, "UPSTREAM_TOOL_FAILED");
        output.interrupted();
        assert_eq!(output.completed().unwrap()["type"], "response.incomplete");
        assert!(output.items().is_empty());
    }

    #[test]
    fn image_scope_and_duplicate_events_stay_strict() {
        for body in [
            json!({"model":"m","input":"draw"}),
            json!({"model":"m","input":"draw","tools":[{"type":"image_generation"}],"tool_choice":"none"}),
        ] {
            let r = Request::parse(body).unwrap();
            assert_eq!(
                Output::new(&r).consume(&call(), &r).unwrap_err().code,
                "NATIVE_TOOL_SCOPE"
            );
        }
        let r = request();
        for duplicate in [call(), completed(), result()] {
            let mut output = Output::new(&r);
            for event in [call(), completed(), result()] {
                output.consume(&event, &r).unwrap();
            }
            assert!(output.consume(&duplicate, &r).is_err());
        }
        let r = Request::parse(json!({"model":"m","input":"x","tools":[{"type":"image_generation"},
            {"type":"namespace","name":"image_gen","description":"client","tools":[{"type":"function","name":"imagegen"}]}]})).unwrap();
        let mut event = call();
        event["params"]["item"]["namespace"] = r.dynamic_tools()[0]["name"].clone();
        let mut output = Output::new(&r);
        output.consume(&event, &r).unwrap();
        assert!(output.has_calls());
        assert!(!output.has_pending_native_tools());
    }
}
