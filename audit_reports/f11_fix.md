# F11 修复日志(分块 F11:PTY 桥接 / 事件流 / 渲染接线 / mux 桥接)

修复对象:audit_reports/f11.md 十条发现中核验 ≥75 分的 9 条(F11-01/02/03/05/06/07/08/09/10;F11-04=50 分按任务不修)+ F2 移交的渲染两趟协同任务。

修复日期:2026-12-28
分支:fix/audit-2026-12(基于 dev @ 4076bd6 工作树)

## 文件权限与共享风险说明

- **gui_proto.rs 与 F5 的共享**:任务要求先查 git status/diff。核验发现 F5 已改 `crates/mica-mux/src/gui_proto.rs`(+20/-4,为 `GuiToMux::Hello` 增加 `token` 字段,含 HelloWire/read/write/tests),本修复**全部在其基础上追加**,未回退任何 F5 改动。
- **协议枚举形状被冻结(重要约束,影响 F11-01 设计)**:`server.rs` 对 `MuxToGui`(route_gui_msg,server.rs:3674-3677)与 `GuiToMux`(GUI reader 循环,server.rs:1579-1722)均为**无 wildcard 的穷举 match**,且 server.rs/gui_client.rs/tunnel.rs 归 F5 不可触碰——因此**无法**给 `PaneOutput`/`PaneReplay` 增加 `seq` 字段、无法新增 `RequestReplay`/`PaneOutputSeq` 枚举变体(任何一种都会让 server.rs/gui_client.rs 编译失败)。F11-01 因此按"协议定义先行 + app 侧重同步原语"落地,详见下文。
- 未触碰:server.rs / gui_client.rs / tunnel.rs / app.rs / tabs.rs / input.rs / window_ipc.rs / lifecycle.rs / window.rs / transfer.rs / mica-core 全部(含 surface.rs——等待并行代理期间其短暂处于编译红态,本修复未介入)。

## 逐条修复

### F11-01(75)|mux 丢帧重同步——协议 seq 定义先行 + app 侧重同步原语

- `crates/mica-mux/src/gui_proto.rs`:
  - 新增 `GUI_CHANNEL_VERSION = 2`(协议版本标记,文档写明 daemon 侧协同点);
  - 新增 seq 帧编解码:`TAG_M2G_OUTPUT_SEQ = 0x1A` / `TAG_M2G_REPLAY_SEQ = 0x1B`,载荷 `[u64 pane_id][u64 seq][bytes]`,`write_pane_output_seq` / `write_pane_replay_seq` / `decode_pane_seq_payload`;
  - `read_mux_to_gui` 容忍两个新 tag(折叠回既有 `PaneOutput`/`PaneReplay` 变体,字节原样保留)——**前向兼容**:未来 seq 化 daemon 不会打挂本 app 的 reader;seq 暂止步于解码层(枚举冻结,见上)。
  - 测试:`seq_frames_roundtrip_and_decode_into_plain_variants`(含 legacy 帧共存 + 截断载荷干净报错)。
- `crates/mica-app/src/app/mux_bridge.rs`:
  - `flush_desync_requests()`:对积压丢弃波及的 pane 发 `TransferPane { pane_id, target_window_id: 本窗 }`——在冻结协议下等效"请求重放":daemon(server.rs:1688-1716)会把所有权重指回本窗并路由一次 `PaneReplay`(ring 尾流),app 重放分支重建 Surface 完成重同步。由 F11-09 的丢弃路径实际触发(活代码,非死路径)。
- **daemon 侧协同点(未做,归后续/F5)**:server.rs `route_gui_msg`/`feed_pane_output_chunk` 为 PaneOutput 逐 pane 盖单调 seq 并改用 `write_pane_output_seq`;GUI reader 增加 `RequestReplay` 类消息分支(或 Hello 版本握手字段);app 侧枚举随 F5 的 server.rs match 更新同步加 seq 字段后,drain 即可做逐帧缺口检测。
- 测试:见上(gui_proto);mux_bridge 侧重同步经由 F11-09 的测试覆盖入队/标记面。

