//! Headless POSIX PTY allocation, child spawning, resize, and process-group cleanup.

use anyhow::{Context, Result};
use std::{
    io,
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    os::unix::process::CommandExt,
    process::{Child, Command},
    ptr,
    time::{Duration, Instant},
};

pub const DEFAULT_ROWS: u16 = 32;
pub const DEFAULT_COLS: u16 = 120;

/// An allocated master/slave PTY pair with `FD_CLOEXEC` set on both ends.
pub struct PtyPair {
    pub master: OwnedFd,
    slave: OwnedFd,
}

impl PtyPair {
    pub fn open(rows: u16, cols: u16) -> Result<Self> {
        let mut master: libc::c_int = -1;
        let mut slave: libc::c_int = -1;
        let mut ws = libc::winsize {
            ws_row: rows.max(1),
            ws_col: cols.max(1),
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: `openpty` writes valid file descriptors into `master` and `slave` on 0 return.
        let rc = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                ptr::null_mut(),
                ptr::null_mut(),
                &mut ws,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error()).context("openpty failed");
        }
        // SAFETY: Both descriptors were freshly created by `openpty`.
        let master = unsafe { OwnedFd::from_raw_fd(master) };
        let slave = unsafe { OwnedFd::from_raw_fd(slave) };
        set_cloexec(master.as_raw_fd())?;
        set_cloexec(slave.as_raw_fd())?;
        Ok(Self { master, slave })
    }

    /// Spawn `cmd` attached to the slave end as its controlling terminal in a new session.
    /// Drops the parent's copy of the slave fd once spawned.
    pub fn spawn(self, mut cmd: Command) -> Result<(OwnedFd, Child)> {
        let slave_fd = self.slave.as_raw_fd();
        let master_fd = self.master.as_raw_fd();

        // SAFETY: Closure only invokes async-signal-safe libc syscalls before `exec`.
        unsafe {
            cmd.pre_exec(move || {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                if libc::ioctl(slave_fd, libc::TIOCSCTTY as _, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                if libc::dup2(slave_fd, libc::STDIN_FILENO) == -1
                    || libc::dup2(slave_fd, libc::STDOUT_FILENO) == -1
                    || libc::dup2(slave_fd, libc::STDERR_FILENO) == -1
                {
                    return Err(io::Error::last_os_error());
                }
                if slave_fd > libc::STDERR_FILENO {
                    libc::close(slave_fd);
                }
                if master_fd > libc::STDERR_FILENO {
                    libc::close(master_fd);
                }
                Ok(())
            });
        }

        let child = cmd
            .spawn()
            .context("failed to spawn child process in PTY")?;
        drop(self.slave);
        Ok((self.master, child))
    }
}

fn set_cloexec(fd: RawFd) -> Result<()> {
    // SAFETY: `fcntl(F_GETFD / F_SETFD)` on an open fd we own.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags == -1 {
        return Err(io::Error::last_os_error()).context("fcntl(F_GETFD) failed");
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } == -1 {
        return Err(io::Error::last_os_error()).context("fcntl(F_SETFD) failed");
    }
    Ok(())
}

/// Resize the PTY; the kernel delivers `SIGWINCH` to the child's foreground process group.
pub fn resize(master_fd: RawFd, rows: u16, cols: u16) -> io::Result<()> {
    let ws = libc::winsize {
        ws_row: rows.max(1),
        ws_col: cols.max(1),
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: `master_fd` is a live PTY master descriptor.
    if unsafe { libc::ioctl(master_fd, libc::TIOCSWINSZ as _, &ws) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Write all bytes to a raw fd, retrying `EINTR` and partial writes.
pub fn write_all_fd(fd: RawFd, mut data: &[u8]) -> io::Result<()> {
    while !data.is_empty() {
        // SAFETY: `data` is a valid readable slice of length `data.len()`.
        let n = unsafe { libc::write(fd, data.as_ptr().cast(), data.len()) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "zero-byte write to PTY",
            ));
        }
        data = &data[n as usize..];
    }
    Ok(())
}

/// Read up to `buf.len()` bytes from a PTY master fd.
/// Returns `Ok(0)` on EOF or `EIO` (which POSIX PTYs raise when the slave side closes).
pub fn read_pty(fd: RawFd, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        // SAFETY: `buf` is a valid writable slice of length `buf.len()`.
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if err.raw_os_error() == Some(libc::EIO) {
                return Ok(0);
            }
            return Err(err);
        }
        return Ok(n as usize);
    }
}

/// Terminate a child's entire process group (`SIGTERM`, then `SIGKILL` after `grace`) and reap it.
pub fn kill_process_group(child: &mut Child, grace: Duration) {
    let pid = child.id() as libc::pid_t;
    if pid <= 0 {
        let _ = child.kill();
        let _ = child.wait();
        return;
    }

    // Child ran `setsid()`, so its process group id equals its pid.
    // SAFETY: Negated pid targets the child's own process group.
    unsafe {
        libc::kill(-pid, libc::SIGTERM);
    }

    let deadline = Instant::now() + grace;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) => {
                if Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(_) => return,
        }
    }

    // SAFETY: Escalate to SIGKILL for the entire child process group.
    unsafe {
        libc::kill(-pid, libc::SIGKILL);
    }
    let _ = child.wait();
}
