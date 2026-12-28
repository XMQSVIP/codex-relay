use super::Request;
use crate::{
    error::{Error, Result},
    rpc::Rpc,
};
use serde_json::{Value, json};

// Use the live worker's catalog before turn/start or any pending tool reply.
// All checks share the same bounded lookup. Ordinary requests need no RPC.
pub(super) async fn verify(rpc: &Rpc, request: &Request, history: &[Value]) -> Result<()> {
    let ultrafast = request.service_tier.as_deref() == Some("ultrafast");
    let extension = request.reasoning["effort"]
        .as_str()
        .filter(|value| !super::standard_effort(value));
    let audio = crate::media::history_has(history, "input_audio");
    if !ultrafast && extension.is_none() && !audio {
        return Ok(());
    }
    verify_model(rpc, &request.model, ultrafast, extension, audio, false).await
}

pub(crate) async fn verify_audio(rpc: &Rpc, model: &str) -> Result<()> {
    verify_model(rpc, model, false, None, true, false).await
}

pub(crate) async fn verify_model(
    rpc: &Rpc,
    requested: &str,
    ultrafast: bool,
    extension: Option<&str>,
    audio: bool,
    image: bool,
) -> Result<()> {
    let audio_error =
        || super::invalid("当前原生模型目录未声明音频输入能力，请选择支持音频的模型。");
    let image_error = || super::invalid("当前原生模型目录未声明图片输入能力。");
    let effort_error = || {
        Error::new(
            "REASONING_EFFORT_UNAVAILABLE",
            "当前原生模型目录未声明所选推理强度，请刷新账户模型目录或选择其他推理强度。",
        )
    };
    let tier_error = || {
        Error::new(
            "SERVICE_TIER_UNAVAILABLE",
            "当前原生模型目录未声明 Ultrafast；请刷新账户模型目录并确认模型与账户权限，或选择其他服务等级。",
        )
    };
    let unavailable = || {
        if audio {
            audio_error()
        } else if image {
            image_error()
        } else if ultrafast {
            tier_error()
        } else {
            effort_error()
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let mut cursor = Value::Null;
        for _ in 0..16 {
            let page = rpc
                .request(
                    "model/list",
                    json!({"limit":100,"includeHidden":true,"cursor":cursor}),
                )
                .await?;
            let models = page["data"].as_array().ok_or_else(unavailable)?;
            if let Some(model) = models
                .iter()
                .find(|model| model["model"] == requested || model["id"] == requested)
            {
                // Unsupported workers can replace audio with an omission notice
                // and return success. Never submit a partially stripped turn.
                if audio
                    && !model["inputModalities"]
                        .as_array()
                        .is_some_and(|a| a.iter().any(|m| m == "audio"))
                {
                    return Err(audio_error());
                }
                if image
                    && !model["inputModalities"]
                        .as_array()
                        .is_some_and(|a| a.iter().any(|m| m == "image"))
                {
                    return Err(image_error());
                }
                if let Some(effort) = extension
                    && !model["supportedReasoningEfforts"]
                        .as_array()
                        .is_some_and(|efforts| {
                            efforts.iter().any(|v| {
                                super::effort_id(&v["reasoningEffort"]).as_deref() == Some(effort)
                            })
                        })
                {
                    return Err(effort_error());
                }
                if ultrafast
                    && !model["serviceTiers"]
                        .as_array()
                        .is_some_and(|tiers| tiers.iter().any(|tier| tier["id"] == "ultrafast"))
                {
                    return Err(tier_error());
                }
                return Ok(());
            }
            let next = page["nextCursor"].clone();
            if next.is_null() || next == cursor {
                break;
            }
            cursor = next;
        }
        Err(unavailable())
    })
    .await
    .map_err(|_| {
        Error::new(
            if audio || image {
                "CAPABILITY_TIMEOUT"
            } else if ultrafast {
                "SERVICE_TIER_UNAVAILABLE"
            } else {
                "REASONING_EFFORT_UNAVAILABLE"
            },
            "读取原生模型目录超时，未发送模型请求。",
        )
    })?
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    #[tokio::test]
    async fn audio_in_prior_tool_history_requires_the_selected_model_to_support_it() {
        for modalities in [
            json!(["text", "image"]),
            Value::Null,
            json!(["text", "audio"]),
        ] {
            let (client, server) = tokio::io::duplex(8192);
            let (r, w) = tokio::io::split(client);
            let rpc = Rpc::from_io(r, w);
            let reply = async {
                let (r, mut w) = tokio::io::split(server);
                let mut lines = BufReader::new(r).lines();
                let frame: Value =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                assert_eq!(frame["method"], "model/list");
                let result = json!({"data":[{"model":"other","inputModalities":["audio"]},
                    {"model":"m","inputModalities":modalities,"serviceTiers":[{"id":"ultrafast"}]}]});
                w.write_all(format!("{}\n", json!({"id":frame["id"],"result":result})).as_bytes())
                    .await
                    .unwrap();
            };
            let req =
                Request::parse(json!({"model":"m","input":"continue","service_tier":"ultrafast"}))
                    .unwrap();
            let history =
                [json!({"type":"function_call_output","output":[{"type":"input_audio"}]})];
            let (check, ()) = tokio::join!(verify(&rpc, &req, &history), reply);
            if modalities == json!(["text", "audio"]) {
                check.unwrap();
            } else {
                let err = check.unwrap_err();
                assert_eq!(err.code, "INVALID_INPUT");
                assert!(err.message.contains("音频"));
            }
        }
    }

    #[tokio::test]
    async fn cancelling_catalog_discovery_never_starts_a_native_turn() {
        let (client, server) = tokio::io::duplex(8192);
        let (r, w) = tokio::io::split(client);
        let rpc = Rpc::from_io(r, w);
        let cancel = tokio_util::sync::CancellationToken::new();
        let server_cancel = cancel.clone();
        let observe = async move {
            let (r, _w) = tokio::io::split(server);
            let mut lines = BufReader::new(r).lines();
            let frame: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(frame["method"], "model/list");
            server_cancel.cancel();
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(50), lines.next_line())
                    .await
                    .is_err()
            );
        };
        let request =
            Request::parse(json!({"model":"m","input":"hi","service_tier":"ultrafast"})).unwrap();
        let provider = crate::provider::Provider {
            execution: Default::default(),
            id: "fixture".into(),
            model: "m".into(),
            base_url: "http://127.0.0.1:9/v1".into(),
            auth: "none".into(),
            forward_headers: vec![],
            required_headers: vec![],
            mcp_servers: vec![],
        };
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let (result, ()) = tokio::join!(
            super::super::run(
                &rpc,
                &provider,
                std::path::Path::new("."),
                &request,
                &request.input,
                tx,
                cancel
            ),
            observe
        );
        assert_eq!(result.unwrap_err().code, "REQUEST_CANCELLED");
    }

    #[tokio::test]
    async fn extensions_check_the_effective_effort_and_tier_on_the_same_model() {
        for (requested, effort, tier, expected) in [
            ("persistent", "persistent", "ultrafast", None),
            (
                "persistent",
                "high",
                "ultrafast",
                Some("REASONING_EFFORT_UNAVAILABLE"),
            ),
            (
                "persistent",
                "persistent",
                "priority",
                Some("SERVICE_TIER_UNAVAILABLE"),
            ),
            ("deep-v2", "deep-v2", "ultrafast", None),
            ("2048", "2048", "ultrafast", None),
            (
                "2048",
                "1024",
                "ultrafast",
                Some("REASONING_EFFORT_UNAVAILABLE"),
            ),
            (
                "invalid",
                "high",
                "ultrafast",
                Some("REASONING_EFFORT_UNAVAILABLE"),
            ),
        ] {
            let (client, server) = tokio::io::duplex(8192);
            let (r, w) = tokio::io::split(client);
            let rpc = Rpc::from_io(r, w);
            let task = tokio::spawn(async move {
                let (r, mut w) = tokio::io::split(server);
                let line = BufReader::new(r)
                    .lines()
                    .next_line()
                    .await
                    .unwrap()
                    .unwrap();
                let frame: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(frame["method"], "model/list");
                let result = json!({"data":[
                    {"model":"other","supportedReasoningEfforts":[{"reasoningEffort":requested}]},
                    {"model":"gpt-6.3-astra","supportedReasoningEfforts":[{"reasoningEffort":effort}],"serviceTiers":[{"id":tier}]}
                ]});
                w.write_all(format!("{}\n", json!({"id":frame["id"],"result":result})).as_bytes())
                    .await
                    .unwrap();
            });
            let input = if requested == "2048" {
                json!(2048)
            } else {
                json!(requested)
            };
            let request = Request::parse(json!({"model":"gpt-6.3-astra","service_tier":"ultrafast",
                "reasoning":{"context":"all_turns","effort":"low"},"input":[{"role":"user","content":"hi"},
                    {"type":"configuration_update","reasoning":{"effort":input}}]})).unwrap();
            let effective = request.with_history(&request.input).unwrap();
            let mut turn = json!({});
            effective.apply_turn(&mut turn);
            assert_eq!(turn["effort"], requested);
            assert_eq!(
                verify(&rpc, &effective, &effective.input)
                    .await
                    .err()
                    .map(|e| e.code)
                    .as_deref(),
                expected
            );
            task.await.unwrap();
        }
    }

    #[tokio::test]
    async fn ultrafast_requires_the_requested_model_to_advertise_it() {
        for advertised in [true, false] {
            let (client, server) = tokio::io::duplex(8192);
            let (r, w) = tokio::io::split(client);
            let rpc = Rpc::from_io(r, w);
            let task = tokio::spawn(async move {
                let (r, mut w) = tokio::io::split(server);
                let mut lines = BufReader::new(r).lines();
                for page in 0..2 {
                    let frame: Value =
                        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                    assert_eq!(frame["method"], "model/list");
                    assert_eq!(
                        frame["params"]["cursor"],
                        if page == 0 {
                            Value::Null
                        } else {
                            json!("next")
                        }
                    );
                    let result = if page == 0 {
                        json!({"data":[{"model":"other","serviceTiers":[{"id":"ultrafast"}]}],"nextCursor":"next"})
                    } else {
                        json!({"data":[{"model":"m","serviceTiers":[{"id":if advertised {"ultrafast"} else {"priority"}}]}],"nextCursor":null})
                    };
                    w.write_all(
                        format!("{}\n", json!({"id":frame["id"],"result":result})).as_bytes(),
                    )
                    .await
                    .unwrap();
                }
            });
            let request =
                Request::parse(json!({"model":"m","input":"hi","service_tier":"ultrafast"}))
                    .unwrap();
            let result = verify(&rpc, &request, &request.input).await;
            if advertised {
                result.unwrap();
            } else {
                assert_eq!(result.unwrap_err().code, "SERVICE_TIER_UNAVAILABLE");
            }
            task.await.unwrap();
        }
    }
}
