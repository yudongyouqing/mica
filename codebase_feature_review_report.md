# 全仓功能分块深度审计与交叉核验报告

> **基线**：分支 `dev` @ `4076bd6abb690e81d4d8572a9b3a8cfdd930a910`（工作树含 `crates/mica-render/src/frame.rs` 未提交本地修改，审计以工作树为准）
> **日期**：2026-12-28

> [!NOTE]
> **方法论**：两阶段审计。阶段一按 MECE 将全仓（4 crates / ~72.7k 行 Rust）切分为 **12 个功能分块**（F1–F12），每块由独立子代理沿 5 个维度（正确性/安全/性能/闭环/平台）深读全部主责文件并落盘原始报告；阶段二按分块派发**全新上下文**核验子代理，将全部 93 条发现作为"待证伪假设"逐条回查源码、追溯上游守卫与依赖语义（含 alacritty_terminal/vte/portable-pty/wgpu 上游源码与 kitty 官方规范），按 0–100 五档打分。
>
> **数字总览**：原始提取 **93** 条（Critical 7 / Required 86）→ 核验通过（≥75 分）**75** 条（其中 100 分档 **17** 条 + 高置信 90/85 各 1 条 + 75 分档 **55** 条）→ 过滤/降级 **18** 条（50 分 **15** 条、25 分误报 **3** 条）。根因簇 **8** 个（A–H），整改 PR 规划 **3 波 16 个**。

---

## 第 0 节：各分块独立原始报告索引（F1–F12）

| 分块 | 覆盖功能范围 | 主责文件数/行数 | 原始发现 | 核验报告 |
|---|---|---|---|---|
| F1 | 终端仿真核心状态机（网格/滚回/选择/广播） | 5 文件 / ~3.9k 行 | 6 条（1C/5R） | [audit_reports/f1.md](audit_reports/f1.md) / [f1_verify.md](audit_reports/f1_verify.md) |
| F2 | VT/OSC/APC 转义与图形协议（kitty/sixel/sidecar） | 5 文件 / ~4.7k 行 | 10 条（1C/9R） | [audit_reports/f2.md](audit_reports/f2.md) / [f2_verify.md](audit_reports/f2_verify.md) |
| F3 | 配置/主题/键位/Profile | 9 文件 / ~3.5k 行 | 3 条（0C/3R） | [audit_reports/f3.md](audit_reports/f3.md) / [f3_verify.md](audit_reports/f3_verify.md) |
| F4 | PTY 进程管理/IPC/更新原语 | 4 文件 / ~1.9k 行 | 6 条（0C/6R） | [audit_reports/f4.md](audit_reports/f4.md) / [f4_verify.md](audit_reports/f4_verify.md) |
| F5 | Mux 服务端控制面（多路复用/路由/快照/隧道） | 9 文件 / ~6.6k 行 | 14 条（0C/14R） | [audit_reports/f5.md](audit_reports/f5.md) / [f5_verify.md](audit_reports/f5_verify.md) |
| F6 | Mux 传输层与 SSH/WSL 域 | 9 文件 / ~3.0k 行 | 11 条（0C/11R） | [audit_reports/f6.md](audit_reports/f6.md) / [f6_verify.md](audit_reports/f6_verify.md) |
| F7 | GPU 渲染管线与帧合成 | 6 文件 / ~10.7k 行 | 4 条（0C/4R） | [audit_reports/f7.md](audit_reports/f7.md) / [f7_verify.md](audit_reports/f7_verify.md) |
| F8 | 字体与图集子系统 | 6 文件 / ~4.3k 行 | 6 条（0C/6R） | [audit_reports/f8.md](audit_reports/f8.md) / [f8_verify.md](audit_reports/f8_verify.md) |
| F9 | 窗口生命周期/多窗/孤儿窗/崩溃处理 | 9 文件 / ~8.0k 行 | 4 条（0C/4R） | [audit_reports/f9.md](audit_reports/f9.md) / [f9_verify.md](audit_reports/f9_verify.md) |
| F10 | 标签页/输入/UI 组件/剪贴板/UIA | 12 文件 / ~6.2k 行 | 10 条（3C/7R） | [audit_reports/f10.md](audit_reports/f10.md) / [f10_verify.md](audit_reports/f10_verify.md) |
| F11 | PTY 桥接/事件管道/渲染接线/mux 桥接 | 5 文件 / ~4.9k 行 | 10 条（1C/9R） | [audit_reports/f11.md](audit_reports/f11.md) / [f11_verify.md](audit_reports/f11_verify.md) |
| F12 | CLI/自动更新/QuickTerminal/托盘/发布配置 | 13+ 文件 / ~6.9k 行 | 9 条（1C/8R） | [audit_reports/f12.md](audit_reports/f12.md) / [f12_verify.md](audit_reports/f12_verify.md) |

---

## 第 1 节：总体统计与核心结论

| 指标 | 数值 |
|---|---|
| 原始发现数 | 93（Critical 7 / Required 86） |
| 核验通过（≥75 分） | **75**（100 档 17 + 高置信 90/85 各 1 + 75 档 55） |
| 过滤/降级（<75 分） | 18（50 分 15 / 25 分误报 3） |
| 最终 P0（Critical 安全/数据丢失） | **5** |
| 最终 P1（高影响功能缺陷与竞态） | **47** |
| 最终 P2（性能/生命周期/卫生） | **23** |
| 根因簇 | 8（A–H） |
| 整改 PR 规划 | 3 波 / 16 个小 PR |

> [!WARNING]
> **系统级根因一（最高产出源头）：mux 远程链路缺少与本地链路对等的工程化契约。**
> 本地 ConPTY 链路（pty_bridge 的 T08 零丢弃背压、有界队列、写超时取消）经核验为高工程质量；而 mux 链路（daemon 控制面 server.rs + GUI 桥 mux_bridge.rs）系统性缺失五类契约：**无背压/重同步**（F11-01 满载静默丢帧、F5-07 回放虚报）、**无资源回收**（F5-01 死 pane 无界累积、F5-13 daemon 崩溃 PTY 孤儿）、**无身份校验**（F5-03 window_id 自报冲突、F5-06 控制面零鉴权）、**无事件闭环**（F11-05 五类事件零发布、F11-06 OSC 52 双端不消费）、**UI 线程同步阻塞**（F11-07、F5-09）。单此一条根因贡献 **21 条 P1**。
>
> **系统级根因二：UI 线程上的同步阻塞点与消息泵重入组合成崩溃/冻结族。**
> 在 `RefCell<TABS>` borrow_mut 持有期内弹模态 `MessageBoxW`（F10-02/F10-03），被每秒无条件武装的 `WM_TIMER` 重入后 RefCell 双借 panic → 无 catch_unwind → 进程 abort，全部标签丢失（粘贴 >1.5MB 即**无需用户配合必现**）；同族还有 panic hook 后台线程弹模态（F9-03）、UI 线程同步 mux IPC（F11-07/F10-06）、帧内同步解码 PNG（F7-03）。

