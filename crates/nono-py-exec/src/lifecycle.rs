//! `status.json`: the state of one execution, for a runner that outlives the caller.

use std::{
    fmt, fs,
    io::{self, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU32, Ordering},
};

use serde::{Deserialize, Serialize};

use crate::protocol::ProcessIdentity;

pub const STATUS_FILE: &str = "status.json";
/// Each update is written here and then renamed to [`STATUS_FILE`].
pub const NEXT_FILE: &str = ".status.json.next";
const STATUS_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LifecycleState {
    Starting,
    Running,
    Cleaning,
    Succeeded,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LifecycleStatus {
    pub version: u32,
    pub execution_id: String,
    pub state: LifecycleState,
    pub supervisor: ProcessIdentity,
    pub child: Option<ProcessIdentity>,
    pub error: Option<String>,
}

#[derive(Debug)]
pub enum LifecycleError {
    Directory(PathBuf, String),
    AlreadyClaimed(PathBuf),
    Io(PathBuf, io::Error),
}

impl fmt::Display for LifecycleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Directory(path, reason) => {
                write!(f, "lifecycle_dir {} {reason}", path.display())
            }
            Self::AlreadyClaimed(path) => write!(
                f,
                "{} already exists; each execution needs its own lifecycle_dir",
                path.display()
            ),
            Self::Io(path, error) => write!(f, "could not write {}: {error}", path.display()),
        }
    }
}

impl std::error::Error for LifecycleError {}

/// Rejects a directory where another user could replace the status, or that another
/// user could replace itself by renaming it or one of its parents.
pub fn check_directory(dir: &Path) -> Result<(), LifecycleError> {
    let reject = |reason: &str| Err(LifecycleError::Directory(dir.into(), reason.into()));
    let metadata = match fs::symlink_metadata(dir) {
        Ok(metadata) => metadata,
        Err(error) => return reject(&format!("is not accessible: {error}")),
    };
    // SAFETY: geteuid has no preconditions.
    let user = unsafe { libc::geteuid() };
    if !metadata.is_dir() {
        reject("is not a directory")
    } else if metadata.uid() != user {
        reject("belongs to another user")
    } else if metadata.mode() & 0o022 != 0 {
        reject("is writable by its group or by others")
    } else if let Some(reason) = granted_by_list(dir, Grant::Anything) {
        reject(&reason)
    } else {
        let resolved = dir
            .canonicalize()
            .map_err(|error| LifecycleError::Io(dir.into(), error))?;
        for parent in resolved.ancestors().skip(1) {
            if let Some(reason) = replaceable_through(parent, user) {
                let parent = parent.display();
                return reject(&format!("can be replaced, because {parent} {reason}"));
            }
        }
        Ok(())
    }
}

/// Why another user could rename an entry of `parent`. The entry itself must belong
/// to `user` or to root, which holds when this accepts each directory of a path.
fn replaceable_through(parent: &Path, user: u32) -> Option<String> {
    let metadata = match fs::symlink_metadata(parent) {
        Ok(metadata) => metadata,
        Err(error) => return Some(format!("is not accessible: {error}")),
    };
    // With the sticky bit, only the owner of an entry or of `parent` can rename it.
    let sticky = metadata.mode() & 0o1000 != 0;
    if metadata.uid() != user && metadata.uid() != 0 {
        Some("belongs to another user".into())
    } else if metadata.mode() & 0o022 != 0 && !sticky {
        Some("is writable by its group or by others".into())
    } else {
        granted_by_list(parent, Grant::Replacement)
    }
}

/// What an access control list must not grant.
#[derive(Clone, Copy)]
enum Grant {
    Anything,
    /// Access that is enough to rename the directory or an entry of it.
    Replacement,
}

#[cfg(target_os = "macos")]
fn granted_by_list(dir: &Path, grant: Grant) -> Option<String> {
    let permissions = match grant {
        Grant::Anything => u64::MAX,
        Grant::Replacement => crate::darwin::ACL_REPLACEMENT,
    };
    match crate::darwin::acl_grants(dir, permissions) {
        Ok(false) => None,
        Ok(true) => {
            Some("has an access control list that grants access; `chmod -N` removes it".into())
        }
        Err(error) => Some(format!(
            "has an access control list that cannot be read: {error}"
        )),
    }
}

/// Only macOS uses the status file.
#[cfg(not(target_os = "macos"))]
fn granted_by_list(_: &Path, _: Grant) -> Option<String> {
    None
}

/// Owns the status file of one execution.
#[derive(Debug)]
pub struct LifecycleWriter {
    dir: PathBuf,
    status: LifecycleStatus,
}

