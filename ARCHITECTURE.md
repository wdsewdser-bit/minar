# Minar 系统架构与功能说明

> **命名约定**：对外名称为 Minar，Rust crate 沿用 harness 前缀。`HARNESS_HOME` 指定实例主目录；服务默认把数据放在主目录的 data 子目录，认证留在主目录。

---

## 1. 进程与组件总览

默认是单服务进程、多前端与可插拔执行器；Windows 受管部署可在服务进程（brain）之外运行 keeper。

```mermaid
flowchart TB
    subgraph Clients["前端客户端"]
        Web["Web UI (web/, SolidJS)"]
        TUI["TUI / CLI (crates/cli/src/client/)"]
    end

    subgraph Daemon["harness serve 主进程 (crates/cli/src/main.rs)"]
        Server["harness-server (crates/server/)<br/>HTTP + WebSocket JSON-RPC / 自动化 / Loopback MCP"]
        ServerCore["harness-server-core (crates/server-core/)<br/>鉴权 / LAN / 投影 / system.health / HotWriteGate"]
        ServerExport["harness-server-export (crates/server-export/)<br/>断线重放 Dispatcher / 轨迹导出与交付"]
        Runtime["harness-runtime (crates/runtime/)<br/>actor/ · rewind/ · TierRouter · Tower · Gate · Keepalive"]
        Context["harness-context (crates/context/)<br/>纯函数上下文拼装 / 压缩 / 章节塔"]
        Tools["harness-tools (crates/tools/)<br/>ToolGateway / BLAKE3 Journal / Preflight / CDP / MCP Host"]
        Store["harness-store (crates/store/)<br/>SQLite WAL + 8-conn ReadPool / 预暂存 Blob / v35 索引"]
        Providers["harness-providers (crates/providers/)<br/>原生 API / ChatGPT OAuth / Bridge 适配器"]
    end

    subgraph Subprocesses["受控子进程 (Windows Job / harness-process)"]
        RunCode["runners/run-code/runner.mjs<br/>Node.js worker_threads 沙箱"]
        ClaudeBridge["bridge/claude/main.mjs<br/>Claude Agent SDK / CLI"]
        AgyCli["agy CLI"]
        AgyGw["sidecars/agy-gateway/server.mjs<br/>可选本地 Gemini 网关 (含空闲超时)"]
        McpProxy["bridge/mcp/harness-tools.mjs<br/>Loopback MCP 代理"]
        ExtMcp["外部 stdio MCP Servers"]
    end

    Web -->|"HTTP / WS (/rpc)"| Server
    TUI -->|"HTTP / WS (/rpc)"| Server
    Server --> ServerCore
    Server --> ServerExport
    Server --> Runtime
    Runtime --> Context
    Runtime --> Tools
    Runtime --> Providers
    Runtime --> Store
    Server --> Store

    Tools -->|"stdio JSON-RPC"| RunCode
    Tools -->|"stdio JSON-RPC 2.0"| ExtMcp
    Providers -->|"stdio JSON-line"| ClaudeBridge
    Providers -->|"stdio"| AgyCli
    Providers -->|"HTTP SSE (可选)"| AgyGw
    ClaudeBridge -->|"stdio MCP"| McpProxy
    AgyCli -->|"stdio MCP"| McpProxy
    McpProxy -->|"HTTP + X-Harness-Mcp-Token"| Server
```

---

### 1.1 受管部署、开发快速热切与进程交接

`scripts/deploy.ps1` 按提交准备正式发布；`scripts/hot-dev.ps1` 直接从当前工作树执行开发期快速热切（免提交）。冷部署用 `scripts/deploy-busy.mjs` 读取单一 SQLite 快照的忙碌计数；热切由 keeper 协调，不以空闲探测代替运行时交接检查。

- **构建解耦与快速热迭代**：构建提交哈希由 `crates/cli/build.rs` 注入运行时（`crates/server/src/lib.rs` 经 `OnceLock` 读取），切换 commit 不再触发 `harness-server` 全量重编。`.cargo/config.toml` 在 Windows `x86_64-pc-windows-msvc` 启用 `rust-lld`（`lld-link`），`Cargo.toml` 新增 `[profile.hot]`（工作区增量编译 + 依赖 `opt-level = 3`）；`deploy.ps1` / `deploy-web-only.ps1` / `hot-dev.ps1` 按 `package-lock.json` SHA256 在 `<ReleaseRoot>/.deps-cache/` 复用 `node_modules` 并以 NTFS Junction 挂载。
- **进程所有权与可交接边界**：`crates/cli/src/hot_managed.rs` 与 `crates/process/src/keeper.rs` 定义受管布局和跨代进程接口（健康检查直连回环 `127.0.0.1:{port}/healthz`）。keeper 可持有符合交接条件的 Claude 桥接、后台/可提升前台 Bash、服务进程和 Chromium；并非任意调用都能迁移。
- **后台与可提升前台脚本**：显式后台 `run_code` 以及经由 keeper `ProcessBroker` 启动的可提升前台 `bash`/`run_code`（`crates/tools/src/jobs/keeper_bash.rs::keeper_for_promotable_bash`、`is_hot_yieldable_job` 与服务端 `keeper_bash_enabled` 接线）使用 keeper 执行批次；在热切排空期间满足交接条件（如无保护锁且获准运行中）时通过 `hot_update` 提升并转交给新 brain，避免阻塞热切；普通 JavaScript 执行栈不能任意迁移。
- **持久回合**：符合条件的原生 Persistent 回合在可交接边界保存状态，热切成功后由 `deploy.continue` 通知续跑一次，不重放进行中的上游请求。
- **单写者边界**：`crates/cli/src/hot_switch.rs` 中候选服务进程可先绑定和验证，但在收到 GO 前不接纳请求、不迁移数据库、不消费交接后缀。GO 成功发出即移交所有权，之后不能因没有收到确认而自动回切（若 GO 后控制回复不明且 `/healthz` 探测失活，keeper 确认新进程退出后按旧发布冷启恢复）。
- **只换网页**：`scripts/deploy-web-only.ps1` 发布当前服务进程的资源覆盖，不重启后端，不改完整部署历史；健康接口分别返回 `backend_commit` 与 `frontend_commit`。