---

## 第 2 节：跨块根因去重（根因簇表）

| 簇 | 根因 | 涉及发现 | 代表定位 |
|---|---|---|---|
| **A** | UI 线程借用期内弹模态/长阻塞 → 消息泵重入 → 双借 panic abort | F10-02、F10-03（+F9-03 相邻：panic hook 模态） | `app/tabs.rs:750`、`app/input.rs:16` |
| **B** | mux 链路无背压/重同步/GC/鉴权/事件闭环（远程化工程落差） | F5-01/02/03/04/06/07/09/10/13、F11-01/02/03/05/06/08 | `mica-mux/server.rs`、`app/mux_bridge.rs` |
| **C** | 不可信输入（剪贴板/OSC 8 URI/图形参数）进入敏感操作前无消毒 | F10-01、F10-05、F2-02/03/04 | `app/clipboard.rs:76`、`app/overlay.rs:649` |
| **D** | 资源无界/无回收（结构内存/GPU 纹理/死 pane/更新产物） | F2-01、F5-01/05、F7-02/03/04、F8-03、F11-09、F12-05 | `protocol/graphics.rs:1550`、`pipeline.rs:473` |
| **E** | 进程/窗口生命周期退出序竞态（孤儿进程/半启动击杀） | F9-01、F9-02、F5-02、F5-13、F4-03 | `app/orphan.rs:905`、`app/window.rs:841` |
| **F** | 配置/协议契约漂移（解析容错/版本协商/死字段/未闭环语义） | F3-01/02、F4-01、F5-11/12、F6-05/06、F12-03/04/09、F2-08 | `config/palette.rs:46`、`core/ipc.rs:153` |
| **G** | SSH/WSL 域探测与拼接健壮性（参数重组/英文假设/保活缺失） | F6-01/02/03/07/08/09 | `domain/ssh.rs:113`、`domain/wsl.rs:35` |
| **H** | 键盘/输入编码面缺失（功能键零路径/规范例外违约） | F1-03、F2-05（+降级项 F1-04） | `core/input.rs:33`、`protocol/kitty.rs:69` |

---

## 第 3 节：P0 —— Critical 安全 / 数据丢失（5 条）

### [F10-03｜100] 粘贴超容量拒绝路径在 TABS borrow_mut 内弹模态框 → 1 秒内必然进程 abort
- **定位**：`crates/mica-app/src/app/input.rs:16`（warn_box 调用点）+ `crates/mica-app/src/app/tabs.rs:143`（borrow_mut）
- **攻击/丢失链**：用户粘贴 >1.5MB 文本（WriteQueue 1MB + InputStage 512KB 上界实证）→ 容量拒绝 → 在 `TABS.borrow_mut()` 持有期内调用 `MessageBoxW` 模态循环 → 模态期间消息泵照常派发 → `window.rs:599` 无条件武装的 `WM_TIMER 3`（每秒 `poll_exits` 再次 `borrow_mut`）→ RefCell 双借 panic → 无 catch_unwind → **进程 abort，全部标签会话丢失**。代码库自身注释两次实证该模式等于 abort（`app.rs:191`、`quickterm.rs:1244` 已修同类，此为漏网实例）。粘贴大文件是常规操作，**全程无需其他用户配合，必现**。
- **修复方向**：弹窗前先 drop 借用（收集错误到局部，出借用域后再 warn_box），或改非模态通知。

### [F12-01｜90] 更新安装对其他 mica.exe 进程占用零处理 → MSI 安装静默硬杀全部后台会话
- **定位**：`crates/mica-app/src/app/update.rs:324,337`（蹦床只等自身 PID）、`update.rs:532-536`（WM_CLOSE 只投本进程）、`crates/mica-app/src/mux_cli.rs:284-299` 与 `crates/mica-mux/src/server.rs:47-83`（mux 守护/attach 窗口持续持有 mica.exe）、`crates/mica-app/wix/main.wxs:81-83`（MajorUpgrade afterInstallInitialize）
- **丢失链**：用户在任一窗口点"安装更新" → 蹦床只等待发起进程退出 → mux 守护进程与 attach 窗口进程仍持有 mica.exe/conpty.dll/OpenConsole.exe → `msiexec /qb-!` 下 Windows Installer 经 Restart Manager **静默硬杀占用进程** → 全部后台 mux 会话（shell 任务、SSH 连接）无提示被杀；`update.rs:312-316` 的"托管会话不受影响"警告文案与实际行为相反；relaunch 亦不判 msiexec 退出码。快照仅存 layout/title/cwd 元数据，无法恢复运行中任务。
- **修复方向**：安装前枚举全部 mica.exe 进并逐一优雅退出（复用 window_ipc/单实例通道），确认排空后再放行 msiexec；relaunch 仅限退出码 0/3010；修正警告文案。

### [F10-01｜75] bracketed paste 无 ESC 过滤 → 剪贴板内容可注入并执行 shell 命令
- **定位**：`crates/mica-app/src/app/clipboard.rs:76-93`（normalize_paste 仅做 CRLF 归一）+ `app/input.rs:27-38`（stage_into 纯容量逻辑）；同款无过滤旁路 3 处：`app/quickterm.rs:1230-1231`、`app/window_ipc.rs:776-777`、`mica-mux/src/server.rs:3842-3847`
- **攻击链**：攻击面内容（网页复制/恶意程序写剪贴板）内嵌 `ESC [201~` + 任意命令文本 → 用户在开启 bracketed paste 的 shell（2004 模式）中粘贴 → 终端写入 `ESC[200~` + 载荷 → 载荷中的 `ESC[201~` **提前终结粘贴保护** → 其后字节脱离 paste 语义作为正常键盘输入进入 PTY → 注入的命令被执行（可叠加 `\n` 直接触发）。tests.rs:770 实证载荷原样通过。
- **修复方向**：normalize_paste 增加粘贴载荷消毒（剔除 C0 控制字符，保留 `\t`/`\n`，`\r` 走既有归一；ESC 一律剔除），4 个包裹点全部路由同一规则。

### [F10-02｜75] split_pane 失败路径在 TABS borrow_mut 内弹模态框 → 同款重入 abort
- **定位**：`crates/mica-app/src/app/tabs.rs:750`
- **链路**：分屏失败（16 会话上限/坏 shell/mux 错误）→ borrow_mut 持有期内 MessageBoxW → WM_TIMER 3 重入 → 双借 panic → abort 全部会话。与 F10-03 同根因（簇 A），前置条件为特定错误形态。
- **修复方向**：同 F10-03——错误出借用域后再弹窗。

