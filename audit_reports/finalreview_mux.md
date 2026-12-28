# Mux 侧终审返工与遗留修复 · 最终自审报告（final review）

- 分支: `fix/audit-2026-12`（工作树, 未提交, 基线 HEAD = c27f475）
- 日期: 2026-12-28
- 审查人: 独立终审代理（只读; 唯一写入本文件）
- 对象:
  - A. 终审返工（`codebase_feature_review_report.md` 8.3: R8 / R9 / R11）
  - B. 遗留修复（`audit_reports/leftover_mux.md`: L4–L8）+ 预存在问题报备核验
- 方法: 逐项回读当前代码（不采信修复日志）+ 时序推演 + 对照 HEAD 差异核数 + 门禁实跑

---

## 门禁实跑（终审代理亲跑, 全绿）

| 门禁 | 结果 |
|---|---|
| `cargo test -p mica-mux` | **全绿**: lib 91/91, control_plane_v2 13/13, gui_detach_attach 10/10, ssh_domains 5/5 |
| `cargo test -p mica-app --lib` | **187 passed / 0 failed / 1 ignored**（与 leftover_mux.md 记载一致） |
| `cargo clippy -p mica-mux --all-targets -- -D warnings` | **exit 0, 0 告警** |

---

## A. 终审返工核验

### R8｜mux 侧 bracketed-paste 包裹点消毒 — **闭合（附 2 条 P3 备注）**

**消毒规则（server.rs:4621-4627）**: 保留 `\t`/`\n`/`\r`, 剔除其余 ASCII C0 与 DEL（0x7F）, ≥0x80 一律保留。
对照 `mica-app/src/app/clipboard.rs:114-118` 的 &str 版（`!c.is_control() || \t\n\r`）:

- **主注入向量已封死**: 内嵌 `ESC[201~` 的 ESC（0x1B）是 C0 → 被剔除, `[201~` 退化为字面文本, 提前终结粘贴保护的链路断裂。
- **多字节序列验证（成立）**: UTF-8 lead 字节（0xC2-0xF4）与 continuation 字节（0x80-0xBF）全部 ≥0x80, **ESC（0x1B）不可能出现在合法 UTF-8 多字节序列内部**; 载荷来自 `text: &str`（`as_bytes()` 保证合法 UTF-8）, 被剔除的 ASCII 控制字节在合法 UTF-8 中恒为单字节独立字符 → 剔除后**输出仍为合法 UTF-8**, 不会撕裂字符。字节版设计正确。
- **包裹点接线唯一且完整**: 全仓 grep `200~`, mica-mux 仅 `deliver_text_to_pane`（server.rs:4653）一处包裹; `pane.send` 与 `pane.broadcast_send` 两条 RPC 路径均收敛到该函数。doc 注释正确声明与 clipboard.rs 同源及跨 crate 复制原因。
- **literal=false（unescape_send）路径不需要消毒——确认**: bracketed 包裹被 `pane.surface.bracketed_paste_active() && literal`（server.rs:4647）双条件门控, **非 literal 载荷永不进包裹**, 不存在"unescape 后的载荷进 bracketed 包裹"的路径; 且 `\e`（→0x1B）正是 non-literal 发送的**文档化功能**（mica-core/src/ipc.rs:456-480）, 对它消毒会破坏特性。无缺口。
- **备注 1（P3, 规则非完全同源）**: &str 版的 `char::is_control()` 覆盖 C0+DEL+**C1（U+0080-U+009F）**, 字节版 ≥0x80 全保留——U+009B（C1 CSI, 编码 0xC2 0x9B）在字节版存活。缓解: in-repo app 三处粘贴入口（window_ipc.rs:515 / input.rs:71 / quickterm.rs:1333）先过 &str 版消毒再发送, 分歧仅外部 ctl 客户端可达; 且 bracketed 终结的经典向量是 0x1B 非 C1。建议后续对齐或在 doc 注释如实标注差异（当前"同规则"措辞略强）。
- **备注 2（P3, 测试缺口）**: `sanitize_bracketed_payload` 在 mica-mux **无任何单元测试**（无 ESC 剔除 / \t\n\r 保留 / 多字节保留断言）。安全相关消毒器零直测, 回归可无声重开 F10-01 的 mux 面。建议补 3 行断言级单测。

