# Minar 系统架构与功能说明

> **命名约定**：对外项目名为 **Minar**；内部 Rust crate 沿用 `harness-*` 前缀，默认数据与认证目录为 `~/.harness`（或 `HARNESS_HOME`），二进制为 `harness.exe`（非 Windows 为 `harness`）。
> 本文档所有功能描述均以当前仓库代码为准，并标注对应源码路径；未接线或默认关闭的实验性能力均如实说明。

---

## 1. 进程与组件总览

Minar 采用「单守护进程 + 多前端 + 可插拔执行器/桥接子进程」的本机架构：

```mermaid
flowchart TB
    subgraph Clients["前端客户端"]
        Web["Web UI (web/, SolidJS)"]
        TUI["TUI / CLI (crates/cli/src/client/)"]
    end

    subgraph Daemon["harness serve 主进程 (crates/cli/src/main.rs)"]
        Server["harness-server (crates/server/)<br/>HTTP + WebSocket JSON-RPC / 鉴权 / Loopback MCP"]
        Runtime["harness-runtime (crates/runtime/)<br/>SessionActor / TierRouter / Tower / Gate / Keepalive"]
        Context["harness-context (crates/context/)<br/>纯函数上下文拼装 / 压缩 / 章节塔"]
        Tools["harness-tools (crates/tools/)<br/>ToolGateway / BLAKE3 Journal / Preflight / CDP / MCP Host"]
        Store["harness-store (crates/store/)<br/>SQLite WAL 单写线程 / Blob / 迁移"]
        Providers["harness-providers (crates/providers/)<br/>原生 API / ChatGPT OAuth / Bridge 适配器"]
    end

    subgraph Subprocesses["受控子进程 (Windows Job / harness-process)"]
        RunCode["runners/run-code/runner.mjs<br/>Node.js vm 沙箱"]
        ClaudeBridge["bridge/claude/main.mjs<br/>Claude Agent SDK / CLI"]
        AgyCli["agy CLI / bridge/agy/agy-pty.py"]
        AgyGw["sidecars/agy-gateway/server.mjs<br/>可选本地 Gemini 网关"]
        McpProxy["bridge/mcp/harness-tools.mjs<br/>Loopback MCP 代理"]
        ExtMcp["外部 stdio MCP Servers"]
    end

    Web -->|"HTTP / WS (/rpc)"| Server
    TUI -->|"HTTP / WS (/rpc)"| Server
    Server --> Runtime
    Runtime --> Context
    Runtime --> Tools
    Runtime --> Providers
    Runtime --> Store
    Server --> Store

    Tools -->|"stdio JSON-RPC"| RunCode
    Tools -->|"stdio JSON-RPC 2.0"| ExtMcp
    Providers -->|"stdio JSON-line"| ClaudeBridge
    Providers -->|"stdio / ConPTY"| AgyCli
    Providers -->|"HTTP SSE (可选)"| AgyGw
    ClaudeBridge -->|"stdio MCP"| McpProxy
    AgyCli -->|"stdio MCP"| McpProxy
    McpProxy -->|"HTTP + X-Harness-Mcp-Token"| Server
```

---

## 2. 各 Crate 与外部组件职责

### 2.1 Rust Workspace（`crates/*`）

