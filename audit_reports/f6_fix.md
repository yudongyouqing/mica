# F6 传输与 SSH/WSL 域 —— 修复日志

分支: `fix/audit-2026-12`。修复范围: 核验 ≥75 分的 8 条（F6-01/02/03/05/06/07/08/09）。
F6-04 / F6-10 / F6-11（核验 50 档）按指示不修。

改动文件（严格限定在授权范围内）:
- `crates/mica-mux/src/domain/ssh.rs`（F6-01/02/07/08）
- `crates/mica-mux/src/domain/ssh_config.rs`（F6-05/06）
- `crates/mica-mux/src/domain/wsl.rs` + `crates/mica-mux/src/domain/mod.rs`（F6-03）
- `crates/mica-mux/src/transport/unix.rs`（F6-09）

未触碰 server.rs / gui_proto.rs / tunnel.rs / snapshot.rs / endpoint.rs / client.rs / main.rs
及任何 mica-mux 之外的文件（frame.rs 与 docs/titlebar-preview.png 为用户 WIP，未动）。
未执行 git add / git commit。

---

## F6-01（100）SSH tier-1 探测脚本被 ssh argv join 重新分词

**修复**: `SystemSshTransport` 新增 `probe_remote_argv(alias, script)` —— `--` 之后只给
**一个**自带 POSIX 单引号的参数: `sh -lc '<entire script>'`（`sh_single_quote` 包装）。
`probe_command()` 用它组装探测命令，`probe_connect` 改走该函数。远端登录 shell 重新分词后
`sh -lc` 拿到的 `-c` 操作数即完整多行脚本，PATH 安装与 `MICA_REMOTE_MUX_BIN` 两条探测路径
恢复有效。

**测试**:
- `probe_remote_argv_carries_script_as_one_quoted_argument` —— 断言 `--` 后恰 1 个参数、
  形如 `sh -lc '…'`，且用独立实现的 `decode_single_quoted` 解码回原脚本逐字节相等。
- `probe_script_override_branch_also_announces_magic_before_exec`（override 分支脚本逐字断言）。

## F6-02（75）ssh_raw 远程命令同样被 join 重排

**修复**: `build_raw_command` 里远程命令改为单参数携带:
`cmd.arg(format!("sh -c {}", sh_single_quote(&remote)))`，删除 `sh`/`-c`/`remote` 三个独立
argv。裸 `ssh -tt <alias>`（无 cwd/argv）路径不变。

**测试**: `system_transport_raw_command_shape` 重写 —— 断言 alias 之后恰一个
`sh -c 'cd '\''/data'\'' && exec '\''htop'\'''` 元素、argv 中不存在独立的 `sh`/`-c` 词、
`decode_single_quoted` 解码回 `cd '/data' && exec 'htop'`。

## F6-03（75）WSL 发现 + 逐发行版探测串行阻塞 daemon 启动

**修复**: `wsl.rs` 新增 `discover_wsl_distros_probed()`（发现 + 探测一条龙）与
`probe_distros_parallel()`——`std::thread::scope` 每发行版一个线程并行探测，结果保序。
总时长有界: ≤ 1 次 `-l -q` + 1 次 probe 轮（最坏 2 × 3s），与发行版数无关（原先 3(N+1)s）。
`domain/mod.rs::new_with_options` 改用新入口；`wsl_distro_domain_info(distro, has_remote_mux)`
签名改为接收探测结果。探测 panic 时丢弃该条目（探测本就 best-effort）。

**测试**: `probe_distros_parallel_runs_concurrently_and_preserves_order` —— 共享
Mutex+Condvar 会合计数，三个 probe 只有同时全部在途才返回 true（串行执行 5s 超时判假），
并断言输出保序。（本机 rustc 1.98 无 `Barrier::wait_timeout`，故用 Condvar 实现。）

## F6-05（75）ssh_config 不识别 Match 块，段内选项错误归并前一 Host

**修复**: `parse_into` 识别 `match` 行: 清空 `current`（Match 段内 HostName/User/Port 不归属
任何已注册别名——宁缺勿错），每文件首条 Match 打一条
`[mica-mux] ssh_config: options inside \`Match\` block(s) are skipped…` 日志。模块文档声明
不支持条件求值。后续 `Host` 行恢复常规归属。

**测试**:
- `match_block_options_do_not_leak_into_previous_host` —— 题面用例: `work` 保持
  work.example.com / user=None / port=2222，Match 块不产生别名，后续 Host 正常。
