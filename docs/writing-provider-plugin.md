# 开发提供商插件（WASM）

[English](./writing-provider-plugin.en.md) · **简体中文**

本指南介绍如何为 **Agent2API** 开发独立 WebAssembly（`wasm32-unknown-unknown`）提供商插件——无论是向本仓库贡献新的 Agent 提供商，还是作为第三方开发者在自己的 GitHub 仓库中独立维护与发布。

更完整的宿主能力清单与协议规范，可一并参阅主仓库文档：[Agent2API 提供商插件开发指南](https://github.com/aimod-cc/Agent2API/blob/main/docs/provider-plugins.md)。

---

## 1. 核心架构与安全边界

Agent2API 的提供商插件采用**单提供商独立 WASM 包**架构：

- **无 WASI 沙箱**：只允许编译为 `wasm32-unknown-unknown`，禁止任何 `wasi_snapshot_preview1` / `wasi:*` 导入，不能直接访问本机文件系统、环境变量或任意套接字。
- **按能力与域名最小授权**：所有网络请求、账号读写、流式输出和登录交互都通过宿主能力完成，并在 `wasm.json` 中显式声明 `requires`（能力清单）与 `origins`（精确 `https://host[:port]` 白名单，或受控单级子域通配 `https://*.<注册域名>`）。
- **单包单提供商**：每个插件包只声明一个提供商身份，账号与模型完全隔离；禁止携带自定义 `ui/` 页面目录，登录表单由主程序在桌面端、网页端和移动端统一渲染。
- **体积与资源限制**：ZIP 包最大 **24 MiB**，`.wasm` 文件最大 **16 MiB**，`memory_mib` 范围为 **8–256**（默认 `128`；主程序运行期为普通调用保底 `128`、为对话调用保底 `256`，并按入站消息体积放大，封顶 1 GiB）。主程序与插件之间的单条消息上限为 **128 MiB**，单次调用的资源池为 **128 MiB**，`protocol.request` 请求协议转换（`3.7.4` 之后）同步对齐该单条消息上限（超限返回 413；流式 `protocol.push` 单片输出保持 4 MiB）；用旧版 SDK 构建、未上报上限的插件仍按 16 MiB 运行（详见[第 8 节](#8-协议变更记录)）。

---

## 2. 环境准备

- Rust 1.88+，并安装 WebAssembly 编译目标：
  ```bash
  rustup target add wasm32-unknown-unknown
  ```
- Node.js 20+（用于本仓库打包脚本 `wasm/build.mjs`）。

---

## 3. 目录结构

### 在本仓库中新增提供商

在 `wasm/<provider>/` 下建立独立目录，并将该成员加入 `wasm/Cargo.toml` 的 `workspace.members`：

```text
wasm/<provider>/
├─ Cargo.toml
├─ pack.json
├─ wasm.json
├─ assets/
│  └─ <provider>.svg    # 或 .png / .webp 图标
└─ src/
   └─ lib.rs
```

### 作为第三方独立仓库发布

如果你希望使用 `#agent2api-plugin` 标签自动收录或支持 GitHub 直装，请将 `pack.json` 与 `wasm.json` 放在仓库**根目录**，并在 `Cargo.toml` 中通过 Git 引用本仓库的 `agent2api-wasm-sdk`：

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

## 4. 清单文件

### `pack.json`

```json
{
  "id": "agent2api-wasm-myprovider",
  "name": "MyProvider",
  "description": "一句话说明支持的能力（如对话、登录、模型目录与额度查询）。",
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

- `id`：全局唯一包标识，建议使用 `agent2api-wasm-<name>`，只含小写字母、数字和连字符。
- `protocol`：固定为 `1`。
- `providers`：仅允许包含 **1** 个提供商对象；若属于网页端反代提供商，可额外设置 `"provider_category": "web"`（详见 `Agent2WebProviders`）。
- `min_app_version` / `minAppVersion`（可选）：合法 semver 字符串，声明该插件版本要求的最低主程序版本；**严禁在 `wasm.json` 中新增未支持的顶层字段**（否则旧主程序会因严格校验报「Wasm 权限清单格式无效」）。
- 禁止在 `pack.json` 中声明 `ui` 字段，也禁止在包内放入 `ui/` 目录。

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

- `abi`：固定为 `1`。
- `verified`：完成真实账号全链路验收前必须保持 `false`，不得虚标。
- `origins`：支持精确 `https://host[:port]` 来源及受控单级子域通配来源 `https://*.<注册域名>`（仅默认 443 端口、仅匹配单级子域，不匹配裸域或多级子域，拒绝本机/内网/保留后缀、公共二级后缀与多租户云/托管平台后缀；不含路径、查询参数或账号密码），插件发起的任何 HTTP 请求都必须在白名单内且不跟随重定向。
- `requires`：仅声明实际使用到的能力；常用开放能力涵盖网络与流式（`http.v1`、`http.timeout.v1`、`http.account-origin.v1`、`websocket.v1`、`chat.stream.v1`）、账号与目录（`accounts.cas.v1`、`accounts.identity.v1`、`catalog.v1`、`catalog.accounts.v1`）、登录与人机验证（`login.forms.v1`、`login.interaction.v1`、`login.callback.v1`、`login.device.v1`、`login.sms.v1`、`login.managed.v1`、`login.loopback.v1`、`login.captcha.aliyun.v1`、`login.captcha.geetest.v1`、`login.captcha.alicom4.v1`、`login.sms.alicom4.v1`）、签到与令牌池验证（`verification.claim.v1`、`verification.account.v1`）、资源与图片（`resources.v1`、`resources.inbound-images.v1`、`resources.fetch-public.v1`、`images.v1`）、后台任务与客户端切号（`tasks.v1`、`desktop.launch.v1`）以及基础工具（`locks.v1`、`clock.v1`、`random.v1`、`state.v1`、`sessions.v1`、`settings.v1`、`settings.schema.v1`、`runtime.*`、`request.context.v1`、`errors.v1`）。

---

## 5. 最小代码骨架

### `Cargo.toml`

在本仓库 `wasm/<provider>/Cargo.toml` 中直接路径引用 SDK：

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

在第三方独立仓库中，通过 Git 引用 `agent2api-wasm-sdk`：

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
            "models": [
                { "id": "my-model-1", "label": "My Model 1" }
            ]
        })),
        "chat.stream" => handle_chat_stream(params),
        _ => Err(sdk::Error::unsupported(method)),
    }
}

