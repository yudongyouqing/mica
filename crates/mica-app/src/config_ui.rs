//! Local loopback HTTP server for `mica +config-ui`.
//!
//! Serves the standalone `docs/config-editor.html` studio and bridges it to
//! `%APPDATA%\mica\config` + all 630 embedded themes with a per-session CSPRNG
//! token so edits validate through `mica_core::config::settings::resolve` and
//! hot-reload live Mica windows immediately upon save.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const STUDIO_HTML: &str = include_str!("../../../docs/config-editor.html");
const MAX_BODY_BYTES: usize = 512 * 1024;
const MAX_IMAGE_BYTES: u64 = 32 * 1024 * 1024;

pub(crate) fn run(args: &[String]) -> i32 {
    let mut no_open = false;
    for arg in args {
        match arg.as_str() {
            "--no-open" => no_open = true,
            _ => {
                eprintln!("用法: mica +config-ui [--no-open]");
                return 2;
            }
        }
    }
    let config_path = mica_core::config::user_config_path();
    let listener = match TcpListener::bind("127.0.0.1:0") {
        Ok(l) => l,
        Err(e) => {
            eprintln!("mica +config-ui: 无法监听 127.0.0.1: {e}");
            return 1;
        }
    };
    let port = match listener.local_addr() {
        Ok(addr) => addr.port(),
        Err(e) => {
            eprintln!("mica +config-ui: 获取监听端口失败: {e}");
            return 1;
        }
    };
    let token = generate_token();
    let url = format!("http://127.0.0.1:{port}/?token={token}");
    println!("Mica Config Studio 已启动: {url}");
    println!("配置文件: {}", config_path.display());
    println!("保存后打开中的 Mica 窗口将自动热重载；按 Ctrl+C 或在页面点击「关闭服务」退出。");
    if !no_open {
        open_in_browser(&url);
    }
    let shutdown = Arc::new(AtomicBool::new(false));
    serve_loop(listener, config_path, token, shutdown);
    0
}

fn generate_token() -> String {
    let a = RandomState::new().build_hasher().finish();
    let b = RandomState::new().build_hasher().finish();
    format!("{a:016x}{b:016x}")
}

fn open_in_browser(url: &str) {
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let wide = windows::core::HSTRING::from(url);
    // SAFETY: Standard Win32 shell open for an http://127.0.0.1 URL.
    unsafe {
        ShellExecuteW(
            None,
            windows::core::w!("open"),
            windows::core::PCWSTR(wide.as_ptr()),
            None,
            None,
            SW_SHOWNORMAL,
        );
    }
}

fn serve_loop(
    listener: TcpListener,
    config_path: PathBuf,
    token: String,
    shutdown: Arc<AtomicBool>,
) {
    let _ = listener.set_nonblocking(true);
    let themes_json = Arc::new(
        serde_json::to_vec(&mica_core::config::theme::list_themes())
            .unwrap_or_else(|_| b"[]".to_vec()),
    );
    while !shutdown.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                handle_connection(stream, &config_path, &token, &themes_json, &shutdown);
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(_) => break,
        }
    }
}