impl LifecycleWriter {
    /// Creates the status file, and fails when it exists. A runner can create the
    /// same file first to prevent the command from starting.
    pub fn claim(
        dir: &Path,
        execution_id: &str,
        supervisor: ProcessIdentity,
    ) -> Result<Self, LifecycleError> {
        check_directory(dir)?;
        let resolved = dir
            .canonicalize()
            .map_err(|error| LifecycleError::Io(dir.into(), error))?;
        let writer = Self {
            dir: resolved,
            status: LifecycleStatus {
                version: STATUS_VERSION,
                execution_id: execution_id.into(),
                state: LifecycleState::Starting,
                supervisor,
                child: None,
                error: None,
            },
        };
        // Linking a complete file never shows a partial document to a reader.
        // Another supervisor can attempt the same claim, so the name must be unique.
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let temporary = format!(".{STATUS_FILE}.{}.{number}", std::process::id());
        writer.publish(&temporary, |temporary, target| {
            let linked = fs::hard_link(temporary, target);
            let _ = fs::remove_file(temporary);
            linked
        })?;
        Ok(writer)
    }

    /// The resolved directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Replaces the status. `None` keeps the child from an earlier call.
    pub fn write(
        &mut self,
        state: LifecycleState,
        child: Option<ProcessIdentity>,
        error: Option<&str>,
    ) -> Result<(), LifecycleError> {
        self.status.state = state;
        self.status.child = child.or(self.status.child);
        self.status.error = error.map(Into::into);
        self.publish(NEXT_FILE, |temporary, target| fs::rename(temporary, target))
    }

