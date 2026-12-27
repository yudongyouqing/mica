# F2 修复 自审报告(VT/图形协议解析,F2-01..10)

- 自审对象: `audit_reports/f2_fix.md` 声明的修复,对 `git diff HEAD -- crates/mica-core/src/protocol/`(graphics.rs / kitty.rs / sidecar.rs)逐条核验
- 自审日期: 2026-12-28。只读,未修改任何业务代码
- 方法: 逐条读修复后现工作树源码(非仅看 diff),沿审计触发链重放;每个"是否可绕过"问题按代码路径穷举;测试逐个做"修复前会不会红"的判别力反证

---

## 逐条核验

### F2-01|条目数上限 — **闭合**

- **上限不可绕过,已穷举插入面**: `images.insert` 全文件唯一落点在 `store_image`(graphics.rs:1531),其前**无条件**调用 `evict_for(byte_len)`(graphics.rs:1527);Sixel 路径(`apply_sixel`)与 kitty 路径(`apply_transmit` 终块)都经 `store_image`。`evict_for` while 条件为 `total_bytes + new_bytes > MAX_STORE_BYTES || images.len() >= MAX_IMAGES`(graphics.rs:1564),每轮 `remove_image` 恰删一条 → 循环退出时 `len < 512`,随后单次 insert → `len ≤ 512` 恒成立。
- **"清空 payload 复用 id"不构成绕过**: 同 id 重传先 `images.remove(&id)`(graphics.rs:1523)再 `evict_for` —— len 只降不升,插回后仍 ≤512;`d=A` 清空只是把计数归零,重灌依旧受 512 钳制。payload 为 0 的条目同样占条目额度、同样被按 LRU 淘汰。
- **终止性**: 循环体内 victim 为 None 时 break;单图 ≤32MiB < 64MiB 上限,空库不会死循环(与修复前相同的字节维度论证)。
- **测试判别力**: `safety_image_count_capped_on_small_payload_flood`(612 条 6 字节 Sixel)——修复前 `images.len()==612` 直接击穿 `≤512` 断言,判别力成立;同时锁 `total_bytes ≤ 64MiB` 与新图仍可入库(淘汰非摆设)。

### F2-02|缺省/未知 `a` → 仅传输 — **闭合**

- `kitty_action`(graphics.rs:309-320):现仅显式 `b'T'` → `TransmitDisplay`,`_` 臂(缺省 + 未知字母)→ `Transmit`;`apply_transmit` 终块仅 `TransmitDisplay` 才 `place`。与 kitty graphics.c(`case 0:'t'/'T'/'q'` 同组传输、仅 `=='T'` 调 handle_put_command)一致。未知字母 kitty 回 EINVAL,本层按缺省静默仅传输——注释已声明该近似。
- 测试 `kitty_default_and_unknown_action_transmit_only`:修复前缺省动作会放置(visible==1),现断言 visible==0 且入库成功——判别力成立。文档注释同步改正(枚举 L293-301)。

### F2-03|放置二元组唯一性 — **闭合**

- `place` 更新分支匹配条件现为 `p.image_id == image_id && p.placement_id == cmd.placement_id`(graphics.rs:1596)。匹配条件已含 image_id 相等,故更新体不写 `p.image_id` 是**冗余省略而非缺陷**(被匹配项该字段本就等于 image_id)——审计"两行修复"的第二行在此形态下确为空操作,实现取舍正确。
- **下游无 identity 碰撞**: 跨图同号放置共存后,`placement_id` 在 mica-app/mica-render 全部消费点仅 `render.rs:1070` 的 `sort_by_key((z_index, placement_id))` 排序用途;surface.rs 不引用。无按 placement_id 单独做 map key 的路径,共存不产生身份冲突。
- 测试 `kitty_placement_update_scoped_to_image_pair`:跨图同号共存(visible==2、各 p5)+ 同图同号更新(cols 3→1);修复前 `a=p,i=2,p=5` 会挪图 1 的放置且 visible==1——判别力成立。

### F2-04|delete 中止未决拼装 — **闭合(全形态覆盖)**

