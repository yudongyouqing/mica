# F12 CLI/更新/QuickTerminal/发布 修复自审(self-review)

- 审查人:F12 自审代理(独立回查,不采信 fix 日志结论,逐条按"待证伪假设"读当前工作树)
- 审查对象:`fix/audit-2026-12` 工作树(vs HEAD 4076bd6),范围 = F12-01/03/04/05/06/07/09 共 7 条
- 输入:`audit_reports/f12.md`、`f12_verify.md`、`f12_fix.md`
- 结论分级:闭合 / 部分闭合 / 未闭合

---

## F12-01(P0)|更新安装硬杀其他 mica.exe 进程 → **大部分闭合(核心链闭合;发现 1 个新引入回归 + 4 项已声明/窄残留)**

### 四通道优雅退出(逐点核对当前代码)

| 通道 | 实现 | 覆盖面 |
|---|---|---|
| 1. 控制面管道 `server.shutdown` | `update.rs:520-556`(`MuxClient::connect` + hello + call,5s 超时;`UnexpectedEof` 视为已应答) | 默认端点 / 环境对齐的守护进程 |
| 2. 命名停机事件 | `mux_cli.rs:319-331`(FNV-1a 按端点派生名)+ `:335-350`(serve 创建)+ `update.rs:558-572`(OpenEventW+SetEvent);消费:`mux_tray.rs:218-238`(NO_TRAY 分支)与 `:289-310`(托盘等待线程 → `WM_APP_UPDATE_STOP`) | `MICA_MUX_NO_TRAY=1` 无窗守护(端点对齐时) |
| 3. `RegisterWindowMessageW("MicaMuxTrayUpdateShutdown")` 广播 | `update.rs:574-595`(HWND_BROADCAST)+ `mux_tray.rs:631-637`(同名注册处理 → `request_graceful_shutdown`,mux_tray.rs:338-346) | 自定义 `--socket` 且带托盘的守护进程 |
| 4. 逐 PID EnumWindows + WM_CLOSE | `update.rs:597-639` | 主窗 / `--attach-mux` / `--multi` GUI 进程 |

有界等待 + fail-closed:`wait_pids_exit`(update.rs:641-674,`OpenProcess(SYNCHRONIZE)` + `WaitForSingleObject`,总预算 `DRAIN_TIMEOUT=20s`,update.rs:432)→ 未排空即 `drain_other_mica_processes` 返回 Err(update.rs:676-695)→ `launch_msi_installer` 在 `update.rs:769` 直接 `?` 上抛,**msiexec 不放行**。旧"托管会话不受影响"反向警告已删(diff 确认),替换为排空日志与 `mica mux kill-server` 指引。

**relaunch 0/3010 门**:`build_trampoline_script`(update.rs:741-763)纯函数化,`msiexec -Wait -PassThru` 取码,仅 `0/3010` 进 relaunch 分支;测试 `trampoline_script_gates_relaunch_on_msiexec_exit_code` 锁定门结构(重启指令在 if 内、失败码 1603/3011 等不重启)。用户体验核对:安装成功 → 新版自启;安装失败 → 不再伪装成功、不再循环旧胶囊,代价是失败时本地无文案(msiexec /qb-! 的错误框转瞬即逝),属可接受换善。

**自身窗口关闭时序**:run_install 在蹦床启动**后**投本进程 WM_CLOSE(update.rs:1093-1098)——排空只针对其他进程,顺序正确。

### 闭合判定与残留

