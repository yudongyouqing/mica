# mica-core 遗留项收口日志(audit 8.5 低优先遗留)

- 修复对象:审计报告 8.5 节遗留——F1-02 残余(surface.rs)、F3-01 措辞(settings.rs)、
  F4-05 语义声明(pty.rs),共 3 项。
- 输入:`audit_reports/f1_selfreview.md`(残余 1/2)、`f3_selfreview.md`(瑕疵节)、
  `f4_fix.md`(F4-05)。
- 分支:`fix/audit-2026-12`;修复日期:2026-12-28。
- 改动文件(严格受限):`crates/mica-core/src/surface.rs`、
  `crates/mica-core/src/config/settings.rs`、`crates/mica-core/src/pty.rs`(均为注释/
  上界公式/错误消息级改动 + 内嵌测试)。未执行 git commit/add。
- 未触碰:mica-app / mica-mux / mica-render(frame.rs 为用户 WIP)/ docs / Cargo.toml;
  工作树中 tabs.rs、gui_proto.rs、frame.rs、docs/titlebar-preview.png 的改动系并行
  用户 WIP,与本修复无关。

---

## L1|F1-02 残余:ScrollScan 两处低估通道(surface.rs)

### (a) REP(CSI b) 重复宽字符低估 ≤2× → 按 2 列/次保守放大

**改动**:`ScrollScan::push` CSI final 分支的 REP 上界由 `param/cols + 1`(按 1 列/次)
改为 `param * 2 / cols + 1`(按 2 列/次)。vte 的 `('b', [])` 是对 `preceding_char`
逐次 `handler.input`(vte-0.15 ansi.rs:1562-1570,参数直接用、无钳位),宽字符实占
2 列 + 可能换行——窄屏 + 大参数 + 宽字符前趋时实际折行可达 ~2×param/cols,旧上界
低估 ≤2×。`csi_param` 已饱和于 u16::MAX,×2 无溢出;`cols` 调用点已 `max(1)`。
同步更新 `ScrollScan` 文档注释(推行机制清单 REP 条目)。

- 文件:行 surface.rs:391-401(REP 分支)、:306-307(文档)。
- 测试:
  - 既有 `scroll_scan_counts_explicit_scroll_sequences` 的 REP 断言更新为
    `163*2/80 + 1`(旧值 `163/80 + 1`);
  - 新增行为测试 `rep_wide_char_scrolls_keep_monotonic_epoch_exact`
    (surface.rs:2521):对抗性流——20 列窄屏 + 宽字符(汉)前趋 +
    `\x1b[9000b`,每 feed 实推 900 行(9000 个宽字符每 10 个触发一次底部换行),
    12 feeds × 900 = 10,800 行推送 → evicted 800,**epoch 必须精确等于 10,800**。
  - **判别力 revert 实测**:临时还原 1 列/次公式后该测试失败(epoch 10,456,
    与推演一致),还原修复后通过。

### (b) DCS 体裸 0x9C 后 LF 漏计 → Str 态对 0x9C 同步退出

**改动**:`ScanState::Str` 新增 `0x9C => Ground`。vte 的 DcsPassthrough 态在 0x9C
(ST 的 C1 字节)退出到 Ground(vte-0.15 lib.rs advance_dcs_passthrough),扫描器
旧 Str 态仅 BEL/ESC/CAN/SUB 退出 → DCS 体含裸 0x9C 时扫描器停留 Str 态,其后 LF
上游推行而扫描器计 0(快路径低估通道)。扫描器把 OSC/DCS/SOS/PM/APC 合并进同一
Str 态,而上游仅 DCS passthrough 对 0x9C 退出(OSC/SosPmApc/DCS entry-param 态将其
当普通体内字节原地停留)→ 提前落回 Ground 对那些形态只会**多计**后续 LF,保守
方向安全;对 DCS passthrough 是**精确对齐**。

