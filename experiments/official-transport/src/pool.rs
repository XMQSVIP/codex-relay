//! Idle connections only. Checkout transfers exclusive ownership of a socket to the
//! request future, so dropping or cancelling it always discards the in-flight socket.
use super::*;
use crate::{app_server_proxy::ResolvedProxy, profiles::warm::digest, responses::Store};
use codex_websocket_client::WebSocketConnection;
use std::{
    collections::VecDeque,
    sync::{Mutex, Weak},
};
use tokio::time::Instant;

const IDLE: Duration = Duration::from_secs(60);
const LIMIT: usize = 32;

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Route {
    pub(super) account: Uuid,
    key: Uuid,
    identity: [u8; 32],
}
impl Route {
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
            input_len: input.len(),
            end: input.len() + output.len(),
            history: digest(&(input, output))?,
        })
    }
    pub(super) fn matches(&self, history: &[Value]) -> Result<bool> {
        let Some(prefix) = history.get(..self.end) else {
            return Ok(false);
        };
        Ok(self.history == digest(&prefix.split_at(self.input_len))?)
    }
}

pub(super) struct Session {
    owner: Weak<Store>,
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
            owner: request.official_connection.clone(),
            options: digest(&(request.client_session, turn.scope(), options))?,
        }))
    }
    fn matches(&self, other: &Self) -> bool {
        self.owner.ptr_eq(&other.owner) && self.options == other.options
    }
}
struct IdleSocket {
    route: Route,
    session: Session,
    cursor: Cursor,
    socket: WebSocketConnection,
    since: Instant,
}
#[derive(Default)]
pub(in crate::profiles) struct Pool {
    pub(super) identities: identity::Registry,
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
    ) -> Option<(WebSocketConnection, Cursor)> {
        let (session, previous) = (session?, previous?);
        let mut pool = self.sockets.lock().unwrap();
        let at = pool.iter().position(|s| {
            s.since.elapsed() < IDLE
                && s.route == *route
                && s.session.matches(session)
                && s.cursor.id == previous
        })?;
        let idle = pool.remove(at)?;
        Some((idle.socket, idle.cursor))
    }
    pub(super) fn put(
        &self,
        route: Route,
        session: Session,
        cursor: Cursor,
        socket: WebSocketConnection,
        cancel: &CancellationToken,
    ) {
        let mut pool = self.sockets.lock().unwrap();
        if cancel.is_cancelled() || session.owner.strong_count() == 0 {
            return;
        }
        if pool.len() >= LIMIT {
            pool.pop_front();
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
                        pool.identities.prune();
                        pool.sockets.lock().unwrap().retain(|s|s.since.elapsed()<IDLE && s.session.owner.strong_count()>0);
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
    fn root_child_turn_and_window_have_independent_lifetimes() {
        let registry = identity::Registry::default();
        let route = fixture();
        let install = Uuid::new_v4();
        let start = |thread, turn, window| {
            registry.begin(&route, install, Some(fields(thread, turn, window)))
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
    async fn mapped_thread_is_scoped_and_expires() {
        let registry = identity::Registry::default();
        let route = fixture();
        let install = Uuid::new_v4();
        let input = Some(fields("canary-root", "canary-1", "canary-root:42"));
        let run = |r: &Route| registry.begin(r, install, input).session();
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
            registry.begin(&route, Uuid::new_v4(), input).session()
        );
        assert_ne!(
            first,
            identity::Registry::default()
                .begin(&route, install, input)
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
            let a = registry.begin(&route, install, input);
            let b = registry.begin(&route, install, input);
            assert_ne!(a.thread(), b.thread());
        }
    }
}
