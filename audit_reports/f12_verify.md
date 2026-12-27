# F12 阶段一审计独立交叉核验报告

- 核验基线：分支 `dev` @ 4076bd6（以当前工作树为准）。
- 核验日期：2026-12-27。
- 核验方式：全新上下文，不采信阶段一结论；逐条回查源码，把每条发现当"待证伪假设"。
- 打分标准：100=实锤可达必现；75=特定条件可触发；50=理论风险/不可达/卫生项；25/0=误报。

---

## F12-01｜90｜成立（Critical 维持）——更新安装对其他 mica.exe 进程零处理，RM 硬杀 mux 守护/attach 窗口/PTY 全链实锤

核验证据（全部亲自回查）：

1. **蹦床只等自身 PID**：`crates/mica-app/src/app/update.rs:324`（`let pid = std::process::id()`）与 `update.rs:334-339`（脚本 `while((Get-Process -Id {pid} ...))` 后 `Start-Process msiexec '/i','...','/qb-!','/norestart' -Wait{relaunch}`）。确证蹦床只等待当前进程退出，最多 30s。
2. **WM_CLOSE 只投本进程窗口**：`update.rs:532-536` 调 `window_registry::post_to_all_alive(WM_CLOSE, ...)`；`crates/mica-app/src/app/window_registry.rs:26` 确认注册表是 `static REGISTRY: OnceLock<Mutex<Vec<SharedHwnd>>>`——纯进程内结构，无法触达其他 mica.exe 进程。
3. **mux 守护进程持续持有 mica.exe**：`crates/mica-app/src/mux_cli.rs:268-314`（`run_start` daemon 分支 277-303：`Command::new(exe).args(["mux","serve"])` + `CREATE_NO_WINDOW|DETACHED_PROCESS` spawn 独立进程）确证。`run_serve`（316-338）内 `mux_tray::run_with_tray` 托盘亦在同一守护进程。
4. **attach 窗口进程**：`crates/mica-mux/src/server.rs:47-83`（`default_gui_launcher`）确证 `pane.focus(attach_gui=true)` 时 spawn `mica.exe --attach-mux <pane>` 独立 GUI 进程。`lib.rs:203-211` 确证 `--multi`/`--attach-mux` 均为独立 GUI 进程；`lib.rs:267-272, 305-347, 374-443` 确证单实例门 NoInstance 时 spawn `mica --multi`。
5. **mux 探测只打警告、文案与实际相反**：`update.rs:312-316` 确证仅 `probe_running(&ctl_endpoint())` + `eprintln!("[update] 警告:...托管会话不受影响...")`，不阻塞、不等待、不关停。而托管会话恰是被杀对象——文案与实际行为相反，确证。
6. **自定义 socket 探测盲区**：`crates/mica-mux/src/endpoint.rs:22-29` 确证 `ctl_endpoint()` 读 `MICA_MUX_SOCKET` 环境变量覆盖；守护进程以 `--socket X` 启动而执行更新的进程无该环境变量时，探测打不到默认端点以外的任何东西——"连警告都没有"成立。
7. **main.wxs 时机**：`crates/mica-app/wix/main.wxs:81-83` 确证 `MajorUpgrade Schedule='afterInstallInitialize'`（先卸旧再装新，文件替换窗口最大）；`main.wxs:131-158` 确证包内含 `mica.exe`/`conpty.dll`/`OpenConsole.exe` 三个被替换文件。
8. **/qb-! 下 RM 行为定性准确**：Windows Installer 4.0+ 默认经 Restart Manager 处理文件占用（`MSIRESTARTMANAGERCONTROL` 默认 Always）；基本界面（/qb）下 FilesInUse/MsiRMFilesInUse 对话框均不出现，`/qb-!` 的 `!` 恰是抑制剩余模态框，按 `MSIRMSHUTDOWN` 默认语义静默关闭占用进程后继续。定性成立。
9. **数据丢失链路加固核验**：`crates/mica-app/src/mux_tray.rs` 全文无 `WM_QUERYENDSESSION`/`WM_ENDSESSION` 处理——RM 关闭守护进程时无优雅保存路径；`crates/mica-mux/src/snapshot.rs:20-51` 确证快照仅含 layout/title/cwd 元数据，不含 scrollback 与运行中进程——RM 硬杀后 PTY 子树（OpenConsole + shell）随 master 句柄关闭而消亡，运行中任务丢失。即便 RM 先礼后兵，`shutdown_graceful(GRACEFUL_KILL_MS=2000)`（mux_tray.rs:34）2 秒宽限也保不住运行中会话。
10. **附带缺陷确认**：`update.rs:326-333` 确证 relaunch 片段直接拼在 `-Wait` 后，不判 msiexec 退出码——安装回滚也会重启回旧版并复现同一胶囊。
11. **入口确认**：`app.rs:1569-1574`（胶囊点击 → `begin_install_flow`）、`app/input.rs:432-435`（`Action::InstallUpdate`）、`lib.rs:163-165`（`+update` → `cli_update`）、`update.rs:512-538`（`run_install` 全序）均在。

