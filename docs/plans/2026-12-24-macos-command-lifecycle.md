# macOS Command Lifecycle Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Make macOS `sandboxed_exec` stop its whole command tree, survive Python caller death, and report durable cleanup status without changing Linux execution behavior.

**Architecture:** A new crate, `crates/nono-py-exec`, holds the protocol, the Darwin process code, the supervisor binary, and the client that starts it. The root `build.rs` builds the binary on macOS and maturin ships it inside the Python package. The PyO3 code in `src/sandboxed_exec.rs` only converts arguments and results. The crate has no PyO3 dependency, so `cargo test` can run all of its tests.

**Tech Stack:** Rust 1.95 and edition 2024, PyO3 0.29, maturin 1.17, serde/serde_json, libc, macOS `libproc`, Mach and `sandbox_check` APIs, Python 3.10–3.14, pytest.

**Spec:** `docs/specs/2026-12-24-macos-command-lifecycle-design.md`

## Global Constraints

- Keep the blocking `sandboxed_exec` behavior and `ExecResult` shape, except for the four behavior changes listed in the spec.
- Add only the optional `lifecycle_dir: str | None = None` public argument.
- Never fork a macOS sandboxed child from the Python caller. Start the supervisor with `posix_spawn`.
- The supervisor never starts a thread.
- Every Darwin signal goes through `proc_signal_with_audittoken`. No signal uses a numeric PID.
- Require macOS 14. Resolve `proc_signal_with_audittoken` and `sandbox_check` with `dlsym` and return a clear error when one is missing.
- Linux execution behavior does not change, and Linux never starts the supervisor.
- Add no Python dependency, root requirement, entitlement, or system extension.
- Limits: 8 MiB per protocol message, 2 s per cleanup attempt, two attempts, 2 s for output EOF.
- Add no production environment switch or fault-injection option for tests. Use fake APIs and real processes.
- Sign off each commit with `git commit -s`.
- Do not publish a package or change publication settings.

## Working without a local Mac

Code marked **macOS** runs only on macOS. If the implementer works on Linux, those steps run in CI on `rochecompaan/nono-py`. Ask the user once for permission to push branches to that fork before Task 0. A step that needs macOS is complete only when its CI job is green. Record the run URL in the task notes.

## Review Focus

- Output pipes: the supervisor must release descriptors 1 and 2 after the fork, and concurrent calls must not inherit each other's pipes. Either mistake turns a normal run into an "incomplete output" error. Tasks 5 and 7 test both.
- Gate: the child must close its copy of the gate's write end. Otherwise supervisor loss leaves a blocked child. Task 5 tests this.
- Policy equality: a field that is lost in `CapabilityData` weakens the sandbox silently. Task 2 compares every public getter.
- `sandbox_check` is variadic. On arm64 a non-variadic Rust declaration passes the name in the wrong place. Task 3 pins the declaration.
- Status forgery: the command must not be able to write `status.json`. Task 7 tests this.

## File Map

| File | Responsibility |
| --- | --- |
| `crates/nono-py-exec/src/protocol.rs` | Message types, framing, limits |
| `crates/nono-py-exec/src/capability.rs` | Complete `CapabilitySet` conversion |
| `crates/nono-py-exec/src/darwin/api.rs` | `DarwinApi` trait, system implementation, test fake |
| `crates/nono-py-exec/src/darwin/membership.rs` | The discovery method that Task 0 selects |
| `crates/nono-py-exec/src/darwin/tree.rs` | Freeze, kill, wait |
| `crates/nono-py-exec/src/darwin/child.rs` | Fork, gate, Seatbelt, exec |
| `crates/nono-py-exec/src/lifecycle.rs` | `status.json` |
| `crates/nono-py-exec/src/supervisor.rs` | Event loop and result |
| `crates/nono-py-exec/src/client.rs` | Spawn, protocol client, output readers |
| `crates/nono-py-exec/src/main.rs` | Supervisor entry point |
| `build.rs` | Builds the supervisor on macOS |

---

### Task 0: Select the descendant discovery method (macOS)

This task produces a decision, not production code. Do not start Task 3 before it is complete. Tasks 1 and 2 do not depend on it.

**Files:**
- Create on branch `spike/macos-membership` only: `spike/membership.c`, `.github/workflows/spike.yml`
- Modify on the feature branch: the "Descendant discovery" section of the spec

**Interfaces:**
- Produces: the decision `tag` or `ancestry`, which selects the code in Task 3.

- [ ] **Step 1: Write the spike program**

Create `spike/membership.c`:

```c
#include <fcntl.h>
#include <libproc.h>
#include <sandbox.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

#define CONTROL "ai.nolabs.nono-py.spike.control"
#define TAG "ai.nolabs.nono-py.spike.tag"
#define OTHER "ai.nolabs.nono-py.other.tag"
#define FILTER_GLOBAL_NAME 2
#define NO_REPORT 0x40000000
#define UNIQ_FLAVOR 17

int sandbox_check(pid_t pid, const char *operation, int type, ...);

struct uniq {
    uint8_t uuid[16];
    uint64_t unique_id, parent_unique_id;
    int32_t version, original_parent_version;
    uint64_t reserved[2];
};
struct record { char name[24]; pid_t pid; int member; int ancestry; };

static int out;

static struct uniq info(pid_t pid) {
    struct uniq u = {0};
    if (proc_pidinfo(pid, UNIQ_FLAVOR, 1, &u, sizeof u) != sizeof u) u.unique_id = 0;
    return u;
}
static int denied(pid_t pid, const char *name) {
    return sandbox_check(pid, "mach-lookup", FILTER_GLOBAL_NAME | NO_REPORT, name);
}
static void apply(const char *profile) {
    char *error = NULL;
    if (sandbox_init(profile, 0, &error) != 0) {
        fprintf(stderr, "sandbox_init: %s\n", error);
        _exit(1);
    }
}
static void report(const char *name, int member, int ancestry) {
    struct record r = {.pid = getpid(), .member = member, .ancestry = ancestry};
    strlcpy(r.name, name, sizeof r.name);
    write(out, &r, sizeof r);
}
static void leaf(const char *name, int member, int ancestry) {
    report(name, member, ancestry);
    execl("/bin/sleep", "sleep", "30", (char *)NULL);
    _exit(1);
}

int main(void) {
    int fds[2], gate[2];
    pipe(fds);
    pipe(gate);
    out = fds[1];
    fcntl(out, F_SETFD, FD_CLOEXEC);

    pid_t root = fork();
    if (root == 0) {
        char byte;
        close(gate[1]);
        read(gate[0], &byte, 1);
        apply("(version 1)(allow default)"
              "(allow mach-lookup (global-name \"" CONTROL "\"))"
              "(deny mach-lookup (global-name \"" TAG "\"))");
        if (fork() == 0) leaf("child", 1, 1);
        if (fork() == 0) { setsid(); leaf("setsid", 1, 1); }
        if (fork() == 0) {
            char *error = NULL;
            int nested = sandbox_init("(version 1)(allow default)", 0, &error);
            fprintf(stderr, "nested sandbox_init returned %d\n", nested);
            leaf("nested", 1, 1);
        }
        pid_t middle = fork();
        if (middle == 0) {
            if (fork() == 0) { setsid(); usleep(300000); leaf("double-fork", 1, 0); }
            _exit(0);
        }
        waitpid(middle, NULL, 0);
        if (fork() == 0) { usleep(700000); leaf("single-fork", 1, 1); }
        usleep(200000);
        _exit(0);
    }
    struct uniq root_info = info(root);
    write(gate[1], "g", 1);

    if (fork() == 0) leaf("unsandboxed", 0, 0);
    if (fork() == 0) {
        apply("(version 1)(allow default)(deny mach-lookup (global-name \"" OTHER "\"))");
        leaf("other-tag", 0, 0);
    }
    if (fork() == 0) {
        apply("(version 1)(deny default)");
        report("deny-default", 0, 0);
        for (;;) pause();
    }
    close(out);
    sleep(2);

    int tag_ok = 1, ancestry_ok = 1, count = 0;
    struct record r;
    fcntl(fds[0], F_SETFL, O_NONBLOCK);
    while (read(fds[0], &r, sizeof r) == sizeof r) {
        struct uniq u = info(r.pid);
        int control = denied(r.pid, CONTROL), tag = denied(r.pid, TAG);
        int member = control == 0 && tag == 1;
        int related = u.parent_unique_id == root_info.unique_id ||
                      u.original_parent_version == root_info.version;
        printf("%-14s control=%d tag=%d member=%d/%d ancestry=%d/%d\n", r.name, control,
               tag, member, r.member, related, r.ancestry);
        tag_ok &= member == r.member;
        ancestry_ok &= u.unique_id != 0 && related == r.ancestry;
        count++;
        kill(r.pid, SIGKILL);
    }
    printf("cases=%d TAG=%s ANCESTRY=%s\n", count, tag_ok && count == 8 ? "PASS" : "FAIL",
           ancestry_ok && count == 8 ? "PASS" : "FAIL");
    return 0;
}
```

The root exits before the check, so every descendant has reparented when the program looks at it. The `double-fork` case expects ancestry to miss it, because the program never recorded the intermediate process.

- [ ] **Step 2: Write the spike workflow**

Create `.github/workflows/spike.yml`:

```yaml
name: Spike
on:
  push:
    branches: ["spike/**"]
permissions:
  contents: read
jobs:
  membership:
    runs-on: ${{ matrix.os }}
    strategy:
      fail-fast: false
      matrix:
        os: [macos-14, macos-15, macos-15-intel, macos-latest]
    steps:
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1
      - run: sw_vers && uname -m
      - run: cc -Wall -Wno-deprecated-declarations -o membership spike/membership.c
      - run: for i in 1 2 3 4 5; do ./membership; done
```

If GitHub no longer offers one of these runners, remove it and note that in the spec.

- [ ] **Step 3: Push the spike branch and read the results**

Expected: every run prints `cases=8`. Record `TAG` and `ANCESTRY` for each runner.

- [ ] **Step 4: Apply the selection rule**

- `TAG=PASS` in every run: select `tag`.
- Otherwise, `ANCESTRY=PASS` in every run: select `ancestry`.
- Otherwise: stop and ask the user. Do not continue with Task 3.

- [ ] **Step 5: Record the decision and commit**

In the spec, add a "Spike result" paragraph under the selection rule with the runner versions, the results, and the run URL. Remove the method that was not selected. Set the status line to `approved design`. Do not merge the spike branch.

```bash
git add docs/specs/2026-12-24-macos-command-lifecycle-design.md docs/plans/2026-12-24-macos-command-lifecycle.md
git commit -s -m "docs(spec): select the macOS descendant discovery method"
```

---

### Task 1: Ship the supervisor binary and run Rust tests in CI

**Files:**
- Create: `crates/nono-py-exec/Cargo.toml`, `crates/nono-py-exec/src/lib.rs`, `crates/nono-py-exec/src/main.rs`, `build.rs`
- Modify: `Cargo.toml`, `pyproject.toml`, `uv.lock`, `.gitignore`, `.github/workflows/ci.yml`
- Test: `tests/test_supervisor_packaging.py`

**Interfaces:**
- Produces: `nono_py_exec::PROTOCOL_VERSION: u32 = 1`.
- Produces: `nono_py/_bin/nono-py-supervisor` in every macOS install. `--version` prints `nono-py-supervisor 1`.

- [ ] **Step 1: Write the failing packaging test**

```python
"""The macOS build must ship a runnable supervisor inside the package."""

import subprocess
import sys
from pathlib import Path

import pytest

import nono_py


@pytest.mark.skipif(sys.platform != "darwin", reason="the supervisor is macOS-only")
def test_supervisor_ships_inside_the_package():
    binary = Path(nono_py.__file__).parent / "_bin" / "nono-py-supervisor"
    result = subprocess.run(  # noqa: S603
        [binary, "--version"], capture_output=True, text=True, check=False
    )
    assert (result.returncode, result.stdout) == (0, "nono-py-supervisor 1\n")
```

- [ ] **Step 2: Create the crate**

`crates/nono-py-exec/Cargo.toml`:

```toml
[package]
name = "nono-py-exec"
version = "0.1.0"
edition = "2024"
rust-version = "1.95"
license = "Apache-2.0"
description = "Command supervisor for nono-py on macOS"
publish = false

[[bin]]
name = "nono-py-supervisor"
path = "src/main.rs"

[dependencies]
nono = "=0.74.0"
libc = "0.2"
serde = { version = "1", features = ["derive"] }
serde_json = "1"
```

`src/lib.rs`:

```rust
//! Command supervision for `nono_py.sandboxed_exec` on macOS.

pub const PROTOCOL_VERSION: u32 = 1;
```

`src/main.rs`:

```rust
use std::process::ExitCode;

fn main() -> ExitCode {
    if std::env::args().nth(1).as_deref() == Some("--version") {
        println!("nono-py-supervisor {}", nono_py_exec::PROTOCOL_VERSION);
        return ExitCode::SUCCESS;
    }
    eprintln!("nono-py-supervisor is started by nono_py and has no public interface");
    ExitCode::from(2)
}
```

In the root `Cargo.toml`, add `build = "build.rs"` to `[package]`, add `nono-py-exec = { path = "crates/nono-py-exec" }` to `[dependencies]`, and add:

