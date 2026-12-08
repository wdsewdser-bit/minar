# Minar

> **English Summary**
> Minar is a local, single-user, self-hosted AI coding assistant built with Rust and SolidJS. It provides a unified JSON-RPC/WebSocket daemon, terminal TUI, CLI, and Web UI supporting native LLM APIs, ChatGPT OAuth, Claude Agent SDK/CLI bridge, and AGY CLI bridge—with isolated `run_code` execution, two-phase BLAKE3 file snapshots, context compaction, and strict loopback/LAN security boundaries.

Minar 是一个面向本机单用户自用的 AI 编程助手。

> **命名说明**：项目对外名称为 **Minar**；仓库内部的 Rust crate 仍沿用 `harness-*` 命名，默认数据目录为 `~/.harness`（可通过 `HARNESS_HOME` 覆盖），编译产物二进制文件为 `harness.exe`（非 Windows 平台为 `harness`）。

## 主要功能一览

- **多前端交互**：内置 Web UI（SolidJS + Vite，支持桌面与移动端配对访问）、终端全屏 TUI（`ratatui`）、交互式对话（`harness chat`）及单次非交互执行（`harness run`）。
- **多后端通道与四档位模型池**：
  - 原生 API 直连：Anthropic Messages、OpenAI Responses、Chat Completions（含 DeepSeek / 兼容接口）、Gemini Native。
  - ChatGPT 订阅通道：OAuth 授权登录 + 系统密钥环（OS Keyring）存储，支持设备码与本地导入。
  - Claude 桥接（`bridge/claude`）：基于 `@anthropic-ai/claude-agent-sdk`（主）与官方 `claude` CLI（备），支持会话续接、`resumeSessionAt` 闪回及尾部思考块剥离。
  - AGY 桥接（`bridge/agy` 与可选 `sidecars/agy-gateway`）：支持官方 `agy` CLI 常驻交互 / 单次模式及本地 Gemini 原生网关 sidecar。
  - 四档抽象模型池（`low` / `med` / `high` / `xhigh`），支持跨档越级（`once` / `turn` / `pinned`）、影子会诊注入、防滑坡自动提档与可选决策 API 自动调档。
- **双模式工具面与安全执行**：
  - 默认 `compact_2` 精简工具面（仅暴露 `run_code` 与 `effort`），也支持切换为 `classic_tools` 传统工具集。
  - `run_code` 在独立 Node.js `vm` 沙箱中执行脚本，通过宿主 `ToolGateway` 访问工作区文件、命令执行、浏览器（CDP）、后台作业与子代理。
  - 两阶段 BLAKE3 文件快照日志（`journal`）与三向文件回退（支持检测外部修改冲突）；批次级双层静默语法预检（`preflight`）。
- **上下文管理与持久事件溯源**：
  - 基于 SQLite（WAL 模式）的单写线程事件与投影存储，内容寻址 `blob` 存储大文件与工具输出。
  - 支持工作区记忆账本（`<note>` 顺手记）、三级章节塔（`skeletal_tower`）、热文件工作集、抽骨换窗（`skeletal_handoff` / `claude_in_turn_handoff`）与微事务闪回折叠（`Rewind-Squash`）。
- **缓存保活与 MCP 集成**：
  - 按供应商/模型配置的空闲前缀缓存保活（`cache_keepalive`），含限流与连续失败熔断保护。
  - 支持通用外部 stdio MCP 客户端宿主，以及向外部 CLI 桥接暴露受控工具的本地 Loopback MCP 网关。

详见 [系统架构与功能说明（ARCHITECTURE.md）](./ARCHITECTURE.md)。

## 环境要求

- **操作系统**：主要面向 Windows 桌面环境设计（包含 Windows Job Object 进程树管理、无控制台窗口拉起及 ConPTY 支持）；其他平台在代码层面保留了条件编译分支，但部分功能未在非 Windows 环境验证。
- **Rust 工具链**：支持 Rust 2021 Edition 的 `rustc` 与 `cargo`。
- **Node.js**：用于构建 Web UI（`web/`）、运行 `run_code` 沙箱（`runners/run-code/`）、`bridge/claude`、`bridge/mcp` 及 `sidecars/agy-gateway`。
- **可选外部依赖**：
  - Python 3（仅当使用 `bridge/agy/agy-pty.py` ConPTY 封装时）。
  - 官方 `claude` CLI / `agy` CLI（若启用对应桥接通道）。
  - 本机 Chromium / Edge 等支持 CDP 的浏览器（若启用 `browser` 工具）。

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

   > **注意**：仓库根目录的 `.cargo/config.toml` 默认设置了 `target-dir = "D:/harness-target"`、`jobs = 6`、`incremental = false` 以控制磁盘占用。若你的环境没有 `D:` 盘或希望使用默认 `target/` 目录，请在构建前修改或移除 `.cargo/config.toml` 中的 `target-dir` 配置，或通过 `CARGO_TARGET_DIR` 环境变量覆盖。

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

