use super::{Feature, invalid};
use crate::{error::Result, rpc::Rpc};
use serde_json::Value;

pub(super) fn fields(params: &Value, allowed: &[&str]) -> Result<()> {
    if !params.as_object().is_some_and(|m| {
        m.keys()
            .all(|k| k == "threadId" || allowed.contains(&k.as_str()))
    }) {
        return Err(invalid());
    }
    Ok(())
}
pub(super) async fn settings(
    rpc: &Rpc,
    p: &Value,
    model: &str,
    features: &[Feature],
    switching: bool,
) -> Result<()> {
    if !p["effort"].is_null()
        && !p["effort"]
            .as_str()
            .is_some_and(crate::responses::valid_effort)
        || !p["summary"].is_null()
            && !matches!(
                p["summary"].as_str(),
                Some("auto" | "concise" | "detailed" | "none")
            )
        || !p["outputSchema"].is_null() && !p["outputSchema"].is_object()
        || !p["model"].is_null() && !p["model"].is_string()
    {
        return Err(invalid());
    }
    let mut fast = false;
    for key in ["serviceTier", "serviceTierForTurn"] {
        if p[key].is_null() {
            continue;
        }
        match p[key].as_str() {
            Some("ultrafast") => fast = true,
            Some("priority" | "default" | "flex" | "auto") => {}
            _ => return Err(invalid()),
        }
    }
    let extended = p["effort"]
        .as_str()
        .filter(|v| !crate::responses::standard_effort(v));
    if switching || extended.is_some() || fast {
        crate::responses::verify_model(
            rpc,
            model,
            fast,
            extended,
            switching && features.contains(&Feature::AudioInput),
            switching && features.contains(&Feature::ImageInput),
        )
        .await?;
    }
    Ok(())
}

pub(super) fn tool_output(tool: &Value, features: &[Feature]) -> Result<()> {
    if !tool.as_object().is_some_and(|o| {
        o.keys()
            .all(|k| matches!(k.as_str(), "name" | "namespace" | "output" | "retain"))
    }) || !tool["name"]
        .as_str()
        .is_some_and(|s| !s.trim().is_empty() && s.len() <= 256)
        || !tool["namespace"].is_null() && !tool["namespace"].is_string()
        || tool.get("retain").is_some_and(|v| !v.is_boolean())
    {
        return Err(invalid());
    }
    let output = &tool["output"];
    crate::responses::tool_output(output)?;
    for part in output.as_array().into_iter().flatten() {
        if part["type"] == "input_audio" && !features.contains(&Feature::AudioInput)
            || part["type"] == "input_image" && !features.contains(&Feature::ImageInput)
        {
            return Err(invalid());
        }
    }
    crate::media::budget(tool, crate::media::BODY_LIMIT)?;
    Ok(())
}
