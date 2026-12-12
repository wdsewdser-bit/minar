# Linux: time-limited development services

Use an ordinary session daemon unless the user explicitly wants a service to
outlive Minar. For a *foreground* development server use
`h.daemon_start(id, command, {persist:true})` and stop it with
`h.daemon_stop(id)` from the same session. Do not append `&`, double-fork, use
a daemonizing option or create a new session/process group in that command.
These cases leave the foreground-service contract and are not supported.

This requires a stored session, Linux procfs, and GNU coreutils
`/usr/bin/timeout` (not BusyBox). Unsupported environments fail before starting
the service. The current user owns the processes. A visible timeout supervisor
and its command share a new process group. The returned PID identifies the
supervisor; the receipt reports the expiry time in Unix milliseconds. No boot
entry or user service is installed. Nothing is restarted or re-executed on
handoff or startup. The host may end a user session/container earlier.

- A service survives ordinary Minar shutdown or hot handoff for **at most one
  hour**. GNU timeout terminates the group at that deadline even without Minar.
  An explicit stop or deleting the owning session also ends the service.
- Management is scoped to the data root, session and daemon ID. The registry
  records the kernel boot ID, leader PID, process group/session and process
  start times. Conflicting process identities are not signaled. A second
  launch of a running ID fails instead of replacing it.
- `background-jobs/jobs-linux.json` and the combined stdout/stderr log are
  user-only files. Like the command line, these are plaintext: do not pass
  secrets. `h.daemon_logs(id)` reads the last 128 KiB. This is a **read**
  limit, not a disk quota; use low-volume logging. Stopped logs remain until
  same-ID replacement, session deletion or expiry cleanup. If Minar is
  offline at expiry the next reaper pass removes the receipt and log.
- The ordinary background shell policy still applies only to shell groups.
  The shared per-data-root limit is 64 retained records, including stopped
  service receipts awaiting cleanup.

Offline verification on GNU/Linux (no provider requests):

```sh
cargo test --locked -p harness-tools --lib --test unix_background -- background::unix linux:: redirected_background
cargo test --locked -p harness-server --lib -- background_tests::
```
