//! The supervisor process: it owns one command from fork to cleanup.
//!
//! It never starts a thread, because it forks the command.

use std::{
    fs::OpenOptions,
    io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::net::UnixStream,
    },
    path::Path,
    process::ExitCode,
    ptr,
    time::{Duration, Instant},
};

use crate::{
    darwin::{
        CommandTree, DarwinApi, DarwinError, GatedChild, Membership, SandboxQuery, SupervisorError,
        SystemApi, exit_code, wait_for_exit,
    },
    lifecycle::{LifecycleError, LifecycleState, LifecycleWriter, STATUS_FILE},
    protocol::{CleanupOutcome, ExecutionRequest, SupervisorMessage, read_message, write_message},
};

const CONTROL_DESCRIPTOR: i32 = 3;
const CLEANUP_ATTEMPT: Duration = Duration::from_secs(2);
const TIMED_OUT: i32 = 124;
/// `kevent` rejects very long timeouts.
const LONGEST_WAIT: Duration = Duration::from_secs(3600);

/// Takes ownership of the control socket that the caller placed on descriptor 3.
/// Call it at most once.
pub fn control_socket() -> Option<UnixStream> {
    // SAFETY: fcntl only reads and sets a flag, and fails for a closed descriptor.
    let open = unsafe { libc::fcntl(CONTROL_DESCRIPTOR, libc::F_SETFD, libc::FD_CLOEXEC) } == 0;
    // SAFETY: the descriptor is open, and nothing else in this process uses it.
    open.then(|| unsafe { UnixStream::from_raw_fd(CONTROL_DESCRIPTOR) })
}

/// Runs one execution request.
pub fn run(mut control: UnixStream) -> ExitCode {
    // An inherited SIG_IGN would make the kernel reap the command itself.
    // SAFETY: no handler is installed.
    unsafe { libc::signal(libc::SIGCHLD, libc::SIG_DFL) };

    let finished = match read_message::<_, ExecutionRequest>(&mut control) {
        Ok(Some(request)) => supervise(&request, &mut control),
        Ok(None) => return ExitCode::from(2),
        Err(error) => not_started(error.to_string()),
    };
    // This fails when the caller is gone, and then nobody needs the result.
    let _ = write_message(&mut control, &finished);
    ExitCode::SUCCESS
}

fn not_started(error: String) -> SupervisorMessage {
    SupervisorMessage::Finished {
        exit_code: None,
        cleanup: CleanupOutcome::NotStarted,
        error: Some(error),
    }
}

fn supervise(request: &ExecutionRequest, control: &mut UnixStream) -> SupervisorMessage {
    let (api, mut status) = match initialize(request) {
        Ok(ready) => ready,
        Err(error) => return not_started(error.to_string()),
    };
    let mut finished = execute(&api, request, control, &mut status);
    if let Err(status_error) = write_result(&mut status, &finished)
        && let SupervisorMessage::Finished { error, .. } = &mut finished
    {
        error.get_or_insert(status_error.to_string());
    }
    finished
}

fn initialize(
    request: &ExecutionRequest,
) -> Result<(SystemApi, Option<LifecycleWriter>), SupervisorError> {
    request.validate()?;
    let api = SystemApi::load()?;
    let Some(dir) = &request.lifecycle_dir else {
        return Ok((api, None));
    };
    let supervisor = api
        .process_info(std::process::id() as i32)?
        .ok_or_else(|| SupervisorError::Failed("the supervisor has no identity".into()))?;
    let writer = LifecycleWriter::claim(dir, &request.execution_id, supervisor.identity)?;
    Ok((api, Some(writer)))
}

/// Writes the terminal state. It reports the cleanup and not the command, so a
/// command that never ran also ends as `succeeded`.
fn write_result(
    status: &mut Option<LifecycleWriter>,
    finished: &SupervisorMessage,
) -> Result<(), LifecycleError> {
    let (Some(writer), SupervisorMessage::Finished { cleanup, error, .. }) = (status, finished)
    else {
        return Ok(());
    };
    match cleanup {
        CleanupOutcome::Complete | CleanupOutcome::NotStarted => {
            writer.write(LifecycleState::Succeeded, None, None)
        }
        CleanupOutcome::Incomplete { remaining } => {
            let reason = error
                .clone()
                .unwrap_or_else(|| format!("processes remain: {remaining:?}"));
            writer.write(LifecycleState::Failed, None, Some(&reason))
        }
    }
}

