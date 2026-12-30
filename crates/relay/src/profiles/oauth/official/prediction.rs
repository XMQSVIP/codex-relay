//! The persistent desktop root runs thread/sample. The relay's A workers are
//! ephemeral, so never start a second turn or persist the source to emulate it.
//! Bind the sample to a single completed response before opening a dedicated stream.
use super::*;
use crate::{
    profiles::warm::digest,
    responses::{PredictionOrigin, PredictionParent, reuse::prediction_history},
};
use std::{collections::VecDeque, sync::Mutex};
use tokio::time::Instant;

type Digest = [u8; 32];
const LIMIT: usize = 1024;
const TTL: Duration = Duration::from_secs(1800);
pub(super) const REASON: &str = "已验证来源回复的 Codex 输入预测";
const MCP: &str = "<mcp_tools>\nMCP tools are unavailable for this request.\n</mcp_tools>";

#[derive(Default)]
pub(in crate::profiles) struct Sources(Mutex<VecDeque<Source>>);
pub(crate) struct Source {
    owner: Digest,
    client_thread: Digest,
    client_turn: Digest,
    context: Context,
    parent: PredictionParent,
    created: Instant,
}

fn unavailable() -> Error {
    Error::new(
        "PREDICTION_SKIPPED",
        "无法确认当前账户的预测配置或已完成的来源回复，已跳过预测。",
    )
}

impl Request {
    pub(in crate::profiles) fn record_native_parent(
        &self,
        backend: &crate::backend::Backend,
        summary: &StreamSummary,
    ) {
        if self.official_identity.is_some()
            && let Some(identity) = &backend.native_identity
            && let Ok(thread) = Uuid::parse_str(&summary.thread_id)
            && let Ok(turn) = Uuid::parse_str(&summary.turn_id)
        {
            let _ = self.official_turn.set(PredictionParent {
                thread,
                turn,
                session: thread,
                origin: PredictionOrigin::Native(identity.clone()),
            });
        }
    }

    pub(in crate::profiles) fn is_composer_prediction(&self) -> bool {
        self.client_metadata.as_ref().is_some_and(|m| {
            m["thread_source"] == "composer_predictions"
                || m["turn_trigger"] == "composer_predictions"
                || m.get("prediction_source_turn_id").is_some()
                || m.get("prediction_source_thread_id").is_some()
                || m.get("prediction_trigger").is_some()
        })
    }
}

fn owner(profiles: &Profiles, job: &RequestJob) -> Result<Digest> {
    digest(&(
        job.account,
        job.access.key_id,
        job.access.group_id,
        &job.model,
        profiles.prediction_scope(job.account, &job.provider)?,
    ))
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
struct Context {
    ledger: Digest,
    settings: Digest,
}

fn context(request: &Request, history: &[Value], output: &[Value]) -> Result<Context> {
    Ok(Context {
        ledger: prediction_history(history, output)?,
        settings: digest(&(
            &request.instructions,
            &request.tools,
            &request.tool_choice,
            request.parallel_tool_calls,
            &request.text,
            &request.service_tier,
            &request.reasoning["summary"],
            request.reasoning_context_all_turns,
        ))?,
    })
}

impl Profiles {
    fn prediction_layout(
        &self,
        job: &RequestJob,
        source: &Source,
        count: usize,
    ) -> Option<crate::responses::reuse::CompactionHint> {
        if !matches!(source.parent.origin, PredictionOrigin::Native(_))
            || !crate::native_cache::enabled()
        {
            return None;
        }
        let route = digest(&job.provider.route_identity()).ok()?;
        let clients = self
            .runtime_clients
            .lock()
            .unwrap()
            .get(&job.account)?
            .clone();
        let mut matched = None;
        for backend in clients.iter().filter_map(std::sync::Weak::upgrade) {
            let state = backend.response_worker.lock().unwrap();
            let Some(worker) = state
                .as_ref()
                .filter(|w| !w.retired && w.route == Some(route))
            else {
                continue;
            };
            for session in &worker.sessions {
                if let Some(layout) = session.prediction_hint(
                    &job.access,
                    &job.model,
                    source.parent.thread,
                    source.client_thread,
                    source.context.ledger,
                    count,
                ) && matched.replace(layout).is_some()
                {
                    return None;
                }
            }
        }
        matched
    }

    pub(crate) fn prediction_source(
        &self,
        job: &RequestJob,
        request: &Request,
        history: &[Value],
        response: &Value,
    ) -> Option<Source> {
        let id = request.official_identity?;
        if !id.reusable
            || id.parent.is_some()
            || id.own != id.session
            || request.is_composer_prediction()
            || !request.codex_turn()
            || request.compact
            || request.subagent_kind.is_some()
            || !eligible(&job.provider)
            || !request.omitted.is_empty()
            || request.cyber_access_program.is_some()
            || !matches!(
                job.provider.auth.split(':').nth(2),
                Some("external" | "managed")
            )
        {
            return None;
        }
        let output = response["output"].as_array()?;
        let last = output.last()?;
        if last["type"] != "message" || last["role"] != "assistant" || last["phase"] == "commentary"
        {
            return None;
        }
        let parent = request.official_turn.get()?.clone();
        if matches!(parent.origin, PredictionOrigin::Official(_))
            != self.official_settings(job.account).is_some()
        {
            return None;
        }
        Some(Source {
            owner: owner(self, job).ok()?,
            client_thread: id.own?,
            client_turn: id.turn?,
            context: context(request, history, output).ok()?,
            parent,
            created: Instant::now(),
        })
    }
    pub(crate) fn remember_prediction_source(&self, source: Source) {
        let mut entries = self.prediction_sources.0.lock().unwrap();
        entries.retain(|s| {
            s.created.elapsed() < TTL
                && (s.owner, s.client_thread) != (source.owner, source.client_thread)
        });
        if entries.len() >= LIMIT {
            entries.pop_front();
        }
        entries.push_back(source);
    }
}

fn text<'a>(item: &'a Value, role: &str) -> Option<&'a str> {
    let [part] = item["content"].as_array()?.as_slice() else {
        return None;
    };
    (item["role"] == role
        && item["type"] == "message"
        && part["type"] == "input_text"
        && part.as_object()?.len() == 2)
        .then(|| part["text"].as_str())
        .flatten()
}