fn handle_connection(
    mut stream: TcpStream,
    config_path: &Path,
    token: &str,
    themes_json: &[u8],
    shutdown: &AtomicBool,
) {
    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    });
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
        return;
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("/");
    let (path, query) = target.split_once('?').map_or((target, ""), |(p, q)| (p, q));

    let mut content_length: usize = 0;
    let mut header_token: Option<String> = None;
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let trimmed = line.trim_end_matches(['\r', '\n']);
                if trimmed.is_empty() {
                    break;
                }
                if let Some((k, v)) = trimmed.split_once(':') {
                    if k.eq_ignore_ascii_case("content-length") {
                        content_length = v.trim().parse().unwrap_or(0);
                    } else if k.eq_ignore_ascii_case("x-mica-token") {
                        header_token = Some(v.trim().to_string());
                    }
                }
            }
        }
    }

    if content_length > MAX_BODY_BYTES {
        write_json(
            &mut stream,
            "413 Payload Too Large",
            br#"{"ok":false,"error":"request body too large"}"#,
        );
        return;
    }

    let mut body = vec![0u8; content_length];
    if content_length > 0 && reader.read_exact(&mut body).is_err() {
        write_json(
            &mut stream,
            "400 Bad Request",
            br#"{"ok":false,"error":"incomplete body"}"#,
        );
        return;
    }

    if method == "GET" && (path == "/" || path == "/index.html") {
        write_response(
            &mut stream,
            "200 OK",
            "text/html; charset=utf-8",
            STUDIO_HTML.as_bytes(),
        );
        return;
    }

    if path.starts_with("/api/") {
        let query_token = query_param(query, "token");
        let authed = header_token.as_deref() == Some(token)
            || (path == "/api/bg-preview" && query_token.as_deref() == Some(token));
        if !authed {
            write_json(
                &mut stream,
                "403 Forbidden",
                br#"{"ok":false,"error":"invalid token"}"#,
            );
            return;
        }
    }

    match (method, path) {
        ("GET", "/api/state") => {
            let raw = std::fs::read_to_string(config_path).unwrap_or_default();
            let payload = serde_json::json!({
                "path": config_path.display().to_string(),
                "exists": config_path.exists(),
                "raw": raw,
            });
            write_json(&mut stream, "200 OK", payload.to_string().as_bytes());
        }
        ("GET", "/api/themes") => {
            write_json(&mut stream, "200 OK", themes_json);
        }
        ("POST", "/api/validate") => {
            let text = String::from_utf8_lossy(&body);
            match validate_source(&text) {
                Ok(()) => write_json(&mut stream, "200 OK", br#"{"ok":true}"#),
                Err(errors) => {
                    let payload = serde_json::json!({ "ok": false, "errors": errors });
                    write_json(
                        &mut stream,
                        "400 Bad Request",
                        payload.to_string().as_bytes(),
                    );
                }
            }
        }
        ("POST", "/api/save") => {
            let text = String::from_utf8_lossy(&body);
            if let Err(errors) = validate_source(&text) {
                let payload = serde_json::json!({ "ok": false, "errors": errors });
                write_json(
                    &mut stream,
                    "400 Bad Request",
                    payload.to_string().as_bytes(),
                );
                return;
            }
            match save_atomic(config_path, &text) {
                Ok(()) => {
                    let payload = serde_json::json!({
                        "ok": true,
                        "path": config_path.display().to_string(),
                    });
                    write_json(&mut stream, "200 OK", payload.to_string().as_bytes());
                }
                Err(e) => {
                    let payload = serde_json::json!({ "ok": false, "errors": [e] });
                    write_json(
                        &mut stream,
                        "500 Internal Server Error",
                        payload.to_string().as_bytes(),
                    );
                }
            }
        }
        ("GET", "/api/bg-preview") => {
            let Some(img_path) = query_param(query, "path") else {
                write_json(&mut stream, "400 Bad Request", br#"{"ok":false}"#);
                return;
            };
            serve_local_image(&mut stream, Path::new(&img_path));
        }
        ("POST", "/api/shutdown") => {
            shutdown.store(true, Ordering::Relaxed);
            write_json(&mut stream, "200 OK", br#"{"ok":true}"#);
        }
        _ => {
            write_response(
                &mut stream,
                "404 Not Found",
                "text/plain; charset=utf-8",
                b"not found",
            );
        }
    }
}

fn validate_source(source: &str) -> Result<(), Vec<String>> {
    match mica_core::config::settings::resolve(source) {
        Ok(_) => Ok(()),
        Err(err) => {
            let mut msgs = Vec::new();
            for p in err.parse {
                msgs.push(format!("第 {} 行: {}", p.line, p.reason));
            }
            msgs.extend(err.values);
            Err(msgs)
        }
    }
}

fn save_atomic(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("无法创建目录 {}: {e}", parent.display()))?;
    }
    let tmp = path.with_extension("mica-tmp");
    std::fs::write(&tmp, content.as_bytes()).map_err(|e| format!("写入临时文件失败: {e}"))?;
    if let Err(e) = std::fs::rename(&tmp, path) {
        // Windows rename onto an existing target can fail; fall back to direct write.
        let _ = std::fs::remove_file(&tmp);
        std::fs::write(path, content.as_bytes()).map_err(|w| format!("写入配置失败 ({e}; {w})"))?;
    }
    Ok(())
}