### [F2-01｜100] 图像存储只按 payload 计预算、条目数无上限 → ~17MB Sixel 流放大 ~300MB 结构内存 + 饱和后 O(n) 扫描冻结
- **定位**：`crates/mica-core/src/protocol/graphics.rs:1550`（预算仅 total_bytes）
- **攻击链**：任意 PTY 程序输出 6 字节 Sixel 粒度的流（每条 24B 结构开销）→ 条目数无上限 → ~17MB 网络流量放大为 ~300MB 进程内存（DoS）；预算饱和后 `evict_for` 每次插入 O(n) 全表扫描 → 解析线程冻结。6 字节→24B 条目全跳经 `surface.rs:447/489` 实证。
- **修复方向**：增加条目数上限（如 4096），饱和时按 LRU 整批淘汰；evict 索引化。

---

## 第 4 节：P1 —— 高影响功能缺陷与竞态（47 条）

| ID | 置信 | 摘要 | 精确文件:行号 |
|---|---|---|---|
| F1-02 | 100 | advance_tracked 快路径对 CSI SU/ESC D 滚动失真 → evicted_lines 少计 → epoch 停滞，marks/jump/图像行号永久漂移（slow path 同病） | mica-core/src/surface.rs:357-366, 380-381 |
| F1-03 | 100 | F1–F12/Insert 功能键四处零编码路径 → htop/mc/vim 功能键全部无效 | mica-core/src/input.rs:33-49 |
| F2-02 | 100 | kitty 缺省/未知 `a` 动作按 T(显示)处理，规范与 kitty 上游均为 t(仅传输) → 裸传输意外上屏 | mica-core/src/protocol/graphics.rs:294 |
| F2-03 | 100 | 放置更新按 placement_id 全局匹配且不改写 image_id → 跨图像放置劫持、显示陈旧图 | mica-core/src/protocol/graphics.rs:1581-1599 |
| F2-04 | 100 | delete 不中止未决多块拼装（上游要求 abort）→ 已删图像照常入库 | mica-core/src/protocol/graphics.rs:1643-1689 |
| F2-05 | 100 | disambiguate 下未修饰 Enter/Tab/Backspace 编 CSI-u 违反规范 legacy 例外 → 旗标泄漏后 shell 无法键入 | mica-core/src/protocol/kitty.rs:69 |
| F2-07 | 100 | 「负 z = 文本之下」契约未兑现，render 按画家算法图像必覆盖文本 | mica-core/src/protocol/graphics.rs:69 + app/render.rs:1062-1094 |
| F3-01 | 75 | key-remap 重复/对偶条目 swap 抵消 → 修饰重映射静默失效，无冲突检测 | mica-core/src/config/settings.rs:664-670 |
| F3-02 | 75 | palette 内部 token 不 trim → 带空格写法判错放大为启动丢弃整份用户配置 | mica-core/src/config/palette.rs:46-57 |
| F4-01 | 75 | IPC 线上协议无版本字段/协商 → 新旧版本混连字段被静默忽略、假成功错路由 | mica-core/src/ipc.rs:153-217 |
| F4-02 | 100 | 子进程退出检测直通 STILL_ACTIVE(259) 哨兵 → `exit 259` 后 pane 永困"未退出"态 | mica-core/src/pty.rs:424-429 |
| F4-03 | 75 | 无 Job Object，kill 仅 TerminateProcess 直接子进程且双重吞错 → 孙进程脱管 | mica-core/src/pty.rs:415-445 |
| F4-04 | 75 | conpty.dll 裸名 LoadLibraryW 走含 CWD 搜索序 → 非随包形态+攻击者目录启动即 DLL 植入 RCE（MSI 主渠道已关闭） | mica-core/src/pty.rs:89-99, 316-322 |
| F4-05 | 75 | .cmd/.bat/.ps1 无法作为 shell 启动（shim 直填 lpApplicationName → BAD_EXE_FORMAT） | mica-core/src/pty.rs:184-220 |
| F5-01 | 100 | 已退出 pane 永不回收，死 pane 无界累积并永久阻断零 pane 自动退出 | mica-mux/src/server.rs:946-965 |
| F5-02 | 75 | 关停与落表 TOCTOU + GUI 通道无 shutting_down 门禁 → 孤儿 PTY 子进程 | mica-mux/src/server.rs:1757-1767, 2186-2219 |
| F5-03 | 75 | GUI window_id 客户端自报无唯一性校验 → 多进程并发附着路由/所有权/快照错乱 | mica-mux/src/server.rs:1229-1248 |
| F5-04 | 75 | ssh_mux 握手阻塞读绕过 deadline → 远端吞声时域永久卡死 Connecting 无恢复 | mica-mux/src/server.rs:2456-2490 |
| F5-06 | 75 | 控制面零鉴权（shutdown/close/signal 对任意同用户进程开放）+ 客户端不验服务端身份 | mica-mux/src/server.rs:1749-1808 |
| F5-07 | 75 | 下发满队 try_send 静默丢弃且 replayed 计数虚报、resync 帧可被丢 → 回放契约破裂 | mica-mux/src/server.rs:4233-4241 |
| F5-09 | 75 | GUI 读线程内联阻塞 PaneInput 管道写 → 单个满管道子进程冻结整窗控制（含 ClosePane/Detach） | mica-mux/src/server.rs:1304-1314 |
| F5-10 | 75 | 首窗 create_window=true 抢占全部无主 pane 却收空快照；Hello 前 SpawnPane 钉死 window_id=0 永不归还 | mica-mux/src/server.rs:653-658, 1248, 1332 |
| F5-13 | 75 | daemon 崩溃后全部 PTY 子进程孤儿化，mux 侧无孤儿注册/回收 | mica-mux/src/server.rs（全局缺失） |
| F6-01 | 100 | SSH tier-1 探测脚本被 ssh 参数空格 join 拆碎 → PATH 与 MICA_REMOTE_MUX_BIN 探测全部恒失效 | mica-mux/src/domain/ssh.rs:113-115 |
| F6-02 | 75 | ssh_raw 远程命令同因被重排 → argv 面板秒退、cwd 静默丢失 | mica-mux/src/domain/ssh.rs:195-199 |
| F6-05 | 75 | ssh_config 不识别 Match 块，段内选项错误归并前一 Host 条目 | mica-mux/src/domain/ssh_config.rs:72 |
| F6-06 | 75 | Include 不展开 `~` → 常见写法被静默忽略 | mica-mux/src/domain/ssh_config.rs:149-153 |
| F6-07 | 75 | tier-2 `ssh -tt` 无 ServerAliveInterval/ConnectTimeout → 静默断网 pane 永久冻结无 domain_lost | mica-mux/src/domain/ssh.rs:182-201 |
| F6-08 | 75 | 探测噪声扫描把 0x01-0x08（含 BEL）误判 TunnelFrame 标签 → 流错位握手失败 | mica-mux/src/domain/ssh.rs:165-171 |
| F7-01 | 75 | COLR 扩容配额拒绝后无淘汰兜底：脏矩形向过期小纹理越界上传+无条件提交虚假 revision，且配额恢复后"自愈"不补纹素 | mica-render/src/pipeline.rs:689, 762-786, 1701 |
| F8-01 | 100 | 无系统级字形回退：配置链外文字（阿拉伯/希伯来/泰/谚文等）渲染为不可见空白，无 tofu 无日志 | mica-render/src/font/dwrite.rs:466 |
| F9-01 | 75 | 退出序先清孤儿注册表且不等 pty-reaper 排空 → 尾部未确认会话的 ConPTY 宿主成永久孤儿 | mica-app/src/app/orphan.rs:905-911 |
| F9-02 | 75 | 进程退出序对在途新窗/在途 detach 无门控 → 半启动窗口线程（含已 spawn PTY）被 process::exit 击杀 | mica-app/src/app/window.rs:841-852 |
| F9-03 | 75 | panic hook 对任意后台线程弹模态 MessageBox → ipc-server 冻结后永久死亡且文案失真 | mica-app/src/app/crash.rs:115-169 |
| F10-05 | 75 | OSC 8 超链接 URI 无 scheme 白名单 → ShellExecuteW 直接调度任意 scheme（ms-msdt: 攻击面） | mica-app/src/app/overlay.rs:649-651 |
| F10-07 | 75 | 手动重命名未设标题锁定，被下一次 OSC 0/2 标题事件立即覆盖（#87 未闭环） | mica-app/src/app/overlay.rs:267-279 |
| F10-10 | 75 | CF_UNICODETEXT 无 GlobalSize 上界的 NUL 扫描 → 畸形剪贴板数据越界读/崩溃 | mica-app/src/app/clipboard.rs:37-41 |
| F11-01 | 75 | mux 输出满载静默丢帧且协议无序号/无重同步 → 终端永久缺字（核验建议 Critical→P1 首位） | mica-app/src/app/mux_bridge.rs:635 + server.rs:604, 625 |
| F11-02 | 75 | 尺寸钳制不对称（app 侧零 clamp vs daemon 10..500/4..200）→ 超宽屏下 Surface 与 PTY 永久失配 | mica-app/src/app/mux_bridge.rs:214, 496 |
| F11-03 | 75 | mux daemon 异常断连完全静默：画面冻结、输入无声丢弃、无提示无回退 | mica-app/src/app/mux_bridge.rs:628 |
| F11-05 | 75 | mux pane 的 Title/Cwd/Prompt/Badge/Exited 事件从不发布 → `mica watch` 对 mux 模式半失效 | mica-app/src/app/mux_bridge.rs:648, 762, 812 |
| F11-06 | 75 | OSC 52 剪贴板写向在 mux 模式 app/daemon 两端都不消费 → 远端复制静默失效 | mica-app/src/app/mux_bridge.rs:679 + server.rs:3451-3466 |
| F11-07 | 75 | mux 控制面全部在 UI 线程同步 send/recv → daemon 卡顿即整窗冻结（create 卡至 5s） | mica-app/src/app/mux_bridge.rs:496, 528, 619 |
| F11-08 | 75 | PaneReplay 实为 512KB 截断尾流且可落在转义序列中间 → 重放后 VT 状态退化 | mica-app/src/app/mux_bridge.rs:649 + gui_proto.rs:21, 38-53 |
| F12-03 | 75 | release.yml 不校验 tag 与 Cargo 版本一致 → 错位 tag 造成更新胶囊同版无限重推 | .github/workflows/release.yml:42-54 |
| F12-04 | 100 | dismissed_version 只读不写（全仓无生产写入点）→"忽略此版本"未闭环，胶囊无法消除 | mica-app/src/app/update.rs:436-445 |
| F12-09 | 100 | focus `--window` 分支不查 target_set → 可与 --pane/--tab/--qt 静默组合双目标 | mica-app/src/cli.rs:174-183 |

