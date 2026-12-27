# F5 阶段一审计 独立交叉核验报告

- 核验对象: `audit_reports/f5.md` 全部 14 条 Required 发现
- 核验基准: `C:\Project folder\项目\mica` @ dev 4076bd6（当前工作树）
- 核验方式: 逐条将阶段一结论当作待证伪假设，独立重读源码定位与摘录；并向上/向下追溯 GUI 侧（mux_bridge.rs / transfer.rs / window.rs / lib.rs）、传输层安全机制（transport/windows.rs、unix.rs、endpoint.rs、client.rs）、mica-core pty.rs、本机 Rust 1.98.1 std 源码（F5-14 关键前提）
- 核验日期: 2026-12-27

---

## F5-01｜100｜成立（实锤可达必现）

**核验证据**：
1. `server.rs:946-965`：tick 退出轮询逐字核实——`pane.exited = Some(code)` 后仅 `emit("pane_exited")` + `route_gui_msg(PaneExited)`，`guard.panes` 条目不删除。
2. 唯一的删除路径核查（grep + 通读确认）：GUI `ClosePane`（1335-1368）、控制面 `pane.close`（3756-3818）、`close_non_conflux_inner`（1080-1124）、SSH 域丢失 `close_ssh_tunnel_panes`（2895-2901），以及 tick 1b 的 **SshRaw 专属**退出自清（970-1011，仅 `domain_kind == SshRaw` 命中）。Local 与 WSL（TunneledPty 非 raw）pane 自行退出后无任何删除路径。
3. `update_idle_tracker`（690-699）逐字核实：只判 `self.panes.is_empty()`；死 pane 使 map 恒非空 → `zero_since` 永不置位 → 1070-1077 的 idle_grace 自动退出永不触发。
4. GUI 侧不补救：`mux_bridge.rs:762-772` PaneExited 仅置 `p.terminal.exited = Some(exit_code)` 展示退出态，**不发送 ClosePane**——pane 死亡后仍滞留服务端直到用户手动关标签。
5. 测试掩盖路径属实：`tests/control_plane_v2.rs:1001-1009` 的 `zero_pane_idle_grace_auto_exits_daemon` 显式 `pane.close` 后才断言自动退出，"shell 自己退出"路径无覆盖。
6. 每尸体滞留量核实：`replay: RawOutputRing::new(PANE_REPLAY_RING_BYTES)`，`gui_proto.rs:21 PANE_REPLAY_RING_BYTES = 512 * 1024` ✓；Surface + PtySession（ConPTY/master 句柄）同滞留。

**结论**：headless（Conflux/CLI spawn）pane 的 shell 正常退出即必现尸体滞留；反复 spawn/退出无界累积；全部 shell 退出后 daemon 带 map 尸体永久常驻（`main.rs:70 srv.wait()`）。链路每一环均已亲自复核，定性为实锤可达必现，维持 100 分。

---

## F5-02｜75｜成立（特定条件可触发：关停与 spawn 竞态 / 关停后 GUI 通道继续 spawn）

**核验证据**：
1. 唯一门禁核实：`handle_request` 开头 `if ...shutting_down { return SHUTDOWN_IN_PROGRESS }`（1757-1767），仅控制面分发前检查一次。
2. TOCTOU 窗口核实：`handle_pane_spawn` 在 `PtySession::spawn` 时不持锁（2115-2124），随后才加锁 `insert_pane_and_announce`（2168-2177）；`insert_pane_and_announce`（2186-2219）内**无 shutting_down 复查**。`shutdown_all_panes_graceful` Phase 3（1175-1196）移除全部 pane、`gui_clients.clear()`、`clients.clear()`、`stop.store(true)`；Phase 3 与 spawn 落表交错时新 pane 落入已清场状态。
3. 卫兵核实：1133-1135 `if guard.shutting_down && stop.load(Ordering::Acquire) { return; }`——后续任何 shutdown 直接返回，无人再清这批 pane；ticker 已退出（`tick_once` 循环条件 924），无人 try_wait/kill；`main.rs:69-70` join 后进程退出，`RunningServer::drop → shutdown()`（818-822）同样被卫兵拦下——pane 内的 PtySession 泄漏，子进程无 kill 成孤儿。`pty.rs:409-413` 注释确实记载孤儿 powershell 的 defterm 重派危害。
4. GUI 通道无门禁核实：`spawn_gui_session` 读线程（1222-1440）处理全部消息**均不检查 shutting_down/stop**；`handle_gui_spawn`（1489-1685）全程无关停检查（spawn 1616、落表 1672-1683）。Phase 3 只 `gui_clients.clear()` 不断开管道，读线程仍持 `tx` 克隆（1209/1240），shutdown 后到达的 `SpawnPane` 照常 spawn+落表，且 `pane_created` 无人接收。

