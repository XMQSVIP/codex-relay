//! Confirm inputs that enter a live turn. Keep borrowed references only until
//! the turn ends. The retained session still stores the client fingerprint.
use super::{
    continuation,
    tool_echoes::{ToolEchoes, same_parts},
};
use serde_json::Value;

pub(super) enum InputEchoes<'a> {
    Tools(ToolEchoes<'a>),
    // A live user turn has a raw history item, then a pair of userMessage events.
    // The raw ID and the userMessage ID belong to different namespaces.
    User(&'a Value),
    Started(&'a Value),
    Completed(&'a Value, String),
    Confirmed,
    Invalid,
}

impl InputEchoes<'_> {
    pub(super) fn verifiable(&self) -> bool {
        match self {
            Self::Tools(tools) => tools.verifiable(),
            Self::Invalid => false,
            _ => true,
        }
    }

    pub(super) fn confirmed(&self) -> bool {
        match self {
            Self::Tools(tools) => tools.confirmed(),
            Self::Confirmed => true,
            _ => false,
        }
    }

    pub(super) fn consume(&mut self, method: &str, p: &Value, turn: &str) -> bool {
        if let Self::Tools(tools) = self {
            return tools.consume(method, p, turn);
        }
        // Once confirmed, let the regular transcript reject any further input.
        if matches!(self, Self::Confirmed | Self::Invalid)
            || !(method.starts_with("item/")
                || matches!(
                    method,
                    "rawResponseItem/completed" | "rawResponse/completed"
                ))
        {
            return false;
        }
        let item = &p["item"];
        let id = item["id"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 256);
        let origin = &item["internal_chat_message_metadata_passthrough"]["turn_id"];
        *self = match (&*self, method, id) {
            (Self::User(expected), "rawResponseItem/completed", Some(_))
                if p["turnId"] == turn
                    && (origin.is_null() || origin == turn)
                    && echoed_message(expected, item) =>
            {
                Self::Started(expected)
            }
            (Self::Started(expected), "item/started", Some(id))
                if p["turnId"] == turn && user_message(expected, item) =>
            {
                Self::Completed(expected, id.to_owned())
            }
            (Self::Completed(expected, start), "item/completed", Some(id))
                if p["turnId"] == turn && id == start && user_message(expected, item) =>
            {
                Self::Confirmed
            }
            _ => Self::Invalid,
        };
        self.verifiable()
    }
}

pub(super) fn echoed_message(expected: &Value, actual: &Value) -> bool {
    continuation::pending_message(expected)
        && continuation::pending_message(actual)
        && expected["role"] == actual["role"]
        && (expected["id"].is_null() || expected["id"] == actual["id"])
        && (actual["id"].is_null()
            || actual["id"]
                .as_str()
                .is_some_and(|id| !id.is_empty() && id.len() <= 256))
        && expected["content"]
            .as_array()
            .is_some_and(|parts| same_parts(parts, &actual["content"]))
}

// turn/start carries the supplied image detail verbatim. Check both UI events
// against that form, even when the raw history applied a native default.
fn user_message(expected: &Value, item: &Value) -> bool {
    let (Some(parts), Some(echo)) = (expected["content"].as_array(), item["content"].as_array())
    else {
        return false;
    };
    item["type"] == "userMessage"
        && item["clientId"].is_null()
        && parts.len() == echo.len()
        && parts.iter().zip(echo).all(|(a, b)| {
            let Some(fields) = b.as_object() else {
                return false;
            };
            match a["type"].as_str() {
                Some("input_text") => {
                    b["type"] == "text"
                        && fields.len() == 3
                        && b["text_elements"].as_array().is_some_and(Vec::is_empty)
                        && a["text"] == b["text"]
                }
                Some("input_image") => {
                    b["type"] == "image"
                        && fields.len() == 2 + usize::from(fields.contains_key("detail"))
                        && a["detail"] == b["detail"]
                        && a["image_url"] == b["url"]
                }
                Some("input_audio") => {
                    b["type"] == "audio" && fields.len() == 2 && a["audio_url"] == b["url"]
                }
                _ => false,
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn mixed_user_input_requires_ordered_raw_and_correlated_client_events() {
        let image = "data:image/png;base64,YQ==";
        let audio = "data:audio/wav;base64,Yg==";
        let expected = json!({"type":"message","role":"user","content":[
            {"type":"input_text","text":"look"}, {"type":"input_image","image_url":image},
            {"type":"input_audio","audio_url":audio}]});
        let ui = json!({"turnId":"t","item":{"type":"userMessage","id":"u","clientId":null,"content":[
            {"type":"text","text":"look","text_elements":[]}, {"type":"image","url":image,"detail":null},
            {"type":"audio","url":audio}]}});
        for case in [
            "ok",
            "wrong_turn",
            "wrong_origin",
            "changed_image",
            "changed_audio",
            "hidden",
            "wrong_id",
            "steer",
            "reordered",
            "missing",
            "duplicate",
            "interleaved",
            "missing_raw",
        ] {
            let mut echoes = InputEchoes::User(&expected);
            let mut raw = json!({"turnId":"t", "item":expected});
            raw["item"]["id"] = json!("msg");
            raw["item"]["content"][1]["detail"] = json!("original");
            let mut start = ui.clone();
            let mut end = ui.clone();
            match case {
                "wrong_turn" => start["turnId"] = json!("other"),
                "wrong_origin" => {
                    raw["item"]["internal_chat_message_metadata_passthrough"] =
                        json!({"turn_id":"other"})
                }
                "changed_image" => {
                    raw["item"]["content"][1]["image_url"] = json!("data:image/png;base64,Yw==")
                }
                "changed_audio" => {
                    end["item"]["content"][2]["url"] = json!("data:audio/wav;base64,Yw==")
                }
                "hidden" => raw["item"]["agent"] = json!({}),
                "wrong_id" => end["item"]["id"] = json!("other"),
                "steer" => start["item"]["clientId"] = json!("another"),
                "reordered" => start["item"]["content"].as_array_mut().unwrap().swap(0, 1),
                _ => {}
            }
            if case != "missing_raw" {
                echoes.consume("rawResponseItem/completed", &raw, "t");
            }
            assert!(!echoes.confirmed());
            echoes.consume("item/started", &start, "t");
            if case == "duplicate" {
                echoes.consume("item/started", &start, "t");
            } else if case == "interleaved" {
                echoes.consume("item/agentMessage/delta", &json!({"turnId":"t"}), "t");
            }
            assert!(!echoes.confirmed());
            if case != "missing" {
                echoes.consume("item/completed", &end, "t");
            }
            assert_eq!(echoes.confirmed(), case == "ok", "{case}");
            assert!(!echoes.consume("rawResponseItem/completed", &raw, "t"));
        }
    }
}
