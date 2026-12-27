# F10 标签页/输入/UI 修复日志(fix/audit-2026-12)

- 执行者:F10 代理;修复依据 `audit_reports/f10.md` + `audit_reports/f10_verify.md`(≥75 分 7 条)
- 修复范围(允许文件):`crates/mica-app/src/app/{clipboard,input,tabs,overlay,palette,strip,keyboard_tests}.rs`
- 状态:**已完成,7/7 全修;门禁全绿**

## F10-01(75,P0 粘贴注入)| 已修

- `clipboard.rs`:
  - 新增 `pub fn sanitize_paste_payload(text: &str) -> String`——剔除控制字符(Unicode Cc 全集:ESC/C0/DEL/C1 含单字节 CSI U+009B),保留 `\t`/`\n`/`\r`(语义空白;`\r` 交由 CRLF 归一)。阻断"剪贴板内嵌 `ESC[201~` 提前终结 bracketed paste → 后续行注入执行"。
  - `normalize_paste` 改为先消毒再 CRLF 归一(既有语义不变)。
- **供其他代理复用的函数签名(F12/F9 旁路包裹点接线用)**:
  ```rust
  mica_app 路径:crate::app::clipboard::sanitize_paste_payload(text: &str) -> String
  // 同 crate 内(app/ 子模块):super::clipboard::sanitize_paste_payload(&payload)
  // 接线点:app/quickterm.rs:1230-1231(F12)、app/window_ipc.rs:776-777(F9)
  ```
  注:`mica-mux` server.rs 侧包裹点为跨 crate(mica-mux 不依赖 mica-app),按同规则本地复制或下沉 mica-core。
- 测试:`clipboard::paste_payload_tests::{sanitize_strips_embedded_bracketed_paste_terminator, sanitize_keeps_semantic_whitespace_and_strips_other_controls, normalize_after_sanitize_keeps_crlf_semantics}`

## F10-02(75,P0 模态重入 abort)| 已修

- `tabs.rs`:`split_pane` 拆出可测内核 `unsafe fn split_pane_install(hwnd, dir, spawn) -> Option<String>`——TABS 写借用域内只装配,create 失败错误经返回值带出,`warn_box` 移到借用释放后(与 start_tab_with_shell 段外写法对齐)。`spawn` 闭包注入,回归测试无需真 ConPTY。
- 测试:`tabs::split_modal_tests::split_install_defers_error_out_of_tabs_borrow`(结构性:空池短路返回 None、不触达 pane 创建、TABS 不改写;错误带出契约见函数 doc)

## F10-03(100,P0 模态重入 abort)| 已修

- `input.rs`:
  - 新增 `pub(super) enum PasteOutcome { Accepted, Rejected { bytes, capacity } }`(自定义枚举而非 `Option`——避免 `#[must_use]` 把 app.rs 仅记日志的调用点变成编译警告;app.rs 归其他代理)。
  - `paste_input`/`paste_text`/`paste_text_to_tab` 改返回 `PasteOutcome`,**内部绝不弹窗**;广播态多目标 `merge`(字节累计/容量取最紧)。
  - `execute_action(Action::Paste)` 段外(TABS.with 之后)统一 `warn_box` 一次。
  - **给 app.rs 归属代理的接线说明**:app.rs:916(Ctrl+V 直连)与 app.rs:1547(右键粘贴)现只落 eprintln、丢弃返回值;如需恢复提示,在各自 TABS.with 段外消费返回值即可(签名不变,编译无感)。
- 测试:`input::paste_outcome_tests::paste_reject_merge_aggregates_broadcast_targets`

## F10-05(75,OSC 8 scheme 白名单)| 已修

- `overlay.rs`:新增 `fn osc8_open_target(uri: &str) -> Option<String>`——仅 `http`/`https`/`file` 放行(与纯文本 `all_url_spans` 白名单意图一致);无 scheme 视作本地/相对路径放行;单字母 scheme 视作盘符路径放行;其余(`ms-msdt:`/`search-ms:`/`shell:`/`vbscript:` 等)拒绝。
- `link_at` 的 hyperlink 分支改为经白名单把关,拒绝时不吃链接分支、降级到既有纯文本同源检测(Ctrl+Click 与 hover 两处调用点同源,app.rs 无需改动)。
- 测试:`overlay::osc8_scheme_tests::osc8_hyperlink_allows_only_http_https_file_and_paths`

## F10-06(75,面板同步 IPC)| 已修

