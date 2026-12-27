//! Commands in the background: the new server has the same process, all of its output, and its end.

use std::fs;

use serde_json::Value;

use super::records::Records;
use super::rig::{Play, Releases, Rig};
use super::PROMPT;

const COMMAND: (&str, &str) = ("command.cjs", include_str!("command.cjs"));
/// A file that lets the command come to its end.
const FINISH: &str = "finish-command";

/// A command of the model that runs on after its turn.
struct Command {
    job: String,
    pid: u32,
}

/// Plays the script up to the idle session, with the command running.
async fn begin(script: &str, files: &[(&str, &str)]) -> (Rig, Command) {
    let files: Vec<_> = [&[COMMAND], files].concat();
    let mut rig = Releases::stage().start(Play { script, files: &files, ..Default::default() }).await;
    rig.send(PROMPT).await;
    let job = rig.script_at("in_background").await["job"].as_str().unwrap().to_owned();
    rig.idle_after("the command runs").await;
    let pid = rig.until("process of the command", async |rig| rig.pid_in("command-pid.txt")).await;
    (rig, Command { job, pid })
}

impl Command {
    /// Every start of the command adds a line to the file.
    fn started_once(&self, rig: &Rig) {
        assert_eq!(fs::read_to_string(rig.work.join("command-pid.txt")).unwrap(), format!("{}\n", self.pid));
    }

    /// The one result that the store keeps of it. Its owner heard of the end once, by a notice or as the answer to a
    /// call. After such an answer the server settles the notice a moment later, and it may have ended before that.
    fn result(&self, records: &Records, state: &str) -> Value {
        let result = records.store.read_with(|db| {
            let notice = (format!("notif-job-{}", self.job), &records.session);
            let heard: u32 = db.query_row(
                "SELECT COUNT(*) FROM job_notification WHERE id=?1 AND session_id=?2
                 AND (delivered_at IS NOT NULL OR json_extract(payload,'$.result_read'))",
                notice,
                |row| row.get(0),
            )?;
            assert_eq!(heard, 1, "the owner did not hear of the end");
            Ok(db.query_row(
                "SELECT json_extract(result_json,'$.output_refs[0].blake3') FROM job
                 WHERE id=?1 AND session_id=?2 AND state=?3",
                (&self.job, &records.session, state),
                |row| row.get::<_, String>(0),
            )?)
        });
        let result = records.store.get_blob(&result.unwrap()).unwrap().unwrap();
        serde_json::from_slice(&result).unwrap()
    }

    /// One process wrote all of the output: before the switch and after it.
    fn wrote_all(&self, rig: Rig, output: impl FnOnce(&Command, Value) -> Value) {
        self.started_once(&rig);
        let records = rig.end();
        assert_eq!(records.history.turns(), 2, "one turn starts the command, one hears of its end");
        let output = output(self, self.result(&records, "succeeded"));
        assert_eq!(output["stdout"], format!("before:{0}\nafter:{0}\n", self.pid));
        assert_eq!(output["stderr"], "before-err\nafter-err\n");
    }
}

/// The value of a script that ran to its end: it read a file after the command.
fn value_of_script(_: &Command, mut result: Value) -> Value {
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(result["value"]["code"], 0, "{result}");
    assert!(result["value"]["witness"].as_str().unwrap().contains("after-go fixture"), "{result}");
    result["value"].take()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Node and the packages of bridge/claude"]
async fn a_command_runs_on_and_its_owner_hears_of_the_end_once() {
    let (mut rig, command) = begin("command", &[]).await;
    rig.switch().await;
    fs::write(rig.work.join(FINISH), "").unwrap();
    rig.finished().await;
    command.wrote_all(rig, |command, result| {
        assert_eq!(result["job_id"], command.job.as_str());
        result
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Node and the packages of bridge/claude"]
async fn a_script_goes_on_behind_the_command_that_it_waits_for() {
    let (mut rig, command) = begin("run_code", &[]).await;
    rig.switch().await;
    fs::write(rig.work.join(FINISH), "").unwrap();
    rig.finished().await;
    command.wrote_all(rig, value_of_script);
}

/// The command has ended before the switch. A script that starts again would run it twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Node and the packages of bridge/claude"]
async fn a_script_goes_on_behind_the_timer_that_it_waits_for() {
    let (mut rig, command) = begin("run_code_timer", &[(FINISH, ""), ("timer-gate.txt", "waiting")]).await;
    rig.until("timer of the script", async |rig| rig.work.join("timer-started.txt").exists().then_some(())).await;
    rig.switch().await;
    fs::write(rig.work.join("timer-gate.txt"), "released").unwrap();
    rig.finished().await;
    command.wrote_all(rig, value_of_script);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Node and the packages of bridge/claude"]
async fn the_new_server_can_stop_a_script_with_every_process_of_its_command() {
    let (mut rig, command) = begin("run_code_cancel", &[("with-child", "")]).await;
    let child = rig.until("child of the command", async |rig| rig.pid_in("child-pid.txt")).await;
    let alive = || [command.pid, child].map(harness_tools::is_process_alive);
    rig.switch().await;
    assert_eq!(alive(), [true, true]);
    rig.send("Cancel the detached run_code job.").await;
    rig.finished().await;
    // Before the keeper ends: it would stop them as well.
    assert_eq!(alive(), [false, false], "the command or its child lived on");
    command.started_once(&rig);
    let records = rig.end();
    assert_eq!(records.history.turns(), 2, "one turn starts the script, one stops it and sees its end");
    command.result(&records, "cancelled");
}
