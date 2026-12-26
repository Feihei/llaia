# LLAIA 开发文档

本文档面向开发者与 Agent，记录 LLAIA 的内部架构、工程约定与技术细节。

## 定位

单用户私人助理，次要承担电脑操作与文件读写任务。不支持多用户体系。

详见 [docs/adr/0001-product-positioning.md](docs/adr/0001-product-positioning.md)。

## 架构

- Rust 编写，轻量、可移植

- 主控 Agent + 多个专用 Agent 协作（**委派模式**）

- 用户只跟主 Agent 接触，特定任务主 Agent 通过 `delegate` 工具委派给后台子 Agent（子 Agent 在独立 workspace 运行，由 `[agent.<alias>]` 配置，受 `denied_tools` / `delegate_timeout` 约束）

- 子 Agent 借主 Agent 的工具集执行，结果回传主 Agent

### Channel 抽象

用户接入通道抽象为 `Channel` trait，CLI、WebUI 与各 IM 平台各自实现：

```rust
#[async_trait]
pub trait Channel: Send + Sync + 'static {
    async fn run(self: Arc<Self>, agent: Arc<Mutex<Agent>>) -> Result<()>;
}
```

- 每个 channel 负责自己的 I/O 循环（读用户输入、写回复）

- 共享同一个 Agent，通过 `Arc<tokio::sync::Mutex<Agent>>` 串行化访问

- `serve_cmd` 根据 config 启用情况 `tokio::spawn` 多个 channel 任务（WebUI + 各 IM 频道）
- **reload loop（2026-09-26）**：`serve_cmd` 主体抽成 `serve_once`，外层循环按 `ServeExit` 决定 Shutdown（Ctrl+C / `/api/shutdown` → 真退出）或 Reload（`/api/restart` → 重读 config.toml 后重跑 serve_once）。进程与终端不退出（PID 不变，观感等同 Ctrl+C 后重新 `llaia serve`），agent 注册表/工具注册（含 image_gen）/MCP registry/频道/cron/web listener 全部随轮重建；进程级单例（tracing subscriber、PID 文件）留在循环外，**日志级别/目录 reload 不跟随**。改坏 config 会在终端报错退出（可见），不会带旧配置假装成功。

- 当前实现：`CliChannel`（终端 REPL）、`WebChannel`（WebUI HTTP/WS，主交互界面）、`QqChannel`、`TelegramChannel`、`DingtalkChannel`、`WechatChannel`（微信 ClawBot）、`FeishuChannel`、`MailChannel`（IMAP/SMTP）

> **实例层（ADR-0032，2026-09-23 实现）**：serve 退化为宿主，**main 也是实例**——`build_agent` 启动时 `registry.instances.register_main()`；任务线 `/session <名>` 切线即 spawn 成实例（`instances.rs::spawn_task_instance`，幂等：fork 原语 + 实例 MEMORY 段 + bound_path 对齐 + 6000 字符回灌）。各 channel 每条消息动态 `registry.instances.attached(<channel>)` 取当前实例的 agent（不再缓存 run() 时的 Arc）；`/session` 家族由 `slash.rs::try_session_command` 在 slash 分发**前**拦截（持当前实例锁时 try_lock 必失败，拦截点必须在锁前）切线 = idle 检查 + 换绑 + 旧实例 dormantize。**busy 三态判定** `InstanceHandle::busy_reason()`：agent 锁被持 → 跑回合中；gate 有 question → 等回答；有 approval → 等审批。实例 MEMORY 写路由与 home 只读守卫经 `ApprovalContext` 携带 `instance_memory_path` / `forbidden_home` 在 runner 拦截（`ToolRegistry` 被 fork 共享，不能按工具构造区分实例）；fork 改持独立 `ApprovalGate`（否则 main 的 pending 污染实例 idle 判定）。WebUI 是唯一并行入口，见下节。

> **微信登录二维码上 WebUI（2026-09-11）**：`serve_cmd` 先建 `Arc<RwLock<WechatLoginView>>` 共享槽，同时注入 `WechatChannel`（唯一写入方：登录循环写 waiting/qr/confirmed/error 四态 + 二维码 data URL，裸 base64 归一化、直链透传）与 `WebChannel`（同 `cron_scheduler` 槽位模式）。端点 `GET /api/channels/wechat/login` 只读转发，Config 页微信卡片 2.5s 轮询渲染二维码与状态。`restart_required` 是端点派生态（config 已 enabled 但 `view.started=false`——channel 不热启动是既有性质），前端引导用户重启。日志打印 + `wechat_qr.png` 落盘兜底原样保留；`ensure_login` / `present_qrcode` 提为 pub 供集成测试驱动。

详见 [docs/adr/0009-qq-channel.md](docs/adr/0009-qq-channel.md)。

> **微信按需登录（2026-11-03）**：登录流程改为需求驱动——serve 启动后无 token 时频道在 `idle` 态挂起（`login_demand: Arc<Notify>` 共享槽），`GET /api/channels/wechat/login` 轮询命中 idle/error 即反向触发一次需求（卡片可见 = 登录意图），channel 醒来跑一轮登录（申请二维码 → 长轮询到终态）；`ensure_login` 收窄为单轮返回 `Result<bool>`，run 循环内一个会话最多 3 张码（expired/denied/网络错误均计入），用尽回 idle 等下次需求——旧逻辑 serve 起来就不停刷码 + 落盘 PNG，没人登录时纯浪费。web 侧接线：AppState/WebChannel 新增 `wechat_login_demand` 槽（与 wechat_login 同款模式），前端卡片新增 idle 提示模板。

详见 [docs/adr/0002-agent-architecture.md](docs/adr/0002-agent-architecture.md)。

## 持久化

三份核心 Markdown 文件 + sqlite 会话记录，**均位于** **`<config_dir>/workspace/`（agent 家目录，固定）**：

| 对象          | 形态        | 用途                       |
| ----------- | --------- | ------------------------ |
| SOUL.md     | 单文件       | Agent 人格设定               |
| USER.md     | 单文件       | 用户画像、身份绑定清单、偏好           |
| MEMORY.md   | 单文件，分条目   | 长期事实记忆                   |
| reminder.md | 单文件（自动生成） | Tail Reminder 抗漂移要点（勿手改） |
| instances/  | 目录（任务实例） | `<实例名>/MEMORY.md` 实例私有记忆（ADR-0032 T5，runner 按 `instance_memory_path` 路由写入） |
| sessions.db | sqlite    | 会话历史（source of truth）    |
| uploads/    | 目录        | 媒体/附件落盘                  |

MEMORY.md 超限时先备份再由 LLM 去重压缩。上下文压缩时旧消息从内存移除但 sqlite 留底。

> **系统提示词 MEMORY 上限（ADR-0025）**：`build_single_agent` 把 MEMORY.md **全量**塞进 `system_prompt_base`，但在拼装前经 `src/memory/trim.rs::trim_memory_to_budget` 按 `[agent.<alias>].memory_token_budget`（默认 4000，chars/4 启发式）裁剪——超限时最旧溢出段交给 `compact_provider` 摘要、无则硬截断保留近期；SOUL/USER **永留全量、不计入预算**。裁剪结果由 `init_system_meta` 缓存，全频道共享且 skill 热重载稳定。主动持久化压缩用斜杠命令 `/memory-compact`（写前备份到 `workspace/backups/`）。

> **First-run Bootstrap（`src/agent/bootstrap.rs`）**：`init` 落盘的 SOUL/USER 是占位符模板，全新 agent 既不知道用户是谁、也没有任何提示让它去问——画像文件因此永远空白。对策：回合起点（与 reminder 共用**同一次**读盘）判定两份文件是否"仍未填写"（`memory::is_unfilled`：内容为空或 `trim()` 后等于模板常量，纯字符串比较、不需要哈希），成立则注入一条 `[bootstrap]` 指令（`Context.bootstrap`，排在 reminder 之后成为最后一条消息），让 agent 先办用户交代的事、把 ≤5 个问题附在回复末尾，答案到手后用 `file_edit` 写回相对路径 SOUL.md / USER.md。要点：**零新状态、自我终止**——写盘即指纹改变、提示消失，不需要配置项/斜杠命令/"已引导过"标志位，用户拒答时按指令写一行说明同样彻底消解；**不进 system 前缀**（`system_prompt_base` 由 `init_system_meta` 缓存、逐轮字节一致是 KV 缓存前提）；**仅注册在主 agent**（子 agent 的 USER.md 由主 agent 复制，不该脱离主会话问用户）。写盘通路无需扩作用域：启动时 `workspace_root == workspace`（家目录），仅用户先 `/move` 才越界，且 `/move` 不持久化、重启自愈（指令里给出 `/move home` 降级指引）。详见 [docs/plans/2026-09-04-first-run-bootstrap.md](docs/plans/2026-09-04-first-run-bootstrap.md)。

