# Ultraroute Rust Provider Architecture

## 1. Module Hierarchy (`backend-rust/src/providers/`)

```text
backend-rust/src/providers/
├── mod.rs                      # ProviderFamily, WireFormat, prepare_request(), parse_upstream_error()
├── registry.rs                 # ProviderRegistry embedded loader, alias normalization, custom node helpers
├── families/
│   ├── mod.rs
│   ├── openai_compatible.rs    # Standard OpenAI chat/completions, generic suffixes, Azure, Ollama, Vertex Partner
│   ├── anthropic.rs            # Anthropic /v1/messages, Claude, OpenCode Go, Xiaomi TokenPlan, anthropic-compatible-*
│   └── gemini.rs               # Google AI Studio (Gemini), Vertex AI, Gemini CLI envelope, Antigravity
└── auth/
    ├── mod.rs
    ├── oauth_flows.rs          # OAuth/IDE token-backed clients (Codex, GitHub, Qwen, iFlow, CommandCode)
    ├── signed_clients.rs       # Proprietary signing / RPC clients (Qoder COSY, Cursor Connect-RPC)
    └── cookie_web.rs           # Cookie / web-session & EventStream clients (Kiro, Grok Web, Perplexity Web)
```

Runtime HTTP execution, SSE translation, token refresh, and stream error handling live in `backend-rust/src/executors.rs` and `backend-rust/src/translators.rs`, consuming `PreparedUpstreamRequest` and `WireFormat` returned by `providers::prepare_request()`.

---

## 2. Static Registry & Custom Nodes (`registry.rs`)

- **Embedded configuration:** `ProviderRegistry::load_embedded()` loads `backend-rust/config/providers.json` and `backend-rust/config/provider_models.json` at compile time (`include_str!`).
- **Alias & ID normalization:** `ProviderRegistry::normalize_id()` resolves exact IDs, alias strings, and case-insensitive matches cleanly (`alias_to_id` / `id_to_alias`).
- **Static model lookup:** `ProviderRegistry::static_models_for(provider_id, alias)` resolves bundled model definitions with `kind_type` and `is_free` metadata.
- **Custom node classification:**
  - `openai-compatible-*` → `is_openai_compatible_provider()` (`ProviderFamily::OpenAiCompatible`)
  - `anthropic-compatible-*` → `is_anthropic_compatible_provider()` (`ProviderFamily::Anthropic`, routes `/chat/completions` to `/messages` with `x-api-key`)
  - `custom-embedding-*` → `is_custom_embedding_provider()`
  - Any of the above → `is_custom_node_provider()`

Custom nodes created at runtime are persisted in SQLite/PostgreSQL (`providerNodes`) and validated against SSRF rules via `safety::validate_external_url()`.

---

## 3. Request Preparation & Protocol Families (`mod.rs`)

`providers::prepare_request()` routes outbound requests along two axes:

1. **Endpoint suffix:** Non-`/chat/completions` suffixes (such as `/embeddings`, `/images/generations`, `/audio/speech`, `/audio/transcriptions`, `/responses`) delegate directly to `families::openai_compatible::prepare_openai_generic()`.
2. **Provider protocol dispatch:**
   - **OpenAI-Compatible (`ProviderFamily::OpenAiCompatible`):** Standard bearer/header OpenAI payloads plus Azure API-version routing, local Ollama, and Vertex Partner.
   - **Anthropic (`ProviderFamily::Anthropic`):** Converts OpenAI messages/tools into Anthropic `/messages` payloads (`anthropic`, `claude`, `opencode-go`, `xiaomi-tokenplan`, `anthropic-compatible-*`, or custom endpoints with `x-api-key` + `/messages`).
   - **Gemini (`ProviderFamily::Gemini`):** Generates Gemini, Vertex AI, Gemini CLI envelope, and Antigravity payloads.
   - **Custom / Auth-Specific (`ProviderFamily::CustomProtocol`):**
     - `auth/oauth_flows.rs` for OAuth/token adapters (`codex`, `github`, `qwen`, `iflow`, `commandcode`)
     - `auth/signed_clients.rs` for signed/binary RPC (`qoder`, `cursor`)
     - `auth/cookie_web.rs` for cookie/web/EventStream protocols (`kiro`, `grok-web`, `perplexity-web`)

`classify_provider_family(provider_id, auth_header, base_url)` provides consistent family inspection for routing diagnostics and tests.

`parse_upstream_error(status, body_text)` normalizes OpenAI/Google JSON errors, extracts `google.rpc.RetryInfo.retryDelay` on HTTP `429`, and runs `safety::redact_secrets()` before messages reach clients or logs.

---

## 4. Adding a New Provider

### Config-Only Provider (OpenAI- or Anthropic-Compatible)
1. Add the provider entry to `backend-rust/config/providers.json` (`id`, `name`, `alias`, `baseUrl`, `modelsUrl`, `authType`, `authHeader`, `serviceKinds`, `format`).
2. Optionally add bundled static models to `backend-rust/config/provider_models.json`.
3. Rebuild Rust so `include_str!` picks up the updated registry; OpenAI-compatible and Anthropic-compatible providers require zero new Rust handler code.

### Custom Wire Protocol or Auth Flow
1. Choose the appropriate module under `backend-rust/src/providers/families/` or `backend-rust/src/providers/auth/`.
2. Add a `prepare_<provider>(...) -> PreparedUpstreamRequest` builder (plus a `WireFormat` variant in `mod.rs` and response/stream translator in `translators.rs` if non-standard).
3. Wire the provider ID in `providers::prepare_request()` and `classify_provider_family()`.
4. If the provider uses OAuth/device flows or quota polling, wire its endpoints in `routes/oauth_proxy.rs` / `routes/usage_quota.rs` and add unit tests in the module's `#[cfg(test)]` block.

---

## 5. Security & Credential Sanitization Rules

- **Deep stripping (`safety::sanitize_connection_json`):** All connection objects returned via `/api/providers`, `/api/models/bootstrap`, `/api/models/compatibility`, and test payloads recursively strip keys matching `is_sensitive_connection_key()` (including nested `providerSpecificData` secrets): `*secret`, `*password`, `*passwd`, `*apikey`, `*privatekey`, `*secretkey`, `*cookie(s)`, `*credential(s)`, and `*token` (preserving non-secret metadata like `maxTokens`, `tokenType`, `tokenExpiresAt`, `baseUrl`).
- **Log & error redaction (`safety::redact_secrets`):** Strips `sk-`, `pk-`, `ghp_`, `gho_`, `AIza`, `xoxb-`, and `Bearer ` tokens from upstream error messages before returning HTTP responses or persisting test details.
- **SSRF defense (`safety::validate_external_url`):** Blocks loopback, RFC1918 private ranges, CGNAT (`100.64.0.0/10`), link-local/cloud metadata (`169.254.0.0/16`), IPv4-mapped/compatible IPv6 addresses, and `.local`/`.internal`/`.localhost` hostnames unless `ALLOW_PRIVATE_UPSTREAMS=true` is explicitly set for local testing or trusted self-hosted deployments.
- **Zero uncached secret exposure:** `CacheStore` never caches raw `providerConnections`, admin credentials, or API key hashes.