```toml
[workspace]
members = [".", "crates/nono-py-exec"]
default-members = [".", "crates/nono-py-exec"]
```

- [ ] **Step 3: Build the binary from `build.rs`**

```rust
//! Builds the macOS supervisor into OUT_DIR. Maturin copies it into the package
//! because it does not ship a `bin` target next to an extension module.

use std::{env, fs, path::PathBuf, process::Command};

const NAME: &str = "nono-py-supervisor";

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=Cargo.lock");
    println!("cargo:rerun-if-changed=crates/nono-py-exec");
    if var("CARGO_CFG_TARGET_OS") != "macos" {
        return;
    }

    let out = PathBuf::from(var("OUT_DIR"));
    let target = var("TARGET");
    // A separate target directory avoids a deadlock on the outer build lock.
    let target_dir = out.join("supervisor-target");
    let release = var("PROFILE") == "release";

    let mut cargo = Command::new(var("CARGO"));
    cargo
        .args(["build", "--locked", "--manifest-path", "crates/nono-py-exec/Cargo.toml"])
        .args(["--bin", NAME, "--target", &target, "--target-dir"])
        .arg(&target_dir);
    if release {
        cargo.arg("--release");
    }
    let status = cargo.status().expect("cargo must start");
    assert!(status.success(), "building {NAME} failed");

    let profile = if release { "release" } else { "debug" };
    fs::copy(target_dir.join(&target).join(profile).join(NAME), out.join(NAME))
        .expect("the supervisor must be copied to OUT_DIR");
}

fn var(name: &str) -> String {
    env::var(name).unwrap_or_else(|_| panic!("{name} must be set by cargo"))
}
```

- [ ] **Step 4: Configure maturin and git**

In `pyproject.toml`, require `maturin>=1.17,<2` in `[build-system]` and `maturin>=1.17` in both development dependency lists. Add these keys to the existing `[tool.maturin]` table:

```toml
include = [{ path = "nono-py-supervisor", from = "out-dir", to = "nono_py/_bin/" }]
exclude = [{ path = "python/nono_py/_bin/**", format = "sdist" }]
```

Add `python/nono_py/_bin/` to `.gitignore`. Run `uv lock` and check that only maturin entries change. Do not add a maturin `targets` list. It does not ship the binary.

- [ ] **Step 5: Add the CI steps**

In the `test` job of `.github/workflows/ci.yml`, after "Run tests", add:

```yaml
      - name: Run Rust tests
        if: matrix.python-version == '3.13'
        run: cargo test -p nono-py-exec

      - name: Run clippy on the macOS code
        if: runner.os == 'macOS' && matrix.python-version == '3.13'
        run: |
          rustup component add clippy
          cargo clippy -p nono-py-exec --all-targets -- -D warnings

      - name: Check supervisor packaging
        if: runner.os == 'macOS' && matrix.python-version == '3.13'
        run: |
          source .venv/bin/activate
          rustup target add x86_64-apple-darwin aarch64-apple-darwin
          for target in x86_64-apple-darwin aarch64-apple-darwin; do
            maturin build --release --target "$target" --out "dist-$target"
            unzip -o -q "dist-$target"/*.whl 'nono_py/_bin/*' -d "wheel-$target"
            lipo -archs "wheel-$target/nono_py/_bin/nono-py-supervisor"
          done
          maturin sdist --out dist-sdist
          python -m venv sdist-venv
          sdist-venv/bin/pip install dist-sdist/*.tar.gz
          cd "$RUNNER_TEMP"
          "$GITHUB_WORKSPACE/sdist-venv/bin/python" -c "import nono_py, pathlib, subprocess; subprocess.run([pathlib.Path(nono_py.__file__).parent / '_bin/nono-py-supervisor', '--version'], check=True)"
```

This step runs after `maturin develop`, so it also proves that the leftover copy does not break a wheel or an sdist.

- [ ] **Step 6: Verify on Linux**

Run: `uv sync && uv run maturin develop && uv run pytest tests/ -q && cargo test -p nono-py-exec && cargo clippy -- -D warnings`
Expected: PASS. The packaging test is skipped. Maturin warns once that no file matched `nono-py-supervisor`.

- [ ] **Step 7: Verify on macOS**

Expected: the packaging test passes on all five Python versions. The packaging step prints `x86_64`, `arm64`, and `nono-py-supervisor 1`.

- [ ] **Step 8: Commit**

```bash
git add Cargo.toml build.rs crates/nono-py-exec pyproject.toml uv.lock .gitignore .github/workflows/ci.yml tests/test_supervisor_packaging.py
git commit -s -m "build: ship the macOS execution supervisor"
```

---

### Task 2: Protocol and capability conversion

**Files:**
- Create: `crates/nono-py-exec/src/protocol.rs`, `crates/nono-py-exec/src/capability.rs`
- Modify: `crates/nono-py-exec/src/lib.rs`
- Test: inline unit tests in both files

**Interfaces:**
- Produces the types and functions below. Later tasks use these names exactly.

```rust
pub const MAX_MESSAGE: usize = 8 * 1024 * 1024;

pub struct ExecutionRequest {
    pub version: u32,
    pub execution_id: String,          // 32 lowercase hex characters
    pub caller_pid: i32,
    pub capabilities: CapabilityData,
    pub program: Vec<u8>,
    pub arguments: Vec<Vec<u8>>,       // includes argv[0]
    pub environment: Vec<Vec<u8>>,     // KEY=VALUE, already sanitized
    pub working_directory: Option<Vec<u8>>,
    pub timeout_secs: Option<f64>,
    pub limits: Limits,
    pub lifecycle_dir: Option<PathBuf>,
}
pub struct Limits {
    pub max_processes: Option<u64>,
    pub max_cpu_seconds: Option<u64>,
    pub max_file_size_bytes: Option<u64>,
    pub max_open_files: Option<u64>,
}
pub struct ProcessIdentity { pub pid: i32, pub unique_id: u64, pub start_sec: u64, pub start_usec: u64 }

pub enum SupervisorMessage {
    Started { child: ProcessIdentity },
    Finished { exit_code: Option<i32>, cleanup: CleanupOutcome, error: Option<String> },
}
pub enum CleanupOutcome { NotStarted, Complete, Incomplete { remaining: Vec<i32> } }

pub fn write_message<W: Write, T: Serialize>(writer: &mut W, message: &T) -> Result<(), ProtocolError>;
pub fn read_message<R: Read, T: DeserializeOwned>(reader: &mut R) -> Result<Option<T>, ProtocolError>; // None on clean EOF
impl ExecutionRequest { pub fn validate(&self) -> Result<(), ProtocolError>; }

impl CapabilityData {
    pub fn from_caps(caps: &nono::CapabilitySet) -> Self;
    pub fn into_caps(self) -> Result<nono::CapabilitySet, ProtocolError>;
}
```

