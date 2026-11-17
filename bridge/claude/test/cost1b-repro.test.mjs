// COST-1b investigation only. No filesystem writes, network, SDK loading or real transcript access.
import test from 'node:test';
import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import { stripTailFromEntries, verifyPostStripCacheHit } from '../jsonl_strip.mjs';
import { ClaudeBridgeSession } from '../session.mjs';

const entry = (type, uuid, parentUuid, content) => ({ type, uuid, parentUuid, message: { role: type, content } });
function fixture() {
  return [
    entry('user', 'old-u', null, 'previous completed turn'),
    entry('assistant', 'old-a', 'old-u', [{type:'thinking', thinking:'older thought', signature:'old-sig'}, {type:'text', text:'older answer'}]),
    entry('user', 'u', 'old-a', 'run two tools'),
    entry('assistant', 'a-tool', 'u', [{type:'thinking', thinking:'already included in the second tool request', signature:'sig'}, {type:'tool_use', id:'tool-1', name:'bash', input:{command:'fixture only'}}]),
    entry('user', 'tool-result', 'a-tool', [{type:'tool_result', tool_use_id:'tool-1', content:'exit 3'}, {type:'text', text:'tool reminder'}]),
    entry('assistant', 'final', 'tool-result', [{type:'thinking', thinking:'last response thought', signature:'sig2'}, {type:'text', text:'done'}]),
  ];
}
// Logical messages projection only, NOT a claim about proprietary CLI HTTP serialization.
const bytes = entries => Buffer.from(JSON.stringify(entries.map(e => e.message)));
const sha = b => crypto.createHash('sha256').update(b).digest('hex');

test('COST-1b: stripping alters messages already included in an earlier tool-loop input', () => {
  const before = fixture(), saved = JSON.stringify(before);
  const knownPriorInput = bytes(before.slice(0, 5)); // request that generated final already consumed these
  const plan = stripTailFromEntries(before, {protectedUuids:['a-tool', 'final']});
  const priorAfter = bytes(plan.entries.slice(0, 5));
  assert.equal(plan.lastRealUserIdx, 2); // tool_result is NOT a new real user boundary
  assert.equal(plan.strippedBlocks, 2);
  assert.notDeepEqual(knownPriorInput, priorAfter);
  assert.deepEqual(plan.entries.slice(0, 3), before.slice(0, 3));
  assert.deepEqual(plan.entries[4].message, before[4].message); // no tool-result/report-tail stripping
  assert.equal(JSON.stringify(before), saved); // pure helper never mutates the caller
  assert.equal(plan.entries[3].message.content.some(b => b.type === 'thinking'), false);
  let firstDiff = 0;
  while (knownPriorInput[firstDiff] === priorAfter[firstDiff]) firstDiff++;
  console.log(JSON.stringify({logical_prior_input_bytes_before:knownPriorInput.length, logical_prior_input_bytes_after:priorAfter.length, firstDiff, sha256_before:sha(knownPriorInput), sha256_after:sha(priorAfter)}));
});

test('COST-1b: appending a real user before planning freezes the previous turn', () => {
  const before = fixture();
  before.push(entry('user', 'next-user', 'final', 'next turn'));
  const plan = stripTailFromEntries(before);
  assert.equal(plan.changed, false);
  assert.deepEqual(bytes(plan.entries), bytes(before));
});

const selfCheckFn = async () => ({sdk:{available:true,resume_session_at_supported:true},cli:{available:false},rewind_available:true,preferred_transport:'sdk',can_tail_strip_thinking:true,warnings:[]});
for (const switchModel of [true, false]) test('COST-1b: 4114 -> 0, model '+(switchModel?'changes':'stays'), async () => {
  let n = 0;
  const events = [];
  const session = new ClaudeBridgeSession({
    cwd: process.cwd(), model:'claude-haiku-5-5', transcriptPath:'COST1B-IN-MEMORY-ONLY',
    enableThinkingTailStrip:true, selfCheckFn, emitEvent:e=>events.push(e),
    stripTailFn:() => ({changed:true,strippedBlocks:1,droppedEntries:0}),
    sdkQuery:() => (async function* () {
      n++;
      yield {type:'assistant',session_id:'same-native-session',uuid:'a'+n,message:{id:'m'+n,model:n===2&&switchModel?'claude-sonnet-5-5':'claude-haiku-5-5',content:[{type:'text',text:'ok'}],usage:{cache_read_input_tokens:n===1?4114:0,cache_creation_input_tokens:n===1?0:4572}}};
      yield {type:'result',session_id:'same-native-session',is_error:false,result:'ok'};
    })(),
  });
  try {
    await session.initialize();
    await (await session.sendTurn({prompt:'one'})).completion;
    session.stripTail();
    const summary = await (await session.sendTurn({prompt:'two', model:switchModel?'claude-sonnet-5-5':'claude-haiku-5-5'})).completion;
    // Historical unqualified comparator generates precisely the observed warning.
    const legacy = verifyPostStripCacheHit({prevCacheRead:4114,nextCacheRead:0});
    assert.equal(legacy.minExpected, 3374);
    assert.equal(legacy.degrade, true);
    assert.equal(summary.cache_check.degrade, !switchModel);
    assert.equal(summary.cache_check.comparable, !switchModel);
    if (switchModel) assert.match(summary.cache_check.reason, /model changed/);
    assert.equal(events.some(e=>e.event==='warning'&&e.data.code==='TAIL_STRIP_CACHE_MISS_DEGRADED'), !switchModel);
    console.log(JSON.stringify({switchModel, legacy, current:summary.cache_check}));
  } finally { await session.stop(); }
});
