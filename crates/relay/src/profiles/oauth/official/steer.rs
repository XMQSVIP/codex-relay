//! B's logical turn is scoped to a single WebSocket lane and admission lease.
//! Like Codex core's turn_input and sampling loop, enqueue locally, settle the
//! current sample and only then submit new input. Never send response.steer upstream.
use super::*;
use crate::responses::{RequestLimit, SteerCommand};
use codex_ws::tungstenite::Message;
use futures_util::SinkExt;
use serde_json::json;
use std::{
    borrow::Cow,
    collections::{HashSet, VecDeque},
};
use tokio::sync::oneshot;
use websocket::Connection;

const MAX_STEERS: usize = 16;
const MAX_BYTES: usize = crate::media::BODY_LIMIT;
const MAX_RESPONSE: usize = 64 * 1024 * 1024;

type Reply = oneshot::Sender<Result<()>>;
fn stopped() -> Error {
    Error::new(
        "RESPONSE_NOT_ACTIVE",
        "当前响应已结束、正在中断或需要客户端工具结果。",
    )
}
fn too_large() -> Error {
    Error::new("PAYLOAD_TOO_LARGE", "本轮追加输入与历史超过容量限制。")
}
fn failed() -> Error {
    Error::new(
        "UPSTREAM_CONNECTION_FAILED",
        "上游 WebSocket 连接失败，请求未重放。",
    )
}

pub(super) enum Link<'a> {
    Socket(&'a mut Connection),
    Http(&'a ReqwestTransport),
}

pub(super) struct Turn<'a> {
    pub job: &'a RequestJob,
    pub ops: &'a Operations,
    pub request: &'a Request,
    pub history: &'a [Value],
    pub outgoing: &'a mpsc::Sender<Value>,
    pub cancel: &'a CancellationToken,
    pub api: &'a codex_api::Provider,
    pub options: &'a protocol::Options<'a>,
}

// A sample always has a real terminal. Only a confirmed terminal may open
// another sample. Missing usage is unknown, not a zero-token completion.
#[derive(Default)]
struct Ledger {
    public_id: Option<String>,
    outputs: Vec<Value>,
    sequence: u64,
    bytes: usize,
    steps: usize,
    missing_usage: bool,
}
impl Ledger {
    fn charge(&mut self, n: usize) -> Result<()> {
        self.bytes = self.bytes.saturating_add(n);
        if self.bytes > MAX_RESPONSE {
            return Err(Error::new("PAYLOAD_TOO_LARGE", "本轮上游响应超过 64 MiB。"));
        }
        Ok(())
    }
    fn account(
        &mut self,
        observed: &mut Option<StreamSummary>,
        mut step: StreamSummary,
    ) -> Result<()> {
        self.missing_usage |= step.usage.is_none();
        if let Some(prev) = observed.as_ref() {
            step.model_started_at = prev.model_started_at;
            step.first_model_activity_at = prev
                .first_model_activity_at
                .or(step.first_model_activity_at);
            step.first_delta_at = prev.first_delta_at.or(step.first_delta_at);
            if let Some(mut total) = prev.usage.clone() {
                if let Some(u) = step.usage.take() {
                    total.accumulate(u)?;
                }
                step.usage = Some(total);
            }
        }
        *observed = Some(step);
        Ok(())
    }
    // A failed follow-up must not be settled as a successful first sample.
    fn continuing(summary: &mut StreamSummary) {
        summary.outcome = "failed".into();
        summary.error_code = Some("UPSTREAM_INVALID_RESPONSE".into());
        summary.error_message = Some("追加请求未取得有效终态。".into());
    }
    fn number(&mut self, event: &mut Value) {
        event["sequence_number"] = json!(self.sequence);
        self.sequence = self.sequence.saturating_add(1);
    }
    fn project(
        &mut self,
        event: &mut Value,
        terminal: bool,
        observed: &Option<StreamSummary>,
    ) -> Result<bool> {
        if self.steps == 0 {
            if let Some(id) = event["response"]["id"].as_str() {
                self.public_id.get_or_insert_with(|| id.to_owned());
            }
            self.sequence = event["sequence_number"]
                .as_u64()
                .unwrap_or(self.sequence)
                .saturating_add(1);
            return Ok(true);
        }
        if matches!(
            event["type"].as_str(),
            Some("response.created" | "response.in_progress" | "response.queued")
        ) {
            return Ok(false);
        }
        let id = self.public_id.as_ref().ok_or_else(invalid)?;
        if let Some(r) = event.get_mut("response").and_then(Value::as_object_mut) {
            r.insert("id".into(), json!(id));
            r.remove("previous_response_id");
        }
        if let Some(r) = event.get_mut("response_id") {
            *r = json!(id);
        }
        if let Some(v) = event.get_mut("output_index") {
            *v = json!(
                v.as_u64()
                    .and_then(|n| n.checked_add(self.outputs.len() as u64))
                    .ok_or_else(invalid)?
            );
        }
        self.number(event);
        if terminal {
            let response = &mut event["response"];
            self.outputs
                .append(response["output"].as_array_mut().ok_or_else(invalid)?);
            response["output"] = Value::Array(std::mem::take(&mut self.outputs));
            response["usage"] = if self.missing_usage {
                Value::Null
            } else {
                observed
                    .as_ref()
                    .and_then(|s| s.usage.as_ref())
                    .map(|u| u.responses())
                    .unwrap_or(Value::Null)
            };
        }
        Ok(true)
    }
}

