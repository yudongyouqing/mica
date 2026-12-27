# F4 PTY/IPC/更新原语 审计发现独立交叉核验

- 核验对象：`audit_reports/f4.md` 全部 6 条 Required 发现。
- 核验方法：阶段一结论一律作"待证伪假设"，逐条亲读主责源码（mica-core `{pty,ipc,update}.rs`，dev @ 4076bd6 工作树）、依赖源码（`~/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/portable-pty-0.9.0`、`shared_library-0.1.9`，版本经 Cargo.lock 锁定 0.9.0/0.1.9）、向上追调用方（mica-app tabs/quickterm/lifecycle/ipc/update/orphan、mux_cli、wix 打包、release.yml）。
- 核验日期：2026-12-27。只读核验，未修改任何业务代码。

---

## F4-01｜75｜属实——协议确无版本协商；错路由方向（新客户端+老服务端）在版本并存下确定性触发，反方向 fail-safe

**核验证据**（全部亲读）：
1. `crates/mica-core/src/ipc.rs:153-217` `IpcRequest`、`ipc.rs:348-358` `IpcResponse`：结构体无任何版本字段，无 `deny_unknown_fields`，全部扩展字段 `#[serde(default)]`；全文件无 hello/握手 op（`is_known_op` 集 15 个 op，无协商类）。阶段一定位准确。
2. 服务端首帧即按当前结构体反序列化：`crates/mica-app/src/app/ipc.rs:171-203 read_request` 直接 `decode_frame::<IpcRequest>`，无版本探测。确认。
3. 老 server + 新 client 方向：serde 默认忽略未知字段是语言级事实——`window_id`（ipc.rs:212-216）被老服务端静默丢弃、按 legacy 路由应答 `applied`。坏方向属实。
4. 老 client + 新 server 方向 fail-safe：`ipc.rs:516-535` 测试 `legacy_fields_still_parse_but_id_required` 锁定缺 `id` 即 `BadJson`；且现网 v1.4+ 客户端均带 id，"协议版本化"注释名不副实但不构成坏方向。确认。
5. 版本并存场景真实性：管道名仅含用户名（app/ipc.rs:47-61），无版本分量；更新蹦（app/update.rs:308-348）只等**发起更新的进程** PID 退出即 msiexec，运行中的其他旧版实例/mux 守护（仅 eprintln 警告）可存活到更新完成后，与 PATH 上新 CLI 构成新旧混连。本仓库"已安装版 + dev 构建并存"为既定工作流（memory 在案）。触发条件真实可达。

**结论**：发现成立。后果有界（错窗口投递 + 假 `applied`，无内存安全问题），需版本偏斜这一特定前置，故 75 非 100。

---

## F4-02｜100｜实锤——exit code 259 使 `try_wait` 永困 `Ok(None)`，`exit 259` 一条命令必现，无环境前置

**核验证据**（三层逐环亲读）：
1. 依赖层：`portable-pty-0.9.0/src/win/mod.rs:26-39` `WinChild::is_complete` 与阶段一引文逐字一致——`GetExitCodeProcess` 成功且 `status == STILL_ACTIVE`（winapi 常量 = 259）返回 `Ok(None)`；`res == 0`（调用失败）同样折叠 `Ok(None)`。两个变体（退出码 259 / GetExitCodeProcess 失败）都永久假活。确认。
2. 透传层：`crates/mica-core/src/pty.rs:424-429` `try_wait` 对 `Box<dyn Child>` 直通 `child.try_wait()`，无任何补偿。确认。
3. 消费层：`crates/mica-app/src/app/tabs.rs:140-161 poll_exits`（1s 轮询，`t.exited.is_none() && Ok(Some(st))` 才置位并 publish `PaneExited`）；Quick Terminal 同构（`quickterm.rs:723-740`，定时器 id 6）。`t.exited` 的消费方（render.rs:396/560 退出横幅、quickterm.rs:642/1104、window_ipc.rs:308 `mica list` 的 `exited` 列）全部依赖该位。无旁路救援：全仓仅 keyboard_tests.rs:216 引用 `RecvEvent::Closed`，读通道断开不回写 `exited`。
4. 必现性：pane 内 shell 进程以 259 退出（powershell 提示符敲 `exit 259` / cmd `exit 259`）即设置进程退出码 259，无任何环境前置，100% 复现"pane 永困未退出态：无 PaneExited、无横幅、无重开入口、输入静默失败"。

