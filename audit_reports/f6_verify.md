# F6 传输与 SSH/WSL 域 —— 阶段一发现独立交叉核验报告

核验人: 独立二阶段核验（全新上下文，不采信阶段一结论）。
对象: 分支 dev @ 4076bd6 当前工作树。日期: 2026-12-27。
方法: 逐条回读源码 + 在本机 shell 中**重放** ssh argv join 后远端实际收到的命令串（Git Bash sh/bash 逐字复现远端登录 shell 的分词行为）+ 本机实测 `wsl.exe -l -q`（zh-CN Windows 11 26300, 实测输出 UTF-16LE 无 BOM）+ 实测 GNU `env(1)` 对畸形键的行为。
打分: 100=实锤可达必现; 75=特定条件可触发; 50=理论风险/不可达/卫生项; 25/0=误报。

---

## F6-01｜100｜实锤成立。ssh 把 `--` 后 argv 空格 join 成单串，探测脚本第 1 行 `sh -lc BIN=…` 在子 shell 内赋值即丢；本机重放证实 PATH 安装与 MICA_REMOTE_MUX_BIN 两种探测**永远**返回 NoMux，仅 `~/.local/bin` 安装位存活

**核验证据（源码）**:
- `crates/mica-mux/src/domain/ssh.rs:113-115`: `cmd.arg(alias).arg("--").args(["sh", "-lc", &script])` —— script 是多行字符串作为**一个独立 argv** 传入，无任何引号包装。
- `ssh.rs:279-301` `build_probe_script`: 含内嵌 `\n` 的多行脚本（Rust 字符串续行 `\` 只吞缩进，换行符真实存在）。
- OpenSSH exec 语义: `--` 后所有 argv 以单空格 join 成**一个**远程命令字符串交给远端登录 shell 重新分词。join 后第 1 行 = `sh -lc BIN=$(command -v mica-mux 2>/dev/null)`。
- 测试盲区确认: `tests/ssh_domains.rs:100-148` 仅有 `FakeTransport`；grep 全文件无任何真实 ssh 调用；`ssh.rs:413-435` `system_transport_raw_command_shape` 只断言本地 argv。

**核验证据（本机重放，逐字构造 join 后的远端命令串并交给 sh 执行，PATH 上放置可执行的假 mica-mux）**:

```
=== PATH-installed mux (fake mica-mux on PATH) ===
__MICA_NO_MUX__ yuqi            ← 假 mux 从未被执行，直接打 NoMux 标记
=== MICA_REMOTE_MUX_BIN override ===
__MICA_NO_MUX__ yuqi            ← override 路径同样恒 NoMux
```

与阶段一推理完全一致: 第 1 行 `sh -lc BIN=…` 把赋值留在内层子 shell 后退出；第 2 行 `[ -z "$BIN" ]` 恒真但只救 `$HOME/.local/bin` 安装位；override 分支 `if [ -x "$BIN" ]` 因 BIN 未定义恒假。

**结论**: 必现、零报错、静默降级 tier-2，双层自适应的核心能力（tier-1 无损重连）对 PATH 安装/override 用户全部失效。修复方向（`--` 后只给一个自带引号的单参数）正确。**得分 100。**

---

## F6-02｜75｜成立。join 后 `sh -c` 只吃到第一个词: 本机重放证实 argv 面板秒退、cwd 静默丢失；但多词参数子案例细节有误（实为秒退而非"执行 echo"），且当前随附调用方均不传 cwd/argv（潜伏 API 缺陷而非日常必现）

**核验证据（源码）**:
- `ssh.rs:195-199`: `cmd.arg("sh"); cmd.arg("-c"); cmd.arg(remote);` —— 三个尾部 argv，join 后远端登录 shell 重新分词。`build_raw_remote_command`（ssh.rs:325-350）的引号本身正确，缺陷在调用形态。
- 消费点 `server.rs:2088-2098`: `SpawnRoute::SshRaw` 把 `params.cwd/params.argv` 原样传入。
- 调用方盘点: `mica-app/src/app/palette.rs:353-356` 只发 `{domain_id, mode:"tab"}`（无 cwd/argv → `build_raw_remote_command` 返回 None → 裸 `ssh -tt alias` 不受影响）；`mica-app/src/app/mux_bridge.rs:454-469` GUI spawn 恒 `domain_id: None, argv: None`（local 域）。**仓库内当前无任何调用方对 ssh 域传 cwd/argv** —— 只能由外部 ctl 客户端按协议参数触发。

**核验证据（本机重放 join 后的远端命令串）**:

```
=== (a) argv-only: "sh -c exec 'true'" ===
INNER_SH_EXITED_0        ← 内层 sh 把 exec 当脚本、true 当 $0，无参 exec 是 no-op，子 shell 立即退出 → 面板秒退
=== (b) cwd+argv: "sh -c cd '/tmp' && exec pwd" ===
/c/Project folder/项目/mica   ← cd 在子 shell 内 no-op，pwd 报的是登录 shell 起点，请求 cwd 静默丢失
=== 对照（作者意图的正确单参数形态）===
/c/Users/.../Temp             ← 正确进入 /tmp
=== (c) 多词参数: "sh -c exec 'bash' '-c' 'echo hello'" ===
outer_after=0（什么都没跑: exec no-op 后退出）
```

**与阶段一差异**: (c) 的实际表现是**面板秒退**（`sh -c` 只吃 `exec` 一个词），不是阶段一描述的"执行 echo 且 $0=hello"——重放证明 echo 根本没跑。整体结论（多词参数语义尽毁）不变，但机制描述需修正。

**结论**: 代码形态 100% 错误、一旦有调用方传 cwd/argv 即必现；但当前随附 UI 无触发路径，属"特定条件可触发"的潜伏 API 缺陷。**得分 75。**

---

## F6-03｜75｜成立。WSL 发现 + 逐发行版探测在 accept 线程 spawn 之前串行执行（每调用 ≤3s 硬顶），冷启动慢探测造成 accept 延迟最长 3(N+1)s 与 lossless_reconnect 永久降级；触发依赖冷 VM >3s，非每次启动必现

**核验证据（源码）**:
- `server.rs:833-835`: 两个 listener 先 bind，随后 `DomainRegistry::new_with_options(config.discover_wsl, config.discover_ssh)`；accept 线程在 `server.rs:860`（ctl）与 `891`（gui）才 spawn —— 阻塞窗口属实。
- `server.rs:138` `MuxConfig::default() discover_wsl: true`；`main.rs:32-35` serve 主路径用 default；`tunnel.rs:286-291` in-process fallback 同样用 default（SSH 隧道冷启动亦受影响，属实）。
- `domain/mod.rs:36-38` 串行循环; `mod.rs:118` `wsl_distro_domain_info` 内联 `probe_wsl_remote_mux`（每 distro 一次 `wsl.exe -d … sh -lc`，`wsl.rs:12` 3s 上限，`wsl.rs:135-141` 超时 kill）。
- 无自愈确认: `server.rs:1885-1895` 未注册域 → `unknown domain` 错误; `1896-1915` 已注册 WSL 域 reconnect 仅 `set_state(Connected)`，**不重跑 probe** —— 首探被 kill 的 `lossless_reconnect=false` 持续到 daemon 重启。
- GUI 侧 3s 预算: `mica-app/src/app/mux_bridge.rs:140-145` Snapshot deadline 3s，冷启动窗口 >3s 即 "timed out waiting for mica-mux initial Snapshot"。

**结论**: 链路全部核实。但损害（attach 超时 / lossless 永久降级）只在 WSL VM 冷启动首探 >3s 或 `-l -q` 超时这一定时条件下发生；热启动时探测亚秒级、仅剩亚秒级 accept 延迟。**得分 75。**

---

## F6-04｜50｜部分成立。防线确实只有一条英文前缀 + 无字符集白名单（代码属实），但"幽灵发行版域"的具体触发依赖"exit 0 + 本地化横幅"的 WSL 构建行为——本机 zh-CN 实测无法证实，现代构建无发行版时通常走非零退出码，闸门挡住

**核验证据（源码）**:
- `wsl.rs:35-37`: 过滤仅 `line.starts_with("Windows Subsystem for Linux")`；其后无任何候选名校验即注册（`domain/mod.rs:117-134` 直接 `format!("wsl:{distro}")`, state=Connected, kitty_graphics=true）。防线薄弱属实。
- 上游闸门 `wsl.rs:86-89`: `Some((status, ..)) if status.success()` 才解析 —— 非零退出即整表丢弃。

**核验证据（本机实测，zh-CN Windows 11 26300, WSL 已装 Ubuntu/docker-desktop）**:
`wsl.exe -l -q` → **ExitCode=0**, stdout 48 字节 = UTF-16LE **无 BOM** 的 `Ubuntu\r\ndocker-desktop\r\n`，无任何横幅/表头行。已装发行版场景干净。"未装发行版"场景无法在本机复现，但该路径在已知 WSL 构建中普遍以非零码报本地化错误（走 `_ => return Vec::new()` 闸门），阶段一"部分构建以 exit 0 输出横幅"的说法未给出任何可验证的构建版本，核验未能证实。
- 附带核实: 本机实测输出**无 BOM**，而 `decode_wsl_output`（wsl.rs:52-65）的 UTF-16 启发式要求"多数 code unit 高字节为 0"——纯 CJK 横幅（高字节非 0）会落入 `from_utf8_lossy` 变乱码，阶段一括注的"乱码"风险方向属实；但最终仍被 exit 码闸门挡住（横幅场景 exit 非零）。

**结论**: 代码缺白名单校验是事实、值得加固（属纵深防御）；但"幽灵域"危害链条依赖一个未被证实的 WSL 构建行为，在受测 zh-CN 构建上不可达。**得分 50**（若日后证实存在 exit-0 本地化横幅构建，可上调 75）。

---

## F6-05｜75｜成立。`match` 键落入 `_ => {}`，`current` 不清空，Match 段内 HostName/User/Port 被错误归并进前一个 Host 条目；危害面为元数据错配（真实连接不受影响，实际 ssh 由 OpenSSH 自行解析）

**核验证据（源码）**:
- `ssh_config.rs:81-135`: match 臂仅 `host/hostname/user/port/include`，`match` 落入 `_ => {}`；`current: Vec<usize>`（:72）只在 `"host"` 行 clear（:83）。`Host work` 之后出现 `Match … / User alice / HostName work-alice.internal` 时，两条选项行覆盖 `entries[work]`（后写覆盖先写）——与 OpenSSH 条件语义相反。
- 归并后果写入 `domain/mod.rs:93-114` `ssh_host_domain_info.hostname`，供 domain.list / palette 展示与外部匹配。

**边界修正（比阶段一略轻）**: `probe_connect(alias)` 实际派生 `ssh <alias>`，由真实 ssh 用完整 config（含 Match）解析连接目标——**真实 pane 连接正确**，错的是 Mica 记录的 hostname/user/port 元数据（展示、Conflux/Tailscale 匹配）。危害为静默元数据错误而非连错机器。

**结论**: 解析缺陷确定、条件触发（配置含 Match 块 + 段内带 HostName/User/Port，真实世界常见）、影响可量化为元数据错配。**得分 75。**

---

## F6-06｜75｜成立。`Include ~/.ssh/…` 经 `anchor.join` 变成字面 `<ssh-dir>/~/.ssh/…`，canonicalize 失败后 `continue`，零日志静默丢弃；绝对路径 Include 反而正常，行为不一致；`?` 通配不支持亦属实

**核验证据（源码）**:
- `ssh_config.rs:149-153`: 非 `*` 路径直接 `vec![anchor.join(inc)]`；`~` 开头路径 join 后含字面 `~` 目录组件。
- `ssh_config.rs:154-157`: `canonicalize()` 失败 → `continue`，无任何日志/计数。
- `glob_simple`（:172-196）无 tilde 处理; 且仅 `inc.contains('*')` 才走 glob（:149），`?` 通配落进字面路径分支——阶段一次要点属实。
- 绝对路径 `Include /etc/ssh/…`: `PathBuf::join` 对绝对路径做替换语义，反而成功——不一致行为属实。OpenSSH 官方支持 Include 中 `~` 展开，`Include ~/.ssh/conf.d/*.conf` 是常见写法。

**结论**: 静默功能缺失、条件触发（用户使用 `~`/`?` 写法）、无自察手段。**得分 75。**

---

## F6-07｜75｜成立。tier-2 `ssh -tt` 默认无任何 keepalive（仅 `-tt` + 空的 `ssh_options`），server 侧 tick 只认进程退出；静默断网时窗格永久冻结。4bab12d 的保活修复确实只覆盖 tier-1 探测与 WSL，raw 层漏修

**核验证据（源码）**:
- `ssh.rs:188-193`: `CommandBuilder::new("ssh"); cmd.arg("-tt"); for opt in &self.ssh_options …`；`SystemSshTransport::default()`（ssh.rs:81-86）`ssh_options` 为空，全仓 grep 无任何构造点填入 options（生产路径即空）。
- 对照 tier-1 已修: `ssh.rs:90-94` 探测命令带 `ConnectTimeout=5 / ServerAliveInterval=15 / ServerAliveCountMax=3`。
- server 侧 `tick_once`（server.rs:946-957）仅 `try_wait()` 进程退出驱动 `pane_exited` / `domain_lost`（:967-974）；TCP 半开时 ssh 进程不退出 → 无事件、无重连，窗格冻结至手动关闭，属实。

**结论**: 鲁棒性缺口真实，触发条件为休眠唤醒/换网/NAT 过期等静默断链场景（raw 面板存活期间）；非日常必现。修复方向（默认追加 `-o ServerAliveInterval=15 -o ServerAliveCountMax=3`）合理。**得分 75。**

---

## F6-08｜75｜成立。噪声扫描把 0x01-0x08 首字节（含 BEL）当 TunnelFrame 标签（标签空间恰为 0x01-0x08），String 版 `read_line` 遇非 UTF-8 直接报错；可达性依赖远端登录期噪声（profile/MOTD 输出控制字节或非 UTF-8），失败有界

**核验证据（源码）**:
- `tunnel.rs:29-36`: TAG_HELLO=0x01 … TAG_MUX_MSG=0x08，标签空间与噪声判定区间完全重合。
- `ssh.rs:165-171`: `(0x01..=0x08).contains(&first)` → 直接返回 `Mux`，首字节交 `SshChildReader` 重放；若该字节实为横幅噪声，后续字节流进 `read_tunnel_frame` 按错误 tag/长度解析 → 握手失败或 deadline 超时，链路推断成立。
- `ssh.rs:149`（`peek.read_line(&mut line)`）与 `:174`（`read_line(&mut skip)`）为 `String` 版 → 非法 UTF-8 返回 `InvalidData`，probe 直接 Err——"非 UTF-8 横幅 = 硬失败"属实。
- 失败有界: probe Err / 握手失败均走 `connect_timeout_ms` 兜底，不挂死（阶段一同样认定）。

**边界注记**: 当前因 F6-01，PATH 安装远端不会真正 exec mux，横幅噪声只在 marker 行之前出现；0x01-0x08 误判的最坏路径（假 Mux）主要打击 `~/.local/bin` 安装位 + profile 输出控制字节的组合。条件触发、有界失败。**得分 75。**

---

## F6-09｜75｜成立。unix bind 对 endpoint 父目录无条件 `chmod 0700`；默认端点父目录专用（不受影响），仅 `MICA_MUX_SOCKET` 显式指向共享目录时造成破坏；unix.rs 不参与 Windows 构建，无跨平台影响

**核验证据（源码）**:
- `transport/unix.rs:26-31`: `create_dir_all(parent)` 后无条件 `set_permissions(parent, 0o700)` —— 不区分目录是否本次新建，属实。
- `endpoint.rs:110-122`: 默认端点 `$XDG_RUNTIME_DIR/mica-mux/ctl.sock` 或 `/tmp/mica-mux-<hash>/ctl.sock`，父目录均为专用目录，收紧无害——阶段一"默认端点不受影响"的边界判定正确。
- `endpoint.rs:22-29`: `MICA_MUX_SOCKET` 任意覆盖 → `MICA_MUX_SOCKET=/tmp/foo.sock` 即 `chmod 0700 /tmp`，多用户机上破坏其它进程访问，危害描述成立。
- unix.rs 仅 `#[cfg(unix)]` 参与构建（模块级条件编译），Windows 生产无此路径。

**结论**: 真实缺陷但需运维显式 override 到共享目录才触发；默认部署安全。**得分 75。**

---

## F6-10｜50｜部分成立。仅 `-` 开头键确实致命（本机实测 GNU env rc=125，面板启动即死）；但 `=` 含键与空键实测**无害**（rc=0，GNU env 静默接受），阶段一两项过度陈述；且当前无任何随附调用方向 WSL 面板传 env，属潜伏加固项

**核验证据（源码）**:
- `wsl.rs:220-226`: 循环仅拦 `MICA_PANE_ID`，`cmd.arg(format!("{k}={v}"))` 无键名校验; `server.rs:1942-1953` RPC 侧同样只拦 MICA_PANE_ID。属实。

**核验证据（本机实测 GNU env）**:

```
env -o=x true  → env: unknown option -- o   rc=125   ← 致命: 面板启动即死，属实
env =v true    → rc=0                                  ← 空键无害（静默忽略），阶段一"启动即死"不成立
env A=B=C true → rc=0                                  ← 含=键无害（A="B=C"），"语义错乱"过度陈述
```
（busybox env 可能对 `=v` 报错，但主流发行版为 GNU coreutils。）

**调用方盘点**: palette OpenDomain（palette.rs:353-356）不带 env；GUI spawn 恒 local 域（mux_bridge.rs:453-460，extra_env 走 local 的 `CommandBuilder::env` 安全路径）；ctl 面板为当前用户 DACL 的本地信任面。**当前仓库内无触发路径。**

**结论**: `-` 键致死机制属实但属潜伏 API 加固项；非 `-` 键的两项危害为误报级。**得分 50。**

---

## F6-11｜50｜成立但属卫生项。`decode_pane_bytes` 对每帧 payload 再 `to_vec` 一次（第二次堆分配 + 全量 memcpy），三类最热帧全部命中；纯性能损耗、无功能影响

**核验证据（源码）**:
- `gui_proto.rs:264` `read_raw_frame`: `vec![0u8; len]` 零初始化分配（大帧多付一遍 memset）；`:271-281` `decode_pane_bytes`: `payload[8..].to_vec()` 第二次分配 + 全量拷贝。
- 调用点核实: `TAG_G2M_INPUT`（:405）、`TAG_M2G_REPLAY`（:573）、`TAG_M2G_OUTPUT`（:577）全部经过该函数——正是 PTY 字节流最热三帧。`:21` `PANE_REPLAY_RING_BYTES = 512 KiB`，replay 帧峰值瞬时 ≈1 MiB 分配，算术属实。
- 修复可行: payload 由值传入且仅取 pane_id + 尾部，`drain(0..8)` 原地移位即可零新分配——阶段一修复方向正确。

**结论**: 损耗确定发生、可量化，但为纯性能卫生项（无任何正确性/安全后果），按评分标准归卫生档。**得分 50。**

---

## 汇总表

| ID | 阶段一定级 | 核验得分 | 结论一句话 |
| --- | --- | --- | --- |
| F6-01 | Required | **100** | 实锤: 本机重放证实 PATH/override 探测恒 NoMux，tier-1 仅剩 ~/.local/bin 存活；测试全走 FakeTransport 零覆盖 |
| F6-02 | Required | **75** | 成立: 重放证实 argv 秒退/cwd 丢失；多词参数细节修正（实为秒退非错跑 echo）；当前随附调用方不传 cwd/argv，潜伏 API 缺陷 |
| F6-03 | Required | **75** | 成立: 发现+探测串行阻塞 accept 属实、reconnect 不重跑 probe 属实；损害依赖冷 VM >3s 的定时条件 |
| F6-04 | Required | **50** | 防线薄弱属实（仅英文前缀、无白名单），但 exit-0 本地化横幅构建未被证实；本机 zh-CN 实测已装发行版场景干净、无发行版走非零退出闸门 |
| F6-05 | Required | **75** | 成立: Match 段选项静默归并前一 Host；危害修正为元数据错配（真实连接由 OpenSSH 自行解析，不受影响） |
| F6-06 | Required | **75** | 成立: `~` 不展开静默丢弃、绝对路径反而正常（不一致）、`?` 通配不支持，均属实 |
| F6-07 | Required | **75** | 成立: raw 层无默认 keepalive、tick 只认进程退出、4bab12d 未覆盖 raw，均属实；触发依赖静默断链场景 |
| F6-08 | Required | **75** | 成立: 0x01-0x08 与帧标签空间重合、read_line 非 UTF-8 硬失败属实；可达性依赖远端 profile/MOTD 噪声，失败有界 |
| F6-09 | Required | **75** | 成立: 无条件 chmod 父目录属实；默认端点父目录专用不受影响，仅 override 指向共享目录时触发；unix 独有 |
| F6-10 | Required | **50** | 部分成立: `-` 键实测 rc=125 致命属实，但 `=`/空键实测无害（阶段一两处过度陈述）；当前无调用方触发，属加固项 |
| F6-11 | Required | **50** | 成立但卫生项: 双分配+memcpy 确定发生（含 512KiB replay 帧），纯性能损耗无功能后果 |

**统计**: 核验 11 条。得分 ≥75: **8 条**（F6-01/02/03/05/06/07/08/09）。50 档: 3 条（F6-04/10/11）。误报（25/0）: 0 条。
**与阶段一的实质分歧**: (1) F6-02(c) 子案例机制描述有误（实为秒退）; (2) F6-04 触发条件不可证实，降为加固项; (3) F6-10 三个危害子项中两个实测无害，降为加固项; (4) F6-05 危害面收窄为元数据错配; (5) F6-11/F6-10 按"卫生项"标准归 50 档而非 Required 实锤档。其余 7 条（01/02/03/06/07/08/09）与阶段一定性一致。