fn serve_local_image(stream: &mut TcpStream, path: &Path) {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());
    let mime = match ext.as_deref() {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("bmp") => "image/bmp",
        Some("webp") => "image/webp",
        _ => {
            write_response(
                stream,
                "400 Bad Request",
                "text/plain; charset=utf-8",
                b"unsupported image extension",
            );
            return;
        }
    };
    let Ok(meta) = std::fs::metadata(path) else {
        write_response(
            stream,
            "404 Not Found",
            "text/plain; charset=utf-8",
            b"not found",
        );
        return;
    };
    if !meta.is_file() || meta.len() > MAX_IMAGE_BYTES {
        write_response(
            stream,
            "413 Payload Too Large",
            "text/plain; charset=utf-8",
            b"image too large",
        );
        return;
    }
    match std::fs::read(path) {
        Ok(bytes) => write_response(stream, "200 OK", mime, &bytes),
        Err(_) => write_response(
            stream,
            "404 Not Found",
            "text/plain; charset=utf-8",
            b"not found",
        ),
    }
}

fn query_param(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == key
        {
            return Some(percent_decode(v));
        }
    }
    None
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        if bytes[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn write_json(stream: &mut TcpStream, status: &str, body: &[u8]) {
    write_response(stream, status, "application/json; charset=utf-8", body);
}

fn write_response(stream: &mut TcpStream, status: &str, content_type: &str, body: &[u8]) {
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn http_req(port: u16, req: &str) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.write_all(req.as_bytes()).unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).unwrap();
        resp
    }

    #[test]
    fn config_ui_server_authenticates_validates_and_saves() {
        let dir = std::env::temp_dir().join(format!("mica-cfg-ui-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cfg_path = dir.join("config");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let token = "testtoken1234".to_string();
        let shutdown = Arc::new(AtomicBool::new(false));
        let handle = {
            let cfg_path = cfg_path.clone();
            let token = token.clone();
            let shutdown = Arc::clone(&shutdown);
            std::thread::spawn(move || serve_loop(listener, cfg_path, token, shutdown))
        };

        let root = http_req(port, "GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
        assert!(root.starts_with("HTTP/1.1 200 OK"));
        assert!(root.contains("Mica Config Studio"));

        let unauth = http_req(port, "GET /api/state HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
        assert!(unauth.starts_with("HTTP/1.1 403 Forbidden"));

        let themes = http_req(
            port,
            &format!(
                "GET /api/themes HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Mica-Token: {token}\r\n\r\n"
            ),
        );
        assert!(themes.starts_with("HTTP/1.1 200 OK"));
        assert!(themes.contains("\"Dracula\""));

        let bad_body = "strip-active-tab-mix = 9.9\n";
        let bad_resp = http_req(
            port,
            &format!(
                "POST /api/save HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Mica-Token: {token}\r\nContent-Length: {}\r\n\r\n{bad_body}",
                bad_body.len()
            ),
        );
        assert!(bad_resp.starts_with("HTTP/1.1 400 Bad Request"));
        assert!(!cfg_path.exists(), "invalid config must not be written");

        let ok_body = "theme = Dracula\nstrip-active-tab-mix = 0.25\nbackground-opacity = 0.92\n";
        let ok_resp = http_req(
            port,
            &format!(
                "POST /api/save HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Mica-Token: {token}\r\nContent-Length: {}\r\n\r\n{ok_body}",
                ok_body.len()
            ),
        );
        assert!(ok_resp.starts_with("HTTP/1.1 200 OK"));
        assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), ok_body);

        let bye = http_req(
            port,
            &format!(
                "POST /api/shutdown HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Mica-Token: {token}\r\nContent-Length: 0\r\n\r\n"
            ),
        );
        assert!(bye.starts_with("HTTP/1.1 200 OK"));
        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
