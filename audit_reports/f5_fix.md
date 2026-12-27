# F5 修复日志（Mux 服务端控制面）

- 分支: `fix/audit-2026-12`（工作树, 未提交）
- 日期: 2026-12-28
- 输入: `audit_reports/f5.md` + `audit_reports/f5_verify.md`（≥75 分 12 条, 全部修复）
- 范围约束: 只改 `crates/mica-mux/src/**` + `crates/mica-mux/tests/**`（另加 `audit_reports/f5_fix.md` 本日志）; 未运行 git commit/add
- F5-05（50 分）与 F5-14（25 分, 核验判误报）未修; rename 回退逻辑未动

## 环境备注（跨 slice 并发）

修复期间本工作树存在其他 slice（F4 core/pty、F11 gui_proto 等）的**并发未提交 WIP**:
- `mica-core/src/pty.rs` 曾出现临时语法错误（并发 agent 随后自愈）; 其 `domain::ssh::tests` 两个单测
  （`classify_banner_line_matches_magic_marker_and_noise`、`raw_command_user_options_precede_defaults_and_can_override`）
  在本日志收尾时仍红 —— 属 F4 slice 未完成实现, **非本批改动引入**（本批未触碰 `domain/**`）。
- `cargo fmt` 按 `-p mica-mux` 执行（全仓 `--all` 会改到其他 slice 的 WIP 文件, 违反范围约束）。
- 并发 agent 同时在跑 `cargo test/check` 期间存在 build 目录锁竞争, 门禁在空闲窗口执行。

---

## 逐条修复

### F5-01(100)｜死 pane GC + 零 pane 自动退出恢复
- `ManagedPane` 新增 `exited_at`（tick 探得退出 / 远端镜像退出时打点）。
- `tick_once` 新增 1c 步: 退出超过 `MuxConfig::exited_pane_gc`（默认 30s）且**无存活 GUI 认领**
  （window_id 为空或属主窗口不在 gui_clients）的 pane → `remove_pane_and_emit_closed(process_exit)`;
  GUI 认领的死亡 pane 仍留给 GUI 关闭（GUI `PaneClosed` 会移除标签, mux_bridge 已核实）。
- `update_idle_tracker` 改为只统计 `exited.is_none()` 的活 pane —— 死 pane 不再永久阻断 30s 零 pane 自动退出。
- 测试: `exited_headless_pane_is_garbage_collected_and_zero_pane_idle_exits`（control_plane_v2.rs,
  订阅 pane_closed(process_exit) + pane.list 清空 + daemon 自动 stop）。

### F5-02(75)｜关停 TOCTOU 门禁
- `insert_pane_and_announce` 落表前锁内复查 `shutting_down` → 当场 `retire_pane`（kill+丢弃）并返回
  `None`; 两个调用方（`handle_pane_spawn`/`spawn_remote_mux_pane`）改 `Option` 并回
  `spawn_failed`（RemoteMux 镜像退休时其 backend 会向远端发 ClosePane）。
- `handle_gui_spawn` 落表前同款复查 → `retire_pane` + 回 `SpawnError`; PTY reader 线程只在成功落表后 spawn。
- GUI 读线程每条消息（PaneInput 除外——Phase 3 后 pane 表已空且它是最高频帧）处理前检查
  `shutting_down`, 为真 break。
- 测试: `insert_pane_refused_and_retired_after_shutdown_begins`、
  `gui_spawn_replies_error_after_shutdown_begins`（server.rs 单元测试）。

### F5-03(75)｜window_id 服务端仲裁
- `ServerState::allocate_gui_window_id`: 请求 id 空闲且不在合成 SSH 段（`0x5353_4857_0000_0000+`）
  → 照用; 冲突 / 0 / 合成段 → 服务端计数器重映射为全局唯一 id。落表、claim、SaveLayout 发送方、
  spawn owner 全部使用实际 id; 实际 id 经 `Snapshot.window_id` 通知客户端。
  （GUI 侧采纳 remap id / 双进程 TransferPane 语义属跨进程协议扩展 → F11/GUI 侧协同, 日志注明。）
