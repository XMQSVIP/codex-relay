//! Only client-owned dynamic tools and explicit user questions can be answered.
//! File, command, permission and MCP approvals remain disabled on the relay.
use super::{Feature, invalid, validate_reply};
use crate::error::Result;
use serde_json::Value;
use std::collections::HashSet;

pub(super) enum Callback {
    Tool,
    Questions(HashSet<String>),
}
impl Callback {
    pub(super) fn questions(params: &Value) -> Result<Self> {
        let questions = params["questions"]
            .as_array()
            .filter(|q| !q.is_empty() && q.len() <= 128)
            .ok_or_else(invalid)?;
        let mut ids = HashSet::new();
        for item in questions {
            let id = item["id"]
                .as_str()
                .filter(|id| !id.is_empty() && id.len() <= 256)
                .ok_or_else(invalid)?;
            if !ids.insert(id.to_owned()) {
                return Err(invalid());
            }
        }
        Ok(Self::Questions(ids))
    }

    pub(super) fn validate(&self, result: &Value, features: &[Feature]) -> Result<()> {
        match self {
            Self::Tool => validate_reply(result, features),
            Self::Questions(ids) => {
                let answers = result["answers"].as_object().ok_or_else(invalid)?;
                if result.as_object().is_none_or(|m| m.len() != 1)
                    || !answers.iter().all(|(key, value)| {
                        ids.contains(key)
                            && value.as_object().is_some_and(|m| m.len() == 1)
                            && value["answers"]
                                .as_array()
                                .is_some_and(|values| values.iter().all(Value::is_string))
                    })
                {
                    return Err(invalid());
                }
                crate::media::budget(result, 1024 * 1024)?;
                Ok(())
            }
        }
    }
}
