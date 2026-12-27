# F8 字体与图集 阶段一发现 独立交叉核验报告

核验基线：dev @ 4076bd6（以当前工作树为准）。
核验日期：2026-12-27。
核验方法：对 `audit_reports/f8.md` 的 6 条 Required 发现逐条以"待证伪假设"处理，亲自 Read 全部被引代码段（atlas.rs / dwrite.rs / sprite.rs / router.rs / mod.rs 全文，pipeline.rs / frame.rs / render.rs / tabs.rs / config.rs / mica-core config defaults 触发链），并以 repo 级 Grep 反查"是否存在阶段一声称缺失的机制"。未采信阶段一任何结论。

---

## F8-01｜100｜实锤可达必现：全链 miss 字符渲染为不可见空白，仓库内确无任何系统级字形回退

**结论：成立，得 100。** 机制逐行确认，触发输入（链外文字）在日常使用中常见，必现。

核验证据：
1. `crates/mica-render/src/font/dwrite.rs:466-468` — `family_for` 仅遍历 `self.families`（配置家族链），无任何系统集合二级探测。
2. `dwrite.rs:475` — `rasterize` 开头 `let family = self.family_for(ch)?;`：全链 `HasCharacter` 均 false → `None`，函数直接返回 None。
3. `dwrite.rs:1064` — `route` 中 `self.rasterize(ch, style).unwrap_or_else(blank_glyph)`；`dwrite.rs:1085` — blank 以与正常字形完全相同的 `cache.insert(key, info, 512)` 成本写入。之后同 (char, style) 恒命中空白（BoundedCache 的 CLOCK 逐出理论上有轮转可能，但重路由必然再次产出同一空白，无任何自愈路径，实质成立）。
4. **反查确认"系统回退不存在"**：repo 级 Grep `MapCharacters|IDWriteFontFallback|FontFallback` 在全部源码零命中（仅出现在 audit_reports/f8.md 自身）。`GetSystemFontCollection` 仅两处（dwrite.rs:162 / 278），均用于构造期家族解析，从不做字符级回退。
5. 默认链核实：`crates/mica-core/config/defaults:10-17`（build.rs 生成 `DEFAULT_FAMILIES`）= JetBrains Mono / Sarasa Mono SC / Cascadia Mono / Microsoft YaHei / JetBrainsMono NF / JetBrainsMono Nerd Font / Segoe UI Emoji / Segoe Fluent Icons，共 8 家族（settings.rs:1146 测试断言 len==8 佐证）。其中不含阿拉伯文/希伯来文/泰文/谚文/天城文等脚本（Segoe Fluent Icons 为符号字体），原生 Windows（无 Sarasa/JetBrains）输出这些文字 → 必现空白。
6. 无可见占位：`cached_face_with_glyph`（dwrite.rs:147-150）对 glyph==0（.notdef）返回 None，永不上屏 tofu；blank_glyph uv/size 全零；全链路无日志（唯一日志在图集限额路径，atlas.rs:641-647）。
7. `mod.rs:5` 文档自认"全链 miss 都路由到空白 GlyphInfo"——是**文档化的行为**，但与终端生态预期（WT 用 `IDWriteFontFallback::MapCharacters` 系统全集回退）不符，用户可见后果为"文本复制有内容、屏幕无字"。
8. 测试覆盖：`rasterize_yields_inked_glyphs`（dwrite.rs:1425-1441）只测链内字符（A/a/0/中），链外字符行为无任何测试锁。

评分理由：输入可达（任意链外文字）、结果必现且不可自愈，属"实锤可达必现"。

---

## F8-02｜100｜实锤可达必现：covers() 含 U+254C..254F，draw_box 无对应臂，违反注释声明的严格一致不变量

**结论：成立，得 100。** 码位级逐段枚举确认，仅输入 4 个码位之一即复现。

