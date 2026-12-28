# Mux 链路遗留项修复日志（审计 8.5：L4–L8）

- 分支: `fix/audit-2026-12`（工作树, 未提交）
- 日期: 2026-12-28
- 输入: `audit_reports/f5_selfreview.md` / `f11_selfreview.md` / `f6_selfreview.md`（遗留项）+ `f5_fix.md`（auth.rs/orphan.rs 现状）
- 范围: `crates/mica-mux/src/**` + `crates/mica-mux/tests/**` + `crates/mica-app/src/app/mux_bridge.rs`（仅 L5 app 侧缺口检测）
- 未运行 git commit/add; frame.rs / docs 为用户 WIP 未触碰

## 范围外说明（如实记录）

- 本工作树存在其他代理的并发 WIP（`mica-app/src/app/tabs.rs`、`mica-core/*`、CI yml 等, 非 本批改动）。
  我执行的 `cargo fmt -p mica-app` 顺带把 `tabs.rs`（并发 WIP）格式化为 rustfmt 合规——纯格式化、无语义改动, 特此报备。
- `handle_gui_spawn` 对 WSL GUI pane 的 `pid` 直接取 `session.child_pid()`（server.rs 原有代码）,
  与 `handle_pane_spawn` 的"WSL pane 不暴露宿主 PID"约定不一致——预存在, 不在本批五项范围, 留观。

---

## L4｜F5-06 鉴权收口（auth.rs / server.rs / control_plane_v2.rs）

1. **enforced 开关**（生产可达）: `auth.rs` 新增
   `auth_enforced_from_env()` / 纯解析器 `enforced_from_env_value()`——
   环境变量 `MICA_MUX_AUTH=enforced`（大小写/空白不敏感）时 daemon 以
   enforced 模式启动: 缺 token 与错 token 的 hello 一律拒绝、未授权客户端
   的非 hello 控制面 RPC 一律拒绝。接线点在 `MuxConfig::default()`
   （main.rs 正是从 default() 构建 config, 即出厂开关）; 显式
   `config.auth_enforced` 仍优先。默认宽松不变, 旧客户端（不带 token）
   继续工作。
2. **token 落盘次序**: `server::start` 中 `write_session_token` 从 `bind`
   **之前**移到 **ctl + gui 两个 listener 都 bind 成功之后**——修前抢绑
   失败（已有 daemon 在跑）的进程会用新 token 覆盖运行中 daemon 的
   token 文件, enforced 模式下合法客户端读到错 token 被拒直到重启。
   如实记录残余窗口: bind 成功到写盘之间（微秒级）连上的客户端会读到
   上一会话的陈旧 token 被拒一次, 重试即恢复。
3. **客户端验证服务端身份——如实结论（不造假安全）**: 在"同用户可读
   token 文件"威胁模型下**本质不可修**: token 的唯一存储是同用户全体
   进程可读的文件, 而抢注者恰属该集合; 任何基于 token 的挑战-应答
   （服务端向客户端证明知晓 token）抢注者同样可计算, 客户端侧的
   "服务端身份验证"退化为"验证某个同用户进程应答了"。结论与所需前提
   （per-logon-session 独占 ACL secret / 管道 DACL / OS 级进程身份绑定）
   已写入 auth.rs 模块文档; 当前真实安全声明: token 关闭的是**跨会话
   错配**（连到陈旧/异代 daemon）, 文件 ACL 仍是同用户攻击者的真边界。

测试:
- `enforced_env_parsing_is_strict_and_lenient_by_default`（auth.rs 单元: 解析器严格性）
- `enforced_auth_refuses_non_hello_rpcs_from_unauthorized_clients`（server.rs 单元: enforced 拒非 hello RPC / lenient 放行）
- `failed_start_does_not_clobber_running_daemon_session_token`（control_plane_v2 集成: 同端点二次启动 bind 失败, token 文件原样）
- 既有 `session_token_auth_framework_enforced_and_lenient_default` 继续覆盖 enforced/lenient 双模式全分支。

## L5｜F11-01 daemon 侧 seq（gui_proto.rs / server.rs / mux_bridge.rs / gui_detach_attach.rs / tunnel.rs）

1. **协议层**: `MuxToGui::PaneOutput` / `PaneReplay` 增加 `seq: u64` 字段
   （0 = legacy 无 seq）。编码按 seq 选 tag: `seq > 0` 走 v2 保留 tag
   `0x1A/0x1B`（`write_pane_output_seq`/`write_pane_replay_seq`）,
   `seq == 0` 走 legacy tag——新 daemon 对旧 reader 的暴露面最小化;
   解码层**保留 seq**（旧 daemon plain tag 解码为 seq=0, 前向兼容）。
   `GUI_CHANNEL_VERSION=2` 文档改为如实描述"v2 已双向落地 + 兼容矩阵"。
