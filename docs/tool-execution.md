# Tool execution and model-visible outputs

## Batching is not a scheduling guarantee

Group independent lookups in one model response. Aim to fit their combined
results in roughly a tenth of the remaining context, not in a fixed call count.
On the native path the actor still admits tools in order, so steering, stop
conditions and job notifications can take effect between operations. Concurrent
SDK calls still share the session execution slot and the runner's transaction
boundary. In particular, `Promise.all` in a script batches lookups without
another model response, but the runner dispatches host callbacks through one
mutable host. It does **not** promise simultaneous disk reads. Removing either
lock would permit overlapping journals. True parallel read-only scripts require
independent reader state and an ordered join for cancellation and observations.

The stall gate counts a response once, not once per sibling tool. It credits
new file revisions and ranges, new search results, and new successful commands.
The high-context hint uses the current window capacity when available and is
limited to one per known window. No project-level strategy is persisted.

## Output and verification

- A direct classic read with a large numbered body returns a 32 KiB preview,
  `output_truncated`, `next_start`, and the file revision. Continue with
  `start=next_start` without outline mode. A single oversized line can be fetched
  explicitly by setting both `start` and `end` to that line. This is a limit on
  model text, not a cap on file hashing, raw audit capture, or JS `h.read`.
- Short commands can use `return h.sh('git status --short')`. This calls the
  same host as `h.bash`, with the same permissions, status and stream handling.
  For a Unix Bash test pipeline, e.g. `return h.sh('pytest -q | tail -n 20',
  {pipefail:true})`, check the returned status, not text in the log. Leave
  pipefail off for intentional early consumer exits (such as `head`); do not
  request it with Windows shells. Unix daemon lifetime is session-only.
- Targeted pytest uses the host executable. The gateway releases its mutex
  while the child runs but retains workspace write ownership through receipt
  publication. Exact proofs bind test paths, requested source paths and local
  ancestor pytest configuration. They are not full-suite or environment proofs.
- Batch preflight records per-file results. Python and TypeScript syntax checks
  depend on host parser support, and unsupported files are reported as skipped.
  The model sees duplicate diagnostics only once; different diagnostics remain.
