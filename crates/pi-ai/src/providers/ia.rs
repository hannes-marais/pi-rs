//! Innovation Algebra (`ia` / `wsplmsvr`) provider for IA's own models (`Huygens`, `Noether`,
//! and mounted `.wcart` cartridges).
//!
//! Speaks `wsplmsvr`'s OpenAI-compatible HTTP/1.1 + SSE surface (`GET /v1/models`,
//! `POST /v1/chat/completions`) without requiring any external vendor API key
//! (Calvin is the gateway; internal services enforce no per-tool API keys).
//!
//! Endpoint resolution order (per model):
//! 1. Explicit environment override:
//!    - `noether*` models: `NOETHER_URL` → `IA_LLM_URL` → `WSPLMSVR_URL`
//!    - `huygens*` / other models: `HUYGENS_URL` → `IA_LLM_URL` → `WSPLMSVR_URL`
//! 2. NetScale DNS SRV lookup (`NETSCALE_DNS_ADDR`, default `127.0.0.1:53535`, ~300ms timeout):
//!    - `noether*`: `_https._tcp.noether.netscale.internal`, `_http._tcp.noether.netscale.internal`,
//!      `_https._tcp.ia-llm.netscale.internal`, `_http._tcp.ia-llm.netscale.internal`,
//!      `_http._tcp.wsplmsvr.netscale.internal`
//!    - `huygens*` / default: `_https._tcp.huygens.netscale.internal`,
//!      `_http._tcp.huygens.netscale.internal`, `_https._tcp.ia-llm.netscale.internal`,
//!      `_http._tcp.ia-llm.netscale.internal`, `_http._tcp.wsplmsvr.netscale.internal`
//! 3. Local fallback: `http://127.0.0.1:18400/v1`.

use std::io::ErrorKind;
use std::net::UdpSocket;
use std::sync::Arc;
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use futures::future::BoxFuture;
use parking_lot::RwLock;
use serde_json::Value;

use crate::api::registry::openai_completions_api;
use crate::auth::types::{
    ApiKeyAuth, ApiKeyResolveInput, AuthCheck, AuthResult, AuthType, ModelAuth, ProviderAuth,
};
use crate::env_api_keys::AUTHENTICATED_MARKER;
use crate::models::{ModelsPublication, Provider, ProviderStreams, RefreshModelsContext};
use crate::models_store::ModelsStoreEntry;
use crate::types::{
    AnyModel, AssistantMessageEventStream, DeferredHandle, Model, ModelCost, ModelInputModality,
    OnPayload, ProviderEnv, StreamOptions, TranscriptContext, known_api,
};
use crate::utils::provider_env::get_provider_env_value;

/// Canonical provider ID for Innovation Algebra's own models (`Huygens`, `Noether`, `.wcart`).
pub const IA_PROVIDER_ID: &str = "ia";
/// Alias provider ID targeting the same `wsplmsvr` OpenAI-compatible server.
pub const WSPLMSVR_PROVIDER_ID: &str = "wsplmsvr";
/// Default local `wsplmsvr` OpenAI-compatible base URL (`DEFAULT_WSPLM_PORT = 18400`).
pub const DEFAULT_WSPLMSVR_BASE_URL: &str = "http://127.0.0.1:18400/v1";
/// Default model ID served by `wsplmsvr` when Huygens Slot-0 is mounted.
pub const DEFAULT_HUYGENS_MODEL_ID: &str = "huygens";
/// Default NetScale local DNS responder address (`UDP 127.0.0.1:53535`).
pub const DEFAULT_NETSCALE_DNS_ADDR: &str = "127.0.0.1:53535";

pub const HUYGENS_URL_ENV: &str = "HUYGENS_URL";
pub const NOETHER_URL_ENV: &str = "NOETHER_URL";
pub const IA_LLM_URL_ENV: &str = "IA_LLM_URL";
pub const WSPLMSVR_URL_ENV: &str = "WSPLMSVR_URL";
pub const NETSCALE_DNS_ADDR_ENV: &str = "NETSCALE_DNS_ADDR";
pub const HUYGENS_ARCHETYPE_ENV: &str = "HUYGENS_ARCHETYPE";
pub const WSPLMSVR_ARCHETYPE_ENV: &str = "WSPLMSVR_ARCHETYPE";
pub const HUYGENS_CARTRIDGE_ENV: &str = "HUYGENS_CARTRIDGE";
pub const WSPLMSVR_CARTRIDGE_ENV: &str = "WSPLMSVR_CARTRIDGE";