> **Tail Reminder 自动生成（P6，`src/agent/reminder.rs`）**：长会话风格漂移的根因是 LLM 自我模仿 + 中段注意力稀释（SOUL/USER 结构上每轮完整重发，并未丢失）。对策：回合起点对 SOUL+USER 求 md5，与 `workspace/reminder.md` 记录的 hash 失配（或缺失）时**后台隔离 turn** 让 LLM 提炼 ≤120 token 的行为指令清单（走 compact\_provider 回退主模型），写盘后下一轮作为请求尾部消息注入（`Context.reminder`，排在状态栏/todo/env/task 之后、bootstrap 指令之前）。门禁：旧条件是"任一文件非空"，而模板文本永远非空会让全新 agent 第一回合白烧一个隔离 turn——现改为两份画像**都**仍是模板/空时不生成（`bootstrap::should_generate_reminder`）。MEMORY/skills 不参与 hash（避免 memory\_write 频繁重生成）；生成失败静默降级；文件头注释声明勿手改。

> **两个** **`workspace`** **的区别**：agent 家目录（SOUL/USER/MEMORY/sessions.db 所在，**固定不变**，位于 `config_dir/workspace/`）与文件/终端工具的实时作用域 `workspace_root`（可被 `/move` 切换）。`migrate.rs` 在 v0.2 后将旧版散落在 `~/.llaia/` 根的文件自动迁入 `workspace/`（写 `.migrated_v0.2` 标记，幂等）。

详见 [docs/adr/0003-persistence-model.md](docs/adr/0003-persistence-model.md)。

## 会话模型

- 同一用户同一会话，跨频道接续

- **主线恒为一条**（`/new` 已移除，2026-09-11 定案）：「换一页」= `/archive [days]`（默认 30 天，把旧消息搬进归档桶，与 WebUI Archive older 同通路；桶标题动态更新为桶内最新消息日期）+ `/clear`（清内存上下文并连带清当前会话 todo）配对，两者职责正交不绑定；上下文超阈值（默认 70%，可配）时自动压缩

- 压缩策略：关键消息保留（SOUL/USER 永留、首条用户消息留、工具调用结果可丢），其余旧消息 LLM 摘要替换

- **会话线（ADR-0031，2026-09-07 修订）**：通用线（`sessions.kind='main'`）之外可显式开任务线（`kind='task'`，`bound_path`= 该线**当前**所在目录，last-writer 纯元数据，由 /move 维护）——`/session <名>` 进出（旧名 `/task` `/tasks` 保留为前转发别名）、`/sessions` 列表、`/session close` 归档（`state='archived'` 不可续写）；切线时回灌目标线 sqlite 尾部（6000 字符预算，只取 user/assistant 正文），线名/目录/作用域失配经 Runtime Context（`Context.task_state`）注入。**WebUI 左侧栏（2026-09-23 起为实例 rail，取代旧 LINES 切线栏）**：chat 左侧 `INSTANCES` 栏由 `GET /api/instances` 驱动（活跃实例 + dormant 任务线合成，busy 用 try_lock 不挂），点击 `switchInstance` 切面板——多实例并行 turn（每连接 per-instance turns 表），事件经 `WebEvent::Instance` 封装分桶（main 不封装向后兼容）；dormant 线点击发 `open` 帧按需 spawn（首次 chat 帧也隐式 spawn，幂等）；`POST /api/session-lines/switch` 端点保留但前端不再使用。**web 的 `/session` 文本命令被拦截为 Side 提示**（切线入口 = 面板切换，CLI/IM 频道 `/session` 完整保留）。**重启双自愈**：`latest_session()` 仅回 kind='main'（任务线不进隐式续接，续做走显式 /session）、cwd 回家目录；`/move` 在线上自动改写 bound_path（notice 回显 was），两者对应关系靠统一的 `[scope]` 状态行 + 软提示，不强制；`fork_for_isolated`（cron）的 workspace_root pin 家目录不随主线漂移。

> **上下文窗口解析与反应式收缩**：压缩阈值依赖的窗口按「显式配置 `context_size` → provider 探测（llama.cpp `/props`、Ollama `/api/show`，取 min）→ 回退构建期基线」懒解析并缓存（`context_size_now`，`reload_provider` 时失效）。回退基线是**乐观默认 128000**（`DEFAULT_CONTEXT_SIZE`，对齐 goose）而非旧的 8192——猜小会让压缩阈值长期为真、每迭代摘要绞碎上下文；猜错由 **反应式收缩**兜底：回合内 provider 报上下文溢出（`is_context_overflow_error` 分类多措辞）→ 缓存窗口减半（下限 2048、每回合至多 2 次）→ 立即复查压缩 → 重试本迭代，收缩结果驻留供后续回合学习。降级态可见性：启动 warn（未配置即报）、`context_size_now` 兜底 warn、`llaia doctor` 三态检查（configured/detect/兜底 warn）。

详见 [docs/adr/0004-session-and-context.md](docs/adr/0004-session-and-context.md) 与 [docs/adr/0031-task-session-model.md](docs/adr/0031-task-session-model.md)。

## Provider 与工具调用

> **模型目录（P8，2026-09-25 定案）**：`[provider]` 收窄为**统一连接注册表**（端点 + 凭据），模型独立成顶层 **`[model.<id>]`** 目录（serde rename 单数 `model`，Rust 字段 `Config.models`）。provider 分两族（`type` 即判别器，无 kind 字段）：**llm family**（`openai_compatible` / `anthropic` / `gemini`，可承载 model 条目、可 probe）与 **service family**（统一 `type = "search"`，`platform` 字段选具体平台 tavily/baidu/brave/tinyfish——各家 wire 协议不同、端点编译期固定（base_url 不消费），旧写法 `type = "tavily"` 等在 load 期归一化，纯凭据搜索服务，无 model、不进 probe 列表）。`ModelEntry` 字段：`provider`（引用）、`model`（服务端模型名）、`kind`（chat 缺省 / tts / image / embedding，决定 wire API 归属）、`enabled`（可发现性）、`context_size` / `max_tokens` / `native_tool_calling` / `thinking` / `size`（image 专属）/ `capabilities`（v1 仅 `multimodal`，预留扩展数组）。引用一律**一元 model id**：`[agent.<alias>].model` / `fallback` / `[tools.search].provider` / `[tools.tts].model` / `[tools.image_gen].model` / `[tools.web_fetch].extract_provider`；两段式 `provider_id.model_alias` 退役，`provider_from_ref` → `model_from_ref`（`src/provider/mod.rs`）。**加载期自动迁移（2026-09-25 补，推翻"一步到位无兼容层"的原决策）**：实际落地时发现 deny_unknown_fields 报错对存量配置过于粗暴（agent 引用、fallback 全要手工改），故在 `Config::load` 反序列化**前**加了 `migrate_legacy_config`（`src/config.rs`）：对 raw TOML 原地改写，把 v0.5 旧结构转成目录形态——① `[provider.<pid>.<alias>]` model 子表（含嵌套 thinking）→ `[model."<pid>.<alias>"]`，**model id 刻意沿用两段式**，agent `model`/`fallback`/`compact_model`/`vision_model` 旧引用零改动继续解析；② `[tools.tavily|baidu|brave]` → 同名 service family provider（`[tools.search].provider` 旧值是类型名、恰好等于新建 id，直通）；③ `[tools.tts]`/`[tools.image_gen]` 内联 base_url/api_key/model → provider + kind 条目 + 引用改写（image_gen 的 legacy base_url 若含 `/images/generations` 尾巴会剥掉，防拼接双写）；④ `web_fetch.use_tavily_extract` → `extract_provider`。迁移只改内存态（磁盘文件不动，避免序列化毁注释/格式），每次启动幂等重复执行；id 冲突时显式 `[model]` 条目优先、legacy 子表丢弃。校验（`Config::load`）：model 引用的 provider 必须存在且非 service；anthropic/gemini 仅挂 chat 条目；image 条目才该有 `size`；显式未知 type 报错（缺省仍回退 openai_compatible）。`deny_unknown_fields` 保留，拦的是迁移后仍存在的真 unknown 键。详见 [docs/plans/2026-09-25-model-catalog.md](docs/plans/2026-09-25-model-catalog.md)。WebUI：Config 侧栏新增 **Models 选项卡**（卡片网格 + provider/kind/multimodal 过滤条 + 添加流 = 选 provider → probe → 必选 kind），provider 卡瘦身（service family 只渲染 api\_key），agent/tools 的模型选择全部改目录下拉；批量添加已删。CLI：`/models`（目录列表主名）+ `/providers`（连接注册表分族列出），`/provider` 留别名转发。**模型名展示统一 `id @provider`（2026-11-15）**：目录允许不同 provider 挂同名 `model`（`openai/gpt-4o` vs `openrouter/openai/gpt-4o`），裸 id 无法区分来源——`/models` 行紧凑成 `序号. id @provider`（服务端 model 名与 id 不同才补 `(model)`，kind 不打印因列表只收 chat），当前项 `*` 按条目 **id** 判定（`Agent::active_model_ref`，`/provider --temp` 也记录；`reload_provider` 清空回落到 `[agent.<alias>].model`）——按 `Provider::label()`（= model 名）比对会让同名两条同时点亮；WebUI agent/tts/image 模型下拉与 fallback tag 同款标签（`modelLabel`），悬停 `modelFullLabel` 给 `provider · model`；添加模型撞 id 时建议 `<provider>-<model>` 形式（`suggestModelId`，非标识符字符压成 `-`）。详见 [docs/plans/2026-09-25-model-catalog.md](docs/plans/2026-09-25-model-catalog.md)。