- [ ] **Step 1: Write the failing framing tests**

Framing is a 4-byte big-endian length followed by JSON.

```rust
#[test]
fn messages_round_trip_and_the_stream_stays_usable() {
    let mut stream = Vec::new();
    write_message(&mut stream, &started(1)).unwrap();
    write_message(&mut stream, &started(2)).unwrap();
    let mut reader = stream.as_slice();
    assert_eq!(read_message(&mut reader).unwrap(), Some(started(1)));
    assert_eq!(read_message(&mut reader).unwrap(), Some(started(2)));
    assert_eq!(read_message::<_, SupervisorMessage>(&mut reader).unwrap(), None);
}

#[test]
fn an_oversized_length_is_rejected_before_allocation() {
    let header = u32::MAX.to_be_bytes();
    assert!(matches!(
        read_message::<_, SupervisorMessage>(&mut header.as_slice()),
        Err(ProtocolError::TooLarge(_))
    ));
}

#[test]
fn a_truncated_body_is_an_error_and_not_eof() {
    let mut stream = Vec::new();
    write_message(&mut stream, &started(1)).unwrap();
    stream.pop();
    assert!(read_message::<_, SupervisorMessage>(&mut stream.as_slice()).is_err());
}

fn started(pid: i32) -> SupervisorMessage {
    SupervisorMessage::Started {
        child: ProcessIdentity { pid, unique_id: 7, start_sec: 1, start_usec: 2 },
    }
}
```

Add one table test for `validate`. Each row changes one field of a valid request and must fail: version 2, an execution ID that is not 32 lowercase hex characters, an empty program, empty arguments, a zero byte in a program, argument, environment entry or working directory, a negative, NaN or infinite timeout, and a relative `lifecycle_dir`. Add one request with a non-UTF-8 argument (`b"\xff"`) that must round-trip unchanged.

- [ ] **Step 2: Write the failing capability test**

Build one `CapabilitySet` that sets every field through the public mutators in nono 0.74.0: `add_fs` for a file and a directory with different access modes, `add_unix_socket`, `add_path_metadata_dir`, `set_network_mode_mut` with `ProxyOnly`, `add_tcp_connect_port`, `add_tcp_bind_port`, `add_localhost_port`, `add_localhost_port_range`, `set_signal_mode_mut`, `set_process_info_mode_mut`, `set_ipc_mode_mut`, `set_extensions_enabled`, `set_seatbelt_debug_deny`, `add_allowed_command`, `add_blocked_command`, `add_platform_rule`, and resource limits. Serialize, deserialize, convert back, and compare these getters:

```rust
macro_rules! assert_same {
    ($a:expr, $b:expr, $($getter:ident),+ $(,)?) => {
        $(assert_eq!(format!("{:?}", $a.$getter()), format!("{:?}", $b.$getter()),
            "{} changed", stringify!($getter));)+
    };
}
assert_same!(original, decoded,
    fs_capabilities, unix_socket_capabilities, path_metadata_dirs, network_mode,
    is_network_blocked, tcp_connect_ports, tcp_bind_ports, localhost_ports,
    localhost_port_ranges, signal_mode, process_info_mode, ipc_mode,
    extensions_enabled, seatbelt_debug_deny, allowed_commands, blocked_commands,
    platform_rules, resource_limits);
```

Run a second case with a blocked network and a third with the default set.

- [ ] **Step 3: Run the tests**

Run: `cargo test -p nono-py-exec`
Expected: FAIL to compile, because the modules do not exist.

- [ ] **Step 4: Implement both modules**

Use nono's own serde types where they serialize every field. Add mirror enums in `capability.rs` for the types that do not. Do not use `nono::SandboxState`. Check the length before allocating the body. Do not re-canonicalize paths in `into_caps`, because the caller already validated them and a second lookup could give a different result.

- [ ] **Step 5: Run the tests and commit**

Run: `cargo test -p nono-py-exec && cargo clippy --all-targets -p nono-py-exec -- -D warnings`
Expected: PASS.

```bash
git add crates/nono-py-exec
git commit -s -m "feat(exec): add the supervisor protocol"
```

---

### Task 3: Darwin process API and membership

**Files:**
- Create: `crates/nono-py-exec/src/darwin/mod.rs`, `darwin/api.rs`, `darwin/membership.rs`
- Test: inline unit tests, and `crates/nono-py-exec/tests/darwin_api.rs` (macOS)

**Interfaces:**
- Consumes: `ProcessIdentity` from Task 2 and the decision from Task 0.
- Produces:

```rust
pub struct ProcessInfo {
    pub identity: ProcessIdentity,
    pub pid_version: u32,
    pub parent_unique_id: u64,
    pub original_parent_version: u32,
    pub zombie: bool,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct AuditToken(pub [u32; 8]);
pub enum SignalResult { Delivered, Stale }

pub trait DarwinApi {
    fn user_pids(&self) -> Result<Vec<i32>, DarwinError>;
    fn process_info(&self, pid: i32) -> Result<Option<ProcessInfo>, DarwinError>;
    fn open_task(&self, pid: i32) -> Result<Option<u32>, DarwinError>;
    fn audit_token(&self, port: u32) -> Result<Option<AuditToken>, DarwinError>;
    fn signal(&self, token: &AuditToken, signal: i32) -> Result<SignalResult, DarwinError>;
    fn release_task(&self, port: u32);
    fn denies_mach_lookup(&self, pid: i32, name: &str) -> Result<Option<bool>, DarwinError>;
}
pub struct SystemApi { /* resolved dlsym pointers */ }
impl SystemApi { pub fn load() -> Result<Self, DarwinError>; }

pub struct Membership { /* selected method */ }
impl Membership {
    pub fn new(execution_id: &str) -> Self;
    pub fn platform_rules(&self) -> Vec<String>;       // empty for ancestry
    pub fn verify_root<A: DarwinApi>(&mut self, api: &A, root: &ProcessInfo) -> Result<(), DarwinError>;
    pub fn contains<A: DarwinApi>(&mut self, api: &A, info: &ProcessInfo) -> Result<bool, DarwinError>;
    pub fn poll_interval(&self) -> Option<Duration>;   // None for tag, 20 ms for ancestry
}
```

`None` from a query means that the process is gone. `denies_mach_lookup` belongs in the trait only when Task 0 selects `tag`.

- [ ] **Step 1: Write `FakeApi` and the failing membership tests**

`FakeApi` lives behind `#[cfg(test)]`. It holds a table of processes that tests can fork, exec, reparent, exit, and replace with a new process at the same PID.