| 组件 | 路径 | 核心职责 |
| :--- | :--- | :--- |
| `harness-types` | `crates/types/src/` | 零生命周期（no `'a`）核心协议与领域类型：`PersistentEvent`（37 种事件）、`RpcMethod`、`Tier`/`ThinkingLevel`/`ModelSelector`、`HarnessFeatures`、`RequestCapabilities`、`ToolImage` 等。 |
| `harness-process` | `crates/process/src/lib.rs` | 跨平台无窗口子进程启动封装；在 Windows 下强制附加 `CREATE_NO_WINDOW`（禁止 `CREATE_NEW_CONSOLE` / `DETACHED_PROCESS`），避免后台拉起工具时闪烁控制台窗口。 |
| `harness-store` | `crates/store/src/` | SQLite（WAL 模式）持久化与单写线程（`writer.rs`）；14 个数据库迁移（`migrations/0001..0014`）；内容寻址 `blob` 存储与证据切片句柄（`blobs.rs`）；附件、计量、会话清理与部分压缩待处理队列。 |
| `harness-context` | `crates/context/src/` | 纯函数、字节级确定性上下文引擎（归一化 `\r\n -> \n`，禁用 `HashMap` 迭代顺序）：`sandwich.rs`（三明治分层拼装）、`skeletal_tower.rs`（三级章节塔与换窗判定）、`rewind_squash.rs`（闪回折叠）、`note_parser.rs`（正文 `<note>` 抽取与历史 thinking 剥离）、`tool_images.rs`（工具图片折叠）。 |
| `harness-tools` | `crates/tools/src/` | 宿主机工具网关（`gateway.rs`）、工作区安全文件操作（`files.rs`）、两阶段 BLAKE3 快照日志（`journal.rs`）、双层静默语法预检（`preflight.rs`）、`run_code` 进程宿主（`run_code.rs`）、Chromium CDP 浏览器控制（`browser/`）、后台作业与守护进程（`jobs.rs`, `daemon.rs`）、通用 stdio MCP 客户端宿主（`mcp.rs`）、Windows Job Object 进程树管控（`windows_process.rs`）。 |
| `harness-providers` | `crates/providers/src/` | 无状态原生 API 适配器（`anthropic.rs`, `responses.rs`, `chat_completions.rs`, `gemini_native.rs`）、ChatGPT OAuth + OS Keyring 直连（`chatgpt/`）、Claude Bridge 驱动（`claude_bridge.rs`）、AGY CLI 与常驻流驱动（`agy_bridge.rs`, `agy_resident.rs`, `agy_gateway_sidecar.rs`）、模型能力表（`capabilities.rs`）、决策 API 客户端（`decision.rs`）与共享 SSE 解析/重试传输（`stream.rs`）。 |
| `harness-runtime` | `crates/runtime/src/` | 会话 Actor 调度（`actor.rs`）、四档模型路由与越级控制（`tier_router.rs`）、上下文塔引擎（`tower.rs`）、持久化闪回/回退/换窗事务（`rewind.rs`）、防滑坡熔断（`slump_guard.rs`）、D4 动态软闸门（`behavior_gate.rs`）、低档预取（`prefetch.rs`）、早停评估（`early_stop.rs`）、缓存保活配置与降级守卫（`cache_keepalive.rs`, `cache_guard.rs`）。 |
| `harness-server` | `crates/server/src/` | Axum HTTP/WebSocket 服务（`lib.rs`）、回环/LAN 双监听器隔离与设备配对鉴权（`auth.rs`, `lan.rs`）、JSON-RPC 分发与断线事件重放（`rpc.rs`, `rpc/`, `replay.rs`）、运行时桥接（`runtime_bridge.rs` 及子模块）、向 CLI 桥接暴露的 Loopback MCP 端点（`agy_mcp.rs`）、附件上传下载与计量汇总。 |
| `harness-cli` | `crates/cli/src/` | 可执行入口 `harness`（`main.rs`）：`serve` 服务启动、配置加载与 schema 迁移（`config.rs`）、路径解析（`paths.rs`）、静态前端资源定位（`web_assets.rs`），以及 `tui` / `chat` / `run` / `sessions` / `chatgpt` / `cache-keepalive` 客户端（`client/`）。 |

### 2.2 非 Rust 子系统