- 测试: `gui_window_ids_are_arbitrated_server_side`（单元）; `duplicate_window_ids_are_arbitrated_by_the_server`
  （gui_detach_attach.rs 集成: 双连接同报 id=7, 第二个被 remap 且输出不串窗）。

### F5-04(75)｜ssh_mux 握手 deadline 强制
- `run_ssh_mux_session` Phase A 的 `read_tunnel_frame` 阻塞读移入专用 reader 线程 + channel;
  本线程 `recv_timeout(剩余 deadline)`。超时 / 读错 / reader 消失 → 既有 `fail(...)` →
  `abort_ssh_session` 拨回 `Idle` 可重连; Phase D 改从同一 channel 收帧（读错误=Died）。
  超时后残留 helper 线程阻塞在传输层, writer drop 关流后自然退出。
- 测试: `wedged_remote_handshake_times_out_and_domain_recovers_to_idle`（ssh_domains.rs,
  WedgedTransport=accept 后吞声; 首次 spawn 有界失败, 二次 spawn 触发**新探测**（calls==2）,
  证明域已离开 Connecting——修复前 calls 恒 1 且永久 "still connecting"）。

### F5-06(75)｜控制面鉴权框架（宽松默认）
- 新模块 `auth.rs`: 每 daemon 会话生成 128bit hex token（FNV 混合 pid/纳秒/栈地址, 非密码学级,
  边界是"读不到当前用户文件的进程"; 真正的访问边界仍是用户私有目录 ACL）, 落盘
  `%LOCALAPPDATA%\mica\run\<fnv(endpoint)>.token`（Unix 走 XDG_RUNTIME_DIR/0600）。
- `HelloParams.token`（serde default, 向后兼容）+ `err_code::UNAUTHORIZED`; ctl 与 GUI 两条通道的
  hello 都校验: **server 无 token=框架不生效; supplied-but-wrong 一律拒绝; missing token 仅在
  `MuxConfig::auth_enforced=true` 时拒绝**（默认宽松, 不破坏任何现有客户端）。
  enforced 模式下非 hello RPC 需 `ClientState.authorized`。
- `MuxClient::hello` / `GuiClient::connect` 自动附带 token（签名不变, mica-app 零改动即获得鉴权）。
  SSH 隧道对远端 daemon 的合成 GUI Hello 传 `token: None`（远端 token 本地不可知, 走远端宽松默认——
  跨主机互认留待后续）; stdio proxy 转发的裸 RPC 在 enforced 模式会被拒（文档性限制, 默认不受影响）。
- 测试: `session_token_auth_framework_enforced_and_lenient_default`（control_plane_v2.rs）; 
  `hello_token_framework_lenient_default_and_enforced`、auth.rs 单元测试（roundtrip/唯一性/常数时间比较/路径派生）。

### F5-07(75)｜丢帧如实计数 + resync 有界投递
- `replay_events_to_client`: `replayed` 只计**真正入队**的事件, 失败计 `dropped`, 响应新增
  `"dropped"` 字段（客户端可据此 resync）。`resync_required` 帧改 `send_line_bounded`
  （25 次 × 10ms 重试, 硬上限 250ms, 管道已死也不会挂死 RPC 线程）, 且**只在帧真正入队时**
  才报告 `resync_required: true`。回放/重试均在释放全局锁后进行。
- 测试: `event_replay_counts_only_actually_queued_events`（cap=2 通道, (2,3)/(0,0) 断言）。

### F5-08(75)｜全局锁热路径减负
- tick 屏帧扇出重构: 锁内只做 `alloc_seq + build_frame`（一次 dump_text, surface 在锁内是本质开销）,
  帧被 move 出锁; 锁外单次 `serde_json::to_string(&ScreenFrameEventWire)`（新 wire 结构按引用借用
  帧文本, 消除原 `to_value`+`to_string` 的整帧双重拷贝/双次序列化）, 最后短暂加锁仅 try_send。
- `handle_subscribe_screen` 首帧、`handle_pane_read`（≤128KiB dump + JSON）同样改为"锁内取数据、
  锁外序列化"。
