# F11 自审(PTY 桥接/事件流/mux 桥接 修复执行审查)

- 分支 fix/audit-2026-12(基于 dev @ 4076bd6 工作树);自审日期 2026-12-28
- 审查对象:`git diff HEAD` 中 app/{mux_bridge,pty_bridge,render}.rs 与 mica-mux/gui_proto.rs 的 F11 修复 + F2 移交的负 z 两趟渲染
- 方法:逐条回读当前代码,含 daemon 侧协同点实况(server.rs / gui_client.rs);门禁实跑
- 结论速览:**闭合 4(F11-05/06/09/10)+ F2 两趟渲染;部分闭合 4(F11-01/03/07/08);F11-02 修复逻辑正确但引入 P0 双借回归(判 未闭合,需返工)**;门禁全绿(编译/测试/clippy 均不含运行时双借路径)

---

## F11-01(75,mux 丢帧无重同步)| 部分闭合(app 侧盲重同步环已活;daemon 侧静默丢弃仍不可检测)

**已落地:**
- gui_proto.rs:seq 帧编解码 `TAG_M2G_OUTPUT_SEQ=0x1A`/`TAG_M2G_REPLAY_SEQ=0x1B`(`write_pane_output_seq`/`write_pane_replay_seq`/`decode_pane_seq_payload`,`[u64 pane_id][u64 seq][bytes]`)+ `read_mux_to_gui` 对两 tag 前向兼容折叠回 PaneOutput/PaneReplay(字节原样)+ 回归测试(seq 往返/legacy 共存/截断干净报错,实跑 7/7 绿)。
- app 侧重同步原语:`enqueue_pending` 丢弃时 `note_pending_drop` 把 pane 打入 `MUX_DESYNC_PANES`(mux_bridge.rs:216-243);drain 末尾 `flush_desync_requests`(mux_bridge.rs:248-265)对每个 pane 发 `GuiToMux::TransferPane{pane_id, target_window_id: 本窗}`。
- **盲检测触发机制(任务问点)已亲验可行**:不依赖 daemon seq——触发源是 app 侧 MUX_PENDING 溢出(4096 帧)这一**本地确定性事件**;daemon 侧 server.rs:1684-1716 的 TransferPane handler 亲读确认:`target_connected` 判定本窗在 gui_clients 中即真 → `pane.window_id` 重指 + `gui_attached=true` → ring 非空即 `route_gui_msg(PaneReplay)` → app 重放分支重建 Surface(配 F11-08 前缀修复)= 真实发生的重同步,非死路径。

**未闭合(均为声明过的 F5/server.rs 协同点,当前仍缺):**
- server.rs 的静默丢弃点原样:602-629(broadcast/route `let _ = try_send`)、1253/1294/1300-1301(Snapshot/PaneReplay 注入)——daemon 1024 槽打满的丢帧**无 seq 无法被 app 察觉**,这条向量依旧存在(f11_verify 已证 rx 无界挡住了"UI 慢→通道满",实际需 reader 线程自身停顿,概率进一步压低)。
- `GUI_CHANNEL_VERSION=2` 仅是文档性常量,**未随 Hello 传输**(Hello 无版本字段);seq 在解码层被丢弃,app 无法做逐帧缺口检测(枚举形状被 server.rs 穷举 match 冻结)——协议"定义先行"成立,"检测先行"不成立。
- 残余行为观察(非阻塞):(a) 持续洪峰下重同步可能空转——replay 帧在 MUX_PENDING 满时按输出帧"丢新"策略被丢 → 再次标记 desync → 下一泵再请求,每泵每 pane 至多一次,有界但存在抖动;(b) 重放重建 Surface 会把 app 侧 scrollback 回退到 ring 尾 512KB(与既有 attach 语义同权,记录)。

## F11-02(75,尺寸钳制不对称)| **未闭合——修复逻辑正确,但引入 P0 双借 panic 回归**