2. **daemon 侧盖章**: `ManagedPane.out_seq` per-pane 单调计数器, 每次发射
   （feed 输出/feed 重放/attach 重放/TransferPane 重放）先自增再盖章;
   重放帧因此总带"高于此前所有输出"的新鲜 seq（app 侧重同步锚点）。
   远端 ssh_mux 镜像忽略远端 seq, 以本地计数器重新盖章。
3. **daemon 侧丢弃收敛**（六处 `let _ = try_send`）: `broadcast_gui` /
   `route_gui_msg` / hello 注入（Snapshot+PaneReplay）统一走记账路径
   `GuiDropStats`（内嵌 Mutex, 仅失败路径触锁, 无反向锁序）——每次丢弃
   计数（首计+每 4096 打日志）; **输出流帧（PaneOutput/PaneReplay）丢弃
   额外把 pane 打入 `desynced` 集合**（下次 attach/transfer 重放覆盖,
   成功送达的重放清除标记）; 非输出帧仅计数。
4. **app 侧缺口检测**（mux_bridge.rs, 本批唯一 app 改动点）: 新增
   `MUX_PANE_SEQ` TLS 期望表 + `note_pane_seq` 状态机（首帧建期望 /
   命中前进 / 跳跃判缺口 / 重放帧无条件重锚 / seq=0 永不判缺口）;
   drain 的输出帧分支检出缺口 → `note_seq_gap`（SEQ_GAPS 计数 + 打入
   既有 `MUX_DESYNC_PANES`）→ drain 末尾既有 `flush_desync_requests`
   发 TransferPane-to-self → daemon ring 重放覆盖缺口段。pane 关闭/
   断连/detach/shutdown 清期望表。

测试:
- `pane_output_encode_picks_seq_or_legacy_tag_by_seq`（gui_proto 单元: wire tag 选择形状）
- `seq_frames_roundtrip_and_decode_into_plain_variants`（更新: seq 在解码层保留 / legacy 解码 seq=0）
- `gui_and_mux_frames_roundtrip`（tunnel 单元: seq 帧穿隧道往返）
- `pane_output_frames_carry_monotone_seq_and_replays_continue_it`（server.rs 单元: 盖章严格递增 + 重放延续计数器）
- `gui_channel_overflow_marks_pane_desynced_and_replay_clears_it`（server.rs 单元: 丢弃记账 + desync 标记 + 重放清除）
- `pane_output_frames_carry_monotone_per_pane_seq`（gui_detach_attach 集成: 真实 daemon 逐帧 seq 严格递增且 >0）
- `pane_seq_gap_detector_flags_jumps_and_reanchors_on_replay`（mux_bridge 单元: 缺口状态机全分支）
- `seq_gap_marks_pane_for_desync_resync`（mux_bridge 单元: 缺口→计数→重同步待办）
- attach 重放带新鲜 seq 由 `gui_detach_preserves_panes...` 新断言锚定（replay_seq > 0）。

## L6｜F5-13（domain/wsl.rs 中继入册 + 锁外文件 IO）

1. **WSL/ssh 中继入册**: `PaneBackend` 新增 `orphan_child_pid()`——
   `TunneledPty`（`wsl.exe` / `ssh -tt` 宿主侧中继）与 `Local` 同样返回
   会话子进程 pid, `RemoteMux`（无本地子进程）返回 None。孤儿注册
   （track）与退休移除（reaper remove_child）都改用注册身份; 原
   `child_pid()`（pane info 暴露面, WSL pane 保持不泄漏宿主 PID）不变。
   daemon 崩溃时 WSL 中继不再无人收尸。
2. **文件 IO 移出全局锁**: `insert_pane_and_announce` 签名改为
   返回 `(Option<MicaPaneInfo>, Option<u32 /*orphan child*/>)`,
   锁内只取子进程身份; 三个调用方
   （`handle_pane_spawn` / `spawn_remote_mux_pane` / `handle_gui_spawn`）
   在**释放 ServerState 锁之后**才调 `orphan::track_child`（文件 +
   跨进程互斥 IO 不再占全局锁, 与 F5-08 减负方向一致）。

测试: `orphan_registry_identity_covers_tunneled_relays`（server.rs 单元: 三种 backend 的注册身份/暴露面映射）。