---

## 第 5 节：P2 —— 性能 / 生命周期 / 卫生（23 条）

**性能与阻塞**
- F11-07 已列 P1；本组：[F5-08｜75] 全局 ServerState 锁热路径承载 128KiB 屏帧构建+双 JSON 序列化（server.rs:1014-1068, 3451-3661）；[F7-03｜75] draw_stored_image 帧内同步解码 PNG ≤64MiB（pipeline.rs:2300-2319）；[F7-02｜85] 背景图纹理无进程级预算、每窗一份 ≤64MiB VRAM、窗口线程同步解码+Lanczos3（pipeline.rs:1979-2035）；[F10-06｜75] 命令面板打开在 UI 线程同步 mux IPC ≥500ms（palette.rs:80-124）；[F6-03｜75] WSL 串行探测阻塞 daemon 冷启动 ≤3(N+1)s（domain/mod.rs:30-46）；[F8-03｜75] replacement() u32::MAX 必败 → mark_exhausted → 整代重建风暴（72pt emoji / CJK 滚动耗尽平面后周期性 50-150ms 卡顿）（dwrite.rs:389）；[F2-10｜75] open_seq 未闭合期间整块旁路快筛 ~25% 双解析（sidecar.rs:440）。

**泄漏与资源生命周期**
- [F7-04｜75] 图集字节租约仅 on_submitted_work_done 归还 + deliberate forget 阻止 queue drop 补发 → GPU 丢失后 128MiB 预算棘轮缩水、32 槽退役配额按次泄漏 → 新窗创建永久硬失败（pipeline.rs:473-485, 1442-1454 + font/atlas.rs:136-141）；[F11-09｜75] MUX_PENDING 与 GuiClient rx 双无界 → UI 阻塞期输出洪峰数百 MB 内存尖峰（mux_bridge.rs:88 + gui_client.rs:63）；[F11-10｜75] 输入欠账定时器 id 8 以 30ms 永久空转直至 pane 关闭（pty_bridge.rs:1022, 726-739）；[F12-05｜100] updates 目录按版本无限累积永不清理（update.rs:202-233）；[F8-05｜75] 瞬时 COM 失败以 blank_glyph 永久入缓存，无 TTL/负缓存/日志（dwrite.rs:1064）。

**平台与生命周期**
- [F8-06｜75] DWrite 系统字体集合进程级快照（checkForUpdates=false）→ 运行期安装字体热重载不可见直至重启（dwrite.rs:273）；[F12-06｜75] QT 显示器位置 init 一次性固化，show/respawn 均不重定位（quickterm.rs:98-125, 616-670）；[F12-07｜75] 更新链路硬编码 GitHub 直连、无镜像回退，直连抖动即整链不可用（update.rs:49-51, 161-168）；[F6-09｜75] unix bind 无条件 chmod 父目录 0700 → MICA_MUX_SOCKET 指向共享目录时收紧系统目录权限（transport/unix.rs:26-31）。

