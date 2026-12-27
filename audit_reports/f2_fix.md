# F2 修复日志(VT/图形协议解析,≥75 分 10 条全修)

- 修复对象: `audit_reports/f2.md` 10 条发现(1 Critical + 9 Required),按 `audit_reports/f2_verify.md` 核验修正执行
- 分支: `fix/audit-2026-12`(基线含用户未提交 WIP,未触碰)
- 修复日期: 2026-12-28
- 改动文件(仅 3 个,均在授权范围内):
  - `crates/mica-core/src/protocol/graphics.rs`
  - `crates/mica-core/src/protocol/kitty.rs`
  - `crates/mica-core/src/protocol/sidecar.rs`
- 未改 `palette_cmd.rs`(10 条发现均不涉及);未改 `app/render.rs`(归 F11)、未改 `app.rs`(见 F2-05 说明)。

---

## 逐条修复

### F2-01(100)|图像条目数无上限 + 饱和后 O(n²) LRU 冻结 — 已修

- **修了什么**: 新增条目数上限 `MAX_IMAGES = 512`(`pub const`,带 payload 维度失明的量级注释);`evict_for` 的 while 条件并入 `images.len() >= MAX_IMAGES`,字节与条目两个维度同循环收口。
- **设计取舍**: 审计建议的"预算计账纳入每条常数开销"与"last_used 最小堆"未采用——条目数钉在 512 后,结构内存上界 ≈512×~120B(可忽略),`min_by_key` 全表扫描规模从 ~280 万钉到 ≤512(常数量级),两处优化均失去必要性;最小侵入优先。
- **位置**: `graphics.rs:94`(MAX_IMAGES)、`graphics.rs:1562`(evict_for);模块头护栏清单同注释。
- **测试**: `graphics::tests::safety_image_count_capped_on_small_payload_flood`(612 条 6 字节 Sixel 流 → 条目 ≤512、字节 ≤64MiB、新图仍可入库)。
- **结果**: 通过。

### F2-02(100)|缺省/未知 `a` 按 T 处理 → 意外上屏 — 已修

- **修了什么**: `kitty_action` 缺省(无 `a`)与未匹配字母 `_` 臂 → `KittyAction::Transmit`(仅显式 `b'T'` → TransmitDisplay),与 kitty graphics.c(`case 0:` 同组、仅 `=='T'` 放置)及规范缺省 `t` 对齐;未知字母 kitty 回 EINVAL,本层按缺省语义静默仅传输(注释注明)。同步修正 `KittyAction` 文档注释中"`T`(默认)"的错误表述。
- **位置**: `graphics.rs:309-320`(kitty_action)、`graphics.rs:293-301`(枚举文档)。
- **测试**: `graphics::tests::kitty_default_and_unknown_action_transmit_only`(无 `a` 与 `a=x` 均入库不放置)。
- **结果**: 通过。

### F2-03(100)|放置更新跨图劫持 — 已修

- **修了什么**: `place` 更新分支匹配条件补 `p.image_id == image_id`(放置唯一性 = (image_id, placement_id) 二元组,kitty `iter_refs` 只在目标图自己的 refs 内找)。匹配条件已含 image_id 相等,故无需再写 `p.image_id`(审计"两行修复"的第二行在此形态下是冗余赋值,以注释声明语义)。按核验修正,最小复现需三步(图 2 须先 `a=t` 入库),测试按三步构造。
- **位置**: `graphics.rs:1593-1599`(place 更新分支)。
- **测试**: `graphics::tests::kitty_placement_update_scoped_to_image_pair`(跨图同号共存 + 同图同号更新)。
- **结果**: 通过。

### F2-04(100)|delete 不中止未决拼装 — 已修

- **修了什么**: `apply_delete` 进入时无条件 `self.pending_kitty = None`(kitty `handle_delete_command` 首行同款;规范 "the partial upload must be aborted"),四个删除选择器全覆盖。
- **位置**: `graphics.rs:1656-1659`。
- **测试**: `graphics::tests::kitty_delete_aborts_pending_multichunk`(`m=1` → `d=A` → `is_empty()` → 终块不复活已删图像)。
- **结果**: 通过。

### F2-05(100)|disambiguate 下三键违 legacy 例外 — 已修(实现形态与审计方向有一处必要偏离,见下)

