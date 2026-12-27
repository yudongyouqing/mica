# F4 PTY/IPC/更新原语 修复日志(fix/audit-2026-12)

- 修复对象:`audit_reports/f4.md` 经 `audit_reports/f4_verify.md` 核验的全部 6 条 ≥75 分发现(75×5、100×1)。
- 修复日期:2026-12-28。
- 改动文件(严格受限):
  - `crates/mica-core/src/pty.rs`(F4-02/03/04/05)
  - `crates/mica-core/src/ipc.rs`(F4-01)
  - `crates/mica-core/src/update.rs`(F4-06)
  - 同 crate 测试:`crates/mica-core/tests/kill_child.rs`(F4-03 回归)、`crates/mica-core/tests/agent_control.rs`(F4-01 语义适配)
- 未触碰:mica-app / mica-mux / mica-render(frame.rs 为用户 WIP)/ docs / Cargo.toml;未执行 git commit/add。

---

## F4-01|IPC 线上协议版本协商

**修复**:`IpcRequest` 新增 `v: u32`(`IPC_PROTOCOL_VERSION = 2`)。三态契约:

- 新客户端:`IpcRequest::new` 恒带 v=2,线上显式携带(老服务端 serde 忽略之,行为不变);
- 旧客户端(无 `v` 字段):serde `default = legacy_protocol_version_default` 落 `IPC_PROTOCOL_VERSION_LEGACY = 0`,解码放行,进程内首条请求打一条 stderr 日志(OnceLock 去重,防 CLI 轮询刷屏),服务端按既有 legacy 路由语义处理;
- 未知版本(显式携带且 ≠2):字段级 `deserialize_with` 以 custom serde 错误拒绝,`decode_frame` 按消息哨兵(`IPC_VERSION_REJECT_REASON`)映射到新增错误码 `IpcError::VersionMismatch`("version_mismatch")——未来客户端连旧服务端得到显式拒绝,不再静默按旧语义解释新字段(错路由 + 假 applied)。帧级拒绝沿用既有 id=0 应答契约(与 frame_too_large 同层)。

`IpcResponse` 同步新增 `v`(serde default 兜 0:旧服务端响应缺字段不解拒;构造器恒带 v=2)。约束说明:服务端路由在 mica-app(不可触碰),故拒绝点落在解码层——这是不改 app 代码下唯一能拦截每请求的钩子;`FrameDecode`/`is_known_op` 签名保持不变(改签名会破坏 app 编译)。

**测试**:`ipc::tests::protocol_version_negotiation_on_wire`(v=2 往返 / 缺 v 落 legacy / v∈{0,3,999} 拒绝为 VersionMismatch / 响应双态)。
**适配**:`tests/agent_control.rs::wire_schema_remains_backward_compatible_and_supports_control_fields` 原断言"legacy 线上形态 == IpcRequest::new 构造值"在版本化后不再成立(缺 v = legacy 0 ≠ 构造 v2),改为断言 legacy 哨兵 + id/op 保持。

## F4-02|退出码 259(STILL_ACTIVE)哨兵

**修复**:`PtySession::spawn` 成功后立即 `OpenProcess`(QUERY_LIMITED_INFORMATION|SYNCHRONIZE|SET_QUOTA|TERMINATE)自留一份子进程句柄(pid 取自存活子进程,无 PID 复用歧义)。`try_wait` 在上游返回 `Ok(None)` 时用该句柄 `WaitForSingleObject(handle, 0)` 复核:进程终止时内核 signaled 句柄,与退出码取值无关——259 与 `GetExitCodeProcess` 失败两种上游折叠("永活")都被纠正,259 经 `ExitStatus::with_exit_code` 作为真实退出码上报。detached 占位与非 Windows 平台行为不变(unix waitpid 无此哨兵问题)。

实现位于 `pty.rs` 私有 `win_native` 模块(`NativeChildGuard::exited_code`)。

**测试**:`pty::tests::exit_code_259_is_reported_instead_of_stuck_alive`——真实 ConPTY 会话跑 `cmd /d /c exit 259`,断言 `try_wait` 返回 `exit_code()==259`(修复前该测试将超时 panic);含 DSR 应答契约。

