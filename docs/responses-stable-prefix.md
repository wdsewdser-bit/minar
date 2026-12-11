# OpenAI Responses: opt-in standing developer prefix

OpenAI documents two placements for developer guidance on GPT-6.2 and newer:
[reusable developer guidance at the start of input, and per-turn guidance in
top-level instructions](https://developers.openai.com/api/docs/guides/prompt-caching).
Top-level instructions are not cache-eligible on these models. This experiment
changes the placement of Minar's existing standing instruction text, not the
text, route or model settings.

## Enable on a direct API server

Set `HARNESS_OPENAI_STABLE_DEVELOPER_PREFIX=1` in the **Minar server process**
environment before starting it. For example, for a manually launched server:

```sh
HARNESS_OPENAI_STABLE_DEVELOPER_PREFIX=1 harness serve --no-open
```

```powershell
$env:HARNESS_OPENAI_STABLE_DEVELOPER_PREFIX = '1'
harness serve --no-open
```

For a service or managed instance, configure the server's launch environment;
setting a variable in an unrelated client shell does not change a running
server. Unset it (or set it to `0`) and restart to restore the old layout. This
is not a saved provider field or a browser setting.

- Eligible: API-key provider of kind `responses`, pointing to the official
  `https://api.openai.com/v1/responses` endpoint (including equivalent root or
  `/v1` base configuration), with exact wire model ID `gpt-6.3-astra`,
  `gpt-6.2-astra`, or `gpt-6.2-sol`. This is not a model entitlement list.
- Only a main-session request with a classified Tower prefix has the new
  layout. Restored legacy instruction blobs of unknown provenance, subagents,
  keepalive probes without an existing wire, OAuth, compatible relays and
  other models keep their previous layout.
- Minar validates the sealed leading layer bytes after runtime edits. It emits
  those bytes in one initial `developer` text block. Turn-specific guidance,
  system messages and squash summaries remain in top-level `instructions`.
  User, assistant and tool items keep their original roles and positions
  relative to one another. An altered standing prefix falls back to the old
  layout rather than reclassifying content.
- Minar does not force a breakpoint, choose a TTL, change reasoning settings,
  add a prewarm request, or implement 6.3 Persistent Reasoning. Eligible
  doesn't mean cached: decisions still depend on the provider and the actual
  unchanged tools and prompt, minimum length, and reuse. Enabling or disabling
  the layout mid-conversation can make that prefix cold. Offline tests verify
  the request layout, not model output quality, cache hits or spend.

See the [cache break-even worksheet](./cache-break-even.md) for deciding when
to try the opt-in.
