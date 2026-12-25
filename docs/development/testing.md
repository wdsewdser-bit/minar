[简体中文](../zh-CN/development/testing.md)

# Testing

This page lists the commands that check a change, and what each one needs. Unless a section says otherwise, the tests need no account, send nothing to a
model and cost nothing.

| Topic | In short |
|---|---|
| [What to run](#what-to-run) | The commands for each part of the code |
| [Rust](#rust) | Checks, single tests, build profiles |
| [Web UI](#web-ui) | Type check, tests, tests in a real browser |
| [Node.js programs and scripts](#nodejs-programs-and-scripts) | Bridges, script runner, gateway, deployment |
| [Tests you start by hand](#tests-you-start-by-hand) | Tests that take long, or need a real account or a real network |
| [What CI runs](#what-ci-runs) | The jobs on GitHub |

## What to run

Run the commands in the top folder of the repository unless the table names another one. The checks for JavaScript need the packages of this folder: run
`npm ci` once.

| You changed | Run |
|---|---|
| Rust code | `cargo fmt --all --check`<br>`cargo clippy --locked --workspace --all-targets -- -D warnings`<br>`cargo test --locked --workspace -- --test-threads=2` |
| `web` | In `web`: `npm run typecheck` and `npm test` |
| `bridge` | `node --test "bridge/**/*.test.mjs"` |
| `runners`, `sidecars` | `node --test "runners/**/*.test.mjs" "sidecars/**/*.test.mjs"` |
| `scripts` | `node --test "scripts/**/*.test.mjs"`, and the files `scripts/test-*.py` with Python 3 |
| Any JavaScript, TypeScript, CSS or JSON | `npm run lint` |
| Documentation | `node scripts/docs-check.mjs` |

`npm run format` and `cargo fmt --all` format the code. `npm run lint:fix` also repairs what can be repaired automatically.

## Rust

You need Rust 1.91 or later. CI uses the version in `.github/actions/rust/action.yml`; another version of Clippy can report other things. You also need
Node.js 22.18 or later, because some tests start the script runner and the Claude bridge. Install the packages of the bridge once:

```
npm ci --prefix bridge/claude
```

The whole test run takes several minutes. While you work, run only what you need:

```
cargo test --locked -p harness-store
cargo test --locked -p harness-store name_of_the_test
cargo test --locked -p harness-store --lib
cargo test --locked -p harness-store --test it
```

The last two commands run only the tests inside `src`, or only those in the folder `tests`. Most crates have a single test program there, with the name
`it`.

`--test-threads=2` is there because many tests start other programs and wait for them. On a busy computer, more tests at the same time can exceed their
time limits.

| Build profile | Used for |
|---|---|
| `dev`, `test` | Daily work. Without debug information, to save disk space |
| `release` | Deployments with `scripts/deploy.ps1` |
| `dist` | The archives of a [release](releasing.md): a smaller and faster program that takes longer to build |
| `hot` | `scripts/hot-dev.ps1`: builds only what changed, with optimised dependencies |

## Web UI

Install the packages once with `npm ci` in `web`. These commands run in the same folder:

| Command | What it does |
|---|---|
| `npm run dev` | Shows the page with live reload and uses the server on this computer. Another server: set `HARNESS_DEV_TARGET`, for example `http://127.0.0.1:8788` |
| `npm run typecheck` | Checks the types |
| `npm run build` | Builds the page into `web/dist` |
| `npm test` | Runs all tests |
| `npm run test:offline` | Runs the tests that need neither a browser nor a server |
| `npm run test:browser` | Runs the tests in a real browser |
| `npm run test:server` | Runs the tests against a real server |

Two groups of tests need more than Node.js:

- `test:browser` opens Chrome, Edge or Chromium and runs the modules in `test/browser` there. It is skipped if no browser is installed.
  `HARNESS_REPLAY_BROWSER` names the program to use. One module alone: `node --test test/browser/name.ts`.
- `test:server` starts a real server. Build it first with `cargo build -p harness-cli`. `HARNESS_TEST_BIN` names another program. Without a server program
  these tests fail.

The other folders of `test` have the names of the folders in `src`. To run a single file: `node --test test/state/recovery.test.ts`.

## Node.js programs and scripts

- `bridge`: run `npm ci --prefix bridge/claude` once. The tests use a local stand-in for the model.
- `scripts`: the tests of the deployment scripts work in temporary folders. They never touch a running server. Most of them need Windows and are skipped
  elsewhere.
- `scripts/bench`: checks the [benchmark tools](benchmarks-tools.md) with small sample data.
- The Go part of the AGY gateway has its own tests: `go test ./...` in `sidecars/agy-gateway/upstream`.

## Tests you start by hand

Some tests take minutes, need a signed-in account, or make the firewall ask. They are marked with `#[ignore = "..."]`, and the text says what they need.
They run only if you ask for them:

```
cargo test --locked -p harness-cli --test it -- --ignored hot_deploy:: --test-threads=2
```

| Test | Needs | Uses up |
|---|---|---|
| `hot_deploy::` in `harness-cli`: a server hands its work over to a new version | Node.js, the packages of `bridge/claude`, for one test Chrome or Edge | Nothing |
| `live::` in `harness-cli` | A signed-in Claude Code, a signed-in `agy`, or a server with the Responses interface | The quota of this account |
| `lan::` in `harness-cli` | A private network; the firewall may ask | Nothing |
| `test/live_smoke.test.mjs` in `bridge/claude`, with `HARNESS_LIVE_SMOKE=1` | A signed-in Claude Code | Your Claude subscription |

## What CI runs

GitHub runs these jobs for every pull request and for every change on `main`. The file is `.github/workflows/ci.yml`.

| Job | System | What it does |
|---|---|---|
| `style` | Ubuntu | `cargo fmt` and `npm run lint` |
| `clippy` | Ubuntu, Windows, macOS | `cargo clippy`; every warning is an error |
| `oldest-rust` | Ubuntu | `cargo check` with the oldest version of Rust that Minar supports |
| `web` | Ubuntu | Type check, build, all tests without a server, then the tests in Chrome |
| `node` | Ubuntu, Windows, macOS | Tests of the bridges, the script runner, the gateway and the scripts |
| `rust` | Ubuntu, Windows, macOS | All Rust tests. On Ubuntu and macOS also the browser tool with a real browser. On Ubuntu also the tests of the hot update, in the local network, and of the web UI with a real server |

On macOS, a failure of `node` or `rust` is shown but does not stop a merge.

A second workflow, `.github/workflows/release.yml`, builds and tries the archives. It runs for pull requests that change the packaging, and for a
[release](releasing.md).
