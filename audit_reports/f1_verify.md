# F1 交叉核验报告

- 核验对象: 阶段一报告 `audit_reports/f1.md` 的全部 6 条发现(dev @ 4076bd6,以当前工作树为准)
- 核验方式: 独立交叉核验,不采信阶段一结论;每条按"待证伪假设"逐跳回查源码(mica-core/mica-app 全部亲 Read),并向上游 `alacritty_terminal-0.26.0`(`~/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/`)与 `vte-0.15.0` 交叉核对控制序列语义
- 核验日期: 2026-12-27
- 结果概览: 2 条维持/加强(100 分 ×2),2 条降级为低危真实项(50 分 ×2),2 条证伪为误报(25 分 ×2)

---

## F1-01｜25｜误报:OSC 52 读向在当前代码下根本不可达——上游 `Config.osc52` 默认 `OnlyCopy` 在 `clipboard_load` 处直接拒绝,mica 从未覆写该字段;"读向默认全开无护栏"的前提不成立

### 核验过程

1. **引用定位属实但前提错误**。`crates/mica-core/src/surface.rs:209-215` 确实存在无上限的 `Event::ClipboardLoad` 处理(释放锁后调 provider、应答 `fmt(&text)` 入 `pty_writes`),写向 `ClipboardStore`(203-208)确有 100 KiB 护栏。`surface.rs:804-806` `take_pty_writes` 是裸 `mem::take`,`surface.rs:1061-1063` `set_clipboard_provider` 注册真实剪贴板读取;app 侧回写 `crates/mica-app/src/app.rs:1897-1900`(逐条 `stage_input`,无上限)与 `pty_bridge.rs:39`(`UI_BATCH_BYTES = 256 * 1024`)也核实无误。**但这一切只是"事件处理器存在",不等于"字节流可达"。**

2. **决定性反证——上游门控**。`alacritty_terminal-0.26.0/src/term/mod.rs`:
   - 352-353 行:`Config` 有 `pub osc52: Osc52` 字段;356-367 行 `impl Default` 中 `osc52: Default::default()`。
   - 369-385 行:`#[derive(... Default)] pub enum Osc52 { Disabled, #[default] OnlyCopy, OnlyPaste, CopyPaste }`——**默认 `OnlyCopy`**。
   - 1726-1730 行 `clipboard_load`:
     ```rust
     if !matches!(self.config.osc52, Osc52::OnlyPaste | Osc52::CopyPaste) {
         debug!("Denied osc52 load");
         return;
     }
     ```
     默认配置下 `\x1b]52;c;?` 在这里被静默拒绝,**`Event::ClipboardLoad` 根本不会发出**。vte 分发本身存在(`vte-0.15.0/src/ansi.rs:1482-1491`:`b"?" => self.handler.clipboard_load(...)`),但被上游 Handler 第一道闸拦下。

3. **mica 侧从未开启读向**。全 crates grep `Osc52|osc52`:仅命中 surface.rs 两个测试名,**没有任何代码设置 `Config.osc52`**。唯一的 Term 构造点在 `surface.rs:302-311`:
   ```rust
   let config = Config {
       scrolling_history: scrollback_limit,
       kitty_keyboard: true,
       ..Default::default()      // osc52 = OnlyCopy → load 全拒
   };
   let term = Term::new(config, &size, proxy.clone());
   ```
   也就是说,mica 恰好处在阶段一报告要求达成的"kitty/alacritty 等主流终端对读向默认禁用"状态——护栏在库层,而报告只查了 mica 自己的护栏。

4. **为何阶段一会误判**:`surface.rs:1534-1558` 的 `osc52_store_and_load_roundtrip` 测试是 **直接调 `s.proxy.send_event(Event::ClipboardLoad(...))`**,绕过了上游 parser 的拒绝逻辑,只证明 EventProxy 处理器可用;端到端测试 `osc52_sequence_feed_reaches_store`(1562-1573)只喂了写向序列。两测试都不能证明读向字节流可达。

5. **触发链判定**:`\x1b]52;c;?`(PTY 输出)→ vte OSC dispatch → `Term::clipboard_load` → **[拒绝,return]** → EventProxy::send_event(CloudboardLoad) 永不发生 → OOM 放大场景(23,000 条 × base64(5 MB) ≈ 150 GB)整体为不可达推演。剪贴板外泄链同理死亡。

### 修正与备注(硬化价值保留)