**评分理由**：机制完全属实；控制面路径需 spawn 与 shutdown 交错（竞态窗口为数 ms 的 spawn 耗时），GUI 路径需 shutdown 前后恰有 SpawnPane 在途/到达（如用户关停瞬间开新标签）——特定条件可触发，触发后后果确定（孤儿 PTY）。75 分。

---

## F5-03｜75｜成立（机制实锤；阶段一给出的"撕标签跨进程"示例路径有误，但真实触发路径存在）

**核验证据**：
1. 服务端照单全收核实：`server.rs:1235-1243` Hello 落表直接信任客户端 `window_id`，无唯一性校验、无重映射。
2. 冲突后果链逐项核实：
   - `route_gui_msg`（621-629）`self.gui_clients.values().find(|g| g.window_id == wid)`——HashMap 迭代序决定命中，重复 wid 下路由随机 ✓；
   - `emit_gui_attach_changed`（646-650）`pane.window_id == Some(wid)` 全量释放——误清同 wid 另一进程的 pane 所有权 ✓；
   - `merge_window_snapshot`（1471-1476）按 wid upsert `*slot = entry`——跨进程互相覆盖持久化布局 ✓；
   - `TransferPane`（1398-1427）以 wid 为目标 ✓。
3. GUI 侧每进程计数核实：`mux_bridge.rs:36 static NEXT_WINDOW_ID: AtomicU64 = AtomicU64::new(1)`、`:123 window_id = NEXT_WINDOW_ID.fetch_add(1, ...)`——两个 mica.exe 进程首个窗口均注册 window_id=1。
4. **阶段一示例纠错**：阶段一称"撕标签迁出的目标进程经 transfer.rs:219 附着"——实测 transfer.rs 的 tear-off 目标是**进程内窗口**（`transfer.rs:113` 用 `window_registry::alive_windows()` 进程级窗口表校验 dest；`window.rs:1203 spawn_controlled_window` 同进程开窗），跨进程撕标签场景不成立。
5. **真实触发路径替代核实**：GUI mux 模式无单实例约束——`lib.rs:272-278` `mica activate` 在无 IPC 实例但 daemon 在跑时 `run_attach_mux`；`lib.rs:207-209 / 37` `--attach-mux`；`mux_cli.rs:344-354` `mica mux attach`。两个 GUI 进程先后/并发执行任一路径即以相同 window_id 附着同一 daemon（管道 `PIPE_UNLIMITED_INSTANCES`，无拒绝）。
6. 对照组核实：SSH 隧道合成窗口 `0x5353_4857_0000_0000 + generation`（2665-2666），注释明言 "never a real GUI window"——设计确知 id 须全局唯一；控制面 client_id/pane_id 均服务端原子分配（852-854）无此问题。

**评分理由**：机制与后果链全部实锤，但需两个 GUI 进程同时附着（用户可主动触发、非默认流程），75 分。

---

## F5-04｜75｜成立（Phase A 阻塞读无超时强制，远端吞声即域永久卡死）

