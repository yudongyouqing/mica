//! Windows Named Pipe full-duplex overlapped transport:
//! - Private current-user SID DACL (same-machine other users denied).
//! - `PIPE_REJECT_REMOTE_CLIENTS` (SMB remote pipe access denied).
//! - `FILE_FLAG_OVERLAPPED` with distinct read/write event handles so concurrent
//!   server pushes (`events.subscribe` / `screen_frame`) never block client reads.

#![allow(unsafe_op_in_unsafe_fn)]

use std::io::{self, Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::Foundation::{
    CloseHandle, ERROR_BROKEN_PIPE, ERROR_FILE_NOT_FOUND, ERROR_IO_PENDING,
    ERROR_OPERATION_ABORTED, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, ERROR_SEM_TIMEOUT, FALSE,
    GetLastError, HANDLE, HLOCAL, INVALID_HANDLE_VALUE, LocalFree, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Security::Authorization::{
    EXPLICIT_ACCESS_W, GRANT_ACCESS, SetEntriesInAclW, TRUSTEE_IS_SID, TRUSTEE_IS_USER, TRUSTEE_W,
};
use windows::Win32::Security::{
    ACL, GetTokenInformation, InitializeSecurityDescriptor, NO_INHERITANCE, PSECURITY_DESCRIPTOR,
    SECURITY_ATTRIBUTES, SECURITY_DESCRIPTOR, SetSecurityDescriptorDacl, TOKEN_QUERY, TOKEN_USER,
    TokenUser,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FILE_GENERIC_READ,
    FILE_GENERIC_WRITE, FILE_SHARE_NONE, OPEN_EXISTING, PIPE_ACCESS_DUPLEX, ReadFile, WriteFile,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
    PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT, WaitNamedPipeW,
};
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, OpenProcessToken, ResetEvent, WaitForSingleObject,
};
use windows::core::{HSTRING, PCWSTR, PWSTR};

struct OwnedHandle(isize);

impl OwnedHandle {
    fn raw(&self) -> HANDLE {
        HANDLE(self.0 as *mut std::ffi::c_void)
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if self.0 != 0 && self.raw() != INVALID_HANDLE_VALUE {
            unsafe {
                let _ = CancelIoEx(self.raw(), None);
                let _ = CloseHandle(self.raw());
            }
        }
    }
}

pub struct ConnReader {
    pipe: Arc<OwnedHandle>,
    event: OwnedHandle,
}

pub struct ConnWriter {
    pipe: Arc<OwnedHandle>,
    event: OwnedHandle,
}

unsafe impl Send for ConnReader {}
unsafe impl Send for ConnWriter {}

fn new_manual_event() -> io::Result<OwnedHandle> {
    let h = unsafe { CreateEventW(None, true, false, None) }
        .map_err(|e| io::Error::other(format!("CreateEventW: {e}")))?;
    Ok(OwnedHandle(h.0 as isize))
}

fn split_pipe(handle: HANDLE) -> io::Result<(ConnReader, ConnWriter)> {
    let pipe = Arc::new(OwnedHandle(handle.0 as isize));
    let r_ev = new_manual_event()?;
    let w_ev = new_manual_event()?;
    Ok((
        ConnReader {
            pipe: Arc::clone(&pipe),
            event: r_ev,
        },
        ConnWriter { pipe, event: w_ev },
    ))
}

impl Read for ConnReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        unsafe {
            let _ = ResetEvent(self.event.raw());
            let mut ov = OVERLAPPED {
                hEvent: self.event.raw(),
                ..Default::default()
            };
            let mut n = 0u32;
            let res = ReadFile(self.pipe.raw(), Some(buf), Some(&mut n), Some(&mut ov));
            if res.is_ok() {
                return Ok(n as usize);
            }
            let err = GetLastError();
            if err == ERROR_BROKEN_PIPE || err == ERROR_OPERATION_ABORTED {
                return Ok(0);
            }
            if err != ERROR_IO_PENDING {
                return Err(io::Error::from_raw_os_error(err.0 as i32));
            }
            let mut transferred = 0u32;
            if GetOverlappedResult(self.pipe.raw(), &ov, &mut transferred, true).is_err() {
                let err2 = GetLastError();
                if err2 == ERROR_BROKEN_PIPE || err2 == ERROR_OPERATION_ABORTED {
                    return Ok(0);
                }
                return Err(io::Error::from_raw_os_error(err2.0 as i32));
            }
            Ok(transferred as usize)
        }
    }
}

