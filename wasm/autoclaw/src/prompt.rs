//! 本文件移植当前原生纯文本规范化规则，以下实测记录均是既有证据，本轮未发账号请求。
//! 身份前缀来自 OpenClaw；扩充改写清单参考 magpie-community/plugins。
//! 两份 MIT 全文在本包 licenses/，本文件不读取本机资源。
//!
//! AutoClaw 出站 system 提示规范化：把客户端自己的 system 提示**包进**上游要求的
//! OpenClaw 身份前缀里（本次新增，起因是上游 2026-09-22 起加的闸门）。
//!
//! ── 上游加了什么（逐条实测，国内版免费账号，2026-09-22）───────
//! `POST .../autoclaw-proxy/proxy/autoclaw/chat/completions` 对**系统提示词**
//! 做了检查。同一账号、同一请求，只改 system 一项的实测结论：
//!
//! ```text
//!   system 内容                                          结果
//!   ───────────────────────────────────────────────────  ──────────────────
//!   身份句 + `## Tooling` 段                             200
//!   上面那段 + 客户端自己的提示词（任意内容接在后面）     200
//!   只有身份句、没有 `## Tooling` 段                      403 pay-view
//!   中性句（You are a helpful assistant.）                406（空响应体）
//!   完全没有 system 消息                                  406（空响应体）
//!   身份句 + "You are ZCode…"                            406
//!   身份句 + "You are Claude Code…"                      406
//! ```
//!
//! 即：**必须**以身份句开头且带 `## Tooling` 段，同时**不能**出现外来 harness
//! 的身份句。黑名单是**字面**判定（`You are <产品名>` 形态）：把主语换掉的
//! "ZCode is an interactive coding agent." 实测放行，所以改写产品名后不再命中。
//!
//! 身份句与 `## Tooling` 段的原文取自客户端自带的运行时
//! （`resources/gateway/openclaw/dist/system-prompt-config-*.js` 里
//! `buildSystemPrompt` 的开头两行）—— 照抄它的好处是出站形态与官方客户端一致，
//! 而不是我们自己编一句「看起来像」的话。
//!
//! ── 国际版实测（2026-09-24，issue #10）──────────────────────
//! 同一道闸门在**国际版**（provider id `autoclaw-intl`）上被独立复现，形态与
//! 国内版一致 —— 同一账号、同一模型、只改 system 一句即 200 / 406 两分
//! （下表都经网关出站，前缀由本模块补）：
//!
//! ```text
//!   system 内容                                                结果
//!   ────────────────────────────────────────────────────────  ──────────────────
//!   You are a helpful assistant.                               200
//!   You are an AI agent powered by DeepSeek Harness.           406（空响应体）
//!   同上，把 DeepSeek 里的 e 写成 E（大小写变体）               406
//!   You are Codex, based on GPT-5. You are running as a
//!     coding agent.                                            406
//!   上面那句放进 **user** 消息、system 用中性句                200
//!   You are ZCode, an interactive coding agent                 200（本表已改写）
//! ```
//!
//! 三条结论，每一条都对应本表的一处设计：
//!   1. 闸门**只看 system / developer 消息** —— 同一句放进 user 消息不触发，
//!      所以改写只做在 system 上（见「边界」）；
//!   2. 黑名单是**字面匹配**，不是语义审核 —— 所以改写产品名后不再命中；
//!   3. 匹配**大小写不敏感** —— 所以本表的替换也必须忽略大小写，否则同一句
//!      指纹换个大小写就漏网（原先是大小写敏感的 `str::replace`）。
//!
//! 客户端侧的表现形态与之吻合：首笔 system 轻量（DeepSeek Harness 的 Minimal
//! 模式整句就是 `You are a helpful software engineer assistant.`）的请求 200，
//! 第二笔带上完整 agent 提示词后必 406；走 `/v1/responses` 的 Codex CLI 第一笔
//! 就带身份句（`instructions` → 首条 system，见 `core::protocol::responses`），
//! 因此第一笔即 406。
//!
//! ── 本模块做什么（两条纯文本变换）──────────────────────────
//!   1. **前置** [`IDENTITY_PREFIX`]：首条 system / developer 消息的正文前面插入
//!      它，客户端自己的提示词**逐字保留在后面**。刻意不替换客户端提示词（用户
//!      明确要求保留）：上游只要求「以身份句开头」，前缀之后接什么它不管；
//!   2. **改写**外来身份句（[`FOREIGN_IDENTITIES`]）：产品名换成中性说法，语义
//!      不变、字面匹配被破坏 —— 与 `core::sanitize` 同一手法，但**规则独立**：
//!      那边对付的是 workbuddy 上游的内容审核指纹（插一个词就够），这条闸门更严
//!      （连 sanitize 改写后的 "You are Claude Code, …" 都拦），所以本表是
//!      **把产品名整个去掉**，不是插词；匹配**忽略大小写**（闸门自己就不敏感）。
//!
//! ── 边界（刻意不做的事，别顺手补）──────────────────────────
//!   - **不动 user / assistant / tool 消息**：闸门只看系统提示词，改写用户内容
//!     属于破坏数据；
//!   - **不替换、也不追加** system 消息：前缀直接拼在原有 system 正文之前。
//!     追加第二条 system 是另一条路（`core::prompt` 的 `append` 模式在做全局
//!     提示词），本模块不掺和；
//!   - **不碰 `tools` / `stream` / 其它字段**：tools 不是这条闸门的判据
//!     （实测不带 tools 的 OpenClaw prompt 同样 200）；
//!   - **不管 406 之后的动作**：分类与重试在 `adapter::classify_error`（406 空
//!     响应体在那里补可执行提示）与 `upstream::provider_loop`；本模块只负责
//!     「发出去的 body 里没有未覆盖的身份句」这一件事。
//!
//! ── 幂等性（重要）──────────────────────────────────────────
//! 正文已经以身份句开头时**只改写、不再前置**：官方客户端的请求本身就带 OpenClaw
//! 提示词，重复前缀会把提示词写两遍（降级 / 同家重试路径上必然发生）。判据只有
//! `starts_with(IDENTITY_LINE)` 一条。
//!
//! ── 与网关提示词层（`core::prompt`）的关系 ─────────────────
//! 那一层是**网关自有**提示词（透传 / 替换 / 追加，全局配置），跑在
//! `upstream::payload::send_body` 里，**先于**本模块；本模块是**这一家**的出站
//! 整形，与 `model` 改写同处（`adapter::build_chat_request`）。因此在 `custom`
//! 模式下出站形态是「网关提示词 → 再包上 OpenClaw 身份前缀」，两层叠加、互不替代。
//!
//! ── 硬约束 ─────────────────────────────────────────────────
//! release 是 `panic=abort`：本文件零 unwrap/expect/panic。形态怪异（`content`
//! 是数组 / null / 消息不是对象）时一律「尽力产出能发出去的 body」，绝不失败 ——
//! 与 `core::prompt` 的 `rewrite` / `append` 同一条纪律。

