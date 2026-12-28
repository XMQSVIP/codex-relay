//! Native client sessions: RPC only. Model HTTP/TLS/WebSocket traffic is owned by app-server.
mod callback;
mod goals;
mod history;
mod options;
mod queue;
use crate::{
    admin::AdminState,
    error::{Error, Result},
    operations::{ClientAccess, Feature},
    provider::Provider,
    rpc::Rpc,
    streaming::{CLIENT_WRITE_TIMEOUT, StreamSummary},
};
use axum::{
    extract::{
        Extension, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    response::Response,
};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::HashMap, path::Path, sync::Arc, time::Duration};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Start {
    model: String,
    #[serde(default, rename = "dynamicTools")]
    tools: Vec<Value>,
    #[serde(default, rename = "capabilities")]
    features: Vec<crate::operations::Feature>,
    #[serde(default, rename = "developerInstructions")]
    instructions: Option<String>,
    #[serde(default, rename = "requestUserInput")]
    questions: bool,
}
fn invalid() -> Error {
    Error::new("INVALID_INPUT", "原生会话消息格式或操作不支持。")
}
fn start_params(value: &Value) -> Result<Start> {
    crate::media::budget(value, 1024 * 1024)?;
    if value["method"] != "thread/start" || !(value["id"].is_string() || value["id"].is_number()) {
        return Err(invalid());
    }
    let mut s: Start = serde_json::from_value(value["params"].clone()).map_err(|_| invalid())?;
    if s.model.is_empty() || s.model.len() > 256 || s.tools.len() > 128 {
        return Err(invalid());
    }
    s.tools = crate::protocol_tools::from_native(&s.tools)?;
    if s.tools.iter().any(|t| t["type"] == "namespace")
        && !s
            .features
            .contains(&crate::operations::Feature::NamespacedTools)
    {
        s.features.push(crate::operations::Feature::NamespacedTools);
    }
    Ok(s)
}
pub(crate) fn required_features(start: &Value) -> Result<Vec<crate::operations::Feature>> {
    Ok(start_params(start)?.features)
}

fn validate_parts(parts: &Value, features: &[Feature], tool: bool) -> Result<()> {
    let items = parts.as_array().ok_or_else(invalid)?;
    if !tool && (items.is_empty() || items.len() > 1024) {
        return Err(invalid());
    }
    for item in items {
        let allowed: &[&str] = match (tool, item["type"].as_str()) {
            (false, Some("text")) if item["text"].is_string() => &["type", "text", "text_elements"],
            (true, Some("inputText")) if item["text"].is_string() => &["type", "text"],
            (false, Some("image"))
                if features.contains(&Feature::ImageInput) && item["url"].is_string() =>
            {
                &["type", "url", "detail"]
            }
            (true, Some("inputImage"))
                if features.contains(&Feature::ImageInput) && item["imageUrl"].is_string() =>
            {
                &["type", "imageUrl"]
            }
            (false, Some("audio"))
                if features.contains(&Feature::AudioInput) && item["url"].is_string() =>
            {
                &["type", "url"]
            }
            (true, Some("inputAudio"))
                if features.contains(&Feature::AudioInput) && item["audioUrl"].is_string() =>
            {
                &["type", "audioUrl"]
            }
            _ => return Err(invalid()),
        };
        if item
            .as_object()
            .is_none_or(|m| m.keys().any(|k| !allowed.contains(&k.as_str())))
        {
            return Err(invalid());
        }
    }
    // Validates all media URLs and counts decoded bytes separately from text.
    crate::media::budget(
        parts,
        if tool {
            crate::media::BODY_LIMIT
        } else {
            1024 * 1024
        },
    )?;
    Ok(())
}
fn validate_reply(result: &Value, features: &[Feature]) -> Result<()> {
    let fields = result
        .as_object()
        .filter(|m| m.len() == 2)
        .ok_or_else(invalid)?;
    match result["success"].as_bool() {
        Some(_) if fields.contains_key("contentItems") => {
            validate_parts(&result["contentItems"], features, true)
        }
        Some(true) if fields.contains_key("structuredContent") => Ok(()),
        Some(false) if result["errorMessage"].is_string() => Ok(()),
        _ => Err(invalid()),
    }
}

