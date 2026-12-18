//! Keeper side of a planned, single-writer handoff. No DB, session or actor types here.

use serde::Serialize;
use std::{
    collections::BTreeMap,
    future::Future,
    sync::{Arc, Mutex},
    time::Duration,
};

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(crate) enum DeployStatus {
    Queued,
    Switched,
    NotSwitched { reason: String },
    RecoveryFailed { reason: String },
    // GO was sent and the recipient has not been observed to exit. Never
    // translate a missing acknowledgement into permission to replace it.
    CommittedUnconfirmed { reason: String },
    // GO was sent, the new brain never confirmed and then failed every real
    // healthz probe for the whole grace period. The keeper killed it and restarts
    // the previous release (cold, since the old writer already handed over).
    RolledBack { reason: String },
}

/// Result of probing the brain that received GO over its public listener.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Health {
    Responsive,
    Unresponsive,
    /// No probe configured (no known port): keep the pre-probe behaviour.
    Unprobed,
}

impl DeployStatus {
    pub(crate) fn name(&self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Switched => "switched",
            Self::NotSwitched { .. } => "not_switched",
            Self::RecoveryFailed { .. } => "recovery_failed",
            Self::CommittedUnconfirmed { .. } => "committed_unconfirmed",
            Self::RolledBack { .. } => "rolled_back",
        }
    }
}

// Entries live in the keeper, including when *neither* brain can answer status requests.
#[derive(Clone, Default)]
pub(crate) struct StatusBook(Arc<Mutex<BTreeMap<u64, DeployStatus>>>);

impl StatusBook {
    pub(crate) fn queue(&self) -> u64 {
        let mut entries = self.0.lock().unwrap();
        let id = entries.last_key_value().map_or(1, |(last, _)| last + 1);
        entries.insert(id, DeployStatus::Queued);
        id
    }

    pub(crate) fn status(&self, id: u64) -> Option<DeployStatus> {
        self.0.lock().unwrap().get(&id).cloned()
    }

    /// Newest deployment, whatever its state; lets an operator tool see a stuck verdict.
    pub(crate) fn latest(&self) -> Option<DeployStatus> {
        self.0.lock().unwrap().last_key_value().map(|(_, status)| status.clone())
    }