### F11-02(75)|尺寸钳制对齐

- `gui_proto.rs`:导出共享钳制常量 `GRID_COLS_MIN/MAX=10/500`、`GRID_ROWS_MIN/MAX=4/200` 与 `clamp_grid()`(与 server.rs:1320 的 daemon 侧同界);测试 `clamp_grid_matches_daemon_limits`。
- `mux_bridge.rs`:
  - `build_mux_pane_state` / `create_mux_pane`:`grid_size` 后立即 `clamp_grid` 再建 Surface / 发送(cols/rows 与 attached 比较自此收敛,不再"恒不等→死循环失配");
  - `resize_pane`:先 `clamp_grid`,再把本地 Surface **修回钳制值**(`tabs.rs::resize_terminal` 以未钳制值先行 resize 了本地网格,该文件归他方代理——mux 分支在此统一收敛,超宽屏 548 列 vs daemon 500 列的永久失配消除),后经 F11-07 的控制通道发送。
- 残余协同点(注明):理想做法是 tabs.rs 的 mux 分支在 `grid_size` 处直接 clamp(其 resize 后的返回值/`terminal.cols` 语义不动);当前实现的代价是每次 resize commit 双写一次 Surface(值收敛,无视觉差异)。

### F11-03(75)|断连静默

- `mux_bridge.rs::drain`:`try_recv` 区分 `TryRecvError::Disconnected` 与 `Empty`;Disconnected 走新增 `mark_mux_disconnected()`:
  - 清 `MUX_CLIENT`(与既有 ServerShutdown 路径 mux_bridge.rs:861 同款,**但不关窗**——用户自决;此后 `is_attached()`=false,新标签按 tabs.rs 既有分支回落本地 ConPTY);
  - 清 `MUX_CTRL_TX` / `MUX_PENDING` / `MUX_DESYNC_PANES`;
  - 每个 mux pane:`writeq.close()`(输入侧不再无声积压;遗留欠账由 F11-10 的 flush_into 作废,`RejectedClosed` 不再造成 30ms 空转)、`input_stage.clear()`、画面注入红色提示行(画面可见,替代不可见的 stderr)、`force_full` 重绘;
  - 不伪造 `exited`:pane 真死与否只有 daemon 知道,伪装退出码会误导 exit/restart 展示(设计取舍,注明)。
- F11-04 相邻事实一并修复(不计分但顺手):`drain` 的 `PaneCreated` 分支 build 失败静默吞帧未动(其根因在 F11-04 的半建 Tabs 结构,50 分不修范围)。

### F11-05(75)|事件闭环

- `mux_bridge.rs`:
  - PaneOutput/PaneReplay 分支:以 `window_ipc::observe_output(t)`(pub(super),直接复用本地路径语义)替代手工 take_title/cwd——发布 CwdChanged / PromptStateChanged / TitleChanged / BadgeChanged 全套,并继承 shell-mark 溢出的 `disconnect_lagged` 一致性保障;
  - PaneExited 分支:补 `events::publish(WatchEvent::PaneExited)`(与本地 `tabs.rs::poll_exits` 同语义);
  - PaneMetaUpdated 分支:badge/title 真变化时发布 BadgeChanged / TitleChanged;
  - PaneCreated 带 pid:`hydrate_snapshot` 记录 `attached.info.pid`(daemon 真实 pid),经新helper `mux_pane_created()`(= `window_ipc::set_owner` + `events::publish(PaneCreated)`)发布;drain 的 PaneCreated 分支同样携带 `pane.info.pid`。
- 协同点(注明):`create_mux_pane` 路径的 pane_created 发布点在 tabs.rs(归他方代理),该路径 pid 仍为 None;progress(Osc 9;4)无对应 WatchEvent 类目,未发布(枚举扩展属 events.rs 公共契约,不在本次范围)。

