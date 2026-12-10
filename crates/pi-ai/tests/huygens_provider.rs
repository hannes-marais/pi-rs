//! Integration tests for the first-class `huygens` / `wsplmsvr` provider.

use std::collections::HashMap;
use std::sync::Arc;

use futures::StreamExt;
use pi_ai::models::{CreateModelsOptions, ModelsRefreshOptions, ModelsRequestOptions};
use pi_ai::providers::all::builtin_models;
use pi_ai::providers::huygens::{
    DEFAULT_HUYGENS_MODEL_ID, DEFAULT_WSPLMSVR_BASE_URL, HUYGENS_ARCHETYPE_ENV,
    HUYGENS_PROVIDER_ID, HUYGENS_URL_ENV, WSPLMSVR_PROVIDER_ID, WSPLMSVR_URL_ENV,
};
use pi_ai::auth::AuthContext;
use pi_ai::{
    AssistantContent, AssistantMessageEvent, Context, Message, StopReason, UserContent, UserMessage,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

#[derive(Default)]
struct ScopedEnvAuthContext {
    vars: HashMap<String, String>,
}

#[async_trait::async_trait]
impl AuthContext for ScopedEnvAuthContext {
    async fn env(&self, name: &str) -> Option<String> {
        self.vars.get(name).cloned()
    }

    async fn file_exists(&self, _path: &str) -> bool {
        false
    }
}

#[derive(Debug, Clone)]
struct CapturedHttpRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: String,
}

async fn read_http_request(socket: &mut tokio::net::TcpStream) -> CapturedHttpRequest {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        let n = socket.read(&mut tmp).await.expect("read request");
        assert!(n > 0, "unexpected EOF before headers");
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let path = parts.next().unwrap_or_default().to_string();

    let mut headers = HashMap::new();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            if key == "content-length" {
                content_length = val.parse().unwrap_or(0);
            }
            headers.insert(key, val);
        }
    }

    let mut body = buf[header_end..].to_vec();
    while body.len() < content_length {
        let n = socket.read(&mut tmp).await.expect("read body");
        if n == 0 {
            break;
        }
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(content_length);

    CapturedHttpRequest {
        method,
        path,
        headers,
        body: String::from_utf8_lossy(&body).to_string(),
    }
}

#[tokio::test]
async fn huygens_and_wsplmsvr_providers_are_registered_and_keyless() {
    let auth_context = Arc::new(ScopedEnvAuthContext::default());
    let models = builtin_models(CreateModelsOptions {
        auth_context: Some(auth_context),
        ..Default::default()
    });

    for provider_id in [HUYGENS_PROVIDER_ID, WSPLMSVR_PROVIDER_ID] {
        let provider = models.get_provider(provider_id).expect("provider registered");
        assert_eq!(provider.base_url(), Some(DEFAULT_WSPLMSVR_BASE_URL));

        let check = models.check_auth(provider_id, None).await.expect("check_auth ok");
        assert!(check.is_some(), "{provider_id} must be available without external API key");

        let default_model = models
            .get_model(provider_id, DEFAULT_HUYGENS_MODEL_ID)
            .expect("default Huygens model registered");
        assert_eq!(default_model.api, "openai-completions");
        assert_eq!(default_model.base_url, DEFAULT_WSPLMSVR_BASE_URL);

        assert!(models.get_model(provider_id, "huygens").is_some());
        assert!(models.get_model(provider_id, "noether").is_some());
        assert!(models.get_model(provider_id, "wsp-prism-lite").is_some());

        let available = models.get_available(Some(provider_id), None).await.expect("get_available ok");
        assert!(available.iter().any(|m| m.id == DEFAULT_HUYGENS_MODEL_ID));
    }
}

