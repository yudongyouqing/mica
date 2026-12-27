//! 崩溃档案(M5b/T1,spec §8):panic hook + 本地 minidump,**永不上传**
//! (Ghostty 哲学)。dmp 落 `%LOCALAPPDATA%\mica\crashes\`,panic 详情落
//! 同基名 .txt。dmp+exe+pdb 同存方可解,README 发版说明写明(release
//! 归档 pdb)。
//!
//! F9-03 线程区分:UI 线程 panic = 进程致命崩溃(wndproc `extern
//! "system"` 边界 unwind 即 abort)→ 写 txt+minidump 并弹模态 MessageBoxW
//! 指路径;**后台线程 panic = 子组件故障,进程继续运行** → 只写 txt 档案
//! 与 stderr,不弹模态、不写 dmp——模态框会冻结该线程(ipc-server 冻结期
//! 单实例管道被占,其余客户端全部 Busy;orphan-worker 冻结期跨进程注册
//! 表互斥体被持有,其他 mica 实例的注册表事务全部锁超时),且"Mica 崩溃
//! 了"的文案与"进程实际存活"相反,minidump/告警噪音还会掩盖真正的 UI
//! 线程崩溃。UI 线程在启动时登记(`register_ui_thread`):主线程
//! (app::run)与各窗口线程。

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};
use std::thread::ThreadId;

use windows::Win32::Foundation::{CloseHandle, GENERIC_WRITE};
use windows::Win32::Storage::FileSystem::{
    CREATE_ALWAYS, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_NONE,
};
use windows::Win32::System::Diagnostics::Debug::{
    EXCEPTION_POINTERS, MINIDUMP_EXCEPTION_INFORMATION, MiniDumpNormal, MiniDumpWithDataSegs,
    MiniDumpWriteDump,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentProcessId, GetCurrentThreadId,
};
use windows::core::HSTRING;

/// UI 线程登记表(F9-03):panic hook 据当前 ThreadId 判定崩溃级别。
/// 线程结束无需注销——ThreadId 全程唯一不复用,残留条目无害(上界 =
/// 进程生命期创建的窗口线程数)。
static UI_THREADS: LazyLock<Mutex<HashSet<ThreadId>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

/// 登记当前线程为 UI 线程(app::run 主线程与各窗口线程启动时调用)。
pub fn register_ui_thread() {
    UI_THREADS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(std::thread::current().id());
}

/// 当前线程是否登记为 UI 线程。独立成函数便于测试登记/判定语义。
fn current_thread_is_ui() -> bool {
    UI_THREADS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&std::thread::current().id())
}

/// 单测注入:清空登记表(生产代码不得调用)。
#[cfg(test)]
fn reset_ui_threads_for_test() {
    UI_THREADS.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

/// 递归护栏:hook 内再 panic(MessageBox/IO 失败等)直接落到 stderr,不再进 hook。
static IN_HOOK: AtomicBool = AtomicBool::new(false);

/// 崩溃档案目录。LOCALAPPDATA 缺失(服务上下文等)退化到 exe 旁 crashes/。
pub fn crash_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(|d| PathBuf::from(d).join("mica").join("crashes"))
        .unwrap_or_else(|| PathBuf::from("crashes"))
}

/// 触发一次真实的 access violation(读 null)——`--crash-native-test`
/// 集成测试用:SEH filter 必须在进程死前落盘 mica-native-*.txt。
pub fn trigger_native_crash() {
    // SAFETY: 故意 AV——这是诊断钩子,只在 --crash-native-test 下调用
    unsafe {
        let p: *const u8 = std::ptr::null();
        std::ptr::read_volatile(p);
    }
}

/// native 崩溃(access violation 等)不走 Rust panic hook——专门为
/// UIA/Narrator 闪退排查加的 SEH 捕获:写 minidump 后交回系统默认处理
/// (进程仍会退出,但现场留下)。
unsafe extern "system" fn native_crash_filter(info: *const EXCEPTION_POINTERS) -> i32 {
    let dir = crash_dir();
    let _ = std::fs::create_dir_all(&dir);
    let base = dir.join(format!(
        "mica-native-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
    ));
    let rec = if info.is_null() {
        std::ptr::null()
    } else {
        (*info).ExceptionRecord
    };
    let code = if rec.is_null() {
        0
    } else {
        (*rec).ExceptionCode.0 as u32
    };
    let addr = if rec.is_null() {
        0
    } else {
        (*rec).ExceptionAddress as usize
    };
    let _ = std::fs::write(
        base.with_extension("txt"),
        format!("native exception code=0x{code:08X} addr=0x{addr:016X}"),
    );
    // SAFETY: 进程级诊断调用,句柄自持
    unsafe {
        let name = HSTRING::from(base.with_extension("dmp").as_os_str());
        if let Ok(h) = CreateFileW(
            &name,
            GENERIC_WRITE.0,
            FILE_SHARE_NONE,
            None,
            CREATE_ALWAYS,
            FILE_ATTRIBUTE_NORMAL,
            None,
        ) {
            let mei = MINIDUMP_EXCEPTION_INFORMATION {
                ThreadId: GetCurrentThreadId(),
                ExceptionPointers: info as *const _ as *mut _,
                ClientPointers: windows_core::BOOL::default(),
            };
            let _ = MiniDumpWriteDump(
                GetCurrentProcess(),
                GetCurrentProcessId(),
                h,
                MiniDumpNormal | MiniDumpWithDataSegs,
                Some(&mei),
                None,
                None,
            );
            let _ = CloseHandle(h);
        }
    }
    // EXCEPTION_CONTINUE_SEARCH:交给系统默认(WER + 退出)
    0
}