## F4-03|Job Object 收割 + kill 吞错

**修复**(选主方向:Job Object,非孤儿枚举替代):spawn 即 `CreateJobObjectW` + `SetInformationJobObject(JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE)` + `AssignProcessToJobObject`;`kill_child`/`Drop` 共用 `kill_and_reap`:先 `TerminateJobObject`(整棵后代树,detached/独立控制台孙进程首次进入回收覆盖),再 portable-pty kill/收割(Unix 侧真实错误来源;Windows 侧上游 do_kill 返回值颠倒,仅作兜底)。**kill 结果如实传播**:作业终止/降级终止的 BOOL 逐点检查,失败以 stderr 记录 pid 与 OS 错误,不再 `let _ =` 吞错;上游 `ChildKiller::kill` 恒 `Ok(())` 的颠倒行为不再被依赖。作业句柄随会话 Drop 关闭,KILL_ON_JOB_CLOSE 兜底收割残余后代。

语义说明(与核验一致):KILL_ON_JOB_CLOSE 使 GUI/`Start-Process` 后代随 tab 关闭被杀,属定向语义变更。降级链完整:OpenProcess/CreateJobObject/SetInformationJobObject/AssignProcessToJobObject 任一失败(如 CI 外层作业嵌套限制)只记录并降级(单进程终止 / 上游行为),不阻塞会话创建。实现于 `win_native::NativeChildGuard`(kernel32 JobObjects 以 `unsafe extern` 手工声明——按约束不扩 windows-sys feature/Cargo.toml,签名与 windows-sys 0.101 逐字对齐;结构体按 winnt.h 布局 `#[repr(C)]` 手写)。

**测试**:`tests/kill_child.rs::kill_child_kills_detached_grandchild`——powershell 经 `Start-Process -WindowStyle Hidden -PassThru` 起独立控制台孙进程(ping 60s)并登记 pid,`kill_child` 后以 tasklist 断言孙进程已死;`GcKill` Drop 兜底保证断言失败路径不泄漏真进程。原 `kill_child_terminates_and_reaps` 保持通过。

## F4-04|DLL 搜索硬化

**修复**:新增 `harden_dll_search_path()`——`SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_APPLICATION_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32)`,进程级 `Once` 幂等。搜索序从"exe 目录 → System32 → … → CWD → PATH"收敛为"exe 目录 + System32":System 模式回落 System32 的 kernel32 不受影响,随包模式 exe 目录仍在首位(Bundled 保持可用),CWD/PATH 植入面剔除。调用点:`sanitize_conpty_host_path()`(app::run 与 mux_cli 两个生产入口都先经此)+ `PtySession::spawn` 兜底(直连 core/测试路径,首次 openpty 触发 LoadLibraryW 之前)。测试模板同 mica-app lifecycle.rs 测试守卫既有用法。`SetDefaultDllDirectories` 同为手工 extern 声明(LibraryLoader feature 未启用,约束同上;Win8+ 可用,低于 ConPTY 最低要求 Win10 1809,无新增系统下限)。

**测试**:`pty::tests::dll_search_hardening_is_idempotent_and_conpty_still_works`——重复调用幂等 + 硬化后真实 ConPTY 会话照常回显(证明两种宿主模式解析路径无损)。

## F4-05|.cmd/.bat/.ps1 shim 启动

**修复**:`command_from_str` 重构为"tokenize → `build_shell_command(exe, args)`":

