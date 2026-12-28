# 残余修复日志:QuickTerminal 侧 IPC/呼出焦点的 mux 上报缺失(审计 8.6)

- 日期:2026-12-28;分支 `fix/audit-2026-12`(不 commit,仅工作树改动)。
- 对应残余:`codebase_feature_review_report.md` 8.6 节末尾已知边界——"L13 quickterm 侧 IPC 焦点未上报(QT 单 pane,影响面趋零)"。
- 改动文件:**仅 `crates/mica-app/src/app/quickterm.rs`**(+253 行)。
- 禁区确认:`mux_bridge.rs` **零改动**(未抽公共函数——tabs.rs 属禁区文件无法改为共用同一纯函数,抽取无共享收益;`mux_bridge::clear_attention` 本就是 `pub(super)`,quickterm 直接可调);未触碰 tabs.rs / app.rs / window_ipc.rs / server.rs / gui_proto.rs(并行代理在改);frame.rs/docs 为用户 WIP,未动。

## 现状摸底(修复前)

- QT pane 的 Terminal 由 `init()` 独立构造,`mux_backed: false`、本地 ConPTY、`domain_id: "local"`;`qt_respawn` 不改 mux_backed,无任何 mux 附着路径——**QT pane 当前恒为非 mux**,旧代码下焦点上报天然无处安放(主窗 `report_active_pane_focus` 只轮 TABS,轮不到 QT)。
- `apply_ipc`(window_ipc.rs:282 经 drain 在 QT 线程调用)与 `show()` 都活在 QT 线程 → QT 线程 TLS 单独哨兵可行,与主窗 TABS 的 `FOCUS_REPORTED_PANE`(tabs.rs TLS)互不可见、互不串号。

## 修复内容

1. **QT 线程 TLS 哨兵** `QT_FOCUS_REPORTED_PANE`(u64::MAX = 未上报/已复位;pane id 自 1 递增不相撞),语义与 tabs.rs 的 `FOCUS_REPORTED_PANE` 一致。
2. **去抖三件套**(quickterm.rs 内,与 tabs.rs 同构):
   - `focus_report_pending(last, active_mux_pane)` 纯函数(与 tabs.rs 同名同语义的判定);
   - `report_pane_focus_with_send(last, active_mux_pane, send)` 判定+哨兵推进,**发送可注入**(单测锚,无需真实 Terminal/窗口即可锁定发送次数);
   - `report_pane_focus(t: &Terminal)` 真实现:`t.mux_backed.then_some(t.pane_id)` 过滤后走 `mux_bridge::clear_attention(pane_id)`。调用点多持 `QT.borrow_mut()`:本函数只碰自己哨兵 TLS 与 mux_bridge 控制通道 TLS,不再进 QT RefCell,无重入双借风险(同 tabs.rs:发送无条件、与 badge 状态解耦;badge 本地清理仍由既有 `window_ipc::clear_attention` 负责,两者互补)。
3. **接线点(四处)**:
   - `show()`:呼出显示后上报(热键 toggle 与 IPC `focus` 都汇于此);
   - `apply_ipc`:触达 pane 的 op(send-text / read-text / set-badge)在 op 完成后上报;
   - `qt_wndproc` WM_ACTIVATE **激活**分支:Alt+Tab 切入可见 QT 即上报(与主窗 app.rs WM_ACTIVATE 接线同语义;与 show() 双报到同 pane 被去抖吸收);
   - `reset_focus_report()`(复位哨兵,非"取消上报"):toggle 隐藏分支、WM_ACTIVATE 失焦分支、`forget_state()`(状态销毁)。
4. **去抖语义**:同 pane 连续触达/重复 WM_ACTIVATE 不重发;焦点离开 mux pane(QT 恒走此分支)或隐藏/销毁即复位哨兵,回切同 pane 必重报——隐藏期间 daemon 焦点指针可能已被改写,重报才正确。

## 语义评估(任务第 3 点,如实记录)

