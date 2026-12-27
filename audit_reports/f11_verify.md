# F11 阶段一发现 独立交叉核验报告

核验人：全新上下文独立核验（不采信阶段一结论，逐条按"待证伪假设"回查源码）
核验对象：dev @ 4076bd6 工作树
核验日期：2026-12-27
方法：逐条 Read 对应源码段（app 侧五主责文件全量读 + daemon 侧 server.rs / gui_proto.rs / gui_client.rs 定位读 + tabs/window_ipc/lifecycle/window/input/transfer/app/surface/pty 交叉链路），对每条发现的"机制存在性、触发可达性、后果表述"三个维度独立判定。

打分标准：100=实锤可达必现；75=特定条件可触发；50=理论风险/不可达/卫生项；25/0=误报。

---

## F11-01｜75｜实锤：满载静默丢帧 + 无序号无重同步链路全部成立；触发需"持续洪峰 × app reader 线程停顿 ≥40~160ms"，非日常必现，降 Critical→Required 级触发面

**核验证据（全部亲读确认）：**
- `crates/mica-mux/src/server.rs:40`：`const GUI_TX_CAP: usize = 1024;` ✓
- `server.rs:1209`：`let (tx, rx) = mpsc::sync_channel::<MuxToGui>(GUI_TX_CAP);` ✓（有界 1024 槽）
- `server.rs:602-606`（`broadcast_gui`）与 `621-629`（`route_gui_msg`）：`let _ = gui.tx.try_send(msg)` ——满即静默丢弃，无标记、无告警、无 `gui_attached` 回退 ✓
- 丢弃点覆盖面比报告还广：`server.rs:1253`（create_window Snapshot）、`1294`（Snapshot）、`1300-1301`（**PaneReplay 本身也走 try_send**）同样 `let _ =`。
- 协议无序号：`gui_proto.rs:137-174` `MuxToGui` 枚举全量读——`PaneOutput { pane_id, bytes }` / `PaneReplay { pane_id, bytes }` 均无 seq/offset 字段 ✓
- 无重同步通道：`GuiToMux` 枚举（gui_proto.rs:104-133）仅有 Hello/PaneInput/PaneResize/SpawnPane/ClosePane/SaveLayout/Detach/ClearAttention/TransferPane——**不存在 RequestReplay 类消息** ✓；PaneReplay 注入点仅 `server.rs:1300-1302`（Hello 附着）、`1419-1426`（TransferPane）、`3148/3161`（SSH 隧道重连内部），无一由 GUI 请求触发。
- app 侧无缺口检测：`mux_bridge.rs:635-637` `while let Ok(msg) = c.try_recv()` 线性消费；`679` `t.term.feed(bytes)` 直接喂 ✓
- chunk 尺寸 8KB 假设属实：`crates/mica-core/src/pty.rs:333` `let mut buf = [0u8; 8192];`（ConPTY 读循环），daemon 按 chunk 逐帧 `route_gui_msg`（server.rs:3574-3580）。
- 后果"永久"成立性：丢帧后 app Surface 永久缺该段字节/可能从半个转义序列起错位；resize 不触发重放，仅关窗重附（新 Hello）才恢复。对 GUI 显示面"窗口存活期内不可自愈"表述准确（TUI 全屏重绘可视觉自愈，散点输出/scrollback 缺口永久）。

**触发面修正（较阶段一收窄）**：报告步骤 2 的"reader 线程被调度延迟 80ms 即打满"机制成立，但需注意 app 侧 reader 后面是无界 mpsc（F11-09）——UI 消化慢**不会**反压 reader，reader 持续吸干 socket，daemon 通道不会因 UI 慢而满。通道打满需要 reader 线程本身停顿（调度饥饿、页错误风暴、调试器挂起、进程冻结）≥ 1024×8KB÷速率 ≈ 40~160ms。日常使用难必现，特定条件（高吞吐 `yes`/构建日志 + CPU 饱和或挂起恢复）可触发；触发即静默永久缺字。
**与 F5-07 区分**：本条为活跃输出丢弃，非回放虚报，角度独立成立。
**得分 75。**

---

## F11-02｜75｜实锤：钳制不对称全链路成立，失配永不收敛；触发需 cols>500（5120 超宽全屏或 4K+小字号）

