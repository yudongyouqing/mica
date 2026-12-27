# F5（Mux 服务端）修复自审报告

- 审查对象: `git diff HEAD -- crates/mica-mux/` + 未跟踪新文件 `src/auth.rs`、`src/orphan.rs`，分支 `fix/audit-2026-12`
- 输入: `audit_reports/f5.md`、`f5_verify.md`、`f5_fix.md`；核验 ≥75 分的 12 条（F5-05/14 按决议不修）
- 审查方式: 只读逐行核对修复源码与触发链 + 全部相关测试实跑 + 与 mica-app 侧协议/行为对照（mux_bridge.rs / orphan.rs / window_ipc.rs）
- **快照说明（重要）**: 本审查进行期间工作树被并发代理持续编辑——`server.rs` 于 2026-12-28 02:07 被修改（tick_once 补 `drop(guard)`）、`tests/control_plane_v2.rs` 于 02:18 被修改（GC 测试时长对调）。本报告对 **02:18 之后的当前快照** 下结论，中途快照的缺陷作为「过程事实」如实记录（见 F5-08/F5-01）。

---

## 逐条结论

### F5-01｜死 pane GC + 零 pane 自动退出｜闭合（带 1 项时序边界）

- 修复链核实: `ManagedPane.exited_at`（tick 探得退出/远端镜像退出打点，server.rs:1094/3522/3613）；tick 1c 对超过 `exited_pane_gc` 且**无存活 GUI 认领**的 pane 调 `remove_pane_and_emit_closed(ProcessExit)`（server.rs:1160-1177）；`update_idle_tracker` 改按 `live_pane_count()`（server.rs:807-819）——死 pane 不再阻断零 pane 自动退出。
- 任务问点「30s 窗口与 GUI 认领判定是否会误删活跃会话」: **否**。GC 过滤第一条件即 `exited_at` 非空——只有已退出 pane 进入候选，活跃 pane 结构上不可能被删；GUI 认领判定 `p.window_id == gui_clients[].window_id` 两端都是服务端 assigned id（F5-03 仲裁后一致），认领中的死 pane 留给 GUI（`MuxToGui::PaneClosed` 在 GUI 侧移除标签，mux_bridge.rs:1048 已核实），断连后 gui_clients 移除 → 下轮 GC 正常回收。不误删。
- **时序边界（过程事实）**: `idle_grace` 必须 ≥ `exited_pane_gc`，否则零 pane 自动退出先停 ticker、GC 永不执行。修复中途版本的测试以 `idle_grace=200ms < exited_pane_gc=400ms` 配置，**确定性 5 连红**（我在 4 次全套 + 1 次单测运行中复现，含顺序执行）；并发代理 02:18 已对调（400>250）并加注释，当前通过。生产默认两者皆 30s：同 tick 内 1c(GC) 先于 3(auto-exit) 执行，末 pane 死亡时 GC 与 auto-exit 同拍、GC 先发——可用，但这是隐性顺序约束，无代码层保证（若日后有人把默认 exited_pane_gc 调大于 idle_grace 会无声失效），建议后续在 `MuxConfig::default()` 或文档中固化该约束。
- 测试判别力: 强——真实 daemon、shell 自退（审计指出的被掩盖路径）、订阅 pane_exited/pane_closed(process_exit)、pane.list 清空、daemon 自动 stop 四段递进。

### F5-02｜关停 TOCTOU 门禁｜闭合

