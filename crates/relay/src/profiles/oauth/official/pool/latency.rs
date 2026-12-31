//! Optional loopback measurement. No credentials, model, TLS, or Internet access.
use super::*;
use axum::{
    Router,
    extract::ws::{Message as Reply, WebSocket, WebSocketUpgrade},
    routing::get,
};
use codex_ws::tungstenite::Message;
use futures_util::{SinkExt, future::join_all};
use serde_json::json;

async fn upstream(mut socket: WebSocket) {
    let mut previous = None;
    while let Some(Ok(Reply::Text(text))) = socket.recv().await {
        let req: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(req["previous_response_id"].as_str(), previous.as_deref());
        let id = Uuid::new_v4().to_string();
        let answer = json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]});
        for event in [
            json!({"type":"response.output_text.delta","delta":"ok"}),
            json!({"type":"response.completed","response":{"id":id,"output":[answer],"status":"completed"}}),
        ] {
            socket
                .send(Reply::Text(event.to_string().into()))
                .await
                .unwrap();
        }
        previous = Some(id);
    }
}

struct Sample {
    reused: bool,
    setup: Duration,
    delta: Duration,
}

async fn sample(
    pool: &Pool,
    route: &Route,
    api: &codex_api::Provider,
    req: &mut Request,
) -> Sample {
    let start = Instant::now();
    let mut turn = identity::Turn::fresh(Uuid::nil());
    let options = protocol::Options::for_history(req, &req.input);
    let session = Session::new(req, &options, &turn).unwrap().unwrap();
    let idle = pool.take(route, Some(&session), req.previous.as_deref());
    let (mut socket, input, previous) = match websocket::resume(idle, &req.input).unwrap() {
        Some((socket, cursor)) => {
            let delta = &req.input[cursor.end..];
            turn.resume(&cursor.turn, delta);
            (socket, delta, Some(cursor.id))
        }
        None => {
            let socket = websocket::connect(
                api,
                &ResolvedProxy::default(),
                websocket::Mode::Auto,
                &mut turn,
                false,
            )
            .await
            .unwrap()
            .unwrap();
            (socket, req.input.as_slice(), None)
        }
    };
    let setup = start.elapsed();
    assert_eq!(
        input.len(),
        if req.previous.is_some() && previous.is_none() {
            3
        } else {
            1
        }
    );
    let frame = options
        .frame(api, input, previous.as_deref(), &turn)
        .unwrap();
    socket.raw.send(Message::Text(frame.into())).await.unwrap();
    let first = socket.raw.next().await.unwrap().unwrap();
    let delta = start.elapsed();
    assert_eq!(
        serde_json::from_str::<Value>(first.to_text().unwrap()).unwrap()["delta"],
        "ok"
    );
    let last = socket.raw.next().await.unwrap().unwrap();
    let completed: Value = serde_json::from_str(last.to_text().unwrap()).unwrap();
    let response = &completed["response"];
    let cursor = Cursor::completed(&req.input, response, &turn).unwrap();
    req.previous = Some(cursor.id.clone());
    req.input.push(response["output"][0].clone());
    req.input.push(
        json!({"type":"message","role":"user","content":[{"type":"input_text","text":"next"}]}),
    );
    pool.put(
        route.clone(),
        session,
        cursor,
        socket,
        &CancellationToken::new(),
    );
    Sample {
        reused: previous.is_some(),
        setup,
        delta,
    }
}

fn report(n: usize, phase: &str, samples: &[Sample]) {
    let percentile = |mut values: Vec<Duration>, pct: usize| {
        values.sort_unstable();
        values[(values.len() * pct).div_ceil(100) - 1].as_micros()
    };
    let setup = percentile(samples.iter().map(|s| s.setup).collect(), 50);
    let first = |pct| percentile(samples.iter().map(|s| s.delta).collect(), pct);
    let hits = samples.iter().filter(|s| s.reused).count();
    println!(
        "lanes={n} phase={phase} reused={hits}/{} setup_p50_us={setup} first_delta_p50_us={} first_delta_p95_us={}",
        samples.len(),
        first(50),
        first(95)
    );
}

#[tokio::test]
#[ignore = "explicit local WebSocket performance measurement"]
async fn loopback_latency() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = protocol::provider(
        format!("http://{}", listener.local_addr().unwrap()),
        Default::default(),
    );
    let app = Router::new().route(
        "/responses",
        get(|ws: WebSocketUpgrade| async move { ws.on_upgrade(upstream) }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let route = Route {
        account: Uuid::new_v4(),
        key: Uuid::new_v4(),
        identity: [0; 32],
    };
    let base =
        Request::parse(json!({"model":"test-model","input":"hello","reasoning":{"effort":"low"}}))
            .unwrap();
    for n in [1, 8, LIMIT, LIMIT + 16] {
        let mut cold = Vec::new();
        let mut next = Vec::new();
        for _ in 0..10 {
            let pool = Pool::default();
            let owners: Vec<_> = (0..n).map(|_| Arc::new(Store::default())).collect();
            let mut lanes: Vec<_> = owners
                .iter()
                .map(|owner| {
                    let mut req = base.clone();
                    req.official_connection = Arc::downgrade(owner);
                    req
                })
                .collect();
            for (expected, results) in [(0, &mut cold), (n.min(LIMIT), &mut next)] {
                let pending =
                    join_all(lanes.iter_mut().map(|req| sample(&pool, &route, &api, req)));
                let wave = tokio::time::timeout(Duration::from_secs(5), pending)
                    .await
                    .unwrap();
                assert_eq!(wave.iter().filter(|s| s.reused).count(), expected);
                results.extend(wave);
            }
        }
        report(n, "cold", &cold);
        report(n, "followup", &next);
    }
    server.abort();
}