结论：链路每一环都实锤，代码内还存在与行为相反的警告文案（加重项）。给 90 而非 100 的唯一保留：触发前提是"存在其他 mica.exe 进程"——单实例、不用 mux 的用户自更新不触发；而对 mux/多窗用户（项目主推形态，#194/#209/#210 重点建设）一次正常更新即必现、且无任何确认机会（确认框只问"下载并安装"，update.rs:492-507）。

---

## F12-02｜50｜成立（Required 维持，属供应链卫生项）——MSI 无签名，SHA256SUMS 与产物同源，哈希只防传输损坏

核验证据：

1. `update.rs:184-233`（`download_and_verify_msi`）确证：sums 与 MSI 均从同一 release 资产取（`info.sha256sums_url`/`info.msi_url`），摘要匹配即交给 msiexec。哈希校验实现本身扎实（流式增量哈希 + 常时比较 + 落盘复核），但信任根与产物同源，只能证明"下载字节 == 上传字节"。
2. `.github/workflows/release.yml:21-54` 逐步核对：checkout → rust-toolchain → rust-cache → fetch-conpty → `cargo wix` → `Get-FileHash` 生成 sums → `gh release create`。全程无 signtool/attestation/cosign 任何环节。
3. `crates/mica-app/wix/main.wxs` 全文无签名配置；`crates/mica-app/build.rs`（全文）仅图标 + manifest 嵌入，无签名。发布链全链确无独立信任根。
4. 消费端 `mica-core/src/update.rs:13-17, 196-201` 允许清单 3 个 GitHub 域 + HTTPS 强制——传输面干净，但与"发布面被篡改"正交。

结论：事实全部核实。定 50：这是信任根缺失的架构卫生项，利用前提是 GitHub 账号/token/维护者构建机先被攻破（memory 有"API 推文件事故"前科说明发布面是真实事故面，但仍是二阶攻击路径），非当前可直接触发的功能缺陷。修复建议（Authenticode 或 attestation 验签）方向正确。

---

## F12-03｜75｜成立（Required 维持）——release.yml 无版本一致性守门，版本错位 tag 产出死循环更新

核验证据：

1. `release.yml:42-54` 确证：对任意 `v*` tag 直接构建发版，仅按 tag 含 `-` 判 prerelease，全程无 `cargo metadata`/版本比对。
2. `main.wxs:61-68` + `:42-44`（cargo-wix 注释）确证 MSI `Version='$(var.Version)'` = Rust 包版本（即 `CARGO_PKG_VERSION`），与 tag 无关。
3. 广告版本来源：`mica-core/src/update.rs:233, 268` 确证 `version` 完全派生自 `tag_name`（`strip_v(tag)`）。
4. 比较逻辑：`mica-app/src/app/update.rs:125-141, 153`（`evaluate`，`current = env!("CARGO_PKG_VERSION")`）+ `mica-core/src/update.rs:67-69, 78-93`（`is_newer_than` 按语义序）确证：安装错位 MSI 后进程仍是旧版本，tag 版本永远"更新"，胶囊在 24h TTL 后（`UPDATE_CACHE_TTL_SECS`）及每次手动检查重推同一 release。
5. MSI 侧不拒绝：`main.wxs:62` `Product Id='*'`（每次随机 ProductCode）+ MajorUpgrade 默认不接受同 ProductVersion 升级（无 `AllowSameVersionUpgrades`），版本错位时旧版不被移除、ARP 留并存条目——成立。

