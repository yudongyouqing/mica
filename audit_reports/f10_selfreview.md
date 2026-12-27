# F10 自审(标签页/UI/输入 修复执行审查)

- 分支 fix/audit-2026-12(基于 dev @ 4076bd6 工作树);自审日期 2026-12-28
- 审查对象:`git diff HEAD` 中 app/{clipboard,input,tabs,overlay,palette,strip}.rs 的 F10 修复 + 三个移交接线点的当前实况
- 方法:逐条回读当前代码(非采信 fix 日志),核对触发链闭合性与回归面;门禁实跑
- 结论速览:**闭合 5(F10-02/03/05/06/10),部分闭合 2(F10-01/F10-07)**;门禁全绿;无新增 P0 回归

---

## F10-01(75,P0 粘贴注入)| 部分闭合

**已闭合部分(主链路):**
- `clipboard.rs:114-118` `sanitize_paste_payload`:按 `char::is_control()`(Unicode Cc 全集)剔除,显式保留 `\t`/`\n`/`\r`。覆盖确认:
  - **ESC 0x1B**(注入主体)✓;
  - **C0 全集 + DEL 0x7F** ✓;
  - **C1 全集含单字节 CSI U+009B** ✓(`is_control` 覆盖 U+0080..=U+009F,测试 `sanitize_keeps_semantic_whitespace_and_strips_other_controls` 以 `\u{9b}`/`\u{9c}` 锚定)。
- `clipboard.rs:122-123` `normalize_paste` 先消毒再 CRLF 归一;`input.rs:71` `paste_text` 统一入口走 `normalize_paste` → 主窗粘贴路径(键盘/右键/广播)全部经滤网。
- 双向控制符(U+202A..202E/U+2066..2069,category **Cf** 非 Cc)**未**剥除——但这些字符不含 ESC,不构成 bracketed paste 终结注入向量,仅剩视觉欺骗类风险(超出本条注入链范围,记为残余观察项)。

**旁路点实况(逐点读码确认,行号为当前实况):**
1. `quickterm.rs:1333`——**已接线**(`crate::app::clipboard::normalize_paste(text)` 后包裹,QT send-text 与主窗同管线;回归测试 `qt_send_text_bracketed_paste_routes_through_paste_sanitizer` 在跑)。旧 1230 行号已漂移;`quickterm.rs:561` 确为 `#[cfg(test)]` 非生产点。
2. `window_ipc.rs:515`(send_text_payload,bracketed 分支)——**已接线**(`super::clipboard::sanitize_paste_payload(raw)`);`window_ipc.rs:1075-1096` 有回归测试。注:非 bracketed 分支(测试 1095-1096)按原样透传——与"无 2004 保护时终端逐字键入"的行业基线一致,可接受。
3. `mica-mux/src/server.rs:4295-4298` `deliver_text_to_pane`——**未接线**:`[b"\x1b[200~", &payload, b"\x1b[201~"].concat()` 前无任何消毒(grep mica-mux 全 crate 零 sanitize/is_control)。跨 crate(mica-mux 不依赖 mica-app),F10 fix 备忘明言"勿在包裹前遗漏",至今无人接。**残余**:daemon 侧 `pane.send --literal` 在目标 pane 2004 激活时,载荷内嵌 `ESC[201~` 仍可提前终结粘贴保护(调用方为本地 CLI/agent,信任面低于剪贴板,降级为 Required 级残余)。

## F10-02(75,P0 模态重入 abort)| 闭合

- `tabs.rs:741-790`:拆出 `split_pane_install(hwnd, dir, spawn)` 内核——TABS 写借用域内只装配,create 失败错误经 `spawn_err` 返回值带出;`warn_box` 在 `split_pane`(tabs.rs:744,TABS.with 闭包之后)弹出。结构正确,`split_modal_tests::split_install_defers_error_out_of_tabs_borrow` 锁契约。
- **全量 warn_box 借用域清扫**(逐点核过调用上下文):input.rs:647(execute_action 段外)、input.rs:677(reopen_tab,先于 TABS 重入)、tabs.rs:744(段外)、tabs.rs:1112(start_tab_with_shell,create_pane_with_size 在 TABS 外)、config.rs:63/76/185/194/203(启动/热重载路径,203 在 TABS.with 表达式语句之后,借用已还)、window.rs:535/611(bootstrap)。**当前无任何 warn_box 落在 TABS borrow_mut 存活域内**。IPC split 路径(`split_pane_with_options`)失败走 `IpcError` 返回值,无弹窗,干净。

## F10-03(100,P0 模态重入 abort)| 闭合(崩溃链);弹窗接线留一处 UX 残余

