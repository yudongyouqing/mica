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
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use mica_core::config::settings::Settings;
use mica_core::update::{
    ReleaseInfo, UPDATE_CACHE_TTL_SECS, UpdateCache, UpdateChannel, UpdatePolicy, https_url_host,
    parse_github_release_json, parse_sha256_for_asset, url_allowed,
};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, WAIT_OBJECT_0};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    EVENT_MODIFY_STATE, OpenEventW, OpenProcess, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, WaitForSingleObject,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowThreadProcessId, HWND_BROADCAST, IDNO, IDYES, MB_DEFBUTTON3,
    MB_ICONINFORMATION, MB_YESNOCANCEL, MessageBoxW, PostMessageW, RegisterWindowMessageW,
    WM_CLOSE,
};
use windows::core::{BOOL, HSTRING, PCWSTR, PWSTR};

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

// ---------------------------------------------------------------------------
// 镜像回退(F12-07):官方源优先,失败按序回退显式声明的镜像。
//
// 取舍说明:settings 的 `update-mirror` 键属 mica-core 配置面(F3 域),
// 本轮取最小自有配置——环境变量 `MICA_UPDATE_MIRRORS`,`;` 分隔的前缀
// 改写式镜像列表(如 `https://ghfast.top`,改写为 `<mirror>/<官方 URL>`)。
// 隐私契约不放松:镜像域必须 https 且与声明前缀的 host 完全一致,逐跳
// 复验逻辑原样沿用;未声明的域一律拒绝。
// ---------------------------------------------------------------------------

const MIRRORS_ENV: &str = "MICA_UPDATE_MIRRORS";

/// 读取并清洗镜像声明:仅保留 https + 可解析 host 的前缀(`not-a-url`、
/// 明文 http、带 userinfo 的声明直接忽略)。
fn configured_mirrors() -> Vec<String> {
    let raw = std::env::var(MIRRORS_ENV).unwrap_or_default();
    raw.split([';', '\n', ' '])
        .map(str::trim)
        .filter(|s| !s.is_empty() && https_url_host(s).is_some())
        .map(|s| s.trim_end_matches('/').to_string())
        .collect()
}

/// 候选 URL 序列:官方优先,其后按声明顺序逐个镜像改写。
fn candidate_urls(primary: &str) -> Vec<String> {
    let mut out = vec![primary.to_string()];
    for mirror in configured_mirrors() {
        out.push(format!("{mirror}/{primary}"));
    }
    out
}

/// URL 的 host 是否为某条已声明镜像的 host(与官方允许清单同强度:
/// https 强制 + host 全等,拒绝后缀伪装/userinfo/反斜杠)。
fn mirror_host_allowed(url: &str) -> bool {
    let Some(host) = https_url_host(url) else {
        return false;
    };
    configured_mirrors()
        .iter()
        .any(|m| https_url_host(m).is_some_and(|mh| mh.eq_ignore_ascii_case(host)))
}

/// 官方 → 镜像逐源回退的文本抓取;命中非官方源时记日志,全败聚合报错。
fn get_bytes_with_fallback(
    urls: &[String],
    max_bytes: usize,
    timeout_ms: u32,
) -> Result<Vec<u8>, String> {
    let mut errors = Vec::new();
    for url in urls {
        match https_get_bytes(url, max_bytes, timeout_ms) {
            Ok(body) => {
                if !url_allowed(url) {
                    eprintln!("[update] 官方源失败,已回退镜像源:{url}");
                }
                return Ok(body);
            }
            Err(e) => errors.push(format!("{url}: {e}")),
        }
    }
    Err(format!(
        "全部来源失败(官方 + {} 个镜像):\n  {}",
        urls.len().saturating_sub(1),
        errors.join("\n  ")
    ))
}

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
    let body = get_bytes_with_fallback(&candidate_urls(url), MAX_TEXT_BYTES, 20_000)?;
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
/// 摘要不符或缺失即删除产物拒绝安装。官方源失败按序回退镜像(F12-07),
/// 每次重试都截断重写 `.part`。返回落盘 MSI 路径。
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
    let sums = get_bytes_with_fallback(&candidate_urls(sums_url), MAX_TEXT_BYTES, 20_000)?;
    let sums_text = String::from_utf8(sums).map_err(|_| "SHA256SUMS.txt 不是 UTF-8".to_string())?;
    let expected = parse_sha256_for_asset(&sums_text, filename)
        .ok_or_else(|| format!("SHA256SUMS.txt 中没有 {filename} 的有效摘要"))?;
    let dir = updates_dir()?.join(safe_version_dir(&info.version));
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建 {}: {e}", dir.display()))?;
    let msi_path = dir.join(filename);
    let part_path = dir.join(format!("{filename}.part"));
    let mut download_errors = Vec::new();
    for url in candidate_urls(msi_url) {
        let mut hasher = Sha256::new()?;
        let mut file = std::fs::File::create(&part_path)
            .map_err(|e| format!("创建 {}: {e}", part_path.display()))?;
        let streamed = https_get_streaming(&url, MAX_MSI_BYTES, 120_000, &mut |chunk| {
            hasher.update(chunk)?;
            file.write_all(chunk)
                .map_err(|e| format!("写 {}: {e}", part_path.display()))
        });
        if let Err(e) = streamed {
            download_errors.push(format!("{url}: {e}"));
            continue;
        }
        drop(file);
        if !url_allowed(&url) {
            eprintln!("[update] 官方源失败,已回退镜像源:{url}");
        }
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
        return Ok(msi_path);
    }
    Err(format!(
        "MSI 下载全部来源失败(官方 + {} 个镜像):\n  {}",
        candidate_urls(msi_url).len().saturating_sub(1),
        download_errors.join("\n  ")
    ))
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

