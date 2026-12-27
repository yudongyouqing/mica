# F7 修复日志(GPU 渲染管线,分支 fix/2026-12 工作树)

- 修复对象:`audit_reports/f7.md` / `f7_verify.md` 中 ≥75 分的 4 条全部(F7-01=75、F7-02=85、F7-03=75、F7-04=75)。
- 改动文件(全部在允许清单内):
  - `crates/mica-render/src/pipeline.rs`
  - `crates/mica-render/src/background.rs`
  - `crates/mica-render/src/font/atlas.rs`(仅 F7-04 相关的 ByteBudget/BytePermit 最小改动 + 测试)
- 未触碰:`frame.rs`、`font/dwrite.rs`、`font/sprite.rs`、`font/router.rs` 及其他 crate。atlas.rs 在 F8 代理改动(replacement/exhausted 三态语义)的基础上叠加,未回退任何 F8 语义。
- 未运行 git commit / git add。

---

## F7-01(75)COLR 彩色平面扩容配额拒绝:越界上传 + 虚假 revision 提交

**修复**(主路径 `SharedAtlasPool::sync` 与独立 Renderer 路径 `set_atlas` 两处同构):

1. **彩色平面 reserve 加三段兜底**,对齐单色路径:首试 → `evict_lru`/`evict_atlas` 循环(独立路径先 `flush_pending_draws`)→ `device.poll` 后重试 → 最后兜底**退役本条目/本资源自己的过期彩色平面**(submit + `on_submitted_work_done` 内 destroy + 释放 color 租约),再 poll + 重试。共享路径退役时给占位 Arc 递增 epoch,保证渲染端 bind group 强制重建到无彩色的占位 view。
2. **杜绝虚假 revision 提交**:重建仍失败时不再执行 `entry.color_revision = atlas.color_revision()`(原 762-786 / 1761-1779 的无条件提交已不可能在失败态发生);revision 只在带边界校验的真实上传后提交。
3. **上传边界守卫**:`upload_plane_rect_raw` 开头新增 `rect.u+w <= texture.width() && rect.v+h <= texture.height()` 校验,越界矩形直接跳过(5 秒节流日志)。配合第 2 条,`copy` 路径复用的 `crev = entry.color_revision` 从此永远是"最后一次成功上传的真实 revision",被阻塞期插入的字形在重建成功后经 dirty 循环或 journal 溢出的全幅回退补传——核验加重项(拷贝路径复用虚假 revision、纹素永久缺失)结构上消除。
4. **降级标记与跳绘**:新增 `Renderer::color_degraded`(sync 返回值新增 `SyncOutcome.color_degraded`,按"彩色平面缺失或尺寸落后于 CPU 图集"如实上报);降级期间 (a) 热路径短路禁用(`bound_atlas_key` 相等也不再提前返回),每帧重试真实重建;(b) `draw_batch_with_offset_and_opacity` 过滤 `INST_FLAG_COLOR_GLYPH` 且 UV 越过绑定纹理边界的实例(平面缺失时全部彩色字形跳过),单色/未越界字形照常;累计计数 `skipped_color_glyphs` 供诊断/测试。

**测试**:`color_plane_quota_refusal_skips_drawing_and_recovers_with_real_revision`(pipeline.rs)——700,000 字节预算 + 200,000 占位租约构造"扩容被拒且自退役也救不回"的降级态,断言:降级置位、过期平面已退、`quota.used()` 精确、降级绘制中单色字形可见而越界彩色字形像素 = 清屏色(非边缘垃圾)、`skipped_color_glyphs == 1`;释放占位后一次 `set_atlas` 真实重建(256×512 平面、`color_degraded` 复位、账本精确),回读被阻塞期字形纹素逐位落位(旧缺陷此处为边缘垃圾),最终 `release_atlas_resources` + `wait_quota` 归零。

## F7-02(85)背景图纹理:进程级预算 + 跨窗共享

**修复**(`background.rs` 新增共享层,`pipeline.rs` 换用):