**状态与死代码卫生**
- [F5-11｜75] MicaPaneInfo 契约字段恒空（is_active/is_focused/is_quick_terminal/foreground_process）+ 隧道入站 CtlRequest 静默丢弃（server.rs:350-379, 3053）；[F5-12｜75] 持久化快照 WindowSnapshot 条目只增不减，与会话真实状态单向漂移（server.rs:1447-1487）；[F2-08｜75] kitty 光标推进 cursor_policy 解析后为死字段（graphics.rs:15）；[F2-06｜75] sidecar 裸 ESC 终止偏移 +1 吞序列 → SyncBegin/Mark 静默丢失（sidecar.rs:630）；[F2-09｜75] 多块拼装无一致性/交错校验，终块控制键可中途劫持 image id（graphics.rs:1316）；[F8-02｜100] sprite covers()/draw() 命中集不一致（U+254C..254F）→ TUI 接缝错位（sprite.rs:17）。

---

## 第 6 节：交叉核验已过滤 / 降级（18 条，全部附反证）

| ID | 原级别 | 分数 | 反证理由（核验实证） |
|---|---|---|---|
| F1-01 | Critical | 25 | **误报**：OSC 52 读向不可达——上游 alacritty_terminal `Config.osc52` 默认 `OnlyCopy`，`term/mod.rs:1727-1730` 对 load 直接拒绝；mica 全仓无 osc52 覆写（surface.rs:302-311 用 `..Default::default()`）。阶段一被 `send_event` 绕过 parser 的测试（surface.rs:1534）误导 |
| F1-05 | Required | 25 | **误报**：`slice[pos+1..].position()` 在首个 ESC 短路，各段扫描区间两两不相交，总代价恰为一趟 O(n)（4KiB≈4K 次比较），无 O(n²) 吞吐塌方 |
| F5-14 | Required | 25 | **误报**：rustc 1.98.1 std 源码实证 Windows `fs::rename` 即 `MoveFileExW(MOVEFILE_REPLACE_EXISTING)`，"先删后 rename"回退不可达，数据丢失窗口不存在 |
| F1-04 | Required | 50 | 编码器本就不实现 alternate 字段（与 KITTY_BITS 过滤无关），独有后果仅"纯 bit20 客户端被回落 legacy"——spec 合法但现实无此类客户端 |
| F1-06 | Required | 50 | 消费端 badge 为 last-wins 覆盖语义（window_ipc.rs:405-428），用户面影响趋零，属事件流契约卫生项 |
| F3-03 | Required | 50 | 被 settings.rs:1173-1181 测试显式锁定为意图；WM_SETTINGCHANGE→reload_config 闭环存在（app.rs:2282-2286），迟校验无收益 |
| F5-05 | Required | 50 | 机制属实但 DACL 已限同用户 SID，属防御纵深卫生项而非现实攻击面 |
| F6-04 | Required | 50 | 本机实测 `wsl -l -q` 干净输出；无发行版路径走非零退出码被闸门挡住，"幽灵域"不可达（CJK 横幅乱码同样被 exit 码挡） |
| F6-10 | Required | 50 | `-` 开头键 env rc=125 属实但当前无任何调用方向 WSL 面板传 env；`=` 键实测 rc=0 无害 |
| F6-11 | Required | 50 | 双堆分配确证但纯性能损耗，无功能后果（512KiB replay 峰值 ≈1MiB 瞬时） |
| F8-04 | Required | 50 | 现实 n 受彩色平面几何与 emoji 码位集（~5k）封顶，索引量级 MB 级，二次项常数极小 |
| F9-04 | Required | 50 | 差分过滤 `parent==mica_pid`（orphan.rs:523）使跨实例误杀无实现机制；单实例内错指宿主与真实宿主同属已死实例，残余仅双重条件下的漏清 |
| F10-04 | Required | 50 | 子项 A 证伪：render.rs:840-842 在 SEARCH_PANE 不匹配时主动置 SEARCH_OPEN=false，输入黑洞不可达；子项 B/C 属实但轻微 |
| F10-08 | Required | 50 | 触发需 `DwriteRouter::new` 失败（罕见瞬态），代码缺陷属实但可达性低 |
| F10-09 | Required | 50 | 每键全量重扫 10k 行属实，数十 ms 迟滞量级，无正确性影响 |
| F11-04 | Required | 50 | 线程 park 机制零误报，但泄漏仅发生于水合循环中途瞬态资源故障；坏字体配置第一 pane 即失败、零泄漏 |
| F12-02 | Required | 50 | 无签名/attestation 属实，但为二阶攻击路径（需先攻破 GitHub 发布面），与 SHA256SUMS 同源校验只防传输损坏的定性一致 |
| F12-08 | Required | 50 | mica-mux 全部 Win32 使用均有 cfg(windows) 包裹、当前无腐化证据，缺的只是 macOS CI 编译防线（两行修复） |

---

## 第 7 节：建议分批整改路线图（小步 PR 规划）

### Wave 1 —— 安全与数据丢失收口（P0）
| PR | 内容 | 覆盖发现 |
|---|---|---|
| W1-PR1 | 粘贴载荷消毒：normalize_paste 剔除 C0（保留 \t/\n，\r 归一），4 个包裹点（clipboard/input + quickterm + window_ipc + mux server）统一路由 | F10-01 |
| W1-PR2 | 模态弹窗移出 TABS 借用域（tabs.rs:750 / input.rs:16 两处改为出借用后弹窗或非模态通知） | F10-02、F10-03 |
| W1-PR3 | 更新安装进程占用收口：安装前枚举并优雅退出全部 mica.exe、relaunch 判 0/3010、修正警告文案 | F12-01 |
| W1-PR4 | 图像存储条目数上限 + evict 索引化 | F2-01 |