- Provider 类型（按 `[provider.<id>].type` 区分）：

  - llm family：`openai_compatible`（默认，未写 `type` 也走这个；覆盖 Ollama、Llama.cpp、LMStudio 等 OpenAI 兼容端点）、`anthropic`（Anthropic Messages API，需 `max_tokens`）、`gemini`（Google Gemini API，需 `max_tokens`）

  - service family：统一 `type = "search"` + `platform`（tavily/baidu/brave/tinyfish，搜索凭据，由 `[tools.search].provider` 与 `[tools.web_fetch].extract_provider` 引用）。**搜索与抽取是正交能力**：`EXTRACT_PLATFORMS`（`src/config.rs`）只含 tavily（`/extract`）与 tinyfish（Fetch API），brave/baidu 仅搜索；引用不支持的平台在注册期 warn 并退化本地解析，不阻断启动。tinyfish 一份 key 同时覆盖两通路（Search 12000 次/天 + Fetch 1000 URL/天免费额度）

  - **显式未知 `type` 启动即报错**（P8：静默回退会让打错的 service type 变成 LLM provider）；未写 `type` 回退 `openai_compatible`

  - 支持 **fallback 备用模型链**：`[agent.<alias>].fallback` 列出备用 model id，主模型请求失败时按序降级

- 工具调用协议：**原生优先 + 标签降级**

  - `native_tool_calling = true` → OpenAI function calling

  - `native_tool_calling = false` → system prompt 注入 `<tool_call>...</tool_call>` 协议

  - 两条通路都由流式状态机 `tool_call/stream_parser.rs` 解析（唯一生产解析点；同一套规则的正则版 `tag_parser.rs` 因零生产调用点已删除）。除标签外还接受 **markdown 围栏**形式的调用：专用语言名（```` ```tool_call ```` / ```` ```invoke ```` 等，宽松判定）与**通用**语言名 ```` ```json ````（严格判定，须同时带 `name` 与 `arguments`，否则按展示给用户的数据处理）。代价：通用围栏要缓冲到闭栏才输出，这类 JSON 块不再逐字流式。

- 流式输出：chat 主路径已流式——回合循环消费 `provider.chat_stream`（SSE，走 Generation Guard 的 `consume_stream_guarded` 框架）；非流式 `chat()` 只剩 **sidecar 单发调用**（压缩摘要 / reminder 提炼 / vision 图片描述 / `/btw` 侧问 / 记忆压缩，均不带工具）。

### Provider Compat 层（ADR-0026）

OpenAI 兼容端点各家实现参差，`OpenAiCompatibleProvider` 通过 `Compat` 结构体做响应归一化，抹平以下差异：

| 字段                              | 含义                                                                    | 默认（bare）    |
| ------------------------------- | --------------------------------------------------------------------- | ----------- |
| `supports_developer_role`       | 是否支持 `developer` role（Ollama/Llama.cpp 等不支持，自动并入 system）              | `false`     |
| `reasoning_to_content`          | 把 `reasoning_content` / `thinking` 折回 `content`                       | `false`     |
| `max_tokens_field`              | 发送上限字段名：`none` / `max_tokens` / `max_completion_tokens`               | `none`（不发送） |
| `streaming_usage`               | 流式带 `stream_options.include_usage` 并解析末帧 `usage`                      | `false`     |
| `infer_finish_reason`           | 无 `finish_reason` 但含 tool\_calls 时推断为 `tool_calls`                    | `false`     |
| `requires_assistant_after_tool` | tool 消息后补空 assistant 占位（Ollama 某些版本要求）                                | `false`     |
| `disable_thinking_template`     | 请求显式 `disable_thinking` 时注入 `chat_template_kwargs` 关闭推理模型深度思考         | `true`      |
| `native_tool_calling`           | 原生 tool calling 探测默认：`ModelConfig.native_tool_calling=None(自动)` 时跟随该值 | `true`      |

**自动探测**：`Compat::detect(base_url)` 按 host 子串匹配，命中即套用预设——

- `ollama`（含 `11434` / `ollama`）→ 开启除 `supports_developer_role` 外的全部归一化

- `llamacpp`（含 `llama` / `8080` / `completion`）→ 同上但 `requires_assistant_after_tool=false`

- 其余（含 LMStudio `1234`）→ 保持 bare，不改动原行为

**手动覆盖**：在 `config.toml` 的 `[provider.<id>]` 下加 `[provider.<id>.compat]` 子表，任一字段均可单独覆盖探测结果：

```toml
[provider.ollama_local]
type = "openai_compatible"
base_url = "http://localhost:11434/v1"   # 自动探测命中 ollama 预设

[model.qwen14b]
provider = "ollama_local"
model = "qwen3:14b"
native_tool_calling = true

