//! Only a self-contained transcript may start a new turn on another account.
//! Never move a live thread, an upstream ID or a pending tool callback.
use super::{
    client_actions, request, reuse,
    storage::{Binding, Store, mismatch},
};
use crate::{
    error::Result,
    operations::{ClientAccess, Operations},
};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

#[derive(Debug, Default)]
pub(crate) struct HistoryInput {
    pub(super) encrypted: Vec<String>,
    pub(super) replay: Option<Box<Replay>>,
}

#[derive(Debug)]
pub(super) struct Rebind {
    pub original: Binding,
    pub keys: Vec<String>,
}

/// Only the source identity crosses mixed-route admission. The native
/// parser revalidates the full history, including any ignored reasoning.
pub(crate) struct ReplayOrigin(Binding);

#[derive(Debug)]
enum Publication {
    Rebind(Rebind),
    // The remaining items already belong to the selected route.
    Inline,
    // Publish only a new checkpoint, never move the original history.
    Checkpoint,
}

#[derive(Debug)]
pub(super) struct Replay {
    sources: HashSet<Binding>,
    pub access: ClientAccess,
    publication: Publication,
    reasoning: HashMap<String, Uuid>,
}

// Use exactly the same predicate for routing and wire projection. References
// (including bare item IDs) and pending calls already fail self_contained.
fn optional_reasoning(item: &Value) -> bool {
    item["type"] == "reasoning"
        && item["encrypted_content"]
            .as_str()
            .is_some_and(|v| !v.trim().is_empty())
        && item["encrypted_function_args"].is_null()
        && item["output"].is_null()
        && item["content"]
            .as_array()
            .is_none_or(|parts| parts.iter().all(|v| v["encrypted_content"].is_null()))
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Omitted(HashSet<String>);
impl Omitted {
    #[cfg(test)]
    pub(crate) fn omit_test_item(&mut self, item: &Value) {
        self.0.extend(Store::history_keys(item));
    }
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub(crate) fn keep(&self, item: &Value) -> bool {
        self.is_empty()
            || !optional_reasoning(item)
            || !Store::history_keys(item).any(|k| self.0.contains(&k))
    }
}

impl Replay {
    pub fn rebind(&self) -> Option<&Rebind> {
        match &self.publication {
            Publication::Rebind(r) => Some(r),
            _ => None,
        }
    }
    pub fn checkpoint_only(&self) -> bool {
        matches!(self.publication, Publication::Checkpoint)
    }
    pub fn omissions(&self, destination: Uuid) -> Omitted {
        Omitted(
            self.reasoning
                .iter()
                .filter(|(_, owner)| **owner != destination)
                .map(|(k, _)| k.clone())
                .collect(),
        )
    }
    // A filtered item never reached the destination. Do not transfer its
    // ownership, or let the destination renew it on a successful response.
    pub fn exclude_unsent(&mut self, destination: Uuid, encrypted: &mut Vec<String>) {
        if self.checkpoint_only() {
            return;
        }
        let sent = |key: &String| {
            self.reasoning
                .get(key)
                .is_none_or(|owner| *owner == destination)
        };
        encrypted.retain(sent);
        if let Publication::Rebind(r) = &mut self.publication {
            r.keys.retain(sent);
        }
    }
    pub fn check_sources(&self, ops: &Operations) -> Result<()> {
        ops.revalidate_api_key(&self.access)?;
        for source in &self.sources {
            let provider = ops
                .response_replay_provider(source.account, &self.access, &source.model, false)
                .ok_or_else(mismatch)?;
            if reuse::provider_digest(&provider)? != source.provider {
                return Err(mismatch());
            }
        }
        Ok(())
    }
}

impl HistoryInput {
    pub(crate) fn into_replay_origin(self) -> Option<ReplayOrigin> {
        match self.replay?.publication {
            Publication::Rebind(r) => Some(ReplayOrigin(r.original)),
            _ => None,
        }
    }
    pub(crate) fn omissions(&self, destination: Uuid) -> Omitted {
        self.replay
            .as_ref()
            .map(|r| r.omissions(destination))
            .unwrap_or_default()
    }
    pub(crate) fn is_replay(&self) -> bool {
        self.replay.is_some()
    }
    pub(crate) fn is_mixed_compaction(&self) -> bool {
        self.replay.as_deref().is_some_and(Replay::checkpoint_only)
    }
    pub(crate) fn check_sources(&self, ops: &Operations) -> Result<()> {
        if let Some(replay) = &self.replay {
            replay.check_sources(ops)?;
        }
        Ok(())
    }
    pub(crate) fn len(&self) -> usize {
        self.replay
            .as_deref()
            .and_then(Replay::rebind)
            .map_or(self.encrypted.len(), |r| r.keys.len())
    }
    pub(crate) fn encrypted(keys: Vec<String>) -> Self {
        Self::new(keys, None)
    }
    pub(super) fn new(mut keys: Vec<String>, replay: Option<Replay>) -> Self {
        keys.retain(|key| key.starts_with("encrypted:"));
        if replay.as_ref().is_some_and(Replay::checkpoint_only) {
            keys.sort_unstable();
        }
        Self {
            encrypted: keys,
            replay: replay.map(Box::new),
        }
    }
}

pub(super) fn standalone(options: &Value) -> bool {
    options["previous_response_id"].is_null() && local_options(options)
}

pub(super) fn local_options(options: &Value) -> bool {
    options["conversation"].is_null()
        && options["prompt"].is_null()
        && (options["background"].is_null() || options["background"] == false)
        && (options["generate"].is_null() || options["generate"] == true)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Locked,
    Prewarm,
    Turn,
    Compact,
}
impl Mode {
    pub(super) fn from_options(options: &Value, compact: bool) -> Self {
        if options["generate"] == false {
            Self::Prewarm
        } else if !standalone(options) {
            Self::Locked
        } else if compact {
            Self::Compact
        } else {
            Self::Turn
        }
    }
}

pub(super) struct Routing<'a> {
    pub store: &'a Store,
    pub ops: &'a Operations,
    pub access: &'a ClientAccess,
    pub model: &'a str,
    pub history: &'a [Value],
    pub keys: &'a [String],
}

