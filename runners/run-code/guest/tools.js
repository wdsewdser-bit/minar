// h, the tools of the host.
const h = _Object_freeze({
  signal: hostController.signal,
  read: function read(filePath, opts = {}) {
    const payload = { path: filePath };
    if (opts && typeof opts === "object") {
      if (opts.start !== undefined) payload.start = opts.start;
      if (opts.end !== undefined) payload.end = opts.end;
      if (opts.outline_only !== undefined) payload.outline_only = _Boolean(opts.outline_only);
      if (opts.force) payload.force = true;
    }
    return invokeHost("h.read", payload);
  },
  read_many: function read_many(files) {
    if (!_Array_isArray(files) || !files.length || files.length > 64) {
      return _Promise.reject(makeCodedError("INVALID_ARGUMENT", "read_many expects 1..64 files"));
    }
    const reads = [];
    for (const file of files) reads.push(typeof file === "string" ? { path: file } : file);
    return invokeHost("h.read_many", { reads });
  },
  grep: function grep(pattern, opts = {}) {
    const payload = { pattern };
    if (opts && typeof opts === "object") {
      if (opts.path !== undefined) payload.path = opts.path;
      if (opts.glob !== undefined) payload.glob = opts.glob;
      if (opts.context_lines !== undefined) payload.context_lines = opts.context_lines;
      if (opts.max_matches !== undefined) payload.max_matches = opts.max_matches;
    }
    return invokeHost("h.grep", payload);
  },
  glob: function glob(pattern, opts = {}) {
    const payload = { pattern };
    if (opts && typeof opts === "object") {
      if (opts.path !== undefined) payload.path = opts.path;
      if (opts.max_files !== undefined) payload.max_files = opts.max_files;
    }
    return invokeHost("h.glob", payload);
  },
  subagent_wait: function subagent_wait({ names, mode, timeout_ms } = {}) {
    return invokeHost("h.subagent_wait", { names, mode, timeout_ms });
  },
  session_logs: function session_logs(opts = {}) {
    const { limit, only_errors, keyword } = opts;
    return invokeHost("h.session_logs", { limit, only_errors, keyword });
  },
  evidence_slice: function evidence_slice(handleOrOpts, optsOrOffset, maybeLimit) {
    let payload;
    if (
      handleOrOpts &&
      typeof handleOrOpts === "object" &&
      !_Array_isArray(handleOrOpts) &&
      ("handle" in handleOrOpts || "ref" in handleOrOpts || !("blake3" in handleOrOpts))
    ) {
      payload = {};
      if (handleOrOpts.handle !== undefined) payload.handle = handleOrOpts.handle;
      if (handleOrOpts.ref !== undefined) payload.ref = handleOrOpts.ref;
      if (handleOrOpts.anchor !== undefined) payload.anchor = handleOrOpts.anchor;
      if (handleOrOpts.offset !== undefined) payload.offset = handleOrOpts.offset;
      if (handleOrOpts.limit !== undefined) payload.limit = handleOrOpts.limit;
    } else {
      payload = { handle: handleOrOpts };
      if (typeof optsOrOffset === "number") {
        payload.offset = optsOrOffset;
        if (maybeLimit !== undefined) payload.limit = maybeLimit;
      } else if (optsOrOffset && typeof optsOrOffset === "object") {
        if (optsOrOffset.anchor !== undefined) payload.anchor = optsOrOffset.anchor;
        if (optsOrOffset.offset !== undefined) payload.offset = optsOrOffset.offset;
        if (optsOrOffset.limit !== undefined) payload.limit = optsOrOffset.limit;
      }
    }
    return invokeHost("h.evidence_slice", payload);
  },
  verify_targets: function verify_targets(optsOrTargets, maybeTimeoutMs) {
    let payload;
    if (_Array_isArray(optsOrTargets)) {
      payload = { targets: optsOrTargets };
      if (maybeTimeoutMs !== undefined) payload.timeout_ms = maybeTimeoutMs;
    } else if (optsOrTargets && typeof optsOrTargets === "object") {
      payload = { ...optsOrTargets };
    } else {
      payload = { targets: optsOrTargets };
    }
    return invokeHost("h.verify_targets", payload);
  },
  patch_proof: function patch_proof(opts) {
    const payload = opts && typeof opts === "object" ? { ...opts } : {};
    return invokeHost("h.patch_proof", payload);
  },
  edit: function edit(filePathOrObj, edits, optsOrRev) {
    let payload;
    if (filePathOrObj && typeof filePathOrObj === "object" && !_Array_isArray(filePathOrObj)) {
      payload = {
        path: filePathOrObj.path,
        edits: filePathOrObj.edits,
        expected_rev: filePathOrObj.expected_rev,
        _object_overload: true,
      };
    } else {
      const expectedRev =
        typeof optsOrRev === "string"
          ? optsOrRev
          : optsOrRev && typeof optsOrRev === "object"
            ? optsOrRev.expected_rev
            : undefined;
      payload = {
        path: filePathOrObj,
        edits,
        expected_rev: expectedRev,
      };
    }
    return invokeHost("h.edit", payload);
  },
  write: function write(filePath, content, opts = {}) {
    const payload = { path: filePath, content };
    if (opts && typeof opts === "object") {
      if (opts.expected_rev !== undefined) payload.expected_rev = opts.expected_rev;
      if (opts.force !== undefined) payload.force = _Boolean(opts.force);
      if (opts.kept !== undefined) payload.kept = opts.kept;
    }
    return invokeHost("h.write", payload);
  },
  apply_patch: function apply_patch(patchOrObj, opts = {}) {
    let payload;
    if (patchOrObj && typeof patchOrObj === "object" && !_Array_isArray(patchOrObj)) {
      payload = { patch: patchOrObj.patch ?? patchOrObj.patchText };
      const partial =
        patchOrObj.partial !== undefined
          ? patchOrObj.partial
          : opts && typeof opts === "object"
            ? opts.partial
            : undefined;
      if (partial !== undefined) {
        payload.partial = _Boolean(partial);
      }
    } else {
      payload = { patch: patchOrObj };
      if (opts && typeof opts === "object" && opts.partial !== undefined) {
        payload.partial = _Boolean(opts.partial);
      }
    }
    return invokeHost("h.apply_patch", payload);
  },
  image_gen: function image_gen(opts) {
    return invokeHost("h.image_gen", opts && typeof opts === "object" ? opts : {});
  },
  makefun_deliver: function makefun_deliver(opts) {
    return invokeHost("h.makefun_deliver", opts && typeof opts === "object" ? opts : {});
  },
  bash: function bash(cmd, opts = {}) {
    const payload = { cmd };
    if (opts && typeof opts === "object") {
      if (opts.foreground_wait_ms !== undefined || (opts.background !== undefined && opts.background !== false)) {
        return _Promise.reject(
          makeCodedError(
            "INVALID_ARGUMENT",
            "Nested h.bash cannot use background or foreground_wait_ms; omit both options and split longer work into shorter foreground calls",
          ),
        );
      }
      if (opts.cwd !== undefined) payload.cwd = opts.cwd;
      if (opts.timeout_ms !== undefined) payload.timeout_ms = opts.timeout_ms;
      if (opts.shell !== undefined) payload.shell = opts.shell;
      if (opts.pipefail !== undefined) payload.pipefail = opts.pipefail;
    }
    return invokeHost("h.bash", payload);
  },
  // The short form is a projection, not an alternative execution path.
  sh: async function sh(cmd, opts) {
    const r = await h.bash(cmd, opts);
    const result = { status: r.status, exit_code: r.exit_code ?? null, stdout: r.stdout, stderr: r.stderr };
    if (r.warnings) result.warnings = r.warnings;
    if (r.stdout_truncated || r.stderr_truncated) {
      result.stdout_truncated = r.stdout_truncated;
      result.stderr_truncated = r.stderr_truncated;
      if (r.evidence_handle) result.evidence_handle = r.evidence_handle;
    }
    return result;
  },
  daemon_start: function daemon_start(id, cmd, opts = {}) {
    const payload = { id, cmd };
    if (opts && typeof opts === "object") {
      if (opts.cwd !== undefined) payload.cwd = opts.cwd;
      if (opts.shell !== undefined) payload.shell = opts.shell;
      if (opts.max_log_lines !== undefined) payload.max_log_lines = opts.max_log_lines;
      if (opts.port !== undefined) payload.port = opts.port;
      if (opts.ready_timeout_ms !== undefined) payload.ready_timeout_ms = opts.ready_timeout_ms;
      if (opts.persist !== undefined) payload.persist = opts.persist;
    }
    return invokeHost("h.daemon_start", payload);
  },
  daemon_logs: function daemon_logs(id, opts = {}) {
    const payload = { id };
    if (opts && typeof opts === "object" && opts.lines !== undefined) {
      payload.lines = opts.lines;
    }
    return invokeHost("h.daemon_logs", payload);
  },
  daemon_stop: function daemon_stop(id) {
    return invokeHost("h.daemon_stop", { id });
  },
  browser: function browser(steps) {
    return invokeHost("h.browser", { steps });
  },
  ledger: function ledger(opts) {
    const payload = opts && typeof opts === "object" && !_Array_isArray(opts) ? opts : {};
    return invokeHost("h.ledger", payload);
  },
  history: function history(opts) {
    const payload =
      typeof opts === "string"
        ? { action: "search", query: opts }
        : opts && typeof opts === "object" && !_Array_isArray(opts)
          ? opts
          : {};
    return invokeHost("h.history", payload);
  },
});
