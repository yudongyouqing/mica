//! Self-update (Phase A): pwsh-style update check + verified MSI handoff.
//!
//! Privacy contract: read-only HTTPS GET, zero telemetry / machine IDs, a
//! strict host allowlist (`api.github.com` / `github.com` /
//! `objects.githubusercontent.com`) re-validated on every redirect hop, and a
//! hard opt-out via `MICA_NO_UPDATE_CHECK=1` or `check-updates = off`.
//!
//! Network runs on background threads only; the UI thread just reads the
//! process-wide [`AVAILABLE_UPDATE`] slot. The MSI is verified against the
//! release's `SHA256SUMS.txt` (BCrypt SHA-256) before anything is executed.
#![allow(unsafe_op_in_unsafe_fn)]

use std::cell::{Cell, RefCell};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use mica_core::config::settings::Settings;
use mica_core::update::{
    ReleaseInfo, UPDATE_CACHE_TTL_SECS, UpdateCache, UpdateChannel, UpdatePolicy,
    parse_github_release_json, parse_sha256_for_asset, url_allowed,
};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{
    IDOK, MB_ICONINFORMATION, MB_OKCANCEL, MessageBoxW, WM_CLOSE,
};
use windows::core::{HSTRING, PCWSTR};

use super::window_registry;

/// WM_APP 用户消息(0x8009):后台更新检查发现新版本,广播到全部存活窗口
/// 重绘(标题栏胶囊出现)。
pub(crate) const WM_APP_UPDATE: u32 = 0x8009;

/// 进程级可用更新槽:后台检查线程写,各窗口渲染线程读(版本串 + 命中矩形
/// 的线程本地快照见 [`pill_version`] / [`set_pill_rect`])。
pub(crate) static AVAILABLE_UPDATE: LazyLock<Mutex<Option<ReleaseInfo>>> =
    LazyLock::new(|| Mutex::new(None));

/// 并发检查串行化(启动检查与手动检查/CLI 可能同时到达)。
static CHECK_LOCK: Mutex<()> = Mutex::new(());

/// JSON/sums 响应上限(256 KiB)。
pub(crate) const MAX_TEXT_BYTES: usize = 256 * 1024;
/// MSI 下载上限(128 MiB)。
pub(crate) const MAX_MSI_BYTES: usize = 128 * 1024 * 1024;

const RELEASES_LATEST_URL: &str = "https://api.github.com/repos/yudongyouqing/mica/releases/latest";
const RELEASES_LIST_URL: &str =
    "https://api.github.com/repos/yudongyouqing/mica/releases?per_page=5";

thread_local! {
    static UPDATE_POLICY: Cell<UpdatePolicy> = const { Cell::new(UpdatePolicy::Notify) };
    static UPDATE_CHANNEL: Cell<UpdateChannel> = const { Cell::new(UpdateChannel::Stable) };
    /// 胶囊版本串快照(渲染帧同步):NCHITTEST 高频路径零分配。
    static PILL_SNAP: RefCell<Option<String>> = const { RefCell::new(None) };
    /// 最近一帧的胶囊客户区矩形(px);None = 本帧无胶囊。
    static PILL_RECT: Cell<Option<(f32, f32, f32, f32)>> = const { Cell::new(None) };
}

/// 启动/热重载播种(窗口线程):后台检查取通道与策略。
pub(super) fn seed_from_settings(settings: &Settings) {
    UPDATE_POLICY.with(|p| p.set(settings.check_updates));
    UPDATE_CHANNEL.with(|c| c.set(settings.update_channel));
}

fn current_channel_from_tls() -> UpdateChannel {
    UPDATE_CHANNEL.with(Cell::get)
}

/// CLI 侧通道读取(无窗口线程):直接合成用户配置,坏配置回退 stable。
fn channel_from_user_config() -> UpdateChannel {
    let source = std::fs::read_to_string(mica_core::config::user_config_path()).unwrap_or_default();
    mica_core::config::settings::resolve(&source)
        .map(|s| s.update_channel)
        .unwrap_or_default()
}

/// `MICA_NO_UPDATE_CHECK=1` 硬开关(优先级最高,config 之上)。
pub(crate) fn update_check_disabled_by_env() -> bool {
    std::env::var_os("MICA_NO_UPDATE_CHECK").is_some_and(|v| v == "1")
}

pub(crate) enum UpdateCheckOutcome {
    /// 环境变量禁用(未触网)。
    Disabled,
    /// 已是最新(current=本进程版本,latest=服务端版本)。
    UpToDate { current: String, latest: String },
    /// 发现新版本。
    Available(ReleaseInfo),
}

fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn update_cache_path() -> PathBuf {
    localappdata_mica_dir().join("update-check.json")
}

fn localappdata_mica_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("mica")
}

fn read_cache_at(path: &Path) -> Option<UpdateCache> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

fn write_cache_at(path: &Path, cache: &UpdateCache) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("创建 {}: {e}", dir.display()))?;
    }
    let text = serde_json::to_string(cache).map_err(|e| format!("序列化更新缓存: {e}"))?;
    std::fs::write(path, text).map_err(|e| format!("写 {}: {e}", path.display()))
}

fn evaluate(current: &str, latest: Option<ReleaseInfo>) -> UpdateCheckOutcome {
    let Some(info) = latest else {
        return UpdateCheckOutcome::UpToDate {
            current: current.to_string(),
            latest: "unknown".into(),
        };
    };
    let cur = mica_core::update::SemVer::parse(current);
    let next = mica_core::update::SemVer::parse(&info.version);
    match (cur, next) {
        (Some(cur), Some(next)) if next.is_newer_than(&cur) => UpdateCheckOutcome::Available(info),
        _ => UpdateCheckOutcome::UpToDate {
            current: current.to_string(),
            latest: info.version,
        },
    }
}