- **已闭合**:mux 守护 + attach 窗口 + 多开进程在安装前被枚举、优雅送走、超时宁可取消安装——Restart Manager 硬杀数据丢失的主链已断;蹦台失败循环已断。
- **新引入回归(本次自审发现,fix 日志未申报)**:`mux_tray.rs:218-238` NO_TRAY 分支改为 `WaitForSingleObject(event, INFINITE)`——**只等事件、不再观察服务停机**。而 `mica-mux` 的 `server.wait()` 语义含"零 pane 30s 自动退出"(mica-mux/src/server.rs:926-927、1251-1255;`idle_grace` 默认 30s)。结果:`MICA_MUX_NO_TRAY=1` 的守护进程在最后一个 pane 关闭后**不再退出**,永久滞留(持有 mica.exe、下次更新时才被事件唤醒)。修复建议:改 `WaitForMultipleObjects`(server 句柄 + 事件)或轮询 `is_stopped` + 事件的循环。
- **残留 1(窄)**:排空只枚举一次,20s 等待期间新拉起的 mica.exe(守护进程 gui_launcher 补 spawn、用户 CLI 触发单实例门 spawn `--multi`)不在等待集 → 蹦台放行后被 RM 杀。触发需用户/系统在排空窗口内恰好起新 Mica,概率低;加固方向:等待循环内重枚举。
- **残留 2(设计取舍,可接受)**:NO_TRAY + 自定义 `--socket` 守护进程四通道全打不中(管道/事件端点不对齐、无托盘窗、无窗口)→ 20s 超时 → 安装取消并给 kill-server 指引。fail-closed 符合"宁可不装不可硬杀"的修复原则。
- **残留 3(竞态,窄)**:命名事件先于托盘窗创建被置位 → `tray_hwnd()` 为 None → `PostMessageW` 被跳过(mux_tray.rs:304-306)→ 该守护进程不走本通道;端点对齐时通道 1 提供冗余,后果最多是安装取消。同族:通道 4 的 WM_CLOSE 打到**托盘窗**时走 DefWindowProc → 仅销毁托盘窗(tray_wndproc 无 WM_CLOSE 臂,mux_tray.rs:662-666),守护不停——与通道 3 同可见域,通道 3 总是更早正确命中,后果仅"守护进程丢托盘图标"的窄竞态。
- **映像双校验质量**(任务问询):`image_name_is_mica`(update.rs:476-481,精确等值大小写不敏感,`mica_app-*.exe`/`micasso.exe`/`mica.exe.bak` 全不命中,有测试基线)+ `pid_matches_self_image`(update.rs:486-517,`QueryFullProcessImageNameW` 全路径 + `same_path` 大小写/分隔符归一)。**全程无 TerminateProcess**——误伤面上限只是对同映像进程投 WM_CLOSE。两处小瑕疵:(a) `same_path` 无 8.3/符号链接规范化,短路径启动的实例可能被误判异径而**排除出排空**(→ 被 RM 杀;要求 current_exe 与 QueryFullProcessImageNameW 对同一文件给出不同形态,极窄);(b) 策略不一致:枚举侧 OpenProcess 失败 → 排除(保守),等待侧 OpenProcess 失败 → 视为已退出(乐观)——混合完整性级别场景下等待侧可能漏等,同样是窄面。

### 测试核验

`trampoline_script_gates_relaunch_on_msiexec_exit_code`、`process_drain_enumeration_is_conservative`(零误伤基线:测试宿主非 mica.exe → 枚举必空)、`update_stop_event_name_is_endpoint_derived_and_stable`、`update_shutdown_registration_is_stable_and_in_registered_range`(0xC000..=0xFFFF 区间断言)——均在 182 绿中。

---

## F12-03|release.yml 版本守门 → **闭合**

`.github/workflows/release.yml:30-45`:Build MSI 之前新增 step,`cargo metadata --no-deps` 取 `mica-app` 版本,与 `${GITHUB_REF_NAME}` 去 `v/V` 前缀后**严格相等**(`-cne` 大小写敏感不等即 `exit 1` + `::error::` 注解)。核对:(a) 预发 tag(`v1.7.0-rc.1`)与 Cargo 版本字符串逐字比对,兼容;(b) 版本错位 tag 直接发不出 Release,"广告版本 ≠ 安装版本 → 胶囊死循环"整类事故在源头消灭;(c) 位于 fetch-conpty 之后 Build MSI 之前,失败不烧构建时间。吹毛求疵:`TrimStart('v','V')` 会剥掉多重前缀(`vv1.2.3` 误过)——无现实触发面,不计。

## F12-04|dismissed_version 只读不写 → **闭合(两条用户可达路径);程序化入口未接线(有意、已注释)**

