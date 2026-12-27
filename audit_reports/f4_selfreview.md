# F4 修复 自审报告(PTY/IPC/更新原语,F4-01..06)

- 自审对象: `audit_reports/f4_fix.md` 声明的修复,对 `git diff HEAD -- crates/mica-core/src/{pty,ipc,update}.rs tests/{kill_child,agent_control}.rs` 逐条核验
- 自审日期: 2026-12-28。只读,未修改任何业务代码
- 方法: 逐条读修复后现工作树源码,沿审计触发链重放;依赖行为(portable-pty 0.9 `process_id/is_complete/kill`、windows-sys 0.101 常量与结构体布局)按本机 registry 源码复核;测试逐个做"修复前会不会红"反证

---

## 逐条核验

### F4-01|IPC 协议版本协商 — **闭合(在可触及层,拒绝点下移有据)**

- 三态契约核验(修复后 ipc.rs):
  - 新客户端: `IpcRequest::new` 恒置 `v = IPC_PROTOCOL_VERSION(2)`,序列化显式上线路由;
  - 旧客户端(无 `v`): serde `default = legacy_protocol_version_default` **直接插入 0,不经 deserialize_with** → 放行,进程级 OnceLock 只打一条 stderr(防 CLI 轮询刷屏);
  - 显式未知版本: `deserialize_protocol_version` 以 custom serde 错误拒绝,`decode_frame` 按消息哨兵 `IPC_VERSION_REJECT_REASON` 映射 `IpcError::VersionMismatch("version_mismatch")`。serde_json 保留 custom 消息原文(仅追加行列号),哨兵 `contains` 匹配不会误伤其他 BadJson。
- **审计诉求核对**: "服务端校验不认识的 v 回 error + 专用错误码"——服务端路由在 mica-app(禁改),解码层是唯一能拦每条请求的钩子,`IpcError::code()` 已并入错误码表,app 侧既有 `FrameDecode::Invalid(code)` → 错误应答管线原样携带新码;帧级拒绝沿用既有 id=0 应答契约(与 frame_too_large 同层)。设计约束下的正确落点。
- **对端/既有测试兼容(无回归)**: 全仓 grep——mica-app/mica-mux 均无 `IpcRequest {`/`IpcResponse {` 结构体字面量构造(一律走 `new/queued/applied*` 构造器,`error` 已改 `..Self::queued(id)` 继承 v),mica-mux 不依赖 core::ipc;旧服务端 serde 忽略未知 `v` 字段;旧服务端响应缺 `v` 由 `#[serde(default)]` 兜 0 不拒;`cargo check -p mica-app` 本机通过(含 WIP)。显式 `v:0` 会被拒——现网无任何客户端显式发 0,不构成回归。`tests/agent_control.rs` 的断言改写必要且语义等价(legacy 线上形态 ≠ 构造值是本修复的**目的**本身)。
- 测试 `protocol_version_negotiation_on_wire`:v=2 往返 / 缺 v 落 legacy / v∈{0,3,999} 拒绝 / 响应双态,修复前(无版本概念)该测试无法存在,判别力=契约自身。

### F4-02|退出码 259 哨兵 — **闭合(259 场景真实行为已核)**

- **259 场景真实行为**: `cmd /c exit 259` → shell 进程以 259 终止 → portable-pty `is_complete` 见 `status == STILL_ACTIVE(259)` 返回 `Ok(None)` → `try_wait` 走新补偿分支:spawn 时自留句柄上 `WaitForSingleObject(proc, 0)` 返回 `WAIT_OBJECT_0`(进程终止时内核 signaled 该句柄,**与退出码取值无关**)→ `GetExitCodeProcess` → 259 → `Some(ExitStatus::with_exit_code(259))`。app 轮询(tabs.rs:147/quickterm.rs:814)据此正常置 exited、发 PaneExited、出横幅/重开入口。
- **句柄与 PID 复用**: `NativeChildGuard::open` 在 `spawn_command` 返回后立即 `OpenProcess`(QUERY_LIMITED|SYNCHRONIZE|SET_QUOTA|TERMINATE,权限与 AssignProcessToJobObject 契约吻合);pid 取自 `child.process_id()`(portable-pty lib.rs:141 确认存在)——portable-pty 仍持进程句柄,Windows PID 在全部句柄关闭前不复用,即使子进程瞬时退出也无复用歧义。句柄随 Drop 关闭,无泄漏。
- **两个上游折叠变体都覆盖**: 259 哨兵(signaled 复核)与 GetExitCodeProcess 失败(signaled 后自有调用基本不失败;失败按 None 与上游折叠一致)。存活进程不会误报(WAIT_TIMEOUT → None)。detached 占位与非 Windows 路径不变(`#[cfg(windows)]` 门)。
- 测试 `exit_code_259_is_reported_instead_of_stuck_alive`:真实 ConPTY + DSR 应答,修复前该测试必然超时 panic(死循环 None),修复后断言 `exit_code()==259`——本机实跑通过,判别力为强锁定。

