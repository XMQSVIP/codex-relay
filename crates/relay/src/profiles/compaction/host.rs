//! Resolve credentials without claiming a conversation or displacing a shared host.
use super::super::{Profiles, siwc::Access, standalone::HttpAuth, warm};
use crate::{
    account_location::Location,
    error::Result,
    inference::RequestJob,
    installation,
    responses::{
        Request,
        reuse::{CompactionHint, Session},
    },
};
use serde_json::Value;

impl Profiles {
    pub(super) async fn compaction_host(
        &self,
        job: &RequestJob,
        request: &Request,
        history: &[Value],
        location: Option<&Location>,
        siwc: Option<&Access>,
    ) -> Result<(Option<HttpAuth>, Option<CompactionHint>)> {
        if !crate::native_cache::enabled() {
            return Ok((None, None));
        }
        // SIWC only borrows a matching history hint; it never needs worker credentials.
        let slots = self
            .response_slots
            .lock()
            .await
            .get(&job.account)
            .cloned()
            .unwrap_or_default();
        if siwc.is_some() && (slots.is_empty() || !request.native_compaction_candidate()) {
            return Ok((None, None));
        }
        let install = installation::read_for_reuse().await?;
        let proxy = self.account_proxy(job.account);
        let oauth = self.is_oauth(job.account).await?;
        let route = warm::digest(&job.provider.route_identity())?;
        // Image capability affects app-server startup, but both hosts can read
        // credentials. Neither will receive the compaction payload via RPC.
        let key = |images| {
            let base = warm::response_key(&install, &proxy, images, &job.model, oauth, location)?;
            Access::key(siwc, base)
        };
        let keys = [key(false)?, key(true)?];
        let mut auth = None;
        let mut sessions = Vec::new();
        for slot in slots {
            // Acquire the activity lease under the slot lock, before a concurrent
            // exclusive selection can decide that this process is idle.
            let (backend, activity, cwd, snapshots) = {
                let Ok(worker) = slot.try_lock() else {
                    continue;
                };
                let Some(backend) = worker.as_ref() else {
                    continue;
                };
                let Ok(activity) = backend.response_activity.clone().try_read_owned() else {
                    continue;
                };
                let state = backend.response_worker.lock().unwrap();
                let Some(state) = state.as_ref().filter(|s| {
                    s.shared
                        && s.managed_contexts
                        && !s.resources.retire()
                        && keys.iter().any(|k| s.matches(k))
                        && s.route.is_none_or(|r| r == route)
                }) else {
                    continue;
                };
                let snapshots =
                    if state.route == Some(route) && request.native_compaction_candidate() {
                        state.sessions.clone()
                    } else {
                        Vec::new()
                    };
                (
                    backend.clone(),
                    activity,
                    state.directory.path().to_path_buf(),
                    snapshots,
                )
            };
            if !backend.alive().await {
                continue;
            }
            installation::check_worker(&install, Some(&backend.installation))?;
            sessions.extend(snapshots);
            if siwc.is_some() {
                continue;
            }
            auth.get_or_insert_with(|| HttpAuth {
                backend,
                cwd,
                oauth,
                proxy: proxy.clone(),
                activity: Some(activity),
            });
        }
        // Hash potentially large inputs only once, outside all selection locks.
        let hint = Session::compaction_hint(&sessions, &job.access, request, history)?;
        Ok((auth, hint))
    }
}
