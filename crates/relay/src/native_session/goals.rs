//! Client-driven goals never start new work on their own. Count only actual
//! usage notifications, and apply the objective at the user's next submission.
use super::invalid;
use crate::error::Result;
use serde_json::{Value, json};
use std::{collections::HashMap, time::Instant};

#[derive(Default)]
pub(super) struct Goals {
    by_thread: HashMap<String, Value>,
    running: Option<(Instant, u64)>,
    totals: HashMap<String, u64>,
}
impl Goals {
    pub(super) fn edit(&mut self, method: &str, thread: &str, p: &Value) -> Result<Value> {
        match method {
            "thread/goal/get" => Ok(json!({"goal":self.by_thread.get(thread)})),
            "thread/goal/clear" => Ok(json!({"cleared":self.by_thread.remove(thread).is_some()})),
            "thread/goal/set" => {
                let now = crate::now_ms() / 1000;
                let mut goal=self.by_thread.get(thread).cloned().unwrap_or_else(||json!({"threadId":thread,"status":"active","tokenBudget":null,"tokensUsed":0,"timeUsedSeconds":0,"createdAt":now}));
                if let Some(objective) = p["objective"].as_str() {
                    if objective.trim().is_empty() || objective.len() > 16384 {
                        return Err(invalid());
                    }
                    if goal["objective"] != objective {
                        goal["tokensUsed"] = json!(0);
                        goal["timeUsedSeconds"] = json!(0);
                        goal["status"] = json!("active");
                    }
                    goal["objective"] = json!(objective);
                }
                if goal["objective"].is_null() {
                    return Err(invalid());
                }
                if !p["status"].is_null() {
                    if !matches!(
                        p["status"].as_str(),
                        Some(
                            "active"
                                | "paused"
                                | "blocked"
                                | "budgetLimited"
                                | "usageLimited"
                                | "complete"
                        )
                    ) {
                        return Err(invalid());
                    }
                    goal["status"] = p["status"].clone();
                }
                if let Some(budget) = p.get("tokenBudget") {
                    if !budget.is_null() && !budget.as_u64().is_some_and(|v| v > 0) {
                        return Err(invalid());
                    }
                    goal["tokenBudget"] = budget.clone();
                }
                goal["updatedAt"] = json!(now);
                self.by_thread.insert(thread.to_owned(), goal.clone());
                Ok(json!({"goal":goal}))
            }
            _ => Err(invalid()),
        }
    }
    pub(super) fn apply(&mut self, thread: &str, p: &mut Value) {
        if let Some(goal) = self
            .by_thread
            .get(thread)
            .filter(|g| g["status"] == "active")
        {
            let objective = goal["objective"].as_str().unwrap();
            p["input"].as_array_mut().unwrap().insert(0,json!({"type":"text","text":format!("当前用户目标：{objective}"),"text_elements":[]}));
            self.running = Some((
                Instant::now(),
                self.totals.get(thread).copied().unwrap_or_default(),
            ));
        }
    }
    pub(super) fn usage(&mut self, thread: &str, total: u64) {
        self.totals.insert(thread.into(), total);
    }
    pub(super) fn finish(&mut self, thread: &str) -> Option<Value> {
        let (at, before) = self.running.take()?;
        let goal = self.by_thread.get_mut(thread)?;
        let used = goal["tokensUsed"].as_u64()?.saturating_add(
            self.totals
                .get(thread)
                .copied()
                .unwrap_or_default()
                .saturating_sub(before),
        );
        goal["tokensUsed"] = json!(used);
        goal["timeUsedSeconds"] = json!(goal["timeUsedSeconds"].as_u64()? + at.elapsed().as_secs());
        goal["updatedAt"] = json!(crate::now_ms() / 1000);
        if goal["tokenBudget"]
            .as_u64()
            .is_some_and(|budget| used >= budget)
        {
            goal["status"] = json!("budgetLimited");
        }
        Some(goal.clone())
    }
}