impl Write for ConnWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        unsafe {
            let _ = ResetEvent(self.event.raw());
            let mut ov = OVERLAPPED {
                hEvent: self.event.raw(),
                ..Default::default()
            };
            let mut n = 0u32;
            let res = WriteFile(self.pipe.raw(), Some(buf), Some(&mut n), Some(&mut ov));
            if res.is_ok() {
                return Ok(n as usize);
            }
            let err = GetLastError();
            if err != ERROR_IO_PENDING {
                return Err(io::Error::from_raw_os_error(err.0 as i32));
            }
            let mut transferred = 0u32;
            if GetOverlappedResult(self.pipe.raw(), &ov, &mut transferred, true).is_err() {
                let err2 = GetLastError();
                return Err(io::Error::from_raw_os_error(err2.0 as i32));
            }
            Ok(transferred as usize)
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub fn shutdown_writer(writer: &ConnWriter) {
    unsafe {
        let _ = CancelIoEx(writer.pipe.raw(), None);
    }
}

struct UserSecurity {
    _sd: Box<SECURITY_DESCRIPTOR>,
    acl: *mut ACL,
    sa: SECURITY_ATTRIBUTES,
}

impl Drop for UserSecurity {
    fn drop(&mut self) {
        if !self.acl.is_null() {
            unsafe {
                let _ = LocalFree(Some(HLOCAL(self.acl.cast())));
            }
        }
    }
}

fn build_user_acl() -> Option<UserSecurity> {
    unsafe {
        let mut sd = Box::<SECURITY_DESCRIPTOR>::default();
        if InitializeSecurityDescriptor(PSECURITY_DESCRIPTOR(sd.as_mut() as *mut _ as *mut _), 1)
            .is_err()
        {
            return None;
        }
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return None;
        }
        let mut len = 0u32;
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut len);
        if len == 0 || len as usize > 1024 {
            let _ = CloseHandle(token);
            return None;
        }
        let mut buf = vec![0usize; (len as usize).div_ceil(std::mem::size_of::<usize>())];
        let ok = GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr().cast()),
            len,
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        if !ok {
            return None;
        }
        let user = buf.as_ptr() as *const TOKEN_USER;
        let sid = (*user).User.Sid;

        let ea = EXPLICIT_ACCESS_W {
            grfAccessPermissions: FILE_GENERIC_READ.0 | FILE_GENERIC_WRITE.0,
            grfAccessMode: GRANT_ACCESS,
            grfInheritance: NO_INHERITANCE,
            Trustee: TRUSTEE_W {
                ptstrName: PWSTR(sid.0 as *mut u16),
                TrusteeType: TRUSTEE_IS_USER,
                TrusteeForm: TRUSTEE_IS_SID,
                ..Default::default()
            },
        };
        let mut acl: *mut ACL = std::ptr::null_mut();
        if SetEntriesInAclW(Some(&[ea]), None, &mut acl).0 != 0 || acl.is_null() {
            return None;
        }
        if SetSecurityDescriptorDacl(
            PSECURITY_DESCRIPTOR(sd.as_mut() as *mut _ as *mut _),
            true,
            Some(acl),
            false,
        )
        .is_err()
        {
            let _ = LocalFree(Some(HLOCAL(acl.cast())));
            return None;
        }
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.as_mut() as *mut _ as *mut _,
            bInheritHandle: FALSE,
        };
        Some(UserSecurity { _sd: sd, acl, sa })
    }
}

fn create_pipe_instance(endpoint: &str, first: bool) -> io::Result<HANDLE> {
    let wide: HSTRING = endpoint.into();
    let sec = build_user_acl()
        .ok_or_else(|| io::Error::new(io::ErrorKind::PermissionDenied, "build user ACL failed"))?;
    let mut open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
    if first {
        open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
    }
    let pipe_mode = PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS;
    let h = unsafe {
        CreateNamedPipeW(
            PCWSTR(wide.as_ptr()),
            open_mode,
            pipe_mode,
            PIPE_UNLIMITED_INSTANCES,
            64 * 1024,
            64 * 1024,
            0,
            Some(&sec.sa),
        )
    };
    drop(sec);
    if h.is_invalid() {
        let err = unsafe { GetLastError() };
        return Err(io::Error::from_raw_os_error(err.0 as i32));
    }
    Ok(h)
}

pub struct Listener {
    endpoint: String,
    next_pipe: Option<HANDLE>,
    stop: Arc<AtomicBool>,
}

