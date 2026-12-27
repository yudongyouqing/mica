# F8 字体与图集子系统 修复自审(self-review)

- 审查人:F8 自审代理(独立回查,不采信 fix 日志结论,逐条按"待证伪假设"读当前工作树)
- 审查对象:`fix/audit-2026-12` 工作树(vs HEAD 4076bd6),范围 = `crates/mica-render/src/font/`(atlas.rs / dwrite.rs / sprite.rs);frame.rs 为用户 WIP,按指示跳过内容审查
- 输入:`audit_reports/f8.md`、`f8_verify.md`、`f8_fix.md`(F8-04 50 分按指示不修,不在逐条范围)
- 结论分级:闭合 / 部分闭合 / 未闭合

---

## F8-01|无系统级字形回退:链外字符不可见空白 → **闭合**

### 修复实况(逐点核对当前代码)

1. **回退链补全**。`rasterize`(`dwrite.rs:660-691`)在配置链 `position(|f| f.has_character(ch))` 全 miss 后走 `resolve_system_fallback`(`dwrite.rs:590-602`):先查 `fallback_map`(负结果同样缓存的 `BoundedCache<char, Option<u16>>`,64 KiB/2048 项,计入 32 MiB 共享 `character_budget`),再查 `fallback_pool` 池内已解析家族(同脚本连发免整扫),最后 `scan_system_collection`(`dwrite.rs:607-634`)全序枚举系统集合(`GetFontFamilyCount` → 逐家族 `GetFirstMatchingFont(NORMAL)` → `HasCharacter`),首个含字家族经 `family_faces_from` 解析**四态面**(非 UI 路径,bold/italic 候选级联照常可用)挂进 `fallback_pool`(Arc 保地址稳定)。
2. **不可见空白根除**。系统集合也无 → `RasterOutcome::Missing` → route(`dwrite.rs:1292`)落**可见 "?"(replacement)并缓存**,不再 `blank_glyph()`(uv/size 全零)——`f8_verify.md` 指认的"复制有内容、屏幕无字"主症状消除;blank 仅保留给空白字符/空墨字形(语义正确)。
3. **启动/运行期性能(任务问询点:懒加载?每字符扫描?负缓存?)**:懒加载成立——只有链 miss 才触发;每字符不做整扫:`fallback_map` 命中零 COM、池命中 O(pool) 次 `HasCharacter`;冷 miss 每**新脚本**才一次 O(系统集合) COM 全扫(~数百次探测,一次性),结果(含负结果)按码位缓存 2048 项。`f8.md` 最坏担忧(每字符扫描)不成立。负缓存成立:未分配码位 U+0378 实测走 Missing→"?" 缓存且图集三哨兵(revision/version/exhausted)全不动(`unassigned_codepoint_routes_to_visible_cached_replacement`)。
4. **与 F8-06 协同**:`fallback_collection` 用构造期(可能已受控刷新的)集合——刷新后回退扫描同样能看到新装字体;`new_internal` 刷新后 `collection` 变量整体替换(`dwrite.rs:316-322`),两消费方同源。

### 残余(不扣闭合)

- 扫描取"集合序第一个含字家族",非"最优/最合适字体"(如拉丁 Backup 前插入的装饰字体)——仅观感,WT 的 MapCharacters 会按优先级;仓库已有申报:`MapCharacters/IDWriteFontFallback` 需要 windows crate `implement` feature(超本块允许范围),留待后续。
- `HasCharacter` 的 COM 失败在链探测与系统扫描处仍按"不含"处理(`dwrite.rs:71-78` 注释明示)——与 F8-05 的未闭合面 (a) 同源,见该条。

### 测试核验

- `out_of_chain_scripts_fall_back_to_system_fonts`:Consolas 单链下阿拉伯/泰/天城文/谚文四脚本断言非零尺寸(旧代码零尺寸即挂)、非 replacement(回退真命中)、重复路由缓存同值——判别力强,本机实测通过(系统集合有覆盖字体)。
- `unassigned_codepoint_routes_to_visible_cached_replacement`:负路径锁(可见 "?" 缓存 + 图集 revision/version/exhausted 不动)——旧代码(blank 零尺寸)必挂。

---

## F8-02|sprite covers()/draw() 命中集不一致(U+254C..254F) → **闭合**

### 修复实况(逐点核对)

