# F7 GPU 渲染管线与帧合成 修复自审(self-review)

- 审查人:F7 自审代理(独立回查,不采信 fix 日志结论,逐条按"待证伪假设"读当前工作树)
- 审查对象:`fix/audit-2026-12` 工作树(vs HEAD 4076bd6),范围 = `pipeline.rs` / `background.rs`(frame.rs 为用户 WIP,按指示跳过内容审查;仅核对其被引用符号存在于 HEAD)
- 输入:`audit_reports/f7.md`、`f7_verify.md`、`f7_fix.md`
- 结论分级:闭合 / 部分闭合 / 未闭合

---

## F7-01|COLR 彩色平面扩容配额拒绝:越界上传 + 虚假 revision 提交 → **闭合**

### 修复实况(逐点核对当前代码)

1. **三段兜底两处同构补齐**。共享池路径(`pipeline.rs:701-739`):首试 reserve → `evict_lru` 循环 → `device.poll` 重试 → 最后兜底**自退役本条目过期彩色平面**(submit 空命令 + work-done 闭包内 destroy + 释放 color 租约)再 poll + 重试。独立 Renderer 路径(`pipeline.rs:1942-1970`)同构,先 `flush_pending_draws` 再 `evict_atlas`。与单色路径的三段兜底完全对齐,`f7_verify.md` 指认的一次 reserve 失败即放弃的形态不复存在。
2. **过期小纹理不再滞留**。自退役用 `std::mem::replace` 把 `entry.textures.color` 置 `None`(共享路径 `pipeline.rs:719-726`;独立路径 `resource.color_texture.take()`,`pipeline.rs:1954-1955`)——修复前"旧小纹理原样保留并被绑定"的触发前提被物理消除。
3. **虚假 revision 提交不可能再发生**。 revision 提交点只剩两处,均在真实上传后:`crev = entry.color_revision`(拷贝路径,`pipeline.rs:766`)/ `crev = atlas.color_revision()`(全幅上传路径,`pipeline.rs:787`),且都位于 `if let Some(cp) = cp` 成功分支内;重建失败时整个块跳过,`entry.color_revision` 保持旧值。独立路径(`pipeline.rs:1998/2013/2027`)同构。verify 加重项(拷贝路径复用虚假 revision、纹素永久缺失)结构上消除:自退役后 `entry.textures.color == None`,拷贝路径 filter(`pipeline.rs:755-757`,要求 `width == color_width && height <= color_height`)无旧纹理可拷,恢复必走全幅上传(`crev = atlas.color_revision()`)。
4. **上传边界守卫(防御纵深)**。`upload_plane_rect_raw` 开头新增 `rect.u+w <= texture.width() && rect.v+h <= texture.height()` 校验,越界跳过 + 5s 节流日志(`pipeline.rs:983-990`、`log_out_of_bounds_upload_skip` :957-968)。该函数是 mono/color 两平面唯一上传口,独立路径 `upload_plane_rect` 也经它(`pipeline.rs:2185`)。
5. **降级态与跳绘**。`SyncOutcome.color_degraded`(`pipeline.rs:846-849`,共享)与 `self.color_degraded`(`pipeline.rs:2056-2059`,独立)按"彩色平面缺失或尺寸落后于 CPU 图集"如实置位;渲染端 (a) 热路径短路禁用(`pipeline.rs:1733`,`!self.color_degraded`)→ 每帧重试真实重建;(b) `draw_batch_with_offset_and_opacity` 过滤 `INST_FLAG_COLOR_GLYPH` 且 UV 越过绑定纹理边界的实例(`pipeline.rs:2421-2448`)——平面缺失时 bounds=(0,0) 全部彩色字形跳过,单色/未越界照常;UV 解码 `v = (uv_origin>>16) as u16 * 0.25` 与 `frame.rs:214` 的打包解码逐位一致(已核对 HEAD frame.rs 的访问器与常量,不依赖用户 WIP)。
6. **恢复路径**。配额释放(关窗/图集死亡/占位释放)→ 下一次 `set_atlas`(降级期每帧必到)重建成功 → 全幅上传补传被阻塞期字形 → `color_degraded` 复位。测试以像素回读锁死(`[0,255,15]` 逐位落位,`pipeline.rs:4150-4155`)。

### 用户可见性取舍评估

降级期 emoji 从"边缘垃圾纹素花块/错绘"变为"整字形跳绘(消失)",单色文字完全不受影响;5s 节流日志留痕;恢复自动且经测试锁定。**消失 vs 错绘的取舍合理**——错绘是不可诊断的视觉数据损坏,跳绘是可自愈的暂时性缺装饰,与 `atlas_degraded`(绿色替换字形)的既有哲学一致。