### F4-03|Job Object 收割 — **机制闭合;GUI 孙进程语义为定向变更,构成用户侧回归风险(重点项,见下)**

- **机制核验**: spawn 即 `CreateJobObjectW` + `SetInformationJobObject(JobObjectExtendedLimitInformation=9, KILL_ON_JOB_CLOSE=0x2000)` + `AssignProcessToJobObject`;常量与 windows-sys 0.101 逐字核对一致,`#[repr(C)]` JoExtendedLimitInformation 与 winnt.h 布局一致(x64 144B,仅 limit_flags 非零,其余零化合法)。`kill_child`/`Drop` 共用 `kill_and_reap`:先 `TerminateJobObject`(整树),再 portable-pty kill/收割;BOOL 逐点检查,失败带 pid/OS 错误 stderr 上报——**吞错修复成立**(上游 do_kill/ChildKiller 返回值颠倒不可依赖的结论与依赖源码相符)。
- **降级链**: OpenProcess/CreateJobObject/SetInformationJobObject/AssignProcessToJobObject 任一失败只记录并降级(单进程终止/上游行为),不阻塞会话;Win8+ 嵌套作业,外层作业限制(CI)下 Assign 失败自动降级。
- **★ GUI 孙进程语义(用户重点问询)——确认行为变更**: shell 内用户显式启动的 GUI/detached 程序(`Start-Process foo`、双击形态 GUI)会随作业成员关系被一并收割——触发点:**tab 关闭**(lifecycle.rs:333/433)、**QuickTerm 关闭**(quickterm.rs:1678)、**会话 Drop/mica 退出**、以及 **mica 崩溃**(KILL_ON_JOB_CLOSE:OS 关闭 job 句柄即整树终止)。修复前这些进程在 tab 关闭后存活(与 WT/conhost 主流终端一致的行业语义),f4_verify.md 亦明确把此定性为"产品权衡、修复属语义变更"。结论:**会杀**。这是本批修复中最大的产品级回归风险——用户"开个 notepad 再关 tab"将丢失 GUI 程序。缓解方向(供决策,非本块义务):仅对显式 kill_child 走 TerminateJobObject、Drop 路径不用 KILL_ON_JOB_CLOSE 仅关句柄,即可把"崩溃兜底"与"关 tab 连坐"分开;或接受该语义并写进文档/发布说明。**需产品侧明确 sign-off**。
- **ConPTY 宿主不受累**: OpenConsole.exe 由 mica 进程经 conpty.dll 创建且早于 Assign,不在作业内;其生命周期仍由 master 关闭驱动,与修复前一致。
- 测试 `kill_child_kills_detached_grandchild`:powershell `Start-Process -WindowStyle Hidden -PassThru` 独立控制台孙进程(ping 60s)+ pid 文件登记 + kill_child 后 tasklist 整字匹配断言 + `GcKill` Drop(taskkill /T /F)兜底失败路径不泄漏真进程;修复前孙进程存活断言必红——本机实跑通过(0.97s),判别力强。DSR 应答循环的 pending 计数增量写法正确。

### F4-04|DLL 搜索硬化 — **闭合(Bundled 模式不受影响已证)**

