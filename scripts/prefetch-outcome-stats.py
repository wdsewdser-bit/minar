#!/usr/bin/env python3
"""预取效果离线统计（只读）。Prefetch outcome offline stats, read-only.

用法 / Usage:
  python -I scripts/prefetch-outcome-stats.py [DB] [--since-days N] [--session SID] [--json [PATH]]

DB 默认 ~/.harness/data/database.sqlite，以 file:...?mode=ro 只读打开，绝不写库。
DB defaults to ~/.harness/data/database.sqlite and is opened read-only via file:...?mode=ro.

统计来源 / Sources:
  - event 表 type='prefetch.outcome'：每回合注入切片的判定。
    - schema_version=2：covered（covered_used + unused）、redundant_read、miss、miss_file。
    - v1（无 schema_version）：hit 记为 redundant，unused 记为 covered 但不拆分 used/unused。
    口径见 crates/server/src/prefetch_outcome.rs。
  - event 表 type='decision.completed'：决策 API 的预取分数分布。
    phase='warm' 是预连接预热审计，没有分数，必须排除。
    phase='warm' is pre-warm audit traffic without scores and is excluded.
    审计里文件按 file_N 编号，离线无法恢复成路径；因此只给分数分布，用于调
    prefetch_threshold / relevance_threshold。
  - event 表 type='prefetch.timing'：只取 action 计数，说明放行/预取比例。
"""
import argparse
import collections
import datetime
import json
import pathlib
import sqlite3
import sys

DEFAULT_DB = pathlib.Path.home() / ".harness" / "data" / "database.sqlite"
COUNTERS = ("covered", "covered_used", "covered_unused", "covered_unsplit", "redundant", "miss", "miss_file")


def connect(path):
    """只读打开 sqlite；路径不存在直接报错，不创建空库。/ Open readonly; never create a file."""
    p = pathlib.Path(path).expanduser()
    if not p.is_file():
        sys.exit(f"database not found: {p}")
    conn = sqlite3.connect(p.resolve().as_uri() + "?mode=ro", uri=True)
    conn.execute("PRAGMA query_only=ON")
    return conn


def bucket():
    acc = {name: 0 for name in COUNTERS}
    acc["turns"] = 0
    acc["whole_file_reads"] = 0
    acc["subagent_runs"] = 0
    acc["subagent_timeouts"] = 0
    acc["subagent_duration_ms_sum"] = 0
    acc["subagent_duration_samples"] = 0
    acc["subagent_tokens_sum"] = 0
    acc["subagent_token_samples"] = 0
    return acc


def normalize(payload):
    """把 v1/v2 载荷归一成同一组计数。/ Normalize v1 and v2 payloads to one counter set."""
    counts = payload.get("counts") or {}
    raw_version = payload.get("schema_version")
    version = int(raw_version) if isinstance(raw_version, (int, float)) else 1
    if version >= 2:
        used = int(counts.get("covered_used") or 0)
        unused = int(counts.get("unused") or 0)
        covered = int(counts.get("covered") or (used + unused))
        redundant = int(counts.get("redundant") or 0)
        unsplit = max(0, covered - used - unused)
    else:
        # v1: hit 等于“重复读取”，unused 归到 covered，但没有证据拆分。
        # v1: hit maps to redundant, unused maps to covered with no used/unused split.
        covered = int(counts.get("unused") or 0)
        used = 0
        unused = 0
        unsplit = covered
        redundant = int(counts.get("hit") or 0)
    return {
        "covered": covered,
        "covered_used": used,
        "covered_unused": unused,
        "covered_unsplit": unsplit,
        "redundant": redundant,
        "miss": int(counts.get("miss") or 0),
        "miss_file": int(counts.get("miss_file") or 0),
    }


def add_outcome(acc, payload):
    normalized = normalize(payload)
    for name, value in normalized.items():
        acc[name] += value
    acc["whole_file_reads"] += int(payload.get("whole_file_reads") or 0)
    acc["turns"] += 1
    sub = payload.get("subagent")
    if isinstance(sub, dict):
        acc["subagent_runs"] += 1
        if sub.get("timed_out"):
            acc["subagent_timeouts"] += 1
        dur = sub.get("duration_ms")
        if isinstance(dur, (int, float)):
            acc["subagent_duration_ms_sum"] += int(dur)
            acc["subagent_duration_samples"] += 1
        usage = sub.get("token_usage")
        if isinstance(usage, dict):
            total_tok = (
                int(usage.get("input_tokens") or 0)
                + int(usage.get("output_tokens") or 0)
                + int(usage.get("cache_read_tokens") or 0)
                + int(usage.get("cache_write_tokens") or 0)
            )
            acc["subagent_tokens_sum"] += total_tok
            acc["subagent_token_samples"] += 1


