# mica-render 系统字体回退正解落地日志(L10 迁移:leftover_render.md L10 前提解除)

- 任务:配置链全 miss 的系统级字形回退,从"系统集合逐家族 HasCharacter 扫描取
  名字序首个"迁移为 **DirectWrite 官方回退链 `IDWriteFontFallback::MapCharacters`**
  (DWrite 内部按脚本回退优先表);扫描路径保留为实现兜底。
- 分支:`fix/audit-2026-12`;日期:2026-12-28。
- 改动文件:`crates/mica-render/Cargo.toml`、
  `crates/mica-render/src/font/dwrite.rs`(+ 内嵌测试);`Cargo.lock` 由 cargo
  随依赖声明自行更新(+1 行:mica-render 增 windows-core 直接依赖)。
  未执行 git commit/add。
- 未触碰:`font/frame.rs`(用户 WIP)、`font/atlas.rs`、`font/sprite.rs`、
  `font/router.rs`、pipeline.rs、background.rs;工作树中 mica-app/mica-mux 的
  改动系并行用户 WIP/其他收口代理,与本修复无关。

---

## API 表面修正(如实记录,三处与任务预案不同)

1. **`implement` feature 不存在于 windows 0.62**:windows-core 0.62 起把
   `windows-implement`(0.60.2)列为**非可选依赖**并无条件 `pub use windows_
   implement::implement`(windows-core-0.62.2/src/lib.rs:58、Cargo.toml:44)——
   windows-0.62.2 的 `[features]` 段(仅 Windows API 家族名 + default)没有
   `implement`,**声明它反而编译报错**。正解路径零 feature 声明即可用宏。
   Cargo.toml 实际改动:
   - `Win32_Globalization`:供 `GetUserDefaultLocaleName`(分析源 locale 取
     用户默认区域,失败退 en-US;CJK 简繁变体随系统区域正确选择);
   - `windows-core = { workspace = true }` 直接依赖:`implement` 宏展开的代码
     按 extern crate 路径引用 `windows_core::`,消费 crate 须可见(mica-mux
     同款先例);否则 E0433 "cannot find windows_core in the list of imported
     crates"。
2. **`IDWriteFactory2::GetFontFallback` 不存在**:该方法属
   `IDWriteTextFormat1`/`IDWriteTextLayout2`(text format/layout 关联的回退
   对象);工厂层的系统回退唯一入口是 **`IDWriteFactory2::GetSystemFontFallback()`**
   (Win 8.1+,即任务所指"工厂 AsInterface 后取系统回退链"的真实 API 名)。
3. **`IDWriteFactory3::CreateFontFallback` 不存在**:绑定里的 `CreateFontFallback`
   属 `IDWriteFontFallbackBuilder`(自建**空**映射链的构建器,非系统回退);
   IDWriteFactory3 的方法表(GlyphRunAnalysis1/FontFaceReference/FontSet 等)
   无此方法。因此"Factory3 兜底"无从谈起,实现为单一正解入口
   `GetSystemFontFallback` + 缺失时整体退回既有扫描(任务允许的降级分支)。

## 实现(dwrite.rs)

1. **`FallbackTextSource`**(`#[windows::core::implement(IDWriteTextAnalysisSource)]`):
   最小 COM 分析源——文本 = 待查码位的 UTF-16 编码(BMP 1 元/增补区 2 元),
   locale = 进程级 `OnceLock` 缓存的用户默认区域(UTF-16 null 终止,取不到退
   "en-US"),数字替换恒 `write(None)`,reading direction 恒 LTR;`GetTextAt
   Position`/`GetTextBeforePosition` 全按 MSDN 语义(越界 NULL/0)。每码位查询
   构造一次(冷路径小分配,结果入缓存后不再发生)。
2. **回退链对象**:`factory.cast::<IDWriteFactory2>()` → `GetSystemFontFallback()`
   → `font_fallback: Option<IDWriteFontFallback>`(构造期取一次;None = 接口
   缺失/COM 失败,整体退回扫描路径)。
