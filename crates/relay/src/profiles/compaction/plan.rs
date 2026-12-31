//! The public /responses/compact endpoint is not the native streaming
//! /responses + remote_compaction_v2 protocol. Never retry one as the other.
use super::{super::siwc::Access, Payload, Profiles, finish, read, transport};
use crate::{
    error::{Error, Result},
    execution::ExecutionOutcome,
    inference::RequestJob,
    operations::{Feature, Operations},
    responses::Request,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub(super) fn cancelled() -> Error {
    Error::new("REQUEST_CANCELLED", "压缩请求已取消。")
}

impl Payload<'_> {
    fn prepare_plan(
        &mut self,
        job: &RequestJob,
        request: &Request,
        matched: Option<Uuid>,
    ) -> Result<()> {
        // Both payload() and matched_compaction_input() append a control item.
        // The standalone endpoint takes the complete history without this item.
        if self
            .input
            .last()
            .is_some_and(|v| v["type"] == "compaction_trigger")
        {
            self.input.pop();
        }
        if self.input.is_empty() {
            return Err(Error::new(
                "INVALID_INPUT",
                "SIWC 显式压缩需要提供对话历史。",
            ));
        }
        self.options.as_object_mut().unwrap().retain(|key, _| {
            matches!(
                key.as_str(),
                "model" | "instructions" | "reasoning" | "tools" | "service_tier"
            )
        });
        super::super::outbound::responses::filter_options(&mut self.options);
        // A full, unambiguous match can reuse the worker's actual cache scope.
        // Without one, never forward raw caller IDs or a cache key on its own.
        if let Some(scope) = transport::native_scope(request, matched) {
            self.options["prompt_cache_key"] = json!(scope.session);
        } else if request.session_cache_hint()
            && let Some(key) = transport::session(job, request)?
        {
            self.options["prompt_cache_key"] = json!(key);
        }
        Ok(())
    }
}

impl Profiles {
    pub(super) async fn plan_compaction_access(
        &self,
        job: &RequestJob,
        ops: &Operations,
        request: &Request,
        history: &[Value],
    ) -> Result<Access> {
        job.revalidate(ops)?;
        if request
            .required_features(history)?
            .iter()
            .any(|f| matches!(f, Feature::AudioInput | Feature::ImageGeneration))
            || request
                .tools
                .iter()
                .any(|t| matches!(t["type"].as_str(), Some("tool_search" | "image_generation")))
        {
            return Err(super::super::siwc::unsupported());
        }
        let access = self.siwc_access(job.account).await?;
        job.check_route(ops, &access.provider(&job.model), &job.model)?;
        Ok(access)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn plan_compaction(
        &self,
        job: &RequestJob,
        ops: &Operations,
        request: &Request,
        mut body: Payload<'_>,
        access: Access,
        matched: Option<Uuid>,
        outgoing: mpsc::Sender<Value>,
        cancel: CancellationToken,
    ) -> ExecutionOutcome {
        let mut observed = None;
        let validate = || {
            self.require_private_siwc()?;
            job.revalidate(ops)
        };
        let result = {
            let work = async {
                body.prepare_plan(job, request, matched)?;
                let post = access
                    .compact_request(&self.account_proxy(job.account))
                    .await?
                    .header("x-client-request-id", job.request_id.to_string())
                    .json(&body.filtered());
                validate()?;
                if cancel.is_cancelled() {
                    return Err(cancelled());
                }
                let response = post.send().await.map_err(crate::upstream::http_error)?;
                if response.status().is_success() {
                    super::super::siwc::quota::observe(
                        ops,
                        job.account,
                        &job.provider,
                        response.headers(),
                    );
                }
                read(response, &outgoing, &cancel, &mut observed, job.request_id)
                    .await
                    .map_err(super::super::siwc::request_error)?;
                Ok(())
            };
            tokio::pin!(work);
            let mut checks = tokio::time::interval(std::time::Duration::from_secs(1));
            loop {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break Err(cancelled()),
                    _ = checks.tick() => if let Err(err) = self.require_private_siwc() { break Err(err); },
                    result = &mut work => break result,
                }
            }
        };
        finish(observed, result)
    }
}
