//! Calls that survive a lost connection.

use super::{ctrl_c::CtrlC, rpc::Rpc, string, Error, ErrorKind, Result};
use harness_server::replay::Cursor;
use serde_json::{json, Value};
use std::time::Duration;

pub(super) struct RunEndpoint<'a> {
    pub(super) url: &'a str,
    pub(super) token: &'a str,
}

async fn retry_transport<T>(mut attempt: impl AsyncFnMut() -> Result<T>) -> Result<T> {
    let mut ctrl_c = CtrlC::listen()?;
    let mut delay = Duration::from_millis(250);
    let mut retries = 5;
    loop {
        let result = tokio::select! {
            () = ctrl_c.pressed() => return Err(Error::interrupted()),
            result = async {
                tokio::time::sleep(delay).await;
                attempt().await
            } => result,
        };
        match result {
            Err(e) if e.kind == ErrorKind::Transport && retries > 0 => {
                retries -= 1;
                delay = (delay * 2).min(Duration::from_secs(5));
            }
            result => return result,
        }
    }
}

impl RunEndpoint<'_> {
    pub(super) async fn call(&self, rpc: &Rpc, method: &str, params: Value) -> Result<Value> {
        match rpc.call(method, params.clone()).await {
            Err(e) if e.kind == ErrorKind::Transport => {}
            result => return result,
        }
        // Use an unsubscribed socket for the reply, so replay traffic cannot
        // fill the notification queue while we are waiting on this command.
        self.reconnect(async |replacement| replacement.call(method, params.clone()).await).await
    }

    pub(super) async fn mutate(&self, rpc: &Rpc, method: &str, mut params: Value) -> Result<Value> {
        // Retries carry the same envelope; in particular turn.send must not enqueue twice.
        Rpc::add_command(&mut params)?;
        self.call(rpc, method, params).await
    }

    pub(super) async fn reply(&self, rpc: &mut Rpc, data: &Value, decision: &str) -> Result<bool> {
        match self
            .mutate(rpc, "permission.reply", json!({"permission_id":data["permission_id"],"decision":decision}))
            .await
        {
            Ok(result) => Ok(result["decision"] == "reject"),
            // A replayed permission may no longer exist after a daemon restart.
            Err(e) if e.kind == ErrorKind::Rpc(-32004) => Ok(false),
            Err(e) => Err(e),
        }
    }

    pub(super) async fn reconnect<T>(&self, mut restore: impl AsyncFnMut(Rpc) -> Result<T>) -> Result<T> {
        retry_transport(async || {
            let replacement = Rpc::connect(self.url, self.token).await?;
            restore(replacement).await
        })
        .await
    }

    pub(super) async fn resubscribe(&self, rpc: &mut Rpc, sid: &str, cursor: &mut Cursor) -> Result<()> {
        eprintln!("Run subscription disconnected; reconnecting (Ctrl+C exits while waiting).");
        *rpc = self
            .reconnect(async |replacement| {
                match replacement.start_subscription(sid, Some(cursor)).await {
                    Ok(_) => {}
                    Err(e) if matches!(e.kind, ErrorKind::Rpc(-32013..=-32011)) => {
                        let accepted = replacement.start_subscription(sid, None).await?;
                        cursor.subscription_key = string(&accepted, "subscription_key");
                        // Keep de-duplication for expired cursors in the same log,
                        // not when this log has been rolled back or replaced.
                        if e.kind == ErrorKind::Rpc(-32013) || cursor.log_epoch != replacement.log_epoch {
                            cursor.log_epoch = replacement.log_epoch.clone();
                            cursor.gseq = "0".to_owned();
                        }
                    }
                    Err(e) => return Err(e),
                }
                Ok(replacement)
            })
            .await?;
        Ok(())
    }
}
