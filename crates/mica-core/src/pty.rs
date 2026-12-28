//! Pseudo-terminal sessions backed by portable-pty (ConPTY on Windows,
//! openpty elsewhere). A session owns the child; dropping it kills the child
//! so neither tests nor the app leak shells.

use std::io::{self, Read, Write};
use std::time::Duration;

use portable_pty::{Child, CommandBuilder, ExitStatus, MasterPty, PtySize, native_pty_system};

/// Reader half: child output, delivered in chunks from a background thread.
pub struct PtyReader {
    rx: std::sync::mpsc::Receiver<Vec<u8>>,
}

impl PtyReader {
    /// Next chunk of output, or `None` on timeout *or* pty close —
    /// use `PtySession::try_wait` to tell a child exit apart from a quiet pty.
    pub fn recv_timeout(&self, timeout: Duration) -> Option<Vec<u8>> {
        self.rx.recv_timeout(timeout).ok()
    }

    /// Block until the next chunk arrives. Unlike `recv_timeout`, a `None`
    /// here is unambiguous: it means *only* that the pty reader thread has
    /// hung up (channel disconnected — pty closed or app shut down). A
    /// quiet-but-alive pty keeps this parked. Pure channel plumbing, no GUI:
    /// this is what lets the app's forwarder thread park here and still
    /// notice shutdown without polling.
    pub fn recv_block(&self) -> Option<Vec<u8>> {
        self.rx.recv().ok()
    }

    /// 带超时的三态接收(T08 转发线程用):Timeout 用于空闲期做唤醒
    /// 重试,与断开(退场)严格区分——recv_timeout 把两者折叠成 None,
    /// 无法支撑"Post 失败后在空闲期自愈"。
    pub fn recv_event(&self, timeout: std::time::Duration) -> RecvEvent {
        match self.rx.recv_timeout(timeout) {
            Ok(chunk) => RecvEvent::Data(chunk),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => RecvEvent::Timeout,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => RecvEvent::Closed,
        }
    }
}

/// `recv_event` 的三态:数据 / 超时(继续等) / 断开(通道关闭)。
#[derive(Debug, PartialEq, Eq)]
pub enum RecvEvent {
    Data(Vec<u8>),
    Timeout,
    Closed,
}

/// 写端句柄(T08 二次返工):**只持写端 Arc 互斥,不持会话**——
/// writer 线程阻塞写时只卡这把锁,kill/resize/轮询走会话自身的字段,
/// 永不被阻塞写拖住(复核 3 的锁分离)。Clone 仅增加 Arc 引用
/// (`mica-mux` T1:锁外提取写端用),写仍共享同一把互斥,保序不变。
#[derive(Clone)]
pub struct PtyWriterHandle {
    writer: std::sync::Arc<std::sync::Mutex<Box<dyn Write + Send>>>,
}

impl PtyWriterHandle {
    pub fn write(&self, data: &[u8]) -> std::io::Result<()> {
        self.writer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .write_all(data)
    }

    /// 测试面:锁住写端(mica-mux T1 验证——阻塞写期间 `ServerState` 锁
    /// 必须可入;句柄可 Clone,守卫不牵连会话或全局状态)。
    #[doc(hidden)]
    pub fn block_writer_for_test(&self) -> std::sync::MutexGuard<'_, Box<dyn Write + Send>> {
        self.writer.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// A running child on a pseudo-terminal.
pub struct PtySession {
    /// 写端独立 Arc 互斥:句柄可在会话外分发(writer 线程),会话的
    /// write 同源;控制面(kill/resize/wait)不碰这把锁。
    writer: std::sync::Arc<std::sync::Mutex<Box<dyn Write + Send>>>,
    /// None = detached 占位(重启失败后的 Stopped 态,见 [`Self::detached`])。
    master: Option<Box<dyn MasterPty + Send>>,
    /// None = detached 占位:kill/try_wait 退化为无害操作,child_pid
    /// 恒 None(孤儿注册表/回收按"无子"处理)。
    child: Option<Box<dyn Child + Send + Sync>>,
    /// Windows:spawn 即建档的 Job Object + 自有进程句柄(F4-02 存活
    /// 复核 / F4-03 后代收割);detached 占位或建档降级为 None。非
    /// Windows 恒 None 且无读取点(占位字段保跨平台结构一致)。
    #[cfg_attr(not(windows), allow(dead_code))]
    native: Option<NativeChildGuard>,
}

/// Active Windows ConPTY host resolution mode (#189).
///
/// `portable-pty` attempts `LoadLibraryW("conpty.dll")` first (which Windows searches
/// in the executable's directory before `System32`) and falls back to `kernel32.dll`.
/// When both `conpty.dll` and `OpenConsole.exe` are placed alongside `mica.exe`,
/// Mica uses the bundled Microsoft ConPTY runtime instead of the OS-bundled host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConptyHostMode {
    Bundled { dir: std::path::PathBuf },
    System,
}

/// Detect whether `exe_dir` contains a complete bundled ConPTY runtime
/// (both `conpty.dll` and `OpenConsole.exe`).
pub fn detect_conpty_host(exe_dir: Option<&std::path::Path>) -> ConptyHostMode {
    if let Some(dir) = exe_dir
        && dir.join("conpty.dll").is_file()
        && dir.join("OpenConsole.exe").is_file()
    {
        return ConptyHostMode::Bundled {
            dir: dir.to_path_buf(),
        };
    }
    ConptyHostMode::System
}

/// Detect the ConPTY host mode for the running executable's directory.
pub fn current_conpty_host() -> ConptyHostMode {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(std::path::Path::to_path_buf));
    detect_conpty_host(exe_dir.as_deref())
}

