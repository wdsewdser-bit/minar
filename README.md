# Minar

> **English Summary**
> Minar is a self-hosted AI coding assistant for one user. A Rust service powers a SolidJS Web UI, a terminal UI and a command-line client, with native model APIs and optional subscription or CLI channels.

Minar 在本机运行；Web、TUI 和 CLI 共用会话、工作区工具与配置，也可在局域网为手机浏览器配对。

> **命名说明**：对外名称为 Minar，内部 Rust crate 沿用 harness 前缀。Windows 二进制为 harness.exe，其他平台为 harness。默认实例主目录是用户主目录下的 .harness，可通过 `HARNESS_HOME` 覆盖。全部开关、`config.json` 字段和环境变量见[配置说明](docs/configuration.md)。

## 主要功能

- **Minar Studio v2 Web UI**：内置三套配色主题——曜石暗（Obsidian）、暖炭暗（Charcoal）与纸白亮（Ivory）；右侧提供 6 标签工作台检查器（**Diff** 文件变更与三向回退预览、**Context** 上下文占比与提示缓存/保活实时状态、**Jobs** 后台作业与守护进程控制、**Agents** 子代理与团队看板、**Ledger** 记忆账本与消息 Pin 管理、**Automations** 定时自动化任务）；支持 `Ctrl+K` 全局命令面板（搜索命令、切换会话、检查器视图、Fork 分支与切主题）、会话分支派生（Session Fork），以及按分类重构并附带主机健康遥测（磁盘空间、SQLite/WAL 大小与热切就绪状态）的设置页。
- **定时自动化任务**：支持通用工作流自动化，按每小时（`hourly`）、固定间隔（`interval`）、`cron` 表达式或手动（`manual`）触发；可按任务配置并发上限、工作区目录、提示词模板、完成标记，以及主会话和子代理的模型/思考强度覆盖，并在检查器与设置页统一管理或即时运行。
- **模型通道**：原生 API 支持 Anthropic Messages、OpenAI Responses、兼容 Chat Completions 和 Gemini Native。ChatGPT/Codex 订阅走 OAuth 直连，支持设备码登录、本地导入、多账号管理和手动切换；开启自动轮换后，额度耗尽时可换到未冷却的账号。
- **ChatGPT Fast**：设置页区分个人、Team 和未知空间。Fast 三档为关（`off`）、仅 Team（`team_only`，默认）、所有账号（`all`）。Fast 表示请求优先服务档，不保证上游采用，也不承诺固定加速倍率。
- **Claude 与 AGY**：Claude 可走默认 Agent SDK，也有功能较少的 Windows 交互 CLI 通道；AGY 支持官方 CLI 单次或常驻交互模式，也可使用带空闲流超时保护的本机 Gemini 网关 sidecar。
- **路由与协作**：模型池有 `low`、`med`、`high`、`xhigh` 四档。可选决策 API 自动调档，或仅记录建议而不改手选。Ultra 提供团队协作与看板；会话可用 `enable_subagents` 关闭子代理与团队能力。
- **工作区与长会话**：`run_code` 运行在预热 `worker_threads` 沙箱中，可组合宿主工具（含 `h.apply_patch` 多文件补丁、`h.read_many`、`h.history`、`h.ledger`、后台作业、MCP 扩展与可选 Tier 2 编译/类型预检），见[工具执行](docs/tool-execution.md)。账本、三级章节塔与可配置换窗阈值保留上下文，活跃窗口保持前缀字节不可变（图片 TTL 折叠仅在换窗/压缩边界执行），断线可基于 SQLite WAL 增量重放持久事件。
- **会话列表与阅读**：侧栏按最近一条用户消息排序，助手持续输出不会反复把旧会话顶上来。长对话只挂载视口附近和末尾等必要消息，减少滚动和流式更新时的闪烁。
- **回退、撤销与分支**：停止当前回合后，可从用户消息预览并回退对话、文件或两者；仅回退上下文时，在发送下一条消息前可以撤销一次（撤销不会恢复文件）。也可以从当前或历史检查点执行 Session Fork，派生独立会话分支继续探索。
- **安全拦截提示**：主会话遇到明确的上游安全拦截时会提示并有限重试。桥接重试需要先换窗；无法换窗或换窗后仍被拦截时停止。
- **原生持久模式**：满足模型和额度条件的 ChatGPT 账号可选择[∞ 持久](docs/native-chatgpt-persistent.md)，与外部 Codex 伴随进程不同。
- **会话任务约束**：从 Web 输入框下方打开「任务约束」。具有管理和发送权限的设备可以在会话空闲时确认一条最多 1,200 UTF-8 字节的约束，查看确认来源，或替换、停用。约束随会话换窗保留，只用于实际的原生 API 主模型请求，不用于订阅、桥接、子代理或后台保活，且不授予任何工具权限。