- `match_block_before_any_host_does_not_break_parsing` —— Match 前置于任何 Host 时解析不破坏。

## F6-06（75）Include 不展开 `~`

**修复**: 新增 `home_dir()`（HOME → USERPROFILE）与 `expand_tilde(path, home)` 返回
`TildePath::{Literal, Expanded, Unresolvable}`: `~`、`~/…` 按家目录展开；`~user/…` 与无家目录
场景记日志跳过（`[mica-mux] ssh_config: cannot expand include path …`）。展开后再走既有
join/glob（绝对路径 join 替换语义天然正确）。直接 include 解析失败也补了日志（glob 未命中
保持静默，属正常）。`parse_into`/`include_file` 内部串入 `home` 参数（公开 API
`parse_ssh_config` 签名不变），测试可直接注入假家目录。

**测试**:
- `expand_tilde_shapes` —— `~`、`~/x`、`~bob/x`、无 home、普通路径五类形态。
- `include_with_tilde_glob_expands_against_home` —— `Include ~/.ssh/conf.d/*.conf` 注入假
  home 后命中。
- `include_with_tilde_direct_file_and_unresolvable_user` —— 直接文件 include 命中、
  `~other/…` 跳过且不遮蔽后续 Host。

## F6-07（75）tier-2 `ssh -tt` 默认无 ServerAlive/ConnectTimeout

**修复**: 新增 `RAW_KEEPALIVE_OPTIONS = ["ServerAliveInterval=15", "ServerAliveCountMax=4",
"ConnectTimeout=10"]`，`build_raw_command` 在用户 `ssh_options` **之后**追加（OpenSSH 取先到
值 → 用户同名 `-o` 覆盖默认，空透传时仍有死链检测）。静默断链时 ssh 进程会退出，server
侧 tick 的进程退出检测恢复生效（不再永久冻结窗格）。

**测试**:
- `raw_command_user_options_precede_defaults_and_can_override` —— 用户
  `ServerAliveInterval=5` 位于默认副本之前（覆盖语义）+ 其余默认项在场。
- `system_transport_raw_command_shape` 覆盖空透传时的完整默认 argv 序列。

## F6-08（75）噪声扫描把 0x01-0x08（含 BEL）当帧标签 / 非 UTF-8 横幅硬失败

**修复**（协议层魔数行方案，客户端与脚本同源发版、无兼容窗口）:
- 探测脚本在 `exec "$BIN" proxy --stdio` 之前先 `echo "__MICA_MUX_V1__"`（两个分支都有；
  已实测 sh/bash 在 exec 前 flush echo 输出）。新常量 `MUX_MAGIC_LINE`。
- 客户端扫描改为逐行字节读取: 新 `read_banner_line`（`read_until(b'\n')` + 64 KiB Take 上限，
  原始字节返回）、`classify_banner_line`（lossy 解码仅用于匹配）、`scan_pre_protocol_lines`:
  见魔数行才进帧模式（`SshChildReader` 不再需要 pending 字节重放，已简化），见
  `__MICA_NO_MUX__` 返回 tier-2，其余一切（BEL、0x01-0x08、非 UTF-8、无换行尾部）都是噪声
  跳行。`read_line`（String 版）非 UTF-8 硬失败路径被整体移除。
- 删除原 `read_one_byte` 首字节判定（0x01-0x08 误判根因）。

**测试**:
- `classify_banner_line_matches_magic_marker_and_noise` —— BEL/0x01-0x08/非 UTF-8/空行皆
  Noise，魔数与 marker 正确分类。
- `banner_scan_skips_noise_and_enters_frame_mode_at_magic` —— 多行噪声（含 NUL、非法 UTF-8、
  控制字节）后进帧模式，且 `Cursor::position` 证明帧流起点恰在魔数行换行之后。
- `banner_scan_finds_no_mux_marker_after_noise` —— 噪声后 marker 带出 hostname。
- `banner_scan_tolerates_line_without_trailing_newline_then_eof` —— 无尾换行 marker 仍识别；
  无 marker EOF 是有界 `UnexpectedEof`。
- `banner_scan_rejects_oversized_line` —— 超 64 KiB 无换行按 `InvalidData` 有界失败。

## F6-09（75）unix bind 无条件对 endpoint 父目录 chmod 0700

