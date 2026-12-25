//! Checks how the client handles failures that Python code cannot cause.
#![cfg(target_os = "macos")]

mod common;

use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command, thread};

use common::{TempDir, request, shell, wait_for};
use nono_py_exec::{
    client::execute,
    darwin::{DarwinApi, SystemApi},
};

const SUPERVISOR: &str = env!("CARGO_BIN_EXE_nono-py-supervisor");

fn supervisor() -> &'static Path {
    Path::new(SUPERVISOR)
}

fn is_alive(pid: i32) -> bool {
    let info = SystemApi::load().unwrap().process_info(pid).unwrap();
    info.is_some_and(|info| !info.zombie)
}

#[test]
fn a_run_returns_the_exit_code_and_both_streams() {
    let dir = TempDir::new("client-run");
    // More than a pipe holds.
    let script = "head -c 300000 /dev/zero; printf err >&2; exit 3";
    let output = execute(supervisor(), shell(script, &dir.0)).unwrap();
    assert_eq!(output.exit_code, 3);
    assert_eq!(output.stdout.len(), 300_000);
    assert_eq!(output.stderr, b"err");
}

#[test]
fn a_setup_failure_returns_its_exit_code_and_message() {
    let dir = TempDir::new("client-setup");
    let mut request = request("/usr/bin/true", &[], &dir.0);
    request.working_directory = Some(b"/does/not/exist".to_vec());
    let output = execute(supervisor(), request).unwrap();
    assert_eq!(output.exit_code, 126);
    assert_eq!(output.stderr, b"nono: failed to chdir\n");
}

#[test]
fn a_broken_supervisor_is_an_error_and_starts_nothing() {
    let dir = TempDir::new("client-broken");
    let marker = dir.path("marker");
    for program in ["/does/not/exist", "/usr/bin/true"] {
        let request = request("/usr/bin/touch", &[marker.to_str().unwrap()], &dir.0);
        assert!(execute(Path::new(program), request).is_err(), "{program}");
    }
    assert!(!marker.exists());
}

#[test]
fn a_request_that_is_too_large_is_an_error() {
    let dir = TempDir::new("client-large");
    let argument = "x".repeat(nono_py_exec::protocol::MAX_MESSAGE);
    let error = execute(supervisor(), request("/bin/echo", &[&argument], &dir.0));
    let error = error.err().unwrap().to_string();
    assert!(error.contains("limit"), "{error}");
}

#[test]
fn the_supervisor_gets_only_home_from_the_environment() {
    let dir = TempDir::new("client-environment");
    // This replacement for the supervisor writes its environment and exits.
    let fake = dir.path("supervisor");
    let out = dir.path("environment");
    let script = format!("#!/bin/sh\n/usr/bin/env > {}\n", out.display());
    fs::write(&fake, script).unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(execute(&fake, shell("true", &dir.0)).is_err());
    let environment = fs::read_to_string(out).unwrap();
    let names = environment
        .lines()
        .filter_map(|line| line.split('=').next());
    // The shell itself adds the last three.
    let unexpected: Vec<_> = names
        .filter(|name| !["HOME", "PWD", "SHLVL", "_"].contains(name))
        .collect();
    assert!(unexpected.is_empty(), "{unexpected:?}");
}

#[test]
fn a_killed_supervisor_is_an_error_and_its_command_is_stopped() {
    let dir = TempDir::new("client-killed");
    let (pids, ready) = (dir.path("pids"), dir.path("ready"));
    let script = format!(
        "sleep 60 >/dev/null 2>&1 & echo $PPID > {0}; echo $$ >> {0}; echo $! >> {0}; \
         touch {1}; sleep 60",
        pids.display(),
        ready.display()
    );
    let request = shell(&script, &dir.0);
    let run = thread::spawn(move || execute(supervisor(), request));
    wait_for("the command", || ready.exists());
    let pids: Vec<i32> = fs::read_to_string(&pids)
        .unwrap()
        .lines()
        .map(|line| line.parse().unwrap())
        .collect();
    // SAFETY: the client has not reaped the supervisor.
    assert_eq!(unsafe { libc::kill(pids[0], libc::SIGKILL) }, 0);
    let error = run.join().unwrap().err().unwrap().to_string();
    assert!(error.contains("supervisor"), "{error}");
    assert!(error.contains("were stopped"), "{error}");
    assert!(!is_alive(pids[1]) && !is_alive(pids[2]));
}

#[test]
fn a_closed_standard_input_reads_as_empty() {
    // Closing descriptor 0 would affect the other tests, so a second process does it.
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "closed_input_process", "--ignored"])
        .status()
        .unwrap();
    assert!(status.success());
}

#[test]
#[ignore = "a helper process for another test"]
fn closed_input_process() {
    let dir = TempDir::new("client-stdin");
    // SAFETY: nothing else in this process uses standard input.
    unsafe { libc::close(0) };
    let output = execute(supervisor(), shell("cat; echo done", &dir.0)).unwrap();
    assert_eq!(output.stdout, b"done\n");
}
