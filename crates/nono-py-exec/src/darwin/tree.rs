use std::{
    collections::BTreeMap,
    thread,
    time::{Duration, Instant},
};

use super::{DarwinApi, DarwinError, Membership, SignalResult};
use crate::protocol::{CleanupOutcome, ProcessIdentity};

const PASS_INTERVAL: Duration = Duration::from_millis(5);
/// Each `exec` between reading and using a token costs one try.
const SIGNAL_TRIES: u32 = 10;

/// The processes of one execution.
pub struct CommandTree<'a, A> {
    api: &'a A,
    membership: Membership,
    root: ProcessIdentity,
    /// Members that were alive when last seen, by unique ID.
    members: BTreeMap<u64, ProcessIdentity>,
}

impl<'a, A: DarwinApi> CommandTree<'a, A> {
    /// Fails unless `root_pid` is alive and carries the sandbox tag.
    pub fn attach(api: &'a A, membership: Membership, root_pid: i32) -> Result<Self, DarwinError> {
        membership.verify_root(api, root_pid)?;
        let root = match api.process_info(root_pid)? {
            Some(info) if !info.zombie => info.identity,
            _ => {
                return Err(DarwinError::new(
                    "attach",
                    Some(root_pid),
                    "the command has already exited",
                ));
            }
        };
        // Reading a token proves that signals will work.
        if api.audit_token(root_pid)?.is_none() {
            return Err(DarwinError::new(
                "attach",
                Some(root_pid),
                "the command has no audit token",
            ));
        }
        Ok(Self::recover(api, membership, root))
    }

    /// Takes over a tree whose supervisor died. The root can already be gone,
    /// because cleanup finds the other members by their sandbox.
    pub fn recover(api: &'a A, membership: Membership, root: ProcessIdentity) -> Self {
        Self {
            api,
            membership,
            root,
            members: BTreeMap::from([(root.unique_id, root)]),
        }
    }

    pub fn root(&self) -> ProcessIdentity {
        self.root
    }

    /// Stops and kills every member. Makes two attempts of at most `attempt` each.
    ///
    /// `reap` runs once per pass so that the owner can reap its direct child.
    pub fn cleanup(
        &mut self,
        attempt: Duration,
        reap: &mut dyn FnMut(),
    ) -> Result<CleanupOutcome, DarwinError> {
        match self.attempt(attempt, reap) {
            Ok(CleanupOutcome::Complete) => Ok(CleanupOutcome::Complete),
            _ => self.attempt(attempt, reap),
        }
    }

    fn attempt(
        &mut self,
        limit: Duration,
        reap: &mut dyn FnMut(),
    ) -> Result<CleanupOutcome, DarwinError> {
        let deadline = Instant::now() + limit;
        self.freeze(deadline);
        loop {
            // A member that was alive when the scan started could have forked behind
            // it, so only a scan without live members can prove that none remain.
            let was_empty = self.members.is_empty();
            let mut error = None;
            let found = record(&mut error, self.scan()).unwrap_or_default();
            for member in self.members.values() {
                record(&mut error, self.signal(member, libc::SIGKILL));
            }
            reap();
            record(&mut error, self.forget_dead());

            if was_empty && found.is_empty() && error.is_none() {
                return Ok(CleanupOutcome::Complete);
            }
            if Instant::now() >= deadline {
                return match error {
                    Some(error) => Err(error),
                    None => Ok(CleanupOutcome::Incomplete {
                        remaining: self.members.values().map(|member| member.pid).collect(),
                    }),
                };
            }
            thread::sleep(PASS_INTERVAL);
        }
    }

    /// Stops members until a full pass finds no new one, so that they cannot fork
    /// while they are killed. Errors are left to the kill passes, which repeat the
    /// same operations and report them.
    fn freeze(&mut self, deadline: Instant) {
        let mut stopping: Vec<_> = self.members.values().copied().collect();
        while !stopping.is_empty() {
            for member in &stopping {
                let _ = self.signal(member, libc::SIGSTOP);
            }
            if Instant::now() >= deadline {
                return;
            }
            stopping = self.scan().unwrap_or_default();
        }
    }

