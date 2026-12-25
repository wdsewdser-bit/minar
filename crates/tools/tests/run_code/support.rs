//! A gateway on a temporary workspace, and hosts and runners with a twist.

use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use harness_store::{Store, StoreConfig};
use harness_tools::{
    CancelToken, RunCodeConfig, RunCodeExecOutcome, RunCodeHost, RunCodeRunner, ToolGateway, ToolsError,
};
use harness_types::HarnessFeatures;
use serde_json::Value;
use tempfile::TempDir;

pub(super) fn new_gateway_harness() -> (TempDir, PathBuf, ToolGateway) {
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().join("data");
    let ws_path = dir.path().join("workspace");
    fs::create_dir_all(&ws_path).unwrap();
    let mut cfg = StoreConfig::new(data_dir);
    cfg.simulated_free_bytes = Some(10 * 1024 * 1024 * 1024);
    let store = Store::open(cfg).unwrap();
    let mut gateway = ToolGateway::new(&ws_path, store, HarnessFeatures::ultra_saver());
    gateway.bootstrap_session().unwrap();
    (dir, ws_path, gateway)
}

pub(super) struct RecordingHost<'a> {
    pub(super) inner: &'a mut dyn RunCodeHost,
    pub(super) calls: Arc<Mutex<Vec<String>>>,
    pub(super) deny_mutations: bool,
}

impl<'a> RunCodeHost for RecordingHost<'a> {
    fn call_tool(&mut self, tool: &str, args: Value, cancel: Option<CancelToken>) -> Result<Value, ToolsError> {
        self.calls.lock().unwrap().push(tool.to_owned());
        if self.deny_mutations && matches!(tool, "h.write" | "write" | "h.edit" | "edit" | "h.bash" | "bash") {
            return Err(ToolsError::PermissionDenied(format!("PERMISSION_DENIED: policy forbids unapproved '{tool}'")));
        }
        self.inner.call_tool(tool, args, cancel)
    }
}

/// A runner that runs `first` before it becomes the real one.
pub(super) fn runner_after(dir: &TempDir, first: &str) -> RunCodeConfig {
    let real = harness_tools::run_code::resolve_runner_script(None).unwrap();
    let real = serde_json::to_string(&harness_process::path_for_node(&real)).unwrap();
    let script = dir.path().join("runner-after.mjs");
    let code =
        format!("import {{ pathToFileURL }} from \"node:url\";\n{first}\nawait import(pathToFileURL({real}).href);\n");
    fs::write(&script, code).unwrap();
    RunCodeConfig { runner_script: Some(script), ..RunCodeConfig::default() }
}

/// A pytest that does what `report.json` beside it says: it adds a line to the file `changes`, prints `out` and ends
/// with `exit`. With `waits` it writes `started` and reports only once there is a file `go`.
const PYTEST: &str = r"
const fs = require('node:fs'), beside = (name) => require('node:path').join(__dirname, name);
const { changes, out = '', exit = 0, waits } = JSON.parse(fs.readFileSync(beside('report.json'), 'utf8'));
if (changes) fs.appendFileSync(changes, '# changed during the check');
const report = () => { process.stdout.write(out); process.exitCode = exit; };
if (!waits) report();
else {
    fs.writeFileSync(beside('started'), '');
    const timer = setInterval(() => { if (fs.existsSync(beside('go'))) { clearInterval(timer); report(); } }, 10);
}
";

/// One runner for several scripts, on a workspace of its own.
pub(super) struct Scripts {
    pub(super) dir: TempDir,
    pub(super) workspace: PathBuf,
    pub(super) gateway: ToolGateway,
    pub(super) runner: RunCodeRunner,
}

impl Scripts {
    pub(super) fn new() -> Self {
        let (dir, workspace, gateway) = new_gateway_harness();
        Self { dir, workspace, gateway, runner: RunCodeRunner::new(RunCodeConfig::default()) }
    }

    /// Scripts that may check and prove patches, with a pytest that reports what the test wants.
    pub(super) fn with_pytest() -> Self {
        let mut scripts = Self::new();
        scripts.gateway.set_features(HarnessFeatures {
            targeted_verify: true,
            proof_carrying_patch: true,
            trace_bundling: true,
            ..scripts.gateway.features().clone()
        });
        let script = scripts.dir.path().join("pytest.cjs");
        fs::write(&script, PYTEST).unwrap();
        let (name, start) = if cfg!(windows) {
            ("pytest.cmd", format!("@node \"{}\" %*\r\n", script.display()))
        } else {
            ("pytest", format!("#!/bin/sh\nexec node '{}' \"$@\"\n", script.display()))
        };
        let command = scripts.dir.path().join(name);
        fs::write(&command, start).unwrap();
        #[cfg(unix)]
        fs::set_permissions(&command, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        scripts.gateway.set_pytest_bin(Some(command.to_str().unwrap().to_owned()));
        scripts
    }

    /// What the pytest does from now on, see [`PYTEST`].
    pub(super) fn pytest_reports(&self, report: Value) {
        fs::write(self.dir.path().join("report.json"), report.to_string()).unwrap();
    }

    /// Writes a file of the workspace.
    pub(super) fn write(&self, path: &str, text: &str) {
        let path = self.workspace.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    pub(super) fn run(&mut self, code: &str) -> RunCodeExecOutcome {
        self.runner.exec("test", code, Some(30_000), None, &mut self.gateway).unwrap()
    }

    /// The value of a script that has to succeed.
    pub(super) fn value(&mut self, code: &str) -> Value {
        let outcome = self.run(code);
        assert!(outcome.ok, "{code}\n{:?}", outcome.error);
        outcome.value
    }
}
