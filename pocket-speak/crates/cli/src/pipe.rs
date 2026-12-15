//! The reader's transport on Windows: a named pipe, in place of the Unix
//! socket.
//!
//! `--socket PATH` keeps its meaning of an address for the reader: the pipe
//! is `\\.\pipe\pocket-speak-` and a hash of that path, and the lock file
//! still sits beside the path. A pipe cannot be half-closed, so a Windows
//! client puts the body's length in the header (`length=N`) instead of
//! shutting its side (see `serve::read_request`).
//!
//! The pipe is the user's alone: owned by and open only to the SID of the
//! user the server runs as (`O:SID D:P(A;;GA;;;SID)`; not the token's
//! default owner, which for an elevated server is Administrators and would
//! shut its own user's unelevated clients out). It refuses remote clients,
//! and the first instance is created with `FILE_FLAG_FIRST_PIPE_INSTANCE`,
//! so a pipe someone else made first is an error rather than a server we
//! would share. A client checks the other way: it opens the pipe at
//! identification level only (the server cannot act as it), and talks only
//! to a pipe owned by its own user, so another user's pipe made first under
//! the name is refused, not sent the text. (An administrator could still
//! make one owned by anyone.)

use std::fs::File;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use windows_sys::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, ERROR_SUCCESS, GENERIC_READ,
    GENERIC_WRITE, GetLastError, HANDLE, INVALID_HANDLE_VALUE, LocalFree,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
    SDDL_REVISION_1, SE_KERNEL_OBJECT,
};
use windows_sys::Win32::Security::{
    EqualSid, GetTokenInformation, OWNER_SECURITY_INFORMATION, PSID, SECURITY_ATTRIBUTES,
    TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_FIRST_PIPE_INSTANCE, FlushFileBuffers, PIPE_ACCESS_DUPLEX, READ_CONTROL,
    SECURITY_IDENTIFICATION,
};
use windows_sys::Win32::System::IO::CancelSynchronousIo;
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
    PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// `\\.\pipe\pocket-speak-` and the first 16 hex digits of the path's SHA-256.
pub fn pipe_name(socket: &Path) -> String {
    let digest = Sha256::digest(socket.to_string_lossy().to_lowercase().as_bytes());
    let hex: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    format!(r"\\.\pipe\pocket-speak-{hex}")
}

fn wide(text: &str) -> Vec<u16> {
    std::ffi::OsStr::new(text)
        .encode_wide()
        .chain(Some(0))
        .collect()
}

pub struct Listener {
    name: Vec<u16>,
    next: OwnedHandle,
}

/// One accepted client. Dropping it waits for the client to read what was
/// written (a pipe closed with unread data may lose it), then closes it.
pub struct Connection(File);

impl io::Read for Connection {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl io::Write for Connection {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        // SAFETY: the handle is open for as long as self.0 is.
        unsafe { FlushFileBuffers(self.0.as_raw_handle()) };
    }
}

impl Listener {
    pub fn bind(socket: &Path) -> io::Result<Listener> {
        let name = wide(&pipe_name(socket));
        let next = create(&name, true)?;
        Ok(Listener { name, next })
    }

    /// Waits for a client, and has the next instance ready before returning.
    pub fn accept(&mut self) -> io::Result<Connection> {
        // SAFETY: a valid pipe handle, synchronous (no OVERLAPPED).
        let ok = unsafe { ConnectNamedPipe(self.next.as_raw_handle(), std::ptr::null_mut()) };
        // SAFETY: plain FFI.
        if ok == 0 && unsafe { GetLastError() } != ERROR_PIPE_CONNECTED {
            let e = io::Error::last_os_error();
            // This instance is no use now; replace it so the next accept can work.
            self.next = create(&self.name, false)?;
            return Err(e);
        }
        let connected = std::mem::replace(&mut self.next, create(&self.name, false)?);
        Ok(Connection(File::from(connected)))
    }
}

/// The user this process runs as: its token's `TOKEN_USER`.
struct User(Vec<u64>);

impl User {
    fn current() -> io::Result<User> {
        // SAFETY: our own process's token, closed when `token` drops; the
        // buffer is as long as the first call said, and 8-byte aligned.
        unsafe {
            let mut raw: HANDLE = std::ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw) == 0 {
                return Err(io::Error::last_os_error());
            }
            let token = OwnedHandle::from_raw_handle(raw);
            let mut size = 0u32;
            GetTokenInformation(
                token.as_raw_handle(),
                TokenUser,
                std::ptr::null_mut(),
                0,
                &mut size,
            );
            let mut buffer = vec![0u64; (size as usize).div_ceil(8).max(1)];
            if GetTokenInformation(
                token.as_raw_handle(),
                TokenUser,
                buffer.as_mut_ptr().cast(),
                (buffer.len() * 8) as u32,
                &mut size,
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(User(buffer))
        }
    }

    fn sid(&self) -> PSID {
        // SAFETY: the buffer holds a TOKEN_USER, whose SID points into it.
        unsafe { (*self.0.as_ptr().cast::<TOKEN_USER>()).User.Sid }
    }