### 残余(不扣闭合,性能/卫生级)

- 降级期间每帧 sync 空转:每次失败重建都 `queue.submit([])` + 挂一个 work-done 闭包 + 两次 `device.poll`(`pipeline.rs:728/737`)——60fps 下每帧三次冗余 GPU 交互,量级小但可持续;自退役分支无 `color.is_some()` 守卫,color 已 None 的条目会重复走 submit+closure(闭包内 `try_unwrap` 落空,纯浪费无正确性问题)。
- 降级禁用热路径短路是该 pane 每帧全量 sync 的设计意图(重试通道),代价已由 evict_lru 只逐出强引用==1 的死条目(`pipeline.rs:568-575`)封顶,不会 thrash 活跃窗。

### 测试核验

`color_plane_quota_refusal_skips_drawing_and_recovers_with_real_revision`(`pipeline.rs:4014`):700,000 字节预算 + 200,000 占位构造"扩容被拒且自退役也救不回",断言降级置位、`atlas_color_texture.is_none()`(过期平面已退)、账本精确、降级帧单色可见/越界彩色=清屏色 `[0x34,0x2c,0x28]`(非边缘垃圾)、`skipped_color_glyphs==1`;释放占位后一次 `set_atlas` 真实重建(256×512、降级复位、账本精确)、被阻塞期字形像素回读逐位落位。判别力强——旧代码(保留小纹理+越界上传+虚假 revision)在此测试下至少挂三处断言。**本机实测:隔离运行 3/3 绿;全量并行跑出现一次 `quota.used()` 时序性失败(见门禁节)——断言在自退役闭包触发前即时读账本,属测试时序脆弱性,非产品缺陷。**

---

## F7-02|背景图纹理无进程预算、无跨窗共享、解码阻塞窗口线程 → **部分闭合(VRAM/共享面闭合;首载同步解码保留)**

### 已闭合面(逐点核对)

1. **进程级预算**:`MAX_PROCESS_BACKGROUND_BYTES = 128 MiB`(`background.rs:34`),`BytePermit` 随 `Arc<SharedBackground>` 存活,最后引用离开即归还(`background.rs:38-43`)。
2. **跨窗共享**:进程缓存 `HashMap<wgpu::Device, BackgroundCache>`,键 `(path, mtime(秒+纳秒), len)`(`background.rs:44-53、112-121`)。命中零解码零上传直接 `Arc` 克隆(`background.rs:128-139`);`set_background_image(None)`/`release_atlas_resources` 只放本窗引用不 `destroy()`(`pipeline.rs:1620-1625`——修前 `bg_texture.destroy()` 会杀死共享纹理的回归面已被防住)。设备作 HashMap 键:wgpu 30 `Device` 的 Eq/Hash 基于资源 id,克隆同键,多设备(测试/未来)天然支持。
3. **预算耗尽策略**:插入前跨设备扫描淘汰**强引用计数==1(无人引用)**的 LRU 条目(`background.rs:150-168`);仍不足 → `Err`(该窗保底纯色,旧图保持不变——`set_background_image` 在 `?` 处早退,`self.bg` 未动)。app 侧唯一调用点 `window.rs:250` `if let Err(e) → eprintln`,启动/副窗/热重载/设备重建四路径(`window.rs:669`、`config.rs:308`、`render.rs:182`)全部受益。
4. **锁序**:`queue.write_texture` 仍在调用方传入的 `queue_gate` 读锁内(`background.rs:190-201`),与修前一致。

### 未闭合面(fix 日志已声明的降级 + 自审新发现)

1. **首载同步解码保留**(已声明):解码 + Lanczos3 仍在窗口线程,进程级只此一次——8192² 源图的首次加载仍可阻塞窗口线程数百 ms 至秒级。触发链从"每窗每次"收窄为"每图每进程一次",冻结主症状大幅收敛但未根除;`decode_once_note()` 一次性日志如实注明。
2. **自审新发现——acquire 全程持进程 store 锁跨解码**:`acquire_with` 在 `store.lock()` 持有期间执行 `load(path)`(解码+重采样)与 `write_texture`(`background.rs:123-210`)——大图首载期间,其他窗口线程的 `acquire`(开新窗/热重载)会在 Mutex 上被串行阻塞,首载冻结面从单窗放大为跨窗。低频路径(首载)但值得后续切片把解码移出锁外或线程化。
3. 次要:设备丢失后旧 Device 键下的死条目(permit+记账)滞留至预算压力才被 LRU 淘汰(无 TTL)——预算虚占,压力下自愈(强引用==1 即可逐),量级 ≤128 MiB 封顶。