#[derive(Default)]
struct Queue {
    items: Vec<Value>,
    limits: Vec<RequestLimit>,
    features: Vec<Feature>,
    count: usize,
    bytes: usize,
}
impl Queue {
    fn check(ctx: &Turn<'_>, features: &[Feature], addition: bool) -> Result<()> {
        if ctx.cancel.is_cancelled() {
            return Err(Error::new("REQUEST_CANCELLED", "请求已取消。"));
        }
        ctx.job.revalidate(ctx.ops)?;
        ctx.request.native_observation.check()?;
        if !addition {
            return Ok(());
        }
        if ctx.request.stop_requested() {
            return Err(stopped());
        }
        ctx.ops
            .check_steering_media(&ctx.job.access, ctx.job.account, &ctx.job.model, features)?;
        for &f in features {
            let known =
                ctx.ops
                    .transport_modality(ctx.job.account, &ctx.job.provider, &ctx.job.model, f);
            if known == Some(false) || (f == Feature::AudioInput && known.is_none()) {
                return Err(Error::new(
                    "CAPABILITY_UNAVAILABLE",
                    "当前模型没有可用的追加媒体能力。",
                ));
            }
        }
        Ok(())
    }
    fn push(&mut self, ctx: &Turn<'_>, command: SteerCommand, blocked: bool) -> bool {
        let SteerCommand {
            items,
            limit,
            reply,
        } = command;
        if reply.is_closed() {
            return false;
        }
        let accepted = (|| {
            if blocked {
                return Err(stopped());
            }
            if self.count >= MAX_STEERS {
                return Err(Error::new("QUEUE_FULL", "每轮最多追加 16 次输入。"));
            }
            let mut features = self.features.clone();
            if items.is_empty() {
                return Err(crate::responses::invalid("追加输入不能为空。"));
            }
            for item in &items {
                if item["type"] != "message"
                    || item["role"] != "user"
                    || item.get("encrypted_content").is_some()
                    || item.get("encrypted_function_args").is_some()
                {
                    return Err(crate::responses::invalid("追加输入仅接受 user 消息。"));
                }
                let parts = item["content"].as_array().ok_or_else(invalid)?;
                if parts.is_empty() {
                    return Err(crate::responses::invalid("追加输入不能为空。"));
                }
                for part in parts {
                    let feature = match part["type"].as_str() {
                        Some("input_text")
                            if part["text"].as_str().is_some_and(|s| !s.trim().is_empty()) =>
                        {
                            continue;
                        }
                        Some("input_image") => {
                            if !media::supports_detail(&ctx.job.model, part) {
                                return Err(crate::responses::invalid(
                                    "所选模型不支持 low 图片细节。",
                                ));
                            }
                            Feature::ImageInput
                        }
                        Some("input_audio") => Feature::AudioInput,
                        _ => {
                            return Err(crate::responses::invalid(
                                "追加输入只接受非空文本、图片和音频。",
                            ));
                        }
                    };
                    if !features.contains(&feature) {
                        features.push(feature);
                    }
                }
            }
            // Non-empty arrays join with a comma instead of two brackets.
            let bytes = self
                .bytes
                .saturating_add(crate::media::json_size(&items)? - 1);
            if bytes > MAX_BYTES {
                return Err(too_large());
            }
            Self::check(ctx, &features, true)?;
            self.features = features;
            self.bytes = bytes;
            self.count += 1;
            self.items.extend(items);
            self.limits.push(limit);
            Ok(())
        })();
        let ok = accepted.is_ok();
        let _ = reply.send(accepted);
        ok
    }
}