详见 [系统架构](./ARCHITECTURE.md) 和 [Claude 桥接协议](./bridge/claude/PROTOCOL.md)。

Ultra 卡片可选择严格 pytest 验收。普通 `named_test` 的 Bash 验收及判断型卡片保持不变；需要严格验收时，负责人可为允许执行的非组长后台卡片指定：

```json
{"kind":"named_test","cwd":".","exact_pytest":{"targets":["tests/test_example.py::test_expected"],"proof_paths":["src/example.py"]}}
```

宿主冻结指定测试文件，要求全部精确用例通过，并在结算前重新校验源码、指定配置和测试文件回执。跳过、找不到用例、超时、文件变更或过程失败不算通过，不接受命令退出码或模型文字代替。使用受信的工作区与默认 `pytest`；范围仅限指定文件及测试，不等于完整回归或对测试环境的安全隔离。

## 环境要求

- Rust（工作区使用 Rust 2021）、Node.js 与 npm。Windows 部署的忙碌探测需要 Node.js 24+ 内置 SQLite。
- Linux 提供无头运行和 Unix 进程组管理；Windows PowerShell 部署、Job Object 与 ConPTY 不属于通用 Linux 路径。
- 按所用通道安装官方 Claude 或 AGY CLI；仅在使用 Claude 交互 CLI 通道（Windows ConPTY 封装）时需要 Python 3。浏览器工具另需支持 CDP 的 Chromium 或 Edge。

## 安装与构建

1. **构建前端静态资源（Web UI）**

   ```bash
   cd web
   npm ci
   npm run build
   cd ..
   ```

2. **安装 Claude 桥接依赖（若使用 Claude 桥接）**

   ```bash
   cd bridge/claude
   npm ci
   cd ../..
   ```

3. **构建 Rust 二进制（`harness` / `harness.exe`）**

> Cargo 默认使用工作区的 `target/`，自定义位置可设置 `CARGO_TARGET_DIR`。仓库 `.cargo/config.toml` 配置并行编译（`jobs = 12`）并在 Windows `x86_64-pc-windows-msvc` 上启用内置 `rust-lld`（`lld-link`）；`Cargo.toml` 为常规 `dev`/`test`/`release` 关闭调试信息与增量编译以控制磁盘占用，同时提供用于快速热迭代的 `[profile.hot]`（工作区增量编译 + 第三方依赖 `opt-level = 3`）。

   ```bash
   cargo build --release -p harness-cli
   ```

   开发调试构建可省略 `--release`，或使用快速热迭代配置 `--profile hot`：

   ```bash
   cargo build -p harness-cli
   cargo build --profile hot -p harness-cli --bin harness
   ```

## 启动方式

### 1. 启动后台服务（`harness serve`）

默认仅监听本机回环地址 `127.0.0.1:8787`（可通过 `HARNESS_PORT` 或 `--port` 修改），启动后会自动尝试在默认浏览器中打开本机登录入口：

```bash
harness serve
```

常用参数：

```bash
harness serve --port 8787 --data-dir <数据目录> --auth-dir <认证目录> --web-dist <web/dist路径> --no-open
```

如需在局域网（如手机浏览器）配对访问，需显式开启 `--lan` 或指定 RFC1918 私网 IPv4 地址：

```bash
harness serve --lan
# 或显式指定私网地址并保存到 config.json：
harness serve --lan-address 192.0.2.10 --save-lan
```

> 请将示例中的 `192.0.2.10` 替换为你本机实际的 RFC1918 私网 IPv4 地址（如 `192.168.x.x` / `10.x.x.x`）。公网 IP 会被服务端直接拒绝。

改前端时实时看效果：服务运行着的情况下起开发服务器，用本机浏览器打开 `http://localhost:5173`，保存即生效，不需要构建或部署。它连的是正在运行的服务和真实会话；要连别的实例，设环境变量 `HARNESS_DEV_TARGET`。只供本机访问。

```bash
cd web
npm run dev
```

仅官方 OpenAI Responses API 可手动开启[稳定开发者前缀实验](./docs/responses-stable-prefix.md)，默认关闭；不影响 ChatGPT OAuth 和兼容中转。

