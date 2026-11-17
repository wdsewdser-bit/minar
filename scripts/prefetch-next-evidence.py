"""Compact offline acceptance evidence, including every usage row and tool names. Read-only DB."""
import json,sys,sqlite3
from pathlib import Path
p=Path(sys.argv[1]);report=json.loads((p/'report.json').read_text(encoding='utf-8'))
with sqlite3.connect((p/'data/database.sqlite').resolve().as_uri()+'?mode=ro',uri=True) as c:
 c.execute('PRAGMA query_only=ON')
 rows=[]
 for r in report['results']:
  events=[(t,json.loads(payload)) for t,payload in c.execute('SELECT type,payload_json FROM event WHERE stream_id=? ORDER BY seq',(r['session_id'],))]
  main=False;tools=[];text=[]
  for t,d in events:
   if t=='run.started':main=True
   if main and t=='tool.state' and d.get('state')=='running':tools.append(d.get('name'))
   if main and t=='message.finalized' and d.get('role')=='assistant':text.append(d.get('text',''))
  rows.append(dict(scenario=r['scenario'],attempt=r.get('attempt',1),session_id=r['session_id'],decision=None if not r['decision'] else dict(fallback=r['decision']['fallback'],reason=r['decision']['reason'],result=r['decision']['result']),cost_gate=r['cost_gate'],dispatched=r['dispatched'],timed_out=(r.get('subagent') or {}).get('timed_out'),skipped=r['skipped'],action=(r.get('timing') or {}).get('action'),prefetch_ms=(r.get('timing') or {}).get('total_ms'),main_status=r['main_status'],main_tools=tools,cost_usd=r['cost_usd'],known_cost_usd=r['known_cost_usd'],tokens=r['tokens'],usage=[{k:u.get(k) for k in ('request_key','purpose','source','provider_id','model_id','input_uncached','output_total','cache_read','cache_write_total','cache_write_5m','cache_write_1h','cost_usd')} for u in r['usage']]))
 print(json.dumps(dict(test_root=str(p),port=18821,prices=report['prices'],rounds=rows,groups=report['costs']['groups'],unassigned_usage_ids=report['costs']['unassigned_usage_ids']),ensure_ascii=False,indent=2))
