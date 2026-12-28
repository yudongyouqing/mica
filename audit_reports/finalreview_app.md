# finalreview_app.md — app 侧终审返工（R 清单）与遗留修复（L13）只读自审

- 分支:`fix/audit-2026-12`(HEAD = c27f475,R 项已入 83778a8 等修复提交;L13 为工作树未提交改动)。
- 审查日期:2026-12-28。只读自审,未改任何业务代码。
- 范围说明:工作树中 `mux_bridge.rs` +152 / `server.rs` / `gui_proto.rs` 的未提交改动属并行代理(L5 seq 逐帧盖章,与 F11-01 daemon 侧协同),非本次审查对象,但门禁按工作树现状实跑。

## 门禁实跑(2026-12-28)

| 门禁 | 结果 |
| --- | --- |
| `cargo test -p mica-app --lib` | **通过**:187 passed / 0 failed / 1 ignored,exit 0 |
| `cargo clippy -p mica-app --all-targets -- -D warnings` | **通过**:exit 0,零告警 |

## 逐项结论

### R1 resize 钳制上移 + resize_pane 纯化 — **通过**

- `tabs.rs::resize_terminal`(tabs.rs:49-79):钳制只在 `mux_backed` 分支(tabs.rs:54-58,`mica_mux::gui_proto::clamp_grid`);**钳制值**用于等值早退(tabs.rs:59)、落本地网格 `terminal.cols/rows`(62-63)、`term.resize(ScreenSize::new(cols, rows))`(64-66),再发送已钳制值(71-72)。超宽屏/小字号失配在本地即修回,与 daemon 同界(`GRID_COLS_MIN/MAX=10/500`、`GRID_ROWS_MIN/MAX=4/200`,gui_proto.rs:43-49;`clamp_grid_matches_daemon_limits` gui_proto.rs:1143 锚定)。
- 非 mux 路径行为不变:不钳制,`terminal.session.resize`(tabs.rs:73-74)。
- `mux_bridge::resize_pane`(mux_bridge.rs:762-769):纯 clamp+send_ctrl,零 TABS 触碰;对已钳制值再钳一次幂等无害。热路径调用方 draw_frame/resize_all_grids 均持 `borrow_mut` 调 `resize_terminal`,resize_pane 无再借。
- 测试判别力:**真实**。`resize_pane_does_not_reenter_tabs_borrow`(mux_bridge.rs:1361-1368)持 `TABS.borrow_mut()` 直调 `resize_pane(0, 600, 300)`(超界值同时走钳制分支);TABS 是同线程 `RefCell`,函数体内任何 `TABS.with` 再借即 `BorrowMutError` panic → 测试红。结构性回归锁成立。

### R5 drain replay 分支不消费剪贴板/事件 — **基本通过,1 项残余(P3)**

- replay 分支干净重建 Surface(mux_bridge.rs:975-993:新 Surface + cell metrics/palette/clipboard provider,`row_insts` 清空、`force_full`),`take_clipboard_out` 与 `observe_output` 都在 `if !is_replay`(mux_bridge.rs:1003-1019)内 → replay 帧确实不消费。
- 正常输出帧行为不变:非 replay 帧照旧消费 OSC 52 → `clipboard::set_text`(1004-1006)+ `observe_output` 发布 Cwd/Prompt/Title/Badge(1012-1018,含 pinned 守卫)。`take_pty_writes` 双分支都消费(997)✓。
- 重放后标题来源确实覆盖:attach Snapshot 元数据 → `build_mux_pane_state` 落 `observed_title`(mux_bridge.rs:499);后续变更走 `PaneMetaUpdated`(mux_bridge.rs:1180-1190)。`t.observed_title` 不因 Surface 重置而丢。
- **残余(P3,推迟消费而非消除)**:replay 喂入的字节仍进入新 Surface 的 `clipboard_out`/notifications/title 队列(core surface.rs:144/206,OSC 52/9 无条件解析);这些排队项在**下一个正常输出帧**被 `take_clipboard_out().pop()`(mux_bridge.rs:1004)与 `observe_output`(1012)消费——历史 OSC 52 覆盖用户剪贴板 / OSC 9 点亮 stale badge 的危害被推迟一帧,attach 后紧接输出帧即触发。daemon ring 存原始字节、无 OSC 消毒(snapshot.rs/server.rs 无剥离逻辑)。建议:replay 分支 feed 后排空 `take_clipboard_out`/`take_notifications`/`take_title`(丢弃),或 daemon 侧重放前剥离 OSC 52/9。触发面窄(ring 尾含 OSC 52/9 + attach/transfer/resync),不阻塞。

