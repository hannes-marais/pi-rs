2026-12-10
Updated: 2026-12-10

# NOTE: First-Class `ia` / `wsplmsvr` Provider with NetScale DNS SRV Discovery in `pi-rs` (`vm-zr60`)

## Context & Objective

Per operator direction (`vm-zr60`, project `zeta`), standardize interactive chat with IA's own models (`Huygens`, `Noether`, and mounted `.wcart` / archetype cartridges) on `pi-rs` instead of maintaining a separate ad-hoc `wsp chat` CLI.

Following operator review:
1. Renamed the canonical provider ID from `huygens` to `ia` (since `huygens` and `noether` are model families, not providers), keeping `wsplmsvr` as an alias.
2. Added zero-dependency RFC 1035 UDP NetScale DNS SRV endpoint discovery (`NETSCALE_DNS_ADDR`, default `127.0.0.1:53535`, ~300ms timeout) so `pi --provider ia --model huygens` and `pi --provider ia --model noether` auto-discover their live NetScale endpoints without manual URL configuration.

`wsplmsvr` (`/home/oumy/work/emgine/rust/wsp/src/bin/wsplmsvr.rs` + `openai_harness.rs`) exposes a standard OpenAI-compatible HTTP/1.1 + SSE API on default port `18400`:
- `GET /v1/models` — lists mounted cortical backbones (`huygens-q4-35b-a3b-zero-fp`, `huygens-weebus`, `wsp-snn`, `wsp-ar-wspslm05`, `wsp-slm-gen-wspslm04`, `wsp-slm`) plus all mounted `.wcart` / archetype cartridges (`wsp-prism-lite`, `wsp-prism-authentic`, `wsp-drk`, etc.).
- `POST /v1/chat/completions` — supports `stream: true` SSE (`data: {...}\n\n` ... `data: [DONE]\n\n`) with `choices[0].delta.content`, `finish_reason`, `usage`, optional `wsp_meta`, and optional request fields `archetype` and `session_id`.

## Governing Principles

- **EMgine Architecture Principles (`docs/ARCHITECTURE-PRINCIPLES.md`)**:
  - **Principle 37** (track work before starting): tracked under `vm-zr60`.
  - **Principle 31 / 26 / 32** (fixer does not verify or close): verified locally with `cargo test` and CLI smoke test, pushed, and left in `verification` for live target verification against `wolf1` `wsplmsvr`.
  - **Principle 33** (shared Cargo target dir): uses the repo's shared `target` directory.
  - **Principle 51 / 53** (own-stack compounding / LHLS): wires IA's models and NetScale SRV discovery into `pi-rs`'s standard `Provider` + `openai-completions` stack with zero new crate dependencies.
- **Operator QL Gateway Rule (`AGENTS.md`)**: No internal QL/service ACLs or required API keys — Calvin is the gateway. `ia` / `wsplmsvr` works without any external vendor API key and omits synthetic `Authorization` headers.

## Design

1. **Provider module `crates/pi-ai/src/providers/ia.rs`**:
   - Primary provider ID `"ia"` (`ia_provider()`) and alias `"wsplmsvr"` (`wsplmsvr_provider()`).
   - **Per-model endpoint resolution order**:
     1. Explicit environment variable override:
        - `noether*` models: `NOETHER_URL` → `IA_LLM_URL` → `WSPLMSVR_URL`
        - `huygens*` / other models: `HUYGENS_URL` → `IA_LLM_URL` → `WSPLMSVR_URL`
     2. NetScale DNS SRV lookup (`NETSCALE_DNS_ADDR`, default `127.0.0.1:53535`, 300ms UDP timeout, immediate fallback on `ConnectionRefused`):
        - `noether*`: `_https._tcp.noether.netscale.internal`, `_http._tcp.noether.netscale.internal`, `_https._tcp.ia-llm.netscale.internal`, `_http._tcp.ia-llm.netscale.internal`, `_http._tcp.wsplmsvr.netscale.internal`
        - `huygens*` / default: `_https._tcp.huygens.netscale.internal`, `_http._tcp.huygens.netscale.internal`, `_https._tcp.ia-llm.netscale.internal`, `_http._tcp.ia-llm.netscale.internal`, `_http._tcp.wsplmsvr.netscale.internal`
        - Selects lowest `priority`, highest `weight` SRV target and formats `https://<target>:<port>/v1` or `http://<target>:<port>/v1`.
     3. Local fallback: `http://127.0.0.1:18400/v1`.
   - Default baseline model catalog: `huygens-q4-35b-a3b-zero-fp` (default), `huygens`, `huygens-weebus`, `noether`, `noether-snn`, `wsp-prism-lite`, `wsp-prism-authentic`, `wsp-drk`, `wsp-slm-gen-wspslm04`.
   - Dynamic `refresh_models` against `GET {base_url}/models` (using the same NetScale DNS SRV / env resolution) to discover live models and mounted `.wcart` cartridges, degrading cleanly when offline.
   - `IaStreams` wrapper around `openai_completions_api()` applying per-model URL resolution and injecting optional `archetype` (`HUYGENS_ARCHETYPE` / `WSPLMSVR_ARCHETYPE` / `HUYGENS_CARTRIDGE` / `WSPLMSVR_CARTRIDGE` / `options.extra`) and `session_id`.
