# F9 窗口生命周期——阶段一发现独立交叉核验

- 核验人:全新上下文独立核验,不采信阶段一结论,逐条按"待证伪假设"回查源码
- 核验对象:`C:\Project folder\项目\mica` @ dev/4076bd6(当前工作树,只读)
- 方法:逐文件 Read(orphan.rs/lifecycle.rs/crash.rs/window.rs/window_registry.rs 全读;app.rs/ipc.rs/ipc.rs 相关段/quickterm.rs/tabs.rs/events.rs/lib.rs/main.rs/mux_bridge.rs 定位读)+ 全仓 grep(spawn 调用点、reaper 等待、process::exit、panic 面)
- 打分:100=实锤可达必现;75=特定条件可触发;50=理论风险/不可达/卫生项;25/0=误报

---

## F9-01｜75｜成立(特定条件可触发):退出序确实不等待 pty-reaper 排空、clear_for 无差别抹记录,两条 FIFO 互不感知;但触发依赖 reaper 积压未在退出窗口内排完

### 核验证据(全部亲自回查)

1. **退出序骨架属实**。`app/window.rs:844-852`:`wait_all_windows_closed()` → `quickterm::shutdown_dedicated()` → `orphan::clear_sessions_for_exit()` → eprintln → run() 返回;`main.rs:9` `std::process::exit(mica_app::handle_cli())`。退出链上**无任何** reaper 等待:全仓 grep `REAPER_IN_FLIGHT`/`reaper_stats`,生产代码唯一的消费点是 `window.rs:1190-1195` 的 step6 **打印统计**;`reaper_stats().2 == 0` 轮询只存在于 `pty_bridge/tests.rs:1185`(测试)。
2. **两条独立 FIFO 属实**。pty-reaper:`lifecycle.rs:50-75`(sync_channel 容量 16、单线程、任务即 `drop(task.session)`=ClosePseudoConsole);orphan-worker:`orphan.rs:799-842`(独立 channel)。`clear_sessions_for_exit`(`orphan.rs:905-911`)只向 orphan-worker 发 `Flush` 并 `recv_timeout(2s)`,与 reaper 零交互。`ClosePseudoConsole` 阻塞面为模块自述(`lifecycle.rs:6-8`:"等 conhost IO 排空,管道半死时陷内核")。
3. **clear_for 无差别抹记录属实**。`orphan.rs:727-731`:`all.retain(|r| r.mica_pid != mica_pid)`,Running/Closing 一律清。这直接丢弃了模块自我声明的安全网(`lifecycle.rs:17-18`、`orphan.rs:15-17`:"降级 forget 的记录留 Closing 态,下次启动按登记宿主身份清残留";`orphan.rs:1145-1176` 两个测试锁定"child 已死→按身份清宿主"的恢复路径——说明项目自身把"shell 已死、宿主仍驻留"当作需要清理的真实状态)。
4. **唤醒时序对主线程有利(竞态成立)**。WM_DESTROY 处理器(`app.rs:2321-2334`)顺序为 `unregister → window_destroyed()(归零即 notify_all,app.rs:375-383)→ PostQuitMessage`;即主线程在末窗线程**尚未开始** step5 `close_terminal` 循环(window.rs:1157-1166)时就被唤醒。末窗线程随后的 `mark_session_closing_async`/`reap_session_with_pid` 与主线程的 Flush→clear_for 并发:Flush 之后入队的 MarkClosing 在 clear_for 后执行是 no-op,记录无论先后都被 clear_for 抹掉。QT 侧同样:`shutdown_dedicated`(`quickterm.rs:385-396`)join 的只是"QT 线程把会话 enqueue 完"(WM_DESTROY→forget_state→close_terminal,quickterm.rs:917-925、479-513),join 返回时 Drop 仍在 reaper 手里。
5. **所有入队路径都先 kill_child**(`lifecycle.rs:433` close_terminal、`:333` 重启;`pty.rs:415-420` = TerminateProcess 直杀 shell)——因此风险面精确收敛为"**宿主未经 ClosePseudoConsole**"。宿主在此状态下是否驻留,项目自身的降级 forget 设计(上述第 3 点)与历史实测(orphan.rs:3-6 "管道断裂后 busy-loop 实测每个烧满一核")均按"驻留"处理。