**修复**: `transport/unix.rs::bind` 先探测父目录是否已存在: 本次新建 → 收紧 0700；已存在且
目录名以 `mica-mux` 开头（默认端点专用目录 `$XDG_RUNTIME_DIR/mica-mux` 与
`/tmp/mica-mux-<hash>`）→ 仍收紧；已存在的其它目录（如 `MICA_MUX_SOCKET=/tmp/foo.sock` 的
/tmp）不动权限并打一条 `[mica-mux] not tightening permissions …` 日志。新增
`is_dedicated_mica_dir` 判定。

**测试**（unix.rs 仅参与 Unix 构建，本机 Windows 不编译执行，待 Unix CI 覆盖）:
- `dedicated_mica_dir_detection` —— 专用/共享目录名判定。
- `bind_tightens_only_fresh_or_dedicated_parents` —— 真实 bind 三个场景: 新建专用目录 →
  0700；预建共享目录 0777 → 保持 0777；预建 `mica-mux-*` 目录 → 收紧 0700。

---

## 质量门

- `cargo fmt --all` — 通过（2026-12-28，含对本次改动 3 个文件的格式化落地）。
- `cargo clippy -p mica-mux --all-targets -- -D warnings` — 见下方「门禁记录」。
- `cargo test -p mica-mux` — 见下方「门禁记录」。

### 门禁记录（2026-12-28）

- 首轮 clippy: 本任务 5 个编译错误（wsl.rs probe 闭包 Send/move、ssh.rs ProbeScan Debug、
  切片断言、argv_of 传引用），已全部修复；随后 2 个测试断言错误
  （classify 有损解码前置噪声应为 Noise、override 断言比较对象写错）也已修复。
- 另一代理同期在改 `mica-mux/src/{server,gui_proto,client,auth}.rs` 与 `orphan.rs`
  （`token` / `authorized` / `exited_at` / `is_focused` 字段、orphan records），其**中间态**
  使整 crate 编译/clippy 失败（错误位置全部位于其文件，最终快照: auth.rs ×2、orphan.rs ×3、
  server.rs ×1；本任务 5 个文件零错误零警告）。已按指示多次重试。

### 隔离环境对照（排除并发干扰的权威验证）

主仓库集成测试与另一代理的在途改动/并发测试运行互相干扰（其 gui_detach_attach 测试进程
挂起 45 分钟以上；主仓库内 ssh_domains 首测、control_plane_v2 首测均在无我的代码路径的
流程上挂起）。为隔离验证，用 `git archive HEAD` 导出干净基线，**仅应用本任务 5 文件的
patch**，使用独立 `CARGO_TARGET_DIR` 在静默环境验证:

| 门禁 | 基线(HEAD) | 基线 + 本任务 patch |
| --- | --- | --- |
| `cargo fmt --all -- --check` | — | **通过 (exit 0)** |
| `cargo clippy -p mica-mux --all-targets -- -D warnings` | — | **通过 (exit 0，全绿)** |
| `cargo test -p mica-mux --test ssh_domains` | 4/4 (2.21s) | **4/4 (2.02s)** |
| `cargo test -p mica-mux --test control_plane_v2` | — | **10/10 (7.11s)** |
| `cargo test -p mica-mux --lib`（主仓库,含对方 WIP 编入） | — | **81/81 通过** |
| `cargo test -p mica-mux`（完整套件,隔离树） | — | **全绿 exit 0**: lib 64 + control_plane_v2 10 + gui_detach_attach 5 + ssh_domains 4 |

结论: 本任务的修复与测试在干净树上 fmt/clippy(-D warnings)/集成测试全绿；主仓库当前
门禁红灯完全来自另一代理在途文件（clippy 6 处 lint）与其挂起的测试进程，与本任务改动
无关（其服务器 WIP 下 `close_non_conflux_…` 与 ssh_domains 首测挂起，同一测试在
基线+本 patch 下秒级通过）。

### 最终确认（各代理完成后，2026-12-28）

- `cargo test -p mica-mux --lib` — **83 passed / 0 failed / exit 0**（含本任务全部新增测试，
  以及其余代理完成后新增的测试）。
- 已清理两枚残留挂起的测试进程（gui_detach_attach / control_plane_v2 孤儿进程，
  占锁 target\debug 下的 exe，会令下一次 `cargo test` 报 LNK1104），进程表已清空。
- 隔离树（HEAD+本任务 patch）此前已验证: fmt --check 通过、clippy -D warnings 全绿
  exit 0、完整测试套件全绿（lib 64 + control_plane_v2 10 + gui_detach_attach 5 +
  ssh_domains 4）。
