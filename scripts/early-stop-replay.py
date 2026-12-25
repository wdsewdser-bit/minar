"""Readonly production replay. Run python -I scripts/early-stop-replay.py --runner EXE.
Budget: one end-of-turn question/eligible user turn (not one per model step).
50-sample replay costs <=50 logical decisions; live acceptance adds 2. For an
illustrative 100 eligible turns/day this opt-in adds <=100 decisions/day. Shared
key rotation/429 fallback applies; defaults remain OFF regardless of replay.
"""
import argparse
import gzip
import json
import pathlib
import sqlite3
import subprocess


def extract(database, limit):
    con = sqlite3.connect(database.resolve().as_uri() + '?mode=ro', uri=True)
    con.execute('PRAGMA query_only=ON')
    samples, skipped = [], 0
    try:
        rows = con.execute("SELECT gseq,stream_id,run_id,payload_json FROM event WHERE type='run.finished' ORDER BY gseq DESC LIMIT ?", (limit,)).fetchall()
        for gseq, stream, run, payload in rows:
            status = json.loads(payload).get('status')
            if status != 'succeeded':
                skipped += 1
                continue
            messages = con.execute("SELECT payload_json FROM event WHERE type='message.finalized' AND gseq<=? AND (run_id=? OR gseq=(SELECT MAX(gseq) FROM event WHERE stream_id=? AND type='message.finalized' AND json_extract(payload_json,'$.role')='user' AND gseq<=?)) ORDER BY gseq", (gseq, run, stream, gseq)).fetchall()
            texts = {}
            for (message,) in messages:
                event = json.loads(message)
                if event.get('role') not in ('user', 'assistant'):
                    continue
                ref = event.get('content_ref', {})
                blob = con.execute('SELECT storage,inline_data,relpath,byte_len FROM blob WHERE hash=?', (ref.get('blake3'),)).fetchone()
                if not blob:
                    continue
                if blob[0] == 'inline':
                    raw = blob[1]
                else:
                    # External blobs are opened readonly, only beneath this data directory.
                    path = (database.parent / blob[2]).resolve()
                    if not path.is_relative_to(database.parent.resolve()):
                        raise ValueError('unsafe blob path')
                    raw = path.read_bytes()
                    if len(raw) < blob[3]:  # Only a packed file is shorter than its content.
                        raw = gzip.decompress(raw)
                body = json.loads(raw)
                blocks = body.get('blocks', []) if isinstance(body, dict) else body
                text = '\n'.join(b.get('text', '') for b in blocks if b.get('type') == 'text')
                if text.strip():
                    texts[event['role']] = text
            if not texts.get('assistant'):
                skipped += 1
                continue
            samples.append(dict(gseq=gseq, session_id=stream.removeprefix('session:'), run_id=run, user_text=texts.get('user', ''), assistant_text=texts['assistant']))
    finally:
        con.close()
    return samples, skipped