[provider.ollama_local.compat]
reasoning_to_content = true
max_tokens_field = "max_completion_tokens"   # 该模型用 max_completion_tokens
requires_assistant_after_tool = false          # 覆盖预设里的 true
```

`[model.<id>].max_tokens`（usize，可选）会随着 `max_tokens_field` 选定的字段名发送上限。`ChatResponse` 现额外返回 `usage: Option<Usage>` 与 `finish_reason: Option<String>`，便于上层做 token 统计与结束判定。

详见 [docs/adr/0026-provider-compat.md](docs/adr/0026-provider-compat.md) 与规划 [docs/plans/2026-08-14-provider-compat.md](docs/plans/2026-08-14-provider-compat.md)。

> **模型级 `enabled`（可发现性开关，2026-09-09；P8 起挂在 `[model.<id>].enabled`）**：用于"把模型参数记在目录里但暂不想被选中"。四条不可破坏的性质：**(1) 只管可发现性**——`flatten_model_refs`（`/models` 列表与 `<序号>` 索引基准）与前端 `modelRefs()`（agent model / fallback 下拉）过滤 disabled，但 **`model_from_ref` 绝不拦**：硬拦会让"关掉当前 `agent.model` 指向的模型"变成下次启动即失败、且 WebUI 保存连改回来都走不通（下拉靠既有的 `xxx (current)` 兜底）。**(2) `skip_serializing_if` 方向不能反**——必须 true 时省略（只写显式 `= false`）；写成 false 时省略会配合 models 子树的 replace 合并（缺失即删）让 disabled 状态保存时静默蒸发。**(3) 间接引用收敛**在 `Config::reconcile_disabled_models`：fallback 剔除、`compact_model`/`vision_model` warn + 置 None（回退主模型，**只改内存态**、盘上引用保留以便重新启用后自动恢复），由 `Config::load` 与 `put_config` 各调一次（后者不走 load，少调就要重启才生效）。**(4) 前端须归一化**——`skip_serializing_if` 对 `serde_json` 同样生效，GET /api/config 省略该键，装载时 `enabled ??= true` 否则 checkbox 把启用态显示成未勾选；另开关必须用 checkbox（`x-model` 产出真 boolean），用 `<select>` 会得到字符串 `"true"` 使 serde bool 解析失败、整个 PUT 返 400。UI 采 astrbot 式：卡片常驻 + 灰化 + 开关，不从网格抹掉。详见 [docs/plans/2026-09-09-model-enabled-toggle.md](docs/plans/2026-09-09-model-enabled-toggle.md)。

> **思考能力模型（P0/P1/P2，2026-09-10；P8 起挂在 `[model.<id>.thinking]`）**：`ThinkingConfig`（`default` 档位、`level_wire`/`off_wire` 方言、`preserve` 回传，全部缺省 = unknown/关）承载 `/reasoning` 的能力面。核心裁决（全部来自五家端点 wire 实测，见 plan）：**方言挂在部署粒度而非模型名**——拒绝按名字 substring 猜，`resolve_thinking()`（provider 层唯一收口）把意图 × 声明映射成出站参数；**能力门禁前置于注入**，`none` 落在不支持关的端点上拒收报错而非静默降级；**`ChatRequest.thinking: Option<ThinkingIntent>`**（None = 不发任何思考参数，与旧 `disable_thinking` 时代 auto 同字节）；**生效态走尾部注入**（`Context.reasoning_state`，不进 system 前缀）；**guard 重试按 `off_wire` 分流**（unknown/unsupported 不再假装关思考，改 `[guard]` 提示 + 收紧思考帽）；`finish_reason=length` + 空内容是**输出预算问题不是退化**（不重试不计熔断）。P0 留存：`StreamEvent::ReasoningDelta` → `ChatMessage.reasoning_content` → sqlite `reasoning_content` 列 + WebUI 思考折叠块，逐字、出站零变化。P2 回传：`preserve=true` 时 assistant 历史的思考逐字随请求发回，默认关、缺就缺；`reasoning_to_content` 折回通路与独立字段二选一不双份（`--reasoning-format: deepseek-legacy` 证明共存可能，但框架侧仍二选一）。WebUI Config 模型行有 thinking 折叠面板（值必须来自实测）。详见 [docs/plans/2026-09-10-thinking-capability-model.md](docs/plans/2026-09-10-thinking-capability-model.md)。

详见 [docs/adr/0005-provider-and-tool-calling.md](docs/adr/0005-provider-and-tool-calling.md)。

## 工具集

| 工具                                       | 模块                                        | 用途                                                                                                                                                |
| ---------------------------------------- | ----------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------- |
| `file_read` / `file_write` / `file_edit` | `tools/file`                              | 文件读写、精确修改                                                                                                                                         |
| `file_list`                              | `tools/file`                              | 只读列目录（可选 `*`/`?` 通配符 pattern 递归搜索；范围同 file\_read，含 skills 目录放行；requires\_confirm=false 免审批，替代 terminal ls/find） |
| `terminal`                               | `tools/terminal`                          | 终端命令（含 ls/grep 等，不单列），受 `tools.terminal` 命令策略约束                                                                                                   |
| `web_fetch`                              | `tools/web`                               | 获取网页                                                                                                                                              |
| `search`                                 | `tools/search`                            | 联网搜索（统一 `search` 工具，按 `[tools.search].provider` 引用 service family provider（P8 注册表），按其 `platform` 分派 tavily/baidu/brave/tinyfish adapter；SearchProvider + Extractor 双 trait（后者服务 `web_fetch.extract_provider`，实现 = tavily/tinyfish），ADR-0023） |
| `todo`                                   | `tools/todo`                              | 规划后执行：每会话一份待办清单（`add`/`list`/`update`/`done`），自动注入 Runtime Context（ADR-0024）                                                                      |
| `ask_user`                               | `tools/ask_user`                          | 执行中主动向用户抛问题并**阻塞等待**回答再继续；交互频道走软暂停+续跑，非交互频道按最合理假设继续（ADR-0022）                                                                                     |
| `memory_write`                           | `tools/memory`                            | 写 MEMORY.md                                                                                                                                       |
| `skill_create` / `skill_edit`            | `tools/skill_create` / `tools/skill_edit` | agent 自管 skill（ADR-0027）：建 `<name>/SKILL.md` / 改已存在 SKILL.md（`content` 整篇覆盖、`old_string`+`new_string` 唯一命中替换、`append` 追加正文，三模式互斥；仅注册在 main agent） |
| `delegate`                               | `tools/delegate`                          | 后台委派子 Agent 执行长任务（脱离主回合，结果回传）                                                                                                                     |
| `cron`                                   | `tools/cron`                              | 注册/执行定时任务（Agent 模式 / Step 模式）                                                                                                                     |
| `mcp`                                    | `tools/mcp`                               | 接入外部 MCP server 暴露的工具                                                                                                                             |
| `send_media`                             | `tools/send_media`                        | 向频道回传图片/文件等媒体（作用域 = workspace\_root ∪ 受信目录，跟随 `/move`；家目录恒可发送，同 `file_read` extra\_readable 语义）                                                   |
| `tts`                                    | `tools/tts`                               | 文本合成语音（`[tools.tts].model` 引用 kind=tts 目录条目，端点/key/模型名均来自条目的 provider，OpenAI 兼容 `/audio/speech`，产物落 workspace/tts/，发送走 `send_file`）                                                       |
| `image_gen` / `image_edit`               | `tools/image_gen`                         | 图片生成/编辑（`[tools.image_gen].model` 引用 kind=image 目录条目（含默认 `size`），OpenAI 兼容 `/images/generations` + `/images/edits`，后端任意：sd-server/agnes/OpenAI；产物落 workspace/images/，发送走 `send_image`；编辑输入路径作用域同 send\_image） |

> **环境探测（P5 E1，非工具）**：`src/envprobe.rs` 启动时对 main agent 探测一次本机工具链（shell/python/node/npm/rustc/cargo/go/git/docker，2s/命令 timeout），以 Runtime Context 尾部注入（与 todo 同区，KV 缓存友好）；`/env` 命令手动刷新；WebUI 聊天页 ENV 只读面板（`GET /api/env` 缓存 / `POST /api/env/refresh` 重探）。

> **WebUI Doctor（P6）**：`commands::doctor_checks`（结构化版 CLI doctor，`GET /api/doctor`，WebUI Config 页 Doctor section 分色展示）分两层——**文件层** `template_file_checks`（config.toml / cron.toml / mcp.toml / `.env` 的存在性与可解析性、`.env` Unix 权限位）与**运行层**（provider 连通性，openai\_compatible 才探 `/models`，5s 超时；主模型链、context\_size 探测、sessions.db、cron/mcp 解析、skills 计数、T2 提权自检（`security.privilege`，`src/privilege.rs` 零依赖探测，elevated → warn，2026-10-08 P9 Phase 3）。**doctor 是纯只读诊断，修复动作一律归** **`llaia init`**（曾议合并为 `doctor --fix` / `--init`，因检查面多数不可自动修、WebUI 复用要求只读而否决），闭环靠 detail 给可执行指引：缺模板 → `llaia init`（或等 serve/chat 自动补齐）、坏配置 → 备份后 `llaia init --force`。容错由 `load_config_for_doctor` 保证：**config.toml 解析失败作为一条 error 检查项报出并跳过依赖有效配置的探测，命令绝不 Err 退出**（否则最需要诊断的时刻恰好哑火）。CLI `doctor_cmd` 与 WebUI 共用上述检查，`/models` 同样带 5s 超时。

> **uploads 手动清理（H5，2026-10-08）**：入站附件（QQ `channels/qq.rs`、mail `channels/mail.rs`、`/upload` 产物）落 `<workspace>/uploads/`，此前只增不减。定案（2026-09-07 grill）：**零自动回收**——消息历史引用这些路径，自动删/挪必断链，todos 的按会话 uuid GC（附件名 `<msg_id>_<filename>` 无 uuid）与 tmp 的 mtime 清理都不可照搬。落地为 WebUI 手动清理：`GET /api/uploads`（文件清单 + 容量 + mtime 排序）+ `DELETE /api/uploads/{name}`（逐个删除，`upload_name_or_err` 校验纯文件名防穿越），Config 页 Uploads section 列表展示。保留全量是特性不是欠账：删错由人审兜底，非 agent 通路（web 管理端点不暴露给 agent 工具集）。

> **工具结果防护（超大返回 / base64 图片）**：`execute_tool_calls` 返回的文本结果 push 进 history 前在 `src/agent/mod.rs` 做两道处理——
>
> 1. **图片识别**（`src/image_utils.rs::extract_data_url_images`）：`data:image/<fmt>;base64,` 从文本剥离为 `[图片]` 占位。配了 `runtime.vision_model` → 用 vision provider 描述图片，描述文本进上下文；未配（主模型多模态）→ 桥接一条 user 多模态消息让主模型直接读图（结构：assistant(tool\_calls) → tool(占位) → user(图片) → assistant）。图片经 `prepare_base64_for_vision` 缩放重编码（最长边 1024 / JPEG85）后**落盘** **`workspace_root/tmp/`** **并发** **`TurnEvent::MediaOutput`** **回显给用户**。
> 2. **非图片超长截断**：超过 `runtime.tool_result_cap`（默认 32768 字符）保留头部 + 占位说明（完整内容已在 sqlite 留底）。`context.rs::cheap_normalize`（compact 时的 TOOL\_TRIM\_CAP=500）不受影响。

> **Generation Guard 输出退化防护（`src/agent/guard.rs`）**：小参数本地模型长上下文退化（重复循环、思考流失控、空输出）的框架层防御。流式消费（`consume_stream_guarded`，每迭代单次尝试）逐 TextDelta 检查三信号——**思考超限**（parser 对 `<think>` 剥离内容累计计数 `think_chars`，超 `guard_thinking_cap`）、**思考线重复**（`InThink` 逐字符喂 `RepetitionDetector`）、**可见线重复**（parser 输出喂另一检测器；字符级滑动窗口 n-gram，窗口 512/gram 24/阈值 4，默认值取 4 防代码重复行误报）；命中即 **abort 流**（drop 即断连）、**丢弃产物**（不落 sqlite/context，防重试请求携带垃圾诱导自我模仿）、通知用户、注入 `[guard]` 提示（持久化，同 `[steer]` 前缀模式）并**强制 `disable_thinking`** 重试（`guard_max_retries` 默认 1）。流正常结束但空输出（无文本无 tool\_calls）同样判退化——覆盖 provider 层丢弃 reasoning\_content 的残余形态；openai\_compat 在 `reasoning_to_content=false` 时也对 reasoning 计数、超 cap 提前 Done 截流。重试耗尽 → 诊断消息收尾；`guard_streak` 连续计数（健康流清零）达 `guard_breaker_threshold` 附加醒目警告（**只报警不拒服**，修复动作指向推理端采样参数/`/provider`）。`[runtime]` 七个 `guard_*` key + `output_guard` 总开关，`reload_runtime` 热加载；关闭时全链路短路零回归。另有顺手修复：parser `InThink` buffer 裁剪原按字节 `split_at`，中文思考流会在非字符边界 panic。详见 [docs/plans/2026-09-03-generation-guard.md](docs/plans/2026-09-03-generation-guard.md)。

> **统一安全策略层（`src/security/`）**：安全策略收拢为单一决策点。`security::policy::PolicyContext::decide` 是全部工具调用的唯一裁决入口（输出 `Effect::{Allow,Ask,Deny}` + 结构化 `Reason`），固定判定顺序为 **硬边界（Deny，yolo/审批均不可绕过）→ 出站闸门 → delegate/yolo 旁路 → 只读工具 → 档位+作用域 → Shell 修饰（Delete Guard/T3）→ 非交互收口**。`Tool::kind()` 声明工具资源形态（ReadOnly/Internal/FileWrite/Shell/Egress/Opaque；MCP 为 Opaque 一律作用域外，修复旧代码只匹配 `mcp_` 前缀导致 MCP 工具被误判界内的漏洞）；`security::guard::GuardCtx` 承接 L1/L3 资产守卫（快照库/基础设施只读、人格主权、subagent 工作区），策略层与执行层共用 `GuardCtx::deny_write`；`security::egress` 承接 L4（SSRF 常开 + web_fetch 域名闸门/批准集）；`path_guard.rs` 降为 L5 底层启发式（路径提取、黑名单、内联识别、删除目标解析），只作为策略输入与审计线索。`PermissionMode` 为枚举（不再传裸字符串）；`agent/approval.rs` 只保留审批传输（pending、提示渲染、`/ok` `/deny`、`/move` 目标校验）。`delegate` 通道仍豁免 Ask，`yolo` 档豁免 Ask，但硬边界 Deny 始终前置。

> **作用域持久授权（`src/security/grants.rs`）**：审批可选 `once`（仅本次）/`session`（内存，reload 失效）/`always`（落盘 `<config_dir>/grants.json`），按作用域记忆——`Directory`（`file` = file_write/file_edit 共用；`terminal` = 命令内越界路径）、`Command`（terminal 命令前缀，覆盖 T3 内联形态）、`Host`（web_fetch 域名，启动时合并旧 `web_domains.json` 迁移）、`Tool`（MCP 等不透明工具全名）。`PolicyContext::approval_grants` 从 Ask 裁决推导授权，`/ok <id> [once|session|always]` 或 WebUI 卡片三档按钮落库；策略层 `within_scope` 与执行层（file/terminal/web_fetch 经 `GuardCtx.grants`）共用同一 `GrantStore`。硬边界、read-only 档与 Delete Guard 界外删除不生成/不吃授权。

> **只读降级为审计（`src/security/readonly.rs`）**：越出 workspace 的**纯只读**访问不再逐次审批，改为审计放行（成功审计条目附 `reason=read_only_external`）。两层：① `terminal` 白名单命令分类（`ls/cat/head/tail/grep/find`（禁 `-delete/-exec/-fprint*`）、`sort`（禁 `-o`）、`git` 只读子命令、`ffprobe` 等；写重定向除 `/dev/null`/`NUL`/fd 复制外一律判写；解释器/`$()`/反引号/管道喂 shell/未知程序判写；多段命令逐段判只读）——只读命令的越界路径由执行层放行；② `file_read/file_list/file_grep`（`ToolKind::FileRead`）主 agent 越界读取降级为审计（子 agent 仍严格隔离）。硬边界不变且优先：危险前缀黑名单、A0 人格文件 / A1 基础设施（`config.toml/.env/mcp.toml/trusted_dirs.json/grants.json/web_domains.json`）/ A2 sessions.db / 快照库 / 受保护目录根与文件系统根对只读访问同样拒（`GuardCtx::deny_read`）；`read-only` 档保持全部 Ask。`~` 展开与 `$VAR`/`%VAR%` 变量展开在 `path_guard` 中按 shell 口径保守处理（`~` 真实展开、变量展开不可静态判定→走审批）。

> **根递归收紧（2026-12-26 `find /` 挂死事故）**：递归扫描以文件系统根 / 盘符根（`/`、`/e`、`/cygdrive/e`、`C:\`）/ 家目录根（`~`）/ 伪文件系统根（`/proc`、`/sys`、`/dev`、`/cygdrive`）为起点时不再判只读，回落审批路径（不是硬 Deny）：`find /`、`grep -r ... /`、`ls -R /e`、`du /`、`rg /`、`tree /`、含 `..` 可绕回根的路径（`find /e/..`），Windows cmd 兜底 shell 的 `dir /s C:\`、`where /r C:\ ...`，以及 `cd / && find .` 这类经 `cd` 到根后的无参/相对路径递归（含 `cd` 无参进家目录、根上 `cd ..` 仍算根）。具名子目录（`find /e/apps ...`、`grep -rn foo /outside`）与非递归的根目录列表（`ls /`）照常免审。动机：本机 MSYS 的 `find /` 会钻进 `/proc/registry` 句柄泄漏点单核空转数小时。

> **工具与 terminal 超时兜底（2026-12-26）**：三层补洞。① `terminal`：`[tools.terminal].timeout_secs`（默认 300，<10 回默认）到点查杀整棵进程树（`src/proc_tree.rs`：Windows Job Object `TerminateJobObject` / Unix 独立进程组 `kill(-pgid)`；`taskkill /T` 罩不住父进程先退成孤儿的 MSYS `find`），已产生的部分输出 + `[timeout after Ns: ...]` 提示作为工具结果回给模型继续决策；正常结束 `disarm` 保留 `nohup ... &` 后台进程，超时/取消（future 被 drop）自动查杀。② runner：`[runtime].tool_timeout_secs`（默认 900，<30 回默认）是通用工具兜底，`tokio::time::timeout` 包住 `execute_with_events`，到点取消并回 `[error: tool '...' timed out ...]`；上限取 `max(通用值, Tool::timeout_secs())`，terminal/delegate 自报超时 +30s 宽限以免被抢跑取消。③ `sink::run_turn`：`rx` 关闭后 `join.await` 只等 5 秒宽限，超时 `abort()`，`/stop` 与 `max_turn_duration` 自动停止不再被不响应取消的工具拖死。

终端命令安全：由 `[tools.terminal]` 控制——（顶层安全模型——资产分级、防线分层与闸门准入判据——见 [ADR-0033](docs/adr/0033-security-model.md)；下述字符串层机制定位为 L5 审计线索与提示信号，非安全边界）

- `confirm`（`none` / `whitelist` 默认 / `always`）：是否需要交互式确认

- `command_policy`（`blacklist` 默认 / `whitelist` / `none`）：命令黑白名单

- `interpret_inline`（`approval` 默认 / `off`）：**解释器内联载荷闸门（T3，2026-09-07 grill 定案）**。命令黑名单与路径校验都作用于命令行字符串，`python -c "…"` / `node -e` 的真正文件操作发生在解释器内部、框架零感知（实测三层全绕过）。`path_guard.rs::is_inline_interpreter_command`（引号感知段切分）识别内联形态——解释器 + `-c`/`-e`/`-r`/`--eval`/`--exec`、heredoc/stdin 进解释器、裸解释器/shell 被管道喂入（`curl … | bash`）——命中即在 `security::policy::PolicyContext::decide` 强制人审（`PolicyContext.inline_gate`，源自 `interpret_inline != "off"`），**即使落在 workspace/受信目录内**。**Windows shell 包装同属 T3（2026-09-15 高危修复）**：`powershell`/`pwsh` 的 `-Command`/`-c`/`-EncodedCommand` 与 `cmd` 的 `/C`/`/K`（含 MSYS `//C`、flag 前置、裸 shell 吃 stdin）由 `is_windows_shell_inline` 判定——引号载荷（`powershell -Command "Remove-Item C:\…"`）是含空格复合 token，路径提取完全不可见，曾同时绕过 workspace 白名单与审批通知静默执行越界删除；`-File script.ps1` 与 `python script.py` 同理不拦。刻意只拦内联：跑脚本文件不拦（路径走校验、写入在 transcript 可审计）；yolo 档显式弃权不受约束；delegate 频道绕过（P2-a 既有性质）。**Phase 4 复审定性（ADR-0033 判据 3，2026-10-08）**：T3 是「无意识操作的强制人审点 + 审计信号」，**不是安全边界**——A0/A1/A2 的兜底已由快照 / infra readonly / Delete Guard 接管，T3 存在的依据只剩默认部署（未上 T2）下 A3 界外内联写无兜底这一格；部署 T2 专用账户后可设 `interpret_inline = "off"` 摘除（复审记录见 [docs/plans/2026-10-08-p9-phase4-gate-review.md](docs/plans/2026-10-08-p9-phase4-gate-review.md)）。T2 无特权账户部署规范（真正的进程级防线）见 [docs/guide/security-hardening.md](docs/guide/security-hardening.md)。