### R9｜gui_client reader EOF/Err 补 wake — **闭合（时序推演通过）**

代码（gui_client.rs:76-94）: `Ok(None)`/`Err` → break → `drop(tx)` → `wake()`。

- **时序推演（成立）**: std mpsc 语义——`tx` drop 后通道进入 disconnected 态, `try_recv` **不可能再返回 Empty**: 队列非空返回 `Ok(msg)`, 排空后返回 `Disconnected`。因此 drop(tx) 之后到达的任何一次 drain（由补发的 wake 驱动）必然走到 `Disconnected` 分支, 与 wake 的 PostMessage 延迟、消息合并、drain 与 EOF 的并发交错均无关——断连是通道的粘滞状态, 不会丢失。wake 兜底覆盖"空闲期 daemon 死亡无帧无 wake"的原始缺口。
- **app 侧衔接验证**: mux_bridge.rs drain 的 `Err(TryRecvError::Disconnected)` 分支（915-918）置位 → 处理完已收帧 → `flush_desync_requests` 跳过 → `mark_mux_disconnected`（1245→1269）: 清 MUX_CLIENT/控制通道/期望表, 关写队列, 画面注入断连提示, 不伪装退出码。链路完整。
- **优雅 detach 不误报**: `detach()`（876-887）先 `client.detach()` 并清 MUX_CLIENT, reader 随后 EOF 补发的 wake 到达时 drain 已无 client 可 recv → 不触发断连收尾。推演无死角。

### R11｜merge_window_snapshot 单条目 re-key — **闭合（附 1 条 P3 备注）**

代码（server.rs:1982-2030）:

- **legacy 形态不受影响（成立）**: `incoming.windows.is_empty()` → 整替返回（1987-1990）; 测试 `save_layout_merges_per_window_entries` 尾段以 v1 快照整替断言锚定（5529-5538）。
- **re-key 权威性正确（成立）**: `sender = hello_window`（SaveLayout 所在 GUI 连接的 hello 窗 id）, 而 hello_window 存的是 `allocate_gui_window_id` 的**服务端仲裁 id**（1670/1679）——重映射（冲突/0/合成段）后客户端上报旧 id 的条目被改写到权威 id, 持久层互覆（F5-03）消除。
- **多条目注释准确（成立）**: `if incoming.windows.len() == 1` 单条目才改写; 多条目原样 upsert, 注释（1994-1997"多条目(未来形态)保持原样不动"）与代码逐字一致。
- **备注（P3, 测试缺口）**: 现有测试的 `snap_for(wid)` 条目 id 与 sender 恒相等, **re-key 行为本身（window_id ≠ sender 的改写）无断言覆盖**——该行若被回归删除测试仍绿。建议补一条 `sender=502, 条目报 7` 的断言。

---

## B. 遗留修复核验（L4–L8）

### L4｜鉴权收口 — **闭合（附 1 条 P3 备注）**

- **enforced 开关**: `enforced_from_env_value` 严格匹配 `enforced`（大小写/首尾空白不敏感）, 其余一律宽松（auth.rs:116-118, 单测 263-272 全分支）。接线 `MuxConfig::default()`（server.rs:163）, main.rs 从 `default()` 构建 config → 出厂二进制可达。默认宽松, 无 token 旧客户端兼容（`gui_hello_authorized` (Some, None) → `!auth_enforced`, server.rs:912-918）。
- **非 hello 拒绝路径**: `handle_request` 对 `method != "hello"` 且 `auth_enforced && (client 不存在 || !authorized)` 回 `unauthorized`（server.rs:2345-2357）——client_id 不存在也拒, **fail-closed 正确**。单测 `enforced_auth_refuses_non_hello_rpcs_from_unauthorized_clients` 覆盖 enforced 拒/lenient 放行。
- **token 落盘次序**: `write_session_token` 位于 ctl + gui 两个 `transport::bind` **成功之后**（server.rs:1086-1088）; bind 失败经 `?` 先于任何写盘中止 → 运行中 daemon 的 token 文件不被覆盖。集成测试 `failed_start_does_not_clobber_running_daemon_session_token`（control_plane_v2.rs:1121-1149）亲验 before/after 相等。bind→写盘之间的微秒级残余窗口已在代码注释如实记载（1082-1085）。
- **"客户端验服务端不可修"结论如实（成立, 不假安全）**: auth.rs:31-56 模块文档完整论证——token 唯一存储是同用户可读文件, 抢注者属于该集合, 任何基于 token 的挑战-应答同样可被其计算 → 客户端侧验证退化为"某个同用户进程应答了"; 列明真修复前提（per-logon-session 独占 ACL secret / 管道 DACL / OS 级身份绑定）; 明确当前声明 = token 只关**跨会话错配**, 文件 ACL 才是同用户攻击者的真边界。无夸大。
- **备注（P3, enforced 的 fail-open 边角）**: enforced 模式下若 token **写盘失败**, `auth_token = None` → `(None, _) => true` → 鉴权整体 inert, enforcement 静默失效（仅 eprintln, server.rs:1089-1091）。leftover 文档"缺 token 与错 token 的 hello 一律拒绝"的前提（写盘成功）未在文档中注明。建议: enforced + 写盘失败时考虑拒绝启动或至少在文档补注。