    /// The SID as text (`S-1-5-21-...`), for SDDL.
    fn sid_string(&self) -> io::Result<String> {
        let mut text = std::ptr::null_mut();
        // SAFETY: a valid SID; the string is read up to its NUL, then freed.
        unsafe {
            if ConvertSidToStringSidW(self.sid(), &mut text) == 0 {
                return Err(io::Error::last_os_error());
            }
            let length = (0..).take_while(|&i| *text.add(i) != 0).count();
            let sid = String::from_utf16_lossy(std::slice::from_raw_parts(text, length));
            LocalFree(text.cast());
            Ok(sid)
        }
    }
}

/// Whether the pipe at `handle` (opened with `READ_CONTROL`) is owned by
/// the user this process runs as.
fn owned_by_us(handle: HANDLE) -> io::Result<bool> {
    let user = User::current()?;
    let mut owner: PSID = std::ptr::null_mut();
    let mut descriptor = std::ptr::null_mut();
    // SAFETY: an open handle; `owner` points into the descriptor, which is
    // freed after the comparison.
    unsafe {
        let status = GetSecurityInfo(
            handle,
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut descriptor,
        );
        if status != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        let same = !owner.is_null() && EqualSid(owner, user.sid()) != 0;
        LocalFree(descriptor);
        Ok(same)
    }
}

fn create(name: &[u16], first: bool) -> io::Result<OwnedHandle> {
    let sid = User::current()?.sid_string()?;
    let sddl = wide(&format!("O:{sid}D:P(A;;GA;;;{sid})"));
    let mut descriptor = std::ptr::null_mut();
    // SAFETY: a NUL-terminated string; the descriptor is freed below.
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor,
        bInheritHandle: 0,
    };
    let open_mode = PIPE_ACCESS_DUPLEX
        | if first {
            FILE_FLAG_FIRST_PIPE_INSTANCE
        } else {
            0
        };
    // SAFETY: NUL-terminated name, valid attributes for the duration of the call.
    let handle = unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            open_mode,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            64 << 10,
            64 << 10,
            0,
            &attributes,
        )
    };
    let error = io::Error::last_os_error();
    // SAFETY: allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
    unsafe { LocalFree(descriptor) };
    if handle == INVALID_HANDLE_VALUE {
        return Err(error);
    }
    // SAFETY: a fresh handle we own.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

/// Why a connection could not be made.
pub enum ConnectError {
    /// No pipe by that name: no server.
    NoServer,
    Other(io::Error),
}

/// Connects to the reader at `socket`, retrying for `wait` while there is no
/// pipe, and for at least 2 s while every instance is busy. A pipe another
/// user owns is an error (see the module's doc).
pub fn connect(socket: &Path, wait: Duration) -> Result<File, ConnectError> {
    use std::os::windows::fs::OpenOptionsExt;
    let name = pipe_name(socket);
    let started = Instant::now();
    loop {
        match std::fs::OpenOptions::new()
            .access_mode(GENERIC_READ | GENERIC_WRITE | READ_CONTROL)
            .security_qos_flags(SECURITY_IDENTIFICATION)
            .open(&name)
        {
            Ok(file) => {
                return match owned_by_us(file.as_raw_handle()) {
                    Ok(true) => Ok(file),
                    Ok(false) => Err(ConnectError::Other(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "the pipe belongs to another user",
                    ))),
                    Err(e) => Err(ConnectError::Other(e)),
                };
            }
            Err(e) if e.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) => {
                if started.elapsed() >= wait {
                    return Err(ConnectError::NoServer);
                }
            }
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                if started.elapsed() >= wait.max(Duration::from_secs(2)) {
                    return Err(ConnectError::Other(e));
                }
            }
            Err(e) => return Err(ConnectError::Other(e)),
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Writes `message` to `pipe` and reads one line back, giving up after
/// `timeout` (a pipe has no read timeout of its own, as a socket has): the
/// exchange runs on a thread, whose blocked call is cancelled at the limit.
pub fn exchange(pipe: File, message: Vec<u8>, timeout: Duration) -> io::Result<String> {
    use std::io::{BufRead, Write};
    let (done, result) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let mut pipe = pipe;
        let reply = pipe.write_all(&message).and_then(|()| {
            let mut reply = String::new();
            io::BufReader::new(pipe).read_line(&mut reply)?;
            Ok(reply)
        });
        let _ = done.send(reply);
    });
    match result.recv_timeout(timeout) {
        Ok(reply) => reply,
        Err(_) => {
            // The cancel may land between two calls: repeat it until the
            // thread is out, for a second at most.
            let started = Instant::now();
            while !worker.is_finished() && started.elapsed() < Duration::from_secs(1) {
                // SAFETY: the handle of a thread that has not been joined.
                unsafe { CancelSynchronousIo(worker.as_raw_handle()) };
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("no reply within {} s", timeout.as_secs()),
            ))
        }
    }
}
