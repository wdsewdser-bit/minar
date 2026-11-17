#!/usr/bin/env python3
"""预取效果离线统计（只读）。Prefetch outcome offline stats, read-only.

用法 / Usage:
  python -I scripts/prefetch-outcome-stats.py [DB] [--since-days N] [--session SID] [--json [PATH]]

DB 默认 ~/.harness/data/database.sqlite，以 file:...?mode=ro 只读打开，绝不写库。
DB defaults to ~/.harness/data/database.sqlite and is opened read-only via file:...?mode=ro.

统计来源 / Sources:
  - event 表 type='prefetch.outcome'：每回合注入切片的命中情况（hit/miss/unused/miss_file）。
  - event 表 type='decision.completed'：决策 API 的预取分数（prefetch 概率与文件分数）。
    审计里文件按 file_N 编号，离线无法恢复成路径；因此只给分数分布，用于调
    prefetch_threshold / relevance_threshold。file_N→path is not recoverable offline,
    so only the score distribution is reported for threshold tuning.
  - event 表 type='prefetch.timing'：只取 action 计数，说明放行/预取比例。

行段判定口径见 crates/server/src/prefetch_outcome.rs：整文件读取（无 start/end）按越界处理。
Verdict rules live in crates/server/src/prefetch_outcome.rs; whole-file reads count as out-of-slice.
"""
import argparse
import collections
import datetime
import json
import pathlib
import sqlite3
import sys

DEFAULT_DB = pathlib.Path.home() / ".harness" / "data" / "database.sqlite"
VERDICTS = ("hit", "miss", "unused", "miss_file")


def connect(path):
    """只读打开 sqlite；路径不存在直接报错，不创建空库。/ Open readonly; never create a file."""
    p = pathlib.Path(path).expanduser()
    if not p.is_file():
        sys.exit(f"database not found: {p}")
    conn = sqlite3.connect(p.resolve().as_uri() + "?mode=ro", uri=True)
    conn.execute("PRAGMA query_only=ON")
    return conn


def bucket():
    return {"turns": 0, "hit": 0, "miss": 0, "unused": 0, "miss_file": 0, "whole_file_reads": 0}


def add_outcome(acc, payload):
    counts = payload.get("counts") or {}
    for verdict in VERDICTS:
        acc[verdict] += int(counts.get(verdict) or 0)
    acc["whole_file_reads"] += int(payload.get("whole_file_reads") or 0)
    acc["turns"] += 1


def with_ratios(acc):
    """补上比例字段；分母为 0 时给 None 而不是伪造 0。/ Ratios; None when the denominator is 0."""
    prefetched = acc["hit"] + acc["miss"] + acc["unused"]
    out = dict(acc)
    for verdict in ("hit", "miss", "unused"):
        out[f"{verdict}_ratio"] = round(acc[verdict] / prefetched, 4) if prefetched else None
    out["precision"] = round(acc["hit"] / (acc["hit"] + acc["miss"]), 4) if acc["hit"] + acc["miss"] else None
    out["prefetched_files"] = prefetched
    return out


def score_summary(values):
    """分数分布：样本数、均值、分位数与 0.1 宽的直方图。/ Distribution with 0.1-wide buckets."""
    if not values:
        return {"samples": 0}
    ordered = sorted(values)
    def quantile(q):
        return ordered[min(len(ordered) - 1, int(round(q * (len(ordered) - 1))))]
    hist = collections.Counter()
    for v in ordered:
        edge = min(9, int(v * 10))
        hist[f"{edge / 10:.1f}-{(edge + 1) / 10:.1f}"] += 1
    return {
        "samples": len(ordered),
        "mean": round(sum(ordered) / len(ordered), 4),
        "p10": round(quantile(0.1), 4),
        "p50": round(quantile(0.5), 4),
        "p90": round(quantile(0.9), 4),
        "min": round(ordered[0], 4),
        "max": round(ordered[-1], 4),
        "histogram": {k: hist[k] for k in sorted(hist)},
    }


def day_of(at_ms):
    return datetime.datetime.fromtimestamp(at_ms / 1000).astimezone().date().isoformat()