### L5｜daemon 侧 seq 协议 — **闭合（附 2 条 P3 备注）**

1. **协议层 / 双向兼容**: 编码按 seq 选 tag——`seq > 0` 走保留 v2 tag 0x1A/0x1B（`write_pane_seq_frame`, 载荷 `[pane_id][seq][bytes]`）, `seq == 0` 走 legacy tag（gui_proto.rs:631-655, wire 形状锁定单测 `pane_output_encode_picks_seq_or_legacy_tag_by_seq`）。解码层**保留 seq**; legacy tag 解码为 seq=0（728-764, 单测锚定）。
   - **旧 daemon → 新 app（成立）**: legacy 帧 seq=0, app 侧缺口状态机对 seq=0 永不判缺口（mux_bridge.rs:126-128）。
   - **新 daemon → 旧 app（备注 1, P3 文档精度）**: daemon 四个发射点都是**先自增再盖章**（out_seq 0 → 首帧即 1）, **生产上不存在 seq==0 的输出帧**——"seq==0 走 legacy tag 使旧 reader 暴露面最小化"的表述实际为空集, 旧 reader 收到的每一条输出/重放帧都骑 v2 tag, 命中 unknown-tag `InvalidData` → reader 断连。缓解: app 与 daemon 同仓同版本发布, gui_proto.rs:31-32 已如实注明混合部署仅剩"新 daemon + 陈旧外部 reader"; 真实风险有界。建议把该句兼容矩阵改为如实陈述（v2 tag 对旧 reader 即 hard break, legacy 分支仅为外部写者保留）。
2. **per-pane 单调性（三路径成立）**: feed 输出/重放（server.rs:4350-4351）、attach 重放（1750-1751）、TransferPane 重放（1927-1928）均先自增再盖章; ssh_mux 镜像对远端帧 `seq: _` 显式忽略并以本地计数器经 `feed_pane_output_chunk` 重盖（3900-3931, 注释明确）。单测 `pane_output_frames_carry_monotone_seq_and_replays_continue_it`（1,2,3 严格递增 + 重放延续）+ 集成 `pane_output_frames_carry_monotone_per_pane_seq`（真实 daemon 逐帧递增且 >0）+ attach 重放 `replay_seq > 0` 断言（gui_detach_attach.rs:275-277）三重锚定。隧道往返 `gui_and_mux_frames_roundtrip` 更新 seq=7 通过。附注: 空环重放被过滤时计数器仍已自增（1750 在 filter 前）→ 产生"幽灵 seq 跳跃"; 无害——app 侧首帧建锚/重放重锚语义吞掉它, 仅记录。
3. **丢弃收敛（收敛完整; 计数表述有出入, 备注 2, P3）**: 对照 HEAD, GUI 输出流静默丢弃点共 **4 处**（broadcast_gui 660 / route_gui_msg 681 / hello Snapshot 1573 / hello PaneReplay 1575）, 现已全部收敛: 前两者统一走 `gui_send`（752-765: 失败计数+输出帧打 desync 标记, 成功送达的 PaneReplay 清除标记）, hello 注入走显式 `snapshot_ok` + `dropped_replays` 记账（1770-1792）。当前树 `let _ =` 残留逐点核过: ctl 通道 emit/screen（856/1435, F5-07 已声明遗留）、PaneInput 入队（1800, F5-09 有意 never-block 语义）、SpawnError/PaneCreated 生命周期帧（1828/2061-2253, 非输出流, 丢弃无 desync 后果）——**无输出流帧可再静默丢弃**。leftover 文档称"六处", 实为 4 处输出流站点（另两处属上述有意丢弃面）——计数表述不精确, 实质收敛成立。
   - **观察（P3, 记录）**: desync 标记的清除仅在经 `gui_send` 的重放（transfer/feed 重放）发生; hello-attach 重放直发 `tx.try_send` 成功后**不清标记**（1772-1783）→ daemon 侧标记可能滞留。无害簿记偏差（真正触发重同步的是 app 侧检测器）, 记录不改。