2. **OpenAI Completions compatibility (`crates/pi-ai/src/api/openai_completions.rs`)**:
   - Allows keyless requests for `"ia"` and `"wsplmsvr"`, omits `Authorization` header when empty or `AUTHENTICATED_MARKER`, and sets `wsplmsvr`-friendly `ResolvedCompat` defaults (`supports_store: false`, `supports_developer_role: true`, `supports_reasoning_effort: false`, `supports_usage_in_streaming: true`).
3. **Registry & CLI wiring**:
   - Registered `ia_provider()` and `wsplmsvr_provider()` in `crates/pi-ai/src/providers/all.rs`, `crates/pi-ai/src/types.rs` (`KNOWN_PROVIDERS`), and `crates/pi-ai/src/env_api_keys.rs`.
   - Bypassed `pi.dev` remote catalog wrapping for `"ia" | "wsplmsvr"` in `crates/pi-coding-agent/src/core/model_runtime.rs`.
   - Registered default model `"huygens-q4-35b-a3b-zero-fp"` for `"ia"` and `"wsplmsvr"` in `DEFAULT_MODEL_PER_PROVIDER` (`crates/pi-coding-agent/src/core/model_resolver.rs`).

## Verification Results

All local checks passed on 2026-12-10:
- `cargo test -p pi-ai --test ia_provider`: 4 passed, 0 failed (`ia`/`wsplmsvr` registration & keyless auth + `"huygens"` removed as provider ID, mock `wsplmsvr` SSE streaming with no `Authorization` header + `archetype`/`session_id` forwarding, mock UDP NetScale DNS SRV per-model resolution + priority/weight sorting + instant offline fallback, and `/v1/models` `.wcart` discovery via NetScale SRV).
- `cargo test -p pi-ai --lib providers::ia`: 3 passed, 0 failed (URL normalization, model-aware env precedence, `/v1/models` parsing).
- `cargo test -p pi-ai -- --test-threads=1`: full `pi-ai` suite passed (0 failures).
- `cargo test -p pi-coding-agent --test model_runtime --test model_registry --test virtual_models --test acp_mode`: all passed (0 failures).
- `cargo test -p pi-coding-agent --lib core::model_resolver` and `core::golden_config_tests`: all passed (0 failures).
- `cargo run -p pi-coding-agent --bin pi -- --list-models ia`: exited 0 and listed all 9 `ia` models (`huygens`, `huygens-q4-35b-a3b-zero-fp`, `huygens-weebus`, `noether`, `noether-snn`, `wsp-drk`, `wsp-prism-authentic`, `wsp-prism-lite`, `wsp-slm-gen-wspslm04`) without any API key configured.

## Usage

```sh
# Auto-discover Huygens or Noether via NetScale DNS SRV (127.0.0.1:53535) or local fallback (127.0.0.1:18400):
pi --provider ia --model huygens
pi --provider ia --model huygens-q4-35b-a3b-zero-fp
pi --provider ia --model noether

# Explicit endpoint overrides or .wcart archetype selection:
HUYGENS_URL=http://wolf1:18400 pi --provider ia --model huygens-q4-35b-a3b-zero-fp
NOETHER_URL=http://wolf1:18401 pi --provider ia --model noether
WSPLMSVR_URL=http://wolf1:18400 HUYGENS_ARCHETYPE=wsp-prism-lite pi --provider ia --model huygens
```
