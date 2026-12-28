//! P2-4(1.0.9 大审查):泄漏前杀子链的集成锁——退出路径靠它保证
//! powershell 不漏成孤儿(1.0.4/1.0.5 的核心修复,此前无测试)。
#![cfg(windows)]

use std::process::Command;
use std::time::{Duration, Instant};

use mica_core::pty::PtySession;
use portable_pty::CommandBuilder;

/// 测试退出时兜底清杀孙进程(断言失败的路径上不能泄漏真进程)。
struct GcKill(u32);

impl Drop for GcKill {
    fn drop(&mut self) {
        let _ = Command::new("taskkill")
            .args(["/PID", &self.0.to_string(), "/F", "/T"])
            .output();
    }
}

#[test]
fn kill_child_terminates_and_reaps() {
    let (mut session, reader) =
        PtySession::spawn(CommandBuilder::new("powershell.exe"), 80, 24).expect("spawn");
    // 启动即发 ESC[6n 等应答:替终端应答,防 powershell 阻塞(契约见 pty.rs)
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut buf = Vec::new();
    while Instant::now() < deadline {
        if let Some(chunk) = reader.recv_timeout(Duration::from_millis(500)) {
            buf.extend_from_slice(&chunk);
            let pending = buf.windows(4).filter(|w| *w == b"\x1b[6n").count();
            let answered = buf.windows(2).filter(|w| *w == b"\x1b[1").count();
            for _ in answered..pending {
                session.write(b"\x1b[1;1R").expect("reply DSR");
            }
            buf.clear();
            buf.extend_from_slice(&chunk); // 简化:重复无妨
            if pending > 0 {
                break;
            }
        }
    }
    session.kill_child();
    // 收割:try_wait 应在宽限内报告已退出(非阻塞语义)
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        match session.try_wait() {
            Ok(Some(_)) => break,
            _ if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(200)),
            _ => panic!("kill_child 后 try_wait 未收割"),
        }
    }
}

/// F4-03 回归:detached/独立控制台的孙进程此前不在任何回收覆盖内
/// (TerminateProcess 只杀直接子,孤儿注册表只记 child_pid)。
/// spawn 即挂入的 Job Object(仅成员关系,R3 终审去 KILL_ON_JOB_CLOSE)让 kill_child 的
/// TerminateJobObject 把它一并收割。
#[test]
fn kill_child_kills_detached_grandchild() {
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let pid_file =
        std::env::temp_dir().join(format!("mica-gc-{}-{unique}.pid", std::process::id()));
    let (mut session, reader) = PtySession::spawn(
        {
            let mut cmd = CommandBuilder::new("powershell.exe");
            cmd.arg("-NoLogo");
            cmd.arg("-NoProfile");
            cmd.arg("-NonInteractive");
            cmd.arg("-Command");
            cmd.arg(format!(
                "$p = Start-Process cmd -ArgumentList '/c','ping -n 60 127.0.0.1' \
                 -WindowStyle Hidden -PassThru; \
                 Set-Content -LiteralPath '{}' -Value $p.Id",
                pid_file.display()
            ));
            cmd
        },
        80,
        24,
    )
    .expect("spawn shell");
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut buf = Vec::new();
    let mut answered = 0usize;
    let gc_pid: u32 = loop {
        if let Ok(text) = std::fs::read_to_string(&pid_file) {
            break text.trim().parse().expect("grandchild pid in file");
        }
        // DSR 应答:替终端替 powershell 撑过启动期光标查询
        if let Some(chunk) = reader.recv_timeout(Duration::from_millis(200)) {
            buf.extend_from_slice(&chunk);
            let pending = buf.windows(4).filter(|w| *w == b"\x1b[6n").count();
            for _ in answered..pending {
                session.write(b"\x1b[1;1R").expect("reply DSR");
            }
            answered = pending;
        }
        assert!(
            Instant::now() < deadline,
            "孙进程未及登记: {}",
            String::from_utf8_lossy(&buf)
        );
    };
    let _ = std::fs::remove_file(&pid_file);
    let _gc = GcKill(gc_pid); // 断言失败路径的清杀兜底
    session.kill_child();
    // 收割直接子(非阻塞语义,同上一测试的宽限循环)
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        match session.try_wait() {
            Ok(Some(_)) => break,
            _ if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(200)),
            _ => panic!("kill_child 后 try_wait 未收割"),
        }
    }
    // 孙进程必须已被作业终止:tasklist 查不到该 PID(CSV 列整字匹配)
    let deadline = Instant::now() + Duration::from_secs(15);
    let needle = format!("\"{gc_pid}\"");
    loop {
        let output = Command::new("tasklist")
            .args(["/FI", &format!("PID eq {gc_pid}"), "/NH", "/FO", "CSV"])
            .output()
            .expect("tasklist");
        let text = String::from_utf8_lossy(&output.stdout);
        if !text.contains(&needle) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "detached 孙进程 {gc_pid} 在 kill_child 后存活(F4-03 回归)"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}