要在手机或正式页面试用**已提交**的前端改动，先完整部署一次支持 WebOnly 的版本到受管实例。之后在仓库根目录运行：

```powershell
.\scripts\deploy.ps1 <前端提交> -WebOnly
Invoke-RestMethod http://127.0.0.1:8787/healthz | Select-Object backend_commit,frontend_commit
```

自定义实例传入正常部署时用的 `-Port`、`-HarnessHome`、`-ReleaseRoot`。这只构建 Web UI，不编译 Rust，不重启，也不写完整部署的状态或历史。手机和正式页面可以手动刷新；支持 WebOnly 的页面回到前台时也会检查版本，忙碌时仍只显示提示。用于 WebOnly 的前端提交最好包含此版本检查逻辑；更早的前端仍可打开，但它只认识后端提交，可能持续显示不匹配。

网页覆盖只属于当前 brain；下次完整部署或回滚直接用目标 release 自带的网页。旧 brain 在 `<HarnessHome>/web-only/<Port>/` 下的缓存目录不参与回滚，确认该 brain 已退出后可删除。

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

## 测试命令

- **Rust 工作区测试**：

  ```bash
  cargo test --workspace
  ```

  （注：部分 `*_live` 测试如 `crates/cli/tests/agy_live.rs`、`claude_live.rs` 等依赖本机真实外部 CLI 或凭证。）

- **Web 前端单元测试**：

  ```bash
  cd web && npm test
  ```

- **Node.js 桥接 / 沙箱 / Sidecar 测试**：

  ```bash
  cd bridge/claude && npm test
  node --test runners/run-code/test/*.test.mjs
  node --test bridge/mcp/*.test.mjs bridge/mcp/test/*.test.mjs
  node --test sidecars/agy-gateway/protocol.test.mjs
  ```

## 安全边界

Minar 面向单用户本机运行，服务端在网络入口与鉴权层做了严格隔离（实现见 `crates/server/src/lib.rs`、`crates/server/src/auth.rs` 与 `crates/server/src/lan.rs`）：

1. **回环入口（Loopback Ingress）代表本机信任**：
   - `127.0.0.1` 监听器允许使用本机主密钥（`~/.harness/auth.key`，对应根管理员设备 `local-admin`）以及本机免密跳转接口（`/auth/local/cli`、`/auth/local/browser`、`/auth/local/consume`）。
2. **LAN 入口强制隔离与配对**：
   - 仅当开启 `--lan` 或配置了私网地址时才会额外绑定 RFC1918 私网 IPv4 监听器（拒绝回环与公网 IP）。
   - 服务端通过 axum 监听器最外层注入的 `LanIngress` 扩展标记识别远程入口，**绝不信任任何客户端请求头**。
   - 在 LAN 入口上，本机主密钥与 `/auth/local/cli` 等本机特权通道**永不生效**；远程设备必须通过本机管理员签发的一次性 8 位短配对码（`/auth/pair/consume`，120 秒有效）完成配对并获取设备令牌后方可访问。
3. **内网穿透 / 隧道使用约束**：
   - 若通过内网穿透或反向隧道暴露访问，**隧道只能转发到需要配对的 LAN 入口，严禁直接转发到 `127.0.0.1` 回环入口**，否则远端请求将被误判为本机可信流量而绕过配对隔离。
4. **HTTP 边界防护**：
   - 强制校验精确 `Host` 与 `Origin` 白名单；
   - 拒绝携带 URL 查询参数（Query String）的请求；
   - 设置严格的 `Content-Security-Policy`、`X-Content-Type-Options: nosniff` 与 `Cache-Control: no-store`（带哈希的静态资源除外）。

## 许可证

本项目基于 [MIT License](./LICENSE) 开源。