- 原 Critical 定级不成立,应撤销;`surface.rs:209-215` 的裸处理可降格为"潜在隐患/纵深防御"注记:若未来任何人把 `osc52` 设为 `CopyPaste`(或上游改默认),无界应答 + UI 线程同步 `provider()` 会立即变成 F1-01 原描述的真实事故。建议在 handler 内补一个与写向对称的 100 KiB 截断,并加一条"喂入 `\x1b]52;c;?` 后 `pty_writes` 必须为空"的端到端回归测试,把上游门控锁进测试。
- 另注:阶段一引文 "surface.rs:203-207" 实际为 203-208(含尾括号),20 行级偏移无实质影响。

---

## F1-02｜100｜实锤:快路径行数上界对 CSI SU / ESC IND(IND→linefeed)确实失真,上游静默钳位致 `evicted_lines` 永久少计,marks/jump/图像 epoch 漂移不可自愈;且 slow path 的 headroom 同源失真,缺陷比原报告略宽

### 核验过程

1. **mica 侧代码逐字属实**。`surface.rs:344-394` `advance_tracked`:351 行 tracked 门控(`marks/graphics 非空`);357-366 行快路径:
   ```rust
   let newlines = slice.iter().filter(|&&b| b == b'\n').count();
   let max_new_lines = newlines + slice.len() / cols + 1;
   if hist + max_new_lines + self.size.screen_lines < self.scrollback_limit {
       self.advance_parser(slice);   // 不跟踪淘汰
       return;
   }
   ```
   该上界只计 LF 与折行;`surface.rs:339-341` `monotonic_epoch = evicted_lines + history_size`;消费方 `shell_marks`(588-601,`line - (now - r.epoch)`)、`jump_prompt`(934-974)、`visible_images`(822-829 传 `monotonic_epoch()`)全部依赖其单调性——引用定位与语义均核实无误。

2. **上游链路逐跳落实**(此前未敢确信的两点均已亲证):
   - CSI S:`vte-0.15.0/src/ansi.rs:1736` `('S', []) => handler.scroll_up(next_param_or(1) as usize)` → `term/mod.rs:1485-1488` `scroll_up` → `scroll_up_relative`(770-790,lines 钳到 region 高度)→ `grid.scroll_up(&region, lines)`。
   - ESC D(IND):`vte ansi.rs:1801` `(b'D', []) => self.handler.linefeed()` → `term/mod.rs:1423-1433` `linefeed`(cursor 到 scroll_region 底时 `scroll_up(1)`)。
   - `grid/mod.rs:252-307` `scroll_up`:272-274 行 `region.start == 0`(默认 scroll region 即如此)→ `increase_scroll_limit(positions)` + 整缓冲上旋,把行推入历史。
   - **静默钳位实锤**:`grid/mod.rs:175-180`:
     ```rust
     fn increase_scroll_limit(&mut self, count: usize) {
         let count = min(count, self.max_scroll_limit - self.history_size());
         if count != 0 { self.raw.initialize(count, self.columns); }
     }
     ```
     历史触顶时 count 钳 0、无任何计数/事件;后续 `raw.rotate(-positions)` 把最老历史行卷回屏幕区并被 304-306 行 reset 清空——**行内容静默丢失,`history_size()` 恒为 max_scroll_limit**。mica 快路径期间无人调 `update_history`(那是 slow path 专用,surface.rs:382-391),故 `evicted_lines` 少计整个饱和窗口的推送量。

3. **可达性与后果推演**(确定性 PoC):40 列屏、shell 集成 marks 在册(常态),hist ≈ 9,870 时喂 4 KB 的 `\x1b[10S` × 800:est = 0 + 100 + 1 = 101,9,870+101+24 < 10,000 → 快路径放行;实际推送 8,000 行 → 饱和于 10,000,约 6,870 行静默丢失,`evicted_lines` +0;此后 hist=10,000,快路径判据 `10000+est+24 < 10000` 恒假 → 永远走 slow path(前向记账恢复正确),但**已丢失的 E 行无任何机制可补**——所有此前 MarkRecord 换算后整体漂移 E 行(大部分落到 `min_line = -history` 之外被过滤,幸存者指向错行),jump_prompt 跳错、图像放置错位。永不自愈属实(epoch 只做加法,无可观测校正点)。
4. **测试盲区属实**:`surface.rs:2221-2261` `shell_marks_stay_accurate_past_scrollback_cap` 全程 `"fill line\r\n"` × 200 × 51——纯 LF 形态,该形态下估计恰好无偏(newlines 精确、折行 ≤ len/cols + 1 松弛),测试必然通过;无 SU/IND 用例。
5. **对原报告的一处修正(结论加强,非削弱)**:原报告第 6 点称"跟踪路径(slow path)的记账在任何上界下都精确"。不成立:slow path 的 headroom(surface.rs:380-381)用的是**同一个失真估计**(`chunk_nl + chunk.len()/cols + screen_lines + 4`)。SU/IND 密集块的实际新增行数超过 headroom 时,历史会在抬高后的上限 `limit+headroom` 处同样静默钳位,`evicted += now_hist - limit` 照样少计。即缺陷面 = 快路径 + slow path 两个准入判据,修复时需一并处理。

