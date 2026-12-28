# 遗留项修复日志(app 侧与 CI,审计报告 8.5 节)

- 分支:`fix/audit-2026-12`(不 commit,仅工作树改动)。
- 范围:三项遗留——L13(F5-11 app 侧焦点上报)、L14(F12-08 macOS CI 覆盖 mica-mux)、L15(F12-02 发布产物可信度收口)。
- 改动文件:`crates/mica-app/src/app/tabs.rs`、`.github/workflows/ci.yml`、`.github/workflows/release.yml`、`README.md`(仅 L15 可信度链注释段)。
- 禁区确认:未触碰 `mux_bridge.rs` / `server.rs` / `gui_proto.rs`(另一代理在改)及其他任何文件;`frame.rs`/`docs` 为用户 WIP,未动。

---

## L13(F5-11)GUI 显式焦点上报 — `app/tabs.rs`

- **背景**:daemon 侧已把 `GuiToMux::ClearAttention` 当唯一真实焦点信号(F5-11:`set_focused_pane` + 非 sticky attention badge 清理,server.rs:1668-1686),但 GUI 侧 `window_ipc::clear_attention` 只在"聚焦 pane 带非 sticky attention badge"时才转发(window_ipc.rs:353-361 的 badge 条件门,f5_selfreview 核实)——大多数聚焦事件到不了 daemon,`PaneInfo.is_focused/is_active` 长期停在陈旧 pane。
- **落点**:新增 `report_active_pane_focus()`(tabs.rs)——取当前活跃 pane,`mux_backed` 才参与;**无条件**发送 `mux_bridge::clear_attention(pane_id)`,与 badge 状态解耦(badge 的本地清理仍由既有 `window_ipc::clear_active_attention` 路径负责,两者互补)。
- **去抖**:TLS `FOCUS_REPORTED_PANE` 记住上次已上报 pane;同一 pane 连续聚焦不重发(重复 `WM_ACTIVATE`/重复点击不刷帧);焦点离开 mux pane(本地 pty/无标签)即复位哨兵(u64::MAX,pane id 自 1 递增永不相撞),回切同 pane 时重报——中间 daemon 焦点指针可能已被改写,重报才正确。
- **接线点(tabs.rs 七处焦点转移)**:`switch_tab`、`focus_neighbor`、`jump_next_attention`、`close_pane_action`、`close_tab`、`install_tab`(新标签即聚焦,WT 语义)、`split_pane_install`(分屏即聚焦新 pane,WT 语义)。input.rs **无需改动**:其焦点转移(`execute_action` 的 NextTab/PrevTab/GotoTab/FocusNeighbor/ClosePane 等)全部委托上述 tabs.rs 函数,自动覆盖。
- **取舍与如实申报**:
  - `send_ctrl` 通道饱和/断开时本帧按 mux_bridge 既有语义丢弃并计数(最终一致),本函数不重试——下一次焦点转移会再走同一函数;与既有 badge 门发送路径同款 fire-and-forget 语义。
  - **未接线的焦点路径(禁区文件,如实申报)**:app.rs 的鼠标点击聚焦(app.rs:1195/1217/1721)与 `WM_ACTIVATE` 窗口聚焦(app.rs:805-811)、window_ipc.rs 的 badge 条件门,均属其他代理禁区文件,本轮未动——这些路径仍走原 badge 门;归口代理接入时直接调用 `tabs::report_active_pane_focus()` 即可(函数已 `pub(super)`,注释写明复用点)。
- **回归测试**(`tabs.rs::focus_report_tests`):
  - `focus_report_debounce_only_skips_consecutive_duplicates`:去抖判定纯函数 `focus_report_pending` 五分支锚(首报/同 pane 去抖/换 pane 重报/离开复位/回切重报);
  - `focus_report_resets_sentinel_without_active_mux_pane`:空标签池真函数冒烟,哨兵复位、不触达发送路径。

## L14(F12-08)macOS CI 覆盖 mica-mux — `.github/workflows/ci.yml`

- macos job 的 clippy/test 各加 `-p mica-mux`:`cargo clippy -p mica-core -p mica-render -p mica-mux --all-targets -- -D warnings` 与 `cargo test -p mica-core -p mica-render -p mica-mux`。
- 依据:mica-mux 零 GUI 依赖(README 架构表已声明"Linux/macOS 可编译",源码内 `#[cfg(windows)]`/`#[cfg(not(windows))]`/`#[cfg(unix)]` 分支齐全),但此前 macOS job 只跑 core/render——mux 的跨平台编译与单测无防线。
- 留观项:首次 macOS 轮次若 mux 集成测试(control_plane_v2 / gui_detach_attach / ssh_domains 走 unix transport)出现平台性红,按 job 注释归因排查(注释已写明)。