### R6 标题 pin 五点接线 — **接线齐,1 项次序不一致(P3)**

五点全部在位,守卫均调 `pinned_title_of_tab`(只读 TITLE_PINS 独立 TLS,借用域内调用安全):

1. app.rs OSC 覆写:app.rs:1982-1984(tab.title)+ 1986(窗口标题 TITLE_LOCK 优先);
2. mux_bridge PaneOutput/Replay(非 replay):mux_bridge.rs:1016;
3. mux_bridge PaneMetaUpdated:mux_bridge.rs:1188;
4. window_ipc read-text:window_ipc.rs:828-831(`t` 借用先结束再写 tab.title,注释在 826);
5. render.rs TITLE_SNAP display 闭包:render.rs:295-299。

- display 闭包在 `any` 比较(304)与 `extend` 重写(312)两处为**同一闭包**,一致性由构造保证 ✓。无借用问题残留 ✓。
- **问题(P3)**:pin 与 TITLE_LOCK 的次序三处两样——render.rs 代码 = `TITLE_LOCK > pinned > tab.title`(296-298);strip.rs `tab_title_safe` = `pinned > TITLE_LOCK > tab.title`(strip.rs:705-714,注释同);**render.rs 自己的注释(293-294"优先显示重命名锁定值(pinned),其次全局 title 锁")与代码相反**。后果:TITLE_LOCK(`settings.title`)与用户重命名 pin 同时存在时,strip 标签(走 TITLE_SNAP,render.rs:816 绘制)显示全局锁名,命令面板/导出(走 tab_title_safe,input.rs:769)显示 pin 名——同一标签两处显示不一致,且注释误导后续维护。建议统一为 pinned > lock(strip.rs 语义)。影响面:仅双锁并存场景。

### R7 warn_if_paste_rejected 段外提示 — **通过**

- 定义带前提注释:input.rs:93-95("调用前提:TABS 借用已还")。
- 调用点核实为**三处**(任务书"四处"更正:第四处为函数定义):
  1. app.rs:968(Ctrl+V/contextual_paste):`outcome` 在 TABS.with 闭包内经 `paste_text_to_tab` 收集(963-967),闭包释放后消费 ✓;
  2. app.rs:1608(WM_RBUTTONDOWN 右键粘贴):`paste_outcome` 同款,闭包外消费(1596-1607 收集,1608 消费)✓;
  3. input.rs:659(execute_action):TABS.with `});` 之后消费 ✓(与 tabs.rs split_pane 段外 warn_box 同纪律,tabs.rs:804-813)。
- 其余 warn_box/MessageBoxW 调用点均在借用域外或后台线程:update.rs:977(后台线程,SAFETY 注释明示)、input.rs:684(reopen_tab 段外)、tabs.rs:1183(start_tab_with_shell 函数入口,调用方均段外)。

### R12 handle_cli 先 register_ui_thread 再分发 — **通过,附注**

- lib.rs:34-35:`app::crash::install()`(SEH filter + panic hook)→ `register_ui_thread()`,先于 args 解析(36)与 match 分发(46)。`--panic-test`(lib.rs:128-130)panic 时主线程已登记 → 走致命分支落 dmp,crash 集成测试可断言 ✓。
- 副作用核实:`register_ui_thread` 仅把当前 ThreadId 加入 `UI_THREADS` HashSet(crash.rs:42-44),幂等;GUI 路径 window.rs:709/1005/1295 重复登记无冲突;未登记线程(后台)判定不受影响(crash.rs:271-279 测试锚)。CLI 子命令线程语义无功能性副作用。
- **附注(已预期,可接受)**:CLI 路径(`mica list/send/...`、`mux serve`)main 线程此后判为 UI,panic 走致命分支 = txt + dmp + **模态 MessageBoxW**(crash.rs:191-221;`MICA_CRASH_NOPROMPT=1` 可抑制,207-211)。此前后台分支只写 txt 不弹框。CLI panic 本即真 bug + 短命进程,dmp 收益大于弹框滋扰;自动化/CI 环境需带 NOPROMPT 环境变量。

### L13 GUI 显式焦点上报 — **通过,2 项残余(P3/记录项)**