- `insert_pane_and_announce` 落表前锁内复查 `shutting_down` → `retire_pane` + 返回 `None`（server.rs:2564-2567）；两个调用方（`handle_pane_spawn` server.rs:2534-2540、`spawn_remote_mux_pane` server.rs:3835-3842）改 Option 并回 `spawn_failed`；PTY reader 线程只在成功落表后 spawn（server.rs:2542 / handle_gui_spawn 内 inserted 分支）。
- `handle_gui_spawn` 同款复查（server.rs:1983-1989），拒绝时回 `SpawnError`。
- GUI 读线程每条消息处理前检查 `shutting_down`（server.rs:1452-1461），`PaneInput` 豁免——豁免成立: Phase 3 已清空 pane 表，input 线程 `panes.get()` 落空为 no-op（server.rs:1429-1441）。
- 测试: `insert_pane_refused_and_retired_after_shutdown_begins`、`gui_spawn_replies_error_after_shutdown_begins`（直接置 shutting_down 后调函数）。判别力中等: 锁定的是"落表前复查"这一机制路径本身，未复现真实并发关停窗口（竞态窗口 ms 级，集成测试难以确定性构造）——机制被守住，可接受。

### F5-03｜window_id 服务端仲裁｜部分闭合

- 闭合面: `allocate_gui_window_id`（server.rs:751-767）——空闲 id 照用、冲突/0/合成 SSH 段（`0x5353_4857_0000_0000`）重映射；Hello 落表、claim、`emit_gui_attach_changed`、SaveLayout 的 sender、spawn owner、detach 清算全部使用 assigned id；实际 id 经 `Snapshot.window_id` 回传。集成测试 `duplicate_window_ids_are_arbitrated_by_the_server`（双连接同报 id=7，第二连接被 remap、输出零串窗）判别力强。
- 未闭合残留: (1) GUI 侧不采纳 remap id（F11 协同，日志已注明）→ 客户端自报 window_id 的消息仍用旧 id: **`merge_window_snapshot` 的 upsert 键仍是 `entry.window_id`（server.rs:1770-1775），未 re-key 到服务端 sender**——两个进程同报 id=1 且都 SaveLayout 时，持久化层仍会互相覆盖（原缺陷在快照合并层残留）；`TransferPane.target_window_id` 同理（remap 进程的跨窗转移目标解析不到）。多进程同时附着 + 双双 SaveLayout 的组合下未完全闭合。

### F5-04｜ssh_mux 握手 deadline 强制｜闭合（带资源残留）

- Phase A 读侧移入专用线程 + `frame_rx.recv_timeout(剩余 deadline)`（server.rs:2860-2916）；超时/读错/reader 消失 → 既有 `fail(...)` → `abort_ssh_session` 拨回 Idle 可重连；Phase D 复用同一 channel，`Ok(Err(_))|Err(_) => Died`。
- 测试 `wedged_remote_handshake_times_out_and_domain_recovers_to_idle` 判别力强: WedgedTransport（accept 后吞声）+ `calls==2` 证明域离开 Connecting 发起新探测 + 失败时限断言；修复前该场景 calls 恒 1 且永久 "still connecting"。
- 残留: 超时后 helper 线程仍阻塞在传输层 `read_exact`，依赖 `writer` drop 关流间接解阻（writer 是 run_ssh_mux_session 局部量，fail 返回即 drop）；远端 wedged 且 ssh 自身不退时，每次超时泄漏 1 线程 + 1 ssh 子进程（`SshChildReader` 的 kill 在线程退出后的 Drop 才发生）。多数场景 writer drop→ssh stdin 关闭→ssh 退出，有界；极端场景的累计泄漏值得后续给 reader 线程加 hard-cancel。

### F5-05｜每客户端资源无界｜不修（核验 50 分，按指示不修）

- 现状确认: accept 即注册、无 hello 门禁（enforced 鉴权下仅 `authorized` 检查，宽松默认不拦）、`screen_subs` 无每客户端上限、死 pane 订阅滞留——均未动，与决议一致。

### F5-06｜控制面鉴权框架｜部分闭合（框架落地；生产默认安全态势不变）