- **修了什么**: `kitty_encode` 在 disambiguate 门控后新增 legacy 例外分支:无修饰(`m == 1`)的 Enter/Tab/Backspace 在未置 `ALL_KEYS_AS_ESC` 时不再产 CSI-u,改发 legacy 原字节 `\r` / `\t` / `0x7f`;三键的 release 仅在 `ALL_KEYS_AS_ESC`(且事件类型位,按既有前置门)时放行。同步更新 `disambiguate()` 文档、修正被旧行为锁定的两处测试断言。
- **与审计方向的偏离及原因**: 审计方向为"返回 None(走 legacy 文本路径)"。落实前实测了 app 侧路由(只读):`app.rs` WM_KEYDOWN 在 `kitty_encode` 返回 None 时回退 `vkey_bytes`,而 `app/input.rs:229-246` 的 vkey 表**不含 VK_RETURN/VK_BACK**,且 WM_CHAR 伴生 `\r`/`\u{8}` 在 disambiguate 下被 `is_kitty_disambig_char` 门显式吞掉——`app.rs` 属本块禁改文件。若返回 None,Enter/Backspace 在 disambiguate 下将完全无输出(比 CSI-u 垃圾更差)。故由编码器直接产出 legacy 字节:PTY 线上字节与规范要求的"same bytes as in legacy mode"完全一致,且经现有路由端到端正确(WM_KEYDOWN 编码 → 伴生 WM_CHAR 被吞 → 恰好单字节)。`app.rs`/`quickterm.rs` 无需改动。
- **位置**: `kitty.rs:73-96`(例外分支)、`kitty.rs:41-43`(disambiguate 文档)。
- **测试**: `kitty::tests::enter_tab_backspace_legacy_exception`(新:三键 press/repeat 发 `\r`/`\t`/`0x7f`、release 无 all-keys 抑制、带修饰仍 CSI-u、all-keys+事件类型下 release 放行);`event_types_gate_release_and_repeat`(改:无修饰 Backspace repeat → `\x7f`,补 ctrl+Backspace repeat → `ESC[127;5u`);`every_key_variant_encodes`(不改而绿:三键现在返回 legacy 字节,仍 `is_some`)。
- **结果**: 通过。

### F2-06(75)|OSC 裸 ESC 终止吞后续序列头两字节 — 已修

