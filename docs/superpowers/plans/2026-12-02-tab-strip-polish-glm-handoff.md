# Mica 标签栏定稿与 GLM 实现交接

交接基线为本地 `dev` 的 `fb83c92`。开始前读仓库根目录 `CLAUDE.md`，核对当前 HEAD 和未提交改动，从当前 `dev` 建任务分支。原型 `docs/previews/tab-strip-polish-mock.html` 是本地预览文件。 [已定稿的 Tailscale 原型](http://yuqi.tail0c7d2b.ts.net/tab-strip-polish-mock.html?v=2)

## 定稿

| 场景 | 验收效果 |
| --- | --- |
| 默认单会话 | 窗口标题靠左，保留系统按钮，终端紧贴标题栏。隐藏第二行以及单标签胶囊、标签状态点、数字角标和加号。 |
| 两个及以上标签 | 快捷键角标采用提案 B。只有右锚的淡色小字，字号略小于正文。新标签插在当前标签右边并被选中。 |
| 新增 `1 → 2` | 第二行从零高度展开，终端画面随其下移。窗口标题保持原位，新标签横向展开。 |
| 新增 `3 → 4` | 新标签连同间距从零展开，已有标签随布局平移。默认 200 ms，曲线为 CSS `ease` 即 `cubic-bezier(0.25, 0.1, 0.25, 1)`。 |
| 新建时的工作目录 | `Ctrl+T`、`+` 和 `Ctrl+Shift+N` 使用当前焦点窗格通过 OSC 7 上报的目录。CLI 显式 `--cwd` 优先。 |

原型中提示字号为 10.5 CSS px，正文为 12 CSS px。默认配色参考为非活跃 `#565d6b`、活跃 `#969eae`。Rust 按当前标签底色和辅助前景推导墨色，并按实际 UI 字体与 DPI 使用约 0.875 的字号比例。浅色与自定义主题也要检查。

Ghostty macOS 将新标签交给 AppKit 的原生分组。Ghostty GTK 将页插入 `Adw.TabView`，libadwaita 的新页入场使用 200 ms 和 `ADW_EASE`，按进度增加页宽。HTML 的曲线取自 GTK 路径，第二行同步展开是本次 Mica 原型的表现。按仓库要求仅参考上游行为与数值。 [Ghostty macOS](https://github.com/ghostty-org/ghostty/blob/69722b9e8db99056eb19cbd707b8b0ca73ce834d/macos/Sources/Features/Terminal/TerminalController.swift#L465) · [Ghostty GTK](https://github.com/ghostty-org/ghostty/blob/69722b9e8db99056eb19cbd707b8b0ca73ce834d/src/apprt/gtk/class/window.zig#L506) · [libadwaita 入场](https://github.com/GNOME/libadwaita/blob/494d9fc6b2f8b4dd539d8969b0fbd9ce2f1fa7d9/src/adw-tab-box.c#L1898) · [缓动定义](https://github.com/GNOME/libadwaita/blob/494d9fc6b2f8b4dd539d8969b0fbd9ce2f1fa7d9/src/adw-easing.c#L620)

## 1. 单会话标题栏

- [ ] 在 `crates/mica-core/config/defaults` 默认启用 `strip-hide-single-tab`，保留显式 `false` 的单标签双行模式。单行和双行的标题始终靠左。旧配置的 `strip-title-align = center` 仍可读取，并按左对齐渲染。最大化时标题行增高 6 个逻辑像素，客户区贴合显示器工作区。
- [ ] 在 `crates/mica-render/src/frame.rs::strip_quads` 复用现有单行分支。绘制现有窗口标题和系统按钮，省略单行专有标签状态点。保留已存在的窗口标题来源、截断和显式标题高亮配置。现有 `single_badge_stays_outside_highlight_capsule_at_all_dpis` 应按新规格改成单行隐藏标签徽标的回归，同时保留标题高亮和多标签徽标的覆盖。
- [ ] 核对 `crates/mica-app/src/app/strip.rs::{strip_h,strip_hit,strip_hover_at}` 和 `app/render.rs::draw_frame` 的客户区起点。保留跨窗拖入时 `drop_slot` 展开目标区域的特例，实测默认改动后仍能拖入单会话目标窗。
- [ ] 扩展 `strip_single_tab_hides_tab_row`，覆盖默认单行、显式双行、窄窗口长标题、系统按钮边界和 100%/125%/150%/200% DPI。确认默认新建入口 `Ctrl+T`、`Ctrl+Shift+T` 能从单行创建第二个标签。

## 2. 提案 B

- [ ] 在 `frame.rs::strip_quads` 删除角标专属 `hint_bg` 圆角 quad，用标签 `backdrop` 作为字形背景。优先沿用 `app/render.rs` 的 UI 字形缓存和 DPI 机制，以小字号栅格化角标。使用同一字号的 glyph advance 做宽度测量和绘制，避免缩放已有位图带来的模糊。
- [ ] 沿用 `app/strip.rs::{tab_shortcuts,shortcuts_hidden}` 的键位来源和按下、窗口拖动、标签拖动隐藏条件。保留 `show_shortcut` 的宽度门控语义和 #156 的 `full_avail` 居中锚。角标可见时仅压缩确实放不下的标题，长标题仍省略。
- [ ] 扩展 `tab_label_centering_is_stable_across_shortcut_pill_visibility`，断言可完整显示的标题在角标显示与隐藏时横坐标一致。另测场景应覆盖窄标签隐藏、长标题省略、无角标底 quad，以及多标签状态点和退出样式。

## 3. 新增标签动画

- [ ] 从 `app/tabs.rs::install_tab` 接入新增标签动画，复用 `app/strip.rs` 的单调时钟和 WM_TIMER 5。新增路径不叠加原有活跃胶囊滑动。切换、关闭和拖拽沿用各自的现有动画。
- [ ] 新标签插在活跃标签后。验证 `A | B | C` 选中 `B` 时变为 `A | B | 新标签 | C`，焦点、入场动画、`pane_created` 和 IPC 响应都采用实际插入索引。
- [ ] 新增默认 200 ms。显式 `strip-animation-duration` 继续可覆盖新增时长，`0` 直接落到最终几何。基线默认 120 ms 同时用于切换和关闭的胶囊滑动。建议只改变新增的默认时长，保留切换、关闭的既有默认节奏，无需增加公开配置键。
- [ ] 按绝对经过时间计算 Bézier 进度。求解横坐标参数后再取纵坐标，避免把曲线参数直接当时间。测试进度首尾为 0/1、单调，并验证 100 ms 时进度约 0.802。动画结束后回收临时状态，定时器在其余动画也完成时自然停表。
- [ ] 把本帧进度传入 `app/render.rs` 的 `StripExtras`，并核对条带缓存键包含影响几何的动画输入。新增标签从零宽展开至 `tab_w_now` 计算出的最终宽度，已有标签按最终布局需求平滑移动或缩放。可见裁切、点击、拖拽和滚动使用一致的几何。连续新增、动画中关闭、拖拽、热重载及窗口销毁时清理或接续动画，避免状态附到错误标签。
- [ ] `1 → 2` 用同一进度同步显示第二行和终端画面。把终端网格切换与逐帧视觉位移区分开，避免每个 15 ms 动画 tick 触发 PTY resize。验证最终网格达到双行布局目标，过渡期间终端点击、选区和光标坐标与呈现一致。开启显式双行时只播放新标签入场。

## 验证与回报

1. 实现前记录旧行为以及新增断言的预期失败。覆盖默认和显式配置、角标可见性、缓动取样、`1 → 2` 高度与宽度、`3 → 4`、快速新增、关闭与 `0 ms`。检查 `settings.rs` 中对旧默认值的断言，以及 `window_lifecycle.rs` 中显式将 `false` 替换为 `true` 的跨窗用例。
2. 跑以下命令。Windows 生命周期测试使用仓库现有的隔离配置与清理流程，在真实 Windows 环境串行执行。

```powershell
cargo fmt --all -- --check
cargo test -p mica-core config
cargo test -p mica-render frame
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

3. 用当前构建的 Windows GUI 录制或逐帧检查 `1 → 2`、`3 → 4`，验证动画起步、展开、到位和最终命中。用默认配置与显式双行配置各测一次，另测连续点击 `+`、动画中切换或关闭、窄窗口、多 DPI 与跨窗拖入。以相同窗口宽度和 DPI 记录前后证据。
4. 回报基线和实现 commit、修改文件、验证命令及结果、Windows 录屏或截图、未测试项。完成后交由用户审查 diff。合并、打 tag 和发布需要用户另行授权。
5. 在实际 shell 中 `cd` 后发送 OSC 7，确认 GUI 新标签和新窗口的 shell 实际启动目录。检查 CLI 显式 `--cwd` 与已有目录回退规则。

本报告的窗口表现依据是已定稿的 HTML 和 Edge 交互验证。Rust 实现、Windows 真窗动画及 PTY 布局仍由本次实现验证。
