//! Admin checks use an isolated B request, never a fabricated caller API key.
use super::*;
use crate::profiles::RouteCheck;

fn cancelled() -> Error {
    Error::new("REQUEST_CANCELLED", "账户检查已取消。")
}
impl Account {
    async fn sample(
        &self,
        request: &Request,
        outgoing: mpsc::Sender<Value>,
        cancel: &CancellationToken,
    ) -> Result<StreamSummary> {
        let (prepared, _) = media::prepare(
            &request.input,
            &request.model,
            self.turn.thread(),
            cancel,
            None,
        )
        .await?;
        let options = protocol::Options::new(request);
        let req = options.post(&self.api, &prepared, &self.turn)?;
        let transport = ReqwestTransport::new(self.http.clone()).without_request_logging();
        let mut observed = None;
        stream(&transport, req, request, &outgoing, &mut observed).await?;
        observed.ok_or_else(invalid)
    }
    async fn probe(
        &self,
        request: &Request,
        cancel: &CancellationToken,
    ) -> Result<(StreamSummary, Value)> {
        let (tx, mut rx) = mpsc::channel::<Value>(16);
        let collect = async {
            let mut response = None;
            while let Some(mut event) = rx.recv().await {
                if event["type"] == "response.completed" {
                    response = Some(event["response"].take());
                }
            }
            response
        };
        let (result, terminal) = tokio::join!(self.sample(request, tx, cancel), collect);
        Ok((result?, terminal.ok_or_else(invalid)?))
    }
}
impl Profiles {
    pub(in crate::profiles) async fn official_inspect(
        &self,
        id: Uuid,
        check: RouteCheck,
        settings: &Settings,
        cancel: CancellationToken,
    ) -> Result<(Provider, NativeCapabilities, Option<ExecutionOutcome>)> {
        let work = async {
            if self.is_siwc(id).await? {
                return plan::inspect(self, id, check).await;
            }
            let mut account = Account::open(self, id, settings, None).await?;
            let model = match &check {
                RouteCheck::Access => None,
                RouteCheck::Connection { model } => model.as_deref(),
            };
            let caps = account.catalog(model).await?;
            let result = if matches!(check, RouteCheck::Connection { .. }) {
                let request = Request::parse(
                    json!({"model":account.provider.model,"input":"Reply with OK.","store":false}),
                )?;
                let model =
                    account
                        .probe(&request, &cancel)
                        .await
                        .map(|(mut summary, response)| {
                            if !response["output"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .any(|v| {
                                    v["content"]
                                        .as_array()
                                        .into_iter()
                                        .flatten()
                                        .any(|p| p["text"].as_str().is_some_and(|t| !t.is_empty()))
                                })
                            {
                                summary.outcome = "failed".into();
                                summary.error_code = Some("OAUTH_INFERENCE_UNVERIFIED".into());
                            }
                            summary
                        });
                Some(ExecutionOutcome {
                    model,
                    cleanup_error: None,
                })
            } else {
                None
            };
            Ok((account.provider, caps, result))
        };
        tokio::select! {biased;_=cancel.cancelled()=>Err(cancelled()),result=tokio::time::timeout(Duration::from_secs(90),work)=>result.map_err(|_|timeout())?}
    }
    pub(in crate::profiles) async fn official_probe(
        &self,
        id: Uuid,
        ops: &Operations,
        feature: Feature,
        settings: &Settings,
        cancel: CancellationToken,
    ) -> Result<()> {
        let provider = ops.configured_provider(id).ok_or_else(changed)?;
        let work = async {
            let mut a = Account::open(self, id, settings, Some(&provider)).await?;
            let caps = a.catalog(Some(&provider.model)).await?;
            let supported = caps.supports(feature, &provider.model);
            ops.publish_capabilities(id, caps)?;
            if supported == Some(false) {
                return Err(Error::new(
                    "CAPABILITY_UNAVAILABLE",
                    "模型目录明确不支持该能力。",
                ));
            }
            let request = crate::capability_probe::probe_request(&provider, feature)?;
            let (_, response) = a.probe(&request, &cancel).await?;
            let items = response["output"].as_array().ok_or_else(invalid)?;
            if let Some(follow) =
                crate::capability_probe::probe_followup(&provider, feature, &request, items)?
            {
                if cancel.is_cancelled() {
                    return Err(cancelled());
                }
                a.probe(&follow, &cancel).await?;
            }
            Ok(())
        };
        let result = tokio::select! {biased;_=cancel.cancelled()=>return Err(cancelled()),result=tokio::time::timeout(Duration::from_secs(120),work)=>result.unwrap_or_else(|_|Err(timeout()))};
        if let Err(e) = ops.record_feature_verification(
            id,
            &provider,
            GENERATION,
            feature,
            result.as_ref().err(),
        ) {
            result?;
            return Err(e);
        }
        result
    }
    #[allow(clippy::too_many_arguments)]
    pub(in crate::profiles) async fn official_chat(
        &self,
        id: Uuid,
        settings: &Settings,
        model: Option<String>,
        effort: Option<String>,
        history: Vec<Value>,
        outgoing: mpsc::Sender<Value>,
        cancel: CancellationToken,
    ) -> Result<ExecutionOutcome> {
        let work = async {
            if self.is_siwc(id).await? {
                return plan::sample(
                    self,
                    id,
                    model.as_deref(),
                    effort,
                    history,
                    outgoing.clone(),
                )
                .await;
            }
            let mut a = Account::open(self, id, settings, None).await?;
            a.catalog(model.as_deref()).await?;
            let mut body = json!({"model":a.provider.model,"input":history,"stream":true,"store":false,"tools":[],"tool_choice":"none"});
            if let Some(effort) = effort {
                body["reasoning"] = json!({"effort":effort});
            }
            let req = Request::parse(body)?;
            deliver(
                &outgoing,
                json!({"type":"test.ready","model":a.provider.model}),
            )
            .await?;
            a.sample(&req, outgoing.clone(), &cancel).await
        };
        let model = tokio::select! {biased;_=cancel.cancelled()=>Err(cancelled()),_=outgoing.closed()=>Err(cancelled()),result=tokio::time::timeout(Duration::from_secs(300),work)=>result.unwrap_or_else(|_|Err(timeout()))};
        Ok(ExecutionOutcome {
            model,
            cleanup_error: None,
        })
    }
}