const MODELS_DISCOVERY_TIMEOUT_MS: u64 = 5_000;
const DNS_SRV_TIMEOUT_MS: u64 = 300;
const DNS_TYPE_SRV: u16 = 33;
const DNS_CLASS_IN: u16 = 1;

static DNS_TX_ID: AtomicU16 = AtomicU16::new(0x1a00);

const NOETHER_SRV_CANDIDATES: &[(&str, &str)] = &[
    ("https", "_https._tcp.noether.netscale.internal"),
    ("http", "_http._tcp.noether.netscale.internal"),
    ("https", "_https._tcp.ia-llm.netscale.internal"),
    ("http", "_http._tcp.ia-llm.netscale.internal"),
    ("http", "_http._tcp.wsplmsvr.netscale.internal"),
];

const HUYGENS_SRV_CANDIDATES: &[(&str, &str)] = &[
    ("https", "_https._tcp.huygens.netscale.internal"),
    ("http", "_http._tcp.huygens.netscale.internal"),
    ("https", "_https._tcp.ia-llm.netscale.internal"),
    ("http", "_http._tcp.ia-llm.netscale.internal"),
    ("http", "_http._tcp.wsplmsvr.netscale.internal"),
];

/// Returns true if `provider` is the `ia` provider or its `wsplmsvr` alias.
pub fn is_ia_provider(provider: &str) -> bool {
    provider == IA_PROVIDER_ID || provider == WSPLMSVR_PROVIDER_ID
}

fn is_noether_model(model_id: &str) -> bool {
    model_id.trim().to_ascii_lowercase().starts_with("noether")
}

/// Normalize a `wsplmsvr` / IA base URL so it points at the OpenAI-compatible `/v1` root.
///
/// Accepts forms such as `http://wolf1:18400`, `http://wolf1:18400/`,
/// `http://wolf1:18400/v1`, or `http://wolf1:18400/v1/chat/completions`.
pub fn normalize_wsplmsvr_base_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return DEFAULT_WSPLMSVR_BASE_URL.to_string();
    }
    if let Some(prefix) = trimmed.strip_suffix("/v1/chat/completions") {
        return format!("{prefix}/v1");
    }
    if let Some(prefix) = trimmed.strip_suffix("/chat/completions") {
        if prefix.ends_with("/v1") {
            return prefix.to_string();
        }
        return format!("{prefix}/v1");
    }
    if trimmed.ends_with("/v1") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/v1")
    }
}

/// A parsed DNS SRV record (RFC 2782).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SrvRecord {
    pub priority: u16,
    pub weight: u16,
    pub port: u16,
    pub target: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DnsQueryError {
    Unreachable,
    NoRecord,
}

fn encode_dns_name(name: &str, out: &mut Vec<u8>) -> Option<()> {
    let trimmed = name.trim().trim_end_matches('.');
    if trimmed.is_empty() {
        out.push(0);
        return Some(());
    }
    for label in trimmed.split('.') {
        let bytes = label.as_bytes();
        if bytes.is_empty() || bytes.len() > 63 {
            return None;
        }
        out.push(bytes.len() as u8);
        out.extend_from_slice(bytes);
    }
    out.push(0);
    Some(())
}

fn decode_dns_name(packet: &[u8], start: usize) -> Option<(String, usize)> {
    let mut labels = Vec::new();
    let mut offset = start;
    let mut end_offset = None;
    let mut jumps = 0usize;

    loop {
        if offset >= packet.len() {
            return None;
        }
        let len = packet[offset];
        if len == 0 {
            let next = offset + 1;
            return Some((labels.join("."), end_offset.unwrap_or(next)));
        }
        if (len & 0xC0) == 0xC0 {
            if offset + 1 >= packet.len() || jumps >= 16 {
                return None;
            }
            let ptr = (((len & 0x3F) as usize) << 8) | (packet[offset + 1] as usize);
            if end_offset.is_none() {
                end_offset = Some(offset + 2);
            }
            offset = ptr;
            jumps += 1;
            continue;
        }
        if (len & 0xC0) != 0 {
            return None;
        }
        let label_len = len as usize;
        let label_start = offset + 1;
        let label_end = label_start + label_len;
        if label_end > packet.len() {
            return None;
        }
        let label = std::str::from_utf8(&packet[label_start..label_end]).ok()?;
        labels.push(label.to_string());
        offset = label_end;
    }
}