- 三选一确认:`InstallChoice`(update.rs:931-940)、`resolve_install_choice`(943-951,IDYES/IDNO/其余)、GUI `MB_YESNOCANCEL|MB_DEFBUTTON3`(默认钮=取消,防回车误装,update.rs:969-987)、CLI `y/s/N`(953-967)。
- 写入:`dismiss_version_at`(update.rs:992-997,保留 checked_at/latest)挂进 run_install 的 Dismiss 分支(1031+,同时取走 `AVAILABLE_UPDATE` + 广播 WM_APP_UPDATE + 清理该版本目录);消费:`is_dismissed`(999-1004)挂进 `spawn_startup_check` 与 `begin_check_flow`——已忽略版本只记日志不上胶囊;`mica +update` 强制安装语义保留。
- `dismiss_available_update`(update.rs:1011-1029)为 `#[allow(dead_code)]` 预留(胶囊右键/命令面板位属 app.rs/input.rs 禁区),注释明示,无欺瞒。
- 残余:胶囊点击仍是直接进安装流,"忽略"只经确认框"否"或 CLI `s` 可达——用户可达性已成立(胶囊无法消除的死语义已终结),建议后续把程序化入口接到 UI 位。

## F12-05|更新产物永不清理 → **闭合**

- `sweep_updates_root`(update.rs:352-383):`spawn_startup_check` 线程开头、**策略门之前**执行(check-updates=off 也清扫,update.rs:867-873);保留当前版本目录、删其余版本目录与当前版本 `.part`;失败只记日志下轮重试。
- 取消/忽略:`remove_update_version_dir`(395-412,NotFound 视为已清)就地回收。
- 安装成功残留:蹦台重启新版 → 新版启动清扫收敛。
- 边界核对:`safe_version_dir`(332-345)白名单字符 + 精确 `.`/`..` 拒绝,无穿越;多版本并存的清扫竞态(新版启动删旧版正被 msiexec 持用的 MSI → Windows 共享冲突删除失败,仅日志)无害。

## F12-06|QT 显示器位置一次性固化 → **闭合**

- `focused_monitor_rect`(quickterm.rs:635-658):前台窗(非 QT 自身)→ `MonitorFromWindow`;无前台/焦点即 QT → 光标 `MonitorFromPoint`;几何公式与 init 同源(全宽 × `quick_terminal_height()`%,TLS 在 QT 线程种子,quickterm.rs:325)。
- `show()`(679-745):重算矩形与 `GetWindowRect` 比较,**不同才动**(同屏重呼等价旧 NOMOVE|NOSIZE 零额外重绘);`SetWindowPos` 落新位(保 TOPMOST)→ 跨分辨率触发 `retarget_qt_surface`(660-676,重建 surface/Renderer + `resize_terminal` + `force_full`);查询失败保守退回旧原地路径,QT 不会丢。
- 备注:用户手拖的自定义位置每次呼出被重置——quake 语义的设计使然(与审计修复方向一致),非回归。测试 `show_repositions_to_focused_monitor_geometry`(生产同尺断言)在 182 绿中。

## F12-07|更新链路无镜像回退 → **闭合(实现质量良好;信任强度与官方同源,如实申报)**