- `input.rs:13-43` `PasteOutcome` 枚举 + `merge`(字节累计/容量取最紧);`paste_input`(49-66)/`paste_text`(70-81)/`paste_text_to_tab`(85-91)内部零弹窗;`execute_action` 在 TABS.with 之后统一弹一次(input.rs:646-652)。广播态聚合语义正确(`paste_reject_merge_aggregates_broadcast_targets`)。
- 崩溃链(借用内模态 → 重入双借 → abort)已消除:全部粘贴路径现无借用内模态框。
- **残余(UX,非崩溃)**:app.rs:959(Ctrl+V 直连)与 app.rs:1591(右键粘贴)调用 `paste_text_to_tab` 后**丢弃返回值**——超容量拒绝只落 `paste_input` 内的 eprintln(GUI 进程不可见)。F10 fix 日志已声明移交 app.rs 归属代理按同一返回值接线,至今未接。行为:大粘贴在键盘/右键路径被静默拒(仅 Ctrl+Shift+V 经 execute_action 的路径有提示)。无 panic 风险。
- 附注:input.rs:64 `RejectedClosed => PasteOutcome::Accepted`——队列已死时粘贴静默按"已接收"处理,与修前行为一致(本来也不提示),配合 F11-10 欠账作废无滞留,可接受。

## F10-05(75,OSC 8 scheme 白名单)| 闭合(与纯文本基线对齐)

- `overlay.rs:673-692` `osc8_open_target`:仅 http/https/file(大小写不敏感)、无 scheme(本地/相对路径)、单字母 ASCII scheme(盘符)放行;`ms-msdt:`/`search-ms:`/`shell:`/`vbscript:` 等拒绝。测试覆盖攻击形态与放行形态。
- `overlay.rs:654-662` `link_at`:hyperlink 分支经白名单,拒绝时**不吃链接分支**、降级到纯文本同源检测——Ctrl+Click 与 hover 共用 `link_at`,app.rs 无需改动,接线完整。
- 残余(审计"修复方向"的可选项,未做):`file:///C:/…/payload.exe` 一键 ShellExecuteW 执行无确认——但纯文本 URL 路径(`all_url_spans`)修前就放行 file://,OSC 8 现与其完全同权,未扩大基线;按"或弹确认"的可选措辞记为已知基线风险,不算未闭合。

## F10-06(75,面板同步 IPC)| 闭合

- `palette.rs:46-64` `toggle`:开面板用"内置动作 + 本地标签 + Profile/Theme + REMOTE_CACHE 快照",**UI 线程零 IPC**;`spawn_remote_refresh`(282-314)后台线程跑 probe/connect/pane.list/domain.list(或 daemon 未运行时本地 ssh config 兜底)。
- 时序正确性:代号(epoch)在 UI 线程 TLS 递增,后台结果携代号写 `REMOTE_PENDING` + PostMessageW(WM_APP_RENDER);`apply_pending_remote`(329-344)在 `build_overlay` 帧头消费,代号不匹配/面板已关即弃。Mutex 保护,无数据竞争;后台线程不触 UI TLS(pane 去重集合 spawn 前快照传入,291)。
- 查询还原(回归项):`apply_entries_preserving_query`(319-325)保存 query → `open_with` → 逐字 `push_char` 触发同款 refilter,`remote_merge_preserves_active_query` 锚定"合入后查询保留 + 远端条目参与匹配"。代价:选中位复位首项(fix 日志如实注明,抓取窗口内方向键选中场景罕见,可接受)。
- 两个无害观察:(a) 面板已关时到达的抓取结果整包丢弃且**不更新 REMOTE_CACHE**(334 提前 return 在 cache 写之前)——下次打开用旧缓存 + 重新抓取,仅效率损耗;(b) REMOTE_PENDING 为单槽 Option,连开连关时旧结果被新抓取覆盖,epoch 校验兜底,正确。

## F10-07(75,重命名锁定)| 部分闭合(状态机闭合;四个覆写点 + strip 主视图快照未接线,锁定对用户主界面不可见)

**已闭合:**
- `tabs.rs:1270-1325`:TITLE_PINS(pane id → 标题 HashMap)+ `pin_tab_title`/`pinned_title_for_panes`/`pinned_title_of_tab`/`is_tab_title_pinned`/`gc_title_pins`;`close_tab`(1413-1425)按存活集回收,退出路径(1398)清空。键用 pane id,下标漂移免疫。测试 `rename_pin_lives_until_close_or_rename`/`tab_level_pin_query_is_index_backed_and_empty_pool_safe` 覆盖重锁/GC/空池。
- `overlay.rs:267-286` rename_char Enter:写 `tab.title` 同时 `pin_tab_title`(仅非空名,校验提前到 TABS.with 外,行为等价)。
- palette.rs:107、strip.rs:707-712(`tab_title_safe`)、input.rs:762(导出文件名)消费 pin。

