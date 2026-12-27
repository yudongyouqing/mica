# F6（传输与 SSH/WSL 域）修复自审报告

- 审查对象: `git diff HEAD -- crates/mica-mux/`（本块授权文件: `domain/ssh.rs`、`domain/ssh_config.rs`、`domain/wsl.rs`、`domain/mod.rs`、`transport/unix.rs` 及对应测试），分支 `fix/audit-2026-12`
- 输入: `audit_reports/f6.md`、`f6_verify.md`、`f6_fix.md`；核验 ≥75 分的 8 条（F6-04/10/11 按决议不修）
- 审查方式: 只读逐行核对修复源码 + 触发链重放推演（ssh argv join 语义、单引号包装、OpenSSH 首到值规则）+ 测试实跑；快照 2026-12-28 02:19（F6 范围文件最后修改于 00:15-00:35，审查期间无并发改动落在 F6 文件上）

---

## 逐条结论

### F6-01｜ssh tier-1 探测脚本被 argv join 重新分词｜闭合

- 修复核实: 新增 `probe_remote_argv(alias, script)`（ssh.rs:160-171）——`--` 之后只给**一个**自带 POSIX 单引号包装的参数 `sh -lc '<entire script>'`；`probe_connect` 改经 `probe_command` 组装。
- 触发链闭合推演: ssh 把 `--` 后 argv 以空格 join 成单串交远端登录 shell 重分词 → 登录 shell 解出 `sh` / `-lc` / 完整脚本（单个带引号词）→ `-c` 操作数即完整多行脚本。PATH 安装与 `MICA_REMOTE_MUX_BIN` override 两分支脚本均含完整探测逻辑，两条失效路径都恢复。
- **单引号包装对脚本内含单引号的处理（任务问点）**: `sh_single_quote` 将内嵌 `'` 转义为 `'\''`——该转义发生在**远端登录 shell 的分词层**（不是 sh -c 内层），join 后的远端串里 `'\''` 由登录 shell 正确解析还原，内层 `sh -lc` 拿到的脚本文本与原脚本逐字节一致。测试用**独立实现**的 `decode_single_quoted` 做编码-解码回环（不依赖编码器自身），并对含 `'`、`"`、多行内容的脚本断言逐字节相等——判别力真实。`build_probe_script_for(Some(bin))` 分支的 bin 路径若含单引号同样经此路径覆盖。
- 残留: 仍未执行真实远端 shell 的端到端断言（审计建议的 `ssh -G`/假 shell 复现 join 行为未做）——但"单参数携带"正是修复本质，argv 形状断言已锁定该本质；join 语义本身已被审计/核验阶段的本机重放证实。

### F6-02｜ssh_raw 远程命令被 join 重排｜闭合

- 修复核实: `build_raw_command` 中 `cmd.arg(format!("sh -c {}", sh_single_quote(&remote)))`（ssh.rs:239-246），删除独立的 `sh`/`-c`/`remote` 三个 argv；裸 `ssh -tt <alias>`（无 cwd/argv）路径不变。
- 单引号处理: `build_raw_remote_command` 生成的内层命令（`cd '/data' && exec 'htop'`）本身含单引号，外层 `sh_single_quote` 再次正确转义；测试重写为断言 alias 后**恰一个**元素、argv 中不存在独立 `sh`/`-c` 词、`decode_single_quoted` 解码回环得 `cd '/data' && exec 'htop'`——逐字节断言，判别力强。
- 触发面说明: 当前仓库内调用方（palette.rs / mux_bridge.rs）对 ssh 域不传 cwd/argv（核验阶段已盘点），属潜伏 API 缺陷修复，修复后外部 ctl 客户端传参语义恢复正确。

### F6-03｜WSL 发现+逐发行版探测串行阻塞启动｜部分闭合