fn can_continue(item: &Value) -> bool {
    !matches!(
        item["status"].as_str(),
        Some("failed" | "incomplete" | "in_progress")
    ) && matches!(
        item["type"].as_str(),
        Some("message" | "reasoning" | "web_search_call" | "image_generation_call")
    ) && wire::supported(item)
}

// Only trim a trailing unfinished assistant/reasoning item when the upstream
// confirms an interrupt. Never discard a client tool call to force continuation.
fn committed(output: &[Value], interrupted: bool) -> Option<usize> {
    let mut len = output.len();
    if interrupted {
        while let Some(item) = output[..len].last() {
            if !matches!(item["type"].as_str(), Some("message" | "reasoning"))
                || !matches!(item["status"].as_str(), Some("in_progress" | "incomplete"))
            {
                break;
            }
            len -= 1;
        }
    }
    output[..len].iter().all(can_continue).then_some(len)
}

// This lease is consumed by one compaction and never returned to the pool.
// Reuse the ordinary WS writer, pings, event framing and response size limit.
pub(in crate::profiles) struct CompactionSocket {
    socket: Connection,
    cursor: pool::Cursor,
    ledger: Ledger,
    response_id: Option<String>,
}
impl CompactionSocket {
    pub(super) fn new(socket: Connection, cursor: pool::Cursor) -> Self {
        Self {
            socket,
            cursor,
            ledger: Ledger::default(),
            response_id: None,
        }
    }
    pub(in crate::profiles) async fn submit(
        &mut self,
        job: &RequestJob,
        ops: &Operations,
        request: &Request,
        mut frame: Value,
        cancel: &CancellationToken,
    ) -> Result<()> {
        self.cursor
            .turn
            .compact_metadata(request, &mut frame["client_metadata"])?;
        let body = serde_json::to_string(&crate::profiles::responses_wire::Body::websocket(
            &frame,
            [codex_protocol::models::ResponseItem::CompactionTrigger {}],
            Some(&self.cursor.id),
        ))?;
        if cancel.is_cancelled() {
            return Err(Error::new("REQUEST_CANCELLED", "压缩请求已取消。"));
        }
        job.revalidate(ops)?;
        request.native_observation.check()?;
        ops.record_direct_transport(
            job.request_id,
            "ws",
            "B 方案复用已核实的上游连接执行增量压缩",
        )?;
        self.socket.check_submission()?;
        write(&mut self.socket, body).await
    }
    pub(in crate::profiles) async fn next(&mut self) -> Result<Value> {
        loop {
            let mut event = Reader::Ws
                .next(&mut Link::Socket(&mut self.socket), &mut self.ledger)
                .await?;
            super::sanitize_event(&mut event, &mut self.response_id)?;
            match event["type"].as_str() {
                Some("response.metadata") => continue,
                Some(kind) if kind == "error" || kind.starts_with("response.") => return Ok(event),
                Some(_) => continue,
                None => return Err(invalid()),
            }
        }
    }
}

async fn write(socket: &mut Connection, frame: String) -> Result<()> {
    tokio::time::timeout(
        Duration::from_secs(10),
        socket.raw.send(Message::Text(frame.into())),
    )
    .await
    .map_err(|_| timeout())?
    .map_err(|_| failed())
}

