//! A desktop client sends its complete initial catalog as the first history item.
//! In an isolated thread app-server renders the registration itself, exactly once.
use super::{Identity, functions, history, identities, member_name};
use serde_json::{Value, json};
use std::{borrow::Cow, collections::HashSet, sync::Arc};

#[derive(Clone)]
pub(in crate::responses) enum Layout {
    Standard,
    Standalone,
    Desktop(Arc<Desktop>),
}

fn fixed_function(tool: &Value) -> bool {
    matches!(tool["type"].as_str(), Some("function" | "custom"))
        && tool["defer_loading"] != true
        && tool["strict"] != true
        && tool["output_schema"].is_null()
}

impl Layout {
    pub(in crate::responses) fn select(
        tools: &[Value],
        top_level: &[Value],
        history: &[Value],
        choice: &Value,
    ) -> Self {
        if choice != "auto" {
            return Self::Standard;
        }
        let first = history
            .first()
            .filter(|item| item["type"] == "additional_tools");
        // The native fixed catalog cannot accept injected declarations. Elide
        // only a full copy already in effect at the beginning of the ledger.
        // Changed, partial, late-only and search declarations keep their order.
        if first.is_none() && tools != top_level {
            return Self::Standard;
        }
        if history.iter().any(|item| {
            item["type"] == "tool_search_output"
                || (item["type"] == "additional_tools"
                    && item["tools"].as_array().map(Vec::as_slice) != Some(tools))
        }) {
            return Self::Standard;
        }
        if tools.iter().all(|tool| {
            fixed_function(tool) && tool["name"].as_str().is_some_and(|name| name.len() <= 64)
        }) {
            return Self::Standalone;
        }
        // SDKs can put the same functions namespace in top-level tools.
        // Preserve the established supplement contract for long descriptions.
        if first.is_none()
            && tools.iter().any(|tool| {
                tool["description"].as_str().is_some_and(|s| {
                    s.chars()
                        .nth(super::NATIVE_NAMESPACE_DESCRIPTION_CHARS)
                        .is_some()
                })
            })
        {
            return Self::Standard;
        }
        Desktop::from_catalog(tools).map_or(Self::Standard, Self::Desktop)
    }
}

pub(in crate::responses) struct Desktop {
    members: Vec<Identity>,
}

impl Desktop {
    fn from_catalog(tools: &[Value]) -> Option<Arc<Self>> {
        if !tools.iter().any(|tool| tool["name"] == "functions") {
            return None;
        }

        // Fixed catalogs accept standalone, eagerly loaded functions only.
        // Qualify non-default names, then reject collisions across the entire
        // catalog before registering anything. Never resolve by member alone.
        for group in tools {
            if group["type"] != "namespace"
                || !group["tools"].as_array()?.iter().all(fixed_function)
            {
                return None;
            }
        }
        let mut members = identities(tools);
        let mut names = HashSet::new();
        for entry in &mut members {
            let name = match entry.namespace.as_deref()? {
                "functions" => member_name(&entry.name, true),
                ns => member_name(&format!("{ns}__{}", entry.name), true),
            };
            if name.len() > 64 || !names.insert(name.clone()) {
                return None;
            }
            entry.native_namespace = None;
            entry.native_name = name;
        }
        Some(Arc::new(Self { members }))
    }

    pub(in crate::responses) fn native(&self, tools: &[Value]) -> Vec<Value> {
        let mut flat = Vec::with_capacity(self.members.len());
        for group in tools {
            let mut batch = functions(group["tools"].as_array().unwrap());
            // Carry the group description once, without expanding it per member.
            if let Some(description) = group["description"].as_str().filter(|s| !s.is_empty()) {
                let first = &mut batch[0];
                first["description"] = json!(format!(
                    "{} tools: {}\n{}",
                    group["name"].as_str().unwrap(),
                    description,
                    first["description"].as_str().unwrap_or_default()
                ));
            }
            flat.extend(batch);
        }
        for (tool, entry) in flat.iter_mut().zip(&self.members) {
            tool["name"] = json!(entry.native_name);
        }
        crate::protocol_tools::native(&flat)
    }

    pub(in crate::responses) fn native_input<'a>(
        &self,
        history: &'a [Value],
        offset: Option<usize>,
    ) -> Vec<Cow<'a, Value>> {
        // Apply the original ledger offset before removing redundant entries.
        let suffix = history[offset.unwrap_or_default()..]
            .iter()
            .filter(|item| item["type"] != "additional_tools");
        history::project_with_map(suffix, false, &self.members)
    }

    pub(in crate::responses) fn client_identity(
        &self,
        namespace: Option<&str>,
        name: &str,
    ) -> Option<(Option<String>, String)> {
        if !matches!(namespace, None | Some("functions")) {
            return None;
        }
        self.members
            .iter()
            .find(|entry| entry.native_name == name)
            .map(|entry| (entry.namespace.clone(), entry.name.clone()))
    }
}