**核验证据：**
- app 侧零钳制（grep 全文证实 `mux_bridge.rs` 无任何 `clamp`）：`mux_bridge.rs:214` `let (cols, rows) = grid_size(area, &metrics);`；`218-221` 以未钳制值建 Surface；`252-258` `PaneResize{cols, rows}` 发未钳制值；`446`（create_mux_pane 同款，`461-462` SpawnPane 携带未钳制 cols/rows）；`496-506`（resize_pane 纯透传）。
- `tabs.rs:42-47` `grid_size` = `area.w / cell_width` 取整，无钳制；`tabs.rs:49-71` `resize_terminal` 先 `term.resize` 到未钳制值再 `mux_bridge::resize_pane`（63-64 行 mux_backed 分支）✓
- daemon 侧钳制：`server.rs:1320-1321` `cols.clamp(10, 500)` / `rows.clamp(4, 200)`；`1496-1497` spawn 同界 ✓
- **不收敛判定实锤**：`mux_bridge.rs:252` `if (cols, rows) != (attached.cols, attached.rows)`——app 未钳制值（如 548）对比 daemon 已钳制的 `attached.cols`（500），恒不等 → 每次水合/PaneCreated 都重发 548 → daemon 再钳回 500，死循环失配 ✓
- 可达性算术：默认字号 cell≈9.6px 时 5120px 全屏 ≈ 533 列 >500；4K 下 8pt 小字号 cell≈5.5px ≈ 698 列 >500。`terminal_area` 扣 strip 高度后仍成立。
- 后果确认：daemon/PTY 按 500 列排版，app Surface 548 列——右侧恒空、软换行/绝对定位错位；无任何告警。本地 ConPTY 分支无此钳制（`tabs.rs:66` 直通 `session.resize`），失配仅 mux 模式。
**得分 75。**

---

## F11-03｜75｜实锤：非优雅断连全链路静默——无 UI 反馈、输入静默拒收、不回退；触发=daemon 崩溃/被杀（外部条件），后果一旦触发确定性呈现

**核验证据：**
- `mux_bridge.rs:628-641`：`drain()` 中 `while let Ok(msg) = c.try_recv()`——`Err(Disconnected)` 与 `Err(Empty)` 走同一条循环退出路径，无分支、无日志、无 UI 状态变更 ✓
- `mux_bridge.rs:107-109`：`is_attached()` 仅查 `MUX_CLIENT` 是否 Some；断连路径无任何清位点（全文件仅 `861-866` ServerShutdown 分支与 `619-625` detach 清位）✓
- `gui_client.rs:65-77`：reader 线程 `while let Ok(Some(msg)) = read_mux_to_gui(&mut br)`——EOF/解析错误即退出线程，**不调用 wake、不通知任何 UI 面** ✓
- 输入静默丢弃实锤：断连后 mux-writer 线程 `MuxByteSink::write_all`（`mux_bridge.rs:97-104`）写断管失败 → `writer_loop`（`pty_bridge.rs:798-814`）`abandon_on_write_failure` 关队列（`pty_bridge.rs:726-739`），此后 `stage_input` → `stage_into` → `InputFlow::RejectedClosed` → `input.rs:72` `pty_bridge::InputFlow::RejectedClosed => {}` **静默吞掉**（paste 路径 `input.rs:22` 同款）。`[pty-writer] 写失败` 仅 stderr，GUI 子系统进程无控制台，实际不可见 ✓
- 对照优雅路径：`mux_bridge.rs:861-866` `ServerShutdown` → 清 `MUX_CLIENT` + `should_close_window` → PostMessage(WM_CLOSE) ✓——非优雅死亡确实绕过全部清理。
- `PaneExited`/`PaneClosed` 永不到达成立（daemon 死则无帧）；mux pane 的 `session` 是 `PtySession::detached()`（`mux_bridge.rs:280`），本地 `poll_exits` 的 `try_wait` 对 detached 恒 `Ok(None)`（`pty.rs:422`），不会补检出退出。
- 唯一恢复途径是用户手动关标签（`close_terminal` → `lifecycle.rs:421-433` 本地摘除，`close_pane` 的 send 失败被 `let _ =` 吞掉但本地状态正常回收）——"无自愈、无提示"成立。
**得分 75。**

---

## F11-04｜50｜机制实锤（线程永久 park + 注释失真 + 半建 Tabs 丢弃），但触发面窄：唯一失败源 DwriteRouter::new 各 pane 同参调用，中途差异化失败需瞬态资源耗尽，理论成分高