// HTTP waits for the real terminal (the relay cannot reconcile billing after
// dropping an unconfirmed request). WS Lite supports Codex's drain operation.
enum Reader {
    Ws,
    Sse(
        Box<codex_client::StreamResponse>,
        crate::upstream::dispatch::Events,
        VecDeque<Value>,
    ),
}
impl Reader {
    async fn next(&mut self, link: &mut Link<'_>, ledger: &mut Ledger) -> Result<Value> {
        loop {
            match self {
                Self::Ws => {
                    let Link::Socket(socket) = link else {
                        return Err(invalid());
                    };
                    match socket
                        .raw
                        .next()
                        .await
                        .ok_or_else(invalid)?
                        .map_err(|_| failed())?
                    {
                        Message::Text(text) => {
                            ledger.charge(text.len())?;
                            return serde_json::from_str(&text).map_err(|_| invalid());
                        }
                        Message::Ping(_) => {
                            socket.raw.flush().await.map_err(|_| failed())?;
                        }
                        Message::Pong(_) => (),
                        _ => return Err(invalid()),
                    }
                }
                Self::Sse(response, parser, queue) => {
                    if let Some(event) = queue.pop_front() {
                        return Ok(event);
                    }
                    if parser.ended() {
                        return Err(invalid());
                    }
                    let bytes = response
                        .bytes
                        .next()
                        .await
                        .ok_or_else(invalid)?
                        .map_err(upstream_error)?;
                    ledger.charge(bytes.len())?;
                    queue.extend(parser.push(&bytes)?);
                }
            }
        }
    }
}

#[derive(Default)]
struct Drain {
    sent: bool,
    ack: Option<bool>,
    explicit: bool,
    stop: Option<Reply>,
    deadline: Option<tokio::time::Instant>,
}
impl Drain {
    async fn send(&mut self, link: &mut Link<'_>, id: &str) -> Result<()> {
        let Link::Socket(socket) = link else {
            return Err(invalid());
        };
        write(
            socket,
            json!({"type":"response.interrupt","response_id":id,"mode":"discard_partial_items"})
                .to_string(),
        )
        .await?;
        self.sent = true;
        Ok(())
    }
    async fn request_stop(&mut self, link: &mut Link<'_>, id: &str, reply: Reply) -> Result<()> {
        // A caller's stop takes precedence over queued input, even when the
        // server rejects the interrupt and completes the current sample.
        self.explicit = true;
        if let Some(accepted) = self.ack {
            let _ = reply.send(Self::ack_result(accepted));
            return Ok(());
        }
        if !self.sent {
            self.send(link, id).await?;
        }
        self.stop = Some(reply);
        self.deadline = Some(tokio::time::Instant::now() + Duration::from_secs(5));
        Ok(())
    }
    fn ack_result(accepted: bool) -> Result<()> {
        if accepted {
            Ok(())
        } else {
            Err(Error::new("INTERRUPT_REJECTED", "上游拒绝中断请求。"))
        }
    }
    fn acknowledge(&mut self, accepted: bool) -> Result<()> {
        if !self.sent || self.ack.is_some() {
            return Err(invalid());
        }
        self.ack = Some(accepted);
        if let Some(reply) = self.stop.take() {
            let _ = reply.send(Self::ack_result(accepted));
        }
        self.deadline = None;
        Ok(())
    }
}