### 触发条件与边界(未升级到 100 的原因)

竞态窗口 = 主线程"唤醒 → QT join → Flush(≤2s)→ clear_for → process::exit"(约 5-50ms)与 reaper 排空 N×ClosePseudoConsole(健康时每个约 ms 级,劣化时秒级)的赛跑。单标签健康退出大概率 reaper 先完成(无实害);多标签退出、或任一 conhost 处于文档所述的陷内核态时,退出先到——宿主驻留 + 记录已抹 = 下次启动 sweep 读不到身份三元组(`plan_sweep` 对空记录集零动作),即原始"每孤儿烧一核"故障的复活。**机制 100% 实证,但非确定性必现,判 75。**

---

## F9-02｜75｜成立(门控缺失 100% 实证;最重的"shell+conhost 双孤儿"形态需窄窗口,且 mux/detach 两翼的阶段一描述需修正)

### 核验证据

1. **无门控属实**。`window.rs:841-852` 退出尾无任何 EXITING 类标志;`spawn_controlled_window`(window.rs:1203-1238)无条件起 `mica-window` 线程走完整 `bootstrap_window`;`spawn_window_impl`(window.rs:929-972)同型;`window_ipc.rs:169-171` dispatch `new-window` 直接转发;`ipc.rs:115-130` `accept_loop` 无限循环、无停服标志、无重建。
2. **bootstrap 内顺序削弱了最重后果的可达性(阶段一未指出)**。`bootstrap_window` 顺序为 `window_created()`(window.rs:606,**计数 +1**)→ GPU 初始化(608)→ `INITIAL_REQUEST` → `start_tab_with_options` → 真 `PtySession::spawn`(tabs.rs:971)。即 **PTY spawn 发生在计数 +1 之后**:若新窗线程在旧窗计数归零前已过 `window_created`,`wait_all_windows_closed`(app.rs:391-399)根本不会放行,进程无法在其 bootstrap 中途退出。真正危险交错只有一种:计数归零瞬间新窗线程尚未执行 `window_created` → 主线程离开 park 并锁定退出 → 新窗线程随后"幽灵 +1"(无人消费)→ 仅当主线程尾段(含 QT join 延时)长于"GPU init + PTY spawn"时,才出现"PTY 已 spawn 后被 process::exit 击杀"的 shell+conhost 双孤儿 + 记录被 clear_for 抹掉形态;否则线程死于 PTY spawn 之前,后果仅为请求丢失(客户端 Timeout/Disconnected,`lib.rs:294-296` 文案确认)+ 半启动窗口随进程消失。
3. **两翼修正(阶段一结论部分失真)**:
   - mux 副窗:mux-backed pane 的 session 是 `PtySession::detached()`(`mux_bridge.rs:280`),PTY 归 mica-mux daemon 所有——**不存在**本地 shell+conhost 孤儿形态;
   - detach 新窗:`drop_at.is_some()` 时整个首标签块被跳过(window.rs:618),bootstrap 期不 spawn 任何 PTY。
   - 因此"shell+conhost 双孤儿"仅限**非 mux 的 IPC `new-window`**(携 INITIAL_REQUEST 走本地 PTY)+ QT 开启以拉长主线程尾段的窄竞态。

### 结论

"退出序对在途新窗无门控"这一事实无条件成立(半启动窗口线程被杀、请求永失、幽灵计数均可常规触发);最重孤儿形态需多条件窄窗口。判 75。

---

## F9-03｜75｜机制全链实证;触发条件 = 任一后台线程 panic(当前代码在关键后台循环内未找到可证实的具体 panic 点)

### 核验证据

