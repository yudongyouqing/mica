# F9 窗口生命周期/多窗/孤儿窗/崩溃处理 修复日志

- 修复人:F9 代理(fix/audit-2026-12 工作树)
- 依据:`audit_reports/f9.md` + `audit_reports/f9_verify.md`(核验修正:F9-02 后果收窄、F9-03 线程死亡裸 HANDLE 细节)
- 修复范围:≥75 分 3 条(F9-01/F9-02/F9-03)+ F10 协同(bracketed paste 旁路包裹点);F9-04(50 分)按分工不修
- 允许文件纪律:只改 `app.rs / window.rs / orphan.rs / crash.rs / window_ipc.rs / tests/window_lifecycle.rs(+ 各文件内联测试)`;未触碰 tabs/overlay/palette/input/clipboard/quickterm/update/transfer/config/mux_*/cli/pty_bridge/event_pipe/events/render/mux_bridge/ipc.rs/frame.rs/docs(clipboard.rs 的 `sanitize_paste_payload` 是 F10 代理已落地的 pub 函数,本块只调用、未修改)

---

## F9-01(75)|退出序先清孤儿注册表且不等 pty-reaper 排空

**修复摘要**
1. `orphan::clear_sessions_for_exit` 重造(`crates/mica-app/src/app/orphan.rs`):
   - ① 限时排空 orphan-worker(`flush_orphan_worker`,2s)——在途 Track/MarkClosing 落盘;
   - ② **限时等待 pty-reaper 排空**(`reaper_drained_within`,预算 2s,轮询 `lifecycle::reaper_stats().2 == 0`)——给在途 `ClosePseudoConsole` 完成的机会,不再让 `process::exit` 直接杀死 reaper 线程;返回 true 另要求**全程零降级 forget**(`reaper_stats().1 == 0`:降级 forget 的宿主驻留,记录必须留待下次 sweep);
   - ③ 再次排空 orphan-worker——reaper 完成触发的确认移除(`remove_closed_session_async`)走 orphan FIFO,落盘才算账清;
   - ④ 清账改走 `Registry::clear_for_exit(pid, reaper_confirmed)`:**只清已确认的 Closing**;Running(关闭从未发起,会话可能仍活——如退出尾段被放弃的半启动窗)与未确认 Closing(排空超时/降级 forget)**一律保留**,留给下次启动 sweep 按身份三元组核实处置。旧退出序 `clear_for` 无差别抹掉全部记录,正是模块文档自述的"宿主驻留 + 无记录 = 永久不可清理孤儿(每孤儿烧一核)"的复活路径。
   - 加固:`write_unlocked` 的 `MoveFileExW` 原子替换失败改为有界重试(3×50ms)+ 失败日志——静默丢写会让确认移除/关闭标记落空,记录与真实状态脱节。
2. `run()` 尾部确权(`crates/mica-app/src/app/window.rs`):新增 `BOOTSTRAPS_IN_FLIGHT` 原子计数 + RAII `BootstrapGuard`(窗口线程启动 +1,`bootstrap_window` 返回 -1,panic 安全);`wait_all_windows_closed()` 返回后限时等待 bootstrap 归零(2s)——主线程在计数归零(WM_DESTROY)即被唤醒,此刻末窗线程 step5(逐 pane `close_terminal` 入队)尚未开始,审计指出的并发窗口由此收口。超时则确认放弃(进程即将退出)。

**测试**
- `orphan::tests::clear_for_exit_keeps_unconfirmed_records`(单元,幂等重试抗跨进程锁竞争):排空失败保留全部记录;排空成功仅清已确认 Closing,Running 与他进程记录不动。
- `orphan::tests::reaper_drained_returns_quickly_when_idle`(单元,持 `global_test_guard` 串行闸,与既有 condvar 测试同款跳过模式):无在途/无降级时排空判定立即返回。
- `exit_leaves_no_running_session_records_for_own_pid`(集成,`tests/window_lifecycle.rs`):真实例 `--multi` 启动 → 关最后窗 → 进程退出后断言本 pid 名下注册表**无 Running 残留**(Closing 残留合法,≤1)。

---

