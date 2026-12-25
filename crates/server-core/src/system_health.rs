//! Real host system telemetry for the `system.health` RPC:
//! disk volumes (free/total/thresholds), SQLite DB & WAL sizes, schema version,
//! read pool status, build commit, and runtime hot-deploy readiness.

use std::path::{Path, PathBuf};

use harness_store::{
    volume_space,
    writer::{FAIL_CLOSED_FREE_BYTES_DEFAULT, WARN_FREE_BYTES_DEFAULT},
    DiskSpaceStatus, Store, VolumeSpace, MIGRATIONS,
};
use serde::Serialize;
use serde_json::{json, Value};

use crate::{auth, backend_build_commit, Result};

/// Snapshot of runtime-owned hot-deploy readiness and active workload counts.
#[derive(Clone, Debug, Default, Serialize)]
pub struct RuntimeHealthSnapshot {
    pub hot_deploy_ready: bool,
    pub hot_draining: bool,
    pub hot_deploy_blockers: Vec<String>,
    pub running_background_jobs: usize,
    pub running_daemons: usize,
    pub running_subagents: usize,
    pub active_turns: usize,
    pub active_sessions: usize,
    pub default_workspace_root: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct VolumeDiskInfo {
    pub label: String,
    pub role: String,
    pub path: String,
    pub free_bytes: u64,
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub used_percent: f64,
    pub status: &'static str,
}

fn file_size_bytes(path: &Path) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

fn existing_ancestor(path: &Path) -> Option<&Path> {
    path.ancestors().find(|p| p.exists())
}

/// Which volume holds a path, and the name that the user knows the volume by.
#[cfg(windows)]
fn volume_of(path: &Path) -> (String, String) {
    let Some(std::path::Component::Prefix(prefix)) = path.components().next() else {
        return ("/".to_owned(), "/".to_owned());
    };
    let raw = prefix.as_os_str().to_string_lossy();
    let drive = raw.strip_prefix(r"\\?\").unwrap_or(raw.as_ref()).trim_end_matches('\\').to_ascii_uppercase();
    (drive.clone(), drive)
}

/// Which volume holds a path, and the folder where that volume is mounted.
#[cfg(unix)]
fn volume_of(path: &Path) -> (String, String) {
    use std::os::unix::fs::MetadataExt;
    let device = |path: &Path| std::fs::metadata(path).ok().map(|found| found.dev());
    let existing = existing_ancestor(path).unwrap_or(path);
    let own = device(existing);
    let mount = existing.ancestors().take_while(|folder| device(folder) == own).last().unwrap_or(existing);
    let label = mount.to_string_lossy().into_owned();
    (own.map_or_else(|| label.clone(), |id| id.to_string()), label)
}

#[cfg(not(any(windows, unix)))]
fn volume_of(_path: &Path) -> (String, String) {
    ("/".to_owned(), "/".to_owned())
}

/// "critical" means that new tool output is refused. Only the volume with the data does that, so a full volume with
/// the program or a project is a warning.
fn volume_status(free_bytes: u64, holds_data: bool, data: Option<DiskSpaceStatus>) -> &'static str {
    let (low, refuses) = match data.filter(|_| holds_data) {
        Some(data) => (data.warning_below_threshold, data.fail_closed),
        None => (free_bytes < WARN_FREE_BYTES_DEFAULT, holds_data && free_bytes < FAIL_CLOSED_FREE_BYTES_DEFAULT),
    };
    match (refuses, low) {
        (true, _) => "critical",
        (false, true) => "warning",
        (false, false) => "ok",
    }
}

fn compute_used_percent(used_bytes: u64, total_bytes: u64) -> f64 {
    if total_bytes == 0 {
        0.0
    } else {
        ((used_bytes as f64 / total_bytes as f64) * 1000.0).round() / 10.0
    }
}

/// Collect disk volume telemetry for the data directory, release binary, and default workspace.
pub fn collect_disk_volumes(store: &Store, workspace_dir: Option<&Path>, release_dir: Option<&Path>) -> Value {
    let data_status = store.disk_space_status().ok();

    let mut candidates: Vec<(&'static str, PathBuf)> = vec![("data", store.root_dir().to_path_buf())];
    if let Some(rel) = release_dir {
        candidates.push(("release", rel.to_path_buf()));
    } else if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            candidates.push(("release", parent.to_path_buf()));
        }
    }
    if let Some(ws) = workspace_dir {
        candidates.push(("workspace", ws.to_path_buf()));
    } else if let Ok(cwd) = std::env::current_dir() {
        candidates.push(("workspace", cwd));
    }