1. `covers()` 的 `0x2500..=0x257F` 全段收窄为 `0x2500..=0x254B | 0x2550..=0x257F`(`sprite.rs:12-19`),模块头注释补收窄依据。与 `draw_box` 实际臂并集逐段核对:`0x2500..=0x2503 | 0x250C..=0x254B`(sprite.rs:292)∪ `{2504,2505,2508,2509}`(:298)∪ `{2506,2507,250A,250B}`(:314)∪ `0x2550|0x2551` ∪ `0x2552..=0x256C`(:332)∪ `0x256D..=0x257F`(:366)= 恰为 `2500..=254B ∪ 2550..=257F`——**严格一致**。
2. 消费点联动确认:`route`(`dwrite.rs:1260`)sprite 守卫不再拦 254C..254F(超格 replacement 守卫不误伤);`route`(`dwrite.rs:1268`)`sprite::draw` 返回 None → 落 `rasterize` 字体路径(链内字形墨迹或 F8-01 系统回退);`shape_run_cached`(`dwrite.rs:840` 区)不再因 covers 拒含 254C 的段——行为分支与绘制来源重新对齐。

### TUI 可见影响评估(任务问询点)

254C..254F(单双虚线制表符)从 sprite 几何改走字体墨迹:链内字体含这四字形时,同一条 TUI 边框线上 sprite 实线族与字体虚线族混排的接缝**理论上回归**(audit 记载的症状面);但这是修复声明的取舍——四码位此前是"covers 说有、draw 画不出"的死洞(几何缺失必落字体,与收窄后路径等价),收窄只是把隐式行为变成声明一致。链内无字形时 F8-01 系统回退兜底可见。方向正确、无净回归。

### 测试核验(任务问询点:全码位遍历锁)

`covers_matches_draw_hit_set_across_bmp`(sprite.rs:800):`0..0x11000` 全码位遍历断言 `covers(cp) == draw(cp).is_some()`,另显式锁 254C..254F 移出。判别力强:任何未来 covers/draw 漂移(新增 covers 无臂、或删臂忘收窄)逐码位即挂;范围覆盖 braille 2800-28FF 与 powerline E0B0..E0BB(covers 集 ⊆ draw 集且 draw 超集部分返回 None,一致性成立)。本机实测通过。

---

## F8-03|replacement() 混淆"单字形超限"与"图集耗尽",fp 变化帧全量重建风暴 → **闭合**

### 修复实况(逐点核对)

1. **replacement 重写**(`dwrite.rs:497-508`):不再构造 `u32::MAX pixels:[]` 不可能位图调 `atlas.insert()`,改为直接引用构造期 `seed_fallback` 钉死的 3×5 可见 "?"(`fallback_rect()`,atlas.rs:437-444,`Rect{0,0,3,5}`,blit 在 R8 平面 (0,0),atlas.rs:445-450)——**零插入、零 revision/version 变化**,签名 `&mut self` → `&self`(佐证不再触碰图集可变状态)。`f8_verify.md` 确认的放大链(必然失败 insert → mark_exhausted → fp 变化帧 version+1 → 缓存全清 + GPU 整面重传)从源头斩断。
2. **atlas 语义拆分**(atlas.rs:384-398 新增 `mono_oversized`/`color_oversized`):含 padding 位(`checked_add(1)`,与 alloc 判定一致)、溢出防御(`is_none_or`);`insert`(:653-668)/`insert_color`(:677-690)/`insert_coverage`(:692-700)失败时——几何超限/非法位图只落可见 fallback **不置 exhausted**,仅真实配额/平面尺寸/索引失败 `mark_exhausted`(交 frame 边界按 fp 重建回收,recovery_key 防同 fp 风暴机制原样,atlas.rs 该区域 diff 为空)。`insert_color` 先做 `color_byte_len == pixels.len()` 校验,非法位图不会误判几何超限。
3. **五调用点全部受益**:`raster_dimensions_ok` 超限(:760-763)、连字同款、COLR 层数≥64/层累计>512²(:969-971)、union 画布>512²(:992)、`insert_color` 失败(:1033-1040)——任何一个只影响单字形,不再升级全局;连字路径 COM 失败兜底由 blank 改可见 "?"(blank 仅留空墨字形,:841-891)。
4. **与 F7 的交互(任务问询点:exhausted 拆分对 F7-04 写销路径的交互)**:拆分只改 insert 失败分类,不动 ByteBudget/租约/写销;F7-04 的 `write_off_leases` 仅由退役泵显式调用——两机制零交集。exhausted→重建通道仍是"真实配额失败"专属,F7-01 测试的恢复路径走的正是它,互不污染(详见 f7_selfreview.md 回归 1)。