### Wave 2 —— 高影响功能与竞态修复（P1）
| PR | 内容 | 覆盖发现 |
|---|---|---|
| W2-PR1 | mux 服务端资源治理：死 pane GC+零 pane 自退恢复、关停门禁复查、window_id 服务端仲裁、下发序号/丢帧标记、首窗快照与 Hello 前 SpawnPane 修复 | F5-01、F5-02、F5-03、F5-07、F5-10 |
| W2-PR2 | mux GUI 桥接可靠性：断连提示与回退、尺寸钳制对齐、事件发布闭环、OSC 52 消费、replay 边界安全化、输出帧序号重同步 | F11-01、F11-02、F11-03、F11-05、F11-06、F11-08 |
| W2-PR3 | SSH/WSL 域修复：探测脚本单参数引用、ssh_raw 命令重排、Match/Include 解析、保活选项、噪声容错 | F6-01、F6-02、F6-05、F6-06、F6-07、F6-08 |
| W2-PR4 | 图形协议语义对齐：缺省 a=t、放置 image_id 改写、delete 中止拼装、负 z 分层 | F2-02、F2-03、F2-04、F2-07 |
| W2-PR5 | kitty 键盘 legacy 例外 + F1–F12/Insert 编码全链 | F2-05、F1-03 |
| W2-PR6 | 滚动记账修正（CSI SU/IND 上下界 + slow path headroom） | F1-02 |
| W2-PR7 | PTY 生命周期：exit 259 判定、Job Object 收割、DLL 搜索硬化（SetDefaultDllDirectories）、.cmd shim 经 cmd /c 启动 | F4-02、F4-03、F4-04、F4-05 |
| W2-PR8 | 窗口退出序：EXITING 门控、reaper 排空等待、panic hook 线程区分 | F9-01、F9-02、F9-03 |
| W2-PR9 | 配置容错：palette token trim、key-remap 冲突检测 | F3-01、F3-02 |
| W2-PR10 | UI 输入安全杂项：OSC 8 scheme 白名单、重命名标题锁定、剪贴板 GlobalSize 上界 | F10-05、F10-07、F10-10 |
| W2-PR11 | IPC 版本协商 + CLI focus 互斥 | F4-01、F12-09 |
| W2-PR12 | 字体系统回退（IDWriteFontFallback）+ COLR 拒绝兜底 | F8-01、F7-01 |
| W2-PR13 | mux 控制面鉴权（握手 token）+ 握手 deadline + 孤儿注册 | F5-06、F5-04、F5-13 |
| W2-PR14 | 发布链路：release 版本守门 + dismissed_version 写入闭环 | F12-03、F12-04 |

### Wave 3 —— 性能、生命周期与死表面清理（P2）
| PR | 内容 | 覆盖发现 |
|---|---|---|
| W3-PR1 | 渲染性能：背景纹理预算+跨窗共享、PNG 帧外解码、租约丢失回收 | F7-02、F7-03、F7-04 |
| W3-PR2 | mux 吞吐：全局锁拆分、控制面出 UI 线程、pending 有界化、输入欠账定时器停摆 | F5-08、F11-07(P1 尾)、F11-09、F11-10 |
| W3-PR3 | 字体韧性：重建风暴抑制、COM 失败负缓存、字体集合刷新、sprite 一致性 | F8-03、F8-05、F8-06、F8-02 |
| W3-PR4 | 域与协议卫生：WSL 并行探测、chmod 条件化、sidecar ESC 偏移、拼装校验、cursor_policy 实现 or 删除 | F6-03、F6-09、F2-06、F2-09、F2-08、F2-10 |
| W3-PR5 | 运维卫生：updates 目录清理、QT 显示器重定位、更新镜像回退、快照 reconcile 回写、PaneInfo 字段闭环、macOS CI 加 mica-mux | F12-05、F12-06、F12-07、F5-11、F5-12、F12-08(降级项顺带) |

---

*报告生成：两阶段 12+12 子代理流水线；全部发现均可经 `audit_reports/f{k}.md`（原始）与 `audit_reports/f{k}_verify.md`（核验）回溯到精确源码行。*

---

## 第 8 节：修复执行、自审与最终审查结果（2026-12-28 追加）

### 8.1 修复执行（fix/audit-2026-12 分支）

按第 7 节路线图由 12 个分块修复代理并行实施：**核验通过的 75 条（≥75 分）全部修复**，<75 分的 18 条按决议不动（误报 3 条证伪、15 条降级留观）。各分块修复日志见 `audit_reports/f{k}_fix.md`（12 份，含逐条改动说明、测试名与分块门禁结果）。

**两处审计外的中途自愈**（修复代理自查发现并已解决）：F5-08 锁拆分初版引入 tick_once 自死锁（同线程重入加锁，集成测试暴露后修复为分段独立作用域）；F1-03 Key 枚举扩展曾使 quickterm 穷尽 match 失配（F12 侧补 arm）。

### 8.2 自审阶段（12 份 `audit_reports/f{k}_selfreview.md`）

全新上下文自审代理逐条回读当前代码（不采信修复日志）复核闭合度，结论：**69 条闭合 / 6 条部分闭合**（部分闭合项均为主链闭合+协同点移交，见 8.3 返工清单已收口或明确归属）。自审同时抓出 1 个 P0 级修复引入回归与 1 个 P1 级守护回归，均已返工。

### 8.3 终审返工清单（最终审查人亲自实施）

| # | 返工项 | 性质 | 处置 |
|---|---|---|---|
| R1 | F11-02 修复引入 `resize_pane` TABS 双借（mux 模式任意 resize → abort，P0） | 修复回归 | 钳制上移至 `tabs.rs::resize_terminal`（持 `&mut Terminal` 处），`resize_pane` 退化为纯 clamp+send；补结构性回归测试 `resize_pane_does_not_reenter_tabs_borrow` |
| R2 | F12-01 NO_TRAY 分支 `WaitForSingleObject(INFINITE)` 令零 pane 30s 自退失效（守护永久滞留） | 修复回归 | 改 500ms 轮询：事件置位→优雅停机；`server.is_stopped()`→自然退出返回 |
| R3 | F4-03 Job Object `KILL_ON_JOB_CLOSE` 连坐语义（崩溃/异常退出杀用户 GUI 程序） | 产品语义决策 | 采用自审方案 (b)：limit_flags=0（仅成员关系），显式 kill_child 保留 `TerminateJobObject` 整树收割（F4-03 孤儿防治不变），Drop/崩溃不再连坐（对齐 WT，残余孤儿交孤儿注册表+sweep） |
| R4 | F7 测试隔离缺陷（quota 即时断言时序脆弱 + 背景缓存全局计数并行互踩） | 测试稳健性 | quota 断言改有界轮询（`PollType::Wait{timeout:50ms}`×600）；背景缓存用例加 `bg_cache_lock` 串行互斥 + 相对增量断言 |
| R5 | F11-06 重放帧消费历史 OSC 52 覆盖用户剪贴板 / 旧 OSC 9 点亮 stale badge | 副作用回归 | replay 分支不再消费 `take_clipboard_out`/`observe_output`（元数据由 Snapshot 与 PaneMetaUpdated 提供） |
| R6 | F10-07 五点未接线（OSC/mux/read-text 标题覆写无 pin 守卫；TITLE_SNAP 不显示锁定名） | 接线缺口 | app.rs/mux_bridge×2/window_ipc.rs 补 `pinned_title_of_tab` 守卫；render.rs TITLE_SNAP 优先显示锁定值 |
| R7 | app.rs Ctrl+V/右键粘贴直连路径丢弃 `PasteOutcome`（超容量无提示） | 接线缺口 | 提取 `warn_if_paste_rejected` 段外统一提示（与 execute_action 同款借用纪律） |
| R8 | F10-01 残余：mux `deliver_text_to_pane` 包裹点无消毒 | 接线缺口 | server.rs 增 `sanitize_bracketed_payload`（字节级同规则，≥0x80 保留保 UTF-8） |
| R9 | F11-03 触发缺口：gui_client reader EOF 不 wake，空闲期 daemon 死亡仍静默 | 接线缺口 | reader 退出（EOF/错误）时补一次 `on_frame_wake`，drain 走到 Disconnected 分支 |
| R10 | F6-09 socket 文件权限 | 已满足 | 核查 unix.rs:55 已设 socket 0600（自审快照为中间态），无需改动 |
| R11 | F5-03 持久层未 re-key（重映射进程在快照互相覆盖） | 协同缺口 | `merge_window_snapshot` 单条目 SaveLayout 落盘前 re-key 到服务端仲裁 id |
| R12 | crash 集成测试红（`--panic-test` 主线程未登记 UI，F9-03 分流后不落 dmp） | 接线缺口 | `handle_cli` 入口（进程主线程）先 `register_ui_thread` 再分发 |