1. **hook 无线程区分属实**。`crash.rs:115-169`:任意线程 panic → 先写 `.txt`/`.dmp`(137-138)→ 若 `MICA_CRASH_NOPROMPT!=1`(156-158)在**当前线程**弹 `MessageBoxW(None, "Mica 崩溃了:...")`(160-168)并停在模态循环。模块自述(`crash.rs:3`"GUI 线程弹 MessageBoxW 指路径")与实现漂移——实现不区分线程。`install()` 在 `lib.rs:31` handle_cli 开头,进程级生效。
2. **ipc-server 冻结→永久死亡属实(一处细节修正)**。单实例管道 `instances=1`(`ipc.rs:80`);`serve()` 仅在 `window.rs:785` 调用一次;`accept_loop`(ipc.rs:115-130)无限循环、无 catch_unwind、无重建、无停服。ipc-server 线程 panic 时:模态框期间单实例被占,新客户端 `WaitNamedPipeW` 超时 → `send_request` 返回 Busy(ipc.rs:314-316);用户点 OK 后 unwind → 线程死亡。**细节修正**:spawn 闭包按值持有裸 `HANDLE`(无 RAII、unwind 不关),管道内核对象随进程存活——因此余生报 **Busy/超时** 而非阶段一所称"NoInstance";后果等价(IPC 对进程剩余寿命不可用)。event-server 同型(`event_pipe.rs:82-101` 无限 accept_loop);reaper(orphan-worker、每 pane forwarder/writer)同类暴露:reaper 线程若 panic,点 OK 后线程死亡 → 通道断开 → 之后一切 close_terminal 永久降级 forget 且 DEGRADED 永不恢复(spawn_capacity_ok 恒 false,`lifecycle.rs:89-103、181-183`)。
3. **文案与事实相反属实**:进程存活(GUI 正常)却弹"Mica 崩溃了"。
4. **放大器(阶段一未提及)**:若 panic 发生在 orphan-worker 持有跨进程命名互斥体 `Local\mica-pty-sessions` 期间(`orphan.rs:683-693` modify 事务内),模态等待期间**其他 mica 实例**的注册表事务全部锁超时跳过(5s/10s,`orphan.rs:547-565、686、750`)。
5. **触发条件现状(未升级到 100 / 未降到 50 的权衡)**:逐一排查了 ipc.rs(read/decode/encode/bounded_write/watchdog 均错误路径安全)、events.rs(全 poison-safe 锁 + try_send)、pty_bridge.rs(全 `unwrap_or_else(|e| e.into_inner())`)、orphan.rs(锁全部 poison-safe):**当前关键后台循环内无可证实的具体 panic 点**。现存的 `.expect` 都在线程 spawn 处(app.rs:619、tabs.rs:993、lifecycle.rs:390、pty_bridge.rs:293、mux_bridge.rs:249),且发生在 UI 线程(走 wndproc extern "system" 边界 abort,与本案不同型)。故触发需一个尚不存在的后台回归(或第三方 portable-pty 在 reaper 线程 Drop 内 panic)——机制面(模态冻结 + 单例永死 + 文案误导)已 100% 实证,判 75。

---

## F9-04｜50｜机制部分成立(串行前提确已失效、max_by_key 猜测确会错配);标题级后果"误杀另一实例存活会话的 conhost"被证伪——差分过滤 parent==mica_pid,跨实例永不错配

### 核验证据