- **Web 前端（`web/`）**：基于 SolidJS + TypeScript + Vite 构建（`web/src/`），打包输出至 `web/dist`，由 `harness-server` 挂载提供静态服务（带 `index.html` CSP 与 `.gz` 预压缩优先）。包含聊天消息流、Markdown 渲染、思考过程展示、工具时间线、记忆账本（`Ledger.tsx`）、设置面板（供应商、模型池、MCP、决策 API、Claude 通道、缓存保活、ChatGPT 登录、已配对设备管理）及移动端二维码配对（`qr.ts`, `pairingCore.ts`）。
- **`run_code` 沙箱执行器（`runners/run-code/`）**：`runner.mjs` 使用 Node.js `node:vm` 为每次工具调用创建隔离沙箱上下文，通过 stdin/stdout JSON-line 与宿主机 `ToolGateway` 通信；内置日志行数（500 行）与字符上限（256 KiB）限制、定时器清理与调用撤销保护（`CALL_REVOKED`）；`model_view.mjs` 负责对返回给模型的工具结果做视图投影。
- **Claude 桥接（`bridge/claude/`）**：`main.mjs` 实现 stdio JSON-line 协议服务端，优先封装 `@anthropic-ai/claude-agent-sdk`（`query()`），降级支持官方 `claude` CLI；提供启动自检（`selfcheck.mjs`）、会话窗口换窗（`handoff.mjs`）、转写日志思考块尾部剥离（`jsonl_strip.mjs`）、配额解析（`quota.mjs`）及软闸门 MCP 挂钩（`gate-mcp.mjs`）。
- **AGY 桥接（`bridge/agy/`）**：以探测脚本与 `agy-pty.py`（Windows ConPTY + Job Object 封装，`CREATE_NO_WINDOW` 隐藏窗口）为主，配合 `crates/providers/src/agy_bridge.rs` 驱动官方 `agy` CLI 的单次 `-p` 或常驻交互模式。
- **Loopback MCP 代理（`bridge/mcp/harness-tools.mjs`）**：轻量 stdio MCP 服务器，供 `claude` / `agy` CLI 子进程拉起，将 `tools/list` 与 `tools/call` 通过带 `X-Harness-Mcp-Token` 校验的本机 HTTP 端点转发回 `crates/server/src/agy_mcp.rs`。
- **AGY 本地网关 Sidecar（`sidecars/agy-gateway/`）**：可选 Node.js sidecar（默认关闭，需开启 `agy_gateway` 开关或配置 `agy_gateway_url`），默认监听 `127.0.0.1:8790`（另占 `18877`/`18878` 内部代理与转发端口），将请求桥接至本地 `agy` 二进制并以 Gemini Native SSE 格式返回（`crates/providers/src/agy_gateway_sidecar.rs`）。

---

## 3. 一次回合（Turn）的数据流

以下为 `turn.send` 触发一次完整回合的典型路径（核心实现位于 `crates/server/src/runtime_bridge/turns.rs` 与 `crates/runtime/src/actor.rs`）：

1. **接入与幂等去重**：客户端通过 WebSocket `/rpc` 发送 `turn.send`。`RuntimeService::turn_send` 检查设备权限、会话回退锁（`reject_while_rewinding`）及 `command_dedupe` 幂等表，解析附件（`crates/server/src/attachments.rs`）并校验目标模型是否可用及是否支持视觉输入。
2. **可选前置预取（`enable_prefetch`）**：若未跳过预取且开关开启，`crates/runtime/src/prefetch.rs` 在严格预算（快速通道 300ms、硬超时 10s，最多 16 个切片）内执行只读源码切片预取（`prefetch_locate.rs` / `prefetch_precise.rs`），生成 `prefetch.completed` 事件，不修改主路由器状态。
3. **入队与 Actor 调度**：`input.enqueued` 持久化并广播，输入进入会话级 `SessionActorHandle`（`crates/runtime/src/actor.rs`）。若当前已有回合在运行，支持 `queue` 排队或打断/转向（视后端能力而定）。
4. **模型路由与上下文拼装**：
   - `TierRouter`（`crates/runtime/src/tier_router.rs`）根据会话基准档位及本次 `tier_override` / `model_override` / `thinking_override` 解析目标模型与思考强度；若启用 `auto_tier`，可参考决策 API（`crates/providers/src/decision.rs`）建议。
   - `TowerEngine`（`crates/runtime/src/tower.rs`）调用 `harness_context::sandwich::assemble_sandwich`，将系统提示词、三级章节塔摘要、记忆账本（`ledger_note`）、热文件工作集（`file_workset`）、当前窗口消息及预取切片按确定性顺序拼装；在适当时机应用工具图片过期折叠与历史 thinking 剥离。
