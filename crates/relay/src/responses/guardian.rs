//! The native turn/start API has outputSchema but no strict flag. Match only
//! Codex's two known reviewer schemas. No prompts, decisions or permissions
//! are supplied here, and the public Responses format remains unchanged.
use super::{Request, tool_arguments};
use crate::error::{Error, Result};
use serde_json::{Value, json};
use std::sync::LazyLock;

const OPTIONAL: [&str; 3] = ["risk_level", "user_authorization", "rationale"];

pub(super) struct Contract {
    original: Value,
    pub(super) native_schema: Value,
    validator: jsonschema::Validator,
}

static VERDICT: LazyLock<Contract> = LazyLock::new(|| {
    Contract::new(json!({
        "type":"object", "additionalProperties":false, "required":["outcome"],
        "properties":{
            "risk_level":{"type":"string","enum":["low","medium","high","critical"]},
            "user_authorization":{"type":"string","enum":["unknown","low","medium","high"]},
            "outcome":{"type":"string","enum":["allow","deny"]},
            "rationale":{"type":"string"}
        }
    }))
});

static SCORE: LazyLock<Contract> = LazyLock::new(|| {
    Contract::new(json!({
        "type":"object", "additionalProperties":false, "required":["p_deny"],
        "properties":{
            "risk_level":{"enum":["low","medium","high","critical"]},
            "user_authorization":{"enum":["unknown","low","medium","high"]},
            "p_deny":{"type":"integer","minimum":0,"maximum":100},
            "rationale":{"type":"string","pattern":r"\S"}
        },
        "dependentRequired":{"risk_level":["user_authorization"],"user_authorization":["risk_level"]}
    }))
});

impl Request {
    pub(super) fn guardian_contract(&self) -> Option<&'static Contract> {
        let format = &self.text["format"];
        if self.compact
            || self.subagent_kind.as_deref() != Some("guardian")
            || format["type"] != "json_schema"
            || format["strict"] != false
        {
            return None;
        }
        let schema = &format["schema"];
        let contract = match schema["required"][0].as_str()? {
            "outcome" => &*VERDICT,
            "p_deny" => &*SCORE,
            _ => return None,
        };
        (schema == &contract.original).then_some(contract)
    }
}

impl Contract {
    fn new(original: Value) -> Self {
        // Only static, trusted schemas are compiled. Enforce dependencies on
        // the delivered object after removing wire-only null placeholders.
        let validator = jsonschema::options()
            .offline()
            .build(&original)
            .expect("valid built-in Guardian schema");
        let mut native_schema = original.clone();
        native_schema
            .as_object_mut()
            .unwrap()
            .remove("dependentRequired");
        for field in OPTIONAL {
            let property = &mut native_schema["properties"][field];
            property["type"] = json!("string");
            *property = json!({"anyOf":[property.take(), {"type":"null"}]});
            native_schema["required"]
                .as_array_mut()
                .unwrap()
                .push(json!(field));
        }
        Self {
            original,
            native_schema,
            validator,
        }
    }