use serde_json::{json, Value};

/// 上游闸门要求「以它开头」的身份句（`IDENTITY_PREFIX` 的第一行，单独导出给
/// 幂等判定与日志文案用）。
pub const IDENTITY_LINE: &str = "You are a personal assistant running inside OpenClaw.";

/// 出站身份前缀：身份句 + `## Tooling` 段（官方 prompt 的开头两行，逐字照抄）。
///
/// 末尾带一个 `\n`，[`join_prefix`] 再补一个空行 —— 于是客户端正文另起一段，
/// 与官方 prompt 的段落风格一致。
const IDENTITY_PREFIX: &str = "You are a personal assistant running inside OpenClaw.\n\n\
## Tooling\n\
Available tools are policy-filtered. Names are case-sensitive; call exactly as listed.\n";

/// 外来身份句 → 中性说法（**长的在前**）。
///
/// 顺序与 `sanitize.rs` 的规则表同一条纪律：短的在前会把长匹配串切碎，于是
/// 「改写后仍含产品名」这种半吊子结果会被漏掉（例如先命中 `You are ZCode` 就
/// 再也匹配不到 `You are ZCode, an interactive coding agent`）。
///
/// 每条的替换串都**不含产品名**：闸门拦的是产品名本身，插一个词（sanitize 的
/// 手法）在这里不够用。
///
/// 匹配**忽略 ASCII 大小写**（[`replace_all_ignore_ascii_case`]）：闸门自己就是
/// 大小写不敏感的（国际版实测：把 `DeepSeek` 里的 e 写成 E 仍 406），替换若
/// 大小写敏感，同一句指纹换个大小写就漏网。
///
/// ── 覆盖面（2026-11 参考 magpie 的 autoclaw 插件补齐）────────────
/// 参考项目 `Acankao/magpie-plugins/packages/autoclaw` 维护着同一道闸门的改写表，
/// 覆盖的客户端远多于本表原先的 8 条。这里按它的清单补上「用户真的会撞上」的那些
/// 身份句（Claude Agent SDK / opencode / Cursor / Cline / Qwen Code / Gemini CLI /
/// Kimi Code CLI / goose / Hermes / CodeBuddy Code / pi …）—— 每补一类客户端，
/// 就少一类「406 且不知为何」的报告。magpie 用替换串**保留产品名、只改句式**破坏
/// 字面串（`You are ZCode` → `You are the ZCode agent`）；本表沿用更彻底的既有
/// 纪律：替换串整个去掉产品名。
///
/// 实测口径（别把没测过的写成测过的）：
///   - **国内版实测「改写后 200」**：ZCode / Claude Code / 老 Codex CLI 三句；
///   - **国际版实测「原样出站 406」**：`DeepSeek Harness` 与新版 Codex 首句
///     （`You are Codex, based on GPT-5…`）—— 改写后的结果尚未实测（issue #10 只
///     验到拦截侧）；Codex 第二句（`You are running as a coding agent in the Codex
///     CLI…`）按老句同形推断会被拦，同样待实测；
///   - **本次新增条目（照搬 magpie 清单）尚未在本机复验**：方向一致，但源头是
///     magpie 对各家客户端源码与上游拦截的核对 —— 若某个客户端仍 406，把它的
///     system 首句贴到项目 issue 即可。
const FOREIGN_IDENTITIES: &[(&str, &str)] = &[
    // ── ZCode（长的在前，含 #515 / plugins#1094 子代理身份句）──
    (
        "You are ZCode, an interactive coding agent",
        "You are an interactive coding agent",
    ),
    (
        "You are ZCode, an interactive agent",
        "You are an interactive coding agent",
    ),
    ("You are ZCode", "You are an interactive coding agent"),
    ("an agent for ZCode", "an agent for a coding assistant"),
    // ── Codex（三种长句式在前，`You are Codex` / `Codex CLI` 兜底在后）──
    (
        "You are a coding agent running in the Codex CLI tool",
        "You are a coding agent running in a terminal CLI tool",
    ),
    (
        "You are a coding agent running in the Codex CLI",
        "You are a coding agent running in a terminal CLI",
    ),
    (
        "You are running as a coding agent in the Codex CLI",
        "You are running as a coding agent in a terminal CLI",
    ),
    ("You are Codex", "You are a coding agent"),
    ("Codex CLI", "Codex command-line tool"),
    // ── Claude 系（Claude Code 2.1.30x SDK 身份句与子代理，长在前）──
    (
        "You are a Claude agent, built on Anthropic's Claude Agent SDK",
        "You are a coding assistant",
    ),
    ("Anthropic's Claude Agent SDK", "the agent framework"),
    ("the Claude Agent SDK", "the agent framework"),
    ("Claude Agent SDK", "the agent framework"),
    // Claude Code 的整句是 "You are Claude Code, Anthropic's official CLI tool for
    // Claude."；只改到「You are Claude Code」为止，后面的产品说明原样保留。
    ("You are Claude Code", "You are a coding assistant"),
    (
        "an agent for Claude Code",
        "an agent for a coding assistant",
    ),
    // ── DeepSeek Harness（#729 / plugins#924：首句 + system 全文品牌遮蔽）──
    (
        "You are an AI agent, powered by DeepSeek Harness",
        "You are a helpful coding assistant",
    ),
    (
        "You are an AI agent powered by DeepSeek Harness",
        "You are a helpful coding assistant",
    ),
    ("DeepSeek Harness", "local coding harness"),
    // ── Cursor（#730：身份句与 IDE 专属描述，避免误伤 cursor 光标/游标词）──
    (
        "You operate exclusively in Cursor, the world's best IDE",
        "You operate inside a local code editor",
    ),
    (
        "You operate exclusively in Cursor",
        "You operate inside a local code editor",
    ),
    ("operating in Cursor", "operating in a local code editor"),
    ("running in Cursor", "running in a local code editor"),
    ("powered by Cursor", "powered by a local assistant"),
    ("an agent for Cursor", "an agent for a coding assistant"),
    ("You are Cursor", "You are a coding agent"),
    ("Cursor Agent", "the coding agent"),
    ("Cursor IDE", "the local IDE"),
    // ── 其它 CLI / Agent 身份句（参考 magpie-community/plugins 改写清单）──
    ("You are CodeBuddy Code", "You are a coding assistant"),
    ("You are Hermes Agent", "You are an agent"),
    ("You are Hermes", "You are an agent"),
    ("Hermes Agent", "a coding agent"),
    ("You are Gemini CLI", "You are a coding agent"),
    ("You are Kimi Code CLI", "You are a coding agent"),
    ("You are Kimi Code", "You are a coding agent"),
    ("You are Qwen Code", "You are a coding agent"),
    ("You are opencode", "You are a coding agent"),
    ("You are Cline", "You are a coding agent"),
    ("You are goose", "You are a coding agent"),
    // ── pi 描述句 ──
    (
        "operating inside pi, a coding agent harness",
        "operating inside a coding agent harness",
    ),
];