5. **后端调用与流式输出**：
   - **原生 API / ChatGPT 轨道**：通过 `RequestProvider` 构造 `WireRequest` 并发起 SSE 流式请求，`harness-runtime` 驱动多步工具循环（`step.started` -> 模型流式输出 -> 工具执行 -> `step.finished`）。
   - **桥接轨道（Claude / AGY）**：由 `ClaudeBridge` 或 `AgyBridge` 管理有状态会话，模型通过 `bridge/mcp/harness-tools.mjs` 回调宿主 `agy_mcp.rs` 执行工具。
6. **工具执行门禁与副作用审计**：
   - 每次工具调用依次经过：权限/路径安全校验 -> 参数与 `enable_rationale` 校验 -> D4 软闸门 `BehaviorGate`（`crates/runtime/src/behavior_gate.rs`） -> 实际工具执行。
   - 文件写操作通过 `ToolGateway` 与 `journal.rs` 记录两阶段 BLAKE3 快照（`file.change` 事件），批次结束时按需运行 `preflight.rs` 静默语法预检。
7. **回合收尾与持久化**：
   - 生成 `run.finished`、`usage.recorded`（及可选 `quota.updated`）。
   - 正文内 `<note>` 标签由 `note_parser.rs` 抽取写入 `ledger_note`；触发检查点或 `Rewind-Squash` / `Skeletal Handoff` 评估；若开启 `enable_anti_slump` 且 `Low` 档连续触发规定错误，`SlumpGuard` 安排下一回合提档至 `Med`；若开启早停检测（`early_stop.rs`），可对疑似未完成输出自动注入续跑提示。
   - 若 `cache_keepalive` 启用，空闲后调度前缀保活定时任务。

---

## 4. 持久事件与存储

存储层位于 `crates/store/src/`，默认数据库位于 `~/.harness/data/`：

- **SQLite WAL + 单写线程**：`Store`（`crates/store/src/writer.rs`）通过专用写线程串行化所有写事务，读连接池并发读取；启动时校验并执行 14 个内置 SQL 迁移（`crates/store/migrations/0001..0014`）。
- **核心数据表**：
  - 事件与流：`stream`、`event`（单调 `seq` 乐观并发控制）、`projection_checkpoint`、`command_dedupe`。
  - 会话与上下文：`workspace`、`session`、`message`、`message_alias`、`checkpoint`、`checkpoint_message`、`checkpoint_blob`、`backend_checkpoint`、`ledger_note`、`chapter_card`、`file_workset`、`part_compaction_pending`。
  - 执行与审计：`run`、`inbox`、`tool_call`、`job`、`job_notification`、`daemon`（注：作业通知在 `0008`）、`permission`、`file_change`、`artifact`、`evidence_handle`、`evidence_read_log`。
  - 资源与安全：`blob`、`event_blob`、`attachment`、`device`、`pair_code`、`tier_binding`、`quota_bucket`、`usage`、`usage_cache_keeper`、`config_entry`、`*_thinking_max`、`run_quota_end`。
