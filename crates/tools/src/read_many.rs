//! One explicitly read-only run_code operation. No runner, gateway lock,
//! write journal, permissions state or model callbacks enter the workers.
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::{fs, path::Path, thread};

use serde::Deserialize;
use serde_json::Value;

use crate::{read_file_with_cancel, resolve_workspace_path, CancelToken, ReadOptions, ToolsError};

const MAX_ITEMS: usize = 64;
const MAX_INPUT: u64 = 8 * 1024 * 1024;
const MAX_REPLY: usize = 1024 * 1024;
const MAX_WORKERS: usize = 4;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    path: String,
    start: Option<usize>,
    end: Option<usize>,
    #[serde(default)]
    outline_only: bool,
}

fn active(cancel: Option<&CancelToken>) -> Result<(), ToolsError> {
    if cancel.is_some_and(CancelToken::is_cancelled) {
        return Err(ToolsError::Cancelled("CANCELLED: read_many".into()));
    }
    Ok(())
}

/// Validate every input before dispatch. Only ordinary files in this workspace
/// participate; use h.read for uploads and individual large reads.
pub fn read_many(
    root: &Path,
    args: &Value,
    cancel: Option<&CancelToken>,
) -> Result<Value, ToolsError> {
    active(cancel)?;
    let reads = args["reads"]
        .as_array()
        .filter(|a| (1..=MAX_ITEMS).contains(&a.len()))
        .ok_or_else(|| {
            ToolsError::InvalidArgument(format!("read_many expects 1..={MAX_ITEMS} files"))
        })?;
    let mut requests = Vec::with_capacity(reads.len());
    let mut left = MAX_INPUT;
    for item in reads {
        active(cancel)?;
        let request: Request = serde_json::from_value(item.clone())
            .map_err(|e| ToolsError::InvalidArgument(format!("invalid read_many item: {e}")))?;
        let start = request.start.unwrap_or(1);
        if start == 0 || request.end.is_some_and(|n| n < start) {
            return Err(ToolsError::InvalidArgument(format!(
                "invalid read_many range: {}",
                request.path
            )));
        }
        let path = resolve_workspace_path(root, &request.path)?;
        let file = fs::metadata(&path.abs).map_err(|err| match err.kind() {
            std::io::ErrorKind::NotFound => ToolsError::NotFound { path: path.display },
            _ => err.into(),
        })?;
        if !file.is_file() || file.len() > left {
            return Err(ToolsError::InvalidArgument(
                "read_many requires regular workspace files totaling at most 8 MiB; use h.read separately".into(),
            ));
        }
        left -= file.len();
        requests.push(request);
    }
    ordered_reads(&requests, cancel, |r| {
        // Use the ordinary checked resolver again at open, not an unchecked absolute path.
        let options = ReadOptions {
            start: r.start,
            end: r.end,
            outline_only: r.outline_only,
        };
        let result = read_file_with_cancel(root, &r.path, options, cancel)?;
        if result.numbered_content.len() + result.content.len() > MAX_REPLY {
            return Err(too_large());
        }
        Ok(serde_json::to_value(result)?)
    })
}

fn too_large() -> ToolsError {
    ToolsError::InvalidArgument(
        "read_many results exceed 1 MiB; narrow start/end or use h.read separately".into(),
    )
}