### 结论

代码实锤、上游无拦截、可构造确定性复现;定级 Required 恰当,甚至略保守。修复方向原报告给出的保守上界(`(len - newlines)/2`,以 2 字节/行的 `ESC D` 为最坏编码密度)对快路径成立;slow path 的 headroom 应改用同一保守界。

---

## F1-03｜100｜实锤:F1-F12 / Insert 零编码路径,WM_KEYDOWN 双表双 None → 0 字节入 pty,无任何兜底;htop/vim/mc 等功能键在 Mica 中确定性失效

### 核验过程

1. **枚举与编码器缺口属实**。`input.rs:32-49` `Key` 枚举 = Enter/Backspace/Tab/Escape/四向/Home/End/Delete/PageUp/PageDown/Grave,无 F1..F12/Insert 变体;`input.rs:99-151` `encode` 只覆盖枚举子集;`kitty.rs:61-107` `kitty_encode` 的功能键表(79-95 行)同样无功能键码点。引用定位(input.rs:33-49、99-151、kitty.rs:61)核实无误。
2. **app 侧两张 VK 表缺口属实**。`app/input.rs:189-206` `vk_to_key`(kitty 路径)无 0x70..0x7B / VK_INSERT(0x2D);`app/input.rs:229-246` `vkey_bytes`(legacy 路径)同样没有;`app.rs:925-948` WM_KEYDOWN 分流确认:kitty `flags.any() && vk_to_key → None` 回落 legacy `vkey_bytes → None` → **不 stage 任何字节**。全 mica-app grep 无硬编码 F 键序列(`\x1b[15~`/`\x1bOP`/`\x1b[2~` 零命中),编码器仅 `input::encode` 与 `kitty_encode` 两处,共用同一 `Key`。
3. **无兜底确认**:F1-F12/Insert 不产 WM_CHAR(Windows TranslateMessage 对无字符映射 VK 不投递),`app.rs:835-851` WM_CHAR 路径帮不上;keymap 也拦截不了——`keymap.rs:75-80` `TriggerKey` 只有 Key/Letter/Digit/Insert 四型,`vk_to_trigger`(app/input.rs:209-227)对 F 键返回 None。附带发现:`keymap.rs:243` 文档声称支持 `f5` 触发器语法,但 `parse_trigger`(245-294)无 `f5` 分支——"f5" 落入单字母判定失败返回 None,文档与实现不符(顺带记录,可另开小修)。
4. **触发确定性**:任意 TUI 中按 F1..F12 或独立 Insert → 零字节写入,必现。与 kitty 协议开关无关(两路共用 Key)亦属实。

### 结论

原报告定位、机制、后果全部核实,定级 Required 恰当(功能缺失面广,非崩溃类)。xterm 基线序列(F1-F4 SS3 `OP..OS`、F5=`\x1b[15~`…F12=`\x1b[24~`、Insert=`\x1b[2~`)与 kitty 功能键码点补齐建议照单采纳。

---

## F1-04｜50｜降级:bit20 丢弃与"查询应答 vs 编码门控"双事实确为真实遗漏(代码证据全数核实),但实际触发面极窄,且原报告的后果 (b) 归因错误

### 核验过程

1. **四个代码事实全部核实**:
   - `surface.rs:869-887` `kitty_flags` 的 `KITTY_BITS` 只有 4 项(1<<18/19/21/22),872-873 行注释"位值与上游 TermMode(1<<18..22)锁死"自认覆盖全区间——1<<20 确为遗漏;
   - `kitty.rs:27-30` `KittyFlags` 四常量无 bit20;
   - 上游 `term/mod.rs:77` `const REPORT_ALTERNATE_KEYS = 1 << 20` 存在(原引 75-79 行准确);
   - 查询应答含 bit20:`term/mod.rs:1275-1285` `report_keyboard_mode` 把 mode 栈顶 `bits()` 原样回 `\x1b[?{n}u`(经 `Event::PtyWrite` → surface.rs:180 → `pty_writes` 回写),而 app 编码门控读的是被过滤的 `kitty_flags().any()`(app.rs:934-935)——同一流内两套事实成立。
