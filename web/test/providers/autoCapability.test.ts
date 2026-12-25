import assert from "node:assert/strict";
import test from "node:test";
import { autoThinkingReason, providerAvailability } from "../../src/features/providers/providerStatus.ts";
import type { ProviderStatus } from "../../src/rpc/wire.ts";

const base = { provider_id: "c", kind: "claude-bridge", available: true } as ProviderStatus;
test("automatic effort requires discovered model support, including Haiku", () => {
  assert.match(autoThinkingReason(base, "claude-haiku-5-5")!, /did not confirm/);
  assert.equal(
    autoThinkingReason(
      {
        ...base,
        thinking_capabilities: {
          "claude-haiku-5-5": { supports_effort: true, effort_levels: ["low", "medium", "high"] },
        },
      },
      "claude-haiku-5-5",
    ),
    null,
  );
  assert.match(
    autoThinkingReason(
      { ...base, thinking_capabilities: { "claude-haiku-5-5": { supports_effort: false } } },
      "claude-haiku-5-5",
    )!,
    /did not confirm/,
  );
  assert.match(
    autoThinkingReason({ ...base, kind: "agy" }, "4h")!,
    /AGY cannot change the effort without changing the model/,
  );
});

test("a checking or unknown provider is not a definite failure", () => {
  assert.equal(providerAvailability({ ...base, available: false, checked_at_ms: null }), "checking");
  assert.equal(
    providerAvailability({ ...base, available: false, checked_at_ms: 1, conversation_status: "checking" }),
    "checking",
  );
  assert.equal(
    providerAvailability({ ...base, available: false, checked_at_ms: null, conversation_status: "unknown" }),
    "unknown",
  );
  assert.equal(
    providerAvailability({ ...base, available: false, checked_at_ms: 1, conversation_status: "auth_invalid" }),
    "unavailable",
  );
  assert.equal(providerAvailability({ ...base, checked_at_ms: null }), "ready");
});