- 文件:行 surface.rs:416-425(Str 态 0x9C 分支 + 注释)。
- 测试:
  - 既有 `scroll_scan_counts_explicit_scroll_sequences` 补 3 条单元断言:
    `\x1bP1;2|body\x9C\n\n\n` → 3;体内 LF(put 不执行)`\x1bP$q\ncounted-not\x9C\n`
    → 1;合法 `ESC \` 终止路径 `\x1bP1$qbody\x1b\\\n` → 1;
  - 新增行为测试 `dcs_bare_st_then_lf_flood_keeps_monotonic_epoch_exact`
    (surface.rs:2541):对抗性流——每 feed `\x1bP1;1|q\x9C` + 400 个 LF 洪流,
    30 feeds × 400 = 12,000 行推送 → evicted 2,000,**epoch 必须精确等于 12,000**。
  - **判别力 revert 实测**:临时移除 0x9C 分支后该测试失败(epoch 10,075,
    与推演一致),还原修复后通过。

## L2|F3-01 错误消息措辞(settings.rs)

**改动**:同源异目标(`ctrl=super` + `ctrl=alt`,复合为 3-循环、不互相抵消)此前
被第一子句一并拒绝,但消息归因为"重复声明同一条 swap(会互相抵消)"。措辞改为
覆盖两种形态:`"key-remap 同一源位只能声明一条映射(重复/对偶会互相抵消,同源异
目标构成循环),得 `{value}`"`。同步微调:字段文档(settings.rs:141-145,原"同一
条交换边只允许声明一次"与检查实际范围含同源异边不完全一致)、apply 处内联注释
(:669-675)、测试文档注释。行为面(判定子句)零改动。

- 文件:行 settings.rs:141-145、:669-683(消息本体 :680-682)。
- 测试:`key_remap_duplicate_source_mod_is_value_error` 强化——新增同源异目标
  (`ctrl=super` + `ctrl=alt`)的显式断言:Err 且消息含"循环"(按循环归因而非
  抵消归因);原 5 类断言(组合放行 len=2 / 精确重复含"重复" / 对偶 / 别名同源 /
  clear 后重声明)全数保留。

## L3|F4-05 .cmd/.bat 语义声明(pty.rs)

**改动**:纯注释,零行为变化。在 `ShellKind` 枚举文档与 `ShellKind::CmdShim` 包装
分支补语义声明:(1) 交互式 .cmd/.bat shell 经 `cmd.exe /d /c` 运行,/c 下脚本结束
即随 cmd 退出——非驻留宿主,与 Rust std 对批处理的处理同款(驻留语义仅 .ps1 经
`-NoExit` 保持);(2) 已知降级面——exe/shim 路径由 portable-pty 按 CRT 引号规则交
cmd.exe,cmd 自有分词器与 CRT 引号不完全等效,路径含 cmd 元字符(`% " & | < > ^`)
时引号保护可能降级(`%` 引号内仍展开;无空白路径不被引号包裹,`&|<>^` 暴露);
参数侧已由 `cmd_arg_safe` 白名单剔除,路径侧因 `command_from_str` 无 Result 出口
不能整体拒绝,仅声明。

- 文件:行 pty.rs:470-491(枚举文档)、:574-580(CmdShim 分支注释)。
- 测试:无新增(纯注释);既有 `cmd_shim_config_is_wrapped_through_cmd_exe`、
  `cmd_shim_actually_spawns_and_runs` 等全部保持通过。

---

## 质量门结果(2026-12-28,主工作树实跑)

| 门 | 结果 |
|---|---|
| 逐文件 rustfmt(`rustfmt --edition 2024 --check` × 3 个改动文件) | ✅ 全净 |
| `cargo clippy -p mica-core --all-targets -- -D warnings` | ✅ 零告警 |
| `cargo test -p mica-core` | ✅ lib 277 passed / 0 failed / 3 ignored(+2 新测试);agent_control 14、cursor_visibility 1、kill_child 2、launch_argv 3、powershell 3、repo_invariants 3、stream_invariance 8、corpus_bench 0/2 ignored、Doc-tests 0 失败 |

判别力验证:两条新行为测试经 revert 实测在旧公式下必失败(epoch 10,456 / 10,075,
与数学推演逐字一致),修复后精确通过(epoch 10,800 / 12,000)。
