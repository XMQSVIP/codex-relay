//! Desktop clients can send the initial tool catalog in several leading items.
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
    // The catalog is already normalized. A later declaration can be omitted
    // only if its groups and members are an ordered subset, including schemas
    // and descriptions. Never infer equivalence from a name or an item ID.
    pub(in crate::responses) fn represents(&self, item: &Value, tools: &[Value]) -> bool {
        if matches!(self, Self::Standard)
            || item["type"] != "additional_tools"
            || item["role"] != "developer"
            || !item.as_object().is_some_and(|fields| {
                fields
                    .keys()
                    .all(|k| matches!(k.as_str(), "type" | "role" | "id" | "tools"))
            })
        {
            return false;
        }
        let Some(batch) = item["tools"].as_array() else {
            return false;
        };
        if batch == tools {
            return true;
        }
        if !matches!(self, Self::Desktop(_)) || batch.is_empty() {
            return false;
        }
        let mut groups = tools.iter();
        batch.iter().all(|part| {
            let Some(group) = groups.find(|g| g["name"] == part["name"]) else {
                return false;
            };
            if part["type"] != "namespace" || part["description"] != group["description"] {
                return false;
            }
            let mut members = group["tools"].as_array().unwrap().iter();
            part["tools"].as_array().is_some_and(|subset| {
                !subset.is_empty() && subset.iter().all(|tool| members.any(|t| t == tool))
            })
        })
    }

    pub(in crate::responses) fn select(
        tools: &[Value],
        top_level: &[Value],
        history: &[Value],
        choice: &Value,
    ) -> Self {
        if choice != "auto" {
            return Self::Standard;
        }
        let leading = history
            .iter()
            .take_while(|item| item["type"] == "additional_tools")
            .count();
        // Do not move a tool ahead of a message, compaction or tool result.
        // Only the top-level catalog and contiguous prefix are in effect from
        // the start. The complete client ledger still participates in reuse.
        if tools != top_level && !initial_catalog_matches(tools, top_level, &history[..leading]) {
            return Self::Standard;
        }
        let layout = if tools.iter().all(|tool| {
            fixed_function(tool) && tool["name"].as_str().is_some_and(|name| name.len() <= 64)
        }) {
            Self::Standalone
        } else if leading == 0
            && tools.iter().any(|tool| {
                tool["description"].as_str().is_some_and(|s| {
                    s.chars()
                        .nth(super::NATIVE_NAMESPACE_DESCRIPTION_CHARS)
                        .is_some()
                })
            })
        {
            // Preserve the supplement for long top-level namespace descriptions.
            Self::Standard
        } else {
            Desktop::from_catalog(tools).map_or(Self::Standard, Self::Desktop)
        };
        if history.iter().any(|item| {
            item["type"] == "tool_search_output"
                || (item["type"] == "additional_tools" && !layout.represents(item, tools))
        }) {
            return Self::Standard;
        }
        layout
    }
}

fn initial_catalog_matches(tools: &[Value], top_level: &[Value], prefix: &[Value]) -> bool {
    let Some(first) = prefix.first() else {
        return false;
    };
    if first["tools"].as_array().map(Vec::as_slice) == Some(tools) {
        return true;
    }
    if !top_level.is_empty() || prefix.len() < 2 || tools.iter().any(|t| t["type"] != "namespace") {
        return false;
    }
    // Compare the exact member sequence without copying the nested catalog.
    // Only adjacent fragments of the same namespace may form one group.
    fn members(group: &Value) -> impl Iterator<Item = (&Value, &Value)> {
        group["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|tool| (&group["name"], tool))
    }
    prefix
        .iter()
        .flat_map(|item| item["tools"].as_array().into_iter().flatten())
        .flat_map(members)
        .eq(tools.iter().flat_map(members))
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
            let mut batch = functions(group["tools"].as_array().unwrap(), group["name"].as_str());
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