---

## 2. 各 Crate 与外部组件职责

### 2.1 Rust Workspace（`crates/*`）

| 组件 | 路径 | 核心职责 |
| :--- | :--- | :--- |
| harness-types | `crates/types/src/` | RPC、持久事件、档位与会话特性契约。 |
| harness-process | `crates/process/src/` | 子进程启动与 keeper 接口。 |
| harness-store | `crates/store/src/` | SQLite WAL 单写线程 + 8 连接 `ReadPool`、schema v35 迁移、两阶段预暂存内容寻址 Blob（SIMD `blake3`）、附件与合并计量。 |
| harness-context | `crates/context/src/` | 确定性上下文拼装、活跃窗口前缀不可变保障、三级章节塔、闪回折叠与边界图片 TTL 折叠。 |
| harness-tools | `crates/tools/src/` | 工作区网关、文件锁与删前 CAS、BLAKE3 快照、Tier 1/2 静默预检、后台进程生命周期、CDP 全资源 SSRF/域名防护与加固出站 MCP 宿主。 |
| harness-providers | `crates/providers/src/` | 原生接口与 SSE 解码、ChatGPT OAuth 多账号轮换、CLI/SDK 桥接子模块与决策 API。 |
| harness-runtime | `crates/runtime/src/` | 模块化会话 Actor（`actor/`）、快照回退与压缩（`rewind/`）、上下文窗口与 `call_id` 闭合（`tower.rs`）、档位路由、软闸门、缓存守卫与保活。 |
| harness-server-core | `crates/server-core/src/` | 无 `runtime`/`providers`/`tools` 依赖（可并行编译）；负责错误契约、`HotWriteGate`、设备鉴权（`auth`）、LAN 入口隔离（`lan`）、前端发行版定位（`web_release`）、消息投影（`message_projection`）与主机遥测（`system_health`）。 |
| harness-server-export | `crates/server-export/src/` | 断线重放与时间线分页/压缩（`replay` / `Dispatcher`）、预取结果、离线交接回放与轨迹导出交付模块。 |
| harness-server | `crates/server/src/` | HTTP/WebSocket 装配、工作台/自动化/健康遥测 RPC、运行时桥接、入站 MCP、目录作用域权限和计量（对外重导出 `server-core` / `server-export` 公共 API）。 |
| harness-cli | `crates/cli/src/` | 服务入口、`build.rs` 构建提交注入、配置、受管热切、离线备份核验（`backup verify`）和终端客户端。 |

### 2.2 非 Rust 子系统

- **Web（Minar Studio v2）**（`web/src/`）：SolidJS + TypeScript 前端，按主题分目录：`app/` 组装页面，`features/<主题>/` 放各功能的组件、逻辑与样式，`components/` 是通用控件，`lib/` 是纯工具，`rpc/` 负责连接，`state/` 是会话状态，`styles/` 是共用样式；引用只能从上层指向下层（`app` → `features` → `components`/`rpc`/`state` → `lib`），内置 Obsidian/Charcoal/Ivory 三主题（`components/ThemeSwitcher.tsx`）、6 标签工作台检查器（`features/inspector/`：Diff / Context / Jobs / Agents / Ledger / Automations）、`Ctrl+K` 全局命令面板（`app/CommandPalette.tsx`）、Session Fork、分类重构设置页与实时主机健康遥测。构建产物由服务端提供；开发时可通过 Vite 连接本机服务。
- **脚本执行器**（`runners/run-code/runner.mjs`、`sandbox_worker.mjs`、`sandbox_bootstrap.mjs`）：维护预热的 Node.js `worker_threads` 沙箱，超时或取消时立即 `worker.terminate()` 并替换新 worker；通过 JSON 行调用宿主（含 `h.history`、`h.ledger` 等回调），工作区权限和副作用控制仍由宿主负责。
- **Claude 与 AGY**（`bridge/claude/`、`bridge/agy/`）：桥接的协议和工具能力取决于通道；Claude 详见 [私有 JSON 行协议](./bridge/claude/PROTOCOL.md)。
- **MCP 代理**（`bridge/mcp/harness-tools.mjs`）：把桥接进程的 stdio MCP 调用转到经令牌鉴权的本机 HTTP 入口，并在 stdin EOF / stdout EPIPE 时正确中止在途调用。
- **AGY/Gemini 本地网关**（`sidecars/agy-gateway/`）：可选本机 HTTP SSE 网关，提供可配置空闲流超时（`AGY_GW_IDLE_TIMEOUT_MS`，默认 315s），及时终止卡死上游流。

---

