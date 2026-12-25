<!-- source: docs/development/releasing.md 35aaf53d580b -->

[English](../../development/releasing.md)

# 发布

这一页写给维护者，说明怎样制作和发布 Minar 的一个版本。

| 主题 | 一句话 |
|---|---|
| [版本号](#版本号) | 四个文件里写着版本号 |
| [发布之前](#发布之前) | 更新日志、版本号、pull request |
| [正式发布](#正式发布) | 推送标签，检查草稿，然后发布 |
| [自己构建安装包](#自己构建安装包) | 在自己的电脑上做同样的步骤 |

## 版本号

Minar 遵循[语义化版本](https://semver.org)。版本号写在这些文件里，必须处处相同：

| 文件 | 条目 |
|---|---|
| `Cargo.toml` | `[workspace.package]` 下面的 `version` |
| `package.json`、`web/package.json`、`bridge/claude/package.json` | `version` |

改完之后，在顶层目录运行 `cargo check --workspace`，再在这三个目录里各运行一次 `npm install --package-lock-only`，让锁文件跟着更新。

## 发布之前

1. 如果 `crates/store/migrations` 里有新文件，要在更新日志里写明。这样的版本第一次启动时会改变数据库，之后更早的版本就打不开它，也不能做热更新。绝不要修改已经发布过的迁移。
2. 把改了什么写进 `CHANGELOG.md` 和 `CHANGELOG.zh-CN.md`，放在带版本号的标题下面：`## 1.0.0`。这两段会成为发布说明，缺了它们，工作流就会停下。每个段落、每个条目都写在一行里，因为 GitHub 会照原样显示发布说明里的换行；链接要写完整的地址。
3. 修改版本号，提一个 pull request。
4. 想在打标签之前试一试安装包，就在 GitHub 上手动启动 `Release` 工作流。它为每个系统构建安装包，在全新的电脑上逐个安装并启动，在发布任何东西之前停下。

## 正式发布

1. 合并 pull request，等合并后的提交通过 [CI](testing.md#ci-运行什么)。没有通过 CI 的提交，工作流会拒绝。
2. 给这个提交打标签，并推送标签：

   ```
   git tag v1.0.0
   git push origin v1.0.0
   ```

3. `Release` 工作流为 Windows（x64）、Linux（x64 和 arm64）和 macOS（x64 和 arm64）构建安装包，并逐个试用。然后它建一个发布草稿，里面有安装包、两个安装脚本和校验和（`SHA256SUMS`）。
4. 在 GitHub 上打开草稿，读一遍说明，然后发布。别人看不到草稿，安装脚本也找不到它。
5. 在一台电脑上用[开始使用](../getting-started.md)里的命令安装这个版本，发一条消息试试。

GitHub 还会为每个文件留下记录，证明它是由这个工作流构建的。任何人都可以核对：

```
gh attestation verify <file> --repo wdsewdser-bit/minar
```

如果发布之后发现问题，不要替换已有版本的文件。修好问题，发布下一个补丁版本。

## 自己构建安装包

需要 Rust 和 Node.js。下面以 Linux 为例；在 Windows 上，平台是 `windows-x64`，程序名以 `.exe` 结尾。

```
npm ci --prefix web
npm run build --prefix web
cargo build --locked --profile dist -p harness-cli
node scripts/release/licenses.mjs THIRD-PARTY-LICENSES.txt
node scripts/release/pack.mjs --platform linux-x64 --exe target/dist/harness --licenses THIRD-PARTY-LICENSES.txt --out archive
```

最后一条命令会输出安装包的路径。把它解压到一个空文件夹里试一试。下面的命令用空的主目录和本地的模型替身来启动服务，结束后不留下任何东西：

```
node scripts/release/smoke.mjs <path to the unpacked harness>
```