fn handle_chat_stream(_params: Value) -> Result<Value, sdk::Error> {
    // 1. 从 params 中取出账号标识与请求内容
    // 2. 通过 sdk::http 发起白名单内的上游请求
    // 3. 通过 sdk::chat 推送流式增量文本 / 工具调用 / 用量，并返回结束状态
    Ok(json!({ "finish_reason": "stop" }))
}

sdk::export_provider!(handle);
```

实际实现可直接参考本仓库内的精简范例：[`wasm/commandcode/src/lib.rs`](../wasm/commandcode/src/lib.rs)。

---

## 6. 编译、打包与本地验证

### 在本仓库内构建

```bash
node wasm/build.mjs <provider>
```

产物会输出到 `wasm/dist/<id>-<version>-wasm32-unknown-unknown.zip` 及对应的 `.sha256` 文件。

### 独立仓库手动构建与打包

```bash
cargo build --release --target wasm32-unknown-unknown
# 将 target/wasm32-unknown-unknown/release/<crate>.wasm 重命名为 pack.json 中 entry 指定的文件名
# 与 pack.json、wasm.json、assets/ 一起打平压缩为：
# <id>-<version>-wasm32-unknown-unknown.zip
```

> 压缩包内 `pack.json`、`wasm.json` 和 `.wasm` 文件必须位于压缩包根层级（不要再多套一层顶层目录）。

### 在 Agent2API 中测试

打开 Agent2API → **插件** → **更多操作** → **从文件安装**，选择打包好的 `.zip`。安装前主程序会自动展示该插件声明的网络白名单和权限清单，确认安装后即可在 **账号** 页面添加测试账号。

---

## 7. 第三方发布与收录

开发完成并测试通过后，有三种方式分发给所有 Agent2API 用户：

1. **GitHub Topic 自动收录（推荐）**：
   - 将 `pack.json` 与 `wasm.json` 放在 GitHub 公开仓库根目录；
   - 发布正式 GitHub Release（版本号与 `pack.json` 一致，不能是 Draft/Prerelease），上传 `*-wasm32-unknown-unknown.zip`（建议附带同名 `.sha256`）；
   - 为仓库添加 GitHub Topic：`agent2api-plugin`。Agent2API 后台定时巡检后会自动收录至社区插件目录。
2. **GitHub 仓库直装**：用户可直接将你的仓库地址或 `owner/repo` 粘贴到 Agent2API 的 **插件 → 从 GitHub 仓库安装**。
3. **自建自定义插件源**：提供符合 `schemaVersion: 2`（向下兼容 `schemaVersion: 1`）规范的静态 JSON 清单 URL，用户添加到 **自定义插件源** 后即可一键安装和接收更新（清单格式见[主仓库总览文档](https://github.com/aimod-cc/Agent2API/blob/main/docs/plugin-development.md)）。

---

## 8. 协议变更记录

### 2027-01（3.8.1）：提供商设置表单扩展（`placeholder` / 多行长文本）与脚本提供商声明式配置表单

- **变更内容**：公共 `provider_settings::Schema`（同时作用于 WASM 提供商 `settings_schema` 与脚本提供商 `optionsSchema`）的 `Field` 新增可选属性 `placeholder`（纯文本或本地化多语对象，限 `string` / `number`）、`multiline`（布尔，限 `string`）与 `rows`（整数 `2..=20`，仅 `multiline: true` 时可用）；开启 `multiline: true` 的 `string` 字段文本上限由 `8,192 字符 / 16 KiB` 放宽至 **`65,536 字符 / 128 KiB`**（单行普通文本仍保持 `8,192 字符 / 16 KiB`）。同步为脚本提供商（OpenCode / NPM 脚本插件）新增声明式配置表单协议：支持经静态 `package.json` 的 `magpie.settingsSchema` / `magpie.settings_schema`（优先）、模块钩子 `settingsSchema` / `settings_schema` / `auth.settingsSchema` / `auth.settings_schema` 或 v2 定义 `settingsSchema` / `settings_schema` 声明（约束 `version: 1`、≤ 128 KiB、最多 64 字段、仅支持 `string`/`number`/`boolean`/`select`，禁止 `upstream_version`、`storage_provider`、`runtime_overrides` 与凭证类敏感键名；不合法 schema 不阻断加载，返回 `optionsSchemaError` 自动降级高级 JSON），管理接口支持 `optionsPatch` 增量修改（传 `null` 或 `empty_is_default` 传空串删键恢复默认，无损保留未声明高级参数与未触碰旧值）及 `optionValues` / `optionEffective` / `optionInvalid` 回显。
- **生效版本**：主程序 `3.8.1` 及内置「Agent2API 插件制作」Skill（`1.0.19`）。
- **兼容性与迁移**：既有插件 **100% 向后兼容**。新 WASM / 网页提供商插件若使用了 `placeholder` / `multiline` / `rows` 或超过 `8,192 字符 / 16 KiB` 的多行文本，旧版主程序（`< 3.8.1`）会拒绝未知字段，须在 `pack.json` 声明 `"min_app_version": "3.8.1"`；新脚本插件声明 `settingsSchema` 在旧版主程序上会被自动忽略并回退到高级 JSON，不报错。

### 2027-01（3.8.0）：创作者白名单赞助入口（`funding`）、登录表单说明与一键清空、短信登录支持静态附加字段

- **变更内容**：`pack.json` 新增可选 `funding` 字段（支持单个 URL、`{ "url", "label"? }` 或最多 3 条数组，仅放行 GitHub Sponsors、爱发电、Ko-fi、Buy Me a Coffee、Open Collective、Patreon、Liberapay、Polar 白名单；社区巡检未声明时自动回退读取 `.github/FUNDING.yml`），仅在客户端插件详情页展示并支持管理后台单独隐藏。登录表单字段新增可选 `description`（别名 `hint`，≤ 500 字符）说明文字，非敏感选填文本框自动提供一键「清空」与「恢复默认」；短信登录（`login.sms.v1`）放行最多 8 项非敏感静态 `prompts`（禁用内置保留键与 `secret: true`），校验后经 `params.inputs` 透传给 `login.sms.send` 与 `login.sms.verify`。同时明确社区行为规范：禁止后台静默强绑邀请码，如需提供作者邀请码应以登录页可见选填项（可预填并明示来源、支持清空）透明展示。
- **生效版本**：主程序 `3.8.0` 及内置「Agent2API 插件制作」Skill（`1.0.18`）。
- **兼容性与迁移**：既有插件 **100% 向后兼容**；旧主程序自动忽略 `pack.json.funding` 与字段 `description`。在短信登录中使用 `prompts` 的插件在 `< 3.8.0` 旧主程序上会被拒收，请在 `pack.json` 标注 `"min_app_version": "3.8.0"` 并先升级主程序。

### 2026-12（3.7.8 之后）：`verification.claim.v1` 签到/领取人机验证扩展至全部 10 款跨端内置引擎

- **变更内容**：主程序将 `verification.claim.v1`（宿主租约校验、桌面端/网页端与移动端交互弹窗）从仅支持阿里云 V2/V3 扩展至全部 **10 款跨端内置人机验证引擎**：`aliyun`、`tcaptcha`、`geetest4`、`alicom4`、`geetest`、`yidun`、`dingxiang`、`turnstile`、`recaptcha`、`hcaptcha`（无需新增 `requires`）。`request.config` 的 `skipModelRequest` 放宽为可选布尔值，各引擎专属字段严格对齐 `login.captcha.*.v1` / `sms::Challenge`；`claim.verification.complete` 回传的 `param` 在阿里云保持原字符串，其余 9 款引擎为紧凑 JSON 字符串（如 `tcaptcha`：`{"ticket":"...","randstr":"..."}`、`geetest4`/`alicom4`：`{"lot_number":"...","captcha_output":"...","pass_token":"...","gen_time":"..."}`）；三端界面复用 `/api/plugin-captcha/frame/{engine}` 独立承载页与沙箱弹窗（与定时任务验证共享互斥锁），并在非阿里云回执被接收后自动延展短唤醒窗口以支持动态重发挑战。
- **生效版本**：主程序 `3.7.8` 之后的发布版本及内置「Agent2API 插件制作」Skill（`1.0.17`）。
- **兼容性与迁移**：既有官方与第三方插件 **100% 向后兼容**（阿里云 V2/V3 流程不变）；在 `verification.claim.v1` 中使用非阿里云引擎的新插件在 `<= 3.7.8` 旧主程序上会被拒收，请在 `pack.json` 中标注 `min_app_version` 并先升级主程序。

### 2026-12（3.7.7 之后）：新增 7 款高频跨端人机验证引擎与受控宿主承载页

- **变更内容**：主程序在原有阿里云（V2/V3）、极验三代与阿里号码认证基础上，新增 7 项登录/短信人机验证能力：`login.captcha.tcaptcha.v1`（腾讯验证码 2.0 国内/国际版，支持可选 `aidEncrypted` → `{ ticket, randstr }`）、`login.captcha.geetest4.v1`（极验四代 `gt4.js` → `{ lot_number, captcha_output, pass_token, gen_time }`）、`login.captcha.yidun.v1`（网易易盾 NECaptcha → `{ validate, token? }`）、`login.captcha.dingxiang.v1`（顶象 → `{ token }`）、`login.captcha.turnstile.v1`（Cloudflare Turnstile → `{ token }`）、`login.captcha.recaptcha.v1`（Google reCAPTCHA v2，默认支持 `recaptcha.net` 镜像与 `google` 切换 → `{ token }`）与 `login.captcha.hcaptcha.v1`（hCaptcha → `{ token }`）。同时放宽全部非阿里云 `login.captcha.*.v1` 的前置依赖为 `login.interaction.v1` 或 `login.sms.v1` 任一，且除极验三代外均支持作为短信初始验证（`sms.challenge`）与动态挑战；对校验来源域名的 6 款引擎改由主程序专用静态端点 `/api/plugin-captcha/frame/{engine}` 承载（按引擎严格 CSP、禁止 `connect-src 'self'`、`MessageChannel` 独占握手），强绑官网域名的站点可继续以桌面端 `login.webview-capture.v1` 兜底。`agent2api-wasm-sdk` 同步补齐 7 款引擎的 `login::*` 结构体、`Captcha::*` 构造器与 `sms::Challenge::*` 变体。
- **生效版本**：主程序 `3.7.7` 之后的发布版本、更新后的 `agent2api-wasm-sdk` 及内置「Agent2API 插件制作」Skill（`1.0.16`）。
- **兼容性与迁移**：既有官方与第三方插件 **100% 向后兼容**（`protocol: 1`、`abi: 1` 及原有 3 款人机验证能力不变）；使用新验证能力的插件在 `<= 3.7.7` 旧主程序上会被能力预检拦截并提示升级主程序，建议同步在 `pack.json` 标注对应 `min_app_version`。

### 2026-12（3.7.7 / 后续版本）：`pack.json` 支持可选 `min_app_version` / `minAppVersion` 与分发目录版本级兼容元数据

- **变更内容**：`pack.json` 新增可选字段 `min_app_version` / `minAppVersion`（合法 semver 字符串），管理后台、官网 `/api/plugins/catalog` 及社区目录（`community-plugins.json`）同步在版本级输出 `abi`、`requires`、`minAppVersion`（同时根据特征自动推导最低主程序版本，与显式值取 semver 最大值），供客户端在下载前做兼容预检拦截与跳过自动更新；构建仓库发布校验脚本同步校验该字段为合法 semver。**严禁在 `wasm.json` 中新增未支持的顶层字段**（否则旧主程序会因严格校验报「Wasm 权限清单格式无效」）。
- **生效版本**：主程序 `3.7.7` 及后续版本生效客户端下载前拦截与跳过自动更新（管理后台目录即刻兼容）。
- **兼容性与迁移**：对既有插件 **100% 向后兼容**（所有新增字段均为可选，旧插件无需修改，旧客户端自动忽略目录新字段）。

### 2026-12（3.7.5 之后）：提供商插件支持可选账号型批量网页抓取（`web-search.capabilities` / `web-fetch.fetch`）

- **变更内容**：主程序扩展 `admin.action` `"web-search.capabilities"`（`version: 1`），新增可选 `"fetch": true` 与 `"max_fetch_urls"`（`1..=10`，默认 `10`），并与 `"search": true` 解耦（插件可仅支持搜索、仅支持抓取或同时支持两者，无需新增 `requires`）；同时新增可选 `admin.action` `"web-fetch.fetch"`（入参 `{ "urls", "timeout_seconds" }`，返回 `{ "pages": [{ "requestedUrl"|"requested_url"?, "url", "title"?, "content"|"markdown"|"text", "publishedDate"|"published_date"? }], "errors"?: [{ "url", "code"?, "message"? }] }`）。宿主按 `max_fetch_urls` 对同一绑定账号分批串行抓取、保持输入顺序并裁剪正文，在 Skill / REST（`/api/web-search/fetch`）/ MCP 三通道统一执行网关 Key 提供商权限校验，并在后台支持单测抓取（`operation: "fetch"`）。
- **生效版本**：主程序 `3.7.5` 之后的发布版本及内置「Agent2API 插件制作」Skill（`1.0.14`）。
- **兼容性与迁移**：既有官方与第三方插件 **100% 向后兼容**（`protocol: 1`、`abi: 1`、`requires` 不变；仅声明 `search: true` 的既有插件自动按 `fetch: false` 兼容）；声明 `fetch: true` 的新版插件在 `<= 3.7.5` 旧主程序上不会被识别为抓取来源，使用前需先升级主程序。

### 2026-12（3.7.5 之后）：新增四项通用去耦合宿主能力（`crypto.pow.v1`、`login.webview-capture.v1`、`desktop.credentials.declarative.v1` 及放宽 `custom_loopback_profiles`）

- **变更内容**：主程序新增通用受控 PoW 计算服务 `crypto.pow.v1`（`crypto.pow.solve`，支持 `cap_sha256`、`sha256_prefix`、`keccak256_match`/`deepseek_hash_v1`，限并发 4 / 60 秒 / 8,000,000 哈希 / 难度 2,000,000，旧 `crypto.deepseek-pow.v1` 与 `crypto.monkeycode-cap.v1` 底层复用）；放宽 `managed_login.custom_loopback_profiles`（改为仅精确拦截 6 个内置旧版 profile ID 冲突，端口上限 16、授权来源上限 48，取消 `kiro` 特例上限）；新增声明式桌面端网页抓登录 `login.webview-capture.v1`（`wasm.json` `webview_capture`，无自定义脚本，仅声明属 `origins` 的公网精确 HTTPS `target_origins`、PSL 同站 `cookie_domains`、Cookie/localStorage 白名单与全部必填完成条件、`stable_ms` ≤ 10 秒）；新增声明式本机只读凭据源 `desktop.credentials.declarative.v1`（`wasm.json` `desktop_credentials`，支持 `json_file`、只读 `sqlite` 与 `keyring`，拦截敏感路径/符号链接并支持 `remote_snapshot: true`）。`agent2api-wasm-sdk` 同步补充 `sdk::pow`、`sdk::desktop_credentials` 与 `sdk::webview_capture` 通用封装。
- **生效版本**：主程序 `3.7.5` 之后的发布版本及内置「Agent2API 插件制作」Skill（`1.0.13`）。
- **兼容性与迁移**：既有官方与第三方插件 **100% 向后兼容**（`protocol: 1`、`abi: 1` 与旧能力/旧辅助声明全部保留）；使用新能力或放宽后回环上限的插件在 `<= 3.7.5` 旧主程序上会被校验拦截，安装前需先升级主程序。

### 2026-12（3.7.5 之后）：`provider.info` 新增统一账户错误语义声明（`error_semantics`）、动态登录声明与运行时图标自动加载

- **变更内容**：主程序在凭证维护、余额查询、账号预热与对话转发中改为按统一标准语义自动处置，插件可在 `provider.info` 握手返回中新增可选顶层数组 `error_semantics`（格式 `[{ "semantic": "<标准语义>", "codes": ["..."] }]`，最多 32 条、每条最多 64 个码），支持 7 个标准语义：`relogin_required`、`refresh_unconfirmed`、`verification_required`、`service_restricted`、`account_ineligible`、`quota_exhausted`、`no_usage_retry`；`agent2api-wasm-sdk::error_rules` 同步提供 `SEMANTIC_*` 常量、`semantic(...)` 与 `attach_semantics(...)`（同时在 `sdk::Error` 预留默认不序列化的可选 `account_semantic` 字段）。桌面端登录窗口同步在 `login.start` 响应中新增可选 `callbackUrls` / `callbacks` 与 `login_ui` 行为开关（`allowHttpsPopups`、`directLoopbackCallback`、`socialRestore`），且 `/plugins/runtime/providers/<id>.(png|svg|webp|jpg)` 改为优先从已安装插件包动态读取自带图标。
- **生效版本**：主程序 `3.7.5` 之后的发布版本及更新后的 `agent2api-wasm-sdk`。
- **兼容性与迁移**：既有官方与第三方插件 **100% 向后兼容**（`protocol: 1`、`abi: 1`、`requires` 不变）；在 `provider.info` 中声明 `error_semantics` 对 `<= 3.7.5` 旧主程序完全无害（旧主程序自动忽略），无需改动运行期错误 `code`；注意 `sdk::Error.account_semantic` 仅限主程序 `> 3.7.5` 使用，跨版本分发请优先使用 `provider.info` 的 `error_semantics`。

### 2026-12（3.7.4 之后）：`protocol.request` 协议转换上限对齐插件消息通道（128 MiB / 旧插件 16 MiB）并优化 413 与资源超限报错

- **变更内容**：主程序将 `protocol.convert.v1` 中 `protocol.request` 的入参及转换结果 JSON 大小上限由 4 MiB 放宽为对齐当前插件的单条消息通道上限（新版 SDK 插件 **128 MiB**，旧版未导出 `a2a_message_limit` 的插件 **16 MiB**，预留 11 字节回包信封），并在握手契约 `limits` 中新增 `protocolRequestBytes`（128 MiB）；流式响应转换（`protocol.push`）仍保持 4 MiB 单次输出护栏不变。`protocol.request` 超限时改用 `plugin_request_too_large`（HTTP **413**、不可重试 `BadRequest`）并返回可读尺寸与建议，避免客户端按 503 临时故障重试；同步补齐宿主 `plugin_resource_limit` 内置提示白名单，兜底分支不再静默吞掉底层原因。
- **生效版本**：主程序 `3.7.4` 之后的发布版本及内置「Agent2API 插件制作」Skill（`1.0.12`）。
- **兼容性与迁移**：既有插件 **100% 向后兼容**，无需改代码或重新打包（`protocol: 1`、`abi: 1`、`requires` 不变）；升级主程序后，新版 SDK 插件自动获得 128 MiB 请求协议转换上限，旧版 SDK 插件自动由 4 MiB 放宽至 16 MiB（重编至新版 SDK 可升至 128 MiB）。

### 2026-12（3.7.3 之后）：`desktop.launch.v1` 新增 `presence_file` 标记文件存储与 `keyring` 清空支持

- **变更内容**：主程序 `desktop_launch.clients[].resources[].storage` 新增 `"kind": "presence_file"`（受安全路径校验约束，上限 4 KiB，支持 Windows 与 Linux，按布尔值原子创建空文件或删除，并纳入加密备份与 CAS 回滚），同时 `"kind": "keyring"` 在 `desktop.launch.prepare` 中新增支持传入 `null` 清空指定 Windows 凭据条目（含备份还原）。官方 `wasm/antigravity` 同步适配 Antigravity 2.41+ 双槽位统一登录机制，切号时清理 `~/.gemini/antigravity-unified-session` 标记文件及 `gemini:antigravity-unified` 统一槽位凭据。
- **生效版本**：主程序 `3.7.3` 之后的发布版本、更新后的 `agent2api-wasm-antigravity` 与内置「Agent2API 插件制作」Skill（`1.0.11`）。
- **兼容性与迁移**：既有插件 **100% 向后兼容**（`protocol: 1`、`abi: 1` 不变）；使用 `presence_file` 或向 `keyring` 传 `null` 的新版插件在 `<= 3.7.3` 的旧版主程序上会被校验拒绝，更新插件前请先升级主程序。

### 2026-12（3.6.11 之后）：`wasm.json` 新增静态关键词替换规则声明（`sanitize_rules`）

- **变更内容**：`wasm.json` 新增可选字段 `sanitize_rules`（无需新增 `requires` 能力），允许提供商插件静态声明专属出站关键词替换规则（单插件最多 32 条，`pattern` / `replacement` 各最多 1024 字符，支持 `literal` / `regex`、正则删除重复清理与 `roles` 角色限定）。插件规则仅对该插件自身生效，受全局「关键词替换」开关控制；用户可在「设置 → 安全 → 关键词替换 → 插件自带规则」按来源查看、启停、编辑、删除或一键恢复默认，用户删改不会被插件升级或重启覆盖，卸载插件时自动清理。
- **生效版本**：主程序 `3.6.11` 之后的发布版本及内置「Agent2API 插件制作」Skill（`1.0.10`）。
- **兼容性与迁移**：既有插件 **100% 向后兼容**（`protocol: 1`、`abi: 1` 不变，未声明 `sanitize_rules` 默认为空）；声明了 `sanitize_rules` 的新版插件在 `<= 3.6.11` 的旧版主程序上会被严格清单校验拒绝，安装前请先升级主程序。

### 2026-12（3.6.8 之后）：放宽通用网页授权登录回调（多阶段回调、自定义参数/无 `state`、`POST` 表单回调、双通道轮询完成与路径绑定网关回调）

- **变更内容**：主程序扩展 `wasm.json` 的 `managed_login.custom_loopback_profiles`（最多 8 组，仅用自定义配置时可省略顶层 `authorization_origins`），新增可选字段 `callback_method`（`"get"` / `"post_form"`，支持仅限已声明 `authorization_origins` 的 CORS 锁定 `POST` 表单与 `OPTIONS` 预检）、`require_state`（设为 `false` 时强制 `ports: [0]` 随机高位端口）、`state_param`、`code_param`、`redirect_in_query`、`redirect_param` 与 `allow_poll_completion`（允许发布浏览器步骤后由 `login.poll` 原子收尾）；支持在 `login.callback` 消费本步输入后继续链式开启下一阶段监听并发布下一步（单次登录最多切换 6 步）。同时 `login.callback.v1` 新增路径绑定路由 `GET /api/session/login/wasm-callback/{flow}`，并在 `login.start` 中一并注入 `callback_url_with_flow` 与 `callback_origin`。`agent2api-wasm-sdk` 的 `login::managed` 同步新增 `publish_browser_with_options`、`CallbackInput` 与 `take_callback_input`。
- **生效版本**：主程序 `3.6.8` 之后的发布版本及同步更新后的 `agent2api-wasm-sdk`。
- **兼容性与迁移**：既有插件 **100% 向后兼容**（`protocol: 1`、`abi: 1` 与既有默认值不变）；使用了新增清单字段或 `/api/session/login/wasm-callback/{flow}` 路由的新版插件在 `<= 3.6.8` 的旧版主程序上会被校验拦截或找不到路由，安装前请先升级主程序。

### 2026-12（3.6.6 之后）：全面开放人机验证、通用二维码、入站图片、验证令牌池与受控本机 OAuth 回调

- **变更内容**：主程序解除多项宿主能力的官方白名单限制，向所有第三方 WASM 插件全面开放：入站对话图片资源通道（`resources.inbound-images.v1`）、通用二维码登录（`login.interaction.v1` `qr` 支持离线 `text`、内联 `imageDataUrl` 与 `origins` 白名单 URL）、登录与短信阿里云 V2/V3 及自定义 `captchaId` 的 Alicom4 验证（`login.captcha.aliyun.v1`、`login.captcha.alicom4.v1`、`login.sms.alicom4.v1`）、账号/模型请求验证令牌池（`verification.account.v1`，三端原生管理界面 + `/api/verification/captcha` 通用接口）以及受控自定义本机 OAuth 回调端口（`wasm.json` `managed_login.custom_loopback_profiles`，移动端同步支持托管登录）。`agent2api-wasm-sdk` 同步新增 `login::AliyunCaptcha`、`login::Alicom4`、`login::Captcha`、`login::Qr` 与 `login::sms::Challenge::Aliyun` 类型。同步将已开放的签到验证（`verification.claim.v1`）、短信/设备码/回调登录、插件周期任务（`tasks.v1`）、按账号动态源（`http.account-origin.v1`）与客户端切号（`desktop.launch.v1`）纳入公开能力列表。
- **生效版本**：主程序 `3.6.6` 之后的发布版本及更新后的 `agent2api-wasm-sdk`。
- **兼容性与迁移**：既有插件 **100% 向后兼容**（`protocol: 1`、`abi: 1` 不变）；使用了上述新开放能力的插件在 `<= 3.6.6` 的旧版主程序上会被清单校验拦截，安装前请先升级主程序。

### 2026-12（3.6.6 之后）：`wasm.json` `origins` 新增受控单级子域通配白名单

- **变更内容**：主程序 `wasm.json` 的 `origins` 除精确 `https://host[:port]` 来源外，新增支持受控单级子域通配来源 `https://*.<注册域名>`（仅默认 443 端口、仅匹配单级子域、不匹配裸域或多级子域；拒绝本机/内网/保留后缀、公共二级后缀及常见多租户托管/云平台共享域名；禁止与 `account_origin` 重叠；禁止自动重定向；纯直连时拦截本机/私网/保留段 IP）。第三方目录与 `#agent2api-plugin` 社区巡检同步支持。官方 `wasm/qwenwork-intl` 基于该能力接入桌面 `chat-modes` 模型目录与 MaaS 动态会话通道（`https://*.qwenwork.ai`）。
- **生效版本**：主程序 `3.6.6` 之后的发布版本及更新后的 `agent2api-wasm-qwenwork-intl`。
- **兼容性与迁移**：仅声明精确 `origins` 的既有插件 **100% 向后兼容**；声明了 `https://*.<域名>` 的新版插件在 `<= 3.6.6` 的旧版主程序上会被清单校验拒绝，升级插件前需先升级主程序。

