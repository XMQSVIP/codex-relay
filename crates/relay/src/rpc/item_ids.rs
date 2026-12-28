//! Small identifiers and native stamps from history echoes. No payloads, tool arguments,
//! caller correlation IDs or arbitrary metadata are retained.
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{borrow::Cow, collections::BTreeMap};

pub(crate) const MAX_IDS: usize = 1024;

const META: &str = "internal_chat_message_metadata_passthrough";

// The desktop's replacement window can omit creation times on regenerated
// context and the synthetic turn on the summary. Request only those missing
// fields, by the item's existing identity, before sending thread/inject_items.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Stamp {
    Pending,
    Created(serde_json::Number),
    Compacted(u64),
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct InjectionStamps(BTreeMap<[u8; 32], Stamp>);

impl InjectionStamps {
    fn key(item: &Value) -> Option<[u8; 32]> {
        let id = item["id"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 128)?;
        let mut hash = Sha256::new();
        match item["type"].as_str()? {
            "message" => {
                let role = item["role"]
                    .as_str()
                    .filter(|s| matches!(*s, "developer" | "user"))?;
                let turn = uuid::Uuid::try_parse(item[META]["turn_id"].as_str()?).ok()?;
                hash.update(role);
                hash.update(turn.as_bytes());
            }
            "compaction" => hash.update(b"compaction"),
            _ => return None,
        }
        Some(hash.chain_update(id).finalize().into())
    }

    pub(crate) fn missing(items: &[Cow<'_, Value>]) -> Option<Self> {
        if !items.iter().any(|item| item["type"] == "compaction") {
            return None;
        }
        let mut stamps = Self::default();
        for item in items {
            let field = if item["type"] == "compaction" {
                "turn_id"
            } else {
                "create_time"
            };
            if item[META].get(field).is_none()
                && let Some(key) = Self::key(item)
            {
                stamps.0.insert(key, Stamp::Pending);
                if stamps.0.len() == 64 {
                    break;
                }
            }
        }
        (!stamps.0.is_empty()).then_some(stamps)
    }

    pub(super) fn observe(&mut self, item: &Value, turn: &str) {
        let Some(key) = Self::key(item) else { return };
        let Some(stamp) = self.0.get_mut(&key) else {
            return;
        };
        if *stamp != Stamp::Pending {
            // More than one echo for this identity is ambiguous.
            self.0.remove(&key);
        } else if item["type"] == "message" {
            if let Some(time) = item[META]["create_time"].as_number() {
                *stamp = Stamp::Created(time.clone());
            }
        } else if item[META]["turn_id"] == turn
            && let Some(n) = turn
                .strip_prefix("auto-compact-")
                .and_then(|n| n.parse::<u64>().ok())
            && format!("auto-compact-{n}") == turn
        {
            *stamp = Stamp::Compacted(n);
        }
    }

    pub(crate) fn restore(&self, item: &mut Cow<'_, Value>) {
        let Some(stamp) = Self::key(item).and_then(|key| self.0.get(&key)) else {
            return;
        };
        let (field, value) = match stamp {
            Stamp::Pending => return,
            Stamp::Created(time) => ("create_time", Value::Number(time.clone())),
            Stamp::Compacted(n) => ("turn_id", Value::String(format!("auto-compact-{n}"))),
        };
        if item
            .get(META)
            .is_none_or(|meta| meta.is_object() && meta.get(field).is_none())
        {
            item.to_mut()[META][field] = value;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ItemKey {
    Catalog,
    Call([u8; 32]),
    Result([u8; 32]),
}

impl ItemKey {
    pub(crate) fn of(item: &Value) -> Option<Self> {
        let call = || {
            let id = item["call_id"]
                .as_str()
                .filter(|id| !id.is_empty() && id.len() <= 256)?;
            Some(<[u8; 32]>::from(Sha256::digest(id.as_bytes())))
        };
        match item["type"].as_str()? {
            "additional_tools" if item["role"] == "developer" => Some(Self::Catalog),
            "function_call" => Some(Self::Call(call()?)),
            "function_call_output" if item["name"].is_null() => Some(Self::Result(call()?)),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ItemId {
    pub key: ItemKey,
    pub id: Box<str>,
}

impl ItemId {
    pub(crate) fn read(item: &Value) -> Option<Self> {
        let id = item["id"].as_str().filter(|s| s.len() <= 128)?;
        let key = ItemKey::of(item)?;
        let suffix = id.strip_prefix(match key {
            ItemKey::Catalog => "at_",
            ItemKey::Call(_) => "fc_",
            ItemKey::Result(_) => "fco_",
        })?;
        if suffix.is_empty()
            || !suffix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return None;
        }
        Some(Self { key, id: id.into() })
    }
}