def collect(conn, since_ms, only_session):
    overall = bucket()
    by_day = collections.defaultdict(bucket)
    by_session = collections.defaultdict(bucket)
    scores = {"prefetch": [], "files": []}
    prefetch_by_day = collections.defaultdict(list)
    actions = collections.Counter()
    rows = conn.execute(
        "SELECT stream_id, at_ms, payload_json FROM event WHERE type='prefetch.outcome' ORDER BY at_ms, seq"
    )
    for sid, at_ms, raw in rows:
        if at_ms < since_ms or (only_session and sid != only_session):
            continue
        payload = json.loads(raw)
        add_outcome(overall, payload)
        add_outcome(by_day[day_of(at_ms)], payload)
        add_outcome(by_session[sid], payload)
    rows = conn.execute(
        "SELECT stream_id, at_ms, payload_json FROM event WHERE type='decision.completed' ORDER BY at_ms, seq"
    )
    for sid, at_ms, raw in rows:
        if at_ms < since_ms or (only_session and sid and sid != only_session):
            continue
        try:
            payload = json.loads(raw)
        except ValueError:
            continue
        if payload.get("phase") != "completed" or payload.get("fallback"):
            continue
        result = payload.get("result") or {}
        answers = result.get("answers") or {}
        prefetch = answers.get("prefetch")
        if isinstance(prefetch, (int, float)):
            scores["prefetch"].append(float(prefetch))
            prefetch_by_day[day_of(at_ms)].append(float(prefetch))
        for key, value in answers.items():
            if key.startswith("file_") and isinstance(value, (int, float)):
                scores["files"].append(float(value))
    rows = conn.execute(
        "SELECT payload_json FROM event WHERE type='prefetch.timing' AND at_ms >= ?", (since_ms,)
    )
    for (raw,) in rows:
        try:
            action = json.loads(raw).get("action") or "unknown"
        except ValueError:
            continue
        actions[action] += 1
    return {
        "overall": with_ratios(overall),
        "by_day": {k: with_ratios(v) for k, v in sorted(by_day.items())},
        "by_session": {k: with_ratios(v) for k, v in sorted(by_session.items())},
        "decision_scores": {
            "prefetch_probability": score_summary(scores["prefetch"]),
            "file_scores": score_summary(scores["files"]),
            "prefetch_probability_by_day": {
                k: score_summary(v) for k, v in sorted(prefetch_by_day.items())
            },
            "note": "file_N ids cannot be mapped back to paths offline; use the distribution only.",
        },
        "prefetch_timing_actions": dict(sorted(actions.items())),
    }


def fmt_ratio(value):
    return "   -  " if value is None else f"{value:.3f}"


def print_text(summary):
    print("== 总体 / overall")
    o = summary["overall"]
    print(
        f"turns={o['turns']} prefetched_files={o['prefetched_files']} "
        f"hit={o['hit']}({fmt_ratio(o['hit_ratio'])}) miss={o['miss']}({fmt_ratio(o['miss_ratio'])}) "
        f"unused={o['unused']}({fmt_ratio(o['unused_ratio'])}) precision={fmt_ratio(o['precision'])} "
        f"miss_file={o['miss_file']} whole_file_reads={o['whole_file_reads']}"
    )
    print("\n== 按天 / by day")
    print(f"{'day':12} {'turns':>5} {'hit':>5} {'miss':>5} {'unused':>6} {'mfile':>6} {'prec':>6}")
    for day, b in summary["by_day"].items():
        print(f"{day:12} {b['turns']:5} {b['hit']:5} {b['miss']:5} {b['unused']:6} {b['miss_file']:6} {fmt_ratio(b['precision']):>6}")
    print("\n== 按会话 / by session")
    print(f"{'session':24} {'turns':>5} {'hit':>5} {'miss':>5} {'unused':>6} {'mfile':>6} {'prec':>6}")
    for sid, b in summary["by_session"].items():
        print(f"{sid[:24]:24} {b['turns']:5} {b['hit']:5} {b['miss']:5} {b['unused']:6} {b['miss_file']:6} {fmt_ratio(b['precision']):>6}")
    scores = summary["decision_scores"]
    print("\n== 决策分数分布 / decision score distribution")
    print(f"prefetch_probability: {json.dumps(scores['prefetch_probability'], ensure_ascii=False)}")
    print(f"file_scores:          {json.dumps(scores['file_scores'], ensure_ascii=False)}")
    print(f"timing actions:       {json.dumps(summary['prefetch_timing_actions'], ensure_ascii=False)}")


def main():
    parser = argparse.ArgumentParser(description="Read-only prefetch outcome stats / 预取效果只读统计")
    parser.add_argument("db", nargs="?", default=str(DEFAULT_DB), help="sqlite 路径 / database path")
    parser.add_argument("--since-days", type=int, default=0, help="只看最近 N 天，0 表示全部 / last N days")
    parser.add_argument("--session", help="只统计某个会话 / restrict to one session id")
    parser.add_argument("--json", nargs="?", const="-", help="输出 JSON 到文件或标准输出 / JSON path or -")
    args = parser.parse_args()
    if args.since_days < 0:
        parser.error("--since-days must be >= 0")
    since_ms = 0
    if args.since_days:
        since = datetime.datetime.now().astimezone() - datetime.timedelta(days=args.since_days)
        since_ms = int(since.timestamp() * 1000)
    conn = connect(args.db)
    try:
        summary = collect(conn, since_ms, args.session)
    finally:
        conn.close()
    summary["database"] = str(pathlib.Path(args.db).expanduser().resolve())
    summary["read_only"] = True
    if args.json:
        text = json.dumps(summary, ensure_ascii=False, indent=2)
        if args.json == "-":
            print(text)
        else:
            pathlib.Path(args.json).write_text(text + "\n", encoding="utf-8")
            print(f"wrote {args.json}")
    else:
        print_text(summary)


if __name__ == "__main__":
    main()