### 2026-12（3.6.2-beta.3 之后）：`desktop.launch.v1` 支持 Linux 命令行切号与远程服务器切号

- **变更内容**：主程序 `desktop_launch.clients[]` 扩展支持 `"platform": "linux"`（仅限 `"switch_only": true`、`"identity": { "kind": "elf_executable" }` 或 `"json_product"`、`home`/`installation` 路径基准与 `json_file`/`sqlite` 存储），并将 `desktop.launch.check` / `prepare` 上下文的 `platform` 按所选客户端平台透传。官方 `wasm/antigravity` 新增 `cli-linux` 客户端声明以支持 Linux 远程服务器上的 `agy` 命令行切号。
- **生效版本**：主程序 `3.6.2-beta.3` 之后的发布版本及更新后的 `agent2api-wasm-antigravity`。
- **兼容性与迁移**：未新增 Linux 客户端声明的既有插件 **100% 向后兼容**；包含 `"platform": "linux"` 的新版插件在旧版主程序上会被清单校验拦截，升级插件前需先升级主程序。

### 2026-12（3.6.2-beta.2 之后）：新增官方 Antigravity 受控 ACP 宿主能力（`antigravity.acp.v1`）

- **变更内容**：主程序新增仅对官方 `antigravity` 提供商开放的受控宿主能力 `antigravity.acp.v1`（依赖 `accounts.cas.v1`、`chat.stream.v1`、`catalog.v1`、`login.forms.v1`），`agent2api-wasm-sdk` 同步新增 `antigravity_acp` 辅助模块。官方 `wasm/antigravity` 插件改由未修改的官方 `agy` CLI（ACP 流式对话、内置零依赖本地 MCP 工具桥、`agy models`、`agy usage --json`、官方续期与 `agy acp --login` 登录，按账号目录隔离 `--gemini_dir`）驱动，清空 `origins` 并移除直连 CloudCode 反代与直连生图/改图，保留存量账号凭据无缝复用（如旧 6-scope 令牌遇到上游强制 `aicode` 权限则返回 `antigravity_scope_relogin` 提示重登）。`pack.json` / `wasm.json` 结构、ABI（`1`）与所有通用能力不变。
- **生效版本**：主程序 `3.6.2-beta.2` 之后的发布版本及基于新版 SDK 构建的 `agent2api-wasm-antigravity`（正式发版时补上确切版本号）。
- **兼容性与迁移**：既有第三方插件与仓库内其他插件 **100% 向后兼容**，无需调整（第三方插件不可声明该专属能力）；升级新版 Antigravity 插件前需先更新主程序，存量 Antigravity 账号无需删除重建。

