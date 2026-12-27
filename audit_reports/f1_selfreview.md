# F1 终端仿真核心 自审报告(self-review)

- 审阅对象: `fix/audit-2026-12` 工作树相对 HEAD 的 F1 修复 diff
  (`git diff HEAD -- surface.rs input.rs keymap.rs protocol/kitty.rs` 中 F1-02/F1-03 相关改动)
- 输入: `audit_reports/f1.md`(原始发现)、`f1_verify.md`(交叉核验)、`f1_fix.md`(修复日志)
- 审阅方式: 只读;不采信修复日志结论,亲自逐字节比对 diff 前后语义,并向上游
  `vte-0.15.0/src/lib.rs`、`vte-0.15.0/src/ansi.rs`、`alacritty_terminal-0.26.0/src/term/mod.rs`、
  `alacritty_terminal-0.26.0/src/grid/{mod.rs,storage.rs}` 逐函数核对状态机与推行语义;
  对行为测试做 feed-by-feed 数学推演验证判别力
- 审阅日期: 2026-12-28

---

## F1-02|结论: 闭合(原发现触发链已闭合;新发现 2 处远窄于原发现的残余低估通道,列为遗留)

### 修复是否真正闭合触发链

原触发链 = 快/慢路径准入上界漏计显式滚动序列(CSI S/DL、ESC D/E)→ 历史触顶时上游
`grid::increase_scroll_limit` 静默钳位(grid/mod.rs:175-180)→ `evicted_lines` 少计 →
`monotonic_epoch`(surface.rs:488)停滞 → marks/jump_prompt/图像放置行号换算永久漂移。

逐环节核验(全部亲自读 diff 前后代码 + 上游源码):

1. **快路径已用新上界**。`surface.rs:507`(`scan.push` 单趟扫描)+ `:522-527`(准入判据
   `hist + slice_bound + len/cols + 1 + screen_lines < limit`)。修前的
   `newlines + len/cols + 1`(只数 LF)已删除。
2. **慢路径 headroom 同源失真已一并修**(f1_verify 指出的第二半)。`surface.rs:545-548`
   headroom = `chunk_bound + chunk.len()/cols + 1 + 4`;修前的收紧帽
   `.min(chunk.len() + screen_lines*4)` 已删除(该帽在 SU 密集块上会把 headroom 压回失真值)。
   淘汰记账仍按真实增长(`:551-555`,`evicted += now_hist - limit`),headroom 只放宽不收紧。
3. **扫描器与解析器同源同序、状态跨 feed 持久**。`surface.rs:505-518`:扫描先于
   untracked/alt-screen 早退路径推进;慢路径从整段扫描前快照逐块重扫(`:536-540`),
   保证跨块半截序列(如 `\x1b[` 截断在 feed 边界)归属到真正 dispatch 的那一段——
   与解析器的状态延续语义一致。
4. **`update_history` 语义核实**(排除幻影记账): alacritty grid/mod.rs:154-161,
   `update_history` 扩大时仅抬 `max_scroll_limit` **不预分配历史行**,缩小时才
   `shrink_lines` → `now_hist - limit` 恰为该块真实超额淘汰,无多计/少计。
5. **上游推行机制清单与扫描器计数一一核对**:
   - `scroll_up`(grid/mod.rs:252-307)仅在 `region.start == 0` 时 `increase_scroll_limit`
     推历史;`scroll_down`(grid/mod.rs:191-247)**从不**推历史 → CSI L(IL)/CSI T(SD)/
     ESC M(RI,term/mod.rs:1861)不计数正确。
   - SU(term/mod.rs:1485-1488)/DL(:1507-1516,`min(param, screen_lines - origin)` 后经
     `scroll_up_relative` :770-780 再钳到 region 高 ≤ 屏高)→ 扫描器
     `min(param.max(1), screen_lines)` 是真上界。
   - IND/NEL(ESC D/E,vte ansi.rs:1801-1802)→ `linefeed`;LF/VT/FF(vte lib.rs Performer
     execute :1296-1301,C0::LF|VT|FF → handler.linefeed)。
   - REP(CSI b,vte ansi.rs:1562-1570)= 对 `preceding_char` 逐次 `handler.input`(见"残余")。