- `SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_APPLICATION_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32)`(0x200|0x800),进程级 `Once` 幂等。搜索序从"exe 目录→System32→…→CWD→PATH"收敛为"exe 目录+System32":
  - **System 模式**: kernel32 回落 System32,不受影响;
  - **Bundled 模式(随包 conpty.dll)**: `LOAD_LIBRARY_SEARCH_APPLICATION_DIR` 即 exe 所在目录(= GetModuleFileName(NULL) 目录),恰为默认搜索序首位——**随包模式保持可用**,植入面(CWD/PATH)剔除。审计最小修复方向逐字落地。
- **调用点覆盖**: 生产两入口(app::run 与 mux_cli)都先经 `sanitize_conpty_host_path()`(其首行即硬化);`PtySession::spawn` 再兜底(直连 core/测试路径),且先于 `native_pty_system().openpty` 的惰性 `LoadLibraryW("conpty.dll")`。进程启动早期静态导入在 main 之前已解析,不受本次调用影响。
- 声明为手工 extern(`SetDefaultDllDirectories(flags: u32) -> i32`)与 windows-sys 同名签名逐字对齐;Win8+ 可用,低于 ConPTY 最低系统(Win10 1809),无新增系统下限。
- 测试 `dll_search_hardening_is_idempotent_and_conpty_still_works`:重复调用 + 硬化后真实 ConPTY 会话回显。**判别力边界如实说明**: 本机为 System 模式,该测试证 System 路径无损;Bundled 路径的"exe 目录仍在搜索集"由 `LOAD_LIBRARY_SEARCH_APPLICATION_DIR` 语义保证(above),无本机 Bundled 实证——可接受(结构性结论,非经验性)。

### F4-05|.cmd/.bat/.ps1 shim — **闭合(有已知限制,见下)**

- `command_from_str` 重构为 tokenize → `build_shell_command`:`.cmd`/`.bat`(大小写不敏感)→ `cmd.exe /d /c <shim> <args…>`(/d 免 AutoRun,Rust std 同款包装);`.ps1` → `powershell.exe -NoLogo -NoExit -Command "& 'script' 'args'"`(单引号字面量 `''` 转义,无元字符面;-NoExit 保驻留语义);裸名按 PATH+PATHEXT 预判实际启动形态(每目录:精确名 → PATHEXT 变体,与 portable-pty search_path 解析序一致,npm/conda shim 命中);其余恒 Plain。修复前 .cmd 直填 lpApplicationName 必 BAD_EXE_FORMAT 的缺口关死。
- **引号安全**: 参数经 portable-pty CRT 引号原样分词;含 cmd 元字符(`% " & | < > ^ NUL \t \r \n`)的参数剔除并 stderr 记日志——`%`(cmd 环境展开,BatBadBut 主注入面)与引号破坏分词两类关死;`command_from_str` 无 Result 出口不能整体拒绝,剔除+日志是约束内的合理取舍。
- **cmd /c 对"交互式 .cmd shell"的语义(用户问询)**: `cmd /c` 非驻留——批处理跑完 pane 即退。对"把 .cmd 配成 shell"的语义而言:凡批处理自身结尾不带驻留动作(如内部再起 `cmd /k`),pane 会随批结束关闭。这**不是回归**(修复前直接 spawn_failed),且与 Rust std 对 .bat 的处理语义完全一致;真正的驻留 cmd shell 应直接配 `cmd.exe`(可配 AutoRun/clink)。属需文档声明的已知限制,非遗留缺陷。
- **既有路径零回归**: Plain 分支与旧代码逐字节同构(仅 builder 组装方式从直加 arg 改为先收集 args 再统一加,顺序与引号结果不变);既有 argv 测试(`launch_argv` 3 条、powershell 命令脚本整形)全绿;真实 shim 启动测试(`cmd_shim_actually_spawns_and_runs`,落盘 shim + `exit /b 7` 回传断言,修复前 spawn_failed)本机通过。
- **已知限制(如实入档,不阻塞)**: (a) shim **路径本身**含 cmd 特殊字符(括号/`&`/`%`/空格+特殊符组合)时,cmd /c 的引号规则可能降级解析(与 std 同款限制);(b) `PATHEXT` 未设时兜底仅 `.EXE`(系统真实默认含 .CMD/.BAT,此环境罕见);(c) 含引号的合法参数被剔除(有日志);(d) `resolve_shell_kind` 对"PATH 内同名目录"会误判 Plain(portable-pty 侧会跳过目录)——预判保守方向错时退回旧行为(BAD_EXE_FORMAT),不会错杀。