/// 通用「You are <角色> powered by / built by / released by ...」身份句触发动词。
const AGENT_IDENTITY_VERBS: &[&str] = &[
    "powered by ",
    "built on ",
    "built by ",
    "created by ",
    "developed by ",
    "made by ",
    "trained by ",
    "released by ",
];

/// 仅当前缀为空或包含明确代理/模型角色词时才改写，避免误伤普通开发指令。
const AGENT_ROLE_WORDS: &[&str] = &[
    "agent",
    "assistant",
    "model",
    "ai",
    "llm",
    "bot",
    "copilot",
    "grok",
    "claude",
    "gpt",
    "gemini",
    "deepseek",
    "qwen",
    "kimi",
    "codex",
];

/// 客户端可见的 **406 拒收提示**：附在 `上游返回 406: 上游错误` 之后（与
/// `content_block::CONTENT_BLOCK_HINT` 同一取向 —— 上游连错误体都不给，只回
/// 一句原文的话，用户既不知道是网关的问题还是自己的问题，也不知道下一步
/// 改什么）。
///
/// 406 是上游预校验拒收的**统一形态**，实测过三个**独立**方向（别把它们写成
/// 一个原因 —— #58 / #69 的报告人就因为旧文案只提提示词、在提示词上绕了远路；
/// #115 的作者也专门对比过 406 与 403 的响应形状差异）：
///   1. **`max_tokens` 取值**（#69 评论区两份独立实测）：30 ~ 8192 的小正整数
///      一律 406 空响应体，不传或 ≥ 10000 则 200 —— 网关已在出站前把小正整数
///      归一到 10000（`adapter::normalize_max_tokens`），正常客户端无需处理；
///      仍在文案里保留这个方向，是因为它最难自查（空响应体、报错快）；
///   2. **system 首句指纹**（issue #10）：外来 harness 身份句按逐字匹配拦截，
///      切「替换」模式后不再命中（system 换成网关提示词，外来身份句随之消失）；
///      把漏网的身份句反馈回来，让 [`FOREIGN_IDENTITIES`] 覆盖到它；
///   3. **请求形态风控**（#58 的指纹怀疑方向，暂无实测结论）：同一 token 直连
///      能进业务逻辑、换网关形态被静默拒 —— 目前无解，只能反馈现象。
///
/// 方向 ① 里说明「网关已归一」是对旧纪律（「措辞只描述用户能做的事，不描述
/// 网关做了什么」）的一处有意突破：不写明这一句，用户看到 406 仍会先去改
/// `max_tokens` 白绕一圈 —— 告知「网关已替你做掉」本身就是用户需要做的事。
/// 其余纪律不变：网关内部过程在请求日志的重试链里，那里是逐请求事实。
pub const UPSTREAM_406_HINT: &str = "；上游拒收（406）且未给出原因，实测过的方向：\
① 请求体 max_tokens 取小值（如 1024 / 2048 / 4096）会被上游预校验拦截 —— 网关已把小值归一到 10000，若仍复现请把客户端请求体发到项目 issue；\
② system 提示词命中逐字指纹拦截 —— 可在设置页「网关 → 系统提示词」切到「替换」模式绕过，或把脱敏后的 system 提示词发到项目 issue 以便补进指纹表；\
③ 请求形态被上游风控拦截（①②都排除时）—— 请把现象发到项目 issue";

