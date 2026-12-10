2026-12-10

# NOTE: First-Class `huygens` / `wsplmsvr` Provider in `pi-rs` (`vm-zr60`)

## Context & Objective

Per operator direction (`vm-zr60`, project `zeta`), standardize interactive chat with IA's own models (`Huygens`, `Noether`, and mounted `.wcart` / archetype cartridges) on `pi-rs` instead of maintaining a separate ad-hoc `wsp chat` CLI.

`wsplmsvr` (`/home/oumy/work/emgine/rust/wsp/src/bin/wsplmsvr.rs` + `openai_harness.rs`) exposes a standard OpenAI-compatible HTTP/1.1 + SSE API on default port `18400`:
- `GET /v1/models` — lists mounted cortical backbones (`huygens-q4-35b-a3b-zero-fp`, `huygens-weebus`, `wsp-snn`, `wsp-ar-wspslm05`, `wsp-slm-gen-wspslm04`, `wsp-slm`) plus all mounted `.wcart` / archetype cartridges (`wsp-prism-lite`, `wsp-prism-authentic`, `wsp-drk`, etc.).
- `POST /v1/chat/completions` — supports `stream: true` SSE (`data: {...}\n\n` ... `data: [DONE]\n\n`) with `choices[0].delta.content`, `finish_reason`, `usage`, optional `wsp_meta`, and optional request fields `archetype` and `session_id`.

## Governing Principles

- **EMgine Architecture Principles (`docs/ARCHITECTURE-PRINCIPLES.md`)**:
  - **Principle 37** (track work before starting): `vm-zr60` moved to `in_progress` before implementation.
  - **Principle 31 / 26 / 32** (fixer does not verify or close): implementation will be verified locally with `cargo test`, pushed, and transitioned to `--type verification --status open` for live target verification against `wolf1` `wsplmsvr`.
  - **Principle 33** (shared Cargo target dir): use the repo's shared `target` directory, never isolated `/tmp` target dirs.
  - **Principle 51 / 53** (own-stack compounding / LHLS): wire `wsplmsvr` cleanly into `pi-rs`'s standard `Provider` + `openai-completions` stack rather than duplicating transport or UI code.
- **Operator QL Gateway Rule (`AGENTS.md`)**: No internal QL/service ACLs or required API keys — Calvin is the gateway. `huygens` / `wsplmsvr` must work without requiring any external vendor API key, and must not send a bogus `Authorization: Bearer <authenticated>` header when no key is explicitly configured.

## Design

1. **New provider module `crates/pi-ai/src/providers/huygens.rs`**:
   - Primary provider ID `"huygens"` (`huygens_provider()`) and alias `"wsplmsvr"` (`wsplmsvr_provider()`).
   - Default base URL: `http://127.0.0.1:18400/v1`, overridable via `HUYGENS_URL` or `WSPLMSVR_URL` (automatically normalized to end with `/v1`).
   - Ambient no-key auth (`HuygensAuth` implementing `ApiKeyAuth`): always resolves without requiring an external API key, returning `AUTHENTICATED_MARKER` (unless an explicit key is supplied) and the resolved `base_url`.
   - Default baseline model catalog:
     - `huygens-q4-35b-a3b-zero-fp` (default)
     - `huygens`
     - `huygens-weebus`
     - `noether`
     - `noether-snn`
     - `wsp-prism-lite`
     - `wsp-prism-authentic`
     - `wsp-drk`
     - `wsp-slm-gen-wspslm04`
   - Dynamic `refresh_models` against `GET {base_url}/models` to discover live models and mounted `.wcart` cartridges, merging them with baseline entries and degrading cleanly if the local server is offline.
   - `HuygensStreams` wrapper around `openai_completions_api()`:
     - Resolves `HUYGENS_URL` / `WSPLMSVR_URL` at request time.
     - Injects optional `archetype` (from `options.extra["archetype"]` or `HUYGENS_ARCHETYPE` / `WSPLMSVR_ARCHETYPE` / `HUYGENS_CARTRIDGE` / `WSPLMSVR_CARTRIDGE`) and `session_id` into `/v1/chat/completions` payloads.