fn same_directory(a: &std::path::Path, b: &std::path::Path) -> bool {
    if let (Ok(ca), Ok(cb)) = (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        return ca == cb;
    }
    #[cfg(windows)]
    {
        a.to_string_lossy()
            .trim_end_matches(['\\', '/'])
            .eq_ignore_ascii_case(b.to_string_lossy().trim_end_matches(['\\', '/']))
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

/// Pure PATH filter used by [`sanitize_conpty_host_path`]: strips third-party
/// directories containing `OpenConsole.exe` (e.g. WezTerm) while preserving
/// Mica's own bundled ConPTY directory when `bundled_dir` is `Some` so the `mica`
/// CLI remains reachable in child shells.
pub fn filter_conpty_path(
    path: &std::ffi::OsStr,
    bundled_dir: Option<&std::path::Path>,
) -> std::ffi::OsString {
    let kept: Vec<std::path::PathBuf> = std::env::split_paths(path)
        .filter(|dir| {
            if let Some(bundled) = bundled_dir
                && same_directory(dir, bundled)
            {
                return true;
            }
            // 目录下躺着 OpenConsole.exe = 第三方 ConPTY 宿主注入点,剔除
            !dir.join("OpenConsole.exe").is_file()
        })
        .collect();
    std::env::join_paths(kept).unwrap_or_else(|_| path.to_os_string())
}

/// ConPTY 宿主消毒(1.0.6 + #189):Windows 的 CreatePseudoConsole 在系统内部
/// 解析宿主 exe(OpenConsole/conhost),解析会扫进程 PATH——装了 WezTerm
/// 的机器上 F:\WezTerm 的 OpenConsole 抢位成功,我们的 ConPTY 会话寄生
/// 在第三方宿主里(与 WezTerm 版本无契约,行为不可控,实测现场)。
/// 解法零系统侵入:在 Mica 进程内剔除第三方"含 OpenConsole.exe 的 PATH 目录",
/// 同时若 Mica 自身可执行目录随包集成了 `conpty.dll` + `OpenConsole.exe` 则予以保留
/// (既启用新版随包 ConPTY,也不把 `[Bin]` 上的 `mica.exe` 从子 shell PATH 踢掉)。
pub fn sanitize_conpty_host_path() -> ConptyHostMode {
    // F4-04:生产入口(app::run / mux_cli)都先经这里,顺手完成一次进程级
    // DLL 搜索硬化——移除 CWD/PATH 植入面,随包模式不受影响。
    harden_dll_search_path();
    let mode = current_conpty_host();
    let bundled_dir = match &mode {
        ConptyHostMode::Bundled { dir } => Some(dir.as_path()),
        ConptyHostMode::System => None,
    };
    if let Some(path) = std::env::var_os("PATH") {
        let joined = filter_conpty_path(&path, bundled_dir);
        // SAFETY: run() 早期、单线程窗口创建前调用,无并发读者(调用点契约)
        unsafe {
            std::env::set_var("PATH", joined);
        }
    }
    mode
}

/// F4-04:DLL 搜索序硬化(进程级一次性,幂等)。`LoadLibraryW` 对裸名
/// `conpty.dll` 的默认搜索序包含**当前工作目录**:未随包分发(exe 旁无
/// conpty.dll)时,从攻击者控制的目录启动 mica,首次开 pty 即把该目录
/// 内的 conpty.dll 装进进程(PTY 读写、IPC、剪贴板全在攻击者手里)。
/// `SetDefaultDllDirectories(SEARCH_APPLICATION_DIR | SEARCH_SYSTEM32)`
/// 把搜索收敛为 exe 目录(System 模式回落 kernel32、随包模式 exe 目录
/// 首位,两者均不受影响)+ System32,剔除 CWD 与 PATH。在首次
/// `PtySession::spawn` 前的任意时点调用皆安全(惰性加载发生在 openpty)。
pub fn harden_dll_search_path() {
    #[cfg(windows)]
    win_native::harden_dll_search_once();
}

// ---- System ConPTY 一次性提示(2026-12-28 "mica 开 claude 黑屏"排查,报告第 10 节)----
//
// OS 自带 conhost 拦截并丢弃 OSC 10/11/12 颜色查询,Claude Code 等
// TUI 等背景色应答而永不渲染(黑屏);bundled ConPTY(1.25+)透传。GUI
// 侧在 System 模式首次启动时一次性提示引导 bundled。

/// 提示 marker 文件(用户配置目录;删除即可重新触发提示)。
fn conpty_notice_marker_path() -> Option<std::path::PathBuf> {
    crate::config::user_config_path()
        .parent()
        .map(|dir| dir.join("conpty-system-notice-shown"))
}

/// 纯路径版(测试用):是否待提示。
pub fn conpty_notice_pending_at(marker: &std::path::Path) -> bool {
    !marker.exists()
}

/// 纯路径版(测试用):标记已提示。父目录可能尚不存在(配置目录在首次
/// 写配置前不会建),先建目录再落 marker——否则每次启动都弹,失去
/// "一次性"语义。
pub fn mark_conpty_notice_at(marker: &std::path::Path) {
    if let Some(parent) = marker.parent()
        && let Err(e) = std::fs::create_dir_all(parent)
    {
        eprintln!("mica-core: conpty notice marker 目录创建失败: {e}");
    }
    if let Err(e) = std::fs::write(marker, b"1") {
        eprintln!("mica-core: conpty notice marker 写入失败: {e}");
    }
}

/// System 模式一次性提示是否待发(配置目录 marker 不存在)。
pub fn conpty_system_notice_pending() -> bool {
    conpty_notice_marker_path()
        .as_deref()
        .is_some_and(conpty_notice_pending_at)
}

/// 标记提示已发。
pub fn mark_conpty_system_notice_shown() {
    if let Some(marker) = conpty_notice_marker_path() {
        mark_conpty_notice_at(&marker);
    }
}

/// Windows 原生子进程跟踪与 DLL 硬化(F4-02/03/04)的私有实现。
#[cfg(windows)]
mod win_native {
    use std::io;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_QUOTA,
        PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, TerminateProcess, WaitForSingleObject,
    };

    // F4-03/F4-04 所需的最小 kernel32 声明:windows-sys 0.101 的
    // JobObjects / LibraryLoader feature 未启用(按审计约束不扩
    // Cargo.toml),签名与 windows-sys 同名声明逐字对齐。
    unsafe extern "system" {
        fn CreateJobObjectW(attributes: *const core::ffi::c_void, name: *const u16) -> HANDLE;
        fn SetInformationJobObject(
            job: HANDLE,
            class: i32,
            info: *const core::ffi::c_void,
            length: u32,
        ) -> i32;
        fn AssignProcessToJobObject(job: HANDLE, process: HANDLE) -> i32;
        fn TerminateJobObject(job: HANDLE, exit_code: u32) -> i32;
        fn SetDefaultDllDirectories(flags: u32) -> i32;
    }

    const JOBOBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: i32 = 9;

    #[repr(C)]
    struct JoBasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    struct JoIoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    struct JoExtendedLimitInformation {
        basic: JoBasicLimitInformation,
        io: JoIoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    /// F4-04:进程级一次性设置,幂等。
    pub(super) fn harden_dll_search_once() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            const LOAD_LIBRARY_SEARCH_APPLICATION_DIR: u32 = 0x200;
            const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x800;
            // SAFETY: 进程级 loader 策略,单次设置;不含 USER_DIRECTORIES
            //(本进程从不 AddDllDirectory),语义与 DEFAULT_DIRS 等价。
            unsafe {
                SetDefaultDllDirectories(
                    LOAD_LIBRARY_SEARCH_APPLICATION_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
                );
            }
        });
    }

    /// spawn 即建档的原生跟踪:自有进程句柄支撑 F4-02 的存活复核
    /// (内核在进程终止时 signaled 句柄,与退出码取值无关,259 哨兵不再
    /// 造成"永活");Job Object(无 KILL_ON_JOB_CLOSE)支撑 F4-03 的
    /// 整棵后代收割——仅显式 kill_child 走 TerminateJobObject,句柄
    /// 关闭(Drop/崩溃)不连坐成员。`job = None` 表示作业分配
    /// 降级(已记录),此时仍保留 259 复核与单进程终止能力。
    pub(super) struct NativeChildGuard {
        proc: HANDLE,
        job: Option<HANDLE>,
    }

    // 句柄仅在各平台 API 间传递(WaitForSingleObject/CloseHandle 任意线程
    // 皆可),无共享可变状态;会话本身跨线程持有(mux)。
    unsafe impl Send for NativeChildGuard {}
    unsafe impl Sync for NativeChildGuard {}

    impl NativeChildGuard {
        /// spawn 后立即建档:pid 取自存活子进程(portable-pty 仍持句柄,
        /// 进程对象不灭),不存在 PID 复用歧义。任一步失败只降级并记录,
        /// 不阻塞会话创建。
        pub(super) fn open(pid: Option<u32>) -> Option<Self> {
            let pid = pid?;
            // SAFETY: 只查询/等待/终止/配额权限;pid 来自刚 spawn 的子进程
            //(AssignProcessToJobObject 契约要求 SET_QUOTA|TERMINATE)。
            let proc = unsafe {
                OpenProcess(
                    PROCESS_QUERY_LIMITED_INFORMATION
                        | PROCESS_SYNCHRONIZE
                        | PROCESS_SET_QUOTA
                        | PROCESS_TERMINATE,
                    0,
                    pid,
                )
            };
            if proc.is_null() {
                eprintln!(
                    "mica-core: OpenProcess({pid}) failed: {}(259 复核/作业收割降级)",
                    io::Error::last_os_error()
                );
                return None;
            }
            let job = unsafe { CreateJobObjectW(core::ptr::null(), core::ptr::null()) };
            if job.is_null() {
                eprintln!(
                    "mica-core: CreateJobObjectW failed: {}(后代收割降级为单进程终止)",
                    io::Error::last_os_error()
                );
                return Some(Self { proc, job: None });
            }
            // 全零 limit_flags = 仅作业成员关系,不设任何限额:显式
            // kill_child 走 TerminateJobObject 整树收割(F4-03 孤儿防治),
            // 但句柄关闭(Drop/崩溃)不再连坐——用户从会话里启动的 GUI
            // 程序在 mica 异常退出时应存活(对齐 Windows Terminal 语义,
            // 正常退出路径本就逐会话显式收割,不依赖 KILL_ON_JOB_CLOSE)。
            let mut limits: JoExtendedLimitInformation = unsafe { std::mem::zeroed() };
            limits.basic.limit_flags = 0;
            let ok = unsafe {
                SetInformationJobObject(
                    job,
                    JOBOBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                    &limits as *const JoExtendedLimitInformation as *const core::ffi::c_void,
                    core::mem::size_of::<JoExtendedLimitInformation>() as u32,
                )
            };
            if ok == 0 {
                eprintln!(
                    "mica-core: SetInformationJobObject failed: {}(后代收割降级为单进程终止)",
                    io::Error::last_os_error()
                );
                unsafe { CloseHandle(job) };
                return Some(Self { proc, job: None });
            }
            // SAFETY: 私有 job 句柄 + 自有进程句柄;Win8+ 支持嵌套作业,
            // 分配失败(CI 外层作业限制等)只降级,不影响会话。
            if unsafe { AssignProcessToJobObject(job, proc) } == 0 {
                eprintln!(
                    "mica-core: AssignProcessToJobObject(pid {pid}) failed: {}(后代收割降级为单进程终止)",
                    io::Error::last_os_error()
                );
                return Some(Self { proc, job: None });
            }
            Some(Self {
                proc,
                job: Some(job),
            })
        }

        /// 进程已退出时返回真实退出码(F4-02):portable-pty 把退出码 259
        /// (STILL_ACTIVE 哨兵)与 GetExitCodeProcess 失败一律折叠成
        /// "仍在运行";这里以句柄 signaled 状态为准,与退出码取值无关。
        pub(super) fn exited_code(&self) -> Option<u32> {
            // SAFETY: 自有句柄上的零超时探测。
            let wait = unsafe { WaitForSingleObject(self.proc, 0) };
            if wait != WAIT_OBJECT_0 {
                return None;
            }
            let mut code: u32 = 0;
            // SAFETY: 同一句柄上的状态查询;失败按 None(与上游折叠一致)。
            if unsafe { GetExitCodeProcess(self.proc, &mut code) } != 0 {
                Some(code)
            } else {
                None
            }
        }

        /// 终止整棵作业树并如实上报结果(F4-03:kill 结果不再被吞——
        /// 依赖层 WinChildKiller 的成功/失败返回值是颠倒的,不可信,这里
        /// 直接检查 BOOL)。作业降级时至少对直接子进程做结果可查的终止。
        pub(super) fn terminate_tree(&self) -> io::Result<()> {
            let Some(job) = self.job else {
                // SAFETY: 自有句柄上的终止调用。
                return if unsafe { TerminateProcess(self.proc, 1) } != 0 {
                    Ok(())
                } else {
                    Err(io::Error::last_os_error())
                };
            };
            // SAFETY: 私有 job 句柄上的整树终止。
            if unsafe { TerminateJobObject(job, 1) } != 0 {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        }
    }

    impl Drop for NativeChildGuard {
        fn drop(&mut self) {
            // 关 job 句柄(无 KILL_ON_JOB_CLOSE,关闭不杀成员):正常路径
            // 已在 kill_and_reap 里显式 TerminateJobObject;异常退出/崩溃
            // 时残余后代交由孤儿注册表 + 下次启动 sweep 处置,不连坐
            // 用户启动的 GUI 程序。
            if let Some(job) = self.job {
                // SAFETY: 私有句柄,单次关闭。
                unsafe { CloseHandle(job) };
            }
            // SAFETY: 自有进程句柄,单次关闭。
            unsafe { CloseHandle(self.proc) };
        }
    }
}