def with_ratios(acc):
    """补上比例字段；分母为 0 时给 None，不伪造 0。/ Ratios; None when the denominator is 0."""
    judged = acc["covered"] + acc["redundant"] + acc["miss"]
    out = dict(acc)
    for name, value in (("covered", acc["covered"]), ("redundant", acc["redundant"]), ("miss", acc["miss"])):
        out[f"{name}_ratio"] = round(value / judged, 4) if judged else None
    out["covered_used_share"] = (
        round(acc["covered_used"] / acc["covered"], 4) if acc["covered"] else None
    )
    out["prefetched_files"] = judged
    out["subagent_timeout_rate"] = (
        round(acc["subagent_timeouts"] / acc["subagent_runs"], 4)
        if acc["subagent_runs"]
        else None
    )
    out["subagent_avg_duration_ms"] = (
        round(acc["subagent_duration_ms_sum"] / acc["subagent_duration_samples"], 2)
        if acc["subagent_duration_samples"]
        else None
    )
    out["subagent_avg_tokens"] = (
        round(acc["subagent_tokens_sum"] / acc["subagent_token_samples"], 1)
        if acc["subagent_token_samples"]
        else None
    )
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
    warm_events = 0
    rows = conn.execute(
        "SELECT stream_id, at_ms, payload_json FROM event WHERE type='prefetch.outcome' ORDER BY at_ms, seq"
    )
    for sid, at_ms, raw in rows:
        if at_ms < since_ms or (only_session and sid != only_session):
            continue
        try:
            payload = json.loads(raw)
        except ValueError:
            continue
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
        # 预热事件没有分数，且不该混进阈值统计。
        # Pre-warm events carry no scores and must not pollute threshold tuning.
        if payload.get("phase") == "warm":
            warm_events += 1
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
            "warm_events_ignored": warm_events,
            "note": "file_N ids cannot be mapped back to paths offline; use the distribution only.",
        },
        "prefetch_timing_actions": dict(sorted(actions.items())),
    }


def fmt_ratio(value):
    return "   -  " if value is None else f"{value:.3f}"


def print_text(summary):
    o = summary["overall"]
    print("== 总体 / overall")
    print(
        f"turns={o['turns']} prefetched_files={o['prefetched_files']} "
        f"covered={o['covered']}({fmt_ratio(o['covered_ratio'])}) "
        f"[covered_used={o['covered_used']} unused={o['covered_unused']} unsplit_v1={o['covered_unsplit']}] "
        f"redundant={o['redundant']}({fmt_ratio(o['redundant_ratio'])}) "
        f"miss={o['miss']}({fmt_ratio(o['miss_ratio'])}) miss_file={o['miss_file']} "
        f"whole_file_reads={o['whole_file_reads']}"
    )
    avg_dur = f"{o['subagent_avg_duration_ms']}ms" if o["subagent_avg_duration_ms"] is not None else "-"
    avg_tok = f"{o['subagent_avg_tokens']}" if o["subagent_avg_tokens"] is not None else "-"
    print(
        f"subagent: runs={o['subagent_runs']} timeouts={o['subagent_timeouts']} "
        f"timeout_rate={fmt_ratio(o['subagent_timeout_rate']).strip()} "
        f"avg_duration={avg_dur} avg_tokens={avg_tok}"
    )
    print("\n== 按天 / by day")
    print(f"{'day':12} {'turns':>5} {'covered':>7} {'used':>5} {'unused':>6} {'redun':>5} {'miss':>5} {'mfile':>6} {'cov%':>6}")
    for day, b in summary["by_day"].items():
        print(
            f"{day:12} {b['turns']:5} {b['covered']:7} {b['covered_used']:5} {b['covered_unused']:6} "
            f"{b['redundant']:5} {b['miss']:5} {b['miss_file']:6} {fmt_ratio(b['covered_ratio']):>6}"
        )
    print("\n== 按会话 / by session")
    print(f"{'session':24} {'turns':>5} {'covered':>7} {'used':>5} {'unused':>6} {'redun':>5} {'miss':>5} {'mfile':>6} {'cov%':>6}")
    for sid, b in summary["by_session"].items():
        print(
            f"{sid[:24]:24} {b['turns']:5} {b['covered']:7} {b['covered_used']:5} {b['covered_unused']:6} "
            f"{b['redundant']:5} {b['miss']:5} {b['miss_file']:6} {fmt_ratio(b['covered_ratio']):>6}"
        )
    scores = summary["decision_scores"]
    print("\n== 决策分数分布 / decision score distribution")
    print(f"prefetch_probability: {json.dumps(scores['prefetch_probability'], ensure_ascii=False)}")
    print(f"file_scores:          {json.dumps(scores['file_scores'], ensure_ascii=False)}")
    print(f"warm_events_ignored:  {scores['warm_events_ignored']}")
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