#[tokio::test]
async fn huygens_streams_wsplmsvr_sse_without_api_key_and_forwards_cartridge_and_session() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock wsplmsvr");
    let addr = listener.local_addr().expect("local addr");
    let captured: Arc<Mutex<Vec<CapturedHttpRequest>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_srv = captured.clone();

    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let req = read_http_request(&mut socket).await;
        captured_srv.lock().await.push(req);

        let chunk_role = json!({
            "id": "chatcmpl-wspslm04-000001",
            "object": "chat.completion.chunk",
            "created": 1796931851,
            "model": DEFAULT_HUYGENS_MODEL_ID,
            "choices": [{"index": 0, "delta": {"role": "assistant", "content": ""}, "finish_reason": null}],
            "wsp_meta": {"cortical_backbone": DEFAULT_HUYGENS_MODEL_ID, "zero_float_autoregressive": true}
        });
        let chunk_1 = json!({
            "id": "chatcmpl-wspslm04-000001",
            "object": "chat.completion.chunk",
            "created": 1796931851,
            "model": DEFAULT_HUYGENS_MODEL_ID,
            "choices": [{"index": 0, "delta": {"content": "Hello from "}, "finish_reason": null}]
        });
        let chunk_2 = json!({
            "id": "chatcmpl-wspslm04-000001",
            "object": "chat.completion.chunk",
            "created": 1796931851,
            "model": DEFAULT_HUYGENS_MODEL_ID,
            "choices": [{"index": 0, "delta": {"content": "Huygens!"}, "finish_reason": null}]
        });
        let chunk_stop = json!({
            "id": "chatcmpl-wspslm04-000001",
            "object": "chat.completion.chunk",
            "created": 1796931851,
            "model": DEFAULT_HUYGENS_MODEL_ID,
            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 12, "completion_tokens": 5, "total_tokens": 17},
            "wsp_meta": {"kleene": "Yes", "stopped_on_eot": true}
        });

        let sse_body = format!(
            "data: {chunk_role}\n\ndata: {chunk_1}\n\ndata: {chunk_2}\n\ndata: {chunk_stop}\n\ndata: [DONE]\n\n"
        );
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            sse_body.len(),
            sse_body
        );
        socket.write_all(resp.as_bytes()).await.expect("write SSE response");
        socket.flush().await.expect("flush SSE response");
    });

    let mut vars = HashMap::new();
    // Deliberately pass without `/v1` suffix to verify normalization.
    vars.insert(WSPLMSVR_URL_ENV.to_string(), format!("http://{addr}"));
    vars.insert(HUYGENS_ARCHETYPE_ENV.to_string(), "wsp-prism-lite".to_string());
    let models = builtin_models(CreateModelsOptions {
        auth_context: Some(Arc::new(ScopedEnvAuthContext { vars })),
        ..Default::default()
    });

    let model = models
        .get_model(HUYGENS_PROVIDER_ID, DEFAULT_HUYGENS_MODEL_ID)
        .expect("huygens default model");
    let context = Context {
        system_prompt: None,
        messages: vec![Message::User(UserMessage {
            content: UserContent::Text("Say hello".into()),
            timestamp: 1796931851000,
            lone_surrogates_removed: false,
        })],
        tools: None,
    };

    let mut req_opts = ModelsRequestOptions::default();
    req_opts.options.session_id = Some("sess-huygens-42".into());

    let mut stream = models.stream_simple(&model, &context, req_opts);
    let mut deltas = String::new();
    let mut final_msg = None;
    while let Some(ev) = stream.next().await {
        match ev {
            AssistantMessageEvent::TextDelta { delta, .. } => deltas.push_str(&delta),
            AssistantMessageEvent::Done { message, .. } => final_msg = Some(message),
            AssistantMessageEvent::Error { error, .. } => panic!("unexpected stream error: {:?}", error.error_message),
            _ => {}
        }
    }
    server.await.expect("server task");

    assert_eq!(deltas, "Hello from Huygens!");
    let msg = final_msg.expect("done message");
    assert_eq!(msg.stop_reason, StopReason::Stop);
    assert_eq!(msg.usage.input, 12);
    assert_eq!(msg.usage.output, 5);
    assert_eq!(msg.usage.total_tokens, 17);
    assert!(msg.content.iter().any(|c| matches!(c, AssistantContent::Text(t) if t.text == "Hello from Huygens!")));

    let reqs = captured.lock().await;
    assert_eq!(reqs.len(), 1);
    let req = &reqs[0];
    assert_eq!(req.method, "POST");
    assert_eq!(req.path, "/v1/chat/completions");
    assert!(
        !req.headers.contains_key("authorization"),
        "wsplmsvr requests must not send a synthetic Authorization header: {:?}",
        req.headers
    );
    let body_json: Value = serde_json::from_str(&req.body).expect("valid JSON request body");
    assert_eq!(body_json["model"], DEFAULT_HUYGENS_MODEL_ID);
    assert_eq!(body_json["stream"], true);
    assert_eq!(body_json["archetype"], "wsp-prism-lite");
    assert_eq!(body_json["session_id"], "sess-huygens-42");
    assert!(body_json.get("store").is_none(), "wsplmsvr compat must omit OpenAI store param");
}

#[tokio::test]
async fn wsplmsvr_refresh_discovers_mounted_wcart_models() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock wsplmsvr");
    let addr = listener.local_addr().expect("local addr");

    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let req = read_http_request(&mut socket).await;
        assert_eq!(req.method, "GET");
        assert_eq!(req.path, "/v1/models");

        let body = json!({
            "object": "list",
            "data": [
                {"id": DEFAULT_HUYGENS_MODEL_ID, "object": "model", "owned_by": "innovation-algebra"},
                {"id": "pcg-field-ops.wcart", "object": "model", "title": "PCG Field Ops Cartridge"}
            ]
        })
        .to_string();
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        socket.write_all(resp.as_bytes()).await.expect("write models response");
        socket.flush().await.expect("flush models response");
    });

    let mut vars = HashMap::new();
    vars.insert(HUYGENS_URL_ENV.to_string(), format!("http://{addr}"));
    let models = builtin_models(CreateModelsOptions {
        auth_context: Some(Arc::new(ScopedEnvAuthContext { vars })),
        ..Default::default()
    });

    // Trigger refresh against mock wsplmsvr by setting base_url via provider override or env.
    // Note: provider.base_url() is the default, so we verify refresh_models respects HUYGENS_URL
    // when context.base_url is default or unset, or via a custom provider refresh.
    let provider = models.get_provider(WSPLMSVR_PROVIDER_ID).expect("wsplmsvr provider");
    assert!(provider.supports_refresh());

    let mut refresh_opts = ModelsRefreshOptions::default();
    refresh_opts.providers = Some(vec![WSPLMSVR_PROVIDER_ID.to_string()]);
    refresh_opts.allow_network = Some(true);
    let result = models.refresh(refresh_opts).await;
    assert!(result.errors.is_empty(), "refresh errors: {:?}", result.errors);
    server.await.expect("server task");

    let discovered = models
        .get_model(WSPLMSVR_PROVIDER_ID, "pcg-field-ops.wcart")
        .expect("mounted .wcart cartridge discovered from /v1/models");
    assert_eq!(discovered.name, "PCG Field Ops Cartridge");
    assert_eq!(discovered.base_url, format!("http://{addr}/v1"));
}