### F11-06(75)|OSC 52 app 侧消费

- `mux_bridge.rs` PaneOutput/PaneReplay 分支:`t.term.take_clipboard_out().pop()` → `clipboard::set_text(&text)`(与 app.rs:1903 本地路径同款,直接调用既有函数,app.rs 未动)。daemon 侧(server.rs `feed_pane_output_chunk` 亦不消费)协同点注明:daemon Surface 的 clipboard_out 继续积压至 pane 释放,功能闭环以 app 侧为准(daemon 不必做,核验报告同结论)。

### F11-07(75)|UI 线程同步 IPC

- `mux_bridge.rs`:
  - attach 成功即 spawn `mux-ctrl-{window_id}` 后台线程,持有 `GuiSender` 克隆,消费有界(64)`sync_channel`;
  - `send_ctrl()`:UI 线程仅 `try_send`,饱和/断开丢弃 + `CTRL_SEND_DROPPED` 计数日志;
  - 全部控制帧改走该通道:`resize_pane` / `close_pane` / `clear_attention` / `save_current_layout` / `adopt_mux_pane` 的 TransferPane / `create_mux_pane` 的 SpawnPane / `build_mux_pane_state` 的 PaneResize / F11-01 的重同步请求——UI 线程不再触碰 `ConnWriter` 写锁 + 同步 socket 写(daemon 卡顿/大粘贴占锁时 resize/close/保存布局不再冻结 UI)。
- 残余同步点(如实注明):`create_mux_pane` 的应答等待仍同步(`recv_timeout` ≤5s;完全后台化需占位 pane + request_id 回填,涉及 tabs.rs/lifecycle.rs 的 pane_id 契约,超本修复文件权限);`attach` 的 3s 快照等待在 window.rs bootstrap 期,同样未动;`detach()` 末端的 `client.detach()`(shutdown_writer)仍在 UI 线程,属快速系统调用路径。

### F11-08(75)|replay 边界

- `mux_bridge.rs` 新增 `safe_replay_start()`(纯函数,带测试):重放帧先做保守前缀修复再喂——
  1. 首字节为 CSI 参数字节(0x30..=0x3F)、参数段含 `;`、且终止符限定为 `'m'`(SGR final,截断尾流的绝对主形态)/ BEL(纯数字 OSC 尾)/ ESC(干净序列起点)→ 判定截断残段,整段跳过。不认任意 final byte:正文 `"0;title"`(数字;字母)与残段 `"0;t"` 在字节层不可区分,`'m'`/BEL 限定把误伤面压到"正文以 数字;…m 开头"的极小集合,换取解析器误判 SGR/把残段当文本的持久污染;
  2. 落点 UTF-8 continuation byte 对齐(确定性)。
  - 应用后既有 `force_full = true` 全量重绘路径不变;跳过字节数打 eprintln 日志。
- 测试:`safe_replay_start_skips_truncated_csi_tail` / `safe_replay_start_keeps_plain_text_and_esc_heads` / `safe_replay_start_aligns_utf8_boundary`。
- 根治方案(ring 记录最后完整控制序列边界 / 重放改权威 Surface 快照)在 gui_proto/server.rs 侧,注明为 daemon 协同点。

### F11-09(75)|无界积压

- `mux_bridge.rs`:
  - `MUX_PENDING` 有界化:`MUX_PENDING_CAP = 4096`,入队统一走 `enqueue_pending()`——超限时输出/重放帧丢新并记账(`PENDING_DROPPED` 计数 + 每 4096 打点日志)+ 标记 pane 待重同步;生命周期/元数据帧靠逐出最老一帧输出腾位(元数据保真);
  - UI 泵限批:`MUX_PUMP_FRAMES = 1024`,drain 每次最多消化 1024 帧,余量留给下一泵(drain 末尾 `PostMessageW(WM_APP_MUX)` 续泵)——消灭"一次性 drain 全量 feed"的二次长卡,UI 在泵间让出消息循环。
