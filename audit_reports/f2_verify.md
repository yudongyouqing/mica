# F2 阶段一审计 独立交叉核验报告

- 核验对象: `audit_reports/f2.md`(10 条发现:1 Critical + 9 Required)
- 核验基线: `C:\Project folder\项目\mica` @ dev 4076bd6(以当前工作树为准,只读核验,未改任何业务代码)
- 核验日期: 2026-12-27
- 核验方法: 逐条把阶段一结论当"待证伪假设"——亲自 Read 全部被引代码段(graphics.rs 全文关键区、kitty.rs 全文、sidecar.rs L1-700、surface.rs feed 集成 L430-610、app/render.rs L1030-1160、app.rs 输入路由 L770-1000、input.rs vk_to_key),向上追溯调用链确认可达性;对照**本机 vendored** vte-0.15.0 源码(lib.rs OscString/OSC 上限);curl 下载 **kitty master graphics.c 官方源码**(4184 行)逐函数核对;WebFetch 官方 keyboard-protocol / graphics-protocol 规范原文核对契约引文。
- 打分: 100=实锤可达必现;75=特定条件可触发;50=理论风险/卫生项;25/0=误报。

---

## F2-01｜100｜成立(Critical 实锤,全跳落实)

**逐点核验(全部属实)**:
- `graphics.rs:1209-1220`:`GraphicsStore` 字段仅有 `total_bytes` 计账,`images: HashMap<u32, StoredImageEntry>` **无任何条目数上限字段**。全文件 grep `remove_image` 调用点仅 3 处:`evict_for`、同 id 重传替换(`store_image` L1513)、`apply_delete` ById{free}——不存在按数量淘汰的路径。
- `graphics.rs:1499-1519`:`byte_len` 只取 payload 长度;`decoded_budget` 只算 `w*h*4`;`evict_for` 只受 payload 总量驱动。均确认。
- `graphics.rs:1550-1562`:`evict_for` 的 while 循环每次 `self.images.iter().min_by_key(|(_,e)| e.last_used)` **O(n) 全表扫描**选一个受害者后即退出。确认。
- `graphics.rs:1692-1717`:`apply_sixel` 对任何可解码数据(哪怕 1×6 像素)无条件入库。确认。
- 触发路径逐跳落实:6 字节 `ESC P q ~ ESC \` → `collect_dcs`(L593-619)`q` 晋级 SixelCollect → `collect_sixel`(L638-647)ESC `\` 发事件(data=`~`,0x7e∈0x3f..=0x7e → write_column(0x3f) 六位全置 → 1×6 像素 24B)→ `surface.rs:447` scan / `surface.rs:489` apply → `store_image`(format=32,w=1,h=6,24B==s*v*4 通过)入库。**每 6 字节输入净增一个 ~24B payload 条目**,image_id=0 走 `alloc_image_id` 自动分配互不冲突,无去重。
- 量级复核:64 MiB / 24B ≈ 279 万条;每条 HashMap bucket(key u32 + StoredImageEntry 56B 含 payload Vec 头)+ malloc 开销 ≈ 100-120B → **~300 MB 结构内存 vs ~17 MB 输入**,放大 17× 量级成立。饱和后每条插入一次 279 万条目的 min_by_key 扫描(数毫秒),持续流使 feed 线程 CPU 打满、PTY 积压——机制成立。
- 上游守卫排查:扫描缓冲 32 MiB(`MAX_SCANNER_BUFFER`)只防单条 APC/DCS;`MAX_PLACEMENTS=256`(L1623)只管 placements 不管 images。**无守卫,确认失守**。

**结论**: 实锤可达必现,任意进程以 ~17MB 输出换取 ~300MB RSS + 持续 UI 冻结,违反模块自述"内存炸弹任何切分形态干净拒绝"(graphics.rs:11)的 payload 维度承诺。修复方向(条目数上限 + 计账纳入常数开销 + 堆化淘汰)合理。

---

## F2-02｜100｜成立(缺省/未知 `a` 按 T 处理,上游/规范均为 t)

**逐点核验**:
- `graphics.rs:294-302`:`kitty_action` 的 `_ => KittyAction::TransmitDisplay` 同时覆盖 **`a` 缺省**(ctrl_raw 返回 None)与**未知字母**(如 `a=x` 的 `Some(b'x')`)。确认。注意模块自己的文档注释(L284)也写着"`T`:传输并显示(默认)"——作者按错误默认实现,自洽但违规范。
- `graphics.rs:1277` Transmi/TransmitDisplay 同走 `apply_transmit`;`graphics.rs:1431-1433`:终块 `if merged.action == KittyAction::TransmitDisplay { self.place(id, ...) }`。缺省序列确实上屏。确认。
- **上游实锤(curl kitty master graphics.c)**:`grman_handle_command` L3766 `switch (action) { case 0: case 't': case 'T': case 'q':` 同组传输;L3795 `if (lg->action == 'T' && image && image->root_frame_data_loaded) handle_put_command(...)` —— **仅显式 `T` 才放置**,缺省(action 0)只传输不显示。L3866 `default: REPORT_ERROR("Unknown graphics command action: %c", ...)` —— 未知字母回错误响应,非静默。
- 规范:graphics-protocol 明确 `a` 属"keys with default values"集合;结合上游实现,缺省=t 实证成立。

**结论**: 实锤。任何按规范发"仅传输"序列(无 `a` 或 `a=t`——前者即中招)的合法客户端在 Mica 中图像被意外放置上屏,静默无错误响应。触发零门槛。

---

## F2-03｜100｜成立(跨图像放置劫持;最小复现需微补一跃)

**逐点核验**:
- `graphics.rs:1581-1599`:更新分支 `find(|p| p.placement_id == cmd.placement_id)` **只比 placement_id,不比 `p.image_id`**;更新体写 col/row/epoch/alt_screen/cols/rows/z_index,**唯独不写 `p.image_id`**。确认。
- `graphics.rs:1574-1580`:`cols/rows = compute_placement_size(cmd.cols, cmd.rows, entry.image.width, entry.image.height, ...)` —— entry 是**新 image_id** 的图,即按图 2 的像素比重算格子,但该 placement 仍指向图 1。确认。
- **上游实锤(graphics.c L1789-1792)**:`ImageRef *ref = NULL; if (g->placement_id && img->client_id) { iter_refs(img) { if (r->client_id == g->placement_id) ... }` —— kitty **只在目标图像自己的 refs 内**找 placement_id,找不到即新建。放置唯一性 = (image_id, placement_id) 二元组,Mica 的全局匹配破坏该契约。确认。
- 触发路径微修:阶段一所给两步序列 `a=T,i=1,p=5` → `a=p,i=2,p=5` 中,`apply_put`(L1630-1640)要求 `images.contains_key(i=2)`,故最小复现需先 `a=t,i=2,f=32,s=..,v=..;payload` 传输图 2(三步而非两步)。此为复现步骤疏漏,**机制与结论不变**:图 2 已在库时,`a=p,i=2,p=5` 命中图 1 的 placement 5,移动之、按图 2 尺寸重算、仍显示图 1,图 2 永不上屏,静默无错误。

**结论**: 实锤。合法序列对(id 复用/轮播类客户端)确定性触发错图错尺寸。两行修复方向(匹配加 image_id、更新写 image_id)正确。

---

## F2-04｜100｜成立(delete 不中止未决拼装)

**逐点核验**:
- `graphics.rs:1643-1689`:`apply_delete` 四个分支(VisiblePlacements/All/ById/Cursor)全部只动 `placements`/`images`/`total_bytes`,**无一处触碰 `self.pending_kitty`**。逐行确认。
- `graphics.rs:1189-1194, 1219`:`PendingKittyChunk{template,b64,decoded}` 与 `pending_kitty: Option<...>` 存在。确认。`is_empty()`(L1248-1250)含 `pending_kitty.is_none()` 项,故 `d=A` 后 `is_empty()==false`,与阶段一描述一致。
- 续链确认:`d=A` 后续发 `m=1`/`m=0` 块 → `apply_transmit` m=1 分支 L1318 `match self.pending_kitty.take()` 命中 → payload 并入原模板,终块 `store_image` 正常入库并可经模板 action=T 放置。**"已删除"图像照常复活**。确认。
- **上游实锤(graphics.c L3437)**:`handle_delete_command` **第一行** `if (self->currently_loading.loading_for.image_id) free_load_data(&self->currently_loading);` —— kitty 对任意 delete 命令无条件中止在途块装。规范 Deleting images 一节同义(阶段一引文与规范一致)。

**结论**: 实锤。合法命令序(块传输未完 + delete)确定性触发删除语义失效 + 内存滞留。修复方向(apply_delete 入口清 pending_kitty)正确且最小。

---

## F2-05｜100｜成立(disambiguate 下 Enter/Tab/Backspace 违规范例外,端到端落实)

**逐点核验**:
- `kitty.rs:69-71`:`if !flags.disambiguate() { return None; }` —— 仅 DISAMBIGUATE(1<<18)置位即放行全部功能键编码。确认。
- `kitty.rs:89-92`:`Escape(27)/Enter(13)/Tab(9)/Backspace(127)` 一律 `"u"` 尾。确认。无任何"三键无修饰回 None"的例外分支。
- `kitty.rs:96-106`:`format!("\x1b[{params};{m}")` + `u` → DISAMBIGUATE + 裸 Enter = `ESC[13;1u`。确认。
- **端到端可达(app.rs 实测路径)**:WM_KEYDOWN(L925-948)`flags.any()` → `vk_to_key`(input.rs:191 `0x0D => Key::Enter`,192 `0x08=>Backspace`,193 `0x09=>Tab`)→ `kitty_encode` 返回 Some 即 `stage_input` 且短路;伴生 WM_CHAR 的 `\r` 在 disambiguate 下被 L823-846 显式吞掉(`is_kitty_disambig_char` + `disambiguate()` 判定 return)。**因此 PTY 收到的唯一字节就是 CSI-u**,不是 `\r`。且 L820-822 注释自述该设计,系"有意为之但违反规范"。
- **规范实锤(WebFetch 官方 keyboard-protocol 原文)**:"the Enter, Tab and Backspace keys which still generate the same bytes as in legacy mode... to allow the user to type and execute commands in the shell such as `reset` after a program that sets this mode crashes without clearing it";release 事件"will not have release events unless [Report all keys as escape codes] is also set"。三键仅在 0b1000(all-keys)下进 CSI-u——与阶段一引文逐字一致。
- 附带偏差同样成立:DISAMBIGUATE+REPORT_EVENT_TYPES(无 ALL_KEYS)时三键 release/repeat 也被编码(kitty.rs:64 只拦"无 REPORT_EVENT_TYPES 的 release")。
- 测试锁定现状确认:`every_key_variant_encodes`(L248-269)断言三键裸按 + DISAMBIGUATE 必须 `is_some()`。(阶段一引 `kitty.rs:218-221` 实为 Repeat 用例,行号小偏,论点不受影响。)
- 旗标残留场景成立:kitty flags 存于 TermMode,应用崩溃/退出不弹栈,shell 内 Enter/Tab/Backspace 持续产出 CSI-u——正是规范设计该例外要保住的场景。

**结论**: 实锤可达必现。`CSI > 1 u`(规范 Quickstart 第一步)即可复现,后果为高影响输入缺陷。

---

## F2-06｜75｜基本成立(裸 ESC 终止 OSC 吞后续 2 字节、事件丢失实锤;"光标错行"子后果高估)

**逐点核验**:
- `sidecar.rs:630-633`:`seq_end_info` 遇 ESC 无条件 `return ((start+k+2).min(window.len()), false)`,不检查后随字节是否 `\`。确认。
- `sidecar.rs:551-559`:`pending_terminator` 同式 `(k+2).min(input.len())`。确认。
- `sidecar.rs:440-498`(`deep_run`):open_pending 收口 `cursor=end` 后,候选扫描从 `end` 起 `find_esc` —— 被吞序列(`?2026h`)无 ESC 即永不再喂;非 pending 路径同样 `scan = end.max(s+1)` 跳过 ESC(该 ESC 同时是下一序列起点时,`classify_candidate` 在 s=7 处的候选永不独立处理)。确认。
- **vte 语义实锤(本机 vendored vte-0.15.0/src/lib.rs L412-416)**:OscString 态遇 `0x1b` → `osc_end`(OSC 即刻 dispatch)+ 转 Escape 态;随后 `[` → CsiEntry。即整块喂入会产出 **Mark 和 SyncBegin 两个事件**;Mica 的窗口切割把第二个事件静默吞掉,且 parser 滞留 CsiParam 到下一 ESC 才重同步。核心机制完全成立。
- 分块形态(L361-377 open_seq 分支 + `pending_terminator`)同理:chunk2 首 ESC 被判终止,end=+2,吞 `[` 后丢尾。确认。
- **子后果修正**:复算 `ESC]133;A ESC[?2026h`:事件 offset 报 9,真实终点 8,**偏移 +1 而非阶段一所写 +2**;且消费侧 `advance_tracked(&bytes[last..offset])` 多喂的 ESC/`[` 对光标零宽(不挪行),`surface.rs:544` 读光标行**不会错行**——"取光标行可能错一行"不可达,属高估。真实后果 = SyncBegin(同步输出失效/撕裂)或后续候选事件静默丢失 + parser 中间态滞留。
- 触发条件:OSC 以**裸 ESC 且后随非 `\`** 终止——合法发射器用 BEL/ST,触发面确窄(阶段一亦自认),需要畸形/截断发射流。

**结论**: 代码机制实锤、后果部分高估;按"特定条件(畸形终止符)可触发"计 75。修复方向(遇 ESC 检查后随字节,非 `\` 时 end=k+1 并交回主循环)正确。

---

## F2-07｜100｜成立(负 z_index「文本之下」契约消费侧未兑现)

**逐点核验**:
- `graphics.rs:69-70`:`VisibleImage.z_index` 契约注释"负 = 文本之下,>= 0 = 单元格之上"。确认。`visible()`(L1761-1771)透传 z_index。确认。
- **消费点实锤(app/render.rs L1062-1094)**:同一 RenderPass 内先 `draw_batch_with_offset_and_opacity`(L1062,文本批),后 `visible.sort_by_key(|v| (v.z_index, v.placement_id))`(L1073)再统一 `draw_stored_image`(L1085)——**无负/非负分两层**。负 z 排最前但仍在文本之后绘制,即覆盖文本。
- 无深度缓冲兜底:pipeline.rs 多处 `depth_stencil: None` / `depth_stencil_attachment: None`,纯画家算法,绘制序即层序。确认。
- **规范实锤(WebFetch)**:"Negative z-index values mean that the images will be drawn under the text." 逐字与阶段一引文一致。

**结论**: 实锤。`z=-1` 为规范明载用法,任意客户端使用即确定性文本被压。core 契约完整、断点在 app 消费序,修复(两趟绘制)无需动 core。定位与阶段一一致。

---

## F2-08｜75｜成立(C=0 光标推进未实现,cursor_policy 死字段,等价声明为假)

**逐点核验**:
- `graphics.rs:15-17`:头注释"`C=1`(不移光标)与默认行为在本层等价……两种策略可观察结果一致"。确认原文存在。
- `graphics.rs:351`(字段)/`792`(解析 `C`)/`374`(clone_meta)/`1708`(sixel 模板):全仓 grep `cursor_policy` 仅此 4 处 + 测试 2 处 —— **解析后从未被任何行为路径消费**,死字段属实。
- `place()`(L1574-1627)全程只读 `ctx.cursor_*`,不写 Term 光标;`surface.rs:477-487` 的 ctx 组装亦只读。确认 Mica 侧无光标推进。
- **上游实锤(graphics.c `handle_put_command`,curl 核对)**:`if (g->cursor_movement != 1 && !g->unicode_placement) { c->x += ref->effective_num_cols; if (ref->effective_num_rows) c->y += ref->effective_num_rows - 1; }` —— kitty 默认(C=0)放置后移动光标。规范原文:"the cursor must be moved to the right by the number of cols... ask the terminal emulator to not move the cursor at all by specifying C=1"。
- 可观察差异:CPR(DSR-6)由 alacritty Term 应答,放置后查询即见 Mica 与 kitty 光标坐标分歧——"可观察结果一致"声明为假。后续文本在原格输出覆盖图像,内联图像工具逐行布局模式错乱。

**结论**: 偏差确定性存在,但用户可见损害需客户端依赖默认光标推进(合法且常见的 icat/timg 风格姿态,非无条件),按"特定条件可触发"计 75。定位与修复方向(短期声明已知偏差、长期 Term 层合成推进)合理。

---

## F2-09｜75｜成立(续块无键校验/无交错检测,终块键覆盖可劫持 id;触发需非规范客户端流)

**逐点核验**:
- `graphics.rs:1316-1348`:m=1 分支 `match self.pending_kitty.take()` —— 有未决则**无条件**以其模板续装,续块的 `i/f/s/v` 等键不比对、不拒绝;交错(`i=5,m=1` 途中再 `i=6,m=1`)payload 并入图 5。确认。
- `graphics.rs:1405-1421`:终块 merged:`cmd.image_id > 0` 则覆盖 `template.image_id`,`p/c/r/z` 同。确认。
- `graphics.rs:1513-1517`:同 id 重传 `images.remove(&id)` + `placements.retain(|p| p.image_id != id)` —— 劫持 id 即连带清除该 id 全部既有放置。确认。
- **规范实锤(WebFetch)**:"Subsequent chunks **must** have only the `m` and optionally `q` keys." + "The client **must** finish sending all chunks for a single image before sending any other graphics related escape codes." 与阶段一引文一致。
- **上游佐证(graphics.c)**:`if (g->quiet) lg->quiet = g->quiet;`(续块仅 q 被采纳)与阶段一"q 在例外清单"相符;kitty 对其余键忽略,Mica 却让终块键改写身份键。
- 触发定性:两类触发(交错、终块换 i)均要求客户端发送**规范明文禁止**的字节流(buggy/敌意发射器);32 MiB 预算兜底无内存风险,后果为静默内容错配/放置清除。机制实锤、字节到位即确定性复现,但触发流本身非规范形态——按"特定条件可触发"计 75(与阶段一"Required"定级相容)。

**结论**: 成立。修复方向(未决期间仅接受 m/q,终块不改写 image_id/placement_id)与 kitty INIT_CHUNKED_LOAD 语义一致,正确。

---

## F2-10｜75｜成立(open_seq 未闭期间整块深跑,快筛旁路;性能损害真实、触发面窄且可自愈)

**逐点核验**:
- `sidecar.rs:361-377`:`open_seq` 为真时 `scan_inner` 直接走 pending 路径,**快筛(SWAR+前缀判定)整段旁路**。确认。
- `sidecar.rs:440-453`:`deep_run` open_pending 且 `pend == None`(整块无 BEL/ESC)→ `self.parser.advance(&mut record, &window[cursor..])` **整块喂旁路 vte**,返回 true 维持 open_seq。确认:此后每个纯文本块全量过 vte,直到出现首个 BEL/ESC 自愈。
- `sidecar.rs:5-7`:模块自述快筛为此而生("2026-10-03 基准实测 25.4%" 吞吐回退)——25.4% 数字出处属实(模块文档,非本次复测;作为量级参考成立)。
- 内存侧排除属实(本机 vendored vte-0.15.0/src/lib.rs L46 `MAX_OSC_RAW: usize = 1024`,L427/L547 `osc_raw.is_full()` 截断)——未闭 OSC 不撑内存。
- 触发定性:需要未终止的候选 OSC(`ESC]9;`/`ESC]7;` 被截断,SIGPIPE/进程死亡等畸形发射);影响为性能(~25% 额外解析)与伪事件面扩大,无正确性/内存损害,窗口可自愈。

**结论**: 成立,按"特定条件可触发、性能阻塞最低档"计 75(定级 Required 最低档合理)。修复方向(降级扫描或 N 块放弃)可行。

---

## 附:核验中的两处阶段一表述修正(不改变结论与定级)

1. **F2-06**:`offset` 偏移实为 **+1**(9 vs 8)非 +2;且 ESC/`[` 零宽,**"光标行错一行"不可达**——真实后果为事件静默丢失 + parser 滞留中间态。
2. **F2-03**:最小复现需三步(图 2 须先 `a=t` 入库,否则 `a=p` 回 ENOENT),阶段一两步序列缺一跃;机制不受影响。
3. (次要)**F2-05**:测试行号 L218-221 实为 Repeat 用例;裸按锁定在 `every_key_variant_encodes`(L248-269)。论点不受影响。

## 汇总表

| ID | 阶段一定级 | 得分 | 结论 | 关键证据 |
| --- | --- | --- | --- | --- |
| F2-01 | Critical | **100** | 成立:条目数无上限 + 饱和后 O(n) 淘汰扫描,实锤可达 | graphics.rs:1209/1499/1550/1692;无 count 守卫(grep 3 调用点);6 字节 sixel→24B 条目全跳落实 |
| F2-02 | Required | **100** | 成立:缺省/未知 `a`→T,上游 default=transmit-only | graphics.rs:294-302/1431;kitty graphics.c L3766-3795(`case 0:`+仅 `=='T'` 放置)、L3866(未知字母报错) |
| F2-03 | Required | **100** | 成立:placement 全局匹配跨图劫持(复现需先传图 2) | graphics.rs:1574-1599;kitty graphics.c L1789 `iter_refs(img)` 图内匹配 |
| F2-04 | Required | **100** | 成立:delete 不中止未决拼装 | graphics.rs:1643-1689 无 pending_kitty 触碰;kitty graphics.c L3437 首行 abort |
| F2-05 | Required | **100** | 成立:三键违 legacy 例外,端到端(CSI-u 为唯一输出字节) | kitty.rs:69/89-92/96-106;app.rs:925-948+823-846;规范原文逐字核对 |
| F2-06 | Required | **75** | 基本成立:裸 ESC 吞 2 字节丢事件实锤;"光标错行"子后果高估(偏移 +1 且零宽) | sidecar.rs:551-559/630-633/440-498;vte-0.15.0 lib.rs L412-416(osc_end on ESC) |
| F2-07 | Required | **100** | 成立:负 z 覆盖文本,契约断在消费序 | graphics.rs:69/1761-1771;render.rs:1062-1094;pipeline.rs 无 depth;规范原文一致 |
| F2-08 | Required | **75** | 成立:C=0 推进缺失,cursor_policy 死字段;损害需客户端依赖光标 | graphics.rs:15-17/351/792(grep 无消费);kitty graphics.c handle_put_command 移光标实锤 |
| F2-09 | Required | **75** | 成立:续块/终块无键校验可劫持 id;触发流本身违反规范(must 条款) | graphics.rs:1318/1405-1421/1513-1517;规范 "only m and q keys" 逐字一致 |
| F2-10 | Required | **75** | 成立:open_seq 整块深跑旁路快筛;性能损害真实、可自愈 | sidecar.rs:361-377/440-453;vte MAX_OSC_RAW=1024(内存已排除) |

**核验统计**: 10/10 成立,0 误报。≥75 分:10 条(其中 100 分 6 条,75 分 4 条)。阶段一定级(1 Critical + 9 Required)与核验结论相容;两处子后果表述需按上文修正。