## 3. 一次回合（Turn）的数据流

以下为 `turn.send` 触发一次完整回合的典型路径（核心实现位于 `crates/server/src/runtime_bridge/turns.rs` 与 `crates/runtime/src/actor/`：`handle.rs`、`turn_lifecycle.rs`、`stream_runner.rs`、`turn_finish.rs`、`keepalive.rs`）：

1. **接入与幂等去重**：客户端通过 WebSocket `/rpc` 发送 `turn.send`。`RuntimeService::turn_send` 检查设备权限、会话回退锁（`reject_while_rewinding`）及 `command_dedupe` 幂等表，解析附件（`crates/server/src/attachments.rs`）并校验目标模型是否可用及是否支持视觉输入。
2. **可选前置预取（`enable_prefetch`）**：若未跳过预取且开关开启，`crates/runtime/src/prefetch.rs` 在严格预算（快速通道 300ms，常规总预算 10s；Gemini agent 模式为子代理超时（默认 30s）加 5s 余量，最低 10s，默认共 35s；最多 16 个切片）内执行只读源码切片预取（`prefetch_locate.rs` / `prefetch_precise.rs`），生成 `prefetch.completed` 事件，不修改主路由器状态。
3. **入队与 Actor 调度**：`input.enqueued` 持久化并广播，输入进入会话级 `SessionActorHandle`（`crates/runtime/src/actor/handle.rs`）。若当前已有回合在运行，支持 `queue` 排队或打断/转向（视后端能力而定）。
4. **模型路由与上下文拼装**：
   - `TierRouter`（`crates/runtime/src/tier_router.rs`）根据会话基准档位及本次 `tier_override` / `model_override` / `thinking_override` 解析目标模型与思考强度；若启用 `auto_tier`，可参考决策 API（`crates/providers/src/decision.rs`）建议。
   - `TowerEngine`（`crates/runtime/src/tower.rs`）调用 `harness_context::sandwich::assemble_sandwich`，将系统提示词、三级章节塔摘要、记忆账本（`ledger_note`）、热文件工作集（`file_workset`）、当前窗口消息及预取切片按确定性顺序拼装；活跃窗口保持只追加、前缀字节不可变（不原地改写历史图片块，图片 TTL 折叠仅发生在换窗或压缩边界）。
5. **后端调用与流式输出**：
   - **原生 API / ChatGPT 轨道**：通过 `RequestProvider` 构造 `WireRequest` 并发起 SSE 流式请求，`crates/runtime/src/actor/stream_runner.rs` 驱动多步工具循环（`step.started` -> 模型流式输出 -> 工具执行 -> `step.finished`），并实时刷新活跃回合的提示缓存时间戳与状态。
   - **桥接轨道（Claude / AGY）**：由 `ClaudeBridge` 或 `AgyBridge` 管理有状态会话，模型通过 `bridge/mcp/harness-tools.mjs` 回调宿主 `agy_mcp.rs` 执行工具。
6. **工具执行门禁与副作用审计**：
   - 权限、参数校验和 D4 行为闸门各司其职。闸门上下文量取自当前请求的 `ContextSnapshot`；回合累计的 `PartialUsage` 不能代替快照，没有样本时不更新闸门读数。
   - 文件写/删操作通过 `ToolGateway`（含文件写锁与删前 CAS/符号链接拒绝）与 `journal.rs` 记录两阶段 BLAKE3 快照（`file.change` 事件），批次结束时按需运行 `preflight.rs`（Tier 1 语法预检及可选 Tier 2 编译/类型检查，均支持 `CancelToken` 子进程取消）。
7. **回合收尾与持久化**：
   - 生成 `run.finished`、`usage.recorded`（及可选 `quota.updated`），并通过 `TurnLifecycleHook` 触发已挂载的工作流完成钩子。
   - 正文内 `<note>` 标签由 `note_parser.rs` 抽取写入 `ledger_note`；触发检查点或 `Rewind-Squash` / `Skeletal Handoff` 评估；若开启 `enable_anti_slump` 且 `Low` 档连续触发规定错误，`SlumpGuard` 安排下一回合提档至 `Med`；若开启早停检测（`early_stop.rs`），可对疑似未完成输出自动注入续跑提示。
   - 若 `cache_keepalive` 启用，空闲后调度前缀保活定时任务。

---

## 4. 持久事件与存储

会话列表将用户发言与一般活动分开记录。服务端提供 `last_user_at_ms`，Web 侧栏按它排序和分组，缺失时回退到活动时间。`web/src/features/timeline/renderWindow.ts` 为远离视口的消息保留高度占位，末尾流式内容保持挂载。定位历史消息时先同步挂载目标再滚动；消息操作区和侧栏元信息不再随每个增量整体重建。

`crates/store/src/` 管理持久化。默认数据库位于实例主目录的 data 子目录，可用 `--data-dir` 指定其他位置。生产 data 联接只改变实际落盘位置，不把数据放进发布产物。