核验证据：
1. `crates/mica-render/src/font/sprite.rs:17-40` — `covers` 含 `0x2500..=0x257F` 全段（120 个码位全部 true）。
2. `sprite.rs:51` — `draw` 首臂 `0x2500..=0x257F => draw_box(...)`；`draw_box`（sprite.rs:287-438）对 0x2500..=0x257F 的实际臂覆盖：`0x2500..=0x2503 | 0x250C..=0x254B`（LINES_TAB，68 项最大 `0x254baa`=0x254B）、`0x2504|0x2505|0x2508|0x2509`、`0x2506|0x2507|0x250A|0x250B`、`0x2550|0x2551`、`0x2552..=0x256C`、`0x256D..=0x257F`。**U+254C/254D/254E/254F 四个码位无任何臂命中** → `_ => return false` → `draw` 返回 None。
3. 其余子集逐一枚举复核为严格一致：blocks 2580-259F 32/32（含 2599/259B/259C/259F 三象限臂）、braille 2800-28FF 全段恒 true、geometric covers 列 15 项 == draw_geometric 命中 15 项、powerline covers E0B0..=E0BB ⊆ draw 臂 E0B0..=E0D7（draw_powerline 对 E0BC..E0D7 返回 false，但 covers 不含它们）。**0x2500..=0x257F 内 "covers=true / draw=None" 恰为 254C..254F 四个码位**——阶段一枚举结论准确。
4. 消费点确认：`dwrite.rs:1036-1046` — `route` 先以 `covers` 过守卫再调 `sprite::draw`，None → 落 `rasterize` 字体路径；`dwrite.rs:840` — `shape_run_cached` 对含 254C 的字符段拒绝整段 shaping（行为分支与实际绘制来源脱节）。
5. 注释契约确认：`sprite.rs:11-16` 明言子集"与 draw() 的命中集严格一致,防止 covers 说有、draw 画不出"的回落死洞——254C..254F 正是该死洞。
6. 测试覆盖：sprite.rs 现有 7 个测试均无 covers/draw 全码位一致性锁（repo Grep `covers(...) == ` / `0x11000` 零命中），阶段一建议的"全码位遍历断言"确实缺失。
7. 后果分级说明：链内字体（Cascadia Mono 含 254C..254F）时表现为同一条边框线 sprite 几何与字体墨迹混排——正是 sprite 要消灭的接缝错位；若链内无字形则叠加 F8-01 直接空白。触发输入（╌╍╎╏ 虚线制表符）在部分 TUI/vim 主题中真实使用。

评分理由：缺陷为代码常量级事实、无前置条件、给定输入必现；影响面限于 4 个码位（已在报告中注明量级），但按"实锤可达必现"标准评 100。

---

## F8-03｜75｜特定条件可触发：replacement() 确将整图集置 exhausted，fp 变化帧全量重建的放大链完整成立；两条触发路径均需特定使用条件

**结论：机制 100% 成立（语义混淆为代码常量级事实），两条触发路径均属"特定条件可触发"，综合得 75。**

根因核验（全部逐行确认）：
1. `dwrite.rs:389-402` — `replacement()` 构造 `width/height = u32::MAX, pixels: []` 的 GlyphBitmap 调 `atlas.insert()`。
2. `atlas.rs:601-607` — `insert` → `try_insert` → `try_insert_with_hash`（988-991）：`color_byte_len` 对 u32::MAX²×4 checked_mul 溢出返回 None（即便不溢出，992 行 `w.checked_add(1)` 也必败）→ `insert` 对任何失败调用 `mark_exhausted`（634-650，置 `self.exhausted = true`）并返回 `fallback_rect()`（预置 3×5 可见 "?"）。
3. `atlas.rs:548-600 prepare_frame` — 558 行守卫：`!exhausted || (recovery_key == Some(fp) && !quota_recovered)` 则不动；`exhausted && recovery_key != fp` → 整页重置：mono 截回 initial、彩色平面全清、`version += 1`（586 行）、`exhausted = false`、`recovery_key = Some(fp)`（595 行）。
4. `dwrite.rs:406-416 sync_generation` — version 变化清空 `ascii_cache`、`cache`、4 个 `run_caches`（≤8192 项 + 全部连字缓存），可见字形全部重光栅化（每字形一次 `CreateGlyphRunAnalysis` COM 往返）。
5. app 侧 `render.rs:548-573` — `needs_resource_recovery()`（=exhausted）为真才计算 `resource_fingerprint`（frame.rs:25-43，逐格哈希可见区 chars+bold/italic/wide flags，含 display_offset——滚动即变）；`prepare_frame` 后 version 变化置 `force_full` 全网格重建。
6. pipeline 侧 `pipeline.rs:538-545 / 1541-1543` — `e.generation == atlas.version()` 失败 → `same_size=false` → 新建 GPU 纹理；旧纹素拷贝条件（580-584/1607-1611）同样要求 generation 相等 → **整面上传**（mono 至 4MiB、彩色至 ~16MiB）。
7. 防风暴边界核实（对阶段一结论的有利修正）：`recovery_key == Some(fp)` 保证"同一 fingerprint 不重复重建"（测试 `static_oversized_panes_cannot_trigger_each_others_rebuilds` atlas.rs:1203-1223、`generations_preserve_uv_until_boundary_and_recover_without_storm` 1242-1272 锁定）——风暴严格要求"内容持续变化"这一前提，并非无条件每帧。

