import fs from 'node:fs';
import path from 'node:path';
import os from 'node:os';
import crypto from 'node:crypto';
import { ClaudeBridgeSession } from '../bridge/claude/session.mjs';
const cwd=process.cwd();
const report={model:'claude-haiku-5-5',threshold_override_seconds:30,started_at:new Date().toISOString()};
const events=[];
const s=new ClaudeBridgeSession({cwd,model:report.model,systemPrompt:'You are a cache timing test. Reply only OK.\n'+Array.from({length:1100},(_,i)=>'Stable cache prefix line '+i+': amber birch cobalt delta elm fern granite hazel indigo juniper.').join('\n'),env:{ANTHROPIC_AUTH_TOKEN:undefined,ANTHROPIC_API_KEY:undefined,ANTHROPIC_BASE_URL:undefined,ANTHROPIC_MODEL:undefined,ANTHROPIC_DEFAULT_HAIKU_MODEL:undefined,ANTHROPIC_DEFAULT_SONNET_MODEL:undefined,ANTHROPIC_DEFAULT_OPUS_MODEL:undefined,ANTHROPIC_SMALL_FAST_MODEL:undefined,CLAUDE_CODE_PROMPT_CACHE_TTL:'1h',CLAUDE_CODE_MAX_OUTPUT_TOKENS:'32'},emitEvent:e=>events.push(e)});
const hash=p=>crypto.createHash('sha256').update(fs.readFileSync(p)).digest('hex');
const usage=()=>events.filter(e=>/usage|result|turn_completed|turn_finished/.test(e.event??'')).map(e=>({event:e.event,usage:e.data?.usage,is_error:e.data?.is_error})).slice(-2);
try {
 await s.initialize();
 const baseline=await s.sendTurn({prompt:'Cache experiment baseline. Reply OK.',max_thinking_tokens:0});await baseline.completion;
 report.session_id=s.sessionId;report.baseline=usage();
 const root=path.join(process.env.CLAUDE_CONFIG_DIR||path.join(os.homedir(),'.claude'),'projects');
 const transcript=fs.readdirSync(root).map(d=>path.join(root,d,s.sessionId+'.jsonl')).find(p=>fs.existsSync(p));
 if(!transcript)throw Error('Original transcript not found; cannot verify isolation');
 const before=hash(transcript),eventCount=events.length;
 // Explicitly shortened only for this isolated acceptance run; production TTL remains 1h.
 await new Promise(r=>setTimeout(r,30000));
 const started=Date.now();report.probe=await s.cacheKeepalive();report.probe_duration_ms=Date.now()-started;
 report.original_transcript_unchanged=hash(transcript)===before;report.harness_message_events_unchanged=events.length===eventCount;
 const next=await s.sendTurn({prompt:'Real next turn. Reply OK.',max_thinking_tokens:0});await next.completion;report.next_real=usage();
 report.finished_at=new Date().toISOString();
} catch(e){report.error=e.stack;} finally {await s.stop().catch(()=>{});fs.mkdirSync('review/cache-keepalive',{recursive:true});fs.writeFileSync('review/cache-keepalive/claude-live.json',JSON.stringify(report,null,2));console.log(JSON.stringify(report));}
if(report.error)process.exitCode=1;
