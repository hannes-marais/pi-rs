//! Huygens / `wsplmsvr` provider for IA's own models (`Huygens`, `Noether`, and mounted `.wcart` cartridges).
//!
//! Speaks `wsplmsvr`'s OpenAI-compatible HTTP/1.1 + SSE surface (`GET /v1/models`,
//! `POST /v1/chat/completions`) without requiring any external vendor API key
//! (Calvin is the gateway; internal services enforce no per-tool API keys).

use std::sync::Arc;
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

/// Canonical provider ID for IA's Huygens / `wsplmsvr` endpoint.
pub const HUYGENS_PROVIDER_ID: &str = "huygens";
/// Alias provider ID targeting the same `wsplmsvr` OpenAI-compatible server.
pub const WSPLMSVR_PROVIDER_ID: &str = "wsplmsvr";
/// Default local `wsplmsvr` OpenAI-compatible base URL (`DEFAULT_WSPLM_PORT = 18400`).
pub const DEFAULT_WSPLMSVR_BASE_URL: &str = "http://127.0.0.1:18400/v1";
/// Default model ID served by `wsplmsvr` when Huygens Slot-0 is mounted.
pub const DEFAULT_HUYGENS_MODEL_ID: &str = "huygens-q4-35b-a3b-zero-fp";

pub const HUYGENS_URL_ENV: &str = "HUYGENS_URL";
pub const WSPLMSVR_URL_ENV: &str = "WSPLMSVR_URL";
pub const HUYGENS_ARCHETYPE_ENV: &str = "HUYGENS_ARCHETYPE";
pub const WSPLMSVR_ARCHETYPE_ENV: &str = "WSPLMSVR_ARCHETYPE";
pub const HUYGENS_CARTRIDGE_ENV: &str = "HUYGENS_CARTRIDGE";
pub const WSPLMSVR_CARTRIDGE_ENV: &str = "WSPLMSVR_CARTRIDGE";

const MODELS_DISCOVERY_TIMEOUT_MS: u64 = 5_000;

/// Returns true if `provider` is the `huygens` provider or its `wsplmsvr` alias.
pub fn is_huygens_provider(provider: &str) -> bool {
    provider == HUYGENS_PROVIDER_ID || provider == WSPLMSVR_PROVIDER_ID
}

/// Normalize a `wsplmsvr` base URL so it points at the OpenAI-compatible `/v1` root.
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

