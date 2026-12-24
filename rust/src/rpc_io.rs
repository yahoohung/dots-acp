//! ACP stdio I/O. Broken output is a connection failure, not a successful send.

use serde_json::{json, Value};
use std::{
    io::{self, BufRead, Read, Write},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver},
        Mutex,
    },
    thread,
    time::{Duration, Instant},
};

pub struct Output<W> {
    writer: Mutex<W>,
    failed: AtomicBool,
}
impl<W: Write> Output<W> {
    pub fn new(writer: W) -> Self {
        Self {
            writer: Mutex::new(writer),
            failed: AtomicBool::new(false),
        }
    }
    pub fn failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }
    pub fn send(&self, mut value: Value) -> io::Result<()> {
        if self.failed() {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "ACP output closed",
            ));
        }
        value["jsonrpc"] = json!("2.0");
        let mut bytes = serde_json::to_vec(&value)?;
        bytes.push(b'\n');
        let result = match self.writer.lock() {
            Ok(mut writer) => {
                if self.failed() {
                    Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "ACP output closed",
                    ))
                } else {
                    let result = writer.write_all(&bytes).and_then(|_| writer.flush());
                    if result.is_err() {
                        self.failed.store(true, Ordering::Release);
                    }
                    result
                }
            }
            Err(_) => Err(io::Error::other("ACP output lock unavailable")),
        };
        if result.is_err() {
            self.failed.store(true, Ordering::Release);
        }
        result
    }
}

type Frame<T> = (io::Result<T>, Option<mpsc::Sender<()>>);

/// Read frames on a bounded channel so a failed writer is observed even if
/// the client leaves stdin open. The only blocked thread is the reader;
/// when the process exits its OS descriptor closes.
pub fn input_frames<R: BufRead + Send + 'static, T: Send + 'static>(
    mut input: R,
    max: usize,
    decode: impl Fn(Vec<u8>) -> Option<T> + Send + 'static,
) -> Receiver<Frame<T>> {
    // Leave room for small pipelined requests ahead of a control frame.
    // Only one large payload may wait in the channel at a time. Dropping
    // its sender on dequeue releases the reader for the next large frame.
    let (tx, rx) = mpsc::sync_channel(64);
    let mut large: Option<Receiver<()>> = None;
    thread::spawn(move || loop {
        let mut raw = Vec::new();
        let result = (&mut input)
            .take((max + 1) as u64)
            .read_until(b'\n', &mut raw)
            .map(|_| raw);
        let stop = match &result {
            Ok(bytes) => bytes.is_empty() || bytes.len() > max,
            Err(_) => true,
        };
        let guard = if result.as_ref().is_ok_and(|b| b.len() > 65536) {
            if let Some(previous) = large.take() {
                let _ = previous.recv();
            }
            let (release, wait) = mpsc::channel();
            large = Some(wait);
            Some(release)
        } else {
            None
        };
        let frame = match result {
            Ok(bytes) if bytes.is_empty() => break,
            Ok(bytes) => decode(bytes).map(Ok),
            Err(e) => Some(Err(e)),
        };
        if frame.is_some_and(|f| tx.send((f, guard)).is_err()) || stop {
            break;
        }
    });
    rx
}

/// A single framed stdout write has a finite deadline. This is only used by
/// the production stdio command, not by the in-memory server fixtures.
pub struct BoundedStdout;
impl BoundedStdout {
    pub fn new() -> io::Result<Self> {
        let fd = libc::STDOUT_FILENO;
        // SAFETY: this process owns its stdout write endpoint; no other stdout
        // writer is used after entering ACP mode.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self)
    }
}
impl Write for BoundedStdout {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let fd = libc::STDOUT_FILENO;
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut total = 0;
        while total < bytes.len() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "ACP output timed out",
                ));
            }
            let mut event = libc::pollfd {
                fd,
                events: libc::POLLOUT,
                revents: 0,
            };
            // SAFETY: event is one initialized pollfd and bytes remains valid
            // throughout the nonblocking write.
            let ready =
                unsafe { libc::poll(&mut event, 1, remaining.as_millis().clamp(1, 100) as i32) };
            if ready < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            if ready == 0 {
                continue;
            }
            if event.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "ACP output closed",
                ));
            }
            if event.revents & libc::POLLOUT != 0 {
                let data = &bytes[total..];
                let written = unsafe { libc::write(fd, data.as_ptr().cast(), data.len()) };
                if written > 0 {
                    total += written as usize;
                } else if written == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "ACP output write zero",
                    ));
                } else {
                    let e = io::Error::last_os_error();
                    if !matches!(
                        e.kind(),
                        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                    ) {
                        return Err(e);
                    }
                }
            }
        }
        Ok(total)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
