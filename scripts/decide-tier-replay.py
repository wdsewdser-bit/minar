"""Read-only historical user replay through the SAME Rust decision backend as live."""
import argparse, collections, json, pathlib, sqlite3, subprocess

def extract(database, limit):
    c=sqlite3.connect(database.resolve().as_uri()+'?mode=ro',uri=True)
    c.execute('PRAGMA query_only=ON')
    rows=[]
    try:
        for gseq,sid,seq,raw in c.execute("SELECT gseq,stream_id,seq,payload_json FROM event WHERE type='input.enqueued' ORDER BY gseq DESC LIMIT ?",(limit,)):
            data=json.loads(raw)
            blob=c.execute('SELECT inline_data,relpath FROM blob WHERE hash=?',(data.get('content_ref',{}).get('blake3',''),)).fetchone()
            text=data.get('text','')
            if blob:
                text=bytes(blob[0]).decode('utf-8') if blob[0] is not None else (database.parent/blob[1]).read_text(encoding='utf-8')
            # Bound by next input, never use current session.active_tier as historical truth.
            nxt=c.execute("SELECT MIN(seq) FROM event WHERE stream_id=? AND seq>? AND type='input.enqueued'",(sid,seq)).fetchone()[0]
            runs=c.execute("SELECT run_id,payload_json FROM event WHERE stream_id=? AND seq>? AND (? IS NULL OR seq<?) AND type='run.started' ORDER BY seq",(sid,seq,nxt,nxt)).fetchall()
            actual=json.loads(runs[0][1]).get('tier') if len(runs)==1 else None
            prior=c.execute("SELECT body_hash FROM message WHERE session_id=? AND role='assistant' AND finalized_seq<? AND complete=1 ORDER BY finalized_seq DESC LIMIT 1",(sid,seq)).fetchone()
            assistant_tail=''
            if prior:
                b=c.execute('SELECT inline_data,relpath FROM blob WHERE hash=?',(prior[0],)).fetchone()
                if b:
                    body=bytes(b[0]) if b[0] is not None else (database.parent/b[1]).read_bytes()
                    msg=json.loads(body);assistant_tail='\n'.join(block.get('text','') for block in msg.get('blocks',[]) if block.get('type')=='text')[-1500:]
            rows.append(dict(gseq=gseq,session_id=sid,text=text,assistant_tail=assistant_tail,actual=actual,actual_effort=json.loads(runs[0][1]).get("thinking") if len(runs)==1 else None,run_id=runs[0][0] if len(runs)==1 else None))
    finally:
        c.close()
    return list(reversed(rows))

def main():
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument('--database',type=pathlib.Path,default=pathlib.Path('C:/Users/user/.harness/data/database.sqlite'))
    p.add_argument('--limit',type=int,default=100)
    p.add_argument('--runner',type=pathlib.Path,required=True)
    p.add_argument('--output',type=pathlib.Path,default=pathlib.Path('review/reports/decide-tier-replay-2026-11-17.md'))
    a=p.parse_args();samples=extract(a.database,a.limit)
    r=subprocess.run([str(a.runner.resolve())],input=json.dumps(samples,ensure_ascii=False),text=True,encoding='utf-8',capture_output=True,check=True)
    results=[json.loads(s) for s in r.stdout.splitlines() if s.strip()];assert len(results)==2*len(samples)
    lines=['# DECIDE-TIER / EFFORT 只读回放 · 2026-11-17','',
      f'- 只读来源：{a.database}；URI mode=ro + query_only，blob 只读，不启动生产实例或写生产配置/key 状态。',
      f'- 最近最多 {a.limit} 条 input.enqueued，实际 {len(samples)}；每条分别回放 tier / effort 两种互斥模式。',
      '- 线上每阶段一次：mode 对应相对 choice + confidence 与 prefetch 合并；离线两种模式各一次，3000ms 超时。',
      '- 输入：当前值、用户消息前 8000 字符、上一条 assistant 回复尾部最多 1500 字符。不含工具/账本；当前值用历史实际值作代理，无法恢复防滑坡保护计数。历史大多是验收代理测试题，代表性有限。实际值取输入区间唯一 run.started，不用当前会话值倒填。',
      '- 输出相对 keep/up/down + confidence；升需 0.6、降需 0.85，未达阈值保持。报告同时列原始方向与阈值后的绝对建议；API 自报置信度未经校准，不代表统计准确率。',
      '- 默认 auto_tier=false、auto_tier_mode=effort；选择器必须明确为自动才加问题和采纳；手动值锁定。自动失败回保存的基准（默认上次手选）；新建会话继承上次自动/手动及基准。',
      '- 模型/provider 变化一定破坏缓存；同模型仅 effort 改变，Claude/GPT 订阅无损自由升降，第三方/AGY 保守：默认连续两次同一降建议，0 只升不降。未知模型/AGY 无独立 effort 协议时保留现状并记录 unsupported_effort。',
      '- 自动调节仅在回合起点生效，不改历史前缀；大缓存需要交接时拒绝自动切换。重启清空降计数（保守）。','']
    distributions={}
    by_id={s['gseq']:s for s in samples}
    for mode in ['tier','effort']:
        items=[r for r in results if r['mode']==mode]
        directions=collections.Counter(r.get("direction") or "unavailable" for r in items)
        lines += [f"## {mode} 原始相对建议分布", "", str(dict(directions)), ""]
        counts=collections.Counter(r['suggested'] or 'unavailable' for r in items);distributions[mode]=dict(counts)
        comparison=collections.Counter((r['actual'] or 'unknown',r['suggested'] or 'unavailable') for r in items)
        lines += [f'## {mode} 建议分布','', '| 建议 | 数量 |','|---|---:|']
        levels=['low','med','high','unavailable'] if mode=='tier' else ['off','low','medium','high','xhigh','unavailable']
        lines += [f'| {k} | {counts[k]} |' for k in levels]
        lines += ['', '### 与历史实际值对比','', '| 实际 | 建议 | 数量 |','|---|---|---:|']
        lines += [f'| {x} | {y} | {n} |' for (x,y),n in sorted(comparison.items())]
        lines += ['', '### 分歧 / 不合理候选','', '历史值非金标准，以下仅是需人工审计的分歧。','']
        examples=[r for r in items if r['suggested'] is not None and (r['actual']!=r['suggested'] or r['reason']=='below_confidence_keep')][:8]
        for result in examples:
            sample=by_id[result['gseq']]
            lines += [f"#### gseq {sample['gseq']}：实际 {result['actual']} → 建议 {result['suggested']}，难度 {result['score']}",'','~~~~text',sample['text'][:1000],'~~~~','']
        lines += ['', '### 全部判定','', '| gseq | 实际 | 建议 | 难度 | ms | 原因 |','|---|---|---|---:|---:|---|']
        lines += [f"| {r['gseq']} | {r['actual']} | {r['suggested']} | {r['score']} | {r['duration_ms']} | {r['reason']} |" for r in items]
    a.output.parent.mkdir(parents=True,exist_ok=True);a.output.with_suffix(".json").write_text(json.dumps(results,ensure_ascii=False,indent=2),encoding="utf-8");a.output.write_text('\n'.join(lines)+'\n',encoding='utf-8')
    print(json.dumps(dict(samples=len(samples),distribution=distributions,report=str(a.output)),ensure_ascii=False))
if __name__=='__main__':main()
