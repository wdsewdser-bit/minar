#!/usr/bin/env python3
"""Read-only usage-based round costs. python -I scripts/prefetch-cost-stats.py DB --prices prices.json
Prices: exact provider/model -> input/output/cache_read/cache_write_5m/cache_write_1h USD/MTok.
No implicit prices, no NULL -> zero, no mirror billing. Groups are observational, NOT causal.
"""
import argparse, collections, json, sqlite3, statistics
from pathlib import Path
FIELDS = ('input_uncached', 'output_total', 'cache_read', 'cache_write_total', 'cache_write_5m', 'cache_write_1h')
def row_cost(row, prices):
    price = prices.get(str(row['provider_id']) + '/' + str(row['model_id']))
    if not price or row['source'] != 'reported' or any(row[k] is None for k in FIELDS):
        return None
    if any(not isinstance(price.get(k), (int, float)) or not 0 <= price[k] < float('inf') for k in ('input','output','cache_read','cache_write_5m','cache_write_1h')):
        return None
    if row['cache_write_5m'] + row['cache_write_1h'] != row['cache_write_total']:
        return None  # Unknown TTL is not secretly charged at 5m.
    return (row['input_uncached']*price['input'] + row['output_total']*price['output'] + row['cache_read']*price['cache_read'] + row['cache_write_5m']*price['cache_write_5m'] + row['cache_write_1h']*price['cache_write_1h']) / 1e6

def summarize(db, prices):
    events = collections.defaultdict(list)
    for r in db.execute("SELECT seq,stream_id,type,at_ms,payload_json FROM event ORDER BY seq"):
        events[r['stream_id']].append(dict(r, data=json.loads(r['payload_json'])))
    usage = [dict(r) for r in db.execute('SELECT u.*,r.session_id,r.started_at_ms,r.ended_at_ms FROM usage u JOIN run r ON r.id=u.run_id ORDER BY r.started_at_ms,u.request_key')]
    links = {}
    for es in events.values():
        for e in es:
            if e['type'] in ('prefetch.child_link','prefetch.turn_link'):
                links[e['data']['run_id']] = e['data']['input_id']
    rounds, assigned = [], set()
    for sid, es in events.items():
        starts = [i for i,e in enumerate(es) if e['type']=='input.enqueued']
        for idx, start in enumerate(starts):
            stop = starts[idx+1] if idx+1<len(starts) else len(es)
            scope, began = es[start:stop], es[start]['at_ms']
            end = es[stop]['at_ms'] if stop<len(es) else float('inf')
            # Input interval includes child runs before main run.started. Keep every step once.
            rows = [r for r in usage if r['session_id']==sid and r['purpose'] in ('main','prefetch') and (links[r['run_id']]==es[start]['data'].get('input_id') if r['run_id'] in links else began<=r['started_at_ms']<end)]
            assigned.update(r['id'] for r in rows)
            injected = any(e['type']=='prefetch.completed' and e['data'].get('action')=='prefetch' for e in scope)
            # Some schemas call the completion event prefetch.decision; timing is stable.
            input_id=es[start]['data'].get('input_id')
            timings=[e for e in es if e['type']=='prefetch.timing' and e['data'].get('input_id')==input_id] if input_id else []
            injected = any(e['data'].get('action')=='prefetch' for e in timings) if timings else injected or any(e['type']=='prefetch.timing' and not e['data'].get('input_id') and e['data'].get('action')=='prefetch' for e in scope)
            child = any(r['purpose']=='prefetch' for r in rows)
            group = 'agent' if child else 'local' if injected else 'none'
            costs = [row_cost(r,prices) for r in rows]
            totals = {k: sum(r[k] for r in rows) if rows and all(r[k] is not None for r in rows) else None for k in FIELDS}
            main = any(r['purpose']=='main' for r in rows)
            finished = [r['ended_at_ms'] for r in rows if r['purpose']=='main' and r['ended_at_ms'] is not None]
            rounds.append(dict(session_id=sid,input_id=es[start]['data'].get('input_id'),group=group,has_prefetch=group!='none',known_cost_usd=sum(c for c in costs if c is not None),cost_usd=sum(costs) if main and all(c is not None for c in costs) else None,tokens=totals,elapsed_ms=max(finished)-began if finished else None,usage=[dict(r,cost_usd=c) for r,c in zip(rows,costs)]))
    groups={}
    for name in ('none','local','agent','with_prefetch'):
        rs=[r for r in rounds if r['has_prefetch']] if name=='with_prefetch' else [r for r in rounds if r['group']==name]
        known=[r['cost_usd'] for r in rs if r['cost_usd'] is not None]
        elapsed=[r['elapsed_ms'] for r in rs if r['elapsed_ms'] is not None]
        groups[name]=dict(rounds=len(rs),priced_rounds=len(known),unknown_rounds=len(rs)-len(known),mean_cost_usd=statistics.mean(known) if known else None,median_cost_usd=statistics.median(known) if known else None,mean_elapsed_ms=statistics.mean(elapsed) if elapsed else None,tokens={k:sum(r['tokens'][k] for r in rs) if rs and all(r['tokens'][k] is not None for r in rs) else None for k in FIELDS})
    return dict(note='Observational cohorts, not a causal savings claim. Prices are supplied assumptions. Unknown counters/TTL/prices remain NULL. Decision API fees excluded (no usage rows). Queued/overlapping inputs need paired replay before causal comparison.',rounds=rounds,groups=groups,unassigned_usage_ids=[r['id'] for r in usage if r['purpose'] in ('main','prefetch') and r['id'] not in assigned])

def main():
    p=argparse.ArgumentParser(description=__doc__);p.add_argument('db');p.add_argument('--prices',required=True);p.add_argument('--output');a=p.parse_args()
    prices=json.loads(Path(a.prices).read_text(encoding='utf-8'))
    with sqlite3.connect(Path(a.db).resolve().as_uri()+'?mode=ro',uri=True) as db:
        db.row_factory=sqlite3.Row;db.execute('PRAGMA query_only=ON');report=summarize(db,prices)
    text=json.dumps(report,ensure_ascii=False,indent=2)
    if a.output: Path(a.output).write_text(text,encoding='utf-8')
    else: print(text)
if __name__=='__main__': main()
