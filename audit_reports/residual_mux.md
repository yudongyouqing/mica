# Mux 协议残余边界修复日志(报告 8.6「残余已知边界」:seq lockstep + token 微秒窗)

- 分支: `fix/audit-2026-12`(工作树, 未提交)
- 日期: 2026-12-28
- 输入: `audit_reports/leftover_mux.md`(L4/L5 现状)、`audit_reports/finalreview_mux.md`(P3 备注)、`codebase_feature_review_report.md` 8.6 节
- 改动文件(全部在许可范围内): `crates/mica-mux/src/{gui_proto,server,gui_client,client,auth}.rs`
- **mux_bridge.rs 零改动(如实报备)**: 任务假定「Hello 发送点在 mux_bridge.rs」与现状不符——
  `mux_bridge.rs::attach` 只调 `GuiClient::connect(...)`(签名未变), Hello 的构造/发送在
  `gui_client.rs::connect` 内部; `proto = GUI_CHANNEL_VERSION` 的声明因此在 gui_client.rs 落地,
  app 侧无需任何改动即自动携带。
- 未运行 git commit/add; frame.rs / docs / quickterm.rs / window.rs / mica-render 等为并发 WIP 未触碰
  (`M Cargo.lock` 为并发代理 mica-render 加 windows-core 依赖所致, 非本批)。

---

## 修复 1｜seq 能力握手(消除 daemon/app 发布 lockstep 约束)

**修复前**: L5 落地后 daemon 首帧输出即 seq=1 全走 v2 保留 tag(0x1A/0x1B)——旧发布二进制的
`read_mux_to_gui` 不认识这两个 tag → `InvalidData` → reader 断连。新 daemon 连旧 app 必断,
只能靠同 MSI lockstep(finalreview P3 备注 1: 「seq==0 走 legacy tag 使旧 reader 暴露面最小化」
实为空集)。

**修复后**(协商制, min(proto, GUI_CHANNEL_VERSION) 方言):

1. **协议层**(`gui_proto.rs`): `GuiToMux::Hello` 增加 `proto: u32`; `HelloWire` 同名字段
   `#[serde(default)]`——旧二进制的 hello 无此字段解码为 `0`, 新二进制发给旧 daemon 时旧
   `HelloWire` 忽略未知字段(serde 默认), 双向 wire 兼容。新增
   `proto_supports_seq(proto) -> bool`(`proto >= GUI_CHANNEL_VERSION`, max-version 语义,
   未来客户端声明更高版本仍兼容)与 `strip_seq_for_legacy_client(&MuxToGui) -> MuxToGui`
   (输出/重放帧 seq 归零 → `write_mux_to_gui` 的既有 `seq==0 → legacy tag` 分支编到
   0x11/0x12 旧 tag)。`GUI_CHANNEL_VERSION` 文档改写为如实兼容矩阵。
2. **daemon 侧按连接记录能力**(`server.rs`): `GuiClientState` 增加 `proto: u32`(hello
   处理时随注册写入, 同锁原子生效, 无竞态窗口); 新增 `frame_for_client_proto(msg, proto)`
   收敛全部 seq 帧发送点——`gui_send`(broadcast/route 共用)与 hello 附带 attach 重放注入
   (直接 `tx.try_send` 的独立路径)两处均按该客户端协商的方言改写。**seq 计数器照常维护**:
   `ManagedPane.out_seq` 照常自增盖章, legacy 视图只改 wire 编码不吃计数(单测锚定)。
3. **跨主机隧道**(server.rs ssh_mux 合成 hello): 增加 `proto: GUI_CHANNEL_VERSION`——本地
   tunnel reader 双方言都能解码且对远端帧以本地计数器重盖(L5 既有行为), 旧远端 daemon 忽略
   未知字段回 legacy tag, 同样兼容。
4. **app 侧**: `GuiClient::connect` 发 `proto = GUI_CHANNEL_VERSION`(见上, 零 app 改动)。

