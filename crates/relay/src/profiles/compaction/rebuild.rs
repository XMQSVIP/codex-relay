//! Recovery for a cold A-route rebuild only. The already leased worker supplies
//! credentials. No new slot, thread, tool callback or model replay is involved.
use super::{Payload, Profiles, align_location, invalid, receive, transport};
use crate::{
    account_location::Location,
    error::{Error, Result},
    inference::RequestJob,
    operations::Operations,
    profiles::standalone::HttpAuth,
    responses::{RebuildPrefix, Request},
    streaming::StreamSummary,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

impl Profiles {
    #[allow(clippy::too_many_arguments)]
    pub(in crate::profiles) async fn compact_rebuild_prefix(
        &self,
        job: &RequestJob,
        ops: &Operations,
        request: &Request,
        history: &[Value],
        cut: usize,
        lite: bool,
        auth: HttpAuth,
        location: Option<&Location>,
        cancel: &CancellationToken,
        observed: &mut Option<StreamSummary>,
    ) -> Result<Option<RebuildPrefix>> {
        let mut options = json!({"model":job.model,"stream":true,"store":false,
            "reasoning":request.reasoning});
        if let Some(tier) = &request.service_tier {
            options["service_tier"] = json!(tier);
        }
        let Some(input) = request.matched_compaction_input(&history[..cut], &mut options, lite, 0)
        else {
            return Ok(None);
        };
        let mut body = Payload { options, input };
        if let Some(location) = location {
            align_location(&mut body, location, chrono::Utc::now());
        }
        let result = self
            .authenticated_http(
                job,
                ops,
                "responses",
                auth,
                cancel.clone(),
                |client, url, headers| async move {
                    let headers = transport::prepare(
                        job,
                        request,
                        &mut body.options,
                        headers,
                        None,
                        lite,
                        None,
                    )?;
                    let response = client
                        .post(url)
                        .headers(headers)
                        .json(&body)
                        .timeout(std::time::Duration::from_secs(300))
                        .send()
                        .await
                        .map_err(crate::upstream::http_error)?;
                    let (mut event, _, _) =
                        receive(response, None, cancel, observed, job.request_id).await?;
                    let summary = observed.as_ref().ok_or_else(invalid)?;
                    if let Some(code) = &summary.error_code {
                        return Err(Error::new(
                            code,
                            summary
                                .error_message
                                .as_deref()
                                .unwrap_or("上游历史压缩失败。"),
                        ));
                    }
                    // Unsupported output must never turn into partial history.
                    let [item] = event["response"]["output"]
                        .as_array_mut()
                        .ok_or_else(invalid)?
                        .as_mut_slice()
                    else {
                        return Err(invalid());
                    };
                    let digest =
                        super::super::oauth::official::summary_digest(std::slice::from_ref(item))
                            .ok_or_else(invalid)?;
                    Ok(RebuildPrefix {
                        cut,
                        item: item.take(),
                        digest,
                        usage: summary.usage.clone(),
                    })
                },
            )
            .await?;
        job.revalidate(ops)?;
        Ok(Some(result))
    }
}