**核验证据**：
1. `server.rs:2475-2490` 逐字核实：`read_tunnel_frame(&mut br)` 阻塞读，`handshake_deadline` 仅在**一次 read 返回之后**检查；read 不返回则永不检查。
2. `read_tunnel_frame`（tunnel.rs:150-162）核实：连续 `read_exact`，无任何超时机制。
3. 看门狗安装时序核实：writer 线程（2496-2534）与 heartbeat 线程（2536-2578）都在 Phase B（2492 起）才 spawn，且 heartbeat 判活依赖 `SshPhase::Mux`（2556 `!matches!(rt.phase, SshPhase::Mux)` 即退出）——Phase A 期间完全不保护。
4. 卡死后无恢复核实：`ensure_ssh_connected` 2269 置 `Connecting`；RPC 调用方虽被 `rx.recv_timeout`（2288）保住不挂，但 connect 线程自身永久阻塞；无任何路径把 Connecting 拨回 Idle（`abort_ssh_session` 2413 只由 fail 路径调，fail 只在 read 返回 Err 时到达）；后续所有 `pane.spawn`/`domain.reconnect` 得到 `"is still connecting"`（2296-2298）直到 daemon 重启。
5. SSH keepalive 救不了核实：传输层健康、静默的是远端进程，与 domain/ssh.rs 的 ServerAliveInterval 无关（阶段一引用成立）。
6. 触发条件：远端 daemon/`proxy --stdio` 已 accept 隧道但其服务线程僵死（吞声不关流）——Phase D 有 watchdog（tunnel_dead 2571-2575）兜底证明作者认为远端僵死是真实场景，Phase A 恰漏。

**评分理由**：特定条件（远端进程 wedged 且传输层存活）可触发，触发后确定永久卡死。75 分。

---

## F5-05｜50｜机制全部属实，属同用户边界内的资源上限卫生项（不可由外部攻击面利用）

**核验证据**（逐项均属实）：
1. accept 即注册无门槛：`spawn_client_session`（1687-1708）无条件插入 ClientState + 2 线程；无并发客户端上限、无 hello 门禁（`handle_request` 1749-1808 全文无 `hello_done` 检查——未 hello 客户端可直接 `pane.spawn`/`pane.close`）、无闲置/心跳回收（仅 1744-1745 在读循环退出即管道断开时清理；半开/挂死客户端永久滞留 2 线程 + 表项）。
2. 订阅无上限：`handle_subscribe_screen`（3991-4035）`client.screen_subs.insert` 无数量上限；`ScreenSubState.last_text`（screen.rs:44、87 赋值）上限 `max_bytes.clamp(1024, DEFAULT_SCREEN_MAX_BYTES)`、`protocol.rs:18 DEFAULT_SCREEN_MAX_BYTES = 128 * 1024` ✓。死 pane 的订阅滞留核实：tick 中 `guard.panes.get(&pid)?`（1025）只跳过构建，不移除订阅条目。
3. 断连即清核实：读线程退出时 `clients.remove`（1744-1745）连带丢弃 screen_subs——订阅泄漏只在连接存续期间。

**评分理由**：所有机制描述准确（此点与阶段一一致）；但命名管道 DACL（windows.rs:217-229，仅当前用户 SID）已把攻击面限定在**同用户进程**，同用户进程本就能读快照文件/注入输入，"订阅 1 万个 pane"还需先存在 1 万个 pane（此时 pane 自身的 Surface+512KiB ring 才是大头）。属防御纵深/卫生项而非可现实利用缺陷：50 分。

---

## F5-06｜75｜成立（ACL/FIRST_PIPE_INSTANCE 子项核验为"无问题"与阶段一自评一致；控制面零鉴权与客户端不验服务端属实）

**核验证据**：
1. 阶段一两项"无问题"自评复核为正确：
   - DACL 只含当前用户 SID ACE：windows.rs:217-229 `SetEntriesInAclW(Some(&[ea]), None, ...)` 从空白 ACL 起构 ✓；`PIPE_REJECT_REMOTE_CLIENTS`（260）✓；首实例 `FILE_FLAG_FIRST_PIPE_INSTANCE`（256-258，bind→create_pipe_instance(endpoint, true) 300-307）✓；ACL 构建失败 bind 失败 fail-closed（254-255）✓。Unix 0700 目录 + 0600 socket、失败即 Err（unix.rs:29-42）✓。
   - client_id/pane_id 服务端原子分配（852-854）不可抢注 ✓。
