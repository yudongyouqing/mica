# F8 字体与图集 修复日志(分块 F8,分支 fix/audit-2026-12)

修复日期:2026-12-28。
范围:仅 `crates/mica-render/src/font/**`(atlas.rs / dwrite.rs / sprite.rs)。
F8-04(50 分)按指示不修。pipeline.rs 与 frame.rs 未触碰(frame.rs 为用户 WIP)。

质量门:逐文件 `rustfmt --edition 2024` ✓ → `cargo clippy -p mica-render --all-targets -- -D warnings` ✓ → `cargo test -p mica-render` ✓(134 lib + 3 集成,0 failed;font 子集 56/56)。

---

## F8-01(100)系统级字形回退 — 已修

**文件**:`dwrite.rs`

- 配置链 `family_for` 全 miss 后,新增系统字体集合回退:`resolve_system_fallback` 先查
  池/负结果缓存,未命中才 `scan_system_collection` 全序枚举系统集合(`GetFontFamilyCount`
  → 逐家族 `GetFirstMatchingFont(NORMAL)` → `HasCharacter`),第一个含字家族经
  `family_faces_from` 解析四态面挂进 `fallback_pool`(Arc 保持地址稳定);结果(含负结果)
  以 `BoundedCache<char, Option<u16>>`(character_budget)按码位缓存,同脚本连发先查池免整扫。
- `rasterize` 改三态 `RasterOutcome`(Glyph/Missing/Failed):系统集合也无该字形才是
  Missing → route 落**可见 "?"(replacement)并缓存**,不再不可见空白;阿拉伯/希伯来/泰/
  谚文/天城文在 Consolas 单链下实测回退命中(Arial/Leelawadee UI/Nirmala UI/Malgun Gothic)。