2. **但后果归因需修正**:
   - 原报告后果 (b)"与其他位组合开启时 kitty CSI-u 缺 alternate-keys 字段"——**这不是 KITTY_BITS 过滤造成的**:即便 bit20 透传,本地编码器(kitty.rs:61-107)本来就不实现 alternate 字段(顺带:bit22 的 associated-text 字段同样从不携带)。过滤丢弃的唯一独有后果是 (a);
   - 后果 (a)"仅启用 bit20 时 `flags.any()` 为 false → 回落 legacy"成立,但"仅设 flag 4(alternate keys)"的 kitty 客户端在已知实现中不存在(flag 4 是叠加型增强位,单独设置本身无意义),属 spec 合法、现实未见的状态。
3. **触发链**:TUI 发 `CSI > 4u` → 上游 mode 栈置位 → `CSI ? u` 应答 `\x1b[?1048576u` → 本地 `kitty_flags()` 过滤后 = 0 → legacy 编码。链路逻辑完整,但入口(纯 bit20 客户端)现实概率 ≈ 0;组合开启时程序实际感知到的只有"编码器缺 alternate 字段",与有无此过滤无关。

### 结论

真实的状态一致性缺口(值得补齐:常量 + 表项 + 文档标注"编码器忽略 alternate/text 字段"),但无已知的现实触发者、且主诉后果 (b) 误归因,按"理论风险"降级为 50。若后续发现纯 bit20 客户端(或 mica 决意实现 alternate 字段),应回升至 75 并同步实现编码。

---

## F1-05｜25｜证伪:前提(图像入库后恒走 ESC 分界路径)属实,但复杂度论断 O(n·k)~O(n²) 是对循环的误读——`position` 短路且各段扫描区间不相交,总代价是一次额外 O(n) 线性扫描,不存在吞吐塌方

### 核验过程

1. **前提核实为真**。`graphics.rs:1248-1250` `is_empty = images.is_empty() && placements.is_empty() && pending_kitty.is_none()`;`graphics.rs:1269-1277` `KittyAction::Transmit | TransmitDisplay => apply_transmit`,`1422` 行 `store_image` → `1521` `images.insert(...)` 在 **placement 之前**执行,`1431-1433` 仅 TransmitDisplay 追加 `place`。故单次 `a=t`(只传不显)即令 `is_empty()` 恒 false,`surface.rs:401-418` `advance_parser` 从此对每次 feed 走 ESC 分界循环——会话级不回落属实(除非显式 `a=d,A` 全删)。

2. **复杂度论断证伪**。分界循环逐字重放:
   ```rust
   let mut pos = 0;
   while pos < slice.len() {
       let boundary = slice[pos + 1..]
           .iter()
           .position(|&b| b == 0x1b)      // 在第一个 ESC 处短路
           .map(|rel| pos + 1 + rel)
           .unwrap_or(slice.len());
       self.parser.advance(&mut self.term, &slice[pos..boundary]);
       self.observe_alt_transition();
       pos = boundary;
   }
   ```
   第 i 次迭代扫描区间为 `[pos_i + 1, boundary_i]`,且 `pos_{i+1} = boundary_i`——**各次扫描区间两两不相交,并集恰为 `[1, len)`**。每个字节在整个循环中至多被 `position` 比较**一次**,总比较次数 = n(4 KiB 块 ≈ 4,096 次,而非原报告的 8.4M 次)。原报告把每段扫描当成了"从 pos+1 一路扫到块尾"(各自 O(n) → 总 O(n·k)),忽略了 `position` 在首个匹配处短路。ESC 洪流(k ≈ n/2)下总扫描仍是 O(n);额外代价只剩 k 次 `parser.advance` 调用的固定开销(每段几次指令级)与 `observe_alt_transition` 的两次位测——按每秒数百块 4 KiB 计为毫秒级,远非"渲染线程被吃满"。

3. **语义无害佐证**:vte Processor 的序列状态跨 `advance` 调用延续,且 ESC 永不出现在 CSI/OSC 序列内部(ESC 即重置解析状态),按 ESC 切分对状态机透明;OSC 的 ST 终止符(`\x1b\\`)跨段的情形由 parser 挂起机制自然处理。sidecar/graphics 扫描器本就独立逐字节扫描全块,分界扫描属于同一量级的附加一趟。
4. **与 F1-02 的叠加说法**:"图形在架 ⇒ tracked 慢路径"属实(surface.rs:351),但这属于 F1-02 的准入判据问题,慢路径本身是 O(块) 分块推进,无二次方成分。

### 结论