- `.cmd`/`.bat`(大小写不敏感):包装为 `cmd.exe /d /c <shim> <args…>`(/d 免 AutoRun 副作用);CreateProcessW 不执行批处理、直填 lpApplicationName 报 BAD_EXE_FORMAT 的缺口关死。参数原样交给 portable-pty 的 CRT 引号分词(`append_quoted`);含 cmd 元字符(`% " & | < > ^` 与控制符)的参数剔除并记 stderr 日志(BatBadBut 类注入面关死;`%` 在引号内仍被 cmd 展开,无法经引号中和;`command_from_str` 无 Result 出口,不能整体拒绝)。
- `.ps1`:包装为 `powershell.exe -NoLogo -NoExit -Command "& 'script' 'arg1' …"`(调用操作符 + PowerShell 单引号字面量,`''` 转义;`-NoExit` 保持"作为 shell"的 profile 驻留语义)。
- 裸名/无扩展名:按 portable-pty `search_path` 的解析序(每 PATH 目录:精确名 → PATHEXT 变体)预判实际启动形态,npm/conda 式 PATHEXT 命中的 `.cmd` 同样被包装;解析不出按 Plain(与上游直通一致)。
- 其余(含 powershell -Command 整形)行为逐字节不变(既有 argv 测试全部保持通过);非 Windows 恒 Plain。

**测试**:`pty::tests::cmd_shim_config_is_wrapped_through_cmd_exe`(整串/带参/.bat 大小写混写/普通 exe 不受影响/.ps1 包装/元字符参数剔除);`pty::tests::cmd_shim_actually_spawns_and_runs`——真实落盘 shim + ConPTY 启动,批处理实际执行且 `exit /b 7` 经 cmd /c 回传(修复前 BAD_EXE_FORMAT = spawn_failed)。

## F4-06|parse_sha256_for_asset 行级 `?` 早退

**修复**:行级解析失败(`split_once` 无空白行)改 `continue`,只跳过该行;文件头 UTF-8 BOM(`strip_prefix('\u{feff}')`)显式剥离。"匹配到目标文件名但摘要无效即 None"的硬失败语义保留(测试锁定,不跨行模糊匹配)。

**测试**:`update::tests::sha256sums_scan_survives_foreign_lines_and_bom`——头注释行 / BOM 文件头 / 多枚杂行散布前后均不影响命中;目标行摘要中毒仍硬失败。既有 `sha256sums_parsing_validates_digest_and_filename` 保持通过。

---

## 质量门结果(main 工作树实跑,2026-12-28)

| 门 | 结果 |
|---|---|
| `cargo fmt`(我的 5 个文件逐一 fmt-clean;整树 `--check` 仅余 sidecar.rs 与用户在改的 graphics.rs 两处**非本次改动**的未格式化点) | ✅ 我的文件全净 |
| `cargo clippy -p mica-core --all-targets -- -D warnings` | ✅ 零告警 |
| `cargo test -p mica-core` | ✅ 265 lib + 14 + 2 + 1 + 2 + 3 + 3 + 3 + 8 全绿(kill_child 2/2、powershell 3/3 本地实跑通过),Doc-tests 0 失败 |
| `cargo check -p mica-app -p mica-mux`(API 兼容性,在 HEAD+本次改动隔离 worktree 验证) | ✅ 通过 |

补充与偏离说明:

1. **fmt 门以"逐文件"落位**:整树写模式 `cargo fmt --all` 会重排用户未提交 WIP(mica-mux 多窗、graphics/kitty/sidecar、frame.rs)——按"严禁触碰其他文件"硬约束未执行,改用单文件 rustfmt + `--check` 验证。已有一次侧作用如实报告:修复过程中 `cargo fmt -p mica-core`(写模式)把当时已修改的 `protocol/graphics.rs`、`protocol/kitty.rs`(用户 kitty 图形 WIP)一并按 rustfmt 规则重排——**语义零变化,仅格式**;若需恢复原排版,编辑器本地历史(RustRover/VSCode Local History)可回滚格式,内容以当前工作树为准。
2. 修复中途主工作树曾因用户 WIP 自身的编译错(graphics.rs `cursor_policy` 字段缺失,与本修复无关)无法过门,当时在 HEAD 隔离 worktree 完成了 fmt/clippy/test 全量验证;用户修好后已在主树复跑,三门全绿。
3. Cargo.toml 未动(windows-sys feature 不扩),JobObjects/LibraryLoader 所需 kernel32 声明按 windows-sys 0.101 签名逐字手工 `unsafe extern`,常量值(`0x2000`/`9`/`0x200`/`0x800`)经 windows-sys 源码核对。