- 落地面: `auth.rs` 生成 128bit hex token（FNV 混合 pid/纳秒/计数器/ASLR 栈地址，非密码学级；`token_matches` 恒时比较）；落盘 `%LOCALAPPDATA%\mica\run\<fnv(endpoint)>.token`（Unix XDG_RUNTIME_DIR，0600）；`HelloParams.token` serde default；ctl + GUI 双通道校验（错 token 任何模式都拒、缺 token 仅 enforced 拒）；enforced 模式拒绝未授权客户端的非 hello RPC（server.rs:2095-2108）；`MuxClient::hello`/`GuiClient::connect` 自动附 token（签名不变）。
- 兼容性（任务问点「旧客户端是否被拒」）: **不拒**。旧客户端不发 token → `(Some(expected), None) => !auth_enforced` 放行；新客户端发 token 对旧 daemon 也兼容（旧 HelloWire serde 忽略未知字段；gui_proto HelloWire `#[serde(default)] token`）。集成测试覆盖 enforced 全分支 + lenient 缺 token 放行 + 错 token 双模式拒绝——判别力强。
- 未闭合残留: (1) **生产不可达的 enforced**: `main.rs` 用 `MuxConfig::default()`（auth_enforced=false），无 CLI/配置面可开启 → 出厂 daemon 始终宽松，"任意同用户进程可 server.shutdown/pane.send/pane.signal" 的原风险不变；(2) 同用户进程本可读 token 文件（auth.rs:46-48 注释自认"文件 ACL 才是真边界"）→ token 对同用户边界无增益；(3) **客户端验证服务端身份的原问题未动**: `transport::connect` 仍按名打开管道，抢注窗口期客户端仍会把 hello/env/键击发给抢注者，且现在**连带把会话 token 也发给抢注者**（宽松模式下无实害，未来若启用 enforced 则泄露的 token 可冒充合法客户端）；(4) 竞态残留: `write_session_token` 在 `transport::bind` **之前**（server.rs:959 vs 963）——bind 失败（已有 daemon 在跑）的进程会用新 token 覆盖运行中 daemon 的 token 文件，enforced 模式下合法客户端将读到错 token 被拒（宽松默认不受影响）。
- 定性: 鉴权"框架"成立且兼容性处理好，但按"闭合触发链"标准衡量，原发现的两条实质链（同用户零鉴权、抢注窗口泄漏）在出厂配置下均未改变，判部分闭合。

### F5-07｜回放如实计数 + resync 有界投递｜部分闭合

- 闭合面: `replay_events_to_client` 只计真正入队（server.rs:4676-4700），失败计 `dropped`，响应新增 `"dropped"`；`resync_required` 改 `send_line_bounded`（25×10ms，硬上限 250ms）且**只在帧真正入队时**才报 true；回放/重试均在 `drop(guard)` 后进行（不持全局锁等待）。单元测试 cap=2 断言 `(2,3)/(0,0)` 并验证 filter 语义——判别力好。
- 任务问点「ring 1000>512 的丢帧行为」: 结构性丢帧仍在（回放规模上限 1000 > 队容 512），但**不再虚报**——客户端可据 `dropped>0` 自行 resync。残留: (1) 服务端不对 `dropped>0` 主动补发 resync 帧（只有 `after_seq` 越界分支才发），丢弃后客户端 cursor 漂移需客户端自律处理；(2) 原审计指出的同模式扩散点——`emit()` 广播（server.rs:676 一带）与 tick 屏帧下发的 `try_send` 静默丢弃**未动**，直播事件仍无声丢；(3) 仓内消费方不读 `dropped`（受益方是外部 Conflux 类客户端）。

### F5-08｜全局锁热路径减负｜闭合（当前快照；中途版本曾为 P0 回归）

