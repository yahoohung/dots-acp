//! Nonblocking, cancellable PTY I/O and terminal rendering.
//!
//! Read and write on the same owned master descriptor. Draining terminal
//! output while pasting avoids a full-duplex pipe deadlock.

use crate::readiness::EntryRetry;
use portable_pty::MasterPty;
use std::{
    io,
    os::fd::RawFd,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

const TICK: Duration = Duration::from_millis(100);
pub(crate) fn write_budget(bytes: usize) -> Duration {
    Duration::from_secs(15 + (bytes / 16_384).min(45) as u64)
}
const ROWS: u16 = 180;
pub(crate) const COLS: u16 = 768;
const HISTORY: usize = 640;

pub struct PtyIo {
    _master: Box<dyn MasterPty + Send>,
    fd: RawFd,
    screen: vt100::Parser,
    pub(crate) entry: EntryRetry,
    pub(crate) deadline: Option<Instant>,
}

impl PtyIo {
    pub fn new(master: Box<dyn MasterPty + Send>) -> io::Result<Self> {
        let fd = master
            .as_raw_fd()
            .ok_or_else(|| io::Error::other("PTY has no Unix descriptor"))?;
        // SAFETY: the master owns fd for the lifetime of this object; no other
        // reader or writer is opened. fcntl only updates its I/O flags.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            _master: master,
            fd,
            entry: EntryRetry::Disabled,
            deadline: None,
            screen: vt100::Parser::new(ROWS, COLS, HISTORY),
        })
    }

    fn check(cancel: &AtomicBool) -> io::Result<()> {
        if cancel.load(Ordering::Acquire) {
            Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"))
        } else {
            Ok(())
        }
    }

    fn poll(&self, wanted: i16, deadline: Instant, cancel: &AtomicBool) -> io::Result<i16> {
        loop {
            Self::check(cancel)?;
            if self.deadline.is_some_and(|end| Instant::now() >= end) {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let deadline = self.deadline.map_or(deadline, |end| end.min(deadline));
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(0);
            }
            let millis = remaining.min(TICK).as_millis().max(1) as i32;
            let mut entry = libc::pollfd {
                fd: self.fd,
                events: wanted,
                revents: 0,
            };
            // SAFETY: entry points to one initialized pollfd; fd is owned by
            // this instance. Timeout is finite and cancellation is rechecked.
            let count = unsafe { libc::poll(&mut entry, 1, millis) };
            if count < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
            if count > 0 {
                if entry.revents & libc::POLLNVAL != 0 {
                    return Err(io::Error::other("Invalid PTY descriptor"));
                }
                return Ok(entry.revents);
            }
        }
    }

    fn drain_once(&mut self) -> io::Result<()> {
        let mut bytes = [0u8; 16384];
        // SAFETY: buffer is valid and writable, fd is nonblocking and owned.
        let count = unsafe { libc::read(self.fd, bytes.as_mut_ptr().cast(), bytes.len()) };
        if count > 0 {
            let data = &bytes[..count as usize];
            self.screen.process(data);
            if self.entry != EntryRetry::Disabled {
                let rows = self.rows();
                self.entry.observe(data, &rows);
            }
            return Ok(());
        }
        if count == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "native CLI closed",
            ));
        }
        let error = io::Error::last_os_error();
        if matches!(
            error.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
        ) {
            Ok(())
        } else {
            Err(error)
        }
    }

    // Entry keys must not follow an unread change to the verified screen.
    // A changed screen invalidates the decision. Never drain it and press Enter.
    // Ok(false) asks the caller to verify a new frame within its original deadline.
    pub fn entry_key(&mut self, key: &[u8], cancel: &AtomicBool) -> io::Result<bool> {
        let events = self.poll(libc::POLLIN | libc::POLLOUT, Instant::now() + TICK, cancel)?;
        if events & (libc::POLLHUP | libc::POLLERR) != 0 {
            return Err(io::Error::other("Native CLI closed before entry"));
        }
        if events != libc::POLLOUT {
            return Ok(false);
        }
        Self::check(cancel)?;
        // SAFETY: same owned nonblocking descriptor as write(). Only a complete
        // short key sequence is accepted, with no partial-write continuation.
        let n = unsafe { libc::write(self.fd, key.as_ptr().cast(), key.len()) };
        if n != key.len() as isize {
            return Err(io::Error::other("Incomplete native entry"));
        }
        Ok(true)
    }

    pub fn write(&mut self, mut data: &[u8], cancel: &AtomicBool) -> io::Result<()> {
        let deadline = Instant::now() + write_budget(data.len());
        while !data.is_empty() {
            let events = self.poll(libc::POLLIN | libc::POLLOUT, deadline, cancel)?;
            if events == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "PTY write timed out",
                ));
            }
            if events & libc::POLLIN != 0 {
                self.drain_once()?;
            }
            if events & (libc::POLLHUP | libc::POLLERR) != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "native CLI closed",
                ));
            }
            Self::check(cancel)?;
            if events & libc::POLLOUT != 0 {
                let slice = &data[..data.len().min(16384)];
                // SAFETY: slice remains valid for this nonblocking syscall.
                let count = unsafe { libc::write(self.fd, slice.as_ptr().cast(), slice.len()) };
                if count > 0 {
                    data = &data[count as usize..];
                } else if count == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "PTY write returned zero",
                    ));
                } else {
                    let error = io::Error::last_os_error();
                    if !matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) {
                        return Err(error);
                    }
                }
            }
        }
        Ok(())
    }

    pub fn read(&mut self, window: Duration, cancel: &AtomicBool) -> io::Result<()> {
        let deadline = Instant::now() + window;
        loop {
            let events = self.poll(libc::POLLIN, deadline, cancel)?;
            if events == 0 {
                return Ok(());
            }
            if events & libc::POLLIN != 0 {
                self.drain_once()?;
                continue;
            }
            if events & (libc::POLLHUP | libc::POLLERR) != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "native CLI closed",
                ));
            }
        }
    }
    pub fn rows(&self) -> Vec<String> {
        self.screen.screen().rows(0, COLS).collect()
    }
    pub(crate) fn draft_rows(&self) -> Vec<String> {
        let mut rows = Vec::new();
        let mut wrapped = false;
        append_rows(&mut rows, &mut wrapped, self.screen.screen(), ROWS as usize);
        rows
    }
    pub fn history_rows(&mut self) -> Vec<String> {
        // Join only explicit VT soft wraps, also across scrollback page boundaries.
        let mut history: Vec<String> = Vec::new();
        let mut wrapped = false;
        let mut offset = HISTORY;
        while offset > 0 {
            self.screen.screen_mut().set_scrollback(offset);
            let actual = self.screen.screen().scrollback();
            if actual == 0 {
                break;
            }
            let count = actual.min(ROWS as usize);
            append_rows(&mut history, &mut wrapped, self.screen.screen(), count);
            offset = actual.saturating_sub(count);
        }
        self.screen.screen_mut().set_scrollback(0);
        append_rows(
            &mut history,
            &mut wrapped,
            self.screen.screen(),
            ROWS as usize,
        );
        history
    }
}

fn append_rows(
    history: &mut Vec<String>,
    wrapped: &mut bool,
    screen: &vt100::Screen,
    count: usize,
) {
    for (i, row) in screen.rows(0, COLS).take(count).enumerate() {
        if let Some(previous) = history.last_mut().filter(|_| *wrapped) {
            previous.push_str(&row);
        } else {
            history.push(row);
        }
        *wrapped = screen.row_wrapped(i as u16);
    }
}
