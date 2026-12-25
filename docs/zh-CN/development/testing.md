<!-- source: docs/development/testing.md 8a0e1abf387f -->

[English](../../development/testing.md)

# 测试

这一页列出检查改动的命令，以及它们各需要什么。除非某一节另有说明，这些测试不需要账号，不向模型发送任何东西，也不花钱。

| 主题 | 一句话 |
|---|---|
| [运行哪些](#运行哪些) | 代码的每个部分对应的命令 |
| [Rust](#rust) | 检查、单个测试、构建配置 |
| [网页界面](#网页界面) | 类型检查、测试、在真实浏览器里的测试 |
| [Node.js 程序和脚本](#nodejs-程序和脚本) | 桥接程序、脚本运行器、网关、部署 |
| [手动启动的测试](#手动启动的测试) | 很花时间，或者需要真实账号、真实网络的测试 |
| [CI 运行什么](#ci-运行什么) | GitHub 上的任务 |

## 运行哪些

除非表里写了别的目录，命令都在仓库的顶层目录运行。JavaScript 的检查需要这个目录的软件包：先运行一次 `npm ci`。

| 你改了 | 运行 |
|---|---|
| Rust 代码 | `cargo fmt --all --check`<br>`cargo clippy --locked --workspace --all-targets -- -D warnings`<br>`cargo test --locked --workspace -- --test-threads=2` |
| `web` | 在 `web` 里：`npm run typecheck` 和 `npm test` |
| `bridge` | `node --test "bridge/**/*.test.mjs"` |
| `runners`、`sidecars` | `node --test "runners/**/*.test.mjs" "sidecars/**/*.test.mjs"` |
| `scripts` | `node --test "scripts/**/*.test.mjs"`，以及用 Python 3 运行 `scripts/test-*.py` 这些文件 |
| 任何 JavaScript、TypeScript、CSS 或 JSON | `npm run lint` |
| 文档 | `node scripts/docs-check.mjs` |

`npm run format` 和 `cargo fmt --all` 会整理代码的格式。`npm run lint:fix` 还会修好能自动修的问题。

## Rust

需要 Rust 1.91 或更高版本。CI 所用的版本写在 `.github/actions/rust/action.yml` 里；换一个版本的 Clippy，报告的问题可能不同。还需要 Node.js 22.18 或更高版本，因为有些测试会启动脚本运行器和 Claude 桥接程序。桥接程序的软件包要安装一次：

```
npm ci --prefix bridge/claude
```

跑完全部测试要好几分钟。开发时只跑需要的：

```
cargo test --locked -p harness-store
cargo test --locked -p harness-store name_of_the_test
cargo test --locked -p harness-store --lib
cargo test --locked -p harness-store --test it
```

最后两条命令，前一条只跑 `src` 里的测试，后一条只跑 `tests` 目录里的。大多数 crate 在那里只有一个测试程序，名叫 `it`。

加上 `--test-threads=2`，是因为很多测试会启动别的程序并等待它们。电脑很忙时，同时跑更多的测试可能会超过它们的时限。

| 构建配置 | 用于 |
|---|---|
| `dev`、`test` | 日常开发。不含调试信息，节省磁盘空间 |
| `release` | 用 `scripts/deploy.ps1` 部署 |
| `dist` | [发布](releasing.md)的安装包：程序更小、更快，但构建更久 |
| `hot` | `scripts/hot-dev.ps1`：只构建改动的部分，依赖项经过优化 |

## 网页界面

在 `web` 里运行一次 `npm ci`，安装软件包。下面的命令也在这个目录里运行：

| 命令 | 作用 |
|---|---|
| `npm run dev` | 显示网页，改动后自动刷新，使用这台电脑上的服务。要用别的服务，设置 `HARNESS_DEV_TARGET`，例如 `http://127.0.0.1:8788` |
| `npm run typecheck` | 检查类型 |
| `npm run build` | 把网页构建到 `web/dist` |
| `npm test` | 运行全部测试 |
| `npm run test:offline` | 运行既不需要浏览器、也不需要服务的测试 |
| `npm run test:browser` | 在真实浏览器里运行测试 |
| `npm run test:server` | 用真实的服务运行测试 |

有两组测试只有 Node.js 还不够：

- `test:browser` 打开 Chrome、Edge 或 Chromium，在里面运行 `test/browser` 的模块。没有装浏览器时会跳过。`HARNESS_REPLAY_BROWSER` 指定要用的程序。只跑一个模块：`node --test test/browser/name.ts`。
- `test:server` 启动真实的服务。先用 `cargo build -p harness-cli` 构建它。`HARNESS_TEST_BIN` 指定另一个程序。没有服务程序时，这些测试会失败。

`test` 里的其他目录，和 `src` 里的目录同名。只跑一个文件：`node --test test/state/recovery.test.ts`。

## Node.js 程序和脚本

- `bridge`：先运行一次 `npm ci --prefix bridge/claude`。测试用本地的替身代替模型。
- `scripts`：部署脚本的测试在临时文件夹里进行，绝不碰正在运行的服务。其中大多数需要 Windows，在其他系统上会跳过。
- `scripts/bench`：用少量样本数据检查[评测工具](benchmarks-tools.md)。
- AGY 网关的 Go 部分有自己的测试：在 `sidecars/agy-gateway/upstream` 里运行 `go test ./...`。

## 手动启动的测试

有些测试要跑几分钟，或者需要已登录的账号，或者会让防火墙弹出询问。它们带有 `#[ignore = "..."]` 标记，里面的文字说明需要什么。只有你指明时，它们才会运行：

```
cargo test --locked -p harness-cli --test it -- --ignored hot_deploy:: --test-threads=2
```

| 测试 | 需要 | 消耗 |
|---|---|---|
| `harness-cli` 里的 `hot_deploy::`：服务把工作交给新版本 | Node.js、`bridge/claude` 的软件包，其中一个测试还需要 Chrome 或 Edge | 无 |
| `harness-cli` 里的 `live::` | 已登录的 Claude Code、已登录的 `agy`，或者一个提供 Responses 接口的服务 | 这个账号的额度 |
| `harness-cli` 里的 `lan::` | 一个私有网络；防火墙可能会询问 | 无 |
| `bridge/claude` 里的 `test/live_smoke.test.mjs`，加上 `HARNESS_LIVE_SMOKE=1` | 已登录的 Claude Code | 你的 Claude 订阅 |

## CI 运行什么

每个 pull request，以及 `main` 上的每次改动，GitHub 都会运行这些任务。文件是 `.github/workflows/ci.yml`。

| 任务 | 系统 | 作用 |
|---|---|---|
| `style` | Ubuntu | `cargo fmt` 和 `npm run lint` |
| `clippy` | Ubuntu、Windows、macOS | `cargo clippy`；每个警告都算错误 |
| `oldest-rust` | Ubuntu | 用 Minar 支持的最旧的 Rust 版本运行 `cargo check` |
| `web` | Ubuntu | 类型检查、构建、所有不需要服务的测试，然后是在 Chrome 里的测试 |
| `node` | Ubuntu、Windows、macOS | 桥接程序、脚本运行器、网关和脚本的测试 |
| `rust` | Ubuntu、Windows、macOS | 全部 Rust 测试。在 Ubuntu 和 macOS 上还有浏览器工具用真实浏览器的测试。在 Ubuntu 上还有热更新的测试、局域网里的测试，以及网页界面用真实服务的测试 |

macOS 上的 `node` 或 `rust` 失败时会显示出来，但不会阻止合并。

另一个工作流 `.github/workflows/release.yml` 构建并试用安装包。pull request 改了打包的部分时会运行它，[发布](releasing.md)时也会。
