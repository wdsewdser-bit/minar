use super::*;
use std::os::windows::{io::AsRawHandle, process::CommandExt};

/// `daemon` was null for a shell job, which is read like a missing one.
pub(super) const OLD_RECORDS: &str = r#"[
    {"name": "Local\\Minar.Background.0123456789012345678901234567890123456789", "session": "s", "pid": 7,
     "created": 134000000000000000, "members": [[7, 134000000000000000]], "expires": 1766600000000},
    {"name": "Local\\Minar.Background.0123456789012345678901234567890123456789", "session": "s", "pid": 7,
     "created": 134000000000000000, "members": [], "expires": 1766600000000, "daemon": {
        "daemon_id": "web", "cmd": "npm start", "state": "running", "pid": 7, "port": 3000,
        "cleanup_incomplete": false, "started_at_ms": 1766600000000}}]"#;

impl platform::Group {
    /// Nothing in the group can vouch for it any more.
    pub(super) fn damage(&mut self) {
        self.created += 1;
        self.members.iter_mut().for_each(|(_, created)| *created += 1);
    }
}

#[test]
fn a_name_without_a_member_that_vouches_for_it_is_no_authority() {
    let data = Data::new();
    let mut group = Group::registered(&data.owner("a"));
    let stranger_job = JobObject::retention_candidate().unwrap();
    let mut stranger = Group::start(&stranger_job);
    let right = data.records().remove(0);
    let mut wrong_name = right.group.clone();
    wrong_name.name = stranger_job.retention_name().unwrap().to_owned();
    assert_eq!(wrong_name.live().err().unwrap().kind(), io::ErrorKind::InvalidData);
    data.edit(|records| {
        records[0].group.damage();
        records[0].expires = 0;
    });
    assert_eq!(reap_background(data.root()).unwrap_err().kind(), io::ErrorKind::InvalidData);
    assert!(group.runs() && stranger.runs());
    // A number that another process of the same Job has now does not outweigh a member that still runs.
    data.edit(|records| {
        records[0].group.members = right.group.members.clone();
    });
    reap_background(data.root()).unwrap();
    assert!(group.ends() && stranger.runs());
}

/// A process on its way out still counts as active but takes no new handle. An empty DACL
/// gives the same answer for as long as the test needs.
fn refuse_new_handles(child: &Child) {
    use windows_sys::Win32::Security::*;
    unsafe {
        let (mut acl, mut sd): (ACL, SECURITY_DESCRIPTOR) = std::mem::zeroed();
        let sd: PSECURITY_DESCRIPTOR = (&mut sd as *mut SECURITY_DESCRIPTOR).cast();
        assert_ne!(InitializeAcl(&mut acl, size_of::<ACL>() as u32, ACL_REVISION), 0);
        assert_ne!(InitializeSecurityDescriptor(sd, 1), 0);
        assert_ne!(SetSecurityDescriptorDacl(sd, 1, &acl, 0), 0);
        assert_ne!(SetKernelObjectSecurity(child.as_raw_handle(), DACL_SECURITY_INFORMATION, sd), 0);
    }
}

#[test]
fn a_group_that_is_just_exiting_is_not_a_failed_registration() {
    use windows_sys::Win32::System::Threading::CREATE_SUSPENDED;
    let data = Data::new();
    let job = JobObject::retention_candidate().unwrap();
    // Never resumed: no console host joins the group.
    let group = Group(runs_a_minute().creation_flags(CREATE_SUSPENDED).spawn().unwrap());
    job.assign_process(group.0.as_raw_handle()).unwrap();
    refuse_new_handles(&group.0);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(200));
            job.terminate(1).unwrap();
        });
        data.owner("a").retain_child(&job, &group.0).unwrap();
    });
    assert!(data.records().iter().all(|r| !r.group.members.is_empty()), "registered a group with nothing left in it");
}

#[test]
fn a_process_that_joined_after_the_registration_still_ends_with_its_group() {
    let data = Data::new();
    let job = JobObject::retention_candidate().unwrap();
    let mut first = Group::start(&job);
    data.owner("a").retain_child(&job, &first.0).unwrap();
    let mut later = Group::start(&job);
    drop(job);
    reap_background(data.root()).unwrap();
    first.0.kill().unwrap();
    assert!(first.ends());
    // Windows reports the exit a moment before the Job stops listing the process, so the
    // sweep that lets go of it may be a later one.
    wait_for("a record that no longer relies on the first process", || {
        reap_background(data.root()).unwrap();
        let group = data.records().remove(0).group;
        group.pid != first.0.id() && group.members.contains(&(group.pid, group.created))
    });
    data.edit(|records| records[0].expires = 0);
    reap_background(data.root()).unwrap();
    assert!(later.ends());
}

#[test]
#[ignore = "the process that the next test starts"]
fn hot_child_fixture() {
    let Some(root) = std::env::var_os("MINAR_TEST_BACKGROUND_ROOT") else { return };
    let owner =
        BackgroundOwner { root: root.into(), session: "hot".into(), policy: Default::default(), breakaway: true };
    let job = JobObject::retention_candidate().unwrap();
    let child = crate::windows_process::spawn_in_job_with_breakaway(&mut runs_a_minute(), &job, true).unwrap();
    owner.retain_child(&job, &child).unwrap();
    platform::let_go(child);
}

#[test]
fn a_registered_group_outlives_the_server_and_the_job_of_the_server() {
    let data = Data::new();
    let brain = JobObject::brain_job().unwrap();
    let mut command = Command::new(std::env::current_exe().unwrap());
    let fixture = format!("{}::hot_child_fixture", module_path!().split_once("::").unwrap().1);
    command.args(["--exact", &fixture, "--ignored"]).env("MINAR_TEST_BACKGROUND_ROOT", data.root());
    let mut server = Group(crate::spawn_in_job(&mut command, &brain).unwrap());
    assert!(server.ends() && server.0.wait().unwrap().success());
    drop(brain);
    let records = data.records();
    assert_eq!(records.len(), 1);
    let job = records[0].group.live().unwrap().expect("the group runs on");
    assert!(!job.kill_on_close().unwrap(), "the end of the last handle must not end the group");
}

#[test]
fn a_shell_job_of_an_older_version_has_no_service() {
    let old = r#"{"name": "", "session": "s", "pid": 7, "created": 8, "members": [], "expires": 9, "daemon": null}"#;
    assert!(serde_json::from_str::<Record>(old).unwrap().daemon.is_none());
}
