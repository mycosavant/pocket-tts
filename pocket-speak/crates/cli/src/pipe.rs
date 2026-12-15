//! The reader's transport on Windows: a named pipe, in place of the Unix
//! socket.
//!
//! `--socket PATH` keeps its meaning of an address for the reader: the pipe
//! is `\\.\pipe\pocket-speak-` and a hash of that path, and the lock file
//! still sits beside the path. A pipe cannot be half-closed, so a Windows
//! client puts the body's length in the header (`length=N`) instead of
//! shutting its side (see `serve::read_request`).
//!
//! The pipe is the user's alone (`D:P(A;;GA;;;OW)`: the owner, who is its
//! creator), refuses remote clients, and the first instance is created with
//! `FILE_FLAG_FIRST_PIPE_INSTANCE`, so a pipe someone else made first is an
//! error rather than a server we would share.

use std::fs::File;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use windows_sys::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, GetLastError,
    INVALID_HANDLE_VALUE, LocalFree,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_FIRST_PIPE_INSTANCE, FlushFileBuffers, PIPE_ACCESS_DUPLEX,
};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
    PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};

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

fn create(name: &[u16], first: bool) -> io::Result<OwnedHandle> {
    let sddl = wide("D:P(A;;GA;;;OW)");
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
/// pipe, and for at least 2 s while every instance is busy.
pub fn connect(socket: &Path, wait: Duration) -> Result<File, ConnectError> {
    let name = pipe_name(socket);
    let started = Instant::now();
    loop {
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&name)
        {
            Ok(file) => return Ok(file),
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