> **cron 通道豁免 T3（2026-10-01）**：`[runtime].cron_allow_inline_interpreter`（默认 false）开启时，`cron:<id>` 通道跳过 T3——非交互频道无法审批，T3 命中即 Denied fail-fast，而模型可写脚本文件绕行（file_write + `python script.py` 均免审），闸门在 cron 自主环境只剩摩擦（实证：dream 任务 10-01 首跑用 `python -c` 查 sessions.db 被拦，Windows 无 sqlite3 CLI，内联 python 是唯一现实路径）。豁免只消 T3 摩擦，**不扩范围边界**：workspace 外操作仍按非交互 fail-fast 拒绝，Delete Guard 不受影响。经 `PolicyContext.cron_allow_inline` 传入 `decide`。

> **记忆卫生第 0/1 档（P9，2026-10-06）**：A0 特许写入口的对症控制落地（`src/memory/hygiene.rs`）。**第 0 档 · 写入防重**：`memory_write` 两条通路（main 共享工具 + 实例路由 `write_memory_entry`）追加前把 entry 归一化（小写 + 标点/符号/空白折叠，`normalize_entry`）与现有条目比对，命中即返回 `already remembered` 不落盘——多数膨胀是字面重复，纯函数零 LLM。**第 1 档 · 结构化压缩**：`compress_memory` 从裸 LLM 单发升级为三段管线——①契约解析 + 确定性去重（保留最早条目；头部/不合规行原样保留不进 LLM）；②LLM 只做语义合并（输入输出均为条目列表）；③输出结构校验（`validate_compact_output`：逐行匹配契约 + 可溯源到至少一条输入——归一化互含或字符二元组 Jaccard ≥ 0.3），违规整体拒绝、重试一次仍败原文件保留并报错——被骗压缩器加不进任何新内容。签名：`compress_memory(..., budget: Option<usize>) -> Result<String>`。**自动触发**：main agent 启动时 MEMORY 超 ADR-0025 预算（chars/4）且非模板 → 后台压缩（GuardCtx 写前快照 → 判据 1 免审批；确定性去重达标即跳 LLM）；`/memory-compact` 手动覆盖（恒走 LLM）；压缩结果重启后才进 system prompt（缓存性质，与手动版一致）。

