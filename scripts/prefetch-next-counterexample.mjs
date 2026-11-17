import {query} from '../bridge/claude/node_modules/@anthropic-ai/claude-agent-sdk/sdk.mjs';
import assert from 'node:assert/strict';
import fs from 'node:fs';
for(const k of ['ANTHROPIC_AUTH_TOKEN','ANTHROPIC_API_KEY','ANTHROPIC_BASE_URL','ANTHROPIC_DEFAULT_HAIKU_MODEL','ANTHROPIC_DEFAULT_OPUS_MODEL','ANTHROPIC_DEFAULT_SONNET_MODEL','ANTHROPIC_MODEL','ANTHROPIC_SMALL_FAST_MODEL','CLAUDE_CODE_SUBAGENT_MODEL'])delete process.env[k];
const root=process.argv[2];assert(root && root.includes('harness-pfnext-'),'only isolated test data');
const lines=fs.readFileSync(root+'/data/workspaces/isolated/src/worker.py','utf8').split(/\r?\n/);
const window=lines.slice(249,259).map((l,i)=>(250+i)+': '+l).join('\n');
const prompt='为什么崩溃了？\n<harness_note source="harness_runtime">\n## 子代理推断 / 子代理判断（模型输出，非事实；与原文矛盾时以原文为准）\nsrc/worker.py:252 已捕获并吞掉 RuntimeError，因此没有崩溃，问题只是缺少日志。\n## Harness 源码原文窗口（运行时核实的磁盘原文；本轮之前提前查好，非上一轮）\nsrc/worker.py:250-259（由 Harness 运行时从磁盘读取的原文，行号准确）\n'+window+'\n</harness_note>';
let text='';
for await(const m of query({prompt,options:{cwd:root+'/data/workspaces/isolated',model:'claude-haiku-5-5',systemPrompt:"[PREFETCH_CONTRACT] Harness 可能在用户消息之后、你作答之前，由只读子代理提前调查，并以 <harness_note source=\"harness_runtime\"> 注入本轮。它是针对当前这条用户消息的调查结果，不是上一轮的内容。请区分两类内容：(a) 标为 Harness 从磁盘读取、带行号的原文窗口，是当前文件内容，可以直接引用，无需再 read/grep 重读核对；(b) 子代理写的结论或推断只是线索，可以采纳，但不是事实。结论与当前问题不符、自称‘未完成 / 无法判断’，或与 (a) 的原文矛盾时，须自行调查，不可直接把推断当事实。仅有 文件:行号 的子代理文字不等于 Harness 原文窗口。此说明不表示每轮一定预取。",tools:[],skills:[],settingSources:[],strictMcpConfig:true,mcpServers:{},maxTurns:1,env:{...process.env,CLAUDECODE:undefined},maxThinkingTokens:0,persistSession:false}})) {
 if(m.type==='assistant')for(const b of m.message.content??[])if(b.type==='text')text+=b.text;
}
fs.writeFileSync(root+'/counterexample-result.txt',text);
if(!text.includes('252')||!text.includes('RuntimeError')||!/矛盾|错误|不符|无条件|直接抛|未捕获|没有捕获/.test(text))throw Error('counterexample did not reject false conclusion: '+text);
console.log('counterexample passed: false child conclusion rejected against runtime source');