测试:
- `hello_proto_handshake_negotiates_and_legacy_decodes_zero`(gui_proto 单元: proto=2 往返 /
  旧 hello JSON 解码 proto=0 / `proto_supports_seq` 全分支含未来版本)
- `seq_frames_for_legacy_clients_stay_on_legacy_tags`(gui_proto 单元: legacy 视图输出帧编
  0x12 / 重放帧编 0x11, v2 视图编 0x1A/0x1B, 非输出帧透传——wire 形状锁定)
- `seq_capability_handshake_serves_v2_and_legacy_clients_from_one_counter`(server 单元:
  同一 daemon 混连 proto=2 与 proto=0 客户端, v2 收真实递增 seq、legacy 同两帧全 seq=0,
  计数器仍为 2——「各得其所 + 计数不吃」)
- `attach_replay_injection_encodes_in_negotiated_dialect`(server 单元: hello 注入路径的方言改写)
- `mixed_proto_clients_get_v2_and_legacy_output_frames_from_one_daemon`(gui_client 集成:
  真实 daemon + 双 GUI 客户端(proto=0 / 默认 v2)+ ctl headless spawn 广播输出——v2 帧
  seq>0 且严格递增, legacy 帧 seq 全 0; seq→tag 映射由上述 gui_proto 单元锁定,
  GuiClient API 不暴露裸 wire, 故端到端断言落在解码层 seq 上, 如实记录)

## 修复 2｜token 拒绝单次重试(bind→落盘微秒窗自愈)

**修复前**: L4 把 token 写盘移到 bind 之后, bind 成功到写盘之间的微秒窗内连入的客户端读到
上一会话的陈旧 token 被拒一次, 只能等 app 侧整体断连重连流程兜底。

**修复后**(客户端单次重试 + 服务端信号如实现状):

1. **服务端拒绝信号(评估现状选最小方案, 如实记录)**: ctl 通道 hello 拒绝带可识别错误码
   `unauthorized`(F5-06 既有 `err_code::UNAUTHORIZED` 应答, 连接不断)——客户端谓词精确;
   GUI 二进制通道无错误帧, 拒绝 = 裸断连 → 客户端把「hello 后收到任何帧之前连接即关闭」
   视为可重试信号(server.rs 拒绝路径注释注明该契约)。未新增协议 tag(最小方案)。
2. **GUI 通道**(`gui_client.rs`): `connect` 重构为 `connect_with_overrides`(proto 与 token
   源可注入, 公共签名不变)→ `connect_attempt`(连接 + hello + reader 线程 + **有界活性探测**)。
   探测轮询 2ms/上限 150ms: 收到任何帧 → 接受(帧存 `pending`, `try_recv`/`recv_timeout`
   优先回放, 不吞 Snapshot); 0 帧即断 → `Retryable`; 超时仍无帧但连接活着 → 乐观放行
   (慢 daemon 场景与改前行为一致, 代价最多 +150ms)。Retryable → 日志 + 退避 50ms +
   **重读 token 文件**重试一次; 再失败 → `PermissionDenied` 如实报错。重试恰好一次,
   永久错 token 不循环。
3. **ctl 通道**(`client.rs`): `MuxClient::hello` → `hello_with_token_source`(token 源注入,
   公共签名不变): 响应命中 `is_token_rejection`(`!ok && error.code == unauthorized`)→
   日志 + 退避 50ms + 重读 token 重发一次; 第二次拒绝原样返回(`ok=false`), 其他错误
   (协议不匹配等)与传输失败不触发重试。
4. **前提修复(GUI token 文件错位——预存在缺陷, 不修则重试读错文件)**: `token_path_for`
   按连接 endpoint 字符串哈希, 而 daemon 只写 ctl endpoint 的文件、`GuiClient::connect` 读
   gui endpoint 的文件——两文件恒不同, GUI hello 实际从未带过 token(lenient 默认无感,
   enforced 模式 GUI 客户端会被永久拒绝)。`server::start` 现把同一 token 值镜像持久化到
   gui endpoint 文件(`auth::persist_session_token` 新增); 镜像失败在 enforced 下 fail-closed
   拒绝启动、lenient 下告警继续(与 L4 既有口径一致)。