fn execute(
    api: &SystemApi,
    request: &ExecutionRequest,
    control: &mut UnixStream,
    status: &mut Option<LifecycleWriter>,
) -> SupervisorMessage {
    match Running::start(api, request, control, status) {
        Ok(running) => running.finish(status),
        // The child already wrote the reason to standard error.
        Err(SupervisorError::ChildExited(code)) => SupervisorMessage::Finished {
            exit_code: Some(code),
            cleanup: CleanupOutcome::NotStarted,
            error: None,
        },
        Err(error) => not_started(error.to_string()),
    }
}

/// A command whose gate is open.
struct Running<'a> {
    tree: CommandTree<'a, SystemApi>,
    child: DirectChild,
    events: Events,
    deadline: Option<Instant>,
}

enum End {
    Exited(i32),
    TimedOut,
    CallerLost,
}

impl<'a> Running<'a> {
    /// On an error, dropping the gated child prevents the command from running.
    fn start(
        api: &'a SystemApi,
        request: &ExecutionRequest,
        control: &mut UnixStream,
        status: &mut Option<LifecycleWriter>,
    ) -> Result<Self, SupervisorError> {
        let membership = Membership::new(&request.execution_id);
        let gated = GatedChild::prepare(request, &membership)?;
        release_streams()?;
        let tree = CommandTree::attach(api, membership, gated.pid())?;
        if let Some(dir) = &request.lifecycle_dir {
            check_status_is_protected(api, gated.pid(), dir)?;
        }
        let events = Events::watch(request.caller_pid, gated.pid(), control)?;
        // The caller can exit before the watch exists, and its PID can be reused.
        // SAFETY: getppid has no preconditions.
        if unsafe { libc::getppid() } != request.caller_pid {
            return Err(SupervisorError::Failed("the caller has exited".into()));
        }
        write_message(control, &SupervisorMessage::Started { child: tree.root() })?;
        if let Some(writer) = status {
            writer.write(LifecycleState::Running, Some(tree.root()), None)?;
        }

        let child = DirectChild {
            pid: gated.pid(),
            exit: None,
        };
        gated.open()?;
        let deadline = request
            .timeout_secs
            .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
            .and_then(|timeout| Instant::now().checked_add(timeout));
        Ok(Self {
            tree,
            child,
            events,
            deadline,
        })
    }

    fn finish(mut self, status: &mut Option<LifecycleWriter>) -> SupervisorMessage {
        let end = self.wait();
        if let Some(writer) = status {
            // The write of the terminal state repeats and reports a failure.
            let _ = writer.write(LifecycleState::Cleaning, None, None);
        }
        let cleanup = self
            .tree
            .cleanup(CLEANUP_ATTEMPT, &mut || self.child.reap());
        let (exit_code, wait_error) = match end {
            Ok(End::Exited(code)) => (Some(code), None),
            Ok(End::TimedOut) => (Some(TIMED_OUT), None),
            Ok(End::CallerLost) => (None, Some("the caller has exited".to_string())),
            Err(error) => (
                None,
                Some(format!("could not wait for the command: {error}")),
            ),
        };
        let (cleanup, error) = match cleanup {
            Ok(cleanup) => (cleanup, wait_error),
            Err(error) => (
                CleanupOutcome::Incomplete { remaining: vec![] },
                Some(error.to_string()),
            ),
        };
        SupervisorMessage::Finished {
            exit_code,
            cleanup,
            error,
        }
    }

    fn wait(&mut self) -> io::Result<End> {
        loop {
            self.child.reap();
            if let Some(code) = self.child.exit {
                return Ok(End::Exited(code));
            }
            let remaining = self
                .deadline
                .map(|deadline| deadline.saturating_duration_since(Instant::now()));
            if remaining == Some(Duration::ZERO) {
                return Ok(End::TimedOut);
            }
            match self.events.next(remaining)? {
                Some(Event::CallerLost) => return Ok(End::CallerLost),
                // The kernel reports the exit shortly before the child can be
                // reaped, so this wait is short but necessary.
                Some(Event::ChildExited) => {
                    return wait_for_exit(self.child.pid).map(|code| {
                        self.child.exit = Some(code);
                        End::Exited(code)
                    });
                }
                None => {}
            }
        }
    }
}

