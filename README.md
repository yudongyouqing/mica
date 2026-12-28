<div align="center">

![Mica — Windows Native Terminal Emulator](docs/hero-banner.jpg)

# Mica

**Windows 原生终端模拟器，Rust + wgpu (D3D12) + DirectWrite 打造。**

[![CI](https://github.com/yudongyouqing/mica/actions/workflows/ci.yml/badge.svg)](https://github.com/yudongyouqing/mica/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/yudongyouqing/mica?color=81a2be)](https://github.com/yudongyouqing/mica/releases)
[![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-b5bd68)](LICENSE-MIT)
[![Platform](https://img.shields.io/badge/platform-Windows%2011%20%2F%2010-4a9eff)](#安装--install)

[快速安装](#安装--install) · [核心特性](#核心特性) · [键位](#常用快捷键) · [配置](#配置) · [Agent 控制面](#程序化驱动与-agent-控制面) · [架构](#架构--architecture) · [English intro below](#what-is-this)

</div>

> **Mica** `[ˈmaɪkə]` —— 得名于 Windows 11 的招牌材质，窗口原生启用 `DWMWA_SYSTEMBACKDROP_TYPE`。
>
> 受 [Ghostty](https://github.com/ghostty-org/ghostty)「性能 · 功能 · 原生 UI」三支柱与配置哲学启发，与之**无隶属关系**；仅参考行为与协议语义，不复用代码。

---

## 核心特性

- **原生 GPU 管线，零 Electron / XAML 税**：Rust + `wgpu` (Direct3D 12) + DirectWrite 字形光栅化直连 ConPTY；支持行级脏区增量更新、双遍实例发射与 CI 渲染吞吐门禁。
- **Windows 一等公民体验**：原生 Win32 + DWM 暗色 Mica 材质、Per-Monitor DPI v2（100%–200% 物理像素锐利渲染）、系统级中文 IME 候选窗精准跟随光标、单实例复用与崩溃自动落盘。
- **克制且高效的现代标签栏**：
  - **单会话单行**：默认仅显示左对齐目录标题与系统按钮，终端紧贴标题栏（可经 `strip-hide-single-tab = false` 保留常驻双行）；最大化时标题行自动增高 `6dp` 且客户区贴合显示器工作区。
  - **多标签药丸轨道**：共享圆角轨道、活跃描边胶囊、悬停左置关闭钮、无框淡色右锚快捷键提示（`⌃⇧1..9`）、200ms CSS `ease` 入场动画与 120ms 胶囊切换滑移。
  - **顺手的窗口流**：新标签插在当前活跃标签右侧；新标签与新窗口自动继承当前焦点窗格上报的 OSC 7 工作目录；支持拖拽挤压换序、跨窗拖入/拆出独立窗口与滚轮溢出滚动。
- **即点即开的链接与路径**：支持 **OSC 8 超链接**、**纯文本 `http://` / `https://` URL** 以及编译器输出的**本地文件路径**，悬停即时下划线、`Ctrl+左键` 打开浏览器或默认应用（在开启鼠标捕获的 TUI / CLI 中同样优先响应链接点击）。
- **现代终端协议**：Kitty Keyboard Protocol（含 `DISAMBIGUATE` 功能键连发与 `REPORT_EVENT_TYPES`）、Bracketed Paste、OSC 7/8/133、SGR 下划线族与真彩色、Kitty Graphics / Sixel 内联图像、分屏、回滚搜索、Quick Terminal 下拉窗。
- **可分离的多路复用守护进程（`mica-mux`）**：窗口关闭即 detach、pane 存活；SSH 双层域（无损重连的 `ssh_mux` 隧道 + 零安装 `ssh_raw` 回退）与 WSL 域经同一控制面驱动。
- **Ghostty 语法兼容配置**：采用 `key = value` 语法，内置 630+ 社区主题与热重载，支持 `dark:...,light:...` 跟随系统深浅色。
- **面向 Agent 的可编程控制面**：通过命名管道 IPC 提供 `new-tab` / `new-window` / `split` / `list` / `focus` / `send` / `read` / `badge` / `watch` / `title` / `close` 全套 CLI，稳定 `MICA_PANE_ID` 可跨拆合窗口追踪任意窗格。

<details>
<summary>查看真实 DirectWrite + wgpu 标题栏与标签栏渲染效果（150% DPI）</summary>

![Mica DirectWrite + wgpu Titlebar & Tab Strip](docs/titlebar-preview.png)

*由 `cargo run -p mica-render --example titlebar_preview` 离线直出，依次展示：单会话单行、多标签无框角标与扁平 `+`、长路径省略、失焦状态。*

</details>

---

## 安装 / Install

### 下载安装包（推荐）

从 [GitHub Releases](https://github.com/yudongyouqing/mica/releases) 下载最新版本的 **`mica.msi`**（用户级安装，默认落位 `%LOCALAPPDATA%\Programs\Mica\bin`）。

> [!NOTE]
> 个人开源项目暂未购置商业代码签名证书；首次运行若出现 Windows SmartScreen 提示，选择「更多信息 → 仍要运行」即可。
>
> 当前的发布产物可信度链（L15）：① Release 内 `SHA256SUMS.txt` 与 MSI 同一次 CI run 同源生成，自更新客户端用它校验下载完整性（同源自洽，非第三方背书）；② 每次发版对 MSI 附加 GitHub 构建来源证明（build provenance attestation），可用 `gh attestation verify mica.msi -R yudongyouqing/mica` 校验产物确实出自本仓库 CI 的对应 tag 构建。接入真实代码签名的前置条件：在仓库 Secrets 配置 `SIGNING_CERT`（PFX 证书文件的 base64）与 `SIGNING_PASSWORD`，release workflow 即会在构建后自动对 MSI 做 sha256 + RFC3161 时间戳签名，未配置时自动跳过、不阻塞发版。

### 从源码构建

前置条件：Windows 10 / 11 + Rust `stable` 工具链（edition 2024）。

```powershell
git clone https://github.com/yudongyouqing/mica.git
cd mica
cargo build --release
cargo run --bin mica
```

> [!TIP]
> 调试或对比多窗口行为时，使用 `mica --multi` 可绕过单实例复用，启动完全隔离的新进程。

---

## 常用快捷键

默认兼容 Windows Terminal 习惯与浏览器标签直觉（全部 34 条默认键位集中在 [`crates/mica-core/config/defaults`](crates/mica-core/config/defaults)，均可通过 `keybind` 重绑）：

| 快捷键 | 动作 |
| --- | --- |
| `Ctrl+T` / `Ctrl+Shift+T` | 在当前标签右侧新建标签（继承当前目录） |
| `Ctrl+Shift+W` | 关闭当前分屏 / 标签 |
| `Ctrl+Shift+1..9` | 跳转到第 1–9 个标签 |
| `Ctrl+Tab` / `Ctrl+Shift+Tab` | 切换到下一个 / 上一个标签 |
| `Ctrl+Shift+Z` | 重新打开最近关闭的标签 |
| `Ctrl+Shift+N` | 新建窗口（继承当前目录） |
| `Ctrl+Alt+方向键` | 在分屏之间移动焦点 |
| `Ctrl+Shift+F` | 搜索当前窗格回滚缓冲 |
| `Ctrl+Shift+S` | 导出回滚缓冲到文件 |
| `Ctrl+Shift+R` | 重启当前窗格 shell（保留工作目录） |
| `Ctrl+Shift+↑` / `↓` | 跳转到上一条 / 下一条命令提示符（OSC 133） |
| `Ctrl+Shift+O` | 切换窗口透明度 |
| `Win+\`` | 呼出 / 收起顶部 Quick Terminal |
| `Ctrl+左键` | 打开悬停的 URL、OSC 8 超链接或本地路径 |

---

## 配置

用户配置文件位于 `%APPDATA%\mica\config`，采用 **Ghostty 兼容的 `key = value` 语法**，加载顺序为：**内置默认 < 主题 < 用户覆盖**。无需复制整份默认项，只写需要修改的键即可：

```ini
theme = Dracula
font-family = JetBrains Mono
font-size = 12

# 默认 shell（未设置时使用 Windows PowerShell；按 CRT 规则解析引号）
command = "C:\Program Files\PowerShell\7\pwsh.exe" -NoLogo

# 标题栏与标签栏外观（均支持保存后热重载）
window-title-font-family = Segoe UI
strip-font-size = 9.5
strip-font-weight = 400
strip-hide-single-tab = true
strip-bar-wash = 0.15
strip-bar-wash-unfocused = 0
strip-animation-duration = 120
```

查看内置默认值、配置路径、语法校验或启动可视化配置器：

```powershell
mica +config-ui                 # 浏览器打开可视化配置器（含 630+ 主题、背景图预览与热重载保存）
mica +show-config --default
mica +show-config --path
mica +validate-config
```

也可以直接打开仓库中的独立静态页 [`docs/config-editor.html`](docs/config-editor.html) 离线调参并导出配置文件。

> [!IMPORTANT]
> 注释必须独占一行，不可追加在值末尾；切勿把全部默认颜色直接拷贝进用户配置，否则会覆盖所选 `theme` 的调色板。

### 常用配置与生效范围

| 配置项 | 默认值 / 说明 | 生效方式 |
| --- | --- | --- |
| `theme` | 支持单主题名或 `dark:NAME,light:NAME` 跟随系统 | 热重载 |
| `font-family` / `font-size` | 支持多行字体回退链，默认 `12pt` | 热重载 |
| `window-padding-x` / `window-padding-y` | `8` / `6` 逻辑像素，随 DPI 缩放 | 热重载 |
| `window-width` / `window-height` / `window-position` | `100` 列 × `30` 行 | 新建窗口 |
| `window-size-pixels = 宽,高` | 精确物理像素外框（按所在显示器工作区收敛，不随 DPI 换算） | 新建窗口 |
| `window-title-font-family` / `strip-font-size` / `-weight` | `Segoe UI` / `9.5pt` / `400`（支持 `100–900`） | 热重载 |
| `strip-title-height` / `strip-tab-height` | `32dp`（最大化 `+6dp`）/ `34dp`；标题始终靠左 | 热重载 |
| `strip-hide-single-tab` / `strip-wide-tabs` | `true`（单会话单行）/ `true`（等宽占满） | 热重载 |
| `strip-bar-wash` / `strip-bar-wash-unfocused` | `0.15` / `0`（聚焦与失焦条底加深比例） | 热重载 |
| `strip-title-highlight` / `-color` / `-opacity` / `-radius` | 默认 `false`；开启后为标题绘制圆角底块 | 热重载 |
| `strip-animation-duration` / `strip-focus-animation-duration` | 切换滑移 `120ms`（新标签入场默认 `200ms`，显式配置可覆盖）/ `150ms` | 热重载 |
| `scrollback-limit` | 回滚历史行数上限（`0..1000000`，默认 `10000`；`0` = 关回滚） | 新建 pane |
| `command` | 留空为 Windows PowerShell；显式 `--profile` 优先 | 新标签 / 分屏 / 新窗 |
| `quick-terminal-key` / `quick-terminal-height` | `win+oem_3` / `40%`（改 shell/外观需重启 Mica） | 热键可重绑 |

---

## 程序化驱动与 Agent 控制面

Mica 内置本地命名管道 IPC，外部脚本或 coding agent（如 Claude Code、Codex、Conflux）可直接创建、观测并驱动任意窗格，无需模拟键盘：

```powershell
# 新建标签并拿到稳定的 pane_id（跨拖拽换序、跨窗拆合、重启 shell 保持不变）
$pane = mica new-tab --cwd C:\code --command 'pwsh -NoLogo' --env AGENT_NAME=codex --json | ConvertFrom-Json

mica list --json
mica split --target=$($pane.pane_id) --direction down --command 'pwsh -NoLogo'
mica send --pane=$($pane.pane_id) "cargo test --workspace\r"
mica read --pane=$($pane.pane_id) --scrollback --lines 50 --json
mica badge --pane=$($pane.pane_id) --state attention --text '等待审批'
mica watch --pane=$($pane.pane_id) --events cwd,prompt,badge,exit
mica title --pane=$($pane.pane_id) --set '构建流水线'
mica focus --pane=$($pane.pane_id)
mica close --pane=$($pane.pane_id)
```

- **稳定身份**：每个 shell 启动时自动注入 `MICA_PANE_ID`（保留变量，不可经 `--env` 覆盖）。
- **输入安全**：启用 Bracketed Paste 的窗格会自动包裹边界；向命令传递与 Mica 同名的参数时用 `--` 结束 Mica 选项解析；无运行中实例时除新建命令外均报错退出，绝不误拉新窗。
- **状态与事件**：`badge` 支持 `none / idle / running / attention`（聚焦自动清除，`--sticky` 保留），标签悬停 tooltip 按「标题 · 备注」展示；`watch` 走独立事件管道输出 NDJSON，支持 `lifecycle / exit / cwd / prompt / title / badge`。
- **回滚读取**：`read` 默认读取当前屏，`--scrollback` 默认取末 50 行，自动拼接软换行并保留真实 Tab 列位，按 UTF-8 边界上限 128 KiB 截断且不干扰当前滚动视口。

---

## 架构 / Architecture

仓库采用严格单向的四 crate 分层（`mica-app → mica-mux → mica-core`、`mica-app → mica-render → mica-core`），核心、多路复用与渲染纯逻辑层在 macOS / Linux 上同样可编译与单测：

```mermaid
flowchart LR
    subgraph App["mica-app (Win32 Shell)"]
        W["Win32 WndProc / DWM / IME / DPI v2"]
        IPC["Named Pipe IPC & CLI"]
        GUI["GUI 客户端（二进制通道）"]
    end

    subgraph Mux["mica-mux (可选守护进程, 零 GUI 依赖)"]
        SRV["控制面 RPC / 事件环"]
        TUN["SSH 双层隧道 & WSL 域"]
    end

    subgraph Render["mica-render (GPU & Layout)"]
        F["frame / color / StripCache"]
        DW["DirectWrite Router & Glyph Atlas"]
        GPU["wgpu D3D12 Pipeline"]
    end

    subgraph Core["mica-core (Zero GUI Deps)"]
        S["Surface (alacritty_terminal)"]
        P["ConPTY (portable-pty)"]
        K["Keymap / Kitty / Graphics / Settings / Palette"]
    end

    W --> F
    W --> DW
    W --> GPU
    W --> S
    IPC --> W
    GUI <--> SRV
    SRV --> S
    SRV --> P
    TUN --> SRV
    F --> Core
    DW --> Core
    S <--> P
```

| Crate | 职责与边界 |
| --- | --- |
| [`crates/mica-core`](crates/mica-core) | 终端状态机、ConPTY 封装、xterm / Kitty 键位编码、Kitty Graphics / Sixel 图像协议、配置三层合成与调色板，**零 GUI 依赖** |
| [`crates/mica-mux`](crates/mica-mux) | 可独立部署的多路复用守护进程：NDJSON 控制面（pane/domain/事件）、GUI 二进制通道、SSH 双tier 隧道（`ssh_mux` 无损重连 + `ssh_raw` 零安装回退）与 WSL 域，**零 GUI 依赖**（Linux/macOS 可编译） |
| [`crates/mica-render`](crates/mica-render) | 纯逻辑排版与着色（`frame` / `color` / `strip_cache`）+ 字形图集预算管理 + DirectWrite + `wgpu` D3D12 管线 |
| [`crates/mica-app`](crates/mica-app) | 最薄 Win32 壳：消息循环、DWM Mica、标签交互与跨窗迁移、Quick Terminal、IPC 服务与崩溃转储；可附加到 `mica-mux` 守护进程（窗口关闭即 detach，pane 存活） |

架构预研与演进决策记录（ADR）位于 [`docs/superpowers/research/`](docs/superpowers/research/)。

---

## 开发与测试 / Development

```powershell
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

- 在 macOS / Linux 上可运行 `cargo test -p mica-core -p mica-render` 快速验证核心与渲染逻辑。
- Windows 崩溃时会自动在 `%LOCALAPPDATA%\mica\crashes\` 生成 `.dmp` 与 panic `.txt`（**永不自动上传**），提 Issue 时可按需附带。
- 分支约定：功能与修复分支从 `dev` 切出并 PR 回 `dev`；`main` 仅接受来自 `dev` 且双平台 CI 全绿的 PR。

---

## 已知边界（如实陈述）

ConPTY 在不同 Windows 版本上会过滤或接管部分转义序列，以下是本机与 CI 实测边界：

- **OSC 8 超链接 / 纯文本 URL / 本地路径**：全版本可用，支持悬停下划线与 `Ctrl+左键` 打开。
- **OSC 7 / OSC 133**：本机 Windows build 26300 与 CI Windows Server 2025 build 26100 均实测完整透传（驱动目录继承与命令提示符跳转）；更早版本视具体 ConPTY 行为而定。
- **DECSET 2026（同步输出）**：核心层已实现状态机，但 ConPTY 侧自行缓冲不透传。
- **Kitty Graphics / Sixel 图像**：核心层已完整实现（#199：APC Kitty Graphics 传输/放置/删除、Sixel 解码锚定、备用屏隔离与回滚淘汰、有界 GPU 图像缓存）。ConPTY 对 APC 载荷的透传随版本与宿主配置而异——本机 build 26300 实测已透传，旧版本可能剥离载荷；直连 `mica-mux` SSH 隧道的远端会话（`ssh_mux` 域）则全程直通。
- **OSC 52（剪贴板回写）**：管线单测通过，ConPTY 穿透性仍在真机观察中。

---

## What is this

**Mica** is a **Windows-native** terminal emulator built in Rust, bringing speed, modern terminal features, and genuine native Windows UI without Electron or XAML overhead:

- **Fast**: Rust + `wgpu` (D3D12) GPU rendering + DirectWrite rasterization directly over ConPTY, with incremental row damage and CI throughput gates.
- **Native**: Bare Win32 + DWM Mica backdrop (`DWMWA_SYSTEMBACKDROP_TYPE`), per-monitor DPI v2, first-class IME candidate tracking, compact single/multi-tab strip with smooth CSS-ease animations, and cross-window tab transfer.
- **Modern & Scriptable**: Kitty keyboard protocol, Kitty Graphics / Sixel inline images, clickable OSC 8 / plain `http(s)://` URLs / file paths, splits, Quick Terminal, Ghostty-compatible `key = value` config with 630+ themes, a full named-pipe CLI control plane (`new-tab`, `split`, `send`, `read`, `badge`, `watch`, `close`) for driving terminal agents, and an optional detachable `mica-mux` daemon with lossless SSH tunnels and WSL domains.

Inspired by [Ghostty](https://github.com/ghostty-org/ghostty)'s architecture and configuration syntax; not affiliated with it.

---

## License

Dual-licensed under **`MIT OR Apache-2.0`**. See [LICENSE-MIT](LICENSE-MIT) and [LICENSE-APACHE](LICENSE-APACHE).
