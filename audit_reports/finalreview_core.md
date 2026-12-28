# finalreview_core.md — core 与 CI 终审返工/遗留修复 只读自审(2026-12-28)

- 审查人:终审代理(全新上下文,不采信修复日志,逐条回读当前代码与上游依赖源码)。
- 对象:分支 `fix/audit-2026-12` 工作树——A) 终审返工 R3(pty.rs Job Object 去
  KILL_ON_JOB_CLOSE);B) 遗留修复 L1(surface.rs ScrollScan)、L2(settings.rs 措辞)、
  L3(pty.rs ShellKind 注释)、L14(ci.yml macos `-p mica-mux`)。
- 约束:只读业务代码;唯一写入本文件。
- 上游依赖逐字核对源:`~/.cargo/registry/src/*/vte-0.15.0/src/{lib.rs,ansi.rs}`
  (Cargo.lock 锁定 vte 0.15.0)。

---

## 结论总表

| 项 | 判定 | 一行结论 |
|---|---|---|
| R3 | **闭合** | limit_flags=0 仅成员关系落地正确;kill_child 保留整树收割;句柄关闭/崩溃不连坐;F4-03 孤儿防治与回归测试均成立 |
| L1(a) REP×2 | **闭合** | 上界公式 `2N/cols + 1` 对宽/窄前趋、任意 cols≥1 均为真上界(数学推演通过);新行为测试 epoch 精确断言,判别力经 revert 实测佐证 |
| L1(b) Str 0x9C | **闭合** | 对 vte-0.15 DcsPassthrough 精确对齐(lib.rs:331-334);对 OSC/SOS/PM/APC/DCS entry-param 必为**多计**(保守方向);无新增低估通道 |
| L2 | **闭合** | 判定子句逐字未动(diff 核实);仅消息/文档/测试注释;3-循环语义表述经复合推演证实准确 |
| L3 | **闭合** | 纯注释;`/d /c`、`-NoExit` 仅 .ps1、`cmd_arg_safe` 元字符集、cmd 分词降级面——逐项与代码一致 |
| L14 | **闭合** | YAML 结构正确(纯标量、单 runs-on 无矩阵可破坏);windows job 未动;unix transport 分支在 mux 测试齐备 |
| 门禁 | **全绿** | `cargo test -p mica-core` exit 0(lib 277/0/3 ignored,kill_child 2/2);clippy `-D warnings` exit 0;rustfmt 3 文件 clean |

---

## A|R3 Job Object 去 KILL_ON_JOB_CLOSE —— 闭合

### A1 语义决策落地完整性

- `pty.rs:330-344`:`JoExtendedLimitInformation` 全零化 + `limit_flags = 0`,经
  `SetInformationJobObject(class=9)` 写入;全仓 core 代码无任何
  `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`(0x2000)残置(grep 全仓核实,唯二提及均为
  "无 KILL_ON_JOB_CLOSE" 的否定式注释)。class 常量 9 = JobObjectExtendedLimitInformation
  正确;`#[repr(C)]` 两层结构 x64 布局 144 字节与 winnt.h 一致;`std::mem::zeroed`
  对全零 POD 合法。
- 显式收割链完整:`kill_child` → `kill_and_reap`(pty.rs:830-845)→
  `terminate_tree`(pty.rs:389-404)→ `TerminateJobObject(job, 1)`,BOOL 逐点检查、
  失败 eprintln 带 pid/OS 错误(吞错修复未回退);作业降级(`job=None`)时退化为
  `TerminateProcess` 单进程终止,同样可查结果。
- 不连坐面:`NativeChildGuard::drop`(pty.rs:407-420)仅 `CloseHandle(job/proc)`,
  不终止成员——崩溃/异常退出(析构不运行或仅句柄关闭)不再整树绞杀用户 GUI 程序。
- **一处需明确措辞的语义分界(非缺陷)**:`PtySession::drop`(pty.rs:872-882)仍走
  `kill_and_reap` → 整树显式收割。R3 表述"Drop/崩溃不再连坐"中的"Drop"指
  **Job 句柄的 Drop**(NativeChildGuard;对应崩溃路径),而非 PtySession 的正常关闭
  ——后者是"正常退出路径逐会话显式收割"的设计内行为(代码注释 pty.rs:409-412、
  330-334 一致声明),与 F4-03 孤儿防治不变的要求吻合。文档与实现自洽。