4. **app 侧缺口检测（成立）**: `MUX_PANE_SEQ` 期望表 + `note_pane_seq` 状态机（mux_bridge.rs:125-151）: seq=0 永不判（legacy 兼容）/ 首帧仅建锚 / 重放帧无条件重锚 seq+1 / 期望命中前进 / 失配判缺口并按本帧重锚——全分支单测锚定（1462-1511）。缺口 → `note_seq_gap`（SEQ_GAPS 计数 + 去重入 `MUX_DESYNC_PANES`）→ drain 末尾 `flush_desync_requests`（1241-1243）TransferPane-to-self → daemon 重放带新鲜 seq → app 重放分支重建 Surface → 重锚, 闭环成立。期望表四处清理齐全: pane 关闭逐 pane 删（1119-1121）、detach 整表（886）、ServerShutdown（1228）、断连收尾（1279）。已知空转抖动（洪峰下重放帧也可能被丢→再判缺口）在 f11_selfreview 已声明有界, 非新问题。

### L6｜orphan 覆盖 TunneledPty + 锁外注册 — **闭合**

- `PaneBackend::orphan_child_pid`（server.rs:278-285）: `Local | TunneledPty` → `session.child_pid()`（宿主侧 wsl.exe / ssh -tt 中继入册）, `RemoteMux` → None。暴露面 `child_pid`（264-269）对 TunneledPty/RemoteMux 保持 None, WSL pane info 仍不泄漏宿主 PID——注册身份与暴露面正确分离。单测 `orphan_registry_identity_covers_tunneled_relays` 三 backend 全断言（5318-5351）。
- **退休对称**: reaper 线程 `kill()` 后以注册身份 `remove_child`（342-343）, 注册/移除同身份, 干净生命周期不留死档。
- **锁纪律（三调用方核实）**: handle_gui_spawn 锁段 2222-2237 → track 2243; handle_pane_spawn 经 `insert_pane_and_announce` 锁段 2843-2851 → track 2862; spawn_remote_mux_pane 锁段 4151-4163 → track 4176。全部锁外执行, `insert_pane_and_announce` 签名返回 `(info, orphan_child)` 且 doc 注明调用方义务（2876-2879）。文件 + 跨进程互斥 IO 不占全局锁, 成立。

### L7｜WSL 发现后台化 + reconnect 重探测 — **闭合**

- **accept 零等待（成立）**: `server::start` 用 `DomainRegistry::new_with_options(false, discover_ssh)`（1098）, WSL 发现 + 并行探测整体移入 `spawn_wsl_discovery` 后台线程（1223-1239, `mica-mux-wsl-discover`, `stop` 检查 + 预算 ≤2×3s）; accept 线程随即启动。窗口期内 `wsl:` spawn 得 `domain_unsupported`（handle_gui_spawn:2056-2066 未注册拒绝）, 域注册后自愈——与代码注释（1121-1124）一致。
- **注册 + 事件发布（成立）**: `register_discovered_wsl_domains` 锁内逐域注册（已注册跳过, 不覆盖 extra_domains 预置）+ `domain_state_changed` 经 `emit` → EventLog 环（`events.record`）, 晚订阅者可回放。单测 `wsl_discovery_registers_domains_from_background_results`（注入 fake 发现）。
- **reconnect 锁纪律（成立）**: `reconnect_wsl_domain`（2541-2587）: 锁内验注册 → **锁外** probe（有界, 可注入）→ 重锁 + **二次验注册**（竞态防护）→ `wsl_distro_domain_info(distro, probe)` 如实重建（probe=true 升级 lossless_reconnect/process_inspect, false 降级, domain/mod.rs:132-148）→ 域上 pane 翻 Connected + `domain_state_changed`。未注册域在任何 wsl.exe 调用前回 `bad_target`。单测升级/降级/未注册三态 + control_plane_v2 既有真实 `wsl.exe` 集成路径覆盖。

