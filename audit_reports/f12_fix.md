# F12 修复日志(CLI/自动更新/QuickTerminal/发布)

- 分支:`fix/audit-2026-12`(不 commit,仅工作树改动)。
- 范围:7 条核验 ≥75 分发现(F12-01/03/04/05/06/07/09)+ 1 条 F10 移交协同任务。
- 不修(另行处理):F12-02(50 分,MSI 签名/attestation 防线)、F12-08(50 分,macOS CI 覆盖 mica-mux)。
- 改动文件:`crates/mica-app/src/app/update.rs`、`crates/mica-app/src/app/quickterm.rs`、`crates/mica-app/src/cli.rs`、`crates/mica-app/src/mux_cli.rs`、`crates/mica-app/src/mux_tray.rs`、`.github/workflows/release.yml`。

---

## F12-01(P0)更新安装前排空其他 mica.exe 进程 — `app/update.rs` + `mux_cli.rs` + `mux_tray.rs`

- **枚举**:新增 `other_mica_pids()`——Toolhelp32 快照,排除自身;名字精确命中 `mica.exe`(大小写不敏感)后再 `OpenProcess + QueryFullProcessImageNameW` 比对映像全路径与当前 exe(防同名异径误伤);路径查不到按名字放行,打不开的 PID 视为已退出。
- **优雅退出请求**(`request_others_shutdown`),四通道互补:
  1. 控制面管道 `server.shutdown`(与 `mica mux kill-server` 同一条命令路径;`UnexpectedEof` 视为已应答);
  2. `mux serve` 新增"更新优雅停机"命名事件(FNV-1a 按端点派生名 `Local\mica-mux-update-shutdown-<hash>`,见 `mux_cli.rs::update_stop_event_name`;serve 创建、托盘/无窗两条路径等待)——覆盖 `MICA_MUX_NO_TRAY=1` 无窗守护;
  3. `RegisterWindowMessageW("MicaMuxTrayUpdateShutdown")` 广播(`mux_tray.rs` 按同名注册处理)——覆盖自定义 `--socket` 端点且更新进程无对应环境变量的守护进程;
  4. 逐 PID `EnumWindows + GetWindowThreadProcessId` 对全部顶层窗口投 `WM_CLOSE`(主窗 / `--attach-mux` / `--multi` 走正常关闭序回收会话)。
- **有界等待**:`wait_pids_exit`(OpenProcess(SYNCHRONIZE)+WaitForSingleObject,总预算 `DRAIN_TIMEOUT=20s`,覆盖守护进程 2s 会话宽限);超时未排空 → `launch_msi_installer` 直接 Err 取消安装,绝不放行 msiexec 给 Restart Manager 硬杀。
- **蹦台 relaunch 门**:脚本构造抽为纯函数 `build_trampoline_script`,`msiexec -Wait -PassThru` 取退出码,仅 `0/3010`(ERROR_SUCCESS / ERROR_SUCCESS_REBOOT_REQUIRED)时重启新版;安装回滚不再被伪装成成功、不再循环复现旧胶囊。
- 旧 `update.rs:312-316` 的"托管会话不受影响"反向警告删除——替换为真实的排空流程与排空失败指引(`mica mux kill-server`)。
- 回归测试:`trampoline_script_gates_relaunch_on_msiexec_exit_code`、`process_drain_enumeration_is_conservative`(含零误伤基线:测试宿主映像非 `mica.exe` → 枚举必空)、`update_stop_event_name_is_endpoint_derived_and_stable`、`update_shutdown_registration_is_stable_and_in_registered_range`。

## F12-03 release.yml tag ↔ Cargo 版本守门 — `.github/workflows/release.yml`

- 新增 step `Verify tag matches Cargo version`:`cargo metadata --no-deps` 取 `mica-app` 版本,与 `${GITHUB_REF_NAME}` 去 `v/V` 前缀严格相等,不等 `exit 1`。位于 Build MSI 之前,版本错位 tag 直接发不出 Release(消灭"广告版本 ≠ 安装版本 → 胶囊死循环"整类事故)。