### 测试核验

- `background_budget_rejects_then_recovers_via_lru_eviction`(`background.rs:374`):注入式 store+预算,零预算拒绝且账本零占用、窗口引用释放后缓存仍持有条目、第二张图触发无人引用 LRU 淘汰后入库且缓存恒 1 条。判别力好。
- `background_texture_is_shared_across_renderers`(`pipeline.rs:4197`):A 窗加载 B 窗复用 + **B 窗离屏像素回读采到 A 窗上传的纹素**——判别力强(旧代码 B 窗必建第二份纹理)。**但该测试断言进程 store 全局计数 == 1,而既有测试 `pipeline_and_atlas_upload_validate_on_device`(`pipeline.rs:3318-3323`)同样经 `acquire` 入库且其 `set_background_image(None)` 不清理缓存条目——两测试并行同跑时全局计数互踩。本机 4 次全量并行跑 2 次在 `pipeline.rs:4227` 失败(`left: 2, right: 1`)。属测试隔离缺陷(建议改注入式 store 或断言前后增量),非产品缺陷;串行(--test-threads=1,按名字序 share 测试先跑)全绿。**

---

## F7-03|draw_stored_image 帧内同步解码 PNG → **闭合(解码移出帧路径,交接干净;四个小残余)**

### 修复实况(逐点核对)

1. **解码全部移出 begin/end_frame 路径**。`ImagePayload::Png` 分支(`pipeline.rs:2687-2740`)不再 `ImageReader::decode()`:查进程解码缓存 → `Some(Ok)` 窗口线程只做上传;`Some(Err)` 移除标记永久放弃;`None` 标记 pending + 入队 + **跳过本帧绘制(return)**——present 不再被解码时长推迟,`f7.md` 指认的帧内停顿触发前提(缓存 miss 即内联解码)被消除。
2. **后台线程与数据交接(所有权/同步)**:单例 `"image-decode"` 线程(有界队列 8,`try_send` 饱和即拒收=反压,`pipeline.rs:1349-1370`);解码产物入进程级 `Mutex<HashMap<(pane,id,rev), (Arc<DecodedEntry>, touched)>>`(`insert_decoded_image` :1309),值分 `Ready{w,h,Arc<[u8]>}` / `Failed`;窗口线程 `take_decoded_image` clone Arc 后**立即 `to_vec()` 本地化**再上传——解码线程只触 Mutex 与自有缓冲,不触任何 GPU 对象,无跨线程共享可变状态;解码限幅与旧内联路径逐参一致(max_dim/max_alloc=64 MiB,`decode_png_off_thread` :1291)。**交接干净。**
3. **缓存生命周期**:LRU 总量 64 MiB(touched tick 单调,淘汰排除当前 key);键含 revision → 重传自动重解码;pending 标记随新 revision 作废(HashSet retain,`pipeline.rs:2716-2719`);GPU 纹理就绪后 `purge_decoded_images(pane, Some((id,rev)))` 回收旧 revision(`pipeline.rs:2747-2749`);`release_pane_images` retain pending + purge 全部(`pipeline.rs:2534-2540`);`release_atlas_resources` clear pending(`pipeline.rs:1620`)。Rgba8 直传路径不变(当帧绘制,既有测试首段锁)。
4. **无每帧重试风暴**:队列饱和 → 撤销标记下帧重试入队(反压);Failed → 永久放弃不重试(测试锁 `image_cache_stats` 恒 (1,16))。

### 残余(小,均不破坏正确性)

- (a) `take` 返回 Arc 后 `Cow::Owned(image.2.to_vec())`(`pipeline.rs:2700`)多一次整图拷贝(≤64 MiB)——`Cow::Borrowed(&*rgba)` 可免(上传同帧内完成,生命周期足够);发生在每次 revision 更新的一次性上传帧,量级可接受。
- (b) `Failed` 条目 0 字节,LRU 只按字节淘汰(`while *total + entry_bytes > MAX`)→ 损坏 PNG 的 revision 键可在进程内无界累积(每条目 ~百字节;现实损坏图罕见,卫生项)。
- (c) `purge(pane, Some((id,rev)))` 会把同 pane **其他 image id** 的解码产物一并清掉(`pipeline.rs:2560-2576` 的 retain 条件 `image_id != k_id || revision != k_rev`)——对应 GPU 缓存项若日后被 LRU 逐出,重画时需重新入队解码(正确性无损,多一次解码)。
- (d) 队列饱和期间每帧重试入队会重复 `png_bytes.clone()`(载荷上限内)——反压窗口的重复克隆,量级受 8 深队列 + 解码消耗速率约束。