**逻辑部分正确:**
- gui_proto.rs 导出 `GRID_COLS_MIN/MAX=10/500`、`GRID_ROWS_MIN/MAX=4/200` + `clamp_grid`(与 server.rs:1320-1321 同界,测试锚定);`build_mux_pane_state`(mux_bridge.rs:368-369)、`create_mux_pane`(641-642)、`resize_pane`(697)三处钳制 → `(cols,rows) != attached` 判定收敛,死循环失配消除;`resize_pane` 把本地 Surface 修回钳制值的思路正确(收敛代价 = 每次 commit 双写一次 Surface)。

**P0 回归(亲验,证据链完整):**
- `resize_pane`(mux_bridge.rs:698-719)新增 `TABS.with(|tabs| { let mut guard = tabs.borrow_mut(); … })` 无条件重入 TABS 写借用。
- 其**唯一生产调用点**是 `tabs.rs:64` `resize_terminal` 的 mux_backed 分支;而 `resize_terminal` 的全部热路径调用方**都持有存活的 `tabs.borrow_mut()`**:
  - render.rs:534/539(draw_frame 的 `TABS.with(|tabs| { let mut guard = tabs.borrow_mut(); … for pane in active.panes.iter_mut() … resize_terminal(t, rect) })`);
  - tabs.rs:108(resize_all_grids 的 `tabs.borrow_mut().iter_mut()` 循环内);
  - tabs.rs:424(`guard = tabs.borrow_mut()` 后逐 pane 调用)。
  - (quickterm.rs:673/1130 走 QT.with 不借 TABS,且 QT pane 非 mux_backed,不触该分支。)
- 后果:mux 模式下**任何一次真实网格几何变化**(WM_SIZE、DPI 变更、条高变化、分屏拖拽 commit、动画终态切换)→ `RefCell` 双借 → `BorrowMutError` panic → 穿过 wndproc `extern "system"` 边界 abort。这正是 F10-02/03 同族的"borrow_mut 域内重入",且触发面是 mux 用户的常规操作。门禁测不出来(lib 测试不覆盖 attach + resize 组合),实跑测试全绿掩盖了它。
- **所需返工**(最小改法):把"本地 Surface 修回钳制值"上移到 `resize_terminal`(tabs.rs,mux 分支已持 `&mut Terminal`,直接 `clamp_grid` 后对 terminal 二次 resize 即可),`resize_pane` 退回纯 `clamp + send_ctrl`(签名可改收钳制后值);或 `resize_pane` 改收 `&mut Terminal` 参数。严禁在 TABS 借用域内再进 `TABS.with(borrow_mut)`。

## F11-03(75,断连静默)| 部分闭合(收尾机制正确;触发链有缺口——空闲期 daemon 死亡时永远不会触发)

**已闭合部分(mux_bridge.rs:1180-1213 `mark_mux_disconnected`):**
- drain 的 `try_recv` 区分 `Disconnected`(872-876)→ 清 MUX_CLIENT/`MUX_CTRL_TX`/`MUX_PENDING`/`MUX_DESYNC_PANES`;每个 mux pane `writeq.close()`(输入停用,欠账由 F11-10 首拍作废)+ `input_stage.clear()` + 注入红色提示行(画面可见,替代不可见 stderr)+ `force_full` 重绘;不伪造 `exited`(设计取舍已注明)。借用安全:draw_frame 调用时 for 语句的 borrow_mut 临时已随语句结束释放,无重入。
- `is_attached()` 随 MUX_CLIENT 清位 → 新标签按 tabs.rs 既有分支回落本地 ConPTY。