unsafe impl Send for Listener {}

impl Drop for Listener {
    fn drop(&mut self) {
        if let Some(h) = self.next_pipe.take() {
            unsafe {
                let _ = CancelIoEx(h, None);
                let _ = CloseHandle(h);
            }
        }
    }
}

pub fn bind(endpoint: &str, stop: Arc<AtomicBool>) -> io::Result<Listener> {
    let first = create_pipe_instance(endpoint, true)?;
    Ok(Listener {
        endpoint: endpoint.to_string(),
        next_pipe: Some(first),
        stop,
    })
}

impl Listener {
    /// Wait for the next client connection, returning `Ok(None)` when `stop` is signaled.
    pub fn accept(&mut self) -> io::Result<Option<(ConnReader, ConnWriter)>> {
        let pipe = match self.next_pipe.take() {
            Some(h) => h,
            None => create_pipe_instance(&self.endpoint, false)?,
        };
        let ev = new_manual_event()?;
        let mut ov = OVERLAPPED {
            hEvent: ev.raw(),
            ..Default::default()
        };
        let connected = unsafe { ConnectNamedPipe(pipe, Some(&mut ov)) };
        let ready = if connected.is_ok() {
            true
        } else {
            let err = unsafe { GetLastError() };
            if err == ERROR_PIPE_CONNECTED {
                true
            } else if err == ERROR_IO_PENDING {
                loop {
                    if self.stop.load(Ordering::Acquire) {
                        unsafe {
                            let _ = CancelIoEx(pipe, Some(&ov));
                            let _ = CloseHandle(pipe);
                        }
                        return Ok(None);
                    }
                    let wait = unsafe { WaitForSingleObject(ev.raw(), 50) };
                    if wait == WAIT_OBJECT_0 {
                        let mut dummy = 0u32;
                        let ok =
                            unsafe { GetOverlappedResult(pipe, &ov, &mut dummy, false) }.is_ok();
                        if !ok {
                            unsafe {
                                let _ = CloseHandle(pipe);
                            }
                            return Err(io::Error::last_os_error());
                        }
                        break true;
                    }
                    if wait != WAIT_TIMEOUT {
                        unsafe {
                            let _ = CancelIoEx(pipe, Some(&ov));
                            let _ = CloseHandle(pipe);
                        }
                        return Err(io::Error::last_os_error());
                    }
                }
            } else {
                unsafe {
                    let _ = CloseHandle(pipe);
                }
                return Err(io::Error::from_raw_os_error(err.0 as i32));
            }
        };
        if !ready {
            unsafe {
                let _ = CloseHandle(pipe);
            }
            return Ok(None);
        }
        // Immediately pre-create the next pipe instance so concurrent clients never see ENOENT.
        if !self.stop.load(Ordering::Acquire)
            && let Ok(next) = create_pipe_instance(&self.endpoint, false)
        {
            self.next_pipe = Some(next);
        }
        split_pipe(pipe).map(Some)
    }
}

/// Non-invasive check whether a `mica-mux` control pipe is currently listening.
pub fn probe_running(endpoint: &str) -> bool {
    let wide: HSTRING = endpoint.into();
    let ok = unsafe { WaitNamedPipeW(PCWSTR(wide.as_ptr()), 10) }.as_bool();
    if ok {
        return true;
    }
    let err = unsafe { GetLastError() };
    err == ERROR_SEM_TIMEOUT || err == ERROR_PIPE_BUSY
}

/// Connect a full-duplex client to an existing `mica-mux` control pipe.
pub fn connect(endpoint: &str) -> io::Result<(ConnReader, ConnWriter)> {
    let wide: HSTRING = endpoint.into();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        let h = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                FILE_GENERIC_READ.0 | FILE_GENERIC_WRITE.0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                None,
            )
        };
        match h {
            Ok(handle) => return split_pipe(handle),
            Err(_) => {
                let err = unsafe { GetLastError() };
                if err == ERROR_PIPE_BUSY && std::time::Instant::now() < deadline {
                    let _ = unsafe { WaitNamedPipeW(PCWSTR(wide.as_ptr()), 100) };
                    continue;
                }
                if err == ERROR_FILE_NOT_FOUND {
                    return Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        format!("mica-mux pipe not found: {endpoint}"),
                    ));
                }
                return Err(io::Error::from_raw_os_error(err.0 as i32));
            }
        }
    }
}
