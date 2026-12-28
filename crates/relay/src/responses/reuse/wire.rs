//! Compact, per-thread facts for the outgoing HTTP copy only. These are never
//! used to choose a session or to accept an edited client transcript.
use super::CompactionHint;
use crate::rpc::item_ids::{InjectionStamps, ItemId, ItemKey, MAX_IDS};
use crate::rpc::observation::{Observation, Projection};
use codex_protocol::DEFAULT_FUNCTION_NAMESPACE;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    sync::Arc,
};
use uuid::Uuid;

mod shape;
use shape::{Field, OutputShape, output_id};

const RESET: &str = "<command_sessions>none | write_stdin unavailable</command_sessions>";
const MAX_RESETS: usize = 64;
const METADATA: &str = "internal_chat_message_metadata_passthrough";

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
struct Stamp {
    turn: Uuid,
    time: serde_json::Number,
}

impl Stamp {
    fn read(meta: &Value, turn: &str) -> Option<Self> {
        if meta["turn_id"] != turn {
            return None;
        }
        Some(Self {
            turn: Uuid::try_parse(turn).ok()?,
            time: meta["create_time"].as_number()?.clone(),
        })
    }

    fn metadata(&self) -> Value {
        json!({"turn_id":self.turn,"create_time":self.time})
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
struct CommandReset {
    id: Uuid,
    stamp: Option<Stamp>,
}

// Only distinguish defaults the Responses adapter can add or lose. Never keep
// the original tool arguments, output text or arbitrary provider metadata.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
enum Detail {
    Plain,
    Result(Stamp),
    Call {
        status: Field,
        namespace: Field,
        wrapper: Option<Wrapper>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
struct Wrapper {
    pretty: bool,
    digest: [u8; 32],
}

impl Wrapper {
    fn read(args: &str) -> Option<Self> {
        let pretty = args.starts_with("{\n  \"input\": \"");
        if !pretty && !args.starts_with(r#"{"input": ""#) {
            return None;
        }
        Some(Self {
            pretty,
            digest: Sha256::digest(args).into(),
        })
    }

    fn restore(&self, args: &str) -> Option<String> {
        let value = args.strip_prefix(r#"{"input":"#)?.strip_suffix('}')?;
        let candidate = if self.pretty {
            format!("{{\n  \"input\": {value}\n}}")
        } else {
            format!(r#"{{"input": {value}}}"#)
        };
        (<[u8; 32]>::from(Sha256::digest(&candidate)) == self.digest).then_some(candidate)
    }
}

impl Detail {
    fn observed(key: ItemKey, item: &Value, turn: &str) -> Self {
        if matches!(key, ItemKey::Call(_)) {
            return Self::Call {
                status: Field::read(item, "status", &json!("completed")),
                namespace: Field::read(item, "namespace", &json!(DEFAULT_FUNCTION_NAMESPACE)),
                wrapper: item["arguments"].as_str().and_then(Wrapper::read),
            };
        }
        if matches!(key, ItemKey::Result(_))
            && item[METADATA].as_object().is_some_and(|m| m.len() == 2)
            && let Some(stamp) = Stamp::read(&item[METADATA], turn)
        {
            return Self::Result(stamp);
        }
        Self::Plain
    }

    // Standard function results keep their client fco_ ID on replay even
    // though the worker generated another ID for the verified live callback.
    fn generated_result(&self, item: &Value, native: &str) -> bool {
        let typed = |id: &str| {
            id.strip_prefix("fco_")
                .and_then(|suffix| Uuid::try_parse(suffix).ok())
                .is_some()
        };
        matches!(self, Self::Result(_))
            && typed(native)
            && item["id"].as_str().is_some_and(typed)
            && item[METADATA].as_object().is_some_and(|m| m.len() == 2)
            && item[METADATA]["turn_id"]
                .as_str()
                .is_some_and(|turn| Uuid::try_parse(turn).is_ok())
            && item[METADATA]["create_time"].is_number()
    }

    fn restore_call(&self, item: &mut Cow<'_, Value>) {
        let Self::Call {
            status,
            namespace,
            wrapper,
        } = self
        else {
            return;
        };
        status.restore(item, "status", json!("completed"));
        namespace.restore(item, "namespace", json!(DEFAULT_FUNCTION_NAMESPACE));
        // Converting custom_tool_call back into a function serializes its
        // wrapper compactly. Only restore spacing proven byte-for-byte.
        if let Some(wrapper) = wrapper
            && let Some(candidate) = item["arguments"]
                .as_str()
                .and_then(|args| wrapper.restore(args))
        {
            item.to_mut()["arguments"] = Value::String(candidate);
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Hash)]
pub(in crate::responses) struct WirePrefix {
    // Number of projected items initially sent to thread/inject_items. This
    // excludes the hoisted catalog, a live user turn and worker-only items.
    pub(in crate::responses) injected_items: usize,
    // First turn/start on this model, not the latest selected effort or the
    // thread/start default. Injected configuration items lack harness provenance.
    pub(in crate::responses) injected_effort: Option<Box<str>>,
    pub(in crate::responses) injection_stamps: Option<Arc<InjectionStamps>>,
    // Keep independent bounds so long initial histories never displace live echoes.
    pub(in crate::responses) injected_observed: Arc<Vec<Observation>>,
    pub(super) last_input: usize,
    pub(super) observed: Arc<Vec<Observation>>,
    ids: Arc<Vec<(ItemId, Detail)>>,
    outputs: Arc<Vec<([u8; 32], OutputShape)>>,
    // Offset in the original client ledger, before this step's model output.
    resets: Arc<Vec<(usize, CommandReset)>>,
}

#[derive(Default)]
pub(in crate::responses) struct WireStep {
    projection: Projection,
    observed: Vec<Observation>,
    ids: Vec<(ItemId, Detail)>,
    outputs: Vec<([u8; 32], OutputShape)>,
    before_output: Option<CommandReset>,
    pending_user: Option<CommandReset>,
    before_user: bool,
    started: bool,
    ambiguous: bool,
}

impl WireStep {
    pub(in crate::responses) fn new(projection: Projection) -> Self {
        Self {
            projection,
            ..Self::default()
        }
    }

    // turn/start(input) emits the harness reset before echoing the new user.
    // Hold it provisionally; only the complete verified user echo can anchor it.
    pub(in crate::responses) fn before_user_echo(
        &mut self,
        method: &str,
        params: &Value,
        turn: &str,
    ) -> bool {
        if method != "rawResponseItem/completed"
            || params["turnId"] != turn
            || self.started
            || params["item"]["type"] != "message"
            || params["item"]["role"] != "developer"
        {
            return false;
        }
        let Some(reset) = command_reset(&params["item"], turn) else {
            return false;
        };
        self.ambiguous |= self.before_output.is_some() || self.pending_user.is_some();
        self.pending_user = Some(reset);
        true
    }

    pub(in crate::responses) fn confirm_user_echo(&mut self) {
        if let Some(reset) = self.pending_user.take() {
            self.ambiguous |= self.before_output.is_some() || self.started;
            self.before_output = Some(reset);
            self.before_user = true;
        }
    }

    pub(in crate::responses) fn observe(
        &mut self,
        method: &str,
        params: &Value,
        turn: &str,
        input_confirmed: bool,
        echo: bool,
    ) {
        if method == "rawResponseItem/completed" && params["turnId"] == turn {
            let item = &params["item"];
            if self.observed.len() < MAX_IDS
                && crate::service_log::enabled(crate::service_log::Level::Info)
                && let Some(entry) = Observation::from_rpc(item, self.projection)
            {
                self.observed.push(entry);
            }
            if self.ids.len() < MAX_IDS
                && (item["type"] == "function_call"
                    || (echo && item["type"] == "function_call_output"))
                && let Some(id) = ItemId::read(item)
            {
                let detail = Detail::observed(id.key, item, turn);
                self.ids.push((id, detail));
            }
            if !echo
                && self.outputs.len() < MAX_IDS
                && let Some(id) = output_id(item)
            {
                self.outputs.push((id, OutputShape::read(item)));
            }
            if !echo && !self.started && item["type"] == "message" && item["role"] == "developer" {
                let reset = command_reset(item, turn);
                self.ambiguous |=
                    !input_confirmed || self.before_output.is_some() || reset.is_none();
                self.before_output = reset;
                return;
            }
        }
        if !echo
            && (method.starts_with("item/")
                || matches!(
                    method,
                    "rawResponseItem/completed" | "rawResponse/completed"
                ))
        {
            self.started = true;
        }
    }
}

// A user-supplied tag alone cannot introduce a developer message. Require the
// exact native event, harness provenance, current turn and generated message ID.
fn command_reset(item: &Value, turn: &str) -> Option<CommandReset> {
    let meta = &item[METADATA];
    let [part] = item["content"].as_array()?.as_slice() else {
        return None;
    };
    if item.as_object()?.len() != 5
        || part.as_object()?.len() != 2
        || part["type"] != "input_text"
        || part["text"] != RESET
        || meta.as_object()?.len() != 4
        || meta["content_item_kinds"] != json!(["exec.command_sessions"])
        || meta["content_item_metadata"] != json!([{"provenance":{"type":"harness","hook":false}}])
    {
        return None;
    }
    let raw = item["id"].as_str()?.strip_prefix("msg_")?;
    let id = Uuid::try_parse(raw).ok()?;
    (id.to_string() == raw).then_some(CommandReset {
        id,
        stamp: Some(Stamp::read(meta, turn)?),
    })
}

impl WirePrefix {
    pub(in crate::responses) fn observe_injection(&mut self, seen: Vec<Observation>) {
        if self.last_input == 0 {
            self.injected_observed = Arc::new(seen);
        } else {
            // Later injections (e.g. a user turn carrying an ID) precede the
            // current live step. Preserve their position among prior events.
            let room = MAX_IDS.saturating_sub(self.observed.len());
            if room > 0 && !seen.is_empty() {
                Arc::make_mut(&mut self.observed).extend(seen.into_iter().take(room));
            }
        }
    }

    pub(in crate::responses) fn extend(
        &mut self,
        injected: Vec<ItemId>,
        step: WireStep,
        offset: usize,
        keep_stamps: bool,
    ) {
        self.last_input = offset;
        let room = MAX_IDS.saturating_sub(self.observed.len());
        if room > 0 && !step.observed.is_empty() {
            Arc::make_mut(&mut self.observed).extend(step.observed.into_iter().take(room));
        }
        let room = MAX_IDS.saturating_sub(self.ids.len());
        if room > 0 && (!injected.is_empty() || !step.ids.is_empty()) {
            let prior = injected.into_iter().map(|id| (id, Detail::Plain));
            let live = step.ids.into_iter().map(|(id, detail)| match detail {
                Detail::Result(_) if !keep_stamps => (id, Detail::Plain),
                _ => (id, detail),
            });
            Arc::make_mut(&mut self.ids).extend(prior.chain(live).take(room));
        }
        let room = MAX_IDS.saturating_sub(self.outputs.len());
        if room > 0 && !step.outputs.is_empty() {
            Arc::make_mut(&mut self.outputs).extend(step.outputs.into_iter().take(room));
        }
        if !step.ambiguous
            && let Some(offset) = offset.checked_sub(usize::from(step.before_user))
            && let Some(mut reset) = step.before_output
            && self.resets.len() < MAX_RESETS
            && self.resets.last().is_none_or(|(prior, _)| *prior < offset)
        {
            if !keep_stamps {
                reset.stamp = None;
            }
            Arc::make_mut(&mut self.resets).push((offset, reset));
        }
    }
}

impl CompactionHint {
    pub(crate) fn injected_items(&self) -> usize {
        self.wire.injected_items
    }

    pub(crate) fn injected_effort(&self) -> Option<&str> {
        self.wire.injected_effort.as_deref()
    }

    /// Called only after a unique exact match and a successful fixed-catalog
    /// projection. Leave the pending callback and the caller's IDs untouched.
    pub(crate) fn align_prefix(
        &self,
        history: &[Value],
        input: &mut Vec<Cow<'_, Value>>,
        live_start: usize,
    ) -> (usize, usize) {
        let count_projected = |tail: &[Value]| {
            tail.iter()
                .filter(|item| {
                    item["type"] != "additional_tools" && item["type"] != "compaction_trigger"
                })
                .count()
        };
        let Some(pending) = history.get(self.matched_items..) else {
            return (0, 0);
        };
        let Some(prefix_len) = input.len().checked_sub(1 + count_projected(pending)) else {
            return (0, 0);
        };
        let mut known = HashMap::new();
        for (entry, detail) in self.wire.ids.iter() {
            known
                .entry(entry.key)
                .and_modify(|id| *id = None)
                .or_insert(Some((entry.id.as_ref(), detail)));
        }
        let mut outputs = HashMap::new();
        for (id, shape) in self.wire.outputs.iter() {
            outputs
                .entry(*id)
                .and_modify(|s| *s = None)
                .or_insert(Some(shape));
        }
        let mut used = HashSet::new();
        let mut duplicate = HashSet::new();
        for id in input
            .iter()
            .filter_map(|v| v["id"].as_str().filter(|s| s.len() <= 128))
        {
            if !used.insert(id.to_owned()) {
                duplicate.insert(id.to_owned());
            }
        }
        let mut restored = 0;
        for (index, item) in input[..prefix_len].iter_mut().enumerate() {
            if item["id"].as_str().is_some_and(|id| duplicate.contains(id)) {
                continue;
            }
            if index < live_start
                && let Some(stamps) = &self.wire.injection_stamps
            {
                stamps.restore(item);
            }
            if index >= live_start
                && !outputs.is_empty()
                && let Some(id) = output_id(item)
                && let Some(Some(shape)) = outputs.remove(&id)
            {
                shape.restore(item);
            }
            if let Some(key) = ItemKey::of(item)
                && let Some(Some((id, detail))) = known.remove(&key)
            {
                if index < live_start && !matches!(detail, Detail::Plain) {
                    continue;
                }
                if (key == ItemKey::Catalog
                    || item["id"].is_null()
                    || detail.generated_result(item, id))
                    && used.insert(id.to_owned())
                {
                    item.to_mut()["id"] = json!(id);
                    restored += 1;
                }
                if item["id"] != id {
                    continue;
                }
                detail.restore_call(item);
                // Only replace the simple client timestamp pair. Never erase
                // attribution, executed tool calls or opaque metadata.
                if let Detail::Result(stamp) = detail
                    && (item.get(METADATA).is_none()
                        || item[METADATA].as_object().is_some_and(|m| {
                            m.len() == 2
                                && m.get("turn_id").is_some_and(Value::is_string)
                                && m.get("create_time").is_some_and(Value::is_number)
                        }))
                {
                    item.to_mut()[METADATA] = stamp.metadata();
                }
            } else if index >= live_start
                && self.use_responses_lite
                && item["type"] == "function_call"
                && item["namespace"].is_null()
            {
                // Registration flattens tool names. Only unmatched live calls
                // need the default Lite namespace. An observed omission wins.
                item.to_mut()["namespace"] = json!(DEFAULT_FUNCTION_NAMESPACE);
            }
        }
        // The projection hoists fixed catalogs and prepends instructions. Each
        // other supported item maps to exactly one input, before the trigger.
        let mut inserted = 0;
        let mut end = prefix_len;
        let mut next = self.matched_items;
        for (offset, reset) in self.wire.resets.iter().rev() {
            let offset = *offset;
            let Some(tail) = history.get(offset..next) else {
                break;
            };
            let Some(index) = end.checked_sub(count_projected(tail)) else {
                break;
            };
            end = index;
            next = offset;
            let id = format!("msg_{}", reset.id);
            if used.insert(id.clone()) {
                let mut message = json!({"type":"message","role":"developer","id":id,
                    "content":[{"type":"input_text","text":RESET}]});
                if let Some(stamp) = &reset.stamp {
                    let mut meta = stamp.metadata();
                    meta["content_item_kinds"] = json!(["exec.command_sessions"]);
                    meta["content_item_metadata"] =
                        json!([{"provenance":{"type":"harness","hook":false}}]);
                    message[METADATA] = meta;
                }
                input.insert(index, Cow::Owned(message));
                inserted += 1;
            }
        }
        (restored, inserted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TURN: &str = "11111111-2222-4333-8444-555555555555";
    const RAW: &str = "rawResponseItem/completed";

    fn reset(n: u128) -> Value {
        json!({"turnId":TURN,"item":{"type":"message","role":"developer",
            "id":format!("msg_{}", Uuid::from_u128(n)),
            "content":[{"type":"input_text","text":RESET}],
            (METADATA):{"turn_id":TURN,"create_time":12.5,"content_item_kinds":["exec.command_sessions"],
                "content_item_metadata":[{"provenance":{"type":"harness","hook":false}}]}}})
    }

    fn hint(wire: WirePrefix, matched_items: usize) -> CompactionHint {
        CompactionHint {
            wire,
            matched_items,
            thread: Uuid::nil(),
            use_responses_lite: true,
            inherited_effort: None,
        }
    }

    #[test]
    fn oversized_http_item_and_ambiguous_rpc_echo_are_gaps() {
        let mut input = vec![
            json!({"id":"msg_1"}),
            json!({"id":"msg_2"}),
            json!({"type":"compaction_trigger"}),
        ];
        let mut wire = WirePrefix::default();
        wire.observe_injection(input.iter().filter_map(Observation::read).collect());
        wire.extend(vec![], WireStep::default(), 1, false);
        wire.observe_injection(vec![Observation::read(&input[0]).unwrap()]);
        wire.extend(vec![], WireStep::default(), 2, false);
        input[1]["media"] = json!("a".repeat(crate::rpc::MAX_BYTES));
        let bytes = serde_json::to_vec(&json!({"input":input})).unwrap();
        let report = hint(wire, 2).compare_http(&bytes, &input, false).unwrap();
        assert_eq!(report["prefix"]["checked"], 0);
        assert_eq!(report["prefix"]["unchecked"], 2);
        assert_eq!(report["prefix"]["firstUnchecked"], 0);
        assert_eq!(report["prefix"]["matchingFromStart"], 0);
    }

    #[test]
    fn encoded_compact_compares_injected_history_separately_from_the_new_output() {
        let mut input:Vec<_>=(0..554).map(|i|json!({"id":format!("item_{i}"),"type":"message","role":"user","content":[{"type":"input_text","text":"private"}]})).collect();
        let wire = WirePrefix {
            injected_observed: Arc::new(
                input[..552].iter().filter_map(Observation::read).collect(),
            ),
            observed: Arc::new(input[552..].iter().filter_map(Observation::read).collect()),
            last_input: 553,
            ..Default::default()
        };
        let h = hint(wire, 554);
        input.push(json!({"type":"function_call_output","call_id":"pending","output":"private"}));
        input.push(json!({"type":"compaction_trigger"}));
        let history = input.clone();
        let encode = |items: &[Value]| serde_json::to_vec(&json!({"input":items})).unwrap();
        let compare = |items: &[Value]| h.compare_http(&encode(items), &history, true).unwrap();
        input.insert(
            555,
            json!({"type":"message","role":"developer","content":[]}),
        );
        let result = compare(&input);
        assert_eq!(result["injectedChecked"], 552);
        assert_eq!(result["prefix"]["items"], 553);
        assert_eq!(result["prefix"]["matchingFromStart"], 553);
        assert_eq!(result["prefix"]["unchecked"], 0);
        assert_eq!(result["unchecked"], 2);
        input[553]["content"][0]["text"] = json!("output");
        assert_eq!(compare(&input)["prefix"]["different"], 0);
        input[33]["content"][0]["text"] = json!("private change");
        input[43][METADATA] = json!({"opaque":"private"});
        input[58]["id"] = json!("item_59");
        let report = compare(&input);
        assert_eq!(report["firstDifference"]["index"], 33);
        assert_eq!(report["prefix"]["matchingFromStart"], 33);
        assert_eq!(report["prefix"]["different"], 2);
        assert_eq!(report["prefix"]["firstUnchecked"], 58);
        assert_eq!(report["prefix"]["unchecked"], 2);
        assert_eq!(report["prefix"]["uncheckedBlocks"], json!([1]));
        assert!(!report.to_string().contains("private"));
        assert!(h.compare_http(b"{}", &history, false).is_none());
        assert!(
            h.compare_http(&encode(&input[..555]), &history, false)
                .is_none()
        );
    }

    #[test]
    fn rpc_comparison_excludes_ambiguous_items_and_logs_no_values() {
        let mut rows:Vec<Cow<'_,Value>>=(0..70).map(|i|Cow::Owned(json!({"id":format!("private-{i}"),"type":"message","role":"assistant","content":[{"type":"output_text","text":"private answer"}]}))).collect();
        let wire = WirePrefix {
            observed: Arc::new(rows.iter().filter_map(|v| Observation::read(v)).collect()),
            ..Default::default()
        };
        let h = hint(wire, 70);
        let checked = h.compare_events(&rows);
        assert_eq!(checked["checked"], 70);
        assert_eq!(checked["different"], 0);
        assert_eq!(checked["differentByKind"], json!({}));
        rows[32].to_mut()[METADATA] = json!({"a":"private extension"});
        rows[68].to_mut()["content"][0]["text"] = json!("edited");
        rows.push(rows[0].clone());
        let checked = h.compare_events(&rows);
        assert_eq!(checked["checked"], 69);
        assert_eq!(
            checked["differentByKind"],
            json!({"message":{"metadata":1,"payload":1}})
        );
        assert_eq!(checked["differentBlocks"], json!([1, 2]));
        assert_eq!(
            checked["firstDifference"],
            json!({"index":32,"kind":"message","reason":"metadata"})
        );
        assert!(!checked.to_string().contains("private"));
        rows[68].to_mut()["type"] = json!("private kind");
        let checked = h.compare_events(&rows);
        assert_eq!(checked["differentByKind"]["other"]["payload"], 1);
        assert!(!checked.to_string().contains("private"));
        rows.swap(18, 19);
        assert_eq!(
            h.compare_events(&rows)["firstDifference"]["reason"],
            "order"
        );
    }

    #[test]
    fn native_status_and_argument_format_require_the_original_output() {
        let mut step = WireStep::default();
        for item in [
            json!({"type":"message","role":"assistant","id":"msg_done","status":"completed"}),
            json!({"type":"message","role":"assistant","id":"msg_default"}),
            json!({"type":"function_call","id":"fc_1","call_id":"one","arguments":r#"{"input": "hello"}"#}),
            json!({"type":"function_call","id":"fc_2","call_id":"two","status":"completed","arguments":r#"{"input": "PRIVATE"}"#}),
        ] {
            step.observe(RAW, &json!({"turnId":TURN,"item":item}), TURN, true, false);
        }
        let mut wire = WirePrefix::default();
        wire.extend(vec![], step, 1, false);
        assert!(!format!("{wire:?}").contains("PRIVATE"));
        let history = json!([
            {"type":"message","role":"assistant","id":"msg_done"},
            {"type":"message","role":"assistant","id":"msg_default"},
            {"type":"function_call","call_id":"one","arguments":r#"{"input":"hello"}"#,"status":"completed"},
            {"type":"function_call","call_id":"two","arguments":r#"{"input":"changed"}"#},
            {"type":"compaction_trigger"}
        ]);
        let history = history.as_array().unwrap();
        let mut input = history.iter().map(Cow::Borrowed).collect();
        assert_eq!(hint(wire, 4).align_prefix(history, &mut input, 0), (2, 0));
        assert_eq!(input[0]["status"], "completed");
        assert!(input[1].get("status").is_none());
        assert!(input[2].get("status").is_none());
        assert_eq!(input[2]["arguments"], r#"{"input": "hello"}"#);
        assert_eq!(input[3]["arguments"], history[3]["arguments"]);
        assert_eq!(input[3]["status"], "completed");
        assert!(history[0].get("status").is_none());
        assert_eq!(history[2]["status"], "completed");
    }

    #[test]
    fn live_layout_uses_only_matching_facts_and_keeps_unobserved_messages() {
        let mut step = WireStep::default();
        for value in [
            json!({"type":"message","id":"msg_live","role":"assistant","content":[{"type":"output_text","text":"hi"}]}),
            json!({"type":"message","id":"msg_old","role":"assistant"}),
            json!({"type":"function_call","id":"fc_live","name":"exec","call_id":"c","arguments":"{}"}),
        ] {
            step.observe(RAW, &json!({"turnId":TURN,"item":value}), TURN, true, false);
        }
        let mut wire = WirePrefix::default();
        wire.extend(vec![], step, 1, true);
        let message = |id| {
            json!({"type":"message","id":id,"role":"assistant","status":"completed",
            "content":[{"type":"output_text","text":"hi","logprobs":[],"annotations":[]}]})
        };
        let call = |id| json!({"type":"function_call","call_id":id,"name":"exec","arguments":"{}"});
        let history = vec![
            message("msg_old"),
            call("old"),
            message("msg_live"),
            message("msg_unverified"),
            call("c"),
            call("unobserved"),
            json!({"type":"compaction_trigger"}),
        ];
        let mut input = history.iter().map(Cow::Borrowed).collect();
        hint(wire, 6).align_prefix(&history, &mut input, 2);
        for i in [0, 1, 3] {
            assert!(matches!(input[i], Cow::Borrowed(_)));
            assert_eq!(input[i].as_ref(), &history[i]);
        }
        assert!(input[2].get("status").is_none());
        assert!(input[2]["content"][0].get("logprobs").is_none());
        assert!(input[4].get("namespace").is_none());
        assert_eq!(input[4]["id"], "fc_live");
        assert_eq!(input[5]["namespace"], DEFAULT_FUNCTION_NAMESPACE);
    }

    #[test]
    fn mixed_live_outputs_roundtrip_without_using_diagnostic_hashes() {
        let mut raw = Vec::new();
        let mut history = Vec::new();
        // Model output mix from a long desktop conversation. All values are synthetic.
        for i in 0..40 {
            let item = json!({"type":"message","id":format!("msg_{i}"),"role":"assistant",
                "status":"completed","phase":"commentary","content":[{"type":"output_text",
                "text":"PRIVATE answer","logprobs":[]}]});
            let mut projected = item.clone();
            projected.as_object_mut().unwrap().remove("status");
            projected["content"][0] =
                json!({"type":"output_text","text":"PRIVATE answer","annotations":[]});
            raw.push(item);
            history.push(projected);
        }
        for i in 0..162 {
            let mut item = json!({"type":"reasoning","id":format!("rs_{i}"),"summary":[],
                "encrypted_content":"PRIVATE encrypted"});
            let mut projected = item.clone();
            match i % 3 {
                0 => projected["content"] = Value::Null,
                1 => item["content"] = json!([]),
                _ => item["content"] = Value::Null,
            }
            raw.push(item);
            history.push(projected);
        }
        for i in 0..(157 + 18) {
            let mut item = json!({"type":"function_call","call_id":format!("c{i}"),"id":format!("fc_{i}"),
                "name":"exec","arguments":"{}"});
            let mut projected = item.clone();
            projected.as_object_mut().unwrap().remove("id");
            projected["namespace"] = json!("functions");
            if i < 157 {
                item["namespace"] = json!("functions");
                item["status"] = json!("completed");
                item["arguments"] = json!("{\n  \"input\": \"PRIVATE 参数\"\n}");
                projected["arguments"] = json!(r#"{"input":"PRIVATE 参数"}"#);
            }
            raw.push(item);
            history.push(projected);
        }
        let mut wire = WirePrefix::default();
        for chunk in raw.chunks(17) {
            let mut step = WireStep::default();
            for item in chunk {
                step.observe(RAW, &json!({"turnId":TURN,"item":item}), TURN, true, false);
            }
            step.observed.clear();
            wire.extend(vec![], step, 1, false);
        }
        assert!(!format!("{wire:?}").contains("PRIVATE"));
        history.push(json!({"type":"compaction_trigger"}));
        let mut input = history.iter().map(Cow::Borrowed).collect();
        let mut hint = hint(wire, raw.len());
        assert_eq!(hint.align_prefix(&history, &mut input, 0), (175, 0));
        for (before, after) in raw.iter().zip(&input) {
            assert_eq!(before, after.as_ref());
        }
        assert!(history[0]["content"][0].get("logprobs").is_none());
        hint.wire.observed = Arc::new(raw.iter().filter_map(Observation::read).collect());
        let result = hint.compare_events(&input);
        assert_eq!(result["checked"], 377);
        assert_eq!(result["different"], 0);
    }

    #[test]
    fn never_restore_unverified_outputs_or_overwrite_nonempty_fields() {
        for case in [
            "echo",
            "turn",
            "duplicate",
            "repeated_rpc",
            "pending",
            "kind",
            "missing_id",
            "annotations",
        ] {
            let mut step = WireStep::default();
            let event = json!({"turnId":TURN,"item":{"id":"msg_one","type":"message","role":"assistant",
                "content":[{"type":"output_text","text":"hello","logprobs":[]}]}});
            let turn = if case == "turn" { "different" } else { TURN };
            step.observe(RAW, &event, turn, true, case == "echo");
            if case == "repeated_rpc" {
                step.observe(RAW, &event, TURN, true, false);
            }
            let mut wire = WirePrefix::default();
            wire.extend(vec![], step, 0, true);
            let mut item = event["item"].clone();
            item["content"][0] = json!({"type":"output_text","text":"hello","annotations":[]});
            match case {
                "kind" => item["type"] = json!("reasoning"),
                "missing_id" => item["id"] = Value::Null,
                "annotations" => {
                    item["content"][0]["annotations"] = json!([{"type":"url_citation"}]);
                    item["content"][0]["logprobs"] = json!([1]);
                }
                _ => (),
            }
            let mut history = vec![item];
            if case == "duplicate" {
                history.push(history[0].clone());
            }
            history.push(json!({"type":"compaction_trigger"}));
            let mut input = history.iter().map(Cow::Borrowed).collect();
            hint(wire, usize::from(case != "pending")).align_prefix(&history, &mut input, 0);
            assert_eq!(input[0].as_ref(), &history[0], "{case}");
        }
    }

    #[test]
    fn restore_only_null_or_absent_optional_fields_and_leave_real_values_intact() {
        let native = json!({"type":"reasoning","id":"rs_1","summary":[],"status":"completed"});
        let shape = OutputShape::read(&native);
        let mut item = Cow::Owned(
            json!({"type":"reasoning","id":"rs_1","summary":[],"content":null,"encrypted_content":null}),
        );
        shape.restore(&mut item);
        assert_eq!(item.as_ref(), &native);
        let rich = json!({"type":"reasoning","id":"rs_1","summary":[{"text":"summary"}],
            "content":[{"type":"reasoning_text","text":"opaque"}],"status":"incomplete","encrypted_content":"cipher"});
        let mut item = Cow::Borrowed(&rich);
        shape.restore(&mut item);
        assert_eq!(item.as_ref(), &rich);
        let shape = OutputShape::read(&json!({"type":"message","role":"assistant"}));
        for phase in [Value::Null, json!("commentary")] {
            let mut item = Cow::Owned(json!({"type":"message","role":"assistant","phase":phase}));
            shape.restore(&mut item);
            assert_eq!(item.get("phase"), (!phase.is_null()).then_some(&phase));
        }
    }

    #[test]
    fn merged_text_needs_exact_boundaries_and_must_not_drop_extensions() {
        let native = json!({"type":"message","role":"assistant","id":"msg_x",
            "content":[{"type":"output_text","text":"你好"},{"type":"output_text","text":"!","logprobs":[]}],
            (METADATA):{"content_item_kinds":["note","unknown"],"extra":"private"}});
        let shape = OutputShape::read(&native);
        for case in ["exact", "changed", "utf8", "annotations", "extra", "kinds"] {
            let mut item = native.clone();
            item[METADATA]["content_item_kinds"] = json!(["note"]);
            item["content"] = json!([{"type":"output_text","text":"你好!","annotations":[]}]);
            let part = &mut item["content"][0];
            match case {
                "changed" => part["text"] = json!("您好!"),
                "utf8" => part["text"] = json!("a你好"),
                "annotations" => part["annotations"] = json!([{"id":"citation"}]),
                "extra" => part["extra"] = json!(true),
                "kinds" => item[METADATA]["content_item_kinds"] = json!(["other"]),
                _ => (),
            }
            let mut projected = Cow::Borrowed(&item);
            shape.restore(&mut projected);
            match case {
                "exact" => assert_eq!(projected.as_ref(), &native),
                "kinds" => assert_eq!(projected[METADATA], item[METADATA]),
                _ => assert_eq!(projected.as_ref(), &item, "{case}"),
            }
        }
    }

    #[test]
    fn only_a_verified_live_result_can_replace_a_generated_client_id() {
        let native = format!("fco_{}", Uuid::new_v4());
        let client = format!("fco_{}", Uuid::new_v4());
        let mut item = json!({"type":"function_call_output","call_id":"pair","id":native,
            "output":"done",(METADATA):{"turn_id":TURN,"create_time":9}});
        let mut step = WireStep::default();
        step.observe(RAW, &json!({"turnId":TURN,"item":item}), TURN, false, true);
        let mut wire = WirePrefix::default();
        wire.extend(vec![], step, 2, true);
        let original = item.clone();
        item["id"] = json!(client);
        item[METADATA] = json!({"turn_id":Uuid::new_v4(),"create_time":3});
        for case in [
            "verified",
            "foreign",
            "opaque",
            "collision",
            "duplicate",
            "pending",
            "injected",
        ] {
            let mut facts = wire.clone();
            let mut history = vec![
                item.clone(),
                json!({"type":"message"}),
                json!({"type":"compaction_trigger"}),
            ];
            match case {
                "foreign" => history[0]["id"] = json!("fco_external"),
                "opaque" => history[0][METADATA]["executed_tool_calls"] = json!([]),
                "collision" => history[1]["id"] = json!(native),
                "duplicate" => history[1]["id"] = json!(client),
                "injected" => {
                    facts = WirePrefix::default();
                    facts.extend(
                        vec![ItemId::read(&original).unwrap()],
                        WireStep::default(),
                        0,
                        true,
                    );
                }
                _ => {}
            }
            let mut input = history.iter().map(Cow::Borrowed).collect();
            hint(facts, if case == "pending" { 0 } else { 2 })
                .align_prefix(&history, &mut input, 0);
            assert_eq!(
                input[0].as_ref(),
                if case == "verified" {
                    &original
                } else {
                    &history[0]
                },
                "{case}"
            );
            assert_ne!(history[0]["id"], native);
        }
    }

    #[test]
    fn pre_user_reset_needs_a_single_verified_echo_and_a_valid_offset() {
        for case in [
            "ok",
            "unconfirmed",
            "repeat",
            "wrong_turn",
            "spoof",
            "no_user",
        ] {
            let mut step = WireStep::default();
            let mut event = reset(1);
            if case == "wrong_turn" {
                event["turnId"] = json!("foreign");
            }
            if case == "spoof" {
                event["item"][METADATA]["content_item_metadata"] = json!([]);
            }
            assert_eq!(
                step.before_user_echo(RAW, &event, TURN),
                !matches!(case, "wrong_turn" | "spoof")
            );
            if case == "repeat" {
                step.before_user_echo(RAW, &reset(2), TURN);
            }
            if case != "unconfirmed" {
                step.confirm_user_echo();
            }
            let mut prefix = WirePrefix::default();
            prefix.extend(vec![], step, if case == "no_user" { 0 } else { 3 }, true);
            if case == "ok" {
                assert_eq!(prefix.resets[0].0, 2);
            } else {
                assert!(prefix.resets.is_empty(), "{case}");
            }
        }
    }

    #[test]
    fn reset_requires_unique_native_provenance_before_output_after_confirmed_input() {
        for case in [
            "echo",
            "pending",
            "wrong_turn",
            "spoof",
            "additional",
            "repeat",
            "late",
            "other_role",
        ] {
            let mut event = reset(1);
            let mut step = WireStep::default();
            match case {
                "wrong_turn" => event["item"][METADATA]["turn_id"] = json!("wrong"),
                "spoof" => {
                    event["item"][METADATA]["content_item_metadata"][0]["provenance"]["hook"] =
                        json!(true)
                }
                "additional" => event["item"]["extra"] = json!(true),
                "repeat" => step.observe(RAW, &reset(2), TURN, true, false),
                "late" => step.observe("item/started", &json!({}), TURN, true, false),
                "other_role" => event["item"]["role"] = json!("user"),
                _ => {}
            }
            step.observe(RAW, &event, TURN, case != "pending", case == "echo");
            let mut wire = WirePrefix::default();
            wire.extend(vec![], step, 1, true);
            assert!(wire.resets.is_empty(), "{case}");
        }
    }

    #[test]
    fn restores_native_prefix_across_catalogs_without_modifying_pending_result_or_ledger() {
        let catalog = json!({"type":"additional_tools","role":"developer","id":"at_native"});
        let result = json!({"type":"function_call_output","call_id":"one","id":"fco_one",
            (METADATA):{"turn_id":TURN,"create_time":13.5}});
        let history = json!([catalog, {"type":"message","role":"user"}, {"type":"function_call","call_id":"one"},
            catalog, {"type":"function_call_output","call_id":"one",(METADATA):{"turn_id":"client","create_time":1}},
            {"type":"function_call","call_id":"two"}, {"type":"function_call_output","call_id":"two"},
            {"type":"compaction_trigger"}]);
        let history = history.as_array().unwrap();
        for openai in [true, false] {
            let mut first = WireStep::default();
            first.observe(RAW, &reset(1), TURN, true, false);
            first.observe(RAW, &json!({"turnId":TURN,"item":{"type":"function_call","call_id":"one","id":"fc_one"}}), TURN, true, false);
            let mut wire = WirePrefix::default();
            wire.extend(vec![ItemId::read(&catalog).unwrap()], first, 2, openai);
            let mut second = WireStep::default();
            second.observe(
                RAW,
                &json!({"turnId":TURN,"item":result}),
                TURN,
                false,
                true,
            );
            second.observe(RAW, &reset(2), TURN, true, false);
            // Even an ID matching the incoming pending result must not touch it.
            let pending = ItemId::read(
                &json!({"type":"function_call_output","call_id":"two","id":"fco_two"}),
            )
            .unwrap();
            wire.extend(vec![pending], second, 5, openai);
            let mut input = vec![
                Cow::Owned(json!({"type":"additional_tools","role":"developer","id":"at_client"})),
                Cow::Owned(json!({"type":"message","role":"developer"})),
            ];
            input.extend([1, 2, 4, 5, 6, 7].map(|i| Cow::Borrowed(&history[i])));
            assert_eq!(hint(wire, 6).align_prefix(history, &mut input, 0), (3, 2));
            assert_eq!(input[0]["id"], "at_native");
            assert_eq!(input[3]["id"], reset(1)["item"]["id"]);
            assert_eq!(input[4]["id"], "fc_one");
            assert_eq!(input[5]["id"], "fco_one");
            assert_eq!(input[6]["id"], reset(2)["item"]["id"]);
            assert_eq!(input[6].get(METADATA).is_some(), openai);
            assert_eq!(
                input[5][METADATA],
                if openai { &result } else { &history[4] }[METADATA]
            );
            assert_eq!(input[8].as_ref(), &history[6]);
            assert_eq!(input[9]["type"], "compaction_trigger");
            assert!(history[4]["id"].is_null());
            assert_eq!(history[4][METADATA]["turn_id"], "client");
        }
    }

    #[test]
    fn skips_ambiguous_or_conflicting_ids_and_preserves_opaque_metadata() {
        let mut step = WireStep::default();
        for call in ["dup", "dup", "taken", "user", "opaque"] {
            step.observe(RAW, &json!({"turnId":TURN,"item":{"type":"function_call_output",
                "id":format!("fco_{call}"),"call_id":call, (METADATA):{"turn_id":TURN,"create_time":2}}}), TURN, true, true);
        }
        let mut wire = WirePrefix::default();
        wire.extend(vec![], step, 4, true);
        let history = json!([{"type":"function_call_output","call_id":"dup"},
            {"type":"function_call_output","call_id":"taken"},
            {"type":"function_call_output","call_id":"user","id":"fco_taken"},
            {"type":"function_call_output","call_id":"opaque", (METADATA):{"executed_tool_calls":["tool"]}},
            {"type":"compaction_trigger"}]);
        let history = history.as_array().unwrap();
        let mut input = history.iter().map(Cow::Borrowed).collect();
        assert_eq!(hint(wire, 4).align_prefix(history, &mut input, 0), (1, 0));
        for i in 0..3 {
            assert_eq!(input[i].as_ref(), &history[i]);
        }
        assert_eq!(input[3]["id"], "fco_opaque");
        assert_eq!(input[3][METADATA], history[3][METADATA]);
    }
}