fn ordered_reads<T: Sync>(
    requests: &[T],
    cancel: Option<&CancelToken>,
    read: impl Fn(&T) -> Result<Value, ToolsError> + Sync,
) -> Result<Value, ToolsError> {
    active(cancel)?;
    let count = requests.len();
    let width = thread::available_parallelism()
        .map_or(2, usize::from)
        .clamp(2, MAX_WORKERS)
        .min(count.max(1));
    let next_idx = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    let slots: Vec<Mutex<Option<Result<Value, ToolsError>>>> =
        (0..count).map(|_| Mutex::new(None)).collect();

    // Spawn at most `width` threads once for the whole batch instead of per chunk.
    // All workers join before any error is propagated; results are consumed strictly in source order.
    thread::scope(|scope| -> Result<(), ToolsError> {
        let mut workers = Vec::with_capacity(width);
        for _ in 0..width {
            let next_idx = &next_idx;
            let failed = &failed;
            let slots = &slots;
            let read = &read;
            workers.push(thread::Builder::new().spawn_scoped(scope, move || {
                loop {
                    if failed.load(Ordering::Relaxed) || active(cancel).is_err() {
                        break;
                    }
                    let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                    if idx >= count {
                        break;
                    }
                    let outcome = active(cancel).and_then(|()| read(&requests[idx]));
                    if outcome.is_err() {
                        failed.store(true, Ordering::Relaxed);
                    }
                    *slots[idx].lock().expect("read_many slot lock") = Some(outcome);
                }
            })?);
        }
        for worker in workers {
            worker
                .join()
                .map_err(|_| ToolsError::InvalidArgument("read_many worker failed".into()))?;
        }
        Ok(())
    })?;

    active(cancel)?;
    let mut results = Vec::with_capacity(count);
    let mut remaining = MAX_REPLY - 2; // array brackets, plus separators below
    for slot in slots {
        active(cancel)?;
        let value = match slot.into_inner().expect("read_many slot lock") {
            Some(res) => res?,
            None => return Err(ToolsError::Cancelled("CANCELLED: read_many".into())),
        };
        let bytes = serde_json::to_vec(&value)?.len() + usize::from(!results.is_empty());
        remaining = remaining.checked_sub(bytes).ok_or_else(too_large)?;
        results.push(value);
    }
    active(cancel)?;
    Ok(Value::Array(results))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Barrier;

    #[test]
    fn read_many_overlaps_but_joins_in_request_order_and_cancels_the_whole_group() {
        let together = Barrier::new(2);
        let values = ordered_reads(&[1, 2], None, |i| {
            together.wait(); // Impossible if the host calls are serialized.
            Ok(json!(i))
        })
        .unwrap();
        assert_eq!(values, json!([1, 2]));

        let cancelled = CancelToken::new();
        let result = ordered_reads(&[1, 2], Some(&cancelled), |_| {
            together.wait();
            cancelled.cancel();
            Ok(json!(1))
        });
        assert!(matches!(result, Err(ToolsError::Cancelled(_))));
    }

    #[test]
    fn read_many_reports_the_first_error_in_input_order_even_when_slowest() {
        let (tx, rx) = std::sync::mpsc::channel();
        let rx = std::sync::Mutex::new(rx);
        let result = ordered_reads(&["first", "second"], None, |path| {
            if *path == "first" {
                rx.lock()
                    .unwrap()
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap();
            } else {
                tx.send(()).unwrap();
            }
            Err(ToolsError::NotFound {
                path: path.to_string(),
            })
        });
        assert!(matches!(result, Err(ToolsError::NotFound { path }) if path == "first"));
    }

    #[test]
    fn read_many_checks_every_path_and_uses_a_shared_output_limit() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path();
        let run = |args: Value| read_many(path, &json!({"reads":args}), None);
        fs::write(path.join("sample"), "x".repeat(270_000)).unwrap();
        let item = json!({"path":"sample"});
        assert!(run(json!([item])).is_ok());
        assert!(run(json!([item, item]))
            .unwrap_err()
            .to_string()
            .contains("1 MiB"));
        assert!(run(json!([item, {"path":"never-created","content":"no"}])).is_err());
        assert!(!path.join("never-created").exists());
        assert!(run(json!([item, {"path":"../other"}])).is_err());
        assert!(run(json!([item, {"path":"."}])).is_err());
        assert!(run(json!([item, {"path":"sample","start":0}])).is_err());
        assert!(run(json!(vec![item; MAX_ITEMS + 1])).is_err());
        assert_eq!(fs::metadata(path.join("sample")).unwrap().len(), 270_000);
    }
}