结论：代码与工作流事实全部实锤，后果链（重复下载安装、永不成功）逻辑闭合。定 75：触发前提是维护者打错 tag/re-tag 的人为失误（含 re-tag 后重发），属特定条件；一旦发生，死循环必现。两行守门 step 的修复方向正确且成本极低。

---

## F12-04｜100｜成立（Required 维持）——dismissed_version 全链只读不写，"忽略此版本"未闭环

核验证据：

1. 全仓 grep `dismiss`（本核验独立执行）：写入点仅 `crates/mica-core/src/update.rs:572`（`cfg(test)` 内）与 `:579`（断言 None）；`crates/mica-app/src/app/update.rs:1179`（测试构造 None）。生产代码零写入。
2. 消费点：`update.rs:436-445`（`spawn_startup_check` 读缓存 `dismissed_version`，命中则不广播）——确证"读"存在。
3. 保留点：`update.rs:169-176`（`check_for_update` 刷新缓存时 `let dismissed = ...and_then(|c| c.dismissed_version)` 原样带回，注释"用户语义"）——确证刻意保留。
4. 字段定义：`mica-core/src/update.rs:326-327`——确证 schema 就位。
5. 无入口：胶囊点击 = `begin_install_flow`（app.rs:1573）；命令面板仅 `CheckForUpdates`/`InstallUpdate`（input.rs:428-435）；CLI 仅 `+check-update`/`+update`（lib.rs:163-174）。均无写路径。
6. 胶囊无法消除：`AVAILABLE_UPDATE` 写点 grep 确证仅 `publish_available`（update.rs:415）与测试；无生产清除路径。用户唯一出路是 `check-updates = off`（settings.rs:601-606），全局连累。

结论：静态可证、无任何条件分支——"忽略此版本"功能 100% 未闭环，遇到不想要版本的用户必现"胶囊无法消除"。100。

---

## F12-05｜100｜成立（Required 维持）——更新 MSI/.part 落盘后永不清理

核验证据：

1. `update.rs:202-233` 确证：`create_dir_all(updates/<safe_version_dir>)` → 校验过 `rename(part → msi_path)` → 返回路径交蹦Tramp，函数内无删除路径。
2. 取消安装：`update.rs:524-526` 确证 `confirm_install` 返回 false 仅打印"已取消安装"，已下载 MSI 留存。
3. 网络中断：`update.rs:207-213` 确证 `.part` 写入中途失败无清理（下次同名截断覆盖，仅限同名版本）。
4. 全仓 grep `updates_dir|remove_dir`：`updates_dir` 仅 update.rs:202（调用）/235（定义）两处；remove_dir_all 命中点（config_ui.rs:423/482、orphan.rs:1273/1315）均与 updates 目录无关。确证无任何清扫代码。

结论：每次成功更新（以及取消安装）必然留下一个完整 MSI 目录，无任何条件性——确定性泄漏，必现。100。

---

## F12-06｜75｜成立（Required 维持）——QuickTerminal 显示器位置 init 一次性固化

核验证据：

