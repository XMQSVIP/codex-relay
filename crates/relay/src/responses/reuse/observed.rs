//! Compare the encoded HTTP input to identified native events. An RPC echo is
//! evidence of a recorded item, never proof of what reached a provider cache.
use super::{BLOCK, CompactionHint};
use crate::rpc::{item_ids::MAX_IDS, observation::Observation};
use serde_json::{Value, json, value::RawValue};
use std::collections::{BTreeMap, HashMap};

#[derive(serde::Deserialize)]
struct HttpBody<'a> {
    #[serde(borrow)]
    input: Vec<&'a RawValue>,
    #[serde(borrow)]
    reasoning: Option<&'a RawValue>,
}

fn kind(item: &Value) -> &'static str {
    match item["type"].as_str() {
        Some("message") => "message",
        Some("function_call") => "function_call",
        Some("function_call_output") => "function_call_output",
        Some("reasoning") => "reasoning",
        Some("agent_message") => "agent_message",
        Some("additional_tools") => "additional_tools",
        Some("compaction" | "context_compaction") => "compaction",
        _ => "other",
    }
}

fn block(blocks: &mut Vec<usize>, index: usize) {
    let block = index / BLOCK;
    if blocks.len() < 8 && blocks.last() != Some(&block) {
        blocks.push(block);
    }
}

impl CompactionHint {
    /// Only the request built for submission is inspected. Parse one item at
    /// a time, with the same size ceiling used for synthetic RPC echoes.
    pub(crate) fn compare_http(
        &self,
        bytes: &[u8],
        history: &[Value],
        location: bool,
    ) -> Option<Value> {
        let body: HttpBody<'_> = serde_json::from_slice(bytes).ok()?;
        let (trigger, items) = body.input.split_last()?;
        if serde_json::from_str::<Value>(trigger.get()).ok()?["type"] != "compaction_trigger" {
            return None;
        }
        // The last model output and its pending replies have not been a part
        // of the preceding prompt. Catalogs are hoisted, and the location
        // adapter can append one time item immediately before the trigger.
        let tail = history
            .get(self.wire.last_input..)?
            .iter()
            .filter(|item| {
                !matches!(
                    item["type"].as_str(),
                    Some("additional_tools" | "compaction_trigger")
                )
            })
            .count()
            + usize::from(location);
        let prefix = items.len().checked_sub(tail)?;
        let mut rows = Vec::with_capacity(items.len());
        for item in items {
            if item.get().len() > crate::rpc::MAX_BYTES {
                rows.push(("other", None));
                continue;
            }
            let value: Value = serde_json::from_str(item.get()).ok()?;
            rows.push((kind(&value), Observation::read(&value)));
        }
        let mut result = self.compare(&rows, prefix);
        let effort_match = self.injected_effort().and_then(|first| {
            let reasoning: Value = serde_json::from_str(body.reasoning?.get()).ok()?;
            Some(first == reasoning["effort"].as_str()?)
        });
        result["effortMatchesFirstTurn"] = json!(effort_match);
        Some(result)
    }

    #[cfg(test)]
    pub(super) fn compare_events(&self, input: &[std::borrow::Cow<'_, Value>]) -> Value {
        let rows: Vec<_> = input
            .iter()
            .filter(|item| item["type"] != "compaction_trigger")
            .map(|item| (kind(item), Observation::read(item)))
            .collect();
        self.compare(&rows, rows.len())
    }

    fn compare(&self, rows: &[(&'static str, Option<Observation>)], prefix: usize) -> Value {
        let injected = &self.wire.injected_observed;
        let live = &self.wire.observed;
        let mut known = HashMap::new();
        for (index, entry) in injected.iter().chain(live.iter()).enumerate() {
            known
                .entry(entry.id)
                .and_modify(|e| *e = None)
                .or_insert(Some((index, entry)));
        }
        let mut counts = HashMap::new();
        for now in rows.iter().filter_map(|(_, v)| v.as_ref()) {
            *counts.entry(now.id).or_insert(0usize) += 1;
        }
        let mut checked = 0;
        let mut injected_checked = 0;
        let mut differences = 0;
        let mut by_kind = BTreeMap::new();
        let mut first = None;
        let mut last = None;
        let mut blocks = Vec::new();
        let mut prefix_checked = 0;
        let mut prefix_different = 0;
        let mut first_unchecked = None;
        let mut gaps = Vec::new();
        let mut contiguous = 0;
        for (index, (kind, now)) in rows.iter().enumerate() {
            let found = now.as_ref().and_then(|now| {
                if counts.get(&now.id) != Some(&1) {
                    return None;
                }
                let (position, prior) = (*known.get(&now.id)?)?;
                Some((position, prior, now))
            });
            let Some((position, prior, now)) = found else {
                if index < prefix {
                    first_unchecked.get_or_insert(index);
                    block(&mut gaps, index);
                }
                continue;
            };
            checked += 1;
            injected_checked += usize::from(position < injected.len());
            prefix_checked += usize::from(index < prefix);
            let reason = if last.is_some_and(|last| position <= last) {
                Some("order")
            } else if prior.payload != now.payload {
                Some("payload")
            } else if prior.metadata != now.metadata {
                Some("metadata")
            } else {
                None
            };
            last = Some(position);
            if let Some(reason) = reason {
                differences += 1;
                prefix_different += usize::from(index < prefix);
                block(&mut blocks, index);
                let counts = by_kind.entry(kind).or_insert_with(BTreeMap::new);
                *counts.entry(reason).or_insert(0usize) += 1;
                first.get_or_insert_with(|| json!({"index":index,"kind":kind,"reason":reason}));
            } else if index < prefix && contiguous == index && position == index {
                contiguous += 1;
            }
        }
        json!({"observed":injected.len()+live.len(),"checked":checked,"unchecked":rows.len()-checked,"different":differences,
            "injectedObserved":injected.len(),"injectedChecked":injected_checked,
            "injectionLimitReached":injected.len()==MAX_IDS,"liveLimitReached":live.len()==MAX_IDS,
            "prefix":{"items":prefix,"checked":prefix_checked,"unchecked":prefix-prefix_checked,"different":prefix_different,
                "matchingFromStart":contiguous,"firstUnchecked":first_unchecked,"uncheckedBlocks":gaps},
            "firstDifference":first,"differentByKind":by_kind,"blockSize":BLOCK,"differentBlocks":blocks})
    }
}