- `feed_pane_output_chunk` 未重构: 其锁内 JSON 均为小字符串（cwd/title 等）, 大头 surface.feed/ring
  维护本质在锁内; 本条主打 128KiB 级路径, 保持最小侵入。行为等价由现有屏帧/订阅测试守护 +
  `screen_frame_wire_shape_matches_rpc_event_encoding`（新编码与旧 `RpcEvent` 编码语义逐字段相等）。

### F5-09(75)｜GUI 读线程与 PaneInput 阻塞写解耦
- 每个 GUI 会话新增专职 input writer 线程 + 有界队列（`GUI_INPUT_QUEUE_CAP=128`）。读线程
  `try_send((pane_id, bytes))` 后立即返回; 阻塞的管道写由专职线程承担, 满管道子进程不再冻结
  本窗 ClosePane/Detach/Spawn。满队丢输入（与远端 `ssh_mux` pane 输入的 try_send 语义一致）。
- 行为等价由既有 GUI 输入回环测试（`gui_detach_preserves_panes...`、`transfer_pane...` 等）守护。

### F5-10(75)｜GUI 归属状态机
- (a) `emit_gui_attach_changed` 删除 `|| window_count <= 1` 抢占臂: `create_window=true`
  （claim=false）的首窗不再接管无主 pane——不再出现"独占接管却收空快照"的隐形 pane;
  pane 保持无主走广播回退, 后续 attach-all 正常认领。
- (b) Hello 之前的 `SpawnPane` 直接拒绝（SpawnError, 文案指明需先 Hello）——不再落到虚假
  `window_id=0` 且永不清算。
- 测试: `create_window_first_attach_does_not_claim_unowned_panes`（单元, 含 claim=true 语义不变）;
  `first_window_with_create_window_true_never_claims_unowned_panes`、
  `spawn_pane_before_hello_is_rejected`（gui_detach_attach.rs 集成）。

### F5-11(75)｜PaneInfo 契约字段 + 入站 CtlRequest
- `ManagedPane.is_focused`（新字段）+ `ServerState.focused_pane`: GUI 在用户聚焦 pane 时发送的
  `GuiToMux::ClearAttention` 作为真实焦点信号（mux_bridge.rs:520 已核实）, `info()` 据实填充
  `is_focused` 与 `is_active`; pane 关闭/移除时清除; 窗口断开时焦点指针衰减。
  `is_quick_terminal` 无来源暂 false、`foreground_process` 无进程枚举能力暂 None
  （mica-mux 未启用 Toolhelp feature, 且 Cargo.toml 在禁改范围）——GUI 侧字段回传归 F11 协同, 注明。
- 入站 `TunnelFrame::CtlRequest`: 记日志 + 回 `CtlResponse(err_code::NOT_IMPLEMENTED)` 错误帧,
  对端 `recv_timeout` 立即失败, 不再静默丢弃（双向 ctl 分发需对等鉴权, 超出本批范围, 注明）。
- 测试: `inbound_ctl_request_answers_not_implemented`、`pane_info_reflects_focus_state`（单元）。

### F5-12(75)｜快照 reconcile 回写
- Hello（attach-all 分支）reconcile 后, 若结果与 `layout_snapshot` 不同 → 锁内更新内存快照,
  锁外 `save_atomic` 落盘（与 SaveLayout 相同的"锁内合并、锁外落盘"次序）: 死窗口条目从
  default.json 移除, 快照与会话状态不再单向漂移。create_window 分支无快照不触发。
- 测试: `attach_reconcile_prunes_dead_window_entries_from_persisted_snapshot`
  （gui_detach_attach.rs: 保存含 801 活窗 + 999 死窗 → detach → 重附 → 磁盘上 999 条目消失、801 保留）。

### F5-13(75)｜daemon 孤儿注册
- 新模块 `orphan.rs`: **复用 mica-app orphan.rs 的注册表约定**——同文件
  （`%LOCALAPPDATA%\mica\pty-sessions.txt`, 7 字段行）、同跨进程命名互斥体
  （`Local\mica-pty-sessions`）、同身份模型（(pid, 创建时间) 双验证, PID 复用永不误杀）。