/// 检查更新(后台线程/CLI 调用)。`force = true` 绕过 24h 缓存。
/// 网络失败返回 Err(调用方决定回退);成功才写缓存。
pub(crate) fn check_for_update(
    force: bool,
    channel: UpdateChannel,
) -> Result<UpdateCheckOutcome, String> {
    if update_check_disabled_by_env() {
        return Ok(UpdateCheckOutcome::Disabled);
    }
    let _guard = CHECK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let current = env!("CARGO_PKG_VERSION").to_string();
    let now = now_epoch_secs();
    if !force
        && let Some(cache) = read_cache_at(&update_cache_path())
        && cache.is_fresh(now, UPDATE_CACHE_TTL_SECS)
    {
        return Ok(evaluate(&current, cache.latest));
    }
    let url = match channel {
        UpdateChannel::Stable => RELEASES_LATEST_URL,
        UpdateChannel::Prerelease => RELEASES_LIST_URL,
    };
    let body = https_get_bytes(url, MAX_TEXT_BYTES, 20_000)?;
    let text = String::from_utf8(body).map_err(|_| "release 响应不是 UTF-8".to_string())?;
    let latest = parse_github_release_json(&text, channel)
        .ok_or_else(|| "release 响应解析失败(无适用 release 或资产 URL 不合规)".to_string())?;
    // 保留 dismissed_version(用户语义),只刷新时间与最新版。
    let dismissed = read_cache_at(&update_cache_path()).and_then(|c| c.dismissed_version);
    write_cache_at(
        &update_cache_path(),
        &UpdateCache {
            checked_at_epoch_secs: now,
            latest: Some(latest.clone()),
            dismissed_version: dismissed,
        },
    )?;
    Ok(evaluate(&current, Some(latest)))
}

/// 下载并校验 MSI(后台线程/CLI):sums 先行、流式落盘 + 增量哈希、
/// 摘要不符或缺失即删除产物拒绝安装。返回落盘 MSI 路径。
pub(crate) fn download_and_verify_msi(info: &ReleaseInfo) -> Result<PathBuf, String> {
    let msi_url = info
        .msi_url
        .as_deref()
        .ok_or_else(|| "release 未提供 MSI 资产".to_string())?;
    let sums_url = info
        .sha256sums_url
        .as_deref()
        .ok_or_else(|| "release 未提供 SHA256SUMS.txt;校验强制,拒绝安装".to_string())?;
    let filename = msi_url
        .rsplit('/')
        .next()
        .filter(|n| !n.is_empty())
        .unwrap_or("mica.msi");
    let sums = https_get_bytes(sums_url, MAX_TEXT_BYTES, 20_000)?;
    let sums_text = String::from_utf8(sums).map_err(|_| "SHA256SUMS.txt 不是 UTF-8".to_string())?;
    let expected = parse_sha256_for_asset(&sums_text, filename)
        .ok_or_else(|| format!("SHA256SUMS.txt 中没有 {filename} 的有效摘要"))?;
    let dir = updates_dir()?.join(safe_version_dir(&info.version));
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建 {}: {e}", dir.display()))?;
    let msi_path = dir.join(filename);
    let part_path = dir.join(format!("{filename}.part"));
    let mut hasher = Sha256::new()?;
    let mut file = std::fs::File::create(&part_path)
        .map_err(|e| format!("创建 {}: {e}", part_path.display()))?;
    https_get_streaming(msi_url, MAX_MSI_BYTES, 120_000, &mut |chunk| {
        hasher.update(chunk)?;
        file.write_all(chunk)
            .map_err(|e| format!("写 {}: {e}", part_path.display()))
    })?;
    drop(file);
    let actual = hasher.finish()?;
    if !digests_equal(&actual, &expected) {
        let _ = std::fs::remove_file(&part_path);
        return Err(format!(
            "SHA-256 校验失败:{filename} 期望 {expected},实得 {actual};产物已删除"
        ));
    }
    std::fs::rename(&part_path, &msi_path)
        .map_err(|e| format!("落盘 {}: {e}", msi_path.display()))?;
    // 落盘后按文件复核一次(防御写盘损坏;交给安装器前最后一道闸)
    let on_disk = sha256_file(&msi_path)?;
    if !digests_equal(&on_disk, &expected) {
        let _ = std::fs::remove_file(&msi_path);
        return Err(format!(
            "落盘复核失败:{filename} 期望 {expected},磁盘上实得 {on_disk};产物已删除"
        ));
    }
    Ok(msi_path)
}

fn updates_dir() -> Result<PathBuf, String> {
    Ok(localappdata_mica_dir().join("updates"))
}

/// 版本串 → 目录名(防御:仅保留文件系统安全字符,并禁止 `.`/`..` 路径穿越)。
fn safe_version_dir(version: &str) -> String {
    let mut out = String::with_capacity(version.len());
    for ch in version.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() || out == "." || out == ".." {
        "x".to_string()
    } else {
        out
    }
}

/// 常时比较(逐字节聚合,不短路)。
fn digests_equal(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.bytes()
        .zip(b.bytes())
        .fold(true, |eq, (x, y)| eq & (x == y))
}