**触发链缺口(关键,亲验):**
- `gui_client.rs:67-75` reader 线程 `while let Ok(Some(msg)) = read_mux_to_gui(&mut br)`——EOF/解析错时**直接退出循环,不调 on_frame_wake**(该文件归 F5,本修复未动);`WM_APP_MUX` 的全部投递点只有两处:mux_bridge.rs:280(reader 每帧 wake)与 1181(drain 续泵)。drain 仅由 WM_APP_MUX 驱动(app.rs:2305)。
- 推论:daemon 在**无在途帧的空闲期**被杀 → reader 静默退场 → 无人再投 WM_APP_MUX → drain 永不执行 → `mark_mux_disconnected` 不会运行 → 画面冻结、输入静默拒(RejectedClosed)的原状**原样保留**。只有"死时恰有帧在途"(最后一次 wake 引发的 drain 能看到 Disconnected)或用户后续动作(create_mux_pane 报错弹窗、迁移等)才间接触发。审计原条目的主场景(daemon 崩溃)在空闲会话下恰恰落入缺口。
- **所需补线**:gui_client.rs reader 循环退出后补一次 `wake()`(F5 协同,一行);或 app 侧复用既有 WM_TIMER 3 每秒拍(无条件武装)做一次廉价健康检查(`is_attached()` 时调 `drain(hwnd)` 或直接查 `c.try_recv()==Disconnected` → `mark_mux_disconnected()`)。

## F11-05(75,mux pane 事件缺失)| 闭合(app 侧;一个声明过的协同点)

- PaneOutput/PaneReplay 分支:`window_ipc::observe_output(t)`(pub(super),window_ipc.rs:381)替代手工 take_title/cwd——亲读确认其发布 CwdChanged(384-393)/PromptStateChanged(shell mark + prompt_state 双路)/TitleChanged/BadgeChanged + shell-mark 溢出 `disconnect_lagged`(382-383)全套,与本地路径同一函数同一语义;`&& is_active_pane` 只门控 tab.title 写入,事件发布不受影响(后台 pane 也发)。
- PaneExited:events::publish 补齐(mux_bridge.rs:1041)。PaneClosed:既有 `window_ipc::pane_closed`(1056)完好。
- PaneMetaUpdated(1096-1114):badge/title 真变化才发布(与 observed_title/badge 比较门控,避免 watch 噪声)。
- PaneCreated 带 daemon 真实 pid:`mux_pane_created`(585-601,= set_owner + publish)+ hydrate(557-568,`pid_by_pane` 记录 `attached.info.pid`)+ drain 的 PaneCreated 两个建 pane 分支(983-995/1006-1015)。
- 协同点(如实):`create_mux_pane` 路径的发布点在 tabs.rs(779/874/1205 走 `window_ipc::pane_created`,pid 恒 None),未动;progress(OSC 9;4)无 WatchEvent 类目未发布——均已在 fix 日志声明,非新问题。
- 回归观察:重放路径经 observe_output 重发旧 title 事件(有 observed_title 门控,同值不重发,无噪声);重放中旧 OSC 9 通知会在新 Surface 上重新触发 BadgeChanged attention(stale badge,与 F11-06 同类,见回归节)。

## F11-06(75,OSC 52 双端不消费)| 闭合(app 侧;带一个真实副作用回归,见回归节)

- mux_bridge.rs:935-938:PaneOutput/PaneReplay 分支 `t.term.take_clipboard_out().pop()` → `clipboard::set_text(&text)`,与 app.rs:1903 本地路径同款;daemon 侧不做的决策与核验报告结论一致(fix 日志如实注明)。

## F11-07(75,UI 线程同步控制面)| 部分闭合(主路径全部后台化;三个残余同步点为声明的文件权限约束)

- `spawn_ctrl_thread`(130-160):attach 成功即起 `mux-ctrl-{window_id}`,有界 sync_channel(64) 消费,`GuiSender::send` 全在后台线程;`send_ctrl`(163-177)UI 线程仅 `try_send`,饱和/断开丢弃 + `CTRL_SEND_DROPPED` 计数日志。
- 接线覆盖(逐一核对 diff):resize_pane / close_pane / clear_attention / save_current_layout / adopt_mux_pane 的 TransferPane / create_mux_pane 的 SpawnPane / build_mux_pane_state 的 PaneResize / F11-01 重同步请求——UI 线程不再碰 `ConnWriter` 写锁与同步 socket 写。
- **排队语义(任务问点)**:控制帧之间 FIFO 保序(sync_channel);SpawnPane → PaneResize 的先后靠同一 FIFO 保证;resize/latest-wins 幂等,饱和丢帧由下次同类调用兜底。两个如实缺口:(a) `ClosePane` 被丢则 daemon 侧 pane 存活且**无重试**——本地标签已关,daemon 留孤儿 pane(可再附着,不崩;与修前 `let _ = send` 的失败语义同类,面略宽);(b) detach() 先清 `MUX_CTRL_TX` 再 `client.detach()`,刚入队未写出的帧(如紧邻的 ClosePane)可能与 shutdown_writer 竞争丢失——同为孤儿 pane 类残余,非崩溃。
- 残余同步点(修前即在,fix 日志如实声明):create_mux_pane 应答等待 `recv_timeout` ≤5s、attach 3s(window bootstrap 期)、detach 末端 `client.detach()`(shutdown_writer 快速系统调用)。