**结论**：发现成立且达最高档——依赖源码、透传、消费三层链路完整验证，触发条件用户一条命令即可达成且结果确定。

---

## F4-03｜75｜属实——无 Job Object、kill 仅覆盖直接子进程、kill 错误双重吞错，全部依赖源码核实；但"孙进程存活"与主流终端语义一致，修复属语义变更，扣至 75

**核验证据**：
1. 全仓 grep `CreateJobObject|AssignProcessToJobObject|TerminateJobObject`：零命中（仅 SetDefaultDllDirectories 测试态命中）。无 Job 对象确认。
2. `pty.rs:415-420 kill_child`、`pty.rs:432-445 Drop`：`let _ = child.kill(); let _ = child.try_wait();` 双吞错、零日志。确认。
3. 依赖层（修正阶段一一处引用精度）：Mica 调 `child.kill()` 落到 `Box<dyn Child>`，`Child: ChildKiller`（portable-pty lib.rs:130），解析到 **`WinChild` 的 ChildKiller impl（win/mod.rs:53-57）**：`self.do_kill().ok(); Ok(())`——恒 `Ok(())`，TerminateProcess 结果完全不可观测。阶段一引的 `WinChildKiller::kill`（win/mod.rs:70-79）是 `clone_killer` 路径，非本调用链，但其返回值颠倒（`res != 0` 即成功却返回 `Err`）与 `do_kill`（win/mod.rs:41-50）同样颠倒属实——不影响结论：kill 失败在本链路不可见。
4. 回收覆盖面：`kill` = 单个 `TerminateProcess`（仅直接子）；ConPTY 关停清同控制台客户端。孤儿注册表唯一身份源 `pty.rs:392-394 child_pid()` → `orphan.rs:88/195/234/611-620` 仅记 `child_pid`，孙进程 PID 不入库，清杀不可达。确认。
5. 触发条件：shell 内启动 detached/独立控制台孙进程（`Start-Process`、GUI 子系统程序天然不挂 ConPTY 控制台）后关 tab，日常可达、结果确定。

**扣分理由**：GUI/独立控制台孙进程在 tab 关闭后存活，与 Windows Terminal/conhost 等主流终端行为一致，属行业常态语义而非纯缺陷；阶段一建议的 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` 会改变该语义（GUI 程序随 tab 关闭被杀），修复方向本身有产品权衡。事实链 100% 核实成立，按"特定条件可触发 + 修复有语义争议"评 75。

---

## F4-04｜75｜属实但边界比阶段一更收紧——生产代码确无 DLL 搜索硬化（现存 `SetDefaultDllDirectories` 调用是测试专属），植入面仅存于非随包分发形态；MSI 主渠道（CI/release 恒随包 conpty.dll）已关闭该面

**核验证据**：
1. 依赖层全链：`psuedocon.rs:45-60 load_conpty` 先 kernel32 后 `ConPtyFuncs::open(Path::new("conpty.dll"))`（与阶段一引文一致）；`shared_library-0.1.9/src/dynamic_library.rs:337-347` 把 OsStr 原样 UTF-16 化直接喂 `LoadLibraryW`——裸名走标准搜索序（exe 目录 → System32 → … → CWD → PATH，SafeDllSearchMode 默认开），CWD 在列。确认。
2. 惰性触发点：`CONPTY` 为 lazy_static（psuedocon.rs:62-64），首次 `PsuedoCon::new`（即首次 `PtySession::spawn` → `openpty`）才加载；`sanitize_conpty_host_path`/`current_conpty_host` 只做 `is_file` 探测与 PATH 改写，不触发加载。`detect_conpty_host`（pty.rs:103-113）默认返回 System。确认。
3. **关键新证据（阶段一未提）**：`crates/mica-app/src/app/lifecycle.rs:504-532` 确有 `SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_DEFAULT_DIRS)`，但位于 `#[cfg(test)] pub(crate) mod tests` 的 `global_test_guard`，仅保护测试进程（注释自证："The lib harness does not enter app::run's PATH sanitization"）；`crates/mica-core/tests/cursor_visibility.rs:45-51` 同为测试。生产路径零硬化——阶段一"未做兜底"结论成立，且测试侧防护说明团队已知此面。
4. **边界收紧（比阶段一更强的不利面事实）**：`crates/mica-app/wix/main.wxs:139-156` 随包 `conpty.dll`+`OpenConsole.exe`；`.github/workflows/ci.yml:87-89` 与 `release.yml:28-29` **无条件**设置 `MICA_CONPTY_DIR`——所有发布 MSI 均为 Bundled 模式，exe 目录在搜索序首位，CWD 植入面对 MSI 用户关闭。残余面 = cargo run dev 构建、无随包的 zip/手工分发 + 用户以攻击者控制目录为 CWD 启动（CLI 场景 cd 后敲 `mica`）。修复建议（`SetDllDirectoryW(L"")`/`SetDefaultDllDirectories`）不破坏随包模式（APPLICATION_DIR 仍在列）——与测试侧现有用法同款，可行。

