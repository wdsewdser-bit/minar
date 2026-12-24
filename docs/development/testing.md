# Testing

This page lists the commands that check a change, and what each one needs. Unless a section says otherwise, the tests need no account, send nothing to a
model and cost nothing.

| Topic | In short |
|---|---|
| [What to run](#what-to-run) | The commands for each part of the code |
| [Rust](#rust) | Checks, single tests, build profiles |
| [Web UI](#web-ui) | Type check, tests, tests in a real browser |
| [Node.js programs and scripts](#nodejs-programs-and-scripts) | Bridges, script runner, gateway, deployment |
| [Tests you start by hand](#tests-you-start-by-hand) | Tests with a real account or a real network |
| [What CI runs](#what-ci-runs) | The jobs on GitHub |

## What to run

Run the commands in the top folder of the repository unless the table names another one.

| You changed | Run |
|---|---|
| Rust code | `cargo fmt --all --check`<br>`cargo clippy --locked --workspace --all-targets`<br>`cargo test --locked --workspace -- --test-threads=2` |
| `web` | In `web`: `npm run typecheck` and `npm test` |
| `bridge` | In `bridge`: `node --test` |
| `runners`, `sidecars` | `node --test runners/run-code/test/runner.test.mjs sidecars/agy-gateway/protocol.test.mjs` |
| `scripts` | `node --test "scripts/*.test.mjs" "scripts/bench/*.test.mjs"` |
| Any JavaScript, TypeScript, CSS or JSON | `npm run lint` |
| Documentation | `node scripts/docs-check.mjs` |

`npm run format` and `cargo fmt --all` format the code. `npm run lint:fix` also repairs what can be repaired automatically.

## Rust

You need Rust 1.91 or later and Node.js 22.18 or later, because some tests start the script runner and the Claude bridge. Install the packages of the
bridge once:

```
npm ci --prefix bridge/claude
```

The whole test run takes several minutes. While you work, run only what you need:

```
cargo test --locked -p harness-store
cargo test --locked -p harness-store name_of_the_test
```

`--test-threads=2` is there because many tests start other programs and wait for them. On a busy computer, more tests at the same time can exceed their
time limits.

| Build profile | Used for |
|---|---|
| `dev`, `test` | Daily work. Without debug information, to save disk space |
| `release` | Archives and deployments |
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
- `test:server` starts a real server. Build it first with `cargo build -p harness-cli`. `HARNESS_TEST_BIN` names another program. Without a server
  program these tests fail.

The other folders of `test` have the names of the folders in `src`. To run a single file: `node --test test/state/recovery.test.ts`.

## Node.js programs and scripts

- `bridge`: run `npm ci --prefix bridge/claude` once. The tests use a local stand-in for the model.
- `scripts`: the tests of the deployment scripts work in temporary folders. They never touch a running server. Most of them need Windows and are skipped
  elsewhere.
- `scripts/bench`: checks the [benchmark tools](benchmarks-tools.md) with small sample data.
- The Go part of the AGY gateway has its own tests: `go test ./...` in `sidecars/agy-gateway/upstream`.

## Tests you start by hand

Some tests need a signed-in account, a second device or a prepared computer. They are marked with `#[ignore = "..."]`, and the text says what they need.
They run only if you ask for them:

```
cargo test --locked -p harness-cli --test hot_deploy_e2e -- --ignored
```

| Test | Needs | Uses up |
|---|---|---|
| `hot_deploy_e2e` in `harness-cli` | Windows, Node.js 24, the packages of `bridge/claude`, Chrome or Edge | Nothing |
| `claude_live` in `harness-cli` | A signed-in Claude Code | Your Claude subscription |
| `agy_live` in `harness-cli` | A signed-in `agy` | Your AGY quota |
| `lan_link` in `harness-cli` | A private network, for one test also a phone | Nothing |
| `test/live_smoke.test.mjs` in `bridge/claude`, with `HARNESS_LIVE_SMOKE=1` | A signed-in Claude Code | Your Claude subscription |

## What CI runs

GitHub runs these jobs for every pull request and for every change on `main`. The file is `.github/workflows/ci.yml`.

| Job | System | What it does |
|---|---|---|
| `web` | Ubuntu | Type check, build, all tests without a server, then the tests in Chrome |
| `rust` | Windows | Tests of the scripts, the script runner and the gateway, `cargo clippy`, all Rust tests |
| `rust-linux` | Ubuntu | `cargo check` for the whole workspace |
| `bridge` | Ubuntu | Tests of the benchmark tools and of the bridges |
