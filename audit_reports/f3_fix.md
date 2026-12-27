# F3 修复日志(fix/audit-2026-12)

- 修复依据: `audit_reports/f3.md` + `audit_reports/f3_verify.md`;只修核验 ≥75 分的 F3-01(75)、F3-02(75);F3-03(50,测试锁定意图)按指示不修。
- 改动文件(仅 2 个,符合硬约束):
  - `crates/mica-core/src/config/settings.rs`
  - `crates/mica-core/src/config/palette.rs`
- 未运行 git add/commit;未触碰 frame.rs/docs 及其他并行代理负责的文件。

## F3-01|key-remap 重复/对偶条目 swap 抵消 → 报值错误

- 位置: `settings.rs` `apply_pairs` 的 `key-remap` 分支(原 664-670)+ `key_remap` 字段 doc(settings.rs:141-143)。
- 做法: 采用与现有值错误风格一致的 `err.values.push`(与坏 hex/坏字号/未知主题同通道,fatal 整份保旧,符合 settings.rs:3-4 错误哲学与 `ConfigError` doc "一起返回,一次保存看到全部问题")。判定条件:
  - 同一源修饰位再次出现(`old.from == r.from`,别名 control/option/super/cmd/meta 经 `RemapMod::parse` 归一化后同样命中);
  - 或对偶镜像(`old.from == r.to && old.to == r.from`,即 `ctrl=super` + `super=ctrl` / `win=ctrl` 同一条无序交换边)。
  - 注: 对偶镜像的第二条 `from` 位不同(Win),故必须同时判边,仅判 `from` 不够(首版即因此漏掉对偶,已修正)。
- 空值 `key-remap =` clear 路径不变,清表后重新声明不算重复。
- 命中报错: `key-remap 重复声明同一条 swap(重复/对偶会互相抵消),得 `{value}``;不再静默抵消。
- 测试: `config::settings::tests::key_remap_duplicate_source_mod_is_value_error` —— 单条/不同源位组合 Ok(len=2);精确重复报冲突(断言消息含 key-remap+重复);对偶 `super=ctrl` Err;别名 `control=alt` Err;clear 后重声明 Ok。

## F3-02|palette 值内 token 不 trim → trim 后解析

- 位置: `palette.rs` `apply_pair` 的 `"palette"` 分支(原 46-57)。
- 做法: `idx.trim().parse::<usize>()` + `parse_hex(hex.trim())`(+ 注释说明行级 trim 只在 parse.rs、值内空格此前直接判错并放大为整份配置回退)。错误消息仍回显原始(未 trim)token,便于定位;真非法值(索引越界、色值内部空格、非十六进制位)依旧报错,行为未放宽。
- 测试:
  - `config::palette::tests::palette_pair_tokens_are_trimmed` —— `"0 = #ff5555"` 成功写入槽 0;`"15=#ab cd"`(色值内部空格)仍 Err;
  - `config::settings::tests::palette_spaced_pair_is_not_a_value_error` —— 端到端 `resolve("palette = 0 = #ff5555")` Ok 且槽 0 = #ff5555(放大链消除);`palette = 16 = …` / `#ff 5555` / `#ff55zz` 仍 Err。

## 质量门(逐项通过)

1. `rustfmt --edition 2024 --check` 两改动文件: clean(中间一轮 rustfmt 要求重排 `let duplicated` 链式调用,已按建议格式修正)。
2. `cargo clippy -p mica-core --all-targets -- -D warnings`: 通过,零警告。
3. `cargo test -p mica-core`: 全绿 —— lib 268 passed / 0 failed(含 3 条新测试,首轮 1 失败即上述对偶镜像漏判,修正后通过),集成测试 8 个二进制(agent_control/corpus_bench/cursor_visibility/kill_child/launch_argv/powershell/repo_invariants/stream_invariance)全 ok。无并行代理编译错,未触发等待重试。
