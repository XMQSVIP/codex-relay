//! Idle connections only. Checkout transfers exclusive ownership of a socket to the
//! request future, so dropping or cancelling it always discards the in-flight socket.
use super::*;
use crate::{app_server_proxy::ResolvedProxy, profiles::warm::digest, responses::Store};
use std::{
    collections::VecDeque,
    sync::{Mutex, Weak},
};
use tokio::time::Instant;
use websocket::Connection;

const IDLE: Duration = Duration::from_secs(60);
const LIMIT: usize = 32;

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Route {
    pub(super) account: Uuid,
    key: Uuid,
    identity: [u8; 32],
}
impl Route {
    pub(super) fn plan(
        job: &RequestJob,
        proxy: &ResolvedProxy,
        access: &crate::profiles::siwc::Access,
    ) -> Result<Self> {
        let base = digest(&(
            "siwc",
            job.access.group_id,
            job.provider.route_identity(),
            proxy.fingerprint(),
        ))?;
        Ok(Self {
            account: job.account,
            key: job.access.key_id,
            identity: crate::profiles::siwc::Access::key(Some(access), base)?,
        })
    }
    pub(super) fn new(
        job: &RequestJob,
        proxy: &ResolvedProxy,
        credential: &oauth::Credential,
        ua: &HeaderValue,
    ) -> Result<Self> {
        Ok(Self {
            account: job.account,
            key: job.access.key_id,
            identity: digest(&(
                &job.provider.auth,
                proxy.fingerprint(),
                &credential.access_token,
                ua.as_bytes(),
            ))?,
        })
    }
}

pub(super) struct Cursor {
    pub media: media::Usage,
    pub turn: identity::Turn,
    pub id: String,
    input_len: usize,
    pub end: usize,
    history: [u8; 32],
}
impl Cursor {
    pub(super) fn completed(
        input: &[Value],
        response: &Value,
        turn: &identity::Turn,
    ) -> Result<Self> {
        let output = response["output"].as_array().ok_or_else(invalid)?;
        Ok(Self {
            turn: turn.clone(),
            id: response["id"].as_str().ok_or_else(invalid)?.into(),
            media: media::Usage::default(),
            input_len: input.len(),
            end: input.len() + output.len(),
            history: digest(&(input, output))?,
        })
    }
    pub(super) fn matches(&self, history: &[Value]) -> Result<bool> {
        let Some(prefix) = history.get(..self.end) else {
            return Ok(false);
        };
        // The counters cover submitted inputs, not media in a provider reply.
        Ok(!media::has_media(&prefix[self.input_len..])
            && self.history == digest(&prefix.split_at(self.input_len))?)
    }
}