- **SQLite WAL 调优、单写线程与 8 连接 ReadPool**：`crates/store/src/writer.rs` 串行处理写事务并维护 8 连接只读连接池（`READ_POOL_SIZE = 8`，`query_only = ON`）。读写连接统一配置 `PRAGMA journal_mode = WAL`、`PRAGMA synchronous = NORMAL`、`PRAGMA cache_size = -64000`（64 MiB）、`PRAGMA temp_store = MEMORY`、`PRAGMA mmap_size = 268435456`（256 MiB）、`PRAGMA busy_timeout = 5000` 与 `PRAGMA foreign_keys = ON`。停机或执行 `TRUNCATE` 检查点前会先关闭全部只读连接，避免 `mmap_size` 占用导致 `-wal`/`-shm` 无法卸载。
- **schema v35 索引迁移**：启动按 `crates/store/migrations/` 顺序演进 schema；`0035_perf_indexes.sql` 补齐会话/回合/文件变更/作业/审批外键索引、全局 `event(type, gseq)` 索引以及 `evidence_handle` 会话级索引，并保持 `event_finalized_msg` 在 SQLite 查询计划器中的优先级。
- **事件、投影与合并计量**：流序号供按游标重放使用；会话、消息、检查点、工具副作用、作业和用量存于相应投影（事件契约见 `crates/types/src/events.rs`）。`crates/store/src/metering.rs` 合并刷新 `RequestMeter::persist` 降低写盘放大，并将上游报告的 `service_tier` 与实际请求的 `requested_service_tier` 分开写入 usage 表的 `native_json` 字段（不能从请求 Fast 推断响应实际采用 Fast）。
- **两阶段预暂存 Blob 与 SIMD `blake3`（`crates/store/src/blobs.rs`）**：工作区全部 crate 移除 `blake3` 的 `pure` 特性以启用硬件 SIMD 加速。超过 `INLINE_BLOB_THRESHOLD`（32 KiB）的大文本、文件快照、`run_code` 输出与图片先在 `BEGIN IMMEDIATE` 事务外通过 `stage_blob_outside_tx` 落盘，再在写事务内轻量执行 `commit_staged_blob_in_tx`，并通过带索引的 `evidence_handle` 提供有界切片只读访问。
- **断线重放与低锁读路径（`crates/server-export/src/replay.rs`、`crates/server-core/src/message_projection.rs`）**：客户端通过 `event.subscribe` 传入 `cursor`（`baseline` 或 `resume` 模式）增量补发并无缝衔接实时流；服务端通过 `ProjectionBatchCache` 消除 O(N²) 重放扫描，在执行 SQLite 读查询前释放 `Dispatcher::state` 锁，并利用按会话水位线的索引扫描优化启动期作业恢复，同时将附件、WebSocket gzip、认证/清理与文件元数据等阻塞 I/O 移出 Tokio 异步工作线程。

---

## 5. 后端通道（Providers & Bridges）

| 通道 | 实现路径 | 协议与机制 | 能力特征 |
| :--- | :--- | :--- | :--- |
| **Anthropic 原生 API** | `crates/providers/src/anthropic.rs` | HTTP SSE（Messages API），支持显式缓存断点与思考块 | `NativeArrayRewind`；断点跟随请求尾部，默认保留历史思考（清除会让缓存从该处起失效） |
| **OpenAI Responses** | `crates/providers/src/responses.rs` | HTTP SSE（Responses API），支持 `reasoning.effort` | `NativeArrayRewind` |
| **Chat Completions** | `crates/providers/src/chat_completions.rs` | HTTP SSE（兼容 OpenAI / DeepSeek / WorkBuddy 等方言） | `NativeArrayRewind` |
| **Gemini Native** | `crates/providers/src/gemini_native.rs` | HTTP SSE（Gemini `generateContent` / `streamGenerateContent`） | `NativeArrayRewind` |
| **ChatGPT/Codex** | `crates/providers/src/chatgpt/` | OAuth 设备码/PKCE 与导入；凭证存系统密钥环，直连 Codex | 多账号、额度冷却与切换 |
| **Claude Bridge** | `crates/providers/src/claude_bridge/`（`mod`/`config`/`protocol`/`process`/`session`/`rewind`/`bridge`）、`bridge/claude/PROTOCOL.md` | stdio JSON 行；默认 SDK，另有 SDK harness 和 Windows 交互 CLI | SDK 可续接、闪回与换窗；交互 CLI 文本通道不具备 SDK 全部能力 |
| **AGY Bridge** | `crates/providers/src/agy_bridge/`（`mod`/`config`/`protocol`/`process`/`bridge`）、`crates/providers/src/agy_resident.rs` | 官方 CLI，常驻（stdio 上的持续 NDJSON）或单次模式 | 换窗重建，不做窗口内闪回折叠；文件/转写轮询与进程派生均经 `spawn_blocking` 脱离异步工作线程 |
| **AGY/Gemini Sidecar** | `crates/providers/src/agy_gateway_sidecar.rs`、`sidecars/agy-gateway/` | 可选本机 HTTP SSE 网关，`agy_gateway` 默认关闭；无锁 `/health` 快速路径 + 可配置空闲流超时（`AGY_GW_IDLE_TIMEOUT_MS`，默认 315s） | 连接本机 AGY，使用 Gemini Native 流格式，避免上游无响应时长期挂起或并发启动互相阻塞 |

`crates/providers/src/chatgpt/session.rs` 管理账户选择与额度冷却。启用轮换时跳过冷却账户；额度失败按已知重置时间（或估计值）冷却，并在满足重试条件时换号重试。Fast 随新账户重新计算：`off` 不请求优先档，`team_only` 仅 Team 请求，`all` 全部请求。请求将 `service_tier` 设为 priority，响应档位另行记录。

---

## 6. 工具面与执行安全

### 6.1 双模式工具面（`crates/types/src/features.rs`）

