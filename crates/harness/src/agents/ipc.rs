//! Secure local Unix domain sockets, bounded replay buffer, and interactive PTY attach client.

use anyhow::{Context, Result, anyhow, bail};
use crossterm::terminal;
use std::{
    collections::VecDeque,
    fs,
    io::{self, IsTerminal, Read, Write},
    net::Shutdown,
    os::{
        fd::AsRawFd,
        unix::{
            fs::{DirBuilderExt, MetadataExt, PermissionsExt},
            net::{UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

pub const REPLAY_CAPACITY: usize = 256 * 1024;
pub const MAX_FRAME_LEN: usize = 1024 * 1024;

pub const TAG_DATA: u8 = 1; // Server->Client: PTY output; Client->Server: PTY input
pub const TAG_EXIT: u8 = 2; // Server->Client: child exited
pub const TAG_RESIZE: u8 = 3; // Client->Server: [rows: u16 BE, cols: u16 BE]
pub const TAG_DETACH: u8 = 4; // Client->Server: clean detach without stopping child

/// `Ctrl-]` detaches an interactive attach session without stopping the agent.
pub const DETACH_BYTE: u8 = 0x1d;

static SIGWINCH_PENDING: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_sigwinch(_: libc::c_int) {
    SIGWINCH_PENDING.store(true, Ordering::Relaxed);
}

pub fn current_uid() -> u32 {
    // SAFETY: `geteuid` has no preconditions and never fails.
    unsafe { libc::geteuid() }
}

/// Returns the per-user private runtime directory (`0700`, owned by current UID, not a symlink).
pub fn runtime_dir() -> Result<PathBuf> {
    let dir = match std::env::var_os("HARNESS_AGENT_DIR") {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => PathBuf::from(format!("/tmp/harness-agents-{}", current_uid())),
    };
    ensure_private_dir(&dir)?;
    Ok(dir)
}

pub fn ensure_private_dir(dir: &Path) -> Result<()> {
    if !dir.exists() {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder
            .create(dir)
            .with_context(|| format!("failed to create agent runtime dir {}", dir.display()))?;
    }
    let meta = fs::symlink_metadata(dir)
        .with_context(|| format!("failed to stat agent runtime dir {}", dir.display()))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        bail!(
            "agent runtime path is not a regular directory: {}",
            dir.display()
        );
    }
    let uid = current_uid();
    if meta.uid() != uid {
        bail!(
            "agent runtime dir {} is owned by uid {}, expected {}",
            dir.display(),
            meta.uid(),
            uid
        );
    }
    if (meta.mode() & 0o077) != 0 {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("failed to chmod 0700 {}", dir.display()))?;
        let recheck = fs::symlink_metadata(dir)?;
        if (recheck.mode() & 0o077) != 0 {
            bail!(
                "agent runtime dir {} has unsafe permissions {:o}",
                dir.display(),
                recheck.mode() & 0o777
            );
        }
    }
    Ok(())
}

/// Bind a Unix domain socket with `0600` permissions inside a verified private directory.
pub fn bind_private_socket(path: &Path) -> Result<UnixListener> {
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent)?;
    }
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.is_dir() {
            bail!("socket path is a directory: {}", path.display());
        }
        let _ = fs::remove_file(path);
    }
    let listener = UnixListener::bind(path)
        .with_context(|| format!("failed to bind socket {}", path.display()))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .with_context(|| format!("failed to chmod 0600 {}", path.display()))?;
    Ok(listener)
}

/// Connect to a private Unix socket after verifying directory, socket ownership, and peer UID.
pub fn connect_private_socket(path: &Path) -> Result<UnixStream> {
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent)?;
    }
    let meta = fs::symlink_metadata(path)
        .with_context(|| format!("agent socket not found: {}", path.display()))?;
    if meta.file_type().is_symlink() {
        bail!("refusing to connect to symlink socket {}", path.display());
    }
    let uid = current_uid();
    if meta.uid() != uid {
        bail!(
            "refusing to connect to socket {} owned by uid {}",
            path.display(),
            meta.uid()
        );
    }
    if (meta.mode() & 0o077) != 0 {
        bail!(
            "refusing to connect to socket {} with unsafe mode {:o}",
            path.display(),
            meta.mode() & 0o777
        );
    }
    let stream = UnixStream::connect(path)
        .with_context(|| format!("agent session is not reachable at {}", path.display()))?;
    verify_peer_uid(&stream)?;
    Ok(stream)
}