impl Routing<'_> {
    pub fn resolve(
        &self,
        mode: Mode,
        local: Option<Binding>,
        admission: Option<&crate::execution::Admission>,
    ) -> Result<(Option<Binding>, Option<Replay>)> {
        let mut sources = self.store.bindings_for_keys(
            self.access,
            self.model,
            self.keys,
            admission.is_none() && mode != Mode::Prewarm,
        )?;
        sources.extend(local.iter().cloned());
        let mixed = sources.len() > 1;
        let mut binding = sources.iter().next().cloned();
        let locked = matches!(mode, Mode::Locked | Mode::Prewarm);
        if !mixed && (locked || !can_rebind(self.ops, self.access, binding.as_ref(), admission)?) {
            return Ok((binding, None));
        }
        if locked || !self_contained(self.history) {
            return if mixed {
                Err(mismatch())
            } else {
                Ok((binding, None))
            };
        }
        let checkpoint = mixed && mode == Mode::Compact && local.is_none();
        let mut reasoning = HashMap::new();
        if self.history.iter().any(optional_reasoning) {
            // Resolve every digest in a single batched read only on replay.
            // Reject a concurrent change rather than acting on stale owners.
            let mut owners = HashMap::new();
            let mut current =
                self.store
                    .lookup(self.access, self.model, self.keys, Some(&mut owners))?;
            current.extend(local.iter().cloned());
            if current != sources {
                return Err(mismatch());
            }
            let mut required = HashSet::new();
            required.extend(local);
            let mut latest = None;
            let mut protected = HashSet::new();
            for item in self.history {
                let optional = optional_reasoning(item);
                for key in Store::history_keys(item) {
                    let Some(owner) = owners.get(&key) else {
                        continue;
                    };
                    if optional {
                        reasoning.insert(key, owner.account);
                        latest = Some(owner);
                    } else {
                        required.insert(owner.clone());
                        protected.insert(key);
                    }
                }
            }
            // Never weaken another use of the same ciphertext, e.g. a checkpoint.
            reasoning.retain(|key, _| !protected.contains(key));
            if mixed && !checkpoint {
                if required.len() > 1 || reasoning.is_empty() {
                    return Err(mismatch());
                }
                binding = required.into_iter().next().or_else(|| latest.cloned());
            }
        } else if mixed && !checkpoint {
            return Err(mismatch());
        }
        let publication = if checkpoint {
            binding = None;
            Publication::Checkpoint
        } else if !mixed || can_rebind(self.ops, self.access, binding.as_ref(), admission)? {
            Publication::Rebind(Rebind {
                original: binding.take().ok_or_else(mismatch)?,
                keys: self.keys.to_vec(),
            })
        } else {
            Publication::Inline
        };
        let plan = Replay {
            sources,
            access: self.access.clone(),
            publication,
            reasoning,
        };
        plan.check_sources(self.ops)?;
        Ok((binding, Some(plan)))
    }
}