// ---------------------------------------------------------------------------
// MSI 启动(蹦床:安装目录外的 powershell.exe 等待本进程退出再 msiexec)
// ---------------------------------------------------------------------------

/// PowerShell 单引号字面量转义(' → '')。
fn ps_quote(text: &str) -> String {
    text.replace('\'', "''")
}

/// PowerShell `-EncodedCommand` 所需的 UTF-16LE Base64 编码(零外置 crate,
/// 彻底规避外层 `-Command "..."` 的引号与元字符注入风险)。
fn encode_ps_command(script: &str) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut bytes = Vec::with_capacity(script.len() * 2);
    for unit in script.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 0x3F) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 0x3F) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// 启动安装蹦床:在安装目录之外(系统 System32)的 powershell.exe 里等待
/// 当前 Mica PID 退出(至多 30s),随后 `msiexec /i <msi> /qb-! /norestart`,
/// 可选重启 mica.exe。CLI/GUI 共用;mux 守护进程存活时给出警告。
pub(crate) fn launch_msi_installer(
    msi_path: &Path,
    relaunch_exe: Option<&Path>,
) -> Result<(), String> {
    if mica_mux::transport::probe_running(&mica_mux::endpoint::ctl_endpoint()) {
        eprintln!(
            "[update] 警告:mica-mux 守护进程仍在运行。安装会替换 mica.exe;托管会话不受影响,但建议更新前执行 `mica mux kill-server`。"
        );
    }
    let ps = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
        .join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    if !ps.is_file() {
        return Err(format!("找不到 PowerShell 蹦床:{}", ps.display()));
    }
    let pid = std::process::id();
    let msi_literal = ps_quote(&msi_path.to_string_lossy());
    let relaunch = relaunch_exe
        .map(|exe| {
            format!(
                "; Start-Process -FilePath '{}'",
                ps_quote(&exe.to_string_lossy())
            )
        })
        .unwrap_or_default();
    let script = format!(
        "$ErrorActionPreference='Stop'; \
         $deadline=(Get-Date).AddSeconds(30); \
         while((Get-Process -Id {pid} -ErrorAction SilentlyContinue) -and ((Get-Date) -lt $deadline)){{ Start-Sleep -Milliseconds 250 }}; \
         Start-Process -FilePath 'msiexec.exe' -ArgumentList '/i','\"{msi_literal}\"','/qb-!','/norestart' -Wait{relaunch}"
    );
    let encoded = encode_ps_command(&script);
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::System::Threading::{
        CREATE_DEFAULT_ERROR_MODE, CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
        PROCESS_INFORMATION, STARTUPINFOW,
    };
    let mut command: Vec<u16> = std::iter::once(b'"' as u16)
        .chain(ps.as_os_str().encode_wide())
        .chain("\" -NoProfile -NonInteractive -WindowStyle Hidden -EncodedCommand ".encode_utf16())
        .chain(encoded.encode_utf16())
        .chain([0])
        .collect();
    let application: Vec<u16> = ps.as_os_str().encode_wide().chain([0]).collect();
    let startup = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    let mut process = PROCESS_INFORMATION::default();
    // SAFETY: 命令行/应用名缓冲存活贯穿调用;蹦床进程独立存活(句柄即关)。
    unsafe {
        CreateProcessW(
            PCWSTR(application.as_ptr()),
            Some(windows::core::PWSTR(command.as_mut_ptr())),
            None,
            None,
            false,
            CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT | CREATE_DEFAULT_ERROR_MODE,
            None,
            PCWSTR::null(),
            &startup,
            &mut process,
        )
        .map_err(|e| format!("启动安装蹦床失败: {e}"))?;
        let _ = windows::Win32::Foundation::CloseHandle(process.hThread);
        let _ = windows::Win32::Foundation::CloseHandle(process.hProcess);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// GUI 流(后台线程;UI 线程只投递)
// ---------------------------------------------------------------------------

/// 渲染线程取胶囊版本串(全局 → 本线程快照,变化才重写)。
pub(super) fn pill_version() -> Option<String> {
    let global = AVAILABLE_UPDATE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|info| info.version.clone());
    PILL_SNAP.with(|snap| {
        let mut snap = snap.borrow_mut();
        if snap.as_deref() != global.as_deref() {
            *snap = global;
        }
        snap.clone()
    })
}

/// 渲染帧尾登记本窗胶囊矩形(NCHITTEST/WM_LBUTTONUP 命中共用)。
pub(super) fn set_pill_rect(rect: Option<(f32, f32, f32, f32)>) {
    PILL_RECT.with(|r| r.set(rect));
}

/// 胶囊命中(客户区 px)。
pub(super) fn pill_hit(px: i32, py: i32) -> bool {
    PILL_RECT.with(|r| {
        r.get().is_some_and(|(x, y, w, h)| {
            let (px, py) = (px as f32, py as f32);
            px >= x && px < x + w && py >= y && py < y + h
        })
    })
}

fn publish_available(info: ReleaseInfo) {
    *AVAILABLE_UPDATE.lock().unwrap_or_else(|e| e.into_inner()) = Some(info);
    let _ = window_registry::post_to_all_alive(
        WM_APP_UPDATE,
        windows::Win32::Foundation::WPARAM(0),
        windows::Win32::Foundation::LPARAM(0),
    );
}

/// 启动期后台检查(deferred_init,主窗线程):策略 Off 或环境变量禁用
/// 时直接返回;发现新版本(且未被 dismiss)广播 WM_APP_UPDATE。
pub(super) fn spawn_startup_check() {
    if UPDATE_POLICY.with(Cell::get) == UpdatePolicy::Off || update_check_disabled_by_env() {
        return;
    }
    let channel = current_channel_from_tls();
    let _ = std::thread::Builder::new()
        .name("update-check".into())
        .spawn(move || {
            let Ok(UpdateCheckOutcome::Available(info)) = check_for_update(false, channel) else {
                return;
            };
            let dismissed = read_cache_at(&update_cache_path())
                .and_then(|c| c.dismissed_version)
                .is_some_and(|v| v == info.version);
            if !dismissed {
                eprintln!(
                    "[update] 新版本 mica {} 可用(点标题栏胶囊或命令面板安装):{}",
                    info.version, info.html_url
                );
                publish_available(info);
            }
        });
}

/// 手动检查流(Action::CheckForUpdates / 命令面板):强制绕过缓存。
pub(crate) fn begin_check_flow() {
    let channel = current_channel_from_tls();
    let _ = std::thread::Builder::new()
        .name("update-check-manual".into())
        .spawn(move || match check_for_update(true, channel) {
            Ok(UpdateCheckOutcome::Available(info)) => {
                eprintln!(
                    "[update] 新版本 mica {} 可用:{}",
                    info.version, info.html_url
                );
                publish_available(info);
            }
            Ok(UpdateCheckOutcome::UpToDate { current, latest }) => {
                eprintln!("[update] 已是最新(mica {current};服务端 {latest})");
            }
            Ok(UpdateCheckOutcome::Disabled) => {
                eprintln!("[update] MICA_NO_UPDATE_CHECK=1 已禁用更新检查");
            }
            Err(error) => eprintln!("[update] 检查失败:{error}"),
        });
}

/// 安装确认方式:GUI 消息框 / CLI stdin / CLI --yes 直装。
enum Confirm {
    MessageBox,
    Stdin,
    AssumeYes,
}

fn confirm_install(confirm: Confirm, version: &str) -> Result<bool, String> {
    match confirm {
        Confirm::AssumeYes => Ok(true),
        Confirm::Stdin => {
            print!("安装 mica {version}?(msiexec /qb-! /norestart)[y/N] ");
            let _ = std::io::stdout().flush();
            let mut line = String::new();
            std::io::stdin()
                .read_line(&mut line)
                .map_err(|e| format!("读取确认: {e}"))?;
            Ok(line.trim().eq_ignore_ascii_case("y"))
        }
        // SAFETY: 后台线程弹独立消息框,不阻塞 UI 线程。
        Confirm::MessageBox => {
            let text: HSTRING = format!(
                "下载并安装 mica {version}?\n\n安装器(msiexec /qb-!)会在 Mica 退出后运行,完成后自动重启。"
            )
            .into();
            let chosen = unsafe {
                MessageBoxW(
                    Some(HWND::default()),
                    &text,
                    windows::core::w!("Mica 更新"),
                    MB_OKCANCEL | MB_ICONINFORMATION,
                )
            };
            Ok(chosen == IDOK)
        }
    }
}

/// 安装流(GUI 胶囊点击 / Action::InstallUpdate):检查→下载→校验→
/// 确认→蹦床安装,请求所有窗口退出后由蹦床重启。
fn run_install(confirm: Confirm, channel: UpdateChannel) -> Result<(), String> {
    let info = match check_for_update(true, channel)? {
        UpdateCheckOutcome::Available(info) => info,
        UpdateCheckOutcome::Disabled => {
            return Err("更新检查被 MICA_NO_UPDATE_CHECK=1 禁用".into());
        }
        UpdateCheckOutcome::UpToDate { current, latest } => {
            return Err(format!("已是最新版本(mica {current};服务端 {latest})"));
        }
    };
    eprintln!("[update] 下载 mica {} 并校验 SHA-256 …", info.version);
    let msi = download_and_verify_msi(&info)?;
    if !confirm_install(confirm, &info.version)? {
        eprintln!("[update] 已取消安装");
        return Ok(());
    }
    let relaunch = std::env::current_exe().ok();
    launch_msi_installer(&msi, relaunch.as_deref())?;
    eprintln!("[update] 安装蹦床已启动;窗口即将关闭,安装完成后自动重启 Mica。");
    // 让路给 msiexec:请求全部存活窗口走正常关闭序(WM_CLOSE → 销毁)。
    let _ = window_registry::post_to_all_alive(
        WM_CLOSE,
        windows::Win32::Foundation::WPARAM(0),
        windows::Win32::Foundation::LPARAM(0),
    );
    Ok(())
}

/// 防止双击标题栏胶囊或重复触发命令面板并发拉起多份下载/安装蹦床。
static INSTALL_IN_FLIGHT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// GUI 安装流(Action::InstallUpdate / 胶囊点击):后台线程执行,
/// 消息框确认,绝不阻塞 UI 线程。必须在 UI 线程捕获配置的 `channel`。
pub(crate) fn begin_install_flow() {
    if INSTALL_IN_FLIGHT
        .compare_exchange(
            false,
            true,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
        )
        .is_err()
    {
        return;
    }
    let channel = current_channel_from_tls();
    let spawned = std::thread::Builder::new()
        .name("update-install".into())
        .spawn(move || {
            struct Guard;
            impl Drop for Guard {
                fn drop(&mut self) {
                    INSTALL_IN_FLIGHT.store(false, std::sync::atomic::Ordering::Release);
                }
            }
            let _guard = Guard;
            if let Err(error) = run_install(Confirm::MessageBox, channel) {
                eprintln!("[update] {error}");
            }
        });
    if spawned.is_err() {
        INSTALL_IN_FLIGHT.store(false, std::sync::atomic::Ordering::Release);
    }
}

// ---------------------------------------------------------------------------
// CLI(mica +check-update / mica +update)
// ---------------------------------------------------------------------------

pub(crate) fn cli_check_update(json: bool) -> i32 {
    if update_check_disabled_by_env() {
        eprintln!("mica +check-update: MICA_NO_UPDATE_CHECK=1 已禁用更新检查");
        return 1;
    }
    let channel = channel_from_user_config();
    let _guard = UPDATE_CHANNEL.with(|c| c.replace(channel));
    match check_for_update(true, channel) {
        Ok(UpdateCheckOutcome::Disabled) => {
            eprintln!("mica +check-update: MICA_NO_UPDATE_CHECK=1 已禁用更新检查");
            1
        }
        Ok(UpdateCheckOutcome::UpToDate { current, latest }) => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "up_to_date": true,
                        "current": current,
                        "latest": latest,
                    })
                );
            } else {
                println!("已是最新:mica {current}(服务端最新 {latest})");
            }
            0
        }
        Ok(UpdateCheckOutcome::Available(info)) => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "up_to_date": false,
                        "current": env!("CARGO_PKG_VERSION"),
                        "latest": info.version,
                        "tag": info.tag,
                        "url": info.html_url,
                        "prerelease": info.prerelease,
                    })
                );
            } else {
                println!(
                    "新版本 mica {} 可用:{}\n安装:mica +update",
                    info.version, info.html_url
                );
            }
            0
        }
        Err(error) => {
            eprintln!("mica +check-update: {error}");
            1
        }
    }
}