**核验证据：**
- 半建丢弃实锤：`mux_bridge.rs:317` `let mut new_tabs` 局部变量；`334`/`366` `build_mux_pane_state(...)?` 任一 Err 即整体传播，`401` 的 `TABS.with(*t.borrow_mut() = new_tabs)` 永不执行 ✓
- 线程 park 泄漏实锤：`mux_bridge.rs:239-250` 每建成 pane 先 spawn `mux-writer-{pane_id}`（writer 线程持 `Arc<WriteQueue>` 克隆——**Tabs 丢弃后队列仍被线程持有，不会 Drop**）；`pty_bridge.rs:696-711` `pop_blocking` 在"队列空且未 closed"时 `space.wait` 无限 park；`close()` 唯一出口无人调（`close_terminal`/`detach_terminal`/`restart_session_fields` 均在 Tabs 已并入 TABS 后的路径上，`lifecycle.rs:431`/`339`）✓ 泄漏的是线程 + `MuxByteSink`→`GuiSender`→socket 写端引用链，进程存活期内滞留。
- 注释失真实锤：`mux_bridge.rs:158` `MUX_CLIENT` 置位**先于** `164` `hydrate_snapshot`；hydrate Err → `attach` 返回 Err → `window.rs:626-631` 仅 `eprintln!("[mux] attach failed, falling back to local tab")`；但 `tabs.rs:912-913` `if mux_bridge::is_attached() { create_mux_pane(...) }` ——`is_attached()` 仍 true，后续标签走 mux 而非本地 ✓
- **触发面收窄（降分主因）**：hydrate 路径中 `build_mux_pane_state` 的唯一 `?` 失败源是 `DwriteRouter::new`（`mux_bridge.rs:202-203`）。hydrate 对所有 pane 传**完全相同的参数**（`font_size_override=None`、同一 `TAB_SEED` families、同一 size_pt）——若字体配置坏则第一 pane 即失败（k-1=0，零线程泄漏，仅余"MUX 卡死 + 注释失真"）；要泄漏线程需"前 k-1 个成功、第 k 个失败"，即 DWrite/GPU 资源在循环中途瞬态耗尽/设备丢失。属真实存在但概率很窄的资源型故障。
- 附带确认（阶段一未展开的相邻事实）：`drain()` 的 `PaneCreated` 分支（`mux_bridge.rs:707-708`）对 build 失败用 `let Ok(...)` 静默吞掉——daemon 侧 pane 已存在而 app 无标签，同族问题。
**结论**：机制零误报，可达性按五档判 50（理论风险/资源瞬态故障才触发泄漏；确定性失败形态不产生线程泄漏）。

---

## F11-05｜75｜实锤：mux 模式事件流未闭环，mux pane 的 exit/cwd/prompt/title/badge 五类事件从不发布，`mica watch` 对其确定性半失效

**核验证据：**
- grep 证实 `mux_bridge.rs` 全文**零** `events::publish`、零 `observe_output` 调用 ✓
- `mux_bridge.rs:648-699`：PaneOutput/PaneReplay 分支只更新 `observed_title`/`observed_cwd` 本地字段（683-691），不发布 TitleChanged/CwdChanged ✓
- `mux_bridge.rs:762-772`：`PaneExited` 只置 `p.terminal.exited = Some(exit_code)`，不发布 WatchEvent::PaneExited ✓；且本地补检通道也死——`tabs.rs:140-160` `poll_exits` 依赖 `session.try_wait()`，mux pane 的 detached 会话恒 `Ok(None)`（`pty.rs:422`）。
- `mux_bridge.rs:812-835`：`PaneMetaUpdated`（title/badge/progress）只写字段不发布 ✓
- 本地路径对照确认：`window_ipc.rs:355-430` `observe_output` 发布 CwdChanged/PromptStateChanged/TitleChanged/BadgeChanged 全套 + `356-358` shell-mark 溢出触发 `disconnect_lagged`；`tabs.rs:150-153` 发布 PaneExited ✓
- pid=None 失真确认：`mux_bridge.rs:280` `PtySession::detached()` → `pty.rs:391-392` `child_pid()` 恒 `None` → `window_ipc.rs:92-98` `PaneCreated{pid}` 对 mux pane 恒 None ✓
- 消费面确认：`events.rs:21-53` WatchEvent 六类目（lifecycle/exit/cwd/prompt/title/badge），mux 模式下仅 lifecycle 两类可达（`pane_created`/`pane_closed` 在 `hydrate_snapshot:396`、`drain:785`、`close_terminal:425` 有发布）。`event_pipe.rs:32` `mica-events-` 管道契约、`events.rs:14-15` 有界（8 watcher×128 队列）——管道本身无问题，问题纯在产出方缺口。
**得分 75（mux 模式 + watch 消费者组合下 100% 复现的功能缺口；数据现成、修复面小）。**

