// A call of a host tool as a promise of the sandbox.
function invokeHost(tool, payload) {
  let payloadJson;
  try {
    payloadJson = _JSON_stringify(payload ?? {});
    if (payloadJson === undefined) {
      payloadJson = "{}";
    }
  } catch (serErr) {
    return _Promise.reject(
      makeCodedError(
        "INVALID_ARGUMENT",
        "tool arguments are not JSON-serializable: " + (serErr && serErr.message ? serErr.message : _String(serErr)),
      ),
    );
  }

  // The answer comes far from the script, so remember which line has asked.
  const place = new _Error();
  return new _Promise((resolve, reject) => {
    const accepted = bridge("rpc", tool, payloadJson, (ok, resJson, errJson) => {
      if (ok) {
        if (resJson === undefined) {
          resolve(undefined);
        } else {
          try {
            const parsed = _JSON_parse(resJson);
            if (tool === "h.read_many" && _Array_isArray(parsed)) {
              for (const item of parsed) bridge("registerToolResult", "h.read", item);
            }
            if (
              (tool === "h.read" || tool === "h.bash" || tool === "h.grep") &&
              parsed !== null &&
              typeof parsed === "object" &&
              !_Array_isArray(parsed)
            ) {
              bridge("registerToolResult", tool, parsed);
            }
            resolve(parsed);
          } catch (parseErr) {
            reject(makeCodedError("IPC_ERROR", "failed to parse rpc result: " + _String(parseErr)));
          }
        }
      } else {
        let errInfo;
        try {
          errInfo = _JSON_parse(errJson);
        } catch {
          errInfo = { code: "TOOL_ERROR", message: _String(errJson) };
        }
        const err = makeCodedError(
          errInfo.code || "TOOL_ERROR",
          errInfo.message || "tool call failed",
          errInfo.detailJson,
        );
        const frames = _String(place.stack);
        err.stack = err.name + ": " + err.message + frames.slice(frames.indexOf("\n"));
        reject(err);
      }
    });
    if (!accepted) {
      reject(makeRevokedError());
    }
  });
}