pub(crate) fn cli_update(yes: bool) -> i32 {
    if update_check_disabled_by_env() {
        eprintln!("mica +update: MICA_NO_UPDATE_CHECK=1 已禁用更新检查");
        return 1;
    }
    let channel = channel_from_user_config();
    let confirm = if yes {
        Confirm::AssumeYes
    } else {
        Confirm::Stdin
    };
    match run_install(confirm, channel) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("mica +update: {error}");
            1
        }
    }
}

// ---------------------------------------------------------------------------
// WinHTTP:只读 HTTPS GET(host 允许清单 + 手动重定向逐跳复验)
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct HttpTarget {
    host: String,
    path: String,
}

/// 拆 URL 并强制允许清单(https + 已知 host;拒绝 userinfo/反斜杠)。
fn split_allowed_url(url: &str) -> Result<HttpTarget, String> {
    if !url_allowed(url) {
        return Err(format!(
            "URL 不在允许清单(https 且 host ∈ api.github.com/github.com/objects.githubusercontent.com):{url}"
        ));
    }
    let rest = url.strip_prefix("https://").unwrap_or(url);
    let path_start = rest.find('/').unwrap_or(rest.len());
    let path = if path_start == rest.len() {
        "/".to_string()
    } else {
        rest[path_start..].to_string()
    };
    let host = rest[..path_start]
        .split(':')
        .next()
        .unwrap_or_default()
        .to_string();
    Ok(HttpTarget { host, path })
}