**结论**：发现成立。代码面真实、生产无兜底，但主分发渠道已结构性关闭该面，触发需"非随包形态 + 攻击者 CWD 启动"两个特定前置，评 75。

---

## F4-05｜75｜属实——.cmd/.bat 作 lpApplicationName 直填 CreateProcessW 必报 BAD_EXE_FORMAT；触发需用户显式配置，配置即必现

**核验证据**（逐环亲读）：
1. `pty.rs:184-190`：`Path::new(cmd).is_file()` 整串命中即 `CommandBuilder::new(cmd)` 直通——`.cmd` 全路径是文件，is_file 为真，无任何按扩展名的分支处理（powershell 有特殊整形，.cmd/.bat/.ps1 完全没有）。确认。
2. 依赖层：`cmdbuilder.rs:668-698 cmdline()` → `search_path(args[0])`（win 版 581-607）：绝对路径经 `path.join(&exe)`（绝对路径 join 语义=原样返回）+`exists()` 原样通过；裸名按 PATH+PATHEXT 可解析出 `.cmd` 完整路径（PATHEXT 含 .CMD，npm/conda shim 生态命中面真实）。`psuedocon.rs:133,138-153`：`exe` nul 结尾后直接作 `lpApplicationName`（与阶段一引文一致）。CreateProcessW 契约（官方文档明示）：批处理必须经 `cmd.exe /c`，lpApplicationName 直填 .cmd 报 `ERROR_BAD_EXE_FORMAT`——Rust std 的 Command 对 .bat/.cmd 自动包装正是为绕此契约（BatBadBut 动机），portable-pty 自拼 cmdline 无此包装。确认。
3. 消费方：`command_from_str` 调用点 lifecycle.rs:351（profile shell）、tabs.rs:954（tab 创建）、tabs.rs:1346/quickterm.rs:203、jumplist.rs:164；`crates/mica-core/src/profile.rs:163-176/230` 的 profile `command` 为自由字符串，无扩展名校验——配置 `shell/command = C:\tools\foo.cmd` 即流入该链，确定性 spawn_failed。IPC `command` 字段同路径。

**结论**：发现成立。功能缺口（非崩溃/非安全），错误信息无自解释性；触发需用户显式配置 shim 形态 shell，故 75。

---

## F4-06｜75｜属实——`?` 早退与 BOM 不剥逐行核实；fail-closed 方向正确；当前 release 管线单行 ASCII 无 BOM 不触发，需上游格式演变

