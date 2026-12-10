//! Integration tests for the first-class `ia` / `wsplmsvr` provider and NetScale DNS SRV discovery.

use std::collections::HashMap;
use std::net::UdpSocket;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use futures::StreamExt;
use pi_ai::auth::AuthContext;
use pi_ai::models::{CreateModelsOptions, ModelsRefreshOptions, ModelsRequestOptions};
use pi_ai::providers::all::builtin_models;
use pi_ai::providers::ia::{
    DEFAULT_HUYGENS_MODEL_ID, DEFAULT_WSPLMSVR_BASE_URL, HUYGENS_ARCHETYPE_ENV, HUYGENS_URL_ENV,
    IA_PROVIDER_ID, NETSCALE_DNS_ADDR_ENV, WSPLMSVR_PROVIDER_ID, WSPLMSVR_URL_ENV,
    resolve_ia_base_url,
};
use pi_ai::{
    AssistantContent, AssistantMessageEvent, Context, Message, ProviderEnv, StopReason,
    UserContent, UserMessage,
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

fn decode_qname(packet: &[u8]) -> Option<(String, usize)> {
    let mut off = 12usize;
    let mut labels = Vec::new();
    loop {
        if off >= packet.len() {
            return None;
        }
        let len = packet[off] as usize;
        off += 1;
        if len == 0 {
            return Some((labels.join("."), off));
        }
        if off + len > packet.len() {
            return None;
        }
        labels.push(String::from_utf8_lossy(&packet[off..off + len]).to_string());
        off += len;
    }
}

fn encode_name(name: &str, out: &mut Vec<u8>) {
    for label in name.trim_end_matches('.').split('.') {
        out.push(label.len() as u8);
        out.extend_from_slice(label.as_bytes());
    }
    out.push(0);
}

fn build_mock_srv_response(query: &[u8], records: &[(u16, u16, u16, &str)]) -> Vec<u8> {
    let (_, qname_end) = decode_qname(query).expect("valid query qname");
    let question_end = qname_end + 4; // QTYPE + QCLASS

    let mut resp = Vec::new();
    resp.extend_from_slice(&query[0..2]); // matching TX ID
    if records.is_empty() {
        resp.extend_from_slice(&0x8183u16.to_be_bytes()); // QR=1, RD=1, RA=1, NXDOMAIN
        resp.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT=1
        resp.extend_from_slice(&0u16.to_be_bytes()); // ANCOUNT=0
        resp.extend_from_slice(&0u16.to_be_bytes());
        resp.extend_from_slice(&0u16.to_be_bytes());
        resp.extend_from_slice(&query[12..question_end]);
        return resp;
    }

    resp.extend_from_slice(&0x8180u16.to_be_bytes()); // QR=1, RD=1, RA=1, NOERROR
    resp.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT=1
    resp.extend_from_slice(&(records.len() as u16).to_be_bytes()); // ANCOUNT
    resp.extend_from_slice(&0u16.to_be_bytes());
    resp.extend_from_slice(&0u16.to_be_bytes());
    resp.extend_from_slice(&query[12..question_end]);

    for (priority, weight, port, target) in records {
        resp.extend_from_slice(&[0xC0, 0x0C]); // compressed pointer to QNAME at offset 12
        resp.extend_from_slice(&33u16.to_be_bytes()); // TYPE=SRV
        resp.extend_from_slice(&1u16.to_be_bytes()); // CLASS=IN
        resp.extend_from_slice(&60u32.to_be_bytes()); // TTL=60
        let mut rdata = Vec::new();
        rdata.extend_from_slice(&priority.to_be_bytes());
        rdata.extend_from_slice(&weight.to_be_bytes());
        rdata.extend_from_slice(&port.to_be_bytes());
        encode_name(target, &mut rdata);
        resp.extend_from_slice(&(rdata.len() as u16).to_be_bytes());
        resp.extend_from_slice(&rdata);
    }
    resp
}

struct MockNetscaleDns {
    addr: String,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl MockNetscaleDns {
    fn start(table: HashMap<String, Vec<(u16, u16, u16, String)>>) -> Self {
        let socket = UdpSocket::bind("127.0.0.1:0").expect("bind mock UDP DNS");
        socket
            .set_read_timeout(Some(Duration::from_millis(50)))
            .expect("set read timeout");
        let addr = socket.local_addr().expect("dns local addr").to_string();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();

        let handle = std::thread::spawn(move || {
            let mut buf = [0u8; 1500];
            while !stop_bg.load(Ordering::Relaxed) {
                let Ok((n, peer)) = socket.recv_from(&mut buf) else {
                    continue;
                };
                let query = &buf[..n];
                let Some((qname, _)) = decode_qname(query) else {
                    continue;
                };
                let key = qname.to_ascii_lowercase();
                let resp = if let Some(recs) = table.get(&key) {
                    let borrowed: Vec<(u16, u16, u16, &str)> =
                        recs.iter().map(|(p, w, port, t)| (*p, *w, *port, t.as_str())).collect();
                    build_mock_srv_response(query, &borrowed)
                } else {
                    build_mock_srv_response(query, &[])
                };
                let _ = socket.send_to(&resp, peer);
            }
        });

        Self { addr, stop, handle: Some(handle) }
    }
}

impl Drop for MockNetscaleDns {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[tokio::test]
async fn ia_and_wsplmsvr_providers_are_registered_and_keyless() {
    let auth_context = Arc::new(ScopedEnvAuthContext::default());
    let models = builtin_models(CreateModelsOptions {
        auth_context: Some(auth_context),
        ..Default::default()
    });

    assert!(models.get_provider("huygens").is_none(), "huygens is a model family, not a provider");

    for provider_id in [IA_PROVIDER_ID, WSPLMSVR_PROVIDER_ID] {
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
async fn ia_streams_wsplmsvr_sse_without_api_key_and_forwards_cartridge_and_session() {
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
        .get_model(IA_PROVIDER_ID, DEFAULT_HUYGENS_MODEL_ID)
        .expect("ia default model");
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
    req_opts.options.session_id = Some("sess-ia-42".into());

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
    assert_eq!(body_json["session_id"], "sess-ia-42");
    assert!(body_json.get("store").is_none(), "wsplmsvr compat must omit OpenAI store param");
}

#[test]
fn netscale_dns_srv_resolves_per_model_and_falls_back_cleanly_when_unreachable() {
    let mut table = HashMap::new();
    // Multiple SRV records to verify priority ASC / weight DESC selection.
    table.insert(
        "_http._tcp.huygens.netscale.internal".to_string(),
        vec![
            (20, 10, 18499, "backup.netscale.internal".to_string()),
            (10, 5, 18400, "wolf1.netscale.internal".to_string()),
            (10, 50, 18400, "wolf1-primary.netscale.internal".to_string()),
        ],
    );
    table.insert(
        "_http._tcp.noether.netscale.internal".to_string(),
        vec![(10, 10, 18401, "noether1.netscale.internal".to_string())],
    );
    let dns = MockNetscaleDns::start(table);

    let mut env = ProviderEnv::new();
    env.insert(NETSCALE_DNS_ADDR_ENV.into(), dns.addr.clone());

    assert_eq!(
        resolve_ia_base_url("huygens", DEFAULT_WSPLMSVR_BASE_URL, Some(&env)),
        "http://wolf1-primary.netscale.internal:18400/v1"
    );
    assert_eq!(
        resolve_ia_base_url(DEFAULT_HUYGENS_MODEL_ID, DEFAULT_WSPLMSVR_BASE_URL, Some(&env)),
        "http://wolf1-primary.netscale.internal:18400/v1"
    );
    assert_eq!(
        resolve_ia_base_url("noether", DEFAULT_WSPLMSVR_BASE_URL, Some(&env)),
        "http://noether1.netscale.internal:18401/v1"
    );
    assert_eq!(
        resolve_ia_base_url("noether-snn", DEFAULT_WSPLMSVR_BASE_URL, Some(&env)),
        "http://noether1.netscale.internal:18401/v1"
    );

    // Explicit env override must win over DNS SRV.
    let mut env_override = env.clone();
    env_override.insert(HUYGENS_URL_ENV.into(), "http://manual-host:19000".into());
    assert_eq!(
        resolve_ia_base_url("huygens", DEFAULT_WSPLMSVR_BASE_URL, Some(&env_override)),
        "http://manual-host:19000/v1"
    );
    // And HUYGENS_URL must not override `noether` (which still uses SRV).
    assert_eq!(
        resolve_ia_base_url("noether", DEFAULT_WSPLMSVR_BASE_URL, Some(&env_override)),
        "http://noether1.netscale.internal:18401/v1"
    );

    // Unreachable DNS port must fall back cleanly & fast to local default.
    let closed_udp = UdpSocket::bind("127.0.0.1:0").expect("bind ephemeral udp");
    let closed_addr = closed_udp.local_addr().expect("closed addr").to_string();
    drop(closed_udp);

    let mut offline_env = ProviderEnv::new();
    offline_env.insert(NETSCALE_DNS_ADDR_ENV.into(), closed_addr);
    let started = Instant::now();
    let fallback = resolve_ia_base_url("huygens", DEFAULT_WSPLMSVR_BASE_URL, Some(&offline_env));
    assert_eq!(fallback, DEFAULT_WSPLMSVR_BASE_URL);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "offline DNS fallback took too long: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn wsplmsvr_refresh_discovers_mounted_wcart_models_via_netscale_srv() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock wsplmsvr");
    let http_port = listener.local_addr().expect("local addr").port();

    let mut table = HashMap::new();
    table.insert(
        "_http._tcp.huygens.netscale.internal".to_string(),
        vec![(10, 10, http_port, "127.0.0.1".to_string())],
    );
    let dns = MockNetscaleDns::start(table);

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
    vars.insert(NETSCALE_DNS_ADDR_ENV.to_string(), dns.addr.clone());
    let models = builtin_models(CreateModelsOptions {
        auth_context: Some(Arc::new(ScopedEnvAuthContext { vars })),
        ..Default::default()
    });

    let provider = models.get_provider(IA_PROVIDER_ID).expect("ia provider");
    assert!(provider.supports_refresh());

    let mut refresh_opts = ModelsRefreshOptions::default();
    refresh_opts.providers = Some(vec![IA_PROVIDER_ID.to_string()]);
    refresh_opts.allow_network = Some(true);
    let result = models.refresh(refresh_opts).await;
    assert!(result.errors.is_empty(), "refresh errors: {:?}", result.errors);
    server.await.expect("server task");

    let discovered = models
        .get_model(IA_PROVIDER_ID, "pcg-field-ops.wcart")
        .expect("mounted .wcart cartridge discovered from /v1/models via NetScale SRV");
    assert_eq!(discovered.name, "PCG Field Ops Cartridge");
    assert_eq!(discovered.base_url, format!("http://127.0.0.1:{http_port}/v1"));
}