- 闭合面: tick 屏帧扇出改为三段独立锁域——锁内 `alloc_seq + build_frame`（一次 dump_text）→ `drop(guard)`（server.rs:1180）→ 锁外单次 `serde_json::to_string(&ScreenFrameEventWire)`（借引用，消除 `to_value`+`to_string` 双重序列化/整帧拷贝）→ 短暂加锁仅 try_send；`handle_subscribe_screen` 首帧、`handle_pane_read` 同模式（锁内取数、锁外序列化）。屏帧内容等价性: `ScreenFrameEventWire` 与旧 `RpcEvent` 编码语义逐字段等价有专项单元测试（键序差异不影响解码值），`subscribe_screen_streams_initial_full_and_throttled_live_frames` 集成测试守护行为。
- **过程事实（本审查实证）**: 02:07 之前的快照中，tick step 2/3 在**外层 guard 未释放时重复 `state.lock()`**——同线程对 `std::sync::Mutex`（本机 rustc 1.98.1 std Windows 实现为 SRWLOCK，`sys/sync/mutex/windows7.rs`，不可重入）重入属未定义行为。实证: (a) 30 行独立探针在本机复现同线程重锁死锁；(b) 真实跑出一次 **control_plane_v2 全部 12 个集成测试挂起 >60s**（首个 tick 50ms 处 ticker 持锁死锁，后续一切 RPC 冻结）。并发代理 02:07 补 `drop(guard)`（server.rs:1179-1180 及 step 3 各自加锁）后消除，当前 3 次全套运行无挂起。此过程说明该修复最初的"行为等价"验证（集成门禁）确实缺位（f5_fix.md 门禁结果"见最终回复"未含绿色集成记录）。
- 残留: `feed_pane_output_chunk` 仍在锁内（修复日志明示保留——小 JSON 事件，大头 surface.feed 本质在锁内，最小侵入取舍，接受）；step 3 复用 tick 开头的 `now`（预存在模式）。

### F5-09｜GUI 读线程与 PaneInput 阻塞写解耦｜闭合

- 每 GUI 会话专职 input writer 线程 + 有界队列 `GUI_INPUT_QUEUE_CAP=128`（server.rs:1417-1441）；读线程 `try_send` 入队即返回（server.rs:1697-1703），满管道子进程不再冻结本窗 ClosePane/Detach/Spawn；reader 线程退出 → `input_tx` drop → writer 线程退出，生命周期闭环。
- 回归检查: 满队丢输入（与远端 ssh_mux pane 输入 try_send 语义对齐，修复日志自认）；ClosePane 后队列残留输入 `panes.get()` 落空丢弃，无害；同窗输入保持 FIFO。行为等价由 `gui_detach_attach` 9/9（含输入回环）守护。低风险记录: 队列元素 `Vec<u8>` 无字节总预算（128 帧 × 帧上限理论值大，实际键盘/粘贴远小于此）。

### F5-10｜GUI 归属状态机｜闭合

- (a) `|| window_count <= 1` 抢占臂已删（server.rs:715 现为 `if claim`）——`create_window=true` 首窗不再接管无主 pane，claim=true 语义保留；单元测试双向断言（`create_window_first_attach_does_not_claim_unowned_panes`）+ 集成测试（首窗 create_window=true 不认领、输出走广播回退、后续 attach-all 正常认领并 hydrate）。
- (b) Hello 前 `SpawnPane` 直接拒绝回 `SpawnError`（server.rs:1600-1612），不再落 `window_id=0`；集成测试用裸管道发送 pre-Hello SpawnPane，断言 SpawnError 且 `pane.list` 为空——判别力强（覆盖了真实的非标准客户端路径）。

### F5-11｜PaneInfo 契约字段 + 入站 CtlRequest｜部分闭合

- 闭合面: 入站 `TunnelFrame::CtlRequest` 记日志 + 回 `CtlResponse(NOT_IMPLEMENTED)`（server.rs:3473-3489），对端 `recv_timeout` 立即失败——该子项闭合（双向真分发需对等鉴权，注明超范围，合理）；单元测试断言错误帧 id/code。
- 部分闭合面: `is_focused`/`is_active` 由 `GuiToMux::ClearAttention` 驱动——但 GUI 侧**只在"新聚焦的 pane 带非 sticky attention badge"时才发送** ClearAttention（mica-app window_ipc.rs:352-360 的 badge 条件门，聚焦无 badge 的 pane 什么都不发）→ daemon 的焦点指针是"最后一个被聚焦且当时带 attention badge 的 pane"的弱代理: 大多数聚焦事件到不了 daemon，焦点会长期停留在陈旧 pane 上。f5_fix.md 称"GUI 在用户聚焦 pane 时发送（mux_bridge.rs:520 已核实）"与实际触发条件不符。`is_quick_terminal` 恒 false、`foreground_process` 恒 None（无来源，注明 F11 协同——如实但未填）。对 v2 契约"如实填充"的目标只算部分达成；单元测试只测 daemon 侧机制，不含 GUI 信号现实。

