#!/usr/bin/env python3
"""只读 SQLite 成本画像；无第三方依赖。仅写指定 Markdown，不修改数据库。"""
import argparse, collections, datetime, json, pathlib, sqlite3

FIELDS = ['input','cache_read','cache_write_5m','cache_write_1h','cache_write_unknown','output','reasoning']
PRICES = {'claude-opus-5-5':(4,20,.20), 'claude-sonnet-5-5':(2,10,.10), 'claude-haiku-5-5':(.10,.50,.01)}

def main():
 ap=argparse.ArgumentParser(); ap.add_argument('--db',default=pathlib.Path.home()/'.harness/data/database.sqlite'); ap.add_argument('--out',default='D:/Harness/review/reports/cost-profile-2026-11-17.md'); a=ap.parse_args()
 db=pathlib.Path(a.db).resolve(); c=sqlite3.connect(db.as_uri()+'?mode=ro',uri=True); c.row_factory=sqlite3.Row
 c.execute('PRAGMA query_only=ON'); c.execute('BEGIN')
 # 必须先读结构；同一只读事务内取得一致快照。
 schema={r['name']:r['sql'] for r in c.execute("SELECT name,sql FROM sqlite_master WHERE type='table'")}
 for name in ['usage','event','session','tier_binding','run','blob','message']: assert name in schema
 counts={n:c.execute('SELECT count(*) FROM ['+n+']').fetchone()[0] for n in ['usage','event','session','tier_binding','run']}
 events=[dict(r) for r in c.execute('SELECT * FROM event ORDER BY gseq')]
 for e in events: e['p']=json.loads(e['payload_json'])
 sessions={r['id']:dict(r) for r in c.execute('SELECT * FROM session')}; bindings=[dict(r) for r in c.execute('SELECT * FROM tier_binding')]
 runs={e['p'].get('run_id',e['run_id']):e for e in events if e['type']=='run.started'}
 rows=[]; missing=[]; native_checks=[]; discrepancies=[]; seen=set(); docs={}
 def add(e,u,model,tier,purpose,key):
  if key in seen:return
  seen.add(key)
  v=dict(zip(FIELDS,[u.get('input_tokens') or 0,u.get('cache_read_tokens') or 0,u.get('cache_write_5m_tokens') or 0,u.get('cache_write_1h_tokens') or 0,0,u.get('output_tokens') or 0,u.get('reasoning_tokens') or 0]))
  v['cache_write_unknown']=max(0,(u.get('cache_write_tokens') or 0)-v['cache_write_5m']-v['cache_write_1h'])
  parts={}
  if model in PRICES:
   ip,op,rp=PRICES[model]; parts={'input':v['input']*ip/1e6,'cache_read':v['cache_read']*rp/1e6,'cache_write_5m':v['cache_write_5m']*ip*1.25/1e6,'cache_write_1h':v['cache_write_1h']*ip*2/1e6,'output':v['output']*op/1e6}
  rows.append(dict(v,session=e['stream_id'],gseq=e['gseq'],at_ms=e['at_ms'],run=e['run_id'],model=model,tier=tier,purpose=purpose,cost=sum(parts.values()) if parts else None,parts=parts))
 # 若未来 usage 表开始落盘，不冒险与原生记录混加；显式拒绝不匹配口径。
 if counts['usage'] or counts['run']: raise RuntimeError('usage/run 已非空：本脚本针对当前事件恢复口径，需先审核新账本的去重关联，避免双计费。')
 for e in events:
  p=e['p']; sid=e['stream_id']
  if e['type']=='message.finalized' and p.get('role')=='assistant':
   h=p.get('content_ref',{}).get('blake3'); b=c.execute('SELECT * FROM blob WHERE hash=?',(h,)).fetchone()
   try:
    if not b: raise ValueError('blob missing')
    if b['storage']!='inline': raise ValueError('非 inline，不读取库外文件')
    d=json.loads(b['inline_data']); docs[e['gseq']]=d
   except (ValueError,TypeError) as ex: missing.append((e['gseq'],sid,str(ex))); continue
   ns=d.get('native_items',[]); us=[n['payload'] for n in ns if n.get('kind')=='token_usage']
   rr=runs.get(e['run_id'],{}).get('p',{}); models=set(n.get('payload',{}).get('model') for n in ns if n.get('kind')=='actual_model'); models.discard(None)
   model=next(iter(models)) if len(models)==1 else rr.get('model','unknown') if not models else 'mixed:'+','.join(sorted(models))
   tier=rr.get('tier','unknown')
   changes=[x for x in events if x['stream_id']==sid and x['run_id']==e['run_id'] and x['type']=='effort.changed' and x['gseq']<e['gseq'] and not x['p'].get('auto_reverted')]
   if changes: tier=changes[-1]['p'].get('active_tier',tier)
   if not us: missing.append((e['gseq'],sid,'无 token_usage'))
   for i,u in enumerate(us):add(e,u,model,tier,'主模型回合',(sid,p.get('message_id'),i))
   if rr.get('model') and model!=rr['model']: discrepancies.append((e['gseq'],rr['model'],model))
   for n in ns:
    if n.get('kind')=='tail_strip_cache_check': native_checks.append((e['gseq'],sid,n['payload']))
  elif e['type']=='subagent.completed':
   purpose='预取子代理' if p.get('call_id','').startswith('prefetch-agent-') else '防滑坡子代理' if 'anti-slump' in p.get('call_id','') else '其他子代理'
   if p.get('usage'):add(e,p['usage'],p.get('model','unknown'),p.get('tier','unknown'),(purpose),(sid,p.get('call_id')))
 c.rollback(); c.close()
 out=[]
 def say(s=''):out.append(s)
 def table(headers,data):
  say('| '+' | '.join(headers)+' |');say('| '+' | '.join(['---']*len(headers))+' |')
  for row in data:say('| '+' | '.join(str(x).replace('|',r'\|').replace('\n',' ') for x in row)+' |')
 def agg(rs):
  return {**{k:sum(r[k] for r in rs) for k in FIELDS},'cost':sum(r['cost'] or 0 for r in rs)}
 def rate(v):
  den=sum(v[k] for k in FIELDS[:5]);return f"{v['cache_read']/den:.2%}" if den else 'N/A'
 def stat_table(groups):
  data=[]
  for label,rs in groups:
   v=agg(rs);data.append([label,len(rs)]+[f'{v[k]:,}' for k in FIELDS]+[f"${v['cost']:.6f}" if any(r['cost'] is not None for r in rs) else '未折价',rate(v)])
  table(['分组','记录数']+FIELDS+['等价美元（已知部分）','输入缓存命中率'],data)
 def groups(field):
  d=collections.defaultdict(list)
  for r in rows:d[r[field]].append(r)
  return sorted(d.items(),key=lambda x:-agg(x[1])['cost'])
 total=agg(rows)
 say('# Harness 真实实例成本画像（2026-11-17）')
 say('> 这是订阅桥接的**等价 API 成本**，不是实际扣费。分析覆盖当前数据库全部历史，不是仅 11 月 17 日。只读 URI + query_only + 一致快照；不写库、不停服务、不提交。')
 say('## 1. 数据范围、覆盖与计费口径')
 say(f"- 生成 UTC：{datetime.datetime.now(datetime.timezone.utc).isoformat()}；数据库：{db}；事件 gseq {min(e['gseq'] for e in events)}–{max(e['gseq'] for e in events)}（允许间隙）。")
 say('- 时间范围（UTC）：'+datetime.datetime.fromtimestamp(min(e['at_ms'] for e in events)/1000,datetime.timezone.utc).isoformat()+' 至 '+datetime.datetime.fromtimestamp(max(e['at_ms'] for e in events)/1000,datetime.timezone.utc).isoformat())
 say('- 表行数：'+str(counts)+'。**usage 和 run 均空，不能直接当零开销**。恢复路径为 event.message.finalized → content_ref.blake3 → blob.inline_data → native_items[kind=token_usage]；模型取 actual_model，档位取 run.started/effort.changed，而非当前绑定反推。')
 say(f'- 恢复 {len(rows)} 条唯一用量：主模型 {sum(r["purpose"]=="主模型回合" for r in rows)}、子代理 {sum(r["purpose"]!="主模型回合" for r in rows)}。有 {len(missing)} 条 assistant 事件未取到用量；失败/取消后未落消息的调用亦可能遗漏。')
 say('- 子代理只计 subagent.completed.usage；tool.state.usage、prefetch.outcome.subagent.token_usage 是同次调用的镜像，禁止重复计入。message 投影不是完整事件账本，按 gseq 事件恢复。')
 say('- input 指未缓存输入；cache_read 与 cache_write 独立相加。reasoning 是 output 子集，不重复收费；未知 reasoning 的汇总仅是已报告部分。缓存命中率=cache_read/(input+cache_read+所有cache_write)，是 token 加权，不是请求命中率。')
 say('- 单条 token_usage 可能是 SDK 内部多次 HTTP 请求的聚合，并非一次 HTTP 请求。actual_model 多次重复不代表多次可独立计费记录。桥接按 message id 去重、result.usage 汇总（crates/providers/src/claude_bridge.rs:995–1043）；actor 保存 token_usage（actor.rs:3746–3748）。无法从聚合量恢复每次 HTTP 的零缓存。')
 say('- 价目（美元/百万）：Opus 输入4/输出20/读0.20；Sonnet 2/10/0.10；Haiku 0.10/0.50/读0.01（估）。所有 Claude 写5m=输入价×1.25，写1h=×2；TTL未知部分不强行折价。非 Claude 只列 token；缺 token 写“未知”而非0。')
 say(f"- 可观测已知成本合计 **${total['cost']:.6f}**，不能当作完整账单。TTL未明缓存写 {total['cache_write_unknown']:,} tokens；模型归属与 run.started 不同的消息 {len(discrepancies)} 条。")
 say('### 用量缺口（逐条）');table(['gseq','会话','原因'],missing)
 say('## 2. 分维度 token 与等价成本')
 say('### 按用途');stat_table(groups('purpose'))
 say('决策 API：事件不含 token usage，不能定价；折叠/摘要：context.activated 是动作不是 API 使用量，未见独立摘要 token 记录，不能断言免费，也不以 tokens_freed 当实际节省。')
 say('### 按档位');stat_table([(t,[r for r in rows if r['tier']==t]) for t in ['low','med','high','xhigh']]+[(t,rs) for t,rs in groups('tier') if t not in ['low','med','high','xhigh']])
 say('### 按模型');stat_table(groups('model'))
 say('### 按会话（无记录会话见下一节）');stat_table(groups('session'))
 say('## 3. 每个会话当前主模型与实际历史')
 table(['会话 id','标题','session.model_id','当前 active_tier','run.started 数','观察到的模型'],[[s['id'],s['title'],s['model_id'],s['active_tier'],sum(e['stream_id']==s['id'] and e['type']=='run.started' for e in events),', '.join(sorted(set(r['model'] for r in rows if r['session']==s['id']))) or '无可恢复用量'] for s in sessions.values()])
 say('**特别核对 ses_693f6554… 与 ses_d2259340…：见上表完整 id；当前主模型与实际用量独立列示，不能把 low 子代理模型当成主模型。当前 tier_binding 不是历史模型证据。**')
 table(['当前档位','当前主模型'],[[b['tier'],b['primary_model_id']] for b in bindings])
 if discrepancies:table(['gseq','run.started 模型','actual_model'],discrepancies)
 say('## 4. 最大开销来源')
 say('### 前10条计费来源（互斥，不把会话/组件重复相加）')
 ranked=sorted([r for r in rows if r['cost'] is not None],key=lambda r:-r['cost'])
 table(['排名','gseq','会话','用途/档位/模型','等价美元','最大组件'],[[i,r['gseq'],r['session'],r['purpose']+'/'+r['tier']+'/'+r['model'],f"${r['cost']:.6f}",max(r['parts'],key=r['parts'].get)] for i,r in enumerate(ranked[:10],1)])
 say('### 前10会话来源');stat_table(groups('session')[:10])
 say('### 成本组件（与上述来源重叠，不叠加）')
 table(['组件','tokens','等价美元'],[[k,f'{total[k]:,}',f"${sum(r['parts'].get(k,0) for r in rows):.6f}"] for k in ['input','cache_read','cache_write_5m','cache_write_1h','output']])
 say('## 5. 缓存归零、下降及前后事件')
 say(f"全部可恢复用量 token 加权命中率 **{rate(total)}**。下表列全部 cache_read=0 记录；首次冷启动、模型切换、TTL到期与真正破坏不可混为一谈。前序比较限同会话/同用途/同模型，子代理独立上下文不能直接与主模型比较。")
 zero=[r for r in rows if r['cache_read']==0]
 for r in zero:
  prev=[x for x in rows if x['session']==r['session'] and x['model']==r['model'] and x['purpose']==r['purpose'] and x['gseq']<r['gseq']]
  p=max(prev,key=lambda x:x['gseq']) if prev else None
  say(f"### {r['session']} / gseq {r['gseq']} / {r['purpose']}")
  say(f"- 输入 {r['input']}；写5m {r['cache_write_5m']}；写1h {r['cache_write_1h']}；前序同类 cache_read：{p['cache_read'] if p else '无（首次可观测记录）'}；间隔分钟：{round((r['at_ms']-p['at_ms'])/60000,2) if p else 'N/A'}。" )
  local=[e for e in events if e['stream_id']==r['session']]; idx=next(i for i,e in enumerate(local) if e['gseq']==r['gseq'])
  table(['gseq','事件','证据摘要（不含正文）'],[[e['gseq'],e['type'],json.dumps({k:v for k,v in e['p'].items() if k in ['reason','code','message','status','tier','model','active_tier','revision_reason','run_id']},ensure_ascii=False)[:320]] for e in local[max(0,idx-4):idx+5]])
 say('### 专门缓存检查（native_items；聚合回合 cache_read>0 仍可能中间归零）')
 table(['gseq','会话','缓存检查 payload'],[[g,s,json.dumps(p,ensure_ascii=False)] for g,s,p in native_checks])
 say('### 模型/缓存告警')
 table(['gseq','会话','payload'],[[e['gseq'],e['stream_id'],json.dumps(e['p'],ensure_ascii=False)] for e in events if e['type']=='provider.warning'])
 for e in events:
  if e['type']=='provider.warning' and 'CACHE_MISS' in str(e['p']):
   local=[x for x in events if x['stream_id']==e['stream_id']]; i=local.index(e)
   say('缓存告警前后（同会话）：'+', '.join(str(x['gseq'])+':'+x['type'] for x in local[max(0,i-4):i+5]))
 say('## 6. 预取效果与成本')
 outcomes=[e for e in events if e['type']=='prefetch.outcome']; pc=[e for e in events if e['type']=='prefetch.completed']; oc=collections.Counter()
 for e in outcomes:oc.update(e['p'].get('counts',{}))
 say(f"prefetch.completed={len(pc)}，action 分布={dict(collections.Counter(e['p'].get('action') for e in pc))}；仅 {len(outcomes)} 条 outcome，不能推广到全部历史。")
 table(['口径','计数'],[[k,oc.get(k,0)] for k in ['covered','covered_used','miss','miss_file','redundant','unused','hit']])
 say('covered 是覆盖机会，covered_used 才是确认采纳；二者非互斥，不能相加当总量。旧 schema 的 hit 单列，不强行转换成 covered_used。')
 table(['gseq','会话','schema/mode','counts','子代理用量镜像（不重复计费）'],[[e['gseq'],e['stream_id'],str(e['p'].get('schema_version','legacy'))+'/'+e['p'].get('prefetch_mode','unknown'),json.dumps(e['p'].get('counts',{})),json.dumps(e['p'].get('subagent',{}).get('token_usage',{}))] for e in outcomes])
 stat_table([('预取子代理',[r for r in rows if r['purpose']=='预取子代理']),('防滑坡子代理',[r for r in rows if r['purpose']=='防滑坡子代理'])])
 say('新 agent 样本 covered_used=0：**已证实省掉的主模型重复读取为0**，不等于真实因果节省必为0。缺少无预取对照、被省工具输出的 token、注入摘要 token、每次 HTTP 请求计量，不能给出净节省美元或 ROI。旧 hit 表示主模型确实读取覆盖行段，不等于省掉读取。两次 agent 子代理 summary 均自述未执行工具、种子窗口为占位/无关线索；优先验证调查能力与可执行性，而非假设已节省昂贵主模型输入。')
 say('## 7. 决策 API、折叠与优先级建议')
 de=[e for e in events if e['type']=='decision.completed']
 table(['backend/phase','事件数'],[[str(k),v] for k,v in collections.Counter((e['p'].get('backend'),e['p'].get('phase')) for e in de).items()])
 say('attempt、completed、warm 不是三次独立生成，应按语义区分。当前 Gemini 事件没有模型 id 或 token，Gemini token=未知；其它非 Claude 若没有用量记录亦不得补0。')
 table(['折叠/激活 gseq','会话','reason','tokens_freed（估计窗口缩减）'],[[e['gseq'],e['stream_id'],e['p'].get('reason'),e['p'].get('tokens_freed','未记录')] for e in events if e['type']=='context.activated'])
 say('1. **先补计量和缓存正确性**：usage/run 未落表，决策/摘要没有 token；子代理镜像需要请求标识去重；尾剥离告警 gseq 668 已有明确归零证据。先保住已缓存前缀，保留逐 HTTP request 的 cache_read 与 TTL。')
 say('2. **PREFETCH-AGENT / DECIDE-NEXT ①⑥④**：先验调查子代理确实能用工具、结果可执行、covered_used 可观测，再调切片排名；不以 covered 或旧 hit 宣称省钱。两个 agent 样本不支持默认扩大开启。')
 say('3. **DECIDE-TIER** 是理论上直接影响单价的杠杆，但当前实例大多 Haiku，不能据此推算普遍 Opus 节约；按用户显式选择优先，回合前一次合并调用，禁止中途换档破坏缓存。')
 say('4. **DECIDE-NOTES / SQUASH / HANDOFF**：可能控制输入及缓存写，但本库尚无可靠因果净收益；先离线回放，记录重读和缓存失效后再评估。BASH-KEEP 先确认规则足够。')
 say('5. **EARLY-STOP** 会增加一轮生成，必须设最多一次与质量收益指标；SLUMP 限频并与防滑坡子代理成本对照。此处为分析建议，不变更 BACKLOG 已批准顺序（EARLY-STOP→TIER→NOTES→SLICE-RANK→BASH-KEEP→SLUMP→SQUASH→HANDOFF）。所有新增问题并入同次 API，默认关。')
 say('## 8. 可复跑方法与 SQL')
 say('脚本：D:/Harness/scripts/cost-profile.py（标准库）。脚本仅覆盖 --out 指向的报告；数据库始终 mode=ro。默认覆盖当前报告属于本分析输出，不涉及仓库源码。')
 say('~~~bash\npython -I D:/Harness/scripts/cost-profile.py --db C:/Users/user/.harness/data/database.sqlite --out D:/Harness/review/reports/cost-profile-2026-11-17.md\n~~~')
 say("""~~~sql
-- sqlite3 必须以只读 URI 打开：file:C:/Users/user/.harness/data/database.sqlite?mode=ro
SELECT name,sql FROM sqlite_master WHERE type='table';
SELECT type,count(*) FROM event GROUP BY type;
SELECT e.gseq,e.stream_id,e.run_id,b.inline_data
FROM event e JOIN blob b ON b.hash=json_extract(e.payload_json,'$.content_ref.blake3')
WHERE e.type='message.finalized' AND json_extract(e.payload_json,'$.role')='assistant';
SELECT gseq,stream_id,payload_json FROM event
WHERE type IN ('subagent.completed','prefetch.outcome','decision.completed');
SELECT id,model_id,active_tier FROM session;
~~~""")
 say('### 目标表结构（先读后查）')
 for n in ['usage','event','session','tier_binding','run']:say('~~~sql\n'+schema[n]+';\n~~~')
 dest=pathlib.Path(a.out);dest.parent.mkdir(parents=True,exist_ok=True);dest.write_text('\n'.join(out)+'\n',encoding='utf-8')
 print(json.dumps({'report':str(dest),'counts':counts,'usage_records':len(rows),'cost_usd_known':total['cost'],'cache_hit':rate(total),'zero_records':len(zero),'missing':missing,'top5':[{'gseq':r['gseq'],'session':r['session'],'model':r['model'],'purpose':r['purpose'],'usd':r['cost']} for r in ranked[:5]],'components':{k:sum(r['parts'].get(k,0) for r in rows) for k in ['input','cache_read','cache_write_5m','cache_write_1h','output']}},ensure_ascii=False))

if __name__=='__main__':main()
