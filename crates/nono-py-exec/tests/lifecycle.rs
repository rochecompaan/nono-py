//! Kills callers and supervisors of real commands.
#![cfg(target_os = "macos")]

mod common;

use std::{
    fs,
    path::Path,
    process::{Child, Command},
    time::Duration,
};

use common::{Supervisor, TempDir, shell, wait_for};
use nono_py_exec::{
    darwin::{DarwinApi, SystemApi},
    lifecycle::{LifecycleState, LifecycleStatus, STATUS_FILE},
    protocol::{CleanupOutcome, ExecutionRequest, ProcessIdentity, SupervisorMessage},
};

/// A command with a descendant in its own session, and a process outside it.
struct Scene {
    work: TempDir,
    status: TempDir,
    bystander: Child,
    api: SystemApi,
}

impl Scene {
    fn new(name: &str) -> Self {
        Self {
            work: TempDir::new(&format!("{name}-work")),
            status: TempDir::new(&format!("{name}-status")),
            bystander: Command::new("/bin/sleep").arg("60").spawn().unwrap(),
            api: SystemApi::load().unwrap(),
        }
    }

    fn request(&self) -> ExecutionRequest {
        let dir = self.work.0.display();
        // Perl is part of macOS and can call setsid.
        let mut request = shell(
            &format!(
                "/usr/bin/perl -MPOSIX -e 'if (!fork) {{ setsid(); open(F, \">{dir}/tmp\"); \
                 print F $$; close F; rename(\"{dir}/tmp\", \"{dir}/pid\"); sleep 60 }}'; \
                 sleep 60"
            ),
            &self.work.0,
        );
        request.lifecycle_dir = Some(self.status.0.clone());
        request
    }

    fn status(&self) -> LifecycleStatus {
        serde_json::from_slice(&fs::read(self.status.path(STATUS_FILE)).unwrap()).unwrap()
    }

    fn descendant(&self) -> ProcessIdentity {
        let file = self.work.path("pid");
        wait_for("the descendant", || file.exists());
        let pid = fs::read_to_string(file).unwrap().parse().unwrap();
        self.api.process_info(pid).unwrap().unwrap().identity
    }

    fn is_alive(&self, process: &ProcessIdentity) -> bool {
        self.api
            .process_info(process.pid)
            .unwrap()
            .is_some_and(|info| info.identity == *process && !info.zombie)
    }

    fn assert_cleaned(&mut self, descendant: &ProcessIdentity) {
        wait_for("the terminal status", || {
            matches!(
                self.status().state,
                LifecycleState::Succeeded | LifecycleState::Failed
            )
        });
        let status = self.status();
        assert_eq!(status.state, LifecycleState::Succeeded, "{status:?}");
        assert!(!self.is_alive(descendant));
        assert!(!self.is_alive(&status.child.unwrap()));
        assert!(self.bystander.try_wait().unwrap().is_none());
    }
}

impl Drop for Scene {
    fn drop(&mut self) {
        let _ = self.bystander.kill();
        let _ = self.bystander.wait();
    }
}

/// Runs this test binary again as a caller that can be killed.
fn spawn_caller(request: &Path) -> Child {
    use std::os::unix::process::CommandExt;
    Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "caller_process", "--ignored", "--nocapture"])
        .env("NONO_TEST_REQUEST", request)
        .process_group(0)
        .spawn()
        .unwrap()
}

#[test]
#[ignore = "a helper process for the other tests"]
fn caller_process() {
    let Some(path) = std::env::var_os("NONO_TEST_REQUEST") else {
        return;
    };
    let mut request: ExecutionRequest = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    request.caller_pid = std::process::id() as i32;
    let mut supervisor = Supervisor::start(&request);
    while supervisor.next().is_some() {}
}

fn caller_dies(name: &str, kill: fn(&mut Child)) {
    let mut scene = Scene::new(name);
    let request = scene.status.path("request.json");
    fs::write(&request, serde_json::to_vec(&scene.request()).unwrap()).unwrap();
    let mut caller = spawn_caller(&request);
    let descendant = scene.descendant();
    kill(&mut caller);
    caller.wait().unwrap();
    scene.assert_cleaned(&descendant);
}

#[test]
fn killing_the_caller_stops_the_command() {
    caller_dies("caller-killed", |caller| caller.kill().unwrap());
}

#[test]
fn killing_the_callers_process_group_stops_the_command() {
    caller_dies("group-killed", |caller| {
        // SAFETY: the caller is an unreaped child that leads its own group.
        assert_eq!(
            unsafe { libc::killpg(caller.id() as i32, libc::SIGKILL) },
            0
        );
    });
}

#[test]
fn closing_the_control_socket_stops_the_command() {
    let mut scene = Scene::new("control-closed");
    let supervisor = Supervisor::start(&scene.request());
    let descendant = scene.descendant();
    supervisor
        .control
        .shutdown(std::net::Shutdown::Both)
        .unwrap();
    scene.assert_cleaned(&descendant);
}

#[test]
fn a_claimed_status_prevents_the_start() {
    let scene = Scene::new("claimed");
    fs::write(scene.status.path(STATUS_FILE), "runner").unwrap();
    let mut supervisor = Supervisor::start(&scene.request());
    assert_not_started(supervisor.next());
    assert!(!scene.work.path("pid").exists());
}

#[test]
fn a_status_that_the_command_can_change_prevents_the_start() {
    let scene = Scene::new("forged");
    let marker = scene.work.path("marker");
    let mut request = shell(&format!("touch {}", marker.display()), &scene.work.0);
    request.lifecycle_dir = Some(scene.work.0.clone());
    let mut supervisor = Supervisor::start(&request);
    assert_not_started(supervisor.next());
    assert!(!marker.exists());
}

fn assert_not_started(message: Option<SupervisorMessage>) {
    assert!(
        matches!(
            message,
            Some(SupervisorMessage::Finished {
                cleanup: CleanupOutcome::NotStarted,
                error: Some(_),
                ..
            })
        ),
        "{message:?}"
    );
}

#[test]
fn a_killed_supervisor_leaves_a_status_that_shows_its_death() {
    let scene = Scene::new("supervisor-killed");
    let mut supervisor = Supervisor::start(&scene.request());
    let descendant = scene.descendant();
    supervisor.process.kill().unwrap();
    supervisor.process.wait().unwrap();
    std::thread::sleep(Duration::from_millis(100));

    let status = scene.status();
    assert_eq!(status.state, LifecycleState::Running);
    assert!(!scene.is_alive(&status.supervisor));

    // Nothing else cleans up this command, so the test must.
    for process in [status.child.unwrap(), descendant] {
        let token = scene.api.audit_token(process.pid).unwrap().unwrap();
        scene.api.signal(&token, libc::SIGKILL).unwrap();
    }
}