/// 非 Windows 平台无补充跟踪(占位):try_wait/kill 走 portable-pty 原生
/// 实现,waitpid 无 STILL_ACTIVE 哨兵问题。`open` 恒 None——spawn 侧
/// 调用点跨平台共用,建档只发生在 Windows。
#[cfg(not(windows))]
struct NativeChildGuard;

#[cfg(not(windows))]
impl NativeChildGuard {
    fn open(_pid: Option<u32>) -> Option<Self> {
        None
    }
}

#[cfg(windows)]
use win_native::NativeChildGuard;

pub fn command_from_str(cmd: &str) -> CommandBuilder {
    let cmd = cmd.trim_matches([' ', '\t']);
    // A whole `shell = C:\Program Files\...\shell.exe` setting may name
    // an executable directly, even without command-line quotes (.cmd/.bat/
    // .ps1 shapes included — F4-05 wraps those before CreateProcessW).
    if std::path::Path::new(cmd).is_file() {
        return build_shell_command(cmd, &[]);
    }
    let Some((exe, mut rest)) = next_windows_arg(cmd) else {
        return default_shell_command();
    };
    let powershell = exe.rsplit(['/', '\\']).next().is_some_and(|name| {
        ["powershell", "powershell.exe", "pwsh", "pwsh.exe"]
            .iter()
            .any(|candidate| name.eq_ignore_ascii_case(candidate))
    });
    let mut args: Vec<String> = Vec::new();
    while let Some((arg, tail)) = next_windows_arg(rest) {
        let script =
            powershell && (arg.eq_ignore_ascii_case("-Command") || arg.eq_ignore_ascii_case("-c"));
        rest = tail;
        args.push(arg);
        if script {
            // PowerShell treats the remainder as source code. Parsing each
            // token would remove quotes inside ordinary -Command scripts.
            let source = rest.trim_start_matches([' ', '\t']);
            if let Some((arg, tail)) = next_windows_arg(source) {
                if source.starts_with('"') && tail.trim().is_empty() {
                    args.push(arg); // one explicitly quoted script argument
                } else {
                    args.push(source.to_string());
                }
            }
            break;
        }
    }
    build_shell_command(&exe, &args)
}