    pub(super) fn checked_text(&self, text: String) -> Result<String> {
        let invalid = || {
            Error::new(
                "UPSTREAM_INVALID_RESPONSE",
                "Guardian 审批结果不符合原始 JSON Schema，未交付审批结果。",
            )
        };
        // Reject duplicate keys, especially conflicting outcomes. Never create
        // or coerce a missing verdict or score, or infer one from the other.
        let mut value = tool_arguments::parse(&text).map_err(|_| invalid())?;
        let fields = value.as_object_mut().ok_or_else(invalid)?;
        let original_len = fields.len();
        fields.retain(|k, v| !v.is_null() || !OPTIONAL.contains(&k.as_str()));
        let changed = fields.len() != original_len;
        if !self.validator.is_valid(&value) || value.get("p_deny").is_some_and(|p| !p.is_u64()) {
            return Err(invalid());
        }
        Ok(if changed { value.to_string() } else { text })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::responses::events::Output;

    fn request(contract: &Contract) -> Request {
        Request::parse(json!({"model":"m", "input":"review", "stream":true,
            "client_metadata":{"x-openai-subagent":"guardian"},
            "text":{"format":{"type":"json_schema","name":"codex_output_schema",
                "strict":false,"schema":contract.original}}
        }))
        .unwrap()
    }

    fn message(text: &str) -> Value {
        json!({"method":"rawResponseItem/completed","params":{"turnId":"t","item":{
            "id":"msg_reply","type":"message","role":"assistant","phase":"final_answer",
            "content":[{"type":"output_text","text":text}]}}})
    }

    #[test]
    fn only_known_non_strict_reviewer_schemas_are_projected() {
        for contract in [&*VERDICT, &*SCORE] {
            let r = request(contract);
            let mut params = json!({});
            r.apply_turn(&mut params);
            let schema = &params["outputSchema"];
            assert_eq!(schema["required"].as_array().unwrap().len(), 4);
            assert!(schema.get("dependentRequired").is_none());
            assert_eq!(schema["additionalProperties"], false);
            let required = contract.original["required"][0].as_str().unwrap();
            assert_eq!(
                schema["properties"][required],
                contract.original["properties"][required]
            );
            let validator = jsonschema::options().offline().build(schema).unwrap();
            let mut minimal = json!({"risk_level":null,"user_authorization":null,"rationale":null});
            assert!(!validator.is_valid(&minimal));
            minimal[required] = if required == "outcome" {
                json!("deny")
            } else {
                json!(0)
            };
            assert!(validator.is_valid(&minimal));
            assert_eq!(r.text["format"]["schema"], contract.original);
            assert!(params.get("strict").is_none());
            for change in ["unmarked", "strict", "changed", "compact"] {
                let mut other = r.clone();
                match change {
                    "unmarked" => other.subagent_kind = None,
                    "strict" => other.text["format"]["strict"] = json!(true),
                    "changed" => {
                        other.text["format"]["schema"]["additionalProperties"] = json!(true)
                    }
                    _ => other.compact = true,
                }
                other.apply_turn(&mut params);
                assert_eq!(params["outputSchema"], other.text["format"]["schema"]);
                assert!(other.guardian_contract().is_none());
            }
        }
    }

    #[test]
    fn guardian_checks_before_streaming_and_never_generates_a_verdict() {
        for (contract, input, expected) in [
            (
                &*VERDICT,
                json!({"outcome":"allow","risk_level":null,"user_authorization":null,"rationale":null}),
                json!({"outcome":"allow"}),
            ),
            (
                &*VERDICT,
                json!({"outcome":"deny","risk_level":"critical","rationale":"blocked"}),
                json!({"outcome":"deny","risk_level":"critical","rationale":"blocked"}),
            ),
            (
                &*SCORE,
                json!({"p_deny":100,"risk_level":"high","user_authorization":"unknown","rationale":null}),
                json!({"p_deny":100,"risk_level":"high","user_authorization":"unknown"}),
            ),
        ] {
            let r = request(contract);
            let mut output = Output::new(&r);
            let partial = json!({"method":"item/agentMessage/delta","params":{"turnId":"t","itemId":"msg_reply","delta":"{"}});
            assert!(output.consume(&partial, &r).unwrap().is_empty());
            let events = output.consume(&message(&input.to_string()), &r).unwrap();
            let deltas: Vec<_> = events
                .iter()
                .filter(|e| e["type"] == "response.output_text.delta")
                .collect();
            assert_eq!(deltas.len(), 1);
            assert_eq!(deltas[0]["delta"], expected.to_string());
            let response = &output.completed().unwrap()["response"];
            assert_eq!(response["text"], r.text);
            assert_eq!(
                response["output"][0]["content"][0]["text"],
                expected.to_string()
            );
        }
        for (contract, text) in [
            (&*VERDICT, "{}"),
            (&*VERDICT, r#"{"outcome":"deny","outcome":"allow"}"#),
            (&*VERDICT, r#"{"outcome":null}"#),
            (&*VERDICT, r#"{"outcome":"maybe"}"#),
            (&*VERDICT, r#"{"outcome":"allow","extra":null}"#),
            (&*SCORE, r#"{"outcome":"allow"}"#),
            (&*SCORE, r#"{"p_deny":101}"#),
            (&*SCORE, r#"{"p_deny":0.5}"#),
            (
                &*SCORE,
                r#"{"p_deny":10,"risk_level":"low","user_authorization":null}"#,
            ),
            (&*SCORE, r#"{"p_deny":1,"rationale":" "}"#),
        ] {
            let r = request(contract);
            let mut output = Output::new(&r);
            assert_eq!(
                output.consume(&message(text), &r).unwrap_err().code,
                "UPSTREAM_INVALID_RESPONSE"
            );
            assert!(output.completed().is_err());
        }
    }
}