- `apply_delete` 入口第一行 `self.pending_kitty = None`(graphics.rs:1660),位于 `match cmd.delete` 之前 → **不依赖选择器形态**:`d=A`/`d=c`/`d=i`(带/不带 free)/`d=p`/`d=x`(Cursor)以及选择器解析失败(`cmd.delete == None` 的 `a=d`)全部命中;`apply_kitty` 的 `KittyAction::Delete` 臂对所有 `a=d` 恒路由进 `apply_delete`(graphics.rs:1288-1292)。与 kitty `handle_delete_command` 首行无条件 free_load_data 对齐。
- **测试判别力说明**: `kitty_delete_aborts_pending_multichunk` 的真判别点是 `assert!(store.is_empty())`(修复前 pending 残留 → false → 红)。末尾"终块不复活"断言(`m=0` 后 `image(9).is_none()`)修复前也绿(该 m=0 块无 f/s/v → store_image EINVAL 拒收),单独看判别力弱;但审计原始触发链的"复活"路径(删后继续 `m=1` 拼进**旧模板**)已由 pending=None 根除,且 is_empty 断言锁定该根因。可接受,不要求补强。

### F2-05|三键 legacy 例外 — **闭合(实现形态偏离审计方向,偏离有据)**

- 现逻辑(kitty.rs:81-96):`matches!(Enter|Tab|Backspace) && !ALL_KEYS_AS_ESC` → release 返回 None;press/repeat 且无修饰(m==1)直接产 legacy 字节 `\r`/`\t`/`\x7f`;带修饰(m≠1)落到 CSI-u;ALL_KEYS_AS_ESC 置位时落到 CSI-u(含事件类型)。
- **规范核对**: 与规范逐点一致——三键在 disambiguate 下 press/repeat 产 legacy 原字节(repeat 同 press 是 legacy 字节无事件类型的必然形态);release 仅 all-keys 放行("will not have release events unless Report all keys as escape codes");Escape **不在**例外集,仍 CSI 27 u(kitty 同)。
- **"返回 None"方向偏离的必要性复核**: app 侧 disambiguate 下吞伴生 WM_CHAR 的 C0,WM_KEYDOWN 编码是三键唯一出口,vkey 表无 VK_RETURN/VK_BACK → None 将使三键完全无输出。直接产 legacy 字节使 PTY 线上字节与规范要求逐字节相同,且端到端路由正确。偏离成立且必要。
- 测试 `enter_tab_backspace_legacy_exception`(press/repeat/release/带修饰/all-keys release 五态)+ 改写的 `event_types_gate_release_and_repeat`(无修饰 repeat → `\x7f`,ctrl repeat → `ESC[127;5u`):修复前按旧断言全红——判别力成立。
- **范围注记**: 本次 kitty.rs diff 同时含 F1-03 的 Insert/F1-F12 功能键臂(并发分块改动,落在同一文件);对 F2-05 为纯增量(三键例外分支在其之前短路),不影响本条结论。

### F2-06|OSC 裸 ESC 终止 — **闭合(所报触发链);相邻畸形子形态有残留(见回归/遗留)**

