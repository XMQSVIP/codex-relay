//! ModelTrace v6. Each run pins one immutable bundle for all questions and scoring.
use crate::error::{Error, Result};
use base64::{Engine, engine::general_purpose::STANDARD};
use rquickjs::{Context, Function, Runtime};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    sync::{Arc, LazyLock},
    time::{Duration, Instant},
};
use uuid::Uuid;

pub(crate) mod update;
mod worker;
pub use worker::run_worker;

#[derive(Serialize, Deserialize)]
pub(crate) struct Sources {
    revision: String,
    core: String,
    challenges: String,
    bank: String,
}

pub(crate) struct Bundle {
    sources: Sources,
    pub models: Vec<String>,
    pub built_at: i64,
}

pub(crate) static BUILTIN: LazyLock<Arc<Bundle>> = LazyLock::new(|| {
    Bundle::parse(Sources {
        revision: include_str!("../modeltrace/revision").trim().into(),
        core: include_str!("../modeltrace/fingerprint-core.js").into(),
        challenges: include_str!("../modeltrace/challenge-browser.js").into(),
        bank: include_str!("../modeltrace/gpt_bank.json").into(),
    })
    .expect("bundled ModelTrace bank")
});

fn incompatible() -> Error {
    Error::new(
        "MODEL_TRACE_INCOMPATIBLE",
        "ModelTrace 版本、出题或样本验证不兼容。",
    )
}
fn engine_error() -> Error {
    Error::new("MODEL_TRACE_ENGINE", "本地模型指纹计算失败或超时。")
}
fn valid_id(id: &str) -> bool {
    id.len() == 40
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl Bundle {
    pub(crate) fn revision(&self) -> &str {
        &self.sources.revision
    }

    fn parse(sources: Sources) -> Result<Arc<Self>> {
        #[derive(Deserialize)]
        struct Bank {
            schema: String,
            built_at: String,
            method: Method,
            recommended_queries: usize,
            minimum_valid_numbers: usize,
            models: Vec<Model>,
            v6_portable: std::collections::HashMap<String, serde::de::IgnoredAny>,
        }
        #[derive(Deserialize)]
        struct Method {
            range: [usize; 2],
        }
        #[derive(Deserialize)]
        struct Model {
            id: String,
        }
        let bank: Bank = serde_json::from_str(&sources.bank).map_err(|_| incompatible())?;
        let models: Vec<_> = bank.models.into_iter().map(|m| m.id).collect();
        if !valid_id(&sources.revision)
            || !update::valid_sizes(&sources)
            || bank.schema != "absolute-dominance-v6-bank"
            || bank.method.range != [1, 355]
            || bank.recommended_queries != 3
            || bank.minimum_valid_numbers != 80
            || bank.v6_portable.is_empty()
            || !(2..=128).contains(&models.len())
            || models.iter().collect::<HashSet<_>>().len() != models.len()
            || !models.iter().any(|m| m == "gpt-5.4")
            || !models.contains(&crate::operations::model_trace::Schedule::default().model)
            || !models.iter().all(|m| {
                m.starts_with("gpt-")
                    && (5..=124).contains(&m.len())
                    && m.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
            })
            || !sources.core.contains("export function parseNumbers(")
            || !sources
                .core
                .contains("export function analyzeGlobalOutputs(")
            || !sources
                .challenges
                .contains("export function generateChallenges(")
        {
            return Err(incompatible());
        }
        Ok(Arc::new(Self {
            sources,
            models,
            built_at: chrono::DateTime::parse_from_rfc3339(&bank.built_at)
                .map_err(|_| incompatible())?
                .timestamp_millis(),
        }))
    }

    fn validate_score(&self, score: Score) -> Result<Score> {
        if score.valid > 3
            || score
                .accepted
                .as_ref()
                .is_some_and(|m| score.valid != 3 || !self.models.contains(m))
            || ![
                score.probability,
                score.target_probability,
                score.unknown_probability,
            ]
            .iter()
            .all(|p| (0.0..=1.0).contains(p))
        {
            return Err(incompatible());
        }
        Ok(score)
    }
}

fn validate_questions(questions: [Challenge; 3]) -> Result<[Challenge; 3]> {
    let mut counts = HashSet::new();
    if !questions.iter().all(|q| {
        (308..=342).contains(&q.expected_count)
            && counts.insert(q.expected_count)
            && q.prompt.len() <= 4096
            && q.prompt.contains("355")
            && q.prompt.contains(&q.expected_count.to_string())
            && !q.prompt.contains('\0')
    }) {
        return Err(incompatible());
    }
    Ok(questions)
}
#[derive(Serialize, Deserialize)]
pub(crate) struct Challenge {
    pub prompt: String,
    pub expected_count: usize,
}
#[derive(Serialize, Deserialize)]
pub(crate) struct Answer {
    pub text: String,
    pub expected_count: usize,
}
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Score {
    pub accepted: Option<String>,
    pub probability: f64,
    pub target_probability: f64,
    pub unknown_probability: f64,
    pub valid: usize,
}

// Fresh contexts have no loader, filesystem, process, network or account credentials.
fn evaluate(work: impl FnOnce(rquickjs::Ctx<'_>) -> rquickjs::Result<String>) -> Result<String> {
    let error = |_| engine_error();
    let runtime = Runtime::new().map_err(error)?;
    runtime.set_memory_limit(128 * 1024 * 1024);
    let deadline = Instant::now() + Duration::from_secs(30);
    runtime.set_interrupt_handler(Some(Box::new(move || Instant::now() >= deadline)));
    let context = Context::full(&runtime).map_err(error)?;
    let output = context.with(work).map_err(error)?;
    if output.len() > 32 * 1024 {
        return Err(incompatible());
    }
    Ok(output)
}

fn challenges(sources: &Sources) -> Result<[Challenge; 3]> {
    let raw: String = evaluate(|ctx| {
        ctx.globals().set(
            "uuid",
            Function::new(ctx.clone(), || Uuid::new_v4().to_string())?,
        )?;
        ctx.globals().set(
            "draw",
            Function::new(ctx.clone(), || Uuid::new_v4().as_fields().0)?,
        )?;
        ctx.eval::<(), _>(
            "const crypto = {randomUUID: uuid, getRandomValues(a) { a[0] = draw(); return a; }};",
        )?;
        ctx.eval::<(), _>(sources.challenges.replace("export ", ""))?;
        ctx.eval("JSON.stringify(generateChallenges(3))")
    })?;
    validate_questions(serde_json::from_str(&raw)?)
}

fn score(sources: &Sources, model: &str, answers: &[Answer]) -> Result<Score> {
    let input = serde_json::to_string(answers)?;
    let raw: String = evaluate(|ctx| {
        let globals = ctx.globals();
        globals.set(
            "atob",
            Function::new(ctx.clone(), |s: String| {
                STANDARD
                    .decode(s)
                    .unwrap_or_default()
                    .into_iter()
                    .map(char::from)
                    .collect::<String>()
            })?,
        )?;
        globals.set("bankJson", sources.bank.as_str())?;
        globals.set("answersJson", input)?;
        globals.set("target", model)?;
        ctx.eval::<(), _>(sources.core.replace("export ", ""))?;
        ctx.eval(r#"
            const answers = JSON.parse(answersJson);
            const valid = answers.filter(a => parseNumbers(a.text).length >= Math.max(80, Math.ceil(a.expected_count * 0.55))).length;
            if (valid !== 3) {
                JSON.stringify({accepted:null, probability:0, targetProbability:0, unknownProbability:1, valid});
            } else {
                const bank = JSON.parse(bankJson);
                const r = analyzeGlobalOutputs(answers, bank);
                if (r.used_outputs !== 3 || !bank.models.every(m => r.results.some(row => row.model === m.id && Number.isFinite(row.probability) && row.probability >= 0 && row.probability <= 1))) throw Error();
                JSON.stringify({accepted:r.decision === 'accept' && r.used_outputs === 3 ? r.accepted_model : null,
                    probability:r.probability, targetProbability:r.results.find(m => m.model === target).probability,
                    unknownProbability:r.unknown_probability, valid:r.used_outputs});
            }
        "#)
    })?;
    Ok(serde_json::from_str(&raw)?)
}

fn verify_samples(bundle: &Bundle) -> Result<()> {
    challenges(&bundle.sources)?;
    let mut answers: Vec<Answer> =
        serde_json::from_str(include_str!("../modeltrace/reference.json"))?;
    let classify =
        |samples: &[Answer]| bundle.validate_score(score(&bundle.sources, "gpt-5.4", samples)?);
    let result = classify(&answers)?;
    if result.accepted.as_deref() != Some("gpt-5.4")
        || result.probability != result.target_probability
        || result.probability <= 0.90
    {
        return Err(incompatible());
    }
    answers[1].text = "refused".into();
    let partial = classify(&answers)?;
    if partial.valid != 2 || partial.accepted.is_some() {
        return Err(incompatible());
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn model_trace_reference_and_invalid_answers() {
    verify_samples(&BUILTIN).unwrap();
}
