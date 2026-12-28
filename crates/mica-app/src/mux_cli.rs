//! `mica mux ...` CLI subcommands for the v2 `mica-mux` control plane (#194 / #209).

use std::process::Stdio;
use std::time::{Duration, Instant};

use mica_mux::client::MuxClient;
use mica_mux::endpoint::{ctl_endpoint, inspect_endpoint};
use mica_mux::protocol::{MicaPaneInfo, PROTOCOL_VERSION};
use mica_mux::server::MuxConfig;
use mica_mux::transport::probe_running;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const DETACHED_PROCESS: u32 = 0x0000_0008;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum MuxAction {
    Help,
    Endpoint {
        json: bool,
    },
    Status {
        json: bool,
        socket: Option<String>,
    },
    Start {
        daemon: bool,
        socket: Option<String>,
        idle_grace_secs: Option<u64>,
    },
    Serve {
        socket: Option<String>,
        idle_grace_secs: Option<u64>,
    },
    Attach {
        pane_id: Option<u64>,
        socket: Option<String>,
    },
    KillServer {
        socket: Option<String>,
    },
}

pub(crate) fn parse_args(args: &[String]) -> Result<MuxAction, String> {
    let Some(sub) = args.first().map(String::as_str) else {
        return Ok(MuxAction::Help);
    };
    let rest = &args[1..];
    match sub {
        "--help" | "-h" | "help" => Ok(MuxAction::Help),
        "endpoint" => {
            let mut json = false;
            for arg in rest {
                match arg.as_str() {
                    "--json" => json = true,
                    other => return Err(format!("mica mux endpoint: unknown flag `{other}`")),
                }
            }
            Ok(MuxAction::Endpoint { json })
        }
        "status" => {
            let mut json = false;
            let mut socket = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--json" => json = true,
                    "--socket" => {
                        i += 1;
                        let val = rest.get(i).ok_or_else(|| {
                            "mica mux status: --socket requires a value".to_owned()
                        })?;
                        socket = Some(val.clone());
                    }
                    other => return Err(format!("mica mux status: unknown flag `{other}`")),
                }
                i += 1;
            }
            Ok(MuxAction::Status { json, socket })
        }
        "start" | "serve" => {
            let mut daemon = false;
            let mut socket = None;
            let mut idle_grace_secs = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--daemon" if sub == "start" => daemon = true,
                    "--socket" => {
                        i += 1;
                        let val = rest
                            .get(i)
                            .ok_or_else(|| format!("mica mux {sub}: --socket requires a value"))?;
                        socket = Some(val.clone());
                    }
                    "--idle-grace-secs" => {
                        i += 1;
                        let raw = rest.get(i).ok_or_else(|| {
                            format!("mica mux {sub}: --idle-grace-secs requires a value")
                        })?;
                        let secs = raw.parse::<u64>().map_err(|_| {
                            format!(
                                "mica mux {sub}: --idle-grace-secs must be a non-negative integer"
                            )
                        })?;
                        idle_grace_secs = Some(secs);
                    }
                    other => return Err(format!("mica mux {sub}: unknown flag `{other}`")),
                }
                i += 1;
            }
            if sub == "serve" {
                Ok(MuxAction::Serve {
                    socket,
                    idle_grace_secs,
                })
            } else {
                Ok(MuxAction::Start {
                    daemon,
                    socket,
                    idle_grace_secs,
                })
            }
        }
        "attach" => {
            let mut pane_id = None;
            let mut socket = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--pane" => {
                        i += 1;
                        let raw = rest
                            .get(i)
                            .ok_or_else(|| "mica mux attach: --pane requires a value".to_owned())?;
                        pane_id = Some(raw.parse::<u64>().map_err(|_| {
                            "mica mux attach: --pane must be a positive integer".to_owned()
                        })?);
                    }
                    "--socket" => {
                        i += 1;
                        let val = rest.get(i).ok_or_else(|| {
                            "mica mux attach: --socket requires a value".to_owned()
                        })?;
                        socket = Some(val.clone());
                    }
                    other => return Err(format!("mica mux attach: unknown flag `{other}`")),
                }
                i += 1;
            }
            Ok(MuxAction::Attach { pane_id, socket })
        }
        "kill-server" => {
            let mut socket = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--socket" => {
                        i += 1;
                        let val = rest.get(i).ok_or_else(|| {
                            "mica mux kill-server: --socket requires a value".to_owned()
                        })?;
                        socket = Some(val.clone());
                    }
                    other => return Err(format!("mica mux kill-server: unknown flag `{other}`")),
                }
                i += 1;
            }
            Ok(MuxAction::KillServer { socket })
        }
        other => Err(format!("mica mux: unknown subcommand `{other}`")),
    }
}

