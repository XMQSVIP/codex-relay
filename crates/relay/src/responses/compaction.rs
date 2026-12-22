//! Bounded native history injection; explicit compaction is handled by authenticated HTTP.
use crate::{error::Result, rpc::Rpc};
use serde_json::{Value, json};
use std::borrow::Cow;

#[derive(Debug, Default)]
pub(super) struct Injection {
    pub batches: usize,
    pub items: usize,
    pub rpc_time: std::time::Duration,
}

async fn inject_batch(
    rpc: &Rpc,
    thread: &str,
    batch: Vec<Cow<'_, Value>>,
    stats: &mut Injection,
) -> Result<()> {
    let start = std::time::Instant::now();
    rpc.inject_items(thread, batch).await?;
    stats.rpc_time += start.elapsed();
    stats.batches += 1;
    Ok(())
}

pub(super) async fn inject(
    rpc: &Rpc,
    thread: &str,
    items: Vec<Cow<'_, Value>>,
) -> Result<Injection> {
    let mut stats = Injection {
        items: items.len(),
        ..Default::default()
    };
    let mut batch = vec![];
    // Native requests use UUID string IDs. Include the exact JSON envelope,
    // escaped thread ID and array separators when choosing each batch.
    let envelope = crate::media::json_size(&json!({
        "id":uuid::Uuid::nil().to_string(),"method":"thread/inject_items",
        "params":{"threadId":thread,"items":[]}
    }))?;
    let mut size = envelope;
    for item in items {
        let bytes = crate::media::json_size(&item)?;
        // The threshold only groups small items. A single large message
        // travels intact on its own line.
        if !batch.is_empty() && size + bytes + 1 > crate::rpc::MAX_BYTES {
            inject_batch(rpc, thread, std::mem::take(&mut batch), &mut stats).await?;
            size = envelope;
        }
        size += bytes + usize::from(!batch.is_empty());
        batch.push(item);
    }
    if !batch.is_empty() {
        inject_batch(rpc, thread, batch, &mut stats).await?;
    }
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    #[tokio::test]
    async fn explicit_compaction_never_creates_a_thread_or_writes_history() {
        for trigger in [false, true] {
            let input = if trigger {
                json!([{"role":"user","content":"PRIVATE_FIXTURE"},{"type":"compaction_trigger"}])
            } else {
                json!("PRIVATE_FIXTURE")
            };
            let mut request =
                crate::responses::Request::parse(json!({"model":"m","input":input})).unwrap();
            request.compact = true;
            let (client, peer) = tokio::io::duplex(4096);
            let (read, write) = tokio::io::split(client);
            let rpc = Rpc::from_io(read, write);
            let directory = tempfile::tempdir().unwrap();
            let provider = crate::provider::Provider {
                execution: crate::provider::Execution::Native,
                id: "p".into(),
                model: "m".into(),
                base_url: "http://127.0.0.1/v1".into(),
                auth: "api-key".into(),
                forward_headers: vec![],
                required_headers: vec![],
                mcp_servers: vec![],
            };
            let (tx, mut rx) = tokio::sync::mpsc::channel(4);
            let error = crate::responses::run(
                &rpc,
                &provider,
                directory.path(),
                &request,
                &request.input,
                tx,
                tokio_util::sync::CancellationToken::new(),
            )
            .await
            .unwrap_err();
            assert_eq!(error.code, "INVALID_INPUT");
            assert_eq!(
                crate::client_api::client_error_payload(&error).0,
                axum::http::StatusCode::BAD_REQUEST
            );
            assert!(rx.recv().await.is_none());
            assert!(
                std::fs::read_dir(directory.path())
                    .unwrap()
                    .next()
                    .is_none()
            );
            let mut lines = BufReader::new(peer).lines();
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(20), lines.next_line())
                    .await
                    .is_err()
            );
            rpc.close();
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ten_inline_images_keep_one_message_between_ordered_history_batches() {
        use base64::{Engine, engine::general_purpose::STANDARD};
        use image::codecs::png::{CompressionType, FilterType, PngEncoder};
        use image::{ExtendedColorType, ImageEncoder};

        // Exceed the former 32 MiB body and 33 MiB line budgets, including
        // one PNG over the former 4 MiB per-image budget.
        let mut parts = Vec::new();
        for index in 0..10 {
            let mut png = Vec::new();
            let width = if index == 0 { 2100 } else { 1650 };
            PngEncoder::new_with_quality(
                &mut png,
                CompressionType::Uncompressed,
                FilterType::NoFilter,
            )
            .write_image(
                &vec![index; width * width],
                width as u32,
                width as u32,
                ExtendedColorType::L8,
            )
            .unwrap();
            parts.push(json!({"type":"input_text","text":format!("image {index}")}));
            parts.push(json!({"type":"input_image","image_url":format!("data:image/png;base64,{}", STANDARD.encode(png)),"detail":"high"}));
        }
        let mut body = json!({"model":"m","input":[
            {"role":"developer","content":"before"},
            {"role":"user","content":[]},
            {"role":"user","content":"after"}
        ]});
        body["input"][1]["content"] = Value::Array(parts);
        let request = crate::responses::Request::parse(body).unwrap();
        assert!(crate::media::history_has(&request.input, "input_image"));
        let items = request.native_input(&request.input, None);
        assert!(matches!(items[1], Cow::Borrowed(_)));
        let expected_items: Vec<_> = request
            .input
            .iter()
            .map(|item| crate::profiles::warm::digest(item).unwrap())
            .collect();
        let (client, peer) = tokio::io::duplex(65536);
        let (read, write) = tokio::io::split(client);
        let rpc = Rpc::from_io(read, write);
        let mut notifications = rpc.subscribe_thread("thread");
        let receiver = tokio::spawn(async move {
            let (read, mut write) = tokio::io::split(peer);
            let mut lines = BufReader::new(read).lines();
            for (index, expected) in expected_items.iter().enumerate() {
                let line = lines.next_line().await.unwrap().unwrap();
                assert_eq!(line.len() > 33 * 1024 * 1024, index == 1);
                let mut frame: Value = serde_json::from_str(&line).unwrap();
                drop(line);
                assert_eq!(frame["method"], "thread/inject_items");
                let batch = frame["params"]["items"].as_array().unwrap();
                assert_eq!(batch.len(), 1);
                assert_eq!(
                    &crate::profiles::warm::digest(&batch[0]).unwrap(),
                    expected,
                    "history item {index} changed"
                );
                write
                    .write_all(format!("{}\n", json!({"id":frame["id"],"result":{}})).as_bytes())
                    .await
                    .unwrap();
                if index == 1 {
                    let mut echo = json!({"method":"rawResponseItem/completed","params":{
                        "threadId":"thread","turnId":"auto-compact-0"
                    }});
                    echo["params"]["item"] = frame["params"]["items"][0].take();
                    write.write_all(echo.to_string().as_bytes()).await.unwrap();
                    write.write_all(b"\n").await.unwrap();
                }
            }
        });
        let stats = inject(&rpc, "thread", items).await.unwrap();
        assert_eq!((stats.items, stats.batches), (3, 3));
        receiver.await.unwrap();
        assert!(notifications.try_recv().is_err());
        rpc.close();
    }

    #[tokio::test]
    async fn large_history_is_batched_in_order() {
        let (client, peer) = tokio::io::duplex(65536);
        let (read, write) = tokio::io::split(client);
        let rpc = Rpc::from_io(read, write);
        let receiver = tokio::spawn(async move {
            let (read, mut write) = tokio::io::split(peer);
            let mut lines = BufReader::new(read).lines();
            let mut batches = Vec::new();
            while batches.len() < 2 {
                let line = lines.next_line().await.unwrap().unwrap();
                assert!(line.len() <= crate::rpc::MAX_BYTES);
                let frame: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(frame["method"], "thread/inject_items");
                batches.push(
                    frame["params"]["items"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|item| item["id"].as_str().unwrap().to_owned())
                        .collect::<Vec<_>>(),
                );
                write
                    .write_all(format!("{}\n", json!({"id":frame["id"],"result":{}})).as_bytes())
                    .await
                    .unwrap();
            }
            batches
        });
        let items = (0..3).map(|n|json!({"id":format!("item-{n}"),"type":"message","role":"user","content":[{"type":"input_text","text":"x".repeat(3*1024*1024)}]})).map(Cow::Owned).collect();
        let stats = inject(&rpc, "escaped-\"thread", items).await.unwrap();
        assert_eq!((stats.items, stats.batches), (3, 2));
        assert_eq!(
            receiver.await.unwrap(),
            vec![vec!["item-0", "item-1"], vec!["item-2"]]
        );
        rpc.close();
    }
}
