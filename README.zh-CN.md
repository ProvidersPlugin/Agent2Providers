# Agent2Providers

[English](README.md) · **简体中文** · [开发提供商插件](./docs/writing-provider-plugin.md)

> [!NOTE]
> 本仓库已关闭 Issues，所有 Bug 反馈、插件异常与方案讨论请统一前往主程序仓库提交：[aimod-cc/Agent2API Issues](https://github.com/aimod-cc/Agent2API/issues)。欢迎按规范提交 PR，动手前请先阅读 [提 PR 指南](./.agents/skills/pr-guide/SKILL.md)（目标分支选 `main`）。

**提供商增强**是 [Agent2API](https://github.com/aimod-cc/Agent2API) 的官方提供商插件，扩展账号登录与导入、模型调用、
凭证续期、模型目录、余额查询和签到等能力，具体功能以各提供商的支持情况为准。
网关把插件作为独立进程加载，因此某个提供商出故障只会让那个进程挂掉，
不会影响网关其他部分。

本仓库同时承载网关编译时所依赖的两个 crate：`agent2api-provider-protocol`
（线上类型）和 `agent2api-provider-sdk`（`Provider` trait 及其 serve 循环）。
网关通过 tag 引用本仓库。

## 支持的提供商

「提供商增强」插件的支持情况一览。下表描述既有原生适配，不代表 WASM 开发包已全量验收。WASM 按提供商身份独立打包，均为未签名、未验证的开发包；地区和额度池不共用账号访问权限。静态目录、用量和订阅方案信息不等同于在线目录或货币余额。

WASM 的具体状态：原基础批包已补齐 CodeArts 对话、官方登录、托管续期、每日福利与新手礼；CatPaw 工具续接、图片输入与授权本机实时关联；豆包工作对话、异步回答、图片上传和生图、网页登录、本机导入、签到与已完成任务领奖；MonkeyCode 国内及国际两地独立对话任务、客户端工具桥、登录和每日签到。MonkeyCode 任务及本机凭据读取需明确授权。Kiro 托管登录与独立 Cline Free 续期均可使用（Cline Pass 直接使用网关内置 API 模板，不单独拆 WASM 插件）；上述实现未做真实账号验收。

WASM 小浣熊保留普通账号的手动与临期续期，并恢复本机账号的「刷新登录态」入口。Kiro 的 IDE / CLI、AutoClaw 国内及国际版、Cline Free 的本机引用均可在独立授权后续期并安全写回；未授权时仍只读。小浣熊 IAM 凭据不能使用旧刷新接口，仍需重新登录。发送前持久记录一次性刷新材料，保存前核对原值、保存后回读；未知结果不重复消费旧凭据，不以临时内存覆盖代替持久写回。上述链路均已实现，未验收。

WASM 迁移补齐状态：

- Kiro 外部身份凭据保留刷新令牌、客户端编号和官方换证地址时，可通过受控宿主入口续期；普通网络权限不开放任意域名。社交授权续期保留美国与欧洲各自官方来源，AWS 企业认证目录按官方商业区精确清单处理，不把认证目录地区改成订阅业务地区。
- 存量 JSON 字符串凭据由主程序在当前调用中解析，写回仍比较完整原文，不要求删除旧账号后重建；本机续期和果办账号服务器访问也保留同样的原值核对。千问办公两地保留企业、组织与团队字段；企业衍生登录态不能按个人设备链路续期，到期需更新完整企业凭据，不消耗其刷新令牌、不静默降为个人账号；国际兼容性未验收。
- Qoder / 千问办公设备编号和 QuWork 兑换所需的原客户端设备标识，只能经独立授权读取固定文件；不修改设备编号。Qoder 国际签到与活动接通经过校验的官方 UMID 组件，缺授权或组件时明确提示，不绕过官方资格或设备限领。
- 库库文件导入恢复 Cookie SQLite 数据库，仅读取用户选定的数据库；果办账号服务器访问恢复账号代理，并保持固定官方域名与来源校验。
- AutoClaw 国际版恢复官方 Zai 授权分支；插件不能自行读取环境变量。AutoClaw 国内版与国际版签到均已同步接入官方 2.6 连续签到卡片与旧每日任务双链路，提交后回查官方状态并核对积分余额与收入流水，未确认到账不误报成功，手动签到不再被当日缓存拦截；上述链路已实现，未验收。
- WorkBuddy 国内版在唯一对话投递前检查官方入口，连接不可用时选择官方备用域或经校验的地址候选；保持原代理和 TLS 校验，不在对话发送后重复提交。
- 小浣熊直接解析标准流式响应，移除重复的协议转换往返；保留工具、思考、用量、错误识别、真实结束标记与有界流处理。配套宿主按实际输入和新增上游内容分配有硬上限的计算预算，并区分计算、栈、内存和超时原因；链路已实现，未验收。
- 小浣熊从上游模型目录读取逐模型思考能力（`params.raccoon_thinking`），将模型映射或请求中的思考强度统一转换为顶层 `raccoon_thinking_level`（`off` / `level_1`～`level_5`），同时清理会被网关过滤的旧思考字段，并对不可关闭思考的模型将关闭请求安全收敛到 `level_1`；已通过真实账号在 DeepSeek、GLM、Qwen4 及映射绑定场景实测验证。
- 小浣熊每日签到已适配新版 `daily_point_claim` 领取流程（`/api/web/points/v2/daily-claim/prepare` + 经 `verification.claim.v1` 宿主租约拉起交互式阿里云 V2 验证码 + `/api/web/points/v2/daily-claim`），未切换新版的账号仍兼容旧 `setting_info` 与账单核对；无打开面板时返回需人工验证，不阻塞后台定时任务。上述链路已实现，待真实账号验收。
- Antigravity WASM（`wasm/antigravity`）已移除直连 CloudCode 反代（`origins: []`），改由受控宿主能力 `antigravity.acp.v1` 调用未修改的官方 `agy` CLI（带签名与版本校验、按账号独立隔离 `--gemini_dir`、内置零依赖本地 MCP 工具桥承载客户端工具调用，以及 `agy models`、`agy usage --json`、官方续期与 `agy acp --login` 登录）。已移除直连文生图与参考图编辑；既有存量 Antigravity OAuth 账号可无缝投影复用（如老 6-scope 令牌遇到上游强制 `aicode` 权限会返回 `antigravity_scope_relogin` 提示重登一次）。上述链路已实现，待真实账号验收。

以上均为「已实现，未验收」，编译、打包与签名不代表真实账号功能已通过。

| 平台 | LLM 请求 | Token 自动续期 | 模型列表 | 余额查询 | 签到 | 领取类 |
| --- | :--: | :--: | :--: | :--: | :--: | :--: |
| WorkBuddy 国内版 | ✓（对话 / 生图 / 参考图编辑） | ✓ | ✓ | ✓ | ✓ | ✓ |
| WorkBuddy 国际版 | ✓ | ✓ | ✓ | ✓ | ✗ | — |
| 小浣熊 | ✓（对话 / 生图 / 参考图编辑） | ✓（旧凭证；IAM 需重登录） | ✓ | ✓ | 已实现，未验收（新版 `daily-claim` 交互式阿里云 V2 验证码领取，兼容旧账单核对） | ✓（首次登录奖励） |
| CatPaw | ✓ | ✗ | ✓ | ✓ | ✗ | — |
| AutoClaw（国内版 / 国际版） | ✓ | ✓ | ✓ | ✓ | ✓ | 已实现，待实测（登录活跃 / Weekly Perks、客户端与新手任务、兑换码） |
| Qoder | ✓ | ✓ | ✓ | ✓ | ✓ | 已实现，待实测（Sonus 等限时积分福利） |
| 千问办公（国内版 / 国际版） | ✓ | ✓ | ✓ | ✓ | ✗ | — |
| Cline（Free / Pass） | ✓ | ✓ | ✓ | ✓ | — | — |
| Accio（国际版 / 国内版） | ✓ | ✓ | ✓ | ✓ | — | — |
| ZCode（国内版 / 国际版） | ✓ | 已实现，待实测（ZCode 4.0 短期项目访问令牌自动续换；静态 Key / 套餐池 JWT 需重新登录） | ✗ | ✓ | — | ✓ |
| CodeArts | ✓ | ✓ | ✓ | ✓ | 已实现，待实测（WASM 每日福利） | ✓ |
| Trae | ✓ | ✓ | ✓ | ✓ | ✓ | 本插件不提供入口 |
| Loomy（讯飞） | ✓（对话 / 生图 / 参考图编辑） | ✗ | ✓ | ✓ | ✓ | — |
| KukuAI（百度文库） | ✓ | ✗ | ✓ | ✓ | ✓ | — |
| MonkeyCode（长亭科技，国内版 / 国际版） | ✓ | ✗ | ✓ | 已实现，待实测（WASM；国际资金单位待确认） | 已实现，待实测（WASM） | — |
| Command Code | ✓ | ✗ | ✓ | — | — | — |
| Antigravity（Google，Gemini / Claude / GPT-OSS） | 已实现，待实测（WASM 改走官方 `agy` ACP：对话 / 工具 / 思考 / 图片输入；已移除直连生图与改图） | 已实现，待实测（官方 `agy` 续期，无缝复用旧凭据） | 已实现，待实测（`agy models`） | 已实现，待实测（`agy usage --json`：分组与逐模型配额、AI Credits） | — | — |
| OfficeAce（华为云果办 / OfficeClaw） | ✓ | ✓ | ✓ | ✓ | ✓ | 已实现，未验收（新人奖励与每日签到共用结算） |
| OrcaTerm（腾讯云遨驰终端） | 已迁至 [Agent2WebProviders](https://github.com/ProvidersPlugin/Agent2WebProviders)（网页提供商） | — | — | — | — | — |
| ModelScope（魔搭，国内版 / 国际版） | ✓ | ✗ | ✓ | ✓ | ✓ | — |
| AtomCode（AtomGit / GitCode） | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ |
| LobsterAI（网易有道「有道龙虾」） | ✓ | ✓ | ✓ | ✓ | ✓ | — |
| 豆包工作 | 已实现，待实测（对话 / 生图） | ✗ | 已实现，待实测 | 已实现，待实测 | 已实现，待实测 | 已实现，待实测 |
| Kiro | ✓（对话 / 工具 / 思考 / 图片输入） | ✓ | ✓ | ✓ | ✗ | — |
| AStudio（科大讯飞 Astron Studio） | ✓（对话 / 工具 / 思考 / 图片输入） | ✗ | ✓ | ✓ | ✓（每日登录积分） | — |
| QuWork | 已实现，待实测（对话 / 工具 / 思考 / 图片输入） | 已实现，待实测（账号会话） | 已实现，公开目录已核对 | 已实现，待实测 | 已实现，待实测 | 已实现，待实测（每日奖励 / 权益兑换 / 月度赠送查询） |
| 百度搭子 DuMate（仅 WASM） | 已实现，待实测（对话 / 工具 / 图片输入 / 文生图） | 已实现，待实测（短期模型令牌；Cookie 失效需重新登录） | 参考静态清单；在线目录未确认 | 已实现，待实测（积分与到期包） | 已实现，待实测 | 已实现，待实测（每日登录积分，与签到共用记录） |
| 科搭 Codar（仅 WASM） | 受上游客户端限制（仅极简单轮无工具可通过；多轮 / 工具易报 403；生图与图片输入已实现待测） | 已实现，待实测（手工账号；本机关联只读官方凭据） | 已实现，待实测（精选与全量在线目录） | 已实现，待实测（通用 / Agent / 改写点数） | 已实现，待实测（滚动 24 小时） | 已实现，待实测（免费模型活动） |

> 科搭独立开发包位于 `wasm/codar`，参考 [codar2api](https://github.com/AiXiaoc/codar2api) 和 [magpie-plugin-codar](https://github.com/MisonL/magpie-plugin-codar)。微信扫码、手机短信（含绑定手机与新 IP 验证）、访问令牌、单账号 JSON 和经授权的本机关联分别提供入口；人机验证使用主程序的官方 Alicom4 组件。本机关联只读当前官方登录，不保存令牌快照、不写客户端文件。免费模型自动领取任务默认关闭；上游近期加强了对登录凭证的客户端校验，当前仅单轮无工具（且 `max_tokens` 不可过小）的极简请求可通过（面板单轮测试通过不代表多轮与工具可用），多轮历史或携带工具定义通常会返回 `403 client_not_supported`（部分账号亦可能返回 `403 account_restricted`）。本插件遵守上游客户端限制，不伪造官方身份提示词绕过校验，暂不支持真实 Agent 场景。尚未使用真实账号验收。

> 百度搭子独立开发包位于 `wasm/dumate`，参考 [dumate2api](https://github.com/wearetheone777/dumate2api) 的网页凭证与云端协议实现；未加入旧原生聚合包。Cookie / 单账号 JSON 添加前在线核对身份，普通模型和 `qianfan/` 模式共用同一账号与额度；不静默替换未知模型。当前主程序尚无通用百度 Cookie 捕获入口，因此只提供手工导入；签到先查后领，未知结果不重放，不自动抽奖或代做任务。未运行真实账号测试。

自定义提供商仍由网关本体提供，无需安装本插件；支持模型请求与模型列表获取，其他能力取决于你配置的服务。API 添加账号只在 `proxySaved: true` 时跳过第二次代理保存；旧网关走兼容保存并保留核查告警，失败不撤销已添加账号，也不假称代理已保存。

> 注：模型列表标记表示在线拉取或静态目录，以该行及实际实现为准。不能仅凭缺少续期或 usage hook 判定上游不存在接口。Qoder 两个地区均有签到链路，国际版需要本机 UMID 组件；Sonus 等限时积分福利在「签到中心 → 活动福利」单独查询与逐项领取，不计作每日签到（已实现，待实际领取验证）；千问办公两版都**没有**签到接口（也没有个人访问令牌与领取类活动，上游确实没有这三样，不是「还没做」）。
>
> 千问办公的登录方式：**国内版**走官方 OAuth 授权页（授权码 + 本机回调，官方 CLI / IDE 同一条路），登录后账号自动加入；
> **国际版已从列表隐藏**（2026-11-03）：它的对话与余额链路是通的，但登录被上游挡住 —— 上游只接受它自己注册的回调地址，
> 授权码回不到本机，设备码入口也已停用，等于加不进账号。插件代码仍然保留，网关的停用名单（`availability.rs`）移出它即可恢复。
>
> Kiro：浏览器登录支持本机自动回调与远程完整地址回填（需网关与插件同时更新）；Google / GitHub 走 Kiro 门户，AWS Builder ID / IAM Identity Center 可直接授权以减少一次回填。上游没有签到与领取类活动。
> AStudio：模型调用走 OpenAI Responses；余额与每日登录积分需要账号带网页会话。登录支持两种：手机号验证码 / 账号密码登录（在应用内嵌的本机登录页完成，验证码发送与密码登录需过极验滑块；网关与浏览器需同机）、粘贴 modelBearerToken（需另填 token 与 accountId 才有余额与签到）。凭据失效只能重新登录或粘贴，没有续期接口。

> QuWork：本机导入保存只读引用，不改官方客户端文件；远程部署可粘贴登录凭证 JSON。`llmToken` 用于模型调用，`accessToken` 用于账号续期、积分和奖励，两者不能混用。只有模型凭证的账号可对话，但不能查询积分或领取奖励。每日奖励先查后领，结果不明时不重复提交；月度赠送由官方自动发放，这里只查询；权益兑换需用户填写兑换码或订单号并确认，兑换码激活需要原客户端设备标识。基于 QuWork 1.6.0 安装包与官方公开目录实现，尚未使用真实账号验证。

## 构建

```bash
cargo build --release            # 当前平台
node scripts/pack.mjs            # 生成可安装的 zip（会先执行上面的构建）
```

zip 输出到 `dist/agent2api-providers-<version>-<target>.zip`。

要构建到其他目标平台，需自行准备工具链并指定目标：

```bash
cargo build --release --target aarch64-unknown-linux-gnu
node scripts/pack.mjs --skip-build --target aarch64-unknown-linux-gnu
```

该脚本只负责把一个已经构建好的二进制打成 zip，不做交叉编译 —— 那需要
mingw / osxcross / musl 工具链，把它塞进来只会多出一个注定失败的分支。
多平台构建是 CI 矩阵的职责（`.github/workflows/build.yml`，每个平台一个 job）。

## 每个平台都需要自己的包

插件是网关直接启动的原生可执行文件，因此每个操作系统与架构的组合都需要
各自的二进制。`pack.json` 声明了五种：

| 目标三元组 | 覆盖范围 |
|---|---|
| `x86_64-pc-windows-msvc` | Windows 桌面（x64） |
| `x86_64-apple-darwin` | Intel 芯片的 macOS |
| `aarch64-apple-darwin` | Apple Silicon 的 macOS |
| `x86_64-unknown-linux-gnu` | Linux 桌面 amd64、Docker amd64 |
| `aarch64-unknown-linux-gnu` | Docker arm64 |

网关会检查当前平台的入口点是否存在于包中，缺失则拒绝安装。更新检查按资源名
`<id>-<version>-<target>.zip` 精确匹配，所以文件名里的平台段不能省略。

**两个 Linux 包都基于 bookworm 这一代构建。** Docker 运行时镜像是
`debian:bookworm-slim`（glibc 2.36）。在更新的发行版（如 Ubuntu 24.04，
glibc 2.39）上构建出的二进制会要求更新的 glibc，在容器内会以动态链接器报错
的方式失败。CI 在 Ubuntu 22.04 runner（glibc 2.35）上构建两个 Linux 目标，
低于运行时镜像的要求，因此能在其上运行。

## 签名（可选）

```bash
node scripts/sign.mjs keygen                                    # 执行一次
node scripts/sign.mjs sign --zip dist/agent2api-providers-*.zip
```

私钥默认写到 `~/.agent2api/plugin-signing-key.json`（或 `--key` /
`AGENT2API_PLUGIN_KEY` 指定的位置），**绝不**进入仓库。签名是对包内容做
ed25519 签名 —— 包括 id、version、protocol、target、providers、入口点以及
入口二进制的 sha256 —— 而不是对 zip 字节签名。生成密钥后，要把打印出的
公钥放进网关的 `OFFICIAL_PUBKEYS`（`plugin_host/install.rs`）；否则网关
不会信任它，会以签名无效为由拒绝安装。

未签名的包也能正常安装和使用。界面会以琥珀色标注「unsigned」（未签名），
这只表示无法证明来源。

## 验证

```bash
cargo build --release
node scripts/verify.mjs          # 默认使用 target/release 下的二进制
node scripts/verify.mjs --exe path/to/agent2api-providers
```

该脚本扮演网关角色，对插件二进制运行协议：init、请求、流式、背压、取消、
回调以及崩溃恢复。全部 28 项检查必须通过。

CI 的每个平台 job 都会运行它 —— **能编译不等于能运行**。缺失的动态库、
缺失的可执行权限位或错误路径，只有在启动时才会暴露，因此每个平台的二进制
都会先在自己的机器上启动一次，之后才产出包。

## 两个共享 crate

- `agent2api-provider-protocol` —— 线上类型（协议契约）；网关与每个插件都会编译它
- `agent2api-provider-sdk` —— `Provider` trait 与 `serve()` 循环

两者都在本仓库的 `crates/` 下，`crates/providers/Cargo.toml` 通过 workspace
内的相对路径引用它们。协议改动在本地即可生效，无需发布。

网关则以 **tag** 方式引用同一个仓库：

```toml
agent2api-provider-protocol = { git = "https://github.com/ProvidersPlugin/Agent2Providers", tag = "v0.2.1" }
```

因此协议改动只有在打新 tag 并更新网关那行引用之后，才会到达网关。只改本地
副本会让网关继续按旧契约编译；字段不匹配仍可能编译通过，但在运行时失败。

## License

AGPL-3.0