/// 相对 Location 解析(仅同 host 相对路径;绝对 URL 按完整规则复验)。
fn resolve_location(current: &HttpTarget, location: &str) -> Result<HttpTarget, String> {
    if location.starts_with("https://") || location.starts_with("http://") {
        return split_allowed_url(location);
    }
    if location.starts_with('/') {
        return Ok(HttpTarget {
            host: current.host.clone(),
            path: location.to_string(),
        });
    }
    Err(format!("不支持的重定向 Location: {location}"))
}

use windows::Win32::Networking::WinHttp::{
    WINHTTP_ACCESS_TYPE_DEFAULT_PROXY, WINHTTP_ADDREQ_FLAG_ADD, WINHTTP_FLAG_SECURE,
    WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_LOCATION, WINHTTP_QUERY_STATUS_CODE,
    WinHttpAddRequestHeaders, WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest,
    WinHttpQueryDataAvailable, WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse,
    WinHttpSendRequest, WinHttpSetOption, WinHttpSetTimeouts,
};

/// WinHTTP 句柄是裸 `*mut c_void`(null = 无效/失败)。
type HttpHandle = *mut core::ffi::c_void;

/// 重定向策略选项(windows-rs 未收录该常量,winhttp.h 原值)。
const WINHTTP_OPTION_REDIRECT_POLICY: u32 = 88;
/// 禁止自动重定向:跳转逐跳手动复验允许清单。
const WINHTTP_OPTION_REDIRECT_POLICY_NEVER: u32 = 0;

fn last_error(context: &str) -> String {
    // SAFETY: 线程局部错误码读取,无副作用。
    let code = unsafe { windows::Win32::Foundation::GetLastError() };
    format!("{context}: GetLastError={}", code.0)
}