- **37 种持久事件（`PERSISTENT_EVENT_TYPES`，`crates/types/src/events.rs`）**：涵盖会话生命周期（`session.created/changed`）、上下文纪元（`context.activated`）、输入与预取（`input.enqueued/delivered/cancelled`, `prefetch.completed`）、运行与步骤（`run.started/finished`, `step.started/finished`）、消息与记忆（`message.started/finalized/checkpoint`, `note.recorded`, `pin.changed`, `chapter.sealed`）、工具与安全（`tool.state`, `preflight.checked`, `daemon.changed`, `job.changed`, `permission.requested/resolved`, `file.change`, `file.change.aborted`, `checkpoint.sealed`, `artifact.updated`）、计量与系统（`request.prepared`, `usage.recorded`, `quota.updated`, `config.changed`, `device.changed`, `catalog.changed`, `server.recovered`, `error.recorded`, `backend.capability_downgraded`）。
- **内容寻址 Blob（`crates/store/src/blobs.rs`）**：基于 BLAKE3 哈希存储大文本、文件快照、`run_code` 输出与图片；超过 `INLINE_BLOB_THRESHOLD` 的内容落盘存储，并通过 `evidence_handle` 提供有界切片只读访问。
- **断线重放（`crates/server/src/replay.rs`）**：客户端通过 `event.subscribe` 传入 `cursor`（`baseline` 或 `resume` 模式），服务端从事件日志增量补发并无缝衔接实时订阅流。

---

## 5. 后端通道（Providers & Bridges）

| 通道 | 实现路径 | 协议与机制 | 能力特征 |
| :--- | :--- | :--- | :--- |
| **Anthropic 原生 API** | `crates/providers/src/anthropic.rs` | HTTP SSE（Messages API），支持显式缓存断点与思考块 | `NativeArrayRewind`，支持窗口内历史思考剥离 |
| **OpenAI Responses** | `crates/providers/src/responses.rs` | HTTP SSE（Responses API），支持 `reasoning.effort` | `NativeArrayRewind` |
| **Chat Completions** | `crates/providers/src/chat_completions.rs` | HTTP SSE（兼容 OpenAI / DeepSeek / WorkBuddy 等方言） | `NativeArrayRewind` |
| **Gemini Native** | `crates/providers/src/gemini_native.rs` | HTTP SSE（Gemini `generateContent` / `streamGenerateContent`） | `NativeArrayRewind` |
| **ChatGPT OAuth 直连** | `crates/providers/src/chatgpt/` | OAuth2 PKCE / 设备码登录，令牌存 OS Keyring（无明文降级），直连后端，支持配额查询（`quota.rs`） | 原生适配，无 CLI 桥接或反代 |
| **Claude Bridge** | `crates/providers/src/claude_bridge.rs` + `bridge/claude/` | stdio JSON-line 驱动 Node 桥接（主：`@anthropic-ai/claude-agent-sdk`；备：`claude` CLI） | `ResumeSessionAt` 闪回；启动自检降级；支持 Idle 尾部思考剥离（`jsonl_strip.mjs`）与回合内工具边界换窗 |
| **AGY Bridge** | `crates/providers/src/agy_bridge.rs` + `agy_resident.rs` + `bridge/agy/agy-pty.py` | 驱动官方 `agy` CLI（支持后台常驻交互模式 `agy_resident`，异常自动回退单次 `-p` 模式）；Windows 可用 ConPTY 封装 | `MicroWindowRebuild`（仅换窗重建，不做窗口内 Rewind-Squash）；配额解析（`agy_usage.rs`） |
| **AGY Gateway Sidecar** | `crates/providers/src/agy_gateway_sidecar.rs` + `sidecars/agy-gateway/` | 可选本地 HTTP SSE 网关（默认关闭，需开启 `agy_gateway`） | 将请求转为 Gemini Native 流式接口 |

---

## 6. 工具面与执行安全

### 6.1 双模式工具面（`crates/types/src/features.rs`）

- **`compact_2`（默认）**：顶层仅暴露 `run_code` 与 `effort`（或桥接模式下按配置映射），大幅缩减工具 schema 占用；文件读写、搜索、命令执行、浏览器、作业等均通过 `run_code` 沙箱内的 `tools.*` RPC 调用宿主机。
- **`classic_tools`**：顶层直接展开 `read`、`write`、`edit`、`glob`、`grep`、`bash`、`subagent`、`session_logs`、`browser`、`report`、`effort` 等传统工具（部分未接线经典工具如 `history` 会在 `provider_backend.rs` 中被过滤）。