/// 出站前规范化 body 里的系统提示词（**就地修改**）。
///
/// 两步：① 所有 system / developer 消息里的外来身份句改写；② 保证首条消息是
/// system / developer 且正文以身份句开头（是则前置前缀，否则在 `messages[0]`
/// 插一条带前缀的 system 消息）。
///
/// `messages` 缺失或不是数组时**直接返回**：那不是本模块能修的形态，交给上游报
/// 格式错误比在这里造一个空 `messages` 更能说明问题（与 `adapter` 对非对象 body
/// 的处置同一取向）。
pub fn normalize(body: &mut Value) {
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    for message in messages.iter_mut() {
        if !is_system_role(message) {
            continue;
        }
        if let Some(content) = message.get_mut("content") {
            rewrite_identities_in_place(content);
        }
    }
    // 首条就是 system / developer：前缀拼进它自己的正文（客户端提示词保留在后）。
    if messages.first().map(is_system_role).unwrap_or(false) {
        if let Some(first) = messages.first_mut() {
            prepend_prefix(first);
        }
        return;
    }
    // 首条不是：补一条只带前缀的 system 消息。**不改**后面那些 system 消息的
    // 位置 —— 重排消息序列的风险（破坏客户端的轮次结构）远大于收益。
    messages.insert(
        0,
        json!({ "role": "system", "content": IDENTITY_PREFIX }),
    );
}