/// HTTPS GET,流式喂 `sink`(分块落盘/哈希用);上限 `max_bytes`、
/// 接收超时 `timeout_ms`。手动跟随重定向(禁用 WinHTTP 自动跳转),
/// 每一跳重新过允许清单。UA = `mica/<version>`(WinHttpOpen 设置)。
pub(crate) fn https_get_streaming(
    url: &str,
    max_bytes: usize,
    timeout_ms: u32,
    sink: &mut dyn FnMut(&[u8]) -> Result<(), String>,
) -> Result<(), String> {
    let mut target = split_allowed_url(url)?;
    let agent: HSTRING = format!("mica/{}", env!("CARGO_PKG_VERSION")).into();
    // SAFETY: 每个句柄在其作用域尾经 WinHttpCloseHandle 关闭(错误路径
    // 同样覆盖);所有指针参数在对应调用期间存活。
    unsafe {
        let session = WinHttpOpen(
            PCWSTR(agent.as_ptr()),
            WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        );
        if session.is_null() {
            return Err(last_error("WinHttpOpen"));
        }
        let outcome = (|| -> Result<(), String> {
            let _ = WinHttpSetTimeouts(session, 5_000, 5_000, 10_000, timeout_ms as i32);
            let mut redirects = 0;
            loop {
                let connect =
                    WinHttpConnect(session, PCWSTR(to_wide(&target.host).as_ptr()), 443, 0);
                if connect.is_null() {
                    return Err(last_error(&format!("WinHttpConnect({})", target.host)));
                }
                let step = one_request(connect, &target, max_bytes, sink);
                let _ = WinHttpCloseHandle(connect);
                match step? {
                    Step::Done => return Ok(()),
                    Step::Redirect(next) => {
                        redirects += 1;
                        if redirects > 3 {
                            return Err("重定向次数超限(>3)".into());
                        }
                        target = next;
                    }
                }
            }
        })();
        let _ = WinHttpCloseHandle(session);
        outcome
    }
}

enum Step {
    Done,
    Redirect(HttpTarget),
}

/// 单跳请求:建 request → 禁自动跳转 → 发送 → 收响应 → 2xx 读体 /
/// 3xx 取 Location(调用方计数)。request 句柄在本函数内关闭。
///
/// # Safety
///
/// `connect` 必须存活;`sink` 指向调用方缓冲。
unsafe fn one_request(
    connect: HttpHandle,
    target: &HttpTarget,
    max_bytes: usize,
    sink: &mut dyn FnMut(&[u8]) -> Result<(), String>,
) -> Result<Step, String> {
    let path = to_wide(&target.path);
    let request = WinHttpOpenRequest(
        connect,
        windows::core::w!("GET"),
        PCWSTR(path.as_ptr()),
        PCWSTR::null(),
        PCWSTR::null(),
        std::ptr::null(),
        WINHTTP_FLAG_SECURE,
    );
    if request.is_null() {
        return Err(last_error("WinHttpOpenRequest"));
    }
    let step = (|| -> Result<Step, String> {
        // 隐式自动重定向会绕过允许清单:禁用之,逐跳手动复验。
        let policy = WINHTTP_OPTION_REDIRECT_POLICY_NEVER.to_ne_bytes();
        WinHttpSetOption(Some(request), WINHTTP_OPTION_REDIRECT_POLICY, Some(&policy))
            .map_err(|e| format!("禁用自动重定向失败: {e}"))?;
        let headers = to_wide("Accept: application/vnd.github+json\r\n");
        WinHttpAddRequestHeaders(request, &headers, WINHTTP_ADDREQ_FLAG_ADD)
            .map_err(|e| format!("WinHttpAddRequestHeaders: {e}"))?;
        WinHttpSendRequest(request, None, None, 0, 0, 0)
            .map_err(|e| format!("WinHttpSendRequest: {e}"))?;
        WinHttpReceiveResponse(request, std::ptr::null_mut())
            .map_err(|e| format!("WinHttpReceiveResponse: {e}"))?;
        match query_status_code(request)? {
            200..=299 => {
                read_body(request, max_bytes, sink)?;
                Ok(Step::Done)
            }
            301 | 302 | 303 | 307 | 308 => {
                let location = query_location(request)?;
                Ok(Step::Redirect(resolve_location(target, &location)?))
            }
            code => Err(format!("HTTP {code} GET {}", target.path)),
        }
    })();
    let _ = WinHttpCloseHandle(request);
    step
}

/// # Safety
///
/// `request` 归调用线程所有;输出指针调用期间有效。
unsafe fn query_status_code(request: HttpHandle) -> Result<u32, String> {
    let mut status: u32 = 0;
    let mut len = std::mem::size_of::<u32>() as u32;
    WinHttpQueryHeaders(
        request,
        WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
        PCWSTR::null(),
        Some((&mut status as *mut u32).cast()),
        &mut len,
        std::ptr::null_mut(),
    )
    .map_err(|e| format!("查询 HTTP 状态码: {e}"))?;
    Ok(status)
}

/// # Safety
///
/// 同 [`query_status_code`];缓冲在两次调用间存活。
unsafe fn query_location(request: HttpHandle) -> Result<String, String> {
    let level = WINHTTP_QUERY_LOCATION;
    let mut size: u32 = 0;
    let probe = WinHttpQueryHeaders(
        request,
        level,
        PCWSTR::null(),
        None,
        &mut size,
        std::ptr::null_mut(),
    );
    if let Err(e) = probe
        && size == 0
    {
        return Err(format!("查询 Location 失败: {e}"));
    }
    if size < 2 {
        return Err("重定向缺 Location".into());
    }
    let mut buf = vec![0u16; size as usize / 2 + 1];
    WinHttpQueryHeaders(
        request,
        level,
        PCWSTR::null(),
        Some(buf.as_mut_ptr().cast()),
        &mut size,
        std::ptr::null_mut(),
    )
    .map_err(|e| format!("读取 Location: {e}"))?;
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Ok(String::from_utf16_lossy(&buf[..end]))
}