pub(crate) fn run(args: &[String]) -> i32 {
    let action = match parse_args(args) {
        Ok(action) => action,
        Err(msg) => {
            eprintln!("{msg}");
            print_usage();
            return 2;
        }
    };
    match action {
        MuxAction::Help => {
            print_usage();
            0
        }
        MuxAction::Endpoint { json } => {
            let info = inspect_endpoint();
            if json {
                println!(
                    "{}",
                    serde_json::to_string(&info).unwrap_or_else(|_| "{}".into())
                );
            } else {
                println!("ctl_endpoint: {}", info.ctl_endpoint);
                println!("running: {}", info.running);
                println!("protocol_version: {}", info.protocol_version);
            }
            0
        }
        MuxAction::Status { json, socket } => run_status(json, socket),
        MuxAction::Start {
            daemon,
            socket,
            idle_grace_secs,
        } => run_start(daemon, socket, idle_grace_secs),
        MuxAction::Serve {
            socket,
            idle_grace_secs,
        } => run_serve(socket, idle_grace_secs),
        MuxAction::Attach { pane_id, socket } => run_attach(pane_id, socket),
        MuxAction::KillServer { socket } => run_kill_server(socket),
    }
}

fn print_usage() {
    println!(
        "mica mux endpoint [--json]\n\
mica mux status [--json] [--socket PATH]\n\
mica mux start [--daemon] [--socket PATH] [--idle-grace-secs N]\n\
mica mux attach [--pane ID] [--socket PATH]\n\
mica mux kill-server [--socket PATH]"
    );
}

fn run_status(json: bool, socket: Option<String>) -> i32 {
    let endpoint = socket.unwrap_or_else(ctl_endpoint);
    let running = probe_running(&endpoint);
    let pane_count = if running {
        query_pane_count(&endpoint).unwrap_or(0)
    } else {
        0
    };
    if json {
        let payload = serde_json::json!({
            "ctl_endpoint": endpoint,
            "running": running,
            "protocol_version": PROTOCOL_VERSION,
            "pane_count": pane_count,
        });
        println!("{payload}");
    } else {
        println!("ctl_endpoint: {endpoint}");
        println!("running: {running}");
        println!("protocol_version: {PROTOCOL_VERSION}");
        println!("pane_count: {pane_count}");
    }
    0
}

fn query_pane_count(endpoint: &str) -> Option<usize> {
    let mut client = MuxClient::connect(endpoint).ok()?;
    let hello = client.hello("mica-cli", false).ok()?;
    if !hello.ok {
        return None;
    }
    let resp = client
        .call("pane.list", serde_json::json!({}), Duration::from_secs(3))
        .ok()?;
    if !resp.ok {
        return None;
    }
    let panes: Vec<MicaPaneInfo> = serde_json::from_value(resp.result.unwrap_or_default()).ok()?;
    Some(panes.len())
}