    fn publish(
        &self,
        temporary: &str,
        place: impl FnOnce(&Path, &Path) -> io::Result<()>,
    ) -> Result<(), LifecycleError> {
        let target = self.dir.join(STATUS_FILE);
        let temporary = self.dir.join(temporary);
        let document = serde_json::to_vec(&self.status)
            .map_err(|error| LifecycleError::Io(target.clone(), error.into()))?;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)
            .map_err(|error| LifecycleError::Io(temporary.clone(), error))?;
        // From here on the temporary file is this writer's own and can be removed.
        let result = file
            .write_all(&document)
            .and_then(|()| place(&temporary, &target));
        result.map_err(|error| {
            let _ = fs::remove_file(&temporary);
            match error.kind() {
                io::ErrorKind::AlreadyExists => LifecycleError::AlreadyClaimed(target),
                _ => LifecycleError::Io(target, error),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use std::{
        os::unix::fs::{PermissionsExt, symlink},
        sync::atomic::{AtomicU32, Ordering},
        thread,
    };

    use super::*;

    const SUPERVISOR: ProcessIdentity = identity(10);
    const CHILD: ProcessIdentity = identity(11);

    const fn identity(pid: i32) -> ProcessIdentity {
        ProcessIdentity {
            pid,
            unique_id: pid as u64,
            start_sec: 1,
            start_usec: 2,
        }
    }

    struct Dir(PathBuf);

    impl Dir {
        fn new() -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let name = format!(
                "nono-lifecycle-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            let dir = Self(std::env::temp_dir().join(name));
            fs::create_dir(&dir.0).unwrap();
            dir.mode(0o700);
            dir
        }

        fn mode(&self, mode: u32) {
            fs::set_permissions(&self.0, fs::Permissions::from_mode(mode)).unwrap();
        }

        fn status(&self) -> LifecycleStatus {
            serde_json::from_slice(&fs::read(self.0.join(STATUS_FILE)).unwrap()).unwrap()
        }

        fn files(&self) -> usize {
            fs::read_dir(&self.0).unwrap().count()
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn each_write_replaces_the_state_and_keeps_the_child() {
        let dir = Dir::new();
        let mut writer = LifecycleWriter::claim(&dir.0, "id", SUPERVISOR).unwrap();
        assert_eq!(dir.status().state, LifecycleState::Starting);
        assert_eq!(dir.status().child, None);

        writer
            .write(LifecycleState::Running, Some(CHILD), None)
            .unwrap();
        writer
            .write(LifecycleState::Failed, None, Some("reason"))
            .unwrap();
        assert_eq!(
            dir.status(),
            LifecycleStatus {
                version: STATUS_VERSION,
                execution_id: "id".into(),
                state: LifecycleState::Failed,
                supervisor: SUPERVISOR,
                child: Some(CHILD),
                error: Some("reason".into()),
            }
        );
        assert_eq!(dir.files(), 1, "a temporary file remains");
    }

    #[test]
    fn an_existing_status_is_never_replaced_by_a_claim() {
        let dir = Dir::new();
        fs::write(dir.0.join(STATUS_FILE), "runner").unwrap();
        assert!(matches!(
            LifecycleWriter::claim(&dir.0, "id", SUPERVISOR),
            Err(LifecycleError::AlreadyClaimed(_))
        ));
        assert_eq!(fs::read(dir.0.join(STATUS_FILE)).unwrap(), b"runner");
        assert_eq!(dir.files(), 1);
    }

    #[test]
    fn a_file_of_someone_else_survives_a_failed_write() {
        let dir = Dir::new();
        let mut writer = LifecycleWriter::claim(&dir.0, "id", SUPERVISOR).unwrap();
        let next = dir.0.join(NEXT_FILE);
        fs::write(&next, "other").unwrap();
        let error = writer
            .write(LifecycleState::Failed, None, None)
            .unwrap_err()
            .to_string();
        assert!(error.contains(NEXT_FILE), "{error}");
        assert_eq!(fs::read(next).unwrap(), b"other");
    }

    #[test]
    fn only_one_concurrent_claim_succeeds() {
        for _ in 0..20 {
            let dir = Dir::new();
            let winners = thread::scope(|scope| {
                let claims: Vec<_> = (0..4)
                    .map(|_| {
                        scope.spawn(|| LifecycleWriter::claim(&dir.0, "id", SUPERVISOR).is_ok())
                    })
                    .collect();
                let results = claims.into_iter().map(|claim| claim.join().unwrap());
                results.filter(|won| *won).count()
            });
            assert_eq!(winners, 1);
            assert_eq!(dir.status().state, LifecycleState::Starting);
        }
    }

    #[test]
    fn a_directory_that_others_can_change_is_rejected() {
        let dir = Dir::new();
        for mode in [0o770, 0o707, 0o722] {
            dir.mode(mode);
            assert!(check_directory(&dir.0).is_err(), "{mode:o}");
            assert!(LifecycleWriter::claim(&dir.0, "id", SUPERVISOR).is_err());
        }
        dir.mode(0o755);
        assert!(check_directory(&dir.0).is_ok());

        let link = dir.0.join("link");
        symlink(&dir.0, &link).unwrap();
        assert!(check_directory(&link).is_err());
        assert!(check_directory(&dir.0.join("missing")).is_err());
        fs::write(dir.0.join("file"), "").unwrap();
        assert!(check_directory(&dir.0.join("file")).is_err());
    }

    #[test]
    fn a_private_directory_that_others_can_move_is_rejected() {
        let outer = Dir::new();
        let private = outer.0.join("between/private");
        fs::create_dir_all(&private).unwrap();
        for path in [private.parent().unwrap(), &private] {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        check_directory(&private).unwrap();

        for mode in [0o777, 0o770] {
            outer.mode(mode);
            let error = check_directory(&private).unwrap_err().to_string();
            let outer = outer.0.canonicalize().unwrap();
            assert!(error.contains(&format!("{} ", outer.display())), "{error}");
            assert!(LifecycleWriter::claim(&private, "id", SUPERVISOR).is_err());
        }
        // The sticky bit, as on /tmp, lets only the owner move an entry.
        outer.mode(0o1777);
        check_directory(&private).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn an_access_control_list_that_grants_access_is_rejected() {
        let dir = Dir::new();
        let chmod = |arguments: &[&str]| {
            let mut command = std::process::Command::new("/bin/chmod");
            let status = command.args(arguments).arg(&dir.0).status().unwrap();
            assert!(status.success(), "{arguments:?}");
        };
        // Home directories have this entry by default.
        chmod(&["+a", "everyone deny delete"]);
        check_directory(&dir.0).unwrap();

        chmod(&["+a", "everyone allow add_file,delete_child"]);
        assert!(check_directory(&dir.0).is_err());
        assert!(LifecycleWriter::claim(&dir.0, "id", SUPERVISOR).is_err());
        assert_eq!(dir.files(), 0);

        chmod(&["-N"]);
        check_directory(&dir.0).unwrap();

        // On a parent, only the right to rename matters.
        let private = dir.0.join("private");
        fs::create_dir(&private).unwrap();
        fs::set_permissions(&private, fs::Permissions::from_mode(0o700)).unwrap();
        chmod(&["+a", "everyone allow list,search,add_file"]);
        check_directory(&private).unwrap();
        for permission in ["delete", "delete_child", "writesecurity", "chown"] {
            chmod(&["-N"]);
            chmod(&["+a", &format!("everyone allow {permission}")]);
            assert!(check_directory(&private).is_err(), "{permission}");
        }
        chmod(&["-N"]);
    }
}