---

## F11-06｜75｜实锤：OSC 52 写向在 mux 模式两端均无消费方，远端复制静默失效；100KB 静默丢弃护栏确证积压终局

**核验证据：**
- app 侧缺失实锤：`mux_bridge.rs:679` `t.term.feed(bytes)` 之后仅 `take_pty_writes`（682）/`take_title`（683）/`cwd()`（689），**无 `take_clipboard_out`**（grep 全 crate：`take_clipboard_out` 仅出现于 surface.rs 定义/测试与 `app.rs:1903`）✓
- 本地对照确认：`app.rs:1901-1905` `if let Some(text) = t.term.take_clipboard_out().pop() { clipboard::set_text(&text); }` ✓
- daemon 侧缺失实锤：`server.rs:3451-3471` `feed_pane_output_chunk` 依次取 `take_pty_writes`/`take_title`/`cwd()`/`prompt_state`/`last_exit_code`/`take_notifications`/`take_progress_change`（3537），独缺 `take_clipboard_out`——daemon Surface 的 clipboard_out 积压至 pane 释放一并丢弃 ✓
- 积压上限确认：`surface.rs:203-208` `Event::ClipboardStore` 超 100KB 静默丢弃（`if text.len() <= 100 * 1024`）；测试 `surface.rs:1553-1557` "超 100KB 静默丢弃" ✓
- 触发确认：OSC 52 字节流 → 两端 Surface 各自入 `clipboard_out`（`surface.rs:1562-1573` 端到端测试证实 feed 即达 store）→ 无人排空 → 系统剪贴板永远收不到。tmux 复制/`nvim "+y` 在 mux pane 的确定性失效。
**得分 75（mux 模式 + OSC 52 使用组合下必现；app 侧一行即可修复，daemon 侧本就无须做）。**

---

## F11-07｜75｜实锤：mux 控制面全部 UI 线程同步 send/recv、写路径无超时，且写端互斥锁与高频输入共享；daemon 卡顿/背压即整窗冻结

**核验证据：**
- UI 线程同步 send 全点确认：`mux_bridge.rs:496-506`（resize_pane）、`509-515`（close_pane）、`517-523`（clear_attention）、`528-581`（save_current_layout，`580` send）、`619-625`（detach → `client.detach()` 内含 send+shutdown）✓
- send 本体确认：`gui_client.rs:20-24`（GuiSender::send）与 `98-101`（GuiClient::send）：`self.writer.lock()` + `write_gui_to_mux`（含 `w.flush()`，gui_proto.rs:198-213）——**无写超时**，named pipe 写在 reader 不吸时阻塞至 drained ✓
- 锁共享放大确认：mux-writer 线程经 `client.sender()`（`mux_bridge.rs:244`）持同一 `Arc<Mutex<ConnWriter>>`——大粘贴 `PaneInput` 帧写阻塞时 UI 控制帧排队等锁 ✓
- 有界等待确认：`mux_bridge.rs:472` create_mux_pane `recv_timeout` deadline 5s；`140` attach 3s——窗口期 UI 线程停摆确证（`app.rs:2261` WM_APP_MUX 同线程，冻结期间输出处理/重绘全部停）✓
- 调用入口确认：`tabs.rs:63-64` 每次网格变化 → resize_pane；`lifecycle.rs:421-424` 关闭路径 → close_pane ✓
- daemon 侧慢操作持锁确认：Hello 全量快照（`server.rs:1235-1302` 持 `state.lock()` 构建 panes/replays）、SaveLayout 合并（`1369-1380`；落盘 `save_atomic` 在锁外 `1381`）——reader 线程持锁期间新 GUI 消息排队，链路延迟向上传导。
- 触发面：daemon gui reader 持锁慢操作 / socket 拥塞 / 大粘贴占锁，任一即 UI 线程冻结（send 无界，recv 有界 3~5s）。日常快速路径微秒级，冻结需上述特定条件。
**得分 75。**

---

## F11-08｜75｜实锤：PaneReplay 语义确为"512KB 字节级截断尾流"，无安全边界标记；起始可落转义序列中段，重放后 VT 状态退化；触发条件（detach 期 >512KB 产出）常见

