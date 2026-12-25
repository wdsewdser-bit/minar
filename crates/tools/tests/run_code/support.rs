//! A gateway on a temporary workspace, and hosts and runners with a twist.

use std::fs;
use std::sync::{Arc, Mutex};

use harness_store::{Store, StoreConfig};
use harness_tools::{
    CancelToken, RunCodeConfig, RunCodeExecOutcome, RunCodeHost, RunCodeRunner, ToolGateway, ToolsError,
};
use harness_types::HarnessFeatures;
use serde_json::Value;
use std::path::PathBuf;
use tempfile::TempDir;

#[cfg(unix)]
pub(super) fn write_executable_script(path: &Path, script: &str) {
    use std::os::unix::fs::PermissionsExt;
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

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