- 降级链齐整:OpenProcess/CreateJobObjectW/SetInformationJobObject/AssignProcessToJobObject
  任一失败均记 stderr 并降级(job=None → 单进程终止),不阻塞会话创建;
  `OpenProcess` 权限含 `PROCESS_SET_QUOTA | PROCESS_TERMINATE`(AssignProcessToJobObject
  契约要求,pty.rs:303-311 注释与实参一致)。

### A2 SetInformationJobObject(limit_flags=0)调用是否必要

- **可跳过**:`CreateJobObjectW(NULL, NULL)` 新建的作业默认限额即为全零
  (JOBOBJECT_BASIC_LIMIT_INFORMATION 默认 0,无任何限额来源可继承),全零
  extended limits 写入在语义上是 no-op,删掉该调用不改变任何行为。
- **现状无害**:写入全零对新作业不可能产生副作用;万一调用失败(实际不可达),
  降级路径正确闭合(job=None + CloseHandle);代价仅每 spawn 一次额外系统调用。
- **保留有自文档价值**:该调用位置正是原 KILL_ON_JOB_CLOSE 的决策点,显式
  全零写明"仅成员关系、有意不设限额",防止后人误加回连坐语义或误以为遗漏。
  **裁定:现状无害,保留或删除均可,不构成返工项;不建议在本分支动它。**

### A3 文档注释一致性

- 一致:struct 文档(pty.rs:281-286)、字段文档(:87-89)、limits 注释(:330-334)、
  Drop 注释(:407-412)、`kill_child` 文档(:820-824)五处互相吻合,均表述为
  "无 KILL_ON_JOB_CLOSE / 仅显式收割 / 残余交孤儿注册表+sweep"。
- **发现一处过时注释(minor,doc-only)**:`crates/mica-core/tests/kill_child.rs:58`
  测试文档仍写 "spawn 即挂入的 Job Object(KILL_ON_JOB_CLOSE)让 kill_child 的
  TerminateJobObject 把它一并收割"——机制描述停在 R3 之前。建议后续小改:
  "Job Object(仅成员关系,无 KILL_ON_JOB_CLOSE)让 kill_child 的 TerminateJobObject
  …"。测试本体逻辑不受影响、仍绿。
- 跨 crate 观察项(不在本审范围,仅备忘):`mica-app/src/app/orphan.rs:25` 头部
  "Job Object 方案评估(未采纳,留设计)"——其 narrowly 指 KILL_ON_JOB_CLOSE 变体,
  该变体确实仍未采纳,表述可辨;但 F4-03 后 core 已有成员关系作业,初读易歧义。

### A4 F4-03 原修复与测试仍成立

- 孤儿防治主链不变:整树收割仍由显式路径承担(kill_child 与 PtySession 正常
  Drop 共用 kill_and_reap),detached/独立控制台孙进程仍在收割覆盖内。
- `crates/mica-core/tests/kill_child.rs::kill_child_kills_detached_grandchild`
  仍覆盖:pid 文件登记 detached 孙进程 → kill_child → 直接子收割轮询 → tasklist
  整字匹配确认孙进程消亡(失败路径 GcKill 兜底清杀)。**实跑 2/2 绿**(含
  `kill_child_terminates_and_reaps`)。

---

## B1|L1(a) ScrollScan REP ×2 保守放大 —— 闭合

- 代码:`surface.rs:398-401` 上界 `(csi_param.max(1) * 2 / cols + 1)`;文档
  `:306-307` 同步。参数累计饱和于 u16::MAX(surface.rs:373-375),×2 于 usize 无溢出。
- 上游核对(vte-0.15.0 ansi.rs:1562-1571):`('b', []) => for _ in 0..next_param_or(1)
  { handler.input(c) }`——参数直接用、无屏宽钳位,`param 0 → 1` 与扫描器 `max(1)`
  一致;宽字符经 `input` 实占 2 列。