2. 真实缺陷核实：
   - `handle_request`（1749-1808）全文无任何令牌/身份校验；任意连入的同用户进程可调 `server.shutdown`（1797-1800，杀全部会话）、`pane.close`/`pane.signal`/`pane.send`（注入键击）、`server.close_non_conflux` ✓。
   - `endpoint.rs:60-65` 管道名 `\\.\pipe\mica-mux-ctl-<sid_hash>` 完全可预测 ✓。
   - `transport::connect`（windows.rs:388-421）仅 `CreateFileW` 按名打开，无服务端 SID/PID 核验、无握手互认 ✓；`probe_running` 仅 `WaitNamedPipeW`（377-385）。
   - 抢注窗口机制成立：Windows 命名管道命名空间是机器全局，他用户进程可先以宽松 DACL 抢注同名管道（FIRST_PIPE_INSTANCE 只防 daemon 侧二实例）；daemon 未启动窗口期内 `probe_running` 返回 true → CLI/GUI 连到抢注者管道并发送 hello/键击/spawn env；真 daemon 随后 bind 因 FIRST_PIPE_INSTANCE 失败（fail-closed，但客户端已泄漏）✓。

**评分理由**：同用户零鉴权属同信任级（同用户进程本可做更糟的事，此项单独看偏设计取舍）；跨用户抢注泄漏键击/env 需要他用户本地代码执行 + daemon 下线窗口，为特定条件可触发。75 分。

---

## F5-07｜75｜成立（try_send 静默丢帧 + `replayed` 计数虚报逐字属实）

**核验证据**：
1. 回放路径逐字核实（4233-4241）：`let _ = client_tx.try_send(line); replayed += 1;`——try_send 失败（队列满 512）照常计数，响应 `replayed: N` 虚报 ✓。
2. `resync_required` 同病核实（4243-4254）：`let _ = client_tx.try_send(line); resync_sent = true;`——resync 帧被丢时仍向客户端报告 `resync_required: true`（双向虚报）✓。
3. 队列容量核实：`server.rs:37 CLIENT_TX_CAP = 512`；回放规模上限 `protocol.rs:19 EVENT_RING_CAPACITY = 1000`——满环回放 1000 条 > 512 队容，writer 线程（1711-1720）异步排水跟不上即丢中段事件。
4. 同模式扩散核实：`emit` 广播 676 `let _ = client.tx.try_send(line.clone())`；tick 屏帧 1062-1066；subscribe 首帧 4025-4027 ✓。无慢客户端检测/踢除策略 ✓。
5. 契约后果核实：客户端按响应推进 `after_seq` 后，被丢事件的 seq 已越过，`replay_after`（431-452）不再补发——漂移永久化。

**评分理由**：回放规模 >512 或读端稍慢即触发（长会话重连场景实际可达），交付契约破坏确定。75 分。

---

## F5-08｜75｜成立（4bab12d/T1 重构后锁结构与阶段一描述一致：阻塞写已出锁，CPU 重活仍在全局锁内）

**核验证据**：
1. T1 重构边界核实（与阶段一"只把阻塞写移出全局锁"的判断一致）：阻塞管道写已出锁——`PaneInput`（1304-1314 锁内取写端、锁外写）、`deliver_text_to_pane`（3835-3851）、`pane.signal`（3927-3950）、`close_pane`/shutdown SIGINT（1148-1150/1364-1367）、`retire_pane` 专用 reaper（284-308）；并有锁存活性测试 `pane_send_does_not_hold_state_lock_while_writer_blocks`（4333-4353）佐证。
2. 热路径 CPU 工作在锁内核实：
   - tick 屏帧扇出（1014-1068）：全程持 `guard`；每到期订阅克隆 `ScreenSubState`（1038-1046，含 ≤128KiB `last_text`）→ `build_frame`→`dump_text`（screen.rs:73）→ `serde_json::to_value(frame)` + `serde_json::to_string(&ev)`（1054-1060）→ try_send ✓；
   - 每 PTY chunk 持锁（3423-3431）走 `feed_pane_output_chunk`（3451-3661）：`surface.feed` + `replay.push`（512KiB ring 维护）+ 多事件 `serde_json::json!`/`to_string`（3606-3659）+ `chunk.to_vec()` GUI 克隆（3570-3579）✓；mica-core 读缓冲 8KiB 属实（pty.rs:333 `[0u8; 8192]`）；
   - `pane.read` 锁内 dump + JSON（3960-3989，`READ_TEXT_MAX_BYTES` 上限）✓。
