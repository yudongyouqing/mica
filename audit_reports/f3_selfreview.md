# F3 配置系统 自审报告(self-review)

- 审阅对象: `fix/audit-2026-12` 工作树相对 HEAD 的 F3 修复 diff
  (`git diff HEAD -- config/settings.rs config/palette.rs`;keymap.rs 归 F1-03 节,
  其 F3 关联部分亦在此交叉核对)
- 输入: `audit_reports/f3.md`(原始发现)、`f3_verify.md`(交叉核验)、`f3_fix.md`(修复日志)
- 审阅方式: 只读;逐条亲读 diff 前后语义,对 swap 复合代数与 trim/parse 行为独立推演
  (不采信 fix log 与 verify 结论),并核对全部消费点与测试断言
- 审阅日期: 2026-12-28

---

## F3-01|结论: 闭合(附一处错误消息归因瑕疵,行为无碍,列为可选微调)

### 修复是否真正闭合触发链

原触发链 = `apply_pairs` 对 `key-remap` 逐条盲 push(settings.rs:666)→
`KeyRemap::apply`(keymap.rs:42-61)是 swap(对合)→ 重复条目/对偶条目复合为恒等 →
发给 pty 的修饰与未配置时相同,重映射静默整体失效,零报错零日志。

1. **数学判定正确**。每条 remap 是转移(transposition)`(from to)`;两条转移复合为
   恒等 **当且仅当是同一条无序边**。fix 的判定(settings.rs:672-675):
   `old.from == r.from || (old.from == r.to && old.to == r.from)`
   - 第一子句覆盖精确重复(`ctrl=super` ×2:同 from 同 to);
   - 第二子句覆盖对偶镜像(`ctrl=super` + `super=ctrl`:同一无序边)。
   两条原发现触发链(编辑器复制粘贴残留、对偶声明)均命中报错,不再静默抵消 → 闭合。
2. **别名归一化参与判定**: `RemapMod::parse`(keymap.rs:29-37)把 control→Ctrl、
   option→Alt、win/super/cmd/meta→Win,`RemapMod` 派生 PartialEq,结构等值判定
   使 `ctrl=super` + `control=alt` 同样命中(测试断言 ✓)。
3. **不误伤合法组合**: 不同源位组合(`ctrl=super` + `alt=ctrl`)的复合是 3-循环
   (bit 推演: ctrl→super、super→alt、alt→ctrl,非恒等),判定放行(测试断言 Ok
   len=2 ✓)。`key-remap =` 空值 clear 路径不变(:665),清表后重声明不算重复(测试 ✓)。
4. **错误风格一致**: 命中走 `err.values.push`(:677-679),与坏 hex/坏字号/未知主题
   同一 fatal 通道,符合 settings.rs:3-4 的"整份保旧"哲学与 ConfigError"一次看全部"
   约定;字段文档 settings.rs:141-143 同步更新。与 f3_fix 声明一致。
5. **调用面核实**: `apply_pairs` 三处调用(settings.rs:290 默认源 / 361 主题 / 366 用户)
   共享同一检查——默认源 `config/defaults:86` 是 `key-remap =`(空值走 clear,不误报);
   主题文件不含 key-remap(f3.md 全量扫描结论),无跨源误报;每次 resolve 从
   `default_state` 全新构建,无跨调用状态残留。
6. **测试判别力**(`key_remap_duplicate_source_mod_is_value_error`): 断言错误消息含
   `key-remap`+`重复`、对偶 Err、别名 Err、clear 后 Ok、组合 Ok len=2——结构化断言,
   非恒真;且每类恰覆盖判定的一条子句/放行分支。

### 瑕疵(不阻闭合)