fn build_srv_query(tx_id: u16, name: &str) -> Option<Vec<u8>> {
    let mut buf = Vec::with_capacity(64);
    buf.extend_from_slice(&tx_id.to_be_bytes());
    buf.extend_from_slice(&0x0100u16.to_be_bytes()); // standard query, RD=1
    buf.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT=1
    buf.extend_from_slice(&0u16.to_be_bytes()); // ANCOUNT
    buf.extend_from_slice(&0u16.to_be_bytes()); // NSCOUNT
    buf.extend_from_slice(&0u16.to_be_bytes()); // ARCOUNT
    encode_dns_name(name, &mut buf)?;
    buf.extend_from_slice(&DNS_TYPE_SRV.to_be_bytes());
    buf.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
    Some(buf)
}

/// Parse SRV answers from a raw RFC 1035 DNS UDP response packet.
pub fn parse_srv_response(packet: &[u8], expected_tx_id: u16) -> Vec<SrvRecord> {
    if packet.len() < 12 {
        return Vec::new();
    }
    let tx_id = u16::from_be_bytes([packet[0], packet[1]]);
    let flags = u16::from_be_bytes([packet[2], packet[3]]);
    let qdcount = u16::from_be_bytes([packet[4], packet[5]]);
    let ancount = u16::from_be_bytes([packet[6], packet[7]]);

    let is_response = (flags & 0x8000) != 0;
    let rcode = flags & 0x000F;
    if tx_id != expected_tx_id || !is_response || rcode != 0 || ancount == 0 {
        return Vec::new();
    }

    let mut offset = 12usize;
    for _ in 0..qdcount {
        let Some((_, next)) = decode_dns_name(packet, offset) else {
            return Vec::new();
        };
        if next + 4 > packet.len() {
            return Vec::new();
        }
        offset = next + 4; // QTYPE + QCLASS
    }

    let mut records = Vec::new();
    for _ in 0..ancount {
        let Some((_, next)) = decode_dns_name(packet, offset) else {
            break;
        };
        if next + 10 > packet.len() {
            break;
        }
        let rtype = u16::from_be_bytes([packet[next], packet[next + 1]]);
        let rclass = u16::from_be_bytes([packet[next + 2], packet[next + 3]]);
        let rdlength = u16::from_be_bytes([packet[next + 8], packet[next + 9]]) as usize;
        let rdata_start = next + 10;
        let rdata_end = rdata_start + rdlength;
        if rdata_end > packet.len() {
            break;
        }
        if rtype == DNS_TYPE_SRV && rclass == DNS_CLASS_IN && rdlength >= 6 {
            let priority = u16::from_be_bytes([packet[rdata_start], packet[rdata_start + 1]]);
            let weight = u16::from_be_bytes([packet[rdata_start + 2], packet[rdata_start + 3]]);
            let port = u16::from_be_bytes([packet[rdata_start + 4], packet[rdata_start + 5]]);
            if let Some((target, _)) = decode_dns_name(packet, rdata_start + 6) {
                let target = target.trim().trim_end_matches('.').to_string();
                if port > 0 && !target.is_empty() {
                    records.push(SrvRecord { priority, weight, port, target });
                }
            }
        }
        offset = rdata_end;
    }

    records.sort_by(|a, b| a.priority.cmp(&b.priority).then_with(|| b.weight.cmp(&a.weight)));
    records
}

fn query_dns_srv(dns_addr: &str, name: &str, timeout: Duration) -> Result<SrvRecord, DnsQueryError> {
    let tx_id = DNS_TX_ID.fetch_add(1, Ordering::Relaxed);
    let query = build_srv_query(tx_id, name).ok_or(DnsQueryError::NoRecord)?;
    let bind_addr = if dns_addr.starts_with('[') { "[::]:0" } else { "0.0.0.0:0" };
    let socket = UdpSocket::bind(bind_addr).map_err(|_| DnsQueryError::Unreachable)?;
    let _ = socket.set_read_timeout(Some(timeout));
    let _ = socket.set_write_timeout(Some(timeout));
    socket.connect(dns_addr).map_err(|_| DnsQueryError::Unreachable)?;
    socket.send(&query).map_err(|_| DnsQueryError::Unreachable)?;

    let mut resp = [0u8; 1500];
    let n = match socket.recv(&mut resp) {
        Ok(n) => n,
        Err(e) if matches!(e.kind(), ErrorKind::ConnectionRefused | ErrorKind::NetworkUnreachable | ErrorKind::HostUnreachable) => {
            return Err(DnsQueryError::Unreachable);
        }
        Err(_) => return Err(DnsQueryError::NoRecord),
    };

    parse_srv_response(&resp[..n], tx_id).into_iter().next().ok_or(DnsQueryError::NoRecord)
}