## F11-08(75,replay 截断尾流)| 闭合(app 侧保守修复;根治仍为 daemon 协同)

- `safe_replay_start`(mux_bridge.rs:1222-1260):仅对 is_replay 帧应用(925-937,输出流帧原样喂,正确);CSI 参数字节段(0x30..=0x3F)含 `;` 且终止符限定 `'m'`/BEL/ESC 才整段跳过,32 字节窗,超窗保守放行;ESC 终止保留 ESC 本体(`i = end`);UTF-8 continuation 对齐确定性。三组测试覆盖截断 SGR/BEL 尾/正文字母盲区/明文放行/超窗。
- **'m' 限定误伤面(任务问点)**:真实 payload **恰好以** 参数字节起头 + 含 `;` + 32 字节内出现 `'m'`/BEL/ESC 即被吃——如 `echo 38;5;196m` 的输出落在 ring 丢头后的起点(日志/文档输出可构造),最多误跳 32 字节真实文本,仅发生在 replay 首帧起点,无状态污染;反方向(残段含字母如 `0;title\x07`)按正文放行(测试明示该盲区),危害退化为残余文本显示。权衡已文档化,可接受。
- 残余(声明):根治(ring 记录最后完整控制序列边界 / 重放改权威 Surface 快照)在 gui_proto/server.rs,未做。

## F11-09(75,无界积压)| 闭合(app 侧;rx 无界为 F5 协同点)

- `MUX_PENDING_CAP=4096` + `enqueue_pending`(186-216)统一入队:超限输出帧丢新 + `PENDING_DROPPED` 计数 + pane 标记 desync;生命周期/元数据帧逐出**最老一帧输出**腾位保真(测试覆盖三态)。容量上界 ≈ 4096×8KB ≈ 32MiB,有界成立。
- 泵限批:`MUX_PUMP_FRAMES=1024`,drain 每轮最多消化(858-876:pending 取 1024,rx 溢出部分回 enqueue_pending),末尾 pending 非空即 re-post WM_APP_MUX(1181)——"一次性全量 feed"二次长卡消除,UI 在泵间让出消息循环。
- **用户可见性(任务问点)**:丢弃的用户可见恢复 = desync 标记 → TransferPane 重放 → 画面重建(可见自愈);计数/日志仅在 stderr(GUI 进程不可见,纯诊断面)。即"丢帧对用户不可见但可自愈,审计线索在日志"——符合预期。
- 残余(声明):`GuiClient` rx(gui_client.rs:63 mpsc 无界)归 F5 未动——UI 停滞期内存尖峰仍由 reader 吸收速率决定,app 侧有界化只封了 MUX_PENDING 与单帧 feed 两个口。

## F11-10(75,定时器空转)| 闭合

- `pty_bridge.rs` `InputStage::flush_into`:关队预检(`is_closed()` → clear + 返回 0)+ 锁内复查 `PushFlow::Closed` 同样作废(覆盖预检与加锁间的竞态);返回 0 → `flush_all_panes`(input.rs 未动)判无债 → timer 8 撤销,欠账不再无声滞留。测试 `flush_into_discards_debt_once_queue_is_closed` 构造真实欠账 → 关队 → 作废/幂等全锚定。语义变更(旧契约"作废由换代 clear 负责")已在 doc 注明理由,重启/mux 迁入路径的显式 clear 均不受影响。与 F11-03 组合(断连关队 → 首拍作废)成立。