For `tag`, assert `contains` for these answers of (`control` denied, `tag` denied): `(false, true)` is a member. `(false, false)`, `(true, true)` and `(true, false)` are not. Assert that `verify_root` fails when the root is not a member, and that `platform_rules` returns the allow rule before the deny rule.

For `ancestry`, assert that these are members: a child, a grandchild found after its parent, a child whose parent is dead, a child that ran `exec` after reparenting, and a child of a parent that ran `exec` before the fork and was scanned after it. Assert that these are not members: an unrelated process, and a process with a matching PID version that started before the root.

- [ ] **Step 2: Run the tests**

Run: `cargo test -p nono-py-exec darwin`
Expected: FAIL to compile.

- [ ] **Step 3: Implement the selected membership method**

For `tag`:

```rust
pub struct Membership { control: String, tag: String }

impl Membership {
    pub fn new(execution_id: &str) -> Self {
        let prefix = format!("ai.nolabs.nono-py.{execution_id}");
        Self { control: format!("{prefix}.control"), tag: format!("{prefix}.tag") }
    }

    /// The last matching Seatbelt rule wins, so add these after all other rules.
    pub fn platform_rules(&self) -> Vec<String> {
        vec![
            format!("(allow mach-lookup (global-name \"{}\"))", self.control),
            format!("(deny mach-lookup (global-name \"{}\"))", self.tag),
        ]
    }

    pub fn contains<A: DarwinApi>(&mut self, api: &A, info: &ProcessInfo) -> Result<bool, DarwinError> {
        let pid = info.identity.pid;
        Ok(api.denies_mach_lookup(pid, &self.control)? == Some(false)
            && api.denies_mach_lookup(pid, &self.tag)? == Some(true))
    }
}
```

For `ancestry`:

```rust
pub struct Membership {
    root_start: (u64, u64),
    unique_ids: HashSet<u64>,
    pid_versions: HashSet<u32>,
}

impl Membership {
    pub fn contains<A: DarwinApi>(&mut self, _api: &A, info: &ProcessInfo) -> Result<bool, DarwinError> {
        let started = (info.identity.start_sec, info.identity.start_usec);
        let member = self.unique_ids.contains(&info.identity.unique_id)
            || (started >= self.root_start
                && (self.unique_ids.contains(&info.parent_unique_id)
                    || self.pid_versions.contains(&info.original_parent_version)));
        if member {
            self.unique_ids.insert(info.identity.unique_id);
            self.pid_versions.insert(info.pid_version);
        }
        Ok(member)
    }
}
```

- [ ] **Step 4: Implement `SystemApi`**

- `user_pids`: `proc_listpids(PROC_UID_ONLY, getuid())`. Grow the buffer until the result is smaller than the buffer.
- `process_info`: `proc_pidinfo` with `PROC_PIDT_BSDINFOWITHUNIQID` (18) and `arg = 1`, so that one call returns the identity, the versions, and the zombie state. Declare the private structs with `#[repr(C)]` and assert at compile time that the unique-identifier part is 56 bytes.
- `open_task`: `task_name_for_pid`. `audit_token`: `task_info` with `TASK_AUDIT_TOKEN`. A dead port gives `None`.
- `signal`: `proc_signal_with_audittoken`. Map `ESRCH` to `Stale`. Every other error is a `DarwinError` with the operation, PID, and errno.
- `load`: resolve `proc_signal_with_audittoken` and, for `tag`, `sandbox_check` with `dlsym`. Error text: `sandboxed_exec requires macOS 14 or later: <symbol> is not available`.
- Declare `sandbox_check` as variadic:

```rust
type SandboxCheck = unsafe extern "C" fn(libc::pid_t, *const c_char, c_int, ...) -> c_int;
```

- [ ] **Step 5: Write and run the macOS tests**

`tests/darwin_api.rs` starts with `#![cfg(target_os = "macos")]`. With real `/bin/sleep` children that the test owns, assert:

- `process_info` for the child has this test process as `parent_unique_id`.
- A signal with a current token stops the child, and `process_info` then returns a zombie or `None`.
- A token that was read before the child ran `exec` returns `Stale`, and the child is still alive.
- `process_info` for a reaped child returns `None`.

Expected: PASS on Linux for the fakes, PASS on macOS for all.

- [ ] **Step 6: Commit**

```bash
git add crates/nono-py-exec
git commit -s -m "feat(darwin): identify command members safely"
```

---

### Task 4: Cleanup engine

**Files:**
- Create: `crates/nono-py-exec/src/darwin/tree.rs`
- Test: inline unit tests

**Interfaces:**
- Consumes: `DarwinApi`, `Membership`, and `CleanupOutcome`.
- Produces:

```rust
pub struct CommandTree<A: DarwinApi> { /* api, membership, tracked processes with ports */ }
impl<A: DarwinApi> CommandTree<A> {
    pub fn attach(api: A, membership: Membership, root_pid: i32) -> Result<Self, DarwinError>;
    pub fn root(&self) -> ProcessIdentity;
    pub fn scan(&mut self) -> Result<usize, DarwinError>;   // number of new members
    pub fn poll_interval(&self) -> Option<Duration>;
    /// `reap` runs once per pass so that the owner can reap its direct child.
    pub fn cleanup(&mut self, attempt: Duration, reap: &mut dyn FnMut()) -> Result<CleanupOutcome, DarwinError>;
}
```

- [ ] **Step 1: Write the failing tests against `FakeApi`**

| Test | Required result |
| --- | --- |
| A member forks after the first freeze pass | The new process is stopped and killed |
| A member keeps forking until it is stopped | Cleanup ends with `Complete` |
| The PID is reused between token read and membership check | The new process receives no signal |
| A member runs `exec` between token read and signal | The token is read again and the signal is delivered |
| A member becomes a zombie | It counts as gone |
| An unrelated process runs during cleanup | It receives no signal |
| A member ignores the first attempt | A second attempt runs, then `Complete` |
| A member survives both attempts | `Incomplete` with its PID |
| A `DarwinError` for one member | The other members are still killed, and the result is an error |
| Any cleanup | Each port is released exactly once, and only after its process is gone |

- [ ] **Step 2: Run the tests**

Run: `cargo test -p nono-py-exec tree`
Expected: FAIL to compile.

- [ ] **Step 3: Implement the engine**

Adopt a candidate in this order. The order makes PID reuse harmless.