1. `quickterm.rs:98-125`（`init`）确证：`MonitorFromWindow(hwnd_main, MONITOR_DEFAULTTONEAREST)` 求值一次（103），`CreateWindowExW` 用 `mi.rcMonitor.left/top` + `w_px/h_px` 定位定尺寸（105-118）。
2. init 仅跑一次：`quickterm.rs:333-341`（`qt_thread_body` 内调用一次）+ `:362-381`（`spawn_dedicated`，`QT_THREAD_GUARD` 原子保证每进程一次）+ `crates/mica-app/src/app/window.rs:1090`（唯一调用点）确证。
3. 存活期：`quickterm.rs:359-396` 确证 QT 专属线程活到最后一窗关闭（`shutdown_dedicated` 仅 WINDOW_COUNT 归零后调用），期间窗口对象复用，显示器不再重算。
4. `toggle`/`show`（quickterm.rs:616-670）确证：只 `ShowWindow(SW_HIDE)` 或 `SetWindowPos(HWND_TOPMOST, SWP_NOMOVE|SWP_NOSIZE|SWP_SHOWWINDOW)` + `SetForegroundWindow`——显式不移动。
5. `qt_respawn`（quickterm.rs:431-473）确证只重建 pty/Surface，不动窗口位置。

结论：代码路径全部实锤。定 75：触发需多显示器 + 主窗跨显示器移动/关闭后呼出（特定但常见的使用形态）；单显示器用户不受影响。

---

## F12-07｜75｜成立（Required 维持）——更新链路硬编码 GitHub 直连，无镜像/重试回退

核验证据：

1. `update.rs:49-51` 确证 `RELEASES_LATEST_URL`/`RELEASES_LIST_URL` 硬编码 `api.github.com`。
2. `update.rs:161-168` 确证按通道选 URL 后直接 `https_get_bytes(...)?`，失败即 `Err` 返回；`https_get_streaming`（727-774）内部仅重定向循环，连接/发送失败无重试。
3. `update.rs:184-209` 确证 sums 与 MSI 下载同样单源单次。
4. 允许清单锁死：`mica-core/src/update.rs:13-17`（3 个 GitHub 域）+ `update.rs:667-686`（每次连接前 `split_allowed_url`）确证任何镜像主机都会被拒。
5. 配置面：grep `crates/mica-core/src/config` 确证更新相关仅 `check-updates`/`update-channel` 两键（settings.rs:601-611），无 mirror/proxy 扩展点。

结论：代码路径实锤——直连抖动用户的更新检查（静默失败，仅 stderr）与手动 `+check-update`/`+update` 全链不可用。定 75：触发需特定网络环境（本机环境 memory 已证实直连间歇失败、ghfast.top 可用），多数网络环境不触发。

---

## F12-08｜50｜成立（Required 降档为卫生项）——CI macos job 未覆盖 mica-mux，跨平台声明无防线

核验证据：

1. `ci.yml:61-72` 确证 macos job 仅 `cargo clippy -p mica-core -p mica-render` 与对应 test，白名单不含 `mica-mux`。
2. 跨平台声明：`mux_tray.rs:1-5` 模块文档原文确证 "Strictly isolated inside mica-app so crates/mica-mux remains 100% GUI-free and cross-platform compilable for Linux/macOS remote hosts (#198)"；`mica-mux/src/lib.rs:3` 亦有同款声明。
3. 跨平台可行性现状：`crates/mica-mux/Cargo.toml` 确证依赖面跨平台（portable-pty/serde/anyhow，`windows` 仅在 `[target.'cfg(windows)'.dependencies]`）；grep 全 crate 确证 `windows::`/Win32 使用均在 `#[cfg(windows)]` 后面（endpoint.rs:59-73、transport/mod.rs:9-11、wsl.rs、ssh.rs、server.rs:49）——当前纪律痕迹良好，未见已腐化证据；但也正因 mac CI 从不编译它，"当前 100% 可编译"同样无人验证过。
4. windows job 是 `--workspace` 全量（ci.yml:42-43），故 mica-mux 在 Windows CI 有覆盖，缺口仅在非 Windows 编译面。

结论：防线缺失是静态事实，但当前无已发生的回归、无功能缺陷，属流程卫生项。定 50。修复成本两行（macos job 追加 `-p mica-mux`），值得做。

---

## F12-09｜100｜成立（Required 维持，严重度低但实锤）——--window 与 --pane/--tab/--qt 缺互斥校验

核验证据：