struct Sample<'a> {
    thread: Digest,
    turn: Digest,
    trigger: &'static str,
    prompt: &'a str,
    prefix: &'a [Value],
}
impl<'a> Sample<'a> {
    fn parse(request: &Request, history: &'a [Value]) -> Option<Self> {
        let m = request.client_metadata.as_ref()?;
        let thread = m["prediction_source_thread_id"].as_str()?;
        let turn = m["prediction_source_turn_id"].as_str()?;
        Uuid::parse_str(thread).ok()?;
        Uuid::parse_str(turn).ok()?;
        let trigger = match m["prediction_trigger"].as_str()? {
            "live" => "live",
            "catch_up" => "catch_up",
            _ => return None,
        };
        let id = request.official_identity?;
        let thread = digest(&thread).ok()?;
        if !id.reusable
            || id.parent != Some(thread)
            || id.own.is_none()
            || id.own == id.parent
            || m["thread_source"] != "composer_predictions"
            || m["turn_trigger"] != "composer_predictions"
            || m["history_initialization"] != "warm_fork"
            || !request.codex_turn()
            || !request.omitted.is_empty()
            || request.compact
            || request.previous.is_some()
            || request.cyber_access_program.is_some()
        {
            return None;
        }
        let mut prefix = history;
        if let Some((update, rest)) = prefix.split_last()
            && update["type"] == "configuration_update"
            && update["reasoning"]["effort"] == request.reasoning["effort"]
        {
            prefix = rest;
        }
        let (last, mut prefix) = prefix.split_last()?;
        let prompt = text(last, "user")?;
        if let Some((item, rest)) = prefix.split_last()
            && text(item, "developer") == Some(MCP)
        {
            prefix = rest;
        }
        Some(Self {
            thread,
            turn: digest(&turn).ok()?,
            trigger,
            prompt,
            prefix,
        })
    }
}

impl Sources {
    fn index(
        entries: &VecDeque<Source>,
        owner: Digest,
        sample: &Sample<'_>,
        context: Context,
    ) -> Result<usize> {
        entries
            .iter()
            .position(|s| {
                s.owner == owner
                    && s.client_thread == sample.thread
                    && s.client_turn == sample.turn
                    && s.created.elapsed() < TTL
                    && s.context == context
            })
            .ok_or_else(unavailable)
    }
    fn origin(
        &self,
        owner: Digest,
        sample: &Sample<'_>,
        context: Context,
    ) -> Result<PredictionOrigin> {
        let entries = self.0.lock().unwrap();
        let index = Self::index(&entries, owner, sample, context)?;
        Ok(entries[index].parent.origin.clone())
    }
    fn take(&self, owner: Digest, sample: &Sample<'_>, context: Context) -> Result<Source> {
        let mut entries = self.0.lock().unwrap();
        let index = Self::index(&entries, owner, sample, context)?;
        entries.remove(index).ok_or_else(unavailable)
    }
}