- 协同点(注明):`GuiClient` rx(gui_client.rs:63 `mpsc::channel` 无界)归 F5——改 `sync_channel` + reader 侧计数超限触发重放需动该文件,本次未动;app 侧有界化后,rx 堆积上限仍受 reader 吸收速率约束,注明遗留。

### F11-10(75)|定时器空转

- `pty_bridge.rs::InputStage::flush_into`:队列关闭(`is_closed()` 预检或 `try_push` 锁内复查返回 `PushFlow::Closed`)即作废全部欠账并返回 0——`flush_all_panes`(input.rs,归他方代理、未动)据"暂存空"判无债,timer 8 不再 30ms 无限重武装,欠账不再无声滞留。doc 注明语义变更与理由。
- 测试(pty_bridge/tests.rs):`flush_into_discards_debt_once_queue_is_closed`(真实欠账构造 → 关队 → flush 作废/幂等)。

### 协同任务(F2 移交)|VisibleImage::under_text 两趟绘制

- `render.rs`:绘制路径改两趟——`visible_images()` 排序后按 `under_text()` 拆分:负 z 批次在文本批(`draw_batch_with_offset_and_opacity`)**之前**绘制,非负 z 批次保持文本批之后;同一 RenderPass 按提交序合成即得"文本叠加在图上"。抽取 `draw_image_pass()` 辅助函数(单趟子集绘制,参数与原循环一致:pane_id/stored/dest/scissor/opacity/cw/lh),最小 diff,无图 pane 零开销路径不变。
- core 侧 `VisibleImage::under_text()`(F2 代理已加)未动;其 doc 中"当前该处仍统一在文本后合成"的备注随本修复过时,可由 F2 侧顺手更新。

## 质量门

- **rustfmt**:改动五文件(mux_bridge.rs / pty_bridge.rs / pty_bridge/tests.rs / render.rs / gui_proto.rs)逐文件 `rustfmt --edition 2024` 通过。
- **`cargo test -p mica-app --lib`**:**全绿**(172 passed / 0 failed / 1 ignored;含本修复新增 4 个 mux_bridge 测试 + 1 个 pty_bridge 测试)。期间两次单测失败均为并行代理负载下的时序抖动,复跑即绿:`strip.rs` 动画测试(他方代理 WIP 文件,隔离复跑通过)与一轮 pty_bridge restart 组(隔离复跑 37/37 通过)。
- **`cargo clippy -p mica-app -p mica-mux --all-targets -- -D warnings`**:**本修复全部文件零告警**(gui_proto.rs / mux_bridge.rs / pty_bridge* / render.rs 经 scoped grep 确认 0 条);完整 -D 门当前被 **6 条并行代理(F5)遗留 lint** 挡住,均不在本修复文件集内,等待其归属代理收敛:
  - `auth.rs:17,18` doc list item without indentation;
  - `orphan.rs:262,329` &PathBuf → &Path;
  - `orphan.rs:351` redundant pattern matching(matches! → is_some());
  - `server.rs:763` manual_clamp。
  - 编译本身干净:`cargo check -p mica-app -p mica-mux --all-targets` 通过。
- **`cargo test -p mica-mux --lib gui_proto`**:7/7 通过(含新增 seq 帧往返 + clamp_grid 两测)。
- 并行代理中间态说明:核验期间 mica-core/src/surface.rs(他方)曾短暂编译红(约 01:00),按约定等待重试后自愈,本修复未介入;mux_tray.rs(他方)曾一处 unsafe 中间态阻塞 lib test 编译,复跑时已自愈。
- 本机已知环境红(不计入):ipc OSC 7 继承、ConPTY APC 金丝雀、event_watch——均为环境性,与本修复无关。
