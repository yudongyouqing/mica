# F9 窗口生命周期 修复自审(self-review)

- 审查人:F9 自审代理(独立回查,不采信 fix 日志结论,逐条按"待证伪假设"读当前工作树)
- 审查对象:`fix/audit-2026-12` 工作树(vs HEAD 4076bd6),范围 = F9-01/02/03 共 3 条 + F10 移交接线点确认
- 输入:`audit_reports/f9.md`、`f9_verify.md`、`f9_fix.md`
- 结论分级:闭合 / 部分闭合 / 未闭合

---

## F9-01|退出序先清孤儿注册表且不等 pty-reaper 排空 → **部分闭合(主链闭合,残留毫秒级竞态)**

### 修复实况(逐点核对当前代码)

1. `Registry::clear_for_exit(pid, reaper_confirmed)`(`crates/mica-app/src/app/orphan.rs:761-798`):只清**已确认的 Closing**;Running 与未确认 Closing 一律保留——旧 `clear_for`(`orphan.rs:727-731`,无差别 retain 掉)已被本条路径完全替换;全仓 grep 确认生产代码再无 `clear_for(` 调用残留于退出序。
2. 退出序重造 `clear_sessions_for_exit`(`orphan.rs:1000-1006`):flush orphan-worker(2s)→ `reaper_drained_within`(2s,轮询 `lifecycle::reaper_stats().2 == 0`,`orphan.rs:979-998`)→ 再 flush(2s)→ `clear_for_exit`。`reaper_stats()` 元组语义核对(`lifecycle.rs:403-410`):`.1` = REAPED_FALLBACK_FORGET(降级 forget)、`.2` = REAPER_IN_FLIGHT——fix 引用的下标正确。
3. 两条 FIFO 无循环依赖:`reaper` Drop 完成后 `remove_closed_session_async`(`lifecycle.rs:68`)是**发后即忘**入队,orphan-worker 从不反向等待 reaper;所有等待都有界(2+2+2s)。**无死锁/循环依赖风险。**
4. run() 尾部顺序(`window.rs:845-875`):`wait_all_windows_closed` → `set_process_exiting(true)` → `wait_bootstrap_done(2s)` → 幽灵窗复查 → `shutdown_dedicated` → `clear_sessions_for_exit` → eprintln。QT 会话入队(join 于 shutdown_dedicated)先于第一次 flush,QT 侧在途登记同样被排空——F9-01 的 QT 面一并闭合。
5. `write_unlocked` 原子替换失败有界重试 3×50ms + 失败日志(`orphan.rs:639-688`)。

### 闭合判定

- **已闭合的主面**(原触发链的两条腿都被斩断):(a) reaper 未排空就退 → 现在限时等 2s,等不完则**保留** Closing 记录(宿主驻留 + 有身份 → 下次 sweep 可清,"永久无记录孤儿"消失);(b) 从未发起关闭的会话(Running,含退出尾段被放弃的半启动窗)→ **无条件保留**,清掉反而丢凭据的旧病根除。
- **残留竞态(未 100% 闭合)**:`close_terminal` 顺序为 kill_child → `mark_session_closing_async` → `reap_session_with_pid`(`lifecycle.rs:421-459`)。主线程 `reaper_drained_within` 的"轮询看到 in-flight==0"与末窗线程"step5 入队 reap"之间**无屏障**:若末窗线程在主线程最后一次轮询之后、`clear_for_exit` 完成之前才入队 reap,且记录此前已被标记 Closing 并在 `clear_for_exit(confirmed=true)` 中被当作"已确认"清除,随后 `process::exit` 杀死 reaper → 宿主驻留 + 无记录,原病复活的毫秒级窗口仍在。**触发要求三重巧合**(mark 与 enqueue 跨越主线程 poll→clear 的 ~ms 窗口、reaper 未及完成 Drop、exit 紧随),比修复前(无条件抹全部记录)收窄了数量级,但机制上未根除。根治方向:`reap_session_with_pid` / `close_terminal` 在 `is_process_exiting()` 置位后跳过入队、同步保留 Closing 记录;或 `clear_for_exit` 完成后再复查一次 `reaper_stats().2`。
- **保守方向的次生效应**(非缺陷):`reaper_stats().1`(降级 forget)是进程生命周期累计值——会话期内**任何一次**降级都会使退出序 `confirmed=false`,从而保留全部 Closing 记录(含本可清的)。方向安全(多留 → sweep 核实后清),代价是下次启动 sweep 多几条核实,接受。