### L8｜ClearAttention 语义文档一致性 — **闭合**

- gui_proto.rs:170-175 变体 doc 与 server.rs handler 注释（1886-1895）**两处一致**: 权威焦点信号（驱动 `is_focused`/`is_active`）、GUI 必须每次焦点变化**无条件发送**、不得以 badge 为门控（否则焦点指针长期陈旧）、daemon 侧行为 = 焦点 + 非 sticky badge 清理。
- handler 行为核验: `set_focused_pane`（1896）+ 非 sticky Attention badge 清除 + `badge_changed` 事件（1897-1908）。行为零改动属实; `pane_info_reflects_focus_state` 既有单测继续锚定。

### 预存在问题报备核验：handle_gui_spawn WSL pane 泄漏宿主 relay PID — **属实, 定级 P3**

- server.rs:2169 `let pid = session.child_pid();` 在 `GuiRoute::Wsl` 下取的是**宿主侧 `wsl.exe` 中继**的 PID, 且直接入 `ManagedPane.pid` → `MicaPaneInfo.pid`（pane_created / Snapshot / pane.list 暴露面）; 而 handle_pane_spawn:2807-2808 用 `backend.child_pid()` 并注释"WSL panes deliberately expose no host PID (strict PID-namespace isolation)"。两路径约定不一致, 报备属实。
- **定级 P3（一致性缺陷, 非安全边界破坏）**: 暴露值仅为宿主 relay PID, 同用户攻击者本可经进程枚举获得同等信息, 无新增越权面; 实际影响是 GUI 直 spawn 的 WSL pane 会显示 wsl.exe PID（可被误读为远端进程)。修复为一行改动（2169 改用 `backend.child_pid()`）, 与 leftover_mux.md"后续批次"归类一致, 留观合理。

---

## 结论汇总（逐项一行）

| 项 | 结论 |
|---|---|
| R8 消毒 + 接线 | **闭合**——字节版规则正确、ESC 无法藏于多字节、包裹点唯一、non-literal 无需消毒; 备注: C1 与 &str 版非全同源（P3）、mica-mux 侧零直测（P3） |
| R9 EOF/Err wake | **闭合**——drop(tx) 后 try_recv 不再 Empty, 补发 wake 必达 Disconnected 分支; 优雅 detach 不误报 |
| R11 单条目 re-key | **闭合**——legacy 整替不受影响、sender 为服务端仲裁 id、多条目注释与代码一致; 备注: re-key 本身无测试断言（P3） |
| L4 鉴权收口 | **闭合**——env 解析严格、默认宽松、非 hello fail-closed、token 后写盘、诚实结论已文档化; 备注: enforced+写盘失败静默 fail-open（P3） |
| L5 seq 协议 | **闭合**——双向兼容、三路径单调、镜像重盖、丢弃全收敛、app 缺口检测闭环; 备注: "旧 reader 暴露面最小化"表述为空集（P3）、"六处"实为 4 处输出流站点（P3）、attach 重放不清 daemon 侧 desync 标记（P3 记录） |
| L6 孤儿入册 | **闭合**——TunneledPty 中继入册、暴露面分离、reaper 同身份移除、三调用方全部锁外 track |
| L7 WSL 发现 | **闭合**——发现/探测后台化、accept 零等待、probe 锁外 + 双重验注册 + 如实重建 + 事件发布 |
| L8 ClearAttention 文档 | **闭合**——两处文档一致, 行为零改动 |
| 预存在: gui spawn WSL PID | **属实, P3**——host relay PID 入暴露面, 与 pane.spawn 约定不一致, 后续批次一行修复 |

**总体判定**: 终审返工 3 项 + 遗留 5 项全部实质闭合, 门禁三绿。未发现 P0/P1/P2 级问题; 新增 6 条 P3 级备注（2 条测试缺口、3 条文档精度、1 条 enforced fail-open 边角）+ 1 条预存在问题确认, 均不阻塞提交。
