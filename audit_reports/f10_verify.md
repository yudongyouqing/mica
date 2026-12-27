# F10 阶段一发现 独立交叉核验报告

- 分支 dev @ 4076bd6(以当前工作树为准);核验日期 2026-12-27
- 核验方法:每条发现按"待证伪假设"逐条回查源码,不采信阶段一结论;零业务代码改动
- 打分:100=实锤可达必现 / 75=特定条件可触发 / 50=理论风险·不可达·卫生项 / 25·0=误报

---

## F10-01｜75｜成立(bracketed paste 无 ESC 过滤,注入链路逐环实证;触发依赖外部条件:恶意剪贴板 + 用户粘贴 + shell 2004 激活)

**核验证据(全部亲自回查):**
1. `crates/mica-app/src/app/clipboard.rs:76-93` `normalize_paste`:逐字符 match 只有 `\n`→`\r\n` 与 `\r\n` 保持两种改写,其余字符(含 ESC 0x1B 与全部 C0/C1)**原样 push**。全函数无任何控制字符过滤。
2. `crates/mica-app/src/app/input.rs:27-38` `paste_text`:`t.term.bracketed_paste_active()` 为真时直接 `b"\x1b[200~" + normalized.as_bytes() + b"\x1b[201~"`,**夹层内容未净化**。
3. `bracketed_paste_active` 定义于 `crates/mica-core/src/surface.rs:890-895` = alacritty TermMode DECSET 2004 位,属实。
4. 下游 `crates/mica-app/src/app/pty_bridge.rs:863-925` `stage_into` 全文核实:纯容量/FIFO 事务逻辑,零内容改写;写入链 `writeq → writer_loop → SessionSink(writer)` 无滤网。
5. 阶段一引用的测试证据属实:`crates/mica-app/src/app/pty_bridge/tests.rs:770-775` 载荷 `"中文\r\n\x1b[200~粘贴\x1b[201~echo 你好\r"` 断言 `st2.last_bytes() == payload` **逐字节一致**——生产级暂存组件对内嵌 200/201 标记零过滤是既有事实。
6. 旁路同病复核属实:quickterm.rs:1230-1231、window_ipc.rs:776-777(quickterm.rs:560-563 为 `#[cfg(test)]`,生产包裹点共 3 处 + mux server 侧,均无过滤)。
7. 全仓 grep `is_control|sanitize|strip_esc`:粘贴路径无任何命中(命中点均在 UI 扫描/palette 等无关路径)。

**定性评估:** 攻击链成立——shell 在攻击者内嵌的 `ESC[201~` 处提前结束粘贴保护,后续 `\r\n` 引导命令按普通键入执行(该类 paste-injection 为公开漏洞类,iTerm2/kitty/WT 均有净化或确认防护;不给具体 CVE 号以免失实)。达成需三条件:剪贴板被写入恶意内容(如网页复制)、用户执行粘贴、目标 shell 2004 激活(readline 8.1+/zsh/fish 默认开,PSReadLine 视版本)。**条件成立后注入 100% 发生,但条件本身属外部特定条件** → 75(高优先级的安全 75)。

---

## F10-02｜75｜成立(split 失败在 TABS borrow_mut 内弹模态框,重入 panic→abort 机制实证;触发需 create_pane 失败这一特定前置)

**核验证据:**
1. `crates/mica-app/src/app/tabs.rs:739-753` 亲自核实:`guard = tabs.borrow_mut()`(740)存活区间内,`create_pane` Err 分支调用 `warn_box(&e)`(750)。`guard` 是闭包捕获,MessageBoxW 返回前借用一直存活。
2. `warn_box` = `MessageBoxW(None, …)`(window.rs:1108-1117)——模态循环在本线程 GetMessage/DispatchMessage,会派发本窗口全部已投递消息与定时器。
3. 重入借用路径多且冗余(任一即炸):
   - WM_TIMER 3(退出轮询)**无条件武装**(window.rs:599,1000ms)→ `poll_exits()` → `tabs.borrow_mut()`(tabs.rs:143)——**即使光标闪烁关闭也必有**;
   - WM_TIMER 1 光标闪烁(config.rs:295/window.rs:596,500ms,默认配置开)→ `TABS.borrow_mut()`(app.rs:2086)+ draw_frame;
   - WM_PAINT → `draw_frame()`(app.rs:2270-2280);
   - WM_APP_RENDER → `tabs.borrow_mut()`(app.rs:1845-1846);
   - draw_frame 自身 `tabs.borrow_mut()`(render.rs:284-285);
   - WM_TIMER 8(欠账时 30ms)→ `flush_all_panes` `borrow_mut`(input.rs:119)。
   故模态弹出后 **≤1s 内 BorrowMutError panic 自动发生**,无需用户任何操作。
