# Minar

> **English Summary**
> Minar is a self-hosted AI coding assistant for one user. A Rust service powers a SolidJS Web UI, a terminal UI and a command-line client, with native model APIs and optional subscription or CLI channels.

Minar 在本机运行；Web、TUI 和 CLI 共用会话、工作区工具与配置，也可在局域网为手机浏览器配对。

> **命名说明**：对外名称为 Minar，内部 Rust crate 沿用 harness 前缀。Windows 二进制为 harness.exe，其他平台为 harness。默认实例主目录是用户主目录下的 .harness，可通过 `HARNESS_HOME` 覆盖。

## 主要功能

- **模型通道**：原生 API 支持 Anthropic Messages、OpenAI Responses、兼容 Chat Completions 和 Gemini Native。ChatGPT/Codex 订阅走 OAuth 直连，支持设备码登录、本地导入、多账号管理和手动切换；开启自动轮换后，额度耗尽时可换到未冷却的账号。
- **ChatGPT Fast**：设置页区分个人、Team 和未知空间。Fast 三档为关（`off`）、仅 Team（`team_only`，默认）、所有账号（`all`）。Fast 表示请求优先服务档，不保证上游采用，也不承诺固定加速倍率。
- **Claude 与 AGY**：Claude 可走默认 Agent SDK，也有功能较少的 Windows 交互 CLI 通道；AGY 支持官方 CLI 单次或常驻交互模式，也可使用本机 Gemini 网关 sidecar。
- **路由与协作**：模型池有 `low`、`med`、`high`、`xhigh` 四档。可选决策 API 自动调档，或仅记录建议而不改手选。Ultra 提供团队协作与看板；会话可用 `enable_subagents` 关闭子代理与团队能力。
- **工作区与长会话**：`run_code` 可组合宿主工具，支持后台作业、MCP 扩展和 `h.apply_patch` 多文件补丁，见[工具执行](docs/tool-execution.md)。账本、章节塔和换窗保留上下文，断线可重放持久事件。
- **会话列表与阅读**：侧栏按最近一条用户消息排序，助手持续输出不会反复把旧会话顶上来。长对话只挂载视口附近和末尾等必要消息，减少滚动和流式更新时的闪烁。
- **回退与撤销**：停止当前回合后，可从用户消息预览并回退对话、文件或两者。仅回退上下文时，在发送下一条消息前可以撤销一次；撤销不会恢复文件。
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
- 按所用通道安装官方 Claude 或 AGY CLI；仅在使用 Windows AGY ConPTY 封装时需要 Python 3。浏览器工具另需支持 CDP 的 Chromium 或 Edge。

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

> Cargo 默认使用工作区的 `target/`。需要自定义位置时设置 `CARGO_TARGET_DIR`；仓库配置仅限制并行任务数并关闭增量编译。

   ```bash
   cargo build --release -p harness-cli
   ```

   开发调试构建可省略 `--release`：

   ```bash
   cargo build -p harness-cli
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

### Windows 部署

`scripts/deploy.ps1` 按提交准备发行版；`-DryRun` 预览计划，`-StageOnly` 只准备发布。普通冷部署会重启服务；`scripts/deploy-busy.mjs` 在同一只读 SQLite 快照里检查父/子回合、运行中的后台作业和待处理的已接纳输入，等待超时则推迟部署。`-Force` 可绕过冷部署的空闲检查。

完整部署带 `-Managed` 可启用 keeper 受管布局。已有受管实例可用 `-Hot` 热切后端，能否切换取决于当下工作能否交接。只换网页时，先完整部署支持该功能的版本，再用 `-WebOnly`；它只构建并替换当前服务提供的网页，不重启后端。下次完整部署或回滚使用目标发行版自带的网页。

```powershell
.\scripts\deploy.ps1 <提交> -DryRun
.\scripts\deploy.ps1 <提交> -Managed
.\scripts\deploy.ps1 <提交> -Hot
.\scripts\deploy.ps1 <前端提交> -WebOnly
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

[查看逐题得分、结果和折算费用](./docs/benchmarks/README.md)。短任务选取 Terminal-Bench 2.0 和 SWE-bench Verified 共 30 题，长任务单列 TinyLedger V6s。表中费用不是账单，未完成项不按失败计。