- **所报触发链全形态核验通过**(按修复后源码逐字节重放):
  - 整块 `ESC]133;A ESC[?2026h`:`seq_end_info` 遇 ESC 查后随字节,非 `\` → 终点 = ESC 后一字节(=8),**ESC 本体已喂入**(vte osc_end 收口,Mark offset=8,修复前 +1 错位);候选扫描回退到 ESC 重判,`ESC[?2026h` 以 seg_start=8 续喂(ESC 不重喂,vte 停在 Escape 恰好承接 `[`),SyncBegin@15。两事件均达,parser 回 Ground。
  - 分块(OSC 开在块 1):`pending_terminator` 裸 ESC 返回 k(不消费),ESC 经候选循环喂入,块 2 收口双事件 @8;`ESC` 恰在块尾时 classify 判 truncated-candidate 照常喂入;跨块carry(`ESC[` 悬置)拼回后 `[?2026h` 补喂,SyncBegin 不丢。
  - 裸 ESC + 非候选(`ESC X`):OSC 照常收口 Mark@8,不悬挂(测试第三形态)。
  - 逐字节切分事件序一致(测试锁定)。
- 测试 `osc_bare_esc_terminator_keeps_following_candidate` 判别力成立(修复前:SyncBegin 丢失、Mark 偏移 +1)。
- **残留(相邻子形态,非所报触发链)**: open_seq 待决期间,续块内裸 ESC 后随**非候选**序列(如块 2 = `ESC X tail`)时,`pending_terminator` 返回 k=0 → 待决段空喂;候选循环 classify(`ESC X`) 不匹配 → scan=k+1 跳过,**该 ESC 永不喂入** → vte 停在 OscString,旧 OSC 的 dispatch 被推迟到**下一个候选序列喂入时**(Mark 带错误偏移),且 `open_seq` 已置 false(状态与 vte 实态脱钩)。修复前同形态:Mark@+1 偏移发出但 vte 落入 SOS 态吞后续序列——两者皆病,新实现把"错位"换成"延迟错位",未更差但未修尽;fix log 的残余声明("事件不丢、vte 停在 Escape 态")对整块形态成立,对此分块形态描述不足(见遗留清单)。

### F2-07|负 z「文本之下」 — **部分闭合(按分块边界,core 侧尽,端到端待 F11)**

- core 侧:契约数据本已完整(`visible()` 透传 z_index,既有测试锁 z=-3);本块新增 `VisibleImage::under_text()`(graphics.rs:75-83)为消费侧提供显式分层标记,`visible_under_text_flag_follows_z_index` 锁定标记随 z 正负翻转。core 侧无更多可做。
- **端到端未闭合(如实声明)**: `mica-app/src/app/render.rs` 消费序未变,负 z 仍统一绘制在文本批之后 → 用户可见的"图像压文本"在 F11 落地前依旧复现。fix log 已显式标注 F11 协同,属分块边界内的诚实部分闭合,不算修复造假;但**验收口径应为"F2+F11 合并后"**。

### F2-08|C=0 光标推进/cursor_policy 死字段 — **闭合(选定"删字段+声明偏差"方案)**

- `cursor_policy` 字段、`C` 键解析、clone_meta、全部测试字面量已删净——全仓 grep `cursor_policy` **零残留**(mica-app/mica-mux 不构造 KittyCommand,cargo check -p mica-app 通过,API 删字段无下游破坏)。
- 模块头注释改为诚实的偏差声明("恒为 C=1 语义,kitty 默认 C=0 的光标推进未实现,CPR 可观测点存在已知偏差,待 Term 层支持后于 surface 侧合成"),原"两种策略可观察结果一致"的假声明已移除。C 键任何值(含 C=1)现均为 no-op——与删字段前行为(解析后无人消费)可观察等价,无回归。
- 功能缺口(C=0 推进)本身按方案声明为已知偏差,不算本块未闭合项;已在遗留清单挂账。

### F2-09|多块拼装键校验 — **闭合**

- m=1 分支:未决期间仅采纳 `q`(`if cmd.quiet != 0 { template.quiet = cmd.quiet }`,kitty `if (g->quiet) lg->quiet` 同款),其余键(含 i/f/s/v/c/r/z/p)忽略,身份以首块模板为准(graphics.rs:1335-1346);终块合并的 `image_id/placement_id/cols/rows/z_index` 五段覆盖逻辑整体移除,仅留 q(graphics.rs:1424-1431)。与 kitty INIT_CHUNKED_LOAD 及规范 "Subsequent chunks must have only the m and optionally q keys" 一致。
- **单块路径不受影响**: `!cmd.more` 走直传分支,cmd 即模板,不经合并——既有单块行为逐字节不变。
- **良构客户端无回归**: 逐块重复同一 i 的常见实现,修复前 `merged.image_id = cmd.image_id` 为同值覆盖(无行为差),修复后忽略(无行为差);仅规范禁止的异值流受影响。
- 测试 `kitty_multichunk_pending_ignores_identity_keys`:既有图 7 带放置作哨兵——修复前终块 `i=7` 会重存图 7 并连带清除其放置(p7 expect 红),判别力成立;交错 i=9 不入库、图 5 按首块模板入库/放置/尺寸/z 逐项断言。

### F2-10|open_seq 饱和门 — **闭合**

- 机制:`open_seq_fed` 计数仅在**实际整块深喂且 OSC 仍开**时累计(scan_inner open_seq 分支);`pend.is_none() && fed >= 1024` 提前返回,不再整块喂 vte;终止符块(`pend = Some`)永远不被门拦;收口后 fed 清零、快筛恢复。
- **等价性论证成立**: vte `MAX_OSC_RAW = 1024`,OscString 态下纯文本字节仅进 osc_raw 且满即截断,跳喂与喂入在 osc_raw 最终内容与全部事件/偏移上不可区分;候选头部(133/7/9/777 参数)恒在饱和前的前 1024 字节内,事件参数无损;门只拦"无 BEL/ESC"的块,不会误伤含终止符的块。
- 边界核对:提前返回路径不改 open_seq(仍 true)、不触 carry(open_seq 期间恒空)、events 为空无需偏移换算——状态一致。
- 测试 `open_osc_saturated_feed_skips_but_keeps_events`:两个 4096B 纯文本块零事件、终止块 Mark@1、收口后快筛恢复(SyncEnd 正常);修复前这两块会整块深喂(可观察差异仅在 CPU,测试以行为面锁定门的存在性)——判别力对"门不破坏正确性"充分,对"性能确实降级"为间接(需基准;模块既有 25.4% 基线在案)。

---

## 回归检查(F2 面)

1. **良构流不变量**: 既有全量绿——`osc_st_terminator_split_between_chunks`/`event_order_is_chunk_invariance`/`osc7_survives_arbitrary_splits`/`osc94_progress_chunk_split_invariance`/`stream_invariance` 8 条:ST/BEL 良构路径与切分不变量行为不变(F2-06 改动仅在裸 ESC 分支分岔)。
2. **单块 kitty 直传**: 终块合并只在多块路径;单块 f=32/PNG/Sixel 语义不变(既有 kitty/Sixel 全套测试绿)。
3. **C 键**: 解析移除后客户端发 `C=0/1` 均为 no-op,与修复前可观察行为一致,无回归。
4. **范围外混入**: kitty.rs diff 含 F1-03(Insert/F1-F12)与用户 WIP 成分;graphics.rs/sidecar.rs 的 diff 与 F2 修复声明一一对应,未发现越权改动 app/render/surface。
5. **本机环境注意**: 本批含真实 ConPTY 测试(pty.rs 三条新增在 F4 面);F2 全部为纯内存状态机测试,无环境依赖。

## 质量门(本机实跑,2026-12-28)

| 门 | 结果 |
| --- | --- |
| `cargo clippy -p mica-core --all-targets -- -D warnings` | **通过,0 warning** |
| `cargo test -p mica-core`(全量含集成) | **全绿:lib 275 passed / 0 failed / 3 ignored(既有 bench),agent_control 14、corpus_bench 2 ignored、cursor_visibility 1、kill_child 2、launch_argv 3、powershell 3、repo_invariants 3、stream_invariance 8,Doc-tests 0** |

## 汇总

| ID | 结论 | 一句话证据 |
| --- | --- | --- |
| F2-01 | 闭合 | 唯一 insert 落点前置 evict_for 双维度条件;同 id/清空重灌均无法使 len>512 |
| F2-02 | 闭合 | 仅显式 T 放置,缺省/未知 → Transmit,与上游/规范一致 |
| F2-03 | 闭合 | 匹配条件含 image_id;placement_id 无下游单键 identity 用途 |
| F2-04 | 闭合 | apply_delete 首行无条件清 pending,先于选择器 match,全形态覆盖 |
| F2-05 | 闭合 | 三键无修饰产 legacy 字节,release 仅 all-keys;偏离"回 None"方向有据 |
| F2-06 | 闭合(主链) | 所报触发链整块/分块/逐字节全闭合;相邻畸形子形态残留(见遗留) |
| F2-07 | 部分闭合 | core 标记+测试尽;render 消费待 F11,端到端未闭合(已声明) |
| F2-08 | 闭合(声明方案) | 死字段删净零残留,假等价声明移除,偏差如实入档 |
| F2-09 | 闭合 | 续/终块仅 m/q 生效,身份键以首块为准;单块路径不变 |
| F2-10 | 闭合 | 饱和门等价性成立(osc_raw 1024 截断),终止块不拦,收口复位 |
