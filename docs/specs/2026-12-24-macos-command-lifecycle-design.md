# macOS command lifecycle for `sandboxed_exec`

- Status: approved design
- Date: 2026-12-24, revised 2026-12-25
- Issue: [nono-py#127](https://github.com/nolabs-ai/nono-py/issues/127)
- Related: [nono#2011](https://github.com/nolabs-ai/nono/issues/2011),
  [tomsozolins/nono#28](https://github.com/tomsozolins/nono/pull/28), and
  [satyrn-evals#56](https://github.com/satyrn-ai/satyrn-evals/pull/56)

## Purpose

Make `nono_py.sandboxed_exec` own the lifetime of the command that it starts on
macOS. The current implementation stops only the direct child and its process
group. A descendant that calls `setsid` can leave that group and outlive the
execution. Cleanup code in the Python caller also cannot run after that caller
dies.

Nono-py must provide this guarantee for its callers. Each caller must not need
to implement a separate macOS process tracker.

## Current behavior

`src/sandboxed_exec.rs` forks the current process. The child creates a process
group, applies Seatbelt, and executes the requested command. The parent captures
standard output and standard error, waits for the direct child, and kills the
process group on timeout or an execution error.

This design has these gaps:

1. A descendant that creates a new session or process group escapes the group
   kill.
2. Normal completion waits for the direct child but does not clean up remaining
   descendants before the output reader threads join.
3. If the Python caller exits or receives `SIGKILL`, no code in that process can
   clean up the command.
4. The child applies Seatbelt after a fork from a potentially multithreaded
   Python process. Profile generation, allocation, and logging on that path are
   not safe after such a fork.
5. If an undiscovered descendant retains an output descriptor, the reader join
   can remain blocked.

Satyrn evals currently compensates for the first three gaps with an external
Darwin process tracker. That tracker uses `libproc`, Mach task-name ports, and
audit tokens. Moving the guarantee into nono-py makes it available to every
caller.

## Goals

1. Preserve the existing blocking `sandboxed_exec` behavior for current callers,
   except for the changes listed in [Behavior changes](#behavior-changes).
2. Start every macOS sandboxed command through a fresh native supervisor that
   owns the child from birth.
3. Avoid the current post-fork Seatbelt setup in the multithreaded Python
   caller.
4. Clean up the direct child and its tracked descendants after normal exit,
   timeout, and execution errors.
5. Continue cleanup when the Python caller exits unexpectedly, including
   `SIGKILL`.
6. Cover tracked descendants that call `setsid`.
7. Do not signal an unrelated process when the kernel reuses a numeric PID.
8. Give an external runner such as Satyrn a durable cleanup result after the
   Python caller dies.
9. Bound output reader shutdown and report incomplete output when EOF does not
   follow tracked cleanup.
10. Keep Linux process execution and cleanup behavior unchanged.
11. Run real-process Python and Rust regression tests in macOS CI.
12. Let Satyrn evals remove its external Darwin tracker after it adopts a
    nono-py release with this behavior.

## Non-goals

1. This change does not provide cgroup-equivalent containment on macOS.
2. This change does not claim to clean up work that another process starts for
   the command, such as a job submitted to `launchd`. That process is not a
   descendant. All limits are listed in [Known limits](#known-limits).
3. This change does not guarantee cleanup after the native supervisor itself
   dies. The caller reports incomplete cleanup when it detects this failure.
4. This change does not modify Seatbelt capabilities, network policy, audit
   records, or CLI session reporting.
5. This change does not modify `nono-cli`. A later change can share the native
   supervisor with `nono-cli` and nono issue 2011.
6. This change does not add a general public asynchronous execution or
   cancellation API. Satyrn cancels by terminating its worker, and the
   supervisor performs the cleanup. A public cancellation handle is a separate
   feature.
7. This change does not deliberately preserve daemons. The cleanup contract
   covers every tracked descendant.
8. This change does not add a Python package dependency, require a
   re-executable Python installation, require root, require entitlements, or
   require a system extension.
9. This change does not make the Linux execution path use the native
   supervisor.

## Anti-goals

- Do not keep a second Darwin process tracker in Satyrn evals after the adopted
  nono-py build provides this contract.
- Do not run a long-lived supervisor inside a process that it forked from the
  multithreaded Python caller without an intervening `exec`.
- Do not fork the sandboxed child inside the multithreaded Python caller on
  macOS after this change.
- Do not silently fall back to a process-group kill and report full command-tree
  cleanup after supervisor failure.
- Do not weaken PID identity checks to reduce code size.
- Do not report successful cleanup when output readers cannot reach EOF within
  the bounded shutdown period.
- Do not add a general public execution API before the blocking contract works.

## Constraints

- The supervisor must be a native executable included in the nono-py wheel and
  available in `maturin develop` builds and sdist installs.
- The supervisor must support both existing macOS build targets and all supported
  Python versions. It must not depend on the caller's Python executable after
  startup.
- `sandboxed_exec` requires macOS 14 or later. `proc_signal_with_audittoken` is
  in the public `libproc.h` of the macOS 14 sources and not in the macOS 13
  sources. The supervisor resolves it with `dlsym`, so an older system reports a
  clear error instead of a dynamic-linker failure.
- The supervisor must start through `exec` in a fresh process image.
- The supervisor must create the sandboxed child before it starts threads or a
  multithreaded runtime. Seatbelt setup in the child must not inherit locks from
  a multithreaded parent.
- The child must continue to apply Seatbelt before `exec`.
- Control, status, and result file descriptors must not leak into the sandboxed
  command except for the explicit startup gate and output descriptors.
- The supervisor must not inherit credentials, proxy state, or unnecessary
  environment values. Explicit proxy configuration and required proxy sockets
  remain part of the execution request.
- The implementation must use only macOS interfaces available to the same
  unprivileged user. It must fail before user code runs when it cannot
  establish the cleanup contract.
- Linux source paths and test expectations must remain unchanged except for
  platform-independent dispatch that selects no supervisor on Linux.
- CI must run without new secrets or services. The existing workflow runs only
  pytest, so this change adds Rust test and macOS clippy steps to it.

## Approaches

### 1. Keep cleanup in each caller

Satyrn evals already has an external tracker. This approach does not fix the
contract for other nono-py callers and duplicates platform-specific lifecycle
code. Rejected.

### 2. Add tracking only inside the nono-py caller

This approach can handle normal exit and timeout with a small change. It cannot
run cleanup after caller death, so Satyrn would still need an external tracker
for worker termination. Rejected.

### 3. Attach an independent helper after the caller forks the child

This approach preserves more of the current caller code. It leaves a caller
death window before the helper accepts the child. It also leaves the existing
unsafe post-fork Seatbelt setup in the multithreaded Python caller. Rejected
after builder review.

### 4. Use a full native supervisor that owns child creation

Nono-py starts a native supervisor through `exec`. The supervisor receives a
versioned execution request, creates the child before starting threads, attaches
an identity before user code runs, reaps the direct child, and owns cleanup.
Selected and approved.

This approach closes the startup gap and moves Seatbelt setup out of the
multithreaded Python caller. It requires native packaging and a larger protocol
than the helper approach, but it meets the accepted lifecycle requirements.

### 5. Use only `kqueue`, process groups, or psutil

`kqueue` can report process events but does not recursively track descendants
or return the child PID for `NOTE_FORK`. Process groups do not contain `setsid`
descendants. Psutil uses a check followed by numeric `os.kill`, which leaves a
PID-reuse race. These tools can support an implementation but cannot replace
the lifecycle design. Rejected as complete solutions.

## Design

### Process roles

The Python caller enters the Rust `sandboxed_exec` implementation. On macOS,
the Rust code starts the native supervisor through `exec` and sends a versioned
execution request over a private channel.

The supervisor assumes these responsibilities:

- Validate the execution request and required native interfaces.
- Create the sandboxed child before starting threads or a runtime.
- Attach to and validate the sandboxed child before releasing it to execute
  user code.
- Track the child and its descendants.
- Wait for and reap the direct child.
- Stop the tracked tree after normal exit, timeout, request failure, or caller
  loss.
- Return the direct-child exit result and cleanup result.
- Write durable lifecycle status when the caller provides a status directory.
- Exit after cleanup.

The Python-side Rust caller keeps these responsibilities:

- Serialize the execution request without serializing executable Python code.
- Create output pipes and pass only the required descriptors, including the
  caller's standard input.
- Capture standard output and standard error.
- Wait for the supervisor result.
- Preserve the existing `ExecResult` shape and normal exit-code behavior.
- Report supervisor or cleanup failures instead of returning a clean result.

The supervisor, not the Python caller, reaps the direct child on macOS.

### Supervisor start

The caller starts the supervisor with `posix_spawn` and these settings:

- `POSIX_SPAWN_SETSID` puts the supervisor in its own session from its first
  instruction. A `killpg` on the caller's group or a terminal Ctrl-C therefore
  cannot stop the supervisor together with the caller.
- `POSIX_SPAWN_CLOEXEC_DEFAULT` closes every descriptor that is not listed below.
- The environment contains only the caller's `HOME`. nono reads it to recognize
  a grant for the user's keychain. The command receives only the environment in
  the request.

| Descriptor | Content |
| --- | --- |
| 0 | The caller's standard input, or `/dev/null` when it is closed or close-on-exec |
| 1 | Write end of the command's standard output pipe |
| 2 | Write end of the command's standard error pipe |
| 3 | Control socket, one end of a private `socketpair` |

After the supervisor forks the child, it replaces its own descriptors 0, 1 and 2
with `/dev/null`. Without this step the supervisor would hold the output pipes
open and the readers would never reach EOF.

macOS has no `pipe2`. The caller creates pipes and the socket pair and sets
`FD_CLOEXEC` under one process-wide lock that also covers `posix_spawn`, so two
concurrent `sandboxed_exec` calls cannot inherit each other's descriptors.

### Execution request

The request contains the capability data, command, working directory, sanitized
environment, resource limits, timeout, caller PID, an execution identifier, and
the optional lifecycle directory. It uses a versioned schema with explicit
rejection of unsupported versions. A request is at most 8 MiB. Arguments,
environment values, the program, and the working directory are bytes, not UTF-8
text, because macOS accepts values that are not valid UTF-8. The lifecycle
directory and the paths in the capability data must be valid UTF-8.

The request must not contain Python objects, executable Python code, unrelated
environment values, or unrelated file descriptors. It has no UID, GID, or
enforcement-mode field because the public API already rejects those options on
macOS.

The request must not use `nono::SandboxState`. That type stores network access as
one `net_blocked` flag and omits proxy mode, ports, and platform rules, so a round
trip would change the policy. The request uses its own capability type, and a test
compares every public `CapabilitySet` getter after a round trip. The Seatbelt
profile text would be a simpler payload, but `generate_profile` is private in
nono 0.74.0.

### Control protocol

Messages on the control socket are length-prefixed JSON. The order is fixed:

1. Caller to supervisor: `request`.
2. Supervisor to caller: `started`, with the child's identity. The supervisor
   sends it before it opens the startup gate.
3. Supervisor to caller: `finished`, with the exit code, the cleanup outcome, and
   an error when one exists. A failure before the child starts sends `finished`
   without `started`.

The caller keeps its end open and sends nothing else. EOF on the supervisor's end
means that the caller is gone.

Each side also watches the other process with `NOTE_EXIT` from its first use of the
socket, because an unrelated fork can hold a copy of a socket end and prevent EOF.

### Packaging

Maturin does not ship a `bin` target next to a PyO3 extension. With maturin
1.17.0 and a `targets` list that names both, the wheel contains only the
extension and maturin prints no warning.

Instead, the root `build.rs` builds the supervisor from the `nono-py-exec` crate
into `OUT_DIR` on macOS. A maturin `include` entry with `from = "out-dir"` puts it
at `nono_py/_bin/nono-py-supervisor`. This configuration was tested on Linux with
a small project: wheels, sdist installs, and repeated `maturin develop` builds
contained a working executable. Two settings are necessary:

- `.gitignore` lists `python/nono_py/_bin/`. Otherwise the copy that `develop`
  leaves in the source tree conflicts with the next build.
- The sdist excludes `python/nono_py/_bin/**`. Otherwise an sdist made after
  `develop` contains the binary and cannot be installed.

On Linux, `build.rs` does nothing and maturin prints one warning that no file
matched.

The caller finds the supervisor relative to the directory of the loaded
`_nono_py` module. It does not search `PATH` or the scripts directory, which is
wrong for `--user` and `--target` installs. A missing or incompatible supervisor
fails before user code runs.

### Startup gate

The supervisor creates the child with a ready pipe and a gate pipe. The child
does these steps in order:

1. Create its process group, and close every descriptor except 0, 1, 2 and its
   own ends of the two pipes.
2. Apply resource limits and the working directory.
3. Apply Seatbelt.
4. Write one byte to the ready pipe, and block on the gate pipe.
5. Execute the command when it reads one byte from the gate pipe.

The gate comes after Seatbelt so that the supervisor can check the applied
sandbox before user code runs. The supervisor then does these steps:

1. Validate the child's task port, audit token, PID, unique ID, and start time.
2. Verify that descendant discovery works for this child: the process list
   contains it, and its sandbox shows the tag.
3. Watch the child, send `started`, and write the `running` status when requested.
4. Check that the caller is still alive. This is the startup boundary.
5. Open the gate. The timeout starts now.

If the supervisor dies before it opens the gate, gate EOF causes the child to
exit without running user code. The supervisor waits at most 30 seconds for the
ready byte, and stops waiting when the caller exits. The child must close its copy of the gate's write
end, or this EOF never arrives. If a step fails, the supervisor kills the child
and returns an initialization error.

Setup failures in the child keep their current text on standard error and their
current exit codes, including `127` when `execve` fails.

The supervisor never starts a thread. It waits on one `kqueue` for the caller,
the child, the control socket, and the timeout.

### Descendant discovery

Polling `proc_listchildpids` misses each process that reparents between two
scans. The supervisor uses the sandbox itself as a membership tag instead. Every
descendant inherits the Seatbelt sandbox and cannot remove it. The supervisor
adds two rules to the profile of each execution, with a random identifier in both
names:

```scheme
(allow mach-lookup (global-name "ai.nolabs.nono-py.<id>.control"))
(deny mach-lookup (global-name "ai.nolabs.nono-py.<id>.tag"))
```

A process belongs to the execution when `sandbox_check` reports that `control` is
allowed and `tag` is denied. An unsandboxed process allows both names. A process
in any other sandbox gets the same answer for both, because no other profile
mentions them. The rules come last in the profile because the last matching rule
wins. No service uses these names, so the rules do not change what the command
can do.

This method finds double-forked descendants and needs no polling while the
command runs. `sandbox_check` is a private interface, although browsers have used
it for years. The supervisor verifies the tag on every child before it opens the
gate, so a macOS release that breaks the interface causes an error and not a
silent leak.

**Spike result, 2026-12-25.** A probe classified eight processes correctly in five
runs on each of macOS 15.8.3 arm64, macOS 15.8.3 x86_64, and macOS 26.7.3 arm64
([run](https://github.com/rochecompaan/nono-py/actions/runs/51831884886)). The
root had exited before each check. The members were a child, a `setsid` child, a
child that tried to replace its sandbox, a single-fork orphan, and a double-fork
orphan. The non-members were an unsandboxed process, a process with a different
tag, and a process with a deny-default sandbox. A nested `sandbox_init` failed.

GitHub no longer offers a macOS 14 runner, so macOS 14 is supported but not
tested in CI. The check before the gate makes an incompatible system fail before
user code runs. The probe used an allow-default profile. The supervisor tests
cover the profile that nono generates.

**Rejected alternative.** `PROC_PIDUNIQIDENTIFIERINFO` returns parent identifiers
that survive reparenting. It found the single-fork orphan in the same probe but
cannot link a double-fork orphan whose intermediate process was never seen, and
it needs polling while the command runs.

### Identity and signals

The supervisor uses `task_name_for_pid` and `task_info` with `TASK_AUDIT_TOKEN`
for audit tokens, `proc_signal_with_audittoken` for signals, and
`mach_port_deallocate` for port release.

The kernel's unique process ID identifies a process. It is never reused and does
not change on `exec`. Membership is checked between two reads of this ID, so a PID
that is reused during the check is not adopted.

The supervisor holds no task ports, because `exec` gives a process a new task and
makes a held port stale. For each signal it opens the port, reads the token,
releases the port, and then confirms the unique ID. If the PID was reused before
the confirmation, the supervisor sends nothing. If the process exits or calls
`exec` after it, the kernel rejects the token with `ESRCH` and the supervisor
starts again. No signal uses a numeric PID.

### Cleanup

Normal direct-child exit, timeout, execution errors, and caller loss produce one
cleanup operation. The supervisor performs this sequence:

1. Send `SIGSTOP` to the direct child when it is still alive.
2. Discover members and send `SIGSTOP` to each new one. Repeat until a full pass
   finds no new member.
3. Send `SIGKILL` to every member.
4. Reap the direct child when it has not already been reaped.
5. Discover again until a conclusive pass finds no live member. A zombie is not
   live.
6. Write the terminal status when requested.
7. Send `finished` when a caller remains.

A pass lists the processes and then examines each one. A listed member can fork
and exit before its turn, and its child is then missing from the list. A pass is
therefore conclusive only when every listed process was still alive when it was
examined, or was already known as dead or unrelated before the listing. Another
pass follows an inconclusive one. If no pass is conclusive before the deadline,
the supervisor reports `failed`.

One attempt has a deadline of 2 seconds. When it expires, the supervisor makes one
more full attempt with the same deadline. If members remain, it reports `failed`
with their PIDs and exits.

On normal completion, the supervisor returns the direct-child result only after
cleanup ends. On timeout, the existing API returns exit code `124` only after
successful cleanup and bounded output shutdown. A cleanup failure raises
`RuntimeError` instead of returning a clean result.

### Caller loss and durable status

The supervisor watches the caller with `kqueue` and `NOTE_EXIT` and also treats
control-socket EOF as caller loss. Both are necessary: an unrelated fork of the
caller can keep the socket open, and the caller can exit before the watch exists.
Either signal starts the cleanup operation.

The blocking API accepts an optional `lifecycle_dir` keyword argument. When it is
present, the supervisor writes `status.json` in that directory. The document
contains the schema version, the execution identifier, the state, the identities
of the supervisor and the direct child, and the cleanup error when one exists. An
identity is a PID, a unique ID, and a start time. The document contains no
capabilities, environment values, credentials, or output.

The states are `starting`, `running`, `cleaning`, `succeeded`, and `failed`. Each
write uses a temporary file and an atomic rename, except the first.

**Claim rule.** The supervisor creates `status.json` with `starting` before it
forks the child, and creation fails when the file exists. If it cannot create the
file, it starts no child. A runner that kills its worker and finds no
`status.json` creates that file itself, also with exclusive creation. If the
runner succeeds, no command can start later. If it fails, the supervisor was
first and the runner waits for its terminal status. Without this rule a runner
cannot distinguish "never started" from "about to start".

**Directory checks.** The directory must exist, belong to the current user, and
have no write permission for group or other. The caller must not share it between
executions. `sandboxed_exec` raises `ValueError` when the capability set grants
write access to `status.json`, because the command could then write `succeeded`
itself. The supervisor repeats this check against the
gated child with `sandbox_check`, which also covers raw platform rules. The child
must not be able to write, create, or remove `status.json` or the file that is
renamed to it, or to remove or rename the directory or any of its parents.

A command that never starts after a successful claim ends as `succeeded`, because
the state reports the cleanup and not the command.

Satyrn passes a worker-specific lifecycle directory. After it kills the worker,
its surviving runner applies the claim rule and waits for `succeeded` or `failed`.
A success confirms that no member remains. A failure, a malformed status, or a
timeout becomes a Satyrn cleanup error. If the supervisor identity in the file no
longer matches a live process and the state is not terminal, the runner reports
the error immediately instead of waiting for its timeout.

When `lifecycle_dir` is absent, the supervisor still cleans after caller loss,
but no external acknowledgement is available.

### Output shutdown

The supervisor sends its result after tracked cleanup. The caller then allows a
short bounded period for the output readers to reach EOF.

If EOF does not arrive, the caller cancels the readers, retains the bytes that
were captured, and raises an error that states incomplete output and possible
undiscovered descendants. It does not return the original exit status as if
output and cleanup were complete.

Timeout output behavior remains bounded. A timeout result of `124` requires
both successful tracked cleanup and reader shutdown.

### Supervisor failure

If the supervisor cannot start or initialize its required interfaces, no user
code runs.

The caller checks once per second whether the supervisor is suspended, which a
policy with unrestricted signals permits. It then kills the supervisor and handles
that as a supervisor failure.

If the supervisor fails after `started`, the caller knows the child's identity
and the execution identifier. It runs the same cleanup engine once in its own
process, which needs no fork. It then raises `RuntimeError` and states whether
members remain, even when this cleanup succeeds. If the caller is also gone, no
cleanup guarantee exists.

### Public API and typing

The existing `sandboxed_exec` arguments retain their behavior. The only new
public argument is optional `lifecycle_dir`. The implementation updates the
function docstring, type stubs, and user documentation for that argument and
for the macOS lifecycle contract.

Internal supervisor messages and entry points remain private. A general public
cancellation handle is a follow-up.

### Behavior changes

These changes are visible to existing macOS callers and go in the release notes:

1. Background processes that remain after the command exits are now stopped.
   Before, they kept running.
2. `sandboxed_exec` raises `RuntimeError` on macOS 13 and earlier.
3. The command no longer has a controlling terminal, because its supervisor runs
   in a separate session. Standard input is still inherited.
4. Incomplete cleanup or incomplete output raises `RuntimeError`.

### Linux behavior

Linux continues to use the current process-group and pidfd/cgroup-related
paths without the supervisor. Platform-independent tests keep their existing
expectations. Darwin-only tests skip on Linux, and Linux-specific tests keep
their current skips on Darwin.

## Known limits

1. Work that another process starts for the command can survive. Examples are a
   `launchd` job and an application opened through Launch Services. These
   processes are not descendants.
2. Descendant discovery depends on the private `sandbox_check` interface. If a
   macOS release changes it, `sandboxed_exec` raises an error before user code
   runs.
3. If the supervisor dies after startup, a surviving caller makes one cleanup
   attempt and reports the failure. If the caller is also dead, processes can
   remain. A runner detects this from the supervisor identity in `status.json`.
4. If an undiscovered process retains an output descriptor, the bounded reader
   shutdown reports incomplete output instead of hanging or returning a clean
   result.
5. The implementation supports only same-user processes for which the required
   task and `libproc` operations succeed. Initialization fails before user code
   runs otherwise.
6. `sandboxed_exec` requires macOS 14 or later. CI tests macOS 15 and later.

## Test evidence

Tests must demonstrate behavior before and after the implementation. The
macOS regression tests must fail on the unfixed branch where the current
behavior permits a leak.

1. A direct child exits and leaves a `setsid` descendant with redirected
   output. `sandboxed_exec` returns only after that descendant stops.
2. A timeout stops a `setsid` descendant and preserves the existing `124`
   result.
3. An execution error stops the tracked tree.
4. A test kills a separate Python caller with `SIGKILL`. The supervisor stops
   the command and its `setsid` descendant.
5. Durable status proves cleanup success to a surviving runner after caller
   death. Injected supervisor and cleanup failures produce a failed status or a
   runner cleanup error.
6. The startup gate proves that supervisor loss before gate release runs no
   user code and leaves no gated child. A `killpg` on the caller's process group
   does not stop the supervisor.
7. An unrelated process remains alive during every cleanup case.
8. Fake-API tests cover PID reuse during discovery, parent identity changes,
   `exec` after discovery, zombie descendants, dead task ports, native faults,
   and retry behavior.
9. A startup-failure test proves that no user code runs when the supervisor
   cannot establish its contract.
10. An undiscovered output-holder test proves that reader shutdown is bounded
    and reports incomplete output.
11. Build tests prove that `maturin develop` and wheel builds contain a usable
    native supervisor on each existing Darwin target, also after an earlier
    `maturin develop` and from an sdist.
12. The existing full test matrix runs on Ubuntu and macOS with Python
    3.10–3.14.
13. Descendants that double fork, and descendants of a parent that exits
    immediately, stop.
14. Concurrent `sandboxed_exec` calls from several threads all return complete
    output.
15. The command still reads the caller's standard input.
16. A lifecycle directory that the command can write to is rejected, and a
    `status.json` that already exists prevents the command from starting.
17. Rust formatting and linting, Python formatting and linting, type checks,
    documentation checks, and security checks run in the existing CI workflow.

The Rust tests need their own CI step because the existing workflow runs only
pytest. A pull request against `rochecompaan/nono-py:main` provides the first CI
run. The same branch can then open the upstream pull request.

## Acceptance criteria

1. The macOS regression cases pass in CI and fail on the unfixed code where a
   leak exists.
2. No macOS sandboxed child is forked from the multithreaded Python caller.
3. The startup gate prevents user code from running before identity attachment
   and closes without user code if the supervisor dies before release.
4. The existing blocking API returns only after tracked command cleanup and
   bounded output shutdown end.
5. Caller `SIGKILL` triggers cleanup without code running in the caller.
6. Durable status lets Satyrn distinguish completed cleanup from failure after
   worker death.
7. Signals use validated process execution identities.
8. No test signals an unrelated process.
9. Linux tests preserve their existing behavior.
10. The documentation states every known limit and behavior change in this
    design.
11. Satyrn evals can replace its Darwin tracker with the nono-py lifecycle
    contract in a later integration change.

## Decisions from builder review

- Use the full native supervisor instead of the lighter attach helper.
- Move macOS child creation and Seatbelt setup out of the multithreaded Python
  caller.
- Require a startup gate that exits on supervisor loss before gate release.
- Preserve Satyrn's cleanup acknowledgement and failure semantics through
  durable status.
- Treat worker termination as Satyrn's explicit cancellation. Defer a general
  public cancellation handle.
- Use bounded output shutdown and an error for incomplete output.
- Keep the existing macOS targets and do not require a re-executable Python.

## Decisions from the 2026-12-25 review

- Build the supervisor in `build.rs` and ship it in `nono_py/_bin/`, because
  maturin drops a `bin` target from an extension wheel.
- Run the supervisor in its own session.
- Send the child's identity to the caller before user code can run.
- Apply Seatbelt before the gate, so that the sandbox can be verified.
- Replace child polling with a sandbox tag, which the spike confirmed.
- Require macOS 14 for `sandboxed_exec`.
- Protect `status.json` from the command, and use exclusive creation to settle
  the race between a runner and a starting supervisor.
- Run the Rust tests in CI.