**核验证据**：
1. `update.rs:298-318`：`line.split_once(char::is_whitespace)?`（305 行）在返回 `Option<String>` 的函数循环体内——任一无空白行把 `None` 传播为**整个函数**返回值，其后合法行不再扫描。确认。
2. BOM 变体：U+FEFF 不属 Rust `char::is_whitespace`，`trim()` 不剥；带 BOM 首行仍含空白可 split，但 digest 含 BOM 字符过不了 64-hex 校验 → 315 行 `return None` 硬失败（该子路径与"目标行 digest 无效即 None"同归宿，后者为测试锁定语义，`sha256sums_parsing_validates_digest_and_filename` 551-552 行确认）。app 侧 `download_and_verify_msi`（app/update.rs:182-201）`from_utf8` 后直接进 parse，无 BOM 剥离；`ok_or_else("SHA256SUMS.txt 中没有 {filename} 的有效摘要")` → 校验强制闸门拒装。确认。
3. **当前触发性**：`.github/workflows/release.yml:36-44` 产出单行 `<64-hex 小写>␣␣mica.msi\n`，ASCII 无 BOM 无注释（脚本注释自证格式契约）——现网不触发。触发条件 = 上游 sums 格式演变（加无空白头行/换 BOM 编码），一旦发生全体存量客户端更新通道同时失效且仅有一句无诊断价值错误。
4. 与 F12 报告独立互证一致：`audit_reports/f12.md:128` 独立指出同一 `?` 早退、同样判定"当前单行 sums 不受影响、fail-closed"，并给出同款修法（`continue`）。两报告交叉吻合，本核验独立复核代码后采纳。

**结论**：发现成立。真实代码缺陷、确定性后果，但方向 fail-closed（拒装而非错装）且现网管线不触发，评 75。

---

## 汇总表

| ID | 得分 | 核验结论 | 关键修正/补充（相对阶段一） |
|---|---|---|---|
| F4-01 | 75 | 属实：无版本字段，新客户端+老服务端静默错路由+假 applied；反方向 fail-safe | 版本并存的真实性由蹦床"只等发起进程 PID"与 USERNAME 管道名无版本分量补强 |
| F4-02 | 100 | 实锤必现：依赖层 STILL_ACTIVE 折叠 + pty.rs 直通 + 轮询消费三层链完整验证 | 无旁路救援（`RecvEvent::Closed` 全仓仅测试引用）；`exit 259` 一条命令复现 |
| F4-03 | 75 | 属实：无 Job Object、TerminateProcess 仅直接子、kill 恒 Ok(()) 吞错、orphan 仅记 child_pid | 引用精度修正：Mica 实际走 `WinChild` 的 ChildKiller::kill（win/mod.rs:53-57）而非 `WinChildKiller::kill`；"孙进程存活"与主流终端语义一致，Job 修复属语义变更 |
| F4-04 | 75 | 属实但边界收紧：生产零硬化（lifecycle.rs 的 SetDefaultDllDirectories 是 `#[cfg(test)]` 专属）；植入面仅存非随包形态 | 新证据：ci.yml/release.yml 无条件注入 MICA_CONPTY_DIR，发布 MSI 恒为 Bundled 模式，主渠道面已关闭 |
| F4-05 | 75 | 属实：.cmd/.bat 直填 lpApplicationName 必 BAD_EXE_FORMAT，PATHEXT 裸名解析同命中 | profile `command` 为自由字符串无扩展名校验（profile.rs:163-230），配置即必现 |
| F4-06 | 75 | 属实：`?` 早退 + BOM 不剥逐行核实；fail-closed；现网单行 sums 不触发 | 与 F12 报告独立互证吻合（f12.md:128）；release.yml:36-44 格式契约在案 |

**统计**：6 条全部核实成立（无误报，无降档至 25/0）；得分 100×1、75×5；≥75 分条数 = **6**。
**对阶段一报告的整体评价**：6 条发现的代码定位、依赖源码引文（is_complete/do_kill/load_conpty/CreateProcessW 逐字比对）、触发链描述全部准确，未发现实质误报；两处补充性修正（F4-03 的 kill 调用解析路径、F4-04 的测试侧既有硬化与 MSI 恒随包事实）不改变任何结论成立性，仅收紧/精化边界。