### Windows 部署与开发快速热切

`scripts/deploy.ps1` 按提交准备发行版；`-DryRun` 预览计划，`-StageOnly` 只准备发布。普通冷部署会重启服务；`scripts/deploy-busy.mjs` 在同一只读 SQLite 快照里检查父/子回合、运行中的后台作业和待处理的已接纳输入，等待超时则推迟部署。`-Force` 可绕过冷部署的空闲检查。

完整部署带 `-Managed` 可启用 keeper 受管布局。已有受管实例可用 `-Hot` 热切后端，能否切换取决于当下工作能否交接。只换网页时，先完整部署支持该功能的版本，再用 `-WebOnly`；它只构建并替换当前服务提供的网页，不重启后端。下次完整部署或回滚使用目标发行版自带的网页。`deploy.ps1` 与 `deploy-web-only.ps1` 按 `package-lock.json` 的 SHA256 在 `<ReleaseRoot>/.deps-cache/` 下缓存 `web/node_modules` 与 `bridge/claude/node_modules` 并通过 NTFS Junction（`mklink /J`）挂载，同时缓存未变更的 `web/dist`，避免每次部署重复执行 `npm ci`。

**开发快速热切（`scripts/hot-dev.ps1`）**：面向本机已有受管实例的秒级开发迭代，直接从当前工作树构建，**无需先提交 Git commit**。脚本以 `--profile hot` 配合 `lld-link` 增量编译（构建提交哈希已解耦至 `crates/cli/build.rs`，不再因切换 commit 重编整个 `harness-server`，单文件改动重编并链接通常在 10 秒以内），将 `bridge`、`runners`、`scripts`、`web/dist` 通过 NTFS Junction 装配到精简发布目录并标记 `<short>-dev-<timestamp>`，随后触发 keeper 热切并运行轻量 `/healthz` + RPC `initialize` 冒烟（默认跳过耗时较长的 Claude 目录自检，需要时传 `-RequireClaudeReady`）。

```powershell
# 正式按提交部署
.\scripts\deploy.ps1 <提交> -DryRun
.\scripts\deploy.ps1 <提交> -Managed
.\scripts\deploy.ps1 <提交> -Hot
.\scripts\deploy.ps1 <前端提交> -WebOnly

# 开发期免提交快速热切（已有受管实例）
.\scripts\hot-dev.ps1 -DryRun
.\scripts\hot-dev.ps1
.\scripts\hot-dev.ps1 -BuildWeb

Invoke-RestMethod http://127.0.0.1:8787/healthz | Select-Object backend_commit,frontend_commit
```

自定义实例请统一指定 `-Port` 和 `-HarnessHome`（默认 `~/.harness`）；数据库与内容在实例目录的 `data/` 下。目录参数优先于环境变量。跨工作树共享目录时建议使用绝对路径，并在部署及维护进程中设置相同的变量：

| 环境变量 | 默认目录 | 用途与参数 |
| --- | --- | --- |
| `HARNESS_RELEASE_ROOT` | 实例下的 `releases/` | 部署 `-ReleaseRoot`；磁盘检查 `-ReleasesDir` |
| `HARNESS_DEPLOY_BACKUP_ROOT` | 实例下的 `backups/` | 冷部署迁移前的数据库快照；不是完整实例备份 |
| `CARGO_TARGET_DIR` | 仓库 `target/`；部署脚本另用发布根下的 `.cargo-target/` | 构建与 Web 服务端测试；部署、验收、磁盘检查可传 `-TargetDir` |
| `HARNESS_TMP_ROOT` | 实例下的 `tmp/` | 磁盘检查 `-TmpDir`；仅限可丢弃数据，`-Clean` 会清空其内容 |
| `HARNESS_RUNS_ROOT` | 实例下的 `runs/` | 磁盘检查 `-RunsDir`，统计大小 |

`scripts/disk-check.ps1` 报告目标构建目录所在卷的剩余空间。清理前先用 `-Clean -WhatIf` 查看计划。热切不执行迁移；需要升级数据库时见[冷部署与恢复](docs/deploy-recovery.md)。

### 2. CLI 与 TUI 客户端

客户端默认连接 `--url` > `HARNESS_URL` > `http://127.0.0.1:8787`。若本机服务未启动且目标为本机地址，客户端默认会自动拉起 `harness serve`（可通过 `--no-autostart` 关闭）。