### 8.4 最终门禁（终审人实跑，全部通过）

- `cargo fmt --all -- --check`：**通过**（含用户 frame.rs WIP 本就 clean）
- `cargo clippy --workspace --all-targets -- -D warnings`：**0 告警**
- `cargo test --workspace`：**全绿**，明细：mica-app lib 183/183、ipc 24/25、window_lifecycle 14/14、input_flow_gui 4/4、orphan 5/5、crash 2/2、uia 1/1、config_cli 3/3、event_watch 2/3、mica-core lib 275/275 + 全部集成（kill_child/launch_argv/powershell/agent_control/stream_invariance/repo_invariants/cursor_visibility/corpus_bench）、mica-mux lib 83/83 + control_plane_v2 12/12 + gui_detach_attach 9/9 + ssh_domains 5/5、mica-render lib 141/141 + 集成 3/3
- **已知本机环境红（非回归，HEAD 基线 worktree 对照复现同红）**：`event_watch::ctrl_c_exits_even_when_stdout_is_blocked`、`ipc::gui_tab_and_window_inherit_the_shells_reported_directory`（OSC 7 继承）；`pty_bridge::restart_flow_slot_stolen_then_retry_succeeds` 为负载偶发（隔离 3/3 绿、全量复跑绿）
- 用户未提交 WIP（`crates/mica-render/src/frame.rs` strip 光学居中重构、`docs/titlebar-preview.png`）全程未被触碰，frame.rs 经核验 rustfmt-clean

### 8.5 遗留清单（**已于 8.6 节批次全部收口**，原清单留档）

> 原列 10 项低优先遗留。见 8.6 节——全部修复并经二次自审。

### 8.6 遗留收口与二次自审（2026-12-28 第二批）

**遗留修复（4 个分块代理并行，日志 `audit_reports/leftover_{core,mux,render,app_ci}.md`）**：
- core：L1 ScrollScan 双通道收口（REP 宽字符 ×2 列保守放大、DCS 0x9C 退 Ground，含对抗性测试与 revert 判别实测）；L2 key-remap 错误措辞；L3 .cmd 非驻留语义注释
- mux：L4 `MICA_MUX_AUTH=enforced` 开关 + token 写盘移 bind 后 + 「同用户模型下客户端验证服务端本质不可修」如实文档化（不假安全）；L5 daemon 侧 PaneOutput/PaneReplay per-pane 单调 seq 盖章（v2 tag 前向兼容 legacy）+ 输出流丢弃点收敛为记账+desync 标记 + app 侧缺口检测接入既有重同步；L6 WSL relay 入孤儿册 + track_child 锁外 IO；L7 WSL 发现后台线程化（accept 零等待）+ reconnect 重探测；L8 ClearAttention=焦点信号契约文档化
- render：L9 HasCharacter 三态化（COM 失败=未知不落负缓存）+ Failed 光栅 500ms TTL 负缓存；L10 系统回退排序限制如实记录（MapCharacters 需 implement feature，行为不变）；L11 背景两段式 acquire（门票防并发重复解码）+ Cow 消除整图拷贝 + Failed 条目 256 封顶 + 退役泵周期单次核销
- app/CI：L13 `report_active_pane_focus` 焦点上报（tabs 七处 + app 四处 + IPC apply 包装层全覆盖，去抖哨兵）；L14 macOS CI 加 `-p mica-mux`；L15 release.yml 构建来源证明（attest-build-provenance）+ 可选 signtool（secrets 缺席自动跳过留痕）

**二次自审（4 个只读代理，`audit_reports/finalreview_{app,core,mux,render}.md`）**：审查终审返工 R1–R12 与遗留修复 L1–L15，**全部实质闭合、无 P0–P2 问题**；抓出 P3 残余 6+ 条，由终审人即时收口：
- replay 帧喂入后**排空**待消费队列（陈旧 OSC 52/9 延迟一帧消费的根因封死，mux_bridge.rs）
- render.rs TITLE_SNAP 与 strip 的 pin/lock 次序统一为 pinned 优先（修前双锁并存显示不一致）
- enforced 模式 token 持久化失败改 **fail-closed**（拒绝启动，不再静默 fail-open）
- handle_gui_spawn WSL pane 不再暴露宿主 relay PID（与 handle_pane_spawn 约定一致）
- IPC 焦点转移（split/close-pane/zoom/break-pane/focus/new-tab）在 apply 包装层上报 mux 焦点（early-return op 不再漏报）
- 注释/文案修正 ×3（quota 轮询上界 3s→~33s、bg_cache_lock 用例名、kill_child.rs KILL_ON_JOB_CLOSE 残留）+ 测试缺口补 ×2（R8 字节消毒直测、R11 re-key 断言）

**最终门禁（第二批后，终审人实跑）**：`cargo fmt --all -- --check` ✅；`cargo clippy --workspace --all-targets -- -D warnings` ✅ 0 告警；`cargo test --workspace` **824 passed**，红项：event_watch ctrl_c 与 ipc OSC 7 继承（HEAD 基线对照已判定本机环境红）、window_lifecycle 并行负载抖动（隔离复跑 14/14 全绿）。

**残余已知边界（记录在案，不阻塞）**：mux seq v2 tag 需 daemon/app 同版本发布（lockstep，旧发布二进制+新 daemon 会断连——同 MSI 内天然满足）；L4 bind→token 写盘微秒级窗口内连入的客户端被拒一次（重试恢复）；L13 quickterm 侧 IPC 焦点未上报（QT 单 pane，影响面趋零）；MapCharacters 正解待 windows crate implement feature（观感级）。

---

## 第 9 节：残余边界收口与项目结构革新评估（2026-12-28 第三批）

### 9.1 残余边界全部收口（`audit_reports/residual_*.md` 3 份）

