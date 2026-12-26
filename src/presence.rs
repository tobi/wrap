//! Who is inside a folder's VM.
//!
//! Every session and file method holds a shared lock while it runs, and the
//! last one out stops the VM. A second lock, the gate, serializes entering and
//! leaving, so nobody joins a VM that is being stopped. The kernel drops both
//! when a process dies, however it dies.

use std::{
    fs::{self, File},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};

/// Held while entering or leaving.
pub(crate) struct Gate(#[allow(dead_code)] File);

pub(crate) struct Presence {
    dir: PathBuf,
    inside: File,
}

impl Presence {
    /// Comes in. The gate is returned closed: keep it until the VM is up.
    /// `waiting` is called when another `wrap` holds it.
    pub(crate) fn join(dir: &Path, waiting: impl FnOnce()) -> Result<(Self, Gate)> {
        fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        let gate = close_gate(dir, waiting)?;
        let inside = lock_file(&dir.join("inside"))?;
        inside.lock_shared().context("join the folder's VM")?;
        let presence = Self {
            dir: dir.to_path_buf(),
            inside,
        };
        Ok((presence, gate))
    }

    /// Whether anyone else is inside. Call with the gate closed.
    pub(crate) fn others(&self) -> Result<bool> {
        self.inside.unlock().context("check who else is inside")?;
        let alone = self.inside.try_lock().is_ok();
        if alone {
            self.inside.unlock().context("check who else is inside")?;
        }
        self.inside.lock_shared().context("join the folder's VM")?;
        Ok(!alone)
    }

    /// A session owns the VM's life: the last one out stops it. File methods
    /// alone never do, so theirs stays up for the next one.
    pub(crate) fn stop_when_empty(&self) -> Result<()> {
        fs::write(self.dir.join(STOP_WHEN_EMPTY), "").context("record the session")
    }

    /// Goes out. Returns the closed gate when the caller was the last one and
    /// must stop the VM before letting go of it.
    pub(crate) fn leave(self) -> Result<Option<Gate>> {
        let gate = close_gate(&self.dir, || {})?;
        self.inside.unlock().context("leave the folder's VM")?;
        if self.inside.try_lock().is_err() {
            return Ok(None);
        }
        let stop = fs::remove_file(self.dir.join(STOP_WHEN_EMPTY)).is_ok();
        Ok(stop.then_some(gate))
    }
}

const STOP_WHEN_EMPTY: &str = "stop-when-empty";

fn lock_file(path: &Path) -> Result<File> {
    File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .with_context(|| format!("open {}", path.display()))
}

fn close_gate(dir: &Path, waiting: impl FnOnce()) -> Result<Gate> {
    let gate = lock_file(&dir.join("gate"))?;
    if gate.try_lock().is_err() {
        waiting();
        gate.lock()
            .context("wait for another wrap in this folder")?;
    }
    Ok(Gate(gate))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("wrap-presence-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn session(dir: &Path) -> Presence {
        let (presence, _gate) = Presence::join(dir, || {}).unwrap();
        presence.stop_when_empty().unwrap();
        presence
    }

    fn method(dir: &Path) -> Presence {
        Presence::join(dir, || {}).unwrap().0
    }

    #[test]
    fn only_the_last_session_out_stops_the_vm() {
        let dir = dir("sessions");
        let first = session(&dir);
        let second = session(&dir);
        assert!(second.others().unwrap());
        assert!(second.leave().unwrap().is_none(), "the first is still in");
        assert!(!first.others().unwrap());
        assert!(first.leave().unwrap().is_some());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_method_outliving_the_sessions_stops_the_vm_and_one_alone_does_not() {
        let dir = dir("methods");
        assert!(method(&dir).leave().unwrap().is_none(), "no session ever");
        let shell = session(&dir);
        let read = method(&dir);
        assert!(shell.leave().unwrap().is_none(), "the method is still in");
        assert!(read.leave().unwrap().is_some());
        assert!(method(&dir).leave().unwrap().is_none());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_session_that_died_does_not_keep_the_vm_up() {
        let dir = dir("died");
        drop(session(&dir));
        assert!(session(&dir).leave().unwrap().is_some());
        fs::remove_dir_all(dir).unwrap();
    }
}