### 残余(已声明 + 一个理论死角)

- 真实配额耗尽 → fp 变化帧全代重建的周期性成本**有意保留**(代内 append-only 的唯一回收手段,recovery_key 防同 fp 风暴完好)——fix 日志如实申报,审计确认属设计通道。
- 理论死角:`insert` 对"几何不超限但位图非法"(pixels.len 不符)仍 `mark_exhausted`——当前所有调用方内部构造位图,len 恒一致,不可达;若未来外部传入需补 len 校验。
- verify 修正项维持:72pt 下彩色平面配额路径(~200-300 枚互异 emoji)仍走真实配额通道触发重建——那是 F8-03 拆分**有意保留**的正常回收,非混淆复发。

### 测试核验

- `replacement_is_stable_and_never_poisons_the_atlas`:UV 代内稳定 + revision/version/exhausted 全不动 + 钉死 fallback 有墨——旧代码(insert 必败置 exhausted + revision 变)在此必挂,判别力强。
- `oversized_glyph_does_not_mark_generation_exhausted`:mono/彩色几何超限不 exhausted、`prepare_frame(fp)` 不全代重置(version 不变)、图集仍正常收字形、彩色超限返回 None——三态互斥的完整锁。
- 旧行为锁死测试 `glyph_wider_than_atlas_has_visible_fallback` 断言翻转(`!exhausted`,atlas.rs:1553-1560)——审计指认的"错误行为被测试固化"已纠正,且"可见 fallback"本体仍被锁住。

---

## F8-05|光栅化瞬时 COM 失败被永久缓存为空白,无重试窗口 → **部分闭合(主症状闭合;HasCharacter 层未动 + 重试无节流)**

### 已闭合面(逐点核对)

1. **失败分类三态化**(`RasterOutcome`,`dwrite.rs:163-176`):候选样式面/plain 的 `GetGlyphIndices` 区分 `.notdef`(Ok(0) → 继续候选/`Missing`)与 COM 失败(`Err` → 记 `com_failed`,候选循环 :692-703);灰度路径 `CreateGlyphRunAnalysis`(:753-755)/`GetAlphaTextureBounds`(:766-768)/`CreateAlphaTexture`(:782-789)失败均 `Failed`;COLR 路径 `TranslateColorGlyphRun` 报错保持"非彩色字形"正常信号(`Ok(None)` 回灰度,:923-926),枚举/MoveNext/GetCurrentRun/逐层分析/纹理提取中途 COM 错误归 `Err(())`→`Failed`(:928-977)。
2. **Failed 不入缓存**:`route`(:1295-1298)对 `Failed` 直接 `return self.replacement()`——**字符缓存与 ascii 直映快表都不写**(测试断言双空),下次查询重试,自愈窗口打开;本帧可见 "?" 不吞字;`log_raster_failure` 5s 节流至少告警一次(:636-648)。
3. **永久不可见根除**:blank 兜底全面改为可见 "?"(Missing 缓存、Failed 本帧兜底、连字 COM 失败 :841-891)——即使仍被缓存(见残余 c),用户看到的是可见 "?" 而非消失。

### 未闭合面(自审核实)

- (a) **HasCharacter 层的 COM 失败仍按"不含"**(`dwrite.rs:71-78`,注释明示;`scan_system_collection` 的 `HasCharacter` 失败同样 continue,:617-621)——`f8.md`/`f8_verify.md` 明确点名的该失败点(dwrite.rs:61-68 旧编号)**未改**:链探测+系统扫描双 HasCharacter 瞬时失败 → `Missing` → 可见 "?" **永久缓存**,无重试窗口。相比修复前只是"空白→可见 ?",自愈窗口对这一层不存在。F8-05 判部分闭合的主因。
- (b) **重试无节流**(任务问询点:每帧重试风暴风险?有无节流?):Failed 路径仅日志 5s 节流,重试本身无节流/TTL 负缓存——DWrite 持续故障(服务重启/内存压力)期间,每个可见失败字符每帧重做链扫描(≤8 次 HasCharacter COM)+ glyph index + 一次失败 COM 调用;整屏失败字符时为每帧数百次 COM 往返。触发面窄(系统性 DWrite 故障)、单次代价小,但风暴风险结构上存在;建议后续加短 TTL 负缓存(如 1s)。
- (c) **连字路径失败不入三态**:`rasterize_ligature` 的 COM 失败直接返回 replacement 并入 run 缓存(:841-891)——瞬时失败同样被缓存为 "?"(可见但不自愈,直到代际重建)。与 (a) 同属"失败仍被缓存"的残留面,仅影响连字序列。
- (d) 测试注入点 `test_fail_next_rasterize` 在 `rasterize` 顶部(:665-668)——判别力覆盖 Failed-不缓存主链(旧代码缓存空→`cache.len()==0` 断言必挂),但不覆盖 (a)/(c) 两层(它们不经该注入点)。