/// Verify that the remote peer of a Unix domain socket runs as our effective UID.
pub fn verify_peer_uid(stream: &UnixStream) -> Result<()> {
    let expected = current_uid();
    let peer_uid = peer_euid(stream.as_raw_fd())?;
    if peer_uid != expected {
        bail!(
            "rejected Unix socket peer with uid {} (expected {})",
            peer_uid,
            expected
        );
    }
    Ok(())
}

#[cfg(any(
    target_os = "macos",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
fn peer_euid(fd: libc::c_int) -> Result<u32> {
    let mut euid: libc::uid_t = 0;
    let mut egid: libc::gid_t = 0;
    // SAFETY: `getpeereid` writes into valid stack variables for a connected Unix socket fd.
    if unsafe { libc::getpeereid(fd, &mut euid, &mut egid) } != 0 {
        return Err(io::Error::last_os_error()).context("getpeereid failed");
    }
    Ok(euid)
}

#[cfg(target_os = "linux")]
fn peer_euid(fd: libc::c_int) -> Result<u32> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `getsockopt(SO_PEERCRED)` writes into `cred` of size `len`.
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error()).context("getsockopt(SO_PEERCRED) failed");
    }
    Ok(cred.uid)
}

/// Bounded ring buffer retaining the most recent PTY output bytes for attach replay.
pub struct ReplayBuffer {
    buf: VecDeque<u8>,
    cap: usize,
}

impl ReplayBuffer {
    pub fn new(cap: usize) -> Self {
        Self {
            buf: VecDeque::with_capacity(cap.min(64 * 1024)),
            cap: cap.max(1),
        }
    }

    pub fn push(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        if data.len() >= self.cap {
            self.buf.clear();
            self.buf.extend(&data[data.len() - self.cap..]);
            return;
        }
        let overflow = (self.buf.len() + data.len()).saturating_sub(self.cap);
        if overflow > 0 {
            self.buf.drain(..overflow);
        }
        self.buf.extend(data);
    }

    pub fn snapshot(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.buf.len());
        let (a, b) = self.buf.as_slices();
        out.extend_from_slice(a);
        out.extend_from_slice(b);
        out
    }
}

pub fn write_frame<W: Write>(w: &mut W, tag: u8, payload: &[u8]) -> io::Result<()> {
    let len = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "frame payload too large"))?;
    let mut header = [0u8; 5];
    header[0] = tag;
    header[1..5].copy_from_slice(&len.to_be_bytes());
    w.write_all(&header)?;
    if !payload.is_empty() {
        w.write_all(payload)?;
    }
    w.flush()
}

pub fn read_frame<R: Read>(r: &mut R) -> io::Result<Option<(u8, Vec<u8>)>> {
    let mut header = [0u8; 5];
    let mut filled = 0;
    while filled < header.len() {
        match r.read(&mut header[filled..]) {
            Ok(0) if filled == 0 => return Ok(None),
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated frame header",
                ));
            }
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    let tag = header[0];
    let len = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
    if len > MAX_FRAME_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("frame length {len} exceeds maximum {MAX_FRAME_LEN}"),
        ));
    }
    let mut payload = vec![0u8; len];
    if len > 0 {
        r.read_exact(&mut payload)?;
    }
    Ok(Some((tag, payload)))
}

pub fn encode_resize(rows: u16, cols: u16) -> [u8; 4] {
    let mut out = [0u8; 4];
    out[0..2].copy_from_slice(&rows.to_be_bytes());
    out[2..4].copy_from_slice(&cols.to_be_bytes());
    out
}

pub fn decode_resize(payload: &[u8]) -> Option<(u16, u16)> {
    if payload.len() != 4 {
        return None;
    }
    let rows = u16::from_be_bytes([payload[0], payload[1]]);
    let cols = u16::from_be_bytes([payload[2], payload[3]]);
    Some((rows.max(1), cols.max(1)))
}

struct RawModeGuard {
    active: bool,
}

impl RawModeGuard {
    fn enter(is_tty: bool) -> Result<Self> {
        if is_tty {
            terminal::enable_raw_mode().context("failed to enable raw mode for attach")?;
        }
        Ok(Self { active: is_tty })
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = terminal::disable_raw_mode();
        }
    }
}

struct SigwinchGuard {
    prev: Option<libc::sigaction>,
}