/// Resolve the effective `wsplmsvr` base URL from `HUYGENS_URL` / `WSPLMSVR_URL` or `fallback`.
pub fn resolve_wsplmsvr_base_url(fallback: &str, env: Option<&ProviderEnv>) -> String {
    if let Some(url) = get_provider_env_value(HUYGENS_URL_ENV, env) {
        return normalize_wsplmsvr_base_url(&url);
    }
    if let Some(url) = get_provider_env_value(WSPLMSVR_URL_ENV, env) {
        return normalize_wsplmsvr_base_url(&url);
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

/// Default built-in model entries for `huygens` / `wsplmsvr`.
pub fn default_huygens_models(provider_id: &str, base_url: &str) -> Vec<Model> {
    let base_url = normalize_wsplmsvr_base_url(base_url);
    vec![
        chat_model(
            provider_id,
            DEFAULT_HUYGENS_MODEL_ID,
            "Huygens Q4 35B-A3B (Zero-FP)",
            &base_url,
            32_768,
            4_096,
        ),
        chat_model(provider_id, "huygens", "Huygens (Slot-0 Default)", &base_url, 32_768, 4_096),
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
    let mut models = default_huygens_models(provider_id, &base_url);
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

/// Keyless auth for `wsplmsvr` / Huygens: resolves `HUYGENS_URL` / `WSPLMSVR_URL` without
/// requiring any external vendor API key.
struct HuygensAuth {
    default_base_url: String,
}

#[async_trait]
impl ApiKeyAuth for HuygensAuth {
    fn name(&self) -> &str {
        "wsplmsvr / Huygens (no API key required)"
    }

    fn supports_check(&self) -> bool {
        true
    }

    async fn check(&self, input: ApiKeyResolveInput) -> anyhow::Result<Option<AuthCheck>> {
        input.throw_if_aborted()?;
        let source = if input.ctx.env(HUYGENS_URL_ENV).await.is_some_and(|v| !v.trim().is_empty()) {
            HUYGENS_URL_ENV.to_string()
        } else if input.ctx.env(WSPLMSVR_URL_ENV).await.is_some_and(|v| !v.trim().is_empty()) {
            WSPLMSVR_URL_ENV.to_string()
        } else {
            format!("local default ({})", self.default_base_url)
        };
        Ok(Some(AuthCheck { source: Some(source), auth_type: AuthType::ApiKey }))
    }

    async fn resolve(&self, input: ApiKeyResolveInput) -> anyhow::Result<Option<AuthResult>> {
        input.throw_if_aborted()?;
        let mut env = input.credential.as_ref().and_then(|c| c.env.clone()).unwrap_or_default();

        let (base_url, source) = if let Some(url) = input.ctx.env(HUYGENS_URL_ENV).await.filter(|v| !v.trim().is_empty()) {
            let normalized = normalize_wsplmsvr_base_url(&url);
            env.insert(HUYGENS_URL_ENV.to_string(), normalized.clone());
            (normalized, HUYGENS_URL_ENV.to_string())
        } else if let Some(url) = input.ctx.env(WSPLMSVR_URL_ENV).await.filter(|v| !v.trim().is_empty()) {
            let normalized = normalize_wsplmsvr_base_url(&url);
            env.insert(WSPLMSVR_URL_ENV.to_string(), normalized.clone());
            (normalized, WSPLMSVR_URL_ENV.to_string())
        } else {
            (normalize_wsplmsvr_base_url(&self.default_base_url), format!("local default ({})", self.default_base_url))
        };

        for var in [
            HUYGENS_ARCHETYPE_ENV,
            WSPLMSVR_ARCHETYPE_ENV,
            HUYGENS_CARTRIDGE_ENV,
            WSPLMSVR_CARTRIDGE_ENV,
        ] {
            if !env.contains_key(var)
                && let Some(val) = input.ctx.env(var).await.filter(|v| !v.trim().is_empty())
            {
                env.insert(var.to_string(), val);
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
                base_url: Some(base_url),
            },
            env: if env.is_empty() { None } else { Some(env) },
            source: Some(source),
        }))
    }
}

/// Apply `wsplmsvr`-specific base URL normalization and payload fields (`archetype`, `session_id`).
fn prepare_huygens_request(model: &Model, mut options: StreamOptions) -> (Model, StreamOptions) {
    let base_url = if model.base_url.trim().is_empty() || model.base_url == DEFAULT_WSPLMSVR_BASE_URL {
        resolve_wsplmsvr_base_url(&model.base_url, options.env.as_ref())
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

/// Stream wrapper around `openai-completions` that resolves `wsplmsvr` URLs and injects
/// optional `archetype` / `session_id` fields.
pub struct HuygensStreams(pub Arc<dyn ProviderStreams>);

impl ProviderStreams for HuygensStreams {
    fn stream(&self, model: &Model, context: &TranscriptContext, options: StreamOptions) -> AssistantMessageEventStream {
        let (model, options) = prepare_huygens_request(model, options);
        self.0.stream(&model, context, options)
    }

    fn stream_simple(
        &self,
        model: &Model,
        context: &TranscriptContext,
        options: StreamOptions,
    ) -> AssistantMessageEventStream {
        let (model, options) = prepare_huygens_request(model, options);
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

struct HuygensProvider {
    id: String,
    name: String,
    default_base_url: String,
    auth: ProviderAuth,
    baseline: Vec<Model>,
    dynamic: Arc<RwLock<Option<Vec<Model>>>>,
    streams: Arc<dyn ProviderStreams>,
}

#[async_trait]
impl Provider for HuygensProvider {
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
        let base_url = resolve_wsplmsvr_base_url(fallback_base_url, cred_env);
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
                // Local/LAN wsplmsvr may not be running during offline startup; keep baseline catalog.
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

fn build_wsplmsvr_provider(id: &str, name: &str) -> Arc<dyn Provider> {
    let default_base_url = DEFAULT_WSPLMSVR_BASE_URL.to_string();
    let baseline = default_huygens_models(id, &default_base_url);
    Arc::new(HuygensProvider {
        id: id.to_string(),
        name: name.to_string(),
        default_base_url: default_base_url.clone(),
        auth: ProviderAuth {
            api_key: Some(Arc::new(HuygensAuth { default_base_url })),
            oauth: None,
        },
        baseline,
        dynamic: Arc::new(RwLock::new(None)),
        streams: Arc::new(HuygensStreams(openai_completions_api())),
    })
}

/// Primary IA Huygens provider (`--provider huygens`).
pub fn huygens_provider() -> Arc<dyn Provider> {
    build_wsplmsvr_provider(HUYGENS_PROVIDER_ID, "Huygens (wsplmsvr)")
}

/// Alias provider (`--provider wsplmsvr`) targeting the same `wsplmsvr` endpoint.
pub fn wsplmsvr_provider() -> Arc<dyn Provider> {
    build_wsplmsvr_provider(WSPLMSVR_PROVIDER_ID, "wsplmsvr (Huygens / Noether)")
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
    fn resolves_base_url_from_scoped_env_precedence() {
        let mut env = ProviderEnv::new();
        env.insert(WSPLMSVR_URL_ENV.into(), "http://wolf1:18400".into());
        assert_eq!(
            resolve_wsplmsvr_base_url(DEFAULT_WSPLMSVR_BASE_URL, Some(&env)),
            "http://wolf1:18400/v1"
        );
        env.insert(HUYGENS_URL_ENV.into(), "https://huygens.internal:18400/v1".into());
        assert_eq!(
            resolve_wsplmsvr_base_url(DEFAULT_WSPLMSVR_BASE_URL, Some(&env)),
            "https://huygens.internal:18400/v1"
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
        let models = parse_wsplmsvr_models_response(HUYGENS_PROVIDER_ID, "http://wolf1:18400", &payload);
        assert!(models.iter().any(|m| m.id == DEFAULT_HUYGENS_MODEL_ID && m.base_url == "http://wolf1:18400/v1"));
        let cart = models.iter().find(|m| m.id == "client-acme-expert.wcart").expect("cartridge discovered");
        assert_eq!(cart.name, "Acme Domain Expert Cartridge");
        assert_eq!(cart.provider, HUYGENS_PROVIDER_ID);
        assert_eq!(cart.api, known_api::OPENAI_COMPLETIONS);
    }
}