### 测试核验

`transient_raster_failure_is_not_cached`:失败帧可见兜底(uv==[0,0,3,5])、`cache.len()==0`、`ascii_cache[0]['X']==None`、重试自愈后正常缓存同值——对主链判别力强;范围局限见 (d)。

---

## F8-06|系统字体集合进程级快照:热重载看不见运行期新装字体 → **闭合(按申报范围;测试判别力有局限)**

### 修复实况(逐点核对当前代码)

1. **受控刷新**:`resolve_family_indexes`(命中/缺失分开返回,:187-216)+ `refresh_collection_if_missed`(:230-252):首遍仍 `checkForUpdates=false` 快照集合(启动/新建标签零重扫);**仅当配置链存在缺失家族**才以 `checkForUpdates=true` 做一次增量刷新,进程级 `AtomicU64` 毫秒戳节流 3s(`COLLECTION_REFRESH_MIN_INTERVAL_MS`)。`new_internal`(:316-322)与 `measure_metrics`(:303-309)**双接线**——热重载与 DPI 重建/mux 桥接路径均受益。
2. **索引位移处理(任务问询点)**:刷新后**全量重解析**——`collection = refreshed; let (rehits, _) = resolve_family_indexes(&collection, families)?; hits = rehits;`(两处同构,注释明言"刷新后家族索引可能整体位移")——按名重查天然免疫索引位移;刷新后的集合同时赋给 `fallback_collection`(F8-01 回退扫描同源)。
3. **触发条件(任务问询点)**:`if !misses.is_empty() && let Some(refreshed) = ...`——全命中路径零额外开销(不触碰注册表);节流保证热重载风暴(连续改配置)不连续刷;刷新仍找不到时 `eprintln` 点明缺失家族列表。
4. **消费方链路**:`config.rs:198-207` 热重载在旧 router 存活时建新 router → 新 router 构造经 `new_internal` → SHARED 单例快照陈旧 → miss → 刷新 → 新装家族命中;"装完字体立刻启用"不再需要重启进程。刷新仍失败(家族真未装)→ 缺失家族跳过、已装家族照常解析(部分解析,不再整体 bail——与旧行为一致的保底)。

### 残余(小)

- 刷新节流标记在 `GetSystemFontCollection` **之前**置位(:243-244)——刷新 COM 失败后 3s 内不再重试(低频,可接受)。
- 节流 check-then-store 非原子(:239-244)——并发 router 构建可绕过节流窗口多刷一次,后果无害。
- 多个 router(多标签)各自持旧快照,各自在首次 miss 时经节流刷新——3s 内收敛,期间新窗可能仍看不到最新字体(短暂,自愈)。

### 测试核验(判别力评估,任务问询点)

`missing_family_triggers_collection_refresh_and_partial_resolution`:链含虚构家族 → router 构建成功、已装家族全解析、缺失家族跳过。**判别力局限如实记录:该测试在修复前代码上同样通过**(旧代码对缺失家族静默跳过、已装照常解析、只有"全缺"才 bail)——它锁住的是"部分解析不 bail"的行为回归面,不锁"刷新发生"本身(运行期安装字体无法在测试内可控复现,checkForUpdates 的副作用不可观测)。测试名中的 triggers_collection_refresh 名实不符,属行为锁而非修复判别锁。

---

## 回归检查(F8 块)