**同源异目标**(`ctrl=super` + `ctrl=alt`)被第一子句 `old.from == r.from` 一并拒绝。
推演该复合: (ctrl super)∘(ctrl alt) 是 3-循环(ctrl→super、super→alt、alt→ctrl),
**并不互相抵消**——错误消息"重复声明同一条 swap(重复/对偶会互相抵消)"对这一子例
归因失准(它们既非"同一条 swap"也不抵消),字段文档"同一条交换边只允许声明一次"
(:141-143)与检查的实际范围(含同源异边)也不完全一致。行为面评估: 拒绝本身合理——
同一源位链式两条 swap 语义病态、无合理用户意图,fail-fast 与整体错误哲学一致;
影响仅限措辞精度。若后续微调: 消息改"重复或冲突的 key-remap 声明",或把第一子句
收窄为 `old.from == r.from && old.to == r.to`(代价是放过病态的同源链)。

---

## F3-02|结论: 闭合

1. **修复面精确**: `palette.rs:53-60` — `idx.trim().parse()` + `parse_hex(hex.trim())`;
   错误消息仍回显**原始(未 trim)token**(`得 \`{idx}\``),定位能力不降。
2. **放大链闭合实证**: settings 层端到端测试 `resolve("palette = 0 = #ff5555")` Ok 且
   槽 0 = (0xff,0x55,0x55) → `err.values` 不再因空格风格非空 → 启动不再整份回退出厂
   默认(f3_verify 证实的放大链 app/config.rs:57-80 消费面随之闭合)。
3. **未放宽真非法值**: 色值内部空格(`#ff 5555`)、非十六进制位(`#ff55zz`)、索引
   越界(`16 =`)仍 Err(两条测试均断言)——trim 只吃 token 两侧空白,不吃内部空白。
4. **trim 语义核对**: 行级 trim 只在 parse.rs:48(值外层);值内 split_once('=') 后的
   `idx`/`hex` 现由 Unicode 空白 trim(含 tab/全角空格)覆盖 `palette = 0 = #ff5555`、
   `palette = 0= #ff5555`、值首 tab 等手编形态。`"0 ".parse::<usize>()` 修前必 Err
   (Rust 整数 FromStr 拒空白,f3_verify 实证)——修后链路成立。
5. **其他键无同款问题**: `foreground`/`background`/`cursor-*` 等键值内无第二 `=`,
   外层空格已由 parse.rs 行级 trim 覆盖,不需同改;主题金样本(630 文件无值内空格,
   f3_verify 核实)不受影响;palette.rs 既有测试(bad_values_are_errors 等)无一被破坏。
6. **测试判别力**: palette 层断言精确槽值 `Rgb{ff,55,55}` + 内部空格仍 Err;
   settings 层端到端 Ok + 3 条仍 Err。非恒真。

---

## 引入回归检查(F3)

1. **重复行场景行为变化的方向性**: 由"静默抵消"(用户不可见)变为"启动/热重载整份
   拒绝 + 弹窗指明违规行"(用户可见可修)。与 F3-02"降低整份回退"方向存在表面张力,
   但这是项目统一错误哲学(值错误=致命)且发现原文本就给出"报冲突"为可选修复方向,
   满足"不再静默"的核心诉求;权衡可辩护,不算回归。
2. **错误风格一致性**: 新增错误与同文件 `err.values.push(format!(...))` 家族逐字同构
   (中文消息 + 得 \`{value}\` 回显),无风格漂移。
3. **既有配置兼容**: 单条 remap、多条不同源位、空值 clear 均保持原语义(测试锁定);
   默认源不含重复 key-remap。
4. **未触碰面**: F3 修复未动 keybind/keymap 查找逻辑、theme 选择与 F3-03(按指示不修,
   测试锁定的既定意图)未受影响——`light:MissingTheme` 既有锁定测试仍在全绿集合中。

## 门禁结果(F3)

- `cargo test -p mica-core --lib`:**275 passed / 0 failed / 3 ignored**(含全部 config
  既有测试 + 3 条 F3 新测试;10 条新测试按名过滤单跑全绿)。
- `cargo clippy -p mica-core --all-targets -- -D warnings`:**通过,0 警告**。