3. **`map_characters_fallback(ch) -> Option<FallbackOutcome>`**(首选路径):
   - `None` = 回退链对象缺失 → 调用方走既有扫描;
   - `MapCharacters` 本体 Err → `Unknown`(不落任何缓存,L9 纪律);
   - mappedLength=0 / 无映射字体 → `Absent` → 交回扫描定夺;
   - 映射字体 → `GetFontFamily` → `fallback_family_name`(GetFamilyNames,
     en-US 优先缺省取 0)→ **按显示名去重挂既有 `fallback_pool`**(同家族
     连发/多脚本混排不重复建四态面;新家族走与扫描同款 `family_faces_from`,
     解析失败按 Unknown)→ **字形验证**:`glyph_index_for(plain_face, ch)`
     的 .notdef(0) 视为未命中 → `Absent`;非 0 → `Found(pool idx)`;
     glyph index COM 失败 → `Unknown`。
   - **字形验证为何必须**:系统回退对未分配码位(U+0378 等)常映射到"默认
     字体"而非返回空——不验证会把"确定无字"永久缓存成 Found(域内字体),
     破坏既有 `Absent` 负缓存语义与可见 "?" 兜底契约。
4. **`resolve_system_fallback`**:码位缓存命中(不变)→ **首选 MapCharacters**
   (Found 按码位入 `fallback_map`、Unknown 直返不缓存、Absent/对象缺失落回)
   → 既有池探 + `scan_system_collection` 兜底(逻辑零改动;L10 原"名字排序"
   观感限制的注释改为"降级场景已如实收窄")。
5. **纪律保持**:三态(FallbackOutcome)、COM 失败 = Unknown 不落负缓存、
   500ms raster TTL、failed_retry/字符缓存/ascii 快表全部不变;MapCharacters
   结果复用 `fallback_map`(64 KiB/2048 条,计入共享 character_budget),
   每码位至多查询一次,零每帧重复查询。

## 测试(3 新增,均在 `#[cfg(test)] mod tests`)

- `cjk_fallback_maps_via_directwrite_font_fallback`:配置链 miss 的 '中' 经
  MapCharacters 得非空非 "?" 字形、池恰 1 条且名字**非 "system#" 占位**
  (正解路径已生效的直接证据)、`fallback_map` 缓存池下标、重复路由同值
  (缓存契约)。本机探针:`MapCharacters('中') -> "Microsoft YaHei UI"`
  (zh-CN 系统,WT 同款;名字序扫描会取任意字母序靠前的含 CJK 装饰字体)。
- `scan_path_still_serves_when_font_fallback_object_is_absent`:
  `font_fallback = None` 注入后链外文字 'ا' 照常有字形(带 "system#" 占位名
  = 扫描路径确实兜住)、未分配码位 U+0378 照常可见 "?" + `fallback_map`
  确定性负缓存——工厂拿不到回退对象时扫描不回归。
- `fallback_text_source_reports_char_utf16_and_locale`:分析源行为级(经生成
  COM 接口):'中' 单 u16、'𝕏' 代理对双 u16、At/Before 越界 NULL/0、locale
  非空且 null 终止、数字替换 None、reading direction LTR。
- 既有 L9/F8 系列(`has_character_com_failure_is_unknown_not_missing`、
  `chain_probe_failure_keeps_retry_window_even_when_scan_is_definitive`、
  `unassigned_codepoint_routes_to_visible_cached_replacement` 等)零修改全绿:
  字形验证设计保住了"未分配码位 = 确定 Absent → 负缓存"的旧契约。

## 门禁(本机实跑,2026-12-28)

| 门禁 | 结果 |
|---|---|
| 逐文件 rustfmt(`cargo fmt -p mica-render -- --check`)| ✅ 干净 |
| `cargo clippy -p mica-render --all-targets -- -D warnings` | ✅ exit 0,零告警 |
| `cargo test -p mica-render` | ✅ 3/3 次全绿:**150 passed / 0 failed / 6 ignored**(基线 147 + 新增 3)+ 集成 3 passed + doc-tests 0 |

## 汇总

| 项 | 结论 | 一句话 |
|---|---|---|
| L10 正解 | 闭合 | MapCharacters 官方回退链为首选取代"名字序扫描";扫描保留为对象缺失/映射未命中的兜底;未分配码位经字形验证维持确定 Absent 契约 |
| API 修正 | 如实 | implement 非真 feature(0.62 无条件重导出);工厂层正解 = Factory2::GetSystemFontFallback(GetFontFallback 属 TextFormat1、CreateFontFallback 属 FallbackBuilder) |
| 性能 | 保持 | 每码位一次 MapCharacters,fallback_map 缓存;家族按显示名去重挂池;零每帧重复 COM 查询 |