3. 单锁串行点核实：`ServerState` 单把 `Mutex`（550-567），所有 pane 输入/RPC/tick 共用。

**评分理由**：性能/架构缺陷在负载下（busy pane + 订阅客户端×10帧/秒×128KiB）确定放大，非默认空载即现。75 分。

---

## F5-09｜75｜成立（GUI 读线程内联阻塞 PaneInput 写，单窗控制面可被满管道冻结）

**核验证据**：
1. `server.rs:1304-1314` 逐字核实：PaneInput 锁内仅提取写端、**锁外** `writer.write_bytes(&bytes)`——阻塞写不占全局锁（T1 目标达成）但发生在该 GUI 窗口唯一读线程（1222-1440 串行处理全部消息）上 ✓。
2. 阻塞性核实：`PaneWriteHandle::Pty → PtyWriterHandle::write` → `write_all`（pty.rs:57-66），对满管道阻塞 ✓。
3. 冻结面核实：该线程还串行处理 `PaneResize`/`SpawnPane`/`ClosePane`（1335-1368）/`TransferPane`/`Detach`——子进程停读 stdin 且管道写满（大粘贴、挂起/被调试子进程）时，同窗 ClosePane/Detach 全部排队；跨窗（其他 GUI 进程/窗口）与控制面（`pane.close`、`close_non_conflux`）仍可救 ✓。
4. 行为漂移核实：远端 pane 输入走 `try_send` 永不阻塞（PaneWriteHandle::Remote 262-281）✓。

**评分理由**：特定条件（子进程不消费 stdin + 写满）可触发，触发后窗口控制确定冻结。75 分。

---

## F5-10｜75｜成立（两处归属状态机缺陷均实锤；阶段一的"现实可达"示例路径需修正）

**核验证据**：
(a) 首窗 create_window 仍抢占 + 空快照：
1. `server.rs:1248`：`guard.emit_gui_attach_changed(Some((window_id, !create_window)), None)` 在 create_window 分支（1250-1259）**之前**执行 ✓。
2. 抢占判定逐字核实（653-658）：`if claim || window_count <= 1 { pane.window_id = Some(wid); }`——`window_count` 为 Hello 落表后的 `gui_clients.len()`，首窗时 =1，`create_window=true`（claim=false）也走抢占 ✓。
3. 空快照核实（1250-1259）：create_window 分支 `tx.try_send(Snapshot { panes: Vec::new(), ... })` ✓。被抢占 pane 从此 `route_gui_msg` 定向到不展示它们的窗口（owner 命中 621-629），直到 detach 才归还广播（1434-1439）✓。
4. 阶段一"现实可达"纠错：transfer.rs 的撕标签是**进程内**行为（见 F5-03 核验第 4 点），阶段一所举"撕标签迁入的新进程即首窗"不成立。但缺陷本身可达：同进程内主窗 attach 失败（daemon 短暂不可用，window.rs:626-630 降级本地标签、线程 `is_attached()==false`）后，副窗 NewWindow（create_window=true）或 transfer.rs:219 receive 路径的补挂即成为 `gui_clients` 中第一个成员（window_count<=1）→ 抢占全部无主 pane + 收空快照。daemon 侧无主 pane 在全部窗口 detach 后普遍存在（646-652）。
(b) Hello 之前 SpawnPane 落 window_id=0：
5. `server.rs:1332 let owner_window = hello_window.unwrap_or(0);` + `:1647 window_id: Some(owner_window_id)` ✓；窗口 id 从 1 起（mux_bridge.rs:36），0 恒为不存在窗口 ✓。
6. 无清理核实（1434-1439）：`if registered { ... }`——未 Hello 客户端断开不做所有权清理，pane 永久钉在 `Some(0)`，后续 attach 抢占条件 `pane.window_id.is_none()`（653）不再成立 ✓。
7. 可达性限定：`gui_client.rs:53-61` connect 时先发 Hello 再返回句柄，`run_stdio_proxy` 按序转发——正常客户端 SpawnPane 必在 Hello 之后；(b) 属防御纵深缺口，需非标准客户端。