> **基础设施守卫与出站闸门（P9 Phase 2 收尾，2026-10-06）**：① **A1/A2 基础设施文件只读**（`path_guard::infra_readonly_target` + `security::guard::GuardCtx::blocks_infra_write`）：config.toml / `.env` / mcp.toml / trusted_dirs.json（config_dir 根）与家目录 sessions.db（含侧车）对 agent 只读——file/terminal 命中即 `[infra-guard]` 拒，execute 与 execute_approved 同拒（A1 直接拒，判据 2）；**`SnapshotCtx` 已更名 `GuardCtx`**（A0/A1/A2 统一守卫上下文，全 agent 注入、不随 `snapshot_enabled` 关闭；cron.toml 刻意不守卫——cron_task 工具是特许通路）。② **web_fetch 出站闸门（L4 两道分离）**：SSRF 校验无条件常开（`security/egress.rs::ssrf_check`：http/https 白名单 + 私网/环回/链路本地/云元数据/ULA/IPv4-mapped 封锁 + DNS 解析后逐 IP 复验）；域名清单 `[tools.web_fetch].allowed_domains` **只收紧非交互频道**（cron/delegate/mail，未配置 = fail-closed），判定在 delegate/yolo 早退之前（政策不吃 profile 豁免）；交互频道首访新域名走审批，`/ok` 后 `execute_approved` 持久化 `web_domains.json`（子域匹配）；yolo 豁免交互域名审批。③ **terminal 网络命令留痕**：curl/wget/ssh 等命中 `path_guard::network_command_hit` 时审计条目附 `reason=network=<prog>`（不拦截）；`/ok` 批准执行路径补审计（此前完全绕过 audit.log）。④ **拒绝话术**（`HARD_BOUNDARY_NOTICE`）：范围/黑名单/包装拒绝与非交互 Denied 文案统一「hard policy boundary; do not attempt to work around it」，不含救济路径。

> **快照基建与 env 剔除（P9 Phase 1 + Phase 2 首刀，2026-10-05）**：ADR-0033 的头两块落地。**L1 workspace 快照**（`src/snapshot.rs`，`SnapshotStore` + `SnapshotCtx`）：A0（SOUL/USER/MEMORY 含实例私有）/A2（sessions.db、uploads/）写前留底——写前挂钩（memory_write 双通路、file_write/file_edit 家目录人格文件、`/memory-compact`，经 `ApprovalContext.snapshot` / 工具构造注入）+ 定时 sweep（10 分钟，sessions.db 走 `VACUUM INTO` 一致副本、间隔由 `[runtime].snapshot_db_interval_hours` 节流（默认 24h），Config → Runtime 有入口）双通道，内容 sha1 去重，存储 `<config_dir>/snapshots/<时刻>/<key>`（保留窗口 `[runtime].snapshot_retention_days` 默认 14 天，GC 日清；`snapshot_enabled` 总开关）。**快照库对 agent 只读**：file/terminal 工具持 `snapshot_root`，写入目标命中即 `[snapshot-guard]` 拒绝，execute 与 execute_approved 同拒（堵 delegate 自动放行 + 批准豁免跳范围检查的绕行；`bash -s` stdin 脚本内路径提取不可见属 L5 固有局限，硬边界归 Phase 3 T2）。**L3/A1 env 密钥剔除**（`src/child_env.rs`，`[runtime].scrub_child_env` 默认 true）：terminal/MCP 子进程 spawn 前剔除变量名含 KEY/SECRET/TOKEN 的继承变量（mcp.toml server env 段的键在白名单内），dotenvy 灌进进程 env 的 .env 凭据不再随一条 `env` 命令倒出。恢复 = 从 snapshots 目录手工拷回（时刻目录即文档）。

> **Windows 执行器**：优先探测 Git Bash（白名单安装路径 + PATH，排除 WSL `System32`/`WindowsApps` 假 bash，`$MSYSTEM` 非空校验），以 `bash -s` 经 **stdin** 喂命令——绕开 MSVCRT argv 转义层，双引号 / `;` 链 / `$VAR` / 中文（UTF-8）按 bash 语义正确执行；无 Git Bash 时回退 `cmd /C` + `raw_arg` 原样传参（引号不再二次转义，但 `;`/`$VAR`/中文受 cmd 限制）。非 Windows 走 `sh -c`。

