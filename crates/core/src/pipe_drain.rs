//! Stops reading a child's output soon after the child exits (#1002, #1214).
//!
//! A pipe reaches its end only when every process holding the write end has closed it. A background process the child
//! started often inherits that end, so a plain read waits until that process exits too. On Windows a watcher thread
//! waits for the child, gives the readers a grace window, then cancels the reads still waiting. On Unix a watcher thread
//! waits for the child without reaping it (`waitid(..., WNOWAIT)`), and each reader polls with a short timeout until
//! the grace window expires.
#[cfg(windows)]
mod imp {
    use std::convert::Infallible;
    use std::io::{self, Read};
    use std::os::windows::io::{AsHandle, AsRawHandle, OwnedHandle};
    use std::process::{Child, ChildStderr, ChildStdout};
    use std::ptr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
    use std::time::Duration;
    use windows_sys::Win32::Foundation::{
        ERROR_BROKEN_PIPE, ERROR_OPERATION_ABORTED, ERROR_PIPE_NOT_CONNECTED, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::System::IO::CancelIoEx;
    use windows_sys::Win32::System::Pipes::PeekNamedPipe;
    use windows_sys::Win32::System::Threading::{INFINITE, WaitForSingleObject};

    /// How often the watcher cancels again: a reader between two reads has nothing to cancel yet.
    const CANCEL_RETRY: Duration = Duration::from_millis(5);

    /// A child's output pipe that ends at the real end of the pipe, or once the grace window after the child's exit is
    /// over. What was already in the pipe at that point is still returned, so nothing the child wrote is lost.
    pub struct ExitBoundedPipe<R> {
        pipe: R,
        expired: Arc<AtomicBool>,
        /// Bytes left to return, counted once when the window is over: a background process that keeps writing cannot
        /// extend it.
        remaining: Option<usize>,
        /// Dropped with the pipe, which tells the watcher this reader is done.
        _reading: Sender<Infallible>,
    }

    impl<R: Read + AsHandle> Read for ExitBoundedPipe<R> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            loop {
                let limit = if self.expired.load(Ordering::Acquire) {
                    let left = match self.remaining {
                        Some(left) => left,
                        None => available(&self.pipe)?,
                    };
                    self.remaining = Some(left);
                    if left == 0 {
                        return Ok(0);
                    }
                    buf.len().min(left)
                } else {
                    buf.len()
                };
                match self.pipe.read(&mut buf[..limit]) {
                    Err(e) if is_cancelled(&e) && self.expired.load(Ordering::Acquire) => {}
                    Ok(n) => {
                        self.remaining = self.remaining.map(|left| left.saturating_sub(n));
                        return Ok(n);
                    }
                    Err(e) => return Err(e),
                }
            }
        }
    }

    /// Wraps the output pipes of `child` so that reading them ends at most `grace` after `child` exits. If the watcher
    /// cannot be started, the pipes read to their real end, as they would without it.
    pub fn bound_to_exit(
        child: &Child,
        stdout: ChildStdout,
        stderr: Option<ChildStderr>,
        grace: Duration,
    ) -> (
        ExitBoundedPipe<ChildStdout>,
        Option<ExitBoundedPipe<ChildStderr>>,
    ) {
        let expired = Arc::new(AtomicBool::new(false));
        let (reading, readers) = channel();
        let handles = || -> io::Result<(OwnedHandle, Vec<OwnedHandle>)> {
            let mut pipes = vec![stdout.as_handle().try_clone_to_owned()?];
            if let Some(stderr) = &stderr {
                pipes.push(stderr.as_handle().try_clone_to_owned()?);
            }
            Ok((child.as_handle().try_clone_to_owned()?, pipes))
        };
        if let Ok((process, pipes)) = handles() {
            let expired = Arc::clone(&expired);
            // Not joined: it ends by itself once the child has exited and both readers are dropped.
            let _ = std::thread::Builder::new()
                .name("pipe-drain".into())
                .spawn(move || watch(&process, &pipes, &expired, &readers, grace));
        }
        let stderr = stderr.map(|pipe| ExitBoundedPipe {
            pipe,
            expired: Arc::clone(&expired),
            remaining: None,
            _reading: reading.clone(),
        });
        let stdout = ExitBoundedPipe {
            pipe: stdout,
            expired,
            remaining: None,
            _reading: reading,
        };
        (stdout, stderr)
    }

    /// Waits for `process`, then up to `grace` for the readers, then cancels their reads until they are done.
    fn watch(
        process: &OwnedHandle,
        pipes: &[OwnedHandle],
        expired: &AtomicBool,
        readers: &Receiver<Infallible>,
        grace: Duration,
    ) {
        // SAFETY: `process` owns a live process handle for the whole call.
        if unsafe { WaitForSingleObject(process.as_raw_handle(), INFINITE) } != WAIT_OBJECT_0 {
            return;
        }
        let mut wait = grace;
        while readers.recv_timeout(wait) == Err(RecvTimeoutError::Timeout) {
            expired.store(true, Ordering::Release);
            for pipe in pipes {
                // SAFETY: `pipe` owns a live handle, and a null OVERLAPPED means every pending operation on its file.
                // The reader keeps its buffer until its own read reports completion, cancelled or not. Failure means
                // that no read was pending; the next round tries again.
                unsafe { CancelIoEx(pipe.as_raw_handle(), ptr::null()) };
            }
            wait = CANCEL_RETRY;
        }
    }

    fn is_cancelled(err: &io::Error) -> bool {
        err.raw_os_error() == Some(ERROR_OPERATION_ABORTED as i32)
    }

    /// Bytes that can be read from `pipe` without waiting; 0 when every writer has closed it.
    fn available(pipe: &impl AsHandle) -> io::Result<usize> {
        let mut bytes = 0u32;
        // SAFETY: the handle is borrowed from `pipe` for the call, `bytes` is a live u32, and the other outputs are
        // optional.
        let ok = unsafe {
            PeekNamedPipe(
                pipe.as_handle().as_raw_handle(),
                ptr::null_mut(),
                0,
                ptr::null_mut(),
                &mut bytes,
                ptr::null_mut(),
            )
        };
        if ok != 0 {
            return Ok(bytes as usize);
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error().map(|code| code as u32) {
            Some(ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED) => Ok(0),
            _ => Err(err),
        }
    }
}