    pub(crate) fn finish(&self, id: u64, status: DeployStatus) {
        *self
            .0
            .lock()
            .unwrap()
            .get_mut(&id)
            .expect("queued deployment") = status;
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Brain {
    Candidate,
    Previous,
}

type Phase<T = ()> = Result<T, String>;

/// Process-side primitives; error strings must be status reasons, never raw bridge output.
/// Lifecycle operations for a deploy are serialized by the keeper, not by the brains.
pub(crate) trait Participants: Send {
    /// Start candidate read-only. The old brain is still serving and owns the writer.
    fn prepare(&mut self) -> impl Future<Output = Phase> + Send;
    /// Ok only after the old writer and ports are released. On Err, only
    /// resume_old_after_refusal can confirm that the original writer still serves.
    fn release(&mut self) -> impl Future<Output = Phase<Vec<u8>>> + Send;
    /// Binding/validation allowed; do not admit, migrate, consume suffix or execute before GO.
    fn attach(&mut self, target: Brain, manifest: &[u8]) -> impl Future<Output = Phase> + Send;
    /// Kill if necessary, then wait for process exit (not just successful kill dispatch).
    fn reap(&mut self, target: Brain) -> impl Future<Output = Phase> + Send;
    /// One-way GO to this READY process. Ok at send, not on a later acknowledgement;
    /// Err means no complete GO frame was sent. After Ok no automatic fallback is possible.
    fn go(&mut self, target: Brain) -> impl Future<Output = Phase> + Send;
    fn resume_old_after_refusal(&mut self, _reason: &str) -> impl Future<Output = Phase> + Send {
        async { Ok(()) }
    }
    fn serving_after_go(&mut self) -> impl Future<Output = Phase> + Send {
        async { Ok(()) }
    }
    /// Release restored native actors only after the new listener is published.
    fn release_native_after_go(&mut self, _reason: Option<&str>)
        -> impl Future<Output = Phase> + Send {
        async { Ok(()) }
    }
    fn abort_grace(&self) -> Duration {
        Duration::from_secs(30)
    }
    fn confirmation_budgets(&self) -> (Duration, Duration) {
        (Duration::from_secs(30), Duration::from_secs(30))
    }
    fn confirmed_exit(&mut self) -> impl Future<Output = bool> + Send {
        async { false }
    }
    /// After a confirmation deadline: really probe the GO recipient's listener
    /// (bounded). Never resends GO or any control frame.
    fn probe_after_go(&mut self) -> impl Future<Output = Health> + Send {
        async { Health::Unprobed }
    }
    /// Kill the unresponsive GO recipient and wait for its exit. Err means exit is unconfirmed.
    fn abandon_unresponsive(&mut self) -> impl Future<Output = Phase> + Send {
        async { Ok(()) }
    }
    fn terminate_bridges(&mut self) -> impl Future<Output = ()> + Send;
}

async fn until<T>(
    seconds: u64,
    phase: &'static str,
    op: impl Future<Output = Phase<T>>,
) -> Phase<T> {
    tokio::time::timeout(Duration::from_secs(seconds), op)
        .await
        .map_err(|_| format!("{phase} deadline"))?
}

pub(crate) async fn switch(book: &StatusBook, id: u64, p: &mut impl Participants) -> DeployStatus {
    let result = handoff(p).await;
    book.finish(id, result.clone());
    if matches!(result, DeployStatus::RecoveryFailed { .. } | DeployStatus::RolledBack { .. }) {
        // No brain to announce this. Publish the offline status *before* tearing down bridges.
        p.terminate_bridges().await;
    }
    result
}

async fn confirm_go(p: &mut impl Participants, refusal: Option<&str>) -> DeployStatus {
    let (deadline, grace) = p.confirmation_budgets();
    let result = {
        let confirm = async {
            p.serving_after_go().await?;
            p.release_native_after_go(refusal).await
        };
        tokio::pin!(confirm);
        match tokio::time::timeout(deadline, &mut confirm).await {
            Ok(result) => result,
            Err(_) => {
                // Keep polling the SAME operation. Never resend GO/resume_native
                // or mistake a late response for the next control message.
                eprintln!("Late acknowledgement after GO; retaining committed writer");
                tokio::time::timeout(grace, confirm).await
                    .unwrap_or_else(|_| Err("confirmation deadline after GO".into()))
            }
        }
    };
    match result {
        Ok(()) => match refusal {
            None => DeployStatus::Switched,
            Some(reason) => DeployStatus::NotSwitched { reason: reason.into() },
        },
        Err(reason) if p.confirmed_exit().await => DeployStatus::RecoveryFailed { reason },
        Err(reason) => match p.probe_after_go().await {
            // A live listener means the switch happened; only the control reply is late.
            Health::Responsive | Health::Unprobed => DeployStatus::CommittedUnconfirmed { reason },
            Health::Unresponsive => match p.abandon_unresponsive().await {
                Ok(()) => DeployStatus::RolledBack {
                    reason: format!("{reason}; new brain never answered healthz, killed; previous release restart follows"),
                },
                // Exit unconfirmed: the caller will not start a second writer.
                Err(e) => DeployStatus::RecoveryFailed {
                    reason: format!("{reason}; new brain unresponsive but not confirmed dead: {e}"),
                },
            },
        },
    }
}

async fn handoff(p: &mut impl Participants) -> DeployStatus {
    use Brain::*;
    use DeployStatus::*;
    let manifest = match until(60, "prepare", p.prepare()).await {
        Ok(()) => p.release().await,
        Err(reason) => Err(reason),
    };
    let manifest = match manifest {
        Ok(bytes) => bytes,
        Err(mut reason) => {
            // Keep the original writer on a preflight refusal. If detach may
            // already have begun, do not resume that writer or attach this manifest.
            if let Err(err) = p.reap(Candidate).await {
                reason.push_str(&format!("; standby cleanup: {err}"));
            }
            // A slow abort is not evidence of failure. Keep draining the
            // same fence/abort exchange; EOF or explicit refusal still fails.
            let resumed = {
                let grace = p.abort_grace();
                let resume = p.resume_old_after_refusal(&reason);
                tokio::pin!(resume);
                match tokio::time::timeout(Duration::from_secs(5), &mut resume).await {
                    Ok(result) => result,
                    Err(_) => {
                        eprintln!("Waiting for slow abort on the original writer");
                        tokio::time::timeout(grace, resume).await
                            .unwrap_or_else(|_| Err("old abort acknowledgement deadline".into()))
                    }
                }
            };
            return match resumed {
                Ok(()) => NotSwitched { reason },
                Err(e) => RecoveryFailed {
                    reason: format!("{reason}; {e}"),
                },
            };
        }
    };

    // Transfer of authority is the successful send of GO, not a reply from a running brain.
    let failed = match attach_and_go(p, Candidate, &manifest, "new ready").await {
        Ok(()) => return confirm_go(p, None).await,
        Err(reason) => reason,
    };
    // A failed-ready candidate may already hold the writer/ports.
    if let Err(err) = p.reap(Candidate).await {
        return RecoveryFailed {
            reason: format!("{failed}; candidate not reaped: {err}"),
        };
    }
    match attach_and_go(p, Previous, &manifest, "old ready").await {
        Ok(()) => confirm_go(p, Some(&failed)).await,
        Err(err) => {
            let _ = p.reap(Previous).await;
            RecoveryFailed {
                reason: format!("{failed}; previous release: {err}"),
            }
        }
    }
}

async fn attach_and_go(
    p: &mut impl Participants,
    who: Brain,
    manifest: &[u8],
    phase: &'static str,
) -> Phase {
    until(30, phase, p.attach(who, manifest)).await?;
    p.go(who).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{path::Path, process::Stdio};
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
        process::{Child, ChildStdin, ChildStdout, Command},
    };

    // Separate OS processes, real SQLite WAL and a real writer lock. Only the synthetic
    // brain understands the manifest (including non-UTF8); the keeper just transports bytes.
    const FIXTURE: &str = r#"
const {DatabaseSync} = require('node:sqlite');
const {createInterface} = require('node:readline');
const path = process.argv[1];
(async () => {
  let db;
  for await (const cmd of createInterface({input:process.stdin})) {
    if (cmd === 'boot') {
      db = new DatabaseSync(path);
      db.exec('PRAGMA journal_mode=WAL; CREATE TABLE proof(v TEXT); BEGIN IMMEDIATE');
    } else if (cmd === 'prepare') {
      db = new DatabaseSync(path, {readOnly:true});
      db.prepare('SELECT v FROM proof').all();
      const contender = new DatabaseSync(path);
      try { contender.exec('BEGIN IMMEDIATE'); throw Error('old writer already gone'); }
      catch(e) { if (e.errcode !== 5) throw e; }
      contender.close();
    } else if (cmd === 'release') {
      db.exec('COMMIT'); db.close();
      process.stdout.write('00ff01\n', () => process.exit(0)); return;
    } else if (cmd === 'attach 00ff01') {
      db?.close(); db = new DatabaseSync(path); db.exec('BEGIN IMMEDIATE');
      if (db.prepare('SELECT count(*) AS n FROM proof').get().n !== 0)
        throw Error('committed before GO');
    } else if (cmd === 'go') {
      db.exec("INSERT INTO proof(v) VALUES('GO'); COMMIT");
    } else throw Error('unexpected frame or changed manifest');
    console.log('ok');
  }
})().catch(e => { console.error(e.message); process.exit(1); });
"#;

    struct Peer {
        process: Child,
        input: ChildStdin,
        output: Lines<BufReader<ChildStdout>>,
    }

    impl Peer {
        fn spawn(db: &Path) -> Self {
            let mut process = Command::new("node")
                .arg("-e")
                .arg(FIXTURE)
                .arg(db)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            Self {
                input: process.stdin.take().unwrap(),
                output: BufReader::new(process.stdout.take().unwrap()).lines(),
                process,
            }
        }

        async fn request(&mut self, line: &str) -> Phase<String> {
            self.input
                .write_all(format!("{line}\n").as_bytes())
                .await
                .map_err(|e| e.to_string())?;
            self.output
                .next_line()
                .await
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "synthetic brain exited".to_owned())
        }
    }