> **受信目录持久化（2026-09-13）**：`/move` 批准过的目录此前仅存内存、重启即清，同一目录反复弹审批。现由 `trusted_store.rs` 持久化到 `<config_dir>/trusted_dirs.json`——启动时加载进共享 trusted\_dirs Arc 并把 agent 家目录 workspace 种子进集合（`/move` 切走后 home 内操作依旧免审），`Agent::add_trusted_dir` 时回写。写失败静默降级为会话级。另修 path\_guard 口径：段首程序名若本身是路径形态（`/e/apps/blender.exe --version`）照常纳入路径校验，不再被当程序名整体跳过（裸程序名 `ls`/`git` 不受影响）。

> **出站代理模式（2026-10-22）**：reqwest 默认继承系统代理，系统代理开启时发往 127.0.0.1 本地端点（Ollama/LMStudio/sd-server）的请求会被路由进代理而失败。全项目 `reqwest::Client` 构建收口到 `src/http.rs::client_builder()`（18 处），`[runtime].proxy` 三态——缺省/`"none"` = 强制直连（**默认**）、`"system"` = 跟随系统代理、其他值 = 代理 URL（`Config::load` 校验，非法启动即报错）。进程级 `ProxyMode` 由 serve/chat/doctor 入口注入（reload loop 每轮重设）；MCP transport 的强制 no\_proxy 旧对策并入（远程 MCP 走代理随之可用）。**新增出站 HTTP 客户端必须走 `http::client_builder()`**，自行 `reqwest::Client::new()` 会绕开代理模式。

### 工具副作用标记

`Tool` trait 提供 `requires_confirm()`（默认 `false`）与 `kind()`（资源形态，默认按 `requires_confirm` 推导；`file_write`/`file_edit` = FileWrite、`terminal` = Shell、`web_fetch` = Egress、`mcp_*` = Opaque）。有副作用的工具（`file_write` / `file_edit` / `terminal` / `memory_write` 等）override 为 `true`，触发审批流。

全局权限档位（`runtime.permission`，P4-d）：`read-only` / `default` / `yolo`，控制有副作用操作是否需要交互式审批及审批范围，运行时可用 `/permission <profile>` 切换。无 stdin 的频道（QQ/Telegram 等）则依赖 `[channels.<name>].confirm_mode` 作为兜底：

- `none`（默认）：全放行（需确认工具仍走 `/ok` `/deny` 审批）

- `always`：跳过需确认工具，回复用户原因

- `whitelist`：已废弃，加载时 warn 并 fallback 到 `none`

> **审批的图形入口（WebUI，P7 AC1–AC3，2026-09-23）**：审批是 **deferred 语义**（`runner.rs` 注册 `PendingApproval` 后即发 `TurnEvent::Done` 结束本轮，不阻塞等待），所以"事后点击"天然成立——这决定了图形入口该长在哪。WebUI 走 **chat 流内审批卡片**：`TurnEvent::ApprovalRequested` 扩为带 `tool_name/summary/within_workspace`（`OutputSink::on_approval_request` 改收 `ApprovalRequest<'_>` 结构，QQ 只用 id 不受影响），`WebSink` 转成 `WebEvent::Approval`，前端渲染卡片。**动作不新增协议**：按钮发 WS 帧 `{type:"approval",id,approve}`，`channels/web.rs::approval_frame_command` 把它翻成 `/ok <id>` / `/deny <id>`，完整复用既有 slash → `SlashOutcome::Resume` 续跑通路（所以 `current_turn` / `stop` / outbox 全部照旧，不必另造广播 sink）。**只读端点 `GET /api/approvals`** 管状态恢复：pending 在内存、不随页面生命周期，刷新/换设备后靠它补卡片并把已在别处解析的标记失效；**刻意不做 POST 批准/拒绝**——续跑输出必须回到发起连接，HTTP 侧没有那套协调结构。

> **ask_user 的图形入口（WebUI，2026-09-24）**：与审批卡片同族——`runner.rs` 注册 pending question 后发 **`TurnEvent::QuestionAsked{id,question,choices}`**（`OutputSink::on_question_asked` 收 `QuestionRequest<'_>`，默认 sink 忽略），`WebSink` 转成 `WebEvent::Question`，前端渲染**聊天流内问题卡片**（问题文本 + `choices` 可点按钮 + 自定义答案输入）。**作答同样不新增协议**：卡片把 `/answer <id> <text>` 变成一次点击/回车（chat 帧文本直走 slash → Resume 通路）。web 频道**不再发提示文案 Chunk**（卡片即全部信息，别的频道照旧），旧的 composer 下方只读 QUESTIONS 面板已移除；`GET /api/questions` 从"面板数据源"改为"卡片状态恢复"（补齐刷新丢失的卡片、把别处已答的置为 answered），5s 轮询保留作对账心跳。

CLI 子命令：`llaia serve`（**默认**，无参数/双击 exe 同效：拉起 WebUI + 启用的 IM 频道，端口就绪后用系统浏览器打开 WebUI——token 以 `?token=` 附带、前端存 localStorage 免登录；`--open` 显式开启，`--host` / `--port` 只覆盖**本次**监听、不回写 config.toml；启动时发现端口已有实例在听则直接开浏览器指向它并退出；WebUI token 解析收口在 serve_cmd 进程级——配置值优先，否则随机生成**一次**并跨 reload 复用，`/api/restart` 不再踢掉浏览器登录态）/ `llaia chat`（显式进入终端 REPL）/ `llaia init`（显式生成配置骨架；`--force` 覆盖重建。serve / chat 启动时经 `prepare_startup_dir` 自动做「迁移 → 幂等补齐模板 → 加载配置」，缺啥补啥、绝不覆盖已有文件，裸 `llaia serve` 在全新机器可直接跑）/ `llaia config` / `llaia doctor` / `llaia remember <text>`。无参数（双击）路径出错时停住控制台窗口等一次回车再退出，报错不再一闪而过。
斜杠命令：`/archive [days]`（把当前线 N 天前消息搬进归档桶，默认 30 天） `/session [<名>|close]` `/sessions`（别名 `/task` `/tasks`；web 频道被拦截为 Side 提示，切线走实例 rail） `/exit` `/stop` `/compact` `/memory-compact`（按 `agent.instance_name` 路由：任务实例写实例私有 MEMORY，main 写主 MEMORY） `/clear`（清上下文 + 当前会话 todo） `/stats` `/remember <text>` `/provider` `/permission <profile>` `/reasoning [on|off]`（会话级思考开关） `/btw <question>`（侧问：读上下文零污染，答案落 `side_messages` 独立表、WebUI Side 样式渲染） `/steer <msg>`（运行中插话：channel 层拦截投 `Agent.steer_buffer`，agent 工具循环非末轮迭代顶部以 `[steer] User added:` user 消息注入；空闲时降级为普通消息；web 投递目标 = 帧实例的 `InstanceHandle.steer_buffer`） `/ok <id> [once|session|always]` `/deny <id>` `/cancel <id>`（取消 pending question / 审批，二者通吃） `/move [<path>|home]`（别名 `/cd`）`/config` `/env` `/migrate-secrets` `/delegate-list` `/delegate-cancel <id>` `/help`。

> **敏感信息 .env 自动化（P5 S1）**：`src/config/secrets.rs`。WebUI `PUT /api/config` 保存时，明文敏感字段（provider api\_key、频道 token/secret、搜索 key、TTS key、webui token）**先写入** **`<config_dir>/.env`**（幂等 upsert、Unix 0600 权限），config.toml 只保留 `${VAR}` 引用；内存态再展开回明文供热加载（`build_provider_from_config` 不认 `${VAR}`）。`.env` 写入失败 → 保留明文 + warn 降级。存量迁移用 `/migrate-secrets`（toml\_edit 定点替换保注释）；启动时扫描明文敏感字段并 warn。`GET /api/config` 返回时敏感字段掩码为 `••••`（保存时空输入 = 保留原值，见 `mask_sensitive`/`merge_masked`）。

详见 [docs/adr/0006-tools-and-cli.md](docs/adr/0006-tools-and-cli.md) 与 [docs/adr/0009-qq-channel.md](docs/adr/0009-qq-channel.md)。

## 工作区与工程约定

默认 state dir `~/.llaia/`，可用 `--config-dir` 或环境变量 `LLAIA_HOME` 覆盖（CLI 参数优先）：

```
~/.llaia/
  config.toml
  .env                       # 可选，API key 等敏感配置（支持 ${VAR} 引用）
  logs/
  workspace/                 # agent 家目录（固定）：SOUL.md / USER.md / MEMORY.md / reminder.md / sessions.db / uploads/ / subagent/
```