/// 启动期清扫(F12-05):`updates/` 下仅保留当前版本目录(旧版本 MSI
/// 安装完成即无用),并删除当前版本目录内的 `.part` 半成品。后台线程
/// 执行,删除失败只记日志(残留会在下轮启动重试)。
fn sweep_updates_root(root: &Path, current_version: &str) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let current = safe_version_dir(current_version);
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let path = entry.path();
        let name = path.file_name().and_then(|n| n.to_str());
        if name.is_some_and(|n| n == current) {
            sweep_part_files(&path);
        } else {
            match std::fs::remove_dir_all(&path) {
                Ok(()) => eprintln!("[update] 清扫旧版本产物:{}", path.display()),
                Err(e) => eprintln!("[update] 清扫失败 {}: {e}", path.display()),
            }
        }
    }
}

/// 删除目录内的 `.part` 下载半成品(启动时不可能有本进程的下载在途)。
fn sweep_part_files(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if entry
            .file_name()
            .to_str()
            .is_some_and(|n| n.ends_with(".part"))
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// 删除某版本的下载产物目录(取消安装 / 忽略版本后调用)。
/// 目录不存在视为已清理,返回是否干净。
fn remove_update_version_dir(root: &Path, version: &str) -> bool {
    let dir = root.join(safe_version_dir(version));
    match std::fs::remove_dir_all(&dir) {
        Ok(()) => {
            eprintln!("[update] 已清理下载产物:{}", dir.display());
            true
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        Err(e) => {
            eprintln!("[update] 清理失败 {}: {e}", dir.display());
            false
        }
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
// 安装前置(F12-01):排空其他 mica.exe 进程
//
// MSI MajorUpgrade 是"先卸旧再装新"的最大文件占用窗口;/qb-! 基本界面下
// Windows Installer 经 Restart Manager **静默硬杀**占用被替换文件
// (mica.exe / conpty.dll / OpenConsole.exe)的进程。mux 守护进程、
// --attach-mux 窗口、--multi 多开都是同一映像的独立进程——不先优雅送走
// 它们,一次正常更新就会丢光全部后台会话。因此 msiexec 放行前必须:
// 枚举 → 优雅退出请求 → 有界等待;排空失败宁可取消安装。
// ---------------------------------------------------------------------------

/// 其他 mica.exe 优雅退出的有界等待时长(守护进程含 2s 会话宽限)。
const DRAIN_TIMEOUT: Duration = Duration::from_secs(20);

/// Toolhelp 快照枚举其他 mica.exe 进程:排除自身;名字命中 `mica.exe`
/// 后再比对映像全路径与当前 exe(防同名异径误伤),路径查不到时按名字
/// 放行(权限/竞态场景,后续等待阶段同样只等不杀)。
fn other_mica_pids() -> Vec<u32> {
    let self_pid = std::process::id();
    let self_image = std::env::current_exe().ok();
    let mut out: Vec<u32> = Vec::new();
    // SAFETY: 快照句柄本侧持有;遍历失败(竞态消失)按枚举结束处理
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return out;
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        if Process32FirstW(snap, &mut entry).is_ok() {
            loop {
                let pid = entry.th32ProcessID;
                if pid != self_pid
                    && image_name_is_mica(&entry.szExeFile)
                    && pid_matches_self_image(pid, self_image.as_deref())
                {
                    out.push(pid);
                }
                if Process32NextW(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// 快照行 szExeFile 是否恰为 `mica.exe`(大小写不敏感;测试二进制
/// `mica_app-*.exe` 之类一律不命中)。
fn image_name_is_mica(name: &[u16; 260]) -> bool {
    let len = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    let text = String::from_utf16_lossy(&name[..len]);
    text.eq_ignore_ascii_case("mica.exe")
}

/// PID 的映像路径与当前 exe 是否同径;无法取得任一侧路径时放行(true),
/// 查到但不一致则排除(false)。
fn pid_matches_self_image(pid: u32, self_image: Option<&Path>) -> bool {
    let Some(self_image) = self_image else {
        return true;
    };
    // SAFETY: 只读查询;句柄用后即关
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return false;
        };
        if handle == HANDLE::default() {
            let _ = CloseHandle(handle);
            return false;
        }
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let queried = windows::Win32::System::Threading::QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        );
        let _ = CloseHandle(handle);
        if queried.is_err() {
            return true;
        }
        let other = String::from_utf16_lossy(&buf[..len as usize]);
        same_path(&other, self_image)
    }
}

/// Windows 路径宽松比较(大小写不敏感 + 分隔符归一)。
fn same_path(a: &str, b: &Path) -> bool {
    let norm = |s: &str| s.to_lowercase().replace('/', "\\");
    norm(a) == norm(&b.to_string_lossy())
}

/// 对全体其他 mica.exe 发出优雅退出请求:管道 `server.shutdown`(默认
/// 端点/环境对齐的守护进程)→ 命名事件(`mux serve` 的停机触发器)→
/// 注册消息广播(托盘窗)→ 逐 PID 对顶层窗口投 WM_CLOSE(GUI 进程)。
fn request_others_shutdown(pids: &[u32]) {
    if shutdown_mux_daemon_via_pipe() {
        eprintln!("[update] 已请求 mux 守护进程优雅停机(控制面管道)");
    }
    signal_mux_stop_event();
    broadcast_tray_shutdown_msg();
    for pid in pids {
        post_wm_close_to_process_windows(*pid);
    }
}

/// 走 mux 控制面管道请求 `server.shutdown`(与 `mica mux kill-server`
/// 同一条命令路径;连接断开 UnexpectedEof 视为守护进程已应答退出)。
fn shutdown_mux_daemon_via_pipe() -> bool {
    let endpoint = mica_mux::endpoint::ctl_endpoint();
    let Ok(mut client) = mica_mux::client::MuxClient::connect(&endpoint) else {
        return false;
    };
    let hello_ok = client
        .hello("mica-update", false)
        .map(|h| h.ok)
        .unwrap_or(false);
    if !hello_ok {
        return false;
    }
    match client.call(
        "server.shutdown",
        serde_json::json!({}),
        Duration::from_secs(5),
    ) {
        Ok(resp) => resp.ok,
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => true,
        Err(_) => false,
    }
}

/// 置位 `mux serve` 的"更新优雅停机"命名事件(MICA_MUX_NO_TRAY 无窗
/// 守护进程的唯一优雅停机入口;端点未对齐时静默跳过)。
fn signal_mux_stop_event() {
    let name = crate::mux_cli::update_stop_event_name(&mica_mux::endpoint::ctl_endpoint());
    let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
    // SAFETY: 名字缓冲存活至调用返回;句柄用后即关
    unsafe {
        if let Ok(handle) = OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(wide.as_ptr()))
            && !handle.is_invalid()
        {
            let _ = windows::Win32::System::Threading::SetEvent(handle);
            let _ = CloseHandle(handle);
        }
    }
}

/// 广播托盘窗注册消息:自定义 `--socket` 端点且更新进程无对应环境变量时,
/// 管道与命名事件都打不中守护进程,但它的托盘窗仍能收到该广播并优雅停机。
fn broadcast_tray_shutdown_msg() {
    // SAFETY: 只读注册表查询,按名返回全局稳定 id
    let msg = unsafe {
        RegisterWindowMessageW(PCWSTR(
            HSTRING::from(crate::mux_tray::TRAY_UPDATE_SHUTDOWN_MSG_NAME).as_ptr(),
        ))
    };
    if msg == 0 {
        return;
    }
    // SAFETY: 注册消息广播只被声明同名处理方的托盘窗消费
    unsafe {
        let _ = PostMessageW(
            Some(HWND_BROADCAST),
            msg,
            windows::Win32::Foundation::WPARAM(0),
            windows::Win32::Foundation::LPARAM(0),
        );
    }
}

/// 对某 PID 的全部顶层窗口投 WM_CLOSE(正常关闭序:PTY 回收 → 会话落盘
/// → 销毁),仅请求、不强杀。
fn post_wm_close_to_process_windows(pid: u32) {
    struct Collector {
        pid: u32,
        hwnds: Vec<usize>,
    }
    // SAFETY: 回调仅收集匹配 PID 的窗口句柄;LPARAM 携带借用指针,
    // EnumWindows 同步返回后才使用
    unsafe extern "system" fn collect(
        hwnd: HWND,
        lparam: windows::Win32::Foundation::LPARAM,
    ) -> BOOL {
        let collector = &mut *(lparam.0 as *mut Collector);
        let mut owner = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut owner));
        if owner == collector.pid {
            collector.hwnds.push(hwnd.0 as usize);
        }
        BOOL(1)
    }
    let mut collector = Collector {
        pid,
        hwnds: Vec::new(),
    };
    // SAFETY: 借用指针在枚举期间存活
    unsafe {
        let _ = EnumWindows(
            Some(collect),
            windows::Win32::Foundation::LPARAM(&mut collector as *mut _ as isize),
        );
    }
    for raw in collector.hwnds {
        // SAFETY: 仅投递消息,不触碰窗口内部状态
        unsafe {
            let _ = PostMessageW(
                Some(HWND(raw as *mut core::ffi::c_void)),
                WM_CLOSE,
                windows::Win32::Foundation::WPARAM(0),
                windows::Win32::Foundation::LPARAM(0),
            );
        }
    }
}

/// 有界等待其他 mica.exe 退出;返回仍存活的 PID(空 = 全部排空)。
fn wait_pids_exit(pids: &[u32], timeout: Duration) -> Vec<u32> {
    let deadline = Instant::now() + timeout;
    let mut survivors = Vec::new();
    for pid in pids {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            survivors.push(*pid);
            continue;
        }
        let ms = remaining.as_millis().min(u32::MAX as u128) as u32;
        // SAFETY: 只等不杀;句柄用后即关
        unsafe {
            let Ok(handle) = OpenProcess(
                PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
                false,
                *pid,
            ) else {
                continue; // 打不开 = 已退出或无权;不视为存活
            };
            if handle == HANDLE::default() {
                let _ = CloseHandle(handle);
                continue;
            }
            let waited = WaitForSingleObject(handle, ms);
            let _ = CloseHandle(handle);
            if waited != WAIT_OBJECT_0 {
                survivors.push(*pid);
            }
        }
    }
    survivors
}

/// 排空其他 mica.exe;超时未排空即 Err(取消安装),绝不放行 msiexec
/// 让 Restart Manager 硬杀。
fn drain_other_mica_processes(timeout: Duration) -> Result<(), String> {
    let pids = other_mica_pids();
    if pids.is_empty() {
        return Ok(());
    }
    eprintln!(
        "[update] 检测到 {} 个其他 Mica 进程(PID {pids:?}),请求优雅退出并等待 …",
        pids.len()
    );
    request_others_shutdown(&pids);
    let survivors = wait_pids_exit(&pids, timeout);
    if survivors.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "仍有 {} 个 Mica 进程未在 {}s 内退出(PID {survivors:?});安装已取消,以免 Windows Installer 强杀运行中的会话。请手动关闭其余 Mica 窗口,或执行 `mica mux kill-server` 后重试。",
            survivors.len(),
            timeout.as_secs()
        ))
    }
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

