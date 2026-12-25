//! Linux: /proc describes every process.
use super::{invalid, ProcStat};
use std::{fs, io};

pub(crate) const REGISTRY: &str = "jobs-linux.json";

pub(crate) fn read_stat(pid: u32) -> io::Result<ProcStat> {
    parse_stat(&fs::read(format!("/proc/{pid}/stat"))?).ok_or_else(|| invalid("invalid /proc stat"))
}

fn parse_stat(bytes: &[u8]) -> Option<ProcStat> {
    // comm may contain spaces, unbalanced parentheses, and even non-UTF-8 bytes.
    let tail = std::str::from_utf8(&bytes[bytes.iter().rposition(|&b| b == b')')? + 1..]).ok()?;
    let mut fields = tail.split_whitespace();
    let live = !matches!(fields.next()?, "Z" | "X" | "x");
    let group = fields.nth(1)?.parse().ok()?;
    let session = fields.next()?.parse().ok()?;
    let start = fields.nth(15)?.parse().ok()?;
    Some(ProcStat { group, session, start, live })
}

/// Every process that may belong to the group.
pub(super) fn candidates(_pgid: u32) -> io::Result<Vec<u32>> {
    let mut pids = Vec::new();
    for entry in fs::read_dir("/proc")? {
        pids.extend(entry?.file_name().to_str().and_then(|name| name.parse::<u32>().ok()));
    }
    Ok(pids)
}

/// Start times count from the start of the system, so a record is good for one run of it only.
pub(super) fn boot_id() -> io::Result<String> {
    Ok(fs::read_to_string("/proc/sys/kernel/random/boot_id")?.trim().to_owned())
}

#[test]
fn the_start_time_is_found_behind_any_program_name() {
    let stat = parse_stat(b"42 (space ) ( \xff) S 1 42 42 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 9876 0").unwrap();
    assert_eq!((stat.group, stat.session, stat.start, stat.live), (42, 42, 9876, true));
}