结构性事实(图形存在 ⇒ 会话内恒走分界路径)成立,但作为"Required 性能塌方"不成立:实际是可忽略常数开销,代码注释(surface.rs:397-400)也明示这是备用屏转换观测的有意设计。按"理解错误"记 25。可选卫生项:预先单趟收集 ESC 下标再切分可省掉重复借用切片的边界计算,属微优化,不构成缺陷。

---

## F1-06｜50｜降级:通知队列静默丢最旧、与 marks 溢出契约双标——不一致性证据确凿,但消费端语义(badge last-wins)使实际用户面影响趋零,属契约卫生项

### 核验过程

1. **双标证据核实**。`surface.rs:555-560`:
   ```rust
   SidecarEvent::Notification(notif) => {
       if self.pending_notifications.len() >= 64 {
           self.pending_notifications.pop_front();     // 无任何溢出标记
       }
       self.pending_notifications.push_back(notif.clone());
   }
   ```
   对照 marks 侧(536-539):`pop_front` 同时置 `shell_mark_overflow = true`;641-646 行 `take_shell_mark_overflow` 的契约注释原话即"silently treating it as a complete stream is unsafe"。通知队列确实违背自家契约(无 `take_notification_overflow`,grep 全仓无对应符号)。原报告定位 555-559/536-539/641-646 均准确。

2. **触发条件与真实后果评估**。排空点在 `app/window_ipc.rs:405-428` `observe_output`(app.rs:1909 每轮 WM_APP_RENDER 调用):对每条通知构造 badge 并 `events::publish(BadgeChanged)`。关键事实:**badge 本身是 last-wins 覆盖语义**(406-427 行,循环内反复覆盖 `t.badge`),即使 65 条全量送达,用户最终也只看到最后一条——静默丢弃第 1..64 条对"用户看到什么"几乎无差;真正受损的只有 `WatchEvent::BadgeChanged` 事件流订阅者(事件序列不完整)。单帧窗口(~16ms)内涌入 >64 条 OSC 9 需要恶意流或异常批量工具,正常构建输出达不到。
3. **恶意灌入角度**:对恶意流,丢弃反而是符合预期的限流行为(无界保留才是缺陷);缺的只是"让消费方知道被限流了"的信号。

### 结论

真实且值得修(复用 marks 的 overflow 标志模式,十几行改动,顺带把 cap 从魔法数 64 提为命名常量),但按"功能未闭环/事件流完整性"定级,实际用户面损失趋零,降级 50(卫生/一致性项)。原报告"长时间构建的提示静默丢失"的表述偏重:构建场景一次排空窗口内堆积 64 条以上提示的情形并不现实,且 badge 只显示最后一条。

---

## 汇总表

| ID | 原级别 | 得分 | 核验结论 |
|---|---|---|---|
| F1-01 | Critical | 25 | 误报:上游 `Config.osc52` 默认 `OnlyCopy`,`clipboard_load` 直接拒绝;mica 从未覆写,读向字节流不可达,外泄/OOM 场景均不成立(潜在隐患保留硬化建议) |
| F1-02 | Required | 100 | 实锤:快/慢路径上界均对 SU/IND 失真 + 上游静默钳位 → epoch 永久停滞,marks/jump/图像漂移不可自愈;修正:slow path headroom 同源失真,缺陷面比原报告更宽 |
| F1-03 | Required | 100 | 实锤:F1-F12/Insert 在 Key 枚举、kitty 表、两张 VK 表、keymap TriggerKey 四处全部缺失,无 WM_CHAR 兜底,按键必现零输出 |
| F1-04 | Required | 50 | 真实但不一致项:bit20 丢弃 + 查询应答双事实确凿;后果 (b) 归因错误(编码器本就不实现 alternate 字段),纯 bit20 客户端现实不存在,降级理论风险 |
| F1-05 | Required | 25 | 证伪:图像入库恒走分界路径属实,但 `.position` 短路使各段扫描不相交,总代价单趟 O(n),O(n·k)/O(n²) 与"吞吐塌方"系误读循环所致 |
| F1-06 | Required | 50 | 真实但降级:通知溢出无信号、与 marks 契约双标确凿;badge last-wins 消费语义使实际影响趋零,属契约卫生项 |

**统计**:6 条中 ≥75 分 2 条(F1-02、F1-03,均 100);50 分 2 条(F1-04、F1-06);25 分误报/证伪 2 条(F1-01、F1-05)。

**跨分块转交备注**(阶段一报告"范围外备注"复核):`app/clipboard.rs` 的 bracketed paste(DECSET 2004)注入面备注未在本分块深核,维持转交 F-App 分块跟进的建议;`keymap.rs:243` 文档 `f5` 语法与 `parse_trigger` 实现不符为核验中顺带发现的小缺陷,建议随 keymap 维护一并处理。
