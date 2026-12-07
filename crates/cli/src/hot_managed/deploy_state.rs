//! Update the script's cold-launch descriptor only after a successful hot GO.
use super::ReleaseIdentity;
use serde_json::{json, Value};
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

pub(super) struct DeployState {
    path: PathBuf,
    record: Value,
    args_before_web: String,
    args_after_web: String,
}

impl DeployState {
    pub(super) fn load(path: &Path, endpoint: &str) -> io::Result<Self> {
        let text = fs::read_to_string(path)?;
        let record: Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))?;
        if record["keeper"]["id"] != std::process::id() || record["keeper"]["endpoint"] != endpoint {
            return Err(io::Error::other("deploy state does not belong to this keeper"));
        }
        // All script launch descriptors carry a quoted --web-dist. The rest
        // of the command line, including data/auth/LAN flags, stays byte-identical.
        let (before, after) = record["current"]["arguments"].as_str()
            .and_then(|args| args.split_once("--web-dist \""))
            .and_then(|(before, value)| value.split_once('"').map(|(_, after)| (before, after)))
            .ok_or_else(|| io::Error::other("deploy state has no quoted --web-dist"))?;
        Ok(Self {
            path: path.to_owned(),
            args_before_web: before.to_owned(),
            args_after_web: after.to_owned(),
            record,
        })
    }

    fn descriptor(&self, release: &ReleaseIdentity) -> Value {
        let web = release.release.join("web").join("dist");
        let arguments = format!("{}--web-dist \"{}\"{}", self.args_before_web, web.display(), self.args_after_web);
        json!({
            "commit": release.commit,
            "release": release.release,
            "exe": release.release.join(if cfg!(windows) { "harness.exe" } else { "harness" }),
            "arguments": arguments,
            "working_dir": release.release,
        })
    }

    pub(super) fn save(mut self, current: &ReleaseIdentity, previous: &ReleaseIdentity, pid: u32) -> io::Result<()> {
        self.record["current"] = self.descriptor(current);
        self.record["previous"] = self.descriptor(previous);
        self.record["process_id"] = json!(pid);
        self.record["changed_at"] = json!(chrono::Utc::now().to_rfc3339());
        let parent = self.path.parent().expect("absolute deploy state path");
        let mut temp = tempfile::NamedTempFile::new_in(parent)?;
        serde_json::to_writer_pretty(&mut temp, &self.record)?;
        temp.flush()?;
        temp.persist(self.path)?;
        Ok(())
    }
}