### F5-12｜快照 reconcile 回写｜闭合（带低风险边界）

- attach-all Hello reconcile 后差量回写: 锁内更新 `layout_snapshot`、锁外 `save_atomic`（server.rs:1528-1546，与 SaveLayout 同"锁内合并、锁外落盘"次序）；死窗口条目从 default.json 移除。集成测试 `attach_reconcile_prunes_dead_window_entries_from_persisted_snapshot`（保存 801 活窗 + 999 死窗 → detach → 重附 → 磁盘 999 消失 801 保留）判别力强。
- 回归评估: GUI 会话恢复消费的是 attach 时已剪枝的 `Snapshot.layout`（mux_bridge.rs:469，不直接读快照文件）→ 回写不引入新的用户可见数据丢失；与并发 SaveLayout 之间无文件级互斥（各自原子替换、后写胜、最终一致）——窗口小，接受。

### F5-13｜daemon 孤儿注册｜闭合（协议一致性已核；4 项残留）

- **与 mica-app orphan.rs 注册表协议一致性（任务问点）**——逐项比对通过:
  - 同文件: `%LOCALAPPDATA%\mica\pty-sessions.txt`（mux orphan.rs:45-52 ↔ app orphan.rs:593-599）；
  - 同 7 字段序 `mica_pid mica_start child_pid child_start host_pid host_start state`（mux format_record ↔ app orphan.rs:579 注释与 write_unlocked），state 恒 `R`（app `RecordState::from_char` 可解）；
  - 同兼容解析: 4 字段旧行 host=0/0（两侧 parse 一致）；
  - 同跨进程互斥体 `Local\mica-pty-sessions`（两侧同名字符串，均接受 WAIT_ABANDONED）；
  - 同身份模型: (pid, 创建时间) 双验证，PID 复用永不误杀（mux `terminate_verified` 先 `GetProcessTimes` 比对再 `TerminateProcess`，同 handle 内完成）。
  - app 侧对 daemon 记录的处理核实: `plan_sweep`（app orphan.rs:230-267）owner 死亡 → `verify_id(child)` Verified → kill_step(child)；`host_step_of` 对 `host_pid==0` 返回 (None,false)（"旧版记录无宿主身份：只处置 child"）→ **daemon 的 host=0/0 记录在 app sweep 下语义正确**，无需改 mica-app，协同成立。
- 残留: (1) mux 自身 sweep 对"owner 存活但创建时间不匹配（PID 已被复用）"记 Retain（orphan.rs:351 `owner_unverifiable = owner_alive.is_some() && !owner_verified`，比 app 的孤儿判定宽）→ 该场景 mux sweep 永不清、由 app sweep 兜底击杀——保守方向无害，但两侧语义不完全对齐，且 mux 侧注释与实现不符（注释只说"创建时间未知"）；(2) 仅 `PaneBackend::Local` 登记（`child_pid()` 对 TunneledPty/RemoteMux 返回 None，server.rs:257-262）→ WSL relay 子进程不在册，daemon 崩溃时 WSL relay 孤儿仍无注册；(3) `track_child` 在全局 ServerState 锁内做文件 IO + 跨进程互斥（≤5s 超时，server.rs:1991/2582）——高频 spawn 下给全局锁加了一个文件系统/内核对象往返，与 F5-08 的减负方向相悖（非死锁: orphan 锁从不反向取 server 锁）；(4) 单元测试仅覆盖纯 parse/plan 面，真实 sweep 无集成验证（保守规则使误杀风险低，可接受）。

### F5-14｜快照原子写｜不修（核验判误报，25 分）

- `snapshot.rs` 未动，与决议一致（rustc std Windows rename 即 MoveFileExW(REPLACE_EXISTING)，回退分支不可达）。