### 6.2 `run_code` 沙箱与宿主机网关

- **沙箱隔离（`runners/run-code/runner.mjs`）**：每次调用在独立 `vm` 上下文中执行，异步调用宿主机工具；限制 stdout 日志最多 500 行 / 256 KiB；支持取消令牌与调用结束后撤销拦截（`CALL_REVOKED`）。
- **宿主机网关（`crates/tools/src/gateway.rs`）**：统一处理工作区路径解析（拒绝越界、符号链接/重解析点逃逸）、二进制/大文件保护、修订哈希（`expected_rev`）并发冲突检测。
- **两阶段 BLAKE3 快照日志（`crates/tools/src/journal.rs`）**：每次写/删操作先记录修改前内容哈希（`before_blob`），完成后记录修改后哈希（`after_blob`）并写入 `file_change` 表，确保可追溯与安全回退。
- **双层静默预检（`crates/tools/src/preflight.rs`）**：写操作批次结束时按语言运行轻量语法检查（如 `rustfmt`、`node --check`，带 10s 超时）；遵循「拿不准就放行（标记 `skipped`）」原则，仅明确语法错误判 `failed`。
- **扩展工具**：
  - **Browser（`crates/tools/src/browser/`）**：通过 CDP 控制本地浏览器；严格校验 URL（仅允许 `http`/`https`/`about:blank` 及工作区内的 `file:` URL，拒绝 UNC 路径与 URL 凭据）。
  - **Jobs & Daemon（`crates/tools/src/jobs.rs`, `daemon.rs`）**：长时命令后台作业与状态通知（`job_notification`）。
  - **实验性/默认关闭工具特性（`crates/types/src/features.rs`）**：`targeted_verify`（写后定向验证）、`trace_bundling`（失败堆栈源码抽取）、`proof_carrying_patch`、`receipt_facts`、`compact_edit_ack`、`object_object_hint`、`edit_by_string` 目前默认关闭。

---

## 7. 上下文管理

实现分布在 `crates/context/src/` 与 `crates/runtime/src/{tower,rewind,actor}.rs`：

- **上下文三明治（`sandwich.rs`）**：固定分层拼装系统指令、章节塔记忆、账本笔记、热文件摘要、历史对话与当前预取切片。
- **记忆账本（`ledger_note` + `note_parser.rs`）**：支持从模型输出正文流式提取 `<note>...</note>`（感知代码块围栏，避免误提取代码中的标签），持久化为 `ledger_note`；同时支持在允许的后端剥离历史 `thinking` 块，或要求输出 `rationale`。
- **三级章节塔（`skeletal_tower.rs`）**：当窗口上下文增长时，将早期消息压缩为分层章节卡片（`chapter_card`），控制历史记忆体积并保留关键事实与文件变更索引。
- **热文件工作集（`file_workset`）**：追踪近期读写的文件路径与当前 BLAKE3 修订哈希，供预取与上下文拼装参考。
- **抽骨换窗（`skeletal_handoff` / `claude_in_turn_handoff`）**：当达到上下文阈值或窗口容量预算时，通过 `context.activated` 开启新上下文纪元（`epoch`），携带章节塔与账本摘要重建轻量新窗口；Claude Bridge 还支持回合内工具边界的 `claude_in_turn_handoff`。注：对于 `agy-bridge`，`SquashStrategy::MicroWindowRebuild` 仅做换窗重建，不做窗口内 Rewind-Squash。
- **回退与闪回折叠（`rewind_squash.rs`, `rewind.rs`, `session.revert`）**：
  - **Rewind-Squash**：微事务边界将试错过程折叠为精简摘要（原生轨道直接回退消息数组；Claude Bridge 优先尝试 `resumeSessionAt`，自检失败时自动降级为仅换窗并上报告警）。
  - **会话回退（`session.revert`）**：支持回退到指定消息/检查点，并在文件层执行三向回退（检测文件是否被外部修改，存在冲突时报告而不静默覆盖）。