/// Resolve an IA endpoint via NetScale DNS SRV lookup for `model_id`.
///
/// Queries `NETSCALE_DNS_ADDR` (default `127.0.0.1:53535`) with a short timeout (~300ms)
/// and returns `Some("https://<target>:<port>/v1")` or `Some("http://<target>:<port>/v1")`.
pub fn resolve_netscale_srv_base_url(model_id: &str, env: Option<&ProviderEnv>) -> Option<String> {
    let dns_addr = get_provider_env_value(NETSCALE_DNS_ADDR_ENV, env)
        .unwrap_or_else(|| DEFAULT_NETSCALE_DNS_ADDR.to_string());
    let dns_addr = dns_addr.trim();
    if dns_addr.is_empty() {
        return None;
    }
    let candidates = if is_noether_model(model_id) {
        NOETHER_SRV_CANDIDATES
    } else {
        HUYGENS_SRV_CANDIDATES
    };
    let timeout = Duration::from_millis(DNS_SRV_TIMEOUT_MS);
    for (scheme, srv_name) in candidates {
        match query_dns_srv(dns_addr, srv_name, timeout) {
            Ok(rec) => return Some(format!("{scheme}://{}:{}/v1", rec.target, rec.port)),
            Err(DnsQueryError::Unreachable) => return None,
            Err(DnsQueryError::NoRecord) => continue,
        }
    }
    None
}

/// Resolve explicit URL env var override for `model_id` (step 1 of resolution order).
pub fn resolve_env_override_base_url(model_id: &str, env: Option<&ProviderEnv>) -> Option<String> {
    let vars: [&str; 3] = if is_noether_model(model_id) {
        [NOETHER_URL_ENV, IA_LLM_URL_ENV, WSPLMSVR_URL_ENV]
    } else {
        [HUYGENS_URL_ENV, IA_LLM_URL_ENV, WSPLMSVR_URL_ENV]
    };
    for var in vars {
        if let Some(url) = get_provider_env_value(var, env) {
            return Some(normalize_wsplmsvr_base_url(&url));
        }
    }
    None
}

/// Resolve the effective IA / `wsplmsvr` base URL for `model_id`:
/// 1. Explicit env var override (`NOETHER_URL`/`HUYGENS_URL` → `IA_LLM_URL` → `WSPLMSVR_URL`)
/// 2. NetScale DNS SRV lookup (`NETSCALE_DNS_ADDR`, default `127.0.0.1:53535`)
/// 3. Local fallback (`fallback`, typically `http://127.0.0.1:18400/v1`)
pub fn resolve_ia_base_url(model_id: &str, fallback: &str, env: Option<&ProviderEnv>) -> String {
    if let Some(url) = resolve_env_override_base_url(model_id, env) {
        return url;
    }
    if let Some(url) = resolve_netscale_srv_base_url(model_id, env) {
        return url;
    }
    normalize_wsplmsvr_base_url(fallback)
}

