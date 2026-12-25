[简体中文](CONTRIBUTING.zh-CN.md)

# Contributing

Thank you for helping. Reports of problems, fixes, tests and better documentation are all welcome. Please follow the [Code of Conduct](CODE_OF_CONDUCT.md).

## Report a problem or suggest something

Use the forms under [Issues](https://github.com/wdsewdser-bit/minar/issues/new/choose), in English or Chinese. A security problem does not belong there:
see [Security](SECURITY.md#report-a-problem).

Before you post a log or a screenshot, remove keys, tokens, names, addresses and private paths.

For a larger change, open an issue first and describe what you have in mind. This saves you work that may not fit.

## Set up

You need Git, Node.js 22.18 or later, Rust 1.91 or later and a C compiler. [Platforms](docs/platforms.md) lists the packages for each system.

```bash
git clone https://github.com/wdsewdser-bit/minar.git
cd minar
npm ci                            # format and rules for JavaScript
npm ci --prefix web
npm ci --prefix bridge/claude
npm run build --prefix web
cargo build --locked -p harness-cli
```

Start your build with a home directory and a port of its own, so that it does not touch your real sessions. On Linux and macOS:

```bash
HARNESS_HOME=~/minar-dev target/debug/harness serve --port 8790
```

On Windows, in PowerShell:

```powershell
$env:HARNESS_HOME = "$HOME\minar-dev"
target\debug\harness.exe serve --port 8790
```

[Architecture](docs/development/architecture.md) shows where to find what. To see changes of the web interface at once, read [Web
UI](docs/development/testing.md#web-ui).

## Check your change

[Testing](docs/development/testing.md) lists the commands for each part of the code. These cover most changes:

```bash
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace -- --test-threads=2
npm run lint
npm test --prefix web
node scripts/docs-check.mjs
```

GitHub runs the tests for every pull request on Windows, Linux and macOS.

## Code

- Names, comments, log lines and error messages are in English. A comment says why something is done, not what the next line does.
- One file, one responsibility. Aim for at most 800 lines in a file and 150 in a function.
- A bug fix comes with a test that fails without it. The name of a test says what the program does.
- Never change a file in `crates/store/migrations` that was part of a release. Installed versions check these files.
- The start of a request to a model (instructions, tools and their order) must stay the same to the last byte while a session runs. Otherwise the provider
  cannot reuse its cache, and every request costs more. If you change this text on purpose, do it in a commit of its own and say so in the pull request.
- A new dependency needs a reason in the pull request.

## Documentation

- Every page exists in English and in Chinese: `docs/cli.md` and `docs/zh-CN/cli.md`, in the top folder `README.md` and `README.zh-CN.md`. A page has one
  language.
- Change both pages in the same pull request. If you write only one of the languages, say so: we help with the other one.
- When the Chinese page fits the English one again, run `node scripts/docs-check.mjs --stamp` with the path of the Chinese page.
  `node scripts/docs-check.mjs` checks pages, links and names.
- Try every step and check every number before you write it down. Quote the labels of the web interface exactly as it shows them.

## Commits and pull requests

- Write commit messages in English in the form of [Conventional Commits](https://www.conventionalcommits.org), for example
  `fix: keep the draft when the connection is lost`.
- One topic per commit. Formatting and moving files go into commits of their own.
- Say in the pull request what changes for the user, why, and how you tested it.
- Never commit keys, tokens, personal data, private addresses or paths of your computer, not even in test data.

Your contribution is published under the [MIT License](LICENSE).