- 闭合面: `discover_wsl_distros_probed` + `probe_distros_parallel`（wsl.rs:104-140）——`std::thread::scope` 每发行版一个线程并行探测、结果保序、panic 丢条目；总时长 ≤ 1 次 `-l -q` + 1 轮并行 probe = **2×3s，与发行版数无关**（原 3(N+1)s）；`domain/mod.rs::new_with_options` 改用新入口，`wsl_distro_domain_info` 改收探测结果。
- **线程安全（任务问点）**: probe 以 `impl Fn(&str) -> bool + Send + Sync` 共享引用分发到 scope 线程（`&P: Send ⇐ P: Sync` 由约束保证）；真实 probe 是函数项天然 Sync；scope 保证 join 全部线程后才返回，无泄漏。测试 `probe_distros_parallel_runs_concurrently_and_preserves_order` 用共享 Mutex+Condvar 会让合（三个 probe 必须同时在途才返回 true；串行执行时前两个 5s 超时返回 false 使断言必败）——对"真并行"判别力强；本机实跑通过。
- **超时预算（任务问点）**: ≤2×3s 成立（list 串行 + probe 并行，各自硬顶 3s kill）。
- 未闭合残留（原发现的两条主害链）: (1) **发现+探测仍在 accept 线程 spawn 之前同步执行**（server.rs `start()` 中 `new_with_options` 先于 accept 线程）——冷启动最坏 ~6s 仍超过 GUI attach 的 3s Snapshot 预算，"冷启动 attach 超时"只是从 3(N+1)s 缓解到 6s 封顶，未消除；(2) `handle_domain_reconnect` 对 WSL 域仍**只翻状态不重跑 probe**（server.rs:2244-2247）——首探被 kill 的 `lossless_reconnect=false` 与"wsl -l -q 超时 → 域不注册"仍无自愈，直到 daemon 重启。审计的"无刷新机制"主体未动。测试不覆盖启动时序与 reconnect 行为。

### F6-05｜ssh_config 不识别 Match 块｜闭合

- 修复核实: `parse_into` 识别 `match` 行 → `current.clear()`（Match 段内 HostName/User/Port 不归属任何已注册别名，宁缺勿错）+ 每文件一次性日志；后续 `Host` 行恢复常规归属；模块文档声明不支持条件求值。
- 测试: 题面用例（`work` 保持 work.example.com/user=None/Port=2222，Match 不产生别名，后续 `later` 正常）+ Match 前置于任何 Host 的用例——两条都直击原缺陷的"静默归并/覆盖"形态，判别力强。
- 边界确认: 危害面与核验一致（真实连接由 OpenSSH 自行解析不受影响，错的只是 Mica 记录的元数据）——修复后元数据从"错"变为"缺"，方向正确。

### F6-06｜Include 不展开 `~`｜闭合

- 修复核实: `home_dir()`（HOME → USERPROFILE）+ `expand_tilde` 三态（`Literal`/`Expanded`/`Unresolvable`）；`~`、`~/…` 按家目录展开后再走既有 join/glob（绝对路径 join 替换语义天然正确）；`~user/…` 与无 home 记日志跳过；直接 include 解析失败补日志（glob 未命中保持静默，属正常语义）；`?` 通配在模块文档标注不支持（审计建议的"支持或标注"取后者）；`parse_into`/`include_file` 内部串 home 参数，公开 API `parse_ssh_config` 签名不变。
- 测试: 五形态 `expand_tilde_shapes` + 假 home 注入的 glob 命中 + 直接文件命中与 `~other/…` 跳过且不遮蔽后续 Host——判别力好，注入式设计避免了依赖真实环境。

### F6-07｜tier-2 ssh -tt 默认无 ServerAlive/ConnectTimeout｜闭合

- 修复核实: `RAW_KEEPALIVE_OPTIONS = [ServerAliveInterval=15, ServerAliveCountMax=4, ConnectTimeout=10]` 追加在用户 `ssh_options` **之后**（ssh.rs:225-232）。
- **覆盖次序（任务问点）**: OpenSSH 对命令行重复 `-o` 取**首到值**——用户选项在前 → 用户同名 `-o` 覆盖默认；空透传时默认生效提供死链检测。专项测试 `raw_command_user_options_precede_defaults_and_can_override` 断言 user_pos < default_pos + 其余默认项在场；`system_transport_raw_command_shape` 断言空透传完整 argv 序列——两向语义都锁定，判别力强。
- 闭合推演: 静默断链（休眠唤醒/换网/NAT 过期）时 ServerAlive 15s×4 → ssh 进程退出 → server tick 的进程退出检测恢复生效（不再永久冻结窗格）。`ConnectTimeout` 只作用于 TCP 连接期，不影响交互式密码提示。
- 小注: ServerAliveCountMax=4 使检测窗口 60s（tier-1 probe 用的是 CountMax=3/45s）——比 tier-1 宽 15s，无害但不一致，可后续统一。