/// # Safety
///
/// `chunk` 缓冲调用期间有效。
unsafe fn read_body(
    request: HttpHandle,
    max_bytes: usize,
    sink: &mut dyn FnMut(&[u8]) -> Result<(), String>,
) -> Result<(), String> {
    let mut chunk = vec![0u8; 64 * 1024];
    let mut total = 0usize;
    loop {
        let mut available: u32 = 0;
        WinHttpQueryDataAvailable(request, &mut available)
            .map_err(|e| format!("WinHttpQueryDataAvailable: {e}"))?;
        if available == 0 {
            return Ok(());
        }
        let want = available.min(chunk.len() as u32);
        let mut read: u32 = 0;
        WinHttpReadData(request, chunk.as_mut_ptr().cast(), want, &mut read)
            .map_err(|e| format!("WinHttpReadData: {e}"))?;
        if read == 0 {
            return Ok(());
        }
        total += read as usize;
        if total > max_bytes {
            return Err(format!(
                "响应超过上限 {} MiB({} 字节已收)",
                max_bytes / 1024 / 1024,
                total
            ));
        }
        sink(&chunk[..read as usize])?;
    }
}

pub(crate) fn https_get_bytes(
    url: &str,
    max_bytes: usize,
    timeout_ms: u32,
) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    https_get_streaming(url, max_bytes, timeout_ms, &mut |chunk| {
        out.extend_from_slice(chunk);
        Ok(())
    })?;
    Ok(out)
}

fn to_wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

// ---------------------------------------------------------------------------
// BCrypt SHA-256(Win32_Security_Cryptography;零第三方哈希 crate)
// ---------------------------------------------------------------------------

use windows::Win32::Security::Cryptography::{
    BCRYPT_ALG_HANDLE, BCRYPT_HASH_HANDLE, BCRYPT_SHA256_ALGORITHM, BCryptCloseAlgorithmProvider,
    BCryptCreateHash, BCryptDestroyHash, BCryptFinishHash, BCryptHashData,
    BCryptOpenAlgorithmProvider,
};

struct Sha256 {
    alg: BCRYPT_ALG_HANDLE,
    hash: BCRYPT_HASH_HANDLE,
}

impl Sha256 {
    pub fn new() -> Result<Self, String> {
        let mut alg = BCRYPT_ALG_HANDLE::default();
        let mut hash = BCRYPT_HASH_HANDLE::default();
        // SAFETY: 输出指针存活;句柄 Drop 兜底关闭。
        unsafe {
            let opened = BCryptOpenAlgorithmProvider(
                &mut alg,
                BCRYPT_SHA256_ALGORITHM,
                None,
                Default::default(),
            );
            if !opened.is_ok() {
                return Err(format!("BCryptOpenAlgorithmProvider(SHA256): {opened:?}"));
            }
            let created = BCryptCreateHash(alg, &mut hash, None, None, 0);
            if !created.is_ok() {
                let _ = BCryptCloseAlgorithmProvider(alg, 0);
                return Err(format!("BCryptCreateHash: {created:?}"));
            }
        }
        Ok(Self { alg, hash })
    }

    pub fn update(&mut self, data: &[u8]) -> Result<(), String> {
        // SAFETY:data 指针与长度同源。
        unsafe {
            let status = BCryptHashData(self.hash, data, 0);
            if !status.is_ok() {
                return Err(format!("BCryptHashData: {status:?}"));
            }
        }
        Ok(())
    }

    pub fn finish(&mut self) -> Result<String, String> {
        let mut out = [0u8; 32];
        // SAFETY:输出缓冲 32 字节(SHA-256 摘要长)。
        unsafe {
            let status = BCryptFinishHash(self.hash, &mut out, 0);
            if !status.is_ok() {
                return Err(format!("BCryptFinishHash: {status:?}"));
            }
        }
        Ok(out.iter().map(|b| format!("{b:02x}")).collect())
    }
}

impl Drop for Sha256 {
    fn drop(&mut self) {
        // SAFETY:句柄由 new 成功创建,Drop 恰好一次。
        unsafe {
            let _ = BCryptDestroyHash(self.hash);
            let _ = BCryptCloseAlgorithmProvider(self.alg, 0);
        }
    }
}

/// 一次到位的数据摘要(小数据;MSI 走流式 update)。生产路径用
/// `Sha256`/`sha256_file`,此便捷入口供调用方与单测共用。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn sha256_hex(data: &[u8]) -> Result<String, String> {
    let mut hasher = Sha256::new()?;
    hasher.update(data)?;
    hasher.finish()
}