```rust
fn try_adopt(&mut self, pid: i32) -> Result<bool, DarwinError> {
    let Some(before) = self.api.process_info(pid)? else { return Ok(false) };
    if before.zombie || self.tracked.contains_key(&before.identity.unique_id) {
        return Ok(false);
    }
    let Some(port) = self.api.open_task(pid)? else { return Ok(false) };
    let port = PortGuard::new(&self.api, port);
    if self.api.audit_token(port.raw())?.is_none()
        || !self.membership.contains(&self.api, &before)?
    {
        return Ok(false);
    }
    match self.api.process_info(pid)? {
        Some(after) if after.identity == before.identity => {
            self.tracked.insert(before.identity.unique_id, Tracked::new(before.identity, port.into_raw()));
            Ok(true)
        }
        _ => Ok(false),
    }
}
```

A candidate that belongs to another user or disappears during adoption is skipped. An error for a process that is already tracked is recorded, and cleanup continues with the others. `cleanup` follows the sequence in the spec: stop the root, scan and stop until a full pass finds nothing new, kill, call `reap`, and scan until nothing is alive. Sleep 5 ms between passes. `Drop` releases the remaining ports.

- [ ] **Step 4: Run the tests and commit**

Run: `cargo test -p nono-py-exec`
Expected: PASS.

```bash
git add crates/nono-py-exec
git commit -s -m "feat(darwin): stop a complete command tree"
```

---

### Task 5: Gated child and supervisor (macOS)

**Files:**
- Create: `crates/nono-py-exec/src/darwin/child.rs`, `crates/nono-py-exec/src/supervisor.rs`
- Modify: `crates/nono-py-exec/src/main.rs`, `crates/nono-py-exec/Cargo.toml`
- Test: `crates/nono-py-exec/tests/gate.rs`, `crates/nono-py-exec/tests/supervisor.rs`

**Interfaces:**
- Consumes: Tasks 2 to 4.
- Produces:

```rust
pub struct GatedChild { /* pid, gate write end */ }
impl GatedChild {
    /// Forks. The caller must be single-threaded. Returns after the child applied Seatbelt.
    pub fn prepare(request: &ExecutionRequest, caps: &nono::CapabilitySet) -> Result<Self, SupervisorError>;
    pub fn pid(&self) -> i32;
    pub fn open(self) -> Result<(), SupervisorError>;
    // Dropping a GatedChild closes the gate, and the child exits without exec.
}
pub fn run(control: UnixStream) -> ExitCode;   // the whole supervisor
```

The supervisor uses the fixed descriptors in the spec: 0 input, 1 output, 2 error, 3 control. It has no other arguments.

- [ ] **Step 1: Write the failing gate test**

Add `[[test]] name = "gate"` with `harness = false`, because the test harness has threads and `prepare` must run in a single-threaded process. `tests/gate.rs` has a plain `main` that returns immediately on other systems. It checks:

1. `prepare` for `/usr/bin/touch <marker>`, then drop. The child exits and the marker does not exist.
2. `prepare`, fork a helper that holds no gate descriptor, kill the process that owns the gate with `SIGKILL`, and confirm that the gated child disappears and the marker does not exist.
3. `prepare`, `open`, `waitpid`. The marker exists.
4. A child of `/bin/sh -c 'ls /dev/fd'` lists only 0, 1, 2 and the descriptor that `ls` opens.

- [ ] **Step 2: Write the failing supervisor tests**

`tests/supervisor.rs` starts the binary from `env!("CARGO_BIN_EXE_nono-py-supervisor")` with a socket pair on descriptor 3 and pipes on 1 and 2. It checks:

| Case | Required result |
| --- | --- |
| `/usr/bin/true` | `started`, then `finished` with exit code 0 and `Complete` |
| `exit 7`, and a command that kills itself with signal 9 | 7 and -9 |
| `printf out; printf err >&2` | Both pipes reach EOF before the test waits for the supervisor to exit |
| `cat` with data on descriptor 0 | The same data on standard output |
| A program that does not exist | Exit code 127 and the current `nono: exec failed:` text |
| Version 2, an oversized length, and EOF instead of a request | `finished` with `NotStarted` or exit code 2, and no marker file |
| A timeout of 0.2 s with `sleep 30` | Exit code 124 within 3 s |
| The supervisor's environment | Empty in `ps eww` output |

- [ ] **Step 3: Run the tests on macOS**

Expected: FAIL to compile.

- [ ] **Step 4: Implement the child**

Prepare every C string and the changed capability set before the fork. Add `membership.platform_rules()` as the last platform rules. The child then does the steps in the order that the spec lists. Reuse the text and exit codes from `child_process` and `child_die` in `src/sandboxed_exec.rs`: exit 126 for setup errors and 127 for `execve`.

`prepare` closes its copies of the ready write end and the gate read end. If the ready pipe reaches EOF without a byte, it reaps the child and returns its exit code, so that a setup failure looks the same to the caller as it does today.

- [ ] **Step 5: Implement the event loop**

```text
read and validate the request
prepare the gated child, then replace descriptors 0, 1 and 2 with /dev/null
CommandTree::attach (this calls verify_root)
if getppid() != request.caller_pid: caller is lost, clean up without opening the gate
send Started, open the gate, start the timeout
kqueue: NOTE_EXIT for the caller, NOTE_EXIT for the child, read event on control
wait with the nearest of: timeout, poll_interval
first event wins: child exit | timeout (124) | caller lost
cleanup, then send Finished when the caller is alive
```

Call `waitpid(child, WNOHANG)` once after the child's event is registered, because the child can exit first. Treat `ESRCH` when registering the caller as caller loss.

- [ ] **Step 6: Run all tests on macOS and commit**

Run: `cargo test -p nono-py-exec`
Expected: PASS.

```bash
git add crates/nono-py-exec
git commit -s -m "feat(supervisor): own macOS command creation"
```

---

### Task 6: Durable status and caller loss

**Files:**
- Create: `crates/nono-py-exec/src/lifecycle.rs`
- Modify: `crates/nono-py-exec/src/supervisor.rs`
- Test: inline unit tests, and `crates/nono-py-exec/tests/lifecycle.rs` (macOS)

**Interfaces:**
- Produces:

```rust
pub enum LifecycleState { Starting, Running, Cleaning, Succeeded, Failed }   // lowercase in JSON
pub struct LifecycleStatus {
    pub version: u32,
    pub execution_id: String,
    pub state: LifecycleState,
    pub supervisor: ProcessIdentity,
    pub child: Option<ProcessIdentity>,
    pub error: Option<String>,
}
pub struct LifecycleWriter { /* directory, last status */ }
impl LifecycleWriter {
    pub fn claim(dir: &Path, execution_id: &str, supervisor: ProcessIdentity) -> Result<Self, LifecycleError>;
    pub fn write(&mut self, state: LifecycleState, child: Option<ProcessIdentity>, error: Option<&str>) -> Result<(), LifecycleError>;
}
```

- [ ] **Step 1: Write the failing unit tests (Linux and macOS)**

