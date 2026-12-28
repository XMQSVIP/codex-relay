use super::{PendingRequest, Rpc, TurnInput};
use crate::{
    error::{Error, Result},
    installation::NativeClientInfo,
};
use serde_json::{Value, json};
use std::time::Duration;

pub(crate) struct ResponseStart<'a> {
    rpc: &'a Rpc,
    _permit: tokio::sync::SemaphorePermit<'a>,
}

impl ResponseStart<'_> {
    pub(crate) async fn send(self, mut params: Value) -> Result<Value> {
        // Preserve the caller's instructions verbatim while applying account location.
        let location = self.rpc.inner.location.lock().unwrap().clone();
        if let Some(location) = location {
            location.apply_thread_config(&mut params);
        }
        self.rpc
            .raw_request("thread/start", params, Duration::from_secs(15), &|| Ok(()))
            .await
    }
}

fn write_chunks(
    tx: tokio::sync::mpsc::Sender<Vec<u8>>,
    value: &impl serde::Serialize,
) -> Result<()> {
    use std::io::{self, Write};
    const CHUNK: usize = 64 * 1024;
    struct Chunks(tokio::sync::mpsc::Sender<Vec<u8>>);
    impl Write for Chunks {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let n = bytes.len().min(CHUNK);
            if n > 0 {
                self.0
                    .blocking_send(bytes[..n].to_vec())
                    .map_err(|_| io::ErrorKind::BrokenPipe)?;
            }
            Ok(n)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut writer = io::BufWriter::with_capacity(CHUNK, Chunks(tx));
    serde_json::to_writer(&mut writer, value)?;
    writer.flush()?;
    writer
        .get_ref()
        .0
        .blocking_send(Vec::new())
        .map_err(|_| Error::new("RPC_CLOSED", "原生连接已关闭。"))
}

impl Rpc {
    pub async fn request(&self, method: &str, params: Value) -> Result<Value> {
        self.request_timeout(method, params, Duration::from_secs(15))
            .await
    }

    pub async fn request_timeout(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value> {
        self.request_timeout_checked(method, params, None, timeout, &|| Ok(()))
            .await
    }

    pub(crate) async fn response_start(&self) -> Result<ResponseStart<'_>> {
        Ok(ResponseStart {
            rpc: self,
            _permit: self.start_permit().await?,
        })
    }

    pub(crate) async fn preconnect_responses_thread(&self, params: Value) -> Result<Value> {
        ResponseStart {
            rpc: self,
            _permit: self.try_start_permit()?,
        }
        .send(params)
        .await
    }

    /// Check readiness at the wire boundary, including any automatic context
    /// injection. Once sent, await the reply so the caller can clean up its turn.
    pub(crate) async fn request_checked(
        &self,
        method: &str,
        params: Value,
        before_send: impl Fn() -> Result<()> + Send + Sync,
    ) -> Result<Value> {
        self.request_timeout_checked(method, params, None, Duration::from_secs(15), &before_send)
            .await
    }

    pub(crate) async fn start_responses_turn(
        &self,
        params: Value,
        media: Option<Vec<TurnInput<'_>>>,
        before_send: impl Fn() -> Result<()> + Send + Sync,
    ) -> Result<Value> {
        self.request_timeout_checked(
            "turn/start",
            params,
            media,
            Duration::from_secs(15),
            &before_send,
        )
        .await
    }

    async fn request_timeout_checked(
        &self,
        method: &str,
        params: Value,
        mut media: Option<Vec<TurnInput<'_>>>,
        timeout: Duration,
        before_send: &(impl Fn() -> Result<()> + Sync),
    ) -> Result<Value> {
        before_send()?;
        let mut params = params;
        let location = self.inner.location.lock().unwrap().clone();
        if let Some(location) = location {
            let now = chrono::Utc::now();
            match method {
                "thread/start" => location.apply_thread(&mut params, now),
                "thread/inject_items" => location.align_items(&mut params["items"], now),
                "turn/start" | "thread/compact/start" => {
                    if let Some(parts) = &mut media {
                        for item in parts {
                            if let TurnInput::Text { text, .. } = item {
                                *text = location.align_text(text, "user", now).into();
                            }
                        }
                    } else if let Some(input) = params["input"].as_array_mut() {
                        for item in input {
                            if item["type"] == "text"
                                && let Some(text) = item["text"].as_str()
                            {
                                item["text"] = json!(location.align_text(text, "user", now));
                            }
                        }
                    }
                    self.raw_request(
                        "thread/inject_items",
                        json!({"threadId":params["threadId"],"items":[location.time_item(now)]}),
                        timeout,
                        before_send,
                    )
                    .await?;
                }
                _ => {}
            }
        }
        if let Some(input) = media {
            #[derive(serde::Serialize)]
            struct Turn<'a> {
                #[serde(flatten)]
                params: Value,
                input: Vec<TurnInput<'a>>,
            }
            params
                .as_object_mut()
                .expect("turn parameters")
                .remove("input");
            return self
                .raw_request(method, Turn { params, input }, timeout, before_send)
                .await;
        }
        self.raw_request(method, params, timeout, before_send).await
    }

    pub(crate) async fn inject_items(
        &self,
        thread: &str,
        mut items: Vec<std::borrow::Cow<'_, Value>>,
    ) -> Result<()> {
        #[derive(serde::Serialize)]
        struct Params<'a> {
            #[serde(rename = "threadId")]
            thread: &'a str,
            items: Vec<std::borrow::Cow<'a, Value>>,
        }
        if let Some(location) = self.inner.location.lock().unwrap().clone() {
            let now = chrono::Utc::now();
            location.align_borrowed_items(&mut items, now);
        }
        self.raw_request(
            "thread/inject_items",
            Params { thread, items },
            Duration::from_secs(15),
            &|| Ok(()),
        )
        .await?;
        Ok(())
    }

    async fn raw_request<P: serde::Serialize + Send>(
        &self,
        method: &str,
        params: P,
        timeout: Duration,
        before_send: &(impl Fn() -> Result<()> + Sync),
    ) -> Result<Value> {
        if self.is_closed() {
            return Err(Error::new("RPC_CLOSED", "原生连接已关闭。"));
        }
        let id = uuid::Uuid::new_v4().to_string();
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let limit = self.inner.max_bytes;
        #[derive(serde::Serialize)]
        struct Envelope<'a, P> {
            id: &'a str,
            method: &'a str,
            params: P,
        }
        let envelope = Envelope {
            id: &id,
            method,
            params,
        };
        let stream = limit == usize::MAX
            && matches!(method, "thread/start" | "thread/inject_items")
            && tokio::runtime::Handle::current().runtime_flavor()
                == tokio::runtime::RuntimeFlavor::MultiThread;
        let message = if stream {
            None
        } else {
            let text = serde_json::to_string(&envelope)?;
            let bytes = text.len();
            if bytes > limit {
                return Err(Error::new(
                    "RPC_SIZE",
                    &format!(
                        "原生 {method} 请求序列化后为 {bytes} 字节，超过 {limit} 字节帧上限。"
                    ),
                ));
            }
            Some(text)
        };
        {
            let mut pending = self.inner.pending.lock().unwrap();
            if pending.len() >= 64 {
                return Err(Error::new("RPC_PENDING_LIMIT", "原生请求队列已满。"));
            }
            pending.insert(id.clone(), sender);
        }
        let _pending = PendingRequest {
            inner: self.inner.clone(),
            id: id.clone(),
        };
        before_send()?;
        let queue = self
            .inner
            .outgoing
            .try_reserve()
            .map_err(|_| Error::new("RPC_BACKPRESSURE", "原生发送队列已满。"))?;
        if let Some(text) = message {
            queue.send(super::Frame::Text(text));
        } else {
            let (tx, rx) = tokio::sync::mpsc::channel(2);
            queue.send(super::Frame::Chunks(rx));
            // The serializer borrows live history. Keep its lifetime scoped here
            // while allowing the async writer to drain a bounded number of chunks.
            tokio::task::block_in_place(|| write_chunks(tx, &envelope))?;
        }
        drop(envelope);
        let result = tokio::time::timeout(timeout, receiver).await;
        self.inner.pending.lock().unwrap().remove(&id);
        match result {
            Ok(Ok(value)) => value.map_err(|mut error| {
                if matches!(
                    error.code.as_str(),
                    "RPC_REMOTE" | "RPC_METHOD_UNSUPPORTED" | "RPC_QUEUE_FULL"
                ) {
                    error.message = format!("原生后端拒绝了 {method} 请求。{}", error.message);
                }
                error
            }),
            Ok(Err(_)) => Err(Error::new("RPC_CLOSED", "原生后端断开，请求结果未知。")),
            Err(_) => Err(Error::new(
                "RPC_TIMEOUT",
                &format!("原生 {method} 请求超时，结果未知；未重发。"),
            )),
        }
    }

    pub async fn initialize(&self, client_info: &NativeClientInfo) -> Result<Value> {
        self.initialize_with_timeout(client_info, Duration::from_secs(15))
            .await
    }

    pub(crate) async fn initialize_on_start(
        &self,
        client_info: &NativeClientInfo,
    ) -> Result<Value> {
        // A new app-server may refresh credentials before reading its first stdio frame.
        const STARTUP_TIMEOUT: Duration = Duration::from_secs(60);
        self.initialize_with_timeout(client_info, STARTUP_TIMEOUT)
            .await
            .map_err(|mut error| {
                if error.code == "RPC_TIMEOUT" {
                    error.message = format!(
                        "原生后端启动超时，{} 秒内未收到 initialize 响应，未重发请求。请检查账户代理和网络连接，确认登录状态后再试。",
                        STARTUP_TIMEOUT.as_secs()
                    );
                }
                error
            })
    }

    async fn initialize_with_timeout(
        &self,
        client_info: &NativeClientInfo,
        timeout: Duration,
    ) -> Result<Value> {
        let request_attestation = self.inner.attestation.lock().unwrap().is_some();
        let response = self
            .request_timeout(
                "initialize",
                json!({"clientInfo":client_info,"capabilities":{"experimentalApi":true,"requestAttestation":request_attestation}}),
                timeout,
            )
            .await?;
        self.inner
            .outgoing
            .try_send(json!({"method":"initialized"}).to_string().into())
            .map_err(|_| Error::new("RPC_CLOSED", "原生连接已关闭。"))?;
        Ok(response)
    }
}