- 配置格式：toml，命名式 section（`[provider.<id>]`（连接注册表：llm + service family）/ `[model.<id>]`（模型目录，P8）/ `[agent.<alias>]` / `[webui]` / `[channels.<qq|telegram|dingtalk|wechat|mail|feishu>]` / `[tools.terminal]` / `[tools.search]` / `[tools.web_fetch]` / `[tools.tts]` / `[tools.image_gen]` / `[runtime]`）

- `workspace`（agent 家目录，固定）同时作为 state dir；文件/终端工具的实时作用域是 `workspace_root`，可被 `/move` 切换（详见「持久化」）

- 错误处理：`anyhow::Result`

- 日志：tracing，输出到文件 + stderr；`log.dir` 未配置时跟随 config 目录下的 `logs/`

- 单 crate

### Channels 与 WebUI 配置

IM 频道在 `[channels.<name>]` 下配置（均含 `enabled`，默认 false，及单用户安全锁字段）；Web UI 是顶层 `[webui]`（**不是** `[channels.web]`，旧写法会在 `Config::load` 时自动迁移到 `[webui]`）：

> **WebUI 配置保存的两种路径**
>
> - **结构化表单保存**（`PUT /api/config`，Config 页各表单的 Save）：用 `toml_edit` 做**定点合并**——只覆盖表单改动的 key，保留未改动段落的注释；`provider`/`agent` 子树走覆盖+删除缺失（支持表单删 provider/agent/model），`runtime`/`log`/`webui`/`channels`/`tools` 走保留缺失（保住表单未暴露的字段如 `runtime.compact_model`/`vision_model`、`provider.compat` 与这些段落的注释）。
>
> - **Raw TOML 编辑器**（`PUT /api/config/raw`，Config → Raw TOML 标签）：原文写回，注释完全保留，适合手改 schema 内任意字段（如 `[provider.<id>].compat.*` 覆盖层、agent `fallback`）。
>
> 表单目前暴露的 agent 字段：`model`（下拉选 Models 目录中 kind=chat 的条目 id）、`fallback`（可增删的备用模型链标签列表）、`delegate_timeout`；provider 字段：`type`、`base_url`、`api_key`、以及折叠的 **Compatibility** 高级面板（`compat` 覆盖层的 6 个开关，`provider` 级，仅 llm family 渲染）；**Models 选项卡**（P8）：卡片网格 + provider/kind/multimodal 过滤条 + 添加流（选 provider → probe → 必选 kind → kind 专属表单），卡片含 enabled 开关、probe 按钮与 thinking 折叠面板。schema 内但表单未单列的项，仍可用 Raw TOML 维护。

```toml
[webui]
host = "127.0.0.1"           # 默认仅本机；改 0.0.0.0 需自担风险
port = 51217                 # 默认端口
token = ""                   # 留空则启动时随机生成并打印日志

[channels.qq]
enabled = false
app_id = ""
app_secret = ""
confirm_mode = "none"        # none（默认，全放行）/ always（跳过需确认工具）/ whitelist（已废弃→none）

[channels.telegram]
enabled = false
bot_token = "${TG_BOT_TOKEN}"
allow_chat_id = 0            # 单用户安全锁，0=不限制

[channels.dingtalk]
enabled = false
client_id = ""
client_secret = ""

[channels.wechat]            # 微信 ClawBot（ilink）
enabled = false
allow_user_id = ""

[channels.mail]              # IMAP 收信 + SMTP 发信
enabled = false
imap_server = "imap.gmail.com"
# imap_port=993 / imap_user / imap_pass / smtp_server / smtp_port / owner_email ...

[channels.feishu]
enabled = false
app_id = ""
app_secret = ""
```

> 各频道完整字段见 `src/config.rs` 中的 `*Config` 结构体。

QQ 鉴权流程：启动时用 `app_id` + `app_secret` 调 `https://bots.qq.com/app/getAppAccessToken` 换取 `access_token`（有效期 7200 秒，过期前 60 秒自动刷新），HTTPS 请求头 `Authorization: QQBot {access_token}`，WS IDENTIFY 的 `token` 字段同此格式。

> **QQ 媒体上传（双路径）**：图片走 base64 直传（`/v2/users/{openid}/files` + `file_data`），失败自动降级分片；文件类（pptx 等）走官方分片上传——`upload_prepare`（file\_type/file\_size/file\_name/md5/sha1/md5\_10m）→ 预签名地址 PUT 分片 → `upload_part_finish` → `/files` 带 `upload_id` 合并换 `file_info`，上限 200MB。背景：大文件 base64 单包会被 QQ 内部代理以 500/850012 拒绝（非文档错误码）。上传 body 必带 `file_name`（否则 QQ 端显示未命名）。

详见 [docs/adr/0007-project-structure-and-conventions.md](docs/adr/0007-project-structure-and-conventions.md) 与 [docs/adr/0008-config-schema-v1.1.md](docs/adr/0008-config-schema-v1.1.md)。

## P1 MVP 验收标准（历史基线，已超集实现）

- 能 `cargo run --` 进入服务模式（无参数默认 `serve` + 自动打开 WebUI；终端 REPL 用 `llaia chat`）

- 能调本地 Ollama / LMStudio，以及 Anthropic / Gemini 等云端 provider

- 主 Agent 能调文件读写 / 终端 / 网页 / 搜索 / 委派 / 定时任务

- `/remember` 写 MEMORY，下次加载生效

- 自动压缩，sqlite 留底

- `llaia config` / `llaia doctor` / `llaia init` 可用

## 编码约定

- 不用 `_` 前缀或 `#[allow(dead_code)]` 掩盖无用代码——删掉、接入逻辑，或开 issue 追踪。

- 不加"先占着"的 config key 或 feature flag——没有具体用例就不写。

- 生产路径不用 `unwrap()` / `expect()`——传播错误，或注释说明为何不可能 panic。

### 提交前检查（对齐 CI 质量门）

CI 在 `push` / PR 时对 `main` 跑三道门：`cargo fmt --check` → `cargo clippy --all-targets -- -D warnings` → `cargo test`。本地未跑这些检查，是 CI 频繁变红的主因。约定如下：

- **每次 commit 前**：跑 `cargo fmt --all`（写，自动格式化，保持提交历史干净）。

- **每次 push 前**：跑与 CI 完全一致的检查，确认能绿再推：

  ```bash
  cargo fmt --all -- --check && cargo clippy --all-targets -- -D warnings && cargo test
  ```

- 平台相关测试（依赖 Windows / Linux / macOS 特有行为）必须用 `#[cfg(target_os = "...")]` 门控，避免在非目标平台误报失败。

- 推荐把上面两步接入 git hook（`pre-commit` 跑 fmt、`pre-push` 跑 clippy+test），或封装成 `cargo xtask ci` / `make check`，避免手动记忆。

### 发版

简单直接：**不用** **`cargo-release`**，发版 = 打 `git tag`，版本 bump = 手改文件。

- 版本 bump（开发阶段，纯版本号改动，跳过测试）：工作区版本号始终保持为**下一个开发版本**。`cargo build` 同步 `Cargo.lock` 后再提交：

  ```bash
  # 编辑 Cargo.toml: version = "0.3.2"   # 发完上一版后即为下一开发版
  cargo build          # 同步 Cargo.lock
  git add Cargo.toml Cargo.lock
  git commit -m "chore: bump version to 0.3.2"
  ```

- 发布某个开发版本（版本号已就位，核心产物就是 tag）：

  ```bash
  # 1. 打 tag 前先在 docs/release-notes/vX.Y.Z.md 写好简短英文 changelog
  #    （release.yml 的 publish job 会自动把该文件写入 GitHub release body，
  #     并生成单一 sha256sums.txt，不会逐产物生成 .sha256）
  git tag -a v0.3.2 -m "chore: release 0.3.2"
  git push origin main
  git push origin v0.3.2
  ```

- **tag 必须带** **`v`** **前缀**，否则 `release.yml` 不触发；push tag 后自动构建多平台二进制并上传 GitHub Releases。

- 不发布到 crates.io；push 由 Feihei 手动完成。

## 文档结构

- [docs/guide/](docs/guide/README.md) — **用户文档**（按功能模块）：安装、快速开始、CLI、配置、Web UI、频道、定时任务、MCP、技能、记忆与上下文、斜杠命令、工具、权限与安全、FAQ。README 只做入口，详情在此。

- [docs/adr/](docs/adr/) — 架构决策记录（ADR-0001 起持续追加，开发者向）

- [docs/glossary.md](docs/glossary.md) — 术语表

- [docs/specs/](docs/specs/) — 规格文档

- [docs/plans/](docs/plans/) — 实现计划

- [docs/issues/](docs/issues/) — 问题记录