触发路径 (a) COLR 超限（dwrite.rs:743-749 层数≥64 / 层累计 coverage>512×512；771-774 union 超限；809-815 `insert_color` 失败）：
- `tabs.rs:25-27` `scaled_pt` clamp 6..72pt 确认；72pt 时 em=96dip，单层 ink 边界 ~em 量级（19k px 级），层累计 262144px 对多层 emoji（Segoe UI Emoji 旗帜/组合类可达数十层）**数值上可达**，但具体层数/每层面积依赖字体数据，无法静态证明某个具体 emoji 必然超限——阶段一"约 14 层即触发"是按每层满格边界的乐观估计，实测阈值会更高。
- 额外发现（核验中确认、阶段一未单列）：`insert_color` 配额路径在 72pt 下更容易到达——彩色平面与 mono 共享 16MiB pane 预算，72pt 单枚 emoji 位图 ~77KB，约 200-300 枚互异大号 emoji 即耗尽 → `insert_color` 返回 None → `replacement()` → 同一风暴。这使 (a) 在"大字号 + emoji 密集"下是真实可复现场景，但仍属特定条件。

触发路径 (b) mono 配额耗尽（周期性重建）：
- mono 平面上限核实：`max_height = max_dimension.min(8192)`（atlas.rs:549，max_dimension 来自 `gpu.renderer.max_atlas_dimension()` = `max_texture_dimension_2d`，通常 8192；测试 `atlas_default_stops_at_device_safe_budget` atlas.rs:1315-1328 锁 ≤4MiB）→ 512×8192 = 4MiB。
- 代内 append-only 无逐出确认（`alloc_rect` 只追加、无任何回收），重建是唯一回收手段。
- 耗尽所需互异字形数：12pt/100% DPI 约 21k（≈整块 CJK 统一表意文字区），150% DPI 约 6k（日常重度中文长会话可及）→ 耗尽后每次 fingerprint 变化帧做一次全量重建 + 整面上传，连续滚动呈周期性卡顿。结构成立，触发需"海量互异 CJK"这一特定使用强度。

行为锁定测试核实：`glyph_wider_than_atlas_has_visible_fallback`（atlas.rs:1426-1432）确实断言超限 insert 返回 fallback 且 `exhausted()` 为真——阶段一"该行为被测试锁死"属实。

评分理由：单字形失败 → 全图集 exhausted 的语义混淆无条件成立（代码事实），但两类用户可见风暴都需要特定条件（72pt 大字号 emoji / 高强度 CJK 滚动），按"特定条件可触发"评 75。

---

## F8-04｜50｜理论风险/卫生项：彩色索引无预算无 O(1) 的代码级不对称完全属实，但现实规模下用户可感知影响有限

**结论：代码事实全部成立；实际触发影响评为理论风险，得 50。**

