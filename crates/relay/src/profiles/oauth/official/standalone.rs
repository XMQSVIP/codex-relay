//! Independent endpoints share the account and admission checks of Responses.
use super::*;
use reqwest::header::HeaderMap;

pub(in crate::profiles) async fn settings_for(
    profiles: &Profiles,
    job: &RequestJob,
) -> Result<Option<Arc<Settings>>> {
    let Some(settings) = profiles.official_settings(job.account) else {
        return Ok(None);
    };
    if !eligible(&job.provider)
        || !matches!(
            profiles.credential_source(job.account).await?.as_deref(),
            Some("managed" | "external" | "native-login")
        )
    {
        return Err(Error::new(
            "PROVIDER_CONFIG",
            "B 方案仅支持独立 OAuth 账户及默认官方地址，请检查账户接入。",
        ));
    }
    Ok(Some(settings))
}

pub(super) async fn prepare(
    profiles: &Profiles,
    job: &RequestJob,
    settings: &Settings,
    cancel: &CancellationToken,
) -> Result<(reqwest::Client, codex_api::Provider)> {
    let (client, api, _, _) = prepare_route(profiles, job, settings, cancel).await?;
    Ok((client, api))
}

async fn prepare_route(
    profiles: &Profiles,
    job: &RequestJob,
    settings: &Settings,
    cancel: &CancellationToken,
) -> Result<(reqwest::Client, codex_api::Provider, pool::Route, Uuid)> {
    let credential = credentials(profiles, job).await?;
    let proxy = profiles.account_proxy(job.account).resolved().await?;
    let ua = user_agent::get(profiles, settings).await?;
    let route = pool::Route::new(job, &proxy, &credential, &ua)?;
    let install = identity::installation(&profiles.root.join(job.account.to_string())).await?;
    let turn = identity::Turn::fresh(install);
    let api = protocol::authorized(&credential, ua, &turn, HeaderMap::new())?;
    Ok((
        profiles.official_pool.http(route.clone(), &proxy, cancel)?,
        api,
        route,
        install,
    ))
}

pub(in crate::profiles) struct CompactTarget {
    pub(in crate::profiles) scope: crate::profiles::compaction::WireScope,
    route: pool::Route,
    ws: bool,
}
impl CompactTarget {
    pub(in crate::profiles) fn checkout(
        &self,
        profiles: &Profiles,
        job: &RequestJob,
        request: &Request,
        history: &[Value],
        options: &Value,
    ) -> Result<Option<steer::CompactionSocket>> {
        let Some(window) = self.scope.context_window.as_deref().filter(|_| self.ws) else {
            return Ok(None);
        };
        let Some((mut socket, cursor)) = profiles.official_pool.take_compact(
            &self.route,
            job.access.group_id,
            request,
            history,
            window,
            options,
        )?
        else {
            return Ok(None);
        };
        if !websocket::idle(&mut socket) {
            return Ok(None);
        }
        Ok(Some(steer::CompactionSocket::new(socket, cursor)))
    }
}

pub(in crate::profiles) enum Endpoint<'a> {
    Search,
    Compact(&'a Request),
}

// Match the opaque checkpoint, not client-generated item IDs. Only the last
// checkpoint can identify the window the client actually adopted.
pub(in crate::profiles) fn summary_digest(items: &[Value]) -> Option<[u8; 32]> {
    let last = items.iter().rev().find(|i| i["type"] == "compaction")?;
    let cipher = last["encrypted_content"]
        .as_str()
        .filter(|s| !s.is_empty())?;
    crate::profiles::warm::digest(&cipher).ok()
}

pub(super) fn scoped_summary(job: &RequestJob, digest: [u8; 32]) -> Option<[u8; 32]> {
    crate::profiles::warm::digest(&(job.access.group_id, &job.model, digest)).ok()
}

pub(in crate::profiles) fn remember_compaction(
    profiles: &Profiles,
    job: &RequestJob,
    history: &[Value],
    window: &str,
    digest: [u8; 32],
) {
    // Replaying the old checkpoint is not a new cut. The registry entry
    // already binds the generated window to its route, key and logical thread.
    if summary_digest(history) != Some(digest)
        && let Some(scoped) = scoped_summary(job, digest)
    {
        profiles
            .official_pool
            .identities
            .remember_summary(window, scoped);
    }
}

