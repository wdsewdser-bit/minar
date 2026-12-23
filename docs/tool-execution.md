# Tool execution and model-visible outputs

## Batching is not a scheduling guarantee

Group independent lookups in one model response. Aim to fit their combined
results in roughly a tenth of the remaining context, not in a fixed call count.
On the native path the actor still admits tools in order, so steering, stop
conditions and job notifications can take effect between operations. Concurrent
SDK calls still share the session execution slot and the runner's transaction
boundary. Inside `runners/run-code/`, `runner.mjs` keeps a pre-warmed
`worker_threads` sandbox (`sandbox_worker.mjs` + `sandbox_bootstrap.mjs`) so
timeouts and cancellations can terminate a stuck script immediately and replace
the worker cleanly. In particular, `Promise.all` in a script batches lookups
without another model response, but the runner still dispatches host callbacks
through one mutable host. It does **not** promise simultaneous disk reads.
Removing either lock would permit overlapping journals.

Use one explicit read-only callback for independent workspace text files:

```js
const [config, code] = await h.read_many(['config.toml', {path:'src/main.rs', start:1, end:40}]);
console.log(config.rev_short, code.content);
```

The host checks every requested path and range before opening any file for
reading, then uses the ordinary checked reader on bounded, joined workers.
It returns ordinary read objects in request order. A validation error, read
failure, or cancellation rejects the group; no partial output counts towards
progress. File reads are not a coherent filesystem snapshot: check revisions
before editing. The group is limited to 64 regular files, 8 MiB combined source
size (including unselected ranges), and 1 MiB combined JSON results. The usual
model output cap also applies. For attachments, images, or large files use
individual `h.read` calls. Shell, edits, and other callbacks remain ordered.

The stall gate counts a response once, not once per sibling tool. It credits
new file revisions and ranges, new search results, and new successful commands.
The high-context hint uses the current window capacity when available and is
limited to one per known window. No project-level strategy is persisted.

## Background scripts and patches

On the bridge job interface, set `background: true` on `run_code` to get a job ID immediately. Use `job` with that ID and action `status`, `wait` (includes output), or `cancel` in the same session. Omit `background` to allow promotion after the soft `foreground_wait_ms` budget, which includes queue and permission time. Set it to `false` to require foreground execution. The hard `timeout_ms` bounds execution, not just the wait. A detached script is still subject to cancellation and a lifetime watchdog.

Inside the JavaScript program, pass Codex patch text to `h.apply_patch`:

```js
await h.apply_patch("*** Begin Patch\n*** Add File: note.txt\n+hello\n*** End Patch");
```

Add, update (including move), and delete operations are checked together before writing. The host then applies and journals files individually. A later write failure is not a rollback of earlier writes; inspect the affected files before retrying.

Inside `run_code`, scripts can also call `h.history` (search/inspect session history) and `h.ledger` (read/upsert session ledger notes, respecting read-only session rules).

## Output and verification

- A direct classic read with a large numbered body returns a 32 KiB preview,
  `output_truncated`, `next_start`, and the file revision. Continue with
  `start=next_start` without outline mode. A single oversized line can be fetched
  explicitly by setting both `start` and `end` to that line. This is a limit on
  model text, not a cap on file hashing or raw audit capture.
- In a script, `h.read` leaves out the middle of a file over 32,768 characters and
  sets `output_truncated`; `force: true` returns it whole. `h.write` refuses text
  that still has that gap.
- A direct grep shows up to 2,000 characters of each line, around the hit, and
  32 KiB in all; `omitted_matches` and `hint` say what is missing. In a script,
  `h.grep` returns whole lines.
- Short commands can use `return h.sh('git status --short')`. This calls the
  same host as `h.bash`, with the same permissions, status and stream handling.
  For a Unix Bash test pipeline, e.g. `return h.sh('pytest -q | tail -n 20',
  {pipefail:true})`, check the returned status, not text in the log. Leave
  pipefail off for intentional early consumer exits (such as `head`); do not
  request it with Windows shells. Unix daemon lifetime is session-only.
- A successful `run_code` reaches the model as its log text. The return value and
  anything it must act on (a command that did not succeed, writes, preflight,
  truncation, hints) follow in `[run_code]` lines. Failed runs keep the JSON form.
  Events, the UI and saved history always keep the full JSON.
- In `run_code`, `ok` and the event state describe the JavaScript program, not
  its commands. The optional `receipt` (also in `tool.state.h_summary.receipt`)
  records up to eight `bash` / `verify_targets` steps in host call order, including
  failed attempts and later retries. `h_call` is the one-based host observation
  index; `omitted_steps` counts dropped entries. `output_saved` only marks a
  captured output reference, not a deliverable or a test verdict. Missing
  output or an unknown status is not a failure. `applied_writes` counts tracked
  edits/writes that changed bytes, not distinct files or shell effects.
  `unchanged_writes` counts no-ops. Check `applied_changes` before retrying.
- Targeted pytest uses the host executable. The gateway releases its mutex
  while the child runs but retains workspace write ownership through receipt
  publication. Exact proofs bind test paths, requested source paths and local
  ancestor pytest configuration. They are not full-suite or environment proofs.
- Batch preflight records per-file results and propagates `CancelToken`
  cancellation to child checker processes. Tier 1 runs lightweight syntax
  checks (Python and TypeScript checks depend on host parser support, and
  unsupported files are reported as skipped). When `enable_tier2_preflight` is
  enabled alongside `enable_silent_preflight`, Tier 2 additionally runs
  bounded compiler/typecheck verification (`cargo check`, `tsc --noEmit`).
  The model sees duplicate diagnostics only once; different diagnostics remain.
