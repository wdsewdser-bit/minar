// h, the tools of the host. A field that is undefined does not cross to it.
const isRecord = (value) => value !== null && typeof value === "object" && !_Array_isArray(value);

/** These fields of what the script gave as options. */
function pick(opts, ...names) {
  const fields = {};
  for (const name of names) fields[name] = opts?.[name];
  return fields;
}

/** On or off, whatever the script gave for it. */
const flag = (value) => (value === undefined ? undefined : _Boolean(value));

/** A tool that takes an object and nothing else. */
const takesFields = (tool) => (fields) => invokeHost(tool, isRecord(fields) ? fields : {});

const h = _Object_freeze({
  // It never aborts: a script that is cut short does not run on.
  signal: new GuestAbortController().signal,

  read: (path, opts) =>
    invokeHost("h.read", {
      path,
      ...pick(opts, "start", "end"),
      outline_only: flag(opts?.outline_only),
      force: flag(opts?.force),
    }),
  read_many(files) {
    if (!_Array_isArray(files) || files.length === 0 || files.length > 64) {
      return refuseCall("read_many expects 1..64 files");
    }
    return invokeHost("h.read_many", {
      reads: files.map((file) => (typeof file === "string" ? { path: file } : file)),
    });
  },
  grep: (pattern, opts) =>
    invokeHost("h.grep", { pattern, ...pick(opts, "path", "glob", "context_lines", "max_matches") }),
  glob: (pattern, opts) => invokeHost("h.glob", { pattern, ...pick(opts, "path", "max_files") }),

  edit(path, edits, revOrOpts) {
    if (isRecord(path)) {
      return invokeHost("h.edit", { ...pick(path, "path", "edits", "expected_rev"), _object_overload: true });
    }
    const expected_rev = typeof revOrOpts === "string" ? revOrOpts : revOrOpts?.expected_rev;
    return invokeHost("h.edit", { path, edits, expected_rev });
  },
  write: (path, content, opts) =>
    invokeHost("h.write", {
      path,
      content,
      expected_rev: opts?.expected_rev,
      force: flag(opts?.force),
      kept: opts?.kept,
    }),
  apply_patch(patch, opts) {
    const given = isRecord(patch) ? patch : { patch };
    return invokeHost("h.apply_patch", {
      patch: given.patch ?? given.patchText,
      partial: flag(given.partial ?? opts?.partial),
    });
  },
  patch_proof: takesFields("h.patch_proof"),

  bash(cmd, opts) {
    if (opts?.background || opts?.foreground_wait_ms !== undefined) {
      return refuseCall(
        "Nested h.bash cannot use background or foreground_wait_ms; omit both options and split longer work into shorter foreground calls",
      );
    }
    return invokeHost("h.bash", { cmd, ...pick(opts, "cwd", "timeout_ms", "shell", "pipefail") });
  },
  // The short form is a projection, not an alternative execution path.
  async sh(cmd, opts) {
    const r = await h.bash(cmd, opts);
    const result = { status: r.status, exit_code: r.exit_code ?? null, stdout: r.stdout, stderr: r.stderr };
    if (r.warnings) result.warnings = r.warnings;
    if (r.stdout_truncated || r.stderr_truncated) {
      result.stdout_truncated = r.stdout_truncated;
      result.stderr_truncated = r.stderr_truncated;
      if (r.evidence_handle) result.evidence_handle = r.evidence_handle;
    }
    // Scripts ask for it as they do with h.bash. It only repeats the streams, so whoever prints the result does not get it.
    const streams = [r.stdout, r.stderr].filter((text) => text);
    const value = streams.join(streams[0]?.endsWith("\n") ? "" : "\n");
    bridge("registerToolResult", "h.sh", result, r);
    return _Object.defineProperty(result, "output", { value });
  },
  daemon_start: (id, cmd, opts) =>
    invokeHost("h.daemon_start", {
      id,
      cmd,
      ...pick(opts, "cwd", "shell", "max_log_lines", "port", "ready_timeout_ms", "persist"),
    }),
  daemon_logs: (id, opts) => invokeHost("h.daemon_logs", { id, ...pick(opts, "lines") }),
  daemon_stop: (id) => invokeHost("h.daemon_stop", { id }),

  evidence_slice(handle, opts, limit) {
    // An object names a blob by its hash, or holds all the arguments.
    if (isRecord(handle) && ("handle" in handle || "ref" in handle || !("blake3" in handle))) {
      return invokeHost("h.evidence_slice", pick(handle, "handle", "ref", "anchor", "offset", "limit"));
    }
    const range = typeof opts === "number" ? { offset: opts, limit } : pick(opts, "anchor", "offset", "limit");
    return invokeHost("h.evidence_slice", { handle, ...range });
  },
  verify_targets: (targets, timeout_ms) =>
    invokeHost("h.verify_targets", isRecord(targets) ? targets : { targets, timeout_ms }),
  subagent_wait: (opts) => invokeHost("h.subagent_wait", pick(opts, "names", "mode", "timeout_ms")),
  session_logs: (opts) => invokeHost("h.session_logs", pick(opts, "limit", "only_errors", "keyword")),
  ledger: takesFields("h.ledger"),
  history: (opts) =>
    invokeHost("h.history", typeof opts === "string" ? { action: "search", query: opts } : isRecord(opts) ? opts : {}),

  // The tools of these names, for a model that cannot call them in the same answer as a program.
  job: takesFields("h.job"),
  context: takesFields("h.context"),
  ledger_append: takesFields("h.ledger_append"),
  ledger_read: takesFields("h.ledger_read"),

  browser: (steps) => invokeHost("h.browser", { steps }),
  web_search: (query, opts) => invokeHost("h.web_search", isRecord(query) ? query : { ...opts, query }),
  web_open: (url, opts) => invokeHost("h.web_open", isRecord(url) ? url : { ...opts, url }),
  image_gen: takesFields("h.image_gen"),
  makefun_deliver: takesFields("h.makefun_deliver"),
});