4. panic→abort 边界:wndproc 为 `unsafe extern "system" fn`(app.rs:648);全仓 grep `catch_unwind` 仅命中 surface.rs **测试代码**(poison 恢复测试)与审计报告自身,生产路径无兜底;unwind 跨 extern "system" 边界即 abort。**代码库注释自证此机制**:app.rs:191-192 "块内再借 TABS 会双借 panic——wndproc 内 panic = 进程崩(2026-10-12 闪退实证)";quickterm.rs:1244-1246 记录了同类生产崩溃并于 2026-11-10 修复——tabs.rs:750 确为同类漏网。input.rs:452 注释"延迟执行(块内自借 TABS 会 panic——冒烟实证)"亦属实。
5. 触发前置 = `create_pane` 失败,可达形态:16 并发会话上限(tabs.rs:969,可达)、`spawn_capacity_ok` 拒绝(965-967)、shell 启动失败(972)、mux `create_mux_pane` 报错(913)。

**定性:** 机制实锤、崩溃自动必现,但前置是特定状态(分屏失败)→ 75。

---

## F10-03｜100｜成立且必现(>1.5MB 粘贴即拒绝路径弹模态 → 1s 内自动 abort;触发条件是常规用户操作)

**核验证据:**
1. `crates/mica-app/src/app/input.rs:7-24` 亲自核实:`RejectedOverflow` 分支调用 `warn_box`(16)。
2. 两个调用方都在 `tabs.borrow_mut()` 存活期内:input.rs:474-483(`execute_action` 的 `Action::Paste` 分支,`cell.borrow_mut()` 于 475 持有)与 app.rs:913-918(`contextual_paste`,`tabs.borrow_mut()` 于 915 持有)——均亲自核实无误。
3. 容量上界实证:WRITE_QUEUE_BYTES = 1MB(pty_bridge.rs:41)、INPUT_STAGE_BYTES = 512KB(pty_bridge.rs:43);`stage_into`(pty_bridge.rs:878-886)空闲时容量 = 1MB+512KB,**>1.5MB 粘贴必返回 RejectedOverflow 且零副作用**,判定为确定性。欠账在身时阈值降为 512KB(input.rs:46-52 `paste_capacity` 与 stage_into 同源)。
4. 崩溃确定性与 F10-02 第 3-4 步完全相同:无条件 WM_TIMER 3(1s)→ `poll_exits` → `borrow_mut` → panic → abort,自动发生。
5. 触发面:粘贴大文件/日志/命令输出是终端用户的常规操作,无任何罕见前置;模态弹出即注定 abort。

**定性:** 前置(超大粘贴)为常规用户行为,达成后崩溃 100% 自动必现 → 100。粘贴大文件即进程级崩溃(全部标签/会话丢失),严重度成立。

---

## F10-04｜50｜主声称被证伪(隐藏搜索吞输入不存在),残余 B/C 两个次级子项成立

**逐子项核验:**

- **A(隐藏搜索条静默吞全部键盘输入)——证伪。** 阶段一称"render.rs:840 因 SEARCH_PANE != focused_pane_id 隐藏搜索条,但 SEARCH_OPEN 仍为 true"。实查 `crates/mica-app/src/app/render.rs:840-842`:
  ```rust
  if SEARCH_PANE.get() != Some(focused_pane_id) {
      SEARCH_OPEN.set(false);
  }
  ```
  该守卫**置 SEARCH_OPEN 为 false 而非仅隐藏**;`focused_pane_id` = 活跃标签焦点 pane(render.rs:462),此检查在每次 draw_frame 执行(不在 per-pane 循环内,循环已于 651 结束)。而 `switch_tab`(tabs.rs:1240)/`close_tab`(1335)/pane 焦点切换(app.rs:1159)/`install_tab` 均**同步调用 draw_frame**,早于任何后续 WM_CHAR(app.rs:778 的 `search_char` 消费检查之前,SEARCH_OPEN 已被置 false)。故"切标签后隐藏搜索持续吞输入"在正常路径不可达;仅剩理论窗口:draw_frame 在 840 之前早退(strip router 惰性建失败 render.rs:691/698/703,瞬态、下帧重试)。**该子项为 25(误报)。**