/// 蹦台脚本(纯函数,测试锁定):等待当前 PID 退出(≤30s)→
/// `msiexec /i <msi> /qb-! /norestart -Wait -PassThru` → 仅在退出码
/// 0/3010(ERROR_SUCCESS / ERROR_SUCCESS_REBOOT_REQUIRED)时重启新版。
/// 旧版无条件重启会把安装失败(回滚)伪装成成功并让用户循环重装。
fn build_trampoline_script(pid: u32, msi_literal: &str, relaunch_literal: Option<&str>) -> String {
    let relaunch_branch = relaunch_literal
        .map(|exe| format!("; Start-Process -FilePath '{exe}'"))
        .unwrap_or_default();
    format!(
        "$ErrorActionPreference='Stop'; \
         $deadline=(Get-Date).AddSeconds(30); \
         while((Get-Process -Id {pid} -ErrorAction SilentlyContinue) -and ((Get-Date) -lt $deadline)){{ Start-Sleep -Milliseconds 250 }}; \
         $code=(Start-Process -FilePath 'msiexec.exe' -ArgumentList '/i','\"{msi_literal}\"','/qb-!','/norestart' -Wait -PassThru).ExitCode; \
         if(($code -eq 0) -or ($code -eq 3010)){{{relaunch_branch}}}"
    )
}

