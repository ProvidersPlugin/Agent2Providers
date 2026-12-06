# Writing a Provider Plugin (WASM)

**English** · [简体中文](./writing-provider-plugin.md)

This guide explains how to build standalone WebAssembly (`wasm32-unknown-unknown`) provider plugins for **Agent2API**—either as a contribution to this repository or in your own third-party GitHub repository.

For the full capability matrix and host protocol reference, see the main repository documentation: [Agent2API Provider Plugin Guide](https://github.com/aimod-cc/Agent2API/blob/main/docs/provider-plugins.md).

---

## 1. Architecture & Sandbox Boundaries

Agent2API runs provider plugins as **single-provider standalone WASM packages**:

- **No-WASI sandbox**: Must target `wasm32-unknown-unknown` with zero `wasi_snapshot_preview1` / `wasi:*` imports. Plugins cannot directly access local files, environment variables, or raw sockets.
- **Explicit least-privilege declarations**: All HTTP calls, credential storage, streaming, and login flows go through host capabilities declared in `wasm.json` (`requires` and exact `https://host[:port]` `origins` without wildcards).
- **One provider per package**: Accounts and model catalogs are strictly isolated per provider. Custom `ui/` directories are forbidden; Agent2API renders declared login forms natively on desktop, web, and mobile.
- **Package limits**: ZIP ≤ **24 MiB**, `.wasm` binary ≤ **16 MiB**, `memory_mib` between **8** and **256** (default `128`; the host floors ordinary calls at `128` and chat calls at `256`, then scales with the inbound message up to 1 GiB). A single message between host and plugin is capped at **128 MiB** and the per-call resource pool at **128 MiB**; plugins built with an older SDK that does not report the limit keep running at 16 MiB (see [Section 8](#8-protocol-change-log)).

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
- `origins` accepts exact `https://` origins only (no wildcards, paths, query strings, or credentials).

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