- **图片与尾部思考清理**：超过 `DEFAULT_IMAGE_TTL_TURNS` 的工具图片自动折叠为占位说明（`fold_expired_images`）；Claude Bridge 支持在 Idle 边界通过 `jsonl_strip.mjs` 对本地转写文件执行尾部思考块剥离（`enable_thinking_tail_strip`）。

---

## 8. 档位、路由、防滑坡与早停

- **四档位模型池（`crates/types/src/tiers.rs`, `crates/cli/src/config.rs`）**：定义 `low` / `med` / `high` / `xhigh` 四个抽象档位，每档配置 `primary` 与可选 `fallback`（`provider_id` + `model_id` + `default_thinking`）。
- **越级与影子会诊（`crates/runtime/src/tier_router.rs`）**：
  - 支持 `Once`（单步）、`Turn`（本回合，Idle 后自动弹回基准档位）与 `Pinned`（持久切换）。
  - 当上下文窗口大于 `SHADOW_CONSULT_WINDOW_THRESHOLD`（4,000 tokens）且发生跨模型或非无损思考切换时，`Turn`/`Once` 越级自动采用 `ShadowConsultAndInject`（影子会诊注入），避免破坏主线长上下文前缀缓存；窗口大于 `PINNED_HANDOFF_WINDOW_THRESHOLD`（15,000 tokens）的破坏性 `Pinned` 切换会请求先执行 `Skeletal Handoff`。
- **自动调档与早停（`crates/providers/src/decision.rs`, `crates/runtime/src/early_stop.rs`）**：
  - 可选接入决策 API（`decision_api` 配置，默认未开启或需配置密钥）对 `auto_tier`（`tier`/`effort` 升降一档）与 `early_stop`（模型疑似中途停步列出待办时是否自动续跑）进行概率评估（fail-closed：仅达到阈值才触发）。
- **防滑坡熔断（`crates/runtime/src/slump_guard.rs`）**：开启 `enable_anti_slump` 且处于 `low` 档时，若 `h.edit`（`STALE_REVISION` / `ANCHOR_MISMATCH`）或 `h.bash`（非零退出码）连续失败达到阈值（默认 2 次），自动安排下一完整回合提档至 `med`（或按 `anti_slump_mode` 触发 `Subagent`/`Borrow` 会诊）。

---

## 9. 子代理（Subagent）

实现位于 `crates/server/src/runtime_bridge/subagent.rs`：

- 可由模型通过 `subagent` 工具（或防滑坡会诊机制）拉起独立子会话执行限定任务（通常禁用嵌套 `subagent`，受控继承工具权限）。
- 流式收集子代理的文本输出、关键工具发现摘要（最多 16 条截断摘录）与 Token 用量。
- 支持超时保护与部分结果回收（`timed_out` / `partial`），仅将精简结果回传主会话，不污染主会话上下文。

---

## 10. 缓存保活与能力降级守卫

- **空闲前缀缓存保活（`crates/runtime/src/cache_keepalive.rs`, `crates/server/src/cache_keepalive.rs`）**：
  - 支持按全局、供应商、精确模型 ID 配置 TTL 与保活间隔（`cache.keepalive.get/set`），并限制最大空闲保活次数（`max_idle_keepalives`、`subagent_max_idle_keepalives`）与最小前缀 Token 阈值（`min_prefix_tokens`，默认 1024）。
  - 内置保护熔断：连续失败次数超限（`max_consecutive_failures`，默认 3）或账户限流百分比超限（`max_rate_limit_percent`，默认 90%）时自动停止保活。
- **缓存失效守卫（`crates/runtime/src/cache_guard.rs`）**：
  - 监测非预期缓存命中率暴跌，若确认某模型通道不支持无损切换（`lossless_thinking_switch`），将能力降级记录持久化并上报告警（`backend.capability_downgraded`）。

---

## 11. 权限、配对与安全隔离