pub async fn endpoint(
    State(state): State<Arc<AdminState>>,
    Extension(access): Extension<ClientAccess>,
    Extension(context): Extension<crate::execution::RequestContext>,
    headers: axum::http::HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let client_agent = crate::client_api::client_user_agent(&headers).map(str::to_owned);
    ws.max_message_size(crate::media::BODY_LIMIT)
        .max_frame_size(crate::media::BODY_LIMIT)
        .on_upgrade(move |socket| async move {
            let task = state.tasks.clone().spawn(socket_session(
                socket,
                state,
                access,
                context,
                client_agent,
            ));
            let _ = task.await;
        })
}
async fn emit(tx: &mpsc::Sender<Value>, v: Value) -> Result<()> {
    tokio::time::timeout(CLIENT_WRITE_TIMEOUT, tx.send(v))
        .await
        .map_err(|_| Error::new("STREAM_BACKPRESSURE", "客户端读取超时。"))?
        .map_err(|_| Error::new("STREAM_CONSUMER_CLOSED", "客户端已断开。"))
}
fn bridge_error(id: uuid::Uuid, error: &Error) -> Value {
    json!({"method":"bridge/error","params":{
        "code":error.code,"message":error.message,"requestId":id
    }})
}
async fn socket_session(
    socket: WebSocket,
    state: Arc<AdminState>,
    access: ClientAccess,
    context: crate::execution::RequestContext,
    client_agent: Option<String>,
) {
    let cancel = state.shutdown.child_token();
    let (mut sink, mut stream) = socket.split();
    let (tx, mut rx) = mpsc::channel::<Value>(16);
    let (in_tx, mut incoming) = mpsc::channel::<Value>(2);
    let debug = std::sync::Arc::new(std::sync::Mutex::new(crate::debug_capture::Capture::new(
        state.operations.clone(),
        context.id,
        "websocket",
    )));
    let read_debug = debug.clone();
    let policy = state.access.clone();
    let errors = tx.clone();
    let read_cancel = cancel.clone();
    let files = state.files.clone();
    let ops = state.operations.clone();
    let caller = access.clone();
    let reader = tokio::spawn(async move {
        while let Some(Ok(message)) = stream.next().await {
            match message {
                Message::Text(text) => match serde_json::from_str::<Value>(&text) {
                    Ok(mut v) => {
                        // A changed allowlist applies to new turns, without blocking
                        // interrupts or client tool results for a turn already running.
                        if v["method"].is_string()
                            && !matches!(
                                v["method"].as_str(),
                                Some("turn/interrupt" | "session/close")
                            )
                            && let Err(error) = policy.check_user_agent(client_agent.as_deref())
                        {
                            if emit(&errors, bridge_error(context.id, &error))
                                .await
                                .is_err()
                            {
                                break;
                            }
                            continue;
                        }
                        if let Some(capture) = &mut *read_debug.lock().unwrap() {
                            capture.request_frame(&v);
                        }
                        #[cfg(test)]
                        crate::wire_capture::record_native_frame("received", &v);
                        if matches!(
                            v["method"].as_str(),
                            Some("turn/start" | "turn/settings/update")
                        ) && v["params"].is_object()
                        {
                            if let Err(err) = ops.apply_model_mapping(&caller, &mut v["params"]) {
                                if emit(&errors, bridge_error(context.id, &err)).await.is_err() {
                                    break;
                                }
                                continue;
                            }
                            for field in ["serviceTier", "serviceTierForTurn"] {
                                if v["params"][field] == "fast" {
                                    v["params"][field] = json!("priority");
                                }
                            }
                            if caller.fast_mode {
                                v["params"]["serviceTier"] = json!("priority");
                                if v["method"] == "turn/start" {
                                    v["params"]["serviceTierForTurn"] = json!("priority");
                                }
                            }
                        }
                        if let Err(err) = files.native(&caller, &mut v) {
                            if emit(&errors, bridge_error(context.id, &err)).await.is_err() {
                                break;
                            }
                            continue;
                        }
                        if in_tx.send(v).await.is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                },
                Message::Ping(_) | Message::Pong(_) => {}
                _ => break,
            }
        }
        read_cancel.cancel();
    });
    let write_debug = debug.clone();
    let write_cancel = cancel.clone();
    let writer = tokio::spawn(async move {
        while let Some(v) = rx.recv().await {
            if let Some(capture) = &mut *write_debug.lock().unwrap() {
                capture.response_frame(&v);
            }
            tokio::select! {
                _ = write_cancel.cancelled() => break,
                sent = tokio::time::timeout(CLIENT_WRITE_TIMEOUT, sink.send(Message::Text(v.to_string().into()))) => {
                    if !matches!(sent, Ok(Ok(()))) { break; }
                }
            }
        }
        let _ = tokio::time::timeout(Duration::from_secs(5), sink.close()).await;
        write_cancel.cancel();
    });
    let mut original = None;
    let result=async {
        let start=tokio::select! { _=cancel.cancelled()=>return Err(Error::new("STREAM_CANCELLED","会话已取消。")), r=tokio::time::timeout(Duration::from_secs(15),incoming.recv())=>r.map_err(|_|invalid())?.ok_or_else(invalid)? };
        original=Some(crate::operations::request_content::request_snapshot(&start));
        let mut start = start;
        let original_model = match start.get_mut("params") {
            Some(params) => state.operations.apply_model_mapping(&access, params)?,
            None => None,
        };
        let s=start_params(&start)?;
        if !access.allows(&s.model){return Err(Error::new("MODEL_NOT_ALLOWED","此密钥未授权该模型。"));}
        let lease=tokio::select! { _=cancel.cancelled()=>return Err(Error::new("STREAM_CANCELLED","会话已取消。")), r=state.operations.acquire_inference(&access,crate::operations::RoutingRequest{id:context.id,original_model,original_reasoning_effort:None,model:s.model.clone(),streaming:true,compaction:None,endpoint:context.endpoint.clone(),client_transport:Some("ws".into()),reasoning_effort:None,service_tier:None,user_agent:context.user_agent.clone(),subagent_kind:context.subagent_kind.clone(),features:s.features.clone(),class:crate::operations::RequestClass::NativeSession,soft_affinity:None,parent_affinity:None})=>r? };
        let access = lease.dispatched_access(access);
        let account=lease.account_id.ok_or_else(invalid)?;
        let provider=lease.provider.clone().ok_or_else(invalid)?;
        if let Err(e)=state.operations.check_active_inference_route(lease.request_id(),account,&access,&provider,&s.model){return lease.complete(Err(e));}
        let _registration = state.profiles.register_inference(account,cancel.clone())?;
        let job=crate::inference::RequestJob{request_id:lease.request_id(),account,access,provider,model:s.model};
        let result=state.profiles.direct_session(&job,&state.operations,start,&mut incoming,tx.clone(),cancel.clone()).await;
        let error=result.error();
        lease.finish_execution(&result,None)?;
        match error {Some(e)=>Err(e),None=>Ok(())}
    }.await;
    if result.is_ok() {
        if let Some(capture) = &mut *debug.lock().unwrap() {
            capture.complete();
        }
    }
    if let Err(e) = result {
        let response = bridge_error(context.id, &e);
        let _ = state.operations.record_failure_content(
            context.id,
            original.as_ref(),
            &response,
            "websocket",
            None,
        );
        let _ = emit(&tx, response).await;
    }
    drop(tx);
    reader.abort();
    let _ = reader.await;
    let _ = writer.await;
}

#[allow(clippy::too_many_arguments)]
pub async fn run(
    rpc: &Rpc,
    provider: &Provider,
    cwd: &Path,
    start: Value,
    incoming: &mut mpsc::Receiver<Value>,
    outgoing: mpsc::Sender<Value>,
    cancel: CancellationToken,
) -> Result<StreamSummary> {
    run_with_turn_check(
        rpc,
        provider,
        cwd,
        start,
        incoming,
        outgoing,
        cancel,
        |target| {
            if target == provider.model {
                Ok(())
            } else {
                Err(invalid())
            }
        },
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_with_turn_check(
    rpc: &Rpc,
    provider: &Provider,
    cwd: &Path,
    start: Value,
    incoming: &mut mpsc::Receiver<Value>,
    outgoing: mpsc::Sender<Value>,
    cancel: CancellationToken,
    check_turn: impl Fn(&str) -> Result<()> + Sync,
) -> Result<StreamSummary> {
    let request = start_params(&start)?;
    if request.features.contains(&Feature::AudioInput) {
        tokio::select! {
            _ = cancel.cancelled() => return Err(Error::new("STREAM_CANCELLED","会话已取消。")),
            check = crate::responses::verify_audio(rpc, &request.model) => check?,
        }
    }
    let dynamic = crate::protocol_tools::native(&request.tools);
    let mut params = thread_params(provider, cwd, dynamic, request.instructions.as_deref())?;
    params["config"]["features.step_model_switching"] = json!(true);
    params["config"]["review_model"] = json!(provider.model);
    let mut model = request.model.clone();
    let mut queue = queue::Queue::default();
    let mut history = history::History::default();
    let mut goals = goals::Goals::default();
    let mut events = rpc.subscribe_session();
    rpc.enable_client_tools();
    if request.questions {
        rpc.enable_user_questions();
        params["config"]["tools.experimental_request_user_input.enabled"] = json!(true);
    }
    if request.features.contains(&Feature::WebSearch) {
        params["config"]["web_search"] = json!("live");
    }
    if request.features.contains(&Feature::ImageGeneration) {
        params["config"]["features.image_generation"] = json!(true);
    }
    let started = rpc.request("thread/start", params.clone()).await?;
    verify_policy(&started, provider)?;
    let mut thread = started["thread"]["id"]
        .as_str()
        .ok_or_else(invalid)?
        .to_owned();
    emit(&outgoing,json!({"id":start["id"],"result":{"thread":{"id":thread},"model":started["model"],"modelProvider":started["modelProvider"],"transport":"native-direct"}})).await?;
    history.open(&thread, &model);
    let mut active: Option<String> = None;
    let mut last_turn = String::new();
    let mut pending = HashMap::new();
    let mut usage = None;
    let mut response_model = None;
    let mut failed = false;
    let mut native_error = None;
    let mut interrupted = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1800);
    let result:Result<()>=async {
        loop {
            tokio::select! {
                biased;
                _=cancel.cancelled()=>return Err(Error::new("STREAM_CANCELLED","原生会话已取消。")),
                _=outgoing.closed()=>return Err(Error::new("STREAM_CONSUMER_CLOSED","客户端已断开。")),
                _=tokio::time::sleep_until(deadline)=>return Err(Error::new("NATIVE_SESSION_TIMEOUT","原生会话达到 30 分钟上限。")),
                event=events.recv()=>{
                    let mut event=event.map_err(crate::rpc::notifications::stream_error)?;
                    if event["params"]["item"]["type"]=="imageGeneration" && let Some(item)=event["params"]["item"].as_object_mut(){item.remove("savedPath");}
                    let method=event["method"].as_str().unwrap_or("");
                    if method=="bridge/callbackRejected" {return Err(Error::new("NATIVE_CALLBACK_DENIED","原生后端请求了未开放的服务器能力。"));}
                    if event["params"]["threadId"]!=thread {continue;}
                    if let Some(turn)=active.as_deref(){history.record(&thread,turn,&model,&event);}
                    if matches!(method,"item/tool/call"|"item/tool/requestUserInput") {
                        let p=&event["params"];
                        if active.is_none() || p["turnId"].as_str()!=active.as_deref() || pending.len()>=128 {return Err(Error::new("NATIVE_TOOL_SCOPE","原生工具回调不属于当前会话。"));}
                        let callback=match method{
                            "item/tool/call" if crate::protocol_tools::allows(&request.tools,p["namespace"].as_str(),p["tool"].as_str().unwrap_or(""))=>callback::Callback::Tool,
                            "item/tool/requestUserInput" if request.questions=>callback::Callback::questions(p)?,
                            _=>return Err(Error::new("NATIVE_TOOL_SCOPE","当前会话没有声明该回调。")),
                        };
                        if pending.insert(event["id"].to_string(),callback).is_some(){return Err(invalid());}
                    }
                    if method=="model/rerouted" && event["params"]["turnId"].as_str()==active.as_deref() {
                        if let Some(model)=crate::streaming::reported_model(&event["params"]["toModel"]) {response_model=Some(model);}
                    }
                    if method=="thread/tokenUsage/updated" {
                        let total=crate::streaming::Usage::parse(&event["params"]["tokenUsage"]["total"])?;
                        goals.usage(&thread,total.total_tokens);
                        usage=Some(history.usage(&thread,total)?);
                    }
                    if method=="turn/completed" {
                        if event["params"]["turn"]["id"].as_str()!=active.as_deref(){return Err(invalid());}
                        failed |= event["params"]["turn"]["status"]=="failed";
                        if event["params"]["turn"]["status"]=="failed"{native_error=Some(crate::execution::native_failure(&event["params"]["turn"]["error"]));}
                        interrupted |= event["params"]["turn"]["status"]=="interrupted";
                        active=None;pending.clear();rpc.clear_tool_callbacks();
                        if let Some(goal)=goals.finish(&thread){emit(&outgoing,json!({"method":"thread/goal/updated","params":{"threadId":thread,"goal":goal}})).await?;}
                    }
                    // Settle the terminal quota failure even if the client closes
                    // while receiving it. A new session must pass admission again.
                    if let Some(error) = &native_error
                        && (error.code == "UPSTREAM_RATE_LIMITED"
                            || error.code == "UPSTREAM_QUOTA_EXHAUSTED" && provider.is_chatgpt_account())
                    {
                        let _ = emit(&outgoing,event).await;
                        return Err(error.clone());
                    }
                    emit(&outgoing,event).await?;
                },
                _=rpc.closed()=>return Err(Error::new("RPC_CLOSED","原生后端已断开。")),
                message=incoming.recv()=>{
                    let mut message=message.ok_or_else(||Error::new("STREAM_CONSUMER_CLOSED","客户端已断开。"))?;
                    if message.get("method").is_none() {
                        let callback=pending.remove(&message["id"].to_string()).ok_or_else(||Error::new("NATIVE_TOOL_ID","工具回复标识不属于当前待处理回调。"))?;
                        crate::media::codex_audio_parts(message.pointer_mut("/result/contentItems"))?;
                        let result=&message["result"];
                        callback.validate(result,&request.features)?;
                        rpc.answer_tool(message["id"].clone(),result.clone()).await?;
                        continue;
                    }
                    let id=&message["id"];
                    if !(id.is_string()||id.is_number()){return Err(invalid());}
                    let method=message["method"].as_str().unwrap_or("");
                    let p=&message["params"];
                    if !matches!(method,"thread/resume"|"thread/archive"|"thread/unarchive") && !p["threadId"].is_null() && p["threadId"]!=thread{return Err(invalid());}
                    if history.archived(&thread) && !matches!(method,"session/close"|"thread/list"|"thread/resume"|"thread/unarchive"){return Err(invalid());}
                    match method {
                        "session/close"=>{emit(&outgoing,json!({"id":id,"result":{}})).await?;return Ok(());},
                        "thread/archive"|"thread/unarchive"=>{
                            if active.is_some()||!queue.empty(){return Err(invalid());}
                            options::fields(p,&[])?;
                            let target=p["threadId"].as_str().ok_or_else(invalid)?;
                            check_turn(&model)?;
                            check_turn(&history.model(target)?)?;
                            let result=history.archive(target,method=="thread/archive")?;
                            emit(&outgoing,json!({"id":id,"result":result})).await?;
                        }
                        "thread/list"|"thread/turns/list"|"thread/items/list"=>{
                            check_turn(&model)?;
                            let result=history.list(method,&thread,p)?;
                            emit(&outgoing,json!({"id":id,"result":result})).await?;
                        }
                        "thread/resume" | "thread/fork" | "thread/revert" | "thread/read"=>{
                            if active.is_some() || !queue.empty(){return Err(invalid());}
                            check_turn(&model)?;
                            if method=="thread/resume" {
                                options::fields(p,&["excludeTurns"])?;
                                let target=p["threadId"].as_str().ok_or_else(invalid)?;
                                let old=history.resume(target)?;
                                check_turn(&old)?;
                                model=old;
                                thread=target.to_owned();
                            }else if method=="thread/read" {options::fields(p,&["includeTurns"])?;}else {
                                options::fields(p,&["lastTurnId","beforeTurnId","ephemeral","excludeTurns"])?;
                                if p["ephemeral"]==false{return Err(invalid());}
                                thread=history.branch(rpc,provider,params.clone(),&thread,p,method=="thread/revert").await?;
                            }
                            let mut branch=history.summary(&thread)?;
                            if p["excludeTurns"]==true || method=="thread/read" && p["includeTurns"]!=true {branch["turns"]=json!([]);}
                            emit(&outgoing,json!({"id":id,"result":{"thread":branch,"model":model,"modelProvider":provider.id}})).await?;
                        }
                        "thread/goal/get"|"thread/goal/set"|"thread/goal/clear"=>{
                            if active.is_some()&&method!="thread/goal/get"{return Err(invalid());}
                            check_turn(&model)?;
                            let result=goals.edit(method,&thread,p)?;
                            emit(&outgoing,json!({"id":id,"result":result})).await?;
                            if method!="thread/goal/get" {
                                let update=if method=="thread/goal/set" {json!({"method":"thread/goal/updated","params":{"threadId":thread,"goal":result["goal"]}})}
                                  else{json!({"method":"thread/goal/cleared","params":{"threadId":thread}})};
                                emit(&outgoing,update).await?;
                            }
                        }
                        "thread/queue/add"|"thread/queue/list"|"thread/queue/update"|"thread/queue/delete"|"thread/queue/reorder"=>{
                            check_turn(&model)?;
                            let result=queue.edit(method,p,&request.features)?;
                            emit(&outgoing,json!({"id":id,"result":result})).await?;
                            if method!="thread/queue/list"{emit(&outgoing,json!({"method":"thread/queue/changed","params":{"threadId":thread}})).await?;}
                        }
                        "turn/steer"|"turn/settings/update"=>{
                            let turn=active.as_ref().ok_or_else(invalid)?;
                            let mut input=p.clone();
                            if method=="turn/steer"{
                                options::fields(p,&["expectedTurnId","input","clientUserMessageId"])?;
                                if !p["expectedTurnId"].is_null() && p["expectedTurnId"]!=*turn{return Err(invalid());}
                                validate_parts(&p["input"],&request.features,false)?;
                                input["expectedTurnId"]=json!(turn);
                            }else{
                                options::fields(p,&["turnId","effort","summary","serviceTier","model"])?;
                                if !p["turnId"].is_null() && p["turnId"]!=*turn{return Err(invalid());}
                                input["turnId"]=json!(turn);
                            }
                            let target=p["model"].as_str().unwrap_or(&model).to_owned();
                            check_turn(&target)?;
                            options::settings(rpc,p,&target,&request.features,target!=model).await?;
                            input["threadId"]=json!(thread);
                            let result=rpc.request_checked(method,input,||check_turn(&target)).await?;
                            if method=="turn/settings/update" && result["status"]=="applied"{model=target;}
                            emit(&outgoing,json!({"id":id,"result":result})).await?;
                        }
                        "turn/start"|"thread/queue/start"|"review/start"=>{
                            if active.is_some(){return Err(Error::new("NATIVE_TURN_ACTIVE","请先完成当前轮次。"));}
                            let review=method=="review/start";
                            let mut input=if method=="thread/queue/start"{queue.start(p)?}else{p.clone()};
                            let target=input["model"].as_str().unwrap_or(&model).to_owned();
                            check_turn(&target)?;
                            if review{
                                options::fields(&input,&["target","delivery"])?;
                                if model!=provider.model || input["target"]["type"]!="custom" || !input["target"]["instructions"].as_str().is_some_and(|s|!s.trim().is_empty()&&s.len()<=1024*1024)
                                    || !(input["delivery"].is_null()||input["delivery"]=="inline"){return Err(invalid());}
                                input=json!({"target":{"type":"custom","instructions":input["target"]["instructions"]},"delivery":"inline"});
                            }else{
                                options::fields(&input,&["input","toolOutput","model","effort","summary","outputSchema","serviceTier","serviceTierForTurn","clientUserMessageId"])?;
                                let standalone=!input["toolOutput"].is_null();
                                if standalone{
                                    options::tool_output(&input["toolOutput"],&request.features)?;
                                    crate::media::budget(&input,crate::media::BODY_LIMIT)?;
                                }
                                if !standalone || !input["input"].as_array().is_some_and(Vec::is_empty){
                                    validate_parts(&input["input"], &request.features, false)?;
                                }
                                options::settings(rpc,&input,&target,&request.features,target!=model).await?;
                                goals.apply(&thread,&mut input);
                            }
                            input["threadId"]=json!(thread);
                            let turn=rpc.request_checked(if review{"review/start"}else{"turn/start"},input,||check_turn(&target)).await?;
                            if review && turn["reviewThreadId"]!=thread{return Err(invalid());}
                            model=target;
                            let turn_id=turn["turn"]["id"].as_str().ok_or_else(invalid)?.to_owned();
                            last_turn=turn_id.clone();active=Some(turn_id);
                            emit(&outgoing,json!({"id":id,"result":turn})).await?;
                        },
                        "turn/interrupt"=>{
                            let turn=active.as_ref().ok_or_else(invalid)?;
                            let r=rpc.request("turn/interrupt",json!({"threadId":thread,"turnId":turn})).await?;
                            emit(&outgoing,json!({"id":id,"result":r})).await?;
                        },
                        _=>return Err(invalid()),
                    }
                }
            }
        }
    }.await;
    if let Some(turn) = active {
        interrupted = true;
        let _ = rpc
            .request("turn/interrupt", json!({"threadId":thread,"turnId":turn}))
            .await;
    }
    let error = result.err().or(native_error);
    if let Some(e) = &error {
        if crate::execution::cancelled(&e.code) {
            interrupted = true;
        } else {
            failed = true;
        }
    }
    Ok(StreamSummary {
        model_started_at: None,
        first_model_activity_at: None,
        response_model,
        response_service_tier: None,
        thread_id: thread,
        turn_id: last_turn,
        item_ids: vec![],
        outcome: if failed {
            "failed"
        } else if interrupted {
            "cancelled"
        } else {
            "completed"
        }
        .into(),
        native_status: None,
        error_code: error.as_ref().map(|e| e.code.clone()),
        retry_after: None,
        error_message: error.map(|e| e.message),
        delta_count: 0,
        text_bytes: 0,
        first_delta_at: None,
        usage,
        interrupt_acknowledged: false,
        cleanup_confirmed: true,
    })
}

pub(crate) fn thread_params(
    provider: &Provider,
    cwd: &Path,
    dynamic: Vec<Value>,
    instructions: Option<&str>,
) -> Result<Value> {
    // Only execution policy is overridden. Keep native base URL, proxy, TLS,
    // compression, retries and HTTP/WebSocket selection unchanged.
    let mut config = crate::provider::text_policy(&provider.mcp_servers)?;
    for key in [
        "features.enable_request_compression",
        "features.unbounded_connection_retries",
    ] {
        config.remove(key);
    }
    // Current native builds otherwise hide dynamic functions behind functions.exec.
    // Direct calls preserve the callback boundary needed by stateless Responses.
    let mut direct_namespaces = vec!["functions".to_owned()];
    for tool in &dynamic {
        if tool["type"] == "namespace" {
            if let Some(name) = tool["name"].as_str() {
                direct_namespaces.push(name.to_owned());
            }
        }
    }
    direct_namespaces.sort();
    direct_namespaces.dedup();
    config.insert("features.code_mode".into(), json!({"enabled":false,"direct_only_tool_namespaces":direct_namespaces,"excluded_tool_namespaces":["collaboration","clock"]}));
    let mut params = json!({"model":provider.model,"modelProvider":provider.id,"allowProviderModelFallback":false,"cwd":cwd,"ephemeral":true,"approvalPolicy":"untrusted","sandbox":"read-only","environments":[],"runtimeWorkspaceRoots":[],"selectedCapabilityRoots":[],"experimentalRawEvents":true,"config":config});
    params["dynamicTools"] = Value::Array(dynamic);
    if let Some(instructions) = instructions {
        params["developerInstructions"] = instructions.into();
    }
    Ok(params)
}

pub(crate) fn verify_policy(started: &Value, provider: &Provider) -> Result<()> {
    if started["model"] != provider.model
        || started["modelProvider"] != provider.id
        || started["sandbox"]["type"] != "readOnly"
        || started["approvalPolicy"] != "untrusted"
    {
        return Err(Error::new("NATIVE_POLICY", "原生后端未确认会话策略。"));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