### 2026-12（3.6.2-beta.2 之后）：社区目录与自定义插件源全面支持三类插件

- **变更内容**：`#agent2api-plugin` 自动收录、社区目录（主清单切换为 `community-plugins.json`，`schemaVersion: 2`）以及自定义插件源清单支持全部三类插件（提供商 `agent`/`web`、定时任务 `scheduled_task`、本机采集 `local_collector`）；旧版客户端使用的 `community-wasm.json`（`schemaVersion: 1`）保留，仅返回提供商插件。
- **生效版本**：主程序 `3.6.2-beta.2` 之后的发布版本及同步更新后的社区巡检服务。
- **兼容性与迁移**：对已有提供商插件与 `schemaVersion: 1` 自定义插件源 **100% 向后兼容**，提供商仓库与构建流程无需任何修改。

### 2026-11：单条消息上限由 16 MiB 提到 128 MiB

**变更内容**

- 主程序 ↔ 插件的单条消息上限（入站请求、插件输出、插件发起的宿主调用、宿主回应）：16 MiB → **128 MiB**。
- `agent2api-wasm-sdk`：自身消息上限提到 128 MiB，自动资源通道的正文上限 64 → 128 MiB，新增 `a2a_message_limit` 导出（由 `sdk::export_provider!` 自动生成），主程序据此决定放行多大的消息。
- 主程序：单次调用资源池 96 → 128 MiB；实例内存上限与入站计算额度改为随入站体积放大（内存封顶 1 GiB、计算额度封顶 64e9），大消息不再因为内存或额度不足而处理到一半失败。
- 本仓库各插件：原先按 16 MiB 写死的传输护栏（Kiro、库库、Accio、千问办公、Qoder、Antigravity、Trae、WorkBuddy）改为引用 `agent2api_wasm_sdk::MAX_MESSAGE`。
- 未调整：`pack.json` / `wasm.json` 格式、ABI（仍为 `1`）、`requires` 能力清单、包体限制、图片生成 / 编辑入口限制、CatPaw 受控轮次协议的内部预算。

**生效版本**：主程序 3.6.1 之后的第一个发布版本，以及本仓库用新版 SDK 重新构建的插件（发版时在此处补上确切版本号）。

**兼容性**

- 旧插件 + 新主程序：行为不变，仍按 16 MiB 运行；超限请求在进入实例前被拦下，返回 413 / `plugin_request_too_large`，并提示更新插件。
- 新插件 + 旧主程序：行为不变；旧主程序忽略新增的导出，仍按它自己的 16 MiB 上限约束。

**第三方插件迁移**

1. 用新版 `agent2api-wasm-sdk` 重新构建即可，无需修改业务代码；不要手写 `a2a_message_limit`。
2. 自有传输护栏请引用 `agent2api_wasm_sdk::MAX_MESSAGE`，不要再写死 14 / 16 MiB。
3. 大正文继续经 `resources.v1` 分片发送（在 `requires` 中声明）；SDK 在正文超过 1 MiB 时自动切换到资源通道。
