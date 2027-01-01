# Minar UI（SolidJS + Kobalte + Tailwind CSS v4 独立 WebUI 主题包）

为 **Minar (`harness`)** 打造的零 WASM、零服务端补丁、零代理直挂的独立 WebUI 替换包。采用 **SolidJS 细粒度信号 + Kobalte 无样式无障碍原语 + Tailwind CSS v4** 构建，直接插入未改动官方 `harness`（已针对官方 `1.0.2` Release 完成隔离冷解压黑盒验通），完整遵守官方严格 CSP（`script-src 'self'`，无内联脚本、无 `unsafe-eval`、无 `wasm-unsafe-eval`），同时零影响同机 `harness` CLI 鉴权。

## 从源码快速构建与运行

环境要求：**Node.js >= 22.18** + **pnpm**。

```bash
# 1. 安装依赖并构建静态主题包 -> ./dist
pnpm install
pnpm run build

# 2. 直连未改动官方 harness 立即体验
harness serve --web-dist ./dist
```

如需持久启用，可在 `~/.harness/config.json` 中写入 `"web_dist"`（或直接运行 `node scripts/install-bundle.mjs`，详见下文）；删除该字段即可一键恢复官方原版 WebUI。

## 核心特性

- **零补丁直插官方 `harness`**：
  - 静态产物 `dist/` 纯 ES/DOM、**0 个 `.wasm`**、**0 条内联 `<script>`**（主题防闪烁脚本外置为 `/theme-init.js`），全量文本静态资产自动生成确定性 `.gz` 预压缩伴生；
  - 兼容 `--web-dist` 与 `~/.harness/config.json` `"web_dist"` 持久配置，单端口自动登录（`/auth/local/browser` + HttpOnly Cookie + CSRF），与同机 `harness` CLI（`/auth/local/cli`）和平共存。
- **10× 级流式渲染与按需拆包**：
  - `SettingsView`、`InspectorPanel` 与 `KaTeX` 均通过动态导入按需加载，不污染首屏 `modulepreload`；
  - 增量流式 Markdown 分块（`createMarkdownPartitioner`，已定稿块零引用抖动）、LRU + 行前缀增量语法高亮、长会话 `O(1)` 尾轮时间线投影与 WebSocket `stream.snapshot` rAF 合帧；
  - 词法级懒加载 KaTeX 公式渲染（仅 20 份 WOFF2 字体，零 `innerHTML`）、统一 `ThinkingFold` 零跳变流式思考与结构化子代理详情视图。
- **双人格视觉系统、多层次自定义主题与全窗口壁纸**：
  - **Claude**（OKLCH 去黄暖石纸感 + Noto Serif 编辑衬线）与 **ChatGPT**（零彩度精密胶囊）双人格、浅/深双外观，全套通过 WCAG 2.1 AA 对比度自动化校验；
  - 6 层自定义配色工作台（含实时 AA 审计、自动修复与 JSON 导入/导出）、CSP 安全本地 IndexedDB 壁纸（默认覆盖全窗口并配侧栏/检查器磨砂玻璃，支持拖拽取景与焦点滑块）及可开关的实时遥测 Statusline HUD。
- **完整 Diff 与检查器体验**：
  - 文件变更以会话权威 `DiffFileSummary[]` 为主列表渲染，即便工具输出被截断或仅含 `file.change` 计数也完整呈现文件条目与增删统计；支持统一/并排视图与检查点回退预览。

## 项目结构导览

```text
src/
├── MinarApp.tsx              # 顶层三栏壳层、快捷键、全窗口壁纸与懒加载路由
├── kernel/                   # SolidJS 细粒度 Store、时间线投影、Diff 解析与遥测派生
├── lib/                      # 增量 Markdown 分块与词法级懒加载 KaTeX 渲染器
├── theme/                    # OKLCH 双人格 Token、自定义主题编译器、IndexedDB 壁纸与语法高亮
├── components/               # 对话流、输入栏、Statusline、检查器（inspector/）与设置（settings/）
├── protocol/                 # 从上游 wdsewdser-bit/minar 同步的纯 TypeScript 协议切片
└── tests/                    # 单元与官方 harness 活体黑盒 E2E 测试
scripts/
├── release-pack.mjs          # 干净树检查、门禁审计与离线包/源码包构建
├── verify-release.mjs        # 隔离冷解压验签、安装/回滚与官方 harness 黑盒验证
├── install-bundle.mjs        # 跨平台无损安装 / 升级 / 回滚 / 便携挂载器
└── sync-protocol.mjs         # 只读同步上游协议切片
```

## 安装与使用（从离线发行包）

运行 `pnpm run release` 后，可在 `release/` 目录获取免 Node 离线包 `minar-ui-v<ver>.zip` / `.tar.gz` 以及纯源码包 `minar-ui-v<ver>-src.zip` / `.tar.gz`。解压离线包后按以下任一方式启用，**全程不修改官方 `harness` 及自带文件**：

### 方式一：一键全局安装（推荐，写入 `~/.harness/config.json`）

```powershell
# Windows PowerShell（自动校验 SHA-256 -> 复制到不可变目录 -> 备份并原子更新 ~/.harness/config.json）
.\install.ps1

# 一键还原官方原版 WebUI（仅移除 "web_dist" 字段，保留其余配置）
.\install.ps1 -Uninstall

# 从备份回滚至上一次 config.json
.\install.ps1 -Rollback
```

```sh
# macOS / Linux
./install.sh
./install.sh --uninstall
./install.sh --rollback
```

### 方式二：便携模式挂载到本地 `minar` 目录（不改动 `~/.harness/config.json`）

如果你本地已有官方预编译目录（如 `.\minar-1.0.2-windows-x64`），希望随目录绿色运行而不写入用户主目录：

```powershell
.\install.ps1 -PortableDir .\path\to\minar-1.0.2-windows-x64
# 随后运行生成的同级启动器（不覆盖官方原生文件）：
.\path\to\minar-1.0.2-windows-x64\start-minar-ui.ps1
```

## 开发、校验与正式打包

```bash
# 本地热更新开发（默认代理 http://127.0.0.1:8787，可用 HARNESS_DEV_TARGET 覆盖）
pnpm run dev

# 静态检查（Biome + tsc --noEmit）
pnpm run lint && pnpm run typecheck

# 55 项纯 Node 单元测试（对比度、自定义主题、词法高亮、公式/Markdown、Diff、内核）
pnpm run test:unit

# 未改动官方 harness 全链路黑盒 E2E（可通过 HARNESS_BIN 指定官方二进制路径）
HARNESS_BIN=/path/to/harness pnpm run test:e2e

# 正式可复现打包（强制干净 Git HEAD -> 全套门禁 -> 制品审计 -> release/*.zip & .tar.gz & -src & SHA256SUMS.txt）
pnpm run release

# 隔离冷解压验包（脱离开发仓验签、安装/卸载/回滚、官方 gzip/CSP 与懒加载实测）
HARNESS_BIN=/path/to/harness pnpm run release:verify
```

## 同步上游协议更新

上游 `wdsewdser-bit/minar` 更新协议后，以只读方式同步纯 TypeScript 切片（不改动上游仓库）：

```bash
node scripts/sync-protocol.mjs /path/to/minar
pnpm run lint && pnpm run typecheck && pnpm run test:unit
```