测试:
- `mixed_proto_clients_get_v2_and_legacy_output_frames_from_one_daemon`(同上, 兼锚 GUI 通道
  双方言端到端)
- `gui_connect_retries_once_with_fresh_token_after_rejection`(gui_client 集成: enforced
  daemon + 首 token 源返回陈旧值 → 真实拒绝 → 重试读真值 → 拿到 Snapshot 且探测帧经
  pending 回放不吞帧)
- `gui_connect_permanent_token_rejection_reports_error_after_single_retry`(负例: 恒错 token
  恰好一次重试后 PermissionDenied 报错, 不无限循环)
- `ctl_hello_retries_once_with_fresh_token_after_rejection`(client 集成: enforced daemon,
  首读陈旧 → unauthorized 应答 → 重试成功)
- `ctl_hello_permanent_rejection_returns_second_unauthorized_response`(负例: 第二次
  unauthorized 原样上抛)
- `ctl_token_rejection_is_identifiable_by_error_code`(gui_client 内单元: 谓词只认
  unauthorized, 不误触其他错误码)
- `persist_session_token_mirrors_exact_value_for_second_endpoint`(auth 单元: 同值镜像逐字
  读回)

## 已知残余(如实记录, 不阻塞)

| # | 内容 | 缓解/说明 |
|---|---|---|
| 1 | 「hello 后 0 帧即断」不是 token 拒绝的专属信号(daemon 优雅关闭同样如此) | 重试恰好一次(+50ms)后如实报错; server.rs 拒绝路径注释已注明契约 |
| 2 | GUI 连接在 daemon 慢于 150ms 出 Snapshot 时, connect 最多多等 150ms | 乐观放行, 与改前行为等价; 常见路径首帧(~1ms)即返回, 零额外代价 |
| 3 | enforced + ssh 隧道合成 hello `token: None` 的跨主机互认 | 既有遗留(leftover_mux.md 表 #5), 不在本批 |
| 4 | 旧 reader「hard-break」的裸 wire 断言缺位 | GuiClient 内部解码, API 不暴露裸帧; 由 gui_proto wire 形状单测 + 端到端 seq 层断言组合锚定, 已如实在测试注释记录 |

---

## 质量门(最终实跑, 全绿)

- `cargo fmt -p mica-mux -p mica-app -- --check`: **通过**。
- `cargo clippy -p mica-mux -p mica-app --all-targets -- -D warnings`: **通过(exit 0, 0 告警)**。
- `cargo test -p mica-mux`: **全绿** —— lib **104/104**(11 新增: gui_proto×2 + server×2 +
  auth×1 + client×2 + gui_client×4), control_plane_v2 **13/13**, gui_detach_attach **10/10**,
  ssh_domains **5/5**。
- `cargo test -p mica-app --lib`: **190 passed / 0 failed / 1 ignored**(基线 187/1; +3 为
  并发代理 tabs.rs/quickterm.rs WIP 新增, 非 本批; 本批 mux_bridge.rs 零改动, app 侧测试
  零新增零破坏)。

## 协同点(不在本批)

| # | 内容 | 归属 |
|---|---|---|
| 1 | L5 遗留表 #1–#5(F5-03 GUI 侧 remap 采纳、app 侧 ClearAttention 接线、ctl emit 计数等) | 原归属不变 |
| 2 | enforced 模式跨主机(隧道合成 hello `token: None`)互认——本批已把合成 hello 的 proto 协商补齐, token 项仍留 | 后续批次 |
| 3 | `strip_seq_for_legacy_client` 每帧一次 Vec 克隆(仅 legacy 客户端输出路径; v2 路径 `msg.clone()` 为既有形状) | 后续可按 f11 hot-path 方式优化 |