- **`compact_2`**：以 `run_code` 汇集工作区操作，保留调档、阻塞报告等独立工具，不是固定只有两个工具。
- **`classic_tools`**：顶层直接展开工作区工具。最终工具目录取决于特性、后端及会话角色；`enable_subagents` 为 false 时移除子代理和团队能力。

### 6.2 `run_code` 沙箱与宿主机网关

- **预热 `worker_threads` 执行器**（`runners/run-code/runner.mjs`、`sandbox_worker.mjs`、`sandbox_bootstrap.mjs`）：维持预热工作线程执行脚本并限制输出，超时或取消时立即终止 worker 并重建；文件和进程操作由宿主串行执行。宿主回调（`crates/server/src/runtime_bridge/run_code_host.rs`）除工作区文件/命令外，还提供 `h.history`（会话历史查询）与 `h.ledger`（记忆账本读写）。`h.apply_patch` 在内存中解析并校验整份补丁，随后经网关逐文件写入或删除，并非跨文件原子提交。
- **宿主网关与文件安全**（`crates/tools/src/gateway.rs`、`files.rs`）：统一处理工作区路径、文件保护、修订冲突与并发文件写锁（`file_write_lock`）；文件删除执行删前 CAS 校验并拒绝符号链接及重解析点（`!is_reparse_or_symlink`），`read`/`h.read` 支持 `force`/`fresh` 跳过缓存重读。
- **两阶段 BLAKE3 快照日志（`crates/tools/src/journal.rs`）**：每次写/删操作先记录修改前内容哈希（`before_blob`），完成后记录修改后哈希（`after_blob`）并写入 `file_change` 表，确保可追溯与安全回退。
- **双层静默预检（`crates/tools/src/preflight.rs`）**：全链路支持 `CancelToken` 子进程取消。Tier 1 在写操作批次结束时按语言运行轻量语法检查（如 `rustfmt`、`node --check`，遵循「拿不准就放行（标记 `skipped`）」原则）；开启 `enable_tier2_preflight` 后，Tier 2 进一步运行有界编译/类型检查（如 `cargo check`、`tsc --noEmit`）。
- **软提示与阻塞报告**：`crates/server/src/runtime_bridge/tool_dispatch.rs` 把针对 `run_code` 宏调用的相关软拒绝降为提示，不豁免权限、参数或宿主工具检查。`report_blocker` 需要非空 `summary`，可附 `kind`，用于结束卡住的回合并说明需要人工处理的阻塞。
- **安全拦截**：主会话的 actor 区分普通阻塞与 `report_safety_block` / 上游安全拦截。API 路径丢弃被拦步骤；桥接错误须先切到新窗口，无法换窗或新窗再次被拦即停。重试预算最多三次，后台通知不重置计数。子代理、已取消回合和已有排队输入的回合不自动重试。
- **后台进程**：`crates/tools/src/background.rs` 与 `crates/tools/src/unix_background.rs` 跟踪 shell 退出后仍存活的后代；Unix 用独立进程组，超时或取消时可清理整组。`background_on_session_end` 决定保留、缩短 TTL 或停止；登记的默认 TTL 为一小时。`crates/tools/src/daemon.rs` 支持 `persist: true`，让服务跨会话或服务端关闭保留，直至被停止或到期。

---

## 7. 上下文管理与 KV-Cache 前缀不变式

实现分布在 `crates/context/src/`、`crates/runtime/src/tower.rs` 与 `crates/runtime/src/rewind/`：

- **上下文三明治与活跃窗口前缀不可变（`sandwich.rs`、`tower.rs`）**：固定分层拼装系统指令、章节塔记忆、账本笔记、热文件摘要、历史对话与当前预取切片。**活跃窗口前缀在纪元（epoch）内严格保持只追加、字节不可变**：常规步骤、排队用户输入注入（`StepDispatch`）、`hot_file_upsert` 或 `record_note` 均不原地改写已缓存的系统层、工具定义或早期窗口消息字节；`TowerEngine::hash_features_for_prefix` 与 `ActorCommand::UpdateFeatures` 对非前缀特性字段（换窗阈值、图片 TTL、Tier 2 预检开关）做归一化，确保调节这些设置不会击穿 `EpochPrefixCache` 及上游 100k+ 规模的 KV-cache 前缀。
- **记忆账本（`ledger_note` + `note_parser.rs`）**：支持从模型输出正文流式提取 `<note>...</note>`（感知代码块围栏，避免误提取代码中的标签），持久化为 `ledger_note`；客户端和 `run_code` 也可通过 `ledger.get` / `ledger.update` 与 `h.ledger` 管理账本；同时支持在允许的后端剥离历史 `thinking` 块，或要求输出 `rationale`。
- **三级章节塔（`skeletal_tower.rs`）**：当窗口上下文增长时，将早期消息压缩为分层章节卡片（`chapter_card`），控制历史记忆体积并保留关键事实与文件变更索引。最近的真实用户输入优先于旧 Pin 占用的篇幅；后台通知仍可进入近期流，但不会冒充用户指令。消息 Pin（可通过 `pin.toggle` 切换）按 ID 只投影一次，过长时保留带原文序号的摘录，不改动历史原文。
- **热文件工作集（`file_workset`）**：追踪近期读写的文件路径与当前 BLAKE3 修订哈希，供预取与上下文拼装参考。
- **抽骨换窗、任务保留与 `call_id` 配对闭合（`tower.rs`、`rewind/compaction.rs`）**：
  - 换窗阈值可通过 `HarnessFeatures` 配置（`handoff_soft_remind_percent`、`handoff_force_percent`，`null` 时遵循路由窗口自动比例；`update_model_context` 尊重显式用户配置）。
  - 触发 `skeletal_handoff` 时通过 `context.activated` 开启新上下文纪元（`epoch`），携带章节塔、账本摘要与当前任务保留窗口重建轻量新窗口；`finalize_handoff_retained` 对保留消息执行 `call_id` 不动点闭合，保证 `Block::ToolUse` 与 `Block::ToolResult` 始终成对携带、剥离任何孤立工具块，并确保新窗口绝不以 `Role::Assistant` 或 `Role::Tool` 开头。
  - Claude Bridge 还支持回合内工具边界的 `claude_in_turn_handoff`。注：对于 `agy-bridge`，`SquashStrategy::MicroWindowRebuild` 仅做换窗重建，不做窗口内 Rewind-Squash。