## L15(F12-02)发布产物可信度收口 — `.github/workflows/release.yml` + `README.md`

- **attestation**:新增 `Attest build provenance (MSI)` 步骤,`actions/attest-build-provenance@v2` 对 `target/wix/mica.msi` 出 GitHub 构建来源证明(SLSA provenance,绑定 commit/workflow run);workflow 顶层 `permissions` 补 `id-token: write` + `attestations: write`。验证口令:`gh attestation verify mica.msi -R <owner>/<repo>`。
- **可选签名(不引入硬依赖)**:新增 `Sign MSI (optional code signing)` 步骤——secrets 按官方 context availability 表**不能**直接用于 `steps.if`(该键可用上下文不含 `secrets`),故经 job 级 env 转接布尔哨兵 `HAS_SIGNING_CERT` / `HAS_SIGNING_PASSWORD`(`${{ secrets.X != '' }}`),步骤 `if: env.HAS_SIGNING_CERT == 'true' && env.HAS_SIGNING_PASSWORD == 'true'`;真实证书值只在签名步骤内注入,不进全 job 环境。签名脚本:PFX base64 解码到 `RUNNER_TEMP`(finally 即删)→ Windows SDK signtool(取 x64 最新版)→ sha256 摘要 + RFC3161 时间戳(`timestamp.digicert.com`);签名失败直接红(配置了签名却签不出,绝不无声落成无签名发布)。
- **跳过留痕**:新增 `Explain skipped code signing` 步骤,任一 secret 缺席时输出 `::notice::` 说明"本次为无签名发布(仍带 SHA256SUMS + attestation)",非静默跳过。
- **次序**:Build MSI → Sign(可选)→ Attest → SHA256SUMS → Create Release——签名/attestation/求和都在 Release 创建前完成,求和与证明覆盖**最终落盘字节**(签名改写 MSI 后再求和,避免 hash 失配)。
- **校验链说明**:workflow 头注释补 L15 三层可信度链(同源 SHA256SUMS 自洽而非第三方背书 / attestation 绑定本仓 CI 构建 / 真实签名前置条件 = 配置 `SIGNING_CERT`(PFX 的 base64)与 `SIGNING_PASSWORD` 两个 secrets);README「下载安装包」NOTE 段同步同一段说明(仅动 L15 注释段)。

---

## 质量门(最终结果,2026-12-28 实测)

- `rustfmt --edition 2024 --check crates/mica-app/src/app/tabs.rs`:**通过**。
- YAML 语法校验(`python -c "import yaml; yaml.safe_load(...)"`):ci.yml / release.yml **均通过**。
- `cargo clippy -p mica-app --all-targets -- -D warnings`:**exit 0,全绿**。过程按预案三轮等待并行代理中间态:mica-mux server.rs 字段缺失(`seq`/`out_seq`,另一代理在改 gui_proto/server)→ mica-render pipeline.rs unused-assignment → mica-render background.rs dead-code,均非本分块文件,自愈后严格复跑零错误。
- `cargo test -p mica-app --lib`:**ok. 187 passed; 0 failed; 1 ignored**(基线 183 passed/1 ignored;本分块 +2,其余 +2 为并行代理同期新增)。本分块新测试定向复跑 `focus_report` 2/2 绿。

### 新增回归测试清单(本分块)

| 测试 | 对应发现 |
| --- | --- |
| `app::tabs::focus_report_tests::focus_report_debounce_only_skips_consecutive_duplicates` | L13(去抖五分支:首报/同 pane 去抖/换 pane 重报/离开复位/回切重报) |
| `app::tabs::focus_report_tests::focus_report_resets_sentinel_without_active_mux_pane` | L13(空池真函数冒烟 + 哨兵复位) |

## 未接线项(如实交接)

| 路径 | 归属 | 说明 |
| --- | --- | --- |
| app.rs:805-811 `WM_ACTIVATE` 窗口聚焦 | app.rs 归口代理 | 接一行 `tabs::report_active_pane_focus()` 即补全窗口聚焦上报 |
| app.rs:1195/1217/1721 鼠标点击聚焦 pane/tab | app.rs 归口代理 | 同上 |
| window_ipc.rs:353-361 badge 条件门 | window_ipc 归口代理 | 保留本地 badge 清理;mux 转发职责已由 tabs.rs 无条件上报承接,后续可按需收敛 |