pub(in crate::profiles) async fn execute(
    profiles: &Profiles,
    job: &RequestJob,
    ops: &Operations,
    request: &Request,
    history: &[Value],
    outgoing: mpsc::Sender<Value>,
    cancel: CancellationToken,
) -> ExecutionOutcome {
    let mut observed = None;
    let result = {
        let work = async {
            let sample = Sample::parse(request, history).ok_or_else(unavailable)?;
            if !eligible(&job.provider)
                || !matches!(
                    job.provider.auth.split(':').nth(2),
                    Some("managed" | "external")
                )
                || !catalog_allows(ops, job, request)
                || !history.iter().all(wire::supported)
            {
                return Err(unavailable());
            }
            job.revalidate(ops)?;
            // A cold policy fetch must use the source worker too. Do not consume
            // the single-use source until the prompt has passed validation.
            let fingerprint = context(request, sample.prefix, &[])?;
            let origin =
                profiles
                    .prediction_sources
                    .origin(owner(profiles, job)?, &sample, fingerprint)?;
            let cfg = profiles
                .prediction_policy(job.account, &job.provider, &origin)
                .await
                .map_err(|_| unavailable())?;
            if !cfg.allows_sample(
                &job.model,
                sample.trigger,
                sample.prompt,
                request.reasoning["effort"].as_str(),
            ) {
                return Err(unavailable());
            }
            let source =
                profiles
                    .prediction_sources
                    .take(owner(profiles, job)?, &sample, fingerprint)?;
            job.revalidate(ops)?;
            let (_, credential, ua, install, proxy) = profiles
                .prediction_auth(job.account, &job.provider, Some(&source.parent.origin))
                .await?;
            let layout = profiles.prediction_layout(job, &source, sample.prefix.len());
            let mut turn = identity::Turn::prediction(install, source.parent, sample.trigger);
            let route = pool::Route::new(job, &proxy, &credential, &ua)?;
            let mut api = protocol::endpoint(&credential, ua, &turn)?;
            drop(credential);
            for (key, value) in [
                ("x-codex-exclude", "tools,usage.attribution"),
                (
                    "x-codex-exclude-stream-fields",
                    "delta.sequence_number,reasoning.added.encrypted_content",
                ),
            ] {
                api.headers.insert(key, HeaderValue::from_static(value));
            }
            let (prepared, usage) =
                media::prepare(history, &job.model, turn.thread(), &cancel, None).await?;
            let mut options = protocol::Options::for_prediction(request);
            if let Some(layout) = layout
                && options.apply_native_fork(&prepared, &layout)
            {
                api.headers.insert(
                    "x-openai-internal-codex-responses-lite",
                    HeaderValue::from_static("true"),
                );
            }
            // A separate fork may use the parent's cache affinity, never its
            // open socket, previous response cursor, state or steering queue.
            let mode = profiles
                .official_settings(job.account)
                .map_or(websocket::Mode::Auto, |s| s.mode);
            let authorize = || {
                job.revalidate(ops)?;
                request.native_observation.check()?;
                if cancel.is_cancelled() {
                    return Err(Error::new("REQUEST_CANCELLED", "预测已取消。"));
                }
                Ok(())
            };
            authorize()?;
            if mode != websocket::Mode::Sse {
                ops.record_direct_transport(job.request_id, "ws", REASON)?;
                if let Some(mut socket) =
                    websocket::connect(&api, &proxy, mode, &mut turn, false).await?
                {
                    authorize()?;
                    let active = steer::Turn {
                        job,
                        ops,
                        request,
                        history,
                        outgoing: &outgoing,
                        cancel: &cancel,
                        api: &api,
                        options: &options,
                    };
                    return active
                        .run(
                            steer::Link::Socket(&mut socket),
                            &prepared,
                            None,
                            &mut turn,
                            usage,
                            &mut observed,
                        )
                        .await
                        .map(|_| ());
                }
            }
            // Only a refused WebSocket upgrade can reach this fallback.
            let http = profiles.official_pool.http(route, &proxy, &cancel)?;
            let transport = ReqwestTransport::new(http).without_request_logging();
            let req = options.post(&api, &prepared, &turn)?;
            authorize()?;
            ops.record_direct_transport(job.request_id, "sse", REASON)?;
            stream(&transport, req, request, &outgoing, &mut observed).await
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(Error::new("REQUEST_CANCELLED", "预测已取消。")),
            result = tokio::time::timeout(Duration::from_secs(30), work) => result.unwrap_or_else(|_| Err(timeout())),
        }
    };
    finish_stream(observed, result)
}

#[cfg(test)]
mod tests;