### 测试核验

- `orphan::tests::clear_for_exit_keeps_unconfirmed_records`(orphan.rs:1421)与 `reaper_drained_returns_quickly_when_idle`:在 `cargo test -p mica-app --lib`(182 passed)中实跑通过。
- 集成 `exit_leaves_no_running_session_records_for_own_pid`(tests/window_lifecycle.rs:1288):**本次自审实跑通过**(真实例 `--multi` 启动 → 关末窗 → 退出后断言本 pid 无 Running 残留,Closing ≤1)——该断言与"Running 保留"策略自洽(正常退出时记录应已被 reaper 确认链移除,清账只是兜底)。

---

## F9-02|退出序对在途新窗/在途 detach 无门控 → **闭合**

### 三入口覆盖(逐点核对)

| 入口 | 当前位置 | 门 |
|---|---|---|
| IPC `new-window` → `spawn_controlled_window` | `window.rs:1280-1287`(先于 mux 槽申请与线程 spawn) | `is_process_exiting()` → `IpcError::Busy` |
| detach / palette 新窗 → `spawn_window_impl` | `window.rs:990-996` | 置位即拒,eprintln |
| IPC dispatch `new-window` 提前拒绝 | `window_ipc.rs:180-186`(不进 ready_windows 等待) | 同上,双保险 |

全仓 spawn 漏斗核对:`spawn_window()`(window.rs:916,palette 入口 input.rs:813)与 detach(window.rs:954 `detach_live_tab`)都汇入 `spawn_window_impl`;mux 副窗走同一对函数(`queue_window_attach` 只是往 `PENDING_ATTACH` 压槽,mux_bridge.rs:69-74,由 `bootstrap_window` 取走)——**在途新窗的进程内创建面全部过门**。`PROCESS_EXITING` 在计数归零**之后**置位(app.rs:425-434,window.rs:851),主窗先关副窗仍活的合法态不受影响。

### detach 在途语义

`spawn_window_impl` 早退时 `(pos, source, tx)` 随参数释放 → 源窗 `DETACHING` 表项的 rx 得 `Disconnected` → `finish_detach`(window.rs:958-969)retain 时移除且**不调 `transfer::send`** → 标签原位保留,不丢不挂。语义正确。

### 幽灵 +1 与放弃窗

run() 尾 `wait_bootstrap_done(2s)`(`window.rs:884-907`,BootstrapGuard RAII)→ `window_count() > 0` 复查 → `wait_all_windows_closed_timeout(1s)`(app.rs:403-423)→ 仍存活则确认放弃。放弃窗(入口检查已过、bootstrap 中途被 exit 击杀)的会话:Track 已入 orphan-worker,退出序 flush 落盘,`clear_for_exit` **保留 Running** → 下次启动 sweep 按 owner 已死 + 身份三元组连 shell 带宿主清——与 F9-01 的保留策略正好咬合,闭环。

### 残余(不扣闭合)

"放弃的幽灵窗"仍会被 `process::exit` 击杀,其 ClosePseudoConsole 未完成——但 Running 记录在册,sweep 可清,不属"不可清理孤儿"。audit 指出的"计数幽灵 +1 无人消费"已被 1s 复查等待显式消费(等待或确认放弃并记日志)。

### 测试核验

