# mica-render 终审返工与遗留修复只读自审(final review)

- 审查人:独立终审代理(全新上下文,不采信修复日志,逐条回读工作树代码)
- 分支:`fix/audit-2026-12`(工作树未提交态即审查对象;frame.rs 用户 WIP 不在范围)
- 审查对象:A = 终审返工 R4(报告 8.3);B = 遗留修复 L9–L12(`leftover_render.md`)
- 日期:2026-12-28

---

## 0. 门禁实跑(本机,工作树现状)

| 门禁 | 结果 |
|---|---|
| `cargo test -p mica-render`(默认并行)第 1 次 | ✅ 147 passed / 0 failed / 6 ignored + 集成 3/3(2.56s) |
| `cargo test -p mica-render` 第 2 次 | ✅ 147 passed / 0 failed / 6 ignored + 集成 3/3(2.11s) |
| `cargo clippy -p mica-render --all-targets -- -D warnings` | ✅ exit 0,零告警 |
| rustfmt --edition 2024 --check(三文件)| ✅ 干净 |

147 = 基线 141(报告 8.4)+ 新增 6,与 L12 清单一致。工作树 diff 与四组遗留修复
声明范围严格一致(pipeline.rs 7 hunk / background.rs 13 hunk / dwrite.rs 14 hunk,
逐 hunk 核对无越界改动;Cargo.toml 未动)。

---

## A. R4 终审返工核验(已随 4662d6f 入库,工作树同态)

### A-1 背景缓存用例串行互斥(bg_cache_lock)✅

- 全文件仅两处用例触碰进程级背景缓存,两处**都持锁**:
  - `split_batches_bind_own_atlas_pixels`(pipeline.rs:3255 持锁)——末段
    3383 `set_background_image(Some)` 预填进程级缓存;
  - `background_texture_is_shared_across_renderers`(pipeline.rs:4344 持锁,
    函数级 guard 全程覆盖)。
- `background_budget_rejects_then_recovers_via_lru_eviction` 与
  `background_two_phase_acquire…` 用注入式 store,不触进程级
  `background_store`,正确地不加锁(L12 声明属实)。
- 小疵(不阻塞):pipeline.rs:3020 的 `bg_cache_lock` 文档注释写的是
  "pipeline_and_atlas 与 background_texture_is_shared 互踩",实际对锁的
  另一用例是 `split_batches_bind_own_atlas_pixels`(疑似测试改名后未同步,
  纯注释级)。

### A-2 相对增量断言(entries0/bytes0 锁内快照)✅

- pipeline.rs:4372 `(entries0, bytes0) = background_cache_stats()` 位于
  `_bg_guard` 持锁期内(guard 声明于 4344、函数作用域),快照必然串行稳定。
- 断言全部相对化:`entries == entries0 + 1`、`bytes == bytes0 + 4*4*4`、
  第二窗复用后仍 `entries0 + 1`——先到用例(含 split_batches 预填)遗留的
  缓存条目不再影响判定。修前"并行互踩 left=2/right=1"的脆弱形态消除。

### A-3 quota 断言有界轮询(PollType::Wait)✅(带一处文案疵)

- pipeline.rs:4158-4172:`while quota.used() != expected { assert spins<600;
  poll(Wait{submission_index: None, timeout: 50ms}); sleep 5ms }`。
- `submission_index: None` 语义正确:等待队列上**全部已提交**工作完成或超时
  ——退役生效依赖 work-done 回调在 poll 内触发,None 无需跟踪具体 submission
  序号;每轮至多阻塞 50ms 同时泵回调,快机 1–2 轮即退出,慢机不再即时断言红。
- 上界核算:600 轮 × (50ms Wait 超时 + 5ms sleep) = **最坏 ≈33s**,非注释
  与修复日志所称"上限≈3s"(3s 只数了 sleep;仅故障态打满)。断言失败文案
  "within 3s" 同样不准确。仅故障路径受影响,行为有界,不阻塞;建议后续
  顺手改文案为 600×55ms 或下调轮数。
- `let _ = device.poll(...)` 容忍设备丢失错误,配 capped assert 诊断信息,
  形态可接受。

---

## B. 遗留修复逐项核验

### L9|HasCharacter 三态 + Failed 500ms TTL ✅ 闭合

**(a) 三态与保守升级——方向正确,"每帧重扫"担忧不成立。**

- `has_character` → `Option<bool>`(dwrite.rs:620):COM 失败 = None(未知),
  不再 `is_ok_and` 归 false;四调用点(family_for:613、池探:659、
  scan_system_collection:728、链探测:787)全走三态入口。