#[cfg(windows)]
/// F4-05 的宿主形态:.cmd/.bat 批处理 shim 必须经 `cmd.exe /d /c`
/// (CreateProcessW 不执行批处理,直填 lpApplicationName 报
/// BAD_EXE_FORMAT);.ps1 非可执行映像,经 powershell 交互宿主(保持
/// profile 语义:脚本跑完后终端驻留)。其余原样直通,行为不变。
///
/// 语义声明(审计遗留 L3/F4-05):作为交互式 shell 的 .cmd/.bat 经
/// `/d /c` 运行,脚本结束即随 cmd 退出——非驻留宿主,与 Rust std 对
/// 批处理的处理同款;驻留语义只有 .ps1 经 `-NoExit` 保持。
/// 已知降级面:exe/shim 路径本身由 portable-pty 按 CRT 引号规则交给
/// cmd.exe,而 cmd 有自有分词器,CRT 引号对它不完全等效——路径含
/// cmd 元字符(`% " & | < > ^`)时引号保护可能降级(`%` 引号内仍
/// 展开;无空白路径不会被引号包裹,`&|<>^` 因此暴露)。参数侧由
/// `cmd_arg_safe` 白名单剔除,路径侧因 `command_from_str` 无 Result
/// 出口不能整体拒绝,仅在此声明。
enum ShellKind {
    Plain,
    CmdShim,
    PsScript,
}

#[cfg(windows)]
fn shell_kind(exe: &str) -> ShellKind {
    match std::path::Path::new(exe)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("cmd") | Some("bat") => ShellKind::CmdShim,
        Some("ps1") => ShellKind::PsScript,
        _ => ShellKind::Plain,
    }
}

#[cfg(windows)]
/// 裸名/无扩展名按 portable-pty `search_path` 的解析序(每 PATH 目录:
/// 精确名 → PATHEXT 变体)预判"实际会以什么形态启动"——npm/conda 生态
/// 的 .cmd shim 正是经 PATHEXT 命中,等到 CreateProcess 才发现就是
/// BAD_EXE_FORMAT。解析不出按 Plain(与上游直通行为一致)。
fn resolve_shell_kind(exe: &str) -> ShellKind {
    let exe_path = std::path::Path::new(exe);
    if exe_path.extension().is_some() {
        return shell_kind(exe);
    }
    let Some(path_var) = std::env::var_os("PATH") else {
        return ShellKind::Plain;
    };
    let pathext = std::env::var_os("PATHEXT").unwrap_or_else(|| std::ffi::OsString::from(".EXE"));
    for dir in std::env::split_paths(&path_var) {
        let base = dir.join(exe_path);
        if base.exists() {
            return shell_kind(&base.to_string_lossy());
        }
        for ext in pathext.to_string_lossy().split(';') {
            let Some(ext) = ext.trim().strip_prefix('.') else {
                continue;
            };
            let candidate = base.with_extension(ext);
            if candidate.exists() {
                return shell_kind(&candidate.to_string_lossy());
            }
        }
    }
    ShellKind::Plain
}

#[cfg(windows)]
/// cmd.exe 的参数白名单:批处理由 cmd 重建并解释命令行,以下元字符无法
/// 经引号可靠中和(% 触发环境展开、&|<>^ 为 cmd 语法、引号破坏分词),
/// 含任一即剔除并记日志(command_from_str 无 Result 出口,不能整体
/// 拒绝;BatBadBut 类注入面由此关死)。普通空白/非 ASCII 参数放行,
/// 分词交给 portable-pty 的 CRT 引号。
fn cmd_arg_safe(arg: &str) -> bool {
    !arg.bytes().any(|b| {
        matches!(
            b,
            b'%' | b'"' | b'&' | b'|' | b'<' | b'>' | b'^' | 0 | b'\t' | b'\r' | b'\n'
        )
    })
}

#[cfg(windows)]
/// PowerShell 单引号字面量:'' 为唯一转义,内嵌任意引号/元字符安全。
fn ps_quote(arg: &str) -> String {
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('\'');
    out.push_str(&arg.replace('\'', "''"));
    out.push('\'');
    out
}