impl Turn<'_> {
    async fn send(
        &self,
        link: &mut Link<'_>,
        events: &mut Events<'_>,
        input: &[Value],
        previous: Option<&str>,
        turn: &identity::Turn,
        queue: &Queue,
    ) -> Result<Reader> {
        match link {
            Link::Socket(socket) => {
                let frame = self.options.frame(self.api, input, previous, turn)?;
                Queue::check(self, &queue.features, queue.count > 0)?;
                socket.check_submission()?;
                events.submitted();
                write(socket, frame).await?;
                Ok(Reader::Ws)
            }
            Link::Http(transport) => {
                let req = self.options.post(self.api, input, turn)?;
                Queue::check(self, &queue.features, queue.count > 0)?;
                events.submitted();
                let response = events
                    .progress
                    .wait(transport.stream(req))
                    .await?
                    .map_err(upstream_error)?;
                if !response
                    .headers
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|s| crate::http_media::is_type(s, "text/event-stream"))
                {
                    return Err(invalid());
                }
                events.quota_scope = crate::upstream::QuotaScope::from_headers(&response.headers);
                Ok(Reader::Sse(
                    Box::new(response),
                    crate::upstream::dispatch::Events::responses(),
                    VecDeque::new(),
                ))
            }
        }
    }

    pub(super) async fn run(
        &self,
        mut link: Link<'_>,
        first: &[Value],
        previous: Option<&str>,
        turn: &mut identity::Turn,
        mut media_usage: media::Usage,
        observed: &mut Option<StreamSummary>,
    ) -> Result<Option<pool::Cursor>> {
        let ws = matches!(link, Link::Socket(_));
        let instant = ws && media::lite(&self.job.model);
        let mut ledger = Ledger::default();
        let mut queue = Queue::default();
        let mut inputs = Cow::Borrowed(self.history);
        let mut events = Events::new(self.request);
        let mut reader = self
            .send(&mut link, &mut events, first, previous, turn, &queue)
            .await?;
        // A composer fork can be interrupted, but must never accept a
        // second input or publish a reusable cursor for the parent.
        let prediction = self.request.is_composer_prediction();
        let mut commands = if prediction {
            None
        } else {
            self.request.steering_channel()
        };
        let mut interrupts = if ws {
            self.request.upstream_interrupts()
        } else {
            None
        };
        let mut prior_drains = HashSet::new();
        loop {
            let mut drain = Drain::default();
            let mut terminal = None;
            let mut tool = false;
            let mut sample = None;
            let mut highest_index = 0;
            let mut created = false;
            let mut event = loop {
                let mut event = tokio::select! {
                    biased;
                    _ = async { tokio::time::sleep_until(drain.deadline.unwrap()).await },
                        if drain.deadline.is_some() => return Err(timeout()),
                    _ = tokio::time::sleep_until(events.progress.deadline) => return Err(events.progress.timeout()),
                    reply = async { interrupts.as_mut().unwrap().recv().await },
                        if interrupts.is_some() && created && drain.stop.is_none() && terminal.is_none() => {
                        let Some(reply) = reply else { interrupts = None; continue; };
                        if reply.is_closed() { continue; }
                        let id = events.response_id.as_deref().ok_or_else(invalid)?;
                        drain.request_stop(&mut link, id, reply).await?;
                        continue;
                    }
                    command = async { commands.as_mut().unwrap().recv().await },
                        if commands.is_some() && terminal.is_none() => {
                        let Some(cmd) = command else { commands = None; continue; };
                        if queue.count == 0 { queue.bytes = crate::media::json_size(self.history)?; }
                        let blocked = tool || drain.explicit || (!created && ledger.steps == 0);
                        if queue.push(self, cmd, blocked) && instant && created && !drain.sent {
                            drain.send(&mut link, events.response_id.as_deref().ok_or_else(invalid)?).await?;
                        }
                        continue;
                    }
                    next = reader.next(&mut link, &mut ledger) => next?,
                };
                if matches!(
                    event["type"].as_str(),
                    Some("response.interrupt.accepted" | "response.interrupt.failed")
                ) {
                    let id = event["response_id"].as_str().ok_or_else(invalid)?;
                    // A drain (as opposed to explicit cancellation) does not require
                    // an ACK. A late ACK must not confirm the next interruption.
                    if prior_drains.remove(id) {
                        continue;
                    }
                    if Some(id) != events.response_id.as_deref() {
                        return Err(invalid());
                    }
                    let accepted = event["type"] == "response.interrupt.accepted";
                    drain.acknowledge(accepted)?;
                    if let Some(end) = terminal.take() {
                        break end;
                    }
                    continue;
                }
                if terminal.is_some() {
                    return Err(invalid());
                }
                if ws && let Some(state) = websocket::metadata_state(&event) {
                    turn.remember_state(state);
                }
                // Inspect the raw event, before the video adapter hides partial
                // function arguments from the client.
                if matches!(
                    event["type"].as_str(),
                    Some("response.output_item.added" | "response.output_item.done")
                ) && !matches!(
                    event["item"]["type"].as_str(),
                    Some("message" | "reasoning" | "web_search_call" | "image_generation_call")
                ) {
                    tool = true;
                }
                match events.observe(&mut event, &mut sample) {
                    Err(error) => {
                        if let Some(step) = sample.take() {
                            ledger.account(observed, step)?;
                        }
                        return Err(error);
                    }
                    Ok(false) => continue,
                    Ok(true) => {}
                }
                if event["type"] == "response.created" {
                    if created {
                        return Err(invalid());
                    }
                    created = events.response_id.is_some();
                    if instant && !queue.items.is_empty() && !tool && !drain.sent {
                        drain
                            .send(
                                &mut link,
                                events.response_id.as_deref().ok_or_else(invalid)?,
                            )
                            .await?;
                    }
                }
                if let Some(step) = sample.take() {
                    ledger.account(observed, step)?;
                    if drain.stop.is_some() {
                        terminal = Some(event);
                        continue;
                    }
                    break event;
                }
                if let Some(index) = event["output_index"].as_u64() {
                    highest_index = highest_index.max(index.saturating_add(1));
                }
                if ledger.project(&mut event, false, observed)? {
                    events.forward(self.outgoing, event).await?;
                }
            };
            let response = &event["response"];
            let id = response["id"].as_str().ok_or_else(invalid)?.to_owned();
            let output = response["output"].as_array().ok_or_else(invalid)?;
            let completed = event["type"] == "response.completed"
                && matches!(response["status"].as_str(), None | Some("completed"));
            let interrupted = drain.sent
                && drain.ack != Some(false)
                && event["type"] == "response.incomplete"
                && response["incomplete_details"]["reason"] == "interrupted";
            let keep = if !queue.items.is_empty()
                && (completed || interrupted)
                && !drain.explicit
                && !self.request.stop_requested()
                && !tool
            {
                committed(output, interrupted)
            } else {
                None
            };
            let Some(keep) = keep else {
                if !queue.items.is_empty() {
                    let mut failure = json!({
                        "type":"response.steer.failed", "response_id":ledger.public_id,
                        "error":{"code":"STEER_NOT_APPLIED", "message":"当前响应需要工具结果、已取消或未正常结束，追加输入未提交。"}
                    });
                    ledger.number(&mut failure);
                    events.forward(self.outgoing, failure).await?;
                    if ledger.steps == 0 {
                        event["sequence_number"] = json!(ledger.sequence);
                    }
                }
                let cursor = if ws && !prediction && !drain.sent && completed && ledger.steps == 0 {
                    Some(pool::Cursor::completed(
                        self.history,
                        &event["response"],
                        turn,
                    )?)
                } else {
                    None
                };
                ledger.project(&mut event, true, observed)?;
                events.forward(self.outgoing, event).await?;
                return Ok(cursor);
            };
            // Only the terminal's committed items enter history; never take a
            // fragment from a streamed delta as an assistant/tool message.
            Ledger::continuing(observed.as_mut().ok_or_else(invalid)?);
            if ledger.public_id.is_none() {
                return Err(invalid());
            }
            if drain.sent && drain.ack.is_none() {
                prior_drains.insert(id.clone());
            }
            if interrupted && (highest_index > keep as u64 || output.len() > keep) {
                let mut discard = json!({
                    "type":"response.steer.discard_partial_items", "response_id":ledger.public_id,
                    "from_output_index":ledger.outputs.len()+keep
                });
                ledger.number(&mut discard);
                events.forward(self.outgoing, discard).await?;
            }
            let output = event["response"]["output"]
                .as_array_mut()
                .ok_or_else(invalid)?;
            output.truncate(keep);
            let items = std::mem::take(&mut queue.items);
            let limits = std::mem::take(&mut queue.limits);
            if !output.is_empty() {
                queue.bytes = queue
                    .bytes
                    .saturating_add(crate::media::json_size(output)? - 1);
            }
            if queue.bytes > MAX_BYTES {
                return Err(too_large());
            }
            // A live socket already holds the prefix. Avoid copying or preparing
            // any prior attachments again. HTTP needs the chronological transcript.
            let (next, usage) = if ws {
                media::prepare_from(
                    &items,
                    &self.job.model,
                    turn.thread(),
                    self.cancel,
                    media_usage,
                    || Ok(queue.bytes.saturating_sub(crate::media::json_size(&items)?)),
                )
                .await?
            } else {
                let transcript = inputs.to_mut();
                transcript.extend_from_slice(output);
                transcript.extend_from_slice(&items);
                media::prepare(
                    transcript,
                    &self.job.model,
                    turn.thread(),
                    self.cancel,
                    None,
                )
                .await?
            };
            if !catalog_allows(self.ops, self.job, self.request) {
                return Err(Error::new(
                    "CAPABILITY_UNAVAILABLE",
                    "模型能力目录已失效，未发送追加输入。",
                ));
            }
            reader = self
                .send(
                    &mut link,
                    &mut events,
                    &next,
                    ws.then_some(id.as_str()),
                    turn,
                    &queue,
                )
                .await?;
            media_usage = usage;
            self.request.commit_step(output, items, limits);
            ledger.outputs.append(output);
            ledger.steps += 1;
            events.items.clear();
            events.response_id = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn interrupted_sample_can_only_discard_a_trailing_unfinished_message() {
        let text = json!({"type":"message", "role":"assistant", "content":[{"type":"output_text", "text":"ok"}]});
        let partial = json!({"type":"message","status":"in_progress"});
        let tool = json!({"type":"function_call","status":"incomplete"});
        assert_eq!(committed(&[text.clone(), partial.clone()], true), Some(1));
        assert_eq!(committed(&[partial.clone(), text], true), None);
        assert_eq!(committed(&[partial], false), None);
        assert_eq!(committed(&[tool], true), None);
    }
    #[test]
    fn steer_preserves_submission_and_both_first_outputs() {
        let mut ledger = Ledger::default();
        let mut observed = None;
        for (start, activity, output) in [
            (100, None, None),
            (200, Some(210), Some(230)),
            (300, Some(320), Some(320)),
        ] {
            let mut step = crate::upstream::summary(&Value::Null, output);
            step.model_started_at = Some(start);
            step.first_model_activity_at = activity;
            ledger.account(&mut observed, step).unwrap();
        }
        let summary = observed.unwrap();
        assert_eq!(summary.model_first_response_ms(), Some(110));
        assert_eq!(summary.first_delta_at, Some(230));
    }
    #[test]
    fn missing_usage_is_unknown_but_preserves_known_cost() {
        let mut ledger = Ledger::default();
        let mut observed = None;
        let reported = json!({"usage":{"input_tokens":3, "output_tokens":1,"total_tokens":4}});
        let summary = |v| crate::upstream::summary(v, None);
        ledger.account(&mut observed, summary(&reported)).unwrap();
        ledger
            .account(&mut observed, summary(&Value::Null))
            .unwrap();
        ledger.account(&mut observed, summary(&reported)).unwrap();
        assert_eq!(
            observed
                .as_ref()
                .unwrap()
                .usage
                .as_ref()
                .unwrap()
                .total_tokens,
            8
        );
        ledger.steps = 2;
        ledger.public_id = Some("public".into());
        let mut terminal = json!({"type":"response.completed","response":{"id":"private","output":[], "usage":reported["usage"]}});
        assert!(ledger.project(&mut terminal, true, &observed).unwrap());
        assert_eq!(terminal["response"]["id"], "public");
        assert!(terminal["response"]["usage"].is_null());
    }
    #[test]
    fn explicit_stop_waits_for_one_ack_and_clears_deadline() {
        let (tx, mut rx) = oneshot::channel();
        let mut drain = Drain {
            sent: true,
            stop: Some(tx),
            explicit: true,
            deadline: Some(tokio::time::Instant::now()),
            ..Default::default()
        };
        assert!(rx.try_recv().is_err());
        drain.acknowledge(false).unwrap();
        assert_eq!(
            rx.try_recv().unwrap().unwrap_err().code,
            "INTERRUPT_REJECTED"
        );
        assert!(drain.explicit && drain.deadline.is_none());
        assert!(drain.acknowledge(true).is_err());
        assert!(Drain::default().acknowledge(true).is_err());
    }
}