`controlled_window_spawn_is_rejected_once_process_is_exiting`(window.rs:1377)、`new_window_is_rejected_once_process_is_exiting`(window_ipc.rs:1105)、`bootstrap_done_wait_returns_immediately_when_nothing_in_flight`:均在 182 绿中;两个退出门用例共用 `exit_gate_test_lock()`(app.rs:440)串行,复位先于断言,无泄漏。

---

## F9-03|panic hook 无线程区分 + 关键单例服务死亡 → **闭合(按修复声明的范围);两处诚实欠账 + 一处文案残留**

### 修复实况

1. UI 登记:`crash.rs:38-60`(`UI_THREADS: LazyLock<Mutex<HashSet<ThreadId>>>`)。登记点核全:`app::run` 主线程(window.rs:709)——**`run_attach_mux` 调 `run()`(window.rs:701-704),mux-attach GUI 主线程同样被登记**;两个窗口线程闭包首句(window.rs:1005、1295)。ThreadId 唯一不复用,不注销的论断成立。
2. hook 分流(`crash.rs:176-206`):txt 档案先行 → **后台线程分支在 `write_minidump` 之前 return**(只 txt + stderr,不弹模态不写 dmp)→ UI 分支保持模态 + dmp,文案改"Mica 遇到致命错误,即将退出"。
3. 任务问询点:**mux-ctrl 后台线程(`mux_bridge::spawn_ctrl_thread`)、QT 专属线程、reaper、orphan-worker、ipc-server 均未登记** → panic 走非模态分支,不再有"模态冻结 ipc-server 单例管道 / 冻结 orphan-worker 跨进程互斥体"放大器。ipc-server 请求处理路径另加 `guard_dispatch_panic`(window_ipc.rs:160-178,`catch_unwind` → `Transport` 错误响应),最常见 panic 源不再击穿线程。

### 未闭合残留(与 fix 日志自述一致,如实确认)

- `ipc-server accept_loop` 循环体自身、event-server(`event_pipe.rs`)、reaper/orphan-worker 循环体仍无 `catch_unwind`(ipc.rs/event_pipe.rs 不在允许文件清单):这些循环体的 panic 仍会终止对应单例服务(ipc-server 死后裸 HANDLE 不关,余生 Busy)。fix 日志已如实申报,属**已声明欠账**而非隐瞒。
- **QT 线程的一个细节**:QT wndproc(`extern "system"`)内的 panic 依旧**必然 abort 全进程**(unwind 跨 ABI 边界,与登记无关)。未登记的效果只是"无模态、无 dmp、仅 txt + stderr"——用户看到进程消失而无弹窗,且 txt 文案"应用继续运行"与随即 abort 的事实相悖。不构成行为回归(旧代码同样 abort,只是多一个误导模态框),但属诊断面小回退:此类崩溃从"有 dmp"变"无 dmp"。
- **文案残留**:副窗线程在 bootstrap 期 panic 也按 UI 分支弹"即将退出"——若主窗存活,进程实际不退出,文案与事实再次相反(同 F9-03 原始投诉的轻度形态,面窄:仅窗口线程 bootstrap panic)。

### 测试核验

`unregistered_thread_is_background` / `registered_thread_is_ui`(crash.rs:263+)、`dispatch_panic_degrades_to_error_response_instead_of_killing_server`(window_ipc.rs:1078)在 182 绿中。

---

## 回归检查(F9 块)

1. **EXITING 门对正常关闭流程的拖延**:门只在计数归零后拒绝新窗请求,正常关窗路径零影响。退出尾新增等待的最坏叠加 = 2s(bootstrap 确权)+ 1s(幽灵复查)+ 2+2+2s(清账排空)= **9s 上限**;正常路径三项全部即时返回(零在途、reaper/worker 排空在 ms 级),实测集成用例 2.61s 全程(含启动)。`write_unlocked` 重试最多再 +150ms。可接受。
2. **crash 分流对 minidump 完整性**:致命(UI)路径 txt+dmp+模态不变;后台只 txt。真实致命崩溃的取证面无损;"后台组件故障"不再产生 dmp 噪音是设计意图。唯一减损面 = QT wndproc abort 型崩溃失去 dmp(见 F9-03 残留)。
3. **`wait_all_windows_closed_timeout` / `wait_bootstrap_done` 忙等实现**:condvar `wait_timeout` + deadline、10ms 轮询,无 spin 风险;poison 均 `unwrap_or_else(|e| e.into_inner())`。
4. **registry 写路径重试**:仅影响写失败场景,事务仍原子,无并发新面。
5. 本块允许文件纪律核对:lib.rs / main.rs / lifecycle.rs / window_registry.rs / transfer.rs / config.rs **零改动**(git diff 为空)——与 fix 日志声明一致。