## F2 移交:负 z 两趟渲染 | 闭合

- render.rs:1062-1119:`has_images()` 才取 `visible_images()` 并按 `(z_index, placement_id)` 排序;`draw_image_pass`(1136-1163)按 `under_text()` 过滤单趟子集,参数(scissor/offset/opacity/cw/lh)与原循环一致;负 z 批在 `draw_batch_with_offset_and_opacity`(文本)之前、非负 z 批在其后,同一 RenderPass 提交序合成。core 侧 `VisibleImage::under_text()`(graphics.rs:78)在位。无图 pane 零开销路径(`visible=None` 两次跳过)保持。

## 回归检查汇总

1. **P0(必须返工)**:F11-02 的 `resize_pane` TABS 双借——mux 模式任意窗口/网格 resize 即 panic→abort(证据见 F11-02 节)。这是本次全部 F10/F11 修复中唯一新引入的崩溃级缺陷。
2. **F11-06 副作用**:重放帧(replay/attach/transfer/F11-01 resync)把 ring 尾流里**旧** OSC 52 重新喂进 Surface → `take_clipboard_out` → `set_text`——重附着/重同步会用陈旧内容**覆盖用户当前剪贴板**;同类:旧 OSC 9 通知重放后重新点亮 attention badge。建议:replay 分支消费 `take_clipboard_out`/`take_notifications` 但**丢弃不入系统剪贴板/不发布**(或仅对齐本地路径:本地无 replay 无此题)。
3. F11-07:ClosePane 丢弃(饱和/断开)→ daemon 孤儿 pane,无重试;detach 与 ctrl 线程的窄竞争窗口。均为既有 `let _ = send` 失败语义的近亲,记录不阻塞。
4. F11-09 丢弃可见性:自愈可见(重放),日志不可见(GUI)——已在上文定性,可接受。
5. resize_terminal 每次 mux resize commit 双写本地 Surface(收敛代价,值一致无视觉差异)——随第 1 条返工一并保留或消解。
6. 事件流:F11-05 后 mux pane 进入 watch 全类目,`disconnect_lagged` 一致性保障随 observe_output 继承——无顺序问题(全部在 UI 线程 drain 内串行 publish)。

## 门禁(实跑)

- `cargo test -p mica-app --lib`:**182 passed / 0 failed / 1 ignored**。
- `cargo clippy -p mica-app --all-targets -- -D warnings`:**通过**。
- 附加:`cargo test -p mica-mux --lib gui_proto`:**7/7 通过**。
- 注意:门禁**不覆盖**第 1 条回归(无 attach+resize 组合测试)——双借是运行时 panic,编译/clippy/现有测试均无法发现,需按 F11-02 节返工后补一条 mux resize 路径的结构性回归测试。

## 未接线/协同点精确清单(当前行号)

| 点 | 归属 | 现状 |
|---|---|---|
| F11-02 resize_pane 双借返工(tabs.rs:64 → mux_bridge.rs:698-719) | F11 本块 | **P0,必须返工** |
| F11-03 断连触发缺口:gui_client.rs:67-75 reader 退出不 wake;或 app 侧 WM_TIMER 3 健康检查 | F5 协同 / F11 | 未接 |
| F11-01 daemon seq 盖章 + RequestReplay 分支;Hello 版本握手;server.rs 602-629/1253/1294/1300-1301 静默丢弃 | F5 协同 | 未接(协议定义已先行) |
| F11-09 rx 有界化(gui_client.rs:63) | F5 协同 | 未接 |
| F11-07 残余同步:create_mux_pane ≤5s recv、attach 3s、detach shutdown_writer | 文件权限约束 | 声明保留 |
| F11-05 create_mux_pane 路径 PaneCreated pid=None(tabs.rs:779/874/1205) | tabs.rs 归属代理 | 未接 |
| F11-06 replay 重放旧 OSC 52 覆盖剪贴板(副作用回归) | F11 本块 | 建议修 |
| F10-07 四覆写点 + TITLE_SNAP(见 f10_selfreview) | F9/F11/render 归属 | 未接 |