1. `cli.rs:174-183` 确证 `--window` 分支：直接 `request.window_id = Some(id)`，无 `if target_set { return Err("只能指定一个目标") }` 检查（focus 下置位 `target_set = true`，但不读它）；注释 172-173 原文"focus 下亦算一种目标"。
2. 对照组：`--pane`（144-149）、`--tab`（152-163）、`--qt`（165-171）、`--target`（202-212）四处均有检查 + 置位。
3. 测试基线：`cli.rs:443` 确证 `vec!["focus", "--pane=3", "--tab=1"]` 在 `invalid_options_are_not_treated_as_profiles_or_text` 的报错清单中；而 `focus --pane=3 --window=5` 组合不在清单（解析通过）。
4. 消费侧：`window_ipc.rs:172-190` 确证 `req.window_id` 优先寻窗、整请求（含 pane_id）投到该窗口——双目标被静默合并为"窗口 N 内的 pane M"。

结论：解析器行为静态实锤，一条命令必现，与自身错误文案契约及测试基线不一致。核验确信度 100（注意：这是契约一致性缺陷，实际影响低，与阶段一"影响低"的定性一致）。

---

## 汇总表

| ID | 阶段一定级 | 得分 | 结论 | 关键核验点 |
| --- | --- | --- | --- | --- |
| F12-01 | Critical | 90 | 成立 | 蹦床只等自身 PID（update.rs:324,337）；WM_CLOSE 走进程内注册表（window_registry.rs:26）；mux 守护/attach 进程 spawn 链齐备（mux_cli.rs:284-299、server.rs:47-83）；wxs afterInstallInitialize + /qb-! RM 静默杀定性准确；守护进程无 WM_QUERYENDSESSION 处理、快照仅元数据；警告文案与实际相反。保留 10 分：触发需存在其他 mica.exe 进程 |
| F12-02 | Required | 50 | 成立（卫生项） | release.yml 全链无签名（21-54 逐步核对）；build.rs/main.wxs 无签名；sums 与 MSI 同源属实。二阶攻击路径，非直接可达 |
| F12-03 | Required | 75 | 成立 | release.yml 无版本守门（42-54）；MSI Version=CARGO_PKG_VERSION（wxs:61-68）；广告版本=tag_name（core update.rs:233,268）；错位则 evaluate 死循环闭合。触发需维护者 tag 失误 |
| F12-04 | Required | 100 | 成立 | 全仓 grep 独立复核：生产零写入点，唯一 Some 在 cfg(test)；消费/保留点齐备；AVAILABLE_UPDATE 无清除路径，胶囊无法消除 |
| F12-05 | Required | 100 | 成立 | updates 目录仅创建无清扫（grep updates_dir/remove_dir 全覆盖）；取消安装亦留存 MSI。确定性泄漏必现 |
| F12-06 | Required | 75 | 成立 | init 一次固化（quickterm.rs:98-125）+ 每进程一次（362-381）+ 活到最后一窗（333-396）+ show 显式 NOMOVE|NOSIZE（651-661）+ respawn 不动位。触发需多显示器形态 |
| F12-07 | Required | 75 | 成立 | URL 硬编码（update.rs:49-51）、失败即 Err 无重试（161-168）、允许清单锁死 3 域（core 13-17）、config 无 mirror 键。触发需直连抖动环境（本机已证实） |
| F12-08 | Required | 50 | 成立（卫生项） | ci.yml:61-72 白名单确认；mica-mux 依赖面与 cfg 纪律现状良好（未见已腐化），缺的是非 Windows 编译防线。流程项 |
| F12-09 | Required | 100 | 成立（影响低） | --window 分支无互斥检查（cli.rs:174-183）对照四处有检查的分支 + 测试基线 443 行 + window_ipc.rs:174-190 双目标静默合并。一条命令必现 |

**核验总评**：9 条发现全部成立，无误报。阶段一定级判断总体准确：F12-01 的 Critical 定级成立（代码内反向警告文案加重），F12-08 建议从 Required 降档为卫生项（当前无实际回归、纯防线缺失）。>=75 分条数：**7 条**（F12-01/03/04/05/06/07/09）。