## F12-04 `dismissed_version` 写入闭环 — `app/update.rs`

- 确认交互改为三选一 `InstallChoice { Install, Dismiss, Cancel }`:
  - GUI 消息框 `MB_YESNOCANCEL`(默认按钮=取消):是=安装 / **否=忽略此版本** / 取消=暂不处理;
  - CLI stdin:`y`=安装 / **`s`=忽略此版本** / 其余=取消。
- 写入路径:`dismiss_version_at(path, version)`(保留 checked_at/latest,仅置 `dismissed_version`)+ 进程级 `dismiss_available_update()`(取走 AVAILABLE_UPDATE 槽 + 写缓存 + 广播重绘,胶囊消失);取消/忽略路径同时清理已下载 MSI(F12-05 协同)。
- 手动检查(`begin_check_flow`)与启动检查(`spawn_startup_check`)共用 `is_dismissed` 谓词:已忽略版本只记日志不再上胶囊;显式 `mica +update` 仍可强制安装。
- 回归测试:`dismiss_write_persists_across_cache_refresh`、`resolve_install_choice_maps_yes_no_cancel`(内嵌于前者)。
- 备注:标题栏胶囊右键/命令面板动作位属 `app.rs`/`input.rs`(本轮禁区),已交付的写入点经"胶囊点击 → 确认框 → 忽略此版本"与 CLI `s` 两条用户可达路径闭环;后续若 app.rs 归口代理可再接 `dismiss_available_update()` 直达。

## F12-05 更新产物清理 — `app/update.rs`

- `sweep_updates_root(root, current_version)`:启动期(后台线程,`spawn_startup_check` 开头、策略门之前)清扫 `updates/` 下全部非当前版本目录;当前版本目录内顺手删 `.part` 半成品;删除失败只记日志下轮重试。
- 取消安装 / 忽略版本:`remove_update_version_dir` 就地回收该版本下载产物。
- 安装成功后的旧版本残留由新版首启的启动清扫收敛(蹦台重启 → `spawn_startup_check`)。
- 回归测试:`startup_sweep_removes_stale_versions_and_part_files`、`cancel_cleanup_removes_only_matching_version_dir`。

## F12-06 QT 呼出按当前显示器重算 — `app/quickterm.rs`

- 新增 `focused_monitor_rect(hwnd)`:焦点窗口(非 QT 自身)→ `MonitorFromWindow(MONITOR_DEFAULTTONEAREST)`;无焦点/焦点即 QT → 光标 `MonitorFromPoint`;输出 `(显示器左上, 全宽, 配置高度百分比)`,与 init 同一套几何公式。
- `show()` 重算矩形并与 `GetWindowRect` 比较:不同才动(同屏重呼等价旧 NOMOVE|NOSIZE 零开销),`SetWindowPos` 落到新位置(保持 TOPMOST);查询失败保守退回旧的原地路径。
- 跨分辨率显示器触发 `retarget_qt_surface`:按新尺寸重建 GPU surface/Renderer(与 `qt_draw` device-lost 分支同构)+ `resize_terminal` + `force_full`。
- 回归测试:`show_repositions_to_focused_monitor_geometry`(期望值用与生产同一把尺计算,多显示器环境断言"show 落地了重算结果")。

## F12-07 更新链路镜像回退 — `app/update.rs`