/// 由 exe + 参数组装 CommandBuilder(含 F4-05 包装决策)。非 Windows
/// 无 shim 生态,恒直通。
fn build_shell_command(exe: &str, args: &[String]) -> CommandBuilder {
    #[cfg(windows)]
    match resolve_shell_kind(exe) {
        ShellKind::Plain => {
            let mut cmd = CommandBuilder::new(exe);
            for arg in args {
                cmd.arg(arg);
            }
            cmd
        }
        ShellKind::CmdShim => {
            // /c:脚本结束即退出(非驻留,语义声明见 ShellKind 文档)
            let mut cmd = CommandBuilder::new("cmd.exe");
            cmd.arg("/d"); // 免 AutoRun:shim 启动不引入用户 AutoRun 副作用
            cmd.arg("/c");
            // 路径侧经 CRT 引号交 cmd 重建;含 cmd 元字符时保护可能降级
            // (见 ShellKind 文档),参数侧已由 cmd_arg_safe 白名单把关
            cmd.arg(exe);
            for arg in args {
                if cmd_arg_safe(arg) {
                    cmd.arg(arg);
                } else {
                    eprintln!("mica-core: dropping cmd-hostile argument for shim {exe}: {arg:?}");
                }
            }
            cmd
        }
        ShellKind::PsScript => {
            // `& 'script' 'arg1' …`:调用操作符 + 单引号字面量,参数无
            // 元字符问题;-NoExit 保持"作为 shell"的驻留语义。
            let mut source = format!("& {}", ps_quote(exe));
            for arg in args {
                source.push(' ');
                source.push_str(&ps_quote(arg));
            }
            let mut cmd = CommandBuilder::new("powershell.exe");
            cmd.arg("-NoLogo");
            cmd.arg("-NoExit");
            cmd.arg("-Command");
            cmd.arg(source);
            cmd
        }
    }
    #[cfg(not(windows))]
    {
        let mut cmd = CommandBuilder::new(exe);
        for arg in args {
            cmd.arg(arg);
        }
        cmd
    }
}

/// Windows CRT argument quoting: whitespace separates outside quotes;
/// 2n backslashes before a quote produce n backslashes + a quote delimiter,
/// 2n+1 produce n backslashes + a literal quote. Empty quoted args survive.
fn next_windows_arg(input: &str) -> Option<(String, &str)> {
    let input = input.trim_start_matches([' ', '\t']);
    if input.is_empty() {
        return None;
    }
    let bytes = input.as_bytes();
    let mut out = Vec::new();
    let mut quoted = false;
    let mut i = 0;
    while i < bytes.len() {
        if !quoted && matches!(bytes[i], b' ' | b'\t') {
            break;
        }
        let start = i;
        while i < bytes.len() && bytes[i] == b'\\' {
            i += 1;
        }
        let slashes = i - start;
        if i < bytes.len() && bytes[i] == b'"' {
            out.extend(std::iter::repeat_n(b'\\', slashes / 2));
            if slashes % 2 == 1 {
                out.push(b'"');
            } else if quoted && bytes.get(i + 1) == Some(&b'"') {
                out.push(b'"');
                i += 1;
            } else {
                quoted = !quoted;
            }
            i += 1;
        } else {
            out.extend(std::iter::repeat_n(b'\\', slashes));
            if !quoted && bytes.get(i).is_some_and(|b| matches!(b, b' ' | b'\t')) {
                break;
            }
            if i < bytes.len() {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    Some((
        String::from_utf8(out).expect("only ASCII delimiters removed"),
        &input[i..],
    ))
}

/// Quote one generated argument using the inverse of the Windows CRT rules.
pub fn quote_windows_arg(arg: &str) -> String {
    let mut out = String::from("\"");
    let mut slashes = 0;
    for c in arg.chars() {
        if c == '\\' {
            slashes += 1;
        } else {
            out.extend(std::iter::repeat_n(
                '\\',
                if c == '"' { slashes * 2 + 1 } else { slashes },
            ));
            out.push(c);
            slashes = 0;
        }
    }
    out.extend(std::iter::repeat_n('\\', slashes * 2));
    out.push('"');
    out
}

/// The shell a new tab gets: PowerShell on Windows (spec M0), sh elsewhere
/// (so core tests run on the macOS dev box).
pub fn default_shell_command() -> CommandBuilder {
    #[cfg(windows)]
    {
        let mut cmd = CommandBuilder::new("powershell.exe");
        cmd.arg("-NoLogo");
        cmd
    }
    #[cfg(not(windows))]
    {
        CommandBuilder::new("sh")
    }
}

impl PtySession {
    /// Spawn `cmd` on a new pty of `columns`x`rows`; returns the session and a
    /// reader half fed by a background thread.
    pub fn spawn(
        cmd: CommandBuilder,
        columns: u16,
        rows: u16,
    ) -> anyhow::Result<(Self, PtyReader)> {
        // F4-04:兜底硬化——即便调用方没走 sanitize_conpty_host_path
        // (测试/直连 core 的宿主),首次 openpty 触发 LoadLibraryW 之前
        // 也已收敛搜索序。幂等,重复调用是 relaxed 原子读。
        harden_dll_search_path();
        let pty_system = native_pty_system();
        let pair = pty_system.openpty(PtySize {
            rows,
            cols: columns,
            pixel_width: 0,
            pixel_height: 0,
        })?;
        let child = pair.slave.spawn_command(cmd)?;
        // F4-02/F4-03:spawn 即挂作业对象并自留进程句柄(pid 取自存活
        // 子进程,无复用歧义);建档降级只记录,不阻塞会话。
        let native = NativeChildGuard::open(child.process_id());
        let mut reader = pair.master.try_clone_reader()?;
        let writer = pair.master.take_writer()?;

        // T08 有界读通道:满则读线程阻塞在 send → ConPTY 管道写端顶住
        // → shell 暂停产出(源头背压,正常字节零丢弃)。64 块 × 8KB =
        // 512KB 通道缓冲,叠加 app 侧 PtyBuf 预算。
        let (tx, rx) = std::sync::mpsc::sync_channel(64);
        std::thread::Builder::new()
            .name("pty-reader".into())
            .spawn(move || {
                let mut buf = [0u8; 8192];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let chunk = buf[..n].to_vec();
                            if tx.send(chunk).is_err() {
                                break; // receiver gone: app shut down
                            }
                        }
                    }
                }
            })?;

        Ok((
            Self {
                writer: std::sync::Arc::new(std::sync::Mutex::new(writer)),
                master: Some(pair.master),
                child: Some(child),
                native,
            },
            PtyReader { rx },
        ))
    }

    /// 无会话占位(**Stopped 态**,T08 r5-2:重启失败后 pane 持有它直到
    /// 下次重试成功)。master/child 均空——kill/try_wait 无害空操作、
    /// child_pid 恒 None、resize 报错、Drop 无阻塞面(无 ConPTY 可关);
    /// 写端是黑洞(`io::sink()`):管道不存在,写入立即丢弃且不占内存。
    pub fn detached() -> Self {
        Self {
            writer: std::sync::Arc::new(std::sync::Mutex::new(Box::new(std::io::sink()))),
            master: None,
            child: None,
            native: None,
        }
    }

    /// Bytes typed by the user. `&self`(T08):写端内部互斥。
    pub fn write(&self, data: &[u8]) -> io::Result<()> {
        self.writer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .write_all(data)
    }

    /// 取独立写端句柄(T08):writer 线程持它写,锁与控制面分离。
    pub fn writer_handle(&self) -> PtyWriterHandle {
        PtyWriterHandle {
            writer: std::sync::Arc::clone(&self.writer),
        }
    }

    /// 测试面:锁住写端(验证 kill/resize 不被阻塞写拖住)。
    #[doc(hidden)]
    pub fn block_writer_for_test(&self) -> std::sync::MutexGuard<'_, Box<dyn Write + Send>> {
        self.writer.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 子进程 PID(孤儿会话注册表按 PID+创建时间证明归属,2026-11 T02)。
    /// detached 占位恒 None。
    pub fn child_pid(&self) -> Option<u32> {
        self.child.as_ref().and_then(|c| c.process_id())
    }

    pub fn resize(&self, columns: u16, rows: u16) -> anyhow::Result<()> {
        let Some(master) = self.master.as_ref() else {
            anyhow::bail!("detached 会话(Stopped 态)无 pty 可 resize");
        };
        master.resize(PtySize {
            rows,
            cols: columns,
            pixel_width: 0,
            pixel_height: 0,
        })?;
        Ok(())
    }

    /// 非阻塞杀子(1.0.4):退出/关闭路径在 mem::forget 前调用——
    /// 泄漏 Terminal 连子进程一起漏,powershell 成孤儿;下次启动孤儿
    /// 清杀只杀 OpenConsole,powershell 失宿主被 defterm 重派终端
    /// (WT 弹窗/0xC0000142,"第二次启动报错"的真身)。kill 是
    /// TerminateProcess 非阻塞,try_wait 收割不等待——永不挂。
    /// detached 占位无子,空操作。
    ///
    /// F4-03:Windows 侧先 `TerminateJobObject` 收割**整棵后代树**
    /// (detached/独立控制台的孙进程此前不在任何回收覆盖内),且作业
    /// 终止的 BOOL 结果如实上报 stderr,不再 `let _ =` 吞错(依赖层
    /// WinChildKiller 的成功/失败返回值颠倒,不可依赖;Unix 侧
    /// portable-pty 的 kill 返回真实错误,同样上报)。
    pub fn kill_child(&mut self) {
        self.kill_and_reap();
    }

    /// kill_child 与 Drop 共用的杀+收割路径。
    fn kill_and_reap(&mut self) {
        let Some(child) = self.child.as_mut() else {
            return; // detached 占位无子
        };
        let pid = child.process_id();
        #[cfg(windows)]
        if let Some(native) = self.native.as_ref()
            && let Err(error) = native.terminate_tree()
        {
            eprintln!("mica-core: kill pid {pid:?}: {error}(作业树收割失败,依赖 master 关闭兜底)");
        }
        if let Err(error) = child.kill() {
            eprintln!("mica-core: kill pid {pid:?}: {error}");
        }
        let _ = child.try_wait();
    }

    /// detached 占位恒 `Ok(None)`(无子可等——Stopped 态 pane 不触发
    /// 退出事件,重试入口保持可用)。
    ///
    /// F4-02:上游(`portable-pty` 的 `WinChild::is_complete`)把"退出码
    /// 259(STILL_ACTIVE 哨兵)"与"GetExitCodeProcess 调用失败"一律折叠
    /// 成"仍在运行"——shell 以 259 退出时 pane 永困未退出态。这里用
    /// spawn 时自留的进程句柄复核:内核在进程终止时 signaled 该句柄,
    /// 与退出码取值无关,259 得以作为真实退出码上报。
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        let Some(child) = self.child.as_mut() else {
            return Ok(None);
        };
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        #[cfg(windows)]
        if let Some(native) = self.native.as_ref()
            && let Some(code) = native.exited_code()
        {
            return Ok(Some(ExitStatus::with_exit_code(code)));
        }
        Ok(None)
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        // 杀子进程:测试不留僵尸 shell。注:子进程真实退出的 exited 态尚未
        // 实现——shell 自行退出后窗口仍存活、输入静默失败;观察项在 M1-B
        // 计划 T9,UX 处理归 M2。
        // portable-pty 的 kill 是 SIGHUP→轮询→SIGKILL 升级,但 SIGKILL 路径
        // 不 wait —— 补一次收割,否则 trap 了 HUP 的子进程每个留一个僵尸。
        // detached 占位无子,空操作(Drop 无阻塞面)。
        // F4-03:走共用杀+收割路径(作业树终止 + 如实上报)。
        self.kill_and_reap();
    }
}

