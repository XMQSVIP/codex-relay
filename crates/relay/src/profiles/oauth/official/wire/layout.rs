//! Preserve caller-supplied Lite history only when it can be replayed without
//! broadening a tool selector or reviving a superseded effort override.
use super::{Envelope, Item};
use crate::responses::{Request, standard_effort};
use serde::{Serialize, Serializer, ser::SerializeSeq};
use serde_json::Value;

#[derive(Clone, Copy, Default)]
pub(in crate::profiles) struct Layout<'a> {
    // Prediction and SIWC have their own narrower history contracts.
    encrypted_output: bool,
    // Some([]) means that all declarations are already in the transcript.
    prefix: Option<&'a [Value]>,
    pub(in crate::profiles::oauth::official) updates: bool,
}

fn client_tools(tools: &[Value]) -> bool {
    tools.iter().all(|tool| {
        matches!(
            tool["type"].as_str(),
            Some("function" | "custom" | "namespace" | "tool_search")
        )
    })
}

// A deferred top-level declaration can be needed to interpret historical
// calls. Moving it into an activation batch could make a hidden tool callable.
fn deferred(tool: &Value) -> bool {
    tool["defer_loading"] == true
        || tool["tools"]
            .as_array()
            .is_some_and(|members| members.iter().any(deferred))
}

impl<'a> Layout<'a> {
    pub(in crate::profiles::oauth::official) fn select(
        request: &'a Request,
        history: &[Value],
        lite: bool,
    ) -> Self {
        use super::super::media;

        if !lite {
            return Self {
                encrypted_output: true,
                ..Self::default()
            };
        }
        let initial = request.initial_tools();
        let mut inline =
            request.tool_choice == "auto" && client_tools(initial) && !initial.iter().any(deferred);
        let mut declarations = false;
        let standard = |s: &str| standard_effort(s) && s != "none";
        let mut updates = request.reasoning_context_all_turns
            && media::supports_effort_updates(&request.model)
            && request.initial_effort.as_deref().is_some_and(standard);
        let mut last = None;
        for item in history {
            match item["type"].as_str() {
                Some("additional_tools" | "tool_search_output") => {
                    declarations = true;
                    inline &= item["tools"].as_array().is_some_and(|v| client_tools(v));
                }
                Some("web_search_call") => inline = false,
                Some("configuration_update") => {
                    last = item["reasoning"]["effort"].as_str();
                    updates &= last.is_some_and(standard);
                }
                _ => {}
            }
        }
        let repeated = history.first().is_some_and(|item| {
            item["type"] == "additional_tools"
                && item["tools"]
                    .as_array()
                    .is_some_and(|batch| batch == initial)
        });
        Self {
            encrypted_output: true,
            prefix: (inline && declarations).then_some(if repeated { &[] } else { initial }),
            updates: updates && last.is_some() && last == request.reasoning["effort"].as_str(),
        }
    }

    pub(in crate::profiles) fn inline(self) -> bool {
        self.prefix.is_some()
    }

    pub(super) fn write<'b, S: Serializer>(
        self,
        items: impl Iterator<Item = &'b Value>,
        delta: bool,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(None)?;
        if !delta && let Some(tools) = self.prefix.filter(|tools| !tools.is_empty()) {
            fn filtered<S: Serializer>(tools: &[Value], serializer: S) -> Result<S::Ok, S::Error> {
                serializer.collect_seq(tools.iter().map(Envelope::nested))
            }
            #[derive(Serialize)]
            struct Catalog<'a> {
                r#type: &'static str,
                role: &'static str,
                #[serde(serialize_with = "filtered")]
                tools: &'a [Value],
            }
            // The prefix is restricted to the validated client catalog, never
            // hosted actions, selectors or unparsed caller-supplied JSON.
            seq.serialize_element(&Catalog {
                r#type: "additional_tools",
                role: "developer",
                tools,
            })?;
        }
        let mut items = items.peekable();
        while let Some(item) = items.next() {
            match item["type"].as_str() {
                Some("additional_tools") => {
                    if self.inline() {
                        seq.serialize_element(&Envelope::item(item))?;
                    }
                }
                Some("configuration_update") => {
                    if self.updates
                        && items
                            .peek()
                            .is_none_or(|next| next["type"] != "configuration_update")
                    {
                        seq.serialize_element(&serde_json::json!({"type":"configuration_update", "reasoning":{"effort":item["reasoning"]["effort"]}}))?;
                    }
                }
                _ => seq.serialize_element(&Item(item, self.encrypted_output))?,
            }
        }
        seq.end()
    }
}
