//! Filter only protocol envelopes. Schemas, tool arguments, shell env maps and
//! opaque content are application data, even when their keys look like metadata.
use serde::{Serialize, Serializer, ser::SerializeMap};
use serde_json::Value;

enum Field {
    Skip,
    Nested,
    Keep,
}

fn field(key: &str, local_exec: bool) -> Field {
    match key {
        "agent"
        | "caller"
        | "internal_chat_message_metadata_passthrough"
        | "annotations"
        | "logprobs" => Field::Skip,
        // LocalShellExecAction.user selects the user for the command.
        "user" if local_exec => Field::Keep,
        "tools"
        | "tool_choice"
        | "environment"
        | "action"
        | "actions"
        | "operation"
        | "path"
        | "pending_safety_checks"
        | "acknowledged_safety_checks"
        | "outcome"
        | "sources"
        | "content"
        | "output"
        | "summary"
        | "reasoning"
        | "text"
        | "format"
        | "filters"
        | "user_location"
        | "access_programs"
        | "frames"
        | "audio" => Field::Nested,
        _ if super::caller_field(key) => Field::Skip,
        _ => Field::Keep,
    }
}

// Options are already an owned outgoing copy. Run after matching the original
// options for connection reuse and before inserting server-side correlation data.
pub(in crate::profiles) fn filter_options(value: &mut Value) {
    match value {
        Value::Array(values) => values.iter_mut().for_each(filter_options),
        Value::Object(object) => {
            let exec = object.get("type").is_some_and(|v| v == "exec");
            object.retain(|key, child| match field(key, exec) {
                Field::Skip => false,
                Field::Nested => {
                    filter_options(child);
                    true
                }
                Field::Keep => true,
            });
        }
        _ => {}
    }
}

// Stream borrowed history, including screenshots, without modifying the
// transcript used for authorization or copying an entire media payload.
pub(in crate::profiles) struct Envelope<'a> {
    value: &'a Value,
    skip_item_id: bool,
}
impl<'a> Envelope<'a> {
    pub(in crate::profiles) fn nested(value: &'a Value) -> Self {
        Self {
            value,
            skip_item_id: false,
        }
    }

    pub(in crate::profiles) fn item(value: &'a Value) -> Self {
        // Older local shell results may still use id as their only call link.
        let legacy = matches!(
            value["type"].as_str(),
            Some("local_shell_call" | "local_shell_call_output")
        ) && value["call_id"].is_null();
        Self {
            value,
            skip_item_id: !legacy,
        }
    }
}

impl Serialize for Envelope<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.value {
            Value::Array(items) => serializer.collect_seq(items.iter().map(Envelope::nested)),
            Value::Object(object) => {
                let mut map = serializer.serialize_map(None)?;
                let exec = self.value["type"] == "exec";
                for (key, child) in object {
                    if self.skip_item_id && key == "id" {
                        continue;
                    }
                    match field(key, exec) {
                        Field::Skip => continue,
                        Field::Nested => map.serialize_entry(key, &Envelope::nested(child))?,
                        Field::Keep => map.serialize_entry(key, child)?,
                    }
                }
                map.end()
            }
            value => value.serialize(serializer),
        }
    }
}
