"""Harbor agent for Minar with the Claude bridge.

Start it with ../run_minar_main.sh, which mounts the pack and the credential file read-only. build_pack.sh makes the pack from a published release.
Options (--ak): route_model, route_effort, context_window, subagents (allow|deny), port, extra_features (JSON), keep_node (the node of the image stays
the first one on PATH).
"""
from __future__ import annotations

import asyncio
import json
import os
import re
import sqlite3
import time
from pathlib import Path
from typing import Any

from harbor.agents.capabilities import AgentCapabilities
from harbor.agents.installed.base import BaseInstalledAgent, with_prompt_template
from harbor.environments.base import BaseEnvironment
from harbor.models.agent.context import AgentContext

HERE = Path(__file__).parent
DEFAULT_MODEL = "claude-opus-5-6"
TOKEN_ENV = "CLAUDE_CODE_OAUTH_TOKEN"
REMOTE_RUN = "/tmp/minar_run.sh"


def _redact(text: str, secrets: list[str]) -> str:
    for s in secrets:
        if s:
            text = text.replace(s, "[REDACTED]")
    text = re.sub(r"sk-ant-[A-Za-z0-9_\-]{8,}", "[REDACTED]", text)
    text = re.sub(r"(CLAUDE_CODE_OAUTH_TOKEN|ANTHROPIC_API_KEY|ANTHROPIC_AUTH_TOKEN)=\S+", r"\1=[REDACTED]", text)
    return text