## 测试命令

[GitHub Actions](.github/workflows/ci.yml) 分三个任务：

- **web（Ubuntu）**：类型检查、构建和离线测试；跳过需要服务端的 `test/e2e.serve.test.ts`，最后用 Chrome 单独跑 `thinking-scroll.test.ts`。
- **rust（Windows）**：运行部署等脚本测试、run-code 沙箱和网关协议测试，再检查工作区全部目标并运行 Rust 工作区离线测试。
- **bridge（Ubuntu）**：先运行 `node --test scripts/bench/*.test.mjs`（此处以仓库根目录为准），再安装 Claude 桥接依赖并运行桥接测试。

- **Rust 工作区测试**：

  ```bash
  cargo test --workspace
  ```

  部分 live 测试需要本机真实 CLI 或凭证，例如 `crates/cli/tests/agy_live.rs`、`crates/cli/tests/claude_live.rs`。

- **Web 前端单元测试**：

  ```bash
  cd web && npm test
  ```

  `npm test` 也会运行需要真实服务端的 `test/e2e.serve.test.ts`：它读取调试构建产物 `$CARGO_TARGET_DIR/debug/harness`（未设置时为仓库下的 `target/debug/harness`，Windows 加 `.exe`），找不到即失败。请先执行 `cargo build -p harness-cli`（不加 `--release`），或用 `HARNESS_TEST_BIN` 指向已构建的 `harness`；只跑离线测试时可排除该文件，并单独运行需要浏览器的滚动测试。

- **Node.js 桥接 / 沙箱 / Sidecar 测试**：

  ```bash
   (cd bridge/claude && npm test)
  node --test runners/run-code/test/*.test.mjs
  node --test bridge/mcp/*.test.mjs bridge/mcp/test/*.test.mjs
  node --test sidecars/agy-gateway/protocol.test.mjs
  ```

## 安全边界

**Minar 面向单人、可信设备和工作区，不是多租户沙箱。** 工具审批和工作区检查用于减少误操作；不能把能在宿主机执行命令的模型视为已被应用权限可靠隔离。项目不靠堆叠应用层限制来承诺这类隔离。需要运行不受信任的模型、工具或项目时，请使用独立系统账户、虚拟机或其他由操作系统强制的隔离。

[完整安全假设与部署建议](./SECURITY.md)。以下是服务端实际执行的网络入口与鉴权边界（实现见 `crates/server/src/lib.rs`、`crates/server/src/auth.rs` 与 `crates/server/src/lan.rs`）：

1. **回环入口（Loopback Ingress）代表本机信任**：
   - `127.0.0.1` 监听器允许使用本机主密钥（`~/.harness/auth.key`，对应根管理员设备 `local-admin`）以及本机免密跳转接口（`/auth/local/cli`、`/auth/local/browser`、`/auth/local/consume`）。
2. **LAN 入口强制隔离与配对**：
   - 仅当开启 `--lan` 或配置了私网地址时才会额外绑定 RFC1918 私网 IPv4 监听器（拒绝回环与公网 IP）。
   - 服务端通过 axum 监听器最外层注入的 `LanIngress` 扩展标记识别远程入口，**绝不信任任何客户端请求头**。
   - 在 LAN 入口上，本机主密钥与 `/auth/local/cli` 等本机特权通道**永不生效**；远程设备必须通过本机管理员签发的一次性 8 位短配对码（`/auth/pair/consume`，120 秒有效）完成配对并获取设备令牌后方可访问。
3. **内网穿透 / 隧道使用约束**：
   - 若通过内网穿透或反向隧道暴露访问，**隧道只能转发到需要配对的 LAN 入口，严禁直接转发到 `127.0.0.1` 回环入口**。回环入口仅用于本机可信流量。
4. **HTTP 边界防护**：
   - 强制校验精确 `Host` 与 `Origin` 白名单；
   - 本机登录和配对由独立路由处理，远端不能通过请求头获得回环权限；
   - 设置严格的 `Content-Security-Policy`、`X-Content-Type-Options: nosniff` 与 `Cache-Control: no-store`（带哈希的静态资源除外）。

## 许可证

本项目基于 [MIT License](./LICENSE) 开源。