- 取舍说明(settings `update-mirror` 键属 mica-core 配置面/F3 域,本轮禁区):取最小自有配置——环境变量 `MICA_UPDATE_MIRRORS`,`;`/空白分隔的前缀改写式镜像列表(如 `https://ghfast.top`,改写为 `<mirror>/<官方 URL>`);取舍已写入代码注释与本文档。
- `configured_mirrors` 清洗非法声明(非 https、无 host、带 userinfo 直接忽略);`candidate_urls` 官方永远第一,仅合法声明进候选。
- 允许清单扩展:官方 3 域 ∪ 显式声明的镜像 host(`https_url_host` 同强度校验:https 强制 + host 全等,拒绝后缀伪装/userinfo/反斜杠);`split_allowed_url` 逐跳复验逻辑不变,未声明域一律拒绝。
- `check_for_update` / sums / MSI 下载全部走官方→镜像逐源回退(`get_bytes_with_fallback` + MSI 逐源流式重试,每次截断重写 `.part`);命中非官方源与全败(聚合各源错误)均记日志。
- 回归测试:`mirror_fallback_respects_explicit_declaration_only`。

## F12-09 `--window` 并入 focus 目标互斥 — `cli.rs`

- `focus` 下 `--window` 与 `--pane/--tab/--qt` 同锁:先查 `target_set`(重复目标报"只能指定一个目标")再置位;`new-tab`/`list` 的 `--window` 不参与互斥,维持现状。
- 回归测试:`focus_window_participates_in_target_mutex`(5 组非法组合 + new-tab/list 带窗不受影响)。

## F10 移交协同:QT bracketed paste 路由粘贴消毒 — `app/quickterm.rs`

- `apply_ipc` 的 `send-text` bracketed paste 包裹点改经 `crate::app::clipboard::normalize_paste`(已确认 F10 侧函数就绪,签名 `pub fn normalize_paste(text: &str) -> String`):孤立 `\n` → `\r\n`(ConPTY 语义)后再包 `\x1b[200~…\x1b[201~`,与主窗粘贴同一条消毒管线。
- 回归测试:`qt_send_text_bracketed_paste_routes_through_paste_sanitizer`(真 QT + 真 PTY,断言 writeq 落盘字节 `\x1b[200~a\r\nb\x1b[201~`)。

---

## 质量门(最终结果)

- `rustfmt`:五个改动 Rust 文件(`update.rs`/`quickterm.rs`/`cli.rs`/`mux_cli.rs`/`mux_tray.rs`)逐文件通过。
- `cargo clippy -p mica-app --all-targets -- -D warnings`:**全绿(0 error)**。过程中并行代理中间态曾三度阻塞(mica-core surface/keymap、mica-app tabs/mux_bridge/window_ipc、mica-mux auth/orphan/server 六条 clippy),均按预案等待重试;最终一次严格复跑零错误。期间自身文件被 clippy 抓出 2 处(`update.rs` collapsible_if、dead_code 属性位)均已修复。
- `cargo test -p mica-app --lib`:**ok. 182 passed; 0 failed; 1 ignored**。本分块新增 11 个回归测试全绿;并行代理中间态曾出现 clipboard/mux_bridge/orphan/strip 各自的红,均为其文件,等待后自愈,非本分块回归。

### 新增回归测试清单(本分块)

| 测试 | 对应发现 |
| --- | --- |
| `app::update::tests::trampoline_script_gates_relaunch_on_msiexec_exit_code` | F12-01 |
| `app::update::tests::process_drain_enumeration_is_conservative` | F12-01 |
| `mux_cli::tests::update_stop_event_name_is_endpoint_derived_and_stable` | F12-01 |
| `mux_tray::tests::update_shutdown_registration_is_stable_and_in_registered_range` | F12-01 |
| `app::update::tests::mirror_fallback_respects_explicit_declaration_only` | F12-07 |
| `app::update::tests::startup_sweep_removes_stale_versions_and_part_files` | F12-05 |
| `app::update::tests::cancel_cleanup_removes_only_matching_version_dir` | F12-05 |
| `app::update::tests::dismiss_write_persists_across_cache_refresh`(含 resolve_install_choice 映射) | F12-04 |
| `cli::tests::focus_window_participates_in_target_mutex` | F12-09 |
| `app::quickterm::tests::show_repositions_to_focused_monitor_geometry` | F12-06 |
| `app::quickterm::tests::qt_send_text_bracketed_paste_routes_through_paste_sanitizer` | F10 协同 |