- **B(重命名可落到错误标签)——成立。** `RENAME_IDX` 仅在 input.rs:656 设置一次;`rename_char`(overlay.rs:267-279)Enter 时按 `RENAME_IDX` 写 `tab.title`,无重锚、无 pane-id 校验;`switch_tab`/`close_tab`(tabs.rs:1222-1336)均不清理 RENAME_*(亲自核实)。close 后下标漂移 → Enter 写到错位标签;切换后 rename 条仍在新活跃标签上绘制(render.rs:844-845 只看 RENAME_OPEN),Enter 却写入旧标签——用户可见的错误落点。可达(重命名中点 × 关标签/切标签是正常操作)但影响仅限标题错写 → 单项约 75。
- **C(palette 只关搜索不关重命名)——属实但轻微。** palette.rs:35-38 注释"Close search/rename overlays"而代码仅 `SEARCH_OPEN.take`,RENAME_OPEN 存活(亲自核实)。影响有限:palette 打开期间键盘本就被 palette 消费(app.rs:774/855 优先级最高),关闭后 rename 恢复显示,无键盘所有权冲突 → 单项 50(卫生项)。

**定性:** 头条机制证伪、B 属实可达、C 属实轻微,综合 50。

---

## F10-05｜75｜成立(OSC 8 原始 URI 未经 scheme 白名单直达 ShellExecuteW;对照意图明确)

**核验证据:**
1. `crates/mica-app/src/app/overlay.rs:649-651` 亲自核实:`cell.hyperlink()` 命中即 `return Some(l.uri().to_string())`——**原始 URI,无任何 scheme 检查**。
2. Cell 类型 = `alacritty_terminal::term::cell::Cell`(surface.rs:17),mica-core 自身无 hyperlink 代码;OSC 8 由 alacritty_terminal(workspace = "0.26",Cargo.toml:14)vte 解析并存储——任意 scheme 字符串(`ms-msdt:`、`search-ms:`、`file://…exe` 等)均可入格。hyperlink 分支在纯文本检测**之前**,优先命中。
3. 打开点 app.rs:1091-1107 亲自核实:Ctrl+Click → `link_at` → `resolve_shell_open_target`(overlay.rs:738-768 仅对 `file://` 前缀做本机路径转换,**其余协议原样透传**)→ `ShellExecuteW(None, "open", …)` 无校验(app.rs:1098-1105)。
4. 对照证据属实:纯文本 `all_url_spans`(overlay.rs:663-686)只放行 https/http/file 三前缀(亲自核实)——白名单意图明确,唯 OSC 8 分支未复用;且 OSC 8 显示文本与 URI 独立,可伪装。

**定性:** 漏洞链完整实证;达成需用户 Ctrl+点击(标准"点击链接"信任模型,与 Follina 类利用链一致)→ 75。

---

## F10-06｜75｜成立(命令面板打开在 UI 线程同步执行有界阻塞 IPC;daemon 挂起时冻结 ≥500ms 实证可达)

**核验证据:**
1. palette.rs:29-43 亲自核实:`toggle` 打开分支同步调用 `collect_entries()`(39),期间 UI 线程无消息处理。
2. collect_entries 内(mux 运行时):`probe_running`(transport/windows.rs:377-385,WaitNamedPipeW 10ms,快)→ `MuxClient::connect`(**connect 本身带 2s 期限的 PIPE_BUSY 重试循环**,transport/windows.rs:388-399 亲自核实)→ `hello` → `call("pane.list", 250ms)` + `call("domain.list", 250ms)`。
3. `MuxClient::call` 为**有界阻塞** recv_timeout 至 deadline(client.rs:103-133 亲自核实)——daemon 挂起时两次 call 各吃满 250ms,合计 ≥500ms;管道忙时 connect 再加最长 2s。全部在 UI 线程。
4. 对照证据属实:同文件 `FocusMuxPane`/`OpenDomain`/`ReconnectDomain` 已用后台线程模式(palette.rs:330-385),唯打开路径同步。
5. 无 daemon 时走快路径(probe 失败 + 本地 ssh config 解析),冻结主要发生在 daemon 存在但阻塞/挂起时——特定条件。

