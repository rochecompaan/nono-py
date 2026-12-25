//! An in-memory kernel whose processes can change between any two calls.

use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
};

use super::{AuditToken, DarwinApi, DarwinError, ProcessInfo, SandboxQuery, SignalResult};
use crate::protocol::ProcessIdentity;

#[derive(Debug, Clone)]
pub enum Sandbox {
    None,
    DenyAll,
    Tagged(String),
}

#[derive(Debug, Clone)]
pub struct FakeProcess {
    pub info: ProcessInfo,
    pub version: u32,
    pub sandbox: Sandbox,
    pub stopped: bool,
    /// Forks this many times, once after each process listing, until stopped.
    pub forks_left: u32,
    /// Survives this many `SIGKILL`s.
    pub kills_ignored: u32,
    pub signals: Vec<i32>,
    pub token_fails: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Call {
    UserPids,
    AuditToken,
    Signal,
}

type Hook = Box<dyn FnOnce(&FakeApi)>;

pub struct FakeApi {
    pub processes: RefCell<BTreeMap<i32, FakeProcess>>,
    /// Every signal that reached a process, as (unique ID, signal).
    pub delivered: RefCell<Vec<(u64, i32)>>,
    after: RefCell<Vec<(Call, u32, Hook)>>,
    next: Cell<u32>,
}

impl Default for FakeApi {
    fn default() -> Self {
        Self {
            processes: RefCell::default(),
            delivered: RefCell::default(),
            after: RefCell::default(),
            next: Cell::new(100),
        }
    }
}

impl FakeApi {
    fn number(&self) -> u32 {
        self.next.set(self.next.get() + 1);
        self.next.get()
    }

    pub fn spawn(&self, sandbox: Sandbox) -> i32 {
        let pid = self.number() as i32;
        self.spawn_at(pid, sandbox);
        pid
    }

    /// Also replaces a process, as PID reuse does.
    pub fn spawn_at(&self, pid: i32, sandbox: Sandbox) {
        let unique_id = u64::from(self.number()) + 1_000_000;
        let process = FakeProcess {
            info: ProcessInfo {
                identity: ProcessIdentity {
                    pid,
                    unique_id,
                    start_sec: unique_id,
                    start_usec: 0,
                },
                parent_unique_id: 1,
                zombie: false,
            },
            version: self.number(),
            sandbox,
            stopped: false,
            forks_left: 0,
            kills_ignored: 0,
            signals: Vec::new(),
            token_fails: false,
        };
        self.processes.borrow_mut().insert(pid, process);
    }

    pub fn change(&self, pid: i32, change: impl FnOnce(&mut FakeProcess)) {
        change(self.processes.borrow_mut().get_mut(&pid).unwrap());
    }

    pub fn exec(&self, pid: i32) {
        let version = self.number();
        self.change(pid, |process| process.version = version);
    }

    pub fn unique_id(&self, pid: i32) -> u64 {
        self.processes.borrow()[&pid].info.identity.unique_id
    }

    /// Runs `hook` right after the `count`th call of this kind returns its data.
    pub fn after(&self, call: Call, count: u32, hook: impl FnOnce(&FakeApi) + 'static) {
        self.after.borrow_mut().push((call, count, Box::new(hook)));
    }

    fn finish(&self, call: Call) {
        let mut ready = Vec::new();
        self.after.borrow_mut().retain_mut(|(kind, count, hook)| {
            if *kind != call {
                return true;
            }
            *count -= 1;
            if *count == 0 {
                ready.push(std::mem::replace(hook, Box::new(|_| {})));
            }
            *count > 0
        });
        for hook in ready {
            hook(self);
        }
    }
}

impl DarwinApi for FakeApi {
    fn user_pids(&self) -> Result<Vec<i32>, DarwinError> {
        let pids = self.processes.borrow().keys().copied().collect();
        let forking: Vec<(Sandbox, u32)> = self
            .processes
            .borrow_mut()
            .values_mut()
            .filter(|p| !p.stopped && !p.info.zombie && p.forks_left > 0)
            .map(|p| {
                p.forks_left -= 1;
                (p.sandbox.clone(), p.forks_left)
            })
            .collect();
        for (sandbox, forks_left) in forking {
            let child = self.spawn(sandbox);
            self.change(child, |p| p.forks_left = forks_left);
        }
        self.finish(Call::UserPids);
        Ok(pids)
    }

    fn process_info(&self, pid: i32) -> Result<Option<ProcessInfo>, DarwinError> {
        Ok(self.processes.borrow().get(&pid).map(|p| p.info))
    }

    fn audit_token(&self, pid: i32) -> Result<Option<AuditToken>, DarwinError> {
        let token = match self.processes.borrow().get(&pid) {
            Some(p) if p.token_fails => {
                return Err(DarwinError::new("task_info", Some(pid), "injected"));
            }
            Some(p) if !p.info.zombie => {
                Some(AuditToken([0, 0, 0, 0, 0, pid as u32, 0, p.version]))
            }
            _ => None,
        };
        self.finish(Call::AuditToken);
        Ok(token)
    }

    fn signal(&self, token: &AuditToken, signal: i32) -> Result<SignalResult, DarwinError> {
        let result = match self.processes.borrow_mut().get_mut(&(token.0[5] as i32)) {
            Some(p) if p.version == token.0[7] && !p.info.zombie => {
                p.signals.push(signal);
                self.delivered
                    .borrow_mut()
                    .push((p.info.identity.unique_id, signal));
                match signal {
                    libc::SIGSTOP => p.stopped = true,
                    libc::SIGKILL if p.kills_ignored > 0 => p.kills_ignored -= 1,
                    libc::SIGKILL => p.info.zombie = true,
                    _ => {}
                }
                SignalResult::Delivered
            }
            _ => SignalResult::Stale,
        };
        self.finish(Call::Signal);
        Ok(result)
    }

    fn sandbox_denies(
        &self,
        pid: i32,
        query: SandboxQuery<'_>,
    ) -> Result<Option<bool>, DarwinError> {
        Ok(self
            .processes
            .borrow()
            .get(&pid)
            .map(|p| match (&p.sandbox, query) {
                (Sandbox::None, _) => false,
                (Sandbox::DenyAll, _) => true,
                (Sandbox::Tagged(id), SandboxQuery::MachLookup(name)) => {
                    name.contains(id.as_str()) && name.ends_with(".tag")
                }
                (Sandbox::Tagged(_), SandboxQuery::FileWrite(_)) => true,
            }))
    }
}
