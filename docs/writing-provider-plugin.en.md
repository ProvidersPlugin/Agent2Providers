# Writing a Provider Plugin (WASM)

**English** · [简体中文](./writing-provider-plugin.md)

This guide explains how to build standalone WebAssembly (`wasm32-unknown-unknown`) provider plugins for **Agent2API**—either as a contribution to this repository or in your own third-party GitHub repository.

For the full capability matrix and host protocol reference, see the main repository documentation: [Agent2API Provider Plugin Guide](https://github.com/aimod-cc/Agent2API/blob/main/docs/provider-plugins.md).

---

## 1. Architecture & Sandbox Boundaries

Agent2API runs provider plugins as **single-provider standalone WASM packages**:

- **No-WASI sandbox**: Must target `wasm32-unknown-unknown` with zero `wasi_snapshot_preview1` / `wasi:*` imports. Plugins cannot directly access local files, environment variables, or raw sockets.
- **Explicit least-privilege declarations**: All HTTP calls, credential storage, streaming, and login flows go through host capabilities declared in `wasm.json` (`requires`, exact `https://host[:port]` `origins`, or constrained single-label subdomain wildcards `https://*.<registrable-domain>`).
- **One provider per package**: Accounts and model catalogs are strictly isolated per provider. Custom `ui/` directories are forbidden; Agent2API renders declared login forms natively on desktop, web, and mobile.
- **Package limits**: ZIP ≤ **24 MiB**, `.wasm` binary ≤ **16 MiB**, `memory_mib` between **8** and **256** (default `128`; the host floors ordinary calls at `128` and chat calls at `256`, then scales with the inbound message up to 1 GiB). A single message between host and plugin is capped at **128 MiB** and the per-call resource pool at **128 MiB**; after `3.7.4`, `protocol.request` aligns with the plugin's active single-message limit (returning HTTP 413 when exceeded, while streaming `protocol.push` keeps its 4 MiB per-chunk output cap). Plugins built with an older SDK that does not report the limit keep running at 16 MiB (see [Section 8](#8-protocol-change-log)).

---

## 2. Prerequisites

- Rust 1.88+ with the WebAssembly target installed:
  ```bash
  rustup target add wasm32-unknown-unknown
  ```
- Node.js 20+ (for the workspace build script `wasm/build.mjs`).

---

## 3. Directory Layout

### Inside this repository

Create `wasm/<provider>/` and add it to `workspace.members` in `wasm/Cargo.toml`:

```text
wasm/<provider>/
├─ Cargo.toml
├─ pack.json
├─ wasm.json
├─ assets/
│  └─ <provider>.svg
└─ src/
   └─ lib.rs
```

### In a standalone third-party repository

Place `pack.json` and `wasm.json` at the **repository root** so Agent2API's `#agent2api-plugin` auto-discovery and direct GitHub installer can inspect your metadata directly:

```text
my-provider-plugin/
├─ Cargo.toml
├─ pack.json
├─ wasm.json
├─ assets/
│  └─ my-provider.svg
└─ src/
   └─ lib.rs
```

---

## 4. Manifest Files

### `pack.json`

```json
{
  "id": "agent2api-wasm-myprovider",
  "name": "MyProvider",
  "description": "Brief summary of supported capabilities (chat, login, models, usage).",
  "version": "0.1.0",
  "protocol": 1,
  "license": "MIT",
  "providers": [
    {
      "id": "myprovider",
      "label": "MyProvider",
      "order": 100,
      "default_enabled": true
    }
  ],
  "entry": {
    "wasm32-unknown-unknown": "myprovider.wasm"
  },
  "icons": "assets",
  "homepage": "https://github.com/your-org/agent2api-plugin-myprovider"
}
```

- `protocol` must be `1`, and `providers` must contain exactly **1** entry.
- Optional `min_app_version` / `minAppVersion` (valid semver string) declares the minimum Agent2API host version required by this release. **Never add unsupported top-level fields to `wasm.json`** (older hosts reject unknown top-level keys during strict validation).
- Do not add a `ui` field or include a `ui/` folder.

### `wasm.json`

```json
{
  "abi": 1,
  "verified": false,
  "requires": [
    "http.v1",
    "http.timeout.v1",
    "accounts.cas.v1",
    "accounts.identity.v1",
    "clock.v1",
    "catalog.v1",
    "chat.stream.v1",
    "login.forms.v1",
    "errors.v1"
  ],
  "origins": [
    "https://api.example.com"
  ],
  "memory_mib": 128,
  "concurrency": 4
}
```

- `abi` must be `1`. Keep `verified: false` until verified against real accounts.
- `origins` accepts exact `https://host[:port]` origins as well as constrained single-label subdomain wildcards (`https://*.<registrable-domain>`, default port 443 only; matches one DNS label only, never bare domains or multi-level subdomains; rejects reserved/local TLDs, common public suffixes, and shared multi-tenant cloud/hosting domains; no paths, query strings, or credentials; redirects remain disabled and direct connections block private/loopback IPs).
- `requires`: declare only what the plugin uses. Open capabilities include HTTP/streaming (`http.v1`, `http.timeout.v1`, `http.account-origin.v1`, `websocket.v1`, `chat.stream.v1`), accounts & catalogs (`accounts.cas.v1`, `accounts.identity.v1`, `catalog.v1`, `catalog.accounts.v1`), login & CAPTCHA (`login.forms.v1`, `login.interaction.v1`, `login.callback.v1`, `login.device.v1`, `login.sms.v1`, `login.managed.v1`, `login.loopback.v1`, `login.captcha.aliyun.v1`, `login.captcha.geetest.v1`, `login.captcha.alicom4.v1`, `login.sms.alicom4.v1`), check-in & token-pool verification (`verification.claim.v1`, `verification.account.v1`), resources & images (`resources.v1`, `resources.inbound-images.v1`, `resources.fetch-public.v1`, `images.v1`), tasks & desktop switching (`tasks.v1`, `desktop.launch.v1`), and runtime/utility APIs (`locks.v1`, `clock.v1`, `random.v1`, `state.v1`, `sessions.v1`, `settings.v1`, `settings.schema.v1`, `runtime.*`, `request.context.v1`, `errors.v1`).

---

## 5. Minimal Skeleton

### `Cargo.toml`

Inside this repo:

```toml
[package]
name = "agent2api-wasm-myprovider"
version = "0.1.0"
edition = "2021"

[lib]
crate-type = ["cdylib"]

[dependencies]
agent2api-wasm-sdk = { path = "../sdk" }
serde = { version = "1", features = ["derive"] }
serde_json = "1"
```

In a standalone repo, depend on `agent2api-wasm-sdk` via Git:

```toml
[dependencies]
agent2api-wasm-sdk = { git = "https://github.com/ProvidersPlugin/Agent2Providers.git", package = "agent2api-wasm-sdk" }
```

### `src/lib.rs`

```rust
use agent2api_wasm_sdk as sdk;
use serde_json::{json, Value};

fn handle(method: &str, params: Value) -> Result<Value, sdk::Error> {
    match method {
        "provider.manifest" => Ok(json!({
            "id": "myprovider",
            "label": "MyProvider",
            "supports_chat": true,
            "supports_models": true,
            "supports_refresh": false,
            "supports_usage": false,
            "supports_checkin": false,
            "supports_claims": false
        })),
        "models.list" => Ok(json!({
            "models": [{ "id": "my-model-1", "label": "My Model 1" }]
        })),
        "chat.stream" => Ok(json!({ "finish_reason": "stop" })),
        _ => Err(sdk::Error::unsupported(method)),
    }
}

sdk::export_provider!(handle);
```

See [`wasm/commandcode/src/lib.rs`](../wasm/commandcode/src/lib.rs) for a compact end-to-end reference.

---

## 6. Build & Local Testing

Inside this repository:

```bash
node wasm/build.mjs <provider>
```

Outputs `wasm/dist/<id>-<version>-wasm32-unknown-unknown.zip` and its `.sha256` checksum.

In a standalone repository, run `cargo build --release --target wasm32-unknown-unknown` and zip `pack.json`, `wasm.json`, `<entry>.wasm`, and `assets/` at the **ZIP root** into `<id>-<version>-wasm32-unknown-unknown.zip`.

Install locally via Agent2API → **Plugins** → **More actions** → **Install from file**.

---

## 7. Publishing Third-Party Plugins

1. **GitHub Topic Auto-Discovery (Recommended)**: Put `pack.json` and `wasm.json` at the repo root, publish a non-draft/non-prerelease GitHub Release with `*-wasm32-unknown-unknown.zip` (and optional `.sha256`), and tag the repository with topic **`agent2api-plugin`**.
2. **Direct GitHub Install**: Users can paste `owner/repo` or your repository URL into **Plugins → Install from GitHub**.
3. **Custom Plugin Source**: Host a static `schemaVersion: 2` (backward-compatible with `schemaVersion: 1`) catalog JSON file (format documented in the [Agent2API Plugin Development Overview](https://github.com/aimod-cc/Agent2API/blob/main/docs/plugin-development.md)).

---

## 8. Protocol Change Log

### `3.8.1` — Multiline & Placeholder Fields in Provider Settings Schema and Script Provider Declarative Config Forms

- **What changed**: Extended the shared `provider_settings::Schema` (used by both WASM provider `settings_schema` and script provider `optionsSchema`) with optional `Field` properties `placeholder` (plain string or localized object, `string` / `number` only), `multiline` (boolean, `string` only), and `rows` (integer `2..=20`, valid only when `multiline: true`). Enabling `multiline: true` on a `string` field raises its limit from `8,192 chars / 16 KiB` to **`65,536 chars / 128 KiB`** (single-line strings remain capped at `8,192 chars / 16 KiB`). Also added declarative configuration forms for script providers (OpenCode / NPM script plugins) via static `package.json` `magpie.settingsSchema` / `magpie.settings_schema` (highest priority), module hooks `settingsSchema` / `settings_schema` / `auth.settingsSchema` / `auth.settings_schema`, or v2 definitions `settingsSchema` / `settings_schema` (`version: 1`, ≤ 128 KiB, up to 64 fields, `string` / `number` / `boolean` / `select` only—no `upstream_version`, `storage_provider`, `runtime_overrides`, or credential-like keys; invalid schemas do not block loading and fall back to JSON editing with `optionsSchemaError`). The management API supports incremental `optionsPatch` updates (passing `null`, or `""` when `empty_is_default: true`, removes the key to restore default while preserving undeclared advanced JSON keys and untouched legacy values) alongside `optionValues` / `optionEffective` / `optionInvalid` readback.
- **Effective from**: Agent2API `3.8.1` (built-in Skill `1.0.19`).
- **Compatibility & migration**: **100% backward-compatible** with existing plugins. WASM / Web provider plugins using `placeholder` / `multiline` / `rows` or multiline values exceeding `8,192 chars / 16 KiB` are rejected by older hosts (`< 3.8.1`, which enforce strict `deny_unknown_fields`), so declare `"min_app_version": "3.8.1"` in `pack.json`; script plugins declaring `settingsSchema` are silently ignored on older hosts and fall back to advanced JSON editing without error.

### `3.8.0` — Allowlisted Creator `funding`, Login Prompt `description` & Clearable Inputs, and Static SMS Login Prompts

- **What changed**: `pack.json` accepts optional `funding` (string, `{ "url", "label"? }`, or up to 3 allowlisted sponsorship URLs across GitHub Sponsors, Afdian, Ko-fi, Buy Me a Coffee, Open Collective, Patreon, Liberapay, Polar; community discovery falls back to `.github/FUNDING.yml`), rendered inside the plugin details dialog only with admin-side hide overrides. Login prompts add optional `description` (alias `hint`, ≤ 500 chars) helper text and native one-click Clear / Restore Default actions for optional non-secret text fields across desktop, web, and mobile. SMS login (`login.sms.v1`) now allows up to 8 static non-secret `prompts` (excluding reserved SMS keys) passed via `params.inputs` to `login.sms.send` and `login.sms.verify`. Community conduct: never silently force-bind referral codes—expose optional referral inputs transparently in login forms with `default` + `description` so users can edit or clear freely.
- **Effective from**: Agent2API `3.8.0` (built-in Skill `1.0.18`).
- **Compatibility & migration**: **100% backward-compatible** with existing plugins; older hosts safely ignore `pack.json.funding` and prompt `description`. Plugins declaring `prompts` on an SMS login method must set `"min_app_version": "3.8.0"` and upgrade older hosts first.

### After `3.7.8` — Multi-Engine Check-In / Claim CAPTCHA (`verification.claim.v1`)

- **What changed**: Expanded `verification.claim.v1` lease validation and desktop/web/mobile check-in verification dialogs from Aliyun V2/V3 only to all **10 built-in cross-platform CAPTCHA engines**: `aliyun`, `tcaptcha`, `geetest4`, `alicom4`, `geetest`, `yidun`, `dingxiang`, `turnstile`, `recaptcha`, and `hcaptcha` (no new `requires` flags). Made `skipModelRequest` optional in `request.config`, aligned engine-specific fields strictly with `login.captcha.*.v1` / `sms::Challenge`, kept `aliyun` `param` opaque while encoding the other 9 engines as compact JSON strings (e.g. `tcaptcha`: `{"ticket":"...","randstr":"..."}`; `geetest4`/`alicom4`: `{"lot_number":"...","captcha_output":"...","pass_token":"...","gen_time":"..."}`), reused `/api/plugin-captcha/frame/{engine}` and `srcDoc` dialogs with shared busy-locking against task CAPTCHAs, and extended a short wake window after accepted non-Aliyun submissions to pick up dynamic re-challenges on fresh leases.
- **Effective from**: First Agent2API host release after `3.7.8` (built-in Skill `1.0.17`).
- **Compatibility & migration**: 100% backward-compatible with all existing plugins (Aliyun V2/V3 flows unchanged). Plugins using non-Aliyun engines in `verification.claim.v1` are rejected on hosts `<= 3.7.8`; declare `min_app_version` in `pack.json` and upgrade the host first.

### After `3.7.7` — 7 New Built-In Cross-Platform CAPTCHA Engines & Host-Served Isolated Frames

- **What changed**: Added 7 new login & SMS CAPTCHA capabilities alongside Aliyun V2/V3, Geetest v3, and Alicom4: `login.captcha.tcaptcha.v1` (Tencent TCaptcha 2.0 CN/Global, optional `aidEncrypted` → `{ ticket, randstr }`), `login.captcha.geetest4.v1` (GeeTest v4 `gt4.js` → `{ lot_number, captcha_output, pass_token, gen_time }`), `login.captcha.yidun.v1` (NetEase YiDun NECaptcha → `{ validate, token? }`), `login.captcha.dingxiang.v1` (DingXiang → `{ token }`), `login.captcha.turnstile.v1` (Cloudflare Turnstile → `{ token }`), `login.captcha.recaptcha.v1` (Google reCAPTCHA v2 with `recaptcha.net` / `google` mirror → `{ token }`), and `login.captcha.hcaptcha.v1` (hCaptcha → `{ token }`). Relaxed all non-Aliyun `login.captcha.*.v1` prerequisites to accept either `login.interaction.v1` or `login.sms.v1`, and enabled all 7 new engines in interactive login, initial `sms.challenge`, and dynamic SMS challenges across desktop, web, and mobile. Origin-sensitive widgets (`tcaptcha`, `yidun`, `dingxiang`, `turnstile`, `recaptcha`, `hcaptcha`) run inside dedicated host-served static pages (`/api/plugin-captcha/frame/{engine}`) with per-engine strict CSP (zero `'self'` `connect-src`) and `MessageChannel` handshakes; sites strictly bound to their own production hostname (e.g. Turnstile `110200`) remain supported via desktop `login.webview-capture.v1`. Updated `agent2api-wasm-sdk` with matching `login::*` structs, `Captcha::*` constructors, and `sms::Challenge::*` variants.
- **Effective from**: First Agent2API host release after `3.7.7`, paired with updated `agent2api-wasm-sdk` and built-in Skill `1.0.16`.
- **Compatibility & migration**: 100% backward-compatible with all existing plugins (`protocol: 1`, `abi: 1`, and legacy CAPTCHA capabilities unchanged). Plugins using the new capabilities are gated on older hosts (`<= 3.7.7`) with an app-upgrade prompt; set `min_app_version` in `pack.json` accordingly.

### `3.7.7` / Later Releases — Optional `min_app_version` / `minAppVersion` in `pack.json` & Release-Level Compatibility Metadata

- **What changed**: Added optional `min_app_version` / `minAppVersion` (valid semver string) in `pack.json`. The admin backend, website `/api/plugins/catalog` fallback, and community feed (`community-plugins.json`) now expose release-level `abi`, `requires`, and `minAppVersion` (taking the semver max of the explicit declaration and feature-derived minimums) so clients can run pre-download compatibility checks and skip incompatible auto-updates. Release batch validation also verifies that declared values are valid semver. **Never add unsupported top-level fields to `wasm.json`** (older hosts reject them as an invalid WASM permission manifest).
- **Effective from**: Client pre-download gating and auto-update skipping take effect in Agent2API `3.7.7` and later releases (admin catalog feeds support it immediately).
- **Compatibility & migration**: 100% backward-compatible with existing plugins (all new fields are optional; existing plugins need no changes and older clients ignore new catalog fields).

### After `3.7.5` — Optional Account-Based Web Fetch (`web-search.capabilities` / `web-fetch.fetch`)

- **What changed**: Extended the optional `admin.action` `"web-search.capabilities"` response (`version: 1`) with `"fetch": true` and optional `"max_fetch_urls"` (`1..=10`, default `10`), decoupled from `"search": true` so provider plugins can offer search-only, fetch-only (without `max_query_chars`), or both with no new `requires` flags. Added optional `admin.action` `"web-fetch.fetch"` accepting `{ "urls", "timeout_seconds" }` and returning `{ "pages": [{ "requestedUrl"|"requested_url"?, "url", "title"?, "content"|"markdown"|"text", "publishedDate"|"published_date"? }], "errors"?: [{ "url", "code"?, "message"? }] }`. The host chunks batches serially per bound account by `max_fetch_urls`, preserves input order, clips content, enforces `KeyScope` provider allowlists across Skill / REST (`/api/web-search/fetch`) / MCP, and supports fetch connection tests (`operation: "fetch"`).
- **Effective from**: First Agent2API host release after `3.7.5` (built-in Skill `1.0.14`).
- **Compatibility & migration**: 100% backward-compatible for all existing official and third-party plugins (`protocol: 1`, `abi: 1`, and `requires` unchanged; legacy `"search": true` plugins default to `fetch: false`). Plugins declaring `"fetch": true` are not recognized as fetch sources on older hosts (`<= 3.7.5`) — upgrade the Agent2API host first.

### After `3.7.5` — Generic Host Foundations (`crypto.pow.v1`, `login.webview-capture.v1`, `desktop.credentials.declarative.v1`, Expanded `custom_loopback_profiles`)

- **What changed**: Added provider-agnostic bounded PoW solver `crypto.pow.v1` (`crypto.pow.solve`: `cap_sha256`, `sha256_prefix`, `keccak256_match`/`deepseek_hash_v1`; max 4 concurrent, 60 s, 8,000,000 hashes, 2,000,000 difficulty; legacy `crypto.deepseek-pow.v1` and `crypto.monkeycode-cap.v1` stay intact and delegate to it). Expanded `managed_login.custom_loopback_profiles` by replacing vendor prefix bans with exact-match blocking of the 6 legacy built-in profile IDs, raising limits to 16 ports / 48 authorization origins, and removing the `kiro`-only cap. Added declarative desktop WebView login capture `login.webview-capture.v1` (`wasm.json` `webview_capture`, no custom scripts; exact public HTTPS `target_origins` within `origins`, PSL same-site `cookie_domains`, all declared required cookies/localStorage keys non-empty, `stable_ms` ≤ 10 s). Added declarative read-only desktop credential reader `desktop.credentials.declarative.v1` (`wasm.json` `desktop_credentials`: `json_file`, read-only `sqlite`, `keyring`; sensitive-path/symlink blocked, optional `remote_snapshot: true`). `agent2api-wasm-sdk` adds matching `sdk::pow`, `sdk::desktop_credentials`, and `sdk::webview_capture` helpers.
- **Effective from**: First Agent2API host release after `3.7.5` (built-in Skill `1.0.13`).
- **Compatibility & migration**: 100% backward-compatible for all existing official and third-party plugins (`protocol: 1`, `abi: 1`, and legacy capabilities/helpers unchanged). Plugins adopting the new capabilities or expanded loopback limits require upgrading the Agent2API host (`<= 3.7.5` rejects them at manifest validation).

### After `3.7.5` — Unified Account Error Semantics (`error_semantics`), Dynamic Login Window Hints & Runtime Plugin Icons

- **What changed**: Host credential maintenance, usage queries, account warmup, and conversation forwarding now act on a closed set of standard account-error semantics instead of hardcoded per-provider error codes. Plugins can declare an optional top-level `error_semantics` array in `provider.info` (`[{ "semantic": "<name>", "codes": ["..."] }]`, up to 32 entries / 64 codes each) using the 7 canonical semantics: `relogin_required`, `refresh_unconfirmed`, `verification_required`, `service_restricted`, `account_ineligible`, `quota_exhausted`, and `no_usage_retry`. `agent2api-wasm-sdk::error_rules` adds `SEMANTIC_*` constants, `semantic(...)`, and `attach_semantics(...)` (and `sdk::Error` adds an optional `account_semantic` field omitted by default). Desktop login also adds optional `callbackUrls` / `callbacks` and `login_ui` flags (`allowHttpsPopups`, `directLoopbackCallback`, `socialRestore`) in `login.start`, and `/plugins/runtime/providers/<id>.(png|svg|webp|jpg)` now resolves icons dynamically from installed plugin packages before falling back to bundled icons.
- **Effective from**: First Agent2API host release after `3.7.5`, paired with updated `agent2api-wasm-sdk`.
- **Compatibility & migration**: 100% backward-compatible for all existing official and third-party plugins (`protocol: 1`, `abi: 1`, `requires` unchanged; all new fields are optional). Declaring `error_semantics` in `provider.info` is safe on older hosts (`<= 3.7.5` silently ignores unknown handshake keys) without changing existing runtime error codes; avoid serializing `sdk::Error.account_semantic` when targeting hosts `<= 3.7.5` (older hosts enforce strict field validation on runtime error objects).

### After `3.7.4` — `protocol.request` Limit Aligned with Channel Message Cap & Clear 413 / Resource Limit Diagnostics

- **What changed**: Raised the host `protocol.request` input/output JSON limit under `protocol.convert.v1` from the hardcoded 4 MiB to align with the plugin's active single-message cap (**128 MiB** for current SDK builds, **16 MiB** for legacy SDK builds without `a2a_message_limit`, reserving the 11-byte reply envelope) and added `limits.protocolRequestBytes` (128 MiB) to the `init` contract while keeping streaming `protocol.push` at 4 MiB per chunk. Oversized `protocol.request` payloads now return `plugin_request_too_large` (HTTP **413** / non-retryable `BadRequest`) with explicit size and guidance instead of 503 `plugin_resource_limit`, stopping repeated client retries. Also expanded `plugin_resource_limit` host message pass-through and logged/preserved sanitized fallback detail instead of swallowing the root cause.
- **Effective from**: First Agent2API host release after `3.7.4` (built-in Skill `1.0.12`).
- **Compatibility & migration**: 100% backward-compatible for all existing plugins with **no code or build changes required** (`protocol: 1`, `abi: 1`, `requires` unchanged). Current SDK plugins gain 128 MiB `protocol.request` headroom immediately on host upgrade; legacy SDK plugins automatically move from 4 MiB to 16 MiB (rebuild against the latest `agent2api-wasm-sdk` to reach 128 MiB).

### After `3.7.3` — `desktop.launch.v1` `presence_file` Storage & Keyring Deletion

- **What changed**: Extended `wasm.json` `desktop_launch.clients[].resources[].storage` with `"kind": "presence_file"` (subject to the existing safe path allowlist, max 4 KiB, supported on Windows and Linux; `desktop.launch.read` exposes a boolean, `desktop.launch.prepare` accepts `true` to create an empty marker file or `false` to delete it, with full CAS locking, encrypted backup, and rollback). Also extended `"kind": "keyring"` in `desktop.launch.prepare` to accept `null` for deleting an alternate Windows Credential Manager slot with full backup/restore. The official `wasm/antigravity` plugin now clears `~/.gemini/antigravity-unified-session` and `gemini:antigravity-unified` when switching Antigravity 2.41+ accounts.
- **Effective from**: First Agent2API host release after `3.7.3`, paired with updated `agent2api-wasm-antigravity` and built-in Skill `1.0.11`.
- **Compatibility & migration**: 100% backward-compatible for existing plugins (`protocol: 1`, `abi: 1` unchanged). Plugins declaring `presence_file` or passing `null` to `keyring` are rejected on older hosts (`<= 3.7.3`) — upgrade the Agent2API host before updating the plugin.

### After `3.6.11` — Static Outbound Keyword Replacement Rules in `wasm.json` (`sanitize_rules`)

- **What changed**: Added optional static `sanitize_rules` array in `wasm.json` (no extra `requires` capability needed; up to 32 rules per plugin, `pattern` / `replacement` up to 1024 chars each, supporting `literal` / `regex`, regex-deletion `repeat`, and `roles` scoping). Rules apply strictly to the declaring plugin's own provider only (under the global Keyword Replacement switch); users can inspect, toggle, edit, delete, or restore defaults per plugin in **Settings → Security → Keyword Replacement**, and user overrides persist across plugin upgrades/restarts and are cleaned up on uninstall.
- **Effective from**: First Agent2API host release after `3.6.11` (built-in Skill `1.0.10`).
- **Compatibility & migration**: 100% backward-compatible for existing plugins (`protocol: 1`, `abi: 1` unchanged). Plugins declaring `sanitize_rules` are rejected by older hosts (`<= 3.6.11`) due to strict manifest validation — upgrade the Agent2API host first.

### After `3.6.8` — Flexible Generic Web Auth Callbacks (`managed_login.custom_loopback_profiles` & `login.callback.v1`)

- **What changed**: Expanded `wasm.json` `managed_login.custom_loopback_profiles` (up to 8 profiles; top-level `authorization_origins` may be omitted when using only custom profiles) with optional `callback_method` (`"get"` / `"post_form"` with CORS-pinned `POST application/x-www-form-urlencoded` + `OPTIONS` preflight restricted to declared `authorization_origins`), `require_state` (`false` requires ephemeral `ports: [0]` for CSRF safety), `state_param`, `code_param`, `redirect_in_query`, `redirect_param`, and `allow_poll_completion` (lets `login.poll` atomically finish after a browser step is published). Also enabled chained multi-stage callbacks (up to 6 step transitions per flow: after `login.input.take` in `login.callback`, plugins can open the next loopback lease and publish the next browser/CAPTCHA step), added path-bound `GET /api/session/login/wasm-callback/{flow}` plus `callback_url_with_flow` and `callback_origin` injection for `login.callback.v1`, and added `publish_browser_with_options`, `CallbackInput`, and `take_callback_input` to `agent2api-wasm-sdk::login::managed`.
- **Effective from**: First Agent2API host release after `3.6.8`, paired with updated `agent2api-wasm-sdk`.
- **Compatibility & migration**: 100% backward-compatible for existing plugins (`protocol: 1`, `abi: 1`, all new fields optional with legacy defaults). Plugins using the new fields or `/api/session/login/wasm-callback/{flow}` require upgrading older hosts (`<= 3.6.8`) first.

### After `3.6.6` — Broad Third-Party Capability Opening (CAPTCHA, Universal QR, Inbound Images, Verification Pool & Custom Loopback OAuth)

- **What changed**: Removed official-only allowlist gates on multiple host capabilities so any third-party WASM provider can declare and use them: inbound chat image resource channel (`resources.inbound-images.v1`), universal QR login (`login.interaction.v1` `qr` supporting offline `text`, validated inline `imageDataUrl`, and `origins`-allowlisted HTTPS `url`), login & SMS Aliyun V2/V3 and custom-`captchaId` Alicom4 CAPTCHA (`login.captcha.aliyun.v1`, `login.captcha.alicom4.v1`, `login.sms.alicom4.v1`), per-account/model-request CAPTCHA token pool (`verification.account.v1`, native UI across desktop/web/mobile + `/api/verification/captcha`), and sandboxed custom loopback OAuth callbacks (`wasm.json` `managed_login.custom_loopback_profiles`, plus mobile managed login UI). Updated `agent2api-wasm-sdk` with `login::AliyunCaptcha`, `login::Alicom4`, `login::Captcha`, `login::Qr`, and `login::sms::Challenge::Aliyun`. Also formally documented already-open capabilities (`verification.claim.v1`, `login.sms.v1`, `login.device.v1`, `login.captcha.geetest.v1`, `login.callback.v1`, `tasks.v1`, `http.account-origin.v1`, `desktop.launch.v1`, `runtime.*`, `request.context.v1`).
- **Effective from**: First Agent2API host release after `3.6.6`, paired with updated `agent2api-wasm-sdk`.
- **Compatibility & migration**: 100% backward-compatible for existing plugins (`protocol: 1`, `abi: 1` unchanged). Plugins declaring newly opened capabilities or `managed_login.custom_loopback_profiles` are rejected by older hosts (`<= 3.6.6`) at manifest validation — upgrade the Agent2API host before installing them.

### After `3.6.6` — Constrained Single-Label Subdomain Wildcards in `wasm.json` `origins`

- **What changed**: Extended `wasm.json` `origins` to accept constrained single-label subdomain wildcards (`https://*.<registrable-domain>`) alongside exact `https://host[:port]` origins for providers whose gateway dynamically assigns sibling subdomains at runtime (such as QwenWork's MaaS session `base_url`). Enforces default port 443 only, single-label matching only (never bare or multi-level subdomains), rejects reserved/local TLDs, common 2-level public suffixes (`com.cn`, `co.uk`, etc.), and shared multi-tenant hosting/cloud domains (`github.io`, `workers.dev`, `amazonaws.com`, `aliyuncs.com`, etc.), forbids overlap with `account_origin`, keeps redirects disabled, and blocks loopback/private/reserved IPs on direct connections (preserving explicit/system proxy remote DNS and TUN FakeIP). Community discovery (`#agent2api-plugin`) and custom catalog normalization support the same syntax. The official `wasm/qwenwork-intl` plugin now uses `https://*.qwenwork.ai` to integrate the desktop `chat-modes` catalog and MaaS session channel.
- **Effective from**: First Agent2API host release after `3.6.6`, paired with updated `agent2api-wasm-qwenwork-intl`.
- **Compatibility & migration**: 100% backward-compatible for existing plugins using exact `origins`. Installing a plugin declaring `https://*.<domain>` on an older host (`<= 3.6.6`) is rejected at manifest validation — upgrade the Agent2API host before updating the plugin.

### After `3.6.2-beta.3` — Linux `switch_only` Support & Remote Server Switching in `desktop.launch.v1`

- **What changed**: Extended `wasm.json` `desktop_launch.clients[]` validation to accept `"platform": "linux"` (restricted to `"switch_only": true`, `"identity": { "kind": "elf_executable" }` or `"json_product"`, `home`/`installation` roots, and `json_file`/`sqlite` storage), and updated `desktop.launch.check` / `prepare` context `platform` to pass the selected client's declared platform instead of hardcoding `"windows"`. The official `wasm/antigravity` plugin adds a `cli-linux` client entry for Linux `agy` CLI credential switching.
- **Effective from**: First Agent2API host release after `3.6.2-beta.3`, paired with updated `agent2api-wasm-antigravity`.
- **Compatibility & migration**: 100% backward-compatible for existing plugins without Linux `desktop_launch` clients. Installing a plugin declaring `"platform": "linux"` on an older host is rejected at manifest validation — upgrade the Agent2API host before updating the plugin.

### After `3.6.2-beta.2` — Official Antigravity ACP Host Capability (`antigravity.acp.v1`)

- **What changed**: Added the provider-restricted host capability `antigravity.acp.v1` (exclusive to the official `antigravity` provider; requires `accounts.cas.v1`, `chat.stream.v1`, `catalog.v1`, `login.forms.v1`) and the matching `agent2api_wasm_sdk::antigravity_acp` module. The official `wasm/antigravity` plugin now delegates chat streaming, client tool calls (via the host's built-in loopback MCP bridge), model listing (`agy models`), usage queries (`agy usage --json`), official token refresh, and official login (`agy acp --login`) to the verified unmodified `agy` CLI with per-account isolated `--gemini_dir` directories, clearing `origins` and removing direct CloudCode reverse proxy and direct image generation/editing while seamlessly reusing stored OAuth credentials (returning `antigravity_scope_relogin` if upstream enforces the `aicode` scope on legacy 6-scope tokens). `pack.json` / `wasm.json` schemas, ABI (`1`), and all generic capabilities are unchanged.
- **Effective from**: First Agent2API host release after `3.6.2-beta.2`, paired with `agent2api-wasm-antigravity` rebuilt against the updated SDK (pin exact versions on release).
- **Compatibility & migration**: 100% backward-compatible for all third-party and other official plugins (no changes needed; third-party plugins must not declare `antigravity.acp.v1`). Update the Agent2API host before updating to the new Antigravity plugin; existing stored Antigravity accounts are reused without recreating them.

### After `3.6.2-beta.2` — Unified Catalog & `schemaVersion: 2` Across All 3 Plugin Types

- **What changed**: `#agent2api-plugin` auto-discovery (`community-plugins.json`, `schemaVersion: 2`), direct GitHub installation, and Custom Plugin Sources (`schemaVersion: 1` or `2`) now support all three categories (`agent`/`web`, `scheduled_task`, `local_collector`). Legacy `community-wasm.json` (`schemaVersion: 1`) continues serving provider-only items for older clients.
- **Effective from**: First Agent2API release after `3.6.2-beta.2`.
- **Compatibility & migration**: 100% backward-compatible with all existing third-party provider plugins and `schemaVersion: 1` custom sources; no repository or build changes are needed for providers.

### 2026-11 — Single message limit raised from 16 MiB to 128 MiB

**What changed**

- Host ↔ plugin single message cap (inbound request, plugin output, plugin→host calls, host replies): 16 MiB → **128 MiB**.
- `agent2api-wasm-sdk`: own cap raised to 128 MiB, auto-resource body cap 64 → 128 MiB, and a new `a2a_message_limit` export (generated by `sdk::export_provider!`) that the host reads before letting a large message through.
- Host: per-call resource pool 96 → 128 MiB; instance memory and inbound compute budget now scale with the inbound message (memory capped at 1 GiB, fuel at 64e9), so large messages are no longer cut off mid-way by a resource error.
- Plugins in this repository: transport guards that were hard-coded against the old 16 MiB cap (Kiro, Kuku, Accio, QwenWork, Qoder, Antigravity, Trae, WorkBuddy) now reference `agent2api_wasm_sdk::MAX_MESSAGE`.
- Unchanged: `pack.json` / `wasm.json` formats, ABI (still `1`), the `requires` capability list, package size caps, image generation/edit entry limits, and the CatPaw fixed-turn protocol budgets.

**Effective from**: the first Agent2API host release after 3.6.1, together with plugins in this repository rebuilt against the updated SDK (pin the exact version numbers when the release is cut).

**Compatibility**

- Old plugin + new host: unchanged behavior at 16 MiB; larger requests are rejected before entering the instance with HTTP 413 / `plugin_request_too_large` and a prompt to update the plugin.
- New plugin + old host: unchanged behavior; the old host ignores the extra export and keeps enforcing its own 16 MiB cap.

**Migration for third-party plugins**

1. Rebuild against the updated `agent2api-wasm-sdk`; no code changes are required and `a2a_message_limit` must not be hand-written.
2. Derive your own transport guards from `agent2api_wasm_sdk::MAX_MESSAGE` instead of hard-coding 14/16 MiB.
3. Keep sending large bodies through `resources.v1` chunking (declare it in `requires`); the SDK switches automatically above 1 MiB.