**核验证据：**
- `gui_proto.rs:21` `PANE_REPLAY_RING_BYTES: usize = 512 * 1024;` ✓
- `gui_proto.rs:38-53` `RawOutputRing::push`：溢出即 `self.buf.drain(..overflow)` **字节级**丢头；`bytes.len() >= cap` 时整段 clear 只留尾 512KB——无序号、无"最后完整控制序列"边界标记 ✓
- 注入点确认：`server.rs:1300-1302`（Hello 附着逐 pane 发 `replay.snapshot()`）、`1407-1426`（TransferPane 活跃 pane 同样只发 ring 快照，注释自承"so any bytes emitted mid-transfer never split an escape sequence"——防的是传输期新增字节，**防不住尾流自身从中段开始**）✓
- app 侧确认：`mux_bridge.rs:660-679` is_replay 分支重建空 Surface 后 `t.term.feed(bytes)`——注释 "reset Surface cleanly so mid-transfer lost bytes cannot corrupt VT state" 仅覆盖双喂防护，对截断头落在 `\e[38;5;` / OSC 串中段的场景无效 ✓
- 触发常见性确认：pane 在无人消费期产出 >512KB（detach 后窗口关闭的后台构建日志、`yes`）即溢环——后台 pane 产出 512KB 是分钟级常态。
- 后果定性核实：daemon 权威 Surface 完好，退化仅在 app 视图（属性态/字符集/滚动区错乱）；整屏重绘型 TUI（vim）重绘即自愈，散点输出型（先 `\e[41m` 后长输出）重放后底色/模式丢失持续到下一次全屏重置。报告表述准确、未夸大。
- 附加发现（加重）：F11-01 已证 `server.rs:1301` PaneReplay 注入同样走 `let _ = tx.try_send` ——附着期通道非空时重放帧本身也可被丢（附着瞬间通道通常空，风险低但存在）。
**得分 75。**

---

## F11-09｜75｜实锤：MUX_PENDING 与 GuiClient rx 双双无界，UI 阻塞窗口期洪峰直转内存尖峰 + 一次性 drain 二次卡顿；对照本地路径有界背压成立

**核验证据：**
- `mux_bridge.rs:88` `static MUX_PENDING: RefCell<VecDeque<MuxToGui>>`——无界 ✓；入队点 `153`（attach 等待）、`488`（create_mux_pane 等待）、`630-633`（drain `frames.extend(q.borrow_mut().drain(..))` 一次性取空）✓
- `gui_client.rs:63` `let (tx, rx) = mpsc::channel::<MuxToGui>();`——无界 rx；reader 线程（69-77）持续 `tx.send` + wake，UI 停摆时无任何反压 ✓
- 本地对照确认：`pty_bridge.rs:35-43` `PANE_BUDGET_BYTES=2MiB`/`PROCESS_BUDGET_BYTES=32MiB`/`WRITE_QUEUE_BYTES=1MiB`/`INPUT_STAGE_BYTES=512KiB` 严格有界背压 ✓
- 阻塞窗确认：`transfer.rs:147-157` `SendMessageTimeoutW(dest, WM_APP_TRANSFER, ..., SMTO_ABORTIFHUNG | SMTO_BLOCK, 5000, ...)`——源窗 UI 线程阻塞最长 5s；目标窗 attach 另有 3s（`mux_bridge.rs:140`）✓
- 链路推断核实：阻塞期内 reader 线程以解析极限速率灌无界 rx；恢复后首个 WM_APP_MUX 在 UI 线程单帧循环逐帧 `feed`（646-699）——二次长卡成立。三份持有（rx 队列 + MUX_PENDING + `frames` Vec）在 drain 瞬间叠加成立。
- 与 F11-01 的张力如实记录：无界 rx 吸干 socket，恰好使 daemon 1024 通道在"UI 慢"场景不被打满——两条发现的触发条件互补而非重叠，均独立成立。
**得分 75。**

---

## F11-10｜75｜机制链路零缺口：欠账 + 关闭队列组合下 timer 8 以 30ms 永久空转；触发=大粘贴（>1MB）后管道断裂，条件特定、后果轻微但无界时长

