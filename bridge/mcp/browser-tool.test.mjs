import assert from 'node:assert/strict';
import test from 'node:test';
import { harnessToolsForEnv, HARNESS_TOOLS } from './harness-tools.mjs';
test('browser is classic-only MCP and never available to readonly prefetch', () => {
  assert(HARNESS_TOOLS.some(t => t.name === 'browser'));
  assert(!HARNESS_TOOLS.some(t => t.name === 'run_code'));
  assert(harnessToolsForEnv({}).some(t => t.name === 'browser'));
  assert(!harnessToolsForEnv({HARNESS_READONLY:'true'}).some(t => t.name === 'browser'));
  assert(!harnessToolsForEnv({HARNESS_BROWSER_ENABLED:'false'}).some(t => t.name === 'browser'));
  const b = harnessToolsForEnv({}).find(t => t.name === 'browser');
  assert.match(b.description,/untrusted DATA/);
  assert(b.inputSchema.properties.steps.items.properties.action.enum.includes('show_window'));
});