核验证据：
1. `atlas.rs:934-948 try_insert_color_with_hash` — `for entry in &self.color_index` 全表线性扫属实（每条目先比 u64 hash，939 行 hash 相等才 `same_color_bitmap` 全位图切片比对）；945 行 `self.color_index.push(...)` 无任何容量/字节上限属实。
2. `atlas.rs:610-623 insert_color` — 614 行 `pixels.to_vec()` 先做整份 RGBA 拷贝再哈希、去重命中也照拷属实（72pt 单枚 ~76KB）。
3. 不对称对照确认：mono 路径 `reserve_index_entry`（732-794）有界（`index_max_bytes = 2MB`，atlas.rs:322）+ 开放寻址 O(1)（653-676）+ `index_permit` 精确记账；彩色索引三者皆无，也不计入任何 BytePermit。模块声明（atlas.rs:249-251 字段注释"O(1) dedup lookup & insert with exact BytePermit capacity accounting"）仅覆盖 `index` 字段——契约不对称属实，但阶段一把它表述为"模块头声明的契约"略有拔高（原文注释是字段级而非全模块承诺）。
4. **规模上限重估（对阶段一"后果"的修正）**：color_index 条目数被彩色平面几何间接封顶——`data.capacity + color ≤ 16MiB`（pane 预算，atlas.rs:893/911）。且 `insert_color` 每 (char,style) 代内只调用一次（router cache 命中后不再调用），n = 代内互异彩色字形数。现实中 emoji 码位全集 ~5k，10×10 级位图下 n ≤ ~10 万理论上限、典型会话 n ~ 千级：线性扫每插 ~千次 u64 比较（微秒级），to_vec 拷贝为插入期一次性成本。"O(n²) 随会话历史二次增长"数学上成立但常数极小；索引内存现实量级 ~MB 级（阶段一自己也给出"现实 emoji ≥10×10 时 ~1MB 量级"）。
5. 进程记账失真（128MiB PROCESS 预算不含彩色索引元数据）属实，量级轻微。

评分理由：确为真实存在的设计不对称与未闭环项，但在现实输入规模下无用户可感知的性能/内存后果，属卫生项/理论风险，评 50。

---

## F8-05｜75｜特定条件可触发：光栅化链全部 COM 失败点确认汇入"blank 永久缓存"，无重试窗口无日志；触发依赖罕见瞬时故障

**结论：机制成立，得 75。**

核验证据：
1. 全部失败点逐一确认：`cached_face_with_glyph`（dwrite.rs:147-150）`glyph_index_for(...).ok()?`；`CreateGlyphRunAnalysis(...).ok()?`（543）；`GetAlphaTextureBounds(...).ok()?`（551）；`CreateAlphaTexture(...).ok()?`（571）；连字路径同款（625-651，失败返回 blank_glyph）；COLR 路径（701/726/731/754，`.ok()?`）；`HasCharacter` COM 失败按"不含"（dwrite.rs:61-68，`.is_ok_and(|b| b.as_bool())`）。
2. 汇流点确认：`dwrite.rs:1064` `unwrap_or_else(blank_glyph)` + `dwrite.rs:1085` `cache.insert(key, info, 512)`——COM 瞬时失败与"字形确为空白"（`w==0||h==0`，557-558；空白字符 472-474）**共用同一返回值与同一缓存成本**，无从区分。
3. 无重试窗口确认：`cache`/`ascii_cache` 仅在 `sync_generation`（406-416，version 变化即图集代际重置/DPI/热重载）时清空；全文件无 TTL、无失败标记、无负缓存特判、无任何日志（`eprintln!` 仅 358 行连字探测与 atlas.rs 限额两处）。
4. 触发条件评估：DWrite 单字形光栅化的 COM 失败率在常态下极低；可达场景为系统内存压力（E_OUTOFMEMORY）、字体缓存服务重启窗口、字体文件被替换/卸载的时序竞争。属低概率但真实存在、且后果为不可见不可诊断的持久缺字。
5. 评分理由：机制铁实，触发需要罕见外部扰动，"特定条件可触发"评 75。

---

## F8-06｜75｜特定条件可触发：SHARED factory + checkForUpdates=false 的进程级快照语义确认，热重载对运行期新装字体系统性失效

**结论：成立，得 75。**