- 采用审计给的最小替代路径(系统集合枚举 + 缓存),未引入 `IDWriteFontFallback::
  MapCharacters`——后者需实现 `IDWriteTextAnalysisSource` COM 接口(windows crate 需
  `implement` feature,超出本块只许改 font/** 的硬约束),枚举方案无新依赖。

**测试**:`out_of_chain_scripts_fall_back_to_system_fonts`、
`unassigned_codepoint_routes_to_visible_cached_replacement`(负路径:未分配码位 U+0378
→ 可见 "?" 缓存,图集 revision/version/exhausted 全不动)。

## F8-02(100)sprite covers/draw 一致性 — 已修

**文件**:`sprite.rs`

- `covers()` 的 `0x2500..=0x257F` 全段收窄为 `0x2500..=0x254B | 0x2550..=0x257F`,
  U+254C..254F(单双虚线制表符)移出——`draw_box` 对这四码位无任何臂,原为
  "covers 说有、draw 画不出"的回落死洞,链内字体时与字体墨迹混排出接缝。
- 模块头注释补充收窄依据。

**测试**:`covers_matches_draw_hit_set_across_bmp`(0..0x11000 全码位遍历断言
`covers(cp) == draw(cp).is_some()`,并显式锁 254C..254F 移出)。

## F8-03(75)重建风暴:单字形超限 ≠ 图集耗尽 — 已修

**文件**:`dwrite.rs` + `atlas.rs`

- `replacement()` 重写:不再构造 `u32::MAX` "不可能位图"调 `atlas.insert()`(必然失败
  → `mark_exhausted`),改为直接引用构造期 `seed_fallback` 钉死的 3×5 可见 "?" 矩形
  (`fallback_rect()`),零插入、零 revision/version 变化,UV 代内稳定可安全缓存。
- `atlas.rs` 语义拆分:新增 `mono_oversized` / `color_oversized` 几何判定(与 alloc
  的 padding 判定一致、彩色宽度上限 512..8192 同 `alloc_color_rect`);`insert` /
  `insert_coverage` / `insert_color` 失败时,几何超限/非法位图只落可见 fallback **不置
  exhausted**,仅真实配额/索引/平面尺寸失败才 `mark_exhausted`(交 frame 边界按
  fingerprint 重建回收,recovery_key 机制原样保留)。
- 连字路径 `rasterize_ligature` 的 COM 失败兜底由 blank 改为可见 "?"(blank 仅留空墨
  字形);COLR 层数/画布/`insert_color` 超限的 `replacement()` 兜底同步受益于不再毒化图集。

**测试**:`replacement_is_stable_and_never_poisons_the_atlas`(dwrite,直接锁 replacement
稳定且不动图集)、`oversized_glyph_does_not_mark_generation_exhausted`(atlas,mono/彩色
几何超限均不 exhausted、`prepare_frame` 不全代重置、图集仍可用)、
`glyph_wider_than_atlas_has_visible_fallback` 断言翻转(!exhausted,旧行为曾被该测试锁死)。

## F8-05(75)瞬时 COM 失败不再永久缓存 blank — 已修

**文件**:`dwrite.rs`

- 光栅化链全部失败点重新分类:候选样式面/plain 的 `GetGlyphIndices` 区分 `.notdef`
  (Ok(0) → 继续候选/`Missing`)与 COM 失败(`Err` → 记 `com_failed`);COLR 路径
  `TranslateColorGlyphRun` 报错保持为"非彩色字形"正常信号(`Ok(None)` 回灰度),枚举/
  逐层分析/纹理提取中途的 COM 错误归 `Failed`;灰度路径 `CreateGlyphRunAnalysis` /
  `GetAlphaTextureBounds` / `CreateAlphaTexture` 失败均归 `Failed`。
- `route` 对 `Failed` **不入缓存**(字符缓存与 ascii 直映快表都不入,直接 return)——
  下次查询重试,自愈窗口打开;本帧以可见 "?" 兜底不吞字。
- 新增 `log_raster_failure`(5s 节流,与图集限额日志同款窗口)至少告警一次。
- 测试注入点 `#[cfg(test)] test_fail_next_rasterize` 提供确定性 COM 失败注入。

**测试**:`transient_raster_failure_is_not_cached`(失败帧可见兜底、缓存与快表均为空、
重试自愈后正常缓存同值)。

## F8-06(75)系统字体集合受控刷新 — 已修

**文件**:`dwrite.rs`

- 新增 `resolve_family_indexes`(按名解析,命中/缺失分开)+ `refresh_collection_if_missed`
  (进程级 `AtomicU64` 节流,最小间隔 3000ms):首遍仍用 `checkForUpdates=false` 快照集合
  (启动/新建标签零重扫);**仅当配置链存在缺失家族**时以 `checkForUpdates=true` 做一次
  受控增量刷新并按新集合**全量重解析**(刷新后家族索引可能位移)。`new_internal` 与
  `measure_metrics` 同款接入(mux 桥接/热重载均受益)。
- "装完字体立刻启用"不再需要重启进程;刷新仍找不到时打日志点明缺失家族。

**测试**:`missing_family_triggers_collection_refresh_and_partial_resolution`(链含虚构
家族 → router 构建成功、已装家族全解析、缺失家族跳过)。

---

## 遗留说明

- F8-04(彩色索引 O(n²)/无预算)按要求未修(50 分,卫生项)。
- `MapCharacters`/`IDWriteFontFallback` 路线留待后续:需要 `windows` crate 的
  `implement` feature(Cargo.toml 变更,超出本块允许范围)。
- F8-03 的真实配额耗尽 → fingerprint 变化帧全代重建通道**有意保留**(审计确认
  recovery_key 防同 fp 风暴机制完好,重建是代内 append-only 的唯一回收手段)。
- 修复期间 `crates/mica-core/src/surface.rs` 出现过他人并发 WIP 的瞬时语法错误导致
  依赖构建失败,等待其收敛后门禁全绿;本块改动与其无关。
