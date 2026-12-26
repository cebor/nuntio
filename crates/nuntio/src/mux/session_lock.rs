//! Which startup sessions are on screen, across all windows: a pane that
//! shows one holds a shared lock on a file in the cache directory. The OS
//! releases it when the process dies, so a crash leaves nothing behind.

use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::Path;

use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};

use super::{MuxPane, Target};

/// Held by a pane that shows a startup session, until it is dropped.
pub struct SessionLock(File);

impl Drop for SessionLock {
    /// Closing the file releases the lock too, but Windows may take its
    /// time, and a process forked just now still has the file open.
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// What [`claim`] found.
pub enum Claim {
    /// No other window shows it. `None`: no lock could be made.
    Free(Option<SessionLock>),
    /// A pane of another window shows it.
    OpenElsewhere,
}

/// Take the startup session `mux` for a pane of this window, unless a pane
/// of another window already shows it.
pub fn claim(mux: &MuxPane) -> Claim {
    match in_cache(|dir| claim_in(dir, mux)) {
        Some(Some(lock)) => Claim::Free(Some(lock)),
        Some(None) => Claim::OpenElsewhere,
        None => Claim::Free(None),
    }
}

/// Mark the startup session `mux` as shown by a pane of this window,
/// whether or not another window shows it too.
pub fn hold(mux: &MuxPane) -> Option<SessionLock> {
    in_cache(|dir| hold_in(dir, mux))
}

/// `lock` in the directory of the lock files; `None` if that fails.
fn in_cache<T>(lock: impl FnOnce(&Path) -> io::Result<T>) -> Option<T> {
    let result = nuntio_config::cache_dir()
        .ok_or_else(|| io::Error::other("no cache directory"))
        .and_then(|dir| lock(&dir.join("sessions")));
    match result {
        Ok(lock) => Some(lock),
        Err(err) => {
            tracing::warn!("cannot lock the multiplexer session: {err}");
            None
        }
    }
}

/// `None`: another pane holds the session.
fn claim_in(dir: &Path, mux: &MuxPane) -> io::Result<Option<SessionLock>> {
    // One window at a time: of two that start together, the second must see
    // the first one's shared lock.
    let gate = open(dir, "gate.lock")?;
    gate.lock()?;
    let file = open(dir, &file_name(mux))?;
    match file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Ok(None),
        Err(TryLockError::Error(err)) => return Err(err),
    }
    // Locking a file that is already locked is unspecified, so unlock first.
    file.unlock()?;
    file.lock_shared()?;
    Ok(Some(SessionLock(file)))
}

/// Waits at most for the short exclusive lock in [`claim_in`].
fn hold_in(dir: &Path, mux: &MuxPane) -> io::Result<SessionLock> {
    let file = open(dir, &file_name(mux))?;
    file.lock_shared()?;
    Ok(SessionLock(file))
}

/// Open the lock file `name`. The files are never deleted: two windows
/// could then hold locks on different files of the same name.
fn open(dir: &Path, name: &str) -> io::Result<File> {
    std::fs::create_dir_all(dir)?;
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(name))
}

/// The lock file of the startup session of `mux`'s tool in its target.
fn file_name(mux: &MuxPane) -> String {
    let encode = |text| utf8_percent_encode(text, NON_ALPHANUMERIC);
    let tool = mux.tool.name();
    match &mux.target {
        Target::Local => format!("{tool}.lock"),
        Target::Wsl(distro) => {
            let name = encode(&distro.name);
            match &distro.user {
                Some(user) => format!("{tool}-{name}@{}.lock", encode(user)),
                None => format!("{tool}-{name}.lock"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Barrier;

    use nuntio_config::testutil::TempDir;

    use super::*;
    use crate::mux::Tool;
    use crate::wsl::Distro;

    fn herdr() -> MuxPane {
        MuxPane::startup(Tool::Herdr, Target::Local)
    }

    #[test]
    fn a_session_is_claimed_once_until_released() {
        let dir = TempDir::new("session-claim");
        let first = claim_in(&dir, &herdr()).unwrap();
        assert!(first.is_some());
        assert!(claim_in(&dir, &herdr()).unwrap().is_none());
        drop(first);
        assert!(claim_in(&dir, &herdr()).unwrap().is_some());
    }

    #[test]
    fn a_mirror_keeps_the_session_taken() {
        let dir = TempDir::new("session-hold");
        let first = claim_in(&dir, &herdr()).unwrap();
        assert!(first.is_some());
        let mirror = hold_in(&dir, &herdr()).unwrap();
        drop(first);
        assert!(claim_in(&dir, &herdr()).unwrap().is_none());
        drop(mirror);
        assert!(claim_in(&dir, &herdr()).unwrap().is_some());
    }

    #[test]
    fn tools_and_targets_are_independent() {
        let dir = TempDir::new("session-targets");
        let wsl = |user: Option<&str>| {
            Target::Wsl(Distro {
                name: "d".to_owned(),
                user: user.map(str::to_owned),
            })
        };
        let mut held = Vec::new();
        for tool in [Tool::Herdr, Tool::Tmux] {
            for target in [Target::Local, wsl(None), wsl(Some("u"))] {
                let mux = MuxPane::startup(tool, target);
                let lock = claim_in(&dir, &mux).unwrap();
                assert!(lock.is_some(), "{mux:?}");
                held.push(lock);
            }
        }
    }

    #[test]
    fn of_windows_starting_together_one_gets_the_session() {
        let dir = TempDir::new("session-race");
        let start = Barrier::new(8);
        let locks: Vec<_> = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        start.wait();
                        claim_in(&dir, &herdr()).unwrap()
                    })
                })
                .collect();
            threads.into_iter().map(|t| t.join().unwrap()).collect()
        });
        assert_eq!(locks.iter().flatten().count(), 1);
    }
}