- **上界公式推演成立**:N 次 REP 至多产生 `floor((2N + cols - 1)/cols)` 次折行
  (宽前趋最坏;起点任意列已并入 +cols-1 项),而 `floor((2N+cols-1)/cols) ≤
  floor(2N/cols) + 1 ≤ 2N/cols + 1`(整数截断)——对宽/窄前趋、cols≥1(调用点
  `columns.max(1)`,surface.rs:518)均为真上界;每折行至多推 1 行,无其他放大通道。
  按窄前趋(1 列/次)时实际 ≤ N/cols + 1 ≤ 2N/cols + 1,多计方向安全。
- **测试判别力**:`rep_wide_char_scrolls_keep_monotonic_epoch_exact`
  (surface.rs:2541-2557)——20 列屏 + `汉` 前趋 + `\x1b[9000b`,每 feed 精确
  900 次折行(9000 宽字符 ÷ 每行 10 个),12 feeds × 900 = 10,800,断言
  `monotonic_epoch() == 10_800` **精确等值**(修前 1 列/次上界 451 放行快路径 →
  静默钳位 → epoch 停滞,fix 日志 revert 实测 10,456 与推演一致)。单元断言同步
  更新 `163*2/80 + 1 = 5`(surface.rs:2469)。实跑通过。

## B2|L1(b) Str 态 0x9C 退 Ground —— 闭合

- 代码:`surface.rs:416-424`(+ 注释)。上游逐态核对(vte-0.15.0 lib.rs):
  - `advance_dcs_passthrough`:331-334,`0x9C => unhook + Ground`——**精确对齐**,
    扫描器补的正是这条真实低估通道(DCS 体裸 0x9C 后 LF 此前计 0)。
  - `advance_osc_string`:407-436,0x9C 落 `_ => osc_put`——上游**停留**,扫描器
    提前退 Ground → 后续 LF **多计**,保守方向。
  - `SosPmApcString → anywhere`(182、438-448):`_ => ()`——停留 → 多计,安全。
  - `DcsEntry/DcsParam/DcsIntermediate`(257-315):0x9C 落 `_ => anywhere` → `()`
    ——停留 → 多计,安全;`DcsIgnore → anywhere`(163)同理。
  - **无误伤面(低估方向)**:vte 退出字符串类状态的全部出口(BEL[仅 OSC]/
    CAN/SUB/ESC/0x9C[仅 passthrough])扫描器 Str 态全部覆盖(:410-424)——不存在
    "上游已退、扫描器仍留"的新通道。UTF-8 细节:vte 仅在 Ground 态解码 UTF-8
    (`advance_ground`),非 Ground 态看到的是裸字节,故独立 0x9C 字节对 vte 即 ST;
    扫描器无法区分"合法多字节字符的 0x9C 连续字节"(如 U+201C 于 OSC 体内)→
    提前退 Ground → 仍为多计,安全,与代码注释声明一致。
- **多计方向安全性**:上界仅用于快路径准入(surface.rs:537-543)与慢路径 headroom
  (:560);高估只导致更保守的准入/headroom,淘汰记账仍按真实 history 增长精确
  计数(:565-571)——epoch 破坏只来自低估,本改动未引入。