- `scan_system_collection` 任一层失败(GetFontFamily/GetFirstMatchingFont/
  HasCharacter/四态面解析)置 `had_failure` → `Unknown`,不落 fallback_map
  (dwrite.rs:748-752);仅全序零失败 `Absent` 才 `insert(ch, None)`
  (dwrite.rs:679-681)。`resolve_system_fallback` 的 `Absent if
  pooled_unknown → Unknown`(678)补齐池探未知,语义正确。
- **链层未知 × 扫描确定 Absent → 升 Failed(dwrite.rs:801)是正确的保守**:
  Missing 断言"配置链+系统集合均无字",链层存在未确认家族时该断言不可证,
  升 Failed(不缓存、TTL 内 "?"、过期重试)而非永久吞字,方向无误。
- **不会把"确定不含"误判成每帧重扫**,两层节流兜底已核实:
  1. fallback_map 的系统层 `Absent` 负缓存**照常落盘**(该分支不感知
     chain_unknown——它只代表系统集合事实),重试时 647-652 缓存直命中,
     **系统集合整扫不复发**;
  2. route 层 TTL(dwrite.rs:1391-1395)把重试频度压到每 (char,style) 至多
     每 500ms 一次,单次重试成本 = 链探测(≤链家族数次 HasCharacter)+
     fallback_map 命中。最坏情形(HasCharacter 永久失败)也是每 500ms 一次
     轻量链探,非每帧整扫。
- 字体换代(sync_generation,dwrite.rs:544)清 ascii/cache/run_caches 但不
  清 failed_retry/fallback_map——前者有意(无图集数据,注释如实),残留
  影响 ≤ 500ms 的旧 "?" 窗口,可忽略;fallback_map 本就是集合事实域(前版
  语义),一致。

**(b) Failed 500ms TTL 负缓存——时钟源与并发均正确。**

- `failed_retry: BoundedCache<(char,u8), Instant>`(dwrite.rs:133),
  16 KiB / 512 条,计入共享 character_budget(仅记账,ByteBudget 内部
  Mutex 账本线程安全);键不含图集数据,换代不清(同上,无害)。
- 时钟源 `std::time::Instant`(单调,QPC),插入取 now、查询 `elapsed() <
  ttl`,无系统时间回拨风险;TTL 时长为 router 字段 `raster_retry_ttl`
  (dwrite.rs:186/518),测试可注入 0。
- 并发:route 为 `&mut self`,DwriteRouter 每窗单线程使用(Cell 字段致
  !Sync),无共享可变竞争;路由序 ascii 快表 → 字符缓存 → TTL 检查 →
  sprite → rasterize,TTL 检查先于一切 COM 探测,风暴阀位置正确;Failed
  臂插入时刻(1436),成功后字符缓存短路使 TTL 条目自然失效;字符缓存条目
  被逐出而 TTL 未过时的 ≤500ms 多余 "?" 窗口,有界可忽略。

### L10|系统回退排序限制文档化 ✅ 如实、不改行为

- dwrite.rs:689-699 注释如实描述:scan 取集合枚举序(0..count 首个含字
  家族,代码同款),即字体缓存按家族名的排序,非 DWrite 按脚本回退优先表;
  正解 MapCharacters 需 `IDWriteTextAnalysisSource` COM 实现 → windows
  crate `implement` feature。已核实 `crates/mica-render/Cargo.toml` 仅开
  `Win32_Graphics_DirectWrite`(workspace windows 0.62),无 `implement`,
  且 Cargo.toml 未被本批触碰——"超允许文件范围"的说法与事实一致。
- 本组 diff 仅注释,行为零变化。按任务预案处置正确。

### L11|F7 残留四项 ✅ 闭合

**(a) background.rs 两段式 acquire + per-key 门票 + RAII——正确,无死锁。**

- `BackgroundStore { caches, inflight }`(background.rs:66),段一(锁内
  查缓存/取门票,161-171)→ 门票互斥(174)→ 段二锁内双查(182-192)→
  锁外解码(196)→ 段三锁内记账/上传/入库(200-270)。store 锁全程不覆盖
  解码;段三仍持锁上传(write_texture + gate.read),成本远低于解码,可接受。
- 门票 `inflight.entry(key).or_default().clone()`:并发首载同图共享同一
  Arc<Mutex<()>>,后到者双查直命中,不重复解码/上传(测试注入计数锁
  decode_count==1,判定确定性成立:后到者只能在先到者释放门票后进入,
  而先到者释放前必已入库)。
- 锁序单向门票→store:取门票只在 store 锁内做 HashMap 操作;清理 Drop 取
  store 锁时持票——反向(store 持有等票)不存在,无环。