    struct Acc {
        key: String,
        label: String,
        roles: Vec<&'static str>,
        path: PathBuf,
        is_data: bool,
    }
    let mut grouped: Vec<Acc> = Vec::new();
    for (role, path) in candidates {
        let canonical = std::fs::canonicalize(&path).unwrap_or(path);
        let (key, label) = volume_of(&canonical);
        if let Some(existing) = grouped.iter_mut().find(|g| g.key == key) {
            if !existing.roles.contains(&role) {
                existing.roles.push(role);
            }
            if role == "data" {
                existing.is_data = true;
            }
        } else {
            grouped.push(Acc { key, label, roles: vec![role], path: canonical, is_data: role == "data" });
        }
    }

    let mut volumes = Vec::with_capacity(grouped.len());
    for entry in grouped {
        let measured = existing_ancestor(&entry.path).and_then(|path| volume_space(path).ok());
        let reported =
            || data_status.filter(|_| entry.is_data).map(|s| VolumeSpace { available: s.available_bytes, total: 0 });
        let Some(VolumeSpace { available: free_bytes, total: total_bytes }) = measured.or_else(reported) else {
            continue;
        };
        let used_bytes = total_bytes.saturating_sub(free_bytes);
        let display_path =
            entry.path.to_string_lossy().strip_prefix(r"\\?\").unwrap_or(&entry.path.to_string_lossy()).to_owned();
        volumes.push(VolumeDiskInfo {
            label: entry.label,
            role: entry.roles.join("+"),
            path: display_path,
            free_bytes,
            total_bytes,
            used_bytes,
            used_percent: compute_used_percent(used_bytes, total_bytes),
            status: volume_status(free_bytes, entry.is_data, data_status),
        });
    }

    let warning_below_threshold =
        data_status.is_some_and(|s| s.warning_below_threshold) || volumes.iter().any(|v| v.status != "ok");
    let fail_closed = data_status.is_some_and(|s| s.fail_closed) || volumes.iter().any(|v| v.status == "critical");

    json!({
        "warn_threshold_bytes": WARN_FREE_BYTES_DEFAULT,
        "fail_closed_threshold_bytes": FAIL_CLOSED_FREE_BYTES_DEFAULT,
        "warning_below_threshold": warning_below_threshold,
        "fail_closed": fail_closed,
        "volumes": volumes,
    })
}

/// Collect SQLite database file sizes, schema version, and read pool metrics.
pub fn collect_database_health(store: &Store, rpc_read_slots_available: usize) -> Result<Value> {
    let root = store.root_dir();
    let db_bytes = file_size_bytes(&root.join("database.sqlite"));
    let wal_bytes = file_size_bytes(&root.join("database.sqlite-wal"));
    let shm_bytes = file_size_bytes(&root.join("database.sqlite-shm"));

    let fallback_version = MIGRATIONS.last().map(|m| m.version).unwrap_or(0);
    let schema_version: i64 = store
        .read_with(|db| {
            let ver: i64 = db
                .query_row("SELECT COALESCE(MAX(version), 0) FROM schema_migration", [], |r| r.get(0))
                .unwrap_or(fallback_version);
            Ok(ver)
        })
        .unwrap_or(fallback_version);

    Ok(json!({
        "db_bytes": db_bytes,
        "wal_bytes": wal_bytes,
        "shm_bytes": shm_bytes,
        "schema_version": schema_version,
        "read_pool_size": store.read_pool_size(),
        "rpc_read_slots_available": rpc_read_slots_available,
    }))
}

/// Build the full `system.health` RPC response JSON.
pub fn collect_system_health(
    store: &Store,
    server_instance_id: &str,
    rpc_read_slots_available: usize,
    frontend_commit: Option<String>,
    runtime: RuntimeHealthSnapshot,
) -> Result<Value> {
    let disks = collect_disk_volumes(store, runtime.default_workspace_root.as_deref(), None);
    let database = collect_database_health(store, rpc_read_slots_available)?;
    Ok(json!({
        "ok": true,
        "observed_at_ms": auth::now_ms(),
        "backend_commit": backend_build_commit(),
        "frontend_commit": frontend_commit,
        "server_instance_id": server_instance_id,
        "disks": disks,
        "database": database,
        "hot_deploy_ready": runtime.hot_deploy_ready,
        "hot_draining": runtime.hot_draining,
        "hot_deploy_blockers": runtime.hot_deploy_blockers,
        "running_background_jobs": runtime.running_background_jobs,
        "running_daemons": runtime.running_daemons,
        "running_subagents": runtime.running_subagents,
        "active_turns": runtime.active_turns,
        "active_sessions": runtime.active_sessions,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_store::StoreConfig;

    #[test]
    fn collect_system_health_reports_real_sqlite_and_disk_telemetry() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(StoreConfig::new(dir.path())).unwrap();
        let health = collect_system_health(
            &store,
            "inst_test",
            7,
            Some("abc12345".into()),
            RuntimeHealthSnapshot {
                hot_deploy_ready: true,
                hot_draining: false,
                hot_deploy_blockers: vec![],
                running_background_jobs: 0,
                running_daemons: 0,
                running_subagents: 0,
                active_turns: 0,
                active_sessions: 0,
                default_workspace_root: Some(dir.path().to_path_buf()),
            },
        )
        .unwrap();

        assert_eq!(health["ok"], true);
        assert_eq!(health["server_instance_id"], "inst_test");
        assert_eq!(health["frontend_commit"], "abc12345");
        assert_eq!(health["database"]["schema_version"], MIGRATIONS.last().unwrap().version);
        assert_eq!(health["database"]["read_pool_size"], 8);
        assert_eq!(health["database"]["rpc_read_slots_available"], 7);
        assert!(health["database"]["db_bytes"].as_u64().unwrap() > 0);
        assert_eq!(health["disks"]["warn_threshold_bytes"], WARN_FREE_BYTES_DEFAULT);
        assert_eq!(health["disks"]["fail_closed_threshold_bytes"], FAIL_CLOSED_FREE_BYTES_DEFAULT);
        let volumes = health["disks"]["volumes"].as_array().unwrap();
        assert!(!volumes.is_empty(), "expected at least data volume");
        assert!(volumes[0]["role"].as_str().unwrap().contains("data"));
        assert!(volumes[0]["free_bytes"].as_u64().unwrap() > 0);
        assert!(volumes[0]["total_bytes"].as_u64().unwrap() > 0);
        assert_eq!(health["hot_deploy_ready"], true);
        assert_eq!(health["hot_deploy_blockers"], json!([]));
    }

    /// The user is told that the space protection is active. That is true only when the volume with the data is full.
    #[test]
    fn only_the_volume_with_the_data_can_be_critical() {
        let (low, almost_full) = (WARN_FREE_BYTES_DEFAULT - 1, FAIL_CLOSED_FREE_BYTES_DEFAULT - 1);
        for (free, holds_data, status) in [
            (WARN_FREE_BYTES_DEFAULT, true, "ok"),
            (low, true, "warning"),
            (almost_full, true, "critical"),
            (WARN_FREE_BYTES_DEFAULT, false, "ok"),
            (low, false, "warning"),
            (almost_full, false, "warning"),
        ] {
            assert_eq!(volume_status(free, holds_data, None), status, "{free} free, data: {holds_data}");
        }
        // The store knows its own limits.
        let data = DiskSpaceStatus { available_bytes: 0, warning_below_threshold: true, fail_closed: true };
        assert_eq!(volume_status(u64::MAX, true, Some(data)), "critical");
        assert_eq!(volume_status(u64::MAX, false, Some(data)), "ok");
    }

    #[test]
    fn a_volume_is_named_after_its_drive_or_its_mount_point() {
        let here = std::fs::canonicalize(std::env::temp_dir()).unwrap();
        let (volume, label) = volume_of(&here);
        assert_eq!(volume_of(&here.join("not there yet")), (volume, label.clone()));
        if cfg!(windows) {
            assert!(label.ends_with(':'), "{label}");
        } else {
            assert!(here.starts_with(&label), "{label}");
        }
    }
}