1. **进程级预算**:`MAX_PROCESS_BACKGROUND_BYTES = 128 MiB` 的进程 `ByteBudget`;租约(`BytePermit`)随 `Arc<SharedBackground>` 存活,最后一个引用离开即归还。
2. **跨窗共享**:进程缓存 `HashMap<wgpu::Device, BackgroundCache>`(`wgpu::Device` 可作 Eq/Hash 键,天然支持多设备),键 `(path, mtime(秒+纳秒), len)`。命中 → 零解码零上传直接 `Arc` 克隆复用;`set_background_image(None)`/窗口关闭只释放本窗引用,不再 `destroy()`(旧代码会杀死共享纹理)。同图 N 窗 = 1 份 VRAM,`SharedGpu` 多窗路径与设备重建路径(render.rs:181-183)全部受益。
3. **预算耗尽策略**:插入前淘汰**无人引用(强引用计数 1)的 LRU 条目**(跨设备扫描)腾配额;仍不足 → `Err("超过进程背景纹理预算(128 MiB);已回退纯色")`,该窗保底纯色,旧图保持不变。
4. **同步解码降级说明**:解码仍在窗口线程,但进程级只发生一次(首次加载);`decode_once_note()` 以 `OnceLock` 打一行日志注明("decodes synchronously on first load only; subsequent loads reuse the process-wide shared texture"),异步解码留待后续切片。`queue.write_texture` 保持 `queue_gate` 读锁内执行(锁由调用方经参数传入,锁序不变)。

**测试**:
- `background_texture_is_shared_across_renderers`(pipeline.rs):A 窗加载、B 窗复用,缓存条目数/字节数恒为 1 份(4×4 RGBA=64 B),B 窗离屏回读直接采到 A 窗上传的纹素。
- `background_budget_rejects_then_recovers_via_lru_eviction`(background.rs,注入式 store+预算):零预算拒绝且账本零占用;64 B 预算下窗口引用释放后条目仍由缓存持有,第二张图触发无人引用 LRU 淘汰后入库,缓存恒 1 条。

## F7-03(75)draw_stored_image 帧内同步 PNG 解码

**修复**(`pipeline.rs`):解码整体移出 begin/end_frame 路径,采用"后台线程解码 + 占位跳帧":

1. **单例后台解码线程**(`"image-decode"`,有界队列 8):`draw_stored_image` 的 PNG 分支不再 `ImageReader::decode()`,而是查进程解码缓存。
2. **进程级解码产物缓存**:键 `(pane_id, image_id, revision)`,值 `Ready{w,h,RGBA8 Arc<[u8]>}` / `Failed`,LRU 总量上限 64 MiB(`MAX_DECODED_IMAGE_BYTES`);解码限幅与旧路径一致(`max_dim`、`max_alloc = 64 MiB`)。
3. **帧内行为**:命中 → 窗口线程只做 `write_texture` 上传(与旧路径上传段同锁序);未就绪 → 标记 pending、入队(队列饱和即撤销标记下帧重试,天然反压)并**跳过本帧绘制,present 不再被解码时长推迟**;`Failed`(损坏 PNG)→ 移除标记、永久放弃,不再逐帧重试解码。同图旧 revision 的 pending 标记随新 revision 到来作废,防标记集合增长;GPU 纹理就绪后回收同图旧 revision 的解码产物;`release_pane_images`/`release_atlas_resources` 同步清理。
4. Rgba8 直传载荷路径不变(本就无解码)。

**测试**:
- `png_decode_runs_off_the_frame_path`(pipeline.rs):首帧 draw PNG 后 `image_cache_stats == (0,0)` 且任务已入队(不绘制不阻塞),等解码落盘后次帧上传绘制(回读蓝像素、缓存 1 张 16 B);损坏 PNG 解码完成后再次 draw 仍不绘制且不重试。
- 既有 `inline_image_pass_renders_rgba8_and_png_and_updates_on_revision_bump` 更新为分期断言(Rgba8 当帧绘制不变;PNG 改为"首帧跳过 → wait_decoded → 次帧绘制"),revision 递增替换语义保持。

## F7-04(75)设备丢失后租约/退役槽位棘轮

**修复**(`font/atlas.rs` + `pipeline.rs`,泵驱动,不占用 app 侧唯一的 `set_device_lost_callback`):

