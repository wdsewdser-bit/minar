"""Harbor agent for the batch runner's file-mounted API credential."""
from pathlib import Path
import json

from minarbench.minar_agent import HERE, MinarAgent, REMOTE_RUN


class MinarApiKeyAgent(MinarAgent):
    _runner = "minar_run_apikey.sh"

    def _token(self):
        return ""

    def _run_env(self):
        return {
            "CLAUDE_CODE_ENTRYPOINT": "minar-bench",
            "MINAR_EFFORT": self._route_effort,
            "MINAR_PORT": str(self._port),
            "MINAR_CONTEXT_WINDOW": str(self._context_window),
            "MINAR_LOGS": self.environment_logs_dir.as_posix(),
            "MINAR_WORKDIR": self._workdir or "/app",
            "MINAR_FEATURES_JSON": json.dumps(self._features()),
        }

    async def configure(self, environment):
        await super().configure(environment)
        await environment.upload_file(HERE / "minar_run.sh", "/tmp/minar_run_base.sh")
        await environment.upload_file(Path(__file__).with_name(self._runner), REMOTE_RUN)


class MinarOAuthFileAgent(MinarApiKeyAgent):
    """No bearer value in Harbor's environment, CLI, or generated command."""
    _runner = "minar_run_oauth.sh"
