import assert from "node:assert/strict";
import { test } from "node:test";
import { normalizeSystemHealth } from "../../src/features/usage/systemHealth.ts";
import { formatBytes } from "../../src/lib/format/bytes.ts";
import type { SystemHealthResponse } from "../../src/rpc/wire.ts";

test("disks, limits and the database are read from any answer", () => {
  assert.equal(normalizeSystemHealth(null), null);
  assert.equal(formatBytes(1024 ** 3 * 6.85), "6.85 GB");

  const lowDisk: SystemHealthResponse = {
    ok: false,
    disks: {
      warning_below_threshold: true,
      fail_closed: true,
      volumes: [
        {
          label: "C:",
          role: "data",
          free_bytes: 800 * 1024 ** 2,
          total_bytes: 256 * 1024 ** 3,
          used_percent: 99.7,
          status: "critical",
        },
      ],
    },
    database: {
      db_bytes: 5_400 * 1024 ** 2,
      wal_bytes: 5 * 1024 ** 2,
      schema_version: 35,
      read_pool_size: 8,
      rpc_read_slots_available: 6,
    },
    hot_deploy_ready: false,
    hot_draining: false,
    hot_deploy_blockers: ["1 foreground bash running"],
  };
  const info = normalizeSystemHealth(lowDisk)!;
  assert.equal(info.dockSeverity, "critical");
  assert.equal(info.hotDeployReady, false);
  assert.equal(info.schemaVersion, 35);
  // The line in the side bar is cut at its end when it is narrow: the state comes first.
  assert.equal(info.dockSummary, "Waiting · C: 800 MB free · v35");
  assert.match(info.blockingReason ?? "", /1 foreground bash running/);
});