6. **状态机与 vte-0.15 逐态比对**(vte lib.rs):
   - Ground:`ground_dispatch`(:722-729)对 C0 调 execute → scan Ground 计 0x0A-0x0C ✓。
   - Esc 态:`advance_esc`(:340-390)对 `0x00..=0x17|0x19|0x1C..=0x1F` **execute 且原地停留**
     (LF 推 1 行,序列继续);0x18/0x1A → Ground;0x1B 原地;0x7F/0x80-0xFF 原地 →
     scan(:302-311)逐 arm 一致。
   - CSI 态(entry/param/intermediate/**ignore** 四态,C0 全部 execute 且停留,:190/219/230/241)
     → scan 合并为单 Csi 态但保留"LF 计数 + 停留"语义(连 CsiIgnore 里的 LF 也计,与上游
     execute 行为一致,不漏)✓。
   - 参数饱和:vte `action_paramnext`(:509-517)`saturating_mul(10).saturating_add` 于
     u16 → scan `(param*10+d).min(u16::MAX)`(u32 累计)等价 ✓;参数 0 → 缺省 1
     (vte `next_param_or` ansi.rs:1553-1555 `if param != 0`)→ scan `.max(1)` ✓。
   - 前缀(0x3C-0x3F)/中间字节(0x20-0x2F)进入 collect → `('S', [])` 等空 intermediates
     分支不匹配 → 不推行;`CSI ?2026S`/`CSI >1S`/`CSI !p` 均 0 ✓(scan `plain=false`)。
   - params 满 16 时 vte 置 ignoring → `csi_dispatch` 整体跳过(ansi.rs:1545-1548),
     scan 仍计数 = 多计,方向保守安全。
   - 字符串态:OSC 体 C0 不 execute(advance_osc_string :407-435,`0x08..=0x17` 原地忽略,
     LF 不推行);DCS passthrough 体走 `put` 而非 execute(:319)→ scan Str 态不计 LF ✓。
   - CAN/SUB 在 Csi/Esc/字符串态 → Ground(vte anywhere :438-450、osc :414-418、
     dcs passthrough :320-324)→ scan 一致 ✓。

### 测试判别力

- `scroll_scan_counts_explicit_scroll_sequences`(surface.rs:2431):16 个形态断言逐个与
  上述 vte 语义人工比对全部正确(Esc/CSI 态内 LF、CAN 中止、`ESC ( D` 非 IND、OSC 体
  LF 不计、跨 feed 续接、REP/SU 钳位)——非恒真。
- 3 条行为测试数学推演(feed-by-feed 快/慢路径迁移):
  - `su_scrolls_keep_monotonic_epoch_exact`:12,000 行推送,feed1-4 快路径,feed5-6 慢路径,
    最终 evicted=2,000、epoch=12,000,推演与断言一致;且**同时覆盖快/慢两路径迁移**。
  - `ind_scrolls_keep_monotonic_epoch_exact`:feed1-9 快路径,feed10 慢路径,evicted=500、
    epoch=10,500 ✓。
  - `su_scrolls_marks_stay_accurate_past_scrollback_cap`:旧公式下 est = 0 + 100/40 + 1 = 3,
    9,950+3+10 < 10,000 快路径放行 → 上游钳位丢 50 → epoch=10,000 ≠ 断言 10,050、
    marks 行整体 -50 漂移,**两条断言在修前必失败** → 判别力实锤(与 fix log 的
    revert 实测相互印证)。

### 残余(自审新发现;均远窄于原发现,不改变闭合结论,列为可选加固项)

1. **REP 重复宽字符可低估 ≤2×**:vte 的 `('b', [])`(ansi.rs:1562-1570)是对
   `preceding_char` 逐次调 `handler.input`,alacritty `input` 对宽字符占 2 列
   (term/mod.rs:1062-1131,宽字符 + spacer + wrapline);扫描器的 REP 上界
   `param/cols + 1`(surface.rs CSI final 分支)按 1 列/次计。窄屏(小 cols)+大参数+
   宽字符前趋时实际折行可达 ~2×param/cols,快路径可放行至钳位,残余漂移幅度
   上限 ~param/cols 行。触发需同时满足:tracked 模式 + REP 前趋为宽字符 + 历史近上限。
2. **DCS 体裸 0x9C(ST 的 C1 字节)分歧**:vte `DcsPassthrough` 在 0x9C 退出到 Ground
   (lib.rs:331-334),scan 的 Str 态仅在 BEL/ESC/CAN/SUB 退出(surface.rs Str 分支)→
   0x9C 之后的 LF 上游推行而 scan 计 0。仅对抗性流可构造(合法 DCS 以 `ESC \` 结尾,
   合法 UTF-8 中 0x9C 只作续字节),无已知现实触发者。

其余全部 scan/parser 分歧方向均为"多计"(scan 更保守):快路径更早退到慢路径、headroom
更大,淘汰记账按 `now_hist - limit` 真实值,多计不产生静默钳位,无害。

---

## F1-03|结论: 闭合

1. **Key 枚举**新增 `Insert`/`F1`..`F12`(input.rs:47-60)。
2. **legacy encode 与 xterm 基线逐字节比对**(input.rs:158-174 + tilde/cs 闭包 :116-129):
   - F1-F4 无修饰 SS3 `\x1bOP..OS` ✓(xterm 默认);带任意修饰回落 `CSI 1;<p>P..S`
     (SS3 无修饰参数位,xterm `modifyFunctionKeys` 同款)✓;
   - F5-F12 = `CSI 15/17/18/19/20/21/23/24~` ✓(xterm 码位,无 22 ✓);
   - Insert = `CSI 2~` ✓;DECCKM(app_cursor)不影响功能键 ✓(与 xterm 一致,DECCKM
     只切导航键);Alt = meta ESC 前缀(input.rs:177-184),与既有导航键行为一致;
   - 修饰编码 `xterm_param = 1+shift+2alt+4ctrl`(input.rs:27-29)与 xterm 修饰位一致 ✓。
3. **kitty 编码表**(kitty.rs:117-129):Insert=(2,`~`)、F1-F4=(1,`P/Q/R/S`)、
   F5-F12=(15/17..21/23/24,`~`)——kitty 规范的 legacy 功能键形态,与文件既有
   PgUp/Del 策略一致;无修饰时产 `CSI 1;1P` 而非 SS3,与文件既有箭头 `CSI 1;1A`
   同款(kitty 协议合法形态,`:1` 显式修饰=1 被严格解析器接受),非回归。
   `every_key_variant_encodes` 数组同步补 13 项(kitty.rs:341-372)✓。
4. **keymap**:`parse_trigger` 补 `f1`..`f12`(keymap.rs:286-297,顺带闭合 f1_verify 记录的
   "文档声称 f5 语法但实现缺失"缺陷);`f13` 正确落单字母判定失败返回 None(keymap.rs:584
   测试);`format_trigger` 补 `Insert`/`F1-F12`(keymap.rs:234-246,枚举扩展的穷尽性要求)。
5. **穷尽 match 全仓排查**(Key 消费点逐一 grep):mica-core 三处
   (input.rs encode / keymap.rs format_trigger / kitty.rs kitty_encode,后者 Grave→None)
   全部补 arm;mica-app 两处也已在工作树补齐——`app/input.rs` vk_to_key(:252-264,
   0x2D/0x70-0x7B)、vkey_bytes/vk_to_trigger(:276,:305-318,并行代理完成)、
   `app/quickterm.rs` hotkey_binding(:1022-1044+,fix log 交接项 3 已被吸收);
   `app.rs` 仅 import 未穷尽 match。无遗漏 match 点。
6. **测试判别力**:`function_keys_encode_xterm_baseline` 13 键逐字节断言;
   `function_keys_with_modifiers` 断言 `Ctrl+F1=\x1b[1;5P`、`Shift+F4=\x1b[1;2S`、
   tilde 族嵌参数、Alt 前缀 + F1-F4 带 Alt 回落 CSI、DECCKM 两模式同形;
   `parse_trigger_f_keys_and_display` 断言解析/查表命中/显示往返。全部精确字节/结构断言。

---

## 引入回归检查(F1)

1. **新状态机对正常 LF 流**:Ground 态单字节 match(0x0A-0x0C / 0x1B / 其余忽略),
   单趟 O(n),与修前的 `filter(== b'\n')` 计数同量级;untracked/alt-screen 模式也推进
   (surface.rs:509-518)保持与解析器流同步,额外成本一次线性扫描。无吞吐回归
   (门禁 lib 测试 0.51s 全绿佐证)。
2. **数值面**:slice_bound ≤ len(每字节 ≤1 行)、REP ≤ param/cols+1,均 u64 内;
   `scrollback_limit + headroom as usize` 无溢出;headroom 放宽只影响 grid 的
   `max_scroll_limit` 上限(不预分配,见上文 update_history 核实),无内存回归。
3. **Key 新变体**:穷尽 match 点全数覆盖(见 F1-03 第 5 条),mica-core 编译/测试通过;
   kitty.rs 中 F2-05 分块的并行改动(Enter/Tab/Backspace legacy 例外)与 F1-03 表项
   无冲突(该例外只覆盖三键,不触及功能键分支)。
4. **未触碰面**:F1 修复未改 graphics.rs/sidecar.rs/mica-app;surface.rs 其余逻辑
   (marks/graphics/damage)未动。

## 门禁结果(F1)

- `cargo test -p mica-core --lib`:**275 passed / 0 failed / 3 ignored**;
  10 条 F1/F3 新测试按名过滤单跑全绿(scroll_scan/su_scrolls×2/ind_scrolls/
  function_keys×2/key_remap_duplicate/palette×2/parse_trigger_f_keys)。
- `cargo clippy -p mica-core --all-targets -- -D warnings`:**通过,0 警告**。
