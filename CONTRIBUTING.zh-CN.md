<!-- source: CONTRIBUTING.md 34bcec358271 -->

[English](CONTRIBUTING.md)

# 参与贡献

谢谢你愿意帮忙。报告问题、修复、写测试和改进文档都欢迎。请遵守[行为准则](CODE_OF_CONDUCT.md)（[官方中文版](https://www.contributor-covenant.org/zh-cn/version/2/1/code_of_conduct/)）。

## 报告问题或提建议

请用 [Issues](https://github.com/wdsewdser-bit/minar/issues/new/choose) 里的表单，中英文都可以。安全问题不要写在那里，见[安全](SECURITY.zh-CN.md#报告安全问题)。

贴日志或截图之前，先去掉密钥、令牌、姓名、地址和私人路径。

较大的改动请先开一个 issue，说说你的想法，免得白做。

## 准备环境

需要 Git、Node.js 22.18 或更高版本、Rust 1.91 或更高版本，以及一个 C 编译器。各系统要装的软件包见[支持的系统](docs/zh-CN/platforms.md)。

```bash
git clone https://github.com/wdsewdser-bit/minar.git
cd minar
npm ci                            # JavaScript 的格式和规则
npm ci --prefix web
npm ci --prefix bridge/claude
npm run build --prefix web
cargo build --locked -p harness-cli
```

给你构建的程序单独的主目录和端口，这样不会碰到你真正的会话。Linux 和 macOS：

```bash
HARNESS_HOME=~/minar-dev target/debug/harness serve --port 8790
```

Windows 上用 PowerShell：

```powershell
$env:HARNESS_HOME = "$HOME\minar-dev"
target\debug\harness.exe serve --port 8790
```

[架构](docs/zh-CN/development/architecture.md)说明什么代码在哪里。想马上看到网页界面的改动，见[网页界面](docs/zh-CN/development/testing.md#网页界面)。

## 检查你的改动

[测试](docs/zh-CN/development/testing.md)列出了每部分代码的检查命令。下面这些能覆盖大多数改动：

```bash
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace -- --test-threads=2
npm run lint
npm test --prefix web
node scripts/docs-check.mjs
```

GitHub 会在 Windows、Linux 和 macOS 上为每个 pull request 运行测试。

## 代码

- 名称、注释、日志和错误信息用英文。注释说明为什么这样做，不复述下一行代码。
- 一个文件只管一件事。文件尽量不超过 800 行，函数不超过 150 行。
- 修 bug 时附上测试，没有这个修复它就会失败。测试的名字说明程序的行为。
- 不要改 `crates/store/migrations` 里已经随版本发布的文件：已安装的版本会校验它们。
- 会话运行期间，发给模型的请求开头（指令、工具和工具的顺序）必须一个字节都不变，否则供应商无法复用缓存，每个请求都会更贵。如果有意改动这段文字，请单独提交，并在 pull request 里说明。
- 新增依赖要在 pull request 里说明理由。

## 文档

- 每一页都有英文和中文：`docs/cli.md` 和 `docs/zh-CN/cli.md`，最上层文件夹里是 `README.md` 和 `README.zh-CN.md`。一页只用一种语言。
- 在同一个 pull request 里改两种语言。只写了一种也没关系，说明一下，我们帮忙补另一种。
- 中文页和英文页重新一致以后，运行 `node scripts/docs-check.mjs --stamp`，后面加上中文页的路径。`node scripts/docs-check.mjs` 会检查页面、链接和名称。
- 写下来之前，每一步都试一遍，每个数字都核对。引用网页界面上的文字时，要和界面一字不差。

## 提交和 pull request

- 提交信息用英文，格式遵循[约定式提交](https://www.conventionalcommits.org/zh-hans/v1.0.0/)，例如 `fix: keep the draft when the connection is lost`。
- 一个提交只做一件事。格式化和移动文件单独提交。
- 在 pull request 里说明对用户有什么变化、为什么改，以及你是怎么测试的。
- 绝不要提交密钥、令牌、个人数据、私有地址或你电脑上的路径，测试数据里也不行。

你的贡献以 [MIT 许可证](LICENSE)发布。