- RAII 清理正确性逐路径核过:段三 store guard(200)声明于 `_ticket_cleanup`
  (177)**之后**,逆序 drop 先放 store 锁再跑清理,预算拒绝 Err 路径
  (222)不自死锁;双查命中早退路径的段二 guard 在块内先行释放;解码失败
  `?` 路径不持 store 锁。全部退出路径均清 inflight。
- 已知无害残余(未文档化,不阻塞):先到者**解码失败**清理门票后,同图
  后到 B(持孤票重试解码中)与新到 N(新建门票)可短暂并发重复解码——
  仅故障窗口内的冗余解码,两份产物各带各的预算租约,后插者覆盖缓存,
  无泄漏无死锁。

**(b) pipeline.rs Cow::Borrowed 消除 to_vec——生命周期正确,无悬垂。**

- pipeline.rs:2658 `decoded_hold: Option<Arc<[u8]>>` 提升到 match 外延迟
  初始化绑定(PNG 就绪臂赋值,Rgba8 臂保持未初始化但从不读取——Rust
  延迟初始化语义合法,clippy 零告警佐证);`Cow::Borrowed` 借自
  `decoded_hold.as_deref()`,绑定存活至整个 `if !cache_hit` 块尾(含
  write_texture 上传),声明序保证 rgba_buf 先于 decoded_hold 释放。
- `take_decoded_image` 返回 `image.rgba.clone()`(pipeline.rs:2592,Arc 克隆
  出缓存),此后 purge/逐出/换代均不影响在传缓冲,无悬垂。每次 revision
  更新省一份 ≤64 MiB 拷贝,达成声明。

**(c) Failed 残条目 256 计数封顶,逐出优先 Failed——正确。**

- pipeline.rs:1371-1385:`while map.len() >= 256` 逐出,受害者
  `min_by_key((!Failed, touched))`——bool 首键 Failed(false)恒先于
  Ready(true),同优先级按 touched LRU。插入后总量 ≤256。
- 逐出优先 Failed 的防护效果已被测试依赖:计数用例灌 512 个 Failed 条目
  时,同场并行的其他用例 Ready 产物不会被牵连(Failed 池非空时轮不到
  Ready)。字节 LRU 环节(pipeline.rs:1355)选受害者不带 Failed 优先——
  可能先逐出 0 字节 Failed 条目白转一轮再清 Ready,纯效率微疵,行为正确
  且先于本批存在。

**(d) settle_retirement_batch 每周期单次 write_off——单次核销足以覆盖多设备代际。**

- 抽函结构(pipeline.rs:1236-1250):retain 内出队 done 条目与宽限过期条目,
  返回 bool;泵对 true 周期**单次** `write_off_leases()`(1205)。
- **为什么单次足够**:`ByteBudget::write_off_leases`(atlas.rs:98-102)是
  进程级全局账本操作——`used=0` + epoch+1,将**所有**搁浅租约(不分设备、
  不分代际)一次性赦免;账本本就无按设备粒度,同周期多 stale 条目/多设备
  代际天然由一次全局核销覆盖。跨周期的新过期会再触发一次核销(epoch 幂等,
  先前赦免的 permit 经 epoch 失配变 no-op,不会重复归还),漂移频度从
  "每过期条目一次"降到"每发生核销的周期至多一次",与条目数解耦——修复
  目标(F7-04 放大面)达成。
- 健康租约被顺带赦免的固有漂移由 epoch 采用机制自纠(下次 grow/shrink
  重挂新 epoch 只记增量,atlas.rs:126-131/147-151),属 F7-04 既有设计,
  本批只降低触发频度,未引入新风险。
- 核销调用点唯一性已 grep 核实:生产代码仅 pipeline.rs:1205 一处
  (atlas.rs:1168/1194 为测试),"单次"由结构锁定。

### L12|六个新测试判别力 ✅(其中 1 个为结构性弱锁,可接受)