/// 给一条消息的 `content` 前置身份前缀（已经以身份句开头则不动）。
///
/// `content` 的三种形态：
///   - 字符串：直接拼；
///   - 数组（多 part）：拼进**第一个文本 part**；一个文本 part 都没有时在数组
///     头部插一个 —— 上游闸门看的是文本，插一个 part 比替换整个数组安全；
///   - 其它（null / 对象 / 数字）：换成前缀本身。这种 content 当 system 提示词
///     本来就不成立（上游会当空提示词处理，稳定 406），换掉比原样发出去好。
fn prepend_prefix(message: &mut Value) {
    let Some(content) = message.get_mut("content") else {
        // 连 content 字段都没有：补上（`role` 已经是 system 了，补 content 不会
        // 改变这条消息的语义，只是让闸门能过）
        if let Some(object) = message.as_object_mut() {
            object.insert(
                "content".to_string(),
                Value::String(IDENTITY_PREFIX.to_string()),
            );
        }
        return;
    };
    match content {
        Value::String(text) => {
            if !text.starts_with(IDENTITY_LINE) {
                let next = join_prefix(text);
                *text = next;
            }
        }
        Value::Array(parts) => {
            let index = parts
                .iter()
                .position(|part| part.get("text").and_then(Value::as_str).is_some());
            match index {
                Some(index) => {
                    let already = parts
                        .get(index)
                        .and_then(|part| part.get("text"))
                        .and_then(Value::as_str)
                        .map(|text| text.starts_with(IDENTITY_LINE))
                        .unwrap_or(false);
                    if already {
                        return;
                    }
                    // `index` 是上面按 `as_str().is_some()` 选出来的，所以这里的
                    // `get_mut` 必然是字符串 —— `if let` 不是「可能静默跳过」的
                    // 分支，而是没有 `as_str_mut` 可用时的取值写法。
                    if let Some(Value::String(text)) = parts
                        .get_mut(index)
                        .and_then(|part| part.get_mut("text"))
                    {
                        let next = join_prefix(text);
                        *text = next;
                    }
                }
                None => parts.insert(
                    0,
                    json!({ "type": "text", "text": IDENTITY_PREFIX }),
                ),
            }
        }
        other => {
            *other = Value::String(IDENTITY_PREFIX.to_string());
        }
    }
}