### F6-08｜0x01-0x08 误判帧标签 / 非 UTF-8 横幅硬失败｜闭合

- 修复核实（协议层魔数行方案）: 探测脚本在 `exec "$BIN" proxy --stdio` 之前 `echo "__MICA_MUX_V1__"`（两个分支都有，ssh.rs build_probe_script_for）；客户端 `scan_pre_protocol_lines` 逐行字节读取（`read_until(b'\n')` + 64KiB Take 上限，原始字节返回，lossy 解码仅用于匹配）——见魔数行才进帧模式，见 `__MICA_NO_MUX__` 返回 tier-2，其余一切（BEL、0x01-0x08、非 UTF-8、无换行尾部）按噪声跳行；String 版 `read_line` 的非法 UTF-8 硬失败路径与 `read_one_byte` 首字节判定（0x01-0x08 误判根因）整体移除。
- **对旧版远端的兼容（任务问点）**: **兼容**。魔数由**本地下发的探测脚本**在 exec 之前 echo——不依赖远端 mica-mux 版本；远端是旧版 mica-mux 二进制时，新脚本 echo 魔数后 exec 旧 proxy，客户端照常进帧模式。反向（新远端+旧本地客户端）不存在版本组合问题（本地客户端与脚本同仓同版本发版）。远端 proxy 自身无带外输出。
- 测试判别力: 强——分类矩阵（BEL/0x01-0x08/非法 UTF-8/空行 → Noise；魔数/marker → 正确分类；marker 前置噪声 → Noise）、`Cursor::position` 证明帧流起点恰在魔数行换行后、无尾换行 marker 仍识别、无 marker EOF 是有界 `UnexpectedEof`、64KiB 超限有界 `InvalidData`。
- 残留: 魔数行**之后**到达的登录噪声仍会污染帧流（有界失败，握手 deadline 兜底）——预存在性质，协议层已把最坏面从"任意前置字节可当帧头"收窄到"魔数行后噪声"；FakeTransport 集成测试不经过扫描路径（扫描由单元测试覆盖，两者互补）。

### F6-09｜unix bind 无条件 chmod 父目录｜部分闭合（含 1 项残留安全面；本机不可验证）

- 闭合面: `bind` 先探测父目录存在性——本次新建 → 收紧 0700；已存在且目录名以 `mica-mux` 开头（两默认端点专用目录 `$XDG_RUNTIME_DIR/mica-mux`、`/tmp/mica-mux-<hash>`）→ 仍收紧；已存在的其它目录 → 不动权限 + 日志（transport/unix.rs:29-40 + `is_dedicated_mica_dir`）。默认端点行为不变（任务问点: 名称均以 `mica-mux` 开头，仍收紧）✓。
- 测试: `dedicated_mica_dir_detection` + `bind_tightens_only_fresh_or_dedicated_parents`（新建专用→0700；预建共享 0777→保持；预建 mica-mux-*→收紧 0700）。**注意: unix.rs 仅参与 Unix 构建，本机 Windows 不编译执行，两条测试当前零覆盖，待 Unix CI**（修复日志已如实声明）。
- **残留安全面（本审查新发现）**: 共享父目录场景下父目录不再收紧，但 **socket 文件本身未 chmod**——`UnixListener::bind` 创建的 socket 默认 `0777 & ~umask`（典型 0755，其他用户可 connect）。修复前 0700 父目录顺带挡住了外部用户；修复后 `MICA_MUX_SOCKET=/tmp/foo.sock` 场景下**其他本机用户可以直接连入该 daemon**（原"破坏 /tmp"换来了新的暴露面）。建议后续对新建 socket 文件显式 `set_permissions(0600)`。