/// Resolve an optional `.wcart` / archetype selector from `StreamOptions` or environment.
pub fn resolve_wsplmsvr_archetype(options: &StreamOptions) -> Option<String> {
    if let Some(v) = options
        .extra_value("archetype")
        .or_else(|| options.extra_value("cartridge"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(v.to_string());
    }
    let env = options.env.as_ref();
    for var in [
        HUYGENS_ARCHETYPE_ENV,
        WSPLMSVR_ARCHETYPE_ENV,
        HUYGENS_CARTRIDGE_ENV,
        WSPLMSVR_CARTRIDGE_ENV,
    ] {
        if let Some(v) = get_provider_env_value(var, env) {
            return Some(v);
        }
    }
    None
}

fn chat_model(
    provider_id: &str,
    id: &str,
    name: &str,
    base_url: &str,
    context_window: u64,
    max_tokens: u64,
) -> Model {
    Model {
        id: id.to_string(),
        name: name.to_string(),
        api: known_api::OPENAI_COMPLETIONS.to_string(),
        provider: provider_id.to_string(),
        base_url: base_url.to_string(),
        reasoning: false,
        input: vec![ModelInputModality::Text],
        cost: ModelCost::default(),
        context_window,
        max_tokens,
        ..Default::default()
    }
}

/// Default built-in model entries for `ia` / `wsplmsvr`.
pub fn default_ia_models(provider_id: &str, base_url: &str) -> Vec<Model> {
    let base_url = normalize_wsplmsvr_base_url(base_url);
    vec![
        chat_model(provider_id, DEFAULT_HUYGENS_MODEL_ID, "Huygens (Slot-0 Default)", &base_url, 32_768, 4_096),
        chat_model(
            provider_id,
            "huygens-q4-35b-a3b-zero-fp",
            "Huygens Q4 35B-A3B (Zero-FP)",
            &base_url,
            32_768,
            4_096,
        ),
        chat_model(
            provider_id,
            "huygens-weebus",
            "Huygens WeeBus (Multi-Organ)",
            &base_url,
            32_768,
            4_096,
        ),
        chat_model(provider_id, "noether", "Noether (System 2)", &base_url, 32_768, 4_096),
        chat_model(provider_id, "noether-snn", "Noether SNN (WSPSNNT1)", &base_url, 16_384, 2_048),
        chat_model(
            provider_id,
            "wsp-prism-lite",
            "WSP Prism Lite (.wcart Archetype)",
            &base_url,
            32_768,
            4_096,
        ),
        chat_model(
            provider_id,
            "wsp-prism-authentic",
            "WSP Prism Authentic (.wcart Archetype)",
            &base_url,
            32_768,
            4_096,
        ),
        chat_model(provider_id, "wsp-drk", "WSP DRK (.wcart Archetype)", &base_url, 32_768, 4_096),
        chat_model(provider_id, "wsp-slm", "WSP-SLM (WSPSLM04)", &base_url, 8_192, 256),
        chat_model(
            provider_id,
            "wsp-slm-gen-wspslm04",
            "WSP-SLM-Gen (WSPSLM04)",
            &base_url,
            8_192,
            256,
        ),
    ]
}

/// Parse `GET /v1/models` from `wsplmsvr` and merge discovered models/cartridges with baseline entries.
pub fn parse_wsplmsvr_models_response(provider_id: &str, base_url: &str, body: &Value) -> Vec<Model> {
    let base_url = normalize_wsplmsvr_base_url(base_url);
    let mut models = default_ia_models(provider_id, &base_url);
    let Some(data) = body.get("data").and_then(Value::as_array) else {
        return models;
    };
    for entry in data {
        let Some(id) = entry.get("id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        if let Some(existing) = models.iter_mut().find(|m| m.id == id) {
            if let Some(title) = entry.get("title").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
                existing.name = title.to_string();
            }
            existing.base_url = base_url.clone();
            continue;
        }
        let name = entry
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(id);
        let max_tokens = if id.contains("wspslm04") || id == "wsp-slm" { 256 } else { 4_096 };
        models.push(chat_model(provider_id, id, name, &base_url, 32_768, max_tokens));
    }
    models
}

/// Keyless auth for IA / `wsplmsvr`: forwards URL / NetScale DNS / archetype env vars into
/// `ProviderEnv` without requiring any external vendor API key.
struct IaAuth {
    default_base_url: String,
}

const IA_ENV_VARS: &[&str] = &[
    HUYGENS_URL_ENV,
    NOETHER_URL_ENV,
    IA_LLM_URL_ENV,
    WSPLMSVR_URL_ENV,
    NETSCALE_DNS_ADDR_ENV,
    HUYGENS_ARCHETYPE_ENV,
    WSPLMSVR_ARCHETYPE_ENV,
    HUYGENS_CARTRIDGE_ENV,
    WSPLMSVR_CARTRIDGE_ENV,
];

#[async_trait]
impl ApiKeyAuth for IaAuth {
    fn name(&self) -> &str {
        "IA / wsplmsvr (no API key required)"
    }

    fn supports_check(&self) -> bool {
        true
    }