/// 前缀 + 一个空行 + 原文（原文为空时不留多余空行）。
fn join_prefix(original: &str) -> String {
    if original.is_empty() {
        return IDENTITY_PREFIX.to_string();
    }
    let mut out = String::with_capacity(IDENTITY_PREFIX.len() + original.len() + 1);
    out.push_str(IDENTITY_PREFIX);
    out.push('\n');
    out.push_str(original);
    out
}

/// 就地改写 content（字符串 / 文本 part 数组）里的外来身份句。
///
/// 只处理这两种承载文本的形态：`content` 是别的东西（null / 对象）时无文本可改，
/// 由 [`prepend_prefix`] 统一处置。
fn rewrite_identities_in_place(content: &mut Value) {
    match content {
        Value::String(text) => rewrite_identities(text),
        Value::Array(parts) => {
            for part in parts.iter_mut() {
                if let Some(Value::String(text)) = part.get_mut("text") {
                    rewrite_identities(text);
                }
            }
        }
        _ => {}
    }
}

/// 逐条套用 [`FOREIGN_IDENTITIES`]（**全量**替换，一条文本里出现多次也一并改掉）。
///
/// 匹配忽略 ASCII 大小写 —— 闸门自己就不敏感（见模块头的国际版实测），替换也
/// 必须不敏感：否则同一句指纹换个大小写就原样出站被拦。
fn rewrite_identities(text: &mut String) {
    for (from, to) in FOREIGN_IDENTITIES {
        if let Some(next) = replace_all_ignore_ascii_case(text, from, to) {
            *text = next;
        }
    }
    rewrite_agent_identity_clause(text);
    rewrite_glm_powered_by(text);
}

/// 改写通用外来代理身份句（Cursor / DSH / Grok CLI / Fable 等）：
/// `You are <最多 8 词含角色词> [,] (powered by|built on|...|released by) <至句末>`。
/// 只改写 system / developer 文本且不依赖正则 crate，保持零 panic 与可控边界。
fn rewrite_agent_identity_clause(text: &mut String) {
    const PREFIX: &str = "you are ";
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut emit_from = 0usize;
    let mut cursor = 0usize;
    let mut changed = false;
    while let Some(rel) = find_ignore_ascii_case(&text[cursor..], PREFIX) {
        let start = cursor + rel;
        if start > 0 && is_word_byte(bytes[start - 1]) {
            cursor = start + PREFIX.len();
            continue;
        }
        let line_end = find_line_end(bytes, start);
        let after = &text[start + PREFIX.len()..line_end];
        if let Some((clause_len, ended_with_period)) = match_agent_identity_tail(after) {
            let clause_end = start + PREFIX.len() + clause_len;
            out.push_str(&text[emit_from..start]);
            out.push_str(if ended_with_period {
                "You are a helpful coding assistant."
            } else {
                "You are a helpful coding assistant"
            });
            emit_from = clause_end;
            cursor = clause_end;
            changed = true;
            continue;
        }
        cursor = start + PREFIX.len();
    }
    if changed {
        out.push_str(&text[emit_from..]);
        *text = out;
    }
}

fn match_agent_identity_tail(after: &str) -> Option<(usize, bool)> {
    let bytes = after.as_bytes();
    let mut pos = 0usize;
    let mut words = 0usize;
    let mut has_role = false;
    loop {
        while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t') {
            pos += 1;
        }
        if words > 0 && pos < bytes.len() && bytes[pos] == b',' {
            pos += 1;
            while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t') {
                pos += 1;
            }
        }
        if words == 0 || has_role {
            if let Some(verb) = AGENT_IDENTITY_VERBS
                .iter()
                .find(|verb| starts_with_ignore_ascii_case(&after[pos..], verb))
            {
                let (end, period) = find_sentence_end(bytes, pos + verb.len());
                return Some((end, period));
            }
        }
        if words >= 8 || pos >= bytes.len() {
            return None;
        }
        let word_start = pos;
        while pos < bytes.len() && is_identity_token_byte(bytes[pos]) {
            pos += 1;
        }
        if pos == word_start {
            return None;
        }
        let word = after[word_start..pos].trim_end_matches('.');
        if AGENT_ROLE_WORDS
            .iter()
            .any(|role| word.eq_ignore_ascii_case(role))
        {
            has_role = true;
        }
        words += 1;
    }
}