- **回退、闪回折叠与会话分支（`rewind_squash.rs`、`crates/runtime/src/rewind/`、`session.revert`、`session.fork`）**：
  - **模块化回退子系统（`crates/runtime/src/rewind/`）**：拆分为 `types.rs`、`tx_helpers.rs`、`recovery_journal.rs`、`file_restore.rs`、`revert.rs`、`compaction.rs`、`mutations.rs`、`turn_commit.rs`、`replay.rs`。
  - **Rewind-Squash**：微事务边界将试错过程折叠为精简摘要（原生轨道直接回退消息数组；Claude Bridge 优先尝试 `resumeSessionAt`，自检失败时自动降级为仅换窗并上报告警）。
  - **会话回退（`session.revert`）**：支持回退到指定消息/检查点，并在文件层执行三向回退（检测文件是否被外部修改，存在冲突时报告而不静默覆盖）。目标按时间线解析，不局限于当前模型窗口，因此换窗前失败的回合也可选。仅上下文回退可在下次发送前用 `undo: true` 撤销一次；这不是文件恢复操作。
  - **回退预览（`session.revert.preview`）**：用同一回退计划计算器显示上下文变化、文件动作和冲突。不创建会话执行体、不停止作业、不修改上下文或磁盘。文件预览仍需要 `exec` 权限。Web 确认带上已预览的序号和计划指纹；服务端拒绝变更、冲突或未完整显示的计划，最后仍用实际文件 CAS。
  - **会话分支（`session.fork`）**：从当前状态或指定历史检查点派生独立子会话分支，复用源会话上下文快照而不破坏原时间线。
- **图片 TTL 折叠与尾部思考清理**：非 Pin 工具图片保留轮数由 `image_ttl_turns`（默认 3）控制；`fold_expired_images` **严格只在换窗或压缩边界**（`skeletal_handoff`、`skeletal_tower` 压缩、`rewind_squash`）执行，绝不在活跃窗口内原地修改已缓存消息。Claude Bridge 支持在 Idle 边界通过 `jsonl_strip.mjs` 对本地转写文件执行尾部思考块剥离（`enable_thinking_tail_strip`）。

---

## 8. 档位、路由、防滑坡与早停

- **四档位模型池（`crates/types/src/tiers.rs`, `crates/cli/src/config.rs`）**：定义 `low` / `med` / `high` / `xhigh` 四个抽象档位，每档配置 `primary` 与可选 `fallback`（`provider_id` + `model_id` + `default_thinking`）。
- **越级与影子会诊（`crates/runtime/src/tier_router.rs`）**：
  - 支持 `Once`（单步）、`Turn`（本回合，Idle 后自动弹回基准档位）与 `Pinned`（持久切换）。
  - 当上下文窗口大于 `SHADOW_CONSULT_WINDOW_THRESHOLD`（4,000 tokens）且发生跨模型或非无损思考切换时（订阅版 Claude 5.5 代、Fable 5.1 起和 ChatGPT 同模型换档不掉缓存，直接原位切换；ChatGPT 的 `Persistent` 除外），`Turn`/`Once` 越级自动采用 `ShadowConsultAndInject`（影子会诊注入），避免破坏主线长上下文前缀缓存。执行层（`crates/runtime/src/actor/`、`provider_backend.rs`）：越级 API 模型只收到截短的当前任务和最多六条近期消息的文本摘录，不接收完整历史，也不开放工具；成功时把带模型来源的建议追加到主线尾部，由基线模型完成该步，已有前缀不改写。旁路用量复用 `prefetch` 类别，以 `shadow-consult:` 请求键和 `native_json` 的 `shadow_consult`、`consult_model` 标记区分，不进入主线汇总或缓存守卫。旁路失败、超时或 provider 不支持隔离（目前含原生桥接）时记 warning，按原 `InPlace` 路由继续。窗口大于 `PINNED_HANDOFF_WINDOW_THRESHOLD`（15,000 tokens）的破坏性 `Pinned` 切换会请求先执行 `Skeletal Handoff`。
- **自动调档与早停（`crates/providers/src/decision.rs`, `crates/runtime/src/early_stop.rs`）**：
  - `decision_api` 是可选服务；`auto_tier` 按 `auto_tier_mode` 评估改档位或调思考强度，只在允许自动选择并达到门槛时应用。`auto_tier_shadow` 在不应用自动选择时只记录建议，不覆盖手选；它不是上一节的影子会诊。`early_stop` 单独评估疑似提前停步的回复是否应续跑。