- `claim` writes `starting`, and a second `claim` in the same directory fails and does not change the file.
- `claim` fails when `status.json` already contains another document.
- Two threads that call `claim` at the same time: exactly one succeeds.
- `write` keeps the child identity from an earlier call and leaves no temporary file.
- `claim` rejects a missing directory, a symlink, and modes `0o770` and `0o707`.

Create the first file with a complete temporary file and `link`, not with `O_EXCL` on the final name. A runner then never reads a partial document.

- [ ] **Step 2: Write the failing macOS tests**

In each case the command starts a `setsid` grandchild and an unrelated `sleep` runs outside the command.

| Case | Required result |
| --- | --- |
| The process that started the supervisor receives `SIGKILL` | Status `succeeded`, both command processes gone |
| The caller's process group receives `SIGKILL` through `killpg` | The same |
| Only the control socket closes | The same |
| `status.json` exists before the start | `finished` with `NotStarted`, no marker file |
| The supervisor receives `SIGKILL` while the command runs | Status stays `running`, and its `supervisor` identity matches no live process |

In all cases the unrelated `sleep` is still alive.

- [ ] **Step 3: Implement**

`claim` runs before `GatedChild::prepare`. `running` is written before the gate opens. If a write fails before the gate opens, the command does not start. If a later write fails, the supervisor finishes cleanup and puts the error in `Finished`. Write a terminal state only after `CommandTree::cleanup` returns.

- [ ] **Step 4: Run the tests and commit**

Run: `cargo test -p nono-py-exec`
Expected: PASS on both systems.

```bash
git add crates/nono-py-exec
git commit -s -m "feat(supervisor): report durable cleanup status"
```

---

### Task 7: Client and public API

**Files:**
- Create: `crates/nono-py-exec/src/client.rs`, `tests/test_darwin_lifecycle.py`
- Modify: `src/sandboxed_exec.rs`, `python/nono_py/_nono_py.pyi`
- Test: `crates/nono-py-exec/tests/client.rs` (macOS)

**Interfaces:**
- Consumes: the binary and protocol from Tasks 1 to 6.
- Produces:

```rust
pub struct Output { pub exit_code: i32, pub stdout: Vec<u8>, pub stderr: Vec<u8> }
pub fn execute(supervisor: &Path, request: ExecutionRequest) -> Result<Output, ClientError>;
```

- Produces: `sandboxed_exec(..., lifecycle_dir: str | None = None) -> ExecResult`.

- [ ] **Step 1: Write the failing public tests**

```python
"""Real-process tests for the macOS command lifecycle."""

import json
import os
import signal
import subprocess
import sys
import textwrap
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import pytest

from nono_py import AccessMode, CapabilitySet, sandboxed_exec

pytestmark = pytest.mark.skipif(sys.platform != "darwin", reason="macOS lifecycle contract")

# Starts one descendant, writes its PID, and then runs the given ending.
SPAWN = """
import os, sys, time
pid_file, ending = sys.argv[1], sys.argv[2]
if os.fork() == 0:
    os.setsid()
    if {double_fork} and os.fork():
        os._exit(0)
    null = os.open(os.devnull, os.O_RDWR)
    for fd in (0, 1, 2):
        os.dup2(null, fd)
    with open(pid_file + ".tmp", "w") as f:
        f.write(str(os.getpid()))
    os.rename(pid_file + ".tmp", pid_file)
    time.sleep(60)
    os._exit(0)
while not os.path.exists(pid_file):
    time.sleep(0.01)
time.sleep(60 if ending == "wait" else 0)
"""


def caps_for(work: Path) -> CapabilitySet:
    caps = CapabilitySet()
    for path in {"/usr", "/bin", "/System", "/Library", "/dev", sys.prefix, sys.base_prefix}:
        caps.allow_path(path, AccessMode.READ)
    caps.allow_path(str(work), AccessMode.READ_WRITE)
    return caps


def spawn_command(pid_file: Path, ending: str, double_fork: bool = False) -> list[str]:
    script = SPAWN.format(double_fork=double_fork)
    return [sys.executable, "-I", "-c", script, str(pid_file), ending]


def alive(pid: int) -> bool:
    state = subprocess.run(  # noqa: S603
        ["/bin/ps", "-o", "stat=", "-p", str(pid)], capture_output=True, text=True, check=False
    ).stdout.strip()
    return bool(state) and not state.startswith("Z")


@pytest.fixture
def work(tmp_path: Path) -> Path:
    path = tmp_path.resolve() / "work"
    path.mkdir()
    return path


@pytest.fixture
def bystander():
    process = subprocess.Popen(["/bin/sleep", "60"])
    yield process
    still_running = process.poll() is None
    process.kill()
    process.wait()
    assert still_running, "cleanup signalled an unrelated process"


@pytest.mark.usefixtures("bystander")
@pytest.mark.parametrize("double_fork", [False, True])
def test_normal_exit_stops_a_descendant_in_another_session(work, double_fork):
    pid_file = work / "pid"
    result = sandboxed_exec(caps_for(work), spawn_command(pid_file, "exit", double_fork))
    assert result.exit_code == 0, result.stderr
    assert not alive(int(pid_file.read_text()))


@pytest.mark.usefixtures("bystander")
def test_timeout_stops_a_descendant_in_another_session(work):
    pid_file = work / "pid"
    result = sandboxed_exec(caps_for(work), spawn_command(pid_file, "wait"), timeout_secs=3)
    assert result.exit_code == 124
    assert not alive(int(pid_file.read_text()))


@pytest.mark.usefixtures("bystander")
def test_killed_caller_group_still_gets_a_clean_tree(work, tmp_path):
    pid_file = work / "pid"
    lifecycle = tmp_path.resolve() / "lifecycle"
    lifecycle.mkdir(mode=0o700)
    worker = textwrap.dedent(
        f"""
        import sys
        sys.path.insert(0, {str(Path(__file__).parent)!r})
        from pathlib import Path
        from nono_py import sandboxed_exec
        from test_darwin_lifecycle import caps_for, spawn_command
        sandboxed_exec(
            caps_for(Path({str(work)!r})),
            spawn_command(Path({str(pid_file)!r}), "wait"),
            lifecycle_dir={str(lifecycle)!r},
        )
        """
    )
    process = subprocess.Popen(  # noqa: S603
        [sys.executable, "-c", worker], start_new_session=True
    )
    deadline = time.monotonic() + 20
    while not pid_file.exists():
        assert time.monotonic() < deadline and process.poll() is None
        time.sleep(0.02)
    os.killpg(process.pid, signal.SIGKILL)
    process.wait()

    while True:
        status = json.loads((lifecycle / "status.json").read_text())
        if status["state"] in {"succeeded", "failed"}:
            break
        assert time.monotonic() < deadline
        time.sleep(0.02)
    assert status["state"] == "succeeded", status
    assert not alive(int(pid_file.read_text()))


def test_concurrent_calls_return_complete_output(work):
    def run(index: int) -> tuple[int, bytes]:
        result = sandboxed_exec(caps_for(work), ["/bin/sh", "-c", f"sleep 0.1; echo {index}"])
        return result.exit_code, bytes(result.stdout)

    with ThreadPoolExecutor(8) as pool:
        results = list(pool.map(run, range(40)))
    assert results == [(0, f"{index}\n".encode()) for index in range(40)]


def test_lifecycle_dir_that_the_command_can_write_is_rejected(work):
    with pytest.raises(ValueError, match="lifecycle_dir"):
        sandboxed_exec(caps_for(work), ["/usr/bin/true"], lifecycle_dir=str(work))


def test_existing_status_prevents_the_command_from_starting(work, tmp_path):
    lifecycle = tmp_path.resolve() / "lifecycle"
    lifecycle.mkdir(mode=0o700)
    (lifecycle / "status.json").write_text("{}")
    marker = work / "marker"
    with pytest.raises(RuntimeError, match=r"status\.json"):
        sandboxed_exec(
            caps_for(work), ["/usr/bin/touch", str(marker)], lifecycle_dir=str(lifecycle)
        )
    assert not marker.exists()
```