#[cfg(unix)]
mod imp {
    use std::io::{self, Read};
    use std::os::fd::{AsFd, AsRawFd};
    use std::process::{Child, ChildStderr, ChildStdout};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    /// How long each `poll` waits before re-checking whether the child has exited.
    const POLL_SLICE_MS: libc::c_int = 10;

    /// A child's output pipe that ends at the real end of the pipe, or once the grace window after the child's exit is
    /// over. Bytes already buffered in the pipe when the window closes are still drained before returning EOF.
    pub struct ExitBoundedPipe<R> {
        pipe: R,
        exited: Arc<AtomicBool>,
        grace: Duration,
        /// Counted from when this reader first observes the child's exit, so a reader scheduled late still gets the
        /// full window.
        deadline: Option<Instant>,
        /// Bytes left to return, counted once when the window closes: a background process that keeps writing cannot
        /// extend it.
        remaining: Option<usize>,
    }

    impl<R: Read + AsFd> Read for ExitBoundedPipe<R> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            loop {
                if self.deadline.is_none() && self.exited.load(Ordering::Acquire) {
                    self.deadline = Some(Instant::now() + self.grace);
                }
                let expired = self.deadline.is_some_and(|at| Instant::now() >= at);
                let limit = if expired {
                    let left = *self
                        .remaining
                        .get_or_insert_with(|| available(self.pipe.as_fd().as_raw_fd()));
                    if left == 0 {
                        return Ok(0);
                    }
                    buf.len().min(left)
                } else {
                    buf.len()
                };
                let timeout_ms = if expired {
                    0
                } else if let Some(at) = self.deadline {
                    at.saturating_duration_since(Instant::now())
                        .as_millis()
                        .clamp(1, POLL_SLICE_MS as u128) as libc::c_int
                } else {
                    POLL_SLICE_MS
                };
                let mut fd = libc::pollfd {
                    fd: self.pipe.as_fd().as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: `fd` refers to the live descriptor owned by `self.pipe`.
                match unsafe { libc::poll(&mut fd, 1, timeout_ms) } {
                    0 if expired => return Ok(0),
                    0 => {}
                    n if n > 0 => {
                        if expired && fd.revents & libc::POLLIN == 0 {
                            return Ok(0);
                        }
                        let n = self.pipe.read(&mut buf[..limit])?;
                        self.remaining = self.remaining.map(|left| left.saturating_sub(n));
                        return Ok(n);
                    }
                    _ => {
                        let err = io::Error::last_os_error();
                        if err.kind() != io::ErrorKind::Interrupted {
                            return Err(err);
                        }
                    }
                }
            }
        }
    }

    /// Bytes buffered in `fd` when the grace window closes; 0 if `ioctl` fails or reports none.
    fn available(fd: libc::c_int) -> usize {
        let mut avail: libc::c_int = 0;
        // SAFETY: `fd` refers to a live descriptor owned by the pipe, and `avail` is a live `c_int`.
        let rc = unsafe { libc::ioctl(fd, libc::FIONREAD, &mut avail) };
        if rc == 0 && avail > 0 {
            avail as usize
        } else {
            0
        }
    }

    /// Wraps the output pipes of `child` so that reading them ends at most `grace` after `child` exits. If the watcher
    /// cannot be started, the pipes read to their real end, as they would without it.
    pub fn bound_to_exit(
        child: &Child,
        stdout: ChildStdout,
        stderr: Option<ChildStderr>,
        grace: Duration,
    ) -> (
        ExitBoundedPipe<ChildStdout>,
        Option<ExitBoundedPipe<ChildStderr>>,
    ) {
        let exited = Arc::new(AtomicBool::new(false));
        let pid = child.id();
        let watched = Arc::clone(&exited);
        // Not joined: it ends once the child exits without reaping it.
        let _ = std::thread::Builder::new()
            .name("pipe-drain".into())
            .spawn(move || watch(pid, &watched));
        let stderr = stderr.map(|pipe| ExitBoundedPipe {
            pipe,
            exited: Arc::clone(&exited),
            grace,
            deadline: None,
            remaining: None,
        });
        let stdout = ExitBoundedPipe {
            pipe: stdout,
            exited,
            grace,
            deadline: None,
            remaining: None,
        };
        (stdout, stderr)
    }

    /// Waits for `pid` to exit without reaping it (`WNOWAIT`), leaving `Child::wait()` to collect its status.
    fn watch(pid: libc::id_t, exited: &AtomicBool) {
        loop {
            // SAFETY: `siginfo_t` is plain data written by `waitid` on success.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            // SAFETY: `P_PID` with the child's live PID and a valid `siginfo_t` pointer.
            let rc =
                unsafe { libc::waitid(libc::P_PID, pid, &mut info, libc::WEXITED | libc::WNOWAIT) };
            if rc == 0 {
                exited.store(true, Ordering::Release);
                return;
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if err.raw_os_error() == Some(libc::ECHILD) {
                exited.store(true, Ordering::Release);
            }
            return;
        }
    }
}

pub use imp::{ExitBoundedPipe, bound_to_exit};