- **防滑坡熔断（`crates/runtime/src/slump_guard.rs`）**：开启 `enable_anti_slump` 且处于 `low` 档时，若 `h.edit`（`STALE_REVISION` / `ANCHOR_MISMATCH`）或 `h.bash`（非零退出码）连续失败达到阈值（默认 2 次），自动安排下一完整回合提档至 `med`（或按 `anti_slump_mode` 触发 `Subagent`/`Borrow` 会诊）。

---

## 9. 子代理、Ultra 团队与定时自动化

- **子代理**：`crates/server/src/runtime_bridge/subagent.rs` 创建受控子会话，收集输出、工具摘要与用量；超时可回收部分结果。`enable_subagents` 默认启用；关闭后不暴露子代理和团队工具，并在宿主限制调用，但不关闭普通后台作业。
- **Ultra**：主会话、组长、一次性成员、常驻成员与审核角色可各用不同默认档位。团队卡片、定向通知和成员回执把协作状态送到主线与 Web 看板；常驻成员可在原会话继续。见 `crates/server/src/agy_mcp/team.rs`、`crates/server/src/runtime_bridge/team_receipts.rs`、`web/src/features/subagents/SubagentPanel.tsx`。
- **通用定时自动化引擎**：`crates/server/src/runtime_bridge/automation.rs` 提供 `WorkflowAutomation` 调度器、`ChildRouteOverride`（子代理路由/槽位覆盖）与 `TurnLifecycleHook`（回合完成标记归档与投递钩子），支持 `hourly`、`interval`、`cron` 与 `manual` 触发方式，可按任务设置并发上限、工作区路径、提示词模板及主/子代理模型与思考强度覆盖，经 `automation.list` / `automation.save` / `automation.delete` / `automation.run` 管理。

---

## 10. 缓存保活、实时状态与能力降级守卫

- **活跃回合缓存状态与空闲前缀保活（`crates/runtime/src/actor/keepalive.rs`, `crates/runtime/src/cache_keepalive.rs`, `crates/server/src/cache_keepalive.rs`）**：
  - `publish_cache_status` 与 `usage.get` 持续追踪并联合返回 `turn_running`、`cache_status`（`active_turn` / `warm` / `expired` / `unknown`）、`last_activity_ms`、`ttl_ms`、`remaining_ms` 与 `expires_at_ms`；每次真实模型请求、步骤完成或保活探针均刷新活动时间戳，并在回合进行中抑制陈旧的 pre-turn 过期时间（`ttl_ms <= 0` 按 `unknown` 处理、ChatGPT 默认缓存 TTL 为 3600s），避免回合运行中误报“缓存已过期”。
  - 支持按全局、供应商、精确模型 ID 配置 TTL 与保活间隔（`cache.keepalive.get` / `cache.keepalive.set`），并限制最大空闲保活次数（`max_idle_keepalives`、`subagent_max_idle_keepalives`）与最小前缀 Token 阈值（`min_prefix_tokens`，默认 1024）。
  - 内置保护熔断：连续失败次数超限（`max_consecutive_failures`，默认 3）或账户限流百分比超限（`max_rate_limit_percent`，默认 90%）时自动停止保活。
- **缓存失效守卫（`crates/runtime/src/cache_guard.rs`）**：
  - `FileCapabilityDowngradeStore` 已在 `crates/server/src/runtime_bridge/session_actor.rs` 接线持久化降级记录。守卫只核验声明支持无损思考切换（`lossless_thinking_switch`）的通道；当前内置后端均未声明该能力（`crates/types/src/backend.rs`），正常运行不会触发自动降级和 `backend.capability_downgraded` 告警路径。它与空闲保活是两套机制。

- **Rewind-Squash 离线成本回放**：`cargo test --locked -p harness-runtime --test rewind_tower_contract rewind_squash_cost`。用合成使用量比较同一追加负载下保留热前缀或折叠后的第 1 / 3 / 5 步累计输入成本；读、写、裸输入分开加权。数据缺失时不补零，不把换窗前后不同任务当成同一回放。`context.activated.tokens_freed` 是序列化体积估算，不等于原生实际输入减少，更不是节省金额。
  - 小幅收缩可在短期更贵；大幅收缩即使首步全冷也能摊回。成本估算不替代预检、原生锚点、明确折叠意图或事务封口。原生锚点若早于两份状态不同的摘要，不应只因为任务 ID 相同就删掉旧状态。回放覆盖了写入已落盘时折叠持久化失败、重放与重试仍保留两份摘要的契约；不以成本调整在线折叠策略或默认配置。缓存守卫只在实际折叠成功并替换活跃窗口后清理基线；原生锚点校验失败、持久化失败不会丢弃尚未完成的核验。

---

## 11. 权限、配对与信任边界

这里描述应用实际执行的设备认证、网络入口和操作审批，不等于在宿主上隔离恶意模型或不可信工具。Minar 假设一位可信操作者和由其控制的设备、工作区与运行环境。边界、非目标和部署建议见 [SECURITY.md](./SECURITY.md)。