class MinarAgent(BaseInstalledAgent):
    capabilities = AgentCapabilities()

    @staticmethod
    def name() -> str:
        return "minar"

    def __init__(self, logs_dir: Path, *args, subagents: str = "allow", port: int | str = 18787, context_window: int | str = 256000, extra_features: str | None = None,
                 route_model: str = DEFAULT_MODEL, route_effort: str = "medium", keep_node: bool | str = False, **kwargs):
        super().__init__(logs_dir, *args, **kwargs)
        subagents = str(subagents).lower()
        if subagents not in ("allow", "deny"):
            raise ValueError("subagents must be allow|deny")
        self._route_model, self._route_effort = route_model, route_effort
        self._subagents = subagents
        self._keep_node = str(keep_node).lower() == "true"  # the node of the image stays the first one on PATH
        self._port = int(port)
        self._context_window = int(context_window)
        self._extra_features = (dict(extra_features) if isinstance(extra_features, dict) else json.loads(extra_features)) if extra_features else {}
        self._workdir: str | None = None

    def version(self) -> str | None:
        return self._version or "unknown"

    # ---- helpers -------------------------------------------------------
    def _token(self) -> str:
        return (self._extra_env or {}).get(TOKEN_ENV) or os.environ.get(TOKEN_ENV, "")

    def _features(self) -> dict[str, Any]:
        f: dict[str, Any] = {"enable_prefetch": False, "enable_anti_slump": False}
        if self._subagents == "deny":
            f["enable_subagents"] = False
        f.update(self._extra_features)
        return f

    def _run_env(self) -> dict[str, str]:
        tok = self._token()
        if not tok:
            raise RuntimeError(f"{TOKEN_ENV} not provided (use --ae {TOKEN_ENV}=...)")
        return {
            TOKEN_ENV: tok,
            "CLAUDE_CODE_ENTRYPOINT": "minar-bench",
            "MINAR_EFFORT": self._route_effort,
            "MINAR_PORT": str(self._port),
            "MINAR_KEEP_NODE": "1" if self._keep_node else "",
            "MINAR_CONTEXT_WINDOW": str(self._context_window),
            "MINAR_LOGS": self.environment_logs_dir.as_posix(),
            "MINAR_WORKDIR": self._workdir or "/app",
            "MINAR_FEATURES_JSON": json.dumps(self._features()),
        }

    async def _sh(self, environment: BaseEnvironment, cmd: str, env: dict[str, str] | None = None, timeout: int | None = None):
        # raw environment.exec: we need the exit code without BaseInstalledAgent raising/logging env
        return await environment.exec(command=cmd, user=None, env=env, timeout_sec=timeout)

    # ---- install / configure ------------------------------------------
    async def install(self, environment: BaseEnvironment) -> None:
        r = await environment.exec(command="[ -x /opt/minar/bin/harness ] && [ -x /opt/minar/node/bin/node ] && echo yes || echo no", user="root")
        if "yes" not in (r.stdout or ""):
            raise RuntimeError("Mount the pack made by build_pack.sh at /opt/minar")
        res = await environment.exec(
            command=("" if self._keep_node else "ln -sf /opt/minar/node/bin/node /usr/local/bin/node 2>/dev/null; ") +
                    "ln -sf /opt/minar/cli/bin/claude /usr/local/bin/claude 2>/dev/null; "
                    "/opt/minar/node/bin/node -v && /opt/minar/bin/harness --version && /opt/minar/cli/bin/claude --version",
            user="root")
        (self.logs_dir / "setup").mkdir(parents=True, exist_ok=True)
        (self.logs_dir / "setup" / "versions.txt").write_text((res.stdout or "") + (res.stderr or ""))
        if res.return_code != 0:
            raise RuntimeError("Minar pack sanity check failed: " + (res.stderr or res.stdout or "")[-500:])

    async def configure(self, environment: BaseEnvironment) -> None:
        await environment.upload_file(HERE / "minar_run.sh", REMOTE_RUN)
        config = json.loads((HERE / "config.json").read_text(encoding="utf-8"))
        for provider in config["providers"]:
            provider["models"] = [self._route_model]
        for tier in config["tiers"].values():
            tier["primary"].update(model_id=self._route_model, default_thinking=self._route_effort)
        local = self.logs_dir / "minar-route-config.json"
        local.write_text(json.dumps(config), encoding="utf-8")
        await environment.upload_file(local, "/tmp/minar-config.json")
        await environment.upload_file(HERE / "minar_rpc.mjs", "/tmp/minar_rpc.mjs")
        await environment.exec(command=f"chmod +x {REMOTE_RUN}", user="root")
        wd = getattr(environment.task_env_config, "workdir", None)
        if not wd:
            r = await environment.exec(command="pwd")
            wd = (r.stdout or "/app").strip().splitlines()[-1]
        self._workdir = wd

    # ---- run -----------------------------------------------------------
    @with_prompt_template
    async def run(self, instruction: str, environment: BaseEnvironment, context: AgentContext) -> None:
        env = self._run_env()
        t0 = time.time()
        secrets = [self._token()]
        status: dict[str, Any] = {"subagents": self._subagents, "features": self._features(), "workdir": self._workdir}
        try:
            with_instr = self.logs_dir / "instruction.txt"
            with_instr.write_text(instruction)
            await environment.upload_file(with_instr, "/tmp/minar-instruction.txt")
            r = await environment.exec(command=f"bash {REMOTE_RUN} start", env=env, timeout_sec=180)
            status["start_rc"] = r.return_code
            status["start_out"] = _redact((r.stdout or "") + (r.stderr or ""), secrets)[-2000:]
            if r.return_code != 0:
                raise RuntimeError("minar start failed: " + status["start_out"][-800:])
            cmd = f"bash {REMOTE_RUN} run"
            r = await environment.exec(command=cmd, env=env)
            status["run_rc"] = r.return_code
        finally:
            try:
                await asyncio.shield(self._finish(environment, env, secrets, status, t0, context))
            except Exception as e:  # never mask the real error
                self.logger.warning(f"minar finish failed: {e}")

    async def _finish(self, environment, env, secrets, status, t0, context):
        status["elapsed_sec"] = round(time.time() - t0, 1)
        try:
            r = await environment.exec(command=f"bash {REMOTE_RUN} finish", env=env, timeout_sec=120)
            status["finish_rc"] = r.return_code
        except Exception as e:
            status["finish_error"] = str(e)[:300]
        # logs are downloaded from the container after run(); host-side redaction + usage happen in populate_context_post_run
        self._secrets = secrets
        (self.logs_dir / "run-status.json").write_text(json.dumps(status, indent=1))

    def _postprocess_logs(self, secrets: list[str]) -> None:
        for raw, out in (("serve.log.raw", "serve.log"), ("run.stderr.raw", "run.stderr.log")):
            p = self.logs_dir / raw
            if p.exists():
                (self.logs_dir / out).write_text(_redact(p.read_text(errors="replace"), secrets))
                p.unlink()
        for name in ("run.jsonl", "session.json", "instruction.txt"):
            p = self.logs_dir / name
            if p.exists() and name != "instruction.txt":
                p.write_text(_redact(p.read_text(errors="replace"), secrets))

    # ---- usage ---------------------------------------------------------
    def populate_context_post_run(self, context: AgentContext) -> None:
        self._postprocess_logs(getattr(self, "_secrets", None) or [self._token()])
        try:
            usage = self._collect_usage()
        except Exception as e:  # keep the trial alive
            usage = {"error": f"{type(e).__name__}: {e}"}
        (self.logs_dir / "usage.json").write_text(json.dumps(usage, indent=1, default=str))
        t = usage.get("totals") or {}
        if t:
            ni, cr, cw, no = t["input_uncached"], t["cache_read"], t["cache_write"], t["output"]
            context.n_input_tokens = ni + cr + cw
            context.n_cache_tokens = cr
            context.n_output_tokens = no
        context.cost_usd = usage.get("cost_usd")
        context.metadata = {k: usage.get(k) for k in ("models_seen", "model_violation", "effort_violation", "peak_context_tokens",
                                                       "window_handoffs", "subagents", "requests_main")}

    def _collect_usage(self) -> dict[str, Any]:
        db = self.logs_dir / "database.sqlite"
        sid_f = self.logs_dir / "session.id"
        if not db.exists() or not sid_f.exists():
            return {"error": "database.sqlite or session.id missing", "model_violation": None, "models_seen": None}
        sid = sid_f.read_text().strip()
        con = sqlite3.connect(f"file:{db}?mode=ro", uri=True)
        con.row_factory = sqlite3.Row
        out: dict[str, Any] = {"session_id": sid, "by_purpose": {}, "totals": None}

        def q(sql, args=()):
            try:
                return [dict(r) for r in con.execute(sql, args)]
            except Exception as e:
                out.setdefault("query_errors", []).append(f"{type(e).__name__}: {e} :: {sql[:80]}")
                return []

        # keepalive/subagent rows have synthetic run_ids "<sid>:..." that may lack a run row
        scope = "(u.run_id IN (SELECT id FROM run WHERE session_id=:sid) OR u.run_id LIKE :pre)"
        args = {"sid": sid, "pre": sid + ":%"}
        rows = q(f"""SELECT u.purpose, count(*) requests,
              sum(coalesce(u.input_uncached,0)) input_uncached, sum(coalesce(u.cache_write_5m,0)) cache_write_5m,
              sum(coalesce(u.cache_write_1h,0)) cache_write_1h, sum(coalesce(u.cache_write_total,0)) cache_write_total,
              sum(coalesce(u.cache_read,0)) cache_read, sum(coalesce(u.output_total,0)) output,
              sum(u.source='unknown') unknown_rows
            FROM usage u WHERE {scope} AND u.request_key<>'unstarted' GROUP BY u.purpose""", args)
        tot = {"input_uncached": 0, "cache_write": 0, "cache_read": 0, "output": 0}
        for r in rows:
            out["by_purpose"][r["purpose"]] = r
            tot["input_uncached"] += r["input_uncached"]
            tot["cache_read"] += r["cache_read"]
            tot["output"] += r["output"]
            tot["cache_write"] += max(r["cache_write_total"], r["cache_write_5m"] + r["cache_write_1h"])
        out["totals"] = tot if rows else None
        out["requests_main"] = (out["by_purpose"].get("main") or {}).get("requests")
        out["subagents"] = (out["by_purpose"].get("subagent") or {}).get("requests", 0)
        # models actually used (model_id/provider_id on every usage row) + effort from native_json/session settings
        models = q(f"SELECT u.provider_id, u.model_id, u.purpose, count(*) n FROM usage u WHERE {scope} GROUP BY 1,2,3", args)
        seen = sorted({f"{m['provider_id']}/{m['model_id']}" if m["provider_id"] else str(m["model_id"]) for m in models if m["model_id"]})
        out["models_seen"] = {"usage_rows": models, "names": seen, "settings": None, "effort": None}
        srows = q("SELECT settings_json FROM session WHERE id=:sid OR parent_session_id=:sid", {"sid": sid})
        efforts, smodels = set(), set()
        for r in srows:
            try:
                s = json.loads(r["settings_json"] or "{}")
            except Exception:
                continue
            if s.get("thinking"):
                efforts.add(str(s["thinking"]))
            if s.get("explicit_model"):
                smodels.add(str(s["explicit_model"]))
        out["models_seen"]["effort"] = sorted(efforts) or None
        out["models_seen"]["settings"] = sorted(smodels) or None
        short = {n.split("/")[-1] for n in seen} | {n.split("/")[-1] for n in smodels}
        out["model_violation"] = (bool(short - {self._route_model}) if short else None)
        out["effort_violation"] = bool(efforts - {self._route_effort}) if efforts else None
        out["route_requested"] = {"model": self._route_model, "effort": self._route_effort}
        # peak context / handoffs (event.stream_id = session id; children use their own stream id)
        ids = [sid] + [r["id"] for r in q("SELECT id FROM session WHERE parent_session_id=:sid", {"sid": sid})]
        peaks = []
        handoffs = 0
        for i in ids:
            p = q("SELECT max(json_extract(payload_json,'$.context_tokens')) m FROM event WHERE stream_id=:i AND type='context.usage'", {"i": i})
            if p and p[0]["m"] is not None:
                peaks.append(p[0]["m"])
            h = q("SELECT json_extract(payload_json,'$.reason') reason, count(*) n FROM event WHERE stream_id=:i AND type='context.activated' GROUP BY 1", {"i": i})
            out.setdefault("context_activated", {})[i] = h
            handoffs += sum(x["n"] for x in h if x["reason"] and "handoff" in str(x["reason"]))
        out["peak_context_tokens"] = max(peaks) if peaks else None
        out["window_handoffs"] = handoffs if ids else None
        out["children"] = ids[1:]
        out["cost_usd"] = None
        cw = {}
        for key, fn in (("default", "context_window.default.json"), ("set", "context_window.set.json"), ("get", "context_window.get.json")):
            try:
                cw[key] = json.loads((self.logs_dir / fn).read_text())
            except Exception as e:
                cw[key] = None
        be = self.logs_dir / "bridge_env.txt"
        cw["bridge_env"] = be.read_text().strip().splitlines() if be.exists() else None
        g = cw.get("get") or {}
        s = cw.get("set") or {}
        cw["requested"] = self._context_window
        cw["effective"] = g.get("context_window", s.get("effective_window"))
        cw["source"] = g.get("context_window_source", s.get("source"))
        cw["was_set_explicitly"] = cw.get("set") is not None
        cw["ok"] = cw["effective"] == self._context_window and not g.get("clamped")
        out["context_window_effective"] = cw
        run_json = self.logs_dir / "run.jsonl"
        out["run_jsonl_bytes"] = run_json.stat().st_size if run_json.exists() else None
        con.close()
        return out