核验证据：
1. `dwrite.rs:273` — `DWriteCreateFactory::<IDWriteFactory>(DWRITE_FACTORY_TYPE_SHARED)` 确认；SHARED factory 为进程级单例（Windows API 契约）。
2. `dwrite.rs:277-278`（new_internal）与 `dwrite.rs:161-162`（measure_metrics）— `GetSystemFontCollection(&mut collection, false)` 两处均 `checkForUpdates=false`：按 API 契约直接返回 factory 内缓存的集合快照，不做增量检查。
3. `dwrite.rs:289-291` — `FindFamilyName` 不存在即 `continue`（静默跳过）；`dwrite.rs:332-334` — `resolved.is_empty()` → `bail!("no font family resolved from {families:?}")`。
4. 消费方确认：`crates/mica-app/src/app/config.rs:198-207` — 热重载在**旧 router 仍存活时**构建新 router（`routers` 先建齐再在 TABS.with 中替换），故 SHARED factory 单例自启动起持续存活、其集合快照持续陈旧；失败 → `warn_box("重建字体链失败,继续使用当前设置。")` 整体保旧。`tabs.rs:230-250`（reload_dpi）同一模式。新标签/新窗口（tabs.rs:912-927）也走同一缓存集合。
5. 行为推演确认：运行期安装字体 → 热重载 → `FindFamilyName` miss → 静默跳过；若配置**只有**新装家族 → 整个 router 构建 bail → 整次配置回退保旧。直到进程重启（factory 销毁重建）才可见。修复方向（首次全链 miss 用 checkForUpdates=true 重取一次）与 API 契约相容，构造期低频路径代价可接受。
6. 触发条件评估：需要"进程运行期间安装新字体 + 热重载/新建标签"这一使用序列——恰是"装完字体立刻启用"的常见场景，但日常不触发。

评分理由：机制按 API 契约成立、链路完整、用户可感知（需重启才生效），触发依赖特定操作序列，评 75。

---

## 汇总表

| ID | 得分 | 结论 | 关键核验点 |
| --- | --- | --- | --- |
| F8-01 | 100 | 成立：链外字符不可见空白，系统回退确不存在（repo 级反查零命中） | family_for 仅配置链；blank 恒缓存；无 MapCharacters/FontFallback；默认 8 家族不含阿拉伯/希伯来/泰/谚文 |
| F8-02 | 100 | 成立：U+254C..254F covers=true / draw=None，违反严格一致注释契约 | covers 2500..257F 全段；draw_box 无这四码位臂；其余子集严格一致；无一致性测试锁 |
| F8-03 | 75 | 机制实锤（u32::MAX→exhausted→version++→缓存全清→整面上传）；两条风暴路径需特定条件 | prepare_frame/sync_generation/pipeline/render.rs 全链确认；(a) 依赖 72pt+多层 emoji（层面积依赖字体数据，另有 72pt 下 ~200-300 枚 emoji 即耗尽彩色平面的更易达路径）；(b) 依赖高 DPI 下数千~2 万互异 CJK；recovery_key 防同 fp 风暴已确认（对阶段一的有利补充） |
| F8-04 | 50 | 代码不对称属实（线性扫/无预算/to_vec）；现实规模下影响为理论级 | color_index 无 cap 无 permit 确认；但 n 受彩色平面几何与 emoji 码位集封顶，二次项常数极小 |
| F8-05 | 75 | 成立：全部 COM 失败点汇入 blank 恒缓存，无 TTL/无日志/无重试 | 7 处 `?`/ok() 失败点逐一确认；与"合法空白"共用同一缓存路径不可区分；触发需罕见瞬时故障 |
| F8-06 | 75 | 成立：SHARED 单例 + checkForUpdates=false → 运行期新装字体到进程重启前不可见 | factory 单例跨热重载存活（旧 router 先存活后替换）；FindFamilyName miss 静默跳过；空链 bail 整体保旧 |

统计：6 条核验完毕；100 分 2 条；75 分 3 条；50 分 1 条；25/0 分 0 条（**无误报**，阶段一 6 条全部至少部分成立）。**≥75 分条数：5**。

与阶段一的差异说明（不影响成立性）：
1. F8-03：补充确认 `recovery_key` 防同 fingerprint 风暴机制与对应测试——风暴严格限于"内容持续变化"场景；(a) 路径的"~14 层即触发"为满格边界乐观估计，实测阈值更高，但 72pt 下彩色平面配额路径（~200-300 枚互异 emoji）更易到达，整体结论不变。
2. F8-04：`atlas.rs:249-251` 的 O(1)/精确记账声明是 `index` 字段级注释而非全模块契约，表述略拔高；现实 n 受 emoji 码位集封顶，后果降级为卫生项。
3. F8-01：blank 缓存项理论可被 CLOCK 逐出轮转，但重路由必产出同一空白，"永久空白"实质成立。