    async fn check(&self, input: ApiKeyResolveInput) -> anyhow::Result<Option<AuthCheck>> {
        input.throw_if_aborted()?;
        let mut source = None;
        for var in [HUYGENS_URL_ENV, NOETHER_URL_ENV, IA_LLM_URL_ENV, WSPLMSVR_URL_ENV] {
            if input.ctx.env(var).await.is_some_and(|v| !v.trim().is_empty()) {
                source = Some(var.to_string());
                break;
            }
        }
        let source = source.unwrap_or_else(|| format!("NetScale SRV / local default ({})", self.default_base_url));
        Ok(Some(AuthCheck { source: Some(source), auth_type: AuthType::ApiKey }))
    }

    async fn resolve(&self, input: ApiKeyResolveInput) -> anyhow::Result<Option<AuthResult>> {
        input.throw_if_aborted()?;
        let mut env = input.credential.as_ref().and_then(|c| c.env.clone()).unwrap_or_default();
        let mut source = None;

        for var in IA_ENV_VARS {
            if !env.contains_key(*var)
                && let Some(val) = input.ctx.env(var).await.filter(|v| !v.trim().is_empty())
            {
                if source.is_none()
                    && matches!(*var, HUYGENS_URL_ENV | NOETHER_URL_ENV | IA_LLM_URL_ENV | WSPLMSVR_URL_ENV)
                {
                    source = Some((*var).to_string());
                }
                env.insert((*var).to_string(), val);
            }
        }

        let explicit_key = input
            .credential
            .as_ref()
            .and_then(|c| c.key.clone())
            .filter(|k| !k.trim().is_empty());

        Ok(Some(AuthResult {
            auth: ModelAuth {
                api_key: Some(explicit_key.unwrap_or_else(|| AUTHENTICATED_MARKER.to_string())),
                headers: None,
                // Per-model base URL resolution (env override -> NetScale DNS SRV -> local default)
                // runs inside IaStreams so `noether*` and `huygens*` can route to distinct services.
                base_url: None,
            },
            env: if env.is_empty() { None } else { Some(env) },
            source: Some(source.unwrap_or_else(|| format!("NetScale SRV / local default ({})", self.default_base_url))),
        }))
    }
}

/// Apply per-model IA / `wsplmsvr` endpoint resolution (env -> NetScale DNS SRV -> fallback)
/// and inject optional `archetype` and `session_id` request fields.
fn prepare_ia_request(model: &Model, mut options: StreamOptions) -> (Model, StreamOptions) {
    let base_url = if model.base_url.trim().is_empty() || model.base_url == DEFAULT_WSPLMSVR_BASE_URL {
        resolve_ia_base_url(&model.id, &model.base_url, options.env.as_ref())
    } else {
        normalize_wsplmsvr_base_url(&model.base_url)
    };
    let request_model = if base_url == model.base_url {
        model.clone()
    } else {
        Model { base_url, ..model.clone() }
    };

    let archetype = resolve_wsplmsvr_archetype(&options);
    let session_id = options
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    if archetype.is_some() || session_id.is_some() {
        let prev_on_payload = options.on_payload.take();
        let wrapped: OnPayload = Arc::new(move |mut payload: Value, m: Model| {
            let archetype = archetype.clone();
            let session_id = session_id.clone();
            let prev = prev_on_payload.clone();
            Box::pin(async move {
                if let Some(obj) = payload.as_object_mut() {
                    if let Some(arch) = archetype {
                        obj.entry("archetype".to_string()).or_insert(Value::String(arch));
                    }
                    if let Some(sid) = session_id {
                        obj.entry("session_id".to_string()).or_insert(Value::String(sid));
                    }
                }
                if let Some(prev) = prev {
                    match prev(payload.clone(), m).await {
                        Some(next) => Some(next),
                        None => Some(payload),
                    }
                } else {
                    Some(payload)
                }
            })
        });
        options.on_payload = Some(wrapped);
    }

    (request_model, options)
}

/// Stream wrapper around `openai-completions` that resolves per-model IA endpoints
/// (env overrides + NetScale DNS SRV) and injects optional `archetype` / `session_id` fields.
pub struct IaStreams(pub Arc<dyn ProviderStreams>);

impl ProviderStreams for IaStreams {
    fn stream(&self, model: &Model, context: &TranscriptContext, options: StreamOptions) -> AssistantMessageEventStream {
        let (model, options) = prepare_ia_request(model, options);
        self.0.stream(&model, context, options)
    }

    fn stream_simple(
        &self,
        model: &Model,
        context: &TranscriptContext,
        options: StreamOptions,
    ) -> AssistantMessageEventStream {
        let (model, options) = prepare_ia_request(model, options);
        self.0.stream_simple(&model, context, options)
    }