pub(in crate::profiles) async fn dispatch<T, F, Fut>(
    profiles: &Profiles,
    job: &RequestJob,
    ops: &Operations,
    settings: Arc<Settings>,
    endpoint: Endpoint<'_>,
    cancel: CancellationToken,
    send: F,
) -> Result<T>
where
    F: FnOnce(reqwest::Client, url::Url, HeaderMap, Option<CompactTarget>) -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let work = async {
        let (client, api, route, install) =
            prepare_route(profiles, job, &settings, &cancel).await?;
        let (path, scope) = match endpoint {
            Endpoint::Search => ("alpha/search", None),
            Endpoint::Compact(request) => {
                let scope = if request.omitted.is_empty() {
                    profiles.official_pool.identities.compaction_scope(
                        &route,
                        install,
                        request.official_identity,
                    )
                } else {
                    None
                };
                (
                    "responses",
                    scope.map(|scope| CompactTarget {
                        scope,
                        route,
                        ws: settings.mode != websocket::Mode::Sse,
                    }),
                )
            }
        };
        let req = api.build_request(Method::POST, path);
        let url = url::Url::parse(&req.url).map_err(|_| invalid())?;
        job.revalidate(ops)?;
        send(client, url, req.headers, scope).await
    };
    tokio::select! {biased;
        _=cancel.cancelled()=>Err(Error::new("REQUEST_CANCELLED","请求已取消。")),
        error=ops.active_route_lost(job, None)=>Err(error),
        result=work=>result,
    }
}

// Reuse generation options and its history serializer together. Leave
// unsupported standalone histories and opaque extensions intact.
pub(in crate::profiles) fn project_compaction(
    request: &Request,
    history: &[Value],
    options: &mut Value,
) -> bool {
    let history = match history {
        [prefix @ .., last] if last["type"] == "compaction_trigger" => prefix,
        other => other,
    };
    let compatible = supported_input(request, history)
        && history.iter().all(|item| {
            item.get("encrypted_function_args").is_none()
                && (item.get("encrypted_content").is_none()
                    || matches!(
                        item["type"].as_str(),
                        Some("compaction" | "context_compaction" | "reasoning")
                    ))
        });
    if !compatible {
        return false;
    }
    let mut projected = protocol::Options::new(request);
    projected.replay_search(history);
    let Ok(value) = serde_json::to_value(projected) else {
        return false;
    };
    *options = value;
    true
}

pub(in crate::profiles) fn repair_compaction(options: &mut Value, history: &[Value]) {
    use serde_json::json;
    let has_search = |value: &Value| {
        value.as_array().is_some_and(|a| {
            a.iter().any(|t| {
                matches!(
                    t["type"].as_str(),
                    Some("web_search" | "web_search_preview" | "web_search_preview_2025_03_11")
                )
            })
        })
    };
    if history.iter().any(|i| i["type"] == "web_search_call")
        && !has_search(&options["tools"])
        && !history.iter().any(|i| has_search(&i["tools"]))
    {
        if options["tools"].is_null() {
            options["tools"] = json!([]);
        }
        if let Some(tools) = options["tools"].as_array_mut() {
            let empty = tools.is_empty();
            tools.push(json!({"type":"web_search","external_web_access":false}));
            if empty {
                options["tool_choice"] = json!("none");
            }
        }
    }
}

// Quota maintenance also schedules early refreshes for inactive B accounts.
impl Profiles {
    pub(crate) async fn official_refresh_due(&self, id: Uuid, now: u64, quota: &Value) -> bool {
        let enabled = {
            let s = self.transport.settings.borrow();
            s.enabled && s.account_ids.contains(&id)
        };
        if !enabled
            || quota["lastAttemptAt"]
                .as_u64()
                .is_some_and(|t| now.saturating_sub(t) < 60_000)
            || !matches!(self.credential_source(id).await,Ok(Some(mode)) if mode=="managed")
        {
            return false;
        }
        let Ok(Some(document)) = self.export_credentials(id).await else {
            return false;
        };
        oauth::parse(&document).is_ok_and(|c| {
            c.refresh_token.is_some()
                && c.identity
                    .expires_at
                    .is_some_and(|exp| exp <= now / 1000 + 300)
        })
    }
}
