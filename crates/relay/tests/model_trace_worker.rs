//! Exercise the packaged CLI subprocess protocol without fetching or probing a model.
use serde_json::{Value, json};
use std::{
    io::Write,
    process::{Command, Stdio},
};

fn sources() -> Value {
    json!({
        "revision":"b".repeat(40),
        "core": include_str!("../modeltrace/fingerprint-core.js"),
        "challenges": include_str!("../modeltrace/challenge-browser.js"),
        "bank": include_str!("../modeltrace/gpt_bank.json"),
    })
}
fn worker(bundle: &Value, task: Value) -> Option<Value> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_codex-relay"))
        .arg("model-trace-worker")
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin
        .write_all(&serde_json::to_vec(&(bundle, task)).unwrap())
        .unwrap();
    drop(stdin);
    let result = child.wait_with_output().unwrap();
    result
        .status
        .success()
        .then(|| serde_json::from_slice(&result.stdout).unwrap())
}

#[test]
fn model_trace_worker_verifies_samples_and_scores_in_fresh_contexts() {
    let mut bundle = sources();
    let script = bundle["challenges"].as_str().unwrap();
    bundle["challenges"] = json!(format!(
        "if (typeof process !== 'undefined' || typeof require !== 'undefined' || typeof fetch !== 'undefined' || typeof answersJson !== 'undefined' || typeof bankJson !== 'undefined') throw Error();\n{script}"
    ));
    assert_eq!(worker(&bundle, json!("Verify")), Some(Value::Null));
    let questions = worker(&bundle, json!("Questions")).unwrap();
    assert_eq!(questions.as_array().unwrap().len(), 3);
    let answers: Value =
        serde_json::from_str(include_str!("../modeltrace/reference.json")).unwrap();
    let result = worker(
        &bundle,
        json!({"Score":{"model":"gpt-5.4","answers":answers}}),
    )
    .unwrap();
    assert_eq!(result["accepted"], "gpt-5.4");
    assert_eq!(result["valid"], 3);
}
#[test]
fn model_trace_worker_rejects_bad_samples_and_invalid_questions() {
    let mut bundle = sources();
    bundle["core"] = json!(
        "export function analyzeGlobalOutputs(){throw Error()} export function parseNumbers(){return []}"
    );
    assert!(worker(&bundle, json!("Verify")).is_none());
    bundle["challenges"] = json!(
        "export function generateChallenges(){return Array(3).fill({prompt:'not a number task',expected_count:100000});}"
    );
    assert!(worker(&bundle, json!("Questions")).is_none());
}