- **工具审批与目录作用域（`crates/server/src/runtime_bridge/permissions.rs`）**：敏感操作触发 `permission.requested` 事件等待用户批复（`once` / `always` / `reject`），默认 300 秒超时自动拒绝；`permission.reply` 与 `features.set` 采用原子持久化。`always` 规则支持按**目录作用域**或**命令前缀**限定范围（持久化于 `permission_always_rule`），相对路径按工作区解析并对符号链接做规范化校验（拒绝悬空符号链接），热切时序列化并合并恢复。
- **浏览器 CDP 全资源类型域名白名单与 SSRF 防护（`crates/tools/src/browser/cdp.rs`, `mod.rs`, `page.rs`）**：
  - CDP `Fetch.enable` 使用 `urlPattern: "*"` 拦截**全部资源类型**（`Document`、`Script`、`Image`、`XHR`、`Fetch`、`Stylesheet` 等），按每会话域名白名单放行或以 `Fetch.failRequest`（`BlockedByClient`）拒绝。
  - 内置 SSRF 校验阻止回环地址、RFC1918 私网、链路本地、IPv4 映射 IPv6 与云元数据主机（如 `metadata.google.internal`、`metadata.goog`）；域名先解析再判断，任一地址落在上述范围即拒绝（NAT64、6to4 按其中的 IPv4 判断）。本机页面按主机和端口（如 `localhost:5173`）批准后放行。
  - 按会话隔离 `file://` 根目录；排队等待感知 `CancelToken`，CDP 初始化失败时立即中止附加，并对页面截图缓冲设置 LRU 上限。
- **设备模型与作用域（`DeviceScope`）**：`Read`、`Send`、`Approve`、`Manage`、`Exec` 五种作用域；密钥与 CSRF 校验采用常时比较。
- **双入口隔离与配对（`crates/server/src/lib.rs`, `crates/server-core/src/auth.rs`, `crates/server-core/src/lan.rs`）**：
  - **回环入口（`127.0.0.1`）**：本机主密钥 `~/.harness/auth.key`（对应 `local-admin`，拥有全部作用域，受保护不可远程吊销）及 `/auth/local/*` 本机登录通道仅在回环入口生效。
  - **LAN 入口**：仅监听显式允许的 RFC1918 私网 IPv4；监听器最外层注入 `LanIngress` 标记（`Ingress { lan: true }`），不信任任何请求头；主密钥与 `/auth/local/cli` 在 LAN 入口完全禁用。
  - **8 位短配对码**：管理员通过 `device.pair.create` 或启动日志签发 8 位去易混字符短码（40-bit 熵、一次性、120s 有效），远端通过 `/auth/pair/consume` 换取设备令牌与 `HttpOnly` Cookie（400 天滑动续期，附 1 小时写库防抖快速路径）。
  - **隧道约束**：任何反向代理或内网穿透隧道**必须**只转发到 LAN 入口，严禁转发到回环入口。

---

## 12. MCP 集成

Minar 同时具备**出站 MCP 宿主**与**入站 Loopback MCP 网关**两种角色：

1. **出站通用 MCP 客户端宿主（`crates/tools/src/mcp.rs`, `crates/server/src/mcp_settings.rs`）**：
   - 基于 stdio JSON-RPC 2.0（协议版本 `2025-06-18`）拉起并管理外部 MCP 服务器（通过 `harness-process` 无窗口启动及 Windows Job Object 清理）。
   - 支持 `mcp.get` / `mcp.set` / `mcp.reconnect` 动态配置与重连，支持 `timeout_secs`（默认 120s）、`allowed_tools` 白名单与 `blocked_tools` 黑名单过滤。
   - 并发重连/探测串行化，stdin 写入采用非阻塞 `tokio::sync::mpsc` 通道，stdout 单行帧上限 16 MiB，进程退出采用有界回收。
2. **入站 Loopback MCP 服务（`crates/server/src/agy_mcp.rs` + `bridge/mcp/harness-tools.mjs`）**：
   - 为 `claude-bridge` 与 `agy-bridge` 子进程提供受控工具目录与调用通道，通过每次会话独立的随机 `HARNESS_MCP_TOKEN`（`X-Harness-Mcp-Token` 请求头）在回环端口鉴权，复用宿主机 `ToolRunner` 与 `PermissionManager`，对会话注册目录设界并及时清理断开的热调用。

---

## 13. 已接线工作台/扩展 RPC 与支持范围

- **工作台与扩展 RPC**（注册见 `crates/server/src/rpc/registry.rs`、`workbench.rs`、`automation.rs`、`system.rs`）：
  - **工作台协议方法**：`pin.toggle`、`job.list` / `job.get` / `job.cancel`、`daemon.list` / `daemon.control`、`ledger.get` / `ledger.update` 已完整接线并从 `unwired.rs` 移除。
  - **扩展与遥测方法**：`session.fork`、`automation.list` / `automation.save` / `automation.delete` / `automation.run`、`system.health`（`crates/server-core/src/system_health.rs`：返回数据/发布/工作区卷磁盘余量与告警/熔断阈值、SQLite/WAL/SHM 大小、schema v35、读池容量、构建提交与热切就绪状态）。
- **未接线方法**：剩余未接线的 RPC 以 `crates/server/src/rpc/unwired.rs` 和路由注册为准；协议枚举中有名字不等于可用。
- **平台支持**：Linux 无头路径（含 CI `cargo check --locked --workspace`）包括 Unix 进程组和 shell 后台进程登记、清理。Windows PowerShell 部署、受管命名管道、Job Object 和 ConPTY 是平台相关路径，不代表所有桌面通道也可在 Linux 使用。