**定性:** 代码事实与冻结量级均实证;触发需 daemon 异常态 → 75。

---

## F10-07｜75｜成立(手动重命名无 per-tab 锁,下一次 OSC 标题事件即覆盖;三处覆写点均无条件)

**核验证据:**
1. overlay.rs:267-279 亲自核实:Enter 仅 `tab.title = name`,无任何 pin/lock 标记。
2. 全仓 grep `title_pin|pinned|pin_title`:**零命中**——per-tab 锁不存在。窗口级 `TITLE_LOCK`(app.rs:143)只服务配置 `title` 锁(app.rs:1918-1926 只用于窗口标题选择),与 per-tab 改名无关(亲自核实)。
3. 覆写点三处均无条件写 `tab.title`:
   - 本地:app.rs:1909-1922,`observe_output` 返回新标题即 `guard[tab_idx].title = shown`(1922);
   - mux:mux_bridge.rs:683-687,`take_title` → 活跃 pane 时 `tab.title = pretty_title(&title)`(686);
   - IPC read-text:window_ipc.rs:785-787。
4. `observe_output`(window_ipc.rs:395-404/429)在标题变化时返回 Some——ConPTY 下前台进程切换/每个提示符都会触发标题事件,改名存活≈一次回车,后果与阶段一描述一致。

**定性:** 功能未闭环,任何一次标题事件后必现;触发为常规使用(运行任意命令)→ 75。

---

## F10-08｜50｜成立但理论风险(DPI 重建失败不回滚 DPI_SCALE 的代码缺陷属实;失败前置罕见)

**核验证据:**
1. tabs.rs:230-249 亲自核实:235 行 `DPI_SCALE.with(|d| d.set(scale))` **先提交**;245-249 任一 `DwriteRouter::new` 失败即 `eprintln!` + `return`,不恢复旧值;257-274 的 metrics/router 刷新与 274 行 `resize_all_grids` 均不执行。代码缺陷与阶段一描述完全一致。
2. epsilon 早退(tabs.rs:232)属实:失败后同 DPI 的重复 WM_DPICHANGED 因 scale 已相等直接 return,不会自愈,错位持续到 DPI 往返——分析正确。
3. 触发前置 = `DwriteRouter::new` 失败(字体链资源不可用/内存紧张),正常运行中罕见;failure-mode-only 缺陷。

**定性:** 真实缺陷、低可达 → 50。

---

## F10-09｜50｜成立但属性能卫生项(每键全量重扫 10k 行属实;无正确性影响)

**核验证据:**
1. overlay.rs:250-255 亲自核实:每个可打印字符 push 后即 `search_rescan`;155-185 为 `for l in -(hist as i32)..rows as i32` 全历史+视口逐行 `row_fold_into` + 子串匹配,UI 线程同步。
2. scrollback 默认上限 10,000 实证:surface.rs:289 `pub const SCROLLBACK_LIMIT: usize = 10_000`,app.rs:132-133 以其为种子下发——阶段一数字准确。
3. 每键随后 `search_show` → `scroll_to_line` + `force_full` → `draw_frame` 全帧,属实;无防抖/增量/后台化。
4. 复用缓冲(`row_fold_into`/`find_row_matches_into` into 变体)属实,单键成本为 O(scrollback×行宽) 的字符折叠+匹配,万行长历史下数十 ms 量级估计合理但非失效性缺陷。

**定性:** 真实性能项、可感知迟滞,无错误/崩溃 → 50。

---

## F10-10｜75｜成立(get_text 无 GlobalSize 上界的 NUL 扫描属实;越界读必现于畸形数据,崩溃为条件性)

**核验证据:**
1. clipboard.rs:37-41 亲自核实:`let mut len = 0usize; while *ptr.add(len) != 0 { len += 1; }`——**无任何上界**;全文无 `GlobalSize` 引用(import 列表仅 GlobalAlloc/GlobalLock/GlobalUnlock/GlobalFree)。
2. 前提复核:"CF_UNICODETEXT 保证 NUL 结尾"只是写入方约定,Win32 不强制校验 `SetClipboardData` 内容;剪贴板是进程间信任边界,本机任意进程可放入未按 NUL 结尾(或长度与内容不符)的块。此时扫描必然越过分配边界 → **越界读确定性成立**;读到未提交页才 access violation(条件性崩溃),否则把堆垃圾拼进粘贴载荷(数据完整性问题,确定性)。
3. `with_clipboard` 3×15ms 重试(clipboard.rs:15-27)与阶段一描述一致;`set_text` 侧分配/所有权(SetClipboardData 成功后系统接管、失败 GlobalFree)核对无误,无泄漏——阶段一的正面结论也属实。
4. 读取入口核实:Ctrl+V(keymap/`contextual_paste`→`clipboard::get_text`)与 OSC 52 provider(tabs.rs:214/949-951)。