- **隐藏/失焦无需 QT 显式"取消上报"**:daemon 只有单焦点槽(`GuiToMux::ClearAttention` = set_focused_pane + 非 sticky attention 清理),QT 隐藏后主窗/副窗聚焦时主窗侧 `report_active_pane_focus`(L13 已接线 app.rs 四处 + tabs.rs 七处)自会覆盖焦点指针;QT 若显式清反而可能与后续聚焦方竞态。故 QT 侧只做**本地哨兵复位**(保证下次呼出必重报),不发任何消息。
- **如实申报一(现状休眠)**:QT pane 恒为 `mux_backed: false`,上报判定被门禁为 no-op——本修复是为 QT 未来 mux 化预留的权威接线,并非现存行为缺陷(8.6 也标"影响面趋零")。
- **如实申报二(QT 线程无 mux 客户端)**:QT 专属线程不 bootstrap mux(`MUX_CTRL_TX` 仅各窗口线程持有),mux_backed 真打开前还需先给 QT 线程接控制通道;届时 `send_ctrl` 的饱和/断开丢弃计数(`CTRL_SEND_DROPPED`)会如实暴露,不会静默假成功。
- **如实申报三(set-badge 语义取舍)**:set-badge 是"授予关注"而非"夺焦",触达后上报携带的 ClearAttention 会顺带清 daemon 侧非 sticky attention——当前被 mux_backed 门禁,无实际影响;QT 真正 mux 化时若与 badge 语义冲突,可改为只上报 set_focused_pane(代码注释已就地写明)。read-text 轮询器同 pane 只首报一帧,单焦点槽被后台轮询长期钉住的风险由去抖收敛为"每焦点变更一轮"。

## 回归测试(`quickterm::tests`,参照 tabs.rs focus_report_tests 模式)

| 测试 | 覆盖 |
| --- | --- |
| `qt_focus_report_debounce_matrix_and_injectable_send` | 纯函数五分支锚(首报/同 pane 去抖/换 pane 重报/离开复位/回切重报)+ 发送可注入的整段判定:仅首报/换 pane/回切各发一帧,去抖与复位段零发送(本地 sink 断言,零窗口/零会话依赖) |
| `qt_focus_report_wiring_covers_show_ipc_and_hide` | 真 init 全接线:非 mux 呼出不报(哨兵 u64::MAX)→ 瞬时翻转 mux_backed → IPC focus 首报 → send-text 同 pane 去抖 → WM_ACTIVATE 失焦隐藏复位 → 隐藏期后台触达重报 → 激活分支上报 → set-badge/read-text 触达上报 → 隐藏态再呼出回切同 pane 必重报 → 复原 mux_backed 收尾 → forget_state 复位哨兵 |

## 质量门(2026-12-28 实测)

- `rustfmt --edition 2024 --check crates/mica-app/src/app/quickterm.rs`:**通过**(首跑三处 assert_eq 折行差异,就地 rustfmt 后复检通过)。
- `cargo clippy -p mica-app --all-targets -- -D warnings`:**exit 0,全绿**。过程按预案等待并行代理中间态三轮:mica-mux server.rs/gui_client.rs Hello proto 字段缺失(E0063 ×3→×1)与 E0308 中间态,均非本分块文件,对方自愈后复跑零错误。
- `cargo test -p mica-app --lib`:**ok. 190 passed; 0 failed; 1 ignored**(L13 基线 187 passed/1 ignored;本分块 +2,其余 +1 为并行代理同期新增)。本分块新测试定向复跑 `quickterm::tests::qt_focus_report` 2/2 绿。

## 未接线项(如实交接)

| 路径 | 说明 |
| --- | --- |
| QT 专属线程 mux 客户端 bootstrap | QT pane mux 化的前置工程(见"如实申报二");接线后本节上报即生效,无需再改 |
| tabs.rs `focus_report_pending` 收敛为公共纯函数 | tabs.rs 本轮属禁区文件;两侧判定同语义但各自持有(3 行纯函数),后续允许动 tabs.rs 的小 PR 可收敛到一处 |