**核验证据：**
- `input.rs:114-131` `flush_all_panes`：`if !t.input_stage.is_empty() { flush_into(...); if !is_empty() { any_debt = true; } }`——**无 `writeq.is_closed()` 检查** ✓
- `input.rs:159-161` `if any_debt { arm_input_flush_timer(); }` 无条件重武装；`95-104` `SetTimer(hwnd, 8, 30, None)`；`app.rs:2040-2044` WM_TIMER id 8 → flush_all_panes ✓
- `pty_bridge.rs:1022-1035` `flush_into`：`match q.try_push(&self.data) { Accepted(accepted) if accepted > 0 => {...drain} _ => {} }`——`PushFlow::Closed` 落入 `_`，**暂存原样保留**，注释明示"欠账的作废由会话换代的 clear 负责" ✓
- 关闭来源确认：`pty_bridge.rs:726-739` `abandon_on_write_failure`（writer 写失败 → `closed=true` + 滞留归账）✓
- 欠账进入条件确认：`stage_into`（863-925）在队列满（1MiB）时余量进 512KiB 暂存返回 `Debt`——粘贴 >1MB 即可制造欠账；随后子进程退出/ConPTY 断 → writer 消费队列字节写失败 → 关闭 → 欠账冻结。
- 空转持续期核实：`input_stage.clear()` 仅三处——重启流（`lifecycle.rs:340`）、mux 迁入（`mux_bridge.rs:610`）、pane 关闭（Terminal 随 Tabs 摘除 Drop）。退出的 pane（`exited` 态）可无限期停留——33 次/秒 UI 线程空唤醒 + ≤512KiB 欠账滞留直至 pane 关闭/重启 ✓
- 后果量级：每 tick 一次 `try_push` 锁操作即返回，CPU 代价轻微；属"无界时长的定时器泄漏与无意义唤醒"定性准确，非功能损坏。
**得分 75（机制与触发条件均实锤；量级为卫生级）。**

---

## 汇总表

| ID | 阶段一级别 | 核验得分 | 一句话结论 |
| --- | --- | --- | --- |
| F11-01 | Critical | 75 | 满载静默丢帧 + 无序号无重同步全链路实锤；触发需洪峰×reader 停顿 40~160ms，非日常必现，建议降档 Required |
| F11-02 | Required | 75 | 钳制不对称实锤且永不收敛；触发需 cols>500（5120 超宽/4K 小字号） |
| F11-03 | Required | 75 | 非优雅断连全链路静默实锤（无提示/输入静默吞/不回退）；daemon 崩溃即确定性呈现 |
| F11-04 | Required | 50 | 线程永久 park 与注释失真机制零误报，但中途差异化失败需瞬态资源耗尽，确定性失败形态不泄漏线程 |
| F11-05 | Required | 75 | mux pane 五类事件零发布实锤（grep 全文零 publish），watch 在 mux 模式确定性半失效 |
| F11-06 | Required | 75 | OSC 52 双端零消费实锤，100KB 静默丢弃护栏确证积压终局；mux 下远端复制确定性失效 |
| F11-07 | Required | 75 | UI 线程同步 send/recv + 写端互斥与输入共享 + 无写超时全实锤；daemon 卡顿/大粘贴占锁即冻结 |
| F11-08 | Required | 75 | 512KB 字节级截断尾流、无安全边界实锤；detach 期 >512KB 产出即触发，属性态退化未夸大 |
| F11-09 | Required | 75 | MUX_PENDING 与 rx 双无界实锤，传输 5s 阻塞窗确证；与 F11-01 触发条件互补不重叠 |
| F11-10 | Required | 75 | 欠账+关队→timer 8 永久 30ms 空转全链路实锤；触发条件特定、后果卫生级 |

**统计：10 条核验 = 9 条 ≥75（实锤机制 + 特定条件可达），1 条 50（F11-04，机制实锤但泄漏触发面窄）。0 条误报。**

**核验修正记录（相对阶段一）：**
1. F11-01 建议从 Critical 降档 Required：丢弃机制实锤，但"UI 慢导致通道满"的推理不成立（无界 rx 挡住了反压），实际需要 reader 线程本身停顿 ≥40~160ms（调度饥饿/调试器/挂起恢复），日常难必现。
2. F11-04 得分 50：所有 pane 以相同参数调用 `DwriteRouter::new`，坏字体配置在第一 pane 即失败（零泄漏），线程 park 泄漏仅发生于循环中途瞬态资源故障。
3. 阶段一未收录的相邻事实（供修复参考，不计分）：`server.rs:1301` PaneReplay 注入同样 `let _ = try_send`；`mux_bridge.rs:707-708` PaneCreated 分支 build 失败静默吞帧（daemon 有 pane、app 无标签）。
4. event_pipe.rs（mica-events- 管道、有界 8×128、写超时取消、断连回收）与 render.rs 桥（damage/atlas 契约经 F11-05/F11-01 链路反查未见矛盾）抽查未发现与阶段一"无新缺陷"结论冲突的证据。
