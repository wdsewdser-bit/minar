# Offline verification wire check

The shared examples in `bridge/mcp/fixtures/verification-wire.json` are hand-authored, not exported runs. The native Anthropic test sends two requests to an in-memory transport, receives scripted SSE tool calls, and injects the example results rather than invoking the tools. The subscription-side test passes the same examples through the production MCP adapter with a localhost stub. It checks the SDK tool-use ID, JSON-RPC ID, call key, and response forwarded to the SDK boundary; it does not start the SDK or observe the downstream Claude API request.

| Example | Tool invocation | Verification meaning |
| --- | --- | --- |
| Exact pass | Successful | Listed cases passed. The receipt binds the declared files and selected tests; this is not a full-suite pass. |
| One skipped | Successful | Incomplete; a successful invocation is not a test pass. |
| Stale proof | Successful | Invalid for the current bytes; the previous pass cannot be reused. |
| Permission denied | Error | No verification was performed. |

The checks catch dropped or duplicated outputs, incorrect associations, and changes to the delivered content or error flags. On the native path the strict-verification instructions are advertised and the system/tool prefix remains unchanged between the two synthetic requests. No model, test runner, project command, saved trace, or real credential is used. The examples are small: they do not test clipping, cancellation, provider or SDK retries, token accounting, or model adherence.

From the repository root (Node 24 for the bridge):

```sh
node --test bridge/mcp/verification-wire.test.mjs
cargo test --locked -p harness-providers --test recorded_streams offline_verification_wire_preserves_verdicts_and_call_ids
```

## Comparing real runs later

Treat the wire check as a prerequisite, not as benchmark evidence. In a separately authorized paid A/B, pair the same tasks and grade them independently of the assistant's test claims. Record and compare the intended and observed model/channel, binary and feature settings, task/grader fingerprints, and the cache regime; change only the treatment being tested. Alternate ordering or repeat pairs to separate cold/warm and run-order effects. Report paired grade changes, false-green claims, tool/model request counts, and fresh input/cache read/cache write/output separately. Unknown observations are not zero. Do not infer a cost or adherence improvement from the mock request count.