1. **ByteBudget 核销原语**(atlas.rs 最小改动):账本由裸 `AtomicUsize` 改为 `Mutex<(used, epoch)>`;新增 `write_off_leases()`——账本归零 + epoch 递增,使所有在途租约(被 GPU 重置搁浅、永不触发的 `on_submitted_work_done` 闭包所持有)在 drop/shrink 时成为 no-op(不再归还、不下溢);写销后再 grow 的租约切换到新纪元,只把新增部分记账。`reserve/used/grow/shrink` 对外语义不变,`cpu_atlas_budget` 等其他预算不受影响(仅显式调用核销时生效)。
2. **退役泵宽限强制归还**(pipeline.rs):`PendingRetirement` 增加 `enqueued_at`;健康设备上空提交在几个 20ms 泵轮询内必然完成,超过 `RETIREMENT_GRACE`(3s)仍未 `done` = 设备已丢失 → 丢弃条目(`_slot` 经正常 Drop 归还,**32 槽退役配额恢复基线**,阻断"丢失后每关一窗漏 1 槽、32 次后新窗/QT 创建永久硬失败"),并对进程单例 `gpu_atlas_budget()` 执行一次 `write_off_leases()`——**128 MiB 进程图集预算回到基线**,阻断棘轮缩水与 `atlas_degraded` 永久化。不注册 device 回调,不与 app 的 device-lost 纪元回调(单回调位,set 会互相覆盖)冲突。
3. 已知权衡(日志在案):核销发生在丢失后 3s 宽限期,期间**新设备**已创建的预约会被一并归零,其后续 drop 成为 no-op——漂移上限 ≈ 一次窗口重建的图集量(个位数 MiB),且不会出现计数下溢/panic;每条租约闭包本体(≤32 个)滞留 wgpu 队列属小对象,不占预算。

**测试**:
- `write_off_leases_forgives_outstanding_permits`(atlas.rs,纯 CPU):核销归零、forgiven 租约 drop/shrink 不复活字节、新租约正常记账/限额/归还。
- `stale_permit_grow_adopts_post_write_off_epoch`(atlas.rs,纯 CPU):写销后 grow 切纪元只记新增(20 记账、+81 超限拒绝、drop 归零)。
- `retirement_grace_releases_slot_when_device_stops_completing`(pipeline.rs,设备级):注入"已超宽限期且 `done` 永假"的退役条目,泵强制归还后 `wait_quota(slots, 0)`——32 槽放大器的端到端回归锁。

---

## 质量门禁(全部通过)

| 门禁 | 结果 |
|---|---|
| 逐文件 rustfmt(edition 2024:pipeline.rs / background.rs / font/atlas.rs)+ `cargo fmt -p mica-render -- --check` | ✅ 干净(frame.rs 未触碰、未整树 fmt) |
| `cargo clippy -p mica-render --all-targets -- -D warnings` | ✅ 0 warning/error |
| `cargo test -p mica-render` | ✅ 141 passed / 0 failed(lib)+ 3 passed(集成)+ 0 doc;新增 7 个测试全绿 |
| `cargo check -p mica-app`(消费方 API 兼容性附加验证) | ✅ |

新增测试清单(7):`write_off_leases_forgives_outstanding_permits`、`stale_permit_grow_adopts_post_write_off_epoch`(atlas.rs);`color_plane_quota_refusal_skips_drawing_and_recovers_with_real_revision`、`png_decode_runs_off_the_frame_path`、`retirement_grace_releases_slot_when_device_stops_completing`、`background_texture_is_shared_across_renderers`(pipeline.rs);`background_budget_rejects_then_recovers_via_lru_eviction`(background.rs)。既有测试 1 处更新:`inline_image_pass_renders_rgba8_and_png_and_updates_on_revision_bump`(PNG 分期绘制)、`retiring_context_count_is_bounded_until_completion`(PendingRetirement 新字段)。

备注:GPU 路径测试在无适配器环境下按既有约定自动跳过;`retirement_grace...` 测试会触发一次进程级 `gpu_atlas_budget()` 核销(测试并发安全性已评估:其余测试均用自定义预算,进程默认预算无 `used()` 断言)。