    /// Adds and returns the live members that are not known yet. One process that
    /// cannot be examined does not hide the others.
    fn scan(&mut self) -> Result<Vec<ProcessIdentity>, DarwinError> {
        let mut error = None;
        let mut found = Vec::new();
        for pid in self.api.user_pids()? {
            if let Some(Some(member)) = record(&mut error, self.examine(pid)) {
                self.members.insert(member.unique_id, member);
                found.push(member);
            }
        }
        match error {
            // New members must reach the caller, and the next pass repeats the error.
            Some(error) if found.is_empty() => Err(error),
            _ => Ok(found),
        }
    }

    fn examine(&self, pid: i32) -> Result<Option<ProcessIdentity>, DarwinError> {
        let live = |info: Option<super::ProcessInfo>| {
            info.filter(|info| !info.zombie).map(|info| info.identity)
        };
        let Some(before) = live(self.api.process_info(pid)?) else {
            return Ok(None);
        };
        if self.members.contains_key(&before.unique_id)
            || !self.membership.contains(self.api, pid)?
        {
            return Ok(None);
        }
        // The answer belongs to `before` only if the PID was not reused meanwhile.
        Ok(live(self.api.process_info(pid)?).filter(|after| *after == before))
    }

    fn signal(&self, member: &ProcessIdentity, signal: i32) -> Result<(), DarwinError> {
        for _ in 0..SIGNAL_TRIES {
            let token = self.api.audit_token(member.pid)?;
            // The order matters. If the member is alive now, it also owned the PID
            // when the token was read.
            if !self.is_alive(member)? {
                return Ok(());
            }
            if let Some(token) = token
                && self.api.signal(&token, signal)? == SignalResult::Delivered
            {
                return Ok(());
            }
        }
        Err(DarwinError::new(
            "signal",
            Some(member.pid),
            "the process image kept changing",
        ))
    }

    fn is_alive(&self, member: &ProcessIdentity) -> Result<bool, DarwinError> {
        Ok(self
            .api
            .process_info(member.pid)?
            .is_some_and(|info| info.identity.unique_id == member.unique_id && !info.zombie))
    }

    fn forget_dead(&mut self) -> Result<(), DarwinError> {
        let mut error = None;
        let mut dead = Vec::new();
        for member in self.members.values() {
            if record(&mut error, self.is_alive(member)) == Some(false) {
                dead.push(member.unique_id);
            }
        }
        for unique_id in dead {
            self.members.remove(&unique_id);
        }
        error.map_or(Ok(()), Err)
    }
}