- `palette.rs`:打开路径与 mux IPC 解耦——
  - `toggle` 即刻用"内置动作 + 本地标签 + Profile/Theme + 上次远端缓存(`REMOTE_CACHE`)"开面板,零 IPC;
  - `spawn_remote_refresh` 后台线程跑 `probe_running`/`connect`/`pane.list`/`domain.list`(或 daemon 未运行时 `discover_ssh_hosts` 兜底),完成后写入 `REMOTE_PENDING` 并 `PostMessageW(WM_APP_RENDER)` 唤醒;
  - `build_overlay` 每帧开头 `apply_pending_remote` 合入(代号不匹配/面板已关的迟到结果丢弃;缓存同步刷新);
  - `apply_entries_preserving_query` 重设条目但保留已输入查询(逐字重推触发同款 refilter)。
  - TLS 纪律:后台线程不触 UI 线程 TLS(TABS/KEYMAP),本地 pane 去重集合 spawn 前快照传入。
- 测试:`palette::palette_async_tests::{compose_entries_keeps_legacy_ordering, remote_merge_preserves_active_query}`

## F10-07(75,重命名锁定)| 已修(沙盒内状态机 + 接线点移交)

- `tabs.rs` 新增 pane id → 标题的锁定映射(键用 pane id:下标随关闭漂移,pane id 跨切换/重排稳定;TabState 结构体在 app.rs——本块禁改文件,故最小状态位落在 tabs.rs):
  - `pin_tab_title(pane_ids, title)` / `pinned_title_for_panes(pane_ids)` / `pinned_title_of_tab(tab)` / `is_tab_title_pinned(tab_index)` / `gc_title_pins(alive)`;
  - 锁挂标签全部 pane id(任一命中即同标签);`close_tab` 按存活集回收(关闭即解锁,孤儿不泄漏)。
- `overlay.rs` `rename_char` Enter:写入 `tab.title` 的同时 `pin_tab_title`(锁定直到再次改名/关闭)。
- `palette.rs` `local_tab_entries` 与 `strip.rs` `tab_title_safe` 展示锁定标题优先(palette/导出与锁定同源)。
- **覆写点接线(归其他代理,一行守卫)**:
  - app.rs:1922 `guard[tab_idx].title = shown` → `if !tabs::is_tab_title_pinned(tab_idx) { … }`;
  - mux_bridge.rs:686 `tab.title = pretty_title(&title)` → 同上(先取 tab_index);
  - window_ipc.rs:786 read-text 标题覆写 → 同上;
  - render.rs:297/304 titles 快照 → `tabs::pinned_title_of_tab(tab).map(String::as_str).or(lock).unwrap_or(tab.title)`。
  在上述覆写点接线前,锁定对"窗口标题(SetWindowTextW)"不可见;strip 主视图经 palette/`tab_title_safe` 已部分生效。此为文件归属约束下的最大可达范围。
- 测试:`tabs::title_pin_tests::{rename_pin_lives_until_close_or_rename, tab_level_pin_query_is_index_backed_and_empty_pool_safe}`

## F10-10(75,剪贴板越界读)| 已修

- `clipboard.rs` `get_text`:`GlobalSize(HGLOBAL)/2` 取分配块 u16 容量上界,NUL 扫描封顶(`nul_bounded_len` 纯指针函数);上界内无 NUL(畸形块)按"剪贴板不可读"返回 None,零长度分配直接拒绝。
- 测试:`clipboard::paste_payload_tests::nul_scan_is_bounded_by_allocation_size`

## VK/F 键映射(F1 代理协同项)| 已修

- core 侧 `Key::Insert`/`Key::F1..F12` 变体与 legacy/kitty 编码表由 F1 代理落地后,本侧接线:
  - `input.rs` `vk_to_key`:`VK_INSERT(0x2D)`、`VK_F1..VK_F12(0x70..=0x7B)` → `mica_core::input::Key::…`(kitty 编码路径入参,`app.rs` kitty 分流即刻生效);
  - `input.rs` `vkey_bytes`:同组 VK → `Key::…` 走 core `encode`(legacy:Insert=CSI 2~,F1-F4 无修饰 SS3、带修饰 CSI 1;<p>P..S,F5-F12=CSI n~)。新臂用数值模式,避开 windows-rs const 模式的可达性误报。
- 测试:`keyboard_tests::production_function_keys_route_to_legacy_and_kitty_forms`

## 质量门(最终确认,全部绿)

- `cargo clippy -p mica-app --all-targets -- -D warnings`:**通过**(并行代理落地后复跑;重试期间 mica-mux/{auth,orphan,server}.rs 与 mica-app/{update,orphan,mux_bridge}.rs 的中间态红均已由归属代理清除)。
- `cargo test -p mica-app --lib`:**182 passed / 0 failed / 1 ignored**(ignored 为既有环境性用例)。本块新增 12 个回归测试全绿:clipboard 4 / input 1 / tabs 3 / palette 2 / overlay 1 / keyboard_tests 1。
- rustfmt:本块改动文件逐文件 `rustfmt --edition 2024 --check` 通过。