- **工具审批（`crates/server/src/runtime_bridge/permissions.rs`）**：敏感操作触发 `permission.requested` 事件等待用户批复（`once` / `always` / `reject`），默认 300 秒超时自动拒绝；`always` 规则在当前会话内缓存。
- **设备模型与作用域（`DeviceScope`）**：`Read`、`Send`、`Approve`、`Manage`、`Exec` 五种作用域。
- **双入口隔离与配对（`crates/server/src/lib.rs`, `auth.rs`, `lan.rs`）**：
  - **回环入口（`127.0.0.1`）**：本机主密钥 `~/.harness/auth.key`（对应 `local-admin`，拥有全部作用域，受保护不可远程吊销）及 `/auth/local/*` 本机登录通道仅在回环入口生效。
  - **LAN 入口**：仅监听显式允许的 RFC1918 私网 IPv4；监听器最外层注入 `LanIngress` 标记（`Ingress { lan: true }`），不信任任何请求头；主密钥与 `/auth/local/cli` 在 LAN 入口完全禁用。
  - **8 位短配对码**：管理员通过 `device.pair.create` 或启动日志签发 8 位去易混字符短码（40-bit 熵、一次性、120s 有效），远端通过 `/auth/pair/consume` 换取设备令牌与 `HttpOnly` Cookie（400 天滑动续期）。
  - **隧道约束**：任何反向代理或内网穿透隧道**必须**只转发到 LAN 入口，严禁转发到回环入口。

---

## 12. MCP 集成

Minar 同时具备**出站 MCP 宿主**与**入站 Loopback MCP 网关**两种角色：

1. **出站通用 MCP 客户端宿主（`crates/tools/src/mcp.rs`, `crates/server/src/mcp_settings.rs`）**：
   - 基于 stdio JSON-RPC 2.0（协议版本 `2025-06-18`）拉起并管理外部 MCP 服务器（通过 `harness-process` 无窗口启动及 Windows Job Object 清理）。
   - 支持 `mcp.get` / `mcp.set` / `mcp.reconnect` 动态配置与重连，支持 `timeout_secs`（默认 120s）、`allowed_tools` 白名单与 `blocked_tools` 黑名单过滤。
2. **入站 Loopback MCP 服务（`crates/server/src/agy_mcp.rs` + `bridge/mcp/harness-tools.mjs`）**：
   - 为 `claude-bridge` 与 `agy-bridge` 子进程提供受控工具目录与调用通道，通过每次会话独立的随机 `HARNESS_MCP_TOKEN`（`X-Harness-Mcp-Token` 请求头）在回环端口鉴权，复用宿主机 `ToolRunner` 与 `PermissionManager`。

---

## 13. 当前限制与未接线/实验性项说明

以下内容均核实自仓库源码，如实标注现状：

1. **未接线的协议方法（`crates/server/src/rpc/unwired.rs`）**：`RpcMethod` 枚举中定义了但当前注册为 `Route::unsupported`（不会在 `initialize` 中广告）的 19 个方法包括：`input.cancel`、`pin.toggle`、`daemon.list`、`daemon.control`、`auth.login.start`、`auth.login.submit`、`auth.login.cancel`、`auth.status`、`config.get`、`config.set`、`job.list`、`job.get`、`job.cancel`、`artifact.get`、`history.search`、`ledger.get`、`ledger.update`、`workspace.restore.plan`、`workspace.restore.apply`。
2. **默认关闭的实验性开关（`crates/types/src/features.rs`）**：`targeted_verify`、`trace_bundling`、`proof_carrying_patch`、`receipt_facts`、`agy_gateway`、`compact_edit_ack`、`object_object_hint`、`edit_by_string` 默认均为 `false`。
3. **平台支持范围**：进程树清理（Job Object）、无控制台窗口标志、用户级环境变量密钥读取（`catalog.rs`）及 ConPTY 封装（`agy-pty.py`）主要针对 Windows 编写并验证；非 Windows 平台仅保留基础编译分支，未经完整集成验证。