    #[derive(Clone, Copy, Eq, PartialEq)]
    enum Fault {
        None,
        Candidate,
        Both,
        GoNotSent,
    }

    struct Fixture {
        old: Peer,
        candidate: Option<Peer>,
        previous: Option<Peer>,
        fault: Fault,
        book: StatusBook,
        id: u64,
        attached: Vec<Brain>,
        stopped: bool,
        dir: tempfile::TempDir,
    }

    impl Participants for Fixture {
        async fn prepare(&mut self) -> Phase {
            let peer = self
                .candidate
                .insert(Peer::spawn(&self.dir.path().join("fixture.db")));
            peer.request("prepare").await.map(|_| ())
        }

        async fn release(&mut self) -> Phase<Vec<u8>> {
            let hex = self.old.request("release").await?;
            self.old.process.wait().await.unwrap();
            Ok((0..hex.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
                .collect())
        }

        async fn attach(&mut self, who: Brain, manifest: &[u8]) -> Phase {
            self.attached.push(who);
            let peer = match who {
                Brain::Candidate => self.candidate.as_mut().unwrap(),
                Brain::Previous => self
                    .previous
                    .insert(Peer::spawn(&self.dir.path().join("fixture.db"))),
            };
            let hex: String = manifest.iter().map(|b| format!("{b:02x}")).collect();
            peer.request(&format!("attach {hex}")).await?;
            // Fail after acquiring the actual DB writer, not before.
            if self.fault == Fault::Both
                || (who == Brain::Candidate && self.fault == Fault::Candidate)
            {
                Err("injected ready failure".into())
            } else {
                Ok(())
            }
        }

        async fn go(&mut self, who: Brain) -> Phase {
            let peer = match who {
                Brain::Candidate => self.candidate.as_mut(),
                Brain::Previous => self.previous.as_mut(),
            }
            .unwrap();
            if self.fault == Fault::GoNotSent && who == Brain::Candidate {
                return Err("injected pre-GO disconnect".into());
            }
            peer.input
                .write_all(b"go\n")
                .await
                .map_err(|e| e.to_string())
        }

        async fn reap(&mut self, who: Brain) -> Phase {
            let peer = match who {
                Brain::Previous => self.previous.take(),
                Brain::Candidate => self.candidate.take(),
            };
            if let Some(mut peer) = peer {
                peer.process.kill().await.map_err(|e| e.to_string())?;
            }
            Ok(())
        }

        async fn terminate_bridges(&mut self) {
            self.stopped = true;
            assert!(matches!(
                self.book.status(self.id),
                Some(DeployStatus::RecoveryFailed { .. })
            ));
        }
    }