### F4-06|SHA256SUMS 扫描中止 — **闭合**

- `split_once` 无空白行改 `continue`(只跳该行);文件头 UTF-8 BOM `strip_prefix('\u{feff}')` 显式剥离(U+FEFF 不属 `char::is_whitespace`、`trim()` 不剥,与审计根因吻合)。"匹配到目标文件名但摘要无效即 None"的硬失败语义**原样保留**(不跨行模糊匹配,既有测试锁定)。
- 测试 `sha256sums_scan_survives_foreign_lines_and_bom`:头注释行 / BOM 头 / 多枚杂行散布前后均命中 + 目标行摘要中毒仍 None——修复前前三个断言全红(`?` 早退),判别力成立;`sha256sums_parsing_validates_digest_and_filename` 既有语义测试保持绿。
- 一个语义边界如实指出: 行级 `continue` 后,"目标行 digest 无效即硬失败"依赖**行内**空白存在;若上游把目标行改成无空白形态(`digestmica.msi`),该行被当杂行跳过 → 函数返回 None → 闸门仍拒装(fail-closed 方向不变,只是错误消息不更精确)。不构成漏洞。

---

## 回归检查(F4 面)

1. **IPC v 字段**: 无结构体字面量构造方;新旧双向兼容已论证(见 F4-01);`cargo check -p mica-app` 本机通过;`agent_control` 14 条全绿。
2. **.cmd 包装对特殊字符参数**: 元字符白名单剔除 + CRT 引号分词,Plain 路径逐字节不变,`launch_argv`/`powershell` 集成套件全绿。
3. **Job Object 全量生效面**: 每个 `PtySession::spawn` 都建档——除 F4-03 节列明的 GUI 连坐语义外,未发现其他破坏面(ConPTY/OpenConsole 不在作业;detached 占位无子不建档;mux 分离场景会话存活不 Drop)。
4. **try_wait 补偿对 mux/tabs**: 仅在子进程句柄 signaled 时改写返回值,正常退出路径(非 259)与旧行为一致(上游先返回 Some,补偿不触发)。
5. **kill_and_reap 在 Drop 的幂等性**: 显式 kill_child 后 Drop 再杀,TerminateJobObject 对已空作业成功返回,无双重终止危害。
6. **非 Windows 编译面**: `#[cfg]` 门齐备(NativeChildGuard 空占位、win_native 模块、测试模板),core 非 Windows 目标不受影响(结构上;本机仅验 Windows)。

## 质量门(本机实跑,2026-12-28)

| 门 | 结果 |
| --- | --- |
| `cargo clippy -p mica-core --all-targets -- -D warnings` | **通过,0 warning** |
| `cargo test -p mica-core`(全量含集成) | **全绿:lib 275 / 0 failed(3 ignored),agent_control 14、kill_child 2(含新增 detached 孙进程收割)、launch_argv 3、powershell 3、cursor_visibility 1、stream_invariance 8、repo_invariants 3、corpus_bench 2 ignored** |
| `cargo check -p mica-app`(IPC 契约兼容性补充验证) | **通过** |

## 汇总

| ID | 结论 | 一句话证据 |
| --- | --- | --- |
| F4-01 | 闭合 | 三态版本契约 + 解码层 VersionMismatch;无字面量构造方,新旧双向兼容 |
| F4-02 | 闭合 | 自留句柄 signaled 复核,259/GetExitCodeProcess 失败双变体纠正,真实 ConPTY 测试锁死 |
| F4-03 | 机制闭合/语义定向变更 | 整树收割+吞错可观测成立;**用户 GUI 孙进程随 tab 关闭/崩溃被杀,需产品 sign-off(见遗留)** |
| F4-04 | 闭合 | APPLICATION_DIR+SYSTEM32 收敛;Bundled exe 目录仍在搜索集,双模式论证+System 实证 |
| F4-05 | 闭合 | cmd /d /c 与 powershell 宿主包装+元字符剔除;真实 shim 启动回传测试锁死;交互式 .cmd 驻留限制入档 |
| F4-06 | 闭合 | 行级 continue + BOM 剥离;目标行中毒硬失败语义保留 |