/// msiexec 退出码是否允许重启新版(0 成功 / 3010 成功需重启)。
/// 生产语义已内联进 [`build_trampoline_script`];此谓词供单测锁定门语义。
#[cfg_attr(not(test), allow(dead_code))]
fn exit_code_allows_relaunch(code: i32) -> bool {
    code == 0 || code == 3010
}

/// 启动安装蹦床:先排空其他 mica.exe 进程(F12-01),再在安装目录之外
/// (系统 System32)的 powershell.exe 里等待当前 Mica PID 退出(至多 30s),
/// 随后 `msiexec /i <msi> /qb-! /norestart`,仅在安装成功时重启 mica.exe。
/// CLI/GUI 共用。
pub(crate) fn launch_msi_installer(
    msi_path: &Path,
    relaunch_exe: Option<&Path>,
) -> Result<(), String> {
    drain_other_mica_processes(DRAIN_TIMEOUT)?;
    let ps = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
        .join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    if !ps.is_file() {
        return Err(format!("找不到 PowerShell 蹦床:{}", ps.display()));
    }
    let pid = std::process::id();
    let msi_literal = ps_quote(&msi_path.to_string_lossy());
    let relaunch_literal = relaunch_exe.map(|exe| ps_quote(&exe.to_string_lossy()));
    let script = build_trampoline_script(pid, &msi_literal, relaunch_literal.as_deref());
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

/// 启动期后台检查(deferred_init,主窗线程):先清扫旧版本更新产物
/// (F12-05),策略 Off 或环境变量禁用时不触网;发现新版本(且未被
/// dismiss)广播 WM_APP_UPDATE。
pub(super) fn spawn_startup_check() {
    let channel = current_channel_from_tls();
    let _ = std::thread::Builder::new()
        .name("update-check".into())
        .spawn(move || {
            sweep_updates_root(
                &localappdata_mica_dir().join("updates"),
                env!("CARGO_PKG_VERSION"),
            );
            if UPDATE_POLICY.with(Cell::get) == UpdatePolicy::Off || update_check_disabled_by_env()
            {
                return;
            }
            let Ok(UpdateCheckOutcome::Available(info)) = check_for_update(false, channel) else {
                return;
            };
            if !is_dismissed(&info) {
                eprintln!(
                    "[update] 新版本 mica {} 可用(点标题栏胶囊或命令面板安装):{}",
                    info.version, info.html_url
                );
                publish_available(info);
            }
        });
}

/// 手动检查流(Action::CheckForUpdates / 命令面板):强制绕过缓存。
/// 已忽略的版本只记日志不再上胶囊(显式 `mica +update` 仍可安装)。
pub(crate) fn begin_check_flow() {
    let channel = current_channel_from_tls();
    let _ = std::thread::Builder::new()
        .name("update-check-manual".into())
        .spawn(move || match check_for_update(true, channel) {
            Ok(UpdateCheckOutcome::Available(info)) => {
                if is_dismissed(&info) {
                    eprintln!(
                        "[update] 新版本 mica {} 可用,但此版本已被忽略(+update 可强制安装)",
                        info.version
                    );
                    return;
                }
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

/// 安装确认三选一(F12-04 补全"忽略此版本"的落点)。
#[derive(Debug, PartialEq, Eq)]
enum InstallChoice {
    /// 下载好的 MSI 交给蹦台安装。
    Install,
    /// 忽略此版本:写 `dismissed_version`,本次及后续检查不再提示。
    Dismiss,
    /// 本次取消(下载产物就地清理)。
    Cancel,
}

/// 消息框结果 → 安装选择(IDYES=安装 / IDNO=忽略此版本 / 其余=取消)。
fn resolve_install_choice(code: i32) -> InstallChoice {
    if code == IDYES.0 {
        InstallChoice::Install
    } else if code == IDNO.0 {
        InstallChoice::Dismiss
    } else {
        InstallChoice::Cancel
    }
}

fn confirm_install(confirm: Confirm, version: &str) -> Result<InstallChoice, String> {
    match confirm {
        Confirm::AssumeYes => Ok(InstallChoice::Install),
        Confirm::Stdin => {
            print!("安装 mica {version}?(msiexec /qb-! /norestart)[y=安装/s=忽略此版本/N=取消] ");
            let _ = std::io::stdout().flush();
            let mut line = String::new();
            std::io::stdin()
                .read_line(&mut line)
                .map_err(|e| format!("读取确认: {e}"))?;
            Ok(match line.trim() {
                "y" | "Y" => InstallChoice::Install,
                "s" | "S" => InstallChoice::Dismiss,
                _ => InstallChoice::Cancel,
            })
        }
        // SAFETY: 后台线程弹独立消息框,不阻塞 UI 线程;默认按钮落在
        // 取消(最保守),防回车误装。
        Confirm::MessageBox => {
            let text: HSTRING = format!(
                "下载并安装 mica {version}?\n\n安装器(msiexec /qb-!)会在所有 Mica 窗口退出后运行,完成后自动重启。\n\n是:安装　否:忽略此版本　取消:暂不处理"
            )
            .into();
            let chosen = unsafe {
                MessageBoxW(
                    Some(HWND::default()),
                    &text,
                    windows::core::w!("Mica 更新"),
                    MB_YESNOCANCEL | MB_ICONINFORMATION | MB_DEFBUTTON3,
                )
            };
            Ok(resolve_install_choice(chosen.0))
        }
    }
}

/// "忽略此版本"缓存写入(F12-04:此前全链只读不写,胶囊无法消除)。
/// 保留 checked_at/latest,仅置 `dismissed_version`;该版本之后的启动与
/// 手动检查都不再广播胶囊,显式 `mica +update` 仍可安装。
fn dismiss_version_at(path: &Path, version: &str) -> Result<(), String> {
    let mut cache = read_cache_at(path).unwrap_or_default();
    cache.dismissed_version = Some(version.to_string());
    write_cache_at(path, &cache)
}

/// 该版本是否已被用户忽略(启动检查与手动检查共用同一判定)。
fn is_dismissed(info: &ReleaseInfo) -> bool {
    read_cache_at(&update_cache_path())
        .and_then(|c| c.dismissed_version)
        .is_some_and(|v| v == info.version)
}

/// 进程级"忽略当前胶囊版本":取走 AVAILABLE_UPDATE 槽 + 写缓存 + 广播
/// 重绘(胶囊消失)。无胶囊时返回 None。
/// 安装确认框(F12-04)已提供用户可达入口;本函数是供胶囊右键/命令面板
/// 等后续 UI 位(app.rs/input.rs 归口方)直接接入的程序化写路径——
/// F12 本轮禁区不含 app.rs,故暂无调用方,刻意保留。
#[allow(dead_code)]
pub(crate) fn dismiss_available_update() -> Option<String> {
    let version = AVAILABLE_UPDATE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()?
        .version;
    match dismiss_version_at(&update_cache_path(), &version) {
        Ok(()) => eprintln!("[update] 已忽略 mica {version}(后续检查不再提示)"),
        Err(e) => eprintln!("[update] 忽略版本写入失败:{e}"),
    }
    let _ = window_registry::post_to_all_alive(
        WM_APP_UPDATE,
        windows::Win32::Foundation::WPARAM(0),
        windows::Win32::Foundation::LPARAM(0),
    );
    Some(version)
}

/// 安装流(GUI 胶囊点击 / Action::InstallUpdate):检查→下载→校验→
/// 确认(安装/忽略/取消)→蹦床安装,请求所有窗口退出后由蹦床重启。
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
    match confirm_install(confirm, &info.version)? {
        InstallChoice::Install => {}
        InstallChoice::Cancel => {
            eprintln!("[update] 已取消安装");
            if let Ok(root) = updates_dir() {
                remove_update_version_dir(&root, &info.version);
            }
            return Ok(());
        }
        InstallChoice::Dismiss => {
            match dismiss_version_at(&update_cache_path(), &info.version) {
                Ok(()) => eprintln!("[update] 已忽略 mica {}(后续检查不再提示)", info.version),
                Err(e) => eprintln!("[update] 忽略版本写入失败:{e}"),
            }
            *AVAILABLE_UPDATE.lock().unwrap_or_else(|e| e.into_inner()) = None;
            let _ = window_registry::post_to_all_alive(
                WM_APP_UPDATE,
                windows::Win32::Foundation::WPARAM(0),
                windows::Win32::Foundation::LPARAM(0),
            );
            // 已忽略版本的 MSI 不再有用,就地清理。
            if let Ok(root) = updates_dir() {
                remove_update_version_dir(&root, &info.version);
            }
            return Ok(());
        }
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
/// F12-07:除官方 3 域外,显式声明(`MICA_UPDATE_MIRRORS`)的镜像 host
/// 同样放行——逐跳复验逻辑不变,未声明域一律拒绝。
fn split_allowed_url(url: &str) -> Result<HttpTarget, String> {
    if !(url_allowed(url) || mirror_host_allowed(url)) {
        return Err(format!(
            "URL 不在允许清单(https 且 host ∈ api.github.com/github.com/objects.githubusercontent.com ∪ MICA_UPDATE_MIRRORS 显式声明):{url}"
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

    // ------------------------------------------------------------------
    // F12-01:蹦台脚本仅在 msiexec 成功(0/3010)时重启新版;进程枚举
    // 不得误伤同前缀名的其他映像。
    // ------------------------------------------------------------------

    #[test]
    fn trampoline_script_gates_relaunch_on_msiexec_exit_code() {
        let script = build_trampoline_script(42, r"C:\upd\mica.msi", Some(r"C:\App\mica.exe"));
        assert!(
            script.contains("Get-Process -Id 42"),
            "仍要等待自身 PID 退出"
        );
        assert!(script.contains("-PassThru"), "必须取回 msiexec 退出码");
        assert!(script.contains("'-Wait -PassThru'") || script.contains("-Wait -PassThru"));
        assert!(script.contains("$code -eq 3010"), "3010(需重启)也算成功");
        assert!(script.contains("$code -eq 0"));
        // relaunch 必须整体包在退出码分支内,不得再无条件拼接
        assert!(script.trim_end().ends_with('}'), "重启动作必须被 if 包裹");
        assert!(
            script
                .rsplit("if(($code -eq 0) -or ($code -eq 3010))")
                .next()
                .is_some_and(
                    |after_gate| after_gate.contains("Start-Process -FilePath 'C:\\App\\mica.exe'")
                ),
            "重启指令必须在退出码门之内"
        );
        // 无 relaunch(不传 exe)时不留重启尾巴
        let bare = build_trampoline_script(7, r"C:\upd\mica.msi", None);
        assert!(!bare.contains("Start-Process -FilePath 'C:"));
        assert!(exit_code_allows_relaunch(0));
        assert!(exit_code_allows_relaunch(3010));
        for failed in [1603, 1605, 1, -1, 3011] {
            assert!(
                !exit_code_allows_relaunch(failed),
                "msiexec 失败码 {failed} 不得重启新版"
            );
        }
    }

    #[test]
    fn process_drain_enumeration_is_conservative() {
        // 映像名匹配只认精确 `mica.exe`;测试宿主(mica_app-*.exe 等)、
        // 同前缀名一律不命中。
        assert!(image_name_is_mica(&wide("MICA.EXE")));
        assert!(image_name_is_mica(&wide("mica.exe")));
        assert!(!image_name_is_mica(&wide("mica_app-8f2a1c.exe")));
        assert!(!image_name_is_mica(&wide("micasso.exe")));
        assert!(!image_name_is_mica(&wide("mica.exe.bak")));
        // 路径比较大小写与分隔符不敏感
        assert!(same_path(r"C:\APP\Mica.exe", Path::new(r"c:\app\mica.exe")));
        assert!(same_path("C:/App/mica.exe", Path::new(r"C:\App\mica.exe")));
        assert!(!same_path(
            r"C:\Other\mica.exe",
            Path::new(r"C:\App\mica.exe")
        ));
        // 测试进程的映像不是 mica.exe:枚举必须为空(零误伤基线)
        assert!(other_mica_pids().is_empty());
        // 宽松 helper:wide 编码
        fn wide(text: &str) -> [u16; 260] {
            let mut buf = [0u16; 260];
            for (dst, src) in buf.iter_mut().zip(text.encode_utf16()) {
                *dst = src;
            }
            buf
        }
    }

    // ------------------------------------------------------------------
    // F12-07:镜像回退只放行显式声明(https + host 全等)的域。
    // ------------------------------------------------------------------

    #[test]
    fn mirror_fallback_respects_explicit_declaration_only() {
        const OFFICIAL: &str =
            "https://github.com/yudongyouqing/mica/releases/download/v1.6.0/mica.msi";
        let previous = std::env::var_os(MIRRORS_ENV);
        unsafe {
            std::env::set_var(
                MIRRORS_ENV,
                "https://ghfast.top; not-a-url ;http://plain.top;https://user@evil.top",
            );
        }
        // 合法声明:改写 URL 通过逐跳校验,host/path 正确拆分
        let rewritten = format!("https://ghfast.top/{OFFICIAL}");
        assert!(mirror_host_allowed(&rewritten));
        let target = split_allowed_url(&rewritten).unwrap();
        assert_eq!(target.host, "ghfast.top");
        assert_eq!(target.path, format!("/{OFFICIAL}"));
        // 无效声明被清洗,不影响拒绝面:外域、明文、后缀伪装一律仍拒
        for denied in [
            "https://evil.com/mica.msi",
            "http://ghfast.top/mica.msi",
            "https://ghfast.top.evil.com/mica.msi",
            "https://user@ghfast.top/mica.msi",
        ] {
            assert!(split_allowed_url(denied).is_err(), "{denied}");
        }
        // 候选序列:官方永远第一,只有合法声明进候选
        let urls = candidate_urls(OFFICIAL);
        assert_eq!(urls[0], OFFICIAL);
        assert_eq!(urls.len(), 2, "非法镜像声明不得进候选");
        assert_eq!(urls[1], rewritten);
        unsafe {
            match previous {
                Some(v) => std::env::set_var(MIRRORS_ENV, v),
                None => std::env::remove_var(MIRRORS_ENV),
            }
        }
        // 未声明镜像:改写 URL 被拒,候选只剩官方
        assert!(!mirror_host_allowed(&rewritten));
        assert_eq!(candidate_urls(OFFICIAL), vec![OFFICIAL.to_string()]);
    }

    // ------------------------------------------------------------------
    // F12-05:启动清扫只保留当前版本目录,并顺手清当前版本的 .part;
    // 取消/忽略安装后按版本目录精准回收。
    // ------------------------------------------------------------------

    #[test]
    fn startup_sweep_removes_stale_versions_and_part_files() {
        let root = std::env::temp_dir().join(format!("mica-sweep-test-{}", std::process::id()));
        let old = root.join("1.5.0");
        let current = root.join("1.6.0");
        let _ = std::fs::create_dir_all(old.join("nested"));
        let _ = std::fs::create_dir_all(&current);
        std::fs::write(old.join("mica.msi"), b"old").unwrap();
        let _ = std::fs::create_dir_all(root.join("1.7.0-rc.1"));
        std::fs::write(current.join("mica.msi"), b"keep").unwrap();
        std::fs::write(current.join("mica.msi.part"), b"stale").unwrap();
        sweep_updates_root(&root, "1.6.0");
        assert!(!old.exists(), "旧版本目录必须被清扫");
        assert!(!root.join("1.7.0-rc.1").exists(), "预发版本目录同样被清扫");
        assert!(current.join("mica.msi").exists(), "当前版本产物保留");
        assert!(!current.join("mica.msi.part").exists(), ".part 半成品被清");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cancel_cleanup_removes_only_matching_version_dir() {
        let root = std::env::temp_dir().join(format!("mica-cancel-test-{}", std::process::id()));
        let dir = root.join("1.7.0");
        let _ = std::fs::create_dir_all(&dir);
        std::fs::write(dir.join("mica.msi"), b"mz").unwrap();
        assert!(remove_update_version_dir(&root, "1.7.0"));
        assert!(!dir.exists());
        assert!(remove_update_version_dir(&root, "1.7.0"), "不存在 = 已清理");
        assert!(
            remove_update_version_dir(&root, "1.8.0-nope"),
            "目录不存在的重复清理同样视为已清理"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    // ------------------------------------------------------------------
    // F12-04:"忽略此版本"写入闭环(此前全链只读不写)。
    // ------------------------------------------------------------------

    #[test]
    fn dismiss_write_persists_across_cache_refresh() {
        let dir = std::env::temp_dir().join(format!("mica-dismiss-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("update-check.json");
        // 无缓存时忽略写入也要成功(空缓存起步)
        dismiss_version_at(&path, "1.6.0").unwrap();
        let cache = read_cache_at(&path).unwrap();
        assert_eq!(cache.dismissed_version.as_deref(), Some("1.6.0"));
        // 后续检查刷新(checked_at/latest 更新)保留 dismissed 语义
        let mut cache = read_cache_at(&path).unwrap();
        cache.checked_at_epoch_secs = 42;
        cache.latest = None;
        write_cache_at(&path, &cache).unwrap();
        dismiss_version_at(&path, "1.7.0").unwrap();
        let cache = read_cache_at(&path).unwrap();
        assert_eq!(
            cache.checked_at_epoch_secs, 42,
            "刷新时间不得被忽略动作抹掉"
        );
        assert_eq!(cache.dismissed_version.as_deref(), Some("1.7.0"));
        // 判定与 ReleaseInfo 对齐(与启动/手动检查同一谓词路径的输入形状)
        let info = ReleaseInfo {
            version: "1.7.0".into(),
            tag: "v1.7.0".into(),
            html_url: String::new(),
            msi_url: None,
            sha256sums_url: None,
            prerelease: false,
        };
        let persisted = read_cache_at(&path).unwrap();
        let dismissed = persisted
            .dismissed_version
            .as_deref()
            .is_some_and(|v| v == info.version);
        assert!(dismissed, "is_dismissed 的核心谓词必须命中");
        // 取消/安装选择的映射:是=装 / 否=忽略 / 其余=取消
        assert_eq!(resolve_install_choice(IDYES.0), InstallChoice::Install);
        assert_eq!(resolve_install_choice(IDNO.0), InstallChoice::Dismiss);
        assert_eq!(resolve_install_choice(2), InstallChoice::Cancel);
        assert_eq!(resolve_install_choice(0), InstallChoice::Cancel);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
    }
}