- daemon spawn 本地 PTY 子进程后登记（owner=daemon pid+创建时间; host 身份记 0/0——mica-mux 未启用
  Toolhelp 快照 feature 且 Cargo.toml 禁改, 沿用"旧版记录只处置 child、永不推断宿主"语义）;
  pane 退休（reaper kill 后）移除记录; `server::start` 起一次性后台 sweep: owner 已死的记录按身份
  击杀 child 并删记录（owner 存活/创建时间不可知/child 身份存疑一律保留——保守规则与 app 一致）。
- **app 侧协同**: app 的启动 sweep 按 owner 存活性清杀条目, 对 daemon 登记的记录天然生效, 无需改
  mica-app; 非 Windows 平台 stub（app 侧 orphan 机制本身即 Windows/ConPTY 专用）。
- 测试: orphan.rs 单元测试（7 字段/旧 4 字段行解析、纯计划面: owner 存活保留 / 死 owner+身份验证
  child 才击杀 / child 复用只删记录 / 未知保留）。

### F5-14｜不修（核验判误报）
- 按核验结论未动 `snapshot.rs` 的 rename 回退（rustc std Windows rename 即
  MoveFileExW(REPLACE_EXISTING), 回退分支不可达, "先删后改名"数据丢失窗口不存在）。

---

## 质量门（最终结果）

- `cargo fmt -p mica-mux -- --check`: **通过**（按范围约束用 `-p mica-mux` 替代全仓 `--all`, 见环境备注）。
- `cargo clippy -p mica-mux --all-targets -- -D warnings`: **通过**（主 target 目录与隔离 target 目录各跑一次均绿;
  期间修复本批自有的 6 条 lint: auth.rs doc 换行、orphan.rs ptr_arg/冗余 matches、server.rs manual_clamp）。
- `cargo test -p mica-mux`: **全绿, TEST_EXIT=0** —— lib 83 + control_plane_v2 12 + gui_detach_attach 9 +
  ssh_domains 5（含本批新增 11 个回归测试）; 此前 lib 中两个 `domain::ssh` 红测属 F4 并发 WIP, 其完成后亦绿。
  说明: 主 target 目录里一个本会话早前被中止的 control_plane_v2 测试进程仍持有旧测试 exe（LNK1104）,
  全量测试在 `CARGO_TARGET_DIR=target-f5` 隔离目录复跑（同代码同门禁）; 主目录 `--lib` 亦单独复跑全绿。
  遗留的挂起测试进程未被强杀（权限未批）, 可由用户按需清理。

## 收尾过程中发现并修复的自有回归（记录在案）

- **tick_once 自死锁**: F5-08 重构初版把 section 2/3 的二次加锁写在了 section 1 外层守卫**尚未释放**的
  同一线程上（std Mutex 不可重入）→ ticker 持锁自锁后全部 RPC 挂死。由 `exited_headless_pane...`
  集成测试暴露（临时诊断脚本定位: pane.list 超时证明 STATE 锁被占, 直接调用 orphan::track_child
  正常返回排除注册表路径）。修复: section 1 结束处显式 `drop(guard)`, 各 section 独立作用域加锁。
  该回归仅存在于本批未提交工作树, 上游从未包含。
- F5-01 测试时序修正: 首版测试 `idle_grace(200ms) < exited_pane_gc(400ms)` — 零 pane 自动退出在 GC
  前先触发（这本身是 F5-01 语义的正确结果: 活 pane 归零即退出, 尸体随进程消亡）, 测试改为
  `gc(250ms) < idle(400ms)` 以完整观察 GC 事件序列。

## 未修条目

- F5-05（核验 50 分, 未达修复线）与 F5-14（核验 25 分, 判误报——rustc std 的 Windows
  `fs::rename` 即 `MoveFileExW(REPLACE_EXISTING)`, 原告知的"先删后改名数据丢失窗口"不存在）。
  `snapshot.rs` 的 rename 回退逻辑未做任何改动。