## F9-02(75)|退出序对在途新窗无门控

**修复摘要**
1. 进程级退出门(`crates/mica-app/src/app.rs`):`PROCESS_EXITING: AtomicBool` + `set_process_exiting()/is_process_exiting()`;`run()` 尾部 `wait_all_windows_closed()` 返回(计数归零,进程确定退出)即置位。放在计数归零**之后**是刻意的:主窗先关、副窗仍活是合法存活态,不能提前关门。
2. 三道入口拒绝(`crates/mica-app/src/app/window.rs`、`window_ipc.rs`):
   - `spawn_controlled_window` 入口置位即回 `IpcError::Busy`(先于 mux 槽申请与线程 spawn);
   - `spawn_window_impl` 入口置位即拒(detach 早退时 tx 随参数释放,源窗 DETACHING 挂起项自然 Disconnected 被 `finish_detach` 清理);
   - `dispatch_impl` 的 `new-window` 分支**提前**拒绝(不进 ready_windows 等待);与 `spawn_controlled_window` 入口构成双保险。
3. 退出序列尾部复查(`window.rs` run() 尾):`wait_bootstrap_done`(2s)→ 复查 `window_count()` > 0(在途 bootstrap 完成带来的"幽灵 +1")→ `wait_all_windows_closed_timeout`(新增,1s,条件变量限时版)→ 仍存活则打日志确认放弃;放弃窗口的会话记录按 Running 保留(F9-01),下次启动 sweep 按 owner 已死核实后连 shell 带宿主清理。

**测试**
- `window::tests::controlled_window_spawn_is_rejected_once_process_is_exiting`(单元):门置位后 `spawn_controlled_window` 当场回 busy,不起线程。
- `window_ipc::tests::new_window_is_rejected_once_process_is_exiting`(单元):`dispatch_impl("new-window")` 提前拒绝回 busy,不进 ready_windows 等待。
- 两个用例共用 `app::exit_gate_test_lock()`(cfg(test) 进程级串行闸)——退出门是进程级全局,并行置位/复位会互踩。
- `window::tests::bootstrap_done_wait_returns_immediately_when_nothing_in_flight`(单元):零在途时确权等待不空等;BootstrapGuard RAII 进入/归还计数。

---

## F9-03(75)|panic hook 无线程区分 + 关键单例服务死亡

**修复摘要**
1. 线程区分(`crates/mica-app/src/app/crash.rs`):进程级 `UI_THREADS: LazyLock<Mutex<HashSet<ThreadId>>>`;`register_ui_thread()` 在 `app::run()` 主线程与各窗口线程(`spawn_window_impl` / `spawn_controlled_window` 闭包首句)登记。ThreadId 全程唯一不复用,线程结束无需注销(残留上界 = 进程生命期窗口线程数)。QT 专属线程未登记(quickterm.rs 归 F12 代理)——其 panic 按"后台非致命"处理,正是期望行为。
2. hook 分流:UI 线程 panic 保持现有模态 + minidump(文案改为与事实一致的"Mica 遇到致命错误,即将退出");**后台线程 panic = 子组件故障,应用继续运行**——只写 .txt 档案 + stderr,不弹模态、不写 minidump。模态框在后台线程会冻结该线程(ipc-server 冻结期单实例管道被占、orphan-worker 冻结期跨进程注册表互斥体被持有),且"Mica 崩溃了"的文案与"进程实际存活"相反;minidump 是致命崩溃档案,单线程可恢复故障不写,避免噪音掩盖真正的 UI 崩溃。
3. IPC 服务保活(`crates/mica-app/src/app/window_ipc.rs`):`dispatch` 包 `catch_unwind`(独立成 `guard_dispatch_panic` 便于注入单测)——请求处理 panic 降级为 `Transport` 错误响应,**ipc-server 线程不再被请求处理路径的 panic 击穿**(accept_loop 单例无重建,线程死亡 = IPC 对进程余生 Busy/超时)。panic 档案仍由 hook 落盘(后台线程非模态,不再有冻结放大器)。