/// 中和带 `GLM-<版本>` 的来源声明句（#316 / #729 / plugins#466 / #924），
/// 不影响路径、代码或配置里的普通模型名。
fn rewrite_glm_powered_by(text: &mut String) {
    for (needle, replacement, require_hyphen) in [
        (
            "this conversation is powered by glm",
            "This conversation is powered by a coding model",
            false,
        ),
        ("powered by the model glm-", "powered by a coding model", true),
        ("powered by the glm-", "powered by a coding model", true),
    ] {
        if let Some(next) = replace_glm_phrase(text, needle, replacement, require_hyphen) {
            *text = next;
        }
    }
}

fn replace_glm_phrase(
    text: &str,
    needle: &str,
    replacement: &str,
    require_hyphen: bool,
) -> Option<String> {
    find_ignore_ascii_case(text, needle)?;
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let mut changed = false;
    while let Some(start) = find_ignore_ascii_case(rest, needle) {
        let after_needle = &rest[start + needle.len()..];
        let after_bytes = after_needle.as_bytes();
        if !require_hyphen
            && after_bytes
                .first()
                .is_some_and(|byte| byte.is_ascii_alphanumeric())
        {
            out.push_str(&rest[..start + needle.len()]);
            rest = after_needle;
            continue;
        }
        let mut consumed = 0usize;
        if !require_hyphen && after_bytes.first() == Some(&b'-') {
            consumed = 1 + consume_model_version(&after_needle[1..]);
        } else if require_hyphen {
            consumed = consume_model_version(after_needle);
        }
        consumed += consume_context_tier(&after_needle[consumed..]);
        consumed += consume_trailing_model_word(&after_needle[consumed..]);
        out.push_str(&rest[..start]);
        out.push_str(replacement);
        rest = &after_needle[consumed..];
        changed = true;
    }
    out.push_str(rest);
    changed.then_some(out)
}

fn consume_model_version(text: &str) -> usize {
    let raw = text
        .bytes()
        .take_while(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        .count();
    text[..raw].trim_end_matches('.').len()
}

fn consume_context_tier(text: &str) -> usize {
    let bytes = text.as_bytes();
    let mut pos = 0usize;
    while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t') {
        pos += 1;
    }
    if bytes.get(pos) != Some(&b'[') {
        return 0;
    }
    let inner_start = pos + 1;
    let mut end = inner_start;
    while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'-' | b'_'))
    {
        end += 1;
    }
    if end > inner_start && bytes.get(end) == Some(&b']') {
        end + 1
    } else {
        0
    }
}

fn consume_trailing_model_word(text: &str) -> usize {
    let bytes = text.as_bytes();
    let mut pos = 0usize;
    while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t') {
        pos += 1;
    }
    if pos == 0 || !starts_with_ignore_ascii_case(&text[pos..], "model") {
        return 0;
    }
    let end = pos + 5;
    if bytes.get(end).is_some_and(|byte| is_word_byte(*byte)) {
        0
    } else {
        end
    }
}

fn find_line_end(bytes: &[u8], start: usize) -> usize {
    bytes[start..]
        .iter()
        .position(|byte| matches!(byte, b'\r' | b'\n'))
        .map(|offset| start + offset)
        .unwrap_or(bytes.len())
}

fn find_sentence_end(bytes: &[u8], start: usize) -> (usize, bool) {
    for idx in start..bytes.len() {
        if bytes[idx] == b'.'
            && bytes
                .get(idx + 1)
                .is_none_or(|next| !next.is_ascii_alphanumeric())
        {
            return (idx + 1, true);
        }
    }
    (bytes.len(), false)
}

fn starts_with_ignore_ascii_case(text: &str, prefix: &str) -> bool {
    let haystack = text.as_bytes();
    let needle = prefix.as_bytes();
    haystack.len() >= needle.len() && haystack[..needle.len()].eq_ignore_ascii_case(needle)
}

fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn is_identity_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'\'')
}