2. **OpenAI Completions compatibility (`crates/pi-ai/src/api/openai_completions.rs`)**:
   - Allow key-less requests for `"huygens"` and `"wsplmsvr"` in `get_client_api_key`.
   - Omit `Authorization` header in `build_headers` when `api_key` is empty or `AUTHENTICATED_MARKER`.
   - Recognize `"huygens"` / `"wsplmsvr"` in `detect_compat` (`supports_store: false`, `supports_developer_role: true`, `supports_reasoning_effort: false`, `supports_usage_in_streaming: true`).
3. **Registry & CLI wiring**:
   - Register `huygens_provider()` and `wsplmsvr_provider()` in `crates/pi-ai/src/providers/all.rs`, `crates/pi-ai/src/types.rs` (`KNOWN_PROVIDERS`), and `crates/pi-ai/src/env_api_keys.rs`.
   - Bypass `pi.dev` remote catalog wrapping for `"huygens" | "wsplmsvr"` in `crates/pi-coding-agent/src/core/model_runtime.rs`.
   - Register default model `"huygens-q4-35b-a3b-zero-fp"` for `"huygens"` and `"wsplmsvr"` in `DEFAULT_MODEL_PER_PROVIDER` (`crates/pi-coding-agent/src/core/model_resolver.rs`).

## Risks & Assumptions

- Existing tests in `pi-ai` and `pi-coding-agent` that check `get_available()` or `find_initial_model()` with no cloud API keys might observe `huygens` / `wsplmsvr` as available. We will run the full workspace `cargo test` suite to verify compatibility and adjust if any test assumes zero available providers in an empty environment.
- Live `wolf1` `wsplmsvr` verification is out of scope for implementation commit and will be handed off in `vm-zr60` (`--type verification`).

## Validation Plan

1. Unit tests in `crates/pi-ai/src/providers/huygens.rs` and `crates/pi-ai/tests/huygens_provider.rs`:
   - Provider registration (`huygens` and `wsplmsvr` in `builtin_models`).
   - Base URL resolution & normalization (`WSPLMSVR_URL`, `HUYGENS_URL`, default `http://127.0.0.1:18400/v1`).
   - `/v1/models` dynamic discovery parsing (including mounted `.wcart` cartridges).
   - End-to-end mock HTTP server test verifying `/v1/chat/completions` request construction (no forced `Authorization` header, `archetype` & `session_id` injection) and SSE streaming response + usage parsing.
2. Full `cargo test` across `/home/oumy/work/pi-rs`.

## Verification Results

All local checks passed on 2026-12-10:
- `cargo test -p pi-ai --test huygens_provider`: 3 passed, 0 failed (provider registration & keyless auth, mock `wsplmsvr` SSE streaming with no `Authorization` header + `archetype`/`session_id` forwarding, and live `/v1/models` `.wcart` cartridge discovery).
- `cargo test -p pi-ai --lib providers::huygens`: 3 passed, 0 failed (URL normalization, env precedence, `/v1/models` parsing).
- `cargo test -p pi-ai --no-fail-fast -- --test-threads=1`: full `pi-ai` suite passed (0 failures across all unit & integration tests, including `catalog`, `fidelity_audit`, `ts_ported` 258 passed).
- `cargo test -p pi-coding-agent --test model_runtime --test model_registry --test virtual_models --test acp_mode`: all passed (41 + registry + 15 + acp_mode, 0 failures).
- `cargo test -p pi-coding-agent --lib core::model_resolver` / `core::golden_config_tests` / `cli::args`: all passed (0 failures).
- `cargo run -p pi-coding-agent --bin pi -- --list-models huygens`: exited 0 and listed all 9 `huygens` models + `wsplmsvr` alias entries without any external API key configured.

## Usage

```sh
# Chat with Huygens via local wsplmsvr (default http://127.0.0.1:18400/v1):
pi --provider huygens --model huygens-q4-35b-a3b-zero-fp

# Chat with Huygens / Noether / mounted .wcart cartridge on a remote wsplmsvr (e.g. wolf1):
WSPLMSVR_URL=http://wolf1:18400 pi --provider huygens --model huygens-q4-35b-a3b-zero-fp
WSPLMSVR_URL=http://wolf1:18400 pi --provider wsplmsvr --model noether
WSPLMSVR_URL=http://wolf1:18400 HUYGENS_ARCHETYPE=wsp-prism-lite pi --provider huygens --model huygens
```