pub(super) struct Session {
    // None is a full-history HTTP caller. Such a socket is only available
    // for one verified compaction, never for ordinary incremental requests.
    owner: Option<Weak<Store>>,
    compact: Option<[u8; 32]>,
    options: [u8; 32],
}
impl Session {
    pub(super) fn new(
        request: &Request,
        options: &protocol::Options<'_>,
        turn: &identity::Turn,
    ) -> Result<Option<Self>> {
        if !request.reuse_allowed
            || request.official_identity.is_some_and(|i| !i.reusable)
            || request.official_connection.strong_count() == 0
        {
            return Ok(None);
        }
        Ok(Some(Self {
            owner: Some(request.official_connection.clone()),
            compact: None,
            // Inline histories can share the same merged catalog while starting
            // with different declarations. Keep the initial catalog and the
            // effective effort distinct even when the wire baseline is pinned.
            options: digest(&(
                request.client_session,
                turn.scope(),
                options,
                request.initial_tools(),
                &request.initial_effort,
                &request.reasoning,
                options.layout.inline(),
                options.layout.updates,
            ))?,
        }))
    }
    fn matches(&self, other: &Self) -> bool {
        matches!((&self.owner,&other.owner),(Some(a),Some(b)) if a.ptr_eq(b))
            && self.options == other.options
    }
    pub(super) fn compact_enabled(&self) -> bool {
        self.compact.is_some()
    }
    fn alive(&self) -> bool {
        self.owner
            .as_ref()
            .is_none_or(|owner| owner.strong_count() > 0)
    }
    pub(super) fn generation(
        request: &Request,
        options: &protocol::Options<'_>,
        turn: &identity::Turn,
        group: Uuid,
    ) -> Result<Option<Self>> {
        let mut session = Self::new(request, options, turn)?;
        if compact_eligible(request)
            && (session.is_some() || request.official_connection.ptr_eq(&Weak::new()))
        {
            let tag = compact_tag(
                group,
                request,
                &turn.context_window(),
                &serde_json::to_value(options)?,
            )?;
            session
                .get_or_insert(Self {
                    owner: None,
                    options: [0; 32],
                    compact: None,
                })
                .compact = Some(tag);
        }
        Ok(session)
    }
}
fn compact_eligible(request: &Request) -> bool {
    crate::native_cache::enabled()
        && request.reuse_allowed
        && request.omitted.is_empty()
        && request.session_cache_hint()
        && request.official_identity.is_some_and(|id| {
            id.reusable && !id.scoped_fork && id.own.is_some() && id.own == request.client_session
        })
}
fn compact_tag(group: Uuid, request: &Request, window: &str, options: &Value) -> Result<[u8; 32]> {
    digest(&(
        group,
        request.client_session,
        window,
        options,
        request.initial_tools(),
        &request.reasoning,
        &request.initial_effort,
        request.reasoning_context_all_turns,
    ))
}
struct IdleSocket {
    route: Route,
    session: Session,
    cursor: Cursor,
    socket: Connection,
    since: Instant,
}
impl IdleSocket {
    fn retain(&self) -> bool {
        let reason = if self.socket.expired() {
            "lifetime"
        } else if self.since.elapsed() >= IDLE {
            "idle_timeout"
        } else if !self.session.alive() {
            "owner_closed"
        } else {
            return true;
        };
        self.socket.discarded(reason);
        false
    }
}
#[derive(Default)]
pub(in crate::profiles) struct Pool {
    pub(super) identities: identity::Registry,
    pub(super) resources: cloud::Resources,
    sockets: Mutex<VecDeque<IdleSocket>>,
    clients: Mutex<VecDeque<(Route, reqwest::Client, Instant)>>,
}
impl Pool {
    pub(super) fn http(
        &self,
        route: Route,
        proxy: &ResolvedProxy,
        cancel: &CancellationToken,
    ) -> Result<reqwest::Client> {
        {
            let mut clients = self.clients.lock().unwrap();
            if let Some((_, client, since)) = clients
                .iter_mut()
                .find(|(key, _, since)| *key == route && since.elapsed() < IDLE)
            {
                *since = Instant::now();
                return Ok(client.clone());
            }
        }
        let client = client(proxy)?;
        let mut clients = self.clients.lock().unwrap();
        if !cancel.is_cancelled() {
            clients.retain(|(key, _, _)| key != &route);
            if clients.len() >= LIMIT {
                clients.pop_front();
            }
            clients.push_back((route, client.clone(), Instant::now()));
        }
        Ok(client)
    }
    pub(super) fn take(
        &self,
        route: &Route,
        session: Option<&Session>,
        previous: Option<&str>,
    ) -> Option<(Connection, Cursor)> {
        let (session, previous) = (session?, previous?);
        let mut pool = self.sockets.lock().unwrap();
        pool.retain(IdleSocket::retain);
        let at = pool.iter().position(|s| {
            s.route == *route && s.session.matches(session) && s.cursor.id == previous
        })?;
        let idle = pool.remove(at)?;
        Some((idle.socket, idle.cursor))
    }
    // Limit implicit matching to a complete v2 history. Do not take a socket
    // by session or by ID alone. Expensive hashing stays outside the pool lock.
    pub(super) fn take_compact(
        &self,
        route: &Route,
        group: Uuid,
        request: &Request,
        history: &[Value],
        window: &str,
        options: &Value,
    ) -> Result<Option<(Connection, Cursor)>> {
        let [prior @ .., trigger] = history else {
            return Ok(None);
        };
        if !compact_eligible(request)
            || !request.stream
            || !request.compact
            || request.compact_endpoint
            || trigger["type"] != "compaction_trigger"
        {
            return Ok(None);
        }
        let tag = compact_tag(group, request, window, options)?;
        let eligible = |s: &IdleSocket| {
            s.route == *route
                && s.session.compact == Some(tag)
                && s.cursor.end == prior.len()
                && !s.cursor.id.is_empty()
                && request
                    .previous
                    .as_ref()
                    .is_none_or(|id| id == &s.cursor.id)
                && match &s.session.owner {
                    Some(owner) => owner.ptr_eq(&request.official_connection),
                    None => request.official_connection.ptr_eq(&Weak::new()),
                }
        };
        let (split, expected_id) = {
            let mut pool = self.sockets.lock().unwrap();
            pool.retain(IdleSocket::retain);
            let mut candidates = pool.iter().filter(|s| eligible(s));
            let Some(first) = candidates.next() else {
                return Ok(None);
            };
            if candidates.next().is_some() {
                return Ok(None);
            }
            (first.cursor.input_len, first.cursor.id.clone())
        };
        if media::has_media(&prior[split..]) {
            return Ok(None);
        }
        let history = digest(&prior.split_at(split))?;
        let mut pool = self.sockets.lock().unwrap();
        pool.retain(IdleSocket::retain);
        let mut candidates = pool.iter().enumerate().filter(|(_, s)| eligible(s));
        let Some((at, s)) = candidates.next() else {
            return Ok(None);
        };
        if candidates.next().is_some()
            || s.cursor.input_len != split
            || s.cursor.id != expected_id
            || s.cursor.history != history
        {
            return Ok(None);
        }
        Ok(pool.remove(at).map(|s| (s.socket, s.cursor)))
    }
    pub(super) fn put(
        &self,
        route: Route,
        session: Session,
        cursor: Cursor,
        socket: Connection,
        cancel: &CancellationToken,
    ) {
        let mut pool = self.sockets.lock().unwrap();
        if cancel.is_cancelled() || !session.alive() {
            return;
        }
        if socket.expired() {
            socket.discarded("lifetime");
            return;
        }
        pool.retain(IdleSocket::retain);
        if session.owner.is_none() {
            // Keep at most the most recent HTTP sample per thread/window/settings.
            pool.retain(|s| {
                s.session.owner.is_some()
                    || s.route != route
                    || s.session.compact != session.compact
            });
            if pool.len() >= LIMIT && pool.iter().all(|s| s.session.owner.is_some()) {
                return;
            }
        }
        if pool.len() >= LIMIT {
            let pos = pool
                .iter()
                .position(|s| s.session.owner.is_none())
                .unwrap_or(0);
            pool.remove(pos);
        }
        pool.push_back(IdleSocket {
            route,
            session,
            cursor,
            socket,
            since: Instant::now(),
        });
    }
    pub(in crate::profiles) fn retire(&self, account: Uuid) {
        self.resources.retire(account);
        self.identities.retire(account);
        self.sockets
            .lock()
            .unwrap()
            .retain(|s| s.route.account != account);
        self.clients
            .lock()
            .unwrap()
            .retain(|(route, _, _)| route.account != account);
    }
    pub(super) fn maintain(state: &crate::admin::AdminState) {
        let pool = state.profiles.official_pool.clone();
        let shutdown = state.shutdown.clone();
        state.tasks.spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_secs(5)) => {
                        pool.resources.prune();
                        pool.identities.prune();
                        pool.sockets.lock().unwrap().retain(IdleSocket::retain);
                        pool.clients.lock().unwrap().retain(|(_,_,since)|since.elapsed()<IDLE);
                    }
                }
            }
            pool.sockets.lock().unwrap().clear();
            pool.clients.lock().unwrap().clear();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Arc;

    #[test]
    fn session_ownership_is_connection_and_settings_scoped() {
        let a = Arc::new(Store::default());
        let b = Arc::new(Store::default());
        let mut request = Request::parse(json!({"model":"m","input":"text"})).unwrap();
        let turn = identity::Turn::fresh(Uuid::new_v4());
        let session = |r: &Request| Session::new(r, &protocol::Options::new(r), &turn).unwrap();
        assert!(session(&request).is_none());
        request.official_connection = Arc::downgrade(&a);
        let original = session(&request).unwrap();
        assert!(original.matches(&session(&request).unwrap()));
        request.official_connection = Arc::downgrade(&b);
        assert!(!original.matches(&session(&request).unwrap()));
        request.official_connection = Arc::downgrade(&a);
        request.instructions = Some("other".into());
        assert!(!original.matches(&session(&request).unwrap()));
        drop(a);
        assert!(session(&request).is_none());
    }

    #[test]
    fn lite_sessions_do_not_match_different_initial_tools_or_effective_efforts() {
        let owner = Arc::new(Store::default());
        let turn = identity::Turn::fresh(Uuid::new_v4());
        let session = |description: &str, level: &str| {
            let mut request = Request::parse(json!({"model":tests_steer::LITE,
                "reasoning":{"effort":"low","context":"all_turns"},
                "tools":[{"type":"function","name":"a","description":description}],
                "input":[{"role":"user","content":"test"},
                    {"type":"additional_tools","role":"developer","tools":[{"type":"function","name":"a","description":"final"}]},
                    {"type":"configuration_update","reasoning":{"effort":level}}]})).unwrap();
            request.official_connection = Arc::downgrade(&owner);
            let resolved = request.with_history(&request.input).unwrap();
            let options = protocol::Options::for_history(&resolved, &request.input);
            assert!(options.layout.inline() && options.layout.updates);
            Session::new(&resolved, &options, &turn).unwrap().unwrap()
        };
        let first = session("initial", "high");
        assert!(first.matches(&session("initial", "high")));
        assert!(!first.matches(&session("other", "high")));
        assert!(!first.matches(&session("initial", "medium")));
    }

    #[tokio::test(start_paused = true)]
    async fn http_pool_is_scoped_bounded_and_retired_on_stop() {
        let pool = Pool::default();
        let cancel = CancellationToken::new();
        let proxy = ResolvedProxy::default();
        let account = Uuid::new_v4();
        let key = Uuid::new_v4();
        let add = |key, identity| {
            pool.http(
                Route {
                    account,
                    key,
                    identity,
                },
                &proxy,
                &cancel,
            )
            .unwrap()
        };
        add(key, [1; 32]);
        add(key, [1; 32]);
        add(key, [2; 32]);
        add(Uuid::new_v4(), [1; 32]);
        assert_eq!(pool.clients.lock().unwrap().len(), 3);
        for _ in 0..LIMIT {
            add(Uuid::new_v4(), [1; 32]);
        }
        assert_eq!(pool.clients.lock().unwrap().len(), LIMIT);
        pool.retire(account);
        cancel.cancel();
        add(key, [1; 32]);
        assert!(pool.clients.lock().unwrap().is_empty());
    }
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;
    use crate::responses::affinity::identity::{Body, Headers, Identity};
    use serde_json::json;

    fn fixture() -> Route {
        Route {
            account: Uuid::new_v4(),
            key: Uuid::new_v4(),
            identity: [1; 32],
        }
    }
    fn parse(data: Value) -> Identity {
        Body::parse(&data).resolve(Headers::default())
    }
    fn fields(thread: &str, turn: &str, window: &str) -> Identity {
        parse(
            json!({"client_metadata":{"session_id":"canary-root", "thread_id":thread,"turn_id":turn,"x-codex-window-id": window}}),
        )
    }
    #[tokio::test(start_paused = true)]
    async fn active_websocket_age_is_not_reset_by_returning_a_cursor() {
        let pool = Pool::default();
        let route = fixture();
        let owner = Arc::new(Store::default());
        let mut request = Request::parse(json!({"model":"m","input":"hello"})).unwrap();
        request.official_connection = Arc::downgrade(&owner);
        let turn = identity::Turn::fresh(Uuid::new_v4());
        let options = protocol::Options::new(&request);
        let session = || Session::new(&request, &options, &turn).unwrap().unwrap();
        let cursor =
            || Cursor::completed(&request.input, &json!({"id":"r","output":[]}), &turn).unwrap();
        let (channel, _peer) = tokio::io::duplex(256);
        let raw = dial::WebSocketConnection::from_raw_socket(
            codex_ws::MaybeTlsStream::Plain(Box::new(channel)),
            codex_ws::tungstenite::protocol::Role::Client,
            None,
        )
        .await;
        let socket = Connection::new(raw);
        let cancel = CancellationToken::new();
        tokio::time::advance(websocket::LIFETIME - Duration::from_secs(2)).await;
        pool.put(route.clone(), session(), cursor(), socket, &cancel);
        let (socket, _) = pool.take(&route, Some(&session()), Some("r")).unwrap();
        assert!(socket.check_submission().is_ok());
        tokio::time::advance(Duration::from_secs(1)).await;
        pool.put(route.clone(), session(), cursor(), socket, &cancel);
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(pool.take(&route, Some(&session()), Some("r")).is_none());
        assert!(pool.sockets.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn compact_socket_requires_full_scope_and_expires_or_retires() {
        if !crate::native_cache::enabled() {
            return;
        }
        let route = fixture();
        let group = Uuid::new_v4();
        let pool = Pool::default();
        let make = |input: Value| {
            let body = json!({"model":"m","input":input,"stream":true,"prompt_cache_key":"local","client_metadata":{"thread_id":"local"}});
            let mut r = Request::parse(body.clone()).unwrap();
            r.official_identity = Some(parse(body));
            r.client_session = r.official_identity.unwrap().own;
            r
        };
        let first = make(json!("text"));
        let compact = make(json!([first.input[0],{"type":"compaction_trigger"}]));
        let turn = pool
            .identities
            .begin(&route, Uuid::new_v4(), first.official_identity, None);
        let window = turn.context_window();
        let options = protocol::Options::new(&first);
        let value = serde_json::to_value(&options).unwrap();
        let put = async |cancel: CancellationToken| {
            let (channel, peer) = tokio::io::duplex(128);
            let socket = dial::WebSocketConnection::from_raw_socket(
                codex_ws::MaybeTlsStream::Plain(Box::new(channel)),
                codex_ws::tungstenite::protocol::Role::Client,
                None,
            )
            .await;
            let session = Session::generation(&first, &options, &turn, group)
                .unwrap()
                .unwrap();
            let cursor = Cursor::completed(
                &first.input,
                &json!({"id":"resp_previous","output":[]}),
                &turn,
            )
            .unwrap();
            pool.put(
                route.clone(),
                session,
                cursor,
                Connection::new(socket),
                &cancel,
            );
            peer
        };
        let take = |route: &Route, group: Uuid, request: &Request, window: &str| {
            pool.take_compact(route, group, request, &request.input, window, &value)
                .unwrap()
        };
        let stop = CancellationToken::new();
        stop.cancel();
        let _ = put(stop).await;
        assert!(pool.sockets.lock().unwrap().is_empty());
        let _peer = put(CancellationToken::new()).await;
        for other in [
            Route {
                account: Uuid::new_v4(),
                ..route.clone()
            },
            Route {
                key: Uuid::new_v4(),
                ..route.clone()
            },
            Route {
                identity: [7; 32],
                ..route.clone()
            },
        ] {
            assert!(take(&other, group, &compact, &window).is_none());
        }
        assert!(take(&route, Uuid::new_v4(), &compact, &window).is_none());
        assert!(take(&route, group, &compact, "other").is_none());
        let mut changed = compact.clone();
        changed.previous = Some("resp_foreign".into());
        assert!(take(&route, group, &changed, &window).is_none());
        let ws = Arc::new(Store::default());
        changed = compact.clone();
        changed.official_connection = Arc::downgrade(&ws);
        assert!(take(&route, group, &changed, &window).is_none());
        changed = compact.clone();
        changed.compact_endpoint = true;
        assert!(take(&route, group, &changed, &window).is_none());
        assert!(take(&route, group, &compact, &window).is_some());
        assert!(take(&route, group, &compact, &window).is_none());
        let _peer = put(CancellationToken::new()).await;
        tokio::time::advance(IDLE).await;
        assert!(take(&route, group, &compact, &window).is_none());
        let _peer = put(CancellationToken::new()).await;
        pool.retire(route.account);
        assert!(pool.sockets.lock().unwrap().is_empty());
    }

    #[test]
    fn turn_headers_are_per_request_not_websocket_defaults() {
        let mut raw = axum::http::HeaderMap::new();
        raw.insert(
            "x-codex-turn-metadata",
            r#"{"session_id":"s","turn_id":"a"}"#.parse().unwrap(),
        );
        raw.insert("x-codex-window-id", "s:0".parse().unwrap());
        let headers = Headers::parse(&raw);
        let body = Body::default();
        let http = body.resolve_for_transport(headers, false);
        let ws = body.resolve_for_transport(headers, true);
        assert!(http.turn.is_some());
        assert!(ws.turn.is_none());
        assert!(ws.window.is_some());
        assert_eq!(http.session, ws.session);
        let frame = Body::parse(&json!({"client_metadata":{"turn_id":"b"}}))
            .resolve_for_transport(headers, true);
        assert!(frame.turn.is_some());
        assert_ne!(frame.turn, http.turn);
        raw.append(
            "x-codex-turn-metadata",
            r#"{"turn_id":"b"}"#.parse().unwrap(),
        );
        raw.append("x-codex-window-id", "s:1".parse().unwrap());
        let ambiguous = body.resolve_for_transport(Headers::parse(&raw), false);
        assert!(ambiguous.turn.is_none() && ambiguous.window.is_none());
    }

    #[test]
    fn compact_rejects_conflicting_secondary_window_hint() {
        let registry = identity::Registry::default();
        let route = fixture();
        let install = Uuid::new_v4();
        let mut identity = fields("own", "turn", "same-window");
        identity.window_context = Some([1; 32]);
        registry.begin(&route, install, Some(identity), None);
        assert!(
            registry
                .compaction_scope(&route, install, Some(identity))
                .is_some()
        );
        identity.window_context = Some([2; 32]);
        assert!(
            registry
                .compaction_scope(&route, install, Some(identity))
                .is_none()
        );
    }

    #[test]
    fn root_child_turn_and_window_have_independent_lifetimes() {
        let registry = identity::Registry::default();
        let route = fixture();
        let install = Uuid::new_v4();
        let start = |thread, turn, window| {
            registry.begin(&route, install, Some(fields(thread, turn, window)), None)
        };
        let first = start("canary-root", "canary-1", "canary-root:42");
        let repeat = start("canary-root", "canary-1", "canary-root:42");
        let next = start("canary-root", "canary-2", "canary-root:42");
        assert_eq!(first.session(), first.thread());
        assert_eq!(first.window(), format!("{}:0", first.thread()));
        assert_eq!(first.turn_json(), repeat.turn_json());
        assert_eq!(next.thread(), first.thread());
        assert_eq!(
            first.metadata()["root_turn_id"],
            first.metadata()["turn_id"]
        );
        assert_ne!(first.metadata()["turn_id"], next.metadata()["turn_id"]);
        assert!(!first.metadata().to_string().contains("canary"));
        let decode = |v: &identity::Turn| serde_json::from_str::<Value>(&v.turn_json()).unwrap();
        for key in ["session_id", "thread_id", "turn_id", "context_window_id"] {
            assert_eq!(
                Uuid::parse_str(decode(&first)[key].as_str().unwrap())
                    .unwrap()
                    .get_version_num(),
                7
            );
        }
        let child = start("canary-child", "canary-sub", "canary-child:0");
        assert_ne!(child.thread(), first.thread());
        assert_eq!(child.session(), first.session());
        assert!(child.metadata().get("root_turn_id").is_none());
        let advanced = start("canary-root", "canary-2", "canary-root:999");
        assert_eq!(advanced.thread(), next.thread());
        assert_eq!(advanced.window(), format!("{}:1", first.thread()));
        assert_ne!(advanced.scope(), next.scope());
        assert_eq!(
            decode(&first)["context_window_id"],
            decode(&next)["context_window_id"]
        );
        assert_ne!(
            decode(&advanced)["context_window_id"],
            decode(&next)["context_window_id"]
        );
    }
    #[tokio::test(start_paused = true)]
    async fn alternate_window_hints_are_local_changes_not_caller_counters() {
        let route = fixture();
        let install = Uuid::new_v4();
        for (name, a, b) in [
            ("window_number", json!(42), json!(903)),
            ("context_window_id", json!("first"), json!("second")),
        ] {
            let registry = identity::Registry::default();
            let id = |hint: &Value| {
                Some(parse(json!({"client_metadata":{"thread_id":"child",
                "x-codex-turn-metadata":json!({(name):hint}).to_string()}})))
            };
            let first = registry.begin(&route, install, id(&a), None);
            assert!(registry.compaction_scope(&route, install, id(&b)).is_none());
            let next = registry.begin(&route, install, id(&b), None);
            assert_eq!(first.session(), next.session());
            assert_eq!(next.window(), format!("{}:1", first.thread()));
            assert_eq!(
                next.window(),
                registry.begin(&route, install, id(&b), None).window()
            );
        }
        for invalid in [json!(-1), json!(4294967296_u64), json!("42"), json!(1.5)] {
            assert!(
                parse(json!({"client_metadata":{"window_number":invalid}}))
                    .window_number
                    .is_none()
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn only_adopting_the_issued_summary_advances_an_unmarked_window() {
        let registry = identity::Registry::default();
        let route = fixture();
        let install = Uuid::new_v4();
        let id = Some(parse(json!({"client_metadata":{"thread_id":"child"}})));
        let begin = |digest| registry.begin(&route, install, id, digest);
        let window = || {
            registry
                .compaction_scope(&route, install, id)
                .unwrap()
                .context_window
                .unwrap()
        };
        let first = begin(None);
        let original = window();
        let issued = [8; 32];
        registry.remember_summary(&original, issued);
        assert_eq!(begin(None).window(), first.window());
        assert_eq!(begin(Some([9; 32])).window(), first.window());
        let other = Route {
            key: Uuid::new_v4(),
            ..route.clone()
        };
        let foreign = registry.begin(&other, install, id, Some(issued));
        assert_ne!(first.session(), foreign.session());
        assert!(foreign.window().ends_with(":0"));
        let next = begin(Some(issued));
        assert_eq!(next.thread(), first.thread());
        assert!(next.window().ends_with(":1"));
        assert_ne!(original, window());
        registry.remember_summary(&original, issued);
        assert_eq!(begin(Some(issued)).window(), next.window());
        // Learn a new explicit hint, then change it together with the summary.
        let marked = |w| Some(fields("child", "t", w));
        let before = registry.begin(&route, install, marked("w0"), None);
        let scope = registry
            .compaction_scope(&route, install, marked("w0"))
            .unwrap();
        registry.remember_summary(&scope.context_window.unwrap(), issued);
        let changed = registry.begin(&route, install, marked("w1"), Some(issued));
        assert_eq!(before.thread(), changed.thread());
        assert!(changed.window().ends_with(":1"));
        assert_eq!(
            registry
                .begin(&route, install, marked("w1"), Some(issued))
                .window(),
            changed.window()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn compaction_reads_only_the_current_route_and_window() {
        let registry = identity::Registry::default();
        let route = fixture();
        let install = Uuid::new_v4();
        let old = Some(fields("child", "a", "window-1"));
        let new = Some(fields("child", "b", "window-2"));
        let lookup = |id| registry.compaction_scope(&route, install, id);
        assert!(lookup(old).is_none());
        let first = registry.begin(&route, install, old, None);
        let scope = lookup(old).unwrap();
        assert_ne!(scope.session, scope.thread);
        assert_eq!(scope.session, first.session());
        assert_eq!(scope.thread, first.thread());
        assert_eq!(scope.number, 0);
        assert!(lookup(None).is_none());
        assert!(lookup(new).is_none());
        assert!(
            registry
                .compaction_scope(&route, Uuid::new_v4(), old)
                .is_none()
        );
        assert!(
            registry
                .compaction_scope(
                    &Route {
                        key: Uuid::new_v4(),
                        ..route.clone()
                    },
                    install,
                    old
                )
                .is_none()
        );
        let resumed = registry.begin(&route, install, new, None);
        assert_eq!(first.session(), resumed.session());
        assert_eq!(first.thread(), resumed.thread());
        assert!(lookup(old).is_none());
        let updated = lookup(new).unwrap();
        assert_eq!(updated.number, 1);
        assert_ne!(scope.context_window, updated.context_window);
        tokio::time::advance(Duration::from_secs(1801)).await;
        assert!(lookup(new).is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn mapped_thread_is_scoped_and_expires() {
        let registry = identity::Registry::default();
        let route = fixture();
        let install = Uuid::new_v4();
        let input = Some(fields("canary-root", "canary-1", "canary-root:42"));
        let run = |r: &Route| registry.begin(r, install, input, None).session();
        let first = run(&route);
        for other in [
            Route {
                account: Uuid::new_v4(),
                ..route.clone()
            },
            Route {
                key: Uuid::new_v4(),
                ..route.clone()
            },
            Route {
                identity: [2; 32],
                ..route.clone()
            },
        ] {
            assert_ne!(first, run(&other));
        }
        assert_ne!(
            first,
            registry
                .begin(&route, Uuid::new_v4(), input, None)
                .session()
        );
        assert_ne!(
            first,
            identity::Registry::default()
                .begin(&route, install, input, None)
                .session()
        );
        assert_eq!(first, run(&route));
        registry.retire(route.account);
        let restarted = run(&route);
        assert_ne!(first, restarted);
        tokio::time::advance(Duration::from_secs(1801)).await;
        assert_ne!(restarted, run(&route));
    }
    #[test]
    fn ambiguous_or_anonymous_requests_do_not_share_a_thread() {
        let registry = identity::Registry::default();
        let route = fixture();
        let install = Uuid::new_v4();
        for data in [
            json!({}),
            json!({"prompt_cache_key":"canary"}),
            json!({"session_id":"a","conversation_id":"b"}),
            json!({"thread_id":"a","parent_thread_id":"a"}),
        ] {
            let input = Some(parse(data));
            let a = registry.begin(&route, install, input, None);
            let b = registry.begin(&route, install, input, None);
            assert_ne!(a.thread(), b.thread());
        }
    }
}

#[cfg(test)]
mod latency;