- **测试判别力**:单元 3 条(:2479/:2481/:2484)分别覆盖裸 0x9C 退出后 LF 恢复
  计数(=3)、体内 LF put 不计数(=1)、合法 `ESC \` 路径(=1),均为精确等值断言;
  行为测试 `dcs_bare_st_then_lf_flood_keeps_monotonic_epoch_exact`(:2564-2579)
  ——30 feeds × (DCS 体裸 0x9C + 400 LF),断言 epoch == 12,000 精确等值
  (修前 Str 滞留 → LF 计 0 → 快路径放行,fix 日志 revert 实测 10,075)。实跑通过。

---

## B3|L2 settings.rs 错误消息措辞 —— 闭合

- diff 核实:判定子句 `duplicated = ... old.from == r.from || (old.from == r.to &&
  old.to == r.from)`(settings.rs:675-678)**逐字未动**;改动仅消息本体(:680-682)、
  字段文档(:141-145)、apply 内联注释(:669-675)、测试文档注释——与
  leftover_core.md 申报范围一致。
- 消息语义推演证实:apply 为 swap 复合——精确重复/对偶复合为恒等(抵消);
  同源异目标 `ctrl=super` + `ctrl=alt` 复合 swap(ctrl,super)∘swap(ctrl,alt) =
  3-循环(ctrl→super→alt→ctrl),确不抵消。新消息"(重复/对偶会互相抵消,
  同源异目标构成循环)"对两种病态形态归因均准确。
- 测试强化到位:`key_remap_duplicate_source_mod_is_value_error` 新增同源异目标
  断言(Err 且消息含"循环",按循环归因而非抵消归因);原 5 类断言(组合放行
  len=2 / 精确重复 / 对偶 / 别名同源 / clear 后重声明)全数保留。实跑通过
  (lib 277 passed 内含)。

## B4|L3 pty.rs ShellKind/cmd shim 注释准确性 —— 闭合

- 纯注释(diff 核实零行为变化):枚举文档 pty.rs:470-489、CmdShim 分支 :574-589。
- 逐项核对:(1) `.cmd/.bat` 经 `cmd.exe /d /c`,/c 下脚本结束即随 cmd 退出——
  非驻留,与 Rust std 对批处理的处理同款(std 1.77 起 BatBadBut 加固即经
  `cmd /d /c` 且不留驻宿主),表述准确;(2) 驻留仅 `.ps1` 经 `-NoExit`——
  PsScript 分支(:591-605)实配 `-NoLogo -NoExit -Command`,一致;(3) `/d` 免
  AutoRun(:577)与注释吻合;(4) `cmd_arg_safe` 白名单(:543-550)剔除
  `% " & | < > ^` + NUL/\t/\r/\n,与声明的元字符集一致;(5) 降级面声明(`%` 引号内
  仍展开;无空白路径不被引号包裹故 `&|<>^` 暴露于 cmd 自有分词器)与 portable-pty
  的 CRT 按需引号行为相符,且如实标注"仅声明不修复"(`command_from_str` 无
  Result 出口),未越权改行为。相关测试(`cmd_shim_*`)随 lib 全绿。

## B5|L14 ci.yml macos job 加 `-p mica-mux` —— 闭合

- diff(9 行)与申报一致:macos job 的 clippy(:74)与 test(:75)各追加
  `-p mica-mux`;`cargo fmt --all` 未动;windows job 未动(本就 `--workspace`
  全覆盖,mux 在 Windows 侧防线不变)。
- YAML 结构:两个 step 均为纯标量 run(`-p mica-mux` 无特殊字符,无引号/锚点/
  折叠问题);macos job 为单 `runs-on: macos-latest`、无 matrix,不存在矩阵破坏面;
  顶层结构(on/concurrency/jobs)未触碰。
- 跨平台可行性佐证:mica-mux 集成测试 `control_plane_v2.rs` / `gui_detach_attach.rs`
  均带成对 `#[cfg(windows)]` / `#[cfg(not(windows))]` transport 分支——unix 路径
  在测;首个 macOS 轮次的平台性红已按注释声明的留观项归因(无法本地实证 mac,
  属声明内合理留观)。

---

## 门禁实跑(2026-12-28,主工作树,本审查人执行)

| 门 | 结果 |
|---|---|
| `cargo test -p mica-core` | **exit 0**;lib 277 passed / 0 failed / 3 ignored(含 2 条新行为测试);集成全绿:kill_child 2/2、agent_control、cursor_visibility、launch_argv、powershell、repo_invariants 3/3、stream_invariance 8/8、corpus_bench 0/2 ignored、Doc-tests 0 失败 |
| `cargo clippy -p mica-core --all-targets -- -D warnings` | **exit 0,零告警** |
| `rustfmt --edition 2024 --check`(pty.rs / surface.rs / settings.rs) | **全净** |

---

## 遗留(均为 doc-only,不阻塞)

1. `crates/mica-core/tests/kill_child.rs:58` 测试文档仍提 "(KILL_ON_JOB_CLOSE)"
   ——R3 后机制描述过时,建议随下个 core 小 PR 改为"仅成员关系"表述。
2. (跨 crate 备忘)`crates/mica-app/src/app/orphan.rs:25` 头部"Job Object 方案
   评估(未采纳)"在 F4-03 落地成员关系作业后初读易歧义,narrowly 仍指
   KILL_ON_JOB_CLOSE 变体,可不改。