If Task 0 selected `ancestry`, mark the `double_fork=True` case `xfail(strict=False)` with the known limit as the reason.

- [ ] **Step 2: Prove that the tests fail without the fix**

Push a branch that contains `main` and only this test file.
Expected on macOS: both normal-exit cases and the timeout case fail because the descendant is alive, and not because of a sandbox setup error. The lifecycle cases fail on the unknown argument. Record the run URL. If a test fails for a setup reason, correct `caps_for` first and repeat this step.

- [ ] **Step 3: Write the failing client tests**

`tests/client.rs` (macOS) covers what Python cannot reach:

- A supervisor path that does not exist, and an executable that exits at once: an error, and no marker file.
- `SIGKILL` to the supervisor after `started`: an error that says cleanup was incomplete or repeated, and no live descendant.
- An output pipe whose write end is also held by the test process: an error within 3 s that contains `incomplete output`.
- The caller's standard input is closed: the command runs and reads EOF.

- [ ] **Step 4: Implement the client**

- Hold one process-wide `Mutex` while creating pipes and the socket pair, setting `FD_CLOEXEC`, and calling `posix_spawn`. Close the child ends before releasing it.
- Use `POSIX_SPAWN_SETSID | POSIX_SPAWN_CLOEXEC_DEFAULT`, `posix_spawn_file_actions_adddup2` for the four descriptors, and an empty environment. First move source descriptors above 3, so that one `dup2` cannot overwrite the source of another.
- Start both readers before sending the request. Each reader uses `poll` with a cancellation flag.
- After `Finished`, wait up to 2 s for EOF. If it does not arrive, cancel the readers and return an error with the captured byte counts.
- Always reap the supervisor with `waitpid`.
- On EOF without `Finished`: if `Started` arrived, run `CommandTree::attach` and `cleanup` in this process, and return an error in all cases.

- [ ] **Step 5: Connect the public function**

In `src/sandboxed_exec.rs`, put the macOS branch after the existing argument validation and program resolution. It builds an `ExecutionRequest`, releases the GIL, calls `client::execute`, and builds the result with the existing `build_session_report_from_exec`. Remove the macOS arms of the fork path that are now unreachable. Do not change Linux code.

- Find the supervisor from the `__file__` of `nono_py._nono_py`, as `<directory>/_bin/nono-py-supervisor`.
- Generate the execution ID from 16 bytes of `getentropy`.
- `lifecycle_dir` on Linux raises `ValueError("lifecycle_dir is only available on macOS")`.
- Reject a timeout that is not finite with `ValueError`. Infinity currently causes a panic.
- Canonicalize `lifecycle_dir` and reject it when `caps.path_covered_with_access(<dir>/status.json, Write)` is true. With `tag`, the supervisor also checks `file-write-data` for that path on the gated child.

Add `lifecycle_dir` to the PyO3 signature, the docstring, and `_nono_py.pyi`.

- [ ] **Step 6: Run the tests**

Run on both systems: `uv run maturin develop && uv run pytest tests/ -v && cargo test -p nono-py-exec`
Expected: PASS. Existing tests in `tests/test_sandboxed_exec.py` pass without edits. If one needs an edit, compare it with the behavior changes in the spec. If it is not listed there, the implementation is wrong.

- [ ] **Step 7: Commit**

```bash
git add crates/nono-py-exec src/sandboxed_exec.rs python/nono_py/_nono_py.pyi tests/test_darwin_lifecycle.py
git commit -s -m "fix(macos): stop the complete sandboxed command tree"
```

---

### Task 8: Documentation and final checks

**Files:**
- Modify: `docs/python/api/functions.mdx`, `docs/python/installation.mdx`, `CLAUDE.md`

- [ ] **Step 1: Document the contract**

In the `sandboxed_exec` section of `functions.mdx`, add a macOS part that covers: what is stopped and when, `lifecycle_dir` with one `status.json` example, the five states, the claim rule for runners, every known limit, and the four behavior changes. In `installation.mdx`, state that `sandboxed_exec` requires macOS 14. In `CLAUDE.md`, describe `crates/nono-py-exec`, `build.rs`, and `cargo test -p nono-py-exec`.

- [ ] **Step 2: Run every check**

```bash
cargo fmt --check
cargo clippy --all-targets -p nono-py-exec -- -D warnings
cargo clippy -- -D warnings
uv run ruff format --check python/ tests/
uv run ruff check python/ tests/
uv run mypy python/nono_py
uv run ty check python/
uv run pytest tests/ -v
cargo test -p nono-py-exec
make security
```

Expected: PASS. Run the docs checks from the "Docs Checks" job in `.github/workflows/ci.yml` as well.

- [ ] **Step 3: Commit**

```bash
git add docs/python CLAUDE.md
git commit -s -m "docs: describe the macOS command lifecycle"
```

## Completion Evidence

With the user's permission, open a draft pull request against `rochecompaan/nono-py:main`. Its description contains the Task 0 result, the failing run from Task 7 Step 2, the green run, and the four behavior changes as release notes. The full Ubuntu and macOS matrix must pass before an upstream pull request leaves draft state.

The Satyrn integration is a separate change. It pins an exact nono-py build, passes a worker-specific `lifecycle_dir`, applies the claim rule and waits for a terminal status in `stop()`, and deletes `src/satyrn_evals/nono/darwin.py`.