**边界说明(诚实记录)**
- `ipc-server accept_loop` 本体的 catch_unwind/重建需改 `crates/mica-app/src/app/ipc.rs`——**不在本块允许文件清单内**,未实施。已落地的是:hook 非模态化(消除"模态冻结 → 单例停摆"放大器)+ 请求处理路径的 panic 护栏(最常见的 panic 源)。accept_loop 循环体自身的 panic 仍会终止 IPC 服务(裸 HANDLE 不关,余生 Busy,与核验报告描述一致),建议后续归 ipc.rs 属主补 catch_unwind 重建。
- reaper / orphan-worker 循环体的 catch_unwind 同理分属 lifecycle.rs(本块允许,未加——其 panic 面在第三方 portable-pty Drop 内,且降级 forget+DEGRADED 语义已自愈)与 orphan-worker(lifecycle.rs 同文件族);本轮优先修 hook 误导与冻结,循环体重建留待有真实回归佐证时再做。

**测试**
- `crash::tests::unregistered_thread_is_background` / `registered_thread_is_ui`(单元,进程级登记表用测试串行闸):登记判定语义 + 登记不泄漏到其他线程。
- `window_ipc::tests::dispatch_panic_degrades_to_error_response_instead_of_killing_server`(单元):注入 panic → 错误响应(id 保留),正常闭包原样通过。

---

## F10 协同|bracketed paste 旁路包裹点(window_ipc.rs:776)

**修复摘要**:`send-text` 的 bracketed paste 包裹点抽成纯函数 `send_text_payload(bracketed, text)`(`crates/mica-app/src/app/window_ipc.rs`),粘贴态先经 F10 代理的 `crate::app::clipboard::sanitize_paste_payload` 消毒再包裹——载荷内嵌 `ESC[201~` 的 ESC 被剥除,shell 粘贴保护不被提前终结,其后 `\r\n` 引导的命令无法借"粘贴"注入执行(失去 ESC 的 "[201~" 为惰性字面);**非粘贴态(send --literal)保持逐字节直通**,显式发送转义序列是合法用法。

**测试**:`window_ipc::tests::bracketed_send_text_payload_is_sanitized_before_wrapping`(包裹线保留、内嵌 ESC 剥除、只剩首尾两个 ESC)、`literal_send_text_payload_passes_through_untouched`(literal 直通、空文本)。

---

## 未修条目

- **F9-04(50 分)**:按任务分工不修(orphan.rs:529-531 的失效注释与差分多候选放弃推断仍建议后续卫生加固——host_identity 代码本轮未触碰)。

## 环境注记

- 本机已红(与本次改动无关,见 memory 本机红清单):window_lifecycle 拖拽类用例环境性红。本轮全量 `--test window_lifecycle` 实跑 13/14 绿,唯一失败 `configured_command_reaches_tabs_splits_windows_and_quick_terminal` 在**并发另一个 cargo 测试套件同时跑**时因 `new-window` 3s 应答预算超时;单独重跑即绿(5.00s),判定为负载性,非回归。
- 单元测试 `clear_for_exit_keeps_unconfirmed_records` 的注册表事务走全机共享命名互斥体(`Local\mica-pty-sessions`,与用户真实 Mica 实例共享),并行负载下单次操作可能锁超时被跳过——事务幂等,测试以有界重试驱动到期望态收敛(15s 级预算),实测稳定。

## 质量门

- 改动文件逐文件 rustfmt:✅(app.rs / window.rs / orphan.rs / crash.rs / window_ipc.rs / tests/window_lifecycle.rs)
- `cargo clippy -p mica-app --all-targets -- -D warnings`:✅ **exit 0 全绿**(注:会话中途曾因并行代理在途的 `crates/mica-mux/src/{auth.rs,orphan.rs,server.rs}` 6 条告警整体红,该代理自清后复跑转绿;mica-app 自身全程 0 警告)
- `cargo test -p mica-app --lib`:✅ **182 passed, 0 failed, 1 ignored**
- `cargo test -p mica-app --test window_lifecycle -- --skip drag`:✅ **12 passed, 0 failed, 1 ignored**(--skip drag = 本机已知环境性红用例,见环境注记;并发负载下曾出现 1 例 `new-window` 3s 预算超时,单独重跑绿,判定负载性非回归)