impl SigwinchGuard {
    fn install(is_tty: bool) -> Self {
        if !is_tty {
            return Self { prev: None };
        }
        SIGWINCH_PENDING.store(false, Ordering::Relaxed);
        // SAFETY: Installs a signal handler that only sets an AtomicBool.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = handle_sigwinch as *const () as usize;
            libc::sigemptyset(&mut sa.sa_mask);
            sa.sa_flags = 0;
            let mut prev: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(libc::SIGWINCH, &sa, &mut prev) == 0 {
                Self { prev: Some(prev) }
            } else {
                Self { prev: None }
            }
        }
    }
}

impl Drop for SigwinchGuard {
    fn drop(&mut self) {
        if let Some(prev) = self.prev.take() {
            // SAFETY: Restores the previous SIGWINCH disposition captured in `install`.
            unsafe {
                libc::sigaction(libc::SIGWINCH, &prev, std::ptr::null_mut());
            }
        }
    }
}

/// Interactive local attach client: relays stdin/stdout and terminal resizes over the agent socket.
/// Pressing `Ctrl-]` or closing stdin detaches cleanly without stopping the child agent.
pub fn run_attach_client(sock_path: &Path) -> Result<()> {
    let mut writer = connect_private_socket(sock_path)?;
    let mut reader = writer
        .try_clone()
        .context("failed to clone attach socket stream")?;

    let is_tty = io::stdin().is_terminal() && io::stdout().is_terminal();
    let _raw_guard = RawModeGuard::enter(is_tty)?;
    let _winch_guard = SigwinchGuard::install(is_tty);

    if is_tty && let Ok((cols, rows)) = terminal::size() {
        let _ = write_frame(&mut writer, TAG_RESIZE, &encode_resize(rows, cols));
    }

    let done = Arc::new(AtomicBool::new(false));
    let reader_done = Arc::clone(&done);
    let reader_handle = std::thread::spawn(move || {
        let mut stdout = io::stdout().lock();
        loop {
            match read_frame(&mut reader) {
                Ok(Some((TAG_DATA, payload))) => {
                    if stdout.write_all(&payload).is_err() || stdout.flush().is_err() {
                        break;
                    }
                }
                Ok(Some((TAG_EXIT, _))) | Ok(None) | Err(_) => break,
                Ok(Some(_)) => {}
            }
        }
        reader_done.store(true, Ordering::SeqCst);
    });

    let stdin_fd = libc::STDIN_FILENO;
    let mut buf = [0u8; 4096];
    let mut pfd = libc::pollfd {
        fd: stdin_fd,
        events: libc::POLLIN,
        revents: 0,
    };

    while !done.load(Ordering::SeqCst) {
        if is_tty
            && SIGWINCH_PENDING.swap(false, Ordering::Relaxed)
            && let Ok((cols, rows)) = terminal::size()
            && write_frame(&mut writer, TAG_RESIZE, &encode_resize(rows, cols)).is_err()
        {
            break;
        }

        pfd.revents = 0;
        // SAFETY: `pfd` points to one valid `pollfd` struct.
        let rc = unsafe { libc::poll(&mut pfd, 1, 50) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if rc == 0 {
            continue;
        }
        if (pfd.revents & libc::POLLIN) != 0 {
            // SAFETY: `buf` is a valid writable buffer.
            let n = unsafe { libc::read(stdin_fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                if n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                let _ = write_frame(&mut writer, TAG_DETACH, &[]);
                break;
            }
            let slice = &buf[..n as usize];
            if let Some(pos) = slice.iter().position(|&b| b == DETACH_BYTE) {
                if pos > 0 {
                    let _ = write_frame(&mut writer, TAG_DATA, &slice[..pos]);
                }
                let _ = write_frame(&mut writer, TAG_DETACH, &[]);
                break;
            }
            if write_frame(&mut writer, TAG_DATA, slice).is_err() {
                break;
            }
        } else if (pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0 {
            let _ = write_frame(&mut writer, TAG_DETACH, &[]);
            break;
        }
    }

    done.store(true, Ordering::SeqCst);
    let _ = writer.shutdown(Shutdown::Both);
    let _ = reader_handle.join();
    Ok(())
}

/// Constant-time byte comparison for per-child report tokens.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Read a single newline-delimited UTF-8 line with a hard byte cap.
pub fn read_bounded_line<R: Read>(r: &mut R, max_bytes: usize) -> Result<String> {
    let mut out = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    loop {
        match r.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => {
                if byte[0] == b'\n' {
                    break;
                }
                if out.len() >= max_bytes {
                    return Err(anyhow!("report line exceeded {max_bytes} bytes"));
                }
                out.push(byte[0]);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        }
    }
    String::from_utf8(out).context("report line is not valid UTF-8")
}