fn run_start(daemon: bool, socket: Option<String>, idle_grace_secs: Option<u64>) -> i32 {
    let endpoint = socket.clone().unwrap_or_else(ctl_endpoint);
    if probe_running(&endpoint) {
        println!("{endpoint}");
        return 0;
    }
    if !daemon {
        return run_serve(socket, idle_grace_secs);
    }
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("mica mux start: cannot resolve current executable: {e}");
            return 1;
        }
    };
    let mut cmd = std::process::Command::new(exe);
    cmd.args(["mux", "serve"]);
    if let Some(ref ep) = socket {
        cmd.args(["--socket", ep]);
    }
    if let Some(secs) = idle_grace_secs {
        cmd.args(["--idle-grace-secs", &secs.to_string()]);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS);
    }
    if let Err(e) = cmd.spawn() {
        eprintln!("mica mux start: failed to spawn daemon: {e}");
        return 1;
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if probe_running(&endpoint) {
            println!("{endpoint}");
            return 0;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    eprintln!("mica mux start: daemon did not become ready at {endpoint}");
    1
}

/// F12-01:`mux serve` 的"更新优雅停机"命名事件名,由端点派生
/// (同一端点必同名)。更新器在放行 msiexec 前置位该事件,守护进程
/// 据此走 `shutdown_graceful`,而不是被 Restart Manager 硬杀。
pub(crate) fn update_stop_event_name(endpoint: &str) -> String {
    format!(r"Local\mica-mux-update-shutdown-{:016x}", fnv1a64(endpoint))
}

/// FNV-1a 64(零依赖稳定哈希;仅用于事件命名,非安全用途)。
fn fnv1a64(text: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// 创建"更新优雅停机"命名事件(手动复位、初始未置位)。创建失败仅记
/// 日志返回 None——更新器侧会退化为等待超时并给出 kill-server 指引。
fn create_update_stop_event(endpoint: &str) -> Option<windows::Win32::Foundation::HANDLE> {
    use windows::Win32::System::Threading::CreateEventW;
    use windows::core::PCWSTR;
    let name = update_stop_event_name(endpoint);
    let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
    // SAFETY: 名字缓冲存活至调用返回;句柄交由托盘线程等待
    unsafe {
        match CreateEventW(None, true, false, PCWSTR(wide.as_ptr())) {
            Ok(handle) if !handle.is_invalid() => Some(handle),
            Ok(_) => None,
            Err(e) => {
                eprintln!("mica mux serve: 更新停机事件创建失败({e});更新期间请手动 kill-server");
                None
            }
        }
    }
}

fn run_serve(socket: Option<String>, idle_grace_secs: Option<u64>) -> i32 {
    // 无 GUI 守护:System 模式一次性 eprintln 提示(报告第 10 节:System
    // conhost 吞 OSC 颜色查询,TUI 黑屏;GUI 侧由弹窗延迟队列提示)。
    if matches!(
        mica_core::pty::sanitize_conpty_host_path(),
        mica_core::pty::ConptyHostMode::System
    ) && mica_core::pty::conpty_system_notice_pending()
    {
        mica_core::pty::mark_conpty_system_notice_shown();
        eprintln!(
            "[mux] 注意:使用系统自带 ConPTY(exe 旁无 conpty.dll)。系统版本会拦截颜色查询,\
             Claude Code 等 TUI 可能黑屏;建议放置 conpty.dll + OpenConsole.exe\
             (scripts/fetch-conpty.ps1,MSI 安装版已内置)。"
        );
    }
    let mut cfg = MuxConfig {
        gui_launcher: Some(mica_mux::server::default_gui_launcher()),
        ..MuxConfig::default()
    };
    if let Some(ep) = socket {
        cfg.endpoint = ep;
    }
    if let Some(secs) = idle_grace_secs {
        cfg.idle_grace = Duration::from_secs(secs);
    }
    let stop_event = create_update_stop_event(&cfg.endpoint);
    match mica_mux::server::start(cfg) {
        Ok(running) => {
            crate::mux_tray::run_with_tray(running, stop_event);
            0
        }
        Err(e) => {
            eprintln!("mica mux serve: {e}");
            1
        }
    }
}

fn run_attach(pane_id: Option<u64>, socket: Option<String>) -> i32 {
    if let Some(ref ep) = socket {
        // SAFETY: invoked synchronously before starting the GUI thread.
        unsafe {
            std::env::set_var("MICA_MUX_SOCKET", ep);
        }
    }
    let endpoint = socket.clone().unwrap_or_else(ctl_endpoint);
    if !probe_running(&endpoint) {
        let code = run_start(true, socket, None);
        if code != 0 {
            return code;
        }
    }
    crate::app::run_attach_mux(pane_id);
    0
}

fn run_kill_server(socket: Option<String>) -> i32 {
    let endpoint = socket.unwrap_or_else(ctl_endpoint);
    if !probe_running(&endpoint) {
        eprintln!("mica-mux is not running at {endpoint}");
        return 1;
    }
    let mut client = match MuxClient::connect(&endpoint) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("mica mux kill-server: connect failed: {e}");
            return 1;
        }
    };
    let _ = client.hello("mica-cli", false);
    match client.call(
        "server.shutdown",
        serde_json::json!({}),
        Duration::from_secs(5),
    ) {
        Ok(resp) if resp.ok => 0,
        Ok(resp) => {
            let msg = resp
                .error
                .map(|e| format!("{}: {}", e.code, e.message))
                .unwrap_or_else(|| "unknown error".into());
            eprintln!("mica mux kill-server: {msg}");
            1
        }
        Err(e) => {
            // Connection may close immediately as the daemon tears down after acknowledging.
            if e.kind() == std::io::ErrorKind::UnexpectedEof {
                0
            } else {
                eprintln!("mica mux kill-server: {e}");
                1
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|v| (*v).to_owned()).collect()
    }

    #[test]
    fn parse_mux_endpoint_and_status() {
        assert_eq!(
            parse_args(&s(&["endpoint", "--json"])),
            Ok(MuxAction::Endpoint { json: true })
        );
        assert_eq!(
            parse_args(&s(&["endpoint"])),
            Ok(MuxAction::Endpoint { json: false })
        );
        assert_eq!(
            parse_args(&s(&["status", "--json", "--socket", r"\\.\pipe\test"])),
            Ok(MuxAction::Status {
                json: true,
                socket: Some(r"\\.\pipe\test".into()),
            })
        );
        assert_eq!(
            parse_args(&s(&["start", "--daemon", "--idle-grace-secs", "45"])),
            Ok(MuxAction::Start {
                daemon: true,
                socket: None,
                idle_grace_secs: Some(45),
            })
        );
        assert_eq!(
            parse_args(&s(&[
                "attach",
                "--pane",
                "42",
                "--socket",
                r"\\.\pipe\test"
            ])),
            Ok(MuxAction::Attach {
                pane_id: Some(42),
                socket: Some(r"\\.\pipe\test".into()),
            })
        );
        assert_eq!(
            parse_args(&s(&["kill-server"])),
            Ok(MuxAction::KillServer { socket: None })
        );
        assert!(parse_args(&s(&["endpoint", "--bogus"])).is_err());
        assert!(parse_args(&s(&["unknown"])).is_err());
    }

    #[test]
    fn update_stop_event_name_is_endpoint_derived_and_stable() {
        // F12-01:同端点必同名(更新器与守护进程两侧独立计算必须对齐),
        // 不同端点不同名(多守护进程互不误伤)。
        let a = update_stop_event_name(r"\\.\pipe\mica-mux-ctl");
        let b = update_stop_event_name(r"\\.\pipe\mica-mux-ctl");
        let other = update_stop_event_name(r"\\.\pipe\custom-socket");
        assert_eq!(a, b);
        assert_ne!(a, other);
        assert!(a.starts_with(r"Local\mica-mux-update-shutdown-"), "{a}");
        assert_eq!(a.len(), "Local\\mica-mux-update-shutdown-".len() + 16);
    }
}