### F6-04 / F6-10 / F6-11｜不修（核验 50 档，按决议不修）

- 现状确认: wsl.rs 横幅过滤仍只有英文前缀（F6-04）；`build_wsl_command` env 键名仍无校验（F6-10）；`decode_pane_bytes` 仍双分配拷贝（F6-11）。与决议一致。

---

## 回归检查汇总

1. **F6-03 并行探测线程安全与超时预算**: 约束链完整（Fn+Send+Sync、scope join、panic 降级）；预算 2×3s 成立；会让合测试对"串行即失败"有真实判别力。无回归。启动时序与 reconnect 自愈不在本修复范围（见逐条残留）。
2. **F6-08 魔数行门控对旧版远端兼容**: 兼容——魔数来自本地脚本（客户端与脚本同版本发版），远端旧二进制无感知；`SshChildReader` 去掉 pending 字节重放后，扫描停在行界、缓冲字节直通，帧流起点由 `Cursor::position` 测试锁定。ssh_domains 5/5（含新的 wedged 握手超时测试）实跑通过。
3. **F6-01/02 单引号包装**: 独立 `decode_single_quoted` 回环 + 逐字节 argv 断言；内嵌单引号经远端登录 shell 分词层正确还原。无回归。
4. **F6-07 用户 ssh_options 覆盖次序**: 追加在用户选项之后，OpenSSH 首到值规则下用户覆盖生效——顺序正确且有专项断言。无回归。
5. **F6-05/06**: Match 清 current 不破坏后续 Host；tilde 展开对绝对路径/相对路径/`~user` 三态行为一致。ssh_config 单元测试全绿（lib 83 内含）。
6. **F6-09**: 默认端点行为不变；共享目录场景由"破坏系统目录权限"变为"socket 文件可能对其他用户可连"——见逐条残留，属需跟进的权衡面，非行为回归。

## 门禁（2026-12-28 02:19 快照实测）

- `cargo test -p mica-mux`: **全绿** — lib 83/83（含 F6 全部新增单元测试: probe argv/脚本逐字断言、banner 分类矩阵、tilde/match/include、wsl 并行会让合）、control_plane_v2 12/12、gui_detach_attach 9/9、ssh_domains 5/5（含 `wedged_remote_handshake_times_out_and_domain_recovers_to_idle`）。
- `cargo clippy -p mica-mux --all-targets -- -D warnings`: **通过（exit 0）**。
- `cargo fmt -p mica-mux -- --check`: 通过。
- 说明: F6 修复日志记录的隔离环境验证（HEAD+F6 patch 独立 target dir 全绿）与本审查在当前合并快照上的实测一致；审查期间主工作树曾出现集成测试挂起，经定位为 F5 侧 server.rs 的中途回归（见 f5_selfreview.md F5-08 过程事实），与 F6 文件无关。

## 遗留清单（F6）

| # | 内容 | 建议 |
|---|---|---|
| 1 | F6-03: WSL 发现+探测仍在 accept 线程前同步执行（冷启动最坏 ~6s > GUI attach 3s 预算）；`domain.reconnect` 对 WSL 仍不重跑 probe，lossless_reconnect 永久降级无自愈 | discovery 移后台线程 + reconnect 重跑 `probe_wsl_remote_mux` |
| 2 | F6-09: 共享父目录场景 socket 文件本身未收紧（默认 ~0755，其他用户可连） | 新建 socket 后 `set_permissions(0600)`；unix 测试待 Unix CI 落地 |
| 3 | F6-01/02: 仍无真实 ssh join 语义的端到端断言（FakeTransport 不经过 argv join） | 本地假 shell/`ssh -G` 复现 join 的集成断言 |
| 4 | F6-08: 魔数行之后的登录噪声仍会污染帧流（有界失败） | 可接受；如需彻底，握手期帧解析失败即回退重扫 |
| 5 | F6-07: ServerAliveCountMax=4（60s 窗口）与 tier-1 的 3（45s）不一致 | 统一取值 |
| 6 | F6-05: Match 段内 `Include` 仍会被处理（无害但不严格） | 可选: Match 段内跳过 include |