- 声明清洗:`configured_mirrors`(update.rs:78-87,`MICA_UPDATE_MIRRORS`;非 https/无 host/userinfo 声明直接忽略);候选序 `candidate_urls`(90-96)**官方永远第一**。
- 允许清单扩展强度(任务问询):`https_url_host`(mica-core/src/update.rs:181-192)对镜像声明与改写 URL 同强度——https 强制、拒绝反斜杠/空 host/**userinfo**;`mirror_host_allowed`(update.rs:98-107)host 全等(大小写不敏感),后缀伪装(`ghfast.top.evil.com`)/明文 http 全拒,测试逐项锁定。**逐跳复验未放松**:`split_allowed_url`(update.rs:1211+)扩为官方 ∪ 显式声明,重定向每跳经 `resolve_redirect`(1235)复验,未声明域一律拒绝。
- 回退覆盖:检查(sums 前的 releases 正文)、sums、MSI 三处全部走官方→镜像(`get_bytes_with_fallback` 99-125;MSI 逐源流式重试、每次截断重写 `.part`,291-335);命中非官方源与全败聚合报错均有日志。
- **如实申报的信任强度**:镜像命中时 sums 与 MSI 同出自镜像——完整性 = TLS + sha256 配对自洽,**不高于官方源**(F12-02 的同源弱点对镜像同样成立)。因镜像由用户显式声明(等于用户对该域背书),可接受;建议后续把 sums 固定走官方源或接入签名验签(与 F12-02 合流)。
- 环境变量而非 settings 键(`update-mirror` 属 mica-core 配置面/F3 域):取舍已写入代码注释与 fix 日志,无欺瞒;遗留动作是 F3 归口后迁正式配置键。

## F12-09|--window 目标互斥 → **闭合**

`cli.rs:174-190`:focus 下 `--window` 先查 `target_set`(重复目标报"只能指定一个目标")再置位并赋 `window_id`;`new-tab`/`list` 的 `--window` 走 else 分支维持现状。测试 `focus_window_participates_in_target_mutex` 覆盖 5 组非法组合(含双 `--window`、`--qt/--tab` 双向次序)+ new-tab/list 不受影响。解析契约与既有四处(--pane/--tab/--qt/--target)一致,消费侧不再出现静默双目标合并。

---

## 回归检查(F12 块)

1. **[新回归] NO_TRAY 守护进程泄漏**:见 F12-01——`mux_tray.rs:221-223` 只等事件不再观察服务停机,零 pane 30s 自动退出失效,无窗守护永久滞留。这是本次自审发现的**唯一行为回归**,建议单独修复(几行:`WaitForMultipleObjects` 或轮询循环)。
2. **EXITING 门无涉**:F12 块不触退出门;更新排空用的是独立进程枚举,不与 F9 门交互。
3. **QT show() 重定位**:单显示器/几何未变时与旧行为逐字节等价(comparison-gated);焦点判定失败保守回退旧行为。
4. **update.rs 无杀进程面**:全块无 `TerminateProcess`,误伤上限 = 对同映像进程投 WM_CLOSE + 有界等待(见 F12-01 映像双校验分析)。
5. **`+update` CLI 流**:AssumeYes 直装、stdin 三选一、Dismiss/Cancel 清理目录——取消路径不再遗留 MSI(旧 F12-05 面之一)。
6. **sweep 并发面**:两实例同跑时一方的启动清扫可删另一方在途 `.part`(std `File::create` 含 FILE_SHARE_DELETE)→ 在途下载失败,无害自愈;不计缺陷。

## 门禁

- `cargo test -p mica-app --lib`:**182 passed, 0 failed, 1 ignored**(exit 0,本机实跑;含 F12 块 11 个新回归测试)
- `cargo clippy -p mica-app --all-targets -- -D warnings`:**exit 0,零告警**(本机实跑)

## 未接线项(与 F9 selfreview 共用一份精确清单)

本块涉及的 F10 移交点(QT bracketed paste 协同)**已接线**:quickterm.rs:1329-1339 bracketed 包裹经 `clipboard::normalize_paste`(消毒 + CRLF 归一,实测断言 writeq 字节 `\x1b[200~a\r\nb\x1b[201~`)。app.rs/mux_bridge/window_ipc 的标题覆写点与粘贴直连点仍欠账,精确清单见 `f9_selfreview.md` 末节(app.rs:1966、mux_bridge.rs:949/1114、window_ipc.rs:826、app.rs:960/1591)。

## 汇总

| ID | 结论 | 一句话 |
|---|---|---|
| F12-01 | 大部分闭合 | 四通道 + 20s 有界等待 + fail-closed + 0/3010 门落地;但 NO_TRAY 分支引入"守护进程永不清退"新回归,另有排空单次枚举等窄残留 |
| F12-03 | 闭合 | tag↔Cargo 版本硬守门在 Build 之前,整类死循环事故源头消灭 |
| F12-04 | 闭合 | 忽略此版本经确认框"否"与 CLI `s` 双路径闭环;程序化入口有意未接(已注释) |
| F12-05 | 闭合 | 启动清扫(策略门之前)+ 取消/忽略就地回收 + 新版首启收敛安装残留 |
| F12-06 | 闭合 | 呼出按焦点/光标显示器重算,几何不变零开销,失败保守回退 |
| F12-07 | 闭合 | 显式声明镜像 + 同强度逐跳复验;信任强度与官方同源(镜像可配对伪造 sums,依赖用户声明背书,建议后续接签名) |
| F12-09 | 闭合 | focus 下 --window 并入目标互斥,5 组非法组合 + 现状保持均锁定 |