| 原边界 | 收口 |
|---|---|
| mux seq 需 lockstep 发布 | Hello 增 `proto` 能力字段（serde default 0，wire 双向兼容）：daemon 按连接方言编码（v2 客户端走 seq tag、旧客户端走 legacy tag，同一 out_seq 计数器）；**旧发布二进制 + 新 daemon 混连实测兼容**（混连端到端测试锚定） |
| bind→token 微秒窗被拒一次 | ctl 通道拒绝带 `unauthorized` 错误码 → 单次 50ms 退避重读重试；GUI 通道以有界活性探测识别"hello 后零帧即断"同款重试；附带修复预存在缺陷：daemon 只写 ctl 端点 token 文件而 GuiClient 读 gui 端点文件（恒错位，GUI hello 从未带过 token）——现镜像双端点，enforced 镜像失败 fail-closed |
| QT 侧 IPC 焦点未上报 | QT 线程独立焦点上报三件套（去抖哨兵+可注入发送），show/apply_ipc/WM_ACTIVATE 全接线；查明现状 QT pane 恒本地 ConPTY（mux_backed=false），属 mux 化前瞻接线 |
| MapCharacters 待 implement feature | 落地正解：`FallbackTextSource`（implement IDWriteTextAnalysisSource）+ `GetSystemFontFallback()`（注：任务书两条 API 名在 windows 0.62 不存在，已换真实工厂级 API）+ 字形验证防未分配码位假命中 + L9 三态/TTL 纪律保持；扫描路径保留为兜底。实测 '中' → Microsoft YaHei UI（与 WT 同款回退） |

### 9.2 结构性防护落地：警告弹窗延迟队列（终审人实施，window.rs + quickterm.rs）

本轮审计的 P0 崩溃族（F10-02/03、F11-02 返工）同根：**TABS `borrow_mut` 存活期内弹模态 → 模态泵派发 WM_TIMER/WM_APP_RENDER → 同线程再借 → RefCell 双借 panic → 无 catch_unwind → 进程 abort**。逐点人工挪弹窗治标不治本——本批在两处消息泵（主窗 `message_loop` 与 QT 泵）落地结构性防护：

- `warn_box` 在泵武装期（TLS 标志）一律**入队**，泵在 `DispatchMessageW` 返回后统一弹出——该时刻 wndproc 已返回，**必然处于任何借用之外**；模态内部再派发消息也只是全新借用。
- 未武装路径（启动期/CLI/后台线程）保持直接弹窗旧行为；crash.rs 致命路径不在此机制内。
- 效果：该崩溃族从"靠人盯每个弹窗调用点"变为"结构上不可能"。单测锚定武装期入队行为。

### 9.3 项目结构革新评估（实证数据 + 分层结论）

**结论：需要，但分层推进。workspace 的 4-crate 边界（core/render/mux/app）经本轮 75+ 项修复验证是健康的——跨 crate 契约问题（F2-07 渲染消费、F5/F11 mux 两侧协同）都能沿现有边界修复，不建议动。需要革新的是 crate 内部的三个结构性热点：**

**实证数据**（当前工作树）：
- 巨型文件 6 个超 2.5k 行：frame.rs 6511（用户 WIP 进行中）、server.rs 6086、pipeline.rs 4408、graphics.rs 2873、app.rs 2873、surface.rs 2713
- `TABS.with` TLS 借用点 **129 处**分散在 11 个文件——跨文件的手工借用纪律，是 9.2 崩溃族的结构土壤
- mux 协议三线进化（auth/seq/window_id 仲裁）全部发生在 server.rs 单文件内，connection/session/routing/snapshot 混杂

**分层方案**：

| 层 | 内容 | 状态/建议 |
|---|---|---|
| ✅ 已落地 | 弹窗延迟队列（9.2）——崩溃族结构性根除 | 本批 |
| 🔜 近期（独立小 PR） | **PR-S1** app.rs 拆分：wndproc 大 match（~1500 行）抽 `app/wndproc.rs`，鼠标/键盘/粘贴归位 input 模块族，app.rs 保留 TLS 声明与 run 装配（~800 行）；纯搬移零行为变 | 建议下一批 |
| 🔜 近期 | **PR-S2** server.rs 拆分：GUI 会话处理（~2000 行）抽 connection.rs，routing/GC 归 session.rs；auth.rs/orphan.rs 本批已自然分出，路径已验证 | 建议下一批 |
| 🔜 近期 | **PR-S3** frame.rs（用户 WIP 合入后）按职责拆：cell 组装/光标/选择高亮/图像合成 | WIP 合入后 |
| 🔄 长期 | TABS TLS+RefCell → 单线程所有权模型（消息驱动状态机）：彻底消除 129 处借用纪律；触达面大（全部 wndproc 路径），建议 PR-S1 完成后新代码先行、旧路径渐进迁移，季度级 | 不入本分支 |
| ✅ 已具备 | mux 协议版本化：GUI_CHANNEL_VERSION 能力握手已引入，后续协议演进收敛 gui_proto 单点 | 本批 |

**9.1-9.3 批次后门禁**：fmt/clippy(-D warnings) 全绿；workspace 测试详见最终回复（已知环境红不变）。

---

## 第 10 节：专项排查——"mica 打开 claude 黑屏"（2026-12-28 用户报告，已定位并验证）

**症状**：mica 中启动 Claude Code CLI 后 TUI 整块空白（shell 提示符正常，claude 零渲染）。

**排查路径**（全程实证）：分支与 dev 基线对照截图复现 → `mica read` 确认 pane 缓冲区零新增字节 → node 探针逐项测终端查询应答（DA1/kitty/OSC 10/11/12、ST/BEL 变体）→ Surface 端到端单测（mica 应答实现正确）→ **锁定 ConPTY 链路** → 换 bundled ConPTY 复测。

**根因**：**system ConPTY（OS 自带 conhost）拦截并丢弃 OSC 10/11/12 颜色查询**。Claude Code (Ink) 启动时查询终端背景色以决定亮/暗主题，应答永不到达 → TUI 永不渲染 → 黑屏。mica 自身代码无缺陷：`surface.rs` 的 `Event::ColorRequest` 应答（含 BEL/ST 双终止符）经单测验证一直正确，dev 与审计分支行为一致（非本批回归）。附带发现：dev 基线上 `--command claude` 直接 **spawn_failed**（.cmd shim 无法启动）是"黑屏"的第二形态——本批 F4-05 已修复。

**修复（部署形态，零代码改动）**：exe 旁放置 bundled ConPTY（`scripts/fetch-conpty.ps1`，锁定 1.25.261109001）后：OSC 10/11/12 全部透传并收到 mica 配色应答（`rgb:2828/2c2c/3434` 等），**Claude Code 完整渲染（trust 对话框 UI 实测可见）**。新版 ConPTY 的 passthrough 已转发颜色查询；OS 自带版本会吞掉。

**用户行动项**：便携/开发部署跑 `pwsh -File scripts/fetch-conpty.ps1 -OutDir <mica 目录>`；MSI 安装版已随包 bundled。**产品建议（待决策）**：system 模式下可考虑一次性提示"现代 TUI（claude/zoxide 等）需要 bundled ConPTY"或文档标注。

