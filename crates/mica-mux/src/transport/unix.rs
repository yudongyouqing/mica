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
        let existed = parent.exists();
        std::fs::create_dir_all(parent)?;
        // Tighten permissions only on directories Mica owns (F6-09): one
        // freshly created here for this socket, or a dedicated `mica-mux*`
        // endpoint directory (the default endpoints). Never chmod a
        // pre-existing shared directory — `MICA_MUX_SOCKET=/tmp/foo.sock`
        // must not turn /tmp into 0700 on a multi-user machine.
        if !existed || is_dedicated_mica_dir(parent) {
            std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
        } else {
            eprintln!(
                "[mica-mux] not tightening permissions on pre-existing socket directory {}",
                parent.display()
            );
        }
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

/// True when `dir` is one of Mica's dedicated endpoint directories
/// (`$XDG_RUNTIME_DIR/mica-mux` or `/tmp/mica-mux-<hash>`): its name starts
/// with `mica-mux`.
fn is_dedicated_mica_dir(dir: &Path) -> bool {
    dir.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with("mica-mux"))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dedicated_mica_dir_detection() {
        assert!(is_dedicated_mica_dir(Path::new("/tmp/mica-mux-abc123")));
        assert!(is_dedicated_mica_dir(Path::new("/run/user/1000/mica-mux")));
        // Shared system directories are never "dedicated".
        assert!(!is_dedicated_mica_dir(Path::new("/tmp")));
        assert!(!is_dedicated_mica_dir(Path::new("/var/run")));
        assert!(!is_dedicated_mica_dir(Path::new("/")));
    }

    /// F6-09: `bind` tightens the socket parent to 0700 only when it created
    /// the directory or it is a dedicated `mica-mux*` endpoint directory; a
    /// pre-existing shared directory keeps its permissions.
    #[test]
    fn bind_tightens_only_fresh_or_dedicated_parents() {
        let base = std::env::temp_dir().join(format!(
            "mica-mux-unix-bind-test-{}-{}",
            std::process::id(),
            line!()
        ));
        let stop = Arc::new(AtomicBool::new(false));

        // Fresh dedicated directory: created by bind → 0700.
        let dedicated = base.join("mica-mux-fresh");
        let ep = dedicated.join("ctl.sock");
        {
            let listener = bind(ep.to_str().expect("utf8 endpoint"), stop.clone()).expect("bind");
            let mode = std::fs::metadata(&dedicated)
                .expect("dedicated dir metadata")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o700, "fresh dedicated dir must be 0700");
            drop(listener);
        }

        // Pre-existing shared directory (not named mica-mux*): untouched.
        let shared = base.join("shared");
        std::fs::create_dir_all(&shared).expect("mkdir shared");
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o777))
            .expect("chmod shared");
        let ep = shared.join("ctl.sock");
        {
            let listener = bind(ep.to_str().expect("utf8 endpoint"), stop.clone()).expect("bind");
            let mode = std::fs::metadata(&shared)
                .expect("shared dir metadata")
                .permissions()
                .mode();
            assert_eq!(
                mode & 0o777,
                0o777,
                "pre-existing shared dir must keep its mode"
            );
            drop(listener);
        }

        // Pre-existing dedicated mica-mux directory: still tightened (safe: it
        // is ours even across daemon restarts).
        let dedicated2 = base.join("mica-mux-preexisting");
        std::fs::create_dir_all(&dedicated2).expect("mkdir dedicated2");
        std::fs::set_permissions(&dedicated2, std::fs::Permissions::from_mode(0o755))
            .expect("chmod dedicated2");
        let ep = dedicated2.join("ctl.sock");
        {
            let listener = bind(ep.to_str().expect("utf8 endpoint"), stop).expect("bind");
            let mode = std::fs::metadata(&dedicated2)
                .expect("dedicated2 dir metadata")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o700, "dedicated mica-mux dir must be 0700");
            drop(listener);
        }

        let _ = std::fs::remove_dir_all(&base);
    }
}