---

## 回归检查汇总

1. **F5-08 锁拆分行为等价性（屏帧内容）**: 当前快照等价——`ScreenFrameEventWire` 语义等价单元测试 + subscribe_screen 集成测试 + 全套绿。**但中途快照（02:07 前）存在同线程重入死锁的 P0 回归（实证一次 12/12 集成测试全体挂起），已被并发代理补 `drop(guard)` 修复**——此为本次自审抓到的最重要过程事实: 该回归一旦带出本工作树即为 mux daemon 完全不可用（启动 50ms 后全局冻结）。
2. **F5-01 GC 与零 pane 退出顺序**: `idle_grace ≥ exited_pane_gc` 是隐含必要条件；中途版本测试配置违反之（5 连红实证），02:18 已修正。生产默认 30s/30s 依赖"同 tick 内 1c 先于 3"的代码顺序，建议固化说明。
3. **F5-09 输入异步化**: 同窗 FIFO 保持、ClosePane 后残留输入安全丢弃、GUI 回环集成绿——无回归。
4. **F5-10(a) 去抢占臂**: claim=true（attach-all/legacy 首窗）语义不变，双向单元断言 + 集成覆盖。
5. **F5-12 回写**: 只在 reconcile 结果 ≠ 内存快照时落盘；GUI 恢复路径不读文件，无新增丢失面。
6. **F5-13**: 保守规则（身份不验明不杀）使误杀风险低；mux/app 双写同一注册表经同一互斥体串行。

## 门禁（2026-12-28 02:19 快照实测）

- `cargo test -p mica-mux`: **全绿** — lib 83/83（0.34s）、control_plane_v2 12/12（1.24s）、gui_detach_attach 9/9（1.26s）、ssh_domains 5/5（2.17s）。
- `cargo clippy -p mica-mux --all-targets -- -D warnings`: **通过（exit 0）**。
- `cargo fmt -p mica-mux -- --check`: 通过。
- 过程门禁记录（中途快照）: 12/12 集成挂起一次（tick 重入死锁，02:07 修复）；GC 测试 5 连红（idle_grace 顺序，02:18 修复）——两个问题当前均已闭合。

## 遗留清单（F5）

| # | 内容 | 建议 |
|---|---|---|
| 1 | F5-03: SaveLayout merge 键仍是客户端自报 window_id，未 re-key 到服务端 assigned id；remap 场景持久化层仍可互相覆盖（server.rs:1770-1775） | merge 时把 incoming 条目 re-key 为 sender（与 legacy 归属路径同法） |
| 2 | F5-06: 生产无开启 enforced 的配置面；客户端不验服务端身份未动；宽松模式下 token 仍会发给抢注者；token 写先于 bind 的覆盖竞态 | 至少补 bind 成功后再写 token 的次序；enforced 开关与客户端服务端身份核验留待后续批次 |
| 3 | F5-01: `idle_grace ≥ exited_pane_gc` 为隐含顺序约束，代码层无保证 | default()/文档固化，或 auto-exit 判定改为"无 GC 候选时" |
| 4 | F5-07: `emit()`/tick 直播路径 try_send 静默丢弃未动；`dropped>0` 无服务端主动 resync | 直播丢弃计数/慢客户端策略留待后续 |
| 5 | F5-11: is_focused 依赖带 badge 的 ClearAttention，GUI 大多数聚焦事件不到 daemon；is_quick_terminal/foreground_process 恒空 | GUI 侧显式焦点上报（F11 协同） |
| 6 | F5-13: mux sweep 对 owner-PID 复用场景比 app 更保守（永不击杀）；WSL relay 子进程不在册；track_child 在全局锁内做文件 IO | 对齐 owner 判定注释与实现；评估 relay 登记；track 移出锁外 |
| 7 | F5-04: 握手超时后 helper 线程/ssh 子进程依赖 writer drop 间接解阻，极端场景累计泄漏 | reader 线程 hard-cancel/kill 兜底 |
