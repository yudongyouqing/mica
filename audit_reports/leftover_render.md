# mica-render 遗留项收口日志(audit 8.5 遗留 L9–L12)

- 修复对象:审计报告 8.5 节 mica-render 遗留——L9(F8-05 残留,dwrite.rs)、
  L10(F8-01 系统回退排序,dwrite.rs)、L11(F7 残留,pipeline.rs/background.rs)、
  L12(回归守护测试),共 4 组。
- 输入:`audit_reports/f7_selfreview.md`(F7-02 未闭合面/F7-03 残余/F7-04 残余 (b))、
  `audit_reports/f8_selfreview.md`(F8-01 残余/F8-05 未闭合面/遗留清单)。
- 分支:`fix/audit-2026-12`;修复日期:2026-12-28。
- 改动文件(严格受限):`crates/mica-render/src/font/dwrite.rs`、
  `crates/mica-render/src/pipeline.rs`、`crates/mica-render/src/background.rs`
  (+ 内嵌测试)。未执行 git commit/add。
- 未触碰:`font/frame.rs`(用户 WIP)、`font/atlas.rs`、`font/sprite.rs`、
  `font/router.rs`——L11 的 write_off 合并**无需**动 atlas.rs
  (`ByteBudget::write_off_leases` 原语已存在,只改调用点形态);
  工作树中 frame.rs、docs/titlebar-preview.png 及 mica-core/mica-mux/mica-app
  的改动系并行用户 WIP/其他收口代理,与本修复无关。

---

## L9|F8-05 残留:HasCharacter 层失败按"不含" + Failed 重试无节流(dwrite.rs)→ **闭合**

### (a) HasCharacter 层 COM 失败 = "未知",不再落任何负缓存

**改动**:

1. 删除 `FamilyFaces::has_character`(bool,COM 失败 `is_ok_and` 归 false——
   F8-05 审计点名的"按不含处理"层),改为路由器级三态探测
   `DwriteRouter::has_character(&IDWriteFont, ch) -> Option<bool>`
   (dwrite.rs:620):`Some(true/false)` = 确定含/不含,`None` = COM 瞬时失败
   (未知)。四个调用点(链探测 dwrite.rs:781、`family_for`、回退池探
   dwrite.rs:654、系统扫描 dwrite.rs:725)全部走该入口。
2. 新增 `FallbackOutcome { Found(u16) / Absent / Unknown }` 三态
   (dwrite.rs:176):`scan_system_collection` 对 `GetFontFamily`/
   `GetFirstMatchingFont`/`HasCharacter`/四态面解析的任一失败置
   `had_failure` → `Unknown`,**不落 fallback_map 负缓存**(此前这些失败
   全部按"不含"跳过,瞬时故障期把"未知"永久缓存成 Missing→"?");
   仅全序零 COM 失败的 `Absent` 才 `fallback_map.insert(ch, None)`。
   `resolve_system_fallback` 同构:池探失败记 `pooled_unknown`,扫描
   `Absent` 且池探有未知时整体升格 `Unknown`。
3. 链探测未知传播:`rasterize` 链探测记 `chain_unknown`(dwrite.rs:779)——
   即使系统扫描确定 `Absent`,只要链层存在未知,整体升格
   `RasterOutcome::Failed`(不缓存、TTL 内 "?" 兜底),不断定 Missing
   永久吞字(fallback_map 只代表系统集合事实,可与 Failed 共存:系统层
   的零失败结论照常缓存,重试只重探链层)。

### (b) 深层光栅 Failed 重试加 500ms 短 TTL 负缓存

**改动**:`RASTER_RETRY_TTL = 500ms`(dwrite.rs:186)+
`failed_retry: BoundedCache<(char, u8), Instant>`(16 KiB/512 条,计入共享
character_budget,不持图集数据、换代无需清空)。`route` 在字符缓存查询后、
sprite/深层光栅前查 TTL(dwrite.rs:1387):窗内直接返回可见 "?" 兜底,
不再重做整链 COM 探测(此前系统性 DWrite 故障期整屏失败字符每帧重做
"≤8 次 HasCharacter + glyph index + 一次失败 COM"= 每帧数百次 COM 往返);
TTL 过期恢复重试自愈,再失败刷新时刻,成功后条目自然失效(不再被查)。
`Failed` 臂(dwrite.rs:1432)插入失败时刻;测试可注入 TTL=0 恢复
F8-05"下次查询即重试"断言形态(`set_raster_retry_ttl_for_test`)。