## L7｜F6-03（domain/mod.rs + server.rs）

1. **发现+探测移出 accept 线程**: `server::start` 改用
   `DomainRegistry::new_with_options(false, discover_ssh)`（local + ssh
   hosts + extra_domains 同步注册）, WSL 发现 + 并行探测整体移入后台线程
   `spawn_wsl_discovery`（`mica-mux-wsl-discover`, 预算 ≤2×3s 与发行版数
   无关）, 完成后 `register_discovered_wsl_domains` 逐域注册 + 发
   `domain_state_changed`（进事件环, 晚订阅者可回放）。accept 线程在
   daemon 启动即运行, 冷启动不再有 ~6s 阻塞窗口（GUI attach 3s 预算
   不再被吃）; 窗口期内 `wsl:` 域名 spawn 会得到 `domain_unsupported`,
   域注册后自然恢复。
2. **`domain.reconnect` 重跑 probe**: 新增 `reconnect_wsl_domain`——
   已注册 WSL 域先验存在 → **锁外**跑 `probe_wsl_remote_mux`（有界 3s）
   → 以如实结果重建描述符（probe=true 升级 lossless_reconnect/
   process_inspect, false 降级）+ 翻转域上 pane 为 Connected + 发
   `domain_state_changed`。未注册域先于任何 wsl.exe 调用即回
   `bad_target`（测试保持确定性）。首探超时导致的
   `lossless_reconnect=false` 永久降级不再需要重启自愈。

测试: `wsl_discovery_registers_domains_from_background_results`（注入 fake 发现）+ `wsl_domain_reconnect_reruns_probe_and_updates_capabilities`（注入 fake probe: 升级/降级/未注册三态）。真实 `wsl.exe` 路径由既有 control_plane_v2 的 `domain.reconnect` 集成测试覆盖（本机实跑通过）。

## L8｜F5-11 daemon 侧语义确认（gui_proto.rs / server.rs）

- 确认 daemon 侧已把 `GuiToMux::ClearAttention` 当**权威焦点信号**:
  handler 调 `set_focused_pane`（驱动 `MicaPaneInfo.is_focused`/`is_active`）
  + 清非 sticky attention badge + 发 `badge_changed`。
- 语义契约文档化（两处）: `GuiToMux::ClearAttention` 变体 doc 与
  server.rs handler 注释均注明 **"ClearAttention = 焦点 + badge 清理;
  GUI 必须在每次焦点变化时无条件发送（不得以 pane 带 badge 为门控）,
  否则多数焦点事件到不了 daemon、焦点指针长期陈旧"**（F5-11 审计缺口,
  app 侧接线归另一代理）。
- 行为零改动; 既有 `pane_info_reflects_focus_state` 单元测试继续锚定
  daemon 侧机制。

---

## 质量门（最终实跑, 全绿）

- `cargo fmt -p mica-mux -p mica-app -- --check`: **通过**。
- `cargo clippy -p mica-mux -p mica-app --all-targets -- -D warnings`: **通过（exit 0）**。
- `cargo test -p mica-mux`: **全绿** —— lib **91/91**（83+8 新增）、
  control_plane_v2 **13/13**（12+1 新增）、gui_detach_attach **10/10**
  （9+1 新增）、ssh_domains **5/5**。
- `cargo test -p mica-app --lib`: **187 passed / 0 failed / 1 ignored**
  （基线 183 passed/1 ignored; +2 本批 mux_bridge 测试, 另 +2 为并发代理
  在 tabs.rs WIP 中的新增, 非 本批范围）。

## 遗留/协同点（不在本批）

| # | 内容 | 归属 |
|---|---|---|
| 1 | F5-03: 双进程同报 window_id + 双双 SaveLayout 的持久层互覆已由 re-key 修复, GUI 侧采纳 remap id 仍待接线 | GUI 侧代理 |
| 2 | F5-11: app 侧 ClearAttention 无条件发送接线（本批只定契约与 daemon 侧语义） | GUI 侧代理 |
| 3 | F5-07: ctl 通道 `emit()`/屏帧 try_send 静默丢弃仍无计数（本批只收口 GUI 输出流路径, 与 L5 范围一致） | 后续批次 |
| 4 | `handle_gui_spawn` WSL pane 的 `pid` 暴露宿主 PID（与 `handle_pane_spawn` 约定不一致, 预存在） | 后续批次 |
| 5 | enforced 模式的跨主机（ssh 隧道合成 hello `token: None`）互认 | 后续批次 |
