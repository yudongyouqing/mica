# F1 修复日志(fix/audit-2026-12 工作树)

- 修复人: F1 修复代理(独立会话)
- 日期: 2026-12-28
- 依据: `audit_reports/f1.md`(阶段一)与 `audit_reports/f1_verify.md`(交叉核验);只修 ≥75 分两条:F1-02(100)、F1-03(100)。F1-01/F1-05 已证伪不修;F1-04/F1-06(50 分)未修。
- 改动文件(全部在许可清单内):
  - `crates/mica-core/src/surface.rs`(F1-02,独占)
  - `crates/mica-core/src/input.rs`(F1-03)
  - `crates/mica-core/src/keymap.rs`(F1-03)
  - `crates/mica-core/src/protocol/kitty.rs`(F1-03,仅功能键表条目最小追加 + 既有 `every_key_variant_encodes` 数组同步补项)
- 未触碰: graphics.rs / sidecar.rs(另一代理已改,只读未动)、mica-app 全部、frame.rs / docs(用户 WIP)。

---

## F1-02|修复完成|advance_tracked 滚动序列失真 → epoch 停滞

### 根因回顾(核验版)

快路径准入上界 `newlines + len/cols + 1` 与慢路径 headroom(`chunk_nl + len/cols + screen_lines + 4` 再 `.min(len + screen_lines*4)` 收紧)都漏计显式滚动序列(CSI S/SU、CSI M/DL、ESC D/IND、ESC E/NEL);历史上限触顶时上游 `grid::increase_scroll_limit` 静默钳位(无通知),`evicted_lines` 少计 → `monotonic_epoch()` 恒偏小 → marks/jump/图像放置行号换算永久漂移且不可自愈。

### 修复方案(扫描上界,非静态放大)

采用核验报告的替代方向("块内检测显式滚动序列的计数"),比保守静态放大更精确,保住快路径的准入价值:

1. **新增 `ScrollScan` 扫描器**(surface.rs):与主 parser 同源同序逐字节推进的微型 vte 状态机(`Ground/Esc/EscIntermediate/Csi/Str` 五态),返回本段字节"推入 scrollback 历史行数"的保守上界。逐条对照 vte-0.15 `ansi.rs` dispatch 表与 alacritty_terminal-0.26 `term` 实现核实过的全部推行机制:
   - C0 LF/VT/FF → `linefeed`(1 行/字节;**Esc/Csi 态内同样 execute 且序列继续**,vte `advance_esc`/`advance_csi_*` 行为);
   - ESC D(IND)/ ESC E(NEL)→ `linefeed`(1 行/2 字节;带中间字节如 `ESC ( D` 是字符集切换,不计);
   - CSI `S`(SU)/ CSI `M`(DL):`min(首参数, 屏高)` 行(DL 光标在滚动区顶时经 `scroll_up_relative` 同样推历史;参数 0 → 缺省 1,与 `next_param_or` 一致);
   - CSI `b`(REP):重复打印首参数个字符,折行 ≤ 参数/列数 + 1;
   - 带前缀(`<=>?`)或中间字节的序列在上游要求空 intermediates(`('S', [])`)才触发滚动 → 不计数;OSC/DCS/SOS/PM/APC 字符串体不进 dispatch → 不计数(其中 LF 不 execute);CAN/SUB 中止;参数饱和 u16::MAX(与 vte `action_paramnext` 同款);
   - 其余机制(IL/RI/SD/CR/HT/CUP 等)只挪光标不推历史,不计数。折行项保留 `len/cols + 1`(对任意字节组成都是上界)。
2. **状态跨 feed/跨块持久**(`Surface.scroll_scan` 字段):半截序列(如 `\x1b[` 在 feed 边界截断)归属到真正 dispatch 的那一段,快/慢路径均不漏。`advance_tracked` 每段先扫描(含无标记/备用屏提前返回路径,保持与解析器字节流一致),快路径准入用"扫描上界 + 折行 + 屏高松弛";慢路径从整段扫描前快照逐块重扫,headroom 用同一上界(+4 松弛,只放宽不收紧——淘汰数仍按 `now_hist - limit` 真实增长记账,故整段记账在 headroom 有界的前提下恢复精确)。
3. **headroom 旧 `.min(len + screen_lines*4)` 收紧帽删除**(核验指出的"slow path 同源失真"的第二半)。

### 回归测试(surface.rs,修后全绿;已实证判别力)