fn inline_content(value: &Value) -> bool {
    value.is_string()
        || value.as_array().is_some_and(|parts| {
            parts.iter().all(|p| match p["type"].as_str() {
                Some("input_text" | "output_text") => p["text"].is_string(),
                Some("encrypted_content") => p["encrypted_content"].is_string(),
                Some("input_image") => p["image_url"]
                    .as_str()
                    .is_some_and(|s| s.starts_with("data:")),
                Some("input_audio") => {
                    p["audio_url"]
                        .as_str()
                        .is_some_and(|s| s.starts_with("data:"))
                        || p["input_audio"]["data"].is_string()
                }
                _ => false,
            })
        })
}

fn self_contained(history: &[Value]) -> bool {
    history.iter().enumerate().all(|(i, v)| {
        if v["execution"] == "server" {
            return false;
        }
        match v["type"].as_str() {
            None | Some("message") => v["role"].is_string() && inline_content(&v["content"]),
            Some("agent_message") => v["author"].is_string() && inline_content(&v["content"]),
            Some("reasoning") => v["summary"].is_array() || v["encrypted_content"].is_string(),
            Some("compaction" | "compaction_summary" | "context_compaction") => {
                v["encrypted_content"]
                    .as_str()
                    .is_some_and(|s| !s.is_empty())
            }
            Some("function_call") => v["name"].is_string() && v["arguments"].is_string(),
            Some("custom_tool_call") => v["name"].is_string() && v["input"].is_string(),
            Some("function_call_output" | "custom_tool_call_output") => {
                v["call_id"].is_string() && inline_content(&v["output"])
            }
            Some("tool_search_call") => v["execution"] == "client" && v["arguments"].is_object(),
            Some("tool_search_output") => v["execution"] == "client" && v["tools"].is_array(),
            Some("local_shell_call" | "shell_call" | "apply_patch_call" | "computer_call") => {
                v["call_id"].is_string()
                    && (v["environment"].is_null() || v["environment"]["type"] == "local")
                    && client_actions::from_call(v).is_some_and(|action| action.valid(v))
            }
            _ if client_actions::is_result(v) => client_actions::validate_result(v).is_ok(),
            Some("compaction_trigger") => i + 1 == history.len(),
            Some("configuration_update") => true,
            Some("additional_tools") => v["tools"].is_array(),
            _ => false,
        }
    }) && request::validate_history(history).is_ok()
}

fn can_rebind(
    ops: &Operations,
    access: &ClientAccess,
    binding: Option<&Binding>,
    admission: Option<&crate::execution::Admission>,
) -> Result<bool> {
    // Do not reconsider availability after admission. The lease itself may
    // already own the only recovery probe, or a cooldown may have ended.
    if let Some(admission) = admission {
        let Some(ReplayOrigin(expected)) = &admission.replay_origin else {
            return Ok(false);
        };
        if binding != Some(expected) {
            return Err(mismatch());
        }
    }
    let Some(original) = binding else {
        return Ok(false);
    };
    let Some(provider) = ops.response_replay_provider(
        original.account,
        access,
        &original.model,
        admission.is_none(),
    ) else {
        if admission.is_some() {
            return Err(mismatch());
        }
        return Ok(false);
    };
    if reuse::provider_digest(&provider)? != original.provider {
        return Err(crate::error::Error::new(
            "RESPONSE_CHAIN_MISMATCH",
            "原响应上游配置已改变，请开始新会话。",
        ));
    }
    Ok(true)
}