1. **失效前提注释属实**。`orphan.rs:529-531` 原文:"并发 spawn 理论上可能差分出多个新宿主:取创建时间最新的(本会话的宿主最后创建)。当前所有 spawn 都在 UI 线程串行,这里是双保险。"——B2 多窗后 spawn 实际分布:各窗线程(tabs.rs:970-976)、QT 专属线程(quickterm.rs:201-215)、重启路径(lifecycle.rs:350-371),`before_spawn` 是无锁快照、`PtySession::spawn` 无全局串行锁:**单实例内并发 spawn 真实可能**。
2. **错配机制属实(限单实例内)**。`host_identity`(orphan.rs:516-535):after−before ∧ `r.parent == mica_pid`(523 行)∧ 宿主名 → 多候选时 `max_by_key(创建时间)`(531-534)。同一实例内 W1 与 QT 近同时 spawn:两份 before 快照都早于两个宿主诞生 → 两份差分都看到两个新宿主 → **都取同一个"最新"宿主**,另一真实宿主零记录(且差分实际在 orphan-worker 迟后执行,after 快照更晚,进一步保证看到全部新宿主)。
3. **标题后果被证伪**。差分过滤 `parent == mica_pid`:实例 A 永远只能差分出**自己的**孩子,B 实例的宿主对 A 不可见;注册表记录带 owner pid,sweep 只动"owner 已死"的记录。阶段一所谓"A 的记录可指向 B 实例仍在运行会话的宿主"(named-pipe 注册表事务交错场景)无实现机制支撑——track 按 child_pid 去重(orphan.rs:698-703),child pid 全机唯一,跨实例不存在记录顶替。单实例内错配的"误杀"形态:被错指的宿主与真实宿主同属**同一个已死实例**,sweep 击杀前者时其会话同样已死,**无任何存活会话被误杀**。
4. **真实后果(=阶段一的后果 B,成立但双重条件)**:被顶替的真实宿主零记录 → 该实例被 taskkill 强杀后,该宿主成永久无记录孤儿(原始 busy-loop 故障类);触发需 (a) 两个 spawn 的 before→宿主诞生窗口(毫秒级)重叠,(b) 其后该实例被强杀。

### 结论

机制真实(注释漂移 + 猜测式兜底 + 漏清形态),但阶段一的 Required 级标题(跨实例误杀活会话)不成立,残余危害为双重条件下的资源泄漏(孤儿宿主烧一核)。判 50(修注释 + 多候选放弃推断仍是应做的卫生加固)。

---

## 汇总表

| ID | 阶段一级别 | 核验得分 | 核验结论 | 与阶段一的差异 |
|---|---|---|---|---|
| F9-01 | Required | **75** | 成立:退出序不等 reaper、clear_for 无差别抹记录、两条 FIFO 独立,全部实证;触发依赖 reaper 未在退出窗口内排空(多标签/劣化 ClosePseudoConsole 时现实可达) | 无实质差异;补充:所有入队路径先 kill_child,风险面精确为"宿主未经 ClosePseudoConsole",项目自身降级 forget 设计印证宿主驻留前提 |
| F9-02 | Required | **75** | 成立:退出序无门控 100% 实证(半启动窗线程被杀/请求永失/幽灵计数可常规触发);最重"shell+conhost 双孤儿"需 QT 开启 + 毫秒级交错 | 修正:mux 副窗(detached session)与 detach 新窗(drop_at 跳过首标签块)不产生本地 PTY 孤儿;PTY spawn 在计数 +1 之后,大幅压缩最重形态窗口 |
| F9-03 | Required | **75** | 机制全链实证:hook 无线程区分、后台线程模态冻结、ipc-server/reaper/event-server 无重建永死、文案与事实相反、跨进程注册表互斥体放大器 | 修正:ipc-server 线程死亡后裸 HANDLE 不关,余生客户端报 Busy/超时而非"NoInstance";当前关键后台循环内未找到可证实的具体 panic 点,触发需未知后台回归 |
| F9-04 | Required | **50** | 部分成立:串行前提注释确已失效、并发 spawn 真实可能、max_by_key 错配机制属实;但跨实例误杀被 parent==mica_pid 过滤证伪,残余危害=单实例漏清(强杀后孤儿宿主烧一核),双重条件 | 标题级后果(误杀他实例活会话)不成立;降级 50,修复建议(串行锁/多候选放弃推断/修注释)仍然有效 |

**统计:4 条核验完毕;≥75 分 3 条(F9-01、F9-02、F9-03);降级 1 条(F9-04 → 50)。0 条误报(25/0),0 条维持 100。**