    fn supports_fetch_deferred(&self) -> bool {
        false
    }

    fn supports_cancel_deferred(&self) -> bool {
        false
    }

    fn cancel_deferred(
        &self,
        model: &Model,
        handle: &DeferredHandle,
        options: StreamOptions,
    ) -> BoxFuture<'static, anyhow::Result<()>> {
        self.0.cancel_deferred(model, handle, options)
    }
}

struct IaProvider {
    id: String,
    name: String,
    default_base_url: String,
    auth: ProviderAuth,
    baseline: Vec<Model>,
    dynamic: Arc<RwLock<Option<Vec<Model>>>>,
    streams: Arc<dyn ProviderStreams>,
}

#[async_trait]
impl Provider for IaProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn base_url(&self) -> Option<&str> {
        Some(&self.default_base_url)
    }

    fn auth(&self) -> &ProviderAuth {
        &self.auth
    }

    fn get_models(&self) -> Vec<Model> {
        self.dynamic.read().clone().unwrap_or_else(|| self.baseline.clone())
    }

    fn supports_refresh(&self) -> bool {
        true
    }

    async fn refresh_models(&self, context: RefreshModelsContext) -> anyhow::Result<()> {
        if let Some(stored) = &context.stored {
            let restored: Vec<Model> = stored
                .models
                .iter()
                .filter(|m| m.provider() == self.id)
                .filter_map(|m| m.as_chat().cloned())
                .collect();
            if !restored.is_empty() {
                let dynamic = self.dynamic.clone();
                if !(context.publish)(ModelsPublication {
                    persist: None,
                    update: Some(Box::new(move || *dynamic.write() = Some(restored))),
                })
                .await?
                {
                    return Ok(());
                }
            }
        }
        if !context.allow_network || context.signal.is_cancelled() {
            return Ok(());
        }
        let cred_env = context
            .credential
            .as_ref()
            .and_then(|c| c.as_api_key())
            .and_then(|k| k.env.as_ref());
        let fallback_base_url = context
            .base_url
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&self.default_base_url);
        let base_url = resolve_ia_base_url(DEFAULT_HUYGENS_MODEL_ID, fallback_base_url, cred_env);
        let url = format!("{}/models", base_url.trim_end_matches('/'));
        let Ok(client) = crate::utils::http::client_for(&url, None) else {
            return Ok(());
        };
        let req = client
            .get(&url)
            .header("accept", "application/json")
            .timeout(Duration::from_millis(MODELS_DISCOVERY_TIMEOUT_MS))
            .send();
        let response = tokio::select! {
            res = req => match res {
                Ok(r) => r,
                // Local/NetScale wsplmsvr may not be running during offline startup; keep baseline catalog.
                Err(_) => return Ok(()),
            },
            _ = context.signal.cancelled() => return Ok(()),
        };
        if !response.status().is_success() {
            return Ok(());
        }
        let Ok(body) = response.json::<Value>().await else {
            return Ok(());
        };
        if context.signal.is_cancelled() {
            return Ok(());
        }
        let refreshed = parse_wsplmsvr_models_response(&self.id, &base_url, &body);
        let persisted = refreshed.iter().cloned().map(AnyModel::Chat).collect();
        let dynamic = self.dynamic.clone();
        (context.publish)(ModelsPublication {
            persist: Some(Some(ModelsStoreEntry {
                models: persisted,
                checked_at: Some(crate::utils::now_ms()),
                ..Default::default()
            })),
            update: Some(Box::new(move || *dynamic.write() = Some(refreshed))),
        })
        .await?;
        Ok(())
    }

    fn stream(&self, model: &Model, context: &TranscriptContext, options: StreamOptions) -> AssistantMessageEventStream {
        self.streams.stream(model, context, options)
    }

    fn stream_simple(
        &self,
        model: &Model,
        context: &TranscriptContext,
        options: StreamOptions,
    ) -> AssistantMessageEventStream {
        self.streams.stream_simple(model, context, options)
    }
}