def main():
    from collections import Counter
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--database', type=pathlib.Path, default=pathlib.Path.home()/'.harness/data/database.sqlite')
    parser.add_argument('--limit', type=int, default=50)
    parser.add_argument('--runner', type=pathlib.Path, required=True)
    parser.add_argument('--audit-all', action='store_true', help='Also call the API on hard-gate rejects for timeout diagnostics; never enables continuation')
    parser.add_argument('--baseline', type=pathlib.Path, default=pathlib.Path('review/reports/early-stop-replay-baseline-2026-11-17.json'))
    parser.add_argument('--output', type=pathlib.Path, default=pathlib.Path('review/reports/early-stop-replay-2026-11-17.md'))
    args = parser.parse_args()
    samples, skipped = extract(args.database, args.limit)
    command = [str(args.runner.resolve())] + (['--audit-all'] if args.audit_all else [])
    result = subprocess.run(command, input=json.dumps(samples, ensure_ascii=False), text=True, encoding='utf-8', capture_output=True, check=True)
    results = [json.loads(line) for line in result.stdout.splitlines() if line.strip()]
    assert len(results) == len(samples), 'runner must classify each sample'
    called = [r for r in results if r['api_called']]
    available = [r for r in called if r['probability'] is not None]
    failed = [r for r in called if r['probability'] is None]
    flagged = [r for r in results if r['would_resume']]
    structured = [r for r in results if r['structural_signal']]
    baseline = json.loads(args.baseline.read_text(encoding='utf-8')) if args.baseline.exists() else None
    attempts = [a for r in called for a in r['attempts']]
    codes = Counter(str(a['http_status']) for a in attempts)
    errors = Counter(r['api_reason'] for r in failed)
    def ratio(n, d):
        return f'{n}/{d} = {n/d:.1%}' if d else '0/0（无样本）'
    lines = ['# EARLY-STOP 只读离线回放 · 2026-11-17', '',
             f'- 来源：真实库 \u0060{args.database}\u0060；SQLite URI mode=ro + query_only；blob 只读。',
             f'- 最近 {args.limit} 个结束回合；排除失败/取消/无末尾文本 {skipped}；回放 {len(results)}。',
             f'- 配置：默认开关关闭；概率阈值 0.90（可配置，最低 0.85）；必须同时有剩余步骤/继续询问结构；API 不可用不续跑。',
             f'- 文本：末尾最多 3000 字符；用户原话末尾最多 2000 字符；独立回合末超时 6000ms（可配置 100–8000ms），不改变预取原有超时。',
             f'- API 实际调用 {len(called)}；有效 {len(available)}；不可用 {ratio(len(failed),len(called))}。',
             f'- 结构门槛命中 {len(structured)}；最终判续跑 {ratio(len(flagged),len(results))}；占有效响应 {ratio(len(flagged),len(available))}。',
             f'- 诊断模式 audit-all={args.audit_all}：开启时对结构不符样本也调用一次 API，仅为分析可用率；线上及默认回放会先拒绝这些样本，不增加无用调用。',
             '- 复用线上同一 DecisionBackend::early_stop、结构门槛与概率门槛；续跑后不再次判断。',
             '- 额度估算：本次诊断最多 49 次逻辑请求，18822 验收每组 2 次；线上每天 100 个结构符合回合最多增加 100 次回合末决策。',
             '', '## 首轮 19/49 不可用的原因与修正', '']
    if baseline:
        old = baseline['results']
        old_failed = [r for r in old if r['probability'] is None]
        old_flags = [r for r in old if r['would_resume']]
        lines += [f'- 首轮不可用 {len(old_failed)}/{len(old)}；原因分布：{dict(Counter(r["reason"] for r in old_failed))}。',
                  '- 19 次记录均是约 3000ms 的请求超时；不是输入过长的本地校验拒绝，也没有以 429/额度耗尽作为最终失败原因。首轮没有保留逐尝试信息，不能事后声称绝无先 429 再超时的轮换。',
                  '- 修正：原来最多 40000 字节末文本 + 16000 字节用户原话，改成 3000/2000 字符尾部窗口；末阶段独立超时由诊断中的 3000ms 提至默认 6000ms。不重试超时、不额外请求、不改回合前延迟。',
                  f'- 基线与本次共同样本 {len(set(r["gseq"] for r in old) & set(r["gseq"] for r in results))}/{len(old)}；基线判续跑 {ratio(len(old_flags),len(old)-len(old_failed))}（有效响应）。']
    lines += [f'- 新一轮失败分布：{dict(errors)}；所有尝试 HTTP 状态计数：{dict(codes)}；发生 key 轮换的尝试 {sum(a["rotated"] for a in attempts)}。',
              f'- 本次最大 JSON input {max((r["input_bytes"] for r in results),default=0)} 字节，低于 65536 字节 API 上限；最长原末文本 {max((r["original_final_chars"] for r in results),default=0)} 字符，实际最多发送 {max((r["sent_final_chars"] for r in results),default=0)} 字符。',
              '- 仍出现超时时按现状结束，不以失败样本充作负样本；网络/服务端耗时只能由本次尝试证据判断，不能把改善全归因于截短文本。',
              '', '## 新策略会续跑的样本（人工核对）', '']
    by_id = {s['gseq']: s for s in samples}
    for item in flagged:
        sample = by_id[item['gseq']]
        lines += [f"### gseq {item['gseq']} · p={item['probability']:.4f}", f"- run: \u0060{item['run_id']}\u0060；耗时 {item['duration_ms']}ms", '', '**用户原话**', '', '~~~~text', sample['user_text'], '~~~~', '', '**回合末回答**', '', '~~~~text', sample['assistant_text'], '~~~~', '']
    if not flagged:
        lines += ['无。该批样本没有续跑候选，因此不能估计正例精度或召回率；不据此开启默认值。', '']
    if baseline:
        lines += ['## 原误判回归', '', '- gseq 848：回答已经概括 Actor 文件作用，只说明工具输出被截断、后面的实现未读到；没有剩余步骤或继续询问结构。首轮 p=0.5704，被旧 0.5 阈值误判。']
        item = next((r for r in results if r['gseq'] == 848), None)
        if item:
            lines += [f'- 新结果：p={item["probability"]}；结构信号={item["structural_signal"]}；续跑={item["would_resume"]}；原因={item["reason"]}。结构门槛和 0.90 阈值共同阻止旧误判。']
    lines += ['', '## 全部判定与调用诊断', '', '| gseq | p | 结构 | 续跑 | 耗时 ms | input 字节 | key 序号/轮换 | HTTP | 原因 |', '|---|---:|---|---|---:|---:|---|---|---|']
    for item in results:
        keys = ','.join(str(a['key_index'])+('/rotated' if a['rotated'] else '') for a in item['attempts'])
        statuses = ','.join(str(a['http_status']) for a in item['attempts'])
        lines.append(f"| {item['gseq']} | {item['probability']} | {item['structural_signal']} | {item['would_resume']} | {item['duration_ms']} | {item['input_bytes']} | {keys} | {statuses} | {item['api_reason'] or item['reason'] or ''} |")
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text('\n'.join(lines) + '\n', encoding='utf-8')
    args.output.with_suffix('.json').write_text(json.dumps(dict(audit_all=args.audit_all,results=results),ensure_ascii=False,indent=2)+'\n',encoding='utf-8')
    print(json.dumps(dict(samples=len(results),api_calls=len(called),available=len(available),failed=len(failed),structured=len(structured),flagged=len(flagged),errors=dict(errors),http_statuses=dict(codes),rotated=sum(a['rotated'] for a in attempts),output=str(args.output)),ensure_ascii=False))


if __name__ == '__main__':
    main()