/// 文件流式摘要(64 KiB 分块)。
pub(crate) fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file =
        std::fs::File::open(path).map_err(|e| format!("打开 {}: {e}", path.display()))?;
    let mut hasher = Sha256::new()?;
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut chunk)
            .map_err(|e| format!("读 {}: {e}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&chunk[..read])?;
    }
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bcrypt_sha256_matches_known_vectors() {
        // FIPS 180-2 / RFC 6234 vectors
        assert_eq!(
            sha256_hex(b"").unwrap(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc").unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq").unwrap(),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn bcrypt_sha256_streams_chunks_like_one_shot() {
        let data: Vec<u8> = (0u32..100_000).map(|i| (i % 251) as u8).collect();
        let mut hasher = Sha256::new().unwrap();
        for chunk in data.chunks(7) {
            hasher.update(chunk).unwrap();
        }
        assert_eq!(hasher.finish().unwrap(), sha256_hex(&data).unwrap());
        // 流式文件摘要与内存一致
        let dir = std::env::temp_dir().join(format!("mica-sha-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("blob.bin");
        std::fs::write(&path, &data).unwrap();
        assert_eq!(sha256_file(&path).unwrap(), sha256_hex(&data).unwrap());
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn url_split_enforces_allowlist_before_any_connection() {
        for allowed in [
            "https://api.github.com/repos/yudongyouqing/mica/releases/latest",
            "https://github.com/yudongyouqing/mica/releases/download/v1.6.0/mica.msi",
            "https://objects.githubusercontent.com/x?y=1",
        ] {
            assert!(split_allowed_url(allowed).is_ok(), "{allowed}");
        }
        for denied in [
            "http://api.github.com/x",            // 明文
            "https://evil.com/mica.msi",          // 域外
            "https://api.github.com.evil.com/x",  // 后缀伪装
            "https://user@api.github.com/x",      // userinfo
            "https://api.github.com\\evil.com/x", // 反斜杠
            "ftp://github.com/x",                 // 非 https
        ] {
            assert!(split_allowed_url(denied).is_err(), "{denied}");
        }
        let target = split_allowed_url("https://api.github.com/a/b?c=d").unwrap();
        assert_eq!(target.host, "api.github.com");
        assert_eq!(target.path, "/a/b?c=d");
        // 相对 Location:同 host 换路径;绝对 Location 按完整规则复验。
        let cur = HttpTarget {
            host: "github.com".into(),
            path: "/a".into(),
        };
        assert_eq!(
            resolve_location(&cur, "/releases/download/v1/mica.msi")
                .unwrap()
                .host,
            "github.com"
        );
        assert!(
            resolve_location(&cur, "https://evil.com/x")
                .unwrap_err()
                .contains("evil")
        );
        assert!(resolve_location(&cur, "relative/path").is_err());
    }

    #[test]
    fn env_flag_disables_check_without_network() {
        // 环境变量是硬开关:置 1 后 check_for_update 不触网直接 Disabled。
        // 先记录再还原,避免污染并行用例。
        let previous = std::env::var_os("MICA_NO_UPDATE_CHECK");
        unsafe {
            std::env::set_var("MICA_NO_UPDATE_CHECK", "1");
        }
        let outcome = check_for_update(true, UpdateChannel::Stable).unwrap();
        assert!(matches!(outcome, UpdateCheckOutcome::Disabled));
        unsafe {
            match previous {
                Some(v) => std::env::set_var("MICA_NO_UPDATE_CHECK", v),
                None => std::env::remove_var("MICA_NO_UPDATE_CHECK"),
            }
        }
    }

    #[test]
    fn version_dir_and_ps_quote_are_sanitized() {
        assert_eq!(safe_version_dir("1.6.0"), "1.6.0");
        assert_eq!(safe_version_dir("1.7.0-rc.1"), "1.7.0-rc.1");
        assert_eq!(
            safe_version_dir("..\\evil name|v"),
            ".._evil_name_v",
            "路径危险字符全部替换"
        );
        assert_eq!(safe_version_dir(""), "x");
        assert_eq!(ps_quote(r"C:\Mica\mica.msi"), r"C:\Mica\mica.msi");
        assert_eq!(ps_quote("C:'s msi.msi"), "C:''s msi.msi");
    }

    #[test]
    fn digest_compare_is_length_safe_and_exact() {
        assert!(digests_equal("aa", "aa"));
        assert!(!digests_equal("aa", "ab"));
        assert!(!digests_equal("aa", "aaa"));
        assert!(digests_equal("", ""));
    }

    #[test]
    fn cache_round_trips_through_disk() {
        let dir = std::env::temp_dir().join(format!("mica-update-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("update-check.json");
        let cache = UpdateCache {
            checked_at_epoch_secs: 123,
            latest: Some(ReleaseInfo {
                version: "1.6.0".into(),
                tag: "v1.6.0".into(),
                html_url: "https://github.com/yudongyouqing/mica/releases/tag/v1.6.0".into(),
                msi_url: Some(
                    "https://github.com/yudongyouqing/mica/releases/download/v1.6.0/mica.msi"
                        .into(),
                ),
                sha256sums_url: None,
                prerelease: false,
            }),
            dismissed_version: None,
        };
        write_cache_at(&path, &cache).unwrap();
        assert_eq!(read_cache_at(&path), Some(cache));
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn pill_snapshot_updates_only_on_change_and_hit_tests_rect() {
        // 全局 → 线程本地快照:同值不重写,命中矩形按半开区间判定。
        *AVAILABLE_UPDATE.lock().unwrap() = Some(ReleaseInfo {
            version: "9.9.9".into(),
            tag: "v9.9.9".into(),
            html_url: String::new(),
            msi_url: None,
            sha256sums_url: None,
            prerelease: false,
        });
        assert_eq!(pill_version().as_deref(), Some("9.9.9"));
        set_pill_rect(Some((100.0, 4.0, 60.0, 18.0)));
        assert!(pill_hit(100, 4));
        assert!(pill_hit(159, 21));
        assert!(!pill_hit(160, 4), "右缘开区间");
        assert!(!pill_hit(99, 4));
        assert!(!pill_hit(100, 3), "上缘之外");
        set_pill_rect(None);
        assert!(!pill_hit(100, 4), "无胶囊即无命中");
        *AVAILABLE_UPDATE.lock().unwrap() = None;
        assert_eq!(pill_version(), None);
    }
}