**定性:** 信任边界上的真实健壮性缺陷;畸形写入方为特定条件,越界读必然、崩溃条件性 → 75。

---

## 汇总表

| ID | 阶段一定级 | 核验得分 | 核验结论 | 关键证据位置 |
|---|---|---|---|---|
| F10-01 | Critical | 75 | 成立:注入链逐环实证,触发依赖外部特定条件 | clipboard.rs:76-93 + input.rs:27-38 + pty_bridge.rs:863-925(测试 tests.rs:770 佐证) |
| F10-02 | Critical | 75 | 成立:借用内模态框→重入 panic→abort 机制实证;前置为 split 失败(可达) | tabs.rs:750 + window.rs:599(无条件 timer 3)+ app.rs:191-192 注释自证 |
| F10-03 | Critical | 100 | 成立且必现:>1.5MB 粘贴→模态→1s 内自动 abort,常规操作即触发 | input.rs:16 + input.rs:475/app.rs:915 + pty_bridge.rs:41/43 |
| F10-04 | Required | 50 | 部分误报:A(搜索吞输入)被 render.rs:840-842 证伪;B(rename 错写)属实可达;C 属实轻微 | render.rs:840-842 vs overlay.rs:267-279 + palette.rs:35-38 |
| F10-05 | Required | 75 | 成立:OSC 8 原始 URI 无白名单直达 ShellExecuteW | overlay.rs:649-651 + app.rs:1091-1107(alacritty_terminal 0.26) |
| F10-06 | Required | 75 | 成立:UI 线程同步有界阻塞 IPC,daemon 挂起时冻结 ≥500ms | palette.rs:39/80-124 + client.rs:103-133 + transport/windows.rs:388-399 |
| F10-07 | Required | 75 | 成立:无 per-tab 标题锁,三处覆写点无条件,下次标题事件即覆盖 | overlay.rs:267-279 + app.rs:1922 + mux_bridge.rs:686(window_ipc.rs:786) |
| F10-08 | Required | 50 | 成立但理论风险:不回滚 DPI_SCALE 属实;触发需字体链构建失败 | tabs.rs:230-249 |
| F10-09 | Required | 50 | 成立但性能卫生项:每键全量重扫 10k 行属实 | overlay.rs:155-185 + surface.rs:289 |
| F10-10 | Required | 75 | 成立:无 GlobalSize 上界 NUL 扫描,越界读必现于畸形剪贴板数据 | clipboard.rs:37-41 |

**统计:** 10 条中 ≥75 分 **7 条**(F10-01/02/03/05/06/07/10);50 分 2 条(F10-08/09);50 分但含误报子项 1 条(F10-04,其中子项 A 证伪)。

**核验中对阶段一报告的两处修正:**
1. F10-04 子项 A 的核心机制不成立:render.rs:840-842 在 pane 不匹配时**主动置 SEARCH_OPEN=false**(阶段一误读为"仅隐藏"),且所有标签/焦点切换路径都同步 draw_frame,输入黑洞不可达。
2. F10-01 的旁路点计数:quickterm.rs:560-563 为 `#[cfg(test)]` 代码,生产旁路包裹点为 quickterm.rs:1230-1231、window_ipc.rs:776-777(不影响该发现成立)。

**核验中新增的支撑证据(阶段一未引):**
- WM_TIMER 3(退出轮询)**无条件武装**(window.rs:599)且每秒 `poll_exits` 必 `borrow_mut`(tabs.rs:143)——使 F10-02/03 的模态重入 panic 在 ≤1s 内自动发生,与用户操作和 PTY 输出无关。
- 代码库自身注释已两次实证"wndproc 内双借 panic = 进程崩/abort"(app.rs:191-192、quickterm.rs:1244-1246,后者已修复),tabs.rs:750 与 input.rs:16 为同类漏网。
- `MuxClient::connect` 自带 2s 期限重试循环(transport/windows.rs:388-399),F10-06 冻结上界实际可高于 500ms。