fn build_ia_provider(id: &str, name: &str) -> Arc<dyn Provider> {
    let default_base_url = DEFAULT_WSPLMSVR_BASE_URL.to_string();
    let baseline = default_ia_models(id, &default_base_url);
    Arc::new(IaProvider {
        id: id.to_string(),
        name: name.to_string(),
        default_base_url: default_base_url.clone(),
        auth: ProviderAuth {
            api_key: Some(Arc::new(IaAuth { default_base_url })),
            oauth: None,
        },
        baseline,
        dynamic: Arc::new(RwLock::new(None)),
        streams: Arc::new(IaStreams(openai_completions_api())),
    })
}

/// Primary Innovation Algebra provider (`--provider ia`).
pub fn ia_provider() -> Arc<dyn Provider> {
    build_ia_provider(IA_PROVIDER_ID, "Innovation Algebra (wsplmsvr)")
}

/// Alias provider (`--provider wsplmsvr`) targeting the same `wsplmsvr` endpoint.
pub fn wsplmsvr_provider() -> Arc<dyn Provider> {
    build_ia_provider(WSPLMSVR_PROVIDER_ID, "wsplmsvr (Huygens / Noether)")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn normalizes_wsplmsvr_urls() {
        assert_eq!(normalize_wsplmsvr_base_url("http://wolf1:18400"), "http://wolf1:18400/v1");
        assert_eq!(normalize_wsplmsvr_base_url("http://wolf1:18400/"), "http://wolf1:18400/v1");
        assert_eq!(normalize_wsplmsvr_base_url("http://wolf1:18400/v1"), "http://wolf1:18400/v1");
        assert_eq!(normalize_wsplmsvr_base_url("http://wolf1:18400/v1/"), "http://wolf1:18400/v1");
        assert_eq!(
            normalize_wsplmsvr_base_url("http://wolf1:18400/v1/chat/completions"),
            "http://wolf1:18400/v1"
        );
        assert_eq!(normalize_wsplmsvr_base_url(""), DEFAULT_WSPLMSVR_BASE_URL);
    }

    #[test]
    fn resolves_model_aware_env_override_precedence() {
        let mut env = ProviderEnv::new();
        env.insert(WSPLMSVR_URL_ENV.into(), "http://fallback:18400".into());
        assert_eq!(
            resolve_env_override_base_url("huygens", Some(&env)).as_deref(),
            Some("http://fallback:18400/v1")
        );
        assert_eq!(
            resolve_env_override_base_url("noether", Some(&env)).as_deref(),
            Some("http://fallback:18400/v1")
        );

        env.insert(IA_LLM_URL_ENV.into(), "http://ia-gw:18400".into());
        assert_eq!(
            resolve_env_override_base_url("huygens", Some(&env)).as_deref(),
            Some("http://ia-gw:18400/v1")
        );
        assert_eq!(
            resolve_env_override_base_url("noether-snn", Some(&env)).as_deref(),
            Some("http://ia-gw:18400/v1")
        );

        env.insert(HUYGENS_URL_ENV.into(), "https://wolf1.netscale.internal:18400".into());
        env.insert(NOETHER_URL_ENV.into(), "https://noether1.netscale.internal:18401".into());
        assert_eq!(
            resolve_env_override_base_url("huygens-q4-35b-a3b-zero-fp", Some(&env)).as_deref(),
            Some("https://wolf1.netscale.internal:18400/v1")
        );
        assert_eq!(
            resolve_env_override_base_url("noether", Some(&env)).as_deref(),
            Some("https://noether1.netscale.internal:18401/v1")
        );
    }

    #[test]
    fn parses_live_models_and_mounted_wcart_cartridges() {
        let payload = json!({
            "object": "list",
            "data": [
                {
                    "id": "huygens-q4-35b-a3b-zero-fp",
                    "object": "model",
                    "owned_by": "innovation-algebra"
                },
                {
                    "id": "client-acme-expert.wcart",
                    "object": "model",
                    "title": "Acme Domain Expert Cartridge"
                }
            ]
        });
        let models = parse_wsplmsvr_models_response(IA_PROVIDER_ID, "http://wolf1:18400", &payload);
        assert!(models.iter().any(|m| m.id == DEFAULT_HUYGENS_MODEL_ID && m.base_url == "http://wolf1:18400/v1"));
        let cart = models.iter().find(|m| m.id == "client-acme-expert.wcart").expect("cartridge discovered");
        assert_eq!(cart.name, "Acme Domain Expert Cartridge");
        assert_eq!(cart.provider, IA_PROVIDER_ID);
        assert_eq!(cart.api, known_api::OPENAI_COMPLETIONS);
    }
}