```bash
# 启动全屏 TUI（默认子命令）
harness
harness tui --session <SESSION_ID>
harness tui --new --cwd <工作区路径>

# 终端流式对话
harness chat --new --cwd <工作区路径>

# 单次非交互执行
harness run "检查当前工作区的测试失败原因" --json

# 会话与配置管理
harness sessions
harness session create --cwd <工作区路径> --title "示例会话"
harness session get <SESSION_ID>
harness session set <SESSION_ID> --tier med --effort medium

# ChatGPT OAuth 登录与状态
harness chatgpt login
harness chatgpt status
```

### 3. 离线核验单会话备份

只对**已经生成且不再写入的独立快照**运行，数据库旁边保留快照自己的 `blobs/`。不要传运行中的数据库，也不要复制认证密钥或配置。核验不会连接服务、启动模型、迁移数据库、执行工具或恢复文件。

```powershell
harness backup verify --snapshot-db "<快照目录>/data/database.sqlite" --session-id "<SESSION_ID>"
```

命令只输出汇总 JSON。它检查所选会话的逻辑事件连续性、关联 Blob 的长度和 BLAKE3，并用启动恢复逻辑重建上下文、核对检查点与当前窗口。结果不包含消息、路径、哈希或会话标识。

- `verified`（退出码 0）：上述检查通过，不代表其他会话、原生 SDK 状态或工作区文件可恢复。
- `partial`（退出码 1）：缺件、内容已清理、校验失败、缺少检查点、结构版本不匹配或超过预算。不要据此覆盖现有数据。
- `unreadable`（退出码 1）：无法安全打开快照或读取会话，例如存在 WAL、SHM 或日志边文件。参数错误退出码为 2。

单次上限：25 万个逻辑事件、4,096 个检查点、131,072 个引用；事件合计 256 MiB（单条 2 MiB，上下文事件 64 MiB），Blob 合计 512 MiB（单个 16 MiB，按重放次数计算的消息与上下文 128 MiB）。超限只报告 `partial`，不绕过校验。

## 仓库目录

| 路径 | 内容 |
| --- | --- |
| `crates/` | Rust 服务、终端客户端、运行时、存储、工具和模型适配器 |
| `web/src/` | SolidJS Web UI |
| `bridge/claude/`、`bridge/agy/`、`bridge/mcp/` | CLI/SDK 桥接和本机 MCP 代理 |
| `runners/run-code/` | Node.js 工具脚本执行器 |
| `sidecars/agy-gateway/` | 可选 AGY/Gemini 本机网关 |
| `scripts/` | 部署、冒烟与维护脚本 |

## 评测结果

**长任务**（TinyLedger V6s，Claude Opus 5.6，每组 3 轮，全部满分）：

| | 平均折算费用 | 三轮范围 |
| --- | ---: | ---: |
| Claude Code | $16.38 | $15.36–17.08 |
| Minar | **$14.23** | $14.14–14.38 |

Minar 低约 13%。另一套长任务（77 张工单，每组 3 轮）里 Minar 新版便宜约 13%（$15.56 对 $17.96），但得分略低（原始分 0.977 对 0.988）；换成 Sonnet 5.6 只便宜约 5%（$7.94 对 $8.40），得分持平。省钱主要是因为换窗不用再请模型写总结，几步操作能合成一次，重复读取的旧上下文也更少。

**短任务**（Terminal-Bench 2.0 和 SWE-bench Verified 共 30 题）：通过数接近，看不出稳定更省。

费用按统一单价折算，不是账单。两套长任务都是自建题，不能推广到所有任务。[题库介绍、测试方法、逐轮数据和省钱原理](./docs/benchmarks/README.md)。

## 测试命令

[GitHub Actions](.github/workflows/ci.yml) 分四个任务：

- **web（Ubuntu）**：类型检查、构建和全部离线测试（零挂起，跳过需要服务端的 `test/e2e.serve.test.ts`），最后用 Chrome 单独运行 `thinking-scroll.test.ts`。
- **rust（Windows）**：运行部署与热切脚本测试（含 `scripts/hot-dev.test.mjs`）、`run-code` 沙箱和网关协议测试，再检查工作区全部目标并运行 Rust 工作区离线测试。
- **rust-linux（Ubuntu）**：执行 Linux 无头工作区编译检查（`cargo check --locked --workspace`）。
- **bridge（Ubuntu）**：先运行 `node --test scripts/bench/*.test.mjs`（以仓库根目录为准），再安装 Claude 桥接依赖并运行桥接测试。