| 测试 | 判别力 |
|---|---|
| `has_character_com_failure_is_unknown_not_missing`(dwrite.rs:2018)| 强:注入 2 次→Failed 非 Missing、字符缓存与 fallback_map 双零(旧实现此处分值 1/1 即红);注入耗尽后才落负缓存。TTL=0 注入保证重试真探。|
| `chain_probe_failure_keeps_retry_window_even_when_scan_is_definitive`(dwrite.rs:2048)| 强:单注入链探→系统层确定结论落负缓存(fallback_map=1)但整体 Failed(cache=0);重试走负缓存直命中仅重探链层→Missing。直接锁住"系统事实可与 Failed 共存"关键设计,朴素修法(一律 Unknown 不缓存)在此红。|
| `failed_raster_retry_is_throttled_by_short_ttl`(dwrite.rs:1984)| 强:TTL 窗内注入旗标未被消费证明未触达 rasterize、不污染字符缓存/ascii 快表;TTL=0 后注入被消费证明恢复重试。无真实 sleep,TTL 窗内断言依赖 500ms >> 语句间隔,稳。|
| `background_two_phase_acquire_decodes_once_under_concurrent_first_load`(background.rs:498)| 强:4 线程真并发,decode_count==1(无门票即 4,判定确定)、四窗 Arc::ptr_eq、恰 1 缓存条目、inflight 清空(门票泄漏即红;修复日志称开发期真实抓过)。注入式 store,无全局状态。|
| `failed_decoded_image_entries_are_count_bounded`(pipeline.rs:4317)| 中强:512 灌入后 len<512(确有逐出)且 ≤272(封顶生效)。16 条余量容忍并行共存条目——当前同场用例插入量远小于 16,成立;余量是唯一时间性假设。逐出优先 Failed 保证不动他例 Ready 产物,余量设计自洽。|
| `retirement_settle_batch_reports_one_expiry_for_merged_write_off`(pipeline.rs:4274)| 中:3 过期+1 完成→返回恰好 true、批次清空、4 槽经 Drop 全还(槽位账本不经核销)。bool 返回只能证"合并为一",不能直接数 write_off 调用次数(全局副作用不可注入观测)——"每周期单次"由调用点唯一性结构锁定(已独立核实),测试属契约级弱锁,可接受。|

适配 2 例(`transient_raster_failure_is_not_cached` 加 TTL=0、
`background_budget_rejects_then_recovers_via_lru_eviction` 新签名注入式
store)行为断言零变化,核实无误。

---

## 结论汇总

| 项 | 结论 | 一句话 |
|---|---|---|
| R4-1 bg_cache_lock 串行 | ✅ | 两个触进程级背景缓存的用例(split_batches 末段预填 / background_texture_is_shared)都持锁,注入式 store 用例正确不加锁 |
| R4-2 相对增量断言 | ✅ | entries0/bytes0 快照在函数级 guard 持锁期内,断言全相对化 |
| R4-3 quota 有界轮询 | ✅(文案疵)| Wait{None,50ms} 语义正确、慢机不再即时红;最坏上界实为 ≈33s(600×55ms)非"≈3s",仅故障路径,建议顺手改文案 |
| L9 三态+保守升级 | ✅ | 失败=未知不落负缓存;链层未知×扫描 Absent 升 Failed 方向正确,系统层 Absent 照常缓存+route 500ms TTL 把重试压到每 500ms 一次链探,无每帧重扫 |
| L9 TTL 负缓存 | ✅ | Instant 单调时钟、&mut self 单窗单线程、BoundedCache 有界、TTL 检查先于一切 COM 探测、换代不清无害 |
| L10 文档化 | ✅ | 注释如实、Cargo.toml 仅 DirectWrite 无 implement 属实、行为零变化 |
| L11(a) 两段式 acquire | ✅ | 段一查/取票→门票互斥→段二双查→锁外解码→段三入库;门票→store 单向无环;四类退出路径 RAII 清理全核过(故障窗口罕见重复解码无害) |
| L11(b) Cow::Borrowed | ✅ | decoded_hold 延迟初始化绑定存活整个上传块,Take 返回 Arc 克隆,无悬垂,省一份 ≤64MiB 拷贝 |
| L11(c) 256 封顶 | ✅ | min_by_key((!Failed, touched)) 首键 Failed 恒优先、同级 LRU,插入后 ≤256,不伤他例 Ready |
| L11(d) 单次 write_off | ✅ | 账本进程级全局+epoch 幂等,一次核销覆盖同周期全部 stale 条目与所有设备代际;调用点唯一已核实;跨周期再核销为既有 F7-04 语义 |
| L12 判别力 | ✅ | 6 测试 4 强 2 中(计数用例余量 16、settle 测试为结构弱锁),并行无新增全局串行依赖 |
| 门禁 | ✅ | test ×2 全绿(147/0/6)+clippy -D warnings 零告警+rustfmt 三文件干净 |

**总评:R4 与 L9–L12 全部核验通过,无需返工。** 非阻塞观察 4 条:
① quota 轮询上限文案"3s"与实际最坏 ≈33s 不符(故障路径,建议改文案);
② `bg_cache_lock` 文档注释引用旧用例名 pipeline_and_atlas(实际为
split_batches_bind_own_atlas_pixels,注释级);
③ 两段式 acquire 解码失败窗口的罕见重复解码未文档化(无害);
④ 字节 LRU 选受害者不带 Failed 优先可能白转一轮(先于本批存在,纯效率)。