    #[tokio::test]
    async fn hot_switch_single_writer_and_one_pre_go_rollback() {
        use Brain::*;
        for fault in [Fault::None, Fault::Candidate, Fault::Both, Fault::GoNotSent] {
            let dir = tempfile::tempdir().unwrap();
            let mut old = Peer::spawn(&dir.path().join("fixture.db"));
            assert_eq!(old.request("boot").await.unwrap(), "ok");
            let book = StatusBook::default();
            let id = book.queue();
            assert_eq!(book.status(id), Some(DeployStatus::Queued));
            let mut fixture = Fixture {
                old,
                dir,
                book: book.clone(),
                id,
                fault,
                candidate: None,
                previous: None,
                attached: Vec::new(),
                stopped: false,
            };
            let result = switch(&book, id, &mut fixture).await;
            assert_eq!(book.status(id), Some(result.clone()));
            match fault {
                Fault::None => {
                    assert_eq!(result, DeployStatus::Switched);
                    assert_eq!(fixture.attached, [Candidate]);
                }
                Fault::Candidate | Fault::GoNotSent => {
                    assert_eq!(
                        result,
                        DeployStatus::NotSwitched {
                            reason: if fault == Fault::Candidate {
                                "injected ready failure"
                            } else {
                                "injected pre-GO disconnect"
                            }
                            .into()
                        }
                    );
                    assert_eq!(fixture.attached, [Candidate, Previous]);
                }
                Fault::Both => {
                    assert!(matches!(result, DeployStatus::RecoveryFailed { .. }));
                    assert_eq!(fixture.attached, [Candidate, Previous]);
                    assert!(fixture.stopped);
                }
            }
            if fault != Fault::Both {
                // This is intentionally read *after* switch() returns: GO must not wait for a
                // post-GO response and convert its absence into a rollback of committed work.
                let peer = if fault == Fault::None {
                    &mut fixture.candidate
                } else {
                    &mut fixture.previous
                };
                assert_eq!(
                    peer.as_mut()
                        .unwrap()
                        .output
                        .next_line()
                        .await
                        .unwrap()
                        .as_deref(),
                    Some("ok")
                );
                assert!(!fixture.stopped);
            }
            fixture.reap(Candidate).await.unwrap();
            fixture.reap(Previous).await.unwrap();
        }
    }
}