- **Rust 工作区检查与测试**：

  ```bash
  cargo check --locked --workspace
  cargo test --locked --workspace -- --test-threads=2
  ```

  Linux 无头环境可用 `cargo check --locked --workspace` 验证全工作区编译；部分 live 测试需要本机真实 CLI 或凭证，例如 `crates/cli/tests/agy_live.rs`、`crates/cli/tests/claude_live.rs`。

- **Web 前端类型检查与单元测试（零挂起）**：

  ```bash
  cd web && npm run typecheck && npm run build
  cd web && npm test
  ```

  离线 `web/test/*.test.ts` 测试可无挂起直接通过。`npm test` 也会运行需要真实服务端的 `test/e2e.serve.test.ts`：它读取调试构建产物 `$CARGO_TARGET_DIR/debug/harness`（未设置时为仓库下的 `target/debug/harness`，Windows 加 `.exe`），找不到即失败。请先执行 `cargo build -p harness-cli`（不加 `--release`），或用 `HARNESS_TEST_BIN` 指向已构建的 `harness`；只跑离线测试时可排除 `test/e2e.serve.test.ts` 与 `test/thinking-scroll.test.ts`，再单独运行需要 Chrome 的 `node --test test/thinking-scroll.test.ts`。

- **Node.js 脚本 / 桥接 / 沙箱 / Sidecar 测试**：

  ```bash
  node --test scripts/*.test.mjs
  (cd bridge/claude && npm test)
  node --test runners/run-code/test/*.test.mjs
  node --test bridge/mcp/*.test.mjs bridge/mcp/test/*.test.mjs
  node --test sidecars/agy-gateway/protocol.test.mjs
  ```

- **单会话快照离线核验**：见上文「离线核验单会话备份」中的 `harness backup verify --snapshot-db "<快照目录>/data/database.sqlite" --session-id "<SESSION_ID>"`。

## 安全边界

**Minar 面向单人、可信设备和工作区，不是多租户沙箱。** 工具审批和工作区检查用于减少误操作；不能把能在宿主机执行命令的模型视为已被应用权限可靠隔离。项目不靠堆叠应用层限制来承诺这类隔离。需要运行不受信任的模型、工具或项目时，请使用独立系统账户、虚拟机或其他由操作系统强制的隔离。

[完整安全假设与部署建议](./SECURITY.md)。以下是服务端实际执行的网络入口与鉴权边界（实现见 `crates/server/src/lib.rs`、`crates/server-core/src/auth.rs` 与 `crates/server-core/src/lan.rs`）：

1. **回环入口（Loopback Ingress）代表本机信任**：
   - `127.0.0.1` 监听器允许使用本机主密钥（`~/.harness/auth.key`，对应根管理员设备 `local-admin`）以及本机免密跳转接口（`/auth/local/cli`、`/auth/local/browser`、`/auth/local/consume`）。
2. **LAN 入口强制隔离与配对**：
   - 仅当开启 `--lan` 或配置了私网地址时才会额外绑定 RFC1918 私网 IPv4 监听器（拒绝回环与公网 IP）。
   - 服务端通过 axum 监听器最外层注入的 `LanIngress` 扩展标记识别远程入口，**绝不信任任何客户端请求头**。
   - 在 LAN 入口上，本机主密钥与 `/auth/local/cli` 等本机特权通道**永不生效**；远程设备必须通过本机管理员签发的一次性 8 位短配对码（`/auth/pair/consume`，120 秒有效）完成配对并获取设备令牌后方可访问。
3. **内网穿透 / 隧道使用约束**：
   - 若通过内网穿透或反向隧道暴露访问，**隧道只能转发到需要配对的 LAN 入口，严禁直接转发到 `127.0.0.1` 回环入口**。回环入口仅用于本机可信流量。
4. **HTTP、浏览器与工具边界防护**：
   - 强制校验精确 `Host` 与 `Origin` 白名单，并对密钥/CSRF 令牌执行常时比较；
   - 本机登录和配对由独立路由处理，远端不能通过请求头获得回环权限；
   - 设置严格的 `Content-Security-Policy`、`X-Content-Type-Options: nosniff` 与 `Cache-Control: no-store`（带哈希的静态资源除外）；
   - 浏览器 CDP 工具拦截全部资源类型以强制每会话域名白名单、阻止私网/回环/云元数据 SSRF 并隔离每会话 `file://` 根目录；工具 `always` 审批支持规范化目录作用域与命令前缀约束。

## 许可证

本项目基于 [MIT License](./LICENSE) 开源。