### 测试核验

`png_decode_runs_off_the_frame_path`(`pipeline.rs:3937`):首帧 draw 后 `image_cache_stats==(0,0)` 且 `pending_image_decodes` 含键(当帧不绘制不阻塞)→ `wait_decoded`(5s 界)→ 次帧像素回读蓝 + 缓存 (1,16);损坏 PNG 解码完成后再次 draw 不绘制且不再入队。既有 `inline_image_pass_renders_rgba8_and_png_and_updates_on_revision_bump` 改分期断言(Rgba8 当帧不变;PNG 首帧跳过 → 次帧绘制),revision 递增替换语义保持。判别力强——旧代码首帧即绘制+缓存,首组断言即挂。

---

## F7-04|图集租约仅在 work-done 闭包归还,设备丢失后预算/退役槽位棘轮 → **闭合(核销语义自洽;一个自审新发现的多写销放大点)**

### 修复实况(逐点核对)

1. **ByteBudget 核销原语**(atlas.rs 最小改动):账本 `AtomicUsize` → `Mutex<(used, epoch)>`;`write_off_leases()` 归零 + `epoch.wrapping_add(1)`(atlas.rs:89-93)。`BytePermit` 携带签发纪元:`shrink`/`drop` 时纪元不匹配 → `self.bytes = 0; return`(atlas.rs:143-155、Drop :157-161)——**双还/漏还互斥分析**:正常闭包先归还 → 账本减、无写销 → 干净;写销先发生 → 闭包后触发时 epoch 不匹配 → no-op,不下溢;两序皆安全。`grow` 在纪元失配时弃旧账、切新纪元只记新增(atlas.rs:121-140,测试 `stale_permit_grow_adopts_post_write_off_epoch` 锁死"旧行为凭空回加"面)。`cpu_atlas_budget`/`shaping_budget`/`character_budget` 是独立 OnceLock,不受影响。
2. **退役泵宽限强制归还**(`pipeline.rs:1197-1214`):`PendingRetirement` 增 `enqueued_at`;健康设备空提交几个 20ms 轮询内必完成,超过 `RETIREMENT_GRACE`(3s)仍未 `done` → 条目 Drop(**32 槽 permit 经正常 Drop 归还,槽账本未被写销**——32 槽配额恢复基线,verify 新增放大器"丢失后关窗 32 次新窗创建永久硬失败"被阻断)+ 对 `gpu_atlas_budget()` 执行 `write_off_leases()`(128 MiB 棘轮回基线)。不注册 device 回调,与 app 侧单回调位的 device-lost 纪元机制零冲突。
3. **归还路径完备性核对**:进程内所有 BytePermit 归还点(闭包内 `drop(old_cp)`、`retire_atlas` 双租约、fallback slot、background permit)全部经 epoch 校验;泵线程与窗口线程对账本的并发访问经同一 Mutex 串行,无竞态。

### 权衡与残余

- (a) 核销把核销时刻**新设备的健康租约**一并归零:其后续 drop 成 no-op、grow 切纪元弃旧账——漂移上限 ≈ 一次窗口重建的图集量(fix 日志已声明,方向是过记不欠记,无 panic/下溢)。
- (b) **自审新发现——多次 write_off 而非"一次"**:泵 `pending.retain` 对**每个**过期条目各调一次 `write_off_leases`(`pipeline.rs:1207` 在 retain 闭包内)——GPU 丢失后连续关闭多窗会在数秒内产生多次核销,且两次核销之间窗口线程可插入新预约并被下一次核销归零。漂移按次数叠加(仍 bounded、无正确性破坏),但比 fix 日志"执行一次 write_off_leases()"的表述更宽;建议泵对同一预算做单次合并核销。
- (c) 健康设备空提交 >3s 未完成的误核销(极端负载)→ 短窗口 VRAM 过记——概率极低,方向安全。
- (d) **测试耦合声明不实**:fix 日志称"其余测试均用自定义预算,进程默认预算无 used() 断言"——实测 `png_decode_runs_off_the_frame_path` 与 `background_texture_is_shared_across_renderers` 走 `Renderer::new` → `gpu_atlas_budget()`(pipeline.rs:885),与 `retirement_grace...` 测试的进程预算写销并发耦合。影响良性(写销即时归零只会让并发 reserve 更易通过、无默认预算的 used() 断言),但该声明应更正。