1. **dwrite 三态 `RasterOutcome` 对既有调用方的影响(任务问询点)**:唯一消费者 `route`(:1288)已同步三分;`rasterize_ligature` 不经三态(自返回 GlyphInfo,内联兜底);`family_for` 仍被 `shape_run`(:1074)与 advance 路径(:1192)使用,非死代码;`rasterize_color` 签名改 `Result<Option<GlyphInfo>, ()>`,其调用点仅 `rasterize` 一处已适配;`cargo clippy --all-targets -D warnings` 零告警佐证无遗漏。shape_run/连字路径(ASCII 探针)不回退系统字体——链字体必含 ASCII,无缺口。
2. **sprite covers 收窄对 TUI 绘制的可见影响(任务问询点)**:254C..254F 走字体路径——见 F8-02 节评估,与死洞等价、无净回归;`route` 的 sprite 超格守卫(:1260-1266)不拦它们(守卫只在格子超限时触发,与 covers 无关)。
3. **exhausted 语义拆分与 F7-01/F7-04 交互**:零交集(详见 f7_selfreview.md 回归 1);`prepare_frame`/`recovery_key`/fp 通道区域 diff 为空,重建回收语义原样;`glyph_wider_than_atlas_has_visible_fallback` 断言翻转后仍锁"可见 fallback"本体。
4. **`insert_color` 失败分类的返回值兼容**:几何超限返回 `None`(与旧一致),dwrite `:1033-1040` 落 replacement——调用方兼容;`color_byte_len` 校验防非法位图误判几何。
5. **F8-01 系统回退的缓存键契约**:`fallback_pool` 的 `FamilyFaces` 与配置链同构(style 四面),`route` 缓存键 (char, style_bits) 不变;router 实例=字号×家族×DPI 的替换语义未变(DPI/配置变更仍整体重建),回退池随实例生灭,无跨实例污染。
6. **atlas.rs 的 F7-04 改动(ByteBudget Mutex/epoch)对 F8 语义零影响**:F8-03 拆分只动 insert 分类;`shaping_budget`/`character_budget` 独立 OnceLock 不受 gpu 预算写销影响。

## 门禁

| 门禁 | 结果(本机实跑) |
|---|---|
| `cargo test -p mica-render --lib -- --test-threads=1` | ✅ **141 passed / 0 failed / 6 ignored**(含 font 子集与 F8 新增 8 个测试全绿) |
| `cargo test -p mica-render`(默认并行) | ⚠️ 本机不稳定(失败/挂死均在 F7 新增 GPU 用例,font 纯 CPU 用例稳定;详见 f7_selfreview.md 门禁节) |
| `cargo clippy -p mica-render --all-targets -- -D warnings` | ✅ exit 0,零告警 |

## 汇总

| ID | 结论 | 一句话 |
|---|---|---|
| F8-01 | 闭合 | 链 miss → 懒加载系统集合回退(池复用+按码位负缓存),Missing 落可见 "?" 缓存;每新脚本一次冷扫描,启动零开销;HasCharacter 层失败面移交 F8-05 |
| F8-02 | 闭合 | covers 收窄至 2500..=254B ∪ 2550..=257F,与 draw_box 臂并集逐段核对严格一致;0..0x11000 全码位遍历锁判别力强;TUI 虚线符改走字体墨迹与死洞路径等价,无净回归 |
| F8-03 | 闭合 | replacement 引钉死 fallback rect 零触碰图集;insert 三入口拆分几何超限(不 exhausted)与真实配额(exhausted→重建通道保留);旧行为锁死测试断言翻转 |
| F8-05 | 部分闭合 | 深层光栅 COM 失败三态化不入缓存+重试自愈+节流日志,永久不可见根除;但 HasCharacter 层失败仍按"不含"(→"?" 永久缓存)、重试无节流、连字路径失败仍缓存——审计点名层未动 |
| F8-06 | 闭合 | 链缺失才 checkForUpdates=true 受控刷新(3s 进程节流)+全量重解析免疫索引位移,双接线;测试只锁行为不锁刷新本身(判别力局限如实记录) |

## 遗留清单(本块)

1. F8-04(彩色索引 O(n²)/无预算/to_vec)按指示不修(50 分卫生项)。
2. F8-05 残留三层:HasCharacter COM 失败按不含(→"?" 永久缓存)、Failed 重试无节流(系统性 DWrite 故障期每帧 COM 风暴)、连字路径失败缓存为 "?" 不自愈。
3. `MapCharacters`/`IDWriteFontFallback` 最优回退路线需 windows crate `implement` feature(已申报,超本块范围)。
4. F8-01 系统回退取集合序首个含字家族(非优先级最优,观感级)。
5. F8-06 测试名实不完全符(triggers_refresh 未被真正锁定);刷新 COM 失败后 3s 不重试。