**未接线(即任务点名的移交项,当前精确行号 + 所需改动):**
1. **app.rs:1966** `guard[tab_idx].title = shown.clone();`(observe_output OSC 0/2 覆写点,旧 1922 已漂移)——无任何 pin 守卫;且 1968-1970 的 `SetWindowTextW` 用的是 OSC 的 `shown`,窗口标题同样无视锁定。改动:`if !tabs::is_tab_title_pinned(tab_idx) { guard[tab_idx].title = shown.clone(); }`,窗口标题分支在 pin 命中时改用 `pinned_title_of_tab(tab)`。
2. **mux_bridge.rs:949**(drain 的 PaneOutput/PaneReplay 分支,旧 686 已漂移)与 **mux_bridge.rs:1114**(PaneMetaUpdated 分支,修复 F11-05 时新增的第二覆写点)——两处 `tab.title = pretty_title(&title)` 均无守卫。改动:`if pinned_title_of_tab(tab).is_none() { tab.title = pretty_title(&title); }`(条件求值的不可变借用先于 if 体释放,编译无碍)。
3. **window_ipc.rs:826**(read-text 覆写,旧 786 已漂移)——同款守卫。另 window_ipc.rs:640 为 IPC set-title 显式请求路径,是否尊重 pin 属产品语义决策(建议:显式 set-title 视同"再次改名",重锁或解 pin)。
4. **render.rs:297/304**(TITLE_SNAP 构建,行号未漂移)——`lock.as_deref().unwrap_or(tab.title.as_str())` 两处(297 比较闭包 + 304 写入闭包)不含 pin。**这是 strip 标签主视图/tooltip/UIA Name(render.rs:384/407/549/748 全部消费 TITLE_SNAP)的标题来源**——不接线则用户在标签条上看不到锁定名(F10 fix 日志"strip 主视图已部分生效"的表述不成立:tab_title_safe 仅导出文件名在用)。改动:闭包内先 `let pinned = pinned_title_of_tab(tab);` 再 `pinned.as_deref().or(lock.as_deref()).unwrap_or(tab.title.as_str())`;两处表达式必须同改以保持"比较零分配"一致性(或 tabs.rs 增加借用版 `pinned_title_of_tab_as_str`)。

**净效果(现状)**:改名后 tab.title 仍会被下一次 OSC 0/2 覆写;strip 显示回到 OSC 标题,仅 palette 会话条目与导出文件名保持锁定名,#87 在主界面上仍未闭环。

## F10-10(75,剪贴板越界读)| 闭合

- `clipboard.rs:46-50`:`GlobalSize(hglobal)/2` 上界 + `nul_bounded_len`(62-72)封顶扫描;上界内无 NUL 按"不可读"返回 None;零容量拒绝。`nul_scan_is_bounded_by_allocation_size` 锚定四种形态(正常截断/无 NUL/零长度/上界先于 NUL)。GlobalUnlock 在 None 路径正确执行(48)。

## 移交备忘核对(F10 → 其他块)

| 点 | 现状 |
|---|---|
| quickterm.rs 包裹点(F12) | **已接线**(quickterm.rs:1333,normalize_paste) |
| window_ipc.rs 包裹点(F9) | **已接线**(window_ipc.rs:515,bracketed 分支) |
| app.rs:1922 标题覆写守卫 | **未接**(现 app.rs:1966) |
| mux_bridge.rs:686 标题覆写守卫 | **未接**(现 mux_bridge.rs:949 + 新增 1114 两处) |
| window_ipc.rs:786 标题覆写守卫 | **未接**(现 window_ipc.rs:826) |
| render.rs:297/304 titles 快照 pin | **未接**(行号未漂移) |
| mica-mux server.rs 包裹点消毒 | **未接**(server.rs:4295-4298,无人认领) |

## 范围外确认(F10-04,核验 50 分不修,未动)

palette toggle 仍只关 SEARCH_OPEN 不关 RENAME_OPEN(overlay.rs 注释与代码不符依旧);RENAME_IDX 在切标签/关标签后仍会错写(render.rs:840-842 的 SEARCH_OPEN 自愈守卫不含 RENAME)。与核验报告一致,属声明的不修范围,非回归。

## 回归检查(粘贴破坏面)

- 含 `\r\n` 正常文本:保序归一不变(`normalize_after_sanitize_keeps_crlf_semantics`:孤立 `\n` 补 `\r\n`、`a\r\nb` 不动、连排 `\r` 不吞)。
- 制表符:保留(同测试 `"tab\tkept"`)。
- 行为变化(有意硬化,记录):消毒在 `paste_text` **无条件**执行(含非 bracketed 模式)——修前可粘贴的 C0/C1/DEL(如故意粘转义序列、`\x0c`)现被剥除;与 WT/kitty 的同类硬化一致,常规文本零影响。
- palette 异步化:排序保持旧同步序(compose_entries 测试);查询还原无丢失;无 UI 线程 IPC 残留(collect_remote_entries 仅后台线程调用,唯一调用点 spawn_remote_refresh:295)。

## 门禁(实跑)

- `cargo test -p mica-app --lib`:**182 passed / 0 failed / 1 ignored**(exit 0)。
- `cargo clippy -p mica-app --all-targets -- -D warnings`:**通过**(exit 0,Finished 无告警)。