/// The command must not be able to report its own cleanup.
fn check_status_is_protected(api: &SystemApi, pid: i32, dir: &Path) -> Result<(), SupervisorError> {
    // Seatbelt compares resolved paths. The file exists since the claim.
    let path = dir.canonicalize()?.join(STATUS_FILE);
    let path = path.to_str().ok_or_else(|| {
        SupervisorError::Failed("lifecycle_dir must be a valid UTF-8 path".into())
    })?;
    if api.sandbox_denies(pid, SandboxQuery::FileChange(path))? == Some(true) {
        return Ok(());
    }
    Err(SupervisorError::Failed(format!(
        "the sandbox lets the command change {path}"
    )))
}

struct DirectChild {
    pid: i32,
    exit: Option<i32>,
}

impl DirectChild {
    fn reap(&mut self) {
        let mut status = 0;
        if self.exit.is_none()
            // SAFETY: the status pointer is valid, and the PID is an unreaped child.
            && unsafe { libc::waitpid(self.pid, &mut status, libc::WNOHANG) } == self.pid
        {
            self.exit = Some(exit_code(status));
        }
    }
}

/// Replaces the command's streams. The caller's readers reach EOF only when the
/// supervisor holds no copy of the pipes.
fn release_streams() -> io::Result<()> {
    let null = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/null")?;
    for fd in 0..=2 {
        // SAFETY: both descriptors are open or replaceable.
        if unsafe { libc::dup2(null.as_raw_fd(), fd) } < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

enum Event {
    ChildExited,
    CallerLost,
}

struct Events {
    queue: OwnedFd,
    child: usize,
}

impl Events {
    fn watch(caller: i32, child: i32, control: &UnixStream) -> io::Result<Self> {
        // SAFETY: kqueue returns a new descriptor or -1.
        let queue = unsafe { libc::kqueue() };
        if queue < 0 {
            return Err(io::Error::last_os_error());
        }
        let events = Self {
            // SAFETY: the descriptor is new and has no other owner.
            queue: unsafe { OwnedFd::from_raw_fd(queue) },
            child: child as usize,
        };
        events.add(caller as usize, libc::EVFILT_PROC, libc::NOTE_EXIT)?;
        events.add(child as usize, libc::EVFILT_PROC, libc::NOTE_EXIT)?;
        // The caller sends nothing after the request, so this reports only EOF.
        events.add(control.as_raw_fd() as usize, libc::EVFILT_READ, 0)?;
        Ok(events)
    }

    fn add(&self, ident: usize, filter: i16, fflags: u32) -> io::Result<()> {
        let change = libc::kevent {
            ident,
            filter,
            flags: libc::EV_ADD,
            fflags,
            data: 0,
            udata: ptr::null_mut(),
        };
        // SAFETY: the change is valid, and there is no event buffer.
        let result = unsafe {
            libc::kevent(
                self.queue.as_raw_fd(),
                &change,
                1,
                ptr::null_mut(),
                0,
                ptr::null(),
            )
        };
        if result < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Returns `None` after `timeout`, or earlier.
    fn next(&self, timeout: Option<Duration>) -> io::Result<Option<Event>> {
        let timeout = timeout.unwrap_or(LONGEST_WAIT).min(LONGEST_WAIT);
        let timeout = libc::timespec {
            tv_sec: timeout.as_secs() as libc::time_t,
            tv_nsec: timeout.subsec_nanos().into(),
        };
        let mut event = libc::kevent {
            ident: 0,
            filter: 0,
            flags: 0,
            fflags: 0,
            data: 0,
            udata: ptr::null_mut(),
        };
        // SAFETY: the buffer has room for one event.
        let count = unsafe {
            libc::kevent(
                self.queue.as_raw_fd(),
                ptr::null(),
                0,
                &mut event,
                1,
                &timeout,
            )
        };
        if count < 0 {
            let error = io::Error::last_os_error();
            return match error.kind() {
                io::ErrorKind::Interrupted => Ok(None),
                _ => Err(error),
            };
        }
        if count == 0 {
            return Ok(None);
        }
        let (ident, filter) = (event.ident, event.filter);
        if filter == libc::EVFILT_PROC && ident == self.child {
            Ok(Some(Event::ChildExited))
        } else {
            Ok(Some(Event::CallerLost))
        }
    }
}

impl From<DarwinError> for SupervisorError {
    fn from(error: DarwinError) -> Self {
        Self::Failed(error.to_string())
    }
}

impl From<LifecycleError> for SupervisorError {
    fn from(error: LifecycleError) -> Self {
        Self::Failed(error.to_string())
    }
}