/// 安装 panic hook。进程生命期一次(重复调用静默替换——set_hook 语义)。
pub fn install() {
    // SAFETY: 进程早期单线程注册;filter 内部只做文件 IO + 系统调用
    unsafe {
        windows::Win32::System::Diagnostics::Debug::SetUnhandledExceptionFilter(Some(
            native_crash_filter,
        ));
    }
    std::panic::set_hook(Box::new(|info| {
        if IN_HOOK.swap(true, Ordering::SeqCst) {
            eprintln!("[crash] nested panic: {info}");
            return;
        }
        struct ResetGuard;
        impl Drop for ResetGuard {
            fn drop(&mut self) {
                IN_HOOK.store(false, Ordering::SeqCst);
            }
        }
        let _reset = ResetGuard;
        let dir = crash_dir();
        let _ = std::fs::create_dir_all(&dir);
        let base = dir.join(format!(
            "mica-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0)
        ));
        // 详情先行(dmp 失败至少有 panic 现场)
        let _ = std::fs::write(base.with_extension("txt"), format!("{info}\n"));
        // F9-03:后台线程 panic = 子组件故障,进程继续运行——非模态处理。
        // 模态框会冻结该线程(ipc-server 冻结期管道被占、orphan-worker
        // 冻结期跨进程互斥体被持有),线程死后 IPC 对进程余生不可用,而
        // "Mica 崩溃了"的文案与事实(进程存活)相反。minidump 是进程致命
        // 崩溃档案,单线程可恢复故障不写,避免噪音掩盖真正的 UI 崩溃。
        if !current_thread_is_ui() {
            eprintln!(
                "[crash] 后台线程 panic(子组件故障,应用继续运行): {info}\n[crash] 详情 {}.txt",
                base.display()
            );
            return;
        }
        let dumped = write_minidump(&base.with_extension("dmp"));
        let dump_note = if dumped {
            ",minidump .dmp"
        } else {
            "(minidump 失败)"
        };
        eprintln!(
            "[crash] panic: {info}\n[crash] 详情 {}.txt{}",
            base.display(),
            dump_note
        );
        let msg = format!(
            "Mica 遇到致命错误,即将退出:\n{info}\n\n崩溃档案已存:\n{}.txt{}",
            base.display(),
            if dumped { " / .dmp" } else { "" }
        );
        // 弹窗抑制(CI/自动化:MICA_CRASH_NOPROMPT=1 时只留档案不弹模态框
        // ——集成测试 spawn 场景,无人点框会挂死)
        if std::env::var_os("MICA_CRASH_NOPROMPT").is_some_and(|v| v == "1") {
            return;
        }
        // SAFETY: OS 消息框;panic 线程无消息权时失败静默(stderr 已有档案路径)
        unsafe {
            let wide = HSTRING::from(msg);
            let _ = windows::Win32::UI::WindowsAndMessaging::MessageBoxW(
                None,
                windows::core::PCWSTR(wide.as_ptr()),
                windows::core::w!("Mica crash"),
                windows::Win32::UI::WindowsAndMessaging::MB_ICONWARNING,
            );
        }
    }));
}

/// MiniDumpWriteDump 包装:Normal + WithDataSegs(局部变量值,排障刚需;
/// 体积 ~几 MB 级,不到 Full 的膨胀量)。
fn write_minidump(path: &std::path::Path) -> bool {
    // SAFETY: 进程/文件句柄由本侧创建持有;指针参数全 None(无异常上下文
    // ——panic 非 SEH,dump 由 hook 时点活栈也足以还原)
    unsafe {
        let name = HSTRING::from(path.as_os_str());
        let Ok(h) = CreateFileW(
            &name,
            GENERIC_WRITE.0,
            FILE_SHARE_NONE,
            None,
            CREATE_ALWAYS,
            FILE_ATTRIBUTE_NORMAL,
            None,
        ) else {
            return false;
        };
        let ok = MiniDumpWriteDump(
            GetCurrentProcess(),
            GetCurrentProcessId(),
            h,
            MiniDumpNormal | MiniDumpWithDataSegs,
            None,
            None,
            None,
        )
        .is_ok();
        let _ = CloseHandle(h);
        ok
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试串行闸:登记表是进程级全局,两个用例并行会互踩(reset 清掉
    /// 对方的登记)。UI_THREADS 覆盖上锁即可。
    fn ui_registry_guard() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// F9-03:未登记线程(后台:ipc-server/reaper/orphan-worker 等)判定
    /// 为非 UI——hook 走非模态分支(写 txt + stderr,不弹框不写 dmp)。
    #[test]
    fn unregistered_thread_is_background() {
        let _g = ui_registry_guard();
        reset_ui_threads_for_test();
        assert!(
            !current_thread_is_ui(),
            "未登记线程必须判为后台(非模态分支)"
        );
    }

    /// F9-03:登记后的线程判定为 UI——hook 走致命分支(模态 + minidump,
    /// wndproc 边界 unwind 即 abort,与致命语义一致)。
    #[test]
    fn registered_thread_is_ui() {
        let _g = ui_registry_guard();
        reset_ui_threads_for_test();
        let joined = std::thread::spawn(|| {
            register_ui_thread();
            assert!(current_thread_is_ui(), "登记后必须判为 UI(模态分支)");
        });
        joined.join().expect("登记线程正常退出");
        // 登记只影响本线程:其他线程仍是后台
        assert!(!current_thread_is_ui(), "登记不得泄漏到其他线程");
    }
}
