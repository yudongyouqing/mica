# ADR: VT 引擎演进评估（`alacritty_terminal` vs `libghostty-vt` vs 自研 VT Grid）

- **关联 Issue**: [#188](https://github.com/yudongyouqing/mica/issues/188)
- **日期**: 2026-12-06
- **状态**: **Accepted — 短期保留 `alacritty_terminal` 并固化解耦边界；中期按触发条件接入 `libghostty-vt` v1.0；否决自研 VT 引擎**

---

## 1. 背景与评估目标

Mica 当前使用 `alacritty_terminal` 作为终端状态机与滚动网格后端，并通过 `crates/mica-core/src/protocol/sidecar.rs` 补齐 `DECSET 2026`（同步输出）、`OSC 133`（Shell Integration）和 `OSC 7`（工作目录上报）等现代协议。

随着 Mica 向 **Windows 原生高性能终端复用器（Multiplexer）+ AI Agent 工作台**演进，需要基于真实硬件基准与源码耦合审计，回答三个工程问题：
1. 当前 `alacritty_terminal` + `SidecarParser` 的真实吞吐、Reflow 延迟与多会话内存上限在哪里？
2. `libghostty-vt`（已发布 v1.0 稳定 C ABI）与自研 Rust VT Grid 的收益、接入成本与长期维护风险如何？
3. 应该立刻迁移、分阶段迁移，还是维持现状？

---

## 2. 实测基线数据（Release 模式）

通过新增的可复现基准 `cargo test --release -p mica-core bench_vt_engine_profile -- --ignored --nocapture` 与 `sidecar_throughput_budget` 实测结果如下：

### 2.1 内存占用剖面

| 指标 | 实测值 | 说明 |
|---|---:|---|
| `size_of::<alacritty_terminal::term::cell::Cell>()` | **24 B** | 含 `char`、`Color`×2、`Flags`、`Option<Arc<CellExtra>>` |
| `size_of::<mica_core::surface::Surface>()` | **2,840 B** | 栈结构体固定开销 |
| 单会话满载滚动历史（10,000 行 × 120 列） | **27.47 MiB** | 纯网格数组理论下界（不含零宽/超链接 `CellExtra`） |
| 100 活跃/满载会话总网格内存 | **2,746.6 MiB (~2.68 GiB)** | 作为重度复用器时的主要内存天花板 |

### 2.2 VT 解析吞吐与 Sidecar 开销（120×40 视口，8 KB 分块）

| 工作负载 | 数据规模 | 耗时 | 实测吞吐 | 单帧延迟 |
|---|---:|---:|---:|---:|
| `plain_ascii`（纯 ASCII 日志流） | 16 MiB | 134.04 ms | **119.4 MB/s** | — |
| `sgr_dense`（24-bit TrueColor + SGR 密集日志） | 8 MiB | 59.02 ms | **135.5 MB/s** | — |
| `decset2026_tui_1000f`（1,000 帧同步 TUI 刷新） | 3.41 MB | 19.43 ms | **167.1 MB/s** | **19.4 µs/帧** |
| `cjk_utf8`（中文 UTF-8 宽字符日志流） | 8 MiB | 57.92 ms | **138.1 MB/s** | — |
| `sidecar_throughput_budget`（Sidecar 额外开销） | 混合流 | 80.30 vs 77.85 ms | **+3.1%** | 满足 `< 5%` 预算 |

### 2.3 Resize / Reflow 延迟（满载 10,000 行折行历史）

| 操作 | 历史行数 | 耗时 | 相对 120Hz（8.33 ms）帧预算 |
|---|---:|---:|---|
| 缩窄重排（`120×40 → 80×40`） | 10,000 行 | **8.21 ms** | 单 pane 即占满整帧；4 分屏同步 resize 达 **~32.8 ms** |
| 展宽重排（`80×40 → 120×40`） | 10,000 行 | **4.48 ms** | 约半帧 |

---

## 3. 代码库耦合面审计

经全仓库 `alacritty_terminal` 引用审计，当前耦合边界**异常清晰**：

| Crate | 直接引用文件数 | 实际依赖内容 | 隔离难度 |
|---|---:|---|---|
| `mica-app` | **0 个文件** | 完全通过 `mica_core::surface` 间接调用 | **已 100% 隔离** |
| `mica-core` | **5 个文件 + `build.rs`** | `surface.rs`（核心包装）、`protocol/sidecar.rs`（仅 `vte::Parser/Perform`）、`config/{palette,settings,theme}.rs` & `build.rs`（仅 3 字节 `Rgb` 类型） | **低**（替换自有 `Rgb` 后仅剩 `surface.rs`） |
| `mica-render` | **3 个文件** | `color.rs`（`Color/NamedColor/Rgb`）、`font/mod.rs`（`Flags`）、`frame.rs`（`Grid<Cell>/Cell/Flags/Point/SelectionRange`） | **中**（引入只读行视图 trait `GridView` 即可完全解耦） |

---

## 4. 三方案横向对比

| 维度 | 方案 A：维持 `alacritty_terminal` + 补齐协议 | 方案 B：迁移至 `libghostty-vt` v1.0（C ABI） | 方案 C：自研 Rust VT + Grid |
|---|---|---|---|
| **解析吞吐** | 119–167 MB/s（已远超 Windows ConPTY 实际管道吞吐） | 更高（Zig SIMD UTF-8 / VT 状态机） | 需大量手工 SIMD 优化才能追平 |
| **单元格内存密度** | 24 B/cell（100 满载会话 ~2.68 GiB） | **~8 B/cell + Page Pool**（预计降 **~3×**） | 可控（8–12 B/cell） |
| **Resize Reflow 延迟** | 8.21 ms / 10k 行（4 分屏易掉帧） | 分页结构 + 增量重排，表现更优 | 需完整实现复杂软折行状态机 |
| **现代协议完整性** | 缺 Kitty Graphics / Sixel / 原生 OSC 133 & 2026（靠 Sidecar 补丁） | **原生支持 Kitty Graphics、DECSET 2026、OSC 133、Kitty Keyboard、Unicode Grapheme**；无内置 Sixel | 全部从零编写与回归维护 |
| **构建与 CI 复杂度** | **零额外工具链**（纯 Cargo，Windows + macOS CI < 6 分钟） | 官方已发布 Windows x64/arm64 预编译 `ghostty-vt.dll` / `.lib` / 静态库（无需 CI 安装 Zig），但需引入 FFI 绑定、许可证与 MSI 打包校验 | 纯 Cargo，无外部工具链 |
| **线程安全与 Rust 生态** | 原生 Rust 安全边界，无 `unsafe` FFI | C Handle 为 `!Send + !Sync`；`mica-app` 当前 `Surface` 全在单 UI 线程消费，模型兼容，但测试与后台工具链需谨慎封装 | 原生 Rust |
| **工程成本与风险** | **极低** | **中等**（约 2–3 周：FFI 适配 + 行渲染桥接 + 全量 `surface.rs` / `stream_invariance` 回归） | **极高**（数月 vttest / TUI / 边缘序列踩坑） |

---

## 5. 架构决策与分阶段路线图

### 结论
1. **否决方案 C（自研 VT 引擎）**：`libghostty-vt` 已达到 v1.0 稳定 C ABI 且被 JetBrains、Neovim、Turborepo 等在生产环境验证，重复造轮子的 ROI 为负。
2. **短期保留 `alacritty_terminal`**：实测 `Surface::feed` 吞吐已达 **119–167 MB/s**、同步 TUI 仅 **19.4 µs/帧**、Sidecar 仅 **+3.1%**；当前系统瓶颈不在 VT 解析器，贸然切换会引入不必要的 FFI 复杂度。
3. **采用两阶段演进路径（为 `libghostty-vt` 预留干净插槽）**：
   - **Phase 1（低风险前置解耦，按需随功能推进）**：
     - 将 `mica_core::config` 与 `mica_render::color` 中的 `alacritty_terminal::vte::ansi::Rgb` 替换为 Mica 自有 `#[derive(Copy, Clone, Eq, PartialEq)] pub struct Rgb { pub r: u8, pub g: u8, pub b: u8 }`，消除 `config` 与 `build.rs` 对 `alacritty_terminal` 的编译期依赖。
     - 在 `mica_core::surface` 暴露引擎无关的只读行遍历视图（`RowSlice` / `CellView`），让 `mica-render/src/frame.rs` 不再直接索引 `alacritty_terminal::grid::Grid<Cell>`。
   - **Phase 2（触发式接入 `libghostty-vt` v1.0）**：当以下任一条件成立时，启动 `VtBackend` 切换（优先使用官方预编译 `ghostty-vt` Windows 产物，不要求本地/CI 安装 Zig）：
     - **触发条件 1**：开始实现 [#198（Kitty Graphics / Sixel 终端内嵌图片协议）](https://github.com/yudongyouqing/mica/issues/198)，需要原生图像存储、placement 与缩放协议支持；
     - **触发条件 2**：多工作区/持久后台会话（[#190](https://github.com/yudongyouqing/mica/issues/190)、[#192](https://github.com/yudongyouqing/mica/issues/192)）常态化运行 > 30 个长历史会话，使 `27.47 MiB/会话` 成为用户可感知的内存瓶颈；
     - **触发条件 3**：高分屏多 pane 拖拽缩放时 `8.21 ms × N` 的 Reflow 掉帧成为体验瓶颈。

---

## 6. 复现命令

```powershell
# VT 引擎全负载基线剖面（内存 / 吞吐 / Reflow）
cargo test --release -p mica-core bench_vt_engine_profile -- --ignored --nocapture

# Sidecar 协议分流相对开销预算检查（< 5%）
cargo test --release -p mica-core sidecar_throughput_budget -- --ignored --nocapture
```
