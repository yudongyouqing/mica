//! POSIX Unix Domain Socket full-duplex transport (`0700` dir, `0600` socket).

use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub type ConnReader = UnixStream;
pub type ConnWriter = UnixStream;

pub struct Listener {
    inner: UnixListener,
    path: PathBuf,
    stop: Arc<AtomicBool>,
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

pub fn bind(endpoint: &str, stop: Arc<AtomicBool>) -> io::Result<Listener> {
    let path = PathBuf::from(endpoint);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
    }
    if path.exists() {
        if UnixStream::connect(&path).is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("mica-mux socket already active: {endpoint}"),
            ));
        }
        let _ = std::fs::remove_file(&path);
    }
    let listener = UnixListener::bind(&path)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    Ok(Listener {
        inner: listener,
        path,
        stop,
    })
}

impl Listener {
    pub fn accept(&mut self) -> io::Result<Option<(ConnReader, ConnWriter)>> {
        loop {
            if self.stop.load(Ordering::Acquire) {
                return Ok(None);
            }
            match self.inner.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false)?;
                    let writer = stream.try_clone()?;
                    return Ok(Some((stream, writer)));
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(e) => return Err(e),
            }
        }
    }
}

pub fn probe_running(endpoint: &str) -> bool {
    Path::new(endpoint).exists() && UnixStream::connect(endpoint).is_ok()
}

pub fn connect(endpoint: &str) -> io::Result<(ConnReader, ConnWriter)> {
    let stream = UnixStream::connect(endpoint)?;
    let writer = stream.try_clone()?;
    Ok((stream, writer))
}

pub fn shutdown_writer(writer: &ConnWriter) {
    let _ = writer.shutdown(std::net::Shutdown::Both);
}
