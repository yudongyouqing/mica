//! Cross-platform full-duplex NDJSON transport (Windows Named Pipe / POSIX UDS).

use std::io::{self, BufRead, BufReader, Read, Write};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use crate::protocol::MAX_CTL_LINE_BYTES;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use self::windows as imp;

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use self::unix as imp;

pub use imp::{ConnReader, ConnWriter, Listener, connect, probe_running, shutdown_writer};

/// Read one bounded UTF-8 NDJSON line (`\n`-terminated, max `MAX_CTL_LINE_BYTES`).
/// Returns `Ok(None)` on clean EOF.
pub fn read_ndjson_line<R: Read>(reader: &mut BufReader<R>) -> io::Result<Option<String>> {
    let mut buf = Vec::with_capacity(256);
    loop {
        let avail = reader.fill_buf()?;
        if avail.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
            if buf.len() + pos > MAX_CTL_LINE_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "control frame exceeds MAX_CTL_LINE_BYTES",
                ));
            }
            buf.extend_from_slice(&avail[..pos]);
            reader.consume(pos + 1);
            break;
        }
        if buf.len() + avail.len() > MAX_CTL_LINE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "control frame exceeds MAX_CTL_LINE_BYTES",
            ));
        }
        let n = avail.len();
        buf.extend_from_slice(avail);
        reader.consume(n);
    }
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Write one NDJSON frame (`json + '\n'`) and flush.
pub fn write_ndjson_line<W: Write>(writer: &mut W, json_line: &str) -> io::Result<()> {
    writer.write_all(json_line.as_bytes())?;
    writer.write_all(b"\n")?;
    writer.flush()
}

/// Bind a control-plane listener with OS-enforced current-user isolation.
pub fn bind(endpoint: &str, stop: Arc<AtomicBool>) -> io::Result<Listener> {
    imp::bind(endpoint, stop)
}