### 测试核验

`write_off_leases_forgives_outstanding_permits`、`stale_permit_grow_adopts_post_write_off_epoch`(atlas.rs,纯 CPU,判别力好——旧原子实现会在 grow 处复活字节/超限不拒);`retirement_grace_releases_slot_when_device_stops_completing`(pipeline.rs,注入"已超宽限期且 done 永假",断言 `wait_quota(slots,0)`——32 槽放大器端到端回归锁)。

---

## 回归检查(F7 块)

1. **atlas 语义拆分(F8-03)与 F7-04 写销路径交互**:拆分只改 `insert/insert_coverage/insert_color` 失败分类(几何超限不置 exhausted),不动 ByteBudget/租约;`write_off_leases` 仅被退役泵显式调用。exhausted→prepare_frame 全代重置通道原样(recovery_key 防同 fp 风暴保留),F7-01 测试的"配额恢复→真实重建"走的正是真实配额失败通道,两者互不污染。
2. **`SyncOutcome` 返回结构变更的消费方**:`set_atlas_shared` 唯一调用方 `Renderer::set_atlas`(`pipeline.rs:2118-2131`)已同步改;`cargo clippy -p mica-render --all-targets` 过 → 无遗漏调用方;app 侧 `set_background_image` 签名未变,`window.rs:250` 唯一调用点错误处理照旧。
3. **upload_plane_rect_raw OOB 守卫对 mono 平面同样生效**:mono 路径纹理尺寸由 `same_size`/重建保证与 CPU 图集一致,正常脏矩形恒在界内,守卫不会误伤(既有 `dirty_rect_tight_stride_upload_lands_exact_texels` 等测试全绿佐证)。
4. **renderer Drop/release 路径清理齐**:pending_image_decodes clear、bg 只放引用不 destroy、解码缓存经 pane 级 purge——无新泄漏面(解码缓存的 Failed 残条目见 F7-03 残余 (b))。
5. **frame.rs WIP 零耦合**:pipeline.rs/dwrite.rs/atlas.rs 对 frame.rs 的引用(INST_FLAG_COLOR_GLYPH/INST_FLAG_BG_IMAGE/CellInstance 访问器)均已核实存在于 HEAD `frame.rs`;光学居中重构与本块改动无契约交集。
6. **并行测试稳定性(本块新增 GPU 用例引入的脆弱面)**:全量默认并行跑在本机出现 2 次用例级失败(F7-01 账本时序断言、F7-02 全局计数互踩)与 1 次 GPU 等待挂死(15 分钟无进展,CPU≈0,强杀)——前两者根因见 F7-01/F7-02 测试节,挂死属并行建多 DX12 设备的环境容量问题(串行 141 全绿);建议 GPU 用例限流/串行化,并把 F7-01 的账本断言改 wait_quota 式有界轮询。

## 门禁

| 门禁 | 结果(本机实跑) |
|---|---|
| `cargo test -p mica-render --lib -- --test-threads=1` | ✅ **141 passed / 0 failed / 6 ignored**(5.76s) |
| `cargo test -p mica-render`(默认并行) | ⚠️ 不稳定:4 次全量 = 2 次 1 failed(color_plane 账本时序 / background 全局计数互踩)、1 次 GPU 等待挂死、1 次全绿;失败均见上节根因 |
| `cargo clippy -p mica-render --all-targets -- -D warnings` | ✅ exit 0,零告警 |

## 汇总

| ID | 结论 | 一句话 |
|---|---|---|
| F7-01 | 闭合 | 三段兜底+自退役+revision 只随真实上传提交+降级跳绘,错绘/虚假 revision/永不自愈三面全断;像素级测试判别力强(账本断言有时序脆弱性) |
| F7-02 | 部分闭合 | 128 MiB 进程预算+跨窗共享+引用计数回收闭合 VRAM 翻倍与重复解码;首载同步解码保留(已声明)且 acquire 持 store 锁跨解码(跨窗串行阻塞,自审新发现);share 测试有全局计数互踩的隔离缺陷 |
| F7-03 | 闭合 | 解码移后台线程+进程缓存+帧内只消费就绪产物,present 不再被解码推迟;交接所有权干净;四个小残余(双拷贝/Failed 残条目/purge 误清/反压重克隆) |
| F7-04 | 闭合 | epoch 化账本+write_off 双路径归还互斥(无双还/漏还/下溢)+3s 宽限归槽,棘轮与 32 槽泄漏双断;残余:多 stale 条目多次核销放大漂移(自审新发现)、fix 日志"其余测试自定义预算"表述不实 |