- `scroll_scan_counts_explicit_scroll_sequences`:扫描器逐形态单元测试(LF/VT/FF、IND/NEL、SU 钳位/缺参/参数 0、DL、REP 折行、前缀/中间字节不计数、OSC 体 LF 不计数、`ESC ( D` 非 IND、Esc/CSI 态内 C0 仍 execute、CAN 中止、跨 feed 续接)。
- `su_scrolls_keep_monotonic_epoch_exact`:40×10 屏,`\x1b[5S`×2400 推 12,000 行 → 饱和 10,000 + 淘汰 2,000,断言 `monotonic_epoch() == 12_000`。
- `ind_scrolls_keep_monotonic_epoch_exact`:`\x1b[10;1H` 落底后 ESC D×10,500 → epoch 精确 10,500。
- `su_scrolls_marks_stay_accurate_past_scrollback_cap`(消费者症状):历史灌到 9,950 后落标记,`\x1b[5S`×20(实际 100 行,旧上界估 3 行)触顶丢 50 行;断言 epoch == 10,050 且 `shell_marks()[0].line` 精确指向 `MARK_A`(修前漂移到 -50)。
- **判别力实证**:临时把 `advance_tracked` 恢复为旧估计公式,三条行为测试全部 FAILED;恢复修复后全绿。

---

## F1-03|修复完成|F1-F12/Insert 功能键零编码路径

### 修复内容(四处中的 core 三处 + keymap)

1. **`input.rs` Key 枚举**:新增 `Insert`、`F1`..`F12` 变体(命名即 F10 代理对接 VK 表所需)。
2. **`input.rs` encode 补 xterm 基线**:
   - Insert = `CSI 2~`(带修饰 `CSI 2;<p>~`);
   - F1-F4:无修饰 SS3 `OP..OS`;带任意修饰回落 `CSI 1;<p>P..S`(SS3 无参数位,xterm 同款);
   - F5-F12 = `CSI n~`,n = 15/17/18/19/20/21/23/24(无 22);
   - Alt 走既有 meta 前缀(如 Alt+F5 = `ESC ESC [15;3~`);DECCKM 不影响功能键。
3. **`protocol/kitty.rs` 功能键表追加**(最小 diff,不重排他人改动):kitty 规范 legacy 功能键形态,与既有 PgUp/Del 策略一致——Insert=(2,`~`)、F1-F4=(1,`P/Q/R/S`)、F5-F12=(15/17..21/23/24,`~`);不产 57346+ PUA 码(与文件既有注释一致:PUA 是应答身份码非编码形态)。`every_key_variant_encodes` 数组同步补 13 项。
4. **`keymap.rs`**:`parse_trigger` 补 `f1`..`f12` 分支(顺带修复核验报告记录的"文档声称 `f5` 语法但实现缺失"缺陷,`f13` 正确拒绝);`format_trigger` 补 `Key::Insert`/`Key::F1..F12` 显示(枚举扩展的穷尽性要求)。

### 回归测试

- `input::tests::function_keys_encode_xterm_baseline`:F1-F4 SS3、F5-F12/Insert 的 8 个 tilde 码位逐条断言。
- `input::tests::function_keys_with_modifiers`:Ctrl/Shift/Alt 修饰形态 + DECCKM 两模式同形。
- `keymap::tests::parse_trigger_f_keys_and_display`:`f5`/`ctrl+shift+F12` 解析、`f13` 拒绝、绑定查表闭环、`format_trigger` 显示。
- `protocol::kitty::tests::every_key_variant_encodes`:扩展后全变体可编码(既有测试)。

---

## 跨文件交接备注(app 侧归 F10 / 后续,本次未动)

端到端按键仍需 app 侧三处配合后才能全通(core 侧编码已就绪):

1. `crates/mica-app/src/app/input.rs` `vk_to_key`(kitty 路径,行 189-206)与 `vkey_bytes`(legacy 路径,行 229-246):补 `0x70..0x7B`(VK_F1..VK_F12)→ `Key::F1..F12`、`0x2D`(VK_INSERT)→ `Key::Insert`。
2. 同文件 `vk_to_trigger`(行 209-227):补 F 键 → `TriggerKey::Key(Key::F1..F12)`,使 `f5=check_for_updates` 这类用户键位真正可触发(本次 keymap 侧解析已就绪,app 不映射前处于惰性)。
3. **编译性依赖(重要)**:`crates/mica-app/src/app/quickterm.rs:939-954` `hotkey_binding` 内层 `match key` 是无兜底的穷尽匹配,`Key` 新增变体后 mica-app 恢复编译时必须补 arm(建议 `Key::Insert => 0x2d`、`Key::F(n) => 0x70 + n - 1`);另 `app.rs:20` 的 `use mica_core::input::Key` 若有同类穷尽匹配需同查。当前 mica-app 因并行代理的在途改动本身不可编译(`palette.rs` 保留字 `gen`、`update.rs`/`mux_tray.rs` windows 导入、`tabs.rs` 等),上述为恢复编译时的已知必改点。

## 门禁结果

- `rustfmt --check`(逐文件,4 个改动文件):通过。
- `cargo clippy -p mica-core --all-targets -- -D warnings`:通过(0 警告)。
- `cargo test -p mica-core`:全绿(lib 275 passed / 0 failed;全部集成目标 0 failed;期间未遇他人中间态编译错,未发生等待重试)。
- 未执行任何 `git add` / `git commit`。