- **修了什么**(按核验修正执行:偏移实为 +1、"光标错行"不可达,真实后果 = 事件静默丢失 + parser 滞留):
  1. `seq_end_info`:OSC 扫描遇 ESC 时检查后随字节——`\`(ST)才 +2;裸 ESC(后随非 `\` 或块尾)终点停在 ESC 后一字节,ESC 已喂入(vte 在此收口 OSC,Mark 偏移精确),跟随字节交回候选循环;
  2. `pending_terminator`:同款判定,裸 ESC 返回 `k`(不消费),该 ESC 交回候选循环重判;
  3. `deep_run`:候选收口后检测 `window[end-1] == 0x1b`(裸 ESC 终止形态),扫描游标退回 ESC 重判——重判命中的候选从 `s.max(cursor)` 续喂(ESC 本体不重喂,vte 停在 Escape 态恰好承接跟随字节,如 `ESC]133;A ESC[?2026h` → Mark@8 + SyncBegin@15,parser 干净回到 Ground)。
- **位置**: `sidecar.rs:577-588`(pending_terminator)、`sidecar.rs:647-676`(seq_end_info)、`sidecar.rs:514-521`(deep_run 扫描回退)。
- **已知残余**(形态更劣的畸形流,注释已声明):裸 ESC 后随**非候选** ESC 序列(如 `ESC X`)时,OSC 照常收口、事件不丢,但 vte 停在 Escape 态等待后续候选 ESC 重同步(与旧实现同一量级的滞留,不再有事件丢失与偏移错位)。
- **测试**: `sidecar::tests::osc_bare_esc_terminator_keeps_following_candidate`(整块:Mark@8+SyncBegin@15;分块:双事件@8;裸 ESC+非候选不悬挂;逐字节切分事件序一致)。既有 `osc_st_terminator_split_between_chunks` / `event_order_is_chunk_invariance` 等全绿(良构 ST/BEL 路径行为不变)。
- **结果**: 通过。

### F2-07(100)|负 z「文本之下」契约未闭环 — core 侧已修,渲染侧需 F11 协同

- **修了什么**: core 侧契约数据本已完整(`VisibleImage.z_index: i32` 经 `visible()` 透传,既有测试锁定 z=-3)。本块补齐消费所需的显式分层标记:`VisibleImage::under_text()`(`z_index < 0`),并把模块内契约注释落到方法文档,渲染侧两趟绘制(负 z 批次在文本批之前、非负 z 在文本批之后)可直接按此标记分批。
- **F11 协同注记**: **render 侧消费需 F11 协同**——`mica-app/src/app/render.rs:1062-1094` 目前文本批先画、图像统一后画(纯画家算法,无深度缓冲),负 z 仍覆盖文本;F11 修复时按 `VisibleImage::under_text()` 把可见图像拆两趟即可,core 无需再改。
- **位置**: `graphics.rs:75-83`(under_text)、`graphics.rs:14-19`(模块头偏差说明不动此项,此项声明在方法文档)。
- **测试**: `graphics::tests::visible_under_text_flag_follows_z_index`(z=-1 → `under_text()==true`,z=2 → false)。
- **结果**: 通过(core 侧;端到端闭合待 F11)。

### F2-08(75)|C=0 光标推进未实现、cursor_policy 死字段 — 已修(二选一:删除死字段方案)

- **选型说明**: 真实现 C=0 光标推进需要 surface/Term 层在图形事件应用后合成移动光标——`surface.rs` 归 F11 且不在本块文件白名单内,无法落地;故按任务预案选**删除死字段 + 文档声明已知偏差**。
- **修了什么**: 删除 `KittyCommand.cursor_policy` 字段及其解析(`C` 键不再读取,任何值含未知值均为 no-op)、`clone_meta`、`apply_sixel` 模板与全部测试字面量中的该字段;模块头注释改写为诚实的偏差声明——"本层放置恒为 `C=1` 不移光标语义,kitty 默认(C=0)放置后移光标,CPR 可观测点上存在已知偏差,待 Term 层支持后在 surface 侧合成推进"。原"两种策略可观察结果一致"的不成立声明移除。
- **位置**: `graphics.rs:14-19`(头注释)、`graphics.rs:364-366`(字段删除)、`graphics.rs:386`(clone_meta)、`graphics.rs:803-806`(emit_kitty)、`graphics.rs:1721`(apply_sixel)。
- **测试**: 既有全量测试随字段删除同步编译(测试字面量已清);`cargo clippy --all-targets -D warnings` 与全量测试绿证明无残留引用。
- **结果**: 通过。

### F2-09(75)|多块拼装无一致性校验、终块键覆盖可劫持 — 已修

- **修了什么**(按 kitty `INIT_CHUNKED_LOAD` 语义):
  1. 未决期间续块仅采纳 `m`(隐式)与 `q`(新增:`if cmd.quiet != 0 { template.quiet = cmd.quiet }`,kitty `if (g->quiet) lg->quiet` 同款),其余键(`i/f/s/v/...`)一律忽略,身份键以首块模板为准;
  2. 终块合并不再用 `c/r/i/p/z` 覆盖模板(旧代码 `merged.image_id = cmd.image_id` 等五段覆盖逻辑整体移除),仅保留 `q` 覆盖——终块换 `i` 不再劫持既有图像、不再连带清除其放置;单块直传不经合并路径,不受影响。
- **位置**: `graphics.rs:1329-1343`(m=1 分支 + q 采纳)、`graphics.rs:1424-1431`(终块合并)。
- **测试**: `graphics::tests::kitty_multichunk_pending_ignores_identity_keys`(既有图 7 带放置作哨兵;交错 `i=9,m=1` payload 并入图 5;终块 `i=7,p=3,z=9,c=8` 全忽略——图 7 及其放置原样、图 5 按首块模板入库与放置)。既有 `kitty_multichunk_unaligned_base64_assembles` / `kitty_multichunk_bytewise_invariance` 全绿。
- **结果**: 通过。

### F2-10(75)|open_seq 未闭期间整块深跑、快筛失效 — 已修

- **修了什么**: 采用审计方向一(块内降级)的"饱和门"变体:新增 `open_seq_fed` 计数与 `OPEN_SEQ_FEED_BUDGET = 1024`(= 本机 vendored vte-0.15 `MAX_OSC_RAW`)。open_seq 深喂累计超过该值后,终止符不在本块(`pend == None`)的纯文本块不再整块喂 vte——这些字节无论喂否都会被 vte 的 osc_raw 满缓冲截断,跳喂在可观察行为上等价(事件与偏移不变),终止符到达块仍按 BEL/ESC 定位照常收口,收口后计数清零、快筛恢复。头部参数(133/7/9/777 语义全在前几十字节)始末均在饱和前喂入,事件参数无损。
- **位置**: `sidecar.rs:293-297`(常量)、`sidecar.rs:304-315`(字段)、`sidecar.rs:368-386`(scan_inner 饱和门)。
- **测试**: `sidecar::tests::open_osc_saturated_feed_skips_but_keeps_events`(两个 4096B 纯文本块不产事件、终止符块 Mark@1、收口后快筛恢复);既有 `osc7_survives_arbitrary_splits` / `osc94_progress_chunk_split_invariance`(<1024 不触发门)全绿。
- **结果**: 通过。

---

## 质量门

| 门 | 命令 | 结果 |
| --- | --- | --- |
| fmt | `rustfmt --edition 2024 <三个协议文件>`(等效 `cargo fmt --all`,见注 1) | 三文件 rustfmt 清洁;`cargo fmt --all -- --check` 对三文件零输出 |
| clippy | `cargo clippy -p mica-core --all-targets -- -D warnings` | 0 warning,通过 |
| test | `cargo test -p mica-core` | 全绿:lib 265 passed / 0 failed(3 ignored 为既有 benchmark),集成测试 8 个 target 全部 ok |

**注 1(fmt 范围)**: 未按字面执行 `cargo fmt --all`——工作树中存在**用户/并行代理的未提交 WIP**(`mica-mux/src/server.rs`、`crates/mica-core/tests/agent_control.rs` 等,后者在本会话进行中被并发修改),它们本身偏离 rustfmt 且不在本块授权范围;`cargo fmt --all` 会改写这些禁改文件。故对授权的三个文件直接 `rustfmt`,并以 `--check` 确认零残留。

**注 2(并发 WIP 观察)**: 会话早期一次 `cargo test -p mica-core` 曾见 `pty::tests::command_line_preserves_unquoted_powershell_command_script` 失败(index out of bounds)——该测试与 `command_from_str` 均不在本块改动内(`git diff` 证实 pty.rs 的 WIP 未触及该函数/测试,本块三个文件不在其调用链上),属并行 WIP 的既有状态;其后复测该套件自愈为绿。与本次修复无关,仅记录。

## 汇总

| ID | 状态 | 关键改动 | 测试 |
| --- | --- | --- | --- |
| F2-01 | 已修 | MAX_IMAGES=512 条目上限,evict_for 双维度收口 | safety_image_count_capped_on_small_payload_flood |
| F2-02 | 已修 | 缺省/未知 `a` → Transmit | kitty_default_and_unknown_action_transmit_only |
| F2-03 | 已修 | 放置匹配补 image_id(二元组唯一性) | kitty_placement_update_scoped_to_image_pair |
| F2-04 | 已修 | apply_delete 入口中止 pending_kitty | kitty_delete_aborts_pending_multichunk |
| F2-05 | 已修* | 三键无修饰发 legacy 字节;release 仅 all-keys | enter_tab_backspace_legacy_exception(+2 处既有测试更新) |
| F2-06 | 已修 | 裸 ESC 终止:ESC 精确收口,跟随字节交回候选循环 | osc_bare_esc_terminator_keeps_following_candidate |
| F2-07 | core 侧已修 | VisibleImage::under_text() 分层标记 | visible_under_text_flag_follows_z_index |
| F2-08 | 已修(删字段方案) | cursor_policy 死字段移除,C 键不解析,偏差声明 | 全量编译/clippy/测试绿(无残留引用) |
| F2-09 | 已修 | 续块/终块仅 m/q 生效,身份键以首块为准 | kitty_multichunk_pending_ignores_identity_keys |
| F2-10 | 已修 | open_seq 深喂饱和门(1024=vte MAX_OSC_RAW) | open_osc_saturated_feed_skips_but_keeps_events |

\* F2-05 实现形态偏离审计"返回 None"方向(改为直接产出 legacy 字节),原因见该节:app 侧 WM_CHAR 吞 C0 + vkey 表缺 VK_RETURN/VK_BACK,None 会令三键在 disambiguate 下完全无输出;线上字节契约与规范一致。