/// Keeps the first error and lets the caller continue.
fn record<T>(slot: &mut Option<DarwinError>, result: Result<T, DarwinError>) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(error) => {
            slot.get_or_insert(error);
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::fake::{Call, FakeApi, Sandbox};
    use super::*;

    const ID: &str = "00000000000000000000000000000001";
    const ATTEMPT: Duration = Duration::from_millis(60);

    fn member() -> Sandbox {
        Sandbox::Tagged(ID.into())
    }

    fn attach(api: &FakeApi, root: i32) -> CommandTree<'_, FakeApi> {
        CommandTree::attach(api, Membership::new(ID), root).unwrap()
    }

    /// Cleans up and reaps the root, as the supervisor does.
    fn cleanup(api: &FakeApi, root: i32) -> Result<CleanupOutcome, DarwinError> {
        attach(api, root).cleanup(ATTEMPT, &mut || {
            api.processes
                .borrow_mut()
                .retain(|pid, p| *pid != root || !p.info.zombie);
        })
    }

    fn live(api: &FakeApi) -> Vec<i32> {
        let processes = api.processes.borrow();
        let live = processes.iter().filter(|(_, p)| !p.info.zombie);
        live.map(|(pid, _)| *pid).collect()
    }

    #[test]
    fn every_member_is_stopped_before_any_is_killed() {
        let api = FakeApi::default();
        let bystander = api.spawn(Sandbox::None);
        let root = api.spawn(member());
        for _ in 0..3 {
            api.spawn(member());
        }
        assert_eq!(cleanup(&api, root), Ok(CleanupOutcome::Complete));
        assert_eq!(live(&api), [bystander]);
        let signals: Vec<i32> = api.delivered.borrow().iter().map(|(_, s)| *s).collect();
        assert_eq!(signals[..4], [libc::SIGSTOP; 4]);
        assert_eq!(signals[4..], [libc::SIGKILL; 4]);
    }

    #[test]
    fn members_that_fork_during_the_freeze_are_all_found() {
        let api = FakeApi::default();
        let bystander = api.spawn(Sandbox::None);
        let root = api.spawn(member());
        api.change(root, |p| p.forks_left = 1);
        let busy = api.spawn(member());
        api.change(busy, |p| p.forks_left = 6);
        assert_eq!(cleanup(&api, root), Ok(CleanupOutcome::Complete));
        assert_eq!(live(&api), [bystander]);
        assert!(api.processes.borrow().len() > 3, "nothing forked");
    }

    #[test]
    fn a_member_that_appears_after_the_freeze_is_killed() {
        let api = FakeApi::default();
        let root = api.spawn(member());
        api.after(Call::UserPids, 2, |api| {
            api.spawn(member());
        });
        assert_eq!(cleanup(&api, root), Ok(CleanupOutcome::Complete));
        assert_eq!(live(&api), [0; 0]);
    }

    #[test]
    fn a_reused_pid_receives_no_signal() {
        for calls in 1..=4 {
            let api = FakeApi::default();
            let root = api.spawn(member());
            let child = api.spawn(member());
            api.after(Call::AuditToken, calls, move |api| {
                api.spawn_at(child, Sandbox::None);
            });
            let mut old = attach(&api, root);
            assert_eq!(
                old.cleanup(ATTEMPT, &mut || {}),
                Ok(CleanupOutcome::Complete)
            );
            let process = &api.processes.borrow()[&child];
            assert_eq!(process.signals, [0; 0], "reused after token {calls}");
            assert!(!process.info.zombie);
        }
    }

    #[test]
    fn a_member_that_calls_exec_is_still_signalled() {
        let api = FakeApi::default();
        let root = api.spawn(member());
        for calls in 1..=4 {
            api.after(Call::AuditToken, calls, move |api| api.exec(root));
        }
        assert_eq!(cleanup(&api, root), Ok(CleanupOutcome::Complete));
        assert_eq!(live(&api), [0; 0]);
    }

    #[test]
    fn a_finished_root_does_not_prevent_cleanup() {
        for reaped in [false, true] {
            let api = FakeApi::default();
            let root = api.spawn(member());
            let child = api.spawn(member());
            let mut tree = attach(&api, root);
            if reaped {
                api.processes.borrow_mut().remove(&root);
            } else {
                api.change(root, |p| p.info.zombie = true);
            }
            assert_eq!(
                tree.cleanup(ATTEMPT, &mut || {}),
                Ok(CleanupOutcome::Complete)
            );
            assert!(api.processes.borrow()[&child].info.zombie);
        }
    }

    #[test]
    fn recovery_works_after_the_root_is_gone() {
        let api = FakeApi::default();
        let bystander = api.spawn(Sandbox::None);
        let root = api.spawn(member());
        api.spawn(member());
        let identity = api.processes.borrow()[&root].info.identity;
        // The PID of the root now belongs to another process.
        api.spawn_at(root, Sandbox::None);
        let mut tree = CommandTree::recover(&api, Membership::new(ID), identity);
        assert_eq!(
            tree.cleanup(ATTEMPT, &mut || {}),
            Ok(CleanupOutcome::Complete)
        );
        assert_eq!(live(&api), [bystander, root]);
    }

    #[test]
    fn a_survivor_is_reported_after_two_attempts() {
        let api = FakeApi::default();
        let root = api.spawn(member());
        let child = api.spawn(member());
        api.change(child, |p| p.kills_ignored = u32::MAX);
        let started = Instant::now();
        assert_eq!(
            cleanup(&api, root),
            Ok(CleanupOutcome::Incomplete {
                remaining: vec![child]
            })
        );
        assert!(started.elapsed() >= ATTEMPT * 2);
    }

    #[test]
    fn one_failure_does_not_protect_the_other_members() {
        let api = FakeApi::default();
        let root = api.spawn(member());
        let broken = api.spawn(member());
        api.change(broken, |p| p.token_fails = true);
        api.spawn(member());
        let error = cleanup(&api, root).unwrap_err();
        assert_eq!(error.pid, Some(broken));
        assert_eq!(live(&api), [broken]);
    }

    #[test]
    fn attach_requires_a_live_tagged_root() {
        let api = FakeApi::default();
        let plain = api.spawn(Sandbox::None);
        let dead = api.spawn(member());
        api.change(dead, |p| p.info.zombie = true);
        for pid in [plain, dead, 99_999] {
            assert!(CommandTree::attach(&api, Membership::new(ID), pid).is_err());
        }
    }
}