## 门禁

- `cargo test -p mica-app --lib`:**182 passed, 0 failed, 1 ignored**(exit 0,本机实跑)
- `cargo clippy -p mica-app --all-targets -- -D warnings`:**exit 0,零告警**(本机实跑)
- `cargo test -p mica-app --test window_lifecycle exit_leaves_no_running_session_records_for_own_pid`:**1 passed**(2.61s,实跑;拖拽类本机环境红不在本块改动面)

## F10 移交未接线项精确清单(当前实况)

| 项 | 当前精确位置 | 实况 | 所需一行改动 |
|---|---|---|---|
| F10-07 标题锁定 · OSC 覆写点 | `crates/mica-app/src/app.rs:1966`(`guard[tab_idx].title = shown.clone();`,fix 日志所记 1922 已漂移) | **未接线**——手动改名后下一个 OSC 0/2 立即覆写 | `if !tabs::is_tab_title_pinned(tab_idx) { guard[tab_idx].title = shown.clone(); }` |
| F10-07 · mux 标题覆写点 | `crates/mica-app/src/app/mux_bridge.rs:949` 与 `:1114`(`tab.title = pretty_title(&title);`,fix 日志所记 686 已漂移) | **未接线** | 先由 pane id 取 tab index,再 `if !tabs::is_tab_title_pinned(idx) { tab.title = pretty_title(&title); }` |
| F10-07 · IPC read-text 覆写点 | `crates/mica-app/src/app/window_ipc.rs:826`(read-text 臂,fix 日志所记 786 已漂移) | **未接线** | `if !tabs::is_tab_title_pinned(index) { tab.title = pretty_title(&title); }` |
| F10-03 粘贴拒绝提示 · 直连路径 | `crates/mica-app/src/app.rs:960`(WM_CHAR Ctrl+V 直连)与 `:1591`(右键粘贴),`paste_text_to_tab` 返回值被丢弃 | **未接线**——拒绝只有 input.rs:54 的 eprintln,无 UI 提示(模态重入 abort 本体已在 input.rs 侧根除) | 在 `TABS.with` 外声明 `let mut outcome = input::PasteOutcome::Accepted;`,闭包内赋值;with 块结束后 `if let PasteOutcome::Rejected { .. } = outcome { warn_box(...) }` |

现状核对:pin 守卫目前只在展示侧生效(palette.rs:107、strip.rs:708);覆写点全部裸奔,overlay.rs:278 仅留注释。上述四处即为 F10 代理申报的"接线点移交"全部欠账,至今未接。

---

## 汇总

| ID | 结论 | 一句话 |
|---|---|---|
| F9-01 | 部分闭合 | 双 FIFO 排空 + 只清已确认 Closing 的主链闭合,残留 mark→enqueue 与 poll→clear 的毫秒级竞态(建议 close_terminal 感知退出门根除) |
| F9-02 | 闭合 | 进程级退出门 + 三入口拒绝 + 幽灵复查 + 放弃窗 Running 保留,与 F9-01 咬合;detach 在途语义正确 |
| F9-03 | 闭合(范围内) | hook 分流 + UI 登记 + dispatch panic 护栏落地;accept_loop/event-server 循环体欠账已如实申报;QT wndproc abort 型崩溃失 dmp 为轻微诊断回退 |
