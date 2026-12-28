//! Adapter support is separate from account/provider capability verification.
use serde_json::{Value, json};
pub(crate) async fn report(limit_mib: u32) -> Value {
    let body_bytes = (limit_mib != 0).then_some(u64::from(limit_mib) * 1024 * 1024);
    let installation = crate::installation::read().await.ok();
    let verified = installation.as_ref().is_some_and(|i| {
        i.app_server_sha256 == "1103e9e09c71fa2cd0afd6d8f3b9a2d63174fe8efd7cb5bd09f1cb14ef58a098"
    });
    let encrypted_history = format!(
        "Opaque content replayed from the client; durable key/account/provider/model fingerprints with {}-day sliding retention; no response bodies persisted",
        crate::operations::Operations::RESPONSE_BINDING_TTL_MS / 86_400_000
    );
    let capabilities = [
        (
            "standaloneImages",
            "adapted",
            "POST images/generations and images/edits (JSON/multipart, JSON or SSE responses); relay HTTP with native account auth, proxy, admission and failure records",
        ),
        (
            "responsesHttp",
            "adapted",
            "JSON/SSE ingress; native owns model transport",
        ),
        (
            "responsesWebsocket",
            "adapted",
            "Connection-local cache, FIFO lanes, response.interrupt and text/image/audio steering",
        ),
        (
            "function",
            "native",
            "Dynamic tools are yielded to the caller",
        ),
        (
            "namespace",
            "adapted",
            "Reserved native names use reversible catalog aliases",
        ),
        (
            "custom",
            "adapted",
            "Function-envelope registration; accepts native custom calls and wrapped function results, preserves freeform input; grammar is not constrained decoding",
        ),
        (
            "clientToolSearch",
            "adapted",
            "Function envelope; search results extend the dynamic catalog",
        ),
        (
            "additionalTools",
            "native",
            "Ordered thread/inject_items history",
        ),
        (
            "deferredTools",
            "adapted",
            "deferLoading with reversible namespace adaptation for bare deferred tools",
        ),
        (
            "configurationUpdate",
            "native",
            "History retained; latest reasoning effort applied to turn/start",
        ),
        ("encryptedHistory", "adapted", encrypted_history.as_str()),
        (
            "compaction",
            "adapted",
            "Explicit compaction uses one HTTP request with native account authentication. Automatic compaction runs inside app-server.",
        ),
        (
            "structuredOutput",
            "native",
            "JSON Schema maps to outputSchema",
        ),
        (
            "jsonObject",
            "adapted",
            "Instructions and validation before emitting final text",
        ),
        (
            "imageInput",
            "native",
            "Inline images; automatic unless explicitly disabled on the account",
        ),
        (
            "audioInput",
            "native",
            "Inline or relay-file audio for user messages, steering and tool results. Video clients supply frames and audio. Requires a model declaring audio input.",
        ),
        (
            "clientVideoRead",
            "adapted",
            "Client video_read and input_video_reference use typed metadata and segment callbacks through app-server. Native accounts cannot access hosted file IDs.",
        ),
        (
            "responsesInterrupt",
            "adapted",
            "Native turn/interrupt, per-response acknowledgements and truthful incomplete/interrupted terminal",
        ),
        (
            "codeModeNotifications",
            "adapted",
            "Named functions.exec supplemental results preserve order without closing pending calls",
        ),
        (
            "responsePersistence",
            "unsupported",
            "store=true is ignored and responses report store=false; connection-local WebSocket continuation only; HTTP retrieval and deletion return 404",
        ),
        (
            "reasoningStreaming",
            "native",
            "Native summary deltas with final item reconciliation and opaque metadata retention",
        ),
        (
            "agentMessage",
            "adapted",
            "Schema-defined agent_message data retained; no relay-side agent execution",
        ),
        (
            "clientMetadata",
            "adapted",
            "Only request_kind=turn maps to responsesapiClientMetadata; custom tags stay local",
        ),
        (
            "cyberAccessProgram",
            "native",
            "RPC program selection; native sends only for its OpenAI provider, subject to authentication and native API-key feature policy",
        ),
        (
            "toolArgumentStreaming",
            "adapted",
            "Installed RPC exposes completed raw calls; no fabricated incremental tool arguments",
        ),
        (
            "forcedToolChoice",
            "adapted",
            "Restrict the dynamic catalog and reject missing or mismatched calls",
        ),
        (
            "clientActions",
            "adapted",
            "Computer, preview, local shell and patch actions use typed client callbacks",
        ),
        (
            "parallelToolControl",
            "adapted",
            "False blocks additional client calls. Native scheduling remains provider-controlled",
        ),
        (
            "functionStrict",
            "adapted",
            "Local JSON Schema validation before function call delivery",
        ),
        (
            "maxOutputTokens",
            "unsupported",
            "Ignored with diagnostics; no truncation or synthetic token limits",
        ),
        (
            "hostedToolOptions",
            "adapted",
            "Search context size, domain filters, approximate location and external web access map to isolated thread settings; account location policy takes precedence; image-generation options remain unsupported",
        ),
        (
            "ultrafast",
            "adapted",
            "Explicit ultrafast requires the active native worker model catalog to advertise it; actual upstream access remains account-dependent",
        ),
        (
            "desktopGuiAcceptance",
            "unverified",
            "Synthetic SDK and official binary tests do not establish full desktop GUI acceptance",
        ),
        (
            "serverToolSearch",
            "unsupported",
            "Hosted search requires an authorized direct Responses provider. Native requests support client tool search",
        ),
        (
            "customGrammarEnforcement",
            "unsupported",
            "No grammar field in DynamicToolSpec",
        ),
        (
            "upstreamIncompleteDetails",
            "unsupported",
            "Installed raw completion RPC exposes usage and responseId only; native errors remain failures",
        ),
        (
            "realtimeVoice",
            "unsupported",
            "Outside Responses coding scope",
        ),
        (
            "chatCompletions",
            "unsupported",
            "No Chat Completions route",
        ),
    ];
    json!({"nativeVersion":installation.as_ref().and_then(|i|i.app_server_version.as_deref()),
        "nativeSha256":installation.as_ref().map(|i|i.app_server_sha256.as_str()),
        "sourceRevision":"adca78ddae79568279d0731dfdebef1df16f3cde",
        "limits":{"bodyBytes":body_bytes,"adaptive":limit_mib==0,"outputBytes":null,"historyItems":null,"tools":null,"imageBytes":null,"imagesBytes":null,"images":null,"nativeFrameBytes":null},
        "verifiedInstallation":verified,"verificationScope":"Synthetic model integration; real provider and desktop GUI acceptance are separate",
        "capabilities":capabilities.into_iter().map(|(name,status,note)|json!({"name":name,"status":if verified || status=="unsupported"{status}else{"unverified"},"implementation":status,"note":note})).collect::<Vec<_>>()})
}
