#!/usr/bin/env python3
"""Read-only historical prefetch evaluation. Run with python -I. Keys stay in the shared Rust client.
Prepare labels independently with --prepare-only, then pass --labels JSON {gseq: bool}.
At most 100 samples; Rust evaluator bounds physical HTTP attempts. Never opens production Store.
"""
import argparse,json,pathlib,random,sqlite3,subprocess
p=argparse.ArgumentParser();p.add_argument('--db',required=True);p.add_argument('--out',required=True);p.add_argument('--limit',type=int,default=50);p.add_argument('--labels');p.add_argument('--prepare-only',action='store_true');p.add_argument('--no-key',action='store_true');a=p.parse_args()
if not 1<=a.limit<=100:p.error('limit must be 1..100')
out=pathlib.Path(a.out).resolve();out.mkdir(parents=True,exist_ok=True)
db=pathlib.Path(a.db).resolve();c=sqlite3.connect(db.as_uri()+'?mode=ro',uri=True);c.execute('PRAGMA query_only=ON')
rows=c.execute("SELECT gseq,stream_id,payload_json FROM event WHERE type='input.enqueued' ORDER BY gseq").fetchall()
labels=json.loads(pathlib.Path(a.labels).read_text(encoding='utf-8')) if a.labels else {}
recent={};samples=[]
for gseq,sid,raw in rows:
 d=json.loads(raw);text=d.get('text') or '\n'.join(b.get('text','') for b in d.get('blocks',[]) if b.get('type')=='text')
 if not text.strip():continue
 samples.append({'gseq':gseq,'text':text[:6000],'recent':recent.get(sid,[])[-2:],'files':[],'label':labels.get(str(gseq))})
 recent.setdefault(sid,[]).append(text[:2000])
c.close();random.Random(20261116).shuffle(samples);samples=sorted(samples[:a.limit],key=lambda x:x['gseq'])
path=out/'samples.json';path.write_text(json.dumps(samples,ensure_ascii=False,indent=2),encoding='utf-8')
print(json.dumps({'prepared':len(samples),'database_mode':'ro/query_only','samples':str(path)}))
if not a.prepare_only:
 root=pathlib.Path(__file__).resolve().parents[1]
 cmd=['cargo','run','-q','-p','harness-cli','--example','decision_eval','--',str(path),str(out/'results.json')]
 if a.no_key:cmd.append('--no-key')
 subprocess.run(cmd,cwd=root,check=True)