**评分理由**：(a) 为真实状态机缺陷、特定前置（首窗时 create_window=true）下必现隐形 pane；(b) 需异常客户端。综合 75 分。

---

## F5-11｜75｜成立（契约字段恒空为确定性契约漂移；CtlRequest 入站丢弃属实但当前拓扑不可达）

**核验证据**：
1. 恒空字段核实：`ManagedPane::info()`（350-379）为全仓唯一 `MicaPaneInfo` 构造点（`pane.list` 1928、`hello` 间接、`pane.spawn` 2002/2181/3395 均经它），`is_active: false / is_focused: false / is_quick_terminal: false`（371-373）、`foreground_process: None`（364）为字面常量，无任何赋值路径 ✓。
2. 契约依据：`protocol.rs:147` 注释明言 "Full v2 Pane metadata matching `mica-conflux-v2-spec.md` §3.2"，字段为非 Option 必填；spec 文件不在本仓（全仓 glob 无命中，仅注释引用），其 §3.2 原文无法在仓内核验——以仓内 struct 定义 + 注释声明为契约证据。
3. 影响面限定：仓内消费方不读这些 wire 字段（mux_bridge.rs:657/820 自算 is_active；window_ipc.rs:295-307 用自有结构），受影响的是外部 Conflux 控制面决策。
4. CtlRequest 入站丢弃核实：`server.rs:3053` `TunnelFrame::GuiMsg(_) | TunnelFrame::CtlRequest(_) => {}` 静默丢弃 ✓；对端 `rx.recv_timeout(ctl_timeout)`（3302-3307）会挂满超时且本地无日志 ✓。**可达性核实**：当前全部 CtlRequest 流向为 本地→远端（spawn_remote_mux_pane 3297、隧道 hello/sub 2651-2664、badge/title 转发 4086/4154），远端 daemon 不产生回程 CtlRequest，代理（tunnel.rs:246-249）只转发隧道→本地 ctl 方向——当前拓扑下入站 CtlRequest 不存在，属未闭环的协议对称性缺口。

**评分理由**：字段恒空是每次响应都发生的确定性契约违背（消费方存在即 100% 触发），75 分；CtlRequest 子项当前不可达不提分也不降级（同条目合并计分）。

---

## F5-12｜75｜成立（持久化快照条目只增不减，与会话状态单向漂移）

**核验证据**：
1. `merge_window_snapshot`（1447-1487）逐字核实：对 `incoming.windows` 纯 upsert（1471-1476 `*slot = entry / push`），prev.windows 中已消失窗口条目无任何移除路径 ✓。
2. 持久化写入点核实：SaveLayout 处理器（1369-1382）merge 后 `snapshot::save_atomic(&path, &merged)`——落盘的就是只增结构。
3. 剪枝只作用于内存副本核实：`reconcile_windows`（snapshot.rs:93-149，134 行 `windows.retain(|w| !w.tabs.is_empty())`）的结果仅作为 `reconciled_layout` 下发 GUI（1276-1297），从不回写 `layout_snapshot`/磁盘 ✓。
4. 全文核查无其他回写路径：`save_atomic` 调用点仅 SaveLayout 处理器一处。
5. 后果核实：每窗历史条目（tabs/布局/pane 元数据）永久滞留 `%APPDATA%\mica\sessions\default.json`，恢复视图/Conflux 读到混入死窗口；窗口反复开关即确定累积。

**评分理由**：正常使用（开窗→保存→关窗）即触发，积累速度取决于使用时长——特定（时长）条件可触发的确定漂移。75 分。

---