#[cfg(test)]
mod tests {
    /// System ConPTY 一次性提示 marker 语义:初态待发 → 标记后不再发;
    /// 删除 marker 文件可重新触发(用户自愈路径)。
    #[test]
    fn conpty_notice_marker_round_trip() {
        let dir = std::env::temp_dir().join(format!(
            "mica-conpty-notice-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("conpty-system-notice-shown");
        assert!(conpty_notice_pending_at(&marker), "无 marker 时应待提示");
        mark_conpty_notice_at(&marker);
        assert!(!conpty_notice_pending_at(&marker), "标记后不再提示");
        std::fs::remove_file(&marker).unwrap();
        assert!(conpty_notice_pending_at(&marker), "删除 marker 可重新触发");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn command_line_keeps_non_ascii_whitespace_as_argument_data() {
        let cmd = super::command_from_str("shell.exe value\u{3000}");
        assert_eq!(cmd.get_argv()[1], "value\u{3000}");
    }
    #[test]
    fn command_line_backslash_does_not_escape_unquoted_whitespace() {
        let cmd = super::command_from_str(r#"shell.exe a\ b "a""b" ''"#);
        assert_eq!(
            cmd.get_argv(),
            &["shell.exe", "a\\", "b", "a\"b", "''"].map(std::ffi::OsString::from)
        );
    }
    #[test]
    fn command_line_preserves_windows_quotes_backslashes_and_empty_arguments() {
        let cmd = super::command_from_str(
            r#""C:\Program Files\shell.exe" "two words" "" "say \"hi\"" "C:\dir\\" plain"#,
        );
        let argv: Vec<_> = cmd
            .get_argv()
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            argv,
            [
                r"C:\Program Files\shell.exe",
                "two words",
                "",
                "say \"hi\"",
                "C:\\dir\\",
                "plain"
            ]
        );
    }

    #[test]
    fn command_line_preserves_unquoted_powershell_command_script() {
        let cmd = super::command_from_str(
            r#"powershell.exe -NoLogo -Command Write-Output "two words"; $x = 'keep me'; Write-Output $x"#,
        );
        assert_eq!(
            cmd.get_argv()[3],
            r#"Write-Output "two words"; $x = 'keep me'; Write-Output $x"#
        );
    }

    use super::*;
    use portable_pty::CommandBuilder;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    const MARKER: &[u8] = b"wgmark_777";
    const TIMEOUT: Duration = Duration::from_secs(10);

    fn echo_cmd() -> CommandBuilder {
        #[cfg(windows)]
        {
            let mut cmd = CommandBuilder::new("cmd.exe");
            cmd.arg("/c");
            cmd.arg("echo wgmark_777");
            cmd
        }
        #[cfg(not(windows))]
        {
            let mut cmd = CommandBuilder::new("sh");
            cmd.arg("-c");
            cmd.arg("echo wgmark_777");
            cmd
        }
    }

    /// 读到超时为止,返回全部输出。收到 DSR 光标查询(`ESC[6n`)时以
    /// `ESC[1;1R` 应答——cmd/powershell 启动即查询并阻塞等回包,
    /// 测试就是"终端",得替它答(与 EventProxy take_pty_writes 同一契约)。
    fn read_until(
        session: &mut PtySession,
        reader: &PtyReader,
        needle: &[u8],
        budget: Duration,
    ) -> Vec<u8> {
        let deadline = Instant::now() + budget;
        let mut all = Vec::new();
        let mut answered = 0; // 已应答的查询数:扫描的是累计缓冲,防重复回包
        while Instant::now() < deadline {
            if let Some(chunk) = reader.recv_timeout(Duration::from_millis(500)) {
                all.extend_from_slice(&chunk);
                let pending = all.windows(4).filter(|w| *w == b"\x1b[6n").count();
                for _ in answered..pending {
                    session.write(b"\x1b[1;1R").expect("reply to DSR query");
                }
                answered = pending;
                if all.windows(needle.len()).any(|w| w == needle) {
                    return all;
                }
            }
        }
        panic!(
            "never saw {:?}; got {:?}",
            String::from_utf8_lossy(needle),
            String::from_utf8_lossy(&all)
        );
    }

    #[test]
    fn child_output_reaches_reader() {
        let (mut session, reader) = PtySession::spawn(echo_cmd(), 80, 24).unwrap();
        read_until(&mut session, &reader, MARKER, TIMEOUT);
    }

    #[test]
    fn resize_is_accepted() {
        let (session, _reader) = PtySession::spawn(echo_cmd(), 80, 24).unwrap();
        session.resize(100, 30).expect("resize after spawn");
    }

    #[cfg(windows)]
    #[test]
    fn keystrokes_reach_cmd_shell() {
        let (mut session, reader) =
            PtySession::spawn(CommandBuilder::new("cmd.exe"), 80, 24).unwrap();
        session.write(b"echo wgtype_555\r\n").unwrap();
        read_until(&mut session, &reader, b"wgtype_555", TIMEOUT);
    }

    #[cfg(not(windows))]
    #[test]
    fn keystrokes_reach_cat() {
        let (mut session, reader) = PtySession::spawn(CommandBuilder::new("cat"), 80, 24).unwrap();
        session.write(b"wgtype_555\n").unwrap();
        read_until(&mut session, &reader, b"wgtype_555", TIMEOUT);
    }

    /// T7:`recv_block` 的 None 必须只代表"读线程挂断(通道断开)",不得像
    /// recv_timeout 那样把"暂时没数据"也折叠成 None——转发线程泊在它上面,
    /// 靠这个区分继续泊车与退场。纯通道构造,不起真 pty,mac 上即可跑。
    #[test]
    fn recv_block_none_only_on_disconnect() {
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        let reader = PtyReader { rx };
        tx.send(b"chunk".to_vec()).expect("send chunk");
        assert_eq!(reader.recv_block().as_deref(), Some(&b"chunk"[..]));
        drop(tx); // 读线程挂断 = 发送端消失
        assert!(reader.recv_block().is_none());
    }

    #[test]
    fn detect_conpty_host_requires_both_dll_and_openconsole() {
        let root = std::env::temp_dir().join(format!("mica-conpty-detect-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        assert_eq!(detect_conpty_host(None), ConptyHostMode::System);
        assert_eq!(detect_conpty_host(Some(&root)), ConptyHostMode::System);

        std::fs::write(root.join("conpty.dll"), b"stub").unwrap();
        assert_eq!(
            detect_conpty_host(Some(&root)),
            ConptyHostMode::System,
            "conpty.dll alone is incomplete without OpenConsole.exe"
        );

        std::fs::write(root.join("OpenConsole.exe"), b"stub").unwrap();
        assert_eq!(
            detect_conpty_host(Some(&root)),
            ConptyHostMode::Bundled { dir: root.clone() }
        );

        std::fs::remove_file(root.join("conpty.dll")).unwrap();
        assert_eq!(
            detect_conpty_host(Some(&root)),
            ConptyHostMode::System,
            "OpenConsole.exe alone without conpty.dll must fall back to system"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn filter_conpty_path_preserves_bundled_dir_and_strips_third_party_openconsole() {
        let root = std::env::temp_dir().join(format!("mica-conpty-path-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mica_bin = root.join("mica-bin");
        let third_party = root.join("wezterm-like");
        let normal = root.join("normal-tools");
        std::fs::create_dir_all(&mica_bin).unwrap();
        std::fs::create_dir_all(&third_party).unwrap();
        std::fs::create_dir_all(&normal).unwrap();

        std::fs::write(mica_bin.join("conpty.dll"), b"stub").unwrap();
        std::fs::write(mica_bin.join("OpenConsole.exe"), b"stub").unwrap();
        std::fs::write(third_party.join("OpenConsole.exe"), b"stub").unwrap();

        let raw_path =
            std::env::join_paths([&mica_bin, &third_party, &normal]).expect("join test PATH");

        // When Mica bundles ConPTY, keep mica_bin on PATH but strip third-party OpenConsole dir.
        let filtered = filter_conpty_path(&raw_path, Some(&mica_bin));
        let dirs: Vec<_> = std::env::split_paths(&filtered).collect();
        assert_eq!(dirs, vec![mica_bin.clone(), normal.clone()]);

        // When Mica is in System mode (no bundled dir), strip every dir containing OpenConsole.exe.
        let system_filtered = filter_conpty_path(&raw_path, None);
        let system_dirs: Vec<_> = std::env::split_paths(&system_filtered).collect();
        assert_eq!(system_dirs, vec![normal]);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// F4-02 回归:`exit 259` 的子进程此前被 STILL_ACTIVE 哨兵折叠成
    /// "永活"(try_wait 永远 None,pane 无退出横幅/重开入口/事件)。
    /// 修复后以 spawn 自留句柄的 signaled 状态复核,259 作为真实退出码
    /// 上报。ConPTY 真实会话,本地可跑通。
    #[cfg(windows)]
    #[test]
    fn exit_code_259_is_reported_instead_of_stuck_alive() {
        let mut cmd = CommandBuilder::new("cmd.exe");
        cmd.arg("/d");
        cmd.arg("/c");
        cmd.arg("exit 259");
        let (mut session, reader) = PtySession::spawn(cmd, 80, 24).unwrap();
        let deadline = Instant::now() + TIMEOUT;
        let mut all = Vec::new();
        loop {
            match session.try_wait().expect("try_wait") {
                Some(status) => {
                    assert_eq!(
                        status.exit_code(),
                        259,
                        "退出码 259(STILL_ACTIVE 哨兵)必须按真实退出码上报"
                    );
                    break;
                }
                None => {
                    // cmd 启动即发 DSR 光标查询并阻塞等回包:测试就是终端,
                    // 得替它应答(与 read_until 同一契约)。
                    if let Some(chunk) = reader.recv_timeout(Duration::from_millis(200)) {
                        all.extend_from_slice(&chunk);
                        let pending = all.windows(4).filter(|w| *w == b"\x1b[6n").count();
                        for _ in 0..pending {
                            session.write(b"\x1b[1;1R").expect("reply to DSR query");
                        }
                    }
                    assert!(
                        Instant::now() < deadline,
                        "exit 259 的子进程仍被判存活(F4-02 回归): {:?}",
                        String::from_utf8_lossy(&all)
                    );
                }
            }
        }
    }

    /// F4-04 回归:DLL 搜索硬化幂等,且硬化后 ConPTY 会话照常(系统模式
    /// 回落 System32 的 kernel32,随包模式 exe 目录仍在搜索集首位)——
    /// 证明收敛搜索序没有破坏任何 ConPTY 宿主解析路径。
    #[cfg(windows)]
    #[test]
    fn dll_search_hardening_is_idempotent_and_conpty_still_works() {
        super::harden_dll_search_path();
        super::harden_dll_search_path();
        let (mut session, reader) = PtySession::spawn(echo_cmd(), 80, 24).unwrap();
        read_until(&mut session, &reader, MARKER, TIMEOUT);
    }

    /// F4-05 回归(argv 整形):.cmd/.bat/.ps1 配置不再直填
    /// lpApplicationName。shim 经 `cmd.exe /d /c`,参数原样交给
    /// portable-pty 的 CRT 引号;含 cmd 元字符的参数剔除并记日志;
    /// .ps1 经 powershell 交互宿主。
    #[cfg(windows)]
    fn argv_of(builder: CommandBuilder) -> Vec<String> {
        builder
            .get_argv()
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    #[cfg(windows)]
    #[test]
    fn cmd_shim_config_is_wrapped_through_cmd_exe() {
        // 整串 is_file 快路径(带/不带参数两种形态)
        assert_eq!(
            argv_of(super::command_from_str(r"C:\tools\shim.cmd")),
            ["cmd.exe", "/d", "/c", r"C:\tools\shim.cmd"]
        );
        assert_eq!(
            argv_of(super::command_from_str(
                r#"C:\tools\shim.cmd --flag "two words""#
            )),
            [
                "cmd.exe",
                "/d",
                "/c",
                r"C:\tools\shim.cmd",
                "--flag",
                "two words"
            ]
        );
        // .bat 同型;小写扩展名与大小写混写均可
        assert_eq!(
            argv_of(super::command_from_str(r"C:\tools\setup.BaT")),
            ["cmd.exe", "/d", "/c", r"C:\tools\setup.BaT"]
        );
        // 普通可执行不受影响(既有契约:直通单 argv,不引入包装)
        assert_eq!(
            argv_of(super::command_from_str(r"C:\tools\shell.exe")),
            [r"C:\tools\shell.exe"]
        );
        // .ps1 经 powershell 交互宿主(profile 语义)
        assert_eq!(
            argv_of(super::command_from_str(r"C:\tools\init.ps1")),
            [
                "powershell.exe",
                "-NoLogo",
                "-NoExit",
                "-Command",
                r"& 'C:\tools\init.ps1'"
            ]
        );
        // cmd 宿主元字符参数剔除(% 触发 cmd 环境展开,BatBadBut 注入面)
        assert_eq!(
            argv_of(super::command_from_str(r"C:\tools\shim.cmd evil%PATH%ok")),
            ["cmd.exe", "/d", "/c", r"C:\tools\shim.cmd"]
        );
    }

    /// F4-05 回归(真实启动):.cmd shim 此前直填 CreateProcessW 必报
    /// BAD_EXE_FORMAT(spawn_failed);包装后批处理实际执行、退出码回传。
    #[cfg(windows)]
    #[test]
    fn cmd_shim_actually_spawns_and_runs() {
        let dir = std::env::temp_dir().join(format!("mica-shim-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let shim = dir.join("mica_shim_echo.cmd");
        std::fs::write(&shim, b"@echo off\r\necho wgshim_ok\r\nexit /b 7\r\n").unwrap();
        let (mut session, reader) =
            PtySession::spawn(super::command_from_str(shim.to_str().unwrap()), 80, 24).unwrap();
        read_until(&mut session, &reader, b"wgshim_ok", TIMEOUT);
        let deadline = Instant::now() + TIMEOUT;
        let mut all = Vec::new();
        loop {
            match session.try_wait().expect("try_wait") {
                Some(status) => {
                    assert_eq!(status.exit_code(), 7, "批处理 exit /b 7 经 cmd /c 回传");
                    break;
                }
                None => {
                    if let Some(chunk) = reader.recv_timeout(Duration::from_millis(200)) {
                        all.extend_from_slice(&chunk);
                        let pending = all.windows(4).filter(|w| *w == b"\x1b[6n").count();
                        for _ in 0..pending {
                            session.write(b"\x1b[1;1R").expect("reply to DSR query");
                        }
                    }
                    assert!(Instant::now() < deadline, "shim 未退出");
                }
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
