// A call of a host tool as a promise of the sandbox.
const refuseCall = (message) => _Promise.reject(makeCodedError("INVALID_ARGUMENT", message));

function invokeHost(tool, payload) {
  let payloadJson;
  try {
    payloadJson = _JSON_stringify(payload) ?? "{}";
  } catch (err) {
    return refuseCall(`tool arguments are not JSON-serializable: ${err?.message ?? err}`);
  }

  // The answer comes far from the script, so remember which line has asked.
  const place = new _Error();
  return new _Promise((resolve, reject) => {
    const accepted = bridge("rpc", tool, payloadJson, (resultJson, errorJson) => {
      if (errorJson !== undefined) {
        const { code, message, detail } = _JSON_parse(errorJson);
        const err = makeCodedError(code, message, detail);
        const frames = _String(place.stack);
        err.stack = `${code}: ${message}${frames.slice(frames.indexOf("\n"))}`;
        reject(err);
        return;
      }
      const result = _JSON_parse(resultJson);
      if (tool === "h.read_many") for (const file of result) bridge("registerToolResult", "h.read", file);
      else bridge("registerToolResult", tool, result);
      resolve(result);
    });
    if (!accepted) reject(makeRevokedError());
  });
}
