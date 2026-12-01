#!/usr/bin/env python3
"""Read-only event/blob evidence; stdout only, no service or transcript access."""
import argparse, collections, datetime, json, pathlib, sqlite3

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('--db', default=pathlib.Path.home()/'.harness/data/database.sqlite')
    a = ap.parse_args()
    c = sqlite3.connect(pathlib.Path(a.db).resolve().as_uri() + '?mode=ro', uri=True)
    c.row_factory = sqlite3.Row
    c.execute('PRAGMA query_only=ON')
    c.execute('BEGIN')
    schema = {r['name']: r['sql'] for r in c.execute("SELECT name,sql FROM sqlite_master WHERE type='table'")}
    assert all(n in schema for n in ['event', 'blob', 'usage', 'run'])
    events = [dict(r) for r in c.execute('SELECT * FROM event ORDER BY gseq')]
    sid = next(e['stream_id'] for e in events if e['stream_id'].startswith('ses_a1fc0520'))
    docs, checks, strips, usages, missing = {}, [], [], [], []
    for e in events:
        e['p'] = json.loads(e['payload_json'])
        if e['type'] != 'message.finalized':
            continue
        h = e['p'].get('content_ref', {}).get('blake3')
        b = c.execute('SELECT storage,inline_data FROM blob WHERE hash=?', (h,)).fetchone()
        if not b or b['storage'] != 'inline':
            continue
        try:
            d = json.loads(b['inline_data'])
        except (ValueError, TypeError):
            missing.append(e['gseq'])
            continue
        docs[e['gseq']] = d
        ns = d.get('native_items', []) if isinstance(d, dict) else []
        models = sorted({n['payload'].get('model') for n in ns if n.get('kind') == 'actual_model'} - {None})
        for n in ns:
            base = dict(gseq=e['gseq'], session=e['stream_id'], run=e['run_id'], at_ms=e['at_ms'])
            if n.get('kind') == 'tail_strip_cache_check': checks.append(dict(base, payload=n['payload']))
            if n.get('kind') == 'tail_stripped': strips.append(dict(base, payload=n['payload']))
            if n.get('kind') == 'token_usage': usages.append(dict(base, models=models, payload=n['payload']))
    counts = {n: c.execute('SELECT count(*) FROM [' + n + ']').fetchone()[0] for n in ['usage', 'run', 'event']}
    c.rollback()
    c.close()
    local = []
    for e in events:
        if e['stream_id'] != sid or not 630 <= e['gseq'] <= 700: continue
        p = dict(e['p'])
        d = docs.get(e['gseq'])
        item = dict(gseq=e['gseq'], type=e['type'], run=e['run_id'], at_ms=e['at_ms'], payload=p)
        if isinstance(d, dict):
            item['doc_keys'] = list(d)
            item['native_items'] = [n for n in d.get('native_items', []) if n.get('kind') in ['token_usage', 'actual_model', 'tail_stripped', 'tail_strip_cache_check', 'claude_turn_summary']]
            item['native_kinds'] = dict(collections.Counter(n.get('kind') for n in d.get('native_items', [])))
            item['blocks_summary'] = [{k:v for k,v in x.items() if k not in ['text','content','input']} for x in d.get('blocks', []) if isinstance(x,dict)]
            if e['p'].get('role') == 'system': item['system_blocks'] = d.get('blocks', [])
        local.append(item)
    warnings = [dict(gseq=e['gseq'],session=e['stream_id'],payload=e['p']) for e in events if e['type']=='provider.warning' and ('STRIP' in str(e['p']) or 'CACHE' in str(e['p']))]
    # Both historical warning and newer native check representations are retained; count distinct pairs.
    zero_pairs = {(x['session'],x['gseq']) for x in checks if x['payload'].get('nextCacheRead') == 0}
    warn_zero = [x for x in warnings if 'TAIL_STRIP_CACHE_MISS_DEGRADED' in str(x['payload']) and 'cache_read (0)' in str(x['payload'])]
    same_model_drops = []
    previous = {}
    for u in usages:
        key = (u['session'], tuple(u['models']))
        old = previous.get(key)
        if old and old['payload'].get('cache_read_tokens',0)>0 and u['payload'].get('cache_read_tokens')==0:
            same_model_drops.append(dict(before=old, after=u))
        previous[key] = u
    print(json.dumps(dict(snapshot=dict(max_gseq=max(e['gseq'] for e in events),counts=counts,query_only=True),session=sid,local=local,checks=checks,strips=strips,warnings=warnings,usages_target=[u for u in usages if u['session']==sid],same_model_aggregate_zero_drops=same_model_drops,all_aggregate_zero=[u for u in usages if u['payload'].get('cache_read_tokens')==0],counts=dict(checks=len(checks),check_zero=len(zero_pairs),warning_zero=len(warn_zero),strip_native=len(strips),missing_json=missing)),ensure_ascii=True,indent=2))

if __name__ == '__main__': main()