- 测试:
  - `has_character_com_failure_is_unknown_not_missing`(dwrite.rs:2018):
    注入 2 次 HasCharacter 失败(链探测 1 次 + 扫描首家族 1 次)→ 扫描
    Unknown → 可见 "?" 兜底、字符缓存与 fallback_map 全空;注入耗尽重试
    → 全序零失败 → 才落 `None` 负缓存 + "?" 缓存。
  - `chain_probe_failure_keeps_retry_window_even_when_scan_is_definitive`
    (dwrite.rs:2048):只注入链探测 → 系统层确定结论落负缓存但整体
    Failed(链层未知不断定 Missing),重试后 Missing→"?" 照常缓存。
  - `failed_raster_retry_is_throttled_by_short_ttl`(dwrite.rs:1984):
    TTL 内重复路由不触达 rasterize(注入保持未消费)、不污染字符缓存/
    ascii 快表;TTL 归零恢复重试(注入被消费)。
  - 既有 `transient_raster_failure_is_not_cached` 加 TTL=0 注入,断言形态
    不变(F8-05 语义锁保持)。

## L10|F8-01 残余:系统回退取集合序首家族(观感级)(dwrite.rs)→ **按任务预案:如实记录,不硬改**

**核查结论**:"无需 `implement` feature 即可拿到更优排序"的两条候选路线均不成立:

1. **集合序 ≠ 回退优先序的近似**:系统集合枚举序是字体缓存按家族名的
   排序,与 DWrite 内部按脚本的回退优先表(MapCharacters 对阿拉伯文优选
   Segoe UI/Tahoma/Arial、各区 CJK 默认面等)无对应关系——名字靠前的
   装饰字体可抢在优选面之前,仅字形样式观感差异,字形本体正确。
2. **正解 `IDWriteFontFallback::MapCharacters` 被 `implement` feature 卡死**:
   其 `analyzersource` 入参要求应用侧提供 `IDWriteTextAnalysisSource` COM
   实现,windows crate 须启用 `implement` feature 才能生成实现宏;本 crate
   仅开 `Win32_Graphics_DirectWrite`(crates/mica-render/Cargo.toml),且
   既有 shaping 路径刻意以零值 script analysis 直调 `GetGlyphs`、全程零
   COM 回调接口实现——引入 `implement` 改动 Cargo.toml,超本块允许文件
   范围。手工裸构 vtable 属"硬改",按任务预案不做。
3. **落地**:上述限制与迁移前提如实写入 `scan_system_collection` 文档注释
   (dwrite.rs:689-699"L10 观感级限制"段),代码行为不变。

## L11|F7 残留:acquire 持锁跨解码 / to_vec 双拷贝 / Failed 残条目无界 / write_off 放大(pipeline.rs/background.rs)→ **闭合**

### (a) 背景 acquire 两段式:解码移出进程 store 锁 + per-key 门票防重复解码(background.rs)

**改动**:`BackgroundStore` 由 `HashMap<Device, BackgroundCache>` 类型别名改为
结构体 `{ caches, inflight }`(background.rs:66),`inflight` 为
`(path, mtime, len) → Arc<Mutex<()>>` 解码门票表。`acquire_with`
(background.rs:138)拆三段短临界区:

- 段一(锁内):查缓存命中即走;未命中取同图门票(HashMap 操作,不覆盖解码);
- 门票互斥 + 段二(锁内双查):同图并发首载在门票上串行,后到者先双查——
  先到者已入库则直接复用,**不重复解码、不重复上传**;
- 锁外解码+重采样(`decode` 以 `impl Fn` 参数注入,生产路径传 `load`,
  测试传计数闭包);
- 段三(锁内):LRU 淘汰 + 记账 + `write_texture` + 入库(门票挡住同图
  并发,无需再双查)。

门票清理走 `DecodeTicketCleanup` RAII(background.rs:118):持票者任何退出
路径(成功/解码失败 `?`/预算拒绝/双查命中)都在函数尾 drop 时移除
inflight 条目,门票表规模以并发在途同图首载数为上界。锁序只有
门票锁→store 锁单向(取门票在 store 锁内只做 HashMap 操作,从不持 store
锁等门票锁),清理 drop 点由变量逆序 drop 保证未持 store 锁——无环无死锁。
跨设备同图仍各自解码入库(纹理本身设备绑定,与修前语义一致)。

### (b) 解码产物 to_vec 双拷贝消除一份(pipeline.rs:2658)

**改动**:`draw_stored_image` PNG 就绪分支的解码产物 `Arc<[u8]>` 提升到
match 外延迟初始化绑定存活整个上传帧,`Cow::Borrowed(decoded_hold
.as_deref()…)` 直接借自持 Arc——上传同帧完成、`purge_decoded_images` 后
Arc 仍持有缓冲,生命周期充分;每次 revision 更新的一次性上传帧不再多拷
一份整图(≤64 MiB)。

### (c) Failed 解码残条目按计数封顶(pipeline.rs:1277、1371)