- 核心 `report_active_pane_focus`(tabs.rs:596-617):先在短 `borrow()` 作用域取活跃 pane(597-603,`mux_backed` 才参与),**发送在借用外**(609);无条件 `mux_bridge::clear_attention`,与 badge 解耦,符合设计。
- 去抖哨兵:`FOCUS_REPORTED_PANE`(tabs.rs:578-582,u64::MAX = 未上报;pane id 自 1 递增不相撞);`focus_report_pending` 纯函数五分支测试锚(tabs.rs:1652-1664);空池复位冒烟(tabs.rs:1668-1675)。焦点离开 mux pane 复位、回切重报的语义正确(612-614)——daemon 焦点指针中间被改写的场景被覆盖。
- 接线点逐一核对,**全部在 TABS 借用之外**:
  - tabs.rs 七处:switch_tab(1332)、focus_neighbor(683)、jump_next_attention(736)、close_pane_action(797)、close_tab(1501)、install_tab(1297)、split_pane_install(860)——均在对应 `TABS.with` 块闭合之后;
  - app.rs 四处:WM_ACTIVATE(813,**仅 active 分支内**,810-816 ✓)、raw-rects 点击(1211,`});` 后)、WM_LBUTTONDOWN(1277)、WM_LBUTTONDBLCLK(1762)——均在借用域外。
- 键盘切 pane 无漏:input.rs execute_action 委托 switch_tab/close_pane_action/focus_neighbor/jump_next_attention/close_tab(input.rs:831-864),全部命中已接线函数。
- daemon 发起的焦点变更(mux_bridge.rs:614/1204 FocusPane、1061 split)不需回声上报,设计正确。
- **重复上报(无害,记录)**:app.rs 点击路径闭包内已有 badge 条件的 `window_ipc::clear_attention(t)`(app.rs:1225 附近,该函数持 `&mut Terminal` 不再借 TABS,window_ipc.rs:353-368),闭包外 report 又发一帧无条件 ClearAttention——badge 在场时同 pane 双帧。daemon 侧幂等,无危害。
- **漏报残余(P3)**:IPC/CLI 发起的焦点转移未接线——`split_pane_with_options`(tabs.rs:947 新 pane 聚焦;目标=活跃标签时不经 switch_tab → 不上报)、IPC close-pane(window_ipc.rs:590 clamp)、IPC zoom(window_ipc.rs:704 `focused = pos`)、break-pane(window_ipc.rs:777 / tabs.rs:531)。哨兵设计保证下一次焦点转移/窗口激活自愈(活跃 pane 变化 ≠ 哨兵即补报),但期间 daemon `is_focused/is_active` 停留旧 pane。leftover_app_ci.md"未接线项"表只列了 badge 条件门,未列这四点,交接清单不完整。

### 回归面 — **通过**

- warn_box / MessageBoxW 全量调用点核验:无借用域内弹窗(见 R7 节)。
- 借用域内再借核验:R6 各覆写点调用的 `pinned_title_of_tab` 只读 TITLE_PINS;`window_ipc::clear_attention(t)` 持 `&mut Terminal` 参数不触 TABS;`pane_created` 只 set_owner + publish(window_ipc.rs)。
- 并行代理未提交的 mux_bridge L5 代码(`note_pane_seq`/`note_seq_gap`/`MUX_PANE_SEQ` 三处清理)触自有 TLS,均在 TABS.with 之外调用;`PaneClosed`/`mark_mux_disconnected`/`detach` 的 map 清理都在 TABS 块前。无新增借用域内弹窗或再借。
- 本次工作树未含 window_ipc.rs / input.rs / render.rs / strip.rs 改动(均保持 HEAD 态)。

## 问题汇总(均不阻塞,建议后续小 PR)

| # | 级别 | 位置 | 内容 |
| --- | --- | --- | --- |
| 1 | P3 | mux_bridge.rs:1003-1019 + core surface.rs | R5 残余:replay 喂入的 OSC 52/9 进入新 Surface 队列,下一正常帧延迟消费,陈旧剪贴板覆盖/stale badge 危害推迟而非消除;建议 replay 后排空队列 |
| 2 | P3 | render.rs:293-299 vs strip.rs:705-714 | R6:pin 与 TITLE_LOCK 次序三处两样,render.rs 注释与自身代码相反;双锁并存时 strip 与面板/导出显示不一致;建议统一 pinned > lock |
| 3 | P3 | tabs.rs:947/531、window_ipc.rs:590/704/777 | L13 漏报残余:IPC/CLI 发起的 split/close-pane/zoom/break-pane 焦点转移未上报 daemon,靠下一次焦点事件自愈;leftover 交接清单未列 |
| 4 | 记录 | app.rs:1211/1277/1762 + tabs.rs 各处 | L13 点击路径 badge 在场时双发 ClearAttention(幂等,无危害) |
| 5 | 记录 | lib.rs:35 + crash.rs:191-221 | R12 附注:CLI 路径 panic 现走致命分支(txt+dmp+模态框),自动化环境需 MICA_CRASH_NOPROMPT=1 |