## F5-13｜75｜成立（daemon 崩溃即全部 PTY 子进程孤儿化，mux 侧无孤儿注册/回收）

**核验证据**：
1. 通读 server.rs 全文 + main.rs 核实：无任何孤儿注册调用；`PtySession` 仅存于 `guard.panes` 内存值；pane 的 kill 仅经 `retire_pane` reaper（进程内存活时由移除路径驱动）——进程死则 reaper/registry 俱亡 ✓。
2. `main.rs:5-76` 无崩溃钩子、无启动清杀 ✓。
3. app 侧对照核实：`orphan.rs`（"孤儿 ConPTY 会话清理…2026-11-01 T02 重造"）确有按 PID+创建时间证明归属的注册表（`track`/`plan_sweep`/`apply_plan`，506 `before_spawn`），但只覆盖 app 直启的 ConPTY；daemon（mica-mux.exe）是全部 pane 的 PTY 父进程，其子进程从未注册。
4. 危害记载核实：`pty.rs:409-413` 注释原文确认"powershell 失宿主被 defterm 重派终端（WT 弹窗/0xC0000142）"。
5. 崩溃路径现实性：panic 未捕获（app 侧装 crash 档案，mux daemon main.rs 未装）、任务管理器/MSI 升级杀进程——异常死亡后全部 shell 孤儿，重启后的新 daemon 既不认领也不清杀。

**评分理由**：需要异常死亡这一前置（正常路径 Drop/kill_child 覆盖），触发后后果确定且无自愈。75 分。

---

## F5-14｜25｜核心前提被证伪：Rust std 在 Windows 上 `fs::rename` 即原子替换，"先删后 rename"回退实际不可达，声称的数据丢失窗口不存在

**核验证据**：
1. 代码属实：`snapshot.rs:289-293` 的回退顺序确为 `remove_file(path)` → `rename(&tmp, path)`，注释写 "Windows rename fails if destination already exists"。
2. **前提证伪（关键证据）**：本机工具链 rustc 1.98.1 的 std 源码 `library/std/src/sys/fs/windows.rs:1321-1327`：

```rust
pub fn rename(old: &WCStr, new: &WCStr) -> io::Result<()> {
    if unsafe { c::MoveFileExW(old.as_ptr(), new.as_ptr(), c::MOVEFILE_REPLACE_EXISTING) } == 0 {
```

即 `std::fs::rename` 在 Windows 上**就是** `MoveFileExW(MOVEFILE_REPLACE_EXISTING)`（对已存在目标原子替换；ACCESS_DENIED 时还有 FileRenameInfoEx 忽略只读属性的重试路径）。首次 `std::fs::rename(&tmp, path)` 对已存在目标**成功且原子**，代码注释的前提为对 Rust std 语义的误解。
3. 丢失窗口不可达推导：回退只在首次 rename 因**其他**原因失败时进入（目标被独占打开的 sharing violation、只读等）；这些场景下 `remove_file` 同样失败（`let _` 吞掉），随后 `rename` 再失败、`?` 上抛错误——旧快照完好。要进入"目标已删、tmp 未落位"窗口需 remove 成功而 rename 失败，两步对同一目标的成功条件近乎互斥，无现实路径。
4. 残余真实问题（卫生级）：回退分支为事实死代码 + 注释误导；极端锁争用场景下调用方拿到 Err 属可接受的失败暴露而非数据丢失。

**评分理由**：阶段一声称的 Required 级"崩溃窗口旧快照整份丢失"由错误前提推出，判误报；保留 25 分反映"死代码+错误注释"的卫生价值。**修复建议改为**：删除回退分支并修正注释（或保留但注明 MoveFileExW 语义），勿按阶段一原建议"先 rename .bak 再 rename"重构——那反而引入新的非原子窗口。

---

## 汇总表