**改动**:`MAX_DECODED_IMAGE_ENTRIES = 256`——`Failed` 条目 0 字节,字节
LRU 永不逐出,损坏图 revision 键的残条目(每条约百字节)随图流无界累积;
`insert_decoded_image` 增加条目数封顶循环,逐出对象**优先 Failed**(纯垃圾
先清)、同优先级内按 LRU——避免为清垃圾逐出有用的 Ready 产物。

### (d) 退役泵 write_off 合并为每周期单次(pipeline.rs:1197、1236)

**改动**:泵 retain 闭包体内的逐条目 `write_off_leases()` 抽出——批次结算
主体抽为独立函数 `settle_retirement_batch(pending) -> bool`(done 出队 +
宽限过期出队,返回本周期是否发生宽限过期),泵循环对返回 true 的周期做
**单次** `write_off_leases()` + 单次告警日志(pipeline.rs:1199)。
F7-04 自审指认的放大面闭合:GPU 丢失后连续关多窗,漂移不再按过期条目数
叠加(两次核销之间窗口线程新预约被归零的面消失),每周期至多核销一次。
核销调用点唯一且在批次结算之后,由结构锁定"单次"。

- 测试:
  - `background_two_phase_acquire_decodes_once_under_concurrent_first_load`
    (background.rs:498):4 线程并发首载同一张图,注入解码计数闭包断言
    `decode_count == 1`、四窗 `Arc::ptr_eq` 同一共享纹理、缓存恰 1 条、
    `inflight` 完成后不留残票(**开发期该测试真实抓出初版缺 RAII 清理
    的门票泄漏**,修复后通过)。
  - `failed_decoded_image_entries_are_count_bounded`(pipeline.rs:4317):
    直灌 512 个 Failed 条目(独占 pane 号不与真实键冲突),断言总量
    `< 512`(确有逐出)且 `<= 256 + 16`(封顶生效;余量覆盖并行执行下
    其他用例的活跃条目)。
  - `retirement_settle_batch_reports_one_expiry_for_merged_write_off`
    (pipeline.rs:4274):3 个超宽限期条目 + 1 个已完成条目 → `settle_
    retirement_batch` 返回恰好一次过期标记、批次清空、4 槽随条目 Drop
    全数归还(槽位账本不经 write_off)。
  - 既有 `background_budget_rejects_then_recovers_via_lru_eviction` 适配新
    签名/新 store 类型(`BackgroundStore::default()` + 注入 `load`),
    行为断言零变化。

## L12|回归守护 → 已随 L9–L11 落地

6 个新测试(上列)+ 1 个既有测试适配;并行执行下无新增全局状态断言:
背景计数用例用注入式 store(不触进程级 `background_store`,无需 bg_cache_lock
串行);Failed 计数断言留 16 条余量容忍并行共存条目;逐出优先 Failed 保证
不逐出其他用例的 Ready 产物。

---

## 门禁(本机实跑)

| 门禁 | 结果 |
|---|---|
| 逐文件 rustfmt(edition 2024)| ✅ 三文件 `--check` 干净 |
| `cargo clippy -p mica-render --all-targets -- -D warnings` | ✅ exit 0,零告警(中途一次 `unused_assignments` 于 `decoded_hold` 初值,改延迟初始化绑定后清零) |
| `cargo test -p mica-render`(默认并行)| ✅ **3/3 次全绿:147 passed / 0 failed / 6 ignored**(基线 141 + 新增 6)+ 集成测试 3 passed + doc-tests 0 |

## 汇总

| ID | 结论 | 一句话 | 测试 |
|---|---|---|---|
| L9 | 闭合 | HasCharacter 层三态化(失败=未知,不落负缓存,链层未知时 Absent 仍升 Failed)+ 深层光栅 Failed 500ms TTL 负缓存消除故障期每帧 COM 风暴 | has_character_com_failure_is_unknown_not_missing / chain_probe_failure_keeps_retry_window_even_when_scan_is_definitive / failed_raster_retry_is_throttled_by_short_ttl |
| L10 | 如实记录 | 集合序是名字排序非回退优先序;MapCharacters 正解被 windows `implement` feature 卡死(超允许文件范围),限制与迁移前提写入 scan_system_collection 注释,不硬改 | (行为不变,注释级) |
| L11 | 闭合 | acquire 两段式(锁内查缓存→锁外解码→锁内插入,per-key 门票+RAII 清理防重复解码);to_vec 双拷贝消一份;Failed 残条目 256 计数封顶(逐出优先 Failed);退役泵 write_off 每周期单次核销 | background_two_phase_acquire_decodes_once_under_concurrent_first_load / failed_decoded_image_entries_are_count_bounded / retirement_settle_batch_reports_one_expiry_for_merged_write_off |
| L12 | 闭合 | 上述改动 6 新测试 + 1 适配,并行下无新增全局状态串行依赖 | 见上 |
