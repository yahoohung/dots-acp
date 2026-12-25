//! Per-user state files and transport locking. No model or scheduling policy.

use crate::framing::Correlation;
use serde_json::json;
use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::{
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
        io::AsRawFd,
    },
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

fn denied() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, "Unsafe private state")
}
fn own_private(meta: &fs::Metadata) -> bool {
    meta.uid() == unsafe { libc::getuid() } && meta.mode() & 0o077 == 0
}
pub fn private_dir(path: &Path) -> io::Result<()> {
    if !path.is_absolute() {
        return Err(denied());
    }
    DirBuilder::new().recursive(true).mode(0o700).create(path)?;
    let m = fs::symlink_metadata(path)?;
    if !m.is_dir() || !own_private(&m) {
        return Err(denied());
    }
    Ok(())
}
pub fn private_open(path: &Path, write: bool, create: bool, append: bool) -> io::Result<File> {
    let f = OpenOptions::new()
        .read(true)
        .write(write)
        .create(create)
        .append(append)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)?;
    let m = f.metadata()?;
    if !m.is_file() || !own_private(&m) {
        return Err(denied());
    }
    Ok(f)
}
#[derive(Clone, Debug)]
pub struct State {
    pub root: PathBuf,
}
impl State {
    pub fn open(root: PathBuf) -> io::Result<Self> {
        private_dir(&root)?;
        Ok(Self { root })
    }
    pub fn journal(&self) -> PathBuf {
        self.root.join("composer-sends.sqlite")
    }
    pub fn read_active(&self) -> Option<Correlation> {
        self.checked_active().ok().flatten()
    }
    pub(crate) fn checked_active(&self) -> io::Result<Option<Correlation>> {
        let f = match private_open(&self.root.join("active-turn.json"), false, false, false) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            other => other?,
        };
        let invalid = || io::Error::new(io::ErrorKind::InvalidData, "Invalid native turn marker");
        let mut raw = Vec::new();
        f.take(1025).read_to_end(&mut raw)?;
        if raw.len() > 1024 {
            return Err(invalid());
        }
        let v: serde_json::Value = serde_json::from_slice(&raw).map_err(|_| invalid())?;
        Correlation::new(
            v["head"].as_str().ok_or_else(invalid)?,
            v["tail"].as_str().ok_or_else(invalid)?,
        )
        .map(Some)
        .ok_or_else(invalid)
    }
    pub fn mark_active(&self, c: &Correlation) -> io::Result<()> {
        let mut temp = tempfile::NamedTempFile::new_in(&self.root)?;
        serde_json::to_writer(&mut temp, &json!({"head":c.head,"tail":c.tail}))?;
        temp.flush()?;
        temp.as_file().sync_all()?;
        temp.persist(self.root.join("active-turn.json"))
            .map_err(|e| e.error)?;
        Ok(())
    }
    pub fn clear_active(&self, c: &Correlation) -> io::Result<()> {
        if self.checked_active()?.as_ref() == Some(c) {
            fs::remove_file(self.root.join("active-turn.json"))?;
        }
        Ok(())
    }
    pub fn acquire(&self, cancel: &AtomicBool, deadline: Instant, wait: bool) -> io::Result<File> {
        let lock = private_open(&self.root.join(".busy"), true, true, false)?;
        loop {
            if cancel.load(Ordering::Acquire) {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "Cancelled before submit",
                ));
            }
            if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Ok(lock);
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::WouldBlock {
                return Err(err);
            }
            if !wait {
                return Err(err);
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Timed out waiting for terminal",
                ));
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
}