| ID | 阶段一定位 | 核验结论 | 得分 | 关键核验点 |
|---|---|---|---|---|
| F5-01 | server.rs:946-965 | 成立 | 100 | 退出仅标记不删除；idle_tracker 只看 map 非空；GUI PaneExited 不发 ClosePane；测试用 pane.close 掩盖 |
| F5-02 | server.rs:1757-1767 / 2168-2177 | 成立（条件触发） | 75 | 唯一门禁仅控制面；insert 无复查；卫兵拦死二次 shutdown；GUI 读线程/ handle_gui_spawn 全程无检查 |
| F5-03 | server.rs:1229-1248 / 621-629 | 成立（阶段一触发示例有误，替代路径核实） | 75 | 服务端信任自报 wid；find() 随机路由/所有权误清/快照互覆盖均实锤；撕标签实为进程内，真实路径为多 GUI 进程（`mica activate`/`--attach-mux`/`mux attach`，无单实例约束） |
| F5-04 | server.rs:2456-2490 | 成立（条件触发） | 75 | read_exact 阻塞无超时强制；watchdog 仅 Phase B；Connecting 无拨回路径，域永久卡死 |
| F5-05 | server.rs:1695-1708 / screen.rs:27-47 | 属实但为同用户卫生项 | 50 | 无 hello 门禁/无订阅上限/无回收均属实；DACL 已限同用户，非现实攻击面 |
| F5-06 | server.rs:1749-1808 / endpoint.rs:60-65 | 成立（条件触发） | 75 | DACL/FIRST_PIPE_INSTANCE/REJECT_REMOTE 子项复核为无问题（与阶段一自评一致）；零鉴权 + 客户端不验服务端 + 可预测管道名属实 |
| F5-07 | server.rs:4233-4241 | 成立 | 75 | try_send 失败仍 `replayed += 1`；resync 双向虚报；ring 1000 > 队容 512 |
| F5-08 | server.rs:1014-1068 / 3451-3661 | 成立（与 4bab12d 后锁结构一致） | 75 | 阻塞写确已出锁（T1）；屏帧构建/双序列化/feed 仍在全局锁内，逐行核实 |
| F5-09 | server.rs:1304-1314 | 成立（条件触发） | 75 | 锁外但同窗唯一读线程；write_all 阻塞；ClosePane/Detach 同窗冻结；远端 try_send 行为漂移属实 |
| F5-10 | server.rs:1248 / 653-658 / 1332 | 成立（阶段一"现实可达"示例修正） | 75 | 抢占+空快照状态机缺陷实锤；window_id=0 永久钉死实锤；撕标签跨进程前提不成立，经主窗 attach 失败后补挂路径可达 |
| F5-11 | server.rs:350-379 / 3053 | 成立 | 75 | info() 唯一构造点常量恒空；spec 文件不在仓（注释即契约证据）；CtlRequest 丢弃属实但当前拓扑不可达 |
| F5-12 | server.rs:1447-1487 | 成立 | 75 | 纯 upsert 无删除；剪枝仅内存副本不回写；save_atomic 仅 SaveLayout 一处 |
| F5-13 | 全局缺失 | 成立（条件触发） | 75 | mux 侧无孤儿注册/清杀；app 侧 orphan.rs 存在但不覆盖 daemon 子进程；pty.rs 危害注释属实 |
| F5-14 | snapshot.rs:289-293 | 前提证伪，判误报（残余为死代码+错误注释） | 25 | rustc 1.98.1 std `fs::rename` = `MoveFileExW(MOVEFILE_REPLACE_EXISTING)`（std/src/sys/fs/windows.rs:1321），首次 rename 已原子替换；回退不可达，丢失窗口不存在 |

**统计**：14 条核验完毕——≥75 分 **12 条**（F5-01/02/03/04/06/07/08/09/10/11/12/13）；50 分 1 条（F5-05）；25 分 1 条（F5-14，误报前提/卫生残余）。

**对阶段一报告的总体评价**：定位与行号全部准确，摘录逐字吻合，子项自查（DACL、client_id 抢注、生命周期闭环等"无问题"结论）复核均正确；两处触发路径描述需修正（F5-03/F5-10 的跨进程撕标签场景实为进程内行为），一处核心前提错误（F5-14 对 Rust std Windows rename 语义的误解）。阶段一自评"零臆测"基本成立，唯 F5-14 一条属未验证平台语义的推断。