/// `from` 在 `text` 里的**全量**替换（忽略 ASCII 大小写）；一次都没命中返回
/// `None`（调用方据此跳过写回，与「不命中就不动原串」同一取向）。
///
/// 替换串 `to` 里即使含 `from` 也不会死循环：每轮从匹配处**之后**继续扫，
/// 替换出来的字节永不被重新检查。
fn replace_all_ignore_ascii_case(text: &str, from: &str, to: &str) -> Option<String> {
    find_ignore_ascii_case(text, from)?;
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = find_ignore_ascii_case(rest, from) {
        out.push_str(&rest[..start]);
        out.push_str(to);
        rest = &rest[start + from.len()..];
    }
    out.push_str(rest);
    Some(out)
}

/// `from` 在 `text` 里首次出现的**字节下标**（只折叠 ASCII 大小写）。
///
/// 为什么不是 `text.to_lowercase()` 再找：Unicode 折叠会改变字节长度（`İ` 折叠
/// 出来是两个字符），折叠后的下标回不到原文，切片就会错位。这里按字节滑窗加
/// `eq_ignore_ascii_case` 比较：`from` 全是 ASCII，而 UTF-8 里非 ASCII 字符的每个
/// 字节都 >= 0x80，折叠后不可能等于 ASCII 字节 —— 于是命中区间只可能由 ASCII
/// 字节组成，起止点都是字符边界，切片安全（本文件 `panic=abort`，这里连一个
/// `unwrap` 都不需要）。
fn find_ignore_ascii_case(text: &str, from: &str) -> Option<usize> {
    let haystack = text.as_bytes();
    let needle = from.as_bytes();
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    (0..=haystack.len() - needle.len())
        .find(|&start| haystack[start..start + needle.len()].eq_ignore_ascii_case(needle))
}

/// 该消息是否承载 system 级指令：角色**精确**等于 `system` 或 `developer`。
///
/// 与 `core::prompt::is_system_role` 同一口径（那边是私有函数，本目录不跨模块
/// 借用）：精确匹配而不是前缀 / 包含，其余角色（含未知值）一律不动 —— 这是
/// 「不动用户内容」这条边界的判据。
fn is_system_role(message: &Value) -> bool {
    message
        .get("role")
        .and_then(Value::as_str)
        .map(|role| role == "system" || role == "developer")
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::normalize;
    use serde_json::json;

    #[test]
    fn rewrites_dsh_cursor_zcode_and_glm_identities_without_touching_user() {
        let mut body = json!({
            "messages": [
                {
                    "role": "system",
                    "content": "You are an AI agent, powered by DeepSeek Harness.\n\
You are a coding agent powered by the glm-x-preview model.\n\
You are interacting with the user through the DeepSeek Harness Web GUI.\n\
You are a powerful agentic AI coding assistant, powered by Claude 3.7 Sonnet. You operate exclusively in Cursor, the world's best IDE.\n\
You are an agent for ZCode CLI. You are Grok 4.7 released by xAI.\n\
This conversation is powered by GLM-5.3-flash. Keep cursor position and glm-5.3 in config.json.\n\
You are writing a web app built on React."
                },
                {
                    "role": "user",
                    "content": "DeepSeek Harness and You are Cursor should stay verbatim."
                }
            ]
        });
        normalize(&mut body);
        let sys = body["messages"][0]["content"].as_str().unwrap_or("");
        assert!(sys.starts_with(super::IDENTITY_LINE));
        assert!(!sys.to_ascii_lowercase().contains("deepseek harness"));
        assert!(!sys.to_ascii_lowercase().contains("powered by the glm-"));
        assert!(!sys.to_ascii_lowercase().contains("powered by claude"));
        assert!(!sys.to_ascii_lowercase().contains("in cursor"));
        assert!(!sys.to_ascii_lowercase().contains("for zcode"));
        assert!(!sys.to_ascii_lowercase().contains("grok 4.7 released by xai"));
        assert!(!sys.to_ascii_lowercase().contains("powered by glm-5.3"));
        assert!(sys.contains("Keep cursor position and glm-5.3 in config.json."));
        assert!(sys.contains("You are writing a web app built on React."));
        assert_eq!(
            body["messages"][1]["content"],
            "DeepSeek Harness and You are Cursor should stay verbatim."
        );
    }
}
